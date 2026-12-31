//! Git 命令输出在界面展示前的中文翻译与摘要工具
//! 内部逻辑解析始终使用英文原文，本模块只在 UI 展示文本时调用

/// 无变量常见整句翻译表，键不带末尾句号
const EXACT_MAP: &[(&str, &str)] = &[
    ("Please specify which branch you want to merge with", "请指定要合并的远程分支"),
    ("If you wish to set tracking information for this branch you can do so with", "如需为当前分支绑定上游跟踪分支，可执行以下命令"),
    ("Please commit your changes or stash them before you merge", "请先提交更改或用暂存保存本地修改后再合并"),
    ("Please commit your changes or stash them before you switch branches", "切换分支前请先提交更改或用暂存保存本地修改"),
    ("Please commit your changes or stash them before you rebase", "变基前请先提交更改或用暂存保存本地修改"),
    ("Please move or remove them before you merge", "请先移动或删除这些文件后再合并"),
    ("Please move or remove them before you switch branches", "请先移动或删除这些文件后再切换分支"),
    ("Please move or remove them before you rebase", "请先移动或删除这些文件后再变基"),
    ("Aborting", "操作已中止"),
    ("Automatic merge failed; fix conflicts and then commit the result", "自动合并失败，请解决冲突文件后提交合并结果"),
    ("Everything up-to-date", "远程已是最新，没有需要推送的内容"),
    ("Already up to date", "当前已是最新状态，无需合并"),
    ("Already up-to-date", "当前已是最新状态，无需合并"),
    ("Fast-forward", "快进合并完成"),
    ("No local changes to save", "当前没有需要暂存的本地更改"),
    ("nothing to commit, working tree clean", "工作区干净，没有需要提交的更改"),
    ("nothing to commit, working directory clean", "工作区干净，没有需要提交的更改"),
    ("nothing added to commit but untracked files present (use \"git add\" to track)", "没有已暂存的更改可提交（存在未跟踪文件，可先用添加功能纳入跟踪）"),
    ("cannot rebase: You have unstaged changes", "有未暂存的本地修改，无法变基；请先提交或暂存后再试"),
    ("Cannot rebase: You have unstaged changes", "有未暂存的本地修改，无法变基；请先提交或暂存后再试"),
    ("Committing is not possible because you have unmerged files", "存在未解决的冲突文件，请先解决冲突并标记已解决后再提交"),
    ("Merge is not possible because you have unmerged files", "存在未解决的冲突文件，请先解决冲突后再合并"),
    ("Pulling is not possible because you have unmerged files", "存在未解决的冲突文件，请先解决冲突后再拉取"),
    ("You have not concluded your merge (MERGE_HEAD exists)", "上一次合并尚未完成，请先完成合并提交或中止合并"),
    ("Not possible to fast-forward, aborting", "无法快进合并，操作已中止（本地与远程分支已分叉，请改用合并或变基方式重新拉取）"),
    ("Diverging branches can't be fast-forwarded, you need to either", "本地与远程分支已分叉，无法直接快进，请改用合并或变基方式重新拉取"),
    ("Updating files:", "正在更新工作区文件"),
    ("No such remote", "指定的远程仓库不存在，请到「仓库设置 → 远程地址」检查"),
    ("No configured push destination", "没有配置推送目标远程，请到「仓库设置 → 远程地址」添加远程仓库"),
    ("No such remote or branch", "找不到指定的远程仓库或远程分支"),
    ("The current branch has no upstream branch", "当前分支尚未绑定上游分支，请先设置上游分支"),
];

/// 提取两个标记之间的子串，不存在标记时返回 None
///
/// # 参数
/// - `s`：原始字符串
/// - `start`：起始标记（包含该标记之后）
/// - `end`：结束标记
///
/// # 返回值
/// 两个标记之间的子串
fn between<'a>(s: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(start).or_else(|| s.split_once(start).map(|(_, r)| r))?;
    rest.split_once(end).map(|(head, _)| head)
}

/// 从文本中提取所有单引号包裹的内容对
///
/// # 参数
/// - `s`：原始字符串
///
/// # 返回值
/// 单引号内文本列表
fn quoted_parts(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(start) = rest.find('\'') {
        let tail = &rest[start + 1..];
        let Some(end) = tail.find('\'') else { break };
        out.push(&tail[..end]);
        rest = &tail[end + 1..];
    }
    out
}

/// 去掉 fatal 与 error 前缀并 trim，返回剩余主体文本
///
/// # 参数
/// - `line`：单行输出
///
/// # 返回值
/// 去掉前缀后的核心文本
fn strip_error_prefix(line: &str) -> &str {
    let mut s = line.trim_start_matches(['\t', ' ']);
    loop {
        if let Some(rest) = s.strip_prefix("fatal: ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("error: ") {
            s = rest.trim_start();
        } else {
            break;
        }
    }
    s.trim()
}

