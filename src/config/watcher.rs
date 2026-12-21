use std::path::Path;
use std::thread::{self, JoinHandle};

use tracing::{debug, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, LPARAM, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
};
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::win32::{to_wide_null, WM_APP_CONFIG_RELOADED};

const DEBOUNCE_MS: u32 = 150;

#[derive(Clone, Copy)]
struct SendHandle(isize);
// SAFETY: Win32 kernel event HANDLE is safe to signal/wait across threads.
unsafe impl Send for SendHandle {}

#[derive(Clone, Copy)]
struct SendHwnd(isize);
// SAFETY: Win32 PostMessageW is explicitly documented as thread-safe for valid HWNDs.
unsafe impl Send for SendHwnd {}

/// Watches the directory containing `config.toml` using native Win32 change notifications
/// (0% CPU while idle, no polling).
pub struct ConfigWatcher {
    stop_event: HANDLE,
    thread: Option<JoinHandle<()>>,
}

impl ConfigWatcher {
    pub fn start(config_path: &Path, target_hwnd: HWND) -> Option<Self> {
        let dir = config_path.parent().filter(|p| !p.as_os_str().is_empty())?;
        let dir_wide = to_wide_null(&dir.to_string_lossy());

        // SAFETY: Creating a manual-reset unnamed event for graceful thread shutdown.
        let stop_event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(h) => h,
            Err(err) => {
                warn!(error = %err, "Failed to create config watcher stop event");
                return None;
            }
        };

        let send_stop = SendHandle(stop_event.0 as isize);
        let send_hwnd = SendHwnd(target_hwnd.0 as isize);
        let dir_display = dir.to_path_buf();

        let thread = thread::Builder::new()
            .name("aurabar-config-watch".to_string())
            .spawn(move || {
                run_watch_loop(send_stop, send_hwnd, dir_wide, &dir_display);
            });

        match thread {
            Ok(handle) => {
                debug!(dir = %dir.display(), "Started Win32 config watcher");
                Some(Self {
                    stop_event,
                    thread: Some(handle),
                })
            }
            Err(err) => {
                warn!(error = %err, "Failed to spawn config watcher thread");
                unsafe {
                    let _ = CloseHandle(stop_event);
                }
                None
            }
        }
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop_event);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        unsafe {
            let _ = CloseHandle(self.stop_event);
        }
    }
}

fn run_watch_loop(send_stop: SendHandle, send_hwnd: SendHwnd, dir_wide: Vec<u16>, dir_path: &Path) {
    let stop_event = HANDLE(send_stop.0 as *mut _);
    let target_hwnd = HWND(send_hwnd.0 as *mut _);

    let flags = FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_SIZE;

    // SAFETY: dir_wide is null-terminated UTF-16 and lives for the duration of the call.
    let change_handle = unsafe {
        match FindFirstChangeNotificationW(PCWSTR(dir_wide.as_ptr()), false, flags) {
            Ok(h) => h,
            Err(err) => {
                warn!(dir = %dir_path.display(), error = %err, "FindFirstChangeNotificationW failed");
                return;
            }
        }
    };

    let handles = [stop_event, change_handle];

    loop {
        let wait_res = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if wait_res == WAIT_OBJECT_0 {
            break;
        }
        if wait_res == WAIT_FAILED {
            warn!(dir = %dir_path.display(), "Config watcher WaitForMultipleObjects failed");
            break;
        }

        // Re-arm change notification before draining burst writes so no updates are lost.
        if let Err(err) = unsafe { FindNextChangeNotification(change_handle) } {
            warn!(error = %err, "FindNextChangeNotification failed");
            break;
        }

        // Debounce atomic write/rename bursts while remaining responsive to stop_event.
        let debounce = unsafe { WaitForSingleObject(stop_event, DEBOUNCE_MS) };
        if debounce == WAIT_OBJECT_0 {
            break;
        }
        if debounce != WAIT_TIMEOUT {
            break;
        }

        if let Err(err) = unsafe { PostMessageW(Some(target_hwnd), WM_APP_CONFIG_RELOADED, WPARAM(0), LPARAM(0)) } {
            debug!(error = %err, "Failed to post WM_APP_CONFIG_RELOADED");
            break;
        }
    }

    unsafe {
        let _ = FindCloseChangeNotification(change_handle);
    }
}
