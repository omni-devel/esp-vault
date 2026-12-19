#pragma once
#include <Arduino.h>
#include "ws2812.h"
#include <math.h>
#include <stdint.h>

// ESP32-CAM AI-Thinker built-in red status LED is on GPIO 33 (active LOW).
// Note: GPIO 4 is the high-power white flash LED; we keep it OFF by using 1-bit SDMMC mode.
constexpr uint8_t PIN_STATUS_LED = 33;
constexpr uint8_t PIN_FLASH_LED = 4;

// Single red LED = all persistent device status animations, driven by a hardware LEDC PWM
// channel (5 kHz, 8-bit). Every animation below is 100% non-blocking: tick() only advances
// time-based envelopes and writes a new PWM duty when it actually changes.
//   NoSd          -> urgent double-beat "lub-dub" alarm heartbeat (1.15 s)
//   Uninitialized -> dreamy slow breath (3.0 s) — ready for Setup Wizard
//   Locked        -> calm low resting breath (3.2 s)
//   Unlocking     -> ascending "loading sweep" (0.85 s) while PBKDF2 verifies the password
//   Unlocked      -> gentle lub-dub heartbeat over a soft breathing floor (2.1 s)
//   AuthError     -> angry triple-flutter strobe for 1.8 s, then auto-recovers to Locked
//   FlashCountdown-> fast energetic throb while the button is held toward 5 s
//   FlashActive   -> steady calm breathing while waiting for `esp-vault flash`
// Transient events (boot, lock, unlock, format, host connect/disconnect) play a one-shot
// multi-blink overlay on top of the current state animation and then resume it.
class StatusLed {
public:
    static void init() {
        LedState& s = state();
        pinMode(PIN_STATUS_LED, OUTPUT);
        digitalWrite(PIN_STATUS_LED, HIGH); // Active LOW: HIGH = off
        ledcSetup(LEDC_CHANNEL, LEDC_FREQ_HZ, LEDC_RES_BITS);
        ledcAttachPin(PIN_STATUS_LED, LEDC_CHANNEL);
        ledcWrite(LEDC_CHANNEL, 255); // Active LOW: 100% HIGH duty = LED off
        state().last_duty = 255;
        pinMode(PIN_FLASH_LED, OUTPUT);
        digitalWrite(PIN_FLASH_LED, LOW);
        // NOTE: Do NOT start WS2812B on GPIO 13 before SD_MMC.begin()!
        // GPIO 13 is wired to SD DAT3/CS on ESP32-CAM and must be HIGH during SD init.
        pinMode(PIN_WS2812B, INPUT_PULLUP);
        s.initialized = true;
        s.last_ms = millis();
    }

    // Soft background "twinkle": brightens the current animation while the microSD is busy.
    static void activity(uint16_t hold_ms = 25) {
        state().activity_until_ms = millis() + hold_ms;
    }

    // 100% non-blocking one-shot multi-blink overlay: zero delay() before UART responses!
    static void blink(uint8_t times, uint16_t on_ms = 45, uint16_t off_ms = 45) {
        if (times == 0) return;
        LedState& s = state();
        s.overlay_active = true;
        s.overlay_start_ms = millis();
        s.overlay_times = times;
        s.overlay_on_ms = on_ms;
        s.overlay_off_ms = off_ms;
    }

    // Handshake cue: two quick chirps on connect, one longer pulse on disconnect.
    static void set_host_state(HostLinkState link) {
        LedState& s = state();
        if (s.host_state == link) return;
        s.host_state = link;
        if (link == HostLinkState::Connected) {
            blink(2, 28, 42);
        } else {
            blink(1, 95, 0);
        }
    }

    static void set_vault_state(VaultLedState vst) {
        LedState& s = state();
        s.vault_state = vst;
        if (s.pattern == Pattern::FlashCountdown || s.pattern == Pattern::FlashActive) {
            return; // keep showing the OTA cue; vault state resumes after it ends
        }
        if (vst == VaultLedState::AuthError) {
            s.auth_err_until_ms = millis() + AUTH_ERR_MS;
        }
        set_pattern(pattern_for_vault(vst));
    }

    // Visual feedback while holding the button toward 5s Flash Mode (fast throb)
    static void set_flash_countdown(bool active) {
        LedState& s = state();
        if (active) {
            set_pattern(Pattern::FlashCountdown);
        } else if (s.pattern == Pattern::FlashCountdown) {
            restore_vault_pattern();
        }
    }

    // Steady calm breathing while USB Flash Mode is armed and waiting for `esp-vault flash`
    static void set_flash_mode_active(bool active) {
        LedState& s = state();
        if (active) {
            set_pattern(Pattern::FlashActive);
        } else if (s.pattern == Pattern::FlashActive || s.pattern == Pattern::FlashCountdown) {
            restore_vault_pattern();
        }
    }

