//! Lane layout for the commit graph.
//!
//! A faithful port of the lane-placement algorithm from the VS Code Git Graph extension
//! (`web/graph.ts`, `Graph.loadCommits` / `determinePath`): every commit is a vertex, every
//! branch is a coloured polyline of grid points `(lane, row)`. At each row the first free lane
//! is handed out left to right, which is what compacts the lanes and produces the characteristic
//! rounded, tightly-packed Git Graph look. Rendering (pixel coordinates, curves, dots) happens
//! in `graph_view.rs`.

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
    /// True when the transition is anchored to `p1` (the upper end), false when anchored to `p2`.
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
    fn new(colour: usize) -> Self {
        Branch {
            colour,
            end: 0,
            lines: Vec::new(),
            min_row: usize::MAX,
            max_row: 0,
        }
    }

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

/// The parent a vertex is waiting to be connected to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Parent {
    /// All parents have been connected.
    Exhausted,
    /// A parent outside the loaded page (the line leaves the graph at the bottom).
    OffGraph,
    /// A parent that is one of the loaded vertices.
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
    /// Points already taken at this row: `(lane, connects_to, branch)`.
    connections: Vec<Option<(Option<usize>, usize)>>,
    is_stash: bool,
}

impl Vertex {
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

    fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }

    fn register_parent_processed(&mut self) {
        self.next_parent += 1;
    }

    fn get_point(&self) -> Point {
        Point {
            x: self.x,
            y: self.id,
        }
    }

    fn get_next_point(&self) -> Point {
        Point {
            x: self.next_x,
            y: self.id,
        }
    }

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

    fn register_unavailable_point(&mut self, x: usize, connects_to: Option<usize>, branch: usize) {
        if x == self.next_x {
            self.next_x = x + 1;
            if self.connections.len() <= x {
                self.connections.resize(x + 1, None);
            }
            self.connections[x] = Some((connects_to, branch));
        }
    }

    fn add_to_branch(&mut self, branch: usize, x: usize) {
        if self.on_branch.is_none() {
            self.on_branch = Some(branch);
            self.x = x;
        }
    }
}

/// Per-row drawing information after layout.
#[derive(Clone, Copy, Debug, Default)]
pub struct VertexInfo {
    /// Lane column (`0` based) the dot sits in.
    pub x: usize,
    /// Palette index of the branch the commit is on.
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
    /// Number of lane columns used (`max x + 1`).
    pub max_x: usize,
    pub row_count: usize,
}

impl GraphLayout {
    /// Lay out the graph for `commits`, which must be in display order (newest first) with every
    /// parent present below its child. `head` is the checked-out commit hash.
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
        let mut i = 0usize;
        let mut visits_at_i = 0usize;
        while i < n {
            let needs_path = verts[i].get_next_parent() != Parent::Exhausted || verts[i].on_branch.is_none();
            if needs_path {
                visits_at_i += 1;
                // Termination guard: parents are assumed to sit below their children. Skewed
                // commit dates can break that; drop the unresolved edges instead of spinning.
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

fn available_colour(available: &mut Vec<usize>, start_at: usize) -> usize {
    for (colour, &end) in available.iter().enumerate() {
        if start_at > end {
            return colour;
        }
    }
    available.push(0);
    available.len() - 1
}

fn determine_path(
    verts: &mut [Vertex],
    branches: &mut Vec<Branch>,
    available: &mut Vec<usize>,
    start_at: usize,
) {
    let n = verts.len();
    let mut vertex = start_at;
    let mut parent = verts[vertex].get_next_parent();
    // NOTE: `Parent::Exhausted` (a root commit with no parents) still goes through the normal
    // path: like Git Graph, a root's line is drawn straight down to the last row of the page.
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
        // A merge whose second parent already sits on a branch: route the line through rows
        // below, reusing a reserved connection point if an earlier pass already made one.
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

    // Normal branch: walk down rows from the vertex to its parent, claiming the lowest free lane
    // at every row and handing that polyline to the new branch.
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
            // Reached the parent: continue building the same branch from the parent upward.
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
        // The branch runs off the bottom of the loaded page for an off-graph parent.
        verts[vertex].register_parent_processed();
    }
    branches[branch_id].end = i;
    available[colour] = i;
}

fn parent_vertex(parent: Parent) -> Option<usize> {
    match parent {
        Parent::Vertex(index) => Some(index),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn linear_history_is_one_lane() {
        let commits = vec![commit("c", &["b"]), commit("b", &["a"]), commit("a", &[])];
        let layout = GraphLayout::compute(&commits, Some("c"), false);
        assert_eq!(layout.max_x, 1);
        assert!(layout.vertices.iter().all(|v| v.x == 0 && v.on_branch));
        assert!(layout.vertices[0].is_current);
        assert_eq!(layout.branches.len(), 1);
    }

    #[test]
    fn merge_and_branch_use_two_lanes() {
        // m (merge of a and b), a, b, base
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
        // All rows placed on a branch.
        assert!(layout.vertices.iter().all(|v| v.on_branch));
    }

    #[test]
    fn independent_roots_each_get_a_lane() {
        let commits = vec![commit("x", &[]), commit("y", &[])];
        let layout = GraphLayout::compute(&commits, None, false);
        assert_eq!(layout.vertices[0].x, 0);
        assert_eq!(layout.vertices[1].x, 1);
        assert_eq!(layout.max_x, 2);
    }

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

    #[test]
    fn first_parent_only_ignores_side_branches() {
        let commits = vec![commit("m", &["a", "b"]), commit("a", &["x"]), commit("b", &["x"]), commit("x", &[])];
        let layout = GraphLayout::compute(&commits, Some("m"), true);
        // "b" is not reachable from m's first parent so it becomes its own lane.
        assert_eq!(layout.vertices[0].x, 0);
        assert_eq!(layout.vertices[1].x, 0);
        assert_eq!(layout.vertices[2].x, 1);
    }
}
