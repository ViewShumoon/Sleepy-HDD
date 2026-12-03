//! 磁盘离线属性（DESIGN.md §2.4–2.5；ADR-0002 修订：IOCTL 优先，
//! 失败回退 `diskpart /s`，兼容 Win11 build 26300 上 `disk.sys` 拒绝
//! `IOCTL_DISK_GET/SET_DISK_ATTRIBUTES` 的情况）。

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
    let payload = SET_DISK_ATTRIBUTES {
        Version: 0,
        Persist: false,
        Reserved1: [0; 3],
        Attributes: attributes,
        AttributesMask: DISK_ATTRIBUTE_OFFLINE,
        Reserved2: [0; 4],
    };
    let mut bytes_returned = 0u32;
    // SAFETY: 结构体与 SDK `ntdddisk.h` 一致，只改动掩码内的 OFFLINE 位。
    unsafe {
        DeviceIoControl(
            handle.raw(),
            IOCTL_DISK_SET_DISK_ATTRIBUTES,
            (&raw const payload).cast(),
            std::mem::size_of::<SET_DISK_ATTRIBUTES>() as u32,
            null_mut(),
            0,
            &mut bytes_returned,
            null_mut(),
        ) != 0
    }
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
    fn offline_bit_toggle_is_local_to_offline_attribute() {
        // 只翻转 OFFLINE 位，保留 NO_DEFAULT_DRIVE_LETTER 等其余属性位。
        let current: u64 = DISK_ATTRIBUTE_OFFLINE | 0x08;
        let cleared = current & !DISK_ATTRIBUTE_OFFLINE;
        assert_eq!(cleared, 0x08);
        let reasserted = cleared | DISK_ATTRIBUTE_OFFLINE;
        assert_eq!(reasserted, current);
    }
}
