//! 命令执行器：把 `crate::command` 中的命令调用分派到工作区与顶层应用方法
//!
//! 子模块可访问父模块私有成员，因此所有命令都直接复用界面现有的动作与后台 git 执行逻辑

use std::path::{Path, PathBuf};

use egui::Context;
use serde_json::{json, Value};

use super::{
    init_repository, BarAction, Op, Workspace,
};
use crate::command::{self, CommandCall};
use crate::graph_view::ResetKind;
use crate::repo;

impl Workspace {
    /// 在当前工作区执行一条命令调用
    ///
    /// # 参数
    /// - `call`：命令 id 与参数表
    /// - `ctx`：egui 上下文
    ///
    /// # 返回值
    /// 立即类命令返回结果说明或 JSON 字符串；后台 git 任务返回已启动的任务说明；失败返回中文错误
    pub(crate) fn execute_command(
        &mut self,
        call: &CommandCall,
        ctx: &Context,
    ) -> Result<String, String> {
        let id = call.id.as_str();
        if id.starts_with("theme.") || id.starts_with("view.") || id.starts_with("diff.") || id.starts_with("layout.") {
            return self.exec_theme_view(call, ctx);
        }
        if id.starts_with("repo.") || id.starts_with("creds.") {
            return self.exec_repo(call, ctx);
        }
        if id.starts_with("branch.") || id.starts_with("tag.") {
            return self.exec_branch_tag(call, ctx);
        }
        if id.starts_with("commit.") {
            return self.exec_commit(call, ctx);
        }
        if id.starts_with("stage.") || id.starts_with("stash.") || id == "file.discard" {
            return self.exec_stage_stash(call, ctx);
        }
        if id.starts_with("search.") || id.starts_with("compare.") {
            return self.exec_search_compare(call, ctx);
        }
        if id.starts_with("file.") {
            return self.exec_file(call, ctx);
        }
        self.exec_misc(call, ctx)
    }

    /// 解析一行或 JSON 文本命令并在当前工作区执行
    ///
    /// # 参数
    /// - `text`：命令文本或 JSON
    /// - `ctx`：egui 上下文
    ///
    /// # 返回值
    /// 执行结果；若必填参数缺失，返回以「缺少参数：」开头的错误提示
    pub(crate) fn run_command_input(
        &mut self,
        text: &str,
        ctx: &Context,
    ) -> Result<String, String> {
        let call = CommandCall::parse(text)?;
        let missing = call.missing_required();
        if !missing.is_empty() {
            return Err(format!("缺少参数：{}", missing.join("、")));
        }
        self.execute_command(&call, ctx)
    }

    /// 执行外观、主题与面板显隐类命令
    fn exec_theme_view(&mut self, call: &CommandCall, ctx: &Context) -> Result<String, String> {
        match call.id.as_str() {
            "theme.set" => {
                let mode = call.require_str(&["mode", "theme", "value"])?;
                let light = match mode.trim().to_lowercase().as_str() {
                    "light" | "浅色" | "light theme" => true,
                    "dark" | "深色" | "dark theme" => false,
                    other => return Err(format!("未知主题「{other}」，请用 dark/深色 或 light/浅色")),
                };
                self.set_light_theme(light, ctx);
                Ok(format!("已切换为{}主题", if light { "浅色" } else { "深色" }))
            }
            "theme.toggle" => {
                self.apply_bar_action(BarAction::ToggleLightTheme, ctx);
                Ok(if self.light_theme { "已切换为浅色主题" } else { "已切换为深色主题" }.to_string())
            }
            "view.details" => Ok(self.cmd_toggle_flag("show_details", call.bool_arg("state"), BarAction::ToggleDetails, ctx)),
            "view.files" => Ok(self.cmd_toggle_flag("show_files", call.bool_arg("state"), BarAction::ToggleFiles, ctx)),
            "view.cmd_log" => {
                let msg = self.cmd_toggle_flag("show_cmd_log", call.bool_arg("state"), BarAction::ToggleCmdLog, ctx);
                Ok(msg)
            }
            "view.first_parent" => Ok(self.cmd_session_flag("first_parent", call.bool_arg("state"), BarAction::ToggleFirstParent, ctx)?),
            "view.remotes" => Ok(self.cmd_session_flag("remotes", call.bool_arg("state"), BarAction::ToggleRemotes, ctx)?),
            "view.tags" => Ok(self.cmd_session_flag("tags", call.bool_arg("state"), BarAction::ToggleTags, ctx)?),
            "diff.layout" => {
                let next = match call.str_arg(&["mode"]) {
                    None => !self.side_by_side,
                    Some(m) if matches!(m.trim(), "side" | "并排") => true,
                    Some(m) if matches!(m.trim(), "inline" | "行内") => false,
                    Some(other) => return Err(format!("未知差异模式 {other}，请用 side 或 inline")),
                };
                self.side_by_side = next;
                self.save_config();
                Ok(if next { "已切换为并排差异" } else { "已切换为行内差异" }.to_string())
            }
            "layout.reset" => {
                self.apply_bar_action(BarAction::ResetLayout, ctx);
                Ok("已重置面板布局".to_string())
            }
            other => Err(format!("未支持的视图命令：{other}")),
        }
    }

