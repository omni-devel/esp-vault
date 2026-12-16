#pragma once
#include <Arduino.h>
#include "ws2812.h"

// ESP32-CAM AI-Thinker built-in red status LED is on GPIO 33 (active LOW).
// Note: GPIO 4 is the high-power white flash LED; we keep it OFF by using 1-bit SDMMC mode.
constexpr uint8_t PIN_STATUS_LED = 33;
constexpr uint8_t PIN_FLASH_LED = 4;

class StatusLed {
public:
    static void init() {
        pinMode(PIN_STATUS_LED, OUTPUT);
        off();
        pinMode(PIN_FLASH_LED, OUTPUT);
        digitalWrite(PIN_FLASH_LED, LOW);
        // NOTE: Do NOT start WS2812B on GPIO 13 before SD_MMC.begin()!
        // GPIO 13 is wired to SD DAT3/CS on ESP32-CAM and must be HIGH during SD init.
        pinMode(PIN_WS2812B, INPUT_PULLUP);
    }

    static inline void on() {
        digitalWrite(PIN_STATUS_LED, LOW); // Active LOW
    }

    static inline void off() {
        digitalWrite(PIN_STATUS_LED, HIGH);
    }

    // 100% non-blocking single pulse: zero delay(), auto-clears from loop().
    static void pulse_async(uint16_t duration_ms = 25) {
        LedState& s = state();
        if (s.remaining_edges > 1) {
            return; // Don't clobber an active multi-blink status pattern
        }
        on();
        s.led_on = true;
        s.remaining_edges = 1;
        s.next_edge_ms = millis() + duration_ms;
    }

    // 100% non-blocking multi-blink pattern: zero delay() before sending UART responses!
    static void blink(uint8_t times, uint16_t on_ms = 45, uint16_t off_ms = 45) {
        if (times == 0) return;
        LedState& s = state();
        s.on_ms = on_ms;
        s.off_ms = off_ms;
        on();
        s.led_on = true;
        // Total remaining state transitions: (times * 2 - 1), ending in OFF state
        s.remaining_edges = static_cast<uint8_t>(times * 2 - 1);
        s.next_edge_ms = millis() + s.on_ms;
    }

    static void tick() {
        Ws2812Strip::tick();
        LedState& s = state();
        if (s.remaining_edges == 0) return;
        uint32_t now = millis();
        if (static_cast<int32_t>(now - s.next_edge_ms) < 0) return;

        s.remaining_edges--;
        if (s.remaining_edges == 0) {
            off();
            s.led_on = false;
            return;
        }
        if (s.led_on) {
            off();
            s.led_on = false;
            s.next_edge_ms = now + s.off_ms;
        } else {
            on();
            s.led_on = true;
            s.next_edge_ms = now + s.on_ms;
        }
    }

private:
    struct LedState {
        uint32_t next_edge_ms;
        uint16_t on_ms;
        uint16_t off_ms;
        uint8_t remaining_edges;
        bool led_on;
    };

    static LedState& state() {
        static LedState s = {0, 45, 45, 0, false};
        return s;
    }
};

// Non-blocking RAII guard: triggers the built-in LED & WS2812B shimmer without blocking SD transfers.
class SdActivityLed {
public:
    explicit SdActivityLed(uint16_t pulse_ms = 25) {
        StatusLed::pulse_async(pulse_ms);
        Ws2812Strip::pulse_activity();
    }
};
