#include "protocol.h"
#include "led.h"
#include "io_stats.h"

namespace proto {

// 256-entry IEEE 802.3 CRC-32 table in fast zero-wait-state internal SRAM (~12x faster than bit-by-bit loop).
static uint32_t crc32_table[256];
static bool crc32_table_ready = false;
static bool led_quiet = false;

void set_led_quiet(bool quiet) { led_quiet = quiet; }

// Quiet keepalive frames (CMD_GET_STATUS / CMD_PING with payload[0] == 1)
// must never make the WS2812 TX/RX indicators blink in idle.
static bool frame_is_led_quiet(uint8_t cmd, uint16_t len, const uint8_t* payload) {
    return (cmd == CMD_GET_STATUS || cmd == CMD_PING) && len >= 1 && payload[0] == 1;
}

void pulse_rx_frame(const uint8_t* payload, uint16_t len, uint8_t cmd) {
    if (frame_is_led_quiet(cmd, len, payload)) return;
    Ws2812Strip::pulse_rx(10UL + static_cast<uint32_t>(len));
}

static void ensure_crc32_table() {
    if (crc32_table_ready) return;
    for (uint32_t i = 0; i < 256; ++i) {
        uint32_t c = i;
        for (int b = 0; b < 8; ++b) {
            c = (c & 1U) ? ((c >> 1) ^ 0xEDB88320UL) : (c >> 1);
        }
        crc32_table[i] = c;
    }
    crc32_table_ready = true;
}

uint32_t crc32_step(uint32_t crc, const uint8_t* data, size_t len) {
    ensure_crc32_table();
    for (size_t i = 0; i < len; ++i) {
        crc = crc32_table[(crc ^ data[i]) & 0xFFU] ^ (crc >> 8);
    }
    return crc;
}

uint32_t crc32_calc(const uint8_t* data, size_t len) {
    return ~crc32_step(0xFFFFFFFFUL, data, len);
}

uint32_t crc32_frame(uint8_t code, uint8_t seq, uint16_t len, const uint8_t* payload) {
    uint8_t hdr[4];
    hdr[0] = code;
    hdr[1] = seq;
    hdr[2] = static_cast<uint8_t>(len & 0xFFU);
    hdr[3] = static_cast<uint8_t>((len >> 8) & 0xFFU);
    uint32_t crc = crc32_step(0xFFFFFFFFUL, hdr, 4);
    if (payload && len > 0) {
        crc = crc32_step(crc, payload, len);
    }
    return ~crc;
}

static bool read_exact(uint8_t* buf, size_t count, uint32_t inter_byte_timeout_ms) {
    size_t got = 0;
    uint32_t last_progress = millis();
    while (got < count) {
        int avail = Serial.available();
        if (avail > 0) {
            size_t to_read = min(static_cast<size_t>(avail), count - got);
            size_t n = Serial.readBytes(buf + got, to_read);
            got += n;
            if (n > 0) io_add_rx(static_cast<uint32_t>(n));
            last_progress = millis();
        } else {
            if (millis() - last_progress > inter_byte_timeout_ms) {
                return false;
            }
            StatusLed::tick();
            delayMicroseconds(40);
        }
    }
    return true;
}

bool read_frame(Frame& out, uint32_t timeout_ms) {
    // At 921600+ baud, an 8.4 KB frame arrives in ~90ms; cap inter-byte stall timeout
    // so truncated line noise never blocks the parser for seconds.
    const uint32_t byte_timeout = min<uint32_t>(timeout_ms, 350);
    bool have_sync0 = false;

    while (Serial.available() > 0 || have_sync0) {
        if (!have_sync0) {
            int b0 = Serial.read();
            if (b0 != SYNC_0) {
                continue;
            }
        }
        have_sync0 = false;

        uint8_t b1 = 0;
        if (!read_exact(&b1, 1, 120)) {
            return false;
        }
        if (b1 == SYNC_0) {
            // Consecutive 0xAA (e.g. noise 0xAA right before real 0xAA 0x55 sync):
            // preserve SYNC_0 instead of dropping the real frame!
            have_sync0 = true;
            continue;
        }
        if (b1 != SYNC_1) {
            continue;
        }

        uint8_t hdr[4];
        if (!read_exact(hdr, 4, byte_timeout)) {
            return false;
        }
        out.cmd = hdr[0];
        out.seq = hdr[1];
        out.len = read_u16_le(hdr + 2);

        if (out.len > MAX_PAYLOAD) {
            // False 0xAA 0x55 sync in boot/line noise: do not emit a bogus response frame,
            // keep scanning any buffered bytes for the real sync marker.
            continue;
        }

        if (out.len > 0) {
            if (!read_exact(out.payload, out.len, byte_timeout)) {
                return false;
            }
        }

        uint8_t crc_buf[4];
        if (!read_exact(crc_buf, 4, byte_timeout)) {
            return false;
        }
        uint32_t rx_crc = read_u32_le(crc_buf);
        uint32_t calc_crc = crc32_frame(out.cmd, out.seq, out.len, out.payload);
        if (rx_crc != calc_crc) {
            send_response(STATUS_ERR_CRC, out.seq);
            return false;
        }
        pulse_rx_frame(out.payload, out.len, out.cmd);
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
    hdr[4] = static_cast<uint8_t>(len & 0xFFU);
    hdr[5] = static_cast<uint8_t>((len >> 8) & 0xFFU);

    uint32_t crc = crc32_frame(status, seq, len, payload);
    uint8_t crc_buf[4];
    write_u32_le(crc_buf, crc);

    Serial.write(hdr, 6);
    if (payload && len > 0) {
        Serial.write(payload, len);
    }
    Serial.write(crc_buf, 4);
    io_add_tx(10UL + static_cast<uint32_t>(len));
    // LED 0 (TX) flashes for the real wire time of this response (10 bytes overhead + payload).
    if (!led_quiet) {
        Ws2812Strip::pulse_tx(10UL + static_cast<uint32_t>(len));
    }
    // Do NOT call Serial.flush() here: ESP32's UART TX ISR drains the 16 KB TX ringbuffer
    // asynchronously in hardware while Core 0/1 immediately prepare the next chunk!
}

} // namespace proto
