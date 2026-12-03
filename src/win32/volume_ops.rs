//! 卷枚举与卷锁定/卸载/解锁/预读（DESIGN.md §2.3–2.5）。
//!
//! 关键坑点（legacy-exploration.md §2.4）：打开卷路径时必须剥离尾部 `\`，
//! 否则 `CreateFileW` 报 `ERROR_PATH_NOT_FOUND`；`FSCTL_LOCK_VOLUME` 每 100ms
//! 重试、总计 3000ms，成功后持锁句柄必须保持打开直至显式解锁或进程退出。

use std::collections::HashMap;
use std::ptr::null_mut;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDiskFreeSpaceExW,
    GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, GetVolumeNameForVolumeMountPointW,
    OPEN_EXISTING, ReadFile,
};
use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, FSCTL_UNLOCK_VOLUME,
    IOCTL_STORAGE_GET_DEVICE_NUMBER, STORAGE_DEVICE_NUMBER,
};

use super::OwnedHandle;
use super::storage_query::FILE_DEVICE_DISK;
use super::to_wide_null;
use crate::core::devices::VolumeDescriptor;

/// `FSCTL_LOCK_VOLUME` 重试间隔（legacy 实测 100ms）。
pub const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(100);
/// `FSCTL_LOCK_VOLUME` 总超时（DESIGN.md §2.3：约 3 秒）。
pub const LOCK_RETRY_TIMEOUT: Duration = Duration::from_millis(3000);
/// 唤醒预读字节数（1 个扇区，DESIGN.md §2.5）。
pub const PRE_READ_BYTES: usize = 512;
/// `GetVolumeNameForVolumeMountPointW` 建议缓冲长度。
pub const VOLUME_NAME_BUFFER_SIZE: usize = 64;

/// 卷路径规范化键：剥离尾部 `\` 并大小写不敏感（对齐 legacy 锁句柄字典键）。
pub fn volume_path_key(volume_path: &str) -> String {
    volume_path.trim_end_matches('\\').to_ascii_uppercase()
}

fn open_volume_handle(volume_path: &str, desired_access: u32, share: u32) -> Option<OwnedHandle> {
    let trimmed = volume_path.trim_end_matches('\\');
    let wide = to_wide_null(trimmed);
    // SAFETY: `wide` 为进程内 null 终止 UTF-16 缓冲；句柄经 OwnedHandle 校验并 RAII 关闭。
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            desired_access,
            share,
            null_mut(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    OwnedHandle::from_raw(handle)
}

fn send_volume_control(handle: &OwnedHandle, control_code: u32) -> bool {
    let mut bytes_returned = 0u32;
    // SAFETY: 这三个 FSCTL 均无输入/输出缓冲，NULL 指针与 0 长度是文档化用法。
    unsafe {
        DeviceIoControl(
            handle.raw(),
            control_code,
            null_mut(),
            0,
            null_mut(),
            0,
            &mut bytes_returned,
            null_mut(),
        ) != 0
    }
}

/// 由挂载点解析 GUID 卷路径 `\\?\Volume{guid}\`。
fn volume_name_for_mount_point(root: &str) -> Option<String> {
    let wide = to_wide_null(root);
    let mut buf = [0u16; VOLUME_NAME_BUFFER_SIZE];
    // SAFETY: 标准宽字符往返，缓冲长度按 API 约定传入。
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32)
    };
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn volume_label(root: &str) -> Option<String> {
    let wide = to_wide_null(root);
    let mut name = [0u16; 261];
    let mut serial = 0u32;
    let mut component_length = 0u32;
    let mut flags = 0u32;
    let mut fs_name = [0u16; 261];
    // SAFETY: 全部为进程内缓冲；允许输出缓冲为空指针的字段均提供了实际缓冲。
    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            name.as_mut_ptr(),
            name.len() as u32,
            &mut serial,
            &mut component_length,
            &mut flags,
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let label = String::from_utf16_lossy(&name[..end]);
    if label.is_empty() { None } else { Some(label) }
}

