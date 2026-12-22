//! Application state, layout and all panels: menu bar, toolbar, sidebar with refs, the commit
//! graph, the commit details / diff pane, modals, toasts and the background git job runner.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, CornerRadius, FontFamily, FontId, Id, Layout, Margin, Pos2, Rect,
    RichText, ScrollArea, Sense, Stroke, Ui, Vec2,
};

use crate::conflict::{self, Choice, Segment};
use crate::creds;
use crate::diff::{self, parse_diff, DiffKind, DiffLine, SideRow, MAX_DIFF_LINES};
use crate::format;
use crate::graph_view::{self, fit_text, GraphAction, ResetKind};
use crate::rebase::{self, RebaseAction, RebaseItem};
use crate::repo::{self, CommitDetails, RepoSession, UNCOMMITTED};
use crate::theme;

/* ============================================================================================
 * Git operations
 * ========================================================================================== */

/// A single write / network operation executed on a worker thread.
enum Op {
    CheckoutBranch(String),
    CheckoutCommit(String),
    CheckoutRemote { remote_branch: String, local: String },
    CreateBranch { name: String, at: String, checkout: bool },
    CreateTag { name: String, at: String },
    DeleteBranch(String),
    DeleteTag(String),
    Merge(String),
    CherryPick(String),
    Revert(String),
    Reset { hash: String, kind: ResetKind },
    StashPush,
    StashApply(String),
    StashPop(String),
    StashDrop(String),
    Fetch,
    Pull,
    Push { branch: String, has_upstream: bool, remote: String },
    Stage(String),
    Unstage(String),
    Discard { path: String, untracked: bool },
    StageAll,
    UnstageAll,
    Commit { message: String, amend: bool },
    /// Interactive rebase: replay `items` (oldest first) on top of `base`.
    InteractiveRebase { base: String, items: Vec<RebaseItem> },
    /// Resume a paused merge / rebase / cherry-pick / revert once conflicts are resolved.
    ContinueOperation(&'static str),
    /// Abort a paused merge / rebase / cherry-pick / revert.
    AbortOperation(&'static str),
    /// Writes the resolved content of a conflicted file and stages it.
    ResolveFile { path: String, content: String },
}

/// Path of this executable when git re-invokes it as a sequence/commit editor.
fn editor_exe() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

#[cfg(test)]
fn execute_op(root: &Path, op: Op) -> Result<String, String> {
    execute_op_env(root, op, &[])
}

/// Extra, actionable Chinese guidance appended to common git network / authentication failures.
fn git_error_hint(stderr: &str) -> &'static str {
    let lower = stderr.to_ascii_lowercase();
    const NETWORK: &[&str] = &[
        "connection was reset",
        "recv failure",
        "send failure",
        "failed to connect",
        "connection timed out",
        "operation timed out",
        "could not resolve host",
        "failed to receive handshake",
        "empty reply from server",
        "network is unreachable",
        "connection refused",
        "proxy connect",
        "ssl_connect",
        "ssl_error",
        "gnutls",
        "openssl",
        "tls",
    ];
    if NETWORK.iter().any(|needle| lower.contains(needle)) {
        return "。看起来是网络连不上远程主机：可打开「设置 → 身份、远程、分支跟踪与凭据…」在「Git 网络代理」填写本机代理（如 http://127.0.0.1:7890），或把该远程转为 SSH 后重试";
    }
    const AUTH: &[&str] = &[
        "authentication failed",
        "could not read username",
        "permission denied",
        "returned error: 401",
        "returned error: 403",
        "returned error: 407",
        "support for password authentication was removed",
        "terminal prompts disabled",
    ];
    if AUTH.iter().any(|needle| lower.contains(needle)) {
        return "。认证失败：HTTPS 推送需用访问令牌（或 credential.helper），也可在「设置 → 身份、远程、分支跟踪与凭据…」选择 SSH 密钥并把远程转为 SSH";
    }
    ""
}

fn execute_op_env(root: &Path, op: Op, envs: &[(&str, &str)]) -> Result<String, String> {
    let git = |root: &Path, args: &[&str]| repo::git_env(root, args, envs);
    match op {
        Op::CheckoutBranch(name) => {
            git(root, &["checkout", name.as_str()])?;
            Ok(format!("已切换到分支 {name}"))
        }
        Op::CheckoutCommit(hash) => {
            git(root, &["checkout", "--detach", hash.as_str()])?;
            Ok(format!("已检出提交 {}（分离 HEAD）", format::short_hash(&hash)))
        }
        Op::CheckoutRemote { remote_branch, local } => {
            git(
                root,
                &["checkout", "-b", local.as_str(), "--track", remote_branch.as_str()],
            )?;
            Ok(format!("已基于 {remote_branch} 创建并检出本地分支 {local}"))
        }
        Op::CreateBranch { name, at, checkout } => {
            if checkout {
                if at.is_empty() {
                    git(root, &["checkout", "-b", name.as_str()])?;
                } else {
                    git(root, &["checkout", "-b", name.as_str(), at.as_str()])?;
                }
                Ok(format!("已创建并检出分支 {name}"))
            } else {
                if at.is_empty() {
                    git(root, &["branch", name.as_str()])?;
                } else {
                    git(root, &["branch", name.as_str(), at.as_str()])?;
                }
                Ok(format!("已创建分支 {name}"))
            }
        }
        Op::CreateTag { name, at } => {
            if at.is_empty() {
                git(root, &["tag", name.as_str()])?;
            } else {
                git(root, &["tag", name.as_str(), at.as_str()])?;
            }
            Ok(format!("已创建标签 {name}"))
        }
        Op::DeleteBranch(name) => {
            git(root, &["branch", "-D", name.as_str()])?;
            Ok(format!("已删除分支 {name}"))
        }
        Op::DeleteTag(name) => {
            git(root, &["tag", "-d", name.as_str()])?;
            Ok(format!("已删除标签 {name}"))
        }
        Op::Merge(target) => {
            git(root, &["merge", target.as_str()]).map_err(|e| format!("合并未能完成：{e}"))?;
            Ok("合并完成".to_string())
        }
        Op::CherryPick(hash) => {
            git(root, &["cherry-pick", hash.as_str()])
                .map_err(|e| format!("cherry-pick 未能完成（可能存在冲突）：{e}"))?;
            Ok(format!("已拣选提交 {}", format::short_hash(&hash)))
        }
        Op::Revert(hash) => {
            git(root, &["revert", "--no-edit", hash.as_str()])
                .map_err(|e| format!("revert 未能完成（可能存在冲突）：{e}"))?;
            Ok(format!("已回退提交 {}", format::short_hash(&hash)))
        }
        Op::Reset { hash, kind } => {
            let flag = match kind {
                ResetKind::Soft => "--soft",
                ResetKind::Mixed => "--mixed",
                ResetKind::Hard => "--hard",
            };
            git(root, &["reset", flag, hash.as_str()])?;
            Ok(format!("已重置到提交 {}", format::short_hash(&hash)))
        }
        Op::StashPush => {
            let out = git(
                root,
                &["stash", "push", "-u", "-m", "Git Graph Studio 暂存"],
            )?;
            if out.contains("No local changes") {
                Ok("没有需要暂存的更改".to_string())
            } else {
                Ok("已把当前更改存入暂存区".to_string())
            }
        }
        Op::StashApply(selector) => {
            git(root, &["stash", "apply", selector.as_str()])
                .map_err(|e| format!("应用暂存 {selector} 失败（可能存在冲突）：{e}"))?;
            Ok(format!("已应用 {selector}"))
        }
        Op::StashPop(selector) => {
            git(root, &["stash", "pop", selector.as_str()])
                .map_err(|e| format!("弹出暂存 {selector} 失败（可能存在冲突）：{e}"))?;
            Ok(format!("已弹出 {selector}"))
        }
        Op::StashDrop(selector) => {
            git(root, &["stash", "drop", selector.as_str()])?;
            Ok(format!("已删除暂存 {selector}"))
        }
        Op::Fetch => {
            git(root, &["fetch", "--all", "--prune"])
                .map_err(|e| format!("{e}{}", git_error_hint(&e)))?;
            Ok("已获取远程更新".to_string())
        }
        Op::Pull => {
            git(root, &["pull"]).map_err(|e| format!("{e}{}", git_error_hint(&e)))?;
            Ok("拉取完成".to_string())
        }
        Op::Push { branch, has_upstream, remote } => {
            if has_upstream {
                git(root, &["push"]).map_err(|e| format!("{e}{}", git_error_hint(&e)))?;
            } else if remote.is_empty() {
                return Err("这个仓库没有配置远程（remote），无法推送".to_string());
            } else {
                git(root, &["push", "-u", remote.as_str(), branch.as_str()]).map_err(|e| {
                    format!(
                        "已尝试推送并设置 {remote}/{branch}：{e}{}",
                        git_error_hint(&e)
                    )
                })?;
            }
            Ok("推送完成".to_string())
        }
        Op::Stage(path) => {
            git(root, &["add", "--", path.as_str()])?;
            Ok(format!("已暂存 {path}"))
        }
        Op::Unstage(path) => {
            if git(root, &["reset", "-q", "HEAD", "--", path.as_str()]).is_err() {
                git(root, &["rm", "--cached", "-q", "--", path.as_str()])?;
            }
            Ok(format!("已取消暂存 {path}"))
        }
        Op::Discard { path, untracked } => {
            if untracked {
                let full = root.join(&path);
                if full.is_dir() {
                    std::fs::remove_dir_all(&full).map_err(|e| format!("删除目录失败：{e}"))?;
                } else if full.exists() {
                    std::fs::remove_file(&full).map_err(|e| format!("删除文件失败：{e}"))?;
                }
                Ok(format!("已删除未跟踪的 {path}"))
            } else {
                git(root, &["checkout", "--", path.as_str()])?;
                Ok(format!("已放弃对 {path} 的更改"))
            }
        }
        Op::StageAll => {
            git(root, &["add", "-A"])?;
            Ok("已暂存全部更改".to_string())
        }
        Op::UnstageAll => {
            if git(root, &["reset", "-q", "HEAD", "--", "."]).is_err() {
                let _ = git(root, &["rm", "-r", "--cached", "-q", "--", "."]);
            }
            Ok("已取消暂存全部更改".to_string())
        }
        Op::Commit { message, amend } => {
            let message = message.trim().to_string();
            if message.is_empty() {
                return Err("提交信息不能为空".to_string());
            }
            let mut args: Vec<&str> = vec!["commit", "-m", message.as_str()];
            if amend {
                args.push("--amend");
            }
            git(root, &args).map_err(|e| {
                if e.contains("nothing to commit") || e.contains("nothing added to commit") {
                    "没有已暂存的更改可以提交（先暂存文件）".to_string()
                } else {
                    format!("提交失败：{e}")
                }
            })?;
            let subject = message.lines().next().unwrap_or("").to_string();
            let subject: String = subject.chars().take(48).collect();
            Ok(format!("已提交：{subject}"))
        }
        Op::InteractiveRebase { base, items } => {
            rebase::validate(&items)?;
            let exe = editor_exe().ok_or_else(|| "无法定位当前程序路径，不能启动交互式 rebase".to_string())?;
            let dir = rebase::scratch_dir()?;
            let (todo, messages) = rebase::build_todo(&items, &dir);
            let plan = dir.join("todo.txt");
            std::fs::write(&plan, &todo).map_err(|e| format!("无法写入 rebase 计划：{e}"))?;
            for (name, content) in &messages {
                std::fs::write(dir.join(name), content)
                    .map_err(|e| format!("无法写入提交信息文件：{e}"))?;
            }
            let seq = rebase::sequence_editor_command(&exe, &plan);
            let keep = rebase::keep_editor_command(&exe);
            let result = repo::git_env(
                root,
                &["rebase", "-i", base.as_str()],
                &[
                    ("GIT_SEQUENCE_EDITOR", seq.as_str()),
                    ("GIT_EDITOR", keep.as_str()),
                ],
            );
            match result {
                Ok(_) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    Ok("交互式 rebase 完成".to_string())
                }
                Err(error) => {
                    // Keep the scratch directory: a `reword` exec line later in the todo may
                    // still reference its message file once the user continues past a conflict.
                    let conflicts = git(root, &["diff", "--name-only", "--diff-filter=U"])
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                    if conflicts
                        || error.contains("could not apply")
                        || error.contains("CONFLICT")
                        || error.contains("Resolve all conflicts")
                    {
                        Err(format!(
                            "rebase 因冲突中断。请解决冲突后点击“继续 rebase”，或选择“中止 rebase”。\n{error}"
                        ))
                    } else {
                        let _ = std::fs::remove_dir_all(&dir);
                        Err(format!("rebase 失败：{error}"))
                    }
                }
            }
        }
        Op::ContinueOperation(kind) => {
            // rebase / merge / cherry-pick / revert may each want to open the commit editor for
            // the pending commit; `--editor-keep` accepts the prepared message unchanged.
            let keep = editor_exe().map(|exe| rebase::keep_editor_command(&exe));
            let envs: Vec<(&str, &str)> = keep
                .as_deref()
                .map(|cmd| vec![("GIT_EDITOR", cmd)])
                .unwrap_or_default();
            repo::git_env(root, &[kind, "--continue"], &envs)
                .map_err(|e| format!("仍有冲突未解决或继续操作失败：{e}"))?;
            let label = operation_label(kind);
            Ok(format!("已继续并完成{label}"))
        }
        Op::AbortOperation(kind) => {
            git(root, &[kind, "--abort"]).map_err(|e| format!("中止失败：{e}"))?;
            let label = operation_label(kind);
            Ok(format!("已中止{label}"))
        }
        Op::ResolveFile { path, content } => {
            let full = root.join(&path);
            if let Some(parent) = full.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&full, content.as_bytes()).map_err(|e| format!("写入 {path} 失败：{e}"))?;
            git(root, &["add", "--", path.as_str()])
                .map_err(|e| format!("已写入 {path}，但暂存失败：{e}"))?;
            Ok(format!("已保存并暂存 {path}"))
        }
    }
}

fn operation_label(kind: &str) -> &'static str {
    match kind {
        "rebase" => " rebase",
        "merge" => "合并",
        "cherry-pick" => " cherry-pick",
        "revert" => " revert",
        _ => "操作",
    }
}

/* ============================================================================================
 * Supporting UI state
 * ========================================================================================== */

struct Job {
    label: String,
    rx: Receiver<Result<String, String>>,
    select_head: bool,
    clear_message: bool,
}

struct Toast {
    text: String,
    error: bool,
    at: Instant,
}

enum InputKind {
    Branch,
    Tag,
}

enum Modal {
    Input {
        title: String,
        hint: String,
        value: String,
        at: String,
        kind: InputKind,
        error: String,
        checkout: bool,
    },
    Confirm {
        title: String,
        message: String,
        confirm: String,
        danger: bool,
        op: Op,
        label: String,
    },
    /// Interactive rebase plan editor: reorder / pick / reword / squash / fixup / drop.
    Rebase {
        base: String,
        base_subject: String,
        items: Vec<RebaseItem>,
        error: String,
    },
}

enum BarAction {
    OpenDialog,
    Refresh,
    Checkout(String),
    Fetch,
    Pull,
    Push,
    ToggleFirstParent,
    ToggleRemotes,
    ToggleTags,
    ToggleDetails,
    NewBranchAtHead,
    NewTagAtHead,
    OpenCredentials,
}

enum SideAction {
    Select(String),
    CheckoutBranch(String),
    CheckoutRemote(String),
    DeleteBranch(String),
    DeleteTag(String),
    Merge(String),
    NewBranchAt(String),
    NewTagAt(String),
    StageAll,
    UnstageAll,
    StashPush,
    StashApply(String),
    StashPop(String),
    StashDrop(String),
}

enum DetailAction {
    Submit,
    StageAll,
    UnstageAll,
    Stage(String),
    Unstage(String),
    Discard { path: String, untracked: bool },
    SelectCommit(String),
    /// Show the summary page (view header plus every changed file's diff) instead of a file tab.
    ShowSummary,
    /// Focus the tab of the file at this index (opening it when needed).
    OpenFile(usize),
    CloseTab(usize),
    CloseOtherTabs(usize),
    CloseAllTabs,
    CopyHash,
    ResolveConflict(String),
}

/// One conflicted file loaded into the interactive conflict resolver.
struct ConflictFile {
    path: String,
    /// Original file used CRLF line endings.
    crlf: bool,
    segments: Vec<Segment>,
    choices: Vec<Choice>,
    /// Read problem (binary file, missing from the working tree, ...).
    load_error: Option<String>,
}

impl ConflictFile {
    fn load(session: &RepoSession, path: &str) -> ConflictFile {
        match session.read_conflict_file(path) {
            Ok(text) => {
                let crlf = conflict::had_crlf(&text);
                let segments = conflict::parse(&text);
                let choices = vec![Choice::default(); conflict::conflict_count(&segments)];
                ConflictFile {
                    path: path.to_string(),
                    crlf,
                    segments,
                    choices,
                    load_error: None,
                }
            }
            Err(message) => ConflictFile {
                path: path.to_string(),
                crlf: false,
                segments: Vec::new(),
                choices: Vec::new(),
                load_error: Some(message),
            },
        }
    }

    fn conflicts(&self) -> usize {
        conflict::conflict_count(&self.segments)
    }

    fn resolved_content(&self) -> String {
        let text = conflict::render(&self.segments, &self.choices);
        conflict::apply_eol(&text, self.crlf)
    }
}

/// State of the interactive conflict-resolution editor.
struct ConflictUi {
    selected: usize,
    files: Vec<ConflictFile>,
    abort_armed: bool,
    error: String,
}

/// Page shown in the left navigation of the repository settings dialog.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CredSection {
    Identity,
    Remotes,
    Branches,
    Ssh,
    Https,
    Proxy,
}

/// State of the repository config / SSH key dialog.
struct CredUi {
    section: CredSection,
    /// Values stored in this repository's own config (`--local`).
    local_name: String,
    local_email: String,
    /// Whether the repository has any local identity keys set (drives the "clear" button).
    local_override: bool,
    /// Values stored in the user-wide config (`--global`).
    global_name: String,
    global_email: String,
    /// Values stored in the machine-wide config (`--system`, read-only here).
    system_name: String,
    system_email: String,
    /// Effective values git will actually use (local override, else global, else system).
    effective_name: String,
    effective_email: String,
    keys: Vec<creds::SshKey>,
    new_key_name: String,
    new_key_comment: String,
    host: String,
    testing: bool,
    test_rx: Option<Receiver<String>>,
    test_output: Option<String>,
    helper_current: String,
    helper_input: String,
    proxy_current: String,
    proxy_input: String,
    remotes: Vec<CredRemoteUi>,
    new_remote_name: String,
    new_remote_url: String,
    /// Local branches with their editable upstream selection.
    branches: Vec<CredBranchUi>,
    /// Short names of all fetched remote-tracking branches (`origin/main`, ...).
    remote_branches: Vec<String>,
    error: String,
    note: String,
}

/// One editable remote row in the credentials dialog.
struct CredRemoteUi {
    name: String,
    url: String,
    /// Last URL known to be stored in git config; saving is only offered when `url` differs.
    original: String,
    confirm_remove: bool,
}

/// One local branch row in the upstream tracking page.
struct CredBranchUi {
    name: String,
    is_head: bool,
    has_upstream: bool,
    /// Saved upstream display (`origin/main`), empty when unset.
    upstream: String,
    /// Saved `branch.<name>.remote` / remote branch, used to detect unsaved changes.
    original_remote: String,
    original_branch: String,
    /// Current dropdown selection.
    selected_remote: String,
    selected_branch: String,
}

/// Prompt shown when pushing a branch in a repository that has no remote yet.
struct RemotePrompt {
    name: String,
    url: String,
    branch: String,
    error: String,
}

/// Deferred action from the credentials dialog, applied after the modal closure ends.
enum CredAction {
    SaveIdentity { name: String, email: String, global: bool },
    ClearLocalIdentity,
    SelectKey(Option<String>),
    GenerateKey { name: String, comment: String },
    TestSsh { host: String },
    SaveHelper(String),
    SaveProxy(String),
    SetRemoteUrl { remote: String, url: String },
    AddRemote { name: String, url: String },
    RemoveRemote { name: String },
    SetUpstream { branch: String, remote: String, remote_branch: String },
    UnsetUpstream { branch: String },
}


/// One open file-diff tab in the right-hand panel (Sublime Merge style page tab).
#[derive(Clone, Debug)]
struct DetailTab {
    /// Index into `CommitDetails::file_changes`.
    index: usize,
    /// `display_path` of the file, used as the tab identity across refreshes.
    path: String,
}

/// Upper bound on the tabs opened automatically for one commit.
const MAX_AUTO_TABS: usize = 48;

/// Reconciles the open tabs with a freshly loaded file list.
///
/// With `same_commit` the user's open / closed / active choices are kept and tabs are only
/// re-anchored by path; for a new commit every changed file is auto-opened (up to
/// `MAX_AUTO_TABS`) and the summary page becomes active, like Sublime Merge's "Summary" tab.
fn sync_detail_tabs(
    tabs: &mut Vec<DetailTab>,
    selected: &mut Option<usize>,
    paths: &[String],
    same_commit: bool,
    previous_active: Option<&str>,
) {
    let index_of = |path: &str| paths.iter().position(|candidate| candidate == path);
    let mut next: Vec<DetailTab> = Vec::new();
    if same_commit {
        for tab in tabs.iter() {
            if let Some(index) = index_of(&tab.path) {
                if !next.iter().any(|kept| kept.index == index) {
                    next.push(DetailTab { index, path: paths[index].clone() });
                }
            }
        }
    } else {
        for index in 0..paths.len().min(MAX_AUTO_TABS) {
            next.push(DetailTab { index, path: paths[index].clone() });
        }
    }
    *selected = match (same_commit, previous_active) {
        (true, Some(path)) => next.iter().find(|tab| tab.path == path).map(|tab| tab.index),
        (true, None) => None,
        (false, _) => None,
    };
    *tabs = next;
}

/// Opens the file at `index` in a new tab on the right when it has none, then focuses it.
fn open_detail_tab(
    tabs: &mut Vec<DetailTab>,
    selected: &mut Option<usize>,
    paths: &[String],
    index: usize,
) {
    let Some(path) = paths.get(index) else { return };
    if !tabs.iter().any(|tab| tab.index == index) {
        tabs.push(DetailTab { index, path: path.clone() });
    }
    *selected = Some(index);
}

/// Closes the tab of `index`; if it was active the tab sliding into its slot takes over,
/// otherwise the tab on the left, otherwise the overview page.
fn close_detail_tab(tabs: &mut Vec<DetailTab>, selected: &mut Option<usize>, index: usize) {
    let Some(position) = tabs.iter().position(|tab| tab.index == index) else { return };
    tabs.remove(position);
    if *selected == Some(index) {
        let next = tabs
            .get(position)
            .or_else(|| position.checked_sub(1).and_then(|left| tabs.get(left)));
        *selected = next.map(|tab| tab.index);
    }
}

/// Keeps only the tab of `index` and makes it the active page.
fn close_other_detail_tabs(tabs: &mut Vec<DetailTab>, selected: &mut Option<usize>, index: usize) {
    tabs.retain(|tab| tab.index == index);
    *selected = if tabs.is_empty() { None } else { Some(index) };
}

/// Label of the pinned first page tab: commit summary, uncommitted snapshot, or comparison.
fn summary_tab_label(hash: &str) -> String {
    if hash == UNCOMMITTED {
        "未提交的更改".to_string()
    } else if let Some((base, target)) = repo::compare_parts(hash) {
        format!("比较 {} → {}", format::short_hash(base), format::short_hash(target))
    } else {
        "摘要".to_string()
    }
}

/// One file's parsed diff inside the combined ("全部文件") view.
struct FileDiffSection {
    /// Index into `CommitDetails::file_changes`.
    index: usize,
    change: repo::FileChange,
    lines: Vec<DiffLine>,
    /// Aligned old | new rows for the side-by-side presentation of this file.
    side: Vec<SideRow>,
    note: Option<String>,
}

/// Pre-flattened row list so the combined view can be virtualised with `show_rows`.
enum AllRow {
    Header(usize),
    Line { section: usize, line: usize },
    /// One aligned old | new row in side-by-side mode.
    SideLine { section: usize, row: usize },
    Note(usize),
    Truncated(usize),
}

struct AllDiff {
    sections: Vec<FileDiffSection>,
    rows: Vec<AllRow>,
    side_rows: Vec<AllRow>,
}

/* ============================================================================================
 * Persistent config (recent repositories)
 * ========================================================================================== */

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Config {
    #[serde(default)]
    recent: Vec<String>,
    #[serde(default = "default_true")]
    show_details: bool,
    #[serde(default)]
    side_by_side: bool,
    /// SSH private key path passed to network operations via `GIT_SSH_COMMAND`.
    #[serde(default)]
    ssh_key: Option<String>,
}

fn default_true() -> bool {
    true
}

fn config_path() -> Option<PathBuf> {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            return Some(PathBuf::from(appdata).join("git-graph-studio").join("config.json"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home).join(".config/git-graph-studio/config.json"));
        }
    }
    None
}

/* ============================================================================================
 * The application
 * ========================================================================================== */

pub struct GitGraphApp {
    session: Option<RepoSession>,
    selected: Option<String>,
    /// Commit marked as comparison base "A" (context menu: 设为比较基准 A).
    compare_base: Option<String>,
    /// Active comparison view: `(base A, target B)`.
    compare: Option<(String, String)>,
    rows: Vec<usize>,
    filter: String,
    focus_search: bool,
    scroll_to_row: Option<usize>,
    details: Option<CommitDetails>,
    details_key: Option<String>,
    selected_file: Option<usize>,
    diff_cache: Option<(String, Vec<DiffLine>)>,
    /// Side-by-side rows aligned from `diff_cache` (single-file mode).
    side_cache: Option<(String, Vec<SideRow>)>,
    all_diff_cache: Option<(String, AllDiff)>,
    /// Open file tabs for the current commit / comparison, in tab-strip order.
    tabs: Vec<DetailTab>,
    /// Set when the active tab should be scrolled into view on the next frame.
    reveal_tab: bool,
    side_by_side: bool,
    show_details: bool,
    /// Selected SSH key for fetch / pull / push (also persisted in the config file).
    ssh_key: Option<String>,
    cred_ui: Option<CredUi>,
    remote_prompt: Option<RemotePrompt>,
    reload_counter: u64,
    commit_message: String,
    amend: bool,
    modal: Option<Modal>,
    toast: Option<Toast>,
    busy: Option<Job>,
    recent: Vec<String>,
    about: bool,
    load_more: bool,
    conflict_editor: Option<ConflictUi>,
}

