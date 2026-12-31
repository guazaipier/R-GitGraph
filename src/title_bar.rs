//! 自绘窗口标题栏：菜单入口、仓库标签与窗口控制按钮
//!
//! 窗口关闭系统装饰后由本模块绘制最顶行，左侧内容由调用方排布，右侧为窗口控制按钮

use egui::{
    Align, Color32, Context, CornerRadius, Id, Layout, Margin, Pos2, Rect, Sense, Stroke, Ui,
    Vec2,
};

use crate::theme;

/// 标题栏高度
pub const TITLE_BAR_H: f32 = 34.0;

/// 标题栏左右留白
const MARGIN_X: i8 = 8;

/// 窗口控制按钮宽度
const BUTTON_W: f32 = 44.0;

/// 标题栏左侧菜单与标签之后最少保留的窗口拖动空白宽度
const MIN_DRAG_GAP: f32 = 24.0;

/// 窗口控制按钮触发的动作
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WindowAction {
    /// 最小化窗口
    Minimize,
    /// 最大化窗口
    Maximize,
    /// 从最大化状态还原
    Restore,
    /// 关闭窗口
    Close,
}

/// 标题栏一帧的交互结果
#[derive(Default)]
pub struct TitleBarState {
    /// 在标题或空白处按下鼠标，需要启动窗口拖动
    pub drag: bool,
    /// 双击标题栏，需要切换最大化状态
    pub toggle_maximize: bool,
    /// 窗口控制按钮动作
    pub action: Option<WindowAction>,
}

/// 在窗口顶部绘制自绘标题栏
///
/// # 参数
/// - `ui`：当前界面
/// - `ctx`：egui 上下文
/// - `maximized`：窗口是否处于最大化状态
/// - `content`：左侧菜单与仓库标签绘制回调
///
/// # 返回值
/// 标题栏交互结果
pub fn show_panel(
    ui: &mut Ui,
    ctx: &Context,
    maximized: bool,
    content: impl FnOnce(&mut Ui),
) -> TitleBarState {
    egui::Panel::top(Id::new("ggs_title_bar"))
        .exact_size(TITLE_BAR_H)
        .frame(
            egui::Frame::NONE
                .fill(theme::bg_panel_alt())
                .inner_margin(Margin::symmetric(MARGIN_X, 0))
                .stroke(Stroke::new(1.0, theme::border_soft())),
        )
        .show(ui, |ui| show(ui, ctx, maximized, content))
        .inner
}

