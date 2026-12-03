//! 本地时区偏移（DESIGN.md：`SystemClock` 需要应用层注入本地 UTC 偏移 provider）。
//! Rust std 无时区数据库；`now()` 每次经本函数现查 `GetTimeZoneInformation`，
//! 夏令时切换或手工改时区后策略触发即时跟随（评审 S2）。

use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};

/// `GetTimeZoneInformation` 返回值：当前生效的是夏令时规则（`TIME_ZONE_ID_DAYLIGHT`）。
/// windows-sys 把该常量放在 `Win32_System_SystemServices` 特性下，此处按 API 文档内联，
/// 避免为一个常量多开特性。
const TIME_ZONE_ID_DAYLIGHT: u32 = 2;

/// 当前本地时间相对 UTC 的偏移秒数（含夏令时偏置）。
/// 查询失败按 UTC+0 处理（调度器仍可运行，仅策略触发时区回退为协调世界时）。
pub fn local_utc_offset_seconds() -> i64 {
    let mut info = TIME_ZONE_INFORMATION::default();
    // SAFETY: `info` 是可写的合法结构体，`GetTimeZoneInformation` 仅填充它。
    let status = unsafe { GetTimeZoneInformation(&mut info) };
    let mut bias_minutes = i64::from(info.Bias);
    if status == TIME_ZONE_ID_DAYLIGHT {
        bias_minutes += i64::from(info.DaylightBias);
    }
    -bias_minutes * 60
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_offset_is_within_valid_utc_range() {
        let offset = local_utc_offset_seconds();
        assert!(
            offset.unsigned_abs() <= 14 * 3600,
            "offset {offset}s out of range"
        );
        assert!(
            offset.unsigned_abs().is_multiple_of(60),
            "offset {offset}s not minute-aligned"
        );
    }
}
