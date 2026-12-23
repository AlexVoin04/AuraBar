use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU8, Ordering};

use tracing::{debug, info, warn};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    RedrawWindow, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW,
};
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
    FindWindowExW, FindWindowW, GetClassNameW, GetLayeredWindowAttributes, GetWindowLongPtrW,
    GetWindowRect, IsWindow, IsWindowVisible, PostMessageW, PostThreadMessageW,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE,
    HWND_TOPMOST, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE,
    WA_INACTIVE, WM_ACTIVATE, WM_CLOSE, WM_QUIT, WS_EX_LAYERED, WS_EX_TRANSPARENT,
};

pub const EMERGENCY_HOTKEY_ID: i32 = 0xA0BA;

const UNSET_APPBAR_STATE: u32 = u32::MAX;
const MAX_TASKBAR_WINDOWS: usize = 16;
const MAX_OVERFLOW_DONOR_WINDOWS: usize = 16;
const SAVED_SLOT_CLAIMING: isize = -1;
const OVERFLOW_DONOR_CLASSES: &[PCWSTR] = &[
    w!("TopLevelWindowForOverflowXamlIsland"),
    w!("NotifyIconOverflowWindow"),
];
const SHELL_TRAY_W: &[u16] = &[
    b'S' as u16, b'h' as u16, b'e' as u16, b'l' as u16, b'l' as u16, b'_' as u16, b'T' as u16,
    b'r' as u16, b'a' as u16, b'y' as u16, b'W' as u16, b'n' as u16, b'd' as u16,
];
const SHELL_SECONDARY_TRAY_W: &[u16] = &[
    b'S' as u16, b'h' as u16, b'e' as u16, b'l' as u16, b'l' as u16, b'_' as u16, b'S' as u16,
    b'e' as u16, b'c' as u16, b'o' as u16, b'n' as u16, b'd' as u16, b'a' as u16, b'r' as u16,
    b'y' as u16, b'T' as u16, b'r' as u16, b'a' as u16, b'y' as u16, b'W' as u16, b'n' as u16,
    b'd' as u16,
];

/// Original extended style and layered attributes saved once per native taskbar HWND
/// before AuraBar applies invisible click-through suppression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedTaskbarStyle {
    pub hwnd_raw: isize,
    pub orig_ex_style: isize,
    pub had_layered_attrs: bool,
    pub orig_color_key: u32,
    pub orig_alpha: u8,
    pub orig_lwa_flags: u32,
}

struct SavedTaskbarSlot {
    hwnd: AtomicIsize,
    orig_ex_style: AtomicIsize,
    had_layered_attrs: AtomicBool,
    orig_color_key: AtomicU32,
    orig_alpha: AtomicU8,
    orig_lwa_flags: AtomicU32,
}

impl SavedTaskbarSlot {
    const fn new() -> Self {
        Self {
            hwnd: AtomicIsize::new(0),
            orig_ex_style: AtomicIsize::new(0),
            had_layered_attrs: AtomicBool::new(false),
            orig_color_key: AtomicU32::new(0),
            orig_alpha: AtomicU8::new(255),
            orig_lwa_flags: AtomicU32::new(0),
        }
    }
}

/// Lock-free, allocation-free, panic/signal-safe table tracking original native taskbar styles.
pub struct SavedTaskbarTable {
    slots: [SavedTaskbarSlot; MAX_TASKBAR_WINDOWS],
}

impl Default for SavedTaskbarTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SavedTaskbarTable {
    pub const fn new() -> Self {
        Self {
            slots: [
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
                SavedTaskbarSlot::new(),
            ],
        }
    }

