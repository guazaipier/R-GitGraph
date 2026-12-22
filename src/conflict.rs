//! 交互式冲突解决器的冲突标记解析与重组
//!
//! 冲突文件拆成普通文本片段与冲突块（`<<<<<<< ours`、可选 `||||||| base`、`=======`、`>>>>>>> theirs`）
//! 用户逐块选择保留当前、传入、两者或自定义文本，render 再把选择写回文件
//! 编辑时换行统一为 `\n`，原文件使用 CRLF 时在输出阶段还原

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictHunk {
    pub ours_label: String,
    pub base_label: String,
    pub theirs_label: String,
    pub ours: Vec<String>,
    pub base: Vec<String>,
    pub theirs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Segment {
    /// 冲突前、冲突之间或冲突后的原始文本，换行已统一为 `\n`
    Plain(String),
    Conflict(ConflictHunk),
}

/// 单个冲突块的解决方式
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Ours,
    Theirs,
    Both,
    Custom(String),
}

impl Default for Choice {
    /// 默认保留当前侧
    fn default() -> Self {
        Choice::Ours
    }
}

/// 判断文本是否包含 CRLF 换行
///
/// # 参数
/// - `text`：文件文本
///
/// # 返回值
/// 含 `\r\n` 时返回 true
pub fn had_crlf(text: &str) -> bool {
    text.contains("\r\n")
}

/// 把 CRLF 换行统一为 LF
///
/// # 参数
/// - `text`：原始文本
///
/// # 返回值
/// 换行统一后的文本
fn normalized(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// 把文件文本拆分为普通片段与冲突块
///
/// # 参数
/// - `text`：文件文本，CRLF 会统一为 LF
///
/// # 返回值
/// 按原顺序排列的片段列表，未闭合的冲突块原样保留为普通文本
pub fn parse(text: &str) -> Vec<Segment> {
    let normalized = normalized(text);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut segments: Vec<Segment> = Vec::new();
    let mut plain = String::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        // 文本以换行结尾时 split('\n') 会留下一个末尾空元素
        if i + 1 == lines.len() && line.is_empty() {
            break;
        }
        if let Some(rest) = line.strip_prefix("<<<<<<<") {
            let ours_label = rest.trim().to_string();
            let mut ours: Vec<String> = Vec::new();
            let mut base: Vec<String> = Vec::new();
            let mut theirs: Vec<String> = Vec::new();
            let mut base_label = String::new();
            let mut theirs_label = String::new();
            // 0 表示当前侧，1 表示基准段（diff3），2 表示传入侧
            let mut state = 0u8;
            let mut j = i + 1;
            let mut closed = false;
            while j < lines.len() {
                let current = lines[j];
                if current.starts_with("|||||||") && state == 0 {
                    state = 1;
                    base_label = current[7..].trim().to_string();
                } else if current.starts_with("=======") && state <= 1 && current.trim_start_matches('=').trim().is_empty() {
                    state = 2;
                } else if let Some(end) = current.strip_prefix(">>>>>>>") {
                    if state == 2 {
                        theirs_label = end.trim().to_string();
                        closed = true;
                        break;
                    }
                    // 不是预期的结束标记，按当前侧内容继续收集
                    match state {
                        0 => ours.push(current.to_string()),
                        1 => base.push(current.to_string()),
                        _ => theirs.push(current.to_string()),
                    }
                } else {
                    match state {
                        0 => ours.push(current.to_string()),
                        1 => base.push(current.to_string()),
                        _ => theirs.push(current.to_string()),
                    }
                }
                j += 1;
            }
            if closed {
                if !plain.is_empty() {
                    segments.push(Segment::Plain(std::mem::take(&mut plain)));
                }
                segments.push(Segment::Conflict(ConflictHunk {
                    ours_label,
                    base_label,
                    theirs_label,
                    ours,
                    base,
                    theirs,
                }));
                i = j + 1;
                continue;
            }
            // 冲突块未闭合：整段按原样保留为普通文本
            for literal in &lines[i..=j.min(lines.len().saturating_sub(1))] {
                plain.push_str(literal);
                plain.push('\n');
            }
            i = j + 1;
            continue;
        }
        plain.push_str(line);
        plain.push('\n');
        i += 1;
    }
    if !plain.is_empty() {
        segments.push(Segment::Plain(plain));
    }
    segments
}

/// 统计解析结果中的冲突块数量
///
/// # 参数
/// - `segments`：解析后的片段列表
///
/// # 返回值
/// 冲突块个数
pub fn conflict_count(segments: &[Segment]) -> usize {
    segments
        .iter()
        .filter(|segment| matches!(segment, Segment::Conflict(_)))
        .count()
}

/// 计算某个选择对单个冲突块产生的文本，每行以换行结尾
///
/// # 参数
/// - `hunk`：冲突块
/// - `choice`：解决方式
///
/// # 返回值
/// 该选择对应的文本
pub fn choice_text(hunk: &ConflictHunk, choice: &Choice) -> String {
    let join = |lines: &[String]| -> String {
        let mut text = lines.join("\n");
        if !lines.is_empty() {
            text.push('\n');
        }
        text
    };
    match choice {
        Choice::Ours => join(&hunk.ours),
        Choice::Theirs => join(&hunk.theirs),
        Choice::Both => {
            let mut text = join(&hunk.ours);
            text.push_str(&join(&hunk.theirs));
            text
        }
        Choice::Custom(text) => {
            if text.is_empty() {
                String::new()
            } else if text.ends_with('\n') {
                text.clone()
            } else {
                format!("{text}\n")
            }
        }
    }
}

