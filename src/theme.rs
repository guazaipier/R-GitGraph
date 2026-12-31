//! 主题配色、模式切换与 egui 样式

use std::sync::atomic::{AtomicBool, Ordering};

use egui::{Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Visuals};

/// 一套完整的界面与差异、图配色
pub struct Palette {
    pub bg_root: Color32,
    pub bg_panel: Color32,
    pub bg_panel_alt: Color32,
    pub bg_card: Color32,
    pub bg_hover: Color32,
    pub bg_selected: Color32,
    pub bg_input: Color32,
    pub border: Color32,
    pub border_soft: Color32,
    pub fg_primary: Color32,
    pub fg_secondary: Color32,
    pub fg_muted: Color32,
    /// 选中或悬停底色上的高对比文字
    pub fg_bright: Color32,
    pub accent: Color32,
    pub accent_soft: Color32,
    pub green: Color32,
    pub red: Color32,
    pub yellow: Color32,
    pub purple: Color32,
    pub cyan: Color32,
    pub graph_palette: [Color32; 12],
    pub graph_uncommitted: Color32,
    pub diff_add_fg: Color32,
    pub diff_add_bg: Color32,
    pub diff_del_fg: Color32,
    pub diff_del_bg: Color32,
    pub diff_hunk_fg: Color32,
    pub diff_hunk_bg: Color32,
    pub diff_meta_fg: Color32,
    pub diff_empty_bg: Color32,
    pub selection_bg: Color32,
    pub hover_stroke: Color32,
    pub chip_remote_fg: Color32,
    pub chip_tag_fg: Color32,
    pub chip_stash_fg: Color32,
    pub chip_base_fg: Color32,
    pub banner_warn_bg: Color32,
    pub chip_warn_fg: Color32,
    pub compare_bar_bg: Color32,
    pub chip_merge_fg: Color32,
    pub toast_err_bg: Color32,
    pub toast_err_fg: Color32,
    pub toast_ok_bg: Color32,
    pub toast_ok_fg: Color32,
    pub folder_fg: Color32,
}

/// 默认深色色板
pub const DARK: Palette = Palette {
    bg_root: Color32::from_rgb(0x17, 0x19, 0x1e),
    bg_panel: Color32::from_rgb(0x1d, 0x20, 0x26),
    bg_panel_alt: Color32::from_rgb(0x22, 0x26, 0x2d),
    bg_card: Color32::from_rgb(0x26, 0x2a, 0x32),
    bg_hover: Color32::from_rgb(0x2a, 0x2f, 0x38),
    bg_selected: Color32::from_rgb(0x2c, 0x3e, 0x59),
    bg_input: Color32::from_rgb(0x15, 0x17, 0x1c),
    border: Color32::from_rgb(0x30, 0x35, 0x3f),
    border_soft: Color32::from_rgb(0x28, 0x2c, 0x34),
    fg_primary: Color32::from_rgb(0xd8, 0xdc, 0xe3),
    fg_secondary: Color32::from_rgb(0x9a, 0xa1, 0xad),
    fg_muted: Color32::from_rgb(0x6d, 0x75, 0x81),
    fg_bright: Color32::WHITE,
    accent: Color32::from_rgb(0x4c, 0x9a, 0xff),
    accent_soft: Color32::from_rgb(0x35, 0x6a, 0xb8),
    green: Color32::from_rgb(0x5e, 0xc9, 0x7a),
    red: Color32::from_rgb(0xe5, 0x6c, 0x6c),
    yellow: Color32::from_rgb(0xe0, 0xb4, 0x4a),
    purple: Color32::from_rgb(0xb4, 0x8c, 0xf0),
    cyan: Color32::from_rgb(0x5c, 0xc8, 0xd6),
    graph_palette: [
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
    ],
    graph_uncommitted: Color32::from_rgb(0x80, 0x80, 0x80),
    diff_add_fg: Color32::from_rgb(0x8c, 0xd9, 0x8c),
    diff_add_bg: Color32::from_rgb(0x1c, 0x33, 0x23),
    diff_del_fg: Color32::from_rgb(0xf0, 0x8a, 0x8a),
    diff_del_bg: Color32::from_rgb(0x3d, 0x22, 0x25),
    diff_hunk_fg: Color32::from_rgb(0x7a, 0xb4, 0xe8),
    diff_hunk_bg: Color32::from_rgb(0x1f, 0x2a, 0x3a),
    diff_meta_fg: Color32::from_rgb(0x88, 0x91, 0xa1),
    diff_empty_bg: Color32::from_rgb(0x18, 0x1a, 0x1f),
    selection_bg: Color32::from_rgb(0x2f, 0x5a, 0x95),
    hover_stroke: Color32::from_rgb(0x44, 0x4c, 0x5a),
    chip_remote_fg: Color32::from_rgb(0xc5, 0xb6, 0xf0),
    chip_tag_fg: Color32::from_rgb(0xe8, 0xc6, 0x6e),
    chip_stash_fg: Color32::from_rgb(0xc0, 0xc6, 0xd0),
    chip_base_fg: Color32::WHITE,
    banner_warn_bg: Color32::from_rgb(0x3a, 0x2c, 0x1a),
    chip_warn_fg: Color32::from_rgb(0xf2, 0xdc, 0x9e),
    compare_bar_bg: Color32::from_rgb(0x21, 0x28, 0x34),
    chip_merge_fg: Color32::from_rgb(0xdc, 0xc8, 0xff),
    toast_err_bg: Color32::from_rgb(0x3a, 0x1f, 0x22),
    toast_err_fg: Color32::from_rgb(0xff, 0xdc, 0xdc),
    toast_ok_bg: Color32::from_rgb(0x1b, 0x2f, 0x24),
    toast_ok_fg: Color32::from_rgb(0xda, 0xf7, 0xe1),
    folder_fg: Color32::from_rgb(0xc2, 0xa6, 0x6a),
};

