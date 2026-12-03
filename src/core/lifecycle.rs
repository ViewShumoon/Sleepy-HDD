//! 磁盘生命周期（ADR-0005 / DESIGN.md 2.7）：
//! 启动恢复与退出唤醒只以 `state.json` 记录为准，崩溃/强杀场景由下次启动的启动恢复兜底。
//! 两条路径都不向上抛异常、不阻塞应用启动/退出。

use crate::core::devices::DiskDeviceOps;
use crate::core::inventory::ManagedDisk;
use crate::core::state_machine::DiskState;
use crate::core::store::StateStore;

/// 启动恢复 / 退出唤醒编排：按序列号匹配（盘号重启后可能变化）。
pub struct DiskLifecycle<D: DiskDeviceOps, S: StateStore> {
    ops: D,
    store: S,
}

impl<D: DiskDeviceOps, S: StateStore> DiskLifecycle<D, S> {
    pub fn new(ops: D, store: S) -> Self {
        Self { ops, store }
    }

    /// 启动恢复：为在案且仍存在的离线盘清离线属性（卷由系统自动重新挂载）；
    /// 盘已消失或休眠记录（不跨重启存续）一律静默清理；
    /// 清属性失败保留记录待下次启动重试，不抛异常。
    pub fn recover_on_startup(&self) {
        let records = self.store.load();
        if records.is_empty() {
            return;
        }

        // 按序列号匹配当前设备：重启后盘号可能变化，记录里的盘号不可信。
        let disk_numbers: std::collections::HashMap<String, u32> = self
            .ops
            .enumerate_disks()
            .into_iter()
            .map(|disk| (disk.serial_number, disk.disk_number))
            .collect();

        for (serial_number, state) in &records {
            let Some(&disk_number) = disk_numbers.get(serial_number) else {
                // 盘已消失（拔出等）：静默清理记录。
                let _ = self.store.forget(serial_number);
                continue;
            };

            if *state == DiskState::Sleeping {
                // 休眠不跨重启存续：卷锁随旧进程句柄关闭而消失、停转自然解除，仅清理记录。
                let _ = self.store.forget(serial_number);
                continue;
            }

            // 离线属性持久：清除成功才移除记录；失败保留，下次启动重试。
            if self.ops.clear_disk_offline(disk_number) {
                let _ = self.store.forget(serial_number);
            }
        }
    }

