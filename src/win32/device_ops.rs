//! `core::devices::DiskDeviceOps` 的 Windows 实现（DESIGN.md §3：唯一设备 I/O 缝隙）。

use crate::core::devices::{DiskDescriptor, DiskDeviceOps, VolumeDescriptor};

use super::{
    ata_pass_through, disk_attributes, restart_manager, storage_query, volume_ops,
    volume_ops::VolumeLocks,
};

/// 真机设备操作实现：全部 `unsafe` 与 `DeviceIoControl` 收敛于 `src/win32/` 各子模块。
#[derive(Default)]
pub struct Win32DiskDeviceOps {
    locks: VolumeLocks,
}

impl Win32DiskDeviceOps {
    pub fn new() -> Self {
        Self::default()
    }
}

impl DiskDeviceOps for Win32DiskDeviceOps {
    fn enumerate_disks(&self) -> Vec<DiskDescriptor> {
        storage_query::enumerate_disks()
    }

    fn get_seek_penalty(&self, disk_number: u32) -> Option<bool> {
        storage_query::get_seek_penalty(disk_number)
    }

    fn enumerate_volumes(&self) -> Vec<VolumeDescriptor> {
        volume_ops::enumerate_volumes()
    }

    fn lock_volume(&self, volume_path: &str) -> bool {
        self.locks.lock(volume_path)
    }

    fn dismount_volume(&self, volume_path: &str) -> bool {
        self.locks.dismount(volume_path)
    }

    fn unlock_volume(&self, volume_path: &str) -> bool {
        self.locks.unlock(volume_path)
    }

    fn pre_read_volume(&self, volume_path: &str) -> bool {
        volume_ops::pre_read_volume(volume_path)
    }

    fn flush_write_cache(&self, disk_number: u32) -> bool {
        ata_pass_through::flush_write_cache(disk_number)
    }

    fn standby_immediate(&self, disk_number: u32) -> bool {
        ata_pass_through::standby_immediate(disk_number)
    }

    fn get_occupying_processes(&self, volume_path: &str) -> Vec<String> {
        restart_manager::get_occupying_processes(volume_path)
    }

    fn get_boot_system_drive_letters(&self) -> Vec<String> {
        storage_query::boot_system_drive_letters()
    }

    fn get_pagefile_paths(&self) -> Vec<String> {
        storage_query::pagefile_paths()
    }

    fn is_dynamic_or_spaces_member(&self, disk_number: u32) -> bool {
        storage_query::is_dynamic_or_spaces_member(disk_number)
    }

    fn probe_ata_pass_through(&self, disk_number: u32) -> bool {
        ata_pass_through::probe_ata_pass_through(disk_number)
    }

    fn set_disk_offline(&self, disk_number: u32) -> bool {
        disk_attributes::set_disk_offline(disk_number)
    }

    fn clear_disk_offline(&self, disk_number: u32) -> bool {
        disk_attributes::clear_disk_offline(disk_number)
    }
}

impl Drop for Win32DiskDeviceOps {
    fn drop(&mut self) {
        // 进程内丢弃实现时释放全部锁句柄（关闭句柄即隐式解锁，DESIGN.md §2.5）。
        self.locks.release_all();
    }
}

/// 编译期断言：`Win32DiskDeviceOps` 满足 trait 的 `Send + Sync` 要求。
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Win32DiskDeviceOps>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_disk_device_ops_constructs_and_is_send_sync() {
        let ops = Win32DiskDeviceOps::new();
        fn lock_via_trait_object(obj: &dyn DiskDeviceOps, path: &str) -> bool {
            obj.lock_volume(path)
        }
        // 不存在的卷路径：CreateFileW 立即失败 → 锁卷返回 false，不持句柄。
        assert!(!lock_via_trait_object(&ops, r"\\?\Volume{absent-on-this-machine}\"));
        assert_eq!(ops.locks.held_count(), 0);
    }

    #[test]
    fn enumerate_disks_returns_without_panicking_on_live_system() {
        // 真机冒烟：只读查询（desiredAccess=0），非提权进程也允许元数据 IOCTL。
        let ops = Win32DiskDeviceOps::new();
        let disks = ops.enumerate_disks();
        for disk in &disks {
            assert!(!disk.model.contains('\0'));
            assert!(!disk.serial_number.contains('\0'));
        }
    }
}
