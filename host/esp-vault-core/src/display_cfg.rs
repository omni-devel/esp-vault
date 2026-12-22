//! Shared OLED display configuration schema (must match firmware/src/display.h/.cpp).

use serde::{Deserialize, Serialize};

pub const DISPLAY_WIDTH: u8 = 128;
pub const DISPLAY_HEIGHT: u8 = 64;
pub const DISPLAY_MAX_WIDGETS: usize = 8;
pub const DISPLAY_CFG_SIZE: usize = 192;
pub const DISPLAY_CFG_VERSION: u8 = 1;
pub const WIDGET_REC_SIZE: usize = 23;

pub const DISPLAY_FLAG_INVERT: u8 = 0x01;
/// When set (`1`), automatic idle transition to the gallery screensaver is disabled.
/// Kept inverted (`0` = enabled) for seamless backwards compatibility with saved v1 configs.
pub const DISPLAY_FLAG_NO_SCREENSAVER: u8 = 0x02;

pub const DW_NONE: u8 = 0;
pub const DW_HEADER: u8 = 1;
pub const DW_STORAGE_BAR: u8 = 2;
pub const DW_STORAGE_TEXT: u8 = 3;
pub const DW_SPEED_READ: u8 = 4;
pub const DW_SPEED_WRITE: u8 = 5;
pub const DW_VAULT_STATE: u8 = 6;
pub const DW_SPEED_GRAPH: u8 = 7;
pub const DW_GALLERY: u8 = 8;
pub const DW_CUSTOM_TEXT: u8 = 9;
pub const DW_SPACE_RING: u8 = 10;
pub const DW_SYSTEM_INFO: u8 = 11;
pub const DW_BIG_VALUE: u8 = 12;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayWidget {
    pub type_id: u8,
    pub x: u8,
    pub y: u8,
    pub w: u8,
    pub h: u8,
    pub p1: u8,
    pub p2: u8,
    pub text: String,
}

impl DisplayWidget {
    pub fn new(type_id: u8) -> Self {
        let spec = widget_spec(type_id);
        Self {
            type_id,
            x: 0,
            y: 0,
            w: spec.default_w,
            h: spec.default_h,
            p1: 0,
            p2: 0,
            text: String::new(),
        }
    }

    pub fn from_byte(b: u8) -> Self {
        Self::new(b)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayConfig {
    pub panel: u8, // 0 = SSD1306, 1 = SH1106
    pub contrast: u8,
    pub flags: u8, // bit0 = invert, bit1 = disable idle screensaver
    pub gallery_idle_sec: u16,
    pub widgets: Vec<DisplayWidget>,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            panel: 0,
            contrast: 0xC8,
            flags: 0,
            gallery_idle_sec: 20,
            widgets: vec![
                DisplayWidget { type_id: DW_HEADER, x: 0, y: 0, w: 128, h: 10, p1: 0, p2: 0, text: String::new() },
                DisplayWidget { type_id: DW_STORAGE_BAR, x: 0, y: 11, w: 128, h: 19, p1: 1, p2: 0, text: String::new() },
                DisplayWidget { type_id: DW_SPEED_READ, x: 0, y: 31, w: 63, h: 13, p1: 0, p2: 0, text: String::new() },
                DisplayWidget { type_id: DW_SPEED_WRITE, x: 65, y: 31, w: 63, h: 13, p1: 0, p2: 0, text: String::new() },
                DisplayWidget { type_id: DW_SPEED_GRAPH, x: 0, y: 45, w: 128, h: 19, p1: 0, p2: 0, text: String::new() },
            ],
        }
    }
}

impl DisplayConfig {
    pub fn is_inverted(&self) -> bool {
        (self.flags & DISPLAY_FLAG_INVERT) != 0
    }

    pub fn set_inverted(&mut self, inv: bool) {
        if inv {
            self.flags |= DISPLAY_FLAG_INVERT;
        } else {
            self.flags &= !DISPLAY_FLAG_INVERT;
        }
    }