/// 根据 stderr 内容给出中文行动建议，不命中时返回 None
///
/// # 参数
/// - `stderr`：git 原始英文错误输出
///
/// # 返回值
/// 对应类别的中文建议文本
pub fn advice_for(stderr: &str) -> Option<&'static str> {
    let lower = stderr.to_ascii_lowercase();
    const NETWORK: &[&str] = &[
        "connection was reset", "recv failure", "send failure", "failed to connect",
        "connection timed out", "operation timed out", "could not resolve host",
        "could not resolve proxy", "failed to receive handshake", "empty reply from server",
        "network is unreachable", "connection refused", "proxy connect", "ssl_connect",
        "ssl_error", "schannel: server closed abruptly", "server closed abruptly",
        "connect tunnel failed",
    ];
    if NETWORK.iter().any(|n| lower.contains(n)) {
        return Some("网络连接不畅。若直连远程服务器不稳定，可在工具栏右侧「仓库设置 → 网络代理」填写本机代理（如 http://127.0.0.1:7890），也可把远程地址转为 SSH 后重试");
    }
    const AUTH: &[&str] = &[
        "authentication failed", "could not read username", "could not read password",
        "permission denied", "returned error: 401", "returned error: 403",
        "returned error: 407", "support for password authentication was removed",
        "terminal prompts disabled", "invalid username or password", "invalid username or token",
    ];
    if AUTH.iter().any(|n| lower.contains(n)) {
        return Some("身份认证未通过。HTTPS 方式请使用访问令牌并在「仓库设置 → HTTPS 凭据」检查凭据助手；也可在「仓库设置 → SSH 密钥」配置私钥并把远程转为 SSH");
    }
    if lower.contains("non-fast-forward")
        || lower.contains("fetch first")
        || (lower.contains("rejected") && lower.contains("remote contains work"))
        || lower.contains("tip of your current branch is behind")
    {
        return Some("远程分支有本地没有的提交。若未改写本地历史，请先点「拉取」合并远程更新再推送；若已修改提交说明或变基改写了历史，确认无误后再使用强制推送");
    }
    if lower.contains("stale info") {
        return Some("本地记录的远程状态已过期，请先点「获取」更新远程信息后再决定是否强制推送");
    }
    None
}

/// 提取无跟踪信息模板中的当前分支名
///
/// # 参数
/// - `body`：包含上游跟踪报错的原始文本
///
/// # 返回值
/// 提取到的分支名，提取失败返回 None
fn extract_tracking_branch(body: &str) -> Option<&str> {
    for line in body.lines() {
        if let Some(idx) = line.find("--set-upstream-to=") {
            let tail = &line[idx..];
            return tail.split_whitespace().last().filter(|s| !s.is_empty());
        }
    }
    None
}

/// 翻译拉取无上游跟踪信息整段模板
///
/// # 参数
/// - `body`：完整原始文本
/// - `branch`：已提取的分支名
///
/// # 返回值
/// 替换后的中文多行文本
fn tracking_block_text(branch: &str) -> String {
    let safe = if branch.is_empty() { "<分支名>" } else { branch };
    let remote_branch = format!("origin/{safe}");
    format!(
        "当前分支「{safe}」尚未设置上游跟踪分支，无法确定从哪个远程分支拉取\n\n\
         解决方法（任选其一）：\n\
         1. 只拉取这一次，手动指定远程分支（远程名以仓库实际配置为准）：\n   git pull origin {safe}\n\
         2. 给当前分支绑定上游分支（推荐，以后直接点「拉取」即可）：\n   git branch --set-upstream-to={remote_branch} {safe}"
    )
}

/// 识别并整段翻译常见的多行固定提示块，未命中返回 None
///
/// # 参数
/// - `body`：去掉中文前缀后的原始文本
///
/// # 返回值
/// 整段中文翻译结果
fn try_block_templates(body: &str) -> Option<String> {
    if body.contains("There is no tracking information for the current branch") {
        let branch = extract_tracking_branch(body).unwrap_or("");
        return Some(tracking_block_text(branch));
    }
    if body.contains("Updates were rejected because the remote contains work that you do not")
        || body.contains("Updates were rejected because the tip of your current branch is behind")
    {
        return Some(
            "推送被拒绝：远程分支包含本地还没有的新提交（非快进更新）\n\
             请先点击「拉取」把远程更新合并到本地，解决可能的冲突后再推送；若本次报错是因为改写了提交说明或做了变基，且确认要用本地历史覆盖远程，可勾选强制推送后重试"
                .to_string(),
        );
    }
    if body.contains("Need to specify how to reconcile divergent branches")
        || body.contains("You have divergent branches and need to specify how to reconcile them")
        || body.contains("Pulling without specifying how to reconcile divergent branches is discouraged")
    {
        return Some(
            "本地分支与远程分支已产生分叉，且未指定采用合并还是变基方式拉取\n\
             请点击工具栏「拉取」下拉菜单，选择「拉取并合并（默认）」或「拉取并变基（保持直线历史）」后再试"
                .to_string(),
        );
    }
    if body.contains("You are in 'detached HEAD' state") {
        return Some(
            "当前处于分离 HEAD（游离提交）状态：正在直接查看某个提交，不在任何分支上\n\
             此时新建的提交不属于任何分支，切换分支后容易丢失。如需在此基础上修改代码，请先新建分支；若只是查看历史代码，看完后切回目标分支即可"
                .to_string(),
        );
    }
    None
}

