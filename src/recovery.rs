//! Git 操作失败后的可恢复场景识别与命令预览
//! 只解析内部英文原始报错，不改动 git_msg 的中文展示文本

/// 触发失败恢复判断的操作类别
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureOp {
    Fetch,
    Pull,
    Push,
    Commit,
}

impl FailureOp {
    /// 判断是否为会访问远程网络的操作
    ///
    /// # 返回值
    /// 获取、拉取、推送返回 true
    pub fn is_network(self) -> bool {
        matches!(self, Self::Fetch | Self::Pull | Self::Push)
    }
}

/// 可通过仓库设置页直接处理的失败类别
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsRecoveryKind {
    Identity,
    Proxy,
    HttpsAuth,
    SshAuth,
}

/// 判断 stderr 是否为提交身份缺失报错
///
/// # 参数
/// - `stderr`：git 原始英文错误输出
///
/// # 返回值
/// 命中身份缺失关键字时为 true
pub fn is_identity_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    [
        "author identity unknown",
        "committer identity unknown",
        "please tell me who you are",
        "unable to auto-detect email address",
        "no email was given and auto-detection is disabled",
    ]
    .iter()
    .any(|key| lower.contains(key))
}

/// 判断远程地址是否走 SSH 协议
///
/// # 参数
/// - `url`：远程仓库地址
///
/// # 返回值
/// ssh:// 或 scp 风格地址返回 true，http(s)、本地路径返回 false
pub fn is_ssh_remote(url: &str) -> bool {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if ["http://", "https://", "git://", "file://"]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        return false;
    }
    if lower.starts_with("ssh://") || lower.starts_with("git+ssh://") {
        return true;
    }
    if trimmed.contains("://") {
        return false;
    }
    let Some(colon) = trimmed.find(':') else { return false };
    if colon == 1 && trimmed.as_bytes().first().is_some_and(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    colon < trimmed.find('/').unwrap_or(usize::MAX)
}

/// 从远程地址解析 SSH 测试主机名（去掉协议、账号与端口）
///
/// # 参数
/// - `url`：远程仓库地址
///
/// # 返回值
/// 主机名，解析不出时返回 None
pub fn ssh_host_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if !is_ssh_remote(trimmed) {
        return None;
    }
    let authority = if let Some((_, rest)) = trimmed.split_once("://") {
        rest.split('/').next().unwrap_or("")
    } else {
        trimmed.split_once(':').map(|(a, _)| a).unwrap_or("")
    };
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    let clean = host.trim();
    if clean.is_empty() { None } else { Some(clean.to_string()) }
}

/// 识别可由仓库设置页处理的失败场景
///
/// # 参数
/// - `op`：失败的操作类别
/// - `stderr`：git 原始英文错误输出
/// - `remote_url`：关联远程地址，用于区分 HTTPS 与 SSH 认证方式
///
/// # 返回值
/// 命中可处理场景时返回类别
pub fn classify_settings_recovery(
    op: FailureOp,
    stderr: &str,
    remote_url: &str,
) -> Option<SettingsRecoveryKind> {
    if is_identity_error(stderr) {
        return Some(SettingsRecoveryKind::Identity);
    }
    if !op.is_network() {
        return None;
    }
    let lower = stderr.to_ascii_lowercase();
    const NETWORK: &[&str] = &[
        "connection was reset", "recv failure", "send failure", "failed to connect",
        "connection timed out", "operation timed out", "could not resolve host",
        "could not resolve proxy", "failed to receive handshake", "empty reply from server",
        "network is unreachable", "connection refused", "proxy connect", "ssl_connect",
        "ssl_error", "server closed abruptly", "connect tunnel failed",
    ];
    if NETWORK.iter().any(|key| lower.contains(key)) {
        return Some(SettingsRecoveryKind::Proxy);
    }
    classify_auth_failure(&lower, remote_url)
}

