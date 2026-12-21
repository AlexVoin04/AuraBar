use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

use tracing::{info, warn};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT,
    CTRL_SHUTDOWN_EVENT,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_BACK,
};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABM_GETSTATE, ABM_SETSTATE, ABS_AUTOHIDE, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, PostMessageW, PostThreadMessageW, SetWindowPos, ShowWindow,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_SHOW,
    WM_CLOSE, WM_QUIT,
};

pub const EMERGENCY_HOTKEY_ID: i32 = 0xA0BA;

const UNSET_APPBAR_STATE: u32 = u32::MAX;
const MAX_TASKBAR_WINDOWS: usize = 16;

static TASKBAR_HIDDEN: AtomicBool = AtomicBool::new(false);
static RELEASE_WORK_AREA: AtomicBool = AtomicBool::new(false);
static ORIGINAL_APPBAR_STATE: AtomicU32 = AtomicU32::new(UNSET_APPBAR_STATE);
static COORDINATOR_HWND: AtomicIsize = AtomicIsize::new(0);
static MAIN_THREAD_ID: AtomicU32 = AtomicU32::new(0);

/// Allocation-free collection of `Shell_TrayWnd` and all `Shell_SecondaryTrayWnd` handles.
fn collect_native_taskbars() -> ([HWND; MAX_TASKBAR_WINDOWS], usize) {
    let mut handles = [HWND::default(); MAX_TASKBAR_WINDOWS];
    let mut count = 0usize;

    unsafe {
        if let Ok(primary) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) {
            if !primary.is_invalid() && count < MAX_TASKBAR_WINDOWS {
                handles[count] = primary;
                count += 1;
            }
        }

        let mut prev: Option<HWND> = None;
        while count < MAX_TASKBAR_WINDOWS {
            match FindWindowExW(None, prev, w!("Shell_SecondaryTrayWnd"), PCWSTR::null()) {
                Ok(hwnd) if !hwnd.is_invalid() => {
                    handles[count] = hwnd;
                    count += 1;
                    prev = Some(hwnd);
                }
                _ => break,
            }
        }
    }

    (handles, count)
}

fn primary_taskbar_hwnd() -> Option<HWND> {
    unsafe {
        FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null())
            .ok()
            .filter(|h| !h.is_invalid())
    }
}

fn set_appbar_autohide_if_needed() {
    let Some(tray) = primary_taskbar_hwnd() else {
        return;
    };

    let mut abd = APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        hWnd: tray,
        ..Default::default()
    };

    let current = unsafe { SHAppBarMessage(ABM_GETSTATE, &mut abd) } as u32;
    // Save the real initial state only once so TaskbarCreated re-hiding never overwrites it.
    let _ = ORIGINAL_APPBAR_STATE.compare_exchange(
        UNSET_APPBAR_STATE,
        current,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );

    if (current & ABS_AUTOHIDE) == 0 {
        abd.lParam = LPARAM((current | ABS_AUTOHIDE) as isize);
        unsafe {
            let _ = SHAppBarMessage(ABM_SETSTATE, &mut abd);
        }
    }
}

