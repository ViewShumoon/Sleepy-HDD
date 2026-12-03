use std::sync::Arc;

/// 磁盘总线类型，取值镜像 Windows `STORAGE_BUS_TYPE`（0..=20）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum DiskBusType {
    Unknown = 0,
    Scsi = 1,
    Atapi = 2,
    Ata = 3,
    Ieee1394 = 4,
    Ssa = 5,
    Fibre = 6,
    Usb = 7,
    Raid = 8,
    IScsi = 9,
    Sas = 10,
    Sata = 11,
    Sd = 12,
    Mmc = 13,
    Virtual = 14,
    FileBackedVirtual = 15,
    Spaces = 16,
    Nvme = 17,
    Scm = 18,
    Ufs = 19,
    NvmeOf = 20,
}

impl DiskBusType {
    /// 从 Windows `STORAGE_BUS_TYPE` 原始数值转换；未定义值回退为 `Unknown`。
    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            0 => Self::Unknown,
            1 => Self::Scsi,
            2 => Self::Atapi,
            3 => Self::Ata,
            4 => Self::Ieee1394,
            5 => Self::Ssa,
            6 => Self::Fibre,
            7 => Self::Usb,
            8 => Self::Raid,
            9 => Self::IScsi,
            10 => Self::Sas,
            11 => Self::Sata,
            12 => Self::Sd,
            13 => Self::Mmc,
            14 => Self::Virtual,
            15 => Self::FileBackedVirtual,
            16 => Self::Spaces,
            17 => Self::Nvme,
            18 => Self::Scm,
            19 => Self::Ufs,
            20 => Self::NvmeOf,
            _ => Self::Unknown,
        }
    }
}

/// 物理磁盘的原始描述，由设备层枚举产生，不含可操作的判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskDescriptor {
    /// 物理盘编号（`PhysicalDriveN` 的 `N`）。
    pub disk_number: u32,
    /// 总线类型。
    pub bus_type: DiskBusType,
    /// 型号字符串（来自 `STORAGE_DEVICE_DESCRIPTOR`，已去除首尾空白）。
    pub model: String,
    /// 序列号字符串。
    pub serial_number: String,
    /// 磁盘总字节数。
    pub size_bytes: u64,
}

/// 卷的原始描述，由设备层枚举产生。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeDescriptor {
    /// 卷路径，形如 `\\?\Volume{guid}\`。
    pub volume_path: String,
    /// 所在物理盘编号；无法确定时为 `None`。
    pub disk_number: Option<u32>,
    /// 挂载的盘符（如 `"D"`）；未挂载盘符时为 `None`。
    pub drive_letter: Option<String>,
    /// 卷标。
    pub label: Option<String>,
    /// 卷总字节数。
    pub total_bytes: Option<u64>,
    /// 卷可用字节数。
    pub free_bytes: Option<u64>,
}

/// 设备访问缝隙：Core 经此 trait 获取与操作磁盘及卷，由 `win32` 层实现、测试以 fake 替换。
pub trait DiskDeviceOps: Send + Sync {
    /// 1. 枚举系统中当前存在的物理磁盘。
    fn enumerate_disks(&self) -> Vec<DiskDescriptor>;

    /// 2. 查询指定物理盘是否产生寻道惩罚：`Some(true)` = 机械盘，`Some(false)` = 固态，`None` = 无法判定。
    fn get_seek_penalty(&self, disk_number: u32) -> Option<bool>;

    /// 3. 枚举系统中当前存在的卷。
    fn enumerate_volumes(&self) -> Vec<VolumeDescriptor>;

    /// 4. 锁定卷（`FSCTL_LOCK_VOLUME`）：实现内部同步重试约 3 秒；成功后须保持锁直至 `unlock_volume`。
    fn lock_volume(&self, volume_path: &str) -> bool;

    /// 5. 卸载已锁定的卷（`FSCTL_DISMOUNT_VOLUME`）；卷必须已被 `lock_volume` 锁定。
    fn dismount_volume(&self, volume_path: &str) -> bool;

