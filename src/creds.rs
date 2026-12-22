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

/// Reads one key from the user-wide config (`--global --get`), empty when unset.
pub fn get_global_config(root: &Path, key: &str) -> String {
    crate::repo::git(root, &["config", "--global", "--get", key])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Sets (or clears, when `value` is empty) one key in the user-wide config.
pub fn set_global_config(root: &Path, key: &str, value: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty() {
        let _ = crate::repo::git(root, &["config", "--global", "--unset-all", key]);
        return Ok(());
    }
    crate::repo::git(root, &["config", "--global", key, value])?;
    Ok(())
}

/// Accepts `http://host:port`, `socks5://host:port`, or a bare `host:port` (assumed `http://`).
/// Empty input means "clear the proxy". Anything else is rejected with a Chinese message.
pub fn normalize_proxy_url(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("代理地址不能包含空格或换行".to_string());
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let lower = with_scheme.to_ascii_lowercase();
    let rest = ["http://", "https://", "socks5h://", "socks5://", "socks4://"]
        .iter()
        .find_map(|scheme| lower.strip_prefix(scheme).map(|_| &with_scheme[scheme.len()..]));
    let Some(rest) = rest else {
        return Err("代理地址只支持 http://、https:// 或 socks5://（例如 http://127.0.0.1:7890）".to_string());
    };
    if rest.is_empty() || rest.contains('/') || rest.contains(' ') {
        return Err("代理地址格式应为 协议://主机:端口，例如 http://127.0.0.1:7890".to_string());
    }
    Ok(with_scheme)
}

/// Current proxy from the global git config (prefers `http.proxy`, falls back to `https.proxy`).
pub fn global_proxy(root: &Path) -> String {
    let http = get_global_config(root, "http.proxy");
    if !http.is_empty() {
        http
    } else {
        get_global_config(root, "https.proxy")
    }
}

/// Extracts an HTTP proxy URL from the Windows `ProxyServer` registry value.
/// Handles a bare `host:port` and per-protocol lists like `http=...;https=...;socks=...`
/// (prefers `https`, then `http`; SOCKS-only entries are ignored because curl needs a scheme
/// this parser cannot infer reliably).
pub fn parse_windows_proxy_server(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let mut pick: Option<String> = None;
    for part in raw.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((scheme, addr)) = part.split_once('=') {
            let scheme = scheme.trim().to_ascii_lowercase();
            let addr = addr.trim();
            if addr.is_empty() {
                continue;
            }
            if scheme == "https" {
                pick = Some(addr.to_string());
                break;
            }
            if scheme == "http" && pick.is_none() {
                pick = Some(addr.to_string());
            }
        } else if pick.is_none() {
            pick = Some(part.to_string());
        }
    }
    let addr = pick?;
    if addr.contains("://") {
        let lower = addr.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            Some(addr)
        } else {
            None
        }
    } else {
        Some(format!("http://{addr}"))
    }
}

