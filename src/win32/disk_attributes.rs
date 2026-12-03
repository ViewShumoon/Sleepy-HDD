//! 磁盘离线属性（DESIGN.md §2.4–2.5；ADR-0002 修订：IOCTL 优先，
//! 失败回退 `diskpart /s`，兼容 Win11 build 26300 上 `disk.sys` 拒绝
//! `IOCTL_DISK_GET/SET_DISK_ATTRIBUTES` 的情况）。
//!
//! `IOCTL_DISK_SET_DISK_ATTRIBUTES` 的输入结构在不同 Windows 修订版本文档
//! 互相矛盾（Version 取值 0/1、16 字节 vs 40 字节布局），单一载荷会在部分
//! 机器上静默失败（评审 S1）。SET 因此按分级尝试链发送，全部失败才回退
//! diskpart：
//! 1. **legacy 16 字节载荷**（`DISK_ATTRIBUTES { Version=1, AccessModes=0xF,
//!    Attributes }`，字段值与 `NativeMethods.cs` 的 `DiskAttributesVersion` /
//!    `DiskAttributesAccessModes` 一致）——.NET 旧版在目标机器家族上现场验证
//!    可用的线格式，且与本模块 GET 路径已在用的 `Version: 1` 自洽，故先试；
//! 2. **SDK 40 字节载荷**（`windows-sys` 现行 `SET_DISK_ATTRIBUTES`，
//!    `Version=0` + `AttributesMask=OFFLINE`）——覆盖新驱动只接受文档版
//!    带掩码布局的情况；
//! 3. **`diskpart /s`**（VDS 机制，见 ADR-0002）。

