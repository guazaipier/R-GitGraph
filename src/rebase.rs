//! Interactive rebase plans: the commit list between a base and HEAD, the per-commit action
//! chosen by the user, and conversion to git's `rebase -i` todo format.
//!
//! `reword` does not rely on git's own reword editor: the todo gets a `pick` followed by
//! `exec git commit --amend -F <message file>`, so each reword can carry its own message while
//! `GIT_EDITOR` only has to accept the default (used for squash/fixup and `rebase --continue`).
//! The todo itself is installed by re-invoking this executable as the sequence editor
//! (`git-graph-studio --sequence-editor <plan> <todo>`), which simply copies the plan file over
//! the todo file git passes in.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RebaseAction {
    Pick,
    Reword,
    Squash,
    Fixup,
    Drop,
}

impl RebaseAction {
    pub const ALL: [RebaseAction; 5] = [
        RebaseAction::Pick,
        RebaseAction::Reword,
        RebaseAction::Squash,
        RebaseAction::Fixup,
        RebaseAction::Drop,
    ];

    pub fn keyword(self) -> &'static str {
        match self {
            RebaseAction::Pick => "pick",
            RebaseAction::Reword => "reword",
            RebaseAction::Squash => "squash",
            RebaseAction::Fixup => "fixup",
            RebaseAction::Drop => "drop",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RebaseAction::Pick => "pick（保留）",
            RebaseAction::Reword => "reword（修改信息）",
            RebaseAction::Squash => "squash（合并并保留信息）",
            RebaseAction::Fixup => "fixup（合并并丢弃信息）",
            RebaseAction::Drop => "drop（丢弃）",
        }
    }
}

#[derive(Clone, Debug)]
pub struct RebaseItem {
    pub hash: String,
    pub short: String,
    pub subject: String,
    pub author: String,
    pub action: RebaseAction,
    /// Replacement message used when `action == Reword` (empty falls back to the subject).
    pub message: String,
}

impl RebaseItem {
    pub fn new(hash: String, subject: String, author: String) -> RebaseItem {
        let short = crate::format::short_hash(&hash);
        RebaseItem {
            hash,
            short,
            subject,
            author,
            action: RebaseAction::Pick,
            message: String::new(),
        }
    }
}

/// Checks that the plan is something git will accept as an interactive rebase todo.
pub fn validate(items: &[RebaseItem]) -> Result<(), String> {
    if items.is_empty() {
        return Err("没有可以重放的提交".to_string());
    }
    let mut kept = 0usize;
    for (index, item) in items.iter().enumerate() {
        match item.action {
            RebaseAction::Pick | RebaseAction::Reword => kept += 1,
            RebaseAction::Squash | RebaseAction::Fixup => {
                if kept == 0 {
                    return Err(format!(
                        "第 {} 行 {} 不能使用 {}：前面没有可合并的提交（第一个保留的提交不能是 squash/fixup）",
                        index + 1,
                        item.short,
                        item.action.keyword()
                    ));
                }
            }
            RebaseAction::Drop => {}
        }
    }
    if kept == 0 {
        return Err("至少要保留一个提交，不能把全部提交都丢弃".to_string());
    }
    Ok(())
}

fn sanitize_subject(subject: &str) -> String {
    let cleaned: String = subject
        .chars()
        .map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c })
        .collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.len() > 72 {
        let mut end = 72;
        while !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &cleaned[..end])
    } else {
        cleaned
    }
}

/// Converts the plan into git's todo text plus the message files referenced by `reword`.
/// Message file paths are embedded as forward-slash absolute paths inside double quotes.
pub fn build_todo(items: &[RebaseItem], dir: &Path) -> (String, Vec<(String, String)>) {
    let mut todo = String::new();
    let mut messages: Vec<(String, String)> = Vec::new();
    let mut reword_index = 0usize;
    for item in items {
        let subject = sanitize_subject(&item.subject);
        if item.action == RebaseAction::Reword {
            reword_index += 1;
            let name = format!("reword-{reword_index}.txt");
            let text = if item.message.trim().is_empty() {
                format!("{}\n", item.subject.trim_end())
            } else {
                format!("{}\n", item.message.trim_end())
            };
            messages.push((name.clone(), text));
            let abs = dir.join(&name).display().to_string().replace('\\', "/");
            todo.push_str(&format!("pick {} {}\n", item.hash, subject));
            todo.push_str(&format!("exec git commit --amend -F \"{}\"\n", abs));
        } else {
            todo.push_str(&format!("{} {} {}\n", item.action.keyword(), item.hash, subject));
        }
    }
    (todo, messages)
}

/// Shell command that makes this executable act as git's sequence editor.
pub fn sequence_editor_command(exe: &Path, plan: &Path) -> String {
    let exe = exe.display().to_string().replace('\\', "/");
    let plan = plan.display().to_string().replace('\\', "/");
    format!("\"{exe}\" --sequence-editor \"{plan}\"")
}

/// Shell command that accepts whatever commit message git proposes (squash / rebase --continue).
pub fn keep_editor_command(exe: &Path) -> String {
    let exe = exe.display().to_string().replace('\\', "/");
    format!("\"{exe}\" --editor-keep")
}

