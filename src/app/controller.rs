//! 应用组装层：状态机/调度器/生命周期/开机自启/通知 与 Slint 界面的绑定。
//!
//! 线程模型（DESIGN.md §3 / ADR-0007）：
//! - 磁盘操作一律派发到后台 `std::thread`（`TaskSpawner` 缝隙，测试可注入同步执行器）；
//! - UI 更新只在主线程进行（`MainThread::post` → `slint::invoke_from_event_loop`）；
//! - 每盘忙态 + 全局忙态标记与 `DiskStateMachine` 的“按盘串行、跨盘并行”一致，
//!   由 UI 侧先行拦截重复提交。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slint::{ComponentHandle, Model, SharedString, Weak};

use crate::core::{
    AutoStartRegistrar, AutoStartService, Clock, DefaultAction, DiskActionMapping,
    DiskDeviceOps, DiskInventory, DiskLifecycle, DiskOperationOutcome, DiskOperationResult,
    DiskScheduler, DiskState, DiskStateMachine, ManagedDisk, NotificationMessage,
    NotificationMessages, NotificationSeverity, ScheduleTimer, SettingsStore, StdScheduleTimer,
    StateStore, SystemClock,
};
use crate::ui::{AppTray, MainWindow};

use super::{dialog, view_model};

// ---------------------------------------------------------------------------
// 外部效应缝隙（真机实现见 `mod.rs`，测试注入替身）
// ---------------------------------------------------------------------------

/// 后台任务派发缝隙。
pub trait TaskSpawner: Send + Sync {
    fn spawn(&self, task: Box<dyn FnOnce() + Send>);
}

/// 真机实现：`std::thread`；创建失败时就地执行，避免忙态悬挂。
pub struct ThreadSpawner;

impl TaskSpawner for ThreadSpawner {
    fn spawn(&self, task: Box<dyn FnOnce() + Send>) {
        let holder = Arc::new(Mutex::new(Some(task)));
        let spawned = {
            let holder = Arc::clone(&holder);
            std::thread::Builder::new()
                .name("sleepy-hdd-worker".to_string())
                .spawn(move || {
                    if let Some(task) = holder.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        task();
                    }
                })
        };
        if spawned.is_err()
            && let Some(task) = holder.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            task();
        }
    }
}

/// 主线程调度缝隙。
pub trait MainThread: Send + Sync {
    /// 把闭包投递到 Slint 事件循环（主线程）执行。
    fn post(&self, task: Box<dyn FnOnce() + Send>);
    /// 退出事件循环。
    fn quit(&self);
}

/// 真机实现：Slint 事件循环。
pub struct EventLoopMainThread;

impl MainThread for EventLoopMainThread {
    fn post(&self, task: Box<dyn FnOnce() + Send>) {
        let _ = slint::invoke_from_event_loop(task);
    }

    fn quit(&self) {
        let _ = slint::quit_event_loop();
    }
}

/// 通知投递缝隙（真机为 `ToastNotifier`，测试记录消息）。
pub trait Notifier: Send + Sync {
    fn notify(&self, message: &NotificationMessage);
}

/// 托盘图标资源缝隙（真机解码内嵌 PNG，测试返回空图避免创建原生托盘）。
pub trait TrayIcons: Send + Sync {
    fn normal(&self) -> slint::Image;
    fn sleeping(&self) -> slint::Image;
}

// ---------------------------------------------------------------------------
// 组件弱引用槽：控制器与单实例激活回调共用
// ---------------------------------------------------------------------------

/// 主窗口/托盘弱引用槽。`slint::Weak` 为 `Send`，升级仅在主线程有效。
#[derive(Default)]
pub struct UiSlot {
    window: Mutex<Option<Weak<MainWindow>>>,
    tray: Mutex<Option<Weak<AppTray>>>,
}

impl UiSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set(&self, window: Weak<MainWindow>, tray: Weak<AppTray>) {
        *self.window.lock().unwrap_or_else(|e| e.into_inner()) = Some(window);
        *self.tray.lock().unwrap_or_else(|e| e.into_inner()) = Some(tray);
    }

    pub fn window(&self) -> Option<MainWindow> {
        self.window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(Weak::upgrade)
    }

    pub fn tray(&self) -> Option<AppTray> {
        self.tray
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(Weak::upgrade)
    }

    /// 跨线程唤醒主窗口：显示并置前（单实例管道回调 / 托盘点击共用）。
    pub fn activate_main_window(&self) {
        let Some(weak) = self
            .window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        else {
            return;
        };
        let _ = weak.upgrade_in_event_loop(|window| {
            let _ = window.show();
            // Slint 1.19 公共 API 无 OS 级“置前”；show + 激活事件已覆盖隐藏后唤回场景。
            window
                .window()
                .dispatch_event(slint::platform::WindowEvent::WindowActiveChanged(true));
        });
    }
}

