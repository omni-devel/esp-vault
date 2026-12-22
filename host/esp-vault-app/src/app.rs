use crate::display_ui::DisplayTab;
use crate::installer::{
    check_installation, control_daemon_service, install_to_system, uninstall_from_system,
    InstallStatus,
};
use crate::ui_kit::{
    banner_card, brand_logo, button, configure_theme, divider, icon_text, metric_tile, paint_icon,
    pref_row, progress_bar, section_card, sidebar_nav, status_badge, theme, BtnStyle, Icon,
};
use crate::wizard::{password_strength, render_wizard, SetupWizard, WizardAction};
use chrono::{DateTime, Local, Utc};
use eframe::egui::{self, Align, CornerRadius, Layout, Margin, Pos2, Sense, Stroke, Vec2};
use esp_vault_core::{
    is_daemon_reachable, list_serial_ports, send_ipc, DaemonSnapshot, DeviceInfo, DeviceStatus,
    IpcRequest, IpcResponse, ParsedIndex, PortCache, PortMode, VaultClient, VaultConfig,
    VaultEntry, VaultState, VaultVolume,
};
use esp_vault_fuse::MountedVault;
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zeroize::Zeroize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Dashboard,
    Mounts,
    Explorer,
    Display,
    Settings,
    Security,
    System,
    Logs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogSource {
    Driver,
    Board,
}

impl ActiveTab {
    fn title_and_subtitle(&self) -> (&'static str, &'static str) {
        match self {
            Self::Dashboard => ("Dashboard", "Hardware overview, unlock controls & FUSE status"),
            Self::Mounts => (
                "Mount Points",
                "Manage isolated encrypted volumes & local mount directories",
            ),
            Self::Explorer => ("SD Explorer", "Browse encrypted directory structure on microSD"),
            Self::Display => ("OLED Display", "Customize the SSD1306/SH1106 dashboard and manage gallery GIFs"),
            Self::Settings => ("Settings", "Configure serial discovery, auto-mount & session timer"),
            Self::Security => ("Security", "Master password rotation & SD card wipe"),
            Self::System => ("System & Driver", "Manage background daemon, launcher & USB rules"),
            Self::Logs => ("Activity Log", "Real-time driver and hardware events"),
        }
    }
}

enum BgResult {
    DaemonSync {
        snapshot: DaemonSnapshot,
        message: Option<String>,
    },
    DaemonUnavailable,
    DirectConnected {
        client: Arc<Mutex<VaultClient>>,
        port: String,
        info: DeviceInfo,
        status: DeviceStatus,
    },
    DirectStatus {
        status: DeviceStatus,
        index: Option<ParsedIndex>,
    },
    DirectInitDone {
        status: DeviceStatus,
        index: ParsedIndex,
        auto_mount: bool,
    },
    DirectUnlocked {
        status: DeviceStatus,
        index: ParsedIndex,
        auto_mount: bool,
    },
    DirectLocked {
        status: DeviceStatus,
    },
    DirectPasswordChanged,
    DirectFormatted {
        status: DeviceStatus,
    },
    SystemActionDone {
        message: String,
        install_status: InstallStatus,
    },
    BoardLogs(std::result::Result<String, String>),
    BoardLogsCleared(std::result::Result<(), String>),
    Error(String),
}

struct ToastBanner {
    text: String,
    remaining: Duration,
    last_tick: Instant,
}

impl ToastBanner {
    fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            remaining: Duration::from_secs(5),
            last_tick: Instant::now(),
        }
    }

    /// Advances auto-hide countdown when not hovered. Returns `true` once expired.
    fn tick(&mut self, hovered: bool) -> bool {
        let now = Instant::now();
        let dt = now.saturating_duration_since(self.last_tick);
        self.last_tick = now;
        if !hovered {
            self.remaining = self.remaining.saturating_sub(dt);
        }
        self.remaining.is_zero()
    }
}

pub struct EspVaultApp {
    config: VaultConfig,
    draft_port_is_auto: bool,
    draft_manual_port: String,
    draft_mount_point: String,

    daemon_connected: bool,
    last_poll: Instant,

    direct_client: Option<Arc<Mutex<VaultClient>>>,
    direct_mounted: BTreeMap<String, MountedVault>,
    direct_session_expires: Option<Instant>,
    direct_last_io_generation: u64,

    available_ports: Vec<String>,
    resolved_port: Option<String>,
    device_info: Option<DeviceInfo>,
    device_status: Option<DeviceStatus>,
    is_mounted: bool,
    session_remaining_secs: Option<u64>,
    volumes: Vec<VaultVolume>,
    volume_mounts: BTreeMap<String, String>,
    mounted_volumes: BTreeSet<String>,
    entries: Vec<VaultEntry>,

    draft_volume_paths: BTreeMap<String, String>,
    renaming_volume_id: Option<String>,
    rename_volume_input: String,
    deleting_volume_id: Option<String>,
    new_volume_label: String,
    new_volume_mount_path: String,
    explorer_volume_filter: Option<String>,

    install_status: InstallStatus,
    dismiss_install_banner: bool,

    active_tab: ActiveTab,
    wizard: SetupWizard,
    unlock_password: String,
    show_unlock_pw: bool,

    selected_entry_path: Option<String>,
    new_folder_name: String,
    explorer_search: String,

    old_pw: String,
    new_pw: String,
    new_pw_confirm: String,
    show_change_pw: bool,
    format_confirm_text: String,
    format_regen_pepper: bool,

    busy: bool,
    busy_message: String,
    tx: Sender<BgResult>,
    rx: Receiver<BgResult>,

    banner_error: Option<ToastBanner>,
    banner_success: Option<ToastBanner>,
    logs: Vec<String>,
    log_source: LogSource,
    board_logs: Vec<String>,
    board_logs_loading: bool,
    board_logs_error: Option<String>,
    display_tab: DisplayTab,
}

