#include "board_log.h"
#include <Arduino.h>
#include <SD_MMC.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static const char* PATH_BOARD_LOG     = "/board.log";
static const char* PATH_BOARD_LOG_TMP = "/board.log.tmp";

static bool s_sd_ready = false;
static bool s_time_synced = false;
static uint64_t s_boot_unix = 0;
static uint32_t s_last_prune_ms = 0;

void BoardLog::set_sd_ready(bool ready) {
    s_sd_ready = ready;
}

void BoardLog::set_unix_time(uint64_t now_unix) {
    if (now_unix == 0) return;
    uint64_t up_secs = static_cast<uint64_t>(millis() / 1000UL);
    s_boot_unix = (now_unix > up_secs) ? (now_unix - up_secs) : 0;
    s_time_synced = true;
}

bool BoardLog::is_time_synced() {
    return s_time_synced;
}

uint64_t BoardLog::current_unix_time() {
    if (!s_time_synced) return 0;
    return s_boot_unix + static_cast<uint64_t>(millis() / 1000UL);
}

void BoardLog::log(const char* tag, const char* msg) {
    if (!s_sd_ready || !tag || !msg) return;

    // If log grew past MAX_LOG_BYTES, prune before appending
    if (SD_MMC.exists(PATH_BOARD_LOG)) {
        File chk = SD_MMC.open(PATH_BOARD_LOG, FILE_READ);
        if (chk) {
            size_t sz = chk.size();
            chk.close();
            if (sz >= MAX_LOG_BYTES) {
                prune();
            }
        }
    }

    File f = SD_MMC.open(PATH_BOARD_LOG, FILE_APPEND);
    if (!f) return;

    uint64_t ts = current_unix_time();
    uint32_t up_ms = millis();
    char hdr[48];
    int hlen = snprintf(
        hdr, sizeof(hdr), "%llu|%lu|%s ",
        static_cast<unsigned long long>(ts),
        static_cast<unsigned long>(up_ms),
        tag
    );
    if (hlen > 0) {
        size_t write_len = static_cast<size_t>(hlen);
        if (write_len >= sizeof(hdr)) write_len = sizeof(hdr) - 1;
        f.write(reinterpret_cast<const uint8_t*>(hdr), write_len);
    }

    // Sanitize newlines so each log entry stays on one line
    size_t mlen = strlen(msg);
    for (size_t i = 0; i < mlen; ++i) {
        char c = msg[i];
        if (c == '\n' || c == '\r') c = ' ';
        f.write(static_cast<uint8_t>(c));
    }
    f.write(static_cast<uint8_t>('\n'));
    f.close();
}

void BoardLog::logf(const char* tag, const char* fmt, ...) {
    if (!s_sd_ready || !fmt) return;
    char buf[192];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    log(tag, buf);
}

static bool parse_line_ts(const char* line, uint64_t& out_ts) {
    char* endp = nullptr;
    unsigned long long v = strtoull(line, &endp, 10);
    if (endp == line || *endp != '|') return false;
    out_ts = static_cast<uint64_t>(v);
    return true;
}

static size_t read_line_buf(File& f, char* buf, size_t cap) {
    size_t n = 0;
    while (f.available() && n + 1 < cap) {
        int c = f.read();
        if (c < 0) break;
        buf[n++] = static_cast<char>(c);
        if (c == '\n') break;
    }
    // Drain remainder of overlong line if any
    if (n + 1 >= cap && n > 0 && buf[n - 1] != '\n') {
        while (f.available()) {
            int c = f.read();
            if (c < 0 || c == '\n') break;
        }
        buf[n - 1] = '\n';
    }
    buf[n] = '\0';
    return n;
}

