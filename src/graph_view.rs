//! 提交列表：虚拟化行，左侧绘制分支泳道，并显示引用标签、提交标题、作者与相对时间
//! 采用即时模式绘制，只处理可见行，万级提交页面每帧开销与 30 行页面相同

use egui::epaint::CubicBezierShape;
use egui::{Color32, CornerRadius, FontFamily, FontId, Pos2, Rect, Sense, Stroke, Ui, Vec2};
use crate::repo::{GitCommit, UNCOMMITTED};

use crate::graph_layout::{GraphLayout, VertexInfo};
use crate::repo::RepoSession;
use crate::theme;

pub const ROW_H: f32 = 26.0;
pub const LANE_W: f32 = 15.0;
pub const GRAPH_PAD_X: f32 = 9.0;
const DOT_R: f32 = 4.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetKind {
    Soft,
    Mixed,
    Hard,
}

#[derive(Clone, Debug)]
pub enum GraphAction {
    Select(String),
    CheckoutCommit(String),
    NewBranchAt(String),
    NewTagAt(String),
    MergeCommitIntoCurrent(String),
    CherryPick(String),
    Revert(String),
    ResetTo(String, ResetKind),
    CopyHash(String),
    /// 把该提交设为比较基准 A
    SetCompareBase(String),
    /// 打开当前基准 A 与该提交的比较视图
    CompareWithBase(String),
    /// 打开更改提交信息弹窗
    EditCommitMessage(String),
    /// 打开该提交之后各提交的交互式 rebase 计划
    InteractiveRebaseFrom(String),
    /// 把当前分支变基到该提交之上（git rebase）
    RebaseOnto(String),
}

#[derive(Clone, Copy)]
enum ChipKind {
    Head,
    Local,
    Remote,
    Tag,
    Stash,
    CompareBase,
}

struct Chip {
    text: String,
    kind: ChipKind,
    branch_colour: Color32,
}

/// 汇总一行要显示的引用标签：基准 A、stash、HEAD 与本地分支、远程分支、标签
///
/// # 参数
/// - `session`：当前仓库会话，用于判断 HEAD 与当前分支
/// - `commit`：提交行
/// - `lane_colour`：提交所在泳道的配色
/// - `compare_base`：当前比较基准 A 的哈希
///
/// # 返回值
/// 按显示顺序排列的标签列表
fn build_chips(
    session: &RepoSession,
    commit: &GitCommit,
    lane_colour: Option<Color32>,
    compare_base: Option<&str>,
) -> Vec<Chip> {
    let mut chips = Vec::new();
    if compare_base == Some(commit.hash.as_str()) {
        chips.push(Chip {
            text: "基准 A".to_string(),
            kind: ChipKind::CompareBase,
            branch_colour: theme::accent(),
        });
    }
    if let Some(stash) = &commit.stash {
        chips.push(Chip {
            text: stash.selector.clone(),
            kind: ChipKind::Stash,
            branch_colour: theme::fg_muted(),
        });
    }
    let is_head_commit = session.head_commit.as_deref() == Some(commit.hash.as_str());
    let mut head_added = false;
    for name in &commit.heads {
        if is_head_commit && session.branch_head.as_deref() == Some(name.as_str()) {
            chips.push(Chip {
                text: format!("HEAD → {name}"),
                kind: ChipKind::Head,
                branch_colour: lane_colour.unwrap_or(theme::accent()),
            });
            head_added = true;
        } else {
            chips.push(Chip {
                text: name.clone(),
                kind: ChipKind::Local,
                branch_colour: lane_colour.unwrap_or_else(|| theme::badge_colour(name)),
            });
        }
    }
    if is_head_commit && !head_added {
        // 分离 HEAD 状态
        chips.insert(
            0,
            Chip {
                text: "HEAD".to_string(),
                kind: ChipKind::Head,
                branch_colour: theme::accent(),
            },
        );
    }
    for remote in &commit.remotes {
        chips.push(Chip {
            text: remote.name.clone(),
            kind: ChipKind::Remote,
            branch_colour: theme::purple(),
        });
    }
    for tag in &commit.tags {
        chips.push(Chip {
            text: tag.clone(),
            kind: ChipKind::Tag,
            branch_colour: theme::yellow(),
        });
    }
    chips
}

