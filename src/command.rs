//! 统一命令总线：命令目录、参数校验、JSON 与命令行解析、搜索匹配与跨线程调用桥
//!
//! 界面菜单、工具栏搜索框以及外部 AI / 自动化脚本都通过同一套命令模型调用程序功能，
//! 外部线程可通过 `submit` / `call_blocking` 投递命令并由 UI 线程在下一帧执行并返回结果

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

/// 单个参数的声明，供命令行位置参数映射与 AI 工具参数说明使用
pub struct ParamSpec {
    pub name: &'static str,
    /// 类型名：string、bool、int
    pub kind: &'static str,
    pub required: bool,
    pub desc: &'static str,
}

/// 一条可调用的命令定义
pub struct CommandSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub params: &'static [ParamSpec],
    /// 中文别名、英文同义词与拼音缩写，用于搜索框模糊匹配
    pub aliases: &'static [&'static str],
}

/// 必填字符串参数声明宏
macro_rules! req_str {
    ($name:literal, $desc:literal) => {
        ParamSpec { name: $name, kind: "string", required: true, desc: $desc }
    };
}

/// 可选字符串参数声明宏
macro_rules! opt_str {
    ($name:literal, $desc:literal) => {
        ParamSpec { name: $name, kind: "string", required: false, desc: $desc }
    };
}

/// 可选布尔参数声明宏
macro_rules! opt_bool {
    ($name:literal, $desc:literal) => {
        ParamSpec { name: $name, kind: "bool", required: false, desc: $desc }
    };
}

/// 可选整数参数声明宏
macro_rules! opt_int {
    ($name:literal, $desc:literal) => {
        ParamSpec { name: $name, kind: "int", required: false, desc: $desc }
    };
}

