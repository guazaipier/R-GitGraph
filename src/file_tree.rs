//! 工作区文件树：把相对文件路径组织成目录树并维护展开与筛选后的可见行

use std::collections::{BTreeMap, HashSet};

/// 文件树中的一行可见内容
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRow {
    /// 缩进层级
    pub depth: usize,
    /// 显示名称，目录为目录名，文件为文件名
    pub name: String,
    /// 补充说明，筛选模式下显示所在目录，普通模式为空
    pub detail: String,
    /// 相对仓库根目录的正斜杠路径
    pub path: String,
    /// 是否为目录
    pub is_dir: bool,
    /// 目录当前是否展开，文件恒为 false
    pub expanded: bool,
}

/// 扁平化后的树条目
struct Entry {
    depth: usize,
    name: String,
    path: String,
    is_dir: bool,
}

/// 建树过程中的临时目录节点
#[derive(Default)]
struct BuildDir {
    dirs: BTreeMap<String, BuildDir>,
    files: Vec<String>,
}

/// 文件树模型：刷新路径时保留已展开的目录，仅把新出现的顶层目录默认展开
pub struct FileTree {
    entries: Vec<Entry>,
    dir_paths: Vec<String>,
    expanded: HashSet<String>,
    known_dirs: HashSet<String>,
    filter: String,
    visible: Vec<TreeRow>,
}

impl Default for FileTree {
    /// 构造空文件树
    ///
    /// # 返回值
    /// 不含任何路径的空模型
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            dir_paths: Vec::new(),
            expanded: HashSet::new(),
            known_dirs: HashSet::new(),
            filter: String::new(),
            visible: Vec::new(),
        }
    }
}

impl FileTree {
    /// 用工作区相对文件路径重建目录树并刷新可见行
    ///
    /// # 参数
    /// - `paths`：相对仓库根目录的文件路径列表
    pub fn set_paths<I>(&mut self, paths: I)
    where
        I: IntoIterator<Item = String>,
    {
        let mut root = BuildDir::default();
        let mut paths: Vec<String> = paths
            .into_iter()
            .map(|raw| raw.replace('\\', "/"))
            .filter(|path| !path.is_empty() && path != ".git" && !path.starts_with(".git/"))
            .collect();
        paths.sort();
        for path in &paths {
            insert_file(&mut root, path);
        }
        self.entries.clear();
        self.dir_paths.clear();
        flatten_dir("", &root, 0, &mut self.entries, &mut self.dir_paths);

        // 首次出现的顶层目录默认展开，已被用户收起的目录在刷新后保持收起
        let mut known = HashSet::new();
        for entry in &self.entries {
            if !entry.is_dir {
                continue;
            }
            known.insert(entry.path.clone());
            if !self.known_dirs.contains(&entry.path)
                && !entry.path.contains('/')
                && !self.expanded.contains(&entry.path)
            {
                self.expanded.insert(entry.path.clone());
            }
        }
        self.known_dirs = known;
        self.expanded
            .retain(|dir| self.dir_paths.iter().any(|item| item == dir));
        self.rebuild_visible();
    }

    /// 返回当前可见行列表
    ///
    /// # 返回值
    /// 按显示顺序排列的可见行切片
    pub fn visible_rows(&self) -> &[TreeRow] {
        &self.visible
    }

    /// 当前筛选文本
    ///
    /// # 返回值
    /// 未改动的筛选字符串引用
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// 更新筛选文本，非空时按文件路径做不区分大小写匹配
    ///
    /// # 参数
    /// - `filter`：新的筛选文本
    pub fn set_filter(&mut self, filter: &str) {
        if self.filter != filter {
            self.filter = filter.to_string();
            self.rebuild_visible();
        }
    }

    /// 切换一个目录的展开或收起状态
    ///
    /// # 参数
    /// - `path`：目录的相对路径
    pub fn toggle_dir(&mut self, path: &str) {
        if !self.expanded.remove(path) {
            self.expanded.insert(path.to_string());
        }
        self.rebuild_visible();
    }

    /// 展开全部目录
    pub fn expand_all(&mut self) {
        self.expanded = self.dir_paths.iter().cloned().collect();
        self.rebuild_visible();
    }

    /// 收起全部目录
    pub fn collapse_all(&mut self) {
        self.expanded.clear();
        self.rebuild_visible();
    }

    /// 按展开集合或筛选条件重新生成可见行
    fn rebuild_visible(&mut self) {
        self.visible.clear();
        let needle = self.filter.trim().to_lowercase();
        if !needle.is_empty() {
            let mut matched: Vec<&Entry> = self
                .entries
                .iter()
                .filter(|entry| !entry.is_dir && entry.path.to_lowercase().contains(&needle))
                .collect();
            matched.sort_by(|a, b| a.path.cmp(&b.path));
            for entry in matched {
                let detail = entry
                    .path
                    .rsplit_once('/')
                    .map(|(parent, _)| parent.to_string())
                    .unwrap_or_default();
                self.visible.push(TreeRow {
                    depth: 0,
                    name: entry.name.clone(),
                    detail,
                    path: entry.path.clone(),
                    is_dir: false,
                    expanded: false,
                });
            }
            return;
        }

        // 遇到收起的目录时跳过其所有子级，直到回到同级或更外层
        let mut hidden_below: Option<usize> = None;
        for entry in &self.entries {
            if let Some(hidden_depth) = hidden_below {
                if entry.depth > hidden_depth {
                    continue;
                }
                hidden_below = None;
            }
            let expanded = entry.is_dir && self.expanded.contains(&entry.path);
            if entry.is_dir && !expanded {
                hidden_below = Some(entry.depth);
            }
            self.visible.push(TreeRow {
                depth: entry.depth,
                name: entry.name.clone(),
                detail: String::new(),
                path: entry.path.clone(),
                is_dir: entry.is_dir,
                expanded,
            });
        }
    }
}

