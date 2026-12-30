//! Git 操作失败后的可恢复场景识别与命令预览
//! 只解析内部英文原始报错，不改动 git_msg 的中文展示文本

/// 判断 stderr 是否为拉取当前分支缺少上游跟踪信息
///
/// # 参数
/// - `stderr`：git 原始英文错误输出
///
/// # 返回值
/// 命中无上游跟踪报错时为 true
pub fn is_pull_upstream_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("there is no tracking information for the current branch")
        || lower.contains("please specify which branch you want to merge with")
}

/// 从上游跟踪报错的示例命令中提取本地分支名
///
/// # 参数
/// - `stderr`：git 原始英文错误输出
///
/// # 返回值
/// 提取到的非空分支名
pub fn tracking_branch_from_error(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        if let Some(idx) = line.find("--set-upstream-to=") {
            if let Some(last) = line[idx..].split_whitespace().last() {
                if !last.is_empty() && last != "<branch>" {
                    return Some(last.to_string());
                }
            }
        }
    }
    None
}

/// 在候选远程名中挑选默认远程，优先 origin
///
/// # 参数
/// - `remotes`：仓库已配置的远程名列表
///
/// # 返回值
/// 默认远程名，列表为空时返回空串
pub fn default_remote_name(remotes: &[String]) -> String {
    if remotes.iter().any(|name| name == "origin") {
        return "origin".to_string();
    }
    remotes.first().cloned().unwrap_or_default()
}

/// 判断本地已获取的远程跟踪引用中是否存在指定远程分支
///
/// # 参数
/// - `remote_branches`：形如 `origin/main` 的远程跟踪分支短名列表
/// - `remote`：远程名
/// - `branch`：远程分支短名
///
/// # 返回值
/// 已存在对应远程跟踪引用时为 true
pub fn has_fetched_remote_branch(remote_branches: &[String], remote: &str, branch: &str) -> bool {
    if remote.is_empty() || branch.is_empty() {
        return false;
    }
    let full = format!("{remote}/{branch}");
    remote_branches.iter().any(|name| name == &full)
}

/// 生成仅本次拉取指定远程分支的命令预览
///
/// # 参数
/// - `remote`：远程名
/// - `branch`：远程分支短名
/// - `rebase`：是否附加 `--rebase`
///
/// # 返回值
/// 单行 git 命令文本
pub fn pull_once_command(remote: &str, branch: &str, rebase: bool) -> String {
    let flag = if rebase { " --rebase" } else { "" };
    format!("git pull{flag} {remote} {branch}")
}

/// 生成首次推送并绑定上游的命令预览
///
/// # 参数
/// - `remote`：远程名
/// - `branch`：本地分支名
///
/// # 返回值
/// 单行 git 命令文本
pub fn push_upstream_command(remote: &str, branch: &str) -> String {
    format!("git push -u {remote} {branch}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证无上游拉取识别覆盖标准模板与合并分支提示
    #[test]
    fn pull_upstream_error_matches_expected_templates() {
        let raw = "There is no tracking information for the current branch.\n\
                   Please specify which branch you want to merge with.\n\
                   \x20   git branch --set-upstream-to=<remote>/<branch> master\n";
        assert!(is_pull_upstream_error(raw));
        assert_eq!(tracking_branch_from_error(raw).as_deref(), Some("master"));
        assert!(is_pull_upstream_error("fatal: Please specify which branch you want to merge with."));
        assert!(!is_pull_upstream_error("fatal: unable to access 'https://example.com': timed out"));
        assert_eq!(tracking_branch_from_error("error: nothing"), None);
    }

    /// 验证默认远程优先 origin 且回退第一个远程
    #[test]
    fn default_remote_prefers_origin_then_first() {
        assert_eq!(default_remote_name(&[]), "");
        assert_eq!(
            default_remote_name(&["upstream".to_string(), "origin".to_string()]),
            "origin"
        );
        assert_eq!(
            default_remote_name(&["backup".to_string(), "mirror".to_string()]),
            "backup"
        );
    }

    /// 验证远程分支是否已被本地远程跟踪引用记录
    #[test]
    fn fetched_remote_branch_checks_exact_remote_prefix() {
        let branches = vec!["origin/main".to_string(), "upstream/main".to_string()];
        assert!(has_fetched_remote_branch(&branches, "origin", "main"));
        assert!(!has_fetched_remote_branch(&branches, "origin", "topic/x"));
        assert!(!has_fetched_remote_branch(&branches, "", "main"));
    }

    /// 验证仅本次拉取与首次推送命令预览
    #[test]
    fn command_previews_use_selected_remote_and_branch() {
        assert_eq!(pull_once_command("upstream", "main", false), "git pull upstream main");
        assert_eq!(
            pull_once_command("origin", "topic/x", true),
            "git pull --rebase origin topic/x"
        );
        assert_eq!(push_upstream_command("origin", "topic/x"), "git push -u origin topic/x");
    }
}