impl GitGraphApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::install_fonts(&cc.egui_ctx);
        theme::apply_theme(&cc.egui_ctx);
        let config = config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|text| serde_json::from_str::<Config>(&text).ok());
        let recent = config.as_ref().map(|c| c.recent.clone()).unwrap_or_default();
        let show_details = config.as_ref().map(|c| c.show_details).unwrap_or(true);
        let side_by_side = config.as_ref().map(|c| c.side_by_side).unwrap_or(false);
        let ssh_key = config.as_ref().and_then(|c| c.ssh_key.clone());
        let mut app = GitGraphApp {
            session: None,
            selected: None,
            compare_base: None,
            compare: None,
            rows: Vec::new(),
            filter: String::new(),
            focus_search: false,
            scroll_to_row: None,
            details: None,
            details_key: None,
            selected_file: None,
            diff_cache: None,
            side_cache: None,
            all_diff_cache: None,
            tabs: Vec::new(),
            reveal_tab: false,
            side_by_side,
            show_details,
            ssh_key,
            cred_ui: None,
            remote_prompt: None,
            reload_counter: 0,
            commit_message: String::new(),
            amend: false,
            modal: None,
            toast: None,
            busy: None,
            recent,
            about: false,
            load_more: false,
            conflict_editor: None,
        };
        // Command line argument > current directory.
        let start = std::env::args()
            .skip(1)
            .find(|a| !a.starts_with('-'))
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok());
        if let Some(path) = start {
            app.open_repo(&path, &cc.egui_ctx, false);
        }
        app
    }

    /* ---------- state helpers ---------- */

    fn set_toast(&mut self, text: String, error: bool) {
        self.toast = Some(Toast {
            text,
            error,
            at: Instant::now(),
        });
    }

    fn save_config(&self) {
        let Some(path) = config_path() else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let config = Config {
            recent: self.recent.clone(),
            show_details: self.show_details,
            side_by_side: self.side_by_side,
            ssh_key: self.ssh_key.clone(),
        };
        if let Ok(text) = serde_json::to_string_pretty(&config) {
            let _ = std::fs::write(path, text);
        }
    }

    fn push_recent(&mut self, path: &str) {
        self.recent.retain(|p| p != path);
        self.recent.insert(0, path.to_string());
        self.recent.truncate(8);
        self.save_config();
    }

    fn open_repo_dialog(&mut self, ctx: &egui::Context) {
        let picked = rfd::FileDialog::new()
            .set_title("选择 Git 仓库文件夹")
            .pick_folder();
        if let Some(folder) = picked {
            self.open_repo(&folder, ctx, true);
        }
        ctx.request_repaint();
    }

    fn open_repo(&mut self, path: &Path, ctx: &egui::Context, announce: bool) {
        match RepoSession::open(path) {
            Ok(session) => {
                let name = session.name();
                let root = session.root.clone();
                self.session = Some(session);
                self.selected = None;
                self.compare_base = None;
                self.compare = None;
                self.filter.clear();
                self.rows.clear();
                self.scroll_to_row = None;
                self.details = None;
                self.details_key = None;
                self.selected_file = None;
                self.diff_cache = None;
                self.side_cache = None;
                self.all_diff_cache = None;
                self.tabs.clear();
                self.reveal_tab = false;
                self.commit_message.clear();
                self.amend = false;
                self.modal = None;
                self.conflict_editor = None;
                self.reload_counter += 1;
                self.reload_repo();
                self.push_recent(&root.to_string_lossy());
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                    "{name} — Git Graph Studio"
                )));
                if announce {
                    self.set_toast(format!("已打开仓库 {name}"), false);
                }
            }
            Err(err) => {
                if announce {
                    self.set_toast(format!("无法打开仓库：{err}"), true);
                }
            }
        }
    }

    fn rebuild_rows(&mut self) {
        let Some(session) = &self.session else {
            self.rows.clear();
            return;
        };
        let needle = self.filter.trim().to_lowercase();
        if needle.is_empty() {
            self.rows = (0..session.commits.len()).collect();
            return;
        }
        self.rows = session
            .commits
            .iter()
            .enumerate()
            .filter(|(_, commit)| {
                commit.hash.to_lowercase().contains(&needle)
                    || commit.message.to_lowercase().contains(&needle)
                    || commit.author.to_lowercase().contains(&needle)
                    || commit.heads.iter().any(|h| h.to_lowercase().contains(&needle))
                    || commit.tags.iter().any(|t| t.to_lowercase().contains(&needle))
                    || commit
                        .remotes
                        .iter()
                        .any(|r| r.name.to_lowercase().contains(&needle))
            })
            .map(|(index, _)| index)
            .collect();
    }

    fn refresh_details(&mut self) {
        if self.session.is_none() {
            self.details = None;
            self.details_key = None;
            self.tabs.clear();
            self.selected_file = None;
            return;
        }
        if let Some((base, target)) = self.compare.clone() {
            let key = format!("cmp:{base}..{target}#{}", self.reload_counter);
            if self.details_key.as_deref() == Some(key.as_str()) {
                return;
            }
            let loaded = self
                .session
                .as_ref()
                .and_then(|session| session.compare_details(&base, &target).ok());
            match loaded {
                Some(details) => {
                    let previous = self.previous_details_hash();
                    self.install_details(Some(details), key, previous);
                    return;
                }
                None => {
                    // One of the two commits no longer exists (e.g. after a reset or rebase).
                    self.compare = None;
                    self.details_key = None;
                    self.set_toast(
                        format!(
                            "无法比较 {} 与 {}：提交可能已不存在",
                            format::short_hash(&base),
                            format::short_hash(&target)
                        ),
                        true,
                    );
                }
            }
        }
        let Some(hash) = self.selected.clone() else {
            let previous = self.previous_details_hash();
            self.install_details(None, String::new(), previous);
            self.details_key = None;
            return;
        };
        let key = format!("{hash}#{}", self.reload_counter);
        if self.details_key.as_deref() == Some(key.as_str()) {
            return;
        }
        let loaded = self
            .session
            .as_ref()
            .and_then(|session| session.commit_details(&hash).ok());
        if loaded.is_none() {
            self.set_toast(
                format!("读取提交 {} 的详情失败", format::short_hash(&hash)),
                true,
            );
        }
        let previous = self.previous_details_hash();
        self.install_details(loaded, key, previous);
    }

    fn previous_details_hash(&self) -> Option<String> {
        self.details.as_ref().map(|details| details.hash.clone())
    }

    /// Installs freshly loaded details and reconciles the right-hand page tabs.
    ///
    /// Refreshing the same commit keeps the user's tabs and active page; switching to another
    /// commit, comparison or working-tree snapshot auto-opens that change set's files as tabs
    /// after the summary tab and activates the summary page.
    fn install_details(
        &mut self,
        details: Option<CommitDetails>,
        key: String,
        previous_hash: Option<String>,
    ) {
        let previous_active: Option<String> = match (&self.details, self.selected_file) {
            (Some(old), Some(index)) => old
                .file_changes
                .get(index)
                .map(|change| repo::display_path(change).to_string()),
            _ => None,
        };
        let same_commit = match (&details, &previous_hash) {
            (Some(new), Some(old)) => new.hash == *old,
            _ => false,
        };
        if !same_commit {
            self.diff_cache = None;
            self.side_cache = None;
            self.all_diff_cache = None;
        }
        let paths: Vec<String> = details
            .as_ref()
            .map(|details| {
                details
                    .file_changes
                    .iter()
                    .map(|change| repo::display_path(change).to_string())
                    .collect()
            })
            .unwrap_or_default();
        sync_detail_tabs(
            &mut self.tabs,
            &mut self.selected_file,
            &paths,
            same_commit,
            previous_active.as_deref(),
        );
        self.details = details;
        self.details_key = Some(key);
        if !same_commit {
            self.reveal_tab = true;
        }
    }

    fn reload_repo(&mut self) {
        let result = match &mut self.session {
            Some(session) => session.reload(),
            None => return,
        };
        if let Err(err) = result {
            self.set_toast(format!("刷新失败：{err}"), true);
        }
        self.reload_counter += 1;
        self.rebuild_rows();
        let still_valid = match (&self.selected, &self.session) {
            (Some(hash), Some(session)) => session.commits.iter().any(|c| &c.hash == hash),
            _ => false,
        };
        if !still_valid {
            let first = self
                .rows
                .first()
                .copied()
                .and_then(|index| self.session.as_ref()?.commits.get(index))
                .map(|commit| commit.hash.clone());
            self.selected = first;
            self.selected_file = None;
            self.details_key = None;
        }
        self.refresh_details();
    }

    fn load_more_commits(&mut self) {
        let result = match &mut self.session {
            Some(session) => session.load_more(),
            None => return,
        };
        if let Err(err) = result {
            self.set_toast(format!("加载更多提交失败：{err}"), true);
        }
        self.reload_counter += 1;
        self.rebuild_rows();
        self.refresh_details();
    }

    fn row_of(&self, hash: &str) -> Option<usize> {
        let session = self.session.as_ref()?;
        self.rows.iter().position(|&index| {
            session
                .commits
                .get(index)
                .map(|commit| commit.hash.as_str())
                == Some(hash)
        })
    }

    fn select_commit(&mut self, hash: &str, scroll: bool) {
        // Clicking a commit leaves the comparison view and shows that commit's own details.
        // Re-selecting the commit that is already shown keeps its open tabs and active page.
        let same_as_current = self.compare.is_none() && self.selected.as_deref() == Some(hash);
        self.compare = None;
        self.selected = Some(hash.to_string());
        if !same_as_current {
            self.selected_file = None;
        }
        self.details_key = None;
        // Selecting a commit / branch / uncommitted row opens the right-hand file drawer
        // (it can still be collapsed manually to give the graph the whole window).
        self.show_details = true;
        let mut row = self.row_of(hash);
        if row.is_none() && !self.filter.trim().is_empty() {
            self.filter.clear();
            self.rebuild_rows();
            row = self.row_of(hash);
        }
        if scroll {
            self.scroll_to_row = row;
        }
        self.refresh_details();
    }

    /* ---------- background job ---------- */

    fn start_op(&mut self, op: Op, label: &str, ctx: &egui::Context) {
        if self.busy.is_some() {
            self.set_toast("有操作正在执行，请稍候再试".to_string(), true);
            return;
        }
        let Some(session) = &self.session else { return };
        let root = session.root.clone();
        let select_head = matches!(
            &op,
            Op::CheckoutBranch(_)
                | Op::CheckoutCommit(_)
                | Op::CheckoutRemote { .. }
                | Op::CreateBranch { checkout: true, .. }
                | Op::Reset { .. }
                | Op::InteractiveRebase { .. }
                | Op::ContinueOperation(_)
                | Op::AbortOperation(_)
        );
        let clear_message = matches!(&op, Op::Commit { .. });
        // Network operations honour the SSH key chosen in the credentials dialog.
        let mut op_env: Vec<(String, String)> = self
            .ssh_key
            .as_deref()
            .and_then(|key| creds::ssh_command_for(Some(Path::new(key))))
            .map(|command| vec![("GIT_SSH_COMMAND".to_string(), command)])
            .unwrap_or_default();
        // Fall back to the Windows system proxy when git has no proxy configured and the
        // environment has none (a desktop launch does not inherit a shell's proxy variables).
        let network_op = matches!(&op, Op::Fetch | Op::Pull | Op::Push { .. });
        if network_op {
            let git_proxy = {
                let http = creds::get_identity(&root, "http.proxy");
                if http.is_empty() {
                    creds::get_identity(&root, "https.proxy")
                } else {
                    http
                }
            };
            let env_proxy = [
                "HTTPS_PROXY",
                "https_proxy",
                "HTTP_PROXY",
                "http_proxy",
                "ALL_PROXY",
                "all_proxy",
            ]
            .iter()
            .any(|key| std::env::var_os(key).is_some());
            if git_proxy.is_empty() && !env_proxy {
                if let Some(proxy) = creds::windows_system_proxy() {
                    for key in [
                        "HTTPS_PROXY",
                        "https_proxy",
                        "HTTP_PROXY",
                        "http_proxy",
                        "ALL_PROXY",
                        "all_proxy",
                    ] {
                        op_env.push((key.to_string(), proxy.clone()));
                    }
                }
            }
        }
        let (tx, rx) = channel::<Result<String, String>>();
        let repaint_ctx = ctx.clone();
        std::thread::spawn(move || {
            let env_refs: Vec<(&str, &str)> =
                op_env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let result = execute_op_env(&root, op, &env_refs);
            let _ = tx.send(result);
            repaint_ctx.request_repaint();
        });
        self.busy = Some(Job {
            label: label.to_string(),
            rx,
            select_head,
            clear_message,
        });
    }

    fn poll_job(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.busy else { return };
        match job.rx.try_recv() {
            Ok(result) => {
                let label = job.label.clone();
                let select_head = job.select_head;
                let clear_message = job.clear_message;
                self.busy = None;
                match result {
                    Ok(message) => {
                        if clear_message {
                            self.commit_message.clear();
                            self.amend = false;
                        }
                        self.set_toast(message, false);
                        if select_head {
                            self.selected = None;
                            self.details_key = None;
                        }
                        self.reload_repo();
                        self.sync_conflict_editor_after_reload();
                    }
                    Err(err) => {
                        self.set_toast(format!("{label}失败：{err}"), true);
                        // Reload anyway: a conflicted merge / cherry-pick leaves a half-done state
                        // that the user should see in the working tree list.
                        self.reload_repo();
                        self.sync_conflict_editor_after_reload();
                    }
                }
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.busy = None;
            }
        }
    }

    fn ensure_diff(&mut self) {
        let key = {
            let Some(details) = &self.details else { return };
            let Some(index) = self.selected_file else { return };
            if details.file_changes.get(index).is_none() {
                return;
            }
            format!("{}:{}:{}", details.hash, self.reload_counter, index)
        };
        if self
            .diff_cache
            .as_ref()
            .map(|(cached, _)| cached == &key)
            .unwrap_or(false)
        {
            return;
        }
        let text = {
            let (Some(session), Some(details)) = (&self.session, &self.details) else {
                return;
            };
            let Some(change) = details.file_changes.get(self.selected_file.unwrap_or(0)) else {
                return;
            };
            session.file_diff(details, change)
        };
        self.diff_cache = Some((key, parse_diff(&text)));
    }

    /// Aligns the cached single-file diff into old | new rows for side-by-side display.
    fn ensure_side_diff(&mut self) {
        if !self.side_by_side {
            return;
        }
        let key = match &self.diff_cache {
            Some((key, _)) => key.clone(),
            None => return,
        };
        if self
            .side_cache
            .as_ref()
            .map(|(cached, _)| cached == &key)
            .unwrap_or(false)
        {
            return;
        }
        let Some((_, lines)) = &self.diff_cache else { return };
        let rows = diff::build_side_rows(lines);
        self.side_cache = Some((key, rows));
    }

    /// Builds the combined diff for every changed file of the selected commit / working tree.
    fn ensure_all_diff(&mut self) {
        let key = match &self.details {
            Some(details) => format!("{}:{}", details.hash, self.reload_counter),
            None => return,
        };
        if self
            .all_diff_cache
            .as_ref()
            .map(|(cached, _)| cached == &key)
            .unwrap_or(false)
        {
            return;
        }
        let Some(details) = self.details.clone() else { return };
        let Some(session) = self.session.as_ref() else { return };
        let diff = build_all_diff(session, &details);
        self.all_diff_cache = Some((key, diff));
    }

    /* ---------- action dispatch ---------- */

    fn apply_bar_action(&mut self, action: BarAction, ctx: &egui::Context) {
        match action {
            BarAction::OpenDialog => self.open_repo_dialog(ctx),
            BarAction::Refresh => self.reload_repo(),
            BarAction::Checkout(name) => {
                self.start_op(Op::CheckoutBranch(name), "检出分支", ctx)
            }
            BarAction::Fetch => self.start_op(Op::Fetch, "获取远程更新", ctx),
            BarAction::Pull => self.start_op(Op::Pull, "拉取", ctx),
            BarAction::Push => {
                let Some(session) = &self.session else { return };
                let Some(branch) = session.branch_head.clone() else {
                    self.set_toast("当前处于分离 HEAD 状态，无法推送；请先切换到一个分支".to_string(), true);
                    return;
                };
                let has_upstream = session.upstream.is_some();
                let remote = match session.upstream.as_deref() {
                    Some(upstream) => upstream.split('/').next().unwrap_or("").to_string(),
                    None => session.remotes.first().cloned().unwrap_or_default(),
                };
                if !has_upstream && remote.is_empty() {
                    // No remote configured: ask for one instead of failing the push outright.
                    self.open_remote_prompt(branch);
                    return;
                }
                self.start_op(Op::Push { branch, has_upstream, remote }, "推送", ctx);
            }
            BarAction::ToggleFirstParent => {
                if let Some(session) = &mut self.session {
                    session.first_parent_only = !session.first_parent_only;
                }
                self.reload_repo();
            }
            BarAction::ToggleRemotes => {
                if let Some(session) = &mut self.session {
                    session.show_remote_branches = !session.show_remote_branches;
                }
                self.reload_repo();
            }
            BarAction::ToggleTags => {
                if let Some(session) = &mut self.session {
                    session.show_tags = !session.show_tags;
                }
                self.reload_repo();
            }
            BarAction::ToggleDetails => {
                self.show_details = !self.show_details;
                self.save_config();
            }
            BarAction::NewBranchAtHead => {
                let at = self
                    .session
                    .as_ref()
                    .and_then(|s| s.head_commit.clone())
                    .unwrap_or_default();
                self.modal = Some(Modal::Input {
                    title: "新建分支".to_string(),
                    hint: "分支名称，例如 feature/login".to_string(),
                    value: String::new(),
                    at,
                    kind: InputKind::Branch,
                    error: String::new(),
                    checkout: true,
                });
            }
            BarAction::NewTagAtHead => {
                let at = self
                    .session
                    .as_ref()
                    .and_then(|s| s.head_commit.clone())
                    .unwrap_or_default();
                self.modal = Some(Modal::Input {
                    title: "新建标签".to_string(),
                    hint: "标签名称，例如 v1.0.0".to_string(),
                    value: String::new(),
                    at,
                    kind: InputKind::Tag,
                    error: String::new(),
                    checkout: false,
                });
            }
            BarAction::OpenCredentials => self.open_credentials(),
        }
    }

    fn apply_sidebar_action(&mut self, action: SideAction, ctx: &egui::Context) {
        match action {
            SideAction::Select(hash) => self.select_commit(&hash, true),
            SideAction::CheckoutBranch(name) => {
                self.start_op(Op::CheckoutBranch(name), "检出分支", ctx)
            }
            SideAction::CheckoutRemote(remote_branch) => {
                let Some(session) = &self.session else { return };
                let local = repo::local_name_of_remote(&remote_branch, &session.remotes);
                self.start_op(
                    Op::CheckoutRemote {
                        remote_branch,
                        local,
                    },
                    "检出远程分支",
                    ctx,
                );
            }
            SideAction::DeleteBranch(name) => {
                self.modal = Some(Modal::Confirm {
                    title: "删除分支".to_string(),
                    message: format!(
                        "确定删除本地分支 {name} 吗？\n将使用 git branch -D，未合并的提交可能丢失。"
                    ),
                    confirm: "删除".to_string(),
                    danger: true,
                    op: Op::DeleteBranch(name),
                    label: "删除分支".to_string(),
                });
            }
            SideAction::DeleteTag(name) => {
                self.modal = Some(Modal::Confirm {
                    title: "删除标签".to_string(),
                    message: format!("确定删除标签 {name} 吗？"),
                    confirm: "删除".to_string(),
                    danger: true,
                    op: Op::DeleteTag(name),
                    label: "删除标签".to_string(),
                });
            }
            SideAction::Merge(name) => {
                self.modal = Some(Modal::Confirm {
                    title: "合并分支".to_string(),
                    message: format!("将把分支 {name} 合并到当前分支。存在冲突时会中止并提示。"),
                    confirm: "合并".to_string(),
                    danger: false,
                    op: Op::Merge(name),
                    label: "合并".to_string(),
                });
            }
            SideAction::NewBranchAt(at) => {
                self.modal = Some(Modal::Input {
                    title: "新建分支".to_string(),
                    hint: "分支名称，例如 feature/login".to_string(),
                    value: String::new(),
                    at,
                    kind: InputKind::Branch,
                    error: String::new(),
                    checkout: true,
                });
            }
            SideAction::NewTagAt(at) => {
                self.modal = Some(Modal::Input {
                    title: "新建标签".to_string(),
                    hint: "标签名称，例如 v1.0.0".to_string(),
                    value: String::new(),
                    at,
                    kind: InputKind::Tag,
                    error: String::new(),
                    checkout: false,
                });
            }
            SideAction::StageAll => self.start_op(Op::StageAll, "暂存全部", ctx),
            SideAction::UnstageAll => self.start_op(Op::UnstageAll, "取消暂存全部", ctx),
            SideAction::StashPush => self.start_op(Op::StashPush, "保存暂存", ctx),
            SideAction::StashApply(selector) => {
                self.start_op(Op::StashApply(selector), "应用暂存", ctx)
            }
            SideAction::StashPop(selector) => self.start_op(Op::StashPop(selector), "弹出暂存", ctx),
            SideAction::StashDrop(selector) => {
                self.modal = Some(Modal::Confirm {
                    title: "删除暂存".to_string(),
                    message: format!("确定删除暂存 {selector} 吗？此操作不可恢复。"),
                    confirm: "删除".to_string(),
                    danger: true,
                    op: Op::StashDrop(selector),
                    label: "删除暂存".to_string(),
                });
            }
        }
    }

    fn apply_graph_action(&mut self, action: GraphAction, ctx: &egui::Context) {
        let short_of = |hash: &str| format::short_hash(hash);
        match action {
            GraphAction::Select(hash) => self.select_commit(&hash, false),
            GraphAction::CopyHash(hash) => {
                ctx.copy_text(hash.clone());
                self.set_toast(format!("已复制提交哈希 {}", short_of(&hash)), false);
            }
            GraphAction::CheckoutCommit(hash) => {
                let short = short_of(&hash);
                self.modal = Some(Modal::Confirm {
                    title: "检出提交".to_string(),
                    message: format!("将以分离 HEAD 的方式检出提交 {short}。"),
                    confirm: "检出".to_string(),
                    danger: false,
                    op: Op::CheckoutCommit(hash),
                    label: "检出提交".to_string(),
                });
            }
            GraphAction::NewBranchAt(hash) => {
                self.modal = Some(Modal::Input {
                    title: format!("在 {} 新建分支", short_of(&hash)),
                    hint: "分支名称，例如 feature/login".to_string(),
                    value: String::new(),
                    at: hash,
                    kind: InputKind::Branch,
                    error: String::new(),
                    checkout: true,
                });
            }
            GraphAction::NewTagAt(hash) => {
                self.modal = Some(Modal::Input {
                    title: format!("在 {} 新建标签", short_of(&hash)),
                    hint: "标签名称，例如 v1.0.0".to_string(),
                    value: String::new(),
                    at: hash,
                    kind: InputKind::Tag,
                    error: String::new(),
                    checkout: false,
                });
            }
            GraphAction::MergeCommitIntoCurrent(hash) => {
                let short = short_of(&hash);
                self.modal = Some(Modal::Confirm {
                    title: "合并提交到当前分支".to_string(),
                    message: format!("将把提交 {short} 合并进当前分支。"),
                    confirm: "合并".to_string(),
                    danger: false,
                    op: Op::Merge(hash),
                    label: "合并".to_string(),
                });
            }
            GraphAction::CherryPick(hash) => {
                let short = short_of(&hash);
                self.modal = Some(Modal::Confirm {
                    title: "拣选提交（cherry-pick）".to_string(),
                    message: format!("将在当前分支上重新应用提交 {short} 的更改。"),
                    confirm: "拣选".to_string(),
                    danger: false,
                    op: Op::CherryPick(hash),
                    label: "拣选提交".to_string(),
                });
            }
            GraphAction::Revert(hash) => {
                let short = short_of(&hash);
                self.modal = Some(Modal::Confirm {
                    title: "回退提交（revert）".to_string(),
                    message: format!("将创建一个新提交来撤销提交 {short} 的更改。"),
                    confirm: "回退".to_string(),
                    danger: false,
                    op: Op::Revert(hash),
                    label: "回退提交".to_string(),
                });
            }
            GraphAction::ResetTo(hash, kind) => {
                let short = short_of(&hash);
                let (name, detail, danger) = match kind {
                    ResetKind::Soft => (
                        "重置（Soft）",
                        "移动当前分支到该提交，保留暂存区和工作区。",
                        false,
                    ),
                    ResetKind::Mixed => (
                        "重置（Mixed）",
                        "移动当前分支到该提交，保留工作区，清空暂存区。",
                        false,
                    ),
                    ResetKind::Hard => (
                        "重置（Hard）",
                        "移动当前分支到该提交，并丢弃暂存区与工作区的所有更改。",
                        true,
                    ),
                };
                self.modal = Some(Modal::Confirm {
                    title: name.to_string(),
                    message: format!("将当前分支重置到 {short}：{detail}"),
                    confirm: "重置".to_string(),
                    danger,
                    op: Op::Reset { hash, kind },
                    label: "重置".to_string(),
                });
            }
            GraphAction::SetCompareBase(hash) => self.set_compare_base(hash),
            GraphAction::CompareWithBase(hash) => self.compare_with_base(hash),
            GraphAction::InteractiveRebaseFrom(base) => self.open_rebase_modal(base),
        }
    }

    fn open_rebase_modal(&mut self, base: String) {
        let Some(session) = &self.session else { return };
        if self.busy.is_some() {
            self.set_toast("有操作正在执行，请稍候再试".to_string(), true);
            return;
        }
        if let Some(operation) = session.operation {
            self.set_toast(
                format!(
                    "当前有未完成的{}，请先继续或中止它",
                    operation_label(operation).trim()
                ),
                true,
            );
            return;
        }
        if !session.status.is_empty() {
            self.set_toast(
                "工作区有未提交的更改：请先提交或暂存，再开始交互式 rebase".to_string(),
                true,
            );
            return;
        }
        if session.head_commit.as_deref() == Some(base.as_str()) {
            self.set_toast("该提交就是 HEAD，没有可重放的提交".to_string(), true);
            return;
        }
        let base_subject = session
            .commits
            .iter()
            .find(|commit| commit.hash == base)
            .map(|commit| commit.message.clone())
            .unwrap_or_default();
        match session.rebase_plan(&base) {
            Ok(items) if items.is_empty() => {
                self.set_toast("基准与该提交之间没有可重放的提交".to_string(), true);
            }
            Ok(items) => {
                self.modal = Some(Modal::Rebase {
                    base,
                    base_subject,
                    items,
                    error: String::new(),
                });
            }
            Err(error) => self.set_toast(format!("无法准备交互式 rebase：{error}"), true),
        }
    }

    /* ---------- comparing two commits ---------- */

    fn commit_subject(&self, hash: &str) -> String {
        self.session
            .as_ref()
            .and_then(|session| session.commits.iter().find(|c| c.hash == hash))
            .map(|commit| commit.message.clone())
            .unwrap_or_default()
    }

    fn set_compare_base(&mut self, hash: String) {
        let short = format::short_hash(&hash);
        self.compare_base = Some(hash.clone());
        // Keep an active comparison when a different base is chosen: A changes, B stays.
        if let Some((_, target)) = self.compare.clone() {
            if target != hash {
                self.compare = Some((hash, target));
                self.details_key = None;
                self.show_details = true;
                self.refresh_details();
            }
        }
        self.set_toast(
            format!("已选择比较基准 A：{short}（右键另一个提交选择“与基准比较”）"),
            false,
        );
    }

    fn compare_with_base(&mut self, target: String) {
        let Some(base) = self.compare_base.clone() else {
            self.set_toast("请先右键一个提交，选择“设为比较基准 A”".to_string(), true);
            return;
        };
        if base == target {
            self.set_toast("不能把同一个提交与自身比较".to_string(), true);
            return;
        }
        self.start_compare(base, target);
    }

    fn start_compare(&mut self, base: String, target: String) {
        self.compare = Some((base, target.clone()));
        self.selected = Some(target);
        self.selected_file = None;
        self.details_key = None;
        self.diff_cache = None;
        self.side_cache = None;
        self.all_diff_cache = None;
        self.show_details = true;
        self.refresh_details();
    }

    fn exit_compare_view(&mut self) {
        self.compare = None;
        self.details_key = None;
        self.diff_cache = None;
        self.side_cache = None;
        self.all_diff_cache = None;
        self.refresh_details();
    }

    fn swap_compare(&mut self) {
        let Some((base, target)) = self.compare.clone() else { return };
        self.compare_base = Some(target.clone());
        self.start_compare(target, base);
    }

    fn clear_compare_base(&mut self) {
        self.compare_base = None;
        if self.compare.is_some() {
            self.exit_compare_view();
        }
    }

    /* ---------- conflict resolution ---------- */

    fn open_conflict_editor(&mut self, focus: Option<&str>) {
        let Some(session) = &self.session else { return };
        let paths: Vec<String> = session
            .status
            .iter()
            .filter(|change| change.conflicted)
            .map(|change| change.path.clone())
            .collect();
        if paths.is_empty() {
            self.set_toast("当前没有需要解决的冲突文件".to_string(), true);
            return;
        }
        let files: Vec<ConflictFile> = paths
            .iter()
            .map(|path| ConflictFile::load(session, path))
            .collect();
        let selected = focus
            .and_then(|needle| files.iter().position(|file| file.path == needle))
            .unwrap_or(0);
        self.conflict_editor = Some(ConflictUi {
            selected,
            files,
            abort_armed: false,
            error: String::new(),
        });
    }

    /// Re-reads the conflicted file list into the open editor, keeping the selected path.
    fn refresh_conflict_editor(&mut self) {
        let Some(state) = &self.conflict_editor else { return };
        let selected_path = state.files.get(state.selected).map(|f| f.path.clone());
        let files: Vec<ConflictFile> = {
            let Some(session) = &self.session else {
                self.conflict_editor = None;
                return;
            };
            session
                .status
                .iter()
                .filter(|change| change.conflicted)
                .map(|change| ConflictFile::load(session, &change.path))
                .collect()
        };
        let selected = selected_path
            .and_then(|path| files.iter().position(|file| file.path == path))
            .unwrap_or(0);
        if let Some(state) = &mut self.conflict_editor {
            state.files = files;
            state.selected = selected.min(state.files.len().saturating_sub(1));
            state.abort_armed = false;
            state.error.clear();
        }
    }

    /// After every job completion / failure: open the resolver on new conflicts, refresh an open
    /// editor, or close it once the operation finished and nothing is left unresolved.
    fn sync_conflict_editor_after_reload(&mut self) {
        let Some(session) = &self.session else {
            self.conflict_editor = None;
            return;
        };
        let has_conflicts = session.status.iter().any(|change| change.conflicted);
        let operation = session.operation;
        if self.conflict_editor.is_none() {
            if operation.is_some() && has_conflicts {
                self.open_conflict_editor(None);
            }
            return;
        }
        if !has_conflicts && operation.is_none() {
            self.conflict_editor = None;
            return;
        }
        self.refresh_conflict_editor();
    }

    /// Inline banner shown at the top of the right pane while a merge / rebase / cherry-pick /
    /// revert is paused on conflicts.
    fn operation_banner(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let Some(session) = &self.session else { return };
        let Some(op) = session.operation else { return };
        let conflicts = session.status.iter().filter(|change| change.conflicted).count();
        let mut open_editor = false;
        let mut continue_op = false;
        let mut abort_op = false;
        let idle = self.busy.is_none();
        egui::Frame::NONE
            .fill(Color32::from_rgb(0x3a, 0x2c, 0x1a))
            .stroke(Stroke::new(1.0, theme::YELLOW.gamma_multiply(0.55)))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("{} 进行中", operation_label(op).trim()))
                            .size(12.0)
                            .strong()
                            .color(theme::YELLOW),
                    );
                    if conflicts > 0 {
                        ui.label(
                            RichText::new(format!("· 还有 {conflicts} 个冲突文件未解决"))
                                .size(11.5)
                                .color(theme::FG_PRIMARY),
                        );
                        if ui
                            .small_button("解决冲突…")
                            .on_hover_text("打开交互式冲突解决编辑器")
                            .clicked()
                        {
                            open_editor = true;
                        }
                    } else {
                        ui.label(
                            RichText::new("· 冲突已全部解决，可以继续")
                                .size(11.5)
                                .color(theme::GREEN),
                        );
                    }
                    if ui
                        .add_enabled(idle, egui::Button::new("继续").small())
                        .on_hover_text(format!("git {} --continue", op))
                        .clicked()
                    {
                        continue_op = true;
                    }
                    if ui
                        .add_enabled(idle, egui::Button::new("中止").small())
                        .on_hover_text(format!("git {} --abort", op))
                        .clicked()
                    {
                        abort_op = true;
                    }
                });
            });
        if open_editor {
            self.open_conflict_editor(None);
        } else if continue_op {
            let remaining = self
                .session
                .as_ref()
                .map(|session| session.status.iter().any(|change| change.conflicted))
                .unwrap_or(false);
            if remaining {
                self.open_conflict_editor(None);
                self.set_toast("还有冲突未解决，请先解决并暂存全部冲突文件".to_string(), true);
            } else {
                self.start_op(Op::ContinueOperation(op), "继续操作", ctx);
            }
        } else if abort_op {
            self.modal = Some(Modal::Confirm {
                title: "中止操作".to_string(),
                message: format!(
                    "确定中止正在进行的{}吗？仓库将恢复到操作开始前的状态。",
                    operation_label(op).trim()
                ),
                confirm: "中止".to_string(),
                danger: true,
                op: Op::AbortOperation(op),
                label: "中止操作".to_string(),
            });
        }
    }

    /// Interactive conflict-resolution editor (modal): per-hunk ours / theirs / both / custom
    /// choices, live write-back + staging, and continue / abort for the paused operation.
    fn show_conflict_editor(&mut self, ctx: &egui::Context) {
        if self.conflict_editor.is_none() {
            return;
        }
        let Some(session) = &self.session else {
            self.conflict_editor = None;
            return;
        };
        let operation = session.operation;
        let busy = self.busy.is_some();
        let total_conflicted = session
            .status
            .iter()
            .filter(|change| change.conflicted)
            .count();
        let mut close = false;
        let mut save_path: Option<String> = None;
        let mut continue_op: Option<&'static str> = None;
        let mut abort_op: Option<&'static str> = None;
        let state_holder = self.conflict_editor.as_mut().unwrap();
        let resp = egui::Modal::new(Id::new("ggs_conflict")).show(ctx, |ui| {
            ui.set_min_width(880.0);
            ui.set_max_width(1100.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("冲突解决")
                        .size(16.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                if let Some(op) = operation {
                    chip_label(
                        ui,
                        &format!("{} 进行中", operation_label(op).trim()),
                        Color32::from_rgba_unmultiplied(0xe0, 0xb4, 0x4a, 40),
                        theme::YELLOW,
                        Color32::from_rgb(0xf2, 0xdc, 0x9e),
                    );
                }
                ui.label(
                    RichText::new(format!("· 仍未解决 {total_conflicted} 个文件"))
                        .size(11.5)
                        .color(theme::FG_MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("关闭").clicked() {
                        close = true;
                    }
                });
            });
            ui.add_space(3.0);
            ui.label(
                RichText::new("逐个冲突块选择保留「当前（ours）」「传入（theirs）」「两者」或自定义文本；保存后写入文件并 git add。全部解决后点“继续”完成操作。")
                    .size(11.5)
                    .color(theme::FG_MUTED),
            );
            ui.add_space(6.0);
            ui.separator();

            if state_holder.files.is_empty() {
                ui.add_space(26.0);
                ui.vertical_centered(|ui| {
                    let text = if operation.is_some() {
                        "所有冲突文件都已解决并暂存。点击“继续”完成操作，或“中止”放弃。"
                    } else {
                        "当前没有冲突文件。"
                    };
                    ui.label(RichText::new(text).size(13.0).color(theme::GREEN));
                });
                ui.add_space(26.0);
            } else {
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(224.0);
                        ui.label(
                            RichText::new("冲突文件")
                                .size(11.0)
                                .strong()
                                .color(theme::FG_MUTED),
                        );
                        ui.add_space(3.0);
                        let entries: Vec<(usize, String)> = state_holder
                            .files
                            .iter()
                            .enumerate()
                            .map(|(index, file)| {
                                let count = file.conflicts();
                                let text = if file.load_error.is_some() {
                                    format!("!  {}", file.path)
                                } else if count == 0 {
                                    format!("✓  {}", file.path)
                                } else {
                                    format!("{count} 处  {}", file.path)
                                };
                                (index, text)
                            })
                            .collect();
                        ScrollArea::vertical()
                            .id_salt("conflict_file_list")
                            .max_height(430.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                for (index, text) in &entries {
                                    if ui
                                        .selectable_label(
                                            state_holder.selected == *index,
                                            RichText::new(text.as_str()).size(12.0),
                                        )
                                        .clicked()
                                    {
                                        state_holder.selected = *index;
                                    }
                                }
                            });
                    });
                    ui.separator();
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width());
                        let selected = state_holder.selected;
                        if let Some(file) = state_holder.files.get_mut(selected) {
                            let ConflictFile {
                                path,
                                segments,
                                choices,
                                load_error,
                                ..
                            } = file;
                            let conflict_count = choices.len();
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(path.as_str())
                                        .strong()
                                        .size(13.0)
                                        .color(theme::FG_PRIMARY),
                                );
                                ui.label(
                                    RichText::new(format!("{conflict_count} 处冲突"))
                                        .size(11.0)
                                        .color(theme::FG_MUTED),
                                );
                                if load_error.is_none() && conflict_count > 0 {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ui
                                            .add_enabled(!busy, egui::Button::new("全部采用当前"))
                                            .clicked()
                                        {
                                            for choice in choices.iter_mut() {
                                                *choice = Choice::Ours;
                                            }
                                        }
                                        if ui
                                            .add_enabled(!busy, egui::Button::new("全部采用传入"))
                                            .clicked()
                                        {
                                            for choice in choices.iter_mut() {
                                                *choice = Choice::Theirs;
                                            }
                                        }
                                    });
                                }
                            });
                            ui.add_space(4.0);
                            if let Some(error) = load_error {
                                ui.add_space(12.0);
                                ui.label(RichText::new(error.as_str()).size(12.0).color(theme::YELLOW));
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(
                                        "点击下方“标记为已解决（暂存）”可直接把当前工作区内容暂存；二进制文件请用外部工具处理后暂存。",
                                    )
                                    .size(11.5)
                                    .color(theme::FG_MUTED),
                                );
                            } else {
                                let mut conflict_index = 0usize;
                                ScrollArea::vertical()
                                    .id_salt("conflict_content")
                                    .max_height(400.0)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        for segment in segments.iter() {
                                            match segment {
                                                Segment::Plain(text) => {
                                                    let lines: Vec<&str> = text.lines().collect();
                                                    let keep = 6usize;
                                                    egui::Frame::NONE
                                                        .fill(theme::BG_ROOT)
                                                        .inner_margin(Margin::symmetric(8, 4))
                                                        .show(ui, |ui| {
                                                            if lines.len() > keep * 2 + 1 {
                                                                for line in lines.iter().take(keep) {
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            RichText::new(*line)
                                                                                .font(FontId::new(11.5, FontFamily::Monospace))
                                                                                .color(theme::FG_MUTED),
                                                                        )
                                                                        .truncate(),
                                                                    );
                                                                }
                                                                ui.label(
                                                                    RichText::new(format!(
                                                                        "…（省略 {} 行）",
                                                                        lines.len() - keep * 2
                                                                    ))
                                                                    .size(11.0)
                                                                    .color(theme::FG_MUTED),
                                                                );
                                                                for line in lines.iter().skip(lines.len() - keep) {
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            RichText::new(*line)
                                                                                .font(FontId::new(11.5, FontFamily::Monospace))
                                                                                .color(theme::FG_MUTED),
                                                                        )
                                                                        .truncate(),
                                                                    );
                                                                }
                                                            } else {
                                                                for line in &lines {
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            RichText::new(*line)
                                                                                .font(FontId::new(11.5, FontFamily::Monospace))
                                                                                .color(theme::FG_MUTED),
                                                                        )
                                                                        .truncate(),
                                                                    );
                                                                }
                                                            }
                                                        });
                                                    ui.add_space(2.0);
                                                }
                                                Segment::Conflict(hunk) => {
                                                    let ci = conflict_index;
                                                    conflict_index += 1;
                                                    ui.add_space(4.0);
                                                    egui::Frame::NONE
                                                        .fill(theme::BG_CARD)
                                                        .stroke(Stroke::new(1.0, theme::BORDER))
                                                        .corner_radius(6)
                                                        .inner_margin(Margin::symmetric(8, 6))
                                                        .show(ui, |ui| {
                                                            ui.horizontal(|ui| {
                                                                ui.label(
                                                                    RichText::new(format!("冲突块 #{}", ci + 1))
                                                                        .size(12.0)
                                                                        .strong()
                                                                        .color(theme::YELLOW),
                                                                );
                                                                if !hunk.base.is_empty() {
                                                                    ui.label(
                                                                        RichText::new(format!(
                                                                            "共同祖先（base：{}）：{} 行",
                                                                            hunk.base_label,
                                                                            hunk.base.len()
                                                                        ))
                                                                        .size(11.0)
                                                                        .color(theme::FG_MUTED),
                                                                    );
                                                                }
                                                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                                    let current = choices.get(ci).cloned().unwrap_or_default();
                                                                    if ui.selectable_label(matches!(current, Choice::Custom(_)), "自定义").clicked() {
                                                                        if !matches!(current, Choice::Custom(_)) {
                                                                            choices[ci] = Choice::Custom(conflict::choice_text(hunk, &current).trim_end().to_string());
                                                                        }
                                                                    }
                                                                    if ui.selectable_label(matches!(current, Choice::Both), "两者保留").clicked() {
                                                                        choices[ci] = Choice::Both;
                                                                    }
                                                                    if ui.selectable_label(matches!(current, Choice::Theirs), "传入（theirs）").clicked() {
                                                                        choices[ci] = Choice::Theirs;
                                                                    }
                                                                    if ui.selectable_label(matches!(current, Choice::Ours), "当前（ours）").clicked() {
                                                                        choices[ci] = Choice::Ours;
                                                                    }
                                                                });
                                                            });
                                                            ui.add_space(3.0);
                                                            ui.columns(2, |cols| {
                                                                let draw_side = |ui: &mut Ui, title: &str, label: &str, lines: &[String], fg: Color32, bg: Color32| {
                                                                    egui::Frame::NONE
                                                                        .fill(bg)
                                                                        .corner_radius(4)
                                                                        .inner_margin(Margin::symmetric(7, 5))
                                                                        .show(ui, |ui| {
                                                                            ui.set_width(ui.available_width());
                                                                            ui.label(
                                                                                RichText::new(format!("{title} · {label}"))
                                                                                    .size(11.0)
                                                                                    .strong()
                                                                                    .color(fg),
                                                                            );
                                                                            if lines.is_empty() {
                                                                                ui.label(
                                                                                    RichText::new("（无内容）")
                                                                                        .size(11.5)
                                                                                        .color(theme::FG_MUTED),
                                                                                );
                                                                            }
                                                                            for line in lines {
                                                                                ui.add(
                                                                                    egui::Label::new(
                                                                                        RichText::new(line.as_str())
                                                                                            .font(FontId::new(11.5, FontFamily::Monospace))
                                                                                            .color(theme::FG_PRIMARY),
                                                                                    )
                                                                                    .truncate(),
                                                                                );
                                                                            }
                                                                        });
                                                                };
                                                                draw_side(&mut cols[0], "当前（ours）", &hunk.ours_label, &hunk.ours, theme::DIFF_DEL_FG, theme::DIFF_DEL_BG);
                                                                draw_side(&mut cols[1], "传入（theirs）", &hunk.theirs_label, &hunk.theirs, theme::DIFF_ADD_FG, theme::DIFF_ADD_BG);
                                                            });
                                                            if let Some(choice) = choices.get_mut(ci) {
                                                                if let Choice::Custom(text) = choice {
                                                                    ui.add_space(4.0);
                                                                    ui.label(
                                                                        RichText::new("自定义合并结果")
                                                                            .size(11.0)
                                                                            .color(theme::FG_MUTED),
                                                                    );
                                                                    ui.add(
                                                                        egui::TextEdit::multiline(text)
                                                                            .font(FontId::new(11.5, FontFamily::Monospace))
                                                                            .desired_rows(3)
                                                                            .desired_width(f32::INFINITY),
                                                                    );
                                                                }
                                                            }
                                                        });
                                                    ui.add_space(4.0);
                                                }
                                            }
                                        }
                                    });
                            }
                        }
                    });
                });
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            if !state_holder.error.is_empty() {
                ui.label(
                    RichText::new(&state_holder.error)
                        .size(12.0)
                        .color(theme::RED),
                );
                ui.add_space(4.0);
            }
            ui.horizontal(|ui| {
                let selected = state_holder.selected;
                if let Some(file) = state_holder.files.get(selected) {
                    let path = file.path.clone();
                    let count = file.conflicts();
                    let can_save = !busy;
                    let label = if file.load_error.is_some() || count == 0 {
                        "标记为已解决（暂存）"
                    } else {
                        "保存并暂存此文件"
                    };
                    if ui
                        .add_enabled(
                            can_save,
                            egui::Button::new(
                                RichText::new(label).strong().color(Color32::WHITE),
                            )
                            .fill(theme::ACCENT_SOFT),
                        )
                        .on_hover_text("把解决后的内容写入文件并执行 git add")
                        .clicked()
                    {
                        save_path = Some(path);
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(op) = operation {
                        let abort_label = if state_holder.abort_armed {
                            "确认中止？"
                        } else {
                            "中止操作"
                        };
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(abort_label).fill(if state_holder.abort_armed {
                                    theme::RED.gamma_multiply(0.8)
                                } else {
                                    theme::BG_CARD
                                }),
                            )
                            .clicked()
                        {
                            if state_holder.abort_armed {
                                abort_op = Some(op);
                            } else {
                                state_holder.abort_armed = true;
                            }
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(
                                    RichText::new(format!(
                                        "继续{}",
                                        operation_label(op).trim()
                                    ))
                                    .strong()
                                    .color(Color32::WHITE),
                                )
                                .fill(theme::ACCENT_SOFT),
                            )
                            .on_hover_text("冲突全部解决并暂存后继续完成操作")
                            .clicked()
                        {
                            continue_op = Some(op);
                        }
                    }
                });
            });
        });

        if let Some(path) = save_path {
            let plan = self
                .conflict_editor
                .as_ref()
                .and_then(|state| state.files.iter().find(|file| file.path == path))
                .map(|file| (file.load_error.is_some(), file.resolved_content()));
            if let Some((load_error, content)) = plan {
                if load_error {
                    self.start_op(Op::Stage(path), "标记为已解决", ctx);
                } else {
                    self.start_op(Op::ResolveFile { path, content }, "保存并暂存", ctx);
                }
            }
        } else if let Some(op) = abort_op {
            self.start_op(Op::AbortOperation(op), "中止操作", ctx);
        } else if let Some(op) = continue_op {
            let remaining = self
                .session
                .as_ref()
                .map(|session| session.status.iter().any(|change| change.conflicted))
                .unwrap_or(false);
            if remaining {
                if let Some(state) = &mut self.conflict_editor {
                    state.error =
                        "还有冲突文件未解决：请先逐个保存并暂存所有冲突文件".to_string();
                }
            } else {
                self.start_op(Op::ContinueOperation(op), "继续操作", ctx);
            }
        } else if close || resp.should_close() {
            self.conflict_editor = None;
        }
    }

    /* ---------- remote prompt (pushing a repo without a remote) ---------- */

    fn open_remote_prompt(&mut self, branch: String) {
        self.remote_prompt = Some(RemotePrompt {
            name: "origin".to_string(),
            url: String::new(),
            branch,
            error: String::new(),
        });
    }

    fn show_remote_prompt(&mut self, ctx: &egui::Context) {
        let Some(root) = self.session.as_ref().map(|session| session.root.clone()) else {
            self.remote_prompt = None;
            return;
        };
        let mut chosen: Option<bool> = None;
        let mut close = false;
        let resp = {
            let Some(prompt) = self.remote_prompt.as_mut() else {
                return;
            };
            egui::Modal::new(Id::new("ggs_remote_prompt")).show(ctx, |ui| {
                ui.set_min_width(560.0);
                ui.set_max_width(700.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("配置远程仓库")
                            .size(16.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("取消").clicked() {
                            close = true;
                        }
                    });
                });
                ui.label(
                    RichText::new(format!(
                        "推送分支 {} 需要一个远程仓库。填写远程名称与地址；如果同名远程已存在，会直接更新它的地址，不会重复添加。",
                        prompt.branch
                    ))
                    .size(12.0)
                    .color(theme::FG_SECONDARY),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("远程名称");
                    ui.add(
                        egui::TextEdit::singleline(&mut prompt.name)
                            .hint_text("origin")
                            .desired_width(110.0),
                    );
                    ui.label("远程地址");
                    ui.add(
                        egui::TextEdit::singleline(&mut prompt.url)
                            .hint_text("https://github.com/owner/repo.git 或 git@github.com:owner/repo.git")
                            .desired_width(390.0),
                    );
                });
                ui.label(
                    RichText::new("支持 HTTPS、SSH（git@host:owner/repo.git）或本地路径；保存后可在「设置 → 身份、远程、分支跟踪与凭据…」继续修改。")
                        .size(11.0)
                        .color(theme::FG_MUTED),
                );
                ui.add_space(4.0);
                if !prompt.error.is_empty() {
                    ui.label(RichText::new(&prompt.error).size(12.0).color(theme::RED));
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let ready = !prompt.url.trim().is_empty();
                    if ui
                        .add_enabled(ready, egui::Button::new("保存并推送"))
                        .on_hover_text(format!("添加或更新远程 {} 的地址，随后推送分支 {}", prompt.name.trim(), prompt.branch))
                        .clicked()
                    {
                        chosen = Some(true);
                    }
                    if ui
                        .add_enabled(ready, egui::Button::new("仅保存远程"))
                        .on_hover_text("只保存远程地址，稍后自己点推送")
                        .clicked()
                    {
                        chosen = Some(false);
                    }
                    if ui.button("取消").clicked() {
                        close = true;
                    }
                });
            })
        };
        if close || resp.should_close() {
            self.remote_prompt = None;
            return;
        }
        let Some(push_after) = chosen else { return };
        let (name, url, branch) = {
            let Some(prompt) = self.remote_prompt.as_ref() else {
                return;
            };
            (prompt.name.clone(), prompt.url.clone(), prompt.branch.clone())
        };
        let clean_name = name.trim().to_string();
        let existing = creds::list_remotes(&root)
            .into_iter()
            .any(|(n, _)| n == clean_name);
        let result = if existing {
            creds::set_remote_url(&root, &clean_name, &url).map(|()| true)
        } else {
            creds::add_remote(&root, &name, &url).map(|()| false)
        };
        match result {
            Ok(updated) => {
                self.sync_session_remotes(&root);
                self.remote_prompt = None;
                if push_after {
                    self.start_op(
                        Op::Push {
                            branch,
                            has_upstream: false,
                            remote: clean_name,
                        },
                        "推送",
                        ctx,
                    );
                } else {
                    self.set_toast(
                        if updated {
                            format!("已更新远程 {clean_name} 的地址，现在可以推送")
                        } else {
                            format!("已添加远程 {clean_name}，现在可以推送")
                        },
                        false,
                    );
                }
            }
            Err(error) => {
                if let Some(prompt) = self.remote_prompt.as_mut() {
                    prompt.error = error;
                }
            }
        }
    }

    /* ---------- SSH keys and credentials ---------- */

    fn open_credentials(&mut self) {
        let Some(session) = &self.session else { return };
        let root = session.root.clone();
        let local_name = creds::get_identity_scoped(&root, "user.name", false);
        let local_email = creds::get_identity_scoped(&root, "user.email", false);
        let global_name = creds::get_identity_scoped(&root, "user.name", true);
        let global_email = creds::get_identity_scoped(&root, "user.email", true);
        let system_name = creds::get_system_config(&root, "user.name");
        let system_email = creds::get_system_config(&root, "user.email");
        let effective_name = creds::get_identity(&root, "user.name");
        let effective_email = creds::get_identity(&root, "user.email");
        let helper_current = creds::global_credential_helper(&root);
        let proxy_current = creds::global_proxy(&root);
        let remotes = creds::list_remotes(&root)
            .into_iter()
            .map(|(name, url)| CredRemoteUi {
                original: url.clone(),
                name,
                url,
                confirm_remove: false,
            })
            .collect();
        let keys = creds::list_keys();
        let new_key_comment = if effective_email.is_empty() {
            "git-graph-studio".to_string()
        } else {
            effective_email.clone()
        };
        let local_override = !local_name.is_empty() || !local_email.is_empty();
        let mut state = CredUi {
            section: CredSection::Identity,
            local_name,
            local_email,
            local_override,
            global_name,
            global_email,
            system_name,
            system_email,
            effective_name,
            effective_email,
            keys,
            new_key_name: String::new(),
            new_key_comment,
            host: "github.com".to_string(),
            testing: false,
            test_rx: None,
            test_output: None,
            helper_current: helper_current.clone(),
            helper_input: helper_current,
            proxy_current: proxy_current.clone(),
            proxy_input: proxy_current,
            remotes,
            new_remote_name: String::new(),
            new_remote_url: String::new(),
            branches: Vec::new(),
            remote_branches: Vec::new(),
            error: String::new(),
            note: String::new(),
        };
        refresh_cred_branches(&root, &mut state);
        self.cred_ui = Some(state);
    }

    /// Keeps the session's remote names in step with `git remote` after add / remove, so the
    /// fetch / pull / push menus pick up the change without a full repository reload.
    fn sync_session_remotes(&mut self, root: &Path) {
        if let Some(session) = &mut self.session {
            session.remotes = creds::list_remotes(root)
                .into_iter()
                .map(|(name, _)| name)
                .collect();
        }
    }

    fn poll_cred_test(&mut self, ctx: &egui::Context) {
        let Some(state) = self.cred_ui.as_mut() else { return };
        let Some(rx) = state.test_rx.as_ref() else { return };
        match rx.try_recv() {
            Ok(output) => {
                state.test_output = Some(output);
                state.testing = false;
                state.test_rx = None;
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(150));
            }
            Err(TryRecvError::Disconnected) => {
                state.testing = false;
                state.test_rx = None;
                state.test_output = Some("SSH 测试线程意外退出".to_string());
            }
        }
    }

    fn show_credentials(&mut self, ctx: &egui::Context) {
        if self.cred_ui.is_none() {
            return;
        }
        let Some(root) = self.session.as_ref().map(|session| session.root.clone()) else {
            self.cred_ui = None;
            return;
        };
        let active_key = self.ssh_key.clone();
        let mut actions: Vec<CredAction> = Vec::new();
        let mut close = false;
        let state = self.cred_ui.as_mut().unwrap();
        let resp = egui::Modal::new(Id::new("ggs_credentials")).show(ctx, |ui| {
            ui.set_width(906.0);
            ui.set_max_width(920.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("仓库配置与凭据")
                        .size(16.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("身份 · 远程 · 分支跟踪 · SSH · 代理")
                        .size(11.0)
                        .color(theme::FG_MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("关闭").clicked() {
                        close = true;
                    }
                });
            });
            ui.label(
                RichText::new("所有设置直接写入本机 git 配置与 ~/.ssh；各作用域互相独立，应用自身不保存密码或令牌。")
                    .size(11.5)
                    .color(theme::FG_MUTED),
            );
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);
            const BODY_H: f32 = 548.0;
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    Vec2::new(182.0, BODY_H),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let entries = [
                            (CredSection::Identity, "身份", "本仓库 / 全局 / 系统"),
                            (CredSection::Remotes, "远程地址", "add / set-url / remove"),
                            (CredSection::Branches, "分支跟踪", "本地分支 → 远程分支"),
                            (CredSection::Ssh, "SSH 密钥", "选钥、生成与测试"),
                            (CredSection::Https, "HTTPS 凭据", "credential.helper"),
                            (CredSection::Proxy, "网络代理", "http.proxy / https.proxy"),
                        ];
                        for (section, title, hint) in entries {
                            let selected = state.section == section;
                            let color = if selected { Color32::WHITE } else { theme::FG_SECONDARY };
                            let resp = ui.add_sized(
                                [ui.available_width(), 46.0],
                                egui::Button::new(
                                    RichText::new(format!("{title}\n{hint}"))
                                        .size(11.5)
                                        .color(color),
                                )
                                .fill(if selected {
                                    theme::BG_SELECTED
                                } else {
                                    Color32::TRANSPARENT
                                })
                                .stroke(if selected {
                                    Stroke::new(1.0, theme::ACCENT_SOFT)
                                } else {
                                    Stroke::new(0.0, Color32::TRANSPARENT)
                                })
                                .corner_radius(6),
                            );
                            if resp.clicked() {
                                state.section = section;
                            }
                        }
                        ui.add_space(8.0);
                        cred_card(ui, |ui| {
                            ui.label(
                                RichText::new("作用域说明")
                                    .size(10.5)
                                    .strong()
                                    .color(theme::FG_SECONDARY),
                            );
                            ui.label(
                                RichText::new("本仓库写入 .git/config（--local）；全局写入 ~/.gitconfig（--global）；系统级只读展示。保存任一层都不会改动其他层。")
                                    .size(10.5)
                                    .color(theme::FG_MUTED),
                            );
                        });
                    },
                );
                // Fixed-height rule between navigation and page. Using `ui.separator()` here
                // would take `ui.available_height()` from the modal's Area, which grows every
                // frame and stretches the dialog until it overflows the screen.
                let (rule_rect, _) = ui.allocate_exact_size(Vec2::new(6.0, BODY_H), Sense::hover());
                ui.painter().vline(
                    rule_rect.center().x,
                    rule_rect.y_range(),
                    Stroke::new(1.0, theme::BORDER_SOFT),
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(688.0, BODY_H),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ScrollArea::vertical()
                            .id_salt("cred_scroll")
                            .max_height(BODY_H)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_width(674.0);
                                match state.section {
                                    CredSection::Identity => {
                                        cred_identity_page(ui, state, &mut actions)
                                    }
                                    CredSection::Remotes => {
                                        cred_remotes_page(ui, state, &mut actions)
                                    }
                                    CredSection::Branches => {
                                        cred_branches_page(ui, state, &mut actions)
                                    }
                                    CredSection::Ssh => {
                                        cred_ssh_page(ui, state, &mut actions, &active_key, ctx)
                                    }
                                    CredSection::Https => {
                                        cred_https_page(ui, state, &mut actions)
                                    }
                                    CredSection::Proxy => {
                                        cred_proxy_page(ui, state, &mut actions)
                                    }
                                }
                                ui.add_space(8.0);
                            });
                    },
                );
            });
            ui.add_space(4.0);
            if !state.error.is_empty() {
                ui.label(RichText::new(&state.error).size(12.0).color(theme::RED));
            }
            if !state.note.is_empty() {
                ui.label(RichText::new(&state.note).size(12.0).color(theme::GREEN));
            }
        });
        if close || resp.should_close() {
            self.cred_ui = None;
            return;
        }
        let mut message_error: Option<String> = None;
        let mut note: Option<String> = None;
        for action in actions {
            match action {
                CredAction::SaveIdentity { name, email, global } => {
                    if name.trim().is_empty() || email.trim().is_empty() {
                        message_error = Some("user.name 与 user.email 都不能为空".to_string());
                        continue;
                    }
                    let result = creds::set_identity(&root, "user.name", &name, global)
                        .and_then(|_| creds::set_identity(&root, "user.email", &email, global));
                    match result {
                        Ok(()) => {
                            if let Some(state) = &mut self.cred_ui {
                                if global {
                                    state.global_name = name.trim().to_string();
                                    state.global_email = email.trim().to_string();
                                } else {
                                    state.local_name = name.trim().to_string();
                                    state.local_email = email.trim().to_string();
                                    state.local_override = true;
                                }
                                state.effective_name = creds::get_identity(&root, "user.name");
                                state.effective_email = creds::get_identity(&root, "user.email");
                            }
                            note = Some(format!(
                                "已保存身份到{}配置：{} <{}>",
                                if global { "全局" } else { "本仓库" },
                                name.trim(),
                                email.trim()
                            ));
                        }
                        Err(error) => message_error = Some(error),
                    }
                }
                CredAction::ClearLocalIdentity => {
                    let result = creds::unset_identity(&root, "user.name", false)
                        .and_then(|_| creds::unset_identity(&root, "user.email", false));
                    match result {
                        Ok(()) => {
                            if let Some(state) = &mut self.cred_ui {
                                state.local_name.clear();
                                state.local_email.clear();
                                state.local_override = false;
                                state.effective_name = creds::get_identity(&root, "user.name");
                                state.effective_email = creds::get_identity(&root, "user.email");
                            }
                            note = Some("已清除本仓库的身份设置，此仓库提交将使用全局身份".to_string());
                        }
                        Err(error) => message_error = Some(error),
                    }
                }
                CredAction::SelectKey(key) => {
                    note = Some(match &key {
                        Some(path) => format!("已选择 SSH 密钥：{path}"),
                        None => "已取消指定 SSH 密钥，恢复默认 ssh / ssh-agent".to_string(),
                    });
                    self.ssh_key = key;
                    self.save_config();
                }
                CredAction::GenerateKey { name, comment } => match creds::generate_key(&name, &comment) {
                    Ok(key) => {
                        let path = key.path.to_string_lossy().to_string();
                        self.ssh_key = Some(path);
                        self.save_config();
                        ctx.copy_text(key.public_key.clone());
                        note = Some(format!(
                            "已生成 {}（{}），自动选中并把公钥复制到剪贴板；请把公钥添加到代码托管平台",
                            key.path.display(),
                            key.kind
                        ));
                        if let Some(state) = &mut self.cred_ui {
                            state.keys = creds::list_keys();
                            state.new_key_name.clear();
                        }
                    }
                    Err(error) => message_error = Some(error),
                },
                CredAction::TestSsh { host } => {
                    let key_path = self.ssh_key.clone().map(PathBuf::from);
                    let (tx, rx) = channel::<String>();
                    std::thread::spawn(move || {
                        let _ = tx.send(creds::test_connection(&host, key_path.as_deref()));
                    });
                    if let Some(state) = &mut self.cred_ui {
                        state.testing = true;
                        state.test_output = None;
                        state.test_rx = Some(rx);
                    }
                }
                CredAction::SaveHelper(value) => {
                    match creds::set_global_credential_helper(&root, &value) {
                        Ok(()) => {
                            let cleaned = value.trim().to_string();
                            if let Some(state) = &mut self.cred_ui {
                                state.helper_current = cleaned.clone();
                            }
                            note = Some(if cleaned.is_empty() {
                                "已清除全局 credential.helper".to_string()
                            } else {
                                format!("已设置全局 credential.helper = {cleaned}")
                            });
                        }
                        Err(error) => message_error = Some(error),
                    }
                }
                CredAction::SaveProxy(value) => {
                    match creds::set_global_proxy(&root, &value) {
                        Ok(saved) => {
                            if let Some(state) = &mut self.cred_ui {
                                state.proxy_current = saved.clone();
                                state.proxy_input = saved.clone();
                            }
                            note = Some(if saved.is_empty() {
                                "已清除全局 Git 代理（http.proxy / https.proxy）".to_string()
                            } else {
                                format!("已设置全局 Git 代理为 {saved}")
                            });
                        }
                        Err(error) => message_error = Some(error),
                    }
                }
                CredAction::SetRemoteUrl { remote, url } => {
                    match creds::set_remote_url(&root, &remote, &url) {
                        Ok(()) => {
                            let cleaned = url.trim().to_string();
                            if let Some(state) = &mut self.cred_ui {
                                if let Some(row) = state.remotes.iter_mut().find(|row| row.name == remote) {
                                    row.url = cleaned.clone();
                                    row.original = cleaned.clone();
                                    row.confirm_remove = false;
                                }
                            }
                            note = Some(format!("远程 {remote} 地址已更新为 {cleaned}"));
                        }
                        Err(error) => message_error = Some(error),
                    }
                }
                CredAction::AddRemote { name, url } => match creds::add_remote(&root, &name, &url) {
                    Ok(()) => {
                        let clean_name = name.trim().to_string();
                        let clean_url = url.trim().to_string();
                        if let Some(state) = &mut self.cred_ui {
                            state.remotes.push(CredRemoteUi {
                                name: clean_name.clone(),
                                url: clean_url.clone(),
                                original: clean_url.clone(),
                                confirm_remove: false,
                            });
                            state.new_remote_name.clear();
                            state.new_remote_url.clear();
                            refresh_cred_branches(&root, state);
                        }
                        self.sync_session_remotes(&root);
                        note = Some(format!("已添加远程 {clean_name}：{clean_url}"));
                    }
                    Err(error) => message_error = Some(error),
                },
                CredAction::RemoveRemote { name } => match creds::remove_remote(&root, &name) {
                    Ok(()) => {
                        if let Some(state) = &mut self.cred_ui {
                            state.remotes.retain(|row| row.name != name);
                            refresh_cred_branches(&root, state);
                        }
                        self.sync_session_remotes(&root);
                        self.reload_repo();
                        note = Some(format!("已删除远程 {name}"));
                    }
                    Err(error) => message_error = Some(error),
                },
                CredAction::SetUpstream { branch, remote, remote_branch } => {
                    match creds::set_branch_upstream(&root, &branch, &remote, &remote_branch) {
                        Ok(()) => {
                            if let Some(state) = &mut self.cred_ui {
                                refresh_cred_branches(&root, state);
                            }
                            self.reload_repo();
                            note = Some(format!(
                                "分支 {branch} 的上游已设为 {remote}/{remote_branch}（仅写入本仓库 .git/config）"
                            ));
                        }
                        Err(error) => message_error = Some(error),
                    }
                }
                CredAction::UnsetUpstream { branch } => {
                    match creds::unset_branch_upstream(&root, &branch) {
                        Ok(()) => {
                            if let Some(state) = &mut self.cred_ui {
                                refresh_cred_branches(&root, state);
                            }
                            self.reload_repo();
                            note = Some(format!("已取消分支 {branch} 的上游跟踪（仅影响本仓库）"));
                        }
                        Err(error) => message_error = Some(error),
                    }
                }
            }
        }
        if let Some(state) = &mut self.cred_ui {
            if let Some(error) = message_error {
                state.error = error;
                state.note.clear();
            } else if let Some(message) = note {
                state.note = message;
                state.error.clear();
            }
        }
    }

    /* ---------- panels ---------- */

    fn compare_bar(&mut self, ui: &mut Ui, _ctx: &egui::Context) {
        let Some(base) = self.compare_base.clone() else { return };
        let mut swap = false;
        let mut exit = false;
        let mut clear = false;
        let shorten = |text: &str| -> String {
            let mut chars = text.chars();
            let head: String = chars.by_ref().take(34).collect();
            if chars.next().is_some() {
                format!("{head}…")
            } else {
                head
            }
        };
        let base_text = format!(
            "A {} {}",
            format::short_hash(&base),
            shorten(&self.commit_subject(&base))
        );
        let active = self.compare.as_ref().map(|(_, target)| {
            (
                format!(
                    "B {} {}",
                    format::short_hash(target),
                    shorten(&self.commit_subject(target))
                ),
                format::short_hash(target),
            )
        });
        egui::Frame::NONE
            .fill(Color32::from_rgb(0x21, 0x28, 0x34))
            .inner_margin(Margin::symmetric(10, 4))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("比较")
                            .size(11.0)
                            .strong()
                            .color(theme::ACCENT),
                    );
                    if let Some((target_text, _)) = &active {
                        ui.label(
                            RichText::new(&base_text)
                                .size(11.5)
                                .font(FontId::new(11.5, FontFamily::Monospace))
                                .color(theme::FG_PRIMARY),
                        )
                        .on_hover_text("基准 A（旧）");
                        ui.label(RichText::new("→").size(11.5).color(theme::FG_MUTED));
                        ui.label(
                            RichText::new(target_text)
                                .size(11.5)
                                .font(FontId::new(11.5, FontFamily::Monospace))
                                .color(theme::FG_PRIMARY),
                        )
                        .on_hover_text("目标 B（新）");
                    } else {
                        ui.label(
                            RichText::new(&base_text)
                                .size(11.5)
                                .font(FontId::new(11.5, FontFamily::Monospace))
                                .color(theme::FG_PRIMARY),
                        )
                        .on_hover_text("比较基准 A（旧）");
                        ui.label(
                            RichText::new("· 右键另一个提交，选择“与基准比较”")
                                .size(11.0)
                                .color(theme::FG_MUTED),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("清除基准").clicked() {
                            clear = true;
                        }
                        if active.is_some() {
                            if ui.small_button("退出比较").clicked() {
                                exit = true;
                            }
                            if ui.small_button("交换 A ↔ B").clicked() {
                                swap = true;
                            }
                        }
                    });
                });
            });
        if swap {
            self.swap_compare();
        } else if exit {
            self.exit_compare_view();
        } else if clear {
            self.clear_compare_base();
        }
    }

    fn menu_bar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let has_repo = self.session.is_some();
        let idle = self.busy.is_none();
        let mut action: Option<BarAction> = None;
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("文件", |ui| {
                if ui.button("打开仓库…").clicked() {
                    action = Some(BarAction::OpenDialog);
                    ui.close();
                }
                if ui.add_enabled(has_repo, egui::Button::new("刷新")).clicked() {
                    action = Some(BarAction::Refresh);
                    ui.close();
                }
                ui.separator();
                if ui.button("退出").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("分支", |ui| {
                if ui
                    .add_enabled(has_repo && idle, egui::Button::new("新建分支…"))
                    .clicked()
                {
                    action = Some(BarAction::NewBranchAtHead);
                    ui.close();
                }
                if ui
                    .add_enabled(has_repo && idle, egui::Button::new("新建标签…"))
                    .clicked()
                {
                    action = Some(BarAction::NewTagAtHead);
                    ui.close();
                }
                ui.separator();
                if ui
                    .add_enabled(has_repo && idle, egui::Button::new("获取远程更新"))
                    .clicked()
                {
                    action = Some(BarAction::Fetch);
                    ui.close();
                }
                if ui
                    .add_enabled(has_repo && idle, egui::Button::new("拉取"))
                    .clicked()
                {
                    action = Some(BarAction::Pull);
                    ui.close();
                }
                if ui
                    .add_enabled(has_repo && idle, egui::Button::new("推送"))
                    .clicked()
                {
                    action = Some(BarAction::Push);
                    ui.close();
                }
            });
            ui.menu_button("视图", |ui| {
                if let Some(session) = &self.session {
                    let mut first_parent = session.first_parent_only;
                    if ui.checkbox(&mut first_parent, "仅显示第一父提交").clicked() {
                        action = Some(BarAction::ToggleFirstParent);
                        ui.close();
                    }
                    let mut show_tags = session.show_tags;
                    if ui.checkbox(&mut show_tags, "显示标签").clicked() {
                        action = Some(BarAction::ToggleTags);
                        ui.close();
                    }
                    let mut show_remotes = session.show_remote_branches;
                    if ui.checkbox(&mut show_remotes, "显示远程分支").clicked() {
                        action = Some(BarAction::ToggleRemotes);
                        ui.close();
                    }
                    ui.separator();
                    let mut show_details = self.show_details;
                    if ui.checkbox(&mut show_details, "显示文件更改面板").clicked() {
                        action = Some(BarAction::ToggleDetails);
                        ui.close();
                    }
                }
            });
            ui.menu_button("设置", |ui| {
                if ui
                    .add_enabled(has_repo, egui::Button::new("身份、远程、分支跟踪与凭据…"))
                    .on_hover_text("管理仓库/全局/系统身份、远程地址、本地分支的上游跟踪、SSH 密钥、HTTPS 凭据助手与网络代理")
                    .clicked()
                {
                    action = Some(BarAction::OpenCredentials);
                    ui.close();
                }
            });
            ui.menu_button("帮助", |ui| {
                if ui.button("关于 Git Graph Studio").clicked() {
                    self.about = true;
                    ui.close();
                }
            });
        });
        if let Some(action) = action {
            self.apply_bar_action(action, ctx);
        }
    }

    fn toolbar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let mut action: Option<BarAction> = None;
        let mut filter_changed = false;
        let mut clear_focus = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if ui
                .button("打开仓库")
                .on_hover_text("选择一个本地 Git 仓库文件夹")
                .clicked()
            {
                action = Some(BarAction::OpenDialog);
            }
            if ui
                .add_enabled(self.busy.is_none(), egui::Button::new("刷新"))
                .on_hover_text("重新读取分支、提交与工作区状态（F5）")
                .clicked()
            {
                action = Some(BarAction::Refresh);
            }
            if let Some(session) = &self.session {
                ui.separator();
                let head_text = match (&session.branch_head, &session.head_commit) {
                    (Some(name), _) => format!("HEAD → {name}"),
                    (None, Some(hash)) => format!("分离 HEAD @ {}", format::short_hash(hash)),
                    (None, None) => "空仓库（尚无提交）".to_string(),
                };
                egui::ComboBox::from_id_salt("branch_picker")
                    .selected_text(RichText::new(head_text).color(theme::ACCENT))
                    .width(170.0)
                    .show_ui(ui, |ui| {
                        if session.branch_refs.is_empty() {
                            ui.label(RichText::new("没有本地分支").color(theme::FG_MUTED));
                        }
                        for (name, _) in &session.branch_refs {
                            let is_head = session.branch_head.as_deref() == Some(name.as_str());
                            if ui.selectable_label(is_head, name).clicked() {
                                if !is_head {
                                    action = Some(BarAction::Checkout(name.clone()));
                                }
                                ui.close();
                            }
                        }
                    });
                ui.separator();
                let idle = self.busy.is_none();
                if ui
                    .add_enabled(idle, egui::Button::new("拉取"))
                    .on_hover_text("git pull")
                    .clicked()
                {
                    action = Some(BarAction::Pull);
                }
                if ui
                    .add_enabled(idle, egui::Button::new("推送"))
                    .on_hover_text("git push（没有上游时推送并设置上游）")
                    .clicked()
                {
                    action = Some(BarAction::Push);
                }
                if ui
                    .add_enabled(idle, egui::Button::new("获取"))
                    .on_hover_text("git fetch --all --prune")
                    .clicked()
                {
                    action = Some(BarAction::Fetch);
                }
                ui.separator();
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text("搜索提交 / 作者 / 哈希 / 分支（Ctrl+F）")
                        .desired_width(230.0),
                );
                if search.changed() {
                    filter_changed = true;
                }
                if self.focus_search {
                    search.request_focus();
                    self.focus_search = false;
                }
                if search.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    clear_focus = true;
                    search.surrender_focus();
                }
                ui.separator();
                if ui
                    .selectable_label(session.first_parent_only, "仅第一父")
                    .on_hover_text("只跟随每个合并提交的第一父提交")
                    .clicked()
                {
                    action = Some(BarAction::ToggleFirstParent);
                }
                if ui
                    .selectable_label(session.show_tags, "标签")
                    .on_hover_text("在图中显示标签引用")
                    .clicked()
                {
                    action = Some(BarAction::ToggleTags);
                }
                if ui
                    .selectable_label(session.show_remote_branches, "远程分支")
                    .on_hover_text("在图中显示远程跟踪分支")
                    .clicked()
                {
                    action = Some(BarAction::ToggleRemotes);
                }
                ui.separator();
                if ui
                    .selectable_label(self.show_details, "文件面板")
                    .on_hover_text("展开或收起右侧的更改文件面板；收起后提交图占满整个窗口")
                    .clicked()
                {
                    action = Some(BarAction::ToggleDetails);
                }
            }
        });
        if clear_focus {
            self.filter.clear();
            filter_changed = true;
        }
        if filter_changed {
            self.rebuild_rows();
            if !self.rows.is_empty() {
                self.scroll_to_row = Some(0);
            }
        }
        if let Some(action) = action {
            self.apply_bar_action(action, ctx);
        }
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        self.load_more = false;
        ui.horizontal(|ui| {
            if let Some(session) = &self.session {
                ui.label(
                    RichText::new(session.root.display().to_string())
                        .size(11.0)
                        .color(theme::FG_MUTED),
                );
                ui.separator();
                let count_text = if session.more_commits {
                    format!("已加载 {} 个提交（还有更多）", session.commits.len())
                } else {
                    format!("{} 个提交", session.commits.len())
                };
                ui.label(RichText::new(count_text).size(11.0).color(theme::FG_MUTED));
                if session.more_commits {
                    if ui.small_button("加载更多").clicked() {
                        self.load_more = true;
                    }
                }
                if let Some(job) = &self.busy {
                    ui.separator();
                    ui.spinner();
                    ui.label(
                        RichText::new(format!("{}…", job.label))
                            .size(11.0)
                            .color(theme::ACCENT),
                    );
                }
            } else {
                ui.label(RichText::new("未打开仓库").size(11.0).color(theme::FG_MUTED));
            }
        });
        if self.load_more {
            self.load_more_commits();
        }
    }

    fn sidebar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let mut action: Option<SideAction> = None;
        if self.session.is_none() {
            return;
        }
        ScrollArea::vertical()
            .id_salt("sidebar_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let Some(session) = &self.session else { return };
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(
                    RichText::new(session.name())
                        .size(15.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.label(
                    RichText::new(session.root.display().to_string())
                        .size(10.5)
                        .color(theme::FG_MUTED),
                );
                ui.add_space(6.0);

                egui::Frame::NONE
                    .fill(theme::BG_CARD)
                    .corner_radius(6)
                    .inner_margin(Margin::symmetric(9, 7))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let (text, sub) = match (&session.branch_head, &session.upstream) {
                            (Some(branch), Some(upstream)) => {
                                (format!("HEAD → {branch}"), format!("跟踪 {upstream}"))
                            }
                            (Some(branch), None) => {
                                (format!("HEAD → {branch}"), "未设置上游分支".to_string())
                            }
                            (None, _) => (
                                "分离 HEAD".to_string(),
                                session
                                    .head_commit
                                    .as_deref()
                                    .map(format::short_hash)
                                    .unwrap_or_else(|| "尚无提交".to_string()),
                            ),
                        };
                        ui.label(RichText::new(text).color(theme::ACCENT).strong().size(13.0));
                        ui.label(RichText::new(sub).size(10.5).color(theme::FG_MUTED));
                    });
                ui.add_space(4.0);

                // ---- working tree ----
                section_header(ui, "工作区", 0, false);
                let dirty = session.status.len();
                let selected = self.selected.as_deref() == Some(UNCOMMITTED);
                let trailing = dirty.to_string();
                let resp = ref_row(
                    ui,
                    "未提交的更改",
                    Some(if dirty > 0 { theme::YELLOW } else { theme::FG_MUTED }),
                    Some(&trailing),
                    selected,
                    false,
                );
                if resp.clicked() && dirty > 0 {
                    action = Some(SideAction::Select(UNCOMMITTED.to_string()));
                }
                resp.context_menu(|ui| {
                    ui.set_min_width(170.0);
                    if ui
                        .add_enabled(dirty > 0, egui::Button::new("暂存全部更改"))
                        .clicked()
                    {
                        action = Some(SideAction::StageAll);
                        ui.close();
                    }
                    if ui
                        .add_enabled(dirty > 0, egui::Button::new("取消暂存全部"))
                        .clicked()
                    {
                        action = Some(SideAction::UnstageAll);
                        ui.close();
                    }
                    ui.separator();
                    if ui
                        .add_enabled(dirty > 0, egui::Button::new("全部存入暂存区 (stash)"))
                        .clicked()
                    {
                        action = Some(SideAction::StashPush);
                        ui.close();
                    }
                });

                // ---- local branches ----
                if section_header(ui, "分支", session.branch_refs.len(), true) {
                    let at = session.head_commit.clone().unwrap_or_default();
                    action = Some(SideAction::NewBranchAt(at));
                }
                for (name, hash) in &session.branch_refs {
                    let is_head = session.branch_head.as_deref() == Some(name.as_str());
                    let selected = self.selected.as_deref() == Some(hash.as_str());
                    let dot = session
                        .commits
                        .iter()
                        .position(|commit| &commit.hash == hash)
                        .and_then(|index| session.layout.vertices.get(index))
                        .map(|vertex| theme::graph_colour(vertex.colour))
                        .unwrap_or_else(|| theme::badge_colour(name));
                    let resp = ref_row(
                        ui,
                        name,
                        Some(dot),
                        if is_head { Some("HEAD") } else { None },
                        selected,
                        is_head,
                    );
                    if resp.clicked() {
                        action = Some(SideAction::Select(hash.clone()));
                    }
                    if resp.double_clicked() && !is_head {
                        action = Some(SideAction::CheckoutBranch(name.clone()));
                    }
                    let name_owned = name.clone();
                    let hash_owned = hash.clone();
                    resp.context_menu(|ui| {
                        ui.set_min_width(180.0);
                        if ui
                            .add_enabled(!is_head, egui::Button::new("检出分支"))
                            .clicked()
                        {
                            action = Some(SideAction::CheckoutBranch(name_owned.clone()));
                            ui.close();
                        }
                        if ui
                            .add_enabled(!is_head, egui::Button::new("合并到当前分支"))
                            .clicked()
                        {
                            action = Some(SideAction::Merge(name_owned.clone()));
                            ui.close();
                        }
                        if ui.button("在此新建标签…").clicked() {
                            action = Some(SideAction::NewTagAt(hash_owned.clone()));
                            ui.close();
                        }
                        ui.separator();
                        if ui
                            .add_enabled(!is_head, egui::Button::new("删除分支"))
                            .clicked()
                        {
                            action = Some(SideAction::DeleteBranch(name_owned.clone()));
                            ui.close();
                        }
                    });
                }

                // ---- remote branches ----
                if !session.remote_branches.is_empty() {
                    section_header(ui, "远程分支", session.remote_branches.len(), false);
                    for (name, hash) in &session.remote_branches {
                        let selected = self.selected.as_deref() == Some(hash.as_str());
                        let resp = ref_row(ui, name, Some(theme::PURPLE), None, selected, false);
                        if resp.clicked() {
                            action = Some(SideAction::Select(hash.clone()));
                        }
                        let name_owned = name.clone();
                        resp.context_menu(|ui| {
                            ui.set_min_width(170.0);
                            if ui.button("检出为本地分支").clicked() {
                                action = Some(SideAction::CheckoutRemote(name_owned.clone()));
                                ui.close();
                            }
                        });
                    }
                }

                // ---- tags ----
                if !session.tag_refs.is_empty() {
                    section_header(ui, "标签", session.tag_refs.len(), false);
                    for (name, hash) in &session.tag_refs {
                        let selected = self.selected.as_deref() == Some(hash.as_str());
                        let resp = ref_row(ui, name, Some(theme::YELLOW), None, selected, false);
                        if resp.clicked() {
                            action = Some(SideAction::Select(hash.clone()));
                        }
                        let name_owned = name.clone();
                        resp.context_menu(|ui| {
                            ui.set_min_width(140.0);
                            if ui.button("删除标签").clicked() {
                                action = Some(SideAction::DeleteTag(name_owned.clone()));
                                ui.close();
                            }
                        });
                    }
                }

                // ---- stashes ----
                section_header(ui, "暂存 (Stash)", session.stashes.len(), false);
                if session.stashes.is_empty() {
                    ui.label(
                        RichText::new("没有暂存记录")
                            .size(11.0)
                            .color(theme::FG_MUTED),
                    );
                }
                for stash in &session.stashes {
                    let selected = self.selected.as_deref() == Some(stash.hash.as_str());
                    let label = format!("{}  {}", stash.selector, stash.message);
                    let resp = ref_row(ui, &label, Some(theme::CYAN), None, selected, false);
                    if resp.clicked() {
                        action = Some(SideAction::Select(stash.hash.clone()));
                    }
                    let selector = stash.selector.clone();
                    resp.context_menu(|ui| {
                        ui.set_min_width(170.0);
                        if ui.button("应用 (apply)").clicked() {
                            action = Some(SideAction::StashApply(selector.clone()));
                            ui.close();
                        }
                        if ui.button("弹出 (pop)").clicked() {
                            action = Some(SideAction::StashPop(selector.clone()));
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("删除这条暂存").clicked() {
                            action = Some(SideAction::StashDrop(selector.clone()));
                            ui.close();
                        }
                    });
                }
                ui.add_space(12.0);
            });
        if let Some(action) = action {
            self.apply_sidebar_action(action, ctx);
        }
    }

    fn details_panel(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        if self.session.is_none() {
            return;
        }
        self.operation_banner(ui, ctx);
        let Some(details) = self.details.clone() else {
            ui.add_space(50.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("在左侧的提交图中选择一个提交，查看详情与文件差异")
                        .color(theme::FG_MUTED)
                        .size(12.5),
                );
            });
            return;
        };
        let uncommitted = details.hash == UNCOMMITTED;
        let is_head = self
            .session
            .as_ref()
            .and_then(|s| s.head_commit.as_deref())
            == Some(details.hash.as_str());
        let (staged_n, unstaged_n, untracked_n, conflicted_n) = self
            .session
            .as_ref()
            .map(|s| {
                let mut staged = 0;
                let mut unstaged = 0;
                let mut untracked = 0;
                let mut conflicted = 0;
                for change in &s.status {
                    if change.conflicted {
                        conflicted += 1;
                    }
                    if change.staged.is_some() {
                        staged += 1;
                    }
                    if change.unstaged.is_some() {
                        unstaged += 1;
                    }
                    if change.untracked {
                        untracked += 1;
                    }
                }
                (staged, unstaged, untracked, conflicted)
            })
            .unwrap_or((0, 0, 0, 0));

        let mut acts: Vec<DetailAction> = Vec::new();

        let idle = self.busy.is_none();
        // For the synthetic "uncommitted" row, `file_changes[i]` mirrors `session.status[i]`,
        // which carries the staged/unstaged halves needed by the staging buttons.
        let statuses: Vec<repo::ScmChange> = if uncommitted {
            self.session
                .as_ref()
                .map(|session| session.status.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let paths: Vec<String> = details
            .file_changes
            .iter()
            .map(|change| repo::display_path(change).to_string())
            .collect();
        // A file page is shown only while its tab is open; anything else falls back to the summary page.
        let active_file = self.selected_file.filter(|index| {
            *index < paths.len() && self.tabs.iter().any(|tab| tab.index == *index)
        });

        // ---- page strip: pinned summary tab + one tab per opened changed file ----
        let reveal = std::mem::take(&mut self.reveal_tab);
        self.detail_tab_bar(
            ui,
            &details,
            &statuses,
            uncommitted,
            active_file,
            reveal,
            &mut acts,
        );
        ui.separator();

        // ---- changed-files info row: count, totals, side-by-side toggle ----
        let total_add: u32 = details
            .file_changes
            .iter()
            .filter_map(|c| c.additions)
            .sum();
        let total_del: u32 = details
            .file_changes
            .iter()
            .filter_map(|c| c.deletions)
            .sum();
        egui::Frame::NONE
            .inner_margin(Margin::symmetric(12, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{} 个文件更改", details.file_changes.len()))
                            .strong()
                            .size(12.5)
                            .color(theme::FG_PRIMARY),
                    );
                    if !uncommitted {
                        ui.label(
                            RichText::new(format!("+{total_add}"))
                                .size(12.0)
                                .color(theme::DIFF_ADD_FG),
                        );
                        ui.label(
                            RichText::new(format!("-{total_del}"))
                                .size(12.0)
                                .color(theme::DIFF_DEL_FG),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .selectable_label(self.side_by_side, "并排")
                            .on_hover_text("并排显示：左列旧版本，右列新版本")
                            .clicked()
                        {
                            self.side_by_side = !self.side_by_side;
                            self.save_config();
                        }
                    });
            });
        });

        if let Some(index) = active_file {
            self.render_file_page(ui, &details, index, &statuses, uncommitted, idle, &mut acts);
        } else {
            // ---- summary page: header (commit form / metadata) + every changed file's diff ----
            // ---- header / commit form ----
            egui::Frame::NONE
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    if uncommitted {
                        ui.label(
                            RichText::new("提交更改")
                                .strong()
                                .size(13.5)
                                .color(Color32::WHITE),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(format!(
                                "已暂存 {staged_n} 项 · 未暂存 {unstaged_n} 项 · 未跟踪 {untracked_n} 项 · 冲突 {conflicted_n} 项"
                            ))
                            .size(11.0)
                            .color(theme::FG_MUTED),
                        );
                        ui.add_space(5.0);
                        ui.add(
                            egui::TextEdit::multiline(&mut self.commit_message)
                                .hint_text("提交信息（第一行为标题，空一行后可写正文）")
                                .desired_rows(3)
                                .desired_width(f32::INFINITY),
                        );
                        ui.add_space(5.0);
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut self.amend, "修改上次提交 (amend)");
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let idle = self.busy.is_none();
                                let can_commit = idle && !self.commit_message.trim().is_empty();
                                if ui
                                    .add_enabled(
                                        can_commit,
                                        egui::Button::new(
                                            RichText::new("提交已暂存的更改")
                                                .strong()
                                                .color(Color32::WHITE),
                                        )
                                        .fill(theme::ACCENT_SOFT),
                                    )
                                    .clicked()
                                {
                                    acts.push(DetailAction::Submit);
                                }
                                if ui
                                    .add_enabled(idle, egui::Button::new("暂存全部"))
                                    .clicked()
                                {
                                    acts.push(DetailAction::StageAll);
                                }
                                if ui
                                    .add_enabled(idle, egui::Button::new("取消暂存全部"))
                                    .clicked()
                                {
                                    acts.push(DetailAction::UnstageAll);
                                }
                            });
                        });
                    } else if let Some((base, target)) = repo::compare_parts(&details.hash) {
                        let (_, body) = format::split_message(&details.body);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "比较 {} → {}",
                                    format::short_hash(base),
                                    format::short_hash(target)
                                ))
                                .size(15.0)
                                .strong()
                                .color(Color32::WHITE),
                            );
                            chip_label(
                                ui,
                                "比较视图",
                                theme::ACCENT_SOFT,
                                theme::ACCENT,
                                Color32::WHITE,
                            );
                        });
                        if !body.is_empty() {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(body)
                                    .size(12.0)
                                    .color(theme::FG_SECONDARY),
                            );
                        }
                        ui.add_space(5.0);
                        ui.label(
                            RichText::new("右侧展示从基准 A（旧）到目标 B（新）的全部文件差异；可在上方切换并排/行内与全部文件/单文件。")
                                .size(11.0)
                                .color(theme::FG_MUTED),
                        );
                    } else {
                        let (subject, body) = format::split_message(&details.body);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(subject)
                                    .size(15.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            if is_head {
                                chip_label(ui, "HEAD", theme::ACCENT_SOFT, theme::ACCENT, Color32::WHITE);
                            }
                            if details.parents.len() > 1 {
                                chip_label(
                                    ui,
                                    "合并提交",
                                    Color32::from_rgba_unmultiplied(0xb4, 0x8c, 0xf0, 40),
                                    theme::PURPLE,
                                    Color32::from_rgb(0xdc, 0xc8, 0xff),
                                );
                            }
                        });
                        if !body.is_empty() {
                            ui.add_space(3.0);
                            ui.label(
                                RichText::new(body)
                                    .size(12.5)
                                    .color(theme::FG_SECONDARY),
                            );
                        }
                        ui.add_space(7.0);
                        meta_row(ui, "提交", |ui| {
                            ui.label(
                                RichText::new(&details.hash)
                                    .font(FontId::new(11.5, FontFamily::Monospace))
                                    .color(theme::FG_SECONDARY),
                            );
                            if ui.small_button("复制").clicked() {
                                acts.push(DetailAction::CopyHash);
                            }
                        });
                        meta_row(ui, "作者", |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} <{}>",
                                    details.author, details.author_email
                                ))
                                .size(12.0)
                                .color(theme::FG_PRIMARY),
                            );
                        });
                        meta_row(ui, "日期", |ui| {
                            let relative = format::relative_time(details.author_date);
                            let text = if relative.is_empty() {
                                format::absolute_time(details.author_date)
                            } else {
                                format!(
                                    "{}（{}）",
                                    format::absolute_time(details.author_date),
                                    relative
                                )
                            };
                            ui.label(RichText::new(text).size(12.0).color(theme::FG_PRIMARY))
                                .on_hover_text("作者时间");
                        });
                        if details.committer != details.author
                            || details.committer_email != details.author_email
                        {
                            meta_row(ui, "提交者", |ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{} <{}> · {}",
                                        details.committer,
                                        details.committer_email,
                                        format::absolute_time(details.committer_date)
                                    ))
                                    .size(12.0)
                                    .color(theme::FG_SECONDARY),
                                );
                            });
                        }
                        meta_row(ui, "父提交", |ui| {
                            if details.parents.is_empty() {
                                ui.label(
                                    RichText::new("（根提交，没有父提交）")
                                        .size(11.5)
                                        .color(theme::FG_MUTED),
                                );
                            }
                            for parent in &details.parents {
                                let short = format::short_hash(parent);
                                let button = egui::Button::new(
                                    RichText::new(short)
                                        .font(FontId::new(11.5, FontFamily::Monospace))
                                        .color(theme::ACCENT),
                                )
                                .frame(false);
                                if ui.add(button).on_hover_text(parent).clicked() {
                                    acts.push(DetailAction::SelectCommit(parent.clone()));
                                }
                            }
                        });
                    }
                });
            ui.separator();
            self.ensure_all_diff();
            let ready = self
                .all_diff_cache
                .as_ref()
                .map(|(_, diff)| !diff.rows.is_empty())
                .unwrap_or(false);
            if details.file_changes.is_empty() {
                ui.add_space(22.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("没有文件更改").size(12.0).color(theme::FG_MUTED));
                });
            } else if !ready {
                ui.add_space(22.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("没有可显示的差异（可能是二进制文件、空文件或仅修改了文件模式）")
                            .size(12.0)
                            .color(theme::FG_MUTED),
                    );
                });
            } else {
                if details.file_changes.len() > MAX_AUTO_TABS {
                    egui::Frame::NONE
                        .inner_margin(Margin::symmetric(12, 5))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "已自动打开前 {MAX_AUTO_TABS} 个文件标签；点击下方任意文件标题可在新标签页中打开其余文件"
                                ))
                                .size(11.0)
                                .color(theme::FG_MUTED),
                            );
                        });
                }
                if let Some((_, diff)) = &self.all_diff_cache {
                    render_all_diffs(
                        ui,
                        diff,
                        &statuses,
                        uncommitted,
                        idle,
                        self.side_by_side,
                        &mut acts,
                    );
                }
            }
        }


        // ---- apply actions ----
        for act in acts {
            match act {
                DetailAction::Submit => {
                    let message = self.commit_message.trim().to_string();
                    if message.is_empty() {
                        self.set_toast("请输入提交信息".to_string(), true);
                        continue;
                    }
                    let amend = self.amend;
                    self.start_op(
                        Op::Commit { message, amend },
                        if amend { "修改提交" } else { "提交" },
                        ctx,
                    );
                }
                DetailAction::StageAll => self.start_op(Op::StageAll, "暂存全部", ctx),
                DetailAction::UnstageAll => self.start_op(Op::UnstageAll, "取消暂存全部", ctx),
                DetailAction::Stage(path) => self.start_op(Op::Stage(path), "暂存文件", ctx),
                DetailAction::Unstage(path) => self.start_op(Op::Unstage(path), "取消暂存", ctx),
                DetailAction::Discard { path, untracked } => {
                    let message = if untracked {
                        format!("确定删除未跟踪的 {path} 吗？文件会从磁盘上移除，无法恢复。")
                    } else {
                        format!("确定放弃对 {path} 的未暂存更改吗？此操作无法恢复。")
                    };
                    self.modal = Some(Modal::Confirm {
                        title: "放弃更改".to_string(),
                        message,
                        confirm: "放弃更改".to_string(),
                        danger: true,
                        op: Op::Discard { path, untracked },
                        label: "放弃更改".to_string(),
                    });
                }
                DetailAction::SelectCommit(hash) => self.select_commit(&hash, true),
                DetailAction::ShowSummary => {
                    self.selected_file = None;
                    self.reveal_tab = true;
                }
                DetailAction::OpenFile(index) => {
                    let paths: Vec<String> = self
                        .details
                        .as_ref()
                        .map(|details| {
                            details
                                .file_changes
                                .iter()
                                .map(|change| repo::display_path(change).to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    open_detail_tab(&mut self.tabs, &mut self.selected_file, &paths, index);
                    self.reveal_tab = true;
                }
                DetailAction::CloseTab(index) => {
                    close_detail_tab(&mut self.tabs, &mut self.selected_file, index);
                }
                DetailAction::CloseOtherTabs(index) => {
                    close_other_detail_tabs(&mut self.tabs, &mut self.selected_file, index);
                    self.reveal_tab = true;
                }
                DetailAction::CloseAllTabs => {
                    self.tabs.clear();
                    self.selected_file = None;
                }
                DetailAction::CopyHash => {
                    let hash = details.hash.clone();
                    ctx.copy_text(hash.clone());
                    self.set_toast(format!("已复制提交哈希 {}", format::short_hash(&hash)), false);
                }
                DetailAction::ResolveConflict(path) => {
                    self.open_conflict_editor(Some(&path));
                }
            }
        }
    }

    /// Sublime-Merge-style page strip at the top of the panel: a pinned summary tab (commit
    /// metadata, uncommitted form or comparison header) followed by one closable tab per
    /// auto-opened changed file, each showing that file's diff on its own page.
    fn detail_tab_bar(
        &mut self,
        ui: &mut Ui,
        details: &CommitDetails,
        statuses: &[repo::ScmChange],
        uncommitted: bool,
        active: Option<usize>,
        reveal: bool,
        acts: &mut Vec<DetailAction>,
    ) {
        let tab_count = self.tabs.len();
        let tabs = &self.tabs;
        egui::Frame::NONE
            .fill(theme::BG_PANEL)
            .inner_margin(Margin {
                left: 8,
                right: 8,
                top: 3,
                bottom: 0,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.scope(|ui| {
                    // Horizontal-only strip: the plain mouse wheel scrolls the tabs sideways.
                    ui.style_mut().always_scroll_the_only_direction = true;
                    ui.spacing_mut().item_spacing = Vec2::new(2.0, 0.0);
                    ScrollArea::horizontal()
                        .id_salt("detail_tabs_scroll")
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(2.0, 0.0);
                            ui.horizontal(|ui| {
                                let summary_label = summary_tab_label(&details.hash);
                                let (response, _) = paint_detail_tab(
                                    ui,
                                    Id::new("ggs_tab_summary"),
                                    active.is_none(),
                                    None,
                                    &summary_label,
                                    false,
                                );
                                let summary_hover = if uncommitted {
                                    "未提交更改的提交表单，下方依次展开全部文件差异"
                                } else if repo::compare_parts(&details.hash).is_some() {
                                    "比较信息与统计，下方依次展开全部文件差异"
                                } else {
                                    "提交摘要：哈希、父提交、作者、时间、分支与统计，下方依次展开全部文件差异"
                                };
                                let response = response.on_hover_text(summary_hover);
                                if reveal && active.is_none() {
                                    ui.scroll_to_rect(response.rect, Some(Align::Center));
                                }
                                if response.clicked() {
                                    acts.push(DetailAction::ShowSummary);
                                }
                                for tab in tabs.iter() {
                                    let Some(change) = details.file_changes.get(tab.index) else {
                                        continue;
                                    };
                                    let (colour, letter) = change_badge(change.kind);
                                    let label =
                                        tab.path.rsplit('/').next().unwrap_or(tab.path.as_str());
                                    let (response, close_rect) = paint_detail_tab(
                                        ui,
                                        Id::new(("ggs_tab", tab.path.as_str())),
                                        active == Some(tab.index),
                                        Some((letter, colour)),
                                        label,
                                        true,
                                    );
                                    let full_path =
                                        if change.kind == 'R' && !change.old_path.is_empty() {
                                            format!("{} → {}", change.old_path, change.new_path)
                                        } else {
                                            tab.path.clone()
                                        };
                                    let stats = match (change.additions, change.deletions) {
                                        (Some(add), Some(del)) => format!(" · +{add} -{del}"),
                                        _ => String::new(),
                                    };
                                    let response = response.on_hover_text(format!(
                                        "{full_path}\n{letter}{stats} · 中键或 × 关闭标签页"
                                    ));
                                    if reveal && active == Some(tab.index) {
                                        ui.scroll_to_rect(response.rect, Some(Align::Center));
                                    }
                                    if response.clicked() {
                                        let on_close = response
                                            .interact_pointer_pos()
                                            .map(|pos| {
                                                close_rect
                                                    .map(|rect| rect.contains(pos))
                                                    .unwrap_or(false)
                                            })
                                            .unwrap_or(false);
                                        if on_close {
                                            acts.push(DetailAction::CloseTab(tab.index));
                                        } else {
                                            acts.push(DetailAction::OpenFile(tab.index));
                                        }
                                    }
                                    if response.clicked_by(egui::PointerButton::Middle) {
                                        acts.push(DetailAction::CloseTab(tab.index));
                                    }
                                    let scm = if uncommitted {
                                        statuses.get(tab.index)
                                    } else {
                                        None
                                    };
                                    let path = tab.path.clone();
                                    let file_index = tab.index;
                                    response.context_menu(|ui| {
                                        ui.set_min_width(180.0);
                                        if let Some(scm) = scm {
                                            file_context_items(ui, acts, scm, &path);
                                            ui.separator();
                                        }
                                        if ui.button("关闭标签页").clicked() {
                                            acts.push(DetailAction::CloseTab(file_index));
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(
                                                tab_count > 1,
                                                egui::Button::new("关闭其他标签页"),
                                            )
                                            .clicked()
                                        {
                                            acts.push(DetailAction::CloseOtherTabs(file_index));
                                            ui.close();
                                        }
                                        if ui.button("关闭全部标签页").clicked() {
                                            acts.push(DetailAction::CloseAllTabs);
                                            ui.close();
                                        }
                                    });
                                }
                            });
                        });
                });
            });
    }

    /// Draws one open file tab page: a compact file header with staging actions, then the diff.
    fn render_file_page(
        &mut self,
        ui: &mut Ui,
        details: &CommitDetails,
        index: usize,
        statuses: &[repo::ScmChange],
        uncommitted: bool,
        idle: bool,
        acts: &mut Vec<DetailAction>,
    ) {
        let Some(change) = details.file_changes.get(index) else {
            return;
        };
        let path = repo::display_path(change).to_string();
        let title = if change.kind == 'R' && !change.old_path.is_empty() {
            format!("{} → {}", change.old_path, change.new_path)
        } else {
            path.clone()
        };
        let (badge_colour, badge_letter) = change_badge(change.kind);
        let scm = statuses.get(index);
        egui::Frame::NONE
            .fill(theme::BG_ROOT)
            .inner_margin(Margin::symmetric(12, 5))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    paint_change_badge(ui, badge_colour, badge_letter);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&title)
                                .font(FontId::new(11.5, FontFamily::Monospace))
                                .color(theme::FG_PRIMARY),
                        )
                        .truncate(),
                    );
                    if let (Some(add), Some(del)) = (change.additions, change.deletions) {
                        ui.label(
                            RichText::new(format!("+{add}"))
                                .size(11.0)
                                .color(theme::DIFF_ADD_FG),
                        );
                        ui.label(
                            RichText::new(format!("-{del}"))
                                .size(11.0)
                                .color(theme::DIFF_DEL_FG),
                        );
                    }
                    if uncommitted {
                        if let Some(scm) = scm {
                            let can_unstage = scm.staged.is_some();
                            let can_stage = scm.untracked
                                || scm.conflicted
                                || scm.unstaged.is_some()
                                || (scm.staged.is_none() && !scm.conflicted);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add_enabled(
                                        idle && can_unstage,
                                        egui::Button::new("取消暂存").small(),
                                    )
                                    .clicked()
                                {
                                    acts.push(DetailAction::Unstage(path.clone()));
                                }
                                if ui
                                    .add_enabled(
                                        idle && can_stage,
                                        egui::Button::new("暂存").small(),
                                    )
                                    .clicked()
                                {
                                    acts.push(DetailAction::Stage(path.clone()));
                                }
                                if scm.conflicted
                                    && ui.add(egui::Button::new("解决冲突…").small()).clicked()
                                {
                                    acts.push(DetailAction::ResolveConflict(path.clone()));
                                }
                                if ui.add(egui::Button::new("放弃更改…").small()).clicked() {
                                    acts.push(DetailAction::Discard {
                                        path: path.clone(),
                                        untracked: scm.untracked,
                                    });
                                }
                            });
                        }
                    }
                });
            });
        self.ensure_diff();
        let has_diff = self
            .diff_cache
            .as_ref()
            .map(|(_, lines)| !lines.is_empty())
            .unwrap_or(false);
        let salt = (details.hash.as_str(), index);
        if !has_diff {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("没有可显示的差异（可能是二进制文件、空文件或仅修改了文件模式）")
                        .size(12.0)
                        .color(theme::FG_MUTED),
                );
            });
        } else if self.side_by_side {
            self.ensure_side_diff();
            if let Some((_, rows)) = &self.side_cache {
                render_diff_side(ui, rows, salt);
            }
        } else if let Some((_, lines)) = &self.diff_cache {
            render_diff(ui, lines, salt);
        }
    }

    fn welcome(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let mut open = false;
        let mut picked: Option<String> = None;
        let recent = self.recent.clone();
        egui::Frame::NONE
            .fill(theme::BG_ROOT)
            .inner_margin(Margin::same(48))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.add_space(40.0);
                    ui.label(
                        RichText::new("Git Graph Studio")
                            .size(30.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("轻量级 Git 桌面客户端 · 分支图移植自 VS Code Git Graph")
                            .size(13.0)
                            .color(theme::FG_SECONDARY),
                    );
                    ui.add_space(22.0);
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("打开仓库…").size(14.0).color(Color32::WHITE),
                            )
                            .fill(theme::ACCENT_SOFT)
                            .min_size(Vec2::new(170.0, 36.0)),
                        )
                        .clicked()
                    {
                        open = true;
                    }
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("也可以双击 .git 所在目录，或在命令行运行 git-graph-studio <仓库路径>")
                            .size(11.0)
                            .color(theme::FG_MUTED),
                    );
                });
                if !recent.is_empty() {
                    ui.add_space(26.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("最近打开")
                                .size(12.0)
                                .strong()
                                .color(theme::FG_SECONDARY),
                        );
                    });
                    ui.add_space(6.0);
                    for path in &recent {
                        let clicked = ui
                            .add(
                                egui::Button::new(
                                    RichText::new(path)
                                        .size(12.5)
                                        .font(FontId::new(12.5, FontFamily::Monospace)),
                                )
                                .fill(theme::BG_CARD)
                                .stroke(Stroke::new(1.0, theme::BORDER))
                                .min_size(Vec2::new(460.0, 30.0)),
                            )
                            .clicked();
                        if clicked {
                            picked = Some(path.clone());
                        }
                        ui.add_space(4.0);
                    }
                }
            });
        if open {
            self.open_repo_dialog(ctx);
        }
        if let Some(path) = picked {
            self.open_repo(Path::new(&path), ctx, true);
        }
    }

    fn show_modal(&mut self, ctx: &egui::Context) {
        if self.about {
            let mut close = false;
            let resp = egui::Modal::new(Id::new("ggs_about")).show(ctx, |ui| {
                ui.set_min_width(420.0);
                ui.label(
                    RichText::new("Git Graph Studio")
                        .size(17.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "一个轻量级的 Git 桌面客户端：提交图与分支泳道布局移植自 VS Code Git Graph 扩展，\
                         交互参考 Sublime Merge。所有读写操作都通过本机的 git 命令完成，常驻内存低、空闲时不占 CPU。",
                    )
                    .size(12.5)
                    .color(theme::FG_SECONDARY),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new("常用操作")
                        .size(12.0)
                        .strong()
                        .color(theme::FG_PRIMARY),
                );
                for line in [
                    "F5            刷新仓库",
                    "Ctrl+F    聚焦搜索框（Esc 清空）",
                    "双击分支    检出分支",
                    "右键提交    新建分支 / 标签 / 拣选 / 回退 / 重置",
                    "右键文件    暂存 / 取消暂存 / 放弃更改",
                ] {
                    ui.label(
                        RichText::new(line)
                            .size(12.0)
                            .font(FontId::new(12.0, FontFamily::Monospace))
                            .color(theme::FG_SECONDARY),
                    );
                }
                ui.add_space(10.0);
                if ui.button("关闭").clicked() {
                    close = true;
                }
            });
            if close || resp.should_close() {
                self.about = false;
            }
        }

        let Some(modal) = self.modal.take() else { return };
        match modal {
            Modal::Confirm {
                title,
                message,
                confirm,
                danger,
                op,
                label,
            } => {
                let mut confirmed = false;
                let mut cancelled = false;
                let title_text = title.clone();
                let message_text = message.clone();
                let confirm_text = confirm.clone();
                let resp = egui::Modal::new(Id::new("ggs_confirm")).show(ctx, |ui| {
                    ui.set_min_width(380.0);
                    ui.set_max_width(480.0);
                    ui.label(
                        RichText::new(title_text)
                            .size(15.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(message_text)
                            .size(12.5)
                            .color(theme::FG_SECONDARY),
                    );
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui.button("取消").clicked() {
                            cancelled = true;
                            ui.close();
                        }
                        let fill = if danger {
                            theme::RED.gamma_multiply(0.8)
                        } else {
                            theme::ACCENT_SOFT
                        };
                        if ui
                            .add(
                                egui::Button::new(RichText::new(confirm_text).color(Color32::WHITE))
                                    .fill(fill),
                            )
                            .clicked()
                        {
                            confirmed = true;
                            ui.close();
                        }
                    });
                });
                if confirmed {
                    self.start_op(op, &label, ctx);
                } else if !(cancelled || resp.should_close()) {
                    self.modal = Some(Modal::Confirm {
                        title,
                        message,
                        confirm,
                        danger,
                        op,
                        label,
                    });
                }
            }
            Modal::Input {
                title,
                hint,
                mut value,
                at,
                kind,
                error,
                mut checkout,
            } => {
                let mut confirmed = false;
                let mut cancelled = false;
                let title_text = title.clone();
                let hint_text = hint.clone();
                let error_text = error.clone();
                let resp = egui::Modal::new(Id::new("ggs_input")).show(ctx, |ui| {
                    ui.set_min_width(380.0);
                    ui.label(
                        RichText::new(title_text)
                            .size(15.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.add_space(6.0);
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut value)
                            .hint_text(hint_text)
                            .desired_width(f32::INFINITY),
                    );
                    if edit.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        confirmed = true;
                    }
                    if matches!(kind, InputKind::Branch) {
                        ui.checkbox(&mut checkout, "创建后立即检出");
                    }
                    if !error_text.is_empty() {
                        ui.add_space(4.0);
                        ui.label(RichText::new(&error_text).color(theme::RED).size(12.0));
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("取消").clicked() {
                            cancelled = true;
                            ui.close();
                        }
                        if ui
                            .add(
                                egui::Button::new(RichText::new("确定").color(Color32::WHITE))
                                    .fill(theme::ACCENT_SOFT),
                            )
                            .clicked()
                        {
                            confirmed = true;
                            ui.close();
                        }
                    });
                });
                if confirmed {
                    let name = value.trim().to_string();
                    let invalid = if name.is_empty() {
                        Some("名称不能为空".to_string())
                    } else if name.starts_with('-')
                        || name.starts_with('.')
                        || name.ends_with('/')
                        || name.ends_with(".lock")
                        || name.ends_with('.')
                        || name.contains("..")
                        || name.contains("@{")
                        || name.chars().any(|c| {
                            c.is_whitespace()
                                || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '\x7f')
                        })
                    {
                        Some("名称不合法：不能以 - 或 . 开头/结尾，不能包含空格或 ~ ^ : ? * [ \\ .. @{".to_string())
                    } else {
                        None
                    };
                    if let Some(error) = invalid {
                        self.modal = Some(Modal::Input {
                            title,
                            hint,
                            value,
                            at,
                            kind,
                            error,
                            checkout,
                        });
                        return;
                    }
                    match kind {
                        InputKind::Branch => {
                            self.start_op(
                                Op::CreateBranch {
                                    name,
                                    at,
                                    checkout,
                                },
                                "新建分支",
                                ctx,
                            );
                        }
                        InputKind::Tag => {
                            self.start_op(Op::CreateTag { name, at }, "新建标签", ctx);
                        }
                    }
                } else if !(cancelled || resp.should_close()) {
                    self.modal = Some(Modal::Input {
                        title,
                        hint,
                        value,
                        at,
                        kind,
                        error,
                        checkout,
                    });
                }
            }
            Modal::Rebase {
                base,
                base_subject,
                mut items,
                mut error,
            } => {
                let mut start = false;
                let mut cancelled = false;
                let mut move_row: Option<(usize, usize)> = None;
                let idle = self.busy.is_none();
                let base_short = format::short_hash(&base);
                let base_text = base_subject.clone();
                let resp = egui::Modal::new(Id::new("ggs_rebase")).show(ctx, |ui| {
                    ui.set_min_width(700.0);
                    ui.set_max_width(780.0);
                    ui.label(
                        RichText::new("交互式 rebase")
                            .size(16.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(format!(
                            "将基准 {base_short}「{base_text}」之后的提交按下面的顺序重放到它之上（旧的在前）；squash / fixup 会合并到它上面最近的保留提交。"
                        ))
                        .size(11.5)
                        .color(theme::FG_MUTED),
                    );
                    ui.add_space(8.0);
                    ScrollArea::vertical()
                        .id_salt("rebase_plan_scroll")
                        .max_height(360.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            let count = items.len();
                            for (index, item) in items.iter_mut().enumerate() {
                                egui::Frame::NONE
                                    .fill(if index % 2 == 0 {
                                        theme::BG_PANEL_ALT
                                    } else {
                                        theme::BG_PANEL
                                    })
                                    .corner_radius(4)
                                    .inner_margin(Margin::symmetric(6, 4))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(format!("{:>2}", index + 1))
                                                    .font(FontId::new(11.0, FontFamily::Monospace))
                                                    .color(theme::FG_MUTED),
                                            );
                                            if ui
                                                .add_enabled(index > 0, egui::Button::new("↑").small())
                                                .on_hover_text("上移（更早执行）")
                                                .clicked()
                                            {
                                                move_row = Some((index, index - 1));
                                            }
                                            if ui
                                                .add_enabled(index + 1 < count, egui::Button::new("↓").small())
                                                .on_hover_text("下移（更晚执行）")
                                                .clicked()
                                            {
                                                move_row = Some((index, index + 1));
                                            }
                                            egui::ComboBox::from_id_salt(("rebase_action", index))
                                                .selected_text(item.action.label())
                                                .width(176.0)
                                                .show_ui(ui, |ui| {
                                                    for action in RebaseAction::ALL {
                                                        if ui
                                                            .selectable_label(
                                                                item.action == action,
                                                                action.label(),
                                                            )
                                                            .clicked()
                                                        {
                                                            item.action = action;
                                                        }
                                                    }
                                                });
                                            ui.label(
                                                RichText::new(&item.short)
                                                    .font(FontId::new(11.0, FontFamily::Monospace))
                                                    .color(theme::FG_SECONDARY),
                                            )
                                            .on_hover_text(format!(
                                                "{}\n作者：{}\n{}",
                                                item.subject, item.author, item.hash
                                            ));
                                            let fg = if item.action == RebaseAction::Drop {
                                                theme::FG_MUTED
                                            } else {
                                                theme::FG_PRIMARY
                                            };
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&item.subject)
                                                        .size(12.0)
                                                        .color(fg),
                                                )
                                                .truncate(),
                                            );
                                        });
                                        if item.action == RebaseAction::Reword {
                                            ui.horizontal(|ui| {
                                                ui.add_space(64.0);
                                                ui.add(
                                                    egui::TextEdit::multiline(&mut item.message)
                                                        .hint_text("新的提交信息（留空则保留原标题）")
                                                        .desired_rows(2)
                                                        .desired_width(
                                                            ui.available_width() - 8.0,
                                                        ),
                                                );
                                            });
                                        }
                                    });
                                ui.add_space(3.0);
                            }
                        });
                    if let Some((from, to)) = move_row {
                        items.swap(from, to);
                    }
                    if !error.is_empty() {
                        ui.add_space(4.0);
                        ui.label(RichText::new(&error).size(12.0).color(theme::RED));
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("取消").clicked() {
                            cancelled = true;
                            ui.close();
                        }
                        if ui
                            .button("全部重置为 pick")
                            .on_hover_text("把所有提交恢复为原样保留")
                            .clicked()
                        {
                            for item in items.iter_mut() {
                                item.action = RebaseAction::Pick;
                            }
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    idle,
                                    egui::Button::new(
                                        RichText::new("开始 rebase")
                                            .strong()
                                            .color(Color32::WHITE),
                                    )
                                    .fill(theme::ACCENT_SOFT),
                                )
                                .clicked()
                            {
                                start = true;
                            }
                        });
                    });
                });
                if start {
                    if let Err(message) = rebase::validate(&items) {
                        error = message;
                        self.modal = Some(Modal::Rebase {
                            base,
                            base_subject,
                            items,
                            error,
                        });
                    } else {
                        self.start_op(
                            Op::InteractiveRebase { base, items },
                            "交互式 rebase",
                            ctx,
                        );
                    }
                } else if !(cancelled || resp.should_close()) {
                    self.modal = Some(Modal::Rebase {
                        base,
                        base_subject,
                        items,
                        error,
                    });
                }
            }
        }
    }

    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some(toast) = &self.toast else { return };
        let (fill, stroke, fg, icon) = if toast.error {
            (
                Color32::from_rgb(0x3a, 0x1f, 0x22),
                theme::RED,
                Color32::from_rgb(0xff, 0xdc, 0xdc),
                "!",
            )
        } else {
            (
                Color32::from_rgb(0x1b, 0x2f, 0x24),
                theme::GREEN,
                Color32::from_rgb(0xda, 0xf7, 0xe1),
                "✓",
            )
        };
        egui::Area::new(Id::new("toast_area"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, [0.0, -54.0])
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(fill)
                    .stroke(Stroke::new(1.0, stroke.gamma_multiply(0.8)))
                    .corner_radius(8)
                    .inner_margin(Margin::symmetric(14, 9))
                    .show(ui, |ui| {
                        ui.set_max_width(660.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(icon).color(stroke).strong().size(13.0));
                            ui.label(RichText::new(&toast.text).color(fg).size(12.5));
                        });
                    });
            });
    }
}