impl EspVaultApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_theme(&cc.egui_ctx);

        let config = VaultConfig::load();
        let ports = list_serial_ports();
        let (draft_port_is_auto, draft_manual_port) = match &config.port_mode {
            PortMode::Auto => (
                true,
                config
                    .cached_port
                    .clone()
                    .or_else(|| ports.first().cloned())
                    .unwrap_or_else(|| "/dev/ttyUSB1".into()),
            ),
            PortMode::Manual(p) => (false, p.clone()),
        };

        let draft_mount_point = config
            .configured_mount_point()
            .map(str::to_string)
            .unwrap_or_default();
        let install_status = check_installation();
        let (tx, rx) = mpsc::channel();
        let volume_mounts = config.volume_mounts.clone();
        let draft_volume_paths = volume_mounts.clone();
        let mut app = Self {
            config,
            draft_port_is_auto,
            draft_manual_port,
            draft_mount_point,
            daemon_connected: false,
            last_poll: Instant::now() - Duration::from_secs(10),
            direct_client: None,
            direct_mounted: BTreeMap::new(),
            direct_session_expires: None,
            direct_last_io_generation: 0,
            available_ports: ports,
            resolved_port: None,
            device_info: None,
            device_status: None,
            is_mounted: false,
            session_remaining_secs: None,
            volumes: Vec::new(),
            volume_mounts,
            mounted_volumes: BTreeSet::new(),
            entries: Vec::new(),
            draft_volume_paths,
            renaming_volume_id: None,
            rename_volume_input: String::new(),
            deleting_volume_id: None,
            new_volume_label: String::new(),
            new_volume_mount_path: String::new(),
            explorer_volume_filter: None,
            install_status,
            dismiss_install_banner: false,
            active_tab: ActiveTab::Dashboard,
            wizard: SetupWizard::default(),
            unlock_password: String::new(),
            show_unlock_pw: false,
            selected_entry_path: None,
            new_folder_name: String::new(),
            explorer_search: String::new(),
            old_pw: String::new(),
            new_pw: String::new(),
            new_pw_confirm: String::new(),
            show_change_pw: false,
            format_confirm_text: String::new(),
            format_regen_pepper: true,
            busy: false,
            busy_message: String::new(),
            tx,
            rx,
            banner_error: None,
            banner_success: None,
            logs: Vec::new(),
            log_source: LogSource::Driver,
            board_logs: Vec::new(),
            board_logs_loading: false,
            board_logs_error: None,
            display_tab: DisplayTab::new(),
        };
        app.log("ESP-Vault Manager started.");
        app.trigger_daemon_poll(&cc.egui_ctx, false);
        app
    }

    fn log(&mut self, msg: impl Into<String>) {
        let ts = Local::now().format("%H:%M:%S");
        self.logs.push(format!("[{}] {}", ts, msg.into()));
        if self.logs.len() > 250 {
            self.logs.remove(0);
        }
    }

    fn clear_banners(&mut self) {
        self.banner_error = None;
        self.banner_success = None;
    }

    fn set_error(&mut self, msg: impl Into<String>) {
        self.banner_error = Some(ToastBanner::new(msg));
    }

    fn set_success(&mut self, msg: impl Into<String>) {
        self.banner_success = Some(ToastBanner::new(msg));
    }

    fn apply_snapshot(&mut self, snap: DaemonSnapshot) {
        let was_uninit = self
            .device_status
            .as_ref()
            .map(|s| s.state == VaultState::Uninitialized)
            .unwrap_or(false);
        let now_uninit = snap
            .device_status
            .as_ref()
            .map(|s| s.state == VaultState::Uninitialized)
            .unwrap_or(false);

        self.daemon_connected = snap.daemon_running;
        self.available_ports = snap.available_ports;
        self.resolved_port = snap.resolved_port;
        self.device_info = snap.device_info;
        self.device_status = snap.device_status;
        self.is_mounted = snap.mounted;
        self.session_remaining_secs = snap.session_remaining_secs;
        self.volumes = snap.volumes;
        self.volume_mounts = snap.volume_mounts;
        self.mounted_volumes = snap.mounted_volumes.into_iter().collect();
        self.entries = snap.entries;
        self.sync_draft_volume_paths();
        if !snap.recent_logs.is_empty() {
            self.logs = snap.recent_logs;
        }
        if let Some(cp) = snap.cached_port {
            self.config.cached_port = Some(cp);
        }
        self.config.volume_mounts = self.volume_mounts.clone();
        if let Some(mp) = snap.mount_point {
            if self.draft_mount_point.trim().is_empty() {
                self.draft_mount_point = mp.clone();
            }
        }

        if now_uninit && !was_uninit && !self.wizard.active {
            self.wizard.open();
        } else if !now_uninit && self.device_status.is_some() && self.wizard.active {
            self.wizard.close();
        }
    }

    fn sync_draft_volume_paths(&mut self) {
        let legacy_hint = self
            .config
            .configured_mount_point()
            .map(str::to_string)
            .filter(|h| !self.volume_mounts.values().any(|p| p.trim() == h.trim()));
        let mut used_hint = false;

        for v in &self.volumes {
            if v.id.is_empty() {
                continue;
            }
            if let Some(configured) = self.volume_mounts.get(&v.id) {
                self.draft_volume_paths
                    .entry(v.id.clone())
                    .or_insert_with(|| configured.clone());
            } else {
                self.draft_volume_paths.entry(v.id.clone()).or_insert_with(|| {
                    if !used_hint {
                        if let Some(ref hint) = legacy_hint {
                            used_hint = true;
                            return hint.clone();
                        }
                    }
                    String::new()
                });
            }
        }
    }

    fn unmapped_volumes(&self) -> Vec<VaultVolume> {
        self.volumes
            .iter()
            .filter(|v| !v.id.is_empty() && !self.volume_mounts.contains_key(&v.id))
            .cloned()
            .collect()
    }

    fn trigger_daemon_poll(&mut self, ctx: &egui::Context, silent: bool) {
        self.last_poll = Instant::now();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if !is_daemon_reachable() {
                if !silent {
                    let _ = tx.send(BgResult::DaemonUnavailable);
                    ctx.request_repaint();
                }
                return;
            }
            match send_ipc(&IpcRequest::GetState, 3) {
                Ok(IpcResponse::Ok { snapshot, message }) => {
                    let _ = tx.send(BgResult::DaemonSync { snapshot, message });
                    ctx.request_repaint();
                }
                _ => {
                    if !silent {
                        let _ = tx.send(BgResult::DaemonUnavailable);
                        ctx.request_repaint();
                    }
                }
            }
        });
    }

    fn dispatch_ipc(
        &mut self,
        ctx: &egui::Context,
        req: IpcRequest,
        label: &str,
        timeout_secs: u64,
    ) {
        self.clear_banners();
        self.busy = true;
        self.busy_message = label.to_string();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = match send_ipc(&req, timeout_secs) {
                Ok(IpcResponse::Ok { snapshot, message }) => {
                    BgResult::DaemonSync { snapshot, message }
                }
                Ok(IpcResponse::BoardLogs { logs }) => BgResult::BoardLogs(Ok(logs)),
                Ok(IpcResponse::Err { error }) => BgResult::Error(error),
                Ok(_) => BgResult::Error("Unexpected daemon response".into()),
                Err(e) => BgResult::Error(e.to_string()),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_connect(&mut self, ctx: &egui::Context) {
        if self.daemon_connected {
            let port = match &self.config.port_mode {
                PortMode::Auto => None,
                PortMode::Manual(p) => Some(p.clone()),
            };
            self.dispatch_ipc(
                ctx,
                IpcRequest::ConnectPort { port },
                "Scanning serial ports & connecting...",
                15,
            );
            return;
        }

        self.clear_banners();
        self.direct_unmount();
        self.direct_client = None;
        self.busy = true;
        self.busy_message = "Scanning serial ports & connecting...".into();

        let mode = self.config.port_mode.clone();
        let cached = self.config.cached_port.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let found = match mode {
                PortMode::Auto => {
                    let mut cache = PortCache::new(cached);
                    cache
                        .discover_esp_vault(true)
                        .ok_or_else(|| "No ESP-Vault device found on any serial port.".to_string())
                }
                PortMode::Manual(p) => VaultClient::open_fast(&p).map_err(|e| e.to_string()),
            };
            let res = match found {
                Ok((mut c, info)) => {
                    let port = c.port_name().to_string();
                    match c.get_status() {
                        Ok(status) => BgResult::DirectConnected {
                            client: Arc::new(Mutex::new(c)),
                            port,
                            info,
                            status,
                        },
                        Err(e) => BgResult::Error(e.to_string()),
                    }
                }
                Err(e) => BgResult::Error(e),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_disconnect(&mut self, ctx: &egui::Context) {
        if self.daemon_connected {
            self.dispatch_ipc(ctx, IpcRequest::Disconnect, "Disconnecting...", 5);
        } else {
            self.direct_unmount();
            if let Some(ref c) = self.direct_client {
                let _ = c.lock().lock();
            }
            self.direct_client = None;
            self.resolved_port = None;
            self.device_info = None;
            self.device_status = None;
            self.volumes.clear();
            self.entries.clear();
            self.mounted_volumes.clear();
            self.direct_session_expires = None;
            self.session_remaining_secs = None;
            self.wizard.close();
            self.log("Disconnected.");
        }
    }

    fn start_refresh(&mut self, ctx: &egui::Context) {
        self.available_ports = list_serial_ports();
        self.install_status = check_installation();
        if self.daemon_connected {
            self.dispatch_ipc(ctx, IpcRequest::RescanNow, "Syncing device status...", 10);
            return;
        }
        let Some(client) = self.direct_client.clone() else {
            self.trigger_daemon_poll(ctx, false);
            return;
        };
        self.busy = true;
        self.busy_message = "Refreshing status...".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut c = client.lock();
            let res = match c.get_status() {
                Ok(status) => {
                    let index = if status.state == VaultState::Unlocked {
                        c.list_index().ok()
                    } else {
                        None
                    };
                    BgResult::DirectStatus { status, index }
                }
                Err(e) => BgResult::Error(e.to_string()),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_init_vault(
        &mut self,
        ctx: &egui::Context,
        mut password: String,
        auto_mount: bool,
        volume_label: String,
    ) {
        let mp_opt = if self.draft_mount_point.trim().is_empty() {
            None
        } else {
            Some(self.draft_mount_point.trim().to_string())
        };
        if self.daemon_connected {
            let req = IpcRequest::InitVault {
                password: password.clone(),
                auto_mount,
                mount_point: mp_opt,
                volume_label: Some(volume_label),
            };
            password.zeroize();
            self.dispatch_ipc(ctx, req, "Initializing vault (PBKDF2 + NVS pepper)...", 30);
            return;
        }

        let Some(client) = self.direct_client.clone() else {
            password.zeroize();
            return;
        };
        self.clear_banners();
        self.busy = true;
        self.busy_message = "Initializing vault (PBKDF2 + NVS pepper)...".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut c = client.lock();
            let res = match c.init_vault(&password) {
                Ok(()) => {
                    let mut idx = c.list_index().unwrap_or_default();
                    let lbl = volume_label.trim();
                    if !lbl.is_empty() && lbl != "Default Vault" {
                        if let Some(first) = idx.volumes.first() {
                            if !first.id.is_empty() && c.rename_volume(&first.id, lbl).is_ok() {
                                idx = c.list_index().unwrap_or(idx);
                            }
                        }
                    }
                    match c.get_status() {
                        Ok(status) => BgResult::DirectInitDone {
                            status,
                            index: idx,
                            auto_mount,
                        },
                        Err(e) => BgResult::Error(e.to_string()),
                    }
                }
                Err(e) => BgResult::Error(e.to_string()),
            };
            password.zeroize();
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_unlock(&mut self, ctx: &egui::Context, mount: bool) {
        if self.unlock_password.is_empty() {
            self.set_error("Please enter your master password.");
            return;
        }
        let mut pw = std::mem::take(&mut self.unlock_password);
        if self.daemon_connected {
            let req = IpcRequest::UnlockAndMount {
                password: pw.clone(),
                mount,
                mount_point: None,
            };
            pw.zeroize();
            self.dispatch_ipc(ctx, req, "Verifying password on ESP32...", 30);
            return;
        }

        let Some(client) = self.direct_client.clone() else {
            pw.zeroize();
            return;
        };
        self.clear_banners();
        self.busy = true;
        self.busy_message = "Verifying password on ESP32...".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut c = client.lock();
            let res = match c.unlock(&pw) {
                Ok(()) => match (c.get_status(), c.list_index()) {
                    (Ok(status), Ok(index)) => BgResult::DirectUnlocked {
                        status,
                        index,
                        auto_mount: mount,
                    },
                    (Err(e), _) | (_, Err(e)) => BgResult::Error(e.to_string()),
                },
                Err(e) => BgResult::Error(e.to_string()),
            };
            pw.zeroize();
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_lock(&mut self, ctx: &egui::Context) {
        if self.daemon_connected {
            self.dispatch_ipc(ctx, IpcRequest::Lock, "Unmounting & locking vault...", 10);
            return;
        }
        self.direct_unmount();
        let Some(client) = self.direct_client.clone() else {
            return;
        };
        self.busy = true;
        self.busy_message = "Locking vault...".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut c = client.lock();
            let res = match c.lock() {
                Ok(()) => match c.get_status() {
                    Ok(status) => BgResult::DirectLocked { status },
                    Err(e) => BgResult::Error(e.to_string()),
                },
                Err(e) => BgResult::Error(e.to_string()),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_mount_all(&mut self, ctx: &egui::Context) {
        if self.daemon_connected {
            self.dispatch_ipc(ctx, IpcRequest::MountAll, "Mounting configured volumes...", 10);
            return;
        }
        self.direct_mount_all();
    }

    fn start_mount_volume(&mut self, ctx: &egui::Context, volume_id: String) {
        if self.daemon_connected {
            self.dispatch_ipc(
                ctx,
                IpcRequest::MountVolume { volume_id },
                "Mounting encrypted volume...",
                10,
            );
            return;
        }
        self.direct_mount_volume(&volume_id);
    }

    fn start_unmount_volume(&mut self, ctx: &egui::Context, volume_id: String) {
        if self.daemon_connected {
            self.dispatch_ipc(
                ctx,
                IpcRequest::UnmountVolume { volume_id },
                "Unmounting encrypted volume...",
                10,
            );
            return;
        }
        self.direct_unmount_volume(&volume_id);
    }

    fn start_set_volume_mount(
        &mut self,
        ctx: &egui::Context,
        volume_id: String,
        path: Option<String>,
        mount_now: bool,
    ) {
        let trimmed = path.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(p) = trimmed {
            if let Some((other_id, _)) = self
                .volume_mounts
                .iter()
                .find(|(k, v)| !k.is_empty() && k.as_str() != volume_id && v.trim() == p)
            {
                let other_lbl = self
                    .volumes
                    .iter()
                    .find(|v| v.id == *other_id)
                    .map(|v| v.label.as_str())
                    .unwrap_or(other_id.as_str());
                self.set_error(format!(
                    "Mount path '{}' is already assigned to volume '{}'.",
                    p, other_lbl
                ));
                return;
            }
        }
        if self.daemon_connected {
            self.dispatch_ipc(
                ctx,
                IpcRequest::SetVolumeMount {
                    volume_id,
                    mount_point: trimmed.map(str::to_string),
                    mount_now,
                },
                "Updating mount point...",
                15,
            );
            return;
        }
        self.direct_unmount_volume(&volume_id);
        match trimmed {
            Some(p) => {
                self.config.set_volume_mount(&volume_id, p);
                self.volume_mounts.insert(volume_id.clone(), p.to_string());
            }
            None => {
                self.config.remove_volume_mount(&volume_id);
                self.volume_mounts.remove(&volume_id);
            }
        }
        let _ = self.config.save();
        if mount_now && trimmed.is_some() {
            self.direct_mount_volume(&volume_id);
        } else {
            self.set_success("Mount point updated.");
        }
    }

    fn start_create_volume(
        &mut self,
        ctx: &egui::Context,
        label: String,
        mount_point: Option<String>,
    ) {
        let clean = label.trim().to_string();
        if clean.is_empty() {
            self.set_error("Please enter a volume label.");
            return;
        }
        let mp = mount_point
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(ref p) = mp {
            if self
                .volume_mounts
                .iter()
                .any(|(k, v)| !k.is_empty() && v.trim() == p)
            {
                self.set_error(format!("Mount path '{}' is already used by another volume.", p));
                return;
            }
        }
        if self.daemon_connected {
            self.dispatch_ipc(
                ctx,
                IpcRequest::CreateVolume {
                    label: clean,
                    mount_point: mp,
                },
                "Creating encrypted volume on ESP32...",
                30,
            );
            return;
        }
        let Some(client) = self.direct_client.clone() else {
            return;
        };
        self.clear_banners();
        self.busy = true;
        self.busy_message = "Creating encrypted volume on ESP32...".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut c = client.lock();
            let res = match c.create_volume(&clean) {
                Ok(_) => match (c.get_status(), c.list_index()) {
                    (Ok(status), Ok(index)) => BgResult::DirectStatus {
                        status,
                        index: Some(index),
                    },
                    (Err(e), _) | (_, Err(e)) => BgResult::Error(e.to_string()),
                },
                Err(e) => BgResult::Error(e.to_string()),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_rename_volume(&mut self, ctx: &egui::Context, volume_id: String, new_label: String) {
        let clean = new_label.trim().to_string();
        if clean.is_empty() {
            self.set_error("Volume label cannot be empty.");
            return;
        }
        if self.daemon_connected {
            self.dispatch_ipc(
                ctx,
                IpcRequest::RenameVolume {
                    volume_id,
                    new_label: clean,
                },
                "Renaming volume on ESP32...",
                30,
            );
            return;
        }
        let Some(client) = self.direct_client.clone() else {
            return;
        };
        self.busy = true;
        self.busy_message = "Renaming volume...".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut c = client.lock();
            let res = match c.rename_volume(&volume_id, &clean) {
                Ok(()) => match (c.get_status(), c.list_index()) {
                    (Ok(status), Ok(index)) => BgResult::DirectStatus {
                        status,
                        index: Some(index),
                    },
                    (Err(e), _) | (_, Err(e)) => BgResult::Error(e.to_string()),
                },
                Err(e) => BgResult::Error(e.to_string()),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_delete_volume(&mut self, ctx: &egui::Context, volume_id: String) {
        if self.daemon_connected {
            self.dispatch_ipc(
                ctx,
                IpcRequest::DeleteVolume { volume_id },
                "Deleting encrypted volume & files...",
                35,
            );
            return;
        }
        self.direct_unmount_volume(&volume_id);
        let Some(client) = self.direct_client.clone() else {
            return;
        };
        self.busy = true;
        self.busy_message = "Deleting encrypted volume...".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut c = client.lock();
            let res = match c.delete_volume(&volume_id) {
                Ok(()) => match (c.get_status(), c.list_index()) {
                    (Ok(status), Ok(index)) => BgResult::DirectStatus {
                        status,
                        index: Some(index),
                    },
                    (Err(e), _) | (_, Err(e)) => BgResult::Error(e.to_string()),
                },
                Err(e) => BgResult::Error(e.to_string()),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_unmount(&mut self, ctx: &egui::Context) {
        if self.daemon_connected {
            self.dispatch_ipc(ctx, IpcRequest::Unmount, "Unmounting all volumes...", 10);
            return;
        }
        self.direct_unmount();
    }

    fn direct_mount_volume(&mut self, vol_id: &str) {
        if self.direct_mounted.contains_key(vol_id) {
            return;
        }
        let Some(client) = self.direct_client.clone() else {
            return;
        };
        let Some(mp_str) = self
            .volume_mounts
            .get(vol_id)
            .map(|s| s.as_str())
            .or_else(|| {
                if vol_id.is_empty() {
                    self.config.configured_mount_point()
                } else {
                    None
                }
            })
        else {
            return;
        };
        let mp = PathBuf::from(mp_str);
        let scope = if vol_id.is_empty() {
            None
        } else {
            Some(vol_id.to_string())
        };
        match MountedVault::mount(client, mp.clone(), scope) {
            Ok(m) => {
                self.direct_mounted.insert(vol_id.to_string(), m);
                self.mounted_volumes.insert(vol_id.to_string());
                self.is_mounted = !self.mounted_volumes.is_empty();
                if self.config.session_timeout_minutes > 0 {
                    self.direct_session_expires = Some(
                        Instant::now()
                            + Duration::from_secs(self.config.session_timeout_minutes * 60),
                    );
                }
                self.set_success(format!("Mounted volume at {}", mp.display()));
                self.log(format!("Mounted FUSE volume at {}", mp.display()));
            }
            Err(e) => {
                self.set_error(format!("FUSE mount failed: {}", e));
            }
        }
    }

    fn direct_mount_all(&mut self) {
        let vids: Vec<String> = self.volumes.iter().map(|v| v.id.clone()).collect();
        for vid in vids {
            self.direct_mount_volume(&vid);
        }
    }

    fn direct_unmount_volume(&mut self, vol_id: &str) {
        if let Some(m) = self.direct_mounted.remove(vol_id) {
            let p = m.mountpoint().display().to_string();
            m.unmount();
            self.mounted_volumes.remove(vol_id);
            self.is_mounted = !self.mounted_volumes.is_empty();
            self.log(format!("Unmounted {}", p));
        }
    }

    fn direct_unmount(&mut self) {
        let drained: Vec<(String, MountedVault)> =
            std::mem::take(&mut self.direct_mounted).into_iter().collect();
        for (_, m) in drained {
            let p = m.mountpoint().display().to_string();
            m.unmount();
            self.log(format!("Unmounted {}", p));
        }
        self.mounted_volumes.clear();
        self.is_mounted = false;
    }

    fn start_change_password(&mut self, ctx: &egui::Context) {
        if self.old_pw.is_empty() || self.new_pw.chars().count() < 4 {
            self.set_error("Enter current password and a new password (min 4 characters).");
            return;
        }
        if self.new_pw != self.new_pw_confirm {
            self.set_error("New passwords do not match.");
            return;
        }

        let mut old_pw = std::mem::take(&mut self.old_pw);
        let mut new_pw = std::mem::take(&mut self.new_pw);
        self.new_pw_confirm.zeroize();

        if self.daemon_connected {
            let req = IpcRequest::ChangePassword {
                old_password: old_pw.clone(),
                new_password: new_pw.clone(),
            };
            old_pw.zeroize();
            new_pw.zeroize();
            self.dispatch_ipc(
                ctx,
                req,
                "Re-wrapping vault header (changing password)...",
                25,
            );
            return;
        }

        let Some(client) = self.direct_client.clone() else {
            old_pw.zeroize();
            new_pw.zeroize();
            return;
        };
        self.clear_banners();
        self.busy = true;
        self.busy_message = "Re-wrapping vault header...".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut c = client.lock();
            let res = match c.change_password(&old_pw, &new_pw) {
                Ok(()) => BgResult::DirectPasswordChanged,
                Err(e) => BgResult::Error(e.to_string()),
            };
            old_pw.zeroize();
            new_pw.zeroize();
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_format_sd(&mut self, ctx: &egui::Context) {
        let regen = self.format_regen_pepper;
        self.format_confirm_text.clear();

        if self.daemon_connected {
            self.dispatch_ipc(
                ctx,
                IpcRequest::FormatSd {
                    regen_pepper: regen,
                },
                "Formatting SD card & resetting keys...",
                60,
            );
            return;
        }

        self.direct_unmount();
        let Some(client) = self.direct_client.clone() else {
            return;
        };
        self.clear_banners();
        self.busy = true;
        self.busy_message = "Formatting SD card...".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut c = client.lock();
            let res = match c.format_sd(regen) {
                Ok(()) => match c.get_status() {
                    Ok(status) => BgResult::DirectFormatted { status },
                    Err(e) => BgResult::Error(e.to_string()),
                },
                Err(e) => BgResult::Error(e.to_string()),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_mkdir(&mut self, ctx: &egui::Context, path: String) {
        if path.trim().is_empty() {
            return;
        }
        if self.daemon_connected {
            self.dispatch_ipc(ctx, IpcRequest::Mkdir { path }, "Creating directory...", 10);
            return;
        }
        let Some(client) = self.direct_client.clone() else {
            return;
        };
        self.busy = true;
        self.busy_message = "Creating directory...".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let mut c = client.lock();
            let res = match c.mkdir(path.trim_matches('/'), 0o700, now) {
                Ok(()) => match (c.get_status(), c.list_index()) {
                    (Ok(status), Ok(index)) => BgResult::DirectStatus {
                        status,
                        index: Some(index),
                    },
                    (Err(e), _) | (_, Err(e)) => BgResult::Error(e.to_string()),
                },
                Err(e) => BgResult::Error(e.to_string()),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_delete(&mut self, ctx: &egui::Context, path: String) {
        if self.daemon_connected {
            self.dispatch_ipc(ctx, IpcRequest::Delete { path }, "Deleting entry...", 10);
            return;
        }
        let Some(client) = self.direct_client.clone() else {
            return;
        };
        self.busy = true;
        self.busy_message = "Deleting entry...".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut c = client.lock();
            let res = match c.delete(path.trim_matches('/')) {
                Ok(()) => match (c.get_status(), c.list_index()) {
                    (Ok(status), Ok(index)) => BgResult::DirectStatus {
                        status,
                        index: Some(index),
                    },
                    (Err(e), _) | (_, Err(e)) => BgResult::Error(e.to_string()),
                },
                Err(e) => BgResult::Error(e.to_string()),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn run_system_action(
        &mut self,
        ctx: &egui::Context,
        label: &str,
        f: impl FnOnce() -> Result<String, String> + Send + 'static,
    ) {
        self.clear_banners();
        self.busy = true;
        self.busy_message = label.into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = match f() {
                Ok(message) => {
                    std::thread::sleep(Duration::from_millis(400));
                    BgResult::SystemActionDone {
                        message,
                        install_status: check_installation(),
                    }
                }
                Err(e) => BgResult::Error(e),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn poll_bg(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            self.busy = false;
            self.busy_message.clear();
            match msg {
                BgResult::DaemonSync { snapshot, message } => {
                    if self.direct_client.is_some() {
                        self.direct_unmount();
                        self.direct_client = None;
                    }
                    self.apply_snapshot(snapshot);
                    if let Some(m) = message {
                        self.set_success(m);
                    }
                }
                BgResult::DaemonUnavailable => {
                    self.daemon_connected = false;
                }
                BgResult::DirectConnected {
                    client,
                    port,
                    info,
                    status,
                } => {
                    let is_uninit = status.state == VaultState::Uninitialized;
                    self.config.cached_port = Some(port.clone());
                    let _ = self.config.save();
                    self.resolved_port = Some(port.clone());
                    self.direct_client = Some(client);
                    self.device_info = Some(info.clone());
                    self.device_status = Some(status);
                    self.log(format!(
                        "Connected directly to {} (FW v{}) on {}",
                        info.board_name, info.firmware_version, port
                    ));
                    if is_uninit {
                        self.wizard.open();
                    }
                }
                BgResult::DirectStatus { status, index } => {
                    self.device_status = Some(status);
                    if let Some(idx) = index {
                        self.volumes = idx.volumes;
                        self.entries = idx.entries;
                        self.sync_draft_volume_paths();
                    }
                }
                BgResult::DirectInitDone {
                    status,
                    index,
                    auto_mount,
                } => {
                    self.device_status = Some(status);
                    self.volumes = index.volumes;
                    self.entries = index.entries;
                    if !self.draft_mount_point.trim().is_empty() {
                        if let Some(first) = self.volumes.first() {
                            if !first.id.is_empty() {
                                self.config
                                    .set_volume_mount(&first.id, self.draft_mount_point.trim());
                                self.volume_mounts.insert(
                                    first.id.clone(),
                                    self.draft_mount_point.trim().to_string(),
                                );
                                let _ = self.config.save();
                            }
                        }
                    }
                    self.sync_draft_volume_paths();
                    self.wizard.close();
                    self.set_success("Vault initialized and unlocked.");
                    if auto_mount {
                        self.direct_mount_all();
                    }
                }
                BgResult::DirectUnlocked {
                    status,
                    index,
                    auto_mount,
                } => {
                    self.device_status = Some(status);
                    self.volumes = index.volumes;
                    self.entries = index.entries;
                    self.sync_draft_volume_paths();
                    if self.config.session_timeout_minutes > 0 {
                        self.direct_session_expires = Some(
                            Instant::now()
                                + Duration::from_secs(self.config.session_timeout_minutes * 60),
                        );
                    }
                    if auto_mount {
                        self.direct_mount_all();
                    } else {
                        self.set_success("Vault unlocked.");
                    }
                    if !self.unmapped_volumes().is_empty() {
                        self.active_tab = ActiveTab::Mounts;
                    }
                }
                BgResult::DirectLocked { status } => {
                    self.device_status = Some(status);
                    self.volumes.clear();
                    self.entries.clear();
                    self.direct_session_expires = None;
                    self.session_remaining_secs = None;
                    self.set_success("Vault unmounted and locked.");
                }
                BgResult::DirectPasswordChanged => {
                    self.set_success(
                        "Master password updated. All existing encrypted files remain intact.",
                    );
                }
                BgResult::DirectFormatted { status } => {
                    self.device_status = Some(status);
                    self.volumes.clear();
                    self.entries.clear();
                    self.direct_session_expires = None;
                    self.session_remaining_secs = None;
                    self.set_success("SD card formatted. Ready to initialize a new vault.");
                    self.active_tab = ActiveTab::Dashboard;
                    self.wizard.open();
                }
                BgResult::SystemActionDone {
                    message,
                    install_status,
                } => {
                    self.install_status = install_status;
                    self.set_success(message.clone());
                    self.log(message);
                    self.trigger_daemon_poll(ctx, false);
                }
                BgResult::BoardLogs(res) => {
                    self.board_logs_loading = false;
                    match res {
                        Ok(raw) => {
                            self.board_logs_error = None;
                            self.board_logs = format_board_logs(&raw);
                        }
                        Err(e) => {
                            self.board_logs_error = Some(e);
                        }
                    }
                }
                BgResult::BoardLogsCleared(res) => {
                    self.board_logs_loading = false;
                    match res {
                        Ok(()) => {
                            self.board_logs.clear();
                            self.board_logs_error = None;
                            self.set_success("Board SD logs cleared.");
                        }
                        Err(e) => {
                            self.board_logs_error = Some(e.clone());
                            self.set_error(e);
                        }
                    }
                }
                BgResult::Error(err) => {
                    self.log(format!("Error: {}", err));
                    self.set_error(err);
                }
            }
        }

        if !self.daemon_connected {
            let io_active = self
                .direct_mounted
                .values()
                .any(|m| m.control().is_io_active());
            let io_generation = self
                .direct_mounted
                .values()
                .map(|m| m.control().io_generation())
                .max()
                .unwrap_or(0);
            let io_seen = io_active || io_generation != self.direct_last_io_generation;
            self.direct_last_io_generation = io_generation;
            if io_seen && self.config.session_timeout_minutes > 0 {
                self.direct_session_expires = Some(
                    Instant::now()
                        + Duration::from_secs(self.config.session_timeout_minutes * 60),
                );
            }
            if let Some(exp) = self.direct_session_expires {
                if Instant::now() >= exp && !io_active {
                    self.direct_session_expires = None;
                    self.session_remaining_secs = None;
                    self.start_lock(ctx);
                } else {
                    self.session_remaining_secs =
                        Some(exp.saturating_duration_since(Instant::now()).as_secs());
                }
            }
        }

        if !self.busy && self.last_poll.elapsed() >= Duration::from_secs(2) {
            self.trigger_daemon_poll(ctx, true);
        }
    }

    fn is_connected(&self) -> bool {
        self.device_info.is_some()
    }
}

impl eframe::App for EspVaultApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if !self.daemon_connected {
            self.direct_unmount();
            if let Some(ref c) = self.direct_client {
                let _ = c.lock().lock();
            }
        }
        self.unlock_password.zeroize();
        self.old_pw.zeroize();
        self.new_pw.zeroize();
        self.new_pw_confirm.zeroize();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_bg(ctx);
        ctx.request_repaint_after(Duration::from_secs(1));

        // Left Sidebar (Brand + Navigation + Clean Non-Overlapping Bottom Footer)
        let side_resp = egui::SidePanel::left("nav_sidebar")
            .resizable(false)
            .exact_width(216.0)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_SIDEBAR)
                    .inner_margin(Margin::symmetric(14, 16)),
            )
            .show(ctx, |ui| {
                // Dedicated bottom footer reserved first via `show_inside` — zero collision possible!
                egui::TopBottomPanel::bottom("sidebar_footer")
                    .show_separator_line(false)
                    .frame(egui::Frame::new().fill(theme::BG_SIDEBAR).inner_margin(Margin::ZERO))
                    .show_inside(ui, |ui| {
                        divider(ui);
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if self.daemon_connected {
                                status_badge(
                                    ui,
                                    "Daemon Active",
                                    theme::SUCCESS,
                                    theme::SUCCESS_BG,
                                    theme::SUCCESS,
                                    theme::SUCCESS_FG,
                                );
                            } else {
                                status_badge(
                                    ui,
                                    "Standalone Mode",
                                    theme::TEXT_MUTED,
                                    theme::BG_CARD,
                                    theme::BORDER,
                                    theme::TEXT_SECONDARY,
                                );
                            }
                        });
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new("ESP-Vault v2.0  •  MIT License")
                                .size(11.0)
                                .color(theme::TEXT_MUTED),
                        );
                    });

                // Brand Header
                ui.horizontal(|ui| {
                    brand_logo(ui, 34.0);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(
                            egui::RichText::new("ESP-Vault")
                                .size(16.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.label(
                            egui::RichText::new("Hardware Key Manager")
                                .size(11.5)
                                .color(theme::TEXT_MUTED),
                        );
                    });
                });

                ui.add_space(16.0);
                ui.label(
                    egui::RichText::new("NAVIGATION")
                        .size(10.5)
                        .strong()
                        .color(theme::TEXT_MUTED),
                );
                ui.add_space(4.0);

                ui.spacing_mut().item_spacing.y = 4.0;
                if sidebar_nav(
                    ui,
                    self.active_tab == ActiveTab::Dashboard,
                    Icon::Dashboard,
                    "Dashboard",
                )
                .clicked()
                {
                    self.active_tab = ActiveTab::Dashboard;
                }
                let unmapped_cnt = self.unmapped_volumes().len();
                let mounts_label = if unmapped_cnt > 0 {
                    format!("Mount Points ({})", unmapped_cnt)
                } else {
                    "Mount Points".to_string()
                };
                if sidebar_nav(
                    ui,
                    self.active_tab == ActiveTab::Mounts,
                    Icon::Usb,
                    &mounts_label,
                )
                .clicked()
                {
                    self.active_tab = ActiveTab::Mounts;
                }
                if sidebar_nav(
                    ui,
                    self.active_tab == ActiveTab::Explorer,
                    Icon::Folder,
                    "SD Explorer",
                )
                .clicked()
                {
                    self.active_tab = ActiveTab::Explorer;
                }
                if sidebar_nav(
                    ui,
                    self.active_tab == ActiveTab::Display,
                    Icon::Display,
                    "OLED Display",
                )
                .clicked()
                {
                    self.active_tab = ActiveTab::Display;
                }
                if sidebar_nav(
                    ui,
                    self.active_tab == ActiveTab::Settings,
                    Icon::Sliders,
                    "Settings",
                )
                .clicked()
                {
                    self.active_tab = ActiveTab::Settings;
                }
                if sidebar_nav(
                    ui,
                    self.active_tab == ActiveTab::Security,
                    Icon::Lock,
                    "Security",
                )
                .clicked()
                {
                    self.active_tab = ActiveTab::Security;
                }
                let sys_label = if self.install_status.is_fully_installed() {
                    "System & Driver"
                } else {
                    "System & Driver *"
                };
                if sidebar_nav(
                    ui,
                    self.active_tab == ActiveTab::System,
                    Icon::Chip,
                    sys_label,
                )
                .clicked()
                {
                    self.active_tab = ActiveTab::System;
                }
                if sidebar_nav(
                    ui,
                    self.active_tab == ActiveTab::Logs,
                    Icon::Terminal,
                    "Activity Log",
                )
                .clicked()
                {
                    self.active_tab = ActiveTab::Logs;
                    if self.log_source == LogSource::Board && !self.board_logs_loading {
                        self.fetch_board_logs(ctx);
                    }
                }
            });

        // Crisp 1px vertical sidebar hairline
        let sb_rect = side_resp.response.rect;
        ctx.layer_painter(egui::LayerId::background()).line_segment(
            [
                Pos2::new(sb_rect.right(), sb_rect.top()),
                Pos2::new(sb_rect.right(), sb_rect.bottom()),
            ],
            Stroke::new(1.0_f32, theme::BORDER),
        );

        // Top Toolbar inside Main Area
        let hdr_resp = egui::TopBottomPanel::top("main_toolbar")
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_CANVAS)
                    .inner_margin(Margin::symmetric(24, 14)),
            )
            .show(ctx, |ui| {
                let (title, subtitle) = self.active_tab.title_and_subtitle();
                let avail_w = ui.available_width();
                let reserved_right = if self.is_mounted { 395.0 } else { 295.0 };

                let mut render_toolbar_controls = |ui: &mut egui::Ui| {
                    if let Some(ref st) = self.device_status {
                        let (dot, bg, border, fg) = match st.state {
                            VaultState::Unlocked => (
                                theme::SUCCESS,
                                theme::SUCCESS_BG,
                                theme::SUCCESS,
                                theme::SUCCESS_FG,
                            ),
                            VaultState::Locked => (
                                theme::WARNING,
                                theme::WARNING_BG,
                                theme::WARNING,
                                theme::WARNING_FG,
                            ),
                            VaultState::Uninitialized => (
                                theme::ACCENT,
                                theme::ACCENT_SOFT_BG,
                                theme::ACCENT,
                                theme::ACCENT_SOFT_FG,
                            ),
                            VaultState::NoSd => (
                                theme::DANGER,
                                theme::DANGER_BG,
                                theme::DANGER_BORDER,
                                theme::DANGER_FG,
                            ),
                        };
                        status_badge(ui, st.state.label(), dot, bg, border, fg);
                    } else {
                        status_badge(
                            ui,
                            "Disconnected",
                            theme::TEXT_MUTED,
                            theme::BG_CARD,
                            theme::BORDER,
                            theme::TEXT_SECONDARY,
                        );
                    }

                    if self.is_mounted {
                        let mount_badge = if self.mounted_volumes.len() > 1 {
                            format!("{} Mounted", self.mounted_volumes.len())
                        } else {
                            "Mounted".to_string()
                        };
                        status_badge(
                            ui,
                            &mount_badge,
                            theme::SUCCESS,
                            theme::SUCCESS_BG,
                            theme::SUCCESS,
                            theme::SUCCESS_FG,
                        );
                    }

                    if button(ui, !self.busy, BtnStyle::Ghost, "Sync")
                        .on_hover_text("Rescan serial ports & refresh device status")
                        .clicked()
                    {
                        self.start_refresh(ctx);
                    }

                    if !self.is_connected() {
                        if button(ui, !self.busy, BtnStyle::Primary, "Connect").clicked() {
                            self.start_connect(ctx);
                        }
                    } else if button(ui, !self.busy, BtnStyle::Secondary, "Disconnect").clicked() {
                        self.start_disconnect(ctx);
                    }
                };

                if avail_w < 610.0 {
                    // Compact window: stack title/subtitle above controls so zero overlap is possible
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(
                            egui::RichText::new(title)
                                .size(19.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.label(
                            egui::RichText::new(subtitle)
                                .size(12.5)
                                .color(theme::TEXT_SECONDARY),
                        );
                    });
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        render_toolbar_controls(ui);
                    });
                } else {
                    let left_max = (avail_w - reserved_right).max(180.0);
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(left_max, 0.0),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.set_max_width(left_max);
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.label(
                                    egui::RichText::new(title)
                                        .size(19.0)
                                        .strong()
                                        .color(theme::TEXT_PRIMARY),
                                );
                                ui.label(
                                    egui::RichText::new(subtitle)
                                        .size(12.5)
                                        .color(theme::TEXT_SECONDARY),
                                );
                            },
                        );

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            // Render inside a compact left-to-right group pushed to the right edge
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                render_toolbar_controls(ui);
                            });
                        });
                    });
                }
            });

        let hr = hdr_resp.response.rect;
        ctx.layer_painter(egui::LayerId::background()).line_segment(
            [
                Pos2::new(hr.left(), hr.bottom()),
                Pos2::new(hr.right(), hr.bottom()),
            ],
            Stroke::new(1.0_f32, theme::BORDER),
        );

        // Main Scrollable Workspace
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_CANVAS)
                    .inner_margin(Margin::symmetric(24, 18)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Constrain content width cleanly for balanced desktop proportions
                        let width_cap = if self.active_tab == ActiveTab::Display {
                            1160.0
                        } else {
                            920.0
                        };
                        let max_w = ui.available_width().min(width_cap);
                        ui.set_max_width(max_w);

                        // System driver install prompt banner
                        if !self.install_status.is_fully_installed()
                            && !self.dismiss_install_banner
                        {
                            let mut do_install = false;
                            let mut do_dismiss = false;
                            let busy = self.busy;
                            banner_card(
                                ui,
                                Icon::Chip,
                                theme::ACCENT_SOFT_BG,
                                theme::ACCENT,
                                theme::ACCENT_SOFT_FG,
                                "Background auto-mount service & launcher integration is not installed.",
                                |ui| {
                                    if button(ui, true, BtnStyle::Ghost, "Dismiss").clicked() {
                                        do_dismiss = true;
                                    }
                                    if button(ui, !busy, BtnStyle::Primary, "Install Now").clicked()
                                    {
                                        do_install = true;
                                    }
                                },
                            );
                            if do_dismiss {
                                self.dismiss_install_banner = true;
                            }
                            if do_install {
                                self.run_system_action(
                                    ctx,
                                    "Installing ESP-Vault to system...",
                                    install_to_system,
                                );
                            }
                            ui.add_space(12.0);
                        }

                        // Busy progress bar
                        if self.busy {
                            egui::Frame::new()
                                .fill(theme::BG_CARD)
                                .stroke(Stroke::new(1.0_f32, theme::BORDER))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::symmetric(14, 9))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        ui.label(
                                            egui::RichText::new(&self.busy_message)
                                                .size(13.0)
                                                .color(theme::ACCENT_SOFT_FG),
                                        );
                                    });
                                });
                            ui.add_space(12.0);
                        }

                        // Error / Success alerts (auto-hide after 5s unless hovered)
                        if let Some(ref mut err) = self.banner_error {
                            let mut close = false;
                            let hovered = banner_card(
                                ui,
                                Icon::Alert,
                                theme::DANGER_BG,
                                theme::DANGER_BORDER,
                                theme::DANGER_FG,
                                &err.text,
                                |ui| {
                                    if button(ui, true, BtnStyle::Ghost, "Close").clicked() {
                                        close = true;
                                    }
                                },
                            );
                            let expired = err.tick(hovered);
                            if close || expired {
                                self.banner_error = None;
                            } else {
                                ctx.request_repaint_after(Duration::from_millis(100));
                            }
                            ui.add_space(12.0);
                        }

                        if let Some(ref mut ok) = self.banner_success {
                            let mut close = false;
                            let hovered = banner_card(
                                ui,
                                Icon::Check,
                                theme::SUCCESS_BG,
                                theme::SUCCESS,
                                theme::SUCCESS_FG,
                                &ok.text,
                                |ui| {
                                    if button(ui, true, BtnStyle::Ghost, "Close").clicked() {
                                        close = true;
                                    }
                                },
                            );
                            let expired = ok.tick(hovered);
                            if close || expired {
                                self.banner_success = None;
                            } else {
                                ctx.request_repaint_after(Duration::from_millis(100));
                            }
                            ui.add_space(12.0);
                        }

                        // Unmapped volumes alert banner (cross-PC / v1->v2 migration enforcement)
                        let unmapped_count = self.unmapped_volumes().len();
                        let is_unlocked = self
                            .device_status
                            .as_ref()
                            .map(|s| s.state == VaultState::Unlocked)
                            .unwrap_or(false);
                        if is_unlocked && unmapped_count > 0 && self.active_tab != ActiveTab::Mounts
                        {
                            let mut go_mounts = false;
                            banner_card(
                                ui,
                                Icon::Alert,
                                theme::WARNING_BG,
                                theme::WARNING,
                                theme::WARNING_FG,
                                &format!(
                                    "{} encrypted volume(s) on this ESP32 have no local mount folder on this PC.",
                                    unmapped_count
                                ),
                                |ui| {
                                    if button(ui, true, BtnStyle::Primary, "Configure Mounts")
                                        .clicked()
                                    {
                                        go_mounts = true;
                                    }
                                },
                            );
                            if go_mounts {
                                self.active_tab = ActiveTab::Mounts;
                            }
                            ui.add_space(12.0);
                        }

                        match self.active_tab {
                            ActiveTab::Dashboard => self.render_dashboard_tab(ui, ctx),
                            ActiveTab::Mounts => self.render_mounts_tab(ui, ctx),
                            ActiveTab::Explorer => self.render_explorer_tab(ui, ctx),
                            ActiveTab::Display => self.display_tab.render(ui, ctx),
                            ActiveTab::Settings => self.render_settings_tab(ui, ctx),
                            ActiveTab::Security => self.render_security_tab(ui, ctx),
                            ActiveTab::System => self.render_system_tab(ui, ctx),
                            ActiveTab::Logs => self.render_logs_tab(ui),
                        }
                    });
            });
    }
}

