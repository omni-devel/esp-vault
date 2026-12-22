#pragma once
#include <Arduino.h>
#include <stdint.h>
#include <stddef.h>

namespace proto {

constexpr uint8_t SYNC_0 = 0xAA;
constexpr uint8_t SYNC_1 = 0x55;
constexpr uint8_t PROTOCOL_VERSION = 1;
constexpr uint16_t MAX_PAYLOAD = 8400;
constexpr uint16_t CHUNK_SIZE = 8192;
constexpr uint8_t WRITE_BATCH_CHUNKS = 2; // device-side SD write coalescing (RAM constrained)
constexpr uint8_t READ_BATCH_CHUNKS = 8;

// Capability bits advertised at the end of PING response (ignored by older hosts)
constexpr uint32_t CAP_FAST_BAUD   = 1u << 0;
constexpr uint32_t CAP_BATCH_READ  = 1u << 1;
constexpr uint32_t CAP_MULTI_WRITE = 1u << 2;
constexpr uint32_t CAP_READ_RANGE  = 1u << 3;
constexpr uint32_t CAP_REWRITE     = 1u << 4;
constexpr uint32_t CAP_REWRITE_STEP = 1u << 5;
constexpr uint32_t CAP_DISPLAY      = 1u << 6;

enum Cmd : uint8_t {
    CMD_PING            = 0x01,
    CMD_GET_STATUS      = 0x02,
    CMD_SET_TIME        = 0x03,
    CMD_GET_LOGS        = 0x04,
    CMD_CLEAR_LOGS      = 0x05,
    CMD_SET_BAUD        = 0x06,

    CMD_INIT_VAULT      = 0x10,
    CMD_UNLOCK          = 0x11,
    CMD_LOCK            = 0x12,
    CMD_CHANGE_PASSWORD = 0x13,
    CMD_FORMAT_SD       = 0x14,

    CMD_LIST_INDEX      = 0x20,
    CMD_READ_CHUNK      = 0x21,
    CMD_WRITE_BEGIN     = 0x22,
    CMD_WRITE_CHUNK     = 0x23,
    CMD_WRITE_END       = 0x24,
    CMD_WRITE_ABORT     = 0x2C,
    CMD_READ_CHUNKS     = 0x2E,
    CMD_READ_RANGE      = 0x2F,
    CMD_MKDIR           = 0x25,
    CMD_DELETE          = 0x26,
    CMD_RENAME          = 0x27,
    CMD_SETATTR         = 0x28,
    CMD_CREATE_VOLUME   = 0x29,
    CMD_RENAME_VOLUME   = 0x2A,
    CMD_DELETE_VOLUME   = 0x2B,

    // Brick-proof USB Serial OTA (strictly gated by physical 5s button hold)
    CMD_OTA_BEGIN       = 0x30,
    CMD_OTA_CHUNK       = 0x31,
    CMD_OTA_END         = 0x32,
    CMD_REWRITE_BEGIN   = 0x33,
    CMD_REWRITE_CHUNK   = 0x34,
    CMD_REWRITE_END     = 0x35,
    CMD_REWRITE_ABORT   = 0x36,
    CMD_REWRITE_PATCH   = 0x37,
    CMD_REWRITE_COPY    = 0x38,
    CMD_REWRITE_END_STEP= 0x39,

    // OLED display config, live preview, gallery assets
    CMD_DISPLAY_GET_CONFIG = 0x40,
    CMD_DISPLAY_APPLY      = 0x41,
    CMD_DISPLAY_PREVIEW    = 0x42,
    CMD_GALLERY_LIST       = 0x43,
    CMD_GALLERY_BEGIN      = 0x44,
    CMD_GALLERY_CHUNK      = 0x45,
    CMD_GALLERY_END        = 0x46,
    CMD_GALLERY_DELETE     = 0x47,
};

enum Status : uint8_t {
    STATUS_OK                  = 0x00,
    STATUS_ERR_UNKNOWN_CMD     = 0x01,
    STATUS_ERR_INVALID_ARGS    = 0x02,
    STATUS_ERR_NO_SD           = 0x03,
    STATUS_ERR_NOT_INITIALIZED = 0x04,
    STATUS_ERR_ALREADY_INIT    = 0x05,
    STATUS_ERR_LOCKED          = 0x06,
    STATUS_ERR_AUTH_FAILED     = 0x07,
    STATUS_ERR_IO              = 0x08,
    STATUS_ERR_NOT_FOUND       = 0x09,
    STATUS_ERR_ALREADY_EXISTS  = 0x0A,
    STATUS_ERR_NOT_EMPTY       = 0x0B,
    STATUS_ERR_CRYPTO          = 0x0C,
    STATUS_ERR_CRC             = 0x0D,
};

enum VaultState : uint8_t {
    STATE_NO_SD         = 0,
    STATE_UNINITIALIZED = 1,
    STATE_LOCKED        = 2,
    STATE_UNLOCKED      = 3,
};

struct Frame {
    uint8_t cmd;
    uint8_t seq;
    uint16_t len;
    alignas(4) uint8_t payload[MAX_PAYLOAD];
};

uint32_t crc32_step(uint32_t crc, const uint8_t* data, size_t len);
uint32_t crc32_calc(const uint8_t* data, size_t len);
uint32_t crc32_frame(uint8_t code, uint8_t seq, uint16_t len, const uint8_t* payload);

// Reads a complete valid frame from Serial. Returns true if a frame was received.
bool read_frame(Frame& out, uint32_t timeout_ms = 2000);

// Sends a response frame over Serial.
void send_response(uint8_t status, uint8_t seq, const uint8_t* payload = nullptr, uint16_t len = 0);

// When true, WS2812 TX/RX activity LEDs are suppressed for this request/response
// (used for the host daemon's silent keepalive PING/GET_STATUS frames).
void set_led_quiet(bool quiet);
void pulse_rx_frame(const uint8_t* payload, uint16_t len, uint8_t cmd);

// Little-endian helpers
inline uint16_t read_u16_le(const uint8_t* p) {
    return static_cast<uint16_t>(p[0]) | (static_cast<uint16_t>(p[1]) << 8);
}
inline uint32_t read_u32_le(const uint8_t* p) {
    return static_cast<uint32_t>(p[0])
         | (static_cast<uint32_t>(p[1]) << 8)
         | (static_cast<uint32_t>(p[2]) << 16)
         | (static_cast<uint32_t>(p[3]) << 24);
}
inline uint64_t read_u64_le(const uint8_t* p) {
    return static_cast<uint64_t>(read_u32_le(p))
         | (static_cast<uint64_t>(read_u32_le(p + 4)) << 32);
}
inline void write_u16_le(uint8_t* p, uint16_t v) {
    p[0] = v & 0xFF;
    p[1] = (v >> 8) & 0xFF;
}
inline void write_u32_le(uint8_t* p, uint32_t v) {
    p[0] = v & 0xFF;
    p[1] = (v >> 8) & 0xFF;
    p[2] = (v >> 16) & 0xFF;
    p[3] = (v >> 24) & 0xFF;
}
inline void write_u64_le(uint8_t* p, uint64_t v) {
    write_u32_le(p, static_cast<uint32_t>(v & 0xFFFFFFFFULL));
    write_u32_le(p + 4, static_cast<uint32_t>((v >> 32) & 0xFFFFFFFFULL));
}

} // namespace proto