/// 把一条相对文件路径插入目录构建树
///
/// # 参数
/// - `dir`：当前目录节点
/// - `path`：相对文件路径
fn insert_file(dir: &mut BuildDir, path: &str) {
    insert_file_inner(dir, path, path);
}

/// 递归下钻目录层级，同时在叶子目录记录完整相对路径
///
/// # 参数
/// - `dir`：当前目录节点
/// - `remaining`：尚未下钻的路径段
/// - `full`：完整相对文件路径
fn insert_file_inner(dir: &mut BuildDir, remaining: &str, full: &str) {
    match remaining.split_once('/') {
        Some((head, rest)) if !head.is_empty() && !rest.is_empty() => {
            let child = dir.dirs.entry(head.to_string()).or_default();
            insert_file_inner(child, rest, full);
        }
        _ => dir.files.push(full.to_string()),
    }
}

/// 按目录在前、文件在后且各自按名称排序的顺序扁平化目录树
///
/// # 参数
/// - `dir_path`：当前目录的相对路径，根目录为空串
/// - `dir`：当前构建目录
/// - `depth`：缩进层级
/// - `out`：输出条目列表
/// - `dir_paths`：输出全部目录路径列表
fn flatten_dir(
    dir_path: &str,
    dir: &BuildDir,
    depth: usize,
    out: &mut Vec<Entry>,
    dir_paths: &mut Vec<String>,
) {
    for (name, child) in &dir.dirs {
        let path = if dir_path.is_empty() {
            name.clone()
        } else {
            format!("{dir_path}/{name}")
        };
        dir_paths.push(path.clone());
        out.push(Entry {
            depth,
            name: name.clone(),
            path: path.clone(),
            is_dir: true,
        });
        flatten_dir(&path, child, depth + 1, out, dir_paths);
    }
    for path in &dir.files {
        let name = path.rsplit('/').next().unwrap_or(path.as_str()).to_string();
        out.push(Entry {
            depth,
            name,
            path: path.clone(),
            is_dir: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造字符串列表
    ///
    /// # 参数
    /// - `items`：路径切片
    ///
    /// # 返回值
    /// String 列表
    fn owned(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// 返回当前可见行的相对路径列表
    ///
    /// # 返回值
    /// 可见行的相对路径
    fn visible_paths(tree: &FileTree) -> Vec<String> {
        tree.visible_rows().iter().map(|r| r.path.clone()).collect()
    }

    /// 验证目录排在文件前、收起隐藏子级且刷新保留收起状态
    #[test]
    fn dirs_sort_before_files_and_collapse_hides_descendants() {
        let mut tree = FileTree::default();
        tree.set_paths(owned(&[
            "src/app.rs",
            "src/nested/mod.rs",
            "README.md",
            "Cargo.toml",
            ".git/config",
        ]));
        // 顶层 src 默认展开，嵌套的 src/nested 保持收起
        assert_eq!(
            visible_paths(&tree),
            vec!["src", "src/nested", "src/app.rs", "Cargo.toml", "README.md"]
        );
        assert_eq!(tree.visible_rows()[2].name, "app.rs");

        tree.toggle_dir("src");
        assert_eq!(visible_paths(&tree), vec!["src", "Cargo.toml", "README.md"]);
        // 收起后用户手动展开仍保持展开
        tree.expand_all();
        assert_eq!(
            visible_paths(&tree),
            vec!["src", "src/nested", "src/nested/mod.rs", "src/app.rs", "Cargo.toml", "README.md"]
        );
        // 刷新路径不会把用户收起的目录重新展开
        tree.collapse_all();
        tree.set_paths(owned(&["src/app.rs", "README.md"]));
        assert_eq!(visible_paths(&tree), vec!["src", "README.md"]);
    }

    /// 验证筛选按路径不区分大小写匹配并附带所在目录
    #[test]
    fn filter_matches_case_insensitive_path_and_shows_parent() {
        let mut tree = FileTree::default();
        tree.collapse_all();
        tree.set_paths(owned(&["src/App.rs", "src/deep/main.rs", "docs/guide.md"]));
        tree.set_filter("src/");
        let rows = tree.visible_rows();
        assert_eq!(rows.len(), 2);
        assert!(!rows[0].is_dir);
        assert_eq!(rows[0].depth, 0);
        assert_eq!(rows[0].detail, "src");

        tree.set_filter("APP.RS");
        assert_eq!(tree.visible_rows().len(), 1);
        assert_eq!(tree.visible_rows()[0].name, "App.rs");
        assert_eq!(tree.visible_rows()[0].detail, "src");
    }
}
