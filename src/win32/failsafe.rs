use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;

use tracing::{debug, info, warn};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, DeleteObject, EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow,
    RedrawWindow, SetWindowRgn, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    MONITOR_DEFAULTTONEAREST, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE,
    RDW_UPDATENOW,
};
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT,
    CTRL_SHUTDOWN_EVENT,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_BACK,
};
use windows::Win32::UI::Shell::{SHAppBarMessage, ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, EnumChildWindows, EnumWindows, FindWindowExW, GetClassNameW,
    GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId,
    IsIconic, IsWindow, IsWindowVisible, IsZoomed, PostMessageW, PostThreadMessageW,
    SendNotifyMessageW, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SystemParametersInfoW, GWL_EXSTYLE, GWL_STYLE, HWND_BROADCAST, HWND_MESSAGE, HWND_TOPMOST,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, SPIF_SENDCHANGE, SPI_SETWORKAREA,
    SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    WA_INACTIVE, WM_ACTIVATE, WM_CLOSE, WM_MOUSEMOVE, WM_QUIT, WM_SETTINGCHANGE, WS_CAPTION,
    WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TRANSPARENT, WS_THICKFRAME,
};

use crate::win32::monitor::RectPx;
use crate::win32::{wide_slice_to_string, WM_APP_WORK_AREA_VERIFY};

pub const EMERGENCY_HOTKEY_ID: i32 = 0xA0BA;

const MAX_TASKBAR_WINDOWS: usize = 16;
const MAX_OVERFLOW_DONOR_WINDOWS: usize = 16;
const MAX_WORK_AREA_MONITORS: usize = 16;
const SAVED_SLOT_CLAIMING: isize = -1;
const WORK_AREA_MIN_REAPPLY_INTERVAL_MS: u64 = 120;
const WORK_AREA_REAPPLY_BURST_WINDOW_MS: u64 = 5_000;
const WORK_AREA_MAX_REAPPLY_ATTEMPTS: u32 = 5;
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
static TARGET_WORK_AREAS: Mutex<Option<HashMap<isize, RectPx>>> = Mutex::new(None);
static PRIMARY_TASKBAR_HWND: AtomicIsize = AtomicIsize::new(0);
static PROXY_TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static PROXY_TRAY_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static PROXY_TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static SELF_TASKBAR_CREATED_ACTIVE: AtomicBool = AtomicBool::new(false);
static SELF_TASKBAR_CREATED_UNTIL_TICK: AtomicU64 = AtomicU64::new(0);
static TASKBAR_HIDDEN: AtomicBool = AtomicBool::new(false);
static RELEASE_WORK_AREA: AtomicBool = AtomicBool::new(false);
static APPLYING_WORK_AREA: AtomicBool = AtomicBool::new(false);
static TEMP_TRAY_MENU_WORK_AREA_ACTIVE: AtomicBool = AtomicBool::new(false);
static TEMP_TRAY_MENU_WORK_AREA_HMON: AtomicIsize = AtomicIsize::new(0);
static TEMP_TRAY_MENU_WORK_AREA_RESTORE_LEFT: AtomicI32 = AtomicI32::new(0);
static TEMP_TRAY_MENU_WORK_AREA_RESTORE_TOP: AtomicI32 = AtomicI32::new(0);
static TEMP_TRAY_MENU_WORK_AREA_RESTORE_RIGHT: AtomicI32 = AtomicI32::new(0);
static TEMP_TRAY_MENU_WORK_AREA_RESTORE_BOTTOM: AtomicI32 = AtomicI32::new(0);
static TEMP_TRAY_MENU_WORK_AREA_TEMP_BOTTOM: AtomicI32 = AtomicI32::new(0);
static LAST_WORK_AREA_APPLY_TICK: AtomicU64 = AtomicU64::new(0);
static WORK_AREA_BURST_WINDOW_START: AtomicU64 = AtomicU64::new(0);
static WORK_AREA_BURST_ATTEMPTS: AtomicU32 = AtomicU32::new(0);
static WORK_AREA_RATE_LIMIT_WARNED: AtomicBool = AtomicBool::new(false);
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

/// Default vertical breathing gap in DIP placed between the top edge of AuraBar and
/// `rcWork.bottom` when Intelli-Hide (`shyness.enabled`) is disabled.
pub const WORK_AREA_BAR_GAP_DIP: f32 = 4.0;

/// Pure calculation of the target work area (`rcWork`) for a monitor.
///
/// - When `fullscreen_active == true`, `shyness_enabled == true`, `!has_visible_bar`,
///   or `bar_top_px.is_none()`, returns full `monitor_bounds`.
/// - When `shyness_enabled == false` and a bar is visible (`bar_top_px == Some(top)`),
///   reserves the bottom strip below `top - gap_px` (clamped to `[monitor_bounds.top + 200, monitor_bounds.bottom]`).
pub fn compute_target_work_area(
    monitor_bounds: RectPx,
    has_visible_bar: bool,
    shyness_enabled: bool,
    fullscreen_active: bool,
    bar_top_px: Option<i32>,
    gap_px: i32,
) -> RectPx {
    if monitor_bounds.width() <= 0
        || monitor_bounds.height() <= 0
        || fullscreen_active
        || shyness_enabled
        || !has_visible_bar
    {
        return monitor_bounds;
    }
    let Some(top) = bar_top_px else {
        return monitor_bounds;
    };
    let safe_gap = gap_px.max(0);
    let min_bottom = monitor_bounds
        .top
        .saturating_add(200)
        .min(monitor_bounds.bottom);
    let bottom = top
        .saturating_sub(safe_gap)
        .clamp(min_bottom, monitor_bounds.bottom);
    RectPx::new(
        monitor_bounds.left,
        monitor_bounds.top,
        monitor_bounds.right,
        bottom,
    )
}

/// Pure resolver picking a monitor's configured target work area from `targets`, falling back to
/// `mon_rect` when no entry exists or if the stored rect no longer matches `mon_rect` (for example
/// across a display resolution switch).
pub fn resolve_target_work_area(
    targets: &HashMap<isize, RectPx>,
    hmonitor_raw: isize,
    mon_rect: RectPx,
) -> RectPx {
    if mon_rect.width() <= 0 || mon_rect.height() <= 0 {
        return mon_rect;
    }
    if let Some(&target) = targets.get(&hmonitor_raw) {
        if target.left == mon_rect.left
            && target.top == mon_rect.top
            && target.right == mon_rect.right
            && target.bottom > mon_rect.top
            && target.bottom <= mon_rect.bottom
        {
            return target;
        }
    }
    mon_rect
}

/// Pure predicate returning `true` when a monitor's live work area (`work_rect`) differs from its
/// desired target work area (`target_rect`) and needs `SPI_SETWORKAREA` reconciliation.
pub fn monitor_work_area_needs_release(target_rect: RectPx, work_rect: RectPx) -> bool {
    target_rect.width() > 0 && target_rect.height() > 0 && work_rect != target_rect
}

/// Decision returned by [`WorkAreaReapplyLimiter::evaluate_attempt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkAreaReapplyDecision {
    /// Proceed with `SPI_SETWORKAREA(..., fWinIni = 0)`.
    Allow,
    /// Skip because the minimum spacing since the last attempt has not elapsed yet.
    Cooldown,
    /// Skip because the burst attempt cap was reached (prevents infinite reapply loops).
    RateLimited,
}

/// Pure, deterministic rollback-reapply rate limiter preventing infinite `SPI_SETWORKAREA`
/// loops when `explorer.exe` or the OS repeatedly resets `rcWork`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkAreaReapplyLimiter {
    pub window_start_ms: u64,
    pub last_attempt_ms: u64,
    pub attempts_in_window: u32,
    pub min_interval_ms: u64,
    pub burst_window_ms: u64,
    pub max_attempts: u32,
}

impl Default for WorkAreaReapplyLimiter {
    fn default() -> Self {
        Self::new(
            WORK_AREA_MIN_REAPPLY_INTERVAL_MS,
            WORK_AREA_REAPPLY_BURST_WINDOW_MS,
            WORK_AREA_MAX_REAPPLY_ATTEMPTS,
        )
    }
}

impl WorkAreaReapplyLimiter {
    pub const fn new(min_interval_ms: u64, burst_window_ms: u64, max_attempts: u32) -> Self {
        Self {
            window_start_ms: 0,
            last_attempt_ms: 0,
            attempts_in_window: 0,
            min_interval_ms,
            burst_window_ms,
            max_attempts,
        }
    }

    /// Evaluates whether a rollback detected on at least one monitor (`any_monitor_shrunk`)
    /// may trigger another `SPI_SETWORKAREA` attempt at timestamp `now_ms`.
    /// When `any_monitor_shrunk == false`, clears the burst counter and returns `Cooldown` (no-op).
    pub fn evaluate_attempt(
        &mut self,
        now_ms: u64,
        any_monitor_shrunk: bool,
    ) -> WorkAreaReapplyDecision {
        if !any_monitor_shrunk {
            self.on_verified_clean();
            return WorkAreaReapplyDecision::Cooldown;
        }
        if self.last_attempt_ms != 0
            && now_ms.saturating_sub(self.last_attempt_ms) < self.min_interval_ms
        {
            return WorkAreaReapplyDecision::Cooldown;
        }
        if self.window_start_ms == 0
            || now_ms.saturating_sub(self.window_start_ms) >= self.burst_window_ms
        {
            self.window_start_ms = now_ms;
            self.attempts_in_window = 0;
        }
        if self.attempts_in_window >= self.max_attempts {
            return WorkAreaReapplyDecision::RateLimited;
        }
        self.attempts_in_window += 1;
        self.last_attempt_ms = now_ms;
        WorkAreaReapplyDecision::Allow
    }

    /// Marks that all monitors verified `rcWork == rcMonitor`, resetting the burst attempt budget.
    pub fn on_verified_clean(&mut self) {
        self.window_start_ms = 0;
        self.attempts_in_window = 0;
    }

    /// Fully resets cooldown and burst state (used on startup, `WM_DISPLAYCHANGE`, `TaskbarCreated`, exit).
    pub fn reset(&mut self) {
        self.window_start_ms = 0;
        self.last_attempt_ms = 0;
        self.attempts_in_window = 0;
    }
}

