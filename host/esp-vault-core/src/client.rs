use crate::error::{Result, VaultError};
use crate::protocol::{
    crc32_frame, encode_frame, parse_index_plain, status_to_error, Command, DeviceInfo,
    DeviceStatus, ParsedIndex, VaultState, CAP_BATCH_READ, CAP_FAST_BAUD, CAP_MULTI_WRITE,
    CAP_READ_RANGE, CAP_REWRITE, CAP_REWRITE_STEP,
    CHUNK_SIZE, DEFAULT_BAUD, MAX_PAYLOAD, READ_BATCH_CHUNKS, SYNC_0, SYNC_1,
};
use serialport::SerialPort;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use zeroize::Zeroize;

const STATUS_ERR_CRC_CODE: u8 = 0x0D;

fn zeroize_chunk_results(results: &mut Vec<(Vec<u8>, usize, bool)>) {
    for (mut buf, _, _) in results.drain(..) {
        buf.zeroize();
    }
}

pub fn list_serial_ports() -> Vec<String> {
    let mut ports: Vec<String> = serialport::available_ports()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.port_name)
        .filter(|name| name.contains("ttyUSB") || name.contains("ttyACM"))
        .collect();
    ports.sort();
    ports
}

/// Reads USB VID/PID for a ttyUSB/ttyACM port from sysfs.
fn usb_ids_for_tty(port_name: &str) -> Option<(String, String)> {
    let tty = port_name.rsplit('/').next()?;
    let dev = std::fs::canonicalize(format!("/sys/class/tty/{}/device", tty)).ok()?;
    let mut cur = dev.parent()?.to_path_buf();
    for _ in 0..5 {
        let vid = cur.join("idVendor");
        let pid = cur.join("idProduct");
        if vid.exists() && pid.exists() {
            let v = std::fs::read_to_string(&vid).ok()?.trim().to_lowercase();
            let p = std::fs::read_to_string(&pid).ok()?.trim().to_lowercase();
            return Some((v, p));
        }
        cur = cur.parent()?.to_path_buf();
    }
    None
}

/// Supported/likely baud rates for the attached USB-UART bridge, highest first.
/// CH340/CH341 has a 32-byte USB bulk OUT endpoint and stalls above 1.5 Mbaud on
/// this hardware, so it stays at the proven 1.5 Mbaud rate. Faster bridges
/// (CH343/CH9102, CP2102N, FT232) can use 3–5 Mbaud.
fn baud_candidates_for_port(port_name: &str) -> Vec<u32> {
    match usb_ids_for_tty(port_name).as_ref().map(|(v, p)| (v.as_str(), p.as_str())) {
        Some(("1a86", "55d4")) | Some(("1a86", "55d3")) => {
            vec![5_000_000, 4_000_000, 3_000_000, 2_000_000, 1_500_000, DEFAULT_BAUD]
        }
        Some(("10c4", "ea60")) | Some(("10c4", "ea70")) => {
            vec![3_000_000, 2_000_000, 1_500_000, DEFAULT_BAUD]
        }
        Some(("0403", "6001")) | Some(("0403", "6010")) | Some(("0403", "6011"))
        | Some(("0403", "6015")) => {
            vec![3_000_000, 2_000_000, 1_500_000, DEFAULT_BAUD]
        }
        _ => vec![1_500_000, DEFAULT_BAUD],
    }
}

pub struct VaultClient {
    port_name: String,
    port: Box<dyn SerialPort>,
    seq: u8,
    baud: u32,
    baud_candidates: Vec<u32>,
    capabilities: u32,
    consecutive_uart_errors: u32,
    /// Serializes multi-step write transactions (`write_begin` -> `write_chunk*` -> `write_end`)
    /// across concurrent FUSE mounts and parallel file copies so two writers never abort each other.
    write_gate: Arc<StdMutex<()>>,
}

impl VaultClient {
    pub fn open(port_name: &str) -> Result<Self> {
        let (client, _) = Self::connect_internal(port_name, 4)?;
        Ok(client)
    }

    /// Fast probe used during COM auto-discovery: negotiates 921,600 (FW v1.1+) or
    /// 1,500,000 (FW v1.0) baud without reopening the port or double-resetting ESP32.
    pub fn open_fast(port_name: &str) -> Result<(Self, DeviceInfo)> {
        Self::connect_internal(port_name, 2)
    }

    fn connect_internal(port_name: &str, rounds: usize) -> Result<(Self, DeviceInfo)> {
        let mut port = serialport::new(port_name, DEFAULT_BAUD)
            .timeout(Duration::from_millis(20))
            .open()?;

        // Release DTR/RTS so ESP32 is not held in reset/bootloader mode
        let _ = port.write_data_terminal_ready(false);
        let _ = port.write_request_to_send(false);
        let _ = port.clear(serialport::ClearBuffer::All);

        let mut client = Self {
            port_name: port_name.to_string(),
            port,
            seq: 1,
            baud: DEFAULT_BAUD,
            baud_candidates: baud_candidates_for_port(port_name),
            capabilities: 0,
            consecutive_uart_errors: 0,
            write_gate: Arc::new(StdMutex::new(())),
        };

        // Probe highest-supported bridge rates first, then BOOT_BAUD.
        let probe = |client: &mut Self, timeout_ms: u64| -> Option<DeviceInfo> {
            let bauds = client.baud_candidates.clone();
            for baud in bauds {
                let _ = client.port.set_baud_rate(baud);
                client.baud = baud;
                let _ = client.port.clear(serialport::ClearBuffer::Input);
                if let Ok(info) = client.ping_once(Duration::from_millis(timeout_ms)) {
                    return Some(info);
                }
            }
            None
        };

        // Fast path: if opening the port did NOT reset ESP32, it answers immediately (<15ms)
        if let Some(info) = probe(&mut client, 110) {
            let info = client.finish_connect_baud(info);
            return Ok((client, info));
        }

        // Slow path: opening the port triggered DTR auto-reset; give ESP32 ~240ms to boot
        let mut last_err = VaultError::Timeout;
        for round in 0..rounds {
            std::thread::sleep(Duration::from_millis(if round == 0 { 240 } else { 180 }));
            match probe(&mut client, 180) {
                Some(info) => {
                    let info = client.finish_connect_baud(info);
                    return Ok((client, info));
                }
                None => last_err = VaultError::Timeout,
            }
        }
        Err(last_err)
    }

    fn sync_any_baud(&mut self) -> Option<DeviceInfo> {
        let mut bauds = vec![self.baud, DEFAULT_BAUD];
        bauds.extend_from_slice(&self.baud_candidates);
        bauds.dedup();
        for baud in bauds {
            if self.port.set_baud_rate(baud).is_err() {
                continue;
            }
            self.baud = baud;
            let _ = self.port.clear(serialport::ClearBuffer::Input);
            if let Ok(info) = self.ping_once(Duration::from_millis(300)) {
                self.capabilities = info.capabilities;
                return Some(info);
            }
        }
        None
    }

