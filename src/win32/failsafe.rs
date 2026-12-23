use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU8, Ordering};

use tracing::{debug, info, warn};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, WPARAM};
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
    FindWindowExW, FindWindowW, GetLayeredWindowAttributes, GetWindowLongPtrW, IsWindow,
    IsWindowVisible, PostMessageW, PostThreadMessageW, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS,
    LWA_ALPHA, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, WM_CLOSE, WM_QUIT, WS_EX_LAYERED,
    WS_EX_TRANSPARENT,
};

pub const EMERGENCY_HOTKEY_ID: i32 = 0xA0BA;

const UNSET_APPBAR_STATE: u32 = u32::MAX;
const MAX_TASKBAR_WINDOWS: usize = 16;

static TASKBAR_HIDDEN: AtomicBool = AtomicBool::new(false);
static RELEASE_WORK_AREA: AtomicBool = AtomicBool::new(false);
static ORIGINAL_APPBAR_STATE: AtomicU32 = AtomicU32::new(UNSET_APPBAR_STATE);
static COORDINATOR_HWND: AtomicIsize = AtomicIsize::new(0);
static MAIN_THREAD_ID: AtomicU32 = AtomicU32::new(0);

static SHELL_TRAY_WAKE_ACTIVE: AtomicBool = AtomicBool::new(false);
static SHELL_TRAY_WAKE_HWND: AtomicIsize = AtomicIsize::new(0);
static SHELL_TRAY_ORIG_EXSTYLE: AtomicIsize = AtomicIsize::new(0);
static SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS: AtomicBool = AtomicBool::new(false);
static SHELL_TRAY_ORIG_COLORKEY: AtomicU32 = AtomicU32::new(0);
static SHELL_TRAY_ORIG_ALPHA: AtomicU8 = AtomicU8::new(255);
static SHELL_TRAY_ORIG_LWA_FLAGS: AtomicU32 = AtomicU32::new(0);

/// Pure helper computing the temporary extended window style used while invisibly waking
/// `Shell_TrayWnd` so it cannot receive clicks or flash visibly.
pub fn compute_wake_ex_style(orig_ex: isize) -> isize {
    orig_ex | (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize
}

/// Pure helper deciding whether `--restore` / emergency cleanup should strip `WS_EX_LAYERED`
/// and `WS_EX_TRANSPARENT` left behind with `LWA_ALPHA == 0` after an unclean exit.
pub fn should_force_strip_layered_ex_style(cur_ex: isize, lwa_flags: u32, alpha: u8) -> bool {
    ((cur_ex as u32) & WS_EX_LAYERED.0) != 0 && (lwa_flags & LWA_ALPHA.0) != 0 && alpha == 0
}

/// Pure helper removing temporary `WS_EX_LAYERED | WS_EX_TRANSPARENT` bits.
pub fn compute_stripped_layered_ex_style(cur_ex: isize) -> isize {
    cur_ex & !((WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize)
}

/// Returns `true` while `Shell_TrayWnd` is temporarily woken invisibly for tray overflow.
pub fn is_shell_tray_wake_active() -> bool {
    SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst)
}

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

/// Temporarily wakes a hidden `Shell_TrayWnd` with alpha=0 and click-through enabled so
/// Windows 11's XAML/classic tray responds to chevron invocation without any visible flash.
///
/// Returns `true` if the window is currently in the woken state (newly woken or already woken).
pub fn wake_shell_tray_invisibly() -> bool {
    let Some(tray) = primary_taskbar_hwnd() else {
        debug!("wake_shell_tray_invisibly: Shell_TrayWnd not found");
        return false;
    };
    let tray_raw = tray.0 as isize;

    if SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        if SHELL_TRAY_WAKE_HWND.load(Ordering::SeqCst) == tray_raw {
            unsafe {
                let _ = SetLayeredWindowAttributes(tray, COLORREF(0), 0, LWA_ALPHA);
                if !IsWindowVisible(tray).as_bool() {
                    let _ = ShowWindow(tray, SW_SHOWNOACTIVATE);
                }
            }
            return true;
        }
        // Explorer restarted and replaced Shell_TrayWnd; discard stale wake metadata.
        SHELL_TRAY_WAKE_ACTIVE.store(false, Ordering::SeqCst);
        SHELL_TRAY_WAKE_HWND.store(0, Ordering::SeqCst);
        SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(false, Ordering::SeqCst);
    }

    if unsafe { IsWindowVisible(tray).as_bool() } {
        return false;
    }

    let orig_ex = unsafe { GetWindowLongPtrW(tray, GWL_EXSTYLE) };
    let mut orig_ck = COLORREF(0);
    let mut orig_alpha = 255u8;
    let mut orig_flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    let had_attrs = if ((orig_ex as u32) & WS_EX_LAYERED.0) != 0 {
        unsafe {
            GetLayeredWindowAttributes(
                tray,
                Some(&mut orig_ck),
                Some(&mut orig_alpha),
                Some(&mut orig_flags),
            )
            .is_ok()
        }
    } else {
        false
    };

    // Persist metadata and active flag BEFORE mutating window styles (panic-safe).
    SHELL_TRAY_WAKE_HWND.store(tray_raw, Ordering::SeqCst);
    SHELL_TRAY_ORIG_EXSTYLE.store(orig_ex, Ordering::SeqCst);
    SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(had_attrs, Ordering::SeqCst);
    SHELL_TRAY_ORIG_COLORKEY.store(orig_ck.0, Ordering::SeqCst);
    SHELL_TRAY_ORIG_ALPHA.store(orig_alpha, Ordering::SeqCst);
    SHELL_TRAY_ORIG_LWA_FLAGS.store(orig_flags.0, Ordering::SeqCst);
    SHELL_TRAY_WAKE_ACTIVE.store(true, Ordering::SeqCst);

    let new_ex = compute_wake_ex_style(orig_ex);
    unsafe {
        let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, new_ex);
        if let Err(err) = SetLayeredWindowAttributes(tray, COLORREF(0), 0, LWA_ALPHA) {
            // Abort WITHOUT ShowWindow so the native taskbar can never flash opaque.
            let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, orig_ex);
            SHELL_TRAY_WAKE_ACTIVE.store(false, Ordering::SeqCst);
            SHELL_TRAY_WAKE_HWND.store(0, Ordering::SeqCst);
            SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(false, Ordering::SeqCst);
            warn!(
                hwnd = format_args!("0x{tray_raw:X}"),
                error = %err,
                "SetLayeredWindowAttributes failed; aborting invisible Shell_TrayWnd wake"
            );
            return false;
        }
        let _ = ShowWindow(tray, SW_SHOWNOACTIVATE);
    }

    debug!(
        hwnd = format_args!("0x{tray_raw:X}"),
        orig_ex = format_args!("0x{orig_ex:X}"),
        new_ex = format_args!("0x{new_ex:X}"),
        "Woke Shell_TrayWnd invisibly (alpha=0, SW_SHOWNOACTIVATE)"
    );
    true
}

