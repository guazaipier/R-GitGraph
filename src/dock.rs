//! 工作区停靠布局：分割树 + 标签组
//!
//! 面板按分割树排布，节点之间的分隔条由两侧共享，拖动分隔条时两侧同时改变尺寸
//! 叶子节点是标签组，标签可以在组之间拖动合并，拖到组边缘则拆分成新的标签组

use egui::{
    Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Layout, Painter, Pos2, Rect, Sense,
    Stroke, Ui, Vec2,
};
use crate::theme;

/// 面板标题栏高度
pub const HEADER_H: f32 = 26.0;
/// 标签页高度
const TAB_H: f32 = 22.0;
/// 相邻面板之间的缝隙宽度
const GAP: f32 = 5.0;
/// 分隔条命中的额外宽度
const GRAB: f32 = 3.0;
/// 边缘停靠判定带占面板尺寸的比例
const EDGE_RATIO: f32 = 0.28;
/// 边缘停靠判定带的最小像素宽度
const EDGE_MIN: f32 = 46.0;

/// 工作区内的可停靠面板视图
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PanelId {
    /// 左侧仓库与分支面板
    Sidebar,
    /// 仓库文件树目录面板
    Files,
    /// 中间提交图面板
    Graph,
    /// 右侧更改与详情面板
    Details,
    /// 文件内容查看与编辑面板，与更改默认同组并排
    FileView,
    /// Git 历史命令查看面板，默认停靠在提交图下方
    CmdLog,
}

impl PanelId {
    /// 标签与标题栏文字
    ///
    /// # 返回值
    /// 面板名称
    pub fn title(self) -> &'static str {
        match self {
            PanelId::Sidebar => "仓库",
            PanelId::Files => "文件",
            PanelId::Graph => "提交图",
            PanelId::Details => "更改",
            PanelId::FileView => "查看",
            PanelId::CmdLog => "命令",
        }
    }

    /// 面板内容区背景色
    ///
    /// # 返回值
    /// 与各面板原有配色一致的主题色
    pub fn fill(self) -> Color32 {
        match self {
            PanelId::Sidebar | PanelId::Files => theme::bg_panel_alt(),
            PanelId::Graph | PanelId::Details | PanelId::FileView | PanelId::CmdLog => {
                theme::bg_panel()
            }
        }
    }

    /// 面板最小像素尺寸
    ///
    /// # 返回值
    /// 宽高最小值
    fn min_size(self) -> Vec2 {
        match self {
            PanelId::Sidebar => Vec2::new(170.0, 140.0),
            PanelId::Files => Vec2::new(180.0, 160.0),
            PanelId::Graph => Vec2::new(260.0, 160.0),
            PanelId::Details | PanelId::FileView => Vec2::new(300.0, 160.0),
            PanelId::CmdLog => Vec2::new(360.0, 140.0),
        }
    }

    /// 内容区四边内边距
    ///
    /// # 返回值
    /// 左、上、右、下统一使用该内边距
    fn content_inset(self) -> f32 {
        match self {
            PanelId::Sidebar | PanelId::Files => 8.0,
            _ => 0.0,
        }
    }
}

/// 分割方向
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SplitAxis {
    /// 左右并排
    Horizontal,
    /// 上下排列
    Vertical,
}

/// 停靠到面板的哪一侧
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockSide {
    /// 左侧
    Left,
    /// 右侧
    Right,
    /// 上方
    Top,
    /// 下方
    Bottom,
}

impl DockSide {
    /// 方位名称
    ///
    /// # 返回值
    /// 方位名称
    pub fn label(self) -> &'static str {
        match self {
            DockSide::Left => "左侧",
            DockSide::Right => "右侧",
            DockSide::Top => "上方",
            DockSide::Bottom => "下方",
        }
    }
}

/// 标签组：同一区域内以标签页切换的若干面板
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DockGroup {
    /// 标签页顺序
    pub tabs: Vec<PanelId>,
    /// 当前显示的标签页
    pub active: PanelId,
}

impl DockGroup {
    /// 构造只含一个标签的组
    ///
    /// # 参数
    /// - `view`：标签页对应的面板
    ///
    /// # 返回值
    /// 单标签标签组
    fn single(view: PanelId) -> DockGroup {
        DockGroup {
            tabs: vec![view],
            active: view,
        }
    }
}

/// 停靠树的节点
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum DockNode {
    /// 叶子节点：一个标签组
    Group(DockGroup),
    /// 分支节点：两个子节点之间共享一条分隔条
    Split {
        /// 分割方向
        axis: SplitAxis,
        /// 第一个子节点占据的比例
        ratio: f32,
        /// 第一个子节点
        first: Box<DockNode>,
        /// 第二个子节点
        second: Box<DockNode>,
    },
}

/// 停靠布局：分割树的根
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DockLayout {
    /// 树根节点
    pub root: DockNode,
}

impl DockLayout {
    /// 按内容区生成默认布局：左侧「仓库 / 文件」并排标签，右侧为提交图以及「更改 / 查看」标签组
    ///
    /// # 参数
    /// - `area`：工作区内容区
    ///
    /// # 返回值
    /// 默认停靠布局
    pub fn default_for(area: Rect) -> DockLayout {
        let width = area.width().max(1.0);
        let outer_usable = (width - GAP * 2.0).max(1.0);
        let side = 240.0_f32.min(outer_usable * 0.3);
        let rest_usable = (outer_usable - side).max(1.0);
        let detail = 440.0_f32.min(rest_usable * 0.48);
        let graph = (rest_usable - detail).max(1.0);
        DockLayout {
            root: DockNode::Split {
                axis: SplitAxis::Horizontal,
                ratio: (side / (width - GAP).max(1.0)).clamp(0.05, 0.6),
                first: Box::new(DockNode::Group(DockGroup {
                    tabs: vec![PanelId::Sidebar, PanelId::Files],
                    active: PanelId::Files,
                })),
                second: Box::new(DockNode::Split {
                    axis: SplitAxis::Horizontal,
                    ratio: (graph / (rest_usable + GAP).max(1.0)).clamp(0.05, 0.95),
                    first: Box::new(DockNode::Group(DockGroup::single(PanelId::Graph))),
                    second: Box::new(DockNode::Group(DockGroup {
                        tabs: vec![PanelId::Details, PanelId::FileView],
                        active: PanelId::Details,
                    })),
                }),
            },
        }
    }

    /// 确保指定面板存在于停靠树中，缺失时并入参考面板所在标签组且不抢占当前激活标签
    ///
    /// # 参数
    /// - `view`：要补入的面板
    /// - `anchor`：参考面板，补入的标签紧挨在它后面
    ///
    /// # 返回值
    /// 本次发生了补入返回 true，原本已存在返回 false
    pub fn ensure_view(&mut self, view: PanelId, anchor: PanelId) -> bool {
        if view == anchor || group_path(&self.root, view).is_some() {
            return false;
        }
        self.insert_view_after(view, anchor, false)
    }

    /// 确保指定面板存在于停靠树中，缺失时在参考面板下方纵向拆分出新标签组
    ///
    /// # 参数
    /// - `view`：要补入的面板
    /// - `anchor`：参考面板，找不到时回退到第一个标签组
    ///
    /// # 返回值
    /// 本次发生了补入返回 true，原本已存在返回 false
    pub fn ensure_docked_below(&mut self, view: PanelId, anchor: PanelId) -> bool {
        if view == anchor || group_path(&self.root, view).is_some() {
            return false;
        }
        let target = if group_path(&self.root, anchor).is_some() {
            anchor
        } else if let Some(first) = first_tab(&self.root) {
            first
        } else {
            self.root = DockNode::Group(DockGroup::single(view));
            return true;
        };
        let Some(path) = group_path(&self.root, target) else {
            return false;
        };
        let Some(existing) = node_at(&self.root, &path).cloned() else {
            return false;
        };
        let DockNode::Group(group) = existing else {
            return false;
        };
        let mut split = split_node(group, view, DockSide::Bottom);
        if let DockNode::Split { ratio, .. } = &mut split {
            *ratio = 0.68;
        }
        replace_node_at(&mut self.root, &path, split)
    }