/// 匹配分支、标签、引用与路径相关的单行规则
///
/// # 参数
/// - `core`：去掉 error/fatal 前缀的核心文本
///
/// # 返回值
/// 命中规则时返回中文文本
fn match_branch_ref(core: &str) -> Option<String> {
    let c = core.strip_suffix('.').unwrap_or(core);
    if let Some(p) = between(c, "pathspec '", "' did not match any file(s)") {
        return Some(format!("找不到分支、标签或文件：{p}"));
    }
    if let Some(p) = between(c, "pathspec '", "' did not match any files") {
        return Some(format!("找不到文件：{p}"));
    }
    if let Some(b) = between(c, "A branch named '", "' already exists") {
        return Some(format!("分支「{b}」已存在"));
    }
    if let Some(b) = between(c, "branch '", "' already exists") {
        return Some(format!("分支「{b}」已存在"));
    }
    if let Some(t) = between(c, "tag '", "' already exists") {
        return Some(format!("标签「{t}」已存在"));
    }
    if let Some(b) = between(c, "branch '", "' not found") {
        return Some(format!("找不到分支「{b}」"));
    }
    if let Some(r) = c.strip_prefix("couldn't find remote ref ") {
        return Some(format!("远程仓库中找不到该分支或引用：{r}"));
    }
    if let Some(r) = c.strip_prefix("invalid reference: ") {
        return Some(format!("无效的 Git 引用：{r}"));
    }
    if let Some(r) = between(c, "bad revision '", "'") {
        return Some(format!("找不到指定的提交或版本：{r}"));
    }
    if let Some(r) = between(c, "ambiguous argument '", "': unknown revision or path") {
        return Some(format!("无法识别的提交引用或文件路径：{r}（请检查名称是否正确）"));
    }
    if c.starts_with("Your branch is behind '") {
        let up = quoted_parts(c).first().copied().unwrap_or("上游分支");
        let n = between(c, " by ", " commit").unwrap_or("若干");
        return Some(format!("当前分支落后 {up} 共 {n} 个提交，可以快进更新"));
    }
    if c.starts_with("Your branch is ahead of '") {
        let up = quoted_parts(c).first().copied().unwrap_or("上游分支");
        let n = between(c, " by ", " commit").unwrap_or("若干");
        return Some(format!("当前分支领先 {up} 共 {n} 个提交，尚未推送"));
    }
    if c.starts_with("Your branch and '") && c.contains("have diverged") {
        let up = quoted_parts(c).first().copied().unwrap_or("上游分支");
        return Some(format!("当前分支与 {up} 已产生分叉（双方各有对方没有的提交）"));
    }
    if let Some(up) = c.strip_prefix("Your branch is up to date with '").and_then(|s| s.strip_suffix('.')) {
        return Some(format!("当前分支与上游分支 {up} 保持同步"));
    }
    None
}

/// 匹配冲突、本地修改覆盖与工作区状态的单行规则
///
/// # 参数
/// - `core`：去掉 error/fatal 前缀的核心文本
///
/// # 返回值
/// 命中规则时返回中文文本
fn match_worktree(core: &str) -> Option<String> {
    let c = core.strip_suffix('.').unwrap_or(core);
    if let Some(f) = c.strip_prefix("CONFLICT (content): Merge conflict in ") {
        return Some(format!("文件内容冲突：{f}"));
    }
    if c.starts_with("CONFLICT (modify/delete):") {
        let f = between(c, "(modify/delete): ", " deleted in")
            .or_else(|| between(c, "(modify/delete): ", " modified in"))
            .unwrap_or(c);
        return Some(format!("文件修改/删除冲突：{f}"));
    }
    if let Some(f) = c.strip_prefix("CONFLICT (add/add): Merge conflict in ") {
        return Some(format!("同名文件同时新增导致冲突：{f}"));
    }
    if c.starts_with("CONFLICT (") {
        if let Some(idx) = c.rfind(" in ") {
            return Some(format!("合并冲突：{}", &c[idx + 4..]));
        }
    }
    if let Some(f) = c.strip_prefix("Auto-merging ") {
        return Some(format!("正在自动合并：{f}"));
    }
    for (op_en, op_zh) in [("merge", "合并"), ("checkout", "切换分支"), ("rebase", "变基"), ("pull", "拉取"), ("cherry-pick", "拣选")] {
        if let Some(rest) = c.strip_prefix("Your local changes to the following files would be overwritten by ") {
            if rest.starts_with(op_en) {
                return Some(format!("以下文件的本地修改会被{op_zh}覆盖，请先提交或用暂存保存"));
            }
        }
        if let Some(rest) = c.strip_prefix("The following untracked working tree files would be overwritten by ") {
            if rest.starts_with(op_en) {
                return Some(format!("以下未跟踪的文件会被{op_zh}覆盖，请先备份或移走"));
            }
        }
    }
    if c.contains("File exists") && c.contains("index.lock") {
        return Some("仓库被锁定（存在 index.lock）：可能有另一个 Git 工具正在操作本仓库，请关闭后重试".to_string());
    }
    if c.starts_with("error: cannot lock ref '") || c.starts_with("cannot lock ref '") {
        return Some(format!("分支引用冲突或锁定，无法创建该分支（可能已有同名前缀的分支）：{c}"));
    }
    None
}

