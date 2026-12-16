use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
    /// Legacy single mount point from v1.x (used as a prefill hint when upgrading to v2.0 volumes).
    #[serde(default)]
    pub mount_point: Option<String>,
    /// Per-volume local mount directories on this computer (`volume_id -> local_path`).
    #[serde(default)]
    pub volume_mounts: BTreeMap<String, String>,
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

impl Default for VaultConfig {
    fn default() -> Self {
        Self {
            port_mode: PortMode::Auto,
            cached_port: None,
            mount_point: None,
            volume_mounts: BTreeMap::new(),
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

    pub fn configured_mount_point(&self) -> Option<&str> {
        self.mount_point
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn set_mount_point(&mut self, path: impl Into<String>) {
        let s = path.into();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            self.mount_point = None;
        } else {
            self.mount_point = Some(trimmed.to_string());
        }
    }

    pub fn mount_point_for(&self, volume_id: &str) -> Option<&str> {
        self.volume_mounts
            .get(volume_id)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    pub fn set_volume_mount(&mut self, volume_id: impl Into<String>, path: impl Into<String>) {
        let vid = volume_id.into();
        let s = path.into();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            self.volume_mounts.remove(&vid);
        } else {
            self.volume_mounts.insert(vid, trimmed.to_string());
        }
    }

    pub fn remove_volume_mount(&mut self, volume_id: &str) {
        self.volume_mounts.remove(volume_id);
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