/// 在最大宽度内排版文本，超出时按字符二分截断并追加省略号
///
/// # 参数
/// - `painter`：绘制器
/// - `text`：原始文本
/// - `font`：字体
/// - `color`：文字颜色
/// - `max_width`：最大宽度
///
/// # 返回值
/// 排版后的文本
pub(crate) fn fit_text(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let full = painter.layout_no_wrap(text.to_string(), font.clone(), color);
    if full.size().x <= max_width || text.is_empty() {
        return full;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut low = 0usize;
    let mut high = chars.len();
    while low < high {
        let mid = (low + high + 1) / 2;
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push('…');
        let galley = painter.layout_no_wrap(candidate, font.clone(), color);
        if galley.size().x <= max_width {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let mut candidate: String = chars[..low].iter().collect();
    candidate.push('…');
    painter.layout_no_wrap(candidate, font.clone(), color)
}

/// 计算行在画布上的中心 y 坐标
///
/// # 参数
/// - `origin_y`：列表顶部 y 坐标
/// - `range_start`：当前可见范围起始行
/// - `row`：行号
///
/// # 返回值
/// 该行中心 y 坐标
fn row_y(origin_y: f32, range_start: usize, row: usize) -> f32 {
    origin_y + (row as f32 - range_start as f32) * ROW_H + ROW_H * 0.5
}

/// 绘制可见行范围内的分支折线、提交圆点与当前提交圆环
///
/// # 参数
/// - `painter`：绘制器
/// - `layout`：泳道布局
/// - `origin`：列表左上角坐标
/// - `range_start`：可见范围起始行
/// - `range_end`：可见范围结束行
/// - `graph_w`：泳道列总宽度
/// - `selected_row`：当前选中行
fn paint_graph(
    painter: &egui::Painter,
    layout: &GraphLayout,
    origin: Pos2,
    range_start: usize,
    range_end: usize,
    graph_w: f32,
    selected_row: Option<usize>,
) {
    let clip = Rect::from_min_max(
        Pos2::new(origin.x, painter.clip_rect().top()),
        Pos2::new(origin.x + graph_w, painter.clip_rect().bottom()),
    );
    let painter = painter.with_clip_rect(clip);
    let lane_x = |x: usize| origin.x + GRAPH_PAD_X + x as f32 * LANE_W;

    for branch in &layout.branches {
        if layout.row_count == 0 {
            break;
        }
        if branch.max_row + 1 < range_start || branch.min_row > range_end {
            continue;
        }
        let colour = theme::graph_colour(branch.colour);
        for line in &branch.lines {
            if line.p2.y < range_start || line.p1.y >= range_end {
                continue;
            }
            let x1 = lane_x(line.p1.x);
            let y1 = row_y(origin.y, range_start, line.p1.y);
            let x2 = lane_x(line.p2.x);
            let y2 = row_y(origin.y, range_start, line.p2.y);
            let stroke_colour = if line.is_committed { colour } else { theme::graph_uncommitted() };
            let line_stroke = Stroke::new(2.2, stroke_colour);
            // 交叉线处用面板底色描边做隔断，避免深色黑边在浅色底上形成重影
            let casing_stroke = Stroke::new(4.4, theme::bg_panel());
            if line.p1.x == line.p2.x {
                painter.line_segment([Pos2::new(x1, y1), Pos2::new(x2, y2)], casing_stroke);
                painter.line_segment([Pos2::new(x1, y1), Pos2::new(x2, y2)], line_stroke);
            } else {
                // 与 Git Graph 圆角样式相同的控制点约定：两端垂直相切
                // 向转移线的锚点一侧鼓出 0.8 行
                let d = ROW_H * 0.8;
                let points = [
                    Pos2::new(x1, y1),
                    Pos2::new(x1, y1 + d),
                    Pos2::new(x2, y2 - d),
                    Pos2::new(x2, y2),
                ];
                painter.add(CubicBezierShape::from_points_stroke(
                    points,
                    false,
                    Color32::TRANSPARENT,
                    casing_stroke,
                ));
                painter.add(CubicBezierShape::from_points_stroke(
                    points,
                    false,
                    Color32::TRANSPARENT,
                    line_stroke,
                ));
            }
        }
    }

    for row in range_start..range_end.min(layout.vertices.len()) {
        let info: &VertexInfo = &layout.vertices[row];
        if !info.on_branch {
            continue;
        }
        let background = if Some(row) == selected_row {
            theme::bg_selected()
        } else {
            theme::bg_panel()
        };
        let cx = lane_x(info.x);
        let cy = row_y(origin.y, range_start, row);
        let colour = if info.is_committed {
            theme::graph_colour(info.colour)
        } else {
            theme::graph_uncommitted()
        };
        if info.is_current {
            painter.circle_filled(Pos2::new(cx, cy), 5.6, background);
            painter.circle_stroke(Pos2::new(cx, cy), 4.3, Stroke::new(2.0, colour));
            painter.circle_filled(Pos2::new(cx, cy), 2.0, colour);
        } else if info.is_stash {
            painter.circle_filled(Pos2::new(cx, cy), 5.0, colour);
            painter.circle_filled(Pos2::new(cx, cy), 2.2, background);
        } else {
            painter.circle_filled(Pos2::new(cx, cy), DOT_R, colour);
        }
    }
}

/// 绘制虚拟化提交列表
///
/// # 参数
/// - `ui`：父界面
/// - `session`：仓库会话
/// - `layout`：泳道布局
/// - `rows`：显示行到 session.commits 下标的映射
/// - `selected`：当前选中的视图键
/// - `scroll_to_row`：需要滚动到的行
/// - `compare_base`：当前比较基准 A 的哈希
/// - `scroll_key`：仓库标签的稳定编号，用于隔离各仓库的滚动位置
/// - `actions`：用户意图追加到该列表，由调用方统一处理
pub fn show(
    ui: &mut Ui,
    session: &RepoSession,
    layout: &GraphLayout,
    rows: &[usize],
    selected: Option<&str>,
    scroll_to_row: Option<usize>,
    compare_base: Option<&str>,
    scroll_key: u64,
    actions: &mut Vec<GraphAction>,
) {
    if rows.is_empty() {
        ui.add_space(60.0);
        ui.vertical_centered(|ui| {
            let text = if session.commits.is_empty() {
                "这个仓库还没有任何提交"
            } else {
                "没有匹配筛选条件的提交"
            };
            ui.label(egui::RichText::new(text).size(14.0).color(theme::fg_muted()));
        });
        return;
    }

    let graph_w = ((layout.max_x.max(1) as f32) * LANE_W + GRAPH_PAD_X * 2.0).clamp(46.0, 260.0);
    ui.spacing_mut().item_spacing.y = 0.0;
    let selected_row = selected.and_then(|hash| {
        rows.iter()
            .position(|&index| session.commits.get(index).map(|c| c.hash.as_str()) == Some(hash))
    });

    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(("commit_graph_scroll", scroll_key))
        .auto_shrink([false, false]);
    if let Some(row) = scroll_to_row {
        scroll = scroll.vertical_scroll_offset((row as f32 * ROW_H - 120.0).max(0.0));
    }

    scroll.show_rows(ui, ROW_H, rows.len(), |ui, range| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let painter = ui.painter().clone();
        let origin = ui.cursor().min;
        let width = ui.available_width().max(320.0);
        let chip_font = FontId::new(11.0, FontFamily::Proportional);
        let msg_font = FontId::new(13.0, FontFamily::Proportional);
        let meta_font = FontId::new(11.5, FontFamily::Proportional);

        for row in range.clone() {
            let commit = &session.commits[rows[row]];
            let (rect, response) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
            let is_selected = selected == Some(commit.hash.as_str());

            if is_selected {
                painter.rect_filled(rect, 0, theme::bg_selected());
            } else if response.hovered() {
                painter.rect_filled(rect, 0, theme::bg_hover());
            }

            // ---- 右侧元信息：作者与相对时间 ----
            let date_text = crate::format::relative_time(commit.date);
            let date_galley = painter.layout_no_wrap(date_text, meta_font.clone(), theme::fg_muted());
            let date_w = date_galley.size().x;
            let date_x = rect.right() - 10.0 - date_w;
            painter.galley(
                Pos2::new(date_x, rect.center().y - date_galley.size().y * 0.5),
                date_galley,
                theme::fg_muted(),
            );
            let author_limit = (date_x - 8.0).max(rect.left() + graph_w + 120.0);
            let author_name = if commit.hash == UNCOMMITTED {
                ""
            } else {
                commit.author.as_str()
            };
            let author_galley = fit_text(
                &painter,
                author_name,
                meta_font.clone(),
                theme::fg_secondary(),
                (author_limit - rect.left() - graph_w - 240.0).clamp(40.0, 130.0),
            );
            let author_w = author_galley.size().x;
            if author_w > 0.0 {
                painter.galley(
                    Pos2::new(author_limit - author_w, rect.center().y - author_galley.size().y * 0.5),
                    author_galley,
                    theme::fg_secondary(),
                );
            }

            // ---- 引用标签与提交标题 ----
            let mut x = rect.left() + graph_w + 4.0;
            let text_right = author_limit - author_w - 10.0;
            let lane_colour = layout.vertices.get(rows[row]).map(|vertex| {
                if vertex.is_committed {
                    theme::graph_colour(vertex.colour)
                } else {
                    theme::graph_uncommitted()
                }
            });
            let chips = build_chips(session, commit, lane_colour, compare_base);
            let mut hidden_chips = 0usize;
            for (index, chip) in chips.iter().enumerate() {
                let (fill, stroke, fg) = match chip.kind {
                    ChipKind::Head => {
                        let c = chip.branch_colour;
                        (theme::head_chip_bg(c), c, Color32::WHITE)
                    }
                    ChipKind::Local => {
                        let c = chip.branch_colour;
                        (theme::chip_tint(c), c, theme::chip_tint_fg(c))
                    }
                    ChipKind::Remote => (
                        Color32::from_rgba_unmultiplied(0x8b, 0x6c, 0xd0, 38),
                        Color32::from_rgb(0x8b, 0x78, 0xc8),
                        theme::chip_remote_fg(),
                    ),
                    ChipKind::Tag => (
                        Color32::from_rgba_unmultiplied(0xe0, 0xb4, 0x4a, 30),
                        Color32::from_rgb(0x9a, 0x80, 0x3c),
                        theme::chip_tag_fg(),
                    ),
                    ChipKind::Stash => (
                        Color32::from_rgba_unmultiplied(0x90, 0x99, 0xa8, 34),
                        Color32::from_rgb(0x5f, 0x67, 0x74),
                        theme::chip_stash_fg(),
                    ),
                    ChipKind::CompareBase => (
                        Color32::from_rgba_unmultiplied(0x4c, 0x9a, 0xff, 56),
                        theme::accent(),
                        theme::chip_base_fg(),
                    ),
                };
                let galley = painter.layout_no_wrap(chip.text.clone(), chip_font.clone(), fg);
                let chip_w = galley.size().x + 10.0;
                let min_msg_space = 70.0;
                if x + chip_w > text_right - min_msg_space && index > 0 {
                    hidden_chips = chips.len() - index;
                    break;
                }
                let chip_rect = Rect::from_min_size(
                    Pos2::new(x, rect.center().y - 9.0),
                    Vec2::new(chip_w, 18.0),
                );
                painter.rect_filled(chip_rect, CornerRadius::same(4), fill);
                painter.rect_stroke(
                    chip_rect,
                    CornerRadius::same(4),
                    Stroke::new(1.0, stroke.gamma_multiply(0.75)),
                    egui::StrokeKind::Inside,
                );
                painter.galley(
                    Pos2::new(chip_rect.left() + 5.0, chip_rect.center().y - galley.size().y * 0.5),
                    galley,
                    fg,
                );
                x += chip_w + 4.0;
            }
            if hidden_chips > 0 {
                let more = format!("+{hidden_chips}");
                let galley = painter.layout_no_wrap(more, chip_font.clone(), theme::fg_muted());
                let more_w = galley.size().x;
                painter.galley(
                    Pos2::new(x, rect.center().y - galley.size().y * 0.5),
                    galley,
                    theme::fg_muted(),
                );
                x += more_w + 5.0;
            }

            // 提交标题，按剩余宽度截断
            let msg_colour = if commit.hash == UNCOMMITTED {
                theme::fg_secondary()
            } else if is_selected {
                theme::fg_bright()
            } else {
                theme::fg_primary()
            };
            let max_msg_w = (text_right - x).max(40.0);
            let msg_galley = fit_text(&painter, &commit.message, msg_font.clone(), msg_colour, max_msg_w);
            painter.galley(
                Pos2::new(x, rect.center().y - msg_galley.size().y * 0.5),
                msg_galley,
                msg_colour,
            );

            if response.clicked() {
                actions.push(GraphAction::Select(commit.hash.clone()));
            }

            let hash = commit.hash.clone();
            let is_uncommitted = hash == UNCOMMITTED;
            response.context_menu(|ui| {
                ui.set_min_width(190.0);
                if ui.button("复制提交哈希").clicked() {
                    actions.push(GraphAction::CopyHash(hash.clone()));
                    ui.close();
                }
                if is_uncommitted {
                    return;
                }
                ui.separator();
                if ui.button("设为比较基准 A").clicked() {
                    actions.push(GraphAction::SetCompareBase(hash.clone()));
                    ui.close();
                }
                match compare_base {
                    Some(base) if base != hash.as_str() => {
                        if ui
                            .button(format!(
                                "与基准 {} 比较（A → 此提交）",
                                crate::format::short_hash(base)
                            ))
                            .clicked()
                        {
                            actions.push(GraphAction::CompareWithBase(hash.clone()));
                            ui.close();
                        }
                    }
                    Some(_) => {
                        ui.add_enabled(false, egui::Button::new("此提交已是比较基准 A"));
                    }
                    None => {
                        ui.add_enabled(false, egui::Button::new("与比较基准比较（先右键设为基准 A）"));
                    }
                }
                ui.separator();
                if ui.button("检出此提交（分离 HEAD）").clicked() {
                    actions.push(GraphAction::CheckoutCommit(hash.clone()));
                    ui.close();
                }
                if ui.button("在此提交新建分支…").clicked() {
                    actions.push(GraphAction::NewBranchAt(hash.clone()));
                    ui.close();
                }
                if ui.button("在此提交新建标签…").clicked() {
                    actions.push(GraphAction::NewTagAt(hash.clone()));
                    ui.close();
                }
                ui.separator();
                if ui.button("合并此提交到当前分支").clicked() {
                    actions.push(GraphAction::MergeCommitIntoCurrent(hash.clone()));
                    ui.close();
                }
                if ui.button("拣选此提交（cherry-pick）").clicked() {
                    actions.push(GraphAction::CherryPick(hash.clone()));
                    ui.close();
                }
                if ui.button("回退此提交（revert）").clicked() {
                    actions.push(GraphAction::Revert(hash.clone()));
                    ui.close();
                }
                ui.menu_button("重置当前分支到此提交", |ui| {
                    if ui.button("Soft — 保留暂存区与工作区").clicked() {
                        actions.push(GraphAction::ResetTo(hash.clone(), ResetKind::Soft));
                        ui.close();
                    }
                    if ui.button("Mixed — 保留工作区").clicked() {
                        actions.push(GraphAction::ResetTo(hash.clone(), ResetKind::Mixed));
                        ui.close();
                    }
                    if ui.button("Hard — 丢弃所有更改").clicked() {
                        actions.push(GraphAction::ResetTo(hash.clone(), ResetKind::Hard));
                        ui.close();
                    }
                });
                ui.separator();
                if ui
                    .button("更改提交信息…")
                    .on_hover_text("修改此提交的完整提交信息：HEAD 直接 amend，其余提交用 rebase 重写")
                    .clicked()
                {
                    actions.push(GraphAction::EditCommitMessage(hash.clone()));
                    ui.close();
                }
                if ui
                    .button("交互式 rebase：重放此提交之后的提交…")
                    .on_hover_text("编辑（排序 / 改信息 / 合并 / 丢弃）此提交之后直到 HEAD 的提交")
                    .clicked()
                {
                    actions.push(GraphAction::InteractiveRebaseFrom(hash.clone()));
                    ui.close();
                }
                if ui
                    .button("将当前分支变基到此提交…")
                    .on_hover_text("git rebase：把当前分支的提交重放到此提交之上")
                    .clicked()
                {
                    actions.push(GraphAction::RebaseOnto(hash.clone()));
                    ui.close();
                }
            });
        }

        // 泳道在各行之后绘制，让行背景保持在底层
        // 同时把泳道列裁剪到自身宽度内
        paint_graph(&painter, layout, origin, range.start, range.end, graph_w, selected_row);
    });
}
