//! 定时调度（DESIGN.md 2.6）：纯日期计算 + 可注入时钟/定时器缝隙 + 进程内调度编排。
//! 无 Win32/chrono 依赖：本地日历运算用 std 整数实现（DST 无关的日粒度算术）。

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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

/// 可注入时钟缝隙：调度器以本地时间计算触发时刻，测试用固定时钟驱动。
pub trait Clock: Send + Sync {
    /// 当前本地时间。
    fn now(&self) -> LocalDateTime;
}

impl<T: Clock + ?Sized> Clock for &T {
    fn now(&self) -> LocalDateTime {
        (**self).now()
    }
}

impl<T: Clock + ?Sized> Clock for Arc<T> {
    fn now(&self) -> LocalDateTime {
        (**self).now()
    }
}

/// 系统时钟（std）：本地时间 = UNIX 秒 + 固定时区偏移。
/// Rust std 无时区数据库；本地偏移由应用层（Win32 `GetTimeZoneInformation`）注入，
/// 目标环境中国大陆（UTC+8）无夏令时，固定偏移即可精确表达本地历。
pub struct SystemClock {
    local_offset_seconds: i64,
}

impl SystemClock {
    pub const fn new(local_offset_seconds: i64) -> Self {
        Self {
            local_offset_seconds,
        }
    }

    /// 纯换算：UNIX 秒 + 本地偏移 → 本地日期时间。
    pub fn local_from_unix(unix_seconds: i64, local_offset_seconds: i64) -> LocalDateTime {
        LocalDateTime::from_unix_seconds(unix_seconds + local_offset_seconds)
    }
}

impl Clock for SystemClock {
    fn now(&self) -> LocalDateTime {
        let unix_seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        Self::local_from_unix(unix_seconds, self.local_offset_seconds)
    }
}

/// 一次性定时器缝隙：调度器只安排"最近一次触发"，到期回调在后台线程执行；
/// 重复调用 `schedule_once` 覆盖先前未决的安排，`cancel` 取消未决安排。
pub trait ScheduleTimer: Send + Sync {
    /// 安排一次到期回调。
    fn schedule_once(&self, delay: Duration, callback: Box<dyn FnOnce() + Send>);

    /// 取消未决的安排。
    fn cancel(&self);
}

impl<T: ScheduleTimer + ?Sized> ScheduleTimer for &T {
    fn schedule_once(&self, delay: Duration, callback: Box<dyn FnOnce() + Send>) {
        (**self).schedule_once(delay, callback)
    }
    fn cancel(&self) {
        (**self).cancel()
    }
}

impl<T: ScheduleTimer + ?Sized> ScheduleTimer for Arc<T> {
    fn schedule_once(&self, delay: Duration, callback: Box<dyn FnOnce() + Send>) {
        (**self).schedule_once(delay, callback)
    }
    fn cancel(&self) {
        (**self).cancel()
    }
}

struct PendingWork {
    due: Instant,
    callback: Box<dyn FnOnce() + Send>,
}

#[derive(Default)]
struct TimerState {
    pending: Option<PendingWork>,
    shutdown: bool,
}

/// std 线程 + Condvar 的一次性可取消定时器（DESIGN.md：替代 .NET `System.Threading.Timer`）。
/// 回调在专用工作线程上执行；执行期间到达的新安排在下一次循环取出。
pub struct StdScheduleTimer {
    state: Arc<Mutex<TimerState>>,
    wake: Arc<Condvar>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl StdScheduleTimer {
    pub fn new() -> Self {
        let state = Arc::new(Mutex::new(TimerState::default()));
        let wake = Arc::new(Condvar::new());
        let worker_state = Arc::clone(&state);
        let worker_wake = Arc::clone(&wake);
        let handle = std::thread::Builder::new()
            .name("sleepy-hdd-schedule-timer".to_string())
            .spawn(move || Self::worker_loop(&worker_state, &worker_wake))
            .expect("spawn schedule timer worker");
        Self {
            state,
            wake,
            worker: Mutex::new(Some(handle)),
        }
    }

    fn worker_loop(state: &Mutex<TimerState>, wake: &Condvar) {
        loop {
            let callback = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if guard.shutdown {
                        return;
                    }
                    let due = guard.pending.as_ref().map(|pending| pending.due);
                    match due {
                        None => {
                            guard = wake.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        Some(due) => {
                            let now = Instant::now();
                            if now >= due {
                                let taken = guard.pending.take().expect("pending just observed");
                                break taken.callback;
                            }
                            guard = wake
                                .wait_timeout(guard, due - now)
                                .unwrap_or_else(|e| e.into_inner())
                                .0;
                        }
                    }
                }
            };
            // 锁外执行：回调内可安全再调用 schedule_once/cancel。
            callback();
        }
    }
}

