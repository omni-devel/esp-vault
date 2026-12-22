#include <Arduino.h>
#include <Update.h>
#include <esp32-hal-bt.h>
#include <esp32-hal-cpu.h>
#include <esp_bt.h>
#include <soc/rtc_cntl_reg.h>
#include <soc/soc.h>
#include "board_log.h"
#include "button.h"
#include "crypto.h"
#include "display.h"
#include "led.h"
#include "protocol.h"
#include "storage.h"

static VaultStorage vault;
alignas(4) static proto::Frame rx_frame;
alignas(4) static uint8_t tx_buf[proto::MAX_PAYLOAD];

static const char* FW_VERSION = "2.4.2";
static const char* BOARD_NAME = "ESP32-CAM-AI-Thinker";

static constexpr uint32_t BOOT_BAUD = 921600;
static constexpr uint32_t BAUD_TRIAL_TIMEOUT_MS = 1500;
static bool is_supported_baud(uint32_t b) {
    return b == 921600 || b == 1500000 || b == 2000000 ||
           b == 3000000 || b == 4000000 || b == 5000000;
}
static uint32_t uart_baud = BOOT_BAUD;
static bool baud_trial_active = false;
static uint32_t baud_trial_started_ms = 0;

// CMD_WRITE_CHUNK is ACKed before encryption/SD flush so host TX of the next chunk
// overlaps device work (host UART TX is the bottleneck). Commit runs right after the
// ACK is queued and before the next request is read.
static bool pending_write_commit = false;
static uint32_t pending_write_fid = 0;
static uint32_t pending_write_cidx = 0;
static uint16_t pending_write_len = 0;
static bool skip_rx_zeroize = false;

// Native brick-proof USB Serial OTA state (strictly gated by physical 5s button hold!)
static bool flash_mode_active = false;
static bool ota_in_progress = false;
static uint32_t ota_total_size = 0;
static uint32_t ota_expected_crc = 0;
static uint32_t ota_written = 0;
static uint32_t ota_running_crc = 0xFFFFFFFFUL;

static void enter_flash_mode() {
    BoardLog::log("FLASH", "entering USB Serial OTA mode");
    vault.unmount_sd();
    flash_mode_active = true;
    ota_in_progress = false;
    ota_written = 0;
    StatusLed::set_flash_mode_active(true);
    Display::set_flash_mode(true);
}

static constexpr uint32_t HOST_LINK_TIMEOUT_MS = 10000;
static bool host_connected = false;
static uint32_t last_host_frame_ms = 0;

