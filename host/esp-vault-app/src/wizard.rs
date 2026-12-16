use crate::ui_kit::{
    button, divider, icon_text, progress_bar, section_card, status_badge, theme, BtnStyle, Icon,
};
use eframe::egui::{self, Align, CornerRadius, Layout, Margin, Stroke};
use zeroize::Zeroize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardStep {
    Welcome,
    SetPassword,
    ChooseMount,
    Ready,
}

pub struct SetupWizard {
    pub active: bool,
    pub step: WizardStep,
    pub password: String,
    pub password_confirm: String,
    pub show_password: bool,
    pub volume_label: String,
    pub auto_mount_after_init: bool,
}

impl Default for SetupWizard {
    fn default() -> Self {
        Self {
            active: false,
            step: WizardStep::Welcome,
            password: String::new(),
            password_confirm: String::new(),
            show_password: false,
            volume_label: "Default Vault".to_string(),
            auto_mount_after_init: true,
        }
    }
}

impl SetupWizard {
    pub fn reset(&mut self) {
        self.step = WizardStep::Welcome;
        self.password.zeroize();
        self.password_confirm.zeroize();
        self.show_password = false;
        self.volume_label = "Default Vault".to_string();
    }

    pub fn open(&mut self) {
        self.reset();
        self.active = true;
    }

    pub fn close(&mut self) {
        self.reset();
        self.active = false;
    }
}

pub enum WizardAction {
    None,
    PickMountFolder,
    FinishInit {
        password: String,
        auto_mount: bool,
        volume_label: String,
    },
    Cancel,
}

pub fn password_strength(pw: &str) -> (f32, &'static str, egui::Color32) {
    let len = pw.chars().count();
    let has_lower = pw.chars().any(|c| c.is_lowercase());
    let has_upper = pw.chars().any(|c| c.is_uppercase());
    let has_digit = pw.chars().any(|c| c.is_ascii_digit());
    let has_sym = pw.chars().any(|c| !c.is_alphanumeric());

    let mut score = 0.0f32;
    if len >= 4 {
        score += 0.2;
    }
    if len >= 8 {
        score += 0.25;
    }
    if len >= 12 {
        score += 0.2;
    }
    let classes = [has_lower, has_upper, has_digit, has_sym]
        .iter()
        .filter(|&&b| b)
        .count();
    score += (classes as f32) * 0.09;
    score = score.clamp(0.0, 1.0);

    if len < 4 {
        (score, "Too short (minimum 4 characters)", theme::DANGER)
    } else if score < 0.45 {
        (score, "Weak password", theme::WARNING)
    } else if score < 0.75 {
        (score, "Good password", theme::ACCENT)
    } else {
        (score, "Strong password", theme::SUCCESS)
    }
}

