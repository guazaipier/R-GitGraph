//! SSH keys, credential helper selection and remote URL rewriting for the credentials dialog.
//!
//! Nothing here stores secrets: SSH keys stay in `~/.ssh`, HTTPS credentials stay with git's own
//! credential helper. The app only remembers which SSH key path was picked (in its config) and
//! passes it to network operations through `GIT_SSH_COMMAND`.

use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug)]
pub struct SshKey {
    pub name: String,
    pub path: PathBuf,
    /// Key type from the public key's first token (e.g. `ssh-ed25519`).
    pub kind: String,
    pub public_key: String,
}

pub fn ssh_dir() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("USERPROFILE") {
        if !home.is_empty() {
            return Some(PathBuf::from(home).join(".ssh"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home).join(".ssh"));
        }
    }
    None
}

/// Lists key pairs in `~/.ssh`: every `*.pub` whose matching private key file exists.
pub fn list_keys() -> Vec<SshKey> {
    let Some(dir) = ssh_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("pub") {
            continue;
        }
        let Some(private) = path.file_stem().map(|stem| dir.join(stem)) else {
            continue;
        };
        if !private.is_file() {
            continue;
        }
        let Ok(public_key) = std::fs::read_to_string(&path) else {
            continue;
        };
        let public_key = public_key.trim().to_string();
        if public_key.is_empty() {
            continue;
        }
        let kind = public_key
            .split_whitespace()
            .next()
            .unwrap_or("unknown")
            .to_string();
        let name = private
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        keys.push(SshKey {
            name,
            path: private,
            kind,
            public_key,
        });
    }
    keys.sort_by(|a, b| a.name.cmp(&b.name));
    keys
}