// ---------------------------------------------------------------------------
// 控制器
// ---------------------------------------------------------------------------

/// 组装依赖：全部经 trait 对象注入，`mod.rs`（真机）与测试（fake）共用同一装配。
pub struct AppDependencies {
    pub settings: Arc<dyn SettingsStore>,
    pub state: Arc<dyn StateStore>,
    pub ops: Arc<dyn DiskDeviceOps>,
    pub registrar: Arc<dyn AutoStartRegistrar>,
    pub notifier: Arc<dyn Notifier>,
    pub clock: Arc<dyn Clock>,
    pub timer: Arc<dyn ScheduleTimer>,
    pub spawner: Arc<dyn TaskSpawner>,
    pub main: Arc<dyn MainThread>,
    pub icons: Arc<dyn TrayIcons>,
    pub slot: Arc<UiSlot>,
    pub exe_path: String,
    pub app_version: String,
    /// 退出前 `wake_all_for_exit` 的最长等待；超时放弃等待、照常退出（绝不卡死退出）。
    pub exit_timeout: Duration,
}

/// 界面绑定的运行期状态。
#[derive(Default)]
struct RuntimeState {
    snapshot: Vec<ManagedDisk>,
    default_action: DefaultAction,
    auto_start: bool,
    global_busy: bool,
    refreshing: bool,
    busy_disks: HashSet<u32>,
    errors: HashMap<u32, String>,
}

/// `apply_to_ui` 用的无锁状态副本。
struct StateSnapshot {
    snapshot: Vec<ManagedDisk>,
    default_action: DefaultAction,
    auto_start: bool,
    global_busy: bool,
    refreshing: bool,
    busy_disks: HashSet<u32>,
    errors: HashMap<u32, String>,
}

type Machine = DiskStateMachine<Arc<dyn DiskDeviceOps>, Arc<dyn StateStore>>;
type Scheduler = DiskScheduler<Arc<dyn DiskDeviceOps>, Arc<dyn StateStore>>;

/// 应用控制器：core 服务 + UI 装配与回调分发。以 `Arc` 持有（后台任务与回调共享）。
pub struct AppController {
    settings: Arc<dyn SettingsStore>,
    inventory: DiskInventory<Arc<dyn DiskDeviceOps>>,
    machine: Arc<Machine>,
    lifecycle: Arc<DiskLifecycle<Arc<dyn DiskDeviceOps>, Arc<dyn StateStore>>>,
    autostart: Arc<AutoStartService<Arc<dyn SettingsStore>, Arc<dyn AutoStartRegistrar>>>,
    scheduler: Arc<Scheduler>,
    notifier: Arc<dyn Notifier>,
    spawner: Arc<dyn TaskSpawner>,
    main: Arc<dyn MainThread>,
    icons: Arc<dyn TrayIcons>,
    slot: Arc<UiSlot>,
    app_version: String,
    exit_timeout_ms: AtomicU64,
    icons_pushed: AtomicBool,
    state: Mutex<RuntimeState>,
}

impl AppController {
    /// 构建控制器（不执行任何启动副作用；启动序列见 `start_up`）。
    pub fn new(deps: AppDependencies) -> Arc<Self> {
        let machine = Arc::new(Machine::with_shared_settings(
            Arc::clone(&deps.ops),
            Arc::clone(&deps.state),
            Arc::clone(&deps.settings),
        ));
        let scheduler = Arc::new(Scheduler::new(
            DiskInventory::new(Arc::clone(&deps.ops)),
            Arc::clone(&machine),
            Arc::clone(&deps.settings),
            Arc::clone(&deps.clock),
            Arc::clone(&deps.timer),
        ));
        let controller = Arc::new(Self {
            settings: Arc::clone(&deps.settings),
            inventory: DiskInventory::new(Arc::clone(&deps.ops)),
            machine,
            lifecycle: Arc::new(DiskLifecycle::new(
                Arc::clone(&deps.ops),
                Arc::clone(&deps.state),
            )),
            autostart: Arc::new(AutoStartService::new(
                Arc::clone(&deps.settings),
                Arc::clone(&deps.registrar),
                deps.exe_path,
            )),
            scheduler,
            notifier: deps.notifier,
            spawner: deps.spawner,
            main: deps.main,
            icons: deps.icons,
            slot: deps.slot,
            app_version: deps.app_version,
            exit_timeout_ms: AtomicU64::new(deps.exit_timeout.as_millis() as u64),
            icons_pushed: AtomicBool::new(false),
            state: Mutex::new(RuntimeState::default()),
        });
        controller.setup_listeners();
        controller
    }

