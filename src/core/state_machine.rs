use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::core::devices::DiskDeviceOps;
use crate::core::inventory::ManagedDisk;
use crate::core::store::{DefaultAction, ScheduleTargetState, SettingsStore, StateStore};

/// 可操作磁盘的软件视角状态（GLOSSARY.md；受限为展示态，不在此枚举内）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize)]
pub enum DiskState {
    /// 磁盘旋转、卷可正常访问。
    #[default]
    Online,
    /// 全部卷锁定并卸载，磁盘已停转；盘符可见但访问被拒（保护模式）。
    Sleeping,
    /// 在休眠基础上再置离线属性，卷从系统完全消失。
    Offline,
}

impl DiskState {
    /// 单盘切换按钮文案：在线 → 默认动作（休眠/离线），休眠/离线 → 唤醒。
    pub const fn toggle_label(self, default_action: DefaultAction) -> &'static str {
        DiskActionMapping::toggle_label(self, default_action)
    }
}

/// `DefaultAction` / `ScheduleTargetState` / `DiskState` 的统一映射（唯一真源）：
/// 展示文案（休眠/离线/唤醒/全部休眠/全部离线，GLOSSARY.md）与状态机操作。
pub struct DiskActionMapping;

impl DiskActionMapping {
    /// 单盘动作文案：休眠/离线。
    pub const fn action_label(action: DefaultAction) -> &'static str {
        match action {
            DefaultAction::Sleep => "休眠",
            DefaultAction::Offline => "离线",
        }
    }

    /// 全局动作按钮文案：全部休眠/全部离线。
    pub const fn all_action_label(action: DefaultAction) -> &'static str {
        match action {
            DefaultAction::Sleep => "全部休眠",
            DefaultAction::Offline => "全部离线",
        }
    }

    /// 定时目标转入文案：休眠/离线。
    pub const fn target_label(target: ScheduleTargetState) -> &'static str {
        match target {
            ScheduleTargetState::Sleep => "休眠",
            ScheduleTargetState::Offline => "离线",
        }
    }

    /// 单盘切换按钮文案：在线 → 默认动作（休眠/离线），休眠/离线 → 唤醒。
    pub const fn toggle_label(state: DiskState, default_action: DefaultAction) -> &'static str {
        match state {
            DiskState::Online => Self::action_label(default_action),
            DiskState::Sleeping | DiskState::Offline => "唤醒",
        }
    }

    /// 在状态机上执行默认动作对应的单盘迁移。
    pub fn run_default_action<D: DiskDeviceOps, S: StateStore>(
        action: DefaultAction,
        machine: &DiskStateMachine<D, S>,
        disk: &ManagedDisk,
    ) -> DiskOperationResult {
        match action {
            DefaultAction::Sleep => machine.sleep(disk),
            DefaultAction::Offline => machine.offline(disk),
        }
    }

    /// 在状态机上执行默认动作对应的全局迁移。
    pub fn run_all_default_action<D: DiskDeviceOps, S: StateStore>(
        action: DefaultAction,
        machine: &DiskStateMachine<D, S>,
        disks: &[ManagedDisk],
    ) -> Vec<DiskOperationOutcome> {
        match action {
            DefaultAction::Sleep => machine.sleep_all(disks),
            DefaultAction::Offline => machine.offline_all(disks),
        }
    }

    /// 在状态机上执行定时目标对应的单盘迁移。
    pub fn run_target<D: DiskDeviceOps, S: StateStore>(
        target: ScheduleTargetState,
        machine: &DiskStateMachine<D, S>,
        disk: &ManagedDisk,
    ) -> DiskOperationResult {
        match target {
            ScheduleTargetState::Sleep => machine.sleep(disk),
            ScheduleTargetState::Offline => machine.offline(disk),
        }
    }

    /// 在状态机上执行单盘切换：在线 → 默认动作，休眠/离线 → 唤醒。
    pub fn run_toggle<D: DiskDeviceOps, S: StateStore>(
        state: DiskState,
        machine: &DiskStateMachine<D, S>,
        disk: &ManagedDisk,
        default_action: DefaultAction,
    ) -> DiskOperationResult {
        match state {
            DiskState::Online => Self::run_default_action(default_action, machine, disk),
            DiskState::Sleeping | DiskState::Offline => machine.wake(disk),
        }
    }
}

impl DefaultAction {
    /// 单盘动作文案：休眠/离线。
    pub const fn action_label(self) -> &'static str {
        DiskActionMapping::action_label(self)
    }

    /// 全局动作按钮文案：全部休眠/全部离线。
    pub const fn all_action_label(self) -> &'static str {
        DiskActionMapping::all_action_label(self)
    }
}

impl ScheduleTargetState {
    /// 定时目标转入文案：休眠/离线。
    pub const fn target_label(self) -> &'static str {
        DiskActionMapping::target_label(self)
    }
}

/// 一次状态转换的结果：失败时携带原因与（锁定失败场景下）占用卷的进程名列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskOperationResult {
    /// 转换是否成功。
    pub success: bool,
    /// 失败原因；成功时为 `None`。
    pub message: Option<String>,
    /// 阻止卷锁定的占用进程名；仅在锁定失败时有值。
    pub occupying_processes: Vec<String>,
}

impl DiskOperationResult {
    pub fn success() -> Self {
        Self {
            success: true,
            message: None,
            occupying_processes: Vec::new(),
        }
    }

    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            success: false,
            message: Some(message.into()),
            occupying_processes: Vec::new(),
        }
    }

    pub fn failure_with_occupants(
        message: impl Into<String>,
        occupying_processes: Vec<String>,
    ) -> Self {
        Self {
            success: false,
            message: Some(message.into()),
            occupying_processes,
        }
    }
}

/// 全局操作对单块磁盘的结果：盘号 + 转换结果，供 UI 把失败反馈路由回对应卡片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskOperationOutcome {
    /// 物理盘编号。
    pub disk_number: u32,
    /// 该盘的转换结果。
    pub result: DiskOperationResult,
}

type StateChangeListener = Arc<dyn Fn(u32, DiskState) + Send + Sync>;

/// 转休眠/转离线/唤醒编排（保护模式）：
/// - 状态按 `SerialNumber`（精确区分大小写）键控；
/// - 并发锁按 `DiskNumber` 键控（同盘严格串行、跨盘并行执行）；
/// - 全部设备/存储依赖通过 trait 注入，无 Win32 依赖。
pub struct DiskStateMachine<D, S> {
    ops: D,
    store: S,
    settings: Option<Arc<dyn SettingsStore>>,
    states: Mutex<HashMap<String, DiskState>>,
    per_disk_locks: Mutex<HashMap<u32, Arc<Mutex<()>>>>,
    listeners: Mutex<Vec<StateChangeListener>>,
}