/// GitHub 风格浅色色板
pub const LIGHT: Palette = Palette {
    bg_root: Color32::from_rgb(0xff, 0xff, 0xff),
    bg_panel: Color32::from_rgb(0xf6, 0xf8, 0xfa),
    bg_panel_alt: Color32::from_rgb(0xf6, 0xf8, 0xfa),
    bg_card: Color32::from_rgb(0xff, 0xff, 0xff),
    bg_hover: Color32::from_rgb(0xef, 0xf1, 0xf3),
    bg_selected: Color32::from_rgb(0xdd, 0xf4, 0xff),
    bg_input: Color32::from_rgb(0xff, 0xff, 0xff),
    border: Color32::from_rgb(0xd0, 0xd7, 0xde),
    border_soft: Color32::from_rgb(0xe2, 0xe8, 0xee),
    fg_primary: Color32::from_rgb(0x1f, 0x23, 0x28),
    fg_secondary: Color32::from_rgb(0x59, 0x63, 0x6e),
    fg_muted: Color32::from_rgb(0x65, 0x6d, 0x76),
    fg_bright: Color32::from_rgb(0x1f, 0x23, 0x28),
    accent: Color32::from_rgb(0x09, 0x69, 0xda),
    accent_soft: Color32::from_rgb(0x1f, 0x6f, 0xeb),
    green: Color32::from_rgb(0x1a, 0x7f, 0x37),
    red: Color32::from_rgb(0xcf, 0x22, 0x2e),
    yellow: Color32::from_rgb(0x9a, 0x67, 0x00),
    purple: Color32::from_rgb(0x82, 0x50, 0xdf),
    cyan: Color32::from_rgb(0x1b, 0x7c, 0x83),
    graph_palette: [
        Color32::from_rgb(0x09, 0x69, 0xda),
        Color32::from_rgb(0xbf, 0x39, 0x89),
        Color32::from_rgb(0x1a, 0x7f, 0x37),
        Color32::from_rgb(0xbc, 0x4c, 0x00),
        Color32::from_rgb(0x82, 0x50, 0xdf),
        Color32::from_rgb(0xcf, 0x22, 0x2e),
        Color32::from_rgb(0x1b, 0x7c, 0x83),
        Color32::from_rgb(0x6e, 0x40, 0xc9),
        Color32::from_rgb(0x4d, 0x7c, 0x0f),
        Color32::from_rgb(0xdc, 0x5b, 0x23),
        Color32::from_rgb(0x05, 0x50, 0xae),
        Color32::from_rgb(0x9a, 0x67, 0x00),
    ],
    graph_uncommitted: Color32::from_rgb(0x65, 0x6d, 0x76),
    diff_add_fg: Color32::from_rgb(0x11, 0x63, 0x29),
    diff_add_bg: Color32::from_rgb(0xda, 0xfb, 0xe1),
    diff_del_fg: Color32::from_rgb(0xa4, 0x0e, 0x26),
    diff_del_bg: Color32::from_rgb(0xff, 0xeb, 0xe9),
    diff_hunk_fg: Color32::from_rgb(0x09, 0x69, 0xda),
    diff_hunk_bg: Color32::from_rgb(0xdd, 0xf4, 0xff),
    diff_meta_fg: Color32::from_rgb(0x65, 0x6d, 0x76),
    diff_empty_bg: Color32::from_rgb(0xf6, 0xf8, 0xfa),
    selection_bg: Color32::from_rgb(0xad, 0xd6, 0xff),
    hover_stroke: Color32::from_rgb(0xc8, 0xd1, 0xdc),
    chip_remote_fg: Color32::from_rgb(0x66, 0x39, 0xba),
    chip_tag_fg: Color32::from_rgb(0x9a, 0x67, 0x00),
    chip_stash_fg: Color32::from_rgb(0x59, 0x63, 0x6e),
    chip_base_fg: Color32::from_rgb(0x09, 0x69, 0xda),
    banner_warn_bg: Color32::from_rgb(0xff, 0xf8, 0xc5),
    chip_warn_fg: Color32::from_rgb(0x9a, 0x67, 0x00),
    compare_bar_bg: Color32::from_rgb(0xdd, 0xf4, 0xff),
    chip_merge_fg: Color32::from_rgb(0x66, 0x39, 0xba),
    toast_err_bg: Color32::from_rgb(0xff, 0xeb, 0xe9),
    toast_err_fg: Color32::from_rgb(0xa4, 0x0e, 0x26),
    toast_ok_bg: Color32::from_rgb(0xda, 0xfb, 0xe1),
    toast_ok_fg: Color32::from_rgb(0x11, 0x63, 0x29),
    folder_fg: Color32::from_rgb(0x9a, 0x67, 0x00),
};

