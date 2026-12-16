use chrono::Local;
use esp_vault_core::{
    list_serial_ports, socket_path, DaemonSnapshot, DeviceInfo, DeviceStatus, IpcRequest,
    IpcResponse, PortCache, PortMode, VaultClient, VaultConfig, VaultEntry, VaultState,
};
use esp_vault_fuse::{FsControl, MountedVault};
use parking_lot::Mutex;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zeroize::Zeroize;

/// Injects live Wayland/X11 session variables into spawned GUI child processes.
fn apply_graphical_env(cmd: &mut std::process::Command) {
    let mut has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let mut has_display = std::env::var_os("DISPLAY").is_some();

    if let Ok(out) = std::process::Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    if matches!(
                        k,
                        "WAYLAND_DISPLAY"
                            | "DISPLAY"
                            | "XAUTHORITY"
                            | "XDG_RUNTIME_DIR"
                            | "DBUS_SESSION_BUS_ADDRESS"
                            | "XDG_CURRENT_DESKTOP"
                            | "XDG_SESSION_TYPE"
                    ) && !v.is_empty()
                    {
                        cmd.env(k, v);
                        if k == "WAYLAND_DISPLAY" {
                            has_wayland = true;
                        }
                        if k == "DISPLAY" {
                            has_display = true;
                        }
                    }
                }
            }
        }
    }

    let uid = unsafe { libc::geteuid() };
    let runtime_dir =
        std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", uid));
    if !has_wayland {
        for candidate in ["wayland-0", "wayland-1"] {
            if std::path::Path::new(&runtime_dir).join(candidate).exists() {
                cmd.env("WAYLAND_DISPLAY", candidate);
                cmd.env("XDG_RUNTIME_DIR", &runtime_dir);
                break;
            }
        }
    }
    if !has_display && std::path::Path::new("/tmp/.X11-unix/X0").exists() {
        cmd.env("DISPLAY", ":0");
    }
}

/// Ensures at most ONE `unlock-prompt` dialog is open at any time, with a brief cooldown after cancel.
#[derive(Default)]
struct PromptGate {
    last_closed_at: Option<Instant>,
    prompt_open: AtomicBool,
}

/// Launches `unlock-prompt` if not already open.
/// Returns `true` if a prompt window is now visible (either newly spawned or already open),
/// or `false` if suppressed by post-cancel cooldown or spawn error.
fn try_spawn_unlock_prompt(
    gate_arc: Arc<Mutex<PromptGate>>,
    respect_cooldown: bool,
    control: Option<Arc<FsControl>>,
) -> bool {
    {
        let gate = gate_arc.lock();
        if gate.prompt_open.load(Ordering::Acquire) {
            return true; // Already open — frozen FUSE callers should wait for it
        }
        if respect_cooldown {
            if let Some(t) = gate.last_closed_at {
                if t.elapsed() < Duration::from_secs(2) {
                    return false;
                }
            }
        }
        gate.prompt_open.store(true, Ordering::Release);
    }

    let Ok(exe) = std::env::current_exe() else {
        gate_arc.lock().prompt_open.store(false, Ordering::Release);
        return false;
    };

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("unlock-prompt");
    apply_graphical_env(&mut cmd);

    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
                let mut gate = gate_arc.lock();
                gate.prompt_open.store(false, Ordering::Release);
                gate.last_closed_at = Some(Instant::now());
                drop(gate);
                // If the user closed/cancelled the dialog without unlocking, wake all frozen
                // FUSE operations immediately so they return EACCES instead of hanging.
                if let Some(ctrl) = control {
                    if !ctrl.is_unlocked() {
                        ctrl.cancel_waiters();
                    }
                }
            });
            true
        }
        Err(e) => {
            log::warn!("Failed to launch unlock prompt: {}", e);
            gate_arc.lock().prompt_open.store(false, Ordering::Release);
            false
        }
    }
}

struct DaemonState {
    config: VaultConfig,
    cached_port: Option<String>,
    client: Option<Arc<Mutex<VaultClient>>>,
    resolved_port: Option<String>,
    device_info: Option<DeviceInfo>,
    device_status: Option<DeviceStatus>,
    mounted: Option<MountedVault>,
    prompt_gate: Arc<Mutex<PromptGate>>,
    session_expires_at: Option<Instant>,
    entries: Vec<VaultEntry>,
    prompted_for_current_connection: bool,
    logs: Vec<String>,
}