    /// Saves `style` if `style.hwnd_raw` is not already tracked; never overwrites an existing entry.
    /// Sanitizes leftover zero-alpha `WS_EX_LAYERED | WS_EX_TRANSPARENT` bits from an unclean exit.
    pub fn record_once(&self, mut style: SavedTaskbarStyle, is_hwnd_alive: impl Fn(isize) -> bool) -> bool {
        if style.hwnd_raw == 0 || style.hwnd_raw == SAVED_SLOT_CLAIMING {
            return false;
        }
        if self.contains(style.hwnd_raw) {
            return false;
        }
        if should_force_strip_layered_ex_style(
            style.orig_ex_style,
            style.orig_lwa_flags,
            style.orig_alpha,
        ) {
            style.orig_ex_style = compute_stripped_layered_ex_style(style.orig_ex_style);
            style.had_layered_attrs = false;
            style.orig_color_key = 0;
            style.orig_alpha = 255;
            style.orig_lwa_flags = 0;
        }

        // First try claiming an empty slot.
        for slot in &self.slots {
            if slot
                .hwnd
                .compare_exchange(0, SAVED_SLOT_CLAIMING, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                slot.orig_ex_style.store(style.orig_ex_style, Ordering::SeqCst);
                slot.had_layered_attrs
                    .store(style.had_layered_attrs, Ordering::SeqCst);
                slot.orig_color_key.store(style.orig_color_key, Ordering::SeqCst);
                slot.orig_alpha.store(style.orig_alpha, Ordering::SeqCst);
                slot.orig_lwa_flags.store(style.orig_lwa_flags, Ordering::SeqCst);
                slot.hwnd.store(style.hwnd_raw, Ordering::SeqCst);
                return true;
            }
        }

        // If all slots are occupied, reclaim the first dead HWND slot (e.g. after Explorer restarts).
        for slot in &self.slots {
            let existing = slot.hwnd.load(Ordering::SeqCst);
            if existing != 0 && existing != SAVED_SLOT_CLAIMING && !is_hwnd_alive(existing) {
                if slot
                    .hwnd
                    .compare_exchange(
                        existing,
                        SAVED_SLOT_CLAIMING,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
                {
                    slot.orig_ex_style.store(style.orig_ex_style, Ordering::SeqCst);
                    slot.had_layered_attrs
                        .store(style.had_layered_attrs, Ordering::SeqCst);
                    slot.orig_color_key.store(style.orig_color_key, Ordering::SeqCst);
                    slot.orig_alpha.store(style.orig_alpha, Ordering::SeqCst);
                    slot.orig_lwa_flags.store(style.orig_lwa_flags, Ordering::SeqCst);
                    slot.hwnd.store(style.hwnd_raw, Ordering::SeqCst);
                    return true;
                }
            }
        }

        false
    }

    pub fn contains(&self, hwnd_raw: isize) -> bool {
        if hwnd_raw == 0 || hwnd_raw == SAVED_SLOT_CLAIMING {
            return false;
        }
        self.slots
            .iter()
            .any(|slot| slot.hwnd.load(Ordering::SeqCst) == hwnd_raw)
    }

    pub fn take(&self, hwnd_raw: isize) -> Option<SavedTaskbarStyle> {
        if hwnd_raw == 0 || hwnd_raw == SAVED_SLOT_CLAIMING {
            return None;
        }
        for slot in &self.slots {
            if slot
                .hwnd
                .compare_exchange(
                    hwnd_raw,
                    SAVED_SLOT_CLAIMING,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
            {
                let saved = SavedTaskbarStyle {
                    hwnd_raw,
                    orig_ex_style: slot.orig_ex_style.load(Ordering::SeqCst),
                    had_layered_attrs: slot.had_layered_attrs.swap(false, Ordering::SeqCst),
                    orig_color_key: slot.orig_color_key.swap(0, Ordering::SeqCst),
                    orig_alpha: slot.orig_alpha.swap(255, Ordering::SeqCst),
                    orig_lwa_flags: slot.orig_lwa_flags.swap(0, Ordering::SeqCst),
                };
                slot.orig_ex_style.store(0, Ordering::SeqCst);
                slot.hwnd.store(0, Ordering::SeqCst);
                return Some(saved);
            }
        }
        None
    }

    pub fn clear_all(&self) {
        for slot in &self.slots {
            let cur = slot.hwnd.load(Ordering::SeqCst);
            if cur != 0 && cur != SAVED_SLOT_CLAIMING {
                let _ = slot.hwnd.compare_exchange(
                    cur,
                    SAVED_SLOT_CLAIMING,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                slot.orig_ex_style.store(0, Ordering::SeqCst);
                slot.had_layered_attrs.store(false, Ordering::SeqCst);
                slot.orig_color_key.store(0, Ordering::SeqCst);
                slot.orig_alpha.store(255, Ordering::SeqCst);
                slot.orig_lwa_flags.store(0, Ordering::SeqCst);
                slot.hwnd.store(0, Ordering::SeqCst);
            }
        }
    }
}

static SAVED_TASKBARS: SavedTaskbarTable = SavedTaskbarTable::new();
static TASKBAR_HIDDEN: AtomicBool = AtomicBool::new(false);
static RELEASE_WORK_AREA: AtomicBool = AtomicBool::new(false);
static ORIGINAL_APPBAR_STATE: AtomicU32 = AtomicU32::new(UNSET_APPBAR_STATE);
static COORDINATOR_HWND: AtomicIsize = AtomicIsize::new(0);
static MAIN_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static NATIVE_TRAY_PROBE_DEPTH: AtomicU32 = AtomicU32::new(0);

static SHELL_TRAY_WAKE_ACTIVE: AtomicBool = AtomicBool::new(false);
static SHELL_TRAY_WAKE_HWND: AtomicIsize = AtomicIsize::new(0);
static SHELL_TRAY_ORIG_EXSTYLE: AtomicIsize = AtomicIsize::new(0);
static SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS: AtomicBool = AtomicBool::new(false);
static SHELL_TRAY_ORIG_COLORKEY: AtomicU32 = AtomicU32::new(0);
static SHELL_TRAY_ORIG_ALPHA: AtomicU8 = AtomicU8::new(255);
static SHELL_TRAY_ORIG_LWA_FLAGS: AtomicU32 = AtomicU32::new(0);
static SHELL_TRAY_ORIG_HAS_RECT: AtomicBool = AtomicBool::new(false);
static SHELL_TRAY_ORIG_LEFT: AtomicI32 = AtomicI32::new(0);
static SHELL_TRAY_ORIG_TOP: AtomicI32 = AtomicI32::new(0);
static SHELL_TRAY_ORIG_WIDTH: AtomicI32 = AtomicI32::new(0);
static SHELL_TRAY_ORIG_HEIGHT: AtomicI32 = AtomicI32::new(0);

static OVERFLOW_DONOR_ACTIVE: AtomicBool = AtomicBool::new(false);
static OVERFLOW_DONOR_HWND: AtomicIsize = AtomicIsize::new(0);
static OVERFLOW_DONOR_ORIG_EXSTYLE: AtomicIsize = AtomicIsize::new(0);
static OVERFLOW_DONOR_ORIG_HAD_LAYERED_ATTRS: AtomicBool = AtomicBool::new(false);
static OVERFLOW_DONOR_ORIG_COLORKEY: AtomicU32 = AtomicU32::new(0);
static OVERFLOW_DONOR_ORIG_ALPHA: AtomicU8 = AtomicU8::new(255);
static OVERFLOW_DONOR_ORIG_LWA_FLAGS: AtomicU32 = AtomicU32::new(0);
static OVERFLOW_DONOR_ORIG_HAS_RECT: AtomicBool = AtomicBool::new(false);
static OVERFLOW_DONOR_ORIG_LEFT: AtomicI32 = AtomicI32::new(0);
static OVERFLOW_DONOR_ORIG_TOP: AtomicI32 = AtomicI32::new(0);
static OVERFLOW_DONOR_ORIG_WIDTH: AtomicI32 = AtomicI32::new(0);
static OVERFLOW_DONOR_ORIG_HEIGHT: AtomicI32 = AtomicI32::new(0);

/// Returns `true` when `class_name` identifies a native Windows taskbar window.
pub fn is_native_taskbar_class(class_name: &str) -> bool {
    matches!(class_name, "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

/// Pure helper computing the suppressed extended window style applied to native taskbars
/// (`WS_EX_LAYERED | WS_EX_TRANSPARENT` combined with `LWA_ALPHA = 0`).
pub fn compute_suppressed_taskbar_ex_style(orig_ex: isize) -> isize {
    orig_ex | (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize
}

/// Pure helper computing the restored extended window style for a native taskbar window.
/// Uses the exact saved original `GWL_EXSTYLE` when available, otherwise strips temporary
/// `WS_EX_LAYERED | WS_EX_TRANSPARENT` bits (used by `--restore`).
pub fn compute_restored_taskbar_ex_style(saved_orig_ex: Option<isize>, current_ex: isize) -> isize {
    saved_orig_ex.unwrap_or_else(|| compute_stripped_layered_ex_style(current_ex))
}

/// Pure helper deciding whether a `SetWinEventHook` event should reactively re-suppress a
/// native Windows taskbar window.
pub fn should_reactively_suppress_taskbar(
    taskbar_hidden: bool,
    probe_active: bool,
    class_name: &str,
) -> bool {
    taskbar_hidden && !probe_active && is_native_taskbar_class(class_name)
}

/// Pure helper computing the temporary extended window style used while invisibly waking
/// `Shell_TrayWnd` so it cannot receive clicks or flash visibly.
pub fn compute_wake_ex_style(orig_ex: isize) -> isize {
    compute_suppressed_taskbar_ex_style(orig_ex)
}

/// Pure helper computing the temporary extended window style for an invisible (`LWA_ALPHA = 0`)
/// overflow donor window. Always sets `WS_EX_LAYERED`; clears `WS_EX_TRANSPARENT` only when
/// `hit_testable` is `true` so a synthetic right-click can reach the icon.
pub fn compute_donor_ex_style(orig_ex: isize, hit_testable: bool) -> isize {
    let with_layered = orig_ex | (WS_EX_LAYERED.0 as isize);
    if hit_testable {
        with_layered & !(WS_EX_TRANSPARENT.0 as isize)
    } else {
        with_layered | (WS_EX_TRANSPARENT.0 as isize)
    }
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

/// Returns `true` when AuraBar is actively suppressing native Windows taskbars.
pub fn is_taskbar_hidden() -> bool {
    TASKBAR_HIDDEN.load(Ordering::SeqCst)
}

/// Returns `true` while `Shell_TrayWnd` is temporarily allowed to wake invisibly for tray probes.
pub fn is_native_tray_probe_active() -> bool {
    NATIVE_TRAY_PROBE_DEPTH.load(Ordering::SeqCst) > 0 || SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst)
}

/// Marks the start of an explicit native tray probe so reactive WinEvent hiding stands down
/// (while `LWA_ALPHA = 0` remains enforced so `Shell_TrayWnd` never flashes visibly).
pub fn begin_native_tray_probe() {
    NATIVE_TRAY_PROBE_DEPTH.fetch_add(1, Ordering::SeqCst);
}

/// Ends one nested native tray probe. When the probe depth returns to `0` and taskbars are
/// hidden without an active wake guard, re-suppresses `Shell_TrayWnd` immediately.
pub fn end_native_tray_probe() {
    let prev = NATIVE_TRAY_PROBE_DEPTH
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(v.saturating_sub(1)))
        .unwrap_or(0);
    if prev == 1 && TASKBAR_HIDDEN.load(Ordering::SeqCst) && !SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        if let Some(tray) = primary_taskbar_hwnd() {
            suppress_native_taskbar_hwnd(tray);
        }
    }
}

/// RAII token keeping `native_tray_probe_active` asserted for the duration of a tray probe.
#[must_use]
pub struct NativeTrayProbeGuard {
    active: bool,
}

impl Drop for NativeTrayProbeGuard {
    fn drop(&mut self) {
        if self.active {
            end_native_tray_probe();
        }
    }
}

/// Enters a scoped native tray probe that automatically ends on drop.
pub fn enter_native_tray_probe() -> NativeTrayProbeGuard {
    begin_native_tray_probe();
    NativeTrayProbeGuard { active: true }
}

/// Returns `true` while `Shell_TrayWnd` is temporarily woken invisibly for tray overflow.
pub fn is_shell_tray_wake_active() -> bool {
    SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst)
}

/// Returns `true` while an overflow flyout donor window is temporarily layered invisibly.
pub fn is_overflow_donor_active() -> bool {
    OVERFLOW_DONOR_ACTIVE.load(Ordering::SeqCst)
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

/// Allocation-free collection of `TopLevelWindowForOverflowXamlIsland` and `NotifyIconOverflowWindow`.
fn collect_overflow_donor_windows() -> ([HWND; MAX_OVERFLOW_DONOR_WINDOWS], usize) {
    let mut handles = [HWND::default(); MAX_OVERFLOW_DONOR_WINDOWS];
    let mut count = 0usize;

    unsafe {
        for &cls in OVERFLOW_DONOR_CLASSES {
            let mut prev: Option<HWND> = None;
            while count < MAX_OVERFLOW_DONOR_WINDOWS {
                match FindWindowExW(None, prev, cls, PCWSTR::null()) {
                    Ok(hwnd) if !hwnd.is_invalid() => {
                        handles[count] = hwnd;
                        count += 1;
                        prev = Some(hwnd);
                    }
                    _ => break,
                }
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

fn is_hwnd_alive_raw(hwnd_raw: isize) -> bool {
    let hwnd = HWND(hwnd_raw as *mut _);
    !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() }
}

fn is_native_taskbar_class_utf16(cls: &[u16]) -> bool {
    cls == SHELL_TRAY_W || cls == SHELL_SECONDARY_TRAY_W
}

fn record_original_taskbar_style_once(hwnd: HWND) {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }
    let hwnd_raw = hwnd.0 as isize;
    if SAVED_TASKBARS.contains(hwnd_raw) {
        return;
    }

    let orig_ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    let mut orig_ck = COLORREF(0);
    let mut orig_alpha = 255u8;
    let mut orig_flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    let had_layered_attrs = if ((orig_ex_style as u32) & WS_EX_LAYERED.0) != 0 {
        unsafe {
            GetLayeredWindowAttributes(
                hwnd,
                Some(&mut orig_ck),
                Some(&mut orig_alpha),
                Some(&mut orig_flags),
            )
            .is_ok()
        }
    } else {
        false
    };

    let _ = SAVED_TASKBARS.record_once(
        SavedTaskbarStyle {
            hwnd_raw,
            orig_ex_style,
            had_layered_attrs,
            orig_color_key: orig_ck.0,
            orig_alpha,
            orig_lwa_flags: orig_flags.0,
        },
        is_hwnd_alive_raw,
    );
}

fn suppress_native_taskbar_hwnd(hwnd: HWND) {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }
    record_original_taskbar_style_once(hwnd);
    unsafe {
        let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let suppressed_ex = compute_suppressed_taskbar_ex_style(cur_ex);
        if suppressed_ex != cur_ex {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, suppressed_ex);
        }
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

fn is_hwnd_already_suppressed(hwnd: HWND) -> bool {
    unsafe {
        if IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let required = WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0;
        if (cur_ex & required) != required {
            return false;
        }
        let mut alpha = 255u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_ok()
            && (flags.0 & LWA_ALPHA.0) != 0
            && alpha == 0
    }
}

/// Zero-allocation handler invoked directly from `SetWinEventHook` on `EVENT_OBJECT_SHOW`,
/// `EVENT_OBJECT_UNCLOAKED`, and `EVENT_OBJECT_LOCATIONCHANGE`.
///
/// Re-applies `WS_EX_LAYERED | WS_EX_TRANSPARENT`, `LWA_ALPHA = 0`, and `SW_HIDE` immediately
/// whenever `explorer.exe` attempts to reveal `Shell_TrayWnd` or `Shell_SecondaryTrayWnd`.
/// Returns `true` when the taskbar was actively re-suppressed (so the coordinator should
/// re-assert `HWND_TOPMOST` on AuraBar's trigger/segments).
pub fn handle_native_taskbar_win_event(hwnd: HWND) -> bool {
    if !TASKBAR_HIDDEN.load(Ordering::SeqCst) || hwnd.is_invalid() {
        return false;
    }
    let hwnd_raw = hwnd.0 as isize;
    let is_tracked = SAVED_TASKBARS.contains(hwnd_raw);
    if !is_tracked {
        let mut class_buf = [0u16; 32];
        let len = unsafe { GetClassNameW(hwnd, &mut class_buf) } as usize;
        if len == 0 || !is_native_taskbar_class_utf16(&class_buf[..len]) {
            return false;
        }
    }

    record_original_taskbar_style_once(hwnd);

    if is_native_tray_probe_active() {
        // Keep alpha=0 enforced even during an active probe so Shell_TrayWnd never flashes.
        unsafe {
            let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if ((cur_ex as u32) & WS_EX_LAYERED.0) == 0 {
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cur_ex | (WS_EX_LAYERED.0 as isize));
            }
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        }
        return false;
    }

    if is_hwnd_already_suppressed(hwnd) {
        return false;
    }

    suppress_native_taskbar_hwnd(hwnd);
    true
}

fn hide_native_taskbar(release_work_area: bool) {
    RELEASE_WORK_AREA.store(release_work_area, Ordering::SeqCst);

    if release_work_area {
        set_appbar_autohide_if_needed();
    }

    // Mark hidden BEFORE mutating styles/visibility so even a mid-loop panic restores everything.
    TASKBAR_HIDDEN.store(true, Ordering::SeqCst);

    let (handles, count) = collect_native_taskbars();
    for &hwnd in &handles[..count] {
        suppress_native_taskbar_hwnd(hwnd);
    }
    info!(count, release_work_area, "Hidden native Windows taskbars with invisible click-through barrier");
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
    let hidden_mode = TASKBAR_HIDDEN.load(Ordering::SeqCst);

    if SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        if SHELL_TRAY_WAKE_HWND.load(Ordering::SeqCst) == tray_raw {
            unsafe {
                let cur_ex = GetWindowLongPtrW(tray, GWL_EXSTYLE);
                if ((cur_ex as u32) & WS_EX_LAYERED.0) == 0 {
                    let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, cur_ex | (WS_EX_LAYERED.0 as isize));
                }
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
        SHELL_TRAY_ORIG_HAS_RECT.store(false, Ordering::SeqCst);
    }

    if hidden_mode {
        record_original_taskbar_style_once(tray);
        let mut orig_rect = RECT::default();
        let has_rect = unsafe { GetWindowRect(tray, &mut orig_rect).is_ok() }
            && orig_rect.right > orig_rect.left
            && orig_rect.bottom > orig_rect.top;

        // Mark wake active BEFORE ShowWindow so reactive WinEvent suppression stands down.
        SHELL_TRAY_WAKE_HWND.store(tray_raw, Ordering::SeqCst);
        SHELL_TRAY_ORIG_HAS_RECT.store(has_rect, Ordering::SeqCst);
        if has_rect {
            SHELL_TRAY_ORIG_LEFT.store(orig_rect.left, Ordering::SeqCst);
            SHELL_TRAY_ORIG_TOP.store(orig_rect.top, Ordering::SeqCst);
            SHELL_TRAY_ORIG_WIDTH.store(orig_rect.right - orig_rect.left, Ordering::SeqCst);
            SHELL_TRAY_ORIG_HEIGHT.store(orig_rect.bottom - orig_rect.top, Ordering::SeqCst);
        }
        SHELL_TRAY_WAKE_ACTIVE.store(true, Ordering::SeqCst);

        unsafe {
            let cur_ex = GetWindowLongPtrW(tray, GWL_EXSTYLE);
            let wake_ex = compute_suppressed_taskbar_ex_style(cur_ex);
            if wake_ex != cur_ex {
                let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, wake_ex);
            }
            if let Err(err) = SetLayeredWindowAttributes(tray, COLORREF(0), 0, LWA_ALPHA) {
                SHELL_TRAY_WAKE_ACTIVE.store(false, Ordering::SeqCst);
                SHELL_TRAY_WAKE_HWND.store(0, Ordering::SeqCst);
                SHELL_TRAY_ORIG_HAS_RECT.store(false, Ordering::SeqCst);
                warn!(
                    hwnd = format_args!("0x{tray_raw:X}"),
                    error = %err,
                    "SetLayeredWindowAttributes failed; aborting invisible Shell_TrayWnd wake"
                );
                return false;
            }
            if !IsWindowVisible(tray).as_bool() {
                let _ = ShowWindow(tray, SW_SHOWNOACTIVATE);
            }
        }
        debug!(
            hwnd = format_args!("0x{tray_raw:X}"),
            "Woke suppressed Shell_TrayWnd invisibly (alpha=0, SW_SHOWNOACTIVATE)"
        );
        return true;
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
    let mut orig_rect = RECT::default();
    let has_rect = unsafe { GetWindowRect(tray, &mut orig_rect).is_ok() }
        && orig_rect.right > orig_rect.left
        && orig_rect.bottom > orig_rect.top;

    // Persist metadata and active flag BEFORE mutating window styles (panic-safe).
    SHELL_TRAY_WAKE_HWND.store(tray_raw, Ordering::SeqCst);
    SHELL_TRAY_ORIG_EXSTYLE.store(orig_ex, Ordering::SeqCst);
    SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(had_attrs, Ordering::SeqCst);
    SHELL_TRAY_ORIG_COLORKEY.store(orig_ck.0, Ordering::SeqCst);
    SHELL_TRAY_ORIG_ALPHA.store(orig_alpha, Ordering::SeqCst);
    SHELL_TRAY_ORIG_LWA_FLAGS.store(orig_flags.0, Ordering::SeqCst);
    SHELL_TRAY_ORIG_HAS_RECT.store(has_rect, Ordering::SeqCst);
    if has_rect {
        SHELL_TRAY_ORIG_LEFT.store(orig_rect.left, Ordering::SeqCst);
        SHELL_TRAY_ORIG_TOP.store(orig_rect.top, Ordering::SeqCst);
        SHELL_TRAY_ORIG_WIDTH.store(orig_rect.right - orig_rect.left, Ordering::SeqCst);
        SHELL_TRAY_ORIG_HEIGHT.store(orig_rect.bottom - orig_rect.top, Ordering::SeqCst);
    }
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
            SHELL_TRAY_ORIG_HAS_RECT.store(false, Ordering::SeqCst);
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

fn strip_zero_alpha_layered_style(hwnd: HWND) {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }
    unsafe {
        let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if ((cur_ex as u32) & WS_EX_LAYERED.0) != 0 {
            let mut alpha = 255u8;
            let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
            if GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_ok()
                && should_force_strip_layered_ex_style(cur_ex, flags.0, alpha)
            {
                let stripped = compute_stripped_layered_ex_style(cur_ex);
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, stripped);
                let _ = SetWindowPos(
                    hwnd,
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

fn restore_saved_window_rect(hwnd: HWND, left: i32, top: i32, width: i32, height: i32) {
    if width <= 0 || height <= 0 {
        return;
    }
    let mut cur = RECT::default();
    let changed = unsafe { GetWindowRect(hwnd, &mut cur).is_ok() }
        && (cur.left != left
            || cur.top != top
            || (cur.right - cur.left) != width
            || (cur.bottom - cur.top) != height);
    if changed {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                left,
                top,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

fn restore_shell_tray_exstyle_inner(tray: HWND, force_strip_if_zero_alpha: bool) {
    if SHELL_TRAY_WAKE_ACTIVE.swap(false, Ordering::SeqCst) {
        let saved_hwnd = SHELL_TRAY_WAKE_HWND.swap(0, Ordering::SeqCst);
        let orig_ex = SHELL_TRAY_ORIG_EXSTYLE.load(Ordering::SeqCst);
        let had_attrs = SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.swap(false, Ordering::SeqCst);
        let orig_ck = SHELL_TRAY_ORIG_COLORKEY.load(Ordering::SeqCst);
        let orig_alpha = SHELL_TRAY_ORIG_ALPHA.load(Ordering::SeqCst);
        let orig_flags = SHELL_TRAY_ORIG_LWA_FLAGS.load(Ordering::SeqCst);
        let has_rect = SHELL_TRAY_ORIG_HAS_RECT.swap(false, Ordering::SeqCst);
        let orig_left = SHELL_TRAY_ORIG_LEFT.load(Ordering::SeqCst);
        let orig_top = SHELL_TRAY_ORIG_TOP.load(Ordering::SeqCst);
        let orig_width = SHELL_TRAY_ORIG_WIDTH.load(Ordering::SeqCst);
        let orig_height = SHELL_TRAY_ORIG_HEIGHT.load(Ordering::SeqCst);

        if !tray.is_invalid()
            && unsafe { IsWindow(Some(tray)).as_bool() }
            && (saved_hwnd == 0 || saved_hwnd == tray.0 as isize)
        {
            if has_rect {
                restore_saved_window_rect(tray, orig_left, orig_top, orig_width, orig_height);
            }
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

    if force_strip_if_zero_alpha {
        strip_zero_alpha_layered_style(tray);
    }
}

/// Toggles only `WS_EX_TRANSPARENT` on `Shell_TrayWnd` (without altering Z-order) while keeping
/// `WS_EX_LAYERED` + `LWA_ALPHA == 0` enforced so it stays invisible during `Chevron.Invoke()`.
pub fn set_shell_tray_transparent(transparent: bool) {
    if !TASKBAR_HIDDEN.load(Ordering::SeqCst) && !SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        return;
    }
    let Some(tray) = primary_taskbar_hwnd() else {
        return;
    };
    record_original_taskbar_style_once(tray);
    unsafe {
        let cur_ex = GetWindowLongPtrW(tray, GWL_EXSTYLE);
        let next_ex = compute_donor_ex_style(cur_ex, !transparent);
        if next_ex != cur_ex {
            let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, next_ex);
        }
        let _ = SetLayeredWindowAttributes(tray, COLORREF(0), 0, LWA_ALPHA);
    }
}

/// Toggles `WS_EX_TRANSPARENT` on an invisibly woken `Shell_TrayWnd` (while keeping
/// `WS_EX_LAYERED` + `LWA_ALPHA == 0` so it remains 100% invisible). When `hit_testable` is
/// `true`, raises it to `HWND_TOPMOST` without activating so synthetic clicks land cleanly.
pub fn set_shell_tray_hit_testable(hit_testable: bool) {
    if !SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        return;
    }
    let Some(tray) = primary_taskbar_hwnd() else {
        return;
    };
    unsafe {
        let cur_ex = GetWindowLongPtrW(tray, GWL_EXSTYLE);
        let next_ex = compute_donor_ex_style(cur_ex, hit_testable);
        if next_ex != cur_ex {
            let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, next_ex);
        }
        let _ = SetLayeredWindowAttributes(tray, COLORREF(0), 0, LWA_ALPHA);
        if hit_testable {
            let _ = SetWindowPos(
                tray,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

/// Prepares an overflow donor window (`TopLevelWindowForOverflowXamlIsland` /
/// `NotifyIconOverflowWindow`) invisibly (`LWA_ALPHA = 0`) with panic-safe original style
/// and `RECT` metadata saved before any mutation.
pub fn prepare_overflow_donor_invisibly(hwnd: HWND, hit_testable: bool) -> bool {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return false;
    }
    let hwnd_raw = hwnd.0 as isize;

    if OVERFLOW_DONOR_ACTIVE.load(Ordering::SeqCst) {
        let saved_raw = OVERFLOW_DONOR_HWND.load(Ordering::SeqCst);
        if saved_raw == hwnd_raw {
            unsafe {
                let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let next_ex = compute_donor_ex_style(cur_ex, hit_testable);
                if next_ex != cur_ex {
                    let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex);
                }
                if SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA).is_err() {
                    return false;
                }
            }
            return true;
        }
        // Restore and hide previous donor before tracking a different window handle.
        restore_and_hide_overflow_donor(None, true);
    }

    let orig_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    let mut orig_ck = COLORREF(0);
    let mut orig_alpha = 255u8;
    let mut orig_flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    let had_attrs = if ((orig_ex as u32) & WS_EX_LAYERED.0) != 0 {
        unsafe {
            GetLayeredWindowAttributes(
                hwnd,
                Some(&mut orig_ck),
                Some(&mut orig_alpha),
                Some(&mut orig_flags),
            )
            .is_ok()
        }
    } else {
        false
    };
    let mut orig_rect = RECT::default();
    let has_rect = unsafe { GetWindowRect(hwnd, &mut orig_rect).is_ok() }
        && orig_rect.right > orig_rect.left
        && orig_rect.bottom > orig_rect.top;

    // Persist metadata and active flag BEFORE mutating window styles (panic-safe).
    OVERFLOW_DONOR_HWND.store(hwnd_raw, Ordering::SeqCst);
    OVERFLOW_DONOR_ORIG_EXSTYLE.store(orig_ex, Ordering::SeqCst);
    OVERFLOW_DONOR_ORIG_HAD_LAYERED_ATTRS.store(had_attrs, Ordering::SeqCst);
    OVERFLOW_DONOR_ORIG_COLORKEY.store(orig_ck.0, Ordering::SeqCst);
    OVERFLOW_DONOR_ORIG_ALPHA.store(orig_alpha, Ordering::SeqCst);
    OVERFLOW_DONOR_ORIG_LWA_FLAGS.store(orig_flags.0, Ordering::SeqCst);
    OVERFLOW_DONOR_ORIG_HAS_RECT.store(has_rect, Ordering::SeqCst);
    if has_rect {
        OVERFLOW_DONOR_ORIG_LEFT.store(orig_rect.left, Ordering::SeqCst);
        OVERFLOW_DONOR_ORIG_TOP.store(orig_rect.top, Ordering::SeqCst);
        OVERFLOW_DONOR_ORIG_WIDTH.store(orig_rect.right - orig_rect.left, Ordering::SeqCst);
        OVERFLOW_DONOR_ORIG_HEIGHT.store(orig_rect.bottom - orig_rect.top, Ordering::SeqCst);
    }
    OVERFLOW_DONOR_ACTIVE.store(true, Ordering::SeqCst);

    let new_ex = compute_donor_ex_style(orig_ex, hit_testable);
    unsafe {
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex);
        if let Err(err) = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA) {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, orig_ex);
            OVERFLOW_DONOR_ACTIVE.store(false, Ordering::SeqCst);
            OVERFLOW_DONOR_HWND.store(0, Ordering::SeqCst);
            OVERFLOW_DONOR_ORIG_HAD_LAYERED_ATTRS.store(false, Ordering::SeqCst);
            OVERFLOW_DONOR_ORIG_HAS_RECT.store(false, Ordering::SeqCst);
            warn!(
                hwnd = format_args!("0x{hwnd_raw:X}"),
                error = %err,
                "SetLayeredWindowAttributes failed; aborting overflow donor prep"
            );
            return false;
        }
    }
    debug!(
        hwnd = format_args!("0x{hwnd_raw:X}"),
        hit_testable,
        orig_ex = format_args!("0x{orig_ex:X}"),
        new_ex = format_args!("0x{new_ex:X}"),
        "Prepared overflow donor invisibly (alpha=0)"
    );
    true
}

/// Hides the overflow donor window while still transparent, posts `WM_ACTIVATE(WA_INACTIVE)` if
/// requested so Explorer resets its XAML `IsOpen` flag, and restores original `RECT` and `GWL_EXSTYLE`.
pub fn restore_and_hide_overflow_donor(hwnd_opt: Option<HWND>, send_inactive: bool) {
    let mut restored_raw = 0isize;
    if OVERFLOW_DONOR_ACTIVE.swap(false, Ordering::SeqCst) {
        let saved_raw = OVERFLOW_DONOR_HWND.swap(0, Ordering::SeqCst);
        let orig_ex = OVERFLOW_DONOR_ORIG_EXSTYLE.load(Ordering::SeqCst);
        let had_attrs = OVERFLOW_DONOR_ORIG_HAD_LAYERED_ATTRS.swap(false, Ordering::SeqCst);
        let orig_ck = OVERFLOW_DONOR_ORIG_COLORKEY.load(Ordering::SeqCst);
        let orig_alpha = OVERFLOW_DONOR_ORIG_ALPHA.load(Ordering::SeqCst);
        let orig_flags = OVERFLOW_DONOR_ORIG_LWA_FLAGS.load(Ordering::SeqCst);
        let has_rect = OVERFLOW_DONOR_ORIG_HAS_RECT.swap(false, Ordering::SeqCst);
        let orig_left = OVERFLOW_DONOR_ORIG_LEFT.load(Ordering::SeqCst);
        let orig_top = OVERFLOW_DONOR_ORIG_TOP.load(Ordering::SeqCst);
        let orig_width = OVERFLOW_DONOR_ORIG_WIDTH.load(Ordering::SeqCst);
        let orig_height = OVERFLOW_DONOR_ORIG_HEIGHT.load(Ordering::SeqCst);

        let target = if saved_raw != 0 {
            HWND(saved_raw as *mut _)
        } else {
            hwnd_opt.unwrap_or_default()
        };

        if !target.is_invalid() && unsafe { IsWindow(Some(target)).as_bool() } {
            restored_raw = target.0 as isize;
            unsafe {
                if send_inactive {
                    let _ = PostMessageW(
                        Some(target),
                        WM_ACTIVATE,
                        WPARAM(WA_INACTIVE as usize),
                        LPARAM(0),
                    );
                }
                // Hide FIRST while alpha == 0 so there is zero flash and no residual hover target.
                let _ = ShowWindow(target, SW_HIDE);
            }
            if has_rect {
                restore_saved_window_rect(target, orig_left, orig_top, orig_width, orig_height);
            }
            unsafe {
                if ((orig_ex as u32) & WS_EX_LAYERED.0) != 0 {
                    let _ = SetWindowLongPtrW(target, GWL_EXSTYLE, orig_ex);
                    if had_attrs {
                        let _ = SetLayeredWindowAttributes(
                            target,
                            COLORREF(orig_ck),
                            orig_alpha,
                            LAYERED_WINDOW_ATTRIBUTES_FLAGS(orig_flags),
                        );
                    } else {
                        let _ = SetLayeredWindowAttributes(target, COLORREF(0), 255, LWA_ALPHA);
                    }
                } else {
                    let _ = SetLayeredWindowAttributes(target, COLORREF(0), 255, LWA_ALPHA);
                    let _ = SetWindowLongPtrW(target, GWL_EXSTYLE, orig_ex);
                }
                let _ = SetWindowPos(
                    target,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
            debug!(
                hwnd = format_args!("0x{restored_raw:X}"),
                send_inactive,
                "Restored and hid overflow donor window"
            );
        }
    }

    if let Some(extra) = hwnd_opt {
        if !extra.is_invalid()
            && extra.0 as isize != restored_raw
            && unsafe { IsWindow(Some(extra)).as_bool() }
        {
            unsafe {
                if send_inactive {
                    let _ = PostMessageW(
                        Some(extra),
                        WM_ACTIVATE,
                        WPARAM(WA_INACTIVE as usize),
                        LPARAM(0),
                    );
                }
                if IsWindowVisible(extra).as_bool() {
                    let _ = ShowWindow(extra, SW_HIDE);
                }
            }
            strip_zero_alpha_layered_style(extra);
        }
    }
}

/// Restores an overflow donor window's original `GWL_EXSTYLE` / opacity WITHOUT hiding it,
/// used when opening the real Windows 11 flyout in `overflow_mode = "native"`.
pub fn restore_overflow_donor_visible_for_native(hwnd: HWND) {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }
    let hwnd_raw = hwnd.0 as isize;
    if OVERFLOW_DONOR_ACTIVE.load(Ordering::SeqCst)
        && OVERFLOW_DONOR_HWND.load(Ordering::SeqCst) == hwnd_raw
        && OVERFLOW_DONOR_ACTIVE.swap(false, Ordering::SeqCst)
    {
        let _ = OVERFLOW_DONOR_HWND.swap(0, Ordering::SeqCst);
        let orig_ex = OVERFLOW_DONOR_ORIG_EXSTYLE.load(Ordering::SeqCst);
        let had_attrs = OVERFLOW_DONOR_ORIG_HAD_LAYERED_ATTRS.swap(false, Ordering::SeqCst);
        let orig_ck = OVERFLOW_DONOR_ORIG_COLORKEY.load(Ordering::SeqCst);
        let orig_alpha = OVERFLOW_DONOR_ORIG_ALPHA.load(Ordering::SeqCst);
        let orig_flags = OVERFLOW_DONOR_ORIG_LWA_FLAGS.load(Ordering::SeqCst);
        let _ = OVERFLOW_DONOR_ORIG_HAS_RECT.swap(false, Ordering::SeqCst);
        unsafe {
            if ((orig_ex as u32) & WS_EX_LAYERED.0) != 0 {
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, orig_ex);
                if had_attrs {
                    let _ = SetLayeredWindowAttributes(
                        hwnd,
                        COLORREF(orig_ck),
                        orig_alpha,
                        LAYERED_WINDOW_ATTRIBUTES_FLAGS(orig_flags),
                    );
                } else {
                    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
                }
            } else {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, orig_ex);
            }
            let _ = SetWindowPos(
                hwnd,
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
    strip_zero_alpha_layered_style(hwnd);
}

/// Returns `Shell_TrayWnd` to `SW_HIDE` after an invisible overflow wake.
/// When taskbars are suppressed (`TASKBAR_HIDDEN == true`), keeps `WS_EX_LAYERED | WS_EX_TRANSPARENT`
/// and `LWA_ALPHA = 0` intact (and preserves `SAVED_TASKBARS`) until exit/restore.
pub fn sleep_shell_tray_after_overflow_wake() {
    if !SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        return;
    }
    let Some(tray) = primary_taskbar_hwnd() else {
        SHELL_TRAY_WAKE_ACTIVE.store(false, Ordering::SeqCst);
        SHELL_TRAY_WAKE_HWND.store(0, Ordering::SeqCst);
        SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(false, Ordering::SeqCst);
        SHELL_TRAY_ORIG_HAS_RECT.store(false, Ordering::SeqCst);
        return;
    };

    if TASKBAR_HIDDEN.load(Ordering::SeqCst) {
        let saved_hwnd = SHELL_TRAY_WAKE_HWND.swap(0, Ordering::SeqCst);
        let has_rect = SHELL_TRAY_ORIG_HAS_RECT.swap(false, Ordering::SeqCst);
        if has_rect && (saved_hwnd == 0 || saved_hwnd == tray.0 as isize) {
            let orig_left = SHELL_TRAY_ORIG_LEFT.load(Ordering::SeqCst);
            let orig_top = SHELL_TRAY_ORIG_TOP.load(Ordering::SeqCst);
            let orig_width = SHELL_TRAY_ORIG_WIDTH.load(Ordering::SeqCst);
            let orig_height = SHELL_TRAY_ORIG_HEIGHT.load(Ordering::SeqCst);
            restore_saved_window_rect(tray, orig_left, orig_top, orig_width, orig_height);
        }
        suppress_native_taskbar_hwnd(tray);
        SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(false, Ordering::SeqCst);
        SHELL_TRAY_WAKE_ACTIVE.store(false, Ordering::SeqCst);
        debug!(
            hwnd = format_args!("0x{:X}", tray.0 as isize),
            "Re-suppressed Shell_TrayWnd (alpha=0, click-through, SW_HIDE) after overflow wake"
        );
        return;
    }

    restore_shell_tray_exstyle_inner(tray, false);
    debug!(
        hwnd = format_args!("0x{:X}", tray.0 as isize),
        "Slept Shell_TrayWnd and restored GWL_EXSTYLE after overflow wake"
    );
}

/// Re-hides native taskbars after `TaskbarCreated` or `WM_DISPLAYCHANGE` without overwriting
/// the saved initial `ABM_GETSTATE` or saved original `GWL_EXSTYLE`.
pub fn rehide_native_taskbar_if_active() {
    if !TASKBAR_HIDDEN.load(Ordering::SeqCst) {
        return;
    }

    restore_and_hide_overflow_donor(None, true);
    sleep_shell_tray_after_overflow_wake();

    if RELEASE_WORK_AREA.load(Ordering::SeqCst) {
        set_appbar_autohide_if_needed();
    }

    let (handles, count) = collect_native_taskbars();
    for &hwnd in &handles[..count] {
        suppress_native_taskbar_hwnd(hwnd);
    }
}

fn restore_single_native_taskbar(hwnd: HWND, force_strip_untracked: bool) {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }

    let saved = SAVED_TASKBARS.take(hwnd.0 as isize);
    unsafe {
        let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if ((cur_ex as u32) & WS_EX_LAYERED.0) != 0 {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }

        if let Some(s) = saved {
            let restored_ex = compute_restored_taskbar_ex_style(Some(s.orig_ex_style), cur_ex);
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, restored_ex);
            if ((s.orig_ex_style as u32) & WS_EX_LAYERED.0) != 0
                && s.had_layered_attrs
                && !should_force_strip_layered_ex_style(
                    s.orig_ex_style,
                    s.orig_lwa_flags,
                    s.orig_alpha,
                )
            {
                let _ = SetLayeredWindowAttributes(
                    hwnd,
                    COLORREF(s.orig_color_key),
                    s.orig_alpha,
                    LAYERED_WINDOW_ATTRIBUTES_FLAGS(s.orig_lwa_flags),
                );
            }
        } else if force_strip_untracked {
            let stripped = compute_restored_taskbar_ex_style(None, cur_ex);
            if stripped != cur_ex {
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, stripped);
            }
        }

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
        let _ = RedrawWindow(
            Some(hwnd),
            None,
            None,
            RDW_ERASE | RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
    }
}

fn restore_native_taskbars_inner(restore_appbar_state: bool, force_strip_untracked: bool) {
    NATIVE_TRAY_PROBE_DEPTH.store(0, Ordering::SeqCst);
    restore_and_hide_overflow_donor(None, true);
    if force_strip_untracked {
        let (donors, donor_count) = collect_overflow_donor_windows();
        for &hwnd in &donors[..donor_count] {
            strip_zero_alpha_layered_style(hwnd);
        }
    }

    // If `--no-hide-native` mode temporarily woke Shell_TrayWnd, restore its wake metadata first.
    if SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        if let Some(tray) = primary_taskbar_hwnd() {
            if SAVED_TASKBARS.contains(tray.0 as isize) {
                let saved_hwnd = SHELL_TRAY_WAKE_HWND.swap(0, Ordering::SeqCst);
                let has_rect = SHELL_TRAY_ORIG_HAS_RECT.swap(false, Ordering::SeqCst);
                if has_rect && (saved_hwnd == 0 || saved_hwnd == tray.0 as isize) {
                    restore_saved_window_rect(
                        tray,
                        SHELL_TRAY_ORIG_LEFT.load(Ordering::SeqCst),
                        SHELL_TRAY_ORIG_TOP.load(Ordering::SeqCst),
                        SHELL_TRAY_ORIG_WIDTH.load(Ordering::SeqCst),
                        SHELL_TRAY_ORIG_HEIGHT.load(Ordering::SeqCst),
                    );
                }
                SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(false, Ordering::SeqCst);
                SHELL_TRAY_WAKE_ACTIVE.store(false, Ordering::SeqCst);
            } else {
                restore_shell_tray_exstyle_inner(tray, force_strip_untracked);
            }
        } else if SHELL_TRAY_WAKE_ACTIVE.swap(false, Ordering::SeqCst) {
            SHELL_TRAY_WAKE_HWND.store(0, Ordering::SeqCst);
            SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(false, Ordering::SeqCst);
            SHELL_TRAY_ORIG_HAS_RECT.store(false, Ordering::SeqCst);
        }
    }

    let (handles, count) = collect_native_taskbars();
    for &hwnd in &handles[..count] {
        restore_single_native_taskbar(hwnd, force_strip_untracked);
    }
    SAVED_TASKBARS.clear_all();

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
    NATIVE_TRAY_PROBE_DEPTH.store(0, Ordering::SeqCst);
    restore_and_hide_overflow_donor(None, true);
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
            SHELL_TRAY_ORIG_HAS_RECT.store(false, Ordering::SeqCst);
        }
    }
}

/// Unconditionally shows native Windows taskbars (used by the `--restore` CLI recovery command).
pub fn restore_native_taskbar_force() {
    NATIVE_TRAY_PROBE_DEPTH.store(0, Ordering::SeqCst);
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

    pub fn begin_native_tray_probe() {
        begin_native_tray_probe();
    }

    pub fn end_native_tray_probe() {
        end_native_tray_probe();
    }

    pub fn enter_native_tray_probe() -> NativeTrayProbeGuard {
        enter_native_tray_probe()
    }

    pub fn is_native_tray_probe_active() -> bool {
        is_native_tray_probe_active()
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

        let donor_pass = compute_donor_ex_style(orig, false);
        assert_ne!((donor_pass as u32) & WS_EX_LAYERED.0, 0);
        assert_ne!((donor_pass as u32) & WS_EX_TRANSPARENT.0, 0);
        assert_ne!((donor_pass as u32) & WS_EX_TOPMOST.0, 0);

        let donor_hit = compute_donor_ex_style(donor_pass, true);
        assert_ne!((donor_hit as u32) & WS_EX_LAYERED.0, 0);
        assert_eq!((donor_hit as u32) & WS_EX_TRANSPARENT.0, 0);
        assert_ne!((donor_hit as u32) & WS_EX_TOPMOST.0, 0);
    }

    #[test]
    fn reactive_suppression_policy_and_probe_refcounting() {
        assert!(should_reactively_suppress_taskbar(true, false, "Shell_TrayWnd"));
        assert!(should_reactively_suppress_taskbar(
            true,
            false,
            "Shell_SecondaryTrayWnd"
        ));
        assert!(!should_reactively_suppress_taskbar(true, true, "Shell_TrayWnd"));
        assert!(!should_reactively_suppress_taskbar(
            true,
            true,
            "Shell_SecondaryTrayWnd"
        ));
        assert!(!should_reactively_suppress_taskbar(false, false, "Shell_TrayWnd"));
        assert!(!should_reactively_suppress_taskbar(true, false, "Notepad"));
        assert!(is_native_taskbar_class_utf16(SHELL_TRAY_W));
        assert!(is_native_taskbar_class_utf16(SHELL_SECONDARY_TRAY_W));
        assert!(!is_native_taskbar_class_utf16(&[b'N' as u16, b'o' as u16]));

        // Verify nested RAII probe ref-counting without touching any real taskbar window.
        assert!(!TASKBAR_HIDDEN.load(Ordering::SeqCst));
        assert!(!NativeTaskbarGuard::is_native_tray_probe_active());
        {
            let _outer = NativeTaskbarGuard::enter_native_tray_probe();
            assert!(NativeTaskbarGuard::is_native_tray_probe_active());
            {
                let _inner = NativeTaskbarGuard::enter_native_tray_probe();
                assert!(NativeTaskbarGuard::is_native_tray_probe_active());
            }
            assert!(NativeTaskbarGuard::is_native_tray_probe_active());
        }
        assert!(!NativeTaskbarGuard::is_native_tray_probe_active());

        // Extra end_native_tray_probe saturates cleanly at 0.
        NativeTaskbarGuard::begin_native_tray_probe();
        assert!(NativeTaskbarGuard::is_native_tray_probe_active());
        NativeTaskbarGuard::end_native_tray_probe();
        assert!(!NativeTaskbarGuard::is_native_tray_probe_active());
        NativeTaskbarGuard::end_native_tray_probe();
        assert!(!NativeTaskbarGuard::is_native_tray_probe_active());
    }

    #[test]
    fn saved_taskbar_table_preserves_original_ex_style_and_sanitizes_zero_alpha() {
        let table = SavedTaskbarTable::new();
        let orig_ex = (WS_EX_TOPMOST.0) as isize;
        let suppressed_ex = compute_suppressed_taskbar_ex_style(orig_ex);
        assert_ne!((suppressed_ex as u32) & WS_EX_LAYERED.0, 0);
        assert_ne!((suppressed_ex as u32) & WS_EX_TRANSPARENT.0, 0);

        let first = SavedTaskbarStyle {
            hwnd_raw: 0x1001,
            orig_ex_style: orig_ex,
            had_layered_attrs: false,
            orig_color_key: 0,
            orig_alpha: 255,
            orig_lwa_flags: 0,
        };
        assert!(table.record_once(first, |_| true));
        // Repeated save for same HWND must NOT overwrite saved original ex_style.
        let overwrite_attempt = SavedTaskbarStyle {
            hwnd_raw: 0x1001,
            orig_ex_style: suppressed_ex,
            had_layered_attrs: true,
            orig_color_key: 0,
            orig_alpha: 0,
            orig_lwa_flags: LWA_ALPHA.0,
        };
        assert!(!table.record_once(overwrite_attempt, |_| true));

        let restored = table.take(0x1001).expect("saved style present");
        assert_eq!(
            compute_restored_taskbar_ex_style(Some(restored.orig_ex_style), suppressed_ex),
            orig_ex
        );
        assert!(!table.contains(0x1001));

        // `--restore` fallback (no saved entry) cleanly strips WS_EX_LAYERED | WS_EX_TRANSPARENT.
        assert_eq!(compute_restored_taskbar_ex_style(None, suppressed_ex), orig_ex);

        // Pre-existing leftover zero-alpha layered style from an unclean exit is sanitized.
        let dirty = SavedTaskbarStyle {
            hwnd_raw: 0x2002,
            orig_ex_style: suppressed_ex,
            had_layered_attrs: true,
            orig_color_key: 0,
            orig_alpha: 0,
            orig_lwa_flags: LWA_ALPHA.0,
        };
        assert!(table.record_once(dirty, |_| true));
        let sanitized = table.take(0x2002).expect("sanitized style present");
        assert_eq!(sanitized.orig_ex_style, orig_ex);
        assert!(!sanitized.had_layered_attrs);
        assert_eq!(sanitized.orig_alpha, 255);
    }
}