static LIGHT_MODE: AtomicBool = AtomicBool::new(false);

/// 当前是否启用浅色主题
///
/// # 返回值
/// 浅色模式返回 true
pub fn is_light_mode() -> bool {
    LIGHT_MODE.load(Ordering::Relaxed)
}

/// 取当前模式对应的色板引用
///
/// # 返回值
/// 静态色板引用
pub fn pal() -> &'static Palette {
    if is_light_mode() { &LIGHT } else { &DARK }
}

/// 按泳道序号循环取图配色
///
/// # 参数
/// - `index`：泳道序号
///
/// # 返回值
/// 调色板中对应的颜色
pub fn graph_colour(index: usize) -> Color32 {
    let palette = &pal().graph_palette;
    palette[index % palette.len()]
}

/// 应用指定主题的配色、控件样式与文字规格
///
/// # 参数
/// - `ctx`：egui 上下文
/// - `light`：是否使用浅色主题
pub fn apply_theme(ctx: &egui::Context, light: bool) {
    LIGHT_MODE.store(light, Ordering::Relaxed);
    let kind = if light {
        egui::Theme::Light
    } else {
        egui::Theme::Dark
    };
    ctx.set_theme(kind);
    ctx.set_visuals_of(kind, build_visuals(light));
    apply_style(ctx, kind);
}

