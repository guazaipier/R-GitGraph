//! Colour palette and egui styling for the dark Sublime-Merge-inspired look.

use egui::{Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Visuals};

pub const BG_ROOT: Color32 = Color32::from_rgb(0x17, 0x19, 0x1e);
pub const BG_PANEL: Color32 = Color32::from_rgb(0x1d, 0x20, 0x26);
pub const BG_PANEL_ALT: Color32 = Color32::from_rgb(0x22, 0x26, 0x2d);
pub const BG_CARD: Color32 = Color32::from_rgb(0x26, 0x2a, 0x32);
pub const BG_HOVER: Color32 = Color32::from_rgb(0x2a, 0x2f, 0x38);
pub const BG_SELECTED: Color32 = Color32::from_rgb(0x2c, 0x3e, 0x59);
pub const BG_INPUT: Color32 = Color32::from_rgb(0x15, 0x17, 0x1c);
pub const BORDER: Color32 = Color32::from_rgb(0x30, 0x35, 0x3f);
pub const BORDER_SOFT: Color32 = Color32::from_rgb(0x28, 0x2c, 0x34);

pub const FG_PRIMARY: Color32 = Color32::from_rgb(0xd8, 0xdc, 0xe3);
pub const FG_SECONDARY: Color32 = Color32::from_rgb(0x9a, 0xa1, 0xad);
pub const FG_MUTED: Color32 = Color32::from_rgb(0x6d, 0x75, 0x81);

pub const ACCENT: Color32 = Color32::from_rgb(0x4c, 0x9a, 0xff);
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(0x35, 0x6a, 0xb8);
pub const GREEN: Color32 = Color32::from_rgb(0x5e, 0xc9, 0x7a);
pub const RED: Color32 = Color32::from_rgb(0xe5, 0x6c, 0x6c);
pub const YELLOW: Color32 = Color32::from_rgb(0xe0, 0xb4, 0x4a);
pub const PURPLE: Color32 = Color32::from_rgb(0xb4, 0x8c, 0xf0);
pub const CYAN: Color32 = Color32::from_rgb(0x5c, 0xc8, 0xd6);

/// The Git Graph extension's default branch palette (package.json `git-graph.graph.colours`).
pub const GRAPH_PALETTE: [Color32; 12] = [
    Color32::from_rgb(0x00, 0x85, 0xd9),
    Color32::from_rgb(0xd9, 0x00, 0x8f),
    Color32::from_rgb(0x00, 0xd9, 0x0a),
    Color32::from_rgb(0xd9, 0x85, 0x00),
    Color32::from_rgb(0xa3, 0x00, 0xd9),
    Color32::from_rgb(0xff, 0x00, 0x00),
    Color32::from_rgb(0x00, 0xd9, 0xcc),
    Color32::from_rgb(0xe1, 0x38, 0xe8),
    Color32::from_rgb(0x85, 0xd9, 0x00),
    Color32::from_rgb(0xdc, 0x5b, 0x23),
    Color32::from_rgb(0x6f, 0x24, 0xd6),
    Color32::from_rgb(0xff, 0xcc, 0x00),
];

pub const GRAPH_UNCOMMITTED: Color32 = Color32::from_rgb(0x80, 0x80, 0x80);

/// Diff view colours.
pub const DIFF_ADD_FG: Color32 = Color32::from_rgb(0x8c, 0xd9, 0x8c);
pub const DIFF_ADD_BG: Color32 = Color32::from_rgb(0x1c, 0x33, 0x23);
pub const DIFF_DEL_FG: Color32 = Color32::from_rgb(0xf0, 0x8a, 0x8a);
pub const DIFF_DEL_BG: Color32 = Color32::from_rgb(0x3d, 0x22, 0x25);
pub const DIFF_HUNK_FG: Color32 = Color32::from_rgb(0x7a, 0xb4, 0xe8);
pub const DIFF_HUNK_BG: Color32 = Color32::from_rgb(0x1f, 0x2a, 0x3a);
pub const DIFF_META_FG: Color32 = Color32::from_rgb(0x88, 0x91, 0xa1);
/// Filler cell in the side-by-side view where one side has no corresponding line.
pub const DIFF_EMPTY_BG: Color32 = Color32::from_rgb(0x18, 0x1a, 0x1f);

