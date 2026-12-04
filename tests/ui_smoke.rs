//! 无头 UI 冒烟 + 控制器行为测试（i-slint-backend-testing）。
//!
//! 缝隙：`AppController`（公开 API）× 注入 fake（设备/存储/注册器/通知/后台执行器/主线程）×
//! `MainWindow`/`AppTray` 组件属性与可访问动作。断言文案全部来自 DESIGN.md §4 规格。

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use i_slint_backend_testing::ElementHandle;
use sleepy_hdd::app::controller::{
    AppController, AppDependencies, MainThread, Notifier, TaskSpawner, ThreadSpawner, TrayIcons,
    UiSlot,
};
use sleepy_hdd::app::{dialog, view_model};
use sleepy_hdd::core::{
    AppSettings, AutoStartRegistrar, Clock, DayOfWeekMask, DefaultAction, DiskBusType,
    DiskDescriptor, DiskDeviceOps, DiskSchedule, DiskState, LocalDateTime, ManagedDisk,
    NotificationMessage, NotificationSeverity, RestrictedReason, ScheduleTargetState, ScheduleTime,
    ScheduleTimer, SettingsStore, StateStore, VolumeDescriptor,
};
use sleepy_hdd::core::testing::FakeDiskOps;
use sleepy_hdd::ui::{AppTray, DiskCard, MainWindow};
use slint::{ComponentHandle, Model, SharedString};

// ---------------------------------------------------------------------------
// fakes
// ---------------------------------------------------------------------------

fn descriptor(number: u32, model: &str) -> DiskDescriptor {
    DiskDescriptor {
        disk_number: number,
        bus_type: DiskBusType::Sata,
        model: model.to_string(),
        serial_number: format!("SN{number}"),
        size_bytes: 1_000_204_886_016,
    }
}

fn volume(disk: u32, letter: &str, label: &str) -> VolumeDescriptor {
    VolumeDescriptor {
        volume_path: format!(r"\\?\Volume{{{letter}-{disk}}}\\"),
        disk_number: Some(disk),
        drive_letter: Some(letter.to_string()),
        label: Some(label.to_string()),
        total_bytes: Some(500_000_000_000),
        free_bytes: Some(100_000_000_000),
    }
}

fn managed_disk(number: u32, model: &str, serial: &str, restricted: bool) -> ManagedDisk {
    ManagedDisk {
        disk_number: number,
        bus_type: DiskBusType::Sata,
        model: model.to_string(),
        serial_number: serial.to_string(),
        size_bytes: 1,
        volumes: Vec::new(),
        restricted_reasons: if restricted {
            vec![RestrictedReason::Pagefile]
        } else {
            Vec::new()
        },
    }
}

#[derive(Default)]
struct MemSettings(Mutex<AppSettings>);

impl MemSettings {
    fn current(&self) -> AppSettings {
        self.0.lock().unwrap().clone()
    }
}

impl SettingsStore for MemSettings {
    fn load(&self) -> AppSettings {
        self.current()
    }

    fn save(&self, settings: &AppSettings) -> io::Result<()> {
        *self.0.lock().unwrap() = settings.clone();
        Ok(())
    }
}

#[derive(Default)]
struct MemState(Mutex<HashMap<String, DiskState>>);

impl MemState {
    fn entries(&self) -> HashMap<String, DiskState> {
        self.0.lock().unwrap().clone()
    }

    fn seed(&self, serial: &str, state: DiskState) {
        self.0
            .lock()
            .unwrap()
            .insert(serial.to_string(), state);
    }
}

impl StateStore for MemState {
    fn record(&self, serial_number: &str, state: DiskState) -> io::Result<()> {
        self.seed(serial_number, state);
        Ok(())
    }

    fn forget(&self, serial_number: &str) -> io::Result<()> {
        self.0.lock().unwrap().remove(serial_number);
        Ok(())
    }

    fn load(&self) -> HashMap<String, DiskState> {
        self.entries()
    }
}

/// 固定时钟：2026-01-01（周四）12:00 本地时间。
struct FakeClock;

impl Clock for FakeClock {
    fn now(&self) -> LocalDateTime {
        LocalDateTime::from_civil(2026, 1, 1, 12, 0, 0).unwrap()
    }
}

#[derive(Default)]
struct FakeTimer {
    scheduled: AtomicUsize,
    delays: Mutex<Vec<u64>>,
    cancelled: AtomicUsize,
}

impl ScheduleTimer for FakeTimer {
    fn schedule_once(&self, delay: Duration, _callback: Box<dyn FnOnce() + Send>) {
        self.scheduled.fetch_add(1, Ordering::Relaxed);
        self.delays.lock().unwrap().push(delay.as_secs());
    }