impl<D: DiskDeviceOps, S: StateStore> DiskStateMachine<D, S> {
    pub fn new(ops: D, store: S) -> Self {
        Self {
            ops,
            store,
            settings: None,
            states: Mutex::new(HashMap::new()),
            per_disk_locks: Mutex::new(HashMap::new()),
            listeners: Mutex::new(Vec::new()),
        }
    }

    pub fn with_settings(ops: D, store: S, settings: impl SettingsStore + 'static) -> Self {
        Self::with_shared_settings(ops, store, Arc::new(settings))
    }

    pub fn with_shared_settings(ops: D, store: S, settings: Arc<dyn SettingsStore>) -> Self {
        Self {
            ops,
            store,
            settings: Some(settings),
            states: Mutex::new(HashMap::new()),
            per_disk_locks: Mutex::new(HashMap::new()),
            listeners: Mutex::new(Vec::new()),
        }
    }

    /// 订阅磁盘状态变更通知（盘号, 新状态）。回调可能在后台线程触发，且不在内部锁内执行。
    pub fn on_state_changed(&self, listener: impl Fn(u32, DiskState) + Send + Sync + 'static) {
        self.listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::new(listener));
    }

    /// 查询磁盘的软件视角状态；未记录过的默认 `Online`。键与状态文件一致（序列号，精确匹配）。
    pub fn state_of(&self, serial_number: &str) -> DiskState {
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(serial_number)
            .copied()
            .unwrap_or(DiskState::Online)
    }

    /// 预置内存中的磁盘软件视角状态（不写状态文件、不触发状态变更事件）。
    pub fn seed_state(&self, serial_number: impl Into<String>, state: DiskState) {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let serial = serial_number.into();
        if state == DiskState::Online {
            states.remove(&serial);
        } else {
            states.insert(serial, state);
        }
    }

    /// 转休眠。
    pub fn sleep(&self, disk: &ManagedDisk) -> DiskOperationResult {
        self.run_exclusive(disk.disk_number, || self.sleep_core(disk))
    }

    /// 转离线。
    pub fn offline(&self, disk: &ManagedDisk) -> DiskOperationResult {
        self.run_exclusive(disk.disk_number, || self.offline_core(disk))
    }

    /// 唤醒：解锁全部卷（对未锁定的卷为无害空操作），按设置决定是否预读，移除状态文件记录。
    pub fn wake(&self, disk: &ManagedDisk) -> DiskOperationResult {
        self.run_exclusive(disk.disk_number, || self.wake_core(disk))
    }

    /// 单盘切换：在线时按默认动作休眠或离线，休眠/离线时唤醒。
    pub fn toggle(&self, disk: &ManagedDisk, default_action: DefaultAction) -> DiskOperationResult {
        self.run_exclusive(disk.disk_number, || match self.state_of(&disk.serial_number) {
            DiskState::Online => match default_action {
                DefaultAction::Sleep => self.sleep_core(disk),
                DefaultAction::Offline => self.offline_core(disk),
            },
            DiskState::Sleeping | DiskState::Offline => self.wake_core(disk),
        })
    }

    /// 全局休眠：跳过受限盘，其余各盘并行发起、按盘串行排队；单盘失败不影响其余盘。
    pub fn sleep_all(&self, disks: &[ManagedDisk]) -> Vec<DiskOperationOutcome> {
        self.run_on_all(disks, |disk| self.sleep(disk))
    }

    /// 全局离线：跳过受限盘，其余各盘并行发起、按盘串行排队；单盘失败不影响其余盘。
    pub fn offline_all(&self, disks: &[ManagedDisk]) -> Vec<DiskOperationOutcome> {
        self.run_on_all(disks, |disk| self.offline(disk))
    }

    /// 全局唤醒：跳过受限盘，其余各盘并行发起、按盘串行排队；单盘失败不影响其余盘。
    pub fn wake_all(&self, disks: &[ManagedDisk]) -> Vec<DiskOperationOutcome> {
        self.run_on_all(disks, |disk| self.wake(disk))
    }

    fn run_on_all(
        &self,
        disks: &[ManagedDisk],
        operation: impl Fn(&ManagedDisk) -> DiskOperationResult + Sync,
    ) -> Vec<DiskOperationOutcome> {
        let unrestricted: Vec<&ManagedDisk> =
            disks.iter().filter(|disk| !disk.is_restricted()).collect();
        if unrestricted.is_empty() {
            return Vec::new();
        }

        let op_ref = &operation;
        std::thread::scope(|scope| {
            let handles: Vec<_> = unrestricted
                .into_iter()
                .map(|disk| {
                    scope.spawn(move || DiskOperationOutcome {
                        disk_number: disk.disk_number,
                        result: op_ref(disk),
                    })
                })
                .collect();

            handles
                .into_iter()
                .map(|handle| handle.join().expect("disk operation thread panicked"))
                .collect()
        })
    }

    fn run_exclusive(
        &self,
        disk_number: u32,
        core: impl FnOnce() -> DiskOperationResult,
    ) -> DiskOperationResult {
        let disk_lock = {
            let mut locks = self
                .per_disk_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            Arc::clone(
                locks
                    .entry(disk_number)
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let _guard = disk_lock.lock().unwrap_or_else(|e| e.into_inner());
        core()
    }

    fn sleep_core(&self, disk: &ManagedDisk) -> DiskOperationResult {
        match self.state_of(&disk.serial_number) {
            DiskState::Offline => {
                if !self.ops.standby_immediate(disk.disk_number) {
                    return DiskOperationResult::failure("重新停转命令失败，磁盘保持离线。");
                }
                if !self.ops.clear_disk_offline(disk.disk_number) {
                    return DiskOperationResult::failure("清除离线属性失败，磁盘保持离线。");
                }
                let _ = self.store.record(&disk.serial_number, DiskState::Sleeping);
                self.set_state(disk, DiskState::Sleeping);
                DiskOperationResult::success()
            }
            DiskState::Sleeping => {
                // 重新断言（ADR-0006）：跳过锁卷/卸载/刷缓存，只重发停转。
                if !self.ops.standby_immediate(disk.disk_number) {
                    return DiskOperationResult::failure("重新停转命令失败，磁盘保持休眠。");
                }
                DiskOperationResult::success()
            }
            DiskState::Online => {
                let mut locked_volumes = Vec::new();
                if let Err(failure) = self.spin_down(disk, &mut locked_volumes) {
                    return failure;
                }
                let _ = self.store.record(&disk.serial_number, DiskState::Sleeping);
                self.set_state(disk, DiskState::Sleeping);
                DiskOperationResult::success()
            }
        }
    }

    fn offline_core(&self, disk: &ManagedDisk) -> DiskOperationResult {
        let current = self.state_of(&disk.serial_number);
        if current == DiskState::Offline {
            // 重新断言（ADR-0006）：重发停转 + 置离线属性，跳过锁卷/卸载/刷缓存。
            if !self.ops.standby_immediate(disk.disk_number) {
                return DiskOperationResult::failure("重新停转命令失败，磁盘保持离线。");
            }
            if !self.ops.set_disk_offline(disk.disk_number) {
                return DiskOperationResult::failure("置离线属性失败，磁盘保持离线。");
            }
            return DiskOperationResult::success();
        }

        let mut locked_volumes = Vec::new();
        match current {
            DiskState::Online => {
                if let Err(failure) = self.spin_down(disk, &mut locked_volumes) {
                    return failure;
                }
            }
            DiskState::Sleeping => {
                if !self.ops.standby_immediate(disk.disk_number) {
                    return DiskOperationResult::failure("重新停转命令失败，磁盘保持休眠。");
                }
            }
            DiskState::Offline => unreachable!(),
        }

        if !self.ops.set_disk_offline(disk.disk_number) {
            if current == DiskState::Online {
                self.rollback(&locked_volumes);
                return DiskOperationResult::failure("置离线属性失败，已回滚卷锁。");
            }
            return DiskOperationResult::failure("置离线属性失败，磁盘保持休眠。");
        }

        let _ = self.store.record(&disk.serial_number, DiskState::Offline);
        self.set_state(disk, DiskState::Offline);
        DiskOperationResult::success()
    }

    fn wake_core(&self, disk: &ManagedDisk) -> DiskOperationResult {
        if self.state_of(&disk.serial_number) == DiskState::Offline
            && !self.ops.clear_disk_offline(disk.disk_number)
        {
            return DiskOperationResult::failure("清除离线属性失败，磁盘保持离线。");
        }

        for volume in &disk.volumes {
            let _ = self.ops.unlock_volume(&volume.volume_path);
        }

        let pre_read_enabled = self
            .settings
            .as_ref()
            .is_none_or(|settings| settings.load().wake_pre_read_enabled);
        if pre_read_enabled {
            for volume in &disk.volumes {
                let _ = self.ops.pre_read_volume(&volume.volume_path);
            }
        }

        let _ = self.store.forget(&disk.serial_number);
        self.set_state(disk, DiskState::Online);
        DiskOperationResult::success()
    }

    fn spin_down(
        &self,
        disk: &ManagedDisk,
        locked_volumes: &mut Vec<String>,
    ) -> Result<(), DiskOperationResult> {
        for volume in &disk.volumes {
            if !self.ops.lock_volume(&volume.volume_path) {
                let occupants = self.ops.get_occupying_processes(&volume.volume_path);
                self.rollback(locked_volumes);
                return Err(DiskOperationResult::failure_with_occupants(
                    format!("卷 {}: 正被其他程序占用，无法锁定。", volume.drive_letter),
                    occupants,
                ));
            }
            locked_volumes.push(volume.volume_path.clone());

            if !self.ops.dismount_volume(&volume.volume_path) {
                self.rollback(locked_volumes);
                return Err(DiskOperationResult::failure(format!(
                    "卷 {}: 卸载失败。",
                    volume.drive_letter
                )));
            }
        }

        if !self.ops.flush_write_cache(disk.disk_number) {
            self.rollback(locked_volumes);
            return Err(DiskOperationResult::failure(
                "写入缓存刷新失败，已取消停转并回滚卷锁。",
            ));
        }

        if !self.ops.standby_immediate(disk.disk_number) {
            self.rollback(locked_volumes);
            return Err(DiskOperationResult::failure(
                "停转命令失败，已回滚卷锁。",
            ));
        }

        Ok(())
    }

    /// 逆序回滚本次已锁定的卷句柄。
    fn rollback(&self, locked_volumes: &[String]) {
        for volume_path in locked_volumes.iter().rev() {
            let _ = self.ops.unlock_volume(volume_path);
        }
    }

    fn set_state(&self, disk: &ManagedDisk, state: DiskState) {
        {
            let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
            states.insert(disk.serial_number.clone(), state);
        }
        let listeners = self
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for listener in listeners {
            listener(disk.disk_number, state);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::io;
    use std::sync::{Arc, Condvar, Mutex};

    use super::*;
    use crate::core::devices::{DiskBusType, DiskDescriptor, DiskDeviceOps, VolumeDescriptor};
    use crate::core::inventory::{ManagedDisk, ManagedVolume, RestrictedReason};
    use crate::core::store::{AppSettings, DefaultAction, ScheduleTargetState, SettingsStore, StateStore};

    const VOL_D: &str = r"\\?\Volume{dd-ddata}\";
    const VOL_E: &str = r"\\?\Volume{ee-edata}\";
    const VOL_F: &str = r"\\?\Volume{ff-ffata}\";

    struct Gate {
        released: Mutex<bool>,
        cv: Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                released: Mutex::new(false),
                cv: Condvar::new(),
            })
        }

        fn release(&self) {
            let mut guard = self.released.lock().unwrap();
            *guard = true;
            self.cv.notify_all();
        }

        fn wait(&self) {
            let mut guard = self.released.lock().unwrap();
            while !*guard {
                guard = self.cv.wait(guard).unwrap();
            }
        }

        fn wait_timeout(&self, timeout: std::time::Duration) -> bool {
            let guard = self.released.lock().unwrap();
            let (guard, _) = self
                .cv
                .wait_timeout_while(guard, timeout, |released| !*released)
                .unwrap();
            *guard
        }
    }

    struct ReleaseGateOnDrop(Arc<Gate>);
    impl Drop for ReleaseGateOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    #[derive(Default)]
    struct FakeDiskDeviceOps {
        calls: Mutex<Vec<String>>,
        lock_failures: Mutex<HashSet<String>>,
        dismount_failures: Mutex<HashSet<String>>,
        pre_read_failures: Mutex<HashSet<String>>,
        flush_failures: Mutex<HashSet<u32>>,
        standby_failures: Mutex<HashSet<u32>>,
        set_offline_failures: Mutex<HashSet<u32>>,
        clear_offline_failures: Mutex<HashSet<u32>>,
        occupants_by_volume: Mutex<HashMap<String, Vec<String>>>,
        standby_entered: Mutex<HashMap<u32, Arc<Gate>>>,
        standby_gates: Mutex<HashMap<u32, Arc<Gate>>>,
    }

    impl FakeDiskDeviceOps {
        fn record(&self, call: impl Into<String>) {
            self.calls.lock().unwrap().push(call.into());
        }

        fn take_calls(&self) -> Vec<String> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn has_call(&self, prefix: &str) -> bool {
            self.calls.lock().unwrap().iter().any(|c| c.starts_with(prefix))
        }

        fn index_of_call(&self, prefix: &str) -> Option<usize> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .position(|c| c.starts_with(prefix))
        }
    }

    impl DiskDeviceOps for FakeDiskDeviceOps {
        fn enumerate_disks(&self) -> Vec<DiskDescriptor> {
            Vec::new()
        }

        fn get_seek_penalty(&self, _disk_number: u32) -> Option<bool> {
            Some(true)
        }

        fn enumerate_volumes(&self) -> Vec<VolumeDescriptor> {
            Vec::new()
        }

        fn lock_volume(&self, volume_path: &str) -> bool {
            self.record(format!("lock:{volume_path}"));
            !self.lock_failures.lock().unwrap().contains(volume_path)
        }

        fn dismount_volume(&self, volume_path: &str) -> bool {
            self.record(format!("dismount:{volume_path}"));
            !self.dismount_failures.lock().unwrap().contains(volume_path)
        }

        fn unlock_volume(&self, volume_path: &str) -> bool {
            self.record(format!("unlock:{volume_path}"));
            true
        }

        fn pre_read_volume(&self, volume_path: &str) -> bool {
            self.record(format!("preread:{volume_path}"));
            !self.pre_read_failures.lock().unwrap().contains(volume_path)
        }

        fn flush_write_cache(&self, disk_number: u32) -> bool {
            self.record(format!("flush:{disk_number}"));
            !self.flush_failures.lock().unwrap().contains(&disk_number)
        }

        fn standby_immediate(&self, disk_number: u32) -> bool {
            self.record(format!("standby:{disk_number}"));
            let entered = self.standby_entered.lock().unwrap().get(&disk_number).cloned();
            if let Some(entered) = entered {
                entered.release();
            }
            let gate = self.standby_gates.lock().unwrap().get(&disk_number).cloned();
            if let Some(gate) = gate {
                gate.wait();
            }
            !self.standby_failures.lock().unwrap().contains(&disk_number)
        }

        fn get_occupying_processes(&self, volume_path: &str) -> Vec<String> {
            self.record(format!("occupants:{volume_path}"));
            self.occupants_by_volume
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

        fn probe_ata_pass_through(&self, _disk_number: u32) -> bool {
            true
        }

        fn set_disk_offline(&self, disk_number: u32) -> bool {
            self.record(format!("set-offline:{disk_number}"));
            !self.set_offline_failures.lock().unwrap().contains(&disk_number)
        }

        fn clear_disk_offline(&self, disk_number: u32) -> bool {
            self.record(format!("clear-offline:{disk_number}"));
            !self.clear_offline_failures.lock().unwrap().contains(&disk_number)
        }
    }

    #[derive(Default)]
    struct FakeStateStore {
        calls: Mutex<Vec<String>>,
        states: Mutex<HashMap<String, DiskState>>,
    }

    impl FakeStateStore {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl StateStore for FakeStateStore {
        fn record(&self, serial_number: &str, state: DiskState) -> io::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("record:{serial_number}:{state:?}"));
            self.states
                .lock()
                .unwrap()
                .insert(serial_number.to_string(), state);
            Ok(())
        }

        fn forget(&self, serial_number: &str) -> io::Result<()> {
            self.calls.lock().unwrap().push(format!("forget:{serial_number}"));
            self.states.lock().unwrap().remove(serial_number);
            Ok(())
        }

        fn load(&self) -> HashMap<String, DiskState> {
            self.states.lock().unwrap().clone()
        }
    }

    #[derive(Default)]
    struct FakeSettingsStore {
        current: Mutex<AppSettings>,
    }

    impl FakeSettingsStore {
        fn with_wake_pre_read(enabled: bool) -> Self {
            Self {
                current: Mutex::new(AppSettings {
                    wake_pre_read_enabled: enabled,
                    ..AppSettings::default()
                }),
            }
        }
    }

    impl SettingsStore for FakeSettingsStore {
        fn load(&self) -> AppSettings {
            self.current.lock().unwrap().clone()
        }

        fn save(&self, settings: &AppSettings) -> io::Result<()> {
            *self.current.lock().unwrap() = settings.clone();
            Ok(())
        }
    }

    fn make_disk(number: u32, serial: &str, volume_paths: &[&str]) -> ManagedDisk {
        ManagedDisk {
            disk_number: number,
            bus_type: DiskBusType::Sata,
            model: "ST1000DM010".to_string(),
            serial_number: serial.to_string(),
            size_bytes: 1_000_204_886_016,
            restricted_reasons: Vec::new(),
            volumes: volume_paths
                .iter()
                .enumerate()
                .map(|(idx, path)| ManagedVolume {
                    volume_path: (*path).to_string(),
                    drive_letter: ((b'D' + idx as u8) as char).to_string(),
                    label: None,
                    total_bytes: None,
                    used_bytes: None,
                })
                .collect(),
        }
    }

    fn two_volume_disk() -> ManagedDisk {
        make_disk(1, "HDD1", &[VOL_D, VOL_E])
    }

    fn make_restricted_disk(number: u32, serial: &str, volume_paths: &[&str]) -> ManagedDisk {
        let mut disk = make_disk(number, serial, volume_paths);
        disk.restricted_reasons = vec![RestrictedReason::BootOrSystemVolume];
        disk
    }

    fn wait_until(condition: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        condition()
    }

    #[test]
    fn sleep_from_online_orchestrates_lock_dismount_flush_standby_in_order() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_clone = Arc::clone(&observed);
        machine.on_state_changed(move |disk_number, state| {
            observed_clone.lock().unwrap().push((disk_number, state));
        });
        let disk = two_volume_disk();

        let result = machine.sleep(&disk);

        assert!(result.success);
        assert_eq!(result.message, None);
        assert!(result.occupying_processes.is_empty());
        assert_eq!(
            fake.calls(),
            vec![
                format!("lock:{VOL_D}"),
                format!("dismount:{VOL_D}"),
                format!("lock:{VOL_E}"),
                format!("dismount:{VOL_E}"),
                "flush:1".to_string(),
                "standby:1".to_string(),
            ]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);
        assert_eq!(store.calls(), vec!["record:HDD1:Sleeping".to_string()]);
        assert_eq!(*observed.lock().unwrap(), vec![(1, DiskState::Sleeping)]);
    }

    #[test]
    fn action_mapping_returns_canonical_chinese_labels() {
        assert_eq!(DiskActionMapping::action_label(DefaultAction::Sleep), "休眠");
        assert_eq!(
            DiskActionMapping::action_label(DefaultAction::Offline),
            "离线"
        );
        assert_eq!(
            DiskActionMapping::all_action_label(DefaultAction::Sleep),
            "全部休眠"
        );
        assert_eq!(
            DiskActionMapping::all_action_label(DefaultAction::Offline),
            "全部离线"
        );
        assert_eq!(
            DiskActionMapping::target_label(ScheduleTargetState::Sleep),
            "休眠"
        );
        assert_eq!(
            DiskActionMapping::target_label(ScheduleTargetState::Offline),
            "离线"
        );
        assert_eq!(
            DiskActionMapping::toggle_label(DiskState::Online, DefaultAction::Sleep),
            "休眠"
        );
        assert_eq!(
            DiskActionMapping::toggle_label(DiskState::Online, DefaultAction::Offline),
            "离线"
        );
        assert_eq!(
            DiskActionMapping::toggle_label(DiskState::Sleeping, DefaultAction::Sleep),
            "唤醒"
        );
        assert_eq!(
            DiskActionMapping::toggle_label(DiskState::Offline, DefaultAction::Offline),
            "唤醒"
        );
    }

    #[test]
    fn sleep_lock_failure_queries_occupants_and_rolls_back_prior_volumes_in_reverse() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        fake.lock_failures.lock().unwrap().insert(VOL_E.to_string());
        fake.occupants_by_volume.lock().unwrap().insert(
            VOL_E.to_string(),
            vec!["notepad.exe".to_string(), "SearchIndexer.exe".to_string()],
        );
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = make_disk(1, "HDD1", &[VOL_D, VOL_E, VOL_F]);

        let result = machine.sleep(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("卷 E: 正被其他程序占用，无法锁定。")
        );
        assert_eq!(
            result.occupying_processes,
            vec!["notepad.exe".to_string(), "SearchIndexer.exe".to_string()]
        );
        assert_eq!(
            fake.calls(),
            vec![
                format!("lock:{VOL_D}"),
                format!("dismount:{VOL_D}"),
                format!("lock:{VOL_E}"),
                format!("occupants:{VOL_E}"),
                format!("unlock:{VOL_D}"),
            ]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);
        assert!(store.calls().is_empty());
    }

    #[test]
    fn sleep_dismount_failure_rolls_back_locked_volumes_in_reverse_order() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        fake.dismount_failures
            .lock()
            .unwrap()
            .insert(VOL_E.to_string());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        let result = machine.sleep(&disk);

        assert!(!result.success);
        assert_eq!(result.message.as_deref(), Some("卷 E: 卸载失败。"));
        assert!(result.occupying_processes.is_empty());
        assert_eq!(
            fake.calls(),
            vec![
                format!("lock:{VOL_D}"),
                format!("dismount:{VOL_D}"),
                format!("lock:{VOL_E}"),
                format!("dismount:{VOL_E}"),
                format!("unlock:{VOL_E}"),
                format!("unlock:{VOL_D}"),
            ]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);
        assert!(store.calls().is_empty());
    }

    #[test]
    fn sleep_flush_failure_rolls_back_locked_volumes_in_reverse_order() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        fake.flush_failures.lock().unwrap().insert(1);
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        let result = machine.sleep(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("写入缓存刷新失败，已取消停转并回滚卷锁。")
        );
        assert_eq!(
            fake.calls(),
            vec![
                format!("lock:{VOL_D}"),
                format!("dismount:{VOL_D}"),
                format!("lock:{VOL_E}"),
                format!("dismount:{VOL_E}"),
                "flush:1".to_string(),
                format!("unlock:{VOL_E}"),
                format!("unlock:{VOL_D}"),
            ]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);
        assert!(store.calls().is_empty());
    }

    #[test]
    fn sleep_standby_failure_rolls_back_locked_volumes_in_reverse_order() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        fake.standby_failures.lock().unwrap().insert(1);
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        let result = machine.sleep(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("停转命令失败，已回滚卷锁。")
        );
        assert_eq!(
            fake.calls(),
            vec![
                format!("lock:{VOL_D}"),
                format!("dismount:{VOL_D}"),
                format!("lock:{VOL_E}"),
                format!("dismount:{VOL_E}"),
                "flush:1".to_string(),
                "standby:1".to_string(),
                format!("unlock:{VOL_E}"),
                format!("unlock:{VOL_D}"),
            ]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);
        assert!(store.calls().is_empty());
    }

    #[test]
    fn wake_from_sleeping_unlocks_and_pre_reads_by_default() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        assert!(machine.sleep(&disk).success);
        fake.take_calls();

        let result = machine.wake(&disk);

        assert!(result.success);
        assert_eq!(
            fake.calls(),
            vec![
                format!("unlock:{VOL_D}"),
                format!("unlock:{VOL_E}"),
                format!("preread:{VOL_D}"),
                format!("preread:{VOL_E}"),
            ]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);
        assert_eq!(
            store.calls(),
            vec![
                "record:HDD1:Sleeping".to_string(),
                "forget:HDD1".to_string(),
            ]
        );
    }

    #[test]
    fn wake_skips_pre_read_when_disabled_in_settings() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let settings = FakeSettingsStore::with_wake_pre_read(false);
        let machine = DiskStateMachine::with_settings(
            Arc::clone(&fake),
            Arc::new(FakeStateStore::default()),
            settings,
        );
        let disk = two_volume_disk();

        assert!(machine.sleep(&disk).success);
        fake.take_calls();

        let result = machine.wake(&disk);

        assert!(result.success);
        assert_eq!(
            fake.calls(),
            vec![format!("unlock:{VOL_D}"), format!("unlock:{VOL_E}")]
        );
    }

    #[test]
    fn wake_still_succeeds_when_pre_read_fails() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        fake.pre_read_failures
            .lock()
            .unwrap()
            .insert(VOL_D.to_string());
        fake.pre_read_failures
            .lock()
            .unwrap()
            .insert(VOL_E.to_string());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::new(FakeStateStore::default()));
        let disk = two_volume_disk();

        assert!(machine.sleep(&disk).success);
        fake.take_calls();

        let result = machine.wake(&disk);

        assert!(result.success);
        assert!(fake.has_call("preread:"));
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);
    }

    #[test]
    fn toggle_switches_online_by_default_action_and_wakes_sleeping_disk() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::new(FakeStateStore::default()));
        let disk = two_volume_disk();

        assert!(machine.toggle(&disk, DefaultAction::Sleep).success);
        assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);

        assert!(machine.toggle(&disk, DefaultAction::Sleep).success);
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);
    }

    #[test]
    fn offline_from_online_appends_set_offline_after_full_sleep_sequence() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_clone = Arc::clone(&observed);
        machine.on_state_changed(move |disk_number, state| {
            observed_clone.lock().unwrap().push((disk_number, state));
        });
        let disk = two_volume_disk();

        let result = machine.offline(&disk);

        assert!(result.success);
        assert_eq!(
            fake.calls(),
            vec![
                format!("lock:{VOL_D}"),
                format!("dismount:{VOL_D}"),
                format!("lock:{VOL_E}"),
                format!("dismount:{VOL_E}"),
                "flush:1".to_string(),
                "standby:1".to_string(),
                "set-offline:1".to_string(),
            ]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(store.calls(), vec!["record:HDD1:Offline".to_string()]);
        assert_eq!(*observed.lock().unwrap(), vec![(1, DiskState::Offline)]);
    }

    #[test]
    fn offline_from_online_set_offline_failure_rolls_back_locked_volumes_to_online() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        fake.set_offline_failures.lock().unwrap().insert(1);
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        let result = machine.offline(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("置离线属性失败，已回滚卷锁。")
        );
        assert_eq!(
            fake.calls(),
            vec![
                format!("lock:{VOL_D}"),
                format!("dismount:{VOL_D}"),
                format!("lock:{VOL_E}"),
                format!("dismount:{VOL_E}"),
                "flush:1".to_string(),
                "standby:1".to_string(),
                "set-offline:1".to_string(),
                format!("unlock:{VOL_E}"),
                format!("unlock:{VOL_D}"),
            ]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);
        assert!(store.calls().is_empty());
    }

    #[test]
    fn toggle_with_offline_default_action_transitions_online_to_offline() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::new(FakeStateStore::default()));
        let disk = two_volume_disk();

        assert!(machine.toggle(&disk, DefaultAction::Offline).success);
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
    }

    #[test]
    fn offline_from_sleeping_reasserts_standby_then_sets_attribute() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        assert!(machine.sleep(&disk).success);
        fake.take_calls();

        let result = machine.offline(&disk);

        assert!(result.success);
        assert_eq!(
            fake.calls(),
            vec!["standby:1".to_string(), "set-offline:1".to_string()]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(
            store.calls(),
            vec![
                "record:HDD1:Sleeping".to_string(),
                "record:HDD1:Offline".to_string(),
            ]
        );
    }

    #[test]
    fn offline_from_sleeping_standby_failure_stays_sleeping_without_set_offline() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        assert!(machine.sleep(&disk).success);
        fake.standby_failures.lock().unwrap().insert(1);
        fake.take_calls();

        let result = machine.offline(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("重新停转命令失败，磁盘保持休眠。")
        );
        assert_eq!(fake.calls(), vec!["standby:1".to_string()]);
        assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);
        assert_eq!(store.calls(), vec!["record:HDD1:Sleeping".to_string()]);
    }

    #[test]
    fn offline_from_sleeping_set_failure_stays_sleeping_without_unlock() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        assert!(machine.sleep(&disk).success);
        fake.set_offline_failures.lock().unwrap().insert(1);
        fake.take_calls();

        let result = machine.offline(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("置离线属性失败，磁盘保持休眠。")
        );
        assert_eq!(
            fake.calls(),
            vec!["standby:1".to_string(), "set-offline:1".to_string()]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);
        assert_eq!(store.calls(), vec!["record:HDD1:Sleeping".to_string()]);
    }

    #[test]
    fn sleep_from_offline_reasserts_standby_then_clears_attribute() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        assert!(machine.offline(&disk).success);
        fake.take_calls();

        let result = machine.sleep(&disk);

        assert!(result.success);
        assert_eq!(
            fake.calls(),
            vec!["standby:1".to_string(), "clear-offline:1".to_string()]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);
        assert_eq!(
            store.calls(),
            vec![
                "record:HDD1:Offline".to_string(),
                "record:HDD1:Sleeping".to_string(),
            ]
        );
    }

    #[test]
    fn sleep_from_offline_standby_failure_stays_offline_without_clearing_attribute() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        assert!(machine.offline(&disk).success);
        fake.standby_failures.lock().unwrap().insert(1);
        fake.take_calls();

        let result = machine.sleep(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("重新停转命令失败，磁盘保持离线。")
        );
        assert_eq!(fake.calls(), vec!["standby:1".to_string()]);
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(store.calls(), vec!["record:HDD1:Offline".to_string()]);
    }

    #[test]
    fn sleep_from_offline_clear_failure_stays_offline() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        assert!(machine.offline(&disk).success);
        fake.clear_offline_failures.lock().unwrap().insert(1);
        fake.take_calls();

        let result = machine.sleep(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("清除离线属性失败，磁盘保持离线。")
        );
        assert_eq!(
            fake.calls(),
            vec!["standby:1".to_string(), "clear-offline:1".to_string()]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(store.calls(), vec!["record:HDD1:Offline".to_string()]);
    }

    #[test]
    fn wake_from_offline_clears_attribute_then_unlocks_and_pre_reads() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_clone = Arc::clone(&observed);
        machine.on_state_changed(move |disk_number, state| {
            observed_clone.lock().unwrap().push((disk_number, state));
        });
        let disk = two_volume_disk();

        assert!(machine.offline(&disk).success);
        fake.take_calls();

        let result = machine.wake(&disk);

        assert!(result.success);
        assert_eq!(
            fake.calls(),
            vec![
                "clear-offline:1".to_string(),
                format!("unlock:{VOL_D}"),
                format!("unlock:{VOL_E}"),
                format!("preread:{VOL_D}"),
                format!("preread:{VOL_E}"),
            ]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);
        assert_eq!(
            store.calls(),
            vec![
                "record:HDD1:Offline".to_string(),
                "forget:HDD1".to_string(),
            ]
        );
        assert_eq!(
            *observed.lock().unwrap(),
            vec![(1, DiskState::Offline), (1, DiskState::Online)]
        );
    }

    #[test]
    fn wake_from_offline_clear_failure_aborts_and_keeps_offline_record() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        assert!(machine.offline(&disk).success);
        fake.clear_offline_failures.lock().unwrap().insert(1);
        fake.take_calls();

        let result = machine.wake(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("清除离线属性失败，磁盘保持离线。")
        );
        assert_eq!(fake.calls(), vec!["clear-offline:1".to_string()]);
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(store.calls(), vec!["record:HDD1:Offline".to_string()]);
    }

    #[test]
    fn sleep_on_sleeping_disk_reasserts_standby_only_without_store_or_event() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_clone = Arc::clone(&observed);
        machine.on_state_changed(move |disk_number, state| {
            observed_clone.lock().unwrap().push((disk_number, state));
        });
        let disk = two_volume_disk();

        assert!(machine.sleep(&disk).success);
        fake.take_calls();
        observed.lock().unwrap().clear();

        let result = machine.sleep(&disk);

        assert!(result.success);
        assert_eq!(fake.calls(), vec!["standby:1".to_string()]);
        assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);
        assert_eq!(store.calls(), vec!["record:HDD1:Sleeping".to_string()]);
        assert!(observed.lock().unwrap().is_empty());
    }

    #[test]
    fn sleep_on_sleeping_disk_standby_failure_keeps_sleeping_and_reports() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        assert!(machine.sleep(&disk).success);
        fake.standby_failures.lock().unwrap().insert(1);
        fake.take_calls();

        let result = machine.sleep(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("重新停转命令失败，磁盘保持休眠。")
        );
        assert_eq!(fake.calls(), vec!["standby:1".to_string()]);
        assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);
        assert_eq!(store.calls(), vec!["record:HDD1:Sleeping".to_string()]);
    }

    #[test]
    fn offline_on_offline_disk_reasserts_standby_then_attribute_without_store_or_event() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_clone = Arc::clone(&observed);
        machine.on_state_changed(move |disk_number, state| {
            observed_clone.lock().unwrap().push((disk_number, state));
        });
        let disk = two_volume_disk();

        assert!(machine.offline(&disk).success);
        fake.take_calls();
        observed.lock().unwrap().clear();

        let result = machine.offline(&disk);

        assert!(result.success);
        assert_eq!(
            fake.calls(),
            vec!["standby:1".to_string(), "set-offline:1".to_string()]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(store.calls(), vec!["record:HDD1:Offline".to_string()]);
        assert!(observed.lock().unwrap().is_empty());
    }

    #[test]
    fn offline_on_offline_disk_standby_failure_skips_attribute() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        assert!(machine.offline(&disk).success);
        fake.standby_failures.lock().unwrap().insert(1);
        fake.take_calls();

        let result = machine.offline(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("重新停转命令失败，磁盘保持离线。")
        );
        assert_eq!(fake.calls(), vec!["standby:1".to_string()]);
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(store.calls(), vec!["record:HDD1:Offline".to_string()]);
    }

    #[test]
    fn offline_on_offline_disk_set_failure_keeps_offline_and_reports() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let disk = two_volume_disk();

        assert!(machine.offline(&disk).success);
        fake.set_offline_failures.lock().unwrap().insert(1);
        fake.take_calls();

        let result = machine.offline(&disk);

        assert!(!result.success);
        assert_eq!(
            result.message.as_deref(),
            Some("置离线属性失败，磁盘保持离线。")
        );
        assert_eq!(
            fake.calls(),
            vec!["standby:1".to_string(), "set-offline:1".to_string()]
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(store.calls(), vec!["record:HDD1:Offline".to_string()]);
    }

    #[test]
    fn state_is_keyed_by_exact_serial_number_and_seed_state_sets_initial_state() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::new(FakeStateStore::default()));

        machine.seed_state("HDD1", DiskState::Sleeping);
        assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);
        assert_eq!(machine.state_of("hdd1"), DiskState::Online);
        assert_eq!(machine.state_of("HDD9"), DiskState::Online);

        machine.seed_state("HDD1", DiskState::Online);
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);
    }

    #[test]
    fn same_disk_concurrent_operations_are_serialized() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let entered = Gate::new();
        let gate = Gate::new();
        fake.standby_entered
            .lock()
            .unwrap()
            .insert(1, Arc::clone(&entered));
        fake.standby_gates
            .lock()
            .unwrap()
            .insert(1, Arc::clone(&gate));
        let machine = Arc::new(DiskStateMachine::new(
            Arc::clone(&fake),
            Arc::new(FakeStateStore::default()),
        ));
        let disk = two_volume_disk();

        std::thread::scope(|scope| {
            let _release_guard = ReleaseGateOnDrop(Arc::clone(&gate));
            let m1 = Arc::clone(&machine);
            let d1 = &disk;
            let sleeping = scope.spawn(move || m1.sleep(d1));

            assert!(entered.wait_timeout(std::time::Duration::from_secs(5)));

            let m2 = Arc::clone(&machine);
            let d2 = &disk;
            let waking = scope.spawn(move || m2.wake(d2));

            std::thread::sleep(std::time::Duration::from_millis(80));
            assert!(!fake.has_call("unlock:"));

            gate.release();
            assert!(sleeping.join().unwrap().success);
            assert!(waking.join().unwrap().success);
        });

        let standby_idx = fake.index_of_call("standby:1").expect("standby called");
        let unlock_idx = fake.index_of_call("unlock:").expect("unlock called");
        assert!(standby_idx < unlock_idx);
    }

    #[test]
    fn different_disks_run_in_parallel() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let entered = Gate::new();
        let gate = Gate::new();
        fake.standby_entered
            .lock()
            .unwrap()
            .insert(1, Arc::clone(&entered));
        fake.standby_gates
            .lock()
            .unwrap()
            .insert(1, Arc::clone(&gate));
        let machine = Arc::new(DiskStateMachine::new(
            Arc::clone(&fake),
            Arc::new(FakeStateStore::default()),
        ));
        let disk1 = make_disk(1, "HDD1", &[VOL_D]);
        let disk2 = make_disk(2, "HDD2", &[VOL_E]);

        std::thread::scope(|scope| {
            let _release_guard = ReleaseGateOnDrop(Arc::clone(&gate));
            let m1 = Arc::clone(&machine);
            let d1 = &disk1;
            let sleeping1 = scope.spawn(move || m1.sleep(d1));

            assert!(entered.wait_timeout(std::time::Duration::from_secs(5)));

            let res2 = machine.sleep(&disk2);
            assert!(res2.success);
            assert_eq!(machine.state_of("HDD2"), DiskState::Sleeping);

            gate.release();
            assert!(sleeping1.join().unwrap().success);
            assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);
        });
    }

    #[test]
    fn sleep_all_skips_restricted_disks() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::new(FakeStateStore::default()));
        let disks = vec![
            make_disk(1, "HDD1", &[VOL_D]),
            make_restricted_disk(2, "HDD2", &[VOL_E]),
        ];

        let outcomes = machine.sleep_all(&disks);

        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].disk_number, 1);
        assert!(outcomes[0].result.success);
        assert!(!fake.has_call(&format!("lock:{VOL_E}")));
        assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);
        assert_eq!(machine.state_of("HDD2"), DiskState::Online);
    }

    #[test]
    fn sleep_all_partial_failure_does_not_affect_other_disks() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        fake.lock_failures.lock().unwrap().insert(VOL_E.to_string());
        fake.occupants_by_volume
            .lock()
            .unwrap()
            .insert(VOL_E.to_string(), vec!["SearchIndexer.exe".to_string()]);
        let store = Arc::new(FakeStateStore::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::clone(&store));
        let mut disk2 = make_disk(2, "HDD2", &[VOL_E]);
        disk2.volumes[0].drive_letter = "E".to_string();
        let disks = vec![
            make_disk(1, "HDD1", &[VOL_D]),
            disk2,
            make_disk(3, "HDD3", &[VOL_F]),
        ];

        let outcomes = machine.sleep_all(&disks);

        assert_eq!(outcomes.len(), 3);
        let outcome_for = |num: u32| -> &DiskOperationResult {
            &outcomes
                .iter()
                .find(|o| o.disk_number == num)
                .expect("outcome present")
                .result
        };
        assert!(outcome_for(1).success);
        assert!(outcome_for(3).success);
        let failed = outcome_for(2);
        assert!(!failed.success);
        assert_eq!(
            failed.message.as_deref(),
            Some("卷 E: 正被其他程序占用，无法锁定。")
        );
        assert_eq!(
            failed.occupying_processes,
            vec!["SearchIndexer.exe".to_string()]
        );

        assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);
        assert_eq!(machine.state_of("HDD2"), DiskState::Online);
        assert_eq!(machine.state_of("HDD3"), DiskState::Sleeping);
        let store_calls = store.calls();
        assert!(store_calls.contains(&"record:HDD1:Sleeping".to_string()));
        assert!(store_calls.contains(&"record:HDD3:Sleeping".to_string()));
        assert!(!store_calls.contains(&"record:HDD2:Sleeping".to_string()));
    }

    #[test]
    fn offline_all_applies_offline_to_every_unrestricted_disk() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::new(FakeStateStore::default()));
        let disks = vec![
            make_disk(1, "HDD1", &[VOL_D]),
            make_disk(2, "HDD2", &[VOL_E]),
            make_restricted_disk(3, "HDD3", &[VOL_F]),
        ];

        let outcomes = machine.offline_all(&disks);

        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().all(|o| o.result.success));
        assert!(fake.has_call("set-offline:1"));
        assert!(fake.has_call("set-offline:2"));
        assert!(!fake.has_call("set-offline:3"));
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(machine.state_of("HDD2"), DiskState::Offline);
        assert_eq!(machine.state_of("HDD3"), DiskState::Online);
    }

    #[test]
    fn wake_all_queues_behind_same_disk_and_runs_other_disks_in_parallel() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let entered = Gate::new();
        let gate = Gate::new();
        fake.standby_entered
            .lock()
            .unwrap()
            .insert(1, Arc::clone(&entered));
        fake.standby_gates
            .lock()
            .unwrap()
            .insert(1, Arc::clone(&gate));
        let machine = Arc::new(DiskStateMachine::new(
            Arc::clone(&fake),
            Arc::new(FakeStateStore::default()),
        ));
        let disk1 = make_disk(1, "HDD1", &[VOL_D]);
        let disk2 = make_disk(2, "HDD2", &[VOL_E]);

        let wake_outcomes = std::thread::scope(|scope| {
            let _release_guard = ReleaseGateOnDrop(Arc::clone(&gate));
            let m1 = Arc::clone(&machine);
            let d1 = &disk1;
            let sleeping1 = scope.spawn(move || m1.sleep(d1));

            assert!(entered.wait_timeout(std::time::Duration::from_secs(5)));

            let m2 = Arc::clone(&machine);
            let all_disks = vec![disk1.clone(), disk2.clone()];
            let waking_all = scope.spawn(move || m2.wake_all(&all_disks));

            assert!(wait_until(|| fake.has_call(&format!("unlock:{VOL_E}"))));
            assert!(!waking_all.is_finished());

            gate.release();
            assert!(sleeping1.join().unwrap().success);
            waking_all.join().unwrap()
        });

        assert_eq!(wake_outcomes.len(), 2);
        assert!(wake_outcomes.iter().all(|o| o.result.success));
        let standby_idx = fake.index_of_call("standby:1").expect("standby called");
        let unlock_d_idx = fake
            .index_of_call(&format!("unlock:{VOL_D}"))
            .expect("unlock D called");
        assert!(standby_idx < unlock_d_idx);
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);
        assert_eq!(machine.state_of("HDD2"), DiskState::Online);
    }

    #[test]
    fn sleep_all_on_sleeping_disks_reasserts_standby_only_for_each_disk() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::new(FakeStateStore::default()));
        let disks = vec![
            make_disk(1, "HDD1", &[VOL_D]),
            make_disk(2, "HDD2", &[VOL_E]),
        ];

        assert!(machine.sleep_all(&disks).iter().all(|o| o.result.success));
        fake.take_calls();

        let outcomes = machine.sleep_all(&disks);

        assert!(outcomes.iter().all(|o| o.result.success));
        assert!(fake.has_call("standby:1"));
        assert!(fake.has_call("standby:2"));
        assert!(!fake.has_call("flush:"));
        assert!(!fake.has_call("lock:"));
    }

    #[test]
    fn action_mapping_dispatches_single_target_toggle_and_all_operations() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::new(FakeStateStore::default()));
        let disks = vec![
            make_disk(1, "HDD1", &[VOL_D]),
            make_disk(2, "HDD2", &[VOL_E]),
        ];

        assert!(DiskActionMapping::run_default_action(DefaultAction::Sleep, &machine, &disks[0]).success);
        assert_eq!(machine.state_of("HDD1"), DiskState::Sleeping);

        assert!(DiskActionMapping::run_target(ScheduleTargetState::Offline, &machine, &disks[0]).success);
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);

        assert!(
            DiskActionMapping::run_toggle(
                DiskState::Offline,
                &machine,
                &disks[0],
                DefaultAction::Sleep,
            )
            .success
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Online);

        let all_outcomes =
            DiskActionMapping::run_all_default_action(DefaultAction::Offline, &machine, &disks);
        assert_eq!(all_outcomes.len(), 2);
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(machine.state_of("HDD2"), DiskState::Offline);
    }

    #[test]
    fn global_operations_with_no_unrestricted_disks_return_empty_without_device_calls() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::new(FakeStateStore::default()));
        let restricted = vec![make_restricted_disk(1, "HDD1", &[VOL_D])];

        assert!(machine.sleep_all(&[]).is_empty());
        assert!(machine.sleep_all(&restricted).is_empty());
        assert!(machine.offline_all(&restricted).is_empty());
        assert!(machine.wake_all(&restricted).is_empty());
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn offline_all_and_wake_all_partial_failures_do_not_affect_other_disks() {
        let fake = Arc::new(FakeDiskDeviceOps::default());
        fake.set_offline_failures.lock().unwrap().insert(2);
        let machine = DiskStateMachine::new(Arc::clone(&fake), Arc::new(FakeStateStore::default()));
        let disks = vec![
            make_disk(1, "HDD1", &[VOL_D]),
            make_disk(2, "HDD2", &[VOL_E]),
        ];

        let offline_outcomes = machine.offline_all(&disks);
        assert_eq!(offline_outcomes.len(), 2);
        assert!(
            offline_outcomes
                .iter()
                .find(|o| o.disk_number == 1)
                .unwrap()
                .result
                .success
        );
        assert!(
            !offline_outcomes
                .iter()
                .find(|o| o.disk_number == 2)
                .unwrap()
                .result
                .success
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(machine.state_of("HDD2"), DiskState::Online);

        fake.clear_offline_failures.lock().unwrap().insert(1);
        let wake_outcomes = machine.wake_all(&disks);
        assert_eq!(wake_outcomes.len(), 2);
        assert!(
            !wake_outcomes
                .iter()
                .find(|o| o.disk_number == 1)
                .unwrap()
                .result
                .success
        );
        assert!(
            wake_outcomes
                .iter()
                .find(|o| o.disk_number == 2)
                .unwrap()
                .result
                .success
        );
        assert_eq!(machine.state_of("HDD1"), DiskState::Offline);
        assert_eq!(machine.state_of("HDD2"), DiskState::Online);
    }
}
