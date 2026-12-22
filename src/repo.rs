//! Repository session: every read goes through `git` plumbing commands (log, for-each-ref,
//! status, diff-tree, diff) and every write / network operation is a `git` command too.
//!
//! The commit-graph data model mirrors the VS Code Git Graph extension's engine
//! (`git-graph-core`): commits with parents and attached heads/tags/remotes, synthetic stash rows
//! spliced above their base commit, and a synthetic `*` "Uncommitted Changes" row above HEAD.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const UNCOMMITTED: &str = "*";
pub const PAGE_SIZE: u32 = 300;

/// Prefix of the synthetic commit hash used by the two-commit comparison view.
pub const COMPARE_PREFIX: &str = "cmp:";

/// Synthetic hash for "compare base → target".
pub fn compare_key(base: &str, target: &str) -> String {
    format!("{COMPARE_PREFIX}{base}..{target}")
}

/// Splits `cmp:<base>..<target>` back into its two revisions.
pub fn compare_parts(hash: &str) -> Option<(&str, &str)> {
    let rest = hash.strip_prefix(COMPARE_PREFIX)?;
    let (base, target) = rest.split_once("..")?;
    if base.is_empty() || target.is_empty() {
        None
    } else {
        Some((base, target))
    }
}

/* ---------- Data model ---------- */

#[derive(Clone, Debug)]
pub struct GitCommit {
    pub hash: String,
    pub parents: Vec<String>,
    pub author: String,
    #[allow(dead_code)]
    pub email: String,
    /// Committer timestamp, seconds since the Unix epoch.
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

/// One path in the working tree, staged and unstaged halves kept apart.
#[derive(Clone, Debug)]
pub struct ScmChange {
    pub path: String,
    pub old_path: Option<String>,
    pub staged: Option<&'static str>,
    pub unstaged: Option<&'static str>,
    pub untracked: bool,
    pub conflicted: bool,
}

/// One file changed between two revisions.
#[derive(Clone, Debug)]
pub struct FileChange {
    pub old_path: String,
    pub new_path: String,
    /// `A` added, `M` modified, `D` deleted, `R` renamed, `U` untracked, `!` conflict.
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

/* ---------- Session ---------- */

pub struct RepoSession {
    pub root: PathBuf,
    pub commits: Vec<GitCommit>,
    /// Commit hash HEAD points at (`None` on an unborn branch).
    pub head_commit: Option<String>,
    pub branches: Vec<String>,
    /// `(branch name, tip commit hash)`.
    pub branch_refs: Vec<(String, String)>,
    pub branch_head: Option<String>,
    pub upstream: Option<String>,
    pub tags: Vec<String>,
    /// `(tag name, peeled commit hash)`.
    pub tag_refs: Vec<(String, String)>,
    /// Remote-tracking branches as `(short name e.g. origin/main, commit hash)`.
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
    /// Absolute path of the repository's git directory (`.git` or a worktree git dir).
    pub git_dir: PathBuf,
    /// Ongoing multi-step operation when the working tree is paused on conflicts:
    /// `"rebase"`, `"merge"`, `"cherry-pick"` or `"revert"`.
    pub operation: Option<&'static str>,
}

const LOG_FORMAT: &str = "%H%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%ct%x1f%s";

impl RepoSession {
    pub fn open(path: &Path) -> Result<RepoSession, String> {
        let root = discover_root(path)?;
        let git_dir = git(&root, &["rev-parse", "--absolute-git-dir"])
            .ok()
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| root.join(".git"));
        let mut session = RepoSession {
            root,
            commits: Vec::new(),
            head_commit: None,
            branches: Vec::new(),
            branch_refs: Vec::new(),
            branch_head: None,
            upstream: None,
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

    /// Detects whether a merge / rebase / cherry-pick / revert is waiting for conflict resolution.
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

    pub fn name(&self) -> String {
        self.root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| self.root.display().to_string())
    }

    /// Re-read refs, status, stashes and the commit page, then rebuild the lane layout.
    pub fn reload(&mut self) -> Result<(), String> {
        self.status = self.read_status().unwrap_or_default();
        self.operation = self.detect_operation();

        let refs = self.read_refs().unwrap_or_default();
        self.branch_refs = refs.branches.clone();
        self.branches = refs.branches.iter().map(|(name, _)| name.clone()).collect();
        self.branch_head = refs.head.clone();
        self.tag_refs = refs.tags.clone();
        self.tags = refs.tags.iter().map(|(name, _)| name.clone()).collect();
        self.remote_branches = refs.remotes.clone();
        // Configured remotes (git remote) rather than only those with fetched remote-tracking
        // branches: a freshly added remote with no fetch yet must still count as configured,
        // otherwise pushing asks the user to add a remote that already exists.
        let configured: Vec<String> = git(&self.root, &["remote"])
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
        let mut remotes = configured;
        for name in &refs.remote_names {
            if !remotes.contains(name) {
                remotes.push(name.clone());
            }
        }
        self.remotes = remotes;
        self.stashes = self.read_stashes().unwrap_or_default();
        self.head_commit = git(&self.root, &["rev-parse", "--verify", "--quiet", "HEAD"])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        self.upstream = git(
            &self.root,
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"],
        )
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

        self.commits = self.read_commits(&refs)?;
        self.rebuild_layout();
        Ok(())
    }

