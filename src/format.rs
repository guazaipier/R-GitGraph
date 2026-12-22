//! 视图共用的时间与标签格式化辅助函数

use chrono::{Local, TimeZone};

/// 把 Unix 时间戳格式化为相对时间（如“3 小时前”），久远提交回退为绝对日期
///
/// # 参数
/// - `ts`：提交时间戳，单位为秒
///
/// # 返回值
/// 时间文本，时间戳无效时返回空字符串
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

/// 把 Unix 时间戳格式化为本地时区时间 `YYYY-MM-DD HH:MM`
///
/// # 参数
/// - `ts`：提交时间戳，单位为秒
///
/// # 返回值
/// 时间文本，无效时间戳返回空字符串
pub fn absolute_time(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// 取提交哈希的前 8 个字符
///
/// # 参数
/// - `hash`：完整提交哈希
///
/// # 返回值
/// 截断后的短哈希
pub fn short_hash(hash: &str) -> String {
    hash.chars().take(8).collect()
}

/// 把提交信息拆成标题行与剩余正文
///
/// # 参数
/// - `message`：完整提交信息
///
/// # 返回值
/// 元组 (标题行, 去掉首尾空行的正文)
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

    /// 验证短哈希截断到 8 位且不足 8 位时原样返回
    #[test]
    fn short_hash_truncates() {
        assert_eq!(short_hash("0123456789abcdef"), "01234567");
        assert_eq!(short_hash("abc"), "abc");
    }

    /// 验证提交信息能正确拆出标题行与正文
    #[test]
    fn message_split() {
        assert_eq!(split_message("subject\n\nbody\nline"), ("subject", "body\nline"));
        assert_eq!(split_message("only subject"), ("only subject", ""));
    }
}
