//! 提交图的泳道布局
//!
//! 从 VS Code Git Graph 扩展的泳道放置算法（web/graph.ts 的 Graph.loadCommits 与 determinePath）忠实移植
//! 每个提交是一个顶点，每条分支是由网格点 (lane, row) 组成的彩色折线
//! 当前检出的 HEAD 分支优先占用 0 号泳道，其余行从上到下分配第一个空闲泳道，形成紧凑圆角的外观
//! 像素坐标、曲线与圆点等绘制工作由 graph_view.rs 负责

use std::collections::HashMap;

use crate::repo::{GitCommit, UNCOMMITTED};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: usize,
    pub y: usize,
}

#[derive(Clone, Debug)]
pub struct Line {
    pub p1: Point,
    pub p2: Point,
    pub is_committed: bool,
    /// 转移线是否锚定在 p1（上端），false 表示锚定在 p2
    #[allow(dead_code)]
    pub locked_first: bool,
}

#[derive(Clone, Debug)]
pub struct Branch {
    pub colour: usize,
    pub end: usize,
    pub lines: Vec<Line>,
    pub min_row: usize,
    pub max_row: usize,
}

impl Branch {
    /// 创建指定配色的空分支
    ///
    /// # 参数
    /// - `colour`：调色板序号
    ///
    /// # 返回值
    /// 空分支状态
    fn new(colour: usize) -> Self {
        Branch {
            colour,
            end: 0,
            lines: Vec::new(),
            min_row: usize::MAX,
            max_row: 0,
        }
    }

    /// 追加一段折线并更新分支覆盖的行范围
    ///
    /// # 参数
    /// - `p1`：折线起点（上端）
    /// - `p2`：折线终点（下端）
    /// - `is_committed`：折线是否属于已提交内容
    /// - `locked_first`：转移线是否锚定在 p1
    fn add_line(&mut self, p1: Point, p2: Point, is_committed: bool, locked_first: bool) {
        self.lines.push(Line {
            p1,
            p2,
            is_committed,
            locked_first,
        });
        self.min_row = self.min_row.min(p1.y);
        self.max_row = self.max_row.max(p2.y);
    }
}

/// 顶点正在等待连接到的父提交
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Parent {
    /// 所有父提交都已连接
    Exhausted,
    /// 父提交不在已加载的分页内，线条在页面底部离开图
    OffGraph,
    /// 父提交是已加载顶点之一
    Vertex(usize),
}

#[derive(Clone, Debug)]
struct Vertex {
    id: usize,
    x: usize,
    parents: Vec<Option<usize>>,
    next_parent: usize,
    on_branch: Option<usize>,
    is_committed: bool,
    is_current: bool,
    next_x: usize,
    /// 此行已被占用的连接点：(泳道, 连接到, 分支)
    connections: Vec<Option<(Option<usize>, usize)>>,
    is_stash: bool,
}

impl Vertex {
    /// 取顶点下一个待连接的父提交状态
    ///
    /// # 返回值
    /// 父提交状态：已全部连接、不在分页内或指定顶点
    fn get_next_parent(&self) -> Parent {
        if self.next_parent >= self.parents.len() {
            Parent::Exhausted
        } else {
            match self.parents[self.next_parent] {
                Some(index) => Parent::Vertex(index),
                None => Parent::OffGraph,
            }
        }
    }