/// 匹配网络、认证、远程权限与传输错误的单行规则
///
/// # 参数
/// - `core`：去掉 error/fatal 前缀的核心文本
///
/// # 返回值
/// 命中规则时返回中文文本
fn match_remote(core: &str) -> Option<String> {
    let c = core.strip_suffix('.').unwrap_or(core);
    let detail = c.rsplit_once("': ").map(|(_, tail)| tail).unwrap_or(c);
    if let Some(rest) = detail.strip_prefix("CONNECT tunnel failed") {
        let code = rest
            .trim()
            .trim_start_matches(',')
            .trim()
            .strip_prefix("response ")
            .unwrap_or("未知状态码");
        return Some(format!(
            "通过代理连接目标站点失败（代理建立隧道返回 {code}）：当前代理无法转发到该服务器或拦截了该站点，请检查代理软件的节点与规则，或在「仓库设置 → 网络代理」改用系统代理"
        ));
    }
    if let Some(url) = c.strip_prefix("Authentication failed for ") {
        return Some(format!("认证失败：用户名、密码或访问令牌无效（{url}）"));
    }
    if c == "Invalid username or password" || c == "Invalid username or token" {
        return Some("用户名、密码或访问令牌无效".to_string());
    }
    if let Some(rest) = c.strip_prefix("Permission to ") {
        if let Some(denied_idx) = rest.find(" denied to ") {
            let repo = &rest[..denied_idx];
            let user = &rest[denied_idx + " denied to ".len()..];
            return Some(format!("没有仓库写权限：账号 {user} 无权操作仓库 {repo}"));
        }
    }
    if c.contains("Permission denied (publickey") {
        return Some("SSH 公钥认证被拒绝：请确认公钥已添加到代码托管平台，并在「仓库设置 → SSH 密钥」为本仓库选用正确的私钥".to_string());
    }
    if let Some(start) = c.find("could not read Username for '") {
        let rest = &c[start + "could not read Username for '".len()..];
        let url = rest.split('\'').next().unwrap_or("远程服务器");
        return Some(format!("无法读取 {url} 的登录凭据：程序内不能弹出终端输入密码，请在「仓库设置 → HTTPS 凭据」配置凭据助手或改用 SSH"));
    }
    if c.contains("could not read Password for ") {
        return Some("无法读取远程密码：程序内不能弹出终端输入密码，请配置 HTTPS 凭据助手或改用 SSH 密钥".to_string());
    }
    if c.contains("support for password authentication was removed") {
        return Some("远程平台已不再支持账号密码推送：HTTPS 方式请改用个人访问令牌（Access Token）作为密码".to_string());
    }
    if let Some(h) = c.strip_prefix("Could not resolve host: ") {
        return Some(format!("无法解析域名 {h}：请检查本机网络连接或 DNS 设置"));
    }
    if let Some(h) = c.strip_prefix("Could not resolve proxy: ") {
        return Some(format!("无法解析代理服务器地址 {h}：请到「仓库设置 → 网络代理」检查代理配置"));
    }
    if c.starts_with("Failed to connect to ") {
        let host_part = c.trim_start_matches("Failed to connect to ").split(" port ").next().unwrap_or("服务器");
        return Some(format!("无法连接到远程服务器 {host_part}：连接超时或被拒绝，请检查网络或配置代理"));
    }
    if c.contains("schannel: server closed abruptly") || c.contains("server closed abruptly") {
        return Some("安全连接被中途断开（schannel）：通常是直连远程服务器网络不稳或未走系统代理".to_string());
    }
    if c.contains("Connection was reset") || c.contains("Recv failure") || c.contains("Connection reset by peer") {
        return Some("网络连接被中途重置：连接远程服务器不稳定，建议配置网络代理后重试".to_string());
    }
    if c.contains("SSL_ERROR") || c.contains("SSL_connect") || c.contains("OpenSSL SSL") {
        return Some("SSL 加密连接建立失败或中断：请检查网络连接或代理软件设置".to_string());
    }
    if c.contains("The requested URL returned error: 401") {
        return Some("远程服务器返回 401：未通过身份认证，请检查访问令牌是否有效".to_string());
    }
    if c.contains("The requested URL returned error: 403") {
        return Some("远程服务器返回 403：当前账号没有访问或写入该仓库的权限".to_string());
    }
    if c.contains("The requested URL returned error: 407") {
        return Some("远程服务器返回 407：网络代理需要身份验证，请检查代理设置".to_string());
    }
    if c.contains("RPC failed") || c.contains("early EOF") || c.contains("unexpected disconnect while reading sideband") {
        return Some("数据传输过程中连接意外中断：仓库较大或网络不稳定，建议配置代理或稍后重试".to_string());
    }
    None
}

