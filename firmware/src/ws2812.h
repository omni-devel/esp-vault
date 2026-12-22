#pragma once
#include <Arduino.h>
#include <Preferences.h>
#include <esp32-hal-rmt.h>
#include <math.h>
#include <stdint.h>

// WS2812B data pin on ESP32-CAM AI-Thinker.
// AI-Thinker headers only expose IO0/1/2/3/4/12/13/14/15/16; GPIO13 is now used for the
// OLED I2C SDA line, so WS2812 DIN lives on GPIO12 (free in 1-bit SD_MMC mode).
// GPIO12 is a boot strapping pin (must be LOW at reset) -> add a 10k pull-down on DIN
// to GND if the strip does not hold it low by itself. Override with -DWS2812_PIN=13.
#ifndef WS2812_PIN
#define WS2812_PIN 12
#endif
constexpr uint8_t PIN_WS2812B = WS2812_PIN;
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

// 2-LED WS2812B strip: classic status indication + UART TX/RX split.
//   LED 0 (first)  -> TX indicator: old PC-link breathing colours
//                     (Electric Cyan = connected, Warm Amber/Red = disconnected)
//                     with a bright cyan-blue TX flash overlay whenever ESP32 transmits.
//   LED 1 (second) -> RX indicator: old Vault-status breathing colours
//                     (Crimson = no SD, Violet = uninitialized, Amber = locked,
//                      Sky Blue = verifying password, Emerald = unlocked, Scarlet = auth error)
//                     with a bright emerald RX flash overlay whenever ESP32 receives.
// Flash duration follows the real wire time of each frame at the current baud rate.
// Daemon keepalive frames are flagged "quiet" and do not trigger the TX/RX flashes,
// so idle shows only the smooth old-style breathing indication.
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
                s.leds[i].cur_period = 2.8f;
                s.leds[i].tgt_period = 2.8f;
                s.leds[i].min_bri = 0.15f;
                s.leds[i].max_bri = 0.65f;
            }
            s.flash_anim = FlashAnim::Off;
            s.auth_err_until_ms = 0;
            apply_host_target(s.host_state);
            apply_vault_target(s.vault_state);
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

    static uint8_t brightness_index() {
        StripState& s = state();
        if (!s.bri_loaded) {
            load_brightness_from_nvs();
            s.bri_loaded = true;
        }
        return s.brightness_idx % BRIGHTNESS_LEVELS;
    }

    static void set_host_state(HostLinkState link) {
        StripState& s = state();
        s.host_state = link;
        if (s.flash_anim == FlashAnim::Off) {
            apply_host_target(link);
        }
    }

    static void set_vault_state(VaultLedState vst) {
        StripState& s = state();
        if (vst == VaultLedState::AuthError) {
            s.auth_err_until_ms = millis() + 1800;
        }
        s.vault_state = vst;
        if (s.flash_anim == FlashAnim::Off) {
            apply_vault_target(vst);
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

    // Visual feedback while holding the button toward 5s Flash Mode (fast magenta throb)
    static void set_flash_countdown(bool active) {
        StripState& s = state();
        if (active) {
            s.flash_anim = FlashAnim::Countdown;
            set_target(0, 230.0f, 40.0f, 255.0f, 0.55f, 0.20f, 1.0f);
            set_target(1, 230.0f, 40.0f, 255.0f, 0.55f, 0.20f, 1.0f);
        } else {
            s.flash_anim = FlashAnim::Off;
            apply_host_target(s.host_state);
            apply_vault_target(s.vault_state);
        }
        s.last_frame_ms = millis() - 16;
        s.tx_dirty = true;
    }

    // Steady bright magenta-violet indicator while USB Flash Mode is armed and waiting for `esp-vault flash`
    static void set_flash_mode_active(bool active) {
        StripState& s = state();
        if (active) {
            s.flash_anim = FlashAnim::Active;
            set_target(0, 255.0f, 35.0f, 220.0f, 1.4f, 0.70f, 1.0f);
            set_target(1, 255.0f, 35.0f, 220.0f, 1.4f, 0.70f, 1.0f);
        } else {
            s.flash_anim = FlashAnim::Off;
            apply_host_target(s.host_state);
            apply_vault_target(s.vault_state);
        }
        s.last_frame_ms = millis() - 16;
        s.tx_dirty = true;
    }

    // Non-blocking 60 FPS animation tick — safe to call from loop(), PBKDF2, and UART waits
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
        bool urgent = (s.tx_dirty || s.rx_dirty) && elapsed >= 8;
        if (!urgent && elapsed < 16) return; // ~60 FPS (or ~120 FPS during TX/RX flashes)
        s.tx_dirty = false;
        s.rx_dirty = false;
        s.last_frame_ms = now;

        // Auto-recover from temporary AuthError flash back to Locked
        if (s.flash_anim == FlashAnim::Off &&
            s.vault_state == VaultLedState::AuthError &&
            static_cast<int32_t>(now - s.auth_err_until_ms) >= 0) {
            s.vault_state = VaultLedState::Locked;
            apply_vault_target(VaultLedState::Locked);
        }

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
        float cur_r, cur_g, cur_b;
        float tgt_r, tgt_g, tgt_b;
        float cur_period;
        float tgt_period;
        float min_bri;
        float max_bri;
        float phase;
        float glow; // TX/RX activity flash envelope (0..1)
    };

    struct StripState {
        rmt_obj_t* rmt;
        bool initialized;
        uint32_t last_frame_ms;
        uint32_t auth_err_until_ms;
        volatile uint32_t tx_hold_until_ms;
        volatile uint32_t rx_hold_until_ms;
        volatile bool tx_dirty;
        volatile bool rx_dirty;
        HostLinkState host_state;
        VaultLedState vault_state;
        FlashAnim flash_anim;
        uint8_t brightness_idx;
        bool bri_loaded;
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

    static void set_target(uint8_t idx, float r, float g, float b,
                           float period_sec, float min_bri, float max_bri) {
        if (idx >= WS2812B_COUNT) return;
        LedChannel& ch = state().leds[idx];
        ch.tgt_r = r;
        ch.tgt_g = g;
        ch.tgt_b = b;
        ch.tgt_period = period_sec;
        ch.min_bri = min_bri;
        ch.max_bri = max_bri;
    }

    // LED 0 (TX) base = classic PC Link indication
    static void apply_host_target(HostLinkState link) {
        if (link == HostLinkState::Connected) {
            // Connected to PC: slow, calm blue breathing
            set_target(0, 15.0f, 100.0f, 255.0f, 4.4f, 0.18f, 0.85f);
        } else {
            // Disconnected from PC: breathing red
            set_target(0, 255.0f, 18.0f, 18.0f, 2.4f, 0.08f, 0.92f);
        }
    }

    // LED 1 (RX) base = classic Vault Status indication
    static void apply_vault_target(VaultLedState vst) {
        switch (vst) {
            case VaultLedState::NoSd:
                // Deep crimson fast breath — missing SD card
                set_target(1, 255.0f, 12.0f, 12.0f, 1.2f, 0.08f, 0.88f);
                break;
            case VaultLedState::Uninitialized:
                // Soft violet breath — ready for Setup Wizard
                set_target(1, 175.0f, 75.0f, 255.0f, 2.8f, 0.14f, 0.78f);
                break;
            case VaultLedState::Locked:
                // Warm amber-red breath — vault locked
                set_target(1, 255.0f, 85.0f, 0.0f, 2.8f, 0.14f, 0.78f);
                break;
            case VaultLedState::Unlocking:
                // Sky cyan-blue fast breath — verifying PBKDF2 password
                set_target(1, 70.0f, 175.0f, 255.0f, 0.85f, 0.22f, 0.92f);
                break;
            case VaultLedState::Unlocked:
                // Emerald green calm breath — vault unlocked & mounted
                set_target(1, 0.0f, 235.0f, 105.0f, 3.2f, 0.18f, 0.82f);
                break;
            case VaultLedState::AuthError:
                // Bright scarlet pulse — wrong password
                set_target(1, 255.0f, 10.0f, 10.0f, 0.55f, 0.15f, 1.0f);
                break;
        }
    }

    static void pulse_activity(uint8_t idx, uint32_t bytes) {
        StripState& s = state();
        if (!s.initialized || bytes == 0) return;

        uint32_t baud = Serial.baudRate();
        if (baud < 115200) baud = 115200;
        // 8N1 = 10 bits/byte -> wire time in ms = bytes * 10000 / baud.
        uint32_t dur = static_cast<uint32_t>((static_cast<uint64_t>(bytes) * 10000ULL) / baud);
        if (dur < 8) dur = 8;     // make even tiny 42-byte PING replies a crisp visible flash
        if (dur > 400) dur = 400; // bound the hold so queues never freeze the flash on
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
        const bool activity_on = (s.flash_anim == FlashAnim::Off);
        // Activity flashes get a perceptual boost over the dim ambient breathing level,
        // while still respecting the 5-step brightness setting (never exceeding 100%).
        const float act_scale = fminf(1.0f, global_bri * 2.6f + 0.02f);

        // Smooth exponential color crossfade (~350ms settle time)
        float color_alpha = 1.0f - expf(-dt * 6.5f);
        float period_alpha = 1.0f - expf(-dt * 4.0f);

        for (int i = 0; i < WS2812B_COUNT; ++i) {
            LedChannel& ch = s.leds[i];

            ch.cur_r += (ch.tgt_r - ch.cur_r) * color_alpha;
            ch.cur_g += (ch.tgt_g - ch.cur_g) * color_alpha;
            ch.cur_b += (ch.tgt_b - ch.cur_b) * color_alpha;
            ch.cur_period += (ch.tgt_period - ch.cur_period) * period_alpha;

            float period = (ch.cur_period > 0.2f) ? ch.cur_period : 0.2f;
            ch.phase += (TWO_PI_F / period) * dt;
            if (ch.phase >= TWO_PI_F) ch.phase -= TWO_PI_F;

            // Classic breathing envelope: soft squared cosine, LED1 phase-shifted by 0.9 rad
            float phase_eval = (i == 1) ? (ch.phase + 0.9f) : ch.phase;
            float wave = 0.5f - 0.5f * cosf(phase_eval);
            float shaped = wave * wave;
            float bri = ch.min_bri + (ch.max_bri - ch.min_bri) * shaped;
            float base_scale = bri * global_bri;
            float r = ch.cur_r;
            float g = ch.cur_g;
            float b = ch.cur_b;
            float scale = base_scale;

            // TX (LED0) / RX (LED1) flash overlay on top of the old status breathing
            if (activity_on) {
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

                if (ch.glow > 0.0f) {
                    float w = fminf(1.0f, ch.glow);
                    float flash_r, flash_g, flash_b;
                    if (i == LED_TX) {
                        // TX: electric cyan-blue
                        flash_r = 0.0f; flash_g = 150.0f; flash_b = 255.0f;
                    } else {
                        // RX: emerald green
                        flash_r = 20.0f; flash_g = 255.0f; flash_b = 115.0f;
                    }
                    r = r * (1.0f - w) + flash_r * w;
                    g = g * (1.0f - w) + flash_g * w;
                    b = b * (1.0f - w) + flash_b * w;
                    float flash_scale = powf(ch.glow, 0.80f) * act_scale;
                    scale = fminf(1.0f, base_scale + flash_scale);
                }
            } else {
                // Keep the flash envelope decaying while Flash Mode animation is shown
                ch.glow *= expf(-dt * 8.5f);
                if (ch.glow < 0.002f) ch.glow = 0.0f;
            }

            uint8_t out_r = clamp_byte(r * scale);
            uint8_t out_g = clamp_byte(g * scale);
            uint8_t out_b = clamp_byte(b * scale);
            encode_grb(&s.rmt_buf[i * 24], out_r, out_g, out_b);
        }

        // Non-blocking hardware RMT transmission (does NOT disable UART interrupts!)
        rmtWrite(s.rmt, s.rmt_buf, WS2812B_COUNT * 24);
    }
};
