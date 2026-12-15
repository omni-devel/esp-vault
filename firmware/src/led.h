#pragma once
#include <Arduino.h>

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
    }

    static void on() {
        digitalWrite(PIN_STATUS_LED, LOW); // Active LOW
    }

    static void off() {
        digitalWrite(PIN_STATUS_LED, HIGH);
    }

    // Non-blocking activity pulse: turns LED ON immediately with ZERO delay(),
    // and turns it OFF automatically from loop() after `duration_ms`.
    static void pulse_async(uint16_t duration_ms = 35) {
        on();
        off_at_ms_ = millis() + duration_ms;
        active_ = true;
    }

    static void tick() {
        if (active_ && static_cast<int32_t>(millis() - off_at_ms_) >= 0) {
            off();
            active_ = false;
        }
    }

    static void blink(uint8_t times, uint16_t on_ms = 50, uint16_t off_ms = 50) {
        active_ = false;
        for (uint8_t i = 0; i < times; ++i) {
            on();
            delay(on_ms);
            off();
            if (i + 1 < times) {
                delay(off_ms);
            }
        }
    }

private:
    static inline uint32_t off_at_ms_ = 0;
    static inline bool active_ = false;
};

// Non-blocking RAII guard: triggers the built-in LED without blocking SD transfers.
class SdActivityLed {
public:
    explicit SdActivityLed(uint16_t pulse_ms = 30) {
        StatusLed::pulse_async(pulse_ms);
    }
};
