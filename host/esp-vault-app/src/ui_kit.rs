use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Layout, Margin, Pos2, Rect, Response,
    Sense, Stroke, StrokeKind, Ui, Vec2,
};

pub mod theme {
    use eframe::egui::Color32;

    // Crisp Zinc/Linear neutral dark palette
    pub const BG_CANVAS: Color32 = Color32::from_rgb(20, 20, 23);      // #141417
    pub const BG_SIDEBAR: Color32 = Color32::from_rgb(25, 25, 29);     // #19191D
    pub const BG_CARD: Color32 = Color32::from_rgb(30, 30, 35);        // #1E1E23
    pub const BG_SUBTLE: Color32 = Color32::from_rgb(23, 23, 27);      // #17171B
    pub const BG_CONTROL: Color32 = Color32::from_rgb(39, 39, 46);     // #27272E
    pub const BG_CONTROL_HOVER: Color32 = Color32::from_rgb(50, 50, 58);

    pub const BORDER: Color32 = Color32::from_rgb(46, 46, 54);         // #2E2E36
    pub const BORDER_STRONG: Color32 = Color32::from_rgb(63, 63, 74);  // #3F3F4A

    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(244, 244, 246);
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(161, 161, 170);
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(113, 113, 122);

    // Accents
    pub const ACCENT: Color32 = Color32::from_rgb(59, 130, 246);       // #3B82F6
    pub const ACCENT_HOVER: Color32 = Color32::from_rgb(37, 99, 235);
    pub const ACCENT_SOFT_BG: Color32 = Color32::from_rgb(26, 42, 74);
    pub const ACCENT_SOFT_FG: Color32 = Color32::from_rgb(147, 197, 253);

    pub const SUCCESS: Color32 = Color32::from_rgb(16, 185, 129);      // #10B981
    pub const SUCCESS_BG: Color32 = Color32::from_rgb(17, 46, 38);
    pub const SUCCESS_FG: Color32 = Color32::from_rgb(110, 231, 183);

    pub const WARNING: Color32 = Color32::from_rgb(245, 158, 11);      // #F59E0B
    pub const WARNING_BG: Color32 = Color32::from_rgb(54, 39, 18);
    pub const WARNING_FG: Color32 = Color32::from_rgb(252, 211, 77);

    pub const DANGER: Color32 = Color32::from_rgb(239, 68, 68);        // #EF4444
    pub const DANGER_BG: Color32 = Color32::from_rgb(56, 24, 28);
    pub const DANGER_BORDER: Color32 = Color32::from_rgb(127, 29, 29);
    pub const DANGER_FG: Color32 = Color32::from_rgb(252, 165, 165);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Dashboard,
    Folder,
    Sliders,
    Lock,
    Unlock,
    Chip,
    Terminal,
    Shield,
    Key,
    File,
    Check,
    Alert,
    Usb,
    SdCard,
    Clock,
    Display,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtnStyle {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

/// Applies a clean, cohesive desktop dark theme built on `egui::Visuals::dark()`.
pub fn configure_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = theme::BG_CANVAS;
    v.window_fill = theme::BG_CARD;
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(8);
    v.extreme_bg_color = theme::BG_SUBTLE;
    v.faint_bg_color = theme::BG_SIDEBAR;

    v.selection.bg_fill = theme::ACCENT_SOFT_BG;
    v.selection.stroke = Stroke::new(1.0_f32, theme::ACCENT);

    v.widgets.noninteractive.bg_fill = theme::BG_CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, theme::BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, theme::TEXT_PRIMARY);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    v.widgets.inactive.bg_fill = theme::BG_CONTROL;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, theme::BORDER_STRONG);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, theme::TEXT_PRIMARY);
    v.widgets.inactive.corner_radius = CornerRadius::same(8);

    v.widgets.hovered.bg_fill = theme::BG_CONTROL_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, theme::ACCENT);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.hovered.corner_radius = CornerRadius::same(8);

    v.widgets.active.bg_fill = theme::ACCENT;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, theme::ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.active.corner_radius = CornerRadius::same(8);

    ctx.set_visuals(v);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 7.0);
    style.spacing.indent = 18.0;
    ctx.set_style(style);
}