    fn cancel(&self) {
        self.cancelled.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct FakeRegistrar {
    calls: Mutex<Vec<String>>,
    fail_register: AtomicBool,
    fail_unregister: AtomicBool,
}

impl FakeRegistrar {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl AutoStartRegistrar for FakeRegistrar {
    fn register(&self, exe_path: &str) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("register:{exe_path}"));
        if self.fail_register.load(Ordering::Relaxed) {
            return Err("注册失败（模拟）".to_string());
        }
        Ok(())
    }

    fn unregister(&self) -> Result<(), String> {
        self.calls.lock().unwrap().push("unregister".to_string());
        if self.fail_unregister.load(Ordering::Relaxed) {
            return Err("注销失败（模拟）".to_string());
        }
        Ok(())
    }

    fn is_registered(&self) -> Result<bool, String> {
        Ok(false)
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<NotificationMessage>>);

impl Recorder {
    fn messages(&self) -> Vec<NotificationMessage> {
        self.0.lock().unwrap().clone()
    }
}

impl Notifier for Recorder {
    fn notify(&self, message: &NotificationMessage) {
        self.0.lock().unwrap().push(message.clone());
    }
}

/// 后台执行器替身：任务排队，由测试决定何时运行（用于观察忙态标记）。
#[derive(Default)]
struct QueuedSpawner {
    queue: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
}

impl QueuedSpawner {
    fn pending(&self) -> usize {
        self.queue.lock().unwrap().len()
    }

    fn run_one(&self) {
        let task = {
            let mut queue = self.queue.lock().unwrap();
            (!queue.is_empty()).then(|| queue.remove(0))
        };
        if let Some(task) = task {
            task();
        }
    }
}

impl TaskSpawner for QueuedSpawner {
    fn spawn(&self, task: Box<dyn FnOnce() + Send>) {
        self.queue.lock().unwrap().push(task);
    }
}

/// 主线程缝隙替身：直接执行 post，并记录 quit。
#[derive(Default)]
struct DirectMain {
    quit_requested: AtomicBool,
}

impl MainThread for DirectMain {
    fn post(&self, task: Box<dyn FnOnce() + Send>) {
        task();
    }

    fn quit(&self) {
        self.quit_requested.store(true, Ordering::Relaxed);
    }
}

/// 空图标：避免在无头测试中创建真实系统托盘图标。
struct BlankIcons;

impl TrayIcons for BlankIcons {
    fn normal(&self) -> slint::Image {
        slint::Image::default()
    }

    fn sleeping(&self) -> slint::Image {
        slint::Image::default()
    }
}

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

/// 每个测试线程都需要各自的测试后端实例（`init_no_event_loop` 是线程级的，
/// 同一线程重复调用会 panic，跨线程不调用则会回退到 winit 后端）。
fn init_backend() {
    thread_local! {
        static INIT: () = i_slint_backend_testing::init_no_event_loop();
    }
    INIT.with(|_| ());
}

struct Harness {
    window: MainWindow,
    tray: AppTray,
    controller: Arc<AppController>,
    spawner: Arc<QueuedSpawner>,
    ops: Arc<FakeDiskOps>,
    settings: Arc<MemSettings>,
    state: Arc<MemState>,
    notifier: Arc<Recorder>,
    registrar: Arc<FakeRegistrar>,
    timer: Arc<FakeTimer>,
    main: Arc<DirectMain>,
}

impl Harness {
    /// 构造未启动的 harness：fake 配置完成后调用 `start()` 走启动序列。
    fn build(settings: AppSettings) -> Self {
        init_backend();

        let ops = Arc::new(FakeDiskOps::default());
        // ui_smoke 的盘全部按机械盘受管处理（inventory fake 语义不同）。
        *ops.default_seek_penalty.lock().unwrap() = Some(true);
        let settings = Arc::new(MemSettings(Mutex::new(settings)));
        let state = Arc::new(MemState::default());
        let notifier = Arc::new(Recorder::default());
        let registrar = Arc::new(FakeRegistrar::default());
        let timer = Arc::new(FakeTimer::default());
        let main = Arc::new(DirectMain::default());
        let spawner = Arc::new(QueuedSpawner::default());

        let window = MainWindow::new().expect("create MainWindow in headless backend");
        let tray = AppTray::new().expect("create AppTray in headless backend");

        let controller = AppController::new(AppDependencies {
            settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
            state: Arc::clone(&state) as Arc<dyn StateStore>,
            ops: Arc::clone(&ops) as Arc<dyn DiskDeviceOps>,
            registrar: Arc::clone(&registrar) as Arc<dyn AutoStartRegistrar>,
            notifier: Arc::clone(&notifier) as Arc<dyn Notifier>,
            clock: Arc::new(FakeClock),
            timer: Arc::clone(&timer) as Arc<dyn ScheduleTimer>,
            spawner: Arc::clone(&spawner) as Arc<dyn TaskSpawner>,
            main: Arc::clone(&main) as Arc<dyn MainThread>,
            icons: Arc::new(BlankIcons),
            slot: UiSlot::new(),
            exe_path: r"C:\Apps\SleepyHDD.exe".to_string(),
            app_version: "test".to_string(),
        });
        controller.connect(&window, &tray);

        Self {
            window,
            tray,
            controller,
            spawner,
            ops,
            settings,
            state,
            notifier,
            registrar,
            timer,
            main,
        }
    }

    /// 执行启动序列（单实例之后的部分）。
    fn start(&self) {
        self.controller.start_up();
    }

    /// 排空后台任务队列。
    fn drain(&self) {
        while self.spawner.pending() > 0 {
            self.spawner.run_one();
        }
    }
}

/// 两台可操作 SATA HDD（盘 0 带 D 卷）+ 一台受限盘（盘 9，空型号，ATA 试探失败）。
fn harness() -> Harness {
    let h = Harness::build(AppSettings::default());
    h.ops.set_disks(
        vec![
            descriptor(0, "ST1000DM010"),
            descriptor(1, "WDC WD20"),
            descriptor(9, ""),
        ],
        vec![volume(0, "D", "Data")],
    );
    h.ops.ata_unavailable.lock().unwrap().insert(9);
    h.start();
    h
}

fn harness_with(disks: Vec<DiskDescriptor>, volumes: Vec<VolumeDescriptor>) -> Harness {
    let h = Harness::build(AppSettings::default());
    h.ops.set_disks(disks, volumes);
    h.start();
    h
}

fn cards(window: &MainWindow) -> Vec<DiskCard> {
    window.get_disk_cards().iter().collect()
}

/// 轮询等待条件成立（用于跨线程异步退出路径；超时即断言失败）。
fn wait_until(condition: impl Fn() -> bool, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    condition()
}

fn find_button(window: &MainWindow, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(window, label)
        .next()
        .unwrap_or_else(|| panic!("expected an accessible element labelled {label:?}"))
}

fn click(window: &MainWindow, label: &str) {
    find_button(window, label).invoke_accessible_default_action();
}

// ---------------------------------------------------------------------------
// 主窗口：布局随窗口拉长的回归
// ---------------------------------------------------------------------------

/// 回归：齿轮按钮必须真的渲染出 ⚙ 字形（软件渲染器系统字体回退缺 U+2699 时按钮空白）。
#[test]
fn gear_button_glyph_renders() {
    // 本测试线程独立初始化带软件渲染器的测试后端（字体行为与真实应用一致）。
    slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: false,
            renderer_name: Some("software".into()),
        },
    )))
    .expect("init software renderer testing backend");

    let window = MainWindow::new().expect("create MainWindow");
    window.window().set_size(slint::LogicalSize::new(800., 600.));

    let dark_pixels = |snap: &slint::SharedPixelBuffer<slint::Rgba8Pixel>,
                       x0: usize,
                       y0: usize,
                       x1: usize,
                       y1: usize|
    -> usize {
        // 诊断探针：区域内亮度低于阈值的像素数（浅色主题下深色字形）。
        let bytes = unsafe {
            std::slice::from_raw_parts(
                snap.as_slice().as_ptr() as *const u8,
                snap.as_slice().len() * 4,
            )
        };
        let w = snap.width() as usize;
        (y0..y1)
            .flat_map(|y| (x0..x1).map(move |x| (x, y)))
            .filter(|(x, y)| {
                let i = (y * w + x) * 4;
                (bytes[i] as u32 + bytes[i + 1] as u32 + bytes[i + 2] as u32) / 3 < 100
            })
            .count()
    };

    // 齿轮按钮内部（Rectangle 36×36，内缩避开边框）
    let gear = ElementHandle::find_by_accessible_label(&window, "⚙")
        .next()
        .expect("gear button");
    let gp = gear.absolute_position();
    let gs = gear.size();
    let snap = window.window().take_snapshot().expect("snapshot");
    let gear_dark = dark_pixels(
        &snap,
        (gp.x + gs.width * 0.2) as usize,
        (gp.y + gs.height * 0.2) as usize,
        (gp.x + gs.width * 0.8) as usize,
        (gp.y + gs.height * 0.8) as usize,
    );
    // 暗色像素包围盒（判断图标在按钮内的居中偏移）
    let dark_bbox = |snap: &slint::SharedPixelBuffer<slint::Rgba8Pixel>,
                     x0: usize,
                     y0: usize,
                     x1: usize,
                     y1: usize|
    -> Option<(usize, usize, usize, usize)> {
        let bytes = unsafe {
            std::slice::from_raw_parts(
                snap.as_slice().as_ptr() as *const u8,
                snap.as_slice().len() * 4,
            )
        };
        let w = snap.width() as usize;
        let (mut min_x, mut min_y) = (usize::MAX, usize::MAX);
        let (mut max_x, mut max_y) = (0usize, 0usize);
        let mut found = false;
        for y in y0..y1 {
            for x in x0..x1 {
                let i = (y * w + x) * 4;
                if (bytes[i] as u32 + bytes[i + 1] as u32 + bytes[i + 2] as u32) / 3 < 100 {
                    found = true;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        found.then_some((min_x, min_y, max_x, max_y))
    };
    let bbox = dark_bbox(&snap, gp.x as usize, gp.y as usize, (gp.x + gs.width) as usize, (gp.y + gs.height) as usize)
        .expect("gear icon pixels");
    let cx = (bbox.0 + bbox.2) as f32 / 2.0;
    let cy = (bbox.1 + bbox.3) as f32 / 2.0;
    let dx = cx - (gp.x + gs.width / 2.0);
    let dy = cy - (gp.y + gs.height / 2.0);
    assert!(
        dx.abs() < 1.5 && dy.abs() < 1.5,
        "齿轮图标未居中：偏移=({dx},{dy}) bbox={bbox:?}"
    );

    // 阳性对照：设置页返回按钮「←」用同一探针应能检出字形
    window.set_show_settings(true);
    let snap2 = window.window().take_snapshot().expect("snapshot2");
    let back = ElementHandle::find_by_accessible_label(&window, "←")
        .next()
        .expect("back button");
    let bp = back.absolute_position();
    let bs = back.size();
    let back_dark = dark_pixels(
        &snap2,
        (bp.x + bs.width * 0.2) as usize,
        (bp.y + bs.height * 0.2) as usize,
        (bp.x + bs.width * 0.8) as usize,
        (bp.y + bs.height * 0.8) as usize,
    );
    // 返回图标同样须居中
    let bb = dark_bbox(
        &snap2,
        bp.x as usize,
        bp.y as usize,
        (bp.x + bs.width) as usize,
        (bp.y + bs.height) as usize,
    )
    .expect("back icon pixels");
    let bdx = (bb.0 + bb.2) as f32 / 2.0 - (bp.x + bs.width / 2.0);
    let bdy = (bb.1 + bb.3) as f32 / 2.0 - (bp.y + bs.height / 2.0);
    assert!(
        bdx.abs() < 1.5 && bdy.abs() < 1.5,
        "返回图标未居中：偏移=({bdx},{bdy}) bbox={bb:?}"
    );
    assert!(
        back_dark > 3,
        "对照失效：返回按钮「←」也未检出字形（back_dark={back_dark}），探针不可信"
    );
    assert!(gear_dark > 10, "齿轮图标未渲染：gear_dark={gear_dark}");
}

/// 回归：窗口竖向拉长后，卡片按钮/全局按钮行/设置页间距不得跟着拉长。
#[test]
fn window_growth_does_not_stretch_fixed_rows() {
    let h = harness();
    let win = h.window.window();

    // --- 磁盘页（有盘）：卡片动作按钮高度 ---
    win.set_size(slint::LogicalSize::new(800., 600.));
    let card_btn = ElementHandle::find_by_accessible_label(&h.window, "休眠")
        .next()
        .expect("card action button");
    let card_btn_h_small = card_btn.size().height;
    win.set_size(slint::LogicalSize::new(800., 1200.));
    let card_btn_h_large = card_btn.size().height;
    assert!(
        (card_btn_h_large - card_btn_h_small).abs() < 1.0,
        "卡片动作按钮被拉长 {card_btn_h_small:?} → {card_btn_h_large:?}"
    );

    // --- 磁盘页（空态）：全局按钮行 + 齿轮纵向位置 ---
    let e = harness_with(vec![], vec![]);
    let ewin = e.window.window();
    ewin.set_size(slint::LogicalSize::new(800., 600.));
    let sleep_all = find_button(&e.window, "全部休眠");
    let gear = find_button(&e.window, "⚙");
    let btn_h_small = sleep_all.size().height;
    let gear_y_small = gear.absolute_position().y;
    ewin.set_size(slint::LogicalSize::new(800., 1200.));
    let btn_h_large = sleep_all.size().height;
    let gear_y_large = gear.absolute_position().y;
    assert!(
        (btn_h_large - btn_h_small).abs() < 1.0,
        "空态全局按钮随行高被拉长 {btn_h_small:?} → {btn_h_large:?}"
    );
    assert!(
        (gear_y_large - gear_y_small).abs() < 1.0,
        "齿轮按钮纵向漂移 y {gear_y_small:?} → {gear_y_large:?}"
    );

    // --- 设置页：区块间距不得随窗口拉长 ---
    h.window.set_show_settings(true);
    win.set_size(slint::LogicalSize::new(800., 600.));
    let add = find_button(&h.window, "新增策略");
    let refresh = find_button(&h.window, "刷新磁盘列表");
    let gap_small = refresh.absolute_position().y - add.absolute_position().y;

    win.set_size(slint::LogicalSize::new(800., 1200.));
    let gap_large = refresh.absolute_position().y - add.absolute_position().y;

    assert!(
        (gap_large - gap_small).abs() < 1.0,
        "设置页控件间距被拉长 {gap_small:?} → {gap_large:?}"
    );
}

// ---------------------------------------------------------------------------
// 主窗口：磁盘卡片 / 空态 / 导航
// ---------------------------------------------------------------------------

#[test]
fn startup_populates_cards_from_injected_snapshot() {
    let h = harness();

    let shown = cards(&h.window);
    assert_eq!(shown.len(), 3);

    // 盘 0：在线、默认动作休眠、有卷与用量
    assert_eq!(shown[0].title.as_str(), "ST1000DM010");
    assert_eq!(shown[0].badge_text.as_str(), "在线");
    assert_eq!(shown[0].badge_kind, view_model::BADGE_ONLINE);
    assert_eq!(shown[0].capacity.as_str(), "932 GB");
    let volume_row = shown[0].volumes.iter().next().expect("volume row");
    assert_eq!(volume_row.name.as_str(), "D: Data");
    assert_eq!(volume_row.usage.as_str(), "已用 373 GB / 共 466 GB");
    assert_eq!(shown[0].action_label.as_str(), "休眠");
    assert!(shown[0].has_action && shown[0].action_enabled);
    assert_eq!(shown[0].error_text.as_str(), "");

    // 盘 9：受限 → 无按钮、红徽章、主因 + tooltip；空型号回退标题
    assert_eq!(shown[2].title.as_str(), "磁盘 #9");
    assert_eq!(shown[2].badge_kind, view_model::BADGE_RESTRICTED);
    assert_eq!(shown[2].badge_text.as_str(), "受限 · ATA pass-through 不可用");
    assert_eq!(shown[2].badge_tooltip.as_str(), "ATA pass-through 不可用");
    assert!(!shown[2].has_action, "DESIGN §4.1：受限盘无动作按钮");
    assert_eq!(shown[2].action_label.as_str(), "");

    assert!(h.window.get_has_disks());
    assert_eq!(h.window.get_page_title().as_str(), "机械硬盘");
    assert_eq!(h.window.get_all_action_label().as_str(), "全部休眠");
    assert_eq!(h.window.get_wake_all_label().as_str(), "全部唤醒");
}

#[test]
fn empty_state_when_no_managed_disks() {
    let h = harness_with(vec![], vec![]);
    assert_eq!(h.window.get_disk_cards().row_count(), 0);
    assert!(!h.window.get_has_disks());
    assert_eq!(
        h.window.get_empty_state_text().as_str(),
        "未发现受管的机械硬盘"
    );
    // 评审 S5 / DESIGN §4.1：无盘不禁用全局按钮（仅全局操作进行中禁用）
    assert_eq!(
        find_button(&h.window, "全部休眠").accessible_enabled(),
        Some(true)
    );
    assert_eq!(
        find_button(&h.window, "全部唤醒").accessible_enabled(),
        Some(true)
    );
}

#[test]
fn nav_buttons_carry_legacy_tooltips_and_36x36_size() {
    // 评审 S3 / legacy §3.2：返回箭头 tooltip「返回」、设置齿轮 tooltip「设置」，
    // 均为 36×36 图标按钮。Tooltip 元素本体需悬停计时器（无法无头断言弹出），
    // 这里以同一文案的 accessible-description 作为可测镜像 + 尺寸断言。
    let h = harness();

    let gear = find_button(&h.window, "⚙");
    assert_eq!(gear.accessible_description().as_deref(), Some("设置"));
    let gear_size = gear.size();
    assert!(
        (gear_size.width - 36.0).abs() < 0.01 && (gear_size.height - 36.0).abs() < 0.01,
        "设置按钮应为 36×36：{gear_size:?}"
    );

    click(&h.window, "⚙");
    let back = find_button(&h.window, "←");
    assert_eq!(back.accessible_description().as_deref(), Some("返回"));
    let back_size = back.size();
    assert!(
        (back_size.width - 36.0).abs() < 0.01 && (back_size.height - 36.0).abs() < 0.01,
        "返回按钮应为 36×36：{back_size:?}"
    );
}

#[test]
fn settings_navigation_switches_page_title_and_sections() {
    let h = harness();
    assert_eq!(h.window.get_page_title().as_str(), "机械硬盘");

    click(&h.window, "⚙");
    assert!(h.window.get_show_settings());
    assert_eq!(h.window.get_page_title().as_str(), "设置");
    // 设置页元素存在（隐藏页面不实例化）
    assert!(ElementHandle::find_by_accessible_label(&h.window, "刷新磁盘列表").next().is_some());
    // 关于：版本文案
    assert_eq!(h.window.get_about_text().as_str(), "Sleepy HDD · vtest");
    assert_eq!(
        h.window.get_about_description().as_str(),
        "手动控制内置机械硬盘休眠/离线的 Windows 工具。"
    );

    click(&h.window, "←");
    assert!(!h.window.get_show_settings());
    assert_eq!(h.window.get_page_title().as_str(), "机械硬盘");
}

// ---------------------------------------------------------------------------
// 单盘操作：忙态标记、状态联动、失败反馈
// ---------------------------------------------------------------------------

#[test]
fn card_action_button_dispatches_toggle_with_busy_flag() {
    let h = harness();

    let sleep_buttons: Vec<ElementHandle> =
        ElementHandle::find_by_accessible_label(&h.window, "休眠").collect();
    assert_eq!(sleep_buttons.len(), 2, "two actionable online disks");
    sleep_buttons[0].invoke_accessible_default_action();

    // 后台任务未执行前应处于忙态：本盘按钮禁用、卡片徽章未变
    assert!(h.controller.is_disk_busy(0));
    assert!(!cards(&h.window)[0].action_enabled);
    assert_eq!(cards(&h.window)[0].badge_text.as_str(), "在线");

    // 执行后台任务 → 磁盘进入休眠、按钮变“唤醒”、托盘图标切睡眠变体、状态文件在案
    h.drain();
    let updated = &cards(&h.window)[0];
    assert_eq!(updated.badge_text.as_str(), "休眠");
    assert_eq!(updated.action_label.as_str(), "唤醒");
    assert!(updated.action_enabled);
    assert_eq!(h.tray.get_icon_variant(), view_model::TRAY_ICON_SLEEPING);
    assert_eq!(h.state.entries().get("SN0"), Some(&DiskState::Sleeping));
    assert!(h.ops.calls().contains(&"standby:0".to_string()));
    assert!(!h.controller.is_disk_busy(0));
    assert!(!h.controller.is_global_busy());
}

#[test]
fn restricted_and_unknown_disks_ignore_action_requests() {
    let h = harness();
    h.controller.request_disk_action(9); // 受限
    h.controller.request_disk_action(42); // 不存在
    assert!(h.ops.calls().is_empty());
    assert!(!h.controller.is_disk_busy(9));
}

#[test]
fn lock_failure_shows_error_line_with_occupants_and_toasts() {
    let h = harness();
    h.ops
        .lock_failures
        .lock()
        .unwrap()
        .insert(r"\\?\Volume{D-0}\\".to_string());
    h.ops.set_occupants(
        r"\\?\Volume{D-0}\\",
        vec!["SearchIndexer.exe".to_string(), "MsMpEng.exe".to_string()],
    );

    // 触发盘 0 动作（默认动作=休眠）
    let buttons: Vec<ElementHandle> =
        ElementHandle::find_by_accessible_label(&h.window, "休眠").collect();
    buttons[0].invoke_accessible_default_action();
    h.drain();

    let card = &cards(&h.window)[0];
    assert_eq!(
        card.error_text.as_str(),
        "卷 D: 正被其他程序占用，无法锁定。 占用进程：SearchIndexer.exe、MsMpEng.exe"
    );
    assert_eq!(card.badge_text.as_str(), "在线", "失败后保持在线");
    let toasts = h.notifier.messages();
    assert_eq!(toasts.len(), 1);
    assert_eq!(toasts[0].title, "磁盘操作失败 · ST1000DM010");
    assert_eq!(toasts[0].severity, NotificationSeverity::Warning);
    assert!(toasts[0].body.contains("占用进程：SearchIndexer.exe、MsMpEng.exe"));

    // 修复后重试成功：红字清除、状态联动
    h.ops.lock_failures.lock().unwrap().clear();
    h.controller.request_disk_action(0);
    h.drain();
    assert_eq!(cards(&h.window)[0].error_text.as_str(), "");
    assert_eq!(cards(&h.window)[0].badge_text.as_str(), "休眠");
}

// ---------------------------------------------------------------------------
// 全局操作 + 默认动作文案联动
// ---------------------------------------------------------------------------

#[test]
fn default_action_change_recouples_all_labels_and_persists() {
    let h = harness();

    // 用户在下拉框选择“离线”（selected 回调 → 控制器；同时验证索引同步）
    h.window.invoke_default_action_selected(1);
    assert_eq!(h.window.get_default_action_index(), 1);

    assert_eq!(h.settings.current().default_action, DefaultAction::Offline);
    assert_eq!(h.window.get_all_action_label().as_str(), "全部离线");
    assert!(
        ElementHandle::find_by_accessible_label(&h.window, "全部休眠").next().is_none(),
        "顶栏按钮文案随默认动作切换"
    );
    assert!(ElementHandle::find_by_accessible_label(&h.window, "全部离线").next().is_some());
    assert_eq!(cards(&h.window)[0].action_label.as_str(), "离线");
    assert_eq!(h.tray.get_all_action_label().as_str(), "全部离线");
    assert_eq!(
        h.tray.get_disk_items().iter().next().unwrap().text.as_str(),
        "ST1000DM010：离线"
    );
}

#[test]
fn wake_all_and_sleep_all_flow_with_busy_flags() {
    let h = harness();

    // 先休眠盘 0
    h.controller.request_disk_action(0);
    h.drain();
    h.ops.calls.lock().unwrap().clear();

    // 全部唤醒：入队时即置全局忙（顶栏按钮禁用），执行后清除
    h.window.invoke_wake_all_requested();
    assert!(h.controller.is_global_busy());
    assert_eq!(
        find_button(&h.window, "全部唤醒").accessible_enabled(),
        Some(false)
    );
    h.drain();
    assert!(!h.controller.is_global_busy());
    assert_eq!(cards(&h.window)[0].badge_text.as_str(), "在线");
    assert_eq!(h.tray.get_icon_variant(), view_model::TRAY_ICON_NORMAL);
    // 受限盘（9）不参与全局操作
    assert!(!h.ops.calls().iter().any(|call| call.contains("-9")));

    // 全部休眠（跟随默认动作=休眠）
    h.window.invoke_sleep_all_requested();
    h.drain();
    assert_eq!(cards(&h.window)[0].badge_text.as_str(), "休眠");
    assert_eq!(cards(&h.window)[1].badge_text.as_str(), "休眠");
    assert_eq!(cards(&h.window)[2].badge_text.as_str(), "受限 · ATA pass-through 不可用");
    assert_eq!(h.tray.get_icon_variant(), view_model::TRAY_ICON_SLEEPING);
}

// ---------------------------------------------------------------------------
// 设置页：开机自启（失败回滚）、策略列表与弹窗、手动刷新
// ---------------------------------------------------------------------------

#[test]
fn auto_start_toggle_persists_and_rolls_back_on_failure() {
    let h = harness();
    h.window.set_show_settings(true);

    // 成功路径：注册任务 + 落盘 + 开关保持
    h.window.invoke_auto_start_toggled(true);
    assert_eq!(
        h.registrar.calls(),
        vec!["register:C:\\Apps\\SleepyHDD.exe".to_string()]
    );
    assert!(h.settings.current().auto_start_enabled);
    assert!(h.window.get_auto_start());

    // 失败路径：注册失败 → 开关拨回、保持已持久化状态、通知
    h.registrar.fail_register.store(true, Ordering::Relaxed);
    h.window.invoke_auto_start_toggled(false); // 注销成功 → 持久化 false
    h.window.invoke_auto_start_toggled(true); // 注册失败 → 回滚
    assert!(!h.window.get_auto_start(), "失败后开关回滚");
    assert!(!h.settings.current().auto_start_enabled);
    let toasts = h.notifier.messages();
    assert!(toasts.iter().any(|m| m.title == "开机自动启动设置失败"));
}

#[test]
fn schedule_rows_show_summary_and_red_markers() {
    let h = harness();
    h.window.set_show_settings(true);
    let seeded = DiskScheduleLocal {
        id: "fixed-id-1",
        serial: "SN0",
        hour: 23,
        minute: 30,
        days: DayOfWeekMask::MONDAY | DayOfWeekMask::TUESDAY,
        target: ScheduleTargetState::Sleep,
    };
    let ghost = DiskScheduleLocal {
        id: "ghost-id",
        serial: "GONE",
        hour: 6,
        minute: 5,
        days: DayOfWeekMask::EVERY_DAY,
        target: ScheduleTargetState::Offline,
    };
    let restricted = DiskScheduleLocal {
        id: "restricted-id",
        serial: "SN9",
        hour: 1,
        minute: 2,
        days: DayOfWeekMask::SUNDAY,
        target: ScheduleTargetState::Sleep,
    };
    let mut settings = h.settings.current();
    settings.schedules = vec![seeded.into(), ghost.into(), restricted.into()];
    h.settings.save(&settings).unwrap();
    h.controller.apply_to_ui();

    let rows: Vec<_> = h.window.get_schedule_rows().iter().collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0].summary.as_str(),
        "ST1000DM010 · 23:30 · 周一、周二 → 休眠"
    );
    assert_eq!(rows[0].warning.as_str(), "");
    assert_eq!(
        rows[1].summary.as_str(),
        "GONE · 06:05 · 周一、周二、周三、周四、周五、周六、周日 → 离线",
        "磁盘缺失时标签回退序列号"
    );
    assert_eq!(rows[1].warning.as_str(), "磁盘缺失");
    assert_eq!(rows[2].warning.as_str(), "受限");
}

