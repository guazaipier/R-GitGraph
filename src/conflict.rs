//! Conflict marker parsing and reassembly for the interactive conflict resolver.
//!
//! A conflicted file is split into plain text segments and conflict hunks
//! (`<<<<<<< ours` / optional `||||||| base` / `=======` / `>>>>>>> theirs`). The user chooses
//! per hunk: ours, theirs, both, or custom text; `render` writes the chosen content back out.
//! Line endings are normalised to `\n` for editing and restored when the original used CRLF.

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
    /// Untouched text before / between / after conflicts, line endings already `\n`.
    Plain(String),
    Conflict(ConflictHunk),
}

/// How one conflict hunk should be resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Ours,
    Theirs,
    Both,
    Custom(String),
}

impl Default for Choice {
    fn default() -> Self {
        Choice::Ours
    }
}

pub fn had_crlf(text: &str) -> bool {
    text.contains("\r\n")
}

fn normalized(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// Splits file text into plain segments and conflict hunks. Unterminated markers are kept as
/// plain text so partially edited files never panic or lose content.
pub fn parse(text: &str) -> Vec<Segment> {
    let normalized = normalized(text);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut segments: Vec<Segment> = Vec::new();
    let mut plain = String::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        // `split('\n')` leaves a final empty element when the text ends with a newline.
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
            // 0 = ours, 1 = base (diff3), 2 = theirs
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
                    // Not a terminator we expect; fall through as content of the current side.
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
            // Unterminated marker: keep the whole block literally.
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

/// Number of conflict hunks in parsed segments.
pub fn conflict_count(segments: &[Segment]) -> usize {
    segments
        .iter()
        .filter(|segment| matches!(segment, Segment::Conflict(_)))
        .count()
}

/// Text one choice would produce for a hunk (without trailing newline handling concerns).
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

/// Reassembles the file from parsed segments and one choice per conflict hunk.
/// Returns `\n`-separated text; callers re-apply CRLF when `had_crlf` was true.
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

/// Restores CRLF line endings when the original file used them.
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