    /// 激活指定面板所在的标签组并把它切为当前标签
    ///
    /// # 参数
    /// - `view`：要激活的面板
    ///
    /// # 返回值
    /// 找到面板且原先未激活返回 true，未变化或未找到返回 false
    pub fn activate_view(&mut self, view: PanelId) -> bool {
        let Some(path) = group_path(&self.root, view) else {
            return false;
        };
        let Some(DockNode::Group(group)) = node_at_mut(&mut self.root, &path) else {
            return false;
        };
        if group.active == view {
            return false;
        }
        group.active = view;
        true
    }

    /// 把尚不在树中的面板插入到参考标签之后
    ///
    /// # 参数
    /// - `view`：要插入的面板
    /// - `anchor`：参考面板
    /// - `activate`：是否把新标签设为所在组的当前标签
    ///
    /// # 返回值
    /// 插入成功返回 true
    fn insert_view_after(&mut self, view: PanelId, anchor: PanelId, activate: bool) -> bool {
        let rep = if group_path(&self.root, anchor).is_some() {
            anchor
        } else if let Some(first) = first_tab(&self.root) {
            first
        } else {
            self.root = DockNode::Group(DockGroup::single(view));
            return true;
        };
        let Some(path) = group_path(&self.root, rep) else {
            return false;
        };
        let Some(DockNode::Group(group)) = node_at_mut(&mut self.root, &path) else {
            return false;
        };
        let pos = group
            .tabs
            .iter()
            .position(|item| *item == rep)
            .map(|index| index + 1)
            .unwrap_or(group.tabs.len());
        group.tabs.insert(pos, view);
        if activate {
            group.active = view;
        }
        true
    }

    /// 停靠树中是否包含指定面板
    ///
    /// # 参数
    /// - `view`：目标面板
    ///
    /// # 返回值
    /// 找到所属标签组时返回 true
    #[cfg(test)]
    pub fn contains(&self, view: PanelId) -> bool {
        group_path(&self.root, view).is_some()
    }

    /// 查找包含指定面板的标签组
    ///
    /// # 参数
    /// - `view`：目标面板
    ///
    /// # 返回值
    /// 所属标签组引用，不在树中时为 None
    #[cfg(test)]
    pub fn group_of(&self, view: PanelId) -> Option<&DockGroup> {
        let path = group_path(&self.root, view)?;
        match node_at(&self.root, &path) {
            Some(DockNode::Group(group)) => Some(group),
            _ => None,
        }
    }

    /// 测试辅助：从停靠树中摘除一个面板
    ///
    /// # 参数
    /// - `view`：要摘除的面板
    ///
    /// # 返回值
    /// 摘除成功返回 true
    #[cfg(test)]
    pub(crate) fn detach_panel(&mut self, view: PanelId) -> bool {
        detach_view(self, view)
    }
}

/// 正在拖动的标签页
#[derive(Clone, Copy, Debug)]
pub struct TabDrag {
    /// 被拖动的面板
    pub view: PanelId,
}

/// 一个标签组的布局结果
#[derive(Clone, Debug)]
pub struct GroupBox {
    /// 标签组在树中的路径
    pub path: Vec<usize>,
    /// 标签组占据的矩形
    pub rect: Rect,
    /// 组内标签顺序
    pub tabs: Vec<PanelId>,
    /// 当前显示的标签
    pub active: PanelId,
}

/// 一条分隔条的布局结果
#[derive(Clone, Debug)]
pub struct SplitterBox {
    /// 分隔条所属分割节点在树中的路径
    pub path: Vec<usize>,
    /// 分隔条命中区域
    pub rect: Rect,
    /// 分隔条所在的缝隙矩形，两侧面板各占一半
    pub gap: Rect,
    /// 被分割区域的整体矩形
    pub extent: Rect,
    /// 分割方向
    pub axis: SplitAxis,
}

/// 停靠树的布局结果
#[derive(Clone, Debug, Default)]
pub struct DockGeometry {
    /// 各标签组
    pub groups: Vec<GroupBox>,
    /// 各分隔条
    pub splitters: Vec<SplitterBox>,
}

/// 拖放落点：并入标签组或拆分到某一侧
#[derive(Clone, Copy, Debug)]
enum DropZone {
    /// 并入目标标签组，插入到第几个标签之前
    Merge(usize),
    /// 拆分到目标标签组的某一侧
    Split(DockSide),
}

/// 取子树中第一个标签的面板标识
///
/// # 参数
/// - `node`：当前节点
///
/// # 返回值
/// 首个标签对应的面板，空标签组或空树为 None
fn first_tab(node: &DockNode) -> Option<PanelId> {
    match node {
        DockNode::Group(group) => group.tabs.first().copied(),
        DockNode::Split { first, second, .. } => {
            first_tab(first).or_else(|| first_tab(second))
        }
    }
}

/// 递归查找包含指定面板的标签组路径
///
/// # 参数
/// - `node`：当前节点
/// - `view`：目标面板
/// - `path`：累积的路径
///
/// # 返回值
/// 找到时为 true，路径写入 path
fn find_group_path(node: &DockNode, view: PanelId, path: &mut Vec<usize>) -> bool {
    match node {
        DockNode::Group(group) => group.tabs.contains(&view),
        DockNode::Split { first, second, .. } => {
            path.push(0);
            if find_group_path(first, view, path) {
                return true;
            }
            path.pop();
            path.push(1);
            if find_group_path(second, view, path) {
                return true;
            }
            path.pop();
            false
        }
    }
}

/// 按路径查找标签组所在位置
///
/// # 参数
/// - `node`：树根
/// - `view`：目标面板
///
/// # 返回值
/// 标签组在树中的路径，不存在时为 None
fn group_path(node: &DockNode, view: PanelId) -> Option<Vec<usize>> {
    let mut path = Vec::new();
    if find_group_path(node, view, &mut path) {
        Some(path)
    } else {
        None
    }
}

/// 按路径取不可变节点
///
/// # 参数
/// - `node`：树根
/// - `path`：节点路径
///
/// # 返回值
/// 节点引用，路径不存在时为 None
fn node_at<'a>(node: &'a DockNode, path: &[usize]) -> Option<&'a DockNode> {
    match path.split_first() {
        None => Some(node),
        Some((&idx, rest)) => match node {
            DockNode::Group(_) => None,
            DockNode::Split { first, second, .. } => {
                let child = if idx == 0 { first.as_ref() } else { second.as_ref() };
                node_at(child, rest)
            }
        },
    }
}

/// 按路径取可变节点
///
/// # 参数
/// - `node`：树根
/// - `path`：节点路径
///
/// # 返回值
/// 节点引用，路径不存在时为 None
fn node_at_mut<'a>(node: &'a mut DockNode, path: &[usize]) -> Option<&'a mut DockNode> {
    match path.split_first() {
        None => Some(node),
        Some((&idx, rest)) => match node {
            DockNode::Group(_) => None,
            DockNode::Split { first, second, .. } => {
                if idx == 0 {
                    node_at_mut(first.as_mut(), rest)
                } else {
                    node_at_mut(second.as_mut(), rest)
                }
            }
        },
    }
}

