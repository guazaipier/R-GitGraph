//! 工作区浮动面板组：仓库、提交图与更改可拖动、缩放、重叠，也可把标签拖进其它面板
//! 面板组矩形以相对内容区的比例保存，窗口尺寸变化时保持相对位置与尺寸

use egui::{
    Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Layout, Painter, Pos2, Rect, Sense,
    Stroke, Ui, Vec2,
};
use crate::theme;

/// 面板标题栏高度
pub const HEADER_H: f32 = 26.0;
/// 标签页高度
const TAB_H: f32 = 22.0;
/// 面板圆角半径
const PANEL_RADIUS: u8 = 8;
/// 边缘缩放热区厚度
const EDGE: f32 = 5.0;
/// 右下角缩放热区尺寸
const CORNER: f32 = 15.0;
/// 面板被拖出内容区时至少保留在视野内的宽度
const KEEP_VISIBLE: f32 = 120.0;

/// 工作区内的三个面板视图
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PanelId {
    /// 左侧仓库与分支面板
    Sidebar,
    /// 中间提交图面板
    Graph,
    /// 右侧更改与详情面板
    Details,
}

impl PanelId {
    /// 面板序号，用于生成稳定的界面编号
    ///
    /// # 返回值
    /// 0 到 2 之间的面板序号
    fn index(self) -> u8 {
        match self {
            PanelId::Sidebar => 0,
            PanelId::Graph => 1,
            PanelId::Details => 2,
        }
    }

    /// 标签与标题栏文字
    ///
    /// # 返回值
    /// 面板名称
    pub fn title(self) -> &'static str {
        match self {
            PanelId::Sidebar => "仓库",
            PanelId::Graph => "提交图",
            PanelId::Details => "更改",
        }
    }

    /// 面板内容区背景色
    ///
    /// # 返回值
    /// 与各面板原有配色一致的主题色
    pub fn fill(self) -> Color32 {
        match self {
            PanelId::Sidebar => theme::BG_PANEL_ALT,
            PanelId::Graph | PanelId::Details => theme::BG_PANEL,
        }
    }

    /// 面板最小像素尺寸
    ///
    /// # 返回值
    /// 宽高最小值
    fn min_size(self) -> Vec2 {
        match self {
            PanelId::Sidebar => Vec2::new(170.0, 140.0),
            PanelId::Graph => Vec2::new(260.0, 160.0),
            PanelId::Details => Vec2::new(300.0, 160.0),
        }
    }

    /// 内容区四边内边距
    ///
    /// # 返回值
    /// 左、上、右、下统一使用该内边距
    fn content_inset(self) -> f32 {
        match self {
            PanelId::Sidebar => 8.0,
            _ => 0.0,
        }
    }
}

/// 单个面板组相对工作区内容区的比例矩形
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct PanelRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// 一个面板组：同一块区域内以标签页形式叠放的若干面板视图
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PanelGroup {
    pub rect: PanelRect,
    /// 标签页顺序，至少包含一项
    pub tabs: Vec<PanelId>,
    /// 当前显示的标签页
    pub active: PanelId,
}

/// 全部面板组的位置、标签与叠放顺序
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PanelLayout {
    pub groups: Vec<PanelGroup>,
    /// 从底到顶的组叠放顺序，元素为 `groups` 下标
    pub order: Vec<usize>,
}

/// 缩放时被拖动的边缘
#[derive(Clone, Copy, Default)]
pub struct Edges {
    /// 左边缘
    pub left: bool,
    /// 右边缘
    pub right: bool,
    /// 上边缘
    pub top: bool,
    /// 下边缘
    pub bottom: bool,
}

/// 正在拖动的面板标签页
#[derive(Clone, Copy, Debug)]
pub struct TabDrag {
    /// 被拖动的视图
    pub view: PanelId,
    /// 拖起时的组矩形，并入其它组后用于扩展目标面板
    pub origin: Rect,
}

/// 面板可交互的拖动手柄
#[derive(Clone, Copy, PartialEq, Eq)]
enum Handle {
    Left,
    Right,
    Top,
    Bottom,
    Corner,
}

/// 拖动标签页松开时的处置方式
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropAction {
    /// 落在原面板上或不可拆分，保持不动
    Cancel,
    /// 并入指定面板组成为标签页
    Merge(usize),
    /// 在指针处拆分为独立面板
    Detach,
}

impl Handle {
    /// 手柄编号，用于生成稳定的界面编号
    ///
    /// # 返回值
    /// 手柄序号
    fn index(self) -> u8 {
        match self {
            Handle::Left => 0,
            Handle::Right => 1,
            Handle::Top => 2,
            Handle::Bottom => 3,
            Handle::Corner => 4,
        }
    }
}

