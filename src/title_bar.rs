//! 自绘窗口标题栏：应用标题、菜单区与窗口控制按钮
//!
//! 窗口关闭系统装饰后由本模块绘制最顶行，菜单栏与窗口控制按钮同处一行

use egui::{
    Align, Color32, Context, CornerRadius, Id, Layout, Margin, Pos2, Rect, RichText, Sense,
    Stroke, Ui, Vec2,
};

use crate::theme;

/// 标题栏高度
pub const TITLE_BAR_H: f32 = 30.0;

/// 标题栏左右留白
const MARGIN_X: i8 = 8;

/// 菜单区预留宽度
const MENUS_W: f32 = 270.0;

/// 窗口控制按钮宽度
const BUTTON_W: f32 = 44.0;

/// 标题栏显示的应用名
const APP_TITLE: &str = "Git Graph Studio";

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
/// - `menus`：菜单区绘制回调
///
/// # 返回值
/// 标题栏交互结果
pub fn show_panel(
    ui: &mut Ui,
    ctx: &Context,
    maximized: bool,
    menus: impl FnOnce(&mut Ui),
) -> TitleBarState {
    egui::Panel::top(Id::new("ggs_title_bar"))
        .exact_size(TITLE_BAR_H)
        .frame(
            egui::Frame::NONE
                .fill(theme::BG_ROOT)
                .inner_margin(Margin::symmetric(MARGIN_X, 0))
                .stroke(Stroke::new(1.0, theme::BORDER_SOFT)),
        )
        .show(ui, |ui| show(ui, ctx, maximized, menus))
        .inner
}

/// 绘制标题栏内容
///
/// # 参数
/// - `ui`：当前界面
/// - `ctx`：egui 上下文
/// - `maximized`：窗口是否处于最大化状态
/// - `menus`：菜单区绘制回调
///
/// # 返回值
/// 标题栏交互结果
fn show(
    ui: &mut Ui,
    ctx: &Context,
    maximized: bool,
    menus: impl FnOnce(&mut Ui),
) -> TitleBarState {
    let mut state = TitleBarState::default();
    let area = ui.available_rect_before_wrap();
    // 窗口控制按钮固定在标题栏右端
    let buttons_width = BUTTON_W * 3.0;
    let buttons_left = area.right() - buttons_width;
    let mut title_rect = Rect::ZERO;
    let mut menus_rect = Rect::ZERO;
    let mut title_double = false;
    ui.spacing_mut().interact_size.y = TITLE_BAR_H;
    ui.horizontal(|ui| {
        // 应用标题同时是拖动窗口的手柄
        let title = ui.add(
            egui::Label::new(RichText::new(APP_TITLE).strong()).sense(Sense::click()),
        );
        title_rect = title.rect;
        title_double = title.double_clicked();
        // 菜单区宽度固定，右侧留给窗口控制按钮
        let menus_width = MENUS_W.min((buttons_left - title_rect.right()).max(0.0));
        let (allocated, _) =
            ui.allocate_exact_size(Vec2::new(menus_width, TITLE_BAR_H), Sense::empty());
        let mut menus_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(allocated)
                .layout(Layout::left_to_right(Align::Center)),
        );
        menus(&mut menus_ui);
        menus_rect = allocated;
    });
    // 菜单与窗口按钮之间的空白同样可以拖动窗口
    let gap_rect = Rect::from_min_size(
        Pos2::new(menus_rect.right(), area.top()),
        Vec2::new((buttons_left - menus_rect.right()).max(0.0), TITLE_BAR_H),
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
    let drag_rects = [title_rect, gap_rect];
    state.drag = drag_requested(ctx, &drag_rects);
    state.toggle_maximize = gap.double_clicked() || title_double;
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
        let fill = if is_close { theme::RED } else { theme::BG_HOVER };
        painter.rect_filled(rect, CornerRadius::ZERO, fill);
    }
    let colour = if hovered {
        Color32::WHITE
    } else {
        theme::FG_SECONDARY
    };
    let stroke = Stroke::new(1.2, colour);
    let kind = egui::StrokeKind::Middle;
    let c = rect.center();
    match button {
        WindowAction::Minimize => {
            painter.line_segment(
                [Pos2::new(c.x - 5.0, c.y + 4.0), Pos2::new(c.x + 5.0, c.y + 4.0)],
                stroke,
            );
        }
        WindowAction::Maximize => {
            painter.rect_stroke(
                Rect::from_center_size(c, Vec2::new(10.0, 10.0)),
                CornerRadius::ZERO,
                stroke,
                kind,
            );
        }
        WindowAction::Restore => {
            painter.rect_stroke(
                Rect::from_center_size(c - Vec2::new(2.5, 2.5), Vec2::new(9.0, 9.0)),
                CornerRadius::ZERO,
                stroke,
                kind,
            );
            painter.line_segment(
                [Pos2::new(c.x + 2.5, c.y - 6.5), Pos2::new(c.x + 6.5, c.y - 6.5)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x + 6.5, c.y - 6.5), Pos2::new(c.x + 6.5, c.y - 1.5)],
                stroke,
            );
        }
        WindowAction::Close => {
            painter.line_segment(
                [Pos2::new(c.x - 4.0, c.y - 4.0), Pos2::new(c.x + 4.0, c.y + 4.0)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x + 4.0, c.y - 4.0), Pos2::new(c.x - 4.0, c.y + 4.0)],
                stroke,
            );
        }
    }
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
            result = show_panel(ui, ctx, maximized, |_ui| {});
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
    fn title_bar_press_on_title_requests_drag() {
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
        assert!(state.drag);
        assert_eq!(state.action, None);
    }

    #[test]
    fn title_bar_press_on_menu_area_does_not_drag() {
        let (ctx, mut input) = headless();
        run_frame(&ctx, &mut input, false);
        input.events.push(egui::Event::PointerMoved(Pos2::new(
            MARGIN_X as f32 + 160.0,
            TITLE_BAR_H * 0.5,
        )));
        input.events.push(egui::Event::PointerButton {
            pos: Pos2::new(MARGIN_X as f32 + 160.0, TITLE_BAR_H * 0.5),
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
    fn title_bar_press_on_title_sends_start_drag() {
        let (ctx, mut input) = headless();
        run_frame(&ctx, &mut input, false);
        let pos = Pos2::new(MARGIN_X as f32 + 20.0, TITLE_BAR_H * 0.5);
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
}