/// 按路径替换节点
///
/// # 参数
/// - `node`：树根
/// - `path`：节点路径
/// - `new`：替换后的节点
///
/// # 返回值
/// 替换成功时为 true
fn replace_node_at(node: &mut DockNode, path: &[usize], new: DockNode) -> bool {
    match path.split_first() {
        None => {
            *node = new;
            true
        }
        Some((&idx, rest)) => match node {
            DockNode::Group(_) => false,
            DockNode::Split { first, second, .. } => {
                if idx == 0 {
                    replace_node_at(first.as_mut(), rest, new)
                } else {
                    replace_node_at(second.as_mut(), rest, new)
                }
            }
        },
    }
}

/// 按路径删除节点，父分割自动塌陷为兄弟节点
///
/// # 参数
/// - `node`：树根
/// - `path`：节点路径
///
/// # 返回值
/// 删除后的树
fn remove_node_at(node: DockNode, path: &[usize]) -> DockNode {
    match (path.split_first(), node) {
        (None, other) => other,
        (Some((&idx, rest)), DockNode::Split { axis, ratio, first, second }) => {
            if rest.is_empty() {
                return if idx == 0 { *second } else { *first };
            }
            let (new_first, new_second) = if idx == 0 {
                (remove_node_at(*first, rest), *second)
            } else {
                (*first, remove_node_at(*second, rest))
            };
            DockNode::Split {
                axis,
                ratio,
                first: Box::new(new_first),
                second: Box::new(new_second),
            }
        }
        (Some(_), other) => other,
    }
}

/// 判断子树中是否有可见面板
///
/// # 参数
/// - `node`：当前节点
/// - `visible`：面板是否可用
///
/// # 返回值
/// 存在可见面板时为 true
fn subtree_visible(node: &DockNode, visible: &dyn Fn(PanelId) -> bool) -> bool {
    match node {
        DockNode::Group(group) => group.tabs.iter().any(|view| visible(*view)),
        DockNode::Split { first, second, .. } => {
            subtree_visible(first, visible) || subtree_visible(second, visible)
        }
    }
}

/// 按方向切分矩形
///
/// # 参数
/// - `rect`：被切分矩形
/// - `axis`：分割方向
/// - `ratio`：第一个子节点占据的比例
///
/// # 返回值
/// 元组依次为两个子矩形
fn split_rects(rect: Rect, axis: SplitAxis, ratio: f32) -> (Rect, Rect) {
    let ratio = ratio.clamp(0.0, 1.0);
    match axis {
        SplitAxis::Horizontal => {
            let gap = GAP.min(rect.width() * 0.5);
            let usable = (rect.width() - gap).max(1.0);
            let cut = rect.left() + usable * ratio;
            let first = Rect::from_min_max(rect.min, Pos2::new(cut, rect.bottom()));
            let second = Rect::from_min_max(Pos2::new(cut + gap, rect.top()), rect.max);
            (first, second)
        }
        SplitAxis::Vertical => {
            let gap = GAP.min(rect.height() * 0.5);
            let usable = (rect.height() - gap).max(1.0);
            let cut = rect.top() + usable * ratio;
            let first = Rect::from_min_max(rect.min, Pos2::new(rect.right(), cut));
            let second = Rect::from_min_max(Pos2::new(rect.left(), cut + gap), rect.max);
            (first, second)
        }
    }
}

/// 计算子节点在给定方向上的最小尺寸
///
/// # 参数
/// - `node`：当前节点
/// - `axis`：方向
///
/// # 返回值
/// 最小像素尺寸
fn min_extent(node: &DockNode, axis: SplitAxis, visible: &dyn Fn(PanelId) -> bool) -> f32 {
    match node {
        DockNode::Group(group) => {
            let mut min: f32 = 0.0;
            for view in &group.tabs {
                if !visible(*view) {
                    continue;
                }
                let size = view.min_size();
                let need = match axis {
                    SplitAxis::Horizontal => size.x,
                    SplitAxis::Vertical => size.y,
                };
                min = min.max(need);
            }
            min
        }
        DockNode::Split {
            axis: split_axis,
            first,
            second,
            ..
        } => {
            if *split_axis == axis {
                min_extent(first, axis, visible) + min_extent(second, axis, visible)
            } else {
                min_extent(first, axis, visible).max(min_extent(second, axis, visible))
            }
        }
    }
}

/// 计算分隔条拖动后的比例，保证两侧都不小于最小尺寸
///
/// # 参数
/// - `node`：树根
/// - `path`：分割节点路径
/// - `axis`：分割方向
/// - `extent`：被分割区域矩形
/// - `wanted`：按指针位置算出的比例
///
/// # 返回值
/// 修正后的比例
fn clamp_ratio(
    node: &DockNode,
    path: &[usize],
    axis: SplitAxis,
    extent: Rect,
    wanted: f32,
    visible: &dyn Fn(PanelId) -> bool,
) -> f32 {
    let Some(DockNode::Split {
        axis: split_axis,
        first,
        second,
        ..
    }) = node_at(node, path)
    else {
        return wanted;
    };
    if *split_axis != axis {
        return wanted;
    }
    let usable = match axis {
        SplitAxis::Horizontal => (extent.width() - GAP).max(1.0),
        SplitAxis::Vertical => (extent.height() - GAP).max(1.0),
    };
    let low = min_extent(first, axis, visible) / usable;
    let high = 1.0 - min_extent(second, axis, visible) / usable;
    let wanted = wanted.clamp(0.0, 1.0);
    if low <= high {
        wanted.clamp(low, high)
    } else {
        0.5
    }
}

/// 递归收集标签组与分隔条
///
/// # 参数
/// - `node`：当前节点
/// - `rect`：当前区域
/// - `visible`：面板是否可用
/// - `path`：累积路径
/// - `geometry`：布局结果
fn collect(
    node: &DockNode,
    rect: Rect,
    visible: &dyn Fn(PanelId) -> bool,
    path: &mut Vec<usize>,
    geometry: &mut DockGeometry,
) {
    match node {
        DockNode::Group(group) => {
            // 当前标签不可见时回退到第一个可见标签
            let active = if visible(group.active) && group.tabs.contains(&group.active) {
                group.active
            } else {
                let Some(fallback) = group.tabs.iter().copied().find(|view| visible(*view)) else {
                    return;
                };
                fallback
            };
            geometry.groups.push(GroupBox {
                path: path.clone(),
                rect,
                tabs: group.tabs.clone(),
                active,
            });
        }
        DockNode::Split {
            axis,
            ratio,
            first,
            second,
        } => {
            let first_visible = subtree_visible(first, visible);
            let second_visible = subtree_visible(second, visible);
            match (first_visible, second_visible) {
                (true, true) => {
                    let (first_rect, second_rect) = split_rects(rect, *axis, *ratio);
                    let separator = match axis {
                        SplitAxis::Horizontal => Rect::from_min_max(
                            Pos2::new(first_rect.right(), rect.top()),
                            Pos2::new(second_rect.left(), rect.bottom()),
                        ),
                        SplitAxis::Vertical => Rect::from_min_max(
                            Pos2::new(rect.left(), first_rect.bottom()),
                            Pos2::new(rect.right(), second_rect.top()),
                        ),
                    };
                    geometry.splitters.push(SplitterBox {
                        path: path.clone(),
                        rect: separator.expand2(Vec2::splat(GRAB)),
                        gap: separator,
                        extent: rect,
                        axis: *axis,
                    });
                    path.push(0);
                    collect(first, first_rect, visible, path, geometry);
                    path.pop();
                    path.push(1);
                    collect(second, second_rect, visible, path, geometry);
                    path.pop();
                }
                (true, false) => {
                    path.push(0);
                    collect(first, rect, visible, path, geometry);
                    path.pop();
                }
                (false, true) => {
                    path.push(1);
                    collect(second, rect, visible, path, geometry);
                    path.pop();
                }
                (false, false) => {}
            }
        }
    }
}

