#pragma once
#include <Arduino.h>
#include <stdint.h>

// External momentary push-button on GPIO 16 (IO16 -> GND, internal pull-up):
// - 1 short click: locks the vault.
// - 2 quick clicks (double-click): cycles WS2812B brightness upward (5 levels) WITHOUT locking.
// - Long hold (>= 5 seconds): enters ESP32 ROM UART Download Mode for flashing.
constexpr uint8_t PIN_LOCK_BUTTON = 16;

enum class ButtonEvent : uint8_t {
    None = 0,
    SingleClick,    // 1 short click (confirmed after double-click window) -> lock vault
    DoubleClick,    // 2 quick clicks -> cycle brightness upward (no lock)
    HoldProgress,   // Held >= 1s -> show Flash Mode countdown cue
    LongHoldFlash,  // Held >= 5s -> enter ROM UART Download Mode
    ReleasedEarly,  // Released between 1s and 5s -> cancel countdown cue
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
        s.first_release_ms = 0;
        s.waiting_second_click = false;
        s.suppress_release = false;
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
                if (s.waiting_second_click) {
                    // 2nd press within double-click window -> change brightness without locking!
                    s.waiting_second_click = false;
                    s.suppress_release = true;
                    return ButtonEvent::DoubleClick;
                }
            } else {
                if (s.suppress_release) {
                    s.suppress_release = false;
                    return ButtonEvent::None;
                }
                if (s.long_hold_fired) {
                    s.long_hold_fired = false;
                    return ButtonEvent::None;
                }
                if (s.hold_cue_sent) {
                    s.hold_cue_sent = false;
                    return ButtonEvent::ReleasedEarly;
                }
                // Clean short tap (< 1s): wait briefly for a potential 2nd click
                s.waiting_second_click = true;
                s.first_release_ms = now;
                return ButtonEvent::None;
            }
        }

        // Confirm single click once the double-click window expires
        if (!s.stable_pressed && s.waiting_second_click &&
            (now - s.first_release_ms) >= DOUBLE_CLICK_WINDOW_MS) {
            s.waiting_second_click = false;
            return ButtonEvent::SingleClick;
        }

        // Long-hold detection (only on a normal press, not after a double-click)
        if (s.stable_pressed && !s.suppress_release && !s.long_hold_fired) {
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
    static constexpr uint32_t DEBOUNCE_MS = 40;
    static constexpr uint32_t DOUBLE_CLICK_WINDOW_MS = 320;
    static constexpr uint32_t HOLD_CUE_MS = 1000;
    static constexpr uint32_t FLASH_HOLD_MS = 5000;

    struct BtnState {
        bool last_raw;
        bool stable_pressed;
        uint32_t last_change_ms;
        uint32_t pressed_at_ms;
        uint32_t first_release_ms;
        bool waiting_second_click;
        bool suppress_release;
        bool hold_cue_sent;
        bool long_hold_fired;
    };

    static BtnState& state() {
        static BtnState s = {false, false, 0, 0, 0, false, false, false, false};
        return s;
    }
};