    /// 6. 解锁卷（`FSCTL_UNLOCK_VOLUME`）并释放锁句柄；对未锁定的卷为无害空操作。
    fn unlock_volume(&self, volume_path: &str) -> bool;

    /// 7. 唤醒后的轻量预读：打开卷句柄读开头少量字节触发起转；尽力而为，失败返回 `false`。
    fn pre_read_volume(&self, volume_path: &str) -> bool;

    /// 8. 经 ATA pass-through 向物理盘发送 `CACHE FLUSH EXT` (`0xE7`)，同步等待完成。
    fn flush_write_cache(&self, disk_number: u32) -> bool;

    /// 9. 经 ATA pass-through 向物理盘发送 `STANDBY IMMEDIATE` (`0xE0`) 使其停转；绝不发送 `SLEEP` (`0xE6`)。
    fn standby_immediate(&self, disk_number: u32) -> bool;

    /// 10. 用 Restart Manager 列出正占用该卷的进程名；无法获取时返回空列表。
    fn get_occupying_processes(&self, volume_path: &str) -> Vec<String>;

    /// 11. 承载启动/系统目录的卷所在盘符（如 `["C"]`），用于受限判定。
    fn get_boot_system_drive_letters(&self) -> Vec<String>;

    /// 12. 系统配置的页面文件路径（已展开环境变量，如 `["C:\\pagefile.sys"]`），用于受限判定。
    fn get_pagefile_paths(&self) -> Vec<String>;

    /// 13. 指定物理盘是否为动态盘或 Storage Spaces 成员，用于受限判定。
    fn is_dynamic_or_spaces_member(&self, disk_number: u32) -> bool;

    /// 14. 对指定物理盘试探 ATA pass-through（`IDENTIFY DEVICE`）：`true` = 可用，`false` = 不可用。
    fn probe_ata_pass_through(&self, disk_number: u32) -> bool;

    /// 15. 置 `DISK_ATTRIBUTE_OFFLINE`（IOCTL 优先，失败回退 diskpart）。
    fn set_disk_offline(&self, disk_number: u32) -> bool;

    /// 16. 清除指定物理盘的 `DISK_ATTRIBUTE_OFFLINE`（IOCTL 优先，回退 diskpart online）。
    fn clear_disk_offline(&self, disk_number: u32) -> bool;
}

impl<T: DiskDeviceOps + ?Sized> DiskDeviceOps for &T {
    fn enumerate_disks(&self) -> Vec<DiskDescriptor> {
        (**self).enumerate_disks()
    }
    fn get_seek_penalty(&self, disk_number: u32) -> Option<bool> {
        (**self).get_seek_penalty(disk_number)
    }
    fn enumerate_volumes(&self) -> Vec<VolumeDescriptor> {
        (**self).enumerate_volumes()
    }
    fn lock_volume(&self, volume_path: &str) -> bool {
        (**self).lock_volume(volume_path)
    }
    fn dismount_volume(&self, volume_path: &str) -> bool {
        (**self).dismount_volume(volume_path)
    }
    fn unlock_volume(&self, volume_path: &str) -> bool {
        (**self).unlock_volume(volume_path)
    }
    fn pre_read_volume(&self, volume_path: &str) -> bool {
        (**self).pre_read_volume(volume_path)
    }
    fn flush_write_cache(&self, disk_number: u32) -> bool {
        (**self).flush_write_cache(disk_number)
    }
    fn standby_immediate(&self, disk_number: u32) -> bool {
        (**self).standby_immediate(disk_number)
    }
    fn get_occupying_processes(&self, volume_path: &str) -> Vec<String> {
        (**self).get_occupying_processes(volume_path)
    }
    fn get_boot_system_drive_letters(&self) -> Vec<String> {
        (**self).get_boot_system_drive_letters()
    }
    fn get_pagefile_paths(&self) -> Vec<String> {
        (**self).get_pagefile_paths()
    }
    fn is_dynamic_or_spaces_member(&self, disk_number: u32) -> bool {
        (**self).is_dynamic_or_spaces_member(disk_number)
    }
    fn probe_ata_pass_through(&self, disk_number: u32) -> bool {
        (**self).probe_ata_pass_through(disk_number)
    }
    fn set_disk_offline(&self, disk_number: u32) -> bool {
        (**self).set_disk_offline(disk_number)
    }
    fn clear_disk_offline(&self, disk_number: u32) -> bool {
        (**self).clear_disk_offline(disk_number)
    }
}