/// Generates a passphrase-less ed25519 key pair in `~/.ssh/<name>` via `ssh-keygen`.
pub fn generate_key(name: &str, comment: &str) -> Result<SshKey, String> {
    let name = name.trim();
    if name.is_empty()
        || name.contains(['/', '\\', ':', ' ', '\t'])
        || name.starts_with('.')
        || name == ".."
    {
        return Err("密钥文件名不合法：请使用字母、数字、下划线或连字符".to_string());
    }
    let dir = ssh_dir().ok_or_else(|| "无法定位用户主目录（~/.ssh）".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建 ~/.ssh：{e}"))?;
    let private = dir.join(name);
    if private.exists() {
        return Err(format!("密钥 {name} 已存在，请换一个名称"));
    }
    let mut command = Command::new("ssh-keygen");
    command
        .arg("-t")
        .arg("ed25519")
        .arg("-f")
        .arg(&private)
        .arg("-N")
        .arg("")
        .arg("-C")
        .arg(if comment.trim().is_empty() {
            "git-graph-studio"
        } else {
            comment.trim()
        });
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let output = command
        .output()
        .map_err(|e| format!("无法执行 ssh-keygen（随 Git for Windows 一起安装）：{e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let message = if stderr.trim().is_empty() { stdout } else { stderr };
        return Err(format!("生成密钥失败：{}", message.trim()));
    }
    let public_key = std::fs::read_to_string(private.with_extension("pub"))
        .map_err(|e| format!("密钥已生成，但读取公钥失败：{e}"))?
        .trim()
        .to_string();
    let kind = public_key
        .split_whitespace()
        .next()
        .unwrap_or("ssh-ed25519")
        .to_string();
    Ok(SshKey {
        name: name.to_string(),
        path: private,
        kind,
        public_key,
    })
}

/// `GIT_SSH_COMMAND` that forces ssh to use one key, or `None` for the default ssh setup.
pub fn ssh_command_for(key: Option<&Path>) -> Option<String> {
    let key = key?;
    let path = key.display().to_string().replace('\\', "/");
    Some(format!("ssh -i \"{path}\" -o IdentitiesOnly=yes"))
}

/// Tests `ssh -T git@host` with an optional key. Runs synchronously; callers should offload it
/// to a background thread because the connection attempt can take several seconds.
pub fn test_connection(host: &str, key: Option<&Path>) -> String {
    let host = host.trim();
    if host.is_empty() {
        return "请输入主机名，例如 github.com".to_string();
    }
    let target = if host.contains('@') {
        host.to_string()
    } else {
        format!("git@{host}")
    };
    let mut command = Command::new("ssh");
    command
        .arg("-T")
        .arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("StrictHostKeyChecking=accept-new")
        .arg("-o")
        .arg("ConnectTimeout=10");
    if let Some(key) = key {
        command.arg("-i").arg(key).arg("-o").arg("IdentitiesOnly=yes");
    }
    command.arg(&target);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    match command.output() {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let combined = match (stdout.is_empty(), stderr.is_empty()) {
                (true, true) => String::new(),
                (false, true) => stdout,
                (true, false) => stderr,
                (false, false) => format!("{stdout}\n{stderr}"),
            };
            let lower = combined.to_lowercase();
            let ok = output.status.success()
                || lower.contains("successfully authenticated")
                || lower.contains("welcome to gitlab")
                || lower.contains("you've successfully authenticated");
            if combined.is_empty() {
                if ok {
                    format!("连接 {target} 成功（退出码 {}）", output.status.code().unwrap_or(0))
                } else {
                    format!("连接 {target} 失败（退出码 {}，无输出）", output.status.code().unwrap_or(-1))
                }
            } else {
                format!("{}{}", if ok { "✓ 连接成功：\n" } else { "✗ 连接失败：\n" }, combined)
            }
        }
        Err(error) => format!("无法执行 ssh（随 Git for Windows 一起安装）：{error}"),
    }
}

/// Converts an HTTPS remote URL to SSH, or an SSH remote URL to HTTPS. Returns `None` when the
/// URL shape is not recognised. GitLab subgroups (`host/group/sub/repo`) are preserved.
pub fn toggle_remote_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    // https://host/path or http://host/path
    if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        let (authority, path) = rest.split_once('/')?;
        // Drop any userinfo (user:token@host).
        let host = authority.rsplit('@').next().unwrap_or(authority);
        // Strip a port for the scp-like form (ssh:// keeps ports, scp-like cannot express them).
        let host = host.split(':').next().unwrap_or(host);
        if host.is_empty() || path.is_empty() {
            return None;
        }
        return Some(format!("git@{host}:{path}"));
    }
    // ssh://[user@]host[:port]/path
    if let Some(rest) = url.strip_prefix("ssh://") {
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let host = host.split(':').next().unwrap_or(host);
        if host.is_empty() || path.is_empty() {
            return None;
        }
        return Some(format!("https://{host}/{path}"));
    }
    // scp-like: [git@]host:path
    if !url.contains("://") {
        let (authority, path) = url.split_once(':')?;
        if path.starts_with('/') || path.starts_with('\\') || (path.len() == 1 && cfg!(windows)) {
            return None;
        }
        let host = authority.rsplit('@').next().unwrap_or(authority);
        if host.is_empty() || path.is_empty() {
            return None;
        }
        return Some(format!("https://{host}/{path}"));
    }
    None
}

