#pragma once
#include <Arduino.h>
#include <stdint.h>

// External momentary push-button on GPIO 16 (IO16 -> GND, internal pull-up):
// - Short press: immediately locks the vault.
// - Long hold (>= 5 seconds): enters ESP32 ROM UART Download Mode for flashing.
constexpr uint8_t PIN_LOCK_BUTTON = 16;

enum class ButtonEvent : uint8_t {
    None = 0,
    Pressed,        // Triggered once immediately on press edge (debounced) -> lock vault
    HoldProgress,   // Button is being held (> 1s, < 5s) -> show visual countdown cue
    LongHoldFlash,  // Triggered once when held >= 5 seconds -> enter UART download mode
    ReleasedEarly,  // Released before 5 seconds -> cancel countdown visual cue
};

class LockButton {
public:
    static void init() {
        pinMode(PIN_LOCK_BUTTON, INPUT_PULLUP);
        BtnState& s = state();
        bool raw = (digitalRead(PIN_LOCK_BUTTON) == LOW);
        s.last_raw = raw;
        s.stable_pressed = raw;
        s.last_change_ms = millis();
        s.pressed_at_ms = s.last_change_ms;
        s.hold_cue_sent = false;
        s.long_hold_fired = false;
    }

    static ButtonEvent poll() {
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
                s.pressed_at_ms = now;
                s.hold_cue_sent = false;
                s.long_hold_fired = false;
                return ButtonEvent::Pressed;
            } else {
                bool was_holding = s.hold_cue_sent && !s.long_hold_fired;
                s.hold_cue_sent = false;
                s.long_hold_fired = false;
                if (was_holding) {
                    return ButtonEvent::ReleasedEarly;
                }
            }
        }

        if (s.stable_pressed && !s.long_hold_fired) {
            uint32_t held_ms = now - s.pressed_at_ms;
            if (held_ms >= FLASH_HOLD_MS) {
                s.long_hold_fired = true;
                return ButtonEvent::LongHoldFlash;
            }
            if (held_ms >= HOLD_CUE_MS && !s.hold_cue_sent) {
                s.hold_cue_sent = true;
                return ButtonEvent::HoldProgress;
            }
        }
        return ButtonEvent::None;
    }

private:
    static constexpr uint32_t DEBOUNCE_MS = 50;
    static constexpr uint32_t HOLD_CUE_MS = 1000;
    static constexpr uint32_t FLASH_HOLD_MS = 5000;

    struct BtnState {
        bool last_raw;
        bool stable_pressed;
        uint32_t last_change_ms;
        uint32_t pressed_at_ms;
        bool hold_cue_sent;
        bool long_hold_fired;
    };

    static BtnState& state() {
        static BtnState s = {false, false, 0, 0, false, false};
        return s;
    }
};
