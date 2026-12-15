use crate::error::{Result, VaultError};
use crate::protocol::{
    crc32_frame, encode_frame, parse_index_plain, status_to_error, Command, DeviceInfo,
    DeviceStatus, VaultEntry, VaultState, CHUNK_SIZE, DEFAULT_BAUD, MAX_PAYLOAD, SYNC_0, SYNC_1,
};
use serialport::SerialPort;
use std::io::{Read, Write};
use std::time::{Duration, Instant};
use zeroize::Zeroize;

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
}

impl VaultClient {
    pub fn open(port_name: &str) -> Result<Self> {
        let mut port = serialport::new(port_name, DEFAULT_BAUD)
            .timeout(Duration::from_millis(250))
            .open()?;

        // Avoid holding ESP32 in reset/bootloader mode via DTR/RTS
        let _ = port.write_data_terminal_ready(false);
        let _ = port.write_request_to_send(false);

        // Give board a brief moment if opening the port caused an auto-reset
        std::thread::sleep(Duration::from_millis(350));
        let _ = port.clear(serialport::ClearBuffer::All);

        let mut client = Self {
            port_name: port_name.to_string(),
            port,
            seq: 1,
        };

        // Try pinging up to 5 times in case ESP32 just reset on port open
        let mut last_err = VaultError::Timeout;
        for _ in 0..5 {
            match client.ping() {
                Ok(_) => return Ok(client),
                Err(e) => {
                    last_err = e;
                    std::thread::sleep(Duration::from_millis(300));
                    let _ = client.port.clear(serialport::ClearBuffer::Input);
                }
            }
        }
        Err(last_err)
    }

    /// Faster probe used during COM auto-discovery (skips non-ESP-Vault devices quickly).
    pub fn open_fast(port_name: &str) -> Result<(Self, DeviceInfo)> {
        let mut port = serialport::new(port_name, DEFAULT_BAUD)
            .timeout(Duration::from_millis(180))
            .open()?;

        let _ = port.write_data_terminal_ready(false);
        let _ = port.write_request_to_send(false);
        std::thread::sleep(Duration::from_millis(220));
        let _ = port.clear(serialport::ClearBuffer::All);

        let mut client = Self {
            port_name: port_name.to_string(),
            port,
            seq: 1,
        };

        let mut last_err = VaultError::Timeout;
        for _ in 0..3 {
            match client.ping() {
                Ok(info) => return Ok((client, info)),
                Err(e) => {
                    last_err = e;
                    std::thread::sleep(Duration::from_millis(220));
                    let _ = client.port.clear(serialport::ClearBuffer::Input);
                }
            }
        }
        Err(last_err)
    }

    pub fn port_name(&self) -> &str {
        &self.port_name
    }

    fn next_seq(&mut self) -> u8 {
        self.seq = self.seq.wrapping_add(1);
        if self.seq == 0 {
            self.seq = 1;
        }
        self.seq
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

    fn send_and_recv(
        &mut self,
        cmd: Command,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        // Discard any stale noise left in the serial RX buffer before sending a new frame
        let _ = self.port.clear(serialport::ClearBuffer::Input);

        let seq = self.next_seq();
        let frame = encode_frame(cmd, seq, payload)?;
        self.port.write_all(&frame)?;
        self.port.flush()?;

        let deadline = Instant::now() + timeout;

        // Scan for SYNC_0, SYNC_1 (handles consecutive 0xAA bytes and ignores false syncs)
        let mut b = [0u8; 1];
        let mut have_sync0 = false;
        loop {
            if !have_sync0 {
                self.read_exact_timeout(&mut b, deadline)?;
                if b[0] != SYNC_0 {
                    continue;
                }
            }
            have_sync0 = false;

            self.read_exact_timeout(&mut b, deadline)?;
            if b[0] == SYNC_0 {
                have_sync0 = true;
                continue;
            }
            if b[0] != SYNC_1 {
                continue;
            }

            let mut hdr = [0u8; 4];
            self.read_exact_timeout(&mut hdr, deadline)?;
            let status = hdr[0];
            let rx_seq = hdr[1];
            let len = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;
            if len > MAX_PAYLOAD {
                // Likely a false 0xAA 0x55 sync in line noise; keep scanning until deadline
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
                // Stale frame from previous timed-out request; keep waiting
                continue;
            }

            status_to_error(status)?;
            return Ok(resp_payload);
        }
    }

    pub fn ping(&mut self) -> Result<DeviceInfo> {
        let p = self.send_and_recv(Command::Ping, &[], Duration::from_millis(800))?;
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

    pub fn get_status(&mut self) -> Result<DeviceStatus> {
        let p = self.send_and_recv(Command::GetStatus, &[], Duration::from_secs(4))?;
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
        })
    }

