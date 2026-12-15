use crate::client::{list_serial_ports, VaultClient};
use crate::protocol::DeviceInfo;
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub struct PortDiff {
    pub all: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// Tracks COM ports with caching so the driver detects newly plugged/unplugged
/// devices without repeatedly probing unrelated serial peripherals.
#[derive(Debug, Default)]
pub struct PortCache {
    seen_ports: HashSet<String>,
    /// Ports probed and confirmed NOT to be ESP-Vault during this plug cycle.
    ignored_ports: HashSet<String>,
    last_known_vault_port: Option<String>,
}

impl PortCache {
    pub fn new(initial_cached_port: Option<String>) -> Self {
        Self {
            seen_ports: HashSet::new(),
            ignored_ports: HashSet::new(),
            last_known_vault_port: initial_cached_port,
        }
    }

    pub fn cached_vault_port(&self) -> Option<&str> {
        self.last_known_vault_port.as_deref()
    }

    pub fn set_cached_vault_port(&mut self, port: Option<String>) {
        self.last_known_vault_port = port;
    }

    pub fn reset_ignored(&mut self) {
        self.ignored_ports.clear();
    }

    /// Scans current `/dev/ttyUSB*` and `/dev/ttyACM*` ports and diffs against cache.
    pub fn scan_diff(&mut self) -> PortDiff {
        let all = list_serial_ports();
        let current_set: HashSet<String> = all.iter().cloned().collect();

        let added: Vec<String> = current_set
            .difference(&self.seen_ports)
            .cloned()
            .collect();
        let removed: Vec<String> = self
            .seen_ports
            .difference(&current_set)
            .cloned()
            .collect();

        // Any removed or newly added port clears its negative cache entry
        for p in &removed {
            self.ignored_ports.remove(p);
        }
        for p in &added {
            self.ignored_ports.remove(p);
        }

        self.seen_ports = current_set;
        PortDiff {
            all,
            added,
            removed,
        }
    }

    /// Probes candidate ports in priority order:
    /// 1. Newly added ports (hotplug)
    /// 2. Last known cached ESP-Vault port
    /// 3. Remaining unignored ports
    pub fn discover_esp_vault(&mut self, force_all: bool) -> Option<(VaultClient, DeviceInfo)> {
        if force_all {
            self.ignored_ports.clear();
        }
        let diff = self.scan_diff();

        let mut candidates: Vec<String> = Vec::new();
        for p in &diff.added {
            candidates.push(p.clone());
        }
        if let Some(ref cached) = self.last_known_vault_port {
            if diff.all.contains(cached) && !candidates.contains(cached) {
                candidates.push(cached.clone());
            }
        }
        for p in &diff.all {
            if !candidates.contains(p) && !self.ignored_ports.contains(p) {
                candidates.push(p.clone());
            }
        }

        for port in candidates {
            log::debug!("Probing serial port {} for ESP-Vault...", port);
            match VaultClient::open_fast(&port) {
                Ok((client, info)) => {
                    log::info!(
                        "Discovered ESP-Vault ({} FW v{}) on {}",
                        info.board_name,
                        info.firmware_version,
                        port
                    );
                    self.last_known_vault_port = Some(port);
                    return Some((client, info));
                }
                Err(e) => {
                    log::debug!("Port {} is not ESP-Vault ({})", port, e);
                    self.ignored_ports.insert(port);
                }
            }
        }
        None
    }
}