/// 判断两个面板组是否同高且水平相接，用于合并后扩展目标面板
///
/// # 参数
/// - `a`：拖起时的面板矩形
/// - `b`：目标面板矩形
///
/// # 返回值
/// 两者上下边对齐且水平方向相邻或重叠时返回 true
fn panels_adjacent(a: Rect, b: Rect) -> bool {
    let same_band = (a.top() - b.top()).abs() < 2.0 && (a.bottom() - b.bottom()).abs() < 2.0;
    let touch = a.right() >= b.left() - 2.0 && a.left() <= b.right() + 2.0;
    same_band && touch
}

impl PanelLayout {
    /// 按内容区大小生成默认布局：仓库、提交图、更改各成一组并排
    ///
    /// # 参数
    /// - `area`：工作区内容区
    ///
    /// # 返回值
    /// 默认面板布局
    pub fn default_for(area: Rect) -> PanelLayout {
        let width = area.width().max(1.0);
        let side = 236.0_f32.min(width * 0.28);
        let detail = 460.0_f32.min(width * 0.42);
        let graph = (width - side - detail).max(120.0);
        let frac = |left: f32, w: f32| PanelRect {
            x: left / width,
            y: 0.0,
            w: w / width,
            h: 1.0,
        };
        PanelLayout {
            groups: vec![
                PanelGroup {
                    rect: frac(0.0, side),
                    tabs: vec![PanelId::Sidebar],
                    active: PanelId::Sidebar,
                },
                PanelGroup {
                    rect: frac(side, graph),
                    tabs: vec![PanelId::Graph],
                    active: PanelId::Graph,
                },
                PanelGroup {
                    rect: frac(side + graph, detail),
                    tabs: vec![PanelId::Details],
                    active: PanelId::Details,
                },
            ],
            order: vec![1, 0, 2],
        }
    }

    /// 面板组的最小像素尺寸，取组内各标签页要求的最小值的较大者
    ///
    /// # 参数
    /// - `group`：面板组下标
    ///
    /// # 返回值
    /// 宽高最小值
    fn group_min(&self, group: usize) -> Vec2 {
        let Some(entry) = self.groups.get(group) else {
            return Vec2::new(160.0, 140.0);
        };
        let mut width: f32 = 60.0;
        let mut height: f32 = 140.0;
        for tab in &entry.tabs {
            let min = tab.min_size();
            width = width.max(min.x);
            height = height.max(min.y);
        }
        if entry.tabs.len() > 1 {
            width = width.max(72.0 * entry.tabs.len() as f32 + 36.0);
        }
        Vec2::new(width, height)
    }

