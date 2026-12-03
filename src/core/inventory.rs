use std::collections::{HashMap, HashSet};

use super::devices::{DiskBusType, DiskDescriptor, DiskDeviceOps};

/// 受限原因（GLOSSARY.md：受限 = 受管磁盘因系统原因不可被操作）。
/// 声明顺序即判定优先级：一块盘命中多个原因时，排在前面者为主因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RestrictedReason {
    /// 承载启动/系统卷。
    BootOrSystemVolume = 0,
    /// 承载页面文件。
    Pagefile = 1,
    /// 动态盘或 Storage Spaces 成员。
    DynamicOrSpacesMember = 2,
    /// ATA pass-through 试探失败（含 Intel RST/RAID 模式），无法安全发送停转命令。
    AtaPassThroughUnavailable = 3,
}

impl RestrictedReason {
    /// 界面展示用的受限原因中文说明（GLOSSARY.md / DESIGN.md）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::BootOrSystemVolume => "承载启动/系统卷",
            Self::Pagefile => "承载页面文件",
            Self::DynamicOrSpacesMember => "动态盘/Storage Spaces 成员",
            Self::AtaPassThroughUnavailable => "ATA pass-through 不可用",
        }
    }
}

/// 受管磁盘上挂载了盘符的卷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedVolume {
    /// 卷路径，形如 `\\?\Volume{guid}\`，锁定/卸载/解锁以此为标识。
    pub volume_path: String,
    /// 盘符字母（如 `"D"`）。
    pub drive_letter: String,
    /// 卷标。
    pub label: Option<String>,
    /// 卷总字节数。
    pub total_bytes: Option<u64>,
    /// 卷已用字节数。
    pub used_bytes: Option<u64>,
}

/// 判定为受管的机械硬盘及其上的卷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedDisk {
    /// 物理盘编号。
    pub disk_number: u32,
    /// 总线类型。
    pub bus_type: DiskBusType,
    /// 型号。
    pub model: String,
    /// 序列号。
    pub serial_number: String,
    /// 磁盘总字节数。
    pub size_bytes: u64,
    /// 该盘上挂载盘符的卷。
    pub volumes: Vec<ManagedVolume>,
    /// 命中的受限原因，按 `RestrictedReason` 声明顺序（即优先级）排列；
    /// 非空表示该盘可见但不可操作（受限展示态）。
    pub restricted_reasons: Vec<RestrictedReason>,
}

impl ManagedDisk {
    /// 受限展示态：存在任一受限原因。
    pub fn is_restricted(&self) -> bool {
        !self.restricted_reasons.is_empty()
    }

    /// 优先级最高的受限原因；不受限时为 `None`。
    pub fn primary_restricted_reason(&self) -> Option<RestrictedReason> {
        self.restricted_reasons.first().copied()
    }
}

/// 磁盘清单：经 `DiskDeviceOps` 缝隙枚举设备并判定受管机械盘。
pub struct DiskInventory<D> {
    device_ops: D,
}

impl<D: DiskDeviceOps> DiskInventory<D> {
    pub fn new(device_ops: D) -> Self {
        Self { device_ops }
    }

    /// 枚举受管机械硬盘（含其上的卷），按物理盘编号升序排列。
    pub fn enumerate_managed_disks(&self) -> Vec<ManagedDisk> {
        let mut volumes_by_disk = self.map_volumes_to_disks();
        let boot_system_letters: HashSet<String> = self
            .device_ops
            .get_boot_system_drive_letters()
            .into_iter()
            .map(|letter| letter.to_ascii_uppercase())
            .collect();
        let pagefile_letters: HashSet<String> = self
            .device_ops
            .get_pagefile_paths()
            .iter()
            .filter_map(|path| extract_drive_letter(path))
            .collect();

        let mut managed = Vec::new();
        for disk in self.device_ops.enumerate_disks() {
            let seek_penalty = self.device_ops.get_seek_penalty(disk.disk_number);
            if !is_managed_bus_type(disk.bus_type)
                || seek_penalty == Some(false)
                || (seek_penalty.is_none() && is_likely_ssd(&disk.model))
            {
                continue;
            }

            let volumes = volumes_by_disk
                .remove(&disk.disk_number)
                .unwrap_or_default();
            let restricted_reasons =
                self.classify_restricted(&disk, &volumes, &boot_system_letters, &pagefile_letters);

            managed.push(ManagedDisk {
                disk_number: disk.disk_number,
                bus_type: disk.bus_type,
                model: disk.model,
                serial_number: disk.serial_number,
                size_bytes: disk.size_bytes,
                volumes,
                restricted_reasons,
            });
        }

        managed.sort_by_key(|d| d.disk_number);
        managed
    }