impl<T: DiskDeviceOps + ?Sized> DiskDeviceOps for Arc<T> {
    fn enumerate_disks(&self) -> Vec<DiskDescriptor> {
        (**self).enumerate_disks()
    }
    fn get_seek_penalty(&self, disk_number: u32) -> Option<bool> {
        (**self).get_seek_penalty(disk_number)
    }
    fn enumerate_volumes(&self) -> Vec<VolumeDescriptor> {
        (**self).enumerate_volumes()
    }
    fn lock_volume(&self, volume_path: &str) -> bool {
        (**self).lock_volume(volume_path)
    }
    fn dismount_volume(&self, volume_path: &str) -> bool {
        (**self).dismount_volume(volume_path)
    }
    fn unlock_volume(&self, volume_path: &str) -> bool {
        (**self).unlock_volume(volume_path)
    }
    fn pre_read_volume(&self, volume_path: &str) -> bool {
        (**self).pre_read_volume(volume_path)
    }
    fn flush_write_cache(&self, disk_number: u32) -> bool {
        (**self).flush_write_cache(disk_number)
    }
    fn standby_immediate(&self, disk_number: u32) -> bool {
        (**self).standby_immediate(disk_number)
    }
    fn get_occupying_processes(&self, volume_path: &str) -> Vec<String> {
        (**self).get_occupying_processes(volume_path)
    }
    fn get_boot_system_drive_letters(&self) -> Vec<String> {
        (**self).get_boot_system_drive_letters()
    }
    fn get_pagefile_paths(&self) -> Vec<String> {
        (**self).get_pagefile_paths()
    }
    fn is_dynamic_or_spaces_member(&self, disk_number: u32) -> bool {
        (**self).is_dynamic_or_spaces_member(disk_number)
    }
    fn probe_ata_pass_through(&self, disk_number: u32) -> bool {
        (**self).probe_ata_pass_through(disk_number)
    }
    fn set_disk_offline(&self, disk_number: u32) -> bool {
        (**self).set_disk_offline(disk_number)
    }
    fn clear_disk_offline(&self, disk_number: u32) -> bool {
        (**self).clear_disk_offline(disk_number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_bus_type_maps_all_windows_storage_bus_types() {
        let expected = [
            (0, DiskBusType::Unknown),
            (1, DiskBusType::Scsi),
            (2, DiskBusType::Atapi),
            (3, DiskBusType::Ata),
            (4, DiskBusType::Ieee1394),
            (5, DiskBusType::Ssa),
            (6, DiskBusType::Fibre),
            (7, DiskBusType::Usb),
            (8, DiskBusType::Raid),
            (9, DiskBusType::IScsi),
            (10, DiskBusType::Sas),
            (11, DiskBusType::Sata),
            (12, DiskBusType::Sd),
            (13, DiskBusType::Mmc),
            (14, DiskBusType::Virtual),
            (15, DiskBusType::FileBackedVirtual),
            (16, DiskBusType::Spaces),
            (17, DiskBusType::Nvme),
            (18, DiskBusType::Scm),
            (19, DiskBusType::Ufs),
            (20, DiskBusType::NvmeOf),
        ];
        for (raw, bus) in expected {
            assert_eq!(DiskBusType::from_raw(raw), bus);
            assert_eq!(bus as u32, raw);
        }
        assert_eq!(DiskBusType::from_raw(21), DiskBusType::Unknown);
        assert_eq!(DiskBusType::from_raw(u32::MAX), DiskBusType::Unknown);
    }
}