    static void tick() {
        Ws2812Strip::tick();
        LedState& s = state();
        if (!s.initialized) return;

        uint32_t now = millis();
        uint32_t elapsed = now - s.last_ms;
        if (elapsed < 2) return; // ~500 updates/s max; LEDC writes are cheap
        s.last_ms = now;
        float dt = static_cast<float>(elapsed) * 0.001f;
        if (dt > 0.1f) dt = 0.1f;

        // AuthError automatically relaxes back to the Locked animation
        if (s.pattern == Pattern::AuthError &&
            static_cast<int32_t>(now - s.auth_err_until_ms) >= 0) {
            s.vault_state = VaultLedState::Locked;
            set_pattern(Pattern::Locked);
        }

        // One-shot blink overlay (boot / lock / unlock / format / host chirps)
        float target = 0.0f;
        bool overlay = false;
        if (s.overlay_active) {
            uint32_t oel = now - s.overlay_start_ms;
            uint32_t cycle = static_cast<uint32_t>(s.overlay_on_ms) + s.overlay_off_ms;
            uint32_t total = (s.overlay_times > 1)
                ? static_cast<uint32_t>(s.overlay_times - 1) * cycle + s.overlay_on_ms
                : static_cast<uint32_t>(s.overlay_on_ms);
            if (cycle == 0 || oel >= total) {
                s.overlay_active = false;
            } else {
                uint32_t idx = oel / cycle;
                uint32_t within = oel - idx * cycle;
                if (idx < s.overlay_times && within < s.overlay_on_ms) {
                    target = 1.0f;
                }
                overlay = true;
            }
        }

        s.phase += dt;
        if (s.phase > 1000.0f) {
            s.phase -= floorf(s.phase / 1000.0f) * 1000.0f;
        }

        if (!overlay) {
            target = base_level(s.pattern, s.phase);
        }

        // SD-activity shimmer: a subtle 11 Hz sparkle riding on top of the base animation
        bool act_held = s.activity_until_ms != 0 &&
                        static_cast<int32_t>(now - s.activity_until_ms) < 0;
        if (act_held) {
            s.activity_glow += (1.0f - s.activity_glow) * (1.0f - expf(-dt * 42.0f));
        } else {
            s.activity_glow *= expf(-dt * 7.0f);
        }
        if (s.activity_glow < 0.002f) s.activity_glow = 0.0f;
        if (s.activity_glow > 0.0f) {
            float shimmer = 0.5f + 0.5f * sinf(s.phase * TWO_PI_F * 11.0f);
            float boost = s.activity_glow * (0.08f + 0.15f * shimmer);
            target = fminf(1.0f, target + boost);
        }

        // Soft analog-feeling edges: quick fade-in, slightly slower fade-out
        float alpha = (target > s.cur_level)
            ? (1.0f - expf(-dt * 55.0f))
            : (1.0f - expf(-dt * 32.0f));
        s.cur_level += (target - s.cur_level) * alpha;
        if (s.cur_level < 0.004f) s.cur_level = 0.0f;

        uint32_t duty = static_cast<uint32_t>(s.cur_level * 255.0f + 0.5f);
        uint32_t hw_duty = 255u - duty; // Active LOW: invert PWM duty so brightness 0 = off
        if (hw_duty != s.last_duty) {
            ledcWrite(LEDC_CHANNEL, hw_duty);
            s.last_duty = hw_duty;
        }
    }

private:
    static constexpr uint8_t LEDC_CHANNEL = 15;
    static constexpr uint32_t LEDC_FREQ_HZ = 5000;
    static constexpr uint8_t LEDC_RES_BITS = 8;
    static constexpr float TWO_PI_F = 6.2831853f;
    static constexpr uint32_t AUTH_ERR_MS = 1800;

    enum class Pattern : uint8_t {
        Off = 0,
        NoSd,
        Uninitialized,
        Locked,
        Unlocking,
        Unlocked,
        AuthError,
        FlashCountdown,
        FlashActive,
    };

    struct LedState {
        bool initialized;
        uint32_t last_ms;
        Pattern pattern;
        float phase;
        float cur_level;
        uint32_t last_duty;
        VaultLedState vault_state;
        HostLinkState host_state;
        uint32_t auth_err_until_ms;
        // one-shot blink overlay
        bool overlay_active;
        uint32_t overlay_start_ms;
        uint16_t overlay_on_ms;
        uint16_t overlay_off_ms;
        uint8_t overlay_times;
        // SD-activity shimmer
        volatile uint32_t activity_until_ms;
        float activity_glow;
    };