/// 按每个冲突块的选择把片段重新拼成完整文件
///
/// # 参数
/// - `segments`：解析后的片段列表
/// - `choices`：与冲突块顺序对应的选择，缺失时默认保留当前侧
///
/// # 返回值
/// 以 `\n` 分隔的文本，调用方根据 had_crlf 决定是否还原 CRLF
pub fn render(segments: &[Segment], choices: &[Choice]) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    for segment in segments {
        match segment {
            Segment::Plain(text) => out.push_str(text),
            Segment::Conflict(hunk) => {
                let choice = choices.get(index).cloned().unwrap_or_default();
                out.push_str(&choice_text(hunk, &choice));
                index += 1;
            }
        }
    }
    out
}

/// 原文使用 CRLF 时把输出换行还原为 CRLF
///
/// # 参数
/// - `text`：以 `\n` 分隔的文本
/// - `crlf`：原文件是否使用 CRLF
///
/// # 返回值
/// 还原换行后的文本
pub fn apply_eol(text: &str, crlf: bool) -> String {
    if crlf {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "head\n<<<<<<< HEAD\nours 1\nours 2\n=======\ntheirs 1\n>>>>>>> feature\nmid\n<<<<<<< HEAD\nA\n=======\nB\n>>>>>>> feature\ntail\n";

    /// 验证普通文本片段与多个冲突块按原顺序解析，标签与两侧内容正确
    #[test]
    fn parses_two_conflicts_and_plain_segments() {
        let segments = parse(SAMPLE);
        assert_eq!(conflict_count(&segments), 2);
        match &segments[0] {
            Segment::Plain(text) => assert_eq!(text, "head\n"),
            other => panic!("expected plain, got {other:?}"),
        }
        match &segments[1] {
            Segment::Conflict(hunk) => {
                assert_eq!(hunk.ours_label, "HEAD");
                assert_eq!(hunk.theirs_label, "feature");
                assert_eq!(hunk.ours, vec!["ours 1", "ours 2"]);
                assert_eq!(hunk.theirs, vec!["theirs 1"]);
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        match &segments[2] {
            Segment::Plain(text) => assert_eq!(text, "mid\n"),
            other => panic!("expected plain, got {other:?}"),
        }
    }

    /// 验证保留当前、传入、两者与自定义四种选择都能正确重组文本
    #[test]
    fn renders_each_choice_kind() {
        let segments = parse(SAMPLE);
        let ours = render(&segments, &[Choice::Ours, Choice::Ours]);
        assert_eq!(ours, "head\nours 1\nours 2\nmid\nA\ntail\n");
        let theirs = render(&segments, &[Choice::Theirs, Choice::Theirs]);
        assert_eq!(theirs, "head\ntheirs 1\nmid\nB\ntail\n");
        let both = render(&segments, &[Choice::Both, Choice::Theirs]);
        assert_eq!(both, "head\nours 1\nours 2\ntheirs 1\nmid\nB\ntail\n");
        let custom = render(
            &segments,
            &[Choice::Custom("merged".into()), Choice::Theirs],
        );
        assert_eq!(custom, "head\nmerged\nmid\nB\ntail\n");
    }

    /// 验证 diff3 基准段被解析保存，重组时只输出所选侧
    #[test]
    fn diff3_base_section_is_parsed_and_ignored_on_render() {
        let text = "<<<<<<< HEAD\nours\n||||||| base\nold\n=======\ntheirs\n>>>>>>> other\n";
        let segments = parse(text);
        match &segments[0] {
            Segment::Conflict(hunk) => {
                assert_eq!(hunk.base_label, "base");
                assert_eq!(hunk.base, vec!["old"]);
                assert_eq!(hunk.ours, vec!["ours"]);
                assert_eq!(hunk.theirs, vec!["theirs"]);
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        assert_eq!(render(&segments, &[Choice::Theirs]), "theirs\n");
    }

    /// 验证未闭合的冲突标记整段按普通文本保留
    #[test]
    fn unterminated_marker_is_kept_as_plain_text() {
        let text = "before\n<<<<<<< HEAD\nbroken without end\n";
        let segments = parse(text);
        assert_eq!(conflict_count(&segments), 0);
        match &segments[0] {
            Segment::Plain(plain) => {
                assert!(plain.contains("<<<<<<< HEAD"));
                assert!(plain.contains("broken without end"));
            }
            other => panic!("expected plain, got {other:?}"),
        }
    }

    /// 验证 CRLF 文件解析后再按原换行还原能往返一致
    #[test]
    fn crlf_roundtrip() {
        let crlf_text = "a\r\n<<<<<<< HEAD\r\nx\r\n=======\r\ny\r\n>>>>>>> b\r\nz\r\n";
        assert!(had_crlf(crlf_text));
        let segments = parse(crlf_text);
        let rendered = render(&segments, &[Choice::Theirs]);
        assert_eq!(apply_eol(&rendered, true), "a\r\ny\r\nz\r\n");
        assert_eq!(apply_eol(&rendered, false), "a\ny\nz\n");
    }
}
