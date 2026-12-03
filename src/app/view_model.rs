//! 纯绑定层：core 快照 → Slint 视图模型（DESIGN.md §4.1–4.3）。
//! 全部为无副作用的纯函数，文案真源在 core（`DiskActionMapping` / `TrayMenuBuilder` /
//! `RestrictedReason::label` / `byte_format`），此处只做装配，供单元测试与控制器共用。

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use slint::{ModelRc, VecModel};

use crate::core::byte_format::{format_bytes, format_usage};
use crate::core::inventory::{ManagedDisk, ManagedVolume, RestrictedReason};
use crate::core::state_machine::{DiskActionMapping, DiskOperationResult, DiskState};
use crate::core::store::{DefaultAction, DiskSchedule, DayOfWeekMask, ScheduleTime};
use crate::core::tray::{TrayDiskEntry, TrayIconVariant, TrayMenuBuilder};
use crate::ui::{DiskCard, ScheduleRow, TrayMenuItem, VolumeRow};

/// `DiskCard.badge-kind` 取值（与 `ui/app.slint` 的徽章配色函数约定一致）。
pub const BADGE_ONLINE: i32 = 0;
pub const BADGE_SLEEPING: i32 = 1;
pub const BADGE_OFFLINE: i32 = 2;
pub const BADGE_RESTRICTED: i32 = 3;

/// `AppTray.icon-variant` 取值。
pub const TRAY_ICON_NORMAL: i32 = 0;
pub const TRAY_ICON_SLEEPING: i32 = 1;

/// 受限徽章 tooltip 多原因连接符（DESIGN.md §4.1）。
const RESTRICTED_TOOLTIP_JOINER: &str = "；";

/// `Vec<T>` → Slint `ModelRc<T>`（`ModelRc` 未直接实现 `From<Vec<T>>`）。
pub fn into_model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(items)))
}

/// 卡片标题：型号优先，空型号回退 `"磁盘 #{N}"`（DESIGN.md §4.1）。
pub fn disk_title(disk: &ManagedDisk) -> String {
    if disk.model.trim().is_empty() {
        format!("磁盘 #{}", disk.disk_number)
    } else {
        disk.model.clone()
    }
}

/// 软件视角状态编码（徽章配色入参）。
pub fn state_code(state: DiskState) -> i32 {
    match state {
        DiskState::Online => BADGE_ONLINE,
        DiskState::Sleeping => BADGE_SLEEPING,
        DiskState::Offline => BADGE_OFFLINE,
    }
}

/// 受限徽章文本与 tooltip：`"受限 · {主因}"` + 全部原因以 `"；"` 连接。
pub fn restricted_badge(reasons: &[RestrictedReason]) -> (String, String) {
    let primary = reasons
        .first()
        .map_or("未知原因", |reason| reason.label());
    let tooltip = reasons
        .iter()
        .map(|reason| reason.label())
        .collect::<Vec<_>>()
        .join(RESTRICTED_TOOLTIP_JOINER);
    (format!("受限 · {primary}"), tooltip)
}

/// 单盘动作按钮（DESIGN §4.1 表）：`(文案, 是否显示按钮)`；受限盘无按钮。
pub fn card_action(disk: &ManagedDisk, state: DiskState, default: DefaultAction) -> (String, bool) {
    if disk.is_restricted() {
        return (String::new(), false);
    }
    (DiskActionMapping::toggle_label(state, default).to_string(), true)
}

/// 卷列表行：左 `"{盘符}: {卷标}"`（无卷标 `"{盘符}:"`），右 `"已用 X / 共 Y"`。
pub fn volume_rows(volumes: &[ManagedVolume]) -> Vec<VolumeRow> {
    volumes
        .iter()
        .map(|volume| {
            let name = match volume.label.as_deref().filter(|label| !label.is_empty()) {
                Some(label) => format!("{}: {}", volume.drive_letter, label),
                None => format!("{}:", volume.drive_letter),
            };
            VolumeRow {
                name: name.into(),
                usage: format_usage(volume.total_bytes, volume.used_bytes).into(),
            }
        })
        .collect()
}