/// 测试侧策略构造糖（与 core `DiskSchedule` 互转）。
struct DiskScheduleLocal {
    id: &'static str,
    serial: &'static str,
    hour: u8,
    minute: u8,
    days: DayOfWeekMask,
    target: ScheduleTargetState,
}

impl From<DiskScheduleLocal> for DiskSchedule {
    fn from(value: DiskScheduleLocal) -> Self {
        DiskSchedule {
            id: value.id.to_string(),
            serial_number: value.serial.to_string(),
            at: ScheduleTime::from_hm(value.hour, value.minute).unwrap(),
            days: value.days,
            target: value.target,
        }
    }
}

#[test]
fn add_schedule_dialog_validates_and_persists_then_schedules() {
    let h = harness();
    h.window.set_show_settings(true);

    click(&h.window, "新增策略");
    assert!(h.window.get_show_dialog());
    // 磁盘下拉仅列非受限盘，格式 "{Model} · {SerialNumber}"
    let options: Vec<SharedString> = h.window.get_dialog_disk_options().iter().collect();
    let expected: Vec<SharedString> =
        vec!["ST1000DM010 · SN0".into(), "WDC WD20 · SN1".into()];
    assert_eq!(options, expected);
    // 默认 23:30 / 周一～周日全选 / 目标休眠 / 可保存
    assert_eq!(h.window.get_dialog_hour(), 23);
    assert_eq!(h.window.get_dialog_minute(), 30);
    assert_eq!(h.window.get_dialog_target(), 0);
    assert_eq!(h.window.get_dialog_days().iter().collect::<Vec<bool>>(), vec![true; 7]);
    assert!(h.window.get_dialog_can_save());
    assert_eq!(find_button(&h.window, "保存").accessible_enabled(), Some(true));
    // 未勾选任何盘时（受限盘不在列表），默认选中第一块
    assert_eq!(h.window.get_dialog_serial().as_str(), "SN0");

    // 取消全部星期 → 保存禁用（“未选盘或未选星期禁用保存”）
    for day in ["周一", "周二", "周三", "周四", "周五", "周六", "周日"] {
        ElementHandle::find_by_accessible_label(&h.window, day)
            .next()
            .unwrap_or_else(|| panic!("day checkbox {day}"))
            .invoke_accessible_default_action();
    }
    assert_eq!(
        h.window.get_dialog_days().iter().collect::<Vec<bool>>(),
        vec![false; 7]
    );
    assert!(!h.window.get_dialog_can_save());
    assert_eq!(
        find_button(&h.window, "保存").accessible_enabled(),
        Some(false)
    );

    // 校验失败时即使回调被直接触发也不落盘（服务端同一真源再校验）
    h.window.invoke_save_schedule_requested("SN0".into(), 23, 30, 0);
    assert!(h.settings.current().schedules.is_empty());

    // 勾选一天后可保存：经按钮点击完整落盘
    ElementHandle::find_by_accessible_label(&h.window, "周三")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    assert!(h.window.get_dialog_can_save());
    click(&h.window, "保存");
    assert!(!h.window.get_show_dialog(), "保存后弹窗关闭");

    let saved = h.settings.current();
    assert_eq!(saved.schedules.len(), 1);
    let schedule = &saved.schedules[0];
    assert_eq!(schedule.serial_number, "SN0");
    assert_eq!(schedule.at, ScheduleTime::from_hm(23, 30).unwrap());
    assert_eq!(schedule.days, DayOfWeekMask::WEDNESDAY);
    assert_eq!(schedule.target, ScheduleTargetState::Sleep);
    assert_eq!(schedule.id.len(), 32);

    // 调度器 reload：按策略重排下一次触发。
    // 固定时钟 2026-01-01（周四）12:00，仅勾选周三 → 下次触发 2026-01-07 23:30
    // = 6 天 + 11.5 小时 = 559800 秒。
    assert!(
        h.timer.scheduled.load(Ordering::Relaxed) >= 1,
        "保存后应重新安排定时器"
    );
    assert_eq!(*h.timer.delays.lock().unwrap().last().unwrap(), 6 * 86_400 + 41_400);

    // 列表行刷新
    let rows: Vec<_> = h.window.get_schedule_rows().iter().collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].summary.as_str(), "ST1000DM010 · 23:30 · 周三 → 休眠");
}

