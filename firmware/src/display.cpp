#include "display.h"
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
constexpr uint8_t MENU_VISIBLE_ROWS = 5;
constexpr uint8_t MENU_COUNT = 7;
constexpr uint32_t MENU_ITEM_H = 10;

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
    uint8_t flags;        // bit0 = display invert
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

enum class Mode : uint8_t { Dashboard = 0, Menu = 1, Gallery = 2 };

const char* kMenuLabels[MENU_COUNT] = {
    "Gallery", "Lock Vault", "Flash Mode", "Contrast", "LED Bright", "Panel", "Exit",
};

const uint8_t kContrastLevels[] = {0x20, 0x55, 0x8F, 0xCF, 0xFF};

// 8x8 icons, MSB = leftmost pixel
const uint8_t ICON_LOCK[8]   PROGMEM = {0x3C, 0x42, 0x42, 0x7E, 0xFF, 0xDB, 0xFF, 0x7E};
const uint8_t ICON_UNLOCK[8] PROGMEM = {0x3C, 0x42, 0x40, 0x40, 0x7E, 0xFF, 0xDB, 0xFF};
const uint8_t ICON_SD[8]     PROGMEM = {0x7E, 0xFF, 0xE7, 0xE7, 0xE7, 0xE7, 0xFF, 0x7E};
const uint8_t ICON_IMAGE[8]  PROGMEM = {0xFF, 0x81, 0x81, 0x99, 0xA5, 0xC3, 0x81, 0xFF};
const uint8_t ICON_BOLT[8]   PROGMEM = {0x18, 0x30, 0x60, 0x7E, 0x06, 0x0C, 0x18, 0x00};
const uint8_t ICON_HOST[8]   PROGMEM = {0x18, 0x3C, 0x7E, 0xFF, 0x18, 0x18, 0x18, 0x3C};
const uint8_t ICON_GEAR[8]   PROGMEM = {0x24, 0xFF, 0xDB, 0xBD, 0xBD, 0xDB, 0xFF, 0x24};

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

// Menu
uint8_t menu_index_ = 0;
uint8_t menu_scroll_ = 0;
uint32_t menu_opened_ms_ = 0;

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
// Small helpers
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

void draw_rect(int x, int y, int w, int h, uint8_t color) {
    if (w <= 0 || h <= 0) return;
    for (int xx = x; xx < x + w; ++xx) {
        put_pixel(xx, y, color);
        put_pixel(xx, y + h - 1, color);
    }
    for (int yy = y; yy < y + h; ++yy) {
        put_pixel(x, yy, color);
        put_pixel(x + w - 1, yy, color);
    }
}

void draw_hline(int x, int y, int w, uint8_t color) {
    for (int i = 0; i < w; ++i) put_pixel(x + i, y, color);
}