    /// 计算面板组在内容区中的像素矩形，保证不小于最小尺寸且标题栏始终可见
    ///
    /// # 参数
    /// - `group`：面板组下标
    /// - `area`：工作区内容区
    ///
    /// # 返回值
    /// 可直接用于绘制与交互的像素矩形，允许部分超出内容区以支持重叠
    pub fn rect_of(&self, group: usize, area: Rect) -> Rect {
        let Some(entry) = self.groups.get(group) else {
            return Rect::NOTHING;
        };
        let min = self.group_min(group);
        let aw = area.width().max(1.0);
        let ah = area.height().max(1.0);
        let w = (entry.rect.w * aw).clamp(min.x.min(aw), aw);
        let h = (entry.rect.h * ah).clamp(min.y.min(ah), ah);
        let keep = w.min(KEEP_VISIBLE);
        let min_x = area.left() - (w - keep);
        let max_x = (area.right() - keep).max(min_x);
        let max_y = (area.bottom() - HEADER_H).max(area.top());
        let x = (area.left() + entry.rect.x * aw).clamp(min_x, max_x);
        let y = (area.top() + entry.rect.y * ah).clamp(area.top(), max_y);
        Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, h))
    }

    /// 把像素矩形按内容区换算为比例并写回布局
    ///
    /// # 参数
    /// - `group`：面板组下标
    /// - `rect`：新的像素矩形
    /// - `area`：工作区内容区
    fn store(&mut self, group: usize, rect: Rect, area: Rect) {
        let aw = area.width().max(1.0);
        let ah = area.height().max(1.0);
        let frac = PanelRect {
            x: (rect.left() - area.left()) / aw,
            y: (rect.top() - area.top()) / ah,
            w: rect.width() / aw,
            h: rect.height() / ah,
        };
        if let Some(entry) = self.groups.get_mut(group) {
            entry.rect = frac;
        }
    }

    /// 把指定面板组置于最上层，已经置顶时不变化
    ///
    /// # 参数
    /// - `group`：面板组下标
    ///
    /// # 返回值
    /// 叠放顺序发生变化时返回 true
    pub fn raise_group(&mut self, group: usize) -> bool {
        if self.order.last() == Some(&group) || group >= self.groups.len() {
            return false;
        }
        let Some(pos) = self.order.iter().position(|item| *item == group) else {
            return false;
        };
        self.order.remove(pos);
        self.order.push(group);
        true
    }

    /// 按位移移动面板组，位置限制在内容区范围内
    ///
    /// # 参数
    /// - `group`：面板组下标
    /// - `delta`：本帧指针位移
    /// - `area`：工作区内容区
    pub fn move_group(&mut self, group: usize, delta: Vec2, area: Rect) {
        let rect = self.rect_of(group, area);
        if !rect.is_positive() {
            return;
        }
        let keep = rect.width().min(KEEP_VISIBLE);
        let min_x = area.left() - (rect.width() - keep);
        let max_x = (area.right() - keep).max(min_x);
        let max_y = (area.bottom() - HEADER_H).max(area.top());
        let x = (rect.left() + delta.x).clamp(min_x, max_x);
        let y = (rect.top() + delta.y).clamp(area.top(), max_y);
        let moved = Rect::from_min_size(Pos2::new(x, y), rect.size());
        self.store(group, moved, area);
    }

    /// 按拖动的边缘或右下角缩放面板组，保持最小尺寸与内容区边界
    ///
    /// # 参数
    /// - `group`：面板组下标
    /// - `dx`：水平位移
    /// - `dy`：垂直位移
    /// - `edges`：本次拖动的边缘
    /// - `area`：工作区内容区
    pub fn resize_group(&mut self, group: usize, dx: f32, dy: f32, edges: Edges, area: Rect) {
        let rect = self.rect_of(group, area);
        if !rect.is_positive() {
            return;
        }
        let min = self.group_min(group);
        let min_w = min.x.min(area.width());
        let min_h = min.y.min(area.height());
        let mut left = rect.left();
        let mut right = rect.right();
        let mut top = rect.top();
        let mut bottom = rect.bottom();
        if edges.left {
            left = (left + dx).clamp(area.left(), (right - min_w).max(area.left()));
        }
        if edges.right {
            right = (right + dx).clamp((left + min_w).min(area.right()), area.right());
        }
        if edges.top {
            top = (top + dy).clamp(area.top(), (bottom - min_h).max(area.top()));
        }
        if edges.bottom {
            bottom = (bottom + dy).clamp((top + min_h).min(area.bottom()), area.bottom());
        }
        let resized = Rect::from_min_max(Pos2::new(left, top), Pos2::new(right, bottom));
        self.store(group, resized, area);
    }

    /// 查找某个视图所在的面板组
    ///
    /// # 参数
    /// - `view`：面板视图
    ///
    /// # 返回值
    /// 面板组下标，不存在时返回 None
    pub fn group_of(&self, view: PanelId) -> Option<usize> {
        self.groups
            .iter()
            .position(|entry| entry.tabs.contains(&view))
    }

    /// 计算面板组当前可显示的标签页
    ///
    /// # 参数
    /// - `group`：面板组下标
    /// - `visible`：视图是否可用
    ///
    /// # 返回值
    /// 可用时优先返回原活动标签，否则返回第一个可用标签
    pub fn effective_active(
        &self,
        group: usize,
        visible: &dyn Fn(PanelId) -> bool,
    ) -> Option<PanelId> {
        let entry = self.groups.get(group)?;
        if visible(entry.active) && entry.tabs.contains(&entry.active) {
            return Some(entry.active);
        }
        entry.tabs.iter().copied().find(|view| visible(*view))
    }

    /// 从布局中移除一个面板组并修正叠放顺序与下标
    ///
    /// # 参数
    /// - `group`：要移除的面板组下标
    fn remove_group(&mut self, group: usize) {
        if group >= self.groups.len() {
            return;
        }
        self.groups.remove(group);
        let mut order = Vec::with_capacity(self.order.len());
        for item in self.order.iter().copied() {
            if item < group {
                order.push(item);
            } else if item > group {
                order.push(item - 1);
            }
        }
        self.order = order;
    }

    /// 把一个视图并入目标面板组，来源组为空时移除并扩展目标组
    ///
    /// # 参数
    /// - `view`：被拖动的视图
    /// - `target`：目标面板组下标
    /// - `area`：工作区内容区
    /// - `origin`：拖起时的面板矩形，整组拖动时用于扩展目标面板
    ///
    /// # 返回值
    /// 成功并入时返回 true
    pub fn move_view_into(
        &mut self,
        view: PanelId,
        target: usize,
        area: Rect,
        origin: Option<Rect>,
    ) -> bool {
        let Some(from) = self.group_of(view) else {
            return false;
        };
        if from == target || target >= self.groups.len() {
            return false;
        }
        let source_rect = self.rect_of(from, area);
        let mut target_index = target;
        let emptied = {
            let Some(source) = self.groups.get_mut(from) else {
                return false;
            };
            source.tabs.retain(|item| *item != view);
            if !source.tabs.is_empty() && source.active == view {
                source.active = source.tabs.last().copied().unwrap_or(view);
            }
            source.tabs.is_empty()
        };
        if emptied {
            self.remove_group(from);
            if from < target {
                target_index -= 1;
            }
        }
        let Some(target_group) = self.groups.get_mut(target_index) else {
            return false;
        };
        if !target_group.tabs.contains(&view) {
            target_group.tabs.push(view);
        }
        target_group.active = view;
        self.raise_group(target_index);
        if emptied {
            let source = origin.unwrap_or(source_rect);
            let target_rect = self.rect_of(target_index, area);
            if panels_adjacent(source, target_rect) {
                self.store(target_index, source.union(target_rect), area);
            }
        }
        true
    }

    /// 把视图从多标签面板组中拆出，在指针位置生成新的独立面板组
    ///
    /// # 参数
    /// - `view`：被拖动的视图
    /// - `area`：工作区内容区
    /// - `drop`：松开鼠标时的指针位置
    ///
    /// # 返回值
    /// 成功拆出时返回 true
    pub fn detach_view(&mut self, view: PanelId, area: Rect, drop: Pos2) -> bool {
        let Some(from) = self.group_of(view) else {
            return false;
        };
        if self.groups[from].tabs.len() <= 1 {
            return false;
        }
        self.groups[from].tabs.retain(|item| *item != view);
        if self.groups[from].active == view {
            self.groups[from].active = self
                .groups[from]
                .tabs
                .last()
                .copied()
                .unwrap_or(PanelId::Graph);
        }
        let width = match view {
            PanelId::Sidebar => 0.24,
            PanelId::Graph => 0.48,
            PanelId::Details => 0.38,
        };
        let aw = area.width().max(1.0);
        let center = (drop.x - area.left()) / aw;
        let x = (center - width / 2.0).clamp(0.0, (1.0 - width).max(0.0));
        self.groups.push(PanelGroup {
            rect: PanelRect {
                x,
                y: 0.0,
                w: width,
                h: 1.0,
            },
            tabs: vec![view],
            active: view,
        });
        let index = self.groups.len() - 1;
        self.order.push(index);
        true
    }

    /// 把单个面板组恢复为默认位置与尺寸，其余面板不变
    ///
    /// # 参数
    /// - `group`：面板组下标
    /// - `area`：工作区内容区
    pub fn reset_group(&mut self, group: usize, area: Rect) {
        let defaults = PanelLayout::default_for(area);
        let Some(first) = self
            .groups
            .get(group)
            .and_then(|entry| entry.tabs.first().copied())
        else {
            return;
        };
        let default_rect = match first {
            PanelId::Sidebar => defaults.groups[0].rect,
            PanelId::Graph => defaults.groups[1].rect,
            PanelId::Details => defaults.groups[2].rect,
        };
        if let Some(entry) = self.groups.get_mut(group) {
            entry.rect = default_rect;
        }
    }

    /// 根据松开时的指针位置决定标签页的落点
    ///
    /// # 参数
    /// - `view`：正在拖动的视图
    /// - `area`：工作区内容区
    /// - `pointer`：松开鼠标时的指针位置
    /// - `visible`：视图是否可用
    ///
    /// # 返回值
    /// 并入其它面板、拆分独立面板或保持不动
    pub fn drop_action(
        &self,
        view: PanelId,
        area: Rect,
        pointer: Pos2,
        visible: &dyn Fn(PanelId) -> bool,
    ) -> DropAction {
        let Some(source) = self.group_of(view) else {
            return DropAction::Cancel;
        };
        // 多标签面板才允许把标签抽出来，单标签面板移动它没有意义
        let extractable = self.groups[source].tabs.len() > 1;
        // 自上而下查找指针命中的可见面板组
        let hit = self.order.iter().rev().copied().find(|group| {
            self.rect_of(*group, area).contains(pointer)
                && self.effective_active(*group, visible).is_some()
        });
        match hit {
            Some(group) if group != source => DropAction::Merge(group),
            // 在自身标题栏以下松开，视为把标签从该面板抽出
            Some(group) if extractable => {
                let rect = self.rect_of(group, area);
                if pointer.y > rect.top() + HEADER_H + EDGE {
                    DropAction::Detach
                } else {
                    DropAction::Cancel
                }
            }
            Some(_) => DropAction::Cancel,
            None if extractable => DropAction::Detach,
            None => DropAction::Cancel,
        }
    }
}

