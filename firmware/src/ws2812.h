#pragma once
#include <Arduino.h>
#include <esp32-hal-rmt.h>
#include <math.h>
#include <stdint.h>

// WS2812B data pin on ESP32-CAM AI-Thinker.
// GPIO 13 is 100% free in 1-bit SD_MMC mode and is NOT a boot-strapping pin.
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

class Ws2812Strip {
public:
    static void init() {
        StripState& s = state();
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

    static void set_host_state(HostLinkState link) {
        StripState& s = state();
        s.host_state = link;
        apply_host_target(link);
    }

    static void set_vault_state(VaultLedState vst) {
        StripState& s = state();
        if (vst == VaultLedState::AuthError) {
            s.auth_err_until_ms = millis() + 1800;
        }
        s.vault_state = vst;
        apply_vault_target(vst);
    }

    // Subtle shimmer on LED 0 when UART/SD traffic occurs
    static void pulse_activity() {
        StripState& s = state();
        s.activity_boost = 0.45f;
    }

    // Visual feedback while holding the button toward 5s Flash Mode (fast magenta pulse)
    static void set_flash_countdown(bool active) {
        StripState& s = state();
        if (active) {
            set_target(0, 230.0f, 40.0f, 255.0f, 0.55f, 0.20f, 1.0f);
            set_target(1, 230.0f, 40.0f, 255.0f, 0.55f, 0.20f, 1.0f);
        } else {
            apply_host_target(s.host_state);
            apply_vault_target(s.vault_state);
        }
    }

    // Immediately pushes a steady distinct white-magenta color to both LEDs before
    // handing the CPU over to ESP32 ROM UART Download Mode (blocking RMT flush).
    static void show_flash_mode_solid() {
        StripState& s = state();
        if (!s.initialized) {
            init();
        }
        if (!s.initialized || s.rmt == nullptr) return;
        const uint8_t r = clamp_byte(255.0f * 0.14f);
        const uint8_t g = clamp_byte(70.0f * 0.14f);
        const uint8_t b = clamp_byte(255.0f * 0.14f);
        for (int i = 0; i < WS2812B_COUNT; ++i) {
            encode_grb(&s.rmt_buf[i * 24], r, g, b);
        }
        rmtWriteBlocking(s.rmt, s.rmt_buf, WS2812B_COUNT * 24);
    }

    // Non-blocking 60 FPS animation tick — safe to call from loop(), PBKDF2, and UART waits
    static void tick() {
        StripState& s = state();
        uint32_t now = millis();

        if (!s.initialized) {
            // Self-healing: if RMT init failed or was never run (e.g. SD init path
            // changed), retry every 500 ms so the strip always comes up on its own.
            if (!s.suspended && (now - s.last_init_try_ms) >= 500) {
                s.last_init_try_ms = now;
                init();
            }
            return;
        }

        uint32_t elapsed = now - s.last_frame_ms;
        if (elapsed < 16) return; // ~60 FPS cap (well above WS2812B 50us latch time)
        s.last_frame_ms = now;

        // Auto-recover from temporary AuthError flash back to Locked
        if (s.vault_state == VaultLedState::AuthError &&
            static_cast<int32_t>(now - s.auth_err_until_ms) >= 0) {
            s.vault_state = VaultLedState::Locked;
            apply_vault_target(VaultLedState::Locked);
        }

        float dt = static_cast<float>(elapsed) * 0.001f;
        if (dt > 0.1f) dt = 0.1f; // Clamp delta after long blocking ops
        render(dt);
    }

private:
    struct LedChannel {
        float cur_r = 0.0f, cur_g = 0.0f, cur_b = 0.0f;
        float tgt_r = 0.0f, tgt_g = 0.0f, tgt_b = 0.0f;
        float cur_period = 2.8f;
        float tgt_period = 2.8f;
        float min_bri = 0.15f;
        float max_bri = 0.65f;
        float phase = 0.0f;
    };

    struct StripState {
        rmt_obj_t* rmt;
        bool initialized;
        uint32_t last_frame_ms;
        uint32_t auth_err_until_ms;
        HostLinkState host_state;
        VaultLedState vault_state;
        float activity_boost;
        LedChannel leds[WS2812B_COUNT];
        rmt_data_t rmt_buf[WS2812B_COUNT * 24];
        bool suspended;
        uint32_t last_init_try_ms;
    };

    // Ultra-low night-friendly brightness cap (~7.5% peak PWM -> ~2-3 mA total for 2 LEDs)
    static constexpr float GLOBAL_BRIGHTNESS = 0.075f;
    static constexpr float TWO_PI_F = 6.2831853f;

    static StripState& state() {
        static StripState s = {
            nullptr, false, 0, 0,
            HostLinkState::Disconnected,
            VaultLedState::NoSd,
            0.0f,
            {},
            {}
        };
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

    static void apply_host_target(HostLinkState link) {
        if (link == HostLinkState::Connected) {
            // Crisp electric cyan — calm subtle glow when connected to PC
            set_target(0, 0.0f, 195.0f, 255.0f, 4.0f, 0.45f, 0.78f);
        } else {
            // Warm amber — soft, pronounced pulse when not connected to PC
            set_target(0, 255.0f, 110.0f, 0.0f, 2.2f, 0.06f, 0.92f);
        }
    }

    static void apply_vault_target(VaultLedState vst) {
        switch (vst) {
            case VaultLedState::NoSd:
                // Deep crimson — missing SD card
                set_target(1, 255.0f, 18.0f, 18.0f, 1.3f, 0.08f, 0.78f);
                break;
            case VaultLedState::Uninitialized:
                // Soft violet — ready for initial setup wizard
                set_target(1, 175.0f, 80.0f, 255.0f, 2.8f, 0.14f, 0.68f);
                break;
            case VaultLedState::Locked:
                // Ruby red — vault locked
                set_target(1, 255.0f, 32.0f, 44.0f, 2.8f, 0.14f, 0.68f);
                break;
            case VaultLedState::Unlocking:
                // Cool sky-indigo — verifying PBKDF2 password
                set_target(1, 90.0f, 165.0f, 255.0f, 0.85f, 0.22f, 0.90f);
                break;
            case VaultLedState::Unlocked:
                // Emerald green — vault unlocked & active
                set_target(1, 0.0f, 235.0f, 115.0f, 3.0f, 0.18f, 0.75f);
                break;
            case VaultLedState::AuthError:
                // Bright scarlet pulse — wrong password
                set_target(1, 255.0f, 10.0f, 10.0f, 0.55f, 0.15f, 1.0f);
                break;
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

        // Smooth exponential color crossfade (~350ms settle time)
        float color_alpha = 1.0f - expf(-dt * 6.5f);
        float period_alpha = 1.0f - expf(-dt * 4.0f);

        // Decay activity shimmer smoothly
        if (s.activity_boost > 0.001f) {
            s.activity_boost *= expf(-dt * 8.0f);
        } else {
            s.activity_boost = 0.0f;
        }

        for (int i = 0; i < WS2812B_COUNT; ++i) {
            LedChannel& ch = s.leds[i];

            ch.cur_r += (ch.tgt_r - ch.cur_r) * color_alpha;
            ch.cur_g += (ch.tgt_g - ch.cur_g) * color_alpha;
            ch.cur_b += (ch.tgt_b - ch.cur_b) * color_alpha;
            ch.cur_period += (ch.tgt_period - ch.cur_period) * period_alpha;

            // Advance breathing phase
            float period = (ch.cur_period > 0.2f) ? ch.cur_period : 0.2f;
            ch.phase += (TWO_PI_F / period) * dt;
            if (ch.phase >= TWO_PI_F) {
                ch.phase -= TWO_PI_F;
            }

            // Slight harmonic offset on LED 1 so both LEDs breathe organically
            float phase_eval = (i == 1) ? (ch.phase + 0.9f) : ch.phase;
            float wave = 0.5f - 0.5f * cosf(phase_eval); // 0.0 .. 1.0 smooth cosine
            // Perceptual ease-in-out curve keeps low-power pulsing silky smooth with accurate hues
            float shaped = wave * wave;
            float bri = ch.min_bri + (ch.max_bri - ch.min_bri) * shaped;

            if (i == 0 && s.activity_boost > 0.0f) {
                bri += s.activity_boost * 0.5f;
                if (bri > 1.0f) bri = 1.0f;
            }

            float scale = bri * GLOBAL_BRIGHTNESS;
            uint8_t out_r = clamp_byte(ch.cur_r * scale);
            uint8_t out_g = clamp_byte(ch.cur_g * scale);
            uint8_t out_b = clamp_byte(ch.cur_b * scale);

            encode_grb(&s.rmt_buf[i * 24], out_r, out_g, out_b);
        }

        // Non-blocking hardware RMT transmission (does NOT disable UART interrupts!)
        rmtWrite(s.rmt, s.rmt_buf, WS2812B_COUNT * 24);
    }
};