fn restore_shell_tray_exstyle_inner(tray: HWND, force_strip_if_zero_alpha: bool) {
    if SHELL_TRAY_WAKE_ACTIVE.swap(false, Ordering::SeqCst) {
        let saved_hwnd = SHELL_TRAY_WAKE_HWND.swap(0, Ordering::SeqCst);
        let orig_ex = SHELL_TRAY_ORIG_EXSTYLE.load(Ordering::SeqCst);
        let had_attrs = SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.swap(false, Ordering::SeqCst);
        let orig_ck = SHELL_TRAY_ORIG_COLORKEY.load(Ordering::SeqCst);
        let orig_alpha = SHELL_TRAY_ORIG_ALPHA.load(Ordering::SeqCst);
        let orig_flags = SHELL_TRAY_ORIG_LWA_FLAGS.load(Ordering::SeqCst);

        if !tray.is_invalid()
            && unsafe { IsWindow(Some(tray)).as_bool() }
            && (saved_hwnd == 0 || saved_hwnd == tray.0 as isize)
        {
            unsafe {
                if ((orig_ex as u32) & WS_EX_LAYERED.0) != 0 {
                    let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, orig_ex);
                    if had_attrs {
                        let _ = SetLayeredWindowAttributes(
                            tray,
                            COLORREF(orig_ck),
                            orig_alpha,
                            LAYERED_WINDOW_ATTRIBUTES_FLAGS(orig_flags),
                        );
                    } else {
                        let _ = SetLayeredWindowAttributes(tray, COLORREF(0), 255, LWA_ALPHA);
                    }
                } else {
                    let _ = SetLayeredWindowAttributes(tray, COLORREF(0), 255, LWA_ALPHA);
                    let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, orig_ex);
                }
                let _ = SetWindowPos(
                    tray,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
            return;
        }
    }

    if force_strip_if_zero_alpha
        && !tray.is_invalid()
        && unsafe { IsWindow(Some(tray)).as_bool() }
    {
        unsafe {
            let cur_ex = GetWindowLongPtrW(tray, GWL_EXSTYLE);
            if ((cur_ex as u32) & WS_EX_LAYERED.0) != 0 {
                let mut alpha = 255u8;
                let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
                if GetLayeredWindowAttributes(tray, None, Some(&mut alpha), Some(&mut flags))
                    .is_ok()
                    && should_force_strip_layered_ex_style(cur_ex, flags.0, alpha)
                {
                    let stripped = compute_stripped_layered_ex_style(cur_ex);
                    let _ = SetLayeredWindowAttributes(tray, COLORREF(0), 255, LWA_ALPHA);
                    let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, stripped);
                    let _ = SetWindowPos(
                        tray,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                    );
                }
            }
        }
    }
}