impl EspVaultApp {
    fn render_dashboard_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let avail_w = ui.available_width();
        let gap = 12.0;

        let (port_val, port_sub) = match &self.config.port_mode {
            PortMode::Auto => {
                if let Some(ref p) = self.resolved_port {
                    let board = self
                        .device_info
                        .as_ref()
                        .map(|i| format!("Auto  •  FW v{}", i.firmware_version))
                        .unwrap_or_else(|| "Auto-detected".into());
                    (p.clone(), board)
                } else if let Some(ref cp) = self.config.cached_port {
                    ("Offline".to_string(), format!("Auto  •  Cached {}", cp))
                } else {
                    ("Scanning...".to_string(), "Auto-detect enabled".to_string())
                }
            }
            PortMode::Manual(p) => {
                let sub = if self.is_connected() {
                    "Manual port  •  Online"
                } else {
                    "Manual port  •  Offline"
                };
                (p.clone(), sub.to_string())
            }
        };

        let (sd_val, sd_sub, sd_prog) = if let Some(ref st) = self.device_status {
            if st.sd_present {
                let used_mb = st.sd_used_bytes as f64 / (1024.0 * 1024.0);
                let total_mb = st.sd_total_bytes as f64 / (1024.0 * 1024.0);
                let frac = if st.sd_total_bytes > 0 {
                    (st.sd_used_bytes as f32 / st.sd_total_bytes as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                (
                    format!("{:.1} / {:.1} MB", used_mb, total_mb),
                    String::new(),
                    Some(frac),
                )
            } else {
                ("No SD Card".into(), "Insert FAT32 microSD".into(), None)
            }
        } else {
            ("Not connected".into(), "Connect module to read SD".into(), None)
        };

        let file_cnt = self.entries.iter().filter(|e| !e.is_dir).count();
        let dir_cnt = self.entries.iter().filter(|e| e.is_dir).count();
        let entries_sub = if self
            .device_status
            .as_ref()
            .map(|s| s.state == VaultState::Unlocked)
            .unwrap_or(false)
        {
            format!("{} files  •  {} folders", file_cnt, dir_cnt)
        } else if self.config.session_timeout_minutes == 0 {
            "Timeout: Unlimited".into()
        } else {
            format!("Timeout: {} min", self.config.session_timeout_minutes)
        };

        let sess_val = if let Some(secs) = self.session_remaining_secs {
            format!("{:02}:{:02} left", secs / 60, secs % 60)
        } else if self.is_mounted {
            "Unlimited".into()
        } else {
            "Inactive".into()
        };

        if avail_w >= 500.0 {
            let tile_w = (avail_w - gap * 2.0) / 3.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                metric_tile(
                    ui,
                    tile_w,
                    "DEVICE & PORT",
                    &port_val,
                    &port_sub,
                    Icon::Usb,
                    theme::ACCENT_SOFT_FG,
                    None,
                );
                metric_tile(
                    ui,
                    tile_w,
                    "MICROSD STORAGE",
                    &sd_val,
                    &sd_sub,
                    Icon::SdCard,
                    theme::SUCCESS,
                    sd_prog,
                );
                metric_tile(
                    ui,
                    tile_w,
                    "ACTIVE SESSION",
                    &sess_val,
                    &entries_sub,
                    Icon::Clock,
                    theme::WARNING,
                    None,
                );
            });
        } else {
            metric_tile(
                ui,
                avail_w,
                "DEVICE & PORT",
                &port_val,
                &port_sub,
                Icon::Usb,
                theme::ACCENT_SOFT_FG,
                None,
            );
            ui.add_space(8.0);
            metric_tile(
                ui,
                avail_w,
                "MICROSD STORAGE",
                &sd_val,
                &sd_sub,
                Icon::SdCard,
                theme::SUCCESS,
                sd_prog,
            );
            ui.add_space(8.0);
            metric_tile(
                ui,
                avail_w,
                "ACTIVE SESSION",
                &sess_val,
                &entries_sub,
                Icon::Clock,
                theme::WARNING,
                None,
            );
        }