    pub fn rebuild_layout(&mut self) {
        self.layout = crate::graph_layout::GraphLayout::compute(
            &self.commits,
            self.head_commit.as_deref(),
            self.first_parent_only,
        );
    }

    pub fn load_more(&mut self) -> Result<(), String> {
        self.page_size = self.page_size.saturating_add(PAGE_SIZE);
        self.reload()
    }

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
            // Nothing local to walk from: only remote refs / tags.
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
                // An unborn HEAD with no other refs is an empty repository, not an error.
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

        // Attach refs to the commits on this page.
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

        // Stashes: mark a stash commit that is on the page, otherwise splice a synthetic row
        // directly above the stash's base commit (the Git Graph behaviour).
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

        // "Uncommitted Changes" row above HEAD when the working tree is dirty.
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

    fn read_status(&self) -> Result<Vec<ScmChange>, String> {
        let out = git(
            &self.root,
            &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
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

    /* ---------- Details and diffs ---------- */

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

    fn commit_file_changes(&self, parents: &[String], hash: &str) -> Result<Vec<FileChange>, String> {
        let (name_status, numstat) = if let Some(parent) = parents.first() {
            (
                git(
                    &self.root,
                    &["diff", "-M", "--name-status", "-z", parent, hash],
                )?,
                git(&self.root, &["diff", "-M", "--numstat", "-z", parent, hash]).unwrap_or_default(),
            )
        } else {
            (
                git(
                    &self.root,
                    &["diff-tree", "--no-commit-id", "--root", "-r", "-M", "--name-status", "-z", hash],
                )?,
                git(
                    &self.root,
                    &["diff-tree", "--no-commit-id", "--root", "-r", "-M", "--numstat", "-z", hash],
                )
                .unwrap_or_default(),
            )
        };
        let mut changes = parse_name_status(&name_status);
        let counts = parse_numstat(&numstat);
        for change in &mut changes {
            if let Some(&(add, del)) = counts.get(&change.new_path) {
                change.additions = add;
                change.deletions = del;
            }
        }
        Ok(changes)
    }

    /// Reads a conflicted working-tree file as lossy UTF-8 for the conflict resolver.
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

    /* ---------- Comparing any two commits ---------- */

    /// Synthetic commit details whose file changes describe `base → target` (a direct tree diff).
    /// The synthetic hash is `cmp:<base>..<target>`; `file_diff` recognises it and diffs the two
    /// revisions directly, so every existing diff view (all-files, single file, side-by-side)
    /// works unchanged for comparisons.
    pub fn compare_details(&self, base: &str, target: &str) -> Result<CommitDetails, String> {
        let name_status = git(
            &self.root,
            &["diff", "-M", "--name-status", "-z", base, target],
        )?;
        let numstat = git(&self.root, &["diff", "-M", "--numstat", "-z", base, target]).unwrap_or_default();
        let mut changes = parse_name_status(&name_status);
        let counts = parse_numstat(&numstat);
        for change in &mut changes {
            if let Some(&(add, del)) = counts.get(&change.new_path) {
                change.additions = add;
                change.deletions = del;
            }
        }
        let subject_of = |hash: &str| -> String {
            git(&self.root, &["show", "-s", "--no-color", "--format=%s", hash])
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let short_base = crate::format::short_hash(base);
        let short_target = crate::format::short_hash(target);
        let subject_base = subject_of(base);
        let subject_target = subject_of(target);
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

    /* ---------- Interactive rebase plan ---------- */

    /// Lists the commits that `git rebase -i <base>` would replay, oldest first.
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

    /// Unified diff of one file of a commit (its first parent for non-root commits).
    pub fn file_diff(&self, details: &CommitDetails, change: &FileChange) -> String {
        let path = display_path(change);
        if let Some((base, target)) = compare_parts(&details.hash) {
            let mut args: Vec<&str> =
                vec!["diff", "--no-color", "--no-ext-diff", base, target, "--"];
            if change.old_path != change.new_path && !change.old_path.is_empty() {
                args.push(change.old_path.as_str());
            }
            args.push(path);
            return git(&self.root, &args)
                .unwrap_or_else(|error| format!("无法读取差异：{error}"));
        }
        if details.hash == UNCOMMITTED {
            let mut text = if self.head_commit.is_some() {
                git(
                    &self.root,
                    &["diff", "--no-color", "--no-ext-diff", "HEAD", "--", path],
                )
                .unwrap_or_default()
            } else {
                String::new()
            };
            if text.trim().is_empty() {
                text = untracked_diff(&self.root, path);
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
            // Root commit: diff against the empty tree via `show`.
            args = vec!["show", "--format=", "--no-color", "--no-ext-diff", details.hash.as_str()];
        }
        args.push("--");
        args.extend(paths);
        git(&self.root, &args).unwrap_or_else(|error| format!("无法读取差异：{error}"))
    }
}

#[derive(Default)]
struct RefsRead {
    head: Option<String>,
    branches: Vec<(String, String)>,
    tags: Vec<(String, String)>,
    remotes: Vec<(String, String)>,
    remote_names: Vec<String>,
}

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

fn parse_name_status(out: &str) -> Vec<FileChange> {
    let mut changes = Vec::new();
    let mut tokens = out.split('\0');
    while let Some(status) = tokens.next() {
        if status.is_empty() {
            continue;
        }
        let kind = status.chars().next().unwrap_or('M');
        if kind == 'R' || kind == 'C' {
            let old = tokens.next().unwrap_or("").to_string();
            let new = tokens.next().unwrap_or("").to_string();
            if new.is_empty() {
                continue;
            }
            changes.push(FileChange {
                old_path: old,
                new_path: new,
                kind: if kind == 'C' { 'A' } else { 'R' },
                additions: None,
                deletions: None,
            });
        } else {
            let path = tokens.next().unwrap_or("").to_string();
            if path.is_empty() {
                continue;
            }
            changes.push(FileChange {
                old_path: path.clone(),
                new_path: path,
                kind,
                additions: None,
                deletions: None,
            });
        }
    }
    changes
}

type Numstat = HashMap<String, (Option<u32>, Option<u32>)>;

fn parse_numstat(out: &str) -> Numstat {
    let mut map = HashMap::new();
    let mut tokens = out.split('\0');
    while let Some(token) = tokens.next() {
        if token.is_empty() {
            continue;
        }
        let mut parts = token.splitn(3, '\t');
        let add = parts.next().unwrap_or("");
        let del = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        let counts = (
            add.parse::<u32>().ok(),
            del.parse::<u32>().ok(),
        );
        if path.is_empty() {
            // Rename/copy: the next two NUL tokens are the old and new paths.
            let _old = tokens.next();
            let new = tokens.next().unwrap_or("");
            if !new.is_empty() {
                map.insert(new.to_string(), counts);
            }
        } else {
            map.insert(path.to_string(), counts);
        }
    }
    map
}

/* ---------- git command helpers ---------- */

fn discover_root(path: &Path) -> Result<PathBuf, String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(path).args(["rev-parse", "--show-toplevel"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let output = command
        .output()
        .map_err(|e| format!("无法执行 git（请确认 Git 已安装并在 PATH 中）：{e}"))?;
    if output.status.success() {
        let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if root.is_empty() {
            return Err(format!("{} 不是 Git 仓库", path.display()));
        }
        Ok(PathBuf::from(root))
    } else {
        let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if message.is_empty() {
            format!("{} 不是 Git 仓库", path.display())
        } else {
            message
        })
    }
}

/// Run a git command in `root`; returns raw stdout on success, the best error text on failure.
pub fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    git_env(root, args, &[])
}

/// Like `git`, but with additional environment variables (e.g. `GIT_SSH_COMMAND`,
/// `GIT_SEQUENCE_EDITOR`, `GIT_EDITOR`).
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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: don't flash a console window for every git invocation.
        command.creation_flags(0x0800_0000);
    }
    let output = command
        .output()
        .map_err(|e| format!("无法执行 git（请确认 Git 已安装并在 PATH 中）：{e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n");
    if output.status.success() {
        Ok(stdout)
    } else {
        let message = if stderr.trim().is_empty() { &stdout } else { &stderr };
        if message.trim().is_empty() {
            Err(format!(
                "git {} 失败（退出码 {:?}）",
                args.first().unwrap_or(&""),
                output.status.code()
            ))
        } else {
            Err(message.trim().to_string())
        }
    }
}

pub fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|&b| b == 0)
}

/// Build a unified diff for an untracked file by reading it from disk (capped at 400 KiB).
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

pub fn display_path(change: &FileChange) -> &str {
    if change.new_path.is_empty() {
        &change.old_path
    } else {
        &change.new_path
    }
}

/// Remote-tracking branch short local name: `origin/feature/x` → `feature/x`.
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

