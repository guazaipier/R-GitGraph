//! 统一差异解析与并排（修改前 | 修改后）行对齐
//!
//! parse_diff 把 git diff 输出解析成带旧、新行号的扁平行，单列差异视图逐行绘制；
//! build_side_rows 再把同样的行折叠成两列行：连续删除与新增逐行配对，块头与元信息横跨两列

pub const MAX_DIFF_LINES: usize = 6000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiffKind {
    Add,
    Del,
    Hunk,
    Meta,
    Context,
}

#[derive(Clone, Debug)]
pub struct DiffLine {
    pub kind: DiffKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub text: String,
}

/// 并排行中的一个单元格
#[derive(Clone, Debug)]
pub struct SideCell {
    /// 旧侧行号，仅左列使用
    pub old_no: Option<u32>,
    /// 新侧行号，仅右列使用
    pub new_no: Option<u32>,
    /// Context、左列 Del 或右列 Add
    pub kind: DiffKind,
    pub text: String,
}

/// 并排视图中的一行
#[derive(Clone, Debug)]
pub enum SideRow {
    /// 左列为修改前、右列为修改后，任一侧可为空（占位单元格）
    Pair {
        left: Option<SideCell>,
        right: Option<SideCell>,
    },
    /// 块头或元信息行，横跨两列绘制
    Span(DiffLine),
}

/// 从 `@@ -旧起点,行数 +新起点,行数 @@` 块头解析两侧起始行号
///
/// # 参数
/// - `line`：块头行文本
///
/// # 返回值
/// 元组 (旧文件起始行号, 新文件起始行号)，缺失时默认为 1
pub fn parse_hunk_header(line: &str) -> (u32, u32) {
    // 块头示例："@@ -12,5 +14,7 @@ 可选的上下文标题"
    let mut old_start = 1u32;
    let mut new_start = 1u32;
    for token in line.split_whitespace() {
        if let Some(rest) = token.strip_prefix('-') {
            old_start = rest
                .split(',')
                .next()
                .and_then(|n| n.parse::<u32>().ok())
                .unwrap_or(1);
        } else if let Some(rest) = token.strip_prefix('+') {
            new_start = rest
                .split(',')
                .next()
                .and_then(|n| n.parse::<u32>().ok())
                .unwrap_or(1);
        }
    }
    (old_start, new_start)
}

/// 把 `git diff` 输出解析为带行号与类型的差异行列表
///
/// # 参数
/// - `text`：统一差异文本
///
/// # 返回值
/// 差异行列表，超过 MAX_DIFF_LINES 时末尾追加截断提示行
pub fn parse_diff(text: &str) -> Vec<DiffLine> {
    let mut lines: Vec<DiffLine> = Vec::new();
    let mut old_no = 0u32;
    let mut new_no = 0u32;
    let mut in_hunk = false;
    let mut truncated = false;
    for raw in text.lines() {
        if lines.len() >= MAX_DIFF_LINES {
            truncated = true;
            break;
        }
        let cleaned: String = raw
            .replace('\t', "    ")
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .take(1200)
            .collect();
        if cleaned.starts_with("@@") {
            let (o, n) = parse_hunk_header(&cleaned);
            old_no = o;
            new_no = n;
            in_hunk = true;
            lines.push(DiffLine {
                kind: DiffKind::Hunk,
                old_no: None,
                new_no: None,
                text: cleaned,
            });
            continue;
        }
        if !in_hunk {
            if cleaned.trim().is_empty() && lines.is_empty() {
                continue;
            }
            lines.push(DiffLine {
                kind: DiffKind::Meta,
                old_no: None,
                new_no: None,
                text: cleaned,
            });
            continue;
        }
        if let Some(rest) = cleaned.strip_prefix('+') {
            lines.push(DiffLine {
                kind: DiffKind::Add,
                old_no: None,
                new_no: Some(new_no),
                text: rest.to_string(),
            });
            new_no += 1;
        } else if let Some(rest) = cleaned.strip_prefix('-') {
            lines.push(DiffLine {
                kind: DiffKind::Del,
                old_no: Some(old_no),
                new_no: None,
                text: rest.to_string(),
            });
            old_no += 1;
        } else if cleaned.starts_with('\\') {
            lines.push(DiffLine {
                kind: DiffKind::Meta,
                old_no: None,
                new_no: None,
                text: cleaned,
            });
        } else {
            let content = cleaned.strip_prefix(' ').unwrap_or(&cleaned).to_string();
            lines.push(DiffLine {
                kind: DiffKind::Context,
                old_no: Some(old_no),
                new_no: Some(new_no),
                text: content,
            });
            old_no += 1;
            new_no += 1;
        }
    }
    if truncated {
        lines.push(DiffLine {
            kind: DiffKind::Meta,
            old_no: None,
            new_no: None,
            text: format!("… （差异过长，仅显示前 {MAX_DIFF_LINES} 行）"),
        });
    }
    lines
}