/// 计算停靠树在内容区中的布局
///
/// # 参数
/// - `layout`：停靠布局
/// - `area`：工作区内容区
/// - `visible`：面板是否可用
///
/// # 返回值
/// 标签组与分隔条的位置
fn compute(
    layout: &DockLayout,
    area: Rect,
    visible: &dyn Fn(PanelId) -> bool,
) -> DockGeometry {
    let mut geometry = DockGeometry::default();
    let mut path = Vec::new();
    collect(&layout.root, area, visible, &mut path, &mut geometry);
    geometry
}

/// 把视图从所在标签组移出，该组变空时从树中删除
///
/// # 参数
/// - `layout`：停靠布局
/// - `view`：被移出的面板
///
/// # 返回值
/// 成功摘除时为 true
fn detach_view(layout: &mut DockLayout, view: PanelId) -> bool {
    let Some(path) = group_path(&layout.root, view) else {
        return false;
    };
    let empty = {
        let Some(DockNode::Group(group)) = node_at_mut(&mut layout.root, &path) else {
            return false;
        };
        group.tabs.retain(|item| *item != view);
        if group.active == view {
            group.active = group.tabs.first().copied().unwrap_or(view);
        }
        group.tabs.is_empty()
    };
    if !empty {
        return true;
    }
    // 根节点本身是标签组时无法摘除，保留原状
    if path.is_empty() {
        let Some(DockNode::Group(group)) = node_at_mut(&mut layout.root, &path) else {
            return false;
        };
        group.tabs.push(view);
        group.active = view;
        return false;
    }
    let placeholder = DockNode::Group(DockGroup::single(view));
    let root = std::mem::replace(&mut layout.root, placeholder);
    layout.root = remove_node_at(root, &path);
    true
}

/// 生成把视图放到目标组某一侧的分割节点
///
/// # 参数
/// - `target`：目标标签组
/// - `view`：被拖动的面板
/// - `side`：停靠到哪一侧
///
/// # 返回值
/// 分割节点
fn split_node(target: DockGroup, view: PanelId, side: DockSide) -> DockNode {
    let moved = DockGroup::single(view);
    let (axis, first, second) = match side {
        DockSide::Left => (SplitAxis::Horizontal, moved, target),
        DockSide::Right => (SplitAxis::Horizontal, target, moved),
        DockSide::Top => (SplitAxis::Vertical, moved, target),
        DockSide::Bottom => (SplitAxis::Vertical, target, moved),
    };
    DockNode::Split {
        axis,
        ratio: 0.5,
        first: Box::new(DockNode::Group(first)),
        second: Box::new(DockNode::Group(second)),
    }
}

/// 把视图并入目标标签组
///
/// # 参数
/// - `layout`：停靠布局
/// - `view`：被拖动的面板
/// - `rep`：目标标签组中另一个面板，用于重新定位目标组
/// - `insert`：插入到第几个可见标签之前
/// - `visible`：面板是否可用
///
/// # 返回值
/// 布局发生变化时为 true
fn merge_view(
    layout: &mut DockLayout,
    view: PanelId,
    rep: PanelId,
    insert: usize,
    visible: &dyn Fn(PanelId) -> bool,
) -> bool {
    let source = group_path(&layout.root, view);
    let target = group_path(&layout.root, rep);
    if source == target {
        let Some(path) = source else {
            return false;
        };
        let Some(DockNode::Group(group)) = node_at_mut(&mut layout.root, &path) else {
            return false;
        };
        let old = group.tabs.iter().position(|item| *item == view).unwrap_or(0);
        group.tabs.retain(|item| *item != view);
        let index = raw_insert_index(group, insert, visible);
        let index = if old < index { index.saturating_sub(1) } else { index };
        let index = index.min(group.tabs.len());
        group.tabs.insert(index, view);
        group.active = view;
        return true;
    }
    if !detach_view(layout, view) {
        return false;
    }
    let Some(path) = group_path(&layout.root, rep) else {
        return false;
    };
    let Some(DockNode::Group(group)) = node_at_mut(&mut layout.root, &path) else {
        return false;
    };
    let index = raw_insert_index(group, insert, visible);
    if !group.tabs.contains(&view) {
        group.tabs.insert(index, view);
    }
    group.active = view;
    true
}

/// 把可见标签序号换算成组内标签列表的实际位置
///
/// # 参数
/// - `group`：目标标签组
/// - `insert`：可见标签序号
/// - `visible`：面板是否可用
///
/// # 返回值
/// 组内标签列表中的插入位置
fn raw_insert_index(
    group: &DockGroup,
    insert: usize,
    visible: &dyn Fn(PanelId) -> bool,
) -> usize {
    let mut seen = 0;
    for (index, tab) in group.tabs.iter().enumerate() {
        if !visible(*tab) {
            continue;
        }
        if seen == insert {
            return index;
        }
        seen += 1;
    }
    group.tabs.len()
}

/// 把视图拆分成新的标签组，停靠到目标组某一侧
///
/// # 参数
/// - `layout`：停靠布局
/// - `view`：被拖动的面板
/// - `rep`：目标标签组中另一个面板，用于重新定位目标组
/// - `side`：停靠到哪一侧
///
/// # 返回值
/// 布局发生变化时为 true
fn split_view(layout: &mut DockLayout, view: PanelId, rep: PanelId, side: DockSide) -> bool {
    let source = group_path(&layout.root, view);
    let target = group_path(&layout.root, rep);
    if source == target {
        let Some(path) = source else {
            return false;
        };
        let Some(DockNode::Group(group)) = node_at(&layout.root, &path) else {
            return false;
        };
        let mut rest = group.tabs.clone();
        rest.retain(|item| *item != view);
        if rest.is_empty() {
            return false;
        }
        let target_group = DockGroup {
            tabs: rest.clone(),
            active: rest[0],
        };
        let node = split_node(target_group, view, side);
        return replace_node_at(&mut layout.root, &path, node);
    }
    detach_view(layout, view);
    let Some(path) = group_path(&layout.root, rep) else {
        return false;
    };
    let Some(DockNode::Group(group)) = node_at(&layout.root, &path) else {
        return false;
    };
    let node = split_node(group.clone(), view, side);
    replace_node_at(&mut layout.root, &path, node)
}

/// 判断指针落在面板的哪条边缘
///
/// # 参数
/// - `rect`：面板矩形
/// - `pointer`：指针位置
///
/// # 返回值
/// 命中的边缘，不在边缘带内时为 None
fn edge_zone(rect: Rect, pointer: Pos2) -> Option<DockSide> {
    let zone_x = (rect.width() * EDGE_RATIO).max(EDGE_MIN);
    let zone_y = (rect.height() * EDGE_RATIO).max(EDGE_MIN);
    let mut best: Option<(f32, DockSide)> = None;
    {
        let mut consider = |dist: f32, zone: f32, side: DockSide| {
            if zone > 0.0 && dist <= zone {
                let ratio = dist / zone;
                if best.map(|(item, _)| ratio < item).unwrap_or(true) {
                    best = Some((ratio, side));
                }
            }
        };
        consider(pointer.x - rect.left(), zone_x, DockSide::Left);
        consider(rect.right() - pointer.x, zone_x, DockSide::Right);
        consider(pointer.y - rect.top(), zone_y, DockSide::Top);
        consider(rect.bottom() - pointer.y, zone_y, DockSide::Bottom);
    }
    best.map(|(_, side)| side)
}