    /// Negotiate the fastest bridge-supported UART rate on FW v2.1.8+. Falls back
    /// through lower rates (and BOOT_BAUD) if the USB-UART bridge cannot sustain it.
    fn finish_connect_baud(&mut self, mut info: DeviceInfo) -> DeviceInfo {
        self.capabilities = info.capabilities;
        if info.capabilities & CAP_FAST_BAUD == 0 {
            log::info!("UART link {} baud (device has no fast-baud capability)", self.baud);
            return info;
        }
        let fast_candidates: Vec<u32> = self
            .baud_candidates
            .iter()
            .copied()
            .filter(|&b| b > DEFAULT_BAUD && b > self.baud)
            .collect();
        if fast_candidates.is_empty() {
            log::info!(
                "UART link {} baud (already at bridge maximum, caps {:#x})",
                self.baud,
                self.capabilities
            );
            return info;
        }
        for target in fast_candidates {
            let req = target.to_le_bytes();
            let ack = self.send_and_recv_once(Command::SetBaud, &req, Duration::from_millis(700));
            match ack {
                Ok(Ok(_)) => {
                    std::thread::sleep(Duration::from_millis(30));
                    if self.port.set_baud_rate(target).is_ok() {
                        self.baud = target;
                        let _ = self.port.clear(serialport::ClearBuffer::Input);
                        if let Ok(updated) = self.ping_once(Duration::from_millis(300)) {
                            self.capabilities = updated.capabilities;
                            log::info!(
                                "UART link negotiated at {} baud (caps {:#x})",
                                self.baud,
                                self.capabilities
                            );
                            return updated;
                        }
                    }
                    log::warn!(
                        "Fast-baud ping failed at {} baud; waiting for firmware auto-revert",
                        target
                    );
                    std::thread::sleep(Duration::from_millis(1700));
                    let _ = self.port.set_baud_rate(DEFAULT_BAUD);
                    self.baud = DEFAULT_BAUD;
                    let _ = self.port.clear(serialport::ClearBuffer::Input);
                    if let Ok(recovered) = self.ping_once(Duration::from_millis(300)) {
                        self.capabilities = recovered.capabilities;
                        log::warn!(
                            "Baud {} failed; back at {} baud, trying next rate",
                            target,
                            self.baud
                        );
                        continue;
                    }
                    if let Some(recovered) = self.sync_any_baud() {
                        log::warn!("Fast-baud negotiation recovered at {} baud", self.baud);
                        return recovered;
                    }
                    break;
                }
                _ => {
                    log::warn!("SetBaud {} rejected or ACK lost; checking current link", target);
                    let _ = self.port.set_baud_rate(DEFAULT_BAUD);
                    self.baud = DEFAULT_BAUD;
                    let _ = self.port.clear(serialport::ClearBuffer::Input);
                    let _ = self.ping_once(Duration::from_millis(300));
                    if let Some(recovered) = self.sync_any_baud() {
                        if self.baud > DEFAULT_BAUD {
                            return recovered;
                        }
                        continue;
                    }
                    break;
                }
            }
        }
        if let Some(recovered) = self.sync_any_baud() {
            log::warn!("Fast-baud negotiation recovered at {} baud", self.baud);
            return recovered;
        }
        log::warn!("Fast-baud negotiation failed completely; staying at {} baud", self.baud);
        info.capabilities &= !CAP_FAST_BAUD;
        self.capabilities = info.capabilities;
        info
    }

    pub fn port_name(&self) -> &str {
        &self.port_name
    }

    pub fn baud_rate(&self) -> u32 {
        self.baud
    }

    pub fn write_gate(&self) -> Arc<StdMutex<()>> {
        Arc::clone(&self.write_gate)
    }

    pub fn supports_multi_write(&self) -> bool {
        self.capabilities & CAP_MULTI_WRITE != 0
    }

    pub fn supports_rewrite_step(&self) -> bool {
        self.capabilities & CAP_REWRITE_STEP != 0
    }

    /// Steps down from a noisy high baud rate (e.g. 1.5 Mbaud dropping bytes on a marginal
    /// USB-UART cable/bridge) to the next lower candidate (down to `DEFAULT_BAUD` = 921,600),
    /// removing the noisy rate from `baud_candidates` so `recover_link()` will not jump back up.
    pub fn step_down_baud(&mut self) -> bool {
        if self.baud <= DEFAULT_BAUD {
            return false;
        }
        let old_baud = self.baud;
        self.baud_candidates.retain(|&b| b < old_baud);
        if !self.baud_candidates.contains(&DEFAULT_BAUD) {
            self.baud_candidates.push(DEFAULT_BAUD);
        }
        let target = self
            .baud_candidates
            .iter()
            .copied()
            .max()
            .unwrap_or(DEFAULT_BAUD);
        let req = target.to_le_bytes();
        let _ = self.send_and_recv_once(Command::SetBaud, &req, Duration::from_millis(700));
        std::thread::sleep(Duration::from_millis(35));
        if self.port.set_baud_rate(target).is_ok() {
            self.baud = target;
            let _ = self.port.clear(serialport::ClearBuffer::Input);
            if self.ping_once(Duration::from_millis(400)).is_ok() {
                self.consecutive_uart_errors = 0;
                log::warn!(
                    "UART link noisy at {} baud; stepped down to {} baud",
                    old_baud,
                    self.baud
                );
                return true;
            }
        }
        // If SetBaud was lost due to noise, re-sync at any remaining candidate or old_baud.
        if self.sync_any_baud().is_some() {
            self.consecutive_uart_errors = 0;
            return self.baud < old_baud;
        }
        false
    }