    /// 判断顶点是否具有多个父提交
    ///
    /// # 返回值
    /// 父提交数大于 1 时返回 true
    fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }

    /// 把下一个父提交标记为已处理
    fn register_parent_processed(&mut self) {
        self.next_parent += 1;
    }

    /// 取顶点自身所在的网格点
    ///
    /// # 返回值
    /// 网格点 (x, 行号)
    fn get_point(&self) -> Point {
        Point {
            x: self.x,
            y: self.id,
        }
    }

    /// 取该行下一个空闲网格点
    ///
    /// # 返回值
    /// 网格点 (next_x, 行号)
    fn get_next_point(&self) -> Point {
        Point {
            x: self.next_x,
            y: self.id,
        }
    }

    /// 查找本行中已预留给指定顶点与分支的连接点
    ///
    /// # 参数
    /// - `vertex`：目标顶点下标
    /// - `branch`：目标分支下标
    ///
    /// # 返回值
    /// 找到返回对应网格点
    fn get_point_connecting_to(&self, vertex: usize, branch: usize) -> Option<Point> {
        for (x, conn) in self.connections.iter().enumerate() {
            if let Some((Some(target), on_branch)) = conn {
                if *target == vertex && *on_branch == branch {
                    return Some(Point { x, y: self.id });
                }
            }
        }
        None
    }

    /// 占用本行指定泳道的连接点，并把 next_x 前移到下一个泳道
    ///
    /// # 参数
    /// - `x`：要占用的泳道
    /// - `connects_to`：该连接点通往的顶点下标
    /// - `branch`：该连接点归属的分支下标
    fn register_unavailable_point(&mut self, x: usize, connects_to: Option<usize>, branch: usize) {
        if x == self.next_x {
            self.next_x = x + 1;
            if self.connections.len() <= x {
                self.connections.resize(x + 1, None);
            }
            self.connections[x] = Some((connects_to, branch));
        }
    }

    /// 把顶点挂到分支上并记录其泳道列，仅首次调用生效
    ///
    /// # 参数
    /// - `branch`：分支下标
    /// - `x`：泳道列
    fn add_to_branch(&mut self, branch: usize, x: usize) {
        if self.on_branch.is_none() {
            self.on_branch = Some(branch);
            self.x = x;
        }
    }
}

/// 布局完成后逐行的绘制信息
#[derive(Clone, Copy, Debug, Default)]
pub struct VertexInfo {
    /// 圆点所在的泳道列，从 0 开始
    pub x: usize,
    /// 提交所在分支的调色板序号
    pub colour: usize,
    pub is_current: bool,
    pub is_stash: bool,
    pub is_committed: bool,
    pub on_branch: bool,
}

#[derive(Clone, Debug, Default)]
pub struct GraphLayout {
    pub branches: Vec<Branch>,
    pub vertices: Vec<VertexInfo>,
    /// 使用的泳道列数（最大 x 加 1）
    pub max_x: usize,
    pub row_count: usize,
}

impl GraphLayout {
    /// 为按显示顺序排列的提交计算泳道布局
    ///
    /// # 参数
    /// - `commits`：提交列表，新的在前，每个父提交排在其子提交之后
    /// - `head`：当前检出提交的哈希，其所在分支优先放在最左侧 0 号泳道
    /// - `first_parent_only`：是否只沿第一父提交布局
    ///
    /// # 返回值
    /// 布局结果，包含分支折线与每行顶点信息
    pub fn compute(commits: &[GitCommit], head: Option<&str>, first_parent_only: bool) -> GraphLayout {
        let n = commits.len();
        let mut layout = GraphLayout {
            branches: Vec::new(),
            vertices: Vec::with_capacity(n),
            max_x: 0,
            row_count: n,
        };
        if n == 0 {
            return layout;
        }

        let lookup: HashMap<&str, usize> = commits
            .iter()
            .enumerate()
            .map(|(index, commit)| (commit.hash.as_str(), index))
            .collect();

        let mut verts: Vec<Vertex> = Vec::with_capacity(n);
        for (index, commit) in commits.iter().enumerate() {
            let mut parents = Vec::with_capacity(commit.parents.len());
            for (j, parent) in commit.parents.iter().enumerate() {
                if first_parent_only && j > 0 {
                    break;
                }
                match lookup.get(parent.as_str()) {
                    Some(&parent_index) => parents.push(Some(parent_index)),
                    None => parents.push(None),
                }
            }
            let is_uncommitted = commit.hash == UNCOMMITTED;
            verts.push(Vertex {
                id: index,
                x: 0,
                parents,
                next_parent: 0,
                on_branch: None,
                is_committed: !is_uncommitted,
                is_current: !is_uncommitted && head == Some(commit.hash.as_str()),
                next_x: 0,
                connections: Vec::new(),
                is_stash: commit.stash.is_some(),
            });
        }

        let mut available_colours: Vec<usize> = Vec::new();
        place_head_branch_first(&mut verts, &mut layout.branches, &mut available_colours);
        let mut i = 0usize;
        let mut visits_at_i = 0usize;
        while i < n {
            let needs_path = verts[i].get_next_parent() != Parent::Exhausted || verts[i].on_branch.is_none();
            if needs_path {
                visits_at_i += 1;
                // 终止保护：父提交假定位于子提交下方，提交时间偏移可能打破该假设
                // 丢弃未解析的边，避免死循环
                if visits_at_i > n {
                    while verts[i].get_next_parent() != Parent::Exhausted {
                        verts[i].register_parent_processed();
                    }
                    i += 1;
                    visits_at_i = 0;
                    continue;
                }
                determine_path(&mut verts, &mut layout.branches, &mut available_colours, i);
            } else {
                i += 1;
                visits_at_i = 0;
            }
        }

        layout.vertices = verts
            .iter()
            .map(|vertex| {
                let (x, colour, on_branch) = match vertex.on_branch {
                    Some(branch) => (vertex.x, layout.branches[branch].colour, true),
                    None => (0, 0, false),
                };
                if on_branch {
                    layout.max_x = layout.max_x.max(x + 1);
                }
                VertexInfo {
                    x,
                    colour,
                    is_current: vertex.is_current,
                    is_stash: vertex.is_stash,
                    is_committed: vertex.is_committed,
                    on_branch,
                }
            })
            .collect();
        layout
    }
}

