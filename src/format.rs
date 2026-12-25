use std::num::NonZeroU32;

/// 格式化字节数为人类可读的字符串（KiB / MiB / GiB / TiB）
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;

    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 格式化传输速率（bytes/s）
pub fn format_speed(bps: u64) -> String {
    if bps == 0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", format_bytes(bps))
}

/// 格式化剩余时间（秒）
pub fn format_eta(secs: Option<u64>) -> String {
    let Some(s) = secs else {
        return "∞".to_string();
    };
    if s >= 86400 * 30 {
        return "∞".to_string();
    }
    let days = s / 86400;
    let hours = (s % 86400) / 3600;
    let mins = (s % 3600) / 60;
    let secs = s % 60;

    if days > 0 {
        format!("{days}天 {hours}时")
    } else if hours > 0 {
        format!("{hours}时 {mins}分")
    } else if mins > 0 {
        format!("{mins}分 {secs}秒")
    } else {
        format!("{secs}秒")
    }
}

/// 格式化分享率
pub fn format_ratio(uploaded: u64, downloaded: u64) -> String {
    if downloaded == 0 {
        if uploaded > 0 {
            "∞".to_string()
        } else {
            "0.00".to_string()
        }
    } else {
        format!("{:.2}", uploaded as f64 / downloaded as f64)
    }
}

/// 将 KiB/s 转换为 librqbit 需要的 bytes/s（0 表示不限速）
pub fn kib_to_bps(kib_per_sec: u32) -> Option<NonZeroU32> {
    if kib_per_sec == 0 {
        None
    } else {
        NonZeroU32::new(kib_per_sec.saturating_mul(1024))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1024 * 1024 * 5), "5.00 MiB");
        assert_eq!(format_bytes(1024 * 1024 * 1024 * 2), "2.00 GiB");
    }

    #[test]
    fn test_format_eta() {
        assert_eq!(format_eta(None), "∞");
        assert_eq!(format_eta(Some(45)), "45秒");
        assert_eq!(format_eta(Some(125)), "2分 5秒");
        assert_eq!(format_eta(Some(3661)), "1时 1分");
    }
}
