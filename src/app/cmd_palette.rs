//! 工具栏搜索框内的命令搜索与执行面板
//!
//! 普通输入继续实时过滤提交图，同时浮出匹配的命令；输入 `>` 或 `/` 开头进入纯命令模式，
//! 支持中文别名、英文 id、上下键选择、Enter 执行与 Tab 补全参数模板

use egui::{
    Align2, CornerRadius, FontFamily, FontId, Id, Margin, Order, Pos2, Rect, Sense,
    Stroke, TextEdit, Ui, Vec2,
};

use super::Workspace;
use crate::command::{self, CommandCall, CommandSpec};
use crate::graph_view::fit_text;
use crate::theme;

impl Workspace {
    /// 绘制工具栏搜索框并处理命令搜索浮层与提交过滤
    ///
    /// # 参数
    /// - `ui`：工具栏所在界面
    /// - `ctx`：egui 上下文
    /// - `rect`：搜索框所在矩形
    pub(super) fn toolbar_search(&mut self, ui: &mut Ui, ctx: &egui::Context, rect: Rect) {
        let mut search_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let search = search_ui.add(super::form_text_edit(
            TextEdit::singleline(&mut self.filter)
                .hint_text("搜索提交，或输入 > 命令")
                .desired_width(rect.width()),
        ));
        if self.focus_search {
            search.request_focus();
            self.focus_search = false;
        }
        if search.changed() {
            self.rebuild_rows();
            if !self.rows.is_empty() {
                self.scroll_to_row = Some(0);
            }
            self.cmd_palette_index = 0;
            self.cmd_palette_nav = false;
        }
        if search.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.filter.clear();
            self.rebuild_rows();
            self.cmd_palette_nav = false;
            search.surrender_focus();
        }
        self.search_palette_popup(ui, ctx, &search);
    }

    /// 绘制搜索框下方的命令候选浮层并处理键盘导航与点击执行
    ///
    /// # 参数
    /// - `ui`：工具栏所在界面（浮层用独立 Area 绘制）
    /// - `ctx`：egui 上下文
    /// - `search`：搜索框上一帧的响应
    fn search_palette_popup(&mut self, ui: &mut Ui, ctx: &egui::Context, search: &egui::Response) {
        if !search.has_focus() {
            self.cmd_palette_nav = false;
            return;
        }
        let trimmed = self.filter.trim_start();
        let cmd_mode = trimmed.starts_with('>') || trimmed.starts_with('/');
        let query = if cmd_mode {
            trimmed.trim_start_matches(['>', '/']).trim()
        } else {
            self.filter.trim()
        };
        let matches: Vec<&'static CommandSpec> = command::search(query, 8)
            .into_iter()
            .filter(|spec| cmd_mode || spec_matches_literal(spec, query))
            .collect();
        if matches.is_empty() {
            self.cmd_palette_index = 0;
            self.cmd_palette_nav = false;
            return;
        }
        if self.cmd_palette_index >= matches.len() {
            self.cmd_palette_index = 0;
        }
        let mut action: Option<(usize, bool)> = None;
        if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
            self.cmd_palette_index = (self.cmd_palette_index + 1) % matches.len();
            self.cmd_palette_nav = true;
        }
        if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
            self.cmd_palette_index =
                (self.cmd_palette_index + matches.len() - 1) % matches.len();
            self.cmd_palette_nav = true;
        }
        if ui.input(|i| i.key_pressed(egui::Key::Tab)) {
            let spec = matches[self.cmd_palette_index];
            self.filter = format!(">{} ", spec.id);
            self.cmd_palette_index = 0;
            self.cmd_palette_nav = true;
            self.rebuild_rows();
        } else if ui.input(|i| i.key_pressed(egui::Key::Enter)) && (cmd_mode || self.cmd_palette_nav) {
            action = Some((self.cmd_palette_index, true));
        }

        let (area_rect, clicked) = draw_palette_area(ui.ctx(), self.ui_key, search.rect.left_bottom(), search.rect.width().max(500.0), cmd_mode, &matches, self.cmd_palette_index);
        if let Some(i) = clicked {
            action = Some((i, false));
        }
        if ctx.input(|i| i.pointer.any_pressed()) {
            let in_area = ctx.input(|i| i.pointer.interact_pos())
                .map(|pt| area_rect.expand(2.0).contains(pt) || search.rect.contains(pt))
                .unwrap_or(false);
            if !in_area {
                search.surrender_focus();
            }
        }
        if let Some((index, from_key)) = action {
            self.apply_palette_choice(matches[index], from_key, cmd_mode, search, ctx);
        }
    }

    /// 应用一次候选执行结果：执行完清空搜索，缺参时保留并聚焦搜索框
    ///
    /// # 参数
    /// - `spec`：被选中的命令定义
    /// - `from_key`：是否由键盘 Enter 触发
    /// - `cmd_mode`：是否处于 `>` 命令模式
    /// - `search`：搜索框响应
    /// - `ctx`：egui 上下文
    fn apply_palette_choice(&mut self, spec: &CommandSpec, from_key: bool, cmd_mode: bool, search: &egui::Response, ctx: &egui::Context) {
        if self.execute_palette_entry(spec, ctx) {
            self.filter.clear();
            self.rebuild_rows();
            self.cmd_palette_nav = false;
            search.surrender_focus();
        } else {
            self.cmd_palette_nav = cmd_mode || from_key;
            search.request_focus();
        }
    }

    /// 执行浮层选中的命令条目，缺必填参数时把补全模板写回搜索框等待用户补充
    ///
    /// # 参数
    /// - `spec`：选中的命令定义
    /// - `ctx`：egui 上下文
    ///
    /// # 返回值
    /// 已完成执行（含报错）返回 true；需要用户补充参数返回 false 并改写 `self.filter`
    pub(super) fn execute_palette_entry(&mut self, spec: &CommandSpec, ctx: &egui::Context) -> bool {
        let parsed = parse_entry_call(spec, &self.filter);
        match parsed {
            Ok(call) => {
                let missing = call.missing_required();
                if !missing.is_empty() {
                    self.fill_command_template(spec, &call);
                    self.set_toast(
                        format!("请在「{}」后补充参数：{}", spec.title, missing.join("、")),
                        false,
                    );
                    return false;
                }
                match self.execute_command(&call, ctx) {
                    Ok(msg) => self.set_toast(msg, false),
                    Err(err) => self.set_toast(err, true),
                }
                true
            }
            Err(err) => {
                self.set_toast(err, true);
                true
            }
        }
    }

    /// 把待补参数的命令模板写回搜索框，保留用户已输入的位置参数
    fn fill_command_template(&mut self, spec: &CommandSpec, call: &CommandCall) {
        let mut line = format!(">{}", spec.id);
        for param in spec.params {
            if let Some(val) = call.str_arg(&[param.name]).filter(|s| !s.is_empty()) {
                if val.contains(char::is_whitespace) {
                    line.push_str(&format!(" \"{val}\""));
                } else {
                    line.push(' ');
                    line.push_str(&val);
                }
            } else {
                line.push(' ');
            }
        }
        self.filter = line.trim_end().to_string() + " ";
        self.rebuild_rows();
    }
}