impl DaemonState {
    fn new() -> Self {
        let config = VaultConfig::load();
        let cached_port = config.cached_port.clone();
        let mut st = Self {
            config,
            cached_port,
            client: None,
            resolved_port: None,
            device_info: None,
            device_status: None,
            mounted: None,
            prompt_gate: Arc::new(Mutex::new(PromptGate::default())),
            session_expires_at: None,
            entries: Vec::new(),
            prompted_for_current_connection: false,
            logs: Vec::new(),
        };
        st.log("ESP-Vault background driver daemon started.");
        st
    }

    fn log(&mut self, msg: impl Into<String>) {
        let text = msg.into();
        log::info!("{}", text);
        let ts = Local::now().format("%H:%M:%S");
        self.logs.push(format!("[{}] {}", ts, text));
        if self.logs.len() > 200 {
            self.logs.remove(0);
        }
    }

    fn snapshot(&self) -> DaemonSnapshot {
        let session_remaining_secs = self
            .session_expires_at
            .map(|exp| exp.saturating_duration_since(Instant::now()).as_secs());
        DaemonSnapshot {
            daemon_running: true,
            connected: self.client.is_some(),
            port_mode: self.config.port_mode.clone(),
            resolved_port: self.resolved_port.clone(),
            cached_port: self.cached_port.clone(),
            available_ports: list_serial_ports(),
            device_info: self.device_info.clone(),
            device_status: self.device_status.clone(),
            mounted: self
                .mounted
                .as_ref()
                .map(|m| m.control().is_unlocked())
                .unwrap_or(false),
            mount_point: self.config.mount_point.clone(),
            session_timeout_minutes: self.config.session_timeout_minutes,
            session_remaining_secs,
            entries: self.entries.clone(),
            recent_logs: self.logs.clone(),
        }
    }

    fn sync_fs_usage(&self) {
        if let (Some(ref m), Some(ref st)) = (&self.mounted, &self.device_status) {
            m.control()
                .update_sd_usage(st.sd_total_bytes, st.sd_used_bytes);
        }
    }

    fn start_session_timer(&mut self) {
        if self.config.session_timeout_minutes > 0 {
            self.session_expires_at = Some(
                Instant::now() + Duration::from_secs(self.config.session_timeout_minutes * 60),
            );
        } else {
            self.session_expires_at = None;
        }
    }

    fn unmount_if_mounted(&mut self) {
        if let Some(m) = self.mounted.take() {
            let p = m.mountpoint().display().to_string();
            m.unmount();
            self.log(format!("Unmounted FUSE filesystem at {}", p));
        }
    }

    fn disconnect_internal(&mut self, lock_device: bool) {
        self.unmount_if_mounted();
        if lock_device {
            if let Some(ref c) = self.client {
                let _ = c.lock().lock();
            }
        }
        self.client = None;
        self.resolved_port = None;
        self.device_info = None;
        self.device_status = None;
        self.session_expires_at = None;
        self.entries.clear();
        self.prompted_for_current_connection = false;
    }

    fn attach_discovered(
        &mut self,
        client: VaultClient,
        info: DeviceInfo,
        status: Option<DeviceStatus>,
        entries: Vec<VaultEntry>,
    ) {
        let port = client.port_name().to_string();
        self.config.cached_port = Some(port.clone());
        let _ = self.config.save();
        self.cached_port = Some(port.clone());

        self.resolved_port = Some(port.clone());
        self.device_info = Some(info.clone());
        self.device_status = status.clone();
        self.entries = entries;
        self.client = Some(Arc::new(Mutex::new(client)));
        self.prompted_for_current_connection = false;

        self.log(format!(
            "Connected to {} (FW v{}) on {}",
            info.board_name, info.firmware_version, port
        ));

        if let Some(st) = status {
            if st.state == VaultState::Locked {
                if self.config.configured_mount_point().is_some() {
                    if let Err(e) = self.ensure_fuse_mounted(false) {
                        self.log(format!("Gatekeeper FUSE mount failed: {}", e));
                    }
                }
                if self.config.auto_mount_on_connect {
                    self.prompted_for_current_connection = true;
                    let ctrl = self.mounted.as_ref().map(|m| Arc::clone(m.control()));
                    if try_spawn_unlock_prompt(Arc::clone(&self.prompt_gate), false, ctrl) {
                        self.log("Launching password unlock prompt...");
                    }
                }
            } else if st.state == VaultState::Unlocked
                && self.config.auto_mount_on_connect
                && self.config.configured_mount_point().is_some()
            {
                let _ = self.ensure_fuse_mounted(true);
            }
        }
        self.sync_fs_usage();
    }