        ui.add_space(16.0);

        let Some(st) = self.device_status.clone() else {
            section_card(ui, |ui| {
                ui.label(
                    egui::RichText::new("No ESP-Vault Module Connected")
                        .size(17.0)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Connect your flashed ESP32-CAM AI-Thinker with a FAT32 microSD card via USB. ESP-Vault automatically scans serial ports with caching and selects your module.",
                    )
                    .size(13.0)
                    .color(theme::TEXT_SECONDARY),
                );
                ui.add_space(12.0);
                if button(ui, !self.busy, BtnStyle::Primary, "Scan & Connect Now").clicked() {
                    self.start_connect(ctx);
                }
            });
            return;
        };

        if self.wizard.active {
            let sd_total_mb = st.sd_total_bytes as f64 / (1024.0 * 1024.0);
            match render_wizard(
                ui,
                &mut self.wizard,
                &mut self.draft_mount_point,
                st.sd_present,
                sd_total_mb,
                self.busy,
            ) {
                WizardAction::None => {}
                WizardAction::PickMountFolder => {
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        self.draft_mount_point = folder.to_string_lossy().into_owned();
                    }
                }
                WizardAction::FinishInit {
                    password,
                    auto_mount,
                    volume_label,
                } => {
                    self.start_init_vault(ctx, password, auto_mount, volume_label);
                }
                WizardAction::Cancel => {
                    self.wizard.close();
                }
            }
            return;
        }

        match st.state {
            VaultState::NoSd => {
                banner_card(
                    ui,
                    Icon::Alert,
                    theme::DANGER_BG,
                    theme::DANGER_BORDER,
                    theme::DANGER_FG,
                    "No microSD card detected in the ESP32-CAM slot. Insert a FAT32 card and click Sync.",
                    |_| {},
                );
            }
            VaultState::Uninitialized => {
                section_card(ui, |ui| {
                    ui.label(
                        egui::RichText::new("Vault Not Initialized")
                            .size(17.0)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(
                            "This microSD card does not contain an ESP-Vault header yet. Run the Setup Wizard to set your master password and generate a hardware NVS pepper.",
                        )
                        .size(13.0)
                        .color(theme::TEXT_SECONDARY),
                    );
                    ui.add_space(12.0);
                    if button(ui, !self.busy, BtnStyle::Primary, "Launch Setup Wizard").clicked() {
                        self.wizard.open();
                    }
                });
            }
            VaultState::Locked => {
                section_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
                        paint_icon(ui.painter(), r, Icon::Lock, theme::WARNING);
                        ui.label(
                            egui::RichText::new("Unlock Encrypted Vault")
                                .size(17.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                    });
                    ui.add_space(4.0);
                    let configured_cnt = self.volume_mounts.len();
                    let sub_msg = if configured_cnt == 0 {
                        "Local mount folders will be assigned per volume right after unlock."
                            .to_string()
                    } else if configured_cnt == 1 {
                        format!(
                            "Configured mount point: {}",
                            self.volume_mounts
                                .values()
                                .next()
                                .map(String::as_str)
                                .unwrap_or("")
                        )
                    } else {
                        format!(
                            "{} mount points configured on this computer.",
                            configured_cnt
                        )
                    };
                    ui.label(
                        egui::RichText::new(sub_msg)
                            .size(12.5)
                            .color(theme::TEXT_SECONDARY),
                    );
                    divider(ui);

                    ui.horizontal(|ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.unlock_password)
                                .password(!self.show_unlock_pw)
                                .desired_width(320.0)
                                .hint_text("Enter master password..."),
                        );
                        if resp.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            && !self.busy
                        {
                            self.start_unlock(ctx, true);
                        }
                        ui.checkbox(&mut self.show_unlock_pw, "Show");
                    });

                    if st.failed_attempts > 0 {
                        icon_text(
                            ui,
                            Icon::Alert,
                            theme::WARNING,
                            &format!("Failed unlock attempts: {}", st.failed_attempts),
                        );
                    }

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if button(ui, !self.busy, BtnStyle::Primary, "Unlock & Mount").clicked() {
                            self.start_unlock(ctx, true);
                        }
                        if button(ui, !self.busy, BtnStyle::Secondary, "Unlock Only").clicked() {
                            self.start_unlock(ctx, false);
                        }
                    });
                });
            }
            VaultState::Unlocked => {
                section_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
                        paint_icon(ui.painter(), r, Icon::Unlock, theme::SUCCESS);
                        ui.label(
                            egui::RichText::new("Vault Unlocked")
                                .size(17.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if button(ui, !self.busy, BtnStyle::Secondary, "Manage Mount Points")
                                .clicked()
                            {
                                self.active_tab = ActiveTab::Mounts;
                            }
                        });
                    });
                    divider(ui);

                    let vols = self.volumes.clone();
                    if vols.is_empty() {
                        ui.label(
                            egui::RichText::new("No volumes found. Open Mount Points to create one.")
                                .size(13.0)
                                .color(theme::TEXT_SECONDARY),
                        );
                    } else {
                        for (idx, v) in vols.iter().enumerate() {
                            if idx > 0 {
                                ui.add_space(6.0);
                            }
                            let mapped = self.volume_mounts.get(&v.id).cloned();
                            let is_vol_mounted = self.mounted_volumes.contains(&v.id);
                            let sub = match mapped.as_deref() {
                                Some(p) => format!("{}  •  ID {}", p, v.id),
                                None => format!("Not mapped on this PC  •  ID {}", v.id),
                            };
                            pref_row(ui, &v.label, &sub, |ui| {
                                if is_vol_mounted {
                                    if button(ui, !self.busy, BtnStyle::Secondary, "Unmount")
                                        .clicked()
                                    {
                                        self.start_unmount_volume(ctx, v.id.clone());
                                    }
                                    if let Some(ref p) = mapped {
                                        if button(ui, true, BtnStyle::Primary, "Open Folder")
                                            .clicked()
                                        {
                                            let _ =
                                                std::process::Command::new("xdg-open").arg(p).spawn();
                                        }
                                    }
                                } else if mapped.is_some() {
                                    if button(ui, !self.busy, BtnStyle::Primary, "Mount").clicked()
                                    {
                                        self.start_mount_volume(ctx, v.id.clone());
                                    }
                                } else if button(ui, true, BtnStyle::Primary, "Assign Folder")
                                    .clicked()
                                {
                                    self.active_tab = ActiveTab::Mounts;
                                }
                            });
                        }
                    }

                    divider(ui);

                    pref_row(
                        ui,
                        "Vault Security Session",
                        "Locking immediately wipes all decrypted RAM buffers and arms locked gatekeepers",
                        |ui| {
                            if button(ui, !self.busy, BtnStyle::Danger, "Lock Vault").clicked() {
                                self.start_lock(ctx);
                            }
                            if self.is_mounted {
                                if button(ui, !self.busy, BtnStyle::Secondary, "Unmount All")
                                    .clicked()
                                {
                                    self.start_unmount(ctx);
                                }
                            } else if !self.volume_mounts.is_empty() {
                                if button(ui, !self.busy, BtnStyle::Secondary, "Mount All")
                                    .clicked()
                                {
                                    self.start_mount_all(ctx);
                                }
                            }
                            if self.daemon_connected && self.config.session_timeout_minutes > 0 {
                                if button(ui, !self.busy, BtnStyle::Secondary, "Extend Timer")
                                    .clicked()
                                {
                                    self.dispatch_ipc(
                                        ctx,
                                        IpcRequest::ExtendSession,
                                        "Extending session...",
                                        5,
                                    );
                                }
                            }
                        },
                    );
                });
            }
        }
    }

    fn render_mounts_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let unlocked = self
            .device_status
            .as_ref()
            .map(|s| s.state == VaultState::Unlocked)
            .unwrap_or(false);

        if !unlocked {
            section_card(ui, |ui| {
                icon_text(
                    ui,
                    Icon::Lock,
                    theme::WARNING,
                    "Unlock your ESP-Vault on the Dashboard to manage device volumes and mount points.",
                );
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(
                        "Each volume has its own unique random ID and label stored inside the encrypted ESP32 index, and maps to an independent folder on this computer.",
                    )
                    .size(12.5)
                    .color(theme::TEXT_SECONDARY),
                );
                if !self.volume_mounts.is_empty() {
                    divider(ui);
                    ui.label(
                        egui::RichText::new("Saved local mappings on this PC:")
                            .size(12.5)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    ui.add_space(4.0);
                    for (vid, path) in &self.volume_mounts {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(vid)
                                    .monospace()
                                    .size(12.0)
                                    .color(theme::ACCENT_SOFT_FG),
                            );
                            ui.label(
                                egui::RichText::new("→")
                                    .size(12.0)
                                    .color(theme::TEXT_MUTED),
                            );
                            ui.monospace(path);
                        });
                    }
                }
            });
            return;
        }

        let is_legacy_fw = self.volumes.iter().any(|v| v.id.is_empty());
        if is_legacy_fw {
            banner_card(
                ui,
                Icon::Chip,
                theme::ACCENT_SOFT_BG,
                theme::ACCENT,
                theme::ACCENT_SOFT_FG,
                "ESP32 is still running legacy firmware v1.x. Hold IO16 for 5s and run `esp-vault flash` to upgrade to v2.0 (lossless migration & multi-volume support).",
                |_| {},
            );
            ui.add_space(12.0);
        }

        let unmapped = self.unmapped_volumes();
        if !unmapped.is_empty() {
            banner_card(
                ui,
                Icon::Alert,
                theme::WARNING_BG,
                theme::WARNING,
                theme::WARNING_FG,
                &format!(
                    "{} volume(s) on this ESP32 are not mapped to a folder on this PC yet. Assign a local folder below to mount them.",
                    unmapped.len()
                ),
                |_| {},
            );
            ui.add_space(12.0);
        }

        // Existing volumes on the connected ESP32
        section_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("Device Encrypted Volumes")
                            .size(16.0)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    ui.label(
                        egui::RichText::new(
                            "Volumes are stored inside the ESP32 encrypted index; mount folders are configured per computer.",
                        )
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if self.is_mounted {
                        if button(ui, !self.busy, BtnStyle::Secondary, "Unmount All").clicked() {
                            self.start_unmount(ctx);
                        }
                    }
                    if button(ui, !self.busy, BtnStyle::Primary, "Mount All").clicked() {
                        self.start_mount_all(ctx);
                    }
                });
            });
            divider(ui);

            let vols = self.volumes.clone();
            if vols.is_empty() {
                ui.label(
                    egui::RichText::new("No encrypted volumes exist on this device yet. Create one below.")
                        .color(theme::TEXT_MUTED),
                );
            } else {
                for (idx, v) in vols.iter().enumerate() {
                    if idx > 0 {
                        ui.add_space(10.0);
                    }
                    let (file_cnt, dir_cnt) = if v.id.is_empty() {
                        (
                            self.entries.iter().filter(|e| !e.is_dir).count(),
                            self.entries.iter().filter(|e| e.is_dir).count(),
                        )
                    } else {
                        let prefix = format!("{}/", v.id);
                        (
                            self.entries
                                .iter()
                                .filter(|e| !e.is_dir && e.path.starts_with(&prefix))
                                .count(),
                            self.entries
                                .iter()
                                .filter(|e| e.is_dir && e.path.starts_with(&prefix))
                                .count(),
                        )
                    };
                    let is_vol_mounted = self.mounted_volumes.contains(&v.id);
                    let saved_path = self.volume_mounts.get(&v.id).cloned().or_else(|| {
                        if v.id.is_empty() {
                            self.config.configured_mount_point().map(str::to_string)
                        } else {
                            None
                        }
                    });

                    egui::Frame::new()
                        .fill(theme::BG_SUBTLE)
                        .stroke(Stroke::new(
                            1.0_f32,
                            if saved_path.is_none() {
                                theme::WARNING
                            } else {
                                theme::BORDER
                            },
                        ))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());

                            // Top row: Label (or inline Rename) + ID + Status badge
                            ui.horizontal(|ui| {
                                if self.renaming_volume_id.as_deref() == Some(v.id.as_str()) {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.rename_volume_input)
                                            .desired_width(200.0)
                                            .hint_text("Volume label..."),
                                    );
                                    if button(
                                        ui,
                                        !self.busy && !self.rename_volume_input.trim().is_empty(),
                                        BtnStyle::Primary,
                                        "Save",
                                    )
                                    .clicked()
                                    {
                                        let new_lbl = self.rename_volume_input.clone();
                                        self.renaming_volume_id = None;
                                        self.start_rename_volume(ctx, v.id.clone(), new_lbl);
                                    }
                                    if button(ui, !self.busy, BtnStyle::Ghost, "Cancel").clicked() {
                                        self.renaming_volume_id = None;
                                    }
                                } else {
                                    ui.label(
                                        egui::RichText::new(&v.label)
                                            .size(14.5)
                                            .strong()
                                            .color(theme::TEXT_PRIMARY),
                                    );
                                    ui.add_space(4.0);
                                    let id_badge = if v.id.is_empty() {
                                        "Legacy v1.x".to_string()
                                    } else {
                                        format!("ID: {}", v.id)
                                    };
                                    ui.label(
                                        egui::RichText::new(id_badge)
                                            .monospace()
                                            .size(11.5)
                                            .color(theme::TEXT_MUTED),
                                    );
                                    ui.add_space(6.0);
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} files • {} dirs",
                                            file_cnt, dir_cnt
                                        ))
                                        .size(11.5)
                                        .color(theme::TEXT_SECONDARY),
                                    );
                                }

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if is_vol_mounted {
                                        status_badge(
                                            ui,
                                            "Mounted",
                                            theme::SUCCESS,
                                            theme::SUCCESS_BG,
                                            theme::SUCCESS,
                                            theme::SUCCESS_FG,
                                        );
                                    } else if saved_path.is_none() {
                                        status_badge(
                                            ui,
                                            "Unmapped",
                                            theme::WARNING,
                                            theme::WARNING_BG,
                                            theme::WARNING,
                                            theme::WARNING_FG,
                                        );
                                    } else {
                                        status_badge(
                                            ui,
                                            "Unmounted",
                                            theme::TEXT_MUTED,
                                            theme::BG_CARD,
                                            theme::BORDER,
                                            theme::TEXT_SECONDARY,
                                        );
                                    }
                                });
                            });

                            ui.add_space(8.0);

                            // Path input + Browse + Mount/Save actions
                            let draft = self
                                .draft_volume_paths
                                .entry(v.id.clone())
                                .or_insert_with(|| saved_path.clone().unwrap_or_default())
                                .clone();
                            let mut edited_draft = draft.clone();
                            let path_dirty =
                                saved_path.as_deref().unwrap_or("") != edited_draft.trim();

                            let mut action_save_mount = false;
                            let mut action_unmount = false;
                            let mut action_mount = false;
                            let mut action_open: Option<String> = None;

                            ui.horizontal_wrapped(|ui| {
                                let path_edit_w =
                                    (ui.available_width() - 220.0).clamp(140.0, 340.0);
                                ui.add(
                                    egui::TextEdit::singleline(&mut edited_draft)
                                        .desired_width(path_edit_w)
                                        .hint_text("/home/user/vault-folder"),
                                );
                                if button(ui, !self.busy, BtnStyle::Secondary, "Browse...").clicked()
                                {
                                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                        edited_draft = folder.to_string_lossy().into_owned();
                                    }
                                }

                                if path_dirty && !edited_draft.trim().is_empty() {
                                    if button(
                                        ui,
                                        !self.busy,
                                        BtnStyle::Primary,
                                        "Save & Mount",
                                    )
                                    .clicked()
                                    {
                                        action_save_mount = true;
                                    }
                                } else if is_vol_mounted {
                                    if let Some(ref p) = saved_path {
                                        if button(ui, true, BtnStyle::Primary, "Open").clicked() {
                                            action_open = Some(p.clone());
                                        }
                                    }
                                    if button(ui, !self.busy, BtnStyle::Secondary, "Unmount")
                                        .clicked()
                                    {
                                        action_unmount = true;
                                    }
                                } else if !edited_draft.trim().is_empty() {
                                    if button(ui, !self.busy, BtnStyle::Primary, "Mount").clicked()
                                    {
                                        action_mount = true;
                                    }
                                }
                            });
                            self.draft_volume_paths
                                .insert(v.id.clone(), edited_draft.clone());

                            if action_save_mount {
                                self.start_set_volume_mount(
                                    ctx,
                                    v.id.clone(),
                                    Some(edited_draft.clone()),
                                    true,
                                );
                            } else if action_unmount {
                                self.start_unmount_volume(ctx, v.id.clone());
                            } else if action_mount {
                                if saved_path.is_none() {
                                    self.start_set_volume_mount(
                                        ctx,
                                        v.id.clone(),
                                        Some(edited_draft.clone()),
                                        true,
                                    );
                                } else {
                                    self.start_mount_volume(ctx, v.id.clone());
                                }
                            } else if let Some(p) = action_open {
                                let _ = std::process::Command::new("xdg-open").arg(p).spawn();
                            }

                            ui.add_space(6.0);

                            // Bottom row: Rename & Delete volume
                            ui.horizontal(|ui| {
                                if !v.id.is_empty()
                                    && self.renaming_volume_id.as_deref() != Some(v.id.as_str())
                                {
                                    if button(ui, !self.busy, BtnStyle::Ghost, "Rename").clicked() {
                                        self.renaming_volume_id = Some(v.id.clone());
                                        self.rename_volume_input = v.label.clone();
                                    }
                                }
                                if saved_path.is_some() {
                                    if button(ui, !self.busy, BtnStyle::Ghost, "Unassign Path")
                                        .clicked()
                                    {
                                        self.draft_volume_paths.insert(v.id.clone(), String::new());
                                        self.start_set_volume_mount(ctx, v.id.clone(), None, false);
                                    }
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if self.deleting_volume_id.as_deref() == Some(v.id.as_str()) {
                                        if button(
                                            ui,
                                            !self.busy,
                                            BtnStyle::Danger,
                                            "Confirm Delete",
                                        )
                                        .clicked()
                                        {
                                            self.deleting_volume_id = None;
                                            self.start_delete_volume(ctx, v.id.clone());
                                        }
                                        if button(ui, !self.busy, BtnStyle::Ghost, "Cancel")
                                            .clicked()
                                        {
                                            self.deleting_volume_id = None;
                                        }
                                    } else if vols.len() > 1 {
                                        if button(ui, !self.busy, BtnStyle::Ghost, "Delete Volume")
                                            .clicked()
                                        {
                                            self.deleting_volume_id = Some(v.id.clone());
                                        }
                                    }
                                });
                            });
                        });
                }
            }
        });

        ui.add_space(16.0);

        // Create new encrypted volume card
        section_card(ui, |ui| {
            ui.label(
                egui::RichText::new("Create New Encrypted Volume")
                    .size(16.0)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
            ui.label(
                egui::RichText::new(
                    "Generates a unique hardware-TRNG ID inside ESP32 for an isolated encrypted folder.",
                )
                .size(12.5)
                .color(theme::TEXT_SECONDARY),
            );
            divider(ui);

            egui::Grid::new("new_vol_grid")
                .num_columns(2)
                .spacing([16.0, 10.0])
                .show(ui, |ui| {
                    ui.label("Volume label");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_volume_label)
                            .desired_width(280.0)
                            .hint_text("e.g. Work SSH, Personal Docs"),
                    );
                    ui.end_row();

                    ui.label("Local mount folder");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_volume_mount_path)
                                .desired_width(280.0)
                                .hint_text("Optional — choose folder to mount immediately"),
                        );
                        if button(ui, !self.busy, BtnStyle::Secondary, "Browse...").clicked() {
                            if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                self.new_volume_mount_path =
                                    folder.to_string_lossy().into_owned();
                            }
                        }
                    });
                    ui.end_row();
                });

            ui.add_space(10.0);
            let can_create = !self.busy && !self.new_volume_label.trim().is_empty();
            let btn_lbl = if self.new_volume_mount_path.trim().is_empty() {
                "Create Volume"
            } else {
                "Create & Mount Volume"
            };
            if button(ui, can_create, BtnStyle::Primary, btn_lbl).clicked() {
                let lbl = std::mem::take(&mut self.new_volume_label);
                let mp = std::mem::take(&mut self.new_volume_mount_path);
                let mp_opt = if mp.trim().is_empty() { None } else { Some(mp) };
                self.start_create_volume(ctx, lbl, mp_opt);
            }
        });
    }

    fn render_explorer_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let unlocked = self
            .device_status
            .as_ref()
            .map(|s| s.state == VaultState::Unlocked)
            .unwrap_or(false);

        section_card(ui, |ui| {
            if !unlocked {
                icon_text(
                    ui,
                    Icon::Lock,
                    theme::WARNING,
                    "Vault is locked. Unlock it on the Dashboard to view the encrypted microSD structure.",
                );
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "All filenames, permissions, and directory hierarchy are stored encrypted inside /vault/index.enc.",
                    )
                    .size(12.5)
                    .color(theme::TEXT_SECONDARY),
                );
                return;
            }

            // Volume filter bar
            if !self.volumes.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    let all_sel = self.explorer_volume_filter.is_none();
                    if ui.selectable_label(all_sel, "All Volumes").clicked() {
                        self.explorer_volume_filter = None;
                        self.selected_entry_path = None;
                    }
                    let vols = self.volumes.clone();
                    for v in vols {
                        let sel = self.explorer_volume_filter.as_deref() == Some(v.id.as_str());
                        if ui.selectable_label(sel, &v.label).clicked() {
                            self.explorer_volume_filter = Some(v.id);
                            self.selected_entry_path = None;
                        }
                    }
                });
                ui.add_space(6.0);
            }

            let target_vol_id = self
                .explorer_volume_filter
                .clone()
                .or_else(|| self.volumes.first().map(|v| v.id.clone()))
                .unwrap_or_default();

            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.explorer_search)
                        .desired_width(170.0)
                        .hint_text("Search files..."),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_folder_name)
                        .desired_width(160.0)
                        .hint_text("New folder path..."),
                );
                if button(
                    ui,
                    !self.busy && !self.new_folder_name.trim().is_empty(),
                    BtnStyle::Secondary,
                    "Create Folder",
                )
                .clicked()
                {
                    let raw = std::mem::take(&mut self.new_folder_name);
                    let rel = raw.trim().trim_matches('/');
                    let full_dev_path = if target_vol_id.is_empty() {
                        rel.to_string()
                    } else {
                        format!("{}/{}", target_vol_id, rel)
                    };
                    self.start_mkdir(ctx, full_dev_path);
                }
                if button(ui, !self.busy, BtnStyle::Ghost, "Refresh").clicked() {
                    self.start_refresh(ctx);
                }
            });

            ui.add_space(8.0);

            let filtered_entries: Vec<VaultEntry> = match self.explorer_volume_filter.as_deref() {
                Some(vid) if !vid.is_empty() => {
                    let prefix = format!("{}/", vid);
                    self.entries
                        .iter()
                        .filter(|e| e.path.starts_with(&prefix))
                        .cloned()
                        .collect()
                }
                _ => self.entries.clone(),
            };

            egui::Frame::new()
                .fill(theme::BG_SUBTLE)
                .stroke(Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.set_min_height(180.0);

                    if filtered_entries.is_empty() {
                        ui.label(
                            egui::RichText::new(
                                "No files in this volume yet. Copy files into the mounted folder or create a directory above.",
                            )
                            .color(theme::TEXT_MUTED),
                        );
                    } else {
                        let filter = self.explorer_search.trim().to_lowercase();
                        let tree = build_tree(&filtered_entries, &filter);
                        let mut clicked_path: Option<String> = None;
                        render_tree_node(
                            ui,
                            &tree,
                            "",
                            self.selected_entry_path.as_deref(),
                            &mut clicked_path,
                        );
                        if let Some(p) = clicked_path {
                            self.selected_entry_path = Some(p);
                        }
                    }
                });

            if let Some(sel) = self.selected_entry_path.clone() {
                if let Some(entry) = self.entries.iter().find(|e| e.path == sel).cloned() {
                    divider(ui);
                    // Resolve the real local mounted path from the volume ID prefix
                    let (vol_label, rel_in_vol, local_mount) =
                        if let Some((vid, rel)) = entry.path.split_once('/') {
                            let lbl = self
                                .volumes
                                .iter()
                                .find(|v| v.id == vid)
                                .map(|v| v.label.clone())
                                .unwrap_or_else(|| vid.to_string());
                            let mp = self.volume_mounts.get(vid).cloned();
                            (Some(lbl), rel.to_string(), mp)
                        } else {
                            (None, entry.path.clone(), self.config.mount_point.clone())
                        };
                    let full_mounted = match local_mount {
                        Some(ref mp) if !mp.trim().is_empty() => {
                            PathBuf::from(mp.trim()).join(&rel_in_vol)
                        }
                        _ => PathBuf::from(&rel_in_vol),
                    };
                    let display_title = match vol_label {
                        Some(lbl) => format!("[{}]  {}", lbl, rel_in_vol),
                        None => rel_in_vol.clone(),
                    };
                    let mut meta = format!("Mode {:04o}", entry.mode & 0o7777);
                    if !entry.is_dir {
                        meta.push_str(&format!("  •  {} bytes", entry.size));
                    }
                    if entry.mtime > 0 {
                        if let Some(dt) = DateTime::<Utc>::from_timestamp(entry.mtime as i64, 0) {
                            meta.push_str(&format!(
                                "  •  {}",
                                dt.with_timezone(&Local).format("%Y-%m-%d %H:%M")
                            ));
                        }
                    }
                    pref_row(ui, &display_title, &meta, |ui| {
                        if button(ui, !self.busy, BtnStyle::Danger, "Delete").clicked() {
                            self.selected_entry_path = None;
                            self.start_delete(ctx, entry.path.clone());
                        }
                        if button(ui, true, BtnStyle::Secondary, "Copy Mounted Path").clicked() {
                            ctx.copy_text(full_mounted.to_string_lossy().into_owned());
                            self.set_success(format!("Copied path: {}", full_mounted.display()));
                        }
                    });
                }
            }
        });
    }

    fn render_settings_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        section_card(ui, |ui| {
            let detected_sub = if self.draft_port_is_auto {
                if let Some(ref p) = self.resolved_port {
                    format!("Auto-discovery active — currently connected on {}", p)
                } else if let Some(ref cp) = self.config.cached_port {
                    format!("Auto-discovery active — last cached device: {}", cp)
                } else {
                    "Scans /dev/ttyUSB* and /dev/ttyACM* with hotplug caching".into()
                }
            } else {
                "Connect only to the explicitly selected serial port".into()
            };

            pref_row(ui, "Serial Port Discovery Mode", &detected_sub, |ui| {
                ui.selectable_value(&mut self.draft_port_is_auto, false, "Manual");
                ui.selectable_value(&mut self.draft_port_is_auto, true, "Auto");
            });

            if !self.draft_port_is_auto {
                divider(ui);
                pref_row(
                    ui,
                    "Manual Serial Port",
                    "Explicitly target a specific USB-UART interface",
                    |ui| {
                        if button(ui, true, BtnStyle::Ghost, "Rescan").clicked() {
                            self.available_ports = list_serial_ports();
                        }
                        egui::ComboBox::from_id_salt("manual_port_combo")
                            .selected_text(&self.draft_manual_port)
                            .width(155.0)
                            .show_ui(ui, |ui| {
                                for p in &self.available_ports {
                                    ui.selectable_value(
                                        &mut self.draft_manual_port,
                                        p.clone(),
                                        p,
                                    );
                                }
                            });
                    },
                );
            }

            divider(ui);

            pref_row(
                ui,
                "Encrypted Volumes & Mount Points",
                &format!(
                    "{} volume mount point(s) configured on this PC",
                    self.volume_mounts.len()
                ),
                |ui| {
                    if button(ui, true, BtnStyle::Secondary, "Manage Mount Points").clicked() {
                        self.active_tab = ActiveTab::Mounts;
                    }
                },
            );

            divider(ui);

            pref_row(
                ui,
                "Auto-Mount on Boot & Hotplug",
                "Prompt for master password automatically when ESP32-CAM is detected",
                |ui| {
                    ui.checkbox(&mut self.config.auto_mount_on_connect, "Enabled");
                },
            );

            divider(ui);

            pref_row(
                ui,
                "Auto-Lock on USB Disconnect",
                "Immediately unmount FUSE and wipe RAM buffers if the cable is unplugged",
                |ui| {
                    ui.checkbox(&mut self.config.auto_lock_on_disconnect, "Enabled");
                },
            );

            divider(ui);

            pref_row(
                ui,
                "Session Timeout (Minutes)",
                "Automatically unmount and lock after N minutes (0 = unlimited)",
                |ui| {
                    for &(mins, label) in
                        &[(0u64, "Off"), (60, "60m"), (30, "30m"), (15, "15m"), (5, "5m")]
                    {
                        let active = self.config.session_timeout_minutes == mins;
                        if ui.selectable_label(active, label).clicked() {
                            self.config.session_timeout_minutes = mins;
                        }
                    }
                    ui.add(
                        egui::DragValue::new(&mut self.config.session_timeout_minutes)
                            .range(0..=480)
                            .suffix(" min"),
                    );
                },
            );

            divider(ui);
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if button(ui, !self.busy, BtnStyle::Primary, "Save & Apply Settings").clicked()
                    {
                        self.config.port_mode = if self.draft_port_is_auto {
                            PortMode::Auto
                        } else {
                            PortMode::Manual(self.draft_manual_port.clone())
                        };
                        match self.config.save() {
                            Ok(()) => {
                                self.log("Saved configuration to ~/.config/esp-vault/config.json");
                                if self.daemon_connected {
                                    self.dispatch_ipc(
                                        ctx,
                                        IpcRequest::ReloadConfig,
                                        "Applying settings to daemon...",
                                        5,
                                    );
                                } else {
                                    self.set_success("Settings saved.");
                                }
                            }
                            Err(e) => {
                                self.set_error(format!("Failed to save config: {}", e));
                            }
                        }
                    }
                });
            });
        });
    }

    fn render_security_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let can_change = self
            .device_status
            .as_ref()
            .map(|s| s.state == VaultState::Locked || s.state == VaultState::Unlocked)
            .unwrap_or(false);

        section_card(ui, |ui| {
            ui.label(
                egui::RichText::new("Change Master Password")
                    .size(16.5)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
            ui.label(
                egui::RichText::new(
                    "Re-wraps the 256-bit Data Encryption Key (DEK) in /vault.hdr without re-encrypting stored files.",
                )
                .size(12.5)
                .color(theme::TEXT_SECONDARY),
            );
            divider(ui);

            if !can_change {
                icon_text(
                    ui,
                    Icon::Lock,
                    theme::WARNING,
                    "Connect an initialized ESP-Vault module to change its master password.",
                );
            } else {
                egui::Grid::new("chg_pw_grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("Current password");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.old_pw)
                                .password(!self.show_change_pw)
                                .desired_width(280.0),
                        );
                        ui.end_row();

                        ui.label("New password");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_pw)
                                .password(!self.show_change_pw)
                                .desired_width(280.0),
                        );
                        ui.end_row();

                        ui.label("Confirm new password");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_pw_confirm)
                                .password(!self.show_change_pw)
                                .desired_width(280.0),
                        );
                        ui.end_row();
                    });

                ui.checkbox(&mut self.show_change_pw, "Show passwords");
                let (score, label, color) = password_strength(&self.new_pw);
                progress_bar(ui, score, color);
                ui.label(egui::RichText::new(label).size(12.0).color(color));
                ui.add_space(6.0);
                if button(ui, !self.busy, BtnStyle::Primary, "Update Master Password").clicked() {
                    self.start_change_password(ctx);
                }
            }
        });

        ui.add_space(16.0);

        section_card(ui, |ui| {
            ui.label(
                egui::RichText::new("Format microSD Card (Danger Zone)")
                    .size(16.5)
                    .strong()
                    .color(theme::DANGER_FG),
            );
            ui.label(
                egui::RichText::new(
                    "Permanently destroys all encrypted files and headers on the microSD card.",
                )
                .size(12.5)
                .color(theme::TEXT_SECONDARY),
            );
            divider(ui);

            if !self.is_connected() {
                icon_text(
                    ui,
                    Icon::Alert,
                    theme::WARNING,
                    "Connect your ESP32-CAM module first.",
                );
            } else {
                pref_row(
                    ui,
                    "Regenerate Hardware NVS Pepper",
                    "Invalidates any previous SD card backups bound to this ESP32",
                    |ui| {
                        ui.checkbox(&mut self.format_regen_pepper, "Regenerate");
                    },
                );
                divider(ui);
                pref_row(
                    ui,
                    "Confirm Destruction",
                    "Type FORMAT in uppercase to unlock the wipe action",
                    |ui| {
                        let confirmed = self.format_confirm_text.trim() == "FORMAT";
                        if button(
                            ui,
                            confirmed && !self.busy,
                            BtnStyle::Danger,
                            "Format & Reset Vault",
                        )
                        .clicked()
                        {
                            self.start_format_sd(ctx);
                        }
                        ui.add(
                            egui::TextEdit::singleline(&mut self.format_confirm_text)
                                .desired_width(110.0)
                                .hint_text("FORMAT"),
                        );
                    },
                );
            }
        });
    }

    fn render_system_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let st = self.install_status.clone();

        section_card(ui, |ui| {
            install_row(
                ui,
                "CLI & GUI Binary",
                &st.bin_path.display().to_string(),
                st.bin_installed,
            );
            divider(ui);
            install_row(
                ui,
                "Desktop App Launcher",
                &st.desktop_path.display().to_string(),
                st.desktop_installed,
            );
            divider(ui);
            install_row(
                ui,
                "Vector SVG Icon",
                &st.icon_path.display().to_string(),
                st.icon_installed,
            );
            divider(ui);
            install_row(
                ui,
                "Systemd User Auto-Mount Service",
                &st.service_path.display().to_string(),
                st.service_installed,
            );
            divider(ui);
            install_row(
                ui,
                "Background Daemon Runtime",
                if st.service_active {
                    "esp-vaultd.service is active and monitoring USB hotplug"
                } else {
                    "esp-vaultd.service is stopped"
                },
                st.service_active,
            );
            divider(ui);
            install_row(
                ui,
                "USB Serial udev Rule",
                &st.udev_path.display().to_string(),
                st.udev_installed,
            );

            divider(ui);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let install_label = if st.is_fully_installed() {
                    "Reinstall Driver & Manager"
                } else {
                    "Install Driver & Manager"
                };
                if button(ui, !self.busy, BtnStyle::Primary, install_label).clicked() {
                    self.run_system_action(
                        ctx,
                        "Installing ESP-Vault to system...",
                        install_to_system,
                    );
                }

                if st.service_installed {
                    if button(ui, !self.busy, BtnStyle::Secondary, "Restart Daemon").clicked() {
                        self.run_system_action(ctx, "Restarting esp-vaultd.service...", || {
                            control_daemon_service("restart")
                        });
                    }
                    if st.service_active
                        && button(ui, !self.busy, BtnStyle::Secondary, "Stop Daemon").clicked()
                    {
                        self.run_system_action(ctx, "Stopping esp-vaultd.service...", || {
                            control_daemon_service("stop")
                        });
                    }
                    if button(ui, !self.busy, BtnStyle::Danger, "Uninstall").clicked() {
                        self.run_system_action(
                            ctx,
                            "Uninstalling ESP-Vault from system...",
                            uninstall_from_system,
                        );
                    }
                }

                if button(ui, true, BtnStyle::Ghost, "Test Unlock Dialog").clicked() {
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe).arg("unlock-prompt").spawn();
                    }
                }

                if button(ui, true, BtnStyle::Ghost, "Re-check").clicked() {
                    self.install_status = check_installation();
                    self.trigger_daemon_poll(ctx, false);
                }
            });
        });

        if !st.udev_installed {
            ui.add_space(12.0);
            let cmd = "sudo cp udev/70-esp-vault.rules /etc/udev/rules.d/ && sudo udevadm control --reload-rules && sudo udevadm trigger -s tty";
            let mut copied = false;
            banner_card(
                ui,
                Icon::Alert,
                theme::WARNING_BG,
                theme::WARNING,
                theme::WARNING_FG,
                "udev rule /etc/udev/rules.d/70-esp-vault.rules is missing for non-root USB access.",
                |ui| {
                    if button(ui, true, BtnStyle::Secondary, "Copy Install Command").clicked() {
                        ctx.copy_text(cmd.to_string());
                        copied = true;
                    }
                },
            );
            if copied {
                self.set_success("Copied udev install command to clipboard.");
            }
        }
    }

    fn fetch_board_logs(&mut self, ctx: &egui::Context) {
        if self.board_logs_loading {
            return;
        }
        self.board_logs_loading = true;
        self.board_logs_error = None;
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        if self.daemon_connected {
            std::thread::spawn(move || {
                let res = match send_ipc(&IpcRequest::GetBoardLogs, 8) {
                    Ok(IpcResponse::BoardLogs { logs }) => Ok(logs),
                    Ok(IpcResponse::Err { error }) => Err(error),
                    Ok(_) => Err("Unexpected daemon response".into()),
                    Err(e) => Err(e.to_string()),
                };
                let _ = tx.send(BgResult::BoardLogs(res));
                ctx.request_repaint();
            });
        } else if let Some(client) = self.direct_client.clone() {
            std::thread::spawn(move || {
                let res = client
                    .lock()
                    .get_board_logs()
                    .map_err(|e| e.to_string());
                let _ = tx.send(BgResult::BoardLogs(res));
                ctx.request_repaint();
            });
        } else {
            self.board_logs_loading = false;
            self.board_logs_error = Some("No ESP-Vault device connected.".into());
        }
    }

    fn clear_board_logs(&mut self, ctx: &egui::Context) {
        if self.board_logs_loading {
            return;
        }
        self.board_logs_loading = true;
        self.board_logs_error = None;
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        if self.daemon_connected {
            std::thread::spawn(move || {
                let res = match send_ipc(&IpcRequest::ClearBoardLogs, 6) {
                    Ok(IpcResponse::Ok { .. }) => Ok(()),
                    Ok(IpcResponse::Err { error }) => Err(error),
                    Ok(_) => Err("Unexpected daemon response".into()),
                    Err(e) => Err(e.to_string()),
                };
                let _ = tx.send(BgResult::BoardLogsCleared(res));
                ctx.request_repaint();
            });
        } else if let Some(client) = self.direct_client.clone() {
            std::thread::spawn(move || {
                let res = client
                    .lock()
                    .clear_board_logs()
                    .map_err(|e| e.to_string());
                let _ = tx.send(BgResult::BoardLogsCleared(res));
                ctx.request_repaint();
            });
        } else {
            self.board_logs_loading = false;
            self.board_logs_error = Some("No ESP-Vault device connected.".into());
        }
    }

    fn render_logs_tab(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        section_card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if button(
                    ui,
                    true,
                    if self.log_source == LogSource::Driver {
                        BtnStyle::Primary
                    } else {
                        BtnStyle::Secondary
                    },
                    &format!("Driver Events ({})", self.logs.len()),
                )
                .clicked()
                {
                    self.log_source = LogSource::Driver;
                }
                if button(
                    ui,
                    true,
                    if self.log_source == LogSource::Board {
                        BtnStyle::Primary
                    } else {
                        BtnStyle::Secondary
                    },
                    &format!("Board SD Log (30m) ({})", self.board_logs.len()),
                )
                .clicked()
                {
                    self.log_source = LogSource::Board;
                    self.fetch_board_logs(&ctx);
                }

                match self.log_source {
                    LogSource::Driver => {
                        if button(ui, true, BtnStyle::Ghost, "Clear Log").clicked() {
                            self.logs.clear();
                        }
                    }
                    LogSource::Board => {
                        let connected =
                            self.resolved_port.is_some() || self.direct_client.is_some();
                        if button(
                            ui,
                            connected && !self.board_logs_loading,
                            BtnStyle::Secondary,
                            if self.board_logs_loading {
                                "Loading..."
                            } else {
                                "Refresh"
                            },
                        )
                        .clicked()
                        {
                            self.fetch_board_logs(&ctx);
                        }
                        if button(
                            ui,
                            connected && !self.board_logs_loading,
                            BtnStyle::Ghost,
                            "Clear SD Log",
                        )
                        .clicked()
                        {
                            self.clear_board_logs(&ctx);
                        }
                    }
                }
            });

            if self.log_source == LogSource::Board {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Stored in /board.log on the microSD card (automatically trimmed to the last 30 minutes).",
                    )
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
                );
                if let Some(ref err) = self.board_logs_error {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(err)
                            .size(12.0)
                            .color(theme::DANGER_FG),
                    );
                }
            }

            ui.add_space(6.0);
            egui::Frame::new()
                .fill(theme::BG_SUBTLE)
                .stroke(Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.set_min_height(260.0);
                    let lines: &[String] = match self.log_source {
                        LogSource::Driver => &self.logs,
                        LogSource::Board => &self.board_logs,
                    };
                    if lines.is_empty() {
                        let empty_msg = match self.log_source {
                            LogSource::Driver => "No driver events recorded yet.",
                            LogSource::Board => {
                                if self.board_logs_loading {
                                    "Reading /board.log from ESP32 microSD..."
                                } else {
                                    "No board log entries in the last 30 minutes."
                                }
                            }
                        };
                        ui.label(
                            egui::RichText::new(empty_msg)
                                .monospace()
                                .size(12.0)
                                .color(theme::TEXT_MUTED),
                        );
                    } else {
                        egui::ScrollArea::vertical()
                            .max_height(360.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in lines {
                                    ui.label(
                                        egui::RichText::new(line)
                                            .monospace()
                                            .size(12.0)
                                            .color(theme::TEXT_SECONDARY),
                                    );
                                }
                            });
                    }
                });
        });
    }
}

