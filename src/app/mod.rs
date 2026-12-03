use slint::{CloseRequestResponse, ComponentHandle};

use crate::core::{AppSettings, startup_status_summary};
use crate::ui::{AppTray, MainWindow};
use crate::win32::Win32Platform;

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let settings = AppSettings::default();
    let window = MainWindow::new()?;
    let tray = AppTray::new()?;

    window.set_status_text(startup_status_summary(&settings, &Win32Platform).into());

    // 关闭主窗口默认隐藏到托盘，依赖可见 `SystemTrayIcon` 保活事件循环（ADR-0007 / DESIGN.md 4.3）。
    window
        .window()
        .on_close_requested(|| CloseRequestResponse::HideWindow);

    let weak_for_refresh = window.as_weak();
    window.on_refresh_requested(move || {
        if let Some(w) = weak_for_refresh.upgrade() {
            w.set_status_text("已触发手动刷新（脚手架占位）".into());
        }
    });

    let weak_for_tray = window.as_weak();
    tray.on_show_window(move || {
        if let Some(w) = weak_for_tray.upgrade() {
            let _ = w.show();
        }
    });

    tray.on_quit_requested(|| {
        let _ = slint::quit_event_loop();
    });

    window.run()?;
    Ok(())
}