#[test]
fn delete_schedule_removes_and_persists() {
    let h = harness();
    h.window.set_show_settings(true);
    let mut settings = h.settings.current();
    settings.schedules.push(
        DiskScheduleLocal {
            id: "del-id",
            serial: "SN1",
            hour: 2,
            minute: 3,
            days: DayOfWeekMask::FRIDAY,
            target: ScheduleTargetState::Offline,
        }
        .into(),
    );
    h.settings.save(&settings).unwrap();
    h.controller.apply_to_ui();
    assert_eq!(h.window.get_schedule_rows().row_count(), 1);

    click(&h.window, "删除");
    assert!(h.settings.current().schedules.is_empty());
    assert_eq!(h.window.get_schedule_rows().row_count(), 0);
    assert!(
        h.timer.cancelled.load(Ordering::Relaxed) >= 1,
        "无策略时定时器取消"
    );
}

#[test]
fn manual_refresh_reenumerates_cards_schedule_markers_and_tray() {
    let h = harness();
    h.window.set_show_settings(true);
    // 预置一条指向盘 1 的策略；刷新后盘 1 消失 → 磁盘缺失
    let mut settings = h.settings.current();
    settings.schedules.push(
        DiskScheduleLocal {
            id: "gone-soon",
            serial: "SN1",
            hour: 4,
            minute: 44,
            days: DayOfWeekMask::MONDAY,
            target: ScheduleTargetState::Sleep,
        }
        .into(),
    );
    h.settings.save(&settings).unwrap();
    h.controller.apply_to_ui();
    assert_eq!(
        h.window.get_schedule_rows().iter().next().unwrap().warning.as_str(),
        ""
    );
    assert_eq!(h.window.get_disk_cards().row_count(), 3);

    h.ops
        .set_disks(vec![descriptor(0, "ST1000DM010")], vec![volume(0, "D", "Data")]);
    click(&h.window, "刷新磁盘列表");
    assert_eq!(h.spawner.pending(), 1, "刷新在后台线程执行");
    assert!(h.window.get_refreshing());
    h.drain();

    assert_eq!(h.window.get_disk_cards().row_count(), 1);
    let rows: Vec<_> = h.window.get_schedule_rows().iter().collect();
    assert_eq!(rows[0].warning.as_str(), "磁盘缺失");
    let tray_items: Vec<_> = h.tray.get_disk_items().iter().collect();
    assert_eq!(tray_items.len(), 1);
    assert_eq!(tray_items[0].text.as_str(), "ST1000DM010：休眠");
    assert!(!h.window.get_refreshing());
    assert!(!h.controller.is_global_busy());
}