impl Default for StdScheduleTimer {
    fn default() -> Self {
        Self::new()
    }
}

impl ScheduleTimer for StdScheduleTimer {
    fn schedule_once(&self, delay: Duration, callback: Box<dyn FnOnce() + Send>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending = Some(PendingWork {
            due: Instant::now() + delay,
            callback,
        });
        drop(guard);
        self.wake.notify_all();
    }

    fn cancel(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending = None;
        drop(guard);
        self.wake.notify_all();
    }
}

impl Drop for StdScheduleTimer {
    fn drop(&mut self) {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            guard.pending = None;
        }
        self.wake.notify_all();
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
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
    use std::sync::atomic::{AtomicBool, Ordering};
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

    #[test]
    fn system_clock_applies_local_offset_to_unix_seconds() {
        // UTC 1970-01-01 16:00 + 8h → 本地次日凌晨。
        assert_eq!(
            SystemClock::local_from_unix(16 * 3600, 8 * 3600).to_civil(),
            (1970, 1, 2, 0, 0, 0)
        );
        assert_eq!(SystemClock::local_from_unix(0, 0).to_civil(), (1970, 1, 1, 0, 0, 0));
        assert_eq!(
            SystemClock::local_from_unix(0, -60 * 60).to_civil(),
            (1969, 12, 31, 23, 0, 0)
        );
    }

    #[test]
    fn system_clock_now_is_plausible_wall_time() {
        let now = SystemClock::new(0).now();
        let epoch_2020 = LocalDateTime::from_civil(2020, 1, 1, 0, 0, 0).unwrap();
        assert!(epoch_2020.seconds_until(now).is_some());
    }

    #[test]
    fn std_schedule_timer_fires_pending_callback_on_worker_thread() {
        let timer = StdScheduleTimer::new();
        let fired = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&fired);
        timer.schedule_once(
            Duration::from_millis(20),
            Box::new(move || flag.store(true, Ordering::SeqCst)),
        );

        assert!(wait_for(|| fired.load(Ordering::SeqCst), Duration::from_secs(5)));
    }

    #[test]
    fn std_schedule_timer_cancel_prevents_pending_fire() {
        let timer = StdScheduleTimer::new();
        let fired = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&fired);
        timer.schedule_once(
            Duration::from_millis(20),
            Box::new(move || flag.store(true, Ordering::SeqCst)),
        );
        timer.cancel();

        // 给足超时裕量：取消后回调绝不再触发。
        assert!(!wait_for(|| fired.load(Ordering::SeqCst), Duration::from_millis(300)));
    }

    #[test]
    fn std_schedule_timer_reschedule_overrides_previous_pending() {
        let timer = StdScheduleTimer::new();
        let fired_first = Arc::new(AtomicBool::new(false));
        let fired_second = Arc::new(AtomicBool::new(false));
        let first_flag = Arc::clone(&fired_first);
        let second_flag = Arc::clone(&fired_second);
        timer.schedule_once(
            Duration::from_millis(80),
            Box::new(move || first_flag.store(true, Ordering::SeqCst)),
        );
        timer.schedule_once(
            Duration::from_millis(20),
            Box::new(move || second_flag.store(true, Ordering::SeqCst)),
        );

        assert!(wait_for(|| fired_second.load(Ordering::SeqCst), Duration::from_secs(5)));
        // 第二次安排已取代第一次：更晚的旧安排不会再触发。
        assert!(!wait_for(|| fired_first.load(Ordering::SeqCst), Duration::from_millis(400)));
    }

    #[test]
    fn std_schedule_timer_drop_stops_worker_promptly() {
        let timer = StdScheduleTimer::new();
        let fired = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&fired);
        timer.schedule_once(
            Duration::from_secs(3600),
            Box::new(move || flag.store(true, Ordering::SeqCst)),
        );
        drop(timer); // join 工作线程即返回，不至挂死。

        assert!(!fired.load(Ordering::SeqCst));
    }

    fn wait_for(predicate: impl Fn() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        predicate()
    }
}
