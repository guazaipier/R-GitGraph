//! 仓库会话：所有读取都通过 `git` 管道命令完成（log、for-each-ref、status、diff-tree、diff），
//! 写入与网络操作同样调用 `git` 命令
//!
//! 提交图数据模型与 VS Code Git Graph 扩展的引擎一致：提交携带父提交及挂载的本地分支、标签与远程分支，
//! stash 以合成行插在基提交正上方，HEAD 上方另有合成行 `*` 表示“未提交的更改”

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const UNCOMMITTED: &str = "*";
pub const PAGE_SIZE: u32 = 300;
/// Git 空树哈希，根提交没有父提交时以它为比较基准
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// 两提交比较视图使用的合成提交哈希前缀
pub const COMPARE_PREFIX: &str = "cmp:";

/// 生成两提交比较视图的合成哈希 `cmp:<base>..<target>`
///
/// # 参数
/// - `base`：基准提交的完整哈希
/// - `target`：目标提交的完整哈希
///
/// # 返回值
/// 合成哈希
pub fn compare_key(base: &str, target: &str) -> String {
    format!("{COMPARE_PREFIX}{base}..{target}")
}

/// 把 `cmp:<base>..<target>` 拆回两端提交
///
/// # 参数
/// - `hash`：视图键
///
/// # 返回值
/// 是合法比较键时返回 (基准哈希, 目标哈希)，否则返回 None
pub fn compare_parts(hash: &str) -> Option<(&str, &str)> {
    let rest = hash.strip_prefix(COMPARE_PREFIX)?;
    let (base, target) = rest.split_once("..")?;
    if base.is_empty() || target.is_empty() {
        None
    } else {
        Some((base, target))
    }
}

/* ---------- 数据模型 ---------- */

#[derive(Clone, Debug)]
pub struct GitCommit {
    pub hash: String,
    pub parents: Vec<String>,
    pub author: String,
    #[allow(dead_code)]
    pub email: String,
    /// 提交时间戳，单位为秒
    pub date: i64,
    pub message: String,
    pub heads: Vec<String>,
    pub tags: Vec<String>,
    pub remotes: Vec<RemoteRef>,
    pub stash: Option<CommitStash>,
}

#[derive(Clone, Debug)]
pub struct RemoteRef {
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct CommitStash {
    pub selector: String,
    #[allow(dead_code)]
    pub base_hash: String,
}

#[derive(Clone, Debug)]
pub struct GitStash {
    pub hash: String,
    pub base_hash: String,
    pub selector: String,
    pub author: String,
    pub email: String,
    pub date: i64,
    pub message: String,
}

/// 工作区中的一个路径，已暂存与未暂存的改动分开记录
#[derive(Clone, Debug)]
pub struct ScmChange {
    pub path: String,
    pub old_path: Option<String>,
    pub staged: Option<&'static str>,
    pub unstaged: Option<&'static str>,
    pub untracked: bool,
    pub conflicted: bool,
}

/// 两个版本之间变更的一个文件
#[derive(Clone, Debug)]
pub struct FileChange {
    pub old_path: String,
    pub new_path: String,
    /// A 新增、M 修改、D 删除、R 重命名、U 未跟踪、! 冲突
    pub kind: char,
    pub additions: Option<u32>,
    pub deletions: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct CommitDetails {
    pub hash: String,
    pub parents: Vec<String>,
    pub author: String,
    pub author_email: String,
    pub author_date: i64,
    pub committer: String,
    pub committer_email: String,
    pub committer_date: i64,
    pub body: String,
    pub file_changes: Vec<FileChange>,
}

/* ---------- 仓库会话 ---------- */

pub struct RepoSession {
    pub root: PathBuf,
    pub commits: Vec<GitCommit>,
    /// HEAD 指向的提交哈希，未出生分支时为 None
    pub head_commit: Option<String>,
    pub branches: Vec<String>,
    /// (分支名, 分支顶端提交哈希)
    pub branch_refs: Vec<(String, String)>,
    pub branch_head: Option<String>,
    pub upstream: Option<String>,
    /// 当前分支相对上游领先的提交数，未设置上游或上游引用失效时为 0
    pub ahead: usize,
    /// 当前分支相对上游落后的提交数，未设置上游或上游引用失效时为 0
    pub behind: usize,
    pub tags: Vec<String>,
    /// (标签名, 解引用后的提交哈希)
    pub tag_refs: Vec<(String, String)>,
    /// 远程跟踪分支：(短名如 origin/main, 提交哈希)
    pub remote_branches: Vec<(String, String)>,
    pub remotes: Vec<String>,
    pub stashes: Vec<GitStash>,
    pub more_commits: bool,
    pub layout: crate::graph_layout::GraphLayout,
    pub status: Vec<ScmChange>,
    pub page_size: u32,
    pub show_remote_branches: bool,
    pub show_tags: bool,
    pub first_parent_only: bool,
    /// 仓库 git 目录的绝对路径（.git 或工作树的 git 目录）
    pub git_dir: PathBuf,
    /// 工作区因冲突暂停时正在进行的分步操作
    /// 取值为 rebase、merge、cherry-pick 或 revert
    pub operation: Option<&'static str>,
}

const LOG_FORMAT: &str = "%H%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%ct%x1f%s";

impl RepoSession {
    /// 打开仓库：定位工作区根目录与 git 目录并完成首次加载
    ///
    /// # 参数
    /// - `path`：仓库目录或其任意子目录
    ///
    /// # 返回值
    /// 已加载的仓库会话，失败返回中文错误
    #[cfg(test)]
    pub fn open(path: &Path) -> Result<RepoSession, String> {
        let (root, git_dir) = resolve_repo_dirs(path)?;
        Self::open_root(root, git_dir)
    }