    /// Re-synchronizes the UART after a device reset/glitch: tries the current baud
    /// and both boot/fast rates, then re-negotiates 1.5 Mbaud if supported.
    pub fn recover_link(&mut self) -> Result<DeviceInfo> {
        for round in 0..2 {
            let mut bauds = if round == 0 {
                let mut v = vec![self.baud];
                v.extend_from_slice(&self.baud_candidates);
                v.dedup();
                v
            } else {
                let mut v = self.baud_candidates.clone();
                v.push(self.baud);
                v.dedup();
                v
            };
            if !bauds.contains(&DEFAULT_BAUD) {
                bauds.push(DEFAULT_BAUD);
            }
            for baud in bauds {
                if self.port.set_baud_rate(baud).is_err() {
                    continue;
                }
                self.baud = baud;
                let _ = self.port.clear(serialport::ClearBuffer::Input);
                if let Ok(info) = self.ping_once(Duration::from_millis(300)) {
                    self.capabilities = info.capabilities;
                    let info = self.finish_connect_baud(info);
                    self.capabilities = info.capabilities;
                    log::warn!("UART link recovered at {} baud (caps {:#x})", self.baud, self.capabilities);
                    return Ok(info);
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err(VaultError::Timeout)
    }

    fn next_seq(&mut self) -> u8 {
        self.seq = self.seq.wrapping_add(1);
        if self.seq == 0 {
            self.seq = 1;
        }
        self.seq
    }

    fn is_idempotent_on_timeout(cmd: Command) -> bool {
        matches!(
            cmd,
            Command::Ping
                | Command::GetStatus
                | Command::SetTime
                | Command::GetLogs
                | Command::ClearLogs
                | Command::Unlock
                | Command::Lock
                | Command::ListIndex
                | Command::ReadChunk
                | Command::ReadChunks
                | Command::ReadRange
                | Command::WriteChunk
                | Command::WriteAbort
                | Command::Setattr
                | Command::OtaChunk
                | Command::DisplayGetConfig
                | Command::DisplayApply
                | Command::DisplayPreview
                | Command::GalleryList
                | Command::GalleryChunk
        )
    }

    fn read_exact_timeout(&mut self, buf: &mut [u8], deadline: Instant) -> Result<()> {
        let mut got = 0usize;
        while got < buf.len() {
            if Instant::now() >= deadline {
                return Err(VaultError::Timeout);
            }
            match self.port.read(&mut buf[got..]) {
                Ok(0) => continue,
                Ok(n) => got += n,
                Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
                Err(e) => return Err(VaultError::Io(e)),
            }
        }
        Ok(())
    }

    /// Drains any pending unsolicited serial bytes (e.g. ESP32 Guru Meditation panic backtrace)
    /// and logs printable ASCII lines before clearing the input buffer.
    fn drain_and_log_unsolicited(&mut self) {
        let Ok(avail) = self.port.bytes_to_read() else {
            return;
        };
        if avail == 0 {
            return;
        }
        let to_read = (avail as usize).min(4096);
        let mut buf = vec![0u8; to_read];
        if let Ok(n) = self.port.read(&mut buf) {
            Self::log_serial_noise(&buf[..n]);
        }
    }

    fn log_serial_noise(bytes: &[u8]) {
        // Never log stale/late binary protocol frames (e.g. a late ListIndex slice after
        // a UART timeout retry), which could otherwise dump decrypted metadata strings.
        if bytes.windows(2).any(|w| w == [SYNC_0, SYNC_1])
            || bytes.windows(4).any(|w| w == b"EVI2" || w == b"EVI1")
        {
            return;
        }
        let mut text = String::new();
        for &b in bytes {
            if b == b'\n' || b == b'\r' || (0x20..=0x7E).contains(&b) {
                text.push(b as char);
            }
        }
        let trimmed = text.trim();
        if trimmed.len() >= 6 {
            for line in trimmed.lines() {
                let l = line.trim();
                if !l.is_empty() {
                    log::warn!("ESP32 serial: {}", l);
                }
            }
        }
    }

    /// Reads one complete response frame matching `seq`.
    /// Returns `Ok(Ok(payload))` on success, `Ok(Err(STATUS_ERR_CRC_CODE))` if ESP32
    /// rejected the request CRC before executing it, or `Err(VaultError)`.
    fn recv_frame_once(
        &mut self,
        seq: u8,
        deadline: Instant,
    ) -> Result<std::result::Result<Vec<u8>, u8>> {
        // Scan for SYNC_0, SYNC_1 (handles consecutive 0xAA bytes and logs any panic/console text)
        let mut b = [0u8; 1];
        let mut have_sync0 = false;
        let mut noise: Vec<u8> = Vec::new();
        loop {
            if !have_sync0 {
                if let Err(e) = self.read_exact_timeout(&mut b, deadline) {
                    if !noise.is_empty() {
                        Self::log_serial_noise(&noise);
                    }
                    return Err(e);
                }
                if b[0] != SYNC_0 {
                    if noise.len() < 4096 {
                        noise.push(b[0]);
                    }
                    continue;
                }
            }
            have_sync0 = false;

            if let Err(e) = self.read_exact_timeout(&mut b, deadline) {
                if !noise.is_empty() {
                    Self::log_serial_noise(&noise);
                }
                return Err(e);
            }
            if b[0] == SYNC_0 {
                have_sync0 = true;
                continue;
            }
            if b[0] != SYNC_1 {
                if noise.len() < 4096 {
                    noise.push(b[0]);
                }
                continue;
            }
            if !noise.is_empty() {
                Self::log_serial_noise(&noise);
                noise.clear();
            }

            let mut hdr = [0u8; 4];
            self.read_exact_timeout(&mut hdr, deadline)?;
            let status = hdr[0];
            let rx_seq = hdr[1];
            let len = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;
            if len > MAX_PAYLOAD {
                log::warn!("Ignoring frame with invalid payload length: {}", len);
                continue;
            }

            let mut resp_payload = vec![0u8; len];
            if len > 0 {
                self.read_exact_timeout(&mut resp_payload, deadline)?;
            }

            let mut crc_buf = [0u8; 4];
            self.read_exact_timeout(&mut crc_buf, deadline)?;
            let rx_crc = u32::from_le_bytes(crc_buf);
            let calc_crc = crc32_frame(status, rx_seq, len as u16, &resp_payload);
            if rx_crc != calc_crc {
                return Err(VaultError::CrcMismatch);
            }

            if rx_seq != seq {
                // Stale frame from an earlier timed-out request; keep reading until deadline
                continue;
            }

            if status == STATUS_ERR_CRC_CODE {
                return Ok(Err(STATUS_ERR_CRC_CODE));
            }

            status_to_error(status)?;
            return Ok(Ok(resp_payload));
        }
    }

    /// Sends one request frame at the current baud, draining stale input first.
    fn send_request(&mut self, cmd: Command, payload: &[u8]) -> Result<u8> {
        self.drain_and_log_unsolicited();
        let _ = self.port.clear(serialport::ClearBuffer::Input);
        let seq = self.next_seq();
        let frame = encode_frame(cmd, seq, payload)?;
        self.port.write_all(&frame)?;
        self.port.flush()?;
        Ok(seq)
    }

    /// Single frame exchange attempt. Returns `Ok(Ok(payload))` on success,
    /// `Ok(Err(STATUS_ERR_CRC_CODE))` if ESP32 rejected the request CRC before executing it,
    /// or `Err(VaultError)` on timeout / response error.
    fn send_and_recv_once(
        &mut self,
        cmd: Command,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<std::result::Result<Vec<u8>, u8>> {
        let seq = self.send_request(cmd, payload)?;
        let deadline = Instant::now() + timeout;
        self.recv_frame_once(seq, deadline)
    }

    fn send_and_recv(
        &mut self,
        cmd: Command,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let max_attempts = if Self::is_idempotent_on_timeout(cmd) {
            2
        } else {
            1
        };
        let mut req_crc_retries = 0usize;
        let mut attempt = 0usize;

        loop {
            match self.send_and_recv_once(cmd, payload, timeout) {
                Ok(Ok(resp)) => {
                    self.consecutive_uart_errors = 0;
                    return Ok(resp);
                }
                Ok(Err(STATUS_ERR_CRC_CODE)) => {
                    // ESP32 rejected request CRC before executing `handle_frame` -> always safe to retry!
                    if req_crc_retries < 2 {
                        req_crc_retries += 1;
                        log::warn!("ESP32 reported request CRC mismatch for {:?}, retrying...", cmd);
                        std::thread::sleep(Duration::from_millis(15));
                        continue;
                    }
                    return Err(VaultError::CrcMismatch);
                }
                Ok(Err(other)) => {
                    status_to_error(other)?;
                    return Err(VaultError::UnknownStatus(other));
                }
                Err(VaultError::Timeout) | Err(VaultError::CrcMismatch)
                    if attempt + 1 < max_attempts =>
                {
                    attempt += 1;
                    self.consecutive_uart_errors = self.consecutive_uart_errors.saturating_add(1);
                    log::warn!(
                        "Transient UART timeout/CRC on {:?} (attempt {}/{}), retransmitting...",
                        cmd,
                        attempt,
                        max_attempts
                    );
                    if self.consecutive_uart_errors >= 3 && self.baud > DEFAULT_BAUD {
                        self.step_down_baud();
                    }
                    std::thread::sleep(Duration::from_millis(35));
                }
                Err(e) => {
                    if matches!(e, VaultError::Timeout | VaultError::CrcMismatch) {
                        self.consecutive_uart_errors =
                            self.consecutive_uart_errors.saturating_add(1);
                        if self.consecutive_uart_errors >= 3 && self.baud > DEFAULT_BAUD {
                            self.step_down_baud();
                        }
                    }
                    return Err(e);
                }
            }
        }
    }

    fn ping_once(&mut self, timeout: Duration) -> Result<DeviceInfo> {
        let p = match self.send_and_recv_once(Command::Ping, &[], timeout)? {
            Ok(p) => p,
            Err(_) => return Err(VaultError::CrcMismatch),
        };
        Self::parse_ping(&p)
    }

    fn parse_ping(p: &[u8]) -> Result<DeviceInfo> {
        if p.len() < 3 {
            return Err(VaultError::MalformedResponse("Short PING".into()));
        }
        let protocol_version = p[0];
        let flen = p[1] as usize;
        if 2 + flen + 1 > p.len() {
            return Err(VaultError::MalformedResponse("Bad PING fw len".into()));
        }
        let firmware_version = String::from_utf8_lossy(&p[2..2 + flen]).into_owned();
        let blen = p[2 + flen] as usize;
        if 2 + flen + 1 + blen > p.len() {
            return Err(VaultError::MalformedResponse("Bad PING board len".into()));
        }
        let board_name =
            String::from_utf8_lossy(&p[2 + flen + 1..2 + flen + 1 + blen]).into_owned();
        let caps_off = 2 + flen + 1 + blen;
        let capabilities = if p.len() >= caps_off + 4 {
            u32::from_le_bytes(p[caps_off..caps_off + 4].try_into().unwrap())
        } else {
            0
        };
        Ok(DeviceInfo {
            protocol_version,
            firmware_version,
            board_name,
            capabilities,
        })
    }

    pub fn ping(&mut self) -> Result<DeviceInfo> {
        let p = self.send_and_recv(Command::Ping, &[], Duration::from_millis(600))?;
        let info = Self::parse_ping(&p)?;
        self.capabilities = info.capabilities;
        Ok(info)
    }

    /// Keepalive PING that suppresses the ESP32's WS2812 TX/RX activity LEDs.
    /// Older firmware ignores the extra payload byte and simply blinks as before.
    pub fn ping_quiet(&mut self) -> Result<DeviceInfo> {
        let p = self.send_and_recv(Command::Ping, &[1], Duration::from_millis(600))?;
        let info = Self::parse_ping(&p)?;
        self.capabilities = info.capabilities;
        Ok(info)
    }

    pub fn set_time(&mut self, unix_secs: u64) -> Result<()> {
        self.send_and_recv(
            Command::SetTime,
            &unix_secs.to_le_bytes(),
            Duration::from_secs(2),
        )?;
        Ok(())
    }

    pub fn get_board_logs(&mut self) -> Result<String> {
        let mut raw = Vec::new();
        let mut offset = 0u32;
        loop {
            let p = self.send_and_recv(
                Command::GetLogs,
                &offset.to_le_bytes(),
                Duration::from_secs(4),
            )?;
            if p.len() < 5 {
                return Err(VaultError::MalformedResponse("Short GET_LOGS".into()));
            }
            let _total = u32::from_le_bytes(p[0..4].try_into().unwrap());
            let more = p[4];
            let slice = &p[5..];
            raw.extend_from_slice(slice);
            offset += slice.len() as u32;
            if more == 0 || slice.is_empty() {
                break;
            }
        }
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }

    pub fn clear_board_logs(&mut self) -> Result<()> {
        self.send_and_recv(Command::ClearLogs, &[], Duration::from_secs(3))?;
        Ok(())
    }

    pub fn get_status(&mut self) -> Result<DeviceStatus> {
        // First call after mount may scan FAT32 free clusters once (~1-3s on large cards),
        // subsequent calls return from ESP32 RAM cache in <1ms.
        let p = self.send_and_recv(Command::GetStatus, &[], Duration::from_secs(6))?;
        Self::parse_status(&p)
    }

    /// Background-poll variant of GET_STATUS: the ESP32 answers normally but keeps its
    /// WS2812 TX/RX LEDs dark, so idle keepalives don't make the strip pulse every second.
    pub fn get_status_quiet(&mut self) -> Result<DeviceStatus> {
        let p = self.send_and_recv(Command::GetStatus, &[1], Duration::from_secs(6))?;
        Self::parse_status(&p)
    }

    fn parse_status(p: &[u8]) -> Result<DeviceStatus> {
        if p.len() < 26 {
            return Err(VaultError::MalformedResponse("Short GET_STATUS".into()));
        }
        Ok(DeviceStatus {
            sd_present: p[0] != 0,
            state: VaultState::from_u8(p[1]),
            sd_total_bytes: u64::from_le_bytes(p[2..10].try_into().unwrap()),
            sd_used_bytes: u64::from_le_bytes(p[10..18].try_into().unwrap()),
            failed_attempts: u32::from_le_bytes(p[18..22].try_into().unwrap()),
            file_count: u32::from_le_bytes(p[22..26].try_into().unwrap()),
            lock_reason: p.get(26).copied().unwrap_or(0),
            reset_reason: p.get(27).copied().unwrap_or(0),
        })
    }

    // ---- OLED display & gallery commands (FW v2.4.0+) ----

    pub fn display_get_config(&mut self) -> Result<Vec<u8>> {
        self.send_and_recv(Command::DisplayGetConfig, &[], Duration::from_secs(4))
    }

    /// Applies a 192-byte display config. When `persist` is true it is saved to LittleFS;
    /// otherwise it is only applied in RAM (live preview / constructor mode).
    pub fn display_apply_config(&mut self, cfg: &[u8], persist: bool) -> Result<()> {
        let mut payload = Vec::with_capacity(1 + cfg.len());
        payload.push(if persist { 1 } else { 0 });
        payload.extend_from_slice(cfg);
        self.send_and_recv(Command::DisplayApply, &payload, Duration::from_secs(6))?;
        Ok(())
    }

    /// Returns [present:u8, panel:u8, width:u8, height:u8, framebuffer 1024 bytes] for the
    /// dashboard rendered with the current config.
    pub fn display_preview(&mut self) -> Result<Vec<u8>> {
        self.send_and_recv(Command::DisplayPreview, &[], Duration::from_secs(5))
    }

    /// Returns lines "name|size|frames|fps\n".
    pub fn gallery_list(&mut self) -> Result<String> {
        let p = self.send_and_recv(Command::GalleryList, &[], Duration::from_secs(5))?;
        Ok(String::from_utf8_lossy(&p).into_owned())
    }

    pub fn gallery_upload(&mut self, name: &str, data: &[u8]) -> Result<()> {
        let name_bytes = name.as_bytes();
        if name_bytes.is_empty() || name_bytes.len() > 31 {
            return Err(VaultError::MalformedResponse("Bad gallery asset name".into()));
        }
        let mut begin = Vec::with_capacity(6 + name_bytes.len());
        begin.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        begin.extend_from_slice(name_bytes);
        begin.extend_from_slice(&(data.len() as u32).to_le_bytes());
        self.send_and_recv(Command::GalleryBegin, &begin, Duration::from_secs(6))?;

        let crc = crc32fast::hash(data);
        let chunk_size = 4096usize;
        let mut offset = 0usize;
        while offset < data.len() {
            let end = (offset + chunk_size).min(data.len());
            let mut payload = Vec::with_capacity(4 + (end - offset));
            payload.extend_from_slice(&(offset as u32).to_le_bytes());
            payload.extend_from_slice(&data[offset..end]);
            self.send_and_recv(Command::GalleryChunk, &payload, Duration::from_secs(8))?;
            offset = end;
        }
        self.send_and_recv(Command::GalleryEnd, &crc.to_le_bytes(), Duration::from_secs(6))?;
        Ok(())
    }

    pub fn gallery_delete(&mut self, name: &str) -> Result<()> {
        let nb = name.as_bytes();
        if nb.is_empty() || nb.len() > 31 {
            return Err(VaultError::MalformedResponse("Bad gallery asset name".into()));
        }
        let mut payload = Vec::with_capacity(2 + nb.len());
        payload.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        payload.extend_from_slice(nb);
        self.send_and_recv(Command::GalleryDelete, &payload, Duration::from_secs(5))?;
        Ok(())
    }

    pub fn init_vault(&mut self, password: &str) -> Result<()> {
        let mut pw = password.as_bytes().to_vec();
        let res = self.send_and_recv(Command::InitVault, &pw, Duration::from_secs(12));
        pw.zeroize();
        res.map(|_| ())
    }

    pub fn unlock(&mut self, password: &str) -> Result<()> {
        let mut pw = password.as_bytes().to_vec();
        // ESP32 PBKDF2 + SD index load can take ~8-12s, so allow 20s per attempt;
        // wrong-password backoff is capped at 2.5s so AuthFailed still returns promptly.
        let res = self.send_and_recv(Command::Unlock, &pw, Duration::from_secs(20));
        pw.zeroize();
        res.map(|_| ())
    }

    pub fn lock(&mut self) -> Result<()> {
        self.send_and_recv(Command::Lock, &[], Duration::from_secs(2))?;
        Ok(())
    }

    pub fn change_password(&mut self, old_password: &str, new_password: &str) -> Result<()> {
        let old_b = old_password.as_bytes();
        let new_b = new_password.as_bytes();
        let mut payload = Vec::with_capacity(4 + old_b.len() + new_b.len());
        payload.extend_from_slice(&(old_b.len() as u16).to_le_bytes());
        payload.extend_from_slice(old_b);
        payload.extend_from_slice(&(new_b.len() as u16).to_le_bytes());
        payload.extend_from_slice(new_b);
        let res = self.send_and_recv(Command::ChangePassword, &payload, Duration::from_secs(20));
        payload.zeroize();
        res.map(|_| ())
    }

    pub fn format_sd(&mut self, regen_pepper: bool) -> Result<()> {
        let mut payload = Vec::with_capacity(8);
        payload.extend_from_slice(b"FORMAT!");
        payload.push(if regen_pepper { 1 } else { 0 });
        self.send_and_recv(Command::FormatSd, &payload, Duration::from_secs(45))?;
        Ok(())
    }

    pub fn list_index(&mut self) -> Result<ParsedIndex> {
        let mut raw = Vec::new();
        let mut offset = 0u32;
        loop {
            let p = self.send_and_recv(
                Command::ListIndex,
                &offset.to_le_bytes(),
                Duration::from_secs(4),
            )?;
            if p.len() < 5 {
                return Err(VaultError::MalformedResponse("Short LIST_INDEX".into()));
            }
            let _total = u32::from_le_bytes(p[0..4].try_into().unwrap());
            let more = p[4];
            let slice = &p[5..];
            raw.extend_from_slice(slice);
            offset += slice.len() as u32;
            if more == 0 || slice.is_empty() {
                break;
            }
        }
        let res = parse_index_plain(&raw);
        raw.zeroize();
        res
    }

    pub fn read_chunk(&mut self, file_id: u32, chunk_idx: u32) -> Result<(Vec<u8>, usize, bool)> {
        let mut req = [0u8; 8];
        req[0..4].copy_from_slice(&file_id.to_le_bytes());
        req[4..8].copy_from_slice(&chunk_idx.to_le_bytes());
        let p = self.send_and_recv(Command::ReadChunk, &req, Duration::from_secs(4))?;
        if p.len() < 5 {
            return Err(VaultError::MalformedResponse("Short READ_CHUNK".into()));
        }
        let total_size = u32::from_le_bytes(p[0..4].try_into().unwrap()) as usize;
        let is_last = p[4] != 0;
        Ok((p[5..].to_vec(), total_size, is_last))
    }

    /// Reads up to READ_BATCH_CHUNKS consecutive chunks in one request. The firmware
    /// streams one response frame per chunk back-to-back, overlapping SD/crypto work
    /// with UART TX and eliminating the per-chunk round-trip gap. Automatically
    /// falls back to single-chunk READ_CHUNK on older firmware.
    pub fn read_chunks(
        &mut self,
        file_id: u32,
        start_chunk: u32,
        count: usize,
    ) -> Result<Vec<(Vec<u8>, usize, bool)>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        if count > READ_BATCH_CHUNKS {
            let mut out = Vec::with_capacity(count);
            let mut c = start_chunk;
            let mut left = count;
            while left > 0 {
                let take = left.min(READ_BATCH_CHUNKS);
                let mut part = self.read_chunks(file_id, c, take)?;
                out.append(&mut part);
                c = c.wrapping_add(take as u32);
                left -= take;
            }
            return Ok(out);
        }
        if self.capabilities & CAP_BATCH_READ == 0 || count == 1 {
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                match self.read_chunk(file_id, start_chunk + i as u32) {
                    Ok(item) => out.push(item),
                    Err(e) => {
                        zeroize_chunk_results(&mut out);
                        return Err(e);
                    }
                }
            }
            return Ok(out);
        }

        let mut req = [0u8; 10];
        req[0..4].copy_from_slice(&file_id.to_le_bytes());
        req[4..8].copy_from_slice(&start_chunk.to_le_bytes());
        req[8..10].copy_from_slice(&(count as u16).to_le_bytes());

        let max_attempts = 2usize;
        let mut attempt = 0usize;
        let mut crc_retries = 0usize;
        loop {
            let seq = self.send_request(Command::ReadChunks, &req)?;
            let mut results: Vec<(Vec<u8>, usize, bool)> = Vec::with_capacity(count);
            let mut transient_err: Option<VaultError> = None;
            let mut request_crc_rejected = false;
            let mut fatal_err: Option<VaultError> = None;

            for _ in 0..count {
                let deadline = Instant::now() + Duration::from_secs(4);
                match self.recv_frame_once(seq, deadline) {
                    Ok(Ok(p)) => {
                        if p.len() < 5 {
                            fatal_err = Some(VaultError::MalformedResponse(
                                "Short READ_CHUNKS frame".into(),
                            ));
                            break;
                        }
                        let total_size =
                            u32::from_le_bytes(p[0..4].try_into().unwrap()) as usize;
                        let is_last = p[4] != 0;
                        results.push((p[5..].to_vec(), total_size, is_last));
                        if is_last {
                            break;
                        }
                    }
                    Ok(Err(STATUS_ERR_CRC_CODE)) => {
                        request_crc_rejected = true;
                        break;
                    }
                    Ok(Err(other)) => {
                        fatal_err = Some(match status_to_error(other) {
                            Err(e) => e,
                            Ok(()) => VaultError::UnknownStatus(other),
                        });
                        break;
                    }
                    Err(e @ VaultError::Timeout) | Err(e @ VaultError::CrcMismatch) => {
                        transient_err = Some(e);
                        break;
                    }
                    Err(e) => {
                        fatal_err = Some(e);
                        break;
                    }
                }
            }

            if let Some(e) = fatal_err {
                zeroize_chunk_results(&mut results);
                return Err(e);
            }
            if request_crc_rejected {
                zeroize_chunk_results(&mut results);
                if crc_retries < 2 {
                    crc_retries += 1;
                    log::warn!("ESP32 reported request CRC mismatch for ReadChunks, retrying...");
                    std::thread::sleep(Duration::from_millis(15));
                    continue;
                }
                return Err(VaultError::CrcMismatch);
            }
            if let Some(e) = transient_err {
                zeroize_chunk_results(&mut results);
                if attempt + 1 < max_attempts {
                    attempt += 1;
                    log::warn!(
                        "Transient UART timeout/CRC on ReadChunks (attempt {}/{}), retransmitting...",
                        attempt,
                        max_attempts
                    );
                    std::thread::sleep(Duration::from_millis(35));
                    continue;
                }
                return Err(e);
            }
            return Ok(results);
        }
    }

    /// Reads a byte range inside a single encrypted chunk. Firmware decrypts the
    /// whole chunk but transmits only the requested slice, making small random reads
    /// dramatically faster over the UART. Falls back to READ_CHUNK on old firmware.
    pub fn read_range(
        &mut self,
        file_id: u32,
        chunk_idx: u32,
        offset: usize,
        len: usize,
    ) -> Result<(Vec<u8>, usize, bool)> {
        if len == 0 {
            return Ok((Vec::new(), 0, false));
        }
        if self.capabilities & CAP_READ_RANGE == 0 || offset >= CHUNK_SIZE || offset + len > CHUNK_SIZE {
            let (chunk, total, is_last) = self.read_chunk(file_id, chunk_idx)?;
            let end = (offset + len).min(chunk.len());
            let slice = if offset < end { chunk[offset..end].to_vec() } else { Vec::new() };
            return Ok((slice, total, is_last));
        }
        let mut req = [0u8; 12];
        req[0..4].copy_from_slice(&file_id.to_le_bytes());
        req[4..8].copy_from_slice(&chunk_idx.to_le_bytes());
        req[8..10].copy_from_slice(&(offset as u16).to_le_bytes());
        req[10..12].copy_from_slice(&(len as u16).to_le_bytes());
        let p = self.send_and_recv(Command::ReadRange, &req, Duration::from_secs(4))?;
        if p.len() < 5 {
            return Err(VaultError::MalformedResponse("Short READ_RANGE".into()));
        }
        let total_size = u32::from_le_bytes(p[0..4].try_into().unwrap()) as usize;
        let is_last = p[4] != 0;
        Ok((p[5..].to_vec(), total_size, is_last))
    }

    pub fn read_file(&mut self, file_id: u32) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        let mut chunk_idx = 0u32;
        loop {
            let (chunk, total_size, is_last) = self.read_chunk(file_id, chunk_idx)?;
            if data.capacity() < total_size {
                data.reserve(total_size - data.len());
            }
            data.extend_from_slice(&chunk);
            if is_last {
                break;
            }
            chunk_idx += 1;
        }
        Ok(data)
    }

    pub fn write_begin(&mut self, path: &str, mode: u32, mtime: u64) -> Result<u32> {
        let pb = path.as_bytes();
        let mut begin_req = Vec::with_capacity(2 + pb.len() + 12);
        begin_req.extend_from_slice(&(pb.len() as u16).to_le_bytes());
        begin_req.extend_from_slice(pb);
        begin_req.extend_from_slice(&mode.to_le_bytes());
        begin_req.extend_from_slice(&mtime.to_le_bytes());

        let resp = self.send_and_recv(Command::WriteBegin, &begin_req, Duration::from_secs(5))?;
        if resp.len() < 4 {
            return Err(VaultError::MalformedResponse("Short WRITE_BEGIN".into()));
        }
        Ok(u32::from_le_bytes(resp[0..4].try_into().unwrap()))
    }

    pub fn write_chunk(&mut self, file_id: u32, chunk_idx: u32, chunk: &[u8]) -> Result<()> {
        let mut req = Vec::with_capacity(8 + chunk.len());
        req.extend_from_slice(&file_id.to_le_bytes());
        req.extend_from_slice(&chunk_idx.to_le_bytes());
        req.extend_from_slice(chunk);
        self.send_and_recv(Command::WriteChunk, &req, Duration::from_secs(6))?;
        Ok(())
    }

    /// Writes consecutive chunks using single-chunk WRITE_CHUNK frames. The device
    /// coalesces consecutive chunks into batched SD writes internally while keeping
    /// the wire protocol compact enough for the ESP32's RAM budget.
    pub fn write_chunks(&mut self, file_id: u32, start_chunk: u32, data: &[u8]) -> Result<()> {
        for (i, chunk) in data.chunks(CHUNK_SIZE).enumerate() {
            self.write_chunk(file_id, start_chunk + i as u32, chunk)?;
        }
        Ok(())
    }

    pub fn write_end(&mut self, file_id: u32, total_size: u32) -> Result<()> {
        let mut end_req = [0u8; 8];
        end_req[0..4].copy_from_slice(&file_id.to_le_bytes());
        end_req[4..8].copy_from_slice(&total_size.to_le_bytes());
        self.send_and_recv(Command::WriteEnd, &end_req, Duration::from_secs(8))?;
        Ok(())
    }

    /// Aborts an in-progress streaming write and removes the partial device temp file.
    /// Best-effort and idempotent; falls back to an intentionally mismatched WRITE_END
    /// on firmware older than v2.1.6 (which triggers the device's abort path).
    pub fn write_abort(&mut self, file_id: u32) -> Result<()> {
        let req = file_id.to_le_bytes();
        match self.send_and_recv(Command::WriteAbort, &req, Duration::from_secs(2)) {
            Ok(_) => Ok(()),
            Err(VaultError::UnknownStatus(0x01)) => {
                // FW <= 2.1.5: write_end with an impossible total size aborts the active write.
                let mut end_req = [0u8; 8];
                end_req[0..4].copy_from_slice(&file_id.to_le_bytes());
                end_req[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
                let _ = self.send_and_recv(Command::WriteEnd, &end_req, Duration::from_secs(3));
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    pub fn rewrite_begin_file(
        &mut self,
        file_id: u32,
        new_size: u32,
        mode: u32,
        mtime: u64,
    ) -> Result<()> {
        let mut begin = [0u8; 20];
        begin[0..4].copy_from_slice(&file_id.to_le_bytes());
        begin[4..8].copy_from_slice(&new_size.to_le_bytes());
        begin[8..12].copy_from_slice(&mode.to_le_bytes());
        begin[12..20].copy_from_slice(&mtime.to_le_bytes());
        self.send_and_recv(Command::RewriteBegin, &begin, Duration::from_secs(20))?;
        Ok(())
    }

    pub fn rewrite_patch_chunk(
        &mut self,
        file_id: u32,
        chunk_idx: u32,
        offset: usize,
        buf: &[u8],
        last_for_chunk: bool,
    ) -> Result<()> {
        let mut req = Vec::with_capacity(13 + buf.len());
        req.extend_from_slice(&file_id.to_le_bytes());
        req.extend_from_slice(&chunk_idx.to_le_bytes());
        req.extend_from_slice(&(offset as u16).to_le_bytes());
        req.extend_from_slice(&(buf.len() as u16).to_le_bytes());
        req.push(if last_for_chunk { 1 } else { 0 });
        req.extend_from_slice(buf);
        self.send_and_recv(Command::RewritePatch, &req, Duration::from_secs(20))?;
        Ok(())
    }

    /// Copies up to `max_chunks` unchanged old chunks locally on the device during a rewrite.
    /// Returns the device's next chunk index after the copy.
    pub fn rewrite_copy_old(&mut self, file_id: u32, max_chunks: u16) -> Result<u32> {
        let mut req = [0u8; 6];
        req[0..4].copy_from_slice(&file_id.to_le_bytes());
        req[4..6].copy_from_slice(&max_chunks.to_le_bytes());
        let p = self.send_and_recv(Command::RewriteCopy, &req, Duration::from_secs(20))?;
        if p.len() < 4 {
            return Err(VaultError::MalformedResponse("Short REWRITE_COPY".into()));
        }
        Ok(u32::from_le_bytes(p[0..4].try_into().unwrap()))
    }

    /// Performs a bounded finalization step (copies at most `max_chunks` old chunks).
    /// Returns `(done, next_chunk)`. When `done` is true the new file is committed.
    pub fn rewrite_end_step(&mut self, file_id: u32, max_chunks: u16) -> Result<(bool, u32)> {
        let mut req = [0u8; 6];
        req[0..4].copy_from_slice(&file_id.to_le_bytes());
        req[4..6].copy_from_slice(&max_chunks.to_le_bytes());
        let p = self.send_and_recv(Command::RewriteEndStep, &req, Duration::from_secs(20))?;
        if p.len() < 5 {
            return Err(VaultError::MalformedResponse("Short REWRITE_END_STEP".into()));
        }
        let next = u32::from_le_bytes(p[1..5].try_into().unwrap());
        Ok((p[0] != 0, next))
    }

    pub fn rewrite_abort_file(&mut self, file_id: u32) -> Result<()> {
        self.send_and_recv(
            Command::RewriteAbort,
            &file_id.to_le_bytes(),
            Duration::from_secs(5),
        )?;
        Ok(())
    }

    /// Re-encrypts an existing file on the device with a fresh base nonce while applying
    /// sparse host patches (chunk_idx, offset_in_chunk, bytes) in ascending chunk order.
    /// Unchanged chunks are copied locally on the SD card, avoiding UART roundtrips.
    pub fn rewrite_file(
        &mut self,
        file_id: u32,
        new_size: u32,
        mode: u32,
        mtime: u64,
        patches: &[(u32, usize, Vec<u8>)],
    ) -> Result<()> {
        if self.capabilities & CAP_REWRITE == 0 {
            return Err(VaultError::DeviceIo);
        }
        if self.capabilities & CAP_REWRITE_STEP == 0 {
            return self.rewrite_file_legacy(file_id, new_size, mode, mtime, patches);
        }
        let total_chunks = ((new_size as usize) + CHUNK_SIZE - 1) / CHUNK_SIZE;
        let res: Result<()> = (|| {
            self.rewrite_begin_file(file_id, new_size, mode, mtime)?;
            let mut next_chunk = 0u32;
            for (i, (chunk_idx, offset, buf)) in patches.iter().enumerate() {
                let ci = *chunk_idx as usize;
                if ci >= total_chunks || *offset + buf.len() > CHUNK_SIZE || buf.is_empty() {
                    return Err(VaultError::DeviceIo);
                }
                let chunk_len = if ci + 1 == total_chunks {
                    new_size as usize - ci * CHUNK_SIZE
                } else {
                    CHUNK_SIZE
                };
                if *offset + buf.len() > chunk_len {
                    return Err(VaultError::DeviceIo);
                }
                while next_chunk < *chunk_idx {
                    let want = 1u16;
                    let got = self.rewrite_copy_old(file_id, want)?;
                    if got <= next_chunk {
                        return Err(VaultError::MalformedResponse(
                            "REWRITE_COPY did not advance".into(),
                        ));
                    }
                    next_chunk = got;
                }
                let last_for_chunk = patches
                    .get(i + 1)
                    .map(|(next_idx, _, _)| *next_idx != *chunk_idx)
                    .unwrap_or(true);
                self.rewrite_patch_chunk(file_id, *chunk_idx, *offset, buf, last_for_chunk)?;
                if last_for_chunk {
                    next_chunk = *chunk_idx + 1;
                }
            }
            loop {
                let (done, _next) = self.rewrite_end_step(file_id, 1)?;
                if done {
                    break;
                }
            }
            Ok(())
        })();
        if res.is_err() {
            let _ = self.rewrite_abort_file(file_id);
        }
        res
    }

    fn rewrite_file_legacy(
        &mut self,
        file_id: u32,
        new_size: u32,
        mode: u32,
        mtime: u64,
        patches: &[(u32, usize, Vec<u8>)],
    ) -> Result<()> {
        if self.capabilities & CAP_REWRITE == 0 {
            return Err(VaultError::DeviceIo);
        }
        let mut begin = [0u8; 20];
        begin[0..4].copy_from_slice(&file_id.to_le_bytes());
        begin[4..8].copy_from_slice(&new_size.to_le_bytes());
        begin[8..12].copy_from_slice(&mode.to_le_bytes());
        begin[12..20].copy_from_slice(&mtime.to_le_bytes());
        if let Err(e) = self.send_and_recv(Command::RewriteBegin, &begin, Duration::from_secs(20)) {
            let _ = self.send_and_recv(
                Command::RewriteAbort,
                &file_id.to_le_bytes(),
                Duration::from_secs(5),
            );
            return Err(e);
        }
        let total_chunks = ((new_size as usize) + CHUNK_SIZE - 1) / CHUNK_SIZE;
        let mut result: Result<()> = Ok(());
        for (i, (chunk_idx, offset, buf)) in patches.iter().enumerate() {
            let ci = *chunk_idx as usize;
            if ci >= total_chunks || *offset + buf.len() > CHUNK_SIZE || buf.is_empty() {
                result = Err(VaultError::DeviceIo);
                break;
            }
            let chunk_len = if ci + 1 == total_chunks {
                new_size as usize - ci * CHUNK_SIZE
            } else {
                CHUNK_SIZE
            };
            if *offset + buf.len() > chunk_len {
                result = Err(VaultError::DeviceIo);
                break;
            }
            let last_for_chunk = patches
                .get(i + 1)
                .map(|(next_idx, _, _)| *next_idx != *chunk_idx)
                .unwrap_or(true);
            let mut req = Vec::with_capacity(13 + buf.len());
            req.extend_from_slice(&file_id.to_le_bytes());
            req.extend_from_slice(&chunk_idx.to_le_bytes());
            req.extend_from_slice(&(*offset as u16).to_le_bytes());
            req.extend_from_slice(&(buf.len() as u16).to_le_bytes());
            req.push(if last_for_chunk { 1 } else { 0 });
            req.extend_from_slice(buf);
            if let Err(e) =
                self.send_and_recv(Command::RewritePatch, &req, Duration::from_secs(600))
            {
                result = Err(e);
                break;
            }
        }
        if result.is_ok() {
            result = self
                .send_and_recv(
                    Command::RewriteEnd,
                    &file_id.to_le_bytes(),
                    Duration::from_secs(600),
                )
                .map(|_| ());
        }
        if result.is_err() {
            let _ = self.send_and_recv(
                Command::RewriteAbort,
                &file_id.to_le_bytes(),
                Duration::from_secs(10),
            );
        }
        result
    }

    pub fn write_file(&mut self, path: &str, mode: u32, mtime: u64, data: &[u8]) -> Result<u32> {
        let file_id = self.write_begin(path, mode, mtime)?;
        if let Err(e) = self.write_chunks(file_id, 0, data) {
            let _ = self.write_abort(file_id);
            return Err(e);
        }
        if let Err(e) = self.write_end(file_id, data.len() as u32) {
            let _ = self.write_abort(file_id);
            return Err(e);
        }
        Ok(file_id)
    }

    pub fn mkdir(&mut self, path: &str, mode: u32, mtime: u64) -> Result<()> {
        let pb = path.as_bytes();
        let mut req = Vec::with_capacity(2 + pb.len() + 12);
        req.extend_from_slice(&(pb.len() as u16).to_le_bytes());
        req.extend_from_slice(pb);
        req.extend_from_slice(&mode.to_le_bytes());
        req.extend_from_slice(&mtime.to_le_bytes());
        self.send_and_recv(Command::Mkdir, &req, Duration::from_secs(5))?;
        Ok(())
    }

    pub fn delete(&mut self, path: &str) -> Result<()> {
        let pb = path.as_bytes();
        let mut req = Vec::with_capacity(2 + pb.len());
        req.extend_from_slice(&(pb.len() as u16).to_le_bytes());
        req.extend_from_slice(pb);
        self.send_and_recv(Command::Delete, &req, Duration::from_secs(5))?;
        Ok(())
    }

    pub fn rename(&mut self, old_path: &str, new_path: &str) -> Result<()> {
        let ob = old_path.as_bytes();
        let nb = new_path.as_bytes();
        let mut req = Vec::with_capacity(4 + ob.len() + nb.len());
        req.extend_from_slice(&(ob.len() as u16).to_le_bytes());
        req.extend_from_slice(ob);
        req.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        req.extend_from_slice(nb);
        self.send_and_recv(Command::Rename, &req, Duration::from_secs(5))?;
        Ok(())
    }

    pub fn setattr(&mut self, path: &str, mode: u32, mtime: u64) -> Result<()> {
        let pb = path.as_bytes();
        let mut req = Vec::with_capacity(2 + pb.len() + 12);
        req.extend_from_slice(&(pb.len() as u16).to_le_bytes());
        req.extend_from_slice(pb);
        req.extend_from_slice(&mode.to_le_bytes());
        req.extend_from_slice(&mtime.to_le_bytes());
        self.send_and_recv(Command::Setattr, &req, Duration::from_secs(5))?;
        Ok(())
    }

    pub fn create_volume(&mut self, label: &str) -> Result<String> {
        let lb = label.as_bytes();
        let mut req = Vec::with_capacity(2 + lb.len());
        req.extend_from_slice(&(lb.len() as u16).to_le_bytes());
        req.extend_from_slice(lb);
        let resp = self.send_and_recv(Command::CreateVolume, &req, Duration::from_secs(6))?;
        if resp.len() < 2 {
            return Err(VaultError::MalformedResponse("Short CREATE_VOLUME".into()));
        }
        let ilen = u16::from_le_bytes(resp[0..2].try_into().unwrap()) as usize;
        if 2 + ilen > resp.len() {
            return Err(VaultError::MalformedResponse(
                "Truncated CREATE_VOLUME id".into(),
            ));
        }
        Ok(String::from_utf8_lossy(&resp[2..2 + ilen]).into_owned())
    }

    pub fn rename_volume(&mut self, volume_id: &str, new_label: &str) -> Result<()> {
        let ib = volume_id.as_bytes();
        let lb = new_label.as_bytes();
        let mut req = Vec::with_capacity(4 + ib.len() + lb.len());
        req.extend_from_slice(&(ib.len() as u16).to_le_bytes());
        req.extend_from_slice(ib);
        req.extend_from_slice(&(lb.len() as u16).to_le_bytes());
        req.extend_from_slice(lb);
        self.send_and_recv(Command::RenameVolume, &req, Duration::from_secs(6))?;
        Ok(())
    }

    pub fn delete_volume(&mut self, volume_id: &str) -> Result<()> {
        let ib = volume_id.as_bytes();
        let mut req = Vec::with_capacity(2 + ib.len());
        req.extend_from_slice(&(ib.len() as u16).to_le_bytes());
        req.extend_from_slice(ib);
        self.send_and_recv(Command::DeleteVolume, &req, Duration::from_secs(15))?;
        Ok(())
    }

    /// Streams a compiled `firmware.bin` over USB UART into ESP32's inactive OTA slot.
    /// Requires the user to have physically held the IO16 button for >= 5s (Flash Mode).
    pub fn ota_flash<F: FnMut(usize, usize)>(
        &mut self,
        firmware: &[u8],
        mut on_progress: F,
    ) -> Result<()> {
        if firmware.is_empty() {
            return Err(VaultError::InvalidArgs);
        }
        let total_size = firmware.len() as u32;
        let expected_crc = crc32fast::hash(firmware);

        // Flash at the conservative boot rate (921.6 kbaud) instead of the negotiated
        // 1.5 Mbaud: 8 KB chunks are much less sensitive to UART glitches/line noise and
        // the board reboots right after OTA anyway.
        if self.baud > DEFAULT_BAUD {
            let req = DEFAULT_BAUD.to_le_bytes();
            if self.send_and_recv(Command::SetBaud, &req, Duration::from_secs(3)).is_ok() {
                std::thread::sleep(Duration::from_millis(30));
                if self.port.set_baud_rate(DEFAULT_BAUD).is_ok() {
                    self.baud = DEFAULT_BAUD;
                    let _ = self.port.clear(serialport::ClearBuffer::Input);
                    std::thread::sleep(Duration::from_millis(30));
                    let _ = self.ping_once(Duration::from_millis(400));
                }
            }
        }

        let mut begin_req = [0u8; 8];
        begin_req[0..4].copy_from_slice(&total_size.to_le_bytes());
        begin_req[4..8].copy_from_slice(&expected_crc.to_le_bytes());
        // Update.begin erases the target OTA flash partition (~1-3s)
        self.send_and_recv(Command::OtaBegin, &begin_req, Duration::from_secs(15))?;

        let mut offset = 0usize;
        for chunk in firmware.chunks(CHUNK_SIZE) {
            let mut req = Vec::with_capacity(4 + chunk.len());
            req.extend_from_slice(&(offset as u32).to_le_bytes());
            req.extend_from_slice(chunk);
            let mut ok = false;
            let mut last_err: Option<VaultError> = None;
            for _ in 0..4 {
                match self.send_and_recv(Command::OtaChunk, &req, Duration::from_secs(8)) {
                    Ok(_) => {
                        ok = true;
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        std::thread::sleep(Duration::from_millis(70));
                    }
                }
            }
            if !ok {
                return Err(last_err.unwrap_or(VaultError::Timeout));
            }
            offset += chunk.len();
            on_progress(offset, firmware.len());
        }

        self.send_and_recv(Command::OtaEnd, &[], Duration::from_secs(10))?;
        Ok(())
    }
}
