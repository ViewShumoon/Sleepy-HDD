use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow,
    HICON, IDI_APPLICATION, LoadIconW, RegisterClassExW, UnregisterClassW, WNDCLASSEXW,
};
use winrt_toast_reborn::{Toast, ToastManager};

use crate::win32::assets::APP_ICO_BYTES;

/// 注册于 `HKCU\SOFTWARE\Classes\AppUserModelId\SleepyHdd` 的应用标识（DESIGN.md §2.8）。
pub const APP_USER_MODEL_ID: &str = "SleepyHdd";

/// Toast 与气泡通知显示名称。
pub const APP_DISPLAY_NAME: &str = "Sleepy HDD";

static BALLOON_SEQ: AtomicU32 = AtomicU32::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationSeverity {
    Info,
    Warning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryChannel {
    WinrtToast,
    ShellBalloonFallback,
}

pub trait ToastBackend: Send + Sync {
    fn show_toast(
        &self,
        aumid: &str,
        title: &str,
        body: &str,
        severity: NotificationSeverity,
    ) -> Result<(), String>;
}

pub trait BalloonBackend: Send + Sync {
    fn show_balloon(
        &self,
        title: &str,
        body: &str,
        severity: NotificationSeverity,
    ) -> Result<(), String>;
}

/// 格式化 `HKCU` 下 `AppUserModelId` 子键路径。
pub fn aumid_registry_path(aumid: &str) -> String {
    format!(r"SOFTWARE\Classes\AppUserModelId\{aumid}")
}

/// 将字符串编码为固定长度的 UTF-16 缓冲区，保证末位始终以 `0` 结尾。
pub fn copy_utf16_truncated<const N: usize>(text: &str) -> [u16; N] {
    let mut buf = [0u16; N];
    if N == 0 {
        return buf;
    }
    let max_units = N - 1;
    for (dst, unit) in buf[..max_units].iter_mut().zip(text.encode_utf16()) {
        *dst = unit;
    }
    buf
}

/// 在 `HKCU\SOFTWARE\Classes\AppUserModelId\{aumid}` 注册 DisplayName（及可选图标路径）。
pub fn register_aumid(
    aumid: &str,
    display_name: &str,
    icon_path: Option<&Path>,
) -> Result<(), String> {
    winrt_toast_reborn::register(aumid, display_name, icon_path)
        .map_err(|e| format!("注册 AUMID `{aumid}` 失败：{e}"))
}

/// 从 `HKCU\SOFTWARE\Classes\AppUserModelId\{aumid}` 注销（主要用于测试清理）。
pub fn unregister_aumid(aumid: &str) -> Result<(), String> {
    winrt_toast_reborn::unregister(aumid)
        .map_err(|e| format!("注销 AUMID `{aumid}` 失败：{e}"))
}

/// 注册默认应用 AUMID（`SleepyHdd` -> `"Sleepy HDD"`，无外部图标文件依赖）。
pub fn ensure_default_aumid_registered() -> Result<(), String> {
    register_aumid(APP_USER_MODEL_ID, APP_DISPLAY_NAME, None)
}

/// 构造 `winrt_toast_reborn::Toast` 载荷。
pub fn build_toast(title: &str, body: &str, _severity: NotificationSeverity) -> Toast {
    let mut toast = Toast::new();
    toast.text1(title).text2(body);
    toast
}

/// 原生 WinRT Toast 后端（通过 `winrt-toast-reborn` 发送）。
#[derive(Debug, Default, Clone, Copy)]
pub struct WinrtToastBackend;

impl ToastBackend for WinrtToastBackend {
    fn show_toast(
        &self,
        aumid: &str,
        title: &str,
        body: &str,
        severity: NotificationSeverity,
    ) -> Result<(), String> {
        let _ = register_aumid(aumid, APP_DISPLAY_NAME, None);
        let toast = build_toast(title, body, severity);
        ToastManager::new(aumid)
            .show(&toast)
            .map_err(|e| format!("WinRT Toast 发送失败：{e}"))
    }
}

/// 构造 `Shell_NotifyIconW` 所需的 `NOTIFYICONDATAW` 结构（公开纯构造便于单测字段）。
pub fn build_notify_icon_data(
    hwnd: HWND,
    hicon: HICON,
    id: u32,
    title: &str,
    body: &str,
    severity: NotificationSeverity,
) -> NOTIFYICONDATAW {
    // SAFETY: `NOTIFYICONDATAW` is a plain Win32 C struct; zero-init clears padding and unused fields.
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = id;
    data.uFlags = NIF_INFO | NIF_ICON | NIF_TIP;
    data.hIcon = hicon;
    data.szTip = copy_utf16_truncated::<128>(APP_DISPLAY_NAME);
    data.szInfoTitle = copy_utf16_truncated::<64>(title);
    data.szInfo = copy_utf16_truncated::<256>(body);
    data.dwInfoFlags = match severity {
        NotificationSeverity::Info => NIIF_INFO,
        NotificationSeverity::Warning => NIIF_WARNING,
    };
    data
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// SAFETY: standard Win32 window procedure callback delegating everything to `DefWindowProcW`.
unsafe extern "system" fn transient_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: forwards message to `DefWindowProcW` with identical parameters.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn load_embedded_or_default_icon() -> (HICON, bool) {
    if APP_ICO_BYTES.len() > 22 {
        let offset = u32::from_le_bytes([
            APP_ICO_BYTES[18],
            APP_ICO_BYTES[19],
            APP_ICO_BYTES[20],
            APP_ICO_BYTES[21],
        ]) as usize;
        let size = u32::from_le_bytes([
            APP_ICO_BYTES[14],
            APP_ICO_BYTES[15],
            APP_ICO_BYTES[16],
            APP_ICO_BYTES[17],
        ]) as usize;
        if offset >= 22 && offset.saturating_add(size) <= APP_ICO_BYTES.len() {
            let slice = &APP_ICO_BYTES[offset..offset + size];
            // SAFETY: `slice` points to a valid embedded ICONIMAGE payload within `APP_ICO_BYTES`.
            let icon = unsafe {
                CreateIconFromResourceEx(slice.as_ptr(), slice.len() as u32, 1, 0x0003_0000, 32, 32, 0)
            };
            if !icon.is_null() {
                return (icon, true);
            }
        }
    }
    // SAFETY: `IDI_APPLICATION` is a built-in shared icon resource; must not be destroyed.
    let fallback = unsafe { LoadIconW(null_mut(), IDI_APPLICATION) };
    (fallback, false)
}

/// 托盘气泡降级后端：在专用隐藏瞬态窗口上调用 `Shell_NotifyIconW(NIF_INFO)`。
#[derive(Debug, Default, Clone, Copy)]
pub struct ShellBalloonBackend;

impl BalloonBackend for ShellBalloonBackend {
    fn show_balloon(
        &self,
        title: &str,
        body: &str,
        severity: NotificationSeverity,
    ) -> Result<(), String> {
        let seq = BALLOON_SEQ.fetch_add(1, Ordering::Relaxed);
        let class_name = to_wide_null(&format!("SleepyHddBalloonClass_{seq}"));
        let window_title = to_wide_null(APP_DISPLAY_NAME);

        // SAFETY: `GetModuleHandleW(null)` returns the current executable's HMODULE.
        let hinstance = unsafe { GetModuleHandleW(null_mut()) };

        // SAFETY: `WNDCLASSEXW` is plain old data; zero-init + valid class name and wndproc.
        let mut wc: WNDCLASSEXW = unsafe { std::mem::zeroed() };
        wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(transient_wnd_proc);
        wc.hInstance = hinstance;
        wc.lpszClassName = class_name.as_ptr();

        // SAFETY: `wc` is valid and `class_name` stays alive across registration.
        let atom = unsafe { RegisterClassExW(&wc) };
        if atom == 0 {
            // SAFETY: reads thread-local Win32 error.
            let err = unsafe { GetLastError() };
            return Err(format!("注册瞬态气泡窗口类失败（Win32 错误 {err}）。"));
        }

        // SAFETY: creates a hidden transient top-level window for `Shell_NotifyIconW`.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                window_title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                hinstance,
                null_mut(),
            )
        };
        if hwnd.is_null() {
            // SAFETY: reads thread-local Win32 error and cleans up registered class.
            let err = unsafe {
                let e = GetLastError();
                UnregisterClassW(class_name.as_ptr(), hinstance);
                e
            };
            return Err(format!("创建瞬态气泡窗口失败（Win32 错误 {err}）。"));
        }

        let (hicon, owns_icon) = load_embedded_or_default_icon();
        let nid = build_notify_icon_data(hwnd, hicon, seq, title, body, severity);

        // SAFETY: `nid` has valid `cbSize`, `hWnd`, and NUL-terminated UTF-16 buffers.
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) != 0 };
        if added {
            // SAFETY: remove transient tray icon after Explorer receives the balloon notification.
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }

        if owns_icon && !hicon.is_null() {
            // SAFETY: `hicon` was created via `CreateIconFromResourceEx` and is no longer referenced.
            unsafe {
                DestroyIcon(hicon);
            }
        }
        // SAFETY: cleans up transient window and its temporary window class.
        unsafe {
            DestroyWindow(hwnd);
            UnregisterClassW(class_name.as_ptr(), hinstance);
        }

        if !added {
            // SAFETY: reads thread-local Win32 error.
            let err = unsafe { GetLastError() };
            return Err(format!("Shell_NotifyIconW 气泡通知发送失败（Win32 错误 {err}）。"));
        }

        Ok(())
    }
}