pub fn render_wizard(
    ui: &mut egui::Ui,
    wizard: &mut SetupWizard,
    mount_path: &mut String,
    sd_present: bool,
    sd_total_mb: f64,
    busy: bool,
) -> WizardAction {
    let mut action = WizardAction::None;

    section_card(ui, |ui| {
        let step_num = match wizard.step {
            WizardStep::Welcome => 1,
            WizardStep::SetPassword => 2,
            WizardStep::ChooseMount => 3,
            WizardStep::Ready => 4,
        };

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new("Initial Vault Setup")
                        .size(17.0)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                ui.label(
                    egui::RichText::new("Configure hardware-bound encryption on your microSD card")
                        .size(12.5)
                        .color(theme::TEXT_SECONDARY),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                status_badge(
                    ui,
                    &format!("Step {} of 4", step_num),
                    theme::ACCENT,
                    theme::ACCENT_SOFT_BG,
                    theme::ACCENT,
                    theme::ACCENT_SOFT_FG,
                );
            });
        });

        ui.add_space(6.0);
        progress_bar(ui, step_num as f32 / 4.0, theme::ACCENT);
        divider(ui);

        match wizard.step {
            WizardStep::Welcome => {
                for line in [
                    "No hardcoded secrets — your master password is never stored in firmware.",
                    "Hardware 2FA — a 256-bit random device pepper is generated inside ESP32 NVS.",
                    "AES-256-GCM encrypts all file blocks, metadata, and filenames on the microSD card.",
                    "Removing the microSD card and reading it in another PC reveals only encrypted blobs.",
                ] {
                    ui.label(
                        egui::RichText::new(format!("•  {}", line))
                            .size(13.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                }
                ui.add_space(10.0);

                if sd_present {
                    icon_text(
                        ui,
                        Icon::Check,
                        theme::SUCCESS,
                        &format!(
                            "microSD card detected ({:.1} MB) and ready for initialization.",
                            sd_total_mb
                        ),
                    );
                } else {
                    icon_text(
                        ui,
                        Icon::Alert,
                        theme::DANGER,
                        "No microSD card detected. Insert a FAT32 microSD card and click Sync.",
                    );
                }

                divider(ui);
                ui.horizontal(|ui| {
                    if button(ui, !busy, BtnStyle::Ghost, "Cancel").clicked() {
                        action = WizardAction::Cancel;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if button(ui, sd_present && !busy, BtnStyle::Primary, "Continue").clicked()
                        {
                            wizard.step = WizardStep::SetPassword;
                        }
                    });
                });
            }

            WizardStep::SetPassword => {
                egui::Grid::new("wiz_pw_grid")
                    .num_columns(2)
                    .spacing([16.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("Master password");
                        ui.add(
                            egui::TextEdit::singleline(&mut wizard.password)
                                .password(!wizard.show_password)
                                .desired_width(280.0),
                        );
                        ui.end_row();

                        ui.label("Confirm password");
                        ui.add(
                            egui::TextEdit::singleline(&mut wizard.password_confirm)
                                .password(!wizard.show_password)
                                .desired_width(280.0),
                        );
                        ui.end_row();
                    });

                ui.checkbox(&mut wizard.show_password, "Show password");
                ui.add_space(4.0);

                let (score, label, color) = password_strength(&wizard.password);
                progress_bar(ui, score, color);
                ui.label(egui::RichText::new(label).size(12.0).color(color));

                let matches =
                    !wizard.password.is_empty() && wizard.password == wizard.password_confirm;
                if !wizard.password_confirm.is_empty() && !matches {
                    icon_text(ui, Icon::Alert, theme::DANGER, "Passwords do not match.");
                }

                let valid = wizard.password.chars().count() >= 4 && matches;
                divider(ui);
                ui.horizontal(|ui| {
                    if button(ui, !busy, BtnStyle::Secondary, "Back").clicked() {
                        wizard.step = WizardStep::Welcome;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if button(ui, valid && !busy, BtnStyle::Primary, "Continue").clicked() {
                            wizard.step = WizardStep::ChooseMount;
                        }
                    });
                });
            }

            WizardStep::ChooseMount => {
                ui.label(
                    egui::RichText::new(
                        "Name your first encrypted volume (stored inside ESP32) and pick a local mount folder on this PC:",
                    )
                    .color(theme::TEXT_SECONDARY),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label("Volume label");
                    ui.add_space(12.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut wizard.volume_label)
                            .desired_width(240.0)
                            .hint_text("e.g. SSH Keys"),
                    );
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(mount_path)
                            .desired_width(360.0)
                            .hint_text("Select a mount directory..."),
                    );
                    if button(ui, !busy, BtnStyle::Secondary, "Browse...").clicked() {
                        action = WizardAction::PickMountFolder;
                    }
                });
                ui.add_space(6.0);
                ui.checkbox(
                    &mut wizard.auto_mount_after_init,
                    "Mount vault immediately after initialization",
                );

                divider(ui);
                ui.horizontal(|ui| {
                    if button(ui, !busy, BtnStyle::Secondary, "Back").clicked() {
                        wizard.step = WizardStep::SetPassword;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if button(
                            ui,
                            !mount_path.trim().is_empty() && !busy,
                            BtnStyle::Primary,
                            "Continue",
                        )
                        .clicked()
                        {
                            wizard.step = WizardStep::Ready;
                        }
                    });
                });
            }

            WizardStep::Ready => {
                egui::Frame::new()
                    .fill(theme::BG_SUBTLE)
                    .stroke(Stroke::new(1.0_f32, theme::BORDER))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::Grid::new("wiz_summary_grid")
                            .num_columns(2)
                            .spacing([20.0, 6.0])
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new("Volume Label")
                                        .color(theme::TEXT_SECONDARY),
                                );
                                ui.label(if wizard.volume_label.trim().is_empty() {
                                    "Default Vault"
                                } else {
                                    wizard.volume_label.trim()
                                });
                                ui.end_row();

                                ui.label(
                                    egui::RichText::new("Mount Point")
                                        .color(theme::TEXT_SECONDARY),
                                );
                                ui.monospace(&*mount_path);
                                ui.end_row();

                                ui.label(
                                    egui::RichText::new("Cryptography")
                                        .color(theme::TEXT_SECONDARY),
                                );
                                ui.label("AES-256-GCM + PBKDF2-HMAC-SHA256 + ESP32 NVS pepper");
                                ui.end_row();

                                ui.label(
                                    egui::RichText::new("Auto-Mount")
                                        .color(theme::TEXT_SECONDARY),
                                );
                                ui.label(if wizard.auto_mount_after_init {
                                    "Enabled"
                                } else {
                                    "Disabled"
                                });
                                ui.end_row();
                            });
                    });

                divider(ui);
                ui.horizontal(|ui| {
                    if button(ui, !busy, BtnStyle::Secondary, "Back").clicked() {
                        wizard.step = WizardStep::ChooseMount;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if button(ui, !busy, BtnStyle::Primary, "Initialize Vault").clicked() {
                            let lbl = wizard.volume_label.trim();
                            action = WizardAction::FinishInit {
                                password: wizard.password.clone(),
                                auto_mount: wizard.auto_mount_after_init,
                                volume_label: if lbl.is_empty() {
                                    "Default Vault".to_string()
                                } else {
                                    lbl.to_string()
                                },
                            };
                        }
                    });
                });
            }
        }
    });

    action
}
