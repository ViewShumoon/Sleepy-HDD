pub mod autostart;
pub mod byte_format;
pub mod devices;
pub mod inventory;
pub mod lifecycle;
pub mod notifications;
pub mod scheduler;
pub mod state_machine;
pub mod store;
pub mod tray;

pub use autostart::{AutoStartRegistrar, AutoStartService};
pub use devices::{DiskBusType, DiskDescriptor, DiskDeviceOps, VolumeDescriptor};
pub use lifecycle::DiskLifecycle;
pub use scheduler::{
    Clock, DiskScheduler, LocalDateTime, ScheduleCalculator, ScheduleTimer, StdScheduleTimer,
    SystemClock,
};
pub use notifications::{
    NotificationMessage, NotificationMessages, NotificationSeverity,
};
pub use tray::{TrayDiskEntry, TrayIconVariant, TrayMenuItemModel, TrayMenuBuilder};
pub use inventory::{DiskInventory, ManagedDisk, ManagedVolume, RestrictedReason};
pub use state_machine::{
    DiskActionMapping, DiskOperationOutcome, DiskOperationResult, DiskState, DiskStateMachine,
};
pub use store::{
    AppSettings, DayOfWeekMask, DefaultAction, DiskSchedule, FileSettingsStore, FileStateStore,
    ScheduleTargetState, ScheduleTime, SettingsStore, StateStore, default_data_dir,
};

/// 平台能力边界 trait（DESIGN.md §3：`ui/app -> core -> win32` 通过 trait 抽象解耦）。
pub trait PlatformProbe {
    fn current_process_id(&self) -> u32;
    fn toast_aumid(&self) -> &'static str;
}

/// 生成启动状态摘要文案。
pub fn startup_status_summary(settings: &AppSettings, probe: &dyn PlatformProbe) -> String {
    format!(
        "就绪（默认动作: {:?}, PID: {}, Toast: {}）",
        settings.default_action,
        probe.current_process_id(),
        probe.toast_aumid()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeProbe;
    impl PlatformProbe for FakeProbe {
        fn current_process_id(&self) -> u32 {
            42
        }

        fn toast_aumid(&self) -> &'static str {
            "SleepyHdd"
        }
    }

    #[test]
    fn default_settings_uses_sleep_as_default_action() {
        let settings = AppSettings::default();
        assert_eq!(settings.default_action, DefaultAction::Sleep);
        assert!(!settings.auto_start_enabled);
        assert!(settings.wake_pre_read_enabled);
    }

    #[test]
    fn settings_round_trips_json_and_falls_back_on_corrupt_input() {
        let json = r#"{"DefaultAction":"Offline","AutoStartEnabled":true}"#;
        let parsed = AppSettings::parse_or_default(json);
        assert_eq!(parsed.default_action, DefaultAction::Offline);
        assert!(parsed.auto_start_enabled);
        assert!(parsed.wake_pre_read_enabled);

        let serialized = parsed.to_pretty_json().expect("serialize");
        let reparsed = AppSettings::parse_or_default(&serialized);
        assert_eq!(reparsed, parsed);

        assert_eq!(
            AppSettings::parse_or_default("{not valid json"),
            AppSettings::default()
        );
    }

    #[test]
    fn startup_summary_uses_injected_platform_probe() {
        let summary = startup_status_summary(&AppSettings::default(), &FakeProbe);
        assert!(summary.contains("PID: 42"));
        assert!(summary.contains("Toast: SleepyHdd"));
    }
}
