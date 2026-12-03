//! 定时调度（DESIGN.md 2.6）：纯日期计算 + 可注入时钟/定时器缝隙 + 进程内调度编排。
//! 无 Win32/chrono 依赖：本地日历运算用 std 整数实现（DST 无关的日粒度算术）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::core::devices::DiskDeviceOps;
use crate::core::inventory::DiskInventory;
use crate::core::notifications::{NotificationMessage, NotificationMessages};
use crate::core::state_machine::{DiskActionMapping, DiskStateMachine};
use crate::core::store::{DayOfWeekMask, DiskSchedule, ScheduleTime, SettingsStore, StateStore};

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

/// 系统时钟（std）：本地时间 = UNIX 秒 + 本地 UTC 偏移。
/// Rust std 无时区数据库：偏移由应用层经 provider 注入（Win32 `GetTimeZoneInformation`），
/// 且**每次 `now()` 都重新查询**——夏令时切换或运行中改时区后触发时刻即时跟随，
/// 无需重启（评审 S2；DESIGN.md §2.6 本地时间触发）。provider 为纯闭包缝隙，
/// core 不引用 Win32 类型。
pub struct SystemClock {
    offset_provider: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl SystemClock {
    /// 固定偏移（测试与无时区查询环境用；真机应使用 [`SystemClock::with_offset_provider`]）。
    pub fn new(local_offset_seconds: i64) -> Self {
        Self::with_offset_provider(move || local_offset_seconds)
    }

    /// 每次 `now()` 调用 `offset_provider` 取当前本地 UTC 偏移秒数。
    pub fn with_offset_provider(
        offset_provider: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            offset_provider: Arc::new(offset_provider),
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
        Self::local_from_unix(unix_seconds, (self.offset_provider)())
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

/// 到期判定回看窗口（秒）：容忍定时器回调相对计划时刻的轻微迟到（线程调度抖动）。
const MISS_LOOKBACK_SECONDS: i64 = 60;

type NotifySubscriber = Arc<dyn Fn(NotificationMessage) + Send + Sync>;

/// 进程内定时调度器（DESIGN.md 2.6）：只维护"最近一次触发"的单个定时器，
/// 到期后顺序执行全部到点策略——按序列号定位磁盘，复用 `DiskStateMachine`
/// 与手动完全相同的转换流程；磁盘消失/受限/锁定失败均跳过本次并通知、不重试，
/// 仅按策略重排下一次触发。策略变更后调用 `reload` 重算。
pub struct DiskScheduler<D: DiskDeviceOps, S: StateStore> {
    inventory: DiskInventory<D>,
    machine: Arc<DiskStateMachine<D, S>>,
    settings: Arc<dyn SettingsStore>,
    clock: Arc<dyn Clock>,
    timer: Arc<dyn ScheduleTimer>,
    subscribers: Mutex<Vec<NotifySubscriber>>,
    disposed: AtomicBool,
}

impl<D: DiskDeviceOps + 'static, S: StateStore + 'static> DiskScheduler<D, S> {
    pub fn new(
        inventory: DiskInventory<D>,
        machine: Arc<DiskStateMachine<D, S>>,
        settings: Arc<dyn SettingsStore>,
        clock: Arc<dyn Clock>,
        timer: Arc<dyn ScheduleTimer>,
    ) -> Self {
        Self {
            inventory,
            machine,
            settings,
            clock,
            timer,
            subscribers: Mutex::new(Vec::new()),
            disposed: AtomicBool::new(false),
        }
    }

    /// 订阅托盘通知；回调可能在定时器工作线程触发，订阅方自行编组。
    pub fn on_notify(&self, sink: impl Fn(NotificationMessage) + Send + Sync + 'static) {
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::new(sink));
    }

    /// 启动调度：读取策略并安排最近一次触发。
    pub fn start(self: &Arc<Self>) {
        self.reschedule();
    }

    /// 策略集合变更后的重排：按最新策略重新计算（覆盖或取消当前安排）。
    pub fn reload(self: &Arc<Self>) {
        self.reschedule();
    }

    fn reschedule(self: &Arc<Self>) {
        if self.disposed.load(Ordering::Acquire) {
            return;
        }

        let now = self.clock.now();
        let mut earliest: Option<LocalDateTime> = None;
        for schedule in &self.settings.load().schedules {
            if let Some(candidate) = ScheduleCalculator::next_occurrence(schedule, &now)
                && earliest.is_none_or(|current| candidate < current)
            {
                earliest = Some(candidate);
            }
        }

        let Some(delay_seconds) = earliest.and_then(|when| now.seconds_until(when)) else {
            self.timer.cancel();
            return;
        };

        let weak = Arc::downgrade(self);
        self.timer.schedule_once(
            Duration::from_secs(delay_seconds),
            Box::new(move || {
                if let Some(scheduler) = weak.upgrade() {
                    scheduler.on_timer();
                }
            }),
        );
    }

    fn on_timer(self: &Arc<Self>) {
        if self.disposed.load(Ordering::Acquire) {
            return;
        }

        let now = self.clock.now();
        let lookback = now.minus_seconds(MISS_LOOKBACK_SECONDS);
        for schedule in &self.settings.load().schedules {
            // 回看一个窗口：把"本应在刚刚到期"的策略判为到期。
            if let Some(due) = ScheduleCalculator::next_occurrence(schedule, &lookback)
                && due <= now
            {
                self.fire(schedule);
            }
        }

        self.reschedule();
    }

    /// 执行单条策略：与手动完全相同的状态机流程；任何失败只通知、不重试。
    fn fire(&self, schedule: &DiskSchedule) {
        let disk = self
            .inventory
            .enumerate_managed_disks()
            .into_iter()
            .find(|d| d.serial_number == schedule.serial_number);

        let Some(disk) = disk else {
            self.notify(NotificationMessages::schedule_skipped(
                &schedule.serial_number,
                "磁盘未接入或不可管理",
            ));
            return;
        };

        if disk.is_restricted() {
            self.notify(NotificationMessages::schedule_skipped(
                &disk.model,
                "磁盘受限，无法操作",
            ));
            return;
        }

        // 状态机按盘串行：与用户手动操作并发时自动排队，流程一致。
        let result = DiskActionMapping::run_target(schedule.target, &self.machine, &disk);
        self.notify(if result.success {
            NotificationMessages::schedule_succeeded(&disk.model, schedule.target)
        } else {
            NotificationMessages::schedule_lock_failed(&disk.model, &result)
        });
    }

    fn notify(&self, message: NotificationMessage) {
        let subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for subscriber in subscribers {
            subscriber(message.clone());
        }
    }
}

impl<D: DiskDeviceOps, S: StateStore> Drop for DiskScheduler<D, S> {
    fn drop(&mut self) {
        self.disposed.store(true, Ordering::Release);
        self.timer.cancel();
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
    use std::collections::{HashMap, HashSet};
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use crate::core::devices::{DiskBusType, DiskDescriptor, DiskDeviceOps, VolumeDescriptor};
    use crate::core::inventory::DiskInventory;
    use crate::core::notifications::{NotificationMessage, NotificationSeverity};
    use crate::core::state_machine::{DiskState, DiskStateMachine};
    use crate::core::store::{AppSettings, ScheduleTargetState, SettingsStore, StateStore};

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
    fn system_clock_queries_offset_provider_on_every_now() {
        // 评审 S2：偏移不得在构造时一次性采样——夏令时切换 / 运行中改时区后，
        // 下一次 now() 必须重新查询并立即反映新本地偏移。
        let offset = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let clock = SystemClock::with_offset_provider({
            let (offset, queries) = (Arc::clone(&offset), Arc::clone(&queries));
            move || {
                queries.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                offset.load(std::sync::atomic::Ordering::Relaxed)
            }
        });

        let before = clock.now();
        offset.store(8 * 3600, std::sync::atomic::Ordering::Relaxed);
        let after = clock.now();

        assert_eq!(
            queries.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "每次 now() 都必须重新调用偏移 provider（固定偏移采样实现会停在此）"
        );
        assert_ne!(
            before, after,
            "provider 偏移 +8h 后，now() 的本地时间必须随之变化"
        );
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

    // ---------- DiskScheduler ----------

    const VOL_D: &str = r"\\?\Volume{dd-ddata}\";

    fn friday_morning() -> LocalDateTime {
        // 2026-11-06 是周五。
        LocalDateTime::from_civil(2026, 11, 6, 10, 0, 0).unwrap()
    }

    fn friday_night() -> LocalDateTime {
        LocalDateTime::from_civil(2026, 11, 6, 23, 30, 0).unwrap()
    }

    fn schedule_for(days: DayOfWeekMask, hour: u8, minute: u8, serial: &str) -> DiskSchedule {
        DiskSchedule {
            id: format!("s-{serial}-{hour:02}:{minute:02}"),
            serial_number: serial.to_string(),
            at: ScheduleTime::from_hm(hour, minute).unwrap(),
            days,
            target: ScheduleTargetState::Sleep,
        }
    }

    struct SchedCtx {
        ops: Arc<SchedFakeOps>,
        store: Arc<SchedFakeStore>,
        settings: Arc<SchedFakeSettings>,
        clock: Arc<FakeClock>,
        timer: Arc<FakeTimer>,
        notices: Arc<Mutex<Vec<NotificationMessage>>>,
    }

    fn ctx(schedules: Vec<DiskSchedule>) -> SchedCtx {
        let ops = Arc::new(SchedFakeOps::default());
        ops.add_disk(1, "HDD1");
        ops.add_volume(VOL_D, 1, "D");
        let settings = Arc::new(SchedFakeSettings::new(AppSettings {
            schedules,
            ..AppSettings::default()
        }));
        let clock = Arc::new(FakeClock::new(friday_morning()));
        let timer = Arc::new(FakeTimer::new());
        let store = Arc::new(SchedFakeStore::default());
        SchedCtx {
            ops,
            store,
            settings,
            clock,
            timer,
            notices: Arc::new(Mutex::new(Vec::new())),
        }
    }

    type Sched = DiskScheduler<Arc<SchedFakeOps>, Arc<SchedFakeStore>>;

    fn scheduler(c: &SchedCtx) -> Arc<Sched> {
        let machine = Arc::new(DiskStateMachine::new(
            Arc::clone(&c.ops),
            Arc::clone(&c.store),
        ));
        let sched = Arc::new(DiskScheduler::new(
            DiskInventory::new(Arc::clone(&c.ops)),
            machine,
            Arc::clone(&c.settings) as Arc<dyn SettingsStore>,
            Arc::clone(&c.clock) as Arc<dyn Clock>,
            Arc::clone(&c.timer) as Arc<dyn ScheduleTimer>,
        ));
        let notices = Arc::clone(&c.notices);
        sched.on_notify(move |message| notices.lock().unwrap().push(message));
        sched
    }

    fn notice_titles(c: &SchedCtx) -> Vec<String> {
        c.notices.lock().unwrap().iter().map(|m| m.title.clone()).collect()
    }

    #[test]
    fn start_with_everyday_schedule_arrives_remaining_time_of_today() {
        let c = ctx(vec![schedule_for(DayOfWeekMask::EVERY_DAY, 23, 30, "HDD1")]);
        let sched = scheduler(&c);

        sched.start();

        assert_eq!(
            c.timer.last_delay(),
            Some(Duration::from_secs(13 * 3600 + 30 * 60))
        );
    }

    #[test]
    fn start_without_schedules_cancels_timer() {
        let c = ctx(Vec::new());
        let sched = scheduler(&c);

        sched.start();

        assert_eq!(c.timer.last_delay(), None);
        assert_eq!(c.timer.cancel_count(), 1);
    }

    #[test]
    fn fire_success_runs_manual_flow_notifies_and_reschedules_next_day() {
        let c = ctx(vec![schedule_for(DayOfWeekMask::EVERY_DAY, 23, 30, "HDD1")]);
        let sched = scheduler(&c);
        sched.start();
        c.clock.set(friday_night());

        c.timer.fire();

        assert_eq!(
            c.ops.calls(),
            vec![
                format!("lock:{VOL_D}"),
                format!("dismount:{VOL_D}"),
                "flush:1".to_string(),
                "standby:1".to_string(),
            ]
        );
        let notices = c.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].title, "定时任务完成");
        assert!(notices[0].body.contains("转入休眠"));
        assert_eq!(notices[0].severity, NotificationSeverity::Info);
        assert_eq!(c.timer.last_delay(), Some(Duration::from_secs(24 * 3600)));
    }

    #[test]
    fn fire_target_offline_executes_offline_flow() {
        let mut due = schedule_for(DayOfWeekMask::EVERY_DAY, 23, 30, "HDD1");
        due.target = ScheduleTargetState::Offline;
        let c = ctx(vec![due]);
        let sched = scheduler(&c);
        sched.start();
        c.clock.set(friday_night());

        c.timer.fire();

        assert!(c.ops.calls().contains(&"set-offline:1".to_string()));
        let notices = c.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].body.contains("转入离线"));
    }

