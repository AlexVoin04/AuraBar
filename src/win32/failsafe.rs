use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, Ordering};

use tracing::{debug, info, warn};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, DeleteObject, EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow,
    RedrawWindow, SetWindowRgn, HDC, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT,
    CTRL_SHUTDOWN_EVENT,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_BACK,
};
use windows::Win32::UI::Shell::{SHAppBarMessage, ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, FindWindowExW, FindWindowW, GetClassNameW, GetLayeredWindowAttributes,
    GetWindowLongPtrW, GetWindowRect, IsWindow, IsWindowVisible, PostMessageW, PostThreadMessageW,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW,
    GWL_EXSTYLE, HWND_TOPMOST, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, SPIF_SENDCHANGE,
    SPI_SETWORKAREA, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, WA_INACTIVE, WM_ACTIVATE, WM_CLOSE,
    WM_MOUSEMOVE, WM_QUIT, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TRANSPARENT,
};

use crate::win32::monitor::RectPx;

pub const EMERGENCY_HOTKEY_ID: i32 = 0xA0BA;

const MAX_TASKBAR_WINDOWS: usize = 16;
const MAX_OVERFLOW_DONOR_WINDOWS: usize = 16;
const MAX_WORK_AREA_MONITORS: usize = 16;
const SAVED_SLOT_CLAIMING: isize = -1;
const WORK_AREA_REAPPLY_COOLDOWN_MS: u64 = 250;
const OVERFLOW_DONOR_CLASSES: &[PCWSTR] = &[
    w!("TopLevelWindowForOverflowXamlIsland"),
    w!("NotifyIconOverflowWindow"),
];
const XAML_BRIDGE_CLASS_W: PCWSTR = w!("Windows.UI.Composition.DesktopWindowContentBridge");
const XAML_BRIDGE_UTF16: &[u16] = &[
    b'W' as u16, b'i' as u16, b'n' as u16, b'd' as u16, b'o' as u16, b'w' as u16, b's' as u16,
    b'.' as u16, b'U' as u16, b'I' as u16, b'.' as u16, b'C' as u16, b'o' as u16, b'm' as u16,
    b'p' as u16, b'o' as u16, b's' as u16, b'i' as u16, b't' as u16, b'i' as u16, b'o' as u16,
    b'n' as u16, b'.' as u16, b'D' as u16, b'e' as u16, b's' as u16, b'k' as u16, b't' as u16,
    b'o' as u16, b'p' as u16, b'W' as u16, b'i' as u16, b'n' as u16, b'd' as u16, b'o' as u16,
    b'w' as u16, b'C' as u16, b'o' as u16, b'n' as u16, b't' as u16, b'e' as u16, b'n' as u16,
    b't' as u16, b'B' as u16, b'r' as u16, b'i' as u16, b'd' as u16, b'g' as u16, b'e' as u16,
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

/// Original monitor bounds and work area saved once per `HMONITOR` before AuraBar
/// releases the full monitor work area via `SystemParametersInfoW(SPI_SETWORKAREA, ...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SavedWorkArea {
    pub hmonitor_raw: isize,
    pub monitor_rect: RectPx,
    pub orig_work_rect: RectPx,
}

struct SavedWorkAreaSlot {
    hmonitor: AtomicIsize,
    mon_left: AtomicI32,
    mon_top: AtomicI32,
    mon_right: AtomicI32,
    mon_bottom: AtomicI32,
    work_left: AtomicI32,
    work_top: AtomicI32,
    work_right: AtomicI32,
    work_bottom: AtomicI32,
}

impl SavedWorkAreaSlot {
    const fn new() -> Self {
        Self {
            hmonitor: AtomicIsize::new(0),
            mon_left: AtomicI32::new(0),
            mon_top: AtomicI32::new(0),
            mon_right: AtomicI32::new(0),
            mon_bottom: AtomicI32::new(0),
            work_left: AtomicI32::new(0),
            work_top: AtomicI32::new(0),
            work_right: AtomicI32::new(0),
            work_bottom: AtomicI32::new(0),
        }
    }

    fn store_rects(&self, mon: RectPx, work: RectPx) {
        self.mon_left.store(mon.left, Ordering::SeqCst);
        self.mon_top.store(mon.top, Ordering::SeqCst);
        self.mon_right.store(mon.right, Ordering::SeqCst);
        self.mon_bottom.store(mon.bottom, Ordering::SeqCst);
        self.work_left.store(work.left, Ordering::SeqCst);
        self.work_top.store(work.top, Ordering::SeqCst);
        self.work_right.store(work.right, Ordering::SeqCst);
        self.work_bottom.store(work.bottom, Ordering::SeqCst);
    }

    fn load_rects(&self) -> (RectPx, RectPx) {
        let mon = RectPx::new(
            self.mon_left.load(Ordering::SeqCst),
            self.mon_top.load(Ordering::SeqCst),
            self.mon_right.load(Ordering::SeqCst),
            self.mon_bottom.load(Ordering::SeqCst),
        );
        let work = RectPx::new(
            self.work_left.load(Ordering::SeqCst),
            self.work_top.load(Ordering::SeqCst),
            self.work_right.load(Ordering::SeqCst),
            self.work_bottom.load(Ordering::SeqCst),
        );
        (mon, work)
    }
}

/// Lock-free, allocation-free, panic/signal-safe table tracking original per-monitor `rcWork`.
pub struct SavedWorkAreaTable {
    slots: [SavedWorkAreaSlot; MAX_WORK_AREA_MONITORS],
}

impl Default for SavedWorkAreaTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SavedWorkAreaTable {
    pub const fn new() -> Self {
        Self {
            slots: [
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
                SavedWorkAreaSlot::new(),
            ],
        }
    }

