use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "port")]
pub enum PortMode {
    Auto,
    Manual(String),
}

impl Default for PortMode {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultConfig {
    #[serde(default)]
    pub port_mode: PortMode,
    #[serde(default)]
    pub cached_port: Option<String>,
    #[serde(default = "default_mount_point")]
    pub mount_point: String,
    #[serde(default = "default_true")]
    pub auto_mount_on_connect: bool,
    #[serde(default = "default_session_timeout")]
    pub session_timeout_minutes: u64,
    #[serde(default = "default_true")]
    pub auto_lock_on_disconnect: bool,
}

fn default_true() -> bool {
    true
}

fn default_session_timeout() -> u64 {
    15
}

pub fn default_mount_point() -> String {
    dirs::home_dir()
        .map(|h| h.join(".ssh").join("esp-vault"))
        .unwrap_or_else(|| PathBuf::from("/tmp/esp-vault"))
        .to_string_lossy()
        .into_owned()
}

impl Default for VaultConfig {
    fn default() -> Self {
        Self {
            port_mode: PortMode::Auto,
            cached_port: None,
            mount_point: default_mount_point(),
            auto_mount_on_connect: true,
            session_timeout_minutes: default_session_timeout(),
            auto_lock_on_disconnect: true,
        }
    }
}

impl VaultConfig {
    pub fn config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("esp-vault")
            .join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(cfg) = serde_json::from_str::<Self>(&text) {
                return cfg;
            }
        }
        Self::default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        std::fs::write(&path, json)
    }
}