    /// 状态机/调度器事件 → UI 刷新与托盘通知（可能在后台线程触发，统一编组回主线程）。
    fn setup_listeners(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        self.machine
            .on_state_changed(move |_disk_number, _state| {
                if let Some(controller) = weak.upgrade() {
                    controller.request_apply();
                }
            });
        let notifier = Arc::clone(&self.notifier);
        self.scheduler
            .on_notify(move |message| notifier.notify(&message));
    }

    fn state(&self) -> std::sync::MutexGuard<'_, RuntimeState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    // -- 启动序列（DESIGN.md §2.7 / ADR-0005/0008，顺序固定） -----------------

    /// 读设置 → 启动恢复 → 开机自启校准 → 初始枚举 → 刷新 UI → 启动调度器。
    /// 必须在主线程、`connect` 之后调用。
    pub fn start_up(&self) {
        let settings = self.settings.load();
        self.lifecycle.recover_on_startup();
        let auto_start = self.autostart.reconcile_on_startup();
        let disks = self.inventory.enumerate_managed_disks();
        {
            let mut state = self.state();
            state.default_action = settings.default_action;
            state.auto_start = auto_start;
            state.snapshot = disks;
        }
        self.apply_to_ui();
        self.scheduler.start();
    }

    // -- 连接 UI ------------------------------------------------------------

    /// 保存组件弱引用并注册全部回调（以 `Arc<Self>` 供后台任务共享）。
    pub fn connect(self: &Arc<Self>, window: &MainWindow, tray: &AppTray) {
        self.slot.set(window.as_weak(), tray.as_weak());

        let controller = Arc::clone(self);
        window.on_sleep_all_requested(move || controller.request_all_action());

        let controller = Arc::clone(self);
        window.on_wake_all_requested(move || controller.request_wake_all());

        let controller = Arc::clone(self);
        window.on_disk_action_requested(move |disk_number| {
            controller.request_disk_action(u32::try_from(disk_number).unwrap_or(u32::MAX));
        });

        let controller = Arc::clone(self);
        window.on_refresh_requested(move || controller.request_refresh());

        let controller = Arc::clone(self);
        window.on_default_action_selected(move |index| controller.set_default_action(index));

        let controller = Arc::clone(self);
        window.on_auto_start_toggled(move |enabled| controller.set_auto_start(enabled));

        let controller = Arc::clone(self);
        window.on_add_schedule_requested(move || controller.open_add_dialog());

        let controller = Arc::clone(self);
        window.on_dialog_input_changed(move || controller.revalidate_dialog());

        let controller = Arc::clone(self);
        window.on_save_schedule_requested(move |serial, hour, minute, target| {
            controller.save_schedule(&serial, hour, minute, target);
        });

        let controller = Arc::clone(self);
        window.on_cancel_dialog_requested(move || controller.close_dialog());

        let controller = Arc::clone(self);
        window.on_delete_schedule_requested(move |id| controller.delete_schedule(&id));

        let controller = Arc::clone(self);
        tray.on_show_window(move || controller.slot.activate_main_window());

        let controller = Arc::clone(self);
        tray.on_disk_item_activated(move |disk_number| {
            controller.request_disk_action(u32::try_from(disk_number).unwrap_or(u32::MAX));
        });

        let controller = Arc::clone(self);
        tray.on_all_action(move || controller.request_all_action());

        let controller = Arc::clone(self);
        tray.on_wake_all(move || controller.request_wake_all());

        let controller = Arc::clone(self);
        tray.on_quit_requested(move || controller.request_exit());
    }

    // -- 只读访问（测试/诊断） ------------------------------------------------

    pub fn snapshot(&self) -> Vec<ManagedDisk> {
        self.state().snapshot.clone()
    }

    pub fn current_default_action(&self) -> DefaultAction {
        self.state().default_action
    }

    pub fn is_global_busy(&self) -> bool {
        let state = self.state();
        state.global_busy || state.refreshing
    }

    pub fn is_disk_busy(&self, disk_number: u32) -> bool {
        self.state().busy_disks.contains(&disk_number)
    }