#[test]
fn tray_placeholder_disk_items_and_quit_wakes_recorded_disks() {
    // 无盘：占位项
    let h = harness_with(vec![], vec![]);
    let items: Vec<_> = h.tray.get_disk_items().iter().collect();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].text.as_str(), "无受管磁盘");
    assert!(!items[0].enabled);
    assert_eq!(h.tray.get_icon_variant(), view_model::TRAY_ICON_NORMAL);

    // 有盘：受限项置灰；点击托盘盘项等效卡片动作；退出前唤醒在案盘
    let h2 = harness();
    let items: Vec<_> = h2.tray.get_disk_items().iter().collect();
    assert_eq!(items.len(), 3);
    assert_eq!(items[2].text.as_str(), "磁盘 #9（受限）");
    assert!(!items[2].enabled);

    h2.tray.invoke_disk_item_activated(0);
    h2.drain();
    assert_eq!(h2.controller.disk_state("SN0"), DiskState::Sleeping);
    assert_eq!(h2.tray.get_icon_variant(), view_model::TRAY_ICON_SLEEPING);

    // 托盘“退出”（DESIGN §4.3 唯一退出路径）：唤醒完成后 quit（评审 S4：异步执行）
    h2.ops.calls.lock().unwrap().clear();
    h2.tray.invoke_quit_requested();
    assert!(
        wait_until(|| h2.main.quit_requested.load(Ordering::Relaxed), Duration::from_secs(5)),
        "退出前应先完成 wake_all_for_exit 再 quit"
    );
    let calls = h2.ops.calls();
    assert!(
        calls.iter().any(|call| call.starts_with("unlock:")),
        "退出前应唤醒在案盘：{calls:?}"
    );
    assert!(h2.state.entries().is_empty(), "唤醒后清空状态文件");
}