/// Pure helper computing the flicker-free target window `RECT` for an already-maximized
/// (`IsZoomed`) window whose visible frame (`extended_frame_rect`, or `win_rect` fallback)
/// does not match `target_work_area` after `rcWork` expanded or shrank.
///
/// Preserves the window's own invisible DWM resize-border overhang (`win_rect` vs `ext_rect`)
/// so left/top/right edges never shift inward and the visible bottom lands pixel-for-pixel on
/// `target_work_area.bottom`. Returns `None` if the window already matches `target_work_area`
/// or is too small to be a monitor-filling maximized window.
pub fn compute_maximized_window_target_rect(
    target_work_area: RectPx,
    win_rect: RectPx,
    extended_frame_rect: Option<RectPx>,
) -> Option<RectPx> {
    if target_work_area.width() <= 0
        || target_work_area.height() <= 0
        || win_rect.width() <= 0
        || win_rect.height() <= 0
    {
        return None;
    }

    const COVER_TOL: i32 = 2;
    const MAX_BORDER_INSET: i32 = 32;

    let ext = extended_frame_rect
        .filter(|r| r.width() > 0 && r.height() > 0)
        .unwrap_or(win_rect);

    if !ext.intersects(&target_work_area) {
        return None;
    }
    if ext.width() < target_work_area.width() / 2 || ext.height() < target_work_area.height() / 2 {
        return None;
    }

    let already_matches = (ext.left - target_work_area.left).abs() <= COVER_TOL
        && (ext.top - target_work_area.top).abs() <= COVER_TOL
        && (ext.right - target_work_area.right).abs() <= COVER_TOL
        && ext.bottom == target_work_area.bottom;
    if already_matches {
        return None;
    }

    let (inset_left, inset_top, inset_right, inset_bottom) =
        if let Some(e) = extended_frame_rect.filter(|r| r.width() > 0 && r.height() > 0) {
            (
                (e.left - win_rect.left).clamp(0, MAX_BORDER_INSET),
                (e.top - win_rect.top).clamp(0, MAX_BORDER_INSET),
                (win_rect.right - e.right).clamp(0, MAX_BORDER_INSET),
                (win_rect.bottom - e.bottom).clamp(0, MAX_BORDER_INSET),
            )
        } else {
            let l = (target_work_area.left - win_rect.left).clamp(0, MAX_BORDER_INSET);
            let t = (target_work_area.top - win_rect.top).clamp(0, MAX_BORDER_INSET);
            let r = (win_rect.right - target_work_area.right).clamp(0, MAX_BORDER_INSET);
            (l, t, r, t)
        };

    let target = RectPx::new(
        target_work_area.left - inset_left,
        target_work_area.top - inset_top,
        target_work_area.right + inset_right,
        target_work_area.bottom + inset_bottom,
    );

    if target == win_rect {
        None
    } else {
        Some(target)
    }
}

/// Summary returned by [`verify_and_reapply_work_areas`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorkAreaVerifyReport {
    pub total_monitors: usize,
    pub shrunk_before: usize,
    pub updated: usize,
    pub shrunk_after: usize,
    pub refreshed_windows: usize,
    pub rate_limited: bool,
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

/// Pure guard deciding whether background full-work-area verification/reapply (`tray_wake_verify`,
/// `shell_change`, `reapply`) is allowed to expand `rcWork` back to full `rcMonitor`.
/// Returns `false` while `temporary_tray_menu_work_area` is active so the temporary menu floor is
/// never overwritten back to `1080px` while a tray menu is opening.
pub fn should_allow_full_work_area_reapply(
    release_active: bool,
    temp_tray_menu_active: bool,
) -> bool {
    release_active && !temp_tray_menu_active
}

/// Returns `true` only for self-protected tray apps that ignore `NIM_GETRECT` and hard-anchor
/// their custom context menu to `rcWork.bottom` (currently `QHSafeTray.exe` / 360 Total Security).
pub fn requires_temporary_work_area_for_tray_menu(exe_path: Option<&str>) -> bool {
    let Some(raw) = exe_path else {
        return false;
    };
    let trimmed = raw.trim().trim_matches('"');
    let file_name = trimmed
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(trimmed);
    file_name.eq_ignore_ascii_case("qhsafetray.exe")
}

/// Pure helper checking whether a maximized (`IsZoomed`) window appears to have shrunk to
/// `temp_work_bottom` (±4px) during a temporary `SPI_SETWORKAREA` reservation and returning its
/// restored full-monitor target `RECT`.
pub fn should_restore_shrunk_maximized_window(
    win_rect: RectPx,
    extended_frame_rect: Option<RectPx>,
    monitor_rect: RectPx,
    temp_work_bottom: i32,
) -> Option<RectPx> {
    const SHRINK_TOL_PX: i32 = 4;
    if monitor_rect.width() <= 0
        || monitor_rect.height() <= 0
        || temp_work_bottom >= monitor_rect.bottom.saturating_sub(SHRINK_TOL_PX)
    {
        return None;
    }
    let ext = extended_frame_rect
        .filter(|r| r.width() > 0 && r.height() > 0)
        .unwrap_or(win_rect);
    let matches_temp_bottom = (ext.bottom - temp_work_bottom).abs() <= SHRINK_TOL_PX
        || (win_rect.bottom - temp_work_bottom).abs() <= SHRINK_TOL_PX;
    if !matches_temp_bottom {
        return None;
    }
    compute_maximized_window_target_rect(monitor_rect, win_rect, extended_frame_rect)
}

/// Pure helper computing the temporary monitor `rcWork` with `bottom = menu_floor_y` (clamped
/// inside `monitor_rect`) used briefly while opening a tray context menu so apps that dock their
/// popup to `rcWork.bottom` (such as `360 Total Security` / `QHSafeTray.exe`) appear cleanly above
/// AuraBar's right segment.
///
/// Returns `None` if `monitor_rect` is empty/invalid or if `current_work_rect.bottom` is already
/// at or above the clamped `menu_floor_y`.
pub fn compute_temporary_tray_menu_work_area(
    monitor_rect: RectPx,
    current_work_rect: RectPx,
    menu_floor_y: i32,
) -> Option<RectPx> {
    if monitor_rect.width() <= 0 || monitor_rect.height() <= 0 {
        return None;
    }
    let base = if current_work_rect.width() > 0 && current_work_rect.height() > 0 {
        current_work_rect
    } else {
        monitor_rect
    };
    let min_bottom = base.top.max(monitor_rect.top).saturating_add(1);
    let max_bottom = monitor_rect.bottom;
    if min_bottom > max_bottom {
        return None;
    }
    let clamped_bottom = menu_floor_y.clamp(min_bottom, max_bottom);
    if clamped_bottom >= base.bottom {
        return None;
    }
    Some(RectPx::new(base.left, base.top, base.right, clamped_bottom))
}

/// Pure helper selecting the `rcWork` to restore when ending a temporary tray menu reservation
/// (`QHSafeTray.exe` / 360 Total Security): restores the monitor's current `target_work_area`
/// (e.g. `1022` when `shyness.enabled == false`, or `rcMonitor` when `shyness.enabled == true`)
/// instead of hardcoding `rcMonitor`.
pub fn compute_temporary_tray_menu_restore_work_area(
    release_active: bool,
    target_work_area: Option<RectPx>,
    live_monitor_rect: Option<RectPx>,
    saved_restore_rect: RectPx,
) -> RectPx {
    if release_active {
        if let Some(target) = target_work_area.filter(|r| r.width() > 0 && r.height() > 0) {
            return target;
        }
        if let Some(live_mon) = live_monitor_rect.filter(|r| r.width() > 0 && r.height() > 0) {
            return live_mon;
        }
    }
    saved_restore_rect
}

/// Replaces the stored per-monitor target work areas (`HMONITOR -> RectPx`).
pub fn set_target_work_areas(targets: HashMap<isize, RectPx>) {
    if let Ok(mut guard) = TARGET_WORK_AREAS.lock() {
        *guard = Some(targets);
    }
}

/// Returns the active target work area for `hmonitor_raw` on a monitor whose full bounds are
/// `mon_rect`, falling back to `mon_rect` when no valid entry is stored.
pub fn target_work_area_for_monitor(hmonitor_raw: isize, mon_rect: RectPx) -> RectPx {
    if let Ok(guard) = TARGET_WORK_AREAS.try_lock() {
        if let Some(map) = guard.as_ref() {
            return resolve_target_work_area(map, hmonitor_raw, mon_rect);
        }
    }
    mon_rect
}

/// Non-blocking, panic/signal-safe clear of stored per-monitor target work areas.
fn clear_target_work_areas_nonblocking() {
    if let Ok(mut guard) = TARGET_WORK_AREAS.try_lock() {
        *guard = None;
    }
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

/// Returns `true` while AuraBar holds a temporary silent `SPI_SETWORKAREA` reservation for an
/// opening tray context menu (`rcWork.bottom = menu_floor_y`, `fWinIni = 0`).
pub fn is_temporary_tray_menu_work_area_active() -> bool {
    TEMP_TRAY_MENU_WORK_AREA_ACTIVE.load(Ordering::SeqCst)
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

/// Returns the cached raw `HWND` of `Shell_TrayWnd` (`0` if not recorded).
pub fn primary_taskbar_hwnd_raw() -> isize {
    PRIMARY_TASKBAR_HWND.load(Ordering::SeqCst)
}

/// Finds the real `explorer.exe` primary taskbar window (`Shell_TrayWnd`),
/// strictly excluding any `Shell_TrayWnd` window owned by AuraBar's own PID.
pub fn find_explorer_shell_tray_wnd() -> Option<HWND> {
    let self_pid = unsafe { GetCurrentProcessId() };
    let mut prev: Option<HWND> = None;
    for _ in 0..32 {
        let hwnd = match unsafe { FindWindowExW(None, prev, w!("Shell_TrayWnd"), PCWSTR::null()) } {
            Ok(h) if !h.is_invalid() => h,
            _ => break,
        };
        prev = Some(hwnd);
        let mut pid = 0u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid != 0 && pid != self_pid {
            return Some(hwnd);
        }
    }
    None
}

/// Registers AuraBar's proxy `Shell_TrayWnd` window for lock-free failsafe teardown.
pub fn register_proxy_tray_hwnd(hwnd: HWND, taskbar_created_msg: u32) {
    PROXY_TRAY_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
    PROXY_TRAY_THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    PROXY_TASKBAR_CREATED_MSG.store(taskbar_created_msg, Ordering::SeqCst);
}

/// Unregisters AuraBar's proxy `Shell_TrayWnd` window once it has been destroyed normally.
pub fn unregister_proxy_tray_hwnd() {
    PROXY_TRAY_HWND.store(0, Ordering::SeqCst);
    PROXY_TRAY_THREAD_ID.store(0, Ordering::SeqCst);
}

/// Returns `true` while AuraBar itself is broadcasting `TaskbarCreated` (or within the
/// short 250ms echo window right after), preventing self-restart feedback loops.
pub fn is_self_taskbar_created_broadcast() -> bool {
    if SELF_TASKBAR_CREATED_ACTIVE.load(Ordering::SeqCst) {
        return true;
    }
    let until = SELF_TASKBAR_CREATED_UNTIL_TICK.load(Ordering::SeqCst);
    until != 0 && unsafe { GetTickCount64() } <= until
}

struct SelfTaskbarCreatedGuard;

impl Drop for SelfTaskbarCreatedGuard {
    fn drop(&mut self) {
        let until = unsafe { GetTickCount64() }.saturating_add(250);
        SELF_TASKBAR_CREATED_UNTIL_TICK.store(until, Ordering::SeqCst);
        SELF_TASKBAR_CREATED_ACTIVE.store(false, Ordering::SeqCst);
    }
}

struct BroadcastTaskbarCreatedCtx {
    self_pid: u32,
    msg: u32,
    top_level_notified: usize,
}

unsafe extern "system" fn broadcast_taskbar_created_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut BroadcastTaskbarCreatedCtx);
    let mut pid = 0u32;
    let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid != 0 && pid != ctx.self_pid {
        let _ = SendNotifyMessageW(hwnd, ctx.msg, WPARAM(0), LPARAM(0));
        ctx.top_level_notified += 1;
    }
    BOOL(1)
}