    #[test]
    fn fire_lock_failure_notifies_with_occupants_and_never_retries() {
        let c = ctx(vec![schedule_for(DayOfWeekMask::FRIDAY, 23, 30, "HDD1")]);
        c.ops.add_lock_failure(VOL_D);
        c.ops.set_occupants(VOL_D, vec!["SearchIndexer.exe".to_string()]);
        let sched = scheduler(&c);
        sched.start();
        c.clock.set(friday_night());

        c.timer.fire();

        // 锁定失败只执行一次完整流程（首卷即败、查占用者；无已锁卷可回滚），绝不重试。
        assert_eq!(
            c.ops.calls(),
            vec![format!("lock:{VOL_D}"), format!("occupants:{VOL_D}")]
        );
        let notices = c.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].title.starts_with("定时任务已跳过"));
        assert!(notices[0].body.contains("SearchIndexer.exe"));
        // 策略仅周五：顺延一周，不因失败补跑。
        assert_eq!(c.timer.last_delay(), Some(Duration::from_secs(7 * 24 * 3600)));
    }

    #[test]
    fn fire_disk_missing_notifies_skipped_touching_no_device() {
        let c = ctx(vec![schedule_for(DayOfWeekMask::EVERY_DAY, 23, 30, "GONE")]);
        let sched = scheduler(&c);
        sched.start();
        c.clock.set(friday_night());

        c.timer.fire();

        assert!(c.ops.calls().is_empty());
        let notices = c.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].title, "定时任务已跳过 · GONE");
        assert!(notices[0].body.contains("磁盘未接入或不可管理"));
        // 策略保留，仍按原计划重排。
        assert_eq!(c.timer.last_delay(), Some(Duration::from_secs(24 * 3600)));
    }

    #[test]
    fn fire_restricted_disk_notifies_skipped_touching_no_device() {
        let c = ctx(vec![schedule_for(DayOfWeekMask::EVERY_DAY, 23, 30, "HDD1")]);
        c.ops.set_ata_probe(1, false); // pass-through 不可用 → 受限
        let sched = scheduler(&c);
        sched.start();
        c.clock.set(friday_night());

        c.timer.fire();

        assert!(c.ops.calls().is_empty());
        let notices = c.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].title.starts_with("定时任务已跳过"));
        assert!(notices[0].body.contains("磁盘受限，无法操作"));
    }

    #[test]
    fn reload_recomputes_earliest_occurrence() {
        let c = ctx(vec![schedule_for(DayOfWeekMask::EVERY_DAY, 23, 30, "HDD1")]);
        let sched = scheduler(&c);
        sched.start();

        let mut updated = c.settings.current();
        updated
            .schedules
            .push(schedule_for(DayOfWeekMask::EVERY_DAY, 11, 0, "HDD1"));
        c.settings.set(updated);
        sched.reload();

        assert_eq!(c.timer.last_delay(), Some(Duration::from_secs(3600)));
    }

    #[test]
    fn fire_iterates_all_due_schedules_in_one_pass() {
        let c = ctx(vec![
            schedule_for(DayOfWeekMask::EVERY_DAY, 23, 30, "HDD1"),
            schedule_for(DayOfWeekMask::EVERY_DAY, 23, 30, "GONE"),
        ]);
        let sched = scheduler(&c);
        sched.start();
        c.clock.set(friday_night());

        c.timer.fire();

        let titles = notice_titles(&c);
        assert_eq!(
            titles,
            ["定时任务完成", "定时任务已跳过 · GONE"]
        );
        // 到期顺序执行后统一重排一次。
        assert_eq!(c.timer.last_delay(), Some(Duration::from_secs(24 * 3600)));
    }

    #[derive(Default)]
    struct SchedFakeOps {
        disks: Mutex<Vec<DiskDescriptor>>,
        volumes: Mutex<Vec<VolumeDescriptor>>,
        penalties: Mutex<HashMap<u32, bool>>,
        ata_probes: Mutex<HashMap<u32, bool>>,
        calls: Mutex<Vec<String>>,
        lock_failures: Mutex<HashSet<String>>,
        occupants: Mutex<HashMap<String, Vec<String>>>,
    }

    impl SchedFakeOps {
        fn add_disk(&self, disk_number: u32, serial: &str) {
            self.penalties.lock().unwrap().insert(disk_number, true);
            self.disks.lock().unwrap().push(DiskDescriptor {
                disk_number,
                bus_type: DiskBusType::Sata,
                model: "ST1000DM010".to_string(),
                serial_number: serial.to_string(),
                size_bytes: 1_000_000_000_000,
            });
        }

        fn add_volume(&self, path: &str, disk_number: u32, letter: &str) {
            self.volumes.lock().unwrap().push(VolumeDescriptor {
                volume_path: path.to_string(),
                disk_number: Some(disk_number),
                drive_letter: Some(letter.to_string()),
                label: Some("Data".to_string()),
                total_bytes: Some(500_000_000_000),
                free_bytes: Some(100_000_000_000),
            });
        }

        fn set_ata_probe(&self, disk_number: u32, available: bool) {
            self.ata_probes.lock().unwrap().insert(disk_number, available);
        }

        fn add_lock_failure(&self, volume_path: &str) {
            self.lock_failures.lock().unwrap().insert(volume_path.to_string());
        }

        fn set_occupants(&self, volume_path: &str, names: Vec<String>) {
            self.occupants.lock().unwrap().insert(volume_path.to_string(), names);
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn record(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl DiskDeviceOps for SchedFakeOps {
        fn enumerate_disks(&self) -> Vec<DiskDescriptor> {
            self.disks.lock().unwrap().clone()
        }
        fn get_seek_penalty(&self, disk_number: u32) -> Option<bool> {
            self.penalties.lock().unwrap().get(&disk_number).copied()
        }
        fn enumerate_volumes(&self) -> Vec<VolumeDescriptor> {
            self.volumes.lock().unwrap().clone()
        }
        fn lock_volume(&self, volume_path: &str) -> bool {
            self.record(format!("lock:{volume_path}"));
            !self.lock_failures.lock().unwrap().contains(volume_path)
        }
        fn dismount_volume(&self, volume_path: &str) -> bool {
            self.record(format!("dismount:{volume_path}"));
            true
        }
        fn unlock_volume(&self, volume_path: &str) -> bool {
            self.record(format!("unlock:{volume_path}"));
            true
        }
        fn pre_read_volume(&self, volume_path: &str) -> bool {
            self.record(format!("preread:{volume_path}"));
            true
        }
        fn flush_write_cache(&self, disk_number: u32) -> bool {
            self.record(format!("flush:{disk_number}"));
            true
        }
        fn standby_immediate(&self, disk_number: u32) -> bool {
            self.record(format!("standby:{disk_number}"));
            true
        }
        fn get_occupying_processes(&self, volume_path: &str) -> Vec<String> {
            self.record(format!("occupants:{volume_path}"));
            self.occupants
                .lock()
                .unwrap()
                .get(volume_path)
                .cloned()
                .unwrap_or_default()
        }
        fn get_boot_system_drive_letters(&self) -> Vec<String> {
            Vec::new()
        }
        fn get_pagefile_paths(&self) -> Vec<String> {
            Vec::new()
        }
        fn is_dynamic_or_spaces_member(&self, _disk_number: u32) -> bool {
            false
        }
        fn probe_ata_pass_through(&self, disk_number: u32) -> bool {
            self.ata_probes
                .lock()
                .unwrap()
                .get(&disk_number)
                .copied()
                .unwrap_or(true)
        }
        fn set_disk_offline(&self, disk_number: u32) -> bool {
            self.record(format!("set-offline:{disk_number}"));
            true
        }
        fn clear_disk_offline(&self, disk_number: u32) -> bool {
            self.record(format!("clear-offline:{disk_number}"));
            true
        }
    }

    #[derive(Default)]
    struct SchedFakeStore {
        entries: Mutex<HashMap<String, DiskState>>,
    }

    impl StateStore for SchedFakeStore {
        fn record(&self, serial_number: &str, state: DiskState) -> io::Result<()> {
            self.entries
                .lock()
                .unwrap()
                .insert(serial_number.to_string(), state);
            Ok(())
        }
        fn forget(&self, serial_number: &str) -> io::Result<()> {
            self.entries.lock().unwrap().remove(serial_number);
            Ok(())
        }
        fn load(&self) -> HashMap<String, DiskState> {
            self.entries.lock().unwrap().clone()
        }
    }

    struct SchedFakeSettings {
        current: Mutex<AppSettings>,
    }

    impl SchedFakeSettings {
        fn new(initial: AppSettings) -> Self {
            Self {
                current: Mutex::new(initial),
            }
        }
        fn current(&self) -> AppSettings {
            self.current.lock().unwrap().clone()
        }
        fn set(&self, value: AppSettings) {
            *self.current.lock().unwrap() = value;
        }
    }

    impl SettingsStore for SchedFakeSettings {
        fn load(&self) -> AppSettings {
            self.current()
        }
        fn save(&self, settings: &AppSettings) -> io::Result<()> {
            *self.current.lock().unwrap() = settings.clone();
            Ok(())
        }
    }

    struct FakeClock {
        now: Mutex<LocalDateTime>,
    }

    impl FakeClock {
        fn new(initial: LocalDateTime) -> Self {
            Self {
                now: Mutex::new(initial),
            }
        }
        fn set(&self, value: LocalDateTime) {
            *self.now.lock().unwrap() = value;
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> LocalDateTime {
            *self.now.lock().unwrap()
        }
    }

    #[derive(Default)]
    struct FakeTimerInner {
        last_delay: Option<Duration>,
        cancel_count: usize,
        pending: Option<Box<dyn FnOnce() + Send>>,
    }

    struct FakeTimer {
        inner: Mutex<FakeTimerInner>,
    }

    impl FakeTimer {
        fn new() -> Self {
            Self {
                inner: Mutex::new(FakeTimerInner::default()),
            }
        }
        fn last_delay(&self) -> Option<Duration> {
            self.inner.lock().unwrap().last_delay
        }
        fn cancel_count(&self) -> usize {
            self.inner.lock().unwrap().cancel_count
        }
        /// 模拟定时器到期：执行待决回调（无待决安排时为空操作）。
        fn fire(&self) {
            let callback = self.inner.lock().unwrap().pending.take();
            if let Some(callback) = callback {
                callback();
            }
        }
    }

    impl ScheduleTimer for FakeTimer {
        fn schedule_once(&self, delay: Duration, callback: Box<dyn FnOnce() + Send>) {
            let mut inner = self.inner.lock().unwrap();
            inner.last_delay = Some(delay);
            inner.pending = Some(callback);
        }
        fn cancel(&self) {
            let mut inner = self.inner.lock().unwrap();
            inner.last_delay = None;
            inner.pending = None;
            inner.cancel_count += 1;
        }
    }
}
