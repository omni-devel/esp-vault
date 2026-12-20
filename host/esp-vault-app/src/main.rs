mod app;
mod cli;
mod daemon;
mod display_ui;
mod installer;
mod prompt;
mod ui_kit;
mod wizard;

use clap::Parser;
use cli::{run_cli, CliArgs};

fn main() -> eframe::Result<()> {
    env_logger::Builder::from_env(
        env_logger::Env::default()
            .default_filter_or("esp_vault=info,esp_vault_core=info,esp_vault_fuse=info,warn"),
    )
    .init();

    let args = CliArgs::parse();
    if let Some(cmd) = args.command {
        if let Err(err) = run_cli(cmd) {
            eprintln!("Error: {}", err);
            std::process::exit(1);
        }
        return Ok(());
    }

    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_app_id("esp-vault")
            .with_icon(ui_kit::build_window_icon())
            .with_inner_size([920.0, 680.0])
            .with_min_inner_size([740.0, 540.0])
            .with_title("ESP-Vault Manager"),
        ..Default::default()
    };

    eframe::run_native(
        "ESP-Vault Manager",
        native_options,
        Box::new(|cc| Ok(Box::new(app::EspVaultApp::new(cc)))),
    )
}