fn volume_sizes(root: &str) -> (Option<u64>, Option<u64>) {
    let wide = to_wide_null(root);
    let mut free_available = 0u64;
    let mut total = 0u64;
    // SAFETY: 进程内 u64 输出。
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_available,
            &mut total,
            null_mut(),
        )
    };
    if ok == 0 {
        (None, None)
    } else {
        (Some(total), Some(free_available))
    }
}

/// 打开卷并读回所在物理盘编号（`IOCTL_STORAGE_GET_DEVICE_NUMBER`）。
fn volume_disk_number(volume_path: &str) -> Option<u32> {
    let handle = open_volume_handle(volume_path, 0, FILE_SHARE_READ | FILE_SHARE_WRITE)?;
    let mut device_number = STORAGE_DEVICE_NUMBER {
        DeviceType: 0,
        DeviceNumber: 0,
        PartitionNumber: 0,
    };
    let mut bytes_returned = 0u32;
    // SAFETY: `device_number` 是零初始化的 12 字节结构缓冲。
    let ok = unsafe {
        DeviceIoControl(
            handle.raw(),
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            null_mut(),
            0,
            (&raw mut device_number).cast(),
            std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
            &mut bytes_returned,
            null_mut(),
        ) != 0
    };
    if ok && device_number.DeviceType == FILE_DEVICE_DISK {
        Some(device_number.DeviceNumber)
    } else {
        None
    }
}

/// 枚举所有可移动/固定盘符上的卷（DESIGN.md §2.1 磁盘→卷映射的卷侧）。
pub fn enumerate_volumes() -> Vec<VolumeDescriptor> {
    // SAFETY: 无参数位图查询。
    let mask = unsafe { GetLogicalDrives() };
    let mut volumes = Vec::new();
    for index in 0..26u32 {
        if mask & (1 << index) == 0 {
            continue;
        }
        let letter = char::from(b'A' + index as u8);
        let root = format!("{letter}:\\");
        let wide_root = to_wide_null(&root);
        // SAFETY: 进程内 null 终止路径。
        let drive_type = unsafe { GetDriveTypeW(wide_root.as_ptr()) };
        if drive_type != DRIVE_REMOVABLE && drive_type != DRIVE_FIXED {
            continue;
        }
        let Some(volume_path) = volume_name_for_mount_point(&root) else {
            continue;
        };
        let disk_number = volume_disk_number(&volume_path);
        let label = volume_label(&root);
        let (total_bytes, free_bytes) = volume_sizes(&root);
        volumes.push(VolumeDescriptor {
            volume_path,
            disk_number,
            drive_letter: Some(letter.to_string()),
            label,
            total_bytes,
            free_bytes,
        });
    }
    volumes
}

/// 锁句柄登记表：`volume_path_key -> 持锁句柄`（同盘串行由状态机保证，这里做内部互斥）。
#[derive(Default)]
pub struct VolumeLocks {
    held: Mutex<HashMap<String, OwnedHandle>>,
}

impl VolumeLocks {
    pub fn new() -> Self {
        Self::default()
    }

    /// 锁定卷：打开 RW 句柄并循环 `FSCTL_LOCK_VOLUME`，成功后保持句柄打开。
    pub fn lock(&self, volume_path: &str) -> bool {
        self.lock_with_retry(volume_path, LOCK_RETRY_INTERVAL, LOCK_RETRY_TIMEOUT)
    }