/// Paints crisp geometric vector icons (no missing Unicode glyphs).
pub fn paint_icon(p: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    let c = rect.center();
    let s = rect.width().min(rect.height());
    let st = Stroke::new((s * 0.105).max(1.4), color);

    match icon {
        Icon::Dashboard => {
            let g = s * 0.11;
            let b = (s * 0.72 - g) * 0.5;
            let tl = Pos2::new(c.x - b - g * 0.5, c.y - b - g * 0.5);
            let r = CornerRadius::same(2);
            for (dx, dy) in [(0.0, 0.0), (b + g, 0.0), (0.0, b + g), (b + g, b + g)] {
                p.rect_stroke(
                    Rect::from_min_size(Pos2::new(tl.x + dx, tl.y + dy), Vec2::splat(b)),
                    r,
                    st,
                    StrokeKind::Inside,
                );
            }
        }
        Icon::Folder => {
            let w = s * 0.78;
            let h = s * 0.54;
            let left = c.x - w * 0.5;
            let top = c.y - h * 0.34;
            p.rect_stroke(
                Rect::from_min_size(Pos2::new(left, top), Vec2::new(w, h)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            p.line_segment(
                [
                    Pos2::new(left + 1.0, top - h * 0.18),
                    Pos2::new(left + w * 0.38, top - h * 0.18),
                ],
                Stroke::new((s * 0.14).max(1.8), color),
            );
        }
        Icon::Sliders => {
            for (i, ry) in [-0.26f32, 0.0, 0.26].iter().enumerate() {
                let y = c.y + ry * s;
                p.line_segment([Pos2::new(c.x - s * 0.36, y), Pos2::new(c.x + s * 0.36, y)], st);
                let kx = match i {
                    0 => c.x - s * 0.12,
                    1 => c.x + s * 0.15,
                    _ => c.x - s * 0.05,
                };
                p.circle_filled(Pos2::new(kx, y), s * 0.10, color);
            }
        }
        Icon::Lock | Icon::Unlock => {
            let bw = s * 0.62;
            let bh = s * 0.44;
            let body = Rect::from_min_size(Pos2::new(c.x - bw * 0.5, c.y - s * 0.02), Vec2::new(bw, bh));
            p.rect_stroke(body, CornerRadius::same(2), st, StrokeKind::Inside);
            p.circle_filled(body.center(), s * 0.07, color);
            let sx = bw * 0.27;
            let top_y = c.y - s * 0.32;
            let bot_y = c.y - s * 0.02;
            p.line_segment([Pos2::new(c.x - sx, bot_y), Pos2::new(c.x - sx, top_y)], st);
            p.line_segment([Pos2::new(c.x - sx, top_y), Pos2::new(c.x + sx, top_y)], st);
            if icon == Icon::Lock {
                p.line_segment([Pos2::new(c.x + sx, top_y), Pos2::new(c.x + sx, bot_y)], st);
            } else {
                p.line_segment(
                    [Pos2::new(c.x + sx, top_y), Pos2::new(c.x + sx, top_y + s * 0.12)],
                    st,
                );
            }
        }
        Icon::Chip => {
            let r = Rect::from_center_size(c, Vec2::splat(s * 0.52));
            p.rect_stroke(r, CornerRadius::same(2), st, StrokeKind::Inside);
            p.rect_filled(Rect::from_center_size(c, Vec2::splat(s * 0.20)), CornerRadius::same(1), color);
            for off in [-0.14f32, 0.14] {
                let d = off * s;
                p.line_segment([Pos2::new(r.left(), c.y + d), Pos2::new(r.left() - s * 0.14, c.y + d)], st);
                p.line_segment([Pos2::new(r.right(), c.y + d), Pos2::new(r.right() + s * 0.14, c.y + d)], st);
                p.line_segment([Pos2::new(c.x + d, r.top()), Pos2::new(c.x + d, r.top() - s * 0.14)], st);
                p.line_segment([Pos2::new(c.x + d, r.bottom()), Pos2::new(c.x + d, r.bottom() + s * 0.14)], st);
            }
        }
        Icon::Display => {
            let r = Rect::from_center_size(c, Vec2::new(s * 0.82, s * 0.58));
            p.rect_stroke(r, CornerRadius::same(2), st, StrokeKind::Inside);
            p.line_segment([Pos2::new(c.x - s * 0.16, r.bottom() + s * 0.12), Pos2::new(c.x + s * 0.16, r.bottom() + s * 0.12)], st);
            p.line_segment([Pos2::new(c.x, r.bottom()), Pos2::new(c.x, r.bottom() + s * 0.12)], st);
            p.circle_filled(Pos2::new(c.x - s * 0.16, c.y), s * 0.045, color);
            p.circle_filled(Pos2::new(c.x + s * 0.02, c.y), s * 0.045, color);
            p.circle_filled(Pos2::new(c.x + s * 0.20, c.y), s * 0.045, color);
        }
        Icon::Terminal => {
            let r = Rect::from_center_size(c, Vec2::new(s * 0.78, s * 0.62));
            p.rect_stroke(r, CornerRadius::same(2), st, StrokeKind::Inside);
            p.line_segment([Pos2::new(c.x - s * 0.22, c.y - s * 0.11), Pos2::new(c.x - s * 0.09, c.y)], st);
            p.line_segment([Pos2::new(c.x - s * 0.09, c.y), Pos2::new(c.x - s * 0.22, c.y + s * 0.11)], st);
            p.line_segment([Pos2::new(c.x + s * 0.02, c.y + s * 0.11), Pos2::new(c.x + s * 0.22, c.y + s * 0.11)], st);
        }
        Icon::Shield => {
            let pts = vec![
                Pos2::new(c.x, c.y - s * 0.40),
                Pos2::new(c.x + s * 0.33, c.y - s * 0.24),
                Pos2::new(c.x + s * 0.31, c.y + s * 0.08),
                Pos2::new(c.x, c.y + s * 0.40),
                Pos2::new(c.x - s * 0.31, c.y + s * 0.08),
                Pos2::new(c.x - s * 0.33, c.y - s * 0.24),
            ];
            p.add(egui::Shape::closed_line(pts, st));
            p.circle_filled(Pos2::new(c.x, c.y - s * 0.03), s * 0.09, color);
        }
        Icon::Key => {
            p.circle_stroke(Pos2::new(c.x - s * 0.17, c.y), s * 0.17, st);
            p.line_segment([Pos2::new(c.x, c.y), Pos2::new(c.x + s * 0.36, c.y)], st);
            p.line_segment([Pos2::new(c.x + s * 0.22, c.y), Pos2::new(c.x + s * 0.22, c.y + s * 0.14)], st);
            p.line_segment([Pos2::new(c.x + s * 0.34, c.y), Pos2::new(c.x + s * 0.34, c.y + s * 0.11)], st);
        }
        Icon::File => {
            let r = Rect::from_center_size(c, Vec2::new(s * 0.60, s * 0.76));
            p.rect_stroke(r, CornerRadius::same(2), st, StrokeKind::Inside);
            p.line_segment([Pos2::new(r.left() + s * 0.12, c.y - s * 0.08), Pos2::new(r.right() - s * 0.12, c.y - s * 0.08)], st);
            p.line_segment([Pos2::new(r.left() + s * 0.12, c.y + s * 0.10), Pos2::new(r.right() - s * 0.18, c.y + s * 0.10)], st);
        }
        Icon::Check => {
            p.line_segment([Pos2::new(c.x - s * 0.28, c.y + s * 0.02), Pos2::new(c.x - s * 0.06, c.y + s * 0.24)], st);
            p.line_segment([Pos2::new(c.x - s * 0.06, c.y + s * 0.24), Pos2::new(c.x + s * 0.32, c.y - s * 0.22)], st);
        }
        Icon::Alert => {
            let pts = vec![
                Pos2::new(c.x, c.y - s * 0.36),
                Pos2::new(c.x + s * 0.36, c.y + s * 0.30),
                Pos2::new(c.x - s * 0.36, c.y + s * 0.30),
            ];
            p.add(egui::Shape::closed_line(pts, st));
            p.line_segment([Pos2::new(c.x, c.y - s * 0.10), Pos2::new(c.x, c.y + s * 0.08)], st);
            p.circle_filled(Pos2::new(c.x, c.y + s * 0.20), s * 0.055, color);
        }
        Icon::Usb => {
            p.line_segment([Pos2::new(c.x - s * 0.30, c.y), Pos2::new(c.x + s * 0.28, c.y)], st);
            p.circle_filled(Pos2::new(c.x - s * 0.30, c.y), s * 0.09, color);
            p.line_segment([Pos2::new(c.x - s * 0.08, c.y), Pos2::new(c.x + s * 0.08, c.y - s * 0.22)], st);
            p.circle_filled(Pos2::new(c.x + s * 0.12, c.y - s * 0.22), s * 0.07, color);
        }
        Icon::SdCard => {
            let pts = vec![
                Pos2::new(c.x - s * 0.28, c.y - s * 0.36),
                Pos2::new(c.x + s * 0.12, c.y - s * 0.36),
                Pos2::new(c.x + s * 0.28, c.y - s * 0.18),
                Pos2::new(c.x + s * 0.28, c.y + s * 0.36),
                Pos2::new(c.x - s * 0.28, c.y + s * 0.36),
            ];
            p.add(egui::Shape::closed_line(pts, st));
            for dx in [-0.14f32, -0.02, 0.10] {
                p.line_segment(
                    [Pos2::new(c.x + dx * s, c.y - s * 0.22), Pos2::new(c.x + dx * s, c.y - s * 0.08)],
                    st,
                );
            }
        }
        Icon::Clock => {
            p.circle_stroke(c, s * 0.34, st);
            p.line_segment([c, Pos2::new(c.x, c.y - s * 0.20)], st);
            p.line_segment([c, Pos2::new(c.x + s * 0.16, c.y + s * 0.08)], st);
        }
    }
}

/// Brand mark for sidebar / dialog headers.
pub fn brand_logo(ui: &mut Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter();
    let r = CornerRadius::same((size * 0.24) as u8);
    p.rect_filled(rect, r, theme::ACCENT_SOFT_BG);
    p.rect_stroke(rect, r, Stroke::new(1.0_f32, theme::ACCENT), StrokeKind::Inside);
    paint_icon(p, rect.shrink(size * 0.18), Icon::Shield, theme::ACCENT_SOFT_FG);
}

/// Atomic status pill — dot is ALWAYS on the left, immune to parent `right_to_left` layout!
pub fn status_badge(ui: &mut Ui, text: &str, dot: Color32, bg: Color32, border: Color32, fg: Color32) {
    let font = FontId::proportional(12.0);
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, fg);
    let w = 24.0 + galley.size().x + 10.0;
    let h = 26.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(13), bg);
    p.rect_stroke(rect, CornerRadius::same(13), Stroke::new(1.0_f32, border), StrokeKind::Inside);
    p.circle_filled(Pos2::new(rect.left() + 12.0, rect.center().y), 3.5, dot);
    p.galley(
        Pos2::new(rect.left() + 22.0, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
}

/// Clean modern desktop button (8px radius, crisp borders & hover states).
pub fn button(ui: &mut Ui, enabled: bool, style: BtnStyle, label: &str) -> Response {
    let (fill, border, fg) = match style {
        BtnStyle::Primary => (theme::ACCENT, theme::ACCENT, Color32::WHITE),
        BtnStyle::Secondary => (theme::BG_CONTROL, theme::BORDER_STRONG, theme::TEXT_PRIMARY),
        BtnStyle::Ghost => (Color32::TRANSPARENT, theme::BORDER, theme::TEXT_SECONDARY),
        BtnStyle::Danger => (theme::DANGER_BG, theme::DANGER_BORDER, theme::DANGER_FG),
    };

    let btn = egui::Button::new(egui::RichText::new(label).size(13.0).strong().color(fg))
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::new(0.0, 32.0));
    ui.add_enabled(enabled, btn)
}

/// Sidebar navigation button with vector icon and subtle active surface.
pub fn sidebar_nav(ui: &mut Ui, active: bool, icon: Icon, label: &str) -> Response {
    let desired = Vec2::new(ui.available_width(), 36.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    let p = ui.painter();

    if active {
        p.rect_filled(rect, CornerRadius::same(8), theme::BG_CONTROL);
        p.rect_stroke(
            rect,
            CornerRadius::same(8),
            Stroke::new(1.0_f32, theme::BORDER_STRONG),
            StrokeKind::Inside,
        );
        // Left active accent bar
        let bar = Rect::from_min_size(
            Pos2::new(rect.left() + 3.0, rect.center().y - 8.0),
            Vec2::new(3.0, 16.0),
        );
        p.rect_filled(bar, CornerRadius::same(2), theme::ACCENT);
    } else if resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(8), theme::BG_CARD);
    }

    let fg = if active {
        theme::TEXT_PRIMARY
    } else if resp.hovered() {
        theme::TEXT_PRIMARY
    } else {
        theme::TEXT_SECONDARY
    };

    let icon_color = if active { theme::ACCENT_SOFT_FG } else { fg };
    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 22.0, rect.center().y),
        Vec2::splat(16.0),
    );
    paint_icon(p, icon_rect, icon, icon_color);

    p.text(
        Pos2::new(rect.left() + 40.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.5),
        fg,
    );
    resp
}