/// 绘制标题栏内容
///
/// # 参数
/// - `ui`：当前界面
/// - `ctx`：egui 上下文
/// - `maximized`：窗口是否处于最大化状态
/// - `content`：左侧菜单与仓库标签绘制回调
///
/// # 返回值
/// 标题栏交互结果
fn show(
    ui: &mut Ui,
    ctx: &Context,
    maximized: bool,
    content: impl FnOnce(&mut Ui),
) -> TitleBarState {
    let mut state = TitleBarState::default();
    let area = ui.available_rect_before_wrap();
    // 窗口控制按钮固定在标题栏右端
    let buttons_width = BUTTON_W * 3.0;
    let buttons_left = (area.right() - buttons_width).max(area.left());
    ui.spacing_mut().interact_size.y = TITLE_BAR_H;
    // 内容子界面限制在窗口按钮左侧，避免标签过多时把窗口按钮挤出屏幕
    let content_rect = Rect::from_min_max(
        area.min,
        Pos2::new((buttons_left - MIN_DRAG_GAP).max(area.left()), area.bottom()),
    );
    let mut content_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(content_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    content_ui.spacing_mut().item_spacing.x = 6.0;
    content(&mut content_ui);
    let content_right = content_ui.min_rect().right().min(buttons_left - MIN_DRAG_GAP);
    // 内容区与窗口按钮之间的空白拖动窗口，双击切换最大化
    let gap_rect = Rect::from_min_max(
        Pos2::new(content_right.max(area.left()), area.top()),
        Pos2::new(buttons_left, area.bottom()),
    );
    let gap = ui.interact(gap_rect, ui.id().with("gap"), Sense::click());
    // 窗口控制按钮
    let painter = ui.painter().clone();
    for (index, button) in button_order(maximized).iter().enumerate() {
        let rect = Rect::from_min_size(
            Pos2::new(buttons_left + BUTTON_W * index as f32, area.top()),
            Vec2::new(BUTTON_W, TITLE_BAR_H),
        );
        let response = ui.interact(rect, ui.id().with(("window_button", index)), Sense::click());
        paint_button(&painter, rect, *button, response.hovered());
        if response.clicked() {
            state.action = Some(*button);
        }
    }
    state.drag = drag_requested(ctx, &[gap_rect]);
    state.toggle_maximize = gap.double_clicked();
    state
}

/// 按标题栏交互结果向窗口发送指令
///
/// # 参数
/// - `ctx`：egui 上下文
/// - `maximized`：窗口是否处于最大化状态
/// - `state`：标题栏交互结果
pub fn apply_state(ctx: &Context, maximized: bool, state: TitleBarState) {
    if state.toggle_maximize {
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
    } else if state.drag {
        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    let command = match state.action {
        Some(WindowAction::Minimize) => Some(egui::ViewportCommand::Minimized(true)),
        Some(WindowAction::Maximize) => Some(egui::ViewportCommand::Maximized(true)),
        Some(WindowAction::Restore) => Some(egui::ViewportCommand::Maximized(false)),
        Some(WindowAction::Close) => Some(egui::ViewportCommand::Close),
        None => None,
    };
    if let Some(command) = command {
        ctx.send_viewport_cmd(command);
    }
}

/// 按窗口状态给出控制按钮的顺序
///
/// # 参数
/// - `maximized`：窗口是否处于最大化状态
///
/// # 返回值
/// 从左到右的按钮种类
fn button_order(maximized: bool) -> [WindowAction; 3] {
    let middle = if maximized {
        WindowAction::Restore
    } else {
        WindowAction::Maximize
    };
    [WindowAction::Minimize, middle, WindowAction::Close]
}

/// 判断鼠标是否在可拖动区域按下，需要拖动窗口
///
/// # 参数
/// - `ctx`：egui 上下文
/// - `rects`：可拖动区域
///
/// # 返回值
/// 是否需要启动窗口拖动
fn drag_requested(ctx: &Context, rects: &[Rect]) -> bool {
    if !ctx.input(|i| i.pointer.primary_pressed()) {
        return false;
    }
    match ctx.input(|i| i.pointer.press_origin()) {
        Some(origin) => rects.iter().any(|rect| rect.contains(origin)),
        None => false,
    }
}

/// 绘制窗口控制按钮
///
/// # 参数
/// - `painter`：画笔
/// - `rect`：按钮区域
/// - `button`：按钮种类
/// - `hovered`：鼠标是否悬停在按钮上
fn paint_button(painter: &egui::Painter, rect: Rect, button: WindowAction, hovered: bool) {
    let is_close = button == WindowAction::Close;
    if hovered {
        let fill = if is_close { theme::red() } else { theme::bg_hover() };
        painter.rect_filled(rect, CornerRadius::ZERO, fill);
    }
    let colour = if hovered {
        if is_close { Color32::WHITE } else { theme::fg_bright() }
    } else {
        theme::fg_secondary()
    };
    let stroke = Stroke::new(1.0, colour);
    let centre = Pos2::new(
        snap_half_pixel(painter, rect.center().x),
        snap_half_pixel(painter, rect.center().y),
    );
    paint_glyph(painter, centre, button, stroke);
}

/// 将坐标对齐到物理像素半格，避免 1px 描边被抗锯齿糊成两像素
///
/// # 参数
/// - `painter`：画笔，提供当前缩放比
/// - `value`：逻辑坐标
///
/// # 返回值
/// 对齐后的逻辑坐标
fn snap_half_pixel(painter: &egui::Painter, value: f32) -> f32 {
    let scale = painter.pixels_per_point();
    ((value * scale).floor() + 0.5) / scale
}

/// 在给定中心点绘制窗口控制图标
///
/// # 参数
/// - `painter`：画笔
/// - `c`：图标中心点，已对齐像素半格
/// - `button`：按钮种类
/// - `stroke`：统一描边
fn paint_glyph(painter: &egui::Painter, c: Pos2, button: WindowAction, stroke: Stroke) {
    let kind = egui::StrokeKind::Middle;
    match button {
        WindowAction::Minimize => {
            painter.line_segment(
                [Pos2::new(c.x - 5.0, c.y), Pos2::new(c.x + 5.0, c.y)],
                stroke,
            );
        }
        WindowAction::Maximize => {
            painter.rect_stroke(
                Rect::from_center_size(c, Vec2::splat(10.0)),
                CornerRadius::ZERO,
                stroke,
                kind,
            );
        }
        WindowAction::Restore => {
            let (front, back) = restore_rects(c);
            painter.rect_stroke(front, CornerRadius::ZERO, stroke, kind);
            painter.line_segment([back.left_top(), back.right_top()], stroke);
            painter.line_segment([back.right_top(), back.right_bottom()], stroke);
        }
        WindowAction::Close => {
            painter.line_segment(
                [Pos2::new(c.x - 5.0, c.y - 5.0), Pos2::new(c.x + 5.0, c.y + 5.0)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x + 5.0, c.y - 5.0), Pos2::new(c.x - 5.0, c.y + 5.0)],
                stroke,
            );
        }
    }
}

/// 计算还原图标的前框与后框矩形
///
/// # 参数
/// - `c`：图标中心点
///
/// # 返回值
/// (前框, 后框)，后框只绘制露在前框外的上边与右边
fn restore_rects(c: Pos2) -> (Rect, Rect) {
    let front = Rect::from_min_max(
        Pos2::new(c.x - 6.0, c.y - 2.0),
        Pos2::new(c.x + 2.0, c.y + 6.0),
    );
    let back = Rect::from_min_max(
        Pos2::new(c.x - 2.0, c.y - 6.0),
        Pos2::new(c.x + 6.0, c.y + 2.0),
    );
    (front, back)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造无头上下文与输入
    ///
    /// # 返回值
    /// 上下文与初始输入
    fn headless() -> (egui::Context, egui::RawInput) {
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0)));
        (ctx, input)
    }

    /// 绘制一帧标题栏并返回交互结果
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    /// - `input`：输入
    /// - `maximized`：窗口是否处于最大化状态
    ///
    /// # 返回值
    /// 标题栏交互结果
    fn run_frame(ctx: &egui::Context, input: &mut egui::RawInput, maximized: bool) -> TitleBarState {
        let mut result = TitleBarState::default();
        let mut ran = |ui: &mut Ui| {
            result = show_panel(ui, ctx, maximized, |ui| {
                ui.add(egui::Button::new("菜单").min_size(Vec2::new(120.0, 26.0)));
            });
        };
        let mut output = ctx.run_ui(input.take(), &mut ran);
        output.textures_delta.clear();
        result
    }

    /// 窗口控制按钮固定在标题栏右端
    ///
    /// # 参数
    /// - `screen_width`：窗口宽度
    ///
    /// # 返回值
    /// 从左到右的按钮中心横坐标
    fn button_centers(screen_width: f32) -> Vec<f32> {
        let left = screen_width - MARGIN_X as f32 - BUTTON_W * 3.0;
        (0..3)
            .map(|index| left + BUTTON_W * (index as f32 + 0.5))
            .collect()
    }

    /// 在指定位置按下并松开鼠标
    ///
    /// # 参数
    /// - `input`：输入
    /// - `pos`：鼠标位置
    fn click(input: &mut egui::RawInput, pos: Pos2) {
        input.events.push(egui::Event::PointerMoved(pos));
        input.events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Default::default(),
        });
        input.events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Default::default(),
        });
    }

    #[test]
    fn title_bar_close_button_reports_close_action() {
        let (ctx, mut input) = headless();
        run_frame(&ctx, &mut input, false);
        let close_x = button_centers(1200.0)[2];
        click(&mut input, Pos2::new(close_x, TITLE_BAR_H * 0.5));
        let state = run_frame(&ctx, &mut input, false);
        assert_eq!(state.action, Some(WindowAction::Close));
        assert!(!state.drag);
    }

    #[test]
    fn title_bar_maximize_button_reports_maximize_action() {
        let (ctx, mut input) = headless();
        run_frame(&ctx, &mut input, false);
        let maximize_x = button_centers(1200.0)[1];
        click(&mut input, Pos2::new(maximize_x, TITLE_BAR_H * 0.5));
        let state = run_frame(&ctx, &mut input, false);
        assert_eq!(state.action, Some(WindowAction::Maximize));
    }

    #[test]
    fn title_bar_press_on_blank_gap_requests_drag() {
        let (ctx, mut input) = headless();
        run_frame(&ctx, &mut input, false);
        input.events.push(egui::Event::PointerMoved(Pos2::new(
            600.0,
            TITLE_BAR_H * 0.5,
        )));
        input.events.push(egui::Event::PointerButton {
            pos: Pos2::new(600.0, TITLE_BAR_H * 0.5),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Default::default(),
        });
        let state = run_frame(&ctx, &mut input, false);
        assert!(state.drag);
        assert_eq!(state.action, None);
    }

    #[test]
    fn title_bar_press_on_content_area_does_not_drag() {
        let (ctx, mut input) = headless();
        run_frame(&ctx, &mut input, false);
        input.events.push(egui::Event::PointerMoved(Pos2::new(
            MARGIN_X as f32 + 20.0,
            TITLE_BAR_H * 0.5,
        )));
        input.events.push(egui::Event::PointerButton {
            pos: Pos2::new(MARGIN_X as f32 + 20.0, TITLE_BAR_H * 0.5),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Default::default(),
        });
        let state = run_frame(&ctx, &mut input, false);
        assert!(!state.drag);
        assert_eq!(state.action, None);
    }

    /// 读取窗口收到的指令
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    ///
    /// # 返回值
    /// 指令列表
    fn commands(ctx: &egui::Context) -> Vec<egui::ViewportCommand> {
        ctx.viewport_for(ctx.viewport_id(), |vp| vp.commands.clone())
    }

    #[test]
    fn title_bar_press_on_blank_gap_sends_start_drag() {
        let (ctx, mut input) = headless();
        run_frame(&ctx, &mut input, false);
        let pos = Pos2::new(600.0, TITLE_BAR_H * 0.5);
        input.events.push(egui::Event::PointerMoved(pos));
        input.events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Default::default(),
        });
        let state = run_frame(&ctx, &mut input, false);
        assert!(state.drag);
        apply_state(&ctx, false, state);
        assert!(commands(&ctx).contains(&egui::ViewportCommand::StartDrag));
    }

    #[test]
    fn title_bar_close_button_sends_close_command() {
        let (ctx, mut input) = headless();
        run_frame(&ctx, &mut input, false);
        let close_x = button_centers(1200.0)[2];
        click(&mut input, Pos2::new(close_x, TITLE_BAR_H * 0.5));
        let state = run_frame(&ctx, &mut input, false);
        assert_eq!(state.action, Some(WindowAction::Close));
        apply_state(&ctx, false, state);
        assert!(commands(&ctx).contains(&egui::ViewportCommand::Close));
    }

    #[test]
    fn title_bar_maximize_button_sends_maximize_command() {
        let (ctx, mut input) = headless();
        run_frame(&ctx, &mut input, false);
        let maximize_x = button_centers(1200.0)[1];
        click(&mut input, Pos2::new(maximize_x, TITLE_BAR_H * 0.5));
        let state = run_frame(&ctx, &mut input, false);
        assert_eq!(state.action, Some(WindowAction::Maximize));
        apply_state(&ctx, false, state);
        assert!(commands(&ctx).contains(&egui::ViewportCommand::Maximized(true)));
    }

    #[test]
    fn title_bar_minimize_button_sends_minimize_command() {
        let (ctx, mut input) = headless();
        run_frame(&ctx, &mut input, false);
        let minimize_x = button_centers(1200.0)[0];
        click(&mut input, Pos2::new(minimize_x, TITLE_BAR_H * 0.5));
        let state = run_frame(&ctx, &mut input, false);
        assert_eq!(state.action, Some(WindowAction::Minimize));
        apply_state(&ctx, false, state);
        assert!(commands(&ctx).contains(&egui::ViewportCommand::Minimized(true)));
    }

    #[test]
    fn maximized_window_offers_restore_button() {
        assert_eq!(
            button_order(true),
            [
                WindowAction::Minimize,
                WindowAction::Restore,
                WindowAction::Close
            ]
        );
        assert_eq!(
            button_order(false),
            [
                WindowAction::Minimize,
                WindowAction::Maximize,
                WindowAction::Close
            ]
        );
    }

    /// 还原图标的前后框间隙清晰且整体居中
    #[test]
    fn restore_glyph_keeps_clear_gap() {
        let c = Pos2::new(100.5, 50.5);
        let (front, back) = restore_rects(c);
        assert!(front.top() - back.top() >= 3.0);
        assert!(back.right() - front.right() >= 3.0);
        assert_eq!(front.size(), back.size());
        assert_eq!((front.left() + back.right()) * 0.5, c.x);
        assert_eq!((front.top() + back.bottom()) * 0.5, c.y);
    }

    /// 左侧内容占满剩余宽度时，窗口控制按钮仍固定在右端且不触发拖动
    #[test]
    fn wide_content_keeps_window_buttons_pinned() {
        let (ctx, mut input) = headless();
        let run_wide = |input: &mut egui::RawInput| -> TitleBarState {
            let mut result = TitleBarState::default();
            let mut ran = |ui: &mut Ui| {
                result = show_panel(ui, &ctx, false, |ui| {
                    ui.add(egui::Button::new("很长的一组标签内容").min_size(Vec2::new(1400.0, 26.0)));
                });
            };
            let mut output = ctx.run_ui(input.take(), &mut ran);
            output.textures_delta.clear();
            result
        };
        run_wide(&mut input);
        let close_x = button_centers(1200.0)[2];
        click(&mut input, Pos2::new(close_x, TITLE_BAR_H * 0.5));
        let state = run_wide(&mut input);
        assert_eq!(state.action, Some(WindowAction::Close));
        assert!(!state.drag);
    }}