/// 全部支持命令的静态目录
pub static REGISTRY: &[CommandSpec] = &[
    CommandSpec {
        id: "theme.set",
        title: "设置主题",
        category: "外观",
        description: "切换界面配色主题，深色为默认配色，浅色为 GitHub 风格浅色背景，选择会持久化保存",
        params: &[req_str!("mode", "主题：dark/深色 或 light/浅色")],
        aliases: &["主题", "浅色", "深色", "切换浅色", "切换深色", "theme", "light theme", "dark theme"],
    },
    CommandSpec {
        id: "theme.toggle",
        title: "切换深浅主题",
        category: "外观",
        description: "在深色与浅色主题之间来回切换",
        params: &[],
        aliases: &["切换主题", "反色", "toggle theme"],
    },
    CommandSpec {
        id: "view.details",
        title: "显示或隐藏更改面板",
        category: "视图",
        description: "控制右侧更改与文件详情停靠面板的显隐，不传参数则切换当前状态",
        params: &[opt_bool!("state", "true 显示 / false 隐藏，省略为切换")],
        aliases: &["更改面板", "详情面板", "details"],
    },
    CommandSpec {
        id: "view.files",
        title: "显示或隐藏文件树",
        category: "视图",
        description: "控制仓库文件树面板的显隐",
        params: &[opt_bool!("state", "true 显示 / false 隐藏")],
        aliases: &["文件树", "文件面板", "files"],
    },
    CommandSpec {
        id: "view.cmd_log",
        title: "显示或隐藏命令历史",
        category: "视图",
        description: "打开或收起 Git 命令历史面板（左侧命令列表、右侧完整输出）",
        params: &[opt_bool!("state", "true 显示 / false 隐藏")],
        aliases: &["命令历史", "命令面板", "git 命令", "cmd log"],
    },
    CommandSpec {
        id: "view.first_parent",
        title: "切换第一父显示",
        category: "视图",
        description: "只沿第一父链显示当前分支历史或显示完整合并历史",
        params: &[opt_bool!("state", "true 仅第一父 / false 完整历史")],
        aliases: &["第一父", "first parent"],
    },
    CommandSpec {
        id: "view.remotes",
        title: "显示或隐藏远程分支",
        category: "视图",
        description: "控制提交图是否加载并显示远程分支引用",
        params: &[opt_bool!("state", "true 显示 / false 隐藏")],
        aliases: &["远程分支显隐", "远程引用", "remotes"],
    },
    CommandSpec {
        id: "view.tags",
        title: "显示或隐藏标签",
        category: "视图",
        description: "控制提交图是否加载并显示 tag 标签",
        params: &[opt_bool!("state", "true 显示 / false 隐藏")],
        aliases: &["标签显隐", "tag 显示", "tags"],
    },
    CommandSpec {
        id: "diff.layout",
        title: "切换并排或行内差异",
        category: "视图",
        description: "切换差异视图的并排显示与行内显示",
        params: &[opt_str!("mode", "side 并排 / inline 行内，省略为切换")],
        aliases: &["并排差异", "行内差异", "对比模式", "side by side"],
    },
    CommandSpec {
        id: "layout.reset",
        title: "重置面板布局",
        category: "视图",
        description: "恢复默认三栏停靠布局并清除自定义布局记忆",
        params: &[],
        aliases: &["重置布局", "恢复布局", "reset layout"],
    },
    CommandSpec {
        id: "repo.open",
        title: "打开仓库",
        category: "仓库",
        description: "打开指定本地路径的 Git 仓库，默认在已有仓库时新建标签页打开",
        params: &[req_str!("path", "仓库目录路径"), opt_bool!("new_tab", "是否强制在新标签打开")],
        aliases: &["打开仓库", "打开目录", "open repo"],
    },
    CommandSpec {
        id: "repo.open_dialog",
        title: "弹窗选择打开仓库",
        category: "仓库",
        description: "弹出系统目录选择框，选择后打开本地仓库",
        params: &[],
        aliases: &["打开仓库对话框", "选择仓库"],
    },
    CommandSpec {
        id: "repo.open_new_tab_dialog",
        title: "在新标签弹窗打开仓库",
        category: "仓库",
        description: "弹出目录选择框并在新标签页中打开所选仓库",
        params: &[],
        aliases: &["新标签打开仓库", "新标签打开"],
    },
    CommandSpec {
        id: "repo.clone",
        title: "克隆远程仓库",
        category: "仓库",
        description: "执行 git clone 把远程仓库克隆到本地指定目录并打开",
        params: &[req_str!("url", "远程仓库地址"), req_str!("dir", "本地目标目录路径")],
        aliases: &["克隆仓库", "克隆", "clone"],
    },
    CommandSpec {
        id: "repo.init",
        title: "新建本地仓库",
        category: "仓库",
        description: "在指定目录执行 git init 初始化新仓库并在当前标签打开",
        params: &[req_str!("dir", "要初始化的目录路径")],
        aliases: &["初始化仓库", "新建仓库", "init"],
    },
    CommandSpec {
        id: "repo.refresh",
        title: "刷新仓库",
        category: "仓库",
        description: "重新读取引用、提交分页、工作区状态与文件树，等同 F5",
        params: &[],
        aliases: &["刷新", "重载", "refresh"],
    },
    CommandSpec {
        id: "repo.fetch",
        title: "获取远程更新",
        category: "仓库",
        description: "执行 git fetch --all --prune 更新远程跟踪引用",
        params: &[],
        aliases: &["获取", "fetch"],
    },
    CommandSpec {
        id: "repo.pull",
        title: "拉取远程更新",
        category: "仓库",
        description: "执行 git pull 拉取当前分支，支持 merge 或 rebase 方式",
        params: &[opt_str!("mode", "merge（默认）或 rebase")],
        aliases: &["拉取", "pull"],
    },
    CommandSpec {
        id: "repo.push",
        title: "推送当前分支",
        category: "仓库",
        description: "把当前分支推送到远程，force 为真时使用 --force-with-lease",
        params: &[opt_bool!("force", "是否使用 --force-with-lease 强推")],
        aliases: &["推送", "push"],
    },
    CommandSpec {
        id: "repo.status",
        title: "查询工作区状态",
        category: "仓库",
        description: "返回当前分支、HEAD、上游分支以及全部已暂存/未暂存/未跟踪文件状态的 JSON",
        params: &[],
        aliases: &["仓库状态", "工作区状态", "git status", "status"],
    },
    CommandSpec {
        id: "tab.list",
        title: "列出仓库标签页",
        category: "标签页",
        description: "返回所有打开标签的序号、标题、路径与当前激活状态 JSON",
        params: &[],
        aliases: &["标签列表", "所有仓库", "tabs"],
    },
    CommandSpec {
        id: "tab.switch",
        title: "切换仓库标签页",
        category: "标签页",
        description: "按标签序号或仓库路径切换当前激活标签",
        params: &[opt_int!("index", "标签序号（从 0 开始）"), opt_str!("path", "或按仓库路径匹配")],
        aliases: &["切换标签", "切换仓库", "switch tab"],
    },
    CommandSpec {
        id: "tab.close",
        title: "关闭仓库标签页",
        category: "标签页",
        description: "关闭指定序号标签，未指定时关闭当前标签",
        params: &[opt_int!("index", "要关闭的标签序号，省略为当前标签")],
        aliases: &["关闭标签", "关闭仓库标签", "close tab"],
    },
    CommandSpec {
        id: "tab.new",
        title: "新建空白标签页",
        category: "标签页",
        description: "新建一个未打开仓库的欢迎页标签并切到它",
        params: &[],
        aliases: &["新建标签页", "新建空白标签", "new tab"],
    },
    CommandSpec {
        id: "branch.checkout",
        title: "检出或切换分支",
        category: "分支",
        description: "执行 git checkout <name> 把当前分支（HEAD）与工作区文件切换到目标分支",
        params: &[req_str!("name", "本地分支名")],
        aliases: &["检出分支", "切换分支", "检出", "checkout", "switch branch"],
    },
    CommandSpec {
        id: "branch.checkout_commit",
        title: "检出指定提交（分离 HEAD）",
        category: "分支",
        description: "执行 git checkout --detach <hash> 检出到分离 HEAD 状态",
        params: &[req_str!("hash", "提交哈希或引用")],
        aliases: &["检出提交", "分离 head", "checkout commit"],
    },
    CommandSpec {
        id: "branch.checkout_remote",
        title: "检出远程分支为本地分支",
        category: "分支",
        description: "基于远程分支创建同名（或指定名）本地跟踪分支并检出",
        params: &[req_str!("remote_branch", "远程分支全名如 origin/main"), opt_str!("local", "本地分支名，默认取远程分支短名")],
        aliases: &["检出远程分支", "checkout remote"],
    },
    CommandSpec {
        id: "branch.create",
        title: "新建分支",
        category: "分支",
        description: "创建本地分支，默认基于 HEAD 创建并立即切换",
        params: &[req_str!("name", "新分支名"), opt_str!("at", "起点提交哈希或分支，默认 HEAD"), opt_bool!("checkout", "创建后是否立即检出，默认 true")],
        aliases: &["新建分支", "创建分支", "建分支", "new branch"],
    },
    CommandSpec {
        id: "branch.delete",
        title: "删除本地分支",
        category: "分支",
        description: "使用 git branch -D 强制删除指定本地分支",
        params: &[req_str!("name", "要删除的本地分支名")],
        aliases: &["删除分支", "删分支", "delete branch"],
    },
    CommandSpec {
        id: "branch.rename",
        title: "重命名本地分支",
        category: "分支",
        description: "执行 git branch -m 重命名本地分支，不改变提交历史",
        params: &[req_str!("old", "原分支名"), req_str!("new", "新分支名")],
        aliases: &["重命名分支", "改名分支", "rename branch"],
    },
    CommandSpec {
        id: "branch.merge",
        title: "合并到当前分支",
        category: "分支",
        description: "把目标分支或提交合并进当前分支，支持 merge、no_ff、squash 三种方式",
        params: &[req_str!("target", "要合并的分支名或提交哈希"), opt_str!("mode", "merge（默认）/ no_ff / squash")],
        aliases: &["合并分支", "合并", "merge"],
    },
    CommandSpec {
        id: "branch.list",
        title: "列出分支",
        category: "分支",
        description: "返回当前 HEAD 分支以及全部本地分支与远程跟踪分支 JSON",
        params: &[],
        aliases: &["分支列表", "所有分支", "list branches"],
    },
    CommandSpec {
        id: "tag.create",
        title: "新建标签",
        category: "标签",
        description: "在指定提交（默认 HEAD）创建轻量标签或带说明的附注标签",
        params: &[req_str!("name", "标签名"), opt_str!("at", "目标提交，默认 HEAD"), opt_str!("message", "附注说明，填写则创建 -a 附注标签")],
        aliases: &["新建标签", "创建 tag", "打标签", "new tag"],
    },
    CommandSpec {
        id: "tag.delete",
        title: "删除标签",
        category: "标签",
        description: "删除指定的本地 Git 标签",
        params: &[req_str!("name", "要删除的标签名")],
        aliases: &["删除标签", "delete tag"],
    },
    CommandSpec {
        id: "tag.list",
        title: "列出标签",
        category: "标签",
        description: "返回仓库全部标签名称与目标提交 JSON",
        params: &[],
        aliases: &["标签列表", "所有 tag", "list tags"],
    },
    CommandSpec {
        id: "commit.create",
        title: "提交更改",
        category: "提交",
        description: "用给定提交信息提交已暂存更改，可选先暂存全部更改或修正上次提交",
        params: &[req_str!("message", "提交信息"), opt_bool!("amend", "是否修正上次提交（amend）"), opt_bool!("all", "提交前先执行 git add -A 暂存全部")],
        aliases: &["提交更改", "提交代码", "提交", "commit"],
    },
    CommandSpec {
        id: "commit.amend_message",
        title: "修改提交信息",
        category: "提交",
        description: "修改指定提交（默认 HEAD）的完整提交信息，非 HEAD 自动通过 rebase reword",
        params: &[req_str!("message", "新的完整提交信息"), opt_str!("hash", "提交哈希，默认当前 HEAD")],
        aliases: &["修改提交信息", "改提交说明", "reword"],
    },
    CommandSpec {
        id: "commit.select",
        title: "选中提交并查看详情",
        category: "提交",
        description: "在提交图中选中并滚动到指定提交，右侧显示该提交的详情与文件差异",
        params: &[req_str!("hash", "提交哈希（或 * 表示未提交更改）")],
        aliases: &["选中提交", "查看提交", "select commit"],
    },
    CommandSpec {
        id: "commit.cherry_pick",
        title: "拣选提交",
        category: "提交",
        description: "在当前分支执行 git cherry-pick 应用指定提交",
        params: &[req_str!("hash", "要拣选的提交哈希")],
        aliases: &["拣选提交", "拣选", "cherry pick"],
    },
    CommandSpec {
        id: "commit.revert",
        title: "回退提交",
        category: "提交",
        description: "执行 git revert 创建反向新提交来撤销指定提交",
        params: &[req_str!("hash", "要回退的提交哈希")],
        aliases: &["回退提交", "撤销提交", "revert"],
    },
    CommandSpec {
        id: "commit.reset",
        title: "重置分支",
        category: "提交",
        description: "把当前分支重置到指定提交，支持 soft、mixed、hard 三种模式",
        params: &[req_str!("hash", "目标提交哈希"), opt_str!("mode", "soft / mixed（默认）/ hard")],
        aliases: &["重置分支", "重置到提交", "reset"],
    },
    CommandSpec {
        id: "commit.rebase",
        title: "变基到提交",
        category: "提交",
        description: "执行 git rebase <base> 把当前分支提交重放到目标提交之上",
        params: &[req_str!("base", "目标基准提交哈希或分支")],
        aliases: &["变基", "rebase"],
    },
    CommandSpec {
        id: "commit.list",
        title: "搜索并列出提交",
        category: "提交",
        description: "按关键字搜索提交哈希、说明、作者或分支名并返回 JSON 列表，不改变界面过滤框",
        params: &[opt_str!("query", "搜索关键字，省略返回最新提交"), opt_int!("limit", "最多返回条数，默认 20")],
        aliases: &["提交列表", "搜索提交", "log"],
    },
    CommandSpec {
        id: "commit.detail",
        title: "查询提交详情",
        category: "提交",
        description: "返回指定提交的完整说明、作者、时间、父提交与改动文件列表 JSON",
        params: &[opt_str!("hash", "提交哈希，默认当前选中提交或 HEAD")],
        aliases: &["提交详情", "commit info"],
    },
    CommandSpec {
        id: "stage.add",
        title: "暂存文件",
        category: "暂存",
        description: "把指定文件加入暂存区，path 为空或 all 时暂存全部更改",
        params: &[opt_str!("path", "相对仓库根目录的文件路径")],
        aliases: &["暂存文件", "暂存", "stage", "add"],
    },
    CommandSpec {
        id: "stage.remove",
        title: "取消暂存文件",
        category: "暂存",
        description: "把指定文件移出暂存区，path 为空或 all 时取消全部暂存",
        params: &[opt_str!("path", "文件路径，省略或 all 为全部")],
        aliases: &["取消暂存", "移出暂存", "unstage"],
    },
    CommandSpec {
        id: "file.discard",
        title: "放弃文件更改",
        category: "文件",
        description: "丢弃指定文件未暂存的修改或删除未跟踪文件（不可恢复）",
        params: &[req_str!("path", "相对仓库根目录的文件路径")],
        aliases: &["放弃更改", "还原文件", "discard"],
    },
    CommandSpec {
        id: "stash.push",
        title: "保存到储藏",
        category: "储藏",
        description: "执行 git stash push -u 保存工作区与未跟踪更改到储藏栈",
        params: &[],
        aliases: &["储藏更改", "保存暂存", "stash"],
    },
    CommandSpec {
        id: "stash.apply",
        title: "应用储藏",
        category: "储藏",
        description: "应用指定储藏项（默认最新 stash@{0}）而不删除它",
        params: &[opt_str!("selector", "储藏编号如 stash@{0}")],
        aliases: &["应用储藏", "恢复储藏", "stash apply"],
    },
    CommandSpec {
        id: "stash.pop",
        title: "弹出储藏",
        category: "储藏",
        description: "应用并删除指定储藏项（默认最新）",
        params: &[opt_str!("selector", "储藏编号")],
        aliases: &["弹出储藏", "stash pop"],
    },
    CommandSpec {
        id: "stash.drop",
        title: "删除储藏",
        category: "储藏",
        description: "丢弃指定的储藏项（默认最新）",
        params: &[opt_str!("selector", "储藏编号")],
        aliases: &["删除储藏", "丢弃储藏", "stash drop"],
    },
    CommandSpec {
        id: "search.commits",
        title: "设置提交过滤框",
        category: "搜索",
        description: "把工具栏搜索框内容设为指定关键字并过滤提交图，传空字符串清除过滤",
        params: &[opt_str!("query", "过滤关键字（匹配说明/作者/哈希/分支/标签）")],
        aliases: &["过滤提交", "搜索过滤", "filter commits"],
    },
    CommandSpec {
        id: "compare.set_base",
        title: "设为比较基准 A",
        category: "比较",
        description: "把指定提交设为差异比较基准 A",
        params: &[req_str!("hash", "基准提交哈希")],
        aliases: &["设为基准", "比较基准", "compare base"],
    },
    CommandSpec {
        id: "compare.with_base",
        title: "与基准比较",
        category: "比较",
        description: "打开基准 A 与目标提交 B 之间的文件比较视图",
        params: &[req_str!("target", "目标提交哈希")],
        aliases: &["与基准比较", "对比提交"],
    },
    CommandSpec {
        id: "compare.diff",
        title: "比较两个提交",
        category: "比较",
        description: "直接打开任意两个提交或引用之间的完整差异比较视图",
        params: &[req_str!("base", "旧端基准 A"), req_str!("target", "新端目标 B")],
        aliases: &["比较两个提交", "对比两个版本", "compare"],
    },
    CommandSpec {
        id: "compare.clear",
        title: "清除比较状态",
        category: "比较",
        description: "清除比较基准 A 并退出当前两提交比较视图",
        params: &[],
        aliases: &["退出比较", "取消比较", "clear compare"],
    },
    CommandSpec {
        id: "file.open",
        title: "打开文件内容标签",
        category: "文件",
        description: "在文件查看/编辑停靠面板中打开一个仓库文件，可多文件并开",
        params: &[req_str!("path", "相对仓库根目录的文件路径")],
        aliases: &["打开文件", "查看文件", "open file"],
    },
    CommandSpec {
        id: "file.close",
        title: "关闭文件内容标签",
        category: "文件",
        description: "关闭指定路径（或当前激活）的文件查看标签，未保存修改会保留并提示",
        params: &[opt_str!("path", "文件路径，省略为当前激活文件标签")],
        aliases: &["关闭文件标签", "关闭查看器", "close file"],
    },
    CommandSpec {
        id: "file.diff",
        title: "查看工作区文件差异",
        category: "文件",
        description: "在右侧更改详情中打开某个未提交文件的工作区差异",
        params: &[req_str!("path", "文件路径")],
        aliases: &["文件差异", "查看改动", "worktree diff"],
    },
    CommandSpec {
        id: "file.edit",
        title: "编辑提交中的文件",
        category: "文件",
        description: "在内置编辑器缓冲区中打开当前详情页中列出的改动文件",
        params: &[req_str!("path", "文件路径")],
        aliases: &["编辑文件", "edit file"],
    },
    CommandSpec {
        id: "file.save",
        title: "保存当前编辑文件",
        category: "文件",
        description: "保存当前激活的内置编辑缓冲区到磁盘并刷新仓库状态",
        params: &[],
        aliases: &["保存文件", "保存", "save"],
    },
    CommandSpec {
        id: "file.resolve",
        title: "写入并暂存冲突解决",
        category: "文件",
        description: "把指定内容写入冲突文件并执行 git add 标记为已解决",
        params: &[req_str!("path", "冲突文件相对路径"), req_str!("content", "解决后的完整文件内容")],
        aliases: &["解决冲突", "标记已解决", "resolve"],
    },
    CommandSpec {
        id: "operation.continue",
        title: "继续中断的 Git 操作",
        category: "操作",
        description: "对当前暂停的 merge / rebase / cherry-pick / revert 执行 --continue",
        params: &[],
        aliases: &["继续操作", "继续 rebase", "continue"],
    },
    CommandSpec {
        id: "operation.abort",
        title: "中止中断的 Git 操作",
        category: "操作",
        description: "对当前暂停的 merge / rebase / cherry-pick / revert 执行 --abort",
        params: &[],
        aliases: &["中止操作", "取消变基", "abort"],
    },
    CommandSpec {
        id: "cmd_log.list",
        title: "查询 Git 命令历史",
        category: "命令历史",
        description: "以 JSON 返回当前仓库最近执行的 git 命令、类别（action/query）、目录、退出码、耗时与输出，默认只看当前仓库的操作，方便 AI 排查",
        params: &[opt_int!("limit", "返回条数，默认 20，最大 100"), opt_str!("query", "按命令或摘要关键字过滤"), opt_bool!("only_failed", "只看失败的命令"), opt_bool!("include_queries", "是否包含 diff、status 等只读查询命令，默认 false"), opt_bool!("all_repos", "是否跨所有仓库查询，默认 false 只查当前仓库")],
        aliases: &["命令记录", "git 调用记录", "command history"],
    },
    CommandSpec {
        id: "cmd_log.clear",
        title: "清空 Git 命令历史",
        category: "命令历史",
        description: "默认只清空当前仓库的命令历史记录，all 为 true 时清空所有仓库的记录",
        params: &[opt_bool!("all", "为 true 时清空所有仓库的记录，默认 false 只清空当前仓库")],
        aliases: &["清空命令记录", "clear command log"],
    },
    CommandSpec {
        id: "creds.open",
        title: "打开仓库设置与凭据",
        category: "设置",
        description: "打开当前标签页仓库的配置弹窗（本仓库身份、远程地址、上游分支、SSH 密钥、HTTPS 凭据与网络代理，只作用于当前仓库）",
        params: &[],
        aliases: &["凭据设置", "身份设置", "ssh 设置", "仓库设置"],
    },
    CommandSpec {
        id: "creds.set_ssh_key",
        title: "设置当前仓库 SSH 私钥路径",
        category: "设置",
        description: "为当前标签页仓库设置或清除 SSH 私钥文件路径，不影响其它仓库",
        params: &[opt_str!("path", "私钥文件绝对路径，空字符串为清除")],
        aliases: &["ssh 密钥", "私钥路径"],
    },
    CommandSpec {
        id: "command.run",
        title: "执行文本或 JSON 命令",
        category: "系统",
        description: "把一段命令行文本（如 主题 浅色、checkout main）或 JSON 字符串作为命令在当前工作区执行并返回 JSON 结果",
        params: &[req_str!("text", "要执行的命令文本或 JSON")],
        aliases: &["执行命令", "运行命令", "run command", "exec"],
    },
    CommandSpec {
        id: "command.list",
        title: "列出所有可调用命令",
        category: "系统",
        description: "返回全部命令的 id、中文名、说明、参数类型与必填项 JSON 目录，供 AI 自动发现工具",
        params: &[],
        aliases: &["帮助", "命令列表", "所有命令", "help", "tools"],
    },
    CommandSpec {
        id: "app.about",
        title: "关于软件",
        category: "系统",
        description: "打开关于 Git Graph Studio 弹窗",
        params: &[],
        aliases: &["关于", "about"],
    },
    CommandSpec {
        id: "app.quit",
        title: "退出程序",
        category: "系统",
        description: "发送窗口关闭命令退出 Git Graph Studio",
        params: &[],
        aliases: &["退出", "关闭程序", "quit", "exit"],
    },
];