/// Sends `TaskbarCreated` once to `HWND_BROADCAST`, every foreign top-level window via
/// `EnumWindows` (reaches High-integrity processes like `nvcontainer.exe` in `uiAccess` builds),
/// and every foreign message-only window (`HWND_MESSAGE` children), returning the number of
/// message-only windows notified.
pub fn broadcast_taskbar_created(taskbar_created_msg: u32) -> usize {
    if taskbar_created_msg == 0 {
        return 0;
    }
    SELF_TASKBAR_CREATED_ACTIVE.store(true, Ordering::SeqCst);
    let _guard = SelfTaskbarCreatedGuard;

    let self_pid = unsafe { GetCurrentProcessId() };
    unsafe {
        let _ = SendNotifyMessageW(HWND_BROADCAST, taskbar_created_msg, WPARAM(0), LPARAM(0));
    }

    let mut top_ctx = BroadcastTaskbarCreatedCtx {
        self_pid,
        msg: taskbar_created_msg,
        top_level_notified: 0,
    };
    let top_ptr = (&mut top_ctx as *mut BroadcastTaskbarCreatedCtx) as isize;
    unsafe {
        let _ = EnumWindows(Some(broadcast_taskbar_created_enum_proc), LPARAM(top_ptr));
    }

    let mut notified = 0usize;
    let mut prev: Option<HWND> = None;
    for _ in 0..65_536 {
        let hwnd = match unsafe {
            FindWindowExW(Some(HWND_MESSAGE), prev, PCWSTR::null(), PCWSTR::null())
        } {
            Ok(h) if !h.is_invalid() => h,
            _ => break,
        };
        prev = Some(hwnd);
        let mut pid = 0u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid != 0 && pid != self_pid {
            let _ = unsafe {
                SendNotifyMessageW(hwnd, taskbar_created_msg, WPARAM(0), LPARAM(0))
            };
            notified += 1;
        }
    }
    debug!(
        top_level_notified = top_ctx.top_level_notified,
        hwnd_message_notified = notified,
        "Broadcast TaskbarCreated to top-level and HWND_MESSAGE windows"
    );
    notified
}

