//! Git 命令执行历史缓冲，供命令历史面板查询与展示

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// 全局最多保留的命令记录总条数兜底上限
const MAX_RECORDS: usize = 1600;
/// 每个仓库最多保留的操作记录条数
const MAX_ACTIONS_PER_REPO: usize = 300;
/// 每个仓库最多保留的只读查询记录条数，避免差异预取挤掉检出等操作
const MAX_QUERIES_PER_REPO: usize = 120;
/// 单条标准输出或错误输出的最大保留字节数
const MAX_TEXT_BYTES: usize = 160 * 1024;

/// git 命令类别，用于区分用户操作与后台只读查询
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmdKind {
    /// 检出、提交、合并、推送等改变仓库状态的操作
    Action,
    /// diff、status、log 等只读取仓库信息的查询
    Query,
}

/// 一次 git 命令的执行记录
#[derive(Debug)]
pub struct CmdRecord {
    /// 递增记录编号，用于跨帧稳定选中
    pub id: u64,
    /// 命令作用的仓库或工作目录
    pub cwd: Option<PathBuf>,
    /// 供展示的完整命令行文本（以 git 开头）
    pub command_text: String,
    /// 面向用户的简短操作摘要
    pub summary: String,
    /// 命令类别（操作或只读查询）
    pub kind: CmdKind,
    /// 退出是否成功
    pub ok: bool,
    /// 进程退出码，未能启动进程时为 None
    pub code: Option<i32>,
    /// 执行耗时（毫秒）
    pub duration_ms: u64,
    /// 标准输出文本
    pub stdout: String,
    /// 标准错误输出文本
    pub stderr: String,
}

struct CmdLogState {
    next_id: u64,
    items: VecDeque<Arc<CmdRecord>>,
}

impl CmdLogState {
    /// 新建空状态
    ///
    /// # 返回值
    /// 初始状态实例
    fn new() -> Self {
        Self {
            next_id: 1,
            items: VecDeque::new(),
        }
    }

    /// 按各仓库独立的容量上限裁剪记录，不同仓库的记录互不挤占
    fn enforce_limits(&mut self) {
        let mut counts: std::collections::HashMap<(String, bool), usize> =
            std::collections::HashMap::new();
        for item in &self.items {
            let key = (item.repo_key(), item.kind == CmdKind::Query);
            *counts.entry(key).or_insert(0) += 1;
        }
        let mut i = self.items.len();
        while i > 0 {
            i -= 1;
            let is_query = self.items[i].kind == CmdKind::Query;
            let cap = if is_query {
                MAX_QUERIES_PER_REPO
            } else {
                MAX_ACTIONS_PER_REPO
            };
            let key = (self.items[i].repo_key(), is_query);
            if let Some(count) = counts.get_mut(&key) {
                if *count > cap {
                    self.items.remove(i);
                    *count -= 1;
                }
            }
        }
        while self.items.len() > MAX_RECORDS {
            self.items.pop_back();
        }
    }

    /// 移除属于指定仓库的记录，保留其它仓库记录
    ///
    /// # 参数
    /// - `root`：要清除记录的仓库根目录
    fn retain_not_repo(&mut self, root: &Path) {
        self.items.retain(|item| !item.matches_repo(root));
    }
}

static STATE: OnceLock<Mutex<CmdLogState>> = OnceLock::new();

