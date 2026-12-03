const BYTES_PER_GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// 字节数到易读容量文本的格式化（二进制单位 `1024^3`）。
pub fn format_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return "容量未知".to_string();
    }

    let gib = bytes as f64 / BYTES_PER_GIB;
    if gib >= 1024.0 {
        format!("{:.1} TB", gib / 1024.0)
    } else {
        format!("{:.0} GB", gib)
    }
}

/// 卷用量文本，如 `"已用 123 GB / 共 466 GB"`；数据缺失或总量为 0 时返回空字符串。
pub fn format_usage(total_bytes: Option<u64>, used_bytes: Option<u64>) -> String {
    let (Some(total), Some(used)) = (total_bytes, used_bytes) else {
        return String::new();
    };
    if total == 0 {
        return String::new();
    }

    format!("已用 {} / 共 {}", format_bytes(used), format_bytes(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_bytes_formats_as_unknown() {
        assert_eq!(format_bytes(0), "容量未知");
    }

    #[test]
    fn gigabytes_and_terabytes_use_binary_units() {
        const GIB: u64 = 1024 * 1024 * 1024;
        assert_eq!(format_bytes(GIB), "1 GB");
        assert_eq!(format_bytes(500_000_000_000), "466 GB");
        assert_eq!(format_bytes(1023 * GIB), "1023 GB");
        assert_eq!(format_bytes(1024 * GIB), "1.0 TB");
        assert_eq!(format_bytes(2_000_398_934_016), "1.8 TB");
    }

    #[test]
    fn format_usage_handles_valid_and_missing_values() {
        assert_eq!(
            format_usage(Some(500_000_000_000), Some(400_000_000_000)),
            "已用 373 GB / 共 466 GB"
        );
        assert_eq!(format_usage(None, Some(100)), "");
        assert_eq!(format_usage(Some(0), Some(0)), "");
        assert_eq!(format_usage(Some(500_000_000_000), None), "");
    }
}
