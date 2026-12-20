pub mod client;
pub mod config;
pub mod discovery;
pub mod display_cfg;
pub mod error;
pub mod ipc;
pub mod protocol;

pub use client::{list_serial_ports, VaultClient};
pub use config::{PortMode, VaultConfig};
pub use discovery::{PortCache, PortDiff};
pub use error::{Result, VaultError};
pub use ipc::{hex_decode, hex_encode, is_daemon_reachable, send_ipc, socket_path, DaemonSnapshot, IpcRequest, IpcResponse};
pub use protocol::{DeviceInfo, DeviceStatus, ParsedIndex, VaultEntry, VaultState, VaultVolume};
pub use display_cfg::*;