/// 一次具体的命令调用，参数键值使用 JSON Value 承载
#[derive(Clone, Debug, PartialEq)]
pub struct CommandCall {
    pub id: String,
    pub args: Map<String, Value>,
}

impl CommandCall {
    /// 用命令 id 与空参数构造调用
    ///
    /// # 参数
    /// - `id`：命令 id 或别名
    ///
    /// # 返回值
    /// 规范化后的命令调用
    pub fn simple(id: &str) -> Self {
        Self {
            id: id.to_string(),
            args: Map::new(),
        }
    }

    /// 从 JSON 字符串解析命令调用
    ///
    /// # 参数
    /// - `text`：JSON 文本，支持 `{"cmd":"id","args":{...}}` 或顶层直接带参数字段
    ///
    /// # 返回值
    /// 解析成功返回调用，格式或参数类型不符返回中文错误
    pub fn from_json(text: &str) -> Result<Self, String> {
        let value: Value =
            serde_json::from_str(text).map_err(|e| format!("命令 JSON 解析失败：{e}"))?;
        let obj = value
            .as_object()
            .ok_or_else(|| "命令 JSON 必须是对象".to_string())?;
        let (id, id_key) = ["cmd", "command", "name", "action"]
            .iter()
            .find_map(|key| obj.get(*key).and_then(Value::as_str).map(|s| (s.to_owned(), *key)))
            .ok_or_else(|| "命令 JSON 缺少 cmd / command / name 字段".to_string())?;
        let mut args = Map::new();
        if let Some(Value::Object(map)) = obj.get("args") {
            args = map.clone();
        }
        for (k, v) in obj {
            if k.as_str() != id_key && k != "args" && k != "request_id" {
                args.insert(k.clone(), v.clone());
            }
        }
        if let Some(Value::Array(items)) = obj.get("args") {
            let spec = resolve_exact(&id).or_else(|| resolve_fuzzy(&id));
            let Some(spec) = spec else {
                return Err(format!("未知命令：{id}"));
            };
            for (param, item) in spec.params.iter().zip(items.iter()) {
                args.insert(param.name.to_string(), item.clone());
            }
        }
        Ok(Self {
            id: spec_id_of(&id),
            args,
        })
    }