/* ============================================================================================
 * eframe entry point
 * ========================================================================================== */

impl eframe::App for GitGraphApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_job(&ctx);
        self.poll_cred_test(&ctx);

        let f5 = ui.input(|i| i.key_pressed(egui::Key::F5));
        let find = ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F));
        if f5 {
            self.reload_repo();
        }
        if find {
            self.focus_search = true;
        }

        if let Some(toast) = &self.toast {
            let life = if toast.error { 10 } else { 4 };
            if toast.at.elapsed() >= Duration::from_secs(life) {
                self.toast = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(300));
            }
        }
        if self.busy.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        egui::Panel::top(Id::new("ggs_menu_bar"))
            .frame(
                egui::Frame::NONE
                    .fill(theme::BG_ROOT)
                    .inner_margin(Margin::symmetric(6, 2)),
            )
            .show(ui, |ui| self.menu_bar(ui, &ctx));

        egui::Panel::top(Id::new("ggs_toolbar"))
            .frame(
                egui::Frame::NONE
                    .fill(theme::BG_PANEL_ALT)
                    .inner_margin(Margin::symmetric(8, 5))
                    .stroke(Stroke::new(1.0, theme::BORDER_SOFT)),
            )
            .show(ui, |ui| self.toolbar(ui, &ctx));

        if self.session.is_some() && (self.compare_base.is_some() || self.compare.is_some()) {
            egui::Panel::top(Id::new("ggs_compare_bar")).show(ui, |ui| {
                self.compare_bar(ui, &ctx);
            });
        }

        egui::Panel::bottom(Id::new("ggs_status_bar"))
            .frame(
                egui::Frame::NONE
                    .fill(theme::BG_ROOT)
                    .inner_margin(Margin::symmetric(8, 4)),
            )
            .show(ui, |ui| self.status_bar(ui));

        if self.session.is_some() {
            egui::Panel::left(Id::new("ggs_sidebar"))
                .resizable(true)
                .default_size(236.0)
                .size_range(egui::Rangef::new(180.0, 420.0))
                .frame(
                    egui::Frame::NONE
                        .fill(theme::BG_PANEL_ALT)
                        .inner_margin(Margin::symmetric(8, 8)),
                )
                .show(ui, |ui| self.sidebar(ui, &ctx));

            if self.show_details {
                egui::Panel::right(Id::new("ggs_details"))
                    .resizable(true)
                    .default_size(460.0)
                    .size_range(egui::Rangef::new(320.0, 960.0))
                    .frame(egui::Frame::NONE.fill(theme::BG_PANEL))
                    .show(ui, |ui| self.details_panel(ui, &ctx));
            }
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(theme::BG_PANEL))
            .show(ui, |ui| {
                if self.session.is_some() {
                    let scroll_to = self.scroll_to_row.take();
                    let mut actions: Vec<GraphAction> = Vec::new();
                    {
                        let Some(session) = &self.session else { return };
                        graph_view::show(
                            ui,
                            session,
                            &session.layout,
                            &self.rows,
                            self.selected.as_deref(),
                            scroll_to,
                            self.compare_base.as_deref(),
                            &mut actions,
                        );
                    }
                    for action in actions {
                        self.apply_graph_action(action, &ctx);
                    }
                } else {
                    self.welcome(ui, &ctx);
                }
            });

        self.show_modal(&ctx);
        self.show_conflict_editor(&ctx);
        self.show_credentials(&ctx);
        self.show_remote_prompt(&ctx);
        self.show_toast(&ctx);
    }
}