    /// Saves `entry` if `entry.hmonitor_raw` is not yet tracked (or if its `monitor_rect`
    /// changed due to a display resolution change). Never overwrites a saved `orig_work_rect`
    /// when `monitor_rect` is unchanged.
    pub fn record_once(&self, entry: SavedWorkArea) -> bool {
        if entry.hmonitor_raw == 0 || entry.hmonitor_raw == SAVED_SLOT_CLAIMING {
            return false;
        }
        for slot in &self.slots {
            let cur = slot.hmonitor.load(Ordering::SeqCst);
            if cur == entry.hmonitor_raw {
                let (saved_mon, _) = slot.load_rects();
                if saved_mon == entry.monitor_rect {
                    return false;
                }
                if slot
                    .hmonitor
                    .compare_exchange(
                        cur,
                        SAVED_SLOT_CLAIMING,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
                {
                    slot.store_rects(entry.monitor_rect, entry.orig_work_rect);
                    slot.hmonitor.store(entry.hmonitor_raw, Ordering::SeqCst);
                    return true;
                }
                return false;
            }
        }
        for slot in &self.slots {
            if slot
                .hmonitor
                .compare_exchange(0, SAVED_SLOT_CLAIMING, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                slot.store_rects(entry.monitor_rect, entry.orig_work_rect);
                slot.hmonitor.store(entry.hmonitor_raw, Ordering::SeqCst);
                return true;
            }
        }
        false
    }

    pub fn get(&self, hmonitor_raw: isize) -> Option<SavedWorkArea> {
        if hmonitor_raw == 0 || hmonitor_raw == SAVED_SLOT_CLAIMING {
            return None;
        }
        for slot in &self.slots {
            if slot.hmonitor.load(Ordering::SeqCst) == hmonitor_raw {
                let (monitor_rect, orig_work_rect) = slot.load_rects();
                if slot.hmonitor.load(Ordering::SeqCst) == hmonitor_raw {
                    return Some(SavedWorkArea {
                        hmonitor_raw,
                        monitor_rect,
                        orig_work_rect,
                    });
                }
            }
        }
        None
    }

    /// Allocation-free drain of all saved work-area entries into a caller-provided stack array.
    pub fn take_all(&self, out: &mut [SavedWorkArea; MAX_WORK_AREA_MONITORS]) -> usize {
        let mut count = 0usize;
        for slot in &self.slots {
            let cur = slot.hmonitor.load(Ordering::SeqCst);
            if cur != 0
                && cur != SAVED_SLOT_CLAIMING
                && slot
                    .hmonitor
                    .compare_exchange(
                        cur,
                        SAVED_SLOT_CLAIMING,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
            {
                let (monitor_rect, orig_work_rect) = slot.load_rects();
                if count < out.len() {
                    out[count] = SavedWorkArea {
                        hmonitor_raw: cur,
                        monitor_rect,
                        orig_work_rect,
                    };
                    count += 1;
                }
                slot.store_rects(RectPx::default(), RectPx::default());
                slot.hmonitor.store(0, Ordering::SeqCst);
            }
        }
        count
    }

    pub fn clear_all(&self) {
        let mut scratch = [SavedWorkArea::default(); MAX_WORK_AREA_MONITORS];
        let _ = self.take_all(&mut scratch);
    }
}

static SAVED_TASKBARS: SavedTaskbarTable = SavedTaskbarTable::new();
static SAVED_WORK_AREAS: SavedWorkAreaTable = SavedWorkAreaTable::new();
static PRIMARY_TASKBAR_HWND: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_HIDDEN: AtomicBool = AtomicBool::new(false);
static RELEASE_WORK_AREA: AtomicBool = AtomicBool::new(false);
static APPLYING_WORK_AREA: AtomicBool = AtomicBool::new(false);
static LAST_WORK_AREA_APPLY_TICK: AtomicU64 = AtomicU64::new(0);
static COORDINATOR_HWND: AtomicIsize = AtomicIsize::new(0);
static MAIN_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static NATIVE_TRAY_PROBE_DEPTH: AtomicU32 = AtomicU32::new(0);

static SHELL_TRAY_WAKE_ACTIVE: AtomicBool = AtomicBool::new(false);
static SHELL_TRAY_HIT_TEST_ACTIVE: AtomicBool = AtomicBool::new(false);
static SHELL_TRAY_WAKE_HWND: AtomicIsize = AtomicIsize::new(0);
static SHELL_TRAY_WOKE_BRIDGE_HWND: AtomicIsize = AtomicIsize::new(0);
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
static OVERFLOW_DONOR_HAS_CUSTOM_RGN: AtomicBool = AtomicBool::new(false);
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

/// Returns `true` when `class_name` identifies the primary Windows taskbar (`Shell_TrayWnd`),
/// which must stay `IsWindowVisible == true` (with `alpha = 0` and `WS_EX_TRANSPARENT`) so its
/// XAML UIA tree remains continuously readable without `SW_HIDE`.
pub fn is_primary_native_taskbar_class(class_name: &str) -> bool {
    class_name == "Shell_TrayWnd"
}

/// Returns `true` when suppressing `class_name` should also call `ShowWindow(SW_HIDE)`.
/// Only secondary taskbars (`Shell_SecondaryTrayWnd`, which have no system tray chevron) use
/// `SW_HIDE`; primary `Shell_TrayWnd` stays `visible = true` with `alpha = 0` + click-through.
pub fn should_sw_hide_native_taskbar(class_name: &str) -> bool {
    class_name == "Shell_SecondaryTrayWnd"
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

/// Opacity used for passive click-through donor suppression (`WS_EX_TRANSPARENT` set).
pub const DONOR_PASS_THROUGH_ALPHA: u8 = 0;

/// Minimum non-zero opacity used when a donor window (`Shell_TrayWnd` or overflow island)
/// must accept `WindowFromPoint` / `SendInput` hit-testing while remaining visually invisible.
/// `LWA_ALPHA = 0` is strictly forbidden during hit-test because Windows passes clicks through.
pub const DONOR_HIT_TEST_ALPHA: u8 = 1;

/// Pure helper computing the `LWA_ALPHA` byte for a donor window.
/// Never returns `0` when `hit_testable == true`.
pub fn compute_donor_lwa_alpha(hit_testable: bool) -> u8 {
    if hit_testable {
        DONOR_HIT_TEST_ALPHA
    } else {
        DONOR_PASS_THROUGH_ALPHA
    }
}

/// Pure helper computing the temporary extended window style for an invisible donor window.
/// Always sets `WS_EX_LAYERED`; clears `WS_EX_TRANSPARENT` only when `hit_testable` is `true`
/// so a synthetic right-click can reach the icon.
pub fn compute_donor_ex_style(orig_ex: isize, hit_testable: bool) -> isize {
    let with_layered = orig_ex | (WS_EX_LAYERED.0 as isize);
    if hit_testable {
        with_layered & !(WS_EX_TRANSPARENT.0 as isize)
    } else {
        with_layered | (WS_EX_TRANSPARENT.0 as isize)
    }
}

/// Pure helper deciding whether reactive WinEvent taskbar suppression may rewrite `LWA_ALPHA`
/// back to `0` on `Shell_TrayWnd`. Returns `false` while `Shell_TrayWnd` is armed for a
/// hit-testable RMB click (`LWA_ALPHA = 1`, no `WS_EX_TRANSPARENT`).
pub fn should_reactive_probe_force_zero_alpha(shell_tray_hit_test_active: bool) -> bool {
    !shell_tray_hit_test_active
}

/// Pure helper deciding whether `--restore` / emergency cleanup should strip `WS_EX_LAYERED`
/// and `WS_EX_TRANSPARENT` left behind with `LWA_ALPHA <= 1` after an unclean exit.
pub fn should_force_strip_layered_ex_style(cur_ex: isize, lwa_flags: u32, alpha: u8) -> bool {
    ((cur_ex as u32) & WS_EX_LAYERED.0) != 0
        && (lwa_flags & LWA_ALPHA.0) != 0
        && alpha <= DONOR_HIT_TEST_ALPHA
}

/// Pure helper removing temporary `WS_EX_LAYERED | WS_EX_TRANSPARENT` bits.
pub fn compute_stripped_layered_ex_style(cur_ex: isize) -> isize {
    cur_ex & !((WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize)
}

/// Pure helper computing the native docked work area (`rcWork`) for a monitor given its
/// full bounds (`monitor_rect`), the optional rect of a native taskbar docked on that monitor,
/// and whether Windows native taskbar auto-hide (`ABS_AUTOHIDE`) is enabled.
///
/// Used both by `--restore` (which runs in a fresh process with no saved `rcWork`) and to
/// sanitize a leftover full-screen `rcWork` after an unclean exit.
pub fn compute_default_work_area_for_monitor(
    monitor_rect: RectPx,
    taskbar_rect: Option<RectPx>,
    autohide_enabled: bool,
) -> RectPx {
    if autohide_enabled || monitor_rect.width() <= 0 || monitor_rect.height() <= 0 {
        return monitor_rect;
    }
    let Some(tb) = taskbar_rect else {
        return monitor_rect;
    };
    if tb.width() <= 0 || tb.height() <= 0 || !tb.intersects(&monitor_rect) {
        return monitor_rect;
    }

    const EDGE_TOL: i32 = 6;
    let mon_w = monitor_rect.width();
    let mon_h = monitor_rect.height();

    // Bottom-docked taskbar (standard Windows 11 position).
    if tb.bottom >= monitor_rect.bottom - EDGE_TOL
        && tb.top > monitor_rect.top
        && tb.width() >= mon_w / 2
        && tb.height() < mon_h / 2
    {
        return RectPx::new(
            monitor_rect.left,
            monitor_rect.top,
            monitor_rect.right,
            tb.top.clamp(monitor_rect.top + 1, monitor_rect.bottom),
        );
    }

    // Top-docked taskbar.
    if tb.top <= monitor_rect.top + EDGE_TOL
        && tb.bottom < monitor_rect.bottom
        && tb.width() >= mon_w / 2
        && tb.height() < mon_h / 2
    {
        return RectPx::new(
            monitor_rect.left,
            tb.bottom.clamp(monitor_rect.top, monitor_rect.bottom - 1),
            monitor_rect.right,
            monitor_rect.bottom,
        );
    }

    // Left-docked taskbar.
    if tb.left <= monitor_rect.left + EDGE_TOL
        && tb.right < monitor_rect.right
        && tb.height() >= mon_h / 2
        && tb.width() < mon_w / 2
    {
        return RectPx::new(
            tb.right.clamp(monitor_rect.left, monitor_rect.right - 1),
            monitor_rect.top,
            monitor_rect.right,
            monitor_rect.bottom,
        );
    }

    // Right-docked taskbar.
    if tb.right >= monitor_rect.right - EDGE_TOL
        && tb.left > monitor_rect.left
        && tb.height() >= mon_h / 2
        && tb.width() < mon_w / 2
    {
        return RectPx::new(
            monitor_rect.left,
            monitor_rect.top,
            tb.left.clamp(monitor_rect.left + 1, monitor_rect.right),
            monitor_rect.bottom,
        );
    }

    monitor_rect
}

/// Pure helper shifting a collapsed auto-hidden `Shell_TrayWnd` rect (e.g. `(0, 1078, 1920, 1126)`)
/// back inside `monitor_bounds` (`(0, 1032, 1920, 1080)`) while preserving its width and height.
pub fn compute_uncollapsed_tray_rect(tray_rect: RectPx, monitor_bounds: RectPx) -> RectPx {
    let w = tray_rect.width();
    let h = tray_rect.height();
    if w <= 0 || h <= 0 || monitor_bounds.width() <= 0 || monitor_bounds.height() <= 0 {
        return tray_rect;
    }

    let mut left = tray_rect.left;
    let mut top = tray_rect.top;
    if top + h > monitor_bounds.bottom {
        top = (monitor_bounds.bottom - h).max(monitor_bounds.top);
    } else if top < monitor_bounds.top {
        top = monitor_bounds.top;
    }
    if left + w > monitor_bounds.right {
        left = (monitor_bounds.right - w).max(monitor_bounds.left);
    } else if left < monitor_bounds.left {
        left = monitor_bounds.left;
    }
    RectPx::new(left, top, left + w, top + h)
}

/// Pure guard deciding whether `WM_SETTINGCHANGE` (`wParam == SPI_SETWORKAREA`) should schedule
/// a debounced re-application of full-monitor work areas.
pub fn should_reapply_work_area_on_setting_change(
    release_active: bool,
    applying_now: bool,
    wparam: usize,
    any_monitor_shrunk: bool,
) -> bool {
    release_active && !applying_now && wparam == SPI_SETWORKAREA.0 as usize && any_monitor_shrunk
}

/// Returns `true` when AuraBar is actively suppressing native Windows taskbars.
pub fn is_taskbar_hidden() -> bool {
    TASKBAR_HIDDEN.load(Ordering::SeqCst)
}

/// Returns `true` when AuraBar is actively releasing full-monitor work area via `SPI_SETWORKAREA`.
pub fn is_work_area_release_active() -> bool {
    TASKBAR_HIDDEN.load(Ordering::SeqCst) && RELEASE_WORK_AREA.load(Ordering::SeqCst)
}

/// Returns `true` while AuraBar is inside a `SystemParametersInfoW(SPI_SETWORKAREA, ...)` call.
pub fn is_applying_work_area() -> bool {
    APPLYING_WORK_AREA.load(Ordering::SeqCst)
}

/// Returns `true` while `Shell_TrayWnd` is temporarily allowed to wake invisibly for tray probes
/// or armed as a hit-testable RMB donor (`LWA_ALPHA = 1`).
pub fn is_native_tray_probe_active() -> bool {
    NATIVE_TRAY_PROBE_DEPTH.load(Ordering::SeqCst) > 0
        || SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst)
        || SHELL_TRAY_HIT_TEST_ACTIVE.load(Ordering::SeqCst)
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
            suppress_native_taskbar_hwnd(tray, true);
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

/// Returns `true` while `Shell_TrayWnd` is temporarily hit-testable (`LWA_ALPHA = 1`, no
/// `WS_EX_TRANSPARENT`) for a `MainTray` right-click.
pub fn is_shell_tray_hit_test_active() -> bool {
    SHELL_TRAY_HIT_TEST_ACTIVE.load(Ordering::SeqCst)
}

/// Returns `true` while an overflow flyout donor window is temporarily layered invisibly.
pub fn is_overflow_donor_active() -> bool {
    OVERFLOW_DONOR_ACTIVE.load(Ordering::SeqCst)
}

/// Allocation-free collection of `Shell_TrayWnd` (`is_primary = true`) and all
/// `Shell_SecondaryTrayWnd` (`is_primary = false`) handles.
fn collect_native_taskbars() -> ([(HWND, bool); MAX_TASKBAR_WINDOWS], usize) {
    let mut handles = [(HWND::default(), false); MAX_TASKBAR_WINDOWS];
    let mut count = 0usize;

    unsafe {
        if let Ok(primary) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) {
            if !primary.is_invalid() && count < MAX_TASKBAR_WINDOWS {
                handles[count] = (primary, true);
                count += 1;
            }
        }

        let mut prev: Option<HWND> = None;
        while count < MAX_TASKBAR_WINDOWS {
            match FindWindowExW(None, prev, w!("Shell_SecondaryTrayWnd"), PCWSTR::null()) {
                Ok(hwnd) if !hwnd.is_invalid() => {
                    handles[count] = (hwnd, false);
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

struct WorkAreaApplyGuard;

impl WorkAreaApplyGuard {
    fn enter() -> Option<Self> {
        if APPLYING_WORK_AREA
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            Some(Self)
        } else {
            None
        }
    }
}

impl Drop for WorkAreaApplyGuard {
    fn drop(&mut self) {
        APPLYING_WORK_AREA.store(false, Ordering::SeqCst);
    }
}

struct MonitorWorkAreaCollector {
    items: [(HMONITOR, RectPx, RectPx); MAX_WORK_AREA_MONITORS],
    count: usize,
}

unsafe extern "system" fn monitor_work_area_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let ctx = &mut *(data.0 as *mut MonitorWorkAreaCollector);
    if ctx.count >= MAX_WORK_AREA_MONITORS {
        return BOOL(0);
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(hmonitor, &mut info).as_bool() {
        ctx.items[ctx.count] = (
            hmonitor,
            RectPx::from(info.rcMonitor),
            RectPx::from(info.rcWork),
        );
        ctx.count += 1;
    }
    BOOL(1)
}

/// Allocation-free collection of `(HMONITOR, rcMonitor, rcWork)` for all connected displays.
fn collect_monitor_work_areas() -> ([(HMONITOR, RectPx, RectPx); MAX_WORK_AREA_MONITORS], usize) {
    let mut ctx = MonitorWorkAreaCollector {
        items: [(HMONITOR::default(), RectPx::default(), RectPx::default()); MAX_WORK_AREA_MONITORS],
        count: 0,
    };
    let ptr = (&mut ctx as *mut MonitorWorkAreaCollector) as isize;
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(monitor_work_area_enum_proc), LPARAM(ptr));
    }
    (ctx.items, ctx.count)
}

/// Read-only query checking whether the user already enabled Windows native taskbar auto-hide
/// (`ABS_AUTOHIDE`) prior to launching AuraBar. AuraBar NEVER mutates `ABM_SETSTATE`.
pub fn is_windows_autohide_enabled() -> bool {
    let Some(tray) = primary_taskbar_hwnd() else {
        return false;
    };
    let mut abd = APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        hWnd: tray,
        ..Default::default()
    };
    let state = unsafe { SHAppBarMessage(ABM_GETSTATE, &mut abd) } as u32;
    (state & ABS_AUTOHIDE) != 0
}

fn find_taskbar_rect_for_monitor(
    target_hmon: HMONITOR,
    taskbars: &[(HWND, bool)],
) -> Option<RectPx> {
    for &(hwnd, _) in taskbars {
        if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            continue;
        }
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if hmon == target_hmon {
            let mut r = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut r).is_ok() } {
                let rect = RectPx::from(r);
                if rect.width() > 0 && rect.height() > 0 {
                    return Some(rect);
                }
            }
        }
    }
    None
}

fn set_monitor_work_area(rect: RectPx) -> bool {
    if rect.width() <= 0 || rect.height() <= 0 {
        return false;
    }
    let mut win_rect: RECT = rect.into();
    unsafe {
        SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some((&mut win_rect as *mut RECT).cast::<c_void>()),
            SPIF_SENDCHANGE,
        )
        .is_ok()
    }
}