void draw_vline(int x, int y, int h, uint8_t color) {
    for (int i = 0; i < h; ++i) put_pixel(x, y + i, color);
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

void draw_triangle(int x, int y, bool right, uint8_t color) {
    if (right) {
        put_pixel(x, y - 2, color);
        put_pixel(x, y + 2, color);
        put_pixel(x, y - 1, color);
        put_pixel(x, y + 1, color);
        put_pixel(x, y, color);
        put_pixel(x + 1, y - 1, color);
        put_pixel(x + 1, y + 1, color);
        put_pixel(x + 1, y, color);
        put_pixel(x + 2, y, color);
    } else {
        put_pixel(x, y - 2, color);
        put_pixel(x, y + 2, color);
        put_pixel(x, y - 1, color);
        put_pixel(x, y, color);
        put_pixel(x, y + 1, color);
        put_pixel(x - 1, y, color);
        put_pixel(x - 1, y - 1, color);
        put_pixel(x - 1, y + 1, color);
        put_pixel(x - 2, y, color);
    }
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
    cfg_.contrast = 0xCF;
    cfg_.flags = 0;
    cfg_.gallery_idle_sec = 20;
    cfg_.widget_count = 5;
    set_widget(cfg_.widgets[0], DW_HEADER,        0,  0, 128, 10, 0, 0);
    set_widget(cfg_.widgets[1], DW_STORAGE_BAR,   0, 11, 128, 19, 1, 0);
    set_widget(cfg_.widgets[2], DW_SPEED_READ,    0, 31,  64, 13, 0, 0);
    set_widget(cfg_.widgets[3], DW_SPEED_WRITE,  64, 31,  64, 13, 0, 0);
    set_widget(cfg_.widgets[4], DW_SPEED_GRAPH,   0, 45, 128, 19, 0, 0);
}

bool cfg_parse(const uint8_t* d, uint16_t len, Config& out) {
    if (!d || len < DISPLAY_CFG_SIZE || d[0] != DISPLAY_CFG_VERSION) return false;
    memset(&out, 0, sizeof(out));
    out.version = d[0];
    out.panel = d[1] ? 1 : 0;
    out.contrast = d[2] ? d[2] : 0xCF;
    out.flags = d[3] & 0x01;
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
    out[3] = c.flags & 0x01;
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
    panel_cmd((cfg_.flags & 0x01) ? 0xA7 : 0xA6);
}

void panel_init() {
    if (!panel_present_) return;
    uint8_t init_ssd[] = {
        0xAE, 0xD5, 0x80, 0xA8, 0x3F, 0xD3, 0x00, 0x40,
        0x8D, 0x14, 0x20, 0x00, 0xA1, 0xC8, 0xDA, 0x12,
        0x81, cfg_.contrast, 0xD9, 0xF1, 0xDB, 0x40, 0xA4,
        static_cast<uint8_t>((cfg_.flags & 0x01) ? 0xA7 : 0xA6), 0x2E, 0xAF,
    };
    uint8_t init_sh1106[] = {
        0xAE, 0xD5, 0x80, 0xA8, 0x3F, 0xD3, 0x00, 0x40,
        0xAD, 0x8B, 0x32, 0xA1, 0xC8, 0xDA, 0x12,
        0x81, cfg_.contrast, 0xD9, 0xF1, 0xDB, 0x40, 0xA4,
        static_cast<uint8_t>((cfg_.flags & 0x01) ? 0xA7 : 0xA6), 0x2E, 0xAF,
    };
    panel_type_ = cfg_.panel;
    if (panel_type_ == 1) {
        panel_cmds(init_sh1106, sizeof(init_sh1106));
    } else {
        panel_cmds(init_ssd, sizeof(init_ssd));
    }
    full_flush_needed_ = true;
    // Clear panel RAM and shadow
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
    // After init, mark full flush so the next render populates the panel RAM
    memset(shadow_, 0, FB_SIZE);
    full_flush_needed_ = true;
}

void panel_flush_page(uint8_t page, const uint8_t* data) {
    if (!panel_present_) return;
    if (panel_type_ == 1) {
        // SH1106: 132-column RAM, visible area starts at column 2
        uint8_t c[3] = {static_cast<uint8_t>(0xB0 | page), 0x02, 0x10};
        panel_cmds(c, 3);
    } else {
        // SSD1306 horizontal addressing: column 0..127, page = page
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
// Widget rendering
// ---------------------------------------------------------------------------
void draw_header_widget(const Widget& wg, uint32_t now) {
    fill_rect(wg.x, wg.y, wg.w, wg.h, 1);
    int ty = wg.y + (wg.h >= 9 ? (wg.h - 7) / 2 : 0);
    draw_text(wg.x + 2, ty, "ESP-VAULT", 0, 1);
    const uint8_t* icon = (vault_state_ >= 2) ? ICON_LOCK : ICON_SD;
    int ix = wg.x + wg.w - 10;
    int iy = wg.y + (wg.h - 8) / 2;
    if (wg.w >= 96) {
        const char* st = vault_state_short();
        // blinking host-activity dot before the state text
        if (host_connected_ && ((now / 500) & 1) == 0) {
            int dot_x = wg.x + wg.w - 15 - text_width(st, 1) - 5;
            fill_rect(dot_x - 1, wg.y + wg.h / 2 - 1, 2, 2, 0);
        }
        draw_text_align(wg.x, ty, wg.w - 12, st, 0, 1, 2);
        draw_icon(ix, iy, icon, 0, 1);
    } else {
        draw_icon(ix, iy, icon, 0, 1);
    }
}

void draw_storage_bar_widget(const Widget& wg, uint32_t now) {
    if (!sd_present_) {
        draw_text_align(wg.x, wg.y + (wg.h - 7) / 2, wg.w, "NO SD CARD", 1, 1, 1);
        return;
    }
    uint32_t pct = used_percent();
    int bar_x = wg.x, bar_y = wg.y, bar_w = wg.w, bar_h = wg.h;
    if ((wg.p1 & 1) && wg.h >= 16) {
        char free_s[12];
        fmt_size(sd_total_ > sd_used_ ? sd_total_ - sd_used_ : 0, free_s, sizeof(free_s));
        char line[40];
        snprintf(line, sizeof(line), "%u%% USED  %s FREE", static_cast<unsigned>(pct), free_s);
        draw_text_align(wg.x, wg.y, wg.w, line, 1, 1, 0);
        bar_y = wg.y + 9;
        bar_h = wg.h - 9;
    }
    if (bar_h < 2) bar_h = 2;
    draw_rect(bar_x, bar_y, bar_w, bar_h, 1);
    if (bar_h >= 6) {
        int inner_x = bar_x + 2, inner_y = bar_y + 2, inner_w = bar_w - 4, inner_h = bar_h - 4;
        if (inner_w < 1 || inner_h < 1) return;
        int fill_w = sd_total_ ? static_cast<int>((static_cast<uint64_t>(inner_w) *
                      (sd_used_ > sd_total_ ? sd_total_ : sd_used_)) / sd_total_) : 0;
        if (fill_w > inner_w) fill_w = inner_w;
        fill_rect(inner_x, inner_y, fill_w, inner_h, 1);
        // moving scanline notch inside the filled part
        if (fill_w > 6 && inner_h >= 2) {
            uint32_t period = 1800;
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
        draw_text(wg.x, wg.y, lbl, 1, 1);
        draw_text(wg.x, wg.y + 9, val, 1, 2);
    } else {
        draw_text(wg.x, wg.y + 1, lbl, 1, 1);
        draw_text_align(wg.x, wg.y + 1, wg.w, val, 1, 1, 2);
    }

    if (wg.h >= 10) {
        int by = wg.y + wg.h - 3;
        int bw = wg.w;
        if (bw < 1) return;
        // 0..200 KB/s scale, plus a tiny floor so idle still shows a dim track
        int fill = static_cast<int>((static_cast<uint64_t>(bps > 200000UL ? 200000UL : bps) * bw) / 200000UL);
        if (fill > 0) {
            fill_rect(wg.x, by, fill, 3, 1);
            // animated dark notch moving through the filled part
            if (fill > 4) {
                int pos = static_cast<int>((now / 45) % (fill + 4)) - 2;
                if (pos >= 0 && pos < fill) {
                    draw_vline(wg.x + pos, by, 3, 0);
                }
            }
        } else {
            // dotted idle track
            for (int i = 0; i < bw; i += 3) put_pixel(wg.x + i, by + 1, 1);
        }
        // tiny pulsing cap at the end of the fill
        if (fill > 2 && ((now / 180) & 1) == 0) {
            put_pixel(wg.x + fill - 1, by, 1);
            put_pixel(wg.x + fill - 1, by + 2, 1);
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
    } else if (vault_state_ == 2 && ((now / 900) & 1) == 0) {
        // subtle blink on the locked icon
        draw_rect(wg.x, wg.y + (wg.h - 10) / 2, 10, 10, 1);
    }
}

void draw_speed_graph_widget(const Widget& wg, uint32_t now) {
    if (hist_count_ == 0 || wg.w < 4 || wg.h < 4) return;
    uint32_t max_v = 16384;
    for (int i = 0; i < hist_count_; ++i) {
        if (hist_read_[i] > max_v) max_v = hist_read_[i];
        if (hist_write_[i] > max_v) max_v = hist_write_[i];
    }
    // round scale up to reduce jitter
    max_v = (max_v + 8191UL) & ~8191UL;
    int base_y = wg.y + wg.h - 1;
    int graph_h = wg.h - 2;
    if (graph_h < 2) graph_h = 2;

    // dotted bottom axis
    for (int xx = wg.x; xx < wg.x + wg.w; xx += 2) put_pixel(xx, base_y, 1);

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
        } else {
            xor_pixel(px, py);
        }
        prev_x = px; prev_y = py; have_prev = true;
    }

    // Moving scan line
    int scan_x = wg.x + static_cast<int>((now / 40) % wg.w);
    for (int yy = wg.y; yy < base_y; yy += 3) {
        if (fb_[(yy >> 3) * DISPLAY_WIDTH + scan_x] & (1u << (yy & 7))) {
            // leave bright pixels alone; only darken background dots
        } else {
            put_pixel(scan_x, yy, 1);
        }
    }
}

void draw_gallery_widget(const Widget& wg) {
    if (!gallery_frame_valid_) {
        draw_text_align(wg.x, wg.y + (wg.h - 7) / 2, wg.w, "NO IMAGES", 1, 1, 1);
        return;
    }
    int fit = wg.p1 % 3;
    if (fit == 0) {
        // stretch to widget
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
        // cover: preserve aspect, crop center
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
        // contain: letterboxed
        float scale_x = static_cast<float>(wg.w) / DISPLAY_WIDTH;
        float scale_y = static_cast<float>(wg.h) / DISPLAY_HEIGHT;
        float scale = scale_x < scale_y ? scale_x : scale_y;
        int dw = static_cast<int>(DISPLAY_WIDTH * scale);
        int dh = static_cast<int>(DISPLAY_HEIGHT * scale);
        int ox = (wg.w - dw) / 2;
        int oy = (wg.h - dh) / 2;
        for (int dy = 0; dy < dh; ++dy) {
            int sy = (dy * DISPLAY_HEIGHT) / dh;
            if (sy > 63) sy = 63;
            for (int dx = 0; dx < dw; ++dx) {
                int sx = (dx * DISPLAY_WIDTH) / dw;
                if (sx > 127) sx = 127;
                uint8_t bit = (gallery_frame_[(sy >> 3) * DISPLAY_WIDTH + sx] >> (sy & 7)) & 1;
                put_pixel(wg.x + ox + dx, wg.y + oy + dy, bit);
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
        // marquee scroll (clipped to widget by current clip rect)
        int span = tw + 12 * scale;
        int off = static_cast<int>((now / 30) % span);
        draw_text(wg.x - off, ty, wg.text, 1, scale);
        draw_text(wg.x - off + span, ty, wg.text, 1, scale);
    }
}

void draw_space_ring_widget(const Widget& wg, uint32_t now) {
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
    int thick = r >= 20 ? 3 : 2;
    int steps = r * 8;
    for (int i = 0; i < steps; ++i) {
        float a = -1.5707963f + 6.2831853f * static_cast<float>(i) / static_cast<float>(steps);
        float ca = cosf(a), sa = sinf(a);
        bool active = (static_cast<float>(i) / static_cast<float>(steps) <= frac);
        if (!active && (i & 1)) continue; // stippled background arc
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
        draw_text(wg.x, wg.y, "FW 2.4.0", 1, 1);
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
    char val[16];
    switch (wg.p1 % 4) {
        case 0:
            if (sd_present_) snprintf(val, sizeof(val), "%u%%", static_cast<unsigned>(used_percent()));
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

void render_dashboard(uint32_t now) {
    clear_fb();
    reset_clip();
    if (cfg_.widget_count == 0) {
        draw_text_align(0, 10, DISPLAY_WIDTH, "ESP-VAULT", 1, 2, 1);
        char free_s[16];
        fmt_size(sd_total_ > sd_used_ ? sd_total_ - sd_used_ : 0, free_s, sizeof(free_s));
        char line[32];
        snprintf(line, sizeof(line), "FREE %s", free_s);
        draw_text_align(0, 34, DISPLAY_WIDTH, line, 1, 1, 1);
        draw_text_align(0, 48, DISPLAY_WIDTH, host_connected_ ? "HOST ONLINE" : "HOST OFFLINE", 1, 1, 1);
        return;
    }
    for (int i = 0; i < cfg_.widget_count; ++i) {
        draw_widget(cfg_.widgets[i], now);
    }
}

// ---------------------------------------------------------------------------
// Menu rendering
// ---------------------------------------------------------------------------
void menu_value(uint8_t idx, char* out, size_t n) {
    out[0] = '\0';
    switch (idx) {
        case 0:
            snprintf(out, n, "%u", static_cast<unsigned>(asset_count_));
            break;
        case 3:
            snprintf(out, n, "%u%%", static_cast<unsigned>((static_cast<uint32_t>(cfg_.contrast) * 100UL) / 255UL));
            break;
        case 5:
            snprintf(out, n, cfg_.panel ? "SH1106" : "SSD1306");
            break;
        default:
            break;
    }
}

void render_menu(uint32_t now) {
    clear_fb();
    reset_clip();
    fill_rect(0, 0, DISPLAY_WIDTH, 10, 1);
    draw_text(2, 2, "MENU", 0, 1);
    draw_text_align(0, 2, DISPLAY_WIDTH - 3, "1S=OK", 0, 1, 2);

    uint32_t since = now - menu_opened_ms_;
    int slide = 0;
    if (since < 180) {
        slide = static_cast<int>(20 * (180 - since) / 180);
    }
    for (uint8_t r = 0; r < MENU_VISIBLE_ROWS; ++r) {
        uint8_t idx = menu_scroll_ + r;
        if (idx >= MENU_COUNT) break;
        int y = 12 + r * 10;
        bool sel = (idx == menu_index_);
        int ox = slide;
        if (sel) {
            fill_rect(1 + ox, y, DISPLAY_WIDTH - 2, 9, 1);
            // animated bouncing selection arrow
            int bounce = static_cast<int>((sinf(static_cast<float>(now % 900) * 0.0069813f) + 1.0f) * 1.2f);
            draw_triangle(4 + ox + bounce, y + 4, true, 0);
            draw_text(10 + ox, y + 1, kMenuLabels[idx], 0, 1);
        } else {
            draw_text(10 + ox, y + 1, kMenuLabels[idx], 1, 1);
        }
        char val[16];
        menu_value(idx, val, sizeof(val));
        if (val[0] != '\0') {
            draw_text_align(2 + ox, y + 1, DISPLAY_WIDTH - 6, val, sel ? 0 : 1, 1, 2);
        }
    }
    if (menu_scroll_ > 0) {
        // small up indicator near right edge of title bar
        draw_triangle(DISPLAY_WIDTH - 4, 3, false, 0);
    }
    if (menu_scroll_ + MENU_VISIBLE_ROWS < MENU_COUNT) {
        draw_triangle(DISPLAY_WIDTH - 4, DISPLAY_HEIGHT - 4, true, 1);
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
    // Phase 1: lock icon reveals top-down over ~380 ms
    float icon_p = static_cast<float>(el) / 380.0f;
    if (icon_p > 1.0f) icon_p = 1.0f;
    int reveal_h = static_cast<int>(24.0f * icon_p);
    if (reveal_h > 0) {
        set_clip(52, 5, 24, reveal_h);
        draw_icon(52, 5, ICON_LOCK, 1, 3);
        reset_clip();
    }
    // Phase 2: typewriter title
    const char* title = "ESP-VAULT";
    int chars = 0;
    if (el > 220) {
        chars = static_cast<int>((el - 220) / 45);
        if (chars > 9) chars = 9;
    }
    int tx = (DISPLAY_WIDTH - text_width(title, 2)) / 2;
    for (int i = 0; i < chars; ++i) {
        draw_char(tx + i * 12, 35, title[i], 1, 2);
    }
    // blinking cursor while typing
    if (chars < 9 && ((now / 140) & 1) == 0) {
        fill_rect(tx + chars * 12, 36, 10, 12, 1);
    }
    // Phase 3: subtitle and animated loading bar
    if (el > 700) {
        const char* sub = "HARDWARE CRYPTO SD";
        int sx = (DISPLAY_WIDTH - text_width(sub, 1)) / 2;
        draw_text(sx, 53, sub, 1, 1);
    }
    if (el > 820) {
        // caterpillar loader
        int bar_x = 32, bar_w = 64, bar_y = 62;
        draw_hline(bar_x, bar_y, bar_w, 1);
        int seg = static_cast<int>(el / 55) % (bar_w + 20) - 10;
        int x0 = seg < 0 ? 0 : seg;
        int x1 = seg + 14;
        if (x1 > bar_w) x1 = bar_w;
        for (int i = x0; i < x1; ++i) {
            fill_rect(bar_x + i, bar_y - 1, 1, 3, 1);
        }
    }
}

// ---------------------------------------------------------------------------
// Flash Mode / OTA screen
// ---------------------------------------------------------------------------
void render_flash(uint32_t now) {
    clear_fb();
    reset_clip();
    fill_rect(0, 0, DISPLAY_WIDTH, 10, 1);
    draw_text(2, 2, "FLASH MODE", 0, 1);
    // blinking bolt icon on the right of the header
    if ((now / 400) & 1) {
        draw_icon(DISPLAY_WIDTH - 11, 1, ICON_BOLT, 0, 1);
    }

    if (ota_active_ && ota_total_ > 0) {
        uint32_t pct = static_cast<uint32_t>((static_cast<uint64_t>(ota_written_) * 100ULL) / ota_total_);
        if (pct > 100) pct = 100;
        draw_icon(6, 16, ICON_BOLT, 1, 3);
        char line[24];
        snprintf(line, sizeof(line), "%u%%", static_cast<unsigned>(pct));
        draw_text_align(34, 14, 90, "UPLOADING", 1, 1, 0);
        draw_text_align(34, 26, 90, line, 1, 3, 0);
        // striped progress bar
        int bx = 4, by = 52, bw = 120, bh = 8;
        draw_rect(bx, by, bw, bh, 1);
        int fill = static_cast<int>((static_cast<uint64_t>(bw - 4) * pct) / 100UL);
        for (int xx = 0; xx < fill; ++xx) {
            if (((xx + static_cast<int>(now / 60)) % 6) < 4) {
                draw_vline(bx + 2 + xx, by + 2, bh - 4, 1);
            }
        }
    } else {
        // idle waiting animation: bouncing chevrons around a big bolt
        int bounce = static_cast<int>((sinf(static_cast<float>(now % 1200) * 0.0052359f) + 1.0f) * 2.0f);
        draw_icon(52, 14 - bounce / 2, ICON_BOLT, 1, 3);
        draw_text_align(0, 42, DISPLAY_WIDTH, "WAITING FOR HOST", 1, 1, 1);
        const char* hint = "esp-vault flash";
        draw_text_align(0, 53, DISPLAY_WIDTH, hint, 1, 1, 1);
        // animated sweep bar at the bottom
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
        draw_text_align(0, 28, DISPLAY_WIDTH, "NO IMAGES", 1, 1, 1);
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
    char path[48];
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
                if (open_gallery_asset(next_asset)) {
                    // loaded asset 0 frame below
                }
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
            String n = e.name();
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
    // reject ".."
    for (uint16_t i = 0; i + 1 < len; ++i) {
        if (name[i] == '.' && name[i + 1] == '.') return false;
    }
    return true;
}

void cycle_contrast() {
    uint8_t next = kContrastLevels[0];
    bool found = false;
    for (size_t i = 0; i < sizeof(kContrastLevels); ++i) {
        if (kContrastLevels[i] > cfg_.contrast) {
            next = kContrastLevels[i];
            found = true;
            break;
        }
    }
    if (!found) next = kContrastLevels[0];
    cfg_.contrast = next;
    panel_apply_contrast();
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
    } else if (mode_ == Mode::Menu) {
        render_menu(now);
    } else if (mode_ == Mode::Gallery) {
        render_gallery_full();
    } else {
        render_dashboard(now);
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
    last_speed_ms_ = 0;
    last_render_ms_ = 0;
    last_tick_ms_ = boot_start_ms_;
    dirty_ = true;
    full_flush_needed_ = true;
}

void Display::tick() {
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
        mode_ = Mode::Dashboard;
        last_activity_ms_ = now;
        dirty_ = true;
    }

    if (!panel_present_) return;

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

    // Idle -> gallery slideshow (if configured and assets exist)
    if (!boot_active_ && !flash_screen_ && mode_ == Mode::Dashboard &&
        cfg_.gallery_idle_sec > 0 && asset_count_ > 0) {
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
    } else if (mode_ == Mode::Menu) {
        should_render = (now - last_render_ms_) >= 50;
    } else if (mode_ == Mode::Gallery) {
        if (gallery_seq_ != last_rendered_gallery_seq_ || dirty_) {
            // avoid hammering the panel if assets are corrupt / static
            if ((now - last_render_ms_) >= 40 || dirty_) should_render = true;
        }
    } else {
        should_render = (now - last_render_ms_) >= 66 || dirty_;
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
    return initialized_ && mode_ == Mode::Menu;
}

bool Display::gallery_active() {
    return initialized_ && mode_ == Mode::Gallery;
}

Display::Action Display::on_single_click() {
    if (!initialized_) return Action::None;
    uint32_t now = millis();
    last_activity_ms_ = now;
    dirty_ = true;
    if (flash_screen_) return Action::None;
    if (boot_active_) {
        boot_active_ = false;
        mode_ = Mode::Dashboard;
        last_activity_ms_ = now;
        return Action::None;
    }
    if (mode_ == Mode::Menu) {
        menu_index_ = static_cast<uint8_t>((menu_index_ + 1) % MENU_COUNT);
        ensure_menu_scroll();
        return Action::None;
    }
    // Dashboard or Gallery: open menu
    mode_ = Mode::Menu;
    menu_index_ = 0;
    menu_scroll_ = 0;
    menu_opened_ms_ = now;
    return Action::None;
}

Display::Action Display::on_hold_1s() {
    if (!initialized_) return Action::None;
    uint32_t now = millis();
    last_activity_ms_ = now;
    dirty_ = true;
    if (boot_active_ || flash_screen_ || mode_ != Mode::Menu) return Action::None;
    switch (menu_index_) {
        case 0: // Gallery
            if (asset_count_ > 0) {
                mode_ = Mode::Gallery;
                gallery_asset_idx_ = -1;
                gallery_step(now, true);
            } else {
                mode_ = Mode::Dashboard;
            }
            return Action::None;
        case 1: // Lock Vault
            mode_ = Mode::Dashboard;
            return Action::LockVault;
        case 2: // Flash Mode
            mode_ = Mode::Dashboard;
            return Action::EnterFlashMode;
        case 3: // Contrast
            cycle_contrast();
            return Action::None;
        case 4: // LED Bright
            Ws2812Strip::cycle_brightness();
            return Action::None;
        case 5: // Panel type
            toggle_panel_type();
            return Action::None;
        case 6: // Exit
            mode_ = Mode::Dashboard;
            return Action::None;
    }
    return Action::None;
}

void Display::on_double_click() {
    if (!initialized_) return;
    uint32_t now = millis();
    last_activity_ms_ = now;
    mode_ = Mode::Dashboard;
    dirty_ = true;
    (void)now;
}

void Display::on_release_early() {
    // No special action; keep idle timer fresh
    last_activity_ms_ = millis();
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
    uint8_t old_flags = cfg_.flags;
    cfg_ = c;
    if (cfg_.panel != old_panel) {
        if (panel_present_) panel_init();
    } else {
        if (cfg_.contrast != old_contrast) panel_apply_contrast();
        if (cfg_.flags != old_flags) panel_apply_invert();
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
    render_dashboard(millis());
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
        // idempotent retransmission of an already written chunk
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
        return false;
    }
    char target[48];
    snprintf(target, sizeof(target), "/gallery/%s", upload_name_);
    LittleFS.remove(target);
    bool renamed = LittleFS.rename("/gallery/upload.tmp", target);
    refresh_assets_impl();
    dirty_ = true;
    return renamed;
}

bool Display::cmd_gallery_delete(const uint8_t* name, uint16_t name_len) {
    if (!fs_ok_ || !valid_asset_name(name, name_len)) return false;
    char path[48];
    snprintf(path, sizeof(path), "/gallery/%.*s", static_cast<int>(name_len), reinterpret_cast<const char*>(name));
    bool removed = LittleFS.remove(path);
    refresh_assets_impl();
    dirty_ = true;
    return removed;
}

void Display::refresh_assets() {
    refresh_assets_impl();
    dirty_ = true;
}
