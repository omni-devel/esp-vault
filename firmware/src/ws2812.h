#pragma once
#include <Arduino.h>
#include <Preferences.h>
#include <esp32-hal-rmt.h>
#include <math.h>
#include <stdint.h>

// WS2812B data pin on ESP32-CAM AI-Thinker.
// GPIO 13 is 100% free in 1-bit SD_MMC mode after card init and is NOT a boot-strapping pin.
constexpr uint8_t PIN_WS2812B = 13;
constexpr uint8_t WS2812B_COUNT = 2;

enum class HostLinkState : uint8_t {
    Disconnected = 0,
    Connected = 1,
};

enum class VaultLedState : uint8_t {
    NoSd = 0,
    Uninitialized = 1,
    Locked = 2,
    Unlocking = 3,
    Unlocked = 4,
    AuthError = 5,
};

// 2-LED WS2812B strip = live UART wire monitor:
//   LED 0 (first)  -> TX activity (ESP32 -> PC): electric cyan-blue flashes with warm afterglow
//   LED 1 (second) -> RX activity (PC -> ESP32): emerald-green flashes with warm afterglow
// The flash duration follows the real wire time of each frame at the current baud rate
// (via Serial.baudRate()), so 8 KB batches look like a continuous glow and short PINGs
// look like crisp individual blinks.
//
// Every persistent status animation (vault state, host handshake, OTA flash mode, SD activity)
// lives on the built-in red LED (GPIO 33) in led.h -> StatusLed.
class Ws2812Strip {
public:
    static constexpr uint8_t BRIGHTNESS_LEVELS = 5;
    static constexpr uint8_t LED_TX = 0;
    static constexpr uint8_t LED_RX = 1;

    static void init() {
        StripState& s = state();
        if (!s.bri_loaded) {
            load_brightness_from_nvs();
            s.bri_loaded = true;
        }
        if (s.initialized) return;

        s.rmt = rmtInit(PIN_WS2812B, RMT_TX_MODE, RMT_MEM_64);
        if (s.rmt != nullptr) {
            // 100ns tick: T1H=800ns(8), T1L=400ns(4), T0H=400ns(4), T0L=800ns(8)
            rmtSetTick(s.rmt, 100.0f);
            s.initialized = true;
            s.last_frame_ms = millis();
            for (int i = 0; i < WS2812B_COUNT; ++i) {
                s.leds[i] = LedChannel{};
            }
            render(0.016f);
        }
    }

    // Temporarily releases GPIO 13 (SD DAT3/CS) as INPUT_PULLUP so SD_MMC.begin()
    // sees DAT3=HIGH during CMD0 and initializes the microSD card in SD mode (not SPI).
    static void suspend_for_sd_init() {
        StripState& s = state();
        s.suspended = true;
        if (s.initialized && s.rmt != nullptr) {
            rmtDeinit(s.rmt);
            s.rmt = nullptr;
            s.initialized = false;
        }
        pinMode(PIN_WS2812B, INPUT_PULLUP);
    }

    static void resume_after_sd_init() {
        state().suspended = false;
        init();
    }

    // Cycles brightness upward through 5 levels (persisted in ESP32 NVS)
    static void cycle_brightness() {
        StripState& s = state();
        if (!s.bri_loaded) {
            load_brightness_from_nvs();
            s.bri_loaded = true;
        }
        s.brightness_idx = static_cast<uint8_t>((s.brightness_idx + 1) % BRIGHTNESS_LEVELS);
        save_brightness_to_nvs(s.brightness_idx);
        if (s.initialized && !s.suspended) {
            render(0.016f);
        }
    }

    // Call from protocol TX path: `bytes` queued for UART transmission.
    static void pulse_tx(uint32_t bytes) {
        pulse_activity(LED_TX, bytes);
    }

    // Call from protocol RX path: `bytes` read from the UART.
    static void pulse_rx(uint32_t bytes) {
        pulse_activity(LED_RX, bytes);
    }

    // Visual feedback while holding the button toward the 5s Flash Mode (fast magenta throb)
    static void set_flash_countdown(bool active) {
        StripState& s = state();
        set_flash_anim(active ? FlashAnim::Countdown : FlashAnim::Off);
        s.last_frame_ms = millis() - 16;
    }

    // Slow vivid magenta-violet wave while USB Flash Mode is armed and waiting for `esp-vault flash`
    static void set_flash_mode_active(bool active) {
        StripState& s = state();
        set_flash_anim(active ? FlashAnim::Active : FlashAnim::Off);
        s.last_frame_ms = millis() - 16;
    }

