pub mod assets;
pub mod ata_pass_through;
pub mod autostart;
pub mod device_ops;
pub mod disk_attributes;
pub mod restart_manager;
pub mod single_instance;
pub mod storage_query;
pub mod timezone;
pub mod toast;
pub mod volume_ops;

use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

use crate::core::PlatformProbe;

/// RAII 封装 Win32 `HANDLE`，释放时自动调用 `CloseHandle`。
pub(crate) struct OwnedHandle(HANDLE);

// SAFETY: Win32 file/device HANDLE values are thread-safe kernel object references and can be
// sent/shared when access is synchronized by the owning wrapper.
unsafe impl Send for OwnedHandle {}
// SAFETY: Shared references only pass the raw handle value to thread-safe Win32 file/IOCTL APIs.
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    pub(crate) fn from_raw(handle: HANDLE) -> Option<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an owned valid Win32 HANDLE and is closed once here.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn open_physical_drive(disk_number: u32, desired_access: u32) -> Option<OwnedHandle> {
    let path = format!(r"\\.\PhysicalDrive{disk_number}");
    let wide = to_wide_null(&path);
    // SAFETY: `wide` is null-terminated UTF-16; returned handle is checked against INVALID_HANDLE_VALUE.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null_mut(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    OwnedHandle::from_raw(handle)
}

/// Win32 平台实现（DESIGN.md §3：`win32` 是唯一允许 `unsafe` 的边界）。
pub struct Win32Platform;

impl PlatformProbe for Win32Platform {
    fn current_process_id(&self) -> u32 {
        // SAFETY: `GetCurrentProcessId` takes no pointers and is always safe to call.
        unsafe { GetCurrentProcessId() }
    }

    fn toast_aumid(&self) -> &'static str {
        let _ = std::marker::PhantomData::<winrt_toast_reborn::Toast>;
        "SleepyHdd"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_platform_probe_returns_expected_values() {
        let platform = Win32Platform;
        assert!(platform.current_process_id() > 0);
        assert_eq!(platform.toast_aumid(), "SleepyHdd");
    }
}