fn format_board_logs(raw: &str) -> Vec<String> {
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let mut parts = line.splitn(3, '|');
            if let (Some(ts_s), Some(up_s), Some(msg)) = (parts.next(), parts.next(), parts.next())
            {
                if let (Ok(ts), Ok(up_ms)) = (ts_s.parse::<i64>(), up_s.parse::<u64>()) {
                    let time_label = if ts > 0 {
                        DateTime::<Utc>::from_timestamp(ts, 0)
                            .map(|dt| dt.with_timezone(&Local).format("%H:%M:%S").to_string())
                            .unwrap_or_else(|| format!("+{}ms", up_ms))
                    } else {
                        format!("boot +{:.2}s", up_ms as f64 / 1000.0)
                    };
                    return format!("[{}] {}", time_label, msg);
                }
            }
            line.to_string()
        })
        .collect()
}

fn install_row(ui: &mut egui::Ui, title: &str, path_or_desc: &str, installed: bool) {
    pref_row(ui, title, path_or_desc, |ui| {
        if installed {
            status_badge(
                ui,
                "Installed",
                theme::SUCCESS,
                theme::SUCCESS_BG,
                theme::SUCCESS,
                theme::SUCCESS_FG,
            );
        } else {
            status_badge(
                ui,
                "Missing",
                theme::DANGER,
                theme::DANGER_BG,
                theme::DANGER_BORDER,
                theme::DANGER_FG,
            );
        }
    });
}

