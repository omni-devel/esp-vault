use crate::error::{Result, VaultError};
use serde::{Deserialize, Serialize};

pub const SYNC_0: u8 = 0xAA;
pub const SYNC_1: u8 = 0x55;
pub const DEFAULT_BAUD: u32 = 921_600;
pub const LEGACY_BAUD: u32 = 1_500_000;
pub const FAST_BAUD: u32 = 1_500_000;
pub const MAX_PAYLOAD: usize = 8400;
pub const CHUNK_SIZE: usize = 8192;
pub const WRITE_BATCH_CHUNKS: usize = 2;
pub const READ_BATCH_CHUNKS: usize = 8;

// Capability bits advertised at the end of PING response (FW v2.1.7+)
pub const CAP_FAST_BAUD: u32 = 1 << 0;
pub const CAP_BATCH_READ: u32 = 1 << 1;
pub const CAP_MULTI_WRITE: u32 = 1 << 2;
pub const CAP_READ_RANGE: u32 = 1 << 3;
pub const CAP_REWRITE: u32 = 1 << 4;
/// Firmware v2.3.1+ supports bounded incremental device-side rewrite steps.
pub const CAP_REWRITE_STEP: u32 = 1 << 5;
/// Firmware v2.4.0+ supports OLED display config/preview and gallery assets.
pub const CAP_DISPLAY: u32 = 1 << 6;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Ping = 0x01,
    GetStatus = 0x02,
    SetTime = 0x03,
    GetLogs = 0x04,
    ClearLogs = 0x05,
    SetBaud = 0x06,

    InitVault = 0x10,
    Unlock = 0x11,
    Lock = 0x12,
    ChangePassword = 0x13,
    FormatSd = 0x14,

    ListIndex = 0x20,
    ReadChunk = 0x21,
    WriteBegin = 0x22,
    WriteChunk = 0x23,
    WriteEnd = 0x24,
    WriteAbort = 0x2C,
    ReadChunks = 0x2E,
    ReadRange = 0x2F,
    Mkdir = 0x25,
    Delete = 0x26,
    Rename = 0x27,
    Setattr = 0x28,
    CreateVolume = 0x29,
    RenameVolume = 0x2A,
    DeleteVolume = 0x2B,

    OtaBegin = 0x30,
    OtaChunk = 0x31,
    OtaEnd = 0x32,
    RewriteBegin = 0x33,
    RewriteChunk = 0x34,
    RewriteEnd = 0x35,
    RewriteAbort = 0x36,
    RewritePatch = 0x37,
    RewriteCopy = 0x38,
    RewriteEndStep = 0x39,

    DisplayGetConfig = 0x40,
    DisplayApply = 0x41,
    DisplayPreview = 0x42,
    GalleryList = 0x43,
    GalleryBegin = 0x44,
    GalleryChunk = 0x45,
    GalleryEnd = 0x46,
    GalleryDelete = 0x47,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VaultState {
    NoSd,
    Uninitialized,
    Locked,
    Unlocked,
}