    fn ensure_fuse_mounted(&mut self, unlocked: bool) -> Result<(), String> {
        if let Some(ref m) = self.mounted {
            self.sync_fs_usage();
            if unlocked {
                m.control().preload_entries(self.entries.clone());
                m.mark_unlocked();
                self.start_session_timer();
            } else {
                m.mark_locked();
            }
            return Ok(());
        }
        let Some(client) = self.client.clone() else {
            return Err("No device connected".into());
        };
        let Some(mp_str) = self.config.configured_mount_point() else {
            return Err("No mount directory configured on this computer yet.".into());
        };
        let mp = PathBuf::from(mp_str);
        let control = Arc::new(FsControl::new(unlocked));
        if let Some(ref st) = self.device_status {
            control.update_sd_usage(st.sd_total_bytes, st.sd_used_bytes);
        }
        if unlocked {
            control.preload_entries(self.entries.clone());
        }

        let cb_control = Arc::clone(&control);
        let cb_gate = Arc::clone(&self.prompt_gate);

        // Launches `unlock-prompt` asynchronously; FUSE then blocks cleanly on `control`'s
        // Condvar until unlocked, cancelled (prompt closed), or device disconnected.
        let on_locked_access: esp_vault_fuse::fs::UnlockCallback = Arc::new(move || {
            if !cb_control.is_unlocked() {
                let visible = try_spawn_unlock_prompt(
                    Arc::clone(&cb_gate),
                    true,
                    Some(Arc::clone(&cb_control)),
                );
                if !visible {
                    // Prompt suppressed by short post-cancel cooldown or failed to spawn:
                    // do not freeze the caller without a visible password dialog.
                    cb_control.cancel_waiters();
                }
            }
        });

        match MountedVault::mount_with_control(client, mp.clone(), control, Some(on_locked_access))
        {
            Ok(m) => {
                self.mounted = Some(m);
                if unlocked {
                    self.start_session_timer();
                    self.log(format!("Mounted encrypted vault at {}", mp.display()));
                } else {
                    self.log(format!(
                        "Armed locked FUSE gatekeeper at {}",
                        mp.display()
                    ));
                }
                Ok(())
            }
            Err(e) => Err(format!("FUSE mount failed: {}", e)),
        }
    }
}

/// Fetches device status + index using `client` mutex WITHOUT holding `DaemonState` mutex.
fn query_device(client: &Arc<Mutex<VaultClient>>) -> Option<(DeviceStatus, Vec<VaultEntry>)> {
    let mut c = client.lock();
    let st = c.get_status().ok()?;
    let entries = if st.state == VaultState::Unlocked {
        c.list_index().unwrap_or_default()
    } else {
        Vec::new()
    };
    Some((st, entries))
}