    /// 切换工作区布尔显示开关并保存配置
    ///
    /// # 参数
    /// - `field`：开关字段标识
    /// - `state`：目标显隐状态，None 表示反转当前状态
    /// - `action`：触发切换的界面动作
    /// - `ctx`：egui 上下文
    ///
    /// # 返回值
    /// 切换后的状态说明文本
    fn cmd_toggle_flag(&mut self, field: &str, state: Option<bool>, action: BarAction, ctx: &Context) -> String {
        let cur = match field {
            "show_files" => self.show_files,
            "show_cmd_log" => self.show_cmd_log,
            _ => self.show_details,
        };
        if state.map(|s| s != cur).unwrap_or(true) {
            self.apply_bar_action(action, ctx);
            self.save_config();
        }
        let now = match field {
            "show_files" => self.show_files,
            "show_cmd_log" => self.show_cmd_log,
            _ => self.show_details,
        };
        let label = if field == "show_files" { "文件树面板" } else if field == "show_cmd_log" { "命令历史面板" } else { "更改面板" };
        format!("{label}：{}", if now { "已显示" } else { "已隐藏" })
    }

    /// 切换会话级视图过滤开关并重新加载提交
    ///
    /// # 参数
    /// - `field`：会话开关字段标识
    /// - `state`：目标状态，None 表示切换
    /// - `action`：对应工具栏动作
    /// - `ctx`：egui 上下文
    ///
    /// # 返回值
    /// 成功返回状态说明，未打开仓库返回错误
    fn cmd_session_flag(&mut self, field: &str, state: Option<bool>, action: BarAction, ctx: &Context) -> Result<String, String> {
        let cur = self.session.as_ref().map(|s| match field {
            "first_parent" => s.first_parent_only,
            "remotes" => s.show_remote_branches,
            _ => s.show_tags,
        });
        let Some(cur) = cur else {
            return Err("请先打开一个仓库".to_string());
        };
        if state.map(|s| s != cur).unwrap_or(true) {
            self.apply_bar_action(action, ctx);
        }
        Ok(format!("{field} 显示已切换"))
    }

    /// 执行仓库打开、同步、推送与凭据设置类命令
    fn exec_repo(&mut self, call: &CommandCall, ctx: &Context) -> Result<String, String> {
        match call.id.as_str() {
            "repo.open" => {
                let path = call.require_str(&["path"])?;
                self.open_repo(Path::new(&path), ctx, true);
                if let Some(toast) = self.toast.as_ref().filter(|t| t.error) {
                    return Err(toast.text.clone());
                }
                Ok(format!("已打开或正在打开仓库：{path}"))
            }
            "repo.open_dialog" => {
                self.apply_bar_action(BarAction::OpenDialog, ctx);
                Ok("已弹出目录选择窗口".to_string())
            }
            "repo.open_new_tab_dialog" => Ok("请在新标签弹窗入口选择目录".to_string()),
            "repo.clone" => {
                let url = call.require_str(&["url"])?;
                let dir = call.require_str(&["dir"])?;
                self.start_clone(url, PathBuf::from(&dir), ctx);
                Ok(format!("已开始克隆到 {dir}"))
            }
            "repo.init" => {
                let dir = call.require_str(&["dir"])?;
                init_repository(Path::new(&dir))?;
                self.open_repo(Path::new(&dir), ctx, true);
                Ok(format!("已初始化并打开仓库：{dir}"))
            }
            "repo.refresh" => {
                self.reload_repo();
                Ok("已刷新仓库".to_string())
            }
            "repo.fetch" => self.start_cmd_op(Op::Fetch, "获取远程更新", ctx),
            "repo.pull" => {
                let rebase = matches!(call.str_arg(&["mode"]).as_deref(), Some("rebase"));
                self.start_cmd_op(Op::Pull { rebase }, if rebase { "拉取并变基" } else { "拉取" }, ctx)
            }
            "repo.push" => self.cmd_push(call.bool_arg("force").unwrap_or(false), ctx),
            "repo.status" => self.cmd_status_json(),
            "creds.open" => {
                if self.session.is_none() {
                    return Err("请先打开一个仓库再打开仓库设置".to_string());
                }
                self.apply_bar_action(BarAction::OpenCredentials, ctx);
                Ok("已打开当前仓库的配置与凭据设置".to_string())
            }
            "creds.set_ssh_key" => {
                if self.session.is_none() {
                    return Err("请先打开一个仓库再设置当前仓库的 SSH 私钥".to_string());
                }
                let key = call.str_arg(&["path"]).unwrap_or_default().trim().to_string();
                self.set_repo_ssh_key(if key.is_empty() { None } else { Some(key) });
                Ok("已更新当前仓库的 SSH 私钥设置".to_string())
            }
            other => Err(format!("未支持的仓库命令：{other}")),
        }
    }