/// Global `credential.helper` value (empty when unset).
pub fn global_credential_helper(root: &Path) -> String {
    crate::repo::git(root, &["config", "--global", "--get", "credential.helper"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Sets (or clears, when `value` is empty) the global `credential.helper`.
pub fn set_global_credential_helper(root: &Path, value: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty() {
        let _ = crate::repo::git(root, &["config", "--global", "--unset-all", "credential.helper"]);
        return Ok(());
    }
    crate::repo::git(root, &["config", "--global", "credential.helper", value])?;
    Ok(())
}

/// Reads `key` (e.g. `user.name`) effective value: local repo config with global fallback.
pub fn get_identity(root: &Path, key: &str) -> String {
    crate::repo::git(root, &["config", "--get", key])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Reads `key` from one scope only, without falling back: `--local` for this repository or
/// `--global` for the user-wide config. Empty when that scope has no value.
pub fn get_identity_scoped(root: &Path, key: &str, global: bool) -> String {
    let scope = if global { "--global" } else { "--local" };
    crate::repo::git(root, &["config", scope, "--get", key])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Writes `key` into the repository (`global == false`) or user-global git config.
pub fn set_identity(root: &Path, key: &str, value: &str, global: bool) -> Result<(), String> {
    let scope = if global { "--global" } else { "--local" };
    crate::repo::git(root, &["config", scope, key, value.trim()])?;
    Ok(())
}

/// Removes `key` from one scope only. Absent keys are treated as already cleared, which is what
/// lets "clear this repository's identity" fall back to the global value.
pub fn unset_identity(root: &Path, key: &str, global: bool) -> Result<(), String> {
    if get_identity_scoped(root, key, global).is_empty() {
        return Ok(());
    }
    let scope = if global { "--global" } else { "--local" };
    crate::repo::git(root, &["config", scope, "--unset-all", key])?;
    Ok(())
}

/// Remote names and their current fetch URLs.
pub fn list_remotes(root: &Path) -> Vec<(String, String)> {
    let names = crate::repo::git(root, &["remote"]).unwrap_or_default();
    let mut remotes = Vec::new();
    for name in names.lines().map(str::trim).filter(|n| !n.is_empty()) {
        let url = crate::repo::git(root, &["remote", "get-url", name])
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        remotes.push((name.to_string(), url));
    }
    remotes
}

/// Validates a remote nickname the way git's ref naming would accept it for `remote add`.
pub fn validate_remote_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("远程名称不能为空（常用 origin）".to_string());
    }
    if name.starts_with('-')
        || name.contains([' ', '\t', '\n', '\r', '/', '\\', ':', '~', '^', '?', '*', '[', ']'])
        || name.contains("..")
    {
        return Err("远程名称不合法：不能包含空白、斜杠或 ~ ^ ? * [ ] : 等字符，也不能以 - 开头".to_string());
    }
    Ok(())
}

/// Validates a remote URL / path given in the dialog.
pub fn validate_remote_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("远程地址不能为空".to_string());
    }
    if url.chars().any(|c| c.is_control()) {
        return Err("远程地址不能包含换行或控制字符".to_string());
    }
    Ok(())
}

/// Adds a new remote (`git remote add <name> <url>`).
pub fn add_remote(root: &Path, name: &str, url: &str) -> Result<(), String> {
    let name = name.trim();
    let url = url.trim();
    validate_remote_name(name)?;
    validate_remote_url(url)?;
    let existing = list_remotes(root);
    if existing.iter().any(|(n, _)| n == name) {
        return Err(format!("远程 {name} 已存在；直接修改它的地址并保存即可"));
    }
    crate::repo::git(root, &["remote", "add", name, url])?;
    Ok(())
}

/// Changes an existing remote's URL (`git remote set-url <name> <url>`).
pub fn set_remote_url(root: &Path, name: &str, url: &str) -> Result<(), String> {
    let url = url.trim();
    validate_remote_url(url)?;
    crate::repo::git(root, &["remote", "set-url", name, url])?;
    Ok(())
}

/// Removes a remote (`git remote remove <name>`); its remote-tracking branches go too.
pub fn remove_remote(root: &Path, name: &str) -> Result<(), String> {
    crate::repo::git(root, &["remote", "remove", name])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_url_roundtrips_between_https_and_ssh() {
        assert_eq!(
            toggle_remote_url("https://github.com/owner/repo.git").as_deref(),
            Some("git@github.com:owner/repo.git")
        );
        assert_eq!(
            toggle_remote_url("git@github.com:owner/repo.git").as_deref(),
            Some("https://github.com/owner/repo.git")
        );
        assert_eq!(
            toggle_remote_url("https://gitlab.com/group/sub/repo").as_deref(),
            Some("git@gitlab.com:group/sub/repo")
        );
        assert_eq!(
            toggle_remote_url("ssh://git@gitlab.example.com:2222/team/repo.git").as_deref(),
            Some("https://gitlab.example.com/team/repo.git")
        );
        assert_eq!(
            toggle_remote_url("https://user:token@github.com/owner/repo").as_deref(),
            Some("git@github.com:owner/repo")
        );
        // Local paths and unknown schemes are left alone.
        assert_eq!(toggle_remote_url("D:/repos/local.git"), None);
        assert_eq!(toggle_remote_url("file:///D:/repos/local.git"), None);
        assert_eq!(toggle_remote_url(""), None);
    }

    #[test]
    fn ssh_command_quotes_key_path_with_forward_slashes() {
        let command = ssh_command_for(Some(Path::new("C:\\Users\\liu\\.ssh\\id_ed25519"))).unwrap();
        assert_eq!(
            command,
            "ssh -i \"C:/Users/liu/.ssh/id_ed25519\" -o IdentitiesOnly=yes"
        );
        assert!(ssh_command_for(None).is_none());
    }

    #[test]
    fn identity_and_credential_helper_roundtrip_in_test_repo() {
        let dir = std::env::temp_dir().join(format!(
            "ggs_creds_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        crate::repo::git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        crate::repo::git(&dir, &["remote", "add", "origin", "https://github.com/owner/repo.git"]).unwrap();
        set_identity(&dir, "user.name", "Alice", false).unwrap();
        set_identity(&dir, "user.email", "alice@example.com", false).unwrap();
        assert_eq!(get_identity(&dir, "user.name"), "Alice");
        assert_eq!(get_identity(&dir, "user.email"), "alice@example.com");
        let remotes = list_remotes(&dir);
        assert_eq!(remotes.len(), 1);
        assert_eq!(toggle_remote_url(&remotes[0].1).unwrap(), "git@github.com:owner/repo.git");
        crate::repo::git(&dir, &["remote", "set-url", "origin", "git@github.com:owner/repo.git"]).unwrap();
        assert_eq!(
            list_remotes(&dir)[0].1,
            "git@github.com:owner/repo.git"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scoped_identity_supports_per_repo_override_and_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "ggs_scope_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        crate::repo::git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        set_identity(&dir, "user.name", "Repo Alice", false).unwrap();
        set_identity(&dir, "user.email", "repo@example.com", false).unwrap();
        assert_eq!(get_identity_scoped(&dir, "user.name", false), "Repo Alice");
        assert_eq!(get_identity(&dir, "user.name"), "Repo Alice");
        unset_identity(&dir, "user.name", false).unwrap();
        unset_identity(&dir, "user.email", false).unwrap();
        assert_eq!(get_identity_scoped(&dir, "user.name", false), "");
        assert_eq!(get_identity_scoped(&dir, "user.email", false), "");
        // Without a local override the effective value falls back to the global config.
        assert_eq!(
            get_identity(&dir, "user.name"),
            get_identity_scoped(&dir, "user.name", true)
        );
        // Clearing an already absent key is a no-op.
        unset_identity(&dir, "user.name", false).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remotes_can_be_added_edited_and_removed() {
        let dir = std::env::temp_dir().join(format!(
            "ggs_remote_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        crate::repo::git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        assert!(add_remote(&dir, "", "https://example.com/a.git").is_err());
        assert!(add_remote(&dir, "bad name", "https://example.com/a.git").is_err());
        assert!(add_remote(&dir, "origin", "  ").is_err());
        add_remote(&dir, "origin", "https://github.com/owner/repo.git").unwrap();
        assert_eq!(
            list_remotes(&dir),
            vec![(
                "origin".to_string(),
                "https://github.com/owner/repo.git".to_string()
            )]
        );
        assert!(add_remote(&dir, "origin", "https://example.com/other.git").is_err());
        set_remote_url(&dir, "origin", "git@github.com:owner/repo.git").unwrap();
        assert_eq!(list_remotes(&dir)[0].1, "git@github.com:owner/repo.git");
        add_remote(&dir, "upstream", "https://github.com/up/repo.git").unwrap();
        assert_eq!(list_remotes(&dir).len(), 2);
        remove_remote(&dir, "upstream").unwrap();
        assert_eq!(list_remotes(&dir).len(), 1);
        assert!(remove_remote(&dir, "upstream").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
