#pragma once
#include <stdint.h>
#include <stddef.h>

struct BoardLogEntry {
    uint64_t unix_ts;
    uint32_t up_ms;
    char tag[10];
    char msg[68];
    bool is_error;
};

class BoardLog {
public:
    static constexpr uint32_t RETENTION_SECS = 30 * 60; // 30 minutes
    static constexpr size_t MAX_LOG_BYTES = 64 * 1024;  // 64 KB safety cap
    static constexpr uint8_t RING_CAPACITY = 24;

    using ErrorHook = void (*)(const char* tag, const char* msg);

    static void set_sd_ready(bool ready);
    static void set_unix_time(uint64_t now_unix);
    static bool is_time_synced();
    static uint64_t current_unix_time();
    static void set_error_hook(ErrorHook hook);

    // Appends a timestamped line to RAM ring buffer and /board.log on SD_MMC.
    static void log(const char* tag, const char* msg);
    static void logf(const char* tag, const char* fmt, ...) __attribute__((format(printf, 2, 3)));

    // In-memory recent log access for on-device OLED log viewer (0 = newest).
    static uint8_t recent_count();
    static uint8_t recent_error_count();
    static bool get_recent(uint8_t idx_from_newest, BoardLogEntry& out);

    // Trims entries older than RETENTION_SECS (30 minutes) from /board.log.
    static void prune();

    // Periodic maintenance hook (call from loop() when idle).
    static void tick(bool io_active);

    // Streams a slice of /board.log starting at `offset` directly into `out_buf`.
    static bool read_slice(uint32_t offset, uint8_t* out_buf, uint16_t max_len,
                           uint16_t& out_len, uint32_t& out_total, uint8_t& out_more);

    // Deletes /board.log and records a fresh marker.
    static bool clear();
};