/// 按报错关键字与远程协议区分 HTTPS 与 SSH 认证失败
///
/// # 参数
/// - `lower`：已转小写的错误输出
/// - `remote_url`：关联远程地址
///
/// # 返回值
/// 认证类失败返回对应类别，其余返回 None
fn classify_auth_failure(lower: &str, remote_url: &str) -> Option<SettingsRecoveryKind> {
    if lower.contains("publickey") || lower.contains("no matching host key type") {
        return Some(SettingsRecoveryKind::SshAuth);
    }
    const HTTPS_AUTH: &[&str] = &[
        "authentication failed", "could not read username", "could not read password",
        "invalid username or password", "invalid username or token",
        "support for password authentication was removed", "terminal prompts disabled",
        "returned error: 401", "returned error: 407", "returned error: 403",
    ];
    if HTTPS_AUTH.iter().any(|key| lower.contains(key)) {
        return Some(SettingsRecoveryKind::HttpsAuth);
    }
    if lower.contains("permission denied") && is_ssh_remote(remote_url) {
        return Some(SettingsRecoveryKind::SshAuth);
    }
    None
}

/// 生成设置页恢复横幅中的指导要点
///
/// # 参数
/// - `kind`：恢复类别
///
/// # 返回值
/// 面向当前设置页操作的简短要点列表
pub fn settings_recovery_tips(kind: SettingsRecoveryKind) -> Vec<String> {
    let lines: &[&str] = match kind {
        SettingsRecoveryKind::Identity => &[
            "在下方「用户名」「邮箱」填入提交作者信息并点「保存」；只写入当前仓库，不影响全局身份",
            "保存完成后点击上方「重试」按钮，会关闭本窗口并重新执行刚才的操作",
        ],
        SettingsRecoveryKind::Proxy => &[
            "若报错含「代理建立隧道返回 502」，说明当前代理能连上但无法转发到目标站点（节点失效、规则拦截或端口指向了专用代理）；未配置 Git 代理时程序优先使用 Windows 系统代理",
            "可在下方填写本仓库代理保存后点「重试」，或直接点击上方「用系统代理重试」将本仓库代理切换为系统代理",
        ],
        SettingsRecoveryKind::HttpsAuth => &[
            "HTTPS 远程需使用访问令牌（Access Token）而非登录密码；若缓存了旧密码，请在 Windows「凭据管理器 → Windows 凭据」更新对应 git 条目",
            "凭据助手建议保持 manager；更新凭据后再点击上方「重试」按钮，按提示输入用户名和令牌",
        ],
        SettingsRecoveryKind::SshAuth => &[
            "在下方「使用密钥」选择已上传到代码平台的私钥（新密钥可先生成，再点列表里的「复制公钥」添加到平台 SSH Keys）",
            "测试主机已按远程地址填入，可在下方点「测试连接」确认密钥可用；显示连接成功后点击上方「重试」",
        ],
    };
    lines.iter().map(|s| (*s).to_string()).collect()
}