    /// 解析一行文本形式的命令，如 `theme.set light`、`检出分支 main` 或 `>commit.create 修复 空指针`
    ///
    /// # 参数
    /// - `text`：命令行文本，支持引号包裹含空格参数与 `key=value` 形式
    ///
    /// # 返回值
    /// 解析出的命令调用
    pub fn from_line(text: &str) -> Result<Self, String> {
        let trimmed = text.trim().trim_start_matches(['>', '/']).trim();
        if trimmed.is_empty() {
            return Err("命令为空".to_string());
        }
        let tokens = split_words(trimmed);
        if tokens.is_empty() {
            return Err("命令为空".to_string());
        }
        let (spec, consumed) = match_command_prefix(&tokens)?;
        let mut args = Map::new();
        let rest = &tokens[consumed..];
        let mut positional = Vec::new();
        for token in rest {
            if let Some((key, val)) = token.split_once('=') {
                if spec.params.iter().any(|p| p.name == key) {
                    args.insert(key.to_string(), Value::String(val.to_string()));
                    continue;
                }
            }
            positional.push(token.as_str());
        }
        map_positional_args(spec, &positional, &mut args);
        let mut call = Self::simple(spec.id);
        call.args = args;
        Ok(call)
    }

    /// 智能解析输入：以 `{` 开头按 JSON，否则按一行命令解析
    ///
    /// # 参数
    /// - `text`：JSON 或文本命令
    ///
    /// # 返回值
    /// 规范化后的命令调用
    pub fn parse(text: &str) -> Result<Self, String> {
        let t = text.trim();
        if t.starts_with('{') {
            Self::from_json(t)
        } else {
            Self::from_line(t)
        }
    }

