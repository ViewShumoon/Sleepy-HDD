pub mod assets;
pub mod autostart;
pub mod single_instance;
pub mod toast;

use windows_sys::Win32::System::Threading::GetCurrentProcessId;

use crate::core::PlatformProbe;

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