    static LedState& state() {
        static LedState s = {};
        return s;
    }

    static Pattern pattern_for_vault(VaultLedState vst) {
        switch (vst) {
            case VaultLedState::NoSd:          return Pattern::NoSd;
            case VaultLedState::Uninitialized: return Pattern::Uninitialized;
            case VaultLedState::Locked:        return Pattern::Locked;
            case VaultLedState::Unlocking:     return Pattern::Unlocking;
            case VaultLedState::Unlocked:      return Pattern::Unlocked;
            case VaultLedState::AuthError:     return Pattern::AuthError;
        }
        return Pattern::Locked;
    }

    static void set_pattern(Pattern p) {
        LedState& s = state();
        s.pattern = p;
        s.phase = 0.0f;
    }

    static void restore_vault_pattern() {
        LedState& s = state();
        if (s.vault_state == VaultLedState::AuthError) {
            if (static_cast<int32_t>(millis() - s.auth_err_until_ms) >= 0) {
                s.vault_state = VaultLedState::Locked;
            }
        }
        set_pattern(pattern_for_vault(s.vault_state));
    }

    // Smooth Gaussian pulse centered at `center` with standard deviation `sigma` (seconds)
    static inline float bump(float x, float center, float sigma) {
        float d = (x - center) / sigma;
        return expf(-0.5f * d * d);
    }

    static float base_level(Pattern p, float t) {
        switch (p) {
            case Pattern::NoSd: {
                // Urgent "lub-dub" alarm heartbeat every 1.15 s — missing microSD
                float u = fmodf(t, 1.15f);
                float lub = bump(u, 0.10f, 0.045f);
                float dub = bump(u, 0.27f, 0.060f) * 0.82f;
                return fmaxf(lub, dub);
            }
            case Pattern::Uninitialized: {
                // Dreamy slow breath (3.0 s) — ready for Setup Wizard
                float w = 0.5f - 0.5f * cosf(TWO_PI_F * t / 3.0f);
                return 0.06f + 0.62f * w * w;
            }
            case Pattern::Locked: {
                // Calm, restful low breathing (3.2 s)
                float w = 0.5f - 0.5f * cosf(TWO_PI_F * t / 3.2f);
                float shaped = w * w * (0.55f + 0.45f * w);
                return 0.04f + 0.36f * shaped;
            }
            case Pattern::Unlocking: {
                // Ascending "loading sweep" (0.85 s cycle): smooth ramp then crisp reset
                float u = fmodf(t, 0.85f) / 0.85f;
                float rise = powf(u, 2.3f);
                float spark = bump(u, 0.62f, 0.07f) * 0.22f;
                return 0.07f + 0.82f * rise + spark * (1.0f - rise);
            }
            case Pattern::Unlocked: {
                // Gentle living heartbeat: soft breathing floor + lub-dub every 2.1 s
                float u = fmodf(t, 2.1f);
                float lub = bump(u, 0.16f, 0.055f) * 0.88f;
                float dub = bump(u, 0.37f, 0.075f) * 0.62f;
                float floor_w = 0.5f - 0.5f * cosf(TWO_PI_F * t / 2.1f);
                float floor_lvl = 0.04f + 0.075f * floor_w;
                return fmaxf(floor_lvl, fmaxf(lub, dub));
            }
            case Pattern::AuthError: {
                // Angry triple-flutter strobe (0.62 s cycle), auto-relaxes to Locked after 1.8 s
                float u = fmodf(t, 0.62f);
                if ((u >= 0.020f && u < 0.085f) ||
                    (u >= 0.150f && u < 0.215f) ||
                    (u >= 0.280f && u < 0.345f)) {
                    return 1.0f;
                }
                return 0.0f;
            }
            case Pattern::FlashCountdown: {
                // Fast energetic throb while holding the button toward 5 s
                float w = 0.5f - 0.5f * cosf(TWO_PI_F * t / 0.28f);
                return 0.14f + 0.86f * w * w;
            }
            case Pattern::FlashActive: {
                // Steady calm breathing while waiting for `esp-vault flash` (1.3 s)
                float w = 0.5f - 0.5f * cosf(TWO_PI_F * t / 1.3f);
                return 0.30f + 0.68f * w;
            }
            case Pattern::Off:
            default:
                return 0.0f;
        }
    }
};

// Non-blocking RAII guard: gives the status LED a soft SD-activity shimmer without blocking transfers.
class SdActivityLed {
public:
    explicit SdActivityLed(uint16_t pulse_ms = 25) {
        StatusLed::activity(pulse_ms);
    }
};