/// Returns `true` when at least one connected monitor currently has `rcWork != rcMonitor`.
pub fn any_monitor_work_area_needs_release() -> bool {
    let (monitors, count) = collect_monitor_work_areas();
    monitors[..count]
        .iter()
        .any(|&(_, mon_rect, work_rect)| work_rect != mon_rect)
}

/// Saves each monitor's original `rcWork` once and expands its work area to full `rcMonitor`
/// using `SystemParametersInfoW(SPI_SETWORKAREA, ..., SPIF_SENDCHANGE)` — without enabling
/// `ABS_AUTOHIDE`, so `Shell_TrayWnd` and its `DesktopWindowContentBridge` stay permanently live.
///
/// Returns the number of monitors whose work area was updated.
fn apply_full_monitor_work_areas(respect_cooldown: bool) -> usize {
    let Some(_guard) = WorkAreaApplyGuard::enter() else {
        return 0;
    };

    if respect_cooldown {
        let now = unsafe { GetTickCount64() };
        let prev = LAST_WORK_AREA_APPLY_TICK.load(Ordering::SeqCst);
        if prev != 0 && now.saturating_sub(prev) < WORK_AREA_REAPPLY_COOLDOWN_MS {
            return 0;
        }
    }

    let (monitors, mon_count) = collect_monitor_work_areas();
    let (taskbars, tb_count) = collect_native_taskbars();
    let autohide = is_windows_autohide_enabled();

    let mut changed = 0usize;
    for &(hmon, mon_rect, cur_work) in &monitors[..mon_count] {
        let tb_rect = find_taskbar_rect_for_monitor(hmon, &taskbars[..tb_count]);
        let orig_work = if cur_work == mon_rect && !autohide {
            compute_default_work_area_for_monitor(mon_rect, tb_rect, false)
        } else {
            cur_work
        };
        SAVED_WORK_AREAS.record_once(SavedWorkArea {
            hmonitor_raw: hmon.0 as isize,
            monitor_rect: mon_rect,
            orig_work_rect: orig_work,
        });

        if cur_work != mon_rect && set_monitor_work_area(mon_rect) {
            changed += 1;
            debug!(
                hmonitor = hmon.0 as isize,
                prev_work = ?cur_work,
                new_work = ?mon_rect,
                "Released monitor work area via SPI_SETWORKAREA"
            );
        }
    }

    if changed > 0 {
        LAST_WORK_AREA_APPLY_TICK.store(unsafe { GetTickCount64() }, Ordering::SeqCst);
    }
    changed
}