impl VaultState {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::NoSd,
            1 => Self::Uninitialized,
            2 => Self::Locked,
            3 => Self::Unlocked,
            _ => Self::NoSd,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::NoSd => "No SD Card",
            Self::Uninitialized => "Uninitialized",
            Self::Locked => "Locked",
            Self::Unlocked => "Unlocked",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub protocol_version: u8,
    pub firmware_version: String,
    pub board_name: String,
    #[serde(default)]
    pub capabilities: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceStatus {
    pub sd_present: bool,
    pub state: VaultState,
    pub sd_total_bytes: u64,
    pub sd_used_bytes: u64,
    pub failed_attempts: u32,
    pub file_count: u32,
    #[serde(default)]
    pub lock_reason: u8,
    #[serde(default)]
    pub reset_reason: u8,
}

pub fn reset_reason_label(code: u8) -> &'static str {
    match code {
        1 => "POWERON",
        3 => "SW_RESET",
        4 => "PANIC",
        5 => "INT_WDT",
        6 => "TASK_WDT",
        7 => "WDT",
        8 => "DEEPSLEEP",
        9 => "BROWNOUT",
        10 => "SDIO",
        _ => "UNKNOWN",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultVolume {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultEntry {
    pub id: u32,
    pub is_dir: bool,
    pub mode: u32,
    pub size: u32,
    pub mtime: u64,
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParsedIndex {
    pub volumes: Vec<VaultVolume>,
    pub entries: Vec<VaultEntry>,
}

pub fn status_to_error(code: u8) -> Result<()> {
    match code {
        0x00 => Ok(()),
        0x01 => Err(VaultError::UnknownStatus(code)),
        0x02 => Err(VaultError::InvalidArgs),
        0x03 => Err(VaultError::NoSdCard),
        0x04 => Err(VaultError::NotInitialized),
        0x05 => Err(VaultError::AlreadyInitialized),
        0x06 => Err(VaultError::Locked),
        0x07 => Err(VaultError::AuthFailed),
        0x08 => Err(VaultError::DeviceIo),
        0x09 => Err(VaultError::NotFound),
        0x0A => Err(VaultError::AlreadyExists),
        0x0B => Err(VaultError::NotEmpty),
        0x0C => Err(VaultError::CryptoError),
        0x0D => Err(VaultError::CrcMismatch),
        other => Err(VaultError::UnknownStatus(other)),
    }
}

pub fn crc32_frame(code: u8, seq: u8, len: u16, payload: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    let hdr = [code, seq, (len & 0xFF) as u8, (len >> 8) as u8];
    hasher.update(&hdr);
    hasher.update(payload);
    hasher.finalize()
}

pub fn encode_frame(cmd: Command, seq: u8, payload: &[u8]) -> Result<Vec<u8>> {
    if payload.len() > MAX_PAYLOAD {
        return Err(VaultError::InvalidArgs);
    }
    let len = payload.len() as u16;
    let crc = crc32_frame(cmd as u8, seq, len, payload);
    let mut out = Vec::with_capacity(6 + payload.len() + 4);
    out.push(SYNC_0);
    out.push(SYNC_1);
    out.push(cmd as u8);
    out.push(seq);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

pub fn parse_index_plain(buf: &[u8]) -> Result<ParsedIndex> {
    if buf.len() < 12 {
        return Err(VaultError::MalformedResponse(
            "Truncated index header".to_string(),
        ));
    }
    let magic = &buf[0..4];
    let is_v2 = magic == b"EVI2";
    let is_v1 = magic == b"EVI1";
    if !is_v2 && !is_v1 {
        return Err(VaultError::MalformedResponse(
            "Invalid index magic".to_string(),
        ));
    }
    let _next_id = u32::from_le_bytes(buf[4..8].try_into().unwrap());
    let mut o = 8usize;

    let mut volumes = Vec::new();
    if is_v2 {
        if o + 4 > buf.len() {
            return Err(VaultError::MalformedResponse(
                "Truncated volume count".to_string(),
            ));
        }
        let vcnt = u32::from_le_bytes(buf[o..o + 4].try_into().unwrap()) as usize;
        o += 4;
        volumes.reserve(vcnt.min(256));
        for _ in 0..vcnt {
            if o + 2 > buf.len() {
                return Err(VaultError::MalformedResponse(
                    "Truncated volume id len".to_string(),
                ));
            }
            let ilen = u16::from_le_bytes(buf[o..o + 2].try_into().unwrap()) as usize;
            o += 2;
            if o + ilen + 2 > buf.len() {
                return Err(VaultError::MalformedResponse(
                    "Truncated volume id".to_string(),
                ));
            }
            let id = String::from_utf8_lossy(&buf[o..o + ilen]).into_owned();
            o += ilen;
            let llen = u16::from_le_bytes(buf[o..o + 2].try_into().unwrap()) as usize;
            o += 2;
            if o + llen > buf.len() {
                return Err(VaultError::MalformedResponse(
                    "Truncated volume label".to_string(),
                ));
            }
            let label = String::from_utf8_lossy(&buf[o..o + llen]).into_owned();
            o += llen;
            volumes.push(VaultVolume { id, label });
        }
    }

    if o + 4 > buf.len() {
        return Err(VaultError::MalformedResponse(
            "Truncated entry count".to_string(),
        ));
    }
    let count = u32::from_le_bytes(buf[o..o + 4].try_into().unwrap()) as usize;
    o += 4;

    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if o + 23 > buf.len() {
            return Err(VaultError::MalformedResponse(
                "Truncated index entry".to_string(),
            ));
        }
        let id = u32::from_le_bytes(buf[o..o + 4].try_into().unwrap());
        o += 4;
        let is_dir = buf[o] != 0;
        o += 1;
        let mode = u32::from_le_bytes(buf[o..o + 4].try_into().unwrap());
        o += 4;
        let size = u32::from_le_bytes(buf[o..o + 4].try_into().unwrap());
        o += 4;
        let mtime = u64::from_le_bytes(buf[o..o + 8].try_into().unwrap());
        o += 8;
        let plen = u16::from_le_bytes(buf[o..o + 2].try_into().unwrap()) as usize;
        o += 2;
        if o + plen > buf.len() {
            return Err(VaultError::MalformedResponse(
                "Truncated index path".to_string(),
            ));
        }
        let path = String::from_utf8_lossy(&buf[o..o + plen]).into_owned();
        o += plen;
        entries.push(VaultEntry {
            id,
            is_dir,
            mode,
            size,
            mtime,
            path,
        });
    }

    if is_v1 {
        volumes.push(VaultVolume {
            id: String::new(),
            label: "Legacy Vault".to_string(),
        });
    }

    Ok(ParsedIndex { volumes, entries })
}