    pub fn disk_state(&self, serial: &str) -> DiskState {
        self.machine.state_of(serial)
    }

    /// 调整退出前唤醒等待上限（测试用于快速验证超时守卫）。
    pub fn set_exit_timeout(&self, timeout: Duration) {
        self.exit_timeout_ms
            .store(timeout.as_millis() as u64, Ordering::Relaxed);
    }

    fn exit_timeout(&self) -> Duration {
        Duration::from_millis(self.exit_timeout_ms.load(Ordering::Relaxed))
    }

    // -- 操作分发 -------------------------------------------------------------

    /// 单盘切换（在线↔默认动作 / 休眠|离线→唤醒）。受限盘与忙态直接忽略。
    pub fn request_disk_action(self: &Arc<Self>, disk_number: u32) {
        let disk = {
            let mut state = self.state();
            if state.global_busy || state.refreshing || state.busy_disks.contains(&disk_number) {
                return;
            }
            let Some(disk) = state
                .snapshot
                .iter()
                .find(|disk| disk.disk_number == disk_number && !disk.is_restricted())
                .cloned()
            else {
                return;
            };
            state.busy_disks.insert(disk_number);
            disk
        };
        self.request_apply();

        let controller = Arc::clone(self);
        self.spawner.spawn(Box::new(move || {
            let action = controller.current_default_action();
            let result = controller.machine.toggle(&disk, action);
            controller.finish_disk_operation(&disk, &result);
            controller.request_apply();
        }));
    }

    /// 全局“全部休眠/全部离线”（跟随默认动作）。
    pub fn request_all_action(self: &Arc<Self>) {
        let (snapshot, action) = self.begin_global_operation();
        let Some(snapshot) = snapshot else { return };

        let controller = Arc::clone(self);
        self.spawner.spawn(Box::new(move || {
            let machine = Arc::clone(&controller.machine);
            let outcomes = DiskActionMapping::run_all_default_action(action, &machine, &snapshot);
            controller.finish_global_operation(&snapshot, &outcomes);
            controller.request_apply();
        }));
    }

    /// 全局“全部唤醒”。
    pub fn request_wake_all(self: &Arc<Self>) {
        let (snapshot, _action) = self.begin_global_operation();
        let Some(snapshot) = snapshot else { return };

        let controller = Arc::clone(self);
        self.spawner.spawn(Box::new(move || {
            let machine = Arc::clone(&controller.machine);
            let outcomes = machine.wake_all(&snapshot);
            controller.finish_global_operation(&snapshot, &outcomes);
            controller.request_apply();
        }));
    }

    /// 置忙态并返回本轮操作的磁盘快照；已在全局忙/刷新中返回 `None`。
    fn begin_global_operation(self: &Arc<Self>) -> (Option<Vec<ManagedDisk>>, DefaultAction) {
        let mut state = self.state();
        if state.global_busy || state.refreshing {
            return (None, state.default_action);
        }
        state.global_busy = true;
        let busy: Vec<u32> = state
            .snapshot
            .iter()
            .filter(|disk| !disk.is_restricted())
            .map(|disk| disk.disk_number)
            .collect();
        state.busy_disks.extend(busy);
        let snapshot = state.snapshot.clone();
        let action = state.default_action;
        drop(state);
        self.request_apply();
        (Some(snapshot), action)
    }

    fn finish_global_operation(&self, snapshot: &[ManagedDisk], outcomes: &[DiskOperationOutcome]) {
        for outcome in outcomes {
            if let Some(disk) = snapshot
                .iter()
                .find(|disk| disk.disk_number == outcome.disk_number)
            {
                self.finish_disk_operation(disk, &outcome.result);
            }
        }
        let mut state = self.state();
        state.global_busy = false;
        state.busy_disks.clear();
    }

    /// 单盘操作收尾：成功清除错误行，失败写入红字并推送 Toast。
    fn finish_disk_operation(&self, disk: &ManagedDisk, result: &DiskOperationResult) {
        {
            let mut state = self.state();
            state.busy_disks.remove(&disk.disk_number);
            if result.success {
                state.errors.remove(&disk.disk_number);
            } else {
                state
                    .errors
                    .insert(disk.disk_number, view_model::format_error_line(result));
            }
        }
        if !result.success {
            self.notifier.notify(&NotificationMessages::operation_failed(
                &view_model::disk_title(disk),
                result,
            ));
        }
    }