/// Handles the helper modes this executable is re-invoked with. Returns `Some(exit_code)` when
/// one of them matched (main then exits immediately without starting the GUI).
///
/// `--editor-keep <message file>`: accepts git's proposed commit message (used for squash and
/// `rebase --continue`), but strips the `#` template comments git writes for squashes so the
/// resulting message is just the combined commit messages.
pub fn run_editor_helper(args: &[String]) -> Option<i32> {
    match args.get(1).map(|s| s.as_str()) {
        Some("--sequence-editor") => {
            let (Some(plan), Some(todo)) = (args.get(2), args.get(3)) else {
                return Some(2);
            };
            match std::fs::read(plan).map_err(|e| e.to_string()).and_then(|bytes| {
                std::fs::write(todo, bytes).map_err(|e| e.to_string())
            }) {
                Ok(()) => Some(0),
                Err(_) => Some(1),
            }
        }
        Some("--editor-keep") => {
            if let Some(file) = args.get(2) {
                let _ = tidy_commit_message(Path::new(file));
            }
            Some(0)
        }
        _ => None,
    }
}

/// Removes comment lines and collapses extra blank lines in a commit message file in place.
fn tidy_commit_message(path: &Path) -> std::io::Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return Ok(()),
    };
    let mut cleaned: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        let line = line.trim_end();
        if line.is_empty() {
            // Collapse blank-line runs (including the template gaps left by removed comments).
            if cleaned.is_empty() || cleaned.last().map(|l| l.is_empty()).unwrap_or(false) {
                continue;
            }
            cleaned.push(String::new());
        } else {
            cleaned.push(line.to_string());
        }
    }
    while cleaned.last().map(|l| l.is_empty()).unwrap_or(false) {
        cleaned.pop();
    }
    if cleaned.is_empty() {
        return Ok(());
    }
    let cleaned = format!("{}\n", cleaned.join("\n"));
    std::fs::write(path, cleaned)
}

/// Creates a per-run scratch directory for the plan and reword message files.
pub fn scratch_dir() -> Result<PathBuf, String> {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("ggs-rebase-{}-{unique}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建临时目录：{e}"))?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<RebaseItem> {
        vec![
            RebaseItem::new("aaaa1111".into(), "first".into(), "A".into()),
            RebaseItem::new("bbbb2222".into(), "second".into(), "B".into()),
            RebaseItem::new("cccc3333".into(), "third".into(), "C".into()),
        ]
    }

    #[test]
    fn todo_keeps_pick_and_emits_exec_for_reword() {
        let mut plan = items();
        plan[1].action = RebaseAction::Reword;
        plan[1].message = "better message\n\nwith body".into();
        plan[2].action = RebaseAction::Squash;
        let (todo, messages) = build_todo(&plan, Path::new("C:/tmp/ggs"));
        assert!(todo.starts_with("pick aaaa1111 first\n"), "todo was {todo:?}");
        assert!(todo.contains("exec git commit --amend -F \"C:/tmp/ggs/reword-1.txt\""));
        assert!(todo.contains("squash cccc3333 third"));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].0, "reword-1.txt");
        assert!(messages[0].1.starts_with("better message"));
    }

    #[test]
    fn todo_uses_original_subject_when_reword_message_is_blank() {
        let mut plan = items();
        plan[0].action = RebaseAction::Reword;
        let (todo, messages) = build_todo(&plan, Path::new("/tmp/x"));
        assert!(todo.contains("pick aaaa1111 first"));
        assert!(todo.contains("exec git commit --amend -F \"/tmp/x/reword-1.txt\""));
        assert_eq!(messages[0].1, "first\n");
    }

    #[test]
    fn validation_rejects_squash_first_and_drop_all() {
        let mut plan = items();
        plan[0].action = RebaseAction::Fixup;
        assert!(validate(&plan).unwrap_err().contains("前面没有可合并的提交"));

        let mut plan = items();
        for item in &mut plan {
            item.action = RebaseAction::Drop;
        }
        assert!(validate(&plan).unwrap_err().contains("至少要保留"));

        let mut plan = items();
        plan[0].action = RebaseAction::Drop;
        plan[1].action = RebaseAction::Squash;
        plan[2].action = RebaseAction::Drop;
        // Squash after only a drop leaves nothing to fold into.
        assert!(validate(&plan).is_err());

        let mut plan = items();
        plan[0].action = RebaseAction::Drop;
        plan[2].action = RebaseAction::Fixup;
        plan[1].action = RebaseAction::Pick;
        assert!(validate(&plan).is_ok());
    }

    #[test]
    fn keep_editor_strips_squash_template_comments() {
        let dir = std::env::temp_dir().join(format!(
            "ggs_rebase_tidy_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let message = dir.join("COMMIT_EDITMSG");
        std::fs::write(
            &message,
            "# This is a combination of 2 commits.\n# This is the 1st commit message:\n\nc2 second\n\n# This is the commit message #2:\n\nc3 third\n\n# Please enter the commit message.\n",
        )
        .unwrap();
        let args: Vec<String> = vec![
            "app".into(),
            "--editor-keep".into(),
            message.display().to_string(),
        ];
        assert_eq!(run_editor_helper(&args), Some(0));
        assert_eq!(
            std::fs::read_to_string(&message).unwrap(),
            "c2 second\n\nc3 third\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn editor_helper_copies_plan_over_todo() {
        let dir = std::env::temp_dir().join(format!(
            "ggs_rebase_helper_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let plan = dir.join("plan.txt");
        let todo = dir.join("todo.txt");
        std::fs::write(&plan, "pick 1234 subject\n").unwrap();
        std::fs::write(&todo, "old content\n").unwrap();
        let args: Vec<String> = vec![
            "git-graph-studio".into(),
            "--sequence-editor".into(),
            plan.display().to_string(),
            todo.display().to_string(),
        ];
        assert_eq!(run_editor_helper(&args), Some(0));
        assert_eq!(std::fs::read_to_string(&todo).unwrap(), "pick 1234 subject\n");
        assert_eq!(run_editor_helper(&["app".into(), "--editor-keep".into(), "msg".into()]), Some(0));
        assert_eq!(run_editor_helper(&["app".into(), "D:/repo".into()]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