#[test]
fn exit_wakes_recorded_disks_to_completion_before_quitting() {
    // 评审 S4 / DESIGN §2.7：托盘“退出”必须把在案盘全部唤醒**完成后**再退出，
    // 不设超时放弃（单设备操作本身有界：锁卷 3s 重试 / diskpart 30s）。
    let h = harness();
    h.state.seed("SN0", DiskState::Offline);
    *h.ops.clear_offline_delay.lock().unwrap() = Some(Duration::from_millis(400));

    h.controller.request_exit();
    assert!(
        !h.main.quit_requested.load(Ordering::Relaxed),
        "唤醒未完成前不得退出事件循环"
    );

    assert!(
        wait_until(|| h.main.quit_requested.load(Ordering::Relaxed), Duration::from_secs(5)),
        "wake_all_for_exit 跑完后必须 quit"
    );
    assert!(h.state.entries().is_empty(), "退出唤醒后清空状态文件");
    let calls = h.ops.calls();
    assert!(calls.iter().any(|call| call.starts_with("clear-offline:0")));
    assert!(calls.iter().any(|call| call.starts_with("unlock:")));
}

#[test]
fn startup_sequence_recovers_offline_reconciles_autostart_and_starts_scheduler() {
    // 启动序列（ADR 顺序）：恢复在案离线盘（清属性）、自启开关校准（重注册）、初始枚举。
    let settings = AppSettings {
        auto_start_enabled: true,
        ..AppSettings::default()
    };
    let h = Harness::build(settings);
    h.ops.set_disks(vec![descriptor(0, "ST1000DM010")], vec![]);
    h.state.seed("SN0", DiskState::Offline);
    h.controller.start_up();

    assert!(h.ops.calls().contains(&"clear-offline:0".to_string()));
    assert!(h.state.entries().is_empty(), "恢复成功后移除记录");
    assert_eq!(h.registrar.calls(), vec!["register:C:\\Apps\\SleepyHDD.exe".to_string()]);
    assert!(h.window.get_auto_start(), "开关状态与持久化一致");
    assert_eq!(h.window.get_disk_cards().row_count(), 1, "启动即完成初始枚举");
    // 空策略：调度器安排被取消而非空转
    assert!(h.timer.cancelled.load(Ordering::Relaxed) >= 1);
}

