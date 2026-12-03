//! 定时调度（DESIGN.md 2.6）：纯日期计算 + 可注入时钟/定时器缝隙 + 进程内调度编排。
//! 无 Win32/chrono 依赖：本地日历运算用 std 整数实现（DST 无关的日粒度算术）。

use crate::core::store::{DayOfWeekMask, DiskSchedule, ScheduleTime};

/// 本地日期时间：距 1970-01-01 的整天数 + 当日内秒数，按字典序即时间序。
/// 仅承载日历算术（无时区换算、DST 无关），供定时策略纯函数与时钟实现复用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LocalDateTime {
    day: i64,
    second_of_day: u32,
}

/// 每天的秒数（无闰秒模型，与 C# DateTime 日算术一致）。
const SECONDS_PER_DAY: i64 = 86_400;

impl LocalDateTime {
    /// 由公历日期时间构造；日期/时间分量不合法（如 2 月 30 日、24 时）返回 `None`。
    pub fn from_civil(
        year: i64,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> Option<Self> {
        if !(1..=12).contains(&month)
            || !(1..=days_in_month(year, month)).contains(&day)
            || hour > 23
            || minute > 59
            || second > 59
        {
            return None;
        }
        let time_seconds = hour * 3600 + minute * 60 + second;
        Some(Self {
            day: days_from_civil(year, month, day),
            second_of_day: time_seconds,
        })
    }

    /// 分解为公历 `(年, 月, 日, 时, 分, 秒)`。
    pub fn to_civil(self) -> (i64, u32, u32, u32, u32, u32) {
        let (year, month, day) = civil_from_days(self.day);
        let seconds = self.second_of_day;
        (
            year,
            month,
            day,
            seconds / 3600,
            seconds % 3600 / 60,
            seconds % 60,
        )
    }

    /// 当天星期对应的 `DayOfWeekMask` 位。
    pub fn weekday_mask(self) -> DayOfWeekMask {
        // 1970-01-01（day 0）是周四，即距周日 4 天。
        const MASKS: [DayOfWeekMask; 7] = [
            DayOfWeekMask::SUNDAY,
            DayOfWeekMask::MONDAY,
            DayOfWeekMask::TUESDAY,
            DayOfWeekMask::WEDNESDAY,
            DayOfWeekMask::THURSDAY,
            DayOfWeekMask::FRIDAY,
            DayOfWeekMask::SATURDAY,
        ];
        MASKS[(self.day + 4).rem_euclid(7) as usize]
    }

    /// 当日 00:00:00。
    pub fn start_of_day(self) -> Self {
        Self {
            day: self.day,
            second_of_day: 0,
        }
    }

    /// 整日加减（保持当日内秒数不变）。
    pub fn add_days(self, days: i64) -> Self {
        Self {
            day: self.day + days,
            second_of_day: self.second_of_day,
        }
    }

    /// 秒数回退，允许跨回前一日（归一化到当日 0..86400 秒）。
    pub fn minus_seconds(self, seconds: i64) -> Self {
        Self::from_unix_seconds(total_seconds(self) - seconds)
    }

    /// 当天 + 指定策略时刻（`at` 始终 < 24h，直接并入当日内秒数）。
    pub fn with_time(self, at: ScheduleTime) -> Self {
        Self {
            day: self.day,
            second_of_day: u32::from(at.hour) * 3600 + u32::from(at.minute) * 60 + u32::from(at.second),
        }
    }

    /// 本时刻到 `later` 的间隔秒数；`later` 不晚于本时刻返回 `None`。
    pub fn seconds_until(self, later: Self) -> Option<u64> {
        total_seconds(later).checked_sub(total_seconds(self)).and_then(|delta| u64::try_from(delta).ok())
    }

    /// 由 UNIX 秒（可含本地时区偏移后的"伪 UNIX 秒"）构造。
    pub fn from_unix_seconds(unix_seconds: i64) -> Self {
        Self {
            day: unix_seconds.div_euclid(SECONDS_PER_DAY),
            second_of_day: unix_seconds.rem_euclid(SECONDS_PER_DAY) as u32,
        }
    }
}

fn total_seconds(value: LocalDateTime) -> i64 {
    value.day * SECONDS_PER_DAY + i64::from(value.second_of_day)
}

/// 下次触发时刻纯函数（DESIGN.md 第 5 节可测重点）：由策略的星期集合与时刻，
/// 计算严格晚于参考时刻的下一次本地触发时间；跨天/跨周/闰日由日历加法自然处理。
pub struct ScheduleCalculator;

impl ScheduleCalculator {
    /// 计算 `schedule` 在 `from` 之后的下次触发时刻；星期集合为空时返回 `None`。
    /// 恰好等于 `from` 视为已过（避免同一时刻重复触发）。
    pub fn next_occurrence(
        schedule: &DiskSchedule,
        from: &LocalDateTime,
    ) -> Option<LocalDateTime> {
        if schedule.days.is_empty() {
            return None;
        }

        // 8 天窗口（今天起算，含下周期同日）必覆盖全部星期；days 非空时循环内必返回。
        for offset in 0..=7i64 {
            let day = from.start_of_day().add_days(offset);
            if !schedule.days.contains(day.weekday_mask()) {
                continue;
            }
            let candidate = day.with_time(schedule.at);
            if candidate > *from {
                return Some(candidate);
            }
        }

        None
    }
}

/// 公历 → 距 1970-01-01 的整天数（Howard Hinnant 算法，proleptic Gregorian）。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let year_of_era = y - era * 400; // [0, 399]
    let month_index = if month > 2 { month - 3 } else { month + 9 }; // [0, 11]
    let day_of_year =
        (153 * i64::from(month_index) + 2) / 5 + i64::from(day) - 1; // [0, 365]
    let day_of_era = year_of_era * 365
        + year_of_era / 4
        - year_of_era / 100
        + day_of_year; // [0, 146096]
    era * 146_097 + day_of_era - 719_468
}