    /// 用已解析的仓库根目录与 git 目录创建会话，省去重复的目录探测
    ///
    /// # 参数
    /// - `root`：已解析的仓库工作区根目录
    /// - `git_dir`：已解析的 git 目录绝对路径
    ///
    /// # 返回值
    /// 已完成首次加载的仓库会话，失败返回中文错误
    pub fn open_root(root: PathBuf, git_dir: PathBuf) -> Result<RepoSession, String> {
        let mut session = RepoSession {
            root,
            commits: Vec::new(),
            head_commit: None,
            branches: Vec::new(),
            branch_refs: Vec::new(),
            branch_head: None,
            upstream: None,
            ahead: 0,
            behind: 0,
            tags: Vec::new(),
            tag_refs: Vec::new(),
            remote_branches: Vec::new(),
            remotes: Vec::new(),
            stashes: Vec::new(),
            more_commits: false,
            layout: crate::graph_layout::GraphLayout::default(),
            status: Vec::new(),
            page_size: PAGE_SIZE,
            show_remote_branches: true,
            show_tags: true,
            first_parent_only: false,
            git_dir,
            operation: None,
        };
        session.reload()?;
        Ok(session)
    }

    /// 检测工作区是否因合并、rebase、cherry-pick 或 revert 的冲突而暂停
    ///
    /// # 返回值
    /// 对应的操作名，没有进行中的操作时返回 None
    fn detect_operation(&self) -> Option<&'static str> {
        let gd = &self.git_dir;
        if gd.join("rebase-merge").exists() || gd.join("rebase-apply").exists() {
            Some("rebase")
        } else if gd.join("MERGE_HEAD").exists() {
            Some("merge")
        } else if gd.join("CHERRY_PICK_HEAD").exists() {
            Some("cherry-pick")
        } else if gd.join("REVERT_HEAD").exists() {
            Some("revert")
        } else {
            None
        }
    }

    /// 取仓库目录名作为显示名称
    ///
    /// # 返回值
    /// 目录名，取不到时返回完整路径
    pub fn name(&self) -> String {
        self.root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| self.root.display().to_string())
    }

    /// 重新读取引用、工作区状态、stash 与提交分页，并重建泳道布局
    ///
    /// # 返回值
    /// 成功返回 Ok，读取提交失败返回错误
    pub fn reload(&mut self) -> Result<(), String> {
        // 各查询互不依赖且只读，并行发起可把多次进程启动开销重叠起来
        let (status, refs, configured_out, stashes, head_out, upstream_out, divergence) =
            std::thread::scope(|s| {
                let status = s.spawn(|| self.read_status());
                let refs = s.spawn(|| self.read_refs());
                let remotes = s.spawn(|| git(&self.root, &["remote"]));
                let stashes = s.spawn(|| self.read_stashes());
                let divergence = s.spawn(|| self.read_divergence());
                let head = s.spawn(|| {
                    git(&self.root, &["rev-parse", "--verify", "--quiet", "HEAD"])
                });
                let upstream = s.spawn(|| {
                    git(
                        &self.root,
                        &[
                            "rev-parse",
                            "--abbrev-ref",
                            "--symbolic-full-name",
                            "@{upstream}",
                        ],
                    )
                });
                (
                    status.join().ok().and_then(|r| r.ok()).unwrap_or_default(),
                    refs.join().ok().and_then(|r| r.ok()).unwrap_or_default(),
                    remotes.join().ok().and_then(|r| r.ok()).unwrap_or_default(),
                    stashes.join().ok().and_then(|r| r.ok()).unwrap_or_default(),
                    head.join().ok().and_then(|r| r.ok()),
                    upstream.join().ok().and_then(|r| r.ok()),
                    divergence.join().unwrap_or((0, 0)),
                )
            });
        self.status = status;
        self.operation = self.detect_operation();

        self.branch_refs = refs.branches.clone();
        self.branches = refs.branches.iter().map(|(name, _)| name.clone()).collect();
        self.branch_head = refs.head.clone();
        self.tag_refs = refs.tags.clone();
        self.tags = refs.tags.iter().map(|(name, _)| name.clone()).collect();
        self.remote_branches = refs.remotes.clone();
        // 以 git remote 的已配置列表为准，而不只看已有远程跟踪分支的远程
        let mut remotes: Vec<String> = configured_out
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
        for name in &refs.remote_names {
            if !remotes.contains(name) {
                remotes.push(name.clone());
            }
        }
        self.remotes = remotes;
        self.stashes = stashes;
        self.head_commit = head_out
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.upstream = upstream_out
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        (self.behind, self.ahead) = divergence;

        self.commits = self.read_commits(&refs)?;
        self.rebuild_layout();
        Ok(())
    }

    /// 统计当前分支相对上游的落后与领先提交数
    ///
    /// # 返回值
    /// (落后数, 领先数)，未设置上游或上游引用失效时返回 (0, 0)
    fn read_divergence(&self) -> (usize, usize) {
        let out = match git(
            &self.root,
            &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"],
        ) {
            Ok(out) => out,
            Err(_) => return (0, 0),
        };
        let mut parts = out.split_whitespace();
        let behind = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let ahead = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        (behind, ahead)
    }

    /// 按当前提交列表与视图开关重建泳道布局
    pub fn rebuild_layout(&mut self) {
        self.layout = crate::graph_layout::GraphLayout::compute(
            &self.commits,
            self.head_commit.as_deref(),
            self.first_parent_only,
        );
    }

