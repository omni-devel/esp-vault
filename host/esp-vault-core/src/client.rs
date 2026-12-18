use crate::error::{Result, VaultError};
use crate::protocol::{
    crc32_frame, encode_frame, parse_index_plain, status_to_error, Command, DeviceInfo,
    DeviceStatus, ParsedIndex, VaultState, CHUNK_SIZE, DEFAULT_BAUD, LEGACY_BAUD, MAX_PAYLOAD,
    SYNC_0, SYNC_1,
};
use serialport::SerialPort;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use zeroize::Zeroize;

const STATUS_ERR_CRC_CODE: u8 = 0x0D;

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

pub struct VaultClient {
    port_name: String,
    port: Box<dyn SerialPort>,
    seq: u8,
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
            write_gate: Arc::new(StdMutex::new(())),
        };

        // Fast path: if opening the port did NOT reset ESP32, it answers immediately (<15ms)
        for &baud in &[DEFAULT_BAUD, LEGACY_BAUD] {
            let _ = client.port.set_baud_rate(baud);
            let _ = client.port.clear(serialport::ClearBuffer::Input);
            if let Ok(info) = client.ping_once(Duration::from_millis(140)) {
                return Ok((client, info));
            }
        }

        // Slow path: opening the port triggered DTR auto-reset; give ESP32 ~240ms to boot
        let mut last_err = VaultError::Timeout;
        for round in 0..rounds {
            std::thread::sleep(Duration::from_millis(if round == 0 { 240 } else { 180 }));
            for &baud in &[DEFAULT_BAUD, LEGACY_BAUD] {
                let _ = client.port.set_baud_rate(baud);
                let _ = client.port.clear(serialport::ClearBuffer::Input);
                match client.ping_once(Duration::from_millis(220)) {
                    Ok(info) => return Ok((client, info)),
                    Err(e) => last_err = e,
                }
            }
        }
        Err(last_err)
    }

    pub fn port_name(&self) -> &str {
        &self.port_name
    }

    pub fn write_gate(&self) -> Arc<StdMutex<()>> {
        Arc::clone(&self.write_gate)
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
                | Command::WriteChunk
                | Command::WriteAbort
                | Command::Setattr
                | Command::OtaChunk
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

    /// Single frame exchange attempt. Returns `Ok(Ok(payload))` on success,
    /// `Ok(Err(STATUS_ERR_CRC_CODE))` if ESP32 rejected the request CRC before executing it,
    /// or `Err(VaultError)` on timeout / response error.
    fn send_and_recv_once(
        &mut self,
        cmd: Command,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<std::result::Result<Vec<u8>, u8>> {
        self.drain_and_log_unsolicited();
        let _ = self.port.clear(serialport::ClearBuffer::Input);

        let seq = self.next_seq();
        let frame = encode_frame(cmd, seq, payload)?;
        self.port.write_all(&frame)?;
        self.port.flush()?;

        let deadline = Instant::now() + timeout;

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
                Ok(Ok(resp)) => return Ok(resp),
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
                    log::warn!(
                        "Transient UART timeout/CRC on {:?} (attempt {}/{}), retransmitting...",
                        cmd,
                        attempt,
                        max_attempts
                    );
                    std::thread::sleep(Duration::from_millis(35));
                }
                Err(e) => return Err(e),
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
        Ok(DeviceInfo {
            protocol_version,
            firmware_version,
            board_name,
        })
    }

    pub fn ping(&mut self) -> Result<DeviceInfo> {
        let p = self.send_and_recv(Command::Ping, &[], Duration::from_millis(600))?;
        Self::parse_ping(&p)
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

    pub fn init_vault(&mut self, password: &str) -> Result<()> {
        let mut pw = password.as_bytes().to_vec();
        let res = self.send_and_recv(Command::InitVault, &pw, Duration::from_secs(12));
        pw.zeroize();
        res.map(|_| ())
    }

    pub fn unlock(&mut self, password: &str) -> Result<()> {
        let mut pw = password.as_bytes().to_vec();
        // 8s per attempt (x2 automatic retry on UART glitch = 16s budget, while FW v1.1 unlocks in <1s
        // and wrong-password backoff is capped at 2.5s so AuthFailed never turns into a timeout).
        let res = self.send_and_recv(Command::Unlock, &pw, Duration::from_secs(8));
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

    pub fn write_file(&mut self, path: &str, mode: u32, mtime: u64, data: &[u8]) -> Result<u32> {
        let file_id = self.write_begin(path, mode, mtime)?;
        for (idx, chunk) in data.chunks(CHUNK_SIZE).enumerate() {
            if let Err(e) = self.write_chunk(file_id, idx as u32, chunk) {
                let _ = self.write_abort(file_id);
                return Err(e);
            }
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
            self.send_and_recv(Command::OtaChunk, &req, Duration::from_secs(6))?;
            offset += chunk.len();
            on_progress(offset, firmware.len());
        }

        self.send_and_recv(Command::OtaEnd, &[], Duration::from_secs(10))?;
        Ok(())
    }
}