/// Windows system (WinINET) proxy from the registry, used only as a fallback for network
/// operations when neither git config `http.proxy` nor proxy environment variables are set.
/// Git for Windows does not read the Windows proxy settings itself, so without this a desktop
/// launch (no shell env) fails with "Connection was reset" even when the system proxy works.
#[cfg(windows)]
pub fn windows_system_proxy() -> Option<String> {
    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_READ: u32 = 0x2001_9;
    const REG_SZ: u32 = 1;
    const REG_DWORD: u32 = 4;
    const ERROR_SUCCESS: i32 = 0;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: isize,
            subkey: *const u16,
            options: u32,
            sam: u32,
            result: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: *mut u32,
            ty: *mut u32,
            data: *mut u8,
            len: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut key: isize = 0;
    // SAFETY: valid NUL-terminated wide string and a writable out-pointer for the handle.
    let status =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut key) };
    if status != ERROR_SUCCESS {
        return None;
    }
    let mut enabled: u32 = 0;
    let mut ty: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let enable_name = wide("ProxyEnable");
    // SAFETY: reading a REG_DWORD into a u32-sized buffer.
    let enable_ok = unsafe {
        RegQueryValueExW(
            key,
            enable_name.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            &mut enabled as *mut u32 as *mut u8,
            &mut size,
        )
    } == ERROR_SUCCESS
        && ty == REG_DWORD;
    let mut server = String::new();
    if enable_ok && enabled != 0 {
        let server_name = wide("ProxyServer");
        let mut ty = 0u32;
        let mut size = 0u32;
        // SAFETY: NULL data pointer asks for the required byte length only.
        let probe = unsafe {
            RegQueryValueExW(
                key,
                server_name.as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if probe == ERROR_SUCCESS && ty == REG_SZ && size > 0 {
            let mut buf = vec![0u8; size as usize + 2];
            let mut read_ty = 0u32;
            let mut read_size = buf.len() as u32;
            // SAFETY: buffer is sized from the length query above (plus slack for a terminator).
            let read = unsafe {
                RegQueryValueExW(
                    key,
                    server_name.as_ptr(),
                    std::ptr::null_mut(),
                    &mut read_ty,
                    buf.as_mut_ptr(),
                    &mut read_size,
                )
            };
            if read == ERROR_SUCCESS && read_ty == REG_SZ {
                let utf16: Vec<u16> = buf[..read_size as usize]
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .take_while(|&unit| unit != 0)
                    .collect();
                server = String::from_utf16_lossy(&utf16);
            }
        }
    }
    // SAFETY: `key` came from a successful RegOpenKeyExW and is closed exactly once.
    unsafe {
        RegCloseKey(key);
    }
    if enable_ok && enabled != 0 {
        parse_windows_proxy_server(&server)
    } else {
        None
    }
}

#[cfg(not(windows))]
pub fn windows_system_proxy() -> Option<String> {
    None
}

/// Saves (or clears) the proxy for git network operations in the global config.
/// Git applies `http.proxy` to both HTTP and HTTPS remotes, so both keys are kept in sync.
pub fn set_global_proxy(root: &Path, input: &str) -> Result<String, String> {
    let value = normalize_proxy_url(input)?;
    set_global_config(root, "http.proxy", &value)?;
    set_global_config(root, "https.proxy", &value)?;
    Ok(value)
}

/// Global `credential.helper` value (empty when unset).
pub fn global_credential_helper(root: &Path) -> String {
    get_global_config(root, "credential.helper")
}

/// Sets (or clears, when `value` is empty) the global `credential.helper`.
pub fn set_global_credential_helper(root: &Path, value: &str) -> Result<(), String> {
    set_global_config(root, "credential.helper", value)
}

/// Reads one key from the machine-wide system config (`--system --get`), read-only.
pub fn get_system_config(root: &Path, key: &str) -> String {
    crate::repo::git(root, &["config", "--system", "--get", key])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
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

/// Upstream tracking of one local branch (`branch.<name>.remote` + `.merge`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchTrack {
    pub name: String,
    /// Short upstream ref (`origin/main`), empty when unset or not yet fetched.
    pub upstream: String,
    /// `branch.<name>.remote`, empty when unset.
    pub remote: String,
    /// `branch.<name>.merge` (e.g. `refs/heads/main`), empty when unset.
    pub merge: String,
    pub is_head: bool,
}

impl BranchTrack {
    /// Whether an upstream is configured, even if its remote-tracking ref does not exist yet.
    pub fn has_upstream(&self) -> bool {
        !self.remote.is_empty() || !self.upstream.is_empty()
    }

    /// Remote branch name without the `refs/heads/` prefix.
    pub fn merge_branch(&self) -> String {
        self.merge
            .strip_prefix("refs/heads/")
            .unwrap_or(&self.merge)
            .to_string()
    }

    /// Human-readable upstream (`origin/main`), built from the config when the tracking ref
    /// has not been fetched yet.
    pub fn display_upstream(&self) -> String {
        if !self.upstream.is_empty() {
            return self.upstream.clone();
        }
        if !self.remote.is_empty() {
            let branch = self.merge_branch();
            if branch.is_empty() {
                self.remote.clone()
            } else {
                format!("{}/{}", self.remote, branch)
            }
        } else {
            String::new()
        }
    }
}

/// Lists local branches with their upstream tracking config, in ref-name order.
pub fn list_branch_tracking(root: &Path) -> Vec<BranchTrack> {
    let out = crate::repo::git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname:short)%09%(upstream:short)%09%(upstream:remotename)%09%(upstream:remoteref)%09%(HEAD)",
            "refs/heads",
        ],
    )
    .unwrap_or_default();
    let mut branches = Vec::new();
    for line in out.lines() {
        let mut parts = line.split('\t');
        let name = parts.next().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let upstream = parts.next().unwrap_or("").trim().to_string();
        let remote = parts.next().unwrap_or("").trim().to_string();
        let merge = parts.next().unwrap_or("").trim().to_string();
        let head = parts.next().unwrap_or("").trim();
        branches.push(BranchTrack {
            name: name.to_string(),
            upstream,
            remote,
            merge,
            is_head: head == "*",
        });
    }
    branches
}