/// 取全局缓冲锁
///
/// # 返回值
/// 互斥锁守卫，锁中毒时恢复内部数据继续使用
fn lock_state() -> std::sync::MutexGuard<'static, CmdLogState> {
    STATE
        .get_or_init(|| Mutex::new(CmdLogState::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// 记录一条 git 命令执行结果
///
/// # 参数
/// - `process_cwd`：子进程工作目录，命令未带 `-C` 时作为目录回退
/// - `raw_args`：传给 git 的原始参数（含内部 `-C` 与 `-c` 参数）
/// - `ok`：命令是否执行成功
/// - `code`：退出码
/// - `duration_ms`：执行耗时毫秒数
/// - `stdout`：标准输出
/// - `stderr`：标准错误输出
#[allow(clippy::too_many_arguments)]
pub fn record(
    process_cwd: Option<&Path>,
    raw_args: &[String],
    ok: bool,
    code: Option<i32>,
    duration_ms: u64,
    stdout: &str,
    stderr: &str,
) {
    let (args, cwd) = clean_args(raw_args, process_cwd);
    let kind = kind_of(&args);
    let mut state = lock_state();
    let id = state.next_id;
    state.next_id += 1;
    let item = Arc::new(CmdRecord {
        id,
        summary: summary_for(&args),
        command_text: format_command(&args),
        kind,
        cwd,
        ok,
        code,
        duration_ms,
        stdout: truncate_text(stdout),
        stderr: truncate_text(stderr),
    });
    state.items.push_front(item);
    state.enforce_limits();
}

/// 清空全部历史命令记录
pub fn clear() {
    lock_state().items.clear();
}

/// 只清空指定仓库目录下的历史命令记录，不影响其它仓库
///
/// # 参数
/// - `root`：仓库根目录
pub fn clear_repo(root: &Path) {
    lock_state().retain_not_repo(root);
}

/// 规范化目录路径用于跨平台一致的仓库归属比较
///
/// # 参数
/// - `path`：目录路径
///
/// # 返回值
/// 统一正斜杠且去掉末尾斜杠的字符串，Windows 下转为小写
fn normalize_dir(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let trimmed = text.trim_end_matches('/');
    #[cfg(windows)]
    {
        trimmed.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_owned()
    }
}

/// 按时间从新到旧取出快照
///
/// # 返回值
/// 记录列表快照，最新执行的排在最前
pub fn snapshot() -> Vec<Arc<CmdRecord>> {
    lock_state().items.iter().cloned().collect()
}

/// 剥离内部 `-C` 与固定 `-c` 包装参数
///
/// # 参数
/// - `raw_args`：原始 git 参数
/// - `process_cwd`：子进程当前目录
///
/// # 返回值
/// 干净的 git 参数与命令作用的目录
fn clean_args(raw_args: &[String], process_cwd: Option<&Path>) -> (Vec<String>, Option<PathBuf>) {
    let mut cleaned = Vec::with_capacity(raw_args.len());
    let mut cwd: Option<PathBuf> = None;
    let mut i = 0;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "-C" if i + 1 < raw_args.len() => {
                if cwd.is_none() {
                    cwd = Some(PathBuf::from(&raw_args[i + 1]));
                }
                i += 2;
            }
            "-c" if i + 1 < raw_args.len()
                && matches!(
                    raw_args[i + 1].as_str(),
                    "core.quotepath=false" | "color.ui=false"
                ) =>
            {
                i += 2;
            }
            _ => {
                cleaned.push(raw_args[i].clone());
                i += 1;
            }
        }
    }
    (cleaned, cwd.or_else(|| process_cwd.map(Path::to_path_buf)))
}

/// 把参数列表格式化为可读的 `git ...` 命令文本
///
/// # 参数
/// - `args`：干净的 git 参数
///
/// # 返回值
/// 带引号保护的命令展示串
fn format_command(args: &[String]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push("git".to_owned());
    for arg in args {
        if arg.is_empty() || arg.contains(char::is_whitespace) || arg.contains('"') {
            let escaped = arg.replace('"', "\\\"");
            parts.push(format!("\"{escaped}\""));
        } else {
            parts.push(arg.clone());
        }
    }
    parts.join(" ")
}

/// 截断超长输出文本，避免单条记录占用过多内存
///
/// # 参数
/// - `text`：原始输出
///
/// # 返回值
/// 保留头部内容的文本，超限时附截断提示
fn truncate_text(text: &str) -> String {
    if text.len() <= MAX_TEXT_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_owned();
    out.push_str("\n…（输出过长，后续内容已省略）\n");
    out
}

