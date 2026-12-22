#pragma once
#include <Arduino.h>
#include <stdint.h>
#include <stddef.h>

// 0.96" SSD1306 / 1.3" SH1106 I2C OLED support (128x64), menu, animations and gallery.
// I2C pins are configurable with build flags (defaults for AI-Thinker ESP32-CAM:
// SDA=GPIO13, SCL=GPIO0 — both present on the 16-pin header; WS2812 moves to GPIO12).
#ifndef DISPLAY_SDA_PIN
#define DISPLAY_SDA_PIN 13
#endif
#ifndef DISPLAY_SCL_PIN
#define DISPLAY_SCL_PIN 0
#endif

constexpr uint8_t DISPLAY_WIDTH = 128;
constexpr uint8_t DISPLAY_HEIGHT = 64;
constexpr uint8_t DISPLAY_MAX_WIDGETS = 8;
constexpr uint16_t DISPLAY_CFG_SIZE = 192; // 8-byte header + 8 * 23-byte widget records
constexpr uint8_t DISPLAY_CFG_VERSION = 1;
constexpr uint8_t DISPLAY_FLAG_INVERT = 0x01;
constexpr uint8_t DISPLAY_FLAG_NO_SCREENSAVER = 0x02; // 0 = auto screensaver enabled, 1 = disabled
constexpr uint8_t DISPLAY_MAX_ASSETS = 16;

// Widget type identifiers used by the PC constructor and firmware renderer.
enum DisplayWidgetType : uint8_t {
    DW_NONE = 0,
    DW_HEADER = 1,       // inverted title bar + vault state icon
    DW_STORAGE_BAR = 2,  // used/total bar; p1 bit0=labels above bar
    DW_STORAGE_TEXT = 3, // p1: 0 total, 1 free, 2 used, 3 total+free; p2: scale 1..2
    DW_SPEED_READ = 4,   // TX throughput (host reads): label + value + mini bar
    DW_SPEED_WRITE = 5,  // RX throughput (host writes): label + value + mini bar
    DW_VAULT_STATE = 6,  // lock icon + state text
    DW_SPEED_GRAPH = 7,  // rolling dual read/write history graph
    DW_GALLERY = 8,      // animate current gallery asset inside the widget
    DW_CUSTOM_TEXT = 9,  // text[]; p1 align 0/1/2; p2 scale 1..2; marquee if too wide
    DW_SPACE_RING = 10,  // circular used-space gauge with % in the center
    DW_SYSTEM_INFO = 11, // p1: 0 = FW + host link, 1 = uptime
    DW_BIG_VALUE = 12,   // p1: 0 free%, 1 read speed, 2 write speed, 3 free space; p2 scale
};

class Display {
public:
    enum class Action : uint8_t {
        None = 0,
        LockVault = 1,
        EnterFlashMode = 2,
    };

    static void init();
    static void tick(bool io_active = false);

    static bool is_present();
    static bool menu_active();
    static bool captures_rapid_clicks();
    // Called around SD_MMC.begin() to release/re-attach the I2C pins (GPIO13 is SD DAT3).
    static void before_sd_init();
    static void after_sd_init();
    static bool gallery_active();

    // Button input routed by main.cpp (LockButton events).
    static Action on_single_click();
    static Action on_hold_1s();
    static void on_double_click(bool vault_unlocked);
    static void on_triple_click_lock(bool was_unlocked);
    static void on_release_early();

    // Periodic status pushed from main.cpp.
    static void update_storage(bool sd_present, uint64_t total, uint64_t used,
                               uint8_t vault_state, bool host_connected);

    // OTA / Flash Mode screen.
    static void set_flash_mode(bool active);
    static void set_ota_progress(uint32_t written, uint32_t total);

    // Popup error window triggered automatically by BoardLog on errors (dismissed on button press).
    static void show_error_log(const char* tag, const char* msg);

    // ---- Protocol command handlers (called from main.cpp handle_frame) ----
    static uint16_t cmd_get_config(uint8_t* out, uint16_t maxlen);
    static bool cmd_apply_config(const uint8_t* data, uint16_t len, bool persist);
    static uint16_t cmd_preview(uint8_t* out, uint16_t maxlen);
    static uint16_t cmd_gallery_list(uint8_t* out, uint16_t maxlen);
    static bool cmd_gallery_begin(const uint8_t* name, uint16_t name_len, uint32_t total_size);
    static bool cmd_gallery_chunk(uint32_t offset, const uint8_t* data, uint16_t len);
    static bool cmd_gallery_end(uint32_t expected_crc);
    static bool cmd_gallery_delete(const uint8_t* name, uint16_t name_len);
    static void refresh_assets();
};