    /// 退出唤醒：仅唤醒传入快照中状态文件在案、由本软件置为休眠/离线的盘
    /// （离线先清属性再解锁卷，休眠仅解锁卷）并移除记录；
    /// 无记录或不产生任何设备调用；在案但快照缺席的盘跳过、保留记录交下次启动恢复。
    pub fn wake_all_for_exit(&self, disks: &[ManagedDisk]) {
        let records = self.store.load();
        if records.is_empty() {
            return;
        }

        for disk in disks {
            let Some(&state) = records.get(&disk.serial_number) else {
                continue; // 非本软件操作的盘：不碰。
            };

            if state == DiskState::Offline && !self.ops.clear_disk_offline(disk.disk_number) {
                // 清离线失败：中止该盘唤醒并保留记录，由下次启动恢复兜底。
                continue;
            }

            // 解锁全部卷（对未锁定的卷为无害空操作）；即使遗漏，进程退出关闭句柄亦隐式解锁。
            for volume in &disk.volumes {
                let _ = self.ops.unlock_volume(&volume.volume_path);
            }

            let _ = self.store.forget(&disk.serial_number);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::io;
    use std::sync::Mutex;

    use super::*;
    use crate::core::devices::{DiskBusType, DiskDescriptor, DiskDeviceOps, VolumeDescriptor};
    use crate::core::inventory::{ManagedDisk, ManagedVolume};
    use crate::core::state_machine::DiskState;
    use crate::core::store::StateStore;

    const HDD1: &str = "HDD1";
    const GONE: &str = "GONE";
    const VOL_D: &str = r"\\?\Volume{dd-ddata}\";
    const VOL_E: &str = r"\\?\Volume{ee-edata}\";

    fn managed(disk_number: u32, serial: &str, volume_paths: &[&str]) -> ManagedDisk {
        ManagedDisk {
            disk_number,
            bus_type: DiskBusType::Sata,
            model: "ST1000DM010".to_string(),
            serial_number: serial.to_string(),
            size_bytes: 1_000_000_000_000,
            volumes: volume_paths
                .iter()
                .enumerate()
                .map(|(index, path)| ManagedVolume {
                    volume_path: path.to_string(),
                    drive_letter: ((b'D' + index as u8) as char).to_string(),
                    label: None,
                    total_bytes: None,
                    used_bytes: None,
                })
                .collect(),
            restricted_reasons: Vec::new(),
        }
    }

    #[test]
    fn recover_on_startup_matches_by_serial_and_forgets_missing_and_sleeping() {
        // 重启后盘号可能变化（HDD1 现为盘 2）；GONE 已拔出；SLEEP 为休眠记录。
        let ops = FakeOps::new(vec![(2, HDD1), (3, "SLEEP")]);
        let store = FakeStore::new();
        store.set(HDD1, DiskState::Offline);
        store.set(GONE, DiskState::Offline);
        store.set("SLEEP", DiskState::Sleeping);
        let lifecycle = DiskLifecycle::new(&ops, &store);

        lifecycle.recover_on_startup();

        // 仅仍存在的离线盘产生设备调用，且用当前盘号。
        assert_eq!(ops.calls(), vec!["clear-offline:2"]);
        let mut forgotten = store.forget_calls();
        forgotten.sort();
        assert_eq!(forgotten, vec![GONE.to_string(), HDD1.to_string(), "SLEEP".to_string()]);
    }

    #[test]
    fn recover_on_startup_clear_offline_failure_keeps_record_without_panicking() {
        // 恢复失败不阻塞启动：保留记录（下次启动重试），不产生 forget。
        let mut ops = FakeOps::new(vec![(1, HDD1)]);
        ops.clear_offline_failures.insert(1);
        let store = FakeStore::new();
        store.set(HDD1, DiskState::Offline);
        let lifecycle = DiskLifecycle::new(&ops, &store);

        lifecycle.recover_on_startup();

        assert_eq!(ops.calls(), vec!["clear-offline:1"]);
        assert!(store.forget_calls().is_empty());
        assert_eq!(store.entries.lock().unwrap().get(HDD1), Some(&DiskState::Offline));
    }

    #[test]
    fn recover_on_startup_empty_store_touches_nothing() {
        let ops = FakeOps::new(vec![(1, HDD1)]);
        let store = FakeStore::new();
        let lifecycle = DiskLifecycle::new(&ops, &store);

        lifecycle.recover_on_startup();

        assert!(ops.calls().is_empty());
        assert!(store.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn wake_all_for_exit_offline_record_clears_offline_then_unlocks_then_forgets() {
        let ops = FakeOps::new(vec![]);
        let store = FakeStore::new();
        store.set(HDD1, DiskState::Offline);
        let lifecycle = DiskLifecycle::new(&ops, &store);

        lifecycle.wake_all_for_exit(&[managed(1, HDD1, &[VOL_D, VOL_E])]);

        // 与状态机唤醒语义一致：先清离线属性（卷自动重挂载），再逐卷解锁。
        assert_eq!(
            ops.calls(),
            vec!["clear-offline:1".to_string(), format!("unlock:{VOL_D}"), format!("unlock:{VOL_E}")]
        );
        assert_eq!(store.forget_calls(), vec![HDD1.to_string()]);
    }

    #[test]
    fn wake_all_for_exit_sleeping_record_unlocks_without_offline_change() {
        let ops = FakeOps::new(vec![]);
        let store = FakeStore::new();
        store.set(HDD1, DiskState::Sleeping);
        let lifecycle = DiskLifecycle::new(&ops, &store);

        lifecycle.wake_all_for_exit(&[managed(1, HDD1, &[VOL_D, VOL_E])]);

        assert_eq!(ops.calls(), vec![format!("unlock:{VOL_D}"), format!("unlock:{VOL_E}")]);
        assert_eq!(store.forget_calls(), vec![HDD1.to_string()]);
    }

    #[test]
    fn wake_all_for_exit_ignores_unrecorded_and_missing_snapshot_disks() {
        // 无记录的盘不碰；快照缺席但在案的盘保留记录交下次启动恢复。
        let ops = FakeOps::new(vec![]);
        let store = FakeStore::new();
        store.set(HDD1, DiskState::Sleeping);
        store.set(GONE, DiskState::Offline);
        let lifecycle = DiskLifecycle::new(&ops, &store);

        lifecycle.wake_all_for_exit(&[managed(1, HDD1, &[VOL_D]), managed(2, "HDD2", &[VOL_E])]);

        assert_eq!(ops.calls(), vec![format!("unlock:{VOL_D}")]);
        assert_eq!(store.forget_calls(), vec![HDD1.to_string()]);
        assert!(store.entries.lock().unwrap().contains_key(GONE));
    }

    #[test]
    fn wake_all_for_exit_clear_offline_failure_skips_unlock_and_keeps_record() {
        let mut ops = FakeOps::new(vec![]);
        ops.clear_offline_failures.insert(1);
        let store = FakeStore::new();
        store.set(HDD1, DiskState::Offline);
        let lifecycle = DiskLifecycle::new(&ops, &store);

        lifecycle.wake_all_for_exit(&[managed(1, HDD1, &[VOL_D, VOL_E])]);

        assert_eq!(ops.calls(), vec!["clear-offline:1".to_string()]);
        assert!(store.forget_calls().is_empty());
    }

    #[test]
    fn wake_all_for_exit_empty_store_touches_nothing() {
        let ops = FakeOps::new(vec![(1, HDD1)]);
        let store = FakeStore::new();
        let lifecycle = DiskLifecycle::new(&ops, &store);

        lifecycle.wake_all_for_exit(&[managed(1, HDD1, &[VOL_D, VOL_E])]);

        assert!(ops.calls().is_empty());
        assert!(store.calls.lock().unwrap().is_empty());
    }

    #[derive(Default)]
    struct FakeOps {
        disks: Vec<(u32, String)>,
        calls: Mutex<Vec<String>>,
        clear_offline_failures: HashSet<u32>,
    }

    impl FakeOps {
        fn new(disks: Vec<(u32, &str)>) -> Self {
            Self {
                disks: disks
                    .into_iter()
                    .map(|(number, serial)| (number, serial.to_string()))
                    .collect(),
                ..Default::default()
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn record(&self, call: impl Into<String>) {
            self.calls.lock().unwrap().push(call.into());
        }
    }

    impl DiskDeviceOps for FakeOps {
        fn enumerate_disks(&self) -> Vec<DiskDescriptor> {
            self.disks
                .iter()
                .map(|(number, serial)| DiskDescriptor {
                    disk_number: *number,
                    bus_type: DiskBusType::Sata,
                    model: "ST1000DM010".to_string(),
                    serial_number: serial.clone(),
                    size_bytes: 1_000_000_000_000,
                })
                .collect()
        }

        fn get_seek_penalty(&self, _disk_number: u32) -> Option<bool> {
            Some(true)
        }

        fn enumerate_volumes(&self) -> Vec<VolumeDescriptor> {
            Vec::new()
        }

        fn lock_volume(&self, volume_path: &str) -> bool {
            self.record(format!("lock:{volume_path}"));
            true
        }

        fn dismount_volume(&self, volume_path: &str) -> bool {
            self.record(format!("dismount:{volume_path}"));
            true
        }

        fn unlock_volume(&self, volume_path: &str) -> bool {
            self.record(format!("unlock:{volume_path}"));
            true
        }

        fn pre_read_volume(&self, volume_path: &str) -> bool {
            self.record(format!("preread:{volume_path}"));
            true
        }

        fn flush_write_cache(&self, disk_number: u32) -> bool {
            self.record(format!("flush:{disk_number}"));
            true
        }

        fn standby_immediate(&self, disk_number: u32) -> bool {
            self.record(format!("standby:{disk_number}"));
            true
        }

        fn get_occupying_processes(&self, volume_path: &str) -> Vec<String> {
            self.record(format!("occupants:{volume_path}"));
            Vec::new()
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
            true
        }

        fn clear_disk_offline(&self, disk_number: u32) -> bool {
            self.record(format!("clear-offline:{disk_number}"));
            !self.clear_offline_failures.contains(&disk_number)
        }
    }

    struct FakeStore {
        entries: Mutex<HashMap<String, DiskState>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeStore {
        fn new() -> Self {
            Self {
                entries: Mutex::new(HashMap::new()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn set(&self, serial: &str, state: DiskState) {
            self.entries.lock().unwrap().insert(serial.to_string(), state);
        }

        fn forget_calls(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter_map(|call| call.strip_prefix("forget:").map(str::to_string))
                .collect()
        }
    }

    impl StateStore for FakeStore {
        fn record(&self, serial_number: &str, state: DiskState) -> io::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("record:{serial_number}:{state:?}"));
            self.entries
                .lock()
                .unwrap()
                .insert(serial_number.to_string(), state);
            Ok(())
        }

        fn forget(&self, serial_number: &str) -> io::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("forget:{serial_number}"));
            self.entries.lock().unwrap().remove(serial_number);
            Ok(())
        }

        fn load(&self) -> HashMap<String, DiskState> {
            self.entries.lock().unwrap().clone()
        }
    }
}