/* ============================================================================================
 * Free-standing drawing helpers
 * ========================================================================================== */

/// Refreshes the branch-tracking rows of the settings dialog from git.
fn refresh_cred_branches(root: &Path, state: &mut CredUi) {
    let remote_names: Vec<String> = creds::list_remotes(root)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    state.remote_branches = creds::list_remote_branches(root);
    state.branches = creds::list_branch_tracking(root)
        .into_iter()
        .map(|track| {
            let has_upstream = track.has_upstream();
            let merge_branch = track.merge_branch();
            let original_remote = if has_upstream && remote_names.contains(&track.remote) {
                track.remote.clone()
            } else {
                String::new()
            };
            let original_branch = if has_upstream {
                if !merge_branch.is_empty() {
                    merge_branch
                } else {
                    track
                        .upstream
                        .strip_prefix(&format!("{}/", track.remote))
                        .unwrap_or(&track.upstream)
                        .to_string()
                }
            } else {
                String::new()
            };
            let selected_remote = if !original_remote.is_empty() {
                original_remote.clone()
            } else {
                remote_names.first().cloned().unwrap_or_default()
            };
            let selected_branch = if !original_branch.is_empty() {
                original_branch.clone()
            } else {
                track.name.clone()
            };
            CredBranchUi {
                upstream: track.display_upstream(),
                name: track.name,
                is_head: track.is_head,
                has_upstream,
                original_remote,
                original_branch,
                selected_remote,
                selected_branch,
            }
        })
        .collect();
}