void BoardLog::prune() {
    if (!s_sd_ready || !SD_MMC.exists(PATH_BOARD_LOG)) return;

    s_last_prune_ms = millis();
    const uint64_t now_ts = current_unix_time();

    File src = SD_MMC.open(PATH_BOARD_LOG, FILE_READ);
    if (!src) return;
    size_t total_size = src.size();
    if (total_size == 0) {
        src.close();
        return;
    }

    // Fast path: check if the very first line is already within the 30-minute window
    // and file size is well below MAX_LOG_BYTES.
    char line[256];
    if (now_ts > RETENTION_SECS && total_size < (MAX_LOG_BYTES * 3 / 4)) {
        size_t first_len = read_line_buf(src, line, sizeof(line));
        uint64_t first_ts = 0;
        if (first_len > 0 && parse_line_ts(line, first_ts) && first_ts > 0 &&
            (now_ts - first_ts) <= RETENTION_SECS) {
            src.close();
            return;
        }
        src.seek(0);
    }

    // If file is over MAX_LOG_BYTES and time isn't synced, skip the oldest half.
    size_t min_offset = 0;
    if (total_size >= MAX_LOG_BYTES) {
        min_offset = total_size / 2;
    }

    File dst = SD_MMC.open(PATH_BOARD_LOG_TMP, FILE_WRITE);
    if (!dst) {
        src.close();
        return;
    }

    bool saw_recent_synced = false;
    bool dropped_any = false;
    while (src.available()) {
        size_t pos = src.position();
        size_t n = read_line_buf(src, line, sizeof(line));
        if (n == 0) break;

        if (pos < min_offset) {
            dropped_any = true;
            continue;
        }

        uint64_t ts = 0;
        bool has_ts = parse_line_ts(line, ts);
        if (now_ts > RETENTION_SECS) {
            if (has_ts && ts > 0) {
                if (now_ts > ts && (now_ts - ts) > RETENTION_SECS) {
                    dropped_any = true;
                    continue;
                }
                saw_recent_synced = true;
            } else if (has_ts && ts == 0) {
                // Unsynced boot lines from before a synced entry that is >30m old,
                // or from previous boots when uptime is already >30m, should be trimmed.
                if (!saw_recent_synced && (millis() / 1000UL) > RETENTION_SECS) {
                    dropped_any = true;
                    continue;
                }
            }
        }
        dst.write(reinterpret_cast<const uint8_t*>(line), n);
    }

    src.close();
    dst.flush();
    dst.close();

    if (!dropped_any) {
        SD_MMC.remove(PATH_BOARD_LOG_TMP);
        return;
    }

    SD_MMC.remove(PATH_BOARD_LOG);
    SD_MMC.rename(PATH_BOARD_LOG_TMP, PATH_BOARD_LOG);
}

void BoardLog::tick(bool io_active) {
    if (!s_sd_ready || io_active || !s_time_synced) return;
    uint32_t now = millis();
    // Prune every 5 minutes when idle
    if (now - s_last_prune_ms >= 300000UL) {
        prune();
    }
}

bool BoardLog::read_slice(uint32_t offset, uint8_t* out_buf, uint16_t max_len,
                          uint16_t& out_len, uint32_t& out_total, uint8_t& out_more) {
    out_len = 0;
    out_total = 0;
    out_more = 0;
    if (!s_sd_ready) return false;

    if (offset == 0) {
        prune();
    }

    if (!SD_MMC.exists(PATH_BOARD_LOG)) {
        return true;
    }

    File f = SD_MMC.open(PATH_BOARD_LOG, FILE_READ);
    if (!f) return false;

    size_t sz = f.size();
    out_total = static_cast<uint32_t>(sz);
    if (offset >= sz) {
        f.close();
        return true;
    }

    if (!f.seek(offset)) {
        f.close();
        return false;
    }

    size_t rem = sz - offset;
    size_t take = (rem < max_len) ? rem : max_len;
    size_t got = (take > 0) ? f.read(out_buf, take) : 0;
    f.close();

    out_len = static_cast<uint16_t>(got);
    out_more = (offset + got < sz) ? 1 : 0;
    return true;
}

bool BoardLog::clear() {
    if (!s_sd_ready) return false;
    if (SD_MMC.exists(PATH_BOARD_LOG)) {
        SD_MMC.remove(PATH_BOARD_LOG);
    }
    if (SD_MMC.exists(PATH_BOARD_LOG_TMP)) {
        SD_MMC.remove(PATH_BOARD_LOG_TMP);
    }
    log("LOGS", "cleared by user");
    return true;
}