    /// 取字符串参数，支持多候选键名
    ///
    /// # 参数
    /// - `names`：按优先级排列的参数名候选
    ///
    /// # 返回值
    /// 非空字符串参数值
    pub fn str_arg(&self, names: &[&str]) -> Option<String> {
        for name in names {
            if let Some(v) = self.args.get(*name) {
                if let Some(s) = v.as_str() {
                    return Some(s.to_string());
                }
                if v.is_number() {
                    return Some(v.to_string());
                }
            }
        }
        None
    }

    /// 取必填字符串参数
    ///
    /// # 参数
    /// - `names`：参数名候选
    ///
    /// # 返回值
    /// 非空字符串，缺失时返回中文错误
    pub fn require_str(&self, names: &[&str]) -> Result<String, String> {
        self.str_arg(names)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("命令 {} 缺少必填参数 {}", self.id, names[0]))
    }

    /// 取布尔参数，兼容 bool、字符串 true/false/on/off/yes/no/1/0
    ///
    /// # 参数
    /// - `name`：参数名
    ///
    /// # 返回值
    /// 未提供或无法识别时返回 None
    pub fn bool_arg(&self, name: &str) -> Option<bool> {
        let v = self.args.get(name)?;
        if let Some(b) = v.as_bool() {
            return Some(b);
        }
        let s = v.as_str()?.trim().to_ascii_lowercase();
        match s.as_str() {
            "true" | "yes" | "on" | "1" | "是" | "开" | "显示" => Some(true),
            "false" | "no" | "off" | "0" | "否" | "关" | "隐藏" => Some(false),
            _ => None,
        }
    }

    /// 取整数参数
    ///
    /// # 参数
    /// - `name`：参数名
    ///
    /// # 返回值
    /// 未提供或非整数时返回 None
    pub fn int_arg(&self, name: &str) -> Option<usize> {
        let v = self.args.get(name)?;
        if let Some(n) = v.as_u64() {
            return Some(n as usize);
        }
        v.as_str()?.trim().parse::<usize>().ok()
    }

    /// 检查必填参数是否齐全并返回缺失的参数名列表
    ///
    /// # 返回值
    /// 缺失的必填参数名列表，为空表示可以直接执行
    pub fn missing_required(&self) -> Vec<String> {
        let Some(spec) = find_spec(&self.id) else {
            return vec!["命令名".to_string()];
        };
        spec.params
            .iter()
            .filter(|p| p.required)
            .filter(|p| self.str_arg(&[p.name]).map(|s| s.trim().is_empty()).unwrap_or(true))
            .map(|p| format!("{}（{}）", p.name, p.desc))
            .collect()
    }
}