#[test]
fn real_thread_spawner_runs_work_off_main_thread() {
    // `ThreadSpawner` 冒烟：任务确实执行（真机路径），不影响测试主线程断言。
    let ran = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ran);
    let (sender, receiver) = std::sync::mpsc::channel();
    ThreadSpawner.spawn(Box::new(move || {
        flag.store(true, Ordering::SeqCst);
        let _ = sender.send(());
    }));
    receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("threaded spawn must run");
    assert!(ran.load(Ordering::SeqCst));
}

// ---------------------------------------------------------------------------
// 纯绑定表与 UI 结构一致性（按钮状态表 / 校验真源）
// ---------------------------------------------------------------------------

#[test]
fn card_button_state_table_matches_design() {
    // DESIGN §4.1：在线→默认动作，休眠/离线→唤醒，受限→无按钮。
    let normal = managed_disk(0, "A", "S0", false);
    let restricted = managed_disk(1, "B", "S1", true);
    let cases = [
        (DiskState::Online, DefaultAction::Sleep, "休眠"),
        (DiskState::Online, DefaultAction::Offline, "离线"),
        (DiskState::Sleeping, DefaultAction::Sleep, "唤醒"),
        (DiskState::Offline, DefaultAction::Offline, "唤醒"),
    ];
    for (state, default, want) in cases {
        let (label, has) = view_model::card_action(&normal, state, default);
        assert_eq!(
            (label.as_str(), has),
            (want, true),
            "state {state:?} action {default:?}"
        );
    }
    let (label, has) = view_model::card_action(&restricted, DiskState::Online, DefaultAction::Sleep);
    assert_eq!((label.as_str(), has), ("", false));
}

#[test]
fn dialog_validation_pure_function_agrees_with_ui_property() {
    // 纯函数与弹窗绑定共用同一真源。
    assert!(!dialog::can_save(false, &dialog::default_days_checked()));
    assert!(dialog::can_save(true, &dialog::default_days_checked()));
    assert!(!dialog::can_save(true, &[false; 7]));
    let h = harness();
    h.window.set_show_settings(true);
    click(&h.window, "新增策略");
    assert_eq!(
        h.window.get_dialog_can_save(),
        dialog::can_save(true, &dialog::default_days_checked())
    );
}