use std::path::Path;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::System::Ioctl::{
    DISK_ATTRIBUTE_OFFLINE, GET_DISK_ATTRIBUTES, IOCTL_DISK_GET_DISK_ATTRIBUTES,
    IOCTL_DISK_SET_DISK_ATTRIBUTES, SET_DISK_ATTRIBUTES,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::open_physical_drive;

/// diskpart 回退超时（legacy-exploration.md §2.5）。
pub const DISKPART_TIMEOUT: Duration = Duration::from_secs(30);

/// legacy `DISK_ATTRIBUTES.Version`（`NativeMethods.cs` 的 `DiskAttributesVersion`）。
const LEGACY_DISK_ATTRIBUTES_VERSION: u32 = 1;

/// legacy 头部四个 ACCESS_MODE 位域全置 1（`NativeMethods.cs` 的 `DiskAttributesAccessModes`，
/// 驱动只校验 Attributes）。
const LEGACY_DISK_ATTRIBUTES_ACCESS_MODES: u32 = 0xF;

/// 旧版现场验证的 GET/SET 共享线格式（16 字节，无填充；单元测试锁定布局）。
#[repr(C)]
#[derive(Clone, Copy)]
struct LegacyDiskAttributes {
    version: u32,
    access_modes: u32,
    attributes: u64,
}

/// 生成 SET 分级尝试链的 `(名称, 载荷字节)`。纯函数：字节布局由单元测试锁定，
/// 顺序即尝试优先级（见模块头的 S1 说明）。
fn build_set_payloads(target: u64) -> Vec<(&'static str, Vec<u8>)> {
    let legacy = LegacyDiskAttributes {
        version: LEGACY_DISK_ATTRIBUTES_VERSION,
        access_modes: LEGACY_DISK_ATTRIBUTES_ACCESS_MODES,
        attributes: target,
    };
    let sdk = SET_DISK_ATTRIBUTES {
        Version: 0,
        Persist: false,
        Reserved1: [0; 3],
        Attributes: target,
        AttributesMask: DISK_ATTRIBUTE_OFFLINE,
        Reserved2: [0; 4],
    };
    vec![
        ("legacy-16b", payload_bytes(&legacy)),
        ("sdk-40b", payload_bytes(&sdk)),
    ]
}

/// 把 `#[repr(C)]` 整数线格式结构按其内存映像导出字节（Windows 即小端）。
fn payload_bytes<T>(value: &T) -> Vec<u8> {
    // SAFETY: 只以本模块的 `LegacyDiskAttributes` / SDK `SET_DISK_ATTRIBUTES`
    // 调用：两者均为 `#[repr(C)]` 纯整数结构且无尾部填充（size/offset 由单元
    // 测试断言），逐字节读出即合法线格式。
    unsafe {
        std::slice::from_raw_parts(std::ptr::from_ref(value).cast::<u8>(), std::mem::size_of::<T>())
            .to_vec()
    }
}

/// 生成 diskpart 脚本内容（`select disk N` + `offline|online disk`）。
pub fn build_diskpart_script(disk_number: u32, offline: bool) -> String {
    let verb = if offline { "offline" } else { "online" };
    format!("select disk {disk_number}\n{verb} disk\n")
}

/// diskpart 脚本文件名（legacy 命名 `SleepyHDD-disk{N}-{offline|online}.txt`）。
pub fn diskpart_script_name(disk_number: u32, offline: bool) -> String {
    let verb = if offline { "offline" } else { "online" };
    format!("SleepyHDD-disk{disk_number}-{verb}.txt")
}

/// 置 `DISK_ATTRIBUTE_OFFLINE`：IOCTL 优先，失败回退 diskpart。
pub fn set_disk_offline(disk_number: u32) -> bool {
    modify_disk_offline(disk_number, true)
}

/// 清 `DISK_ATTRIBUTE_OFFLINE`：IOCTL 优先，失败回退 diskpart。
pub fn clear_disk_offline(disk_number: u32) -> bool {
    modify_disk_offline(disk_number, false)
}

fn modify_disk_offline(disk_number: u32, offline: bool) -> bool {
    if try_ioctl_offline(disk_number, offline) {
        return true;
    }
    try_diskpart_offline(disk_number, offline)
}

fn try_ioctl_offline(disk_number: u32, offline: bool) -> bool {
    let Some(handle) = open_physical_drive(disk_number, GENERIC_READ | GENERIC_WRITE) else {
        return false;
    };
    let Some(current) = get_disk_attributes(&handle) else {
        return false;
    };
    let target = if offline {
        current | DISK_ATTRIBUTE_OFFLINE
    } else {
        current & !DISK_ATTRIBUTE_OFFLINE
    };
    if current == target {
        // 已在目标态（ADR-0006 重新断言语义下无副作用）。
        return true;
    }
    set_disk_attributes(&handle, target)
}

fn get_disk_attributes(handle: &super::OwnedHandle) -> Option<u64> {
    let mut query = GET_DISK_ATTRIBUTES {
        Version: 1,
        Reserved1: 0,
        Attributes: 0,
    };
    let mut bytes_returned = 0u32;
    // SAFETY: 输入输出为同一 16 字节 GET_DISK_ATTRIBUTES 缓冲，句柄有效。
    let ok = unsafe {
        DeviceIoControl(
            handle.raw(),
            IOCTL_DISK_GET_DISK_ATTRIBUTES,
            (&raw mut query).cast(),
            std::mem::size_of::<GET_DISK_ATTRIBUTES>() as u32,
            (&raw mut query).cast(),
            std::mem::size_of::<GET_DISK_ATTRIBUTES>() as u32,
            &mut bytes_returned,
            null_mut(),
        ) != 0
    };
    if ok { Some(query.Attributes) } else { None }
}

fn set_disk_attributes(handle: &super::OwnedHandle, attributes: u64) -> bool {
    let mut bytes_returned = 0u32;
    // 分级尝试链：legacy-16b → sdk-40b（顺序与理由见模块头）；全部失败交给
    // 上层回退 diskpart。SET 为仅输入 IOCTL，无输出缓冲。
    build_set_payloads(attributes).into_iter().any(|(_name, payload)| {
        // SAFETY: payload 为 build_set_payloads 产出的合法线格式缓冲，句柄有效。
        unsafe {
            DeviceIoControl(
                handle.raw(),
                IOCTL_DISK_SET_DISK_ATTRIBUTES,
                payload.as_ptr().cast(),
                payload.len() as u32,
                null_mut(),
                0,
                &mut bytes_returned,
                null_mut(),
            ) != 0
        }
    })
}

fn try_diskpart_offline(disk_number: u32, offline: bool) -> bool {
    let script_path = std::env::temp_dir().join(diskpart_script_name(disk_number, offline));
    if std::fs::write(&script_path, build_diskpart_script(disk_number, offline)).is_err() {
        return false;
    }
    let result = run_diskpart(&script_path, DISKPART_TIMEOUT);
    let _ = std::fs::remove_file(&script_path);
    result
}

fn run_diskpart(script_path: &Path, timeout: Duration) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = match std::process::Command::new("diskpart")
        .arg("/s")
        .arg(script_path)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diskpart_script_selects_disk_and_sets_verb() {
        assert_eq!(build_diskpart_script(3, true), "select disk 3\noffline disk\n");
        assert_eq!(build_diskpart_script(11, false), "select disk 11\nonline disk\n");
    }

    #[test]
    fn diskpart_script_name_matches_legacy_format() {
        assert_eq!(diskpart_script_name(1, true), "SleepyHDD-disk1-offline.txt");
        assert_eq!(diskpart_script_name(0, false), "SleepyHDD-disk0-online.txt");
    }

    #[test]
    fn disk_attribute_structs_match_windows_sdk_layout() {
        // GET_DISK_ATTRIBUTES { Version, Reserved1, Attributes } = 16 字节。
        assert_eq!(std::mem::size_of::<GET_DISK_ATTRIBUTES>(), 16);
        // SET_DISK_ATTRIBUTES（含 Attributes + AttributesMask + Reserved2）为 40 字节。
        assert_eq!(std::mem::size_of::<SET_DISK_ATTRIBUTES>(), 40);
        assert_eq!(DISK_ATTRIBUTE_OFFLINE, 1);
    }

    #[test]
    fn set_attribute_structs_match_wire_layouts() {
        // legacy 共享 DISK_ATTRIBUTES { Version, AccessModes, Attributes } = 16 字节、无填充。
        assert_eq!(std::mem::size_of::<LegacyDiskAttributes>(), 16);
        assert_eq!(std::mem::offset_of!(LegacyDiskAttributes, version), 0);
        assert_eq!(std::mem::offset_of!(LegacyDiskAttributes, access_modes), 4);
        assert_eq!(std::mem::offset_of!(LegacyDiskAttributes, attributes), 8);
        // SDK SET_DISK_ATTRIBUTES = 40 字节（Version@0, Persist@4, Attributes@8, Mask@16）。
        assert_eq!(std::mem::size_of::<SET_DISK_ATTRIBUTES>(), 40);
        assert_eq!(std::mem::offset_of!(SET_DISK_ATTRIBUTES, Version), 0);
        assert_eq!(std::mem::offset_of!(SET_DISK_ATTRIBUTES, Attributes), 8);
        assert_eq!(std::mem::offset_of!(SET_DISK_ATTRIBUTES, AttributesMask), 16);
        assert_eq!(std::mem::offset_of!(SET_DISK_ATTRIBUTES, Reserved2), 24);
    }

    #[test]
    fn build_set_payloads_orders_legacy_first_with_exact_wire_bytes() {
        // 非零且含 OFFLINE 位的属性值：任何一处字节错位都会在此暴露。
        let target: u64 = 0x0000_0100_0000_0209;
        let payloads = build_set_payloads(target);
        let names: Vec<&str> = payloads.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            vec!["legacy-16b", "sdk-40b"],
            "现场验证的 legacy 载荷必须先于 SDK 文档载荷尝试"
        );

        // legacy 16B：Version=1、AccessModes=0xF（u32 小端 = 0F 00 00 00）、Attributes 小端。
        let mut legacy = vec![0x01, 0x00, 0x00, 0x00, 0x0F, 0x00, 0x00, 0x00];
        legacy.extend_from_slice(&target.to_le_bytes());
        assert_eq!(payloads[0].1, legacy);

        // SDK 40B：Version=0、Persist=false、Attributes@8、AttributesMask=OFFLINE@16、其余清零。
        let mut sdk = vec![0u8; 40];
        sdk[8..16].copy_from_slice(&target.to_le_bytes());
        sdk[16..24].copy_from_slice(&DISK_ATTRIBUTE_OFFLINE.to_le_bytes());
        assert_eq!(payloads[1].1, sdk);
    }

    #[test]
    fn build_set_payloads_carries_full_target_attribute_set_unchanged() {
        // 清除 OFFLINE 位后的目标值原样进入两种载荷（读-改-写保留其余属性位）。
        let target: u64 = 0x08; // 仅 NO_DEFAULT_DRIVE_LETTER 之类其余位，OFFLINE 已清
        let payloads = build_set_payloads(target);
        assert_eq!(&payloads[0].1[8..16], &target.to_le_bytes());
        assert_eq!(&payloads[1].1[8..16], &target.to_le_bytes());
        // 掩码只圈定 OFFLINE 位。
        assert_eq!(&payloads[1].1[16..24], &DISK_ATTRIBUTE_OFFLINE.to_le_bytes());
    }

    #[test]
    fn offline_bit_toggle_is_local_to_offline_attribute() {
        // 只翻转 OFFLINE 位，保留 NO_DEFAULT_DRIVE_LETTER 等其余属性位。
        let current: u64 = DISK_ATTRIBUTE_OFFLINE | 0x08;
        let cleared = current & !DISK_ATTRIBUTE_OFFLINE;
        assert_eq!(cleared, 0x08);
        let reasserted = cleared | DISK_ATTRIBUTE_OFFLINE;
        assert_eq!(reasserted, current);
    }
}
