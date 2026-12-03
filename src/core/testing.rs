//! 共享测试替身（评审 N5）：`DiskDeviceOps` 的可配置 fake 此前在
//! `core::state_machine`、`core::inventory` 与 `tests/ui_smoke` 各自复制一份
//! （合计约 230 行、行为互相漂移）。这里给出唯一一份，字段全 `pub` + 内部
//! 可变，覆盖三方原有全部注入点：
//! - 枚举数据（inventory 用例）：`disks` / `volumes` / `penalties`（显式表，
//!   未登记的盘回退 `default_seek_penalty`）/ `boot_system_drive_letters` /
//!   `pagefile_paths` / `dynamic_or_spaces_disks` / `ata_probes` / `ata_unavailable`；
//! - 操作行为（state_machine 用例）：各失败集合、`occupants_by_volume`、
//!   `standby_entered` / `standby_gates` 并发门闸、`calls` 调用序列；
//! - 退出慢盘（ui_smoke 用例）：`clear_offline_delay`。
//!
//! 模块仅在 `cfg(test)`（单元测试）或 `test-support` feature（集成测试经
//! `sleepy-hdd` 自依赖 dev-dependency 打开）下编译，发布产物不含。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::core::devices::{DiskDescriptor, DiskDeviceOps, VolumeDescriptor};

/// 一次性事件门闸：`wait()` 阻塞至 `release()`；`wait_timeout` 供测试等待信号。
pub struct Gate {
    released: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            released: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    pub fn release(&self) {
        let mut guard = self.released.lock().unwrap();
        *guard = true;
        self.cv.notify_all();
    }

    pub fn wait(&self) {
        let mut guard = self.released.lock().unwrap();
        while !*guard {
            guard = self.cv.wait(guard).unwrap();
        }
    }

    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let guard = self.released.lock().unwrap();
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, timeout, |released| !*released)
            .unwrap();
        *guard
    }
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            released: Mutex::new(false),
            cv: Condvar::new(),
        }
    }
}

/// 作用域守卫：析构时释放门闸（测试用于保证异常路径不悬挂线程）。
pub struct ReleaseGateOnDrop(pub Arc<Gate>);

impl Drop for ReleaseGateOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// `DiskDeviceOps` 可配置替身（缝隙定义见 DESIGN.md §3）。
#[derive(Default)]
pub struct FakeDiskOps {
    // —— 枚举与受限判定数据 ——
    pub disks: Mutex<Vec<DiskDescriptor>>,
    pub volumes: Mutex<Vec<VolumeDescriptor>>,
    /// 显式登记的寻道惩罚；键缺失时回退 `default_seek_penalty`。
    pub penalties: Mutex<HashMap<u32, Option<bool>>>,
    /// 未显式登记盘的缺省判定（ui_smoke 设 `Some(true)` 让全部盘可管理）。
    pub default_seek_penalty: Mutex<Option<bool>>,
    pub boot_system_drive_letters: Mutex<Vec<String>>,
    pub pagefile_paths: Mutex<Vec<String>>,
    pub dynamic_or_spaces_disks: Mutex<HashSet<u32>>,
    /// 显式 ATA 试探结果（`false` = 不可用 → 受限）。
    pub ata_probes: Mutex<HashMap<u32, bool>>,
    /// 未显式登记时按此集合判不可用（ui_smoke 用）。
    pub ata_unavailable: Mutex<HashSet<u32>>,
    // —— 操作行为注入 ——
    pub calls: Mutex<Vec<String>>,
    pub lock_failures: Mutex<HashSet<String>>,
    pub dismount_failures: Mutex<HashSet<String>>,
    pub pre_read_failures: Mutex<HashSet<String>>,
    pub flush_failures: Mutex<HashSet<u32>>,
    pub standby_failures: Mutex<HashSet<u32>>,
    pub set_offline_failures: Mutex<HashSet<u32>>,
    pub clear_offline_failures: Mutex<HashSet<u32>>,
    pub occupants_by_volume: Mutex<HashMap<String, Vec<String>>>,
    /// `standby_immediate` 进入信号（并发测试等待）。
    pub standby_entered: Mutex<HashMap<u32, Arc<Gate>>>,
    /// `standby_immediate` 阻塞门闸（并发测试释放）。
    pub standby_gates: Mutex<HashMap<u32, Arc<Gate>>>,
    /// `clear_disk_offline` 的人为耗时（退出唤醒测试用）。
    pub clear_offline_delay: Mutex<Option<Duration>>,
}

impl FakeDiskOps {
    pub fn record(&self, call: impl Into<String>) {
        self.calls.lock().unwrap().push(call.into());
    }

    pub fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub fn has_call(&self, prefix: &str) -> bool {
        self.calls.lock().unwrap().iter().any(|c| c.starts_with(prefix))
    }

    pub fn index_of_call(&self, prefix: &str) -> Option<usize> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .position(|c| c.starts_with(prefix))
    }

    /// 设定枚举结果（ui_smoke 语义：盘与卷整组替换）。
    pub fn set_disks(&self, disks: Vec<DiskDescriptor>, volumes: Vec<VolumeDescriptor>) {
        *self.disks.lock().unwrap() = disks;
        *self.volumes.lock().unwrap() = volumes;
    }

    /// 设定某卷的占用进程列表。
    pub fn set_occupants(&self, volume_path: &str, processes: Vec<String>) {
        self.occupants_by_volume
            .lock()
            .unwrap()
            .insert(volume_path.to_string(), processes);
    }

    /// 登记寻道惩罚结果。
    pub fn set_seek_penalty(&self, disk_number: u32, penalty: Option<bool>) {
        self.penalties.lock().unwrap().insert(disk_number, penalty);
    }
}

impl DiskDeviceOps for FakeDiskOps {
    fn enumerate_disks(&self) -> Vec<DiskDescriptor> {
        self.disks.lock().unwrap().clone()
    }

    fn get_seek_penalty(&self, disk_number: u32) -> Option<bool> {
        match self.penalties.lock().unwrap().get(&disk_number) {
            Some(value) => *value,
            None => *self.default_seek_penalty.lock().unwrap(),
        }
    }

    fn enumerate_volumes(&self) -> Vec<VolumeDescriptor> {
        self.volumes.lock().unwrap().clone()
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
        self.boot_system_drive_letters.lock().unwrap().clone()
    }

    fn get_pagefile_paths(&self) -> Vec<String> {
        self.pagefile_paths.lock().unwrap().clone()
    }

    fn is_dynamic_or_spaces_member(&self, disk_number: u32) -> bool {
        self.dynamic_or_spaces_disks.lock().unwrap().contains(&disk_number)
    }

    fn probe_ata_pass_through(&self, disk_number: u32) -> bool {
        if let Some(available) = self.ata_probes.lock().unwrap().get(&disk_number) {
            return *available;
        }
        !self.ata_unavailable.lock().unwrap().contains(&disk_number)
    }

    fn set_disk_offline(&self, disk_number: u32) -> bool {
        self.record(format!("set-offline:{disk_number}"));
        !self.set_offline_failures.lock().unwrap().contains(&disk_number)
    }

    fn clear_disk_offline(&self, disk_number: u32) -> bool {
        self.record(format!("clear-offline:{disk_number}"));
        if let Some(delay) = *self.clear_offline_delay.lock().unwrap() {
            std::thread::sleep(delay);
        }
        !self.clear_offline_failures.lock().unwrap().contains(&disk_number)
    }
}