    /// 受限判定：按 `RestrictedReason` 声明顺序（即优先级）收集全部命中原因。
    fn classify_restricted(
        &self,
        disk: &DiskDescriptor,
        volumes: &[ManagedVolume],
        boot_system_letters: &HashSet<String>,
        pagefile_letters: &HashSet<String>,
    ) -> Vec<RestrictedReason> {
        let mut reasons = Vec::new();

        if volumes
            .iter()
            .any(|v| boot_system_letters.contains(&v.drive_letter.to_ascii_uppercase()))
        {
            reasons.push(RestrictedReason::BootOrSystemVolume);
        }

        if volumes
            .iter()
            .any(|v| pagefile_letters.contains(&v.drive_letter.to_ascii_uppercase()))
        {
            reasons.push(RestrictedReason::Pagefile);
        }

        if self
            .device_ops
            .is_dynamic_or_spaces_member(disk.disk_number)
        {
            reasons.push(RestrictedReason::DynamicOrSpacesMember);
        }

        // pass-through 失败的盘（如 Intel RST/RAID 驱动拦截）无法安全发送停转命令。
        if !self.device_ops.probe_ata_pass_through(disk.disk_number) {
            reasons.push(RestrictedReason::AtaPassThroughUnavailable);
        }

        reasons
    }

    /// 把挂载了盘符且能定位物理盘的卷按盘编号归组。
    fn map_volumes_to_disks(&self) -> HashMap<u32, Vec<ManagedVolume>> {
        let mut map: HashMap<u32, Vec<ManagedVolume>> = HashMap::new();
        for volume in self.device_ops.enumerate_volumes() {
            let (Some(disk_number), Some(drive_letter)) = (volume.disk_number, volume.drive_letter)
            else {
                continue;
            };

            let used_bytes = volume
                .total_bytes
                .and_then(|total| volume.free_bytes.map(|free| total.saturating_sub(free)));

            map.entry(disk_number).or_default().push(ManagedVolume {
                volume_path: volume.volume_path,
                drive_letter,
                label: volume.label,
                total_bytes: volume.total_bytes,
                used_bytes,
            });
        }
        map
    }
}

/// 内置机械盘可能出现的总线类型；USB 等外置总线一律排除。
const fn is_managed_bus_type(bus_type: DiskBusType) -> bool {
    matches!(
        bus_type,
        DiskBusType::Ata | DiskBusType::Sata | DiskBusType::Scsi
    )
}

/// 从路径中提取盘符（如 `"D:\\pagefile.sys"` 取 `"D"`）；非盘符形式路径（如设备路径）返回 `None`。
fn extract_drive_letter(path: &str) -> Option<String> {
    let mut chars = path.chars();
    let first = chars.next()?;
    let second = chars.next()?;
    if second == ':' && first.is_ascii_alphabetic() {
        Some(first.to_ascii_uppercase().to_string())
    } else {
        None
    }
}