static void handle_frame(const proto::Frame& f) {
    last_host_frame_ms = millis();
    skip_rx_zeroize = false;
    const bool quiet_led = (f.cmd == proto::CMD_PING || f.cmd == proto::CMD_GET_STATUS) &&
                           f.len >= 1 && f.payload[0] == 1;
    proto::set_led_quiet(quiet_led);
    // Any valid frame received after a baud switch confirms the new rate.
    baud_trial_active = false;
    if (!host_connected) {
        host_connected = true;
        StatusLed::set_host_state(HostLinkState::Connected);
        if (!vault.is_io_active()) {
            BoardLog::log("HOST", "link connected");
        }
    }

    uint16_t tx_used = 0;

    switch (f.cmd) {
        case proto::CMD_PING: {
            size_t o = 0;
            tx_buf[o++] = proto::PROTOCOL_VERSION;
            uint8_t flen = static_cast<uint8_t>(strlen(FW_VERSION));
            tx_buf[o++] = flen;
            memcpy(tx_buf + o, FW_VERSION, flen); o += flen;
            uint8_t blen = static_cast<uint8_t>(strlen(BOARD_NAME));
            tx_buf[o++] = blen;
            memcpy(tx_buf + o, BOARD_NAME, blen); o += blen;
            uint32_t caps = proto::CAP_FAST_BAUD | proto::CAP_BATCH_READ | proto::CAP_MULTI_WRITE | proto::CAP_READ_RANGE | proto::CAP_REWRITE | proto::CAP_REWRITE_STEP | proto::CAP_DISPLAY;
            proto::write_u32_le(tx_buf + o, caps); o += 4;
            tx_used = static_cast<uint16_t>(o);
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_SET_BAUD: {
            if (f.len != 4) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t new_baud = proto::read_u32_le(f.payload);
            if (!is_supported_baud(new_baud)) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            proto::send_response(proto::STATUS_OK, f.seq);
            if (new_baud != uart_baud) {
                // Drain the old-baud ACK physically before changing the UART clock.
                Serial.flush();
                delay(2);
                Serial.updateBaudRate(new_baud);
                uart_baud = new_baud;
                baud_trial_active = (new_baud != BOOT_BAUD);
                baud_trial_started_ms = millis();
            }
            break;
        }

        case proto::CMD_GET_STATUS: {
            StorageStatus st = vault.get_status();
            size_t o = 0;
            tx_buf[o++] = st.sd_present ? 1 : 0;
            tx_buf[o++] = static_cast<uint8_t>(st.state);
            proto::write_u64_le(tx_buf + o, st.sd_total_bytes); o += 8;
            proto::write_u64_le(tx_buf + o, st.sd_used_bytes); o += 8;
            proto::write_u32_le(tx_buf + o, st.failed_attempts); o += 4;
            proto::write_u32_le(tx_buf + o, st.file_count); o += 4;
            tx_buf[o++] = st.lock_reason;
            tx_buf[o++] = st.reset_reason;
            tx_used = static_cast<uint16_t>(o);
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_SET_TIME: {
            if (f.len != 8) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint64_t now_unix = proto::read_u64_le(f.payload);
            BoardLog::set_unix_time(now_unix);
            BoardLog::prune();
            proto::send_response(proto::STATUS_OK, f.seq);
            break;
        }

        case proto::CMD_GET_LOGS: {
            uint32_t offset = (f.len >= 4) ? proto::read_u32_le(f.payload) : 0;
            uint32_t total = 0;
            uint8_t more = 0;
            uint16_t slice_len = 0;
            if (!BoardLog::read_slice(offset, tx_buf + 5, proto::MAX_PAYLOAD - 5, slice_len, total, more)) {
                proto::send_response(proto::STATUS_ERR_NO_SD, f.seq);
                break;
            }
            proto::write_u32_le(tx_buf, total);
            tx_buf[4] = more;
            tx_used = static_cast<uint16_t>(5 + slice_len);
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_CLEAR_LOGS: {
            if (!BoardLog::clear()) {
                proto::send_response(proto::STATUS_ERR_NO_SD, f.seq);
                break;
            }
            proto::send_response(proto::STATUS_OK, f.seq);
            break;
        }

        case proto::CMD_INIT_VAULT: {
            proto::Status st = vault.init_vault(f.payload, f.len);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_UNLOCK: {
            proto::Status st = vault.unlock(f.payload, f.len);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_LOCK: {
            proto::Status st = vault.lock(LOCK_REASON_HOST_CMD);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_CHANGE_PASSWORD: {
            if (f.len < 4) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t old_len = proto::read_u16_le(f.payload);
            if (2 + old_len + 2 > f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            const uint8_t* old_pw = f.payload + 2;
            uint16_t new_len = proto::read_u16_le(f.payload + 2 + old_len);
            if (2 + old_len + 2 + new_len != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            const uint8_t* new_pw = f.payload + 2 + old_len + 2;
            proto::Status st = vault.change_password(old_pw, old_len, new_pw, new_len);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_FORMAT_SD: {
            if (f.len != 8 || memcmp(f.payload, "FORMAT!", 7) != 0) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            bool regen_pepper = (f.payload[7] != 0);
            proto::Status st = vault.format_sd(regen_pepper);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_LIST_INDEX: {
            uint32_t offset = (f.len >= 4) ? proto::read_u32_le(f.payload) : 0;
            uint32_t total = 0;
            uint8_t more = 0;
            uint16_t slice_len = 0;
            proto::Status st = vault.serialize_index_slice(
                offset, tx_buf + 5, proto::MAX_PAYLOAD - 5, slice_len, total, more
            );
            if (st != proto::STATUS_OK) {
                proto::send_response(st, f.seq);
                break;
            }
            proto::write_u32_le(tx_buf, total);
            tx_buf[4] = more;
            tx_used = static_cast<uint16_t>(5 + slice_len);
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_READ_CHUNK: {
            if (f.len != 8) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            uint32_t cidx = proto::read_u32_le(f.payload + 4);
            uint32_t total_size = 0;
            uint8_t is_last = 0;
            uint16_t data_len = 0;
            proto::Status st = vault.read_chunk(fid, cidx, tx_buf + 5, data_len, total_size, is_last);
            if (st != proto::STATUS_OK) {
                proto::send_response(st, f.seq);
                break;
            }
            proto::write_u32_le(tx_buf, total_size);
            tx_buf[4] = is_last;
            tx_used = static_cast<uint16_t>(5 + data_len);
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_READ_CHUNKS: {
            if (f.len != 10) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            uint32_t start_chunk = proto::read_u32_le(f.payload + 4);
            uint16_t count = proto::read_u16_le(f.payload + 8);
            if (count == 0 || count > proto::READ_BATCH_CHUNKS) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            // Stream each chunk response frame directly into the UART TX ring as soon as
            // it is decrypted, so SD+crypto overlap with UART transmission (no per-chunk RTT).
            for (uint16_t i = 0; i < count; ++i) {
                uint32_t total_size = 0;
                uint8_t is_last = 0;
                uint16_t data_len = 0;
                proto::Status st = vault.read_chunk(
                    fid, start_chunk + i, tx_buf + 5, data_len, total_size, is_last
                );
                if (st != proto::STATUS_OK) {
                    proto::send_response(st, f.seq);
                    tx_used = 0;
                    break;
                }
                proto::write_u32_le(tx_buf, total_size);
                tx_buf[4] = is_last;
                tx_used = static_cast<uint16_t>(5 + data_len);
                proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
                // send_response copies into the TX ring synchronously; wipe plaintext now
                // so later (possibly shorter) frames cannot leave stale bytes in tx_buf.
                crypto::zeroize(tx_buf, tx_used);
                tx_used = 0;
                if (is_last) break;
            }
            break;
        }

        case proto::CMD_READ_RANGE: {
            if (f.len != 12) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            uint32_t cidx = proto::read_u32_le(f.payload + 4);
            uint16_t off = proto::read_u16_le(f.payload + 8);
            uint16_t req_len = proto::read_u16_le(f.payload + 10);
            if (req_len == 0 || off >= proto::CHUNK_SIZE ||
                static_cast<uint32_t>(off) + req_len > proto::CHUNK_SIZE) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t total_size = 0;
            uint8_t is_last = 0;
            uint16_t data_len = 0;
            proto::Status st = vault.read_chunk(fid, cidx, tx_buf + 5, data_len, total_size, is_last);
            if (st != proto::STATUS_OK) {
                proto::send_response(st, f.seq);
                break;
            }
            uint16_t slice_len = 0;
            if (off < data_len) {
                uint16_t avail = data_len - off;
                slice_len = (req_len < avail) ? req_len : avail;
                memmove(tx_buf + 5, tx_buf + 5 + off, slice_len);
            }
            if (slice_len < data_len) {
                crypto::zeroize(tx_buf + 5 + slice_len, data_len - slice_len);
            }
            proto::write_u32_le(tx_buf, total_size);
            tx_buf[4] = is_last;
            tx_used = static_cast<uint16_t>(5 + slice_len);
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_WRITE_BEGIN: {
            if (f.len < 14) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t plen = proto::read_u16_le(f.payload);
            if (2 + plen + 12 != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            std::string path(reinterpret_cast<const char*>(f.payload + 2), plen);
            uint32_t mode = proto::read_u32_le(f.payload + 2 + plen);
            uint64_t mtime = proto::read_u64_le(f.payload + 2 + plen + 4);
            uint32_t fid = 0;
            proto::Status st = vault.write_begin(path, mode, mtime, fid);
            if (st != proto::STATUS_OK) {
                proto::send_response(st, f.seq);
                break;
            }
            proto::write_u32_le(tx_buf, fid);
            tx_used = 4;
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_WRITE_CHUNK: {
            if (f.len < 8) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            uint32_t cidx = proto::read_u32_le(f.payload + 4);
            uint16_t clen = static_cast<uint16_t>(f.len - 8);
            bool needs_commit = false;
            proto::Status st = vault.write_chunk_prepare(fid, cidx, clen, needs_commit);
            proto::send_response(st, f.seq);
            if (st == proto::STATUS_OK && needs_commit) {
                pending_write_commit = true;
                pending_write_fid = fid;
                pending_write_cidx = cidx;
                pending_write_len = clen;
                skip_rx_zeroize = true;
            }
            break;
        }

        case proto::CMD_WRITE_END: {
            if (f.len != 8) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            uint32_t total_size = proto::read_u32_le(f.payload + 4);
            proto::Status st = vault.write_end(fid, total_size);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_WRITE_ABORT: {
            if (f.len != 4) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            proto::Status st = vault.write_abort(fid);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_MKDIR: {
            if (f.len < 14) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t plen = proto::read_u16_le(f.payload);
            if (2 + plen + 12 != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            std::string path(reinterpret_cast<const char*>(f.payload + 2), plen);
            uint32_t mode = proto::read_u32_le(f.payload + 2 + plen);
            uint64_t mtime = proto::read_u64_le(f.payload + 2 + plen + 4);
            proto::Status st = vault.mkdir_entry(path, mode, mtime);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_DELETE: {
            if (f.len < 2) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t plen = proto::read_u16_le(f.payload);
            if (2 + plen != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            std::string path(reinterpret_cast<const char*>(f.payload + 2), plen);
            proto::Status st = vault.delete_entry(path);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_RENAME: {
            if (f.len < 4) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t olen = proto::read_u16_le(f.payload);
            if (2 + olen + 2 > f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t nlen = proto::read_u16_le(f.payload + 2 + olen);
            if (2 + olen + 2 + nlen != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            std::string old_p(reinterpret_cast<const char*>(f.payload + 2), olen);
            std::string new_p(reinterpret_cast<const char*>(f.payload + 2 + olen + 2), nlen);
            proto::Status st = vault.rename_entry(old_p, new_p);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_SETATTR: {
            if (f.len < 14) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t plen = proto::read_u16_le(f.payload);
            if (2 + plen + 12 != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            std::string path(reinterpret_cast<const char*>(f.payload + 2), plen);
            uint32_t mode = proto::read_u32_le(f.payload + 2 + plen);
            uint64_t mtime = proto::read_u64_le(f.payload + 2 + plen + 4);
            proto::Status st = vault.setattr_entry(path, mode, mtime);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_CREATE_VOLUME: {
            if (f.len < 2) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t llen = proto::read_u16_le(f.payload);
            if (2 + llen != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            std::string label(reinterpret_cast<const char*>(f.payload + 2), llen);
            std::string vol_id;
            proto::Status st = vault.create_volume(label, vol_id);
            if (st != proto::STATUS_OK) {
                proto::send_response(st, f.seq);
                break;
            }
            uint16_t ilen = static_cast<uint16_t>(vol_id.size());
            proto::write_u16_le(tx_buf, ilen);
            memcpy(tx_buf + 2, vol_id.data(), ilen);
            tx_used = static_cast<uint16_t>(2 + ilen);
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_RENAME_VOLUME: {
            if (f.len < 4) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t ilen = proto::read_u16_le(f.payload);
            if (2 + ilen + 2 > f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t llen = proto::read_u16_le(f.payload + 2 + ilen);
            if (2 + ilen + 2 + llen != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            std::string vol_id(reinterpret_cast<const char*>(f.payload + 2), ilen);
            std::string new_label(reinterpret_cast<const char*>(f.payload + 2 + ilen + 2), llen);
            proto::Status st = vault.rename_volume(vol_id, new_label);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_DELETE_VOLUME: {
            if (f.len < 2) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t ilen = proto::read_u16_le(f.payload);
            if (2 + ilen != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            std::string vol_id(reinterpret_cast<const char*>(f.payload + 2), ilen);
            proto::Status st = vault.delete_volume(vol_id);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_REWRITE_BEGIN: {
            if (f.len != 20) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            uint32_t new_size = proto::read_u32_le(f.payload + 4);
            uint32_t mode = proto::read_u32_le(f.payload + 8);
            uint64_t mtime = proto::read_u64_le(f.payload + 12);
            proto::Status st = vault.rewrite_begin(fid, new_size, mode, mtime);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_REWRITE_CHUNK: {
            if (f.len < 8) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            uint32_t cidx = proto::read_u32_le(f.payload + 4);
            uint16_t dlen = static_cast<uint16_t>(f.len - 8);
            proto::Status st = vault.rewrite_chunk(fid, cidx, f.payload + 8, dlen);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_REWRITE_PATCH: {
            if (f.len < 13) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            uint32_t cidx = proto::read_u32_le(f.payload + 4);
            uint16_t off = proto::read_u16_le(f.payload + 8);
            uint16_t dlen = proto::read_u16_le(f.payload + 10);
            uint8_t flags = f.payload[12];
            if (static_cast<uint32_t>(13) + dlen != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            proto::Status st = vault.rewrite_patch(fid, cidx, off, f.payload + 13, dlen,
                                                    (flags & 1u) != 0);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_REWRITE_COPY: {
            if (f.len != 6) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            uint16_t max_chunks = proto::read_u16_le(f.payload + 4);
            uint32_t next_chunk = 0;
            proto::Status st = vault.rewrite_copy(fid, max_chunks, next_chunk);
            if (st != proto::STATUS_OK) {
                proto::send_response(st, f.seq);
                break;
            }
            proto::write_u32_le(tx_buf, next_chunk);
            tx_used = 4;
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_REWRITE_END_STEP: {
            if (f.len != 6) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            uint16_t max_chunks = proto::read_u16_le(f.payload + 4);
            bool done = false;
            uint32_t next_chunk = 0;
            proto::Status st = vault.rewrite_end_step(fid, max_chunks, done, next_chunk);
            if (st != proto::STATUS_OK) {
                proto::send_response(st, f.seq);
                break;
            }
            tx_buf[0] = done ? 1 : 0;
            proto::write_u32_le(tx_buf + 1, next_chunk);
            tx_used = 5;
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_REWRITE_END: {
            if (f.len != 4) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            proto::Status st = vault.rewrite_end(fid);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_REWRITE_ABORT: {
            if (f.len != 4) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            proto::Status st = vault.rewrite_abort(fid);
            proto::send_response(st, f.seq);
            break;
        }

        case proto::CMD_OTA_BEGIN: {
            if (!flash_mode_active) {
                proto::send_response(proto::STATUS_ERR_LOCKED, f.seq);
                break;
            }
            if (f.len != 8) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            if (ota_in_progress) {
                Update.abort();
                ota_in_progress = false;
            }
            ota_total_size = proto::read_u32_le(f.payload);
            ota_expected_crc = proto::read_u32_le(f.payload + 4);
            ota_written = 0;
            ota_running_crc = 0xFFFFFFFFUL;
            if (ota_total_size == 0 || !Update.begin(ota_total_size, U_FLASH)) {
                proto::send_response(proto::STATUS_ERR_IO, f.seq);
                break;
            }
            ota_in_progress = true;
            Display::set_ota_progress(0, ota_total_size);
            proto::send_response(proto::STATUS_OK, f.seq);
            break;
        }

        case proto::CMD_OTA_CHUNK: {
            if (!flash_mode_active || !ota_in_progress) {
                proto::send_response(proto::STATUS_ERR_LOCKED, f.seq);
                break;
            }
            if (f.len < 4) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t offset = proto::read_u32_le(f.payload);
            uint16_t dlen = static_cast<uint16_t>(f.len - 4);
            // Idempotent ACK handling if host retransmitted the previous chunk
            if (offset + dlen <= ota_written) {
                proto::send_response(proto::STATUS_OK, f.seq);
                break;
            }
            if (offset != ota_written || ota_written + dlen > ota_total_size) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            StatusLed::activity(60);
            size_t w = Update.write(const_cast<uint8_t*>(f.payload + 4), dlen);
            if (w != dlen) {
                Update.abort();
                ota_in_progress = false;
                proto::send_response(proto::STATUS_ERR_IO, f.seq);
                break;
            }
            ota_running_crc = proto::crc32_step(ota_running_crc, f.payload + 4, dlen);
            ota_written += dlen;
            Display::set_ota_progress(ota_written, ota_total_size);
            proto::send_response(proto::STATUS_OK, f.seq);
            break;
        }

        case proto::CMD_OTA_END: {
            if (!flash_mode_active || !ota_in_progress) {
                proto::send_response(proto::STATUS_ERR_LOCKED, f.seq);
                break;
            }
            uint32_t final_crc = ~ota_running_crc;
            if (ota_written != ota_total_size || final_crc != ota_expected_crc) {
                Update.abort();
                ota_in_progress = false;
                proto::send_response(proto::STATUS_ERR_CRC, f.seq);
                break;
            }
            if (!Update.end(true)) {
                ota_in_progress = false;
                proto::send_response(proto::STATUS_ERR_IO, f.seq);
                break;
            }
            ota_in_progress = false;
            proto::send_response(proto::STATUS_OK, f.seq);
            Serial.flush();
            delay(150);
            esp_restart();
            break;
        }

        case proto::CMD_DISPLAY_GET_CONFIG: {
            tx_used = Display::cmd_get_config(tx_buf, proto::MAX_PAYLOAD);
            if (tx_used == 0) {
                proto::send_response(proto::STATUS_ERR_IO, f.seq);
                break;
            }
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_DISPLAY_APPLY: {
            if (f.len < 1 + DISPLAY_CFG_SIZE) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            bool persist = f.payload[0] != 0;
            bool ok = Display::cmd_apply_config(f.payload + 1, static_cast<uint16_t>(f.len - 1), persist);
            proto::send_response(ok ? proto::STATUS_OK : proto::STATUS_ERR_INVALID_ARGS, f.seq);
            break;
        }

        case proto::CMD_DISPLAY_PREVIEW: {
            tx_used = Display::cmd_preview(tx_buf, proto::MAX_PAYLOAD);
            if (tx_used == 0) {
                proto::send_response(proto::STATUS_ERR_IO, f.seq);
                break;
            }
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_GALLERY_LIST: {
            tx_used = Display::cmd_gallery_list(tx_buf, proto::MAX_PAYLOAD);
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, tx_used);
            break;
        }

        case proto::CMD_GALLERY_BEGIN: {
            if (f.len < 6) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t nlen = proto::read_u16_le(f.payload);
            if (static_cast<uint32_t>(2) + nlen + 4 != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t total = proto::read_u32_le(f.payload + 2 + nlen);
            bool ok = Display::cmd_gallery_begin(f.payload + 2, nlen, total);
            proto::send_response(ok ? proto::STATUS_OK : proto::STATUS_ERR_IO, f.seq);
            break;
        }

        case proto::CMD_GALLERY_CHUNK: {
            if (f.len < 5) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t off = proto::read_u32_le(f.payload);
            bool ok = Display::cmd_gallery_chunk(off, f.payload + 4, static_cast<uint16_t>(f.len - 4));
            proto::send_response(ok ? proto::STATUS_OK : proto::STATUS_ERR_IO, f.seq);
            break;
        }

        case proto::CMD_GALLERY_END: {
            if (f.len != 4) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t crc = proto::read_u32_le(f.payload);
            bool ok = Display::cmd_gallery_end(crc);
            proto::send_response(ok ? proto::STATUS_OK : proto::STATUS_ERR_CRC, f.seq);
            break;
        }

        case proto::CMD_GALLERY_DELETE: {
            if (f.len < 2) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint16_t nlen = proto::read_u16_le(f.payload);
            if (static_cast<uint32_t>(2) + nlen != f.len) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            bool ok = Display::cmd_gallery_delete(f.payload + 2, nlen);
            proto::send_response(ok ? proto::STATUS_OK : proto::STATUS_ERR_NOT_FOUND, f.seq);
            break;
        }

        default:
            proto::send_response(proto::STATUS_ERR_UNKNOWN_CMD, f.seq);
            break;
    }

    // Zeroize only the bytes actually touched instead of wiping 16.8 KB on every PING.
    // A deferred WRITE_CHUNK commit still needs its plaintext until the loop commits it.
    if (!skip_rx_zeroize && f.len > 0) {
        crypto::zeroize(rx_frame.payload, f.len);
    }
    if (tx_used > 0) {
        crypto::zeroize(tx_buf, tx_used);
    }
    proto::set_led_quiet(false);
}

void setup() {
    // Disable ESP32-CAM's overly sensitive brownout detector so USB plug-in inrush
    // (especially through NodeMCU v3 VU diode) never halts cold boot.
    WRITE_PERI_REG(RTC_CNTL_BROWN_OUT_REG, 0);

    setCpuFrequencyMhz(240);
    // NOTE: On ESP32, `btStop()` alone is a no-op when BT is idle because `btInUse()`
    // returns true in Arduino-ESP32, leaving ~64 KB of contiguous DMA-capable internal
    // DRAM reserved for BTDM forever! Explicitly release all BTDM controller memory to
    // the heap so large vault indexes + SDMMC DMA never hit ESP_ERR_NO_MEM (257).
    btStop();
#ifdef CONFIG_BT_ENABLED
    esp_bt_controller_mem_release(ESP_BT_MODE_BTDM);
#endif

    StatusLed::init();
    LockButton::init();
    // Protocol is strictly 1-frame-in-flight (max frame = 8410 B); right-sizing RX/TX
    // ring buffers saves ~14 KB of internal DRAM without reducing 1.5 Mbaud throughput.
    Serial.setRxBufferSize(10240);
    Serial.setTxBufferSize(8448);
    // Boot at the universally supported rate; host negotiates 1.5 Mbaud via CMD_SET_BAUD.
    Serial.begin(BOOT_BAUD);

    // Give power rail & microSD card ~150ms to finish power-on reset on cold USB plug-in
    delay(150);
    if (!vault.init_sd()) {
        delay(250);
        vault.init_sd();
    }
    BoardLog::logf(
        "BOOT",
        "fw=%s reset=%d heap=%lu",
        FW_VERSION,
        static_cast<int>(esp_reset_reason()),
        static_cast<unsigned long>(ESP.getFreeHeap())
    );
    StatusLed::blink(2, 40, 50); // Non-blocking!
    Display::init();
}

void loop() {
    StatusLed::tick();
    Display::tick(vault.is_io_active());

    // Periodic status feed for the OLED dashboard + menu
    static uint32_t last_disp_status_ms = 0;
    static bool disp_status_inited = false;
    uint32_t loop_now = millis();
    if (!disp_status_inited || (loop_now - last_disp_status_ms) >= 1000) {
        last_disp_status_ms = loop_now;
        disp_status_inited = true;
        if (!flash_mode_active) {
            StorageStatus dst = vault.get_status();
            Display::update_storage(dst.sd_present, dst.sd_total_bytes, dst.sd_used_bytes,
                                    static_cast<uint8_t>(dst.state), host_connected);
        } else {
            Display::update_storage(false, 0, 0,
                                    static_cast<uint8_t>(proto::STATE_NO_SD), host_connected);
        }
    }

    static bool hold_consumed_by_ui = false;
    const bool ui_fast_click = !flash_mode_active && Display::captures_rapid_clicks();
    switch (LockButton::poll(ui_fast_click)) {
        case ButtonEvent::SingleClick: {
            hold_consumed_by_ui = false;
            if (flash_mode_active && !ota_in_progress) {
                // Short click exits accidental Flash Mode and reboots cleanly
                esp_restart();
            } else {
                Display::Action act = Display::on_single_click();
                if (act == Display::Action::LockVault) {
                    if (vault.is_unlocked()) vault.lock(LOCK_REASON_HW_BUTTON);
                } else if (act == Display::Action::EnterFlashMode) {
                    enter_flash_mode();
                }
            }
            break;
        }
        case ButtonEvent::DoubleClick:
            hold_consumed_by_ui = false;
            if (!flash_mode_active && !Display::captures_rapid_clicks()) {
                Display::on_double_click(vault.is_unlocked());
            }
            break;
        case ButtonEvent::TripleClick:
            hold_consumed_by_ui = false;
            if (!flash_mode_active && !Display::captures_rapid_clicks()) {
                // 3 quick presses lock the storage (wipes DEK, arms host gatekeepers).
                bool was_unlocked = vault.is_unlocked();
                if (was_unlocked) {
                    vault.lock(LOCK_REASON_HW_BUTTON);
                } else {
                    StatusLed::blink(1, 50, 0);
                }
                Display::on_triple_click_lock(was_unlocked);
            }
            break;
        case ButtonEvent::HoldProgress:
            if (!flash_mode_active) {
                if (Display::menu_active() || Display::gallery_active()) {
                    // ~0.85 s hold in menu/value-bar activates item or navigates back;
                    // in screensaver it simply wakes back to the main dashboard.
                    hold_consumed_by_ui = true;
                    Display::Action act = Display::on_hold_1s();
                    if (act == Display::Action::LockVault) {
                        if (vault.is_unlocked()) vault.lock(LOCK_REASON_HW_BUTTON);
                        Display::on_triple_click_lock(true);
                    } else if (act == Display::Action::EnterFlashMode) {
                        enter_flash_mode();
                    }
                } else {
                    // Legacy 5 s hold fallback toward Flash Mode (Dashboard / headless only)
                    StatusLed::set_flash_countdown(true);
                }
            }
            break;
        case ButtonEvent::ReleasedEarly:
            if (!flash_mode_active) {
                if (hold_consumed_by_ui) {
                    hold_consumed_by_ui = false;
                    Display::on_release_early();
                } else {
                    StatusLed::set_flash_countdown(false);
                }
            }
            break;
        case ButtonEvent::LongHoldFlash:
            if (!flash_mode_active) {
                StatusLed::set_flash_countdown(false);
                if (hold_consumed_by_ui) {
                    hold_consumed_by_ui = false;
                } else {
                    enter_flash_mode();
                }
            }
            break;
        case ButtonEvent::None:
            break;
    }
    if (host_connected && (millis() - last_host_frame_ms > HOST_LINK_TIMEOUT_MS)) {
        host_connected = false;
        StatusLed::set_host_state(HostLinkState::Disconnected);
        if (!vault.is_io_active()) {
            BoardLog::log("HOST", "link timeout");
        }
    }
    if (baud_trial_active && (millis() - baud_trial_started_ms > BAUD_TRIAL_TIMEOUT_MS)) {
        baud_trial_active = false;
        Serial.flush();
        delay(2);
        Serial.updateBaudRate(BOOT_BAUD);
        uart_baud = BOOT_BAUD;
    }
    BoardLog::tick(vault.is_io_active());
    static uint32_t last_wdt_yield_ms = 0;
    if (proto::read_frame(rx_frame, 350)) {
        handle_frame(rx_frame);
        if (pending_write_commit) {
            pending_write_commit = false;
            vault.write_chunk_commit(pending_write_fid, pending_write_cidx,
                                     rx_frame.payload + 8, pending_write_len);
            crypto::zeroize(rx_frame.payload, rx_frame.len);
        }
        // A long device-side operation must not look like a dead host link.
        last_host_frame_ms = millis();
        // Guarantee FreeRTOS IDLE1 gets CPU time periodically even under 100%
        // saturated parallel read+write traffic so the Task WDT never resets the board.
        if (last_host_frame_ms - last_wdt_yield_ms >= 200UL) {
            last_wdt_yield_ms = last_host_frame_ms;
            vTaskDelay(1);
        }
    } else if (Serial.available() == 0) {
        last_wdt_yield_ms = millis();
        vTaskDelay(1);
    }
}