/// 根据 git 子命令与参数归纳中文操作摘要
///
/// # 参数
/// - `args`：干净的 git 参数
///
/// # 返回值
/// 列表首行展示的简短摘要
pub fn summary_for(args: &[String]) -> String {
    let sub = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(String::as_str)
        .unwrap_or("");
    let has = |flag: &str| args.iter().any(|a| a == flag);
    match sub {
        "status" => "查看工作区状态".into(),
        "log" | "rev-list" => "读取提交记录".into(),
        "diff" | "diff-index" | "diff-files" => "查看文件差异".into(),
        "show" => "读取提交或对象详情".into(),
        "commit" => if has("--amend") { "修正上次提交" } else { "提交更改" }.into(),
        "checkout" => checkout_summary(args),
        "switch" => "切换分支".into(),
        "branch" => branch_summary(&has),
        "add" => "暂存文件".into(),
        "rm" => "从仓库移除文件".into(),
        "mv" => "移动或重命名文件".into(),
        "fetch" => "获取远程更新".into(),
        "pull" => "拉取远程更新".into(),
        "push" => if has("--delete") { "删除远程分支" } else { "推送提交到远程" }.into(),
        "merge" => "合并分支".into(),
        "rebase" => rebase_summary(&has),
        "cherry-pick" => "拣选提交".into(),
        "revert" => "还原指定提交".into(),
        "reset" => "重置提交或暂存区".into(),
        "stash" => "储藏或恢复工作区更改".into(),
        "tag" => "创建或删除标签".into(),
        "remote" => "查看或修改远程仓库".into(),
        "config" => "读取或设置 git 配置".into(),
        "clone" => "克隆远程仓库".into(),
        "init" => "初始化本地仓库".into(),
        "ls-files" => "列出仓库跟踪文件".into(),
        "ls-tree" => "读取目录文件树".into(),
        "cat-file" => "读取 git 对象内容".into(),
        "rev-parse" => "解析仓库路径或引用".into(),
        "check-ignore" => "检查文件忽略规则".into(),
        "blame" => "查看文件逐行作者".into(),
        "worktree" => "管理工作树".into(),
        other => format!("执行 git {other}").trim_end().to_owned(),
    }
}

/// 归纳 checkout 子命令摘要，尽量带上目标分支或提交
///
/// # 参数
/// - `args`：干净的 git 参数
///
/// # 返回值
/// 操作摘要文本
fn checkout_summary(args: &[String]) -> String {
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let target = checkout_target(args);
    if has("--") {
        return "恢复指定文件的更改".into();
    }
    if has("-b") || has("-B") {
        return match &target {
            Some(name) => format!("新建并检出分支 {name}"),
            None => "新建并切换分支".into(),
        };
    }
    if has("--detach") {
        return match &target {
            Some(hash) => format!("检出提交 {}（分离 HEAD）", short_hash_text(hash)),
            None => "检出提交（分离 HEAD）".into(),
        };
    }
    match &target {
        Some(name) if is_long_hex(name) => format!("检出提交 {}", short_hash_text(name)),
        Some(name) => format!("检出分支 {name}"),
        None => "检出分支或提交".into(),
    }
}

/// 取出 checkout 的目标分支或提交，跳过旗标与创建分支旗标的参数
///
/// # 参数
/// - `args`：干净的 git 参数
///
/// # 返回值
/// 目标名称，恢复文件路径或未指定目标时返回 None
fn checkout_target(args: &[String]) -> Option<String> {
    let pos = args.iter().position(|a| a == "checkout")?;
    let mut i = pos + 1;
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(a, "-b" | "-B" | "--orphan") {
            return args.get(i + 1).cloned();
        }
        if a == "--" {
            return None;
        }
        if !a.starts_with('-') {
            return Some(a.to_string());
        }
        i += 1;
    }
    None
}

/// 判断字符串是否像提交哈希而非短分支名
///
/// # 参数
/// - `text`：待判断文本
///
/// # 返回值
/// 长度不少于 12 且全为十六进制字符时返回 true
fn is_long_hex(text: &str) -> bool {
    text.len() >= 12 && text.chars().all(|c| c.is_ascii_hexdigit())
}

