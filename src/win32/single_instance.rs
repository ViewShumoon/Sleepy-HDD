use std::ptr::null_mut;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_INBOUND,
    ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
};

/// 默认单实例命名互斥锁名称（DESIGN.md §2.8）。
pub const DEFAULT_MUTEX_NAME: &str = r"Local\ViewShumoon.SleepyHDD.Main";

/// 默认单实例唤醒命名管道名称（DESIGN.md §2.8）。
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\SleepyHdd.Activate";

/// 管道唤醒指令载荷。
pub const WAKE_COMMAND: &[u8] = b"ACTIVATE\n";

struct SendHandle(HANDLE);

// SAFETY: Win32 kernel HANDLEs (mutex, event, named pipe) can be transferred to and waited/closed
// on another thread as long as ownership is exclusive.
unsafe impl Send for SendHandle {}

impl SendHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for SendHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an owned valid Win32 HANDLE and is closed once here.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// 单实例守卫（主实例持有互斥锁与管道监听线程，Drop 时优雅停止并释放句柄）。
pub struct SingleInstanceGuard {
    _mutex: SendHandle,
    stop_event: HANDLE,
    listener_thread: Option<JoinHandle<()>>,
}

// SAFETY: `stop_event` is only signaled via `SetEvent` and joined before `Drop` closes it.
unsafe impl Send for SingleInstanceGuard {}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.stop_event.is_null() {
            // SAFETY: `stop_event` remains valid until after `listener_thread.join()` completes.
            unsafe {
                SetEvent(self.stop_event);
            }
        }
        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }
        if !self.stop_event.is_null() {
            // SAFETY: `listener_thread` has exited, so no other thread accesses `stop_event`.
            unsafe {
                CloseHandle(self.stop_event);
            }
        }
    }
}

/// 单实例探测结果。
pub enum InstanceOutcome {
    /// 当前进程为首个实例，已启动管道监听线程。
    Primary(SingleInstanceGuard),
    /// 已有实例运行；已尝试通过命名管道发送唤醒指令，调用方应退出。
    Secondary { notified: bool },
}

pub fn format_wake_command() -> &'static [u8] {
    WAKE_COMMAND
}