pub fn graph_colour(index: usize) -> Color32 {
    GRAPH_PALETTE[index % GRAPH_PALETTE.len()]
}

pub fn apply_theme(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.override_text_color = Some(FG_PRIMARY);
    visuals.panel_fill = BG_PANEL;
    visuals.window_fill = BG_PANEL_ALT;
    visuals.window_stroke = Stroke::new(1.0, BORDER);
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.extreme_bg_color = BG_INPUT;
    visuals.faint_bg_color = BG_PANEL_ALT;
    visuals.code_bg_color = BG_INPUT;
    visuals.selection.bg_fill = Color32::from_rgb(0x2f, 0x5a, 0x95);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT);
    visuals.hyperlink_color = ACCENT;
    visuals.widgets.noninteractive.bg_fill = BG_PANEL;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SOFT);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, FG_PRIMARY);
    visuals.widgets.inactive.bg_fill = BG_CARD;
    visuals.widgets.inactive.weak_bg_fill = BG_CARD;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, FG_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(5);
    visuals.widgets.hovered.bg_fill = BG_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x44, 0x4c, 0x5a));
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(5);
    visuals.widgets.active.bg_fill = ACCENT_SOFT;
    visuals.widgets.active.weak_bg_fill = ACCENT_SOFT;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(5);
    visuals.widgets.open.bg_fill = BG_HOVER;
    visuals.widgets.open.weak_bg_fill = BG_HOVER;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.open.corner_radius = CornerRadius::same(5);
    visuals.popup_shadow = egui::epaint::Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: Color32::from_black_alpha(110),
    };
    visuals.window_shadow = visuals.popup_shadow;
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, visuals);

    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.text_styles = [
        (TextStyle::Small, FontId::new(11.0, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(13.0, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(12.5, FontFamily::Proportional)),
        (TextStyle::Heading, FontId::new(17.0, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(12.0, FontFamily::Monospace)),
    ]
    .into();
    style.spacing.item_spacing = egui::vec2(6.0, 5.0);
    style.spacing.button_padding = egui::vec2(8.0, 3.0);
    style.spacing.scroll.bar_width = 8.0;
    style.spacing.scroll.floating = true;
    style.spacing.interact_size.y = 22.0;
    style.animation_time = 0.0;
    ctx.set_style_of(egui::Theme::Dark, style);
}

/// Install a CJK-capable system font as a fallback so Chinese labels render on Windows.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates: [(&str, u32); 5] = [
        ("C:/Windows/Fonts/msyh.ttc", 0),
        ("C:/Windows/Fonts/msyh.ttf", 0),
        ("C:/Windows/Fonts/Deng.ttf", 0),
        ("C:/Windows/Fonts/simhei.ttf", 0),
        ("/System/Library/Fonts/PingFang.ttc", 0),
    ];
    for (path, index) in candidates {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mut data = egui::FontData::from_owned(bytes);
        data.index = index;
        fonts.font_data.insert("cjk".to_owned(), std::sync::Arc::new(data));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push("cjk".to_owned());
        }
        break;
    }
    ctx.set_fonts(fonts);
}

pub fn badge_colour(name: &str) -> Color32 {
    // Deterministic pleasant colour per label name (for graphs without branch refs on screen).
    let mut hash: u32 = 2166136261;
    for byte in name.as_bytes() {
        hash ^= *byte as u32;
        hash = hash.wrapping_mul(16777619);
    }
    GRAPH_PALETTE[(hash as usize) % GRAPH_PALETTE.len()]
}
