#pragma once
#include <Arduino.h>
#include <stdint.h>

// External momentary push-button for instant hardware vault lock.
// Wiring: connect a normally-open button between GPIO 16 (IO16) and GND.
// No external resistor needed (uses internal pull-up; PSRAM is not enabled).
constexpr uint8_t PIN_LOCK_BUTTON = 16;

class LockButton {
public:
    static void init() {
        pinMode(PIN_LOCK_BUTTON, INPUT_PULLUP);
        BtnState& s = state();
        bool raw = (digitalRead(PIN_LOCK_BUTTON) == LOW);
        s.last_raw = raw;
        s.stable_pressed = raw;
        s.last_change_ms = millis();
    }

    // Non-blocking debounced rising-edge detector (returns true once per button press).
    static bool poll_pressed() {
        BtnState& s = state();
        bool raw = (digitalRead(PIN_LOCK_BUTTON) == LOW);
        uint32_t now = millis();

        if (raw != s.last_raw) {
            s.last_raw = raw;
            s.last_change_ms = now;
        }

        if ((now - s.last_change_ms) >= DEBOUNCE_MS && raw != s.stable_pressed) {
            s.stable_pressed = raw;
            if (s.stable_pressed) {
                return true; // Button just pressed (active LOW)
            }
        }
        return false;
    }

private:
    static constexpr uint32_t DEBOUNCE_MS = 50;

    struct BtnState {
        bool last_raw;
        bool stable_pressed;
        uint32_t last_change_ms;
    };

    static BtnState& state() {
        static BtnState s = {false, false, 0};
        return s;
    }
};
