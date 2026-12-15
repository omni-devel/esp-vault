#include "protocol.h"

namespace proto {

static uint32_t crc32_update(uint32_t crc, const uint8_t* data, size_t len) {
    for (size_t i = 0; i < len; ++i) {
        crc ^= data[i];
        for (int b = 0; b < 8; ++b) {
            if (crc & 1) {
                crc = (crc >> 1) ^ 0xEDB88320UL;
            } else {
                crc >>= 1;
            }
        }
    }
    return crc;
}

uint32_t crc32_calc(const uint8_t* data, size_t len) {
    return ~crc32_update(0xFFFFFFFFUL, data, len);
}

uint32_t crc32_frame(uint8_t code, uint8_t seq, uint16_t len, const uint8_t* payload) {
    uint8_t hdr[4];
    hdr[0] = code;
    hdr[1] = seq;
    hdr[2] = len & 0xFF;
    hdr[3] = (len >> 8) & 0xFF;
    uint32_t crc = crc32_update(0xFFFFFFFFUL, hdr, 4);
    if (payload && len > 0) {
        crc = crc32_update(crc, payload, len);
    }
    return ~crc;
}

static bool read_exact(uint8_t* buf, size_t count, uint32_t timeout_ms) {
    size_t got = 0;
    uint32_t start = millis();
    while (got < count) {
        int avail = Serial.available();
        if (avail > 0) {
            size_t to_read = min(static_cast<size_t>(avail), count - got);
            size_t n = Serial.readBytes(buf + got, to_read);
            got += n;
            start = millis(); // reset inter-byte timeout on progress
        } else {
            if (millis() - start > timeout_ms) {
                return false;
            }
            delayMicroseconds(50);
        }
    }
    return true;
}

bool read_frame(Frame& out, uint32_t timeout_ms) {
    // Wait for SYNC_0, SYNC_1
    while (Serial.available() > 0) {
        int b0 = Serial.read();
        if (b0 != SYNC_0) {
            continue;
        }
        uint8_t b1 = 0;
        if (!read_exact(&b1, 1, 200)) {
            return false;
        }
        if (b1 != SYNC_1) {
            continue;
        }

        uint8_t hdr[4];
        if (!read_exact(hdr, 4, timeout_ms)) {
            return false;
        }
        out.cmd = hdr[0];
        out.seq = hdr[1];
        out.len = read_u16_le(hdr + 2);

        if (out.len > MAX_PAYLOAD) {
            send_response(STATUS_ERR_INVALID_ARGS, out.seq);
            return false;
        }

        if (out.len > 0) {
            if (!read_exact(out.payload, out.len, timeout_ms)) {
                return false;
            }
        }

        uint8_t crc_buf[4];
        if (!read_exact(crc_buf, 4, timeout_ms)) {
            return false;
        }
        uint32_t rx_crc = read_u32_le(crc_buf);
        uint32_t calc_crc = crc32_frame(out.cmd, out.seq, out.len, out.payload);
        if (rx_crc != calc_crc) {
            send_response(STATUS_ERR_CRC, out.seq);
            return false;
        }
        return true;
    }
    return false;
}

void send_response(uint8_t status, uint8_t seq, const uint8_t* payload, uint16_t len) {
    uint8_t hdr[6];
    hdr[0] = SYNC_0;
    hdr[1] = SYNC_1;
    hdr[2] = status;
    hdr[3] = seq;
    hdr[4] = len & 0xFF;
    hdr[5] = (len >> 8) & 0xFF;

    uint32_t crc = crc32_frame(status, seq, len, payload);
    uint8_t crc_buf[4];
    write_u32_le(crc_buf, crc);

    Serial.write(hdr, 6);
    if (payload && len > 0) {
        Serial.write(payload, len);
    }
    Serial.write(crc_buf, 4);
    Serial.flush();
}

} // namespace proto
