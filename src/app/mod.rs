//! 应用入口、UI 状态绑定、单实例与事件循环保活（DESIGN.md §3 / §4 / ADR-0007）。
//!
//! - [`controller`]：core 服务 ↔ Slint 组件的组装层与线程编组；
//! - [`view_model`]：core 快照 → Slint 视图模型的纯函数（文案唯一真源在 core）；
//! - [`dialog`]：新增策略弹窗的校验与草稿转换纯函数。

pub mod controller;
pub mod dialog;
pub mod view_model;

use std::sync::Arc;
use std::time::Duration;

use slint::{CloseRequestResponse, ComponentHandle};

use crate::core::{
    AutoStartRegistrar, FileSettingsStore, FileStateStore, NotificationMessage,
    NotificationSeverity,
};
use crate::ui::{AppTray, MainWindow};
use crate::win32::{
    assets, autostart::TaskSchedulerAutoStartRegistrar, device_ops::Win32DiskDeviceOps,
    single_instance::{acquire_or_notify, InstanceOutcome}, timezone,
    toast::{self, ToastNotifier},
};

use controller::{
    AppController, AppDependencies, EventLoopMainThread, Notifier, ThreadSpawner, TrayIcons,
    UiSlot,
};

/// `core::AutoStartRegistrar` → `win32::TaskSchedulerAutoStartRegistrar` 适配
/// （任务名 `"Sleepy HDD 开机自动启动"` 由 win32 层常量保证）。
struct Win32AutoStart(TaskSchedulerAutoStartRegistrar);

impl AutoStartRegistrar for Win32AutoStart {
    fn register(&self, exe_path: &str) -> Result<(), String> {
        self.0.register(exe_path)
    }

    fn unregister(&self) -> Result<(), String> {
        self.0.unregister()
    }

    fn is_registered(&self) -> Result<bool, String> {
        Ok(self.0.is_registered())
    }
}

/// `core::notifications` → WinRT Toast（异常时 `ToastNotifier` 内部降级托盘气泡）。
struct ToastNotifierSender(ToastNotifier);

impl Notifier for ToastNotifierSender {
    fn notify(&self, message: &NotificationMessage) {
        let severity = match message.severity {
            NotificationSeverity::Info => toast::NotificationSeverity::Info,
            NotificationSeverity::Warning => toast::NotificationSeverity::Warning,
        };
        let _ = self.0.notify(&message.title, &message.body, severity);
    }
}

/// 内嵌托盘图标（ADR-0007 单文件要求：PNG 随 `include_bytes!` 打进 exe）。
struct EmbeddedTrayIcons;

impl TrayIcons for EmbeddedTrayIcons {
    fn normal(&self) -> slint::Image {
        assets::tray_normal_image().unwrap_or_default()
    }

    fn sleeping(&self) -> slint::Image {
        assets::tray_sleeping_image().unwrap_or_default()
    }
}

/// 启动顺序（DESIGN.md §2 / ADR-0005/0007/0008）：
/// 单实例判定最先 → 组装 UI 与控制器 → 启动恢复 → 开机自启校准 → 初始枚举 → 调度器 → 事件循环。
pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let slot = UiSlot::new();
    let outcome = acquire_or_notify({
        let slot = Arc::clone(&slot);
        move || slot.activate_main_window()
    })
    .map_err(|err| -> Box<dyn std::error::Error> { err.into() })?;

    // 第二实例：已经命名管道通知主实例唤醒主窗口，本实例直接退出。
    let _guard = match outcome {
        InstanceOutcome::Secondary { notified: _ } => return Ok(()),
        InstanceOutcome::Primary(guard) => guard,
    };

    let window = MainWindow::new()?;
    let tray = AppTray::new()?;
    slot.set(window.as_weak(), tray.as_weak());

    let controller = AppController::new(AppDependencies {
        settings: Arc::new(FileSettingsStore::default()),
        state: Arc::new(FileStateStore::default()),
        ops: Arc::new(Win32DiskDeviceOps::new()),
        registrar: Arc::new(Win32AutoStart(TaskSchedulerAutoStartRegistrar::new())),
        notifier: Arc::new(ToastNotifierSender(ToastNotifier::new())),
        clock: controller::default_clock(timezone::local_utc_offset_seconds()),
        timer: controller::default_timer(),
        spawner: Arc::new(ThreadSpawner),
        main: Arc::new(EventLoopMainThread),
        icons: Arc::new(EmbeddedTrayIcons),
        slot: Arc::clone(&slot),
        exe_path: std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        exit_timeout: Duration::from_secs(10),
    });
    controller.connect(&window, &tray);

    // 关闭主窗口默认隐藏到托盘，依赖可见 `SystemTrayIcon` 保活事件循环（DESIGN.md §4.3）。
    window
        .window()
        .on_close_requested(|| CloseRequestResponse::HideWindow);

    controller.start_up();

    window.show()?;
    window.run()?;
    Ok(())
}
