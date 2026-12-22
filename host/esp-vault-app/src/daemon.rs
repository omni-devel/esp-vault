use chrono::Local;
use esp_vault_core::{
    hex_decode, hex_encode, list_serial_ports, socket_path, DaemonSnapshot, DeviceInfo,
    DeviceStatus, IpcRequest, IpcResponse, ParsedIndex, PortCache, PortMode, VaultClient,
    VaultConfig, VaultEntry, VaultState, VaultVolume,
};
use esp_vault_fuse::{FsControl, MountedVault};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zeroize::Zeroize;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

/// Injects live Wayland/X11 session variables into spawned GUI child processes.
/// Returns false when no usable graphical display is available yet (e.g., during
/// early login before gnome-shell finishes starting `graphical-session.target` or
/// when `/tmp/.X11-unix/X0` belongs to GDM rather than the logged-in user).
fn apply_graphical_env(cmd: &mut std::process::Command) -> bool {
    use std::os::unix::fs::MetadataExt;

    // If systemd --user is actively starting the graphical session (mid-login),
    // wait until it finishes rather than spawning a prompt that cannot be shown.
    if let Ok(out) = std::process::Command::new("systemctl")
        .args(["--user", "is-active", "graphical-session.target"])
        .output()
    {
        let st = String::from_utf8_lossy(&out.stdout);
        if st.trim() == "activating" {
            return false;
        }
    }

    let mut wayland_name: Option<String> = std::env::var("WAYLAND_DISPLAY").ok();
    let mut display_name: Option<String> = std::env::var("DISPLAY").ok();
    let uid = unsafe { libc::geteuid() };
    let runtime_dir =
        std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", uid));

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
                            wayland_name = Some(v.to_string());
                        }
                        if k == "DISPLAY" {
                            display_name = Some(v.to_string());
                        }
                    }
                }
            }
        }
    }
    cmd.env("XDG_RUNTIME_DIR", &runtime_dir);

    let socket_owned_by_user = |p: &std::path::Path| -> bool {
        std::fs::metadata(p).map(|m| m.uid() == uid).unwrap_or(false)
    };

    let mut has_wayland = wayland_name
        .as_deref()
        .map(|w| {
            let p = std::path::Path::new(&runtime_dir).join(w);
            socket_owned_by_user(&p) || socket_owned_by_user(&std::path::Path::new("/tmp").join(w))
        })
        .unwrap_or(false);
    if !has_wayland {
        for candidate in ["wayland-0", "wayland-1"] {
            let p = std::path::Path::new(&runtime_dir).join(candidate);
            if socket_owned_by_user(&p) {
                cmd.env("WAYLAND_DISPLAY", candidate);
                has_wayland = true;
                break;
            }
        }
    }
    if !has_wayland {
        cmd.env_remove("WAYLAND_DISPLAY");
    }

    let mut has_x11 = display_name
        .as_deref()
        .and_then(|d| d.strip_prefix(':'))
        .and_then(|d| d.split('.').next())
        .map(|n| std::path::Path::new(&format!("/tmp/.X11-unix/X{}", n)).exists())
        .unwrap_or(false);
    // Only fall back to `:0` if the socket is owned by THIS user (never GDM's `:0`!).
    if !has_x11 && socket_owned_by_user(std::path::Path::new("/tmp/.X11-unix/X0")) {
        cmd.env("DISPLAY", ":0");
        has_x11 = true;
    }
    if !has_x11 {
        cmd.env_remove("DISPLAY");
    }

    has_wayland || has_x11
}

/// Ensures at most ONE `unlock-prompt` dialog is open at any time, with a brief cooldown after cancel
/// and shared wakeup across all mounted FUSE gatekeepers.
#[derive(Default)]
struct PromptGate {
    cooldown_until: Option<Instant>,
    prompt_open: AtomicBool,
    controls: Vec<std::sync::Weak<FsControl>>,
}

impl PromptGate {
    fn register_control(&mut self, ctrl: &Arc<FsControl>) {
        self.controls.retain(|w| w.strong_count() > 0);
        if !self.controls.iter().any(|w| {
            w.upgrade()
                .map(|c| Arc::ptr_eq(&c, ctrl))
                .unwrap_or(false)
        }) {
            self.controls.push(Arc::downgrade(ctrl));
        }
    }

    fn cancel_all_locked_waiters(&mut self) {
        self.controls.retain(|w| {
            if let Some(ctrl) = w.upgrade() {
                if !ctrl.is_unlocked() {
                    ctrl.cancel_waiters();
                }
                true
            } else {
                false
            }
        });
    }
}