    /// 按当前分支与上游信息启动推送操作
    fn cmd_push(&mut self, force: bool, ctx: &Context) -> Result<String, String> {
        let session = self.session.as_ref().ok_or("请先打开一个仓库")?;
        let branch = session.branch_head.clone().ok_or("当前处于分离 HEAD，无法推送，请先切换分支")?;
        let has_upstream = session.upstream.is_some();
        let remote = match session.upstream.as_deref() {
            Some(up) => up.split('/').next().unwrap_or("").to_string(),
            None => session.remotes.first().cloned().unwrap_or_default(),
        };
        self.start_cmd_op(Op::Push { branch, has_upstream, remote, force }, "推送", ctx)
    }

    /// 返回当前工作区状态 JSON
    fn cmd_status_json(&self) -> Result<String, String> {
        let s = self.session.as_ref().ok_or("请先打开一个仓库")?;
        let changes: Vec<Value> = s.status.iter().map(|c| {
            json!({
                "path": c.path,
                "staged": c.staged,
                "unstaged": c.unstaged,
                "untracked": c.untracked,
                "conflicted": c.conflicted,
            })
        }).collect();
        let v = json!({
            "root": s.root.display().to_string(),
            "branch": s.branch_head,
            "head": s.head_commit,
            "upstream": s.upstream,
            "operation": s.operation,
            "changes": changes,
        });
        Ok(v.to_string())
    }

    /// 执行分支与标签类命令
    fn exec_branch_tag(&mut self, call: &CommandCall, ctx: &Context) -> Result<String, String> {
        match call.id.as_str() {
            "branch.checkout" => {
                let name = call.require_str(&["name"])?;
                self.start_cmd_op(Op::CheckoutBranch(name), "检出分支", ctx)
            }
            "branch.checkout_commit" => {
                let hash = call.require_str(&["hash"])?;
                self.start_cmd_op(Op::CheckoutCommit(hash), "检出提交", ctx)
            }
            "branch.checkout_remote" => self.cmd_checkout_remote(call, ctx),
            "branch.create" => {
                let name = call.require_str(&["name"])?;
                let at = call.str_arg(&["at"]).unwrap_or_default();
                let checkout = call.bool_arg("checkout").unwrap_or(true);
                self.start_cmd_op(Op::CreateBranch { name, at, checkout }, "新建分支", ctx)
            }
            "branch.delete" => {
                let name = call.require_str(&["name"])?;
                self.start_cmd_op(Op::DeleteBranch(name), "删除分支", ctx)
            }
            "branch.rename" => {
                let old = call.require_str(&["old", "name"])?;
                let new = call.require_str(&["new"])?;
                self.start_cmd_op(Op::RenameBranch { old, new }, "重命名分支", ctx)
            }
            "branch.merge" => {
                let target = call.require_str(&["target", "name"])?;
                let mode = call.str_arg(&["mode"]).unwrap_or_default();
                let no_ff = mode == "no_ff";
                let squash = mode == "squash";
                self.start_cmd_op(Op::Merge { target, no_ff, squash }, "合并", ctx)
            }
            "branch.list" => self.cmd_branch_list(),
            "tag.create" => {
                let name = call.require_str(&["name"])?;
                let at = call.str_arg(&["at"]).unwrap_or_default();
                let message = call.str_arg(&["message"]).unwrap_or_default();
                self.start_cmd_op(Op::CreateTag { name, at, message }, "新建标签", ctx)
            }
            "tag.delete" => {
                let name = call.require_str(&["name"])?;
                self.start_cmd_op(Op::DeleteTag(name), "删除标签", ctx)
            }
            "tag.list" => self.cmd_tag_list(),
            other => Err(format!("未支持的分支/标签命令：{other}")),
        }
    }