    /// 将分页大小增加一页并重新加载提交
    ///
    /// # 返回值
    /// 加载结果
    pub fn load_more(&mut self) -> Result<(), String> {
        self.page_size = self.page_size.saturating_add(PAGE_SIZE);
        self.reload()
    }

    /// 用 for-each-ref 读取 HEAD、本地分支、标签与远程跟踪分支
    ///
    /// # 返回值
    /// 引用集合，失败返回错误文本
    fn read_refs(&self) -> Result<RefsRead, String> {
        let out = git(
            &self.root,
            &[
                "for-each-ref",
                "--format=%(refname)%09%(objectname)%09%(*objectname)%09%(HEAD)",
                "refs/heads",
                "refs/remotes",
                "refs/tags",
            ],
        )?;
        let mut read = RefsRead::default();
        for line in out.lines() {
            let mut parts = line.split('\t');
            let refname = parts.next().unwrap_or("");
            let object = parts.next().unwrap_or("");
            let peeled = parts.next().unwrap_or("");
            let head_mark = parts.next().unwrap_or("");
            let hash = if peeled.is_empty() { object } else { peeled };
            if hash.is_empty() {
                continue;
            }
            if let Some(name) = refname.strip_prefix("refs/heads/") {
                if head_mark == "*" {
                    read.head = Some(name.to_string());
                }
                read.branches.push((name.to_string(), hash.to_string()));
            } else if let Some(name) = refname.strip_prefix("refs/remotes/") {
                if name.ends_with("/HEAD") || name == "HEAD" {
                    continue;
                }
                read.remotes.push((name.to_string(), hash.to_string()));
                if let Some((remote, _)) = name.split_once('/') {
                    if !read.remote_names.iter().any(|r| r == remote) {
                        read.remote_names.push(remote.to_string());
                    }
                }
            } else if let Some(name) = refname.strip_prefix("refs/tags/") {
                read.tags.push((name.to_string(), hash.to_string()));
            }
        }
        Ok(read)
    }

