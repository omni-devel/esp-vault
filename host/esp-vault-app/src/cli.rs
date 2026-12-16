use crate::daemon::run_daemon;
use crate::installer::{install_to_system, uninstall_from_system};
use crate::prompt::run_unlock_prompt;
use clap::{Parser, Subcommand};
use esp_vault_core::{list_serial_ports, PortCache, VaultClient, VaultConfig};
use esp_vault_fuse::MountedVault;
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;
use zeroize::Zeroize;

#[derive(Parser, Debug)]
#[command(
    name = "esp-vault",
    version,
    about = "ESP-Vault: Hardware Encrypted microSD Vault & FUSE Manager for ESP32-CAM"
)]
pub struct CliArgs {
    #[command(subcommand)]
    pub command: Option<CliCommand>,
}

#[derive(Subcommand, Debug)]
pub enum CliCommand {
    /// Run the background auto-discovery, hotplug & session daemon
    Daemon,
    /// Show the standalone password unlock dialog
    UnlockPrompt,
    /// Install ESP-Vault Manager, SVG icon, launcher entry, and systemd user driver daemon
    Install,
    /// Uninstall ESP-Vault Manager and systemd user driver daemon
    Uninstall,
    /// List available serial COM ports
    Ports,
    /// Auto-discover an ESP-Vault device across all COM ports
    Discover,
    /// Query connected device & SD card status
    Status {
        #[arg(short, long)]
        port: Option<String>,
    },
    /// Initialize a new encrypted vault on the microSD card
    Init {
        #[arg(short, long)]
        port: Option<String>,
        /// Master password (omit to enter securely without terminal echo)
        #[arg(long)]
        password: Option<String>,
    },
    /// Unlock and mount the encrypted vault via FUSE (press Enter to unmount)
    Mount {
        #[arg(short, long)]
        port: Option<String>,
        #[arg(short, long)]
        mountpoint: Option<PathBuf>,
        /// Volume ID or label to mount (defaults to the first volume on the device)
        #[arg(short, long)]
        volume: Option<String>,
        /// Master password (omit to enter securely without terminal echo)
        #[arg(long)]
        password: Option<String>,
    },
    /// Change the vault master password
    ChangePassword {
        #[arg(short, long)]
        port: Option<String>,
        /// Current password (omit to enter securely without terminal echo)
        #[arg(long)]
        old_password: Option<String>,
        /// New password (omit to enter securely without terminal echo)
        #[arg(long)]
        new_password: Option<String>,
    },
    /// Format the SD card and reset the vault
    Format {
        #[arg(short, long)]
        port: Option<String>,
        #[arg(long, default_value_t = true)]
        regen_pepper: bool,
        #[arg(long)]
        yes: bool,
    },
    /// Flash firmware.bin over USB after holding the ESP32 IO16 button for 5s (brick-proof OTA)
    Flash {
        #[arg(short, long)]
        port: Option<String>,
        /// Path to firmware.bin (defaults to firmware/.pio/build/esp32cam/firmware.bin)
        firmware: Option<PathBuf>,
    },
}

fn read_password_prompt(prompt: &str) -> Result<String, String> {
    use std::io::Write;
    print!("{}", prompt);
    let _ = std::io::stdout().flush();

    let fd = libc::STDIN_FILENO;
    let mut old_termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    let is_tty = unsafe { libc::tcgetattr(fd, old_termios.as_mut_ptr()) == 0 };
    if is_tty {
        let mut new_termios = unsafe { old_termios.assume_init() };
        new_termios.c_lflag &= !libc::ECHO;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &new_termios) };
    }

    let mut line = String::new();
    let res = std::io::stdin().read_line(&mut line);

    if is_tty {
        let orig = unsafe { old_termios.assume_init() };
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &orig) };
        println!();
    }

    res.map_err(|e| format!("Failed to read password: {}", e))?;
    while line.ends_with('\n') || line.ends_with('\r') {
        line.pop();
    }
    Ok(line)
}

fn open_or_discover(port: Option<String>) -> Result<VaultClient, String> {
    if let Some(p) = port {
        VaultClient::open(&p).map_err(|e| e.to_string())
    } else {
        let cfg = VaultConfig::load();
        let mut cache = PortCache::new(cfg.cached_port);
        cache
            .discover_esp_vault(true)
            .map(|(c, _)| c)
            .ok_or_else(|| "No ESP-Vault device found on any serial port.".to_string())
    }
}