/// 查找指针下的落点
///
/// # 参数
/// - `geometry`：布局结果
/// - `tab_rects`：各标签组的标签矩形
/// - `pointer`：指针位置
///
/// # 返回值
/// 元组依次为标签组序号与落点
fn hit_test(
    geometry: &DockGeometry,
    tab_rects: &[Vec<(PanelId, Rect)>],
    pointer: Pos2,
) -> Option<(usize, DropZone)> {
    for (index, group) in geometry.groups.iter().enumerate() {
        if !group.rect.contains(pointer) {
            continue;
        }
        if pointer.y <= group.rect.top() + HEADER_H {
            let mut insert = 0;
            for (_, rect) in &tab_rects[index] {
                if pointer.x > rect.center().x {
                    insert += 1;
                } else {
                    break;
                }
            }
            return Some((index, DropZone::Merge(insert)));
        }
        let zone = match edge_zone(group.rect, pointer) {
            Some(side) => DropZone::Split(side),
            None => DropZone::Merge(tab_rects[index].len()),
        };
        return Some((index, zone));
    }
    None
}

/// 绘制标签组的底色、标题栏与边框
///
/// # 参数
/// - `painter`：绘制器
/// - `rect`：标签组矩形
/// - `fill`：内容区背景色
fn paint_group_frame(painter: &Painter, rect: Rect, fill: Color32) {
    painter.rect_filled(rect, CornerRadius::same(0), fill);
    let header = Rect::from_min_size(rect.min, Vec2::new(rect.width(), HEADER_H));
    painter.rect_filled(header, CornerRadius::same(0), theme::bg_card());
    painter.rect_stroke(
        rect,
        CornerRadius::same(0),
        Stroke::new(1.0, theme::border()),
        egui::StrokeKind::Inside,
    );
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
    let fill = if active {
        theme::bg_root()
    } else if hovered {
        theme::bg_hover()
    } else {
        Color32::TRANSPARENT
    };
    painter.rect_filled(rect, CornerRadius::same(0), fill);
    if active {
        painter.line_segment(
            [
                Pos2::new(rect.left() + 6.0, rect.bottom() - 2.0),
                Pos2::new(rect.right() - 6.0, rect.bottom() - 2.0),
            ],
            Stroke::new(2.0, theme::accent()),
        );
    }
    painter.text(
        Pos2::new(rect.left() + 9.0, rect.center().y),
        Align2::LEFT_CENTER,
        title,
        FontId::new(12.0, egui::FontFamily::Proportional),
        if active {
            theme::fg_bright()
        } else {
            theme::fg_secondary()
        },
    );
}

/// 绘制分隔条
///
/// # 参数
/// - `painter`：绘制器
/// - `splitter`：分隔条布局结果
/// - `hovered`：指针是否悬停
fn paint_splitter(painter: &Painter, splitter: &SplitterBox, hovered: bool) {
    let color = if hovered {
        theme::accent()
    } else {
        theme::border_soft()
    };
    let width = if hovered { 2.0 } else { 1.0 };
    match splitter.axis {
        SplitAxis::Horizontal => {
            let x = splitter.gap.center().x;
            painter.line_segment(
                [
                    Pos2::new(x, splitter.gap.top()),
                    Pos2::new(x, splitter.gap.bottom()),
                ],
                Stroke::new(width, color),
            );
        }
        SplitAxis::Vertical => {
            let y = splitter.gap.center().y;
            painter.line_segment(
                [
                    Pos2::new(splitter.gap.left(), y),
                    Pos2::new(splitter.gap.right(), y),
                ],
                Stroke::new(width, color),
            );
        }
    }
}

/// 绘制拖放落点提示
///
/// # 参数
/// - `painter`：绘制器
/// - `geometry`：布局结果
/// - `group`：目标标签组序号
/// - `zone`：落点类型
/// - `tab_rects`：各标签组的标签矩形
fn paint_drop_preview(
    painter: &Painter,
    geometry: &DockGeometry,
    group: usize,
    zone: DropZone,
    tab_rects: &[Vec<(PanelId, Rect)>],
) {
    let Some(target) = geometry.groups.get(group) else {
        return;
    };
    let accent = theme::accent();
    let tint = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 30);
    let (area, text) = match zone {
        DropZone::Merge(insert) => {
            painter.rect_filled(target.rect, CornerRadius::same(0), tint);
            if let Some(rects) = tab_rects.get(group) {
                let x = match rects.get(insert) {
                    Some((_, rect)) => rect.left(),
                    None => rects
                        .last()
                        .map(|(_, rect)| rect.right())
                        .unwrap_or(target.rect.left()),
                };
                painter.line_segment(
                    [
                        Pos2::new(x - 1.0, target.rect.top() + 2.0),
                        Pos2::new(x - 1.0, target.rect.top() + HEADER_H - 2.0),
                    ],
                    Stroke::new(2.0, accent),
                );
            }
            (target.rect, "并入标签页".to_string())
        }
        DropZone::Split(side) => {
            let half = match side {
                DockSide::Left => Rect::from_min_max(
                    target.rect.min,
                    Pos2::new(target.rect.center().x, target.rect.bottom()),
                ),
                DockSide::Right => Rect::from_min_max(
                    Pos2::new(target.rect.center().x, target.rect.top()),
                    target.rect.max,
                ),
                DockSide::Top => Rect::from_min_max(
                    target.rect.min,
                    Pos2::new(target.rect.right(), target.rect.center().y),
                ),
                DockSide::Bottom => Rect::from_min_max(
                    Pos2::new(target.rect.left(), target.rect.center().y),
                    target.rect.max,
                ),
            };
            painter.rect_filled(half, CornerRadius::same(0), tint);
            painter.rect_stroke(
                half,
                CornerRadius::same(0),
                Stroke::new(2.0, accent),
                egui::StrokeKind::Inside,
            );
            (half, format!("停靠到{}", side.label()))
        }
    };
    painter.text(
        area.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(12.0, egui::FontFamily::Proportional),
        Color32::WHITE,
    );
}

/// 绘制一个标签组并处理标签点击与拖动
///
/// # 参数
/// - `ui`：工作区内容区界面
/// - `layout`：停靠布局
/// - `group`：标签组布局结果
/// - `visible`：面板是否可用
/// - `title_of`：标签标题回调
/// - `drag`：当前正在拖动的标签页
/// - `changed`：布局是否发生变化
///
/// # 返回值
/// 组内可见标签的矩形
fn show_group(
    ui: &mut Ui,
    layout: &mut DockLayout,
    group: &GroupBox,
    visible: &dyn Fn(PanelId) -> bool,
    title_of: &dyn Fn(PanelId) -> String,
    drag: &mut Option<TabDrag>,
    changed: &mut bool,
) -> Vec<(PanelId, Rect)> {
    paint_group_frame(ui.painter(), group.rect, group.active.fill());
    let painter = ui.painter().clone();
    let mut tab_rects = Vec::new();
    let mut tab_start = group.rect.left() + 8.0;
    for tab in group.tabs.iter().copied().filter(|view| visible(*view)) {
        let title_owned = title_of(tab);
        let title = title_owned.as_str();
        let galley = painter.layout_no_wrap(
            title.to_owned(),
            FontId::new(12.0, egui::FontFamily::Proportional),
            Color32::WHITE,
        );
        let width = (galley.size().x + 18.0).max(44.0);
        if tab_start + width > group.rect.right() - 4.0 {
            break;
        }
        let tab_rect = Rect::from_min_size(
            Pos2::new(tab_start, group.rect.top() + (HEADER_H - TAB_H) * 0.5),
            Vec2::new(width, TAB_H),
        );
        let resp = ui.interact(
            tab_rect,
            ui.id().with(("ggs_dock_tab", group.path.clone(), tab)),
            Sense::click_and_drag(),
        );
        let hovered = resp.hovered();
        let is_active = tab == group.active;
        if resp.clicked() {
            if let Some(DockNode::Group(entry)) = node_at_mut(&mut layout.root, &group.path) {
                entry.active = tab;
                *changed = true;
            }
        }
        if resp.drag_started() {
            if let Some(DockNode::Group(entry)) = node_at_mut(&mut layout.root, &group.path) {
                entry.active = tab;
            }
            *drag = Some(TabDrag { view: tab });
            *changed = true;
        }
        if resp.dragged() {
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        } else if hovered {
            ui.ctx().set_cursor_icon(CursorIcon::Grab);
        }
        paint_tab(&painter, tab_rect, title, is_active, hovered);
        let _ = resp.on_hover_text("拖动标签：拖到标签栏并入该组，拖到面板边缘拆分为独立组");
        tab_rects.push((tab, tab_rect));
        tab_start += width + 2.0;
    }
    tab_rects
}