/// 取哈希前 7 位用于摘要展示
///
/// # 参数
/// - `hash`：提交哈希
///
/// # 返回值
/// 前 7 个字符组成的短哈希
fn short_hash_text(hash: &str) -> String {
    hash.chars().take(7).collect()
}

/// 判断一条 git 命令是否为只读查询
///
/// # 参数
/// - `args`：干净的 git 参数
///
/// # 返回值
/// 只读取仓库信息的查询返回 Query，改变分支、提交或暂存区的命令返回 Action
pub fn kind_of(args: &[String]) -> CmdKind {
    let words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| !a.starts_with('-'))
        .collect();
    let Some(&sub) = words.first() else {
        return CmdKind::Query;
    };
    let rest = &words[1..];
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let query = match sub {
        "status" | "log" | "rev-list" | "diff" | "diff-index" | "diff-files"
        | "diff-tree" | "show" | "show-ref" | "rev-parse" | "ls-files" | "ls-tree"
        | "ls-remote" | "cat-file" | "for-each-ref" | "check-ignore" | "check-attr"
        | "blame" | "describe" | "merge-base" | "count-objects" => true,
        "branch" => rest.is_empty() || has("--list"),
        "tag" => rest.is_empty() || has("-l") || has("--list"),
        "stash" => matches!(rest.first(), None | Some(&"list") | Some(&"show")),
        "remote" => rest.is_empty() || rest.first().copied() == Some("get-url"),
        "config" => has("--get") || has("--get-all") || has("--get-regexp") || has("-l") || has("--list") || rest.len() < 2,
        "worktree" => rest.first().copied() == Some("list"),
        _ => false,
    };
    if query { CmdKind::Query } else { CmdKind::Action }
}

/// 归纳 branch 子命令摘要
///
/// # 参数
/// - `has`：参数中是否包含指定旗标的判断函数
///
/// # 返回值
/// 操作摘要文本
fn branch_summary(has: &dyn Fn(&str) -> bool) -> String {
    if has("-d") || has("-D") {
        "删除分支".into()
    } else if has("-m") || has("-M") {
        "重命名分支".into()
    } else if has("-c") || has("-C") {
        "新建分支".into()
    } else {
        "查询分支列表".into()
    }
}

/// 归纳 rebase 子命令摘要
///
/// # 参数
/// - `has`：参数中是否包含指定旗标的判断函数
///
/// # 返回值
/// 操作摘要文本
fn rebase_summary(has: &dyn Fn(&str) -> bool) -> String {
    if has("--continue") {
        "继续变基".into()
    } else if has("--abort") {
        "中止变基".into()
    } else {
        "变基到目标分支".into()
    }
}

impl CmdRecord {
    /// 取记录所属目录的规范化键
    ///
    /// # 返回值
    /// 规范化目录字符串，未记录目录时为空串
    fn repo_key(&self) -> String {
        self.cwd.as_deref().map(normalize_dir).unwrap_or_default()
    }

    /// 判断记录是否属于指定仓库
    ///
    /// # 参数
    /// - `root`：仓库根目录
    ///
    /// # 返回值
    /// 执行目录等于仓库根目录或位于其内部子目录时返回 true
    pub fn matches_repo(&self, root: &Path) -> bool {
        let Some(cwd) = &self.cwd else { return false };
        let root_norm = normalize_dir(root);
        let cwd_norm = normalize_dir(cwd);
        cwd_norm == root_norm || cwd_norm.starts_with(&format!("{root_norm}/"))
    }

    /// 判断记录是否匹配当前筛选条件
    ///
    /// # 参数
    /// - `needle`：已转为小写的筛选关键字，空串匹配全部
    /// - `only_failed`：是否只看失败命令，开启时不受隐藏查询限制
    /// - `hide_queries`：是否隐藏 diff、status 等只读查询记录
    ///
    /// # 返回值
    /// 符合筛选条件返回 true
    pub fn matches(&self, needle: &str, only_failed: bool, hide_queries: bool) -> bool {
        if only_failed {
            if self.ok {
                return false;
            }
        } else if hide_queries && self.kind == CmdKind::Query {
            return false;
        }
        if needle.is_empty() {
            return true;
        }
        self.command_text.to_lowercase().contains(needle)
            || self.summary.to_lowercase().contains(needle)
            || self
                .cwd
                .as_ref()
                .map(|p| p.to_string_lossy().to_lowercase().contains(needle))
                .unwrap_or(false)
    }