fn hide_native_taskbar(release_work_area: bool) {
    RELEASE_WORK_AREA.store(release_work_area, Ordering::SeqCst);

    if release_work_area {
        set_appbar_autohide_if_needed();
    }

    // Mark hidden BEFORE calling ShowWindow so even a mid-loop panic restores everything.
    TASKBAR_HIDDEN.store(true, Ordering::SeqCst);

    let (handles, count) = collect_native_taskbars();
    for &hwnd in &handles[..count] {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    info!(count, release_work_area, "Hidden native Windows taskbars");
}

/// Re-hides native taskbars after `TaskbarCreated` or `WM_DISPLAYCHANGE` without overwriting
/// the saved initial `ABM_GETSTATE`.
pub fn rehide_native_taskbar_if_active() {
    if !TASKBAR_HIDDEN.load(Ordering::SeqCst) {
        return;
    }

    if RELEASE_WORK_AREA.load(Ordering::SeqCst) {
        set_appbar_autohide_if_needed();
    }

    let (handles, count) = collect_native_taskbars();
    for &hwnd in &handles[..count] {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn restore_native_taskbars_inner(restore_appbar_state: bool) {
    let (handles, count) = collect_native_taskbars();
    for &hwnd in &handles[..count] {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    if restore_appbar_state {
        let orig = ORIGINAL_APPBAR_STATE.swap(UNSET_APPBAR_STATE, Ordering::SeqCst);
        if orig != UNSET_APPBAR_STATE {
            if let Some(tray) = primary_taskbar_hwnd() {
                let mut abd = APPBARDATA {
                    cbSize: size_of::<APPBARDATA>() as u32,
                    hWnd: tray,
                    lParam: LPARAM(orig as isize),
                    ..Default::default()
                };
                unsafe {
                    let _ = SHAppBarMessage(ABM_SETSTATE, &mut abd);
                }
            }
        }
    }
}

/// Idempotent, allocation-free emergency restoration safe to invoke from panic hooks,
/// console signal handlers, `WM_QUERYENDSESSION`, `WM_ENDSESSION`, and `Drop`.
pub fn restore_native_taskbar_emergency() {
    if TASKBAR_HIDDEN.swap(false, Ordering::SeqCst) {
        RELEASE_WORK_AREA.store(false, Ordering::SeqCst);
        restore_native_taskbars_inner(true);
    }
}

/// Unconditionally shows native Windows taskbars (used by the `--restore` CLI recovery command).
pub fn restore_native_taskbar_force() {
    TASKBAR_HIDDEN.store(false, Ordering::SeqCst);
    RELEASE_WORK_AREA.store(false, Ordering::SeqCst);
    restore_native_taskbars_inner(true);
}

/// RAII guard that restores the native Windows taskbar on drop.
pub struct NativeTaskbarGuard {
    active: bool,
}

impl NativeTaskbarGuard {
    pub fn acquire(hide: bool, release_work_area: bool) -> Self {
        if hide {
            hide_native_taskbar(release_work_area);
        } else {
            info!("Leaving native Windows taskbar visible");
        }
        Self { active: hide }
    }
}

impl Drop for NativeTaskbarGuard {
    fn drop(&mut self) {
        if self.active {
            restore_native_taskbar_emergency();
            info!("Restored native Windows taskbars on exit");
        }
    }
}

pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        restore_native_taskbar_emergency();
        eprintln!("[AuraBar failsafe] Panic detected — native Windows taskbar restored.");
        previous(panic_info);
    }));
}

pub fn set_coordinator_hwnd(hwnd: HWND) {
    COORDINATOR_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
}

pub fn clear_coordinator_hwnd() {
    COORDINATOR_HWND.store(0, Ordering::SeqCst);
}

pub fn install_console_ctrl_handler() -> windows::core::Result<()> {
    let tid = unsafe { GetCurrentThreadId() };
    MAIN_THREAD_ID.store(tid, Ordering::SeqCst);
    unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) }
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT
        | CTRL_SHUTDOWN_EVENT => {
            restore_native_taskbar_emergency();
            let raw_hwnd = COORDINATOR_HWND.load(Ordering::SeqCst);
            if raw_hwnd != 0 {
                let hwnd = HWND(raw_hwnd as *mut _);
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            } else {
                let tid = MAIN_THREAD_ID.load(Ordering::SeqCst);
                if tid != 0 {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            BOOL(1)
        }
        _ => BOOL(0),
    }
}

/// Registers the global failsafe shortcut `Ctrl + Alt + Shift + Backspace`.
pub fn register_emergency_hotkey(hwnd: HWND) -> windows::core::Result<()> {
    let mods = MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT;
    let res = unsafe { RegisterHotKey(Some(hwnd), EMERGENCY_HOTKEY_ID, mods, VK_BACK.0 as u32) };
    if res.is_ok() {
        info!("Registered emergency hotkey: Ctrl+Alt+Shift+Backspace");
    } else {
        warn!("Failed to register emergency hotkey Ctrl+Alt+Shift+Backspace");
    }
    res
}

pub fn unregister_emergency_hotkey(hwnd: HWND) {
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), EMERGENCY_HOTKEY_ID);
    }
}