/// Destroys the registered proxy `Shell_TrayWnd` window (thread-safely) and returns `true`
/// if one was registered. Safe to call from `Drop`, panic hooks, and console ctrl handlers.
pub fn destroy_proxy_tray_hwnd_if_registered() -> bool {
    let raw = PROXY_TRAY_HWND.swap(0, Ordering::SeqCst);
    let owner_tid = PROXY_TRAY_THREAD_ID.swap(0, Ordering::SeqCst);
    if raw == 0 {
        return false;
    }
    let hwnd = HWND(raw as *mut _);
    if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
        let cur_tid = unsafe { GetCurrentThreadId() };
        if owner_tid != 0 && cur_tid == owner_tid {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        } else {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
    true
}

/// Allocation-free collection of `Shell_TrayWnd` (`is_primary = true`) and all
/// `Shell_SecondaryTrayWnd` (`is_primary = false`) handles belonging to `explorer.exe`.
fn collect_native_taskbars() -> ([(HWND, bool); MAX_TASKBAR_WINDOWS], usize) {
    let mut handles = [(HWND::default(), false); MAX_TASKBAR_WINDOWS];
    let mut count = 0usize;
    let self_pid = unsafe { GetCurrentProcessId() };

    if let Some(primary) = find_explorer_shell_tray_wnd() {
        if count < MAX_TASKBAR_WINDOWS {
            handles[count] = (primary, true);
            count += 1;
        }
    }

    unsafe {
        let mut prev: Option<HWND> = None;
        while count < MAX_TASKBAR_WINDOWS {
            match FindWindowExW(None, prev, w!("Shell_SecondaryTrayWnd"), PCWSTR::null()) {
                Ok(hwnd) if !hwnd.is_invalid() => {
                    prev = Some(hwnd);
                    let mut pid = 0u32;
                    let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    if pid != 0 && pid != self_pid {
                        handles[count] = (hwnd, false);
                        count += 1;
                    }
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
    find_explorer_shell_tray_wnd()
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

fn monitor_device_name(hmonitor: HMONITOR) -> String {
    let mut info_ex = MONITORINFOEXW::default();
    info_ex.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(hmonitor, &mut info_ex.monitorInfo).as_bool() } {
        wide_slice_to_string(&info_ex.szDevice)
    } else {
        format!("HMONITOR(0x{:X})", hmonitor.0 as isize)
    }
}

fn find_taskbar_rect_for_monitor(
    target_hmon: HMONITOR,
    taskbars: &[(HWND, bool)],
    require_visible: bool,
) -> Option<RectPx> {
    for &(hwnd, _) in taskbars {
        if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            continue;
        }
        if require_visible && !unsafe { IsWindowVisible(hwnd).as_bool() } {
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

/// Calls `SystemParametersInfoW(SPI_SETWORKAREA, 0, &rect, flags)` for the monitor matching `rect`.
///
/// - `broadcast == false` passes `fWinIni = 0` (`SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)`),
///   updating Win32k's `rcWork` for that monitor **without** broadcasting `WM_SETTINGCHANGE`
///   to `explorer.exe` (which would otherwise immediately reset `rcWork.bottom` back to `1032`
///   for a non-autohide `Shell_TrayWnd`).
/// - `broadcast == true` passes `SPIF_SENDCHANGE`, used **only** when restoring docked `rcWork`
///   on exit / panic / Ctrl+C / `WM_ENDSESSION` / emergency hotkey / `--restore`.
fn set_monitor_work_area(rect: RectPx, broadcast: bool) -> bool {
    if rect.width() <= 0 || rect.height() <= 0 {
        return false;
    }
    let mut win_rect: RECT = rect.into();
    let flags = if broadcast {
        SPIF_SENDCHANGE
    } else {
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)
    };
    unsafe {
        SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some((&mut win_rect as *mut RECT).cast::<c_void>()),
            flags,
        )
        .is_ok()
    }
}

/// Lock-free, signal-safe reset of the work-area reapply rate limiter.
pub fn reset_work_area_reapply_limiter() {
    LAST_WORK_AREA_APPLY_TICK.store(0, Ordering::SeqCst);
    WORK_AREA_BURST_WINDOW_START.store(0, Ordering::SeqCst);
    WORK_AREA_BURST_ATTEMPTS.store(0, Ordering::SeqCst);
    WORK_AREA_RATE_LIMIT_WARNED.store(false, Ordering::SeqCst);
}

fn mark_work_area_verified_clean() {
    WORK_AREA_BURST_WINDOW_START.store(0, Ordering::SeqCst);
    WORK_AREA_BURST_ATTEMPTS.store(0, Ordering::SeqCst);
    WORK_AREA_RATE_LIMIT_WARNED.store(false, Ordering::SeqCst);
}

fn try_acquire_work_area_reapply_slot(now_ms: u64, any_monitor_shrunk: bool) -> WorkAreaReapplyDecision {
    let mut limiter = WorkAreaReapplyLimiter {
        window_start_ms: WORK_AREA_BURST_WINDOW_START.load(Ordering::SeqCst),
        last_attempt_ms: LAST_WORK_AREA_APPLY_TICK.load(Ordering::SeqCst),
        attempts_in_window: WORK_AREA_BURST_ATTEMPTS.load(Ordering::SeqCst),
        min_interval_ms: WORK_AREA_MIN_REAPPLY_INTERVAL_MS,
        burst_window_ms: WORK_AREA_REAPPLY_BURST_WINDOW_MS,
        max_attempts: WORK_AREA_MAX_REAPPLY_ATTEMPTS,
    };
    let decision = limiter.evaluate_attempt(now_ms, any_monitor_shrunk);
    WORK_AREA_BURST_WINDOW_START.store(limiter.window_start_ms, Ordering::SeqCst);
    LAST_WORK_AREA_APPLY_TICK.store(limiter.last_attempt_ms, Ordering::SeqCst);
    WORK_AREA_BURST_ATTEMPTS.store(limiter.attempts_in_window, Ordering::SeqCst);
    if decision == WorkAreaReapplyDecision::Allow {
        WORK_AREA_RATE_LIMIT_WARNED.store(false, Ordering::SeqCst);
    }
    decision
}

/// Posts `WM_APP_WORK_AREA_VERIFY` to the coordinator window (if alive) so it schedules a
/// non-blocking `~250ms` verification timer after operations that may wake `explorer.exe`.
/// Suppressed while `temporary_tray_menu_work_area` is active (`end_temporary_tray_menu_work_area`
/// posts verification once the temporary menu floor is released).
pub fn request_work_area_verify_on_coordinator() {
    if !should_allow_full_work_area_reapply(
        is_work_area_release_active(),
        is_temporary_tray_menu_work_area_active(),
    ) {
        return;
    }
    let raw = COORDINATOR_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        let hwnd = HWND(raw as *mut _);
        if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_WORK_AREA_VERIFY, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn clear_temporary_tray_menu_work_area_state() {
    TEMP_TRAY_MENU_WORK_AREA_ACTIVE.store(false, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_HMON.store(0, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_RESTORE_LEFT.store(0, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_RESTORE_TOP.store(0, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_RESTORE_RIGHT.store(0, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_RESTORE_BOTTOM.store(0, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_TEMP_BOTTOM.store(0, Ordering::SeqCst);
}

/// Temporarily reserves the bottom of `hmonitor`'s `rcWork` down to `menu_floor_y` using
/// `SystemParametersInfoW(SPI_SETWORKAREA, 0, &temp_work, 0)` (strictly **without**
/// `SPIF_SENDCHANGE`), so maximized windows do not jump/flicker while apps that anchor their
/// custom tray popup to `rcWork.bottom` (such as `360 Total Security` / `QHSafeTray.exe`) place
/// their menu cleanly above AuraBar's right segment.
///
/// While active, background full-work-area verification (`tray_wake_verify` / `shell_change`)
/// will not overwrite `rcWork` back to `rcMonitor`.
pub fn begin_temporary_tray_menu_work_area(hmonitor: HMONITOR, menu_floor_y: i32) -> bool {
    if hmonitor.is_invalid() {
        return false;
    }
    let hmon_raw = hmonitor.0 as isize;

    // If a different monitor had an active reservation, silently restore it first.
    if TEMP_TRAY_MENU_WORK_AREA_ACTIVE.load(Ordering::SeqCst)
        && TEMP_TRAY_MENU_WORK_AREA_HMON.load(Ordering::SeqCst) != hmon_raw
    {
        let _ = end_temporary_tray_menu_work_area();
    }

    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmonitor, &mut mi).as_bool() } {
        return false;
    }
    let mon_rect = RectPx::from(mi.rcMonitor);
    let cur_work = RectPx::from(mi.rcWork);

    let already_same_mon = TEMP_TRAY_MENU_WORK_AREA_ACTIVE.load(Ordering::SeqCst)
        && TEMP_TRAY_MENU_WORK_AREA_HMON.load(Ordering::SeqCst) == hmon_raw;

    let restore_rect = if already_same_mon {
        RectPx::new(
            TEMP_TRAY_MENU_WORK_AREA_RESTORE_LEFT.load(Ordering::SeqCst),
            TEMP_TRAY_MENU_WORK_AREA_RESTORE_TOP.load(Ordering::SeqCst),
            TEMP_TRAY_MENU_WORK_AREA_RESTORE_RIGHT.load(Ordering::SeqCst),
            TEMP_TRAY_MENU_WORK_AREA_RESTORE_BOTTOM.load(Ordering::SeqCst),
        )
    } else if is_work_area_release_active() {
        target_work_area_for_monitor(hmon_raw, mon_rect)
    } else {
        cur_work
    };

    // If the monitor's active target work area (e.g. shyness.enabled == false) already reserves
    // space at or above `menu_floor_y`, no temporary `SPI_SETWORKAREA` shift is needed at all.
    if !already_same_mon && is_work_area_release_active() && restore_rect.bottom <= menu_floor_y {
        return false;
    }

    let base_work = if already_same_mon { restore_rect } else { cur_work };
    let Some(temp_work) = compute_temporary_tray_menu_work_area(mon_rect, base_work, menu_floor_y)
    else {
        return false;
    };

    let Some(_guard) = WorkAreaApplyGuard::enter() else {
        return false;
    };

    // Persist restore metadata BEFORE calling SPI_SETWORKAREA so panic/drop can always undo it.
    TEMP_TRAY_MENU_WORK_AREA_HMON.store(hmon_raw, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_RESTORE_LEFT.store(restore_rect.left, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_RESTORE_TOP.store(restore_rect.top, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_RESTORE_RIGHT.store(restore_rect.right, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_RESTORE_BOTTOM.store(restore_rect.bottom, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_TEMP_BOTTOM.store(temp_work.bottom, Ordering::SeqCst);
    TEMP_TRAY_MENU_WORK_AREA_ACTIVE.store(true, Ordering::SeqCst);

    // Strictly fWinIni = 0 (NO SPIF_SENDCHANGE): maximized windows stay still while the app reads
    // the updated rcWork.bottom from Win32k.
    if cur_work != temp_work && !set_monitor_work_area(temp_work, false) {
        if !already_same_mon {
            clear_temporary_tray_menu_work_area_state();
        }
        warn!(
            hmonitor = format_args!("0x{hmon_raw:X}"),
            ?temp_work,
            "Failed to apply temporary tray menu SPI_SETWORKAREA (fWinIni=0)"
        );
        return false;
    }

    debug!(
        hmonitor = format_args!("0x{hmon_raw:X}"),
        prev_work = ?cur_work,
        temp_work = ?temp_work,
        restore_rect = ?restore_rect,
        menu_floor_y,
        "Applied temporary tray menu rcWork via SPI_SETWORKAREA (fWinIni=0)"
    );
    true
}

/// Silently (`fWinIni = 0`, strictly without `SPIF_SENDCHANGE`) restores `rcWork` back to full
/// `rcMonitor` (when full work-area release is active) or the pre-menu `rcWork`, and schedules a
/// deferred `tray_wake_verify` check so any concurrent Explorer rollback is caught cleanly.
///
/// Idempotent and panic/signal-safe.
pub fn end_temporary_tray_menu_work_area() -> bool {
    if !TEMP_TRAY_MENU_WORK_AREA_ACTIVE.swap(false, Ordering::SeqCst) {
        return false;
    }
    let hmon_raw = TEMP_TRAY_MENU_WORK_AREA_HMON.swap(0, Ordering::SeqCst);
    let saved_restore = RectPx::new(
        TEMP_TRAY_MENU_WORK_AREA_RESTORE_LEFT.swap(0, Ordering::SeqCst),
        TEMP_TRAY_MENU_WORK_AREA_RESTORE_TOP.swap(0, Ordering::SeqCst),
        TEMP_TRAY_MENU_WORK_AREA_RESTORE_RIGHT.swap(0, Ordering::SeqCst),
        TEMP_TRAY_MENU_WORK_AREA_RESTORE_BOTTOM.swap(0, Ordering::SeqCst),
    );
    let temp_bottom = TEMP_TRAY_MENU_WORK_AREA_TEMP_BOTTOM.swap(0, Ordering::SeqCst);

    let release_active = is_work_area_release_active();
    let mut live_mon_opt = None;
    let mut target_work_opt = None;
    if release_active && hmon_raw != 0 {
        let hmon = HMONITOR(hmon_raw as *mut _);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() } {
            let live_mon = RectPx::from(mi.rcMonitor);
            if live_mon.width() > 0 && live_mon.height() > 0 {
                live_mon_opt = Some(live_mon);
                target_work_opt = Some(target_work_area_for_monitor(hmon_raw, live_mon));
            }
        }
    }
    let target_restore = compute_temporary_tray_menu_restore_work_area(
        release_active,
        target_work_opt,
        live_mon_opt,
        saved_restore,
    );

    let ok = if target_restore.width() > 0 && target_restore.height() > 0 {
        let _guard = WorkAreaApplyGuard::enter();
        set_monitor_work_area(target_restore, false)
    } else {
        false
    };

    let restored_windows =
        if ok && release_active && hmon_raw != 0 && temp_bottom != 0 && temp_bottom < target_restore.bottom
        {
            restore_shrunk_maximized_windows_on_monitor(hmon_raw, target_restore, temp_bottom)
        } else {
            0
        };

    debug!(
        hmonitor = format_args!("0x{hmon_raw:X}"),
        restored_work = ?target_restore,
        temp_bottom,
        restored_windows,
        ok,
        release_active,
        "Ended temporary tray menu rcWork via SPI_SETWORKAREA (fWinIni=0)"
    );

    if release_active {
        request_work_area_verify_on_coordinator();
    }
    ok
}

/// Returns `true` when at least one non-fullscreen connected monitor currently has
/// `rcWork != target_work_area`.
pub fn any_monitor_work_area_needs_release() -> bool {
    let (monitors, count) = collect_monitor_work_areas();
    monitors[..count].iter().any(|&(hmon, mon_rect, work_rect)| {
        let target_work = target_work_area_for_monitor(hmon.0 as isize, mon_rect);
        !crate::shyness::occlusion::is_monitor_fullscreen_now(hmon)
            && monitor_work_area_needs_release(target_work, work_rect)
    })
}

const PROGMAN_W: &[u16] = &[b'P' as u16, b'r' as u16, b'o' as u16, b'g' as u16, b'm' as u16, b'a' as u16, b'n' as u16];
const WORKERW_W: &[u16] = &[b'W' as u16, b'o' as u16, b'r' as u16, b'k' as u16, b'e' as u16, b'r' as u16, b'W' as u16];
const MULTITASKING_VIEW_W: &[u16] = &[
    b'M' as u16, b'u' as u16, b'l' as u16, b't' as u16, b'i' as u16, b't' as u16, b'a' as u16,
    b's' as u16, b'k' as u16, b'i' as u16, b'n' as u16, b'g' as u16, b'V' as u16, b'i' as u16,
    b'e' as u16, b'w' as u16, b'F' as u16, b'r' as u16, b'a' as u16, b'm' as u16, b'e' as u16,
];
const CORE_WINDOW_W: &[u16] = &[
    b'W' as u16, b'i' as u16, b'n' as u16, b'd' as u16, b'o' as u16, b'w' as u16, b's' as u16,
    b'.' as u16, b'U' as u16, b'I' as u16, b'.' as u16, b'C' as u16, b'o' as u16, b'r' as u16,
    b'e' as u16, b'.' as u16, b'C' as u16, b'o' as u16, b'r' as u16, b'e' as u16, b'W' as u16,
    b'i' as u16, b'n' as u16, b'd' as u16, b'o' as u16, b'w' as u16,
];

fn is_shell_excluded_from_maximize_refresh_utf16(cls: &[u16]) -> bool {
    cls == SHELL_TRAY_W
        || cls == SHELL_SECONDARY_TRAY_W
        || cls == PROGMAN_W
        || cls == WORKERW_W
        || cls == MULTITASKING_VIEW_W
        || cls == CORE_WINDOW_W
}

struct MaximizedRefreshContext {
    self_pid: u32,
    explorer_pid: u32,
    refreshed: usize,
}

unsafe extern "system" fn refresh_maximized_windows_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut MaximizedRefreshContext);
    if !IsWindowVisible(hwnd).as_bool()
        || !IsZoomed(hwnd).as_bool()
        || IsIconic(hwnd).as_bool()
    {
        return BOOL(1);
    }

    let mut pid = 0u32;
    let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == ctx.self_pid {
        return BOOL(1);
    }

    let mut cloaked = 0u32;
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        (&mut cloaked as *mut u32).cast::<c_void>(),
        size_of::<u32>() as u32,
    )
    .is_ok()
        && cloaked != 0
    {
        return BOOL(1);
    }

    let mut cls_buf = [0u16; 64];
    let cls_len = GetClassNameW(hwnd, &mut cls_buf) as usize;
    if cls_len > 0 && is_shell_excluded_from_maximize_refresh_utf16(&cls_buf[..cls_len]) {
        return BOOL(1);
    }

    let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    if crate::shyness::occlusion::is_monitor_fullscreen_now(hmon) {
        return BOOL(1);
    }
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
        return BOOL(1);
    }
    let mon_rect = RectPx::from(mi.rcMonitor);
    let work_rect = RectPx::from(mi.rcWork);
    let target_work = target_work_area_for_monitor(hmon.0 as isize, mon_rect);
    if work_rect != target_work {
        return BOOL(1);
    }

    let mut win_r = RECT::default();
    if GetWindowRect(hwnd, &mut win_r).is_err() {
        return BOOL(1);
    }
    let win_rect = RectPx::from(win_r);

    let mut ext_r = RECT::default();
    let ext_rect = if DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        (&mut ext_r as *mut RECT).cast::<c_void>(),
        size_of::<RECT>() as u32,
    )
    .is_ok()
    {
        Some(RectPx::from(ext_r))
    } else {
        None
    };

    // Never resize a borderless fullscreen window (no WS_CAPTION and no WS_THICKFRAME covering
    // the full monitor) even if it happens to have WS_MAXIMIZE set on a background monitor.
    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
    let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
    let has_thickframe = (style & WS_THICKFRAME.0) != 0;
    let visible_rect = ext_rect
        .filter(|r| r.width() > 0 && r.height() > 0)
        .unwrap_or(win_rect);
    let covers_full_monitor = visible_rect.left <= mon_rect.left
        && visible_rect.top <= mon_rect.top
        && visible_rect.right >= mon_rect.right
        && visible_rect.bottom >= mon_rect.bottom;
    if covers_full_monitor && !has_caption && !has_thickframe {
        return BOOL(1);
    }

    if let Some(target) = compute_maximized_window_target_rect(target_work, win_rect, ext_rect) {
        // Notify non-Explorer apps asynchronously so Chromium/Electron `ScreenWin` refreshes
        // its cached display work area WITHOUT ever notifying `explorer.exe`.
        if ctx.explorer_pid != 0 && pid != 0 && pid != ctx.explorer_pid {
            let _ = SendNotifyMessageW(
                hwnd,
                WM_SETTINGCHANGE,
                WPARAM(SPI_SETWORKAREA.0 as usize),
                LPARAM(0),
            );
        }
        // Async reposition preserves WS_MAXIMIZE without unmaximizing/flashing or blocking AuraBar.
        let _ = SetWindowPos(
            hwnd,
            None,
            target.left,
            target.top,
            target.width(),
            target.height(),
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
        ctx.refreshed += 1;
    }

    BOOL(1)
}

struct ShrunkMaximizedRestoreCtx {
    self_pid: u32,
    explorer_pid: u32,
    target_hmon_raw: isize,
    mon_rect: RectPx,
    temp_bottom: i32,
    restored: usize,
}

unsafe extern "system" fn restore_shrunk_maximized_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut ShrunkMaximizedRestoreCtx);
    if !IsWindowVisible(hwnd).as_bool()
        || !IsZoomed(hwnd).as_bool()
        || IsIconic(hwnd).as_bool()
    {
        return BOOL(1);
    }

    let mut pid = 0u32;
    let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == ctx.self_pid {
        return BOOL(1);
    }

    let mut cloaked = 0u32;
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        (&mut cloaked as *mut u32).cast::<c_void>(),
        size_of::<u32>() as u32,
    )
    .is_ok()
        && cloaked != 0
    {
        return BOOL(1);
    }

    let mut cls_buf = [0u16; 64];
    let cls_len = GetClassNameW(hwnd, &mut cls_buf) as usize;
    if cls_len > 0 && is_shell_excluded_from_maximize_refresh_utf16(&cls_buf[..cls_len]) {
        return BOOL(1);
    }

    let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    if hmon.0 as isize != ctx.target_hmon_raw {
        return BOOL(1);
    }

    let mut win_r = RECT::default();
    if GetWindowRect(hwnd, &mut win_r).is_err() {
        return BOOL(1);
    }
    let win_rect = RectPx::from(win_r);

    let mut ext_r = RECT::default();
    let ext_rect = if DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        (&mut ext_r as *mut RECT).cast::<c_void>(),
        size_of::<RECT>() as u32,
    )
    .is_ok()
    {
        Some(RectPx::from(ext_r))
    } else {
        None
    };

    if let Some(target) = should_restore_shrunk_maximized_window(
        win_rect,
        ext_rect,
        ctx.mon_rect,
        ctx.temp_bottom,
    ) {
        if ctx.explorer_pid != 0 && pid != 0 && pid != ctx.explorer_pid {
            let _ = SendNotifyMessageW(
                hwnd,
                WM_SETTINGCHANGE,
                WPARAM(SPI_SETWORKAREA.0 as usize),
                LPARAM(0),
            );
        }
        let _ = SetWindowPos(
            hwnd,
            None,
            target.left,
            target.top,
            target.width(),
            target.height(),
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
        ctx.restored += 1;
    }

    BOOL(1)
}

/// Allocation-free safety net restoring any visible `IsZoomed` window on `hmon_raw` that shrank
/// to `temp_bottom` (±4px) during a temporary `SPI_SETWORKAREA` reservation back to full `mon_rect`.
fn restore_shrunk_maximized_windows_on_monitor(
    hmon_raw: isize,
    mon_rect: RectPx,
    temp_bottom: i32,
) -> usize {
    let self_pid = unsafe { GetCurrentProcessId() };
    let explorer_pid = primary_taskbar_hwnd()
        .map(|tray| {
            let mut pid = 0u32;
            unsafe {
                let _ = GetWindowThreadProcessId(tray, Some(&mut pid));
            }
            pid
        })
        .unwrap_or(0);

    let mut ctx = ShrunkMaximizedRestoreCtx {
        self_pid,
        explorer_pid,
        target_hmon_raw: hmon_raw,
        mon_rect,
        temp_bottom,
        restored: 0,
    };
    let ptr = (&mut ctx as *mut ShrunkMaximizedRestoreCtx) as isize;
    unsafe {
        let _ = EnumWindows(Some(restore_shrunk_maximized_enum_proc), LPARAM(ptr));
    }
    ctx.restored
}

/// Flicker-free expansion of already-maximized (`IsZoomed`) windows whose visible frame is still
/// clipped to the old taskbar work area after `SPI_SETWORKAREA(..., fWinIni = 0)` freed full
/// monitor bounds. Never sends `WM_SETTINGCHANGE` to `explorer.exe` and never blocks on hung apps.
pub fn refresh_maximized_windows_for_full_work_area() -> usize {
    let self_pid = unsafe { GetCurrentProcessId() };
    let explorer_pid = primary_taskbar_hwnd()
        .map(|tray| {
            let mut pid = 0u32;
            unsafe {
                let _ = GetWindowThreadProcessId(tray, Some(&mut pid));
            }
            pid
        })
        .unwrap_or(0);

    let mut ctx = MaximizedRefreshContext {
        self_pid,
        explorer_pid,
        refreshed: 0,
    };
    let ptr = (&mut ctx as *mut MaximizedRefreshContext) as isize;
    unsafe {
        let _ = EnumWindows(Some(refresh_maximized_windows_enum_proc), LPARAM(ptr));
    }
    if ctx.refreshed > 0 {
        debug!(
            refreshed = ctx.refreshed,
            "Expanded already-maximized windows to full monitor work area without flashing"
        );
    }
    ctx.refreshed
}

/// Logs actual `GetMonitorInfoW().rcMonitor`, `rcWork`, and configured `targetWork` for every
/// connected display and returns `(total_monitors, mismatched_non_fullscreen_monitors)`.
fn log_current_monitor_work_areas(phase: &str, use_info_level: bool) -> (usize, usize) {
    let (monitors, count) = collect_monitor_work_areas();
    let mut mismatched = 0usize;
    for &(hmon, mon_rect, work_rect) in &monitors[..count] {
        let fullscreen = crate::shyness::occlusion::is_monitor_fullscreen_now(hmon);
        let target_work = target_work_area_for_monitor(hmon.0 as isize, mon_rect);
        let needs_update = !fullscreen && monitor_work_area_needs_release(target_work, work_rect);
        if needs_update {
            mismatched += 1;
        }
        let device = monitor_device_name(hmon);
        if use_info_level {
            info!(
                phase,
                monitor = %device,
                hmonitor = format_args!("0x{:X}", hmon.0 as isize),
                rcMonitor = ?mon_rect,
                rcWork = ?work_rect,
                targetWork = ?target_work,
                fullscreen,
                matches_target = !needs_update,
                "Monitor work area status"
            );
        } else {
            debug!(
                phase,
                monitor = %device,
                hmonitor = format_args!("0x{:X}", hmon.0 as isize),
                rcMonitor = ?mon_rect,
                rcWork = ?work_rect,
                targetWork = ?target_work,
                fullscreen,
                matches_target = !needs_update,
                "Monitor work area status"
            );
        }
    }
    (count, mismatched)
}

/// Saves each monitor's original `rcWork` once and reconciles its work area to its configured
/// `target_work_area` (full `rcMonitor` when `shyness.enabled == true`, or reserved above the bar
/// when `shyness.enabled == false`) using `SystemParametersInfoW(SPI_SETWORKAREA, 0, &target, 0)`
/// (explicitly **without** `SPIF_SENDCHANGE`, so `explorer.exe` does not roll `rcWork.bottom`
/// back to `1032` and `ABS_AUTOHIDE` is never enabled).
///
/// Strictly skips monitors with an active fullscreen game/application so Exclusive Fullscreen
/// mode is never disrupted (including during `WM_DISPLAYCHANGE` resolution switches).
///
/// Returns `(monitors_updated, rate_limited)`.
fn apply_target_monitor_work_areas(respect_limiter: bool) -> (usize, bool) {
    if is_temporary_tray_menu_work_area_active() {
        return (0, false);
    }
    let Some(_guard) = WorkAreaApplyGuard::enter() else {
        return (0, false);
    };

    let (monitors, mon_count) = collect_monitor_work_areas();
    let any_mismatched = monitors[..mon_count].iter().any(|&(hmon, mon_rect, cur_work)| {
        let target_work = target_work_area_for_monitor(hmon.0 as isize, mon_rect);
        !crate::shyness::occlusion::is_monitor_fullscreen_now(hmon)
            && monitor_work_area_needs_release(target_work, cur_work)
    });

    if respect_limiter {
        let now = unsafe { GetTickCount64() };
        match try_acquire_work_area_reapply_slot(now, any_mismatched) {
            WorkAreaReapplyDecision::Allow => {}
            WorkAreaReapplyDecision::Cooldown => return (0, false),
            WorkAreaReapplyDecision::RateLimited => {
                if !WORK_AREA_RATE_LIMIT_WARNED.swap(true, Ordering::SeqCst) {
                    warn!(
                        max_attempts = WORK_AREA_MAX_REAPPLY_ATTEMPTS,
                        window_ms = WORK_AREA_REAPPLY_BURST_WINDOW_MS,
                        "Work area rollback reapply rate-limited to prevent infinite loop"
                    );
                }
                return (0, true);
            }
        }
    } else if any_mismatched {
        LAST_WORK_AREA_APPLY_TICK.store(unsafe { GetTickCount64() }, Ordering::SeqCst);
    }

    let (taskbars, tb_count) = collect_native_taskbars();
    let autohide = is_windows_autohide_enabled();

    let mut changed = 0usize;
    for &(hmon, mon_rect, cur_work) in &monitors[..mon_count] {
        if crate::shyness::occlusion::is_monitor_fullscreen_now(hmon) {
            debug!(
                hmonitor = format_args!("0x{:X}", hmon.0 as isize),
                "Skipping SPI_SETWORKAREA while fullscreen application is active on monitor"
            );
            continue;
        }
        let tb_rect = find_taskbar_rect_for_monitor(hmon, &taskbars[..tb_count], false);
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

        let target_work = target_work_area_for_monitor(hmon.0 as isize, mon_rect);
        if monitor_work_area_needs_release(target_work, cur_work)
            && set_monitor_work_area(target_work, false)
        {
            changed += 1;
            debug!(
                hmonitor = format_args!("0x{:X}", hmon.0 as isize),
                prev_work = ?cur_work,
                new_work = ?target_work,
                "Updated monitor work area via SPI_SETWORKAREA (fWinIni=0)"
            );
        }
    }

    (changed, false)
}

/// Updates the per-monitor target work areas and immediately reconciles all non-fullscreen
/// monitors (`SPI_SETWORKAREA(..., fWinIni = 0)`) and already-maximized (`IsZoomed`) windows.
pub fn sync_target_work_areas(targets: HashMap<isize, RectPx>, reason: &str) -> WorkAreaVerifyReport {
    set_target_work_areas(targets);
    if !should_allow_full_work_area_reapply(
        is_work_area_release_active(),
        is_temporary_tray_menu_work_area_active(),
    ) {
        return WorkAreaVerifyReport::default();
    }

    let (total_monitors, mismatched_before) = log_current_monitor_work_areas(reason, false);
    if mismatched_before == 0 {
        mark_work_area_verified_clean();
        return WorkAreaVerifyReport {
            total_monitors,
            shrunk_before: 0,
            updated: 0,
            shrunk_after: 0,
            refreshed_windows: 0,
            rate_limited: false,
        };
    }

    reset_work_area_reapply_limiter();
    let (updated, rate_limited) = apply_target_monitor_work_areas(false);
    let (_, mismatched_after) = if updated > 0 {
        log_current_monitor_work_areas(reason, false)
    } else {
        (total_monitors, mismatched_before)
    };
    if mismatched_after == 0 {
        mark_work_area_verified_clean();
    }
    let refreshed_windows = if updated > 0 {
        refresh_maximized_windows_for_full_work_area()
    } else {
        0
    };

    WorkAreaVerifyReport {
        total_monitors,
        shrunk_before: mismatched_before,
        updated,
        shrunk_after: mismatched_after,
        refreshed_windows,
        rate_limited,
    }
}

/// Checks actual `GetMonitorInfoW().rcWork` for all monitors against their configured
/// `target_work_area`, logs diagnostics, and re-applies `SPI_SETWORKAREA` with `fWinIni = 0`
/// (guarded against infinite loops) if `explorer.exe` rolled any monitor back. Also refreshes
/// already-maximized windows when work area updates.
pub fn verify_and_reapply_work_areas(reason: &str) -> WorkAreaVerifyReport {
    if !should_allow_full_work_area_reapply(
        is_work_area_release_active(),
        is_temporary_tray_menu_work_area_active(),
    ) {
        if is_temporary_tray_menu_work_area_active() {
            debug!(
                reason,
                "Suppressing work area verify/reapply while temporary tray menu work area is active"
            );
        }
        return WorkAreaVerifyReport::default();
    }

    let is_startup = reason == "startup_verify";
    let (total_monitors, shrunk_before) = log_current_monitor_work_areas(reason, is_startup);
    if shrunk_before == 0 {
        mark_work_area_verified_clean();
        return WorkAreaVerifyReport {
            total_monitors,
            shrunk_before: 0,
            updated: 0,
            shrunk_after: 0,
            refreshed_windows: 0,
            rate_limited: false,
        };
    }

    if !is_startup {
        let _ = log_current_monitor_work_areas(reason, true);
    }

    let (updated, rate_limited) = apply_target_monitor_work_areas(true);
    let (_, shrunk_after) = if updated > 0 {
        log_current_monitor_work_areas("post_reapply", true)
    } else {
        (total_monitors, shrunk_before)
    };

    if updated > 0 && shrunk_after > 0 {
        warn!(
            reason,
            updated,
            shrunk_after,
            "SPI_SETWORKAREA(fWinIni=0) did not stick for all monitors — OS/Explorer kept rcWork out of sync"
        );
    } else if shrunk_after == 0 {
        mark_work_area_verified_clean();
    }

    let refreshed_windows = if updated > 0 && shrunk_after < shrunk_before {
        refresh_maximized_windows_for_full_work_area()
    } else {
        0
    };

    WorkAreaVerifyReport {
        total_monitors,
        shrunk_before,
        updated,
        shrunk_after,
        refreshed_windows,
        rate_limited,
    }
}

/// Re-applies full-monitor `SPI_SETWORKAREA` (`fWinIni = 0`) if `explorer.exe` shrank any
/// monitor's `rcWork` back while AuraBar is running (`WM_SETTINGCHANGE`, `WM_DISPLAYCHANGE`,
/// `TaskbarCreated`). Returns the number of monitors updated.
pub fn reapply_full_monitor_work_areas_if_needed() -> usize {
    verify_and_reapply_work_areas("reapply").updated
}

/// Allocation-free, panic/signal-safe restoration of every monitor's `rcWork`.
/// Uses the exact saved `orig_work_rect` when available; when `recompute_for_unsaved` is `true`
/// (e.g. `--restore` or after a monitor resolution change), recomputes standard docked `rcWork`
/// from the actual visible `Shell_TrayWnd` / `Shell_SecondaryTrayWnd` rect and broadcasts
/// `SPIF_SENDCHANGE` so Windows and maximized windows immediately restore the taskbar margin.
fn restore_work_areas(recompute_for_unsaved: bool, force_broadcast: bool) {
    let _guard = WorkAreaApplyGuard::enter();
    reset_work_area_reapply_limiter();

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
            let tb_rect = find_taskbar_rect_for_monitor(hmon, &taskbars[..tb_count], true);
            compute_default_work_area_for_monitor(mon_rect, tb_rect, autohide)
        } else {
            continue;
        };

        if cur_work != target_work || force_broadcast {
            let _ = set_monitor_work_area(target_work, true);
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
            // and click-through (WS_EX_TRANSPARENT). Never call SW_HIDE or SWP_FRAMECHANGED on Shell_TrayWnd.
            if alpha_ok && !IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        } else if IsWindowVisible(hwnd).as_bool() {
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
    if hwnd_raw == PROXY_TRAY_HWND.load(Ordering::SeqCst) {
        return false;
    }
    let mut pid = 0u32;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
        return false;
    }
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
    reset_work_area_reapply_limiter();

    // Mark hidden BEFORE mutating styles/work-area so even a mid-loop panic restores everything.
    TASKBAR_HIDDEN.store(true, Ordering::SeqCst);

    let (handles, count) = collect_native_taskbars();
    for &(hwnd, is_primary) in &handles[..count] {
        if !is_hwnd_already_suppressed(hwnd, is_primary) {
            suppress_native_taskbar_hwnd(hwnd, is_primary);
        }
    }

    // Reconcile per-monitor work areas via SPI_SETWORKAREA (fWinIni = 0, NO SPIF_SENDCHANGE)
    // instead of ABS_AUTOHIDE so Shell_TrayWnd stays in its docked rect, DesktopWindowContentBridge
    // stays vis=true, and explorer.exe is not provoked into resetting rcWork.bottom back to 1032.
    let (work_areas_released, refreshed_windows) = if release_work_area {
        let (released, _) = apply_target_monitor_work_areas(false);
        let (_, shrunk_after) = log_current_monitor_work_areas("startup", true);
        if shrunk_after > 0 {
            warn!(
                released,
                shrunk_after,
                "Startup SPI_SETWORKAREA(fWinIni=0) left mismatched monitor(s); deferred verify timer will re-check"
            );
        }
        let refreshed = if released > 0 {
            refresh_maximized_windows_for_full_work_area()
        } else {
            0
        };
        (released, refreshed)
    } else {
        (0, 0)
    };

    info!(
        count,
        release_work_area,
        work_areas_released,
        refreshed_windows,
        "Suppressed native Windows taskbars (primary visible+alpha0+click-through; SPI_SETWORKAREA fWinIni=0 without ABS_AUTOHIDE)"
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
            request_work_area_verify_on_coordinator();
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
        request_work_area_verify_on_coordinator();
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
        if !is_hwnd_already_suppressed(hwnd, is_primary) {
            suppress_native_taskbar_hwnd(hwnd, is_primary);
        }
    }

    if RELEASE_WORK_AREA.load(Ordering::SeqCst) {
        clear_temporary_tray_menu_work_area_state();
        reset_work_area_reapply_limiter();
        let (released, _) = apply_target_monitor_work_areas(false);
        let _ = log_current_monitor_work_areas("rehide", released > 0);
        if released > 0 {
            let _ = refresh_maximized_windows_for_full_work_area();
        }
    } else {
        let _ = end_temporary_tray_menu_work_area();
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
    force_work_area_broadcast: bool,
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
    clear_target_work_areas_nonblocking();

    if restore_work_area {
        restore_work_areas(recompute_work_area_if_unsaved, force_work_area_broadcast);
    } else {
        SAVED_WORK_AREAS.clear_all();
    }
}

/// Idempotent, allocation-free emergency restoration safe to invoke from panic hooks,
/// console signal handlers, `WM_QUERYENDSESSION`, `WM_ENDSESSION`, and `Drop`.
pub fn restore_native_taskbar_emergency() {
    let had_proxy = destroy_proxy_tray_hwnd_if_registered();
    NATIVE_TRAY_PROBE_DEPTH.store(0, Ordering::SeqCst);
    SHELL_TRAY_HIT_TEST_ACTIVE.store(false, Ordering::SeqCst);
    restore_and_hide_overflow_donor(None, true);
    if TASKBAR_HIDDEN.swap(false, Ordering::SeqCst) {
        let was_releasing = RELEASE_WORK_AREA.swap(false, Ordering::SeqCst);
        if was_releasing {
            clear_temporary_tray_menu_work_area_state();
        } else {
            let _ = end_temporary_tray_menu_work_area();
        }
        restore_native_taskbars_inner(was_releasing, was_releasing, true, was_releasing);
    } else {
        let _ = end_temporary_tray_menu_work_area();
        if SHELL_TRAY_WAKE_ACTIVE.load(Ordering::SeqCst) {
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
    if had_proxy {
        let msg = PROXY_TASKBAR_CREATED_MSG.load(Ordering::SeqCst);
        let _ = broadcast_taskbar_created(msg);
    }
}

/// Unconditionally shows native Windows taskbars and restores standard docked `rcWork` via
/// `SPI_SETWORKAREA` + `SPIF_SENDCHANGE` (used by the `--restore` CLI recovery command).
pub fn restore_native_taskbar_force() {
    NATIVE_TRAY_PROBE_DEPTH.store(0, Ordering::SeqCst);
    SHELL_TRAY_HIT_TEST_ACTIVE.store(false, Ordering::SeqCst);
    clear_temporary_tray_menu_work_area_state();
    TASKBAR_HIDDEN.store(false, Ordering::SeqCst);
    RELEASE_WORK_AREA.store(false, Ordering::SeqCst);
    restore_native_taskbars_inner(true, true, true, true);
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

    pub fn begin_temporary_tray_menu_work_area(hmonitor: HMONITOR, menu_floor_y: i32) -> bool {
        begin_temporary_tray_menu_work_area(hmonitor, menu_floor_y)
    }

    pub fn end_temporary_tray_menu_work_area() -> bool {
        end_temporary_tray_menu_work_area()
    }

    pub fn is_temporary_tray_menu_work_area_active() -> bool {
        is_temporary_tray_menu_work_area_active()
    }

    pub fn set_target_work_areas(targets: HashMap<isize, RectPx>) {
        set_target_work_areas(targets);
    }

    pub fn sync_target_work_areas(
        targets: HashMap<isize, RectPx>,
        reason: &str,
    ) -> WorkAreaVerifyReport {
        sync_target_work_areas(targets, reason)
    }
}

impl Drop for NativeTaskbarGuard {
    fn drop(&mut self) {
        if self.active {
            restore_native_taskbar_emergency();
            info!("Restored native Windows taskbars on exit");
        } else {
            let had_proxy = destroy_proxy_tray_hwnd_if_registered();
            let _ = end_temporary_tray_menu_work_area();
            if had_proxy {
                let msg = PROXY_TASKBAR_CREATED_MSG.load(Ordering::SeqCst);
                let _ = broadcast_taskbar_created(msg);
            }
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

    #[test]
    fn rollback_detector_and_reapply_loop_protection() {
        let primary_mon = RectPx::new(0, 0, 1920, 1080);
        let primary_shrunk = RectPx::new(0, 0, 1920, 1032);
        let secondary_mon = RectPx::new(-1920, 0, 0, 1080);
        let secondary_shrunk = RectPx::new(-1920, 0, 0, 1032);

        // Rollback detection checks rcWork != rcMonitor on both primary and negative-origin monitors.
        assert!(monitor_work_area_needs_release(primary_mon, primary_shrunk));
        assert!(!monitor_work_area_needs_release(primary_mon, primary_mon));
        assert!(monitor_work_area_needs_release(
            secondary_mon,
            secondary_shrunk
        ));
        assert!(!monitor_work_area_needs_release(
            secondary_mon,
            secondary_mon
        ));
        assert!(!monitor_work_area_needs_release(
            RectPx::default(),
            primary_shrunk
        ));

        // Rate limiter allows up to `max_attempts` spaced by `min_interval_ms`, then stops infinite loops.
        let mut limiter = WorkAreaReapplyLimiter::new(120, 5_000, 3);

        // No shrunk monitor -> no-op (Cooldown), does not consume budget.
        assert_eq!(
            limiter.evaluate_attempt(1_000, false),
            WorkAreaReapplyDecision::Cooldown
        );
        assert_eq!(limiter.attempts_in_window, 0);

        // Attempt 1 allowed.
        assert_eq!(
            limiter.evaluate_attempt(1_000, true),
            WorkAreaReapplyDecision::Allow
        );
        // Too soon (< 120ms) -> Cooldown without consuming attempt budget.
        assert_eq!(
            limiter.evaluate_attempt(1_050, true),
            WorkAreaReapplyDecision::Cooldown
        );
        assert_eq!(limiter.attempts_in_window, 1);

        // Debounced 250ms retry (>= 120ms) -> Attempt 2 allowed.
        assert_eq!(
            limiter.evaluate_attempt(1_250, true),
            WorkAreaReapplyDecision::Allow
        );
        // Attempt 3 allowed.
        assert_eq!(
            limiter.evaluate_attempt(1_500, true),
            WorkAreaReapplyDecision::Allow
        );
        // Attempt 4 within burst window -> RateLimited (breaks infinite loop).
        assert_eq!(
            limiter.evaluate_attempt(1_750, true),
            WorkAreaReapplyDecision::RateLimited
        );
        assert_eq!(
            limiter.evaluate_attempt(3_000, true),
            WorkAreaReapplyDecision::RateLimited
        );

        // Once the burst window (5_000ms from 1_000 -> 6_000ms) expires, budget resets.
        assert_eq!(
            limiter.evaluate_attempt(6_000, true),
            WorkAreaReapplyDecision::Allow
        );
        assert_eq!(limiter.attempts_in_window, 1);

        // Clean verification resets the burst counter immediately.
        limiter.on_verified_clean();
        assert_eq!(limiter.attempts_in_window, 0);
        assert_eq!(
            limiter.evaluate_attempt(6_250, true),
            WorkAreaReapplyDecision::Allow
        );

        // Explicit reset clears both cooldown and burst state (e.g. WM_DISPLAYCHANGE / TaskbarCreated).
        limiter.reset();
        assert_eq!(
            limiter.evaluate_attempt(6_260, true),
            WorkAreaReapplyDecision::Allow
        );
    }

    #[test]
    fn restore_work_area_calculation_primary_and_negative_secondary_monitors() {
        // Primary monitor (0, 0) -> (1920, 1080) with bottom 48px Shell_TrayWnd.
        let mon_primary = RectPx::new(0, 0, 1920, 1080);
        let tb_primary = RectPx::new(0, 1032, 1920, 1080);
        assert_eq!(
            compute_default_work_area_for_monitor(mon_primary, Some(tb_primary), false),
            RectPx::new(0, 0, 1920, 1032)
        );

        // Secondary monitor to the LEFT with negative X coordinates: (-1920, 0) -> (0, 1080).
        let mon_left = RectPx::new(-1920, 0, 0, 1080);
        let tb_left_bottom = RectPx::new(-1920, 1032, 0, 1080);
        assert_eq!(
            compute_default_work_area_for_monitor(mon_left, Some(tb_left_bottom), false),
            RectPx::new(-1920, 0, 0, 1032)
        );

        // Secondary monitor with BOTH negative X and negative Y offset: (-1920, -200) -> (0, 880).
        let mon_neg_xy = RectPx::new(-1920, -200, 0, 880);
        let tb_neg_xy_bottom = RectPx::new(-1920, 832, 0, 880);
        assert_eq!(
            compute_default_work_area_for_monitor(mon_neg_xy, Some(tb_neg_xy_bottom), false),
            RectPx::new(-1920, -200, 0, 832)
        );

        // Secondary monitor ABOVE primary: (0, -1080) -> (1920, 0).
        let mon_above = RectPx::new(0, -1080, 1920, 0);
        let tb_above_bottom = RectPx::new(0, -48, 1920, 0);
        assert_eq!(
            compute_default_work_area_for_monitor(mon_above, Some(tb_above_bottom), false),
            RectPx::new(0, -1080, 1920, -48)
        );

        // Secondary monitor to the RIGHT: (1920, 0) -> (3840, 1080).
        let mon_right = RectPx::new(1920, 0, 3840, 1080);
        let tb_right_bottom = RectPx::new(1920, 1032, 3840, 1080);
        assert_eq!(
            compute_default_work_area_for_monitor(mon_right, Some(tb_right_bottom), false),
            RectPx::new(1920, 0, 3840, 1032)
        );

        // Top-docked taskbar on negative-X secondary monitor.
        assert_eq!(
            compute_default_work_area_for_monitor(
                mon_left,
                Some(RectPx::new(-1920, 0, 0, 48)),
                false
            ),
            RectPx::new(-1920, 48, 0, 1080)
        );

        // Secondary monitor with no visible Shell_SecondaryTrayWnd (taskbar disabled on secondary).
        assert_eq!(
            compute_default_work_area_for_monitor(mon_left, None, false),
            mon_left
        );
        // Taskbar belonging to primary monitor must not shrink negative-X secondary monitor.
        assert_eq!(
            compute_default_work_area_for_monitor(mon_left, Some(tb_primary), false),
            mon_left
        );
        // Auto-hide enabled keeps full monitor bounds on secondary monitor too.
        assert_eq!(
            compute_default_work_area_for_monitor(mon_left, Some(tb_left_bottom), true),
            mon_left
        );
    }

    #[test]
    fn maximized_window_target_rect_preserves_dwm_frame_overhang() {
        // Primary 1920x1080: Chrome/VS Code maximized at old 1032 work area with 8px DWM frame.
        let mon1 = RectPx::new(0, 0, 1920, 1080);
        let win1 = RectPx::new(-8, -8, 1928, 1040);
        let ext1 = RectPx::new(0, 0, 1920, 1032);
        assert_eq!(
            compute_maximized_window_target_rect(mon1, win1, Some(ext1)),
            Some(RectPx::new(-8, -8, 1928, 1088))
        );

        // Secondary (-1920, 0, 0, 1080): maximized window with 8px DWM frame.
        let mon2 = RectPx::new(-1920, 0, 0, 1080);
        let win2 = RectPx::new(-1928, -8, 8, 1040);
        let ext2 = RectPx::new(-1920, 0, 0, 1032);
        assert_eq!(
            compute_maximized_window_target_rect(mon2, win2, Some(ext2)),
            Some(RectPx::new(-1928, -8, 8, 1088))
        );

        // Borderless maximized window (zero DWM overhang).
        let borderless = RectPx::new(0, 0, 1920, 1032);
        assert_eq!(
            compute_maximized_window_target_rect(mon1, borderless, Some(borderless)),
            Some(mon1)
        );

        // Already covering full 1920x1080 -> None (no redundant SetWindowPos).
        assert_eq!(
            compute_maximized_window_target_rect(mon1, RectPx::new(-8, -8, 1928, 1088), Some(mon1)),
            None
        );

        // Fallback when DWMWA_EXTENDED_FRAME_BOUNDS is unavailable.
        assert_eq!(
            compute_maximized_window_target_rect(mon1, win1, None),
            Some(RectPx::new(-8, -8, 1928, 1088))
        );

        // Small non-filling window -> None.
        assert_eq!(
            compute_maximized_window_target_rect(
                mon1,
                RectPx::new(100, 100, 800, 600),
                Some(RectPx::new(100, 100, 800, 600))
            ),
            None
        );
    }

    #[test]
    fn temporary_tray_menu_work_area_calculation_and_reapply_suppression() {
        let mon_primary = RectPx::new(0, 0, 1920, 1080);
        // Full 1080p work area reserved down to right_segment.top - 4 = 1024.
        assert_eq!(
            compute_temporary_tray_menu_work_area(mon_primary, mon_primary, 1024),
            Some(RectPx::new(0, 0, 1920, 1024))
        );

        // Already shrunk below menu_floor_y -> no-op (None).
        let already_smaller = RectPx::new(0, 0, 1920, 1000);
        assert_eq!(
            compute_temporary_tray_menu_work_area(mon_primary, already_smaller, 1024),
            None
        );

        // Docked 1032 work area still shrinks to 1024 if AuraBar right segment sits higher.
        let docked_1032 = RectPx::new(0, 0, 1920, 1032);
        assert_eq!(
            compute_temporary_tray_menu_work_area(mon_primary, docked_1032, 1024),
            Some(RectPx::new(0, 0, 1920, 1024))
        );

        // Clamping: above monitor top -> monitor.top + 1; at/below monitor bottom -> None.
        assert_eq!(
            compute_temporary_tray_menu_work_area(mon_primary, mon_primary, -20),
            Some(RectPx::new(0, 0, 1920, 1))
        );
        assert_eq!(
            compute_temporary_tray_menu_work_area(mon_primary, mon_primary, 1080),
            None
        );
        assert_eq!(
            compute_temporary_tray_menu_work_area(mon_primary, mon_primary, 1200),
            None
        );

        // Secondary monitors with negative X and negative Y coordinates.
        let mon_left = RectPx::new(-1920, 0, 0, 1080);
        assert_eq!(
            compute_temporary_tray_menu_work_area(mon_left, mon_left, 1024),
            Some(RectPx::new(-1920, 0, 0, 1024))
        );
        let mon_above = RectPx::new(0, -1080, 1920, 0);
        assert_eq!(
            compute_temporary_tray_menu_work_area(mon_above, mon_above, -56),
            Some(RectPx::new(0, -1080, 1920, -56))
        );

        // Degenerate monitor rect -> None.
        assert_eq!(
            compute_temporary_tray_menu_work_area(RectPx::default(), mon_primary, 1024),
            None
        );

        // Auto-return to 1080px (`tray_wake_verify` / `shell_change`) MUST be suppressed while
        // `temporary_tray_menu_work_area` is active, and re-enabled once cleared.
        assert!(should_allow_full_work_area_reapply(true, false));
        assert!(!should_allow_full_work_area_reapply(true, true));
        assert!(!should_allow_full_work_area_reapply(false, false));
        assert!(!should_allow_full_work_area_reapply(false, true));

        // Live atomic suppression check (restores clean state without touching Win32 rcWork).
        assert!(!NativeTaskbarGuard::is_temporary_tray_menu_work_area_active());
        TEMP_TRAY_MENU_WORK_AREA_ACTIVE.store(true, Ordering::SeqCst);
        assert!(NativeTaskbarGuard::is_temporary_tray_menu_work_area_active());
        let report = verify_and_reapply_work_areas("tray_wake_verify");
        assert_eq!(report, WorkAreaVerifyReport::default());
        clear_temporary_tray_menu_work_area_state();
        assert!(!NativeTaskbarGuard::is_temporary_tray_menu_work_area_active());
    }

    #[test]
    fn temporary_work_area_allowlist_and_shrunk_maximized_window_restore() {
        assert!(requires_temporary_work_area_for_tray_menu(Some(
            r"C:\Program Files (x86)\360\Total Security\safemon\QHSafeTray.exe"
        )));
        assert!(requires_temporary_work_area_for_tray_menu(Some(
            "c:/apps/qhsafetray.EXE"
        )));
        assert!(!requires_temporary_work_area_for_tray_menu(Some(
            r"C:\Users\a\AppData\Local\Microsoft\OneDrive\OneDrive.exe"
        )));
        assert!(!requires_temporary_work_area_for_tray_menu(Some(
            r"C:\Apps\Antigravity.exe"
        )));
        assert!(!requires_temporary_work_area_for_tray_menu(Some(
            r"C:\Program Files\AmneziaVPN\AmneziaVPN.exe"
        )));
        assert!(!requires_temporary_work_area_for_tray_menu(Some(
            r"C:\Windows\System32\SecurityHealthSystray.exe"
        )));
        assert!(!requires_temporary_work_area_for_tray_menu(None));

        let monitor = RectPx::new(0, 0, 1920, 1080);

        // Borderless maximized window (VS Code / Electron) shrunk to 1022px -> restore to 1080px.
        assert_eq!(
            should_restore_shrunk_maximized_window(
                RectPx::new(0, 0, 1920, 1022),
                Some(RectPx::new(0, 0, 1920, 1022)),
                monitor,
                1022
            ),
            Some(RectPx::new(0, 0, 1920, 1080))
        );

        // Standard Win32 window with 8px DWM shadow overhang (visible bottom 1022, outer bottom 1030).
        assert_eq!(
            should_restore_shrunk_maximized_window(
                RectPx::new(-8, -8, 1928, 1030),
                Some(RectPx::new(0, 0, 1920, 1022)),
                monitor,
                1022
            ),
            Some(RectPx::new(-8, -8, 1928, 1088))
        );

        // Within ±4px tolerance (1024 vs temp_work_bottom=1022) -> restore.
        assert_eq!(
            should_restore_shrunk_maximized_window(
                RectPx::new(0, 0, 1920, 1024),
                None,
                monitor,
                1022
            ),
            Some(RectPx::new(0, 0, 1920, 1080))
        );

        // Already full height or unrelated height -> None.
        assert_eq!(
            should_restore_shrunk_maximized_window(
                RectPx::new(0, 0, 1920, 1080),
                Some(RectPx::new(0, 0, 1920, 1080)),
                monitor,
                1022
            ),
            None
        );
        assert_eq!(
            should_restore_shrunk_maximized_window(
                RectPx::new(0, 0, 1920, 900),
                None,
                monitor,
                1022
            ),
            None
        );
    }

    #[test]
    fn compute_target_work_area_handles_shyness_margins_negative_display_and_fullscreen() {
        let primary = RectPx::new(0, 0, 1920, 1080);
        let display2 = RectPx::new(-1920, 0, 0, 1080);

        // shyness = true -> full rcMonitor regardless of bar position.
        assert_eq!(
            compute_target_work_area(primary, true, true, false, Some(1026), 4),
            primary
        );

        // shyness = false with bar_top_px = Some(1026) and gap = 4 -> bottom = 1022.
        assert_eq!(
            compute_target_work_area(primary, true, false, false, Some(1026), 4),
            RectPx::new(0, 0, 1920, 1022)
        );

        // Increased bottom_margin_dip (bar_top_px = Some(990)) -> bottom = 986.
        assert_eq!(
            compute_target_work_area(primary, true, false, false, Some(990), 4),
            RectPx::new(0, 0, 1920, 986)
        );

        // Negative-origin DISPLAY2 (-1920..0 x 0..1080) preserves negative X coordinates.
        assert_eq!(
            compute_target_work_area(display2, true, false, false, Some(1026), 4),
            RectPx::new(-1920, 0, 0, 1022)
        );

        // Bar disabled on monitor (has_visible_bar = false) -> full rcMonitor.
        assert_eq!(
            compute_target_work_area(display2, false, false, false, Some(1026), 4),
            display2
        );

        // bar_top_px = None -> full rcMonitor.
        assert_eq!(
            compute_target_work_area(primary, true, false, false, None, 4),
            primary
        );

        // Active fullscreen game even when shyness = false -> full rcMonitor.
        assert_eq!(
            compute_target_work_area(primary, true, false, true, Some(1026), 4),
            primary
        );

        // Clamping: bar_top_px too high clamps bottom to monitor.top + 200.
        assert_eq!(
            compute_target_work_area(primary, true, false, false, Some(120), 4),
            RectPx::new(0, 0, 1920, 200)
        );

        // resolve_target_work_area falls back to live mon_rect if missing or resolution changed.
        let mut map = HashMap::new();
        map.insert(101, RectPx::new(0, 0, 1920, 1022));
        assert_eq!(
            resolve_target_work_area(&map, 101, primary),
            RectPx::new(0, 0, 1920, 1022)
        );
        let primary_4k = RectPx::new(0, 0, 3840, 2160);
        assert_eq!(resolve_target_work_area(&map, 101, primary_4k), primary_4k);
        assert_eq!(resolve_target_work_area(&map, 202, display2), display2);
    }

    #[test]
    fn maximized_window_resize_preserves_dwm_frame_overhang_when_shrinking_and_expanding() {
        let full_1080 = RectPx::new(0, 0, 1920, 1080);
        let work_1022 = RectPx::new(0, 0, 1920, 1022);
        let work_986 = RectPx::new(0, 0, 1920, 986);

        // Standard Win32/Chromium maximized window with 8px invisible DWM border shrinking 1080 -> 1022.
        let win_1080 = RectPx::new(-8, -8, 1928, 1088);
        let ext_1080 = RectPx::new(0, 0, 1920, 1080);
        let target_1022 = compute_maximized_window_target_rect(work_1022, win_1080, Some(ext_1080))
            .expect("should shrink maximized window to 1022");
        assert_eq!(target_1022, RectPx::new(-8, -8, 1928, 1030));
        // Visible bottom (outer bottom - 8px bottom overhang) lands pixel-for-pixel at 1022.
        assert_eq!(target_1022.bottom - 8, work_1022.bottom);

        // Already matching 1022 -> None (no redundant SetWindowPos).
        assert_eq!(
            compute_maximized_window_target_rect(
                work_1022,
                target_1022,
                Some(RectPx::new(0, 0, 1920, 1022))
            ),
            None
        );

        // Raising bottom_margin_dip shrinks further 1022 -> 986 with 7px side/bottom shadow.
        let win_7px = RectPx::new(-7, 0, 1927, 1029);
        let ext_7px = RectPx::new(0, 0, 1920, 1022);
        let target_986 = compute_maximized_window_target_rect(work_986, win_7px, Some(ext_7px))
            .expect("should shrink window with 7px DWM shadow to 986");
        assert_eq!(target_986, RectPx::new(-7, 0, 1927, 993));
        assert_eq!(target_986.bottom - 7, work_986.bottom);

        // Re-enabling shyness expands 986 -> 1080 preserving exact 7px DWM overhang.
        let target_1080 = compute_maximized_window_target_rect(
            full_1080,
            target_986,
            Some(RectPx::new(0, 0, 1920, 986)),
        )
        .expect("should expand window back to 1080");
        assert_eq!(target_1080, RectPx::new(-7, 0, 1927, 1087));
        assert_eq!(target_1080.bottom - 7, full_1080.bottom);

        // Negative-origin DISPLAY2 shrinking 1080 -> 1022 with 8px DWM overhang.
        let d2_work = RectPx::new(-1920, 0, 0, 1022);
        let d2_win = RectPx::new(-1928, -8, 8, 1088);
        let d2_ext = RectPx::new(-1920, 0, 0, 1080);
        let d2_target = compute_maximized_window_target_rect(d2_work, d2_win, Some(d2_ext))
            .expect("should shrink maximized window on negative-X DISPLAY2");
        assert_eq!(d2_target, RectPx::new(-1928, -8, 8, 1030));
        assert_eq!(d2_target.bottom - 8, d2_work.bottom);
    }

    #[test]
    fn qhsafe_temporary_work_area_restores_target_work_area_and_skips_when_already_reserved() {
        let mon = RectPx::new(0, 0, 1920, 1080);
        let target_1022 = RectPx::new(0, 0, 1920, 1022);

        // When shyness = false (target_work_area.bottom == 1022) and QHSafeTray menu_floor_y is
        // 1022 or 1024, no temporary SPI_SETWORKAREA shift is needed at all.
        assert_eq!(
            compute_temporary_tray_menu_work_area(mon, target_1022, 1022),
            None
        );
        assert_eq!(
            compute_temporary_tray_menu_work_area(mon, target_1022, 1024),
            None
        );

        // If QHSafeTray requires an even higher menu floor (e.g. 980 < 1022), ending the temporary
        // work area restores `target_1022` — NOT hardcoded `rcMonitor` (1080).
        let temp_980 = compute_temporary_tray_menu_work_area(mon, target_1022, 980)
            .expect("temporary shift needed when menu_floor_y < target.bottom");
        assert_eq!(temp_980, RectPx::new(0, 0, 1920, 980));
        assert_eq!(
            compute_temporary_tray_menu_restore_work_area(
                true,
                Some(target_1022),
                Some(mon),
                target_1022,
            ),
            target_1022
        );

        // Shrunk maximized window restores back to `target_1022` (not 1080).
        assert_eq!(
            should_restore_shrunk_maximized_window(
                RectPx::new(-8, -8, 1928, 988),
                Some(RectPx::new(0, 0, 1920, 980)),
                target_1022,
                980,
            ),
            Some(RectPx::new(-8, -8, 1928, 1030))
        );

        // When shyness = true (target == rcMonitor), restores full rcMonitor.
        assert_eq!(
            compute_temporary_tray_menu_restore_work_area(true, Some(mon), Some(mon), mon),
            mon
        );
    }
}