    fn lock_with_retry(&self, volume_path: &str, interval: Duration, timeout: Duration) -> bool {
        let key = volume_path_key(volume_path);
        if let Ok(guard) = self.held.lock()
            && guard.contains_key(&key)
        {
            return true;
        }
        let Some(handle) = open_volume_handle(
            volume_path,
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        ) else {
            return false;
        };
        let deadline = Instant::now() + timeout;
        loop {
            if send_volume_control(&handle, FSCTL_LOCK_VOLUME) {
                if let Ok(mut map) = self.held.lock() {
                    map.insert(key, handle);
                }
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(interval);
        }
    }

    /// 卸载已锁定的卷（使用持锁句柄发送 `FSCTL_DISMOUNT_VOLUME`）。
    pub fn dismount(&self, volume_path: &str) -> bool {
        let key = volume_path_key(volume_path);
        let Ok(guard) = self.held.lock() else {
            return false;
        };
        guard
            .get(&key)
            .is_some_and(|handle| send_volume_control(handle, FSCTL_DISMOUNT_VOLUME))
    }

    /// 解锁卷并关闭锁句柄；未锁定时为无害空操作返回 `true`。
    /// 关闭句柄本身即隐式释放卷锁（DESIGN.md §2.5），IOCTL 失败不影响返回。
    pub fn unlock(&self, volume_path: &str) -> bool {
        let key = volume_path_key(volume_path);
        let removed = self
            .held
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&key));
        match removed {
            Some(handle) => {
                let _ = send_volume_control(&handle, FSCTL_UNLOCK_VOLUME);
                drop(handle);
                true
            }
            None => true,
        }
    }

    /// 释放全部持锁句柄（进程退出兜底，句柄关闭即隐式解锁）。
    pub fn release_all(&self) {
        if let Ok(mut map) = self.held.lock() {
            map.clear();
        }
    }

    /// 当前持锁卷数（测试与诊断用）。
    pub fn held_count(&self) -> usize {
        self.held.lock().map_or(0, |map| map.len())
    }
}

/// 唤醒后的轻量预读：读卷首 512 字节使起转发生在点击时刻（DESIGN.md §2.5，默认开）。
pub fn pre_read_volume(volume_path: &str) -> bool {
    let Some(handle) = open_volume_handle(
        volume_path,
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
    ) else {
        return false;
    };
    let mut buffer = [0u8; PRE_READ_BYTES];
    let mut read = 0u32;
    // SAFETY: 进程内 512 字节缓冲；卷句柄有效。
    unsafe {
        ReadFile(
            handle.raw(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            &mut read,
            null_mut(),
        ) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_path_key_strips_trailing_backslashes_and_uppercases() {
        assert_eq!(
            volume_path_key(r"\\?\Volume{9c2c6b6d-0000-0000-0001-000000000000}\"),
            r"\\?\VOLUME{9C2C6B6D-0000-0000-0001-000000000000}"
        );
        // 带/不带尾部反斜杠的同一卷路径必须映射到同一键（打开句柄时剥离 `\` 的坑点）。
        assert_eq!(
            volume_path_key(r"\\?\Volume{guid}\"),
            volume_path_key(r"\\?\Volume{GUID}")
        );
        assert!(volume_path_key("").is_empty());
    }

    #[test]
    fn lock_retry_window_matches_design_spec() {
        assert_eq!(LOCK_RETRY_INTERVAL, Duration::from_millis(100));
        assert_eq!(LOCK_RETRY_TIMEOUT, Duration::from_millis(3000));
        assert_eq!(PRE_READ_BYTES, 512);
        assert_eq!(VOLUME_NAME_BUFFER_SIZE, 64);
    }

    #[test]
    fn unlock_of_unheld_volume_is_harmless_success() {
        let locks = VolumeLocks::new();
        assert!(locks.unlock(r"\\?\Volume{never-locked}\"));
        assert_eq!(locks.held_count(), 0);
    }

    #[test]
    fn dismount_requires_held_lock_handle() {
        let locks = VolumeLocks::new();
        assert!(!locks.dismount(r"\\?\Volume{not-held}\"));
    }

    #[test]
    fn release_all_empties_held_registry() {
        let locks = VolumeLocks::new();
        locks.release_all();
        assert_eq!(locks.held_count(), 0);
    }
}