/// Candidate remote branch names for one remote: fetched remote-tracking branches plus the
/// local branch's own name (for a first push before the remote branch exists).
fn upstream_branch_candidates(
    remote_branches: &[String],
    remote: &str,
    local_branch: &str,
    current: &str,
) -> Vec<String> {
    if remote.is_empty() {
        return Vec::new();
    }
    let prefix = format!("{remote}/");
    let mut names: Vec<String> = remote_branches
        .iter()
        .filter_map(|name| name.strip_prefix(&prefix).map(str::to_string))
        .collect();
    for extra in [current, local_branch] {
        if !extra.is_empty() && !names.iter().any(|name| name == extra) {
            names.push(extra.to_string());
        }
    }
    names.sort();
    names.dedup();
    names
}

/// Default remote branch after switching the remote: keep the current choice when the new
/// remote has it, else prefer the same name as the local branch, else the first candidate.
fn default_upstream_branch(candidates: &[String], local_branch: &str, current: &str) -> String {
    if !current.is_empty() && candidates.iter().any(|name| name == current) {
        return current.to_string();
    }
    if !local_branch.is_empty() && candidates.iter().any(|name| name == local_branch) {
        return local_branch.to_string();
    }
    candidates.first().cloned().unwrap_or_default()
}

/// Small colored pill used for scope / status badges in the settings dialog.
fn cred_badge(ui: &mut Ui, text: &str, color: Color32) {
    let bg = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 30);
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(4)
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(10.5).strong().color(color));
        });
}