/// Probes a candidate port and fetches its initial status completely outside `DaemonState` lock.
fn prepare_client(mut client: VaultClient) -> (VaultClient, Option<DeviceStatus>, Vec<VaultEntry>) {
    let mut status = None;
    for _ in 0..3 {
        if let Ok(st) = client.get_status() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let entries = if status.as_ref().map(|s| s.state) == Some(VaultState::Unlocked) {
        client.list_index().unwrap_or_default()
    } else {
        Vec::new()
    };
    (client, status, entries)
}

fn process_request(state: &Arc<Mutex<DaemonState>>, req: IpcRequest) -> IpcResponse {
    match req {
        // Pure in-memory snapshot (<0.05ms, ZERO serial UART calls -> never times out!)
        IpcRequest::GetState => {
            let st = state.lock();
            IpcResponse::Ok {
                snapshot: st.snapshot(),
                message: None,
            }
        }

        IpcRequest::ReloadConfig => {
            let mut st = state.lock();
            let old_mode = st.config.port_mode.clone();
            st.config = VaultConfig::load();
            st.cached_port = st.config.cached_port.clone();
            st.log("Configuration reloaded.");
            if old_mode != st.config.port_mode {
                st.disconnect_internal(true);
            } else if st.mounted.is_some() {
                st.start_session_timer();
            }
            IpcResponse::Ok {
                snapshot: st.snapshot(),
                message: Some("Configuration updated.".into()),
            }
        }

        IpcRequest::RescanNow => {
            let existing_client = { state.lock().client.clone() };
            if let Some(client) = existing_client {
                if let Some((dev_st, entries)) = query_device(&client) {
                    let mut st = state.lock();
                    st.device_status = Some(dev_st);
                    st.entries = entries;
                    st.sync_fs_usage();
                }
                let st = state.lock();
                return IpcResponse::Ok {
                    snapshot: st.snapshot(),
                    message: None,
                };
            }

            let (mode, cached) = {
                let st = state.lock();
                (st.config.port_mode.clone(), st.cached_port.clone())
            };
            let found = match mode {
                PortMode::Auto => {
                    let mut cache = PortCache::new(cached);
                    cache.discover_esp_vault(true)
                }
                PortMode::Manual(p) => VaultClient::open_fast(&p).ok(),
            };
            if let Some((c, info)) = found {
                let (c, dev_st, entries) = prepare_client(c);
                let mut st = state.lock();
                if st.client.is_none() {
                    st.attach_discovered(c, info, dev_st, entries);
                }
            }
            let st = state.lock();
            IpcResponse::Ok {
                snapshot: st.snapshot(),
                message: None,
            }
        }

        IpcRequest::ConnectPort { port } => {
            let cached = {
                let mut st = state.lock();
                st.disconnect_internal(true);
                st.cached_port.clone()
            };
            let res = match port {
                Some(p) => VaultClient::open_fast(&p).map_err(|e| e.to_string()),
                None => {
                    let mut cache = PortCache::new(cached);
                    cache
                        .discover_esp_vault(true)
                        .ok_or_else(|| "No ESP-Vault device found on any serial port".to_string())
                }
            };
            match res {
                Ok((c, info)) => {
                    let (c, dev_st, entries) = prepare_client(c);
                    let mut st = state.lock();
                    st.attach_discovered(c, info, dev_st, entries);
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some("Connected to ESP-Vault.".into()),
                    }
                }
                Err(e) => IpcResponse::Err { error: e },
            }
        }

        IpcRequest::Disconnect => {
            let mut st = state.lock();
            st.disconnect_internal(true);
            st.log("Disconnected from device.");
            IpcResponse::Ok {
                snapshot: st.snapshot(),
                message: Some("Disconnected.".into()),
            }
        }

        IpcRequest::InitVault {
            mut password,
            auto_mount,
            mount_point,
        } => {
            let client = {
                let mut st = state.lock();
                if let Some(mp) = mount_point {
                    if !mp.trim().is_empty() {
                        st.config.set_mount_point(mp);
                        let _ = st.config.save();
                    }
                }
                st.client.clone()
            };
            let Some(client) = client else {
                password.zeroize();
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            // Run PBKDF2 WITHOUT holding DaemonState mutex!
            let res = client.lock().init_vault(&password);
            password.zeroize();
            match res {
                Ok(()) => {
                    let queried = query_device(&client);
                    let mut st = state.lock();
                    if let Some((dev_st, entries)) = queried {
                        st.device_status = Some(dev_st);
                        st.entries = entries;
                    }
                    st.log("Vault initialized successfully.");
                    st.start_session_timer();
                    if auto_mount {
                        if let Err(e) = st.ensure_fuse_mounted(true) {
                            return IpcResponse::Err { error: e };
                        }
                    }
                    st.sync_fs_usage();
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some("Vault initialized and unlocked.".into()),
                    }
                }
                Err(e) => IpcResponse::Err {
                    error: e.to_string(),
                },
            }
        }

        IpcRequest::UnlockAndMount {
            mut password,
            mount,
            mount_point,
        } => {
            let client = {
                let mut st = state.lock();
                if let Some(mp) = mount_point {
                    if !mp.trim().is_empty() {
                        let changed = st.config.configured_mount_point() != Some(mp.trim());
                        st.config.set_mount_point(mp);
                        let _ = st.config.save();
                        if changed {
                            st.unmount_if_mounted();
                        }
                    }
                }
                st.client.clone()
            };
            let Some(client) = client else {
                password.zeroize();
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            // Run PBKDF2 on ESP32 WITHOUT holding DaemonState mutex!
            let res = client.lock().unlock(&password);
            password.zeroize();
            let queried = query_device(&client);

            let mut st = state.lock();
            if let Some((dev_st, entries)) = queried {
                st.device_status = Some(dev_st);
                st.entries = entries;
            }
            match res {
                Ok(()) => {
                    st.log("Vault unlocked.");
                    st.start_session_timer();
                    if mount {
                        if let Err(e) = st.ensure_fuse_mounted(true) {
                            return IpcResponse::Err { error: e };
                        }
                    }
                    st.sync_fs_usage();
                    let msg = if mount {
                        format!(
                            "Unlocked and mounted at {}",
                            st.config.configured_mount_point().unwrap_or("")
                        )
                    } else {
                        "Vault unlocked.".into()
                    };
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some(msg),
                    }
                }
                Err(e) => IpcResponse::Err {
                    error: e.to_string(),
                },
            }
        }

        IpcRequest::Mount { mount_point } => {
            let mut st = state.lock();
            if let Some(mp) = mount_point {
                if !mp.trim().is_empty() {
                    let changed = st.config.configured_mount_point() != Some(mp.trim());
                    st.config.set_mount_point(mp);
                    let _ = st.config.save();
                    if changed {
                        st.unmount_if_mounted();
                    }
                }
            }
            match st.ensure_fuse_mounted(true) {
                Ok(()) => IpcResponse::Ok {
                    snapshot: st.snapshot(),
                    message: Some(format!(
                        "Mounted at {}",
                        st.config.configured_mount_point().unwrap_or("")
                    )),
                },
                Err(e) => IpcResponse::Err { error: e },
            }
        }

        IpcRequest::Unmount => {
            let mut st = state.lock();
            st.unmount_if_mounted();
            IpcResponse::Ok {
                snapshot: st.snapshot(),
                message: Some("Unmounted.".into()),
            }
        }

        IpcRequest::Lock => {
            let client = {
                let mut st = state.lock();
                if let Some(ref m) = st.mounted {
                    m.mark_locked();
                }
                st.session_expires_at = None;
                st.client.clone()
            };
            if let Some(ref c) = client {
                let _ = c.lock().lock();
            }
            let queried = client.as_ref().and_then(query_device);
            let mut st = state.lock();
            if let Some((dev_st, entries)) = queried {
                st.device_status = Some(dev_st);
                st.entries = entries;
            } else {
                st.entries.clear();
            }
            st.log("Vault locked and RAM buffers wiped (gatekeeper armed).");
            IpcResponse::Ok {
                snapshot: st.snapshot(),
                message: Some(
                    "Vault locked. Accessing the mount folder will prompt for your password."
                        .into(),
                ),
            }
        }

        IpcRequest::ExtendSession => {
            let mut st = state.lock();
            if st.device_status.as_ref().map(|s| s.state) == Some(VaultState::Unlocked) {
                st.start_session_timer();
                st.log("Session timer extended.");
                IpcResponse::Ok {
                    snapshot: st.snapshot(),
                    message: Some("Session timer extended.".into()),
                }
            } else {
                IpcResponse::Err {
                    error: "Vault is not unlocked".into(),
                }
            }
        }

        IpcRequest::ChangePassword {
            mut old_password,
            mut new_password,
        } => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                old_password.zeroize();
                new_password.zeroize();
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            let res = client.lock().change_password(&old_password, &new_password);
            old_password.zeroize();
            new_password.zeroize();
            match res {
                Ok(()) => {
                    let mut st = state.lock();
                    st.log("Master password changed successfully.");
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some(
                            "Master password changed! All SD files remain intact.".into(),
                        ),
                    }
                }
                Err(e) => IpcResponse::Err {
                    error: e.to_string(),
                },
            }
        }

        IpcRequest::FormatSd { regen_pepper } => {
            let client = {
                let mut st = state.lock();
                st.unmount_if_mounted();
                st.session_expires_at = None;
                st.entries.clear();
                st.client.clone()
            };
            let Some(client) = client else {
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            let res = client.lock().format_sd(regen_pepper);
            let queried = query_device(&client);
            let mut st = state.lock();
            if let Some((dev_st, entries)) = queried {
                st.device_status = Some(dev_st);
                st.entries = entries;
            }
            match res {
                Ok(()) => {
                    st.log("SD card formatted and vault reset.");
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some("SD card formatted. Ready for Setup Wizard.".into()),
                    }
                }
                Err(e) => IpcResponse::Err {
                    error: e.to_string(),
                },
            }
        }

        IpcRequest::Mkdir { path } => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let clean = path.trim_matches('/').to_string();
            let res = client.lock().mkdir(&clean, 0o700, now);
            match res {
                Ok(()) => {
                    let queried = query_device(&client);
                    let mut st = state.lock();
                    if let Some((dev_st, entries)) = queried {
                        st.device_status = Some(dev_st);
                        st.entries = entries;
                    }
                    st.sync_fs_usage();
                    st.log(format!("Created directory: {}", clean));
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some(format!("Directory '{}' created.", clean)),
                    }
                }
                Err(e) => IpcResponse::Err {
                    error: e.to_string(),
                },
            }
        }

        IpcRequest::Delete { path } => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            let clean = path.trim_matches('/').to_string();
            let res = client.lock().delete(&clean);
            match res {
                Ok(()) => {
                    let queried = query_device(&client);
                    let mut st = state.lock();
                    if let Some((dev_st, entries)) = queried {
                        st.device_status = Some(dev_st);
                        st.entries = entries;
                    }
                    st.sync_fs_usage();
                    st.log(format!("Deleted entry: {}", clean));
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some(format!("Deleted '{}'.", clean)),
                    }
                }
                Err(e) => IpcResponse::Err {
                    error: e.to_string(),
                },
            }
        }
    }
}