#[derive(Default)]
struct TreeNode {
    dirs: BTreeMap<String, TreeNode>,
    files: Vec<VaultEntry>,
    dir_entry: Option<VaultEntry>,
}

fn build_tree(entries: &[VaultEntry], filter: &str) -> TreeNode {
    let mut root = TreeNode::default();
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));

    let mut matched_dirs: BTreeSet<String> = BTreeSet::new();
    if !filter.is_empty() {
        for e in &sorted {
            if e.path.to_lowercase().contains(filter) {
                let mut cur = e.path.as_str();
                while let Some((parent, _)) = cur.rsplit_once('/') {
                    matched_dirs.insert(parent.to_string());
                    cur = parent;
                }
            }
        }
    }

    for e in sorted {
        if !filter.is_empty()
            && !e.path.to_lowercase().contains(filter)
            && !(e.is_dir && matched_dirs.contains(&e.path))
        {
            continue;
        }
        let parts: Vec<&str> = e.path.split('/').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            continue;
        }
        let mut node = &mut root;
        if e.is_dir {
            for p in &parts {
                node = node.dirs.entry((*p).to_string()).or_default();
            }
            node.dir_entry = Some(e);
        } else {
            for p in &parts[..parts.len() - 1] {
                node = node.dirs.entry((*p).to_string()).or_default();
            }
            node.files.push(e);
        }
    }
    root
}