    /// 供复制与展示的标准输出与错误输出拼接文本
    ///
    /// # 返回值
    /// 合并后的输出文本
    pub fn combined_output(&self) -> String {
        if self.stderr.is_empty() {
            return self.stdout.clone();
        }
        if self.stdout.is_empty() {
            return self.stderr.clone();
        }
        format!("{}\n{}", self.stdout, self.stderr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 内部包装参数被剥离并提取仓库目录
    #[test]
    fn clean_args_strips_internal_flags_and_extracts_repo() {
        let raw: Vec<String> = [
            "-C",
            "/repo/work",
            "-c",
            "core.quotepath=false",
            "-c",
            "color.ui=false",
            "commit",
            "-m",
            "fix bug",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let (cleaned, cwd) = clean_args(&raw, None);
        assert_eq!(cleaned, vec!["commit", "-m", "fix bug"]);
        assert_eq!(cwd.as_deref(), Some(Path::new("/repo/work")));
        assert_eq!(
            format_command(&cleaned),
            "git commit -m \"fix bug\""
        );
    }

    /// 摘要归纳与截断逻辑正确
    #[test]
    fn summary_and_truncate_behave_as_expected() {
        assert_eq!(
            summary_for(&["checkout".into(), "-b".into(), "topic".into()]),
            "新建并检出分支 topic"
        );
        assert_eq!(
            summary_for(&["checkout".into(), "main".into()]),
            "检出分支 main"
        );
        assert_eq!(
            summary_for(&["checkout".into(), "--".into(), "a.txt".into()]),
            "恢复指定文件的更改"
        );
        assert_eq!(
            summary_for(&["status".into(), "--short".into()]),
            "查看工作区状态"
        );
        let long = "汉".repeat(MAX_TEXT_BYTES);
        let cut = truncate_text(&long);
        assert!(cut.ends_with("已省略）\n"));
        assert!(cut.len() <= MAX_TEXT_BYTES + 64);
    }

    /// 新记录排在最前，失败筛选与清空生效
    #[test]
    fn record_orders_newest_first_and_filters_failures() {
        let marker = std::env::temp_dir().join("ggs_cmd_log_order_test_repo");
        clear_repo(&marker);
        let args_ok: Vec<String> = vec!["status".into()];
        let args_bad: Vec<String> = vec!["merge".into(), "nope".into()];
        record(Some(&marker), &args_ok, true, Some(0), 12, "clean\n", "");
        record(Some(&marker), &args_bad, false, Some(1), 30, "", "conflict\n");
        // 其它并行测试写入的全局记录不算入本用例，避免共享缓冲偶发串入
        let all: Vec<_> = snapshot()
            .into_iter()
            .filter(|rec| rec.cwd.as_deref() == Some(marker.as_path()))
            .collect();
        assert_eq!(all.len(), 2);
        assert!(!all[0].ok);
        assert_eq!(all[0].code, Some(1));
        assert!(all[0].matches("", true, true));
        assert!(!all[1].matches("", true, true));
        assert!(all[1].matches("status", false, false));
        assert!(!all[1].matches("", false, true));
        assert!(!all[1].matches("不存在的关键字xyz", false, false));
        assert_eq!(all[0].combined_output(), "conflict\n");
        clear_repo(&marker);
        assert!(snapshot().iter().all(|rec| rec.cwd.as_deref() != Some(marker.as_path())));
    }

    /// 构造指定类别的本地测试记录
    ///
    /// # 参数
    /// - `id`：记录编号
    /// - `kind`：命令类别
    ///
    /// # 返回值
    /// 用于容量裁剪测试的记录实例
    fn make_record(id: u64, kind: CmdKind) -> Arc<CmdRecord> {
        Arc::new(CmdRecord {
            id,
            cwd: None,
            command_text: "git test".into(),
            summary: "测试".into(),
            kind,
            ok: true,
            code: Some(0),
            duration_ms: 1,
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    /// 查询与操作分类覆盖常见子命令
    #[test]
    fn kind_classification_distinguishes_actions_and_queries() {
        for args in [
            vec!["checkout", "main"],
            vec!["commit", "-m", "x"],
            vec!["branch", "feat"],
            vec!["tag", "release-tag"],
            vec!["stash", "push"],
            vec!["push", "origin", "main"],
            vec!["config", "user.name", "Bob"],
        ] {
            let owned: Vec<String> = args.into_iter().map(str::to_owned).collect();
            assert_eq!(kind_of(&owned), CmdKind::Action, "{owned:?} 应为操作");
        }
        for args in [
            vec!["diff", "--stat"],
            vec!["status", "--short"],
            vec!["log"],
            vec!["branch"],
            vec!["branch", "-v"],
            vec!["tag", "-l"],
            vec!["stash", "list"],
            vec!["config", "user.name"],
            vec!["rev-parse", "HEAD"],
        ] {
            let owned: Vec<String> = args.into_iter().map(str::to_owned).collect();
            assert_eq!(kind_of(&owned), CmdKind::Query, "{owned:?} 应为查询");
        }
    }

    /// 大量查询超限时只丢弃查询，不挤掉检出等操作记录
    #[test]
    fn query_quota_never_evicts_action_records() {
        let mut state = CmdLogState::new();
        state.items.push_front(make_record(1, CmdKind::Action));
        for id in 2..=(MAX_QUERIES_PER_REPO as u64 + 60) {
            state.items.push_front(make_record(id, CmdKind::Query));
        }
        state.enforce_limits();
        assert_eq!(state.items.len(), MAX_QUERIES_PER_REPO + 1);
        assert_eq!(state.items.iter().filter(|r| r.kind == CmdKind::Action).count(), 1);
        assert_eq!(state.items.iter().filter(|r| r.kind == CmdKind::Query).count(), MAX_QUERIES_PER_REPO);
    }

    /// 不同仓库的记录互相隔离，按仓库清理与限流不影响其它仓库
    #[test]
    fn per_repo_records_are_isolated() {
        let root_a = PathBuf::from("work").join("repo_a");
        let root_b = PathBuf::from("work").join("repo_b");
        let mut state = CmdLogState::new();
        for (id, cwd) in [
            (1, root_a.clone()),
            (2, root_a.join("subdir")),
            (3, root_b.clone()),
        ] {
            let mut rec = make_record(id, CmdKind::Action);
            let inner = Arc::get_mut(&mut rec).unwrap();
            inner.cwd = Some(cwd);
            state.items.push_front(rec);
        }
        let total = state.items.len();
        state.retain_not_repo(&root_a);
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].id, 3);
        assert!(!state.items[0].matches_repo(&root_a));
        assert!(state.items[0].matches_repo(&root_b));
        assert_eq!(total, 3);

        let mut crowded = CmdLogState::new();
        for id in 0..(MAX_ACTIONS_PER_REPO as u64 + 10) {
            let mut rec = make_record(id, CmdKind::Action);
            Arc::get_mut(&mut rec).unwrap().cwd = Some(root_a.clone());
            crowded.items.push_front(rec);
        }
        crowded.items.push_front({
            let mut rec = make_record(9999, CmdKind::Action);
            Arc::get_mut(&mut rec).unwrap().cwd = Some(root_b.clone());
            rec
        });
        crowded.enforce_limits();
        assert!(crowded.items.iter().any(|r| r.id == 9999));
        assert_eq!(
            crowded.items.iter().filter(|r| r.matches_repo(&root_a)).count(),
            MAX_ACTIONS_PER_REPO
        );
    }
}
