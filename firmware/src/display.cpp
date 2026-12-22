#include "display.h"
#include "board_log.h"
#include "button.h"
#include "display_font.h"
#include "io_stats.h"
#include "protocol.h"
#include "ws2812.h"
#include <LittleFS.h>
#include <Wire.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

namespace {

// ---------------------------------------------------------------------------
// Constants & configuration structures
// ---------------------------------------------------------------------------
constexpr uint16_t FB_SIZE = DISPLAY_WIDTH * DISPLAY_HEIGHT / 8; // 1024
constexpr uint8_t WIDGET_REC_SIZE = 23;
constexpr uint8_t CFG_HEADER_SIZE = 8;
constexpr uint32_t BOOT_ANIM_MS = 1300;
constexpr uint16_t GALLERY_HEADER_SIZE = 12;
constexpr uint32_t GALLERY_MAX_UPLOAD = 400UL * 1024UL;
constexpr uint16_t GALLERY_FRAME_BYTES = 1024;
constexpr uint8_t MENU_VISIBLE_ROWS = 4;
constexpr uint8_t MENU_COUNT = 9;
constexpr uint32_t MENU_TIMEOUT_MS = 10000UL;
constexpr uint32_t LOGS_TIMEOUT_MS = 30000UL;
constexpr uint32_t MENU_HOLD_TARGET_MS = 850UL;

struct Widget {
    uint8_t type;
    uint8_t x, y, w, h;
    uint8_t p1, p2;
    char text[16];
};

struct Config {
    uint8_t version;
    uint8_t panel;        // 0 = SSD1306, 1 = SH1106
    uint8_t contrast;
    uint8_t flags;        // bit0 = display invert, bit1 = disable idle screensaver
    uint16_t gallery_idle_sec;
    uint8_t widget_count;
    uint8_t reserved;
    Widget widgets[DISPLAY_MAX_WIDGETS];
};

struct GalleryAsset {
    char name[32];
    uint32_t size;
    uint16_t frames;
    uint8_t fps;
};

enum class Mode : uint8_t {
    Dashboard = 0,
    Menu = 1,
    Gallery = 2,
    ValueAdjust = 3,
    Logs = 4,
    ErrorAlert = 5,
};

enum class AdjustTarget : uint8_t {
    Contrast = 0,
    LedBrightness = 1,
};

const char* kMenuLabels[MENU_COUNT] = {
    "Gallery",
    "Logs",
    "Lock Vault",
    "Screensaver",
    "Contrast",
    "LED Bright",
    "Panel Type",
    "Flash Mode",
    "Exit",
};

const uint8_t kContrastLevels[5] = {0x1E, 0x54, 0x8C, 0xC8, 0xFF};

// Crisp 8x8 monochrome glyphs (MSB = leftmost pixel)
const uint8_t ICON_LOCK[8]     PROGMEM = {0x3C, 0x42, 0x42, 0x7E, 0xFF, 0xE7, 0xE7, 0x7E};
const uint8_t ICON_UNLOCK[8]   PROGMEM = {0x3C, 0x42, 0x02, 0x7E, 0xFF, 0xE7, 0xE7, 0x7E};
const uint8_t ICON_SD[8]       PROGMEM = {0x78, 0xFC, 0xAA, 0xFE, 0xFE, 0xFE, 0xFE, 0x7C};
const uint8_t ICON_IMAGE[8]    PROGMEM = {0x7E, 0x81, 0x99, 0x85, 0xA3, 0xF1, 0x81, 0x7E};
const uint8_t ICON_BOLT[8]     PROGMEM = {0x0C, 0x18, 0x30, 0x7E, 0x1C, 0x18, 0x30, 0x20};
const uint8_t ICON_SHIELD[8]   PROGMEM = {0x3C, 0x7E, 0xDB, 0xDB, 0xDB, 0x7E, 0x3C, 0x18};
const uint8_t ICON_GEAR[8]     PROGMEM = {0x18, 0x5A, 0x3C, 0xE7, 0xE7, 0x3C, 0x5A, 0x18};
const uint8_t ICON_CONTRAST[8] PROGMEM = {0x3C, 0x72, 0xF1, 0xF1, 0xF1, 0xF1, 0x72, 0x3C};
const uint8_t ICON_LED[8]      PROGMEM = {0x18, 0x99, 0x3C, 0x7E, 0x7E, 0x3C, 0x99, 0x18};
const uint8_t ICON_PANEL[8]    PROGMEM = {0x7E, 0x81, 0xA5, 0x81, 0x81, 0x7E, 0x18, 0x3C};
const uint8_t ICON_MOON[8]     PROGMEM = {0x1C, 0x38, 0x70, 0x70, 0x70, 0x39, 0x1E, 0x0C};
const uint8_t ICON_BACK[8]     PROGMEM = {0x10, 0x30, 0x7E, 0xFF, 0x73, 0x33, 0x16, 0x0C};
const uint8_t ICON_LOG[8]      PROGMEM = {0x7E, 0x81, 0xBD, 0x81, 0xBD, 0x81, 0xB1, 0x7E};
const uint8_t ICON_ALERT[8]    PROGMEM = {0x18, 0x3C, 0x3C, 0x7E, 0x66, 0xFF, 0xE7, 0xFF};

const uint8_t* kMenuIcons[MENU_COUNT] = {
    ICON_IMAGE,
    ICON_LOG,
    ICON_LOCK,
    ICON_MOON,
    ICON_CONTRAST,
    ICON_LED,
    ICON_PANEL,
    ICON_BOLT,
    ICON_BACK,
};

// ---------------------------------------------------------------------------
// Persistent state
// ---------------------------------------------------------------------------
bool initialized_ = false;
bool fs_ok_ = false;
Config cfg_;
uint8_t cfg_dirty_snapshot_[DISPLAY_CFG_SIZE];

bool panel_present_ = false;
bool i2c_started_ = false;
uint8_t panel_addr_ = 0x3C;
uint8_t panel_type_ = 0;
bool full_flush_needed_ = true;

uint8_t fb_[FB_SIZE];
uint8_t shadow_[FB_SIZE];
uint8_t gallery_frame_[FB_SIZE];
bool gallery_frame_valid_ = false;

// Framebuffer clip rectangle
int clip_x0_ = 0, clip_y0_ = 0, clip_x1_ = DISPLAY_WIDTH, clip_y1_ = DISPLAY_HEIGHT;

Mode mode_ = Mode::Dashboard;
bool boot_active_ = false;
uint32_t boot_start_ms_ = 0;
uint32_t last_tick_ms_ = 0;
uint32_t last_render_ms_ = 0;
bool dirty_ = true;

bool flash_screen_ = false;
bool ota_active_ = false;
uint32_t ota_written_ = 0;
uint32_t ota_total_ = 0;

bool sd_present_ = false;
uint64_t sd_total_ = 0;
uint64_t sd_used_ = 0;
uint8_t vault_state_ = 0;
bool host_connected_ = false;

// UART throughput
uint32_t last_rx_count_ = 0;
uint32_t last_tx_count_ = 0;
uint32_t last_speed_ms_ = 0;
uint32_t read_bps_ = 0;
uint32_t write_bps_ = 0;
uint32_t hist_read_[64];
uint32_t hist_write_[64];
uint8_t hist_head_ = 0;
uint8_t hist_count_ = 0;

// Menu & ValueAdjust page
uint8_t menu_index_ = 0;
uint8_t menu_scroll_ = 0;
uint32_t menu_opened_ms_ = 0;
uint32_t last_menu_input_ms_ = 0;
AdjustTarget adjust_target_ = AdjustTarget::Contrast;
float adjust_anim_frac_ = 0.0f;

// Log viewer & blocking Error Alert modal (dismissed on button press)
uint8_t log_cursor_ = 0;
bool err_pending_ = false;
char err_tag_[12] = "";
char err_msg_[72] = "";

// Transient modal toast overlay (e.g. triple-click lock confirmation)
char toast_title_[20] = "";
char toast_sub_[22] = "";
const uint8_t* toast_icon_ = ICON_LOCK;
uint32_t toast_until_ms_ = 0;

// Gallery
GalleryAsset assets_[DISPLAY_MAX_ASSETS];
uint8_t asset_count_ = 0;
File gallery_file_;
bool gallery_file_open_ = false;
int gallery_asset_idx_ = -1;
uint16_t gallery_frames_ = 0;
uint8_t gallery_fps_ = 8;
uint16_t gallery_cur_frame_ = 0;
uint32_t gallery_next_frame_ms_ = 0;
uint32_t gallery_asset_start_ms_ = 0;
uint32_t gallery_seq_ = 0;
uint32_t last_rendered_gallery_seq_ = 0xFFFFFFFFUL;

// Gallery upload
File upload_file_;
bool upload_active_ = false;
uint32_t upload_total_ = 0;
uint32_t upload_offset_ = 0;
uint32_t upload_crc_ = 0xFFFFFFFFUL;
char upload_name_[32];

// Last user/host activity (idle gallery timer)
uint32_t last_activity_ms_ = 0;

// ---------------------------------------------------------------------------
// Small helpers & crisp monochrome drawing primitives
// ---------------------------------------------------------------------------
inline int clamp_int(int v, int lo, int hi) {
    return v < lo ? lo : (v > hi ? hi : v);
}

inline void reset_clip() {
    clip_x0_ = 0; clip_y0_ = 0; clip_x1_ = DISPLAY_WIDTH; clip_y1_ = DISPLAY_HEIGHT;
}

inline void set_clip(int x, int y, int w, int h) {
    clip_x0_ = clamp_int(x, 0, DISPLAY_WIDTH);
    clip_y0_ = clamp_int(y, 0, DISPLAY_HEIGHT);
    clip_x1_ = clamp_int(x + w, 0, DISPLAY_WIDTH);
    clip_y1_ = clamp_int(y + h, 0, DISPLAY_HEIGHT);
}

inline void clear_fb() {
    memset(fb_, 0, FB_SIZE);
}

inline void put_pixel(int x, int y, uint8_t color) {
    if (x < clip_x0_ || x >= clip_x1_ || y < clip_y0_ || y >= clip_y1_) return;
    if (x < 0 || x >= DISPLAY_WIDTH || y < 0 || y >= DISPLAY_HEIGHT) return;
    uint16_t idx = static_cast<uint16_t>(y >> 3) * DISPLAY_WIDTH + x;
    uint8_t mask = static_cast<uint8_t>(1u << (y & 7));
    if (color) fb_[idx] |= mask;
    else fb_[idx] &= static_cast<uint8_t>(~mask);
}

inline void xor_pixel(int x, int y) {
    if (x < clip_x0_ || x >= clip_x1_ || y < clip_y0_ || y >= clip_y1_) return;
    if (x < 0 || x >= DISPLAY_WIDTH || y < 0 || y >= DISPLAY_HEIGHT) return;
    uint16_t idx = static_cast<uint16_t>(y >> 3) * DISPLAY_WIDTH + x;
    fb_[idx] ^= static_cast<uint8_t>(1u << (y & 7));
}

void fill_rect(int x, int y, int w, int h, uint8_t color) {
    if (w <= 0 || h <= 0) return;
    for (int yy = y; yy < y + h; ++yy) {
        for (int xx = x; xx < x + w; ++xx) {
            put_pixel(xx, yy, color);
        }
    }
}

void draw_hline(int x, int y, int w, uint8_t color) {
    for (int i = 0; i < w; ++i) put_pixel(x + i, y, color);
}

void draw_vline(int x, int y, int h, uint8_t color) {
    for (int i = 0; i < h; ++i) put_pixel(x, y + i, color);
}

void draw_rect(int x, int y, int w, int h, uint8_t color) {
    if (w <= 0 || h <= 0) return;
    draw_hline(x, y, w, color);
    draw_hline(x, y + h - 1, w, color);
    draw_vline(x, y, h, color);
    draw_vline(x + w - 1, y, h, color);
}

// 1px chamfered rounded rectangle — gives 128x64 monochrome UI a clean hardware look
void draw_round_rect(int x, int y, int w, int h, uint8_t color) {
    if (w < 4 || h < 4) {
        draw_rect(x, y, w, h, color);
        return;
    }
    draw_hline(x + 1, y, w - 2, color);
    draw_hline(x + 1, y + h - 1, w - 2, color);
    draw_vline(x, y + 1, h - 2, color);
    draw_vline(x + w - 1, y + 1, h - 2, color);
}

void fill_round_rect(int x, int y, int w, int h, uint8_t color) {
    if (w < 4 || h < 4) {
        fill_rect(x, y, w, h, color);
        return;
    }
    draw_hline(x + 1, y, w - 2, color);
    fill_rect(x, y + 1, w, h - 2, color);
    draw_hline(x + 1, y + h - 1, w - 2, color);
}

void draw_line(int x0, int y0, int x1, int y1, uint8_t color, bool use_xor = false) {
    int dx = abs(x1 - x0), sx = x0 < x1 ? 1 : -1;
    int dy = -abs(y1 - y0), sy = y0 < y1 ? 1 : -1;
    int err = dx + dy;
    while (true) {
        if (use_xor) xor_pixel(x0, y0);
        else put_pixel(x0, y0, color);
        if (x0 == x1 && y0 == y1) break;
        int e2 = 2 * err;
        if (e2 >= dy) { err += dy; x0 += sx; }
        if (e2 <= dx) { err += dx; y0 += sy; }
    }
}

void draw_char(int x, int y, char c, uint8_t color, int scale) {
    if (c < 0x20 || c > 0x7E) c = '?';
    int gi = c - 0x20;
    for (int col = 0; col < 5; ++col) {
        uint8_t bits = pgm_read_byte(&DISPLAY_FONT5X7[gi][col]);
        for (int row = 0; row < 8; ++row) {
            if (bits & (1u << row)) {
                fill_rect(x + col * scale, y + row * scale, scale, scale, color);
            }
        }
    }
}

int draw_text(int x, int y, const char* s, uint8_t color, int scale = 1) {
    if (!s) return x;
    while (*s) {
        draw_char(x, y, *s++, color, scale);
        x += 6 * scale;
    }
    return x;
}

int text_width(const char* s, int scale = 1) {
    if (!s) return 0;
    int n = static_cast<int>(strlen(s));
    return n > 0 ? n * 6 * scale - scale : 0;
}

int draw_text_align(int x, int y, int w, const char* s, uint8_t color, int scale, int align) {
    int tw = text_width(s, scale);
    int px = x;
    if (align == 1) px = x + (w - tw) / 2;
    else if (align == 2) px = x + w - tw;
    draw_text(px, y, s, color, scale);
    return px;
}

// Word-wraps ASCII text cleanly inside `max_w` pixels, up to `max_lines` lines (line step 9px).
void draw_wrapped_text(int x, int y, int max_w, int max_lines, const char* text, uint8_t color) {
    if (!text || max_w < 6 || max_lines <= 0) return;
    int max_chars = (max_w + 1) / 6;
    if (max_chars < 1) max_chars = 1;
    if (max_chars > 24) max_chars = 24;

    const char* p = text;
    char line[28];
    for (int ln = 0; ln < max_lines && *p; ++ln) {
        while (*p == ' ') ++p;
        if (!*p) break;

        int take = 0;
        int last_space = -1;
        while (p[take] != '\0' && take < max_chars) {
            if (p[take] == ' ') last_space = take;
            take++;
        }
        if (p[take] != '\0' && last_space > 0) {
            take = last_space;
        }
        if (take > 24) take = 24;
        memcpy(line, p, take);
        line[take] = '\0';

        // If this is the last allowed line and more text remains, add ellipsis
        const char* next = p + take;
        while (*next == ' ') ++next;
        if (ln == max_lines - 1 && *next != '\0' && take >= 3) {
            line[take - 2] = '.';
            line[take - 1] = '.';
        }
        draw_text(x, y + ln * 9, line, color, 1);
        p = next;
    }
}

void fmt_log_time(const BoardLogEntry& e, char* out, size_t n) {
    if (e.unix_ts > 0) {
        uint32_t day_secs = static_cast<uint32_t>(e.unix_ts % 86400ULL);
        uint32_t hh = day_secs / 3600UL;
        uint32_t mm = (day_secs / 60UL) % 60UL;
        uint32_t ss = day_secs % 60UL;
        snprintf(out, n, "%02lu:%02lu:%02lu",
                 static_cast<unsigned long>(hh),
                 static_cast<unsigned long>(mm),
                 static_cast<unsigned long>(ss));
    } else {
        uint32_t sec = e.up_ms / 1000UL;
        if (sec >= 60UL) {
            snprintf(out, n, "+%lum%02lus",
                     static_cast<unsigned long>(sec / 60UL),
                     static_cast<unsigned long>(sec % 60UL));
        } else {
            snprintf(out, n, "+%lus", static_cast<unsigned long>(sec));
        }
    }
}

void draw_icon(int x, int y, const uint8_t* icon, uint8_t color, int scale) {
    for (int row = 0; row < 8; ++row) {
        uint8_t bits = pgm_read_byte(&icon[row]);
        for (int col = 0; col < 8; ++col) {
            if (bits & (0x80u >> col)) {
                fill_rect(x + col * scale, y + row * scale, scale, scale, color);
            }
        }
    }
}

// Tiny 5x5 directional arrow (up = read/TX, down = write/RX)
void draw_small_arrow(int x, int y, bool up, uint8_t color) {
    if (up) {
        put_pixel(x + 2, y, color);
        draw_hline(x + 1, y + 1, 3, color);
        draw_hline(x, y + 2, 5, color);
        draw_vline(x + 2, y + 1, 5, color);
    } else {
        draw_vline(x + 2, y, 5, color);
        draw_hline(x, y + 3, 5, color);
        draw_hline(x + 1, y + 4, 3, color);
        put_pixel(x + 2, y + 5, color);
    }
}

void show_toast(const uint8_t* icon, const char* title, const char* sub, uint32_t dur_ms) {
    toast_icon_ = icon ? icon : ICON_SHIELD;
    strncpy(toast_title_, title ? title : "", sizeof(toast_title_) - 1);
    toast_title_[sizeof(toast_title_) - 1] = '\0';
    strncpy(toast_sub_, sub ? sub : "", sizeof(toast_sub_) - 1);
    toast_sub_[sizeof(toast_sub_) - 1] = '\0';
    toast_until_ms_ = millis() + dur_ms;
    dirty_ = true;
}

void fmt_size(uint64_t bytes, char* out, size_t n) {
    if (bytes >= 1024ULL * 1024ULL * 1024ULL) {
        uint64_t tenths = (bytes * 10ULL + 536870912ULL) / (1024ULL * 1024ULL * 1024ULL);
        snprintf(out, n, "%u.%uG", static_cast<unsigned>(tenths / 10), static_cast<unsigned>(tenths % 10));
    } else if (bytes >= 1024ULL * 1024ULL) {
        uint64_t mb = (bytes + 524288ULL) / (1024ULL * 1024ULL);
        snprintf(out, n, "%uM", static_cast<unsigned>(mb));
    } else if (bytes >= 1024ULL) {
        uint64_t kb = (bytes + 512ULL) / 1024ULL;
        snprintf(out, n, "%uK", static_cast<unsigned>(kb));
    } else {
        snprintf(out, n, "%uB", static_cast<unsigned>(bytes));
    }
}

void fmt_speed(uint32_t bps, char* out, size_t n) {
    if (bps >= 1000000UL) {
        uint32_t tenths = (bps + 50000UL) / 100000UL;
        snprintf(out, n, "%u.%uM/s", static_cast<unsigned>(tenths / 10), static_cast<unsigned>(tenths % 10));
    } else if (bps >= 1000UL) {
        uint32_t kb = (bps + 500UL) / 1000UL;
        snprintf(out, n, "%uK/s", static_cast<unsigned>(kb));
    } else {
        snprintf(out, n, "%uB/s", static_cast<unsigned>(bps));
    }
}

const char* vault_state_short() {
    switch (vault_state_) {
        case 0: return "NO SD";
        case 1: return "SETUP";
        case 2: return "LOCKED";
        case 3: return "OPEN";
    }
    return "LOCKED";
}

uint32_t used_percent() {
    if (sd_total_ == 0) return 0;
    uint64_t used = sd_used_ > sd_total_ ? sd_total_ : sd_used_;
    return static_cast<uint32_t>((used * 100ULL) / sd_total_);
}

bool is_screensaver_enabled() {
    return ((cfg_.flags & DISPLAY_FLAG_NO_SCREENSAVER) == 0) && (cfg_.gallery_idle_sec > 0);
}

uint8_t contrast_level_index() {
    uint8_t best = 0;
    int best_diff = 1000;
    for (uint8_t i = 0; i < 5; ++i) {
        int d = abs(static_cast<int>(cfg_.contrast) - static_cast<int>(kContrastLevels[i]));
        if (d < best_diff) {
            best_diff = d;
            best = i;
        }
    }
    return best;
}

// ---------------------------------------------------------------------------
// Config serialization / LittleFS persistence
// ---------------------------------------------------------------------------
void set_widget(Widget& w, uint8_t type, uint8_t x, uint8_t y, uint8_t ww, uint8_t hh,
                uint8_t p1, uint8_t p2, const char* text = "") {
    memset(&w, 0, sizeof(w));
    w.type = type; w.x = x; w.y = y; w.w = ww; w.h = hh; w.p1 = p1; w.p2 = p2;
    if (text) {
        strncpy(w.text, text, sizeof(w.text) - 1);
        w.text[sizeof(w.text) - 1] = '\0';
    }
}

void default_config() {
    memset(&cfg_, 0, sizeof(cfg_));
    cfg_.version = DISPLAY_CFG_VERSION;
    cfg_.panel = 0;           // SSD1306 by default
    cfg_.contrast = 0xC8;
    cfg_.flags = 0;           // normal polarity, idle screensaver enabled
    cfg_.gallery_idle_sec = 20;
    cfg_.widget_count = 5;
    set_widget(cfg_.widgets[0], DW_HEADER,        0,  0, 128, 10, 0, 0);
    set_widget(cfg_.widgets[1], DW_STORAGE_BAR,   0, 11, 128, 19, 1, 0);
    set_widget(cfg_.widgets[2], DW_SPEED_READ,    0, 31,  63, 13, 0, 0);
    set_widget(cfg_.widgets[3], DW_SPEED_WRITE,  65, 31,  63, 13, 0, 0);
    set_widget(cfg_.widgets[4], DW_SPEED_GRAPH,   0, 45, 128, 19, 0, 0);
}

bool cfg_parse(const uint8_t* d, uint16_t len, Config& out) {
    if (!d || len < DISPLAY_CFG_SIZE || d[0] != DISPLAY_CFG_VERSION) return false;
    memset(&out, 0, sizeof(out));
    out.version = d[0];
    out.panel = d[1] ? 1 : 0;
    out.contrast = d[2] ? d[2] : 0xC8;
    out.flags = d[3] & (DISPLAY_FLAG_INVERT | DISPLAY_FLAG_NO_SCREENSAVER);
    out.gallery_idle_sec = static_cast<uint16_t>(d[4] | (d[5] << 8));
    if (out.gallery_idle_sec > 3600) out.gallery_idle_sec = 3600;
    out.widget_count = d[6] > DISPLAY_MAX_WIDGETS ? DISPLAY_MAX_WIDGETS : d[6];
    out.reserved = 0;
    for (int i = 0; i < DISPLAY_MAX_WIDGETS; ++i) {
        const uint8_t* p = d + CFG_HEADER_SIZE + i * WIDGET_REC_SIZE;
        Widget& w = out.widgets[i];
        w.type = p[0] <= DW_BIG_VALUE ? p[0] : DW_NONE;
        w.x = p[1]; w.y = p[2]; w.w = p[3]; w.h = p[4];
        if (w.w == 0) w.w = 1;
        if (w.h == 0) w.h = 1;
        w.p1 = p[5]; w.p2 = p[6];
        memcpy(w.text, p + 7, 16);
        w.text[15] = '\0';
    }
    return true;
}

uint16_t cfg_serialize(const Config& c, uint8_t* out, uint16_t maxlen) {
    if (!out || maxlen < DISPLAY_CFG_SIZE) return 0;
    memset(out, 0, DISPLAY_CFG_SIZE);
    out[0] = DISPLAY_CFG_VERSION;
    out[1] = c.panel;
    out[2] = c.contrast;
    out[3] = c.flags & (DISPLAY_FLAG_INVERT | DISPLAY_FLAG_NO_SCREENSAVER);
    out[4] = static_cast<uint8_t>(c.gallery_idle_sec & 0xFF);
    out[5] = static_cast<uint8_t>((c.gallery_idle_sec >> 8) & 0xFF);
    out[6] = c.widget_count;
    for (int i = 0; i < DISPLAY_MAX_WIDGETS; ++i) {
        uint8_t* p = out + CFG_HEADER_SIZE + i * WIDGET_REC_SIZE;
        const Widget& w = c.widgets[i];
        p[0] = w.type; p[1] = w.x; p[2] = w.y; p[3] = w.w; p[4] = w.h;
        p[5] = w.p1; p[6] = w.p2;
        memcpy(p + 7, w.text, 16);
    }
    return DISPLAY_CFG_SIZE;
}

void save_config() {
    if (!fs_ok_) return;
    uint8_t buf[DISPLAY_CFG_SIZE];
    uint16_t n = cfg_serialize(cfg_, buf, sizeof(buf));
    if (n == 0) return;
    File f = LittleFS.open("/display/cfg.bin", "w");
    if (!f) return;
    f.write(buf, n);
    f.close();
    memcpy(cfg_dirty_snapshot_, buf, n);
}

bool load_config() {
    if (!fs_ok_) return false;
    File f = LittleFS.open("/display/cfg.bin", "r");
    if (!f) return false;
    uint8_t buf[DISPLAY_CFG_SIZE];
    int n = f.read(buf, DISPLAY_CFG_SIZE);
    f.close();
    Config c;
    if (n != DISPLAY_CFG_SIZE || !cfg_parse(buf, DISPLAY_CFG_SIZE, c)) return false;
    cfg_ = c;
    return true;
}

// ---------------------------------------------------------------------------
// SSD1306 / SH1106 I2C driver
// ---------------------------------------------------------------------------
bool probe_panel() {
    const uint8_t addrs[2] = {0x3C, 0x3D};
    for (int i = 0; i < 2; ++i) {
        Wire.beginTransmission(addrs[i]);
        if (Wire.endTransmission() == 0) {
            panel_addr_ = addrs[i];
            return true;
        }
    }
    return false;
}

void panel_cmds(const uint8_t* cmds, size_t n) {
    if (!panel_present_) return;
    Wire.beginTransmission(panel_addr_);
    Wire.write(0x00);
    Wire.write(cmds, n);
    Wire.endTransmission();
}

void panel_cmd(uint8_t c) {
    panel_cmds(&c, 1);
}

void panel_data(const uint8_t* data, size_t n) {
    if (!panel_present_) return;
    size_t off = 0;
    while (off < n) {
        size_t chunk = n - off;
        if (chunk > 32) chunk = 32;
        Wire.beginTransmission(panel_addr_);
        Wire.write(0x40);
        Wire.write(data + off, chunk);
        Wire.endTransmission();
        off += chunk;
    }
}

void panel_apply_contrast() {
    uint8_t c[2] = {0x81, cfg_.contrast};
    panel_cmds(c, 2);
}

void panel_apply_invert() {
    panel_cmd((cfg_.flags & DISPLAY_FLAG_INVERT) ? 0xA7 : 0xA6);
}

void panel_init() {
    if (!panel_present_) return;
    uint8_t inv_cmd = static_cast<uint8_t>((cfg_.flags & DISPLAY_FLAG_INVERT) ? 0xA7 : 0xA6);
    uint8_t init_ssd[] = {
        0xAE, 0xD5, 0x80, 0xA8, 0x3F, 0xD3, 0x00, 0x40,
        0x8D, 0x14, 0x20, 0x00, 0xA1, 0xC8, 0xDA, 0x12,
        0x81, cfg_.contrast, 0xD9, 0xF1, 0xDB, 0x40, 0xA4,
        inv_cmd, 0x2E, 0xAF,
    };
    uint8_t init_sh1106[] = {
        0xAE, 0xD5, 0x80, 0xA8, 0x3F, 0xD3, 0x00, 0x40,
        0xAD, 0x8B, 0x32, 0xA1, 0xC8, 0xDA, 0x12,
        0x81, cfg_.contrast, 0xD9, 0xF1, 0xDB, 0x40, 0xA4,
        inv_cmd, 0x2E, 0xAF,
    };
    panel_type_ = cfg_.panel;
    if (panel_type_ == 1) {
        panel_cmds(init_sh1106, sizeof(init_sh1106));
    } else {
        panel_cmds(init_ssd, sizeof(init_ssd));
    }
    uint8_t zeros[128];
    memset(zeros, 0, sizeof(zeros));
    memset(shadow_, 0, FB_SIZE);
    for (uint8_t page = 0; page < 8; ++page) {
        if (panel_type_ == 1) {
            uint8_t c[3] = {static_cast<uint8_t>(0xB0 | page), 0x02, 0x10};
            panel_cmds(c, 3);
        } else {
            uint8_t c[6] = {0x21, 0x00, 0x7F, 0x22, page, page};
            panel_cmds(c, 6);
        }
        panel_data(zeros, 128);
    }
    memset(shadow_, 0, FB_SIZE);
    full_flush_needed_ = true;
}

void panel_flush_page(uint8_t page, const uint8_t* data) {
    if (!panel_present_) return;
    if (panel_type_ == 1) {
        uint8_t c[3] = {static_cast<uint8_t>(0xB0 | page), 0x02, 0x10};
        panel_cmds(c, 3);
    } else {
        uint8_t c[6] = {0x21, 0x00, 0x7F, 0x22, page, page};
        panel_cmds(c, 6);
    }
    panel_data(data, 128);
}

void flush_fb(bool force) {
    if (!panel_present_) return;
    bool need_full = force || full_flush_needed_;
    full_flush_needed_ = false;
    for (uint8_t page = 0; page < 8; ++page) {
        const uint8_t* cur = fb_ + page * DISPLAY_WIDTH;
        uint8_t* prev = shadow_ + page * DISPLAY_WIDTH;
        bool diff = need_full || (memcmp(cur, prev, DISPLAY_WIDTH) != 0);
        if (diff) {
            panel_flush_page(page, cur);
            memcpy(prev, cur, DISPLAY_WIDTH);
        }
    }
}

// ---------------------------------------------------------------------------
// Widget rendering (polished hardware telemetry aesthetics)
// ---------------------------------------------------------------------------
void draw_header_widget(const Widget& wg, uint32_t now) {
    fill_round_rect(wg.x, wg.y, wg.w, wg.h, 1);
    int ty = wg.y + (wg.h >= 9 ? (wg.h - 7) / 2 : 0);
    int iy = wg.y + (wg.h - 8) / 2;

    if (wg.w >= 48) {
        draw_icon(wg.x + 3, iy, ICON_SHIELD, 0, 1);
        draw_text(wg.x + 13, ty, wg.w >= 110 ? "ESP-VAULT" : "VAULT", 0, 1);
    }

    const uint8_t* st_icon = (vault_state_ >= 2)
        ? (vault_state_ == 3 ? ICON_UNLOCK : ICON_LOCK)
        : ICON_SD;
    int ix = wg.x + wg.w - 11;
    if (wg.w >= 96) {
        const char* st = vault_state_short();
        int st_w = text_width(st, 1);
        // Dark status capsule inside the lit header bar for high visual contrast
        int pill_w = st_w + 15;
        int pill_x = wg.x + wg.w - pill_w - 2;
        if (wg.h >= 10) {
            fill_round_rect(pill_x, wg.y + 1, pill_w, wg.h - 2, 0);
            draw_text(pill_x + 3, ty, st, 1, 1);
            draw_icon(pill_x + pill_w - 10, iy, st_icon, 1, 1);
        } else {
            draw_text_align(wg.x, ty, wg.w - 13, st, 0, 1, 2);
            draw_icon(ix, iy, st_icon, 0, 1);
        }
        // Subtle live host-link beacon dot before status capsule
        if (host_connected_) {
            int dot_x = pill_x - 5;
            int cy = wg.y + wg.h / 2;
            if (((now / 600) & 1) == 0) {
                fill_rect(dot_x - 1, cy - 1, 3, 3, 0);
            } else {
                put_pixel(dot_x, cy, 0);
            }
        }
    } else {
        draw_icon(ix, iy, st_icon, 0, 1);
    }
}

void draw_storage_bar_widget(const Widget& wg, uint32_t now) {
    if (!sd_present_) {
        draw_round_rect(wg.x, wg.y, wg.w, wg.h, 1);
        draw_text_align(wg.x, wg.y + (wg.h - 7) / 2, wg.w, "NO MICROSD CARD", 1, 1, 1);
        return;
    }
    uint32_t pct = used_percent();
    int bar_x = wg.x, bar_y = wg.y, bar_w = wg.w, bar_h = wg.h;
    if ((wg.p1 & 1) && wg.h >= 16) {
        char free_s[12], pct_s[16];
        fmt_size(sd_total_ > sd_used_ ? sd_total_ - sd_used_ : 0, free_s, sizeof(free_s));
        snprintf(pct_s, sizeof(pct_s), "SD %u%%", static_cast<unsigned>(pct));
        char right_s[20];
        snprintf(right_s, sizeof(right_s), "%s FREE", free_s);
        draw_text(wg.x + 1, wg.y + 1, pct_s, 1, 1);
        draw_text_align(wg.x, wg.y + 1, wg.w - 1, right_s, 1, 1, 2);
        bar_y = wg.y + 10;
        bar_h = wg.h - 10;
    }
    if (bar_h < 3) bar_h = 3;
    draw_round_rect(bar_x, bar_y, bar_w, bar_h, 1);
    if (bar_h >= 6) {
        int inner_x = bar_x + 2, inner_y = bar_y + 2, inner_w = bar_w - 4, inner_h = bar_h - 4;
        if (inner_w < 1 || inner_h < 1) return;
        // Subtle 25% / 50% / 75% scale ticks along the empty track
        for (int q = 1; q <= 3; ++q) {
            int tx = inner_x + (inner_w * q) / 4;
            put_pixel(tx, inner_y + inner_h / 2, 1);
        }
        int fill_w = sd_total_ ? static_cast<int>((static_cast<uint64_t>(inner_w) *
                      (sd_used_ > sd_total_ ? sd_total_ : sd_used_)) / sd_total_) : 0;
        if (fill_w > inner_w) fill_w = inner_w;
        if (fill_w > 0) {
            fill_rect(inner_x, inner_y, fill_w, inner_h, 1);
        }
        // Smooth animated highlight notch inside filled portion
        if (fill_w > 8 && inner_h >= 2) {
            uint32_t period = 2200;
            uint32_t ph = now % period;
            int sx = inner_x + static_cast<int>((static_cast<uint64_t>(ph) * (fill_w - 2)) / period);
            if (sx > inner_x && sx < inner_x + fill_w - 1) {
                draw_vline(sx, inner_y, inner_h, 0);
            }
        }
    } else {
        int fill_w = sd_total_ ? static_cast<int>((static_cast<uint64_t>(bar_w) *
                      (sd_used_ > sd_total_ ? sd_total_ : sd_used_)) / sd_total_) : 0;
        if (fill_w > bar_w) fill_w = bar_w;
        fill_rect(bar_x, bar_y, fill_w, bar_h, 1);
    }
}

void draw_storage_text_widget(const Widget& wg) {
    int scale = (wg.p2 >= 1) ? 2 : 1;
    char a[16], b[16], line[40];
    fmt_size(sd_total_, a, sizeof(a));
    fmt_size(sd_total_ > sd_used_ ? sd_total_ - sd_used_ : 0, b, sizeof(b));
    if (!sd_present_) {
        draw_text_align(wg.x, wg.y + (wg.h - 7 * scale) / 2, wg.w, "NO SD", 1, scale, 1);
        return;
    }
    switch (wg.p1 % 4) {
        case 0:
            snprintf(line, sizeof(line), "TOTAL %s", a);
            draw_text_align(wg.x, wg.y + (wg.h - 7 * scale) / 2, wg.w, line, 1, scale, 0);
            break;
        case 1:
            snprintf(line, sizeof(line), "FREE %s", b);
            draw_text_align(wg.x, wg.y + (wg.h - 7 * scale) / 2, wg.w, line, 1, scale, 0);
            break;
        case 2: {
            char u[16];
            fmt_size(sd_used_, u, sizeof(u));
            snprintf(line, sizeof(line), "USED %s", u);
            draw_text_align(wg.x, wg.y + (wg.h - 7 * scale) / 2, wg.w, line, 1, scale, 0);
            break;
        }
        default:
            if (wg.h >= 18) {
                snprintf(line, sizeof(line), "TOTAL %s", a);
                draw_text(wg.x, wg.y, line, 1, 1);
                snprintf(line, sizeof(line), "FREE  %s", b);
                draw_text(wg.x, wg.y + 9, line, 1, 1);
            } else {
                snprintf(line, sizeof(line), "%s/%s", b, a);
                draw_text_align(wg.x, wg.y + (wg.h - 7) / 2, wg.w, line, 1, 1, 1);
            }
            break;
    }
}

void draw_speed_widget(const Widget& wg, bool is_read, uint32_t now) {
    uint32_t bps = is_read ? read_bps_ : write_bps_;
    char val[16];
    fmt_speed(bps, val, sizeof(val));
    const char* lbl = is_read ? "RD" : "WR";
    int scale = (wg.p2 >= 1 && wg.w >= 48 && wg.h >= 24) ? 2 : 1;

    if (scale == 2) {
        draw_small_arrow(wg.x, wg.y + 1, is_read, 1);
        draw_text(wg.x + 7, wg.y, lbl, 1, 1);
        draw_text(wg.x, wg.y + 9, val, 1, 2);
    } else {
        draw_small_arrow(wg.x, wg.y + 1, is_read, 1);
        draw_text(wg.x + 7, wg.y + 1, lbl, 1, 1);
        draw_text_align(wg.x, wg.y + 1, wg.w, val, 1, 1, 2);
    }

    if (wg.h >= 11) {
        int by = wg.y + wg.h - 3;
        int bw = wg.w;
        if (bw < 2) return;
        int fill = static_cast<int>((static_cast<uint64_t>(bps > 200000UL ? 200000UL : bps) * bw) / 200000UL);
        for (int i = 0; i < bw; i += 2) put_pixel(wg.x + i, by + 1, 1);
        if (fill > 0) {
            fill_rect(wg.x, by, fill, 3, 1);
            if (fill > 5) {
                int pos = static_cast<int>((now / 45) % (fill + 4)) - 2;
                if (pos >= 0 && pos < fill) {
                    draw_vline(wg.x + pos, by, 3, 0);
                }
            }
        }
    }
}

void draw_vault_state_widget(const Widget& wg, uint32_t now) {
    const uint8_t* icon = vault_state_ >= 2 ? (vault_state_ == 3 ? ICON_UNLOCK : ICON_LOCK) : ICON_SD;
    int iy = wg.y + (wg.h - 8) / 2;
    draw_icon(wg.x + 1, iy, icon, 1, 1);
    const char* st = vault_state_short();
    int ty = wg.y + (wg.h - 7) / 2;
    draw_text(wg.x + 12, ty, st, 1, 1);
    if (vault_state_ == 3 && ((now / 450) & 1) == 0) {
        int dx = wg.x + 12 + text_width(st, 1) + 3;
        fill_rect(dx, ty + 2, 2, 3, 1);
    }
}

void draw_speed_graph_widget(const Widget& wg, uint32_t now) {
    if (wg.w < 6 || wg.h < 5) return;
    int base_y = wg.y + wg.h - 1;
    int graph_h = wg.h - 2;
    if (graph_h < 2) graph_h = 2;

    // Subtle telemetry scope corner ticks & baseline
    put_pixel(wg.x, wg.y, 1);
    put_pixel(wg.x + 1, wg.y, 1);
    put_pixel(wg.x, wg.y + 1, 1);
    put_pixel(wg.x + wg.w - 1, wg.y, 1);
    put_pixel(wg.x + wg.w - 2, wg.y, 1);
    put_pixel(wg.x + wg.w - 1, wg.y + 1, 1);
    for (int xx = wg.x; xx < wg.x + wg.w; xx += 2) put_pixel(xx, base_y, 1);
    if (wg.h >= 12) {
        int mid_y = wg.y + wg.h / 2;
        for (int xx = wg.x + 2; xx < wg.x + wg.w - 2; xx += 6) put_pixel(xx, mid_y, 1);
    }

    if (hist_count_ == 0) return;

    uint32_t max_v = 16384;
    for (int i = 0; i < hist_count_; ++i) {
        if (hist_read_[i] > max_v) max_v = hist_read_[i];
        if (hist_write_[i] > max_v) max_v = hist_write_[i];
    }
    max_v = (max_v + 8191UL) & ~8191UL;

    // READ history: filled vertical bars
    for (int col = 0; col < wg.w; ++col) {
        int from_end = static_cast<int>((static_cast<uint64_t>(wg.w - 1 - col) * hist_count_) / wg.w);
        if (from_end >= hist_count_) continue;
        int idx = (static_cast<int>(hist_head_) - 1 - from_end + 64) % 64;
        uint32_t v = hist_read_[idx];
        int hh = static_cast<int>((static_cast<uint64_t>(v) * graph_h) / max_v);
        if (hh > graph_h) hh = graph_h;
        if (hh > 0) draw_vline(wg.x + col, base_y - hh, hh, 1);
    }

    // WRITE history: XOR line so it stays visible over the read bars
    bool have_prev = false;
    int prev_x = 0, prev_y = 0;
    for (int col = 0; col < wg.w; ++col) {
        int from_end = static_cast<int>((static_cast<uint64_t>(wg.w - 1 - col) * hist_count_) / wg.w);
        if (from_end >= hist_count_) continue;
        int idx = (static_cast<int>(hist_head_) - 1 - from_end + 64) % 64;
        uint32_t v = hist_write_[idx];
        int hh = static_cast<int>((static_cast<uint64_t>(v) * graph_h) / max_v);
        if (hh > graph_h) hh = graph_h;
        int px = wg.x + col;
        int py = base_y - hh;
        if (have_prev) {
            draw_line(prev_x, prev_y, px, py, 1, true);
        } else if (hh > 0) {
            xor_pixel(px, py);
        }
        prev_x = px; prev_y = py; have_prev = true;
    }

    // Subtle sweep cursor when active
    if (read_bps_ > 512 || write_bps_ > 512) {
        int scan_x = wg.x + static_cast<int>((now / 45) % wg.w);
        for (int yy = wg.y + 1; yy < base_y; yy += 3) {
            if ((fb_[(yy >> 3) * DISPLAY_WIDTH + scan_x] & (1u << (yy & 7))) == 0) {
                put_pixel(scan_x, yy, 1);
            }
        }
    }
}

uint8_t bg_fill_pattern(uint8_t mode, int x, int y) {
    switch (mode % 4) {
        case 1: return 1;                                    // Solid White (Lit)
        case 2: return ((x + y) & 1) == 0 ? 1 : 0;           // Checker 50%
        case 3: return ((x & 1) == 0 && (y & 1) == 0) ? 1 : 0; // Dots 25%
        default: return 0;                                   // Solid Black (Off)
    }
}

void draw_gallery_widget(const Widget& wg) {
    if (!gallery_frame_valid_) {
        draw_round_rect(wg.x, wg.y, wg.w, wg.h, 1);
        draw_text_align(wg.x, wg.y + (wg.h - 7) / 2, wg.w, "NO GIF", 1, 1, 1);
        return;
    }
    int fit = wg.p1 % 3;
    if (fit == 0) {
        for (int dy = 0; dy < wg.h; ++dy) {
            int sy = (dy * DISPLAY_HEIGHT) / wg.h;
            if (sy > 63) sy = 63;
            for (int dx = 0; dx < wg.w; ++dx) {
                int sx = (dx * DISPLAY_WIDTH) / wg.w;
                if (sx > 127) sx = 127;
                uint8_t bit = (gallery_frame_[(sy >> 3) * DISPLAY_WIDTH + sx] >> (sy & 7)) & 1;
                put_pixel(wg.x + dx, wg.y + dy, bit);
            }
        }
    } else if (fit == 1) {
        float sx_scale = static_cast<float>(DISPLAY_WIDTH) / static_cast<float>(wg.w);
        float sy_scale = static_cast<float>(DISPLAY_HEIGHT) / static_cast<float>(wg.h);
        float scale = sx_scale > sy_scale ? sx_scale : sy_scale;
        float src_w = wg.w * scale;
        float src_h = wg.h * scale;
        float off_x = (DISPLAY_WIDTH - src_w) * 0.5f;
        float off_y = (DISPLAY_HEIGHT - src_h) * 0.5f;
        for (int dy = 0; dy < wg.h; ++dy) {
            int sy = static_cast<int>(off_y + dy * scale);
            if (sy < 0) sy = 0; if (sy > 63) sy = 63;
            for (int dx = 0; dx < wg.w; ++dx) {
                int sx = static_cast<int>(off_x + dx * scale);
                if (sx < 0) sx = 0; if (sx > 127) sx = 127;
                uint8_t bit = (gallery_frame_[(sy >> 3) * DISPLAY_WIDTH + sx] >> (sy & 7)) & 1;
                put_pixel(wg.x + dx, wg.y + dy, bit);
            }
        }
    } else {
        // contain: letterboxed with configurable background fill (wg.p2)
        float scale_x = static_cast<float>(wg.w) / DISPLAY_WIDTH;
        float scale_y = static_cast<float>(wg.h) / DISPLAY_HEIGHT;
        float scale = scale_x < scale_y ? scale_x : scale_y;
        int dw = static_cast<int>(DISPLAY_WIDTH * scale);
        int dh = static_cast<int>(DISPLAY_HEIGHT * scale);
        if (dw < 1) dw = 1;
        if (dh < 1) dh = 1;
        int ox = (wg.w - dw) / 2;
        int oy = (wg.h - dh) / 2;
        for (int dy = 0; dy < wg.h; ++dy) {
            for (int dx = 0; dx < wg.w; ++dx) {
                if (dx >= ox && dx < ox + dw && dy >= oy && dy < oy + dh) {
                    int sx = ((dx - ox) * DISPLAY_WIDTH) / dw;
                    int sy = ((dy - oy) * DISPLAY_HEIGHT) / dh;
                    if (sx > 127) sx = 127;
                    if (sy > 63) sy = 63;
                    uint8_t bit = (gallery_frame_[(sy >> 3) * DISPLAY_WIDTH + sx] >> (sy & 7)) & 1;
                    put_pixel(wg.x + dx, wg.y + dy, bit);
                } else {
                    put_pixel(wg.x + dx, wg.y + dy, bg_fill_pattern(wg.p2, wg.x + dx, wg.y + dy));
                }
            }
        }
    }
}

void draw_custom_text_widget(const Widget& wg, uint32_t now) {
    if (wg.text[0] == '\0') return;
    int scale = (wg.p2 >= 1) ? 2 : 1;
    int align = wg.p1 % 3;
    int tw = text_width(wg.text, scale);
    int th = 7 * scale;
    int ty = wg.y + (wg.h - th) / 2;
    if (tw <= wg.w) {
        draw_text_align(wg.x, ty, wg.w, wg.text, 1, scale, align);
    } else {
        int span = tw + 12 * scale;
        int off = static_cast<int>((now / 30) % span);
        draw_text(wg.x - off, ty, wg.text, 1, scale);
        draw_text(wg.x - off + span, ty, wg.text, 1, scale);
    }
}

void draw_space_ring_widget(const Widget& wg, uint32_t now) {
    (void)now;
    int cx = wg.x + wg.w / 2;
    int cy = wg.y + wg.h / 2;
    int r = (wg.w < wg.h ? wg.w : wg.h) / 2 - 2;
    if (r < 5) {
        char pct[8];
        if (sd_present_) snprintf(pct, sizeof(pct), "%u%%", static_cast<unsigned>(used_percent()));
        else snprintf(pct, sizeof(pct), "--");
        draw_text_align(wg.x, wg.y + (wg.h - 7) / 2, wg.w, pct, 1, 1, 1);
        return;
    }
    float frac = sd_present_ ? static_cast<float>(used_percent()) / 100.0f : 0.0f;
    if (frac > 1.0f) frac = 1.0f;
    int thick = r >= 18 ? 3 : 2;
    int steps = r * 8;
    for (int i = 0; i < steps; ++i) {
        float a = -1.5707963f + 6.2831853f * static_cast<float>(i) / static_cast<float>(steps);
        float ca = cosf(a), sa = sinf(a);
        bool active = (static_cast<float>(i) / static_cast<float>(steps) <= frac);
        if (!active && (i & 1)) continue;
        for (int d = 0; d < thick; ++d) {
            int rr = r - d;
            put_pixel(cx + static_cast<int>(lroundf(ca * rr)),
                      cy + static_cast<int>(lroundf(sa * rr)), 1);
        }
    }
    char pct[8];
    if (sd_present_) snprintf(pct, sizeof(pct), "%u%%", static_cast<unsigned>(used_percent()));
    else snprintf(pct, sizeof(pct), "--");
    int scale = (r >= 18 && wg.h >= 48) ? 2 : 1;
    int tw = text_width(pct, scale);
    if (tw <= r * 2 - 4) {
        draw_text_align(wg.x, cy - (7 * scale) / 2, wg.w, pct, 1, scale, 1);
    }
}

void draw_system_info_widget(const Widget& wg, uint32_t now) {
    if (wg.p1 % 2 == 0) {
        draw_text(wg.x, wg.y, "FW 2.4.2", 1, 1);
        if (wg.h >= 16) {
            draw_text(wg.x, wg.y + 9, host_connected_ ? "HOST ONLINE" : "HOST OFFLINE", 1, 1);
        }
    } else {
        uint32_t sec = now / 1000UL;
        uint32_t hh = sec / 3600UL;
        uint32_t mm = (sec / 60UL) % 60UL;
        uint32_t ss = sec % 60UL;
        char line[24];
        snprintf(line, sizeof(line), "UP %02lu:%02lu:%02lu",
                 static_cast<unsigned long>(hh % 100UL),
                 static_cast<unsigned long>(mm),
                 static_cast<unsigned long>(ss));
        draw_text(wg.x, wg.y + (wg.h - 7) / 2, line, 1, 1);
    }
}

void draw_big_value_widget(const Widget& wg, uint32_t now) {
    (void)now;
    char val[16];
    switch (wg.p1 % 4) {
        case 0:
            if (sd_present_) snprintf(val, sizeof(val), "%u%%", static_cast<unsigned>(100UL - used_percent()));
            else snprintf(val, sizeof(val), "--");
            break;
        case 1:
            fmt_speed(read_bps_, val, sizeof(val));
            break;
        case 2:
            fmt_speed(write_bps_, val, sizeof(val));
            break;
        default: {
            uint64_t free_bytes = sd_total_ > sd_used_ ? sd_total_ - sd_used_ : 0;
            fmt_size(free_bytes, val, sizeof(val));
            break;
        }
    }
    int scale = static_cast<int>(wg.p2) + 1;
    if (scale < 1) scale = 1;
    if (scale > 3) scale = 3;
    while (scale > 1 && text_width(val, scale) > wg.w) scale--;
    draw_text_align(wg.x, wg.y + (wg.h - 7 * scale) / 2, wg.w, val, 1, scale, 1);
}

void draw_widget(const Widget& wg, uint32_t now) {
    if (wg.type == DW_NONE || wg.w < 1 || wg.h < 1) return;
    set_clip(wg.x, wg.y, wg.w, wg.h);
    switch (wg.type) {
        case DW_HEADER:        draw_header_widget(wg, now); break;
        case DW_STORAGE_BAR:   draw_storage_bar_widget(wg, now); break;
        case DW_STORAGE_TEXT:  draw_storage_text_widget(wg); break;
        case DW_SPEED_READ:    draw_speed_widget(wg, true, now); break;
        case DW_SPEED_WRITE:   draw_speed_widget(wg, false, now); break;
        case DW_VAULT_STATE:   draw_vault_state_widget(wg, now); break;
        case DW_SPEED_GRAPH:   draw_speed_graph_widget(wg, now); break;
        case DW_GALLERY:       draw_gallery_widget(wg); break;
        case DW_CUSTOM_TEXT:   draw_custom_text_widget(wg, now); break;
        case DW_SPACE_RING:    draw_space_ring_widget(wg, now); break;
        case DW_SYSTEM_INFO:   draw_system_info_widget(wg, now); break;
        case DW_BIG_VALUE:     draw_big_value_widget(wg, now); break;
        default: break;
    }
    reset_clip();
}

bool dashboard_has_gallery_widget() {
    for (int i = 0; i < cfg_.widget_count; ++i) {
        if (cfg_.widgets[i].type == DW_GALLERY) return true;
    }
    return false;
}

void render_toast_overlay(uint32_t now) {
    if (toast_until_ms_ == 0 || static_cast<int32_t>(toast_until_ms_ - now) <= 0) {
        toast_until_ms_ = 0;
        return;
    }
    int box_w = 114;
    int box_h = toast_sub_[0] != '\0' ? 36 : 26;
    int bx = (DISPLAY_WIDTH - box_w) / 2;
    int by = (DISPLAY_HEIGHT - box_h) / 2;
    // Clear dark margin around modal card so it pops cleanly over any dashboard
    fill_round_rect(bx - 2, by - 2, box_w + 4, box_h + 4, 0);
    draw_round_rect(bx, by, box_w, box_h, 1);
    draw_round_rect(bx + 2, by + 2, box_w - 4, box_h - 4, 1);

    int content_y = toast_sub_[0] != '\0' ? (by + 7) : (by + (box_h - 8) / 2);
    int tw = text_width(toast_title_, 1);
    int total_w = 11 + tw;
    int sx = bx + (box_w - total_w) / 2;
    draw_icon(sx, content_y, toast_icon_, 1, 1);
    draw_text(sx + 11, content_y + 1, toast_title_, 1, 1);
    if (toast_sub_[0] != '\0') {
        draw_text_align(bx + 4, by + 21, box_w - 8, toast_sub_, 1, 1, 1);
    }
}

void render_dashboard(uint32_t now, bool include_toast = true) {
    clear_fb();
    reset_clip();
    if (cfg_.widget_count == 0) {
        draw_round_rect(2, 2, DISPLAY_WIDTH - 4, DISPLAY_HEIGHT - 4, 1);
        draw_text_align(0, 11, DISPLAY_WIDTH, "ESP-VAULT", 1, 2, 1);
        char free_s[16];
        fmt_size(sd_total_ > sd_used_ ? sd_total_ - sd_used_ : 0, free_s, sizeof(free_s));
        char line[32];
        snprintf(line, sizeof(line), "%s  •  FREE %s", vault_state_short(), free_s);
        draw_text_align(0, 34, DISPLAY_WIDTH, line, 1, 1, 1);
        draw_text_align(0, 48, DISPLAY_WIDTH, host_connected_ ? "HOST ONLINE" : "HOST OFFLINE", 1, 1, 1);
    } else {
        for (int i = 0; i < cfg_.widget_count; ++i) {
            draw_widget(cfg_.widgets[i], now);
        }
    }
    if (include_toast) {
        render_toast_overlay(now);
    }
}

// ---------------------------------------------------------------------------
// Menu & Value Bar Page rendering
// ---------------------------------------------------------------------------
void menu_value(uint8_t idx, char* out, size_t n) {
    out[0] = '\0';
    switch (idx) {
        case 0: // Gallery
            if (asset_count_ == 0) snprintf(out, n, "NONE");
            else snprintf(out, n, "%u GIF", static_cast<unsigned>(asset_count_));
            break;
        case 1: { // Logs
            uint8_t errs = BoardLog::recent_error_count();
            uint8_t total = BoardLog::recent_count();
            if (errs > 0) snprintf(out, n, "%u ERR", static_cast<unsigned>(errs));
            else if (total == 0) snprintf(out, n, "EMPTY");
            else snprintf(out, n, "%u", static_cast<unsigned>(total));
            break;
        }
        case 2: // Lock Vault
            snprintf(out, n, vault_state_ == 3 ? "LOCK" : "SAFE");
            break;
        case 3: // Screensaver
            if (is_screensaver_enabled()) {
                snprintf(out, n, "ON %us", static_cast<unsigned>(cfg_.gallery_idle_sec));
            } else {
                snprintf(out, n, "OFF");
            }
            break;
        case 4: // Contrast
            snprintf(out, n, "%u%%", static_cast<unsigned>((contrast_level_index() + 1) * 20));
            break;
        case 5: // LED Bright
            snprintf(out, n, "%u%%", static_cast<unsigned>((Ws2812Strip::brightness_index() + 1) * 20));
            break;
        case 6: // Panel Type
            snprintf(out, n, cfg_.panel ? "SH1106" : "1306");
            break;
        case 7: // Flash Mode
            snprintf(out, n, "OTA");
            break;
        default:
            break;
    }
}

void draw_timeout_line(uint32_t now, uint32_t timeout_ms) {
    uint32_t elapsed = now - last_menu_input_ms_;
    if (elapsed >= timeout_ms) return;
    int rem_w = static_cast<int>(((timeout_ms - elapsed) * DISPLAY_WIDTH) / timeout_ms);
    if (rem_w > 0) {
        for (int x = 0; x < DISPLAY_WIDTH; x += 3) put_pixel(x, 11, 1);
        draw_hline(0, 11, rem_w, 1);
    }
}

void render_menu(uint32_t now) {
    clear_fb();
    reset_clip();

    // Rounded header bar
    fill_round_rect(0, 0, DISPLAY_WIDTH, 10, 1);
    draw_icon(3, 1, ICON_GEAR, 0, 1);
    char hdr_left[20];
    snprintf(hdr_left, sizeof(hdr_left), "MENU %u/%u",
             static_cast<unsigned>(menu_index_ + 1), static_cast<unsigned>(MENU_COUNT));
    draw_text(13, 2, hdr_left, 0, 1);

    // Live hold-to-confirm progress feedback
    uint32_t held_ms = 0;
    bool holding = LockButton::is_pressed_hold_ms(&held_ms) && held_ms >= 110;
    if (holding) {
        draw_text_align(0, 2, DISPLAY_WIDTH - 3, "HOLD...", 0, 1, 2);
    } else {
        draw_text_align(0, 2, DISPLAY_WIDTH - 3, "HOLD:OK", 0, 1, 2);
    }

    draw_timeout_line(now, MENU_TIMEOUT_MS);

    uint32_t since = now - menu_opened_ms_;
    int slide = (since < 140) ? static_cast<int>(14 * (140 - since) / 140) : 0;

    // 4 spacious 12px rows (y = 14, 26, 38, 50) + right scrollbar at x = 125..127
    const int row_w = DISPLAY_WIDTH - 6;
    for (uint8_t r = 0; r < MENU_VISIBLE_ROWS; ++r) {
        uint8_t idx = menu_scroll_ + r;
        if (idx >= MENU_COUNT) break;
        int y = 14 + r * 12;
        bool sel = (idx == menu_index_);
        int ox = slide;

        if (sel) {
            fill_round_rect(ox, y, row_w, 11, 1);
            // If user is currently holding the button, invert-wipe a progress bar across the row
            if (holding) {
                int hw = static_cast<int>((static_cast<uint64_t>(held_ms) * (row_w - 4)) / MENU_HOLD_TARGET_MS);
                if (hw > row_w - 4) hw = row_w - 4;
                if (hw > 0) {
                    draw_hline(ox + 2, y + 9, hw, 0);
                }
            }
            draw_icon(ox + 3, y + 1, kMenuIcons[idx], 0, 1);
            draw_text(ox + 14, y + 2, kMenuLabels[idx], 0, 1);
        } else {
            draw_icon(ox + 3, y + 1, kMenuIcons[idx], 1, 1);
            draw_text(ox + 14, y + 2, kMenuLabels[idx], 1, 1);
        }

        char val[16];
        menu_value(idx, val, sizeof(val));
        if (val[0] != '\0') {
            int vw = text_width(val, 1);
            int vx = ox + row_w - vw - 4;
            if (sel) {
                fill_round_rect(vx - 2, y + 1, vw + 5, 9, 0);
                draw_text(vx + 1, y + 2, val, 1, 1);
            } else {
                draw_text(vx, y + 2, val, 1, 1);
            }
        }
    }

    // Proportional scrollbar track on far right (x = 125..127, y = 14..61)
    int sb_y = 14, sb_h = 47;
    for (int yy = sb_y; yy < sb_y + sb_h; yy += 2) put_pixel(126, yy, 1);
    int thumb_h = (sb_h * MENU_VISIBLE_ROWS) / MENU_COUNT;
    if (thumb_h < 8) thumb_h = 8;
    int max_scroll = MENU_COUNT - MENU_VISIBLE_ROWS;
    int thumb_y = sb_y + (max_scroll > 0 ? ((sb_h - thumb_h) * menu_scroll_) / max_scroll : 0);
    fill_rect(125, thumb_y, 3, thumb_h, 1);
}

void render_value_adjust(uint32_t now) {
    clear_fb();
    reset_clip();

    const bool is_contrast = (adjust_target_ == AdjustTarget::Contrast);
    const uint8_t level_idx = is_contrast ? contrast_level_index() : Ws2812Strip::brightness_index();
    const uint8_t level_num = static_cast<uint8_t>(level_idx + 1); // 1..5
    const uint8_t pct = static_cast<uint8_t>(level_num * 20);
    const float target_frac = static_cast<float>(level_num) / 5.0f;

    // Smooth bar interpolation
    float diff = target_frac - adjust_anim_frac_;
    if (fabsf(diff) < 0.01f) {
        adjust_anim_frac_ = target_frac;
    } else {
        adjust_anim_frac_ += diff * 0.38f;
    }

    // Header
    fill_round_rect(0, 0, DISPLAY_WIDTH, 10, 1);
    draw_icon(3, 1, is_contrast ? ICON_CONTRAST : ICON_LED, 0, 1);
    draw_text(13, 2, is_contrast ? "OLED CONTRAST" : "LED BRIGHTNESS", 0, 1);
    draw_timeout_line(now, MENU_TIMEOUT_MS);

    // Large percentage + level badge
    char pct_str[12];
    snprintf(pct_str, sizeof(pct_str), "%u%%", static_cast<unsigned>(pct));
    draw_text(8, 16, pct_str, 1, 2);

    char lvl_str[16];
    snprintf(lvl_str, sizeof(lvl_str), "LVL %u/5", static_cast<unsigned>(level_num));
    int lw = text_width(lvl_str, 1);
    int pill_w = lw + 10;
    int pill_x = DISPLAY_WIDTH - pill_w - 8;
    draw_round_rect(pill_x, 18, pill_w, 11, 1);
    draw_text(pill_x + 5, 20, lvl_str, 1, 1);

    // Sleek 5-segment progress bar inside rounded capsule (y = 34..49)
    int bx = 6, by = 34, bw = 116, bh = 15;
    draw_round_rect(bx, by, bw, bh, 1);

    int inner_x = bx + 3;
    int inner_y = by + 3;
    int inner_w = bw - 6; // 110px -> 5 segments * 20px + 4 * 2px gaps = 108px (+1px margin)
    int inner_h = bh - 6; // 9px
    int seg_gap = 2;
    int seg_w = (inner_w - 4 * seg_gap) / 5; // 20px
    int start_x = inner_x + (inner_w - (5 * seg_w + 4 * seg_gap)) / 2;
    int anim_px = static_cast<int>(adjust_anim_frac_ * static_cast<float>(5 * seg_w) + 0.5f);

    int consumed = 0;
    for (int s = 0; s < 5; ++s) {
        int sx = start_x + s * (seg_w + seg_gap);
        // Subtle outline / stipple for empty segment
        for (int xx = sx + 1; xx < sx + seg_w - 1; xx += 2) {
            put_pixel(xx, inner_y, 1);
            put_pixel(xx, inner_y + inner_h - 1, 1);
        }
        put_pixel(sx, inner_y + inner_h / 2, 1);
        put_pixel(sx + seg_w - 1, inner_y + inner_h / 2, 1);

        int seg_fill = anim_px - consumed;
        if (seg_fill > seg_w) seg_fill = seg_w;
        if (seg_fill > 0) {
            fill_round_rect(sx, inner_y, seg_fill, inner_h, 1);
        }
        consumed += seg_w;
    }

    // Bottom hint strip (with hold-to-back progress indicator)
    uint32_t held_ms = 0;
    bool holding = LockButton::is_pressed_hold_ms(&held_ms) && held_ms >= 110;
    if (holding) {
        int hw = static_cast<int>((static_cast<uint64_t>(held_ms) * 116ULL) / MENU_HOLD_TARGET_MS);
        if (hw > 116) hw = 116;
        draw_text_align(0, 53, DISPLAY_WIDTH, "RETURNING TO MENU...", 1, 1, 1);
        draw_hline(6, 62, hw, 1);
    } else {
        draw_text(6, 54, "TAP: +20%", 1, 1);
        draw_text_align(0, 54, DISPLAY_WIDTH - 6, "HOLD: BACK", 1, 1, 2);
    }
}

void render_logs(uint32_t now) {
    clear_fb();
    reset_clip();

    uint8_t count = BoardLog::recent_count();
    if (count > 0 && log_cursor_ >= count) {
        log_cursor_ = 0;
    }

    // Header
    fill_round_rect(0, 0, DISPLAY_WIDTH, 10, 1);
    draw_icon(3, 1, ICON_LOG, 0, 1);
    char hdr[20];
    if (count > 0) {
        snprintf(hdr, sizeof(hdr), "LOGS %u/%u",
                 static_cast<unsigned>(log_cursor_ + 1), static_cast<unsigned>(count));
    } else {
        snprintf(hdr, sizeof(hdr), "LOGS 0/0");
    }
    draw_text(13, 2, hdr, 0, 1);

    BoardLogEntry entry;
    bool have_entry = (count > 0) && BoardLog::get_recent(log_cursor_, entry);
    if (have_entry) {
        char ts_str[16];
        fmt_log_time(entry, ts_str, sizeof(ts_str));
        draw_text_align(0, 2, DISPLAY_WIDTH - 3, ts_str, 0, 1, 2);
    }
    draw_timeout_line(now, LOGS_TIMEOUT_MS);

    if (!have_entry) {
        draw_round_rect(12, 20, DISPLAY_WIDTH - 24, 24, 1);
        draw_text_align(0, 28, DISPLAY_WIDTH, "NO LOGS YET", 1, 1, 1);
    } else {
        // Tag badge + error indicator
        char tag_lbl[16];
        if (entry.is_error) {
            snprintf(tag_lbl, sizeof(tag_lbl), "! %s", entry.tag);
            int bw = text_width(tag_lbl, 1) + 6;
            fill_round_rect(2, 14, bw, 10, 1);
            draw_text(5, 16, tag_lbl, 0, 1);
            draw_text_align(0, 16, DISPLAY_WIDTH - 8, "ERROR", 1, 1, 2);
        } else {
            snprintf(tag_lbl, sizeof(tag_lbl), "%s", entry.tag);
            int bw = text_width(tag_lbl, 1) + 6;
            draw_round_rect(2, 14, bw, 10, 1);
            draw_text(5, 16, tag_lbl, 1, 1);
        }

        // Wrapped message body (up to 3 crisp lines = ~60 chars)
        draw_wrapped_text(2, 26, DISPLAY_WIDTH - 9, 3, entry.msg, 1);

        // Proportional scrollbar on far right when multiple logs exist
        if (count > 1) {
            int sb_y = 14, sb_h = 37;
            for (int yy = sb_y; yy < sb_y + sb_h; yy += 2) put_pixel(126, yy, 1);
            int thumb_h = sb_h / count;
            if (thumb_h < 6) thumb_h = 6;
            int thumb_y = sb_y + ((sb_h - thumb_h) * log_cursor_) / (count - 1);
            fill_rect(125, thumb_y, 3, thumb_h, 1);
        }
    }

    // Bottom hint strip (with hold-to-exit progress indicator)
    uint32_t held_ms = 0;
    bool holding = LockButton::is_pressed_hold_ms(&held_ms) && held_ms >= 110;
    if (holding) {
        int hw = static_cast<int>((static_cast<uint64_t>(held_ms) * 116ULL) / MENU_HOLD_TARGET_MS);
        if (hw > 116) hw = 116;
        draw_text_align(0, 53, DISPLAY_WIDTH, "EXITING LOGS...", 1, 1, 1);
        draw_hline(6, 62, hw, 1);
    } else {
        draw_hline(2, 52, DISPLAY_WIDTH - 4, 1);
        draw_text(3, 55, "TAP: NEXT", 1, 1);
        draw_text_align(0, 55, DISPLAY_WIDTH - 3, "HOLD: EXIT", 1, 1, 2);
    }
}

void render_error_alert(uint32_t now) {
    clear_fb();
    reset_clip();

    // Crisp outer modal frame
    draw_round_rect(0, 0, DISPLAY_WIDTH, DISPLAY_HEIGHT, 1);

    // Inverted alert header with subtle blinking warning icon
    fill_round_rect(2, 2, DISPLAY_WIDTH - 4, 11, 1);
    if (((now / 450) & 1) == 0) {
        draw_icon(5, 3, ICON_ALERT, 0, 1);
    }
    char hdr[22];
    if (err_tag_[0] != '\0') {
        snprintf(hdr, sizeof(hdr), "ERROR: %s", err_tag_);
    } else {
        snprintf(hdr, sizeof(hdr), "DEVICE ERROR");
    }
    draw_text(16, 4, hdr, 0, 1);

    // Full wrapped error log message (up to 4 lines x 20 chars = 80 chars)
    draw_wrapped_text(4, 16, DISPLAY_WIDTH - 8, 4, err_msg_, 1);

    // Bottom dismiss prompt bar (stays until user presses the button)
    draw_hline(3, 52, DISPLAY_WIDTH - 6, 1);
    bool blink = ((now / 650) & 1) == 0;
    if (blink) {
        fill_round_rect(8, 54, DISPLAY_WIDTH - 16, 9, 1);
        draw_text_align(0, 55, DISPLAY_WIDTH, "PRESS BUTTON: OK", 0, 1, 1);
    } else {
        draw_text_align(0, 55, DISPLAY_WIDTH, "PRESS BUTTON: OK", 1, 1, 1);
    }
}

// ---------------------------------------------------------------------------
// Boot animation
// ---------------------------------------------------------------------------
void render_boot(uint32_t now) {
    clear_fb();
    reset_clip();
    uint32_t el = now - boot_start_ms_;
    if (el > BOOT_ANIM_MS) el = BOOT_ANIM_MS;

    float icon_p = static_cast<float>(el) / 360.0f;
    if (icon_p > 1.0f) icon_p = 1.0f;
    int reveal_h = static_cast<int>(24.0f * icon_p);
    if (reveal_h > 0) {
        set_clip(52, 4, 24, reveal_h);
        draw_icon(52, 4, ICON_SHIELD, 1, 3);
        reset_clip();
    }

    const char* title = "ESP-VAULT";
    int chars = 0;
    if (el > 200) {
        chars = static_cast<int>((el - 200) / 42);
        if (chars > 9) chars = 9;
    }
    int tx = (DISPLAY_WIDTH - text_width(title, 2)) / 2;
    for (int i = 0; i < chars; ++i) {
        draw_char(tx + i * 12, 33, title[i], 1, 2);
    }
    if (chars < 9 && ((now / 140) & 1) == 0) {
        fill_rect(tx + chars * 12, 34, 10, 12, 1);
    }
    if (el > 660) {
        const char* sub = "HARDWARE CRYPTO VAULT";
        draw_text_align(0, 51, DISPLAY_WIDTH, sub, 1, 1, 1);
    }
    if (el > 780) {
        int bar_x = 28, bar_w = 72, bar_y = 61;
        for (int i = 0; i < bar_w; i += 2) put_pixel(bar_x + i, bar_y, 1);
        int fill = static_cast<int>(((el - 780) * bar_w) / (BOOT_ANIM_MS - 780));
        if (fill > bar_w) fill = bar_w;
        fill_rect(bar_x, bar_y - 1, fill, 3, 1);
    }
}

// ---------------------------------------------------------------------------
// Flash Mode / OTA screen
// ---------------------------------------------------------------------------
void render_flash(uint32_t now) {
    clear_fb();
    reset_clip();
    fill_round_rect(0, 0, DISPLAY_WIDTH, 10, 1);
    draw_icon(3, 1, ICON_BOLT, 0, 1);
    draw_text(13, 2, "USB OTA FLASH", 0, 1);
    if ((now / 400) & 1) {
        draw_icon(DISPLAY_WIDTH - 11, 1, ICON_BOLT, 0, 1);
    }

    if (ota_active_ && ota_total_ > 0) {
        uint32_t pct = static_cast<uint32_t>((static_cast<uint64_t>(ota_written_) * 100ULL) / ota_total_);
        if (pct > 100) pct = 100;
        draw_icon(6, 16, ICON_BOLT, 1, 3);
        char line[24];
        snprintf(line, sizeof(line), "%u%%", static_cast<unsigned>(pct));
        draw_text_align(34, 14, 90, "WRITING FLASH", 1, 1, 0);
        draw_text_align(34, 25, 90, line, 1, 3, 0);
        int bx = 4, by = 51, bw = 120, bh = 10;
        draw_round_rect(bx, by, bw, bh, 1);
        int fill = static_cast<int>((static_cast<uint64_t>(bw - 4) * pct) / 100UL);
        for (int xx = 0; xx < fill; ++xx) {
            if (((xx + static_cast<int>(now / 60)) % 6) < 4) {
                draw_vline(bx + 2 + xx, by + 2, bh - 4, 1);
            }
        }
    } else {
        int bounce = static_cast<int>((sinf(static_cast<float>(now % 1200) * 0.0052359f) + 1.0f) * 2.0f);
        draw_icon(52, 14 - bounce / 2, ICON_BOLT, 1, 3);
        draw_text_align(0, 41, DISPLAY_WIDTH, "READY FOR FIRMWARE", 1, 1, 1);
        draw_text_align(0, 52, DISPLAY_WIDTH, "TAP BUTTON TO CANCEL", 1, 1, 1);
        int bar_x = 20, bar_w = 88, bar_y = 62;
        for (int i = 0; i < bar_w; i += 4) put_pixel(bar_x + i, bar_y, 1);
        int p = static_cast<int>((now / 12) % (bar_w + 12)) - 6;
        for (int i = 0; i < 10; ++i) {
            int x = p + i;
            if (x >= 0 && x < bar_w) draw_vline(bar_x + x, bar_y - 1, 3, 1);
        }
    }
}

// ---------------------------------------------------------------------------
// Gallery fullscreen rendering & playback
// ---------------------------------------------------------------------------
void render_gallery_full() {
    clear_fb();
    reset_clip();
    if (gallery_frame_valid_) {
        memcpy(fb_, gallery_frame_, FB_SIZE);
    } else {
        draw_round_rect(8, 16, DISPLAY_WIDTH - 16, 32, 1);
        draw_text_align(0, 28, DISPLAY_WIDTH, "NO GALLERY GIFS", 1, 1, 1);
    }
}

// ---------------------------------------------------------------------------
// Gallery file management
// ---------------------------------------------------------------------------
void close_gallery_file() {
    if (gallery_file_open_) {
        gallery_file_.close();
        gallery_file_open_ = false;
    }
    gallery_asset_idx_ = -1;
    gallery_frame_valid_ = false;
}

bool open_gallery_asset(int idx) {
    close_gallery_file();
    if (idx < 0 || idx >= asset_count_) return false;
    char path[64];
    snprintf(path, sizeof(path), "/gallery/%s", assets_[idx].name);
    File f = LittleFS.open(path, "r");
    if (!f) return false;
    uint8_t hdr[GALLERY_HEADER_SIZE];
    if (f.read(hdr, GALLERY_HEADER_SIZE) != GALLERY_HEADER_SIZE ||
        memcmp(hdr, "EVG1", 4) != 0) {
        f.close();
        return false;
    }
    uint16_t frames = static_cast<uint16_t>(hdr[4] | (hdr[5] << 8));
    uint8_t fps = hdr[6];
    uint16_t fbytes = static_cast<uint16_t>(hdr[8] | (hdr[9] << 8));
    if (frames == 0 || fbytes != GALLERY_FRAME_BYTES) {
        f.close();
        return false;
    }
    gallery_file_ = f;
    gallery_file_open_ = true;
    gallery_asset_idx_ = idx;
    gallery_frames_ = frames;
    gallery_fps_ = (fps >= 1 && fps <= 15) ? fps : 8;
    gallery_cur_frame_ = 0;
    uint32_t now = millis();
    gallery_next_frame_ms_ = now;
    gallery_asset_start_ms_ = now;
    return true;
}

bool load_gallery_frame(uint16_t frame_idx) {
    if (!gallery_file_open_) return false;
    uint32_t off = GALLERY_HEADER_SIZE + static_cast<uint32_t>(frame_idx) * GALLERY_FRAME_BYTES;
    if (!gallery_file_.seek(off)) {
        gallery_frame_valid_ = false;
        return false;
    }
    int n = gallery_file_.read(gallery_frame_, GALLERY_FRAME_BYTES);
    gallery_frame_valid_ = (n == GALLERY_FRAME_BYTES);
    if (gallery_frame_valid_) gallery_seq_++;
    return gallery_frame_valid_;
}

void gallery_step(uint32_t now, bool force) {
    if (asset_count_ == 0) {
        close_gallery_file();
        return;
    }
    if (!gallery_file_open_ || gallery_asset_idx_ < 0 || gallery_asset_idx_ >= asset_count_) {
        if (!open_gallery_asset(0)) {
            close_gallery_file();
            return;
        }
        force = true;
    }
    if (!force && static_cast<int32_t>(now - gallery_next_frame_ms_) < 0) return;

    if (!force) {
        uint32_t frame_ms = 1000UL / (gallery_fps_ ? gallery_fps_ : 8);
        uint32_t dur = static_cast<uint32_t>(gallery_frames_) * frame_ms;
        if (dur < 2500UL) dur = 2500UL;
        uint16_t next_frame = static_cast<uint16_t>(gallery_cur_frame_ + 1);
        if (next_frame >= gallery_frames_) {
            if (static_cast<uint32_t>(now - gallery_asset_start_ms_) >= dur && asset_count_ > 1) {
                int next_asset = (gallery_asset_idx_ + 1) % asset_count_;
                open_gallery_asset(next_asset);
            } else {
                gallery_cur_frame_ = 0;
            }
        } else {
            gallery_cur_frame_ = next_frame;
        }
    }
    uint8_t fps = gallery_fps_ ? gallery_fps_ : 8;
    load_gallery_frame(gallery_cur_frame_);
    gallery_next_frame_ms_ = now + 1000UL / fps;
}

void refresh_assets_impl() {
    close_gallery_file();
    asset_count_ = 0;
    if (!fs_ok_) return;
    File dir = LittleFS.open("/gallery");
    if (!dir || !dir.isDirectory()) {
        if (dir) dir.close();
        return;
    }
    File e = dir.openNextFile();
    while (e && asset_count_ < DISPLAY_MAX_ASSETS) {
        if (!e.isDirectory()) {
            String raw_name = e.name();
            int slash = raw_name.lastIndexOf('/');
            String n = (slash >= 0) ? raw_name.substring(slash + 1) : raw_name;
            if (n.endsWith(".evg") && n.length() > 4 && n.length() <= 31) {
                uint8_t hdr[GALLERY_HEADER_SIZE];
                if (e.seek(0) && e.read(hdr, GALLERY_HEADER_SIZE) == GALLERY_HEADER_SIZE &&
                    memcmp(hdr, "EVG1", 4) == 0) {
                    uint16_t frames = static_cast<uint16_t>(hdr[4] | (hdr[5] << 8));
                    uint8_t fps = hdr[6];
                    uint16_t fbytes = static_cast<uint16_t>(hdr[8] | (hdr[9] << 8));
                    if (frames > 0 && fbytes == GALLERY_FRAME_BYTES) {
                        GalleryAsset& a = assets_[asset_count_];
                        memset(&a, 0, sizeof(a));
                        strncpy(a.name, n.c_str(), sizeof(a.name) - 1);
                        a.size = e.size();
                        a.frames = frames;
                        a.fps = (fps >= 1 && fps <= 15) ? fps : 8;
                        asset_count_++;
                    }
                }
            }
        }
        e.close();
        e = dir.openNextFile();
    }
    dir.close();
    gallery_asset_idx_ = -1;
    gallery_frame_valid_ = false;
}

bool valid_asset_name(const uint8_t* name, uint16_t len) {
    if (!name || len < 5 || len > 31) return false;
    for (uint16_t i = 0; i < len; ++i) {
        char c = static_cast<char>(name[i]);
        bool ok = (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                  (c >= '0' && c <= '9') || c == '_' || c == '-' || c == '.';
        if (!ok) return false;
    }
    if (name[0] == '.') return false;
    if (name[len - 4] != '.' || name[len - 3] != 'e' || name[len - 2] != 'v' || name[len - 1] != 'g') return false;
    for (uint16_t i = 0; i + 1 < len; ++i) {
        if (name[i] == '.' && name[i + 1] == '.') return false;
    }
    return true;
}

void cycle_contrast() {
    uint8_t next_idx = static_cast<uint8_t>((contrast_level_index() + 1) % 5);
    cfg_.contrast = kContrastLevels[next_idx];
    panel_apply_contrast();
    save_config();
    dirty_ = true;
}

void toggle_screensaver_setting() {
    if (cfg_.flags & DISPLAY_FLAG_NO_SCREENSAVER) {
        cfg_.flags &= static_cast<uint8_t>(~DISPLAY_FLAG_NO_SCREENSAVER);
        if (cfg_.gallery_idle_sec == 0) {
            cfg_.gallery_idle_sec = 20;
        }
    } else {
        cfg_.flags |= DISPLAY_FLAG_NO_SCREENSAVER;
    }
    save_config();
    dirty_ = true;
}

void toggle_panel_type() {
    cfg_.panel = cfg_.panel ? 0 : 1;
    save_config();
    if (panel_present_) panel_init();
    dirty_ = true;
}

void ensure_menu_scroll() {
    if (menu_index_ < menu_scroll_) menu_scroll_ = menu_index_;
    if (menu_index_ >= menu_scroll_ + MENU_VISIBLE_ROWS) {
        menu_scroll_ = static_cast<uint8_t>(menu_index_ - (MENU_VISIBLE_ROWS - 1));
    }
}

void open_value_adjust_page(AdjustTarget target, uint32_t now) {
    adjust_target_ = target;
    uint8_t idx = (target == AdjustTarget::Contrast)
        ? contrast_level_index()
        : Ws2812Strip::brightness_index();
    adjust_anim_frac_ = static_cast<float>(idx + 1) / 5.0f;
    mode_ = Mode::ValueAdjust;
    last_menu_input_ms_ = now;
    last_activity_ms_ = now;
    dirty_ = true;
}

void sample_speeds(uint32_t now) {
    if (last_speed_ms_ == 0) {
        last_speed_ms_ = now;
        last_rx_count_ = io_counters().rx_bytes;
        last_tx_count_ = io_counters().tx_bytes;
        return;
    }
    uint32_t dt = now - last_speed_ms_;
    if (dt < 200) return;
    uint32_t rx = io_counters().rx_bytes;
    uint32_t tx = io_counters().tx_bytes;
    uint32_t drx = rx - last_rx_count_;
    uint32_t dtx = tx - last_tx_count_;
    last_rx_count_ = rx;
    last_tx_count_ = tx;
    last_speed_ms_ = now;
    uint32_t rx_bps = static_cast<uint32_t>((static_cast<uint64_t>(drx) * 1000ULL) / dt);
    uint32_t tx_bps = static_cast<uint32_t>((static_cast<uint64_t>(dtx) * 1000ULL) / dt);
    read_bps_ = (read_bps_ + 2UL * tx_bps) / 3UL;
    write_bps_ = (write_bps_ + 2UL * rx_bps) / 3UL;
    hist_read_[hist_head_] = read_bps_;
    hist_write_[hist_head_] = write_bps_;
    hist_head_ = static_cast<uint8_t>((hist_head_ + 1) % 64);
    if (hist_count_ < 64) hist_count_++;
}

void render_current(uint32_t now) {
    if (boot_active_) {
        render_boot(now);
    } else if (flash_screen_) {
        render_flash(now);
    } else if (mode_ == Mode::ErrorAlert) {
        render_error_alert(now);
    } else if (mode_ == Mode::Menu) {
        render_menu(now);
    } else if (mode_ == Mode::ValueAdjust) {
        render_value_adjust(now);
    } else if (mode_ == Mode::Logs) {
        render_logs(now);
    } else if (mode_ == Mode::Gallery) {
        render_gallery_full();
    } else {
        render_dashboard(now, true);
    }
}

} // namespace

// ===========================================================================
// Display public API
// ===========================================================================
void Display::init() {
    memset(hist_read_, 0, sizeof(hist_read_));
    memset(hist_write_, 0, sizeof(hist_write_));
    hist_head_ = 0;
    hist_count_ = 0;
    default_config();
    // Allow up to 8 concurrent open files so active slideshow + VFS existence checks never collide
    fs_ok_ = LittleFS.begin(true, "/littlefs", 4, "spiffs");
    if (fs_ok_) {
        LittleFS.mkdir("/display");
        LittleFS.mkdir("/gallery");
        load_config();
        refresh_assets_impl();
    }
    memset(fb_, 0, FB_SIZE);
    memset(shadow_, 0, FB_SIZE);
    close_gallery_file();

    pinMode(DISPLAY_SDA_PIN, INPUT_PULLUP);
    pinMode(DISPLAY_SCL_PIN, INPUT_PULLUP);
    Wire.begin(DISPLAY_SDA_PIN, DISPLAY_SCL_PIN, 400000);
    Wire.setTimeOut(50);
    i2c_started_ = true;
    panel_present_ = probe_panel();
    if (panel_present_) {
        panel_init();
    }

    initialized_ = true;
    mode_ = Mode::Dashboard;
    boot_active_ = true;
    boot_start_ms_ = millis();
    last_activity_ms_ = boot_start_ms_;
    last_menu_input_ms_ = boot_start_ms_;
    last_speed_ms_ = 0;
    last_render_ms_ = 0;
    last_tick_ms_ = boot_start_ms_;
    toast_until_ms_ = 0;
    err_pending_ = false;
    err_tag_[0] = '\0';
    err_msg_[0] = '\0';
    log_cursor_ = 0;
    BoardLog::set_error_hook(Display::show_error_log);
    dirty_ = true;
    full_flush_needed_ = true;
}

void Display::tick(bool io_active) {
    if (!initialized_) return;
    uint32_t now = millis();
    if (now - last_tick_ms_ < 2) return;
    last_tick_ms_ = now;

    sample_speeds(now);
    if (read_bps_ > 2000UL || write_bps_ > 2000UL) {
        last_activity_ms_ = now;
    }

    // Boot animation end
    if (boot_active_ && (now - boot_start_ms_) >= BOOT_ANIM_MS) {
        boot_active_ = false;
        mode_ = err_pending_ ? Mode::ErrorAlert : Mode::Dashboard;
        last_activity_ms_ = now;
        dirty_ = true;
    }

    if (!panel_present_) return;

    // Auto-close Menu / Value Bar after 10s, Logs after 30s (ErrorAlert stays until button press!)
    if (!boot_active_ && !flash_screen_) {
        if ((mode_ == Mode::Menu || mode_ == Mode::ValueAdjust) &&
            static_cast<uint32_t>(now - last_menu_input_ms_) >= MENU_TIMEOUT_MS) {
            mode_ = Mode::Dashboard;
            last_activity_ms_ = now;
            dirty_ = true;
        } else if (mode_ == Mode::Logs &&
                   static_cast<uint32_t>(now - last_menu_input_ms_) >= LOGS_TIMEOUT_MS) {
            mode_ = Mode::Dashboard;
            last_activity_ms_ = now;
            dirty_ = true;
        }
    }

    // Expire toast overlay cleanly
    if (toast_until_ms_ != 0 && static_cast<int32_t>(toast_until_ms_ - now) <= 0) {
        toast_until_ms_ = 0;
        dirty_ = true;
    }

    // Gallery frame advancement when visible (fullscreen or widget)
    if (!boot_active_ && !flash_screen_ && asset_count_ > 0) {
        bool need_gallery = (mode_ == Mode::Gallery) ||
                            (mode_ == Mode::Dashboard && dashboard_has_gallery_widget());
        if (need_gallery) {
            uint32_t before = gallery_seq_;
            gallery_step(now, false);
            if (gallery_seq_ != before) dirty_ = true;
        }
    }

    // Idle -> gallery slideshow (only when enabled in settings and assets exist)
    if (!boot_active_ && !flash_screen_ && mode_ == Mode::Dashboard &&
        is_screensaver_enabled() && asset_count_ > 0) {
        uint32_t idle_ms = static_cast<uint32_t>(cfg_.gallery_idle_sec) * 1000UL;
        if (static_cast<uint32_t>(now - last_activity_ms_) >= idle_ms) {
            mode_ = Mode::Gallery;
            dirty_ = true;
        }
    }
    if (mode_ == Mode::Gallery && asset_count_ == 0) {
        mode_ = Mode::Dashboard;
        dirty_ = true;
    }

    bool should_render = false;
    if (boot_active_) {
        should_render = (now - last_render_ms_) >= 45;
    } else if (flash_screen_) {
        should_render = (now - last_render_ms_) >= 50;
    } else if (mode_ == Mode::Menu || mode_ == Mode::ValueAdjust || mode_ == Mode::Logs || mode_ == Mode::ErrorAlert) {
        should_render = (now - last_render_ms_) >= 45 || dirty_;
    } else if (mode_ == Mode::Gallery) {
        if (gallery_seq_ != last_rendered_gallery_seq_ || dirty_) {
            if ((now - last_render_ms_) >= 40 || dirty_) should_render = true;
        }
    } else {
        uint32_t dash_interval = io_active ? 160UL : 66UL;
        should_render = (now - last_render_ms_) >= dash_interval || dirty_;
    }

    if (should_render) {
        render_current(now);
        flush_fb(false);
        last_render_ms_ = now;
        last_rendered_gallery_seq_ = gallery_seq_;
        dirty_ = false;
    }
}

bool Display::is_present() {
    return panel_present_;
}

void Display::before_sd_init() {
    // GPIO13 is microSD DAT3 in 4-bit mode and must be HIGH during CMD0 so the card
    // enters SD mode; the OLED SDA may be on GPIO13, so release I2C for the SD init.
    if (initialized_ && i2c_started_) {
        Wire.end();
        i2c_started_ = false;
    }
    pinMode(13, INPUT_PULLUP);
}

void Display::after_sd_init() {
    if (initialized_ && !i2c_started_) {
        Wire.begin(DISPLAY_SDA_PIN, DISPLAY_SCL_PIN, 400000);
        Wire.setTimeOut(50);
        i2c_started_ = true;
        if (panel_present_) panel_init();
        dirty_ = true;
        full_flush_needed_ = true;
    }
}

bool Display::menu_active() {
    return initialized_ && panel_present_ &&
           (mode_ == Mode::Menu || mode_ == Mode::ValueAdjust ||
            mode_ == Mode::Logs || mode_ == Mode::ErrorAlert);
}

bool Display::captures_rapid_clicks() {
    return initialized_ && panel_present_ && !flash_screen_ &&
           (boot_active_ || mode_ == Mode::Menu || mode_ == Mode::ValueAdjust ||
            mode_ == Mode::Logs || mode_ == Mode::ErrorAlert || mode_ == Mode::Gallery);
}

bool Display::gallery_active() {
    return initialized_ && panel_present_ && mode_ == Mode::Gallery;
}

void Display::show_error_log(const char* tag, const char* msg) {
    if (!initialized_ || !panel_present_) return;
    strncpy(err_tag_, tag ? tag : "ERR", sizeof(err_tag_) - 1);
    err_tag_[sizeof(err_tag_) - 1] = '\0';
    strncpy(err_msg_, msg ? msg : "Unknown error", sizeof(err_msg_) - 1);
    err_msg_[sizeof(err_msg_) - 1] = '\0';
    err_pending_ = true;
    last_activity_ms_ = millis();
    if (!boot_active_ && !flash_screen_) {
        mode_ = Mode::ErrorAlert;
    }
    dirty_ = true;
}

Display::Action Display::on_single_click() {
    if (!initialized_ || !panel_present_) return Action::None;
    uint32_t now = millis();
    last_activity_ms_ = now;
    toast_until_ms_ = 0;
    dirty_ = true;
    if (flash_screen_) return Action::None;

    if (boot_active_) {
        boot_active_ = false;
        mode_ = err_pending_ ? Mode::ErrorAlert : Mode::Dashboard;
        return Action::None;
    }

    // Dismiss blocking Error Alert window on button press
    if (mode_ == Mode::ErrorAlert) {
        err_pending_ = false;
        mode_ = Mode::Dashboard;
        return Action::None;
    }

    // Pressing button during screensaver returns to the main Dashboard screen (NOT Menu!)
    if (mode_ == Mode::Gallery) {
        mode_ = Mode::Dashboard;
        return Action::None;
    }

    // In Logs viewer: short click scrolls to the next log entry
    if (mode_ == Mode::Logs) {
        last_menu_input_ms_ = now;
        uint8_t count = BoardLog::recent_count();
        if (count > 0) {
            log_cursor_ = static_cast<uint8_t>((log_cursor_ + 1) % count);
        }
        return Action::None;
    }

    // On Value Bar page: short click steps the value and keeps the bar open
    if (mode_ == Mode::ValueAdjust) {
        last_menu_input_ms_ = now;
        if (adjust_target_ == AdjustTarget::Contrast) {
            cycle_contrast();
        } else {
            Ws2812Strip::cycle_brightness();
        }
        return Action::None;
    }

    // In Menu: short click moves to the next item immediately
    if (mode_ == Mode::Menu) {
        last_menu_input_ms_ = now;
        menu_index_ = static_cast<uint8_t>((menu_index_ + 1) % MENU_COUNT);
        ensure_menu_scroll();
        return Action::None;
    }

    // From Dashboard: open Menu
    mode_ = Mode::Menu;
    menu_index_ = 0;
    menu_scroll_ = 0;
    menu_opened_ms_ = now;
    last_menu_input_ms_ = now;
    return Action::None;
}

Display::Action Display::on_hold_1s() {
    if (!initialized_ || !panel_present_) return Action::None;
    uint32_t now = millis();
    last_activity_ms_ = now;
    last_menu_input_ms_ = now;
    dirty_ = true;
    if (boot_active_ || flash_screen_) return Action::None;

    // Dismiss Error Alert on hold as well
    if (mode_ == Mode::ErrorAlert) {
        err_pending_ = false;
        mode_ = Mode::Dashboard;
        return Action::None;
    }

    // Holding during screensaver also wakes cleanly to the main Dashboard
    if (mode_ == Mode::Gallery) {
        mode_ = Mode::Dashboard;
        return Action::None;
    }

    // Holding in Logs viewer exits Logs back to the main Dashboard
    if (mode_ == Mode::Logs) {
        mode_ = Mode::Dashboard;
        return Action::None;
    }

    // Holding on Value Bar page returns back to Menu
    if (mode_ == Mode::ValueAdjust) {
        mode_ = Mode::Menu;
        menu_opened_ms_ = now - 200; // skip slide-in animation on back
        return Action::None;
    }

    if (mode_ != Mode::Menu) return Action::None;

    switch (menu_index_) {
        case 0: // Gallery
            if (asset_count_ > 0) {
                mode_ = Mode::Gallery;
                gallery_asset_idx_ = -1;
                gallery_step(now, true);
            } else {
                mode_ = Mode::Dashboard;
                show_toast(ICON_IMAGE, "GALLERY EMPTY", "UPLOAD VIA PC APP", 1400);
            }
            return Action::None;
        case 1: // Logs
            mode_ = Mode::Logs;
            log_cursor_ = 0;
            last_menu_input_ms_ = now;
            return Action::None;
        case 2: // Lock Vault
            mode_ = Mode::Dashboard;
            return Action::LockVault;
        case 3: // Screensaver auto-open toggle
            toggle_screensaver_setting();
            return Action::None;
        case 4: // Contrast -> open dedicated Value Bar page
            open_value_adjust_page(AdjustTarget::Contrast, now);
            return Action::None;
        case 5: // LED Bright -> open dedicated Value Bar page
            open_value_adjust_page(AdjustTarget::LedBrightness, now);
            return Action::None;
        case 6: // Panel Type
            toggle_panel_type();
            return Action::None;
        case 7: // Flash Mode
            mode_ = Mode::Dashboard;
            return Action::EnterFlashMode;
        case 8: // Exit
            mode_ = Mode::Dashboard;
            return Action::None;
    }
    return Action::None;
}

void Display::on_double_click(bool vault_unlocked) {
    if (!initialized_ || !panel_present_) return;
    last_activity_ms_ = millis();
    if (mode_ == Mode::Dashboard && vault_unlocked) {
        show_toast(ICON_LOCK, "3x CLICK TO LOCK", "PRESS 3 TIMES", 1100);
    }
}

void Display::on_triple_click_lock(bool was_unlocked) {
    if (!initialized_) return;
    uint32_t now = millis();
    last_activity_ms_ = now;
    mode_ = Mode::Dashboard;
    if (panel_present_) {
        show_toast(
            ICON_LOCK,
            was_unlocked ? "VAULT LOCKED" : "ALREADY LOCKED",
            was_unlocked ? "KEYS WIPED" : "SAFE & ARMED",
            1400
        );
    }
}

void Display::on_release_early() {
    uint32_t now = millis();
    last_activity_ms_ = now;
    if (mode_ == Mode::Menu || mode_ == Mode::ValueAdjust) {
        last_menu_input_ms_ = now;
    }
    dirty_ = true;
}

void Display::update_storage(bool sd_present, uint64_t total, uint64_t used,
                             uint8_t vault_state, bool host_connected) {
    if (sd_present != sd_present_ || total != sd_total_ || used != sd_used_ ||
        vault_state != vault_state_ || host_connected != host_connected_) {
        sd_present_ = sd_present;
        sd_total_ = total;
        sd_used_ = used;
        vault_state_ = vault_state;
        host_connected_ = host_connected;
        dirty_ = true;
    }
}

void Display::set_flash_mode(bool active) {
    flash_screen_ = active;
    if (active) {
        mode_ = Mode::Dashboard;
        toast_until_ms_ = 0;
        close_gallery_file();
        ota_active_ = false;
        ota_total_ = 0;
        ota_written_ = 0;
    }
    dirty_ = true;
}

void Display::set_ota_progress(uint32_t written, uint32_t total) {
    ota_written_ = written;
    ota_total_ = total;
    ota_active_ = total > 0;
    dirty_ = true;
}

// ===========================================================================
// Protocol command handlers
// ===========================================================================
uint16_t Display::cmd_get_config(uint8_t* out, uint16_t maxlen) {
    return cfg_serialize(cfg_, out, maxlen);
}

bool Display::cmd_apply_config(const uint8_t* data, uint16_t len, bool persist) {
    if (!data || len < DISPLAY_CFG_SIZE) return false;
    Config c;
    if (!cfg_parse(data, DISPLAY_CFG_SIZE, c)) return false;
    uint8_t old_panel = cfg_.panel;
    uint8_t old_contrast = cfg_.contrast;
    uint8_t old_invert = cfg_.flags & DISPLAY_FLAG_INVERT;
    cfg_ = c;
    if (cfg_.panel != old_panel) {
        if (panel_present_) panel_init();
    } else {
        if (cfg_.contrast != old_contrast) {
            panel_apply_contrast();
        }
        if ((cfg_.flags & DISPLAY_FLAG_INVERT) != old_invert) {
            panel_apply_invert();
        }
    }
    if (persist) save_config();
    dirty_ = true;
    last_activity_ms_ = millis();
    return true;
}

uint16_t Display::cmd_preview(uint8_t* out, uint16_t maxlen) {
    if (!out || maxlen < 4 + FB_SIZE) return 0;
    out[0] = panel_present_ ? 1 : 0;
    out[1] = cfg_.panel;
    out[2] = DISPLAY_WIDTH;
    out[3] = DISPLAY_HEIGHT;
    render_dashboard(millis(), false);
    memcpy(out + 4, fb_, FB_SIZE);
    dirty_ = true; // force restoring actual screen on next tick
    return static_cast<uint16_t>(4 + FB_SIZE);
}

uint16_t Display::cmd_gallery_list(uint8_t* out, uint16_t maxlen) {
    if (!out || maxlen < 2) return 0;
    uint16_t pos = 0;
    for (int i = 0; i < asset_count_; ++i) {
        const GalleryAsset& a = assets_[i];
        int n = snprintf(reinterpret_cast<char*>(out + pos), maxlen - pos, "%s|%lu|%u|%u\n",
                         a.name, static_cast<unsigned long>(a.size),
                         static_cast<unsigned>(a.frames), static_cast<unsigned>(a.fps));
        if (n <= 0 || pos + static_cast<uint16_t>(n) >= maxlen) break;
        pos = static_cast<uint16_t>(pos + n);
    }
    return pos;
}

bool Display::cmd_gallery_begin(const uint8_t* name, uint16_t name_len, uint32_t total_size) {
    if (!fs_ok_) return false;
    if (upload_active_) {
        upload_file_.close();
        LittleFS.remove("/gallery/upload.tmp");
        upload_active_ = false;
    }
    if (!valid_asset_name(name, name_len)) return false;
    if (total_size < GALLERY_HEADER_SIZE + GALLERY_FRAME_BYTES || total_size > GALLERY_MAX_UPLOAD) return false;
    close_gallery_file();
    File f = LittleFS.open("/gallery/upload.tmp", "w");
    if (!f) return false;
    upload_file_ = f;
    memset(upload_name_, 0, sizeof(upload_name_));
    memcpy(upload_name_, name, name_len);
    upload_name_[name_len] = '\0';
    upload_total_ = total_size;
    upload_offset_ = 0;
    upload_crc_ = 0xFFFFFFFFUL;
    upload_active_ = true;
    return true;
}

bool Display::cmd_gallery_chunk(uint32_t offset, const uint8_t* data, uint16_t len) {
    if (!upload_active_ || !data || len == 0) return false;
    if (offset > upload_total_ || static_cast<uint64_t>(offset) + len > upload_total_) return false;
    if (offset < upload_offset_) {
        return (static_cast<uint64_t>(offset) + len <= upload_offset_);
    }
    if (offset != upload_offset_) return false;
    size_t written = upload_file_.write(data, len);
    if (written != len) return false;
    upload_offset_ += len;
    upload_crc_ = proto::crc32_step(upload_crc_, data, len);
    return true;
}

bool Display::cmd_gallery_end(uint32_t expected_crc) {
    if (!upload_active_) return false;
    bool ok = (upload_offset_ == upload_total_) && ((~upload_crc_) == expected_crc);
    upload_file_.close();
    upload_active_ = false;
    if (!ok) {
        LittleFS.remove("/gallery/upload.tmp");
        BoardLog::log("GALLERY", "upload CRC mismatch");
        return false;
    }
    // Close any open gallery playback handle BEFORE removing/renaming in LittleFS!
    close_gallery_file();
    char target[64];
    snprintf(target, sizeof(target), "/gallery/%s", upload_name_);
    LittleFS.remove(target);
    bool renamed = LittleFS.rename("/gallery/upload.tmp", target);
    refresh_assets_impl();
    dirty_ = true;
    return renamed;
}

bool Display::cmd_gallery_delete(const uint8_t* name, uint16_t name_len) {
    if (!fs_ok_ || !valid_asset_name(name, name_len)) return false;
    // CRITICAL: when only 1 asset exists in the gallery, `gallery_file_` holds its VFS
    // descriptor open; ESP-IDF LittleFS refuses `unlink()` on an open file! Close it first.
    close_gallery_file();
    if (upload_active_) {
        upload_file_.close();
        LittleFS.remove("/gallery/upload.tmp");
        upload_active_ = false;
    }
    char path[64];
    snprintf(path, sizeof(path), "/gallery/%.*s",
             static_cast<int>(name_len), reinterpret_cast<const char*>(name));
    bool removed = LittleFS.remove(path);
    refresh_assets_impl();
    if (asset_count_ == 0 && mode_ == Mode::Gallery) {
        mode_ = Mode::Dashboard;
    }
    dirty_ = true;
    return removed;
}

void Display::refresh_assets() {
    refresh_assets_impl();
    if (asset_count_ == 0 && mode_ == Mode::Gallery) {
        mode_ = Mode::Dashboard;
    }
    dirty_ = true;
}