/// 匹配变基流程、推送拒绝与分支切换相关的单行规则
///
/// # 参数
/// - `core`：去掉 error/fatal 前缀的核心文本
///
/// # 返回值
/// 命中规则时返回中文文本
fn match_flow(core: &str) -> Option<String> {
    let c = core.strip_suffix('.').unwrap_or(core);
    if c == "Author identity unknown" || c == "Committer identity unknown" {
        return Some("提交作者身份未配置（缺少 user.name 或 user.email）".to_string());
    }
    if c.trim_start_matches('*').trim() == "Please tell me who you are" {
        return Some("尚未配置提交者姓名与邮箱，请先填写身份信息".to_string());
    }
    if c.starts_with("unable to auto-detect email address") {
        return Some("无法自动识别提交邮箱地址，请手动配置 user.email".to_string());
    }
    if c.starts_with("! [rejected]") {
        if c.contains("non-fast-forward") {
            return Some("推送被拒绝：目标分支不能快进更新（远程有新提交）".to_string());
        }
        if c.contains("fetch first") {
            return Some("推送被拒绝：远程分支在上次获取后又有新提交，请先获取或拉取".to_string());
        }
        if c.contains("stale info") {
            return Some("强制推送被拒绝：本地记录的远程状态已过期，请先点「获取」".to_string());
        }
        if c.contains("already exists") {
            return Some("推送被拒绝：同名标签或分支在远程已存在".to_string());
        }
    }
    if c.contains("! [remote rejected]") {
        if c.contains("pre-receive hook declined") {
            return Some("推送被远程服务端钩子拒绝（pre-receive）：请查看上方服务器返回的具体原因".to_string());
        }
        return Some(format!("推送被远程服务器拒绝：{c}"));
    }
    if let Some(rest) = c.strip_prefix("Could not apply ").or_else(|| c.strip_prefix("could not apply ")) {
        let hash = rest.split(' ').next().unwrap_or(rest);
        let short: String = hash.chars().take(8).collect();
        return Some(format!("无法应用提交 {short}，产生冲突或上下文不匹配"));
    }
    if c.starts_with("Resolve all conflicts manually, mark them as resolved with") {
        return Some("请手动解决所有冲突文件，并用 git add 或右键暂存将它们标记为已解决".to_string());
    }
    if c.contains("run \"git rebase --continue\"") || c == "Then run \"git rebase --continue\"" {
        return Some("冲突解决后请执行 git rebase --continue，或在界面点击「继续 rebase」".to_string());
    }
    if c.contains("If you prefer to skip this patch") {
        return Some("若要跳过当前这个提交，可执行 git rebase --skip 或在界面选择跳过".to_string());
    }
    if c.contains("To abort and get back to the state before") {
        return Some("若要放弃本次变基并恢复到操作前状态，可执行 git rebase --abort 或在界面点击「中止 rebase」".to_string());
    }
    if let Some(b) = c.strip_prefix("Switched to branch '").and_then(|s| s.strip_suffix('\'')) {
        return Some(format!("已切换到分支 {b}"));
    }
    if let Some(b) = c.strip_prefix("Switched to a new branch '").and_then(|s| s.strip_suffix('\'')) {
        return Some(format!("已切换到新建分支 {b}"));
    }
    if c.starts_with("branch '") && c.contains("' set up to track '") {
        let q = quoted_parts(c);
        if q.len() >= 2 {
            return Some(format!("分支 {} 已设置为跟踪 {}", q[0], q[1]));
        }
    }
    None
}

