//! 交互式 rebase 计划：基准到 HEAD 之间的提交列表、用户逐条选择的动作，以及转换成 git `rebase -i` 的 todo 格式
//!
//! reword 不依赖 git 自带的改信息编辑器：todo 中写入 `pick`，紧跟 `exec git commit --amend -F <信息文件>`，
//! 每条 reword 携带自己的提交信息，而 `GIT_EDITOR` 只需接受默认信息（用于 squash、fixup 与 `rebase --continue`）
//! todo 本身通过把本程序重新调用为序列编辑器来安装（`git-graph-studio --sequence-editor <plan> <todo>`），
//! 该模式只把计划文件原样复制到 git 传入的 todo 文件上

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

    /// 取该动作在 git todo 中的关键字
    ///
    /// # 返回值
    /// 小写关键字（pick、reword、squash、fixup、drop）
    pub fn keyword(self) -> &'static str {
        match self {
            RebaseAction::Pick => "pick",
            RebaseAction::Reword => "reword",
            RebaseAction::Squash => "squash",
            RebaseAction::Fixup => "fixup",
            RebaseAction::Drop => "drop",
        }
    }

    /// 取该动作在计划编辑器下拉框中显示的中文标签
    ///
    /// # 返回值
    /// 关键字（中文说明）形式的标签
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
    /// action 为 Reword 时使用的新提交信息，留空则沿用原标题
    pub message: String,
}

impl RebaseItem {
    /// 以默认 pick 动作创建计划条目并生成短哈希
    ///
    /// # 参数
    /// - `hash`：提交完整哈希
    /// - `subject`：提交标题
    /// - `author`：作者名
    ///
    /// # 返回值
    /// 新计划条目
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

/// 校验计划能否被 git 作为交互式 rebase todo 执行
///
/// # 参数
/// - `items`：按重放顺序排列的计划条目，旧的在前
///
/// # 返回值
/// 合法时返回 Ok，否则返回中文错误原因（首个保留提交不能合并、不能全部丢弃）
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

/// 清洗提交标题：换行与制表符换成空格，超长时按字符边界截断到 72 字节并加省略号
///
/// # 参数
/// - `subject`：原始标题
///
/// # 返回值
/// 单行标题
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

/// 把计划转换成 git 的 todo 文本与 reword 引用的提交信息文件
///
/// # 参数
/// - `items`：按重放顺序排列的计划条目
/// - `dir`：放置 reword 信息文件的目录
///
/// # 返回值
/// (todo 文本, 文件列表)，文件列表元素为 (文件名, 文件内容)，路径以正斜杠形式嵌入双引号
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

/// 生成让本程序充当 git 序列编辑器的 shell 命令
///
/// # 参数
/// - `exe`：当前可执行文件路径
/// - `plan`：预先写好的计划文件路径
///
/// # 返回值
/// 使用正斜杠路径与双引号的命令文本
pub fn sequence_editor_command(exe: &Path, plan: &Path) -> String {
    let exe = exe.display().to_string().replace('\\', "/");
    let plan = plan.display().to_string().replace('\\', "/");
    format!("\"{exe}\" --sequence-editor \"{plan}\"")
}

/// 生成接受 git 默认提交信息的编辑器命令，用于 squash 与 rebase --continue
///
/// # 参数
/// - `exe`：当前可执行文件路径
///
/// # 返回值
/// 使用正斜杠路径与双引号的命令文本
pub fn keep_editor_command(exe: &Path) -> String {
    let exe = exe.display().to_string().replace('\\', "/");
    format!("\"{exe}\" --editor-keep")
}

/// 处理本程序被 git 重新调用时的助手模式
///
/// # 参数
/// - `args`：命令行参数
///
/// # 返回值
/// 命中助手模式时返回进程退出码，否则返回 None 继续启动窗口
///
/// # 说明
/// `--sequence-editor <plan> <todo>` 把计划文件复制为 todo；
/// `--editor-keep <信息文件>` 接受默认信息并清理 squash 模板注释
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

/// 原地清理提交信息文件：去掉 # 注释行并折叠多余空行
///
/// # 参数
/// - `path`：提交信息文件路径
///
/// # 返回值
/// 写入结果，文件读不到时视为成功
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
            // 折叠连续空行（包括移除注释后留下的模板空隙）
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

/// 为计划与 reword 信息文件创建本次运行的临时目录
///
/// # 返回值
/// 临时目录路径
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

    /// 构造包含三个提交的测试计划
    fn items() -> Vec<RebaseItem> {
        vec![
            RebaseItem::new("aaaa1111".into(), "first".into(), "A".into()),
            RebaseItem::new("bbbb2222".into(), "second".into(), "B".into()),
            RebaseItem::new("cccc3333".into(), "third".into(), "C".into()),
        ]
    }

    /// 验证 reword 输出 pick 加 amend 命令，squash 保留关键字并生成信息文件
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

    /// 验证 reword 信息留空时沿用原提交标题
    #[test]
    fn todo_uses_original_subject_when_reword_message_is_blank() {
        let mut plan = items();
        plan[0].action = RebaseAction::Reword;
        let (todo, messages) = build_todo(&plan, Path::new("/tmp/x"));
        assert!(todo.contains("pick aaaa1111 first"));
        assert!(todo.contains("exec git commit --amend -F \"/tmp/x/reword-1.txt\""));
        assert_eq!(messages[0].1, "first\n");
    }

    /// 验证首个保留提交为 squash/fixup 与全部丢弃都会被拒绝，合法计划通过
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
        // 前面只有被丢弃的提交时，squash 没有可合并的对象
        assert!(validate(&plan).is_err());

        let mut plan = items();
        plan[0].action = RebaseAction::Drop;
        plan[2].action = RebaseAction::Fixup;
        plan[1].action = RebaseAction::Pick;
        assert!(validate(&plan).is_ok());
    }

    /// 验证编辑器助手剔除 squash 模板注释并保留合并后的提交信息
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

    /// 验证序列编辑器助手把计划文件复制到 todo，非助手参数返回 None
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
        assert_eq!(run_editor_helper(&["app".into(), "repo-path".into()]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
