//! Small time and label formatting helpers shared by the views.

use chrono::{Local, TimeZone};

/// Human readable relative time ("3 小时前"), falling back to an absolute date for old commits.
pub fn relative_time(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let now = Local::now().timestamp();
    let diff = now - ts;
    if diff < 0 {
        return absolute_time(ts);
    }
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    if diff < MINUTE {
        "刚刚".to_string()
    } else if diff < HOUR {
        format!("{} 分钟前", diff / MINUTE)
    } else if diff < DAY {
        format!("{} 小时前", diff / HOUR)
    } else if diff < 2 * DAY {
        "昨天".to_string()
    } else if diff < 30 * DAY {
        format!("{} 天前", diff / DAY)
    } else if diff < 365 * DAY {
        format!("{} 个月前", diff / (30 * DAY))
    } else {
        absolute_time(ts)
    }
}

/// `2026-12-22 11:20` in the local timezone.
pub fn absolute_time(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// First 8 characters of a commit hash.
pub fn short_hash(hash: &str) -> String {
    hash.chars().take(8).collect()
}

/// Split a commit message into its subject line and the remaining body.
pub fn split_message(message: &str) -> (&str, &str) {
    let trimmed = message.trim_end();
    match trimmed.split_once('\n') {
        Some((subject, body)) => (subject.trim_end(), body.trim_start_matches('\n').trim_end()),
        None => (trimmed.trim(), ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_hash_truncates() {
        assert_eq!(short_hash("0123456789abcdef"), "01234567");
        assert_eq!(short_hash("abc"), "abc");
    }

    #[test]
    fn message_split() {
        assert_eq!(split_message("subject\n\nbody\nline"), ("subject", "body\nline"));
        assert_eq!(split_message("only subject"), ("only subject", ""));
    }
}