    /// 读取 stash 列表，包括哈希、基提交、选择器、作者、时间与信息
    ///
    /// # 返回值
    /// 按 stash 顺序排列的列表
    fn read_stashes(&self) -> Result<Vec<GitStash>, String> {
        let out = git(
            &self.root,
            &[
                "stash",
                "list",
                "--format=%H%x1f%P%x1f%gd%x1f%gs%x1f%an%x1f%ae%x1f%ct",
            ],
        )?;
        let mut stashes = Vec::new();
        for line in out.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split('\x1f').collect();
            if parts.len() < 7 {
                continue;
            }
            let parents: Vec<&str> = parts[1].split_whitespace().collect();
            let base_hash = parents.first().copied().unwrap_or("").to_string();
            stashes.push(GitStash {
                hash: parts[0].to_string(),
                base_hash,
                selector: parts[2].to_string(),
                message: parts[3].to_string(),
                author: parts[4].to_string(),
                email: parts[5].to_string(),
                date: parts[6].parse().unwrap_or(0),
            });
        }
        Ok(stashes)
    }

    /// 读取当前分页的提交日志，把引用与 stash 挂到对应提交并生成合成行
    ///
    /// # 参数
    /// - `refs`：已读取的引用集合
    ///
    /// # 返回值
    /// 显示顺序的提交列表，新的在前
    fn read_commits(&mut self, refs: &RefsRead) -> Result<Vec<GitCommit>, String> {
        let refs_read = refs;
        let has_any = !refs_read.branches.is_empty()
            || !refs_read.tags.is_empty()
            || !refs_read.remotes.is_empty()
            || self.head_commit.is_some();
        if !has_any {
            return Ok(Vec::new());
        }
        let mut args: Vec<String> = vec![
            "log".to_string(),
            format!("--max-count={}", self.page_size + 1),
            "--no-color".to_string(),
            "-z".to_string(),
            format!("--format={LOG_FORMAT}"),
        ];
        if self.first_parent_only {
            args.push("--first-parent".to_string());
        }
        if refs_read.branches.is_empty() {
            // 没有可遍历的本地分支：只使用远程引用与标签
            if self.show_remote_branches {
                args.push("--remotes".to_string());
            }
        } else {
            args.push("--branches".to_string());
            if self.show_remote_branches {
                args.push("--remotes".to_string());
            }
        }
        if self.show_tags {
            args.push("--tags".to_string());
        }
        if self.head_commit.is_some() {
            args.push("HEAD".to_string());
        }
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let out = match git(&self.root, &arg_refs) {
            Ok(out) => out,
            Err(error) => {
                // 未出生 HEAD 且没有其他引用时是空仓库，不算错误
                if error.contains("does not have any commits yet") || error.contains("bad default revision") {
                    return Ok(Vec::new());
                }
                return Err(error);
            }
        };

        let mut commits: Vec<GitCommit> = Vec::new();
        for record in out.split('\0') {
            let record = record.trim_start_matches(['\n', '\r']);
            if record.trim().is_empty() {
                continue;
            }
            let parts: Vec<&str> = record.splitn(7, '\x1f').collect();
            if parts.len() < 7 {
                continue;
            }
            let parents: Vec<String> = parts[1]
                .split_whitespace()
                .map(|s| s.to_string())
                .collect();
            let committer_date: i64 = parts[5].parse().unwrap_or(0);
            commits.push(GitCommit {
                hash: parts[0].to_string(),
                parents,
                author: parts[2].to_string(),
                email: parts[3].to_string(),
                date: committer_date,
                message: parts[6].to_string(),
                heads: Vec::new(),
                tags: Vec::new(),
                remotes: Vec::new(),
                stash: None,
            });
        }

        self.more_commits = commits.len() > self.page_size as usize;
        if self.more_commits {
            commits.truncate(self.page_size as usize);
        }

        // 把引用挂到本页的提交上
        let index_of = |commits: &[GitCommit], hash: &str| -> Option<usize> {
            commits.iter().position(|commit| commit.hash == hash)
        };
        for (name, hash) in &refs_read.branches {
            if let Some(index) = index_of(&commits, hash) {
                commits[index].heads.push(name.clone());
            }
        }
        if self.show_tags {
            for (name, hash) in &refs_read.tags {
                if let Some(index) = index_of(&commits, hash) {
                    if !commits[index].tags.contains(name) {
                        commits[index].tags.push(name.clone());
                    }
                }
            }
        }
        if self.show_remote_branches {
            for (name, hash) in &refs_read.remotes {
                if let Some(index) = index_of(&commits, hash) {
                    commits[index].remotes.push(RemoteRef { name: name.clone() });
                }
            }
        }

        // stash：stash 提交在本页时直接标记，否则在基提交正上方插入合成行
        // 与 Git Graph 的行为保持一致
        let mut to_insert: Vec<(usize, &GitStash)> = Vec::new();
        for stash in &self.stashes {
            if let Some(index) = index_of(&commits, &stash.hash) {
                commits[index].stash = Some(CommitStash {
                    selector: stash.selector.clone(),
                    base_hash: stash.base_hash.clone(),
                });
            } else if let Some(index) = index_of(&commits, &stash.base_hash) {
                to_insert.push((index, stash));
            }
        }
        to_insert.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.date.cmp(&a.1.date)));
        for (index, stash) in to_insert.into_iter().rev() {
            commits.insert(
                index,
                GitCommit {
                    hash: stash.hash.clone(),
                    parents: vec![stash.base_hash.clone()],
                    author: stash.author.clone(),
                    email: stash.email.clone(),
                    date: stash.date,
                    message: stash.message.clone(),
                    heads: Vec::new(),
                    tags: Vec::new(),
                    remotes: Vec::new(),
                    stash: Some(CommitStash {
                        selector: stash.selector.clone(),
                        base_hash: stash.base_hash.clone(),
                    }),
                },
            );
        }

        // 工作区有改动时在 HEAD 上方显示“未提交的更改”行
        if !self.status.is_empty() {
            if let Some(head_hash) = &self.head_commit {
                if index_of(&commits, head_hash).is_some() {
                    let count = self.status.len();
                    commits.insert(
                        0,
                        GitCommit {
                            hash: UNCOMMITTED.to_string(),
                            parents: vec![head_hash.clone()],
                            author: "*".to_string(),
                            email: String::new(),
                            date: now_seconds(),
                            message: format!("未提交的更改（{count} 项）"),
                            heads: Vec::new(),
                            tags: Vec::new(),
                            remotes: Vec::new(),
                            stash: None,
                        },
                    );
                }
            }
        }
        Ok(commits)
    }

    /// 解析 git status 输出，得到工作区每个文件在暂存区与工作树中的状态
    ///
    /// # 返回值
    /// 工作区变更列表
    fn read_status(&self) -> Result<Vec<ScmChange>, String> {
        let out = git(
            &self.root,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "-z",
                "--untracked-files=normal",
            ],
        )?;
        let mut changes = Vec::new();
        let mut tokens = out.split('\0');
        while let Some(token) = tokens.next() {
            if token.len() < 4 {
                continue;
            }
            let bytes = token.as_bytes();
            let x = bytes[0] as char;
            let y = bytes[1] as char;
            let path = token[3..].to_string();
            let renamed = matches!(x, 'R' | 'C');
            let old_path = if renamed {
                tokens.next().map(|s| s.to_string())
            } else {
                None
            };
            let conflicted = matches!(
                (x, y),
                ('D', 'D') | ('A', 'U') | ('U', 'D') | ('U', 'A') | ('D', 'U') | ('A', 'A') | ('U', 'U')
            );
            let untracked = x == '?' && y == '?';
            let staged = if matches!(x, ' ' | '?' | '!') || conflicted {
                None
            } else {
                Some(status_word(x))
            };
            let unstaged = if matches!(y, ' ' | '?' | '!') || conflicted || untracked {
                None
            } else {
                Some(status_word(y))
            };
            changes.push(ScmChange {
                path,
                old_path,
                staged,
                unstaged,
                untracked,
                conflicted,
            });
        }
        Ok(changes)
    }

    /* ---------- 详情与差异 ---------- */

    /// 读取一个提交的完整提交信息
    ///
    /// # 参数
    /// - `hash`：提交哈希
    ///
    /// # 返回值
    /// 完整提交信息，读取失败时返回错误文本
    pub fn commit_message(&self, hash: &str) -> Result<String, String> {
        git(&self.root, &["show", "-s", "--no-color", "--format=%B", hash])
    }

    /// 读取某个视图键对应的提交详情：普通提交、未提交快照或合成比较
    ///
    /// # 参数
    /// - `hash`：提交哈希、未提交合成键或比较键
    ///
    /// # 返回值
    /// 提交详情，包含作者、时间、提交信息与变更文件列表
    pub fn commit_details(&self, hash: &str) -> Result<CommitDetails, String> {
        if hash == UNCOMMITTED {
            let mut changes = Vec::new();
            for change in &self.status {
                let kind = if change.untracked {
                    'U'
                } else if change.conflicted {
                    '!'
                } else {
                    match change.unstaged.or(change.staged) {
                        Some("added") => 'A',
                        Some("deleted") => 'D',
                        Some("renamed") => 'R',
                        _ => 'M',
                    }
                };
                changes.push(FileChange {
                    old_path: change.old_path.clone().unwrap_or_else(|| change.path.clone()),
                    new_path: change.path.clone(),
                    kind,
                    additions: None,
                    deletions: None,
                });
            }
            return Ok(CommitDetails {
                hash: UNCOMMITTED.to_string(),
                parents: self.head_commit.iter().cloned().collect(),
                author: String::new(),
                author_email: String::new(),
                author_date: 0,
                committer: String::new(),
                committer_email: String::new(),
                committer_date: 0,
                body: format!("未提交的更改（{} 项）", changes.len()),
                file_changes: changes,
            });
        }
        let format = "%H%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%cn%x1f%ce%x1f%ct%x1f%B";
        let out = git(
            &self.root,
            &["show", "-s", "--no-color", &format!("--format={format}"), hash],
        )?;
        let parts: Vec<&str> = out.splitn(9, '\x1f').collect();
        if parts.len() < 9 {
            return Err(format!("无法解析提交信息：{hash}"));
        }
        let parents: Vec<String> = parts[1]
            .split_whitespace()
            .map(|s| s.to_string())
            .collect();
        let file_changes = self.commit_file_changes(&parents, hash).unwrap_or_default();
        Ok(CommitDetails {
            hash: parts[0].to_string(),
            parents,
            author: parts[2].to_string(),
            author_email: parts[3].to_string(),
            author_date: parts[4].parse().unwrap_or(0),
            committer: parts[5].to_string(),
            committer_email: parts[6].to_string(),
            committer_date: parts[7].parse().unwrap_or(0),
            body: parts[8].trim_end().to_string(),
            file_changes,
        })
    }

    /// 读取某提交相对第一父提交（根提交相对空树）的变更文件与增删行数
    ///
    /// # 参数
    /// - `parents`：提交的父提交哈希列表
    /// - `hash`：提交哈希
    ///
    /// # 返回值
    /// 变更文件列表
    fn commit_file_changes(&self, parents: &[String], hash: &str) -> Result<Vec<FileChange>, String> {
        let base = parents.first().map(String::as_str).unwrap_or(EMPTY_TREE);
        self.diff_file_changes(base, hash)
    }

    /// 用一条 git diff 同时读取文件状态与增删行数
    ///
    /// # 参数
    /// - `base`：基准提交或空树哈希
    /// - `target`：目标提交哈希
    ///
    /// # 返回值
    /// 变更文件列表
    fn diff_file_changes(&self, base: &str, target: &str) -> Result<Vec<FileChange>, String> {
        let out = git(
            &self.root,
            &["diff", "-M", "--raw", "--numstat", "-z", base, target],
        )?;
        Ok(parse_raw_numstat(&out))
    }

    /// 以 lossy UTF-8 读取工作区中的冲突文件，供冲突解决器使用
    ///
    /// # 参数
    /// - `path`：相对仓库根目录的文件路径
    ///
    /// # 返回值
    /// 文件文本，二进制或文件缺失时返回中文错误
    pub fn read_conflict_file(&self, path: &str) -> Result<String, String> {
        let full = self.root.join(path);
        match std::fs::read(&full) {
            Ok(bytes) => {
                if is_binary(&bytes) {
                    return Err("这是二进制文件，无法用文本方式解决冲突，请用外部工具处理后暂存".to_string());
                }
                Ok(String::from_utf8_lossy(&bytes).to_string())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err("文件在工作区中不存在（可能已被删除），可直接标记为已解决".to_string())
            }
            Err(error) => Err(format!("读取冲突文件失败：{error}")),
        }
    }

    /* ---------- 任意两提交比较 ---------- */

    /// 为 base → target 的直接树差异构造合成提交详情
    ///
    /// # 参数
    /// - `base`：基准提交哈希
    /// - `target`：目标提交哈希
    ///
    /// # 返回值
    /// 合成详情，哈希为 `cmp:<base>..<target>`，file_diff 识别该前缀并直接比较两端提交
    pub fn compare_details(&self, base: &str, target: &str) -> Result<CommitDetails, String> {
        let changes = self.diff_file_changes(base, target)?;
        // 一条命令顺序取两个提交标题，输出顺序即参数顺序
        let subjects = git(
            &self.root,
            &["show", "-s", "--no-color", "--format=%s", base, target],
        )
        .unwrap_or_default();
        let mut subject_lines = subjects.lines();
        let subject_base = subject_lines.next().unwrap_or("").trim().to_string();
        let subject_target = subject_lines.next().unwrap_or("").trim().to_string();
        let short_base = crate::format::short_hash(base);
        let short_target = crate::format::short_hash(target);
        let body = format!(
            "比较 {short_base} → {short_target}\n\nA（基准）：{short_base}  {subject_base}\nB（目标）：{short_target}  {subject_target}"
        );
        Ok(CommitDetails {
            hash: compare_key(base, target),
            parents: vec![base.to_string(), target.to_string()],
            author: String::new(),
            author_email: String::new(),
            author_date: 0,
            committer: String::new(),
            committer_email: String::new(),
            committer_date: 0,
            body,
            file_changes: changes,
        })
    }

    /* ---------- 交互式 rebase 计划 ---------- */

    /// 列出 `git rebase -i <base>` 会重放的提交，旧的在前
    ///
    /// # 参数
    /// - `base`：基准提交哈希
    ///
    /// # 返回值
    /// 计划条目列表，默认动作均为 pick
    pub fn rebase_plan(&self, base: &str) -> Result<Vec<crate::rebase::RebaseItem>, String> {
        let out = git(
            &self.root,
            &[
                "log",
                "--reverse",
                "--first-parent",
                "--no-color",
                "--format=%H%x1f%an%x1f%s",
                &format!("{base}..HEAD"),
            ],
        )?;
        let mut items = Vec::new();
        for line in out.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.splitn(3, '\x1f');
            let hash = parts.next().unwrap_or("").to_string();
            let author = parts.next().unwrap_or("").to_string();
            let subject = parts.next().unwrap_or("").to_string();
            if hash.is_empty() {
                continue;
            }
            items.push(crate::rebase::RebaseItem::new(hash, subject, author));
        }
        Ok(items)
    }

    /// 读取某提交中单个文件的统一差异
    ///
    /// # 参数
    /// - `details`：提交详情或合成比较详情
    /// - `change`：变更文件
    ///
    /// # 返回值
    /// 差异文本，比较键直接对两端提交做 diff，未提交键与 HEAD 或空树比较并回退到未跟踪文件差异
    pub fn file_diff(&self, details: &CommitDetails, change: &FileChange) -> String {
        file_diff_at(&self.root, self.head_commit.as_deref(), details, change)
    }
}