/// Temporarily clears `WS_EX_TRANSPARENT` on an invisibly woken `Shell_TrayWnd` (while keeping
/// `WS_EX_LAYERED` + `LWA_ALPHA == 0` so it remains 100% invisible) for the duration of `f`.
pub fn with_shell_tray_hit_testable<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    struct HitTestGuard {
        tray: HWND,
        orig_ex: isize,
        active: bool,
    }

    impl Drop for HitTestGuard {
        fn drop(&mut self) {
            if self.active && !self.tray.is_invalid() && unsafe { IsWindow(Some(self.tray)).as_bool() } {
                unsafe {
                    let _ = SetWindowLongPtrW(self.tray, GWL_EXSTYLE, self.orig_ex);
                }
            }
        }
    }

    let _guard = if SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        primary_taskbar_hwnd().and_then(|tray| {
            let cur_ex = unsafe { GetWindowLongPtrW(tray, GWL_EXSTYLE) };
            if ((cur_ex as u32) & WS_EX_TRANSPARENT.0) != 0 {
                let hit_ex = cur_ex & !(WS_EX_TRANSPARENT.0 as isize);
                unsafe {
                    let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, hit_ex);
                }
                Some(HitTestGuard {
                    tray,
                    orig_ex: cur_ex,
                    active: true,
                })
            } else {
                None
            }
        })
    } else {
        None
    };

    f()
}

/// Returns `Shell_TrayWnd` to `SW_HIDE` (while still alpha=0 if taskbars are hidden) and
/// restores its original `GWL_EXSTYLE` after an invisible overflow wake.
pub fn sleep_shell_tray_after_overflow_wake() {
    if !SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        return;
    }
    let Some(tray) = primary_taskbar_hwnd() else {
        SHELL_TRAY_WAKE_ACTIVE.store(false, Ordering::SeqCst);
        SHELL_TRAY_WAKE_HWND.store(0, Ordering::SeqCst);
        SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(false, Ordering::SeqCst);
        return;
    };

    // Hide FIRST while alpha is still 0 so the native taskbar never flashes on screen.
    if TASKBAR_HIDDEN.load(Ordering::SeqCst) {
        unsafe {
            let _ = ShowWindow(tray, SW_HIDE);
        }
    }
    restore_shell_tray_exstyle_inner(tray, false);
    debug!(
        hwnd = format_args!("0x{:X}", tray.0 as isize),
        "Slept Shell_TrayWnd and restored GWL_EXSTYLE after overflow wake"
    );
}

/// Re-hides native taskbars after `TaskbarCreated` or `WM_DISPLAYCHANGE` without overwriting
/// the saved initial `ABM_GETSTATE`.
pub fn rehide_native_taskbar_if_active() {
    if !TASKBAR_HIDDEN.load(Ordering::SeqCst) {
        return;
    }

    sleep_shell_tray_after_overflow_wake();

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

fn restore_native_taskbars_inner(restore_appbar_state: bool, force_strip_zero_alpha: bool) {
    // Restore original GWL_EXSTYLE / opacity BEFORE calling SW_SHOW so Shell_TrayWnd reappears opaque.
    if let Some(tray) = primary_taskbar_hwnd() {
        restore_shell_tray_exstyle_inner(tray, force_strip_zero_alpha);
    } else if SHELL_TRAY_WAKE_ACTIVE.swap(false, Ordering::SeqCst) {
        SHELL_TRAY_WAKE_HWND.store(0, Ordering::SeqCst);
        SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(false, Ordering::SeqCst);
    }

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
                SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOZORDER
                    | SWP_NOACTIVATE
                    | SWP_SHOWWINDOW
                    | SWP_FRAMECHANGED,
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
        restore_native_taskbars_inner(true, true);
    } else if SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        if let Some(tray) = primary_taskbar_hwnd() {
            restore_shell_tray_exstyle_inner(tray, true);
        } else {
            SHELL_TRAY_WAKE_ACTIVE.store(false, Ordering::SeqCst);
            SHELL_TRAY_WAKE_HWND.store(0, Ordering::SeqCst);
            SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(false, Ordering::SeqCst);
        }
    }
}

/// Unconditionally shows native Windows taskbars (used by the `--restore` CLI recovery command).
pub fn restore_native_taskbar_force() {
    TASKBAR_HIDDEN.store(false, Ordering::SeqCst);
    RELEASE_WORK_AREA.store(false, Ordering::SeqCst);
    restore_native_taskbars_inner(true, true);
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

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::WS_EX_TOPMOST;

    #[test]
    fn wake_and_strip_ex_style_helpers() {
        let orig = WS_EX_TOPMOST.0 as isize;
        let wake = compute_wake_ex_style(orig);
        assert_ne!((wake as u32) & WS_EX_LAYERED.0, 0);
        assert_ne!((wake as u32) & WS_EX_TRANSPARENT.0, 0);
        assert_ne!((wake as u32) & WS_EX_TOPMOST.0, 0);

        assert!(should_force_strip_layered_ex_style(wake, LWA_ALPHA.0, 0));
        assert!(!should_force_strip_layered_ex_style(wake, LWA_ALPHA.0, 255));
        assert!(!should_force_strip_layered_ex_style(wake, 0, 0));
        assert!(!should_force_strip_layered_ex_style(orig, LWA_ALPHA.0, 0));

        let stripped = compute_stripped_layered_ex_style(wake);
        assert_eq!(stripped, orig);
    }
}
