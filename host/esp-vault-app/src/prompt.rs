use crate::ui_kit::{brand_logo, button, configure_theme, divider, theme, BtnStyle};
use eframe::egui::{self, Align, CornerRadius, Layout, Margin, Stroke};
use esp_vault_core::{
    send_ipc, DaemonSnapshot, IpcRequest, IpcResponse, VaultConfig, VaultState, VaultVolume,
};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use zeroize::Zeroize;

enum PromptBg {
    Unlocked(DaemonSnapshot),
    MountsSaved,
    Failed(String),
    ShouldClose,
    PollOk(DaemonSnapshot),
    PollErr,
}

#[derive(PartialEq, Eq)]
enum PromptStep {
    Unlock,
    AssignMounts,
}

struct UnlockPromptApp {
    step: PromptStep,
    snapshot: Option<DaemonSnapshot>,
    config: VaultConfig,
    password: String,
    show_password: bool,
    auto_focus_done: bool,
    unmapped_volumes: Vec<VaultVolume>,
    assign_paths: BTreeMap<String, String>,
    migrated_hint_used: bool,
    busy: bool,
    error: Option<String>,
    last_watch_poll: Instant,
    watch_in_flight: bool,
    consecutive_ipc_errors: u8,
    tx: Sender<PromptBg>,
    rx: Receiver<PromptBg>,
}