/// 不依赖会话对象的单文件差异读取，供后台差异构建线程直接调用
///
/// # 参数
/// - `root`：仓库工作区根目录
/// - `head_commit`：当前 HEAD 提交哈希，空仓库为 None
/// - `details`：提交详情或合成比较详情
/// - `change`：变更文件
///
/// # 返回值
/// 统一差异文本，失败时返回带原因的中文提示
pub fn file_diff_at(
    root: &Path,
    head_commit: Option<&str>,
    details: &CommitDetails,
    change: &FileChange,
) -> String {
    let path = display_path(change);
    if let Some((base, target)) = compare_parts(&details.hash) {
        let mut args: Vec<&str> =
            vec!["diff", "--no-color", "--no-ext-diff", base, target, "--"];
        if change.old_path != change.new_path && !change.old_path.is_empty() {
            args.push(change.old_path.as_str());
        }
        args.push(path);
        return git(root, &args).unwrap_or_else(|error| format!("无法读取差异：{error}"));
    }
    if details.hash == UNCOMMITTED {
        let mut text = if head_commit.is_some() {
            git(root, &["diff", "--no-color", "--no-ext-diff", "HEAD", "--", path])
                .unwrap_or_default()
        } else {
            String::new()
        };
        if text.trim().is_empty() {
            text = untracked_diff(root, path);
        }
        return text;
    }
    let paths = if change.old_path != change.new_path && !change.old_path.is_empty() {
        vec![change.old_path.as_str(), change.new_path.as_str()]
    } else {
        vec![path]
    };
    let mut args: Vec<&str> = vec!["diff", "--no-color", "--no-ext-diff"];
    if let Some(parent) = details.parents.first() {
        args.push(parent.as_str());
        args.push(details.hash.as_str());
    } else {
        // 根提交：通过 show 与空树比较
        args = vec!["show", "--format=", "--no-color", "--no-ext-diff", details.hash.as_str()];
    }
    args.push("--");
    args.extend(paths);
    git(root, &args).unwrap_or_else(|error| format!("无法读取差异：{error}"))
}