fn verify_peer_uid(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return false;
    }
    let my_uid = unsafe { libc::geteuid() };
    cred.uid == my_uid
}

fn handle_ipc_client(stream: UnixStream, state: Arc<Mutex<DaemonState>>) {
    if !verify_peer_uid(&stream) {
        log::warn!("Rejected IPC connection from unauthorized UID.");
        return;
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
        line.zeroize();
        return;
    }
    let parsed = serde_json::from_str::<IpcRequest>(&line);
    line.zeroize();
    let resp = match parsed {
        Ok(req) => process_request(&state, req),
        Err(e) => IpcResponse::Err {
            error: format!("Invalid IPC request: {}", e),
        },
    };
    if let Ok(mut out) = serde_json::to_string(&resp) {
        out.push('\n');
        let mut s = stream;
        let _ = s.write_all(out.as_bytes());
        let _ = s.flush();
    }
}

pub fn run_daemon() -> Result<(), String> {
    let sock = socket_path();
    if let Some(parent) = sock.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if sock.exists() {
        let _ = std::fs::remove_file(&sock);
    }

    let listener =
        UnixListener::bind(&sock).map_err(|e| format!("Failed to bind {}: {}", sock.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
    }
    log::info!(
        "ESP-Vault daemon listening on {} (mode 0600, SO_PEERCRED enforced)",
        sock.display()
    );

    let state = Arc::new(Mutex::new(DaemonState::new()));

    // Background polling loop: NEVER holds `DaemonState` mutex while probing serial ports!
    let poll_state = Arc::clone(&state);
    std::thread::spawn(move || {
        let mut port_cache = PortCache::new(poll_state.lock().cached_port.clone());
        let mut last_heartbeat = Instant::now();

        loop {
            // Step 1: Fast state check under brief lock (<0.05ms)
            let (connected_port, connected_client, expired_client, missing_status_client, port_mode, cached) = {
                let mut st = poll_state.lock();
                let expired = if let Some(exp) = st.session_expires_at {
                    if Instant::now() >= exp {
                        st.log("Session timeout reached — locking vault (FUSE gatekeeper remains armed).");
                        if let Some(ref m) = st.mounted {
                            m.mark_locked();
                        }
                        st.session_expires_at = None;
                        st.client.clone()
                    } else {
                        None
                    }
                } else {
                    None
                };

                let missing_st = if st.client.is_some() && st.device_status.is_none() {
                    st.client.clone()
                } else {
                    None
                };

                (
                    st.resolved_port.clone(),
                    st.client.clone(),
                    expired,
                    missing_st,
                    st.config.port_mode.clone(),
                    st.cached_port.clone(),
                )
            };

            // Step 2: Handle session timeout lock outside `DaemonState` mutex
            if let Some(c) = expired_client {
                let _ = c.lock().lock();
                if let Some((dev_st, entries)) = query_device(&c) {
                    let mut st = poll_state.lock();
                    st.device_status = Some(dev_st);
                    st.entries = entries;
                }
            }

            // Step 3: If connected, check physical unplug or missing initial status
            if let Some(port) = connected_port {
                let ports = list_serial_ports();
                if !ports.contains(&port) {
                    let mut st = poll_state.lock();
                    st.log(format!("Device on {} disconnected.", port));
                    st.disconnect_internal(false);
                    let _ = port_cache.scan_diff();
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }

                if let Some(c) = missing_status_client {
                    if let Some((dev_st, entries)) = query_device(&c) {
                        let mut st = poll_state.lock();
                        st.device_status = Some(dev_st);
                        st.entries = entries;
                        st.sync_fs_usage();
                    }
                }

                {
                    let mut st = poll_state.lock();
                    if !st.prompted_for_current_connection
                        && st.device_status.as_ref().map(|s| s.state) == Some(VaultState::Locked)
                    {
                        if st.config.configured_mount_point().is_some() {
                            let _ = st.ensure_fuse_mounted(false);
                        }
                        if st.config.auto_mount_on_connect {
                            st.prompted_for_current_connection = true;
                            let ctrl = st.mounted.as_ref().map(|m| Arc::clone(m.control()));
                            if try_spawn_unlock_prompt(Arc::clone(&st.prompt_gate), false, ctrl) {
                                st.log("Launching password unlock prompt...");
                            }
                        }
                    }
                }

                // Lightweight non-blocking heartbeat & hardware lock-button sync:
                // - While unlocked: poll RAM-cached GET_STATUS (~0.5ms) every 1s so pressing
                //   the external hardware Lock button on ESP32 immediately wipes host FUSE RAM
                //   and arms the locked gatekeeper.
                // - While locked: send a lightweight PING every 4s to keep WS2812B LED 0 active.
                let is_unlocked = {
                    let st = poll_state.lock();
                    st.device_status.as_ref().map(|s| s.state) == Some(VaultState::Unlocked)
                        || st
                            .mounted
                            .as_ref()
                            .map(|m| m.control().is_unlocked())
                            .unwrap_or(false)
                };
                let poll_interval = if is_unlocked {
                    Duration::from_secs(1)
                } else {
                    Duration::from_secs(4)
                };
                if last_heartbeat.elapsed() >= poll_interval {
                    last_heartbeat = Instant::now();
                    if let Some(ref c) = connected_client {
                        if let Some(mut guard) = c.try_lock() {
                            if is_unlocked {
                                if let Ok(dev_st) = guard.get_status() {
                                    if dev_st.state != VaultState::Unlocked {
                                        let mut st = poll_state.lock();
                                        if let Some(ref m) = st.mounted {
                                            m.mark_locked();
                                        }
                                        st.session_expires_at = None;
                                        st.entries.clear();
                                        st.device_status = Some(dev_st);
                                        st.log("Vault locked via hardware button on ESP32 (RAM buffers wiped, gatekeeper armed).");
                                    }
                                }
                            } else {
                                let _ = guard.ping();
                            }
                        }
                    }
                }

                std::thread::sleep(Duration::from_millis(450));
                continue;
            }

            // Step 4: Disconnected — discover ESP-Vault completely outside `DaemonState` mutex!
            port_cache.set_cached_vault_port(cached);
            let discovered = match port_mode {
                PortMode::Auto => port_cache.discover_esp_vault(false),
                PortMode::Manual(p) => {
                    let diff = port_cache.scan_diff();
                    if diff.all.contains(&p) {
                        VaultClient::open_fast(&p).ok()
                    } else {
                        None
                    }
                }
            };

            if let Some((client, info)) = discovered {
                let (client, dev_st, entries) = prepare_client(client);
                let mut st = poll_state.lock();
                if st.client.is_none() {
                    st.attach_discovered(client, info, dev_st, entries);
                }
            }

            std::thread::sleep(Duration::from_millis(300));
        }
    });

    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let st = Arc::clone(&state);
                std::thread::spawn(move || handle_ipc_client(stream, st));
            }
            Err(e) => {
                log::warn!("IPC accept error: {}", e);
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Ok(())
}