impl UnlockPromptApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_theme(&cc.egui_ctx);

        let snapshot = match send_ipc(&IpcRequest::GetState, 3) {
            Ok(IpcResponse::Ok { snapshot, .. }) => Some(snapshot),
            _ => None,
        };
        let config = VaultConfig::load();
        let (tx, rx) = mpsc::channel();
        Self {
            step: PromptStep::Unlock,
            snapshot,
            config,
            password: String::new(),
            show_password: false,
            auto_focus_done: false,
            unmapped_volumes: Vec::new(),
            assign_paths: BTreeMap::new(),
            migrated_hint_used: false,
            busy: false,
            error: None,
            last_watch_poll: Instant::now(),
            watch_in_flight: false,
            consecutive_ipc_errors: 0,
            tx,
            rx,
        }
    }

    fn submit_unlock(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        if self.password.is_empty() {
            self.error = Some("Please enter your master password.".into());
            return;
        }
        self.error = None;
        self.busy = true;
        let mut pw = std::mem::take(&mut self.password);
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        std::thread::spawn(move || {
            let req = IpcRequest::UnlockAndMount {
                password: pw.clone(),
                mount: true,
                mount_point: None,
            };
            pw.zeroize();
            let res = match send_ipc(&req, 90) {
                Ok(IpcResponse::Ok { snapshot, .. }) => PromptBg::Unlocked(snapshot),
                Ok(IpcResponse::Err { error }) => PromptBg::Failed(error),
                Ok(IpcResponse::BoardLogs { .. }) => PromptBg::Failed("Unexpected response".into()),
                Ok(_) => PromptBg::Failed("Unexpected response".into()),
                Err(e) => PromptBg::Failed(e.to_string()),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn enter_assign_mounts(&mut self, ctx: &egui::Context, snap: DaemonSnapshot) {
        let legacy_hint = self
            .config
            .configured_mount_point()
            .map(str::to_string)
            .filter(|h| !snap.volume_mounts.values().any(|p| p.trim() == h.trim()));

        let mut unmapped = Vec::new();
        let mut paths = BTreeMap::new();
        let mut used_hint = false;

        for v in &snap.volumes {
            if !v.id.is_empty() && !snap.volume_mounts.contains_key(&v.id) {
                let initial = if !used_hint {
                    if let Some(ref hint) = legacy_hint {
                        used_hint = true;
                        hint.clone()
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                paths.insert(v.id.clone(), initial);
                unmapped.push(v.clone());
            }
        }

        if unmapped.is_empty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        self.snapshot = Some(snap);
        self.unmapped_volumes = unmapped;
        self.assign_paths = paths;
        self.migrated_hint_used = used_hint;
        self.step = PromptStep::AssignMounts;
        self.error = None;

        let target_h = (250.0 + self.unmapped_volumes.len() as f32 * 82.0).clamp(360.0, 560.0);
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(520.0, target_h)));
    }

    fn submit_mounts(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let mut used: HashSet<String> = self
            .snapshot
            .as_ref()
            .map(|s| {
                s.volume_mounts
                    .iter()
                    .filter(|(k, _)| !k.is_empty())
                    .map(|(_, p)| p.trim().to_string())
                    .collect()
            })
            .unwrap_or_default();

        let mut mappings: Vec<(String, String)> = Vec::new();
        for v in &self.unmapped_volumes {
            let p = self
                .assign_paths
                .get(&v.id)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if p.is_empty() {
                self.error = Some(format!(
                    "Please choose a mount directory for '{}'.",
                    v.label
                ));
                return;
            }
            if !used.insert(p.clone()) {
                self.error = Some(format!(
                    "Mount path '{}' is already used by another volume. Each volume needs its own folder.",
                    p
                ));
                return;
            }
            mappings.push((v.id.clone(), p));
        }

        self.error = None;
        self.busy = true;
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        std::thread::spawn(move || {
            for (vol_id, path) in mappings {
                let req = IpcRequest::SetVolumeMount {
                    volume_id: vol_id,
                    mount_point: Some(path),
                    mount_now: true,
                };
                match send_ipc(&req, 20) {
                    Ok(IpcResponse::Ok { .. }) => {}
                    Ok(IpcResponse::Err { error }) => {
                        let _ = tx.send(PromptBg::Failed(error));
                        ctx.request_repaint();
                        return;
                    }
                    Ok(IpcResponse::BoardLogs { .. }) => {}
                    Ok(_) => {}
                    Err(e) => {
                        let _ = tx.send(PromptBg::Failed(e.to_string()));
                        ctx.request_repaint();
                        return;
                    }
                }
            }
            let _ = tx.send(PromptBg::MountsSaved);
            ctx.request_repaint();
        });
    }
}

impl eframe::App for UnlockPromptApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.password.zeroize();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                PromptBg::Unlocked(snap) => {
                    self.busy = false;
                    let has_unmapped = snap
                        .volumes
                        .iter()
                        .any(|v| !v.id.is_empty() && !snap.volume_mounts.contains_key(&v.id));
                    if has_unmapped {
                        self.enter_assign_mounts(ctx, snap);
                    } else {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        return;
                    }
                }
                PromptBg::MountsSaved | PromptBg::ShouldClose => {
                    self.busy = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                PromptBg::Failed(err) => {
                    self.busy = false;
                    self.error = Some(err);
                    self.auto_focus_done = false;
                }
                PromptBg::PollOk(snap) => {
                    self.watch_in_flight = false;
                    self.consecutive_ipc_errors = 0;
                    self.snapshot = Some(snap);
                }
                PromptBg::PollErr => {
                    self.watch_in_flight = false;
                    self.consecutive_ipc_errors = self.consecutive_ipc_errors.saturating_add(1);
                    if self.consecutive_ipc_errors >= 4 {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        return;
                    }
                }
            }
        }

        // Fast local check: if the serial device node disappeared, close immediately
        if let Some(ref snap) = self.snapshot {
            if let Some(ref port) = snap.resolved_port {
                if !Path::new(port).exists() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
            }
        }

        // Periodic daemon check (auto-close if disconnected, or unlocked elsewhere during step 1)
        if !self.busy
            && !self.watch_in_flight
            && self.last_watch_poll.elapsed() >= Duration::from_millis(800)
        {
            self.last_watch_poll = Instant::now();
            self.watch_in_flight = true;
            let in_assign_step = self.step == PromptStep::AssignMounts;
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let msg = match send_ipc(&IpcRequest::GetState, 4) {
                    Ok(IpcResponse::Ok { snapshot, .. }) => {
                        let is_unlocked = snapshot
                            .device_status
                            .as_ref()
                            .map(|s| s.state == VaultState::Unlocked)
                            .unwrap_or(false);
                        let should_close = if in_assign_step {
                            !snapshot.connected || !is_unlocked
                        } else {
                            !snapshot.connected || is_unlocked
                        };
                        if should_close {
                            PromptBg::ShouldClose
                        } else {
                            PromptBg::PollOk(snapshot)
                        }
                    }
                    _ => PromptBg::PollErr,
                };
                let _ = tx.send(msg);
                ctx.request_repaint();
            });
        }
        ctx.request_repaint_after(Duration::from_millis(250));

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG_CANVAS).inner_margin(20.0))
            .show(ctx, |ui| {
                let panel_w = ui.available_width();
                ui.set_max_width(panel_w);

                // Header
                ui.horizontal(|ui| {
                    brand_logo(ui, 38.0);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        let title = match self.step {
                            PromptStep::Unlock => "Unlock ESP-Vault",
                            PromptStep::AssignMounts => "Assign Mount Points",
                        };
                        ui.label(
                            egui::RichText::new(title)
                                .size(17.5)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        let subtitle = if let Some(ref snap) = self.snapshot {
                            let port = snap.resolved_port.as_deref().unwrap_or("Unknown port");
                            let board = snap
                                .device_info
                                .as_ref()
                                .map(|i| i.board_name.as_str())
                                .unwrap_or("ESP32-CAM");
                            format!("{}  •  {}", board, port)
                        } else {
                            "Hardware encrypted storage module".into()
                        };
                        ui.label(
                            egui::RichText::new(subtitle)
                                .size(12.0)
                                .color(theme::TEXT_SECONDARY),
                        );
                    });
                });

                ui.add_space(12.0);

                match self.step {
                    PromptStep::Unlock => self.render_unlock_step(ui, ctx),
                    PromptStep::AssignMounts => self.render_assign_mounts_step(ui, ctx),
                }
            });
    }
}