/// 寻道惩罚无法判定时的兜底：型号含 `"SSD"`（忽略大小写）视为固态盘。
fn is_likely_ssd(model: &str) -> bool {
    model
        .as_bytes()
        .windows(3)
        .any(|w| w.eq_ignore_ascii_case(b"SSD"))
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;
    use crate::core::devices::VolumeDescriptor;

    #[derive(Default)]
    struct FakeDiskDeviceOps {
        disks: Vec<DiskDescriptor>,
        penalties: HashMap<u32, Option<bool>>,
        volumes: Vec<VolumeDescriptor>,
        boot_system_drive_letters: Vec<String>,
        pagefile_paths: Vec<String>,
        dynamic_or_spaces_disks: HashSet<u32>,
        ata_probes: HashMap<u32, bool>,
    }

    impl DiskDeviceOps for FakeDiskDeviceOps {
        fn enumerate_disks(&self) -> Vec<DiskDescriptor> {
            self.disks.clone()
        }

        fn get_seek_penalty(&self, disk_number: u32) -> Option<bool> {
            self.penalties.get(&disk_number).copied().flatten()
        }

        fn enumerate_volumes(&self) -> Vec<VolumeDescriptor> {
            self.volumes.clone()
        }

        fn lock_volume(&self, _volume_path: &str) -> bool {
            true
        }

        fn dismount_volume(&self, _volume_path: &str) -> bool {
            true
        }

        fn unlock_volume(&self, _volume_path: &str) -> bool {
            true
        }

        fn pre_read_volume(&self, _volume_path: &str) -> bool {
            true
        }

        fn flush_write_cache(&self, _disk_number: u32) -> bool {
            true
        }

        fn standby_immediate(&self, _disk_number: u32) -> bool {
            true
        }

        fn get_occupying_processes(&self, _volume_path: &str) -> Vec<String> {
            Vec::new()
        }

        fn get_boot_system_drive_letters(&self) -> Vec<String> {
            self.boot_system_drive_letters.clone()
        }

        fn get_pagefile_paths(&self) -> Vec<String> {
            self.pagefile_paths.clone()
        }

        fn is_dynamic_or_spaces_member(&self, disk_number: u32) -> bool {
            self.dynamic_or_spaces_disks.contains(&disk_number)
        }

        fn probe_ata_pass_through(&self, disk_number: u32) -> bool {
            self.ata_probes.get(&disk_number).copied().unwrap_or(true)
        }

        fn set_disk_offline(&self, _disk_number: u32) -> bool {
            true
        }

        fn clear_disk_offline(&self, _disk_number: u32) -> bool {
            true
        }
    }

    fn descriptor(number: u32, model: &str) -> DiskDescriptor {
        DiskDescriptor {
            disk_number: number,
            bus_type: DiskBusType::Sata,
            model: model.to_string(),
            serial_number: format!("SN{number}"),
            size_bytes: 1_000_204_886_016,
        }
    }

    #[test]
    fn sata_hdd_with_seek_penalty_is_managed_with_descriptor_fields() {
        let mut fake = FakeDiskDeviceOps::default();
        fake.disks.push(DiskDescriptor {
            disk_number: 1,
            bus_type: DiskBusType::Sata,
            model: "ST1000DM010-2EP102".to_string(),
            serial_number: "ZAVR1ABC".to_string(),
            size_bytes: 1_000_204_886_016,
        });
        fake.penalties.insert(1, Some(true));

        let disks = DiskInventory::new(&fake).enumerate_managed_disks();

        assert_eq!(disks.len(), 1);
        let disk = &disks[0];
        assert_eq!(disk.disk_number, 1);
        assert_eq!(disk.bus_type, DiskBusType::Sata);
        assert_eq!(disk.model, "ST1000DM010-2EP102");
        assert_eq!(disk.serial_number, "ZAVR1ABC");
        assert_eq!(disk.size_bytes, 1_000_204_886_016);
        assert!(!disk.is_restricted());
        assert_eq!(disk.primary_restricted_reason(), None);
    }

    #[test]
    fn usb_nvme_and_atapi_disks_are_not_managed() {
        let mut fake = FakeDiskDeviceOps::default();
        fake.disks.push(DiskDescriptor {
            disk_number: 2,
            bus_type: DiskBusType::Usb,
            model: "External HDD".to_string(),
            serial_number: "USB123".to_string(),
            size_bytes: 2_000_398_934_016,
        });
        fake.disks.push(DiskDescriptor {
            disk_number: 3,
            bus_type: DiskBusType::Nvme,
            model: "Samsung SSD 990 PRO 2TB".to_string(),
            serial_number: "S6ZTNP2".to_string(),
            size_bytes: 2_000_398_934_016,
        });
        fake.disks.push(DiskDescriptor {
            disk_number: 7,
            bus_type: DiskBusType::Atapi,
            model: "HL-DT-ST DVD+RW".to_string(),
            serial_number: "ATAPI7".to_string(),
            size_bytes: 0,
        });
        fake.penalties.insert(2, Some(true));
        fake.penalties.insert(3, Some(true));
        fake.penalties.insert(7, Some(true));

        let disks = DiskInventory::new(&fake).enumerate_managed_disks();
        assert!(disks.is_empty());
    }

    #[test]
    fn sata_ssd_without_seek_penalty_is_not_managed() {
        let mut fake = FakeDiskDeviceOps::default();
        fake.disks.push(DiskDescriptor {
            disk_number: 0,
            bus_type: DiskBusType::Sata,
            model: "Samsung SSD 870 EVO 1TB".to_string(),
            serial_number: "S5X1NEO".to_string(),
            size_bytes: 1_000_204_886_016,
        });
        fake.penalties.insert(0, Some(false));

        let disks = DiskInventory::new(&fake).enumerate_managed_disks();
        assert!(disks.is_empty());
    }

    #[test]
    fn unknown_seek_penalty_uses_ssd_model_heuristic() {
        let mut fake = FakeDiskDeviceOps::default();
        fake.disks.push(DiskDescriptor {
            disk_number: 4,
            bus_type: DiskBusType::Ata,
            model: "ST1000DM010-2EP102".to_string(),
            serial_number: "W9W1ABCD".to_string(),
            size_bytes: 1_000_204_886_016,
        });
        fake.disks.push(DiskDescriptor {
            disk_number: 5,
            bus_type: DiskBusType::Sata,
            model: "Kingston SA400S37480G ssd".to_string(),
            serial_number: "50026B072345".to_string(),
            size_bytes: 480_103_981_056,
        });
        fake.penalties.insert(4, None);
        fake.penalties.insert(5, None);

        let disks = DiskInventory::new(&fake).enumerate_managed_disks();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].disk_number, 4);
        assert_eq!(disks[0].bus_type, DiskBusType::Ata);
    }

    #[test]
    fn scsi_disk_with_seek_penalty_is_managed() {
        let mut fake = FakeDiskDeviceOps::default();
        fake.disks.push(DiskDescriptor {
            disk_number: 6,
            bus_type: DiskBusType::Scsi,
            model: "ST2000DM008".to_string(),
            serial_number: "SCSI6".to_string(),
            size_bytes: 2_000_398_934_016,
        });
        fake.penalties.insert(6, Some(true));

        let disks = DiskInventory::new(&fake).enumerate_managed_disks();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].disk_number, 6);
    }

    #[test]
    fn volumes_are_mapped_to_owning_managed_disk_with_usage() {
        const TOTAL: u64 = 500_000_000_000;
        const FREE: u64 = 100_000_000_000;
        let mut fake = FakeDiskDeviceOps::default();
        fake.disks.push(descriptor(1, "ST1000DM010"));
        fake.disks.push(DiskDescriptor {
            disk_number: 2,
            bus_type: DiskBusType::Nvme,
            model: "WD SN850X".to_string(),
            serial_number: "NVME2".to_string(),
            size_bytes: 2_000_398_934_016,
        });
        fake.penalties.insert(1, Some(true));
        fake.penalties.insert(2, Some(false));
        fake.volumes.push(VolumeDescriptor {
            volume_path: r"\\?\Volume{hdd1-data}\".to_string(),
            disk_number: Some(1),
            drive_letter: Some("D".to_string()),
            label: Some("Data".to_string()),
            total_bytes: Some(TOTAL),
            free_bytes: Some(FREE),
        });
        fake.volumes.push(VolumeDescriptor {
            volume_path: r"\\?\Volume{hdd1-hidden}\".to_string(),
            disk_number: Some(1),
            drive_letter: None,
            label: None,
            total_bytes: Some(300_000_000_000),
            free_bytes: Some(290_000_000_000),
        });
        fake.volumes.push(VolumeDescriptor {
            volume_path: r"\\?\Volume{nvme-system}\".to_string(),
            disk_number: Some(2),
            drive_letter: Some("C".to_string()),
            label: Some("Windows".to_string()),
            total_bytes: Some(512_000_000_000),
            free_bytes: Some(200_000_000_000),
        });

        let disks = DiskInventory::new(&fake).enumerate_managed_disks();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].volumes.len(), 1);
        let volume = &disks[0].volumes[0];
        assert_eq!(volume.drive_letter, "D");
        assert_eq!(volume.label.as_deref(), Some("Data"));
        assert_eq!(volume.total_bytes, Some(TOTAL));
        assert_eq!(volume.used_bytes, Some(TOTAL - FREE));
    }

    #[test]
    fn no_disks_returns_empty_inventory() {
        let fake = FakeDiskDeviceOps::default();
        assert!(
            DiskInventory::new(&fake)
                .enumerate_managed_disks()
                .is_empty()
        );
    }

    #[test]
    fn disks_are_sorted_by_disk_number() {
        let mut fake = FakeDiskDeviceOps::default();
        fake.disks.push(descriptor(3, "Disk3"));
        fake.disks.push(descriptor(1, "Disk1"));
        fake.disks.push(descriptor(2, "Disk2"));
        fake.penalties.insert(1, Some(true));
        fake.penalties.insert(2, Some(true));
        fake.penalties.insert(3, Some(true));

        let disks = DiskInventory::new(&fake).enumerate_managed_disks();
        let numbers: Vec<u32> = disks.iter().map(|d| d.disk_number).collect();
        assert_eq!(numbers, vec![1, 2, 3]);
    }

    #[test]
    fn boot_and_pagefile_restricted_matching_is_case_insensitive() {
        let mut fake = FakeDiskDeviceOps::default();
        fake.disks.push(descriptor(0, "Disk0"));
        fake.disks.push(descriptor(1, "Disk1"));
        fake.disks.push(descriptor(2, "Disk2"));
        fake.penalties.insert(0, Some(true));
        fake.penalties.insert(1, Some(true));
        fake.penalties.insert(2, Some(true));
        fake.volumes.push(VolumeDescriptor {
            volume_path: r"\\?\Volume{system}\".to_string(),
            disk_number: Some(0),
            drive_letter: Some("c".to_string()),
            label: Some("Windows".to_string()),
            total_bytes: Some(200_000_000_000),
            free_bytes: Some(100_000_000_000),
        });
        fake.volumes.push(VolumeDescriptor {
            volume_path: r"\\?\Volume{data}\".to_string(),
            disk_number: Some(1),
            drive_letter: Some("d".to_string()),
            label: Some("Data".to_string()),
            total_bytes: Some(500_000_000_000),
            free_bytes: Some(400_000_000_000),
        });
        fake.volumes.push(VolumeDescriptor {
            volume_path: r"\\?\Volume{spare}\".to_string(),
            disk_number: Some(2),
            drive_letter: Some("E".to_string()),
            label: None,
            total_bytes: Some(500_000_000_000),
            free_bytes: Some(400_000_000_000),
        });
        fake.boot_system_drive_letters.push("C".to_string());
        fake.pagefile_paths.push(r"D:\pagefile.sys".to_string());
        fake.pagefile_paths
            .push(r"\Device\HarddiskVolume7\pagefile.sys".to_string());

        let disks = DiskInventory::new(&fake).enumerate_managed_disks();
        assert_eq!(disks.len(), 3);
        assert_eq!(
            disks[0].restricted_reasons,
            vec![RestrictedReason::BootOrSystemVolume]
        );
        assert_eq!(
            disks[1].restricted_reasons,
            vec![RestrictedReason::Pagefile]
        );
        assert!(disks[2].restricted_reasons.is_empty());
    }

    #[test]
    fn dynamic_and_ata_failures_are_classified_with_strict_priority() {
        let mut fake = FakeDiskDeviceOps::default();
        fake.disks.push(descriptor(0, "Disk0"));
        fake.disks.push(descriptor(1, "Disk1"));
        fake.disks.push(descriptor(2, "Disk2"));
        fake.penalties.insert(0, Some(true));
        fake.penalties.insert(1, Some(true));
        fake.penalties.insert(2, Some(true));

        fake.volumes.push(VolumeDescriptor {
            volume_path: r"\\?\Volume{all}\".to_string(),
            disk_number: Some(0),
            drive_letter: Some("C".to_string()),
            label: None,
            total_bytes: Some(200_000_000_000),
            free_bytes: Some(100_000_000_000),
        });
        fake.volumes.push(VolumeDescriptor {
            volume_path: r"\\?\Volume{data}\".to_string(),
            disk_number: Some(1),
            drive_letter: Some("D".to_string()),
            label: None,
            total_bytes: Some(500_000_000_000),
            free_bytes: Some(400_000_000_000),
        });
        fake.boot_system_drive_letters.push("C".to_string());
        fake.pagefile_paths.push(r"C:\pagefile.sys".to_string());
        fake.pagefile_paths.push(r"D:\pagefile.sys".to_string());
        fake.dynamic_or_spaces_disks.insert(0);
        fake.dynamic_or_spaces_disks.insert(2);
        fake.ata_probes.insert(0, false);
        fake.ata_probes.insert(1, false);

        let disks = DiskInventory::new(&fake).enumerate_managed_disks();
        assert_eq!(disks.len(), 3);

        assert_eq!(
            disks[0].restricted_reasons,
            vec![
                RestrictedReason::BootOrSystemVolume,
                RestrictedReason::Pagefile,
                RestrictedReason::DynamicOrSpacesMember,
                RestrictedReason::AtaPassThroughUnavailable,
            ]
        );
        assert_eq!(
            disks[0].primary_restricted_reason(),
            Some(RestrictedReason::BootOrSystemVolume)
        );

        assert_eq!(
            disks[1].restricted_reasons,
            vec![
                RestrictedReason::Pagefile,
                RestrictedReason::AtaPassThroughUnavailable,
            ]
        );
        assert_eq!(
            disks[1].primary_restricted_reason(),
            Some(RestrictedReason::Pagefile)
        );

        assert_eq!(
            disks[2].restricted_reasons,
            vec![RestrictedReason::DynamicOrSpacesMember]
        );
        assert_eq!(
            disks[2].primary_restricted_reason(),
            Some(RestrictedReason::DynamicOrSpacesMember)
        );
    }
}