/// 构造当前模式下的 Visuals
///
/// # 参数
/// - `light`：是否浅色模式
///
/// # 返回值
/// 配置好的 Visuals
fn build_visuals(light: bool) -> Visuals {
    let p = pal();
    let mut visuals = if light {
        Visuals::light()
    } else {
        Visuals::dark()
    };
    visuals.override_text_color = Some(p.fg_primary);
    visuals.panel_fill = p.bg_panel;
    visuals.window_fill = p.bg_panel_alt;
    visuals.window_stroke = Stroke::new(1.0, p.border);
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.extreme_bg_color = p.bg_input;
    visuals.faint_bg_color = p.bg_panel_alt;
    visuals.code_bg_color = p.bg_input;
    visuals.selection.bg_fill = p.selection_bg;
    visuals.selection.stroke = Stroke::new(1.0, p.accent);
    visuals.hyperlink_color = p.accent;
    visuals.widgets.noninteractive.bg_fill = p.bg_panel;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border_soft);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.fg_primary);
    visuals.widgets.inactive.bg_fill = p.bg_card;
    visuals.widgets.inactive.weak_bg_fill = p.bg_card;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, p.fg_primary);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(5);
    visuals.widgets.hovered.bg_fill = p.bg_hover;
    visuals.widgets.hovered.weak_bg_fill = p.bg_hover;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, p.hover_stroke);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, p.fg_bright);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(5);
    visuals.widgets.active.bg_fill = p.accent_soft;
    visuals.widgets.active.weak_bg_fill = p.accent_soft;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, p.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(5);
    visuals.widgets.open.bg_fill = p.bg_hover;
    visuals.widgets.open.weak_bg_fill = p.bg_hover;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, p.border);
    visuals.widgets.open.corner_radius = CornerRadius::same(5);
    visuals.popup_shadow = egui::epaint::Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: Color32::from_black_alpha(if light { 36 } else { 110 }),
    };
    visuals.window_shadow = visuals.popup_shadow;
    visuals
}

/// 写入指定主题的文字与间距样式
///
/// # 参数
/// - `ctx`：egui 上下文
/// - `kind`：egui 主题种类
fn apply_style(ctx: &egui::Context, kind: egui::Theme) {
    let mut style = (*ctx.style_of(kind)).clone();
    style.text_styles = [
        (TextStyle::Small, FontId::new(11.0, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(13.0, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(12.5, FontFamily::Proportional)),
        (TextStyle::Heading, FontId::new(17.0, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(12.0, FontFamily::Monospace)),
    ]
    .into();
    style.spacing.item_spacing = egui::vec2(6.0, 6.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.window_margin = egui::Margin::same(16);
    style.spacing.scroll.bar_width = 8.0;
    style.spacing.scroll.floating = true;
    style.spacing.interact_size.y = 28.0;
    style.animation_time = 0.0;
    ctx.set_style_of(kind, style);
}

/// 安装支持中文的系统字体作为回退字体
///
/// # 参数
/// - `ctx`：egui 上下文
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

/// 按引用名生成稳定的徽标颜色
///
/// # 参数
/// - `name`：分支、标签或远程引用名
///
/// # 返回值
/// 由名称哈希选出的配色
pub fn badge_colour(name: &str) -> Color32 {
    let mut hash: u32 = 2166136261;
    for byte in name.as_bytes() {
        hash ^= *byte as u32;
        hash = hash.wrapping_mul(16777619);
    }
    let palette = &pal().graph_palette;
    palette[(hash as usize) % palette.len()]
}

/// 本地分支标签底色（浅色下用淡色底）
///
/// # 参数
/// - `base`：分支颜色
///
/// # 返回值
/// 标签填充色
pub fn chip_tint(base: Color32) -> Color32 {
    if is_light_mode() {
        mix_white(base, 0.14)
    } else {
        base.gamma_multiply(0.28)
    }
}

/// 本地分支标签文字色
///
/// # 参数
/// - `base`：分支颜色
///
/// # 返回值
/// 标签文字颜色
pub fn chip_tint_fg(base: Color32) -> Color32 {
    if is_light_mode() {
        base
    } else {
        base.gamma_multiply(1.35)
    }
}

/// HEAD 标签底色
///
/// # 参数
/// - `base`：分支颜色
///
/// # 返回值
/// 标签填充色
pub fn head_chip_bg(base: Color32) -> Color32 {
    if is_light_mode() {
        base
    } else {
        base.gamma_multiply(0.42)
    }
}

/// 将颜色与白色按权重混合
///
/// # 参数
/// - `color`：原色
/// - `weight`：原色占比
///
/// # 返回值
/// 混合后的不透明颜色
fn mix_white(color: Color32, weight: f32) -> Color32 {
    let blend = |c: u8| (255.0 + (c as f32 - 255.0) * weight).round() as u8;
    Color32::from_rgb(blend(color.r()), blend(color.g()), blend(color.b()))
}

/// 根背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn bg_root() -> Color32 {
    pal().bg_root
}

/// 面板背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn bg_panel() -> Color32 {
    pal().bg_panel
}

/// 次级面板背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn bg_panel_alt() -> Color32 {
    pal().bg_panel_alt
}

/// 卡片与按钮背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn bg_card() -> Color32 {
    pal().bg_card
}