#[derive(Default)]
struct RefsRead {
    head: Option<String>,
    branches: Vec<(String, String)>,
    tags: Vec<(String, String)>,
    remotes: Vec<(String, String)>,
    remote_names: Vec<String>,
}

/// 把 git 状态字母映射为界面显示的英文状态词
///
/// # 参数
/// - `letter`：状态字母（A、M、D、R、C、T 等）
///
/// # 返回值
/// 状态词
fn status_word(letter: char) -> &'static str {
    match letter {
        'A' => "added",
        'M' => "modified",
        'D' => "deleted",
        'R' => "renamed",
        'C' => "added",
        'T' => "modified",
        _ => "modified",
    }
}

/// 解析 git diff --raw --numstat -z 组合输出
///
/// # 参数
/// - `out`：以 NUL 分隔的输出文本
///
/// # 返回值
/// 变更文件列表，复制记录按新增处理，二进制文件行数为 None
///
/// # 说明
/// git 先连续输出全部 raw 记录（普通为头与路径，重命名为头与旧新路径），
/// 再按相同顺序输出全部 numstat 记录（二进制为 `-\t-\t`，重命名路径单独跟在空路径后）
fn parse_raw_numstat(out: &str) -> Vec<FileChange> {
    let tokens: Vec<&str> = out.split('\0').collect();
    let mut raws: Vec<(char, &str, &str)> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];
        if token.is_empty() {
            i += 1;
            continue;
        }
        if !token.starts_with(':') {
            break;
        }
        let kind = token
            .split_whitespace()
            .next_back()
            .and_then(|s| s.chars().next())
            .unwrap_or('M');
        if kind == 'R' || kind == 'C' {
            if i + 2 >= tokens.len() {
                break;
            }
            raws.push((kind, tokens[i + 1], tokens[i + 2]));
            i += 3;
        } else {
            if i + 1 >= tokens.len() {
                break;
            }
            raws.push((kind, tokens[i + 1], tokens[i + 1]));
            i += 2;
        }
    }
    let mut changes = Vec::with_capacity(raws.len());
    for (kind, old_path, new_path) in raws {
        let mut add = None;
        let mut del = None;
        if let Some(stat) = tokens.get(i) {
            let mut parts = stat.splitn(3, '\t');
            add = parts.next().unwrap_or("").parse::<u32>().ok();
            del = parts.next().unwrap_or("").parse::<u32>().ok();
            let inline_path = parts.next().unwrap_or("");
            // 跳过本条的 numstat 词；路径单独成词时其后还有两个路径词
            i += if inline_path.is_empty() { 3 } else { 1 };
        }
        if new_path.is_empty() {
            continue;
        }
        changes.push(FileChange {
            old_path: old_path.to_string(),
            new_path: new_path.to_string(),
            kind: if kind == 'C' { 'A' } else { kind },
            additions: add,
            deletions: del,
        });
    }
    changes
}

