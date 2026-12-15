use crate::ui_kit::{brand_logo, button, configure_theme, divider, theme, BtnStyle};
use eframe::egui::{self, Align, CornerRadius, Layout, Margin, Stroke};
use esp_vault_core::{send_ipc, DaemonSnapshot, IpcRequest, IpcResponse, VaultConfig, VaultState};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use zeroize::Zeroize;

enum PromptBg {
    Unlocked,
    Failed(String),
    ShouldClose,
    PollOk(DaemonSnapshot),
    PollErr,
}

struct UnlockPromptApp {
    snapshot: Option<DaemonSnapshot>,
    config: VaultConfig,
    mount_point_input: String,
    needs_mount_selection: bool,
    password: String,
    show_password: bool,
    auto_focus_done: bool,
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
        let existing_mp = config
            .configured_mount_point()
            .map(str::to_string)
            .unwrap_or_default();
        let needs_mount_selection = existing_mp.is_empty();
        let (tx, rx) = mpsc::channel();
        Self {
            snapshot,
            config,
            mount_point_input: existing_mp,
            needs_mount_selection,
            password: String::new(),
            show_password: false,
            auto_focus_done: false,
            busy: false,
            error: None,
            last_watch_poll: Instant::now(),
            watch_in_flight: false,
            consecutive_ipc_errors: 0,
            tx,
            rx,
        }
    }

    fn submit(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let mp = self.mount_point_input.trim().to_string();
        if mp.is_empty() {
            self.error = Some("Please choose a mount directory first.".into());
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
                mount_point: Some(mp),
            };
            pw.zeroize();
            let res = match send_ipc(&req, 30) {
                Ok(IpcResponse::Ok { .. }) => PromptBg::Unlocked,
                Ok(IpcResponse::Err { error }) => PromptBg::Failed(error),
                Err(e) => PromptBg::Failed(e.to_string()),
            };
            let _ = tx.send(res);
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
                PromptBg::Unlocked | PromptBg::ShouldClose => {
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

        // Periodic daemon check (auto-close if disconnected or unlocked elsewhere)
        if !self.busy && !self.watch_in_flight && self.last_watch_poll.elapsed() >= Duration::from_millis(800) {
            self.last_watch_poll = Instant::now();
            self.watch_in_flight = true;
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let msg = match send_ipc(&IpcRequest::GetState, 4) {
                    Ok(IpcResponse::Ok { snapshot, .. }) => {
                        let gone_or_unlocked = !snapshot.connected
                            || snapshot
                                .device_status
                                .as_ref()
                                .map(|s| s.state == VaultState::Unlocked)
                                .unwrap_or(false);
                        if gone_or_unlocked {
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

                ui.horizontal(|ui| {
                    brand_logo(ui, 38.0);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new("Unlock ESP-Vault")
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

                ui.add_space(10.0);

                if self.needs_mount_selection {
                    egui::Frame::new()
                        .fill(theme::BG_CARD)
                        .stroke(Stroke::new(1.0_f32, theme::BORDER))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("Mount directory:")
                                        .size(12.5)
                                        .strong()
                                        .color(theme::ACCENT_SOFT_FG),
                                );
                                if !self.mount_point_input.trim().is_empty() {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ui.small_button("Done").clicked() {
                                            self.needs_mount_selection = false;
                                            ctx.send_viewport_cmd(
                                                egui::ViewportCommand::InnerSize(egui::vec2(
                                                    450.0, 335.0,
                                                )),
                                            );
                                        }
                                    });
                                }
                            });
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.mount_point_input)
                                        .desired_width(275.0)
                                        .hint_text("Select mount directory..."),
                                );
                                if button(ui, !self.busy, BtnStyle::Secondary, "Browse...").clicked() {
                                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                        self.mount_point_input =
                                            folder.to_string_lossy().into_owned();
                                    }
                                }
                            });
                        });
                } else {
                    egui::Frame::new()
                        .fill(theme::BG_CARD)
                        .stroke(Stroke::new(1.0_f32, theme::BORDER))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("Mount Point")
                                        .size(12.0)
                                        .color(theme::TEXT_SECONDARY),
                                );
                                ui.add_space(6.0);
                                ui.monospace(&self.mount_point_input);
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .add_enabled(!self.busy, egui::Button::new("Edit").small())
                                        .clicked()
                                    {
                                        self.needs_mount_selection = true;
                                        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                                            egui::vec2(450.0, 385.0),
                                        ));
                                    }
                                });
                            });
                            ui.add_space(2.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("Session")
                                        .size(12.0)
                                        .color(theme::TEXT_SECONDARY),
                                );
                                ui.add_space(28.0);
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
                }

                ui.add_space(10.0);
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
                if !self.auto_focus_done && !self.needs_mount_selection {
                    resp.request_focus();
                    self.auto_focus_done = true;
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    self.submit(ctx);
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
                    let ready = !self.busy && !self.mount_point_input.trim().is_empty();
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if button(ui, ready, BtnStyle::Primary, "Unlock & Mount").clicked() {
                            self.submit(ctx);
                        }
                    });
                });
            });
    }
}

pub fn run_unlock_prompt() -> eframe::Result<()> {
    let cfg = VaultConfig::load();
    let height = if cfg.configured_mount_point().is_none() {
        375.0
    } else {
        335.0
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("esp-vault")
            .with_icon(crate::ui_kit::build_window_icon())
            .with_inner_size([450.0, height])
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