/// 判断未配置 Git 代理时是否需要向子进程注入代理环境变量以覆盖继承的终端环境代理
///
/// # 参数
/// - `git_proxy`：git `http.proxy` 或 `https.proxy` 配置值（空表示未配置）
/// - `system_proxy`：Windows 系统代理地址，未启用时传 None
///
/// # 返回值
/// 需要注入的代理地址；git 已自行配置代理或无系统代理时返回 None
pub fn network_proxy_env_override(git_proxy: &str, system_proxy: Option<&str>) -> Option<String> {
    if !git_proxy.trim().is_empty() {
        return None;
    }
    system_proxy
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 生成网络代理恢复横幅中展示的当前生效代理说明
///
/// # 参数
/// - `local`：本仓库 `--local` 代理配置
/// - `global`：全局代理配置
/// - `system`：Windows 系统代理
/// - `env`：进程继承的环境变量代理
///
/// # 返回值
/// 一行中文代理来源与地址说明
pub fn describe_effective_proxy(
    local: &str,
    global: &str,
    system: Option<&str>,
    env: Option<&str>,
) -> String {
    if !local.trim().is_empty() {
        return format!("本次将使用代理 {}（来自本仓库 http.proxy / https.proxy）", local.trim());
    }
    if !global.trim().is_empty() {
        return format!("本次将使用代理 {}（来自全局 http.proxy）", global.trim());
    }
    if let Some(sys) = system.filter(|s| !s.trim().is_empty()) {
        return format!("本次将使用代理 {}（Windows 系统代理，优先于终端环境变量）", sys);
    }
    if let Some(value) = env.filter(|s| !s.trim().is_empty()) {
        return format!("本次将使用代理 {}（来自环境变量）", value);
    }
    "当前未检测到可用代理，将尝试直接连接".to_string()
}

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

/// 判断拉取失败是否因为本地分支与上游分叉
///
/// # 参数
/// - `stderr`：git 原始英文错误输出
///
/// # 返回值
/// 命中快进失败或要求选择合并/变基的报错时为 true
pub fn is_pull_diverged_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("not possible to fast-forward")
        || lower.contains("diverging branches can't be fast-forwarded")
        || lower.contains("need to specify how to reconcile divergent branches")
        || lower.contains("need to specify how to reconcile them")
        || lower.contains("pulling without specifying how to reconcile divergent branches")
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

/// 为指定远程挑选默认远程分支名：本地同名已存在优先，其次远程默认分支与 main/master
///
/// # 参数
/// - `remote_branches`：形如 `origin/main` 的已获取远程跟踪分支短名列表
/// - `remote`：选中的远程名
/// - `local_branch`：本地分支名
/// - `head_branch`：该远程 `HEAD` 指向的默认分支短名，未知时传空串
///
/// # 返回值
/// 建议默认选中的远程分支短名
pub fn default_remote_branch_for(
    remote_branches: &[String],
    remote: &str,
    local_branch: &str,
    head_branch: &str,
) -> String {
    if remote.is_empty() {
        return local_branch.to_string();
    }
    let prefix = format!("{remote}/");
    let candidates: Vec<&str> = remote_branches
        .iter()
        .filter_map(|name| name.strip_prefix(&prefix))
        .collect();
    if !local_branch.is_empty() && candidates.contains(&local_branch) {
        return local_branch.to_string();
    }
    if !head_branch.is_empty() {
        return head_branch.to_string();
    }
    for fallback in ["main", "master"] {
        if candidates.contains(&fallback) {
            return fallback.to_string();
        }
    }
    candidates
        .first()
        .map(|name| (*name).to_string())
        .unwrap_or_else(|| local_branch.to_string())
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

    /// 验证代理环境变量覆盖优先级与生效代理说明文案
    #[test]
    fn proxy_env_override_and_description_respect_git_then_system() {
        assert_eq!(network_proxy_env_override("http://127.0.0.1:1", Some("http://127.0.0.1:2")), None);
        assert_eq!(network_proxy_env_override("", Some("http://127.0.0.1:2")), Some("http://127.0.0.1:2".to_string()));
        assert_eq!(network_proxy_env_override("", None), None);

        assert!(describe_effective_proxy("http://a:1", "http://b:2", Some("http://c:3"), Some("http://d:4")).contains("本仓库"));
        assert!(describe_effective_proxy("", "http://b:2", Some("http://c:3"), None).contains("全局"));
        assert!(describe_effective_proxy("", "", Some("http://c:3"), Some("http://d:4")).contains("系统代理"));
        assert!(describe_effective_proxy("", "", None, Some("http://d:4")).contains("环境变量"));
        assert!(describe_effective_proxy("", "", None, None).contains("直接连接"));

        let stderr = "fatal: unable to access 'https://example.com/': CONNECT tunnel failed, response 502";
        assert_eq!(
            classify_settings_recovery(FailureOp::Pull, stderr, "https://example.com/r.git"),
            Some(SettingsRecoveryKind::Proxy)
        );
    }

    /// 验证默认远程分支优先本地同名，缺失时回退到远程默认分支
    #[test]
    fn default_remote_branch_prefers_local_then_remote_default() {
        let branches = vec![
            "origin/main".to_string(),
            "origin/dev".to_string(),
            "web/main".to_string(),
        ];
        assert_eq!(default_remote_branch_for(&branches, "origin", "main", "main"), "main");
        assert_eq!(default_remote_branch_for(&branches, "web", "web", "main"), "main");
        assert_eq!(default_remote_branch_for(&branches, "web", "dev", ""), "main");
        assert_eq!(default_remote_branch_for(&branches, "origin", "topic", "master"), "master");
        assert_eq!(default_remote_branch_for(&[], "web", "topic", ""), "topic");
        assert_eq!(default_remote_branch_for(&branches, "", "topic", "main"), "topic");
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

    /// 验证身份缺失与网络、认证场景的分类和协议区分
    #[test]
    fn settings_recovery_classification_covers_expected_cases() {
        assert_eq!(
            classify_settings_recovery(FailureOp::Commit, "Author identity unknown\n*** Please tell me who you are.", ""),
            Some(SettingsRecoveryKind::Identity)
        );
        assert_eq!(
            classify_settings_recovery(FailureOp::Pull, "fatal: unable to access: Recv failure: Connection was reset", "https://example.com/a.git"),
            Some(SettingsRecoveryKind::Proxy)
        );
        assert_eq!(
            classify_settings_recovery(FailureOp::Pull, "fatal: Connection timed out", "git@example.com:a.git"),
            Some(SettingsRecoveryKind::Proxy)
        );
        assert_eq!(
            classify_settings_recovery(FailureOp::Push, "fatal: Authentication failed for url", "https://example.com/a.git"),
            Some(SettingsRecoveryKind::HttpsAuth)
        );
        assert_eq!(
            classify_settings_recovery(FailureOp::Push, "git@example.com: Permission denied (publickey).", "git@example.com:a.git"),
            Some(SettingsRecoveryKind::SshAuth)
        );
        assert_eq!(
            classify_settings_recovery(FailureOp::Commit, "fatal: Authentication failed", ""),
            None
        );
        assert_eq!(
            classify_settings_recovery(FailureOp::Pull, "error: branch not found", ""),
            None
        );
    }

    /// 验证 SSH 地址识别与测试主机解析
    #[test]
    fn ssh_remote_and_host_parser_handles_common_urls() {
        assert!(is_ssh_remote("git@example.com:team/repo.git"));
        assert!(is_ssh_remote("ssh://git@example.com:2222/team/repo.git"));
        assert!(!is_ssh_remote("https://example.com/team/repo.git"));
        assert!(!is_ssh_remote("file:///srv/repo.git"));
        assert!(!is_ssh_remote("C:\\work\\repo"));
        assert_eq!(
            ssh_host_from_url("ssh://git@git.example.com:2222/team/repo.git").as_deref(),
            Some("git.example.com")
        );
        assert_eq!(
            ssh_host_from_url("git@code.example.com:team/repo.git").as_deref(),
            Some("code.example.com")
        );
        assert_eq!(ssh_host_from_url("https://example.com/a/b.git"), None);
    }

    /// 验证拉取分叉报错识别覆盖快进失败与需选择合并变基两类提示
    #[test]
    fn pull_diverged_error_matches_expected_templates() {
        assert!(is_pull_diverged_error("fatal: Not possible to fast-forward, aborting."));
        assert!(is_pull_diverged_error(
            "fatal: Diverging branches can't be fast-forwarded, you need to either:"
        ));
        assert!(is_pull_diverged_error(
            "fatal: Need to specify how to reconcile divergent branches."
        ));
        assert!(!is_pull_diverged_error(
            "fatal: There is no tracking information for the current branch."
        ));
        assert!(!is_pull_diverged_error("fatal: unable to access: timeout"));
    }

    /// 验证各恢复类别均有非空中文指导要点
    #[test]
    fn recovery_tips_are_non_empty() {
        for kind in [
            SettingsRecoveryKind::Identity,
            SettingsRecoveryKind::Proxy,
            SettingsRecoveryKind::HttpsAuth,
            SettingsRecoveryKind::SshAuth,
        ] {
            assert!(settings_recovery_tips(kind).iter().all(|t| !t.is_empty()));
        }
    }
}