    /// 手动刷新磁盘列表（ADR-0008 唯一运行期更新入口）：后台重扫，
    /// 完成后同步卡片、策略标注与托盘菜单。
    pub fn request_refresh(self: &Arc<Self>) {
        {
            let mut state = self.state();
            if state.refreshing {
                return;
            }
            state.refreshing = true;
            state.global_busy = true;
        }
        self.request_apply();

        let controller = Arc::clone(self);
        self.spawner.spawn(Box::new(move || {
            let disks = controller.inventory.enumerate_managed_disks();
            {
                let mut state = controller.state();
                state.snapshot = disks;
                state.refreshing = false;
                state.global_busy = false;
                state.errors.clear();
            }
            controller.request_apply();
        }));
    }

    // -- 设置变更 -------------------------------------------------------------

    /// 默认动作变更：立即读-改-写持久化，并刷新卡片/顶栏/托盘文案。
    pub fn set_default_action(&self, index: i32) {
        let action = dialog::default_action_from_index(index);
        {
            let mut state = self.state();
            if state.default_action == action {
                return;
            }
            state.default_action = action;
        }
        let mut settings = self.settings.load();
        settings.default_action = action;
        let _ = self.settings.save(&settings);
        self.apply_to_ui();
    }

    /// 开机自启开关：注册/注销成功后才落盘；失败回滚开关并通知。
    pub fn set_auto_start(&self, enabled: bool) {
        let ok = self.autostart.set_enabled(enabled);
        let persisted = self.autostart.is_enabled();
        self.state().auto_start = persisted;
        self.apply_to_ui();
        if !ok {
            let action = if enabled { "注册" } else { "注销" };
            self.notifier.notify(&NotificationMessage {
                title: "开机自动启动设置失败".to_string(),
                body: format!("任务计划程序{action}失败，开关已恢复。"),
                severity: NotificationSeverity::Warning,
            });
        }
    }

    // -- 新增策略弹窗 -----------------------------------------------------------

    /// 打开弹窗：仅列非受限盘（`"{Model} · {SerialNumber}"`），默认 23:30 / 全选 / 休眠。
    pub fn open_add_dialog(&self) {
        let Some(window) = self.slot.window() else { return };
        let options: Vec<(SharedString, SharedString)> = {
            let state = self.state();
            state
                .snapshot
                .iter()
                .filter(|disk| !disk.is_restricted())
                .map(|disk| {
                    (
                        format!("{} · {}", view_model::disk_title(disk), disk.serial_number).into(),
                        disk.serial_number.clone().into(),
                    )
                })
                .collect()
        };
        let (labels, serials): (Vec<SharedString>, Vec<SharedString>) =
            options.into_iter().unzip();
        let days = dialog::default_days_checked();

        window.set_dialog_disk_options(view_model::into_model(labels));
        window.set_dialog_disk_serials(view_model::into_model(serials));
        window.set_dialog_hour(dialog::DEFAULT_HOUR);
        window.set_dialog_minute(dialog::DEFAULT_MINUTE);
        window.set_dialog_target(0);
        window.set_dialog_days(view_model::into_model(days.clone()));
        window.set_dialog_disk_index(0);
        let has_disk = window.get_dialog_disk_options().row_count() > 0;
        window.set_dialog_can_save(dialog::can_save(has_disk, &days));
        window.set_show_dialog(true);
    }

    /// 弹窗输入变化 → 重算“保存”可用性（与保存路径共用同一纯函数）。
    pub fn revalidate_dialog(&self) {
        let Some(window) = self.slot.window() else { return };
        let serial = window.get_dialog_serial();
        let days: Vec<bool> = window.get_dialog_days().iter().collect();
        window.set_dialog_can_save(dialog::can_save(!serial.is_empty(), &days));
    }

    pub fn close_dialog(&self) {
        if let Some(window) = self.slot.window() {
            window.set_show_dialog(false);
        }
    }

    /// 保存草稿：校验 → 读-改-写 `settings.json` → `scheduler.reload()` → 刷新列表。
    pub fn save_schedule(&self, serial: &str, hour: i32, minute: i32, target_index: i32) {
        let days: Vec<bool> = match self.slot.window() {
            Some(window) => window.get_dialog_days().iter().collect(),
            None => return,
        };
        let Some(schedule) = dialog::build_schedule(serial, hour, minute, &days, target_index)
        else {
            return;
        };
        let mut settings = self.settings.load();
        dialog::insert_schedule(&mut settings, schedule);
        if self.settings.save(&settings).is_ok() {
            self.scheduler.reload();
        }
        self.close_dialog();
        self.apply_to_ui();
    }