/// 优先把 HEAD 分支放在 0 号泳道，并在 HEAD 上方预留该泳道避免其他分支占用
///
/// # 参数
/// - `verts`：全部顶点
/// - `branches`：分支折线列表
/// - `available`：各配色槽的结束行
fn place_head_branch_first(
    verts: &mut [Vertex],
    branches: &mut Vec<Branch>,
    available: &mut Vec<usize>,
) {
    let Some(mut anchor) = verts.iter().position(|v| v.is_current) else {
        return;
    };
    // 紧贴 HEAD 上方的未提交合成行与 HEAD 共用 0 号泳道，保持圆点在同一直线上
    while anchor > 0 {
        let prev = &verts[anchor - 1];
        if prev.is_committed || prev.parents.len() != 1 || prev.parents[0] != Some(anchor) {
            break;
        }
        anchor -= 1;
    }

    determine_path(verts, branches, available, anchor);
    let Some(branch_id) = verts[anchor].on_branch else {
        return;
    };
    for row in 0..anchor {
        verts[row].register_unavailable_point(0, Some(anchor), branch_id);
    }
    if anchor > 0 {
        let top = Point { x: 0, y: 0 };
        let bottom = Point {
            x: 0,
            y: anchor,
        };
        branches[branch_id].add_line(top, bottom, true, true);
    }
}

/// 选出在 start_at 行之前已结束的第一个空闲配色槽
///
/// # 参数
/// - `available`：各配色槽的结束行
/// - `start_at`：起始行
///
/// # 返回值
/// 可用的配色槽序号
fn available_colour(available: &mut Vec<usize>, start_at: usize) -> usize {
    for (colour, &end) in available.iter().enumerate() {
        if start_at > end {
            return colour;
        }
    }
    available.push(0);
    available.len() - 1
}