/// 悬停背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn bg_hover() -> Color32 {
    pal().bg_hover
}

/// 选中背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn bg_selected() -> Color32 {
    pal().bg_selected
}

/// 输入框背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn bg_input() -> Color32 {
    pal().bg_input
}

/// 边框色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn border() -> Color32 {
    pal().border
}

/// 弱边框色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn border_soft() -> Color32 {
    pal().border_soft
}

/// 主要文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn fg_primary() -> Color32 {
    pal().fg_primary
}

/// 次要文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn fg_secondary() -> Color32 {
    pal().fg_secondary
}

/// 弱化文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn fg_muted() -> Color32 {
    pal().fg_muted
}

/// 选中或高对比底色上的文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn fg_bright() -> Color32 {
    pal().fg_bright
}

/// 强调色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn accent() -> Color32 {
    pal().accent
}

/// 实心按钮强调色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn accent_soft() -> Color32 {
    pal().accent_soft
}

/// 绿色状态色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn green() -> Color32 {
    pal().green
}

/// 红色状态色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn red() -> Color32 {
    pal().red
}

/// 黄色状态色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn yellow() -> Color32 {
    pal().yellow
}

/// 紫色状态色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn purple() -> Color32 {
    pal().purple
}

/// 青色状态色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn cyan() -> Color32 {
    pal().cyan
}

/// 未提交节点颜色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn graph_uncommitted() -> Color32 {
    pal().graph_uncommitted
}

/// 差异新增行文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn diff_add_fg() -> Color32 {
    pal().diff_add_fg
}

/// 差异新增行背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn diff_add_bg() -> Color32 {
    pal().diff_add_bg
}

/// 差异删除行文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn diff_del_fg() -> Color32 {
    pal().diff_del_fg
}

/// 差异删除行背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn diff_del_bg() -> Color32 {
    pal().diff_del_bg
}

/// 差异块头文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn diff_hunk_fg() -> Color32 {
    pal().diff_hunk_fg
}

/// 差异块头背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn diff_hunk_bg() -> Color32 {
    pal().diff_hunk_bg
}

/// 差异元信息文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn diff_meta_fg() -> Color32 {
    pal().diff_meta_fg
}

/// 并排差异占位背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn diff_empty_bg() -> Color32 {
    pal().diff_empty_bg
}

/// 远程引用徽标文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn chip_remote_fg() -> Color32 {
    pal().chip_remote_fg
}

/// 标签徽标文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn chip_tag_fg() -> Color32 {
    pal().chip_tag_fg
}

/// 储藏徽标文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn chip_stash_fg() -> Color32 {
    pal().chip_stash_fg
}

/// 比较基准徽标文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn chip_base_fg() -> Color32 {
    pal().chip_base_fg
}

/// 操作进行中横幅背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn banner_warn_bg() -> Color32 {
    pal().banner_warn_bg
}

/// 警告胶囊前景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn chip_warn_fg() -> Color32 {
    pal().chip_warn_fg
}

/// 比较提示条背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn compare_bar_bg() -> Color32 {
    pal().compare_bar_bg
}

/// 合并标签文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn chip_merge_fg() -> Color32 {
    pal().chip_merge_fg
}

/// 错误提示背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn toast_err_bg() -> Color32 {
    pal().toast_err_bg
}

/// 错误提示文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn toast_err_fg() -> Color32 {
    pal().toast_err_fg
}

/// 成功提示背景色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn toast_ok_bg() -> Color32 {
    pal().toast_ok_bg
}

/// 成功提示文字色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn toast_ok_fg() -> Color32 {
    pal().toast_ok_fg
}

/// 文件夹图标颜色
///
/// # 返回值
/// 当前模式对应的颜色
pub fn folder_fg() -> Color32 {
    pal().folder_fg
}