/// Re-applies full-monitor `SPI_SETWORKAREA` if `explorer.exe` shrank any monitor's `rcWork`
/// back while AuraBar is running (`WM_SETTINGCHANGE`, `WM_DISPLAYCHANGE`, `TaskbarCreated`).
/// Returns the number of monitors updated.
pub fn reapply_full_monitor_work_areas_if_needed() -> usize {
    if !is_work_area_release_active() {
        return 0;
    }
    apply_full_monitor_work_areas(true)
}

/// Allocation-free, panic/signal-safe restoration of every monitor's `rcWork`.
/// Uses the exact saved `orig_work_rect` when available; when `recompute_for_unsaved` is `true`
/// (e.g. `--restore` or after a monitor resolution change), recomputes standard docked `rcWork`
/// by subtracting each monitor's native taskbar rect and broadcasts `SPIF_SENDCHANGE`.
fn restore_work_areas(recompute_for_unsaved: bool) {
    let _guard = WorkAreaApplyGuard::enter();

    let (monitors, mon_count) = collect_monitor_work_areas();
    let (taskbars, tb_count) = collect_native_taskbars();
    let autohide = is_windows_autohide_enabled();

    let mut saved_buf = [SavedWorkArea::default(); MAX_WORK_AREA_MONITORS];
    let saved_count = SAVED_WORK_AREAS.take_all(&mut saved_buf);

    for &(hmon, mon_rect, cur_work) in &monitors[..mon_count] {
        let hmon_raw = hmon.0 as isize;
        let saved_match = saved_buf[..saved_count]
            .iter()
            .find(|s| s.hmonitor_raw == hmon_raw && s.monitor_rect == mon_rect)
            .copied();

        let target_work = if let Some(s) = saved_match {
            s.orig_work_rect
        } else if recompute_for_unsaved {
            let tb_rect = find_taskbar_rect_for_monitor(hmon, &taskbars[..tb_count]);
            compute_default_work_area_for_monitor(mon_rect, tb_rect, autohide)
        } else {
            continue;
        };

        if cur_work != target_work {
            let _ = set_monitor_work_area(target_work);
        }
    }
}

struct XamlBridgeSearch {
    visible_bridge: HWND,
    any_bridge: HWND,
}

unsafe extern "system" fn find_xaml_bridge_child_proc(child: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut XamlBridgeSearch);
    let mut buf = [0u16; 64];
    let len = GetClassNameW(child, &mut buf) as usize;
    if len == XAML_BRIDGE_UTF16.len() && &buf[..len] == XAML_BRIDGE_UTF16 {
        if ctx.any_bridge.is_invalid() {
            ctx.any_bridge = child;
        }
        if IsWindowVisible(child).as_bool() {
            ctx.visible_bridge = child;
            return BOOL(0);
        }
    }
    BOOL(1)
}