    pub fn screensaver_enabled(&self) -> bool {
        (self.flags & DISPLAY_FLAG_NO_SCREENSAVER) == 0 && self.gallery_idle_sec > 0
    }

    pub fn set_screensaver_enabled(&mut self, enabled: bool) {
        if enabled {
            self.flags &= !DISPLAY_FLAG_NO_SCREENSAVER;
            if self.gallery_idle_sec == 0 {
                self.gallery_idle_sec = 20;
            }
        } else {
            self.flags |= DISPLAY_FLAG_NO_SCREENSAVER;
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0u8; DISPLAY_CFG_SIZE];
        out[0] = DISPLAY_CFG_VERSION;
        out[1] = if self.panel != 0 { 1 } else { 0 };
        out[2] = self.contrast;
        out[3] = self.flags & (DISPLAY_FLAG_INVERT | DISPLAY_FLAG_NO_SCREENSAVER);
        let idle = self.gallery_idle_sec.min(3600);
        out[4] = (idle & 0xFF) as u8;
        out[5] = (idle >> 8) as u8;
        let count = self.widgets.len().min(DISPLAY_MAX_WIDGETS);
        out[6] = count as u8;
        for i in 0..count {
            let w = &self.widgets[i];
            let off = 8 + i * WIDGET_REC_SIZE;
            out[off] = w.type_id.min(DW_BIG_VALUE);
            out[off + 1] = w.x.min(DISPLAY_WIDTH);
            out[off + 2] = w.y.min(DISPLAY_HEIGHT);
            out[off + 3] = w.w.clamp(1, DISPLAY_WIDTH);
            out[off + 4] = w.h.clamp(1, DISPLAY_HEIGHT);
            out[off + 5] = w.p1;
            out[off + 6] = w.p2;
            let tb = w.text.as_bytes();
            let n = tb.len().min(15);
            out[off + 7..off + 7 + n].copy_from_slice(&tb[..n]);
        }
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < DISPLAY_CFG_SIZE || data[0] != DISPLAY_CFG_VERSION {
            return None;
        }
        let mut widgets = Vec::new();
        let count = (data[6] as usize).min(DISPLAY_MAX_WIDGETS);
        for i in 0..count {
            let off = 8 + i * WIDGET_REC_SIZE;
            let w = DisplayWidget {
                type_id: data[off],
                x: data[off + 1],
                y: data[off + 2],
                w: data[off + 3],
                h: data[off + 4],
                p1: data[off + 5],
                p2: data[off + 6],
                text: String::from_utf8_lossy(&data[off + 7..off + 23])
                    .trim_end_matches('\0')
                    .to_string(),
            };
            widgets.push(w);
        }
        Some(Self {
            panel: if data[1] != 0 { 1 } else { 0 },
            contrast: if data[2] == 0 { 0xC8 } else { data[2] },
            flags: data[3] & (DISPLAY_FLAG_INVERT | DISPLAY_FLAG_NO_SCREENSAVER),
            gallery_idle_sec: u16::from_le_bytes([data[4], data[5]]).min(3600),
            widgets,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WidgetSpec {
    pub type_id: u8,
    pub name: &'static str,
    pub desc: &'static str,
    pub default_w: u8,
    pub default_h: u8,
    pub has_text: bool,
    pub p1_label: &'static str,
    pub p1_options: &'static [&'static str],
    pub p2_label: &'static str,
    pub p2_options: &'static [&'static str],
}

const EMPTY: &[&str] = &[];
const ON_OFF: &[&str] = &["No", "Yes"];
const SMALL_LARGE: &[&str] = &["Small", "Large"];
const ALIGN_OPTS: &[&str] = &["Left", "Center", "Right"];

pub const WIDGET_SPECS: &[WidgetSpec] = &[
    WidgetSpec {
        type_id: DW_HEADER, name: "Header bar", desc: "Inverted title bar with ESP-VAULT logo and live vault state icon",
        default_w: 128, default_h: 10, has_text: false,
        p1_label: "", p1_options: EMPTY, p2_label: "", p2_options: EMPTY,
    },
    WidgetSpec {
        type_id: DW_STORAGE_BAR, name: "Storage bar", desc: "Used/total microSD space with animated scanline",
        default_w: 128, default_h: 19, has_text: false,
        p1_label: "Labels", p1_options: ON_OFF, p2_label: "", p2_options: EMPTY,
    },
    WidgetSpec {
        type_id: DW_STORAGE_TEXT, name: "Storage numbers", desc: "Total / free / used volume as text",
        default_w: 64, default_h: 18, has_text: false,
        p1_label: "Value", p1_options: &["Total", "Free", "Used", "Total + Free"],
        p2_label: "Size", p2_options: SMALL_LARGE,
    },
    WidgetSpec {
        type_id: DW_SPEED_READ, name: "Read speed", desc: "Live host read speed (UART TX) with animated bar",
        default_w: 64, default_h: 13, has_text: false,
        p1_label: "", p1_options: EMPTY, p2_label: "Size", p2_options: SMALL_LARGE,
    },
    WidgetSpec {
        type_id: DW_SPEED_WRITE, name: "Write speed", desc: "Live host write speed (UART RX) with animated bar",
        default_w: 64, default_h: 13, has_text: false,
        p1_label: "", p1_options: EMPTY, p2_label: "Size", p2_options: SMALL_LARGE,
    },
    WidgetSpec {
        type_id: DW_VAULT_STATE, name: "Vault state", desc: "Lock icon + state text with live blink",
        default_w: 64, default_h: 10, has_text: false,
        p1_label: "", p1_options: EMPTY, p2_label: "", p2_options: EMPTY,
    },
    WidgetSpec {
        type_id: DW_SPEED_GRAPH, name: "Speed graph", desc: "Scrolling dual graph: read bars + write trace",
        default_w: 128, default_h: 19, has_text: false,
        p1_label: "", p1_options: EMPTY, p2_label: "", p2_options: EMPTY,
    },
    WidgetSpec {
        type_id: DW_GALLERY, name: "Gallery frame", desc: "Animated GIF asset rendered inside the widget box",
        default_w: 64, default_h: 32, has_text: false,
        p1_label: "Fit", p1_options: &["Stretch", "Cover", "Contain"],
        p2_label: "Background", p2_options: &["Black (off)", "White (lit)", "Checker 50%", "Dots 25%"],
    },
    WidgetSpec {
        type_id: DW_CUSTOM_TEXT, name: "Custom text", desc: "Your text; scrolls as marquee if it doesn't fit",
        default_w: 128, default_h: 10, has_text: true,
        p1_label: "Align", p1_options: ALIGN_OPTS, p2_label: "Size", p2_options: SMALL_LARGE,
    },
    WidgetSpec {
        type_id: DW_SPACE_RING, name: "Space ring", desc: "Circular used-space gauge with percentage in the centre",
        default_w: 48, default_h: 48, has_text: false,
        p1_label: "", p1_options: EMPTY, p2_label: "", p2_options: EMPTY,
    },
    WidgetSpec {
        type_id: DW_SYSTEM_INFO, name: "System info", desc: "Firmware version + host link or uptime",
        default_w: 64, default_h: 18, has_text: false,
        p1_label: "Mode", p1_options: &["FW + Host", "Uptime"], p2_label: "", p2_options: EMPTY,
    },
    WidgetSpec {
        type_id: DW_BIG_VALUE, name: "Big value", desc: "Large single value: free %, read/write speed or free space",
        default_w: 64, default_h: 24, has_text: false,
        p1_label: "Value", p1_options: &["Free %", "Read speed", "Write speed", "Free space"],
        p2_label: "Scale", p2_options: &["1x", "2x", "3x"],
    },
];

pub fn widget_spec(type_id: u8) -> WidgetSpec {
    WIDGET_SPECS
        .iter()
        .find(|s| s.type_id == type_id)
        .copied()
        .unwrap_or(WidgetSpec {
            type_id: DW_NONE,
            name: "Empty",
            desc: "",
            default_w: 32,
            default_h: 16,
            has_text: false,
            p1_label: "",
            p1_options: EMPTY,
            p2_label: "",
            p2_options: EMPTY,
        })
}