pub fn is_wake_command(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    text.trim() == "ACTIVATE"
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn create_named_pipe_server(pipe_name: &str) -> Result<SendHandle, String> {
    let pipe_wide = to_wide_null(pipe_name);
    // SAFETY: `pipe_wide` is null-terminated UTF-16; returned handle is checked against INVALID_HANDLE_VALUE.
    let handle = unsafe {
        CreateNamedPipeW(
            pipe_wide.as_ptr(),
            PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            64,
            64,
            0,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        // SAFETY: `GetLastError` reads thread-local last error.
        let err = unsafe { GetLastError() };
        return Err(format!("创建单实例命名管道失败（Win32 错误 {err}）。"));
    }
    Ok(SendHandle(handle))
}

fn send_wake_over_pipe(pipe_name: &str) -> bool {
    let pipe_wide = to_wide_null(pipe_name);
    let deadline = Instant::now() + Duration::from_secs(2);

    let handle = loop {
        // SAFETY: `pipe_wide` is null-terminated UTF-16; standard client open of named pipe.
        let h = unsafe {
            CreateFileW(
                pipe_wide.as_ptr(),
                GENERIC_WRITE,
                0,
                null_mut(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE && !h.is_null() {
            break SendHandle(h);
        }

        // SAFETY: `GetLastError` reads thread-local last error.
        let err = unsafe { GetLastError() };
        if Instant::now() >= deadline {
            return false;
        }
        if err == ERROR_PIPE_BUSY {
            // SAFETY: `pipe_wide` is null-terminated UTF-16.
            unsafe {
                WaitNamedPipeW(pipe_wide.as_ptr(), 200);
            }
        } else if err == ERROR_FILE_NOT_FOUND {
            std::thread::sleep(Duration::from_millis(25));
        } else {
            return false;
        }
    };

    let cmd = format_wake_command();
    let mut written: u32 = 0;
    // SAFETY: `handle` is an open pipe handle and `cmd` stays valid for the duration of `WriteFile`.
    let write_ok = unsafe {
        WriteFile(
            handle.raw(),
            cmd.as_ptr(),
            cmd.len() as u32,
            &mut written,
            null_mut(),
        ) != 0
    };
    if write_ok {
        // SAFETY: `handle` is a valid pipe handle.
        unsafe {
            FlushFileBuffers(handle.raw());
        }
    }
    write_ok && written as usize == cmd.len()
}

/// 使用默认互斥锁与命名管道检测/通知单实例。
pub fn acquire_or_notify<F>(on_activate: F) -> Result<InstanceOutcome, String>
where
    F: Fn() + Send + Sync + 'static,
{
    acquire_or_notify_with(DEFAULT_MUTEX_NAME, DEFAULT_PIPE_NAME, on_activate)
}

/// 使用指定互斥锁与命名管道名称执行单实例仲裁；次实例向主实例发送唤醒指令。
pub fn acquire_or_notify_with<F>(
    mutex_name: &str,
    pipe_name: &str,
    on_activate: F,
) -> Result<InstanceOutcome, String>
where
    F: Fn() + Send + Sync + 'static,
{
    let mutex_wide = to_wide_null(mutex_name);
    // SAFETY: `mutex_wide` is null-terminated UTF-16.
    let mutex_raw = unsafe { CreateMutexW(null_mut(), 0, mutex_wide.as_ptr()) };
    if mutex_raw.is_null() {
        // SAFETY: reads thread-local Win32 error.
        let err = unsafe { GetLastError() };
        return Err(format!("创建单实例互斥锁失败（Win32 错误 {err}）。"));
    }
    // SAFETY: reads thread-local Win32 error immediately after `CreateMutexW`.
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let mutex_handle = SendHandle(mutex_raw);

    if already_exists {
        drop(mutex_handle);
        let notified = send_wake_over_pipe(pipe_name);
        return Ok(InstanceOutcome::Secondary { notified });
    }

    let pipe_handle = create_named_pipe_server(pipe_name)?;
    // SAFETY: creates an unnamed manual-reset event for signaling shutdown.
    let stop_event_raw = unsafe { CreateEventW(null_mut(), 1, 0, null_mut()) };
    if stop_event_raw.is_null() {
        return Err("创建单实例停止事件失败。".to_string());
    }

    // SAFETY: duplicate or share raw handle only via `stop_event_raw` which `SingleInstanceGuard`
    // closes strictly after `listener_thread.join()`.
    // Wait: to avoid double-close in `SendHandle`, let the listener thread borrow via `SendStopHandle`
    // or create a second duplicated handle; even simpler: pass a non-owning wrapper!
    let stop_for_thread = NonOwningHandle(stop_event_raw);
    let callback = Arc::new(on_activate);
    let thread = std::thread::Builder::new()
        .name("sleepy-hdd-single-instance".to_string())
        .spawn(move || {
            run_pipe_listener_non_owning(pipe_handle, stop_for_thread, callback);
        })
        .map_err(|e| {
            // SAFETY: thread failed to spawn so `SingleInstanceGuard` won't run Drop; close event now.
            unsafe {
                CloseHandle(stop_event_raw);
            }
            format!("启动单实例监听线程失败：{e}")
        })?;

    Ok(InstanceOutcome::Primary(SingleInstanceGuard {
        _mutex: mutex_handle,
        stop_event: stop_event_raw,
        listener_thread: Some(thread),
    }))
}

struct NonOwningHandle(HANDLE);
// SAFETY: `SingleInstanceGuard` guarantees `stop_event` outlives the listener thread by joining it in Drop.
unsafe impl Send for NonOwningHandle {}

fn run_pipe_listener_non_owning<F>(
    pipe: SendHandle,
    stop_event: NonOwningHandle,
    on_activate: Arc<F>,
) where
    F: Fn() + Send + Sync + 'static,
{
    // SAFETY: creates an unnamed manual-reset event.
    let io_event_raw = unsafe { CreateEventW(null_mut(), 1, 0, null_mut()) };
    if io_event_raw.is_null() {
        return;
    }
    let io_event = SendHandle(io_event_raw);
    let wait_handles = [stop_event.0, io_event.raw()];

    loop {
        // SAFETY: `io_event` is a valid event handle.
        unsafe {
            ResetEvent(io_event.raw());
        }
        // SAFETY: `OVERLAPPED` is zero-initialized as required by Win32.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = io_event.raw();

        // SAFETY: `pipe` and `overlapped` remain valid across the wait below.
        let connected_now = unsafe { ConnectNamedPipe(pipe.raw(), &mut overlapped) };
        if connected_now == 0 {
            // SAFETY: reads thread-local Win32 error.
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                // SAFETY: `wait_handles` contains two valid event handles.
                let wait = unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, INFINITE) };
                if wait == WAIT_OBJECT_0 {
                    // SAFETY: cancel pending overlapped `ConnectNamedPipe` before `overlapped` drops.
                    unsafe {
                        CancelIoEx(pipe.raw(), &overlapped);
                    }
                    break;
                } else if wait != WAIT_OBJECT_0 + 1 {
                    // SAFETY: cancel pending overlapped IO on unexpected wait failure.
                    unsafe {
                        CancelIoEx(pipe.raw(), &overlapped);
                    }
                    break;
                }
                let mut transferred = 0u32;
                // SAFETY: `pipe` and `overlapped` are valid.
                let ok = unsafe { GetOverlappedResult(pipe.raw(), &overlapped, &mut transferred, 0) };
                if ok == 0 {
                    // SAFETY: disconnect any half-open pipe state and continue.
                    unsafe {
                        DisconnectNamedPipe(pipe.raw());
                    }
                    continue;
                }
            } else if err != ERROR_PIPE_CONNECTED {
                break;
            }
        }

        // SAFETY: `io_event` is a valid event handle.
        unsafe {
            ResetEvent(io_event.raw());
        }
        // SAFETY: `OVERLAPPED` is zero-initialized.
        let mut read_overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        read_overlapped.hEvent = io_event.raw();
        let mut buf = [0u8; 64];
        let mut bytes_read = 0u32;

        // SAFETY: `buf` and `read_overlapped` remain live until `GetOverlappedResult` or `CancelIoEx`.
        let read_now = unsafe {
            ReadFile(
                pipe.raw(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut bytes_read,
                &mut read_overlapped,
            )
        };
        if read_now == 0 {
            // SAFETY: reads thread-local Win32 error.
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                // SAFETY: `wait_handles` contains two valid event handles.
                let wait = unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, INFINITE) };
                if wait == WAIT_OBJECT_0 {
                    // SAFETY: cancel pending `ReadFile` before `buf` and `read_overlapped` drop.
                    unsafe {
                        CancelIoEx(pipe.raw(), &read_overlapped);
                        DisconnectNamedPipe(pipe.raw());
                    }
                    break;
                } else if wait == WAIT_OBJECT_0 + 1 {
                    // SAFETY: completes the overlapped read.
                    let _ = unsafe {
                        GetOverlappedResult(pipe.raw(), &read_overlapped, &mut bytes_read, 0)
                    };
                }
            }
        }

        if bytes_read > 0 && is_wake_command(&buf[..bytes_read as usize]) {
            on_activate();
        }

        // SAFETY: disconnects client so the pipe can accept the next connection.
        unsafe {
            DisconnectNamedPipe(pipe.raw());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn secondary_instance_wakes_primary_via_named_pipe() {
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mutex_name = format!(r"Local\SleepyHddTestMutex_{pid}_{nanos}");
        let pipe_name = format!(r"\\.\pipe\SleepyHddTestPipe_{pid}_{nanos}");

        let activations = Arc::new(AtomicUsize::new(0));
        let activations_clone = Arc::clone(&activations);

        let primary = match acquire_or_notify_with(&mutex_name, &pipe_name, move || {
            activations_clone.fetch_add(1, Ordering::SeqCst);
        })
        .expect("primary acquire should succeed")
        {
            InstanceOutcome::Primary(guard) => guard,
            InstanceOutcome::Secondary { .. } => panic!("first acquire must be Primary"),
        };

        let secondary = acquire_or_notify_with(&mutex_name, &pipe_name, || {
            panic!("secondary should not invoke its own callback");
        })
        .expect("secondary acquire should succeed");

        match secondary {
            InstanceOutcome::Secondary { notified } => {
                assert!(notified, "secondary must notify primary via pipe");
            }
            InstanceOutcome::Primary(_) => panic!("second acquire must be Secondary"),
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while activations.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(activations.load(Ordering::SeqCst), 1);

        drop(primary);

        // After primary guard is dropped, a subsequent caller becomes Primary again.
        let reacquired = acquire_or_notify_with(&mutex_name, &pipe_name, || {})
            .expect("reacquire after drop should succeed");
        match reacquired {
            InstanceOutcome::Primary(guard) => drop(guard),
            InstanceOutcome::Secondary { .. } => {
                panic!("must become Primary after previous guard dropped")
            }
        }
    }

    #[test]
    fn wake_command_parser_accepts_trimmed_activate_command() {
        assert!(is_wake_command(b"ACTIVATE\n"));
        assert!(is_wake_command(b"ACTIVATE\r\n"));
        assert!(!is_wake_command(b"PING\n"));
        assert!(!is_wake_command(b""));
    }
}