/// Finds a child `Windows.UI.Composition.DesktopWindowContentBridge` inside `tray_hwnd`,
/// preferring a currently visible instance if more than one exists.
pub fn find_tray_xaml_bridge(tray_hwnd: HWND) -> Option<HWND> {
    if tray_hwnd.is_invalid() || !unsafe { IsWindow(Some(tray_hwnd)).as_bool() } {
        return None;
    }
    if let Ok(direct) =
        unsafe { FindWindowExW(Some(tray_hwnd), None, XAML_BRIDGE_CLASS_W, PCWSTR::null()) }
    {
        if !direct.is_invalid() && unsafe { IsWindowVisible(direct).as_bool() } {
            return Some(direct);
        }
    }
    let mut ctx = XamlBridgeSearch {
        visible_bridge: HWND::default(),
        any_bridge: HWND::default(),
    };
    let ptr = (&mut ctx as *mut XamlBridgeSearch) as isize;
    unsafe {
        let _ = EnumChildWindows(Some(tray_hwnd), Some(find_xaml_bridge_child_proc), LPARAM(ptr));
    }
    if !ctx.visible_bridge.is_invalid() {
        Some(ctx.visible_bridge)
    } else if !ctx.any_bridge.is_invalid() {
        Some(ctx.any_bridge)
    } else {
        None
    }
}

/// Checks whether `Shell_TrayWnd`'s `Windows.UI.Composition.DesktopWindowContentBridge` child is
/// currently visible (`Some(true)`), collapsed/hidden (`Some(false)`), or absent (`None`, classic taskbar).
pub fn is_tray_xaml_bridge_visible(tray_hwnd: HWND) -> Option<bool> {
    let bridge = find_tray_xaml_bridge(tray_hwnd)?;
    Some(unsafe { IsWindowVisible(bridge).as_bool() })
}