pub fn run_cli(cmd: CliCommand) -> Result<(), String> {
    match cmd {
        CliCommand::Daemon => run_daemon(),
        CliCommand::UnlockPrompt => run_unlock_prompt().map_err(|e| e.to_string()),
        CliCommand::Install => {
            let msg = install_to_system()?;
            println!("{}", msg);
            Ok(())
        }
        CliCommand::Uninstall => {
            let msg = uninstall_from_system()?;
            println!("{}", msg);
            Ok(())
        }
        CliCommand::Ports => {
            let ports = list_serial_ports();
            if ports.is_empty() {
                println!("No ttyUSB/ttyACM serial ports found.");
            } else {
                for p in ports {
                    println!("{}", p);
                }
            }
            Ok(())
        }
        CliCommand::Discover => {
            let cfg = VaultConfig::load();
            let mut cache = PortCache::new(cfg.cached_port);
            match cache.discover_esp_vault(true) {
                Some((c, info)) => {
                    println!(
                        "Found ESP-Vault: {} (FW v{}, protocol v{}) at {}",
                        info.board_name,
                        info.firmware_version,
                        info.protocol_version,
                        c.port_name()
                    );
                    Ok(())
                }
                None => Err("No ESP-Vault device detected on any serial port.".into()),
            }
        }
        CliCommand::Status { port } => {
            let mut client = open_or_discover(port)?;
            let info = client.ping().map_err(|e| e.to_string())?;
            let st = client.get_status().map_err(|e| e.to_string())?;
            println!("Port: {}", client.port_name());
            println!(
                "Device: {} (FW v{}, protocol v{})",
                info.board_name, info.firmware_version, info.protocol_version
            );
            println!(
                "SD Card: {} ({:.2} MB used / {:.2} MB total)",
                if st.sd_present { "OK" } else { "MISSING" },
                st.sd_used_bytes as f64 / (1024.0 * 1024.0),
                st.sd_total_bytes as f64 / (1024.0 * 1024.0)
            );
            println!("Vault State: {}", st.state.label());
            println!("Indexed Entries: {}", st.file_count);
            Ok(())
        }
        CliCommand::Init { port, password } => {
            let mut password = match password {
                Some(p) => p,
                None => read_password_prompt("New master password: ")?,
            };
            let mut client = open_or_discover(port)?;
            let res = client.init_vault(&password).map_err(|e| e.to_string());
            password.zeroize();
            res?;
            println!("Vault initialized successfully on {}.", client.port_name());
            Ok(())
        }
        CliCommand::Mount {
            port,
            mountpoint,
            volume,
            password,
        } => {
            let mut password = match password {
                Some(p) => p,
                None => read_password_prompt("Master password: ")?,
            };
            let cfg = VaultConfig::load();
            let mut client = open_or_discover(port)?;
            let res = client.unlock(&password).map_err(|e| e.to_string());
            password.zeroize();
            res?;

            let parsed = client.list_index().map_err(|e| e.to_string())?;
            let chosen_vol = if let Some(ref selector) = volume {
                parsed
                    .volumes
                    .iter()
                    .find(|v| v.id == *selector || v.label.eq_ignore_ascii_case(selector))
                    .cloned()
                    .ok_or_else(|| format!("Volume '{}' not found on device.", selector))?
            } else {
                parsed
                    .volumes
                    .first()
                    .cloned()
                    .unwrap_or(esp_vault_core::VaultVolume {
                        id: String::new(),
                        label: "Default Vault".to_string(),
                    })
            };

            let mp = match mountpoint {
                Some(p) => p,
                None => {
                    let from_vol = if !chosen_vol.id.is_empty() {
                        cfg.mount_point_for(&chosen_vol.id).map(PathBuf::from)
                    } else {
                        None
                    };
                    match from_vol.or_else(|| cfg.configured_mount_point().map(PathBuf::from)) {
                        Some(p) => p,
                        None => {
                            return Err(
                                "No mount point configured for this volume. Specify one with --mountpoint <DIR>."
                                    .into(),
                            );
                        }
                    }
                }
            };

            let vol_scope = if chosen_vol.id.is_empty() {
                None
            } else {
                Some(chosen_vol.id.clone())
            };
            let client = Arc::new(Mutex::new(client));
            let mounted = MountedVault::mount(Arc::clone(&client), mp.clone(), vol_scope)
                .map_err(|e| e.to_string())?;
            println!(
                "Volume '{}' mounted at {}. Press Enter to unmount and lock...",
                chosen_vol.label,
                mounted.mountpoint().display()
            );
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            mounted.unmount();
            let _ = client.lock().lock();
            println!("Vault unmounted and locked.");
            Ok(())
        }
        CliCommand::ChangePassword {
            port,
            old_password,
            new_password,
        } => {
            let mut old_password = match old_password {
                Some(p) => p,
                None => read_password_prompt("Current master password: ")?,
            };
            let mut new_password = match new_password {
                Some(p) => p,
                None => read_password_prompt("New master password: ")?,
            };
            let mut client = open_or_discover(port)?;
            let res = client
                .change_password(&old_password, &new_password)
                .map_err(|e| e.to_string());
            old_password.zeroize();
            new_password.zeroize();
            res?;
            println!("Master password changed successfully.");
            Ok(())
        }
        CliCommand::Format {
            port,
            regen_pepper,
            yes,
        } => {
            if !yes {
                return Err("Pass --yes to confirm formatting the SD card.".into());
            }
            let mut client = open_or_discover(port)?;
            client.format_sd(regen_pepper).map_err(|e| e.to_string())?;
            println!("SD card formatted and vault reset.");
            Ok(())
        }
        CliCommand::Flash { port, firmware } => {
            use std::io::Write;
            let fw_path = match firmware {
                Some(p) => p,
                None => {
                    let cwd_candidate = PathBuf::from("firmware/.pio/build/esp32cam/firmware.bin");
                    let repo_candidate = PathBuf::from(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/../../firmware/.pio/build/esp32cam/firmware.bin"
                    ));
                    if cwd_candidate.exists() {
                        cwd_candidate
                    } else {
                        repo_candidate
                    }
                }
            };
            let fw_bytes = std::fs::read(&fw_path).map_err(|e| {
                format!(
                    "Could not read firmware file '{}': {}",
                    fw_path.display(),
                    e
                )
            })?;

            // Pause background daemon automatically if active so it releases the serial port
            let daemon_was_active = std::process::Command::new("systemctl")
                .args(["--user", "is-active", "--quiet", "esp-vaultd.service"])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if daemon_was_active {
                let _ = std::process::Command::new("systemctl")
                    .args(["--user", "stop", "esp-vaultd.service"])
                    .status();
                std::thread::sleep(std::time::Duration::from_millis(250));
            }

            let flash_res = (|| -> Result<(), String> {
                let mut client = open_or_discover(port)?;
                println!(
                    "Flashing {} ({:.1} KB) to {}...",
                    fw_path.display(),
                    fw_bytes.len() as f64 / 1024.0,
                    client.port_name()
                );
                client
                    .ota_flash(&fw_bytes, |done, total| {
                        let pct = (done * 100) / total.max(1);
                        let filled = (pct * 24) / 100;
                        let bar = format!(
                            "{}{}",
                            "█".repeat(filled),
                            "░".repeat(24usize.saturating_sub(filled))
                        );
                        print!(
                            "\r  [{}] {:3}% ({:.0} / {:.0} KB)",
                            bar,
                            pct,
                            done as f64 / 1024.0,
                            total as f64 / 1024.0
                        );
                        let _ = std::io::stdout().flush();
                    })
                    .map_err(|e| {
                        println!();
                        if matches!(e, esp_vault_core::VaultError::Locked) {
                            "ESP32 rejected flash: hold the IO16 button for 5 seconds until LEDs turn magenta, then retry.".to_string()
                        } else {
                            e.to_string()
                        }
                    })?;
                println!("\nFlash verified (CRC-32 OK)! ESP32-CAM is rebooting into the new firmware.");
                Ok(())
            })();

            if daemon_was_active {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let _ = std::process::Command::new("systemctl")
                    .args(["--user", "start", "esp-vaultd.service"])
                    .status();
            }
            flash_res
        }
    }
}
