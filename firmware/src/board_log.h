#pragma once
#include <stdint.h>
#include <stddef.h>

class BoardLog {
public:
    static constexpr uint32_t RETENTION_SECS = 30 * 60; // 30 minutes
    static constexpr size_t MAX_LOG_BYTES = 64 * 1024;  // 64 KB safety cap

    static void set_sd_ready(bool ready);
    static void set_unix_time(uint64_t now_unix);
    static bool is_time_synced();
    static uint64_t current_unix_time();

    // Appends a single timestamped line to /board.log on SD_MMC (no-op if SD is not mounted).
    static void log(const char* tag, const char* msg);
    static void logf(const char* tag, const char* fmt, ...) __attribute__((format(printf, 2, 3)));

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