/// 卡片红字错误行：`"{message} 占用进程：a、b"`（无占用进程时省略后半段）。
pub fn format_error_line(result: &DiskOperationResult) -> String {
    let message = result.message.as_deref().unwrap_or("未知错误。");
    if result.occupying_processes.is_empty() {
        message.to_string()
    } else {
        format!("{message} 占用进程：{}", result.occupying_processes.join("、"))
    }
}

/// 磁盘页卡片列表（每盘一张）：型号/容量/卷/徽章/单动作按钮/忙态/错误行。
pub fn build_disk_cards(
    snapshot: &[ManagedDisk],
    states: &HashMap<String, DiskState>,
    default_action: DefaultAction,
    busy_disks: &HashSet<u32>,
    errors: &HashMap<u32, String>,
) -> Vec<DiskCard> {
    snapshot
        .iter()
        .map(|disk| {
            let state = states
                .get(&disk.serial_number)
                .copied()
                .unwrap_or(DiskState::Online);
            let (badge_kind, badge_text, badge_tooltip) = if disk.is_restricted() {
                let (text, tooltip) = restricted_badge(&disk.restricted_reasons);
                (BADGE_RESTRICTED, text, tooltip)
            } else {
                let code = state_code(state);
                (code, badge_text_for(code).to_string(), String::new())
            };
            let (action_label, has_action) = card_action(disk, state, default_action);
            DiskCard {
                disk_number: i32::try_from(disk.disk_number).unwrap_or(0),
                title: disk_title(disk).into(),
                capacity: format_bytes(disk.size_bytes).into(),
                volumes: into_model(volume_rows(&disk.volumes)),
                badge_kind,
                badge_text: badge_text.into(),
                badge_tooltip: badge_tooltip.into(),
                action_label: action_label.into(),
                has_action,
                action_enabled: !busy_disks.contains(&disk.disk_number),
                error_text: errors
                    .get(&disk.disk_number)
                    .cloned()
                    .unwrap_or_default()
                    .into(),
            }
        })
        .collect()
}

fn badge_text_for(code: i32) -> &'static str {
    match code {
        BADGE_SLEEPING => "休眠",
        BADGE_OFFLINE => "离线",
        _ => "在线",
    }
}

/// 触发时刻文本：`"HH:mm"`。
pub fn time_label(at: &ScheduleTime) -> String {
    format!("{:02}:{:02}", at.hour, at.minute)
}

/// 星期文本：`"周一、周二…"`（周一→周日顺序，`、` 连接；空集合回退 `"无"`）。
pub fn days_label(mask: DayOfWeekMask) -> String {
    const FLAGS: [(DayOfWeekMask, &str); 7] = [
        (DayOfWeekMask::MONDAY, "周一"),
        (DayOfWeekMask::TUESDAY, "周二"),
        (DayOfWeekMask::WEDNESDAY, "周三"),
        (DayOfWeekMask::THURSDAY, "周四"),
        (DayOfWeekMask::FRIDAY, "周五"),
        (DayOfWeekMask::SATURDAY, "周六"),
        (DayOfWeekMask::SUNDAY, "周日"),
    ];
    let parts: Vec<&str> = FLAGS
        .into_iter()
        .filter(|(flag, _)| mask.contains(*flag))
        .map(|(_, name)| name)
        .collect();
    if parts.is_empty() {
        "无".to_string()
    } else {
        parts.join("、")
    }
}

/// 策略行的磁盘标签：命中受管盘用其标题，磁盘缺失回退序列号。
pub fn schedule_disk_label(serial: &str, snapshot: &[ManagedDisk]) -> String {
    snapshot
        .iter()
        .find(|disk| disk.serial_number == serial)
        .map_or_else(|| serial.to_string(), disk_title)
}