/// 取规范化后的命令 id
fn spec_id_of(raw: &str) -> String {
    if let Some(spec) = resolve_exact(raw).or_else(|| resolve_fuzzy(raw)) {
        spec.id.to_string()
    } else {
        raw.trim().to_string()
    }
}

/// 按 id 精确查找命令定义
///
/// # 参数
/// - `id`：命令 id
///
/// # 返回值
/// 找到时返回静态引用
pub fn find_spec(id: &str) -> Option<&'static CommandSpec> {
    REGISTRY.iter().find(|s| s.id == id)
}

/// 精确匹配命令 id、中文标题或别名（大小写不敏感）
///
/// # 参数
/// - `raw`：原始命令名
///
/// # 返回值
/// 唯一精确命中的命令定义
pub fn resolve_exact(raw: &str) -> Option<&'static CommandSpec> {
    let needle = raw.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    REGISTRY.iter().find(|s| {
        s.id.to_lowercase() == needle
            || s.title.to_lowercase() == needle
            || s.aliases.iter().any(|a| a.to_lowercase() == needle)
    })
}

/// 模糊匹配命令：唯一前缀优先，其次唯一包含或子序列
///
/// # 参数
/// - `raw`：用户输入片段
///
/// # 返回值
/// 命中时返回命令定义
pub fn resolve_fuzzy(raw: &str) -> Option<&'static CommandSpec> {
    let needle = raw.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    let prefixed: Vec<_> = REGISTRY
        .iter()
        .filter(|s| {
            s.id.to_lowercase().starts_with(&needle)
                || s.aliases.iter().any(|a| a.to_lowercase().starts_with(&needle))
        })
        .collect();
    if prefixed.len() == 1 {
        return Some(prefixed[0]);
    }
    let exact_fuzzy: Vec<_> = REGISTRY
        .iter()
        .filter(|s| {
            s.id.to_lowercase().contains(&needle)
                || s.title.to_lowercase().contains(&needle)
                || s.aliases.iter().any(|a| a.to_lowercase().contains(&needle))
        })
        .collect();
    if exact_fuzzy.len() == 1 {
        return Some(exact_fuzzy[0]);
    }
    None
}

/// 在 tokens 前 1~3 个词组成的短语里匹配命令名，取最长匹配
///
/// # 参数
/// - `tokens`：分词后的命令行片段
///
/// # 返回值
/// 匹配到的命令定义与消耗的 token 数
fn match_command_prefix(tokens: &[String]) -> Result<(&'static CommandSpec, usize), String> {
    let max_n = tokens.len().min(3);
    for n in (1..=max_n).rev() {
        let phrase = tokens[..n].join(" ");
        if let Some(spec) = resolve_exact(&phrase) {
            return Ok((spec, n));
        }
    }
    if let Some(spec) = resolve_fuzzy(&tokens[0]) {
        return Ok((spec, 1));
    }
    let matches = search(&tokens[0], 4);
    if matches.is_empty() {
        Err(format!("找不到命令：{}（输入“所有命令”查看目录）", tokens[0]))
    } else {
        let names: Vec<&str> = matches.iter().map(|s| s.title).collect();
        Err(format!(
            "命令「{}」有多个候选：{}，请输入更完整的名称",
            tokens[0],
            names.join(" / ")
        ))
    }
}