/// Consistent bordered card wrapper for settings sections.
fn cred_card(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    egui::Frame::NONE
        .fill(theme::BG_ROOT)
        .stroke(Stroke::new(1.0, theme::BORDER_SOFT))
        .corner_radius(7)
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

fn cred_heading(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.label(
        RichText::new(title)
            .strong()
            .size(14.0)
            .color(Color32::WHITE),
    );
    ui.add_space(2.0);
    ui.label(RichText::new(subtitle).size(11.3).color(theme::FG_MUTED));
    ui.add_space(6.0);
}

/// Which config layer provides the effective value of one identity key.
fn identity_scope(local: &str, global: &str, system: &str) -> &'static str {
    if !local.is_empty() {
        "本仓库"
    } else if !global.is_empty() {
        "全局"
    } else if !system.is_empty() {
        "系统"
    } else {
        "未设置"
    }
}

fn identity_scope_color(scope: &str) -> Color32 {
    match scope {
        "本仓库" => theme::CYAN,
        "全局" => theme::PURPLE,
        "系统" => theme::YELLOW,
        _ => theme::FG_MUTED,
    }
}

fn show_or_unset(value: &str) -> String {
    if value.trim().is_empty() {
        "未设置".to_string()
    } else {
        value.trim().to_string()
    }
}

fn cred_identity_page(ui: &mut Ui, state: &mut CredUi, actions: &mut Vec<CredAction>) {
    cred_heading(
        ui,
        "Git 身份",
        "配置提交作者 user.name / user.email。本仓库、全局、系统三层互相独立，只有点击保存的那一层会被写入。",
    );
    cred_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("当前生效身份")
                    .size(11.5)
                    .strong()
                    .color(theme::FG_SECONDARY),
            );
            ui.label(
                RichText::new("git config --get 的优先级：本仓库 > 全局 > 系统")
                    .size(10.5)
                    .color(theme::FG_MUTED),
            );
        });
        ui.add_space(4.0);
        let name_scope = identity_scope(&state.local_name, &state.global_name, &state.system_name);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("user.name")
                    .font(FontId::new(11.5, FontFamily::Monospace))
                    .color(theme::FG_MUTED),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(show_or_unset(&state.effective_name))
                    .size(12.5)
                    .strong()
                    .color(if state.effective_name.is_empty() {
                        theme::FG_MUTED
                    } else {
                        theme::FG_PRIMARY
                    }),
            );
            cred_badge(
                ui,
                &if name_scope == "未设置" {
                    "未设置".to_string()
                } else {
                    format!("来自{name_scope}")
                },
                identity_scope_color(name_scope),
            );
        });
        let email_scope = identity_scope(&state.local_email, &state.global_email, &state.system_email);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("user.email")
                    .font(FontId::new(11.5, FontFamily::Monospace))
                    .color(theme::FG_MUTED),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(show_or_unset(&state.effective_email))
                    .size(12.0)
                    .color(if state.effective_email.is_empty() {
                        theme::FG_MUTED
                    } else {
                        theme::FG_PRIMARY
                    }),
            );
            cred_badge(
                ui,
                &if email_scope == "未设置" {
                    "未设置".to_string()
                } else {
                    format!("来自{email_scope}")
                },
                identity_scope_color(email_scope),
            );
        });
    });
    ui.add_space(7.0);

    // ---- per-repository identity ----
    cred_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("本仓库")
                    .strong()
                    .size(12.5)
                    .color(theme::FG_PRIMARY),
            );
            cred_badge(ui, "仅此仓库 · --local", theme::CYAN);
            if state.local_override {
                cred_badge(ui, "已单独设置", theme::GREEN);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(".git/config")
                        .font(FontId::new(10.5, FontFamily::Monospace))
                        .color(theme::FG_MUTED),
                );
            });
        });
        ui.add_space(4.0);
        ui.columns(2, |cols| {
            let name_width = (cols[0].available_width() - 6.0).max(80.0);
            cols[0].label(RichText::new("user.name · 用户名").size(11.0).color(theme::FG_MUTED));
            cols[0].add(
                egui::TextEdit::singleline(&mut state.local_name)
                    .hint_text("例如 Zhang San")
                    .desired_width(name_width),
            );
            let email_width = (cols[1].available_width() - 6.0).max(80.0);
            cols[1].label(RichText::new("user.email · 邮箱").size(11.0).color(theme::FG_MUTED));
            cols[1].add(
                egui::TextEdit::singleline(&mut state.local_email)
                    .hint_text("name@example.com")
                    .desired_width(email_width),
            );
        });
        ui.add_space(5.0);
        ui.horizontal(|ui| {
            if ui
                .button("保存到本仓库")
                .on_hover_text("写入当前仓库的 .git/config，只影响这个仓库的提交与推送身份")
                .clicked()
            {
                actions.push(CredAction::SaveIdentity {
                    name: state.local_name.clone(),
                    email: state.local_email.clone(),
                    global: false,
                });
            }
            if ui
                .add_enabled(
                    state.local_override,
                    egui::Button::new("清除本仓库设置（回退全局）"),
                )
                .on_hover_text("删除本仓库 .git/config 中的 user.name / user.email，回退到全局身份")
                .clicked()
            {
                actions.push(CredAction::ClearLocalIdentity);
            }
        });
        ui.label(
            RichText::new("只写入 .git/config，不改动全局或系统配置；清除后此仓库自动回退到全局身份。")
                .size(10.8)
                .color(theme::FG_MUTED),
        );
    });
    ui.add_space(7.0);

    // ---- global identity ----
    cred_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("全局默认")
                    .strong()
                    .size(12.5)
                    .color(theme::FG_PRIMARY),
            );
            cred_badge(ui, "所有仓库 · --global", theme::PURPLE);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new("~/.gitconfig")
                        .font(FontId::new(10.5, FontFamily::Monospace))
                        .color(theme::FG_MUTED),
                );
            });
        });
        ui.add_space(4.0);
        ui.columns(2, |cols| {
            let name_width = (cols[0].available_width() - 6.0).max(80.0);
            cols[0].label(RichText::new("user.name · 用户名").size(11.0).color(theme::FG_MUTED));
            cols[0].add(
                egui::TextEdit::singleline(&mut state.global_name)
                    .hint_text("例如 Zhang San")
                    .desired_width(name_width),
            );
            let email_width = (cols[1].available_width() - 6.0).max(80.0);
            cols[1].label(RichText::new("user.email · 邮箱").size(11.0).color(theme::FG_MUTED));
            cols[1].add(
                egui::TextEdit::singleline(&mut state.global_email)
                    .hint_text("name@example.com")
                    .desired_width(email_width),
            );
        });
        ui.add_space(5.0);
        ui.horizontal(|ui| {
            if ui
                .button("保存到全局")
                .on_hover_text("写入用户级 git 配置，影响所有未单独设置本仓库身份的仓库")
                .clicked()
            {
                actions.push(CredAction::SaveIdentity {
                    name: state.global_name.clone(),
                    email: state.global_email.clone(),
                    global: true,
                });
            }
        });
        if state.local_override {
            ui.label(
                RichText::new("此仓库已单独设置身份：修改全局默认不会覆盖它，只影响未单独设置的仓库。")
                    .size(10.8)
                    .color(theme::YELLOW),
            );
        } else {
            ui.label(
                RichText::new("全局值保存在 ~/.gitconfig，独立于本仓库 .git/config。")
                    .size(10.8)
                    .color(theme::FG_MUTED),
            );
        }
    });
    ui.add_space(7.0);

    // ---- system identity (read-only) ----
    cred_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("系统级")
                    .strong()
                    .size(12.5)
                    .color(theme::FG_PRIMARY),
            );
            cred_badge(ui, "机器级 · --system · 只读", theme::YELLOW);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new("Git 安装目录的 etc/gitconfig")
                        .font(FontId::new(10.5, FontFamily::Monospace))
                        .color(theme::FG_MUTED),
                );
            });
        });
        ui.add_space(3.0);
        ui.label(
            RichText::new(format!(
                "用户名：{}    邮箱：{}",
                show_or_unset(&state.system_name),
                show_or_unset(&state.system_email)
            ))
            .size(11.5)
            .color(theme::FG_SECONDARY),
        );
        ui.label(
            RichText::new("本界面不会写入系统级配置；只有本仓库与全局都未设置时，它才作为最后回退。")
                .size(10.8)
                .color(theme::FG_MUTED),
        );
    });
}

fn cred_remotes_page(ui: &mut Ui, state: &mut CredUi, actions: &mut Vec<CredAction>) {
    cred_heading(
        ui,
        "远程地址",
        "管理本仓库的 remote.<name>.url：编辑后保存等价于 git remote set-url；添加 / 删除等价于 git remote add / remove。",
    );
    ui.horizontal(|ui| {
        cred_badge(ui, "仅此仓库 · --local", theme::CYAN);
        ui.label(
            RichText::new("remote.<name>.url 保存在 .git/config，不涉及全局配置")
                .size(10.8)
                .color(theme::FG_MUTED),
        );
    });
    ui.add_space(6.0);
    if state.remotes.is_empty() {
        cred_card(ui, |ui| {
            ui.label(
                RichText::new("此仓库还没有配置远程")
                    .strong()
                    .size(12.0)
                    .color(theme::YELLOW),
            );
            ui.label(
                RichText::new("在下方添加一个远程（例如 origin），即可推送、拉取并为分支设置上游跟踪。")
                    .size(11.3)
                    .color(theme::FG_SECONDARY),
            );
        });
        ui.add_space(6.0);
    }
    for index in 0..state.remotes.len() {
        let remote = &mut state.remotes[index];
        let name = remote.name.clone();
        let dirty = remote.url.trim() != remote.original;
        cred_card(ui, |ui| {
            ui.horizontal(|ui| {
                egui::Frame::NONE
                    .fill(theme::BG_CARD)
                    .corner_radius(4)
                    .inner_margin(Margin::symmetric(7, 2))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(&name)
                                .strong()
                                .font(FontId::new(11.5, FontFamily::Monospace))
                                .color(theme::ACCENT),
                        );
                    });
                ui.label(
                    RichText::new("fetch / push 使用同一地址")
                        .size(10.5)
                        .color(theme::FG_MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if dirty {
                        cred_badge(ui, "有未保存修改", theme::YELLOW);
                    }
                });
            });
            ui.add_space(4.0);
            let url_width = (ui.available_width() - 6.0).max(120.0);
            ui.add(
                egui::TextEdit::singleline(&mut remote.url)
                    .font(FontId::new(11.0, FontFamily::Monospace))
                    .hint_text("仓库地址，如 https://github.com/owner/repo.git 或 git@github.com:owner/repo.git")
                    .desired_width(url_width),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let can_save = dirty && !remote.url.trim().is_empty();
                if ui
                    .add_enabled(can_save, egui::Button::new("保存地址"))
                    .on_hover_text("git remote set-url")
                    .clicked()
                {
                    actions.push(CredAction::SetRemoteUrl {
                        remote: name.clone(),
                        url: remote.url.trim().to_string(),
                    });
                }
                if let Some(new_url) = creds::toggle_remote_url(remote.url.trim()) {
                    let label = if new_url.starts_with("https://") {
                        "转为 HTTPS"
                    } else {
                        "转为 SSH"
                    };
                    if ui
                        .small_button(label)
                        .on_hover_text(format!("改为 {new_url} 并保存"))
                        .clicked()
                    {
                        actions.push(CredAction::SetRemoteUrl {
                            remote: name.clone(),
                            url: new_url,
                        });
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if remote.confirm_remove {
                        if ui.small_button("取消").clicked() {
                            remote.confirm_remove = false;
                        }
                        if ui
                            .button(RichText::new("确认删除？").color(theme::RED))
                            .on_hover_text("git remote remove，同时删除对应的远程跟踪分支与分支上游配置")
                            .clicked()
                        {
                            actions.push(CredAction::RemoveRemote { name: name.clone() });
                        }
                    } else if ui
                        .small_button("删除远程")
                        .on_hover_text("git remote remove")
                        .clicked()
                    {
                        remote.confirm_remove = true;
                    }
                });
            });
        });
        ui.add_space(6.0);
    }

    cred_card(ui, |ui| {
        ui.label(
            RichText::new("添加远程")
                .strong()
                .size(12.5)
                .color(theme::FG_PRIMARY),
        );
        ui.add_space(4.0);
        egui::Grid::new("cred_add_remote_grid")
            .num_columns(2)
            .spacing(Vec2::new(10.0, 6.0))
            .show(ui, |ui| {
                ui.label(RichText::new("名称").size(11.0).color(theme::FG_MUTED));
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.new_remote_name)
                            .hint_text("例如 origin")
                            .desired_width(150.0),
                    );
                    ui.label(RichText::new("常用：").size(10.5).color(theme::FG_MUTED));
                    if ui.small_button("origin").clicked() {
                        state.new_remote_name = "origin".to_string();
                    }
                    if ui.small_button("upstream").clicked() {
                        state.new_remote_name = "upstream".to_string();
                    }
                });
                ui.end_row();
                ui.label(RichText::new("地址").size(11.0).color(theme::FG_MUTED));
                let add_width = (ui.available_width() - 12.0).max(140.0);
                ui.add(
                    egui::TextEdit::singleline(&mut state.new_remote_url)
                        .font(FontId::new(11.0, FontFamily::Monospace))
                        .hint_text("https://github.com/owner/repo.git 或 git@github.com:owner/repo.git")
                        .desired_width(add_width),
                );
                ui.end_row();
            });
        ui.add_space(5.0);
        ui.horizontal(|ui| {
            if ui
                .button("添加远程")
                .on_hover_text("git remote add，并自动写入 fetch 规则")
                .clicked()
            {
                actions.push(CredAction::AddRemote {
                    name: state.new_remote_name.clone(),
                    url: state.new_remote_url.clone(),
                });
            }
            ui.label(
                RichText::new("新增后会自动出现在「分支跟踪」的远程列表中")
                    .size(10.8)
                    .color(theme::FG_MUTED),
            );
        });
    });
}

fn cred_branches_page(ui: &mut Ui, state: &mut CredUi, actions: &mut Vec<CredAction>) {
    cred_heading(
        ui,
        "本地分支的上游跟踪",
        "为每个本地分支指定它对应的远程与远程分支（branch.<name>.remote / branch.<name>.merge）。fetch / pull / push 默认以这里为准；只写入本仓库 .git/config，不影响全局配置。",
    );
    ui.horizontal(|ui| {
        cred_badge(ui, "仅此仓库 · --local", theme::CYAN);
        ui.label(
            RichText::new("等价于 git branch --set-upstream-to=<远程>/<分支> <本地分支>")
                .size(10.8)
                .color(theme::FG_MUTED),
        );
    });
    ui.add_space(6.0);
    let remote_names: Vec<String> = state.remotes.iter().map(|remote| remote.name.clone()).collect();
    if remote_names.is_empty() {
        cred_card(ui, |ui| {
            ui.label(
                RichText::new("还没有可用的远程")
                    .strong()
                    .size(12.0)
                    .color(theme::YELLOW),
            );
            ui.label(
                RichText::new("请先在「远程地址」中添加至少一个远程（如 origin），再回来为分支选择对应的远程分支。")
                    .size(11.3)
                    .color(theme::FG_SECONDARY),
            );
            ui.add_space(4.0);
            if ui.button("前往远程地址设置").clicked() {
                state.section = CredSection::Remotes;
            }
        });
        ui.add_space(6.0);
    }
    if state.branches.is_empty() {
        cred_card(ui, |ui| {
            ui.label(
                RichText::new("此仓库还没有本地分支（尚无提交）")
                    .size(11.5)
                    .color(theme::FG_MUTED),
            );
        });
        return;
    }
    let all_remote_branches = state.remote_branches.clone();
    for index in 0..state.branches.len() {
        let branch = &mut state.branches[index];
        let branch_name = branch.name.clone();
        let candidates = upstream_branch_candidates(
            &all_remote_branches,
            &branch.selected_remote,
            &branch_name,
            &branch.original_branch,
        );
        let saved_exists = branch.has_upstream
            && !branch.original_remote.is_empty()
            && !branch.original_branch.is_empty()
            && all_remote_branches
                .iter()
                .any(|name| name == &format!("{}/{}", branch.original_remote, branch.original_branch));
        let dirty = if branch.has_upstream {
            branch.selected_remote != branch.original_remote
                || branch.selected_branch != branch.original_branch
        } else {
            !branch.selected_remote.is_empty() && !branch.selected_branch.is_empty()
        };
        cred_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&branch_name)
                        .strong()
                        .font(FontId::new(12.0, FontFamily::Monospace))
                        .color(theme::FG_PRIMARY),
                );
                if branch.is_head {
                    cred_badge(ui, "HEAD", theme::ACCENT);
                }
                ui.label(RichText::new("→").size(12.0).color(theme::FG_MUTED));
                if branch.has_upstream && !branch.upstream.is_empty() {
                    cred_badge(ui, &format!("跟踪 {}", branch.upstream), theme::GREEN);
                    if !saved_exists {
                        ui.label(
                            RichText::new("尚未在本地发现对应的远程跟踪分支")
                                .size(10.5)
                                .color(theme::YELLOW),
                        );
                    }
                } else {
                    ui.label(
                        RichText::new("未设置上游")
                            .size(11.3)
                            .color(theme::FG_MUTED),
                    );
                }
            });
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("远程").size(11.0).color(theme::FG_MUTED));
                egui::ComboBox::from_id_salt(format!("cred_branch_remote_{branch_name}"))
                    .selected_text(if branch.selected_remote.is_empty() {
                        "未选择".to_string()
                    } else {
                        branch.selected_remote.clone()
                    })
                    .width(124.0)
                    .show_ui(ui, |ui| {
                        if remote_names.is_empty() {
                            ui.label(RichText::new("没有远程").size(11.0).color(theme::FG_MUTED));
                        }
                        for remote in &remote_names {
                            let is_selected = branch.selected_remote == *remote;
                            if ui.selectable_label(is_selected, remote).clicked() {
                                branch.selected_remote = remote.clone();
                                let next = upstream_branch_candidates(
                                    &all_remote_branches,
                                    remote,
                                    &branch_name,
                                    &branch.original_branch,
                                );
                                branch.selected_branch = default_upstream_branch(
                                    &next,
                                    &branch_name,
                                    &branch.original_branch,
                                );
                                ui.close();
                            }
                        }
                    });
                ui.label(RichText::new("远程分支").size(11.0).color(theme::FG_MUTED));
                egui::ComboBox::from_id_salt(format!("cred_branch_target_{branch_name}"))
                    .selected_text(if branch.selected_branch.is_empty() {
                        "未选择".to_string()
                    } else {
                        branch.selected_branch.clone()
                    })
                    .width(190.0)
                    .show_ui(ui, |ui| {
                        if candidates.is_empty() {
                            ui.label(
                                RichText::new("请先选择远程")
                                    .size(11.0)
                                    .color(theme::FG_MUTED),
                            );
                        }
                        for candidate in &candidates {
                            let is_selected = branch.selected_branch == *candidate;
                            if ui.selectable_label(is_selected, candidate).clicked() {
                                branch.selected_branch = candidate.clone();
                                ui.close();
                            }
                        }
                    });
                let can_save = dirty
                    && !branch.selected_remote.is_empty()
                    && !branch.selected_branch.is_empty();
                if ui
                    .add_enabled(can_save, egui::Button::new("保存上游"))
                    .on_hover_text("写入 branch.<name>.remote 与 branch.<name>.merge（仅本仓库）")
                    .clicked()
                {
                    actions.push(CredAction::SetUpstream {
                        branch: branch_name.clone(),
                        remote: branch.selected_remote.clone(),
                        remote_branch: branch.selected_branch.clone(),
                    });
                }
                if branch.has_upstream
                    && ui
                        .small_button("取消跟踪")
                        .on_hover_text("git branch --unset-upstream，只影响本仓库")
                        .clicked()
                {
                    actions.push(CredAction::UnsetUpstream {
                        branch: branch_name.clone(),
                    });
                }
            });
        });
        ui.add_space(6.0);
    }
    ui.label(
        RichText::new("跟踪设置保存在本仓库 .git/config 的 branch.<name>.remote / branch.<name>.merge；全局配置中的默认值保持不变。若所选远程分支尚未拉取，保存后首次 push -u 或 fetch 会创建对应的远程跟踪引用。")
            .size(10.8)
            .color(theme::FG_MUTED),
    );
}

fn cred_ssh_page(
    ui: &mut Ui,
    state: &mut CredUi,
    actions: &mut Vec<CredAction>,
    active_key: &Option<String>,
    ctx: &egui::Context,
) {
    cred_heading(
        ui,
        "SSH 密钥",
        "选择 fetch / pull / push 时使用的私钥，或生成新的 ed25519 密钥并测试连通性。应用只记住私钥路径，不保存口令。",
    );
    cred_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("网络操作使用的密钥").size(11.5).color(theme::FG_SECONDARY));
            let active_text = active_key
                .as_ref()
                .and_then(|path| {
                    state
                        .keys
                        .iter()
                        .find(|key| key.path.to_string_lossy() == path.as_str())
                        .map(|key| format!("{}（{}）", key.name, key.kind))
                })
                .unwrap_or_else(|| "未指定（使用默认 ssh / ssh-agent）".to_string());
            egui::ComboBox::from_id_salt("ssh_key_picker")
                .selected_text(active_text)
                .width(320.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(active_key.is_none(), "未指定（使用默认 ssh / ssh-agent）")
                        .clicked()
                    {
                        actions.push(CredAction::SelectKey(None));
                        ui.close();
                    }
                    for key in &state.keys {
                        let path = key.path.to_string_lossy().to_string();
                        if ui
                            .selectable_label(
                                active_key.as_deref() == Some(path.as_str()),
                                format!("{}（{}）", key.name, key.kind),
                            )
                            .clicked()
                        {
                            actions.push(CredAction::SelectKey(Some(path)));
                            ui.close();
                        }
                    }
                });
        });
        ui.label(
            RichText::new("选中的密钥会在 fetch / pull / push 时通过 GIT_SSH_COMMAND 传给 ssh（仅指定该密钥）。")
                .size(10.8)
                .color(theme::FG_MUTED),
        );
    });
    ui.add_space(6.0);
    cred_card(ui, |ui| {
        ui.label(
            RichText::new(format!("~/.ssh 中的密钥对（{} 个）", state.keys.len()))
                .strong()
                .size(12.0)
                .color(theme::FG_PRIMARY),
        );
        ui.add_space(4.0);
        if state.keys.is_empty() {
            ui.label(
                RichText::new("没有找到密钥对（需要私钥与同名 .pub 公钥同时存在）")
                    .size(11.3)
                    .color(theme::FG_MUTED),
            );
        }
        for key in &state.keys {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&key.name)
                        .strong()
                        .font(FontId::new(11.5, FontFamily::Monospace))
                        .color(theme::FG_PRIMARY),
                );
                cred_badge(ui, &key.kind, theme::FG_SECONDARY);
                if ui
                    .small_button("复制公钥")
                    .on_hover_text(&key.public_key)
                    .clicked()
                {
                    ctx.copy_text(key.public_key.clone());
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(key.path.display().to_string())
                            .size(10.5)
                            .color(theme::FG_MUTED),
                    )
                    .truncate(),
                );
            });
        }
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);
        ui.label(
            RichText::new("生成新密钥")
                .strong()
                .size(12.0)
                .color(theme::FG_PRIMARY),
        );
        ui.add_space(3.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("文件名").size(11.0).color(theme::FG_MUTED));
            ui.add(
                egui::TextEdit::singleline(&mut state.new_key_name)
                    .hint_text("如 id_ed25519_work")
                    .desired_width(170.0),
            );
            ui.label(RichText::new("备注").size(11.0).color(theme::FG_MUTED));
            ui.add(
                egui::TextEdit::singleline(&mut state.new_key_comment)
                    .hint_text("例如邮箱")
                    .desired_width(160.0),
            );
            if ui
                .button("生成 ed25519 密钥")
                .on_hover_text("在 ~/.ssh 下生成无口令密钥，自动选中并复制公钥")
                .clicked()
            {
                actions.push(CredAction::GenerateKey {
                    name: state.new_key_name.clone(),
                    comment: state.new_key_comment.clone(),
                });
            }
        });
        ui.label(
            RichText::new("生成的密钥保存在 ~/.ssh，公钥会复制到剪贴板；请把公钥添加到 GitHub / GitLab 等平台。")
                .size(10.8)
                .color(theme::FG_MUTED),
        );
    });
    ui.add_space(6.0);
    cred_card(ui, |ui| {
        ui.label(
            RichText::new("连通性测试")
                .strong()
                .size(12.0)
                .color(theme::FG_PRIMARY),
        );
        ui.add_space(3.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("主机").size(11.0).color(theme::FG_MUTED));
            ui.add(
                egui::TextEdit::singleline(&mut state.host)
                    .hint_text("github.com")
                    .desired_width(180.0),
            );
            if ui
                .add_enabled(
                    !state.testing,
                    egui::Button::new(if state.testing {
                        "测试中…"
                    } else {
                        "测试 SSH 连接"
                    }),
                )
                .on_hover_text("ssh -T git@主机，使用上面选中的密钥")
                .clicked()
            {
                actions.push(CredAction::TestSsh {
                    host: state.host.clone(),
                });
            }
            if state.testing {
                ui.spinner();
            }
            ui.label(
                RichText::new("ssh -T git@主机").size(10.8).color(theme::FG_MUTED),
            );
        });
        if let Some(output) = &state.test_output {
            ui.add_space(4.0);
            egui::Frame::NONE
                .fill(theme::BG_INPUT)
                .corner_radius(5)
                .inner_margin(Margin::symmetric(9, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for line in output.lines() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(line)
                                    .font(FontId::new(11.0, FontFamily::Monospace))
                                    .color(theme::FG_SECONDARY),
                            )
                            .truncate(),
                        );
                    }
                });
        }
    });
}

