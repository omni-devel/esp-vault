use thiserror::Error;

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("Serial port error: {0}")]
    Serial(#[from] serialport::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Timeout waiting for response from ESP32")]
    Timeout,

    #[error("CRC-32 checksum mismatch")]
    CrcMismatch,

    #[error("Malformed response from device: {0}")]
    MalformedResponse(String),

    #[error("No SD card detected in ESP32-CAM slot")]
    NoSdCard,

    #[error("Vault is not initialized yet (run Setup Wizard)")]
    NotInitialized,

    #[error("Vault is already initialized")]
    AlreadyInitialized,

    #[error("Vault is locked — master password required")]
    Locked,

    #[error("Invalid master password")]
    AuthFailed,

    #[error("SD card I/O error on device")]
    DeviceIo,

    #[error("File or directory not found")]
    NotFound,

    #[error("File or directory already exists")]
    AlreadyExists,

    #[error("Directory is not empty")]
    NotEmpty,

    #[error("Cryptographic error on device")]
    CryptoError,

    #[error("Invalid command arguments")]
    InvalidArgs,

    #[error("Unknown device status code (0x{0:02x})")]
    UnknownStatus(u8),

    #[error("Daemon IPC error: {0}")]
    Ipc(String),
}

pub type Result<T> = std::result::Result<T, VaultError>;