/// 绘制面板阴影、背景与标题栏底色
///
/// # 参数
/// - `painter`：绘制器
/// - `rect`：面板矩形
/// - `fill`：内容区背景色
/// - `is_top`：是否为当前置顶面板
fn paint_card(painter: &Painter, rect: Rect, fill: Color32, is_top: bool) {
    let radius = CornerRadius::same(PANEL_RADIUS);
    painter.rect_filled(
        rect.translate(Vec2::new(0.0, 2.0)).expand(1.0),
        CornerRadius::same(PANEL_RADIUS + 1),
        Color32::from_black_alpha(72),
    );
    painter.rect_filled(rect, radius, fill);
    let header = Rect::from_min_size(rect.min, Vec2::new(rect.width(), HEADER_H));
    painter.rect_filled(
        header,
        CornerRadius {
            nw: PANEL_RADIUS,
            ne: PANEL_RADIUS,
            sw: 0,
            se: 0,
        },
        theme::BG_CARD,
    );
    // 标题栏左侧的拖动标记：两列三行小圆点
    let dot = if is_top {
        theme::FG_SECONDARY
    } else {
        theme::FG_MUTED
    };
    let cx = rect.left() + 11.0;
    let cy = header.center().y;
    for row in -1..=1 {
        for col in 0..=1 {
            let pos = Pos2::new(cx + col as f32 * 4.0, cy + row as f32 * 4.0);
            painter.circle_filled(pos, 1.1, dot);
        }
    }
}