fn cred_https_page(ui: &mut Ui, state: &mut CredUi, actions: &mut Vec<CredAction>) {
    cred_heading(
        ui,
        "HTTPS 凭据助手",
        "配置全局 credential.helper，让 git 记住 HTTPS 账号与令牌。此项写入全局 ~/.gitconfig，不会写入本仓库 .git/config，也不会被本仓库身份设置覆盖。",
    );
    cred_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("当前全局 credential.helper").size(11.5).color(theme::FG_SECONDARY),
            );
            cred_badge(
                ui,
                &if state.helper_current.is_empty() {
                    "未设置".to_string()
                } else {
                    state.helper_current.clone()
                },
                if state.helper_current.is_empty() {
                    theme::FG_MUTED
                } else {
                    theme::GREEN
                },
            );
        });
        ui.add_space(5.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("常用").size(11.0).color(theme::FG_MUTED));
            for preset in ["manager", "manager-core", "store", "cache"] {
                if ui.small_button(preset).clicked() {
                    state.helper_input = preset.to_string();
                }
            }
        });
        ui.add_space(4.0);
        let input_width = (ui.available_width() - 110.0).max(180.0);
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut state.helper_input)
                    .hint_text("留空表示清除；也可写带参数的值，如 cache --timeout=3600")
                    .desired_width(input_width),
            );
            if ui.button("保存凭据助手").clicked() {
                actions.push(CredAction::SaveHelper(state.helper_input.clone()));
            }
        });
        if state.helper_input.contains("store") {
            ui.add_space(3.0);
            ui.label(
                RichText::new("提示：store 会把账号密码 / 访问令牌明文保存在用户目录的 .git-credentials 中；Windows 推荐 manager 或 manager-core。")
                    .size(10.8)
                    .color(theme::YELLOW),
            );
        }
    });
}

fn cred_proxy_page(ui: &mut Ui, state: &mut CredUi, actions: &mut Vec<CredAction>) {
    cred_heading(
        ui,
        "Git 网络代理",
        "配置全局 http.proxy / https.proxy（写入 ~/.gitconfig，只影响 Git 与本应用的网络操作）。拉取或推送报 Connection was reset、超时时填写本机代理端口。",
    );
    let system_proxy = creds::windows_system_proxy().unwrap_or_default();
    cred_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("当前全局代理").size(11.5).color(theme::FG_SECONDARY),
            );
            cred_badge(
                ui,
                &if state.proxy_current.is_empty() {
                    "未设置（直连）".to_string()
                } else {
                    state.proxy_current.clone()
                },
                if state.proxy_current.is_empty() {
                    theme::FG_MUTED
                } else {
                    theme::GREEN
                },
            );
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!(
                "Windows 系统代理：{}",
                if system_proxy.is_empty() {
                    "未启用".to_string()
                } else {
                    system_proxy.clone()
                }
            ))
            .size(11.0)
            .color(theme::FG_SECONDARY),
        );
        ui.label(
            RichText::new("未设置 Git 代理且没有代理环境变量时，网络操作会自动尝试沿用上面的系统代理。")
                .size(10.8)
                .color(theme::FG_MUTED),
        );
        ui.add_space(5.0);
        let input_width = (ui.available_width() - 110.0).max(180.0);
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut state.proxy_input)
                    .hint_text("留空表示清除；如 http://127.0.0.1:7890 或 socks5://127.0.0.1:7890")
                    .desired_width(input_width),
            );
            if ui.button("保存代理").clicked() {
                actions.push(CredAction::SaveProxy(state.proxy_input.clone()));
            }
        });
        ui.add_space(3.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("常用端口").size(11.0).color(theme::FG_MUTED));
            for preset in ["http://127.0.0.1:7890", "http://127.0.0.1:7897", "socks5://127.0.0.1:7890"] {
                if ui.small_button(preset).clicked() {
                    state.proxy_input = preset.to_string();
                }
            }
        });
    });
}

fn section_header(ui: &mut Ui, title: &str, count: usize, plus: bool) -> bool {
    let mut clicked = false;
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(title)
                .size(11.0)
                .strong()
                .color(theme::FG_MUTED),
        );
        if count > 0 {
            ui.label(
                RichText::new(count.to_string())
                    .size(10.5)
                    .color(theme::FG_MUTED),
            );
        }
        if plus {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .small_button("+")
                    .on_hover_text("在 HEAD 上新建分支")
                    .clicked()
                {
                    clicked = true;
                }
            });
        }
    });
    clicked
}

fn ref_row(
    ui: &mut Ui,
    label: &str,
    dot: Option<Color32>,
    trailing: Option<&str>,
    selected: bool,
    bold: bool,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 23.0), Sense::click());
    let painter = ui.painter().clone();
    if selected {
        painter.rect_filled(rect, CornerRadius::same(4), theme::BG_SELECTED);
    } else if response.hovered() {
        painter.rect_filled(rect, CornerRadius::same(4), theme::BG_HOVER);
    }
    let mut x = rect.left() + 6.0;
    if let Some(colour) = dot {
        painter.circle_filled(Pos2::new(x + 4.0, rect.center().y), 3.5, colour);
        x += 14.0;
    }
    let mut right = rect.right() - 6.0;
    if let Some(t) = trailing {
        if !t.is_empty() {
            let tg = painter.layout_no_wrap(
                t.to_string(),
                FontId::new(10.0, FontFamily::Proportional),
                theme::FG_MUTED,
            );
            let tw = tg.size().x;
            painter.galley(
                Pos2::new(right - tw, rect.center().y - tg.size().y * 0.5),
                tg,
                theme::FG_MUTED,
            );
            right -= tw + 8.0;
        }
    }
    let fg = if selected {
        Color32::WHITE
    } else {
        theme::FG_PRIMARY
    };
    let galley = fit_text(
        &painter,
        label,
        FontId::new(12.5, FontFamily::Proportional),
        fg,
        (right - x).max(20.0),
    );
    let y = rect.center().y - galley.size().y * 0.5;
    if bold {
        painter.galley(Pos2::new(x + 0.5, y), galley.clone(), fg);
    }
    painter.galley(Pos2::new(x, y), galley, fg);
    response
}

fn chip_label(ui: &mut Ui, text: &str, fill: Color32, stroke: Color32, fg: Color32) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::new(11.0, FontFamily::Proportional), fg);
    let size = Vec2::new(galley.size().x + 10.0, 17.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0, stroke.gamma_multiply(0.75)),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        Pos2::new(rect.left() + 5.0, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
}

fn meta_row(ui: &mut Ui, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(48.0, 18.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.label(RichText::new(label).size(11.0).color(theme::FG_MUTED));
            },
        );
        add(ui);
    });
}

fn paint_mini_button(
    ui: &mut Ui,
    rect: Rect,
    label: &str,
    enabled: bool,
    id: Id,
    base: Color32,
) -> bool {
    let response = ui.interact(rect, id, Sense::click());
    let hovered = response.hovered() && enabled;
    let painter = ui.painter();
    let fill = if hovered {
        theme::BG_HOVER
    } else {
        theme::BG_CARD
    };
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0, base.gamma_multiply(0.55)),
        egui::StrokeKind::Inside,
    );
    let fg = if !enabled {
        theme::FG_MUTED
    } else if hovered {
        Color32::WHITE
    } else {
        theme::FG_PRIMARY
    };
    let galley = painter.layout_no_wrap(
        label.to_string(),
        FontId::new(11.0, FontFamily::Proportional),
        fg,
    );
    painter.galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        fg,
    );
    response.clicked() && enabled
}

/// Working-tree actions for one file (also reused inside the page-tab context menu).
fn file_context_items(
    ui: &mut Ui,
    acts: &mut Vec<DetailAction>,
    change: &repo::ScmChange,
    path: &str,
) {
    let path = path.to_string();
    let can_stage = change.untracked
        || change.conflicted
        || change.unstaged.is_some()
        || (change.staged.is_none() && !change.conflicted);
    let can_unstage = change.staged.is_some();
    let untracked = change.untracked;
    let conflicted = change.conflicted;
    if conflicted {
        if ui.button("解决冲突…").clicked() {
            acts.push(DetailAction::ResolveConflict(path.clone()));
            ui.close();
        }
        ui.separator();
    }
    if ui
        .add_enabled(can_stage, egui::Button::new("暂存"))
        .clicked()
    {
        acts.push(DetailAction::Stage(path.clone()));
        ui.close();
    }
    if ui
        .add_enabled(can_unstage, egui::Button::new("取消暂存"))
        .clicked()
    {
        acts.push(DetailAction::Unstage(path.clone()));
        ui.close();
    }
    ui.separator();
    if ui.button("放弃更改…").clicked() {
        acts.push(DetailAction::Discard {
            path: path.clone(),
            untracked,
        });
        ui.close();
    }
}

fn resp_context_file(
    response: &egui::Response,
    acts: &mut Vec<DetailAction>,
    change: &repo::ScmChange,
    path: &str,
) {
    let path = path.to_string();
    response.context_menu(|ui| {
        ui.set_min_width(150.0);
        file_context_items(ui, acts, change, &path);
    });
}

/// Status badge colour and letter for a `FileChange::kind` / `ScmChange` kind.
fn change_badge(kind: char) -> (Color32, &'static str) {
    match kind {
        'A' => (theme::GREEN, "A"),
        'M' => (theme::YELLOW, "M"),
        'D' => (theme::RED, "D"),
        'R' => (theme::CYAN, "R"),
        'U' => (theme::FG_MUTED, "U"),
        '!' => (theme::PURPLE, "!"),
        _ => (theme::FG_SECONDARY, "?"),
    }
}

/// Small coloured 16×16 status badge used in file headers and page tabs.
fn paint_change_badge(ui: &mut Ui, colour: Color32, letter: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(16.0, 16.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), colour.gamma_multiply(0.25));
    let galley = painter.layout_no_wrap(
        letter.to_string(),
        FontId::new(10.5, FontFamily::Monospace),
        colour,
    );
    painter.galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        colour,
    );
}

/// Paints one right-panel page tab (Sublime Merge style) and returns its response together with
/// the hit rectangle of the close button (when the tab is closable).
fn paint_detail_tab(
    ui: &mut Ui,
    id: Id,
    active: bool,
    badge: Option<(&str, Color32)>,
    label: &str,
    closable: bool,
) -> (egui::Response, Option<Rect>) {
    const TAB_H: f32 = 28.0;
    let font = FontId::new(12.0, FontFamily::Proportional);
    let fg = if active {
        Color32::from_rgb(0xf0, 0xf3, 0xf8)
    } else {
        theme::FG_SECONDARY
    };
    let label_w = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), fg)
        .size()
        .x
        .min(176.0)
        .max(20.0);
    let pad_left = 10.0;
    let pad_right = if closable { 5.0 } else { 12.0 };
    let badge_w = if badge.is_some() { 16.0 + 6.0 } else { 0.0 };
    let close_w = if closable { 16.0 + 8.0 } else { 0.0 };
    let width = pad_left + badge_w + label_w + close_w + pad_right;
    let (rect, response) = ui
        .push_id(id, |ui| {
            ui.allocate_exact_size(Vec2::new(width, TAB_H), Sense::click())
        })
        .inner;
    let painter = ui.painter();
    let radius = CornerRadius {
        nw: 6,
        ne: 6,
        sw: 0,
        se: 0,
    };
    if active {
        // The active tab visually merges with the diff body below it.
        painter.rect_filled(rect, radius, theme::BG_ROOT);
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
        painter.rect_filled(
            Rect::from_min_max(
                Pos2::new(rect.left() + 1.0, rect.bottom() - 2.0),
                Pos2::new(rect.right() - 1.0, rect.bottom()),
            ),
            0,
            theme::BG_ROOT,
        );
        painter.rect_filled(
            Rect::from_min_size(
                Pos2::new(rect.left() + 7.0, rect.top() + 1.0),
                Vec2::new((rect.width() - 14.0).max(6.0), 2.0),
            ),
            CornerRadius::same(1),
            theme::ACCENT,
        );
    } else if response.hovered() {
        painter.rect_filled(rect, radius, theme::BG_HOVER);
    } else {
        painter.rect_filled(rect, radius, theme::BG_PANEL_ALT);
    }
    let mut x = rect.left() + pad_left;
    if let Some((letter, colour)) = badge {
        let badge_rect =
            Rect::from_min_size(Pos2::new(x, rect.center().y - 8.0), Vec2::new(16.0, 16.0));
        painter.rect_filled(badge_rect, CornerRadius::same(3), colour.gamma_multiply(0.25));
        let galley = painter.layout_no_wrap(
            letter.to_string(),
            FontId::new(10.5, FontFamily::Monospace),
            colour,
        );
        painter.galley(
            Pos2::new(
                badge_rect.center().x - galley.size().x * 0.5,
                badge_rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            colour,
        );
        x += badge_w;
    }
    let galley = fit_text(painter, label, font, fg, label_w);
    painter.galley(Pos2::new(x, rect.center().y - galley.size().y * 0.5), galley, fg);
    let close_rect = if closable {
        let close = Rect::from_min_size(
            Pos2::new(x + label_w + 8.0, rect.center().y - 8.0),
            Vec2::new(16.0, 16.0),
        );
        let close_hovered = ui
            .input(|input| input.pointer.hover_pos())
            .map(|pos| close.contains(pos))
            .unwrap_or(false);
        if close_hovered {
            painter.rect_filled(close, CornerRadius::same(4), theme::BG_HOVER);
        }
        let colour = if close_hovered {
            Color32::WHITE
        } else {
            theme::FG_MUTED
        };
        let centre = close.center();
        let stroke = Stroke::new(1.3, colour);
        painter.line_segment(
            [
                Pos2::new(centre.x - 3.5, centre.y - 3.5),
                Pos2::new(centre.x + 3.5, centre.y + 3.5),
            ],
            stroke,
        );
        painter.line_segment(
            [
                Pos2::new(centre.x - 3.5, centre.y + 3.5),
                Pos2::new(centre.x + 3.5, centre.y - 3.5),
            ],
            stroke,
        );
        Some(close)
    } else {
        None
    };
    (response, close_rect)
}


/// Builds the flattened combined diff for every changed file (up to a file / line budget).
/// Per-file diffs are produced in parallel because each one shells out to `git`.
fn build_all_diff(session: &RepoSession, details: &CommitDetails) -> AllDiff {
    const MAX_FILES: usize = 60;
    let take = details.file_changes.len().min(MAX_FILES);
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8)
        .min(take.max(1));
    let counter = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<String>>> = (0..take).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let index = counter.fetch_add(1, Ordering::Relaxed);
                if index >= take {
                    break;
                }
                let text = session.file_diff(details, &details.file_changes[index]);
                *slots[index].lock().unwrap() = Some(text);
            });
        }
    });
    let texts: Vec<String> = slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap().unwrap_or_default())
        .collect();

    let mut sections: Vec<FileDiffSection> = Vec::new();
    let mut rows: Vec<AllRow> = Vec::new();
    let mut side_rows: Vec<AllRow> = Vec::new();
    let mut budget = MAX_DIFF_LINES;
    let mut processed = 0usize;
    for (index, change) in details.file_changes.iter().enumerate() {
        if processed >= take || budget == 0 {
            break;
        }
        processed += 1;
        let mut lines = parse_diff(&texts[index]);
        let mut note = None;
        if lines.is_empty() {
            note = Some("（二进制文件、空文件或仅文件模式变化，没有文本差异）".to_string());
        } else if lines.len() > budget {
            lines.truncate(budget.saturating_sub(1));
            lines.push(DiffLine {
                kind: DiffKind::Meta,
                old_no: None,
                new_no: None,
                text: "… （差异过长，已省略其余内容）".to_string(),
            });
        }
        budget = budget.saturating_sub(lines.len());
        let section_index = sections.len();
        rows.push(AllRow::Header(section_index));
        side_rows.push(AllRow::Header(section_index));
        for line in 0..lines.len() {
            rows.push(AllRow::Line {
                section: section_index,
                line,
            });
        }
        let side = diff::build_side_rows(&lines);
        for row in 0..side.len() {
            side_rows.push(AllRow::SideLine {
                section: section_index,
                row,
            });
        }
        if note.is_some() {
            rows.push(AllRow::Note(section_index));
            side_rows.push(AllRow::Note(section_index));
        }
        sections.push(FileDiffSection {
            index,
            change: change.clone(),
            lines,
            side,
            note,
        });
    }
    let hidden = details.file_changes.len().saturating_sub(processed);
    if hidden > 0 {
        rows.push(AllRow::Truncated(hidden));
        side_rows.push(AllRow::Truncated(hidden));
    }
    AllDiff {
        sections,
        rows,
        side_rows,
    }
}

fn paint_diff_line(
    painter: &egui::Painter,
    rect: Rect,
    line: &DiffLine,
    font: &FontId,
    gutter_font: &FontId,
    gutter_w: f32,
) {
    let (fg, bg) = match line.kind {
        DiffKind::Add => (theme::DIFF_ADD_FG, Some(theme::DIFF_ADD_BG)),
        DiffKind::Del => (theme::DIFF_DEL_FG, Some(theme::DIFF_DEL_BG)),
        DiffKind::Hunk => (theme::DIFF_HUNK_FG, Some(theme::DIFF_HUNK_BG)),
        DiffKind::Meta => (theme::DIFF_META_FG, None),
        DiffKind::Context => (theme::FG_PRIMARY, None),
    };
    if let Some(bg) = bg {
        painter.rect_filled(rect, 0, bg);
    }
    if let Some(n) = line.old_no {
        painter.text(
            Pos2::new(rect.left() + 22.0, rect.center().y),
            Align2::RIGHT_CENTER,
            n.to_string(),
            gutter_font.clone(),
            theme::FG_MUTED,
        );
    }
    if let Some(n) = line.new_no {
        painter.text(
            Pos2::new(rect.left() + gutter_w - 4.0, rect.center().y),
            Align2::RIGHT_CENTER,
            n.to_string(),
            gutter_font.clone(),
            theme::FG_MUTED,
        );
    }
    let x = rect.left() + gutter_w + 4.0;
    if matches!(line.kind, DiffKind::Add | DiffKind::Del) {
        let prefix = if line.kind == DiffKind::Add { "+" } else { "-" };
        painter.text(
            Pos2::new(x, rect.center().y),
            Align2::LEFT_CENTER,
            prefix,
            font.clone(),
            fg,
        );
    }
    if !line.text.is_empty() {
        painter.text(
            Pos2::new(x + 11.0, rect.center().y),
            Align2::LEFT_CENTER,
            line.text.as_str(),
            font.clone(),
            fg,
        );
    }
}

/// Paints one side-by-side row: two independently coloured columns split by a thin divider.
fn paint_side_row(
    painter: &egui::Painter,
    rect: Rect,
    row: &SideRow,
    font: &FontId,
    gutter_font: &FontId,
    gutter_w: f32,
) {
    match row {
        SideRow::Span(line) => {
            let (fg, bg) = match line.kind {
                DiffKind::Hunk => (theme::DIFF_HUNK_FG, Some(theme::DIFF_HUNK_BG)),
                DiffKind::Meta => (theme::DIFF_META_FG, None),
                DiffKind::Add => (theme::DIFF_ADD_FG, Some(theme::DIFF_ADD_BG)),
                DiffKind::Del => (theme::DIFF_DEL_FG, Some(theme::DIFF_DEL_BG)),
                DiffKind::Context => (theme::FG_PRIMARY, None),
            };
            if let Some(bg) = bg {
                painter.rect_filled(rect, 0, bg);
            }
            let galley = fit_text(
                painter,
                &line.text,
                font.clone(),
                fg,
                (rect.width() - 20.0).max(40.0),
            );
            painter.galley(
                Pos2::new(rect.left() + 10.0, rect.center().y - galley.size().y * 0.5),
                galley,
                fg,
            );
        }
        SideRow::Pair { left, right } => {
            let mid = rect.center().x;
            let left_rect = Rect::from_min_max(rect.left_top(), Pos2::new(mid, rect.bottom()));
            let right_rect = Rect::from_min_max(Pos2::new(mid, rect.top()), rect.right_bottom());
            paint_side_cell(painter, left_rect, left.as_ref(), true, font, gutter_font, gutter_w);
            paint_side_cell(painter, right_rect, right.as_ref(), false, font, gutter_font, gutter_w);
            painter.line_segment(
                [Pos2::new(mid, rect.top()), Pos2::new(mid, rect.bottom())],
                Stroke::new(1.0, theme::BORDER),
            );
        }
    }
}

fn paint_side_cell(
    painter: &egui::Painter,
    rect: Rect,
    cell: Option<&crate::diff::SideCell>,
    is_left: bool,
    font: &FontId,
    gutter_font: &FontId,
    gutter_w: f32,
) {
    let Some(cell) = cell else {
        painter.rect_filled(rect, 0, theme::DIFF_EMPTY_BG);
        return;
    };
    let (fg, bg) = match cell.kind {
        DiffKind::Del => (theme::DIFF_DEL_FG, Some(theme::DIFF_DEL_BG)),
        DiffKind::Add => (theme::DIFF_ADD_FG, Some(theme::DIFF_ADD_BG)),
        _ => (theme::FG_PRIMARY, None),
    };
    if let Some(bg) = bg {
        painter.rect_filled(rect, 0, bg);
    }
    let number = if is_left { cell.old_no } else { cell.new_no };
    if let Some(n) = number {
        painter.text(
            Pos2::new(rect.left() + 24.0, rect.center().y),
            Align2::RIGHT_CENTER,
            n.to_string(),
            gutter_font.clone(),
            theme::FG_MUTED,
        );
    }
    let text_x = rect.left() + gutter_w + 2.0;
    if !cell.text.is_empty() && text_x < rect.right() - 6.0 {
        let galley = fit_text(
            painter,
            &cell.text,
            font.clone(),
            fg,
            (rect.right() - text_x - 6.0).max(10.0),
        );
        painter.galley(
            Pos2::new(text_x, rect.center().y - galley.size().y * 0.5),
            galley,
            fg,
        );
    }
}

fn paint_side_header(ui: &mut Ui, old_label: &str, new_label: &str) {
    let width = ui.available_width().max(280.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(rect, 0, theme::BG_ROOT);
    let mid = rect.center().x;
    painter.text(
        Pos2::new(rect.left() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        old_label,
        FontId::new(11.0, FontFamily::Proportional),
        theme::FG_MUTED,
    );
    painter.text(
        Pos2::new(mid + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        new_label,
        FontId::new(11.0, FontFamily::Proportional),
        theme::FG_MUTED,
    );
    painter.line_segment(
        [Pos2::new(mid, rect.top()), Pos2::new(mid, rect.bottom())],
        Stroke::new(1.0, theme::BORDER),
    );
    painter.line_segment(
        [Pos2::new(rect.left(), rect.bottom()), Pos2::new(rect.right(), rect.bottom())],
        Stroke::new(1.0, theme::BORDER_SOFT),
    );
}

fn render_diff_side(
    ui: &mut Ui,
    rows: &[SideRow],
    salt: impl std::hash::Hash + std::fmt::Debug,
) {
    const ROW_H: f32 = 20.0;
    const GUTTER: f32 = 22.0;
    let gutter_w = GUTTER * 2.0 + 4.0;
    paint_side_header(ui, "旧版本", "新版本");
    ScrollArea::vertical()
        .id_salt(("diff_side_scroll", salt))
        .auto_shrink([false, false])
        .show_rows(ui, ROW_H, rows.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let width = ui.available_width().max(280.0);
            let painter = ui.painter().clone();
            let font = FontId::new(12.0, FontFamily::Monospace);
            let gutter_font = FontId::new(10.5, FontFamily::Monospace);
            for index in range {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::hover());
                paint_side_row(&painter, rect, &rows[index], &font, &gutter_font, gutter_w);
            }
        });
}

fn render_diff(
    ui: &mut Ui,
    lines: &[DiffLine],
    salt: impl std::hash::Hash + std::fmt::Debug,
) {
    const ROW_H: f32 = 18.0;
    const GUTTER: f32 = 22.0;
    let gutter_w = GUTTER * 2.0 + 4.0;
    ScrollArea::vertical()
        .id_salt(("diff_scroll", salt))
        .auto_shrink([false, false])
        .show_rows(ui, ROW_H, lines.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let width = ui.available_width().max(240.0);
            let painter = ui.painter().clone();
            let font = FontId::new(12.0, FontFamily::Monospace);
            let gutter_font = FontId::new(10.5, FontFamily::Monospace);
            for index in range {
                let line = &lines[index];
                let (rect, _) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::hover());
                paint_diff_line(&painter, rect, line, &font, &gutter_font, gutter_w);
            }
        });
}

