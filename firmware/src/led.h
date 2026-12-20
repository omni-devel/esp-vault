#pragma once
#include <Arduino.h>
#include "ws2812.h"
#include <math.h>
#include <stdint.h>

// ESP32-CAM AI-Thinker built-in red status LED is on GPIO 33 (active LOW).
// Note: GPIO 4 is the high-power white flash LED; we keep it OFF by using 1-bit SDMMC mode.
constexpr uint8_t PIN_STATUS_LED = 33;
constexpr uint8_t PIN_FLASH_LED = 4;

// Built-in red LED = old event-only behaviour (boot / lock / unlock / format / change-password
// blinks). It does NOT run continuous animations; all persistent status indication lives on
// the WS2812B strip (see ws2812.h). GPIO 33 is driven via hardware LEDC PWM so blink edges
// are smooth and 100% non-blocking (zero delay() before UART responses).
// This class also forwards state changes to Ws2812Strip so storage.cpp / main.cpp keep a
// single entry point for LED state updates.
class StatusLed {
public:
    static void init() {
        LedState& s = state();
        pinMode(PIN_STATUS_LED, OUTPUT);
        digitalWrite(PIN_STATUS_LED, HIGH); // Active LOW: HIGH = off
        ledcSetup(LEDC_CHANNEL, LEDC_FREQ_HZ, LEDC_RES_BITS);
        ledcAttachPin(PIN_STATUS_LED, LEDC_CHANNEL);
        ledcWrite(LEDC_CHANNEL, 255); // Active LOW: 100% HIGH duty = LED off
        s.last_duty = 255;
        pinMode(PIN_FLASH_LED, OUTPUT);
        digitalWrite(PIN_FLASH_LED, LOW);
        // NOTE: Do NOT start WS2812B on GPIO 13 before SD_MMC.begin()!
        // GPIO 13 is wired to SD DAT3/CS on ESP32-CAM and must be HIGH during SD init.
        pinMode(PIN_WS2812B, INPUT_PULLUP);
        s.initialized = true;
        s.last_ms = millis();
    }

    // No-op kept for API compatibility: SD activity is visible via WS2812 TX/RX flashes.
    static void activity(uint16_t /*hold_ms*/ = 25) {}

    // Forwarded to the WS2812B strip (LED0 = TX / PC link, LED1 = RX / vault status).
    static void set_host_state(HostLinkState link) {
        Ws2812Strip::set_host_state(link);
    }

    static void set_vault_state(VaultLedState vst) {
        Ws2812Strip::set_vault_state(vst);
    }

    static void set_flash_countdown(bool active) {
        Ws2812Strip::set_flash_countdown(active);
    }

    static void set_flash_mode_active(bool active) {
        Ws2812Strip::set_flash_mode_active(active);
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

    static void tick() {
        Ws2812Strip::tick();
        LedState& s = state();
        if (!s.initialized) return;

        uint32_t now = millis();
        uint32_t elapsed = now - s.last_ms;
        if (elapsed < 4) return; // ~250 updates/s max; LEDC writes are cheap
        s.last_ms = now;
        float dt = static_cast<float>(elapsed) * 0.001f;
        if (dt > 0.1f) dt = 0.1f;

        float target = 0.0f;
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
            }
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

    struct LedState {
        bool initialized;
        uint32_t last_ms;
        float cur_level;
        uint32_t last_duty;
        // one-shot blink overlay
        bool overlay_active;
        uint32_t overlay_start_ms;
        uint16_t overlay_on_ms;
        uint16_t overlay_off_ms;
        uint8_t overlay_times;
    };

    static LedState& state() {
        static LedState s = {};
        return s;
    }
};

// Non-blocking RAII guard kept for API compatibility; event blinks still come from StatusLed.
class SdActivityLed {
public:
    explicit SdActivityLed(uint16_t pulse_ms = 25) {
        StatusLed::activity(pulse_ms);
    }
};