/// 从 start_at 顶点向下追踪到父提交的路径，并生成或合并分支折线
///
/// # 参数
/// - `verts`：全部顶点
/// - `branches`：已生成的分支
/// - `available`：各配色槽的结束行
/// - `start_at`：起始顶点下标
fn determine_path(
    verts: &mut [Vertex],
    branches: &mut Vec<Branch>,
    available: &mut Vec<usize>,
    start_at: usize,
) {
    let n = verts.len();
    let mut vertex = start_at;
    let mut parent = verts[vertex].get_next_parent();
    // 注意：Parent::Exhausted（没有父提交的根提交）仍走正常路径
    // 与 Git Graph 一样，根提交的线一直画到页面最后一行
    let mut last_point = if verts[vertex].on_branch.is_none() {
        verts[vertex].get_next_point()
    } else {
        verts[vertex].get_point()
    };

    let merge_into_existing = match parent {
        Parent::Vertex(p) => {
            verts[vertex].is_merge()
                && verts[vertex].on_branch.is_some()
                && verts[p].on_branch.is_some()
        }
        _ => false,
    };

    if merge_into_existing {
        let Parent::Vertex(parent_index) = parent else {
            return;
        };
        // 第二个父提交已经在某条分支上：把连线经由下方各行绕过去
        // 若先前已预留连接点则直接复用
        let parent_branch = verts[parent_index].on_branch.expect("checked above");
        let mut found = false;
        let mut i = start_at + 1;
        while i < n {
            let cur = i;
            let cur_point = match verts[cur].get_point_connecting_to(parent_index, parent_branch) {
                Some(point) => {
                    found = true;
                    point
                }
                None => verts[cur].get_next_point(),
            };
            let locked_first = if !found && cur != parent_index {
                last_point.x < cur_point.x
            } else {
                true
            };
            branches[parent_branch].add_line(
                last_point,
                cur_point,
                verts[vertex].is_committed,
                locked_first,
            );
            verts[cur].register_unavailable_point(cur_point.x, Some(parent_index), parent_branch);
            last_point = cur_point;
            if found {
                verts[vertex].register_parent_processed();
                break;
            }
            i += 1;
        }
        return;
    }

    // 普通分支：从顶点向下逐行走到父提交
    // 每行占用最低的空闲泳道，并把折线交给新分支
    let colour = available_colour(available, start_at);
    let branch_id = branches.len();
    branches.push(Branch::new(colour));

    verts[vertex].add_to_branch(branch_id, last_point.x);
    verts[vertex].register_unavailable_point(last_point.x, Some(vertex), branch_id);

    let mut i = start_at + 1;
    while i < n {
        let cur = i;
        let cur_point = if parent == Parent::Vertex(cur) && verts[cur].on_branch.is_some() {
            verts[cur].get_point()
        } else {
            verts[cur].get_next_point()
        };
        branches[branch_id].add_line(
            last_point,
            cur_point,
            verts[vertex].is_committed,
            last_point.x < cur_point.x,
        );
        verts[cur].register_unavailable_point(cur_point.x, parent_vertex(parent), branch_id);
        last_point = cur_point;

        if parent == Parent::Vertex(cur) {
            // 到达父提交：继续从父提交向上构建同一条分支
            verts[vertex].register_parent_processed();
            let parent_on_branch = verts[cur].on_branch.is_some();
            verts[cur].add_to_branch(branch_id, cur_point.x);
            vertex = cur;
            parent = verts[vertex].get_next_parent();
            if parent == Parent::Exhausted || parent_on_branch {
                break;
            }
        }
        i += 1;
    }

    if i >= n && parent == Parent::OffGraph {
        // 父提交不在已加载分页内时，分支在页面底部离开图
        verts[vertex].register_parent_processed();
    }
    branches[branch_id].end = i;
    available[colour] = i;
}