    // Non-blocking animation tick — safe to call from loop(), PBKDF2, and UART waits
    static void tick() {
        StripState& s = state();
        uint32_t now = millis();

        if (!s.initialized) {
            if (!s.suspended && (now - s.last_init_try_ms) >= 500) {
                s.last_init_try_ms = now;
                init();
            }
            return;
        }

        uint32_t elapsed = now - s.last_frame_ms;
        bool urgent = s.tx_dirty || s.rx_dirty || (s.flash_anim != FlashAnim::Off);
        if (urgent) {
            if (elapsed < 4) return;   // up to ~250 FPS while traffic is on the wire
        } else {
            if (elapsed < 16) return;  // idle: ~60 FPS for the afterglow tail
        }
        s.tx_dirty = false;
        s.rx_dirty = false;
        s.last_frame_ms = now;

        float dt = static_cast<float>(elapsed) * 0.001f;
        if (dt > 0.1f) dt = 0.1f;
        render(dt);
    }

private:
    enum class FlashAnim : uint8_t {
        Off = 0,
        Countdown = 1,
        Active = 2,
    };

    struct LedChannel {
        float glow;
        float phase;
    };

    struct StripState {
        rmt_obj_t* rmt;
        bool initialized;
        uint32_t last_frame_ms;
        volatile uint32_t tx_hold_until_ms;
        volatile uint32_t rx_hold_until_ms;
        volatile bool tx_dirty;
        volatile bool rx_dirty;
        uint8_t brightness_idx;
        bool bri_loaded;
        FlashAnim flash_anim;
        LedChannel leds[WS2812B_COUNT];
        rmt_data_t rmt_buf[WS2812B_COUNT * 24];
        bool suspended;
        uint32_t last_init_try_ms;
    };

    static constexpr float TWO_PI_F = 6.2831853f;
    // 5 progressive low-power brightness steps (~4% to ~44% PWM; default = level 2 -> 8%)
    static inline float brightness_for_idx(uint8_t idx) {
        static const float LEVELS[BRIGHTNESS_LEVELS] = {0.04f, 0.08f, 0.16f, 0.28f, 0.44f};
        return LEVELS[idx % BRIGHTNESS_LEVELS];
    }

    static inline float current_global_brightness() {
        return brightness_for_idx(state().brightness_idx);
    }

    static void load_brightness_from_nvs() {
        Preferences prefs;
        uint8_t idx = 1; // Default: 8% (gentle night-friendly glow)
        if (prefs.begin("espvault", true)) {
            idx = prefs.getUChar("led_bri", 1);
            prefs.end();
        }
        state().brightness_idx = idx % BRIGHTNESS_LEVELS;
    }

    static void save_brightness_to_nvs(uint8_t idx) {
        Preferences prefs;
        if (prefs.begin("espvault", false)) {
            prefs.putUChar("led_bri", idx % BRIGHTNESS_LEVELS);
            prefs.end();
        }
    }

    static StripState& state() {
        static StripState s = {};
        return s;
    }

    static void set_flash_anim(FlashAnim anim) {
        StripState& s = state();
        s.flash_anim = anim;
        for (int i = 0; i < WS2812B_COUNT; ++i) {
            s.leds[i].phase = 0.0f;
        }
    }

    static void pulse_activity(uint8_t idx, uint32_t bytes) {
        StripState& s = state();
        if (!s.initialized || bytes == 0) return;

        uint32_t baud = Serial.baudRate();
        if (baud < 115200) baud = 115200;
        // 8N1 = 10 bits/byte -> wire time in ms = bytes * 10000 / baud.
        uint32_t dur = static_cast<uint32_t>((static_cast<uint64_t>(bytes) * 10000ULL) / baud);
        if (dur < 8) dur = 8;     // make even tiny 42-byte PING replies a crisp visible blink
        if (dur > 400) dur = 400; // bound the hold so queues never freeze the LED on
        uint32_t until = millis() + dur;

        if (idx == LED_TX) {
            if (static_cast<int32_t>(until - s.tx_hold_until_ms) > 0) {
                s.tx_hold_until_ms = until;
            }
            s.tx_dirty = true;
        } else {
            if (static_cast<int32_t>(until - s.rx_hold_until_ms) > 0) {
                s.rx_hold_until_ms = until;
            }
            s.rx_dirty = true;
        }
    }

    static inline uint8_t clamp_byte(float val) {
        if (val <= 0.0f) return 0;
        if (val >= 255.0f) return 255;
        return static_cast<uint8_t>(val + 0.5f);
    }

