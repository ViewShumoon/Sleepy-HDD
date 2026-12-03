use sleepy_hdd::ui::MainWindow;
use slint::ComponentHandle;

#[test]
fn main_window_exposes_status_and_refresh_callback_in_headless_backend() {
    i_slint_backend_testing::init_no_event_loop();

    let window = MainWindow::new().expect("create MainWindow in headless backend");
    assert_eq!(window.get_status_text().as_str(), "就绪");
    assert_eq!(window.get_managed_disk_count(), 0);

    let weak = window.as_weak();
    window.on_refresh_requested(move || {
        if let Some(w) = weak.upgrade() {
            w.set_status_text("已刷新".into());
            w.set_managed_disk_count(2);
        }
    });

    let buttons: Vec<_> =
        i_slint_backend_testing::ElementHandle::find_by_accessible_label(&window, "刷新磁盘列表")
            .collect();
    assert_eq!(buttons.len(), 1, "expected one refresh button");
    buttons[0].invoke_accessible_default_action();

    assert_eq!(window.get_status_text().as_str(), "已刷新");
    assert_eq!(window.get_managed_disk_count(), 2);
}