/// Standard section card container (`12px` radius, `1px` border).
pub fn section_card(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(theme::BG_CARD)
        .stroke(Stroke::new(1.0_f32, theme::BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

/// Tinted alert/banner card (`10px` radius). Returns `true` while pointer is hovering over it.
pub fn banner_card(
    ui: &mut Ui,
    icon: Icon,
    bg: Color32,
    border: Color32,
    fg: Color32,
    text: &str,
    right_action: impl FnOnce(&mut Ui),
) -> bool {
    let resp = egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let total_w = ui.available_width();
            if total_w < 540.0 {
                ui.horizontal(|ui| {
                    let (ir, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                    paint_icon(ui.painter(), ir, icon, fg);
                    ui.label(egui::RichText::new(text).size(13.0).color(fg));
                });
                ui.horizontal_wrapped(|ui| {
                    right_action(ui);
                });
            } else {
                ui.horizontal(|ui| {
                    let text_max = (total_w - 190.0).max(160.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(text_max, 0.0),
                        Layout::left_to_right(Align::Center).with_main_wrap(true),
                        |ui| {
                            ui.set_max_width(text_max);
                            let (ir, _) =
                                ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                            paint_icon(ui.painter(), ir, icon, fg);
                            ui.label(egui::RichText::new(text).size(13.0).color(fg));
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        right_action(ui);
                    });
                });
            }
        });
    resp.response.contains_pointer()
}

/// Guaranteed fixed-height (`88px`) metric tile — painted atomically so 3 columns ALWAYS align to the pixel!
pub fn metric_tile(
    ui: &mut Ui,
    width: f32,
    title: &str,
    value: &str,
    subtitle: &str,
    icon: Icon,
    accent: Color32,
    progress: Option<f32>,
) {
    let height = 88.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let p = ui.painter();

    p.rect_filled(rect, CornerRadius::same(12), theme::BG_CARD);
    p.rect_stroke(
        rect,
        CornerRadius::same(12),
        Stroke::new(1.0_f32, theme::BORDER),
        StrokeKind::Inside,
    );

    // Top label + right icon
    p.text(
        Pos2::new(rect.left() + 16.0, rect.top() + 18.0),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(11.0),
        theme::TEXT_MUTED,
    );
    let icon_r = Rect::from_center_size(
        Pos2::new(rect.right() - 22.0, rect.top() + 18.0),
        Vec2::splat(15.0),
    );
    paint_icon(p, icon_r, icon, accent);

    // Middle bold value (clipped strictly inside card width)
    let clip = rect.shrink2(Vec2::new(14.0, 4.0));
    let sub_p = p.with_clip_rect(clip);
    sub_p.text(
        Pos2::new(rect.left() + 16.0, rect.top() + 44.0),
        Align2::LEFT_CENTER,
        value,
        FontId::proportional(16.5),
        theme::TEXT_PRIMARY,
    );

    // Bottom: progress bar OR subtitle
    if let Some(frac) = progress {
        let track = Rect::from_min_max(
            Pos2::new(rect.left() + 16.0, rect.bottom() - 18.0),
            Pos2::new(rect.right() - 16.0, rect.bottom() - 12.0),
        );
        p.rect_filled(track, CornerRadius::same(3), theme::BG_SUBTLE);
        let f = frac.clamp(0.0, 1.0);
        if f > 0.005 {
            let fw = (track.width() * f).max(6.0).min(track.width());
            p.rect_filled(
                Rect::from_min_size(track.min, Vec2::new(fw, track.height())),
                CornerRadius::same(3),
                accent,
            );
        }
    } else {
        sub_p.text(
            Pos2::new(rect.left() + 16.0, rect.bottom() - 16.0),
            Align2::LEFT_CENTER,
            subtitle,
            FontId::proportional(12.0),
            theme::TEXT_SECONDARY,
        );
    }
}

/// Clean responsive preference row (Title + subtitle on left, control widget aligned right;
/// automatically stacks vertically on narrow windowed widths so controls never clip or overlap).
pub fn pref_row(
    ui: &mut Ui,
    title: &str,
    description: &str,
    right_control: impl FnOnce(&mut Ui),
) {
    let total_w = ui.available_width();
    if total_w < 580.0 {
        ui.vertical(|ui| {
            ui.label(
                egui::RichText::new(title)
                    .size(13.5)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
            if !description.is_empty() {
                ui.label(
                    egui::RichText::new(description)
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                );
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                right_control(ui);
            });
        });
    } else {
        ui.horizontal(|ui| {
            let left_w = (total_w * 0.48).max(180.0);
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 0.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_max_width(left_w);
                    ui.label(
                        egui::RichText::new(title)
                            .size(13.5)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    if !description.is_empty() {
                        ui.label(
                            egui::RichText::new(description)
                                .size(12.0)
                                .color(theme::TEXT_SECONDARY),
                        );
                    }
                },
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.horizontal_wrapped(|ui| {
                    right_control(ui);
                });
            });
        });
    }
}