/// 判断命令定义是否与输入有字面包含关系（非 `>` 模式避免模糊匹配干扰提交搜索）
fn spec_matches_literal(spec: &CommandSpec, query: &str) -> bool {
    let q = query.to_lowercase();
    if q.is_empty() {
        return false;
    }
    spec.title.contains(query)
        || spec.id.to_lowercase().contains(&q)
        || spec.aliases.iter().any(|a| a.to_lowercase().contains(&q))
}

/// 根据当前输入构造命令调用：以 `>` 开头按完整行解析，否则把剩余词作为选中命令的参数
///
/// # 参数
/// - `spec`：浮层选中的命令定义
/// - `raw_filter`：搜索框当前文本
///
/// # 返回值
/// 解析出的命令调用
fn parse_entry_call(spec: &CommandSpec, raw_filter: &str) -> Result<CommandCall, String> {
    let trimmed = raw_filter.trim();
    if trimmed.starts_with('>') || trimmed.starts_with('/') {
        let parsed = CommandCall::from_line(trimmed)?;
        if parsed.id == spec.id {
            return Ok(parsed);
        }
    }
    let tail = tail_after_command_name(trimmed);
    let line = if tail.is_empty() {
        format!(">{}", spec.id)
    } else {
        format!(">{} {}", spec.id, tail)
    };
    CommandCall::from_line(&line)
}

/// 截取输入中去掉命令名部分后的参数片段；输入本身不像命令名时整段作为参数
fn tail_after_command_name(trimmed: &str) -> String {
    let body = trimmed.trim_start_matches(['>', '/']).trim();
    let tokens = command::split_words(body);
    if tokens.is_empty() {
        return String::new();
    }
    for n in (1..=tokens.len().min(3)).rev() {
        let phrase = tokens[..n].join(" ");
        if command::resolve_exact(&phrase).is_some() {
            return join_quoted(&tokens[n..]);
        }
    }
    let first = &tokens[0];
    if command::resolve_exact(first).is_some() || command::resolve_fuzzy(first).is_some() {
        return join_quoted(&tokens[1..]);
    }
    body.to_string()
}

