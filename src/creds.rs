//! 凭据对话框使用的 SSH 密钥、凭据助手、身份配置、远程地址与网络代理辅助函数
//!
//! 这里不保存任何密钥内容：SSH 密钥留在 `~/.ssh`，HTTPS 凭据交给 git 自己的凭据助手
//! 应用只在自身配置中记住选定的 SSH 密钥路径，并通过 `GIT_SSH_COMMAND` 传给网络操作

use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug)]
pub struct SshKey {
    pub name: String,
    pub path: PathBuf,
    /// 公钥首段给出的密钥类型（如 ssh-ed25519）
    pub kind: String,
    pub public_key: String,
}

/// 定位用户的 SSH 目录 `~/.ssh`
///
/// # 返回值
/// 目录路径，找不到用户主目录时返回 None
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

/// 列出 `~/.ssh` 中的密钥对：存在对应私钥文件的每个 `*.pub`
///
/// # 返回值
/// 按名称排序的密钥列表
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

/// 通过 `ssh-keygen` 在 `~/.ssh/<name>` 生成无口令的 ed25519 密钥对
///
/// # 参数
/// - `name`：密钥文件名
/// - `comment`：公钥注释，留空使用 git-graph-studio
///
/// # 返回值
/// 新生成的密钥信息，失败返回中文错误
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

/// 生成强制 ssh 只使用指定密钥的 `GIT_SSH_COMMAND`
///
/// # 参数
/// - `key`：私钥路径，None 表示使用默认 ssh 配置
///
/// # 返回值
/// 环境变量值，未指定密钥时返回 None
pub fn ssh_command_for(key: Option<&Path>) -> Option<String> {
    let key = key?;
    let path = key.display().to_string().replace('\\', "/");
    Some(format!("ssh -i \"{path}\" -o IdentitiesOnly=yes"))
}

/// 用 `ssh -T` 测试到指定主机的连接，可选指定密钥
///
/// # 参数
/// - `host`：主机名，可带 user@ 前缀
/// - `key`：私钥路径
///
/// # 返回值
/// 中文测试结果文本
///
/// # 说明
/// 该函数会同步等待连接完成，调用方应放到后台线程执行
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
                format!("{}{}", if ok { "连接成功：\n" } else { "连接失败：\n" }, combined)
            }
        }
        Err(error) => format!("无法执行 ssh（随 Git for Windows 一起安装）：{error}"),
    }
}

/// 在 HTTPS 与 SSH 形式的远程地址之间互转
///
/// # 参数
/// - `url`：远程地址
///
/// # 返回值
/// 转换后的地址，无法识别地址形态时返回 None
///
/// # 说明
/// GitLab 子组路径（host/group/sub/repo）完整保留
pub fn toggle_remote_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    // https://host/path 或 http://host/path
    if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        let (authority, path) = rest.split_once('/')?;
        // 去掉可能存在的用户信息（user:token@host）
        let host = authority.rsplit('@').next().unwrap_or(authority);
        // scp 风格形式不含端口，去掉端口；ssh:// 形式保留端口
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
    // scp 风格：[git@]host:path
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