/// 通知发送器：优先调用 WinRT Toast，失败时自动降级为 `Shell_NotifyIconW` 托盘气泡。
pub struct ToastNotifier<T = WinrtToastBackend, B = ShellBalloonBackend> {
    aumid: String,
    toast: T,
    balloon: B,
}

impl Default for ToastNotifier<WinrtToastBackend, ShellBalloonBackend> {
    fn default() -> Self {
        Self::new()
    }
}

impl ToastNotifier<WinrtToastBackend, ShellBalloonBackend> {
    pub fn new() -> Self {
        let _ = ensure_default_aumid_registered();
        Self::with_backends(APP_USER_MODEL_ID, WinrtToastBackend, ShellBalloonBackend)
    }
}

impl<T: ToastBackend, B: BalloonBackend> ToastNotifier<T, B> {
    pub fn with_backends(aumid: impl Into<String>, toast: T, balloon: B) -> Self {
        Self {
            aumid: aumid.into(),
            toast,
            balloon,
        }
    }

    pub fn aumid(&self) -> &str {
        &self.aumid
    }

    pub fn notify(
        &self,
        title: &str,
        body: &str,
        severity: NotificationSeverity,
    ) -> Result<DeliveryChannel, String> {
        match self.toast.show_toast(&self.aumid, title, body, severity) {
            Ok(()) => Ok(DeliveryChannel::WinrtToast),
            Err(toast_err) => match self.balloon.show_balloon(title, body, severity) {
                Ok(()) => Ok(DeliveryChannel::ShellBalloonFallback),
                Err(balloon_err) => Err(format!(
                    "WinRT Toast 失败（{toast_err}）；托盘气泡降级失败（{balloon_err}）"
                )),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeToast {
        result: Result<(), String>,
        calls: Mutex<Vec<(String, String, String, NotificationSeverity)>>,
    }

    impl FakeToast {
        fn ok() -> Self {
            Self {
                result: Ok(()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn fail(msg: &str) -> Self {
            Self {
                result: Err(msg.to_string()),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl ToastBackend for FakeToast {
        fn show_toast(
            &self,
            aumid: &str,
            title: &str,
            body: &str,
            severity: NotificationSeverity,
        ) -> Result<(), String> {
            self.calls.lock().unwrap().push((
                aumid.to_string(),
                title.to_string(),
                body.to_string(),
                severity,
            ));
            self.result.clone()
        }
    }

    struct FakeBalloon {
        result: Result<(), String>,
        calls: AtomicUsize,
        last_payload: Mutex<Option<(String, String, NotificationSeverity)>>,
    }

    impl FakeBalloon {
        fn ok() -> Self {
            Self {
                result: Ok(()),
                calls: AtomicUsize::new(0),
                last_payload: Mutex::new(None),
            }
        }

        fn fail(msg: &str) -> Self {
            Self {
                result: Err(msg.to_string()),
                calls: AtomicUsize::new(0),
                last_payload: Mutex::new(None),
            }
        }
    }

    impl BalloonBackend for FakeBalloon {
        fn show_balloon(
            &self,
            title: &str,
            body: &str,
            severity: NotificationSeverity,
        ) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last_payload.lock().unwrap() =
                Some((title.to_string(), body.to_string(), severity));
            self.result.clone()
        }
    }

    #[test]
    fn aumid_registry_path_formats_hkcu_subkey() {
        assert_eq!(
            aumid_registry_path(APP_USER_MODEL_ID),
            r"SOFTWARE\Classes\AppUserModelId\SleepyHdd"
        );
    }

    #[test]
    fn register_and_unregister_test_aumid_in_hkcu() {
        let test_aumid = format!("SleepyHddTest_{}", std::process::id());
        register_aumid(&test_aumid, APP_DISPLAY_NAME, None).expect("register test AUMID");
        unregister_aumid(&test_aumid).expect("unregister test AUMID");
    }

    #[test]
    fn copy_utf16_truncated_null_terminates_and_respects_capacity() {
        let buf: [u16; 5] = copy_utf16_truncated("Sleepy");
        assert_eq!(buf[4], 0);
        assert_eq!(String::from_utf16_lossy(&buf[..4]), "Slee");

        let exact: [u16; 8] = copy_utf16_truncated("HDD");
        assert_eq!(&exact[..4], &[b'H' as u16, b'D' as u16, b'D' as u16, 0]);
    }

    #[test]
    fn build_notify_icon_data_sets_balloon_fields_and_severity_flag() {
        let nid = build_notify_icon_data(
            null_mut(),
            null_mut(),
            7,
            "磁盘操作失败",
            "卷 D: 正被占用",
            NotificationSeverity::Warning,
        );
        assert_eq!(nid.cbSize as usize, std::mem::size_of::<NOTIFYICONDATAW>());
        assert_eq!(nid.uID, 7);
        assert_eq!(nid.uFlags, NIF_INFO | NIF_ICON | NIF_TIP);
        assert_eq!(nid.dwInfoFlags, NIIF_WARNING);
        let title_end = nid.szInfoTitle.iter().position(|&c| c == 0).unwrap();
        assert_eq!(
            String::from_utf16_lossy(&nid.szInfoTitle[..title_end]),
            "磁盘操作失败"
        );
    }

    #[test]
    fn notifier_prefers_winrt_toast_and_skips_balloon_on_success() {
        let notifier =
            ToastNotifier::with_backends(APP_USER_MODEL_ID, FakeToast::ok(), FakeBalloon::ok());

        let channel = notifier
            .notify(
                "定时任务完成",
                "ST1000DM010 已按计划转入休眠。",
                NotificationSeverity::Info,
            )
            .expect("notify should succeed");

        assert_eq!(channel, DeliveryChannel::WinrtToast);
        assert_eq!(notifier.balloon.calls.load(Ordering::SeqCst), 0);
        assert_eq!(notifier.toast.calls.lock().unwrap().len(), 1);
        assert_eq!(notifier.toast.calls.lock().unwrap()[0].0, "SleepyHdd");
    }

    #[test]
    fn notifier_falls_back_to_shell_balloon_when_winrt_toast_fails() {
        let notifier = ToastNotifier::with_backends(
            APP_USER_MODEL_ID,
            FakeToast::fail("toast broker unavailable under elevation"),
            FakeBalloon::ok(),
        );

        let channel = notifier
            .notify(
                "磁盘操作失败",
                "卷 D: 正被其他程序占用，无法锁定。",
                NotificationSeverity::Warning,
            )
            .expect("fallback balloon should succeed");

        assert_eq!(channel, DeliveryChannel::ShellBalloonFallback);
        assert_eq!(notifier.balloon.calls.load(Ordering::SeqCst), 1);
        let payload = notifier
            .balloon
            .last_payload
            .lock()
            .unwrap()
            .clone()
            .unwrap();
        assert_eq!(payload.0, "磁盘操作失败");
        assert_eq!(payload.2, NotificationSeverity::Warning);
    }

    #[test]
    fn notifier_returns_combined_error_when_both_toast_and_balloon_fail() {
        let notifier = ToastNotifier::with_backends(
            APP_USER_MODEL_ID,
            FakeToast::fail("broker failed"),
            FakeBalloon::fail("tray failed"),
        );

        let err = notifier
            .notify("title", "body", NotificationSeverity::Warning)
            .expect_err("should fail when both channels fail");
        assert!(err.contains("broker failed"));
        assert!(err.contains("tray failed"));
    }
}