/// 把父提交状态转换为顶点下标
///
/// # 参数
/// - `parent`：父提交状态
///
/// # 返回值
/// 已加载顶点返回下标，否则返回 None
fn parent_vertex(parent: Parent) -> Option<usize> {
    match parent {
        Parent::Vertex(index) => Some(index),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造只含哈希与父提交的测试提交
    fn commit(hash: &str, parents: &[&str]) -> GitCommit {
        GitCommit {
            hash: hash.to_string(),
            parents: parents.iter().map(|p| p.to_string()).collect(),
            author: "a".into(),
            email: String::new(),
            date: 0,
            message: hash.to_string(),
            heads: Vec::new(),
            tags: Vec::new(),
            remotes: Vec::new(),
            stash: None,
        }
    }

    /// 验证线性历史只占一条泳道，且 HEAD 行被标记为当前提交
    #[test]
    fn linear_history_is_one_lane() {
        let commits = vec![commit("c", &["b"]), commit("b", &["a"]), commit("a", &[])];
        let layout = GraphLayout::compute(&commits, Some("c"), false);
        assert_eq!(layout.max_x, 1);
        assert!(layout.vertices.iter().all(|v| v.x == 0 && v.on_branch));
        assert!(layout.vertices[0].is_current);
        assert_eq!(layout.branches.len(), 1);
    }

    /// 验证合并与分叉占用两条泳道，每行都落在分支上
    #[test]
    fn merge_and_branch_use_two_lanes() {
        // m（a 与 b 的合并）、a、b、base
        let commits = vec![
            commit("m", &["a", "b"]),
            commit("a", &["base"]),
            commit("b", &["base"]),
            commit("base", &[]),
        ];
        let layout = GraphLayout::compute(&commits, Some("m"), false);
        assert_eq!(layout.row_count, 4);
        assert_eq!(layout.vertices[0].x, 0);
        assert_eq!(layout.vertices[1].x, 0);
        assert_eq!(layout.vertices[2].x, 1);
        assert_eq!(layout.vertices[3].x, 0);
        assert_eq!(layout.max_x, 2);
        // 所有行都已落在分支上
        assert!(layout.vertices.iter().all(|v| v.on_branch));
    }

    /// 验证其他分支提交时间更新排在上方时，检出的 HEAD 分支仍占最左 0 号泳道
    #[test]
    fn checked_out_branch_stays_leftmost_when_other_branch_is_newer() {
        // cad 分支提交更新排在第 0、1 行，main 的 HEAD 在第 2 行
        let commits = vec![
            commit("cad_tip", &["cad_prev"]),
            commit("cad_prev", &["base"]),
            commit("main_tip", &["base"]),
            commit("base", &[]),
        ];
        let layout = GraphLayout::compute(&commits, Some("main_tip"), false);
        assert!(layout.vertices[2].is_current);
        assert_eq!(layout.vertices[2].x, 0);
        assert_eq!(layout.vertices[3].x, 0);
        assert!(layout.vertices[0].x >= 1);
        assert!(layout.vertices[1].x >= 1);
        assert!(layout.max_x >= 2);
    }

    /// 验证 HEAD 上方未提交行与其他更新分支并存时，未提交行和 HEAD 同在 0 号泳道
    #[test]
    fn uncommitted_above_head_shares_leftmost_lane_with_foreign_branch_above() {
        // 第 0 行是未提交行但其父提交在第 2 行，第 1 行是其他分支的更新提交
        let mut uncommitted = commit(UNCOMMITTED, &["main_tip"]);
        uncommitted.parents = vec!["main_tip".to_string()];
        let commits = vec![
            uncommitted,
            commit("cad_tip", &["base"]),
            commit("main_tip", &["base"]),
            commit("base", &[]),
        ];
        let layout = GraphLayout::compute(&commits, Some("main_tip"), false);
        assert_eq!(layout.vertices[2].x, 0);
        assert_eq!(layout.vertices[3].x, 0);
        assert!(layout.vertices[0].x >= 1);
        assert!(layout.vertices[1].x >= 1);
    }

    /// 验证两个互不相关的根提交各占一条泳道
    #[test]
    fn independent_roots_each_get_a_lane() {
        let commits = vec![commit("x", &[]), commit("y", &[])];
        let layout = GraphLayout::compute(&commits, None, false);
        assert_eq!(layout.vertices[0].x, 0);
        assert_eq!(layout.vertices[1].x, 1);
        assert_eq!(layout.max_x, 2);
    }

    /// 验证未提交行使用灰色且不标记为当前提交，仍连接到 HEAD 所在泳道
    #[test]
    fn uncommitted_row_is_grey_and_attached_to_head() {
        let mut row = commit(UNCOMMITTED, &["c"]);
        row.parents = vec!["c".to_string()];
        let commits = vec![row, commit("c", &["b"]), commit("b", &["a"]), commit("a", &[])];
        let layout = GraphLayout::compute(&commits, Some("c"), false);
        assert!(!layout.vertices[0].is_committed);
        assert!(!layout.vertices[0].is_current);
        assert!(layout.vertices[1].is_current);
        assert!(layout.vertices.iter().all(|v| v.x == 0));
    }

    /// 验证父提交不在分页内时布局正常结束，不会死循环
    #[test]
    fn off_page_parents_do_not_loop_forever() {
        let commits: Vec<GitCommit> = (0..20)
            .map(|i| {
                let child = format!("c{i}");
                let parent = format!("c{}", i + 1);
                commit(&child, &[parent.as_str()])
            })
            .collect();
        let layout = GraphLayout::compute(&commits, None, false);
        assert_eq!(layout.vertices.len(), 20);
        assert!(layout.vertices.iter().all(|v| v.x == 0));
    }

    /// 验证仅第一父模式下侧分支仍各自占一条泳道
    #[test]
    fn first_parent_only_ignores_side_branches() {
        let commits = vec![commit("m", &["a", "b"]), commit("a", &["x"]), commit("b", &["x"]), commit("x", &[])];
        let layout = GraphLayout::compute(&commits, Some("m"), true);
        // b 不在 m 的第一父可达路径上，因此独占一条泳道
        assert_eq!(layout.vertices[0].x, 0);
        assert_eq!(layout.vertices[1].x, 0);
        assert_eq!(layout.vertices[2].x, 1);
    }
}