    /// 检出远程分支到本地分支
    fn cmd_checkout_remote(&mut self, call: &CommandCall, ctx: &Context) -> Result<String, String> {
        let remote_branch = call.require_str(&["remote_branch", "name"])?;
        let session = self.session.as_ref().ok_or("请先打开一个仓库")?;
        let local = call.str_arg(&["local"]).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
            repo::local_name_of_remote(&remote_branch, &session.remotes)
        });
        self.start_cmd_op(Op::CheckoutRemote { remote_branch, local }, "检出远程分支", ctx)
    }

    /// 返回本地与远程分支列表 JSON
    fn cmd_branch_list(&self) -> Result<String, String> {
        let s = self.session.as_ref().ok_or("请先打开一个仓库")?;
        let locals: Vec<Value> = s.branch_refs.iter().map(|(name, hash)| {
            json!({ "name": name, "hash": hash, "is_head": s.branch_head.as_deref() == Some(name.as_str()) })
        }).collect();
        let remotes: Vec<Value> = s.remote_branches.iter().map(|(name, hash)| {
            json!({ "name": name, "hash": hash })
        }).collect();
        Ok(json!({ "current": s.branch_head, "local": locals, "remote": remotes }).to_string())
    }

    /// 返回标签列表 JSON
    fn cmd_tag_list(&self) -> Result<String, String> {
        let s = self.session.as_ref().ok_or("请先打开一个仓库")?;
        let tags: Vec<Value> = s.tag_refs.iter().map(|(name, hash)| json!({ "name": name, "hash": hash })).collect();
        Ok(json!(tags).to_string())
    }

    /// 执行提交、拣选、回退、变基与提交查询类命令
    fn exec_commit(&mut self, call: &CommandCall, ctx: &Context) -> Result<String, String> {
        match call.id.as_str() {
            "commit.create" => {
                let message = call.require_str(&["message"])?;
                let amend = call.bool_arg("amend").unwrap_or(false);
                if call.bool_arg("all").unwrap_or(false) {
                    let root = self.session.as_ref().map(|s| s.root.clone()).ok_or("请先打开一个仓库")?;
                    repo::git(&root, &["add", "-A"])?;
                }
                self.start_cmd_op(Op::Commit { message, amend }, "提交", ctx)
            }
            "commit.amend_message" => {
                let message = call.require_str(&["message"])?;
                let hash = call.str_arg(&["hash"]).filter(|s| !s.is_empty()).or_else(|| {
                    self.session.as_ref().and_then(|s| s.head_commit.clone())
                }).ok_or("缺少 hash 参数且当前仓库没有 HEAD")?;
                self.apply_commit_message_edit(&hash, message, ctx)?;
                Ok(format!("已开始修改提交 {} 的说明", crate::format::short_hash(&hash)))
            }
            "commit.select" => {
                let hash = call.require_str(&["hash"])?;
                self.select_commit(&hash, true);
                Ok(format!("已选中提交 {hash}"))
            }
            "commit.cherry_pick" => {
                let hash = call.require_str(&["hash"])?;
                self.start_cmd_op(Op::CherryPick(hash), "拣选提交", ctx)
            }
            "commit.revert" => {
                let hash = call.require_str(&["hash"])?;
                self.start_cmd_op(Op::Revert(hash), "回退提交", ctx)
            }
            "commit.reset" => {
                let hash = call.require_str(&["hash"])?;
                let kind = match call.str_arg(&["mode"]).as_deref() {
                    Some("soft") => ResetKind::Soft,
                    Some("hard") => ResetKind::Hard,
                    _ => ResetKind::Mixed,
                };
                self.start_cmd_op(Op::Reset { hash, kind }, "重置", ctx)
            }
            "commit.rebase" => {
                let base = call.require_str(&["base"])?;
                self.start_cmd_op(Op::Rebase(base), "变基", ctx)
            }
            "commit.list" => self.cmd_commit_list(call),
            "commit.detail" => self.cmd_commit_detail(call),
            other => Err(format!("未支持的提交命令：{other}")),
        }
    }

    /// 查询匹配关键字的提交列表 JSON
    fn cmd_commit_list(&self, call: &CommandCall) -> Result<String, String> {
        let s = self.session.as_ref().ok_or("请先打开一个仓库")?;
        let q = call.str_arg(&["query"]).unwrap_or_default().trim().to_lowercase();
        let limit = call.int_arg("limit").unwrap_or(20).min(200);
        let list: Vec<Value> = s.commits.iter().filter(|c| {
            q.is_empty()
                || c.hash.to_lowercase().contains(&q)
                || c.message.to_lowercase().contains(&q)
                || c.author.to_lowercase().contains(&q)
                || c.heads.iter().any(|h| h.to_lowercase().contains(&q))
        }).take(limit).map(|c| {
            json!({
                "hash": c.hash,
                "short_hash": crate::format::short_hash(&c.hash),
                "message": c.message,
                "author": c.author,
                "date": c.date,
                "heads": c.heads,
                "is_head": s.head_commit.as_deref() == Some(c.hash.as_str()),
            })
        }).collect();
        Ok(json!(list).to_string())
    }

    /// 查询指定提交的详情与改动文件 JSON
    fn cmd_commit_detail(&self, call: &CommandCall) -> Result<String, String> {
        let s = self.session.as_ref().ok_or("请先打开一个仓库")?;
        let hash = call.str_arg(&["hash"]).filter(|s| !s.is_empty())
            .or_else(|| self.selected.clone())
            .or_else(|| s.head_commit.clone())
            .ok_or("请指定 hash 参数")?;
        let d = s.commit_details(&hash)?;
        let files: Vec<Value> = d.file_changes.iter().map(|f| {
            json!({
                "path": repo::display_path(f),
                "kind": f.kind.to_string(),
                "additions": f.additions,
                "deletions": f.deletions,
            })
        }).collect();
        Ok(json!({
            "hash": d.hash,
            "parents": d.parents,
            "author": d.author,
            "author_date": d.author_date,
            "body": d.body,
            "is_head": s.head_commit.as_deref() == Some(d.hash.as_str()),
            "files": files,
        }).to_string())
    }

    /// 执行暂存、放弃更改与储藏类命令
    fn exec_stage_stash(&mut self, call: &CommandCall, ctx: &Context) -> Result<String, String> {
        match call.id.as_str() {
            "stage.add" => {
                let path = call.str_arg(&["path"]).unwrap_or_default();
                if path.is_empty() || path == "all" || path == "." {
                    self.start_cmd_op(Op::StageAll, "暂存全部", ctx)
                } else {
                    self.start_cmd_op(Op::Stage(path), "暂存文件", ctx)
                }
            }
            "stage.remove" => {
                let path = call.str_arg(&["path"]).unwrap_or_default();
                if path.is_empty() || path == "all" || path == "." {
                    self.start_cmd_op(Op::UnstageAll, "取消暂存全部", ctx)
                } else {
                    self.start_cmd_op(Op::Unstage(path), "取消暂存", ctx)
                }
            }
            "file.discard" => {
                let path = call.require_str(&["path"])?;
                let untracked = self.session.as_ref()
                    .and_then(|s| s.status.iter().find(|c| c.path == path || c.path.ends_with(&path)))
                    .map(|c| c.untracked)
                    .unwrap_or(false);
                self.start_cmd_op(Op::Discard { path, untracked }, "放弃更改", ctx)
            }
            "stash.push" => self.start_cmd_op(Op::StashPush, "保存暂存", ctx),
            "stash.apply" => {
                let sel = call.str_arg(&["selector"]).unwrap_or_else(|| "stash@{0}".to_string());
                self.start_cmd_op(Op::StashApply(sel), "应用暂存", ctx)
            }
            "stash.pop" => {
                let sel = call.str_arg(&["selector"]).unwrap_or_else(|| "stash@{0}".to_string());
                self.start_cmd_op(Op::StashPop(sel), "弹出暂存", ctx)
            }
            "stash.drop" => {
                let sel = call.str_arg(&["selector"]).unwrap_or_else(|| "stash@{0}".to_string());
                self.start_cmd_op(Op::StashDrop(sel), "删除暂存", ctx)
            }
            other => Err(format!("未支持的暂存/储藏命令：{other}")),
        }
    }

    /// 执行过滤与提交比较类命令
    fn exec_search_compare(&mut self, call: &CommandCall, _ctx: &Context) -> Result<String, String> {
        match call.id.as_str() {
            "search.commits" => {
                self.filter = call.str_arg(&["query"]).unwrap_or_default();
                self.rebuild_rows();
                if !self.rows.is_empty() {
                    self.scroll_to_row = Some(0);
                }
                Ok(format!("提交过滤条件已设为「{}」，命中 {} 行", self.filter, self.rows.len()))
            }
            "compare.set_base" => {
                let hash = call.require_str(&["hash"])?;
                self.set_compare_base(hash);
                Ok("已设置比较基准 A".to_string())
            }
            "compare.with_base" => {
                let target = call.require_str(&["target", "hash"])?;
                if self.compare_base.is_none() {
                    return Err("尚未设置比较基准 A，请先执行 compare.set_base".to_string());
                }
                self.compare_with_base(target);
                Ok("已打开与基准 A 的比较视图".to_string())
            }
            "compare.diff" => {
                let base = call.require_str(&["base"])?;
                let target = call.require_str(&["target"])?;
                if base == target {
                    return Err("不能把同一个提交与自身比较".to_string());
                }
                self.start_compare(base, target);
                Ok("已打开两提交比较视图".to_string())
            }
            "compare.clear" => {
                self.clear_compare_base();
                self.exit_compare_view();
                Ok("已清除比较状态".to_string())
            }
            other => Err(format!("未支持的搜索/比较命令：{other}")),
        }
    }

    /// 执行文件查看与编辑类命令
    fn exec_file(&mut self, call: &CommandCall, ctx: &Context) -> Result<String, String> {
        match call.id.as_str() {
            "file.open" => {
                let path = call.require_str(&["path"])?;
                self.open_file_viewer(&path);
                if self.file_viewers.iter().any(|e| e.path == path) {
                    Ok(format!("已在文件内容标签中打开 {path}"))
                } else {
                    let msg = self.toast.as_ref().map(|t| t.text.clone()).unwrap_or_else(|| "打开失败".into());
                    Err(msg)
                }
            }
            "file.close" => {
                let path = call.str_arg(&["path"]).filter(|s| !s.is_empty())
                    .or_else(|| self.file_viewer_active.clone())
                    .ok_or("没有可关闭的文件内容标签")?;
                self.request_close_viewer(&path);
                Ok(format!("已请求关闭文件标签 {path}"))
            }
            "file.diff" => {
                let path = call.require_str(&["path"])?;
                self.open_worktree_diff(&path);
                Ok(format!("已打开 {path} 的工作区差异"))
            }
            "file.edit" => {
                let path = call.require_str(&["path"])?;
                self.open_file_editor(&path);
                Ok(format!("已打开文件编辑缓冲 {path}"))
            }
            "file.save" => {
                self.save_active_editor(ctx);
                if let Some(toast) = self.toast.as_ref().filter(|t| t.error) {
                    return Err(toast.text.clone());
                }
                Ok("已保存当前编辑文件".to_string())
            }
            "file.resolve" => {
                let path = call.require_str(&["path"])?;
                let content = call.str_arg(&["content"]).unwrap_or_default();
                self.start_cmd_op(Op::ResolveFile { path, content }, "保存并暂存冲突解决", ctx)
            }
            other => Err(format!("未支持的文件命令：{other}")),
        }
    }

    /// 执行继续/中止操作、命令历史查询、元命令与系统动作
    fn exec_misc(&mut self, call: &CommandCall, ctx: &Context) -> Result<String, String> {
        match call.id.as_str() {
            "operation.continue" => self.cmd_continue_or_abort(true, ctx),
            "operation.abort" => self.cmd_continue_or_abort(false, ctx),
            "cmd_log.list" => Ok(self.cmd_log_history_json(call)),
            "cmd_log.clear" => {
                let all_repos = call.bool_arg("all").unwrap_or(false);
                let msg = if !all_repos {
                    if let Some(session) = &self.session {
                        let root = session.root.clone();
                        crate::cmd_log::clear_repo(&root);
                        "已清空当前仓库的命令历史记录"
                    } else {
                        crate::cmd_log::clear();
                        "已清空全部仓库的命令历史记录"
                    }
                } else {
                    crate::cmd_log::clear();
                    "已清空全部仓库的命令历史记录"
                };
                self.cmd_log_selected = None;
                Ok(msg.to_string())
            }
            "command.run" => {
                let text = call.require_str(&["text"])?;
                match self.run_command_input(&text, ctx) {
                    Ok(msg) if msg.starts_with('{') || msg.starts_with('[') => Ok(msg),
                    Ok(msg) => Ok(json!({ "ok": true, "result": msg }).to_string()),
                    Err(err) => Ok(json!({ "ok": false, "error": err }).to_string()),
                }
            }
            "command.list" => Ok(command::catalog_json()),
            "app.about" => {
                self.about = true;
                Ok("已打开关于弹窗".to_string())
            }
            "app.quit" => {
                self.apply_bar_action(BarAction::Quit, ctx);
                Ok("已发送退出命令".to_string())
            }
            other => Err(format!("未知命令：{other}")),
        }
    }

    /// 继续或中止当前暂停的合并、变基等操作
    fn cmd_continue_or_abort(&mut self, is_continue: bool, ctx: &Context) -> Result<String, String> {
        let op_kind = self.session.as_ref().and_then(|s| s.operation)
            .ok_or("当前没有进行中的 merge / rebase / cherry-pick / revert 操作")?;
        if is_continue {
            self.start_cmd_op(Op::ContinueOperation(op_kind), "继续操作", ctx)
        } else {
            self.start_cmd_op(Op::AbortOperation(op_kind), "中止操作", ctx)
        }
    }

    /// 返回命令历史记录 JSON（每条输出截断至 4000 字符防止过大）
    fn cmd_log_history_json(&self, call: &CommandCall) -> String {
        let limit = call.int_arg("limit").unwrap_or(20).min(100);
        let q = call.str_arg(&["query"]).unwrap_or_default().trim().to_lowercase();
        let only_failed = call.bool_arg("only_failed").unwrap_or(false);
        let include_queries = call.bool_arg("include_queries").unwrap_or(false);
        let all_repos = call.bool_arg("all_repos").unwrap_or(false);
        let root = self.session.as_ref().map(|s| s.root.as_path());
        let items: Vec<Value> = crate::cmd_log::snapshot().into_iter()
            .filter(|rec| (all_repos || root.map(|r| rec.matches_repo(r)).unwrap_or(true)) && rec.matches(&q, only_failed, !include_queries))
            .take(limit)
            .map(|rec| {
                let mut output = rec.combined_output();
                if output.chars().count() > 4000 {
                    output = output.chars().take(4000).collect();
                    output.push_str("\n...（输出已截断）");
                }
                let kind = if rec.kind == crate::cmd_log::CmdKind::Query {
                    "query"
                } else {
                    "action"
                };
                json!({
                    "id": rec.id,
                    "summary": rec.summary,
                    "command": rec.command_text,
                    "kind": kind,
                    "cwd": rec.cwd.as_ref().map(|p| p.to_string_lossy().to_string()),
                    "ok": rec.ok,
                    "code": rec.code,
                    "duration_ms": rec.duration_ms,
                    "output": output,
                })
            }).collect();
        json!(items).to_string()
    }

    /// 启动后台 git 操作并统一检查忙状态与仓库是否已打开
    fn start_cmd_op(&mut self, op: Op, label: &str, ctx: &Context) -> Result<String, String> {
        if self.session.is_none() {
            return Err(format!("请先打开一个仓库再执行「{label}」"));
        }
        if self.busy.is_some() {
            return Err(format!("已有任务正在执行，请稍候再执行「{label}」"));
        }
        self.start_op(op, label, ctx);
        ctx.request_repaint();
        Ok(format!("已提交后台任务：{label}"))
    }
}

