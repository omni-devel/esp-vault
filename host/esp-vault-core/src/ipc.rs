use crate::config::PortMode;
use crate::error::{Result, VaultError};
use crate::protocol::{DeviceInfo, DeviceStatus, VaultEntry, VaultVolume};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;
use zeroize::Zeroize;

pub fn socket_path() -> PathBuf {
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") {
        PathBuf::from(runtime).join("esp-vault.sock")
    } else {
        let uid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/tmp/esp-vault-{}.sock", uid))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    pub daemon_running: bool,
    pub connected: bool,
    pub port_mode: PortMode,
    pub resolved_port: Option<String>,
    pub cached_port: Option<String>,
    pub available_ports: Vec<String>,
    pub device_info: Option<DeviceInfo>,
    pub device_status: Option<DeviceStatus>,
    pub mounted: bool,
    pub mount_point: Option<String>,
    #[serde(default)]
    pub volumes: Vec<VaultVolume>,
    #[serde(default)]
    pub volume_mounts: BTreeMap<String, String>,
    #[serde(default)]
    pub mounted_volumes: Vec<String>,
    pub session_timeout_minutes: u64,
    pub session_remaining_secs: Option<u64>,
    pub entries: Vec<VaultEntry>,
    pub recent_logs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd")]
pub enum IpcRequest {
    GetState,
    ReloadConfig,
    RescanNow,
    ConnectPort { port: Option<String> },
    Disconnect,
    InitVault {
        password: String,
        auto_mount: bool,
        mount_point: Option<String>,
        #[serde(default)]
        volume_label: Option<String>,
    },
    UnlockAndMount {
        password: String,
        mount: bool,
        mount_point: Option<String>,
    },
    Mount {
        mount_point: Option<String>,
    },
    MountAll,
    MountVolume {
        volume_id: String,
    },
    UnmountVolume {
        volume_id: String,
    },
    SetVolumeMount {
        volume_id: String,
        mount_point: Option<String>,
        mount_now: bool,
    },
    CreateVolume {
        label: String,
        mount_point: Option<String>,
    },
    RenameVolume {
        volume_id: String,
        new_label: String,
    },
    DeleteVolume {
        volume_id: String,
    },
    Unmount,
    Lock,
    ExtendSession,
    ChangePassword { old_password: String, new_password: String },
    FormatSd { regen_pepper: bool },
    Mkdir { path: String },
    Delete { path: String },
    GetBoardLogs,
    ClearBoardLogs,
    // OLED display & gallery (daemon forwards to the ESP32)
    DisplayGetConfig,
    DisplayApplyConfig { config_hex: String, persist: bool },
    DisplayPreview,
    GalleryList,
    GalleryUpload { name: String, data_hex: String },
    GalleryDelete { name: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status")]
pub enum IpcResponse {
    Ok { snapshot: DaemonSnapshot, message: Option<String> },
    BoardLogs { logs: String },
    DisplayConfig { config_hex: String },
    DisplayPreview { panel: String, present: bool, width: u32, height: u32, pixels_hex: String },
    GalleryList { list: String },
    Err { error: String },
}

pub fn hex_encode(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(data.len() * 2);
    for &b in data {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

pub fn hex_decode(hex: &str) -> Result<Vec<u8>> {
    let bytes = hex.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err(VaultError::Ipc("Invalid hex length".into()));
    }
    let val = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let hi = val(bytes[i]).ok_or_else(|| VaultError::Ipc("Invalid hex digit".into()))?;
        let lo = val(bytes[i + 1]).ok_or_else(|| VaultError::Ipc("Invalid hex digit".into()))?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Ok(out)
}

pub fn send_ipc(req: &IpcRequest, timeout_secs: u64) -> Result<IpcResponse> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path)
        .map_err(|e| VaultError::Ipc(format!("Cannot connect to daemon socket: {}", e)))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(timeout_secs)))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .ok();

    let mut line = serde_json::to_string(req)
        .map_err(|e| VaultError::Ipc(format!("Serialize error: {}", e)))?;
    line.push('\n');
    let write_res = stream
        .write_all(line.as_bytes())
        .map_err(|e| VaultError::Ipc(format!("Write error: {}", e)));
    line.zeroize();
    write_res?;
    stream.flush().ok();

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader
        .read_line(&mut resp_line)
        .map_err(|e| VaultError::Ipc(format!("Read error: {}", e)))?;
    serde_json::from_str(&resp_line)
        .map_err(|e| VaultError::Ipc(format!("Malformed daemon response: {}", e)))
}

pub fn is_daemon_reachable() -> bool {
    UnixStream::connect(socket_path()).is_ok()
}