/* ---------- git 命令辅助函数 ---------- */

/// 通过 git rev-parse --show-toplevel 定位仓库工作区根目录
///
/// # 参数
/// - `path`：任意目录路径
///
/// # 返回值
/// 仓库根目录，失败返回中文错误
/// 用一条 rev-parse 同时解析仓库根目录与 git 目录，避免分两次启动 git
///
/// # 参数
/// - `path`：仓库目录或其任意子目录
///
/// # 返回值
/// 依次为工作区根目录与 git 目录，非仓库时返回中文错误
pub(crate) fn resolve_repo_dirs(path: &Path) -> Result<(PathBuf, PathBuf), String> {
    let out = git(path, &["rev-parse", "--show-toplevel", "--absolute-git-dir"])
        .map_err(|err| {
            if err.contains("not a git repository") || err.is_empty() {
                format!("{} 不是 Git 仓库", path.display())
            } else {
                err
            }
        })?;
    let mut lines = out.lines().map(str::trim).filter(|line| !line.is_empty());
    let root = lines
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| format!("{} 不是 Git 仓库", path.display()))?;
    let git_dir = lines
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join(".git"));
    Ok((root, git_dir))
}

pub(crate) fn discover_root(path: &Path) -> Result<PathBuf, String> {
    let stdout = git(path, &["rev-parse", "--show-toplevel"])?;
    let root = stdout.trim().to_string();
    if root.is_empty() {
        return Err(format!("{} 不是 Git 仓库", path.display()));
    }
    Ok(PathBuf::from(root))
}

/// 在指定目录执行 git 命令
///
/// # 参数
/// - `root`：仓库工作区根目录
/// - `args`：git 子命令与参数
///
/// # 返回值
/// 成功返回标准输出，失败返回错误文本
pub fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    git_env(root, args, &[])
}

/// 执行 git 命令并附加环境变量（如 GIT_SSH_COMMAND、GIT_SEQUENCE_EDITOR、GIT_EDITOR）
///
/// # 参数
/// - `root`：仓库工作区根目录
/// - `args`：git 子命令与参数
/// - `envs`：要附加的环境变量键值对
///
/// # 返回值
/// 成功返回标准输出，失败返回错误文本
pub fn git_env(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .arg("-c")
        .arg("core.quotepath=false")
        .arg("-c")
        .arg("color.ui=false")
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    for (key, value) in envs {
        command.env(key, value);
    }
    // 内部解析与提示匹配统一使用英文输出，中文展示由界面层负责
    command.env("LC_ALL", "C");
    run_git(&mut command, args.first().unwrap_or(&""))
}

/// 克隆远程仓库到本地目录
///
/// # 参数
/// - `url`：远程仓库地址
/// - `dir`：本地目标目录
/// - `envs`：要附加的环境变量键值对
///
/// # 返回值
/// 成功返回标准输出，失败返回错误文本
pub fn git_clone(url: &str, dir: &Path, envs: &[(&str, &str)]) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .arg("-c")
        .arg("core.quotepath=false")
        .arg("-c")
        .arg("color.ui=false")
        .arg("clone")
        .arg("--")
        .arg(url)
        .arg(dir)
        .env("GIT_TERMINAL_PROMPT", "0");
    for (key, value) in envs {
        command.env(key, value);
    }
    command.env("LC_ALL", "C");
    run_git(&mut command, "clone")
}

/// 执行已组装好的 git 命令并整理输出
///
/// # 参数
/// - `command`：已填写参数的 git 命令
/// - `label`：命令名称，用于无输出失败时的提示
///
/// # 返回值
/// 成功返回标准输出，失败返回错误文本
fn run_git(command: &mut Command, label: &str) -> Result<String, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：避免每次调用 git 都闪出控制台窗口
        command.creation_flags(0x0800_0000);
    }
    let process_cwd = command.get_current_dir().map(Path::to_path_buf);
    let raw_args: Vec<String> = command
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let started = std::time::Instant::now();
    let result = command.output();
    let duration_ms = started.elapsed().as_millis() as u64;
    let output = match result {
        Ok(out) => out,
        Err(e) => {
            crate::cmd_log::record(
                process_cwd.as_deref(),
                &raw_args,
                false,
                None,
                duration_ms,
                "",
                &format!("无法执行 git：{e}"),
            );
            return Err(format!("无法执行 git（请确认 Git 已安装并在 PATH 中）：{e}"));
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n");
    crate::cmd_log::record(
        process_cwd.as_deref(),
        &raw_args,
        output.status.success(),
        output.status.code(),
        duration_ms,
        &stdout,
        &stderr,
    );
    if output.status.success() {
        Ok(stdout)
    } else {
        let message = if stderr.trim().is_empty() { &stdout } else { &stderr };
        if message.trim().is_empty() {
            Err(format!(
                "git {label} 失败（退出码 {:?}）",
                output.status.code()
            ))
        } else {
            Err(message.trim().to_string())
        }
    }
}

/// 取当前 Unix 时间戳
///
/// # 返回值
/// 秒级时间戳
pub fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 通过前 8000 字节是否含 NUL 判断内容是否为二进制
///
/// # 参数
/// - `bytes`：文件字节
///
/// # 返回值
/// 含 NUL 时返回 true
pub(crate) fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|&b| b == 0)
}