/// 绘制一个标签页
///
/// # 参数
/// - `painter`：绘制器
/// - `rect`：标签页矩形
/// - `title`：标签文字
/// - `active`：是否为当前标签
/// - `hovered`：指针是否悬停
fn paint_tab(painter: &Painter, rect: Rect, title: &str, active: bool, hovered: bool) {
    let radius = CornerRadius {
        nw: 5,
        ne: 5,
        sw: 0,
        se: 0,
    };
    let fill = if active {
        theme::BG_ROOT
    } else if hovered {
        theme::BG_HOVER
    } else {
        Color32::TRANSPARENT
    };
    painter.rect_filled(rect, radius, fill);
    if active {
        painter.line_segment(
            [
                Pos2::new(rect.left() + 6.0, rect.bottom() - 2.0),
                Pos2::new(rect.right() - 6.0, rect.bottom() - 2.0),
            ],
            Stroke::new(2.0, theme::ACCENT),
        );
    }
    painter.text(
        Pos2::new(rect.left() + 9.0, rect.center().y),
        Align2::LEFT_CENTER,
        title,
        FontId::new(12.0, egui::FontFamily::Proportional),
        if active {
            Color32::WHITE
        } else {
            theme::FG_SECONDARY
        },
    );
}

/// 在内容之上绘制标题栏分隔线、面板边框与右下角缩放标记
///
/// # 参数
/// - `painter`：绘制器
/// - `rect`：面板矩形
/// - `is_top`：是否为当前置顶面板
fn paint_overlay(painter: &Painter, rect: Rect, is_top: bool) {
    let header_bottom = rect.top() + HEADER_H;
    painter.line_segment(
        [
            Pos2::new(rect.left() + 1.0, header_bottom),
            Pos2::new(rect.right() - 1.0, header_bottom),
        ],
        Stroke::new(1.0, theme::BORDER_SOFT),
    );
    let border = if is_top {
        theme::BORDER
    } else {
        theme::BORDER_SOFT
    };
    painter.rect_stroke(
        rect,
        CornerRadius::same(PANEL_RADIUS),
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    let corner = Pos2::new(rect.right() - 3.0, rect.bottom() - 3.0);
    for step in 1..=3 {
        let offset = step as f32 * 3.0;
        painter.line_segment(
            [
                Pos2::new(corner.x - offset, corner.y),
                Pos2::new(corner.x, corner.y - offset),
            ],
            Stroke::new(1.0, theme::FG_MUTED),
        );
    }
}

/// 拖动标签页时绘制目标面板高亮与跟随指针的提示
///
/// # 参数
/// - `ui`：工作区内容区界面
/// - `layout`：面板布局
/// - `area`：工作区内容区矩形
/// - `view`：正在拖动的视图
/// - `pointer`：当前指针位置
/// - `target`：指针下方的目标面板组
/// - `detachable`：来源面板组还有其它标签页，可拆分为独立面板
pub fn paint_drag_preview(
    ui: &Ui,
    layout: &PanelLayout,
    area: Rect,
    view: PanelId,
    pointer: Pos2,
    target: Option<usize>,
    detachable: bool,
) {
    let painter = ui.painter();
    if let Some(group) = target {
        let rect = layout.rect_of(group, area);
        let accent = theme::ACCENT;
        painter.rect_filled(
            rect,
            CornerRadius::same(PANEL_RADIUS),
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 22),
        );
        painter.rect_stroke(
            rect,
            CornerRadius::same(PANEL_RADIUS),
            Stroke::new(2.0, theme::ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    let title = view.title();
    let hint = if target.is_some() {
        "松开并设为标签页"
    } else if detachable {
        "松开为独立面板"
    } else {
        "松开取消拖动"
    };
    let title_galley =
        painter.layout_no_wrap(title.to_owned(), FontId::new(12.5, egui::FontFamily::Proportional), Color32::WHITE);
    let hint_galley = painter.layout_no_wrap(
        hint.to_owned(),
        FontId::new(10.5, egui::FontFamily::Proportional),
        theme::FG_SECONDARY,
    );
    let width = title_galley.size().x.max(hint_galley.size().x) + 20.0;
    let height = title_galley.size().y + hint_galley.size().y + 12.0;
    let mut min = pointer + Vec2::new(16.0, 16.0);
    min.x = min.x.min((area.right() - width - 6.0).max(area.left() + 6.0));
    min.y = min.y.min((area.bottom() - height - 6.0).max(area.top() + 6.0));
    let card = Rect::from_min_size(min, Vec2::new(width, height));
    painter.rect_filled(card, CornerRadius::same(6), theme::BG_CARD);
    painter.rect_stroke(
        card,
        CornerRadius::same(6),
        Stroke::new(1.0, theme::ACCENT),
        egui::StrokeKind::Inside,
    );
    painter.text(
        Pos2::new(card.left() + 10.0, card.top() + 6.0),
        Align2::LEFT_TOP,
        title,
        FontId::new(12.5, egui::FontFamily::Proportional),
        Color32::WHITE,
    );
    painter.text(
        Pos2::new(card.left() + 10.0, card.top() + 6.0 + title_galley.size().y + 2.0),
        Align2::LEFT_TOP,
        hint,
        FontId::new(10.5, egui::FontFamily::Proportional),
        theme::FG_SECONDARY,
    );
}

/// 注册标题栏拖动、边缘缩放与双击还原交互
///
/// # 参数
/// - `ui`：工作区内容区界面
/// - `layout`：面板布局
/// - `area`：工作区内容区矩形
/// - `group`：面板组下标
/// - `rect`：面板本帧矩形
///
/// # 返回值
/// 本帧布局是否发生移动、缩放或置顶
fn register_handles(
    ui: &mut Ui,
    layout: &mut PanelLayout,
    area: Rect,
    group: usize,
    rect: Rect,
) -> bool {
    let mut changed = false;
    let header = Rect::from_min_size(rect.min, Vec2::new(rect.width(), HEADER_H));
    let header_resp = ui.interact(
        header,
        ui.id().with(("ggs_group_header", group)),
        Sense::click_and_drag(),
    );
    if header_resp.dragged() {
        let delta = header_resp.drag_delta();
        if delta != Vec2::ZERO {
            layout.move_group(group, delta, area);
            changed = true;
        }
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if header_resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::Grab);
    }
    if header_resp.double_clicked() {
        layout.reset_group(group, area);
        changed = true;
    }
    let _ = header_resp.on_hover_text("拖动标题栏移动面板；双击还原默认位置");

    let (left, right, top, bottom) = (rect.left(), rect.right(), rect.top(), rect.bottom());
    let strips = [
        (
            Handle::Left,
            Rect::from_min_max(
                Pos2::new(left, top + HEADER_H),
                Pos2::new(left + EDGE, bottom),
            ),
            CursorIcon::ResizeWest,
        ),
        (
            Handle::Right,
            Rect::from_min_max(Pos2::new(right - EDGE, top + HEADER_H), Pos2::new(right, bottom)),
            CursorIcon::ResizeEast,
        ),
        (
            Handle::Top,
            Rect::from_min_max(Pos2::new(left, top), Pos2::new(right, top + EDGE)),
            CursorIcon::ResizeNorth,
        ),
        (
            Handle::Bottom,
            Rect::from_min_max(Pos2::new(left, bottom - EDGE), Pos2::new(right, bottom)),
            CursorIcon::ResizeSouth,
        ),
        (
            Handle::Corner,
            Rect::from_min_max(
                Pos2::new(right - CORNER, bottom - CORNER),
                Pos2::new(right, bottom),
            ),
            CursorIcon::ResizeSouthEast,
        ),
    ];
    for (handle, strip, cursor) in strips {
        let resp = ui.interact(
            strip,
            ui.id().with(("ggs_group_handle", group, handle.index())),
            Sense::drag(),
        );
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(cursor);
        }
        if resp.dragged() {
            let delta = resp.drag_delta();
            if delta == Vec2::ZERO {
                continue;
            }
            let edges = Edges {
                left: handle == Handle::Left,
                right: matches!(handle, Handle::Right | Handle::Corner),
                top: handle == Handle::Top,
                bottom: matches!(handle, Handle::Bottom | Handle::Corner),
            };
            layout.resize_group(group, delta.x, delta.y, edges, area);
            changed = true;
        }
    }
    changed
}

/// 绘制一个面板组并处理拖动、标签切换与缩放
///
/// # 参数
/// - `ui`：工作区内容区界面
/// - `layout`：面板布局
/// - `area`：工作区内容区矩形
/// - `group`：面板组下标
/// - `visible`：视图是否可用
/// - `drag`：当前正在拖动的标签页
/// - `content`：按视图绘制内容区的闭包
///
/// # 返回值
/// 本帧布局是否发生移动、缩放、置顶或活动标签变化
pub fn show_group<F>(
    ui: &mut Ui,
    layout: &mut PanelLayout,
    area: Rect,
    group: usize,
    visible: &dyn Fn(PanelId) -> bool,
    drag: &mut Option<TabDrag>,
    content: F,
) -> bool
where
    F: FnOnce(&mut Ui, PanelId),
{
    let rect = layout.rect_of(group, area);
    if rect.width() < 48.0 || rect.height() < HEADER_H + 12.0 {
        return false;
    }
    let Some(active) = layout.effective_active(group, visible) else {
        return false;
    };
    let tabs = layout.groups[group].tabs.clone();
    let is_top = layout.order.last() == Some(&group);
    let mut changed = false;
    // 在面板任意位置按下即置顶，重叠时可切换前后层次
    if ui.input(|i| i.pointer.primary_pressed()) {
        if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
            if rect.contains(pos) && layout.raise_group(group) {
                changed = true;
            }
        }
    }
    paint_card(ui.painter(), rect, active.fill(), is_top);
    // 面板背景先注册占位交互，挡住下层重叠面板的点击与拖动，本面板内容随后注册仍可正常响应
    let _ = ui.interact(
        rect,
        ui.id().with(("ggs_group_body", group)),
        Sense::click_and_drag(),
    );
    let inset = active.content_inset();
    let content_rect = Rect::from_min_max(
        Pos2::new(rect.left() + inset, rect.top() + HEADER_H + inset),
        Pos2::new(rect.right() - inset, rect.bottom() - inset),
    );
    if content_rect.width() > 8.0 && content_rect.height() > 8.0 {
        let clip = content_rect.intersect(ui.clip_rect());
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(content_rect)
                .layout(Layout::top_down(Align::Min)),
            |ui| {
                ui.set_clip_rect(clip);
                content(ui, active);
            },
        );
    }

    // 标题栏与缩放手柄先注册，标签页最后注册以获得点击优先级
    changed |= register_handles(ui, layout, area, group, rect);

    let painter = ui.painter().clone();
    let mut tab_start = rect.left() + 22.0;
    for tab in tabs.iter().copied().filter(|tab| visible(*tab)) {
        let title = tab.title();
        let galley = painter.layout_no_wrap(
            title.to_owned(),
            FontId::new(12.0, egui::FontFamily::Proportional),
            Color32::WHITE,
        );
        let width = (galley.size().x + 18.0).max(44.0);
        if tab_start + width > rect.right() - 4.0 {
            break;
        }
        let tab_rect = Rect::from_min_size(
            Pos2::new(tab_start, rect.top() + (HEADER_H - TAB_H) * 0.5),
            Vec2::new(width, TAB_H),
        );
        let resp = ui.interact(
            tab_rect,
            ui.id().with(("ggs_group_tab", tab.index())),
            Sense::click_and_drag(),
        );
        let hovered = resp.hovered();
        let is_active = tab == active;
        if resp.clicked() {
            layout.groups[group].active = tab;
            changed = true;
        }
        if resp.drag_started() {
            layout.groups[group].active = tab;
            *drag = Some(TabDrag {
                view: tab,
                origin: rect,
            });
            changed = true;
        }
        if resp.dragged() {
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        } else if hovered {
            ui.ctx().set_cursor_icon(CursorIcon::Grab);
        }
        paint_tab(&painter, tab_rect, title, is_active, hovered);
        let hint = if tabs.len() > 1 {
            "拖动标签到其它面板可合并为标签页，拖到空白处拆分为独立面板"
        } else {
            "拖动标签到其它面板可合并为标签页"
        };
        let _ = resp.on_hover_text(hint);
        tab_start += width + 2.0;
    }
    paint_overlay(&painter, rect, is_top);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造测试用内容区
    fn area() -> Rect {
        Rect::from_min_size(Pos2::new(0.0, 40.0), Vec2::new(1200.0, 800.0))
    }

    #[test]
    fn default_layout_tiles_three_groups_without_gaps() {
        let area = area();
        let layout = PanelLayout::default_for(area);
        assert_eq!(layout.groups.len(), 3);
        let side = layout.rect_of(0, area);
        let graph = layout.rect_of(1, area);
        let details = layout.rect_of(2, area);
        assert!((side.left() - area.left()).abs() < 0.5);
        assert!((side.right() - graph.left()).abs() < 0.5);
        assert!((graph.right() - details.left()).abs() < 0.5);
        assert!((details.right() - area.right()).abs() < 0.5);
        assert_eq!(layout.group_of(PanelId::Graph), Some(1));
    }

    #[test]
    fn move_and_raise_groups_clamp_inside_area() {
        let area = area();
        let mut layout = PanelLayout::default_for(area);
        assert!(layout.raise_group(0));
        assert_eq!(layout.order.last(), Some(&0));
        assert!(!layout.raise_group(0));
        layout.move_group(0, Vec2::new(-400.0, -200.0), area);
        let rect = layout.rect_of(0, area);
        assert!((rect.left() - (area.left() - rect.width() + 120.0)).abs() < 0.5);
        assert!((rect.top() - area.top()).abs() < 0.5);
        layout.move_group(1, Vec2::new(0.0, 140.0), area);
        let graph = layout.rect_of(1, area);
        assert!((graph.top() - area.top() - 140.0).abs() < 1.0);
        assert!(graph.bottom() > area.bottom());
    }

    #[test]
    fn resize_corner_keeps_minimum_size() {
        let area = area();
        let mut layout = PanelLayout::default_for(area);
        let edges = Edges {
            left: false,
            right: true,
            top: false,
            bottom: true,
        };
        layout.resize_group(1, -1000.0, -1000.0, edges, area);
        let rect = layout.rect_of(1, area);
        assert!(rect.width() >= 260.0 - 0.5);
        assert!(rect.height() >= 160.0 - 0.5);
        let before = layout.rect_of(0, area);
        layout.resize_group(
            0,
            40.0,
            0.0,
            Edges {
                right: true,
                ..Default::default()
            },
            area,
        );
        let after = layout.rect_of(0, area);
        assert!((after.width() - before.width() - 40.0).abs() < 0.5);
    }

    #[test]
    fn dragging_view_into_other_group_merges_tabs_and_expands_target() {
        let area = area();
        let mut layout = PanelLayout::default_for(area);
        let sidebar = layout.rect_of(0, area);
        let graph = layout.rect_of(1, area);
        assert!(layout.move_view_into(PanelId::Sidebar, 1, area, Some(sidebar)));
        assert_eq!(layout.groups.len(), 2);
        assert_eq!(layout.group_of(PanelId::Sidebar), layout.group_of(PanelId::Graph));
        let merged = layout.rect_of(layout.group_of(PanelId::Graph).unwrap(), area);
        assert!((merged.left() - sidebar.left()).abs() < 0.5);
        assert!((merged.right() - graph.right()).abs() < 0.5);
        let group = layout.group_of(PanelId::Graph).unwrap();
        assert_eq!(layout.groups[group].active, PanelId::Sidebar);
        assert!(layout.groups[group].tabs.contains(&PanelId::Sidebar));
    }

    #[test]
    fn dragging_tab_out_creates_new_independent_group() {
        let area = area();
        let mut layout = PanelLayout::default_for(area);
        let sidebar = layout.rect_of(0, area);
        assert!(layout.move_view_into(PanelId::Sidebar, 1, area, Some(sidebar)));
        let group = layout.group_of(PanelId::Graph).unwrap();
        assert!(layout.detach_view(PanelId::Sidebar, area, Pos2::new(300.0, 300.0)));
        assert_eq!(layout.groups.len(), 3);
        let detached = layout.group_of(PanelId::Sidebar).unwrap();
        let rect = layout.rect_of(detached, area);
        assert!(rect.contains(Pos2::new(300.0, 300.0)));
        assert!(!layout.groups[group].tabs.contains(&PanelId::Sidebar));
    }

    #[test]
    fn reset_group_only_restores_target_group() {
        let area = area();
        let mut layout = PanelLayout::default_for(area);
        let original = layout.rect_of(2, area);
        layout.move_group(1, Vec2::new(120.0, 60.0), area);
        layout.reset_group(1, area);
        let graph = layout.rect_of(1, area);
        assert!((graph.left() - layout.rect_of(0, area).right()).abs() < 0.5);
        layout.move_group(2, Vec2::new(-80.0, 0.0), area);
        layout.reset_group(1, area);
        let moved = layout.rect_of(2, area);
        assert!((moved.left() - original.left() + 80.0).abs() < 0.5);
        layout.reset_group(2, area);
        assert!((layout.rect_of(2, area).left() - original.left()).abs() < 0.5);
    }

    #[test]
    fn drop_on_other_group_merges_and_drop_on_self_cancels() {
        let area = area();
        let layout = PanelLayout::default_for(area);
        let visible = |_view: PanelId| true;
        let graph = layout.rect_of(1, area);
        let details = layout.rect_of(2, area);
        assert_eq!(
            layout.drop_action(PanelId::Sidebar, area, graph.center(), &visible),
            DropAction::Merge(1)
        );
        assert_eq!(
            layout.drop_action(PanelId::Sidebar, area, details.center(), &visible),
            DropAction::Merge(2)
        );
        let sidebar = layout.rect_of(0, area);
        assert_eq!(
            layout.drop_action(PanelId::Sidebar, area, sidebar.center(), &visible),
            DropAction::Cancel
        );
        assert_eq!(
            layout.drop_action(PanelId::Sidebar, area, Pos2::new(-500.0, 900.0), &visible),
            DropAction::Cancel
        );
    }

    #[test]
    fn drop_outside_detaches_only_multi_tab_group() {
        let area = area();
        let visible = |_view: PanelId| true;
        let mut layout = PanelLayout::default_for(area);
        let sidebar = layout.rect_of(0, area);
        assert!(layout.move_view_into(PanelId::Sidebar, 1, area, Some(sidebar)));
        let group = layout.group_of(PanelId::Graph).unwrap();
        let merged = layout.rect_of(group, area);
        // 在自身标题栏松开视为放弃，在内容区松开则抽出为独立面板
        let header = Pos2::new(merged.center().x, merged.top() + HEADER_H * 0.5);
        assert_eq!(
            layout.drop_action(PanelId::Sidebar, area, header, &visible),
            DropAction::Cancel
        );
        assert_eq!(
            layout.drop_action(PanelId::Sidebar, area, merged.center(), &visible),
            DropAction::Detach
        );
        let outside = Pos2::new(area.left() - 40.0, area.bottom() + 40.0);
        assert_eq!(
            layout.drop_action(PanelId::Sidebar, area, outside, &visible),
            DropAction::Detach
        );
    }
}