/// 在内容区绘制停靠布局并处理分隔条与标签拖放
///
/// # 参数
/// - `ui`：工作区内容区界面
/// - `layout`：停靠布局
/// - `area`：工作区内容区矩形
/// - `visible`：面板是否可用
/// - `title_of`：标签标题回调，支持按打开内容返回动态名称
/// - `drag`：当前正在拖动的标签页
/// - `content`：按面板绘制内容区的闭包
///
/// # 返回值
/// 布局发生变化时为 true
pub fn show_dock<F>(
    ui: &mut Ui,
    layout: &mut DockLayout,
    area: Rect,
    visible: &dyn Fn(PanelId) -> bool,
    title_of: &dyn Fn(PanelId) -> String,
    drag: &mut Option<TabDrag>,
    content: &mut F,
) -> bool
where
    F: FnMut(&mut Ui, PanelId),
{
    let mut changed = false;
    let geometry = compute(layout, area, visible);
    let mut tab_rects: Vec<Vec<(PanelId, Rect)>> = Vec::with_capacity(geometry.groups.len());
    for group in &geometry.groups {
        let rects = show_group(ui, layout, group, visible, title_of, drag, &mut changed);
        tab_rects.push(rects);
        let inset = group.active.content_inset();
        let content_rect = Rect::from_min_max(
            Pos2::new(group.rect.left() + inset, group.rect.top() + HEADER_H + inset),
            Pos2::new(group.rect.right() - inset, group.rect.bottom() - inset),
        );
        if content_rect.width() > 8.0 && content_rect.height() > 8.0 {
            let clip = content_rect.intersect(ui.clip_rect());
            let active = group.active;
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
    }

    for splitter in &geometry.splitters {
        let resp = ui.interact(
            splitter.rect,
            ui.id().with(("ggs_dock_splitter", splitter.path.clone())),
            Sense::drag(),
        );
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(match splitter.axis {
                SplitAxis::Horizontal => CursorIcon::ResizeColumn,
                SplitAxis::Vertical => CursorIcon::ResizeRow,
            });
        }
        paint_splitter(ui.painter(), splitter, resp.hovered() || resp.dragged());
        if resp.dragged() {
            let pointer = resp
                .interact_pointer_pos()
                .or_else(|| ui.input(|i| i.pointer.interact_pos()));
            if let Some(pos) = pointer {
                let wanted = match splitter.axis {
                    SplitAxis::Horizontal => {
                        (pos.x - splitter.extent.left()) / (splitter.extent.width() - GAP).max(1.0)
                    }
                    SplitAxis::Vertical => {
                        (pos.y - splitter.extent.top()) / (splitter.extent.height() - GAP).max(1.0)
                    }
                };
                let ratio = clamp_ratio(
                    &layout.root,
                    &splitter.path,
                    splitter.axis,
                    splitter.extent,
                    wanted,
                    visible,
                );
                if let Some(DockNode::Split { ratio: value, .. }) =
                    node_at_mut(&mut layout.root, &splitter.path)
                {
                    if (*value - ratio).abs() > 0.0005 {
                        *value = ratio;
                        changed = true;
                    }
                }
            }
        }
    }

    let pointer = ui
        .input(|i| i.pointer.interact_pos())
        .or_else(|| ui.input(|i| i.pointer.latest_pos()));
    let target = pointer.and_then(|pos| hit_test(&geometry, &tab_rects, pos));
    if drag.is_some() {
        if let Some((group, zone)) = target {
            paint_drop_preview(ui.painter(), &geometry, group, zone, &tab_rects);
        }
        if !ui.input(|i| i.pointer.any_down()) {
            if let (Some(state), Some((group, zone))) = (drag.take(), target) {
                let tabs = geometry
                    .groups
                    .get(group)
                    .map(|entry| entry.tabs.clone())
                    .unwrap_or_default();
                let rep = tabs.iter().copied().find(|item| *item != state.view);
                if let Some(rep) = rep {
                    match zone {
                        DropZone::Merge(insert) => {
                            changed |= merge_view(layout, state.view, rep, insert, visible);
                        }
                        DropZone::Split(side) => {
                            changed |= split_view(layout, state.view, rep, side);
                        }
                    }
                }
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造测试用内容区
    fn area() -> Rect {
        Rect::from_min_size(Pos2::new(0.0, 40.0), Vec2::new(1200.0, 800.0))
    }

    /// 用无头指针事件驱动一次分隔条拖动，验证两侧同时改变尺寸
    #[test]
    fn dragging_splitter_moves_both_sides() {
        let ctx = egui::Context::default();
        let mut layout = DockLayout::default_for(Rect::from_min_size(
            Pos2::new(0.0, 0.0),
            Vec2::new(1200.0, 800.0),
        ));
        let mut drag: Option<TabDrag> = None;
        let visible = |_view: PanelId| true;
        let mut content = |_ui: &mut Ui, _view: PanelId| {};
        let splitter_gap = {
            let geometry = compute(&layout, layout_area(), &visible);
            geometry.splitters[0].gap
        };
        let start = Pos2::new(splitter_gap.center().x, splitter_gap.center().y);
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
            ..Default::default()
        };
        // 指针移动到分隔条上
        input.events.push(egui::Event::PointerMoved(start));
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        // 按下并拖动
        input.events.push(egui::Event::PointerButton {
            pos: start,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        });
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        input.events.push(egui::Event::PointerMoved(Pos2::new(
            start.x + 60.0,
            start.y,
        )));
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        let geometry = compute(&layout, layout_area(), &visible);
        let side = geometry.groups[0].rect.width();
        let graph = geometry.groups[1].rect.width();
        // 分隔条右移后，左侧标签组变宽、右侧提交图面板相应变窄
        assert!(side > 250.0, "左侧标签组应变宽，实际 {side}");
        assert!(graph < 500.0, "提交图面板应变窄，实际 {graph}");
    }

    /// 用无头指针事件拖动标签到另一个标签组，验证并入标签页
    #[test]
    fn dragging_tab_onto_other_group_merges_it() {
        let ctx = egui::Context::default();
        let mut layout = DockLayout::default_for(layout_area());
        let mut drag: Option<TabDrag> = None;
        let visible = without_file_view;
        let mut content = |_ui: &mut Ui, _view: PanelId| {};
        let geometry = compute(&layout, layout_area(), &visible);
        // 标签位于面板标题栏内，按当前激活面板找到标签所在组
        let details_group = geometry
            .groups
            .iter()
            .find(|group| group.active == PanelId::Details)
            .expect("默认布局应包含更改面板");
        let details_tab = Pos2::new(
            details_group.rect.left() + 20.0,
            details_group.rect.top() + 13.0,
        );
        let graph_tab = geometry
            .groups
            .iter()
            .find(|group| group.active == PanelId::Graph)
            .expect("默认布局应包含提交图面板")
            .rect;
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
            ..Default::default()
        };
        // 按下“更改”标签并拖到“提交图”的标签栏
        input.events.push(egui::Event::PointerMoved(details_tab));
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        input.events.push(egui::Event::PointerButton {
            pos: details_tab,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        });
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        // 越过拖动阈值后开始拖动
        input.events.push(egui::Event::PointerMoved(Pos2::new(
            details_tab.x + 8.0,
            details_tab.y,
        )));
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        input.events.push(egui::Event::PointerMoved(Pos2::new(
            graph_tab.left() + 40.0,
            graph_tab.top() + 10.0,
        )));
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        input.events.push(egui::Event::PointerButton {
            pos: Pos2::new(graph_tab.left() + 40.0, graph_tab.top() + 10.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        });
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        let geometry = compute(&layout, layout_area(), &visible);
        assert_eq!(geometry.groups.len(), 2);
        let group = geometry
            .groups
            .iter()
            .find(|entry| entry.tabs.contains(&PanelId::Details))
            .expect("更改面板应并入提交图组");
        assert_eq!(group.active, PanelId::Details);
    }


    /// 用无头指针事件把标签拖到面板边缘，验证拆分为独立标签组
    #[test]
    fn dragging_tab_to_panel_edge_splits_it_out() {
        let ctx = egui::Context::default();
        let mut layout = DockLayout::default_for(layout_area());
        let mut drag: Option<TabDrag> = None;
        let visible = without_file_view;
        let mut content = |_ui: &mut Ui, _view: PanelId| {};
        let geometry = compute(&layout, layout_area(), &visible);
        let details_rect = geometry
            .groups
            .iter()
            .find(|group| group.active == PanelId::Details)
            .expect("默认布局应包含更改面板")
            .rect;
        let details_tab = Pos2::new(details_rect.left() + 20.0, details_rect.top() + 13.0);
        // 提交图面板的左边缘
        let graph_rect = geometry
            .groups
            .iter()
            .find(|group| group.active == PanelId::Graph)
            .expect("默认布局应包含提交图面板")
            .rect;
        let edge = Pos2::new(graph_rect.left() + 6.0, graph_rect.center().y);
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
            ..Default::default()
        };
        input.events.push(egui::Event::PointerMoved(details_tab));
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        input.events.push(egui::Event::PointerButton {
            pos: details_tab,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        });
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        input.events.push(egui::Event::PointerMoved(Pos2::new(
            details_tab.x + 8.0,
            details_tab.y,
        )));
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        input.events.push(egui::Event::PointerMoved(edge));
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        input.events.push(egui::Event::PointerButton {
            pos: edge,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        });
        run_frame(&ctx, &mut input, &mut layout, &mut drag, &mut content);
        let geometry = compute(&layout, layout_area(), &visible);
        // 仍是三个标签组，但“更改”已移到“提交图”左侧
        assert_eq!(geometry.groups.len(), 3);
        let details = geometry
            .groups
            .iter()
            .find(|entry| entry.active == PanelId::Details)
            .expect("更改面板应独立成组");
        let graph = geometry
            .groups
            .iter()
            .find(|entry| entry.active == PanelId::Graph)
            .expect("提交图面板应保留");
        assert!(details.rect.right() <= graph.rect.left() + 0.5);
    }

    /// 停靠布局可以写入配置文件并原样读回
    #[test]
    fn dock_layout_round_trips_through_json() {
        let mut layout = DockLayout::default_for(layout_area());
        assert!(merge_view(
            &mut layout,
            PanelId::Details,
            PanelId::Graph,
            1,
            &without_file_view
        ));
        let text = serde_json::to_string(&layout).expect("停靠布局应可序列化");
        let restored: DockLayout = serde_json::from_str(&text).expect("停靠布局应可反序列化");
        let geometry = compute(&restored, layout_area(), &without_file_view);
        assert_eq!(geometry.groups.len(), 2);
        let group = geometry
            .groups
            .iter()
            .find(|entry| entry.tabs.contains(&PanelId::Details))
            .expect("更改面板应仍在提交图组");
        assert_eq!(group.active, PanelId::Details);
    }

    /// 测试用内容区
    fn layout_area() -> Rect {
        Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(1200.0, 800.0))
    }

    /// 用给定输入跑一帧并绘制停靠布局
    fn run_frame<F>(
        ctx: &egui::Context,
        input: &mut egui::RawInput,
        layout: &mut DockLayout,
        drag: &mut Option<TabDrag>,
        content: &mut F,
    ) where
        F: FnMut(&mut Ui, PanelId),
    {
        let _ = ctx;
        let mut ran = |ui: &mut Ui| {
            let area = ui.available_size();
            let area = Rect::from_min_size(ui.min_rect().min, area);
            show_dock(
                ui,
                layout,
                area,
                &without_file_view,
                &|view: PanelId| view.title().to_owned(),
                drag,
                content,
            );
        };
        let mut output = ctx.run_ui(input.take(), &mut ran);
        // 测试环境不处理字体纹理，清空未应用的增量
        output.textures_delta.clear();
    }

    /// 未打开文件时隐藏文件内容标签的可见性过滤
    ///
    /// # 参数
    /// - `view`：待判断的面板
    ///
    /// # 返回值
    /// 非文件内容面板返回 true
    fn without_file_view(view: PanelId) -> bool {
        view != PanelId::FileView
    }

    /// 三个面板都可见
    fn visible_all(_view: PanelId) -> bool {
        true
    }

    /// 默认布局将文件与仓库放在同一组并排标签，并与提交图、更改三栏无缝排布
    #[test]
    fn default_layout_groups_files_with_sidebar() {
        let area = area();
        let layout = DockLayout::default_for(area);
        let geometry = compute(&layout, area, &visible_all);
        assert_eq!(geometry.groups.len(), 3);
        let side = geometry.groups[0].rect;
        let graph = geometry.groups[1].rect;
        let details = geometry.groups[2].rect;
        assert!((side.left() - area.left()).abs() < 0.5);
        assert!((side.right() - graph.left()).abs() <= GAP + 0.5);
        assert!((graph.right() - details.left()).abs() <= GAP + 0.5);
        assert!((details.right() - area.right()).abs() < 0.5);
        assert_eq!(geometry.groups[0].tabs, vec![PanelId::Sidebar, PanelId::Files]);
        assert_eq!(geometry.groups[0].active, PanelId::Files);
        assert_eq!(geometry.groups[1].active, PanelId::Graph);
        assert_eq!(geometry.groups[2].active, PanelId::Details);
        assert_eq!(geometry.groups[2].tabs, vec![PanelId::Details, PanelId::FileView]);
    }

    /// 非激活补齐与主动激活标签互不干扰当前查看页
    #[test]
    fn inactive_ensure_and_activate_switch_tab_on_demand() {
        let mut layout = DockLayout::default_for(layout_area());
        assert!(!layout.ensure_view(PanelId::Details, PanelId::Files));
        assert!(detach_view(&mut layout, PanelId::FileView));
        assert!(layout.ensure_view(PanelId::FileView, PanelId::Details));
        assert!(!layout.ensure_view(PanelId::FileView, PanelId::Details));
        assert_eq!(layout.group_of(PanelId::Details).unwrap().active, PanelId::Details);
        assert!(layout.activate_view(PanelId::FileView));
        assert_eq!(layout.group_of(PanelId::Details).unwrap().active, PanelId::FileView);
        assert!(!layout.activate_view(PanelId::FileView));
        assert!(layout.contains(PanelId::FileView));
    }

    /// 补齐缺失面板时作为相邻标签并入参考面板所在组且不覆盖用户已调整的位置
    #[test]
    fn ensure_view_adds_missing_panel_next_to_anchor_once() {
        // 模拟尚未包含文件面板的已保存布局
        let mut layout = DockLayout::default_for(layout_area());
        assert!(detach_view(&mut layout, PanelId::Files));
        assert!(!layout.ensure_view(PanelId::Files, PanelId::Files));
        assert!(layout.ensure_view(PanelId::Files, PanelId::Sidebar));

        let geometry = compute(&layout, layout_area(), &visible_all);
        assert_eq!(geometry.groups.len(), 3);
        assert_eq!(geometry.groups[0].tabs, vec![PanelId::Sidebar, PanelId::Files]);
        assert_eq!(geometry.groups[0].active, PanelId::Sidebar);
        assert!(layout.activate_view(PanelId::Files));
        // 用户拖动位置后再次同步不应把面板挪回去
        assert!(merge_view(
            &mut layout,
            PanelId::Files,
            PanelId::Graph,
            0,
            &visible_all
        ));
        assert!(!layout.ensure_view(PanelId::Files, PanelId::Sidebar));
    }

    /// 隐藏面板后兄弟面板获得其空间并贴满内容区边缘
    #[test]
    fn hidden_panel_gives_its_space_to_sibling() {
        let area = area();
        let layout = DockLayout::default_for(area);
        let without_details = |view: PanelId| view != PanelId::Details && without_file_view(view);
        let geometry = compute(&layout, area, &without_details);
        assert_eq!(geometry.groups.len(), 2);
        assert!((geometry.groups[1].rect.right() - area.right()).abs() < 0.5);

        let without_files = |view: PanelId| view != PanelId::Files;
        let geometry = compute(&layout, area, &without_files);
        assert_eq!(geometry.groups.len(), 3);
        let side = geometry.groups[0].rect;
        let graph = geometry.groups[1].rect;
        assert_eq!(geometry.groups[1].active, PanelId::Graph);
        assert!((graph.left() - (side.right() + GAP)).abs() < 0.5);
    }

    /// 分隔条比例计算保证两侧不小于最小尺寸
    #[test]
    fn splitter_drag_resizes_both_sides_and_keeps_minimum() {
        let area = area();
        let layout = DockLayout::default_for(area);
        let geometry = compute(&layout, area, &visible_all);
        let splitter = geometry.splitters[0].clone();
        let ratio = clamp_ratio(
            &layout.root,
            &splitter.path,
            splitter.axis,
            splitter.extent,
            0.02,
            &visible_all,
        );
        assert!(ratio > 0.1);
        let side = geometry.groups[0].rect.width();
        let graph = geometry.groups[1].rect.width();
        assert!(side < graph);
    }

    /// 并入其它标签组后被掏空的组从树中移除
    #[test]
    fn merging_tab_moves_view_and_removes_emptied_group() {
        let area = area();
        let mut layout = DockLayout::default_for(area);
        assert!(merge_view(
            &mut layout,
            PanelId::Details,
            PanelId::Graph,
            1,
            &without_file_view
        ));
        let geometry = compute(&layout, area, &without_file_view);
        assert_eq!(geometry.groups.len(), 2);
        let group = geometry
            .groups
            .iter()
            .find(|entry| entry.tabs.contains(&PanelId::Details))
            .expect("更改面板应并入提交图组");
        assert_eq!(group.active, PanelId::Details);
        assert_eq!(group.tabs.len(), 2);
    }

    /// 标签拆分到指定侧后形成同宽且等高相邻的新组
    #[test]
    fn splitting_tab_creates_group_on_requested_side() {
        let area = area();
        let mut layout = DockLayout::default_for(area);
        assert!(split_view(
            &mut layout,
            PanelId::Details,
            PanelId::Graph,
            DockSide::Left
        ));
        let geometry = compute(&layout, area, &without_file_view);
        assert_eq!(geometry.groups.len(), 3);
        let details = geometry
            .groups
            .iter()
            .find(|entry| entry.active == PanelId::Details)
            .expect("更改面板应独立成组");
        let graph = geometry
            .groups
            .iter()
            .find(|entry| entry.active == PanelId::Graph)
            .expect("提交图面板应保留");
        assert!(details.rect.right() <= graph.rect.left() + 0.5);
        assert!((details.rect.height() - graph.rect.height()).abs() < 0.5);
        assert!((details.rect.width() - graph.rect.width()).abs() < 1.0);
    }

    /// 拖回自身所在组只调整标签顺序不新增分组
    #[test]
    fn dropping_tab_on_own_group_reorders_without_new_group() {
        let area = area();
        let mut layout = DockLayout::default_for(area);
        assert!(merge_view(
            &mut layout,
            PanelId::Details,
            PanelId::Graph,
            1,
            &without_file_view
        ));
        assert!(merge_view(
            &mut layout,
            PanelId::Details,
            PanelId::Graph,
            0,
            &without_file_view
        ));
        let geometry = compute(&layout, area, &without_file_view);
        assert_eq!(geometry.groups.len(), 2);
        let group = geometry
            .groups
            .iter()
            .find(|entry| entry.tabs.contains(&PanelId::Details))
            .expect("更改面板应留在提交图组");
        assert_eq!(group.tabs[0], PanelId::Details);
    }

    /// 文件内容标签未打开时不显示且组激活回退到更改，打开时显示动态文件名并切换激活
    #[test]
    fn file_view_tab_visibility_and_dynamic_title_follow_state() {
        let ctx = egui::Context::default();
        let mut layout = DockLayout::default_for(layout_area());
        let mut drag: Option<TabDrag> = None;
        for expected_open in [false, true, false] {
            let file_open = expected_open;
            if expected_open {
                assert!(layout.activate_view(PanelId::FileView));
            }
            let visible = |view: PanelId| view != PanelId::FileView || file_open;
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
                ..Default::default()
            };
            let mut ran = |ui: &mut Ui| {
                let area = Rect::from_min_size(ui.min_rect().min, ui.available_size());
                let title_of = |view: PanelId| match (view, file_open) {
                    (PanelId::FileView, true) => "app.rs".to_string(),
                    _ => view.title().to_owned(),
                };
                show_dock(ui, &mut layout, area, &visible, &title_of, &mut drag, &mut |_ui, _v| {});
            };
            let mut output = ctx.run_ui(input.take(), &mut ran);
            output.textures_delta.clear();
            let geometry = compute(&layout, layout_area(), &visible);
            assert_eq!(geometry.groups.len(), 3);
            let active = geometry
                .groups
                .iter()
                .find(|group| group.tabs.contains(&PanelId::Details))
                .unwrap()
                .active;
            if expected_open {
                assert_eq!(active, PanelId::FileView);
            } else {
                assert_eq!(active, PanelId::Details);
            }
        }
    }

    /// 命令历史面板按需插入到提交图下方且不改动默认三栏结构
    #[test]
    fn ensure_docked_below_inserts_under_graph_once() {
        let mut layout = DockLayout::default_for(Rect::from_min_size(
            Pos2::ZERO,
            Vec2::new(1600.0, 900.0),
        ));
        assert!(!layout.contains(PanelId::CmdLog));
        assert!(layout.ensure_docked_below(PanelId::CmdLog, PanelId::Graph));
        assert!(layout.contains(PanelId::CmdLog));
        assert!(!layout.ensure_docked_below(PanelId::CmdLog, PanelId::Graph));

        let graph_path = group_path(&layout.root, PanelId::Graph).unwrap();
        let cmd_path = group_path(&layout.root, PanelId::CmdLog).unwrap();
        assert_eq!(graph_path, vec![1, 0, 0]);
        assert_eq!(cmd_path, vec![1, 0, 1]);
    }
}