    /// 删除策略：读-改-写 + `scheduler.reload()`。
    pub fn delete_schedule(&self, id: &str) {
        let mut settings = self.settings.load();
        if !dialog::remove_schedule(&mut settings, id) {
            return;
        }
        let _ = self.settings.save(&settings);
        self.scheduler.reload();
        self.apply_to_ui();
    }

    // -- 退出 -----------------------------------------------------------------

    /// 托盘“退出”：先 `wake_all_for_exit`（带超时守卫，绝不阻塞退出），再退事件循环。
    pub fn request_exit(&self) {
        let disks = self.snapshot();
        let lifecycle = Arc::clone(&self.lifecycle);
        let (sender, receiver) = mpsc::channel();
        if std::thread::Builder::new()
            .name("sleepy-hdd-exit-wake".to_string())
            .spawn(move || {
                lifecycle.wake_all_for_exit(&disks);
                let _ = sender.send(());
            })
            .is_ok()
        {
            let _ = receiver.recv_timeout(self.exit_timeout());
        }
        self.main.quit();
    }

    // -- UI 装配 --------------------------------------------------------------

    fn request_apply(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        self.main.post(Box::new(move || {
            if let Some(controller) = weak.upgrade() {
                controller.apply_to_ui();
            }
        }));
    }

    /// 主线程：把运行期状态 + 状态机视图 + 持久化设置全量刷入窗口与托盘。
    pub fn apply_to_ui(&self) {
        let state = {
            let state = self.state();
            // 先取副本，绝不在持锁状态下写 Slint 属性（属性变更会同步回调控制器）。
            StateSnapshot {
                snapshot: state.snapshot.clone(),
                default_action: state.default_action,
                auto_start: state.auto_start,
                global_busy: state.global_busy || state.refreshing,
                refreshing: state.refreshing,
                busy_disks: state.busy_disks.clone(),
                errors: state.errors.clone(),
            }
        };
        let states: HashMap<String, DiskState> = state
            .snapshot
            .iter()
            .map(|disk| {
                (
                    disk.serial_number.clone(),
                    self.machine.state_of(&disk.serial_number),
                )
            })
            .collect();

        if let Some(window) = self.slot.window() {
            let cards = view_model::build_disk_cards(
                &state.snapshot,
                &states,
                state.default_action,
                &state.busy_disks,
                &state.errors,
            );
            window.set_disk_cards(view_model::into_model(cards));
            window.set_all_action_label(
                DefaultAction::all_action_label(state.default_action).into(),
            );
            window.set_global_busy(state.global_busy);
            window.set_refreshing(state.refreshing);
            window.set_default_action_index(dialog::default_action_to_index(state.default_action));
            window.set_auto_start(state.auto_start);
            let schedules = self.settings.load().schedules;
            let rows = view_model::build_schedule_rows(&schedules, &state.snapshot);
            window.set_schedule_rows(view_model::into_model(rows));
            window.set_about_text(format!("Sleepy HDD · v{}", self.app_version).into());
        }

        if let Some(tray) = self.slot.tray() {
            let entries = view_model::build_tray_entries(&state.snapshot, &states);
            let items = view_model::tray_disk_items(&entries, state.default_action);
            tray.set_disk_items(view_model::into_model(items));
            tray.set_all_action_label(
                DefaultAction::all_action_label(state.default_action).into(),
            );
            tray.set_icon_variant(view_model::icon_variant_code(&entries));
            // 源图只需推送一次：`icon` 绑定按变体切换，重复 set 会反复触发原生托盘重建。
            if !self.icons_pushed.swap(true, Ordering::Relaxed) {
                tray.set_normal_icon(self.icons.normal());
                tray.set_sleeping_icon(self.icons.sleeping());
            }
        }
    }
}

/// 默认真机组件：标准库线程一次性定时器。
pub fn default_timer() -> Arc<dyn ScheduleTimer> {
    Arc::new(StdScheduleTimer::new())
}

/// 默认真机时钟：本地时间 = UNIX 秒 + **每次 now() 重新查询**的本地 UTC 偏移
/// （偏移 provider 由 app 入口注入 Win32 时区查询，评审 S2：夏令时/改时区即时生效）。
pub fn default_clock(
    offset_provider: impl Fn() -> i64 + Send + Sync + 'static,
) -> Arc<dyn Clock> {
    Arc::new(SystemClock::with_offset_provider(offset_provider))
}