/// Combined "全部文件" view: every changed file's diff stacked in one virtualised scroll area.
/// Each file starts with a clickable header row (badge, path, stats, staging buttons for the
/// working tree); clicking the header opens the single-file view for that file.
fn render_all_diffs(
    ui: &mut Ui,
    diff: &AllDiff,
    statuses: &[repo::ScmChange],
    uncommitted: bool,
    idle: bool,
    side_by_side: bool,
    acts: &mut Vec<DetailAction>,
) {
    const ROW_H: f32 = 20.0;
    const GUTTER: f32 = 22.0;
    let gutter_w = GUTTER * 2.0 + 4.0;
    let rows = if side_by_side {
        &diff.side_rows
    } else {
        &diff.rows
    };
    if side_by_side {
        paint_side_header(ui, "旧版本", "新版本");
    }
    ScrollArea::vertical()
        .id_salt("all_diff_scroll")
        .auto_shrink([false, false])
        .show_rows(ui, ROW_H, rows.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let width = ui.available_width().max(280.0);
            let painter = ui.painter().clone();
            let font = FontId::new(12.0, FontFamily::Monospace);
            let gutter_font = FontId::new(10.5, FontFamily::Monospace);
            for row_index in range {
                match &rows[row_index] {
                    AllRow::Header(section_index) => {
                        let section = &diff.sections[*section_index];
                        let (rect, response) =
                            ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
                        painter.rect_filled(
                            rect,
                            0,
                            if response.hovered() {
                                theme::BG_HOVER
                            } else {
                                theme::BG_PANEL_ALT
                            },
                        );
                        painter.rect_filled(
                            Rect::from_min_size(rect.left_top(), Vec2::new(rect.width(), 1.0)),
                            0,
                            theme::BORDER,
                        );

                        let (badge_colour, badge_letter) = change_badge(section.change.kind);
                        let badge_rect = Rect::from_min_size(
                            Pos2::new(rect.left() + 8.0, rect.center().y - 8.0),
                            Vec2::new(16.0, 16.0),
                        );
                        painter.rect_filled(
                            badge_rect,
                            CornerRadius::same(3),
                            badge_colour.gamma_multiply(0.25),
                        );
                        let badge_galley = painter.layout_no_wrap(
                            badge_letter.to_string(),
                            FontId::new(10.5, FontFamily::Monospace),
                            badge_colour,
                        );
                        painter.galley(
                            Pos2::new(
                                badge_rect.center().x - badge_galley.size().x * 0.5,
                                badge_rect.center().y - badge_galley.size().y * 0.5,
                            ),
                            badge_galley,
                            badge_colour,
                        );

                        let change = &section.change;
                        let path = repo::display_path(change).to_string();
                        let scm = statuses.get(section.index);
                        let can_stage = uncommitted
                            && scm
                                .map(|c| {
                                    c.untracked
                                        || c.conflicted
                                        || c.unstaged.is_some()
                                        || c.staged.is_none()
                                })
                                .unwrap_or(false);
                        let can_unstage = uncommitted
                            && scm.map(|c| c.staged.is_some()).unwrap_or(false);
                        let mut right = rect.right() - 8.0;
                        let mut btn_rects: Vec<Rect> = Vec::new();
                        if uncommitted {
                            if can_unstage {
                                let btn = Rect::from_min_size(
                                    Pos2::new(right - 42.0, rect.center().y - 8.0),
                                    Vec2::new(42.0, 16.0),
                                );
                                right -= 46.0;
                                btn_rects.push(btn);
                                if paint_mini_button(
                                    ui,
                                    btn,
                                    "取消",
                                    idle,
                                    ui.id().with(("all_unstage", section.index)),
                                    theme::FG_SECONDARY,
                                ) {
                                    acts.push(DetailAction::Unstage(path.clone()));
                                }
                            }
                            if can_stage {
                                let btn = Rect::from_min_size(
                                    Pos2::new(right - 42.0, rect.center().y - 8.0),
                                    Vec2::new(42.0, 16.0),
                                );
                                right -= 46.0;
                                btn_rects.push(btn);
                                if paint_mini_button(
                                    ui,
                                    btn,
                                    "暂存",
                                    idle,
                                    ui.id().with(("all_stage", section.index)),
                                    theme::ACCENT,
                                ) {
                                    acts.push(DetailAction::Stage(path.clone()));
                                }
                            }
                        }
                        let stats_right = right - 4.0;

                        if let (Some(add), Some(del)) = (change.additions, change.deletions) {
                            let stats_font = FontId::new(11.0, FontFamily::Monospace);
                            let mut x = stats_right;
                            let del_galley = painter.layout_no_wrap(
                                format!("-{del}"),
                                stats_font.clone(),
                                theme::DIFF_DEL_FG,
                            );
                            x -= del_galley.size().x;
                            painter.galley(
                                Pos2::new(x, rect.center().y - del_galley.size().y * 0.5),
                                del_galley,
                                theme::DIFF_DEL_FG,
                            );
                            x -= 6.0;
                            let add_galley = painter.layout_no_wrap(
                                format!("+{add}"),
                                stats_font,
                                theme::DIFF_ADD_FG,
                            );
                            x -= add_galley.size().x;
                            painter.galley(
                                Pos2::new(x, rect.center().y - add_galley.size().y * 0.5),
                                add_galley,
                                theme::DIFF_ADD_FG,
                            );
                        }

                        let path_text = if change.kind == 'R' && !change.old_path.is_empty() {
                            format!("{} → {}", change.old_path, change.new_path)
                        } else {
                            path.clone()
                        };
                        let path_x = rect.left() + 30.0;
                        let galley = fit_text(
                            &painter,
                            &path_text,
                            FontId::new(12.0, FontFamily::Proportional),
                            theme::FG_PRIMARY,
                            (stats_right - path_x - 10.0).max(30.0),
                        );
                        painter.galley(
                            Pos2::new(path_x, rect.center().y - galley.size().y * 0.5),
                            galley,
                            theme::FG_PRIMARY,
                        );

                        let response = response.on_hover_text("点击在标签页中打开此文件的差异");
                        if response.clicked() {
                            let on_button = response
                                .interact_pointer_pos()
                                .map(|p| btn_rects.iter().any(|r| r.contains(p)))
                                .unwrap_or(false);
                            if !on_button {
                                acts.push(DetailAction::OpenFile(section.index));
                            }
                        }
                        if let Some(scm) = scm {
                            resp_context_file(&response, acts, scm, &path);
                        }
                    }
                    AllRow::Line { section, line } => {
                        let line_ref = &diff.sections[*section].lines[*line];
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::hover());
                        paint_diff_line(&painter, rect, line_ref, &font, &gutter_font, gutter_w);
                    }
                    AllRow::SideLine { section, row } => {
                        let row_ref = &diff.sections[*section].side[*row];
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::hover());
                        paint_side_row(&painter, rect, row_ref, &font, &gutter_font, gutter_w);
                    }
                    AllRow::Note(section_index) => {
                        let section = &diff.sections[*section_index];
                        let text = section.note.as_deref().unwrap_or("");
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::hover());
                        let galley = fit_text(
                            &painter,
                            text,
                            FontId::new(11.5, FontFamily::Proportional),
                            theme::DIFF_META_FG,
                            (width - 44.0).max(80.0),
                        );
                        painter.galley(
                            Pos2::new(rect.left() + 34.0, rect.center().y - galley.size().y * 0.5),
                            galley,
                            theme::DIFF_META_FG,
                        );
                    }
                    AllRow::Truncated(hidden) => {
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::hover());
                        let painter = ui.painter();
                        painter.rect_filled(rect, 0, theme::BG_ROOT);
                        let text = format!("还有 {hidden} 个文件未展开（差异内容过多，已截断）");
                        let galley = fit_text(
                            &painter.clone(),
                            &text,
                            FontId::new(11.5, FontFamily::Proportional),
                            theme::FG_MUTED,
                            (width - 44.0).max(80.0),
                        );
                        painter.galley(
                            Pos2::new(rect.left() + 34.0, rect.center().y - galley.size().y * 0.5),
                            galley,
                            theme::FG_MUTED,
                        );
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_parser_assigns_line_numbers() {
        let diff = "diff --git a/a.txt b/a.txt\nindex 111..222 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,4 @@\n one\n-two\n+2\n+2b\n three\n";
        let lines = parse_diff(diff);
        let hunk = lines.iter().find(|l| l.kind == DiffKind::Hunk).unwrap();
        assert!(hunk.text.starts_with("@@ -1,3 +1,4 @@"));
        let ctx: Vec<&DiffLine> = lines.iter().filter(|l| l.kind == DiffKind::Context).collect();
        assert_eq!(ctx[0].old_no, Some(1));
        assert_eq!(ctx[0].new_no, Some(1));
        assert_eq!(ctx[1].old_no, Some(3));
        assert_eq!(ctx[1].new_no, Some(4));
        let del: Vec<&DiffLine> = lines.iter().filter(|l| l.kind == DiffKind::Del).collect();
        assert_eq!(del[0].text, "two");
        assert_eq!(del[0].old_no, Some(2));
        let add: Vec<&DiffLine> = lines.iter().filter(|l| l.kind == DiffKind::Add).collect();
        assert_eq!(add[0].new_no, Some(2));
        assert_eq!(add[1].new_no, Some(3));
        assert_eq!(add[1].text, "2b");
    }

    #[test]
    fn diff_parser_handles_empty() {
        assert!(parse_diff("").is_empty());
    }

    fn test_repo(name: &str) -> std::path::PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ggs_test_{name}_{unique}"));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| repo::git(&dir, args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Test User"]);
        git(&["config", "user.email", "test@example.com"]);
        dir
    }

    #[test]
    fn ui_ops_commit_branch_and_reset() {
        let dir = test_repo("ops");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        execute_op(&dir, Op::Stage("a.txt".into())).unwrap();
        execute_op(
            &dir,
            Op::Commit {
                message: "first commit".into(),
                amend: false,
            },
        )
        .unwrap();
        assert!(repo::git(&dir, &["log", "--oneline"]).unwrap().contains("first commit"));

        // Empty commit message is rejected before touching git.
        assert!(execute_op(
            &dir,
            Op::Commit {
                message: "   ".into(),
                amend: false
            }
        )
        .is_err());

        execute_op(
            &dir,
            Op::CreateBranch {
                name: "feature".into(),
                at: "HEAD".into(),
                checkout: true,
            },
        )
        .unwrap();
        assert_eq!(
            repo::git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap().trim(),
            "feature"
        );

        std::fs::write(dir.join("b.txt"), "two\n").unwrap();
        execute_op(&dir, Op::Stage("b.txt".into())).unwrap();
        execute_op(
            &dir,
            Op::Commit {
                message: "second commit".into(),
                amend: false,
            },
        )
        .unwrap();
        execute_op(
            &dir,
            Op::Reset {
                hash: "HEAD~1".into(),
                kind: ResetKind::Soft,
            },
        )
        .unwrap();
        // Soft reset: commit is gone from the branch but b.txt stays staged.
        assert!(!repo::git(&dir, &["log", "--oneline"]).unwrap().contains("second commit"));
        let status = repo::git(&dir, &["status", "--porcelain"]).unwrap();
        assert!(status.contains("A  b.txt"), "status was {status:?}");

        execute_op(&dir, Op::Unstage("b.txt".into())).unwrap();
        let status = repo::git(&dir, &["status", "--porcelain"]).unwrap();
        assert!(status.contains("?? b.txt"), "status was {status:?}");

        execute_op(&dir, Op::CreateTag { name: "v0.1".into(), at: "HEAD".into() }).unwrap();
        assert!(repo::git(&dir, &["tag"]).unwrap().contains("v0.1"));
        execute_op(&dir, Op::DeleteTag("v0.1".into())).unwrap();
        assert!(!repo::git(&dir, &["tag"]).unwrap().contains("v0.1"));

        execute_op(&dir, Op::CheckoutBranch("main".into())).unwrap();
        execute_op(&dir, Op::DeleteBranch("feature".into())).unwrap();
        let branches = repo::git(&dir, &["branch", "--format=%(refname:short)"]).unwrap();
        assert!(!branches.contains("feature"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_ops_stash_roundtrip() {
        let dir = test_repo("stash");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        execute_op(&dir, Op::Stage("a.txt".into())).unwrap();
        execute_op(
            &dir,
            Op::Commit {
                message: "base".into(),
                amend: false,
            },
        )
        .unwrap();
        std::fs::write(dir.join("a.txt"), "changed\n").unwrap();
        std::fs::write(dir.join("new.txt"), "untracked\n").unwrap();
        execute_op(&dir, Op::StashPush).unwrap();
        assert!(repo::git(&dir, &["stash", "list"]).unwrap().contains("stash@{0}"));
        assert!(!dir.join("new.txt").exists());

        execute_op(&dir, Op::StashPop("stash@{0}".into())).unwrap();
        assert!(dir.join("new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap().replace("\r\n", "\n"),
            "changed\n"
        );
        assert!(repo::git(&dir, &["stash", "list"]).unwrap().trim().is_empty());

        execute_op(&dir, Op::StashPush).unwrap();
        let list = repo::git(&dir, &["stash", "list"]).unwrap();
        assert!(list.contains("stash@{0}"));
        execute_op(&dir, Op::StashDrop("stash@{0}".into())).unwrap();
        assert!(repo::git(&dir, &["stash", "list"]).unwrap().trim().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_reads_graph_refs_and_uncommitted_row() {
        let dir = test_repo("session");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        repo::git(&dir, &["checkout", "-q", "-b", "side"]).unwrap();
        std::fs::write(dir.join("side.txt"), "side\n").unwrap();
        repo::git(&dir, &["add", "side.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "side work"]).unwrap();
        repo::git(&dir, &["checkout", "-q", "main"]).unwrap();
        std::fs::write(dir.join("main.txt"), "main\n").unwrap();
        repo::git(&dir, &["add", "main.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "main work"]).unwrap();
        repo::git(&dir, &["merge", "--no-ff", "-q", "-m", "merge side", "side"]).unwrap();
        repo::git(&dir, &["tag", "v1.0"]).unwrap();
        std::fs::write(dir.join("dirty.txt"), "dirty\n").unwrap();

        let session = RepoSession::open(&dir).unwrap();
        assert_eq!(session.branch_head.as_deref(), Some("main"));
        assert!(session.branch_refs.iter().any(|(name, _)| name == "side"));
        assert!(session.tag_refs.iter().any(|(name, _)| name == "v1.0"));
        // 4 real commits + synthetic uncommitted row on top.
        assert_eq!(session.commits.len(), 5);
        assert_eq!(session.commits[0].hash, UNCOMMITTED);
        assert_eq!(session.layout.row_count, 5);
        assert!(session.layout.max_x >= 2, "merge should use at least two lanes");
        // Uncommitted row sits in lane 0 on top of HEAD.
        assert_eq!(session.layout.vertices[0].x, 0);
        assert!(session.commits[1].tags.iter().any(|t| t == "v1.0"));
        assert!(session.commits[1].heads.iter().any(|h| h == "main"));

        let details = session.commit_details(UNCOMMITTED).unwrap();
        assert_eq!(details.file_changes.len(), 1);
        assert_eq!(details.file_changes[0].kind, 'U');
        let diff = session.file_diff(&details, &details.file_changes[0]);
        assert!(diff.contains("+dirty"), "diff was {diff:?}");

        let head = session.head_commit.clone().unwrap();
        let details = session.commit_details(&head).unwrap();
        assert!(details.body.contains("merge side"));
        assert!(details.parents.len() >= 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_diff_combines_all_changed_files() {
        let dir = test_repo("combined");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("b.txt"), "two\n").unwrap();
        repo::git(&dir, &["add", "."]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        std::fs::write(dir.join("a.txt"), "one\nchanged\n").unwrap();
        std::fs::remove_file(dir.join("b.txt")).unwrap();
        std::fs::write(dir.join("c.txt"), "new\n").unwrap();

        let session = RepoSession::open(&dir).unwrap();
        let details = session.commit_details(UNCOMMITTED).unwrap();
        assert_eq!(details.file_changes.len(), 3);
        let diff = build_all_diff(&session, &details);
        assert_eq!(diff.sections.len(), 3);
        let headers = diff
            .rows
            .iter()
            .filter(|row| matches!(row, AllRow::Header(_)))
            .count();
        assert_eq!(headers, 3);
        assert!(diff.sections.iter().any(|s| s
            .lines
            .iter()
            .any(|l| l.kind == DiffKind::Add && l.text.contains("changed"))));
        assert!(diff.sections.iter().any(|s| s.change.kind == 'D'
            && s.lines.iter().any(|l| l.kind == DiffKind::Del)));
        assert!(diff.sections.iter().any(|s| s.change.kind == 'U'
            && s.lines
                .iter()
                .any(|l| l.kind == DiffKind::Add && l.text == "new")));
        assert!(diff
            .rows
            .iter()
            .all(|row| !matches!(row, AllRow::Truncated(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_diff_caps_file_count() {
        let dir = test_repo("cap");
        for i in 0..65 {
            std::fs::write(dir.join(format!("f{i}.txt")), "x\n").unwrap();
        }
        let session = RepoSession::open(&dir).unwrap();
        let details = session.commit_details(UNCOMMITTED).unwrap();
        assert_eq!(details.file_changes.len(), 65);
        let diff = build_all_diff(&session, &details);
        assert_eq!(diff.sections.len(), 60);
        assert!(matches!(diff.rows.last(), Some(AllRow::Truncated(5))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compare_two_commits_produces_tree_diff() {
        let dir = test_repo("compare");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        repo::git(&dir, &["add", "."]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        repo::git(&dir, &["add", "."]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "second"]).unwrap();

        let session = RepoSession::open(&dir).unwrap();
        let log = repo::git(&dir, &["log", "--format=%H"]).unwrap();
        let mut lines = log.lines();
        let second = lines.next().unwrap().to_string();
        let base = lines.next().unwrap().to_string();

        let cmp = session.compare_details(&base, &second).unwrap();
        assert!(cmp.hash.starts_with(repo::COMPARE_PREFIX));
        assert_eq!(repo::compare_parts(&cmp.hash), Some((base.as_str(), second.as_str())));
        assert_eq!(cmp.file_changes.len(), 2);
        let a_change = cmp.file_changes.iter().find(|c| c.new_path == "a.txt").unwrap();
        assert_eq!(a_change.additions, Some(1));
        let diff = session.file_diff(&cmp, a_change);
        assert!(diff.contains("+two"), "diff was {diff:?}");

        let built = build_all_diff(&session, &cmp);
        assert_eq!(built.sections.len(), 2);
        assert!(built
            .side_rows
            .iter()
            .any(|row| matches!(row, AllRow::SideLine { .. })));
        assert_eq!(built.rows.len(), built.side_rows.len());

        // Comparing a commit with itself yields no changes.
        let same = session.compare_details(&second, &second).unwrap();
        assert!(same.file_changes.is_empty());

        // Without a side-by-side cache the single-file path still works.
        let text = session.file_diff(&cmp, &cmp.file_changes[0]);
        assert!(text.contains("diff --git"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rebase_plan_lists_commits_oldest_first() {
        let dir = test_repo("rebaseplan");
        for name in ["one", "two", "three"] {
            std::fs::write(dir.join("a.txt"), format!("{name}\n")).unwrap();
            repo::git(&dir, &["add", "."]).unwrap();
            repo::git(&dir, &["commit", "-q", "-m", name]).unwrap();
        }
        let session = RepoSession::open(&dir).unwrap();
        let log = repo::git(&dir, &["log", "--format=%H"]).unwrap();
        let hashes: Vec<&str> = log.lines().collect();
        let items = session.rebase_plan(hashes[2]).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].subject, "two");
        assert_eq!(items[1].subject, "three");
        assert_eq!(items[0].short, format::short_hash(hashes[1]));
        assert_eq!(items[0].action, RebaseAction::Pick);
        assert!(session.operation.is_none());
        assert!(session.rebase_plan(hashes[0]).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflict_flow_resolves_merge_conflict_and_aborts() {
        let dir = test_repo("conflict");
        std::fs::write(dir.join("a.txt"), "base\n").unwrap();
        repo::git(&dir, &["add", "."]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        repo::git(&dir, &["checkout", "-q", "-b", "side"]).unwrap();
        std::fs::write(dir.join("a.txt"), "side\n").unwrap();
        repo::git(&dir, &["commit", "-q", "-am", "side change"]).unwrap();
        repo::git(&dir, &["checkout", "-q", "main"]).unwrap();
        std::fs::write(dir.join("a.txt"), "main\n").unwrap();
        repo::git(&dir, &["commit", "-q", "-am", "main change"]).unwrap();

        assert!(execute_op(&dir, Op::Merge("side".into())).is_err());
        let session = RepoSession::open(&dir).unwrap();
        assert_eq!(session.operation, Some("merge"));
        let conflicted: Vec<&repo::ScmChange> =
            session.status.iter().filter(|change| change.conflicted).collect();
        assert_eq!(conflicted.len(), 1);
        assert_eq!(conflicted[0].path, "a.txt");

        let text = session.read_conflict_file("a.txt").unwrap();
        assert!(text.contains("<<<<<<<"));
        let segments = conflict::parse(&text);
        assert_eq!(conflict::conflict_count(&segments), 1);
        let hunk = segments
            .iter()
            .find_map(|segment| match segment {
                Segment::Conflict(hunk) => Some(hunk),
                _ => None,
            })
            .unwrap();
        assert_eq!(hunk.ours, vec!["main"]);
        assert_eq!(hunk.theirs, vec!["side"]);

        // Keep both sides, write the file and stage it.
        let resolved = conflict::apply_eol(
            &conflict::render(&segments, &[Choice::Both]),
            conflict::had_crlf(&text),
        );
        assert!(resolved.contains("main") && resolved.contains("side") && !resolved.contains("<<<<<<<"));
        execute_op(
            &dir,
            Op::ResolveFile {
                path: "a.txt".into(),
                content: resolved,
            },
        )
        .unwrap();
        let session = RepoSession::open(&dir).unwrap();
        assert_eq!(session.status.iter().filter(|change| change.conflicted).count(), 0);
        let staged = session.status.iter().find(|change| change.path == "a.txt").unwrap();
        assert!(staged.staged.is_some());
        assert!(!staged.conflicted);
        // The merge is still paused waiting for "continue".
        assert_eq!(session.operation, Some("merge"));

        // Abort restores the pre-merge working tree and clears the operation state.
        execute_op(&dir, Op::AbortOperation("merge")).unwrap();
        let session = RepoSession::open(&dir).unwrap();
        assert_eq!(session.operation, None);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap().replace("\r\n", "\n"),
            "main\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tab_paths(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn new_view_auto_opens_file_tabs_with_summary_active() {
        let paths = tab_paths(&["a.txt", "b.txt", "c.txt"]);
        let mut tabs = Vec::new();
        let mut selected = None;
        sync_detail_tabs(&mut tabs, &mut selected, &paths, false, None);
        assert_eq!(
            tabs.iter().map(|tab| tab.path.as_str()).collect::<Vec<_>>(),
            ["a.txt", "b.txt", "c.txt"]
        );
        // Sublime Merge style: the summary tab (not a file tab) is the page shown first.
        assert_eq!(selected, None);

        // A commit without changes leaves only the summary tab.
        sync_detail_tabs(&mut tabs, &mut selected, &[], false, Some("a.txt"));
        assert!(tabs.is_empty());
        assert_eq!(selected, None);
    }

    #[test]
    fn summary_tab_label_covers_commit_uncommitted_and_compare() {
        assert_eq!(summary_tab_label("0123456789abcdef"), "摘要");
        assert_eq!(summary_tab_label(UNCOMMITTED), "未提交的更改");
        let key = repo::compare_key("aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb");
        assert_eq!(summary_tab_label(&key), "比较 aaaaaaaa → bbbbbbbb");
    }

    #[test]
    fn auto_open_is_bounded_and_later_files_open_on_demand() {
        let paths: Vec<String> = (0..MAX_AUTO_TABS + 12).map(|i| format!("f{i}.txt")).collect();
        let mut tabs = Vec::new();
        let mut selected = None;
        sync_detail_tabs(&mut tabs, &mut selected, &paths, false, None);
        assert_eq!(tabs.len(), MAX_AUTO_TABS);
        assert_eq!(selected, None);

        let extra = MAX_AUTO_TABS + 3;
        open_detail_tab(&mut tabs, &mut selected, &paths, extra);
        assert_eq!(selected, Some(extra));
        assert_eq!(tabs.len(), MAX_AUTO_TABS + 1);
        assert_eq!(tabs.last().unwrap().path, format!("f{extra}.txt"));
        // Opening an already-open file only focuses it.
        open_detail_tab(&mut tabs, &mut selected, &paths, 0);
        assert_eq!(selected, Some(0));
        assert_eq!(tabs.len(), MAX_AUTO_TABS + 1);
    }

    #[test]
    fn same_commit_refresh_keeps_closed_tabs_and_remaps_order() {
        let first = tab_paths(&["a.txt", "b.txt", "c.txt"]);
        let mut tabs = Vec::new();
        let mut selected = None;
        sync_detail_tabs(&mut tabs, &mut selected, &first, false, None);
        // Close b.txt and make c.txt the active page.
        close_detail_tab(&mut tabs, &mut selected, 1);
        selected = Some(2);
        // After a refresh the list is reordered: tabs are re-anchored by path, b.txt stays closed
        // and the active page follows c.txt to its new index.
        let reordered = tab_paths(&["c.txt", "a.txt", "b.txt"]);
        sync_detail_tabs(&mut tabs, &mut selected, &reordered, true, Some("c.txt"));
        assert_eq!(
            tabs.iter().map(|tab| (tab.index, tab.path.as_str())).collect::<Vec<_>>(),
            [(1, "a.txt"), (0, "c.txt")]
        );
        assert_eq!(selected, Some(0));
    }

    #[test]
    fn closing_active_tab_activates_neighbour_then_overview() {
        let paths = tab_paths(&["a.txt", "b.txt", "c.txt"]);
        let mut tabs = Vec::new();
        let mut selected = None;
        sync_detail_tabs(&mut tabs, &mut selected, &paths, false, None);
        selected = Some(1);
        close_detail_tab(&mut tabs, &mut selected, 1);
        // c.txt slides into the closed slot and becomes active.
        assert_eq!(tabs.iter().map(|tab| tab.index).collect::<Vec<_>>(), [0, 2]);
        assert_eq!(selected, Some(2));
        close_detail_tab(&mut tabs, &mut selected, 2);
        assert_eq!(selected, Some(0));
        // Closing a background tab keeps the active page.
        close_detail_tab(&mut tabs, &mut selected, 2);
        assert_eq!(selected, Some(0));
        // Closing the last file tab returns to the summary page.
        close_detail_tab(&mut tabs, &mut selected, 0);
        assert_eq!(selected, None);
        assert!(tabs.is_empty());
    }

    #[test]
    fn close_other_tabs_keeps_only_the_chosen_page() {
        let paths = tab_paths(&["a.txt", "b.txt", "c.txt"]);
        let mut tabs = Vec::new();
        let mut selected = None;
        sync_detail_tabs(&mut tabs, &mut selected, &paths, false, None);
        close_other_detail_tabs(&mut tabs, &mut selected, 2);
        assert_eq!(tabs.len(), 1);
        assert_eq!(selected, Some(2));
    }

    #[test]
    fn pushing_without_remote_requires_remote_and_succeeds_after_adding_one() {
        let dir = test_repo("push_remote");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        execute_op(&dir, Op::Stage("a.txt".into())).unwrap();
        execute_op(
            &dir,
            Op::Commit {
                message: "first".into(),
                amend: false,
            },
        )
        .unwrap();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let bare = std::env::temp_dir().join(format!("ggs_test_bare_{unique}"));
        std::fs::create_dir_all(&bare).unwrap();
        repo::git(&bare, &["init", "-q", "--bare", "-b", "main"]).unwrap();
        // With no remote configured the push is refused with a clear message.
        let error = execute_op(
            &dir,
            Op::Push {
                branch: "main".into(),
                has_upstream: false,
                remote: String::new(),
            },
        )
        .unwrap_err();
        assert!(error.contains("没有配置远程"), "{error}");
        // Adding the remote (what the push prompt does) lets the retry succeed.
        creds::add_remote(&dir, "origin", bare.to_str().unwrap()).unwrap();
        execute_op(
            &dir,
            Op::Push {
                branch: "main".into(),
                has_upstream: false,
                remote: "origin".into(),
            },
        )
        .unwrap();
        assert!(repo::git(&bare, &["rev-parse", "--verify", "refs/heads/main"]).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
    }

    #[test]
    fn configured_remote_without_fetch_is_detected_and_push_hints_are_actionable() {
        let dir = test_repo("push_configured");
        // A remote that was added but never fetched has no refs/remotes/origin/* yet.
        let missing = dir.join("no-such-remote.git");
        creds::add_remote(&dir, "origin", missing.to_str().unwrap()).unwrap();
        let session = RepoSession::open(&dir).unwrap();
        assert_eq!(session.remotes, vec!["origin".to_string()]);
        assert!(session.upstream.is_none());
        // Pushing without upstream uses the configured remote instead of asking to add one.
        let err = execute_op(
            &dir,
            Op::Push {
                branch: "main".into(),
                has_upstream: false,
                remote: session.remotes[0].clone(),
            },
        )
        .unwrap_err();
        assert!(!err.contains("没有配置远程"), "{err}");
        assert!(err.contains("已尝试推送并设置 origin/main"), "{err}");
        // Network failures come with an actionable hint instead of a bare fatal message.
        let reset = "fatal: unable to access 'https://github.com/x/y.git/': Recv failure: Connection was reset";
        assert!(git_error_hint(reset).contains("Git 网络代理"));
        let auth = "fatal: Authentication failed for 'https://github.com/x/y.git/'";
        assert!(git_error_hint(auth).contains("访问令牌"));
        assert!(git_error_hint("fatal: something unrelated").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upstream_candidates_include_fetched_branches_and_local_name() {
        let remote_branches = vec![
            "origin/main".to_string(),
            "origin/release/1.0".to_string(),
            "upstream/main".to_string(),
        ];
        assert_eq!(
            upstream_branch_candidates(&remote_branches, "origin", "feature/x", "main"),
            vec!["feature/x", "main", "release/1.0"]
        );
        // The previously saved remote branch is offered even before it is fetched.
        assert_eq!(
            upstream_branch_candidates(&remote_branches, "origin", "feature/x", "develop"),
            vec!["develop", "feature/x", "main", "release/1.0"]
        );
        assert!(upstream_branch_candidates(&remote_branches, "", "main", "").is_empty());
        assert_eq!(
            default_upstream_branch(&["a".to_string(), "develop".to_string()], "main", "develop"),
            "develop"
        );
        assert_eq!(
            default_upstream_branch(&["a".to_string(), "main".to_string()], "main", "zzz"),
            "main"
        );
        assert_eq!(default_upstream_branch(&["a".to_string()], "main", ""), "a");
        assert_eq!(identity_scope("L", "G", "S"), "本仓库");
        assert_eq!(identity_scope("", "G", "S"), "全局");
        assert_eq!(identity_scope("", "", "S"), "系统");
        assert_eq!(identity_scope("", "", ""), "未设置");
    }

    #[test]
    fn branch_upstream_config_updates_session_tracking_without_touching_global_identity() {
        let dir = test_repo("upstream_session");
        let git = |args: &[&str]| repo::git(&dir, args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&["branch", "feature"]);
        creds::add_remote(&dir, "origin", "https://example.com/owner/repo.git").unwrap();
        let global_name_before = creds::get_identity_scoped(&dir, "user.name", true);
        let global_email_before = creds::get_identity_scoped(&dir, "user.email", true);

        creds::set_branch_upstream(&dir, "main", "origin", "main").unwrap();
        creds::set_branch_upstream(&dir, "feature", "origin", "feature").unwrap();
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/feature", "HEAD"]);

        let session = RepoSession::open(&dir).unwrap();
        assert_eq!(session.upstream.as_deref(), Some("origin/main"));
        let tracks = creds::list_branch_tracking(&dir);
        let feature = tracks.iter().find(|item| item.name == "feature").unwrap();
        assert_eq!(feature.display_upstream(), "origin/feature");

        creds::unset_branch_upstream(&dir, "main").unwrap();
        let session = RepoSession::open(&dir).unwrap();
        assert!(session.upstream.is_none());
        // Repo-level branch tracking and repo-level identity never rewrite global config.
        assert_eq!(creds::get_identity_scoped(&dir, "user.name", true), global_name_before);
        assert_eq!(creds::get_identity_scoped(&dir, "user.email", true), global_email_before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
