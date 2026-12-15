use std::path::PathBuf;
use std::process::Command;

pub const SVG_LOGO: &str = include_str!("../../../assets/esp-vault.svg");
pub const UDEV_RULES_CONTENT: &str = include_str!("../../../udev/70-esp-vault.rules");

#[derive(Debug, Clone)]
pub struct InstallStatus {
    pub bin_installed: bool,
    pub bin_path: PathBuf,
    pub desktop_installed: bool,
    pub desktop_path: PathBuf,
    pub icon_installed: bool,
    pub icon_path: PathBuf,
    pub service_installed: bool,
    pub service_path: PathBuf,
    pub service_active: bool,
    pub udev_installed: bool,
    pub udev_path: PathBuf,
}

impl InstallStatus {
    pub fn is_fully_installed(&self) -> bool {
        self.bin_installed
            && self.desktop_installed
            && self.icon_installed
            && self.service_installed
    }
}

pub fn check_installation() -> InstallStatus {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    let bin_path = home.join(".local/bin/esp-vault");
    let desktop_path = home.join(".local/share/applications/esp-vault.desktop");
    let icon_path = home.join(".local/share/icons/hicolor/scalable/apps/esp-vault.svg");
    let service_path = home.join(".config/systemd/user/esp-vaultd.service");
    let udev_path = PathBuf::from("/etc/udev/rules.d/70-esp-vault.rules");

    let service_active = Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "esp-vaultd.service"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    InstallStatus {
        bin_installed: bin_path.exists(),
        bin_path,
        desktop_installed: desktop_path.exists(),
        desktop_path,
        icon_installed: icon_path.exists(),
        icon_path,
        service_installed: service_path.exists(),
        service_path,
        service_active,
        udev_installed: udev_path.exists(),
        udev_path,
    }
}

pub fn install_to_system() -> Result<String, String> {
    let st = check_installation();
    let current_exe =
        std::env::current_exe().map_err(|e| format!("Cannot locate current binary: {}", e))?;

    // 1. Install binary to ~/.local/bin/esp-vault (atomic replace so running binary is safe)
    if let Some(parent) = st.bin_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let same_file = std::fs::canonicalize(&current_exe).ok()
        == std::fs::canonicalize(&st.bin_path).ok()
        && st.bin_path.exists();
    if !same_file {
        let tmp_bin = st.bin_path.with_extension("tmp");
        std::fs::copy(&current_exe, &tmp_bin)
            .map_err(|e| format!("Failed to copy binary: {}", e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp_bin, std::fs::Permissions::from_mode(0o755));
        }
        std::fs::rename(&tmp_bin, &st.bin_path)
            .map_err(|e| format!("Failed to install binary: {}", e))?;
    }

    // 2. Install SVG icon
    if let Some(parent) = st.icon_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&st.icon_path, SVG_LOGO)
        .map_err(|e| format!("Failed to write SVG icon: {}", e))?;

    // 3. Install .desktop entry
    if let Some(parent) = st.desktop_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let desktop_content = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=ESP-Vault Manager\n\
         GenericName=Hardware Encrypted Vault\n\
         Comment=Manage ESP32-CAM encrypted microSD vault and FUSE mounts\n\
         Exec={}\n\
         Icon={}\n\
         StartupWMClass=esp-vault\n\
         Terminal=false\n\
         Categories=Utility;Security;System;\n\
         Keywords=esp32;ssh;vault;encryption;fuse;\n\
         StartupNotify=true\n",
        st.bin_path.display(),
        st.icon_path.display()
    );
    std::fs::write(&st.desktop_path, desktop_content)
        .map_err(|e| format!("Failed to write .desktop entry: {}", e))?;

    // 4. Install systemd user service (auto-start on boot + USB hotplug watching)
    if let Some(parent) = st.service_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let service_content = format!(
        "[Unit]\n\
         Description=ESP-Vault Hardware Encrypted Storage Driver Daemon\n\
         After=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={} daemon\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target default.target\n",
        st.bin_path.display()
    );
    std::fs::write(&st.service_path, service_content)
        .map_err(|e| format!("Failed to write systemd service: {}", e))?;

    // 5. Reload and enable/restart user systemd service
    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    let _ = Command::new("systemctl")
        .args(["--user", "reenable", "esp-vaultd.service"])
        .status();
    let restart_ok = Command::new("systemctl")
        .args(["--user", "restart", "esp-vaultd.service"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    // Best-effort refresh desktop & icon caches
    if let Some(app_dir) = st.desktop_path.parent() {
        let _ = Command::new("update-desktop-database").arg(app_dir).status();
    }
    if let Some(hicolor_dir) = st.icon_path.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
        let _ = Command::new("gtk-update-icon-cache")
            .args(["-f", "-t"])
            .arg(hicolor_dir)
            .status();
    }

    if restart_ok {
        Ok("ESP-Vault Manager & background driver daemon installed and started!".into())
    } else {
        Ok("ESP-Vault installed to ~/.local/bin and app menu (systemd user service may require a graphical login session).".into())
    }
}

pub fn uninstall_from_system() -> Result<String, String> {
    let st = check_installation();
    let _ = Command::new("systemctl")
        .args(["--user", "disable", "--now", "esp-vaultd.service"])
        .status();
    let _ = std::fs::remove_file(&st.service_path);
    let _ = std::fs::remove_file(&st.desktop_path);
    let _ = std::fs::remove_file(&st.icon_path);
    let _ = std::fs::remove_file(&st.bin_path);
    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    Ok("ESP-Vault driver service, launcher entry, icon, and binary removed.".into())
}

pub fn control_daemon_service(action: &str) -> Result<String, String> {
    let status = Command::new("systemctl")
        .args(["--user", action, "esp-vaultd.service"])
        .status()
        .map_err(|e| format!("Failed to invoke systemctl: {}", e))?;
    if status.success() {
        Ok(format!("Daemon service '{}' succeeded.", action))
    } else {
        Err(format!("systemctl --user {} esp-vaultd.service failed.", action))
    }
}