impl UnlockPromptApp {
    fn render_unlock_step(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::Frame::new()
            .fill(theme::BG_CARD)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Mount Points")
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.add_space(8.0);
                    let configured_cnt = self.config.volume_mounts.len();
                    let summary = if configured_cnt == 0 {
                        "Will be selected after unlock".to_string()
                    } else if configured_cnt == 1 {
                        self.config
                            .volume_mounts
                            .values()
                            .next()
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        format!("{} folders configured on this PC", configured_cnt)
                    };
                    ui.label(
                        egui::RichText::new(summary)
                            .size(12.5)
                            .color(theme::TEXT_PRIMARY),
                    );
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Session")
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.add_space(36.0);
                    let dur = if self.config.session_timeout_minutes == 0 {
                        "Unlimited".to_string()
                    } else {
                        format!("{} minutes", self.config.session_timeout_minutes)
                    };
                    ui.label(
                        egui::RichText::new(dur)
                            .size(12.5)
                            .strong()
                            .color(theme::ACCENT_SOFT_FG),
                    );
                });
            });

        ui.add_space(12.0);
        ui.label(
            egui::RichText::new("Master password")
                .size(12.5)
                .color(theme::TEXT_SECONDARY),
        );
        let resp = ui.add(
            egui::TextEdit::singleline(&mut self.password)
                .password(!self.show_password)
                .desired_width(ui.available_width())
                .hint_text("Enter master password..."),
        );
        if !self.auto_focus_done {
            resp.request_focus();
            self.auto_focus_done = true;
        }
        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            self.submit_unlock(ctx);
        }

        ui.checkbox(&mut self.show_password, "Show password");

        if let Some(ref err) = self.error {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(err)
                        .size(12.5)
                        .color(theme::DANGER_FG),
                )
                .wrap(),
            );
        }

        divider(ui);
        ui.horizontal(|ui| {
            if button(ui, !self.busy, BtnStyle::Secondary, "Cancel").clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            if self.busy {
                ui.spinner();
                ui.label(
                    egui::RichText::new("Verifying...")
                        .size(12.5)
                        .color(theme::ACCENT_SOFT_FG),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if button(ui, !self.busy, BtnStyle::Primary, "Unlock & Mount").clicked() {
                    self.submit_unlock(ctx);
                }
            });
        });
    }

    fn render_assign_mounts_step(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let info_msg = if self.migrated_hint_used {
            "Vault upgraded to multi-volume format (zero data loss). Confirm or pick a local folder for each volume:"
        } else {
            "This device has encrypted volumes without local mount folders on this PC. Choose where to mount each volume:"
        };
        ui.add(
            egui::Label::new(
                egui::RichText::new(info_msg)
                    .size(12.5)
                    .color(theme::TEXT_SECONDARY),
            )
            .wrap(),
        );
        ui.add_space(10.0);

        let scroll_h = (ui.available_height() - 88.0).max(120.0);
        egui::ScrollArea::vertical()
            .max_height(scroll_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let vols = self.unmapped_volumes.clone();
                for v in vols {
                    egui::Frame::new()
                        .fill(theme::BG_CARD)
                        .stroke(Stroke::new(1.0_f32, theme::BORDER))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(&v.label)
                                        .size(13.5)
                                        .strong()
                                        .color(theme::TEXT_PRIMARY),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        egui::RichText::new(format!("ID: {}", v.id))
                                            .monospace()
                                            .size(11.0)
                                            .color(theme::TEXT_MUTED),
                                    );
                                });
                            });
                            ui.add_space(6.0);
                            let entry = self.assign_paths.entry(v.id.clone()).or_default();
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(entry)
                                        .desired_width(345.0)
                                        .hint_text("/home/user/vault-folder"),
                                );
                                if button(ui, !self.busy, BtnStyle::Secondary, "Browse...").clicked()
                                {
                                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                        *entry = folder.to_string_lossy().into_owned();
                                    }
                                }
                            });
                        });
                    ui.add_space(8.0);
                }
            });

        if let Some(ref err) = self.error {
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(err)
                        .size(12.5)
                        .color(theme::DANGER_FG),
                )
                .wrap(),
            );
        }

        divider(ui);
        let all_filled = self.unmapped_volumes.iter().all(|v| {
            self.assign_paths
                .get(&v.id)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        });
        ui.horizontal(|ui| {
            if button(ui, !self.busy, BtnStyle::Secondary, "Later").clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            if self.busy {
                ui.spinner();
                ui.label(
                    egui::RichText::new("Mounting...")
                        .size(12.5)
                        .color(theme::ACCENT_SOFT_FG),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if button(ui, !self.busy && all_filled, BtnStyle::Primary, "Save & Mount All")
                    .clicked()
                {
                    self.submit_mounts(ctx);
                }
            });
        });
    }
}

pub fn run_unlock_prompt() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("esp-vault")
            .with_icon(crate::ui_kit::build_window_icon())
            .with_inner_size([450.0, 325.0])
            .with_resizable(false)
            .with_always_on_top()
            .with_title("Unlock ESP-Vault"),
        ..Default::default()
    };
    eframe::run_native(
        "Unlock ESP-Vault",
        options,
        Box::new(|cc| Ok(Box::new(UnlockPromptApp::new(cc)))),
    )
}