/// 策略行的红字标注：磁盘缺失 → `"磁盘缺失"`；受管但受限 → `"受限"`；否则空。
pub fn schedule_warning(schedule: &DiskSchedule, snapshot: &[ManagedDisk]) -> String {
    match snapshot.iter().find(|disk| disk.serial_number == schedule.serial_number) {
        None => "磁盘缺失".to_string(),
        Some(disk) if disk.is_restricted() => "受限".to_string(),
        Some(_) => String::new(),
    }
}

/// 策略行文本：`"{DiskLabel} · {HH:mm} · {周一、周二…} → {休眠|离线}"`。
pub fn schedule_summary(schedule: &DiskSchedule, snapshot: &[ManagedDisk]) -> String {
    format!(
        "{} · {} · {} → {}",
        schedule_disk_label(&schedule.serial_number, snapshot),
        time_label(&schedule.at),
        days_label(schedule.days),
        DiskActionMapping::target_label(schedule.target),
    )
}

/// 定时策略列表行（含删除定位 id 与红字标注）。
pub fn build_schedule_rows(schedules: &[DiskSchedule], snapshot: &[ManagedDisk]) -> Vec<ScheduleRow> {
    schedules
        .iter()
        .map(|schedule| ScheduleRow {
            id: schedule.id.clone().into(),
            summary: schedule_summary(schedule, snapshot).into(),
            warning: schedule_warning(schedule, snapshot).into(),
        })
        .collect()
}

/// 托盘决策所需磁盘快照（core::tray 纯数据）。
pub fn build_tray_entries(
    snapshot: &[ManagedDisk],
    states: &HashMap<String, DiskState>,
) -> Vec<TrayDiskEntry> {
    snapshot
        .iter()
        .map(|disk| TrayDiskEntry {
            disk_number: disk.disk_number,
            model: disk_title(disk),
            is_restricted: disk.is_restricted(),
            state: *states
                .get(&disk.serial_number)
                .unwrap_or(&DiskState::Online),
        })
        .collect()
}

/// 托盘“每盘快捷切换”节：`TrayMenuBuilder` 的项模型 → Slint `TrayMenuItem`；
/// 无盘时回退为禁用的占位项（DESIGN.md §4.3 / legacy §3.3 菜单结构）。
pub fn tray_disk_items(entries: &[TrayDiskEntry], default_action: DefaultAction) -> Vec<TrayMenuItem> {
    let models = if entries.is_empty() {
        // build_menu 的占位项文本（无盘时）；用全局列表第 2 项提取。
        let menu = TrayMenuBuilder::build_menu(&[], default_action);
        menu.into_iter().skip(1).take(1).collect::<Vec<_>>()
    } else {
        TrayMenuBuilder::build_disk_items(entries, default_action)
    };
    models
        .into_iter()
        .map(|item| TrayMenuItem {
            text: item.text.into(),
            enabled: item.is_enabled,
            disk_number: item.disk_number.map_or(-1, |n| n as i32),
        })
        .collect()
}

