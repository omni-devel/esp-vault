use chrono::Local;
use esp_vault_core::{
    list_serial_ports, socket_path, DaemonSnapshot, DeviceInfo, DeviceStatus, IpcRequest,
    IpcResponse, PortCache, PortMode, VaultClient, VaultConfig, VaultEntry, VaultState,
};
use esp_vault_fuse::MountedVault;
use parking_lot::Mutex;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use zeroize::Zeroize;

struct DaemonState {
    config: VaultConfig,
    port_cache: PortCache,
    client: Option<Arc<Mutex<VaultClient>>>,
    resolved_port: Option<String>,
    device_info: Option<DeviceInfo>,
    device_status: Option<DeviceStatus>,
    mounted: Option<MountedVault>,
    session_expires_at: Option<Instant>,
    entries: Vec<VaultEntry>,
    prompted_for_current_connection: bool,
    logs: Vec<String>,
}

impl DaemonState {
    fn new() -> Self {
        let config = VaultConfig::load();
        let port_cache = PortCache::new(config.cached_port.clone());
        let mut st = Self {
            config,
            port_cache,
            client: None,
            resolved_port: None,
            device_info: None,
            device_status: None,
            mounted: None,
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
        let session_remaining_secs = self.session_expires_at.map(|exp| {
            exp.saturating_duration_since(Instant::now()).as_secs()
        });
        DaemonSnapshot {
            daemon_running: true,
            connected: self.client.is_some(),
            port_mode: self.config.port_mode.clone(),
            resolved_port: self.resolved_port.clone(),
            cached_port: self.port_cache.cached_vault_port().map(|s| s.to_string()),
            available_ports: list_serial_ports(),
            device_info: self.device_info.clone(),
            device_status: self.device_status.clone(),
            mounted: self.mounted.is_some(),
            mount_point: self.config.mount_point.clone(),
            session_timeout_minutes: self.config.session_timeout_minutes,
            session_remaining_secs,
            entries: self.entries.clone(),
            recent_logs: self.logs.clone(),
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

    fn attach_client(&mut self, mut client: VaultClient, info: DeviceInfo) {
        let port = client.port_name().to_string();
        // Retry get_status briefly on cold USB plug-in while SD_MMC finishes initializing
        let mut status = None;
        for _ in 0..3 {
            match client.get_status() {
                Ok(st) => {
                    status = Some(st);
                    break;
                }
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        }
        let entries = if status.as_ref().map(|s| s.state) == Some(VaultState::Unlocked) {
            client.list_index().unwrap_or_default()
        } else {
            Vec::new()
        };

        self.config.cached_port = Some(port.clone());
        let _ = self.config.save();
        self.port_cache.set_cached_vault_port(Some(port.clone()));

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
            if st.state == VaultState::Locked && self.config.auto_mount_on_connect {
                self.prompted_for_current_connection = true;
                self.spawn_unlock_prompt();
            }
        }
    }

    fn spawn_unlock_prompt(&mut self) {
        if let Ok(exe) = std::env::current_exe() {
            self.log("Launching password unlock prompt...");
            match std::process::Command::new(exe).arg("unlock-prompt").spawn() {
                Ok(_) => {}
                Err(e) => self.log(format!("Failed to launch unlock prompt: {}", e)),
            }
        }
    }

    fn mount_now(&mut self) -> Result<(), String> {
        if self.mounted.is_some() {
            return Ok(());
        }
        let Some(client) = self.client.clone() else {
            return Err("No device connected".into());
        };
        let mp = PathBuf::from(self.config.mount_point.trim());
        match MountedVault::mount(client, mp.clone()) {
            Ok(m) => {
                self.mounted = Some(m);
                self.start_session_timer();
                self.log(format!("Mounted encrypted vault at {}", mp.display()));
                Ok(())
            }
            Err(e) => Err(format!("FUSE mount failed: {}", e)),
        }
    }

    fn refresh_status_and_entries(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let mut c = client.lock();
        if let Ok(st) = c.get_status() {
            let unlocked = st.state == VaultState::Unlocked;
            self.device_status = Some(st);
            if unlocked {
                if let Ok(e) = c.list_index() {
                    self.entries = e;
                }
            } else {
                self.entries.clear();
            }
        }
    }

    fn tick(&mut self) {
        // 1. Check session timeout
        if let Some(exp) = self.session_expires_at {
            if Instant::now() >= exp {
                self.log("Session timeout reached — unmounting and locking vault.");
                self.unmount_if_mounted();
                if let Some(ref client) = self.client {
                    let _ = client.lock().lock();
                }
                self.session_expires_at = None;
                self.refresh_status_and_entries();
            }
        }

        // 2. Check if currently connected port was physically unplugged
        if let Some(ref port) = self.resolved_port.clone() {
            let ports = list_serial_ports();
            if !ports.contains(port) {
                self.log(format!("Device on {} disconnected.", port));
                self.disconnect_internal(false);
                // Refresh port cache so next plug-in is recognized as newly added
                let _ = self.port_cache.scan_diff();
                return;
            }
            // If status wasn't ready right at plug-in, fetch it and trigger unlock prompt once ready
            if self.device_status.is_none() {
                self.refresh_status_and_entries();
            }
            if !self.prompted_for_current_connection && self.config.auto_mount_on_connect {
                if self.device_status.as_ref().map(|s| s.state) == Some(VaultState::Locked) {
                    self.prompted_for_current_connection = true;
                    self.spawn_unlock_prompt();
                }
            }
            return;
        }

        // 3. Auto-discover or connect to manual port
        match self.config.port_mode.clone() {
            PortMode::Auto => {
                if let Some((client, info)) = self.port_cache.discover_esp_vault(false) {
                    self.attach_client(client, info);
                }
            }
            PortMode::Manual(port) => {
                let diff = self.port_cache.scan_diff();
                if diff.all.contains(&port) {
                    if let Ok((client, info)) = VaultClient::open_fast(&port) {
                        self.attach_client(client, info);
                    }
                }
            }
        }
    }

    fn handle_request(&mut self, req: IpcRequest) -> IpcResponse {
        match req {
            IpcRequest::GetState => {
                if self.client.is_some() {
                    self.refresh_status_and_entries();
                }
                IpcResponse::Ok {
                    snapshot: self.snapshot(),
                    message: None,
                }
            }

            IpcRequest::ReloadConfig => {
                let old_mode = self.config.port_mode.clone();
                self.config = VaultConfig::load();
                self.port_cache
                    .set_cached_vault_port(self.config.cached_port.clone());
                self.log("Configuration reloaded.");
                if old_mode != self.config.port_mode {
                    self.disconnect_internal(true);
                    self.port_cache.reset_ignored();
                } else if self.mounted.is_some() {
                    self.start_session_timer();
                }
                IpcResponse::Ok {
                    snapshot: self.snapshot(),
                    message: Some("Configuration updated.".into()),
                }
            }

            IpcRequest::RescanNow => {
                self.port_cache.reset_ignored();
                if self.client.is_none() {
                    match self.config.port_mode.clone() {
                        PortMode::Auto => {
                            if let Some((c, info)) = self.port_cache.discover_esp_vault(true) {
                                self.attach_client(c, info);
                            }
                        }
                        PortMode::Manual(p) => {
                            if let Ok((c, info)) = VaultClient::open_fast(&p) {
                                self.attach_client(c, info);
                            }
                        }
                    }
                } else {
                    self.refresh_status_and_entries();
                }
                IpcResponse::Ok {
                    snapshot: self.snapshot(),
                    message: None,
                }
            }

            IpcRequest::ConnectPort { port } => {
                self.disconnect_internal(true);
                self.port_cache.reset_ignored();
                let res = match port {
                    Some(p) => VaultClient::open_fast(&p).map_err(|e| e.to_string()),
                    None => self
                        .port_cache
                        .discover_esp_vault(true)
                        .ok_or_else(|| "No ESP-Vault device found on any serial port".to_string()),
                };
                match res {
                    Ok((c, info)) => {
                        self.attach_client(c, info);
                        IpcResponse::Ok {
                            snapshot: self.snapshot(),
                            message: Some("Connected to ESP-Vault.".into()),
                        }
                    }
                    Err(e) => IpcResponse::Err { error: e },
                }
            }

            IpcRequest::Disconnect => {
                self.disconnect_internal(true);
                self.log("Disconnected from device.");
                IpcResponse::Ok {
                    snapshot: self.snapshot(),
                    message: Some("Disconnected.".into()),
                }
            }

            IpcRequest::InitVault {
                mut password,
                auto_mount,
                mount_point,
            } => {
                if let Some(mp) = mount_point {
                    if !mp.trim().is_empty() {
                        self.config.mount_point = mp;
                        let _ = self.config.save();
                    }
                }
                let Some(client) = self.client.clone() else {
                    password.zeroize();
                    return IpcResponse::Err {
                        error: "No device connected".into(),
                    };
                };
                let res = client.lock().init_vault(&password);
                password.zeroize();
                match res {
                    Ok(()) => {
                        self.log("Vault initialized successfully.");
                        self.refresh_status_and_entries();
                        self.start_session_timer();
                        if auto_mount {
                            if let Err(e) = self.mount_now() {
                                return IpcResponse::Err { error: e };
                            }
                        }
                        IpcResponse::Ok {
                            snapshot: self.snapshot(),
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
            } => {
                let Some(client) = self.client.clone() else {
                    password.zeroize();
                    return IpcResponse::Err {
                        error: "No device connected".into(),
                    };
                };
                let res = client.lock().unlock(&password);
                password.zeroize();
                match res {
                    Ok(()) => {
                        self.log("Vault unlocked.");
                        self.refresh_status_and_entries();
                        self.start_session_timer();
                        if mount {
                            if let Err(e) = self.mount_now() {
                                return IpcResponse::Err { error: e };
                            }
                        }
                        IpcResponse::Ok {
                            snapshot: self.snapshot(),
                            message: Some(if mount {
                                format!("Unlocked and mounted at {}", self.config.mount_point)
                            } else {
                                "Vault unlocked.".into()
                            }),
                        }
                    }
                    Err(e) => {
                        self.refresh_status_and_entries();
                        IpcResponse::Err {
                            error: e.to_string(),
                        }
                    }
                }
            }

            IpcRequest::Mount => match self.mount_now() {
                Ok(()) => IpcResponse::Ok {
                    snapshot: self.snapshot(),
                    message: Some(format!("Mounted at {}", self.config.mount_point)),
                },
                Err(e) => IpcResponse::Err { error: e },
            },

            IpcRequest::Unmount => {
                self.unmount_if_mounted();
                IpcResponse::Ok {
                    snapshot: self.snapshot(),
                    message: Some("Unmounted.".into()),
                }
            }

            IpcRequest::Lock => {
                self.unmount_if_mounted();
                if let Some(ref client) = self.client {
                    let _ = client.lock().lock();
                }
                self.session_expires_at = None;
                self.refresh_status_and_entries();
                self.log("Vault locked and RAM buffers wiped.");
                IpcResponse::Ok {
                    snapshot: self.snapshot(),
                    message: Some("Vault locked and unmounted.".into()),
                }
            }

            IpcRequest::ExtendSession => {
                if self.device_status.as_ref().map(|s| s.state) == Some(VaultState::Unlocked) {
                    self.start_session_timer();
                    self.log("Session timer extended.");
                    IpcResponse::Ok {
                        snapshot: self.snapshot(),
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
                let Some(client) = self.client.clone() else {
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
                        self.log("Master password changed successfully.");
                        IpcResponse::Ok {
                            snapshot: self.snapshot(),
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
                self.unmount_if_mounted();
                let Some(client) = self.client.clone() else {
                    return IpcResponse::Err {
                        error: "No device connected".into(),
                    };
                };
                let res = client.lock().format_sd(regen_pepper);
                match res {
                    Ok(()) => {
                        self.session_expires_at = None;
                        self.entries.clear();
                        self.refresh_status_and_entries();
                        self.log("SD card formatted and vault reset.");
                        IpcResponse::Ok {
                            snapshot: self.snapshot(),
                            message: Some("SD card formatted. Ready for Setup Wizard.".into()),
                        }
                    }
                    Err(e) => IpcResponse::Err {
                        error: e.to_string(),
                    },
                }
            }

            IpcRequest::Mkdir { path } => {
                let Some(client) = self.client.clone() else {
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
                        self.refresh_status_and_entries();
                        self.log(format!("Created directory: {}", clean));
                        IpcResponse::Ok {
                            snapshot: self.snapshot(),
                            message: Some(format!("Directory '{}' created.", clean)),
                        }
                    }
                    Err(e) => IpcResponse::Err {
                        error: e.to_string(),
                    },
                }
            }

            IpcRequest::Delete { path } => {
                let Some(client) = self.client.clone() else {
                    return IpcResponse::Err {
                        error: "No device connected".into(),
                    };
                };
                let clean = path.trim_matches('/').to_string();
                let res = client.lock().delete(&clean);
                match res {
                    Ok(()) => {
                        self.refresh_status_and_entries();
                        self.log(format!("Deleted entry: {}", clean));
                        IpcResponse::Ok {
                            snapshot: self.snapshot(),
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
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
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
        Ok(req) => state.lock().handle_request(req),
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
    log::info!("ESP-Vault daemon listening on {} (mode 0600, SO_PEERCRED enforced)", sock.display());

    let state = Arc::new(Mutex::new(DaemonState::new()));

    // Background polling loop for USB hotplug & session timeout
    let poll_state = Arc::clone(&state);
    std::thread::spawn(move || loop {
        poll_state.lock().tick();
        std::thread::sleep(Duration::from_millis(1500));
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