/// 读取磁盘上的未跟踪文件并生成统一差异文本
///
/// # 参数
/// - `root`：仓库工作区根目录
/// - `path`：相对仓库根目录的文件路径
///
/// # 返回值
/// 差异文本，最多读取前 400 KiB，二进制文件返回提示文本
pub fn untracked_diff(root: &Path, path: &str) -> String {
    let full = root.join(path);
    let Ok(bytes) = std::fs::read(&full) else {
        return String::new();
    };
    if is_binary(&bytes) {
        return format!("diff --git a/{path} b/{path}\n二进制文件，无法以文本方式预览。\n");
    }
    let truncated = bytes.len() > 400 * 1024;
    let slice = if truncated { &bytes[..400 * 1024] } else { &bytes[..] };
    let text = String::from_utf8_lossy(slice);
    let lines: Vec<&str> = text.split('\n').collect();
    let count = if text.ends_with('\n') { lines.len() - 1 } else { lines.len() };
    let mut out = format!(
        "diff --git a/{path} b/{path}\nnew file\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{count} @@\n"
    );
    for line in lines.iter().take(count) {
        out.push('+');
        out.push_str(line.trim_end_matches('\r'));
        out.push('\n');
    }
    if truncated {
        out.push_str("\n... （文件过大，仅显示前 400 KiB）\n");
    }
    out
}

/// 列出工作区中已跟踪与未被忽略的未跟踪文件
///
/// # 参数
/// - `root`：仓库工作区根目录
///
/// # 返回值
/// 相对根目录的正斜杠分隔路径列表，自动排除 `.git` 与 `.gitignore` 忽略的目录
pub(crate) fn list_worktree_files(root: &Path) -> Result<Vec<String>, String> {
    let out = git(
        root,
        &[
            "--no-optional-locks",
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
    )?;
    Ok(out
        .split('\0')
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect())
}

/// 取文件变更的显示路径，新路径为空时退回旧路径
///
/// # 参数
/// - `change`：文件变更
///
/// # 返回值
/// 用于显示的路径
pub fn display_path(change: &FileChange) -> &str {
    if change.new_path.is_empty() {
        &change.old_path
    } else {
        &change.new_path
    }
}

/// 把远程跟踪分支短名转换为本地分支名，如 origin/feature/x 转为 feature/x
///
/// # 参数
/// - `remote_branch`：远程跟踪分支短名
/// - `remotes`：已知远程名列表
///
/// # 返回值
/// 本地分支名，无法匹配时去掉第一段前缀
pub fn local_name_of_remote(remote_branch: &str, remotes: &[String]) -> String {
    for remote in remotes {
        if let Some(rest) = remote_branch.strip_prefix(remote.as_str()) {
            if let Some(local) = rest.strip_prefix('/') {
                return local.to_string();
            }
        }
    }
    remote_branch
        .split_once('/')
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_else(|| remote_branch.to_string())
}


#[cfg(test)]
mod tests {
    use super::*;

    /// 验证组合 diff 输出按先 raw 后 numstat 两段解析，覆盖修改、删除、重命名与二进制
    #[test]
    fn raw_numstat_parses_split_sections_in_order() {
        let mut raw = String::new();
        raw.push_str(":100644 100644 aaa bbb M\0src/a.rs\0");
        raw.push_str(":000000 100644 000 bbb A\0src/new.rs\0");
        raw.push_str(":100644 100644 bbb aaa R100\0old.rs\0renamed.rs\0");
        raw.push_str(":100644 100644 bbb 000 D\0gone.rs\0");
        raw.push_str(":100644 100644 bbb ccc M\0bin.png\0");
        let mut numstat = String::new();
        numstat.push_str("5\t2\tsrc/a.rs\0");
        numstat.push_str("12\t0\tsrc/new.rs\0");
        numstat.push_str("1\t1\t\0old.rs\0renamed.rs\0");
        numstat.push_str("0\t7\tgone.rs\0");
        numstat.push_str("-\t-\tbin.png\0");
        let changes = parse_raw_numstat(&format!("{raw}{numstat}"));
        assert_eq!(changes.len(), 5);
        assert_eq!(changes[0].kind, 'M');
        assert_eq!(changes[0].additions, Some(5));
        assert_eq!(changes[0].deletions, Some(2));
        assert_eq!(changes[1].kind, 'A');
        assert_eq!(changes[1].new_path, "src/new.rs");
        assert_eq!(changes[1].additions, Some(12));
        assert_eq!(changes[2].kind, 'R');
        assert_eq!(changes[2].old_path, "old.rs");
        assert_eq!(changes[2].new_path, "renamed.rs");
        assert_eq!(changes[2].additions, Some(1));
        assert_eq!(changes[2].deletions, Some(1));
        assert_eq!(changes[3].kind, 'D');
        assert_eq!(changes[3].deletions, Some(7));
        assert_eq!(changes[4].kind, 'M');
        assert_eq!(changes[4].additions, None);
        assert_eq!(changes[4].deletions, None);
    }

    /// 验证解析器对空输出、截断尾项不 panic
    #[test]
    fn raw_numstat_handles_empty_and_truncated_output() {
        assert!(parse_raw_numstat("").is_empty());
        let partial = ":100644 100644 aaa bbb M\0src/a.rs\0";
        let changes = parse_raw_numstat(partial);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].additions, None);
    }
}