impl super::GitGraphApp {
    /// 在顶层应用执行命令：优先处理标签页级命令，其余交给当前激活工作区
    ///
    /// # 参数
    /// - `call`：命令调用
    /// - `ctx`：egui 上下文
    ///
    /// # 返回值
    /// 命令执行结果
    pub(crate) fn execute_command(&mut self, call: &CommandCall, ctx: &Context) -> Result<String, String> {
        if self.workspaces.is_empty() {
            let ws = self.new_empty_workspace();
                self.workspaces.push(ws);
        }
        self.active = self.active.min(self.workspaces.len() - 1);
        match call.id.as_str() {
            "tab.list" => Ok(self.cmd_tab_list()),
            "tab.switch" => self.cmd_tab_switch(call, ctx),
            "tab.close" => {
                let index = call.int_arg("index").unwrap_or(self.active);
                if index >= self.workspaces.len() {
                    return Err(format!("标签序号 {index} 超出范围（共 {} 个标签）", self.workspaces.len()));
                }
                self.close_tab(index, ctx);
                Ok(format!("已关闭标签 {index}"))
            }
            "tab.new" => {
                let ws = self.new_empty_workspace();
                self.workspaces.push(ws);
                self.active = self.workspaces.len() - 1;
                self.save_session_config();
                ctx.request_repaint();
                Ok(format!("已新建空白标签（序号 {}）", self.active))
            }
            "repo.open_new_tab_dialog" => {
                self.open_repo_dialog_new_tab(ctx);
                Ok("已在新标签入口弹出目录选择窗口".to_string())
            }
            "repo.open" if call.bool_arg("new_tab").unwrap_or(false) => {
                let path = call.require_str(&["path"])?;
                self.open_repo_tab(Path::new(&path), ctx, true);
                Ok(format!("已在新标签打开仓库：{path}"))
            }
            _ => {
                let active = self.active;
                self.workspaces[active].execute_command(call, ctx)
            }
        }
    }