/// 把字符串列表重新拼接成命令参数段，含空白的词加双引号保护
fn join_quoted(words: &[String]) -> String {
    words.iter().map(|t| {
        if t.chars().any(char::is_whitespace) {
            format!("\"{t}\"")
        } else {
            t.clone()
        }
    }).collect::<Vec<_>>().join(" ")
}

/// 绘制命令候选浮层中的一行，返回是否被点击
fn palette_row(ui: &mut Ui, spec: &CommandSpec, selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.0), Sense::click());
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, CornerRadius::same(4), theme::bg_selected());
    } else if resp.hovered() {
        painter.rect_filled(rect, CornerRadius::same(4), theme::bg_hover());
    }
    let y = rect.center().y;
    painter.text(
        Pos2::new(rect.left() + 8.0, y),
        Align2::LEFT_CENTER,
        spec.title,
        FontId::new(12.5, FontFamily::Proportional),
        theme::fg_primary(),
    );
    let title_w = painter
        .layout_no_wrap(
            spec.title.to_string(),
            FontId::new(12.5, FontFamily::Proportional),
            theme::fg_primary(),
        )
        .size()
        .x;
    let params: Vec<&str> = spec.params.iter()
        .filter(|p| p.required)
        .map(|p| p.name)
        .collect();
    let detail = if params.is_empty() {
        spec.id.to_string()
    } else {
        format!("{}  ({})", spec.id, params.join(", "))
    };
    let detail_galley = fit_text(
        painter,
        &detail,
        FontId::new(11.0, FontFamily::Monospace),
        theme::fg_secondary(),
        (rect.right() - (rect.left() + 16.0 + title_w + 12.0) - 90.0).max(40.0),
    );
    painter.galley(Pos2::new(rect.left() + 16.0 + title_w + 10.0, y - detail_galley.size().y * 0.5), detail_galley, theme::fg_secondary());
    let cat_galley = painter.layout_no_wrap(
        spec.category.to_string(),
        FontId::new(10.5, FontFamily::Proportional),
        theme::fg_muted(),
    );
    painter.galley(
        Pos2::new(rect.right() - cat_galley.size().x - 8.0, y - cat_galley.size().y * 0.5),
        cat_galley,
        theme::fg_muted(),
    );
    resp.on_hover_text(spec.description).clicked()
}

/// 计算命令浮层宽度提示值
/// 在独立前景层绘制命令候选列表浮层并返回外框矩形与本次点击的候选索引
///
/// # 参数
/// - `ctx`：egui 上下文
/// - `ui_key`：工作区编号
/// - `anchor_bottom_left`：搜索框左下角坐标
/// - `width`：浮层宽度
/// - `cmd_mode`：是否命令模式（影响顶部提示文案）
/// - `matches`：候选命令列表
/// - `selected_index`：当前高亮索引
///
/// # 返回值
/// 浮层外框矩形与被点击候选的索引（未点击为 None）
fn draw_palette_area(
    ctx: &egui::Context,
    ui_key: u64,
    anchor_bottom_left: Pos2,
    width: f32,
    cmd_mode: bool,
    matches: &[&'static CommandSpec],
    selected_index: usize,
) -> (egui::Rect, Option<usize>) {
    let pos = anchor_bottom_left + Vec2::new(0.0, 4.0);
    let mut clicked = None;
    let resp = egui::Area::new(Id::new(("search_cmd_palette", ui_key)))
        .order(Order::Foreground)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(theme::bg_panel())
                .stroke(Stroke::new(1.0, theme::border()))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(6, 6))
                .show(ui, |ui| {
                    ui.set_width(width);
                    let tip = if cmd_mode {
                        "命令模式：↑↓ 选择，Enter 执行，Tab 补全命令名，Esc 清空"
                    } else {
                        "匹配命令（点击直接执行；输入 > 开头后按 Enter 执行）"
                    };
                    ui.label(egui::RichText::new(tip).size(11.0).color(theme::fg_muted()));
                    for (i, spec) in matches.iter().enumerate() {
                        if palette_row(ui, spec, i == selected_index) {
                            clicked = Some(i);
                        }
                    }
                });
        });
    (resp.response.rect, clicked)
}