/// 读取全局 git 配置（`--global --get`）中的一个键
///
/// # 参数
/// - `root`：仓库目录，供 git 命令定位上下文
/// - `key`：配置键名
///
/// # 返回值
/// 配置值，未设置时返回空字符串
pub fn get_global_config(root: &Path, key: &str) -> String {
    crate::repo::git(root, &["config", "--global", "--get", key])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// 写入或清除（value 为空时）本仓库 `--local` git 配置中的一个键
///
/// # 参数
/// - `root`：仓库目录
/// - `key`：配置键名
/// - `value`：配置值，空字符串表示清除
///
/// # 返回值
/// 写入结果
fn set_local_config(root: &Path, key: &str, value: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty() {
        let _ = crate::repo::git(root, &["config", "--local", "--unset-all", key]);
        return Ok(());
    }
    crate::repo::git(root, &["config", "--local", key, value])?;
    Ok(())
}

/// 规范化代理地址：接受带协议地址或裸 `host:port`（自动补 http://）
///
/// # 参数
/// - `input`：用户输入的代理地址，空字符串表示清除代理
///
/// # 返回值
/// 规范化后的代理地址，不合法时返回中文错误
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

/// 读取全局 git 配置中的当前代理
///
/// # 参数
/// - `root`：仓库目录
///
/// # 返回值
/// 优先 http.proxy，未设置时回退 https.proxy
pub fn global_proxy(root: &Path) -> String {
    let http = get_global_config(root, "http.proxy");
    if !http.is_empty() {
        http
    } else {
        get_global_config(root, "https.proxy")
    }
}

/// 从 Windows 注册表 ProxyServer 值中提取 HTTP 代理地址
///
/// # 参数
/// - `raw`：注册表原始值
///
/// # 返回值
/// 代理 URL，无法提取时返回 None
///
/// # 说明
/// 支持裸 host:port 与分协议列表（优先 https、其次 http），仅含 SOCKS 的条目直接忽略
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

/// 读取 Windows 系统（WinINET）代理配置作为网络操作的回退
///
/// # 返回值
/// 系统代理 URL，未启用或读取失败时返回 None
///
/// # 说明
/// 仅在 git 配置与环境变量都没有代理时使用；Git for Windows 自身不读取系统代理，
/// 桌面直接启动时可能因此出现 Connection was reset
#[cfg(windows)]
pub fn windows_system_proxy() -> Option<String> {
    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_READ: u32 = 0x2001_9;
    const REG_SZ: u32 = 1;
    const REG_DWORD: u32 = 4;
    const ERROR_SUCCESS: i32 = 0;

    #[link(name = "advapi32")]
    extern "system" {
        /// 打开注册表键（Win32 API）
        fn RegOpenKeyExW(
            hkey: isize,
            subkey: *const u16,
            options: u32,
            sam: u32,
            result: *mut isize,
        ) -> i32;
        /// 查询注册表值（Win32 API）
        fn RegQueryValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: *mut u32,
            ty: *mut u32,
            data: *mut u8,
            len: *mut u32,
        ) -> i32;
        /// 关闭注册表键（Win32 API）
        fn RegCloseKey(hkey: isize) -> i32;
    }

    /// 把字符串编码为 NUL 结尾的 UTF-16 宽字符串
    ///
    /// # 参数
    /// - `text`：原始文本
    ///
    /// # 返回值
    /// 含结尾 0 的 UTF-16 码元列表
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut key: isize = 0;
    // SAFETY: 合法的 NUL 结尾宽字符串，且句柄输出指针可写
    let status =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut key) };
    if status != ERROR_SUCCESS {
        return None;
    }
    let mut enabled: u32 = 0;
    let mut ty: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let enable_name = wide("ProxyEnable");
    // SAFETY: 把 REG_DWORD 读入 u32 大小的缓冲区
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
        // SAFETY: 数据指针传 NULL，只查询所需字节长度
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
            // SAFETY: 缓冲区大小来自上面的长度查询，并额外留出终止符余量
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
    // SAFETY: key 来自成功的 RegOpenKeyExW，并且只关闭一次
    unsafe {
        RegCloseKey(key);
    }
    if enable_ok && enabled != 0 {
        parse_windows_proxy_server(&server)
    } else {
        None
    }
}

/// 非 Windows 平台没有系统代理回退，始终返回 None
#[cfg(not(windows))]
pub fn windows_system_proxy() -> Option<String> {
    None
}