/// Launches `unlock-prompt` if not already open.
/// Returns `true` if a prompt window is now visible (either newly spawned or already open),
/// or `false` if suppressed by post-cancel cooldown, missing graphical session, or spawn error.
fn try_spawn_unlock_prompt(
    gate_arc: Arc<Mutex<PromptGate>>,
    respect_cooldown: bool,
    controls: Vec<Arc<FsControl>>,
) -> bool {
    {
        let mut gate = gate_arc.lock();
        for c in &controls {
            gate.register_control(c);
        }
        if gate.prompt_open.load(Ordering::Acquire) {
            return true; // Already open — frozen FUSE callers should wait for it
        }
        if respect_cooldown {
            if let Some(until) = gate.cooldown_until {
                if Instant::now() < until {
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
    if !apply_graphical_env(&mut cmd) {
        // No Wayland/X11 display available yet (e.g., login is still starting).
        // Do not spawn a doomed GUI process; callers fail fast and can retry later.
        gate_arc.lock().prompt_open.store(false, Ordering::Release);
        return false;
    }

    let spawned_at = Instant::now();
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let status = child.wait().ok();
                let quick_fail = spawned_at.elapsed() < Duration::from_secs(2)
                    && status.map(|s| !s.success()).unwrap_or(false);
                let cooldown = if quick_fail {
                    log::warn!(
                        "unlock-prompt exited immediately with error (display not ready?); backing off 5s"
                    );
                    Duration::from_secs(5)
                } else {
                    Duration::from_secs(2)
                };
                let mut gate = gate_arc.lock();
                gate.prompt_open.store(false, Ordering::Release);
                gate.cooldown_until = Some(Instant::now() + cooldown);
                // If the user closed/cancelled the dialog without unlocking (or GUI failed),
                // wake all frozen FUSE operations across ALL volumes so they return EACCES.
                gate.cancel_all_locked_waiters();
            });
            true
        }
        Err(e) => {
            log::warn!("Failed to launch unlock prompt: {}", e);
            let mut gate = gate_arc.lock();
            gate.prompt_open.store(false, Ordering::Release);
            gate.cooldown_until = Some(Instant::now() + Duration::from_secs(3));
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
    mounted: HashMap<String, MountedVault>,
    prompt_gate: Arc<Mutex<PromptGate>>,
    session_expires_at: Option<Instant>,
    volumes: Vec<VaultVolume>,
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
            mounted: HashMap::new(),
            prompt_gate: Arc::new(Mutex::new(PromptGate::default())),
            session_expires_at: None,
            volumes: Vec::new(),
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

    fn all_controls(&self) -> Vec<Arc<FsControl>> {
        self.mounted
            .values()
            .map(|m| Arc::clone(m.control()))
            .collect()
    }

    fn any_unlocked_mount(&self) -> bool {
        self.mounted.values().any(|m| m.control().is_unlocked())
    }

    fn any_io_active(&self) -> bool {
        self.mounted.values().any(|m| m.control().is_io_active())
    }

    fn latest_io_unix(&self) -> u64 {
        self.mounted
            .values()
            .map(|m| m.control().last_io_unix())
            .max()
            .unwrap_or(0)
    }

    fn latest_io_generation(&self) -> u64 {
        self.mounted
            .values()
            .map(|m| m.control().io_generation())
            .max()
            .unwrap_or(0)
    }

    /// Resets the sliding session timeout to the full configured duration after
    /// any vault I/O operation (read, write, metadata change, etc.).
    fn refresh_session_timer(&mut self) {
        if self.session_expires_at.is_some() {
            self.start_session_timer();
        }
    }

    fn mark_all_locked(&self) {
        for m in self.mounted.values() {
            m.mark_locked();
        }
    }

    fn snapshot(&self) -> DaemonSnapshot {
        let session_remaining_secs = self
            .session_expires_at
            .map(|exp| exp.saturating_duration_since(Instant::now()).as_secs());
        let mut mounted_volumes: Vec<String> = self
            .mounted
            .iter()
            .filter(|(_, m)| m.control().is_unlocked())
            .map(|(k, _)| k.clone())
            .collect();
        mounted_volumes.sort();

        let primary_mount = mounted_volumes
            .first()
            .and_then(|vid| self.config.mount_point_for(vid).map(str::to_string))
            .or_else(|| self.config.mount_point.clone());

        DaemonSnapshot {
            daemon_running: true,
            connected: self.client.is_some(),
            port_mode: self.config.port_mode.clone(),
            resolved_port: self.resolved_port.clone(),
            cached_port: self.cached_port.clone(),
            available_ports: list_serial_ports(),
            device_info: self.device_info.clone(),
            device_status: self.device_status.clone(),
            mounted: !mounted_volumes.is_empty(),
            mount_point: primary_mount,
            volumes: self.volumes.clone(),
            volume_mounts: self.config.volume_mounts.clone(),
            mounted_volumes,
            session_timeout_minutes: self.config.session_timeout_minutes,
            session_remaining_secs,
            entries: self.entries.clone(),
            recent_logs: self.logs.clone(),
        }
    }

    fn sync_fs_usage(&self) {
        if let Some(ref st) = self.device_status {
            for m in self.mounted.values() {
                m.control()
                    .update_sd_usage(st.sd_total_bytes, st.sd_used_bytes);
            }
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

    fn unmount_volume(&mut self, vol_id: &str) {
        if let Some(m) = self.mounted.remove(vol_id) {
            let p = m.mountpoint().display().to_string();
            m.unmount();
            self.log(format!("Unmounted FUSE filesystem at {}", p));
        }
    }

    fn unmount_all(&mut self) {
        let drained: Vec<(String, MountedVault)> = self.mounted.drain().collect();
        for (_, m) in drained {
            let p = m.mountpoint().display().to_string();
            m.unmount();
            self.log(format!("Unmounted FUSE filesystem at {}", p));
        }
    }

    fn disconnect_internal(&mut self, lock_device: bool) {
        self.unmount_all();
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
        self.volumes.clear();
        self.entries.clear();
        self.prompted_for_current_connection = false;
    }

    fn attach_discovered(
        &mut self,
        client: VaultClient,
        info: DeviceInfo,
        status: Option<DeviceStatus>,
        parsed: ParsedIndex,
    ) {
        let port = client.port_name().to_string();
        self.config.cached_port = Some(port.clone());
        let _ = self.config.save();
        self.cached_port = Some(port.clone());

        self.resolved_port = Some(port.clone());
        self.device_info = Some(info.clone());
        self.device_status = status.clone();
        self.volumes = parsed.volumes;
        self.entries = parsed.entries;
        self.client = Some(Arc::new(Mutex::new(client)));
        self.prompted_for_current_connection = false;

        self.log(format!(
            "Connected to {} (FW v{}) on {}",
            info.board_name, info.firmware_version, port
        ));

        if let Some(st) = status {
            if st.state == VaultState::Locked {
                self.arm_locked_gatekeepers();
                if self.config.auto_mount_on_connect {
                    let ctrls = self.all_controls();
                    if try_spawn_unlock_prompt(Arc::clone(&self.prompt_gate), false, ctrls) {
                        self.prompted_for_current_connection = true;
                        self.log("Launching password unlock prompt...");
                    }
                }
            } else if st.state == VaultState::Unlocked && self.config.auto_mount_on_connect {
                let _ = self.mount_all_mapped_volumes(true);
            }
        }
        self.sync_fs_usage();
    }

    /// Arms locked FUSE gatekeepers for every locally configured volume mount path
    /// so accessing any of them triggers the unlock prompt and freezes cleanly until unlock.
    fn arm_locked_gatekeepers(&mut self) {
        let mappings: Vec<(String, String)> = self
            .config
            .volume_mounts
            .iter()
            .filter(|(_, p)| !p.trim().is_empty())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (vol_id, path) in mappings {
            if let Err(e) = self.mount_volume_at(&vol_id, &path, false) {
                self.log(format!("Gatekeeper FUSE mount failed for {}: {}", path, e));
            }
        }
    }

    fn mount_volume(&mut self, vol_id: &str, unlocked: bool) -> Result<(), String> {
        let path = if vol_id.is_empty() {
            self.config
                .mount_point_for("")
                .or_else(|| self.config.configured_mount_point())
                .map(str::to_string)
                .ok_or_else(|| "No mount directory configured on this computer yet.".to_string())?
        } else {
            self.config
                .mount_point_for(vol_id)
                .map(str::to_string)
                .ok_or_else(|| format!("No local mount directory assigned for volume '{}'.", vol_id))?
        };
        self.mount_volume_at(vol_id, &path, unlocked)
    }

    fn mount_volume_at(
        &mut self,
        vol_id: &str,
        mp_str: &str,
        unlocked: bool,
    ) -> Result<(), String> {
        let mp = PathBuf::from(mp_str.trim());
        if let Some(existing) = self.mounted.get(vol_id) {
            if existing.mountpoint() == mp.as_path() {
                self.sync_fs_usage();
                if unlocked {
                    existing.control().preload_entries(self.entries.clone());
                    existing.mark_unlocked();
                    self.start_session_timer();
                } else {
                    existing.mark_locked();
                }
                return Ok(());
            } else {
                self.unmount_volume(vol_id);
            }
        }

        let Some(client) = self.client.clone() else {
            return Err("No device connected".into());
        };
        let control = Arc::new(FsControl::new(unlocked));
        if let Some(ref st) = self.device_status {
            control.update_sd_usage(st.sd_total_bytes, st.sd_used_bytes);
        }
        if unlocked {
            control.preload_entries(self.entries.clone());
        }

        self.prompt_gate.lock().register_control(&control);

        let cb_control = Arc::clone(&control);
        let cb_gate = Arc::clone(&self.prompt_gate);

        let on_locked_access: esp_vault_fuse::fs::UnlockCallback = Arc::new(move || {
            if cb_control.is_unlocked() {
                return true;
            }
            let visible = try_spawn_unlock_prompt(
                Arc::clone(&cb_gate),
                true,
                vec![Arc::clone(&cb_control)],
            );
            if !visible {
                cb_control.cancel_waiters();
            }
            visible
        });

        let scope_id = if vol_id.is_empty() {
            None
        } else {
            Some(vol_id.to_string())
        };
        match MountedVault::mount_with_control(
            client,
            mp.clone(),
            scope_id,
            control,
            Some(on_locked_access),
        ) {
            Ok(m) => {
                self.mounted.insert(vol_id.to_string(), m);
                if unlocked {
                    self.start_session_timer();
                    self.log(format!("Mounted encrypted volume '{}' at {}", vol_id, mp.display()));
                } else {
                    self.log(format!(
                        "Armed locked FUSE gatekeeper at {}",
                        mp.display()
                    ));
                }
                Ok(())
            }
            Err(e) => Err(format!("FUSE mount failed at {}: {}", mp.display(), e)),
        }
    }

    fn mount_all_mapped_volumes(&mut self, unlocked: bool) -> Vec<String> {
        // Unmount any stale gatekeeper whose volume ID is not present on this ESP32
        let valid_ids: std::collections::HashSet<String> =
            self.volumes.iter().map(|v| v.id.clone()).collect();
        let stale: Vec<String> = self
            .mounted
            .keys()
            .filter(|k| !valid_ids.contains(*k))
            .cloned()
            .collect();
        for sid in stale {
            self.unmount_volume(&sid);
        }

        let mut errs = Vec::new();
        let vol_ids: Vec<String> = self.volumes.iter().map(|v| v.id.clone()).collect();
        for vid in vol_ids {
            let has_path = if vid.is_empty() {
                self.config.mount_point_for("").is_some()
                    || self.config.configured_mount_point().is_some()
            } else {
                self.config.mount_point_for(&vid).is_some()
            };
            if has_path {
                if let Err(e) = self.mount_volume(&vid, unlocked) {
                    errs.push(e);
                }
            }
        }
        errs
    }
}

/// Fetches device status + index using `client` mutex WITHOUT holding `DaemonState` mutex.
fn query_device(client: &Arc<Mutex<VaultClient>>) -> Option<(DeviceStatus, ParsedIndex)> {
    let mut c = client.lock();
    let st = c.get_status().ok()?;
    let parsed = if st.state == VaultState::Unlocked {
        c.list_index().ok()?
    } else {
        ParsedIndex::default()
    };
    Some((st, parsed))
}

/// Probes a candidate port and fetches its initial status completely outside `DaemonState` lock.
fn prepare_client(mut client: VaultClient) -> (VaultClient, Option<DeviceStatus>, ParsedIndex) {
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if now_unix > 0 {
        let _ = client.set_time(now_unix);
    }
    let mut status = None;
    for _ in 0..3 {
        if let Ok(st) = client.get_status() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let mut parsed = ParsedIndex::default();
    if status.as_ref().map(|s| s.state) == Some(VaultState::Unlocked) {
        match client.list_index() {
            Ok(p) => parsed = p,
            Err(e) => {
                log::warn!(
                    "Failed to read vault index during connect ({}); will retry in background",
                    e
                );
                status = None;
            }
        }
    }
    (client, status, parsed)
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
            } else if st.any_unlocked_mount() {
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
                if let Some((dev_st, parsed)) = query_device(&client) {
                    let mut st = state.lock();
                    st.device_status = Some(dev_st);
                    st.volumes = parsed.volumes;
                    st.entries = parsed.entries;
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
                let (c, dev_st, parsed) = prepare_client(c);
                let mut st = state.lock();
                if st.client.is_none() {
                    st.attach_discovered(c, info, dev_st, parsed);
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
                    let (c, dev_st, parsed) = prepare_client(c);
                    let mut st = state.lock();
                    st.attach_discovered(c, info, dev_st, parsed);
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
            volume_label,
        } => {
            let client = { state.lock().client.clone() };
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
                    let mut queried = query_device(&client);
                    // Optionally rename the initial default volume if the wizard specified a custom label
                    if let (Some((_, ref parsed)), Some(lbl)) = (&queried, volume_label.as_deref()) {
                        let lbl = lbl.trim();
                        if !lbl.is_empty() && lbl != "Default Vault" {
                            if let Some(first_vol) = parsed.volumes.first() {
                                if !first_vol.id.is_empty() {
                                    let _ = client.lock().rename_volume(&first_vol.id, lbl);
                                    queried = query_device(&client);
                                }
                            }
                        }
                    }

                    let mut st = state.lock();
                    if let Some((dev_st, parsed)) = queried {
                        st.device_status = Some(dev_st);
                        st.volumes = parsed.volumes;
                        st.entries = parsed.entries;
                    }
                    if let Some(mp) = mount_point {
                        let mp_trim = mp.trim();
                        if !mp_trim.is_empty() {
                            if let Some(first_vol) = st.volumes.first().cloned() {
                                if !first_vol.id.is_empty() {
                                    st.config.set_volume_mount(&first_vol.id, mp_trim);
                                } else {
                                    st.config.set_mount_point(mp_trim);
                                }
                            } else {
                                st.config.set_mount_point(mp_trim);
                            }
                            let _ = st.config.save();
                        }
                    }
                    st.log("Vault initialized successfully.");
                    st.start_session_timer();
                    if auto_mount {
                        let errs = st.mount_all_mapped_volumes(true);
                        if !errs.is_empty() {
                            return IpcResponse::Err {
                                error: errs.join("; "),
                            };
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
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                password.zeroize();
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            // Run PBKDF2 on ESP32 WITHOUT holding DaemonState mutex. Retry across
            // transient UART glitches and automatic baud recovery after a device reset.
            let mut success: Option<(DeviceStatus, ParsedIndex)> = None;
            let mut last_error: Option<String> = None;
            let mut unlocked = false;
            for attempt in 0..3 {
                let mut fatal_auth = false;
                {
                    let mut c = client.lock();
                    if attempt == 0 {
                        let _ = c.recover_link();
                    }
                    if !unlocked {
                        match c.unlock(&password) {
                            Ok(()) => unlocked = true,
                            Err(esp_vault_core::VaultError::AuthFailed) => {
                                last_error = Some("Invalid master password".into());
                                fatal_auth = true;
                            }
                            Err(e) => last_error = Some(e.to_string()),
                        }
                    }
                }
                if fatal_auth {
                    break;
                }
                if unlocked {
                    if let Some((dev_st, parsed)) = query_device(&client) {
                        if dev_st.state == VaultState::Unlocked {
                            success = Some((dev_st, parsed));
                            break;
                        }
                        unlocked = false;
                        last_error = Some(format!(
                            "ESP32 reset or locked while transferring the vault index (state={:?})",
                            dev_st.state
                        ));
                    } else {
                        last_error = Some("Timeout waiting for encrypted index from ESP32".into());
                    }
                }
                if attempt < 2 {
                    let mut c = client.lock();
                    if !c.step_down_baud() {
                        let _ = c.recover_link();
                    }
                    drop(c);
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
            password.zeroize();
            let mut st = state.lock();
            let Some((dev_st, parsed)) = success else {
                return IpcResponse::Err {
                    error: last_error.unwrap_or_else(|| "Vault unlock failed".into()),
                };
            };
            {
                {
                    st.device_status = Some(dev_st);
                    st.volumes = parsed.volumes;
                    st.entries = parsed.entries;

                    // Legacy fallback if caller passed a single mount_point and there is 1 unmapped volume
                    if let Some(mp) = mount_point {
                        let mp_trim = mp.trim();
                        if !mp_trim.is_empty() && st.volumes.len() == 1 {
                            let vid = st.volumes[0].id.clone();
                            if vid.is_empty() {
                                st.config.set_mount_point(mp_trim);
                                let _ = st.config.save();
                            } else if st.config.mount_point_for(&vid).is_none() {
                                st.config.set_volume_mount(&vid, mp_trim);
                                let _ = st.config.save();
                            }
                        }
                    }

                    // Clean up leftover legacy empty-ID mapping once device is on v2.0 volumes
                    let has_v2_vols = st.volumes.iter().any(|v| !v.id.is_empty());
                    if has_v2_vols {
                        if let Some(legacy_p) = st.config.volume_mounts.remove("") {
                            st.unmount_volume("");
                            if st.config.mount_point.is_none() && !legacy_p.trim().is_empty() {
                                st.config.mount_point = Some(legacy_p);
                            }
                            let _ = st.config.save();
                        }
                    }

                    st.log("Vault unlocked.");
                    st.start_session_timer();
                    if mount {
                        let errs = st.mount_all_mapped_volumes(true);
                        if !errs.is_empty() {
                            st.log(format!("Mount warnings: {}", errs.join("; ")));
                        }
                    }
                    st.sync_fs_usage();
                    let mounted_cnt = st
                        .mounted
                        .values()
                        .filter(|m| m.control().is_unlocked())
                        .count();
                    let unmapped_cnt = st
                        .volumes
                        .iter()
                        .filter(|v| !v.id.is_empty() && st.config.mount_point_for(&v.id).is_none())
                        .count();
                    let msg = if unmapped_cnt > 0 {
                        format!(
                            "Vault unlocked. {} volume(s) need local mount points.",
                            unmapped_cnt
                        )
                    } else if mounted_cnt > 0 {
                        format!("Unlocked and mounted {} volume(s).", mounted_cnt)
                    } else {
                        "Vault unlocked.".into()
                    };
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some(msg),
                    }
                }
            }
        }

        IpcRequest::Mount { mount_point } => {
            let mut st = state.lock();
            if let Some(mp) = mount_point {
                let mp_trim = mp.trim();
                if !mp_trim.is_empty() && st.volumes.len() == 1 {
                    let vid = st.volumes[0].id.clone();
                    if vid.is_empty() {
                        st.config.set_mount_point(mp_trim);
                    } else {
                        st.config.set_volume_mount(&vid, mp_trim);
                    }
                    let _ = st.config.save();
                }
            }
            let errs = st.mount_all_mapped_volumes(true);
            if errs.is_empty() {
                IpcResponse::Ok {
                    snapshot: st.snapshot(),
                    message: Some("Mounted configured volumes.".into()),
                }
            } else {
                IpcResponse::Err {
                    error: errs.join("; "),
                }
            }
        }

        IpcRequest::MountAll => {
            let mut st = state.lock();
            let errs = st.mount_all_mapped_volumes(true);
            if errs.is_empty() {
                IpcResponse::Ok {
                    snapshot: st.snapshot(),
                    message: Some("Mounted all configured volumes.".into()),
                }
            } else {
                IpcResponse::Err {
                    error: errs.join("; "),
                }
            }
        }

        IpcRequest::MountVolume { volume_id } => {
            let mut st = state.lock();
            match st.mount_volume(&volume_id, true) {
                Ok(()) => IpcResponse::Ok {
                    snapshot: st.snapshot(),
                    message: Some("Volume mounted.".into()),
                },
                Err(e) => IpcResponse::Err { error: e },
            }
        }

        IpcRequest::UnmountVolume { volume_id } => {
            let mut st = state.lock();
            st.unmount_volume(&volume_id);
            IpcResponse::Ok {
                snapshot: st.snapshot(),
                message: Some("Volume unmounted.".into()),
            }
        }

        IpcRequest::SetVolumeMount {
            volume_id,
            mount_point,
            mount_now,
        } => {
            let mut st = state.lock();
            st.unmount_volume(&volume_id);
            match mount_point.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => {
                    // Clean up any leftover legacy empty-key mapping when assigning a v2 volume
                    if !volume_id.is_empty()
                        && st.config.volume_mounts.get("").map(|s| s.trim()) == Some(p)
                    {
                        st.unmount_volume("");
                        st.config.remove_volume_mount("");
                    }
                    st.config.set_volume_mount(&volume_id, p);
                    // Clear legacy single mount_point hint once user explicitly migrates to v2 volume_mounts
                    if st.config.mount_point.as_deref().map(str::trim) == Some(p) {
                        st.config.mount_point = None;
                    }
                }
                None => {
                    st.config.remove_volume_mount(&volume_id);
                }
            }
            let _ = st.config.save();

            let is_unlocked =
                st.device_status.as_ref().map(|s| s.state) == Some(VaultState::Unlocked);
            if mount_now && is_unlocked && st.config.mount_point_for(&volume_id).is_some() {
                if let Err(e) = st.mount_volume(&volume_id, true) {
                    return IpcResponse::Err { error: e };
                }
            }
            IpcResponse::Ok {
                snapshot: st.snapshot(),
                message: Some("Mount point updated.".into()),
            }
        }

        IpcRequest::CreateVolume { label, mount_point } => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            let clean_label = label.trim().to_string();
            if clean_label.is_empty() {
                return IpcResponse::Err {
                    error: "Volume label cannot be empty".into(),
                };
            }
            let res = client.lock().create_volume(&clean_label);
            match res {
                Ok(vol_id) => {
                    let queried = query_device(&client);
                    let mut st = state.lock();
                    if let Some((dev_st, parsed)) = queried {
                        st.device_status = Some(dev_st);
                        st.volumes = parsed.volumes;
                        st.entries = parsed.entries;
                    }
                    if let Some(mp) = mount_point.as_deref().map(str::trim).filter(|s| !s.is_empty())
                    {
                        st.config.set_volume_mount(&vol_id, mp);
                        let _ = st.config.save();
                        if let Err(e) = st.mount_volume(&vol_id, true) {
                            st.log(format!("Created volume '{}' ({}) but mount failed: {}", clean_label, vol_id, e));
                            return IpcResponse::Ok {
                                snapshot: st.snapshot(),
                                message: Some(format!(
                                    "Volume '{}' created (ID: {}), mount failed: {}",
                                    clean_label, vol_id, e
                                )),
                            };
                        }
                    }
                    st.log(format!("Created volume '{}' (ID: {})", clean_label, vol_id));
                    st.refresh_session_timer();
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some(format!("Volume '{}' created.", clean_label)),
                    }
                }
                Err(e) => IpcResponse::Err {
                    error: e.to_string(),
                },
            }
        }

        IpcRequest::RenameVolume {
            volume_id,
            new_label,
        } => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            let clean_label = new_label.trim().to_string();
            let res = client.lock().rename_volume(&volume_id, &clean_label);
            match res {
                Ok(()) => {
                    let queried = query_device(&client);
                    let mut st = state.lock();
                    if let Some((dev_st, parsed)) = queried {
                        st.device_status = Some(dev_st);
                        st.volumes = parsed.volumes;
                        st.entries = parsed.entries;
                    }
                    st.log(format!("Renamed volume {} to '{}'", volume_id, clean_label));
                    st.refresh_session_timer();
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some(format!("Volume renamed to '{}'.", clean_label)),
                    }
                }
                Err(e) => IpcResponse::Err {
                    error: e.to_string(),
                },
            }
        }

        IpcRequest::DeleteVolume { volume_id } => {
            let client = {
                let mut st = state.lock();
                st.unmount_volume(&volume_id);
                st.client.clone()
            };
            let Some(client) = client else {
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            let res = client.lock().delete_volume(&volume_id);
            match res {
                Ok(()) => {
                    let queried = query_device(&client);
                    let mut st = state.lock();
                    st.config.remove_volume_mount(&volume_id);
                    let _ = st.config.save();
                    if let Some((dev_st, parsed)) = queried {
                        st.device_status = Some(dev_st);
                        st.volumes = parsed.volumes;
                        st.entries = parsed.entries;
                    }
                    st.sync_fs_usage();
                    st.log(format!("Deleted volume {}", volume_id));
                    st.refresh_session_timer();
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some("Volume and its encrypted files deleted.".into()),
                    }
                }
                Err(e) => IpcResponse::Err {
                    error: e.to_string(),
                },
            }
        }

        IpcRequest::Unmount => {
            let mut st = state.lock();
            st.unmount_all();
            IpcResponse::Ok {
                snapshot: st.snapshot(),
                message: Some("All volumes unmounted.".into()),
            }
        }

        IpcRequest::Lock => {
            let client = {
                let mut st = state.lock();
                st.mark_all_locked();
                st.session_expires_at = None;
                st.client.clone()
            };
            if let Some(ref c) = client {
                let _ = c.lock().lock();
            }
            let queried = client.as_ref().and_then(query_device);
            let mut st = state.lock();
            if let Some((dev_st, parsed)) = queried {
                st.device_status = Some(dev_st);
                st.volumes = parsed.volumes;
                st.entries = parsed.entries;
            } else {
                st.volumes.clear();
                st.entries.clear();
            }
            st.log("Vault locked and RAM buffers wiped (gatekeepers armed).");
            IpcResponse::Ok {
                snapshot: st.snapshot(),
                message: Some(
                    "Vault locked. Accessing any mount folder will prompt for your password."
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
                st.unmount_all();
                st.session_expires_at = None;
                st.volumes.clear();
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
            if let Some((dev_st, parsed)) = queried {
                st.device_status = Some(dev_st);
                st.volumes = parsed.volumes;
                st.entries = parsed.entries;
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
                    if let Some((dev_st, parsed)) = queried {
                        st.device_status = Some(dev_st);
                        st.volumes = parsed.volumes;
                        st.entries = parsed.entries;
                    }
                    st.sync_fs_usage();
                    st.log(format!("Created directory: {}", clean));
                    st.refresh_session_timer();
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
                    if let Some((dev_st, parsed)) = queried {
                        st.device_status = Some(dev_st);
                        st.volumes = parsed.volumes;
                        st.entries = parsed.entries;
                    }
                    st.sync_fs_usage();
                    st.log(format!("Deleted entry: {}", clean));
                    st.refresh_session_timer();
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

        IpcRequest::GetBoardLogs => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            let res = {
                let mut c = client.lock();
                c.get_board_logs()
            };
            match res {
                Ok(logs) => IpcResponse::BoardLogs { logs },
                Err(e) => IpcResponse::Err {
                    error: e.to_string(),
                },
            }
        }

        IpcRequest::ClearBoardLogs => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err {
                    error: "No device connected".into(),
                };
            };
            let res = {
                let mut c = client.lock();
                c.clear_board_logs()
            };
            match res {
                Ok(()) => {
                    let mut st = state.lock();
                    st.log("Cleared board SD logs.");
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some("Board SD logs cleared.".into()),
                    }
                }
                Err(e) => IpcResponse::Err {
                    error: e.to_string(),
                },
            }
        }

        IpcRequest::DisplayGetConfig => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err { error: "No device connected".into() };
            };
            let res = { client.lock().display_get_config() };
            match res {
                Ok(bytes) => IpcResponse::DisplayConfig { config_hex: hex_encode(&bytes) },
                Err(e) => IpcResponse::Err { error: e.to_string() },
            }
        }

        IpcRequest::DisplayApplyConfig { config_hex, persist } => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err { error: "No device connected".into() };
            };
            let bytes = match hex_decode(&config_hex) {
                Ok(b) => b,
                Err(e) => return IpcResponse::Err { error: e.to_string() },
            };
            let res = { client.lock().display_apply_config(&bytes, persist) };
            match res {
                Ok(()) => {
                    let st = state.lock();
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some(if persist { "Display config saved.".into() } else { "Display config applied.".into() }),
                    }
                }
                Err(e) => IpcResponse::Err { error: e.to_string() },
            }
        }

        IpcRequest::DisplayPreview => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err { error: "No device connected".into() };
            };
            let res = { client.lock().display_preview() };
            match res {
                Ok(p) if p.len() >= 4 => {
                    let present = p[0] != 0;
                    let panel = match p[1] { 1 => "SH1106", _ => "SSD1306" }.to_string();
                    let width = p[2] as u32;
                    let height = p[3] as u32;
                    let pixels_hex = hex_encode(&p[4..]);
                    IpcResponse::DisplayPreview { panel, present, width, height, pixels_hex }
                }
                Ok(_) => IpcResponse::Err { error: "Malformed display preview".into() },
                Err(e) => IpcResponse::Err { error: e.to_string() },
            }
        }

        IpcRequest::GalleryList => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err { error: "No device connected".into() };
            };
            let res = { client.lock().gallery_list() };
            match res {
                Ok(list) => IpcResponse::GalleryList { list },
                Err(e) => IpcResponse::Err { error: e.to_string() },
            }
        }

        IpcRequest::GalleryUpload { name, data_hex } => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err { error: "No device connected".into() };
            };
            let bytes = match hex_decode(&data_hex) {
                Ok(b) => b,
                Err(e) => return IpcResponse::Err { error: e.to_string() },
            };
            let res = { client.lock().gallery_upload(&name, &bytes) };
            match res {
                Ok(()) => {
                    let st = state.lock();
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some(format!("Gallery asset '{}' uploaded ({} bytes).", name, bytes.len())),
                    }
                }
                Err(e) => IpcResponse::Err { error: e.to_string() },
            }
        }

        IpcRequest::GalleryDelete { name } => {
            let client = { state.lock().client.clone() };
            let Some(client) = client else {
                return IpcResponse::Err { error: "No device connected".into() };
            };
            let res = { client.lock().gallery_delete(&name) };
            match res {
                Ok(()) => {
                    let st = state.lock();
                    IpcResponse::Ok {
                        snapshot: st.snapshot(),
                        message: Some(format!("Gallery asset '{}' deleted.", name)),
                    }
                }
                Err(e) => IpcResponse::Err { error: e.to_string() },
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

    // Cleanly unmount all FUSE endpoints on SIGTERM / SIGINT (e.g. `systemctl --user restart`)
    // so the next daemon instance never collides with stale mounts held open by file managers.
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGTERM, handle_shutdown_signal as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_shutdown_signal as libc::sighandler_t);
    }
    let sig_state = Arc::clone(&state);
    let sig_sock = sock.clone();
    std::thread::spawn(move || loop {
        if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            log::info!("Shutdown signal received — unmounting all FUSE volumes...");
            {
                let mut st = sig_state.lock();
                st.disconnect_internal(false);
            }
            let _ = std::fs::remove_file(&sig_sock);
            std::process::exit(0);
        }
        std::thread::sleep(Duration::from_millis(80));
    });

    // Background polling loop: NEVER holds `DaemonState` mutex while probing serial ports!
    let poll_state = Arc::clone(&state);
    std::thread::spawn(move || {
        let mut port_cache = PortCache::new(poll_state.lock().cached_port.clone());
        let mut last_heartbeat = Instant::now();
        let mut last_seen_io_unix: u64 = 0;
        let mut last_seen_io_generation: u64 = 0;
        let mut link_failures: u32 = 0;

        loop {
            // Step 1: Fast state check under brief lock (<0.05ms)
            let (connected_port, connected_client, expired_client, missing_status_client, port_mode, cached, _io_active) = {
                let mut st = poll_state.lock();
                let active_io = st.any_io_active();
                let latest_io = st.latest_io_unix();
                let latest_io_gen = st.latest_io_generation();
                if active_io
                    || latest_io > last_seen_io_unix
                    || latest_io_gen != last_seen_io_generation
                {
                    // Sliding session timeout: every completed/ongoing I/O operation
                    // restores the full session duration (even cached or sub-second I/O).
                    last_seen_io_unix = last_seen_io_unix.max(latest_io);
                    last_seen_io_generation = latest_io_gen;
                    st.refresh_session_timer();
                }

                let expired = if let Some(exp) = st.session_expires_at {
                    if Instant::now() >= exp {
                        if active_io {
                            // Never auto-lock mid-transfer!
                            st.start_session_timer();
                            None
                        } else {
                            st.log("Session timeout reached — locking vault (FUSE gatekeepers remain armed).");
                            st.mark_all_locked();
                            st.session_expires_at = None;
                            st.client.clone()
                        }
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
                    active_io,
                )
            };

            // Step 2: Handle session timeout lock outside `DaemonState` mutex
            if let Some(c) = expired_client {
                let _ = c.lock().lock();
                if let Some((dev_st, parsed)) = query_device(&c) {
                    let mut st = poll_state.lock();
                    st.device_status = Some(dev_st);
                    st.volumes = parsed.volumes;
                    st.entries = parsed.entries;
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
                    if let Some((dev_st, parsed)) = query_device(&c) {
                        let mut st = poll_state.lock();
                        st.device_status = Some(dev_st);
                        st.volumes = parsed.volumes;
                        st.entries = parsed.entries;
                        st.sync_fs_usage();
                    }
                }

                {
                    let mut st = poll_state.lock();
                    if !st.prompted_for_current_connection
                        && st.device_status.as_ref().map(|s| s.state) == Some(VaultState::Locked)
                    {
                        st.arm_locked_gatekeepers();
                        if st.config.auto_mount_on_connect {
                            let ctrls = st.all_controls();
                            if try_spawn_unlock_prompt(Arc::clone(&st.prompt_gate), false, ctrls) {
                                st.prompted_for_current_connection = true;
                                st.log("Launching password unlock prompt...");
                            }
                        }
                    }
                }

                // Lightweight non-blocking heartbeat & hardware lock-button sync:
                // - While unlocked: poll RAM-cached GET_STATUS (~0.5ms) every 1s so pressing
                //   the external hardware Lock button on ESP32 immediately wipes host FUSE RAM
                //   and arms the locked gatekeepers.
                // - While locked: send a lightweight PING every 4s to keep WS2812B LED 0 active.
                let is_unlocked = {
                    let st = poll_state.lock();
                    st.device_status.as_ref().map(|s| s.state) == Some(VaultState::Unlocked)
                        || st.any_unlocked_mount()
                };
                let poll_interval = if is_unlocked {
                    Duration::from_secs(1)
                } else {
                    Duration::from_secs(4)
                };
                let now_unix_secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let recent_io = now_unix_secs.saturating_sub(last_seen_io_unix) < 3;
                // Keep the link alive even if an open write stream is idle (e.g. a VM disk
                // file kept open between guest writes); otherwise ESP32 marks the host
                // disconnected after 10s and LED 0 turns red.
                if !recent_io && last_heartbeat.elapsed() >= poll_interval {
                    last_heartbeat = Instant::now();
                    if let Some(ref c) = connected_client {
                        if let Some(mut guard) = c.try_lock() {
                            if is_unlocked {
                                if let Ok(dev_st) = guard.get_status_quiet() {
                                    link_failures = 0;
                                    if dev_st.state != VaultState::Unlocked {
                                        let reason_msg = match dev_st.lock_reason {
                                            2 => "Vault locked via hardware button on ESP32 (RAM buffers wiped, gatekeepers armed).".to_string(),
                                            1 => "Vault locked by host command (RAM buffers wiped, gatekeepers armed).".to_string(),
                                            _ => format!(
                                                "ESP32 unexpectedly reset/locked (state={:?}, reset_reason={}) — RAM buffers wiped, gatekeepers armed.",
                                                dev_st.state,
                                                esp_vault_core::protocol::reset_reason_label(dev_st.reset_reason)
                                            ),
                                        };
                                        let mut st = poll_state.lock();
                                        st.mark_all_locked();
                                        st.session_expires_at = None;
                                        st.volumes.clear();
                                        st.entries.clear();
                                        st.device_status = Some(dev_st);
                                        st.log(reason_msg);
                                    }
                                } else {
                                    link_failures += 1;
                                    if link_failures >= 2 {
                                        link_failures = 0;
                                        if let Ok(info) = guard.recover_link() {
                                            let mut st = poll_state.lock();
                                            st.log(format!(
                                                "UART link recovered automatically (FW v{}, {} baud).",
                                                info.firmware_version, guard.baud_rate()
                                            ));
                                        }
                                    }
                                }
                            } else {
                                match guard.ping_quiet() {
                                    Ok(_) => link_failures = 0,
                                    Err(_) => {
                                        link_failures += 1;
                                        if link_failures >= 2 {
                                            link_failures = 0;
                                            let _ = guard.recover_link();
                                        }
                                    }
                                }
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
                let (client, dev_st, parsed) = prepare_client(client);
                let mut st = poll_state.lock();
                if st.client.is_none() {
                    st.attach_discovered(client, info, dev_st, parsed);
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