/// Thin horizontal divider line inside cards.
pub fn divider(ui: &mut Ui) {
    ui.add_space(4.0);
    let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(r, CornerRadius::ZERO, theme::BORDER);
    ui.add_space(4.0);
}

/// Bounded linear progress bar for password strength / steps.
pub fn progress_bar(ui: &mut Ui, fraction: f32, color: Color32) {
    let w = ui.available_width().max(40.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 6.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(3), theme::BG_SUBTLE);
    let f = fraction.clamp(0.0, 1.0);
    if f > 0.01 {
        let fw = (rect.width() * f).max(6.0).min(rect.width());
        p.rect_filled(
            Rect::from_min_size(rect.min, Vec2::new(fw, rect.height())),
            CornerRadius::same(3),
            color,
        );
    }
}

/// Inline vector icon + text label.
pub fn icon_text(ui: &mut Ui, icon: Icon, color: Color32, text: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
        paint_icon(ui.painter(), r, icon, color);
        ui.label(egui::RichText::new(text).size(13.0).color(color));
    });
}

/// Generates a crisp 64x64 monochrome macOS-style RGBA window icon (ESP32 + branching USB wires).
pub fn build_window_icon() -> std::sync::Arc<egui::IconData> {
    let size: usize = 64;
    let mut rgba = vec![0u8; size * size * 4];

    let set_px = |buf: &mut [u8], x: i32, y: i32, c: [u8; 4]| {
        if x >= 0 && x < size as i32 && y >= 0 && y < size as i32 {
            let i = ((y as usize) * size + (x as usize)) * 4;
            buf[i..i + 4].copy_from_slice(&c);
        }
    };

    // macOS dark graphite squircle
    for y in 0..size as i32 {
        for x in 0..size as i32 {
            let fx = (x as f32 - 31.5).abs();
            let fy = (y as f32 - 31.5).abs();
            let rx = (fx - 17.5).max(0.0);
            let ry = (fy - 17.5).max(0.0);
            let dist = (rx * rx + ry * ry).sqrt();
            if dist <= 12.5 {
                let t = y as f32 / 64.0;
                let base = (44.0 * (1.0 - t) + 18.0 * t) as u8;
                let col = if dist >= 11.2 {
                    [74, 74, 82, 255]
                } else {
                    [base, base, base.saturating_add(3), 255]
                };
                set_px(&mut rgba, x, y, col);
            }
        }
    }

    // ESP32 PCB outline
    for y in 11..40 {
        for x in 20..44 {
            let border = x == 20 || x == 43 || y == 11 || y == 39;
            if border {
                set_px(&mut rgba, x, y, [228, 228, 232, 255]);
            } else {
                set_px(&mut rgba, x, y, [48, 48, 54, 255]);
            }
        }
    }

    // ESP32 silver RF shield can
    for y in 19..35 {
        for x in 25..39 {
            set_px(&mut rgba, x, y, [236, 236, 240, 255]);
        }
    }

    // Minimalist keyhole cutout
    for y in 23..32 {
        for x in 29..35 {
            let dx = x as f32 - 31.5;
            let dy = y as f32 - 25.5;
            if dx * dx + dy * dy <= 4.5 || (y >= 26 && (x == 31 || x == 32)) {
                set_px(&mut rgba, x, y, [28, 28, 32, 255]);
            }
        }
    }

    // Branching monochrome USB wires below board
    for y in 40..54 {
        set_px(&mut rgba, 31, y, [232, 232, 236, 255]);
        set_px(&mut rgba, 32, y, [232, 232, 236, 255]);
    }
    for step in 0..10 {
        let y = 43 + step;
        let lx = 31 - step;
        let rx = 32 + step;
        set_px(&mut rgba, lx, y, [228, 228, 232, 255]);
        set_px(&mut rgba, lx - 1, y, [228, 228, 232, 255]);
        set_px(&mut rgba, rx, y, [228, 228, 232, 255]);
        set_px(&mut rgba, rx + 1, y, [228, 228, 232, 255]);
    }
    // Terminal nodes
    for dy in -1..=1 {
        for dx in -1..=1 {
            set_px(&mut rgba, 21 + dx, 52 + dy, [244, 244, 246, 255]);
            set_px(&mut rgba, 42 + dx, 52 + dy, [244, 244, 246, 255]);
            set_px(&mut rgba, 31 + dx, 54 + dy, [244, 244, 246, 255]);
        }
    }

    std::sync::Arc::new(egui::IconData {
        rgba,
        width: size as u32,
        height: size as u32,
    })
}