/// 把位置参数映射到参数声明槽位，message/query/content 类参数自动吸收剩余文本
///
/// # 参数
/// - `spec`：目标命令定义
/// - `positional`：按顺序给出的位置参数
/// - `args`：输出参数表
fn map_positional_args(spec: &CommandSpec, positional: &[&str], args: &mut Map<String, Value>) {
    if positional.is_empty() {
        return;
    }
    let mut slot = 0;
    for (i, token) in positional.iter().enumerate() {
        let Some(param) = spec.params.get(slot) else {
            break;
        };
        let greedy = matches!(param.name, "message" | "content")
            || (slot + 1 == spec.params.len() && param.kind == "string");
        if greedy {
            let joined = positional[i..].join(" ");
            args.insert(param.name.to_string(), Value::String(joined));
            return;
        }
        args.insert(param.name.to_string(), Value::String((*token).to_string()));
        slot += 1;
    }
}

/// 按空白分词并支持单双引号包裹含空格内容
///
/// # 参数
/// - `input`：原始命令行
///
/// # 返回值
/// 分词结果
pub fn split_words(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;
    for ch in input.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            has_token = true;
        } else if ch.is_whitespace() {
            if has_token || !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
                has_token = false;
            }
        } else {
            cur.push(ch);
        }
    }
    if has_token || !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// 按关键字搜索命令，按相关度从高到低返回
///
/// # 参数
/// - `query`：搜索关键字（可带 `>` 前缀）
/// - `limit`：最大返回条数
///
/// # 返回值
/// 匹配的命令列表，分数相同的按目录顺序排列
pub fn search(query: &str, limit: usize) -> Vec<&'static CommandSpec> {
    let q = query.trim().trim_start_matches(['>', '/']).trim().to_lowercase();
    if q.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut scored: Vec<(i32, &'static CommandSpec)> = Vec::new();
    for spec in REGISTRY {
        if let Some(score) = score_spec(spec, &q) {
            scored.push((score, spec));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.id.cmp(b.1.id)));
    scored.into_iter().take(limit).map(|(_, s)| s).collect()
}

/// 计算单条命令对关键字的匹配分数，不匹配返回 None
fn score_spec(spec: &CommandSpec, q: &str) -> Option<i32> {
    let id = spec.id.to_lowercase();
    let title = spec.title.to_lowercase();
    if id == q || title == q {
        return Some(1000);
    }
    let mut best = 0;
    if id.starts_with(q) {
        best = best.max(700 - id.len() as i32);
    }
    if title.starts_with(q) {
        best = best.max(650);
    }
    if id.contains(q) || title.contains(q) || spec.category.to_lowercase() == q {
        best = best.max(480);
    }
    for alias in spec.aliases {
        let a = alias.to_lowercase();
        if a == q {
            best = best.max(900);
        } else if a.starts_with(q) {
            best = best.max(560);
        } else if a.contains(q) {
            best = best.max(420);
        }
    }
    if best == 0 && is_subsequence(q, &id) {
        best = 220;
    }
    if best == 0 && q.len() >= 2 {
        for alias in spec.aliases {
            if is_subsequence(q, &alias.to_lowercase()) {
                best = best.max(200);
            }
        }
    }
    if best > 0 { Some(best) } else { None }
}

/// 判断字符序列 needle 是否为 hay 的子序列
fn is_subsequence(needle: &str, hay: &str) -> bool {
    let mut chars = hay.chars();
    needle.chars().all(|nc| chars.by_ref().any(|hc| hc == nc))
}

/// 生成全部命令的 JSON 目录字符串，供 AI 工具发现与命令查询
///
/// # 返回值
/// JSON 数组字符串，每项包含 id、名称、分类、说明、参数与示例
pub fn catalog_json() -> String {
    let items: Vec<Value> = REGISTRY
        .iter()
        .map(|spec| {
            let params: Vec<Value> = spec
                .params
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "name": p.name,
                        "type": p.kind,
                        "required": p.required,
                        "description": p.desc,
                    })
                })
                .collect();
            serde_json::json!({
                "id": spec.id,
                "title": spec.title,
                "category": spec.category,
                "description": spec.description,
                "params": params,
            })
        })
        .collect();
    serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_string())
}

/* ---------- 跨线程命令桥：供外部 AI / 脚本线程投递命令并在 UI 线程执行 ---------- */

struct BridgeState {
    next_id: u64,
    inbox: VecDeque<(u64, CommandCall)>,
    results: VecDeque<(u64, Result<String, String>)>,
}

impl BridgeState {
    /// 创建空的桥接状态
    ///
    /// # 返回值
    /// 初始状态实例
    const fn new() -> Self {
        Self {
            next_id: 1,
            inbox: VecDeque::new(),
            results: VecDeque::new(),
        }
    }
}

static BRIDGE: Mutex<BridgeState> = Mutex::new(BridgeState::new());
static CONDVAR: Condvar = Condvar::new();
static UI_CTX: OnceLock<Mutex<Option<egui::Context>>> = OnceLock::new();

/// 绑定主窗口 egui 上下文，使外部线程投递命令后能立即唤醒界面刷新
///
/// # 参数
/// - `ctx`：主窗口上下文
pub fn bind_context(ctx: &egui::Context) {
    let cell = UI_CTX.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        *guard = Some(ctx.clone());
    }
}

/// 从任意线程异步投递一个命令到 UI 队列
///
/// # 参数
/// - `call`：待执行命令
///
/// # 返回值
/// 本次投递的请求编号，可用 `poll_result` 查询结果
pub fn submit(call: CommandCall) -> u64 {
    let id = {
        let mut guard = match BRIDGE.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let id = guard.next_id;
        guard.next_id += 1;
        guard.inbox.push_back((id, call));
        id
    };
    request_ui_repaint();
    id
}