    pub fn init_vault(&mut self, password: &str) -> Result<()> {
        let mut pw = password.as_bytes().to_vec();
        // PBKDF2 takes ~1-2s on ESP32
        let res = self.send_and_recv(Command::InitVault, &pw, Duration::from_secs(12));
        pw.zeroize();
        res.map(|_| ())
    }

    pub fn unlock(&mut self, password: &str) -> Result<()> {
        let mut pw = password.as_bytes().to_vec();
        let res = self.send_and_recv(Command::Unlock, &pw, Duration::from_secs(15));
        pw.zeroize();
        res.map(|_| ())
    }

    pub fn lock(&mut self) -> Result<()> {
        self.send_and_recv(Command::Lock, &[], Duration::from_secs(3))?;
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
        self.send_and_recv(Command::FormatSd, &payload, Duration::from_secs(60))?;
        Ok(())
    }

    pub fn list_index(&mut self) -> Result<Vec<VaultEntry>> {
        let mut raw = Vec::new();
        let mut offset = 0u32;
        loop {
            let p = self.send_and_recv(
                Command::ListIndex,
                &offset.to_le_bytes(),
                Duration::from_secs(5),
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

    pub fn read_file(&mut self, file_id: u32) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        let mut chunk_idx = 0u32;
        loop {
            let mut req = [0u8; 8];
            req[0..4].copy_from_slice(&file_id.to_le_bytes());
            req[4..8].copy_from_slice(&chunk_idx.to_le_bytes());
            let p = self.send_and_recv(Command::ReadChunk, &req, Duration::from_secs(5))?;
            if p.len() < 5 {
                return Err(VaultError::MalformedResponse("Short READ_CHUNK".into()));
            }
            let total_size = u32::from_le_bytes(p[0..4].try_into().unwrap()) as usize;
            let is_last = p[4];
            if data.capacity() < total_size {
                data.reserve(total_size - data.len());
            }
            data.extend_from_slice(&p[5..]);
            if is_last != 0 {
                break;
            }
            chunk_idx += 1;
        }
        Ok(data)
    }

    pub fn write_file(&mut self, path: &str, mode: u32, mtime: u64, data: &[u8]) -> Result<u32> {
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
        let file_id = u32::from_le_bytes(resp[0..4].try_into().unwrap());

        for (idx, chunk) in data.chunks(CHUNK_SIZE).enumerate() {
            let mut req = Vec::with_capacity(8 + chunk.len());
            req.extend_from_slice(&file_id.to_le_bytes());
            req.extend_from_slice(&(idx as u32).to_le_bytes());
            req.extend_from_slice(chunk);
            self.send_and_recv(Command::WriteChunk, &req, Duration::from_secs(5))?;
        }

        let mut end_req = [0u8; 8];
        end_req[0..4].copy_from_slice(&file_id.to_le_bytes());
        end_req[4..8].copy_from_slice(&(data.len() as u32).to_le_bytes());
        self.send_and_recv(Command::WriteEnd, &end_req, Duration::from_secs(5))?;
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
}