/// 距 1970-01-01 的整天数 → 公历 `(年, 月, 日)`。
fn civil_from_days(day: i64) -> (i64, u32, u32) {
    let z = day + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365; // [0, 399]
    let y = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100); // [0, 365]
    let month_prime = (5 * day_of_year + 2) / 153; // [0, 11]
    let day_of_month = day_of_year - (153 * month_prime + 2) / 5 + 1; // [1, 31]
    let month = if month_prime < 10 { month_prime + 3 } else { month_prime - 9 }; // [1, 12]
    let year = if month <= 2 { y + 1 } else { y };
    (
        year,
        u32::try_from(month).expect("month in range"),
        u32::try_from(day_of_month).expect("day in range"),
    )
}

fn is_leap_year(year: i64) -> bool {
    year.rem_euclid(400) == 0 || (year.rem_euclid(4) == 0 && year.rem_euclid(100) != 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::store::ScheduleTargetState;

    #[test]
    fn local_date_time_maps_civil_dates_and_weekdays_across_anchors() {
        // 1970-01-01 是周四。
        let epoch = LocalDateTime::from_civil(1970, 1, 1, 0, 0, 0).unwrap();
        assert_eq!(epoch.weekday_mask(), DayOfWeekMask::THURSDAY);
        assert_eq!(epoch.to_civil(), (1970, 1, 1, 0, 0, 0));

        // 2026-11-06 是周五（与 legacy 用例同一真值）。
        let friday = LocalDateTime::from_civil(2026, 11, 6, 10, 0, 0).unwrap();
        assert_eq!(friday.weekday_mask(), DayOfWeekMask::FRIDAY);
        assert_eq!(
            LocalDateTime::from_civil(2026, 11, 8, 8, 0, 0).unwrap().weekday_mask(),
            DayOfWeekMask::SUNDAY
        );

        // 2028-02-29 是闰日（周二）。
        let leap_tuesday = LocalDateTime::from_civil(2028, 2, 29, 0, 0, 0).unwrap();
        assert_eq!(leap_tuesday.weekday_mask(), DayOfWeekMask::TUESDAY);
        assert_eq!(leap_tuesday.to_civil(), (2028, 2, 29, 0, 0, 0));
    }

    #[test]
    fn local_date_time_day_and_second_arithmetic_crosses_boundaries() {
        // 跨月/跨年：2026-12-31 + 1 天 = 2027-01-01。
        let new_years_eve = LocalDateTime::from_civil(2026, 12, 31, 23, 30, 0).unwrap();
        assert_eq!(
            new_years_eve.add_days(1).to_civil(),
            (2027, 1, 1, 23, 30, 0)
        );

        // 减秒回落到前一天深夜。
        let midnight = LocalDateTime::from_civil(2027, 1, 1, 0, 0, 30).unwrap();
        assert_eq!(
            midnight.minus_seconds(60).to_civil(),
            (2026, 12, 31, 23, 59, 30)
        );

        // 间隔秒数：含跨天，早于自身则 None。
        let morning = LocalDateTime::from_civil(2026, 11, 6, 10, 0, 0).unwrap();
        let night = LocalDateTime::from_civil(2026, 11, 6, 23, 30, 0).unwrap();
        assert_eq!(morning.seconds_until(night), Some(13 * 3600 + 30 * 60));
        assert_eq!(night.seconds_until(morning), None);
        assert_eq!(morning.seconds_until(morning), Some(0));

        // 整周加减后星期不变。
        assert_eq!(
            morning.add_days(7).weekday_mask(),
            DayOfWeekMask::FRIDAY
        );
    }

    #[test]
    fn local_date_time_maps_unix_seconds_across_epoch_boundaries() {
        assert_eq!(
            LocalDateTime::from_unix_seconds(0).to_civil(),
            (1970, 1, 1, 0, 0, 0)
        );
        assert_eq!(
            LocalDateTime::from_unix_seconds(-1).to_civil(),
            (1969, 12, 31, 23, 59, 59)
        );

        // 本地时区偏移换算：UTC 16:00 + 8h 落到次日 00:00（伪 UNIX 秒 → 本地历）。
        let utc_afternoon = LocalDateTime::from_civil(2025, 11, 6, 16, 0, 0).unwrap();
        let unix = utc_afternoon.day * SECONDS_PER_DAY + i64::from(utc_afternoon.second_of_day);
        assert_eq!(LocalDateTime::from_unix_seconds(unix), utc_afternoon);
        assert_eq!(
            LocalDateTime::from_unix_seconds(unix + 8 * 3600).to_civil(),
            (2025, 11, 7, 0, 0, 0)
        );
    }

    #[test]
    fn next_occurrence_returns_later_slot_today_or_falls_to_same_weekday_next_week() {
        // 2026-11-06 是周五。
        let friday_morning = LocalDateTime::from_civil(2026, 11, 6, 10, 0, 0).unwrap();

        let today = ScheduleCalculator::next_occurrence(
            &schedule(DayOfWeekMask::FRIDAY, 23, 30),
            &friday_morning,
        );
        assert_eq!(
            today.map(|t| t.to_civil()),
            Some((2026, 11, 6, 23, 30, 0))
        );

        // 今日时刻已过 → 顺延下周同日。
        let next_week = ScheduleCalculator::next_occurrence(
            &schedule(DayOfWeekMask::FRIDAY, 9, 0),
            &friday_morning,
        );
        assert_eq!(
            next_week.map(|t| t.to_civil()),
            Some((2026, 11, 13, 9, 0, 0))
        );

        // 未勾选任何星期 → 永不触发。
        assert_eq!(
            ScheduleCalculator::next_occurrence(
                &schedule(DayOfWeekMask::NONE, 23, 30),
                &friday_morning
            ),
            None
        );
    }

    #[test]
    fn next_occurrence_candidate_exactly_equal_is_considered_passed() {
        let exact = LocalDateTime::from_civil(2026, 11, 6, 23, 30, 0).unwrap();
        let next =
            ScheduleCalculator::next_occurrence(&schedule(DayOfWeekMask::EVERY_DAY, 23, 30), &exact);
        assert_eq!(
            next.map(|t| t.to_civil()),
            Some((2026, 11, 7, 23, 30, 0))
        );
    }

    #[test]
    fn next_occurrence_crosses_days_weeks_and_masks() {
        // 周五深夜 → 周六凌晨。
        let late_friday = LocalDateTime::from_civil(2026, 11, 6, 23, 50, 0).unwrap();
        let tomorrow =
            ScheduleCalculator::next_occurrence(&schedule(DayOfWeekMask::SATURDAY, 0, 10), &late_friday);
        assert_eq!(
            tomorrow.map(|t| t.to_civil()),
            Some((2026, 11, 7, 0, 10, 0))
        );

        // 周四午后 → 周六凌晨（周末掩码跳过周五）。
        let thursday = LocalDateTime::from_civil(2026, 11, 5, 12, 0, 0).unwrap();
        let weekend = ScheduleCalculator::next_occurrence(
            &schedule(DayOfWeekMask::SATURDAY | DayOfWeekMask::SUNDAY, 2, 0),
            &thursday,
        );
        assert_eq!(
            weekend.map(|t| t.to_civil()),
            Some((2026, 11, 7, 2, 0, 0))
        );

        // 周六上午 → 次日上午（周日掩码跨周）。
        let saturday = LocalDateTime::from_civil(2026, 11, 7, 10, 0, 0).unwrap();
        let sunday =
            ScheduleCalculator::next_occurrence(&schedule(DayOfWeekMask::SUNDAY, 8, 0), &saturday);
        assert_eq!(
            sunday.map(|t| t.to_civil()),
            Some((2026, 11, 8, 8, 0, 0))
        );
    }

    #[test]
    fn next_occurrence_handles_leap_day_boundaries() {
        // 2028-02-29 是闰日（周二）：周三凌晨落到 3 月 1 日。
        let leap_night = LocalDateTime::from_civil(2028, 2, 29, 23, 0, 0).unwrap();
        let wednesday =
            ScheduleCalculator::next_occurrence(&schedule(DayOfWeekMask::WEDNESDAY, 0, 30), &leap_night);
        assert_eq!(
            wednesday.map(|t| t.to_civil()),
            Some((2028, 3, 1, 0, 30, 0))
        );

        // 闰日前的周一 → 闰日周二。
        let pre_leap_monday = LocalDateTime::from_civil(2028, 2, 28, 10, 0, 0).unwrap();
        let tuesday =
            ScheduleCalculator::next_occurrence(&schedule(DayOfWeekMask::TUESDAY, 8, 0), &pre_leap_monday);
        assert_eq!(
            tuesday.map(|t| t.to_civil()),
            Some((2028, 2, 29, 8, 0, 0))
        );
    }

    #[test]
    fn local_date_time_rejects_nonexistent_dates() {
        assert!(LocalDateTime::from_civil(2028, 2, 30, 0, 0, 0).is_none());
        assert!(LocalDateTime::from_civil(2100, 2, 29, 0, 0, 0).is_none());
        assert!(LocalDateTime::from_civil(2027, 2, 29, 0, 0, 0).is_none());
        assert!(LocalDateTime::from_civil(2026, 13, 1, 0, 0, 0).is_none());
        assert!(LocalDateTime::from_civil(2026, 11, 6, 24, 0, 0).is_none());
        assert!(LocalDateTime::from_civil(2026, 11, 6, 10, 60, 0).is_none());
    }

    fn schedule(days: DayOfWeekMask, hour: u8, minute: u8) -> DiskSchedule {
        DiskSchedule {
            id: "s1".to_string(),
            serial_number: "HDD1".to_string(),
            at: ScheduleTime::from_hm(hour, minute).unwrap(),
            days,
            target: ScheduleTargetState::Sleep,
        }
    }
}
