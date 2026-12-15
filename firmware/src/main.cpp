#include <Arduino.h>
#include "led.h"
#include "protocol.h"
#include "storage.h"

static VaultStorage vault;
static proto::Frame rx_frame;
static uint8_t tx_buf[proto::MAX_PAYLOAD];

static const char* FW_VERSION = "1.0.0";
static const char* BOARD_NAME = "ESP32-CAM-AI-Thinker";

static void handle_frame(const proto::Frame& f) {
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
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, static_cast<uint16_t>(o));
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
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, static_cast<uint16_t>(o));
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
            proto::Status st = vault.lock();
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
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, static_cast<uint16_t>(5 + slice_len));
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
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, static_cast<uint16_t>(5 + data_len));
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
            proto::send_response(proto::STATUS_OK, f.seq, tx_buf, 4);
            break;
        }

        case proto::CMD_WRITE_CHUNK: {
            if (f.len < 8) {
                proto::send_response(proto::STATUS_ERR_INVALID_ARGS, f.seq);
                break;
            }
            uint32_t fid = proto::read_u32_le(f.payload);
            uint32_t cidx = proto::read_u32_le(f.payload + 4);
            proto::Status st = vault.write_chunk(fid, cidx, f.payload + 8, f.len - 8);
            proto::send_response(st, f.seq);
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

        default:
            proto::send_response(proto::STATUS_ERR_UNKNOWN_CMD, f.seq);
            break;
    }

    crypto::zeroize(rx_frame.payload, sizeof(rx_frame.payload));
    crypto::zeroize(tx_buf, sizeof(tx_buf));
}

void setup() {
    StatusLed::init();
    Serial.setRxBufferSize(10240);
    Serial.setTxBufferSize(10240);
    Serial.begin(1500000);

    vault.init_sd();
    StatusLed::blink(2, 40, 60);
}

void loop() {
    StatusLed::tick();
    if (proto::read_frame(rx_frame, 2500)) {
        handle_frame(rx_frame);
    } else {
        delayMicroseconds(100);
    }
}