    static void encode_grb(rmt_data_t* dst, uint8_t r, uint8_t g, uint8_t b) {
        const uint8_t grb[3] = {g, r, b};
        int idx = 0;
        for (int c = 0; c < 3; ++c) {
            uint8_t byte_val = grb[c];
            for (int bit = 7; bit >= 0; --bit) {
                if (byte_val & (1U << bit)) {
                    dst[idx].level0 = 1;
                    dst[idx].duration0 = 8; // 0.8 us
                    dst[idx].level1 = 0;
                    dst[idx].duration1 = 4; // 0.4 us
                } else {
                    dst[idx].level0 = 1;
                    dst[idx].duration0 = 4; // 0.4 us
                    dst[idx].level1 = 0;
                    dst[idx].duration1 = 8; // 0.8 us
                }
                idx++;
            }
        }
    }

    static void render(float dt) {
        StripState& s = state();
        const uint32_t now = millis();
        const float global_bri = current_global_brightness();
        // Activity/alert indicators get a perceptual boost over the dim ambient level,
        // while still respecting the 5-step brightness setting (never exceeding 100%).
        const float act_scale = fminf(1.0f, global_bri * 2.6f + 0.02f);

        uint8_t out_r[WS2812B_COUNT];
        uint8_t out_g[WS2812B_COUNT];
        uint8_t out_b[WS2812B_COUNT];

        if (s.flash_anim == FlashAnim::Countdown) {
            // Fast magenta heartbeat: two LEDs swell in quick succession
            for (int i = 0; i < WS2812B_COUNT; ++i) {
                LedChannel& ch = s.leds[i];
                ch.phase += dt * 4.2f * TWO_PI_F;
                if (ch.phase >= TWO_PI_F) ch.phase -= TWO_PI_F;
                float p = (ch.phase / TWO_PI_F) + (i == 1 ? 0.18f : 0.0f);
                p = p - floorf(p);
                float wave = 0.5f - 0.5f * cosf(p * TWO_PI_F);
                float bri = 0.22f + 0.78f * wave * wave;
                float scale = bri * act_scale;
                out_r[i] = clamp_byte(255.0f * scale);
                out_g[i] = clamp_byte(35.0f * scale);
                out_b[i] = clamp_byte(215.0f * scale);
            }
        } else if (s.flash_anim == FlashAnim::Active) {
            // Calm vivid violet-magenta slow wave, both LEDs breathing out of phase
            for (int i = 0; i < WS2812B_COUNT; ++i) {
                LedChannel& ch = s.leds[i];
                ch.phase += dt * 1.15f * TWO_PI_F;
                if (ch.phase >= TWO_PI_F) ch.phase -= TWO_PI_F;
                float wave = 0.5f - 0.5f * cosf(ch.phase + (i == 1 ? 1.2f : 0.0f));
                float bri = 0.45f + 0.55f * wave;
                float scale = bri * act_scale;
                out_r[i] = clamp_byte(255.0f * scale);
                out_g[i] = clamp_byte(35.0f * scale);
                out_b[i] = clamp_byte(225.0f * scale);
            }
        } else {
            for (int i = 0; i < WS2812B_COUNT; ++i) {
                LedChannel& ch = s.leds[i];
                bool held = (i == LED_TX)
                    ? (static_cast<int32_t>(s.tx_hold_until_ms - now) > 0)
                    : (static_cast<int32_t>(s.rx_hold_until_ms - now) > 0);

                if (held) {
                    // Fast attack (~18 ms time constant) to a crisp full-brightness flash
                    ch.glow += (1.0f - ch.glow) * (1.0f - expf(-dt * 55.0f));
                } else {
                    // Smooth afterglow tail (~120 ms time constant) so bursts look alive
                    ch.glow *= expf(-dt * 8.5f);
                }
                if (ch.glow < 0.002f) ch.glow = 0.0f;

                float level = powf(ch.glow, 0.80f);
                float scale = level * act_scale;
                if (i == LED_TX) {
                    // TX: electric cyan-blue
                    out_r[i] = 0;
                    out_g[i] = clamp_byte(150.0f * scale);
                    out_b[i] = clamp_byte(255.0f * scale);
                } else {
                    // RX: emerald green
                    out_r[i] = clamp_byte(20.0f * scale);
                    out_g[i] = clamp_byte(255.0f * scale);
                    out_b[i] = clamp_byte(115.0f * scale);
                }
            }
        }

        for (int i = 0; i < WS2812B_COUNT; ++i) {
            encode_grb(&s.rmt_buf[i * 24], out_r[i], out_g[i], out_b[i]);
        }

        // Non-blocking hardware RMT transmission (does NOT disable UART interrupts!)
        rmtWrite(s.rmt, s.rmt_buf, WS2812B_COUNT * 24);
    }
};