/// 把单列差异行折叠成按行对齐的并排行
///
/// # 参数
/// - `lines`：已解析的差异行
///
/// # 返回值
/// 并排行列表，连续删除与新增逐行配对，行宽取两侧较长者
pub fn build_side_rows(lines: &[DiffLine]) -> Vec<SideRow> {
    let mut rows = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        match lines[i].kind {
            DiffKind::Hunk | DiffKind::Meta => {
                rows.push(SideRow::Span(lines[i].clone()));
                i += 1;
            }
            DiffKind::Context => {
                let line = &lines[i];
                rows.push(SideRow::Pair {
                    left: Some(SideCell {
                        old_no: line.old_no,
                        new_no: None,
                        kind: DiffKind::Context,
                        text: line.text.clone(),
                    }),
                    right: Some(SideCell {
                        old_no: None,
                        new_no: line.new_no,
                        kind: DiffKind::Context,
                        text: line.text.clone(),
                    }),
                });
                i += 1;
            }
            DiffKind::Del | DiffKind::Add => {
                let mut dels: Vec<&DiffLine> = Vec::new();
                let mut adds: Vec<&DiffLine> = Vec::new();
                while i < lines.len() && lines[i].kind == DiffKind::Del {
                    dels.push(&lines[i]);
                    i += 1;
                }
                while i < lines.len() && lines[i].kind == DiffKind::Add {
                    adds.push(&lines[i]);
                    i += 1;
                }
                let count = dels.len().max(adds.len());
                for k in 0..count {
                    let left = dels.get(k).map(|line| SideCell {
                        old_no: line.old_no,
                        new_no: None,
                        kind: DiffKind::Del,
                        text: line.text.clone(),
                    });
                    let right = adds.get(k).map(|line| SideCell {
                        old_no: None,
                        new_no: line.new_no,
                        kind: DiffKind::Add,
                        text: line.text.clone(),
                    });
                    rows.push(SideRow::Pair { left, right });
                }
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证解析器正确记录块头、上下文、删除与新增行的行号
    #[test]
    fn unified_parser_tracks_line_numbers() {
        let lines = parse_diff("@@ -3,2 +3,3 @@\n ctx\n-old\n+new\n+extra\n");
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0].kind, DiffKind::Hunk);
        assert_eq!(lines[1].old_no, Some(3));
        assert_eq!(lines[1].new_no, Some(3));
        assert_eq!(lines[2].old_no, Some(4));
        assert_eq!(lines[2].kind, DiffKind::Del);
        assert_eq!(lines[3].new_no, Some(4));
        assert_eq!(lines[4].new_no, Some(5));
    }

    /// 验证并排对齐把连续删除与新增逐行配对，多出的一侧补占位
    #[test]
    fn side_by_side_pairs_deletions_and_additions() {
        let lines = parse_diff("@@ -1,4 +1,4 @@\n ctx\n-a\n-b\n+x\n+y\n+z\n tail\n");
        let rows = build_side_rows(&lines);
        // 块头加 4 对：上下文、2 行替换、1 行额外新增、尾部
        assert_eq!(rows.len(), 6);
        assert!(matches!(&rows[0], SideRow::Span(line) if line.kind == DiffKind::Hunk));
        match &rows[1] {
            SideRow::Pair { left: Some(l), right: Some(r) } => {
                assert_eq!((l.old_no, r.new_no), (Some(1), Some(1)));
                assert_eq!(l.text, "ctx");
            }
            other => panic!("expected pair, got {other:?}"),
        }
        match &rows[3] {
            SideRow::Pair { left: Some(l), right: Some(r) } => {
                assert_eq!(l.kind, DiffKind::Del);
                assert_eq!(r.kind, DiffKind::Add);
                assert_eq!((l.old_no, r.new_no), (Some(3), Some(3)));
            }
            other => panic!("expected pair, got {other:?}"),
        }
        match &rows[4] {
            SideRow::Pair { left: None, right: Some(r) } => assert_eq!(r.text, "z"),
            other => panic!("expected add-only pair, got {other:?}"),
        }
        match &rows[5] {
            SideRow::Pair { left: Some(l), right: Some(r) } => {
                assert_eq!(l.text, "tail");
                assert_eq!(r.text, "tail");
            }
            other => panic!("expected tail pair, got {other:?}"),
        }
    }

    /// 验证纯删除段只在左列出现，右列全部补占位
    #[test]
    fn side_by_side_handles_pure_deletion_run() {
        let lines = parse_diff("@@ -1,2 +1,1 @@\n kept\n-gone1\n-gone2\n");
        let rows = build_side_rows(&lines);
        assert_eq!(rows.len(), 4);
        match &rows[2] {
            SideRow::Pair { left: Some(l), right: None } => assert_eq!(l.text, "gone1"),
            other => panic!("expected del-only pair, got {other:?}"),
        }
        match &rows[3] {
            SideRow::Pair { left: Some(l), right: None } => assert_eq!(l.text, "gone2"),
            other => panic!("expected del-only pair, got {other:?}"),
        }
    }
}
