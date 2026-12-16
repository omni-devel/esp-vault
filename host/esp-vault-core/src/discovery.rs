use crate::client::{list_serial_ports, VaultClient};
use crate::protocol::DeviceInfo;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct PortDiff {
    pub all: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Clone)]
struct ProbeState {
    failures: u8,
    next_retry_at: Instant,
}

/// Tracks COM ports with caching and smart backoff so the driver detects newly
/// plugged devices reliably even when `udev` ACLs or cold-boot SD init take ~1-3s.
#[derive(Debug, Default)]
pub struct PortCache {
    seen_ports: HashSet<String>,
    /// Ports that failed a recent probe, with retry count and next allowed probe timestamp.
    probe_backoff: HashMap<String, ProbeState>,
    last_known_vault_port: Option<String>,
}

impl PortCache {
    pub fn new(initial_cached_port: Option<String>) -> Self {
        Self {
            seen_ports: HashSet::new(),
            probe_backoff: HashMap::new(),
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
        self.probe_backoff.clear();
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

        // Any removed or newly added port clears its backoff entry immediately
        for p in &removed {
            self.probe_backoff.remove(p);
        }
        for p in &added {
            self.probe_backoff.remove(p);
        }

        self.seen_ports = current_set;
        PortDiff {
            all,
            added,
            removed,
        }
    }

    fn is_ready_to_probe(&self, port: &str, force_all: bool, now: Instant) -> bool {
        if force_all {
            return true;
        }
        match self.probe_backoff.get(port) {
            None => true,
            Some(st) => now >= st.next_retry_at,
        }
    }

    /// Probes candidate ports in priority order:
    /// 1. Newly added ports (hotplug)
    /// 2. Last known cached ESP-Vault port
    /// 3. Remaining ports whose retry backoff has elapsed
    pub fn discover_esp_vault(&mut self, force_all: bool) -> Option<(VaultClient, DeviceInfo)> {
        if force_all {
            self.probe_backoff.clear();
        }
        let diff = self.scan_diff();
        let now = Instant::now();

        let mut candidates: Vec<String> = Vec::new();
        for p in &diff.added {
            candidates.push(p.clone());
        }
        if let Some(ref cached) = self.last_known_vault_port {
            if diff.all.contains(cached)
                && !candidates.contains(cached)
                && self.is_ready_to_probe(cached, force_all, now)
            {
                candidates.push(cached.clone());
            }
        }
        for p in &diff.all {
            if !candidates.contains(p) && self.is_ready_to_probe(p, force_all, now) {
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
                    self.probe_backoff.remove(&port);
                    self.last_known_vault_port = Some(port);
                    return Some((client, info));
                }
                Err(e) => {
                    let msg = e.to_string();
                    log::debug!("Port {} probe failed ({})", port, msg);

                    let prev_failures = self
                        .probe_backoff
                        .get(&port)
                        .map(|s| s.failures)
                        .unwrap_or(0);

                    // If udev hasn't finished applying `uaccess` ACLs yet (PermissionDenied),
                    // retry quickly (250ms) without counting toward long backoff.
                    let (failures, delay) = if msg.to_lowercase().contains("permission")
                        || msg.to_lowercase().contains("access")
                    {
                        (prev_failures, Duration::from_millis(250))
                    } else {
                        let next_fail = prev_failures.saturating_add(1);
                        // First 5 attempts retry quickly (600ms) so cold-booting ESP32-CAM
                        // connects automatically without needing a manual RST or reconnect.
                        let d = if next_fail <= 5 {
                            Duration::from_millis(600)
                        } else {
                            Duration::from_secs(8)
                        };
                        (next_fail, d)
                    };

                    self.probe_backoff.insert(
                        port,
                        ProbeState {
                            failures,
                            next_retry_at: Instant::now() + delay,
                        },
                    );
                }
            }
        }
        None
    }
}
