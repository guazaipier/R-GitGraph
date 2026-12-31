//! 应用状态、布局与全部面板：菜单栏、工具栏、带引用列表的侧栏、提交图、提交详情与差异面板
//! 弹窗、提示消息以及后台 git 任务执行器

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, CornerRadius, FontFamily, FontId, Id, Layout, Margin, Pos2, Rect,
    RichText, ScrollArea, Sense, Stroke, Ui, Vec2,
};

use crate::cmd_log;
use crate::command;
use crate::conflict::{self, Choice, Segment};
use crate::creds;
use crate::diff::{self, parse_diff, DiffKind, DiffLine, SideRow, MAX_DIFF_LINES};
use crate::format;
use crate::graph_view::{self, fit_text, GraphAction, ResetKind};
use crate::dock;
use crate::file_tree::{FileTree, TreeRow};
use crate::rebase::{self, RebaseAction, RebaseItem};
use crate::recovery;
use crate::repo::{self, CommitDetails, RepoSession, UNCOMMITTED};
use crate::theme;
use crate::title_bar;

mod cmd_exec;
mod cmd_palette;

/* ============================================================================================
 * Git 操作
 * ========================================================================================== */

/// 在工作线程上执行的一次写入或网络操作
enum Op {
    CheckoutBranch(String),
    CheckoutCommit(String),
    CheckoutRemote { remote_branch: String, local: String },
    CreateBranch { name: String, at: String, checkout: bool },
    /// 新建标签，`message` 非空时创建附注标签（git tag -a）
    CreateTag { name: String, at: String, message: String },
    DeleteBranch(String),
    DeleteTag(String),
    /// 重命名本地分支（git branch -m）
    RenameBranch { old: String, new: String },
    /// 删除远程分支（git push <remote> --delete <branch>）
    DeleteRemoteBranch { remote: String, branch: String },
    /// 合并目标分支或提交，`no_ff` 强制生成合并提交，`squash` 压缩到暂存区
    Merge { target: String, no_ff: bool, squash: bool },
    CherryPick(String),
    Revert(String),
    Reset { hash: String, kind: ResetKind },
    StashPush,
    StashApply(String),
    StashPop(String),
    StashDrop(String),
    Fetch,
    /// 只获取指定远程的分支快照（git fetch <remote> --prune）
    FetchRemote(String),
    /// 拉取当前分支，`rebase` 为真时使用 git pull --rebase
    Pull { rebase: bool },
    /// 只拉取一次指定远程分支而不改上游配置（git pull <remote> <branch>）
    PullFrom { remote: String, branch: String, rebase: bool },
    /// 推送当前分支，`force` 为真时使用 --force-with-lease 覆盖远程分支
    Push {
        branch: String,
        has_upstream: bool,
        remote: String,
        force: bool,
    },
    /// 非交互式 rebase：把当前分支重放到指定提交之后（git rebase <base>）
    Rebase(String),
    Stage(String),
    Unstage(String),
    Discard { path: String, untracked: bool },
    StageAll,
    UnstageAll,
    Commit { message: String, amend: bool },
    /// 交互式 rebase：按从旧到新的顺序把 `items` 重放到 `base` 之上
    InteractiveRebase { base: String, items: Vec<RebaseItem> },
    /// 冲突解决后继续暂停中的合并、rebase、cherry-pick 或 revert
    ContinueOperation(&'static str),
    /// 中止暂停中的合并、rebase、cherry-pick 或 revert
    AbortOperation(&'static str),
    /// 写入冲突文件的解决结果并暂存该文件
    ResolveFile { path: String, content: String },
    /// 重写 HEAD 提交的提交信息（要求工作区干净）
    AmendCommitMessage(String),
}

/// 失败恢复横幅中可重试执行的原操作快照
#[derive(Clone)]
enum RetryableOp {
    Fetch,
    FetchRemote(String),
    Pull { rebase: bool },
    PullFrom { remote: String, branch: String, rebase: bool },
    Push { branch: String, has_upstream: bool, remote: String, force: bool },
    Commit { message: String, amend: bool },
}

impl RetryableOp {
    /// 从后台任务操作提取可安全重试的子集
    ///
    /// # 参数
    /// - `op`：即将执行的后台操作
    ///
    /// # 返回值
    /// 支持重试的返回快照，其余操作返回 None
    fn from_op(op: &Op) -> Option<Self> {
        match op {
            Op::Fetch => Some(Self::Fetch),
            Op::FetchRemote(name) => Some(Self::FetchRemote(name.clone())),
            Op::Pull { rebase } => Some(Self::Pull { rebase: *rebase }),
            Op::PullFrom { remote, branch, rebase } => Some(Self::PullFrom {
                remote: remote.clone(), branch: branch.clone(), rebase: *rebase,
            }),
            Op::Push { branch, has_upstream, remote, force } => Some(Self::Push {
                branch: branch.clone(), has_upstream: *has_upstream,
                remote: remote.clone(), force: *force,
            }),
            Op::Commit { message, amend } => Some(Self::Commit {
                message: message.clone(), amend: *amend,
            }),
            _ => None,
        }
    }

    /// 还原为后台任务可执行的 `Op`
    ///
    /// # 返回值
    /// 与快照参数一致的 `Op`
    fn to_op(&self) -> Op {
        match self {
            Self::Fetch => Op::Fetch,
            Self::FetchRemote(name) => Op::FetchRemote(name.clone()),
            Self::Pull { rebase } => Op::Pull { rebase: *rebase },
            Self::PullFrom { remote, branch, rebase } => Op::PullFrom {
                remote: remote.clone(), branch: branch.clone(), rebase: *rebase,
            },
            Self::Push { branch, has_upstream, remote, force } => Op::Push {
                branch: branch.clone(), has_upstream: *has_upstream,
                remote: remote.clone(), force: *force,
            },
            Self::Commit { message, amend } => Op::Commit {
                message: message.clone(), amend: *amend,
            },
        }
    }

    /// 映射为恢复分类器使用的操作类别
    ///
    /// # 返回值
    /// 用于识别错误场景的 `FailureOp`
    fn failure_op(&self) -> recovery::FailureOp {
        match self {
            Self::Fetch | Self::FetchRemote(_) => recovery::FailureOp::Fetch,
            Self::Pull { .. } | Self::PullFrom { .. } => recovery::FailureOp::Pull,
            Self::Push { .. } => recovery::FailureOp::Push,
            Self::Commit { .. } => recovery::FailureOp::Commit,
        }
    }

    /// 取普通拉取任务的 rebase 模式，非普通拉取返回 None
    ///
    /// # 返回值
    /// 普通拉取的 rebase 标志
    fn pull_rebase(&self) -> Option<bool> {
        match self {
            Self::Pull { rebase } => Some(*rebase),
            _ => None,
        }
    }
}

/// 取当前可执行文件路径，供 git 反向调用时作为编辑器命令
///
/// # 返回值
/// 可执行文件路径，取不到时为 None
fn editor_exe() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

/// 测试中用空环境变量执行单个 git 操作
///
/// # 参数
/// - `root`：仓库根目录
/// - `op`：要执行的操作
///
/// # 返回值
/// 成功为 git 输出，失败为错误信息
#[cfg(test)]
fn execute_op(root: &Path, op: Op) -> Result<String, String> {
    execute_op_env(root, op, &[])
}


/// 统计本地 HEAD 相对上游分支的落后与领先提交数
///
/// # 参数
/// - `root`：仓库根目录
/// - `upstream`：上游分支引用（如 origin/main）
///
/// # 返回值
/// (落后数, 领先数)，上游引用不存在时返回 None
fn upstream_divergence(root: &Path, upstream: &str) -> Option<(usize, usize)> {
    let out = repo::git(
        root,
        &["rev-list", "--left-right", "--count", &format!("{upstream}...HEAD")],
    )
    .ok()?;
    let mut parts = out.split_whitespace();
    let behind = parts.next()?.parse().ok()?;
    let ahead = parts.next()?.parse().ok()?;
    Some((behind, ahead))
}

/// 从远程地址中提取仓库目录名
///
/// # 参数
/// - `url`：HTTPS、SSH 或本地路径形式的仓库地址
///
/// # 返回值
/// 去掉 `.git` 后缀与末尾斜杠后的仓库名，无法提取时为 None
fn repo_name_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches(['/', '\\']);
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let name = trimmed.rsplit(['/', '\\', ':']).next()?.trim();
    if name.is_empty() || name == "." || name == ".." {
        None
    } else {
        Some(name.to_string())
    }
}

/// 按远程地址推导默认克隆目录（用户目录下的仓库名）
///
/// # 参数
/// - `url`：远程仓库地址
///
/// # 返回值
/// 默认目标目录，取不到用户目录或仓库名时为 None
fn default_clone_dir(url: &str) -> Option<PathBuf> {
    let name = repo_name_from_url(url)?;
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(name))
}

/// 校验克隆输入并确定最终目标目录
///
/// # 参数
/// - `url`：用户填写的远程地址
/// - `dir`：用户填写的目标目录，留空时按地址推导
///
/// # 返回值
/// 成功返回规范化后的 (远程地址, 目标目录)，失败返回中文错误
fn prepare_clone_target(url: &str, dir: &str) -> Result<(String, PathBuf), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("请填写远程仓库地址".to_string());
    }
    if !url.contains('/') && !url.contains('\\') && !url.contains(':') {
        return Err("仓库地址应类似 https://host/user/repo.git 或 git@host:user/repo.git".to_string());
    }
    let target = if dir.trim().is_empty() {
        default_clone_dir(url).ok_or_else(|| "无法推导默认目录，请填写克隆到目录".to_string())?
    } else {
        PathBuf::from(dir.trim())
    };
    if target.is_file() {
        return Err(format!("{} 已存在且不是文件夹，请换一个目录", target.display()));
    }
    if target.is_dir() {
        let non_empty = std::fs::read_dir(&target)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        if non_empty {
            return Err(format!("{} 已存在且不为空，请换一个目录", target.display()));
        }
    }
    Ok((url.to_string(), target))
}

/// 在指定目录初始化新的 Git 仓库
///
/// # 参数
/// - `dir`：仓库目录，不存在时自动创建
///
/// # 返回值
/// 成功返回 Ok，目录已被仓库占用或 git init 失败时返回中文错误
fn init_repository(dir: &Path) -> Result<(), String> {
    if dir.exists() {
        if !dir.is_dir() {
            return Err(format!("{} 已存在且不是文件夹", dir.display()));
        }
        if repo::discover_root(dir).is_ok() {
            return Err(format!("{} 已经在某个 Git 仓库里，可直接打开该仓库", dir.display()));
        }
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("无法创建目录：{e}"))?;
    repo::git(dir, &["init"]).map_err(|e| format!("初始化失败：{e}"))?;
    Ok(())
}

/// 校验分支或标签名称是否合法
///
/// # 参数
/// - `name`：待校验的名称
///
/// # 返回值
/// 合法返回 Ok，否则返回中文错误
fn validate_ref_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("名称不能为空".to_string());
    }
    if name.starts_with('-')
        || name.starts_with('.')
        || name.ends_with('/')
        || name.ends_with(".lock")
        || name.ends_with('.')
        || name.contains("..")
        || name.contains("@{")
        || name.chars().any(|c| {
            c.is_whitespace() || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '\x7f')
        })
    {
        return Err(
            "名称不合法：不能以 - 或 . 开头/结尾，不能包含空格或 ~ ^ : ? * [ \\ .. @{".to_string(),
        );
    }
    Ok(())
}

/// 把 `remote/branch` 形式的远程分支引用拆成远程名与分支名
///
/// # 参数
/// - `remote_branch`：远程跟踪分支名，如 `origin/feature/login`
/// - `remotes`：仓库已配置的远程名列表，用于匹配可能包含斜杠的远程名
///
/// # 返回值
/// (远程名, 分支短名)
fn split_remote_branch(remote_branch: &str, remotes: &[String]) -> (String, String) {
    let mut best: Option<&String> = None;
    for remote in remotes {
        let prefix = format!("{remote}/");
        if remote_branch.starts_with(&prefix) && remote_branch.len() > prefix.len() {
            if best.map(|current| remote.len() > current.len()).unwrap_or(true) {
                best = Some(remote);
            }
        }
    }
    if let Some(remote) = best {
        let branch = remote_branch[remote.len() + 1..].to_string();
        (remote.clone(), branch)
    } else if let Some((remote, branch)) = remote_branch.split_once('/') {
        (remote.to_string(), branch.to_string())
    } else {
        (remote_branch.to_string(), String::new())
    }
}

/// 按选定密钥生成 GIT_SSH_COMMAND 环境变量
///
/// # 参数
/// - `key`：SSH 私钥路径，未选择时为 None
///
/// # 返回值
/// 环境变量列表，未选择密钥时为空
fn ssh_envs(key: Option<&str>) -> Vec<(String, String)> {
    key.and_then(|path| creds::ssh_command_for(Some(Path::new(path))))
        .map(|command| vec![("GIT_SSH_COMMAND".to_string(), command)])
        .unwrap_or_default()
}

/// 组装 git pull 命令参数，远程与分支为空时不追加位置参数
///
/// # 参数
/// - `remote`：远程名，仅本次拉取时非空
/// - `branch`：远程分支名，仅本次拉取时非空
/// - `rebase`：是否追加 `--rebase`
///
/// # 返回值
/// 传给 git 的参数序列
fn pull_command_args<'a>(remote: &'a str, branch: &'a str, rebase: bool) -> Vec<&'a str> {
    let mut args = vec!["pull"];
    if rebase {
        args.push("--rebase");
    }
    if !remote.is_empty() {
        args.push(remote);
    }
    if !branch.is_empty() {
        args.push(branch);
    }
    args
}

/// 远程分支检出请求的本地落点分类
#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteCheckoutTarget {
    AlreadyCurrent(String),
    SwitchLocal(String),
    CreateAndTrack { remote_branch: String, local: String },
}

/// 根据远程分支名和现有本地分支判断应切换还是新建本地跟踪分支
///
/// # 参数
/// - `remote_branch`：完整远程分支名（如 `origin/feature/x`）
/// - `remotes`：仓库配置的远程名列表
/// - `local_branches`：现有本地分支名列表
/// - `head`：当前检出的本地分支名
///
/// # 返回值
/// 已在本分支、切换已有本地分支或新建本地跟踪分支之一
fn remote_checkout_target(
    remote_branch: &str,
    remotes: &[String],
    local_branches: &[String],
    head: Option<&str>,
) -> RemoteCheckoutTarget {
    let local = repo::local_name_of_remote(remote_branch, remotes);
    if local_branches.iter().any(|name| name == &local) {
        if head == Some(local.as_str()) {
            return RemoteCheckoutTarget::AlreadyCurrent(local);
        }
        return RemoteCheckoutTarget::SwitchLocal(local);
    }
    RemoteCheckoutTarget::CreateAndTrack {
        remote_branch: remote_branch.to_string(),
        local,
    }
}

/// 读取上游跟踪配置，计算显式推送所用的远程名与 refspec
///
/// # 参数
/// - `root`：仓库根目录
/// - `branch`：要推送的本地分支名
/// - `has_upstream`：当前分支是否已绑定上游
/// - `fallback_remote`：上游配置缺失时使用的候选远程名
///
/// # 返回值
/// 成功返回（远程名, refspec, 是否追加 `-u`），无法确定远程时返回错误
fn push_target_spec(
    root: &Path,
    branch: &str,
    has_upstream: bool,
    fallback_remote: &str,
) -> Result<(String, String, bool), String> {
    if !has_upstream {
        if fallback_remote.is_empty() {
            return Err("这个仓库没有配置远程（remote），无法推送".to_string());
        }
        return Ok((
            fallback_remote.to_string(),
            format!("{branch}:refs/heads/{branch}"),
            true,
        ));
    }
    let up_remote = creds::get_identity(root, &format!("branch.{branch}.remote"));
    let effective_remote = if !up_remote.is_empty() && up_remote != "." {
        up_remote
    } else if !fallback_remote.is_empty() {
        fallback_remote.to_string()
    } else {
        return Err("无法确定上游分支所属的远程仓库，请先在仓库设置的分支跟踪中检查上游配置".to_string());
    };
    let merge_ref = creds::get_identity(root, &format!("branch.{branch}.merge"));
    let target_ref = if merge_ref.starts_with("refs/heads/") {
        merge_ref
    } else {
        format!("refs/heads/{branch}")
    };
    Ok((
        effective_remote,
        format!("{branch}:{target_ref}"),
        false,
    ))
}

/// 组装只推单个目标分支的 `git push` 参数
///
/// # 参数
/// - `remote`：远程名
/// - `refspec`：显式的 `本地源:远程目标` 引用映射
/// - `set_upstream`：是否追加 `-u` 绑定上游
/// - `force`：是否追加 `--force-with-lease`
///
/// # 返回值
/// 传给 git 的参数序列
fn explicit_push_args(remote: &str, refspec: &str, set_upstream: bool, force: bool) -> Vec<String> {
    let mut args = vec!["push".to_string()];
    if force {
        args.push("--force-with-lease".to_string());
    }
    if set_upstream {
        args.push("-u".to_string());
    }
    args.push(remote.to_string());
    args.push(refspec.to_string());
    args
}

/// 检查指定远程分支与当前 HEAD 是否因无共同祖先而需要拦截拉取合并
///
/// # 参数
/// - `root`：仓库根目录
/// - `remote`：远程名
/// - `branch`：远程分支名（不含远程前缀）
///
/// # 返回值
/// 需要拦截时返回给用户看的中文原因，允许拉取或本地尚无跟踪引用时返回 None
fn pull_from_unrelated_block(root: &Path, remote: &str, branch: &str) -> Option<String> {
    if remote.is_empty() || branch.is_empty() {
        return None;
    }
    let ref_name = format!("refs/remotes/{remote}/{branch}");
    let Ok(sha) = repo::git(root, &["rev-parse", "--verify", "--quiet", ref_name.as_str()]) else {
        return None;
    };
    let sha = sha.trim();
    if sha.is_empty() {
        return None;
    }
    if repo::git(root, &["merge-base", "HEAD", sha]).is_ok() {
        return None;
    }
    Some(format!(
        "远程分支 {remote}/{branch} 与当前分支没有共同祖先历史，已取消拉取合并以保护当前分支；如需查看其内容，请先「检出为本地分支」"
    ))
}

/// 在指定环境变量下执行写入或网络操作并返回结果消息
///
/// # 参数
/// - `root`：仓库根目录
/// - `op`：要执行的操作
/// - `envs`：追加给 git 的环境变量
///
/// # 返回值
/// 成功为结果消息，失败为错误信息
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
        Op::CreateTag { name, at, message } => {
            let message = message.trim();
            if message.is_empty() {
                if at.is_empty() {
                    git(root, &["tag", name.as_str()])?;
                } else {
                    git(root, &["tag", name.as_str(), at.as_str()])?;
                }
                Ok(format!("已创建标签 {name}"))
            } else {
                let mut args = vec!["tag", "-a", "-m", message, name.as_str()];
                if !at.is_empty() {
                    args.push(at.as_str());
                }
                git(root, &args)?;
                Ok(format!("已创建附注标签 {name}"))
            }
        }
        Op::DeleteBranch(name) => {
            git(root, &["branch", "-D", name.as_str()])?;
            Ok(format!("已删除分支 {name}"))
        }
        Op::DeleteTag(name) => {
            git(root, &["tag", "-d", name.as_str()])?;
            Ok(format!("已删除标签 {name}"))
        }
        Op::RenameBranch { old, new } => {
            git(root, &["branch", "-m", old.as_str(), new.as_str()])
                .map_err(|e| format!("重命名分支失败：{e}"))?;
            Ok(format!("已把分支 {old} 重命名为 {new}"))
        }
        Op::DeleteRemoteBranch { remote, branch } => {
            git(root, &["push", remote.as_str(), "--delete", branch.as_str()])?;
            Ok(format!("已删除远程分支 {remote}/{branch}"))
        }
        Op::Merge { target, no_ff, squash } => {
            if squash {
                git(root, &["merge", "--squash", target.as_str()])
                    .map_err(|e| format!("压缩合并未能完成：{e}"))?;
                return Ok("已把更改压缩合并到暂存区，请提交这次更改".to_string());
            }
            let mut args = vec!["merge", "--no-edit"];
            if no_ff {
                args.push("--no-ff");
            }
            args.push(target.as_str());
            git(root, &args).map_err(|e| format!("合并未能完成：{e}"))?;
            Ok(if no_ff {
                "合并完成（已生成合并提交）".to_string()
            } else {
                "合并完成".to_string()
            })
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
            git(root, &["fetch", "--all", "--prune"])?;
            Ok("已获取全部远程分支更新".to_string())
        }
        Op::FetchRemote(ref fetch_remote) => {
            git(root, &["fetch", fetch_remote.as_str(), "--prune"])?;
            Ok(format!("已获取远程 {fetch_remote} 的分支更新"))
        }
        Op::Pull { rebase } => {
            let args = pull_command_args("", "", rebase);
            git(root, &args)?;
            Ok(if rebase {
                "拉取并变基完成".to_string()
            } else {
                "拉取完成".to_string()
            })
        }
        Op::PullFrom {
            ref remote,
            ref branch,
            rebase,
        } => {
            if let Some(reason) = pull_from_unrelated_block(root, remote, branch) {
                return Err(reason);
            }
            let args = pull_command_args(remote, branch, rebase);
            git(root, &args)?;
            Ok(format!("已拉取 {remote}/{branch}"))
        }
        Op::Push {
            ref branch,
            has_upstream,
            ref remote,
            force,
        } => {
            let (push_remote, refspec, set_upstream) =
                push_target_spec(root, branch, has_upstream, remote)?;
            let args = explicit_push_args(&push_remote, &refspec, set_upstream, force);
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            if has_upstream {
                git(root, &arg_refs)?;
            } else {
                git(root, &arg_refs).map_err(|e| {
                    format!("已尝试推送并设置 {push_remote}/{branch}（refspec {refspec}）\n{e}")
                })?;
            }
            Ok(if force {
                format!("已强制推送，目标分支 {branch} 的远程分支已更新为本地历史")
            } else {
                format!("推送完成（分支 {branch}）")
            })
        }
        Op::Rebase(base) => {
            // 变基过程不为发布提交打开编辑器；保留现有提交信息
            let keep = editor_exe().map(|exe| rebase::keep_editor_command(&exe));
            let envs: Vec<(&str, &str)> = keep
                .as_deref()
                .map(|cmd| vec![("GIT_EDITOR", cmd)])
                .unwrap_or_default();
            match repo::git_env(root, &["rebase", base.as_str()], &envs) {
                Ok(_) => Ok(format!(
                    "已把当前分支变基到 {}",
                    format::short_hash(&base)
                )),
                Err(error) => {
                    let conflicts = git(root, &["diff", "--name-only", "--diff-filter=U"])
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                    if conflicts
                        || error.contains("CONFLICT")
                        || error.contains("could not apply")
                        || error.contains("Resolve all conflicts")
                    {
                        Err(format!(
                            "rebase 因冲突中断。请解决冲突后点击“继续 rebase”，或选择“中止 rebase”。\n{error}"
                        ))
                    } else {
                        Err(format!("rebase 失败：{error}"))
                    }
                }
            }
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
                    // 保留临时目录：todo 中后面的 reword exec 行可能
                    // 在用户解决冲突并继续后仍会引用其中的提交信息文件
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
            // rebase、合并、cherry-pick、revert 都可能为待处理提交打开提交编辑器
            // `--editor-keep` 会原样接受已准备好的提交信息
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
        Op::AmendCommitMessage(message) => {
            let message = message.trim();
            if message.is_empty() {
                return Err("提交信息不能为空".to_string());
            }
            git(root, &["commit", "--amend", "-m", message])
                .map_err(|e| format!("更改提交信息失败：{e}"))?;
            Ok("已更改提交信息".to_string())
        }
    }
}

/// 把 git 操作目录名转成界面显示标签
///
/// # 参数
/// - `kind`：操作目录名
///
/// # 返回值
/// 显示标签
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
 * 辅助界面状态
 * ========================================================================================== */

struct Job {
    label: String,
    rx: Receiver<Result<String, String>>,
    select_head: bool,
    clear_message: bool,
    /// 克隆完成后要打开的仓库目录
    open_path: Option<PathBuf>,
    /// 后台任务对应的可重试操作快照，不支持重试时为 None
    retry_op: Option<RetryableOp>,
}

/// 仓库设置弹窗顶部展示的失败恢复指导与重试信息
struct CredRecovery {
    kind: recovery::SettingsRecoveryKind,
    tips: Vec<String>,
    retry: RetryableOp,
    retry_label: String,
}

/// 恢复类别对应的仓库设置左侧页签
///
/// # 参数
/// - `kind`：失败恢复类别
///
/// # 返回值
/// 应直接打开的 `CredSection` 页签
fn cred_section_for_recovery(kind: recovery::SettingsRecoveryKind) -> CredSection {
    match kind {
        recovery::SettingsRecoveryKind::Identity => CredSection::Identity,
        recovery::SettingsRecoveryKind::Proxy => CredSection::Proxy,
        recovery::SettingsRecoveryKind::HttpsAuth => CredSection::Https,
        recovery::SettingsRecoveryKind::SshAuth => CredSection::Ssh,
    }
}

/// 后台打开仓库任务的接收端与目标信息
struct OpeningRepo {
    label: String,
    open_path: PathBuf,
    target_key: PathBuf,
    announce: bool,
    rx: Receiver<Result<OpenedRepo, String>>,
}

/// 后台打开仓库完成后交付的数据，初始详情与文件树已预取避免回到 UI 线程再跑 git
struct OpenedRepo {
    session: RepoSession,
    initial_details: Option<CommitDetails>,
    initial_files: Vec<String>,
    announce: bool,
}

/// 规范化路径用于比较同一仓库，失败时退回原路径
///
/// # 参数
/// - `path`：待规范化的路径
///
/// # 返回值
/// 规范化后的路径
fn normalized_path_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 在后台线程完成目录探测、会话加载以及初始详情与文件树读取
///
/// # 参数
/// - `path`：用户选择的仓库路径
/// - `known_dirs`：已解析的根目录与 git 目录，None 时在后台探测
/// - `announce`：加载完成后是否弹出提示
///
/// # 返回值
/// 加载完成的会话与预取的详情、文件树
fn load_repo_for_open(
    path: PathBuf,
    known_dirs: Option<(PathBuf, PathBuf)>,
    announce: bool,
) -> Result<OpenedRepo, String> {
    let (root, git_dir) = match known_dirs {
        Some(dirs) => dirs,
        None => repo::resolve_repo_dirs(&path)?,
    };
    let session = RepoSession::open_root(root, git_dir)?;
    let (initial_details, initial_files) = std::thread::scope(|s| {
        let files = s.spawn(|| repo::list_worktree_files(&session.root).unwrap_or_default());
        let first_hash = session.commits.first().map(|commit| commit.hash.as_str());
        let details = first_hash.and_then(|hash| session.commit_details(hash).ok());
        (details, files.join().unwrap_or_default())
    });
    Ok(OpenedRepo {
        session,
        initial_details,
        initial_files,
        announce,
    })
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
        /// 新建标签时的说明，非空则创建附注标签
        message: String,
        at: String,
        kind: InputKind,
        error: String,
        checkout: bool,
    },
    /// 克隆远程仓库
    Clone {
        url: String,
        dir: String,
        error: String,
    },
    /// 初始化新的本地仓库
    Init {
        dir: String,
        error: String,
    },
    /// 重命名本地分支
    Rename {
        old: String,
        value: String,
        error: String,
    },
    Confirm {
        title: String,
        message: String,
        confirm: String,
        danger: bool,
        op: Op,
        label: String,
    },
    /// 交互式 rebase 计划编辑器：重排、pick、reword、squash、fixup、drop
    Rebase {
        base: String,
        base_subject: String,
        items: Vec<RebaseItem>,
        error: String,
    },
    /// 更改某个提交的完整提交信息
    CommitMessage {
        hash: String,
        short: String,
        message: String,
        error: String,
    },
    /// 编辑缓冲区有未保存修改时确认关闭，from_viewer 区分文件内容标签与更改编辑标签
    CloseEditor { path: String, from_viewer: bool },
}

enum BarAction {
    OpenDialog,
    CloneDialog,
    InitDialog,
    Refresh,
    Checkout(String),
    /// 检出指定远程分支为本地分支，本地已有同名分支时直接切换
    CheckoutRemoteOrSwitch(String),
    Fetch,
    /// 只获取指定远程的分支更新
    FetchRemote(String),
    /// 打开从指定远程分支拉取到当前分支的选择窗口
    PullFromBranchPrompt,
    Pull,
    PullRebase,
    Push,
    ToggleFirstParent,
    ToggleRemotes,
    ToggleTags,
    ToggleDetails,
    ToggleFiles,
    ToggleLightTheme,
    SetLightTheme(bool),
    ToggleCmdLog,
    ResetLayout,
    NewBranchAtHead,
    NewTagAtHead,
    /// 打开关于弹窗
    OpenCredentials,
    /// 打开集中式分支管理窗口
    OpenBranchManager,
    ShowAbout,
    /// 退出整个程序
    Quit,
}

enum SideAction {
    Select(String),
    CheckoutBranch(String),
    CheckoutRemote(String),
    /// 在预填窗口中确认把指定远程分支拉取到当前分支
    PullRemoteIntoCurrent(String),
    PullUpstream,
    PushCurrent,
    UpstreamSettings,
    CompareRemoteWithCurrent(String),
    OpenBranchManager,
    DeleteBranch(String),
    DeleteTag(String),
    DeleteRemoteBranch(String),
    Merge(String),
    MergeNoFf(String),
    MergeSquash(String),
    RenameBranch(String),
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
    /// 显示摘要页（浏览头部与全部改动文件的差异）而不是某个文件标签
    ShowSummary,
    /// 聚焦该序号的改动文件标签，未打开时先打开
    OpenFile(usize),
    CloseTab(usize),
    CloseOtherTabs(usize),
    CloseAllTabs,
    CopyHash,
    ResolveConflict(String),
    /// 打开指定未提交文件的编辑缓冲区
    EditFile(String),
    /// 保存当前激活文件的编辑内容
    SaveEditor,
    /// 关闭当前激活文件的编辑
    CloseEditor,
}

/// 文件树面板产生的界面动作，统一在绘制结束后执行
enum TreeAction {
    /// 切换目录展开状态
    ToggleDir(String),
    /// 展开全部目录
    ExpandAll,
    /// 收起全部目录
    CollapseAll,
    /// 复制相对路径到剪贴板
    CopyPath(String),
    /// 高亮选中文件行
    Select(String),
    /// 在更改详情面板中打开该文件的未提交差异
    ShowDiff(String),
    /// 在文件内容停靠标签页中打开文本内容
    OpenViewer(String),
    /// 用系统默认程序打开
    OpenExternal(String),
    /// 在系统文件管理器中定位
    Reveal(String),
    /// 复用详情面板的暂存、放弃等文件操作
    Detail(DetailAction),
}

/// 文件内容多标签页中的命令
enum ViewerCmd {
    /// 把当前激活文件的编辑内容写回磁盘
    Save,
    /// 切换激活到指定文件标签
    Select(String),
    /// 请求关闭指定文件标签
    Close(String),
    /// 关闭其它干净标签，保留未保存修改的文件
    CloseOthers(String),
    /// 关闭所有干净标签，保留未保存修改的文件
    CloseAll,
    /// 用系统默认程序打开指定文件
    OpenExternal(String),
}

/// 载入交互式冲突解决器的一个冲突文件
struct ConflictFile {
    path: String,
    /// 原文件使用 CRLF 换行
    crlf: bool,
    segments: Vec<Segment>,
    choices: Vec<Choice>,
    /// 读取失败原因（二进制文件、工作区中缺失等）
    load_error: Option<String>,
}

impl ConflictFile {
    /// 从工作区读取一个冲突文件并解析出冲突段
    ///
    /// # 参数
    /// - `session`：当前仓库会话
    /// - `path`：冲突文件路径
    ///
    /// # 返回值
    /// 载入结果，读取失败时记录错误信息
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

    /// 统计当前冲突文件中的冲突段数量
    ///
    /// # 返回值
    /// 冲突段数量
    fn conflicts(&self) -> usize {
        conflict::conflict_count(&self.segments)
    }

    /// 按各段选择渲染解决后的内容并还原原有换行风格
    ///
    /// # 返回值
    /// 解决后的文件文本
    fn resolved_content(&self) -> String {
        let text = conflict::render(&self.segments, &self.choices);
        conflict::apply_eol(&text, self.crlf)
    }
}

/// 交互式冲突解决编辑器的状态
struct ConflictUi {
    selected: usize,
    files: Vec<ConflictFile>,
    abort_armed: bool,
    error: String,
}

/// 仓库设置弹窗左侧导航的页面
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CredSection {
    Identity,
    Remotes,
    Branches,
    Ssh,
    Https,
    Proxy,
}

/// 仓库配置与 SSH 密钥弹窗的状态
struct CredUi {
    section: CredSection,
    /// 本仓库自身配置（`--local`）中的值
    local_name: String,
    local_email: String,
    /// 仓库是否设置了本地身份键，用于控制清除按钮
    local_override: bool,
    /// 当前实际生效的用户名与邮箱（本仓库未设置时回退到全局）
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
    /// 全局 credential.helper，仅作只读参考展示
    helper_global: String,
    helper_input: String,
    proxy_current: String,
    /// 全局网络代理，仅作只读参考展示
    proxy_global: String,
    proxy_input: String,
    remotes: Vec<CredRemoteUi>,
    new_remote_name: String,
    new_remote_url: String,
    /// 本地分支及其可编辑的上游选择
    branches: Vec<CredBranchUi>,
    /// 已抓取的远程跟踪分支短名（如 `origin/main`）
    remote_branches: Vec<String>,
    error: String,
    note: String,
}

/// 凭据弹窗中的一行可编辑远程
struct CredRemoteUi {
    name: String,
    url: String,
    /// git 配置中已知的原始地址，仅当 `url` 变化时才提供保存
    original: String,
    confirm_remove: bool,
}

/// 上游跟踪页中的一行本地分支
struct CredBranchUi {
    name: String,
    is_head: bool,
    has_upstream: bool,
    /// 已保存的上游显示文本（如 `origin/main`），未设置时为空
    upstream: String,
    /// 已保存的 `branch.<name>.remote` 与远程分支，用于判断是否有未保存改动
    original_remote: String,
    original_branch: String,
    /// 当前下拉选择
    selected_remote: String,
    selected_branch: String,
}

/// 仓库尚无远程时推送分支所显示的新建远程提示
struct RemotePrompt {
    name: String,
    url: String,
    branch: String,
    error: String,
}

/// 无上游且存在多个远程时，推送前确认远程与目标分支的弹窗状态
struct PushTargetPrompt {
    /// 待推送的本地分支
    branch: String,
    /// 仓库已配置的全部远程
    remotes: Vec<String>,
    /// 用户选择的远程
    selected_remote: String,
    /// 远程上的目标分支名
    target_branch: String,
    error: String,
}

/// 拉取因本地与上游分叉失败时的重试弹窗状态
struct PullDivergedPrompt {
    /// 当前本地分支
    branch: String,
    /// 当前上游跟踪分支，未设置时为空串
    upstream: String,
}

/// 无上游拉取失败后的拉取方式
#[derive(Clone, Copy, PartialEq, Eq)]
enum UpstreamPullMode {
    /// 先保存上游跟踪配置，再按上游拉取
    BindAndPull,
    /// 只手动指定远程分支拉取一次，不写上游配置
    OnceOnly,
}

/// 拉取缺少上游跟踪分支时弹出的处理窗口状态
struct UpstreamPullPrompt {
    branch: String,
    remotes: Vec<String>,
    selected_remote: String,
    remote_branch: String,
    remote_branches: Vec<String>,
    /// 各远程 HEAD 对应的默认远程分支短名
    remote_heads: Vec<(String, String)>,
    mode: UpstreamPullMode,
    rebase: bool,
    error: String,
}

/// 从指定远程分支拉取到当前分支的选择窗口状态
struct PullFromPrompt {
    /// 当前本地分支名，拉取结果只会进入该分支
    branch: String,
    remotes: Vec<String>,
    selected_remote: String,
    remote_branch: String,
    remote_branches: Vec<String>,
    rebase: bool,
    /// 上次完成无共同祖先检查的目标，避免每帧重复调用 git
    checked_target: (String, String),
    unrelated_reason: Option<String>,
}

/// 拉取指定远程分支窗口中的动作
enum PullFromAction {
    Run,
    FetchOnly,
    AddRemote,
}

/// 分支管理窗口的缓存状态
struct BranchMgrState {
    /// 本地分支及其上游配置快照，仓库重载后刷新
    tracks: Vec<creds::BranchTrack>,
    /// 远程分支筛选的远程名，空字符串表示全部远程
    filter_remote: String,
}

/// 分支管理窗口内用户触发的动作
enum BranchMgrAction {
    FetchAll,
    SwitchLocal(String),
    CheckoutRemoteOrSwitch(String),
    PullUpstream,
    /// 转交给侧栏动作处理的按钮（会关闭分支管理窗口避免弹窗叠放）
    ViaSide(SideAction),
    PullFrom { remote: String, branch: String },
}

/// 无上游拉取处理窗口中触发的动作
#[derive(Clone, Copy, PartialEq, Eq)]
enum UpstreamPromptAction {
    RunPull,
    SaveBindingOnly,
    PushAndBind,
    AddRemote,
}

/// 凭据弹窗的延迟动作，在弹窗关闭后统一应用
enum CredAction {
    SaveLocalIdentity { name: String, email: String },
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


/// 右侧面板中一个已打开的改动文件标签页（Sublime Merge 风格）
#[derive(Clone, Debug)]
struct DetailTab {
    /// 对应 `CommitDetails::file_changes` 的序号
    index: usize,
    /// 文件的 `display_path`，刷新时用作标签身份
    path: String,
}

/// 单个提交自动打开的标签上限
const MAX_AUTO_TABS: usize = 48;

/// 把已打开的标签与新的改动文件列表对齐
///
/// # 参数
/// - `tabs`：标签列表
/// - `selected`：当前激活的标签序号
/// - `paths`：改动文件的显示路径
/// - `same_commit`：是否仍在同一提交
/// - `previous_active`：刷新前的当前标签路径
///
/// # 说明
/// 同一提交刷新时保留用户的打开与激活选择并只按路径重定位，
/// 换提交或比较时自动打开每个改动文件并回到摘要页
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

/// 打开指定序号的改动文件标签并设为当前页
///
/// # 参数
/// - `tabs`：标签列表
/// - `selected`：当前激活的标签序号
/// - `paths`：改动文件的显示路径
/// - `index`：文件序号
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

/// 关闭指定序号的标签，必要时把当前页切到相邻标签或摘要页
///
/// # 参数
/// - `tabs`：标签列表
/// - `selected`：当前激活的标签序号
/// - `index`：要关闭的文件序号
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

/// 只保留指定序号的标签并将其设为当前页
///
/// # 参数
/// - `tabs`：标签列表
/// - `selected`：当前激活的标签序号
/// - `index`：要保留的文件序号
fn close_other_detail_tabs(tabs: &mut Vec<DetailTab>, selected: &mut Option<usize>, index: usize) {
    tabs.retain(|tab| tab.index == index);
    *selected = if tabs.is_empty() { None } else { Some(index) };
}

/// 生成首个固定标签的标题，区分摘要、未提交与比较
///
/// # 参数
/// - `hash`：当前详情键
///
/// # 返回值
/// 标签标题
fn summary_tab_label(hash: &str) -> String {
    if hash == UNCOMMITTED {
        "未提交的更改".to_string()
    } else if let Some((base, target)) = repo::compare_parts(hash) {
        format!("比较 {} → {}", format::short_hash(base), format::short_hash(target))
    } else {
        "摘要".to_string()
    }
}

/// 合并的“全部文件”视图中单个文件的解析差异
struct FileDiffSection {
    /// 对应 `CommitDetails::file_changes` 的序号
    index: usize,
    change: repo::FileChange,
    lines: Vec<DiffLine>,
    /// 该文件并排展示所用的对齐行（修改前 | 修改后）
    side: Vec<SideRow>,
    note: Option<String>,
}

/// 预展开的行列表，让合并视图可以用 `show_rows` 虚拟化
enum AllRow {
    Header(usize),
    Line { section: usize, line: usize },
    /// 并排模式中一条对齐行（修改前 | 修改后）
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
 * 持久化配置（最近仓库）
 * ========================================================================================== */

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Config {
    #[serde(default)]
    recent: Vec<String>,
    #[serde(default = "default_true")]
    show_details: bool,
    /// 是否显示文件树面板
    #[serde(default = "default_true")]
    show_files: bool,
    #[serde(default)]
    side_by_side: bool,
    /// 默认 SSH 私钥路径（仅在仓库未单独指定时作为回退）
    #[serde(default)]
    ssh_key: Option<String>,
    /// 各仓库独立选用的 SSH 私钥路径，键为规范化仓库根路径，空串表示该仓库不使用指定密钥
    #[serde(default)]
    repo_ssh_keys: std::collections::HashMap<String, String>,
    /// 工作区各面板的停靠布局：分割树与标签组
    #[serde(default)]
    dock_layout: Option<dock::DockLayout>,
    /// 是否使用 GitHub 风格浅色主题
    #[serde(default)]
    light_theme: bool,
    /// 是否显示 Git 命令历史面板
    #[serde(default)]
    show_cmd_log: bool,
    /// 上次退出或操作结束时打开的仓库根路径列表
    #[serde(default)]
    open_repos: Vec<String>,
    /// 当前激活的仓库标签根路径
    #[serde(default)]
    active_repo: Option<String>,
}

/// serde 默认值辅助函数
///
/// # 返回值
/// 恒为 true
fn default_true() -> bool {
    true
}

#[cfg(test)]
thread_local! {
    static TEST_CONFIG_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// 定位用户配置文件路径
///
/// # 返回值
/// 配置路径，无法确定时为 None
fn config_path() -> Option<PathBuf> {
    // 单测进程内默认不触碰真实用户配置，需要持久化的测试用线程局部目录隔离
    #[cfg(test)]
    {
        TEST_CONFIG_DIR.with(|slot| slot.borrow().as_ref().map(|dir| dir.join("config.json")))
    }
    #[cfg(not(test))]
    {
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
}

/// 从配置文件读取已保存的配置
///
/// # 返回值
/// 读取并解析成功时返回配置，文件不存在或格式损坏时为 None
fn read_config() -> Option<Config> {
    config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|text| serde_json::from_str::<Config>(&text).ok())
}

/// 把配置写入配置文件，必要时先创建父目录
///
/// # 参数
/// - `config`：待写入的配置
fn write_config(config: &Config) {
    let Some(path) = config_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(config) {
        let _ = std::fs::write(path, text);
    }
}

/// 从命令行参数中提取显式传入的仓库路径，忽略 --cmd 等选项及其取值
///
/// # 参数
/// - `args`：不含程序名的命令行参数列表
///
/// # 返回值
/// 首个非选项的路径参数，未传入时为 None
fn cli_repo_arg(args: &[String]) -> Option<PathBuf> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--cmd" {
            iter.next();
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        if !arg.trim().is_empty() {
            return Some(PathBuf::from(arg));
        }
    }
    None
}

/// 取工作区当前对应的仓库路径，已打开会话用根目录，加载中用请求路径
///
/// # 参数
/// - `ws`：工作区
///
/// # 返回值
/// 仓库路径，纯空白欢迎工作区为 None
fn workspace_tab_root(ws: &Workspace) -> Option<PathBuf> {
    ws.session
        .as_ref()
        .map(|s| s.root.clone())
        .or_else(|| ws.opening.as_ref().map(|o| o.open_path.clone()))
}

/* ============================================================================================
 * 应用主体
 * ========================================================================================== */

/// 单个仓库标签页的界面与会话状态
struct Workspace {
    session: Option<RepoSession>,
    selected: Option<String>,
    /// 被标记为比较基准 A 的提交（右键菜单：设为比较基准 A）
    compare_base: Option<String>,
    /// 当前比较视图：`(基准 A, 目标 B)`
    compare: Option<(String, String)>,
    rows: Vec<usize>,
    filter: String,
    focus_search: bool,
    scroll_to_row: Option<usize>,
    details: Option<CommitDetails>,
    details_key: Option<String>,
    selected_file: Option<usize>,
    diff_cache: Option<(String, Vec<DiffLine>)>,
    /// 由 `diff_cache` 对齐得到的并排行（单文件模式）
    side_cache: Option<(String, Vec<SideRow>)>,
    all_diff_cache: Option<(String, AllDiff)>,
    /// 后台合并差异构建任务的接收端，进行中时不重复起任务
    all_diff_rx: Option<Receiver<(String, AllDiff)>>,
    /// 当前提交或比较已打开的改动文件标签，按标签栏顺序
    tabs: Vec<DetailTab>,
    /// 下一帧需要把当前标签滚动到可见区域
    reveal_tab: bool,
    side_by_side: bool,
    show_details: bool,
    /// 是否显示仓库文件树面板
    show_files: bool,
    /// 是否使用浅色主题
    light_theme: bool,
    /// 搜索框命令候选浮层高亮的索引
    cmd_palette_index: usize,
    /// 用户是否已用方向键选中候选命令，决定 Enter 是否执行命令
    cmd_palette_nav: bool,
    /// 是否显示 Git 命令历史停靠面板
    show_cmd_log: bool,
    /// 下次绘制停靠布局时把命令历史标签切到前台
    cmd_log_reveal: bool,
    /// 命令历史列表的筛选关键字
    cmd_log_filter: String,
    /// 命令历史是否只显示失败命令
    cmd_log_only_failed: bool,
    /// 命令历史是否显示 diff、status 等只读查询命令，默认只显示仓库操作
    cmd_log_show_queries: bool,
    /// 命令历史详情输出区是否优先显示中文说明
    cmd_log_show_zh: bool,
    /// 命令历史当前选中的记录编号
    cmd_log_selected: Option<u64>,
    /// 工作区文件树模型与展开筛选状态
    file_tree: FileTree,
    /// 文件树中当前高亮选中的文件或目录路径
    file_selected: Option<String>,
    /// 从文件树打开的文件内容编辑缓冲列表，可同时保留多个文件的未保存修改
    file_viewers: Vec<FileEditor>,
    /// 文件内容标签栏当前激活的文件路径
    file_viewer_active: Option<String>,
    /// 下次绘制停靠布局时把文件内容标签切为当前标签
    file_viewer_reveal: bool,
    /// 下次绘制文件内容标签栏时把激活标签滚动到可见位置
    file_viewer_scroll: bool,
    /// fetch、pull、push 选用的 SSH 密钥，按当前标签页仓库独立保存
    ssh_key: Option<String>,
    /// 仓库未单独设置时回退的默认 SSH 密钥
    default_ssh_key: Option<String>,
    /// 各仓库独立的 SSH 密钥选择表，键为规范化仓库根路径
    repo_ssh_keys: std::collections::HashMap<String, String>,
    cred_ui: Option<CredUi>,
    cred_recovery: Option<CredRecovery>,
    remote_prompt: Option<RemotePrompt>,
    push_target: Option<PushTargetPrompt>,
    pull_diverged: Option<PullDivergedPrompt>,
    upstream_pull: Option<UpstreamPullPrompt>,
    pull_from: Option<PullFromPrompt>,
    branch_mgr: Option<BranchMgrState>,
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
    /// 未提交文件的编辑缓冲区，按文件路径与右侧文件标签页对应
    editors: Vec<FileEditor>,
    /// 该标签在窗口内的稳定编号，用于隔离滚动位置与输入状态
    ui_key: u64,
    /// 已有仓库时打开另一个仓库的请求，由顶层新建标签处理
    open_request: Option<PendingOpen>,
    /// 正在后台打开的仓库，存在时会话尚未就绪
    opening: Option<OpeningRepo>,
    /// 各面板的共享停靠布局，未初始化时按内容区生成默认值
    dock_layout: Option<dock::DockLayout>,
    /// 正在拖动的面板标签页，松开鼠标时并入目标标签组或拆分为独立组
    dock_drag: Option<dock::TabDrag>,
    /// 面板布局在本帧发生改动，等待鼠标松开后写入配置文件
    layout_dirty: bool,
}

/// 工作区内发起的打开新仓库请求
struct PendingOpen {
    path: PathBuf,
    announce: bool,
}

/// 未提交文件在应用内的文本编辑缓冲区
struct FileEditor {
    /// 相对仓库根目录的文件路径
    path: String,
    /// 最近一次从磁盘读取或保存的文本（LF 换行）
    saved: String,
    /// 当前编辑内容（LF 换行）
    text: String,
    /// 原文件使用 CRLF 换行，保存时按原风格写回
    crlf: bool,
    /// 最近一次保存失败的原因
    error: Option<String>,
    /// 首次进入编辑时是否还需要把焦点移到文本框
    focus_pending: bool,
}

impl FileEditor {
    /// 从工作区读取文本文件并创建编辑缓冲区
    ///
    /// # 参数
    /// - `root`：仓库工作区根目录
    /// - `path`：相对仓库根目录的文件路径
    ///
    /// # 返回值
    /// 编辑缓冲区，文件缺失、二进制或非 UTF-8 时返回中文错误
    fn load(root: &Path, path: &str) -> Result<FileEditor, String> {
        let full = root.join(path);
        let bytes = match std::fs::read(&full) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("{path} 在工作区中不存在（可能已被删除），无法编辑"));
            }
            Err(error) => return Err(format!("读取 {path} 失败：{error}")),
        };
        if repo::is_binary(&bytes) {
            return Err(format!("{path} 是二进制文件，无法以文本方式编辑"));
        }
        let raw = String::from_utf8(bytes)
            .map_err(|_| format!("{path} 不是有效的 UTF-8 文本，无法编辑"))?;
        let crlf = conflict::had_crlf(&raw);
        let text = if crlf { raw.replace("\r\n", "\n") } else { raw };
        Ok(FileEditor {
            path: path.to_string(),
            saved: text.clone(),
            text,
            crlf,
            error: None,
            focus_pending: true,
        })
    }

    /// 是否有尚未保存的修改
    ///
    /// # 返回值
    /// 编辑内容与最近保存内容不一致时返回 true
    fn dirty(&self) -> bool {
        self.text != self.saved
    }

    /// 把编辑内容写回工作区文件
    ///
    /// # 参数
    /// - `root`：仓库工作区根目录
    ///
    /// # 返回值
    /// 成功返回 Ok，写入失败返回中文错误
    fn save(&mut self, root: &Path) -> Result<(), String> {
        let content = conflict::apply_eol(&self.text, self.crlf);
        match std::fs::write(root.join(&self.path), content.as_bytes()) {
            Ok(()) => {
                self.saved = self.text.clone();
                self.error = None;
                Ok(())
            }
            Err(error) => {
                let message = format!("保存 {} 失败：{error}", self.path);
                self.error = Some(message.clone());
                Err(message)
            }
        }
    }
}

/// 应用顶层：管理多个仓库标签页与跨仓库共享的界面偏好
pub struct GitGraphApp {
    /// 按标签栏顺序打开的各个仓库工作区
    workspaces: Vec<Workspace>,
    /// 当前激活的标签序号
    active: usize,
    /// 下一个工作区使用的界面编号
    next_key: u64,
    recent: Vec<String>,
    show_details: bool,
    show_files: bool,
    light_theme: bool,
    show_cmd_log: bool,
    side_by_side: bool,
    ssh_key: Option<String>,
    repo_ssh_keys: std::collections::HashMap<String, String>,
    about: bool,
    /// 各仓库标签共享的面板停靠布局，拖动后同步到全部标签并写入配置文件
    dock_layout: Option<dock::DockLayout>,
    /// 首帧绘制后是否已发送最大化指令（创建窗口时直接最大化会先显示再隐藏而闪烁）
    maximize_sent: bool,
    /// 测试专用：在仓库标签栏绘制后注入一次关闭，模拟同帧关闭标签后的完整帧流程
    #[cfg(test)]
    test_close_tab: Option<usize>,
}

/// 为更改某个非 HEAD 提交的提交信息生成 rebase 计划
///
/// # 参数
/// - `session`：当前仓库会话
/// - `hash`：目标提交哈希
/// - `message`：新的完整提交信息
///
/// # 返回值
/// 成功返回基准提交与重放计划，目标不是当前分支上的普通提交时返回错误原因
fn reword_plan_for(
    session: &RepoSession,
    hash: &str,
    message: &str,
) -> Result<(String, Vec<RebaseItem>), String> {
    let Some(commit) = session.commits.iter().find(|commit| commit.hash == hash) else {
        return Err("找不到该提交，请刷新仓库后重试".to_string());
    };
    if commit.parents.len() != 1 {
        return Err("只能更改普通提交的信息：合并提交与根提交请使用交互式 rebase".to_string());
    }
    let base = commit.parents[0].clone();
    let mut items = session.rebase_plan(&base)?;
    let Some(item) = items.iter_mut().find(|item| item.hash == hash) else {
        return Err("该提交不在当前分支上，暂不支持更改其提交信息".to_string());
    };
    item.action = RebaseAction::Reword;
    item.message = message.to_string();
    rebase::validate(&items)?;
    Ok((base, items))
}

impl Workspace {
    /// 构造一个尚未打开仓库的空工作区
    ///
    /// # 参数
    /// - `ui_key`：该标签的稳定界面编号
    /// - `recent`：最近打开的仓库列表
    /// - `show_details`：是否显示右侧更改详情面板
    /// - `show_files`：是否显示文件树面板
    /// - `side_by_side`：是否默认并排显示差异
    /// - `ssh_key`：网络操作使用的 SSH 密钥
    /// - `dock_layout`：各面板的共享停靠布局
    ///
    /// # 返回值
    /// 空工作区实例
    fn from_shared(
        ui_key: u64,
        recent: Vec<String>,
        show_details: bool,
        show_files: bool,
        side_by_side: bool,
        ssh_key: Option<String>,
        dock_layout: Option<dock::DockLayout>,
    ) -> Self {
        Workspace {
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
            all_diff_rx: None,
            tabs: Vec::new(),
            reveal_tab: false,
            side_by_side,
            show_details,
            show_files,
            light_theme: false,
            cmd_palette_index: 0,
            cmd_palette_nav: false,
            show_cmd_log: false,
            cmd_log_reveal: false,
            cmd_log_filter: String::new(),
            cmd_log_only_failed: false,
            cmd_log_show_queries: false,
            cmd_log_show_zh: true,
            cmd_log_selected: None,
            file_tree: FileTree::default(),
            file_selected: None,
            file_viewers: Vec::new(),
            file_viewer_active: None,
            file_viewer_reveal: false,
            file_viewer_scroll: false,
            default_ssh_key: ssh_key.clone(),
            ssh_key,
            repo_ssh_keys: std::collections::HashMap::new(),
            cred_ui: None,
            cred_recovery: None,
            remote_prompt: None,
            push_target: None,
            pull_diverged: None,
            upstream_pull: None,
            pull_from: None,
            branch_mgr: None,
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
            editors: Vec::new(),
            ui_key,
            open_request: None,
            opening: None,
            dock_layout,
            dock_drag: None,
            layout_dirty: false,
        }
    }

    /* ---------- 状态辅助 ---------- */

    /// 显示一条自动消失的提示消息
    ///
    /// # 参数
    /// - `text`：提示文本
    /// - `error`：是否作为错误提示
    fn set_toast(&mut self, mut text: String, error: bool) {
        if error {
            text = crate::git_msg::summarize_error(&text);
        }
        self.toast = Some(Toast {
            text,
            error,
            at: Instant::now(),
        });
    }

    /// 把最近仓库与界面偏好写入配置文件，保留磁盘上的打开标签列表
    fn save_config(&self) {
        let existing = read_config();
        write_config(&Config {
            recent: self.recent.clone(),
            show_details: self.show_details,
            show_files: self.show_files,
            side_by_side: self.side_by_side,
            ssh_key: self.default_ssh_key.clone(),
            repo_ssh_keys: self.repo_ssh_keys.clone(),
            dock_layout: self.dock_layout.clone(),
            light_theme: self.light_theme,
            show_cmd_log: self.show_cmd_log,
            open_repos: existing.as_ref().map(|c| c.open_repos.clone()).unwrap_or_default(),
            active_repo: existing.and_then(|c| c.active_repo),
        });
    }

    /// 按当前仓库根路径载入该仓库单独保存的 SSH 私钥设置
    ///
    /// # 参数
    /// - `root`：当前标签页的仓库根目录
    fn load_repo_ssh_key(&mut self, root: &Path) {
        let key = repo_config_key(root);
        self.ssh_key = match self.repo_ssh_keys.get(&key) {
            Some(saved) if !saved.trim().is_empty() => Some(saved.clone()),
            Some(_) => None,
            None => self.default_ssh_key.clone(),
        };
    }

    /// 设置当前标签页仓库专用的 SSH 私钥并持久化，不改动其它仓库
    ///
    /// # 参数
    /// - `key`：私钥路径，None 表示该仓库使用默认 ssh 或 ssh-agent
    fn set_repo_ssh_key(&mut self, key: Option<String>) {
        self.ssh_key = key.clone();
        if let Some(session) = &self.session {
            let root_key = repo_config_key(&session.root);
            self.repo_ssh_keys.insert(root_key, key.unwrap_or_default());
        }
        self.save_config();
    }

    /// 把仓库路径记入最近列表并保存配置
    ///
    /// # 参数
    /// - `path`：仓库路径
    fn push_recent(&mut self, path: &str) {
        self.recent.retain(|p| p != path);
        self.recent.insert(0, path.to_string());
        self.recent.truncate(8);
        self.save_config();
    }

    /// 打开选择仓库目录的系统对话框
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn open_repo_dialog(&mut self, ctx: &egui::Context) {
        let picked = rfd::FileDialog::new()
            .set_title("选择 Git 仓库文件夹")
            .pick_folder();
        if let Some(folder) = picked {
            self.open_repo(&folder, ctx, true);
        }
        ctx.request_repaint();
    }

    /// 打开指定仓库并在后台加载会话，界面立即进入加载状态
    ///
    /// # 参数
    /// - `path`：仓库路径
    /// - `ctx`：egui 上下文
    /// - `announce`：是否弹出打开结果提示
    ///
    /// # 说明
    /// 当前工作区已有仓库时只记录打开请求，由顶层另开新标签，避免覆盖当前仓库
    fn open_repo(&mut self, path: &Path, ctx: &egui::Context, announce: bool) {
        if self.session.is_some() {
            self.open_request = Some(PendingOpen {
                path: path.to_path_buf(),
                announce,
            });
            return;
        }
        if self.opening.is_some() {
            self.set_toast("正在打开仓库，请稍候".to_string(), false);
            return;
        }
        self.start_open_repo(path.to_path_buf(), None, ctx, announce);
    }

    /// 启动后台打开仓库线程并设置加载状态
    ///
    /// # 参数
    /// - `path`：仓库路径，用于显示名称与后台目录探测
    /// - `known_dirs`：已解析的根目录与 git 目录
    /// - `ctx`：egui 上下文
    /// - `announce`：是否弹出打开结果提示
    fn start_open_repo(
        &mut self,
        path: PathBuf,
        known_dirs: Option<(PathBuf, PathBuf)>,
        ctx: &egui::Context,
        announce: bool,
    ) {
        let target_key = known_dirs
            .as_ref()
            .map(|(root, _)| normalized_path_key(root))
            .unwrap_or_else(|| normalized_path_key(&path));
        let label = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        let (tx, rx) = channel::<Result<OpenedRepo, String>>();
        let repaint_ctx = ctx.clone();
        let path_for_task = path.clone();
        std::thread::spawn(move || {
            let result = load_repo_for_open(path, known_dirs, announce);
            let _ = tx.send(result);
            repaint_ctx.request_repaint();
        });
        self.opening = Some(OpeningRepo {
            label,
            open_path: path_for_task,
            target_key,
            announce,
            rx,
        });
        ctx.request_repaint();
    }

    /// 轮询后台打开仓库任务，完成后应用会话并预取初始详情与文件树
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    ///
    /// # 返回值
    /// 本次轮询完成了会话安装时为 true
    fn poll_opening(&mut self, ctx: &egui::Context) -> bool {
        let Some(result) = self.opening.as_ref().map(|opening| opening.rx.try_recv()) else {
            return false;
        };
        match result {
            Ok(Ok(opened)) => {
                self.opening = None;
                self.apply_opened_session(opened, ctx);
                ctx.request_repaint();
                true
            }
            Ok(Err(err)) => {
                let announce = self.opening.as_ref().map(|o| o.announce).unwrap_or(false);
                self.opening = None;
                if announce {
                    self.set_toast(format!("无法打开仓库：{err}"), true);
                }
                ctx.request_repaint();
                false
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                let announce = self.opening.as_ref().map(|o| o.announce).unwrap_or(false);
                self.opening = None;
                if announce {
                    self.set_toast("仓库加载意外中断".to_string(), true);
                }
                ctx.request_repaint();
                true
            }
        }
    }

    /// 后台仓库加载完成后重置工作区界面状态并安装预取的详情与文件树
    ///
    /// # 参数
    /// - `opened`：后台加载完成的会话与预取数据
    /// - `ctx`：egui 上下文
    fn apply_opened_session(&mut self, opened: OpenedRepo, ctx: &egui::Context) {
        let name = opened.session.name();
        let root = opened.session.root.clone();
        self.session = Some(opened.session);
        self.load_repo_ssh_key(&root);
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
        self.all_diff_rx = None;
        self.tabs.clear();
        self.reveal_tab = false;
        self.commit_message.clear();
        self.amend = false;
        self.modal = None;
        self.conflict_editor = None;
        self.editors.clear();
        self.file_selected = None;
        self.file_viewers.clear();
        self.file_viewer_active = None;
        self.file_viewer_reveal = false;
        self.file_viewer_scroll = false;
        self.file_tree = FileTree::default();
        self.reload_counter += 1;
        self.rebuild_rows();
        self.selected = self
            .rows
            .first()
            .and_then(|&index| self.session.as_ref()?.commits.get(index))
            .map(|commit| commit.hash.clone());
        if let Some(details) = opened.initial_details {
            let key = format!("{}#{}", details.hash, self.reload_counter);
            self.install_details(Some(details), key, None);
        } else {
            self.refresh_details();
        }
        self.file_tree.set_paths(opened.initial_files);
        self.push_recent(&root.to_string_lossy());
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
            "{name} — Git Graph Studio"
        )));
        if opened.announce {
            self.set_toast(format!("已打开仓库 {name}"), false);
        }
    }

    /// 测试辅助：等待当前工作区的后台打开任务结束
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    #[cfg(test)]
    fn wait_for_open(&mut self, ctx: &egui::Context) {
        for _ in 0..1500 {
            self.poll_opening(ctx);
            if self.opening.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 按搜索过滤重建提交图行列表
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

    /// 按当前选中项加载提交详情或比较结果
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
                    // 两个提交中有一个已不存在（例如 reset 或 rebase 之后）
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

    /// 从当前详情键解析出刷新前的提交哈希
    ///
    /// # 返回值
    /// 旧提交哈希，没有时为 None
    fn previous_details_hash(&self) -> Option<String> {
        self.details.as_ref().map(|details| details.hash.clone())
    }

    /// 安装新加载的详情并对齐右侧标签页
    ///
    /// # 参数
    /// - `details`：新加载的详情
    /// - `key`：新详情键
    /// - `previous_hash`：刷新前的提交哈希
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
        // 不再属于当前改动集且没有未保存修改的编辑缓冲直接丢弃
        self.editors
            .retain(|editor| editor.dirty() || paths.iter().any(|path| path == &editor.path));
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

    /// 重新读取当前仓库状态与提交图
    fn reload_repo(&mut self) {
        let result = match &mut self.session {
            Some(session) => session.reload(),
            None => return,
        };
        if let Err(err) = result {
            self.set_toast(format!("刷新失败：{err}"), true);
        }
        self.sync_after_reload();
    }

    /// 会话数据更新后同步行列表、选中提交与右侧详情，不触发 git 重读
    fn sync_after_reload(&mut self) {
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
        self.refresh_file_tree();
        self.refresh_branch_mgr_tracks();
    }

    /// 分支管理窗口打开时刷新其本地分支上游快照
    fn refresh_branch_mgr_tracks(&mut self) {
        let Some(root) = self.session.as_ref().map(|s| s.root.clone()) else { return };
        if let Some(state) = &mut self.branch_mgr {
            state.tracks = creds::list_branch_tracking(&root);
        }
    }

    /// 从 git 索引与未跟踪列表重新加载文件树路径，自动忽略 .gitignore 排除的目录
    fn refresh_file_tree(&mut self) {
        let Some(root) = self.session.as_ref().map(|session| session.root.clone()) else {
            self.file_tree.set_paths(Vec::new());
            return;
        };
        if let Ok(paths) = repo::list_worktree_files(&root) {
            self.file_tree.set_paths(paths);
        }
    }

    /// 请求再加载一批更早的提交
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

    /// 查找某个提交在行列表中的位置
    ///
    /// # 参数
    /// - `hash`：提交哈希
    ///
    /// # 返回值
    /// 行号，未找到时为 None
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

    /// 选中一个提交并刷新右侧详情与比较状态
    ///
    /// # 参数
    /// - `hash`：提交哈希
    /// - `scroll`：是否滚动到该行
    fn select_commit(&mut self, hash: &str, scroll: bool) {
        // 点击提交会退出比较视图并显示该提交自己的详情
        // 重新选中已显示的提交会保留其标签与当前页
        let same_as_current = self.compare.is_none() && self.selected.as_deref() == Some(hash);
        self.compare = None;
        self.selected = Some(hash.to_string());
        if !same_as_current {
            self.selected_file = None;
        }
        self.details_key = None;
        // 选中提交、分支或未提交行会展开右侧更改详情面板
        // 仍可手动收起把整个窗口留给提交图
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

    /* ---------- 后台任务 ---------- */

    /// 启动后台任务执行写入或网络操作
    ///
    /// # 参数
    /// - `op`：要执行的操作
    /// - `label`：任务提示标签
    /// - `ctx`：egui 上下文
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
                | Op::Rebase(_)
                | Op::ContinueOperation(_)
                | Op::AbortOperation(_)
        );
        let clear_message = matches!(&op, Op::Commit { .. });
        // 网络操作使用选定的 SSH 密钥，并在未配置代理时回退到系统代理
        let network_op = matches!(
            &op,
            Op::Fetch
                | Op::FetchRemote(_)
                | Op::Pull { .. }
                | Op::PullFrom { .. }
                | Op::Push { .. }
                | Op::DeleteRemoteBranch { .. }
        );
        let retry_op = RetryableOp::from_op(&op);
        let op_env = if network_op {
            self.network_envs(&root)
        } else {
            ssh_envs(self.ssh_key.as_deref())
        };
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
            open_path: None,
            retry_op,
        });
    }

    /// 组装网络操作使用的 SSH 密钥与代理环境变量
    ///
    /// # 参数
    /// - `root`：用于读取 git 代理配置的目录
    ///
    /// # 返回值
    /// 环境变量键值列表
    fn network_envs(&self, root: &Path) -> Vec<(String, String)> {
        let mut env = ssh_envs(self.ssh_key.as_deref());
        // git 配置了 http.proxy/https.proxy 时交给 git 处理；
        // 未配置时优先注入 Windows 系统代理，避免从终端启动继承到临时环境变量代理而失败
        let git_proxy = {
            let http = creds::get_identity(root, "http.proxy");
            if http.is_empty() {
                creds::get_identity(root, "https.proxy")
            } else {
                http
            }
        };
        const PROXY_KEYS: [&str; 6] = PROXY_ENV_KEYS;
        if let Some(proxy) =
            recovery::network_proxy_env_override(&git_proxy, creds::windows_system_proxy().as_deref())
        {
            for key in PROXY_KEYS {
                env.push((key.to_string(), proxy.clone()));
            }
        }
        env
    }

    /// 在后台线程克隆远程仓库，完成后在新标签页打开
    ///
    /// # 参数
    /// - `url`：远程仓库地址
    /// - `dir`：本地目标目录
    /// - `ctx`：egui 上下文
    fn start_clone(&mut self, url: String, dir: PathBuf, ctx: &egui::Context) {
        if self.busy.is_some() {
            self.set_toast("有操作正在执行，请稍候再试".to_string(), true);
            return;
        }
        // 克隆尚无仓库目录，用当前目录读取全局 git 代理配置
        let config_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let envs = self.network_envs(&config_root);
        let (tx, rx) = channel::<Result<String, String>>();
        let repaint_ctx = ctx.clone();
        let target = dir.clone();
        let url_for_job = url.clone();
        std::thread::spawn(move || {
            let env_refs: Vec<(&str, &str)> =
                envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let result = repo::git_clone(&url_for_job, &target, &env_refs)
                .map(|_| format!("已克隆 {} 到 {}", url_for_job, target.display()));
            let _ = tx.send(result);
            repaint_ctx.request_repaint();
        });
        self.busy = Some(Job {
            label: "克隆仓库".to_string(),
            rx,
            select_head: false,
            clear_message: false,
            open_path: Some(dir),
            retry_op: None,
        });
    }

    /// 处理后台任务失败：刷新仓库后按场景打开上游弹窗或设置恢复页
    ///
    /// # 参数
    /// - `label`：失败任务的中文标签
    /// - `err`：git 原始英文错误文本
    /// - `retry_op`：失败任务的原始操作快照，不可重试时为 None
    fn handle_job_failure(&mut self, label: &str, err: &str, retry_op: Option<RetryableOp>) {
        // 仍然重新加载：冲突中的合并或 cherry-pick 会留下半完成状态
        self.reload_repo();
        self.sync_conflict_editor_after_reload();
        let pull_rebase = retry_op.as_ref().and_then(RetryableOp::pull_rebase);
        let branch = self
            .session
            .as_ref()
            .and_then(|s| s.branch_head.clone())
            .or_else(|| recovery::tracking_branch_from_error(err));
        if let Some((name, rebase)) = pull_rebase
            .filter(|_| recovery::is_pull_upstream_error(err))
            .and_then(|rebase| branch.map(|name| (name, rebase)))
        {
            self.set_toast(format!("{label}失败：当前分支「{name}」未设置上游跟踪分支"), true);
            self.open_upstream_pull_prompt(name, rebase);
            return;
        }
        if pull_rebase.is_some() && recovery::is_pull_diverged_error(err) {
            let Some(branch) = self.session.as_ref().and_then(|s| s.branch_head.clone()) else {
                self.set_toast(format!("{label}失败：{err}"), true);
                return;
            };
            let upstream = self
                .session
                .as_ref()
                .and_then(|s| s.upstream.clone())
                .unwrap_or_default();
            self.set_toast(format!("{label}失败：本地分支与上游已分叉"), true);
            self.open_pull_diverged_prompt(branch, upstream);
            return;
        }
        if let Some(retry) = retry_op {
            let remote_url = self.remote_url_for_recovery(&retry);
            if let Some(kind) = recovery::classify_settings_recovery(retry.failure_op(), err, &remote_url) {
                self.set_toast(format!("{label}失败：{err}"), true);
                let host = recovery::ssh_host_from_url(&remote_url);
                self.open_credentials_recovery(kind, recovery::settings_recovery_tips(kind), host, retry, label.to_string());
                return;
            }
        }
        self.set_toast(format!("{label}失败：{err}"), true);
    }

    /// 取恢复操作关联的远程地址，用于区分 HTTPS 与 SSH
    ///
    /// # 参数
    /// - `retry`：待重试的操作快照
    ///
    /// # 返回值
    /// 匹配远程的 URL，无远程时为空串
    fn remote_url_for_recovery(&self, retry: &RetryableOp) -> String {
        let Some(session) = self.session.as_ref() else { return String::new() };
        let remotes = creds::list_remotes(&session.root);
        let preferred = match retry {
            RetryableOp::Push { remote, .. } if !remote.is_empty() => remote.as_str(),
            _ => session
                .upstream
                .as_deref()
                .and_then(|up| up.split_once('/'))
                .map(|(name, _)| name)
                .unwrap_or(""),
        };
        remotes
            .iter()
            .find(|(name, _)| name == preferred)
            .or_else(|| remotes.iter().find(|(name, _)| name == "origin"))
            .or_else(|| remotes.first())
            .map(|(_, url)| url.clone())
            .unwrap_or_default()
    }

    /// 把选中提交切到当前 HEAD 并滚动到该行
    ///
    /// 提交图按所有分支的提交时间排序且顶部可能有未提交行，第 0 行不一定是 HEAD，
    /// 检出或改写 HEAD 后必须按哈希选中真正的 HEAD 提交
    fn select_head_commit(&mut self) {
        let head = self.session.as_ref().and_then(|s| s.head_commit.clone());
        if let Some(head) = head {
            self.select_commit(&head, true);
        }
    }

    /// 轮询后台任务并在完成后刷新界面状态
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn poll_job(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.busy else { return };
        match job.rx.try_recv() {
            Ok(result) => {
                let label = job.label.clone();
                let select_head = job.select_head;
                let clear_message = job.clear_message;
                let open_path = job.open_path.clone();
                let retry_op = job.retry_op.clone();
                self.busy = None;
                match result {
                    Ok(message) => {
                        if clear_message {
                            self.commit_message.clear();
                            self.amend = false;
                        }
                        self.set_toast(message, false);
                        if let Some(path) = open_path {
                            // 克隆完成：打开新仓库，已有仓库时由顶层另开标签
                            self.open_repo(&path, ctx, true);
                        } else {
                            self.reload_repo();
                            self.sync_conflict_editor_after_reload();
                            if select_head {
                                self.select_head_commit();
                            }
                        }
                    }
                    Err(err) => self.handle_job_failure(&label, &err, retry_op),
                }
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.busy = None;
            }
        }
    }

    /// 取当前激活改动文件的显示路径
    ///
    /// # 返回值
    /// 文件路径，未选中改动文件时为 None
    fn active_file_path(&self) -> Option<String> {
        let details = self.details.as_ref()?;
        let change = details.file_changes.get(self.selected_file?)?;
        Some(repo::display_path(change).to_string())
    }

    /// 打开指定未提交文件的编辑缓冲区
    ///
    /// # 参数
    /// - `path`：文件在仓库中的显示路径
    fn open_file_editor(&mut self, path: &str) {
        if self.editors.iter().any(|editor| editor.path == path) {
            return;
        }
        let Some(session) = &self.session else { return };
        match FileEditor::load(&session.root, path) {
            Ok(editor) => self.editors.push(editor),
            Err(message) => self.set_toast(message, true),
        }
    }

    /// 保存当前激活文件的编辑内容并刷新仓库状态
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn save_active_editor(&mut self, ctx: &egui::Context) {
        if self.busy.is_some() {
            self.set_toast("有操作正在执行，请稍候再保存".to_string(), true);
            return;
        }
        let Some(path) = self.active_file_path() else { return };
        let Some(index) = self.editors.iter().position(|editor| editor.path == path) else {
            return;
        };
        let Some(root) = self.session.as_ref().map(|session| session.root.clone()) else {
            return;
        };
        match self.editors[index].save(&root) {
            Ok(()) => {
                self.reload_repo();
                self.set_toast(format!("已保存 {path}，差异已刷新"), false);
            }
            Err(message) => self.set_toast(message, true),
        }
        ctx.request_repaint();
    }

    /// 关闭当前激活文件的编辑
    ///
    /// # 说明
    /// 有未保存修改时先弹出确认框，没有修改时直接关闭缓冲
    fn close_active_editor(&mut self) {
        let Some(path) = self.active_file_path() else { return };
        let Some(editor) = self.editors.iter().find(|editor| editor.path == path) else {
            return;
        };
        if editor.dirty() {
            self.modal = Some(Modal::CloseEditor {
                path,
                from_viewer: false,
            });
        } else {
            self.editors.retain(|item| item.path != path);
        }
    }

    /// 按需解析当前选中文件的单文件差异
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

    /// 把单文件差异缓存对齐为并排行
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

    /// 在后台线程构建全部改动文件的合并差异，避免首帧同步跑几十个 git 进程卡住界面
    ///
    /// # 参数
    /// - `ctx`：egui 上下文，完成后唤醒重绘
    fn ensure_all_diff(&mut self, ctx: &egui::Context) {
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
        if self.all_diff_rx.is_some() {
            return;
        }
        let Some(details) = self.details.clone() else { return };
        let Some(session) = self.session.as_ref() else { return };
        let root = session.root.clone();
        let head_commit = session.head_commit.clone();
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        self.all_diff_rx = Some(rx);
        std::thread::spawn(move || {
            let diff = build_all_diff(&root, head_commit.as_deref(), &details);
            let _ = tx.send((key, diff));
            ctx.request_repaint();
        });
    }

    /// 收取后台合并差异构建结果，非阻塞
    fn poll_all_diff(&mut self) {
        let Some(rx) = &self.all_diff_rx else { return };
        match rx.try_recv() {
            Ok((key, diff)) => {
                self.all_diff_cache = Some((key, diff));
                self.all_diff_rx = None;
            }
            Err(TryRecvError::Disconnected) => {
                self.all_diff_rx = None;
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    /* ---------- 动作分发 ---------- */

    /// 应用菜单栏与工具栏动作
    ///
    /// # 参数
    /// - `action`：工具栏动作
    /// - `ctx`：egui 上下文
    /// 显式设置深浅主题并持久化，菜单、命令与开关共用同一入口
    ///
    /// # 参数
    /// - `light`：true 为浅色主题，false 为深色主题
    /// - `ctx`：egui 上下文
    fn set_light_theme(&mut self, light: bool, ctx: &egui::Context) {
        self.light_theme = light;
        theme::apply_theme(ctx, light);
        self.save_config();
        ctx.request_repaint();
    }

    fn apply_bar_action(&mut self, action: BarAction, ctx: &egui::Context) {
        match action {
            BarAction::OpenDialog => self.open_repo_dialog(ctx),
            BarAction::CloneDialog => {
                self.modal = Some(Modal::Clone {
                    url: String::new(),
                    dir: String::new(),
                    error: String::new(),
                });
            }
            BarAction::InitDialog => {
                self.modal = Some(Modal::Init {
                    dir: String::new(),
                    error: String::new(),
                });
            }
            BarAction::Refresh => self.reload_repo(),
            BarAction::Checkout(name) => {
                self.start_op(Op::CheckoutBranch(name), "检出分支", ctx)
            }
            BarAction::CheckoutRemoteOrSwitch(name) => {
                self.checkout_remote_or_switch(&name, ctx);
            }
            BarAction::Fetch => self.start_op(Op::Fetch, "获取全部远程分支", ctx),
            BarAction::FetchRemote(name) => {
                self.start_op(Op::FetchRemote(name.clone()), &format!("获取远程 {name}"), ctx);
            }
            BarAction::PullFromBranchPrompt => self.open_pull_from_prompt(None, false),
            BarAction::OpenBranchManager => self.open_branch_manager(),
            BarAction::Pull => self.start_op(Op::Pull { rebase: false }, "拉取", ctx),
            BarAction::PullRebase => {
                self.start_op(Op::Pull { rebase: true }, "拉取（rebase）", ctx)
            }
            BarAction::Push => {
                let Some(session) = &self.session else { return };
                let Some(branch) = session.branch_head.clone() else {
                    self.set_toast("当前处于分离 HEAD 状态，无法推送；请先切换到一个分支".to_string(), true);
                    return;
                };
                let has_upstream = session.upstream.is_some();
                let upstream = session.upstream.clone();
                let root = session.root.clone();
                let remote = match upstream.as_deref() {
                    Some(upstream) => upstream.split('/').next().unwrap_or("").to_string(),
                    None => session.remotes.first().cloned().unwrap_or_default(),
                };
                if !has_upstream && remote.is_empty() {
                    // 未配置远程：先弹出新建远程提示而不是直接推送失败
                    self.open_remote_prompt(branch);
                    return;
                }
                if !has_upstream && session.remotes.len() > 1 {
                    // 多个远程时让用户确认推送目标，避免静默推到列表第一个远程
                    self.open_push_target_prompt(branch);
                    return;
                }
                if let Some(upstream) = upstream {
                    if let Some((behind, ahead)) = upstream_divergence(&root, &upstream) {
                        if behind > 0 && ahead == 0 {
                            self.set_toast(
                                format!("本地分支落后于 {upstream} {behind} 个提交，请先拉取再推送"),
                                true,
                            );
                            return;
                        }
                        if behind > 0 {
                            self.modal = Some(Modal::Confirm {
                                title: "强制推送".to_string(),
                                message: format!(
                                    "本地 {branch} 与 {upstream} 已分叉（本地领先 {ahead} 个提交、落后 {behind} 个提交）。\n如果分叉来自本地改写提交（更改提交信息或交互式 rebase），可以强制推送用本地历史覆盖远程；如果远程有他人新提交，请先取消并拉取合并。"
                                ),
                                confirm: "强制推送（--force-with-lease）".to_string(),
                                danger: true,
                                op: Op::Push {
                                    branch,
                                    has_upstream,
                                    remote,
                                    force: true,
                                },
                                label: "强制推送".to_string(),
                            });
                            return;
                        }
                    }
                }
                self.start_op(
                    Op::Push {
                        branch,
                        has_upstream,
                        remote,
                        force: false,
                    },
                    "推送",
                    ctx,
                );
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
            BarAction::ToggleFiles => {
                self.show_files = !self.show_files;
                self.save_config();
            }
            BarAction::ToggleLightTheme => {
                self.set_light_theme(!self.light_theme, ctx);
            }
            BarAction::SetLightTheme(light) => {
                self.set_light_theme(light, ctx);
            }
            BarAction::ToggleCmdLog => {
                self.show_cmd_log = !self.show_cmd_log;
                if self.show_cmd_log {
                    self.cmd_log_reveal = true;
                }
                self.save_config();
            }
            BarAction::ResetLayout => {
                self.dock_layout = None;
                self.layout_dirty = false;
                self.save_config();
                ctx.request_repaint();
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
                    message: String::new(),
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
                    hint: "标签名称，例如 release-1.0".to_string(),
                    value: String::new(),
                    message: String::new(),
                    at,
                    kind: InputKind::Tag,
                    error: String::new(),
                    checkout: false,
                });
            }
            BarAction::OpenCredentials => self.open_credentials(),
            BarAction::ShowAbout => self.about = true,
            BarAction::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    /// 应用侧栏动作
    ///
    /// # 参数
    /// - `action`：侧栏动作
    /// - `ctx`：egui 上下文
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
            SideAction::PullRemoteIntoCurrent(full_name) => {
                let remotes = self.session.as_ref().map(|s| s.remotes.clone()).unwrap_or_default();
                let (remote, branch) = split_remote_branch(&full_name, &remotes);
                self.open_pull_from_prompt(Some((remote.as_str(), branch.as_str())), false);
            }
            SideAction::PullUpstream => self.start_op(Op::Pull { rebase: false }, "拉取", ctx),
            SideAction::PushCurrent => self.apply_bar_action(BarAction::Push, ctx),
            SideAction::UpstreamSettings => {
                self.open_credentials();
                if let Some(state) = &mut self.cred_ui {
                    state.section = CredSection::Branches;
                }
            }
            SideAction::OpenBranchManager => self.open_branch_manager(),
            SideAction::CompareRemoteWithCurrent(remote_hash) => {
                if let Some(head) = self.session.as_ref().and_then(|s| s.head_commit.clone()) {
                    self.start_compare(remote_hash, head);
                }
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
            SideAction::DeleteRemoteBranch(remote_branch) => {
                let Some(session) = &self.session else { return };
                let (remote, branch) = split_remote_branch(&remote_branch, &session.remotes);
                if branch.is_empty() {
                    self.set_toast(format!("无法从 {remote_branch} 解析远程分支名"), true);
                    return;
                }
                self.modal = Some(Modal::Confirm {
                    title: "删除远程分支".to_string(),
                    message: format!(
                        "确定删除远程 {remote} 上的分支 {branch} 吗？\n将执行 git push {remote} --delete {branch}，其他协作者拉取后该分支会消失。"
                    ),
                    confirm: "删除远程分支".to_string(),
                    danger: true,
                    op: Op::DeleteRemoteBranch { remote, branch },
                    label: "删除远程分支".to_string(),
                });
            }
            SideAction::Merge(name) => self.open_merge_confirm(name, false, false),
            SideAction::MergeNoFf(name) => self.open_merge_confirm(name, true, false),
            SideAction::MergeSquash(name) => self.open_merge_confirm(name, false, true),
            SideAction::RenameBranch(name) => {
                self.modal = Some(Modal::Rename {
                    value: name.clone(),
                    old: name,
                    error: String::new(),
                });
            }
            SideAction::NewBranchAt(at) => {
                self.modal = Some(Modal::Input {
                    title: "新建分支".to_string(),
                    hint: "分支名称，例如 feature/login".to_string(),
                    value: String::new(),
                    message: String::new(),
                    at,
                    kind: InputKind::Branch,
                    error: String::new(),
                    checkout: true,
                });
            }
            SideAction::NewTagAt(at) => {
                self.modal = Some(Modal::Input {
                    title: "新建标签".to_string(),
                    hint: "标签名称，例如 release-1.0".to_string(),
                    value: String::new(),
                    message: String::new(),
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

    /// 打开把指定分支合并到当前分支的确认弹窗
    ///
    /// # 参数
    /// - `target`：被合并的分支名
    /// - `no_ff`：是否强制生成合并提交（--no-ff）
    /// - `squash`：是否压缩合并到暂存区（--squash）
    fn open_merge_confirm(&mut self, target: String, no_ff: bool, squash: bool) {
        let (title, message) = if squash {
            (
                "压缩合并（--squash）",
                format!(
                    "将把 {target} 的更改压缩合并到暂存区，不会生成合并提交；合并后需要再提交一次。"
                ),
            )
        } else if no_ff {
            (
                "合并分支（--no-ff）",
                format!(
                    "将把 {target} 合并到当前分支，并始终生成一个合并提交（--no-ff）。存在冲突时会中止并提示。"
                ),
            )
        } else {
            (
                "合并分支",
                format!("将把 {target} 合并到当前分支。存在冲突时会中止并提示。"),
            )
        };
        self.modal = Some(Modal::Confirm {
            title: title.to_string(),
            message,
            confirm: "合并".to_string(),
            danger: false,
            op: Op::Merge {
                target,
                no_ff,
                squash,
            },
            label: "合并".to_string(),
        });
    }

    /// 检出远程分支为本地分支并切换，本地已有同名分支时直接切换过去
    ///
    /// # 参数
    /// - `remote_branch`：完整的远程跟踪分支名（如 `origin/main`）
    /// - `ctx`：egui 上下文
    fn checkout_remote_or_switch(&mut self, remote_branch: &str, ctx: &egui::Context) {
        let Some(session) = &self.session else { return };
        match remote_checkout_target(remote_branch, &session.remotes, &session.branches, session.branch_head.as_deref()) {
            RemoteCheckoutTarget::AlreadyCurrent(local) => {
                self.set_toast(format!("当前已在本地分支 {local}"), false);
            }
            RemoteCheckoutTarget::SwitchLocal(local) => {
                self.start_op(Op::CheckoutBranch(local), "切换分支", ctx);
            }
            RemoteCheckoutTarget::CreateAndTrack { remote_branch, local } => {
                self.start_op(Op::CheckoutRemote { remote_branch, local }, "检出远程分支", ctx);
            }
        }
    }

    /// 应用提交图区的上下文动作
    ///
    /// # 参数
    /// - `action`：图动作
    /// - `ctx`：egui 上下文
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
                    message: String::new(),
                    at: hash,
                    kind: InputKind::Branch,
                    error: String::new(),
                    checkout: true,
                });
            }
            GraphAction::NewTagAt(hash) => {
                self.modal = Some(Modal::Input {
                    title: format!("在 {} 新建标签", short_of(&hash)),
                    hint: "标签名称，例如 release-1.0".to_string(),
                    value: String::new(),
                    message: String::new(),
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
                    op: Op::Merge {
                        target: hash,
                        no_ff: false,
                        squash: false,
                    },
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
            GraphAction::EditCommitMessage(hash) => self.open_commit_message_modal(hash),
            GraphAction::InteractiveRebaseFrom(base) => self.open_rebase_modal(base),
            GraphAction::RebaseOnto(base) => {
                let empty = self
                    .session
                    .as_ref()
                    .and_then(|session| session.head_commit.as_ref())
                    .is_none();
                if empty {
                    self.set_toast("当前仓库还没有提交，无法变基".to_string(), true);
                    return;
                }
                let short = short_of(&base);
                self.modal = Some(Modal::Confirm {
                    title: "将当前分支变基到此提交".to_string(),
                    message: format!(
                        "将执行 git rebase 把当前分支的提交重放到提交 {short} 之上，被重放的提交会改写哈希。\n如果当前分支已经包含该提交则不会发生变化。"
                    ),
                    confirm: "变基".to_string(),
                    danger: true,
                    op: Op::Rebase(base),
                    label: "变基".to_string(),
                });
            }
        }
    }

    /// 打开更改提交信息弹窗并载入该提交的完整信息
    ///
    /// # 参数
    /// - `hash`：要修改的提交哈希
    fn open_commit_message_modal(&mut self, hash: String) {
        if self.busy.is_some() {
            self.set_toast("有操作正在执行，请稍候再试".to_string(), true);
            return;
        }
        let outcome = {
            let Some(session) = &self.session else { return };
            if let Some(operation) = session.operation {
                Err(format!(
                    "当前有未完成的{}，请先继续或中止它",
                    operation_label(operation).trim()
                ))
            } else if !session.status.is_empty() {
                Err("工作区有未提交的更改：请先提交或暂存，再更改提交信息".to_string())
            } else if session.head_commit.as_deref() == Some(hash.as_str()) {
                session
                    .commit_message(&hash)
                    .map(|message| message.trim_end().to_string())
                    .map_err(|error| format!("无法读取提交信息：{error}"))
            } else {
                match reword_plan_for(session, &hash, "") {
                    Ok(_) => session
                        .commit_message(&hash)
                        .map(|message| message.trim_end().to_string())
                        .map_err(|error| format!("无法读取提交信息：{error}")),
                    Err(error) => Err(error),
                }
            }
        };
        match outcome {
            Ok(message) => {
                let short = format::short_hash(&hash);
                self.modal = Some(Modal::CommitMessage {
                    hash,
                    short,
                    message,
                    error: String::new(),
                });
            }
            Err(error) => self.set_toast(error, true),
        }
    }

    /// 应用更改提交信息：HEAD 直接 amend，其余提交通过交互式 rebase 重写
    ///
    /// # 参数
    /// - `hash`：目标提交哈希
    /// - `message`：新的完整提交信息
    /// - `ctx`：egui 上下文
    ///
    /// # 返回值
    /// 已启动后台任务时返回 Ok，校验失败返回错误原因
    fn apply_commit_message_edit(
        &mut self,
        hash: &str,
        message: String,
        ctx: &egui::Context,
    ) -> Result<(), String> {
        let message = message.trim().to_string();
        if message.is_empty() {
            return Err("提交信息不能为空".to_string());
        }
        if self.busy.is_some() {
            return Err("有操作正在执行，请稍候再试".to_string());
        }
        let Some(session) = &self.session else {
            return Err("尚未打开仓库".to_string());
        };
        if let Some(operation) = session.operation {
            return Err(format!(
                "当前有未完成的{}，请先继续或中止它",
                operation_label(operation).trim()
            ));
        }
        if !session.status.is_empty() {
            return Err("工作区有未提交的更改：请先提交或暂存，再更改提交信息".to_string());
        }
        if session.head_commit.as_deref() == Some(hash) {
            let op = Op::AmendCommitMessage(message);
            self.start_op(op, "更改提交信息", ctx);
            return Ok(());
        }
        let (base, items) = reword_plan_for(session, hash, &message)?;
        let op = Op::InteractiveRebase { base, items };
        self.start_op(op, "更改提交信息", ctx);
        Ok(())
    }

    /// 打开交互式 rebase 计划弹窗
    ///
    /// # 参数
    /// - `base`：基准提交哈希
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

    /* ---------- 两个提交的比较 ---------- */

    /// 取提交标题行用于显示
    ///
    /// # 参数
    /// - `hash`：提交哈希
    ///
    /// # 返回值
    /// 标题文本，找不到时为空串
    fn commit_subject(&self, hash: &str) -> String {
        self.session
            .as_ref()
            .and_then(|session| session.commits.iter().find(|c| c.hash == hash))
            .map(|commit| commit.message.clone())
            .unwrap_or_default()
    }

    /// 把提交设为比较基准 A
    ///
    /// # 参数
    /// - `hash`：基准提交哈希
    fn set_compare_base(&mut self, hash: String) {
        let short = format::short_hash(&hash);
        self.compare_base = Some(hash.clone());
        // 换基准时保留当前比较视图：只替换 A，B 不变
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

    /// 以当前基准 A 与目标提交 B 进入比较视图
    ///
    /// # 参数
    /// - `target`：目标提交哈希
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

    /// 进入两个提交的比较视图并加载差异
    ///
    /// # 参数
    /// - `base`：基准提交哈希
    /// - `target`：目标提交哈希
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

    /// 退出比较视图并清除比较状态
    fn exit_compare_view(&mut self) {
        self.compare = None;
        self.details_key = None;
        self.diff_cache = None;
        self.side_cache = None;
        self.all_diff_cache = None;
        self.refresh_details();
    }

    /// 交换比较视图的基准与目标
    fn swap_compare(&mut self) {
        let Some((base, target)) = self.compare.clone() else { return };
        self.compare_base = Some(target.clone());
        self.start_compare(target, base);
    }

    /// 清除已标记的比较基准 A
    fn clear_compare_base(&mut self) {
        self.compare_base = None;
        if self.compare.is_some() {
            self.exit_compare_view();
        }
    }

    /* ---------- 冲突解决 ---------- */

    /// 打开冲突解决编辑器并载入冲突文件
    ///
    /// # 参数
    /// - `focus`：需要聚焦的文件路径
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

    /// 重新读取冲突文件列表并保留当前选中项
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

    /// 任务结束后按最新状态打开、刷新或关闭冲突编辑器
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

    /// 在右侧面板顶部显示暂停中操作的提示横幅
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `ctx`：egui 上下文
    fn operation_banner(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let Some(session) = &self.session else { return };
        let Some(op) = session.operation else { return };
        let conflicts = session.status.iter().filter(|change| change.conflicted).count();
        let mut open_editor = false;
        let mut continue_op = false;
        let mut abort_op = false;
        let idle = self.busy.is_none();
        egui::Frame::NONE
            .fill(theme::banner_warn_bg())
            .stroke(Stroke::new(1.0, theme::yellow().gamma_multiply(0.55)))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("{} 进行中", operation_label(op).trim()))
                            .size(12.0)
                            .strong()
                            .color(theme::yellow()),
                    );
                    if conflicts > 0 {
                        ui.label(
                            RichText::new(format!("· 还有 {conflicts} 个冲突文件未解决"))
                                .size(11.5)
                                .color(theme::fg_primary()),
                        );
                        if ui.button("解决冲突…").clicked() {
                            open_editor = true;
                        }
                    } else {
                        ui.label(
                            RichText::new("· 冲突已全部解决，可以继续")
                                .size(11.5)
                                .color(theme::green()),
                        );
                    }
                    if ui
                        .add_enabled(idle, egui::Button::new("继续").small())
                        .clicked()
                    {
                        continue_op = true;
                    }
                    if ui
                        .add_enabled(idle, egui::Button::new("中止").small())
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

    /// 绘制冲突解决弹窗
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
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
                        .color(theme::fg_bright()),
                );
                if let Some(op) = operation {
                    chip_label(
                        ui,
                        &format!("{} 进行中", operation_label(op).trim()),
                        Color32::from_rgba_unmultiplied(0xe0, 0xb4, 0x4a, 40),
                        theme::yellow(),
                        theme::chip_warn_fg(),
                    );
                }
                ui.label(
                    RichText::new(format!("· 仍未解决 {total_conflicted} 个文件"))
                        .size(11.5)
                        .color(theme::fg_muted()),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("关闭").clicked() {
                        close = true;
                    }
                });
            });
            ui.add_space(3.0);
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
                    ui.label(RichText::new(text).size(13.0).color(theme::green()));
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
                                .color(theme::fg_muted()),
                        );
                        ui.add_space(3.0);
                        let entries: Vec<(usize, String, Color32)> = state_holder
                            .files
                            .iter()
                            .enumerate()
                            .map(|(index, file)| {
                                let count = file.conflicts();
                                if file.load_error.is_some() {
                                    (index, file.path.clone(), theme::red())
                                } else if count == 0 {
                                    (index, file.path.clone(), theme::green())
                                } else {
                                    (index, format!("{count} 处冲突  {}", file.path), theme::red())
                                }
                            })
                            .collect();
                        ScrollArea::vertical()
                            .id_salt("conflict_file_list")
                            .max_height(430.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                for (index, text, color) in &entries {
                                    if ui
                                        .selectable_label(
                                            state_holder.selected == *index,
                                            RichText::new(text.as_str()).size(12.0).color(*color),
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
                                        .color(theme::fg_primary()),
                                );
                                ui.label(
                                    RichText::new(format!("{conflict_count} 处冲突"))
                                        .size(11.0)
                                        .color(theme::fg_muted()),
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
                                ui.label(RichText::new(error.as_str()).size(12.0).color(theme::yellow()));
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(
                                        "点击下方“标记为已解决（暂存）”可直接把当前工作区内容暂存；二进制文件请用外部工具处理后暂存。",
                                    )
                                    .size(11.5)
                                    .color(theme::fg_muted()),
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
                                                        .fill(theme::bg_root())
                                                        .inner_margin(Margin::symmetric(8, 4))
                                                        .show(ui, |ui| {
                                                            if lines.len() > keep * 2 + 1 {
                                                                for line in lines.iter().take(keep) {
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            RichText::new(*line)
                                                                                .font(FontId::new(11.5, FontFamily::Monospace))
                                                                                .color(theme::fg_muted()),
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
                                                                    .color(theme::fg_muted()),
                                                                );
                                                                for line in lines.iter().skip(lines.len() - keep) {
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            RichText::new(*line)
                                                                                .font(FontId::new(11.5, FontFamily::Monospace))
                                                                                .color(theme::fg_muted()),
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
                                                                                .color(theme::fg_muted()),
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
                                                        .fill(theme::bg_card())
                                                        .stroke(Stroke::new(1.0, theme::border()))
                                                        .corner_radius(6)
                                                        .inner_margin(Margin::symmetric(8, 6))
                                                        .show(ui, |ui| {
                                                            ui.horizontal(|ui| {
                                                                ui.label(
                                                                    RichText::new(format!("冲突块 #{}", ci + 1))
                                                                        .size(12.0)
                                                                        .strong()
                                                                        .color(theme::yellow()),
                                                                );
                                                                if !hunk.base.is_empty() {
                                                                    ui.label(
                                                                        RichText::new(format!(
                                                                            "共同祖先（base：{}）：{} 行",
                                                                            hunk.base_label,
                                                                            hunk.base.len()
                                                                        ))
                                                                        .size(11.0)
                                                                        .color(theme::fg_muted()),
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
                                                                                        .color(theme::fg_muted()),
                                                                                );
                                                                            }
                                                                            for line in lines {
                                                                                ui.add(
                                                                                    egui::Label::new(
                                                                                        RichText::new(line.as_str())
                                                                                            .font(FontId::new(11.5, FontFamily::Monospace))
                                                                                            .color(theme::fg_primary()),
                                                                                    )
                                                                                    .truncate(),
                                                                                );
                                                                            }
                                                                        });
                                                                };
                                                                draw_side(&mut cols[0], "当前（ours）", &hunk.ours_label, &hunk.ours, theme::diff_del_fg(), theme::diff_del_bg());
                                                                draw_side(&mut cols[1], "传入（theirs）", &hunk.theirs_label, &hunk.theirs, theme::diff_add_fg(), theme::diff_add_bg());
                                                            });
                                                            if let Some(choice) = choices.get_mut(ci) {
                                                                if let Choice::Custom(text) = choice {
                                                                    ui.add_space(4.0);
                                                                    ui.label(
                                                                        RichText::new("自定义合并结果")
                                                                            .size(11.0)
                                                                            .color(theme::fg_muted()),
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
                        .color(theme::red()),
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
                            .fill(theme::accent_soft()),
                        )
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
                                    theme::red().gamma_multiply(0.8)
                                } else {
                                    theme::bg_card()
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
                                .fill(theme::accent_soft()),
                            )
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

    /* ---------- 无远程时的推送提示 ---------- */

    /// 为没有远程的仓库打开新建远程提示
    ///
    /// # 参数
    /// - `branch`：待推送分支
    fn open_remote_prompt(&mut self, branch: String) {
        self.remote_prompt = Some(RemotePrompt {
            name: "origin".to_string(),
            url: String::new(),
            branch,
            error: String::new(),
        });
    }

    /// 绘制新建远程提示弹窗
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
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
                            .color(theme::fg_bright()),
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
                    .color(theme::fg_secondary()),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label("远程名称");
                    ui.add(form_text_edit(
                        egui::TextEdit::singleline(&mut prompt.name)
                            .hint_text("origin")
                            .desired_width(110.0),
                    ));
                    ui.label("远程地址");
                    let url_w = (ui.available_width() - 4.0).max(180.0);
                    ui.add(form_text_edit(
                        egui::TextEdit::singleline(&mut prompt.url)
                            .hint_text("https://github.com/owner/repo.git 或 git@github.com:owner/repo.git")
                            .desired_width(url_w),
                    ));
                });
                ui.add_space(6.0);
                if !prompt.error.is_empty() {
                    ui.label(RichText::new(&prompt.error).size(12.0).color(theme::red()));
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let ready = !prompt.url.trim().is_empty();
                    if ui
                        .add_enabled(ready, primary_dialog_button("保存并推送"))
                        .clicked()
                    {
                        chosen = Some(true);
                    }
                    if ui
                        .add_enabled(ready, egui::Button::new("仅保存远程").min_size(Vec2::new(72.0, 30.0)))
                        .clicked()
                    {
                        chosen = Some(false);
                    }
                    if ui.add(secondary_dialog_button("取消")).clicked() {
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
                            force: false,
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

    /* ---------- 多远程推送目标确认 ---------- */

    /// 打开无上游多远程时的推送目标确认弹窗
    ///
    /// # 参数
    /// - `branch`：待推送的本地分支
    fn open_push_target_prompt(&mut self, branch: String) {
        let Some(session) = &self.session else { return };
        let remotes: Vec<String> = session.remotes.clone();
        if remotes.is_empty() {
            return;
        }
        let selected_remote = recovery::default_remote_name(&remotes);
        let target_branch = branch.clone();
        self.push_target = Some(PushTargetPrompt {
            branch,
            remotes,
            selected_remote,
            target_branch,
            error: String::new(),
        });
    }

    /// 绘制推送目标确认弹窗，确认后绑定上游并推送
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn show_push_target_prompt(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.push_target.take() else { return };
        if self.session.is_none() {
            return;
        }
        let mut confirm = false;
        let mut cancel = false;
        let resp = egui::Modal::new(Id::new("ggs_push_target")).show(ctx, |ui| {
            ui.set_min_width(480.0);
            ui.set_max_width(560.0);
            draw_push_target_body(ui, &mut prompt, &mut confirm, &mut cancel);
        });
        if cancel || resp.should_close() {
            return;
        }
        if confirm {
            self.apply_push_target_prompt(prompt, ctx);
        } else {
            self.push_target = Some(prompt);
        }
    }

    /// 校验推送目标后写入上游绑定并开始推送
    ///
    /// # 参数
    /// - `prompt`：弹窗当前选择
    /// - `ctx`：egui 上下文
    fn apply_push_target_prompt(&mut self, mut prompt: PushTargetPrompt, ctx: &egui::Context) {
        let Some(root) = self.session.as_ref().map(|s| s.root.clone()) else { return };
        let target = prompt.target_branch.trim().to_string();
        if let Err(error) = creds::set_branch_upstream(
            &root,
            &prompt.branch,
            &prompt.selected_remote,
            &target,
        ) {
            prompt.error = error;
            self.push_target = Some(prompt);
            return;
        }
        let label = format!(
            "推送 {} → {}/{}",
            prompt.branch, prompt.selected_remote, target
        );
        self.start_op(
            Op::Push {
                branch: prompt.branch,
                has_upstream: true,
                remote: prompt.selected_remote,
                force: false,
            },
            &label,
            ctx,
        );
    }

    /* ---------- 拉取分叉失败重试 ---------- */

    /// 打开拉取分叉失败后的重试弹窗
    ///
    /// # 参数
    /// - `branch`：当前本地分支
    /// - `upstream`：当前上游跟踪分支，未知时为空串
    fn open_pull_diverged_prompt(&mut self, branch: String, upstream: String) {
        self.upstream_pull = None;
        self.pull_from = None;
        self.push_target = None;
        self.pull_diverged = Some(PullDivergedPrompt { branch, upstream });
    }

    /// 绘制拉取分叉重试弹窗，按用户选择以合并或变基重新拉取
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn show_pull_diverged_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.pull_diverged.take() else { return };
        let mut retry: Option<bool> = None;
        let mut cancel = false;
        let resp = egui::Modal::new(Id::new("ggs_pull_diverged")).show(ctx, |ui| {
            ui.set_min_width(440.0);
            ui.set_max_width(520.0);
            ui.label(
                RichText::new("拉取失败：本地分支与上游已分叉")
                    .size(15.5)
                    .strong()
                    .color(theme::fg_bright()),
            );
            ui.add_space(6.0);
            let target = if prompt.upstream.is_empty() {
                "上游分支".to_string()
            } else {
                prompt.upstream.clone()
            };
            ui.label(
                RichText::new(format!(
                    "当前分支「{}」与 {target} 各自都有新提交，无法直接快进。请选择一种方式把上游更新合入当前分支：",
                    prompt.branch
                ))
                .size(12.5)
                .color(theme::fg_secondary()),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new("合并：保留两边提交并生成合并提交，最稳妥；变基：把本地提交接到上游之后，历史保持直线")
                    .size(11.5)
                    .color(theme::fg_muted()),
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if ui.add(secondary_dialog_button("取消")).clicked() {
                    cancel = true;
                    ui.close();
                }
                if ui.add(secondary_dialog_button("用变基重试（rebase）")).clicked() {
                    retry = Some(true);
                    ui.close();
                }
                if ui.add(primary_dialog_button("用合并重试（merge）")).clicked() {
                    retry = Some(false);
                    ui.close();
                }
            });
        });
        if cancel || resp.should_close() {
            return;
        }
        match retry {
            Some(false) => self.start_op(Op::Pull { rebase: false }, "拉取（合并）", ctx),
            Some(true) => self.start_op(Op::Pull { rebase: true }, "拉取（变基）", ctx),
            None => self.pull_diverged = Some(prompt),
        }
    }

    /* ---------- 拉取缺少上游跟踪分支的处理弹窗 ---------- */

    /// 打开无上游拉取的处理弹窗，默认预选 origin 与本地同名分支
    ///
    /// # 参数
    /// - `branch`：当前本地分支名
    /// - `rebase`：原拉取任务是否使用 `--rebase`
    fn open_upstream_pull_prompt(&mut self, branch: String, rebase: bool) {
        let Some(root) = self.session.as_ref().map(|s| s.root.clone()) else { return };
        let remotes: Vec<String> = creds::list_remotes(&root)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let selected_remote = recovery::default_remote_name(&remotes);
        self.modal = None;
        let remote_branches = creds::list_remote_branches(&root);
        let remote_heads: Vec<(String, String)> = remotes
            .iter()
            .map(|name| (name.clone(), creds::remote_head_branch(&root, name)))
            .collect();
        let head = remote_heads
            .iter()
            .find(|(name, _)| name == &selected_remote)
            .map(|(_, h)| h.as_str())
            .unwrap_or("");
        let remote_branch = recovery::default_remote_branch_for(
            &remote_branches,
            &selected_remote,
            &branch,
            head,
        );
        self.upstream_pull = Some(UpstreamPullPrompt {
            branch,
            remotes,
            selected_remote,
            remote_branch,
            remote_branches,
            remote_heads,
            mode: UpstreamPullMode::BindAndPull,
            rebase,
            error: String::new(),
        });
    }

    /// 打开集中式分支管理窗口并加载本地分支上游快照
    fn open_branch_manager(&mut self) {
        let Some(root) = self.session.as_ref().map(|s| s.root.clone()) else { return };
        let tracks = creds::list_branch_tracking(&root);
        self.branch_mgr = Some(BranchMgrState {
            tracks,
            filter_remote: String::new(),
        });
    }

    /// 绘制分支管理窗口并在弹窗间安全分发动作
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn show_branch_manager(&mut self, ctx: &egui::Context) {
        let Some(mut state) = self.branch_mgr.take() else { return };
        let Some(session) = &self.session else { return };
        let idle = self.busy.is_none();
        let mut close = false;
        let mut action: Option<BranchMgrAction> = None;
        let resp = egui::Modal::new(Id::new("ggs_branch_manager")).show(ctx, |ui| {
            ui.set_width(840.0);
            ui.set_max_width(840.0);
            draw_branch_mgr_header(ui, session, idle, &mut state, &mut action, &mut close);
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ScrollArea::vertical()
                .id_salt("branch_mgr_scroll")
                .max_height(540.0)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    draw_branch_mgr_local_section(ui, &state.tracks, idle, &mut action);
                    ui.add_space(12.0);
                    let rows = filter_remote_branches_by_remote(
                        &session.remote_branches,
                        &session.remotes,
                        &state.filter_remote,
                    );
                    draw_branch_mgr_remote_section(ui, &rows, session, idle, &mut action);
                });
        });
        if close || resp.should_close() {
            return;
        }
        if let Some(action) = action {
            self.apply_branch_mgr_action(state, action, ctx);
        } else {
            self.branch_mgr = Some(state);
        }
    }

    /// 执行分支管理窗口中的按钮动作，避免多个模态窗口叠放
    ///
    /// # 参数
    /// - `state`：窗口当前缓存状态
    /// - `action`：用户触发的动作
    /// - `ctx`：egui 上下文
    fn apply_branch_mgr_action(&mut self, state: BranchMgrState, action: BranchMgrAction, ctx: &egui::Context) {
        match action {
            BranchMgrAction::FetchAll => {
                self.branch_mgr = Some(state);
                self.start_op(Op::Fetch, "获取全部远程分支", ctx);
            }
            BranchMgrAction::SwitchLocal(name) => {
                self.branch_mgr = Some(state);
                self.start_op(Op::CheckoutBranch(name), "检出分支", ctx);
            }
            BranchMgrAction::CheckoutRemoteOrSwitch(full_name) => {
                self.branch_mgr = Some(state);
                self.checkout_remote_or_switch(&full_name, ctx);
            }
            BranchMgrAction::PullUpstream => {
                self.branch_mgr = Some(state);
                self.start_op(Op::Pull { rebase: false }, "拉取", ctx);
            }
            BranchMgrAction::ViaSide(side) => self.apply_sidebar_action(side, ctx),
            BranchMgrAction::PullFrom { remote, branch } => {
                self.open_pull_from_prompt(Some((remote.as_str(), branch.as_str())), false);
            }
        }
    }

    /// 打开从指定远程分支拉取到当前分支的选择窗口
    ///
    /// # 参数
    /// - `preset`：可选的预选（远程名, 远程分支短名）
    /// - `rebase`：是否默认勾选变基方式
    fn open_pull_from_prompt(&mut self, preset: Option<(&str, &str)>, rebase: bool) {
        let Some(session) = &self.session else { return };
        let Some(branch) = session.branch_head.clone() else {
            self.set_toast("当前处于分离 HEAD 状态，请先切换到一个本地分支再拉取".to_string(), true);
            return;
        };
        let root = session.root.clone();
        let remotes: Vec<String> = creds::list_remotes(&root)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let selected_remote = preset
            .map(|(name, _)| name.to_string())
            .filter(|name| remotes.contains(name))
            .unwrap_or_else(|| recovery::default_remote_name(&remotes));
        let remote_branches = creds::list_remote_branches(&root);
        let remote_branch = match preset {
            Some((_, name)) if !name.is_empty() => name.to_string(),
            _ => {
                let head = creds::remote_head_branch(&root, &selected_remote);
                recovery::default_remote_branch_for(
                    &remote_branches,
                    &selected_remote,
                    &branch,
                    &head,
                )
            }
        };
        let unrelated_reason = pull_from_unrelated_block(&root, &selected_remote, &remote_branch);
        let checked_target = (selected_remote.clone(), remote_branch.clone());
        self.modal = None;
        self.upstream_pull = None;
        self.pull_from = Some(PullFromPrompt {
            branch,
            remotes,
            selected_remote,
            remote_branch,
            remote_branches,
            rebase,
            checked_target,
            unrelated_reason,
        });
    }

    /// 绘制从指定远程分支拉取的窗口并分发用户动作
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn show_pull_from_prompt(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.pull_from.take() else { return };
        let Some(root) = self.session.as_ref().map(|s| s.root.clone()) else { return };
        let mut action: Option<PullFromAction> = None;
        let mut close = false;
        let resp = egui::Modal::new(Id::new("ggs_pull_from_branch")).show(ctx, |ui| {
            ui.set_min_width(600.0);
            ui.set_max_width(660.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("拉取指定远程分支")
                        .size(16.0)
                        .strong()
                        .color(theme::fg_bright()),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("关闭").clicked() {
                        close = true;
                    }
                });
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!(
                    "只拉取所选远程分支到当前分支「{}」，不修改上游绑定，不影响其他分支",
                    prompt.branch
                ))
                .size(12.5)
                .color(theme::fg_secondary()),
            );
            ui.add_space(10.0);
            draw_pull_from_body(ui, &root, &mut prompt, &mut action, &mut close);
        });
        if close || resp.should_close() {
            return;
        }
        if let Some(action) = action {
            self.apply_pull_from_action(prompt, action, ctx);
        } else {
            self.pull_from = Some(prompt);
        }
    }

    /// 执行拉取指定远程分支窗口确认后的动作
    ///
    /// # 参数
    /// - `prompt`：窗口当前选择
    /// - `action`：用户点击的动作
    /// - `ctx`：egui 上下文
    fn apply_pull_from_action(&mut self, prompt: PullFromPrompt, action: PullFromAction, ctx: &egui::Context) {
        match action {
            PullFromAction::AddRemote => {
                self.open_credentials();
                if let Some(state) = &mut self.cred_ui {
                    state.section = CredSection::Remotes;
                }
            }
            PullFromAction::FetchOnly => {
                let remote = prompt.selected_remote;
                self.start_op(Op::FetchRemote(remote.clone()), &format!("获取远程 {remote}"), ctx);
            }
            PullFromAction::Run => {
                if prompt.unrelated_reason.is_some() {
                    self.pull_from = Some(prompt);
                    return;
                }
                let label = format!("拉取 {}/{}", prompt.selected_remote, prompt.remote_branch);
                self.start_op(
                    Op::PullFrom {
                        remote: prompt.selected_remote,
                        branch: prompt.remote_branch,
                        rebase: prompt.rebase,
                    },
                    &label,
                    ctx,
                );
            }
        }
    }

    /// 绘制无上游拉取的处理弹窗并分发用户动作
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn show_upstream_pull_prompt(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.upstream_pull.take() else { return };
        let mut action: Option<UpstreamPromptAction> = None;
        let mut close = false;
        let resp = egui::Modal::new(Id::new("ggs_upstream_pull")).show(ctx, |ui| {
            ui.set_min_width(600.0);
            ui.set_max_width(660.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("拉取前需要指定上游分支")
                        .size(16.0)
                        .strong()
                        .color(theme::fg_bright()),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("关闭").clicked() {
                        close = true;
                    }
                });
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!(
                    "当前分支「{}」尚未设置上游跟踪分支，无法确定从哪个远程分支拉取",
                    prompt.branch
                ))
                .size(12.5)
                .color(theme::fg_secondary()),
            );
            ui.add_space(10.0);
            draw_upstream_pull_body(ui, &mut prompt, &mut action);
            if !prompt.error.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new(&prompt.error).size(12.0).color(theme::red()));
            }
            ui.add_space(12.0);
            upstream_prompt_buttons(ui, &prompt, &mut action, &mut close);
        });
        if close || resp.should_close() {
            return;
        }
        if let Some(action) = action {
            self.apply_upstream_prompt_action(prompt, action, ctx);
        } else {
            self.upstream_pull = Some(prompt);
        }
    }

    /// 执行无上游拉取弹窗确认后的设置或 git 操作
    ///
    /// # 参数
    /// - `prompt`：弹窗当前选择
    /// - `action`：用户点击的动作
    /// - `ctx`：egui 上下文
    fn apply_upstream_prompt_action(
        &mut self,
        prompt: UpstreamPullPrompt,
        action: UpstreamPromptAction,
        ctx: &egui::Context,
    ) {
        if action == UpstreamPromptAction::AddRemote {
            self.open_credentials();
            if let Some(state) = &mut self.cred_ui {
                state.section = CredSection::Remotes;
            }
            return;
        }
        let Some(root) = self.session.as_ref().map(|s| s.root.clone()) else { return };
        let label = if prompt.rebase { "拉取（rebase）" } else { "拉取" };
        if action == UpstreamPromptAction::PushAndBind {
            self.start_op(
                Op::Push {
                    branch: prompt.branch,
                    has_upstream: false,
                    remote: prompt.selected_remote,
                    force: false,
                },
                "推送",
                ctx,
            );
            return;
        }
        if prompt.mode == UpstreamPullMode::OnceOnly && action == UpstreamPromptAction::RunPull {
            self.start_op(
                Op::PullFrom {
                    remote: prompt.selected_remote,
                    branch: prompt.remote_branch,
                    rebase: prompt.rebase,
                },
                label,
                ctx,
            );
            return;
        }
        match creds::set_branch_upstream(
            &root,
            &prompt.branch,
            &prompt.selected_remote,
            &prompt.remote_branch,
        ) {
            Ok(()) => {
                self.reload_repo();
                if action == UpstreamPromptAction::SaveBindingOnly {
                    self.set_toast(
                        format!(
                            "已设置 {} 跟踪 {}/{}",
                            prompt.branch, prompt.selected_remote, prompt.remote_branch
                        ),
                        false,
                    );
                } else {
                    self.start_op(Op::Pull { rebase: prompt.rebase }, label, ctx);
                }
            }
            Err(error) => {
                let mut failed = prompt;
                failed.error = error;
                self.upstream_pull = Some(failed);
            }
        }
    }

    /* ---------- SSH 密钥与凭据 ---------- */

    /// 打开仓库设置并跳到失败对应的设置页，附带指导横幅和手动重试
    ///
    /// # 参数
    /// - `kind`：失败恢复类别
    /// - `tips`：横幅展示的指导要点
    /// - `ssh_host`：SSH 测试主机，仅 SSH 认证恢复时预填
    /// - `retry`：用户点击重试时执行的原始操作快照
    /// - `retry_label`：原操作中文名称
    fn open_credentials_recovery(
        &mut self,
        kind: recovery::SettingsRecoveryKind,
        tips: Vec<String>,
        ssh_host: Option<String>,
        retry: RetryableOp,
        retry_label: String,
    ) {
        self.modal = None;
        self.upstream_pull = None;
        self.remote_prompt = None;
        self.push_target = None;
        self.pull_diverged = None;
        if self.cred_ui.is_none() {
            self.open_credentials();
        }
        if let Some(state) = &mut self.cred_ui {
            state.section = cred_section_for_recovery(kind);
            if kind == recovery::SettingsRecoveryKind::SshAuth {
                if let Some(host) = ssh_host.filter(|h| !h.is_empty()) {
                    state.host = host;
                }
            }
            state.error.clear();
            state.note.clear();
        }
        self.cred_recovery = Some(CredRecovery { kind, tips, retry, retry_label });
    }

    /// 加载配置并打开仓库设置弹窗
    fn open_credentials(&mut self) {
        self.cred_recovery = None;
        let Some(session) = &self.session else { return };
        let root = session.root.clone();
        let local_name = creds::get_identity_scoped(&root, "user.name", false);
        let local_email = creds::get_identity_scoped(&root, "user.email", false);
        let effective_name = creds::get_identity(&root, "user.name");
        let effective_email = creds::get_identity(&root, "user.email");
        let helper_current = creds::local_credential_helper(&root);
        let helper_global = creds::global_credential_helper(&root);
        let proxy_current = creds::local_proxy(&root);
        let proxy_global = creds::global_proxy(&root);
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
            helper_global,
            helper_input: helper_current,
            proxy_current: proxy_current.clone(),
            proxy_global,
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

    /// 按 git remote 结果同步会话中的远程名列表
    ///
    /// # 参数
    /// - `root`：仓库根目录
    fn sync_session_remotes(&mut self, root: &Path) {
        if let Some(session) = &mut self.session {
            session.remotes = creds::list_remotes(root)
                .into_iter()
                .map(|(name, _)| name)
                .collect();
        }
    }

    /// 轮询 SSH 连接测试结果
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn poll_cred_test(&mut self, ctx: &egui::Context) {
        let Some(state) = self.cred_ui.as_mut() else { return };
        let Some(rx) = state.test_rx.as_ref() else { return };
        match rx.try_recv() {
            Ok(output) => {
                state.test_output = Some(crate::git_msg::translate_output(&output));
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

    /// 绘制仓库设置弹窗
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn show_credentials(&mut self, ctx: &egui::Context) {
        if self.cred_ui.is_none() {
            return;
        }
        let Some(root) = self.session.as_ref().map(|session| session.root.clone()) else {
            self.cred_ui = None;
            self.cred_recovery = None;
            return;
        };
        let active_key = self.ssh_key.clone();
        let mut actions: Vec<CredAction> = Vec::new();
        let mut close = false;
        let mut retry_job: Option<(RetryableOp, String)> = None;
        let mut system_proxy_pick: Option<String> = None;
        let banner_system_proxy = if self
            .cred_recovery
            .as_ref()
            .is_some_and(|r| r.kind == recovery::SettingsRecoveryKind::Proxy)
        {
            creds::windows_system_proxy()
        } else {
            None
        };
        let mut cred_recovery = self.cred_recovery.take();
        let state = self.cred_ui.as_mut().unwrap();
        let banner_visible = cred_recovery
            .as_ref()
            .map(|r| cred_section_for_recovery(r.kind) == state.section)
            .unwrap_or(false);
        let body_h = if banner_visible { 420.0 } else { 540.0 };
        let resp = egui::Modal::new(Id::new("ggs_credentials")).show(ctx, |ui| {
            ui.set_width(880.0);
            ui.set_max_width(880.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("仓库设置")
                        .size(16.5)
                        .strong()
                        .color(theme::fg_bright()),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(root.display().to_string())
                        .size(12.0)
                        .color(theme::fg_muted()),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(egui::Button::new("关闭").min_size(Vec2::new(68.0, 28.0)))
                        .clicked()
                    {
                        close = true;
                    }
                });
            });
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(10.0);
            if let Some(recovery) = cred_recovery
                .as_ref()
                .filter(|r| cred_section_for_recovery(r.kind) == state.section)
            {
                let proxy_hint = if recovery.kind == recovery::SettingsRecoveryKind::Proxy {
                    Some(recovery::describe_effective_proxy(
                        &creds::local_proxy(&root),
                        &state.proxy_global,
                        banner_system_proxy.as_deref(),
                        env_proxy_url().as_deref(),
                    ))
                } else {
                    None
                };
                let banner_action = draw_cred_recovery_banner(
                    ui,
                    recovery,
                    proxy_hint.as_deref(),
                    banner_system_proxy.as_deref(),
                );
                match banner_action {
                    CredBannerAction::None => {}
                    CredBannerAction::Retry => {
                        retry_job = Some((recovery.retry.clone(), recovery.retry_label.clone()));
                    }
                    CredBannerAction::UseSystemProxy(sys) => {
                        system_proxy_pick = Some(sys);
                    }
                    CredBannerAction::Dismiss => {
                        cred_recovery = None;
                    }
                }
                ui.add_space(8.0);
            }
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    Vec2::new(156.0, body_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        let entries = [
                            (CredSection::Identity, "身份"),
                            (CredSection::Remotes, "远程地址"),
                            (CredSection::Branches, "分支跟踪"),
                            (CredSection::Ssh, "SSH 密钥"),
                            (CredSection::Https, "HTTPS 凭据"),
                            (CredSection::Proxy, "网络代理"),
                        ];
                        for (section, title) in entries {
                            if cred_nav_item(ui, title, state.section == section) {
                                state.section = section;
                            }
                        }
                    },
                );
                // 导航与页面之间用固定高度的分隔线，若换成 `ui.separator()`
                // 会取走弹窗 Area 的 `ui.available_height()`，导致每帧
                // 向下扩张直到超出屏幕
                let (rule_rect, _) = ui.allocate_exact_size(Vec2::new(6.0, body_h), Sense::hover());
                ui.painter().vline(
                    rule_rect.center().x,
                    rule_rect.y_range(),
                    Stroke::new(1.0, theme::border_soft()),
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(706.0, body_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ScrollArea::vertical()
                            .id_salt("cred_scroll")
                            .max_height(body_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_width(688.0);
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
                ui.label(RichText::new(&state.error).size(12.0).color(theme::red()));
            }
            if !state.note.is_empty() {
                ui.label(RichText::new(&state.note).size(12.0).color(theme::green()));
            }
        });
        if close || resp.should_close() {
            self.cred_ui = None;
            self.cred_recovery = None;
            return;
        }
        if let Some(sys) = system_proxy_pick {
            if let Some(r) = cred_recovery.as_ref() {
                match creds::set_local_proxy(&root, &sys) {
                    Ok(_) => retry_job = Some((r.retry.clone(), r.retry_label.clone())),
                    Err(error) => {
                        self.cred_recovery = cred_recovery;
                        if let Some(state) = self.cred_ui.as_mut() {
                            state.error = format!("设置系统代理失败：{error}");
                            state.note.clear();
                        }
                        return;
                    }
                }
            }
        }
        if let Some((op, label)) = retry_job {
            self.cred_ui = None;
            self.cred_recovery = None;
            self.start_op(op.to_op(), &label, ctx);
            return;
        }
        self.cred_recovery = cred_recovery;
        let mut message_error: Option<String> = None;
        let mut note: Option<String> = None;
        for action in actions {
            match action {
                CredAction::SaveLocalIdentity { name, email } => {
                    if name.trim().is_empty() || email.trim().is_empty() {
                        message_error = Some("用户名和邮箱都不能为空".to_string());
                        continue;
                    }
                    let result = creds::set_identity(&root, "user.name", &name, false)
                        .and_then(|_| creds::set_identity(&root, "user.email", &email, false));
                    match result {
                        Ok(()) => {
                            if let Some(state) = &mut self.cred_ui {
                                state.local_name = name.trim().to_string();
                                state.local_email = email.trim().to_string();
                                state.local_override = true;
                                state.effective_name = creds::get_identity(&root, "user.name");
                                state.effective_email = creds::get_identity(&root, "user.email");
                            }
                            note = Some("已保存".to_string());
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
                            note = Some("已清除本仓库身份".to_string());
                        }
                        Err(error) => message_error = Some(error),
                    }
                }
                CredAction::SelectKey(key) => {
                    note = Some(if key.is_some() {
                        "已选择密钥".to_string()
                    } else {
                        "已恢复默认密钥".to_string()
                    });
                    self.set_repo_ssh_key(key);
                }
                CredAction::GenerateKey { name, comment } => match creds::generate_key(&name, &comment) {
                    Ok(key) => {
                        let path = key.path.to_string_lossy().to_string();
                        self.set_repo_ssh_key(Some(path));
                        ctx.copy_text(key.public_key.clone());
                        note = Some("已生成密钥并复制公钥".to_string());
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
                    match creds::set_local_credential_helper(&root, &value) {
                        Ok(()) => {
                            let cleaned = value.trim().to_string();
                            if let Some(state) = &mut self.cred_ui {
                                state.helper_current = cleaned.clone();
                            }
                            note = Some(if cleaned.is_empty() {
                                "已清除凭据助手".to_string()
                            } else {
                                "已保存凭据助手".to_string()
                            });
                        }
                        Err(error) => message_error = Some(error),
                    }
                }
                CredAction::SaveProxy(value) => {
                    match creds::set_local_proxy(&root, &value) {
                        Ok(saved) => {
                            if let Some(state) = &mut self.cred_ui {
                                state.proxy_current = saved.clone();
                                state.proxy_input = saved.clone();
                            }
                            note = Some(if saved.is_empty() {
                                "已清除代理".to_string()
                            } else {
                                "已保存代理".to_string()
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
                            note = Some(format!("已设置 {branch} 跟踪 {remote}/{remote_branch}"));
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
                            note = Some(format!("已取消 {branch} 的上游跟踪"));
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

    /* ---------- 面板 ---------- */

    /// 绘制比较视图顶部的操作条
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `_ctx`：egui 上下文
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
            .fill(theme::compare_bar_bg())
            .inner_margin(Margin::symmetric(10, 4))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("比较")
                            .size(11.0)
                            .strong()
                            .color(theme::accent()),
                    );
                    if let Some((target_text, _)) = &active {
                        ui.label(
                            RichText::new(&base_text)
                                .size(11.5)
                                .font(FontId::new(11.5, FontFamily::Monospace))
                                .color(theme::fg_primary()),
                        );
                        ui.label(RichText::new("→").size(11.5).color(theme::fg_muted()));
                        ui.label(
                            RichText::new(target_text)
                                .size(11.5)
                                .font(FontId::new(11.5, FontFamily::Monospace))
                                .color(theme::fg_primary()),
                        );
                    } else {
                        ui.label(
                            RichText::new(&base_text)
                                .size(11.5)
                                .font(FontId::new(11.5, FontFamily::Monospace))
                                .color(theme::fg_primary()),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("清除基准").clicked() {
                            clear = true;
                        }
                        if active.is_some() {
                            if ui.button("退出比较").clicked() {
                                exit = true;
                            }
                            if ui.button("交换 A ↔ B").clicked() {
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

    /// 在标题栏 ≡ 菜单弹层中绘制菜单项，只保留界面其它位置没有重复出现的全局功能
    ///
    /// # 参数
    /// - `ui`：下拉菜单界面
    /// - `ctx`：egui 上下文
    fn app_menu(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        ui.set_min_width(220.0);
        let mut action: Option<BarAction> = None;
        let idle = self.busy.is_none();
        push_menu_action(ui, "刷新（F5）", self.session.is_some() && idle, BarAction::Refresh, &mut action);
        push_menu_action(ui, "重置面板布局", idle, BarAction::ResetLayout, &mut action);
        push_menu_action(ui, if self.show_cmd_log { "隐藏 Git 命令历史" } else { "显示 Git 命令历史" }, true, BarAction::ToggleCmdLog, &mut action);
        ui.menu_button("主题", |ui| {
            ui.set_min_width(120.0);
            if ui.selectable_label(!self.light_theme, "深色").clicked() {
                action = Some(BarAction::SetLightTheme(false));
            }
            if ui.selectable_label(self.light_theme, "浅色").clicked() {
                action = Some(BarAction::SetLightTheme(true));
            }
        });
        ui.separator();
        push_menu_action(ui, "关于 Git Graph Studio", true, BarAction::ShowAbout, &mut action);
        ui.separator();
        push_menu_action(ui, "退出", true, BarAction::Quit, &mut action);
        if let Some(action) = action {
            egui::containers::Popup::close_all(ui.ctx());
            self.apply_bar_action(action, ctx);
        }
    }

    /// 绘制精简工具栏：分支与同步、弹性搜索框与视图开关
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `ctx`：egui 上下文
    fn toolbar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let mut action: Option<BarAction> = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let avail = ui.available_rect_before_wrap();
            let row = Rect::from_min_size(avail.min, Vec2::new(avail.width(), TOOLBAR_ROW_H));
            let mut left = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(row)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            self.toolbar_left_group(&mut left, &mut action);
            let mut right = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(row)
                    .layout(Layout::right_to_left(Align::Center)),
            );
            self.toolbar_right_cluster(&mut right, &mut action);
            if self.session.is_some() {
                let rect = toolbar_search_rect(
                    row,
                    left.min_rect().right(),
                    right.min_rect().left(),
                );
                if let Some(rect) = rect {
                    self.toolbar_search(ui, ctx, rect);
                }
            }
            ui.allocate_rect(row, Sense::hover());
        });
        if let Some(action) = action {
            self.apply_bar_action(action, ctx);
        }
    }

    /// 工具栏右侧：仓库设置与视图开关组
    ///
    /// # 参数
    /// - `ui`：从右到左排布的界面
    /// - `action`：本帧选中的动作槽位
    fn toolbar_right_cluster(&mut self, ui: &mut Ui, action: &mut Option<BarAction>) {
        self.repo_settings_button(ui);
        if self.session.is_some() {
            ui.separator();
            self.toolbar_right_group(ui, action);
        }
    }

    /// 在工具栏最右端绘制「仓库设置」按钮，点击直接打开当前标签页仓库的设置窗口
    ///
    /// # 参数
    /// - `ui`：按钮所在界面
    fn repo_settings_button(&mut self, ui: &mut Ui) {
        if ui
            .add_enabled(self.session.is_some(), egui::Button::new("仓库设置"))
            .clicked()
        {
            self.open_credentials();
        }
    }

    /// 绘制工具栏的分支下拉：自适应宽度的分支标签，点击展开分支菜单
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `session`：当前仓库会话
    /// - `action`：本帧选中的动作槽位
    fn draw_branch_picker(&self, ui: &mut Ui, session: &RepoSession, action: &mut Option<BarAction>) {
        let head_text = match (&session.branch_head, &session.head_commit) {
            (Some(name), _) => name.clone(),
            (None, Some(hash)) => format!("分离 @ {}", format::short_hash(hash)),
            (None, None) => "空仓库".to_string(),
        };
        let (ahead, behind) = if session.upstream.is_some() {
            (session.ahead, session.behind)
        } else {
            (0, 0)
        };
        let painter = ui.painter().clone();
        let font = FontId::new(BRANCH_NAME_SIZE, FontFamily::Proportional);
        let status_w = branch_status_width(&painter, ahead, behind);
        let status_gap = if status_w > 0.0 { 8.0 + status_w } else { 0.0 };
        let fixed = 9.0 + 12.0 + 6.0 + status_gap + 8.0 + 8.0 + 9.0;
        let max_name = (BRANCH_CHIP_MAX_W - fixed).max(56.0);
        let name = fit_text(&painter, &head_text, font, theme::accent(), max_name);
        let width = (fixed + name.size().x).clamp(96.0, BRANCH_CHIP_MAX_W);
        let size = Vec2::new(width, BRANCH_CHIP_H);
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        paint_branch_chip(&painter, rect, &name, ahead, behind, response.hovered());
        let tip = branch_tooltip(session, &head_text, ahead, behind);
        let response = response.on_hover_text(tip);
        let mut picked = None;
        egui::containers::Popup::menu(&response).show(|ui| {
            self.draw_branch_menu(ui, session, &mut picked);
        });
        if picked.is_some() {
            *action = picked;
        }
    }

    /// 绘制分支菜单内容：本地分支、远程分支与管理入口
    ///
    /// # 参数
    /// - `ui`：菜单界面
    /// - `session`：当前仓库会话
    /// - `action`：选中后写入的动作槽位
    fn draw_branch_menu(&self, ui: &mut Ui, session: &RepoSession, action: &mut Option<BarAction>) {
        ui.set_min_width(230.0);
        ui.label(RichText::new("本地分支（点击切换）").size(11.0).color(theme::fg_muted()));
        if session.branch_refs.is_empty() {
            ui.label(RichText::new("没有本地分支").color(theme::fg_muted()));
        }
        for (name, _) in &session.branch_refs {
            let is_head = session.branch_head.as_deref() == Some(name.as_str());
            if ui.selectable_label(is_head, name).clicked() {
                if !is_head {
                    *action = Some(BarAction::Checkout(name.clone()));
                }
                ui.close();
            }
        }
        if !session.remote_branches.is_empty() {
            ui.separator();
            ui.label(RichText::new("远程分支（选择后检出或切换）").size(11.0).color(theme::fg_muted()));
            for (name, _) in &session.remote_branches {
                if ui.selectable_label(false, name).clicked() {
                    *action = Some(BarAction::CheckoutRemoteOrSwitch(name.clone()));
                    ui.close();
                }
            }
        }
        ui.separator();
        let idle = self.busy.is_none();
        if ui.add_enabled(idle, egui::Button::new("新建分支…")).clicked() {
            *action = Some(BarAction::NewBranchAtHead);
            ui.close();
        }
        if ui.add_enabled(idle, egui::Button::new("新建标签…")).clicked() {
            *action = Some(BarAction::NewTagAtHead);
            ui.close();
        }
        if ui.button("管理所有分支…").clicked() {
            *action = Some(BarAction::OpenBranchManager);
            ui.close();
        }
    }

    /// 工具栏左侧的分支下拉与获取、拉取、推送按钮
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `action`：本帧选中的动作槽位
    fn toolbar_left_group(&self, ui: &mut Ui, action: &mut Option<BarAction>) {
        let Some(session) = &self.session else {
            push_toolbar_button(ui, "打开仓库", true, "打开本地已有的 Git 仓库（Ctrl+O）", BarAction::OpenDialog, action);
            push_toolbar_button(ui, "克隆仓库", self.busy.is_none(), "从远程地址克隆一个新仓库到本地", BarAction::CloneDialog, action);
            push_toolbar_button(ui, "新建仓库", self.busy.is_none(), "在本地目录初始化新的 Git 仓库", BarAction::InitDialog, action);
            return;
        };
        self.draw_branch_picker(ui, session, action);
        ui.separator();
        let idle = self.busy.is_none();
        let remotes = &session.remotes;
        toolbar_dropdown_menu(
            ui,
            "获取",
            idle,
            "下载远程仓库的最新提交和分支快照，不改动当前分支与工作区文件（获取不会合并）",
            action,
            |ui, slot| draw_fetch_menu(ui, remotes, slot),
        );
        let branch = session.branch_head.as_deref().unwrap_or("当前分支");
        let pull_tip = match session.upstream.as_deref() {
            Some(up) => format!("从上游 {up} 下载更新并合并进当前分支「{branch}」，会改动工作区文件"),
            None => format!("当前分支「{branch}」尚未设置上游，点击后会引导你选择远程分支并拉取"),
        };
        toolbar_dropdown_menu(
            ui,
            "拉取",
            idle,
            &pull_tip,
            action,
            |ui, slot| draw_pull_menu(ui, slot),
        );
        let push_tip = match session.upstream.as_deref() {
            Some(up) => format!("把当前分支「{branch}」推送到 {up}"),
            None => format!("把当前分支「{branch}」推送到远程仓库，首次推送会绑定上游"),
        };
        push_toolbar_button(ui, "推送", idle, &push_tip, BarAction::Push, action);
    }

    /// 工具栏右侧的紧凑视图开关与过滤菜单，按从右到左的排布顺序添加
    ///
    /// # 参数
    /// - `ui`：从右到左排布的界面
    /// - `action`：本帧选中的动作槽位
    fn toolbar_right_group(&mut self, ui: &mut Ui, action: &mut Option<BarAction>) {
        if ui.selectable_label(self.show_cmd_log, "命令").clicked() {
            *action = Some(BarAction::ToggleCmdLog);
        }
        if ui.selectable_label(self.show_details, "更改").clicked() {
            *action = Some(BarAction::ToggleDetails);
        }
        if ui.selectable_label(self.show_files, "文件树").clicked() {
            *action = Some(BarAction::ToggleFiles);
        }
        if let Some(session) = &self.session {
            ui.separator();
            ui.menu_button("过滤", |ui| {
                ui.set_min_width(190.0);
                let mut first_parent = session.first_parent_only;
                if ui
                    .checkbox(&mut first_parent, "只显示主线（第一父）")
                    .on_hover_text("只沿每个合并提交的第一个父提交绘制主线")
                    .changed()
                {
                    *action = Some(BarAction::ToggleFirstParent);
                    ui.close();
                }
                let mut show_tags = session.show_tags;
                if ui.checkbox(&mut show_tags, "显示标签").changed() {
                    *action = Some(BarAction::ToggleTags);
                    ui.close();
                }
                let mut show_remotes = session.show_remote_branches;
                if ui.checkbox(&mut show_remotes, "显示远程分支").changed() {
                    *action = Some(BarAction::ToggleRemotes);
                    ui.close();
                }
            });
        }
    }

    /// 绘制底部状态栏
    ///
    /// # 参数
    /// - `ui`：当前界面
    fn status_bar(&mut self, ui: &mut Ui) {
        self.load_more = false;
        ui.horizontal(|ui| {
            if let Some(session) = &self.session {
                ui.label(
                    RichText::new(session.root.display().to_string())
                        .size(11.0)
                        .color(theme::fg_muted()),
                );
                ui.separator();
                let count_text = if session.more_commits {
                    format!("已加载 {} 个提交（还有更多）", session.commits.len())
                } else {
                    format!("{} 个提交", session.commits.len())
                };
                ui.label(RichText::new(count_text).size(11.0).color(theme::fg_muted()));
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
                            .color(theme::accent()),
                    );
                }
            } else {
                ui.label(RichText::new("未打开仓库").size(11.0).color(theme::fg_muted()));
            }
        });
        if self.load_more {
            self.load_more_commits();
        }
    }

    /// 绘制左侧工作区、分支、标签与储藏列表
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `ctx`：egui 上下文
    fn sidebar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let mut action: Option<SideAction> = None;
        if self.session.is_none() {
            return;
        }
        let scroll_key = self.ui_key;
        ScrollArea::vertical()
            .id_salt(("sidebar_scroll", scroll_key))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let Some(session) = &self.session else { return };
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(
                    RichText::new(session.name())
                        .size(15.0)
                        .strong()
                        .color(theme::fg_bright()),
                );
                ui.label(
                    RichText::new(session.root.display().to_string())
                        .size(10.5)
                        .color(theme::fg_muted()),
                );
                ui.add_space(6.0);

                egui::Frame::NONE
                    .fill(theme::bg_card())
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
                        ui.label(RichText::new(text).color(theme::accent()).strong().size(13.0));
                        ui.label(RichText::new(sub).size(10.5).color(theme::fg_muted()));
                    });
                ui.add_space(4.0);

                // ---- 工作区 ----
                section_header(ui, "工作区", 0, false);
                let dirty = session.status.len();
                let selected = self.selected.as_deref() == Some(UNCOMMITTED);
                let trailing = dirty.to_string();
                let resp = ref_row(
                    ui,
                    "未提交的更改",
                    Some(if dirty > 0 { theme::yellow() } else { theme::fg_muted() }),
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

                // ---- 本地分支 ----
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
                    let hover_text = if is_head {
                        format!(
                            "当前分支「{name}」\n上游：{}\n单击定位提交，右键可拉取、推送或设置上游",
                            session.upstream.as_deref().unwrap_or("未设置")
                        )
                    } else {
                        format!("本地分支「{name}」\n单击定位提交，双击切换到此分支")
                    };
                    let resp = resp.on_hover_text(hover_text);
                    if resp.double_clicked() && !is_head {
                        action = Some(SideAction::CheckoutBranch(name.clone()));
                    }
                    let has_upstream = session.upstream.is_some();
                    resp.context_menu(|ui| {
                        draw_local_branch_menu(ui, name, hash, is_head, has_upstream, &mut action);
                    });
                }

                // ---- 远程分支 ----
                if !session.remote_branches.is_empty() {
                    section_header(ui, "远程分支", session.remote_branches.len(), false);
                    for (name, hash) in &session.remote_branches {
                        let selected = self.selected.as_deref() == Some(hash.as_str());
                        let resp = ref_row(ui, name, Some(theme::purple()), None, selected, false);
                        if resp.clicked() {
                            action = Some(SideAction::Select(hash.clone()));
                        }
                        resp.on_hover_text(remote_branch_hover(name, &session.remotes))
                        .context_menu(|ui| {
                            draw_remote_branch_menu(ui, name, hash, session, &mut action);
                        });
                    }
                }

                // ---- 标签 ----
                if !session.tag_refs.is_empty() {
                    section_header(ui, "标签", session.tag_refs.len(), false);
                    for (name, hash) in &session.tag_refs {
                        let selected = self.selected.as_deref() == Some(hash.as_str());
                        let resp = ref_row(ui, name, Some(theme::yellow()), None, selected, false);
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

                // ---- 储藏 ----
                section_header(ui, "暂存", session.stashes.len(), false);
                if session.stashes.is_empty() {
                    ui.label(
                        RichText::new("没有暂存记录")
                            .size(11.0)
                            .color(theme::fg_muted()),
                    );
                }
                for stash in &session.stashes {
                    let selected = self.selected.as_deref() == Some(stash.hash.as_str());
                    let label = format!("{}  {}", stash.selector, stash.message);
                    let resp = ref_row(ui, &label, Some(theme::cyan()), None, selected, false);
                    if resp.clicked() {
                        action = Some(SideAction::Select(stash.hash.clone()));
                    }
                    let selector = stash.selector.clone();
                    resp.context_menu(|ui| {
                        ui.set_min_width(170.0);
                        if ui.button("应用暂存").clicked() {
                            action = Some(SideAction::StashApply(selector.clone()));
                            ui.close();
                        }
                        if ui.button("弹出暂存").clicked() {
                            action = Some(SideAction::StashPop(selector.clone()));
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("删除暂存").clicked() {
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

    /// 绘制右侧详情与差异面板
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `ctx`：egui 上下文
    fn details_panel(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        if self.session.is_none() {
            return;
        }
        self.operation_banner(ui, ctx);
        let Some(details) = self.details.clone() else {
            ui.add_space(50.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("选择一个提交查看详情")
                        .color(theme::fg_muted())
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
        // 对合成的“未提交”行，`file_changes[i]` 对应 `session.status[i]`
        // 其中包含暂存按钮需要的已暂存与未暂存两部分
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
        // 只有对应标签打开时才显示文件页，其余情况回落到摘要页
        let active_file = self.selected_file.filter(|index| {
            *index < paths.len() && self.tabs.iter().any(|tab| tab.index == *index)
        });

        // ---- 标签栏：固定的摘要标签与每个已打开改动文件一个标签 ----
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

        // ---- 改动文件信息行：数量、增删合计、并排开关 ----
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
                            .color(theme::fg_primary()),
                    );
                    if !uncommitted {
                        ui.label(
                            RichText::new(format!("+{total_add}"))
                                .size(12.0)
                                .color(theme::diff_add_fg()),
                        );
                        ui.label(
                            RichText::new(format!("-{total_del}"))
                                .size(12.0)
                                .color(theme::diff_del_fg()),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .selectable_label(self.side_by_side, "并排")
                            .on_hover_text("并排显示：左列修改前，右列修改后")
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
            // ---- 摘要页：头部（提交表单或元信息）与全部改动文件的差异 ----
            // ---- 头部与提交表单 ----
            egui::Frame::NONE
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    if uncommitted {
                        ui.label(
                            RichText::new("提交更改")
                                .strong()
                                .size(13.5)
                                .color(theme::fg_bright()),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(format!(
                                "已暂存 {staged_n} 项 · 未暂存 {unstaged_n} 项 · 未跟踪 {untracked_n} 项 · 冲突 {conflicted_n} 项"
                            ))
                            .size(11.0)
                            .color(theme::fg_muted()),
                        );
                        ui.add_space(5.0);
                        ui.add(
                            egui::TextEdit::multiline(&mut self.commit_message)
                                .margin(Margin::symmetric(8, 6))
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
                                        .fill(theme::accent_soft()),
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
                                .color(theme::fg_bright()),
                            );
                            chip_label(
                                ui,
                                "比较视图",
                                theme::accent_soft(),
                                theme::accent(),
                                Color32::WHITE,
                            );
                        });
                        if !body.is_empty() {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(body)
                                    .size(12.0)
                                    .color(theme::fg_secondary()),
                            );
                        }
                        ui.add_space(5.0);
                    } else {
                        let (subject, body) = format::split_message(&details.body);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(subject)
                                    .size(15.0)
                                    .strong()
                                    .color(theme::fg_bright()),
                            );
                            if is_head {
                                chip_label(ui, "HEAD", theme::accent_soft(), theme::accent(), Color32::WHITE);
                            }
                            if details.parents.len() > 1 {
                                chip_label(
                                    ui,
                                    "合并提交",
                                    Color32::from_rgba_unmultiplied(0xb4, 0x8c, 0xf0, 40),
                                    theme::purple(),
                                    theme::chip_merge_fg(),
                                );
                            }
                        });
                        if !body.is_empty() {
                            ui.add_space(3.0);
                            ui.label(
                                RichText::new(body)
                                    .size(12.5)
                                    .color(theme::fg_secondary()),
                            );
                        }
                        ui.add_space(7.0);
                        meta_row(ui, "提交", |ui| {
                            ui.label(
                                RichText::new(&details.hash)
                                    .font(FontId::new(11.5, FontFamily::Monospace))
                                    .color(theme::fg_secondary()),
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
                                .color(theme::fg_primary()),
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
                            ui.label(RichText::new(text).size(12.0).color(theme::fg_primary()));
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
                                    .color(theme::fg_secondary()),
                                );
                            });
                        }
                        meta_row(ui, "父提交", |ui| {
                            if details.parents.is_empty() {
                                ui.label(
                                    RichText::new("（根提交，没有父提交）")
                                        .size(11.5)
                                        .color(theme::fg_muted()),
                                );
                            }
                            for parent in &details.parents {
                                let short = format::short_hash(parent);
                                let button = egui::Button::new(
                                    RichText::new(short)
                                        .font(FontId::new(11.5, FontFamily::Monospace))
                                        .color(theme::accent()),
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
            self.ensure_all_diff(ctx);
            let current_key = format!("{}:{}", details.hash, self.reload_counter);
            let fresh = self
                .all_diff_cache
                .as_ref()
                .filter(|(cached, _)| cached == &current_key);
            let ready = fresh.map(|(_, diff)| !diff.rows.is_empty()).unwrap_or(false);
            if details.file_changes.is_empty() {
                ui.add_space(22.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("没有文件更改").size(12.0).color(theme::fg_muted()));
                });
            } else if fresh.is_none() {
                ui.add_space(16.0);
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("正在后台加载合并差异，可先点击下方文件标签查看…")
                            .size(12.0)
                            .color(theme::fg_secondary()),
                    );
                });
            } else if !ready {
                ui.add_space(22.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("没有可显示的文本差异")
                            .size(12.0)
                            .color(theme::fg_muted()),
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
                                .color(theme::fg_muted()),
                            );
                        });
                }
                if let Some((_, diff)) = fresh {
                    render_all_diffs(
                        ui,
                        diff,
                        &statuses,
                        uncommitted,
                        idle,
                        self.side_by_side,
                        self.ui_key,
                        &mut acts,
                    );
                }
            }
        }


        // ---- 应用动作 ----
        self.apply_detail_actions(acts, ctx);
    }

    /// 应用提交详情与文件右键动作，供更改面板和文件树面板共用
    ///
    /// # 参数
    /// - `acts`：待执行的动作列表
    /// - `ctx`：egui 上下文
    fn apply_detail_actions(&mut self, acts: Vec<DetailAction>, ctx: &egui::Context) {
        for act in acts {
            if self.apply_detail_tab_action(&act) {
                continue;
            }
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
                DetailAction::CopyHash => {
                    if let Some(hash) = self.details.as_ref().map(|d| d.hash.clone()) {
                        ctx.copy_text(hash.clone());
                        self.set_toast(format!("已复制提交哈希 {}", format::short_hash(&hash)), false);
                    }
                }
                DetailAction::ResolveConflict(path) => self.open_conflict_editor(Some(&path)),
                DetailAction::EditFile(path) => {
                    self.open_file_editor(&path);
                    ctx.request_repaint();
                }
                DetailAction::SaveEditor => self.save_active_editor(ctx),
                DetailAction::CloseEditor => {
                    self.close_active_editor();
                    ctx.request_repaint();
                }
                _ => {}
            }
        }
    }

    /// 处理更改详情标签页的开关与切换动作
    ///
    /// # 参数
    /// - `act`：待检查的动作
    ///
    /// # 返回值
    /// 动作属于标签页管理并已执行时为 true
    fn apply_detail_tab_action(&mut self, act: &DetailAction) -> bool {
        match act {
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
                open_detail_tab(&mut self.tabs, &mut self.selected_file, &paths, *index);
                self.reveal_tab = true;
            }
            DetailAction::CloseTab(index) => {
                close_detail_tab(&mut self.tabs, &mut self.selected_file, *index);
            }
            DetailAction::CloseOtherTabs(index) => {
                close_other_detail_tabs(&mut self.tabs, &mut self.selected_file, *index);
                self.reveal_tab = true;
            }
            DetailAction::CloseAllTabs => {
                self.tabs.clear();
                self.selected_file = None;
            }
            _ => return false,
        }
        true
    }

    /// 绘制右侧面板的页面标签栏
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `details`：当前提交详情
    /// - `statuses`：工作区改动状态
    /// - `uncommitted`：是否未提交快照
    /// - `active`：当前标签序号
    /// - `reveal`：是否把当前标签滚动到可见区域
    /// - `acts`：收集用户动作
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
            .fill(theme::bg_panel())
            .inner_margin(Margin {
                left: 8,
                right: 8,
                top: 3,
                bottom: 0,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.scope(|ui| {
                    // 仅横向的标签栏：普通鼠标滚轮横向滚动标签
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
                                        "{full_path}\n{letter}{stats}"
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
                                    let editable = uncommitted && change.kind != 'D';
                                    response.context_menu(|ui| {
                                        ui.set_min_width(180.0);
                                        if editable {
                                            if ui.button("编辑文件").clicked() {
                                                acts.push(DetailAction::EditFile(path.clone()));
                                                ui.close();
                                            }
                                            if scm.is_some() {
                                                ui.separator();
                                            }
                                        }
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

    /// 绘制单个改动文件标签页
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `details`：当前提交详情
    /// - `index`：文件序号
    /// - `statuses`：工作区改动状态
    /// - `uncommitted`：是否未提交快照
    /// - `idle`：是否没有待处理任务
    /// - `acts`：收集用户动作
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
        let editor_index = if uncommitted && change.kind != 'D' {
            self.editors.iter().position(|editor| editor.path == path)
        } else {
            None
        };
        let editor_dirty = editor_index
            .and_then(|slot| self.editors.get(slot))
            .map(|editor| editor.dirty())
            .unwrap_or(false);
        egui::Frame::NONE
            .fill(theme::bg_root())
            .inner_margin(Margin::symmetric(12, 5))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    paint_change_badge(ui, badge_colour, badge_letter);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&title)
                                .font(FontId::new(11.5, FontFamily::Monospace))
                                .color(theme::fg_primary()),
                        )
                        .truncate(),
                    );
                    if let (Some(add), Some(del)) = (change.additions, change.deletions) {
                        ui.label(
                            RichText::new(format!("+{add}"))
                                .size(11.0)
                                .color(theme::diff_add_fg()),
                        );
                        ui.label(
                            RichText::new(format!("-{del}"))
                                .size(11.0)
                                .color(theme::diff_del_fg()),
                        );
                    }
                    if editor_index.is_some() && editor_dirty {
                        ui.label(
                            RichText::new("● 未保存")
                                .size(11.0)
                                .color(theme::yellow()),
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
                                if editor_index.is_some() {
                                    if ui
                                        .add_enabled(
                                            idle && editor_dirty,
                                            egui::Button::new("保存").small(),
                                        )
                            .on_hover_text("保存（Ctrl+S）")
                            .clicked()
                                    {
                                        acts.push(DetailAction::SaveEditor);
                                    }
                                    let label = if editor_dirty { "放弃修改" } else { "关闭编辑" };
                                    if ui.add(egui::Button::new(label).small()).clicked() {
                                        acts.push(DetailAction::CloseEditor);
                                    }
                                } else if change.kind != 'D'
                                    && ui
                                        .add(egui::Button::new("编辑").small())
                                        .clicked()
                                {
                                    acts.push(DetailAction::EditFile(path.clone()));
                                }
                            });
                        }
                    }
                });
            });
        if let Some(slot) = editor_index {
            self.render_file_editor(ui, slot, editor_dirty, idle, acts);
            return;
        }
        self.ensure_diff();
        let has_diff = self
            .diff_cache
            .as_ref()
            .map(|(_, lines)| !lines.is_empty())
            .unwrap_or(false);
        let salt = (self.ui_key, details.hash.as_str(), index);
        if !has_diff {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("没有可显示的文本差异")
                        .size(12.0)
                        .color(theme::fg_muted()),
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

    /// 绘制未提交文件的文本编辑区与保存提示行
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `index`：编辑缓冲区序号
    /// - `dirty`：是否有未保存修改
    /// - `idle`：是否没有后台任务
    /// - `acts`：收集用户动作
    fn render_file_editor(
        &mut self,
        ui: &mut Ui,
        index: usize,
        dirty: bool,
        idle: bool,
        acts: &mut Vec<DetailAction>,
    ) {
        let save_shortcut =
            ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::S));
        if save_shortcut {
            if idle && dirty {
                acts.push(DetailAction::SaveEditor);
            } else if !idle {
                self.set_toast("有操作正在执行，请稍候再保存".to_string(), true);
            }
        }
        let Some(editor) = self.editors.get(index) else { return };
        let error = editor.error.clone();
        let path = editor.path.clone();
        egui::Frame::NONE
            .fill(theme::bg_panel_alt())
            .inner_margin(Margin::symmetric(12, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if let Some(message) = &error {
                        ui.label(RichText::new(message).size(11.5).color(theme::red()));
                    } else if dirty {
                        ui.label(
                            RichText::new("● 有未保存的修改")
                                .size(11.5)
                                .color(theme::yellow()),
                        );
                        ui.label(
                            RichText::new("按 Ctrl+S 或点击“保存”写回工作区")
                                .size(11.5)
                                .color(theme::fg_muted()),
                        );
                    } else {
                        ui.label(
                            RichText::new(
                                "直接编辑工作区文件：修改后按 Ctrl+S 或点击“保存”写回，保存后自动刷新差异",
                            )
                            .size(11.5)
                            .color(theme::fg_muted()),
                        );
                    }
                });
            });
        let scroll_salt = (self.ui_key, "file_editor", path);
        let Some(editor) = self.editors.get_mut(index) else { return };
        egui::Frame::NONE
            .fill(theme::bg_panel())
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt(scroll_salt)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let response = ui.add(
                            egui::TextEdit::multiline(&mut editor.text)
                                .code_editor()
                                .desired_width(f32::INFINITY)
                                .desired_rows(20)
                                .hint_text("空文件"),
                        );
                        if editor.focus_pending {
                            response.request_focus();
                            editor.focus_pending = false;
                        }
                    });
            });
    }

    /// 没有打开仓库时绘制欢迎页
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `ctx`：egui 上下文
    fn welcome(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let mut open = false;
        let mut clone = false;
        let mut init = false;
        let mut picked: Option<String> = None;
        let recent = self.recent.clone();
        let busy = self
            .opening
            .as_ref()
            .map(|opening| format!("正在加载仓库 {}…", opening.label))
            .or_else(|| {
                self.busy
                    .as_ref()
                    .map(|job| format!("{}…", job.label))
            });
        let available = ui.available_rect_before_wrap();
        let col_rect = welcome_column_rect(available);
        let col_w = col_rect.width();
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(col_rect)
                .layout(Layout::top_down(Align::Min)),
            |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Git Graph Studio")
                        .size(28.0)
                        .strong()
                        .color(theme::fg_bright()),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("打开或克隆一个 Git 仓库开始工作")
                        .size(13.0)
                        .color(theme::fg_secondary()),
                );
                ui.add_space(26.0);
                let (row_rect, _) =
                    ui.allocate_exact_size(Vec2::new(col_w, 84.0), Sense::hover());
                let gap = 16.0;
                let card_w = ((row_rect.width() - gap * 2.0) / 3.0).floor();
                let cards = [
                    ("打开仓库", "选择本地目录（Ctrl+O）", true),
                    ("克隆仓库", "从远程地址克隆", false),
                    ("新建仓库", "初始化本地空仓库", false),
                ];
                for (index, (title, subtitle, primary)) in cards.iter().enumerate() {
                    let x0 = row_rect.left() + (card_w + gap) * index as f32;
                    let card_rect =
                        Rect::from_min_size(Pos2::new(x0, row_rect.top()), Vec2::new(card_w, 84.0));
                    if paint_welcome_action_card(ui, index, card_rect, title, subtitle, *primary) {
                        match index {
                            0 => open = true,
                            1 => clone = true,
                            _ => init = true,
                        }
                    }
                }
                ui.add_space(12.0);
                let (busy_rect, _) =
                    ui.allocate_exact_size(Vec2::new(col_w, 20.0), Sense::hover());
                if let Some(text) = &busy {
                    let mut strip = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(busy_rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    strip.spacing_mut().item_spacing.x = 6.0;
                    strip.spinner();
                    strip.label(RichText::new(text).size(12.0).color(theme::accent()));
                }
                ui.add_space(22.0);
                ui.label(
                    RichText::new("最近打开")
                        .size(12.5)
                        .strong()
                        .color(theme::fg_secondary()),
                );
                ui.add_space(10.0);
                let items: Vec<&String> = recent.iter().take(5).collect();
                if items.is_empty() {
                    let (empty_rect, _) =
                        ui.allocate_exact_size(Vec2::new(col_w, 44.0), Sense::hover());
                    ui.painter().rect(
                        empty_rect,
                        CornerRadius::same(6),
                        theme::bg_card(),
                        Stroke::new(1.0, theme::border_soft()),
                        egui::StrokeKind::Inside,
                    );
                    ui.painter().text(
                        Pos2::new(empty_rect.left() + 14.0, empty_rect.center().y),
                        Align2::LEFT_CENTER,
                        "暂无最近打开记录",
                        FontId::new(12.0, FontFamily::Proportional),
                        theme::fg_muted(),
                    );
                } else {
                    for (index, path) in items.iter().enumerate() {
                        if index > 0 {
                            ui.add_space(6.0);
                        }
                        if paint_welcome_recent_item(ui, index, path, col_w) {
                            picked = Some((*path).clone());
                        }
                    }
                }
            },
        );
        if open {
            self.open_repo_dialog(ctx);
        }
        if clone {
            self.modal = Some(Modal::Clone {
                url: String::new(),
                dir: String::new(),
                error: String::new(),
            });
        }
        if init {
            self.modal = Some(Modal::Init {
                dir: String::new(),
                error: String::new(),
            });
        }
        if let Some(path) = picked {
            self.open_repo(Path::new(&path), ctx, true);
        }
    }

    /// 绘制关于弹窗，快捷键与操作说明按两列网格对齐
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn show_about_modal(&mut self, ctx: &egui::Context) {
        let mut close = false;
        let resp = egui::Modal::new(Id::new("ggs_about")).show(ctx, |ui| {
            ui.set_min_width(480.0);
            ui.label(
                RichText::new("Git Graph Studio")
                    .size(18.0)
                    .strong()
                    .color(theme::fg_primary()),
            );
            ui.add_space(2.0);
            ui.label(
                RichText::new("轻量级 Git 桌面客户端")
                    .size(12.5)
                    .color(theme::fg_muted()),
            );
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);
            ui.label(
                RichText::new("常用操作")
                    .size(12.5)
                    .strong()
                    .color(theme::fg_primary()),
            );
            ui.add_space(4.0);
            egui::Frame::NONE
                .fill(theme::bg_card())
                .stroke(Stroke::new(1.0, theme::border_soft()))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_min_width(452.0);
                    egui::Grid::new("about_shortcuts_grid")
                        .num_columns(2)
                        .spacing([20.0, 8.0])
                        .show(ui, |ui| {
                            for (key, desc) in [
                                ("F5", "刷新仓库"),
                                ("Ctrl+O", "打开仓库（新标签页）"),
                                ("Ctrl+W", "关闭当前仓库标签"),
                                ("Ctrl+F", "聚焦搜索框，Esc 清空"),
                                ("Ctrl+S", "保存正在编辑的文件"),
                                ("双击分支", "检出分支"),
                                ("右键分支", "合并、变基、重命名、删除"),
                                ("右键提交", "新建分支、标签、拣选、回退、重置"),
                                ("右键文件", "暂存、取消暂存、放弃更改"),
                                ("拖动分隔条", "调整两侧面板宽度"),
                                ("拖动标签", "合并到其它分组或拆分为独立面板"),
                            ] {
                                ui.add_sized(
                                    [76.0, 18.0],
                                    egui::Label::new(
                                        RichText::new(key).size(12.5).color(theme::fg_primary()),
                                    ),
                                );
                                ui.label(RichText::new(desc).size(12.5).color(theme::fg_secondary()));
                                ui.end_row();
                            }
                        });
                });
            ui.add_space(12.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(egui::Button::new("关闭").min_size(Vec2::new(64.0, 28.0)))
                    .clicked()
                {
                    close = true;
                }
            });
        });
        if close || resp.should_close() {
            self.about = false;
        }
    }

    /// 绘制当前模态弹窗
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn show_modal(&mut self, ctx: &egui::Context) {
        if self.about {
            self.show_about_modal(ctx);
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
                            .color(theme::fg_bright()),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(message_text)
                            .size(12.5)
                            .color(theme::fg_secondary()),
                    );
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        if ui.add(secondary_dialog_button("取消")).clicked() {
                            cancelled = true;
                            ui.close();
                        }
                        let fill = if danger {
                            theme::red().gamma_multiply(0.8)
                        } else {
                            theme::accent_soft()
                        };
                        if ui
                            .add(
                                egui::Button::new(RichText::new(confirm_text).color(Color32::WHITE))
                                    .fill(fill)
                                    .min_size(Vec2::new(88.0, 30.0)),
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
            Modal::CloseEditor { path, from_viewer } => {
                let mut confirmed = false;
                let mut cancelled = false;
                let path_text = path.clone();
                let resp = egui::Modal::new(Id::new("ggs_close_editor")).show(ctx, |ui| {
                    ui.set_min_width(380.0);
                    ui.set_max_width(480.0);
                    ui.label(
                        RichText::new("关闭编辑")
                            .size(15.0)
                            .strong()
                            .color(theme::fg_bright()),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!(
                            "{} 有未保存的修改，关闭编辑后这些修改会丢失。",
                            path_text
                        ))
                        .size(12.5)
                        .color(theme::fg_secondary()),
                    );
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        if ui.add(secondary_dialog_button("取消")).clicked() {
                            cancelled = true;
                            ui.close();
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("放弃修改并关闭").color(Color32::WHITE),
                                )
                                .fill(theme::red().gamma_multiply(0.8))
                                .min_size(Vec2::new(88.0, 30.0)),
                            )
                            .clicked()
                        {
                            confirmed = true;
                            ui.close();
                        }
                    });
                });
                if confirmed {
                    if from_viewer {
                        self.remove_viewer(&path);
                    } else {
                        self.editors.retain(|editor| editor.path != path);
                    }
                    self.set_toast(format!("已关闭对 {path} 的编辑"), false);
                    ctx.request_repaint();
                } else if !(cancelled || resp.should_close()) {
                    self.modal = Some(Modal::CloseEditor { path, from_viewer });
                }
            }
            Modal::CommitMessage {
                hash,
                short,
                mut message,
                error,
            } => {
                let mut confirmed = false;
                let mut cancelled = false;
                let short_text = short.clone();
                let error_text = error.clone();
                let resp = egui::Modal::new(Id::new("ggs_commit_message")).show(ctx, |ui| {
                    ui.set_min_width(520.0);
                    ui.set_max_width(680.0);
                    ui.label(
                        RichText::new(format!("更改提交信息 {short_text}"))
                            .size(15.0)
                            .strong()
                            .color(theme::fg_bright()),
                    );
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(
                            "第一行是提交标题，空行之后是正文；保存后会重写该提交及其后代的哈希，文件内容保持不变",
                        )
                        .size(11.5)
                        .color(theme::fg_muted()),
                    );
                    ui.add_space(8.0);
                    ui.add(
                        egui::TextEdit::multiline(&mut message)
                            .margin(Margin::symmetric(8, 6))
                            .desired_rows(8)
                            .desired_width(f32::INFINITY)
                            .font(FontId::new(12.5, FontFamily::Monospace)),
                    );
                    if !error_text.is_empty() {
                        ui.add_space(4.0);
                        ui.label(RichText::new(&error_text).size(12.0).color(theme::red()));
                    }
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        if ui.add(secondary_dialog_button("取消")).clicked() {
                            cancelled = true;
                            ui.close();
                        }
                        if ui.add(primary_dialog_button("保存")).clicked() {
                            confirmed = true;
                            ui.close();
                        }
                    });
                });
                if confirmed {
                    if let Err(message_error) =
                        self.apply_commit_message_edit(&hash, message.clone(), ctx)
                    {
                        self.modal = Some(Modal::CommitMessage {
                            hash,
                            short,
                            message,
                            error: message_error,
                        });
                    }
                } else if !(cancelled || resp.should_close()) {
                    self.modal = Some(Modal::CommitMessage {
                        hash,
                        short,
                        message,
                        error,
                    });
                }
            }
            Modal::Input {
                title,
                hint,
                mut value,
                mut message,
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
                    ui.set_min_width(440.0);
                    ui.set_max_width(560.0);
                    ui.label(
                        RichText::new(title_text)
                            .size(15.5)
                            .strong()
                            .color(theme::fg_bright()),
                    );
                    ui.add_space(8.0);
                    let edit = ui.add(form_text_edit(
                        egui::TextEdit::singleline(&mut value)
                            .hint_text(hint_text)
                            .desired_width(f32::INFINITY),
                    ));
                    if edit.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        confirmed = true;
                    }
                    if matches!(kind, InputKind::Branch) {
                        ui.add_space(4.0);
                        ui.checkbox(&mut checkout, "创建后立即检出");
                    }
                    if matches!(kind, InputKind::Tag) {
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new("标签说明（可选；填写后创建附注标签）")
                                .size(12.0)
                                .color(theme::fg_secondary()),
                        );
                        ui.add_space(3.0);
                        ui.add(
                            egui::TextEdit::multiline(&mut message)
                                .margin(Margin::symmetric(8, 6))
                                .hint_text("例如：发布 0.3.0，包含新功能与问题修复")
                                .desired_rows(3)
                                .desired_width(f32::INFINITY),
                        );
                    }
                    if !error_text.is_empty() {
                        ui.add_space(4.0);
                        ui.label(RichText::new(&error_text).color(theme::red()).size(12.0));
                    }
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        if ui.add(secondary_dialog_button("取消")).clicked() {
                            cancelled = true;
                            ui.close();
                        }
                        if ui.add(primary_dialog_button("确定")).clicked() {
                            confirmed = true;
                            ui.close();
                        }
                    });
                });
                if confirmed {
                    let name = value.trim().to_string();
                    if let Err(error) = validate_ref_name(&name) {
                        self.modal = Some(Modal::Input {
                            title,
                            hint,
                            value,
                            message,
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
                            let label = if message.trim().is_empty() {
                                "新建标签"
                            } else {
                                "新建附注标签"
                            };
                            self.start_op(
                                Op::CreateTag {
                                    name,
                                    at,
                                    message: message.trim().to_string(),
                                },
                                label,
                                ctx,
                            );
                        }
                    }
                } else if !(cancelled || resp.should_close()) {
                    self.modal = Some(Modal::Input {
                        title,
                        hint,
                        value,
                        message,
                        at,
                        kind,
                        error,
                        checkout,
                    });
                }
            }
            Modal::Clone {
                mut url,
                mut dir,
                error,
            } => {
                let mut confirmed = false;
                let mut cancelled = false;
                let error_text = error.clone();
                let resp = egui::Modal::new(Id::new("ggs_clone")).show(ctx, |ui| {
                    ui.set_min_width(520.0);
                    ui.set_max_width(640.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(
                        RichText::new("克隆仓库")
                            .size(16.0)
                            .strong()
                            .color(theme::fg_bright()),
                    );
                    ui.add_space(12.0);
                    ui.label(RichText::new("仓库地址").size(12.5).color(theme::fg_secondary()));
                    ui.add_space(5.0);
                    ui.add(form_text_edit(
                        egui::TextEdit::singleline(&mut url)
                            .hint_text("https://github.com/user/repo.git 或 git@github.com:user/repo.git")
                            .desired_width(f32::INFINITY),
                    ));
                    ui.add_space(12.0);
                    ui.label(RichText::new("克隆到目录").size(12.5).color(theme::fg_secondary()));
                    ui.add_space(5.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let button_w = 108.0;
                        let edit_w = (ui.available_width() - button_w - 8.0).max(120.0);
                        ui.add(form_text_edit(
                            egui::TextEdit::singleline(&mut dir)
                                .hint_text("留空则使用用户目录/仓库名")
                                .desired_width(edit_w),
                        ));
                        if ui
                            .add(
                                egui::Button::new("选择位置…")
                                    .min_size(Vec2::new(button_w, 28.0)),
                            )
                            .clicked()
                        {
                            if let Some(folder) = rfd::FileDialog::new()
                                .set_title("选择克隆位置")
                                .pick_folder()
                            {
                                dir = match repo_name_from_url(&url) {
                                    Some(name) => folder.join(name).to_string_lossy().to_string(),
                                    None => folder.to_string_lossy().to_string(),
                                };
                            }
                        }
                    });
                    if let Ok(preview) = prepare_clone_target(&url, &dir) {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!("目标：{}", preview.1.display()))
                                .size(11.5)
                                .color(theme::fg_muted()),
                        );
                    }
                    if !error_text.is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new(&error_text).size(12.0).color(theme::red()));
                    }
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        if ui.add(secondary_dialog_button("取消")).clicked() {
                            cancelled = true;
                            ui.close();
                        }
                        if ui.add(primary_dialog_button("克隆")).clicked() {
                            confirmed = true;
                            ui.close();
                        }
                    });
                });
                if confirmed {
                    match prepare_clone_target(&url, &dir) {
                        Ok((url, target)) => {
                            if self.busy.is_some() {
                                self.modal = Some(Modal::Clone {
                                    url,
                                    dir: dir.clone(),
                                    error: "有操作正在执行，请稍候再试".to_string(),
                                });
                            } else {
                                self.start_clone(url, target, ctx);
                            }
                        }
                        Err(message_error) => {
                            self.modal = Some(Modal::Clone {
                                url,
                                dir,
                                error: message_error,
                            });
                        }
                    }
                } else if !(cancelled || resp.should_close()) {
                    self.modal = Some(Modal::Clone { url, dir, error });
                }
            }
            Modal::Init { mut dir, error } => {
                let mut confirmed = false;
                let mut cancelled = false;
                let error_text = error.clone();
                let resp = egui::Modal::new(Id::new("ggs_init")).show(ctx, |ui| {
                    ui.set_min_width(520.0);
                    ui.set_max_width(620.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(
                        RichText::new("初始化新仓库")
                            .size(16.0)
                            .strong()
                            .color(theme::fg_bright()),
                    );
                    ui.add_space(12.0);
                    ui.label(RichText::new("仓库目录").size(12.5).color(theme::fg_secondary()));
                    ui.add_space(5.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let button_w = 108.0;
                        let edit_w = (ui.available_width() - button_w - 8.0).max(120.0);
                        ui.add(form_text_edit(
                            egui::TextEdit::singleline(&mut dir)
                                .hint_text("例如 C:\\code\\my-project")
                                .desired_width(edit_w),
                        ));
                        if ui
                            .add(
                                egui::Button::new("选择目录…")
                                    .min_size(Vec2::new(button_w, 28.0)),
                            )
                            .clicked()
                        {
                            if let Some(folder) = rfd::FileDialog::new()
                                .set_title("选择新仓库所在目录")
                                .pick_folder()
                            {
                                dir = folder.to_string_lossy().to_string();
                            }
                        }
                    });
                    if !error_text.is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new(&error_text).size(12.0).color(theme::red()));
                    }
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        if ui.add(secondary_dialog_button("取消")).clicked() {
                            cancelled = true;
                            ui.close();
                        }
                        if ui.add(primary_dialog_button("初始化")).clicked() {
                            confirmed = true;
                            ui.close();
                        }
                    });
                });
                if confirmed {
                    let target = PathBuf::from(dir.trim());
                    if dir.trim().is_empty() {
                        self.modal = Some(Modal::Init {
                            dir,
                            error: "请填写仓库目录".to_string(),
                        });
                    } else {
                        match init_repository(&target) {
                            Ok(()) => {
                                // 已有仓库时仅记录请求，由顶层另开标签打开新仓库
                                self.open_repo(&target, ctx, true);
                            }
                            Err(message_error) => {
                                self.modal = Some(Modal::Init {
                                    dir,
                                    error: message_error,
                                });
                            }
                        }
                    }
                } else if !(cancelled || resp.should_close()) {
                    self.modal = Some(Modal::Init { dir, error });
                }
            }
            Modal::Rename { old, mut value, error } => {
                let mut confirmed = false;
                let mut cancelled = false;
                let error_text = error.clone();
                let old_text = old.clone();
                let resp = egui::Modal::new(Id::new("ggs_rename_branch")).show(ctx, |ui| {
                    ui.set_min_width(460.0);
                    ui.set_max_width(560.0);
                    ui.label(
                        RichText::new("重命名分支")
                            .size(15.5)
                            .strong()
                            .color(theme::fg_bright()),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(format!("把本地分支 {old_text} 重命名为："))
                            .size(12.5)
                            .color(theme::fg_secondary()),
                    );
                    ui.add_space(6.0);
                    let edit = ui.add(form_text_edit(
                        egui::TextEdit::singleline(&mut value)
                            .hint_text("新的分支名称，例如 feature/login")
                            .desired_width(f32::INFINITY),
                    ));
                    if edit.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        confirmed = true;
                    }
                    if !error_text.is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new(&error_text).size(12.0).color(theme::red()));
                    }
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        if ui.add(secondary_dialog_button("取消")).clicked() {
                            cancelled = true;
                            ui.close();
                        }
                        if ui.add(primary_dialog_button("重命名")).clicked() {
                            confirmed = true;
                            ui.close();
                        }
                    });
                });
                if confirmed {
                    let new = value.trim().to_string();
                    let invalid = validate_ref_name(&new).err().or_else(|| {
                        if new == old {
                            Some("新名称与原名称相同".to_string())
                        } else {
                            None
                        }
                    });
                    if let Some(error) = invalid {
                        self.modal = Some(Modal::Rename { old, value, error });
                    } else {
                        self.start_op(
                            Op::RenameBranch { old, new },
                            "重命名分支",
                            ctx,
                        );
                    }
                } else if !(cancelled || resp.should_close()) {
                    self.modal = Some(Modal::Rename { old, value, error });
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
                            .color(theme::fg_bright()),
                    );
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(format!(
                            "将基准 {base_short}「{base_text}」之后的提交按下面的顺序重放到它之上（旧的在前）；squash / fixup 会合并到它上面最近的保留提交。"
                        ))
                        .size(11.5)
                        .color(theme::fg_muted()),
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
                                        theme::bg_panel_alt()
                                    } else {
                                        theme::bg_panel()
                                    })
                                    .corner_radius(4)
                                    .inner_margin(Margin::symmetric(6, 4))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(format!("{:>2}", index + 1))
                                                    .font(FontId::new(11.0, FontFamily::Monospace))
                                                    .color(theme::fg_muted()),
                                            );
                                            if ui
                                                .add_enabled(
                                                    index > 0,
                                                    egui::Button::new("↑").min_size(Vec2::new(26.0, 28.0)),
                                                )
                                                .on_hover_text("上移（更早执行）")
                                                .clicked()
                                            {
                                                move_row = Some((index, index - 1));
                                            }
                                            if ui
                                                .add_enabled(
                                                    index + 1 < count,
                                                    egui::Button::new("↓").min_size(Vec2::new(26.0, 28.0)),
                                                )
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
                                                    .color(theme::fg_secondary()),
                                            )
                                            .on_hover_text(format!(
                                                "{}\n作者：{}\n{}",
                                                item.subject, item.author, item.hash
                                            ));
                                            let fg = if item.action == RebaseAction::Drop {
                                                theme::fg_muted()
                                            } else {
                                                theme::fg_primary()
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
                        ui.label(RichText::new(&error).size(12.0).color(theme::red()));
                    }
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        if ui.add(secondary_dialog_button("取消")).clicked() {
                            cancelled = true;
                            ui.close();
                        }
                        if ui
                            .add(egui::Button::new("全部重置为保留").min_size(Vec2::new(0.0, 30.0)))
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
                                    primary_dialog_button("开始 rebase"),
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

    /// 绘制提示消息
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some(toast) = &self.toast else { return };
        let (fill, stroke, fg) = if toast.error {
            (
                theme::toast_err_bg(),
                theme::red(),
                theme::toast_err_fg(),
            )
        } else {
            (
                theme::toast_ok_bg(),
                theme::green(),
                theme::toast_ok_fg(),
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
                        ui.label(RichText::new(&toast.text).color(fg).size(12.5));
                    });
            });
    }

    /// 绘制当前仓库的工具栏、侧栏、提交图与右侧面板
    ///
    /// # 参数
    /// - `ui`：当前界面
    fn ui(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();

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
        if self.busy.is_some() || self.opening.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        if self.session.is_some() {
            egui::Panel::top(Id::new("ggs_toolbar"))
                .frame(
                    egui::Frame::NONE
                        .fill(theme::bg_panel_alt())
                        .inner_margin(Margin::symmetric(10, 8))
                        .stroke(Stroke::new(1.0, theme::border_soft())),
                )
                .show(ui, |ui| self.toolbar(ui, &ctx));

            if self.compare_base.is_some() || self.compare.is_some() {
                egui::Panel::top(Id::new("ggs_compare_bar")).show(ui, |ui| {
                    self.compare_bar(ui, &ctx);
                });
            }

            egui::Panel::bottom(Id::new("ggs_status_bar"))
                .frame(
                    egui::Frame::NONE
                        .fill(theme::bg_root())
                        .inner_margin(Margin::symmetric(8, 4)),
                )
                .show(ui, |ui| self.status_bar(ui));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(theme::bg_root()))
            .show(ui, |ui| {
                if self.session.is_some() {
                    self.panel_area(ui, &ctx);
                } else {
                    self.welcome(ui, &ctx);
                }
            });

        self.show_modal(&ctx);
        self.show_conflict_editor(&ctx);
        self.show_credentials(&ctx);
        self.show_branch_manager(&ctx);
        self.show_remote_prompt(&ctx);
        self.show_push_target_prompt(&ctx);
        self.show_pull_diverged_prompt(&ctx);
        self.show_upstream_pull_prompt(&ctx);
        self.show_pull_from_prompt(&ctx);
        self.show_toast(&ctx);
    }

    /// 按停靠布局绘制仓库、文件、提交图与更改面板
    ///
    /// # 参数
    /// - `ui`：工作区中央内容区
    /// - `ctx`：egui 上下文
    ///
    /// # 说明
    /// 面板按分割树排布，相邻面板之间是共享分隔条，拖动分隔条时两侧一起调整尺寸
    /// 拖动标签页到其它标签组中央并入该组，拖到面板边缘拆分为独立标签组
    /// 布局变化在鼠标松开后写入配置文件
    fn panel_area(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let (area, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        if area.width() < 64.0 || area.height() < 64.0 {
            return;
        }
        let mut layout = self
            .dock_layout
            .take()
            .unwrap_or_else(|| dock::DockLayout::default_for(area));
        // 已保存布局首次加载时把文件面板并入仓库标签组、文件内容页并入更改标签组
        if layout.ensure_view(dock::PanelId::Files, dock::PanelId::Sidebar) {
            self.layout_dirty = true;
        }
        if layout.ensure_view(dock::PanelId::FileView, dock::PanelId::Details) {
            self.layout_dirty = true;
        }
        if self.show_cmd_log {
            if layout.ensure_docked_below(dock::PanelId::CmdLog, dock::PanelId::Graph) {
                self.layout_dirty = true;
            }
            if self.cmd_log_reveal {
                self.cmd_log_reveal = false;
                if layout.activate_view(dock::PanelId::CmdLog) {
                    self.layout_dirty = true;
                }
            }
        }
        if self.file_viewer_reveal {
            self.file_viewer_reveal = false;
            if !self.file_viewers.is_empty() && layout.activate_view(dock::PanelId::FileView) {
                self.layout_dirty = true;
            }
        }
        let mut drag = self.dock_drag.take();
        let has_repo = self.session.is_some();
        let details_shown = has_repo && self.show_details;
        let files_shown = has_repo && self.show_files;
        let file_view_shown = has_repo && !self.file_viewers.is_empty();
        let cmd_log_shown = has_repo && self.show_cmd_log;
        let visible = move |view: dock::PanelId| match view {
            dock::PanelId::Sidebar | dock::PanelId::Graph => has_repo,
            dock::PanelId::Details => details_shown,
            dock::PanelId::Files => files_shown,
            dock::PanelId::FileView => file_view_shown,
            dock::PanelId::CmdLog => cmd_log_shown,
        };
        let title_of = |view: dock::PanelId| view.title().to_owned();
        // 面板不再相互重叠，滚动由各面板内部的滚动区按悬停自行处理
        let mut content = |ui: &mut Ui, view: dock::PanelId| match view {
            dock::PanelId::Sidebar => self.sidebar(ui, ctx),
            dock::PanelId::Files => self.files_panel(ui, ctx),
            dock::PanelId::Graph => self.graph_panel(ui, ctx),
            dock::PanelId::Details => self.details_panel(ui, ctx),
            dock::PanelId::FileView => self.file_view_panel(ui),
            dock::PanelId::CmdLog => self.cmd_log_panel(ui),
        };
        let changed = dock::show_dock(
            ui,
            &mut layout,
            area,
            &visible,
            &title_of,
            &mut drag,
            &mut content,
        );
        self.dock_layout = Some(layout);
        self.dock_drag = drag;
        if changed {
            self.layout_dirty = true;
        }
        if self.layout_dirty && !ui.input(|i| i.pointer.any_down()) {
            self.layout_dirty = false;
            self.save_config();
        }
    }

    /// 绘制提交图面板内容并处理提交行触发的动作
    ///
    /// # 参数
    /// - `ui`：提交图面板内容区
    /// - `ctx`：egui 上下文
    fn graph_panel(&mut self, ui: &mut Ui, ctx: &egui::Context) {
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
                self.ui_key,
                &mut actions,
            );
        }
        for action in actions {
            self.apply_graph_action(action, ctx);
        }
    }

    /// 绘制仓库文件目录树面板
    ///
    /// # 参数
    /// - `ui`：文件面板内容区
    /// - `ctx`：egui 上下文
    fn files_panel(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        if self.session.is_none() {
            return;
        }
        let mut actions: Vec<TreeAction> = Vec::new();
        self.files_panel_header(ui, &mut actions);

        let mut status_map: HashMap<&str, &repo::ScmChange> = HashMap::new();
        let mut dirty_dirs: HashSet<String> = HashSet::new();
        if let Some(session) = &self.session {
            for scm in &session.status {
                status_map.insert(scm.path.as_str(), scm);
                let mut parent = scm.path.rsplit_once('/').map(|(dir, _)| dir);
                while let Some(dir) = parent {
                    dirty_dirs.insert(dir.to_string());
                    parent = dir.rsplit_once('/').map(|(up, _)| up);
                }
            }
        }

        let rows = self.file_tree.visible_rows();
        if rows.is_empty() {
            let text = if self.file_tree.filter().trim().is_empty() {
                "没有可显示的文件（可能均被 .gitignore 忽略）"
            } else {
                "没有匹配筛选条件的文件"
            };
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new(text).size(12.0).color(theme::fg_muted()));
            });
        } else {
            let selected = self.file_selected.as_deref();
            let filter_mode = !self.file_tree.filter().trim().is_empty();
            let height = ui.available_height().max(40.0);
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), height),
                Layout::top_down(Align::Min),
                |ui| {
                    ScrollArea::vertical()
                        .id_salt(("files_tree_scroll", self.ui_key))
                        .auto_shrink([false, false])
                        .show_rows(ui, 22.0, rows.len(), |ui, range| {
                            for row in &rows[range] {
                                let scm = if row.is_dir {
                                    None
                                } else {
                                    status_map.get(row.path.as_str()).copied()
                                };
                                let response = paint_tree_row(
                                    ui,
                                    row,
                                    selected == Some(row.path.as_str()),
                                    filter_mode,
                                    scm,
                                    dirty_dirs.contains(&row.path),
                                );
                                tree_row_interactions(response, row, scm, &mut actions);
                            }
                        });
                },
            );
        }
        for action in actions {
            self.apply_tree_action(action, ctx);
        }
    }

    /// 绘制文件树顶部的路径筛选框与展开收起按钮
    ///
    /// # 参数
    /// - `ui`：面板内容区
    /// - `actions`：收集展开与收起动作
    fn files_panel_header(&mut self, ui: &mut Ui, actions: &mut Vec<TreeAction>) {
        let mut filter = self.file_tree.filter().to_string();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let width = (ui.available_width() - 120.0).max(60.0);
            let response = ui.add(form_text_edit(
                egui::TextEdit::singleline(&mut filter)
                    .hint_text("筛选文件路径…")
                    .desired_width(width),
            ));
            if response.changed() {
                self.file_tree.set_filter(&filter);
            }
            if ui.button("展开").clicked() {
                actions.push(TreeAction::ExpandAll);
            }
            if ui.button("收起").clicked() {
                actions.push(TreeAction::CollapseAll);
            }
        });
        ui.add_space(3.0);
    }

    /// 执行文件树收集到的界面动作
    ///
    /// # 参数
    /// - `action`：文件树动作
    /// - `ctx`：egui 上下文
    fn apply_tree_action(&mut self, action: TreeAction, ctx: &egui::Context) {
        match action {
            TreeAction::ToggleDir(path) => self.file_tree.toggle_dir(&path),
            TreeAction::ExpandAll => self.file_tree.expand_all(),
            TreeAction::CollapseAll => self.file_tree.collapse_all(),
            TreeAction::CopyPath(path) => {
                ctx.copy_text(path.clone());
                self.set_toast(format!("已复制相对路径 {path}"), false);
            }
            TreeAction::Select(path) => self.file_selected = Some(path),
            TreeAction::ShowDiff(path) => self.open_worktree_diff(&path),
            TreeAction::OpenViewer(path) => self.open_file_viewer(&path),
            TreeAction::OpenExternal(path) => self.open_tree_fs(&path, false),
            TreeAction::Reveal(path) => self.open_tree_fs(&path, true),
            TreeAction::Detail(detail) => self.apply_detail_actions(vec![detail], ctx),
        }
    }

    /// 打开某个未提交文件在更改详情面板中的差异标签
    ///
    /// # 参数
    /// - `path`：相对仓库根目录的文件路径
    fn open_worktree_diff(&mut self, path: &str) {
        self.compare = None;
        self.selected = Some(UNCOMMITTED.to_string());
        self.details_key = None;
        self.refresh_details();
        self.show_details = true;
        if let Some(details) = &self.details {
            let paths: Vec<String> = details
                .file_changes
                .iter()
                .map(|change| repo::display_path(change).to_string())
                .collect();
            if let Some(index) = paths.iter().position(|item| item == path) {
                open_detail_tab(&mut self.tabs, &mut self.selected_file, &paths, index);
                self.reveal_tab = true;
            }
        }
        self.save_config();
    }

    /// 在文件内容停靠标签中打开或切换到一个仓库文件
    ///
    /// # 参数
    /// - `path`：相对仓库根目录的文件路径
    ///
    /// # 说明
    /// 可同时打开多个文件，各自保留独立编辑缓冲与未保存修改；已打开的文件只把它的标签切到前台
    fn open_file_viewer(&mut self, path: &str) {
        if self.file_viewers.iter().any(|editor| editor.path == path) {
            self.file_viewer_active = Some(path.to_string());
            self.file_viewer_reveal = true;
            self.file_viewer_scroll = true;
            return;
        }
        let Some(root) = self.session.as_ref().map(|session| session.root.clone()) else {
            return;
        };
        match FileEditor::load(&root, path) {
            Ok(editor) => {
                self.file_viewers.push(editor);
                self.file_viewer_active = Some(path.to_string());
                self.file_viewer_reveal = true;
                self.file_viewer_scroll = true;
            }
            Err(message) => self.set_toast(message, true),
        }
    }

    /// 用系统默认程序打开文件或在文件管理器中定位
    ///
    /// # 参数
    /// - `path`：相对仓库根目录的路径
    /// - `reveal`：true 时在文件管理器中选中该项，false 时用默认程序打开
    fn open_tree_fs(&mut self, path: &str, reveal: bool) {
        let Some(root) = self.session.as_ref().map(|session| session.root.clone()) else {
            return;
        };
        let full = root.join(path);
        let result = if reveal {
            reveal_in_explorer(&full)
        } else {
            open_with_system(&full)
        };
        if let Err(message) = result {
            self.set_toast(message, true);
        }
    }

    /// 当前激活的文件内容缓冲下标
    ///
    /// # 返回值
    /// 激活路径对应的下标，未匹配时回退为首个缓冲，列表为空时为 None
    fn active_viewer_index(&self) -> Option<usize> {
        if self.file_viewers.is_empty() {
            return None;
        }
        self.file_viewer_active
            .as_deref()
            .and_then(|path| self.file_viewers.iter().position(|editor| editor.path == path))
            .or(Some(0))
    }

    /// 从文件内容标签列表移除指定缓冲并修正激活项
    ///
    /// # 参数
    /// - `path`：要移除的文件相对路径
    fn remove_viewer(&mut self, path: &str) {
        let Some(pos) = self.file_viewers.iter().position(|editor| editor.path == path) else {
            return;
        };
        self.file_viewers.remove(pos);
        if self.file_viewer_active.as_deref() == Some(path) || self.active_viewer_index().is_none() {
            self.file_viewer_active = self
                .file_viewers
                .get(pos.min(self.file_viewers.len().saturating_sub(1)))
                .map(|editor| editor.path.clone());
        }
    }

    /// 请求关闭指定文件内容标签，存在未保存修改时先弹确认
    ///
    /// # 参数
    /// - `path`：要关闭的文件相对路径
    fn request_close_viewer(&mut self, path: &str) {
        let Some(editor) = self.file_viewers.iter().find(|editor| editor.path == path) else {
            return;
        };
        if editor.dirty() {
            self.modal = Some(Modal::CloseEditor {
                path: path.to_string(),
                from_viewer: true,
            });
        } else {
            self.remove_viewer(path);
        }
    }

    /// 关闭除指定文件外的其它干净文件内容标签，未保存修改的缓冲保留并提示
    ///
    /// # 参数
    /// - `keep`：保留并激活的文件相对路径
    fn close_other_viewers(&mut self, keep: &str) {
        let mut skipped = 0;
        self.file_viewers.retain(|editor| {
            if editor.path != keep && editor.dirty() {
                skipped += 1;
                true
            } else {
                editor.path == keep
            }
        });
        self.file_viewer_active = Some(keep.to_string());
        self.file_viewer_scroll = true;
        if skipped > 0 {
            self.set_toast(
                format!("已关闭其它干净标签，{skipped} 个未保存修改的文件保留在标签栏中"),
                true,
            );
        }
    }

    /// 关闭全部干净的文件内容标签，有未保存修改的文件保留并切到第一个保留项
    fn close_all_viewers(&mut self) {
        self.file_viewers.retain(|editor| editor.dirty());
        let skipped = self.file_viewers.len();
        self.file_viewer_active = self.file_viewers.first().map(|editor| editor.path.clone());
        self.file_viewer_scroll = true;
        if skipped > 0 {
            self.set_toast(
                format!("已关闭干净标签，{skipped} 个未保存修改的文件保留在标签栏中"),
                true,
            );
        }
    }

    /// 保存当前激活文件内容标签中的编辑内容并刷新仓库状态
    fn save_file_viewer(&mut self) {
        let Some(root) = self.session.as_ref().map(|session| session.root.clone()) else {
            return;
        };
        let Some(index) = self.active_viewer_index() else {
            return;
        };
        let path = self.file_viewers[index].path.clone();
        match self.file_viewers[index].save(&root) {
            Ok(()) => {
                self.reload_repo();
                self.set_toast(format!("已保存 {path}"), false);
            }
            Err(message) => self.set_toast(message, true),
        }
    }

    /// 绘制多文件内容停靠标签页的标签栏、工具行与当前文件编辑区
    ///
    /// # 参数
    /// - `ui`：停靠标签页内容区界面
    fn file_view_panel(&mut self, ui: &mut Ui) {
        if self.session.is_none() {
            self.file_viewers.clear();
            self.file_viewer_active = None;
            return;
        }
        if self.file_viewers.is_empty() {
            return;
        }
        let idle = self.busy.is_none();
        let mut cmds: Vec<ViewerCmd> = Vec::new();
        self.file_view_tab_bar(ui, &mut cmds);
        self.file_view_toolbar(ui, &mut cmds);
        if let Some(index) = self.active_viewer_index() {
            if file_view_editor(ui, &mut self.file_viewers[index], self.ui_key, idle) {
                cmds.push(ViewerCmd::Save);
            }
        }
        self.apply_viewer_cmds(cmds);
    }

    /// 绘制 Git 命令历史面板：顶部筛选栏与左侧命令列表、右侧输出详情
    ///
    /// # 参数
    /// - `ui`：面板内容区界面
    fn cmd_log_panel(&mut self, ui: &mut Ui) {
        let root = self.session.as_ref().map(|s| s.root.clone());
        let all: Vec<std::sync::Arc<cmd_log::CmdRecord>> = match &root {
            Some(root) => cmd_log::snapshot()
                .into_iter()
                .filter(|rec| rec.matches_repo(root))
                .collect(),
            None => Vec::new(),
        };
        let needle = self.cmd_log_filter.trim().to_lowercase();
        let filtered: Vec<std::sync::Arc<cmd_log::CmdRecord>> = all
            .iter()
            .filter(|rec| rec.matches(&needle, self.cmd_log_only_failed, !self.cmd_log_show_queries))
            .cloned()
            .collect();
        self.cmd_log_toolbar(ui, root.as_deref(), all.len(), filtered.len());
        if !filtered.iter().any(|rec| Some(rec.id) == self.cmd_log_selected) {
            self.cmd_log_selected = filtered.first().map(|rec| rec.id);
        }
        if all.is_empty() {
            ui.add_space(10.0);
            ui.label(
                RichText::new("暂无命令记录")
                    .size(12.0)
                    .color(theme::fg_muted()),
            );
            return;
        }
        let total_w = ui.available_width();
        let body_h = ui.available_height().max(40.0);
        let left_w = (total_w * 0.38).clamp(120.0, (total_w - 220.0).max(120.0));
        let selected = self.cmd_log_selected;
        let mut picked = None;
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, body_h),
                Layout::top_down(Align::Min),
                |ui| {
                    picked = cmd_log_list(ui, &filtered, selected, self.ui_key);
                },
            );
            let rule_w = ui.spacing().item_spacing.x + 1.0;
            let (rule_rect, _) =
                ui.allocate_exact_size(Vec2::new(rule_w, body_h), Sense::hover());
            ui.painter().vline(
                rule_rect.left() + rule_w * 0.5,
                rule_rect.y_range(),
                Stroke::new(1.0, theme::border_soft()),
            );
            let right_w = ui.available_width().max(60.0);
            let mut show_zh = self.cmd_log_show_zh;
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, body_h),
                Layout::top_down(Align::Min),
                |ui| {
                    let current = filtered
                        .iter()
                        .find(|rec| Some(rec.id) == selected)
                        .or_else(|| filtered.first())
                        .map(|rec| rec.as_ref());
                    cmd_log_detail(ui, current, self.ui_key, &mut show_zh);
                },
            );
            self.cmd_log_show_zh = show_zh;
        });
        if let Some(id) = picked {
            self.cmd_log_selected = Some(id);
        }
    }

    /// 绘制命令历史面板顶部工具条：标题、数量、筛选框、显示查询、仅失败与清空关闭按钮
    ///
    /// # 参数
    /// - `ui`：工具条所在界面
    /// - `root`：当前标签页的仓库根目录
    /// - `total`：历史记录总数
    /// - `shown`：筛选后命中的条数
    fn cmd_log_toolbar(&mut self, ui: &mut Ui, root: Option<&Path>, total: usize, shown: usize) {
        egui::Frame::NONE
            .fill(theme::bg_panel_alt())
            .inner_margin(Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("命令历史")
                            .size(12.0)
                            .strong()
                            .color(theme::fg_primary()),
                    );
                    let count = if shown == total {
                        format!("{total} 条")
                    } else {
                        format!("{shown} / {total} 条")
                    };
                    ui.label(RichText::new(count).size(11.0).color(theme::fg_muted()));
                    ui.add(form_text_edit(
                        egui::TextEdit::singleline(&mut self.cmd_log_filter)
                            .hint_text("筛选")
                            .desired_width(140.0),
                    ));
                    ui.checkbox(&mut self.cmd_log_show_queries, "显示查询");
                    ui.checkbox(&mut self.cmd_log_only_failed, "仅看失败");
                    if ui.button("清空").clicked() {
                        if let Some(root) = root {
                            cmd_log::clear_repo(root);
                        } else {
                            cmd_log::clear();
                        }
                        self.cmd_log_selected = None;
                    }
                    if ui.button("×").clicked() {
                        self.show_cmd_log = false;
                        self.save_config();
                    }
                });
            });
    }

    /// 绘制文件内容面板顶部的多文件标签栏
    ///
    /// # 参数
    /// - `ui`：标签栏所在界面
    /// - `cmds`：收集用户触发的文件内容标签命令
    fn file_view_tab_bar(&mut self, ui: &mut Ui, cmds: &mut Vec<ViewerCmd>) {
        let editors: Vec<(String, bool)> = self
            .file_viewers
            .iter()
            .map(|editor| (editor.path.clone(), editor.dirty()))
            .collect();
        let count = editors.len();
        let active = self.active_viewer_index();
        let scroll = std::mem::take(&mut self.file_viewer_scroll);
        egui::Frame::NONE
            .fill(theme::bg_panel())
            .inner_margin(Margin {
                left: 8,
                right: 8,
                top: 3,
                bottom: 0,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.scope(|ui| {
                    ui.style_mut().always_scroll_the_only_direction = true;
                    ScrollArea::horizontal()
                        .id_salt(("file_view_tabs_scroll", self.ui_key))
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(2.0, 0.0);
                            ui.horizontal(|ui| {
                                for (index, (path, dirty)) in editors.iter().enumerate() {
                                    let label = viewer_tab_title(path);
                                    let badge = dirty.then_some(("●", theme::yellow()));
                                    let id = Id::new(("ggs_file_view_tab", self.ui_key, path.as_str()));
                                    let is_active = active == Some(index);
                                    let (response, close_rect) =
                                        paint_detail_tab(ui, id, is_active, badge, &label, true);
                                    let response = response
                                        .on_hover_text(path);
                                    if scroll && is_active {
                                        ui.scroll_to_rect(response.rect, Some(Align::Center));
                                    }
                                    if response.clicked() {
                                        let on_close = response
                                            .interact_pointer_pos()
                                            .and_then(|pos| close_rect.map(|rect| rect.contains(pos)))
                                            .unwrap_or(false);
                                        if on_close {
                                            cmds.push(ViewerCmd::Close(path.clone()));
                                        } else {
                                            cmds.push(ViewerCmd::Select(path.clone()));
                                        }
                                    }
                                    if response.clicked_by(egui::PointerButton::Middle) {
                                        cmds.push(ViewerCmd::Close(path.clone()));
                                    }
                                    file_view_tab_menu(response, path, count, cmds);
                                }
                            });
                        });
                });
            });
        ui.separator();
    }

    /// 绘制当前激活文件内容页的路径与操作按钮行
    ///
    /// # 参数
    /// - `ui`：工具行所在界面
    /// - `cmds`：收集用户触发的文件内容标签命令
    fn file_view_toolbar(&mut self, ui: &mut Ui, cmds: &mut Vec<ViewerCmd>) {
        let Some(index) = self.active_viewer_index() else { return };
        let editor = &self.file_viewers[index];
        let path = editor.path.clone();
        let dirty = editor.dirty();
        let error = editor.error.clone();
        let idle = self.busy.is_none();
        egui::Frame::NONE
            .fill(theme::bg_panel())
            .inner_margin(Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&path)
                                .size(12.5)
                                .strong()
                                .color(theme::fg_primary()),
                        )
                        .truncate(),
                    );
                    ui.add_space(6.0);
                    if ui
                        .add_enabled(idle && dirty, egui::Button::new("保存"))
                        .on_hover_text("保存修改到工作区（Ctrl+S）")
                        .clicked()
                    {
                        cmds.push(ViewerCmd::Save);
                    }
                    if ui.button("用默认程序打开").clicked() {
                        cmds.push(ViewerCmd::OpenExternal(path.clone()));
                    }
                    if ui.button("关闭").clicked() {
                        cmds.push(ViewerCmd::Close(path.clone()));
                    }
                    if dirty {
                        ui.label(RichText::new("● 未保存修改").size(11.5).color(theme::yellow()));
                    } else {
                        ui.label(RichText::new("保留原换行风格").size(11.0).color(theme::fg_muted()));
                    }
                });
                if let Some(error) = &error {
                    ui.label(RichText::new(error).size(11.5).color(theme::red()));
                }
            });
        ui.separator();
    }

    /// 执行文件内容多标签页在一帧内收集到的命令
    ///
    /// # 参数
    /// - `cmds`：本帧收集到的文件内容标签命令列表
    fn apply_viewer_cmds(&mut self, cmds: Vec<ViewerCmd>) {
        for cmd in cmds {
            match cmd {
                ViewerCmd::Save => self.save_file_viewer(),
                ViewerCmd::Select(path) => {
                    if self.file_viewers.iter().any(|editor| editor.path == path) {
                        self.file_viewer_active = Some(path);
                    }
                }
                ViewerCmd::Close(path) => self.request_close_viewer(&path),
                ViewerCmd::CloseOthers(keep) => self.close_other_viewers(&keep),
                ViewerCmd::CloseAll => self.close_all_viewers(),
                ViewerCmd::OpenExternal(path) => self.open_tree_fs(&path, false),
            }
        }
    }

    /// 标签栏显示的仓库名称
    ///
    /// # 返回值
    /// 仓库目录名，未打开仓库时为“欢迎”
    fn tab_title(&self) -> String {
        if let Some(session) = &self.session {
            session.name()
        } else if let Some(opening) = &self.opening {
            format!("{}…", opening.label)
        } else {
            "欢迎".to_string()
        }
    }

    /// 标签栏悬停提示
    ///
    /// # 返回值
    /// 仓库路径与当前后台任务说明
    fn tab_tooltip(&self) -> String {
        if let Some(opening) = &self.opening {
            if self.session.is_none() {
                return format!("{}\n正在加载仓库…", opening.label);
            }
        }
        match (&self.session, &self.busy) {
            (Some(session), Some(job)) => {
                format!("{}\n正在执行：{}", session.root.display(), job.label)
            }
            (Some(session), None) => session.root.display().to_string(),
            (None, _) => String::new(),
        }
    }

}

/* ============================================================================================
 * 多仓库标签页入口
 * ========================================================================================== */

/// 仓库标签栏触发的动作
enum RepoTabAction {
    /// 切换到指定工作区
    Switch(usize),
    /// 关闭指定工作区
    Close(usize),
    /// 打开新的仓库标签
    OpenDialog,
    /// 打开克隆仓库弹窗
    CloneDialog,
    /// 打开初始化仓库弹窗
    InitDialog,
}

impl GitGraphApp {
    /// 初始化字体、主题与配置并打开起始仓库
    ///
    /// # 参数
    /// - `cc`：eframe 创建上下文
    ///
    /// # 返回值
    /// 应用实例
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        command::bind_context(&cc.egui_ctx);
        theme::install_fonts(&cc.egui_ctx);
        let config = read_config();
        theme::apply_theme(&cc.egui_ctx, config.as_ref().map(|c| c.light_theme).unwrap_or(false));
        let mut app = Self::from_config(config);
        // 无参数时恢复上次会话标签，不再拿进程工作目录兜底打开；显式路径参数最后打开并置顶激活
        app.restore_saved_session(&cc.egui_ctx);
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let Some(path) = cli_repo_arg(&args) {
            app.open_repo_tab(&path, &cc.egui_ctx, false);
        }
        app
    }

    /// 按已读取的配置构造顶层应用并准备一个欢迎工作区
    ///
    /// # 参数
    /// - `config`：已读取的配置，读取或解析失败时为 None
    ///
    /// # 返回值
    /// 顶层应用实例
    fn from_config(config: Option<Config>) -> Self {
        let mut app = GitGraphApp {
            workspaces: Vec::new(),
            active: 0,
            next_key: 1,
            recent: config.as_ref().map(|c| c.recent.clone()).unwrap_or_default(),
            show_details: config.as_ref().map(|c| c.show_details).unwrap_or(true),
            show_files: config.as_ref().map(|c| c.show_files).unwrap_or(true),
            light_theme: config.as_ref().map(|c| c.light_theme).unwrap_or(false),
            show_cmd_log: config.as_ref().map(|c| c.show_cmd_log).unwrap_or(false),
            side_by_side: config.as_ref().map(|c| c.side_by_side).unwrap_or(false),
            ssh_key: config.as_ref().and_then(|c| c.ssh_key.clone()),
            repo_ssh_keys: config
                .as_ref()
                .map(|c| c.repo_ssh_keys.clone())
                .unwrap_or_default(),
            about: false,
            dock_layout: config.as_ref().and_then(|c| c.dock_layout.clone()),
            maximize_sent: false,
            #[cfg(test)]
            test_close_tab: None,
        };
        let workspace = app.new_empty_workspace();
        app.workspaces.push(workspace);
        app
    }

    /// 请求窗口最大化，只发送一次
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    ///
    /// # 说明
    /// 放到首帧发送而不是创建窗口时设置，创建时直接最大化会让窗口先显示一帧再隐藏而闪烁
    fn request_maximize_once(&mut self, ctx: &egui::Context) {
        if !self.maximize_sent {
            self.maximize_sent = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
            // 尽快唤醒事件循环，让窗口在首次显示后立即完成最大化
            ctx.request_repaint();
        }
    }

    /// 用共享偏好创建一个尚未打开仓库的空工作区
    ///
    /// # 返回值
    /// 空工作区实例
    fn new_empty_workspace(&mut self) -> Workspace {
        let key = self.next_key;
        self.next_key += 1;
        let mut workspace = Workspace::from_shared(
            key,
            self.recent.clone(),
            self.show_details,
            self.show_files,
            self.side_by_side,
            self.ssh_key.clone(),
            self.dock_layout.clone(),
        );
        workspace.light_theme = self.light_theme;
        workspace.show_cmd_log = self.show_cmd_log;
        workspace.repo_ssh_keys = self.repo_ssh_keys.clone();
        workspace
    }

    /// 测试辅助：等待所有工作区的后台打开任务结束
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    #[cfg(test)]
    fn wait_for_openings(&mut self, ctx: &egui::Context) {
        for _ in 0..1500 {
            let mut pending = false;
            for workspace in &mut self.workspaces {
                workspace.poll_opening(ctx);
                pending |= workspace.opening.is_some();
            }
            if !pending {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(recent) = self
            .workspaces
            .get(self.active)
            .filter(|ws| ws.session.is_some())
            .map(|ws| ws.recent.clone())
        {
            self.recent = recent;
        }
        self.update_window_title(ctx);
    }

    /// 把顶层共享偏好写入指定工作区
    ///
    /// # 参数
    /// - `index`：工作区序号
    fn inject_shared(&mut self, index: usize) {
        let recent = self.recent.clone();
        let repo_ssh_keys = self.repo_ssh_keys.clone();
        let show_details = self.show_details;
        let show_files = self.show_files;
        let light_theme = self.light_theme;
        let show_cmd_log = self.show_cmd_log;
        let side_by_side = self.side_by_side;
        let about = self.about;
        let dock_layout = self.dock_layout.clone();
        if let Some(workspace) = self.workspaces.get_mut(index) {
            workspace.recent = recent;
            workspace.repo_ssh_keys = repo_ssh_keys;
            workspace.show_details = show_details;
            workspace.show_files = show_files;
            workspace.light_theme = light_theme;
            workspace.show_cmd_log = show_cmd_log;
            workspace.side_by_side = side_by_side;
            workspace.about = about;
            workspace.dock_layout = dock_layout;
        }
    }

    /// 把指定工作区的共享偏好回写到顶层
    ///
    /// # 参数
    /// - `index`：工作区序号
    fn collect_shared(&mut self, index: usize) {
        let snapshot = self.workspaces.get(index).map(|workspace| {
            (
                workspace.recent.clone(),
                workspace.repo_ssh_keys.clone(),
                workspace.show_details,
                workspace.show_files,
                workspace.light_theme,
                workspace.show_cmd_log,
                workspace.side_by_side,
                workspace.about,
                workspace.dock_layout.clone(),
            )
        });
        if let Some((recent, repo_ssh_keys, show_details, show_files, light_theme, show_cmd_log, side_by_side, about, dock_layout)) = snapshot
        {
            self.recent = recent;
            self.repo_ssh_keys = repo_ssh_keys;
            self.show_details = show_details;
            self.show_files = show_files;
            self.light_theme = light_theme;
            self.show_cmd_log = show_cmd_log;
            self.side_by_side = side_by_side;
            self.about = about;
            self.dock_layout = dock_layout;
        }
    }

    /// 窗口标题随当前激活的仓库更新
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn update_window_title(&self, ctx: &egui::Context) {
        let title = match self
            .workspaces
            .get(self.active)
            .and_then(|workspace| workspace.session.as_ref())
        {
            Some(session) => format!("{} — Git Graph Studio", session.name()),
            None => "Git Graph Studio".to_string(),
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
    }

    /// 重新激活指定标签
    ///
    /// # 参数
    /// - `index`：目标工作区序号
    /// - `ctx`：egui 上下文
    fn switch_to(&mut self, index: usize, ctx: &egui::Context) {
        if index >= self.workspaces.len() || index == self.active {
            return;
        }
        self.active = index;
        self.save_session_config();
        self.update_window_title(ctx);
        ctx.request_repaint();
    }

    /// 关闭指定仓库标签，最后一个标签关闭后回到欢迎页
    ///
    /// # 参数
    /// - `index`：要关闭的工作区序号
    /// - `ctx`：egui 上下文
    fn close_tab(&mut self, index: usize, ctx: &egui::Context) {
        if index >= self.workspaces.len() {
            return;
        }
        if self.workspaces[index].busy.is_some() {
            if let Some(current) = self.workspaces.get_mut(self.active) {
                current.set_toast("该仓库有操作正在执行，暂不能关闭标签".to_string(), true);
            }
            ctx.request_repaint();
            return;
        }
        self.workspaces.remove(index);
        if self.workspaces.is_empty() {
            let workspace = self.new_empty_workspace();
            self.workspaces.push(workspace);
            self.active = 0;
        } else if index < self.active {
            self.active -= 1;
        } else if self.active >= self.workspaces.len() {
            self.active = self.workspaces.len() - 1;
        }
        self.save_session_config();
        self.update_window_title(ctx);
        ctx.request_repaint();
    }

    /// 弹出目录选择框并在新标签页中打开仓库
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn open_repo_dialog_new_tab(&mut self, ctx: &egui::Context) {
        let picked = rfd::FileDialog::new()
            .set_title("选择 Git 仓库文件夹")
            .pick_folder();
        if let Some(folder) = picked {
            self.open_repo_tab(&folder, ctx, true);
        }
        ctx.request_repaint();
    }

    /// 在新标签页中打开仓库，同一仓库已打开时直接切换过去
    ///
    /// # 参数
    /// - `path`：仓库目录或其任意子目录
    /// - `ctx`：egui 上下文
    /// - `announce`：是否弹出打开结果提示
    fn open_repo_tab(&mut self, path: &Path, ctx: &egui::Context, announce: bool) {
        let target_key = normalized_path_key(path);
        let existing = self.workspaces.iter().position(|workspace| {
            workspace
                .session
                .as_ref()
                .map(|session| normalized_path_key(&session.root) == target_key)
                .unwrap_or(false)
                || workspace
                    .opening
                    .as_ref()
                    .map(|opening| opening.target_key == target_key)
                    .unwrap_or(false)
        });
        if let Some(index) = existing {
            let switched = index != self.active;
            if switched {
                self.active = index;
                self.update_window_title(ctx);
            }
            let is_loading = self.workspaces[index].session.is_none();
            let root_text = self.workspaces[index]
                .session
                .as_ref()
                .map(|session| session.root.to_string_lossy().to_string())
                .unwrap_or_else(|| path.to_string_lossy().to_string());
            self.inject_shared(index);
            self.workspaces[index].push_recent(&root_text);
            self.collect_shared(index);
            if announce {
                let message = if is_loading {
                    "这个仓库正在打开，已切换到对应标签页"
                } else if switched {
                    "这个仓库已在另一个标签页中打开，已切换过去"
                } else {
                    "这个仓库已在当前标签页中打开"
                };
                self.workspaces[index].set_toast(message.to_string(), false);
            }
            self.save_session_config();
            ctx.request_repaint();
            return;
        }
        // 当前激活标签还是欢迎页时直接在其中打开，避免多出空白标签
        let active_is_empty = self
            .workspaces
            .get(self.active)
            .map(|workspace| workspace.session.is_none() && workspace.opening.is_none())
            .unwrap_or(false);
        if active_is_empty {
            self.workspaces[self.active].open_repo(path, ctx, announce);
            self.save_session_config();
            self.update_window_title(ctx);
            ctx.request_repaint();
            return;
        }
        let mut workspace = self.new_empty_workspace();
        workspace.open_repo(path, ctx, announce);
        if workspace.opening.is_some() {
            self.workspaces.push(workspace);
            self.active = self.workspaces.len() - 1;
            self.save_session_config();
            self.update_window_title(ctx);
            ctx.request_repaint();
        }
    }

    /// 按当前工作区保存打开的仓库标签与激活标签，同时同步顶层界面偏好
    fn save_session_config(&mut self) {
        if self.active < self.workspaces.len() {
            self.collect_shared(self.active);
        }
        let mut seen = std::collections::HashSet::new();
        let mut open_repos = Vec::new();
        for ws in &self.workspaces {
            if let Some(root) = workspace_tab_root(ws) {
                if seen.insert(repo_config_key(&root)) {
                    open_repos.push(root.to_string_lossy().to_string());
                }
            }
        }
        let active_repo = self
            .workspaces
            .get(self.active)
            .and_then(workspace_tab_root)
            .map(|p| p.to_string_lossy().to_string())
            .or_else(|| open_repos.first().cloned());
        write_config(&Config {
            recent: self.recent.clone(),
            show_details: self.show_details,
            show_files: self.show_files,
            side_by_side: self.side_by_side,
            ssh_key: self.ssh_key.clone(),
            repo_ssh_keys: self.repo_ssh_keys.clone(),
            dock_layout: self.dock_layout.clone(),
            light_theme: self.light_theme,
            show_cmd_log: self.show_cmd_log,
            open_repos,
            active_repo,
        });
    }

    /// 从磁盘配置读取上次会话并恢复打开的仓库标签
    ///
    /// # 参数
    /// - `ctx`：egui 上下文
    fn restore_saved_session(&mut self, ctx: &egui::Context) {
        let config = read_config();
        let open_repos = config.as_ref().map(|c| c.open_repos.clone()).unwrap_or_default();
        let active_repo = config.and_then(|c| c.active_repo);
        self.restore_open_repos(open_repos, active_repo, ctx);
    }

    /// 启动时按配置恢复上次打开的仓库标签与激活标签，空列表时保持欢迎页
    ///
    /// # 参数
    /// - `open_repos`：上次保存的仓库路径列表
    /// - `active_repo`：上次激活的仓库路径
    /// - `ctx`：egui 上下文
    fn restore_open_repos(
        &mut self,
        open_repos: Vec<String>,
        active_repo: Option<String>,
        ctx: &egui::Context,
    ) {
        for path in &open_repos {
            if path.trim().is_empty() || !Path::new(path).is_dir() {
                continue;
            }
            self.open_repo_tab(Path::new(path), ctx, false);
        }
        if !open_repos.iter().any(|p| Path::new(p).is_dir()) {
            return;
        }
        let active_key = active_repo.map(|p| repo_config_key(Path::new(&p)));
        let index = active_key
            .and_then(|key| {
                self.workspaces.iter().position(|ws| {
                    workspace_tab_root(ws)
                        .map(|root| repo_config_key(&root) == key)
                        .unwrap_or(false)
                })
            })
            .unwrap_or(0);
        if index < self.workspaces.len() {
            self.active = index;
        }
        self.save_session_config();
    }

    /// 在自绘标题栏左侧绘制菜单入口、仓库标签与新建下拉
    ///
    /// # 参数
    /// - `ui`：标题栏分配的内容子界面
    /// - `ctx`：egui 上下文
    fn title_bar_content(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let mut action: Option<RepoTabAction> = None;
        ui.menu_button("≡", |ui| {
            self.workspaces[self.active].app_menu(ui, ctx);
        });
        ui.separator();
        let active = self.active;
        // 预留末尾 ＋ 按钮宽度，标签过多时在栏内横向滚动
        let tabs_width = (ui.available_width() - 52.0).max(80.0);
        ScrollArea::horizontal()
            .id_salt("repo_tabs_scroll")
            .max_width(tabs_width)
            .auto_shrink([true, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for (index, workspace) in self.workspaces.iter().enumerate() {
                        let name = workspace.tab_title();
                        let tooltip = workspace.tab_tooltip();
                        let busy = workspace.busy.is_some() || workspace.opening.is_some();
                        let show_dot = workspace.session.is_some() || workspace.opening.is_some();
                        let show_close = workspace.session.is_some()
                            || workspace.opening.is_some()
                            || self.workspaces.len() > 1;
                        let (switch, close) = paint_repo_tab(
                            ui,
                            &name,
                            &tooltip,
                            index == active,
                            busy,
                            show_close,
                            show_dot,
                        );
                        if close {
                            action = Some(RepoTabAction::Close(index));
                        } else if switch {
                            action = Some(RepoTabAction::Switch(index));
                        }
                    }
                });
            });
        ui.menu_button("＋", |ui| {
            ui.set_min_width(210.0);
            push_tab_menu_item(ui, "打开本地仓库…（Ctrl+O）", RepoTabAction::OpenDialog, &mut action);
            push_tab_menu_item(ui, "克隆远程仓库…", RepoTabAction::CloneDialog, &mut action);
            push_tab_menu_item(ui, "新建仓库…", RepoTabAction::InitDialog, &mut action);
        });
        match action {
            Some(RepoTabAction::Switch(index)) => self.switch_to(index, ctx),
            Some(RepoTabAction::Close(index)) => self.close_tab(index, ctx),
            Some(RepoTabAction::OpenDialog) => self.open_repo_dialog_new_tab(ctx),
            Some(RepoTabAction::CloneDialog) => {
                self.workspaces[self.active].apply_bar_action(BarAction::CloneDialog, ctx);
            }
            Some(RepoTabAction::InitDialog) => {
                self.workspaces[self.active].apply_bar_action(BarAction::InitDialog, ctx);
            }
            None => {}
        }
    }
}

/// 把仓库根路径转换为持久化映射用的规范化键
///
/// # 参数
/// - `root`：仓库根目录
///
/// # 返回值
/// 统一正斜杠且去掉末尾斜杠的路径字符串，Windows 下转为小写
fn repo_config_key(root: &Path) -> String {
    let text = root.to_string_lossy().replace('\\', "/");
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

/// 添加一个带启用状态与悬停提示的下拉菜单项，点击后把动作写入槽位
///
/// # 参数
/// - `ui`：菜单界面
/// - `label`：按钮文字
/// - `enabled`：是否可点击
/// - `act`：点击后写入的动作
/// - `slot`：动作槽位
fn push_menu_action(
    ui: &mut Ui,
    label: &str,
    enabled: bool,
    act: BarAction,
    slot: &mut Option<BarAction>,
) {
    if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
        *slot = Some(act);
    }
}

/// 添加一个带启用状态与悬停说明的工具栏文字按钮
///
/// # 参数
/// - `ui`：当前界面
/// - `label`：按钮文字
/// - `enabled`：是否可点击
/// - `tooltip`：悬停说明文字，为空时不显示
/// - `act`：点击后写入的动作
/// - `slot`：动作槽位
fn push_toolbar_button(
    ui: &mut Ui,
    label: &str,
    enabled: bool,
    tooltip: &str,
    act: BarAction,
    slot: &mut Option<BarAction>,
) {
    let response = ui.add_enabled(enabled, egui::Button::new(label));
    let response = if tooltip.is_empty() {
        response
    } else {
        response.on_hover_text(tooltip)
    };
    if response.clicked() {
        *slot = Some(act);
    }
}

/// 绘制工具栏下拉菜单按钮：整块按钮点击后展开菜单，悬停显示说明
///
/// # 参数
/// - `ui`：当前界面
/// - `label`：按钮文字
/// - `enabled`：是否可点击
/// - `tooltip`：悬停说明
/// - `slot`：动作槽位
/// - `menu`：绘制下拉菜单内容的闭包，接收菜单界面与动作槽位
fn toolbar_dropdown_menu(
    ui: &mut Ui,
    label: &str,
    enabled: bool,
    tooltip: &str,
    slot: &mut Option<BarAction>,
    menu: impl FnOnce(&mut Ui, &mut Option<BarAction>),
) {
    ui.add_enabled_ui(enabled, |ui| {
        ui.menu_button(label, |ui| menu(ui, slot))
            .response
            .on_hover_text(tooltip);
    });
}

/// 绘制「获取」按钮的下拉菜单：获取全部远程或只获取指定远程
///
/// # 参数
/// - `ui`：菜单界面
/// - `remotes`：仓库已配置的远程名列表
/// - `slot`：动作槽位
fn draw_fetch_menu(ui: &mut Ui, remotes: &[String], slot: &mut Option<BarAction>) {
    ui.set_min_width(230.0);
    if ui
        .button("获取全部远程分支")
        .on_hover_text("git fetch --all --prune：只下载全部远程的分支快照，不改动本地分支和文件")
        .clicked()
    {
        *slot = Some(BarAction::Fetch);
        ui.close();
    }
    if remotes.is_empty() {
        return;
    }
    ui.separator();
    ui.label(RichText::new("只获取指定远程").size(11.0).color(theme::fg_muted()));
    for remote in remotes {
        if ui
            .button(format!("只获取远程 {remote}"))
            .on_hover_text(format!(
                "git fetch {remote} --prune：只下载远程 {remote} 的分支快照，不改动本地分支和文件"
            ))
            .clicked()
        {
            *slot = Some(BarAction::FetchRemote(remote.clone()));
            ui.close();
        }
    }
}

/// 绘制「拉取」按钮的下拉菜单：合并、变基与从其他分支拉取
///
/// # 参数
/// - `ui`：菜单界面
/// - `slot`：动作槽位
fn draw_pull_menu(ui: &mut Ui, slot: &mut Option<BarAction>) {
    ui.set_min_width(250.0);
    ui.label(RichText::new("拉取当前分支的上游").size(11.0).color(theme::fg_muted()));
    if ui
        .button("拉取并合并（默认）")
        .on_hover_text("git pull：把上游的新提交合并进当前分支，可能产生合并提交")
        .clicked()
    {
        *slot = Some(BarAction::Pull);
        ui.close();
    }
    if ui
        .button("拉取并变基（保持直线历史）")
        .on_hover_text("git pull --rebase：把本地提交接到上游最新提交之后，不产生合并提交")
        .clicked()
    {
        *slot = Some(BarAction::PullRebase);
        ui.close();
    }
    ui.separator();
    if ui
        .button("从其他分支拉取到当前分支…")
        .on_hover_text("选择一个远程分支，只拉取一次到当前分支，不修改上游绑定")
        .clicked()
    {
        *slot = Some(BarAction::PullFromBranchPrompt);
        ui.close();
    }
}

/// 工具栏单行高度
const TOOLBAR_ROW_H: f32 = 32.0;

/// 分支下拉标签高度
const BRANCH_CHIP_H: f32 = 28.0;

/// 分支下拉标签最大宽度
const BRANCH_CHIP_MAX_W: f32 = 220.0;

/// 分支名称字号
const BRANCH_NAME_SIZE: f32 = 12.0;

/// 分支同步计数与提示文字字号
const BRANCH_STATUS_SIZE: f32 = 10.0;

/// 生成分支标签的悬停说明，展示当前分支、上游与同步状态
///
/// # 参数
/// - `session`：当前仓库会话
/// - `head_text`：标签上显示的分支名
/// - `ahead`：领先上游的提交数
/// - `behind`：落后上游的提交数
///
/// # 返回值
/// 多行悬停说明
fn branch_tooltip(session: &RepoSession, head_text: &str, ahead: usize, behind: usize) -> String {
    let state = match session.upstream.as_deref() {
        Some(up) => format!("上游：{up}（领先 {ahead}，落后 {behind}）"),
        None => "尚未设置上游跟踪分支".to_string(),
    };
    format!("当前分支：{head_text}\n{state}\n点击切换或管理分支")
}

/// 估算分支标签内同步计数区域的宽度
///
/// # 参数
/// - `painter`：画笔
/// - `ahead`：领先上游的提交数
/// - `behind`：落后上游的提交数
///
/// # 返回值
/// 非零项的三角图标、数字与项间距总宽度
fn branch_status_width(painter: &egui::Painter, ahead: usize, behind: usize) -> f32 {
    let font = FontId::new(BRANCH_STATUS_SIZE, FontFamily::Proportional);
    let mut width = 0.0;
    for count in [ahead, behind] {
        if count == 0 {
            continue;
        }
        if width > 0.0 {
            width += 7.0;
        }
        let digits = painter
            .layout_no_wrap(count.to_string(), font.clone(), theme::fg_secondary())
            .size()
            .x;
        width += 7.0 + 3.0 + digits;
    }
    width
}

/// 绘制分支标签的底板、分支图标、分支名、同步计数与下拉箭头
///
/// # 参数
/// - `painter`：画笔
/// - `rect`：标签矩形
/// - `name`：截断后的分支名文本
/// - `ahead`：领先上游的提交数
/// - `behind`：落后上游的提交数
/// - `hovered`：鼠标是否悬停
fn paint_branch_chip(
    painter: &egui::Painter,
    rect: Rect,
    name: &std::sync::Arc<egui::Galley>,
    ahead: usize,
    behind: usize,
    hovered: bool,
) {
    let fill = if hovered { theme::bg_hover() } else { theme::bg_input() };
    painter.rect(
        rect,
        CornerRadius::same(5),
        fill,
        Stroke::new(1.0, theme::border_soft()),
        egui::StrokeKind::Inside,
    );
    let cy = rect.center().y;
    let icon_x = rect.left() + 9.0;
    paint_branch_icon(painter, Pos2::new(icon_x, cy - 6.0), theme::accent());
    let text_x = icon_x + 12.0 + 6.0;
    painter.galley(Pos2::new(text_x, cy - name.size().y * 0.5), name.clone(), theme::accent());
    if ahead > 0 || behind > 0 {
        let start = Pos2::new(text_x + name.size().x + 8.0, cy);
        paint_branch_status(painter, start, ahead, behind);
    }
    let chevron = Pos2::new(rect.right() - 9.0 - 4.0, cy);
    paint_chevron_down(painter, chevron, theme::fg_muted());
}

/// 在 12x12 区域内绘制 Git 分支图标
///
/// # 参数
/// - `painter`：画笔
/// - `top_left`：图标区域左上角
/// - `colour`：线条颜色
fn paint_branch_icon(painter: &egui::Painter, top_left: Pos2, colour: Color32) {
    let stroke = Stroke::new(1.2, colour);
    let top = Pos2::new(top_left.x + 3.0, top_left.y + 2.8);
    let bottom = Pos2::new(top_left.x + 3.0, top_left.y + 9.2);
    let branch = Pos2::new(top_left.x + 9.0, top_left.y + 2.8);
    painter.line_segment(
        [Pos2::new(top.x, top.y + 1.5), Pos2::new(bottom.x, bottom.y - 1.5)],
        stroke,
    );
    painter.circle_stroke(top, 1.6, stroke);
    painter.circle_stroke(bottom, 1.6, stroke);
    painter.circle_stroke(branch, 1.6, stroke);
    let join_y = top_left.y + 5.6;
    painter.line_segment([Pos2::new(branch.x, branch.y + 1.6), Pos2::new(branch.x, join_y)], stroke);
    painter.line_segment([Pos2::new(branch.x, join_y), Pos2::new(top.x, top_left.y + 7.2)], stroke);
}

/// 绘制领先与落后计数，上三角表示领先、下三角表示落后
///
/// # 参数
/// - `painter`：画笔
/// - `origin`：状态区域左侧中点
/// - `ahead`：领先上游的提交数
/// - `behind`：落后上游的提交数
///
/// # 返回值
/// 状态区域右边界横坐标
fn paint_branch_status(painter: &egui::Painter, origin: Pos2, ahead: usize, behind: usize) -> f32 {
    let font = FontId::new(BRANCH_STATUS_SIZE, FontFamily::Proportional);
    let mut x = origin.x;
    let mut first = true;
    for (count, up) in [(ahead, true), (behind, false)] {
        if count == 0 {
            continue;
        }
        if !first {
            x += 7.0;
        }
        first = false;
        let colour = if up { theme::green() } else { theme::red() };
        let cy = origin.y;
        let triangle = if up {
            vec![
                Pos2::new(x, cy + 3.0),
                Pos2::new(x + 7.0, cy + 3.0),
                Pos2::new(x + 3.5, cy - 3.5),
            ]
        } else {
            vec![
                Pos2::new(x, cy - 3.0),
                Pos2::new(x + 7.0, cy - 3.0),
                Pos2::new(x + 3.5, cy + 3.5),
            ]
        };
        painter.add(egui::Shape::convex_polygon(triangle, colour, Stroke::NONE));
        let digits = painter.layout_no_wrap(count.to_string(), font.clone(), colour);
        let digits_x = x + 10.0;
        painter.galley(
            Pos2::new(digits_x, cy - digits.size().y * 0.5),
            digits.clone(),
            colour,
        );
        x = digits_x + digits.size().x;
    }
    x
}

/// 绘制向下的下拉箭头
///
/// # 参数
/// - `painter`：画笔
/// - `center`：箭头中心
/// - `colour`：线条颜色
fn paint_chevron_down(painter: &egui::Painter, center: Pos2, colour: Color32) {
    let stroke = Stroke::new(1.4, colour);
    let left = Pos2::new(center.x - 4.0, center.y - 2.0);
    let tip = Pos2::new(center.x, center.y + 2.0);
    let right = Pos2::new(center.x + 4.0, center.y - 2.0);
    painter.line_segment([left, tip], stroke);
    painter.line_segment([tip, right], stroke);
}

/// 计算工具栏搜索框的居中矩形
///
/// # 参数
/// - `row`：工具栏整行区域
/// - `left_end`：左侧按钮组右边界
/// - `right_start`：右侧按钮组左边界
///
/// # 返回值
/// 按窗口中心居中的搜索框矩形，左右两组之间放不下时返回 None
fn toolbar_search_rect(row: Rect, left_end: f32, right_start: f32) -> Option<Rect> {
    const GAP: f32 = 12.0;
    let space = (right_start - left_end - GAP * 2.0).max(0.0);
    let width = (row.width() * 0.32).clamp(220.0, 420.0).min(space);
    if width < 96.0 {
        return None;
    }
    let min_x = left_end + GAP;
    let max_x = (right_start - GAP - width).max(min_x);
    let x = (row.center().x - width * 0.5).clamp(min_x, max_x);
    let height = 30.0_f32.min(row.height());
    Some(Rect::from_min_size(
        Pos2::new(x, row.center().y - height * 0.5),
        Vec2::new(width, height),
    ))
}

/// 绘制推送目标确认弹窗的正文与按钮
///
/// # 参数
/// - `ui`：弹窗界面
/// - `prompt`：弹窗可编辑状态
/// - `confirm`：点击确认推送时置真
/// - `cancel`：点击取消时置真
fn draw_push_target_body(
    ui: &mut Ui,
    prompt: &mut PushTargetPrompt,
    confirm: &mut bool,
    cancel: &mut bool,
) {
    ui.label(
        RichText::new("选择推送目标")
            .size(16.0)
            .strong()
            .color(theme::fg_bright()),
    );
    ui.add_space(6.0);
    ui.label(
        RichText::new(format!(
            "当前分支「{}」尚未绑定上游，且仓库配置了多个远程。请确认要推送到哪个远程、哪个分支；推送成功后会绑定为上游。",
            prompt.branch
        ))
        .size(12.5)
        .color(theme::fg_secondary()),
    );
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(RichText::new("推送到远程").size(12.0).color(theme::fg_secondary()));
        egui::ComboBox::from_id_salt("push_target_remote")
            .selected_text(if prompt.selected_remote.is_empty() {
                "未选择".to_string()
            } else {
                prompt.selected_remote.clone()
            })
            .width(160.0)
            .show_ui(ui, |ui| {
                for remote in &prompt.remotes {
                    if ui
                        .selectable_label(prompt.selected_remote == *remote, remote)
                        .clicked()
                    {
                        prompt.selected_remote = remote.clone();
                        prompt.error.clear();
                    }
                }
            });
    });
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(RichText::new("远程目标分支").size(12.0).color(theme::fg_secondary()));
        ui.add(form_text_edit(
            egui::TextEdit::singleline(&mut prompt.target_branch).desired_width(200.0),
        ));
    });
    ui.add_space(8.0);
    draw_push_target_footer(ui, prompt, confirm, cancel);
}

/// 绘制推送目标确认弹窗的命令预览、错误提示与按钮行
///
/// # 参数
/// - `ui`：弹窗界面
/// - `prompt`：弹窗状态
/// - `confirm`：点击确认推送时置真
/// - `cancel`：点击取消时置真
fn draw_push_target_footer(
    ui: &mut Ui,
    prompt: &PushTargetPrompt,
    confirm: &mut bool,
    cancel: &mut bool,
) {
    ui.label(
        RichText::new(format!(
            "等价命令：git push -u {} {}:refs/heads/{}",
            prompt.selected_remote,
            prompt.branch,
            prompt.target_branch.trim()
        ))
        .size(12.0)
        .color(theme::fg_secondary()),
    );
    if !prompt.error.is_empty() {
        ui.add_space(6.0);
        ui.label(RichText::new(&prompt.error).size(12.0).color(theme::red()));
    }
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        if ui.add(secondary_dialog_button("取消")).clicked() {
            *cancel = true;
            ui.close();
        }
        if ui.add(primary_dialog_button("推送并绑定上游")).clicked() {
            *confirm = true;
            ui.close();
        }
    });
}

/// 添加一个标题栏 ＋ 下拉中的新建入口
///
/// # 参数
/// - `ui`：菜单界面
/// - `label`：菜单项文字
/// - `act`：点击后的标签栏动作
/// - `slot`：动作槽位
fn push_tab_menu_item(
    ui: &mut Ui,
    label: &str,
    act: RepoTabAction,
    slot: &mut Option<RepoTabAction>,
) {
    if ui.button(label).clicked() {
        *slot = Some(act);
        ui.close();
    }
}

/// 计算欢迎页居中定宽栏区域，整体略偏上放置且不被窗口边缘裁切
///
/// # 参数
/// - `area`：欢迎页可分配区域
///
/// # 返回值
/// 宽 560px（窄窗口自动收窄）且左右居中的内容栏矩形
fn welcome_column_rect(area: Rect) -> Rect {
    let w = 560.0_f32.min((area.width() - 32.0).max(240.0));
    let x0 = area.left() + ((area.width() - w) * 0.5).max(16.0);
    let h = (area.height() - 24.0).max(0.0);
    let content_h = h.min(548.0);
    let mut y0 = area.top() + ((area.height() - content_h) * 0.46).max(16.0);
    if y0 + content_h > area.bottom() - 12.0 {
        y0 = (area.bottom() - 12.0 - content_h).max(area.top() + 8.0);
    }
    Rect::from_min_size(Pos2::new(x0, y0), Vec2::new(w, h))
}

/// 取最近仓库路径中的仓库名用于列表首行
///
/// # 参数
/// - `path`：仓库路径字符串
///
/// # 返回值
/// 末级目录名，无法解析时返回原路径
fn recent_item_title(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    Path::new(trimmed)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_owned())
}

/// 取最近仓库路径中的上级目录用于列表次行
///
/// # 参数
/// - `path`：仓库路径字符串
///
/// # 返回值
/// 上级目录路径，无法解析时返回原路径
fn recent_item_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    Path::new(trimmed)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_owned())
}

/// 绘制欢迎页开始区的单张操作卡片
///
/// # 参数
/// - `ui`：卡片所在界面
/// - `index`：卡片序号用于交互标识
/// - `rect`：卡片外接矩形
/// - `title`：主标题
/// - `subtitle`：副标题
/// - `primary`：是否主操作强调色卡片
///
/// # 返回值
/// 卡片被点击时返回 true
fn paint_welcome_action_card(
    ui: &mut Ui,
    index: usize,
    rect: Rect,
    title: &str,
    subtitle: &str,
    primary: bool,
) -> bool {
    let response = ui
        .interact(rect, ui.id().with(("welcome_card", index)), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = response.hovered();
    let (fill, stroke, title_color, sub_color) = if primary {
        (
            theme::accent_soft(),
            if hovered { theme::accent() } else { theme::accent_soft() },
            Color32::WHITE,
            Color32::from_rgba_unmultiplied(255, 255, 255, 225),
        )
    } else {
        (
            if hovered { theme::bg_hover() } else { theme::bg_card() },
            if hovered { theme::accent() } else { theme::border() },
            theme::fg_bright(),
            theme::fg_muted(),
        )
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(8),
        fill,
        Stroke::new(1.0, stroke),
        egui::StrokeKind::Inside,
    );
    let title_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 14.0, rect.top() + 18.0),
        Pos2::new(rect.right() - 10.0, rect.top() + 42.0),
    );
    paint_label_in_rect(
        ui,
        title_rect,
        RichText::new(title).size(15.0).strong().color(title_color),
    );
    let sub_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 14.0, rect.top() + 47.0),
        Pos2::new(rect.right() - 10.0, rect.top() + 70.0),
    );
    paint_label_in_rect(
        ui,
        sub_rect,
        RichText::new(subtitle).size(11.5).color(sub_color),
    );
    response.clicked()
}

/// 统一表单与搜索用单行输入框的内边距与最小高度，使其与 28px 按钮等高
///
/// # 参数
/// - `edit`：原始单行输入框构造器
///
/// # 返回值
/// 应用统一内边距与最小高度后的输入框构造器
pub(crate) fn form_text_edit<'a>(edit: egui::TextEdit<'a>) -> egui::TextEdit<'a> {
    edit.margin(Margin::symmetric(8, 5))
        .min_size(Vec2::new(0.0, 28.0))
}

/// 创建弹窗底部的主操作按钮（强调色填充、最小 88×30）
///
/// # 参数
/// - `text`：按钮文字
///
/// # 返回值
/// 统一尺寸的强调色按钮构造器
fn primary_dialog_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE))
        .fill(theme::accent_soft())
        .min_size(Vec2::new(88.0, 30.0))
}

/// 创建弹窗底部的次操作按钮（常规底色、最小 72×30）
///
/// # 参数
/// - `text`：按钮文字
///
/// # 返回值
/// 统一尺寸的次操作按钮构造器
fn secondary_dialog_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(text).min_size(Vec2::new(72.0, 30.0))
}

/// 在指定矩形内左对齐垂直居中绘制单行截断文字，不推进父界面光标
///
/// # 参数
/// - `ui`：父界面
/// - `rect`：文字外接矩形
/// - `text`：富文本内容
fn paint_label_in_rect(ui: &mut Ui, rect: Rect, text: RichText) {
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    child.spacing_mut().item_spacing = Vec2::ZERO;
    child.add(egui::Label::new(text).truncate());
}

/// 绘制欢迎页最近打开列表的单行卡片
///
/// # 参数
/// - `ui`：列表项所在界面
/// - `index`：列表项序号用于交互标识
/// - `path`：仓库完整路径
/// - `width`：行宽
///
/// # 返回值
/// 该行被点击时返回 true
fn paint_welcome_recent_item(ui: &mut Ui, index: usize, path: &str, width: f32) -> bool {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 52.0), Sense::hover());
    let response = ui
        .interact(rect, ui.id().with(("welcome_recent", index)), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = response.hovered();
    ui.painter().rect(
        rect,
        CornerRadius::same(6),
        if hovered { theme::bg_hover() } else { theme::bg_card() },
        Stroke::new(
            1.0,
            if hovered { theme::accent() } else { theme::border_soft() },
        ),
        egui::StrokeKind::Inside,
    );
    if hovered {
        ui.painter().rect_filled(
            Rect::from_min_size(
                Pos2::new(rect.left() + 2.0, rect.top() + 10.0),
                Vec2::new(3.0, rect.height() - 20.0),
            ),
            CornerRadius::same(2),
            theme::accent(),
        );
    }
    let title_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 14.0, rect.top() + 5.0),
        Pos2::new(rect.right() - 12.0, rect.top() + 28.0),
    );
    paint_label_in_rect(
        ui,
        title_rect,
        RichText::new(recent_item_title(path))
            .size(13.5)
            .strong()
            .color(theme::fg_bright()),
    );
    let sub_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 14.0, rect.top() + 27.0),
        Pos2::new(rect.right() - 12.0, rect.top() + 47.0),
    );
    paint_label_in_rect(
        ui,
        sub_rect,
        RichText::new(recent_item_parent(path))
            .size(11.0)
            .color(theme::fg_muted()),
    );
    let response = response.on_hover_text(path);
    response.clicked()
}

/// 绘制仓库标签的背景、状态圆点与名称
///
/// # 参数
/// - `painter`：画笔
/// - `rect`：标签矩形
/// - `text`：标签文字
/// - `active`：是否当前激活标签
/// - `hovered`：是否悬停
/// - `busy`：是否有后台任务在执行
/// - `show_dot`：是否显示状态圆点，欢迎页空标签传 false
fn paint_repo_tab_body(
    painter: &egui::Painter,
    rect: Rect,
    text: &str,
    active: bool,
    hovered: bool,
    busy: bool,
    show_dot: bool,
) {
    const PAD_X: f32 = 8.0;
    const DOT_AREA: f32 = 10.0;
    if active {
        painter.rect_filled(rect, CornerRadius::same(5), theme::bg_panel());
        let line_w = (rect.width() - 12.0).max(0.0);
        painter.rect_filled(
            Rect::from_min_size(
                Pos2::new(rect.left() + 6.0, rect.bottom() - 2.0),
                Vec2::new(line_w, 2.0),
            ),
            CornerRadius::same(1),
            theme::accent(),
        );
    } else if hovered {
        painter.rect_filled(rect, CornerRadius::same(5), theme::bg_hover());
    }
    if show_dot {
        let dot_colour = if active {
            theme::accent()
        } else if busy {
            theme::yellow()
        } else {
            theme::fg_muted()
        };
        painter.circle_filled(
            Pos2::new(rect.left() + PAD_X + 3.0, rect.center().y),
            3.0,
            dot_colour,
        );
    }
    let text_colour = if active {
        theme::fg_bright()
    } else if hovered {
        theme::fg_primary()
    } else {
        theme::fg_secondary()
    };
    let galley = fit_text(
        painter,
        text,
        FontId::new(12.0, FontFamily::Proportional),
        text_colour,
        190.0,
    );
    let text_x = rect.left() + PAD_X + if show_dot { DOT_AREA } else { 0.0 };
    painter.galley(
        Pos2::new(text_x, rect.center().y - galley.size().y * 0.5),
        galley,
        text_colour,
    );
}

/// 绘制仓库标签的关闭叉号
///
/// # 参数
/// - `painter`：画笔
/// - `rect`：关闭按钮区域
/// - `colour`：叉号颜色
/// - `hovered`：是否悬停
fn paint_repo_close_icon(painter: &egui::Painter, rect: Rect, colour: Color32, hovered: bool) {
    if hovered {
        painter.rect_filled(rect, CornerRadius::same(4), theme::bg_hover());
    }
    let c = rect.center();
    painter.line_segment(
        [Pos2::new(c.x - 3.2, c.y - 3.2), Pos2::new(c.x + 3.2, c.y + 3.2)],
        Stroke::new(1.2, colour),
    );
    painter.line_segment(
        [Pos2::new(c.x + 3.2, c.y - 3.2), Pos2::new(c.x - 3.2, c.y + 3.2)],
        Stroke::new(1.2, colour),
    );
}

/// 绘制单个仓库标签
///
/// # 参数
/// - `ui`：当前界面
/// - `name`：仓库名称
/// - `tooltip`：悬停提示
/// - `active`：是否当前激活标签
/// - `busy`：是否有后台任务在执行
/// - `show_close`：是否显示关闭按钮
/// - `show_dot`：是否显示状态圆点
///
/// # 返回值
/// 元组依次表示是否点击切换、是否点击关闭
fn paint_repo_tab(
    ui: &mut Ui,
    name: &str,
    tooltip: &str,
    active: bool,
    busy: bool,
    show_close: bool,
    show_dot: bool,
) -> (bool, bool) {
    const TAB_H: f32 = 26.0;
    const PAD_X: f32 = 8.0;
    const DOT_AREA: f32 = 10.0;
    const CLOSE_W: f32 = 18.0;
    let painter = ui.painter().clone();
    let text = if busy {
        format!("{name} …")
    } else {
        name.to_string()
    };
    let measure = painter.layout_no_wrap(
        text.clone(),
        FontId::new(12.0, FontFamily::Proportional),
        theme::fg_primary(),
    );
    let text_w = measure.size().x.min(190.0);
    let dot_area = if show_dot { DOT_AREA } else { 0.0 };
    let trailing = if show_close { 2.0 + CLOSE_W } else { 0.0 };
    let width = (PAD_X * 2.0 + dot_area + text_w + trailing).max(72.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, TAB_H), Sense::click());
    let hovered = response.hovered();
    let close_rect = Rect::from_center_size(
        Pos2::new(rect.right() - PAD_X - CLOSE_W * 0.5, rect.center().y),
        Vec2::new(CLOSE_W, CLOSE_W),
    );
    let close_hovered = show_close
        && response
            .hover_pos()
            .map(|pos| close_rect.contains(pos))
            .unwrap_or(false);
    paint_repo_tab_body(&painter, rect, &text, active, hovered, busy, show_dot);
    if show_close {
        let colour = if close_hovered {
            theme::fg_bright()
        } else if active {
            theme::fg_secondary()
        } else {
            theme::fg_muted()
        };
        paint_repo_close_icon(&painter, close_rect, colour, close_hovered);
    }
    let clicked = response.clicked();
    let click_pos = response.interact_pointer_pos();
    let on_close = show_close
        && click_pos
            .map(|pos| close_rect.contains(pos))
            .unwrap_or(false);
    if close_hovered {
        let _ = response.on_hover_text("关闭");
    } else if !tooltip.is_empty() {
        let _ = response.on_hover_text(tooltip);
    }
    (clicked && !on_close, clicked && on_close)
}

impl eframe::App for GitGraphApp {
    /// 每帧更新界面：轮询全部工作区，依次绘制标题栏、仓库标签栏与当前仓库
    ///
    /// # 参数
    /// - `ui`：当前界面
    /// - `_frame`：eframe 帧
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.show_chrome(ui);
    }

    /// 窗口关闭退出前兜底保存当前打开的仓库标签与激活标签
    ///
    /// # 参数
    /// - `_gl`：glow 上下文，退出保存不依赖 OpenGL 资源
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_session_config();
    }
}

impl GitGraphApp {
    /// 绘制窗口外框与当前激活工作区，不依赖 eframe 帧对象便于单元测试驱动完整一帧
    ///
    /// # 参数
    /// - `ui`：当前界面
    ///
    /// # 说明
    /// 标签栏内关闭标签会改变 workspaces 长度与 active，工作区必须重新取最新 active 再索引
    fn show_chrome(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.request_maximize_once(&ctx);
        let mut any_opened = false;
        for workspace in &mut self.workspaces {
            workspace.poll_job(&ctx);
            workspace.poll_cred_test(&ctx);
            workspace.poll_all_diff();
            if workspace.poll_opening(&ctx) {
                any_opened = true;
            }
        }
        if any_opened {
            if let Some(recent) = self
                .workspaces
                .iter()
                .find(|ws| ws.session.is_some())
                .map(|ws| ws.recent.clone())
            {
                self.recent = recent;
            }
            self.save_session_config();
            self.update_window_title(&ctx);
        }
        let pending_cmds = command::take_inbox();
        if !pending_cmds.is_empty() {
            for (request_id, call) in pending_cmds {
                let result = self.execute_command(&call, &ctx);
                command::complete(request_id, result);
            }
            ctx.request_repaint();
        }
        if self
            .workspaces
            .iter()
            .any(|ws| ws.busy.is_some() || ws.opening.is_some())
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.workspaces.is_empty() {
            return;
        }
        if self.active >= self.workspaces.len() {
            self.active = self.workspaces.len() - 1;
        }
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::O)) {
            self.workspaces[self.active].open_repo_dialog(&ctx);
        }
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::W)) {
            self.close_tab(self.active, &ctx);
        }
        if self.workspaces.is_empty() {
            return;
        }
        self.inject_shared(self.active);
        // 单行标题栏同时承载菜单与仓库标签，仓库标签关闭后只需重取 active
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let state = title_bar::show_panel(ui, &ctx, maximized, |ui| {
            ui.push_id(("ggs_title_bar_content", self.workspaces[self.active].ui_key), |ui| {
                self.title_bar_content(ui, &ctx);
            });
        });
        title_bar::apply_state(&ctx, maximized, state);
        #[cfg(test)]
        if let Some(index) = self.test_close_tab.take() {
            self.close_tab(index, &ctx);
        }
        // 关闭或切换标签后 active 可能已变化，必须重新读取并夹取后再索引
        if self.workspaces.is_empty() {
            return;
        }
        if self.active >= self.workspaces.len() {
            self.active = self.workspaces.len() - 1;
        }
        let active = self.active;
        let key = self.workspaces[active].ui_key;
        ui.push_id(("ggs_workspace", key), |ui| {
            self.workspaces[active].ui(ui);
        });
        self.collect_shared(active);
        // 工作区内发起的打开新仓库请求交给顶层另开标签
        if let Some(request) = self.workspaces[active].open_request.take() {
            self.open_repo_tab(&request.path, &ctx, request.announce);
        }
    }
}

/* ============================================================================================
 * 独立绘制的辅助函数
 * ========================================================================================== */

/// 从 git 刷新设置弹窗的分支跟踪行
///
/// # 参数
/// - `root`：仓库根目录
/// - `state`：设置弹窗状态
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

/// 列出某个远程可作为上游的候选分支
///
/// # 参数
/// - `remote_branches`：已抓取的远程跟踪分支
/// - `remote`：远程名
/// - `local_branch`：当前本地分支名
/// - `current`：已选中的分支名
///
/// # 返回值
/// 去重排序后的候选分支短名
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

/// 切换远程后计算默认的上游分支
///
/// # 参数
/// - `candidates`：候选分支
/// - `local_branch`：当前本地分支名
/// - `current`：切换前的选择
///
/// # 返回值
/// 默认选中的分支名
fn default_upstream_branch(candidates: &[String], local_branch: &str, current: &str) -> String {
    if !current.is_empty() && candidates.iter().any(|name| name == current) {
        return current.to_string();
    }
    if !local_branch.is_empty() && candidates.iter().any(|name| name == local_branch) {
        return local_branch.to_string();
    }
    candidates.first().cloned().unwrap_or_default()
}

/// 绘制设置弹窗中的小状态徽标
///
/// # 参数
/// - `ui`：当前界面
/// - `text`：徽标文本
/// - `color`：文字与底色基调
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

/// 绘制带边框的设置分区卡片
///
/// # 参数
/// - `ui`：当前界面
/// - `add_contents`：卡片内容回调
fn cred_card(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    egui::Frame::NONE
        .fill(theme::bg_root())
        .stroke(Stroke::new(1.0, theme::border_soft()))
        .corner_radius(7)
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

/// 绘制设置页标题
///
/// # 参数
/// - `ui`：当前界面
/// - `title`：页面标题
fn cred_page_title(ui: &mut Ui, title: &str) {
    ui.label(
        RichText::new(title)
            .strong()
            .size(15.5)
            .color(theme::fg_bright()),
    );
    ui.add_space(10.0);
}

/// 绘制设置窗口左侧的单行导航项
///
/// # 参数
/// - `ui`：当前界面
/// - `label`：导航文字
/// - `selected`：是否为当前选中页
///
/// # 返回值
/// 本项被点击时为 true
fn cred_nav_item(ui: &mut Ui, label: &str, selected: bool) -> bool {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 36.0), Sense::click());
    let bg = if selected {
        theme::bg_selected()
    } else if response.hovered() {
        theme::bg_hover()
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, CornerRadius::same(6), bg);
    if selected {
        let bar = Rect::from_min_max(
            Pos2::new(rect.left() + 3.0, rect.top() + 10.0),
            Pos2::new(rect.left() + 5.0, rect.bottom() - 10.0),
        );
        ui.painter().rect_filled(bar, CornerRadius::same(2), theme::accent());
    }
    let color = if selected {
        theme::fg_bright()
    } else {
        theme::fg_primary()
    };
    ui.painter().text(
        Pos2::new(rect.left() + 12.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::new(13.0, FontFamily::Proportional),
        color,
    );
    response.clicked()
}

/// 空值时显示未设置占位
///
/// # 参数
/// - `value`：原始值
///
/// # 返回值
/// 去除首尾空白后的展示文本
fn show_or_unset(value: &str) -> String {
    if value.trim().is_empty() {
        "未设置".to_string()
    } else {
        value.trim().to_string()
    }
}

/// 绘制仓库设置顶部的失败恢复指导横幅
///
/// # 参数
/// - `ui`：当前界面
/// - `recovery`：恢复类别、要点与原操作重试信息
///
/// # 返回值
/// `(是否点击重试, 是否关闭横幅)`
const PROXY_ENV_KEYS: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// 读取进程环境中首个非空代理环境变量，用于横幅展示
///
/// # 返回值
/// 环境变量代理地址，未设置时返回 None
fn env_proxy_url() -> Option<String> {
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

/// 恢复横幅按钮动作
#[derive(Clone, Debug, PartialEq, Eq)]
enum CredBannerAction {
    None,
    Retry,
    Dismiss,
    UseSystemProxy(String),
}

/// 绘制仓库设置恢复横幅并返回用户点击动作
///
/// # 参数
/// - `ui`：当前界面
/// - `recovery`：恢复上下文
/// - `proxy_hint`：网络代理恢复时展示的当前生效代理说明
/// - `system_proxy`：Windows 系统代理地址，未启用时为 None
///
/// # 返回值
/// 用户本帧点击的横幅动作
fn draw_cred_recovery_banner(
    ui: &mut Ui,
    recovery: &CredRecovery,
    proxy_hint: Option<&str>,
    system_proxy: Option<&str>,
) -> CredBannerAction {
    let mut action = CredBannerAction::None;
    egui::Frame::NONE
        .fill(theme::bg_card())
        .stroke(Stroke::new(1.0, theme::yellow().gamma_multiply(0.75)))
        .corner_radius(7)
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let title = match recovery.kind {
                recovery::SettingsRecoveryKind::Identity => "提交身份未配置",
                recovery::SettingsRecoveryKind::Proxy => "网络连接或代理异常",
                recovery::SettingsRecoveryKind::HttpsAuth => "HTTPS 凭据认证失败",
                recovery::SettingsRecoveryKind::SshAuth => "SSH 密钥认证失败",
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).size(13.5).strong().color(theme::fg_bright()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(egui::Button::new("关闭提示").min_size(Vec2::new(80.0, 28.0))).clicked() {
                        action = CredBannerAction::Dismiss;
                    }
                });
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!("刚才的「{}」失败，已打开对应设置页。处理步骤：", recovery.retry_label))
                    .size(12.0)
                    .color(theme::fg_secondary()),
            );
            if let Some(hint) = proxy_hint {
                ui.label(RichText::new(hint).size(12.0).color(theme::fg_primary()).strong());
            }
            for tip in &recovery.tips {
                ui.label(RichText::new(format!("• {tip}")).size(12.0).color(theme::fg_secondary()));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let text = format!("重试：{}", recovery.retry_label);
                if ui.add(primary_dialog_button(&text).min_size(Vec2::new(152.0, 30.0))).clicked() {
                    action = CredBannerAction::Retry;
                }
                if let Some(sys) = system_proxy {
                    let label = format!("用系统代理（{sys}）重试");
                    if ui.add(secondary_dialog_button(&label).min_size(Vec2::new(230.0, 30.0))).clicked() {
                        action = CredBannerAction::UseSystemProxy(sys.to_string());
                    }
                }
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new("手动确认后执行；点击会关闭设置窗口并重新运行原操作，「用系统代理重试」会先把该代理写入本仓库")
                    .size(11.5)
                    .color(theme::fg_muted()),
            );
        });
    action
}

/// 绘制身份配置页
///
/// # 参数
/// - `ui`：当前界面
/// - `state`：设置弹窗状态
/// - `actions`：收集用户动作
fn cred_identity_page(ui: &mut Ui, state: &mut CredUi, actions: &mut Vec<CredAction>) {
    cred_page_title(ui, "身份");
    cred_card(ui, |ui| {
        ui.columns(2, |cols| {
            let name_width = (cols[0].available_width() - 6.0).max(80.0);
            cols[0].label(RichText::new("用户名").size(12.0).color(theme::fg_secondary()));
            cols[0].add_space(4.0);
            cols[0].add(form_text_edit(
                egui::TextEdit::singleline(&mut state.local_name)
                    .hint_text("Zhang San")
                    .desired_width(name_width),
            ));
            let email_width = (cols[1].available_width() - 6.0).max(80.0);
            cols[1].label(RichText::new("邮箱").size(12.0).color(theme::fg_secondary()));
            cols[1].add_space(4.0);
            cols[1].add(form_text_edit(
                egui::TextEdit::singleline(&mut state.local_email)
                    .hint_text("name@example.com")
                    .desired_width(email_width),
            ));
        });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if ui.add(primary_dialog_button("保存")).clicked() {
                actions.push(CredAction::SaveLocalIdentity {
                    name: state.local_name.clone(),
                    email: state.local_email.clone(),
                });
            }
            if state.local_override && ui.button("清除本仓库设置").clicked() {
                actions.push(CredAction::ClearLocalIdentity);
            }
        });
        if !state.local_override {
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "当前使用：{} <{}>",
                    show_or_unset(&state.effective_name),
                    show_or_unset(&state.effective_email)
                ))
                .size(11.0)
                .color(theme::fg_muted()),
            );
        }
    });
}

/// 绘制远程地址配置页
///
/// # 参数
/// - `ui`：当前界面
/// - `state`：设置弹窗状态
/// - `actions`：收集用户动作
fn cred_remotes_page(ui: &mut Ui, state: &mut CredUi, actions: &mut Vec<CredAction>) {
    cred_page_title(ui, "远程地址");
    if state.remotes.is_empty() {
        ui.label(
            RichText::new("尚未添加远程地址")
                .size(11.5)
                .color(theme::fg_muted()),
        );
        ui.add_space(8.0);
    }
    for index in 0..state.remotes.len() {
        let remote = &mut state.remotes[index];
        let name = remote.name.clone();
        let dirty = remote.url.trim() != remote.original;
        cred_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&name)
                        .strong()
                        .font(FontId::new(12.0, FontFamily::Monospace))
                        .color(theme::accent()),
                );
                if dirty {
                    cred_badge(ui, "未保存", theme::yellow());
                }
            });
            ui.add_space(6.0);
            let url_width = (ui.available_width() - 6.0).max(120.0);
            ui.add(form_text_edit(
                egui::TextEdit::singleline(&mut remote.url)
                    .font(FontId::new(12.0, FontFamily::Monospace))
                    .hint_text("https://… 或 git@…")
                    .desired_width(url_width),
            ));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let can_save = dirty && !remote.url.trim().is_empty();
                if ui
                    .add_enabled(can_save, egui::Button::new("保存").min_size(Vec2::new(64.0, 28.0)))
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
                    if ui.button(label).clicked() {
                        actions.push(CredAction::SetRemoteUrl {
                            remote: name.clone(),
                            url: new_url,
                        });
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if remote.confirm_remove {
                        if ui.button("取消").clicked() {
                            remote.confirm_remove = false;
                        }
                        if ui
                            .button(RichText::new("确认删除").color(theme::red()))
                            .clicked()
                        {
                            actions.push(CredAction::RemoveRemote { name: name.clone() });
                        }
                    } else if ui.button("删除").clicked() {
                        remote.confirm_remove = true;
                    }
                });
            });
        });
        ui.add_space(8.0);
    }

    cred_card(ui, |ui| {
        ui.label(
            RichText::new("添加远程")
                .strong()
                .size(12.5)
                .color(theme::fg_primary()),
        );
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("名称").size(12.0).color(theme::fg_secondary()));
            ui.add(form_text_edit(
                egui::TextEdit::singleline(&mut state.new_remote_name)
                    .hint_text("origin")
                    .desired_width(180.0),
            ));
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("地址").size(12.0).color(theme::fg_secondary()));
            let add_width = (ui.available_width() - 10.0).max(140.0);
            ui.add(form_text_edit(
                egui::TextEdit::singleline(&mut state.new_remote_url)
                    .font(FontId::new(12.0, FontFamily::Monospace))
                    .hint_text("https://… 或 git@…")
                    .desired_width(add_width),
            ));
        });
        ui.add_space(10.0);
        if ui.add(primary_dialog_button("添加")).clicked() {
            actions.push(CredAction::AddRemote {
                name: state.new_remote_name.clone(),
                url: state.new_remote_url.clone(),
            });
        }
    });
}

/// 绘制无上游拉取弹窗的主体选项与预览
///
/// # 参数
/// - `ui`：当前界面
/// - `prompt`：弹窗可编辑状态
/// - `action`：收集用户动作
fn draw_upstream_pull_body(
    ui: &mut Ui,
    prompt: &mut UpstreamPullPrompt,
    action: &mut Option<UpstreamPromptAction>,
) {
    if prompt.remotes.is_empty() {
        ui.label(
            RichText::new("当前仓库还没有配置远程仓库，无法拉取远程分支")
                .size(12.5)
                .color(theme::yellow()),
        );
        ui.add_space(8.0);
        if ui.add(primary_dialog_button("去添加远程地址")).clicked() {
            *action = Some(UpstreamPromptAction::AddRemote);
        }
        return;
    }
    draw_upstream_target_pickers(ui, prompt);
    ui.add_space(10.0);
    draw_upstream_pull_modes(ui, prompt);
    ui.add_space(10.0);
    draw_upstream_preview(ui, prompt);
}

/// 绘制无上游拉取弹窗的远程与远程分支选择行
///
/// # 参数
/// - `ui`：当前界面
/// - `prompt`：弹窗可编辑状态
fn draw_upstream_target_pickers(ui: &mut Ui, prompt: &mut UpstreamPullPrompt) {
    let remote_names = prompt.remotes.clone();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(RichText::new("远程").size(12.0).color(theme::fg_secondary()));
        egui::ComboBox::from_id_salt(("upstream_pull_remote", &prompt.branch))
            .selected_text(if prompt.selected_remote.is_empty() {
                "未选择".to_string()
            } else {
                prompt.selected_remote.clone()
            })
            .width(140.0)
            .show_ui(ui, |ui| {
                for remote in &remote_names {
                    if ui.selectable_label(prompt.selected_remote == *remote, remote).clicked() {
                        prompt.selected_remote = remote.clone();
                        let head = prompt
                            .remote_heads
                            .iter()
                            .find(|(name, _)| name == remote)
                            .map(|(_, h)| h.as_str())
                            .unwrap_or("");
                        prompt.remote_branch = recovery::default_remote_branch_for(
                            &prompt.remote_branches,
                            remote,
                            &prompt.branch,
                            head,
                        );
                        ui.close();
                    }
                }
            });
        ui.label(RichText::new("远程分支").size(12.0).color(theme::fg_secondary()));
        let candidates = upstream_branch_candidates(
            &prompt.remote_branches,
            &prompt.selected_remote,
            &prompt.branch,
            &prompt.remote_branch,
        );
        egui::ComboBox::from_id_salt(("upstream_pull_branch", &prompt.branch))
            .selected_text(if prompt.remote_branch.is_empty() {
                "未选择".to_string()
            } else {
                prompt.remote_branch.clone()
            })
            .width(210.0)
            .show_ui(ui, |ui| {
                for candidate in &candidates {
                    if ui.selectable_label(prompt.remote_branch == *candidate, candidate).clicked() {
                        prompt.remote_branch = candidate.clone();
                        ui.close();
                    }
                }
            });
    });
    if !prompt.remote_branch.is_empty() && prompt.remote_branch != prompt.branch {
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!(
                "本地分支「{}」与所选远程分支名称不同，将关联到「{}/{}」",
                prompt.branch, prompt.selected_remote, prompt.remote_branch
            ))
            .size(11.5)
            .color(theme::fg_secondary()),
        );
    }
}

/// 绘制拉取指定远程分支窗口的内容区
///
/// # 参数
/// - `ui`：当前界面
/// - `root`：仓库根目录
/// - `prompt`：窗口可编辑状态
/// - `action`：收集用户动作
/// - `close`：收集关闭标记
fn draw_pull_from_body(
    ui: &mut Ui,
    root: &Path,
    prompt: &mut PullFromPrompt,
    action: &mut Option<PullFromAction>,
    close: &mut bool,
) {
    if prompt.remotes.is_empty() {
        ui.label(
            RichText::new("当前仓库还没有配置远程仓库，无法拉取远程分支")
                .size(12.5)
                .color(theme::yellow()),
        );
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ui.add(primary_dialog_button("去添加远程地址")).clicked() {
                *action = Some(PullFromAction::AddRemote);
            }
            if ui.add(secondary_dialog_button("取消")).clicked() {
                *close = true;
            }
        });
        return;
    }
    draw_pull_from_pickers(ui, root, prompt);
    ui.add_space(10.0);
    ui.checkbox(
        &mut prompt.rebase,
        RichText::new("使用变基方式拉取（git pull --rebase，不改上游绑定）").size(12.0),
    );
    ui.add_space(10.0);
    draw_pull_from_preview(ui, prompt);
    ui.add_space(14.0);
    draw_pull_from_buttons(ui, prompt, action, close);
}

/// 绘制拉取指定远程分支窗口的远程与分支选择行
///
/// # 参数
/// - `ui`：当前界面
/// - `root`：仓库根目录
/// - `prompt`：窗口可编辑状态
fn draw_pull_from_pickers(ui: &mut Ui, root: &Path, prompt: &mut PullFromPrompt) {
    let remote_names = prompt.remotes.clone();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(RichText::new("远程").size(12.0).color(theme::fg_secondary()));
        egui::ComboBox::from_id_salt("pull_from_remote")
            .selected_text(if prompt.selected_remote.is_empty() {
                "未选择".to_string()
            } else {
                prompt.selected_remote.clone()
            })
            .width(130.0)
            .show_ui(ui, |ui| {
                for remote in &remote_names {
                    if ui.selectable_label(prompt.selected_remote == *remote, remote).clicked() {
                        prompt.selected_remote = remote.clone();
                        let head = creds::remote_head_branch(root, remote);
                        prompt.remote_branch = recovery::default_remote_branch_for(
                            &prompt.remote_branches,
                            remote,
                            &prompt.branch,
                            &head,
                        );
                        ui.close();
                    }
                }
            });
        ui.label(RichText::new("远程分支").size(12.0).color(theme::fg_secondary()));
        let candidates = upstream_branch_candidates(
            &prompt.remote_branches,
            &prompt.selected_remote,
            &prompt.branch,
            &prompt.remote_branch,
        );
        egui::ComboBox::from_id_salt("pull_from_branch")
            .selected_text(if prompt.remote_branch.is_empty() {
                "输入或选择分支".to_string()
            } else {
                prompt.remote_branch.clone()
            })
            .width(210.0)
            .show_ui(ui, |ui| {
                ui.set_min_width(210.0);
                ui.add(form_text_edit(
                    egui::TextEdit::singleline(&mut prompt.remote_branch).hint_text("分支名，可手动输入"),
                ));
                ui.separator();
                for candidate in &candidates {
                    if ui.selectable_label(prompt.remote_branch == *candidate, candidate).clicked() {
                        prompt.remote_branch = candidate.clone();
                        ui.close();
                    }
                }
            });
    });
    let current_target = (prompt.selected_remote.clone(), prompt.remote_branch.clone());
    if prompt.checked_target != current_target {
        prompt.unrelated_reason =
            pull_from_unrelated_block(root, &prompt.selected_remote, &prompt.remote_branch);
        prompt.checked_target = current_target;
    }
}

/// 绘制拉取指定远程分支窗口的方向与命令预览
///
/// # 参数
/// - `ui`：当前界面
/// - `prompt`：窗口当前选择
fn draw_pull_from_preview(ui: &mut Ui, prompt: &PullFromPrompt) {
    egui::Frame::NONE
        .fill(theme::bg_card())
        .stroke(Stroke::new(1.0, theme::border_soft()))
        .corner_radius(6)
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(format!(
                    "拉取方向：{}/{}  →  合并进当前分支 {}",
                    prompt.selected_remote, prompt.remote_branch, prompt.branch
                ))
                .size(12.5)
                .strong()
                .color(theme::fg_bright()),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "等价命令：{}",
                    recovery::pull_once_command(
                        &prompt.selected_remote,
                        &prompt.remote_branch,
                        prompt.rebase
                    )
                ))
                .size(12.0)
                .color(theme::fg_secondary()),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new("不会修改当前分支的上游配置，也不会改动或推送到其他分支")
                    .size(11.5)
                    .color(theme::fg_muted()),
            );
            if let Some(reason) = &prompt.unrelated_reason {
                ui.add_space(6.0);
                ui.label(RichText::new(reason).size(12.0).color(theme::yellow()));
            }
        });
}

/// 绘制拉取指定远程分支窗口底部按钮
///
/// # 参数
/// - `ui`：当前界面
/// - `prompt`：窗口当前选择
/// - `action`：收集用户动作
/// - `close`：收集关闭标记
fn draw_pull_from_buttons(
    ui: &mut Ui,
    prompt: &PullFromPrompt,
    action: &mut Option<PullFromAction>,
    close: &mut bool,
) {
    let ready = !prompt.selected_remote.is_empty()
        && !prompt.remote_branch.trim().is_empty()
        && prompt.unrelated_reason.is_none();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        if ui.add_enabled(ready, primary_dialog_button("拉取到当前分支")).clicked() {
            *action = Some(PullFromAction::Run);
        }
        if ui
            .add_enabled(
                !prompt.selected_remote.is_empty(),
                egui::Button::new("仅获取该远程更新").min_size(Vec2::new(116.0, 30.0)),
            )
            .on_hover_text("只执行 git fetch <远程> --prune 更新快照，不合并代码")
            .clicked()
        {
            *action = Some(PullFromAction::FetchOnly);
        }
        if ui.add(secondary_dialog_button("取消")).clicked() {
            *close = true;
        }
    });
}

/// 绘制无上游拉取弹窗的两种处理方式单选
///
/// # 参数
/// - `ui`：当前界面
/// - `prompt`：弹窗可编辑状态
fn draw_upstream_pull_modes(ui: &mut Ui, prompt: &mut UpstreamPullPrompt) {
    ui.radio_value(
        &mut prompt.mode,
        UpstreamPullMode::BindAndPull,
        RichText::new("给当前分支绑定上游分支（推荐，以后直接点「拉取」即可）")
            .size(12.5)
            .color(theme::fg_primary()),
    );
    ui.add_space(4.0);
    ui.radio_value(
        &mut prompt.mode,
        UpstreamPullMode::OnceOnly,
        RichText::new("只拉取这一次，手动指定远程分支，不修改上游配置")
            .size(12.5)
            .color(theme::fg_primary()),
    );
}

/// 绘制无上游拉取弹窗的命令与影响预览卡片
///
/// # 参数
/// - `ui`：当前界面
/// - `prompt`：弹窗当前选择
fn draw_upstream_preview(ui: &mut Ui, prompt: &UpstreamPullPrompt) {
    egui::Frame::NONE
        .fill(theme::bg_root())
        .stroke(Stroke::new(1.0, theme::border_soft()))
        .corner_radius(7)
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let mono = FontId::new(12.0, FontFamily::Monospace);
            if prompt.mode == UpstreamPullMode::BindAndPull {
                ui.label(RichText::new(format!(
                    "跟踪关系：{} → {}/{}",
                    prompt.branch, prompt.selected_remote, prompt.remote_branch
                )).font(mono.clone()).color(theme::fg_primary()));
                let cmd = if prompt.rebase { "git pull --rebase" } else { "git pull" };
                ui.label(RichText::new(format!("拉取命令：{cmd}")).font(mono).color(theme::fg_primary()));
                ui.label(RichText::new("只写入当前仓库的跟踪配置，不修改全局 git 配置")
                    .size(11.5).color(theme::fg_muted()));
            } else {
                let cmd = recovery::pull_once_command(
                    &prompt.selected_remote, &prompt.remote_branch, prompt.rebase,
                );
                ui.label(RichText::new(format!("执行命令：{cmd}")).font(mono).color(theme::fg_primary()));
                ui.label(RichText::new("本次不保存上游绑定，下次点「拉取」仍需先设置")
                    .size(11.5).color(theme::fg_muted()));
            }
            if !recovery::has_fetched_remote_branch(
                &prompt.remote_branches, &prompt.selected_remote, &prompt.remote_branch,
            ) {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "本地暂未记录远程分支 {}/{}（可能尚未获取）；若远程没有该分支，拉取会失败",
                        prompt.selected_remote, prompt.remote_branch
                    ))
                    .size(11.5)
                    .color(theme::yellow()),
                );
            }
        });
}

/// 绘制无上游拉取弹窗底部操作按钮行
///
/// # 参数
/// - `ui`：当前界面
/// - `prompt`：弹窗当前选择
/// - `action`：收集用户动作
/// - `close`：置为 true 时关闭弹窗
fn upstream_prompt_buttons(
    ui: &mut Ui,
    prompt: &UpstreamPullPrompt,
    action: &mut Option<UpstreamPromptAction>,
    close: &mut bool,
) {
    let ready = !prompt.selected_remote.is_empty() && !prompt.remote_branch.is_empty();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let primary_text = if prompt.mode == UpstreamPullMode::BindAndPull {
            "绑定并拉取"
        } else {
            "仅本次拉取"
        };
        if ui.add_enabled(ready, primary_dialog_button(primary_text)).clicked() {
            *action = Some(UpstreamPromptAction::RunPull);
        }
        if prompt.mode == UpstreamPullMode::BindAndPull
            && ui.add_enabled(ready, egui::Button::new("仅保存绑定").min_size(Vec2::new(96.0, 30.0))).clicked()
        {
            *action = Some(UpstreamPromptAction::SaveBindingOnly);
        }
        if prompt.remote_branch == prompt.branch
            && ui.add_enabled(ready, egui::Button::new("首次推送并绑定上游").min_size(Vec2::new(148.0, 30.0)))
                .on_hover_text(format!(
                    "执行 {}，适合刚新建、远程还没有的分支",
                    recovery::push_upstream_command(&prompt.selected_remote, &prompt.branch)
                ))
                .clicked()
        {
            *action = Some(UpstreamPromptAction::PushAndBind);
        }
        if ui.add(secondary_dialog_button("取消")).clicked() {
            *close = true;
        }
    });
}

/// 按所选远程名过滤远程分支列表
///
/// # 参数
/// - `remote_branches`：（完整远程分支名, 顶端哈希）列表
/// - `remotes`：仓库配置的远程名列表
/// - `filter`：选中的远程名，空字符串表示不过滤
///
/// # 返回值
/// 符合远程筛选条件的远程分支列表
fn filter_remote_branches_by_remote(
    remote_branches: &[(String, String)],
    remotes: &[String],
    filter: &str,
) -> Vec<(String, String)> {
    if filter.is_empty() {
        return remote_branches.to_vec();
    }
    remote_branches
        .iter()
        .filter(|(name, _)| split_remote_branch(name, remotes).0 == filter)
        .cloned()
        .collect()
}

/// 绘制分支管理窗口顶部标题、获取按钮与远程筛选行
///
/// # 参数
/// - `ui`：当前界面
/// - `session`：当前仓库会话
/// - `idle`：当前没有后台任务在运行
/// - `state`：窗口筛选与缓存状态
/// - `action`：收集分支管理动作
/// - `close`：收集关闭标记
fn draw_branch_mgr_header(
    ui: &mut Ui,
    session: &RepoSession,
    idle: bool,
    state: &mut BranchMgrState,
    action: &mut Option<BranchMgrAction>,
    close: &mut bool,
) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("分支管理").size(16.5).strong().color(theme::fg_bright()));
        ui.add_space(4.0);
        ui.label(RichText::new(session.root.display().to_string()).size(12.0).color(theme::fg_muted()));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.button("关闭").clicked() {
                *close = true;
            }
        });
    });
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if ui.add_enabled(idle, egui::Button::new("获取全部远程分支")).clicked() {
            *action = Some(BranchMgrAction::FetchAll);
        }
        let filter_text = if state.filter_remote.is_empty() {
            "全部远程".to_string()
        } else {
            state.filter_remote.clone()
        };
        egui::ComboBox::from_id_salt("branch_mgr_remote_filter")
            .selected_text(filter_text)
            .width(140.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut state.filter_remote, String::new(), "全部远程");
                for remote in &session.remotes {
                    ui.selectable_value(&mut state.filter_remote, remote.clone(), remote);
                }
            });
        if ui.button("+ 新建本地分支").clicked() {
            let at = session.head_commit.clone().unwrap_or_default();
            *action = Some(BranchMgrAction::ViaSide(SideAction::NewBranchAt(at)));
        }
        ui.label(
            RichText::new("管理窗口只执行你点击的操作，不会自动合并或覆盖其他分支")
                .size(11.5)
                .color(theme::fg_muted()),
        );
    });
}

/// 绘制本地分支管理区块
///
/// # 参数
/// - `ui`：当前界面
/// - `tracks`：本地分支及其上游快照
/// - `idle`：当前没有后台任务在运行
/// - `action`：收集分支管理动作
fn draw_branch_mgr_local_section(
    ui: &mut Ui,
    tracks: &[creds::BranchTrack],
    idle: bool,
    action: &mut Option<BranchMgrAction>,
) {
    ui.label(RichText::new(format!("本地分支（{}）", tracks.len())).size(13.0).strong().color(theme::fg_bright()));
    ui.add_space(4.0);
    egui::Grid::new("branch_mgr_local_grid")
        .num_columns(3)
        .spacing(Vec2::new(16.0, 6.0))
        .show(ui, |ui| {
            for label in ["分支名", "上游分支", "操作"] {
                ui.label(RichText::new(label).size(11.5).color(theme::fg_muted()));
            }
            ui.end_row();
            for track in tracks {
                ui.horizontal(|ui| {
                    ui.label(
                        if track.is_head {
                            RichText::new(&track.name).strong().color(theme::accent())
                        } else {
                            RichText::new(&track.name).color(theme::fg_primary())
                        },
                    );
                    if track.is_head {
                        ui.label(RichText::new("HEAD").size(11.0).color(theme::fg_muted()));
                    }
                });
                if track.upstream.is_empty() {
                    ui.label(RichText::new("未设置").size(12.0).color(theme::fg_muted()));
                } else {
                    ui.label(RichText::new(&track.upstream).size(12.0).color(theme::fg_secondary()));
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    if ui.add_enabled(!track.is_head && idle, egui::Button::new("切换")).clicked() {
                        *action = Some(BranchMgrAction::SwitchLocal(track.name.clone()));
                    }
                    if ui
                        .add_enabled(track.is_head && track.has_upstream() && idle, egui::Button::new("拉取"))
                        .clicked()
                    {
                        *action = Some(BranchMgrAction::PullUpstream);
                    }
                    if ui.add_enabled(track.is_head && idle, egui::Button::new("推送")).clicked() {
                        *action = Some(BranchMgrAction::ViaSide(SideAction::PushCurrent));
                    }
                    if ui.button("上游设置").clicked() {
                        *action = Some(BranchMgrAction::ViaSide(SideAction::UpstreamSettings));
                    }
                    if ui.button("重命名").clicked() {
                        *action = Some(BranchMgrAction::ViaSide(SideAction::RenameBranch(track.name.clone())));
                    }
                    if ui.add_enabled(!track.is_head && idle, egui::Button::new("删除")).clicked() {
                        *action = Some(BranchMgrAction::ViaSide(SideAction::DeleteBranch(track.name.clone())));
                    }
                });
                ui.end_row();
            }
        });
}

/// 绘制远程分支管理区块
///
/// # 参数
/// - `ui`：当前界面
/// - `rows`：已按远程筛选的（完整远程分支名, 顶端哈希）列表
/// - `session`：当前仓库会话
/// - `idle`：当前没有后台任务在运行
/// - `action`：收集分支管理动作
fn draw_branch_mgr_remote_section(
    ui: &mut Ui,
    rows: &[(String, String)],
    session: &RepoSession,
    idle: bool,
    action: &mut Option<BranchMgrAction>,
) {
    ui.label(RichText::new(format!("远程分支（{}）", rows.len())).size(13.0).strong().color(theme::fg_bright()));
    ui.label(
        RichText::new("显示完整「远程名/分支名」快照；拉取到当前分支前会先弹出方向确认窗口")
            .size(11.5)
            .color(theme::fg_muted()),
    );
    ui.add_space(4.0);
    if rows.is_empty() {
        ui.label(RichText::new("没有匹配的远程分支，可点击上方「获取全部远程分支」刷新").size(12.0).color(theme::fg_muted()));
        return;
    }
    egui::Grid::new("branch_mgr_remote_grid")
        .num_columns(3)
        .spacing(Vec2::new(16.0, 6.0))
        .show(ui, |ui| {
            for label in ["远程分支", "对应本地分支", "操作"] {
                ui.label(RichText::new(label).size(11.5).color(theme::fg_muted()));
            }
            ui.end_row();
            for (name, hash) in rows {
                let local_name = repo::local_name_of_remote(name, &session.remotes);
                let has_local = session.branches.iter().any(|b| b == &local_name);
                let is_local_head = session.branch_head.as_deref() == Some(local_name.as_str());
                let (remote, short) = split_remote_branch(name, &session.remotes);
                ui.label(RichText::new(name).color(theme::purple()));
                if has_local {
                    ui.label(RichText::new(format!("本地分支 {local_name}")).size(12.0).color(theme::fg_secondary()));
                } else {
                    ui.label(RichText::new("未检出为本地分支").size(12.0).color(theme::fg_muted()));
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    if has_local {
                        if ui.add_enabled(!is_local_head && idle, egui::Button::new("切换本地")).clicked() {
                            *action = Some(BranchMgrAction::SwitchLocal(local_name.clone()));
                        }
                    } else if ui.add_enabled(idle, egui::Button::new("检出本地")).clicked() {
                        *action = Some(BranchMgrAction::CheckoutRemoteOrSwitch(name.clone()));
                    }
                    if ui
                        .add_enabled(idle && session.branch_head.is_some(), egui::Button::new("拉取到当前…"))
                        .clicked()
                    {
                        *action = Some(BranchMgrAction::PullFrom {
                            remote: remote.clone(),
                            branch: short.clone(),
                        });
                    }
                    if ui.button("新建分支").clicked() {
                        *action = Some(BranchMgrAction::ViaSide(SideAction::NewBranchAt(hash.clone())));
                    }
                    if ui.add_enabled(idle, egui::Button::new("删除远程")).clicked() {
                        *action = Some(BranchMgrAction::ViaSide(SideAction::DeleteRemoteBranch(name.clone())));
                    }
                });
                ui.end_row();
            }
        });
}

/// 生成远程分支列表行的悬停说明
///
/// # 参数
/// - `name`：完整远程分支名（如 `web/main`）
/// - `remotes`：仓库远程名列表
///
/// # 返回值
/// 包含完整引用、所属远程与分支名的多行说明
fn remote_branch_hover(name: &str, remotes: &[String]) -> String {
    let (remote_name, branch_short) = split_remote_branch(name, remotes);
    format!(
        "远程分支 {name}\n远程：{remote_name} ｜ 分支：{branch_short}\n单击定位提交，右键检出或管理"
    )
}

/// 绘制本地分支右键菜单
///
/// # 参数
/// - `ui`：菜单界面
/// - `name`：本地分支名
/// - `hash`：分支顶端提交哈希
/// - `is_head`：是否当前分支
/// - `has_upstream`：是否已设置上游跟踪
/// - `action`：收集侧栏动作
fn draw_local_branch_menu(
    ui: &mut Ui,
    name: &str,
    hash: &str,
    is_head: bool,
    has_upstream: bool,
    action: &mut Option<SideAction>,
) {
    ui.set_min_width(230.0);
    if ui.button("打开分支管理…").clicked() {
        *action = Some(SideAction::OpenBranchManager); ui.close();
    }
    ui.separator();
    if is_head {
        if ui
            .add_enabled(has_upstream, egui::Button::new("拉取上游更新"))
            .on_hover_text("只拉取当前分支的上游，不会拉取其他分支")
            .clicked()
        {
            *action = Some(SideAction::PullUpstream);
            ui.close();
        }
        if ui.button("推送当前分支").clicked() {
            *action = Some(SideAction::PushCurrent);
            ui.close();
        }
        ui.separator();
    }
    if ui
        .add_enabled(!is_head, egui::Button::new("检出分支"))
        .clicked()
    {
        *action = Some(SideAction::CheckoutBranch(name.to_string()));
        ui.close();
    }
    if ui
        .add_enabled(!is_head, egui::Button::new("合并到当前分支"))
        .clicked()
    {
        *action = Some(SideAction::Merge(name.to_string()));
        ui.close();
    }
    if ui
        .add_enabled(!is_head, egui::Button::new("合并并创建合并提交"))
        .clicked()
    {
        *action = Some(SideAction::MergeNoFf(name.to_string()));
        ui.close();
    }
    if ui
        .add_enabled(!is_head, egui::Button::new("压缩合并（Squash）…"))
        .clicked()
    {
        *action = Some(SideAction::MergeSquash(name.to_string()));
        ui.close();
    }
    ui.separator();
    if ui.button("上游跟踪设置…").clicked() { *action = Some(SideAction::UpstreamSettings); ui.close(); }
    if ui.button("重命名分支…").clicked() { *action = Some(SideAction::RenameBranch(name.to_string())); ui.close(); }
    if ui.button("在此新建标签…").clicked() { *action = Some(SideAction::NewTagAt(hash.to_string())); ui.close(); }
    ui.separator();
    if ui.add_enabled(!is_head, egui::Button::new("删除分支")).clicked() {
        *action = Some(SideAction::DeleteBranch(name.to_string())); ui.close();
    }
}

/// 绘制远程分支右键菜单
///
/// # 参数
/// - `ui`：菜单界面
/// - `name`：完整远程分支名
/// - `hash`：远程分支顶端提交哈希
/// - `session`：当前仓库会话
/// - `action`：收集侧栏动作
fn draw_remote_branch_menu(
    ui: &mut Ui,
    name: &str,
    hash: &str,
    session: &RepoSession,
    action: &mut Option<SideAction>,
) {
    ui.set_min_width(240.0);
    if ui.button("打开分支管理…").clicked() {
        *action = Some(SideAction::OpenBranchManager); ui.close();
    }
    ui.separator();
    let local_name = repo::local_name_of_remote(name, &session.remotes);
    let has_local = session.branches.iter().any(|b| b == &local_name);
    let is_local_head = session.branch_head.as_deref() == Some(local_name.as_str());
    if has_local {
        if ui
            .add_enabled(!is_local_head, egui::Button::new(format!("切换到本地分支 {local_name}")))
            .clicked()
        {
            *action = Some(SideAction::CheckoutBranch(local_name.clone()));
            ui.close();
        }
    } else if ui.button("检出为本地分支").clicked() {
        *action = Some(SideAction::CheckoutRemote(name.to_string()));
        ui.close();
    }
    if let Some(current) = session.branch_head.as_deref() {
        if ui
            .button(format!("拉取到当前分支（{current}）…"))
            .on_hover_text("先弹出确认窗口核对方向；不会修改上游绑定")
            .clicked()
        {
            *action = Some(SideAction::PullRemoteIntoCurrent(name.to_string()));
            ui.close();
        }
    }
    if ui.button("基于它新建分支…").clicked() {
        *action = Some(SideAction::NewBranchAt(hash.to_string()));
        ui.close();
    }
    if session.head_commit.as_deref().map_or(true, |h| h != hash)
        && ui.button("与当前分支比较").clicked()
    {
        *action = Some(SideAction::CompareRemoteWithCurrent(hash.to_string()));
        ui.close();
    }
    ui.separator();
    if ui.button("删除远程分支…").clicked() {
        *action = Some(SideAction::DeleteRemoteBranch(name.to_string()));
        ui.close();
    }
}

/// 绘制本地分支上游跟踪页
///
/// # 参数
/// - `ui`：当前界面
/// - `state`：设置弹窗状态
/// - `actions`：收集用户动作
fn cred_branches_page(ui: &mut Ui, state: &mut CredUi, actions: &mut Vec<CredAction>) {
    cred_page_title(ui, "分支跟踪");
    let remote_names: Vec<String> = state.remotes.iter().map(|remote| remote.name.clone()).collect();
    if remote_names.is_empty() {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("尚未添加远程地址")
                    .size(11.5)
                    .color(theme::fg_muted()),
            );
            if ui.button("去添加").clicked() {
                state.section = CredSection::Remotes;
            }
        });
        ui.add_space(8.0);
    }
    if state.branches.is_empty() {
        ui.label(
            RichText::new("暂无本地分支")
                .size(11.5)
                .color(theme::fg_muted()),
        );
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
                        .color(theme::fg_primary()),
                );
                if branch.is_head {
                    cred_badge(ui, "当前", theme::accent());
                }
                ui.label(RichText::new("→").size(12.0).color(theme::fg_muted()));
                if branch.has_upstream && !branch.upstream.is_empty() {
                    ui.label(
                        RichText::new(&branch.upstream)
                            .size(12.0)
                            .color(theme::fg_primary()),
                    );
                    if !saved_exists {
                        ui.label(
                            RichText::new("（尚未拉取）")
                                .size(11.0)
                                .color(theme::yellow()),
                        );
                    }
                } else {
                    ui.label(
                        RichText::new("未设置")
                            .size(11.5)
                            .color(theme::fg_muted()),
                    );
                }
            });
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("远程").size(11.0).color(theme::fg_muted()));
                egui::ComboBox::from_id_salt(format!("cred_branch_remote_{branch_name}"))
                    .selected_text(if branch.selected_remote.is_empty() {
                        "未选择".to_string()
                    } else {
                        branch.selected_remote.clone()
                    })
                    .width(124.0)
                    .show_ui(ui, |ui| {
                        if remote_names.is_empty() {
                            ui.label(RichText::new("没有远程").size(11.0).color(theme::fg_muted()));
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
                ui.label(RichText::new("远程分支").size(11.0).color(theme::fg_muted()));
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
                                    .color(theme::fg_muted()),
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
                    .add_enabled(can_save, egui::Button::new("保存"))
                    .clicked()
                {
                    actions.push(CredAction::SetUpstream {
                        branch: branch_name.clone(),
                        remote: branch.selected_remote.clone(),
                        remote_branch: branch.selected_branch.clone(),
                    });
                }
                if branch.has_upstream && ui.button("取消跟踪").clicked() {
                    actions.push(CredAction::UnsetUpstream {
                        branch: branch_name.clone(),
                    });
                }
            });
        });
        ui.add_space(6.0);
    }
}

/// 绘制 SSH 密钥页
///
/// # 参数
/// - `ui`：当前界面
/// - `state`：设置弹窗状态
/// - `actions`：收集用户动作
/// - `active_key`：当前选中的密钥路径
/// - `ctx`：egui 上下文
fn cred_ssh_page(
    ui: &mut Ui,
    state: &mut CredUi,
    actions: &mut Vec<CredAction>,
    active_key: &Option<String>,
    ctx: &egui::Context,
) {
    cred_page_title(ui, "SSH 密钥");
    cred_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("使用密钥").size(11.5).color(theme::fg_secondary()));
            let active_text = active_key
                .as_ref()
                .and_then(|path| {
                    state
                        .keys
                        .iter()
                        .find(|key| key.path.to_string_lossy() == path.as_str())
                        .map(|key| format!("{}（{}）", key.name, key.kind))
                })
                .unwrap_or_else(|| "默认（系统 SSH）".to_string());
            egui::ComboBox::from_id_salt("ssh_key_picker")
                .selected_text(active_text)
                .width(340.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(active_key.is_none(), "默认（系统 SSH）")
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
    });
    ui.add_space(6.0);
    cred_card(ui, |ui| {
        ui.label(
            RichText::new(format!("密钥列表（{}）", state.keys.len()))
                .strong()
                .size(12.5)
                .color(theme::fg_primary()),
        );
        ui.add_space(4.0);
        if state.keys.is_empty() {
            ui.label(
                RichText::new("未找到密钥对")
                    .size(11.5)
                    .color(theme::fg_muted()),
            );
        }
        for key in &state.keys {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&key.name)
                        .strong()
                        .font(FontId::new(11.5, FontFamily::Monospace))
                        .color(theme::fg_primary()),
                );
                cred_badge(ui, &key.kind, theme::fg_secondary());
                if ui.button("复制公钥").clicked() {
                    ctx.copy_text(key.public_key.clone());
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(key.path.display().to_string())
                            .size(10.5)
                            .color(theme::fg_muted()),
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
                .size(12.5)
                .color(theme::fg_primary()),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("文件名").size(12.0).color(theme::fg_secondary()));
            ui.add(form_text_edit(
                egui::TextEdit::singleline(&mut state.new_key_name)
                    .hint_text("id_ed25519_work")
                    .desired_width(170.0),
            ));
            ui.label(RichText::new("备注").size(12.0).color(theme::fg_secondary()));
            ui.add(form_text_edit(
                egui::TextEdit::singleline(&mut state.new_key_comment)
                    .hint_text("邮箱")
                    .desired_width(150.0),
            ));
            if ui.button("生成密钥").clicked() {
                actions.push(CredAction::GenerateKey {
                    name: state.new_key_name.clone(),
                    comment: state.new_key_comment.clone(),
                });
            }
        });
    });
    ui.add_space(8.0);
    cred_card(ui, |ui| {
        ui.label(
            RichText::new("测试连接")
                .strong()
                .size(12.5)
                .color(theme::fg_primary()),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("主机").size(12.0).color(theme::fg_secondary()));
            ui.add(form_text_edit(
                egui::TextEdit::singleline(&mut state.host)
                    .hint_text("github.com")
                    .desired_width(200.0),
            ));
            if ui
                .add_enabled(
                    !state.testing,
                    egui::Button::new(if state.testing {
                        "测试中…"
                    } else {
                        "测试连接"
                    }),
                )
                .clicked()
            {
                actions.push(CredAction::TestSsh {
                    host: state.host.clone(),
                });
            }
            if state.testing {
                ui.spinner();
            }
        });
        if let Some(output) = &state.test_output {
            ui.add_space(4.0);
            let status_color = if output.starts_with("连接成功") {
                Some(theme::green())
            } else if output.starts_with("连接失败") {
                Some(theme::red())
            } else {
                None
            };
            let mut frame = egui::Frame::NONE
                .fill(theme::bg_input())
                .corner_radius(5)
                .inner_margin(Margin::symmetric(9, 6));
            if let Some(c) = status_color {
                frame = frame.stroke(Stroke::new(1.0, c));
            }
            frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                for (idx, line) in output.lines().enumerate() {
                    let color = if idx == 0 {
                        status_color.unwrap_or(theme::fg_primary())
                    } else {
                        theme::fg_secondary()
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(line)
                                .font(FontId::new(11.0, FontFamily::Monospace))
                                .color(color),
                        )
                        .truncate(),
                    );
                }
            });
        }
    });
}

/// 绘制 HTTPS 凭据助手页
///
/// # 参数
/// - `ui`：当前界面
/// - `state`：设置弹窗状态
/// - `actions`：收集用户动作
fn cred_https_page(ui: &mut Ui, state: &mut CredUi, actions: &mut Vec<CredAction>) {
    cred_page_title(ui, "HTTPS 凭据");
    cred_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("凭据助手").size(11.5).color(theme::fg_secondary()));
            cred_badge(
                ui,
                &if state.helper_current.is_empty() {
                    "未设置".to_string()
                } else {
                    state.helper_current.clone()
                },
                if state.helper_current.is_empty() {
                    theme::fg_muted()
                } else {
                    theme::green()
                },
            );
            if !state.helper_global.is_empty() {
                ui.label(
                    RichText::new(format!("全局默认：{}", state.helper_global))
                        .size(11.0)
                        .color(theme::fg_muted()),
                );
            }
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("常用").size(12.0).color(theme::fg_secondary()));
            for preset in ["manager", "manager-core", "store", "cache"] {
                if ui.button(preset).clicked() {
                    state.helper_input = preset.to_string();
                }
            }
        });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let input_width = (ui.available_width() - 100.0).max(180.0);
            ui.add(form_text_edit(
                egui::TextEdit::singleline(&mut state.helper_input)
                    .hint_text("例如 manager（留空则清除）")
                    .desired_width(input_width),
            ));
            if ui.add(primary_dialog_button("保存")).clicked() {
                actions.push(CredAction::SaveHelper(state.helper_input.clone()));
            }
        });
        if state.helper_input.contains("store") {
            ui.add_space(4.0);
            ui.label(
                RichText::new("注意：store 会明文保存密码，推荐使用 manager")
                    .size(11.0)
                    .color(theme::yellow()),
            );
        }
    });
}

/// 绘制 Git 网络代理页
///
/// # 参数
/// - `ui`：当前界面
/// - `state`：设置弹窗状态
/// - `actions`：收集用户动作
fn cred_proxy_page(ui: &mut Ui, state: &mut CredUi, actions: &mut Vec<CredAction>) {
    cred_page_title(ui, "网络代理");
    let system_proxy = creds::windows_system_proxy().unwrap_or_default();
    cred_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("当前代理").size(11.5).color(theme::fg_secondary()));
            cred_badge(
                ui,
                &if state.proxy_current.is_empty() {
                    "未设置".to_string()
                } else {
                    state.proxy_current.clone()
                },
                if state.proxy_current.is_empty() {
                    theme::fg_muted()
                } else {
                    theme::green()
                },
            );
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!(
                "系统代理：{}",
                if system_proxy.is_empty() {
                    "未启用".to_string()
                } else {
                    system_proxy.clone()
                }
            ))
            .size(11.0)
            .color(theme::fg_muted()),
        );
        if !state.proxy_global.is_empty() {
            ui.label(
                RichText::new(format!("全局默认：{}", state.proxy_global))
                    .size(11.0)
                    .color(theme::fg_muted()),
            );
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let input_width = (ui.available_width() - 100.0).max(180.0);
            ui.add(form_text_edit(
                egui::TextEdit::singleline(&mut state.proxy_input)
                    .hint_text("例如 http://127.0.0.1:7890（留空则清除）")
                    .desired_width(input_width),
            ));
            if ui.add(primary_dialog_button("保存")).clicked() {
                actions.push(CredAction::SaveProxy(state.proxy_input.clone()));
            }
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("常用").size(12.0).color(theme::fg_secondary()));
            for preset in ["http://127.0.0.1:7890", "http://127.0.0.1:7897", "socks5://127.0.0.1:7890"] {
                if ui.button(preset).clicked() {
                    state.proxy_input = preset.to_string();
                }
            }
        });
    });
}

/// 绘制侧栏分节标题与新建按钮
///
/// # 参数
/// - `ui`：当前界面
/// - `title`：分节标题
/// - `count`：条目数量
/// - `plus`：是否显示加号按钮
///
/// # 返回值
/// 是否点击了加号按钮
fn section_header(ui: &mut Ui, title: &str, count: usize, plus: bool) -> bool {
    let mut clicked = false;
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(title)
                .size(11.0)
                .strong()
                .color(theme::fg_muted()),
        );
        if count > 0 {
            ui.label(
                RichText::new(count.to_string())
                    .size(10.5)
                    .color(theme::fg_muted()),
            );
        }
        if plus {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                        .small_button("+")
                    .clicked()
                {
                    clicked = true;
                }
            });
        }
    });
    clicked
}

/// 绘制侧栏中的一行引用或分支
///
/// # 参数
/// - `ui`：当前界面
/// - `label`：行文本
/// - `dot`：左侧颜色圆点
/// - `trailing`：右侧附加文本
/// - `selected`：是否选中
/// - `bold`：是否加粗
///
/// # 返回值
/// 点击响应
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
        painter.rect_filled(rect, CornerRadius::same(4), theme::bg_selected());
    } else if response.hovered() {
        painter.rect_filled(rect, CornerRadius::same(4), theme::bg_hover());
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
                theme::fg_muted(),
            );
            let tw = tg.size().x;
            painter.galley(
                Pos2::new(right - tw, rect.center().y - tg.size().y * 0.5),
                tg,
                theme::fg_muted(),
            );
            right -= tw + 8.0;
        }
    }
    let fg = if selected {
        theme::fg_bright()
    } else {
        theme::fg_primary()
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

/// 绘制小号圆角标签
///
/// # 参数
/// - `ui`：当前界面
/// - `text`：标签文本
/// - `fill`：填充色
/// - `stroke`：边框色
/// - `fg`：文字颜色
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

/// 绘制一行带标题的元信息
///
/// # 参数
/// - `ui`：当前界面
/// - `label`：左侧标题
/// - `add`：右侧内容回调
fn meta_row(ui: &mut Ui, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(48.0, 18.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.label(RichText::new(label).size(11.0).color(theme::fg_muted()));
            },
        );
        add(ui);
    });
}

/// 绘制并响应一个小按钮
///
/// # 参数
/// - `ui`：当前界面
/// - `rect`：按钮区域
/// - `label`：按钮文本
/// - `enabled`：是否可用
/// - `id`：控件标识
/// - `base`：基础颜色
///
/// # 返回值
/// 是否被点击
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
        theme::bg_hover()
    } else {
        theme::bg_card()
    };
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0, base.gamma_multiply(0.55)),
        egui::StrokeKind::Inside,
    );
    let fg = if !enabled {
        theme::fg_muted()
    } else if hovered {
        theme::fg_bright()
    } else {
        theme::fg_primary()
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

/// 为单个改动文件填充工作区操作菜单项
///
/// # 参数
/// - `ui`：当前界面
/// - `acts`：收集用户动作
/// - `change`：文件改动信息
/// - `path`：文件显示路径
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

/// 给响应挂上文件右键菜单
///
/// # 参数
/// - `response`：目标响应
/// - `acts`：收集用户动作
/// - `change`：文件改动信息
/// - `path`：文件显示路径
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

/// 返回改动类型的徽标颜色与字母
///
/// # 参数
/// - `kind`：改动类型字符
///
/// # 返回值
/// 处理文件树一行上的点击、双击、悬停与右键事件
///
/// # 参数
/// - `response`：该行交互响应
/// - `row`：该行对应的树条目
/// - `scm`：该文件的工作区改动状态，目录或未改动文件为 None
/// - `actions`：收集用户动作
fn tree_row_interactions(
    response: egui::Response,
    row: &TreeRow,
    scm: Option<&repo::ScmChange>,
    actions: &mut Vec<TreeAction>,
) {
    let path = row.path.clone();
    let response = response.on_hover_text(&path);
    if response.clicked() {
        actions.push(TreeAction::Select(path.clone()));
        if row.is_dir {
            actions.push(TreeAction::ToggleDir(path.clone()));
        } else if scm.is_some() {
            actions.push(TreeAction::ShowDiff(path.clone()));
        }
    }
    if response.double_clicked() && !row.is_dir {
        actions.push(TreeAction::OpenViewer(path.clone()));
    }
    tree_context_menu(&response, row, scm, actions);
}

/// 绘制文件树节点上的右键菜单
///
/// # 参数
/// - `response`：该行交互响应
/// - `row`：该行对应的树条目
/// - `scm`：该文件的工作区改动状态
/// - `actions`：收集用户动作
fn tree_context_menu(
    response: &egui::Response,
    row: &TreeRow,
    scm: Option<&repo::ScmChange>,
    actions: &mut Vec<TreeAction>,
) {
    response.context_menu(|ui| {
        ui.set_min_width(180.0);
        let path = row.path.clone();
        if !row.is_dir {
            if ui.button("在标签页中打开").clicked() {
                actions.push(TreeAction::OpenViewer(path.clone()));
                ui.close();
            }
            if scm.is_some() && ui.button("查看未提交差异").clicked() {
                actions.push(TreeAction::ShowDiff(path.clone()));
                ui.close();
            }
        }
        let open_label = if row.is_dir {
            "在资源管理器中打开"
        } else {
            "用默认程序打开"
        };
        if ui.button(open_label).clicked() {
            actions.push(TreeAction::OpenExternal(path.clone()));
            ui.close();
        }
        if !row.is_dir && ui.button("在资源管理器中显示").clicked() {
            actions.push(TreeAction::Reveal(path.clone()));
            ui.close();
        }
        if ui.button("复制相对路径").clicked() {
            actions.push(TreeAction::CopyPath(path.clone()));
            ui.close();
        }
        if let Some(scm) = scm {
            ui.separator();
            let mut detail_acts = Vec::new();
            file_context_items(ui, &mut detail_acts, scm, &path);
            for detail in detail_acts {
                actions.push(TreeAction::Detail(detail));
            }
        }
    });
}

/// 工作区改动状态对应的徽标颜色与字母
///
/// # 参数
/// - `scm`：工作区状态条目
///
/// # 返回值
/// 徽标颜色与字母
fn scm_badge(scm: &repo::ScmChange) -> (Color32, &'static str) {
    if scm.untracked {
        return (theme::green(), "U");
    }
    let kind = if scm.conflicted {
        '!'
    } else {
        match scm.unstaged.or(scm.staged) {
            Some("added") => 'A',
            Some("deleted") => 'D',
            Some("renamed") => 'R',
            _ => 'M',
        }
    };
    change_badge(kind)
}

/// 绘制文件树的一行背景、图标、名称与状态徽标
///
/// # 参数
/// - `ui`：文件树面板界面
/// - `row`：可见行数据
/// - `selected`：是否为当前选中行
/// - `filter_mode`：是否处于筛选模式，该模式下附带目录提示
/// - `scm`：文件改动状态
/// - `dir_dirty`：目录下是否含有未提交更改
///
/// # 返回值
/// 该行的交互响应
fn paint_tree_row(
    ui: &mut Ui,
    row: &TreeRow,
    selected: bool,
    filter_mode: bool,
    scm: Option<&repo::ScmChange>,
    dir_dirty: bool,
) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::click());
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, CornerRadius::same(3), theme::bg_selected());
    } else if response.hovered() {
        painter.rect_filled(rect, CornerRadius::same(3), theme::bg_hover());
    }

    let indent = (row.depth as f32) * 14.0;
    let base_x = rect.left() + 4.0 + indent;
    let cy = rect.center().y;
    let text_x = if row.is_dir {
        paint_expand_arrow(&painter, Pos2::new(base_x + 6.0, cy), row.expanded);
        paint_folder_icon(&painter, Pos2::new(base_x + 13.0, cy - 6.5));
        base_x + 29.0
    } else {
        base_x + 14.0
    };
    let reserve_right = if scm.is_some() || dir_dirty { 22.0 } else { 6.0 };
    let max_name = (rect.right() - reserve_right - text_x).max(16.0);
    let text_color = if selected { theme::fg_bright() } else { theme::fg_primary() };
    let font = FontId::new(12.0, FontFamily::Proportional);
    let name_galley = fit_text(painter, &row.name, font, text_color, max_name);
    let name_w = name_galley.size().x;
    painter.galley(Pos2::new(text_x, cy - name_galley.size().y * 0.5), name_galley, text_color);

    if filter_mode && !row.detail.is_empty() {
        let detail_x = text_x + name_w + 6.0;
        let detail_w = (rect.right() - reserve_right - detail_x).max(0.0);
        if detail_w > 24.0 {
            let galley = fit_text(
                painter,
                &format!("({})", row.detail),
                FontId::new(11.0, FontFamily::Proportional),
                theme::fg_muted(),
                detail_w,
            );
            painter.galley(Pos2::new(detail_x, cy - galley.size().y * 0.5), galley, theme::fg_muted());
        }
    }

    if let Some(scm) = scm {
        let (color, letter) = scm_badge(scm);
        painter.text(
            Pos2::new(rect.right() - 9.0, cy),
            Align2::RIGHT_CENTER,
            letter,
            FontId::new(11.0, FontFamily::Monospace),
            color,
        );
    } else if row.is_dir && dir_dirty {
        painter.circle_filled(Pos2::new(rect.right() - 11.0, cy), 3.0, theme::yellow());
    }
    response
}

/// 绘制目录展开或收起的三角箭头
///
/// # 参数
/// - `painter`：绘制器
/// - `center`：三角中心坐标
/// - `expanded`：true 朝下，false 朝右
fn paint_expand_arrow(painter: &egui::Painter, center: Pos2, expanded: bool) {
    let offsets: [(f32, f32); 3] = if expanded {
        [(-3.6, -1.8), (3.6, -1.8), (0.0, 2.8)]
    } else {
        [(-1.8, -3.6), (2.8, 0.0), (-1.8, 3.6)]
    };
    let points = offsets
        .iter()
        .map(|(x, y)| Pos2::new(center.x + x, center.y + y))
        .collect();
    painter.add(egui::Shape::convex_polygon(
        points,
        theme::fg_secondary(),
        Stroke::NONE,
    ));
}

/// 绘制命令历史左侧命令列表
///
/// # 参数
/// - `ui`：列表所在界面
/// - `records`：筛选后的命令记录（新到旧）
/// - `selected`：当前选中的记录编号
/// - `ui_key`：工作区编号，用于隔离滚动区标识
///
/// # 返回值
/// 本次被点击选中的记录编号
fn cmd_log_list(
    ui: &mut Ui,
    records: &[std::sync::Arc<cmd_log::CmdRecord>],
    selected: Option<u64>,
    ui_key: u64,
) -> Option<u64> {
    if records.is_empty() {
        ui.add_space(8.0);
        ui.label(
            RichText::new("没有匹配的命令")
                .size(11.5)
                .color(theme::fg_muted()),
        );
        return None;
    }
    let mut picked = None;
    ScrollArea::vertical()
        .id_salt(("cmd_log_list", ui_key))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            for rec in records {
                if cmd_log_row(ui, rec, Some(rec.id) == selected) {
                    picked = Some(rec.id);
                }
            }
        });
    picked
}

/// 用绿红描边色框与短文字绘制执行状态标签，不使用对勾或叉号字形
///
/// # 参数
/// - `painter`：绘制器
/// - `rect`：色框外接矩形
/// - `text`：框内状态短文字
/// - `ok`：是否成功，成功用绿色、失败用红色
fn paint_status_tag(painter: &egui::Painter, rect: egui::Rect, text: &str, ok: bool) {
    let color = if ok { theme::green() } else { theme::red() };
    painter.rect(
        rect,
        CornerRadius::same(4),
        theme::bg_card(),
        Stroke::new(1.0, color),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(10.5, FontFamily::Proportional),
        color,
    );
}

/// 绘制命令历史列表中的单行：状态色框、操作摘要、完整 git 命令与耗时
///
/// # 参数
/// - `ui`：行所在界面
/// - `rec`：命令记录
/// - `selected`：是否为当前选中行
///
/// # 返回值
/// 本行被鼠标左键点击时为 true
fn cmd_log_row(ui: &mut Ui, rec: &cmd_log::CmdRecord, selected: bool) -> bool {
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 48.0), Sense::click());
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, CornerRadius::ZERO, theme::bg_selected());
    } else if resp.hovered() {
        painter.rect_filled(rect, CornerRadius::ZERO, theme::bg_hover());
    }
    paint_status_tag(
        painter,
        egui::Rect::from_min_size(
            Pos2::new(rect.left() + 8.0, rect.top() + 8.0),
            Vec2::new(34.0, 16.0),
        ),
        if rec.ok { "成功" } else { "失败" },
        rec.ok,
    );
    let dur_text = format!("{} ms", rec.duration_ms);
    let dur_font = FontId::new(10.0, FontFamily::Proportional);
    let dur_galley = painter.layout_no_wrap(dur_text, dur_font.clone(), theme::fg_muted());
    let text_right = rect.right() - 8.0;
    let dur_w = dur_galley.size().x;
    painter.galley(
        Pos2::new(text_right - dur_w, rect.top() + 9.0),
        dur_galley,
        theme::fg_muted(),
    );
    let text_x = rect.left() + 48.0;
    let max_w = (text_right - dur_w - 8.0 - text_x).max(20.0);
    let sum_galley = fit_text(
        painter,
        &rec.summary,
        FontId::new(12.0, FontFamily::Proportional),
        if selected { theme::fg_bright() } else { theme::fg_primary() },
        max_w,
    );
    painter.galley(Pos2::new(text_x, rect.top() + 8.0), sum_galley, theme::fg_primary());
    let cmd_galley = fit_text(
        painter,
        &rec.command_text,
        FontId::new(11.0, FontFamily::Monospace),
        theme::fg_secondary(),
        (text_right - text_x).max(20.0),
    );
    painter.galley(Pos2::new(text_x, rect.top() + 26.0), cmd_galley, theme::fg_secondary());
    painter.hline(
        rect.left()..=rect.right(),
        rect.bottom() - 0.5,
        Stroke::new(1.0, theme::border_soft()),
    );
    resp.context_menu(|ui| {
        ui.set_min_width(160.0);
        if ui.button("复制 git 命令").clicked() {
            ui.ctx().copy_text(rec.command_text.clone());
            ui.close();
        }
        if ui.button("复制命令输出").clicked() {
            ui.ctx().copy_text(rec.combined_output());
            ui.close();
        }
    });
    resp.clicked()
}

/// 绘制命令历史右侧详情：状态与耗时、可复制命令与目录、只读完整输出文本框
///
/// # 参数
/// - `ui`：详情所在界面
/// - `rec`：当前选中的命令记录，未选中时为 None
/// - `ui_key`：工作区编号，用于隔离滚动与输入状态标识
/// - `show_zh`：是否显示中文说明文本并在复制输出时复制当前文本
fn cmd_log_detail(ui: &mut Ui, rec: Option<&cmd_log::CmdRecord>, ui_key: u64, show_zh: &mut bool) {
    let Some(rec) = rec else {
        ui.add_space(10.0);
        ui.label(
            RichText::new("未选中命令")
                .size(12.0)
                .color(theme::fg_muted()),
        );
        return;
    };
    let output_text = if *show_zh {
        crate::git_msg::translate_output(&rec.combined_output())
    } else {
        rec.combined_output()
    };
    egui::Frame::NONE
        .fill(theme::bg_panel_alt())
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (status, color) = if rec.ok {
                    ("执行成功".to_owned(), theme::green())
                } else {
                    let code = rec.code.map(|c| c.to_string()).unwrap_or_else(|| "无".into());
                    (format!("执行失败（退出码 {code}）"), theme::red())
                };
                egui::Frame::NONE
                    .fill(theme::bg_card())
                    .stroke(Stroke::new(1.0, color))
                    .corner_radius(4)
                    .inner_margin(Margin::symmetric(8, 3))
                    .show(ui, |ui| {
                        ui.label(RichText::new(status).size(11.5).strong().color(color));
                    });
                ui.label(
                    RichText::new(format!("耗时 {} ms", rec.duration_ms))
                        .size(11.0)
                        .color(theme::fg_muted()),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("复制命令").clicked() {
                        ui.ctx().copy_text(rec.command_text.clone());
                    }
                    if ui
                        .add_enabled(!output_text.is_empty(), egui::Button::new("复制输出"))
                        .clicked()
                    {
                        ui.ctx().copy_text(output_text.clone());
                    }
                    ui.checkbox(show_zh, "中文说明");
                });
            });
        });
    cmd_log_meta_grid(ui, rec, ui_key);
    cmd_log_output_box(ui, &output_text, ui_key);
}

/// 绘制命令详情中的命令行与工作目录元信息网格
///
/// # 参数
/// - `ui`：网格所在界面
/// - `rec`：当前选中的命令记录
/// - `ui_key`：工作区编号
fn cmd_log_meta_grid(ui: &mut Ui, rec: &cmd_log::CmdRecord, ui_key: u64) {
    egui::Frame::NONE
        .fill(theme::bg_panel())
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new(("cmd_log_meta_grid", ui_key))
                .num_columns(2)
                .spacing([8.0, 3.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("命令").size(11.0).color(theme::fg_muted()));
                    ui.add(
                        egui::Label::new(
                            RichText::new(&rec.command_text)
                                .font(FontId::new(11.5, FontFamily::Monospace))
                                .color(theme::fg_primary()),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                    ui.end_row();
                    ui.label(RichText::new("目录").size(11.0).color(theme::fg_muted()));
                    let dir = rec
                        .cwd
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "当前进程目录".into());
                    ui.add(
                        egui::Label::new(
                            RichText::new(dir).size(11.0).color(theme::fg_secondary()),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                    ui.end_row();
                });
        });
}

/// 绘制命令输出的只读可全选文本区
///
/// # 参数
/// - `ui`：输出区所在界面
/// - `output`：要显示的命令输出文本（原文或中文说明）
/// - `ui_key`：工作区编号
fn cmd_log_output_box(ui: &mut Ui, output: &str, ui_key: u64) {
    let box_h = (ui.available_height() - 6.0).max(40.0);
    let text_w = (ui.available_width() - 28.0).max(40.0);
    let mut text = output.to_string();
    if text.is_empty() {
        ui.label(
            RichText::new("（该命令没有文本输出）")
                .size(11.5)
                .color(theme::fg_muted()),
        );
        return;
    }
    ScrollArea::vertical()
        .id_salt(("cmd_log_output_scroll", ui_key, output.len()))
        .auto_shrink([false, false])
        .max_height(box_h)
        .show(ui, |ui| {
            ui.add(
                egui::TextEdit::multiline(&mut text)
                    .font(FontId::new(11.5, FontFamily::Monospace))
                    .frame(
                        egui::Frame::NONE
                            .fill(theme::bg_input())
                            .inner_margin(Margin::symmetric(8, 6)),
                    )
                    .desired_width(text_w)
                    .interactive(true),
            );
        });
}

/// 绘制小型文件夹图标
///
/// # 参数
/// - `painter`：绘制器
/// - `origin`：图标左上角坐标
fn paint_folder_icon(painter: &egui::Painter, origin: Pos2) {
    let color = theme::folder_fg();
    painter.rect_filled(
        Rect::from_min_size(origin + Vec2::new(0.0, 0.5), Vec2::new(5.5, 3.0)),
        CornerRadius::same(1),
        color,
    );
    painter.rect_filled(
        Rect::from_min_size(origin + Vec2::new(0.0, 2.5), Vec2::new(13.0, 9.5)),
        CornerRadius::same(2),
        color,
    );
}

/// 文件内容编辑器底部状态栏高度
const VIEWER_STATUS_H: f32 = 24.0;

/// 计算文本每个逻辑行（含末尾空行）起始字符下标
///
/// # 参数
/// - `text`：编辑区文本
///
/// # 返回值
/// 每行第一个字符在 chars 序列中的 0 起始下标，空文本返回 `[0]`
fn viewer_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (index, ch) in text.chars().enumerate() {
        if ch == '\n' {
            starts.push(index + 1);
        }
    }
    starts
}

/// 由字符下标换算 1 起始的行列位置
///
/// # 参数
/// - `text`：编辑区文本
/// - `char_index`：字符下标，超出末尾时按文本末尾处理
///
/// # 返回值
/// `(行号, 列号)`，均为 1 起始，列按 Unicode 字符数而非字节数计算
fn viewer_line_col(text: &str, char_index: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut col = 1usize;
    for ch in text.chars().take(char_index) {
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// 计算编辑器当前有效字符下标与选区字符数，鼠标悬停文本时优先取鼠标位置
///
/// # 参数
/// - `ui`：编辑区所在界面
/// - `out`：文本编辑控件输出
/// - `origin`：galley 在屏幕上的绘制原点
/// - `body_rect`：编辑区整体可见矩形
/// - `text_min_x`：文本区左边界屏幕 x，小于该值的悬停视为落在行号栏
///
/// # 返回值
/// `(有效字符下标, 选区字符数, 是否来自鼠标悬停)`
fn viewer_active_pos(
    ui: &Ui,
    out: &egui::widgets::text_edit::TextEditOutput,
    origin: Pos2,
    body_rect: Rect,
    text_min_x: f32,
) -> (usize, usize, bool) {
    let cursor = out
        .cursor_range
        .or_else(|| out.state.cursor.range(&out.galley));
    let caret = cursor.map(|range| range.primary.index.0).unwrap_or(0);
    let selected = cursor
        .map(|range| range.primary.index.0.abs_diff(range.secondary.index.0))
        .unwrap_or(0);
    let pointer = ui.input(|input| input.pointer.hover_pos());
    let mouse_down = ui.input(|input| input.pointer.any_down());
    if let Some(pos) = pointer {
        if !mouse_down
            && pos.x >= text_min_x
            && pos.x < body_rect.right()
            && pos.y >= body_rect.top()
            && pos.y < body_rect.bottom()
        {
            let local = pos - origin;
            let index = out.galley.cursor_from_pos(local).index.0;
            return (index, 0, true);
        }
    }
    (caret, selected, false)
}

/// 在行号栏中绘制行号背景、分隔线与各行行号，行位置取自 galley 实际行坐标
///
/// # 参数
/// - `ui`：面板界面
/// - `body_rect`：编辑正文区域矩形（不含底部状态栏）
/// - `gutter_w`：行号栏宽度
/// - `font`：与编辑文本一致的等宽字体
/// - `out`：文本编辑控件输出
/// - `line_starts`：各逻辑行起始字符下标
/// - `active_line`：当前高亮的行号（1 起始）
fn paint_viewer_gutter(
    ui: &Ui,
    body_rect: Rect,
    gutter_w: f32,
    font: &FontId,
    out: &egui::widgets::text_edit::TextEditOutput,
    line_starts: &[usize],
    active_line: usize,
) {
    let painter = ui.painter_at(body_rect);
    let right = body_rect.left() + gutter_w;
    painter.rect_filled(
        Rect::from_min_max(body_rect.left_top(), Pos2::new(right, body_rect.bottom())),
        0.0,
        theme::bg_panel(),
    );
    painter.line_segment(
        [Pos2::new(right, body_rect.top()), Pos2::new(right, body_rect.bottom())],
        Stroke::new(1.0, theme::border_soft()),
    );
    let origin_y = out.galley_pos.y;
    for (index, &start) in line_starts.iter().enumerate() {
        let number = index + 1;
        let row_rect = out
            .galley
            .pos_from_cursor(egui::text::CCursor::new(start));
        let y = origin_y + row_rect.center().y;
        if y < body_rect.top() - 16.0 || y > body_rect.bottom() + 16.0 {
            continue;
        }
        let color = if number == active_line {
            theme::fg_primary()
        } else {
            theme::fg_muted()
        };
        painter.text(
            Pos2::new(right - 10.0, y),
            Align2::RIGHT_CENTER,
            number.to_string(),
            font.clone(),
            color,
        );
    }
}

/// 绘制编辑器左下角行列状态栏及右侧总行数与换行符信息
///
/// # 参数
/// - `ui`：面板界面
/// - `rect`：底部状态栏矩形
/// - `line`：当前行号（1 起始）
/// - `col`：当前列号（1 起始）
/// - `selected`：当前选中字符数
/// - `from_mouse`：位置是否来自鼠标悬停
/// - `total_lines`：文件总行数
/// - `crlf`：文件是否使用 CRLF 换行
#[allow(clippy::too_many_arguments)]
fn paint_viewer_status_bar(
    ui: &Ui,
    rect: Rect,
    line: usize,
    col: usize,
    selected: usize,
    from_mouse: bool,
    total_lines: usize,
    crlf: bool,
) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, theme::bg_panel());
    painter.line_segment(
        [
            Pos2::new(rect.left(), rect.top()),
            Pos2::new(rect.right(), rect.top()),
        ],
        Stroke::new(1.0, theme::border_soft()),
    );
    let kind = if from_mouse { "鼠标" } else { "光标" };
    let mut left = format!("{kind} 行 {line}，列 {col}");
    if selected > 0 {
        left.push_str(&format!("  ·  选中 {selected} 字"));
    }
    let small_font = FontId::new(11.5, FontFamily::Proportional);
    painter.text(
        Pos2::new(rect.left() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        left,
        small_font.clone(),
        theme::fg_secondary(),
    );
    let newline = if crlf { "CRLF" } else { "LF" };
    painter.text(
        Pos2::new(rect.right() - 10.0, rect.center().y),
        Align2::RIGHT_CENTER,
        format!("共 {total_lines} 行   {newline}"),
        small_font,
        theme::fg_muted(),
    );
}

/// 在编辑正文区域内绘制行号占位与多行文本编辑控件
///
/// # 参数
/// - `ui`：面板界面
/// - `body_rect`：编辑正文区域矩形
/// - `editor`：文本编辑缓冲
/// - `ui_key`：所属工作区编号，用于隔离滚动区标识
/// - `font_id`：编辑区使用的等宽字体
/// - `gutter_w`：左侧行号栏占位宽度
/// - `text_w`：文本换行宽度
///
/// # 返回值
/// 文本编辑控件输出，供行号与光标位置计算复用
fn show_viewer_text_edit(
    ui: &mut Ui,
    body_rect: Rect,
    editor: &mut FileEditor,
    ui_key: u64,
    font_id: &FontId,
    gutter_w: f32,
    text_w: f32,
) -> Option<egui::widgets::text_edit::TextEditOutput> {
    let path = editor.path.clone();
    let inner = ui.scope_builder(egui::UiBuilder::new().max_rect(body_rect), |ui| {
        ScrollArea::both()
            .id_salt(("file_viewer_scroll", ui_key, &path))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut out = None;
                ui.horizontal_top(|ui| {
                    ui.allocate_exact_size(Vec2::new(gutter_w, 0.0), Sense::hover());
                    out = Some(
                        egui::TextEdit::multiline(&mut editor.text)
                            .code_editor()
                            .font(font_id.clone())
                            .frame(egui::Frame::NONE.inner_margin(Margin::symmetric(8, 4)))
                            .desired_width(text_w)
                            .desired_rows(24)
                            .show(ui),
                    );
                });
                out
            })
            .inner
    });
    inner.inner
}

/// 绘制带行号与行列状态栏的文件内容文本编辑区并处理保存快捷键
///
/// # 参数
/// - `ui`：标签页内容区界面
/// - `editor`：文本编辑缓冲
/// - `ui_key`：所属工作区编号，用于隔离滚动区标识
/// - `idle`：当前是否没有后台任务
///
/// # 返回值
/// 本帧按下 Ctrl+S 且内容有改动并允许保存时返回 true
fn file_view_editor(ui: &mut Ui, editor: &mut FileEditor, ui_key: u64, idle: bool) -> bool {
    let shortcut = ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S));
    let save_pressed = shortcut && editor.dirty() && idle;
    let (full_rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
    let body_h = (full_rect.height() - VIEWER_STATUS_H).max(24.0);
    let body_rect = Rect::from_min_size(full_rect.min, Vec2::new(full_rect.width(), body_h));
    let status_rect = Rect::from_min_max(
        Pos2::new(full_rect.left(), body_rect.bottom()),
        Pos2::new(full_rect.right(), body_rect.bottom() + VIEWER_STATUS_H),
    );
    ui.painter().rect_filled(body_rect, 0.0, theme::bg_root());

    let font_id = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Monospace)
        .cloned()
        .unwrap_or(FontId::new(13.0, FontFamily::Monospace));
    let char_w = ui.fonts_mut(|fonts| fonts.glyph_width(&font_id, '0')).max(6.0);
    let line_starts = viewer_line_starts(&editor.text);
    let digits = line_starts.len().to_string().len() as f32;
    let gutter_w = (digits * char_w + 24.0).max(46.0).ceil();
    let text_w = (body_rect.width() - gutter_w - 32.0).max(120.0);

    let focus = std::mem::take(&mut editor.focus_pending);
    let out = show_viewer_text_edit(ui, body_rect, editor, ui_key, &font_id, gutter_w, text_w);
    if let Some(out) = out {
        if focus {
            out.response.response.request_focus();
        }
        let origin = out.galley_pos - Vec2::new(out.galley.rect.left(), 0.0);
        let (char_index, selected, from_mouse) =
            viewer_active_pos(ui, &out, origin, body_rect, body_rect.left() + gutter_w);
        let (line, col) = viewer_line_col(&editor.text, char_index);
        paint_viewer_gutter(
            ui,
            body_rect,
            gutter_w,
            &font_id,
            &out,
            &line_starts,
            line,
        );
        paint_viewer_status_bar(
            ui,
            status_rect,
            line,
            col,
            selected,
            from_mouse,
            line_starts.len(),
            editor.crlf,
        );
    }
    save_pressed
}

/// 文件内容标签页标题：取路径最后一段文件名
///
/// # 参数
/// - `path`：仓库内相对路径
///
/// # 返回值
/// 文件名，路径为空或异常时退回原路径
fn viewer_tab_title(path: &str) -> String {
    path.rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
        .to_string()
}

/// 绘制文件内容标签页的右键菜单
///
/// # 参数
/// - `response`：标签页的响应对象
/// - `path`：标签对应的文件路径
/// - `count`：当前打开的文件标签总数
/// - `cmds`：收集用户触发的文件内容标签命令
fn file_view_tab_menu(
    response: egui::Response,
    path: &str,
    count: usize,
    cmds: &mut Vec<ViewerCmd>,
) {
    response.context_menu(|ui| {
        ui.set_min_width(180.0);
        if ui.button("关闭标签页").clicked() {
            cmds.push(ViewerCmd::Close(path.to_string()));
            ui.close();
        }
        if ui
            .add_enabled(count > 1, egui::Button::new("关闭其他标签页"))
            .clicked()
        {
            cmds.push(ViewerCmd::CloseOthers(path.to_string()));
            ui.close();
        }
        if ui.button("关闭全部标签页").clicked() {
            cmds.push(ViewerCmd::CloseAll);
            ui.close();
        }
        ui.separator();
        if ui.button("保存此文件").clicked() {
            cmds.push(ViewerCmd::Select(path.to_string()));
            cmds.push(ViewerCmd::Save);
            ui.close();
        }
        if ui.button("用默认程序打开").clicked() {
            cmds.push(ViewerCmd::OpenExternal(path.to_string()));
            ui.close();
        }
    });
}

/// 启动外部程序后立即返回，不等待外部窗口退出也不占用管道
///
/// # 参数
/// - `command`：待启动命令
/// - `label`：失败提示中的操作名称
///
/// # 返回值
/// 启动成功返回 Ok，无法创建进程时返回中文错误
fn spawn_detached(command: &mut Command, label: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("{label} 失败：{e}"))
}

/// 用系统默认关联程序打开文件或目录
///
/// # 参数
/// - `path`：目标绝对路径
///
/// # 返回值
/// 启动成功返回 Ok
fn open_with_system(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("rundll32");
        cmd.arg("url.dll,FileProtocolHandler").arg(path);
        spawn_detached(&mut cmd, "打开文件")
    }
    #[cfg(target_os = "macos")]
    {
        spawn_detached(Command::new("open").arg(path), "打开文件")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        spawn_detached(Command::new("xdg-open").arg(path), "打开文件")
    }
}

/// 在系统文件管理器中选中并显示指定文件
///
/// # 参数
/// - `path`：文件绝对路径
///
/// # 返回值
/// 启动成功返回 Ok
fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("explorer");
        cmd.arg(format!("/select,{}", path.display()));
        spawn_detached(&mut cmd, "在资源管理器中显示")
    }
    #[cfg(target_os = "macos")]
    {
        spawn_detached(Command::new("open").arg("-R").arg(path), "在访达中显示")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = path.parent().unwrap_or(path);
        spawn_detached(Command::new("xdg-open").arg(dir), "打开所在目录")
    }
}

/// 颜色与字母
fn change_badge(kind: char) -> (Color32, &'static str) {
    match kind {
        'A' => (theme::green(), "A"),
        'M' => (theme::yellow(), "M"),
        'D' => (theme::red(), "D"),
        'R' => (theme::cyan(), "R"),
        'U' => (theme::fg_muted(), "U"),
        '!' => (theme::purple(), "!"),
        _ => (theme::fg_secondary(), "?"),
    }
}

/// 绘制改动状态小徽标
///
/// # 参数
/// - `ui`：当前界面
/// - `colour`：徽标底色
/// - `letter`：徽标字母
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

/// 绘制右侧面板的一个页面标签
///
/// # 参数
/// - `ui`：当前界面
/// - `id`：控件标识
/// - `active`：是否当前标签
/// - `badge`：徽标字母与颜色
/// - `label`：标签文本
/// - `closable`：是否显示关闭按钮
///
/// # 返回值
/// 标签响应与关闭按钮区域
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
        theme::fg_bright()
    } else {
        theme::fg_secondary()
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
        // 当前标签在视觉上与下方差异内容连成一体
        painter.rect_filled(rect, radius, theme::bg_root());
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0, theme::border()),
            egui::StrokeKind::Inside,
        );
        painter.rect_filled(
            Rect::from_min_max(
                Pos2::new(rect.left() + 1.0, rect.bottom() - 2.0),
                Pos2::new(rect.right() - 1.0, rect.bottom()),
            ),
            0,
            theme::bg_root(),
        );
        painter.rect_filled(
            Rect::from_min_size(
                Pos2::new(rect.left() + 7.0, rect.top() + 1.0),
                Vec2::new((rect.width() - 14.0).max(6.0), 2.0),
            ),
            CornerRadius::same(1),
            theme::accent(),
        );
    } else if response.hovered() {
        painter.rect_filled(rect, radius, theme::bg_hover());
    } else {
        painter.rect_filled(rect, radius, theme::bg_panel_alt());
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
            painter.rect_filled(close, CornerRadius::same(4), theme::bg_hover());
        }
        let colour = if close_hovered {
            theme::fg_bright()
        } else {
            theme::fg_muted()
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


/// 为全部改动文件构建合并差异
///
/// # 参数
/// - `root`：仓库工作区根目录
/// - `head_commit`：当前 HEAD 提交哈希
/// - `details`：当前提交详情
///
/// # 返回值
/// 合并差异数据
///
/// # 说明
/// 每个文件的差异由一个 git 子进程生成，因此在后台线程中并行构建
fn build_all_diff(root: &Path, head_commit: Option<&str>, details: &CommitDetails) -> AllDiff {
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
                let text =
                    repo::file_diff_at(root, head_commit, details, &details.file_changes[index]);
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

/// 绘制单行标准差异
///
/// # 参数
/// - `painter`：画笔
/// - `rect`：行区域
/// - `line`：差异行
/// - `font`：正文字体
/// - `gutter_font`：行号字体
/// - `gutter_w`：行号栏宽度
fn paint_diff_line(
    painter: &egui::Painter,
    rect: Rect,
    line: &DiffLine,
    font: &FontId,
    gutter_font: &FontId,
    gutter_w: f32,
) {
    let (fg, bg) = match line.kind {
        DiffKind::Add => (theme::diff_add_fg(), Some(theme::diff_add_bg())),
        DiffKind::Del => (theme::diff_del_fg(), Some(theme::diff_del_bg())),
        DiffKind::Hunk => (theme::diff_hunk_fg(), Some(theme::diff_hunk_bg())),
        DiffKind::Meta => (theme::diff_meta_fg(), None),
        DiffKind::Context => (theme::fg_primary(), None),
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
            theme::fg_muted(),
        );
    }
    if let Some(n) = line.new_no {
        painter.text(
            Pos2::new(rect.left() + gutter_w - 4.0, rect.center().y),
            Align2::RIGHT_CENTER,
            n.to_string(),
            gutter_font.clone(),
            theme::fg_muted(),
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

/// 绘制并排行中的左右两列
///
/// # 参数
/// - `painter`：画笔
/// - `rect`：行区域
/// - `row`：并排行
/// - `font`：正文字体
/// - `gutter_font`：行号字体
/// - `gutter_w`：行号栏宽度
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
                DiffKind::Hunk => (theme::diff_hunk_fg(), Some(theme::diff_hunk_bg())),
                DiffKind::Meta => (theme::diff_meta_fg(), None),
                DiffKind::Add => (theme::diff_add_fg(), Some(theme::diff_add_bg())),
                DiffKind::Del => (theme::diff_del_fg(), Some(theme::diff_del_bg())),
                DiffKind::Context => (theme::fg_primary(), None),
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
                Stroke::new(1.0, theme::border()),
            );
        }
    }
}

/// 绘制并排行中的单侧单元格
///
/// # 参数
/// - `painter`：画笔
/// - `rect`：单元格区域
/// - `cell`：单元格内容
/// - `is_left`：是否为左侧列
/// - `font`：正文字体
/// - `gutter_font`：行号字体
/// - `gutter_w`：行号栏宽度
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
        painter.rect_filled(rect, 0, theme::diff_empty_bg());
        return;
    };
    let (fg, bg) = match cell.kind {
        DiffKind::Del => (theme::diff_del_fg(), Some(theme::diff_del_bg())),
        DiffKind::Add => (theme::diff_add_fg(), Some(theme::diff_add_bg())),
        _ => (theme::fg_primary(), None),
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
            theme::fg_muted(),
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

/// 绘制并排视图的双列表头
///
/// # 参数
/// - `ui`：当前界面
/// - `old_label`：左列标题
/// - `new_label`：右列标题
fn paint_side_header(ui: &mut Ui, old_label: &str, new_label: &str) {
    let width = ui.available_width().max(280.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(rect, 0, theme::bg_root());
    let mid = rect.center().x;
    painter.text(
        Pos2::new(rect.left() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        old_label,
        FontId::new(11.0, FontFamily::Proportional),
        theme::fg_muted(),
    );
    painter.text(
        Pos2::new(mid + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        new_label,
        FontId::new(11.0, FontFamily::Proportional),
        theme::fg_muted(),
    );
    painter.line_segment(
        [Pos2::new(mid, rect.top()), Pos2::new(mid, rect.bottom())],
        Stroke::new(1.0, theme::border()),
    );
    painter.line_segment(
        [Pos2::new(rect.left(), rect.bottom()), Pos2::new(rect.right(), rect.bottom())],
        Stroke::new(1.0, theme::border_soft()),
    );
}

/// 绘制并排差异列表
///
/// # 参数
/// - `ui`：当前界面
/// - `rows`：并排行列表
/// - `salt`：虚拟列表标识
fn render_diff_side(
    ui: &mut Ui,
    rows: &[SideRow],
    salt: impl std::hash::Hash + std::fmt::Debug,
) {
    const ROW_H: f32 = 20.0;
    const GUTTER: f32 = 22.0;
    let gutter_w = GUTTER * 2.0 + 4.0;
    paint_side_header(ui, "修改前", "修改后");
    // show_rows 会用外层 item_spacing 计算总高度，先清零避免行尾多出累积空白
    let prev_spacing_y = ui.spacing().item_spacing.y;
    ui.spacing_mut().item_spacing.y = 0.0;
    ScrollArea::vertical()
        .id_salt(("diff_side_scroll", salt))
        .auto_shrink([false, false])
        .show_rows(ui, ROW_H, rows.len(), |ui, range| {
            let width = ui.available_width().max(280.0);
            let painter = ui.painter().clone();
            let font = FontId::new(12.0, FontFamily::Monospace);
            let gutter_font = FontId::new(10.5, FontFamily::Monospace);
            for index in range {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::hover());
                paint_side_row(&painter, rect, &rows[index], &font, &gutter_font, gutter_w);
            }
        });
    ui.spacing_mut().item_spacing.y = prev_spacing_y;
}

/// 绘制标准差异列表
///
/// # 参数
/// - `ui`：当前界面
/// - `lines`：差异行列表
/// - `salt`：虚拟列表标识
fn render_diff(
    ui: &mut Ui,
    lines: &[DiffLine],
    salt: impl std::hash::Hash + std::fmt::Debug,
) {
    const ROW_H: f32 = 18.0;
    const GUTTER: f32 = 22.0;
    let gutter_w = GUTTER * 2.0 + 4.0;
    // show_rows 会用外层 item_spacing 计算总高度，先清零避免行尾多出累积空白
    let prev_spacing_y = ui.spacing().item_spacing.y;
    ui.spacing_mut().item_spacing.y = 0.0;
    ScrollArea::vertical()
        .id_salt(("diff_scroll", salt))
        .auto_shrink([false, false])
        .show_rows(ui, ROW_H, lines.len(), |ui, range| {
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
    ui.spacing_mut().item_spacing.y = prev_spacing_y;
}

/// 绘制全部文件的合并差异列表
///
/// # 参数
/// - `ui`：当前界面
/// - `diff`：合并差异数据
/// - `statuses`：工作区改动状态
/// - `uncommitted`：是否未提交快照
/// - `idle`：是否没有待处理任务
/// - `side_by_side`：是否并排显示
/// - `scroll_key`：仓库标签的稳定编号，用于隔离各仓库的滚动位置
/// - `acts`：收集用户动作
fn render_all_diffs(
    ui: &mut Ui,
    diff: &AllDiff,
    statuses: &[repo::ScmChange],
    uncommitted: bool,
    idle: bool,
    side_by_side: bool,
    scroll_key: u64,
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
        paint_side_header(ui, "修改前", "修改后");
    }
    // show_rows 会用外层 item_spacing 计算总高度，先清零避免行尾多出累积空白
    let prev_spacing_y = ui.spacing().item_spacing.y;
    ui.spacing_mut().item_spacing.y = 0.0;
    ScrollArea::vertical()
        .id_salt(("all_diff_scroll", scroll_key))
        .auto_shrink([false, false])
        .show_rows(ui, ROW_H, rows.len(), |ui, range| {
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
                                theme::bg_hover()
                            } else {
                                theme::bg_panel_alt()
                            },
                        );
                        painter.rect_filled(
                            Rect::from_min_size(rect.left_top(), Vec2::new(rect.width(), 1.0)),
                            0,
                            theme::border(),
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
                                    theme::fg_secondary(),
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
                                    theme::accent(),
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
                                theme::diff_del_fg(),
                            );
                            x -= del_galley.size().x;
                            painter.galley(
                                Pos2::new(x, rect.center().y - del_galley.size().y * 0.5),
                                del_galley,
                                theme::diff_del_fg(),
                            );
                            x -= 6.0;
                            let add_galley = painter.layout_no_wrap(
                                format!("+{add}"),
                                stats_font,
                                theme::diff_add_fg(),
                            );
                            x -= add_galley.size().x;
                            painter.galley(
                                Pos2::new(x, rect.center().y - add_galley.size().y * 0.5),
                                add_galley,
                                theme::diff_add_fg(),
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
                            theme::fg_primary(),
                            (stats_right - path_x - 10.0).max(30.0),
                        );
                        painter.galley(
                            Pos2::new(path_x, rect.center().y - galley.size().y * 0.5),
                            galley,
                            theme::fg_primary(),
                        );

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
                            theme::diff_meta_fg(),
                            (width - 44.0).max(80.0),
                        );
                        painter.galley(
                            Pos2::new(rect.left() + 34.0, rect.center().y - galley.size().y * 0.5),
                            galley,
                            theme::diff_meta_fg(),
                        );
                    }
                    AllRow::Truncated(hidden) => {
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::hover());
                        let painter = ui.painter();
                        painter.rect_filled(rect, 0, theme::bg_root());
                        let text = format!("还有 {hidden} 个文件未展开（差异内容过多，已截断）");
                        let galley = fit_text(
                            &painter.clone(),
                            &text,
                            FontId::new(11.5, FontFamily::Proportional),
                            theme::fg_muted(),
                            (width - 44.0).max(80.0),
                        );
                        painter.galley(
                            Pos2::new(rect.left() + 34.0, rect.center().y - galley.size().y * 0.5),
                            galley,
                            theme::fg_muted(),
                        );
                    }
                }
            }
        });
    ui.spacing_mut().item_spacing.y = prev_spacing_y;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证行首下标与字符下标到行列号的换算覆盖空文本、中文与末尾换行
    #[test]
    fn viewer_line_starts_and_cols_handle_unicode_and_trailing_newline() {
        assert_eq!(viewer_line_starts(""), vec![0]);
        assert_eq!(viewer_line_col("", 0), (1, 1));

        let text = "ab\ncd\n";
        assert_eq!(viewer_line_starts(text), vec![0, 3, 6]);
        assert_eq!(viewer_line_col(text, 0), (1, 1));
        assert_eq!(viewer_line_col(text, 2), (1, 3));
        assert_eq!(viewer_line_col(text, 3), (2, 1));
        assert_eq!(viewer_line_col(text, 5), (2, 3));
        assert_eq!(viewer_line_col(text, 6), (3, 1));
        assert_eq!(viewer_line_col(text, 999), (3, 1));

        let unicode = "中文\nx";
        assert_eq!(viewer_line_starts(unicode), vec![0, 3]);
        assert_eq!(viewer_line_col(unicode, 1), (1, 2));
        assert_eq!(viewer_line_col(unicode, 2), (1, 3));
        assert_eq!(viewer_line_col(unicode, 3), (2, 1));
    }

    /// 验证差异解析为新增与删除行分配正确行号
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

    /// 验证空差异返回空行列表
    #[test]
    fn diff_parser_handles_empty() {
        assert!(parse_diff("").is_empty());
    }

    /// 创建测试用的临时仓库目录
    ///
    /// # 参数
    /// - `name`：测试名称
    ///
    /// # 返回值
    /// 仓库路径
    /// 测试专用配置目录守卫，生命周期内绑定当前线程的配置路径，结束时自动清理
    pub(crate) struct TestConfigDirGuard(PathBuf);

    impl TestConfigDirGuard {
        pub(crate) fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir()
                .join(format!("ggs_cfg_{tag}_{}_{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            TEST_CONFIG_DIR.with(|slot| *slot.borrow_mut() = Some(dir.clone()));
            TestConfigDirGuard(dir)
        }
    }

    impl Drop for TestConfigDirGuard {
        fn drop(&mut self) {
            TEST_CONFIG_DIR.with(|slot| *slot.borrow_mut() = None);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn test_repo(name: &str) -> std::path::PathBuf {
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

    /// 验证提交、建分支、切换与软重置流程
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

        // 空提交信息在调用 git 之前就被拒绝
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
        // 软重置：提交从分支上消失，b.txt 仍保持暂存
        assert!(!repo::git(&dir, &["log", "--oneline"]).unwrap().contains("second commit"));
        let status = repo::git(&dir, &["status", "--porcelain"]).unwrap();
        assert!(status.contains("A  b.txt"), "status was {status:?}");

        execute_op(&dir, Op::Unstage("b.txt".into())).unwrap();
        let status = repo::git(&dir, &["status", "--porcelain"]).unwrap();
        assert!(status.contains("?? b.txt"), "status was {status:?}");

        execute_op(
            &dir,
            Op::CreateTag {
                name: "v0.1".into(),
                at: "HEAD".into(),
                message: String::new(),
            },
        )
        .unwrap();
        assert!(repo::git(&dir, &["tag"]).unwrap().contains("v0.1"));
        execute_op(&dir, Op::DeleteTag("v0.1".into())).unwrap();
        assert!(!repo::git(&dir, &["tag"]).unwrap().contains("v0.1"));

        execute_op(&dir, Op::CheckoutBranch("main".into())).unwrap();
        execute_op(&dir, Op::DeleteBranch("feature".into())).unwrap();
        let branches = repo::git(&dir, &["branch", "--format=%(refname:short)"]).unwrap();
        assert!(!branches.contains("feature"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证储藏、应用与弹出流程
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

    /// 验证更改提交信息：HEAD 直接 amend 保留文件内容，非 HEAD 生成 reword 计划
    #[test]
    fn commit_message_editing_amends_head_and_builds_reword_plan() {
        let dir = test_repo("message");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "first"]).unwrap();
        std::fs::write(dir.join("b.txt"), "two\n").unwrap();
        repo::git(&dir, &["add", "b.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "second"]).unwrap();
        std::fs::write(dir.join("c.txt"), "three\n").unwrap();
        repo::git(&dir, &["add", "c.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "third"]).unwrap();
        repo::git(&dir, &["checkout", "-q", "-b", "side"]).unwrap();
        repo::git(&dir, &["commit", "-q", "--allow-empty", "-m", "side work"]).unwrap();
        repo::git(&dir, &["checkout", "-q", "main"]).unwrap();

        let head_before = repo::git(&dir, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
        let tree_before = repo::git(&dir, &["rev-parse", "HEAD^{tree}"]).unwrap().trim().to_string();
        execute_op(
            &dir,
            Op::AmendCommitMessage("third subject\n\nthird body".into()),
        )
        .unwrap();
        let head_after = repo::git(&dir, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
        assert_ne!(head_before, head_after);
        assert_eq!(
            repo::git(&dir, &["rev-parse", "HEAD^{tree}"]).unwrap().trim(),
            tree_before
        );
        let message = repo::git(&dir, &["log", "-1", "--format=%B"]).unwrap();
        assert!(message.contains("third subject"));
        assert!(message.contains("third body"));
        assert!(execute_op(&dir, Op::AmendCommitMessage("   ".into())).is_err());

        let session = RepoSession::open(&dir).unwrap();
        let second = session
            .commits
            .iter()
            .find(|commit| commit.message == "second")
            .unwrap()
            .hash
            .clone();
        let first = session
            .commits
            .iter()
            .find(|commit| commit.message == "first")
            .unwrap()
            .hash
            .clone();
        let side = session
            .commits
            .iter()
            .find(|commit| commit.message == "side work")
            .unwrap()
            .hash
            .clone();
        let head = session.head_commit.clone().unwrap();
        let full = session.commit_message(&head).unwrap();
        assert!(full.contains("third subject"));
        assert!(full.contains("third body"));

        let (base, items) = reword_plan_for(&session, &second, "second reworded\n\nbody").unwrap();
        assert_eq!(base, first);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].hash, second);
        assert_eq!(items[0].action, RebaseAction::Reword);
        assert_eq!(items[0].message, "second reworded\n\nbody");
        assert_eq!(items[1].hash, head);
        assert_eq!(items[1].action, RebaseAction::Pick);
        let error = reword_plan_for(&session, &side, "x").unwrap_err();
        assert!(error.contains("不在当前分支"), "error was {error:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证会话读取提交图、引用与未提交行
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
        repo::git(&dir, &["tag", "release-1.0"]).unwrap();
        std::fs::write(dir.join("dirty.txt"), "dirty\n").unwrap();

        let session = RepoSession::open(&dir).unwrap();
        assert_eq!(session.branch_head.as_deref(), Some("main"));
        assert!(session.branch_refs.iter().any(|(name, _)| name == "side"));
        assert!(session.tag_refs.iter().any(|(name, _)| name == "release-1.0"));
        // 4 个真实提交，顶部额外有一行合成的未提交
        assert_eq!(session.commits.len(), 5);
        assert_eq!(session.commits[0].hash, UNCOMMITTED);
        assert_eq!(session.layout.row_count, 5);
        assert!(session.layout.max_x >= 2, "merge should use at least two lanes");
        // 未提交行位于 HEAD 上方第 0 泳道
        assert_eq!(session.layout.vertices[0].x, 0);
        assert!(session.commits[1].tags.iter().any(|t| t == "release-1.0"));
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

    /// 验证合并差异包含全部改动文件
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
        let diff = build_all_diff(&session.root, session.head_commit.as_deref(), &details);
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

    /// 验证合并差异受文件数量上限约束
    #[test]
    fn all_diff_caps_file_count() {
        let dir = test_repo("cap");
        for i in 0..65 {
            std::fs::write(dir.join(format!("f{i}.txt")), "x\n").unwrap();
        }
        let session = RepoSession::open(&dir).unwrap();
        let details = session.commit_details(UNCOMMITTED).unwrap();
        assert_eq!(details.file_changes.len(), 65);
        let diff = build_all_diff(&session.root, session.head_commit.as_deref(), &details);
        assert_eq!(diff.sections.len(), 60);
        assert!(matches!(diff.rows.last(), Some(AllRow::Truncated(5))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证单次 diff 合并解析在根提交与重命名提交上都与预期一致
    #[test]
    fn commit_details_single_diff_handles_root_and_rename() {
        let dir = test_repo("single_diff");
        std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(dir.join("keep.txt"), "same content line1\nline2\nline3\nline4\n").unwrap();
        repo::git(&dir, &["add", "."]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "root"]).unwrap();

        let session = RepoSession::open(&dir).unwrap();
        let root_details = session.commit_details(session.head_commit.as_deref().unwrap()).unwrap();
        assert_eq!(root_details.file_changes.len(), 2);
        assert!(root_details.file_changes.iter().all(|c| c.kind == 'A'));
        let a_change = root_details.file_changes.iter().find(|c| c.new_path == "a.txt").unwrap();
        assert_eq!(a_change.additions, Some(3));

        repo::git(&dir, &["mv", "keep.txt", "moved.txt"]).unwrap();
        std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        repo::git(&dir, &["add", "."]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "rename_and_edit"]).unwrap();
        let session = RepoSession::open(&dir).unwrap();
        let details = session.commit_details(session.head_commit.as_deref().unwrap()).unwrap();
        assert_eq!(details.file_changes.len(), 2);
        let moved = details.file_changes.iter().find(|c| c.new_path == "moved.txt").unwrap();
        assert_eq!(moved.kind, 'R');
        assert_eq!(moved.old_path, "keep.txt");
        assert_eq!(moved.additions, Some(0));
        assert_eq!(moved.deletions, Some(0));
        let edited = details.file_changes.iter().find(|c| c.new_path == "a.txt").unwrap();
        assert_eq!(edited.kind, 'M');
        assert_eq!(edited.additions, Some(1));

        let (resolved_root, git_dir) = repo::resolve_repo_dirs(&dir).unwrap();
        assert_eq!(resolved_root, repo::discover_root(&dir).unwrap());
        assert!(git_dir.ends_with(".git"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证打开仓库立即返回不阻塞 UI，加载状态显示期间重复打开同一路径只复用标签
    #[test]
    fn open_repo_tab_is_nonblocking_and_dedupes_pending_open() {
        let dir = test_repo("async_open_nonblock");
        repo::git(&dir, &["commit", "-q", "--allow-empty", "-m", "init"]).unwrap();
        let _cfg = TestConfigDirGuard::new("async_open");
        let ctx = egui::Context::default();
        let mut app = GitGraphApp::from_config(None);
        let start = Instant::now();
        app.open_repo_tab(&dir, &ctx, false);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "打开仓库调用不应阻塞 UI 线程：{elapsed:?}"
        );
        assert_eq!(app.workspaces.len(), 1);
        assert!(app.workspaces[0].session.is_none());
        assert!(app.workspaces[0].opening.is_some());
        assert!(app.workspaces[0].tab_title().ends_with('…'));

        app.open_repo_tab(&dir, &ctx, false);
        assert_eq!(app.workspaces.len(), 1);
        app.wait_for_openings(&ctx);
        let workspace = &app.workspaces[0];
        assert!(workspace.opening.is_none());
        assert!(workspace.session.is_some());
        assert!(workspace.details.is_some());

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 验证命令行解析忽略 --cmd 与其命令文本，只取显式路径参数
    #[test]
    fn cli_repo_arg_ignores_cmd_payload_and_flags() {
        let to_args = |items: &[&str]| {
            items.iter().map(|s| s.to_string()).collect::<Vec<_>>()
        };
        assert!(cli_repo_arg(&to_args(&[])).is_none());
        assert!(cli_repo_arg(&to_args(&["--stdio"])).is_none());
        assert!(cli_repo_arg(&to_args(&["--cmd", "repo.open --path D:/x"])).is_none());
        assert_eq!(
            cli_repo_arg(&to_args(&["--cmd", "tab.list", "D:/repo"])),
            Some(PathBuf::from("D:/repo"))
        );
        assert_eq!(
            cli_repo_arg(&to_args(&["--stdio", "--other", "D:/work"])),
            Some(PathBuf::from("D:/work"))
        );
    }

    /// 验证打开标签列表持久化与缺字段读取，且工作区偏好保存不覆盖标签列表
    #[test]
    fn config_open_repos_roundtrip_and_workspace_save_preserves() {
        let _cfg = TestConfigDirGuard::new("open_repos_cfg");
        write_config(&Config {
            light_theme: false,
            open_repos: vec!["D:/repo_a".to_string(), "D:/repo_b".to_string()],
            active_repo: Some("D:/repo_b".to_string()),
            ..Default::default()
        });
        let loaded = read_config().expect("配置应能读取");
        assert_eq!(loaded.open_repos, vec!["D:/repo_a", "D:/repo_b"]);
        assert_eq!(loaded.active_repo.as_deref(), Some("D:/repo_b"));

        let plain: Config = serde_json::from_str(r#"{"recent":["D:/x"]}"#).unwrap();
        assert!(plain.open_repos.is_empty());
        assert!(plain.active_repo.is_none());

        let mut app = GitGraphApp::from_config(read_config());
        app.workspaces[0].light_theme = true;
        app.workspaces[0].save_config();
        let after = read_config().expect("工作区保存后配置仍可读");
        assert!(after.light_theme);
        assert_eq!(after.open_repos, vec!["D:/repo_a", "D:/repo_b"]);
        assert_eq!(after.active_repo.as_deref(), Some("D:/repo_b"));
    }

    /// 验证启动恢复上次打开的标签与激活项，切换、关闭与退出均同步写盘
    #[test]
    fn restore_session_recovers_tabs_active_and_persists_changes() {
        let _cfg = TestConfigDirGuard::new("restore_tabs_cfg");
        let repo_a = test_repo("sess_tab_a");
        let repo_b = test_repo("sess_tab_b");
        for dir in [&repo_a, &repo_b] {
            repo::git(dir, &["commit", "-q", "--allow-empty", "-m", "init"]).unwrap();
        }
        let a_text = repo_a.to_string_lossy().replace('\\', "/");
        let b_text = repo_b.to_string_lossy().replace('\\', "/");
        write_config(&Config {
            open_repos: vec![
                a_text.clone(),
                b_text.clone(),
                "Z:/ggs_missing_repo".to_string(),
            ],
            active_repo: Some(b_text.clone()),
            ..Default::default()
        });

        let ctx = egui::Context::default();
        let mut app = GitGraphApp::from_config(read_config());
        app.restore_saved_session(&ctx);
        app.wait_for_openings(&ctx);
        app.save_session_config();

        assert_eq!(app.workspaces.len(), 2);
        assert!(app.workspaces.iter().all(|ws| ws.session.is_some()));
        let active_root = workspace_tab_root(&app.workspaces[app.active]).unwrap();
        assert_eq!(repo_config_key(&active_root), repo_config_key(&repo_b));

        app.switch_to(0, &ctx);
        let after_switch = read_config().unwrap();
        assert_eq!(after_switch.open_repos.len(), 2);
        assert_eq!(
            after_switch.active_repo.map(|p| repo_config_key(Path::new(&p))),
            Some(repo_config_key(&repo_a))
        );

        app.close_tab(0, &ctx);
        let after_close = read_config().unwrap();
        assert_eq!(after_close.open_repos.len(), 1);
        assert_eq!(
            after_close.active_repo.map(|p| repo_config_key(Path::new(&p))),
            Some(repo_config_key(&repo_b))
        );

        <GitGraphApp as eframe::App>::on_exit(&mut app, None);
        let after_exit = read_config().unwrap();
        assert_eq!(after_exit.open_repos.len(), 1);

        std::fs::remove_dir_all(&repo_a).ok();
        std::fs::remove_dir_all(&repo_b).ok();
    }

    /// 验证上次无打开标签时启动保持欢迎页，不再回退打开进程当前目录
    #[test]
    fn restore_session_empty_keeps_welcome_without_opening_cwd() {
        let _cfg = TestConfigDirGuard::new("restore_empty_cfg");
        write_config(&Config::default());
        let ctx = egui::Context::default();
        let mut app = GitGraphApp::from_config(read_config());
        app.restore_saved_session(&ctx);
        assert_eq!(app.workspaces.len(), 1);
        assert!(app.workspaces[0].session.is_none());
        assert!(app.workspaces[0].opening.is_none());
    }

    /// 验证欢迎页居中栏宽度计算与最近路径拆分
    #[test]
    fn welcome_column_and_recent_path_helpers_work() {
        let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 840.0));
        let col = welcome_column_rect(area);
        assert!((col.width() - 560.0).abs() < 0.01);
        assert!((col.left() - 360.0).abs() < 0.01);

        let narrow = Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 700.0));
        let narrow_col = welcome_column_rect(narrow);
        assert!((narrow_col.left() - 16.0).abs() < 0.01);
        assert!(narrow_col.right() <= narrow.right() - 16.0);

        assert_eq!(recent_item_title("D:/work/LitchiCore"), "LitchiCore");
        assert_eq!(recent_item_parent("D:/work/LitchiCore"), "D:/work");
        assert_eq!(recent_item_title("C:\\Users\\dev\\Repo\\"), "Repo");
        assert_eq!(recent_item_parent("C:\\Users\\dev\\Repo\\"), "C:/Users/dev");
    }

    /// 无头渲染欢迎页，断言三张卡片同排居中且最近列表不被底部裁切
    #[test]
    fn welcome_page_renders_aligned_cards_and_recent_items() {
        let _cfg = TestConfigDirGuard::new("welcome_ui");
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx, false);
        let mut app = GitGraphApp::from_config(None);
        app.workspaces[0].recent = (0..7)
            .map(|i| format!("D:/projects/demo/repo_{i}"))
            .collect();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 840.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| app.workspaces[0].ui(ui));
        output.textures_delta.clear();

        let rects: Vec<Rect> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Rect(rs) => Some(rs.rect),
                _ => None,
            })
            .collect();
        let mut cards: Vec<Rect> = rects
            .iter()
            .filter(|r| (r.height() - 84.0).abs() < 0.5)
            .copied()
            .collect();
        cards.sort_by(|a, b| a.left().total_cmp(&b.left()));
        assert_eq!(cards.len(), 3, "应绘制三张同尺寸开始卡片");
        assert!((cards[0].top() - cards[1].top()).abs() < 0.5);
        assert!((cards[1].top() - cards[2].top()).abs() < 0.5);
        assert!((cards[0].left() - 360.0).abs() < 1.5);
        assert!((cards[0].width() - cards[1].width()).abs() < 0.5);
        assert!(((cards[2].right() - cards[0].left()) - 560.0).abs() < 3.0);

        let mut items: Vec<Rect> = rects
            .iter()
            .filter(|r| (r.height() - 52.0).abs() < 0.5 && (r.width() - 560.0).abs() < 1.0)
            .copied()
            .collect();
        items.sort_by(|a, b| a.top().total_cmp(&b.top()));
        assert_eq!(items.len(), 5, "最近列表最多展示 5 条记录");
        for (index, item) in items.iter().enumerate() {
            assert!((item.left() - cards[0].left()).abs() < 1.5, "列表左缘应与卡片栏对齐");
            if index > 0 {
                assert!((item.top() - items[index - 1].bottom() - 6.0).abs() < 0.5);
            }
        }
        assert!(items.last().unwrap().bottom() < 840.0 - 60.0, "最近列表不能被底部裁切");
    }

    /// 实测统一按钮与输入框的渲染高度处于同一区间
    #[test]
    fn form_inputs_and_buttons_have_matching_heights() {
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx, false);
        let mut value = String::new();
        let mut heights: Vec<f32> = Vec::new();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let b1 = ui.add(secondary_dialog_button("取消"));
            let b2 = ui.add(primary_dialog_button("克隆"));
            let b3 = ui.button("保存");
            let b4 = ui.add(egui::Button::new("选择位置…").min_size(Vec2::new(108.0, 28.0)));
            let e1 = ui.add(form_text_edit(
                egui::TextEdit::singleline(&mut value).desired_width(360.0),
            ));
            heights.extend([b1.rect.height(), b2.rect.height(), b3.rect.height(), b4.rect.height(), e1.rect.height()]);
        });
        output.textures_delta.clear();
        assert_eq!(heights.len(), 5);
        for h in &heights {
            assert!(*h >= 27.5 && *h <= 30.5, "控件高度应为约 28px，实际 {h}");
        }
        assert!((heights[4] - heights[2]).abs() <= 1.5, "输入框高度应与普通按钮一致：{:?}", heights);
    }

    /// 无头渲染身份设置页，验证输入框加高且两列不超出设置页宽度
    #[test]
    fn identity_settings_inputs_are_taller_and_within_page_width() {
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx, false);
        let mut state = CredUi {
            section: CredSection::Identity,
            local_name: String::new(),
            local_email: String::new(),
            local_override: false,
            effective_name: String::new(),
            effective_email: String::new(),
            keys: Vec::new(),
            new_key_name: String::new(),
            new_key_comment: String::new(),
            host: String::new(),
            testing: false,
            test_rx: None,
            test_output: None,
            helper_current: String::new(),
            helper_global: String::new(),
            helper_input: String::new(),
            proxy_current: String::new(),
            proxy_global: String::new(),
            proxy_input: String::new(),
            remotes: Vec::new(),
            new_remote_name: String::new(),
            new_remote_url: String::new(),
            branches: Vec::new(),
            remote_branches: Vec::new(),
            error: String::new(),
            note: String::new(),
        };
        let mut actions = Vec::new();
        let area = Rect::from_min_size(Pos2::new(40.0, 40.0), Vec2::new(688.0, 400.0));
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(area)
                    .layout(Layout::top_down(Align::Min)),
                |ui| {
                    cred_identity_page(ui, &mut state, &mut actions);
                },
            );
        });
        output.textures_delta.clear();
        let input_rects: Vec<Rect> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Rect(rs)
                    if rs.rect.height() >= 27.0
                        && rs.rect.height() <= 30.5
                        && rs.rect.width() > 200.0 =>
                {
                    Some(rs.rect)
                }
                _ => None,
            })
            .collect();
        assert_eq!(input_rects.len(), 2, "身份页应有用户名与邮箱两个加高输入框");
        for r in &input_rects {
            assert!(r.left() >= area.left() && r.right() <= area.right() + 1.0);
        }
    }

    /// 验证合并差异不在 UI 线程同步构建，而是后台完成后回填缓存
    #[test]
    fn all_diff_is_built_in_background_and_cached() {
        let dir = test_repo("async_all_diff");
        std::fs::write(dir.join("a.txt"), "base\n").unwrap();
        repo::git(&dir, &["add", "."]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "init"]).unwrap();

        let ctx = egui::Context::default();
        let mut workspace = Workspace::from_shared(1, Vec::new(), true, true, false, None, None);
        workspace.open_repo(&dir, &ctx, false);
        workspace.wait_for_open(&ctx);
        assert!(workspace.session.is_some());
        assert!(workspace.details.is_some());
        assert!(workspace.all_diff_cache.is_none());

        workspace.ensure_all_diff(&ctx);
        assert!(workspace.all_diff_rx.is_some());
        assert!(workspace.all_diff_cache.is_none());
        for _ in 0..150 {
            workspace.poll_all_diff();
            if workspace.all_diff_cache.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(workspace.all_diff_rx.is_none());
        let (cached_key, diff) = workspace.all_diff_cache.as_ref().expect("后台差异应已回填");
        let expected_key = format!(
            "{}:{}",
            workspace.details.as_ref().unwrap().hash,
            workspace.reload_counter
        );
        assert_eq!(cached_key, &expected_key);
        assert!(!diff.rows.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证两个提交比较生成树差异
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

        let built = build_all_diff(&session.root, session.head_commit.as_deref(), &cmp);
        assert_eq!(built.sections.len(), 2);
        assert!(built
            .side_rows
            .iter()
            .any(|row| matches!(row, AllRow::SideLine { .. })));
        assert_eq!(built.rows.len(), built.side_rows.len());

        // 提交与自身比较没有任何改动
        let same = session.compare_details(&second, &second).unwrap();
        assert!(same.file_changes.is_empty());

        // 没有并排缓存时单文件路径仍然可用
        let text = session.file_diff(&cmp, &cmp.file_changes[0]);
        assert!(text.contains("diff --git"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证 rebase 计划按从旧到新列出提交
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

    /// 验证合并冲突解决与中止流程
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

        assert!(execute_op(
            &dir,
            Op::Merge {
                target: "side".into(),
                no_ff: false,
                squash: false,
            }
        )
        .is_err());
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

        // 两侧都保留，写回文件并暂存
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
        // 合并仍处于暂停中，等待继续
        assert_eq!(session.operation, Some("merge"));

        // 中止会恢复合并前的工作区并清除操作状态
        execute_op(&dir, Op::AbortOperation("merge")).unwrap();
        let session = RepoSession::open(&dir).unwrap();
        assert_eq!(session.operation, None);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap().replace("\r\n", "\n"),
            "main\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 把测试用的路径列表转成显示路径
    ///
    /// # 参数
    /// - `items`：路径列表
    ///
    /// # 返回值
    /// 字符串向量
    fn tab_paths(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    /// 验证新视图自动打开文件标签并把摘要设为当前页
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
        // Sublime Merge 风格：默认显示摘要标签而不是文件标签
        assert_eq!(selected, None);

        // 没有改动的提交只保留摘要标签
        sync_detail_tabs(&mut tabs, &mut selected, &[], false, Some("a.txt"));
        assert!(tabs.is_empty());
        assert_eq!(selected, None);
    }

    /// 验证摘要标签标题覆盖提交、未提交与比较
    #[test]
    fn summary_tab_label_covers_commit_uncommitted_and_compare() {
        assert_eq!(summary_tab_label("0123456789abcdef"), "摘要");
        assert_eq!(summary_tab_label(UNCOMMITTED), "未提交的更改");
        let key = repo::compare_key("aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb");
        assert_eq!(summary_tab_label(&key), "比较 aaaaaaaa → bbbbbbbb");
    }

    /// 验证自动打开标签有上限且后续文件按需打开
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
        // 打开已打开的文件只会聚焦该标签
        open_detail_tab(&mut tabs, &mut selected, &paths, 0);
        assert_eq!(selected, Some(0));
        assert_eq!(tabs.len(), MAX_AUTO_TABS + 1);
    }

    /// 验证同提交刷新保留已关闭标签并按路径重排
    #[test]
    fn same_commit_refresh_keeps_closed_tabs_and_remaps_order() {
        let first = tab_paths(&["a.txt", "b.txt", "c.txt"]);
        let mut tabs = Vec::new();
        let mut selected = None;
        sync_detail_tabs(&mut tabs, &mut selected, &first, false, None);
        // 关闭 b.txt 并把 c.txt 设为当前页
        close_detail_tab(&mut tabs, &mut selected, 1);
        selected = Some(2);
        // 刷新后列表重排：标签按路径重新定位，b.txt 保持关闭
        // 当前页跟随 c.txt 到它的新位置
        let reordered = tab_paths(&["c.txt", "a.txt", "b.txt"]);
        sync_detail_tabs(&mut tabs, &mut selected, &reordered, true, Some("c.txt"));
        assert_eq!(
            tabs.iter().map(|tab| (tab.index, tab.path.as_str())).collect::<Vec<_>>(),
            [(1, "a.txt"), (0, "c.txt")]
        );
        assert_eq!(selected, Some(0));
    }

    /// 验证关闭当前标签后激活相邻标签再回到摘要
    #[test]
    fn closing_active_tab_activates_neighbour_then_overview() {
        let paths = tab_paths(&["a.txt", "b.txt", "c.txt"]);
        let mut tabs = Vec::new();
        let mut selected = None;
        sync_detail_tabs(&mut tabs, &mut selected, &paths, false, None);
        selected = Some(1);
        close_detail_tab(&mut tabs, &mut selected, 1);
        // c.txt 滑入被关闭的位置并成为当前页
        assert_eq!(tabs.iter().map(|tab| tab.index).collect::<Vec<_>>(), [0, 2]);
        assert_eq!(selected, Some(2));
        close_detail_tab(&mut tabs, &mut selected, 2);
        assert_eq!(selected, Some(0));
        // 关闭后台标签保持当前页不变
        close_detail_tab(&mut tabs, &mut selected, 2);
        assert_eq!(selected, Some(0));
        // 关闭最后一个文件标签回到摘要页
        close_detail_tab(&mut tabs, &mut selected, 0);
        assert_eq!(selected, None);
        assert!(tabs.is_empty());
    }

    /// 验证关闭其他标签只保留所选页面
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

    /// 验证无远程推送被拒绝且添加远程后成功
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
        // 未配置远程时推送被拒绝并给出明确提示
        let error = execute_op(
            &dir,
            Op::Push {
                branch: "main".into(),
                has_upstream: false,
                remote: String::new(),
                force: false,
            },
        )
        .unwrap_err();
        assert!(error.contains("没有配置远程"), "{error}");
        // 添加远程（推送提示所做的操作）后重试成功
        creds::add_remote(&dir, "origin", bare.to_str().unwrap()).unwrap();
        execute_op(
            &dir,
            Op::Push {
                branch: "main".into(),
                has_upstream: false,
                remote: "origin".into(),
                force: false,
            },
        )
        .unwrap();
        assert!(repo::git(&bare, &["rev-parse", "--verify", "refs/heads/main"]).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
    }

    /// 验证改写提交信息后普通推送被拒且强制推送可更新远程
    #[test]
    fn force_push_after_rewriting_commit_message_updates_remote() {
        let dir = test_repo("push_force");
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
        let bare = std::env::temp_dir().join(format!("ggs_test_bare_force_{unique}"));
        std::fs::create_dir_all(&bare).unwrap();
        repo::git(&bare, &["init", "-q", "--bare", "-b", "main"]).unwrap();
        creds::add_remote(&dir, "origin", bare.to_str().unwrap()).unwrap();
        execute_op(
            &dir,
            Op::Push {
                branch: "main".into(),
                has_upstream: false,
                remote: "origin".into(),
                force: false,
            },
        )
        .unwrap();
        // 改写 HEAD 提交信息后与远程分叉：1 个提交领先且 1 个提交落后
        execute_op(&dir, Op::AmendCommitMessage("rewritten subject".into())).unwrap();
        assert_eq!(upstream_divergence(&dir, "origin/main"), Some((1, 1)));
        let session = RepoSession::open(&dir).unwrap();
        assert_eq!((session.ahead, session.behind), (1, 1));
        let err = execute_op(
            &dir,
            Op::Push {
                branch: "main".into(),
                has_upstream: true,
                remote: "origin".into(),
                force: false,
            },
        )
        .unwrap_err();
        assert!(crate::git_msg::translate_output(&err).contains("推送被拒绝"), "{err}");
        execute_op(
            &dir,
            Op::Push {
                branch: "main".into(),
                has_upstream: true,
                remote: "origin".into(),
                force: true,
            },
        )
        .unwrap();
        let subject = repo::git(&bare, &["log", "-1", "--format=%s", "main"]).unwrap();
        assert_eq!(subject.trim(), "rewritten subject");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
    }

    /// 验证已配置但未抓取的远程可识别且推送提示可操作
    #[test]
    fn configured_remote_without_fetch_is_detected_and_push_hints_are_actionable() {
        let dir = test_repo("push_configured");
        // 已添加但从未抓取的远程还没有任何远程跟踪引用
        let missing = dir.join("no-such-remote.git");
        creds::add_remote(&dir, "origin", missing.to_str().unwrap()).unwrap();
        let session = RepoSession::open(&dir).unwrap();
        assert_eq!(session.remotes, vec!["origin".to_string()]);
        assert!(session.upstream.is_none());
        // 无上游推送会使用已配置的远程，而不是要求新建远程
        let err = execute_op(
            &dir,
            Op::Push {
                branch: "main".into(),
                has_upstream: false,
                remote: session.remotes[0].clone(),
                force: false,
            },
        )
        .unwrap_err();
        assert!(!err.contains("没有配置远程"), "{err}");
        assert!(err.contains("已尝试推送并设置 origin/main"), "{err}");
        // 网络失败附带可操作的中文提示，而不只是原始 fatal 信息
        let reset = "fatal: unable to access 'https://github.com/x/y.git/': Recv failure: Connection was reset";
        assert!(crate::git_msg::advice_for(reset).unwrap().contains("网络代理"));
        let auth = "fatal: Authentication failed for 'https://github.com/x/y.git/'";
        assert!(crate::git_msg::advice_for(auth).unwrap().contains("访问令牌"));
        assert!(crate::git_msg::advice_for("fatal: something unrelated").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证上游候选包含已抓取分支与本地分支名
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
        // 之前保存的远程分支在抓取前也会作为候选项提供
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
    }

    /// 验证分支上游配置只更新会话跟踪不改全局身份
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
        // 仓库级分支跟踪与身份配置不会改写全局配置
        assert_eq!(creds::get_identity_scoped(&dir, "user.name", true), global_name_before);
        assert_eq!(creds::get_identity_scoped(&dir, "user.email", true), global_email_before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证多仓库标签页的打开、去重、切换与关闭
    #[test]
    fn multi_repo_tabs_open_switch_dedupe_and_close() {
        let dir_a = test_repo("tabs_a");
        let dir_b = test_repo("tabs_b");
        repo::git(&dir_a, &["commit", "-q", "--allow-empty", "-m", "repo a"]).unwrap();
        repo::git(&dir_b, &["commit", "-q", "--allow-empty", "-m", "repo b"]).unwrap();
        let root_a = repo::discover_root(&dir_a).unwrap();
        let root_b = repo::discover_root(&dir_b).unwrap();

        // 配置写入当前线程独立的临时目录，不污染真实用户配置也不与其它测试竞争
        let _cfg = TestConfigDirGuard::new("tabs");

        let ctx = egui::Context::default();
        let mut app = GitGraphApp::from_config(None);
        assert_eq!(app.workspaces.len(), 1);
        assert!(app.workspaces[0].session.is_none());
        assert_eq!(app.workspaces[0].tab_title(), "欢迎");

        // 欢迎工作区打开仓库后就地成为第一个标签，调用立即返回，会话在后台加载
        app.open_repo_tab(&dir_a, &ctx, false);
        assert_eq!(app.workspaces.len(), 1);
        assert_eq!(app.active, 0);
        assert!(app.workspaces[0].session.is_none());
        assert!(app.workspaces[0].opening.is_some());
        app.wait_for_openings(&ctx);
        assert_eq!(app.workspaces[0].session.as_ref().unwrap().root, root_a);
        assert_eq!(
            app.workspaces[0].tab_title(),
            root_a.file_name().unwrap().to_string_lossy().to_string()
        );

        // 已有仓库时打开另一个仓库会新增标签并激活
        app.open_repo_tab(&dir_b, &ctx, false);
        assert_eq!(app.workspaces.len(), 2);
        assert_eq!(app.active, 1);
        app.wait_for_openings(&ctx);
        assert_eq!(app.workspaces[1].session.as_ref().unwrap().root, root_b);
        assert_ne!(app.workspaces[0].ui_key, app.workspaces[1].ui_key);
        assert_eq!(app.recent.len(), 2);

        // 各标签的选中提交与过滤条件互不影响
        app.workspaces[0].selected = Some("aaaa".to_string());
        app.workspaces[0].filter = "repo a".to_string();
        app.workspaces[1].selected = Some("bbbb".to_string());
        app.switch_to(0, &ctx);
        assert_eq!(app.active, 0);
        assert_eq!(app.workspaces[0].selected.as_deref(), Some("aaaa"));
        assert_eq!(app.workspaces[0].filter, "repo a");
        assert_eq!(app.workspaces[1].selected.as_deref(), Some("bbbb"));

        // 重复打开已存在的仓库只切换过去，不会重复开标签
        app.open_repo_tab(&dir_b, &ctx, true);
        assert_eq!(app.workspaces.len(), 2);
        assert_eq!(app.active, 1);
        assert!(app.workspaces[1]
            .recent
            .iter()
            .any(|path| path == &root_b.to_string_lossy()));

        // 在已有仓库的工作区调用 open_repo 只记录请求，不覆盖会话
        app.workspaces[1].open_repo(&dir_a, &ctx, false);
        assert_eq!(app.workspaces[1].session.as_ref().unwrap().root, root_b);
        assert!(app.workspaces[1].open_request.is_some());

        // 关闭当前标签回退到相邻标签
        app.close_tab(1, &ctx);
        assert_eq!(app.workspaces.len(), 1);
        assert_eq!(app.active, 0);
        assert_eq!(app.workspaces[0].session.as_ref().unwrap().root, root_a);

        // 关闭最后一个标签回到欢迎页
        app.close_tab(0, &ctx);
        assert_eq!(app.workspaces.len(), 1);
        assert_eq!(app.active, 0);
        assert!(app.workspaces[0].session.is_none());
        assert_eq!(app.workspaces[0].tab_title(), "欢迎");

        // 恢复环境变量与临时目录
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// 验证在同一帧内关闭激活标签或前序标签后继续绘制完整外框不会越界或关闭窗口
    #[test]
    fn closing_repo_tab_inside_ui_frame_does_not_panic_or_close_window() {
        let dir_a = test_repo("close_frame_a");
        let dir_b = test_repo("close_frame_b");
        let dir_c = test_repo("close_frame_c");
        for dir in [&dir_a, &dir_b, &dir_c] {
            repo::git(dir, &["commit", "-q", "--allow-empty", "-m", "init"]).unwrap();
        }
        let root_b = repo::discover_root(&dir_b).unwrap();

        // 配置写入本测试线程独立的临时目录，避免污染真实用户配置
        let _cfg = TestConfigDirGuard::new("close_frame");

        let ctx = egui::Context::default();
        let mut app = GitGraphApp::from_config(None);
        app.open_repo_tab(&dir_a, &ctx, false);
        app.open_repo_tab(&dir_b, &ctx, false);
        app.open_repo_tab(&dir_c, &ctx, false);
        assert_eq!(app.workspaces.len(), 3);
        assert_eq!(app.active, 2);
        app.wait_for_openings(&ctx);
        let root_c = repo::discover_root(&dir_c).unwrap();

        let run_frame = |app: &mut GitGraphApp| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.show_chrome(ui));
            output.textures_delta.clear();
        };
        run_frame(&mut app);

        // 关闭位于激活标签左侧的标签，工作区下标整体前移
        app.test_close_tab = Some(0);
        run_frame(&mut app);
        assert_eq!(app.workspaces.len(), 2);
        assert_eq!(app.active, 1);
        assert_eq!(app.workspaces[1].session.as_ref().unwrap().root, root_c);

        // 关闭当前激活标签后，后续绘制必须改用新的 active
        app.test_close_tab = Some(1);
        run_frame(&mut app);
        assert_eq!(app.workspaces.len(), 1);
        assert_eq!(app.active, 0);
        assert_eq!(app.workspaces[0].session.as_ref().unwrap().root, root_b);

        // 按 Ctrl+W 快捷键关闭最后一个仓库标签回到欢迎页，且不向窗口发送关闭指令
        let ctrl_w = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0))),
            events: vec![
                egui::Event::ModifiersChanged(egui::Modifiers::COMMAND),
                egui::Event::Key {
                key: egui::Key::W,
                physical_key: None,
                pressed: true,
                repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                },
            ],
            ..Default::default()
        };
        let mut output = ctx.run_ui(ctrl_w, |ui| app.show_chrome(ui));
        output.textures_delta.clear();
        assert_eq!(app.workspaces.len(), 1);
        assert!(app.workspaces[0].session.is_none());
        let commands = ctx.viewport_for(ctx.viewport_id(), |vp| vp.commands.clone());
        assert!(!commands.contains(&egui::ViewportCommand::Close));

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&dir_c);
    }

    /// 验证编辑缓冲区的读写、换行保留与二进制拦截
    #[test]
    fn file_editor_roundtrip_preserves_crlf_and_rejects_binary() {
        let dir = test_repo("editor_io");
        std::fs::write(dir.join("win.txt"), "one\r\ntwo\r\n").unwrap();
        let mut editor = FileEditor::load(&dir, "win.txt").unwrap();
        assert!(editor.crlf);
        assert_eq!(editor.text, "one\ntwo\n");
        assert!(!editor.dirty());

        editor.text.push_str("three\n");
        assert!(editor.dirty());
        editor.save(&dir).unwrap();
        assert!(!editor.dirty());
        assert_eq!(
            std::fs::read_to_string(dir.join("win.txt")).unwrap(),
            "one\r\ntwo\r\nthree\r\n"
        );

        std::fs::write(dir.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
        let binary_error = FileEditor::load(&dir, "bin.dat").err().unwrap();
        assert!(binary_error.contains("二进制"), "{binary_error}");

        std::fs::write(dir.join("gbk.txt"), [0xFFu8, 0xFE, 0x41]).unwrap();
        let utf8_error = FileEditor::load(&dir, "gbk.txt").err().unwrap();
        assert!(utf8_error.contains("UTF-8"), "{utf8_error}");

        let missing_error = FileEditor::load(&dir, "gone.txt").err().unwrap();
        assert!(missing_error.contains("不存在"), "{missing_error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证未提交文件在应用内编辑保存后刷新差异并保留标签
    #[test]
    fn uncommitted_file_editor_saves_and_refreshes_diff() {
        let dir = test_repo("editor_flow");
        let git = |args: &[&str]| repo::git(&dir, args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();

        let _cfg = TestConfigDirGuard::new("editor");

        let ctx = egui::Context::default();
        let mut workspace = Workspace::from_shared(0, Vec::new(), true, true, false, None, None);
        workspace.open_repo(&dir, &ctx, false);
        workspace.wait_for_open(&ctx);
        assert!(workspace.session.is_some());

        workspace.selected = Some(UNCOMMITTED.to_string());
        workspace.details_key = None;
        workspace.refresh_details();
        let index = workspace
            .details
            .as_ref()
            .unwrap()
            .file_changes
            .iter()
            .position(|change| repo::display_path(change) == "a.txt")
            .unwrap();
        workspace.selected_file = Some(index);
        workspace.tabs = vec![DetailTab {
            index,
            path: "a.txt".to_string(),
        }];

        workspace.open_file_editor("a.txt");
        assert_eq!(workspace.editors.len(), 1);
        assert_eq!(workspace.active_file_path().as_deref(), Some("a.txt"));

        workspace.editors[0].text = "one\ntwo\nthree\n".to_string();
        assert!(workspace.editors[0].dirty());
        workspace.save_active_editor(&ctx);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "one\ntwo\nthree\n"
        );
        assert!(!workspace.editors[0].dirty());
        // 保存后刷新详情，标签页与编辑缓冲保持
        assert_eq!(workspace.selected_file, Some(index));
        assert_eq!(workspace.tabs.len(), 1);
        assert_eq!(workspace.editors.len(), 1);

        // 有未保存修改时关闭编辑会先弹出确认框，没有修改时直接移除缓冲
        workspace.editors[0].text.push_str("draft\n");
        workspace.close_active_editor();
        assert!(matches!(workspace.modal, Some(Modal::CloseEditor { .. })));
        assert_eq!(workspace.editors.len(), 1);
        workspace.editors[0].text = workspace.editors[0].saved.clone();
        workspace.modal = None;
        workspace.close_active_editor();
        assert!(workspace.editors.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证初始化与克隆仓库：目录检查、地址推导与克隆后可打开
    #[test]
    fn init_and_clone_repository_flows() {
        let base = test_repo("init_clone");
        let fresh = base.join("fresh-project");
        init_repository(&fresh).unwrap();
        assert!(repo::git(&fresh, &["rev-parse", "--is-inside-work-tree"]).is_ok());
        assert!(RepoSession::open(&fresh).is_ok());
        // 已经属于 Git 仓库的目录不能再次初始化
        assert!(init_repository(&fresh).is_err());
        assert!(init_repository(&base).is_err());

        // 从 HTTPS 与 SSH 地址推导仓库目录名
        assert_eq!(
            repo_name_from_url("https://github.com/user/demo.git").as_deref(),
            Some("demo")
        );
        assert_eq!(repo_name_from_url("git@github.com:user/demo.git").as_deref(), Some("demo"));
        std::fs::write(base.join("a.txt"), "one\n").unwrap();
        repo::git(&base, &["add", "a.txt"]).unwrap();
        repo::git(&base, &["commit", "-q", "-m", "first"]).unwrap();
        // 非空目录与空地址在克隆前被拒绝
        assert!(prepare_clone_target("https://x/y.git", base.to_str().unwrap()).is_err());
        assert!(prepare_clone_target("", "").is_err());

        let target = base.join("cloned");
        let (url, resolved) =
            prepare_clone_target(base.to_str().unwrap(), target.to_str().unwrap()).unwrap();
        repo::git_clone(&url, &resolved, &[]).unwrap();
        let cloned = RepoSession::open(&resolved).unwrap();
        assert!(cloned.commits.iter().any(|commit| commit.message.contains("first")));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 验证重命名本地分支与删除远程分支
    #[test]
    fn rename_branch_and_delete_remote_branch() {
        let dir = test_repo("rename_delete");
        let git = |args: &[&str]| repo::git(&dir, args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "first"]);

        execute_op(
            &dir,
            Op::CreateBranch {
                name: "old-name".into(),
                at: "HEAD".into(),
                checkout: false,
            },
        )
        .unwrap();
        execute_op(
            &dir,
            Op::RenameBranch {
                old: "old-name".into(),
                new: "new-name".into(),
            },
        )
        .unwrap();
        let branches = git(&["branch", "--format=%(refname:short)"]);
        assert!(branches.lines().any(|name| name == "new-name"));
        assert!(!branches.lines().any(|name| name == "old-name"));

        // 重命名当前分支后 HEAD 指向新名称且提交不变
        let head_before = git(&["rev-parse", "HEAD"]).trim().to_string();
        execute_op(
            &dir,
            Op::RenameBranch {
                old: "main".into(),
                new: "trunk".into(),
            },
        )
        .unwrap();
        assert_eq!(git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(), "trunk");
        assert_eq!(git(&["rev-parse", "HEAD"]).trim(), head_before);

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let bare = std::env::temp_dir().join(format!("ggs_test_bare_delete_{unique}"));
        std::fs::create_dir_all(&bare).unwrap();
        repo::git(&bare, &["init", "-q", "--bare", "-b", "main"]).unwrap();
        creds::add_remote(&dir, "origin", bare.to_str().unwrap()).unwrap();
        execute_op(
            &dir,
            Op::Push {
                branch: "new-name".into(),
                has_upstream: false,
                remote: "origin".into(),
                force: false,
            },
        )
        .unwrap();
        assert!(repo::git(&bare, &["rev-parse", "--verify", "refs/heads/new-name"]).is_ok());
        execute_op(
            &dir,
            Op::DeleteRemoteBranch {
                remote: "origin".into(),
                branch: "new-name".into(),
            },
        )
        .unwrap();
        assert!(repo::git(&bare, &["rev-parse", "--verify", "refs/heads/new-name"]).is_err());

        let (remote, branch) = split_remote_branch("origin/feature/login", &["origin".into()]);
        assert_eq!((remote.as_str(), branch.as_str()), ("origin", "feature/login"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
    }

    /// 验证标签说明为空时创建轻量标签，填写说明时创建附注标签
    #[test]
    fn tag_message_creates_annotated_tag() {
        let dir = test_repo("tag_message");
        repo::git(&dir, &["commit", "-q", "--allow-empty", "-m", "base"]).unwrap();
        execute_op(
            &dir,
            Op::CreateTag {
                name: "light".into(),
                at: "HEAD".into(),
                message: String::new(),
            },
        )
        .unwrap();
        assert_eq!(repo::git(&dir, &["cat-file", "-t", "light"]).unwrap().trim(), "commit");
        execute_op(
            &dir,
            Op::CreateTag {
                name: "annotated".into(),
                at: String::new(),
                message: "发布 1.0".into(),
            },
        )
        .unwrap();
        assert_eq!(
            repo::git(&dir, &["cat-file", "-t", "annotated"]).unwrap().trim(),
            "tag"
        );
        let body = repo::git(
            &dir,
            &["for-each-ref", "refs/tags/annotated", "--format=%(contents)"],
        )
        .unwrap();
        assert!(body.contains("发布 1.0"), "{body}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证 --no-ff 生成合并提交，--squash 把更改暂存而不生成提交
    #[test]
    fn merge_options_no_ff_and_squash() {
        let dir = test_repo("merge_opts");
        let git = |args: &[&str]| repo::git(&dir, args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        std::fs::write(dir.join("base.txt"), "base\n").unwrap();
        git(&["add", "base.txt"]);
        git(&["commit", "-q", "-m", "base"]);
        git(&["checkout", "-q", "-b", "side"]);
        std::fs::write(dir.join("side.txt"), "side\n").unwrap();
        git(&["add", "side.txt"]);
        git(&["commit", "-q", "-m", "side work"]);
        git(&["checkout", "-q", "main"]);
        // 可快进时 --no-ff 仍生成合并提交
        execute_op(
            &dir,
            Op::Merge {
                target: "side".into(),
                no_ff: true,
                squash: false,
            },
        )
        .unwrap();
        assert_eq!(git(&["rev-list", "--merges", "--count", "HEAD"]).trim(), "1");
        assert!(dir.join("side.txt").exists());

        git(&["checkout", "-q", "-b", "squash-me"]);
        std::fs::write(dir.join("squash.txt"), "squash\n").unwrap();
        git(&["add", "squash.txt"]);
        git(&["commit", "-q", "-m", "squash work"]);
        git(&["checkout", "-q", "main"]);
        let head_before = git(&["rev-parse", "HEAD"]).trim().to_string();
        execute_op(
            &dir,
            Op::Merge {
                target: "squash-me".into(),
                no_ff: false,
                squash: true,
            },
        )
        .unwrap();
        // 压缩合并不改 HEAD，更改留在暂存区等待提交
        assert_eq!(git(&["rev-parse", "HEAD"]).trim(), head_before);
        assert!(git(&["diff", "--cached", "--name-only"]).contains("squash.txt"));
        assert!(git(&["status", "--porcelain"]).contains("A  squash.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证拉取（rebase）把本地提交重放到远程更新之上
    #[test]
    fn pull_rebase_replays_local_commits_on_remote() {
        let dir = test_repo("pull_rebase");
        let git = |args: &[&str]| repo::git(&dir, args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        std::fs::write(dir.join("shared.txt"), "base\n").unwrap();
        git(&["add", "shared.txt"]);
        git(&["commit", "-q", "-m", "base"]);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let bare = std::env::temp_dir().join(format!("ggs_test_bare_pull_{unique}"));
        std::fs::create_dir_all(&bare).unwrap();
        repo::git(&bare, &["init", "-q", "--bare", "-b", "main"]).unwrap();
        creds::add_remote(&dir, "origin", bare.to_str().unwrap()).unwrap();
        execute_op(
            &dir,
            Op::Push {
                branch: "main".into(),
                has_upstream: false,
                remote: "origin".into(),
                force: false,
            },
        )
        .unwrap();

        // 另一个克隆推送远程提交
        let other = std::env::temp_dir().join(format!("ggs_test_other_pull_{unique}"));
        repo::git_clone(bare.to_str().unwrap(), &other, &[]).unwrap();
        repo::git(&other, &["config", "user.name", "Other"]).unwrap();
        repo::git(&other, &["config", "user.email", "other@example.com"]).unwrap();
        std::fs::write(other.join("remote.txt"), "remote\n").unwrap();
        repo::git(&other, &["add", "remote.txt"]).unwrap();
        repo::git(&other, &["commit", "-q", "-m", "remote work"]).unwrap();
        repo::git(&other, &["push", "-q"]).unwrap();

        // 本地也提交一次后拉取变基，历史保持线性
        std::fs::write(dir.join("local.txt"), "local\n").unwrap();
        git(&["add", "local.txt"]);
        git(&["commit", "-q", "-m", "local work"]);
        execute_op(&dir, Op::Pull { rebase: true }).unwrap();
        assert_eq!(git(&["rev-list", "--merges", "--count", "HEAD"]).trim(), "0");
        let subjects = git(&["log", "--format=%s", "HEAD"]);
        let lines: Vec<&str> = subjects.lines().collect();
        assert_eq!(lines[0], "local work");
        assert_eq!(lines[1], "remote work");
        assert!(dir.join("remote.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&other);
    }

    /// 验证非交互 rebase 把当前分支重放到目标提交之上
    #[test]
    fn rebase_onto_target_replays_current_branch() {
        let dir = test_repo("rebase_onto");
        let git = |args: &[&str]| repo::git(&dir, args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        std::fs::write(dir.join("base.txt"), "base\n").unwrap();
        git(&["add", "base.txt"]);
        git(&["commit", "-q", "-m", "base"]);
        git(&["checkout", "-q", "-b", "side"]);
        std::fs::write(dir.join("side.txt"), "side\n").unwrap();
        git(&["add", "side.txt"]);
        git(&["commit", "-q", "-m", "side work"]);
        git(&["checkout", "-q", "main"]);
        std::fs::write(dir.join("main.txt"), "main\n").unwrap();
        git(&["add", "main.txt"]);
        git(&["commit", "-q", "-m", "main work"]);

        execute_op(&dir, Op::Rebase("side".into())).unwrap();
        let log = git(&["log", "--format=%s", "HEAD"]);
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines, vec!["main work", "side work", "base"]);
        assert!(dir.join("main.txt").exists());
        assert!(dir.join("side.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证文件树遵守忽略规则并联动差异标签与独立查看窗口
    #[test]
    fn file_tree_lists_worktree_and_opens_diff_and_viewer() {
        let dir = test_repo("files_tree");
        let git = |args: &[&str]| repo::git(&dir, args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("README.md"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);

        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target/out.txt"), "ignored\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "note\n").unwrap();
        std::fs::write(dir.join("README.md"), "one\ntwo\n").unwrap();

        let _cfg = TestConfigDirGuard::new("file_tree");
        let ctx = egui::Context::default();
        let mut workspace =
            Workspace::from_shared(0, Vec::new(), true, true, false, None, None);
        workspace.open_repo(&dir, &ctx, false);
        workspace.wait_for_open(&ctx);
        assert!(workspace.session.is_some());

        workspace.file_tree.expand_all();
        let paths: Vec<&str> = workspace
            .file_tree
            .visible_rows()
            .iter()
            .map(|row| row.path.as_str())
            .collect();
        assert!(paths.contains(&"src/main.rs"), "{paths:?}");
        assert!(paths.contains(&"README.md"));
        assert!(paths.contains(&"notes.txt"));
        assert!(paths.contains(&".gitignore"));
        assert!(!paths.iter().any(|p| p.starts_with("target/") || p.starts_with(".git/")));

        // 点击有改动的文件后跳到更改详情并打开对应标签
        workspace.open_worktree_diff("README.md");
        assert!(workspace.show_details);
        assert_eq!(workspace.selected.as_deref(), Some(UNCOMMITTED));
        assert_eq!(workspace.details.as_ref().map(|d| d.hash.as_str()), Some(UNCOMMITTED));
        let active = workspace.selected_file.expect("应选中 README 标签");
        assert_eq!(
            workspace.details.as_ref().unwrap().file_changes[active].new_path,
            "README.md"
        );
        assert!(workspace.tabs.iter().any(|tab| tab.index == active));

        // 文件内容支持同时打开多个标签，切换文件不丢未保存修改，保存后写回磁盘并保留 CRLF 风格
        std::fs::write(dir.join("src/main.rs"), b"fn main() {\r\n}\r\n").unwrap();
        workspace.open_file_viewer("src/main.rs");
        assert_eq!(workspace.file_viewers.len(), 1);
        assert_eq!(workspace.file_viewer_active.as_deref(), Some("src/main.rs"));
        assert!(workspace.file_viewers[0].crlf);
        workspace.file_viewers[0].text.push_str("fn two() {}\n");
        workspace.open_file_viewer("notes.txt");
        assert_eq!(workspace.file_viewers.len(), 2, "打开新文件不应覆盖已打开文件");
        assert_eq!(workspace.file_viewer_active.as_deref(), Some("notes.txt"));
        workspace.open_file_viewer("src/main.rs");
        assert_eq!(workspace.file_viewers.len(), 2, "重复打开只切换已有标签");
        assert_eq!(workspace.file_viewer_active.as_deref(), Some("src/main.rs"));
        assert!(workspace.file_viewers[0].dirty(), "切回后未保存修改应保留");
        workspace.save_file_viewer();
        assert_eq!(
            std::fs::read_to_string(dir.join("src/main.rs")).unwrap().replace("\r\n", "\n"),
            "fn main() {\n}\nfn two() {}\n"
        );
        let raw = std::fs::read(dir.join("src/main.rs")).unwrap();
        assert!(raw.windows(2).any(|w| w == b"\r\n"));
        assert!(!workspace.file_viewers[0].dirty());

        // 批量关闭时未保存修改的缓冲保留不丢失，干净标签可单独关闭
        workspace.file_viewers[0].text.push_str("draft\n");
        workspace.close_other_viewers("notes.txt");
        assert_eq!(workspace.file_viewers.len(), 2, "保留目标标签与未保存缓冲");
        assert_eq!(workspace.file_viewer_active.as_deref(), Some("notes.txt"));
        workspace.request_close_viewer("notes.txt");
        assert_eq!(workspace.file_viewers.len(), 1);
        assert_eq!(workspace.file_viewers[0].path, "src/main.rs");
        assert_eq!(workspace.file_viewer_active.as_deref(), Some("src/main.rs"));
        workspace.close_all_viewers();
        assert_eq!(workspace.file_viewers.len(), 1, "关闭全部时未保存缓冲仍保留");
        workspace.file_viewers[0].text = workspace.file_viewers[0].saved.clone();
        workspace.close_all_viewers();
        assert!(workspace.file_viewers.is_empty());
        assert!(workspace.file_viewer_active.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证缺少文件面板时自动并入仓库组，且文件内容标签在更改组打开与关闭整帧无异常
    #[test]
    fn files_panel_docks_with_saved_layout_and_toggles_in_frames() {
        let dir = test_repo("files_dock");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.txt"), "a\n").unwrap();
        repo::git(&dir, &["add", "."]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "init"]).unwrap();
        std::fs::write(dir.join("src/a.txt"), "a2\n").unwrap();

        let _cfg = TestConfigDirGuard::new("files_dock");
        let mut saved_layout = dock::DockLayout::default_for(Rect::from_min_size(
            Pos2::ZERO,
            Vec2::new(1600.0, 900.0),
        ));
        assert!(saved_layout.detach_panel(dock::PanelId::Files));
        let config = Config {
            show_details: true,
            show_files: true,
            dock_layout: Some(saved_layout),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut app = GitGraphApp::from_config(Some(config));
        app.open_repo_tab(&dir, &ctx, false);
        app.wait_for_openings(&ctx);

        let run_frame = |app: &mut GitGraphApp| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1600.0, 900.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.show_chrome(ui));
            output.textures_delta.clear();
        };
        run_frame(&mut app);
        let workspace = &app.workspaces[app.active];
        let layout = workspace.dock_layout.as_ref().unwrap();
        assert!(layout.contains(dock::PanelId::Files));
        let side = layout
            .group_of(dock::PanelId::Sidebar)
            .expect("仓库面板应在停靠树中");
        assert_eq!(side.tabs, vec![dock::PanelId::Sidebar, dock::PanelId::Files]);

        // 隐藏再显示文件树面板，整帧绘制均正常；帧末 collect_shared 把开关同步到顶层共享偏好
        app.workspaces[app.active].apply_bar_action(BarAction::ToggleFiles, &ctx);
        app.collect_shared(app.active);
        assert!(!app.show_files);
        run_frame(&mut app);
        assert!(!app.workspaces[app.active].show_files);
        app.workspaces[app.active].apply_bar_action(BarAction::ToggleFiles, &ctx);
        app.collect_shared(app.active);
        assert!(app.show_files);
        run_frame(&mut app);
        assert!(app.workspaces[app.active].show_files);

        // 打开多个文件内容标签后与更改标签同组并切为当前标签
        std::fs::write(dir.join("src/b.txt"), "b\n").unwrap();
        app.workspaces[app.active].open_file_viewer("src/a.txt");
        app.workspaces[app.active].open_file_viewer("src/b.txt");
        assert_eq!(app.workspaces[app.active].file_viewers.len(), 2);
        assert!(app.workspaces[app.active].file_viewer_reveal);
        run_frame(&mut app);
        assert!(!app.workspaces[app.active].file_viewer_reveal);
        assert!(!app.workspaces[app.active].file_viewer_scroll);
        assert_eq!(viewer_tab_title("src/a.txt"), "a.txt");
        assert_eq!(viewer_tab_title("Cargo.toml"), "Cargo.toml");
        {
            let workspace = &app.workspaces[app.active];
            let group = workspace
                .dock_layout
                .as_ref()
                .and_then(|layout| layout.group_of(dock::PanelId::FileView))
                .expect("文件内容标签应在停靠树中");
            assert_eq!(group.active, dock::PanelId::FileView);
            assert!(group.tabs.contains(&dock::PanelId::Details));
            assert_eq!(
                group.tabs.iter().position(|t| *t == dock::PanelId::Details).unwrap() + 1,
                group.tabs.iter().position(|t| *t == dock::PanelId::FileView).unwrap()
            );
        }

        // 未保存修改时关闭先弹确认且不丢缓冲；干净时直接关闭并切到相邻标签，全部关闭后整帧回落
        app.workspaces[app.active].file_viewers[1].text.push_str("dirty\n");
        app.workspaces[app.active].request_close_viewer("src/b.txt");
        assert_eq!(app.workspaces[app.active].file_viewers.len(), 2);
        assert!(matches!(
            app.workspaces[app.active].modal,
            Some(Modal::CloseEditor {
                from_viewer: true,
                ..
            })
        ));
        app.workspaces[app.active].remove_viewer("src/b.txt");
        assert_eq!(app.workspaces[app.active].file_viewers.len(), 1);
        assert_eq!(app.workspaces[app.active].file_viewer_active.as_deref(), Some("src/a.txt"));
        app.workspaces[app.active].modal = None;
        app.workspaces[app.active].request_close_viewer("src/a.txt");
        assert!(app.workspaces[app.active].file_viewers.is_empty());
        assert!(app.workspaces[app.active].file_viewer_active.is_none());
        run_frame(&mut app);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 浅色主题切换动作更新色板并持久化到配置文件
    #[test]
    fn light_theme_toggle_updates_palette_and_persists_config() {
        let _guard = TestConfigDirGuard::new("light_theme");
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx, false);
        assert!(!theme::is_light_mode());
        assert_eq!(theme::bg_root(), egui::Color32::from_rgb(0x17, 0x19, 0x1e));

        let mut workspace = Workspace::from_shared(1, Vec::new(), true, true, false, None, None);
        assert!(!workspace.light_theme);
        workspace.apply_bar_action(BarAction::ToggleLightTheme, &ctx);
        assert!(workspace.light_theme);
        assert!(theme::is_light_mode());
        assert_eq!(theme::bg_root(), egui::Color32::from_rgb(0xff, 0xff, 0xff));
        assert_eq!(theme::fg_primary(), egui::Color32::from_rgb(0x1f, 0x23, 0x28));
        assert_eq!(
            ctx.style_of(egui::Theme::Light).visuals.panel_fill,
            egui::Color32::from_rgb(0xf6, 0xf8, 0xfa)
        );

        let saved = std::fs::read_to_string(config_path().unwrap()).unwrap();
        let parsed: Config = serde_json::from_str(&saved).unwrap();
        assert!(parsed.light_theme);
        let app = GitGraphApp::from_config(Some(parsed));
        assert!(app.light_theme);
        assert!(app.workspaces[0].light_theme);

        theme::apply_theme(&ctx, false);
        assert!(!theme::is_light_mode());
    }

    /// 命令历史面板开关持久化并在停靠树中激活对应标签
    #[test]
    fn cmd_log_toggle_persists_and_activates_dock_panel() {
        let _guard = TestConfigDirGuard::new("cmd_log_toggle");
        let ctx = egui::Context::default();
        let mut workspace = Workspace::from_shared(7, Vec::new(), true, true, false, None, None);
        assert!(!workspace.show_cmd_log);
        workspace.apply_bar_action(BarAction::ToggleCmdLog, &ctx);
        assert!(workspace.show_cmd_log);
        assert!(workspace.cmd_log_reveal);
        workspace.save_config();

        let saved: Config = serde_json::from_str(
            &std::fs::read_to_string(config_path().unwrap()).unwrap(),
        )
        .unwrap();
        assert!(saved.show_cmd_log);

        let mut layout = dock::DockLayout::default_for(Rect::from_min_size(
            Pos2::ZERO,
            Vec2::new(1600.0, 900.0),
        ));
        assert!(layout.ensure_docked_below(dock::PanelId::CmdLog, dock::PanelId::Graph));
        layout.activate_view(dock::PanelId::CmdLog);
        assert_eq!(layout.group_of(dock::PanelId::CmdLog).unwrap().active, dock::PanelId::CmdLog);

        workspace.apply_bar_action(BarAction::ToggleCmdLog, &ctx);
        assert!(!workspace.show_cmd_log);
    }

    /// 验证分支管理窗口的远程筛选与本地分支快照加载
    #[test]
    fn branch_mgr_remote_filter_and_tracks_load() {
        let remotes = vec!["origin".to_string(), "web".to_string()];
        let rows = vec![
            ("origin/main".to_string(), "a".to_string()),
            ("origin/sub/topic".to_string(), "b".to_string()),
            ("web/main".to_string(), "c".to_string()),
        ];
        assert_eq!(filter_remote_branches_by_remote(&rows, &remotes, "").len(), 3);
        let origin_rows = filter_remote_branches_by_remote(&rows, &remotes, "origin");
        assert_eq!(origin_rows.len(), 2);
        assert!(origin_rows.iter().all(|(n, _)| n.starts_with("origin/")));
        let web_rows = filter_remote_branches_by_remote(&rows, &remotes, "web");
        assert_eq!(web_rows.len(), 1);
        assert_eq!(web_rows[0].0, "web/main");

        let dir = test_repo("branch_mgr_tracks");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        repo::git(&dir, &["checkout", "-q", "-b", "web"]).unwrap();
        let session = RepoSession::open(&dir).unwrap();
        let mut workspace = Workspace::from_shared(1, Vec::new(), true, true, false, None, None);
        workspace.session = Some(session);
        workspace.open_branch_manager();
        let tracks = workspace.branch_mgr.as_ref().map(|m| m.tracks.clone()).unwrap_or_default();
        assert!(tracks.iter().any(|t| t.name == "web" && t.is_head));
        assert!(tracks.iter().all(|t| !t.name.starts_with("heads/")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证远程分支检出按本地同名分支存在与否区分切换、新建与已在当前分支
    #[test]
    fn remote_checkout_target_distinguishes_switch_and_create() {
        let remotes = vec!["origin".to_string(), "web".to_string()];
        let locals = vec!["main".to_string(), "feature/x".to_string()];
        assert_eq!(
            remote_checkout_target("origin/main", &remotes, &locals, Some("web")),
            RemoteCheckoutTarget::SwitchLocal("main".to_string())
        );
        assert_eq!(
            remote_checkout_target("origin/main", &remotes, &locals, Some("main")),
            RemoteCheckoutTarget::AlreadyCurrent("main".to_string())
        );
        assert_eq!(
            remote_checkout_target("origin/feature/y", &remotes, &locals, Some("main")),
            RemoteCheckoutTarget::CreateAndTrack {
                remote_branch: "origin/feature/y".to_string(),
                local: "feature/y".to_string(),
            }
        );
        assert_eq!(
            remote_checkout_target("origin/feature/x", &remotes, &locals, Some("main")),
            RemoteCheckoutTarget::SwitchLocal("feature/x".to_string())
        );
    }

    /// 验证显式推送参数组装与上游目标分支解析
    #[test]
    fn push_target_spec_and_args_are_explicit() {
        assert_eq!(
            explicit_push_args("origin", "web:refs/heads/web", true, false),
            vec!["push", "-u", "origin", "web:refs/heads/web"]
        );
        assert_eq!(
            explicit_push_args("origin", "main:refs/heads/main", false, true),
            vec!["push", "--force-with-lease", "origin", "main:refs/heads/main"]
        );
        let dir = test_repo("push_target_spec");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        let bare = dir.join("bare_remote");
        repo::git(&dir, &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()]).unwrap();
        creds::add_remote(&dir, "origin", bare.to_str().unwrap()).unwrap();
        creds::set_branch_upstream(&dir, "main", "origin", "custom-release").unwrap();
        let (remote, refspec, set_up) = push_target_spec(&dir, "main", true, "other").unwrap();
        assert_eq!((remote.as_str(), refspec.as_str(), set_up), ("origin", "main:refs/heads/custom-release", false));
        let (remote2, refspec2, set_up2) = push_target_spec(&dir, "main", false, "origin").unwrap();
        assert_eq!((remote2.as_str(), refspec2.as_str(), set_up2), ("origin", "main:refs/heads/main", true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证配置 push.default=matching 时推送当前分支也不会改动远程 main
    #[test]
    fn push_op_only_updates_target_branch_even_with_matching_default() {
        let dir = test_repo("push_isolate");
        std::fs::write(dir.join("base.txt"), "base\n").unwrap();
        repo::git(&dir, &["add", "base.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        let bare = dir.join("bare.git");
        repo::git(&dir, &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()]).unwrap();
        creds::add_remote(&dir, "origin", bare.to_str().unwrap()).unwrap();
        execute_op(&dir, Op::Push {
            branch: "main".into(), has_upstream: false, remote: "origin".into(), force: false,
        })
        .unwrap();
        let base_sha = repo::git(&dir, &["rev-parse", "main"]).unwrap().trim().to_string();
        std::fs::write(dir.join("main_only.txt"), "local\n").unwrap();
        repo::git(&dir, &["add", "main_only.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "local main extra"]).unwrap();
        repo::git(&dir, &["checkout", "-q", "-b", "work"]).unwrap();
        std::fs::write(dir.join("work.txt"), "work\n").unwrap();
        repo::git(&dir, &["add", "work.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "work commit"]).unwrap();
        repo::git(&dir, &["config", "push.default", "matching"]).unwrap();
        execute_op(&dir, Op::Push {
            branch: "work".into(), has_upstream: false, remote: "origin".into(), force: false,
        })
        .unwrap();
        let bare_work = repo::git(&dir, &["ls-remote", "--heads", bare.to_str().unwrap(), "work"]).unwrap();
        let bare_main = repo::git(&dir, &["ls-remote", "--heads", bare.to_str().unwrap(), "main"]).unwrap();
        let work_sha = repo::git(&dir, &["rev-parse", "work"]).unwrap().trim().to_string();
        assert!(bare_work.starts_with(&work_sha), "远程 work 应为本地 work 提交：{bare_work}");
        assert!(bare_main.starts_with(&base_sha), "远程 main 不应被 matching 顺带推送：{bare_main}");
        assert_eq!(creds::get_identity(&dir, "branch.work.merge"), "refs/heads/work");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证只获取指定远程时不抓取其他远程的新分支，获取全部时才补齐
    #[test]
    fn fetch_remote_op_fetches_only_selected_remote() {
        let dir = test_repo("fetch_one_remote");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        let bare_a = dir.join("bare_a.git");
        let bare_b = dir.join("bare_b.git");
        for bare in [&bare_a, &bare_b] {
            repo::git(&dir, &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()]).unwrap();
            repo::git(&dir, &["push", "-q", bare.to_str().unwrap(), "main"]).unwrap();
        }
        repo::git(&bare_b, &["branch", "extra", "main"]).unwrap();
        creds::add_remote(&dir, "alpha", bare_a.to_str().unwrap()).unwrap();
        creds::add_remote(&dir, "beta", bare_b.to_str().unwrap()).unwrap();
        execute_op(&dir, Op::FetchRemote("alpha".into())).unwrap();
        assert!(repo::git(&dir, &["rev-parse", "--verify", "refs/remotes/alpha/main"]).is_ok());
        assert!(repo::git(&dir, &["rev-parse", "--verify", "refs/remotes/beta/extra"]).is_err());
        let roundtrip = RetryableOp::from_op(&Op::FetchRemote("alpha".into())).unwrap().to_op();
        assert!(matches!(roundtrip, Op::FetchRemote(name) if name == "alpha"));
        execute_op(&dir, Op::Fetch).unwrap();
        assert!(repo::git(&dir, &["rev-parse", "--verify", "refs/remotes/beta/extra"]).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证拉取无共同祖先的远程分支被拦截且当前分支与上游配置不变
    #[test]
    fn pull_from_blocks_unrelated_root_and_preserves_branch() {
        let dir = test_repo("pull_unrelated_guard");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        let bare = dir.join("bare.git");
        repo::git(&dir, &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()]).unwrap();
        creds::add_remote(&dir, "origin", bare.to_str().unwrap()).unwrap();
        execute_op(&dir, Op::Push {
            branch: "main".into(), has_upstream: false, remote: "origin".into(), force: false,
        })
        .unwrap();
        repo::git(&dir, &["fetch", "-q", "origin"]).unwrap();
        let tree = repo::git(&dir, &["rev-parse", "HEAD^{tree}"]).unwrap();
        let orphan_sha = repo::git(&dir, &["commit-tree", tree.trim(), "-m", "independent root"]).unwrap();
        let orphan_sha = orphan_sha.trim().to_string();
        repo::git(&dir, &["update-ref", "refs/remotes/origin/unrelated", &orphan_sha]).unwrap();
        let head_before = repo::git(&dir, &["rev-parse", "HEAD"]).unwrap();
        let err = execute_op(&dir, Op::PullFrom {
            remote: "origin".into(), branch: "unrelated".into(), rebase: false,
        })
        .unwrap_err();
        assert!(err.contains("没有共同祖先"), "{err}");
        assert_eq!(repo::git(&dir, &["rev-parse", "HEAD"]).unwrap(), head_before);
        assert_eq!(creds::get_identity(&dir, "branch.main.merge"), "refs/heads/main");
        assert!(pull_from_unrelated_block(&dir, "origin", "main").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证仅本次拉取参数组装与上游拉取参数组装互不混淆
    #[test]
    fn pull_command_args_covers_upstream_and_once_modes() {
        assert_eq!(pull_command_args("", "", false), vec!["pull"]);
        assert_eq!(pull_command_args("", "", true), vec!["pull", "--rebase"]);
        assert_eq!(
            pull_command_args("upstream", "topic/x", true),
            vec!["pull", "--rebase", "upstream", "topic/x"]
        );
    }

    /// 验证无上游仓库可通过指定远程分支拉取到新提交且不写入跟踪配置
    #[test]
    fn pull_from_once_fetches_branch_without_writing_upstream() {
        let dir = test_repo("pull_from_once");
        std::fs::write(dir.join("a.txt"), "base\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        let bare = dir.with_extension("git");
        std::fs::create_dir_all(&bare).unwrap();
        repo::git(&bare, &["init", "-q", "--bare", "-b", "main"]).unwrap();
        let bare_str = bare.to_str().unwrap().to_string();
        repo::git(&dir, &["remote", "add", "origin", &bare_str]).unwrap();
        repo::git(&dir, &["push", "-u", "origin", "main"]).unwrap();

        let other = test_repo("pull_from_clone");
        repo::git(&other, &["remote", "add", "origin", &bare_str]).unwrap();
        repo::git(&other, &["fetch", "-q", "origin"]).unwrap();
        repo::git(&other, &["reset", "-q", "--hard", "origin/main"]).unwrap();
        std::fs::write(other.join("b.txt"), "new\n").unwrap();
        repo::git(&other, &["add", "b.txt"]).unwrap();
        repo::git(&other, &["commit", "-q", "-m", "add b"]).unwrap();
        repo::git(&other, &["push", "-q", "origin", "main"]).unwrap();

        repo::git(&dir, &["branch", "--unset-upstream"]).unwrap();
        let msg = execute_op(
            &dir,
            Op::PullFrom { remote: "origin".into(), branch: "main".into(), rebase: false },
        )
        .unwrap();
        assert!(msg.contains("origin/main"), "{msg}");
        assert!(dir.join("b.txt").exists());
        assert!(repo::git(&dir, &["config", "branch.main.remote"]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other);
        let _ = std::fs::remove_dir_all(&bare);
    }

    /// 验证可重试操作快照在还原后保留全部参数
    #[test]
    fn retryable_op_roundtrip_preserves_fields() {
        let source = Op::Push { branch: "main".into(), has_upstream: false, remote: "upstream".into(), force: true };
        let snap = RetryableOp::from_op(&source).expect("推送应支持重试");
        match snap.to_op() {
            Op::Push { branch, has_upstream, remote, force } => {
                assert_eq!(branch, "main");
                assert!(!has_upstream);
                assert_eq!(remote, "upstream");
                assert!(force);
            }
            _ => panic!("还原后应仍为推送操作"),
        }
        assert!(RetryableOp::from_op(&Op::CheckoutBranch("x".into())).is_none());
    }

    /// 验证身份、网络与 SSH 认证失败跳到对应设置页且不自动发起网络重试
    #[test]
    fn job_failure_routes_identity_network_and_ssh_to_settings() {
        let dir = test_repo("recovery_settings_route");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        let session = RepoSession::open(&dir).unwrap();
        let mut workspace = Workspace::from_shared(1, Vec::new(), true, true, false, None, None);
        workspace.session = Some(session);

        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Err("Author identity unknown\n*** Please tell me who you are.".to_string())).unwrap();
        workspace.busy = Some(Job {
            label: "提交".to_string(),
            rx,
            select_head: false,
            clear_message: true,
            open_path: None,
            retry_op: Some(RetryableOp::Commit { message: "feat: x".into(), amend: false }),
        });
        workspace.poll_job(&egui::Context::default());
        assert_eq!(workspace.cred_ui.as_ref().map(|s| s.section), Some(CredSection::Identity));
        assert!(workspace.cred_recovery.as_ref().map(|r| r.kind) == Some(recovery::SettingsRecoveryKind::Identity));
        assert!(workspace.busy.is_none(), "弹出身份页后不应自动执行提交");
        assert_eq!(repo::git(&dir, &["rev-list", "--count", "HEAD"]).unwrap().trim(), "1");

        workspace.handle_job_failure(
            "拉取",
            "fatal: Recv failure: Connection was reset",
            Some(RetryableOp::Pull { rebase: false }),
        );
        assert_eq!(workspace.cred_ui.as_ref().map(|s| s.section), Some(CredSection::Proxy));
        assert!(workspace.busy.is_none());

        repo::git(&dir, &["remote", "add", "origin", "ssh://git@ssh.example.com:2222/team/repo.git"]).unwrap();
        workspace.handle_job_failure(
            "推送",
            "git@ssh.example.com: Permission denied (publickey).",
            Some(RetryableOp::Push {
                branch: "main".into(), has_upstream: false, remote: "origin".into(), force: false,
            }),
        );
        let state = workspace.cred_ui.as_ref().unwrap();
        assert_eq!(state.section, CredSection::Ssh);
        assert_eq!(state.host, "ssh.example.com");
        assert!(workspace.busy.is_none());
        assert_eq!(workspace.session.as_ref().and_then(|s| s.branch_head.as_deref()), Some("main"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证拉取缺上游的后台失败会弹出上游处理窗且仅保存绑定不启动网络任务
    #[test]
    fn poll_job_upstream_failure_opens_prompt_and_saves_binding() {
        let dir = test_repo("pull_no_upstream_ui");
        std::fs::write(dir.join("a.txt"), "base\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        let bare = dir.with_extension("git");
        std::fs::create_dir_all(&bare).unwrap();
        repo::git(&bare, &["init", "-q", "--bare", "-b", "main"]).unwrap();
        repo::git(&dir, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        repo::git(&dir, &["push", "-q", "origin", "main"]).unwrap();

        let session = RepoSession::open(&dir).unwrap();
        assert!(session.upstream.is_none());
        let mut workspace = Workspace::from_shared(1, Vec::new(), true, true, false, None, None);
        workspace.session = Some(session);
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Err(
            "There is no tracking information for the current branch.\n\
             \x20   git branch --set-upstream-to=origin/main main".to_string(),
        ))
        .unwrap();
        workspace.busy = Some(Job {
            label: "拉取".to_string(),
            rx,
            select_head: false,
            clear_message: false,
            open_path: None,
            retry_op: Some(RetryableOp::Pull { rebase: true }),
        });
        let ctx = egui::Context::default();
        workspace.poll_job(&ctx);

        let prompt = workspace.upstream_pull.take().expect("应弹出上游处理窗口");
        assert_eq!(prompt.branch, "main");
        assert_eq!(prompt.selected_remote, "origin");
        assert!(prompt.rebase);
        workspace.apply_upstream_prompt_action(
            prompt,
            UpstreamPromptAction::SaveBindingOnly,
            &ctx,
        );
        assert!(workspace.busy.is_none(), "仅保存绑定不应启动拉取任务");
        assert!(workspace.upstream_pull.is_none());
        assert_eq!(workspace.session.as_ref().and_then(|s| s.upstream.as_deref()), Some("origin/main"));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
    }

    /// 无上游且存在多个远程时推送先弹目标确认，确认后绑定指定远程与目标分支
    #[test]
    fn push_without_upstream_and_multiple_remotes_confirms_target() {
        let dir = test_repo("push_target_prompt");
        std::fs::write(dir.join("a.txt"), "base\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        let first = dir.with_extension("first.git");
        let second = dir.with_extension("second.git");
        for bare in [&first, &second] {
            std::fs::create_dir_all(bare).unwrap();
            repo::git(bare, &["init", "-q", "--bare", "-b", "main"]).unwrap();
        }
        repo::git(&dir, &["remote", "add", "origin", first.to_str().unwrap()]).unwrap();
        repo::git(&dir, &["remote", "add", "backup", second.to_str().unwrap()]).unwrap();

        let session = RepoSession::open(&dir).unwrap();
        assert!(session.upstream.is_none());
        assert_eq!(session.remotes.len(), 2);
        let mut workspace = Workspace::from_shared(1, Vec::new(), true, true, false, None, None);
        workspace.session = Some(session);
        let ctx = egui::Context::default();
        workspace.apply_bar_action(BarAction::Push, &ctx);
        let mut prompt = workspace.push_target.take().expect("多远程推送应先弹出目标确认");
        assert_eq!(prompt.branch, "main");
        assert_eq!(prompt.selected_remote, "origin");
        assert_eq!(prompt.target_branch, "main");

        prompt.selected_remote = "backup".to_string();
        prompt.target_branch = "release".to_string();
        workspace.apply_push_target_prompt(prompt, &ctx);
        assert!(workspace.push_target.is_none());
        assert_eq!(creds::get_identity(&dir, "branch.main.remote"), "backup");
        assert_eq!(creds::get_identity(&dir, "branch.main.merge"), "refs/heads/release");
        for _ in 0..600 {
            if workspace.busy.is_none() {
                break;
            }
            workspace.poll_job(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(workspace.busy.is_none(), "推送任务应在超时前完成");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
    }

    /// 拉取因分叉失败时弹出合并或变基重试窗口并带上当前分支与上游
    #[test]
    fn pull_diverged_failure_opens_retry_prompt() {
        let dir = test_repo("pull_diverged_prompt");
        std::fs::write(dir.join("a.txt"), "base\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        let bare = dir.with_extension("git");
        std::fs::create_dir_all(&bare).unwrap();
        repo::git(&bare, &["init", "-q", "--bare", "-b", "main"]).unwrap();
        repo::git(&dir, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        repo::git(&dir, &["push", "-q", "-u", "origin", "main"]).unwrap();

        let session = RepoSession::open(&dir).unwrap();
        assert_eq!(session.upstream.as_deref(), Some("origin/main"));
        let mut workspace = Workspace::from_shared(1, Vec::new(), true, true, false, None, None);
        workspace.session = Some(session);
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Err("fatal: Not possible to fast-forward, aborting.".to_string())).unwrap();
        workspace.busy = Some(Job {
            label: "拉取".to_string(),
            rx,
            select_head: false,
            clear_message: false,
            open_path: None,
            retry_op: Some(RetryableOp::Pull { rebase: false }),
        });
        let ctx = egui::Context::default();
        workspace.poll_job(&ctx);
        let prompt = workspace.pull_diverged.take().expect("分叉失败应弹出重试窗口");
        assert_eq!(prompt.branch, "main");
        assert_eq!(prompt.upstream, "origin/main");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
    }

    /// 其它分支提交比 main 更新时，检出完成后选中 HEAD 而非列表第 0 行
    #[test]
    fn poll_job_checkout_selects_head_not_first_row() {
        let _guard = TestConfigDirGuard::new("checkout_select_head");
        let dir = test_repo("checkout_head");
        std::fs::write(dir.join("a.txt"), "base\n").unwrap();
        repo::git(&dir, &["add", "a.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
        repo::git(&dir, &["checkout", "-q", "-b", "cad"]).unwrap();
        std::fs::write(dir.join("cad.txt"), "cad\n").unwrap();
        repo::git(&dir, &["add", "cad.txt"]).unwrap();
        repo::git(&dir, &["commit", "-q", "-m", "cad work newer"]).unwrap();
        repo::git(&dir, &["checkout", "-q", "main"]).unwrap();

        let session = RepoSession::open(&dir).unwrap();
        let head = session.head_commit.clone().unwrap();
        assert_ne!(session.commits[0].hash, head, "首行应为更新的 cad 提交");

        let mut workspace = Workspace::from_shared(1, Vec::new(), true, true, false, None, None);
        workspace.session = Some(session);
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Ok("已切换到分支 main".to_owned())).unwrap();
        workspace.busy = Some(Job {
            label: "检出分支".to_owned(),
            rx,
            select_head: true,
            clear_message: false,
            open_path: None,
            retry_op: None,
        });
        workspace.poll_job(&egui::Context::default());

        assert_eq!(workspace.selected.as_deref(), Some(head.as_str()));
        let expected_row = workspace.row_of(&head).unwrap();
        assert_ne!(expected_row, 0);
        assert_eq!(workspace.scroll_to_row, Some(expected_row));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证 ≡ 菜单显式设置浅色后不会被顶层共享状态二次注入覆盖回深色
    #[test]
    fn menu_set_light_theme_survives_chrome_inject_sync() {
        let _guard = TestConfigDirGuard::new("menu_theme_sync");
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx, false);
        let mut app = GitGraphApp::from_config(None);
        app.workspaces[0].apply_bar_action(BarAction::SetLightTheme(true), &ctx);
        assert!(app.workspaces[0].light_theme);
        app.collect_shared(app.active);
        assert!(app.light_theme);
        assert!(theme::is_light_mode());

        for _ in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.show_chrome(ui));
            output.textures_delta.clear();
        }
        assert!(app.light_theme);
        assert!(theme::is_light_mode());
        theme::apply_theme(&ctx, false);
    }

    /// 各仓库的 SSH 密钥独立保存，载入与共享偏好同步不会互相覆盖
    #[test]
    fn repo_ssh_key_is_scoped_per_repository_and_persisted() {
        let _guard = TestConfigDirGuard::new("repo_ssh_key_scope");
        let dir_a = test_repo("ssh_key_a");
        let dir_b = test_repo("ssh_key_b");
        let root_a = repo::discover_root(&dir_a).unwrap();
        let root_b = repo::discover_root(&dir_b).unwrap();

        let mut ws_a = Workspace::from_shared(1, Vec::new(), true, true, false, None, None);
        let mut ws_b = Workspace::from_shared(2, Vec::new(), true, true, false, None, None);
        ws_a.session = Some(RepoSession::open(&dir_a).unwrap());
        ws_b.session = Some(RepoSession::open(&dir_b).unwrap());
        ws_a.load_repo_ssh_key(&root_a);
        ws_b.load_repo_ssh_key(&root_b);
        assert!(ws_a.ssh_key.is_none());

        let key_a = dir_a.join("key_a").to_string_lossy().to_string();
        ws_a.set_repo_ssh_key(Some(key_a.clone()));
        assert_eq!(ws_a.ssh_key.as_deref(), Some(key_a.as_str()));
        assert!(ws_b.ssh_key.is_none());

        ws_b.repo_ssh_keys = ws_a.repo_ssh_keys.clone();
        ws_b.load_repo_ssh_key(&root_b);
        assert!(ws_b.ssh_key.is_none());
        ws_a.load_repo_ssh_key(&root_a);
        assert_eq!(ws_a.ssh_key.as_deref(), Some(key_a.as_str()));

        ws_a.set_repo_ssh_key(None);
        assert!(ws_a.ssh_key.is_none());
        let saved: Config = serde_json::from_str(
            &std::fs::read_to_string(config_path().unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            saved.repo_ssh_keys.get(&repo_config_key(&root_a)).map(String::as_str),
            Some("")
        );
        assert!(!saved.repo_ssh_keys.contains_key(&repo_config_key(&root_b)));
        assert!(saved.ssh_key.is_none());
    }

    /// 宽窗口下搜索框按窗口中心居中且不超过最大宽度
    #[test]
    fn toolbar_search_rect_centers_in_window() {
        let row = Rect::from_min_size(Pos2::new(10.0, 0.0), Vec2::new(1180.0, 32.0));
        let rect = toolbar_search_rect(row, 360.0, 900.0).unwrap();
        assert!((rect.center().x - row.center().x).abs() < 0.01);
        assert!(rect.left() > 360.0 && rect.right() < 900.0);
        assert!(rect.width() <= 420.0);
    }

    /// 窄窗口下搜索框收缩并夹在左右按钮组之间，空间不足时隐藏
    #[test]
    fn toolbar_search_rect_clamps_between_groups() {
        let row = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(900.0, 32.0));
        let rect = toolbar_search_rect(row, 420.0, 760.0).unwrap();
        assert!(rect.width() <= 760.0 - 420.0 - 24.0 + 0.01);
        assert!(rect.left() >= 420.0 + 12.0 - 0.01);
        assert!(rect.right() <= 760.0 - 12.0 + 0.01);
        assert!(toolbar_search_rect(row, 420.0, 520.0).is_none());
    }
}
