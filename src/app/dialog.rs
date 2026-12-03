//! 新增策略弹窗的纯逻辑：校验、草稿 → `DiskSchedule` 转换与 id 生成。
//! UI 侧 `dialog-can-save` 与保存路径共用同一真源，保证“未选盘或未选星期禁用保存”。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::core::store::{
    AppSettings, DefaultAction, DayOfWeekMask, DiskSchedule, ScheduleTargetState, ScheduleTime,
};

/// 弹窗触发时间默认值（DESIGN/legacy：23:30）。
pub const DEFAULT_HOUR: i32 = 23;
pub const DEFAULT_MINUTE: i32 = 30;
/// 星期复选框数量（周一～周日）。
pub const DAY_COUNT: usize = 7;

/// 弹窗默认勾选：周一～周日全选。
pub fn default_days_checked() -> Vec<bool> {
    vec![true; DAY_COUNT]
}

/// ComboBox 索引 → 默认动作（0=休眠，其余回休眠以对齐 core 的两种取值）。
pub const fn default_action_from_index(index: i32) -> DefaultAction {
    if index == 1 {
        DefaultAction::Offline
    } else {
        DefaultAction::Sleep
    }
}

pub const fn default_action_to_index(action: DefaultAction) -> i32 {
    match action {
        DefaultAction::Sleep => 0,
        DefaultAction::Offline => 1,
    }
}

/// 目标状态单选索引 → core 枚举（0=休眠，1=离线）。
pub const fn target_from_index(index: i32) -> ScheduleTargetState {
    if index == 1 {
        ScheduleTargetState::Offline
    } else {
        ScheduleTargetState::Sleep
    }
}

/// 保存按钮可用性：必须已选磁盘且至少勾选一天（DESIGN.md §4.2）。
pub fn can_save(disk_selected: bool, days: &[bool]) -> bool {
    disk_selected && days.iter().copied().take(DAY_COUNT).any(|checked| checked)
}

/// 弹窗勾选状态 → `DayOfWeekMask`：索引 0～6 依次对应周一～周日，
/// 与 `DayOfWeekMask` 位值（`1 << index`）一致。
pub fn days_to_mask(days: &[bool]) -> DayOfWeekMask {
    let bits = days
        .iter()
        .copied()
        .take(DAY_COUNT)
        .enumerate()
        .fold(0u8, |acc, (index, checked)| {
            if checked {
                acc | (1u8 << index)
            } else {
                acc
            }
        });
    DayOfWeekMask::from_bits_truncate(bits)
}

/// 策略 id：32 位十六进制（对齐 legacy `Guid.NewGuid().ToString("N")` 格式）。
/// 本机唯一性由纳秒时间戳、进程号与进程内自增序号混合保证。
pub fn new_schedule_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    let high = nanos.rotate_left(17) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let low = (pid << 32) ^ nanos.rotate_left(45) ^ (seq << 8);
    format!("{high:016x}{low:016x}")
}

/// 校验并生成策略；磁盘未选、星期为空、时/分越界均返回 `None`。
pub fn build_schedule(
    serial: &str,
    hour: i32,
    minute: i32,
    days: &[bool],
    target_index: i32,
) -> Option<DiskSchedule> {
    let serial = serial.trim();
    let (hour, minute) = (u8::try_from(hour).ok()?, u8::try_from(minute).ok()?);
    if !can_save(!serial.is_empty(), days) {
        return None;
    }
    let at = ScheduleTime::from_hm(hour, minute)?;
    Some(DiskSchedule {
        id: new_schedule_id(),
        serial_number: serial.to_string(),
        at,
        days: days_to_mask(days),
        target: target_from_index(target_index),
    })
}

/// 读-改-写：新增策略。
pub fn insert_schedule(settings: &mut AppSettings, schedule: DiskSchedule) {
    settings.schedules.push(schedule);
}

/// 读-改-写：按 id 删除策略；返回是否删除了条目。
pub fn remove_schedule(settings: &mut AppSettings, id: &str) -> bool {
    let before = settings.schedules.len();
    settings.schedules.retain(|schedule| schedule.id != id);
    settings.schedules.len() != before
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_save_requires_disk_and_at_least_one_day() {
        assert!(can_save(true, &[true, false, false, false, false, false, false]));
        assert!(!can_save(true, &[false; 7]), "no weekday checked disables save");
        assert!(!can_save(false, &[true; 7]), "no disk selected disables save");
        assert!(!can_save(false, &[false; 7]));
    }

    #[test]
    fn default_action_indices_map_both_ways() {
        assert_eq!(default_action_from_index(0), DefaultAction::Sleep);
        assert_eq!(default_action_from_index(1), DefaultAction::Offline);
        assert_eq!(default_action_to_index(DefaultAction::Offline), 1);
        assert_eq!(default_action_to_index(DefaultAction::Sleep), 0);
        assert_eq!(target_from_index(1), ScheduleTargetState::Offline);
        assert_eq!(target_from_index(0), ScheduleTargetState::Sleep);
    }

    #[test]
    fn days_to_mask_matches_csharp_bit_layout() {
        // 周一、周三、周日 → bits 1|4|64 = 69
        let days = [true, false, true, false, false, false, true];
        assert_eq!(days_to_mask(&days).bits(), 69);
        assert!(days_to_mask(&days).contains(DayOfWeekMask::SUNDAY));
        assert!(days_to_mask(&[false; 7]).is_empty());
        assert_eq!(days_to_mask(&[true; 7]), DayOfWeekMask::EVERY_DAY);
    }

    #[test]
    fn build_schedule_validates_and_freezes_defaults() {
        let schedule =
            build_schedule("ZAVR1ABC", 23, 30, &[true; 7], 0).expect("valid draft saves");
        assert_eq!(schedule.serial_number, "ZAVR1ABC");
        assert_eq!(schedule.at, ScheduleTime::from_hm(23, 30).unwrap());
        assert_eq!(schedule.days, DayOfWeekMask::EVERY_DAY);
        assert_eq!(schedule.target, ScheduleTargetState::Sleep);
        assert_eq!(schedule.id.len(), 32);

        assert!(build_schedule("", 23, 30, &[true; 7], 0).is_none());
        assert!(build_schedule("SN", 23, 30, &[false; 7], 0).is_none());
        assert!(build_schedule("SN", 24, 0, &[true; 7], 0).is_none());
        assert!(build_schedule("SN", 23, 60, &[true; 7], 0).is_none());
        assert!(build_schedule("SN", -1, 30, &[true; 7], 1).is_none());
        assert_eq!(
            build_schedule("SN", 8, 5, &[true, false, false, false, false, false, true], 1)
                .expect("target offline")
                .target,
            ScheduleTargetState::Offline
        );
    }

    #[test]
    fn schedule_ids_are_unique_and_hex() {
        let ids: Vec<String> = (0..512).map(|_| new_schedule_id()).collect();
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "ids must not collide");
        assert!(
            ids.iter()
                .all(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        );
    }

    #[test]
    fn insert_and_remove_are_read_modify_write_friendly() {
        let mut settings = AppSettings::default();
        let schedule = build_schedule("SN", 1, 2, &[true; 7], 0).unwrap();
        let id = schedule.id.clone();
        insert_schedule(&mut settings, schedule);
        assert_eq!(settings.schedules.len(), 1);
        assert!(remove_schedule(&mut settings, &id));
        assert!(settings.schedules.is_empty());
        assert!(!remove_schedule(&mut settings, "missing-id"));
    }
}