/// 翻译单个普通非 hint 行，返回去掉前缀后的中文文本
///
/// # 参数
/// - `line`：原始行（不含前导缩进处理后的核心文本）
///
/// # 返回值
/// 该行对应的中文文本
fn translate_line_core(line: &str) -> String {
    let core = strip_error_prefix(line);
    if let Some(rest) = core.strip_prefix("hint: ") {
        return format!("提示：{}", translate_line_core(rest));
    }
    let trimmed = core.strip_suffix('.').unwrap_or(core);
    if let Some((_, zh)) = EXACT_MAP.iter().find(|(en, _)| *en == trimmed) {
        return (*zh).to_string();
    }
    for matcher in [
        match_branch_ref,
        match_worktree,
        match_remote,
        match_flow,
    ] as [fn(&str) -> Option<String>; 4]
    {
        if let Some(text) = matcher(core) {
            return text;
        }
    }
    // 未命中的行原样保留（去掉冗余的 fatal/error 前缀便于阅读）
    if core.is_empty() { line.trim().to_string() } else { core.to_string() }
}

/// 逐行翻译文本，保留缩进的文件路径行与未知行
///
/// # 参数
/// - `body`：原始多行文本
///
/// # 返回值
/// 逐行翻译后的文本
fn translate_lines(body: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if out.last().map(|s: &String| !s.is_empty()).unwrap_or(false) {
                out.push(String::new());
            }
            continue;
        }
        // 以 git 开头的命令示例行与路径列表缩进行不强行翻译
        let is_command = trimmed.starts_with("git ");
        let is_path_line = (line.starts_with("\t") || line.starts_with("  "))
            && !trimmed.contains(' ')
            && !trimmed.starts_with("error:");
        if is_command || is_path_line {
            out.push(trimmed.to_string());
            continue;
        }
        // 跳过单独成行的英文 git pull 用法提示（由模板统一生成）
        if trimmed == "git pull <remote> <branch>" {
            continue;
        }
        let translated = translate_line_core(trimmed);
        // 已知模板的无用附属说明行折叠掉，避免啰嗦
        if trimmed.starts_with("See git-pull(")
            || trimmed.starts_with("See git-merge(")
            || trimmed == "You can instead skip this commit: run \"git rebase --skip\"."
        {
            continue;
        }
        out.push(translated);
    }
    while out.last().map(|s| s.is_empty()).unwrap_or(false) {
        out.pop();
    }
    out.join("\n")
}

/// 把首行已有的中文操作前缀（如「拉取失败：」）拆出来保留
///
/// # 参数
/// - `text`：原始完整文本
///
/// # 返回值
/// 前缀（不含冒号）与剩余正文切片
fn split_header_prefix(text: &str) -> (Option<String>, &str) {
    let Some(first_nl) = text.find('\n') else {
        if let Some((head, rest)) = text.split_once('：') {
            if is_short_cn_label(head) {
                return (Some(head.trim().to_string()), rest.trim_start());
            }
        }
        if let Some((head, rest)) = text.split_once(": ") {
            if is_short_cn_label(head) {
                return (Some(head.trim().to_string()), rest.trim_start());
            }
        }
        return (None, text);
    };
    let first_line = &text[..first_nl];
    let rest = &text[first_nl + 1..];
    for sep in ['：', ':'] {
        if let Some(idx) = first_line.find(sep) {
            let head = &first_line[..idx];
            if is_short_cn_label(head) {
                let tail = first_line[idx + sep.len_utf8()..].trim_start();
                let body = if tail.is_empty() { rest } else { &text[idx + sep.len_utf8()..] };
                return (Some(head.trim().to_string()), body.trim_start());
            }
        }
    }
    (None, text)
}

/// 判断冒号前的短句是否是中文标签前缀
///
/// # 参数
/// - `s`：候选前缀字符串
///
/// # 返回值
/// 是中文标签前缀时返回 true
fn is_short_cn_label(s: &str) -> bool {
    let s = s.trim();
    (2..=28).contains(&s.chars().count())
        && s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
        && !s.contains('。')
}

/// 把 git 原始输出翻译为面向用户展示的完整中文文本，未命中行原样保留
///
/// # 参数
/// - `text`：git 标准输出或错误输出（可带中文操作前缀）
///
/// # 返回值
/// 中文翻译结果文本，可直接用于详情面板或多行展示
pub fn translate_output(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let (prefix, body) = split_header_prefix(trimmed);
    let mut core_text = if let Some(block) = try_block_templates(body) {
        block
    } else {
        translate_lines(body)
    };
    if let Some(advice) = advice_for(body) {
        if !core_text.contains(advice) {
            core_text = format!("{core_text}\n\n建议：{advice}");
        }
    }
    let core_text = core_text.trim();
    match prefix {
        Some(p) if !core_text.is_empty() => format!("{p}：{core_text}"),
        Some(p) => format!("{p}失败"),
        None => core_text.to_string(),
    }
}

