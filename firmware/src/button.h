#pragma once
#include <Arduino.h>
#include <stdint.h>

// External momentary push-button on GPIO 16 (IO16 -> GND, internal pull-up):
// - On Dashboard / headless:
//     * 1 short click: opens OLED menu (if display attached).
//     * 2 quick clicks: optional hint / non-destructive cue (never locks).
//     * 3 quick clicks (triple-click): locks the vault immediately.
//     * Long hold (>= 5 seconds): enters USB Serial OTA Flash Mode.
// - Inside OLED UI overlays (Menu / Value Bar / Screensaver):
//     * `instant_single_click = true`: every short tap fires `SingleClick` immediately
//       on release without multi-click delay and never triggers triple-click lock.
//     * Hold >= ~0.85 s fires `HoldProgress` to confirm/back in menu & value pages.
constexpr uint8_t PIN_LOCK_BUTTON = 16;

enum class ButtonEvent : uint8_t {
    None = 0,
    SingleClick,    // 1 short click
    DoubleClick,    // 2 quick clicks (Dashboard only)
    TripleClick,    // 3 quick clicks -> lock vault (Dashboard / headless only)
    HoldProgress,   // Held >= HOLD_CUE_MS -> menu confirm or Flash Mode countdown cue
    LongHoldFlash,  // Held >= 5s -> enter USB Serial OTA Flash Mode
    ReleasedEarly,  // Released between HOLD_CUE_MS and 5s -> cancel countdown cue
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
        s.last_release_ms = 0;
        s.pending_clicks = 0;
        s.suppress_release = false;
        s.hold_cue_sent = false;
        s.long_hold_fired = false;
    }

    static bool is_pressed_hold_ms(uint32_t* out_held_ms = nullptr) {
        BtnState& s = state();
        if (!s.stable_pressed || s.suppress_release || s.long_hold_fired) {
            if (out_held_ms) *out_held_ms = 0;
            return false;
        }
        if (out_held_ms) {
            *out_held_ms = millis() - s.pressed_at_ms;
        }
        return true;
    }

    static ButtonEvent poll(bool instant_single_click = false) {
        BtnState& s = state();
        bool raw = (digitalRead(PIN_LOCK_BUTTON) == LOW);
        uint32_t now = millis();

        if (instant_single_click) {
            // Never carry stale multi-click counts into or across menu/screensaver navigation
            s.pending_clicks = 0;
        }

        if (raw != s.last_raw) {
            s.last_raw = raw;
            s.last_change_ms = now;
        }

        const uint32_t hold_cue_ms = instant_single_click ? MENU_HOLD_MS : HOLD_CUE_MS;

        if ((now - s.last_change_ms) >= DEBOUNCE_MS && raw != s.stable_pressed) {
            s.stable_pressed = raw;
            if (s.stable_pressed) {
                s.pressed_at_ms = now;
                s.hold_cue_sent = false;
                s.long_hold_fired = false;
                if (!instant_single_click && s.pending_clicks >= 2 &&
                    (now - s.last_release_ms) < MULTI_CLICK_WINDOW_MS) {
                    // 3rd press within multi-click window -> lock immediately!
                    s.pending_clicks = 0;
                    s.suppress_release = true;
                    return ButtonEvent::TripleClick;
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
                    s.pending_clicks = 0;
                    return ButtonEvent::ReleasedEarly;
                }
                // Clean short tap
                if (instant_single_click) {
                    s.pending_clicks = 0;
                    return ButtonEvent::SingleClick;
                }
                s.pending_clicks = static_cast<uint8_t>(s.pending_clicks + 1);
                s.last_release_ms = now;
                if (s.pending_clicks >= 3) {
                    s.pending_clicks = 0;
                    return ButtonEvent::TripleClick;
                }
                return ButtonEvent::None;
            }
        }

        // Confirm 1-click or 2-click once the multi-click window expires
        if (!instant_single_click && !s.stable_pressed && s.pending_clicks > 0 &&
            (now - s.last_release_ms) >= MULTI_CLICK_WINDOW_MS) {
            uint8_t clicks = s.pending_clicks;
            s.pending_clicks = 0;
            if (clicks == 1) {
                return ButtonEvent::SingleClick;
            }
            if (clicks == 2) {
                return ButtonEvent::DoubleClick;
            }
            return ButtonEvent::TripleClick;
        }

        // Hold detection (only on a normal press, not after a suppressed multi-click)
        if (s.stable_pressed && !s.suppress_release && !s.long_hold_fired) {
            uint32_t held_ms = now - s.pressed_at_ms;
            if (!instant_single_click && held_ms >= FLASH_HOLD_MS) {
                s.long_hold_fired = true;
                s.pending_clicks = 0;
                return ButtonEvent::LongHoldFlash;
            }
            if (held_ms >= hold_cue_ms && !s.hold_cue_sent) {
                s.hold_cue_sent = true;
                s.pending_clicks = 0;
                return ButtonEvent::HoldProgress;
            }
        }
        return ButtonEvent::None;
    }

private:
    static constexpr uint32_t DEBOUNCE_MS = 35;
    static constexpr uint32_t MULTI_CLICK_WINDOW_MS = 350;
    static constexpr uint32_t MENU_HOLD_MS = 850;
    static constexpr uint32_t HOLD_CUE_MS = 1000;
    static constexpr uint32_t FLASH_HOLD_MS = 5000;

    struct BtnState {
        bool last_raw;
        bool stable_pressed;
        uint32_t last_change_ms;
        uint32_t pressed_at_ms;
        uint32_t last_release_ms;
        uint8_t pending_clicks;
        bool suppress_release;
        bool hold_cue_sent;
        bool long_hold_fired;
    };

    static BtnState& state() {
        static BtnState s = {false, false, 0, 0, 0, 0, false, false, false};
        return s;
    }
};