/// 投递命令并阻塞当前非 UI 线程等待执行结果
///
/// # 参数
/// - `call`：待执行命令
/// - `timeout`：最长等待时间
///
/// # 返回值
/// 命令执行结果或超时错误
pub fn call_blocking(call: CommandCall, timeout: Duration) -> Result<String, String> {
    let id = submit(call);
    let deadline = Instant::now() + timeout;
    let mut guard = BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
    loop {
        if let Some(pos) = guard.results.iter().position(|(rid, _)| *rid == id) {
            return guard.results.remove(pos).map(|(_, r)| r).unwrap();
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("命令 {id} 执行超时（界面未处理或仍在忙）"));
        }
        let wait = deadline.saturating_duration_since(now).min(Duration::from_millis(200));
        let (next_guard, _) = CONDVAR
            .wait_timeout(guard, wait)
            .unwrap_or_else(|p| p.into_inner());
        guard = next_guard;
    }
}

/// 非阻塞读取指定请求的结果，读后移除（仅测试与非阻塞查询场景使用）
///
/// # 参数
/// - `request_id`：`submit` 返回的请求编号
///
/// # 返回值
/// 已有结果时返回 Ok/Err，尚未完成时返回 None
#[cfg(test)]
pub fn poll_result(request_id: u64) -> Option<Result<String, String>> {
    let mut guard = BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
    let pos = guard.results.iter().position(|(rid, _)| *rid == request_id)?;
    guard.results.remove(pos).map(|(_, r)| r)
}

/// 取出当前全部待执行命令，由 UI 线程每帧调用
///
/// # 返回值
/// 请求编号与命令调用的列表
pub fn take_inbox() -> Vec<(u64, CommandCall)> {
    let mut guard = BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
    guard.inbox.drain(..).collect()
}

/// 写回 UI 线程执行结果并唤醒等待线程
///
/// # 参数
/// - `request_id`：请求编号
/// - `result`：执行结果
pub fn complete(request_id: u64, result: Result<String, String>) {
    let mut guard = BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
    while guard.results.len() >= 500 {
        guard.results.pop_front();
    }
    guard.results.push_back((request_id, result));
    drop(guard);
    CONDVAR.notify_all();
}

/// 请求主界面立即重绘一帧以处理新投递命令
fn request_ui_repaint() {
    if let Some(cell) = UI_CTX.get() {
        if let Ok(guard) = cell.lock() {
            if let Some(ctx) = guard.as_ref() {
                ctx.request_repaint();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证 JSON 命令对象、顶层参数与数组参数三种解析形式
    #[test]
    fn json_call_supports_object_flat_and_positional_args() {
        let a = CommandCall::from_json("{\"cmd\":\"theme.set\",\"args\":{\"mode\":\"light\"}}").unwrap();
        assert_eq!(a.id, "theme.set");
        assert_eq!(a.str_arg(&["mode"]).as_deref(), Some("light"));

        let b = CommandCall::from_json("{\"cmd\":\"branch.checkout\",\"name\":\"main\"}").unwrap();
        assert_eq!(b.id, "branch.checkout");
        assert_eq!(b.require_str(&["name"]).unwrap(), "main");

        let c = CommandCall::from_json("{\"cmd\":\"theme.set\",\"args\":[\"浅色\"]}").unwrap();
        assert_eq!(c.id, "theme.set");
        assert_eq!(c.str_arg(&["mode"]).as_deref(), Some("浅色"));

        assert!(CommandCall::from_json("{\"args\":{}}").is_err());
        assert!(CommandCall::from_json("not json").is_err());
    }

    /// 验证命令行与中文别名解析、引号与贪婪 message 参数
    #[test]
    fn line_call_maps_chinese_aliases_and_greedy_message() {
        let a = CommandCall::from_line(">主题 浅色").unwrap();
        assert_eq!(a.id, "theme.set");
        assert_eq!(a.str_arg(&["mode"]).as_deref(), Some("浅色"));

        let b = CommandCall::from_line("切换分支 main").unwrap();
        assert_eq!(b.id, "branch.checkout");
        assert_eq!(b.str_arg(&["name"]).as_deref(), Some("main"));

        let c = CommandCall::from_line("commit 修复 登录空指针").unwrap();
        assert_eq!(c.id, "commit.create");
        assert_eq!(c.require_str(&["message"]).unwrap(), "修复 登录空指针");
        assert!(c.missing_required().is_empty());

        let d = CommandCall::from_line("tag.create v-rel \"release 1.0\"").unwrap();
        assert_eq!(d.id, "tag.create");
        assert_eq!(d.str_arg(&["name"]).as_deref(), Some("v-rel"));
        assert_eq!(d.str_arg(&["at"]).as_deref(), Some("release 1.0"));

        let missing = CommandCall::from_line("branch.checkout").unwrap();
        assert_eq!(missing.missing_required().len(), 1);
    }

    /// 验证搜索排序与命令目录 JSON 完整性
    #[test]
    fn search_ranks_exact_and_lists_catalog() {
        let res = search("theme", 5);
        assert!(res.iter().any(|s| s.id == "theme.set"));
        let top = search("浅色", 3);
        assert_eq!(top[0].id, "theme.set");
        assert!(search(">主题", 3).iter().any(|s| s.id == "theme.set"));

        let catalog = catalog_json();
        let parsed: Value = serde_json::from_str(&catalog).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), REGISTRY.len());
        assert!(arr.len() >= 60, "命令目录应覆盖全部主要功能");
    }

    /// 验证跨线程投递与完成回写可被正确消费
    #[test]
    fn bridge_submit_and_complete_roundtrip() {
        let id = submit(CommandCall::simple("repo.refresh"));
        let items = take_inbox();
        assert!(items.iter().any(|(rid, c)| *rid == id && c.id == "repo.refresh"));
        assert!(poll_result(id).is_none());
        complete(id, Ok("已刷新".to_string()));
        assert_eq!(poll_result(id), Some(Ok("已刷新".to_string())));
        assert!(poll_result(id).is_none());
    }
}