fn render_tree_node(
    ui: &mut egui::Ui,
    node: &TreeNode,
    prefix: &str,
    selected: Option<&str>,
    clicked: &mut Option<String>,
) {
    for (dir_name, child) in &node.dirs {
        let full_path = if prefix.is_empty() {
            dir_name.clone()
        } else {
            format!("{}/{}", prefix, dir_name)
        };
        let is_sel = selected == Some(full_path.as_str());
        let header = egui::CollapsingHeader::new(
            egui::RichText::new(dir_name).strong().color(if is_sel {
                theme::ACCENT_SOFT_FG
            } else {
                theme::TEXT_PRIMARY
            }),
        )
        .default_open(true)
        .id_salt(format!("dir_{}", full_path));

        let resp = header.show(ui, |ui| {
            render_tree_node(ui, child, &full_path, selected, clicked);
        });
        if resp.header_response.clicked() && child.dir_entry.is_some() {
            *clicked = Some(full_path);
        }
    }

    for f in &node.files {
        let name = f.path.rsplit('/').next().unwrap_or(&f.path);
        let is_sel = selected == Some(f.path.as_str());
        let icon = if name.contains("id_") || name.ends_with(".pem") || name.ends_with(".key") {
            Icon::Key
        } else {
            Icon::File
        };
        ui.horizontal(|ui| {
            let (ir, _) = ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
            paint_icon(
                ui.painter(),
                ir,
                icon,
                if icon == Icon::Key {
                    theme::SUCCESS_FG
                } else {
                    theme::TEXT_SECONDARY
                },
            );
            let label = format!("{}   ({} B, {:04o})", name, f.size, f.mode & 0o7777);
            if ui.selectable_label(is_sel, label).clicked() {
                *clicked = Some(f.path.clone());
            }
        });
    }
}