/// 读取本仓库 `--local` 配置的 `http.proxy` 或 `https.proxy`
///
/// # 参数
/// - `root`：仓库目录
///
/// # 返回值
/// 本仓库配置的代理地址，未设置时返回空字符串
pub fn local_proxy(root: &Path) -> String {
    let read = |key: &str| {
        crate::repo::git(root, &["config", "--local", "--get", key])
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    let http = read("http.proxy");
    if !http.is_empty() {
        http
    } else {
        read("https.proxy")
    }
}

/// 保存或清除本仓库 `--local` git 配置中的网络代理
///
/// # 参数
/// - `root`：仓库目录
/// - `input`：代理地址，空字符串表示清除
///
/// # 返回值
/// 规范化后的代理地址
///
/// # 说明
/// http.proxy 会同时作用于 HTTP 与 HTTPS 远程，两个键只写入当前仓库 .git/config
pub fn set_local_proxy(root: &Path, input: &str) -> Result<String, String> {
    let value = normalize_proxy_url(input)?;
    set_local_config(root, "http.proxy", &value)?;
    set_local_config(root, "https.proxy", &value)?;
    Ok(value)
}

/// 读取全局 `credential.helper`，仅作只读参考展示
///
/// # 参数
/// - `root`：仓库目录
///
/// # 返回值
/// 凭据助手值，未设置时返回空字符串
pub fn global_credential_helper(root: &Path) -> String {
    get_global_config(root, "credential.helper")
}

/// 读取本仓库 `--local` 配置的 `credential.helper`
///
/// # 参数
/// - `root`：仓库目录
///
/// # 返回值
/// 本仓库凭据助手值，未设置时返回空字符串
pub fn local_credential_helper(root: &Path) -> String {
    crate::repo::git(root, &["config", "--local", "--get", "credential.helper"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// 写入或清除（value 为空时）本仓库 `--local` 的 `credential.helper`
///
/// # 参数
/// - `root`：仓库目录
/// - `value`：凭据助手值
///
/// # 返回值
/// 写入结果
pub fn set_local_credential_helper(root: &Path, value: &str) -> Result<(), String> {
    set_local_config(root, "credential.helper", value)
}

/// 读取身份键（如 user.name）的生效值：本仓库配置优先，回退全局
///
/// # 参数
/// - `root`：仓库目录
/// - `key`：配置键名
///
/// # 返回值
/// 生效值，未设置时返回空字符串
pub fn get_identity(root: &Path, key: &str) -> String {
    crate::repo::git(root, &["config", "--get", key])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// 只读取单个作用域中的身份键，不做回退
///
/// # 参数
/// - `root`：仓库目录
/// - `key`：配置键名
/// - `global`：为 true 读 `--global`，否则读 `--local`
///
/// # 返回值
/// 该作用域中的值，未设置时返回空字符串
pub fn get_identity_scoped(root: &Path, key: &str, global: bool) -> String {
    let scope = if global { "--global" } else { "--local" };
    crate::repo::git(root, &["config", scope, "--get", key])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// 把身份键写入本仓库或全局 git 配置
///
/// # 参数
/// - `root`：仓库目录
/// - `key`：配置键名
/// - `value`：配置值
/// - `global`：为 true 写全局，否则只写本仓库
///
/// # 返回值
/// 写入结果
pub fn set_identity(root: &Path, key: &str, value: &str, global: bool) -> Result<(), String> {
    let scope = if global { "--global" } else { "--local" };
    crate::repo::git(root, &["config", scope, key, value.trim()])?;
    Ok(())
}

/// 从单个作用域中移除身份键
///
/// # 参数
/// - `root`：仓库目录
/// - `key`：配置键名
/// - `global`：为 true 清除全局，否则只清除本仓库覆盖
///
/// # 返回值
/// 处理结果
///
/// # 说明
/// 键本来就不存在时视为已清除，便于本仓库清除后自动回退全局
pub fn unset_identity(root: &Path, key: &str, global: bool) -> Result<(), String> {
    if get_identity_scoped(root, key, global).is_empty() {
        return Ok(());
    }
    let scope = if global { "--global" } else { "--local" };
    crate::repo::git(root, &["config", scope, "--unset-all", key])?;
    Ok(())
}

/// 列出远程名称及其当前 fetch 地址
///
/// # 参数
/// - `root`：仓库目录
///
/// # 返回值
/// (远程名, 地址) 列表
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

/// 按 git 远程命名规则校验远程昵称
///
/// # 参数
/// - `name`：远程名称
///
/// # 返回值
/// 合法返回 Ok，否则返回中文错误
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

/// 校验对话框中输入的远程地址
///
/// # 参数
/// - `url`：远程地址或路径
///
/// # 返回值
/// 合法返回 Ok，否则返回中文错误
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

/// 新增远程（`git remote add <name> <url>`）
///
/// # 参数
/// - `root`：仓库目录
/// - `name`：远程名称
/// - `url`：远程地址
///
/// # 返回值
/// 操作结果，同名远程已存在时返回提示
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

/// 修改已有远程的地址（`git remote set-url <name> <url>`）
///
/// # 参数
/// - `root`：仓库目录
/// - `name`：远程名称
/// - `url`：新地址
///
/// # 返回值
/// 操作结果
pub fn set_remote_url(root: &Path, name: &str, url: &str) -> Result<(), String> {
    let url = url.trim();
    validate_remote_url(url)?;
    crate::repo::git(root, &["remote", "set-url", name, url])?;
    Ok(())
}

/// 删除远程（`git remote remove <name>`），其远程跟踪分支一并删除
///
/// # 参数
/// - `root`：仓库目录
/// - `name`：远程名称
///
/// # 返回值
/// 操作结果
pub fn remove_remote(root: &Path, name: &str) -> Result<(), String> {
    crate::repo::git(root, &["remote", "remove", name])?;
    Ok(())
}

/// 一个本地分支的上游跟踪配置（branch.<name>.remote 与 .merge）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchTrack {
    pub name: String,
    /// 简短上游引用（如 origin/main），未设置或尚未拉取时为空
    pub upstream: String,
    /// branch.<name>.remote，未设置时为空
    pub remote: String,
    /// branch.<name>.merge（如 refs/heads/main），未设置时为空
    pub merge: String,
    pub is_head: bool,
}

impl BranchTrack {
    /// 是否已配置上游，即使远程跟踪引用尚不存在也算已配置
    ///
    /// # 返回值
    /// 配置了 remote 或存在上游引用时返回 true
    pub fn has_upstream(&self) -> bool {
        !self.remote.is_empty() || !self.upstream.is_empty()
    }

    /// 取去掉 `refs/heads/` 前缀的远程分支名
    ///
    /// # 返回值
    /// 远程分支名
    pub fn merge_branch(&self) -> String {
        self.merge
            .strip_prefix("refs/heads/")
            .unwrap_or(&self.merge)
            .to_string()
    }

    /// 生成可读的上游名（如 origin/main），按配置拼接
    ///
    /// # 返回值
    /// 上游显示文本，未设置上游时返回空字符串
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

/// 列出本地分支及其上游跟踪配置，按引用名顺序排列
///
/// # 参数
/// - `root`：仓库目录
///
/// # 返回值
/// 分支跟踪信息列表
pub fn list_branch_tracking(root: &Path) -> Vec<BranchTrack> {
    // 不用 %(refname:short)：当本地分支名与远程名同名时 git 消歧会返回 heads/<name>
    let out = crate::repo::git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname)%09%(upstream)%09%(upstream:remotename)%09%(upstream:remoteref)%09%(HEAD)",
            "refs/heads",
        ],
    )
    .unwrap_or_default();
    let mut branches = Vec::new();
    for line in out.lines() {
        let mut parts = line.split('\t');
        let full_name = parts.next().unwrap_or("").trim();
        let name = full_name.strip_prefix("refs/heads/").unwrap_or(full_name);
        if name.is_empty() {
            continue;
        }
        let full_upstream = parts.next().unwrap_or("").trim();
        let upstream = full_upstream
            .strip_prefix("refs/remotes/")
            .or_else(|| full_upstream.strip_prefix("refs/heads/"))
            .unwrap_or(full_upstream)
            .to_string();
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

/// 列出远程跟踪分支短名（如 origin/main），跳过以 /HEAD 结尾的符号引用
///
/// # 参数
/// - `root`：仓库目录
///
/// # 返回值
/// 排序去重后的分支名列表
pub fn list_remote_branches(root: &Path) -> Vec<String> {
    let out = crate::repo::git(
        root,
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
    )
    .unwrap_or_default();
    let mut branches: Vec<String> = out
        .lines()
        .filter_map(|line| line.trim().strip_prefix("refs/remotes/"))
        .filter(|name| !name.is_empty() && !name.ends_with("/HEAD") && *name != "HEAD")
        .map(str::to_string)
        .collect();
    branches.sort();
    branches.dedup();
    branches
}

/// 读取指定远程 `HEAD` 符号引用指向的默认远程分支短名（如 `main`）
///
/// # 参数
/// - `root`：仓库目录
/// - `remote`：远程名
///
/// # 返回值
/// 远程默认分支短名，未记录 `refs/remotes/<remote>/HEAD` 时返回空字符串
pub fn remote_head_branch(root: &Path, remote: &str) -> String {
    if remote.trim().is_empty() {
        return String::new();
    }
    let target = crate::repo::git(root, &["symbolic-ref", &format!("refs/remotes/{remote}/HEAD")])
        .unwrap_or_default();
    let full = target.trim();
    let prefix = format!("refs/remotes/{remote}/");
    full.strip_prefix(&prefix).unwrap_or("").to_string()
}

/// 校验传给 `set_branch_upstream` 的远程分支名
///
/// # 参数
/// - `root`：仓库目录
/// - `remote_branch`：远程分支名
///
/// # 返回值
/// 合法返回 Ok，否则返回中文错误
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

/// 只在本仓库配置中设置 `branch.<name>.remote` 与 `branch.<name>.merge`
///
/// # 参数
/// - `root`：仓库目录
/// - `branch`：本地分支名
/// - `remote`：远程名
/// - `remote_branch`：远程分支名
///
/// # 返回值
/// 操作结果
///
/// # 说明
/// 直接写两个键而不调用 git branch --set-upstream-to，使尚未拉取的远程分支也能先保存，
/// 下次 push -u 或 fetch 时自动建立远程跟踪引用；不会改动全局与系统配置
pub fn set_branch_upstream(
    root: &Path,
    branch: &str,
    remote: &str,
    remote_branch: &str,
) -> Result<(), String> {
    let branch = branch.trim();
    let remote = remote.trim();
    let remote_branch = remote_branch.trim();
    if branch.is_empty() || branch.starts_with('-') {
        return Err("本地分支名不合法".to_string());
    }
    crate::repo::git(root, &["check-ref-format", &format!("refs/heads/{branch}")])
        .map_err(|_| format!("本地分支名不合法：{branch}"))?;
    if remote.is_empty() {
        return Err("请选择远程（remote）；如果还没有远程，请先在「远程地址」中添加".to_string());
    }
    let branches = crate::repo::git(root, &["for-each-ref", "--format=%(refname)", "refs/heads"])
        .unwrap_or_default();
    if !branches
        .lines()
        .filter_map(|line| line.trim().strip_prefix("refs/heads/"))
        .any(|name| name == branch)
    {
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

/// 清除一个本地分支的上游跟踪配置（`git branch --unset-upstream`）
///
/// # 参数
/// - `root`：仓库目录
/// - `branch`：本地分支名
///
/// # 返回值
/// 操作结果，未设置上游的分支视为无操作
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

    /// 验证 HTTPS 与 SSH 远程地址互转的往返一致性、端口与 GitLab 子组保留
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
        // 本地路径与未知协议保持原样
        assert_eq!(toggle_remote_url("/repos/local.git"), None);
        assert_eq!(toggle_remote_url("file:///repos/local.git"), None);
        assert_eq!(toggle_remote_url(""), None);
    }

    /// 验证 GIT_SSH_COMMAND 使用正斜杠路径并加引号包裹
    #[test]
    fn ssh_command_quotes_key_path_with_forward_slashes() {
        let command = ssh_command_for(Some(Path::new("C:\\Users\\user\\.ssh\\id_ed25519"))).unwrap();
        assert_eq!(
            command,
            "ssh -i \"C:/Users/user/.ssh/id_ed25519\" -o IdentitiesOnly=yes"
        );
        assert!(ssh_command_for(None).is_none());
    }

    /// 验证本仓库身份与全局凭据助手可独立读写并在清除后回退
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

    /// 验证分作用域身份支持本仓库覆盖、清除回退与写入全局不影响本仓库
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
        // 没有本仓库覆盖时，生效值回退到全局配置
        assert_eq!(
            get_identity(&dir, "user.name"),
            get_identity_scoped(&dir, "user.name", true)
        );
        // 清除本来就不存在的键视为无操作
        unset_identity(&dir, "user.name", false).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证远程依次新增、修改地址、拒绝重名与删除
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

    /// 验证本地分支名与远程名相同时分支列表与上游配置仍写真实分支名
    #[test]
    fn branch_name_same_as_remote_still_uses_unambiguous_refname() {
        let dir = std::env::temp_dir().join(format!(
            "ggs_same_name_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        crate::repo::git(&dir, &["init", "-q", "-b", "master"]).unwrap();
        crate::repo::git(
            &dir,
            &["-c", "user.name=Test", "-c", "user.email=t@example.com", "commit", "-q", "--allow-empty", "-m", "init"],
        )
        .unwrap();
        add_remote(&dir, "web", "https://example.com/owner/monitor.git").unwrap();
        crate::repo::git(&dir, &["branch", "-m", "master", "web"]).unwrap();

        crate::repo::git(&dir, &["update-ref", "refs/remotes/web/main", "HEAD"]).unwrap();
        crate::repo::git(&dir, &["symbolic-ref", "refs/remotes/web/HEAD", "refs/remotes/web/main"]).unwrap();

        // 确认测试前提成立：git 的 refname:short 在此场景确实返回 heads/web
        let short = crate::repo::git(
            &dir,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )
        .unwrap();
        assert_eq!(short.trim(), "heads/web");

        set_branch_upstream(&dir, "web", "web", "main").unwrap();
        assert_eq!(
            crate::repo::git(&dir, &["config", "--local", "--get", "branch.web.remote"]).unwrap().trim(),
            "web"
        );
        assert_eq!(
            crate::repo::git(&dir, &["config", "--local", "--get", "branch.web.merge"]).unwrap().trim(),
            "refs/heads/main"
        );
        assert!(crate::repo::git(&dir, &["config", "--local", "--get", "branch.heads/web.remote"]).is_err());

        let tracks = list_branch_tracking(&dir);
        let track = tracks.iter().find(|item| item.name == "web").expect("应存在名为 web 的分支");
        assert_eq!(track.display_upstream(), "web/main");
        assert!(!tracks.iter().any(|item| item.name == "heads/web"));
        assert_eq!(list_remote_branches(&dir), vec!["web/main".to_string()]);
        assert!(set_branch_upstream(&dir, "heads/web", "web", "main").is_err());
        assert!(set_branch_upstream(&dir, "bad name", "web", "main").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证本地分支上游可设置、读回、拒绝非法输入并按分支清除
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

        // 即使尚未拉取跟踪引用，配置里仍会记录上游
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

        // 远程跟踪引用存在后即可显示简短的上游名
        crate::repo::git(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        crate::repo::git(&dir, &["update-ref", "refs/remotes/origin/develop", "HEAD"]).unwrap();
        let tracks = list_branch_tracking(&dir);
        let main = tracks.iter().find(|item| item.name == "main").unwrap();
        assert_eq!(main.display_upstream(), "origin/main");
        assert_eq!(main.merge_branch(), "main");
        let remote_branches = list_remote_branches(&dir);
        assert!(remote_branches.contains(&"origin/main".to_string()));
        assert!(remote_branches.contains(&"origin/develop".to_string()));

        // 非法输入被拒绝，不影响其他分支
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
        // 再次清除以及清除未设置上游的分支都视为无操作
        unset_branch_upstream(&dir, "main").unwrap();
        unset_branch_upstream(&dir, "feature/login").unwrap();
        let still = list_branch_tracking(&dir);
        assert!(!still.iter().any(|item| item.name == "feature/login" && item.has_upstream()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证写本仓库身份不会改动全局配置，清除覆盖后恢复全局回退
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
        // 全局配置值与写入前完全一致
        assert_eq!(get_identity_scoped(&dir, "user.name", true), global_name_before);
        assert_eq!(get_identity_scoped(&dir, "user.email", true), global_email_before);
        // 清除本仓库覆盖后恢复全局回退值
        unset_identity(&dir, "user.name", false).unwrap();
        unset_identity(&dir, "user.email", false).unwrap();
        assert_eq!(get_identity(&dir, "user.name"), global_name_before);
        assert_eq!(get_identity(&dir, "user.email"), global_email_before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验证代理地址规范化接受裸 host:port 与 socks 并拒绝非法格式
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

    /// 验证 Windows ProxyServer 文本保守解析：优先 https，忽略仅 socks 与空值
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
        // 仅 SOCKS 或空值直接忽略，不猜测协议
        assert_eq!(parse_windows_proxy_server("socks=127.0.0.1:1080"), None);
        assert_eq!(parse_windows_proxy_server(""), None);
        assert_eq!(parse_windows_proxy_server("ftp=127.0.0.1:21"), None);
    }

    /// 验证本机启用系统代理时能解析出可用的 http 代理地址
    #[test]
    fn windows_system_proxy_returns_a_usable_url_when_configured() {
        if let Some(proxy) = windows_system_proxy() {
            assert!(
                proxy.starts_with("http://") || proxy.starts_with("https://"),
                "unexpected proxy value: {proxy}"
            );
        }
    }

    /// 验证凭据助手与代理只写入本仓库 --local 配置，不改动全局配置
    #[test]
    fn local_helper_and_proxy_stay_in_repo_config() {
        let dir = std::env::temp_dir().join(format!(
            "ggs_local_cfg_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        crate::repo::git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        let global_helper_before = global_credential_helper(&dir);
        let global_proxy_before = global_proxy(&dir);

        set_local_credential_helper(&dir, "cache --timeout=600").unwrap();
        assert_eq!(local_credential_helper(&dir), "cache --timeout=600");
        set_local_credential_helper(&dir, "").unwrap();
        assert!(local_credential_helper(&dir).is_empty());
        assert_eq!(global_credential_helper(&dir), global_helper_before);

        set_local_proxy(&dir, "127.0.0.1:7890").unwrap();
        assert_eq!(local_proxy(&dir), "http://127.0.0.1:7890");
        set_local_proxy(&dir, "").unwrap();
        assert!(local_proxy(&dir).is_empty());
        assert_eq!(global_proxy(&dir), global_proxy_before);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