/// 从完整 git 输出中提炼适合浮动提示（toast）展示的 1~3 行短结论
///
/// # 参数
/// - `text`：git 原始错误文本或完整操作错误字符串
///
/// # 返回值
/// 精炼的中文短提示，长度受控且不含命令示例长段
pub fn summarize_error(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let (prefix, body) = split_header_prefix(trimmed);
    if body.contains("There is no tracking information for the current branch") {
        let branch = extract_tracking_branch(body).unwrap_or("");
        let msg = if branch.is_empty() {
            "当前分支未设置上游跟踪分支，可在上游分支弹窗中直接处理".to_string()
        } else {
            format!("当前分支「{branch}」未设置上游跟踪分支，可在上游分支弹窗中直接绑定")
        };
        return match prefix {
            Some(p) => format!("{p}：{msg}"),
            None => msg,
        };
    }
    let full = translate_output(trimmed);
    let mut picked: Vec<&str> = Vec::new();
    for line in full.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with("建议：")
            || line.starts_with("提示：")
            || line.starts_with("解决方法")
            || line.starts_with("git ")
            || line.starts_with("1. ")
            || line.starts_with("2. ")
            || line.starts_with("你可以任选")
            || line.starts_with("详见 git-")
        {
            continue;
        }
        // 文件路径或纯参数短行不放进摘要
        if line.len() <= 48 && !line.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) {
            continue;
        }
        picked.push(line);
        if picked.len() >= 2 {
            break;
        }
    }
    let mut summary = if picked.is_empty() { full.clone() } else { picked.join("；") };
    if summary.chars().count() > 160 {
        summary = summary.chars().take(159).collect::<String>() + "…";
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证无跟踪信息整段模板翻译并生成带真实分支名的修复命令
    #[test]
    fn tracking_info_block_is_translated_with_branch_commands() {
        let raw = "There is no tracking information for the current branch.\n\
                   Please specify which branch you want to merge with.\n\
                   See git-pull(1) for details.\n\n\
                   \x20   git pull <remote> <branch>\n\n\
                   If you wish to set tracking information for this branch you can do so with:/n/n/
                   \x20   git branch --set-upstream-to=<remote>/<branch> topic/login\n";
        let zh = translate_output(raw);
        assert!(zh.contains("尚未设置上游跟踪分支"), "{zh}");
        assert!(zh.contains("git branch --set-upstream-to=origin/topic/login topic/login"), "{zh}");
        assert!(zh.contains("git pull origin topic/login"), "{zh}");
        assert!(!zh.contains("There is no tracking information"), "{zh}");
        assert!(!zh.contains("<remote>"), "{zh}");
    }

    /// 验证带中文失败标签前缀的输入在短摘要和完整翻译中都保留前缀
    #[test]
    fn summarize_error_keeps_chinese_label_prefix_and_stays_short() {
        let raw = "拉取失败：There is no tracking information for the current branch.\n\
                   Please specify which branch you want to merge with.\n\
                   See git-pull(1) for details.\n\n\
                   \x20   git pull <remote> <branch>\n\n\
                   If you wish to set tracking information for this branch you can do so with:/n/n/
                   \x20   git branch --set-upstream-to=<remote>/<branch> master\n";
        let summary = summarize_error(raw);
        assert!(summary.starts_with("拉取失败："), "{summary}");
        assert!(summary.contains("master"), "{summary}");
        assert!(summary.lines().count() <= 3, "{summary}");
        assert!(!summary.contains("There is no"), "{summary}");

        let full = translate_output(raw);
        assert!(full.starts_with("拉取失败："), "{full}");
        assert!(full.contains("origin/master"), "{full}");
    }

    /// 验证本地修改被覆盖的多行报错中文件路径列表被完整保留
    #[test]
    fn local_changes_overwrite_keeps_file_paths_and_advice() {
        let raw = "error: Your local changes to the following files would be overwritten by merge:/n/t/
                   src/main.rs\n\tREADME.md\n\
                   Please commit your changes or stash them before you merge.\n\
                   Aborting";
        let zh = translate_output(raw);
        assert!(zh.contains("以下文件的本地修改会被合并覆盖"), "{zh}");
        assert!(zh.contains("src/main.rs"), "{zh}");
        assert!(zh.contains("README.md"), "{zh}");
        assert!(zh.contains("请先提交更改或用暂存保存本地修改后再合并"), "{zh}");
        assert!(zh.contains("操作已中止"), "{zh}");
        assert!(!zh.contains("Aborting"), "{zh}");

        let summary = summarize_error(raw);
        assert!(summary.contains("本地修改会被合并覆盖"), "{summary}");
        assert!(summary.len() < 260, "{summary}");
    }

    /// 验证身份缺失多行输出翻译为中文且短摘要不含英文配置命令
    #[test]
    fn identity_missing_output_translates_and_summarizes_cleanly() {
        let raw = "Author identity unknown\n\n*** Please tell me who you are.\n\nRun\n\n\
                   \x20 git config --global user.email \"you@example.com\"\n\n\
                   fatal: unable to auto-detect email address (got 'pc@(none)')\n";
        let full = translate_output(raw);
        assert!(full.contains("提交作者身份未配置"), "{full}");
        assert!(full.contains("尚未配置提交者姓名与邮箱"), "{full}");
        assert!(full.contains("无法自动识别提交邮箱地址"), "{full}");
        let summary = summarize_error(raw);
        assert!(summary.contains("user.name"), "{summary}");
        assert!(!summary.contains("Please tell me"), "{summary}");
    }

    /// 验证推送非快进整段模板替换所有 hint 行且不保留 hint 英文
    #[test]
    fn non_fast_forward_push_block_is_rewritten_cleanly() {
        let raw = "To https://example.com/a/b.git\n   abc1234..def5678  main -> main\n\
                   hint: Updates were rejected because the tip of your current branch is behind\n\
                   hint: its remote counterpart. Integrate the remote changes (e.g.\n\
                   hint: 'git pull ...') before pushing again.\n\
                   hint: See the 'Note about fast-forwards' in 'git push --help' for details.";
        let zh = translate_output(raw);
        assert!(zh.contains("推送被拒绝：远程分支包含本地还没有的新提交"), "{zh}");
        assert!(zh.contains("请先点击「拉取」"), "{zh}");
        assert!(!zh.contains("hint:"), "{zh}");
        assert!(advice_for(raw).unwrap().contains("请先点「拉取」"));
    }

    /// 验证代理隧道 502 报错翻译为中文且摘要与建议不含英文原文
    #[test]
    fn proxy_connect_tunnel_failure_translates_to_chinese() {
        let raw = "fatal: unable to access 'https://github.com/guazaipier/monitor.git/': CONNECT tunnel failed, response 502";
        let zh = translate_output(raw);
        assert!(zh.contains("通过代理连接目标站点失败"), "{zh}");
        assert!(zh.contains("502"), "{zh}");
        assert!(!zh.contains("CONNECT tunnel"), "{zh}");
        assert!(advice_for(raw).is_some());
        let summary = summarize_error(raw);
        assert!(summary.contains("代理"), "{summary}");
        assert!(!summary.contains("CONNECT tunnel"), "{summary}");
    }

    /// 验证网络与认证建议文本指向新菜单名且无关文本不返回建议
    #[test]
    fn advice_for_network_and_auth_uses_current_menu_labels() {
        let net = "fatal: unable to access 'https://example.com/': Recv failure: Connection was reset";
        assert!(advice_for(net).unwrap().contains("仓库设置 → 网络代理"));
        let net_zh = translate_output(net);
        assert!(net_zh.contains("网络连接被中途重置"), "{net_zh}");
        assert!(net_zh.contains("建议："), "{net_zh}");

        let auth = "fatal: Authentication failed for 'https://example.com/a.git/'";
        assert!(advice_for(auth).unwrap().contains("访问令牌"));
        assert!(advice_for("fatal: something unrelated").is_none());
    }

    /// 验证单行冲突、分支已存在、路径未匹配、权限拒绝等常见规则翻译准确
    #[test]
    fn common_single_line_rules_translate_variables() {
        assert_eq!(
            translate_line_core("CONFLICT (content): Merge conflict in src/a.rs"),
            "文件内容冲突：src/a.rs"
        );
        assert_eq!(
            translate_line_core("fatal: pathspec 'topic/x' did not match any file(s) known to git"),
            "找不到分支、标签或文件：topic/x"
        );
        assert_eq!(
            translate_line_core("fatal: A branch named 'dev' already exists."),
            "分支「dev」已存在"
        );
        assert_eq!(
            translate_line_core("Everything up-to-date"),
            "远程已是最新，没有需要推送的内容"
        );
        let ssh = translate_output("连接失败：\nssh: connect to host example.com: Permission denied (publickey).");
        assert!(ssh.starts_with("连接失败："), "{ssh}");
        assert!(ssh.contains("SSH 公钥认证被拒绝"), "{ssh}");
    }

    /// 验证已含中文的文本与未收录英文行不会被二次破坏或丢失
    #[test]
    fn already_chinese_and_unknown_lines_are_preserved() {
        let raw = "提交失败：index.lock 已被占用\nsome custom hook output 42\n中文提交标题 feat: 示例";
        let once = translate_output(raw);
        assert!(once.contains("index.lock 已被占用"), "{once}");
        assert!(once.contains("some custom hook output 42"), "{once}");
        assert!(once.contains("中文提交标题 feat: 示例"), "{once}");
        let twice = translate_output(&once);
        assert_eq!(once, twice);
    }
}