/// Safety net for users who had Windows native taskbar auto-hide (`ABS_AUTOHIDE`) enabled
/// manually before launching AuraBar: if `DesktopWindowContentBridge` is currently `vis=false`,
/// invisibly (`alpha=0`) shifts `Shell_TrayWnd` back onto its monitor edge and posts a wake
/// `WM_MOUSEMOVE`. Call `force_show_tray_xaml_bridge_if_still_hidden` if Explorer hasn't made
/// the bridge visible after a short non-blocking wait.
pub fn nudge_collapsed_shell_tray_for_bridge_wake(tray_hwnd: HWND) -> bool {
    if is_tray_xaml_bridge_visible(tray_hwnd) != Some(false) {
        return false;
    }
    let _ = wake_shell_tray_invisibly();
    unsafe {
        let cur_ex = GetWindowLongPtrW(tray_hwnd, GWL_EXSTYLE);
        let suppressed_ex = compute_suppressed_taskbar_ex_style(cur_ex);
        if suppressed_ex != cur_ex {
            let _ = SetWindowLongPtrW(tray_hwnd, GWL_EXSTYLE, suppressed_ex);
        }
        let _ = SetLayeredWindowAttributes(tray_hwnd, COLORREF(0), 0, LWA_ALPHA);

        let mut raw_rect = RECT::default();
        if GetWindowRect(tray_hwnd, &mut raw_rect).is_ok() {
            let cur_rect = RectPx::from(raw_rect);
            let hmon = MonitorFromWindow(tray_hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                let mon_bounds = RectPx::from(mi.rcMonitor);
                let target_rect = compute_uncollapsed_tray_rect(cur_rect, mon_bounds);
                if target_rect != cur_rect {
                    let _ = SetWindowPos(
                        tray_hwnd,
                        None,
                        target_rect.left,
                        target_rect.top,
                        target_rect.width(),
                        target_rect.height(),
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
                let cx = (target_rect.width() / 2).max(1) as u16 as usize;
                let cy = (target_rect.height() / 2).max(1) as u16 as usize;
                let lparam = LPARAM(((cy << 16) | cx) as isize);
                let _ = PostMessageW(Some(tray_hwnd), WM_MOUSEMOVE, WPARAM(0), lparam);
            }
        }
    }
    debug!(
        hwnd = format_args!("0x{:X}", tray_hwnd.0 as isize),
        "Nudged collapsed Shell_TrayWnd invisibly (alpha=0) to wake DesktopWindowContentBridge"
    );
    true
}

/// Last-resort wake when `DesktopWindowContentBridge` remained `vis=false` after nudging a
/// manually auto-hidden `Shell_TrayWnd`: shows the child bridge while `Shell_TrayWnd` stays
/// `LWA_ALPHA = 0` and records its HWND so `sleep_shell_tray_after_overflow_wake()` hides it back.
pub fn force_show_tray_xaml_bridge_if_still_hidden(tray_hwnd: HWND) -> bool {
    let Some(bridge) = find_tray_xaml_bridge(tray_hwnd) else {
        return false;
    };
    if unsafe { IsWindowVisible(bridge).as_bool() } {
        return true;
    }
    unsafe {
        // Re-assert alpha=0 on Shell_TrayWnd before unhiding the child XAML bridge.
        let _ = SetLayeredWindowAttributes(tray_hwnd, COLORREF(0), 0, LWA_ALPHA);
        SHELL_TRAY_WOKE_BRIDGE_HWND.store(bridge.0 as isize, Ordering::SeqCst);
        let _ = ShowWindow(bridge, SW_SHOWNOACTIVATE);
        IsWindowVisible(bridge).as_bool()
    }
}

fn hide_woke_xaml_bridge_if_any() {
    let raw = SHELL_TRAY_WOKE_BRIDGE_HWND.swap(0, Ordering::SeqCst);
    if raw != 0 {
        let bridge = HWND(raw as *mut _);
        if !bridge.is_invalid() && unsafe { IsWindow(Some(bridge)).as_bool() } {
            unsafe {
                let _ = ShowWindow(bridge, SW_HIDE);
            }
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

fn suppress_native_taskbar_hwnd(hwnd: HWND, is_primary: bool) {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }
    if is_primary {
        PRIMARY_TASKBAR_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
    }
    record_original_taskbar_style_once(hwnd);
    unsafe {
        let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let suppressed_ex = compute_suppressed_taskbar_ex_style(cur_ex);
        if suppressed_ex != cur_ex {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, suppressed_ex);
        }
        let alpha_ok = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA).is_ok();
        if is_primary {
            // Keep primary Shell_TrayWnd `IsWindowVisible == true` so its Windows 11 XAML
            // UIA tree stays permanently alive (25+ descendants) while 100% invisible (alpha=0)
            // and click-through (WS_EX_TRANSPARENT). Never call SW_HIDE on Shell_TrayWnd.
            if alpha_ok && !IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        } else {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn is_hwnd_already_suppressed(hwnd: HWND, is_primary: bool) -> bool {
    unsafe {
        let vis = IsWindowVisible(hwnd).as_bool();
        if is_primary {
            if !vis {
                return false;
            }
        } else if vis {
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
/// Re-applies `WS_EX_LAYERED | WS_EX_TRANSPARENT` + `LWA_ALPHA = 0` immediately whenever
/// `explorer.exe` attempts to reveal or move `Shell_TrayWnd` (WITHOUT calling `SW_HIDE`, so its
/// XAML UIA tree stays alive) or `Shell_SecondaryTrayWnd` (which also receives `SW_HIDE`).
/// Returns `true` when the taskbar was actively re-suppressed (so the coordinator should
/// re-assert `HWND_TOPMOST` on AuraBar's trigger/segments).
pub fn handle_native_taskbar_win_event(hwnd: HWND) -> bool {
    if !TASKBAR_HIDDEN.load(Ordering::SeqCst) || hwnd.is_invalid() {
        return false;
    }
    let hwnd_raw = hwnd.0 as isize;
    let is_primary = if hwnd_raw == PRIMARY_TASKBAR_HWND.load(Ordering::SeqCst) {
        true
    } else if SAVED_TASKBARS.contains(hwnd_raw) {
        false
    } else {
        let mut class_buf = [0u16; 32];
        let len = unsafe { GetClassNameW(hwnd, &mut class_buf) } as usize;
        if len == 0 || !is_native_taskbar_class_utf16(&class_buf[..len]) {
            return false;
        }
        let primary = &class_buf[..len] == SHELL_TRAY_W;
        if primary {
            PRIMARY_TASKBAR_HWND.store(hwnd_raw, Ordering::SeqCst);
        }
        primary
    };

    record_original_taskbar_style_once(hwnd);

    if is_primary && !should_reactive_probe_force_zero_alpha(SHELL_TRAY_HIT_TEST_ACTIVE.load(Ordering::SeqCst)) {
        // Shell_TrayWnd is actively armed for MainTray RMB hit-testing (LWA_ALPHA = 1, no
        // WS_EX_TRANSPARENT). Stand down completely so reactive WinEvents cannot roll it back.
        return false;
    }

    if is_native_tray_probe_active() {
        // Keep alpha=0 enforced even during a passive probe so Shell_TrayWnd never flashes.
        unsafe {
            let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if ((cur_ex as u32) & WS_EX_LAYERED.0) == 0 {
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cur_ex | (WS_EX_LAYERED.0 as isize));
            }
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        }
        return false;
    }

    if is_hwnd_already_suppressed(hwnd, is_primary) {
        return false;
    }

    suppress_native_taskbar_hwnd(hwnd, is_primary);
    true
}

fn hide_native_taskbar(release_work_area: bool) {
    RELEASE_WORK_AREA.store(release_work_area, Ordering::SeqCst);

    // Mark hidden BEFORE mutating styles/work-area so even a mid-loop panic restores everything.
    TASKBAR_HIDDEN.store(true, Ordering::SeqCst);

    let (handles, count) = collect_native_taskbars();
    for &(hwnd, is_primary) in &handles[..count] {
        suppress_native_taskbar_hwnd(hwnd, is_primary);
    }

    // Release full-monitor work area via SPI_SETWORKAREA instead of ABS_AUTOHIDE so
    // Shell_TrayWnd remains in its normal docked rect and DesktopWindowContentBridge stays vis=true.
    let work_areas_released = if release_work_area {
        apply_full_monitor_work_areas(false)
    } else {
        0
    };

    info!(
        count,
        release_work_area,
        work_areas_released,
        "Suppressed native Windows taskbars (primary visible+alpha0+click-through; SPI_SETWORKAREA without ABS_AUTOHIDE)"
    );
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
            let alpha = compute_donor_lwa_alpha(SHELL_TRAY_HIT_TEST_ACTIVE.load(Ordering::SeqCst));
            unsafe {
                let cur_ex = GetWindowLongPtrW(tray, GWL_EXSTYLE);
                if ((cur_ex as u32) & WS_EX_LAYERED.0) == 0 {
                    let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, cur_ex | (WS_EX_LAYERED.0 as isize));
                }
                let _ = SetLayeredWindowAttributes(tray, COLORREF(0), alpha, LWA_ALPHA);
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

/// Toggles `WS_EX_TRANSPARENT` and `LWA_ALPHA` (`1` when hit-testable, `0` when click-through)
/// on `Shell_TrayWnd`. When `hit_testable` is `true`, blocks reactive WinEvent rollback via
/// `SHELL_TRAY_HIT_TEST_ACTIVE`, strips `WS_EX_TRANSPARENT`, sets `LWA_ALPHA = 1` (never `0`),
/// and raises `Shell_TrayWnd` to `HWND_TOPMOST` without activating so synthetic clicks land cleanly.
pub fn set_shell_tray_hit_testable(hit_testable: bool) {
    if !hit_testable {
        SHELL_TRAY_HIT_TEST_ACTIVE.store(false, Ordering::SeqCst);
    }
    if !TASKBAR_HIDDEN.load(Ordering::SeqCst) && !SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        if hit_testable {
            SHELL_TRAY_HIT_TEST_ACTIVE.store(false, Ordering::SeqCst);
        }
        return;
    }
    let Some(tray) = primary_taskbar_hwnd() else {
        SHELL_TRAY_HIT_TEST_ACTIVE.store(false, Ordering::SeqCst);
        return;
    };
    record_original_taskbar_style_once(tray);
    if hit_testable {
        // Assert guard BEFORE mutating styles/Z-order so WinEvents cannot roll alpha back to 0.
        SHELL_TRAY_HIT_TEST_ACTIVE.store(true, Ordering::SeqCst);
    }
    let alpha = compute_donor_lwa_alpha(hit_testable);
    unsafe {
        let cur_ex = GetWindowLongPtrW(tray, GWL_EXSTYLE);
        let next_ex = compute_donor_ex_style(cur_ex, hit_testable);
        if next_ex != cur_ex {
            let _ = SetWindowLongPtrW(tray, GWL_EXSTYLE, next_ex);
        }
        let _ = SetLayeredWindowAttributes(tray, COLORREF(0), alpha, LWA_ALPHA);
        if hit_testable {
            let _ = SetWindowPos(
                tray,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
    debug!(
        hwnd = format_args!("0x{:X}", tray.0 as isize),
        hit_testable,
        alpha,
        "Updated Shell_TrayWnd hit-testable donor state"
    );
}

/// Prepares an overflow donor window (`TopLevelWindowForOverflowXamlIsland` /
/// `NotifyIconOverflowWindow`) invisibly with panic-safe original style and `RECT` metadata saved
/// before any mutation.
///
/// Uses `LWA_ALPHA = 1` (NEVER `0`) when `hit_testable == true` so Windows does not pass
/// `WindowFromPoint` / `SendInput` clicks through the donor window.
pub fn prepare_overflow_donor_invisibly(hwnd: HWND, hit_testable: bool) -> bool {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return false;
    }
    let hwnd_raw = hwnd.0 as isize;
    let alpha = compute_donor_lwa_alpha(hit_testable);

    if OVERFLOW_DONOR_ACTIVE.load(Ordering::SeqCst) {
        let saved_raw = OVERFLOW_DONOR_HWND.load(Ordering::SeqCst);
        if saved_raw == hwnd_raw {
            unsafe {
                if OVERFLOW_DONOR_HAS_CUSTOM_RGN.swap(false, Ordering::SeqCst) {
                    let _ = SetWindowRgn(hwnd, None, false);
                }
                let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let next_ex = compute_donor_ex_style(cur_ex, hit_testable);
                if next_ex != cur_ex {
                    let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex);
                }
                if SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA).is_err() {
                    return false;
                }
            }
            debug!(
                hwnd = format_args!("0x{hwnd_raw:X}"),
                hit_testable,
                alpha,
                "Updated active overflow donor layered state"
            );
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
    OVERFLOW_DONOR_HAS_CUSTOM_RGN.store(false, Ordering::SeqCst);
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
    let has_noredir = ((orig_ex as u32) & WS_EX_NOREDIRECTIONBITMAP.0) != 0;
    unsafe {
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex);
        if let Err(err) = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA) {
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
        alpha,
        has_noredir,
        orig_ex = format_args!("0x{orig_ex:X}"),
        new_ex = format_args!("0x{new_ex:X}"),
        "Prepared overflow donor invisibly"
    );
    true
}

/// Fallback hit-test helper for DirectComposition overflow islands (`WS_EX_NOREDIRECTIONBITMAP`)
/// if `WS_EX_LAYERED` + `LWA_ALPHA = 1` ever misses `WindowFromPoint`: restores original
/// `GWL_EXSTYLE` (without `WS_EX_LAYERED` / `WS_EX_TRANSPARENT`) and clips the window to a tiny
/// `2×2` pixel region right at `(local_x, local_y)` via `SetWindowRgn`, keeping the donor
/// visually imperceptible while guaranteeing hit-test delivery.
pub fn apply_overflow_donor_hit_test_rgn_fallback(
    hwnd: HWND,
    local_x: i32,
    local_y: i32,
) -> bool {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return false;
    }
    let hwnd_raw = hwnd.0 as isize;
    if !OVERFLOW_DONOR_ACTIVE.load(Ordering::SeqCst)
        || OVERFLOW_DONOR_HWND.load(Ordering::SeqCst) != hwnd_raw
    {
        return false;
    }
    let orig_ex = OVERFLOW_DONOR_ORIG_EXSTYLE.load(Ordering::SeqCst);
    let clean_ex = orig_ex & !(WS_EX_TRANSPARENT.0 as isize);
    unsafe {
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, clean_ex);
        let hrgn = CreateRectRgn(
            local_x.saturating_sub(1),
            local_y.saturating_sub(1),
            local_x.saturating_add(1),
            local_y.saturating_add(1),
        );
        if hrgn.is_invalid() {
            return false;
        }
        if SetWindowRgn(hwnd, Some(hrgn), false) == 0 {
            let _ = DeleteObject(hrgn.into());
            return false;
        }
        OVERFLOW_DONOR_HAS_CUSTOM_RGN.store(true, Ordering::SeqCst);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
        );
    }
    debug!(
        hwnd = format_args!("0x{hwnd_raw:X}"),
        local_center = ?(local_x, local_y),
        ex_style = format_args!("0x{clean_ex:X}"),
        "Applied 2x2 SetWindowRgn hit-test fallback on overflow donor"
    );
    true
}

/// Hides the overflow donor window while still transparent, posts `WM_ACTIVATE(WA_INACTIVE)` if
/// requested so Explorer resets its XAML `IsOpen` flag, and restores original `RECT` and `GWL_EXSTYLE`.
pub fn restore_and_hide_overflow_donor(hwnd_opt: Option<HWND>, send_inactive: bool) {
    let mut restored_raw = 0isize;
    if OVERFLOW_DONOR_ACTIVE.swap(false, Ordering::SeqCst) {
        let saved_raw = OVERFLOW_DONOR_HWND.swap(0, Ordering::SeqCst);
        let had_custom_rgn = OVERFLOW_DONOR_HAS_CUSTOM_RGN.swap(false, Ordering::SeqCst);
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
                // Hide FIRST while alpha <= 1 (or 2x2 region) so there is zero flash and no residual hover target.
                let _ = ShowWindow(target, SW_HIDE);
                if had_custom_rgn {
                    let _ = SetWindowRgn(target, None, false);
                }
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
        let had_custom_rgn = OVERFLOW_DONOR_HAS_CUSTOM_RGN.swap(false, Ordering::SeqCst);
        let orig_ex = OVERFLOW_DONOR_ORIG_EXSTYLE.load(Ordering::SeqCst);
        let had_attrs = OVERFLOW_DONOR_ORIG_HAD_LAYERED_ATTRS.swap(false, Ordering::SeqCst);
        let orig_ck = OVERFLOW_DONOR_ORIG_COLORKEY.load(Ordering::SeqCst);
        let orig_alpha = OVERFLOW_DONOR_ORIG_ALPHA.load(Ordering::SeqCst);
        let orig_flags = OVERFLOW_DONOR_ORIG_LWA_FLAGS.load(Ordering::SeqCst);
        let _ = OVERFLOW_DONOR_ORIG_HAS_RECT.swap(false, Ordering::SeqCst);
        unsafe {
            if had_custom_rgn {
                let _ = SetWindowRgn(hwnd, None, false);
            }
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

/// Returns `Shell_TrayWnd` to its suppressed steady-state after an invisible overflow wake.
/// When taskbars are suppressed (`TASKBAR_HIDDEN == true`), keeps `Shell_TrayWnd` `visible = true`
/// with `WS_EX_LAYERED | WS_EX_TRANSPARENT` and `LWA_ALPHA = 0` intact (WITHOUT `SW_HIDE`, so its
/// XAML UIA tree stays alive) and preserves `SAVED_TASKBARS` until exit/restore.
pub fn sleep_shell_tray_after_overflow_wake() {
    hide_woke_xaml_bridge_if_any();
    let was_hit_test = SHELL_TRAY_HIT_TEST_ACTIVE.swap(false, Ordering::SeqCst);
    if !SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        if was_hit_test && TASKBAR_HIDDEN.load(Ordering::SeqCst) {
            if let Some(tray) = primary_taskbar_hwnd() {
                suppress_native_taskbar_hwnd(tray, true);
            }
        }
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
        suppress_native_taskbar_hwnd(tray, true);
        SHELL_TRAY_ORIG_HAD_LAYERED_ATTRS.store(false, Ordering::SeqCst);
        SHELL_TRAY_WAKE_ACTIVE.store(false, Ordering::SeqCst);
        debug!(
            hwnd = format_args!("0x{:X}", tray.0 as isize),
            "Re-suppressed Shell_TrayWnd (visible=true, alpha=0, click-through) after overflow wake"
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
/// the saved original `rcWork` or saved original `GWL_EXSTYLE`.
pub fn rehide_native_taskbar_if_active() {
    if !TASKBAR_HIDDEN.load(Ordering::SeqCst) {
        return;
    }

    restore_and_hide_overflow_donor(None, true);
    sleep_shell_tray_after_overflow_wake();

    let (handles, count) = collect_native_taskbars();
    for &(hwnd, is_primary) in &handles[..count] {
        suppress_native_taskbar_hwnd(hwnd, is_primary);
    }

    if RELEASE_WORK_AREA.load(Ordering::SeqCst) {
        let _ = apply_full_monitor_work_areas(false);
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

fn restore_native_taskbars_inner(
    restore_work_area: bool,
    recompute_work_area_if_unsaved: bool,
    force_strip_untracked: bool,
) {
    NATIVE_TRAY_PROBE_DEPTH.store(0, Ordering::SeqCst);
    SHELL_TRAY_HIT_TEST_ACTIVE.store(false, Ordering::SeqCst);
    let _ = SHELL_TRAY_WOKE_BRIDGE_HWND.swap(0, Ordering::SeqCst);
    restore_and_hide_overflow_donor(None, true);
    if force_strip_untracked {
        let (donors, donor_count) = collect_overflow_donor_windows();
        for &hwnd in &donors[..donor_count] {
            unsafe {
                let _ = SetWindowRgn(hwnd, None, false);
            }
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
    for &(hwnd, _) in &handles[..count] {
        restore_single_native_taskbar(hwnd, force_strip_untracked);
    }
    SAVED_TASKBARS.clear_all();
    PRIMARY_TASKBAR_HWND.store(0, Ordering::SeqCst);

    if restore_work_area {
        restore_work_areas(recompute_work_area_if_unsaved);
    } else {
        SAVED_WORK_AREAS.clear_all();
    }
}

/// Idempotent, allocation-free emergency restoration safe to invoke from panic hooks,
/// console signal handlers, `WM_QUERYENDSESSION`, `WM_ENDSESSION`, and `Drop`.
pub fn restore_native_taskbar_emergency() {
    NATIVE_TRAY_PROBE_DEPTH.store(0, Ordering::SeqCst);
    SHELL_TRAY_HIT_TEST_ACTIVE.store(false, Ordering::SeqCst);
    restore_and_hide_overflow_donor(None, true);
    if TASKBAR_HIDDEN.swap(false, Ordering::SeqCst) {
        let was_releasing = RELEASE_WORK_AREA.swap(false, Ordering::SeqCst);
        restore_native_taskbars_inner(was_releasing, was_releasing, true);
    } else if SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
        hide_woke_xaml_bridge_if_any();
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

/// Unconditionally shows native Windows taskbars and restores standard docked `rcWork` via
/// `SPI_SETWORKAREA` + `SPIF_SENDCHANGE` (used by the `--restore` CLI recovery command).
pub fn restore_native_taskbar_force() {
    NATIVE_TRAY_PROBE_DEPTH.store(0, Ordering::SeqCst);
    SHELL_TRAY_HIT_TEST_ACTIVE.store(false, Ordering::SeqCst);
    TASKBAR_HIDDEN.store(false, Ordering::SeqCst);
    RELEASE_WORK_AREA.store(false, Ordering::SeqCst);
    restore_native_taskbars_inner(true, true, true);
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
    fn donor_hit_test_forbids_zero_alpha_and_blocks_reactive_rollback() {
        // Active hit-test clicks MUST NEVER use LWA_ALPHA = 0 (Windows passes clicks through alpha=0).
        let active_alpha = compute_donor_lwa_alpha(true);
        assert_ne!(active_alpha, 0);
        assert_eq!(active_alpha, DONOR_HIT_TEST_ALPHA);
        assert_eq!(compute_donor_lwa_alpha(false), 0);

        // Real TopLevelWindowForOverflowXamlIsland style (0x200088 = WS_EX_NOREDIRECTIONBITMAP | TOOLWINDOW | TOPMOST).
        let overflow_orig: isize = 0x200088;
        let overflow_hit = compute_donor_ex_style(overflow_orig, true);
        assert_ne!((overflow_hit as u32) & WS_EX_LAYERED.0, 0);
        assert_eq!((overflow_hit as u32) & WS_EX_TRANSPARENT.0, 0);
        assert_ne!((overflow_hit as u32) & WS_EX_NOREDIRECTIONBITMAP.0, 0);

        // Real Shell_TrayWnd suppressed style (0x800A8 = LAYERED | TOOLWINDOW | TRANSPARENT | TOPMOST).
        let shell_tray_suppressed: isize = 0x800A8;
        let shell_tray_hit = compute_donor_ex_style(shell_tray_suppressed, true);
        assert_ne!((shell_tray_hit as u32) & WS_EX_LAYERED.0, 0);
        assert_eq!((shell_tray_hit as u32) & WS_EX_TRANSPARENT.0, 0);

        // Reactive WinEvent probe MUST NOT rewrite Shell_TrayWnd back to alpha=0 during hit-test.
        assert!(!should_reactive_probe_force_zero_alpha(true));
        assert!(should_reactive_probe_force_zero_alpha(false));

        // Crash recovery strips both alpha=0 and leftover alpha=1 layered states, but keeps opaque 255.
        assert!(should_force_strip_layered_ex_style(
            shell_tray_hit,
            LWA_ALPHA.0,
            DONOR_HIT_TEST_ALPHA
        ));
        assert!(should_force_strip_layered_ex_style(
            shell_tray_suppressed,
            LWA_ALPHA.0,
            0
        ));
        assert!(!should_force_strip_layered_ex_style(
            shell_tray_hit,
            LWA_ALPHA.0,
            255
        ));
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
        assert!(is_primary_native_taskbar_class("Shell_TrayWnd"));
        assert!(!is_primary_native_taskbar_class("Shell_SecondaryTrayWnd"));
        assert!(!should_sw_hide_native_taskbar("Shell_TrayWnd"));
        assert!(should_sw_hide_native_taskbar("Shell_SecondaryTrayWnd"));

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

    #[test]
    fn work_area_table_default_calculation_uncollapse_and_setting_change_guard() {
        let mon1 = RectPx::new(0, 0, 1920, 1080);
        let work1 = RectPx::new(0, 0, 1920, 1032);
        let tb_bottom = RectPx::new(0, 1032, 1920, 1080);

        // Standard docked bottom taskbar -> 1080 - 48 = 1032.
        assert_eq!(
            compute_default_work_area_for_monitor(mon1, Some(tb_bottom), false),
            work1
        );
        // Auto-hide enabled -> full monitor work area.
        assert_eq!(
            compute_default_work_area_for_monitor(mon1, Some(tb_bottom), true),
            mon1
        );
        // Top, left, right docked taskbars.
        assert_eq!(
            compute_default_work_area_for_monitor(mon1, Some(RectPx::new(0, 0, 1920, 48)), false),
            RectPx::new(0, 48, 1920, 1080)
        );
        assert_eq!(
            compute_default_work_area_for_monitor(mon1, Some(RectPx::new(0, 0, 64, 1080)), false),
            RectPx::new(64, 0, 1920, 1080)
        );
        assert_eq!(
            compute_default_work_area_for_monitor(mon1, Some(RectPx::new(1856, 0, 1920, 1080)), false),
            RectPx::new(0, 0, 1856, 1080)
        );
        // Collapsed auto-hide Shell_TrayWnd (0, 1078, 1920, 1126) shifts cleanly back onto monitor bottom.
        assert_eq!(
            compute_uncollapsed_tray_rect(RectPx::new(0, 1078, 1920, 1126), mon1),
            RectPx::new(0, 1032, 1920, 1080)
        );
        // Already uncollapsed Shell_TrayWnd stays untouched.
        assert_eq!(
            compute_uncollapsed_tray_rect(tb_bottom, mon1),
            tb_bottom
        );

        // SavedWorkAreaTable preserves initial orig_work_rect, updates on resolution change, drains cleanly.
        let table = SavedWorkAreaTable::new();
        assert!(table.record_once(SavedWorkArea {
            hmonitor_raw: 101,
            monitor_rect: mon1,
            orig_work_rect: work1,
        }));
        // Same monitor_rect must NOT overwrite orig_work_rect (e.g. if rcWork was already expanded).
        assert!(!table.record_once(SavedWorkArea {
            hmonitor_raw: 101,
            monitor_rect: mon1,
            orig_work_rect: mon1,
        }));
        assert_eq!(table.get(101).map(|e| e.orig_work_rect), Some(work1));

        // Resolution change updates monitor_rect and orig_work_rect.
        let mon1_4k = RectPx::new(0, 0, 3840, 2160);
        let work1_4k = RectPx::new(0, 0, 3840, 2064);
        assert!(table.record_once(SavedWorkArea {
            hmonitor_raw: 101,
            monitor_rect: mon1_4k,
            orig_work_rect: work1_4k,
        }));
        assert_eq!(table.get(101).map(|e| e.orig_work_rect), Some(work1_4k));

        let mut drained = [SavedWorkArea::default(); MAX_WORK_AREA_MONITORS];
        assert_eq!(table.take_all(&mut drained), 1);
        assert_eq!(drained[0].orig_work_rect, work1_4k);
        assert!(table.get(101).is_none());

        // WM_SETTINGCHANGE guard blocks re-entrancy, non-SPI_SETWORKAREA, and already-full monitors.
        let spi = SPI_SETWORKAREA.0 as usize;
        assert!(should_reapply_work_area_on_setting_change(true, false, spi, true));
        assert!(!should_reapply_work_area_on_setting_change(false, false, spi, true));
        assert!(!should_reapply_work_area_on_setting_change(true, true, spi, true));
        assert!(!should_reapply_work_area_on_setting_change(true, false, spi + 1, true));
        assert!(!should_reapply_work_area_on_setting_change(true, false, spi, false));
    }
}