/// 托盘图标变体编码：任一磁盘休眠/离线即“睡眠”变体。
pub fn icon_variant_code(entries: &[TrayDiskEntry]) -> i32 {
    match TrayMenuBuilder::select_icon_variant(entries) {
        TrayIconVariant::Normal => TRAY_ICON_NORMAL,
        TrayIconVariant::Sleeping => TRAY_ICON_SLEEPING,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::inventory::RestrictedReason;
    use crate::core::store::ScheduleTargetState;

    fn volume(letter: &str, label: Option<&str>, total: u64, free: u64) -> ManagedVolume {
        ManagedVolume {
            volume_path: format!(r"\\?\Volume{{{letter}}}\\"),
            drive_letter: letter.to_string(),
            label: label.map(str::to_string),
            total_bytes: Some(total),
            used_bytes: Some(total - free),
        }
    }

    fn disk(number: u32, model: &str, serial: &str, restricted: Vec<RestrictedReason>) -> ManagedDisk {
        ManagedDisk {
            disk_number: number,
            bus_type: crate::core::devices::DiskBusType::Sata,
            model: model.to_string(),
            serial_number: serial.to_string(),
            size_bytes: 1_000_204_886_016,
            volumes: Vec::new(),
            restricted_reasons: restricted,
        }
    }

    #[test]
    fn disk_title_falls_back_to_number_when_model_empty() {
        assert_eq!(disk_title(&disk(2, "  ", "SN2", Vec::new())), "磁盘 #2");
        assert_eq!(disk_title(&disk(1, "ST1000", "SN1", Vec::new())), "ST1000");
    }

    #[test]
    fn volume_row_formats_letter_label_and_usage() {
        let rows = volume_rows(&[
            volume("D", Some("Data"), 500_000_000_000, 100_000_000_000),
            volume("E", None, 0, 0),
        ]);
        assert_eq!(rows[0].name.as_str(), "D: Data");
        assert_eq!(rows[0].usage.as_str(), "已用 373 GB / 共 466 GB");
        assert_eq!(rows[1].name.as_str(), "E:");
        assert_eq!(rows[1].usage.as_str(), "");
    }

    #[test]
    fn restricted_badge_uses_primary_label_and_full_tooltip() {
        let (text, tooltip) = restricted_badge(&[
            RestrictedReason::Pagefile,
            RestrictedReason::AtaPassThroughUnavailable,
        ]);
        assert_eq!(text, "受限 · 承载页面文件");
        assert_eq!(tooltip, "承载页面文件；ATA pass-through 不可用");
    }

    #[test]
    fn error_line_appends_occupants_only_when_present() {
        let with_occupants = DiskOperationResult::failure_with_occupants(
            "卷 D: 正被其他程序占用，无法锁定。",
            vec!["a.exe".to_string(), "b.exe".to_string()],
        );
        assert_eq!(
            format_error_line(&with_occupants),
            "卷 D: 正被其他程序占用，无法锁定。 占用进程：a.exe、b.exe"
        );
        assert_eq!(
            format_error_line(&DiskOperationResult::failure("停转命令失败，已回滚卷锁。")),
            "停转命令失败，已回滚卷锁。"
        );
    }

    #[test]
    fn cards_follow_state_table_and_restricted_has_no_button() {
        let mut snapshot = vec![
            disk(0, "DiskA", "SNA", Vec::new()),
            disk(1, "DiskB", "SNB", Vec::new()),
            disk(
                2,
                "DiskC",
                "SNC",
                vec![RestrictedReason::BootOrSystemVolume],
            ),
        ];
        snapshot[0].volumes = vec![volume("D", Some("Data"), 500_000_000_000, 400_000_000_000)];
        let states = HashMap::from([
            ("SNA".to_string(), DiskState::Online),
            ("SNB".to_string(), DiskState::Offline),
        ]);
        let busy = HashSet::from([1u32]);
        let cards = build_disk_cards(
            &snapshot,
            &states,
            DefaultAction::Sleep,
            &busy,
            &HashMap::from([(0u32, "红字。".to_string())]),
        );

        assert_eq!(cards.len(), 3);
        let a = &cards[0];
        assert_eq!(a.badge_kind, BADGE_ONLINE);
        assert_eq!(a.badge_text.as_str(), "在线");
        assert_eq!(a.action_label.as_str(), "休眠");
        assert!(a.has_action && a.action_enabled);
        assert_eq!(a.error_text.as_str(), "红字。");
        assert_eq!(a.capacity.as_str(), "932 GB");

        let b = &cards[1];
        assert_eq!(b.badge_text.as_str(), "离线");
        assert_eq!(b.action_label.as_str(), "唤醒");
        assert!(!b.action_enabled, "busy disk disables its action button");
        assert_eq!(b.badge_tooltip.as_str(), "");

        let c = &cards[2];
        assert_eq!(c.badge_kind, BADGE_RESTRICTED);
        assert_eq!(c.badge_text.as_str(), "受限 · 承载启动/系统卷");
        assert!(!c.has_action);
        assert_eq!(c.action_label.as_str(), "");
    }

    #[test]
    fn card_action_labels_follow_default_action_for_online_disks() {
        let online = disk(0, "D", "S", Vec::new());
        assert_eq!(card_action(&online, DiskState::Online, DefaultAction::Offline), ("离线".to_string(), true));
        assert_eq!(card_action(&online, DiskState::Sleeping, DefaultAction::Offline), ("唤醒".to_string(), true));
    }

    #[test]
    fn schedule_rows_render_summary_and_warnings() {
        let snapshot = vec![
            disk(0, "ST1000DM010", "SNA", Vec::new()),
            disk(1, "DiskC", "SNC", vec![RestrictedReason::Pagefile]),
        ];
        let schedule = |serial: &str, days: DayOfWeekMask| DiskSchedule {
            id: format!("id-{serial}"),
            serial_number: serial.to_string(),
            at: ScheduleTime::from_hm(23, 30).unwrap(),
            days,
            target: ScheduleTargetState::Offline,
        };
        let rows = build_schedule_rows(
            &[
                schedule("SNA", DayOfWeekMask::MONDAY | DayOfWeekMask::TUESDAY),
                schedule("GONE", DayOfWeekMask::EVERY_DAY),
                schedule("SNC", DayOfWeekMask::SUNDAY),
            ],
            &snapshot,
        );
        assert_eq!(
            rows[0].summary.as_str(),
            "ST1000DM010 · 23:30 · 周一、周二 → 离线"
        );
        assert_eq!(rows[0].warning.as_str(), "");
        assert_eq!(rows[1].summary.as_str(), "GONE · 23:30 · 周一、周二、周三、周四、周五、周六、周日 → 离线");
        assert_eq!(rows[1].warning.as_str(), "磁盘缺失");
        assert_eq!(rows[2].warning.as_str(), "受限");
        assert_eq!(rows[1].id.as_str(), "id-GONE");
    }

    #[test]
    fn days_label_covers_week_order_and_empty() {
        assert_eq!(days_label(DayOfWeekMask::EVERY_DAY), "周一、周二、周三、周四、周五、周六、周日");
        assert_eq!(days_label(DayOfWeekMask::SATURDAY | DayOfWeekMask::SUNDAY), "周六、周日");
        assert_eq!(days_label(DayOfWeekMask::NONE), "无");
    }

    #[test]
    fn tray_items_use_builder_texts_placeholders_and_icon_variant() {
        let snapshot = vec![
            disk(0, "HDD1", "SNA", Vec::new()),
            disk(1, "HDD2", "SNB", vec![RestrictedReason::Pagefile]),
        ];
        let states = HashMap::from([("SNA".to_string(), DiskState::Sleeping)]);
        let entries = build_tray_entries(&snapshot, &states);
        let items = tray_disk_items(&entries, DefaultAction::Sleep);
        assert_eq!(items[0].text.as_str(), "HDD1：唤醒");
        assert!(items[0].enabled);
        assert_eq!(items[0].disk_number, 0);
        assert_eq!(items[1].text.as_str(), "HDD2（受限）");
        assert!(!items[1].enabled);
        assert_eq!(icon_variant_code(&entries), TRAY_ICON_SLEEPING);

        let empty = tray_disk_items(&[], DefaultAction::Offline);
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].text.as_str(), "无受管磁盘");
        assert!(!empty[0].enabled);
        assert_eq!(empty[0].disk_number, -1);
        assert_eq!(icon_variant_code(&[]), TRAY_ICON_NORMAL);
    }
}