/// Remote-tracking branch short names (`origin/main`, ...), skipping symbolic `*/HEAD` refs.
pub fn list_remote_branches(root: &Path) -> Vec<String> {
    let out = crate::repo::git(
        root,
        &["for-each-ref", "--format=%(refname:short)", "refs/remotes"],
    )
    .unwrap_or_default();
    let mut branches: Vec<String> = out
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.ends_with("/HEAD") && *name != "HEAD")
        .map(str::to_string)
        .collect();
    branches.sort();
    branches.dedup();
    branches
}

/// Validates a remote branch name passed to `set_branch_upstream`.
fn validate_remote_branch(root: &Path, remote_branch: &str) -> Result<(), String> {
    if remote_branch.is_empty() {
        return Err("请选择要跟踪的远程分支".to_string());
    }
    if remote_branch.starts_with('-')
        || remote_branch.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("远程分支名不能包含空白、换行或以 - 开头".to_string());
    }
    crate::repo::git(root, &["check-ref-format", &format!("refs/heads/{remote_branch}")])
        .map_err(|_| format!("远程分支名不合法：{remote_branch}"))?;
    Ok(())
}

/// Sets `branch.<name>.remote` and `branch.<name>.merge` in this repository's config only.
///
/// Writing the two keys directly (instead of `git branch --set-upstream-to`) also works for a
/// remote branch that has not been fetched yet: the next `git push -u` / `git fetch` creates
/// the remote-tracking ref. Global and system config are never touched.
pub fn set_branch_upstream(
    root: &Path,
    branch: &str,
    remote: &str,
    remote_branch: &str,
) -> Result<(), String> {
    let branch = branch.trim();
    let remote = remote.trim();
    let remote_branch = remote_branch.trim();
    if branch.is_empty() {
        return Err("本地分支名不能为空".to_string());
    }
    if remote.is_empty() {
        return Err("请选择远程（remote）；如果还没有远程，请先在「远程地址」中添加".to_string());
    }
    let branches = crate::repo::git(root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .unwrap_or_default();
    if !branches.lines().any(|name| name.trim() == branch) {
        return Err(format!("本地分支 {branch} 不存在"));
    }
    let remotes = list_remotes(root);
    if !remotes.iter().any(|(name, _)| name == remote) {
        return Err(format!("远程 {remote} 不存在，请先在「远程地址」中添加"));
    }
    validate_remote_branch(root, remote_branch)?;
    crate::repo::git(root, &["config", &format!("branch.{branch}.remote"), remote])?;
    crate::repo::git(
        root,
        &[
            "config",
            &format!("branch.{branch}.merge"),
            &format!("refs/heads/{remote_branch}"),
        ],
    )?;
    Ok(())
}

/// Clears the upstream tracking config of one local branch (`git branch --unset-upstream`).
/// Clearing a branch without an upstream is a no-op, matching "already cleared".
pub fn unset_branch_upstream(root: &Path, branch: &str) -> Result<(), String> {
    let has_upstream = list_branch_tracking(root)
        .into_iter()
        .find(|item| item.name == branch)
        .map(|item| item.has_upstream())
        .unwrap_or(false);
    if !has_upstream {
        return Ok(());
    }
    crate::repo::git(root, &["branch", "--unset-upstream", branch])?;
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

    #[test]
    fn branch_upstream_can_be_set_read_back_and_cleared_per_branch() {
        let dir = std::env::temp_dir().join(format!(
            "ggs_branch_up_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        crate::repo::git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        crate::repo::git(
            &dir,
            &["-c", "user.name=Test", "-c", "user.email=t@example.com", "commit", "-q", "--allow-empty", "-m", "init"],
        )
        .unwrap();
        crate::repo::git(&dir, &["branch", "feature/login"]).unwrap();
        add_remote(&dir, "origin", "https://example.com/owner/repo.git").unwrap();

        // Without a fetched tracking ref the config still records the upstream.
        set_branch_upstream(&dir, "main", "origin", "main").unwrap();
        set_branch_upstream(&dir, "feature/login", "origin", "develop").unwrap();
        let tracks = list_branch_tracking(&dir);
        let main = tracks.iter().find(|item| item.name == "main").unwrap();
        assert!(main.has_upstream());
        assert!(main.is_head);
        assert_eq!(main.remote, "origin");
        assert_eq!(main.merge, "refs/heads/main");
        assert_eq!(main.merge_branch(), "main");
        assert!(!main.display_upstream().is_empty());
        let feature = tracks.iter().find(|item| item.name == "feature/login").unwrap();
        assert_eq!(feature.remote, "origin");
        assert_eq!(feature.merge_branch(), "develop");

        // Once the remote-tracking ref exists the short upstream name is available.
        crate::repo::git(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        crate::repo::git(&dir, &["update-ref", "refs/remotes/origin/develop", "HEAD"]).unwrap();
        let tracks = list_branch_tracking(&dir);
        let main = tracks.iter().find(|item| item.name == "main").unwrap();
        assert_eq!(main.display_upstream(), "origin/main");
        assert_eq!(main.merge_branch(), "main");
        let remote_branches = list_remote_branches(&dir);
        assert!(remote_branches.contains(&"origin/main".to_string()));
        assert!(remote_branches.contains(&"origin/develop".to_string()));

        // Invalid input is rejected without touching other branches.
        assert!(set_branch_upstream(&dir, "missing", "origin", "main").is_err());
        assert!(set_branch_upstream(&dir, "main", "nope", "main").is_err());
        assert!(set_branch_upstream(&dir, "main", "origin", "").is_err());
        assert!(set_branch_upstream(&dir, "main", "origin", "-bad").is_err());
        assert!(set_branch_upstream(&dir, "main", "origin", "a b").is_err());

        unset_branch_upstream(&dir, "main").unwrap();
        let tracks = list_branch_tracking(&dir);
        let main = tracks.iter().find(|item| item.name == "main").unwrap();
        assert!(!main.has_upstream());
        assert_eq!(main.remote, "");
        assert_eq!(main.merge, "");
        // Clearing again and clearing an unset branch are no-ops.
        unset_branch_upstream(&dir, "main").unwrap();
        unset_branch_upstream(&dir, "feature/login").unwrap();
        let still = list_branch_tracking(&dir);
        assert!(!still.iter().any(|item| item.name == "feature/login" && item.has_upstream()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repo_local_identity_write_leaves_global_config_untouched() {
        let dir = std::env::temp_dir().join(format!(
            "ggs_scope_global_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        crate::repo::git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        let global_name_before = get_identity_scoped(&dir, "user.name", true);
        let global_email_before = get_identity_scoped(&dir, "user.email", true);
        set_identity(&dir, "user.name", "Repo Only", false).unwrap();
        set_identity(&dir, "user.email", "repo-only@example.com", false).unwrap();
        assert_eq!(get_identity_scoped(&dir, "user.name", false), "Repo Only");
        // Global values are exactly what they were before the local write.
        assert_eq!(get_identity_scoped(&dir, "user.name", true), global_name_before);
        assert_eq!(get_identity_scoped(&dir, "user.email", true), global_email_before);
        // Clearing the local override restores the global fallback.
        unset_identity(&dir, "user.name", false).unwrap();
        unset_identity(&dir, "user.email", false).unwrap();
        assert_eq!(get_identity(&dir, "user.name"), global_name_before);
        assert_eq!(get_identity(&dir, "user.email"), global_email_before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn proxy_url_normalization_accepts_bare_host_port_and_socks() {
        assert_eq!(
            normalize_proxy_url("127.0.0.1:7890").unwrap(),
            "http://127.0.0.1:7890"
        );
        assert_eq!(
            normalize_proxy_url(" socks5://127.0.0.1:1080 ").unwrap(),
            "socks5://127.0.0.1:1080"
        );
        assert_eq!(
            normalize_proxy_url("HTTP://127.0.0.1:8080").unwrap(),
            "HTTP://127.0.0.1:8080"
        );
        assert_eq!(normalize_proxy_url("   ").unwrap(), "");
        assert!(normalize_proxy_url("ftp://127.0.0.1:21").is_err());
        assert!(normalize_proxy_url("http://127.0.0.1:7890/extra").is_err());
        assert!(normalize_proxy_url("http://127.0.0.1 7890").is_err());
    }

    #[test]
    fn windows_proxy_server_value_is_parsed_conservatively() {
        assert_eq!(
            parse_windows_proxy_server("127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7891;socks=127.0.0.1:1080")
                .as_deref(),
            Some("http://127.0.0.1:7891")
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:7890;socks=127.0.0.1:1080").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        // SOCKS-only or empty values are ignored instead of guessing a scheme.
        assert_eq!(parse_windows_proxy_server("socks=127.0.0.1:1080"), None);
        assert_eq!(parse_windows_proxy_server(""), None);
        assert_eq!(parse_windows_proxy_server("ftp=127.0.0.1:21"), None);
    }

    #[test]
    fn windows_system_proxy_returns_a_usable_url_when_configured() {
        if let Some(proxy) = windows_system_proxy() {
            assert!(
                proxy.starts_with("http://") || proxy.starts_with("https://"),
                "unexpected proxy value: {proxy}"
            );
        }
    }
}
