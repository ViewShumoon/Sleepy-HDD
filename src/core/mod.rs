pub mod autostart;
pub mod byte_format;
pub mod devices;
pub mod inventory;
pub mod lifecycle;
pub mod notifications;
pub mod scheduler;
pub mod state_machine;
pub mod store;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
pub mod tray;

/// 为"缝隙" trait 一次生成 `impl T for &T` 与 `impl T for Arc<T>` 两个转发
/// 实现（评审 N2）。
///
/// 取舍说明：6 个 seam trait 的这两份手写转发样板合计约 200 行，且委托体
/// 完全同构（`(**self).方法(参数)`），不存在任何会变的地方——正是宏该吃的
/// 部分。宏体本身无逻辑；调用处只列"方法名(参数: 类型) -> 返回"清单，与
/// trait 定义一旦漂移编译立即失败，不存在宏悄悄生成错代码的空间。相较
/// 之下"删掉 blanket impl 改用 &dyn/Arc<dyn 显式转换"会让全部注入替身的
/// 测试端产生大量 `as &dyn _` 噪音，改动面远大于本宏。
macro_rules! delegate_blanket_impls {
    ($trait:ident {
        $($method:ident ( $($arg:ident : $arg_ty:ty),* $(,)? ) $( -> $ret:ty )? ;)*
    }) => {
        impl<T: $trait + ?Sized> $trait for &T {
            $(
                fn $method(&self, $($arg: $arg_ty),*) $( -> $ret )? {
                    (**self).$method($($arg),*)
                }
            )*
        }

        impl<T: $trait + ?Sized> $trait for std::sync::Arc<T> {
            $(
                fn $method(&self, $($arg: $arg_ty),*) $( -> $ret )? {
                    (**self).$method($($arg),*)
                }
            )*
        }
    };
}

pub(crate) use delegate_blanket_impls;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