    /// 返回所有打开标签的 JSON 列表
    fn cmd_tab_list(&self) -> String {
        let items: Vec<Value> = self.workspaces.iter().enumerate().map(|(i, ws)| {
            let path = ws.session.as_ref().map(|s| s.root.display().to_string());
            json!({
                "index": i,
                "title": ws.tab_title(),
                "path": path,
                "active": i == self.active,
                "branch": ws.session.as_ref().and_then(|s| s.branch_head.clone()),
            })
        }).collect();
        json!(items).to_string()
    }

    /// 按序号或路径切换激活标签
    fn cmd_tab_switch(&mut self, call: &CommandCall, ctx: &Context) -> Result<String, String> {
        if let Some(index) = call.int_arg("index") {
            if index >= self.workspaces.len() {
                return Err(format!("标签序号 {index} 超出范围（共 {} 个标签）", self.workspaces.len()));
            }
            self.switch_to(index, ctx);
            return Ok(format!("已切换到标签 {index}"));
        }
        let path = call.require_str(&["path"])?;
        let norm = path.replace('/', "\\").trim_end_matches('\\').to_lowercase();
        let index = self.workspaces.iter().position(|ws| {
            ws.session.as_ref().map(|s| {
                let p = s.root.display().to_string().replace('/', "\\").to_lowercase();
                p == norm
            }).unwrap_or(false)
        }).ok_or_else(|| format!("没有打开路径为 {path} 的标签页"))?;
        self.switch_to(index, ctx);
        Ok(format!("已切换到路径为 {path} 的标签 {index}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{test_repo, TestConfigDirGuard};
    use crate::repo::RepoSession;

    /// 主题与面板开关命令可在无仓库工作区直接生效
    #[test]
    fn workspace_theme_and_panel_commands_work_without_repo() {
        let _guard = TestConfigDirGuard::new("cmd_theme_view");
        let ctx = Context::default();
        crate::theme::apply_theme(&ctx, false);
        let mut ws = Workspace::from_shared(41, Vec::new(), true, true, false, None, None);
        let msg = ws.run_command_input("主题 浅色", &ctx).unwrap();
        assert!(msg.contains("浅色"));
        assert!(ws.light_theme && crate::theme::is_light_mode());

        ws.execute_command(&CommandCall::from_line("theme.set dark").unwrap(), &ctx).unwrap();
        assert!(!ws.light_theme);

        ws.execute_command(&CommandCall::from_line("view.details false").unwrap(), &ctx).unwrap();
        assert!(!ws.show_details);
        ws.execute_command(&CommandCall::from_line("view.cmd_log true").unwrap(), &ctx).unwrap();
        assert!(ws.show_cmd_log);
        assert_eq!(ws.run_command_input("branch.checkout main", &ctx).unwrap_err(), "请先打开一个仓库再执行「检出分支」");
        crate::theme::apply_theme(&ctx, false);
    }

    /// 在真实临时仓库中验证分支、提交、状态查询与缺失参数提示命令
    #[test]
    fn repo_commands_checkout_commit_and_query_status() {
        let _guard = TestConfigDirGuard::new("cmd_repo_ops");
        let dir = test_repo("cmd_exec");
        std::fs::write(dir.join("a.txt"), "base\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "init"]).unwrap();

        let ctx = Context::default();
        let mut ws = Workspace::from_shared(42, Vec::new(), true, true, false, None, None);
        ws.session = Some(RepoSession::open(&dir).unwrap());

        let err = ws.run_command_input("branch.checkout", &ctx).unwrap_err();
        assert!(err.starts_with("缺少参数："), "{err}");

        ws.run_command_input("branch.create feat_ai", &ctx).unwrap();
        wait_not_busy(&mut ws);
        assert_eq!(ws.session.as_ref().unwrap().branch_head.as_deref(), Some("feat_ai"));

        ws.run_command_input("branch.checkout main", &ctx).unwrap();
        wait_not_busy(&mut ws);
        ws.run_command_input("branch.checkout feat_ai", &ctx).unwrap();
        wait_not_busy(&mut ws);
        let mut first = CommandCall::from_line("commit.create 第一笔命令提交").unwrap();
        first.args.insert("all".into(), json!(true));
        ws.execute_command(&first, &ctx).unwrap();
        wait_not_busy(&mut ws);

        std::fs::write(dir.join("b.txt"), "second\n").unwrap();
        let mut second = CommandCall::from_line("commit.create 自动暂存并提交").unwrap();
        second.args.insert("all".into(), json!(true));
        ws.execute_command(&second, &ctx).unwrap();
        wait_not_busy(&mut ws);

        let status_json = ws.execute_command(&CommandCall::simple("repo.status"), &ctx).unwrap();
        let parsed: Value = serde_json::from_str(&status_json).unwrap();
        assert_eq!(parsed["branch"], "feat_ai");
        assert!(parsed["changes"].as_array().unwrap().is_empty());

        let log_json = ws.execute_command(&CommandCall::from_line("commit.list 自动暂存 5").unwrap(), &ctx).unwrap();
        assert!(log_json.contains("自动暂存并提交"));

        ws.execute_command(&CommandCall::from_line("branch.checkout main").unwrap(), &ctx).unwrap();
        wait_not_busy(&mut ws);
        assert_eq!(ws.session.as_ref().unwrap().branch_head.as_deref(), Some("main"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 等待工作区后台任务完成并刷新状态，模拟 UI 帧轮询
    fn wait_not_busy(ws: &mut Workspace) {
        let ctx = Context::default();
        for _ in 0..300 {
            ws.poll_job(&ctx);
            if ws.busy.is_none() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("后台任务超时未完成");
    }

    /// 顶层标签页命令支持列出、切换、新建与关闭
    #[test]
    fn app_tab_commands_list_switch_and_close() {
        let _guard = TestConfigDirGuard::new("cmd_tabs");
        let ctx = Context::default();
        let mut app = crate::app::GitGraphApp::from_config(None);
        app.execute_command(&CommandCall::simple("tab.new"), &ctx).unwrap();
        assert_eq!(app.workspaces.len(), 2);
        app.execute_command(&CommandCall::from_line("tab.switch 0").unwrap(), &ctx).unwrap();
        assert_eq!(app.active, 0);
        app.execute_command(&CommandCall::from_line("tab.close 1").unwrap(), &ctx).unwrap();
        assert_eq!(app.workspaces.len(), 1);
    }
}
