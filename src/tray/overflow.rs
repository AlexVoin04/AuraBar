//! Hybrid user-space bridge for Windows 11 and classic/StartAllBack hidden tray icons (`^`).
//!
//! Strictly user-space (no DLL injection or reading `explorer.exe` memory):
//! - **Variant A (preferred):** invisibly wake `Shell_TrayWnd` if `SW_HIDE`, invoke the native
//!   chevron via cascaded UIA / `BM_CLICK`, and reposition the native overflow flyout strictly
//!   above the clicked AuraBar `^` button.
//! - **Variant B (automatic fallback):** enumerate third-party tray icon items via UIA from
//!   overflow islands, `NotifyIconOverflowWindow`, `ToolbarWindow32`, and `Shell_TrayWnd`
//!   (filtering built-in system duplicates), resolve real color icons from
//!   `HKCU\Control Panel\NotifyIconSettings\*` (`IconSnapshot` / `ExecutablePath`) or running
//!   processes / `shell:AppsFolder\<AUMID>`, and render them in AuraBar's Fluent icon grid.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fmt::Write as _;
use std::mem::{size_of, ManuallyDrop};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use tracing::debug;
use windows::core::{w, BOOL, BSTR, GUID, Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, COLORREF, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HANDLE, HWND, LPARAM, POINT, RECT,
    WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    REG_BINARY, REG_DWORD, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Variant::{
    VariantClear, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BSTR, VT_I4,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationCondition,
    IUIAutomationElement, IUIAutomationElement6, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, TreeScope_Descendants, UIA_AutomationIdPropertyId,
    UIA_ButtonControlTypeId, UIA_ClassNamePropertyId, UIA_ControlTypePropertyId,
    UIA_ImageControlTypeId, UIA_InvokePatternId, UIA_LegacyIAccessiblePatternId,
    UIA_ListItemControlTypeId, UIA_NamePropertyId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, VK_APPS,
};
use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EnumChildWindows, FindWindowExW, GetAncestor, GetCursorPos,
    GetDlgCtrlID, GetForegroundWindow, GetLayeredWindowAttributes, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowRect, IsChild, IsWindow, IsWindowVisible,
    MsgWaitForMultipleObjects, PeekMessageW, PostMessageW, SendMessageTimeoutW, SetCursorPos,
    SetWindowPos, ShowWindow, TranslateMessage, WindowFromPoint, BM_CLICK, GA_ROOT, GA_ROOTOWNER,
    GWL_EXSTYLE, HWND_TOPMOST, LAYERED_WINDOW_ATTRIBUTES_FLAGS, MSG, PM_REMOVE, QS_ALLINPUT,
    SMTO_ABORTIFHUNG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, WA_INACTIVE, WM_ACTIVATE, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT,
};

use crate::render::icons::{CapturedWindowSurface, IconImage};
use crate::shyness::occlusion::is_explorer_exe;
use crate::taskbar::jumplist::{expand_env_vars, read_exe_version_strings};
use crate::tray::pinned::select_main_tray_items_for_overflow_grid;
use crate::win32::dpi::dip_to_px;
use crate::win32::failsafe::{
    apply_overflow_donor_hit_test_rgn_fallback, find_explorer_shell_tray_wnd,
    force_show_tray_xaml_bridge_if_still_hidden, is_taskbar_hidden, is_tray_xaml_bridge_visible,
    nudge_collapsed_shell_tray_for_bridge_wake, prepare_overflow_donor_invisibly,
    restore_and_hide_overflow_donor, restore_overflow_donor_visible_for_native,
    set_shell_tray_hit_testable, sleep_shell_tray_after_overflow_wake, wake_shell_tray_invisibly,
    NativeTaskbarGuard,
};
use crate::win32::monitor::RectPx;
use crate::win32::window_util::{
    display_name_from_path, is_uwp_aumid, is_window_cloaked, normalize_exe_path,
    process_image_path, send_escape_key, send_key_tap, window_class_name, window_process_id,
    window_title,
};
use crate::win32::{to_wide_null, wide_slice_to_string, AURABAR_SYNTHETIC_INPUT_TAG};

const UIA_TIMEOUT_MS: u32 = 400;
const OVERFLOW_ABOVE_BAR_GAP_DIP: f32 = 8.0;
const OVERFLOW_MONITOR_MARGIN_DIP: f32 = 6.0;
const MAX_UIA_DESCENDANTS: i32 = 2048;
const MAX_OVERFLOW_HWNDS_PER_CLASS: usize = 16;
const CLASSIC_BM_CLICK_TIMEOUT_MS: u32 = 250;
const CLASSIC_CHEVRON_CTRL_ID: i32 = 1502;
const MAX_NOTIFY_ICON_SUBKEYS: u32 = 512;
const MAX_ICON_SNAPSHOT_BYTES: usize = 1024 * 1024;
const MK_RBUTTON_FLAG: usize = 0x0002;

const NOTIFY_ICON_SETTINGS_SUBKEY: &str = "Control Panel\\NotifyIconSettings";

const OVERFLOW_WINDOW_CLASSES: &[PCWSTR] = &[
    w!("TopLevelWindowForOverflowXamlIsland"),
    w!("NotifyIconOverflowWindow"),
];

/// Built-in Windows system tray icon GUIDs that duplicate widgets already rendered in AuraBar.
const SYSTEM_DUPLICATE_GUIDS: &[&str] = &[
    "{7820AE72-23E3-4229-82C1-E41CB67D5B9C}", // Clock / Date
    "{7820AE73-23E3-4229-82C1-E41CB67D5B9C}", // Volume
    "{7820AE74-23E3-4229-82C1-E41CB67D5B9C}", // Network
    "{7820AE75-23E3-4229-82C1-E41CB67D5B9C}", // Power / Battery
    "{7820AE76-23E3-4229-82C1-E41CB67D5B9C}", // Action Center / Notifications
    "{7820AE77-23E3-4229-82C1-E41CB67D5B9C}", // Quick Settings / Control Center
];

const SYSTEM_DUPLICATE_BINARIES: &[&str] = &[
    "sndvol.exe",
    "sndvol32.exe",
    "sndvolsso.dll",
    "pnidui.dll",
    "batmeter.dll",
    "stobject.dll",
];

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PendingOverflowAnchor {
    pub hmonitor_raw: isize,
    pub monitor_bounds: RectPx,
    pub dpi: u32,
    pub scale: f32,
    pub anchor_center_x: i32,
    pub anchor_top_y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayScanContext {
    OverflowWindow,
    TrayToolbar,
    ShellTrayRoot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconSource {
    Overflow,
    MainTray,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverflowWindowStatus {
    pub hwnd_raw: isize,
    pub visible: bool,
    pub cloaked: bool,
    pub rect: RectPx,
}

impl OverflowWindowStatus {
    pub fn has_nonzero_rect(&self) -> bool {
        self.rect.width() > 32 && self.rect.height() > 32
    }

    pub fn is_open_and_readable(&self) -> bool {
        self.visible && !self.cloaked && self.has_nonzero_rect()
    }
}

/// Pure guard preventing blind double-toggle `ChevronIconView.Invoke()` calls when the native
/// overflow window is already open and readable or was already invoked in the current flow.
pub fn should_invoke_chevron_to_open(
    status: Option<OverflowWindowStatus>,
    already_invoked: bool,
) -> bool {
    if already_invoked {
        return false;
    }
    !status.is_some_and(|s| s.is_open_and_readable())
}

/// Pure helper computing an icon's center relative to its containing window's top-left corner.
pub fn compute_icon_local_center(win_rect: RectPx, icon_rect: RectPx) -> Option<(i32, i32)> {
    if win_rect.width() <= 0
        || win_rect.height() <= 0
        || icon_rect.width() <= 0
        || icon_rect.height() <= 0
    {
        return None;
    }
    let icon_cx = icon_rect.left + icon_rect.width() / 2;
    let icon_cy = icon_rect.top + icon_rect.height() / 2;
    Some((icon_cx - win_rect.left, icon_cy - win_rect.top))
}

/// Pure helper computing the top-left origin for an invisible overflow donor window so the
/// target icon's local center lands directly beneath `(cursor_x, cursor_y)`.
pub fn compute_donor_window_origin_for_cursor(
    cursor_x: i32,
    cursor_y: i32,
    local_center_x: i32,
    local_center_y: i32,
) -> (i32, i32) {
    (cursor_x - local_center_x, cursor_y - local_center_y)
}

/// Pure helper computing the screen click coordinates inside a stationary donor window (`Shell_TrayWnd`).
pub fn compute_stationary_donor_click_point(
    win_rect: RectPx,
    local_center_x: i32,
    local_center_y: i32,
) -> (i32, i32) {
    (win_rect.left + local_center_x, win_rect.top + local_center_y)
}

/// Vertical clearance (`4 px`) above the right AuraBar segment reserved for external tray menus.
pub const TRAY_MENU_FLOOR_GAP_PX: i32 = 4;

/// Pure helper computing `menu_floor_y = right_segment_rect.top - 4` clamped inside `monitor_rect`.
pub fn compute_tray_menu_floor_y(right_segment_rect: RectPx, monitor_rect: RectPx) -> i32 {
    let raw = right_segment_rect
        .top
        .saturating_sub(TRAY_MENU_FLOOR_GAP_PX);
    if monitor_rect.height() <= 0 {
        return raw;
    }
    raw.clamp(monitor_rect.top.saturating_add(1), monitor_rect.bottom)
}

/// Pure helper computing a raised `top` Y coordinate for an external tray popup window that
/// extends below `menu_floor_y`, clamping to `monitor_rect.top`.
///
/// Returns `None` if `menu_rect` is invalid/empty, already sits at or above `menu_floor_y`,
/// is at least as tall as `monitor_rect`, or would not change position.
pub fn compute_repositioned_popup_top(
    menu_rect: RectPx,
    menu_floor_y: i32,
    monitor_rect: RectPx,
) -> Option<i32> {
    let menu_h = menu_rect.height();
    let mon_h = monitor_rect.height();
    if menu_rect.width() <= 0 || menu_h <= 0 || mon_h <= 0 {
        return None;
    }
    if menu_rect.bottom <= menu_floor_y || menu_h >= mon_h {
        return None;
    }
    let new_top = (menu_floor_y - menu_h).max(monitor_rect.top);
    if new_top == menu_rect.top {
        return None;
    }
    Some(new_top)
}

/// Maps physical screen coordinates `(x, y)` onto `0..=65535` virtual desktop coordinates for
/// `SendInput` with `MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
pub fn screen_to_virtual_desktop_abs(
    x: i32,
    y: i32,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> (i32, i32) {
    let safe_vw = vw.max(1) as i64;
    let safe_vh = vh.max(1) as i64;
    let dx = (((x as i64 - vx as i64) * 65536) / safe_vw + (65536 / (2 * safe_vw)).max(1))
        .clamp(0, 65535) as i32;
    let dy = (((y as i64 - vy as i64) * 65536) / safe_vh + (65536 / (2 * safe_vh)).max(1))
        .clamp(0, 65535) as i32;
    (dx, dy)
}

fn is_generic_tray_aid(aid: &str) -> bool {
    let trimmed = aid.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("SystemTrayIcon")
        || trimmed.eq_ignore_ascii_case("NotifyIcon")
        || trimmed.eq_ignore_ascii_case("NotifyItemIcon")
}

fn is_notify_icon_class(class_name: &str) -> bool {
    let lower = class_name.to_ascii_lowercase();
    lower.contains("notifyicon") || lower.contains("notifyitem")
}

fn is_notify_item_automation_id(automation_id: &str) -> bool {
    let lower = automation_id.trim().to_ascii_lowercase();
    lower == "notifyitemicon"
        || lower.contains("notifyitem")
        || lower.contains("notifyicon")
        || lower.contains("overflowicon")
}

/// Pure merger combining `overflow_items` (preferred) and `main_tray_items` with case-insensitive
/// deduplication on `name` or non-generic `automation_id`, backfilling missing metadata via `merge_meta`.
pub fn merge_and_deduplicate_tray_icons<T, FName, FAid, FMerge>(
    overflow_items: Vec<T>,
    main_tray_items: Vec<T>,
    name_of: FName,
    aid_of: FAid,
    mut merge_meta: FMerge,
) -> Vec<T>
where
    FName: Fn(&T) -> &str,
    FAid: Fn(&T) -> &str,
    FMerge: FnMut(&mut T, T),
{
    let mut out: Vec<T> = Vec::with_capacity(overflow_items.len() + main_tray_items.len());
    for item in overflow_items.into_iter().chain(main_tray_items) {
        let name_lower = name_of(&item).trim().to_lowercase();
        let aid_trimmed = aid_of(&item).trim();
        let aid_specific = !is_generic_tray_aid(aid_trimmed);
        let dup_idx = out.iter().position(|existing| {
            let ex_name = name_of(existing).trim().to_lowercase();
            if !name_lower.is_empty() && !ex_name.is_empty() && ex_name == name_lower {
                return true;
            }
            if aid_specific {
                let ex_aid = aid_of(existing).trim();
                if !is_generic_tray_aid(ex_aid) && ex_aid.eq_ignore_ascii_case(aid_trimmed) {
                    return true;
                }
            }
            false
        });
        if let Some(idx) = dup_idx {
            merge_meta(&mut out[idx], item);
        } else {
            out.push(item);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotCommitDecision {
    UseFresh,
    RetryOverflowScan,
    KeepPreviousOverflowMerged,
}

/// Pure truncation guard preventing an unpopulated XAML overflow scan (0 items) from
/// overwriting a previously complete icon list.
pub fn decide_snapshot_commit(
    fresh_overflow_count: usize,
    _fresh_main_tray_count: usize,
    prev_overflow_count: usize,
    retries_remaining: u8,
    overflow_window_confirmed_empty: bool,
) -> SnapshotCommitDecision {
    if fresh_overflow_count > 0 {
        return SnapshotCommitDecision::UseFresh;
    }
    if retries_remaining > 0 {
        return SnapshotCommitDecision::RetryOverflowScan;
    }
    if prev_overflow_count > 0 && !overflow_window_confirmed_empty {
        return SnapshotCommitDecision::KeepPreviousOverflowMerged;
    }
    SnapshotCommitDecision::UseFresh
}

/// Pure guard deciding whether to run another short non-blocking UIA scan when the XAML
/// overflow flyout appears unpopulated (`0` items) or partially hydrated (fewer items than
/// previously observed, or only `1` item on the first tick before XAML finishes binding).
pub fn should_retry_partial_overflow_hydration(
    fresh_overflow_count: usize,
    prev_overflow_count: usize,
    last_tick_overflow_count: Option<usize>,
    retries_remaining: u8,
) -> bool {
    if retries_remaining == 0 {
        return false;
    }
    if fresh_overflow_count == 0 {
        return true;
    }
    if last_tick_overflow_count == Some(fresh_overflow_count) {
        return false;
    }
    (prev_overflow_count > 0 && fresh_overflow_count < prev_overflow_count)
        || (fresh_overflow_count <= 1 && prev_overflow_count == 0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverflowScanResult {
    pub overflow_count: usize,
    pub prev_overflow_count: usize,
    pub main_tray_count: usize,
    pub total_count: usize,
    pub decision: SnapshotCommitDecision,
}

/// Non-blocking polling interval (`30ms`) while waiting for XAML overflow island hydration
/// (visible non-zero `RECT` + live target `NotifyItemIcon` with non-zero `BoundingRectangle`).
pub const OVERFLOW_RMB_HYDRATE_RETRY_DELAY_MS: u32 = 30;
/// Maximum hydration poll attempts (`6 × 30ms = 180ms`) before falling back on cached geometry.
pub const OVERFLOW_RMB_HYDRATE_MAX_ATTEMPTS: u8 = 6;
/// Non-blocking settle pause (`20ms`) after `SetWindowPos` so XAML `InputSite` updates
/// hit-test geometry before Phase 2a pointer wake.
pub const OVERFLOW_RMB_SETTLE_DELAY_MS: u32 = 20;
/// Non-blocking pause (`15ms`) after Phase 2a pointer micro-move (`PointerEntered` / hover)
/// before Phase 2b `MOUSEEVENTF_RIGHTDOWN`.
pub const OVERFLOW_RMB_POINTER_WAKE_DELAY_MS: u32 = 15;
/// Non-blocking pause (`20ms`) between Phase 2b `MOUSEEVENTF_RIGHTDOWN` and Phase 2c
/// `MOUSEEVENTF_RIGHTUP` so XAML/CEF/Electron/Qt handlers see a real button press duration.
pub const OVERFLOW_RMB_RIGHT_HOLD_DELAY_MS: u32 = 20;
/// Minimum elapsed time (`120ms` after `RIGHTUP`) required before a non-Win32 visible foreign
/// popup/foreground window may trigger early Phase 3 donor cleanup.
pub const OVERFLOW_EARLY_CLEANUP_MIN_POPUP_MS: u64 = 120;
/// Delayed donor cleanup interval (`350ms` after `RIGHTUP`) so slower CEF/Electron/Qt apps
/// (e.g. Lesta Game Center, Antigravity, Opera) finish opening their menu before the donor hides.
pub const OVERFLOW_DONOR_CLEANUP_DELAY_MS: u32 = 350;
/// Failsafe guard timeout (`1200ms` measured strictly from Phase 2c `RIGHTUP`) to auto-reset a
/// stuck `overflow_context_menu_active` flag and release `ShynessStateMachine` lock if no menu opens.
pub const OVERFLOW_MENU_GUARD_TIMEOUT_MS: u32 = 1200;

/// Signal indicating an external context menu appeared after Phase 2c `MOUSEEVENTF_RIGHTUP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalMenuSignal {
    /// Real Win32 `EVENT_SYSTEM_MENUPOPUPSTART` — safe for immediate early donor cleanup.
    Win32MenuPopupStart,
    /// Non-Win32 custom popup/foreground window (Qt/CEF/Electron/360) — may trigger early
    /// donor cleanup ONLY after `OVERFLOW_EARLY_CLEANUP_MIN_POPUP_MS` (`120ms`) since `RIGHTUP`,
    /// and ONLY when it is a real visible foreign app window (not `0x0`, not `explorer.exe`,
    /// not `AuraBar`).
    ForeignPopupWindow {
        hwnd_raw: isize,
        is_visible: bool,
        is_explorer: bool,
        is_aurabar: bool,
    },
}

impl ExternalMenuSignal {
    /// Returns `true` when this signal represents a genuine non-Win32 visible foreign app popup.
    pub fn is_valid_foreign_popup(self) -> bool {
        matches!(
            self,
            Self::ForeignPopupWindow {
                hwnd_raw,
                is_visible: true,
                is_explorer: false,
                is_aurabar: false,
            } if hwnd_raw != 0
        )
    }
}

/// Pure guard deciding whether Phase 3 donor cleanup may run early before the `350ms` timer:
/// 1. `EVENT_SYSTEM_MENUPOPUPSTART` (`Win32MenuPopupStart`) -> ALWAYS allowed immediately.
/// 2. Non-Win32 foreign popup/window -> ONLY allowed after `>= 120ms` since `RIGHTUP` AND when
///    the window is non-null, visible, not `explorer.exe`, and not `AuraBar`.
pub fn should_trigger_early_donor_cleanup(
    signal: ExternalMenuSignal,
    elapsed_since_right_up_ms: u64,
) -> bool {
    match signal {
        ExternalMenuSignal::Win32MenuPopupStart => true,
        ExternalMenuSignal::ForeignPopupWindow { .. } => {
            signal.is_valid_foreign_popup()
                && elapsed_since_right_up_ms >= OVERFLOW_EARLY_CLEANUP_MIN_POPUP_MS
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RmbDonorKind {
    Overflow,
    MainTray,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RmbDispatchPhase {
    #[default]
    Idle,
    /// Phase 1a: chevron invoked, polling `TopLevelWindowForOverflowXamlIsland` visibility and
    /// live UIA target `NotifyItemIcon` hydration every `30ms` (up to 6 attempts = `180ms`).
    HydrateWait {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        attempts_left: u8,
    },
    /// Phase 1b: donor prepared (`LWA_ALPHA = 1`, no `WS_EX_TRANSPARENT`, `HWND_TOPMOST`) and
    /// aligned from live `BoundingRectangle`; waiting `30ms` settle before Phase 2a pointer wake.
    AlignSettle {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        local_center: Option<(i32, i32)>,
        target_point: Option<(i32, i32)>,
    },
    /// Phase 2a completed (`WindowFromPoint` verified + `MOUSEEVENTF_MOVE` micro-nudge sent);
    /// waiting `25ms` before Phase 2b `MOUSEEVENTF_RIGHTDOWN`.
    PointerWake {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
    /// Phase 2b completed (`MOUSEEVENTF_RIGHTDOWN` sent); waiting `25ms` before Phase 2c
    /// `MOUSEEVENTF_RIGHTUP`.
    RightDown {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
        menu_started_early: bool,
    },
    /// Phase 2c completed (`MOUSEEVENTF_RIGHTUP` sent, click-through released); waiting up to
    /// `350ms` before hiding/restoring donor (cancelled early on `Win32MenuPopupStart`, or after
    /// `120ms` on a verified visible non-explorer/non-AuraBar foreign popup).
    CleanupDelay {
        donor_kind: RmbDonorKind,
        restore_cursor: Option<(i32, i32)>,
        right_up_at_ms: u64,
        foreign_menu_observed: bool,
    },
    /// Phase 3b: donor cleanup completed; still waiting up to `1200ms` (from `RIGHTUP`) before
    /// auto-resetting `overflow_context_menu_active`.
    AwaitingMenuGuard {
        right_up_at_ms: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RmbDispatchEvent {
    BeginHydrateWait {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        max_attempts: u8,
    },
    DonorAlignedForSettle {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        local_center: Option<(i32, i32)>,
        target_point: Option<(i32, i32)>,
    },
    PointerWakeCompleted {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
    RightDownCompleted {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
    RightUpCompleted {
        donor_kind: RmbDonorKind,
        restore_cursor: Option<(i32, i32)>,
        now_ms: u64,
    },
    ImmediatePostCompleted {
        now_ms: u64,
    },
    StageTimerFired,
    MenuPopupStarted {
        signal: ExternalMenuSignal,
        now_ms: u64,
    },
    CleanupTimerFired {
        now_ms: u64,
    },
    MenuGuardTimerFired {
        now_ms: u64,
    },
    Abort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RmbDispatchAction {
    ArmStageTimer {
        delay_ms: u32,
    },
    CancelStageTimer,
    PollHydration {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        is_final_attempt: bool,
    },
    ExecutePhase2aPointerWake {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        local_center: Option<(i32, i32)>,
        target_point: Option<(i32, i32)>,
    },
    /// Atomic sub-millisecond Phase 2 for stationary `MainTray` (`Shell_TrayWnd`) donors:
    /// sends `MOVE_ABS(target) -> RIGHTDOWN -> RIGHTUP -> MOVE_ABS(orig)` in a single `SendInput`
    /// batch plus a control `SetCursorPos(orig)` and transitions directly into Phase 3 cleanup.
    ExecutePhase2MainTrayAtomic {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_hwnd_raw: isize,
        local_center: Option<(i32, i32)>,
        target_point: Option<(i32, i32)>,
    },
    ExecutePhase2bRightDown {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
    ExecutePhase2cRightUp {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
    /// Immediately clears temporary `WS_EX_TRANSPARENT` on the overflow grid (and right segment)
    /// once Phases 1–2 finish (`RIGHTUP`, classic post, or `Abort`), leaving `HWND_NOTOPMOST`.
    ReleaseClickThrough,
    /// Releases a held right mouse button if `Abort` arrives between `RIGHTDOWN` and `RIGHTUP`.
    ReleaseStuckRightButton,
    ArmCleanupTimer {
        delay_ms: u32,
    },
    CancelCleanupTimer,
    ArmMenuGuardTimer {
        delay_ms: u32,
    },
    CancelMenuGuardTimer,
    CleanupDonor {
        donor_kind: RmbDonorKind,
        restore_cursor: Option<(i32, i32)>,
        send_inactive: bool,
    },
    ResetStuckContextMenu,
}

/// Pure, non-blocking multi-step state machine governing tray icon RMB forwarding:
/// `HydrateWait (30ms × ≤6)` -> `AlignSettle (30ms)` -> `PointerWake (25ms)` -> `RightDown (25ms)`
/// -> `RightUp` -> `CleanupDelay (350ms, early on MenuPopupStarted)` -> `AwaitingMenuGuard (1200ms from RightUp)`.
#[derive(Debug, Default)]
pub struct RmbDispatchFsm {
    phase: RmbDispatchPhase,
    pending_menu_started_early: bool,
}

impl RmbDispatchFsm {
    pub fn new() -> Self {
        Self {
            phase: RmbDispatchPhase::Idle,
            pending_menu_started_early: false,
        }
    }

    pub fn phase(&self) -> RmbDispatchPhase {
        self.phase
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.phase, RmbDispatchPhase::Idle)
    }

    /// Returns `true` during Phases 1–2 (before `MOUSEEVENTF_RIGHTUP`) while `WS_EX_TRANSPARENT`
    /// click-through is required on AuraBar's visible grid (and right segment for `MainTray`).
    pub fn is_click_through_phase(&self) -> bool {
        matches!(
            self.phase,
            RmbDispatchPhase::HydrateWait { .. }
                | RmbDispatchPhase::AlignSettle { .. }
                | RmbDispatchPhase::PointerWake { .. }
                | RmbDispatchPhase::RightDown { .. }
        )
    }

    pub fn is_preparing_overflow_donor(&self) -> bool {
        matches!(
            self.phase,
            RmbDispatchPhase::HydrateWait { .. }
                | RmbDispatchPhase::AlignSettle {
                    donor_kind: RmbDonorKind::Overflow,
                    ..
                }
        )
    }

    pub fn is_donor_busy(&self) -> bool {
        matches!(
            self.phase,
            RmbDispatchPhase::HydrateWait { .. }
                | RmbDispatchPhase::AlignSettle { .. }
                | RmbDispatchPhase::PointerWake { .. }
                | RmbDispatchPhase::RightDown { .. }
                | RmbDispatchPhase::CleanupDelay { .. }
        )
    }

    pub fn is_awaiting_menu(&self) -> bool {
        matches!(
            self.phase,
            RmbDispatchPhase::CleanupDelay { .. } | RmbDispatchPhase::AwaitingMenuGuard { .. }
        )
    }

    pub fn handle_event(&mut self, event: RmbDispatchEvent) -> Vec<RmbDispatchAction> {
        let mut actions = Vec::new();
        match event {
            RmbDispatchEvent::BeginHydrateWait {
                index,
                cursor_x,
                cursor_y,
                max_attempts,
            } => {
                self.pending_menu_started_early = false;
                self.phase = RmbDispatchPhase::HydrateWait {
                    index,
                    cursor_x,
                    cursor_y,
                    attempts_left: max_attempts.max(1),
                };
                actions.push(RmbDispatchAction::CancelCleanupTimer);
                actions.push(RmbDispatchAction::CancelMenuGuardTimer);
                actions.push(RmbDispatchAction::ArmStageTimer {
                    delay_ms: OVERFLOW_RMB_HYDRATE_RETRY_DELAY_MS,
                });
            }
            RmbDispatchEvent::DonorAlignedForSettle {
                index,
                cursor_x,
                cursor_y,
                donor_kind,
                donor_hwnd_raw,
                local_center,
                target_point,
            } => {
                self.pending_menu_started_early = false;
                self.phase = RmbDispatchPhase::AlignSettle {
                    index,
                    cursor_x,
                    cursor_y,
                    donor_kind,
                    donor_hwnd_raw,
                    local_center,
                    target_point,
                };
                actions.push(RmbDispatchAction::CancelCleanupTimer);
                actions.push(RmbDispatchAction::CancelMenuGuardTimer);
                actions.push(RmbDispatchAction::ArmStageTimer {
                    delay_ms: OVERFLOW_RMB_SETTLE_DELAY_MS,
                });
            }
            RmbDispatchEvent::PointerWakeCompleted {
                index,
                cursor_x,
                cursor_y,
                donor_kind,
                donor_hwnd_raw,
                restore_cursor,
                pre_inject_fg_raw,
            } => {
                self.pending_menu_started_early = false;
                self.phase = RmbDispatchPhase::PointerWake {
                    index,
                    cursor_x,
                    cursor_y,
                    donor_kind,
                    donor_hwnd_raw,
                    restore_cursor,
                    pre_inject_fg_raw,
                };
                actions.push(RmbDispatchAction::ArmStageTimer {
                    delay_ms: OVERFLOW_RMB_POINTER_WAKE_DELAY_MS,
                });
            }
            RmbDispatchEvent::RightDownCompleted {
                index,
                cursor_x,
                cursor_y,
                donor_kind,
                donor_hwnd_raw,
                restore_cursor,
                pre_inject_fg_raw,
            } => {
                self.phase = RmbDispatchPhase::RightDown {
                    index,
                    cursor_x,
                    cursor_y,
                    donor_kind,
                    donor_hwnd_raw,
                    restore_cursor,
                    pre_inject_fg_raw,
                    menu_started_early: false,
                };
                actions.push(RmbDispatchAction::ArmStageTimer {
                    delay_ms: OVERFLOW_RMB_RIGHT_HOLD_DELAY_MS,
                });
            }
            RmbDispatchEvent::StageTimerFired => match self.phase {
                RmbDispatchPhase::HydrateWait {
                    index,
                    cursor_x,
                    cursor_y,
                    attempts_left,
                } => {
                    let is_final = attempts_left <= 1;
                    if is_final {
                        self.phase = RmbDispatchPhase::Idle;
                    } else {
                        self.phase = RmbDispatchPhase::HydrateWait {
                            index,
                            cursor_x,
                            cursor_y,
                            attempts_left: attempts_left.saturating_sub(1),
                        };
                    }
                    actions.push(RmbDispatchAction::CancelStageTimer);
                    actions.push(RmbDispatchAction::PollHydration {
                        index,
                        cursor_x,
                        cursor_y,
                        is_final_attempt: is_final,
                    });
                }
                RmbDispatchPhase::AlignSettle {
                    index,
                    cursor_x,
                    cursor_y,
                    donor_kind,
                    donor_hwnd_raw,
                    local_center,
                    target_point,
                } => {
                    self.phase = RmbDispatchPhase::Idle;
                    actions.push(RmbDispatchAction::CancelStageTimer);
                    match donor_kind {
                        RmbDonorKind::Overflow => {
                            actions.push(RmbDispatchAction::ExecutePhase2aPointerWake {
                                index,
                                cursor_x,
                                cursor_y,
                                donor_kind,
                                donor_hwnd_raw,
                                local_center,
                                target_point,
                            });
                        }
                        RmbDonorKind::MainTray => {
                            actions.push(RmbDispatchAction::ExecutePhase2MainTrayAtomic {
                                index,
                                cursor_x,
                                cursor_y,
                                donor_hwnd_raw,
                                local_center,
                                target_point,
                            });
                        }
                    }
                }
                RmbDispatchPhase::PointerWake {
                    index,
                    cursor_x,
                    cursor_y,
                    donor_kind,
                    donor_hwnd_raw,
                    restore_cursor,
                    pre_inject_fg_raw,
                } => {
                    self.phase = RmbDispatchPhase::Idle;
                    actions.push(RmbDispatchAction::CancelStageTimer);
                    actions.push(RmbDispatchAction::ExecutePhase2bRightDown {
                        index,
                        cursor_x,
                        cursor_y,
                        donor_kind,
                        donor_hwnd_raw,
                        restore_cursor,
                        pre_inject_fg_raw,
                    });
                }
                RmbDispatchPhase::RightDown {
                    index,
                    cursor_x,
                    cursor_y,
                    donor_kind,
                    donor_hwnd_raw,
                    restore_cursor,
                    pre_inject_fg_raw,
                    menu_started_early,
                } => {
                    self.pending_menu_started_early = menu_started_early;
                    self.phase = RmbDispatchPhase::Idle;
                    actions.push(RmbDispatchAction::CancelStageTimer);
                    actions.push(RmbDispatchAction::ExecutePhase2cRightUp {
                        index,
                        cursor_x,
                        cursor_y,
                        donor_kind,
                        donor_hwnd_raw,
                        restore_cursor,
                        pre_inject_fg_raw,
                    });
                }
                _ => {
                    actions.push(RmbDispatchAction::CancelStageTimer);
                }
            },
            RmbDispatchEvent::RightUpCompleted {
                donor_kind,
                restore_cursor,
                now_ms,
            } => {
                let opened_early = std::mem::take(&mut self.pending_menu_started_early);
                actions.push(RmbDispatchAction::CancelStageTimer);
                actions.push(RmbDispatchAction::ReleaseClickThrough);
                if opened_early {
                    self.phase = RmbDispatchPhase::Idle;
                    actions.push(RmbDispatchAction::CancelCleanupTimer);
                    actions.push(RmbDispatchAction::CancelMenuGuardTimer);
                    actions.push(RmbDispatchAction::CleanupDonor {
                        donor_kind,
                        restore_cursor,
                        send_inactive: false,
                    });
                } else {
                    self.phase = RmbDispatchPhase::CleanupDelay {
                        donor_kind,
                        restore_cursor,
                        right_up_at_ms: now_ms,
                        foreign_menu_observed: false,
                    };
                    actions.push(RmbDispatchAction::ArmCleanupTimer {
                        delay_ms: OVERFLOW_DONOR_CLEANUP_DELAY_MS,
                    });
                    actions.push(RmbDispatchAction::ArmMenuGuardTimer {
                        delay_ms: OVERFLOW_MENU_GUARD_TIMEOUT_MS,
                    });
                }
            }
            RmbDispatchEvent::ImmediatePostCompleted { now_ms } => {
                self.pending_menu_started_early = false;
                self.phase = RmbDispatchPhase::AwaitingMenuGuard {
                    right_up_at_ms: now_ms,
                };
                actions.push(RmbDispatchAction::CancelStageTimer);
                actions.push(RmbDispatchAction::CancelCleanupTimer);
                actions.push(RmbDispatchAction::ReleaseClickThrough);
                actions.push(RmbDispatchAction::ArmMenuGuardTimer {
                    delay_ms: OVERFLOW_MENU_GUARD_TIMEOUT_MS,
                });
            }
            RmbDispatchEvent::MenuPopupStarted { signal, now_ms } => match self.phase {
                RmbDispatchPhase::RightDown {
                    ref mut menu_started_early,
                    ..
                } => {
                    // Only a real Win32 MENUPOPUPSTART arriving during RightDown qualifies for
                    // immediate cleanup once RIGHTUP finishes; ignore transient foreground/show noise.
                    if signal == ExternalMenuSignal::Win32MenuPopupStart {
                        *menu_started_early = true;
                    }
                }
                RmbDispatchPhase::CleanupDelay {
                    donor_kind,
                    restore_cursor,
                    right_up_at_ms,
                    ref mut foreign_menu_observed,
                } => {
                    let elapsed = now_ms.saturating_sub(right_up_at_ms);
                    if should_trigger_early_donor_cleanup(signal, elapsed) {
                        self.phase = RmbDispatchPhase::Idle;
                        actions.push(RmbDispatchAction::CancelCleanupTimer);
                        actions.push(RmbDispatchAction::CancelMenuGuardTimer);
                        // Menu already opened: MUST NOT send WA_INACTIVE to the donor.
                        actions.push(RmbDispatchAction::CleanupDonor {
                            donor_kind,
                            restore_cursor,
                            send_inactive: false,
                        });
                    } else if signal.is_valid_foreign_popup() {
                        // Valid custom popup appeared before 120ms: keep waiting for the 350ms
                        // donor timer, but remember the menu opened so we clean up cleanly with
                        // send_inactive = false and disarm the 1200ms guard when it fires.
                        *foreign_menu_observed = true;
                    }
                }
                RmbDispatchPhase::AwaitingMenuGuard { .. } => {
                    if signal == ExternalMenuSignal::Win32MenuPopupStart
                        || signal.is_valid_foreign_popup()
                    {
                        self.phase = RmbDispatchPhase::Idle;
                        actions.push(RmbDispatchAction::CancelMenuGuardTimer);
                    }
                }
                // Ignore spurious events arriving before RIGHTDOWN.
                RmbDispatchPhase::Idle
                | RmbDispatchPhase::HydrateWait { .. }
                | RmbDispatchPhase::AlignSettle { .. }
                | RmbDispatchPhase::PointerWake { .. } => {}
            },
            RmbDispatchEvent::CleanupTimerFired { now_ms } => {
                if let RmbDispatchPhase::CleanupDelay {
                    donor_kind,
                    restore_cursor,
                    right_up_at_ms,
                    foreign_menu_observed,
                } = self.phase
                {
                    let elapsed = now_ms.saturating_sub(right_up_at_ms);
                    if elapsed < OVERFLOW_DONOR_CLEANUP_DELAY_MS as u64 {
                        let remaining = (OVERFLOW_DONOR_CLEANUP_DELAY_MS as u64 - elapsed) as u32;
                        actions.push(RmbDispatchAction::ArmCleanupTimer {
                            delay_ms: remaining.max(1),
                        });
                    } else if foreign_menu_observed {
                        self.phase = RmbDispatchPhase::Idle;
                        actions.push(RmbDispatchAction::CancelCleanupTimer);
                        actions.push(RmbDispatchAction::CancelMenuGuardTimer);
                        actions.push(RmbDispatchAction::CleanupDonor {
                            donor_kind,
                            restore_cursor,
                            send_inactive: false,
                        });
                    } else {
                        self.phase = RmbDispatchPhase::AwaitingMenuGuard { right_up_at_ms };
                        actions.push(RmbDispatchAction::CancelCleanupTimer);
                        actions.push(RmbDispatchAction::CleanupDonor {
                            donor_kind,
                            restore_cursor,
                            send_inactive: true,
                        });
                    }
                } else {
                    actions.push(RmbDispatchAction::CancelCleanupTimer);
                }
            }
            RmbDispatchEvent::MenuGuardTimerFired { now_ms } => match self.phase {
                RmbDispatchPhase::AwaitingMenuGuard { right_up_at_ms } => {
                    let elapsed = now_ms.saturating_sub(right_up_at_ms);
                    if elapsed < OVERFLOW_MENU_GUARD_TIMEOUT_MS as u64 {
                        let remaining = (OVERFLOW_MENU_GUARD_TIMEOUT_MS as u64 - elapsed) as u32;
                        actions.push(RmbDispatchAction::ArmMenuGuardTimer {
                            delay_ms: remaining.max(1),
                        });
                    } else {
                        self.phase = RmbDispatchPhase::Idle;
                        actions.push(RmbDispatchAction::CancelMenuGuardTimer);
                        actions.push(RmbDispatchAction::ResetStuckContextMenu);
                    }
                }
                RmbDispatchPhase::CleanupDelay {
                    donor_kind,
                    restore_cursor,
                    right_up_at_ms,
                    foreign_menu_observed,
                } => {
                    let elapsed = now_ms.saturating_sub(right_up_at_ms);
                    if elapsed < OVERFLOW_MENU_GUARD_TIMEOUT_MS as u64 {
                        let remaining = (OVERFLOW_MENU_GUARD_TIMEOUT_MS as u64 - elapsed) as u32;
                        actions.push(RmbDispatchAction::ArmMenuGuardTimer {
                            delay_ms: remaining.max(1),
                        });
                    } else {
                        self.phase = RmbDispatchPhase::Idle;
                        actions.push(RmbDispatchAction::CancelCleanupTimer);
                        actions.push(RmbDispatchAction::CancelMenuGuardTimer);
                        actions.push(RmbDispatchAction::CleanupDonor {
                            donor_kind,
                            restore_cursor,
                            send_inactive: !foreign_menu_observed,
                        });
                        if !foreign_menu_observed {
                            actions.push(RmbDispatchAction::ResetStuckContextMenu);
                        }
                    }
                }
                _ => {
                    actions.push(RmbDispatchAction::CancelMenuGuardTimer);
                }
            },
            RmbDispatchEvent::Abort => {
                let release_stuck_btn = matches!(self.phase, RmbDispatchPhase::RightDown { .. });
                let pending_cleanup = match self.phase {
                    RmbDispatchPhase::HydrateWait { .. } => Some((RmbDonorKind::Overflow, None)),
                    RmbDispatchPhase::AlignSettle { donor_kind, .. } => Some((donor_kind, None)),
                    RmbDispatchPhase::PointerWake {
                        donor_kind,
                        restore_cursor,
                        ..
                    }
                    | RmbDispatchPhase::RightDown {
                        donor_kind,
                        restore_cursor,
                        ..
                    }
                    | RmbDispatchPhase::CleanupDelay {
                        donor_kind,
                        restore_cursor,
                        ..
                    } => Some((donor_kind, restore_cursor)),
                    RmbDispatchPhase::Idle | RmbDispatchPhase::AwaitingMenuGuard { .. } => None,
                };
                self.pending_menu_started_early = false;
                self.phase = RmbDispatchPhase::Idle;
                actions.push(RmbDispatchAction::CancelStageTimer);
                actions.push(RmbDispatchAction::CancelCleanupTimer);
                actions.push(RmbDispatchAction::CancelMenuGuardTimer);
                if release_stuck_btn {
                    actions.push(RmbDispatchAction::ReleaseStuckRightButton);
                }
                actions.push(RmbDispatchAction::ReleaseClickThrough);
                if let Some((donor_kind, restore_cursor)) = pending_cleanup {
                    actions.push(RmbDispatchAction::CleanupDonor {
                        donor_kind,
                        restore_cursor,
                        send_inactive: true,
                    });
                }
            }
        }
        actions
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightClickDispatchOutcome {
    /// Completed immediately (classic `ToolbarWindow32` `PostMessage`); no donor cleanup needed.
    CompletedNoCleanupNeeded,
    /// Phase 1a: waiting on `TIMER_OVERFLOW_RMB_STAGE` (`30ms`, up to 6 attempts = `180ms`) for
    /// XAML island visibility + live UIA target `NotifyItemIcon` hydration.
    AwaitingHydration,
    /// Phase 1b: donor window (`Overflow` or `MainTray`) is prepared (`LWA_ALPHA = 1`, no
    /// `WS_EX_TRANSPARENT`, `HWND_TOPMOST`) and aligned from live bounds; wait `30ms` settle.
    AlignedAwaitingSettle {
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        local_center: Option<(i32, i32)>,
        target_point: Option<(i32, i32)>,
    },
    /// Phase 2a: `WindowFromPoint` verified and pointer micro-move sent; wait `25ms` before `RIGHTDOWN`.
    PointerWakeSent {
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
    /// Phase 2b: `MOUSEEVENTF_RIGHTDOWN` sent; wait `25ms` before `RIGHTUP`.
    RightDownSent {
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
    /// Phase 2c: `MOUSEEVENTF_RIGHTUP` sent (or fallback `VK_APPS` sent); release click-through
    /// immediately and arm `350ms` cleanup timer + `1200ms` menu guard timer from `RIGHTUP`.
    RightUpCompleted {
        donor_kind: RmbDonorKind,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
    /// Entry missing or failed.
    Failed,
}

/// Live UIA candidate read from an open overflow XAML island during Phase 1 hydration polling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveOverflowIconCandidate {
    pub label: String,
    pub automation_id: String,
    pub is_unnamed: bool,
    pub rect: RectPx,
    pub local_center: Option<(i32, i32)>,
}

/// Pure matcher resolving a target `OverflowIconEntry`'s live `local_center` from hydrated UIA
/// buttons inside `TopLevelWindowForOverflowXamlIsland` / `NotifyIconOverflowWindow`.
///
/// Rejects unhydrated candidates whose `BoundingRectangle` is zero or outside `ov_rect`.
#[allow(clippy::too_many_arguments)]
pub fn match_live_overflow_candidate(
    candidates: &[LiveOverflowIconCandidate],
    ov_rect: RectPx,
    target_name: &str,
    target_aid: &str,
    target_is_unnamed: bool,
    target_source_ordinal: usize,
    target_unnamed_ordinal: Option<usize>,
    cached_local_center: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    let valid_local = |c: &LiveOverflowIconCandidate| -> Option<(i32, i32)> {
        if c.rect.width() <= 0 || c.rect.height() <= 0 {
            return None;
        }
        let (lx, ly) = c.local_center.or_else(|| compute_icon_local_center(ov_rect, c.rect))?;
        if lx > 0 && ly > 0 && lx < ov_rect.width() && ly < ov_rect.height() {
            Some((lx, ly))
        } else {
            None
        }
    };

    if !target_is_unnamed {
        let target_trimmed = target_name.trim();
        if !target_trimmed.is_empty() {
            if let Some(lc) = candidates
                .iter()
                .find(|c| !c.is_unnamed && c.label.trim().eq_ignore_ascii_case(target_trimmed))
                .and_then(valid_local)
            {
                return Some(lc);
            }
        }
        if !is_generic_tray_aid(target_aid) {
            let aid_trimmed = target_aid.trim();
            if let Some(lc) = candidates
                .iter()
                .find(|c| {
                    !is_generic_tray_aid(&c.automation_id)
                        && c.automation_id.trim().eq_ignore_ascii_case(aid_trimmed)
                })
                .and_then(valid_local)
            {
                return Some(lc);
            }
        }
        let target_primary = primary_app_name(target_trimmed);
        if !target_primary.is_empty() {
            if let Some(lc) = candidates
                .iter()
                .find(|c| {
                    !c.is_unnamed
                        && primary_app_name(&c.label).eq_ignore_ascii_case(&target_primary)
                })
                .and_then(valid_local)
            {
                return Some(lc);
            }
        }
        return None;
    }

    // Unnamed target (e.g. Antigravity / AmneziaVPN): match by exact window ordinal first,
    // then unnamed-only ordinal, then nearest unnamed candidate to cached local_center.
    if let Some(cand) = candidates.get(target_source_ordinal) {
        if cand.is_unnamed {
            if let Some(lc) = valid_local(cand) {
                return Some(lc);
            }
        }
    }
    if let Some(u_ord) = target_unnamed_ordinal {
        if let Some(lc) = candidates
            .iter()
            .filter(|c| c.is_unnamed)
            .nth(u_ord)
            .and_then(valid_local)
        {
            return Some(lc);
        }
    }
    if let Some((cx, cy)) = cached_local_center {
        if let Some((_, lc)) = candidates
            .iter()
            .filter(|c| c.is_unnamed)
            .filter_map(|c| {
                let lc = valid_local(c)?;
                let dist = (lc.0 - cx).abs() + (lc.1 - cy).abs();
                Some((dist, lc))
            })
            .min_by_key(|(d, _)| *d)
        {
            return Some(lc);
        }
    }
    candidates.get(target_source_ordinal).and_then(valid_local)
}

#[derive(Debug, Clone)]
pub struct HitTestProbe {
    pub point: (i32, i32),
    pub hwnd_raw: isize,
    pub root_hwnd_raw: isize,
    pub class_name: String,
    pub pid: u32,
    pub matched_donor: bool,
}

/// Probes `WindowFromPoint` at `(x, y)` and verifies whether the hit window is `expected_donor`
/// or a child/descendant (e.g. `DesktopWindowContentBridge` / `InputSite.WindowClass`).
pub fn probe_window_from_point(x: i32, y: i32, expected_donor: HWND) -> HitTestProbe {
    let hit = unsafe { WindowFromPoint(POINT { x, y }) };
    let root = if !hit.is_invalid() {
        unsafe { GetAncestor(hit, GA_ROOT) }
    } else {
        HWND::default()
    };
    let matched_donor = !hit.is_invalid()
        && !expected_donor.is_invalid()
        && (hit == expected_donor
            || root == expected_donor
            || unsafe { IsChild(expected_donor, hit).as_bool() });
    let class_name = if !hit.is_invalid() {
        window_class_name(hit)
    } else {
        String::from("<null>")
    };
    let pid = if !hit.is_invalid() {
        window_process_id(hit)
    } else {
        0
    };
    HitTestProbe {
        point: (x, y),
        hwnd_raw: hit.0 as isize,
        root_hwnd_raw: root.0 as isize,
        class_name,
        pid,
        matched_donor,
    }
}

/// Read-only snapshot of one `HKCU\Control Panel\NotifyIconSettings\*` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyIconRegEntry {
    pub subkey: String,
    pub executable_path: String,
    pub resolved_exe_path: String,
    pub initial_tooltip: String,
    pub icon_guid: Option<String>,
    pub uid: Option<u32>,
    pub is_promoted: Option<bool>,
    pub publisher: Option<String>,
    pub icon_snapshot: Option<Vec<u8>>,
}

/// Minimal snapshot of a running user process for tray icon fallback matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningProcessInfo {
    pub pid: u32,
    pub exe_path: String,
    pub norm_exe_path: String,
    pub exe_stem: String,
    pub file_description: Option<String>,
    pub product_name: Option<String>,
}

#[derive(Clone)]
pub struct OverflowIconEntry {
    pub name: String,
    pub unique_key: String,
    pub is_unnamed: bool,
    pub automation_id: String,
    pub pid: u32,
    pub exe_path: Option<String>,
    pub aumid: Option<String>,
    pub icon_snapshot: Option<Vec<u8>>,
    pub snapshot_cache_key: Option<String>,
    pub captured_icon: Option<Rc<IconImage>>,
    pub source_hwnd: HWND,
    pub source_ctx: TrayScanContext,
    pub source: TrayIconSource,
    pub source_index: usize,
    pub source_ordinal: usize,
    pub unnamed_ordinal: Option<usize>,
    pub rect_left: Option<i32>,
    pub local_center: Option<(i32, i32)>,
    pub screen_center: Option<(i32, i32)>,
    pub source_win_size: (i32, i32),
    element: IUIAutomationElement,
}

impl OverflowIconEntry {
    pub fn icon_source_label(&self) -> &'static str {
        if self.icon_snapshot.as_ref().is_some_and(|b| !b.is_empty()) {
            "snapshot"
        } else if self.exe_path.is_some() {
            "exe"
        } else if self.aumid.is_some() {
            "aumid"
        } else if self.captured_icon.is_some() {
            "printwindow"
        } else {
            "none"
        }
    }
}

/// Pure helper generating a stable, unique key and human-readable placeholder label for a
/// `NotifyItemIcon` whose UIA text properties are all empty (e.g. `Antigravity`, `AmneziaVPN`).
pub fn make_unnamed_tray_icon_identity(
    source: TrayIconSource,
    ordinal: usize,
    local_center: Option<(i32, i32)>,
    screen_center: Option<(i32, i32)>,
) -> (String, String) {
    let display_name = format!("Приложение в трее #{ordinal}");
    let src_tag = match source {
        TrayIconSource::Overflow => "overflow",
        TrayIconSource::MainTray => "main",
    };
    let (x, y) = local_center.or(screen_center).unwrap_or((0, 0));
    let unique_key = format!("unnamed:{src_tag}:{ordinal}@{x},{y}");
    (display_name, unique_key)
}

/// Parses a braced GUID string `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`.
pub fn parse_guid_braced(s: &str) -> Option<GUID> {
    let inner = s.trim().strip_prefix('{')?.strip_suffix('}')?;
    let parts: Vec<&str> = inner.split('-').collect();
    if parts.len() != 5 {
        return None;
    }
    if parts[0].len() != 8
        || parts[1].len() != 4
        || parts[2].len() != 4
        || parts[3].len() != 4
        || parts[4].len() != 12
    {
        return None;
    }
    let d1 = u32::from_str_radix(parts[0], 16).ok()?;
    let d2 = u16::from_str_radix(parts[1], 16).ok()?;
    let d3 = u16::from_str_radix(parts[2], 16).ok()?;
    let mut d4 = [0u8; 8];
    d4[0] = u8::from_str_radix(&parts[3][0..2], 16).ok()?;
    d4[1] = u8::from_str_radix(&parts[3][2..4], 16).ok()?;
    for i in 0..6 {
        d4[2 + i] = u8::from_str_radix(&parts[4][i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(GUID::from_values(d1, d2, d3, d4))
}

/// Substitutes a leading KnownFolder `{GUID}` prefix using the provided resolver.
pub fn expand_known_folder_prefix_with<F: Fn(&str) -> Option<String>>(
    raw: &str,
    resolver: F,
) -> String {
    let trimmed = raw.trim().trim_matches('"');
    if let Some(end_brace) = trimmed.find('}') {
        if trimmed.starts_with('{') && end_brace == 37 {
            let guid_upper = trimmed[..=end_brace].to_ascii_uppercase();
            let rest = &trimmed[end_brace + 1..];
            if rest.is_empty() || rest.starts_with('\\') || rest.starts_with('/') {
                if let Some(folder) = resolver(&guid_upper) {
                    let base = folder.trim_end_matches(['\\', '/']);
                    let tail = rest.replace('/', "\\");
                    return format!("{base}{tail}");
                }
            }
        }
    }
    trimmed.to_string()
}

fn resolve_known_folder_guid(guid_str: &str) -> Option<String> {
    let guid = parse_guid_braced(guid_str)?;
    let raw = unsafe { SHGetKnownFolderPath(&guid, KF_FLAG_DEFAULT, None).ok()? };
    if raw.is_null() {
        return None;
    }
    let converted = unsafe { raw.to_string().ok() };
    unsafe {
        CoTaskMemFree(Some(raw.0.cast::<c_void>()));
    }
    converted
}

/// Expands a `NotifyIconSettings` `ExecutablePath` (leading KnownFolder `{GUID}`, `%VAR%`,
/// slashes, quotes, and relative system binaries like `SecurityHealthSystray.exe`).
pub fn expand_notify_icon_path(raw: &str) -> String {
    let after_guid = expand_known_folder_prefix_with(raw, resolve_known_folder_guid);
    let expanded = expand_env_vars(&after_guid)
        .trim()
        .trim_matches('"')
        .replace('/', "\\");
    if expanded.is_empty() {
        return String::new();
    }
    if !expanded.contains(':') && !expanded.starts_with("\\\\") {
        if let Ok(sys_root) = std::env::var("SystemRoot") {
            let base = sys_root.trim_end_matches(['\\', '/']);
            for cand in [
                format!("{base}\\System32\\{expanded}"),
                format!("{base}\\{expanded}"),
            ] {
                if Path::new(&cand).is_file() {
                    return cand;
                }
            }
        }
    }
    expanded
}

fn reg_query_string(hkey: HKEY, value_name: &str) -> Option<String> {
    let name_w = to_wide_null(value_name);
    let mut val_type = REG_VALUE_TYPE(0);
    let mut byte_len = 0u32;
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS || byte_len == 0 || !matches!(val_type, REG_SZ | REG_EXPAND_SZ) {
        return None;
    }
    let mut buf = vec![0u8; byte_len as usize];
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr()),
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    let usable = (byte_len as usize).min(buf.len()) / 2;
    let wide: Vec<u16> = buf[..usable * 2]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let s = wide_slice_to_string(&wide);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn reg_query_dword(hkey: HKEY, value_name: &str) -> Option<u32> {
    let name_w = to_wide_null(value_name);
    let mut val_type = REG_VALUE_TYPE(0);
    let mut data = 0u32;
    let mut byte_len = size_of::<u32>() as u32;
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut val_type),
            Some((&mut data as *mut u32).cast::<u8>()),
            Some(&mut byte_len),
        )
    };
    if err == ERROR_SUCCESS && val_type == REG_DWORD && byte_len == size_of::<u32>() as u32 {
        Some(data)
    } else {
        None
    }
}

fn reg_query_binary(hkey: HKEY, value_name: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let name_w = to_wide_null(value_name);
    let mut val_type = REG_VALUE_TYPE(0);
    let mut byte_len = 0u32;
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS
        || val_type != REG_BINARY
        || byte_len == 0
        || (byte_len as usize) > max_bytes
    {
        return None;
    }
    let mut buf = vec![0u8; byte_len as usize];
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr()),
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    buf.truncate((byte_len as usize).min(buf.len()));
    if buf.is_empty() { None } else { Some(buf) }
}

/// Strictly read-only enumeration of `HKCU\Control Panel\NotifyIconSettings\*`.
pub fn read_notify_icon_settings_registry() -> Vec<NotifyIconRegEntry> {
    let mut root_raw = HKEY::default();
    let subkey_w = to_wide_null(NOTIFY_ICON_SETTINGS_SUBKEY);
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            None,
            KEY_READ,
            &mut root_raw,
        )
    };
    if err != ERROR_SUCCESS || root_raw.is_invalid() {
        return Vec::new();
    }
    let root = OwnedRegKey(root_raw);
    let mut out = Vec::new();

    for index in 0..MAX_NOTIFY_ICON_SUBKEYS {
        let mut name_buf = [0u16; 256];
        let mut name_len = name_buf.len() as u32;
        let err = unsafe {
            RegEnumKeyExW(
                root.0,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if err == ERROR_NO_MORE_ITEMS {
            break;
        }
        if err != ERROR_SUCCESS {
            continue;
        }
        let subkey = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        let child_w = to_wide_null(&subkey);
        let mut child_raw = HKEY::default();
        if unsafe {
            RegOpenKeyExW(root.0, PCWSTR(child_w.as_ptr()), None, KEY_READ, &mut child_raw)
        } != ERROR_SUCCESS
            || child_raw.is_invalid()
        {
            continue;
        }
        let child = OwnedRegKey(child_raw);
        let executable_path = reg_query_string(child.0, "ExecutablePath").unwrap_or_default();
        let resolved_exe_path = expand_notify_icon_path(&executable_path);
        let initial_tooltip = reg_query_string(child.0, "InitialTooltip").unwrap_or_default();
        let icon_guid = reg_query_string(child.0, "IconGuid").map(|g| g.to_ascii_uppercase());
        let uid = reg_query_dword(child.0, "UID");
        let is_promoted = reg_query_dword(child.0, "IsPromoted").map(|v| v != 0);
        let publisher = reg_query_string(child.0, "Publisher");
        let icon_snapshot = reg_query_binary(child.0, "IconSnapshot", MAX_ICON_SNAPSHOT_BYTES);

        out.push(NotifyIconRegEntry {
            subkey,
            executable_path,
            resolved_exe_path,
            initial_tooltip,
            icon_guid,
            uid,
            is_promoted,
            publisher,
            icon_snapshot,
        });
    }

    out
}

/// Enumerates running user processes via `CreateToolhelp32Snapshot`, caching PE version strings.
pub fn collect_running_process_infos(
    version_cache: &mut HashMap<String, (Option<String>, Option<String>)>,
) -> Vec<RunningProcessInfo> {
    let Ok(snap_raw) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    if snap_raw.is_invalid() {
        return Vec::new();
    }
    let snap = OwnedHandle(snap_raw);

    let mut pe = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snap.0, &mut pe) }.is_err() {
        return Vec::new();
    }

    let mut seen_paths = HashSet::new();
    let mut out = Vec::new();
    loop {
        let pid = pe.th32ProcessID;
        if pid > 4 {
            if let Some(exe_path) = process_image_path(pid) {
                if !is_explorer_exe(Some(&exe_path)) {
                    let norm_exe_path = normalize_exe_path(&exe_path);
                    if !norm_exe_path.is_empty() && seen_paths.insert(norm_exe_path.clone()) {
                        let exe_stem = display_name_from_path(&exe_path).to_lowercase();
                        let (file_description, product_name) = version_cache
                            .entry(norm_exe_path.clone())
                            .or_insert_with(|| read_exe_version_strings(&exe_path))
                            .clone();
                        out.push(RunningProcessInfo {
                            pid,
                            exe_path,
                            norm_exe_path,
                            exe_stem,
                            file_description,
                            product_name,
                        });
                    }
                }
            }
        }
        pe.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if unsafe { Process32NextW(snap.0, &mut pe) }.is_err() {
            break;
        }
    }

    out
}

fn name_matches_chevron(name_lower: &str) -> bool {
    name_lower.contains("hidden icons")
        || name_lower.contains("скрытые значки")
        || name_lower.contains("отображать скрытые")
        || name_lower.contains("скрыть скрытые")
        || name_lower.contains("notification chevron")
        || name_lower.contains("chevron")
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut search_from = 0usize;
    while let Some(rel) = haystack[search_from..].find(needle) {
        let start = search_from + rel;
        let end = start + needle.len();
        let left_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let right_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
        search_from = start + haystack[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn starts_with_word(haystack: &str, prefix: &str) -> bool {
    haystack.strip_prefix(prefix).is_some_and(|rest| {
        rest.chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric())
    })
}

fn is_device_percent_label(name_lower: &str) -> bool {
    if let Some((_left, right)) = name_lower.rsplit_once(':') {
        let r = right.trim();
        if let Some(num_part) = r.strip_suffix('%') {
            let num = num_part.trim();
            return !num.is_empty() && num.chars().all(|c| c.is_ascii_digit());
        }
    }
    false
}

/// Returns `true` when a `NotifyIconSettings` entry corresponds to a built-in system duplicate
/// (Volume, Network, Power/Battery, Clock, Action Center, Quick Settings).
pub fn is_system_duplicate_reg_entry(icon_guid: Option<&str>, exe_path: Option<&str>) -> bool {
    if let Some(guid) = icon_guid {
        let g = guid.trim().to_ascii_uppercase();
        if SYSTEM_DUPLICATE_GUIDS.iter().any(|&sys| sys == g) {
            return true;
        }
    }
    if let Some(exe) = exe_path {
        if let Some(file_name) = Path::new(exe.trim().trim_matches('"'))
            .file_name()
            .and_then(|n| n.to_str())
        {
            let lower = file_name.to_ascii_lowercase();
            if SYSTEM_DUPLICATE_BINARIES.iter().any(|&b| b == lower) {
                return true;
            }
        }
    }
    false
}

/// Pure classifier rejecting built-in Windows system tray controls (clock, volume, network,
/// language, notifications, chevron, show desktop, battery, containers) while keeping 3rd-party
/// apps including `Copilot`, `Windows Security`, `OneDrive`, VPNs, and drivers.
pub fn is_system_tray_builtin_item(class_name: &str, automation_id: &str, name: &str) -> bool {
    if matches!(
        class_name,
        "SystemTray.ChevronIconView"
            | "SystemTray.OmniButton"
            | "SystemTray.AccentButton"
            | "SystemTray.DateTimeIconContent"
            | "SystemTray.LanguageInnerTextBlock"
            | "SystemTray.ShowDesktopButton"
            | "TrayClockWClass"
            | "TrayShowDesktopButtonWClass"
            | "Start"
            | "SIBTrayButton"
            | "MSTaskListWClass"
            | "ReBarWindow32"
            | "Taskbar.TaskListButtonAutomationPeer"
    ) || class_name.contains("TaskListButton")
    {
        return true;
    }

    let aid_trimmed = automation_id.trim();
    if aid_trimmed.eq_ignore_ascii_case("SystemTrayIcon") {
        return true;
    }

    let aid_lower = aid_trimmed.to_ascii_lowercase();
    for sys_guid in SYSTEM_DUPLICATE_GUIDS {
        let g_lower = sys_guid.to_ascii_lowercase();
        if aid_lower.contains(&g_lower)
            || aid_lower.contains(g_lower.trim_matches(|c| c == '{' || c == '}'))
        {
            return true;
        }
    }

    const SYSTEM_AID_SUBSTRINGS: &[&str] = &[
        "controlcenter",
        "notificationcenter",
        "actioncenter",
        "quicksettings",
        "clockbutton",
        "systemtray.clock",
        "trayclock",
        "dateandtime",
        "netcenter",
        "inputindicator",
        "keyboardlayout",
        "touchkeyboard",
        "penworkspace",
        "virtualtouchpad",
        "showdesktop",
        "trayshowdesktop",
        "startbutton",
        "searchbutton",
        "taskviewbutton",
        "widgetsbutton",
        "copilotbutton",
        "notificationchevron",
        "showhidden",
        "sndvol",
    ];
    if SYSTEM_AID_SUBSTRINGS.iter().any(|p| aid_lower.contains(p)) {
        return true;
    }

    const SYSTEM_AID_TOKENS: &[&str] = &[
        "volume",
        "audio",
        "sound",
        "speaker",
        "speakers",
        "network",
        "wifi",
        "ethernet",
        "language",
        "battery",
        "power",
    ];
    if SYSTEM_AID_TOKENS.iter().any(|tok| {
        aid_lower == *tok
            || aid_lower == format!("{tok}button")
            || aid_lower == format!("systemtray.{tok}")
            || aid_lower == format!("systemtray.{tok}button")
            || aid_lower == format!("systemtray.{tok}icon")
    }) {
        return true;
    }

    let name_lower = name.trim().to_lowercase();
    if name_lower.is_empty() {
        return false;
    }

    // Exact localized system button labels.
    if matches!(
        name_lower.as_str(),
        "network"
            | "сеть"
            | "eng"
            | "rus"
            | "en"
            | "ru"
            | "языковая панель"
            | "input indicator"
            | "индикатор ввода"
            | "system clock"
            | "системные часы"
            | "часы"
            | "clock"
            | "show desktop"
            | "свернуть все окна"
            | "показать рабочий стол"
            | "customize..."
            | "настроить..."
            | "system tray overflow"
            | "notification area"
            | "user promoted notification area"
            | "overflow notification area"
            | "system promoted notification area"
            | "область уведомлений"
            | "уведомления"
            | "notifications"
            | "динамики"
            | "наушники"
            | "звук"
            | "громкость"
            | "speakers"
            | "headphones"
            | "volume"
            | "audio"
            | "sound"
            | "wi-fi"
            | "ethernet"
            | "состояние сети"
            | "скрытые значки"
            | "show hidden icons"
            | "notification chevron"
    ) {
        return true;
    }

    // Audio patterns (word-boundary safe so e.g. "Soundpad" passes).
    const AUDIO_WORDS: &[&str] = &[
        "динамики",
        "наушники",
        "громкость",
        "speakers",
        "headphones",
        "volume",
        "без звука",
        "микшер громкости",
        "volume mixer",
    ];
    if AUDIO_WORDS.iter().any(|w| contains_word(&name_lower, w))
        || starts_with_word(&name_lower, "звук")
        || starts_with_word(&name_lower, "audio")
        || name_lower.contains("звук:")
        || name_lower.contains("audio:")
    {
        return true;
    }

    // `<device>: <N>%` audio/battery format (e.g. "Динамики (USB): 18%", "Headset (USB): 64%").
    if is_device_percent_label(&name_lower) {
        const DEVICE_KEYWORDS: &[&str] = &[
            "динамик",
            "наушник",
            "звук",
            "громкост",
            "speaker",
            "headphone",
            "headset",
            "volume",
            "audio",
            "realtek",
            "battery",
            "батаре",
            "заряд",
        ];
        if DEVICE_KEYWORDS.iter().any(|kw| name_lower.contains(kw)) {
            return true;
        }
    }

    // Network patterns (do NOT match VPN names like "AmneziaVPN").
    const NETWORK_PARTS: &[&str] = &[
        "доступ к интернету",
        "нет доступа к интернету",
        "состояние сети",
        "internet access",
        "no internet",
        "network:",
        "сеть:",
        "wi-fi:",
        "wifi:",
        "ethernet:",
    ];
    if NETWORK_PARTS.iter().any(|p| name_lower.contains(p))
        || starts_with_word(&name_lower, "сеть")
        || starts_with_word(&name_lower, "network")
        || starts_with_word(&name_lower, "wi-fi")
        || starts_with_word(&name_lower, "ethernet")
    {
        return true;
    }

    // Other built-in system items.
    const OTHER_SYSTEM_PARTS: &[&str] = &[
        "system clock",
        "системные часы",
        "notification center",
        "центр уведомлений",
        "action center",
        "центр действий",
        "no new notifications",
        "новых уведомлений нет",
        "непрочитанные уведомления",
        "unread notifications",
        "раскладка",
        "keyboard layout",
        "индикатор ввода",
        "input indicator",
        "touch keyboard",
        "сенсорная клавиатура",
        "tray input indicator",
        "show desktop",
        "свернуть все окна",
        "показать рабочий стол",
        "скрытые значки",
        "show hidden icons",
        "notification chevron",
    ];
    if OTHER_SYSTEM_PARTS.iter().any(|p| name_lower.contains(p)) {
        return true;
    }

    let mentions_battery = name_lower.contains("battery")
        || name_lower.contains("батаре")
        || name_lower.contains("заряд");
    let mentions_battery_detail = name_lower.contains('%')
        || name_lower.contains("remaining")
        || name_lower.contains("осталось")
        || name_lower.contains("charged")
        || name_lower.contains("заряж")
        || name_lower.contains("status")
        || name_lower.contains("состояние");
    mentions_battery && mentions_battery_detail
}

/// Returns `true` when `name` matches any non-empty user ignore substring (case-insensitive).
pub fn matches_overflow_ignore(name: &str, ignore_patterns: &[String]) -> bool {
    if ignore_patterns.is_empty() {
        return false;
    }
    let name_lower = name.trim().to_lowercase();
    if name_lower.is_empty() {
        return false;
    }
    ignore_patterns.iter().any(|pat| {
        let p = pat.trim().to_lowercase();
        !p.is_empty() && name_lower.contains(&p)
    })
}

/// Unified overflow item filter combining UIA metadata, localized names, registry GUID/exe
/// duplicates, and user `overflow_ignore` substrings.
pub fn should_filter_overflow_item(
    class_name: &str,
    automation_id: &str,
    name: &str,
    icon_guid: Option<&str>,
    exe_path: Option<&str>,
    ignore_patterns: &[String],
) -> bool {
    is_system_tray_builtin_item(class_name, automation_id, name)
        || is_system_duplicate_reg_entry(icon_guid, exe_path)
        || matches_overflow_ignore(name, ignore_patterns)
}

/// Extracts the primary app name before status suffixes (`" - "`, `" — "`, `" – "`, `": "`)
/// and newlines.
fn primary_app_name(text: &str) -> String {
    let first_line = text.lines().next().unwrap_or(text).trim();
    let mut best_end = first_line.len();
    for sep in [" - ", " — ", " – ", ": "] {
        if let Some(pos) = first_line.find(sep) {
            if pos > 0 && pos < best_end {
                best_end = pos;
            }
        }
    }
    first_line[..best_end].trim().to_string()
}

fn strip_trailing_version(text: &str) -> String {
    let trimmed = text.trim();
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() >= 2 {
        let last = tokens[tokens.len() - 1];
        let body = last.strip_prefix(['v', 'V']).unwrap_or(last);
        if !body.is_empty()
            && body.chars().next().is_some_and(|c| c.is_ascii_digit())
            && body.chars().all(|c| c.is_ascii_digit() || c == '.')
        {
            return tokens[..tokens.len() - 1].join(" ");
        }
    }
    trimmed.to_string()
}

fn compact_alnum(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn exe_file_name_lower(path: &str) -> Option<String> {
    Path::new(path.trim().trim_matches('"'))
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
}

fn exe_stem_lower(path: &str) -> Option<String> {
    Path::new(path.trim().trim_matches('"'))
        .file_stem()
        .and_then(|n| n.to_str())
        .map(str::to_lowercase)
}

fn is_generic_dir_name(name_lower: &str) -> bool {
    matches!(
        name_lower,
        "bin"
            | "app"
            | "apps"
            | "x64"
            | "x86"
            | "64bit"
            | "32bit"
            | "win64"
            | "win32"
            | "system32"
            | "syswow64"
            | "windows"
            | "application"
            | "scripts"
            | "release"
            | "debug"
            | "frontend"
            | "safemon"
            | "assistant"
            | "programs"
            | "common files"
            | "program files"
            | "program files (x86)"
            | "windowsapps"
            | "local"
            | "roaming"
            | "appdata"
            | "users"
            | "desktop"
            | "downloads"
    )
}

fn is_generic_exe_stem(stem_lower: &str) -> bool {
    matches!(
        stem_lower,
        "app"
            | "main"
            | "client"
            | "tray"
            | "host"
            | "helper"
            | "service"
            | "launcher"
            | "updater"
            | "python"
            | "pythonw"
            | "java"
            | "javaw"
            | "node"
            | "electron"
            | "browser_assistant"
            | "explorer"
    )
}

fn collect_meaningful_parent_dirs(path: &str) -> Vec<String> {
    let mut dirs = Vec::new();
    let mut cur = Path::new(path.trim().trim_matches('"')).parent();
    for _ in 0..3 {
        let Some(p) = cur else {
            break;
        };
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            let lower = name.trim().to_lowercase();
            if lower.len() >= 4 && !is_generic_dir_name(&lower) {
                dirs.push(lower);
            }
        }
        cur = p.parent();
    }
    dirs
}

fn extract_windows_apps_aumid_hint(path: &str) -> Option<String> {
    let norm = path.replace('/', "\\");
    let lower = norm.to_ascii_lowercase();
    let marker = "\\windowsapps\\";
    let pos = lower.find(marker)?;
    let rest = &norm[pos + marker.len()..];
    let pkg_full = rest.split('\\').next()?;
    let mut parts = pkg_full.split('_');
    let pkg_name = parts.next()?;
    let publisher_id = pkg_full.rsplit('_').next()?;
    if pkg_name.is_empty()
        || publisher_id.len() != 13
        || !publisher_id.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(format!("{pkg_name}_{publisher_id}!App"))
}

fn well_known_tray_aliases(
    uia_name_lower: &str,
) -> Option<(&'static [&'static str], Option<&'static str>, Option<&'static str>)> {
    if uia_name_lower.contains("безопасность windows")
        || uia_name_lower.contains("windows security")
        || uia_name_lower.contains("windows defender")
    {
        return Some((
            &["securityhealthsystray.exe"],
            Some("{BA82E2DC-F405-47AD-B032-CF0FAA0E3933}"),
            Some("%SystemRoot%\\System32\\SecurityHealthSystray.exe"),
        ));
    }
    if uia_name_lower.contains("настройки nvidia")
        || uia_name_lower.contains("nvidia settings")
        || contains_word(uia_name_lower, "nvidia")
    {
        return Some((&["nvcontainer.exe", "nvdisplay.container.exe"], None, None));
    }
    if uia_name_lower.contains("диспетчер задач") || uia_name_lower.contains("task manager") {
        return Some((
            &["taskmgr.exe"],
            None,
            Some("%SystemRoot%\\System32\\Taskmgr.exe"),
        ));
    }
    if uia_name_lower.contains("безопасное извлечение")
        || uia_name_lower.contains("safely remove hardware")
    {
        return Some((
            &["explorer.exe"],
            Some("{7820AE78-23E3-4229-82C1-E41CB67D5B9C}"),
            None,
        ));
    }
    None
}

fn find_reg_entry_by_aid<'a>(
    automation_id: &str,
    entries: &'a [NotifyIconRegEntry],
) -> Option<&'a NotifyIconRegEntry> {
    let aid_trim = automation_id.trim();
    if aid_trim.is_empty() {
        return None;
    }
    let aid_upper = aid_trim.to_ascii_uppercase();
    entries.iter().find(|entry| {
        if is_system_duplicate_reg_entry(entry.icon_guid.as_deref(), Some(&entry.resolved_exe_path))
        {
            return false;
        }
        if entry.subkey == aid_trim {
            return true;
        }
        if let Some(ref g) = entry.icon_guid {
            let g_upper = g.to_ascii_uppercase();
            if aid_upper.contains(&g_upper)
                || aid_upper.contains(g_upper.trim_matches(|c| c == '{' || c == '}'))
            {
                return true;
            }
        }
        false
    })
}

/// Multi-stage pure matcher pairing a UIA tray element with its best `NotifyIconSettings` entry.
pub fn match_notify_icon_entry<'a, F: Fn(&str) -> bool>(
    uia_name: &str,
    automation_id: &str,
    entries: &'a [NotifyIconRegEntry],
    running: &[RunningProcessInfo],
    exe_exists: F,
) -> Option<&'a NotifyIconRegEntry> {
    let name_trim = uia_name.trim();
    let name_lower = name_trim.to_lowercase();
    let name_first_line = name_trim.lines().next().unwrap_or(name_trim).trim().to_lowercase();
    let primary_raw = primary_app_name(name_trim);
    let primary_no_ver = strip_trailing_version(&primary_raw);
    let primary_lower = primary_no_ver.to_lowercase();
    let primary_compact = compact_alnum(&primary_no_ver);
    let name_compact = compact_alnum(&strip_trailing_version(&name_first_line));
    let aid_trim = automation_id.trim();
    let aid_lower = aid_trim.to_ascii_lowercase();
    let alias = well_known_tray_aliases(&name_lower);

    let running_by_norm: HashMap<&str, &RunningProcessInfo> = running
        .iter()
        .map(|p| (p.norm_exe_path.as_str(), p))
        .collect();

    let mut best: Option<(i32, &'a NotifyIconRegEntry)> = None;

    for entry in entries {
        if is_system_duplicate_reg_entry(entry.icon_guid.as_deref(), Some(&entry.resolved_exe_path))
        {
            continue;
        }

        let is_explorer = is_explorer_exe(Some(&entry.resolved_exe_path))
            || is_explorer_exe(Some(&entry.executable_path));
        let guid_upper = entry.icon_guid.as_deref().map(str::to_ascii_uppercase);
        let aid_matches_guid = guid_upper.as_deref().is_some_and(|g| {
            let aid_u = aid_trim.to_ascii_uppercase();
            !aid_u.is_empty()
                && (aid_u.contains(g) || aid_u.contains(g.trim_matches(|c| c == '{' || c == '}')))
        });
        let aid_matches_subkey = !aid_trim.is_empty() && entry.subkey == aid_trim;

        let alias_matches = alias.is_some_and(|(exes, alias_guid, _)| {
            let guid_hit = alias_guid
                .is_some_and(|ag| guid_upper.as_deref().is_some_and(|g| g.eq_ignore_ascii_case(ag)));
            let exe_hit = exe_file_name_lower(&entry.resolved_exe_path)
                .is_some_and(|f| exes.iter().any(|&a| a == f));
            guid_hit || exe_hit
        });

        let tip_trim = entry.initial_tooltip.trim();
        let tip_lower = tip_trim.to_lowercase();
        let tip_first = tip_trim.lines().next().unwrap_or(tip_trim).trim().to_lowercase();
        let tip_primary = primary_app_name(tip_trim);
        let tip_primary_no_ver = strip_trailing_version(&tip_primary);
        let tip_primary_lower = tip_primary_no_ver.to_lowercase();
        let tip_compact = compact_alnum(&strip_trailing_version(&tip_first));
        let tip_primary_compact = compact_alnum(&tip_primary_no_ver);

        let exact_tip_hit = !tip_lower.is_empty()
            && !name_lower.is_empty()
            && (name_lower == tip_lower || name_first_line == tip_first);

        if is_explorer && !(aid_matches_guid || alias_matches || exact_tip_hit) {
            continue;
        }

        let norm_exe = normalize_exe_path(&entry.resolved_exe_path);
        let run_info = running_by_norm.get(norm_exe.as_str()).copied();
        let stem = exe_stem_lower(&entry.resolved_exe_path).unwrap_or_default();
        let stem_compact = compact_alnum(&stem);
        let parent_dirs = collect_meaningful_parent_dirs(&entry.resolved_exe_path);

        let mut base_score: i32 = 0;

        if aid_matches_guid || aid_matches_subkey {
            base_score = base_score.max(1000);
        }
        if alias_matches {
            base_score = base_score.max(900);
        }
        if exact_tip_hit {
            base_score = base_score.max(850);
        }
        if primary_lower.chars().count() >= 3
            && !tip_primary_lower.is_empty()
            && primary_lower == tip_primary_lower
        {
            base_score = base_score.max(750);
        }
        if primary_lower.chars().count() >= 3 {
            if !stem.is_empty() && primary_lower == stem {
                base_score = base_score.max(700);
            }
            if let Some(ri) = run_info {
                for meta in [ri.file_description.as_deref(), ri.product_name.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    let m_lower = meta.trim().to_lowercase();
                    if !m_lower.is_empty() && primary_lower == m_lower {
                        base_score = base_score.max(700);
                    }
                }
            }
        }
        if primary_compact.len() >= 4 {
            let matches_compact_tip = (!tip_compact.is_empty()
                && (primary_compact == tip_compact || name_compact == tip_compact))
                || (!tip_primary_compact.is_empty() && primary_compact == tip_primary_compact);
            let matches_compact_stem =
                !stem_compact.is_empty() && primary_compact == stem_compact;
            let matches_compact_dir = parent_dirs
                .iter()
                .any(|d| compact_alnum(d) == primary_compact);
            let matches_compact_meta = run_info.is_some_and(|ri| {
                [ri.file_description.as_deref(), ri.product_name.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|m| compact_alnum(m) == primary_compact)
            });
            if matches_compact_tip
                || matches_compact_stem
                || matches_compact_dir
                || matches_compact_meta
            {
                base_score = base_score.max(620);
            }
        }
        if base_score == 0 {
            let tip_prefix_hit = !tip_first.is_empty()
                && tip_first.chars().count() >= 4
                && !name_first_line.is_empty()
                && (name_first_line.starts_with(&tip_first)
                    || tip_first.starts_with(&name_first_line));
            let stem_word_hit = !stem.is_empty()
                && stem.chars().count() >= 4
                && !is_generic_exe_stem(&stem)
                && (contains_word(&name_lower, &stem)
                    || (primary_compact.len() >= 4 && stem_compact.starts_with(&primary_compact))
                    || (stem_compact.len() >= 4 && primary_compact.starts_with(&stem_compact)));
            let dir_hit = primary_compact.len() >= 4
                && parent_dirs.iter().any(|d| {
                    let dc = compact_alnum(d);
                    dc.len() >= 4 && (dc.contains(&primary_compact) || primary_compact.contains(&dc))
                });
            let aid_stem_hit = !aid_lower.is_empty()
                && stem_compact.len() >= 4
                && !is_generic_exe_stem(&stem)
                && aid_lower.contains(&stem);
            if tip_prefix_hit || stem_word_hit || dir_hit || aid_stem_hit {
                base_score = 520;
            }
        }

        if base_score < 520 {
            continue;
        }

        let mut total = base_score;
        if run_info.is_some() {
            total += 40;
        }
        if !entry.resolved_exe_path.is_empty() && exe_exists(&entry.resolved_exe_path) {
            total += 20;
        }
        if entry.icon_snapshot.as_ref().is_some_and(|b| !b.is_empty()) {
            total += 10;
        }
        if !entry.initial_tooltip.is_empty() {
            total += 5;
        }

        if best.is_none_or(|(bs, _)| total > bs) {
            best = Some((total, entry));
        }
    }

    best.map(|(_, entry)| entry)
}

/// Fallback matcher pairing a UIA tray element with a running user process.
pub fn match_running_process<'a>(
    uia_name: &str,
    automation_id: &str,
    running: &'a [RunningProcessInfo],
) -> Option<&'a RunningProcessInfo> {
    let name_trim = uia_name.trim();
    let name_lower = name_trim.to_lowercase();
    let primary_raw = primary_app_name(name_trim);
    let primary_no_ver = strip_trailing_version(&primary_raw);
    let primary_lower = primary_no_ver.to_lowercase();
    let primary_compact = compact_alnum(&primary_no_ver);
    let aid_lower = automation_id.trim().to_ascii_lowercase();
    let alias = well_known_tray_aliases(&name_lower);

    let mut best: Option<(i32, &'a RunningProcessInfo)> = None;
    for proc_info in running {
        let mut score: i32 = 0;

        if alias.is_some_and(|(exes, _, _)| {
            exe_file_name_lower(&proc_info.exe_path)
                .is_some_and(|f| exes.iter().any(|&a| a == f))
        }) {
            score = score.max(900);
        }

        if primary_lower.chars().count() >= 3 {
            if primary_lower == proc_info.exe_stem {
                score = score.max(700);
            }
            for meta in [
                proc_info.file_description.as_deref(),
                proc_info.product_name.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                let ml = meta.trim().to_lowercase();
                if !ml.is_empty() && primary_lower == ml {
                    score = score.max(720);
                }
            }
        }

        let stem_compact = compact_alnum(&proc_info.exe_stem);
        let parent_dirs = collect_meaningful_parent_dirs(&proc_info.exe_path);
        if primary_compact.len() >= 4 {
            if primary_compact == stem_compact
                || parent_dirs
                    .iter()
                    .any(|d| compact_alnum(d) == primary_compact)
            {
                score = score.max(620);
            }
            for meta in [
                proc_info.file_description.as_deref(),
                proc_info.product_name.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                let mc = compact_alnum(meta);
                if mc == primary_compact {
                    score = score.max(640);
                }
            }
        }

        if score == 0 {
            let stem_hit = proc_info.exe_stem.chars().count() >= 4
                && !is_generic_exe_stem(&proc_info.exe_stem)
                && (contains_word(&name_lower, &proc_info.exe_stem)
                    || (primary_compact.len() >= 4 && stem_compact.starts_with(&primary_compact))
                    || (stem_compact.len() >= 4 && primary_compact.starts_with(&stem_compact))
                    || (!aid_lower.is_empty() && aid_lower.contains(&proc_info.exe_stem)));
            let dir_hit = primary_compact.len() >= 4
                && parent_dirs.iter().any(|d| {
                    let dc = compact_alnum(d);
                    dc.len() >= 4 && (dc.contains(&primary_compact) || primary_compact.contains(&dc))
                });
            let meta_hit = primary_compact.len() >= 4
                && [
                    proc_info.file_description.as_deref(),
                    proc_info.product_name.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|m| {
                    let mc = compact_alnum(m);
                    mc.len() >= 4 && (mc.starts_with(&primary_compact) || primary_compact.starts_with(&mc))
                });
            if stem_hit || dir_hit || meta_hit {
                score = 520;
            }
        }

        if score >= 520 && best.is_none_or(|(bs, _)| score > bs) {
            best = Some((score, proc_info));
        }
    }

    best.map(|(_, p)| p)
}

/// Pure prioritized classifier identifying the tray overflow chevron button in UIA trees.
/// Lower priority value means a stronger match (`1` = strongest).
pub fn chevron_uia_match_priority(
    class_name: &str,
    automation_id: &str,
    name: &str,
    is_button: bool,
) -> Option<u8> {
    if class_name == "SystemTray.ChevronIconView" {
        return Some(1);
    }

    let aid_lower = automation_id.to_ascii_lowercase();
    let name_lower = name.trim().to_lowercase();
    if aid_lower.contains("chevron")
        || aid_lower.contains("showhidden")
        || (class_name == "SIBTrayButton"
            && (automation_id == "1502" || name_matches_chevron(&name_lower)))
        || (is_button && automation_id == "SystemTrayIcon" && name_matches_chevron(&name_lower))
    {
        return Some(2);
    }

    if is_button && name_matches_chevron(&name_lower) {
        return Some(3);
    }

    if is_button
        && automation_id == "SystemTrayIcon"
        && !is_notify_icon_class(class_name)
        && !is_system_tray_builtin_item(class_name, "", name)
    {
        return Some(4);
    }

    None
}

/// Pure classifier identifying the Windows 11 / classic tray overflow chevron button in UIA trees.
pub fn is_chevron_uia_candidate(
    class_name: &str,
    automation_id: &str,
    name: &str,
    is_button: bool,
) -> bool {
    chevron_uia_match_priority(class_name, automation_id, name, is_button).is_some()
}

/// Pure classifier scoring classic Win32 `TrayNotifyWnd` child button candidates (`Button` /
/// `SIBTrayButton`). Lower priority value means a stronger match.
pub fn classic_chevron_button_priority(class_name: &str, ctrl_id: i32, text: &str) -> Option<u8> {
    if !matches!(class_name, "Button" | "SIBTrayButton") {
        return None;
    }
    let text_lower = text.trim().to_lowercase();
    if ctrl_id == CLASSIC_CHEVRON_CTRL_ID {
        return Some(1);
    }
    if name_matches_chevron(&text_lower) {
        return Some(2);
    }
    if class_name == "Button" {
        return Some(3);
    }
    None
}

/// Pure classifier identifying classic Win32 `TrayNotifyWnd` chevron button candidates.
pub fn is_classic_chevron_button_candidate(class_name: &str, ctrl_id: i32, text: &str) -> bool {
    classic_chevron_button_priority(class_name, ctrl_id, text).is_some()
}

/// Context-aware classifier identifying third-party tray icon elements inside UIA trees.
///
/// Any `Button` with `AutomationId == "NotifyItemIcon"` is accepted even when `name` is empty
/// (e.g. Electron/Qt apps like `Antigravity` and `AmneziaVPN` on Windows 11 25H2).
pub fn is_notify_icon_uia_candidate_in_context(
    class_name: &str,
    automation_id: &str,
    name: &str,
    is_button: bool,
    ctx: TrayScanContext,
) -> bool {
    let is_explicit_notify_item =
        is_button && automation_id.trim().eq_ignore_ascii_case("NotifyItemIcon");
    if name.trim().is_empty() && !is_explicit_notify_item {
        return false;
    }
    let aid_lower = automation_id.to_ascii_lowercase();
    let name_lower = name.trim().to_lowercase();
    if class_name == "SystemTray.ChevronIconView"
        || aid_lower.contains("chevron")
        || aid_lower.contains("showhidden")
        || name_matches_chevron(&name_lower)
    {
        return false;
    }
    if is_system_tray_builtin_item(class_name, automation_id, name) {
        return false;
    }
    match ctx {
        TrayScanContext::OverflowWindow => {
            is_notify_icon_class(class_name)
                || (is_button && is_notify_item_automation_id(automation_id))
                || is_button
        }
        TrayScanContext::TrayToolbar => is_button,
        TrayScanContext::ShellTrayRoot => {
            is_notify_icon_class(class_name)
                || (is_button && is_notify_item_automation_id(automation_id))
        }
    }
}

/// Pure classifier identifying hidden app tray icon elements inside `Shell_TrayWnd` UIA trees.
pub fn is_notify_icon_uia_candidate(
    class_name: &str,
    automation_id: &str,
    name: &str,
    is_button: bool,
) -> bool {
    is_notify_icon_uia_candidate_in_context(
        class_name,
        automation_id,
        name,
        is_button,
        TrayScanContext::ShellTrayRoot,
    )
}

/// Pure positioning math placing the native overflow flyout centered over the
/// clicked `^` chevron button and clamped inside `monitor_bounds`.
pub fn compute_overflow_reposition_rect(
    overflow_rect: RectPx,
    monitor_bounds: RectPx,
    anchor_center_x: i32,
    anchor_top_y: i32,
    scale: f32,
) -> RectPx {
    let eff_scale = if scale > 0.0 { scale } else { 1.0 };
    let margin = dip_to_px(OVERFLOW_MONITOR_MARGIN_DIP, eff_scale).max(4);
    let gap = dip_to_px(OVERFLOW_ABOVE_BAR_GAP_DIP, eff_scale).max(4);

    let safe_left = monitor_bounds.left + margin;
    let safe_right = (monitor_bounds.right - margin).max(safe_left + 1);
    let safe_top = monitor_bounds.top + margin;
    let safe_bottom = (monitor_bounds.bottom - margin).max(safe_top + 1);

    let w = overflow_rect.width().max(1).min(safe_right - safe_left);
    let h = overflow_rect.height().max(1).min(safe_bottom - safe_top);

    let left = (anchor_center_x - w / 2).clamp(safe_left, (safe_right - w).max(safe_left));
    let bottom = (anchor_top_y - gap).clamp(safe_top + h, safe_bottom);
    let top = (bottom - h).max(safe_top);
    RectPx::new(left, top, left + w, top + h)
}

fn find_all_hwnds_for_class(class_name: PCWSTR) -> Vec<HWND> {
    let mut result = Vec::new();
    let mut prev: Option<HWND> = None;
    for _ in 0..MAX_OVERFLOW_HWNDS_PER_CLASS {
        match unsafe { FindWindowExW(None, prev, class_name, PCWSTR::null()) } {
            Ok(hwnd) if !hwnd.is_invalid() => {
                result.push(hwnd);
                prev = Some(hwnd);
            }
            _ => break,
        }
    }
    result
}

fn find_all_overflow_hwnds() -> Vec<HWND> {
    let mut out = Vec::new();
    for &cls in OVERFLOW_WINDOW_CLASSES {
        out.extend(find_all_hwnds_for_class(cls));
    }
    out
}

fn is_overflow_hwnd_visible_sized(hwnd: HWND) -> bool {
    if hwnd.is_invalid() || !unsafe { IsWindowVisible(hwnd).as_bool() } || is_window_cloaked(hwnd) {
        return false;
    }
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect).is_err() } {
        return false;
    }
    let r = RectPx::from(rect);
    r.width() > 32 && r.height() > 32
}

/// Finds the currently visible, uncloaked native overflow flyout window across both Windows 11
/// XAML (`TopLevelWindowForOverflowXamlIsland`) and classic/StartAllBack (`NotifyIconOverflowWindow`).
pub fn find_visible_native_overflow_hwnd() -> Option<HWND> {
    find_all_overflow_hwnds()
        .into_iter()
        .find(|&hwnd| is_overflow_hwnd_visible_sized(hwnd))
}

/// Finds a native overflow window, preferring any currently visible instance.
pub fn find_native_overflow_hwnd() -> Option<HWND> {
    find_visible_native_overflow_hwnd().or_else(|| find_all_overflow_hwnds().into_iter().next())
}

/// Returns `true` when any native overflow flyout window is visibly shown and non-trivial in size.
pub fn is_native_overflow_visible() -> bool {
    find_visible_native_overflow_hwnd().is_some()
}

fn read_window_status(hwnd: HWND) -> OverflowWindowStatus {
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    let cloaked = is_window_cloaked(hwnd);
    let mut rect = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
    OverflowWindowStatus {
        hwnd_raw: hwnd.0 as isize,
        visible,
        cloaked,
        rect: RectPx::from(rect),
    }
}

/// Probes the actual state (`IsWindowVisible`, `DWMWA_CLOAKED`, `GetWindowRect`) of
/// `TopLevelWindowForOverflowXamlIsland` / `NotifyIconOverflowWindow`, preferring any open
/// and readable instance.
pub fn probe_overflow_window_status() -> Option<OverflowWindowStatus> {
    let hwnds = find_all_overflow_hwnds();
    let mut first_status: Option<OverflowWindowStatus> = None;
    for hwnd in hwnds {
        let status = read_window_status(hwnd);
        if status.is_open_and_readable() {
            return Some(status);
        }
        if first_status.is_none() {
            first_status = Some(status);
        }
    }
    first_status
}

/// Logs `Shell_TrayWnd` and overflow donor window visibility/cloaked/rect/ex_style states.
pub fn log_tray_donor_states(phase: &str) {
    let tray_opt = find_explorer_shell_tray_wnd();
    if let Some(tray) = tray_opt {
        let st = read_window_status(tray);
        let ex = unsafe { GetWindowLongPtrW(tray, GWL_EXSTYLE) } as u32;
        debug!(
            phase,
            hwnd = format_args!("0x{:X}", st.hwnd_raw),
            visible = st.visible,
            cloaked = st.cloaked,
            rect = ?st.rect,
            ex_style = format_args!("0x{ex:X}"),
            "Donor state: Shell_TrayWnd"
        );
    } else {
        debug!(phase, "Donor state: Shell_TrayWnd NOT FOUND");
    }

    let donors = find_all_overflow_hwnds();
    if donors.is_empty() {
        debug!(phase, "Donor state: overflow window NOT FOUND");
    } else {
        for hwnd in donors {
            let st = read_window_status(hwnd);
            let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
            let cls = window_class_name(hwnd);
            debug!(
                phase,
                class = %cls,
                hwnd = format_args!("0x{:X}", st.hwnd_raw),
                visible = st.visible,
                cloaked = st.cloaked,
                rect = ?st.rect,
                ex_style = format_args!("0x{ex:X}"),
                "Donor state: overflow window"
            );
        }
    }
}

/// Applies invisible (`LWA_ALPHA = 0`) layered style to all existing overflow donor windows.
pub fn prepare_all_overflow_donors_invisibly(hit_testable: bool) {
    for hwnd in find_all_overflow_hwnds() {
        let _ = prepare_overflow_donor_invisibly(hwnd, hit_testable);
    }
}

/// Restores original `GWL_EXSTYLE` / opacity on all overflow donor windows WITHOUT hiding them,
/// so Windows 11 displays the native overflow flyout normally in `overflow_mode = "native"`.
pub fn restore_all_overflow_donors_visible_for_native() {
    for hwnd in find_all_overflow_hwnds() {
        restore_overflow_donor_visible_for_native(hwnd);
    }
}

/// Hides any visible native `explorer.exe` tooltip windows (`tooltips_class32`) that may have
/// appeared while hovering or clicking a hidden tray donor window.
pub fn dismiss_explorer_tooltips() {
    let explorer_pid = find_explorer_shell_tray_wnd()
        .map(window_process_id)
        .unwrap_or(0);
    if explorer_pid == 0 {
        return;
    }
    let mut hidden_count = 0usize;
    let mut prev: Option<HWND> = None;
    for _ in 0..32 {
        let Ok(tip) = (unsafe {
            FindWindowExW(None, prev, w!("tooltips_class32"), PCWSTR::null())
        }) else {
            break;
        };
        if tip.is_invalid() {
            break;
        }
        prev = Some(tip);
        if window_process_id(tip) == explorer_pid && unsafe { IsWindowVisible(tip).as_bool() } {
            unsafe {
                let _ = ShowWindow(tip, SW_HIDE);
            }
            hidden_count += 1;
        }
    }
    if hidden_count > 0 {
        debug!(hidden_count, "Dismissed lingering Explorer tray tooltips");
    }
}

/// Phase 3 RMB donor cleanup: restores original `RECT` / `GWL_EXSTYLE` / custom region and hides
/// overflow donor window(s) via `SW_HIDE`, clears any lingering Explorer tooltips, and only posts
/// `WM_ACTIVATE(WA_INACTIVE)` when `send_inactive == true` (NEVER when an external menu already
/// opened, and NEVER sends `Escape`).
pub fn cleanup_overflow_donors_after_rmb(send_inactive: bool) {
    let donors = find_all_overflow_hwnds();
    if donors.is_empty() {
        restore_and_hide_overflow_donor(None, send_inactive);
    } else {
        for hwnd in donors {
            restore_and_hide_overflow_donor(Some(hwnd), send_inactive);
        }
    }
    dismiss_explorer_tooltips();
}

/// Dismisses (via `Escape` if foreground, plus `WM_ACTIVATE(WA_INACTIVE)`), hides with `SW_HIDE`,
/// and restores original `RECT` and `GWL_EXSTYLE` for all existing overflow donor windows so
/// `TopLevelWindowForOverflowXamlIsland` never remains visible on screen after snapshot capture.
pub fn dismiss_and_hide_all_overflow_donors() {
    let donors = find_all_overflow_hwnds();
    if donors.is_empty() {
        restore_and_hide_overflow_donor(None, true);
        dismiss_explorer_tooltips();
        return;
    }
    let fg = unsafe { GetForegroundWindow() };
    let fg_root = if !fg.is_invalid() {
        unsafe { GetAncestor(fg, GA_ROOTOWNER) }
    } else {
        HWND::default()
    };
    let fg_is_donor = !fg.is_invalid() && donors.iter().any(|&h| h == fg || h == fg_root);
    if fg_is_donor {
        // Tell Explorer's XAML Flyout to reset IsOpen=false while the donor is still invisible.
        send_escape_key();
    }
    for hwnd in donors {
        restore_and_hide_overflow_donor(Some(hwnd), true);
    }
    dismiss_explorer_tooltips();
}

/// Dismisses the currently visible native overflow window without sending stray `Escape` keys
/// to unrelated foreground applications.
pub fn dismiss_native_overflow() -> bool {
    let Some(ov_hwnd) = find_visible_native_overflow_hwnd() else {
        return false;
    };
    let fg = unsafe { GetForegroundWindow() };
    let fg_root = if !fg.is_invalid() {
        unsafe { GetAncestor(fg, GA_ROOTOWNER) }
    } else {
        HWND::default()
    };
    if fg == ov_hwnd || fg_root == ov_hwnd {
        send_escape_key();
        debug!(
            hwnd = format_args!("0x{:X}", ov_hwnd.0 as isize),
            class = %window_class_name(ov_hwnd),
            "Dismissed foreground native overflow via Escape"
        );
    } else {
        unsafe {
            let _ = PostMessageW(
                Some(ov_hwnd),
                WM_ACTIVATE,
                WPARAM(WA_INACTIVE as usize),
                LPARAM(0),
            );
        }
        debug!(
            hwnd = format_args!("0x{:X}", ov_hwnd.0 as isize),
            class = %window_class_name(ov_hwnd),
            "Dismissed background native overflow via WM_ACTIVATE(WA_INACTIVE)"
        );
    }
    true
}

unsafe extern "system" fn collect_child_hwnds_proc(child: HWND, lparam: LPARAM) -> BOOL {
    let out = &mut *(lparam.0 as *mut Vec<HWND>);
    if !child.is_invalid() {
        out.push(child);
    }
    BOOL(1)
}

fn enumerate_child_hwnds(parent: HWND) -> Vec<HWND> {
    let mut children = Vec::new();
    let ptr = (&mut children as *mut Vec<HWND>) as isize;
    unsafe {
        let _ = EnumChildWindows(Some(parent), Some(collect_child_hwnds_proc), LPARAM(ptr));
    }
    children
}

fn find_toolbar_children(parent: HWND) -> Vec<HWND> {
    enumerate_child_hwnds(parent)
        .into_iter()
        .filter(|&h| window_class_name(h) == "ToolbarWindow32")
        .collect()
}

fn find_best_classic_chevron_button(tray_hwnd: HWND) -> Option<(u8, HWND, String, i32, String)> {
    let notify = unsafe { FindWindowExW(Some(tray_hwnd), None, w!("TrayNotifyWnd"), PCWSTR::null()) }
        .ok()
        .filter(|h| !h.is_invalid())?;

    let mut best: Option<(u8, HWND, String, i32, String)> = None;
    for child in enumerate_child_hwnds(notify) {
        let cls = window_class_name(child);
        let ctrl_id = unsafe { GetDlgCtrlID(child) };
        let text = window_title(child);
        if let Some(prio) = classic_chevron_button_priority(&cls, ctrl_id, &text) {
            if best.as_ref().is_none_or(|(bp, ..)| prio < *bp) {
                best = Some((prio, child, cls, ctrl_id, text));
            }
        }
    }
    best
}

fn read_uia_element_label(el: &IUIAutomationElement) -> String {
    if let Ok(b) = unsafe { el.CurrentName() } {
        let s = b.to_string();
        if !s.trim().is_empty() {
            return s.trim().to_string();
        }
    }
    if let Ok(b) = unsafe { el.CurrentHelpText() } {
        let s = b.to_string();
        if !s.trim().is_empty() {
            return s.trim().to_string();
        }
    }
    if let Ok(el6) = el.cast::<IUIAutomationElement6>() {
        if let Ok(b) = unsafe { el6.CurrentFullDescription() } {
            let s = b.to_string();
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    if let Ok(legacy) = unsafe {
        el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
            UIA_LegacyIAccessiblePatternId,
        )
    } {
        if let Ok(b) = unsafe { legacy.CurrentName() } {
            let s = b.to_string();
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
        if let Ok(b) = unsafe { legacy.CurrentDescription() } {
            let s = b.to_string();
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
        if let Ok(b) = unsafe { legacy.CurrentHelp() } {
            let s = b.to_string();
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    String::new()
}

fn has_invoke_pattern(el: &IUIAutomationElement) -> bool {
    unsafe { el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }.is_ok()
}

fn invoke_uia_element_with_method(el: &IUIAutomationElement) -> Option<&'static str> {
    if let Ok(invoke) =
        unsafe { el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }
    {
        if unsafe { invoke.Invoke().is_ok() } {
            return Some("Invoke");
        }
    }
    if let Ok(legacy) = unsafe {
        el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
            UIA_LegacyIAccessiblePatternId,
        )
    } {
        if unsafe { legacy.DoDefaultAction().is_ok() } {
            return Some("DoDefaultAction");
        }
    }
    None
}

fn invoke_uia_element(el: &IUIAutomationElement) -> bool {
    invoke_uia_element_with_method(el).is_some()
}

fn send_synthetic_input_batch(inputs: &[INPUT]) {
    unsafe {
        let _ = SendInput(inputs, size_of::<INPUT>() as i32);
    }
}

fn make_mouse_input(dx: i32, dy: i32, flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                dwFlags: flags,
                dwExtraInfo: AURABAR_SYNTHETIC_INPUT_TAG,
                ..Default::default()
            },
        },
    }
}

/// Step 2a (Overflow): micro-nudge the pointer `+1px` / `-1px` in place so XAML `InputSite`
/// fires `PointerEntered` / hover on the aligned `NotifyItemIcon` without displacing the cursor.
fn send_synthetic_pointer_wake_in_place() {
    let inputs = [
        make_mouse_input(1, 0, MOUSEEVENTF_MOVE),
        make_mouse_input(-1, 0, MOUSEEVENTF_MOVE),
    ];
    send_synthetic_input_batch(&inputs);
}

/// Builds the 4-element atomic `SendInput` batch for a stationary `MainTray` (`Shell_TrayWnd`)
/// right-click: `MOVE_ABS(target) -> RIGHTDOWN -> RIGHTUP -> MOVE_ABS(orig)`, all tagged with
/// `AURABAR_SYNTHETIC_INPUT_TAG` and mapped across the full virtual desktop (`MOUSEEVENTF_VIRTUALDESK`).
pub fn build_atomic_main_tray_rmb_inputs(
    target: (i32, i32),
    orig: (i32, i32),
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> [INPUT; 4] {
    let abs_move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    let (tx, ty) = screen_to_virtual_desktop_abs(target.0, target.1, vx, vy, vw, vh);
    let (ox, oy) = screen_to_virtual_desktop_abs(orig.0, orig.1, vx, vy, vw, vh);
    [
        make_mouse_input(tx, ty, abs_move_flags),
        make_mouse_input(0, 0, MOUSEEVENTF_RIGHTDOWN),
        make_mouse_input(0, 0, MOUSEEVENTF_RIGHTUP),
        make_mouse_input(ox, oy, abs_move_flags),
    ]
}

/// Executes a single atomic sub-millisecond `MainTray` RMB sequence (`MOVE_ABS(target)`,
/// `RIGHTDOWN`, `RIGHTUP`, `MOVE_ABS(orig)`) followed immediately by a control `SetCursorPos(orig)`
/// so the cursor never visibly jumps onto `Shell_TrayWnd` or adjacent right-segment buttons.
fn send_atomic_main_tray_rmb(target: (i32, i32), orig: (i32, i32)) {
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let inputs = build_atomic_main_tray_rmb_inputs(target, orig, vx, vy, vw, vh);
    send_synthetic_input_batch(&inputs);
    unsafe {
        let _ = SetCursorPos(orig.0, orig.1);
    }
}

/// Step 2b: sends only `MOUSEEVENTF_RIGHTDOWN` tagged with `AURABAR_SYNTHETIC_INPUT_TAG`.
fn send_synthetic_right_down() {
    let inputs = [make_mouse_input(0, 0, MOUSEEVENTF_RIGHTDOWN)];
    send_synthetic_input_batch(&inputs);
}

/// Step 2c (and abort failsafe): sends only `MOUSEEVENTF_RIGHTUP` tagged with `AURABAR_SYNTHETIC_INPUT_TAG`.
pub fn send_synthetic_right_up() {
    let inputs = [make_mouse_input(0, 0, MOUSEEVENTF_RIGHTUP)];
    send_synthetic_input_batch(&inputs);
}

fn send_synthetic_left_click() {
    let inputs = [
        make_mouse_input(0, 0, MOUSEEVENTF_LEFTDOWN),
        make_mouse_input(0, 0, MOUSEEVENTF_LEFTUP),
    ];
    send_synthetic_input_batch(&inputs);
}

struct OwnedVariant(VARIANT);

impl OwnedVariant {
    fn from_str(s: &str) -> Self {
        Self(VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_BSTR,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0 {
                        bstrVal: ManuallyDrop::new(BSTR::from(s)),
                    },
                }),
            },
        })
    }

    fn from_i32(v: i32) -> Self {
        Self(VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_I4,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0 { lVal: v },
                }),
            },
        })
    }
}

impl Drop for OwnedVariant {
    fn drop(&mut self) {
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

fn build_tray_icon_condition(
    uia: &IUIAutomation,
    ctx: TrayScanContext,
) -> Option<IUIAutomationCondition> {
    let notify_var = OwnedVariant::from_str("SystemTray.NotifyIconView");
    let cond_notify =
        unsafe { uia.CreatePropertyCondition(UIA_ClassNamePropertyId, &notify_var.0) }.ok()?;
    let btn_var = OwnedVariant::from_i32(UIA_ButtonControlTypeId.0);
    let cond_btn =
        unsafe { uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &btn_var.0) }.ok()?;
    let mut combined = unsafe { uia.CreateOrCondition(&cond_notify, &cond_btn) }.ok()?;

    let item_aid_var = OwnedVariant::from_str("NotifyItemIcon");
    if let Ok(cond_item_aid) =
        unsafe { uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &item_aid_var.0) }
    {
        if let Ok(or_aid) = unsafe { uia.CreateOrCondition(&combined, &cond_item_aid) } {
            combined = or_aid;
        }
    }

    if ctx == TrayScanContext::OverflowWindow {
        let li_var = OwnedVariant::from_i32(UIA_ListItemControlTypeId.0);
        if let Ok(cond_li) =
            unsafe { uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &li_var.0) }
        {
            if let Ok(or3) = unsafe { uia.CreateOrCondition(&combined, &cond_li) } {
                return Some(or3);
            }
        }
    }
    Some(combined)
}

fn find_chevron_fast(
    uia: &IUIAutomation,
    tray_hwnd: HWND,
) -> Option<IUIAutomationElement> {
    let root = unsafe { uia.ElementFromHandle(tray_hwnd) }.ok()?;
    let cls_var = OwnedVariant::from_str("SystemTray.ChevronIconView");
    if let Ok(cond) = unsafe { uia.CreatePropertyCondition(UIA_ClassNamePropertyId, &cls_var.0) } {
        if let Ok(el) = unsafe { root.FindFirst(TreeScope_Descendants, &cond) } {
            return Some(el);
        }
    }

    // Win11 25H2 fast path: chevron is `AutomationId == "SystemTrayIcon"` with a chevron label/class
    // (accept regardless of `IsOffscreen` since `ABS_AUTOHIDE` parks Shell_TrayWnd at the edge).
    let aid_var = OwnedVariant::from_str("SystemTrayIcon");
    if let Ok(cond) = unsafe { uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &aid_var.0) }
    {
        if let Ok(all) = unsafe { root.FindAll(TreeScope_Descendants, &cond) } {
            let len = unsafe { all.Length() }.unwrap_or(0).min(64);
            let mut best: Option<(u8, IUIAutomationElement)> = None;
            for idx in 0..len {
                let Ok(el) = (unsafe { all.GetElement(idx) }) else {
                    continue;
                };
                let cls = unsafe { el.CurrentClassName() }
                    .map(|b| b.to_string())
                    .unwrap_or_default();
                let name = read_uia_element_label(&el);
                let is_button = unsafe { el.CurrentControlType() }
                    .is_ok_and(|ct| ct == UIA_ButtonControlTypeId);
                if let Some(prio) =
                    chevron_uia_match_priority(&cls, "SystemTrayIcon", &name, is_button)
                {
                    if prio <= 3 && best.as_ref().is_none_or(|(bp, _)| prio < *bp) {
                        best = Some((prio, el));
                        if prio == 1 {
                            break;
                        }
                    }
                }
            }
            if let Some((_, el)) = best {
                return Some(el);
            }
        }
    }
    None
}

fn find_child_image_rect(
    uia: &IUIAutomation,
    el: &IUIAutomationElement,
) -> Option<RectPx> {
    let img_var = OwnedVariant::from_i32(UIA_ImageControlTypeId.0);
    let cond = unsafe { uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &img_var.0) }.ok()?;
    let img_el = unsafe { el.FindFirst(TreeScope_Descendants, &cond) }.ok()?;
    let br = unsafe { img_el.CurrentBoundingRectangle() }.ok()?;
    let r = RectPx::from(br);
    if r.width() > 0 && r.height() > 0 {
        Some(r)
    } else {
        None
    }
}

fn find_target_icon_in_hwnd(
    uia: &IUIAutomation,
    hwnd: HWND,
    name: &str,
    automation_id: &str,
) -> Option<IUIAutomationElement> {
    let root = unsafe { uia.ElementFromHandle(hwnd) }.ok()?;
    if !name.trim().is_empty() {
        let name_var = OwnedVariant::from_str(name);
        if let Ok(cond) = unsafe { uia.CreatePropertyCondition(UIA_NamePropertyId, &name_var.0) } {
            if let Ok(found) = unsafe { root.FindFirst(TreeScope_Descendants, &cond) } {
                return Some(found);
            }
        }
    }
    if !is_generic_tray_aid(automation_id) {
        let aid_var = OwnedVariant::from_str(automation_id);
        if let Ok(cond) =
            unsafe { uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &aid_var.0) }
        {
            if let Ok(found) = unsafe { root.FindFirst(TreeScope_Descendants, &cond) } {
                return Some(found);
            }
        }
    }
    None
}

fn create_uia_client() -> Option<IUIAutomation> {
    let created = unsafe {
        CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).or_else(
            |_| CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER),
        )
    };
    match created {
        Ok(uia) => {
            if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
                let _ = unsafe { uia2.SetConnectionTimeout(UIA_TIMEOUT_MS) };
                let _ = unsafe { uia2.SetTransactionTimeout(UIA_TIMEOUT_MS) };
            }
            Some(uia)
        }
        Err(err) => {
            debug!(error = %err, "Failed to initialize IUIAutomation for overflow bridge");
            None
        }
    }
}

fn control_type_label(ct_id: i32) -> &'static str {
    match ct_id {
        50000 => "Button",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50019 => "SplitButton",
        50020 => "Text",
        50021 => "ToolBar",
        50025 => "Custom",
        50026 => "Group",
        50031 => "TabItem",
        50032 => "Window",
        50033 => "Pane",
        _ => "Other",
    }
}

fn format_ex_style_flags(ex: u32) -> String {
    let mut flags = Vec::new();
    if (ex & WS_EX_LAYERED.0) != 0 {
        flags.push("LAYERED");
    }
    if (ex & WS_EX_TRANSPARENT.0) != 0 {
        flags.push("TRANSPARENT");
    }
    if (ex & WS_EX_TOPMOST.0) != 0 {
        flags.push("TOPMOST");
    }
    if (ex & WS_EX_TOOLWINDOW.0) != 0 {
        flags.push("TOOLWINDOW");
    }
    if flags.is_empty() {
        "none".to_string()
    } else {
        flags.join("|")
    }
}

fn dump_window_header(out: &mut String, label: &str, hwnd: HWND) {
    let vis = unsafe { IsWindowVisible(hwnd).as_bool() };
    let cloaked = is_window_cloaked(hwnd);
    let mut rect = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    let _ = writeln!(
        out,
        "{label}: hwnd=0x{:X} visible={vis} cloaked={cloaked} rect=({},{},{},{}) [{}x{}] ex_style=0x{ex:X} ({})",
        hwnd.0 as isize,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        rect.right - rect.left,
        rect.bottom - rect.top,
        format_ex_style_flags(ex),
    );
    if (ex & WS_EX_LAYERED.0) != 0 {
        let mut ck = COLORREF(0);
        let mut alpha = 255u8;
        let mut lwa = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        match unsafe {
            GetLayeredWindowAttributes(hwnd, Some(&mut ck), Some(&mut alpha), Some(&mut lwa))
        } {
            Ok(()) => {
                let _ = writeln!(
                    out,
                    "  layered: alpha={alpha} flags=0x{:X} color_key=0x{:X}",
                    lwa.0, ck.0
                );
            }
            Err(err) => {
                let _ = writeln!(out, "  layered: GetLayeredWindowAttributes failed ({err})");
            }
        }
    }
    let children = enumerate_child_hwnds(hwnd);
    let _ = writeln!(out, "  children ({}):", children.len());
    for ch in children {
        let cls = window_class_name(ch);
        let ctrl_id = unsafe { GetDlgCtrlID(ch) };
        let cvis = unsafe { IsWindowVisible(ch).as_bool() };
        let mut cr = RECT::default();
        let _ = unsafe { GetWindowRect(ch, &mut cr) };
        let txt = window_title(ch);
        let _ = writeln!(
            out,
            "    hwnd=0x{:X} class=\"{cls}\" id={ctrl_id} vis={cvis} rect=({},{},{},{}) text=\"{txt}\"",
            ch.0 as isize, cr.left, cr.top, cr.right, cr.bottom
        );
    }
}

fn dump_uia_subtree(
    out: &mut String,
    uia: &IUIAutomation,
    label: &str,
    hwnd: HWND,
    ctx: TrayScanContext,
) {
    let _ = writeln!(out, "\nUIA Tree [{label}] hwnd=0x{:X}:", hwnd.0 as isize);
    let root = match unsafe { uia.ElementFromHandle(hwnd) } {
        Ok(el) => el,
        Err(err) => {
            let _ = writeln!(out, "  ElementFromHandle failed: {err}");
            return;
        }
    };
    let cond = match unsafe { uia.CreateTrueCondition() } {
        Ok(c) => c,
        Err(err) => {
            let _ = writeln!(out, "  CreateTrueCondition failed: {err}");
            return;
        }
    };
    let all = match unsafe { root.FindAll(TreeScope_Descendants, &cond) } {
        Ok(a) => a,
        Err(err) => {
            let _ = writeln!(out, "  FindAll failed: {err}");
            return;
        }
    };
    let total = unsafe { all.Length() }.unwrap_or(0);
    let capped = total.min(MAX_UIA_DESCENDANTS);
    let _ = writeln!(out, "  descendants: {total} (showing {capped})");
    for idx in 0..capped {
        let Ok(el) = (unsafe { all.GetElement(idx) }) else {
            continue;
        };
        let ct_id = unsafe { el.CurrentControlType() }.map(|c| c.0).unwrap_or(-1);
        let is_button = ct_id == UIA_ButtonControlTypeId.0;
        let cls = unsafe { el.CurrentClassName() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        let aid = unsafe { el.CurrentAutomationId() }
            .map(|b| b.to_string())
            .unwrap_or_default();
        let name = read_uia_element_label(&el);
        let offscreen = unsafe { el.CurrentIsOffscreen() }
            .map(|b| b.as_bool())
            .unwrap_or(false);
        let (rl, rt, rw, rh) = unsafe { el.CurrentBoundingRectangle() }
            .map(|r| (r.left, r.top, r.right - r.left, r.bottom - r.top))
            .unwrap_or((0, 0, 0, 0));

        let mut tags = Vec::new();
        if let Some(p) = chevron_uia_match_priority(&cls, &aid, &name, is_button) {
            tags.push(format!("CHEVRON p={p}"));
        }
        if is_notify_icon_uia_candidate_in_context(&cls, &aid, &name, is_button, ctx) {
            tags.push("ICON".to_string());
        }
        if is_system_tray_builtin_item(&cls, &aid, &name) {
            tags.push("SYS".to_string());
        }
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", tags.join(", "))
        };
        let _ = writeln!(
            out,
            "  [{idx}] ControlType={}({ct_id}) ClassName=\"{cls}\" AutomationId=\"{aid}\" Name=\"{name}\" Offscreen={offscreen} Rect=({rl},{rt},{rw},{rh}){tag_str}",
            control_type_label(ct_id),
        );
    }
}

/// Non-blocking STA message pump wait using `MsgWaitForMultipleObjects` (zero `std::thread::sleep`).
fn wait_sta_ms(duration_ms: u32) {
    let deadline = Instant::now() + Duration::from_millis(duration_ms as u64);
    let mut msg = MSG::default();
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(u32::MAX as u128) as u32;
        let wait_res = unsafe { MsgWaitForMultipleObjects(None, false, remaining_ms, QS_ALLINPUT) };
        if wait_res == WAIT_OBJECT_0 {
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        } else {
            break;
        }
    }
}

struct DiagnosticProbeCleanup {
    opened_overflow: bool,
    woke_shell_tray: bool,
}

impl Drop for DiagnosticProbeCleanup {
    fn drop(&mut self) {
        if self.opened_overflow {
            let _ = dismiss_native_overflow();
            wait_sta_ms(30);
            for hwnd in find_all_overflow_hwnds() {
                if unsafe { IsWindowVisible(hwnd).as_bool() } {
                    unsafe {
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_ACTIVATE,
                            WPARAM(WA_INACTIVE as usize),
                            LPARAM(0),
                        );
                    }
                }
            }
        }
        if self.woke_shell_tray {
            sleep_shell_tray_after_overflow_wake();
        }
    }
}

fn dump_tray_uia_report_ex(open_overflow: bool) -> String {
    let mut out = String::new();
    if open_overflow {
        let _ = writeln!(
            out,
            "=== AuraBar Tray UIA Diagnostic (open-overflow probe, 150ms) ==="
        );
    } else {
        let _ = writeln!(out, "=== AuraBar Tray UIA Diagnostic (read-only) ===");
    }

    let reg_entries = read_notify_icon_settings_registry();
    let snap_count = reg_entries
        .iter()
        .filter(|e| e.icon_snapshot.as_ref().is_some_and(|b| !b.is_empty()))
        .count();
    let _ = writeln!(
        out,
        "NotifyIconSettings: total={} with_icon_snapshot={snap_count}",
        reg_entries.len()
    );

    let tray_hwnd = find_explorer_shell_tray_wnd();
    let mut bridge = OverflowTrayBridge::new();

    let _probe_guard = if open_overflow {
        Some(NativeTaskbarGuard::enter_native_tray_probe())
    } else {
        None
    };
    let mut cleanup = DiagnosticProbeCleanup {
        opened_overflow: false,
        woke_shell_tray: false,
    };

    if open_overflow {
        let was_already_open = is_native_overflow_visible();
        let tray_was_hidden = tray_hwnd
            .is_some_and(|h| !unsafe { IsWindowVisible(h).as_bool() });
        let _ = writeln!(
            out,
            "Open probe state: tray_was_hidden={tray_was_hidden} overflow_was_already_open={was_already_open}"
        );
        if !was_already_open {
            if tray_was_hidden {
                cleanup.woke_shell_tray = wake_shell_tray_invisibly();
            }
            let invoked = bridge.try_invoke_native_chevron();
            cleanup.opened_overflow = invoked;
            let _ = writeln!(out, "Chevron.Invoke() invoked={invoked}");
            wait_sta_ms(150);
        }
    }

    match tray_hwnd {
        Some(h) => dump_window_header(&mut out, "Shell_TrayWnd", h),
        None => {
            let _ = writeln!(out, "Shell_TrayWnd: NOT FOUND");
        }
    }

    let xaml_ov = find_all_hwnds_for_class(w!("TopLevelWindowForOverflowXamlIsland"));
    if xaml_ov.is_empty() {
        let _ = writeln!(out, "TopLevelWindowForOverflowXamlIsland: NOT FOUND");
    } else {
        for (i, h) in xaml_ov.iter().enumerate() {
            dump_window_header(
                &mut out,
                &format!("TopLevelWindowForOverflowXamlIsland[{i}]"),
                *h,
            );
        }
    }

    let classic_ov = find_all_hwnds_for_class(w!("NotifyIconOverflowWindow"));
    if classic_ov.is_empty() {
        let _ = writeln!(out, "NotifyIconOverflowWindow: NOT FOUND");
    } else {
        for (i, h) in classic_ov.iter().enumerate() {
            dump_window_header(&mut out, &format!("NotifyIconOverflowWindow[{i}]"), *h);
        }
    }

    let uia = bridge.ensure_uia();
    if let Some(uia_ref) = uia.as_ref() {
        if let Some(tray) = tray_hwnd {
            dump_uia_subtree(
                &mut out,
                uia_ref,
                "Shell_TrayWnd",
                tray,
                TrayScanContext::ShellTrayRoot,
            );
            if let Ok(notify) =
                unsafe { FindWindowExW(Some(tray), None, w!("TrayNotifyWnd"), PCWSTR::null()) }
            {
                if !notify.is_invalid() {
                    for (i, tb) in find_toolbar_children(notify).into_iter().enumerate() {
                        dump_uia_subtree(
                            &mut out,
                            uia_ref,
                            &format!("TrayNotifyWnd/ToolbarWindow32[{i}]"),
                            tb,
                            TrayScanContext::TrayToolbar,
                        );
                    }
                }
            }
        }
        for (i, h) in xaml_ov.iter().enumerate() {
            dump_uia_subtree(
                &mut out,
                uia_ref,
                &format!("TopLevelWindowForOverflowXamlIsland[{i}]"),
                *h,
                TrayScanContext::OverflowWindow,
            );
        }
        for (i, h) in classic_ov.iter().enumerate() {
            for (j, tb) in find_toolbar_children(*h).into_iter().enumerate() {
                dump_uia_subtree(
                    &mut out,
                    uia_ref,
                    &format!("NotifyIconOverflowWindow[{i}]/ToolbarWindow32[{j}]"),
                    tb,
                    TrayScanContext::TrayToolbar,
                );
            }
            dump_uia_subtree(
                &mut out,
                uia_ref,
                &format!("NotifyIconOverflowWindow[{i}]"),
                *h,
                TrayScanContext::OverflowWindow,
            );
        }
    } else {
        let _ = writeln!(out, "\nUIA: FAILED TO INITIALIZE IUIAutomation");
    }

    let _ = writeln!(out, "\n=== Match Summary ===");
    if let Some(tray) = tray_hwnd {
        match find_best_classic_chevron_button(tray) {
            Some((prio, btn, cls, id, txt)) => {
                let _ = writeln!(
                    out,
                    "Classic chevron button match: p={prio} hwnd=0x{:X} class=\"{cls}\" id={id} text=\"{txt}\"",
                    btn.0 as isize
                );
            }
            None => {
                let _ = writeln!(out, "Classic chevron button match: NONE");
            }
        }
    }
    let icons: Vec<String> = bridge
        .collect_fallback_overflow_icons(&[])
        .iter()
        .map(|e| {
            format!(
                "[{:?}] {} (aid=\"{}\", pid={}, icon={}, exe={})",
                e.source,
                e.name,
                e.automation_id,
                e.pid,
                e.icon_source_label(),
                e.exe_path.as_deref().unwrap_or("none")
            )
        })
        .collect();
    let _ = writeln!(out, "Fallback icons found ({}):", icons.len());
    for ic in icons {
        let _ = writeln!(out, "  - {ic}");
    }

    drop(cleanup);
    drop(_probe_guard);
    out
}

/// Strictly read-only diagnostic dump of `Shell_TrayWnd`, overflow flyout windows,
/// `NotifyIconSettings`, child HWNDs, and UIA tray trees (used by `aurabar.exe --dump-tray-uia`).
pub fn dump_tray_uia_report() -> String {
    dump_tray_uia_report_ex(false)
}

/// Diagnostic dump that invokes the chevron for 150ms, dumps the populated
/// `TopLevelWindowForOverflowXamlIsland` UIA tree, and closes it back (used by `--dump-tray-uia-open`).
pub fn dump_tray_uia_report_open() -> String {
    dump_tray_uia_report_ex(true)
}

/// Lazily initializes `IUIAutomation` with tight timeouts and manages both Variant A
/// (native overflow flyout) and Variant B (fallback Fluent grid/list of UIA tray icons).
pub struct OverflowTrayBridge {
    uia: Option<IUIAutomation>,
    cached_chevron: Option<IUIAutomationElement>,
    fallback_entries: Vec<OverflowIconEntry>,
    last_overflow_entries: Vec<OverflowIconEntry>,
    pinned_entries: Vec<OverflowIconEntry>,
    active_rmb_entry: Option<OverflowIconEntry>,
    version_cache: HashMap<String, (Option<String>, Option<String>)>,
}

impl Default for OverflowTrayBridge {
    fn default() -> Self {
        Self::new()
    }
}

/// Matches a hosted tray icon (e.g. `SecurityHealthSystray.exe` with `callback_message == 0`)
/// against a snapshot of Explorer UIA tray entries so AuraBar can dispatch a single-icon fallback.
pub fn match_explorer_entry_for_hosted_icon<'a>(
    entries: &'a [OverflowIconEntry],
    display_name: &str,
    tooltip: &str,
    exe_path: Option<&str>,
    device_map: &[(String, String)],
) -> Option<&'a OverflowIconEntry> {
    let tip_lower = tooltip.trim().to_lowercase();
    let disp_lower = display_name.trim().to_lowercase();

    let name_exact = |e: &OverflowIconEntry| -> bool {
        if e.is_unnamed {
            return false;
        }
        let en = e.name.trim().to_lowercase();
        !en.is_empty()
            && ((!tip_lower.is_empty() && en == tip_lower)
                || (!disp_lower.is_empty() && en == disp_lower))
    };

    let name_substr = |e: &OverflowIconEntry| -> bool {
        if e.is_unnamed {
            return false;
        }
        let en = e.name.trim().to_lowercase();
        let en_len = en.chars().count();
        if en_len < 4 {
            return false;
        }
        (!tip_lower.is_empty()
            && tip_lower.chars().count() >= 4
            && (en.contains(&tip_lower) || tip_lower.contains(&en)))
            || (!disp_lower.is_empty()
                && disp_lower.chars().count() >= 4
                && (en.contains(&disp_lower) || disp_lower.contains(&en)))
    };

    if let Some(norm_target) = exe_path
        .map(|p| crate::tray::host::normalize_tray_path_with_map(p, device_map))
        .filter(|p| !p.is_empty())
    {
        let exe_matches: Vec<&OverflowIconEntry> = entries
            .iter()
            .filter(|e| {
                e.exe_path
                    .as_deref()
                    .map(|p| crate::tray::host::normalize_tray_path_with_map(p, device_map))
                    .is_some_and(|p| !p.is_empty() && p == norm_target)
            })
            .collect();
        if !exe_matches.is_empty() {
            if let Some(e) = exe_matches.iter().copied().find(|e| name_exact(e)) {
                return Some(e);
            }
            if let Some(e) = exe_matches.iter().copied().find(|e| name_substr(e)) {
                return Some(e);
            }
            return exe_matches.into_iter().next();
        }
    }

    if let Some(e) = entries.iter().find(|e| name_exact(e)) {
        return Some(e);
    }
    entries.iter().find(|e| name_substr(e))
}

impl OverflowTrayBridge {
    pub fn new() -> Self {
        Self {
            uia: None,
            cached_chevron: None,
            fallback_entries: Vec::new(),
            last_overflow_entries: Vec::new(),
            pinned_entries: Vec::new(),
            active_rmb_entry: None,
            version_cache: HashMap::new(),
        }
    }

    pub fn reset_cache(&mut self) {
        self.cached_chevron = None;
        self.fallback_entries.clear();
        self.last_overflow_entries.clear();
        self.pinned_entries.clear();
        self.active_rmb_entry = None;
        self.version_cache.clear();
        self.uia = None;
    }

    pub fn clear_fallback_entries(&mut self) {
        self.fallback_entries.clear();
    }

    pub fn fallback_entries(&self) -> &[OverflowIconEntry] {
        &self.fallback_entries
    }

    pub fn pinned_entries(&self) -> &[OverflowIconEntry] {
        &self.pinned_entries
    }

    pub fn clear_pinned_entries(&mut self) {
        self.pinned_entries.clear();
    }

    fn ensure_uia(&mut self) -> Option<IUIAutomation> {
        if let Some(existing) = &self.uia {
            return Some(existing.clone());
        }
        let uia = create_uia_client()?;
        self.uia = Some(uia.clone());
        Some(uia)
    }

    /// Checks the actual state of `TopLevelWindowForOverflowXamlIsland` / `NotifyIconOverflowWindow`
    /// before ever calling `ChevronIconView.Invoke()`, avoiding blind double-toggles.
    ///
    /// Returns `(invoked_now, status_before)`.
    pub fn ensure_overflow_invoked_if_closed(&mut self) -> (bool, Option<OverflowWindowStatus>) {
        let status = probe_overflow_window_status();
        if !should_invoke_chevron_to_open(status, false) {
            debug!(
                ?status,
                "Overflow window is already open and readable; skipping ChevronIconView.Invoke()"
            );
            return (false, status);
        }
        let invoked = self.try_invoke_native_chevron();
        debug!(
            ?status,
            invoked,
            "Checked overflow window state before chevron invoke"
        );
        (invoked, status)
    }

    /// Variant A: invokes the Windows 11 / classic / StartAllBack chevron button inside
    /// `Shell_TrayWnd` using a cached element fast path, targeted `FindFirst`, prioritized UIA
    /// scan, and Win32 `TrayNotifyWnd` fallback.
    pub fn try_invoke_native_chevron(&mut self) -> bool {
        let Some(tray_hwnd) = find_explorer_shell_tray_wnd() else {
            debug!("Shell_TrayWnd not found for chevron invoke");
            return false;
        };

        let _probe = NativeTaskbarGuard::enter_native_tray_probe();
        if is_taskbar_hidden() && !unsafe { IsWindowVisible(tray_hwnd).as_bool() } {
            let _ = wake_shell_tray_invisibly();
        }

        // Safety net when the user manually enabled Windows native auto-hide before launching
        // AuraBar: if `DesktopWindowContentBridge` is collapsed (`vis=false`), invisibly shift
        // and wake `Shell_TrayWnd` (keeping `alpha=0`) and wait until `vis=true` before invoking.
        if is_tray_xaml_bridge_visible(tray_hwnd) == Some(false)
            && nudge_collapsed_shell_tray_for_bridge_wake(tray_hwnd)
        {
            let mut forced_bridge = false;
            for step in 0..10 {
                wait_sta_ms(15);
                if is_tray_xaml_bridge_visible(tray_hwnd) == Some(true) {
                    debug!(
                        elapsed_ms = (step + 1) * 15,
                        forced_bridge,
                        "DesktopWindowContentBridge became visible after collapsed Shell_TrayWnd wake"
                    );
                    break;
                }
                if step == 2 && !forced_bridge {
                    forced_bridge = true;
                    let _ = force_show_tray_xaml_bridge_if_still_hidden(tray_hwnd);
                }
            }
        }

        let tray_visible = unsafe { IsWindowVisible(tray_hwnd).as_bool() };
        let bridge_visible = is_tray_xaml_bridge_visible(tray_hwnd);
        debug!(
            hwnd = format_args!("0x{:X}", tray_hwnd.0 as isize),
            visible = tray_visible,
            ?bridge_visible,
            "Starting cascaded tray chevron invoke"
        );

        // Fast path 0: cached chevron UIA element.
        if let Some(cached) = self.cached_chevron.clone() {
            if let Some(method) = invoke_uia_element_with_method(&cached) {
                debug!(method, "Invoked cached tray chevron button");
                return true;
            }
            self.cached_chevron = None;
        }

        let uia = self.ensure_uia();

        // Fast path 1: targeted FindFirst for SystemTray.ChevronIconView.
        if let Some(uia_ref) = uia.as_ref() {
            if let Some(el) = find_chevron_fast(uia_ref, tray_hwnd) {
                if let Some(method) = invoke_uia_element_with_method(&el) {
                    debug!(method, "Invoked tray chevron via fast FindFirst");
                    self.cached_chevron = Some(el);
                    return true;
                }
            }
        }

        // Stage 1: Prioritized UIA scan across Shell_TrayWnd descendants.
        if let Some(uia_ref) = uia.as_ref() {
            match unsafe { uia_ref.ElementFromHandle(tray_hwnd) } {
                Ok(root) => {
                    let all_res = unsafe { uia_ref.CreateTrueCondition() }
                        .and_then(|c| unsafe { root.FindAll(TreeScope_Descendants, &c) });
                    if let Ok(all) = all_res {
                        let len = unsafe { all.Length() }.unwrap_or(0).min(MAX_UIA_DESCENDANTS);
                        let mut best: Option<(u8, String, String, String, IUIAutomationElement)> =
                            None;
                        for idx in 0..len {
                            let Ok(el) = (unsafe { all.GetElement(idx) }) else {
                                continue;
                            };
                            let cls = unsafe { el.CurrentClassName() }
                                .map(|b| b.to_string())
                                .unwrap_or_default();
                            let aid = unsafe { el.CurrentAutomationId() }
                                .map(|b| b.to_string())
                                .unwrap_or_default();
                            let name = read_uia_element_label(&el);
                            let is_button = unsafe { el.CurrentControlType() }
                                .is_ok_and(|ct| ct == UIA_ButtonControlTypeId);

                            if let Some(prio) =
                                chevron_uia_match_priority(&cls, &aid, &name, is_button)
                            {
                                if best.as_ref().is_none_or(|(bp, ..)| prio < *bp) {
                                    best = Some((prio, cls, aid, name, el));
                                    if prio == 1 {
                                        break;
                                    }
                                }
                            }
                        }

                        if let Some((priority, cls, aid, name, el)) = best {
                            let method = invoke_uia_element_with_method(&el);
                            let invoked = method.is_some();
                            debug!(
                                priority,
                                %cls,
                                %aid,
                                %name,
                                method = method.unwrap_or("none"),
                                invoked,
                                "Matched tray chevron button in Shell_TrayWnd UIA tree"
                            );
                            if invoked {
                                self.cached_chevron = Some(el);
                                return true;
                            }
                        } else {
                            debug!(
                                scanned = len,
                                "Tray chevron button not found in Shell_TrayWnd UIA tree"
                            );
                        }
                    } else {
                        debug!("UIA FindAll(Shell_TrayWnd) failed");
                    }
                }
                Err(err) => {
                    debug!(error = %err, "UIA ElementFromHandle(Shell_TrayWnd) failed");
                }
            }
        }

        // Stage 2: Classic Win32 TrayNotifyWnd -> Button / SIBTrayButton fallback.
        if let Some((prio, btn_hwnd, cls, ctrl_id, text)) =
            find_best_classic_chevron_button(tray_hwnd)
        {
            if let Some(uia_ref) = uia.as_ref() {
                if let Ok(el) = unsafe { uia_ref.ElementFromHandle(btn_hwnd) } {
                    if let Some(method) = invoke_uia_element_with_method(&el) {
                        debug!(
                            priority = prio,
                            btn_hwnd = format_args!("0x{:X}", btn_hwnd.0 as isize),
                            %cls,
                            ctrl_id,
                            %text,
                            method,
                            invoked = true,
                            "Invoked classic TrayNotifyWnd chevron button via UIA"
                        );
                        return true;
                    }
                }
            }

            let mut msg_result: usize = 0;
            let sent = unsafe {
                SendMessageTimeoutW(
                    btn_hwnd,
                    BM_CLICK,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    CLASSIC_BM_CLICK_TIMEOUT_MS,
                    Some(&mut msg_result),
                )
            };
            let invoked = if sent.0 != 0 {
                true
            } else {
                unsafe { PostMessageW(Some(btn_hwnd), BM_CLICK, WPARAM(0), LPARAM(0)).is_ok() }
            };
            debug!(
                priority = prio,
                btn_hwnd = format_args!("0x{:X}", btn_hwnd.0 as isize),
                %cls,
                ctrl_id,
                %text,
                invoked,
                sync_ok = sent.0 != 0,
                "Invoked classic TrayNotifyWnd chevron button via BM_CLICK"
            );
            return invoked;
        }

        debug!("No classic TrayNotifyWnd chevron button found");
        false
    }

    /// Repositions the visible native overflow flyout strictly above the clicked `^` anchor
    /// and re-asserts `HWND_TOPMOST`.
    pub fn reposition_native_overflow(&self, anchor: &PendingOverflowAnchor) -> bool {
        let Some(hwnd) = find_visible_native_overflow_hwnd() else {
            return false;
        };
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect).is_err() } {
            return false;
        }
        let overflow_rect = RectPx::from(rect);
        if overflow_rect.width() <= 1 || overflow_rect.height() <= 1 {
            return false;
        }

        let target = compute_overflow_reposition_rect(
            overflow_rect,
            anchor.monitor_bounds,
            anchor.anchor_center_x,
            anchor.anchor_top_y,
            anchor.scale,
        );
        let res = unsafe {
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                target.left,
                target.top,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
        let class_name = window_class_name(hwnd);
        if let Err(err) = res {
            debug!(
                hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                %class_name,
                error = %err,
                "SetWindowPos failed for native overflow flyout"
            );
            return false;
        }
        debug!(
            hwnd = format_args!("0x{:X}", hwnd.0 as isize),
            %class_name,
            ?overflow_rect,
            ?target,
            "Repositioned native overflow flyout"
        );
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_window_for_icons(
        uia: &IUIAutomation,
        hwnd: HWND,
        ctx: TrayScanContext,
        source: TrayIconSource,
        reg_entries: &[NotifyIconRegEntry],
        running: &[RunningProcessInfo],
        overflow_ignore: &[String],
        unnamed_counter: &mut usize,
        out: &mut Vec<OverflowIconEntry>,
    ) -> usize {
        let before = out.len();
        let Ok(root) = (unsafe { uia.ElementFromHandle(hwnd) }) else {
            return 0;
        };
        let cond = build_tray_icon_condition(uia, ctx)
            .or_else(|| unsafe { uia.CreateTrueCondition() }.ok());
        let Some(cond) = cond else {
            return 0;
        };
        let Ok(all) = (unsafe { root.FindAll(TreeScope_Descendants, &cond) }) else {
            return 0;
        };
        let mut raw_win_rect = RECT::default();
        let win_rect = if unsafe { GetWindowRect(hwnd, &mut raw_win_rect).is_ok() } {
            RectPx::from(raw_win_rect)
        } else {
            RectPx::new(0, 0, 0, 0)
        };
        let source_win_size = (win_rect.width().max(0), win_rect.height().max(0));
        let mut captured_surface: Option<Option<CapturedWindowSurface>> = None;
        let mut window_unnamed_ordinal = 0usize;

        let len = unsafe { all.Length() }.unwrap_or(0).min(MAX_UIA_DESCENDANTS);
        for idx in 0..len {
            let Ok(el) = (unsafe { all.GetElement(idx) }) else {
                continue;
            };
            let cls = unsafe { el.CurrentClassName() }
                .map(|b| b.to_string())
                .unwrap_or_default();
            let aid = unsafe { el.CurrentAutomationId() }
                .map(|b| b.to_string())
                .unwrap_or_default();
            let mut name = read_uia_element_label(&el);
            let ct = unsafe { el.CurrentControlType() }.ok();
            let is_button = ct == Some(UIA_ButtonControlTypeId);
            let is_list_item = ct == Some(UIA_ListItemControlTypeId);
            let is_actionable_kind = is_button
                || is_notify_icon_class(&cls)
                || aid.trim().eq_ignore_ascii_case("NotifyItemIcon")
                || (ctx == TrayScanContext::OverflowWindow && is_list_item);

            if !is_actionable_kind {
                continue;
            }

            if name.is_empty() {
                if let Some(reg) = find_reg_entry_by_aid(&aid, reg_entries) {
                    let tip = reg.initial_tooltip.trim();
                    if !tip.is_empty() {
                        name = tip.lines().next().unwrap_or(tip).trim().to_string();
                    } else if !reg.resolved_exe_path.is_empty() {
                        name = display_name_from_path(&reg.resolved_exe_path);
                    }
                }
            }

            let candidate_is_button =
                is_button || (ctx == TrayScanContext::OverflowWindow && is_list_item);
            if !is_notify_icon_uia_candidate_in_context(&cls, &aid, &name, candidate_is_button, ctx)
            {
                continue;
            }

            let (rect_left, screen_center, local_center) =
                match unsafe { el.CurrentBoundingRectangle() } {
                    Ok(br) => {
                        let ir = RectPx::from(br);
                        if ir.width() > 0 && ir.height() > 0 {
                            let sc = (ir.left + ir.width() / 2, ir.top + ir.height() / 2);
                            let lc = compute_icon_local_center(win_rect, ir);
                            (Some(ir.left), Some(sc), lc)
                        } else {
                            (None, None, None)
                        }
                    }
                    Err(_) => (None, None, None),
                };

            let is_unnamed = name.trim().is_empty();
            let this_unnamed_ordinal = if is_unnamed {
                let ord = window_unnamed_ordinal;
                window_unnamed_ordinal += 1;
                Some(ord)
            } else {
                None
            };
            let unique_key = if is_unnamed {
                *unnamed_counter += 1;
                let (placeholder, key) = make_unnamed_tray_icon_identity(
                    source,
                    *unnamed_counter,
                    local_center,
                    screen_center,
                );
                name = placeholder;
                key
            } else {
                String::new()
            };

            let matched_reg = if !is_unnamed {
                match_notify_icon_entry(&name, &aid, reg_entries, running, |p| {
                    Path::new(p).is_file()
                })
            } else {
                None
            };
            let matched_proc = if !is_unnamed && matched_reg.is_none() {
                match_running_process(&name, &aid, running)
            } else {
                None
            };

            let matched_guid = matched_reg.and_then(|r| r.icon_guid.as_deref());
            let name_lower = if is_unnamed {
                String::new()
            } else {
                name.to_lowercase()
            };
            let alias_default_exe = if !is_unnamed {
                well_known_tray_aliases(&name_lower)
                    .and_then(|(_, _, default_path)| default_path.map(expand_notify_icon_path))
                    .filter(|p| Path::new(p).is_file())
            } else {
                None
            };

            let el_pid = unsafe { el.CurrentProcessId() }
                .ok()
                .filter(|&p| p > 0)
                .map(|p| p as u32)
                .unwrap_or(0);
            let raw_el_exe = if el_pid != 0 {
                process_image_path(el_pid)
            } else {
                None
            };
            let non_explorer_el_exe = raw_el_exe.filter(|p| !is_explorer_exe(Some(p)));

            let exe_path = matched_reg
                .map(|r| r.resolved_exe_path.clone())
                .filter(|p| !p.is_empty() && !is_explorer_exe(Some(p)))
                .or_else(|| matched_proc.map(|p| p.exe_path.clone()))
                .or(alias_default_exe)
                .or(non_explorer_el_exe);

            let resolved_pid = matched_proc.map_or(el_pid, |p| p.pid);

            let filter_name = if is_unnamed { "" } else { name.as_str() };
            if should_filter_overflow_item(
                &cls,
                &aid,
                filter_name,
                matched_guid,
                exe_path.as_deref(),
                overflow_ignore,
            ) {
                continue;
            }

            let icon_snapshot = matched_reg.and_then(|r| r.icon_snapshot.clone());
            let snapshot_cache_key = matched_reg.map(|r| format!("reg:{}", r.subkey));
            let aumid = if is_uwp_aumid(&aid) {
                Some(aid.clone())
            } else {
                exe_path
                    .as_deref()
                    .and_then(extract_windows_apps_aumid_hint)
                    .or_else(|| {
                        matched_reg
                            .and_then(|r| extract_windows_apps_aumid_hint(&r.resolved_exe_path))
                    })
            };

            // Live 16x16 PrintWindow crop for unnamed NotifyItemIcon items (Antigravity, AmneziaVPN)
            // and as a reliable fallback whenever no registry IconSnapshot was found.
            let needs_print_window_crop = matches!(
                ctx,
                TrayScanContext::OverflowWindow | TrayScanContext::ShellTrayRoot
            ) && (is_unnamed
                || icon_snapshot.as_ref().is_none_or(|b| b.is_empty()));
            let captured_icon = if needs_print_window_crop {
                let img_rect = find_child_image_rect(uia, &el);
                if let Some(ir) = img_rect {
                    let surface_opt = captured_surface
                        .get_or_insert_with(|| CapturedWindowSurface::capture_window(hwnd));
                    surface_opt
                        .as_ref()
                        .and_then(|surf| surf.crop_screen_rect(ir))
                        .map(Rc::new)
                } else {
                    None
                }
            } else {
                None
            };

            let new_entry = OverflowIconEntry {
                name: name.clone(),
                unique_key: unique_key.clone(),
                is_unnamed,
                automation_id: aid,
                pid: resolved_pid,
                exe_path,
                aumid,
                icon_snapshot,
                snapshot_cache_key,
                captured_icon,
                source_hwnd: hwnd,
                source_ctx: ctx,
                source,
                source_index: out.len(),
                source_ordinal: out.len() - before,
                unnamed_ordinal: this_unnamed_ordinal,
                rect_left,
                local_center,
                screen_center,
                source_win_size,
                element: el.clone(),
            };

            let new_is_better_kind =
                is_button || is_notify_icon_class(&cls) || has_invoke_pattern(&el);
            let dup_idx = out.iter().position(|existing| {
                let same_named = !existing.is_unnamed
                    && !is_unnamed
                    && existing.name.eq_ignore_ascii_case(&name);
                let same_unique_key =
                    !unique_key.is_empty() && existing.unique_key == unique_key;
                same_named
                    || same_unique_key
                    || unsafe { uia.CompareElements(&existing.element, &el) }
                        .is_ok_and(|b| b.as_bool())
            });
            if let Some(i) = dup_idx {
                let existing = &mut out[i];
                let existing_has_snap = existing
                    .icon_snapshot
                    .as_ref()
                    .is_some_and(|b| !b.is_empty());
                let new_has_snap = new_entry
                    .icon_snapshot
                    .as_ref()
                    .is_some_and(|b| !b.is_empty());
                let existing_is_invoke = has_invoke_pattern(&existing.element);

                if new_is_better_kind && !existing_is_invoke {
                    let fallback_snap = existing.icon_snapshot.take();
                    let fallback_key = existing.snapshot_cache_key.take();
                    let fallback_exe = existing.exe_path.take();
                    let fallback_aumid = existing.aumid.take();
                    let fallback_captured = existing.captured_icon.take();
                    let fallback_rect_left = existing.rect_left;
                    let fallback_local = existing.local_center;
                    let fallback_screen = existing.screen_center;
                    let fallback_win_size = existing.source_win_size;
                    let fallback_source_ordinal = existing.source_ordinal;
                    let fallback_unnamed_ordinal = existing.unnamed_ordinal;
                    *existing = new_entry;
                    existing.source_ordinal = fallback_source_ordinal;
                    if existing.unnamed_ordinal.is_none() {
                        existing.unnamed_ordinal = fallback_unnamed_ordinal;
                    }
                    if existing.icon_snapshot.is_none() {
                        existing.icon_snapshot = fallback_snap;
                        existing.snapshot_cache_key = fallback_key;
                    }
                    if existing.exe_path.is_none() {
                        existing.exe_path = fallback_exe;
                    }
                    if existing.aumid.is_none() {
                        existing.aumid = fallback_aumid;
                    }
                    if existing.captured_icon.is_none() {
                        existing.captured_icon = fallback_captured;
                    }
                    if existing.rect_left.is_none() {
                        existing.rect_left = fallback_rect_left;
                    }
                    if existing.local_center.is_none() {
                        existing.local_center = fallback_local;
                        existing.source_win_size = fallback_win_size;
                    }
                    if existing.screen_center.is_none() {
                        existing.screen_center = fallback_screen;
                    }
                } else {
                    if !existing_has_snap && new_has_snap {
                        existing.icon_snapshot = new_entry.icon_snapshot;
                        existing.snapshot_cache_key = new_entry.snapshot_cache_key;
                    }
                    if existing.exe_path.is_none() && new_entry.exe_path.is_some() {
                        existing.exe_path = new_entry.exe_path;
                    }
                    if existing.aumid.is_none() && new_entry.aumid.is_some() {
                        existing.aumid = new_entry.aumid;
                    }
                    if existing.captured_icon.is_none() && new_entry.captured_icon.is_some() {
                        existing.captured_icon = new_entry.captured_icon;
                    }
                    if existing.rect_left.is_none() && new_entry.rect_left.is_some() {
                        existing.rect_left = new_entry.rect_left;
                    }
                    if existing.local_center.is_none() && new_entry.local_center.is_some() {
                        existing.local_center = new_entry.local_center;
                        existing.source_win_size = new_entry.source_win_size;
                    }
                    if existing.screen_center.is_none() && new_entry.screen_center.is_some() {
                        existing.screen_center = new_entry.screen_center;
                    }
                }
                continue;
            }

            out.push(new_entry);
        }
        out.len() - before
    }

    fn merge_entry_meta(existing: &mut OverflowIconEntry, dup: OverflowIconEntry) {
        let existing_has_snap = existing
            .icon_snapshot
            .as_ref()
            .is_some_and(|b| !b.is_empty());
        let dup_has_snap = dup
            .icon_snapshot
            .as_ref()
            .is_some_and(|b| !b.is_empty());
        if !existing_has_snap && dup_has_snap {
            existing.icon_snapshot = dup.icon_snapshot;
            existing.snapshot_cache_key = dup.snapshot_cache_key;
        }
        if existing.exe_path.is_none() && dup.exe_path.is_some() {
            existing.exe_path = dup.exe_path;
        }
        if existing.aumid.is_none() && dup.aumid.is_some() {
            existing.aumid = dup.aumid;
        }
        if existing.captured_icon.is_none() && dup.captured_icon.is_some() {
            existing.captured_icon = dup.captured_icon;
        }
        if existing.rect_left.is_none() && dup.rect_left.is_some() {
            existing.rect_left = dup.rect_left;
        }
        if existing.local_center.is_none() && dup.local_center.is_some() {
            existing.local_center = dup.local_center;
            existing.source_win_size = dup.source_win_size;
        }
        if existing.screen_center.is_none() && dup.screen_center.is_some() {
            existing.screen_center = dup.screen_center;
        }
    }

    fn scan_shell_tray_main_icons_internal(
        uia: &IUIAutomation,
        reg_entries: &[NotifyIconRegEntry],
        running: &[RunningProcessInfo],
        overflow_ignore: &[String],
        unnamed_counter: &mut usize,
    ) -> (Vec<OverflowIconEntry>, usize, usize) {
        let mut main_tray_items = Vec::new();
        let mut tray_toolbar_added = 0usize;
        let mut shell_tray_added = 0usize;

        if let Some(tray_hwnd) = find_explorer_shell_tray_wnd() {
            if !tray_hwnd.is_invalid() {
                if let Ok(notify_hwnd) = unsafe {
                    FindWindowExW(Some(tray_hwnd), None, w!("TrayNotifyWnd"), PCWSTR::null())
                } {
                    if !notify_hwnd.is_invalid() {
                        for tb in find_toolbar_children(notify_hwnd) {
                            tray_toolbar_added += Self::scan_window_for_icons(
                                uia,
                                tb,
                                TrayScanContext::TrayToolbar,
                                TrayIconSource::MainTray,
                                reg_entries,
                                running,
                                overflow_ignore,
                                unnamed_counter,
                                &mut main_tray_items,
                            );
                        }
                    }
                }
                shell_tray_added += Self::scan_window_for_icons(
                    uia,
                    tray_hwnd,
                    TrayScanContext::ShellTrayRoot,
                    TrayIconSource::MainTray,
                    reg_entries,
                    running,
                    overflow_ignore,
                    unnamed_counter,
                    &mut main_tray_items,
                );
            }
        }

        // Preserve Windows 11 native left-to-right pinned icon order via stable sort on Rect.left.
        main_tray_items.sort_by_key(|e| e.rect_left.unwrap_or(i32::MAX));
        for (i, e) in main_tray_items.iter_mut().enumerate() {
            e.source_index = i;
        }
        (main_tray_items, tray_toolbar_added, shell_tray_added)
    }

    /// Reads pinned third-party `NotifyItemIcon` buttons directly from the alive `Shell_TrayWnd`
    /// (`visible=true, alpha=0`) WITHOUT calling `Chevron.Invoke()` and WITHOUT touching
    /// `TopLevelWindowForOverflowXamlIsland`.
    ///
    /// Preserves native left-to-right order by `Rect.left`, truncated to `max_pinned_icons`.
    pub fn scan_pinned_shell_tray_icons(
        &mut self,
        overflow_ignore: &[String],
        max_pinned_icons: usize,
    ) -> &[OverflowIconEntry] {
        if max_pinned_icons == 0 {
            self.pinned_entries.clear();
            return &self.pinned_entries;
        }
        let Some(uia) = self.ensure_uia() else {
            return &self.pinned_entries;
        };
        let reg_entries = read_notify_icon_settings_registry();
        let running = collect_running_process_infos(&mut self.version_cache);
        let mut unnamed_counter = 0usize;
        let (mut main_tray_items, tray_toolbar_added, shell_tray_added) =
            Self::scan_shell_tray_main_icons_internal(
                &uia,
                &reg_entries,
                &running,
                overflow_ignore,
                &mut unnamed_counter,
            );
        main_tray_items.truncate(max_pinned_icons);
        for (i, e) in main_tray_items.iter_mut().enumerate() {
            e.source_index = i;
        }
        debug!(
            tray_toolbar_added,
            shell_tray_added,
            pinned_count = main_tray_items.len(),
            max_pinned_icons,
            "Scanned pinned tray icons directly from Shell_TrayWnd (no overflow wake)"
        );
        self.pinned_entries = main_tray_items;
        &self.pinned_entries
    }

    /// Scans both `Overflow` and `MainTray` sources, applies deduplication and empty-overflow
    /// truncation protection, and commits the snapshot only when ready.
    pub fn scan_and_maybe_commit_snapshot(
        &mut self,
        overflow_ignore: &[String],
        retries_remaining: u8,
        show_pinned_icons: bool,
        any_right_segment_shows_pinned: bool,
        max_pinned_icons: usize,
    ) -> OverflowScanResult {
        let Some(uia) = self.ensure_uia() else {
            return OverflowScanResult {
                overflow_count: 0,
                prev_overflow_count: self.last_overflow_entries.len(),
                main_tray_count: 0,
                total_count: self.fallback_entries.len(),
                decision: if retries_remaining > 0 {
                    SnapshotCommitDecision::RetryOverflowScan
                } else {
                    SnapshotCommitDecision::KeepPreviousOverflowMerged
                },
            };
        };

        let reg_entries = read_notify_icon_settings_registry();
        let running = collect_running_process_infos(&mut self.version_cache);

        let mut overflow_items = Vec::new();
        let mut unnamed_counter = 0usize;
        let mut xaml_ov_added = 0usize;
        let mut classic_ov_toolbar_added = 0usize;
        let mut classic_ov_added = 0usize;

        for ov_hwnd in find_all_hwnds_for_class(w!("TopLevelWindowForOverflowXamlIsland")) {
            xaml_ov_added += Self::scan_window_for_icons(
                &uia,
                ov_hwnd,
                TrayScanContext::OverflowWindow,
                TrayIconSource::Overflow,
                &reg_entries,
                &running,
                overflow_ignore,
                &mut unnamed_counter,
                &mut overflow_items,
            );
        }

        for ov_hwnd in find_all_hwnds_for_class(w!("NotifyIconOverflowWindow")) {
            for tb in find_toolbar_children(ov_hwnd) {
                classic_ov_toolbar_added += Self::scan_window_for_icons(
                    &uia,
                    tb,
                    TrayScanContext::TrayToolbar,
                    TrayIconSource::Overflow,
                    &reg_entries,
                    &running,
                    overflow_ignore,
                    &mut unnamed_counter,
                    &mut overflow_items,
                );
            }
            classic_ov_added += Self::scan_window_for_icons(
                &uia,
                ov_hwnd,
                TrayScanContext::OverflowWindow,
                TrayIconSource::Overflow,
                &reg_entries,
                &running,
                overflow_ignore,
                &mut unnamed_counter,
                &mut overflow_items,
            );
        }

        let (main_tray_items_all, tray_toolbar_added, shell_tray_added) =
            Self::scan_shell_tray_main_icons_internal(
                &uia,
                &reg_entries,
                &running,
                overflow_ignore,
                &mut unnamed_counter,
            );

        if show_pinned_icons && max_pinned_icons > 0 {
            let mut updated_pinned: Vec<OverflowIconEntry> = main_tray_items_all
                .iter()
                .take(max_pinned_icons)
                .cloned()
                .collect();
            for (i, e) in updated_pinned.iter_mut().enumerate() {
                e.source_index = i;
            }
            self.pinned_entries = updated_pinned;
        }

        let main_tray_items = select_main_tray_items_for_overflow_grid(
            main_tray_items_all,
            show_pinned_icons,
            any_right_segment_shows_pinned,
            max_pinned_icons,
        );

        let ov_status = probe_overflow_window_status();
        let overflow_window_confirmed_empty =
            ov_status.is_some_and(|s| s.is_open_and_readable()) && overflow_items.is_empty();
        let decision = decide_snapshot_commit(
            overflow_items.len(),
            main_tray_items.len(),
            self.last_overflow_entries.len(),
            retries_remaining,
            overflow_window_confirmed_empty,
        );

        let overflow_found = overflow_items.len();
        let main_tray_found = main_tray_items.len();
        let prev_overflow = self.last_overflow_entries.len();

        match decision {
            SnapshotCommitDecision::RetryOverflowScan => {}
            SnapshotCommitDecision::UseFresh => {
                if !overflow_items.is_empty() {
                    self.last_overflow_entries = overflow_items.clone();
                }
                let mut merged = merge_and_deduplicate_tray_icons(
                    overflow_items,
                    main_tray_items,
                    |e| if e.is_unnamed { "" } else { e.name.as_str() },
                    |e| {
                        if e.is_unnamed {
                            e.unique_key.as_str()
                        } else {
                            e.automation_id.as_str()
                        }
                    },
                    Self::merge_entry_meta,
                );
                for (i, e) in merged.iter_mut().enumerate() {
                    e.source_index = i;
                }
                self.fallback_entries = merged;
            }
            SnapshotCommitDecision::KeepPreviousOverflowMerged => {
                let mut merged = merge_and_deduplicate_tray_icons(
                    self.last_overflow_entries.clone(),
                    main_tray_items,
                    |e| if e.is_unnamed { "" } else { e.name.as_str() },
                    |e| {
                        if e.is_unnamed {
                            e.unique_key.as_str()
                        } else {
                            e.automation_id.as_str()
                        }
                    },
                    Self::merge_entry_meta,
                );
                for (i, e) in merged.iter_mut().enumerate() {
                    e.source_index = i;
                }
                self.fallback_entries = merged;
            }
        }

        debug!(
            reg_total = reg_entries.len(),
            running_total = running.len(),
            xaml_ov_added,
            classic_ov_toolbar_added,
            classic_ov_added,
            tray_toolbar_added,
            shell_tray_added,
            overflow_found,
            main_tray_found,
            prev_overflow,
            retries_remaining,
            overflow_window_confirmed_empty,
            show_pinned_icons,
            any_right_segment_shows_pinned,
            max_pinned_icons,
            ?decision,
            total_after_filter = self.fallback_entries.len(),
            "Collected fallback UIA overflow tray icons"
        );

        OverflowScanResult {
            overflow_count: overflow_found,
            prev_overflow_count: prev_overflow,
            main_tray_count: main_tray_found,
            total_count: self.fallback_entries.len(),
            decision,
        }
    }

    /// Performs a read-only Explorer UIA snapshot (`Overflow` + `MainTray`) for `TrayIconHost`
    /// supplemental icon discovery and `callback_message == 0` fallback WITHOUT touching
    /// `self.fallback_entries` or `self.pinned_entries`.
    pub fn scan_explorer_tray_snapshot_for_host(
        &mut self,
        overflow_ignore: &[String],
    ) -> (usize, usize, Vec<OverflowIconEntry>) {
        let Some(uia) = self.ensure_uia() else {
            return (0, 0, Vec::new());
        };
        let reg_entries = read_notify_icon_settings_registry();
        let running = collect_running_process_infos(&mut self.version_cache);

        let mut overflow_items = Vec::new();
        let mut unnamed_counter = 0usize;

        for ov_hwnd in find_all_hwnds_for_class(w!("TopLevelWindowForOverflowXamlIsland")) {
            let _ = Self::scan_window_for_icons(
                &uia,
                ov_hwnd,
                TrayScanContext::OverflowWindow,
                TrayIconSource::Overflow,
                &reg_entries,
                &running,
                overflow_ignore,
                &mut unnamed_counter,
                &mut overflow_items,
            );
        }

        for ov_hwnd in find_all_hwnds_for_class(w!("NotifyIconOverflowWindow")) {
            for tb in find_toolbar_children(ov_hwnd) {
                let _ = Self::scan_window_for_icons(
                    &uia,
                    tb,
                    TrayScanContext::TrayToolbar,
                    TrayIconSource::Overflow,
                    &reg_entries,
                    &running,
                    overflow_ignore,
                    &mut unnamed_counter,
                    &mut overflow_items,
                );
            }
            let _ = Self::scan_window_for_icons(
                &uia,
                ov_hwnd,
                TrayScanContext::OverflowWindow,
                TrayIconSource::Overflow,
                &reg_entries,
                &running,
                overflow_ignore,
                &mut unnamed_counter,
                &mut overflow_items,
            );
        }

        let (main_tray_items, _, _) = Self::scan_shell_tray_main_icons_internal(
            &uia,
            &reg_entries,
            &running,
            overflow_ignore,
            &mut unnamed_counter,
        );

        let overflow_count = overflow_items.len();
        let main_tray_count = main_tray_items.len();
        let mut merged = merge_and_deduplicate_tray_icons(
            overflow_items,
            main_tray_items,
            |e| if e.is_unnamed { "" } else { e.name.as_str() },
            |e| {
                if e.is_unnamed {
                    e.unique_key.as_str()
                } else {
                    e.automation_id.as_str()
                }
            },
            Self::merge_entry_meta,
        );
        for (i, e) in merged.iter_mut().enumerate() {
            e.source_index = i;
        }
        (overflow_count, main_tray_count, merged)
    }

    /// Variant B fallback: enumerates third-party tray icons across Win11 XAML overflow islands,
    /// classic `NotifyIconOverflowWindow`, descendant `ToolbarWindow32` bars, and `Shell_TrayWnd`,
    /// enriching each entry with `NotifyIconSettings` / running process metadata.
    pub fn collect_fallback_overflow_icons(
        &mut self,
        overflow_ignore: &[String],
    ) -> &[OverflowIconEntry] {
        let _ = self.scan_and_maybe_commit_snapshot(overflow_ignore, 0, false, false, 0);
        &self.fallback_entries
    }

    pub fn entry_source(&self, index: usize) -> Option<TrayIconSource> {
        self.fallback_entries.get(index).map(|e| e.source)
    }

    /// Queries the live UIA tree inside `ov_hwnd` (`TopLevelWindowForOverflowXamlIsland` /
    /// `NotifyIconOverflowWindow`) to confirm XAML has finished hydrating child `NotifyItemIcon`
    /// controls and resolves the target button's **live** `local_center` from its current
    /// `BoundingRectangle`.
    ///
    /// Returns `None` while XAML is still hydrating (0 buttons, target missing, or zero bounds).
    fn find_live_overflow_target_local_center(
        &mut self,
        entry: &OverflowIconEntry,
        ov_hwnd: HWND,
        ov_rect: RectPx,
    ) -> Option<(i32, i32)> {
        if ov_hwnd.is_invalid()
            || !unsafe { IsWindowVisible(ov_hwnd).as_bool() }
            || ov_rect.width() <= 32
            || ov_rect.height() <= 32
        {
            return None;
        }
        let uia = self.ensure_uia()?;
        let root = unsafe { uia.ElementFromHandle(ov_hwnd) }.ok()?;
        let cond = build_tray_icon_condition(&uia, TrayScanContext::OverflowWindow)
            .or_else(|| unsafe { uia.CreateTrueCondition() }.ok())?;
        let all = unsafe { root.FindAll(TreeScope_Descendants, &cond) }.ok()?;
        let len = unsafe { all.Length() }.unwrap_or(0).min(MAX_UIA_DESCENDANTS);

        let mut seen_elements: Vec<IUIAutomationElement> = Vec::new();
        let mut candidates: Vec<LiveOverflowIconCandidate> = Vec::new();

        for idx in 0..len {
            let Ok(el) = (unsafe { all.GetElement(idx) }) else {
                continue;
            };
            let cls = unsafe { el.CurrentClassName() }
                .map(|b| b.to_string())
                .unwrap_or_default();
            let aid = unsafe { el.CurrentAutomationId() }
                .map(|b| b.to_string())
                .unwrap_or_default();
            let label = read_uia_element_label(&el);
            let ct = unsafe { el.CurrentControlType() }.ok();
            let is_button = ct == Some(UIA_ButtonControlTypeId);
            let is_list_item = ct == Some(UIA_ListItemControlTypeId);
            let is_actionable_kind = is_button
                || is_notify_icon_class(&cls)
                || aid.trim().eq_ignore_ascii_case("NotifyItemIcon")
                || is_list_item;
            if !is_actionable_kind {
                continue;
            }
            let candidate_is_button = is_button || is_list_item;
            if !is_notify_icon_uia_candidate_in_context(
                &cls,
                &aid,
                &label,
                candidate_is_button,
                TrayScanContext::OverflowWindow,
            ) {
                continue;
            }
            let is_unnamed = label.trim().is_empty();
            let is_dup = seen_elements.iter().enumerate().any(|(i, existing)| {
                let same_named = !is_unnamed
                    && !candidates[i].is_unnamed
                    && candidates[i].label.eq_ignore_ascii_case(&label);
                same_named
                    || unsafe { uia.CompareElements(existing, &el) }.is_ok_and(|b| b.as_bool())
            });
            if is_dup {
                continue;
            }

            let rect = unsafe { el.CurrentBoundingRectangle() }
                .ok()
                .map(RectPx::from)
                .unwrap_or_else(|| RectPx::new(0, 0, 0, 0));
            let local_center = compute_icon_local_center(ov_rect, rect);
            seen_elements.push(el);
            candidates.push(LiveOverflowIconCandidate {
                label,
                automation_id: aid,
                is_unnamed,
                rect,
                local_center,
            });
        }

        let matched = match_live_overflow_candidate(
            &candidates,
            ov_rect,
            &entry.name,
            &entry.automation_id,
            entry.is_unnamed,
            entry.source_ordinal,
            entry.unnamed_ordinal,
            entry.local_center,
        );
        debug!(
            name = %entry.name,
            is_unnamed = entry.is_unnamed,
            source_ordinal = entry.source_ordinal,
            unnamed_ordinal = ?entry.unnamed_ordinal,
            hydrated_candidates = candidates.len(),
            ov_rect = ?ov_rect,
            live_local_center = ?matched,
            "Phase 1: live XAML overflow hydration probe"
        );
        matched
    }

    fn align_overflow_donor_for_settle(
        entry_name: &str,
        ov_hwnd: HWND,
        cursor_x: i32,
        cursor_y: i32,
        lx: i32,
        ly: i32,
        source_label: &'static str,
    ) -> RightClickDispatchOutcome {
        let _ = prepare_overflow_donor_invisibly(ov_hwnd, true);
        let (new_left, new_top) =
            compute_donor_window_origin_for_cursor(cursor_x, cursor_y, lx, ly);
        unsafe {
            let _ = SetWindowPos(
                ov_hwnd,
                Some(HWND_TOPMOST),
                new_left,
                new_top,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        debug!(
            name = %entry_name,
            hwnd = format_args!("0x{:X}", ov_hwnd.0 as isize),
            local_center = ?(lx, ly),
            donor_origin = ?(new_left, new_top),
            cursor = ?(cursor_x, cursor_y),
            settle_ms = OVERFLOW_RMB_SETTLE_DELAY_MS,
            coords = source_label,
            "Phase 1b: aligned overflow donor (LWA_ALPHA=1, HWND_TOPMOST); awaiting settle timer"
        );
        RightClickDispatchOutcome::AlignedAwaitingSettle {
            donor_kind: RmbDonorKind::Overflow,
            donor_hwnd_raw: ov_hwnd.0 as isize,
            local_center: Some((lx, ly)),
            target_point: Some((cursor_x, cursor_y)),
        }
    }

    fn resolve_main_tray_target_point(
        &mut self,
        entry: &OverflowIconEntry,
        tray_hwnd: HWND,
        local_center: Option<(i32, i32)>,
    ) -> Option<(i32, i32)> {
        if let Ok(br) = unsafe { entry.element.CurrentBoundingRectangle() } {
            let r = RectPx::from(br);
            if r.width() > 0 && r.height() > 0 {
                return Some((r.left + r.width() / 2, r.top + r.height() / 2));
            }
        }
        if !entry.is_unnamed {
            if let Some(uia) = self.ensure_uia() {
                if let Some(found) =
                    find_target_icon_in_hwnd(&uia, tray_hwnd, &entry.name, &entry.automation_id)
                {
                    if let Ok(br) = unsafe { found.CurrentBoundingRectangle() } {
                        let r = RectPx::from(br);
                        if r.width() > 0 && r.height() > 0 {
                            return Some((r.left + r.width() / 2, r.top + r.height() / 2));
                        }
                    }
                }
            }
        }
        let mut raw_rect = RECT::default();
        if unsafe { GetWindowRect(tray_hwnd, &mut raw_rect).is_ok() } {
            let tray_rect = RectPx::from(raw_rect);
            if let Some((lx, ly)) = local_center.or(entry.local_center) {
                return Some(compute_stationary_donor_click_point(tray_rect, lx, ly));
            }
        }
        entry.screen_center
    }

    pub fn clear_active_rmb_entry(&mut self) {
        self.active_rmb_entry = None;
    }

    /// Phase 1 start for an overflow grid icon: prepares the donor window (`Overflow` or
    /// `MainTray`) asynchronously without calling `SendInput` in the same tick.
    pub fn dispatch_right_click_start(
        &mut self,
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
    ) -> RightClickDispatchOutcome {
        let Some(entry) = self.fallback_entries.get(index).cloned() else {
            self.active_rmb_entry = None;
            return RightClickDispatchOutcome::Failed;
        };
        self.active_rmb_entry = Some(entry.clone());
        self.dispatch_right_click_start_for_entry(index, entry, cursor_x, cursor_y)
    }

    /// Phase 1 start for an explicit `OverflowIconEntry` (used by `TrayIconHost` supplemental UIA
    /// icons and single-icon `callback_message == 0` fallback).
    pub fn dispatch_right_click_start_for_entry_direct(
        &mut self,
        index: usize,
        entry: OverflowIconEntry,
        cursor_x: i32,
        cursor_y: i32,
    ) -> RightClickDispatchOutcome {
        self.active_rmb_entry = Some(entry.clone());
        self.dispatch_right_click_start_for_entry(index, entry, cursor_x, cursor_y)
    }

    /// Phase 1 start for a pinned `MainTray` icon rendered directly on AuraBar's right segment.
    /// Uses the exact same 3-phase `Shell_TrayWnd` RMB dispatcher.
    pub fn dispatch_pinned_right_click_start(
        &mut self,
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
    ) -> RightClickDispatchOutcome {
        let Some(entry) = self.pinned_entries.get(index).cloned() else {
            self.active_rmb_entry = None;
            return RightClickDispatchOutcome::Failed;
        };
        self.active_rmb_entry = Some(entry.clone());
        self.dispatch_right_click_start_for_entry(index, entry, cursor_x, cursor_y)
    }

    fn dispatch_right_click_start_for_entry(
        &mut self,
        index: usize,
        entry: OverflowIconEntry,
        cursor_x: i32,
        cursor_y: i32,
    ) -> RightClickDispatchOutcome {
        debug!(
            index,
            name = %entry.name,
            source = ?entry.source,
            source_ctx = ?entry.source_ctx,
            source_ordinal = entry.source_ordinal,
            local_center = ?entry.local_center,
            screen_center = ?entry.screen_center,
            cursor = ?(cursor_x, cursor_y),
            "Phase 1: dispatching targeted RMB start"
        );

        // Case A: Classic ToolbarWindow32 direct client-coordinate right-click messages.
        if entry.source_ctx == TrayScanContext::TrayToolbar && !entry.source_hwnd.is_invalid() {
            let screen_pt = entry.screen_center.or_else(|| {
                unsafe { entry.element.CurrentBoundingRectangle() }
                    .ok()
                    .map(RectPx::from)
                    .filter(|r| r.width() > 0 && r.height() > 0)
                    .map(|r| (r.left + r.width() / 2, r.top + r.height() / 2))
            });
            if let Some((sx, sy)) = screen_pt {
                let mut pt = POINT { x: sx, y: sy };
                if unsafe { ScreenToClient(entry.source_hwnd, &mut pt).as_bool() } {
                    let lp = LPARAM(
                        ((pt.y as i16 as u16 as usize) << 16 | (pt.x as i16 as u16 as usize))
                            as isize,
                    );
                    unsafe {
                        let _ = PostMessageW(
                            Some(entry.source_hwnd),
                            WM_RBUTTONDOWN,
                            WPARAM(MK_RBUTTON_FLAG),
                            lp,
                        );
                        let _ = PostMessageW(Some(entry.source_hwnd), WM_RBUTTONUP, WPARAM(0), lp);
                    }
                    return RightClickDispatchOutcome::CompletedNoCleanupNeeded;
                }
            }
        }

        // Case B: Pinned 3rd-party icon on Shell_TrayWnd (Phase 1b settle -> Phase 2a/2b/2c).
        if entry.source == TrayIconSource::MainTray {
            let _ = wake_shell_tray_invisibly();
            set_shell_tray_hit_testable(true);

            let tray_hwnd = find_explorer_shell_tray_wnd();
            if let Some(tray) = tray_hwnd {
                let target_point =
                    self.resolve_main_tray_target_point(&entry, tray, entry.local_center);
                debug!(
                    name = %entry.name,
                    hwnd = format_args!("0x{:X}", tray.0 as isize),
                    ?target_point,
                    settle_ms = OVERFLOW_RMB_SETTLE_DELAY_MS,
                    "Phase 1b: armed Shell_TrayWnd donor (LWA_ALPHA=1, HWND_TOPMOST); awaiting settle timer"
                );
                return RightClickDispatchOutcome::AlignedAwaitingSettle {
                    donor_kind: RmbDonorKind::MainTray,
                    donor_hwnd_raw: tray.0 as isize,
                    local_center: entry.local_center,
                    target_point,
                };
            }
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
            return RightClickDispatchOutcome::Failed;
        }

        // Case C: Overflow icon hosted inside TopLevelWindowForOverflowXamlIsland / NotifyIconOverflowWindow.
        // If already open AND live UIA hydration already has the target button with non-zero bounds,
        // align immediately from the live BoundingRectangle and enter the 30ms settle step.
        if let Some(st) = probe_overflow_window_status().filter(|s| s.is_open_and_readable()) {
            let ov_hwnd = HWND(st.hwnd_raw as *mut _);
            let _ = prepare_overflow_donor_invisibly(ov_hwnd, true);
            if let Some((lx, ly)) =
                self.find_live_overflow_target_local_center(&entry, ov_hwnd, st.rect)
            {
                return Self::align_overflow_donor_for_settle(
                    &entry.name,
                    ov_hwnd,
                    cursor_x,
                    cursor_y,
                    lx,
                    ly,
                    "live_uia",
                );
            }
            // Open but not yet hydrated: enter HydrateWait without double-toggling chevron!
            return RightClickDispatchOutcome::AwaitingHydration;
        }

        let _ = wake_shell_tray_invisibly();
        prepare_all_overflow_donors_invisibly(true);
        let invoked = self.try_invoke_native_chevron();
        if !invoked {
            cleanup_overflow_donors_after_rmb(true);
            sleep_shell_tray_after_overflow_wake();
            return RightClickDispatchOutcome::Failed;
        }
        prepare_all_overflow_donors_invisibly(true);
        // Always enter HydrateWait after Chevron.Invoke() so XAML gets real time to hydrate
        // child NotifyItemIcon controls and finish layout (30ms step, up to 6 attempts = 180ms).
        RightClickDispatchOutcome::AwaitingHydration
    }

    /// Phase 1a poll called from `TIMER_OVERFLOW_RMB_STAGE` (`30ms` step, up to 6 attempts = `180ms`):
    /// verifies `TopLevelWindowForOverflowXamlIsland` is visible with non-zero `RECT` AND that the
    /// target `NotifyItemIcon` exists in live UIA with a non-zero `BoundingRectangle`.
    pub fn dispatch_right_click_hydrate_poll(
        &mut self,
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        is_final_attempt: bool,
    ) -> RightClickDispatchOutcome {
        let Some(entry) = self
            .active_rmb_entry
            .clone()
            .or_else(|| self.fallback_entries.get(index).cloned())
        else {
            cleanup_overflow_donors_after_rmb(true);
            sleep_shell_tray_after_overflow_wake();
            return RightClickDispatchOutcome::Failed;
        };

        prepare_all_overflow_donors_invisibly(true);
        if let Some(st) = probe_overflow_window_status().filter(|s| s.is_open_and_readable()) {
            let ov_hwnd = HWND(st.hwnd_raw as *mut _);
            let _ = prepare_overflow_donor_invisibly(ov_hwnd, true);
            if let Some((lx, ly)) =
                self.find_live_overflow_target_local_center(&entry, ov_hwnd, st.rect)
            {
                return Self::align_overflow_donor_for_settle(
                    &entry.name,
                    ov_hwnd,
                    cursor_x,
                    cursor_y,
                    lx,
                    ly,
                    "live_uia",
                );
            }
        }

        if !is_final_attempt {
            return RightClickDispatchOutcome::AwaitingHydration;
        }

        // Final-attempt fallback after 180ms: use cached local_center if the donor window exists
        // and matches known geometry, still running the full settle + 2a/2b/2c sequence.
        if let Some(ov_hwnd) = find_visible_native_overflow_hwnd()
            .or_else(|| find_all_overflow_hwnds().into_iter().next())
        {
            if let Some((lx, ly)) = entry.local_center {
                if entry.source_win_size.0 > 32 && entry.source_win_size.1 > 32 {
                    return Self::align_overflow_donor_for_settle(
                        &entry.name,
                        ov_hwnd,
                        cursor_x,
                        cursor_y,
                        lx,
                        ly,
                        "cached_fallback",
                    );
                }
            }
        }

        // Last-resort keyboard context menu fallback (`SetFocus` + `VK_APPS`).
        let pre_inject_fg_raw = unsafe { GetForegroundWindow() }.0 as isize;
        if unsafe { entry.element.SetFocus().is_ok() } {
            send_key_tap(VK_APPS);
            return RightClickDispatchOutcome::RightUpCompleted {
                donor_kind: RmbDonorKind::Overflow,
                restore_cursor: None,
                pre_inject_fg_raw,
            };
        }

        cleanup_overflow_donors_after_rmb(true);
        sleep_shell_tray_after_overflow_wake();
        RightClickDispatchOutcome::Failed
    }

    /// Phase 2a (Pointer Wake): verifies `WindowFromPoint` (`matched_donor == true`, engaging
    /// the `2×2` `SetWindowRgn` fallback if `WS_EX_NOREDIRECTIONBITMAP` missed) and sends a
    /// `+1px`/`-1px` `MOUSEEVENTF_MOVE` nudge so XAML `InputSite` receives `PointerEntered`/hover
    /// on the target `NotifyItemIcon` `25ms` before `MOUSEEVENTF_RIGHTDOWN`.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_right_click_pointer_wake(
        &mut self,
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        local_center: Option<(i32, i32)>,
        target_point: Option<(i32, i32)>,
    ) -> RightClickDispatchOutcome {
        let Some(entry) = self
            .active_rmb_entry
            .clone()
            .or_else(|| self.fallback_entries.get(index).cloned())
        else {
            return RightClickDispatchOutcome::Failed;
        };

        match donor_kind {
            RmbDonorKind::Overflow => {
                let ov_hwnd = HWND(donor_hwnd_raw as *mut _);
                if ov_hwnd.is_invalid() || !unsafe { IsWindow(Some(ov_hwnd)).as_bool() } {
                    return RightClickDispatchOutcome::Failed;
                }
                let mut probe = probe_window_from_point(cursor_x, cursor_y, ov_hwnd);
                let mut used_rgn_fallback = false;
                if !probe.matched_donor {
                    let ex = unsafe { GetWindowLongPtrW(ov_hwnd, GWL_EXSTYLE) } as u32;
                    let has_noredir = (ex & WS_EX_NOREDIRECTIONBITMAP.0) != 0;
                    if let Some((lx, ly)) = local_center {
                        if has_noredir
                            && apply_overflow_donor_hit_test_rgn_fallback(ov_hwnd, lx, ly)
                        {
                            used_rgn_fallback = true;
                        } else {
                            let _ = prepare_overflow_donor_invisibly(ov_hwnd, true);
                            let (nl, nt) =
                                compute_donor_window_origin_for_cursor(cursor_x, cursor_y, lx, ly);
                            unsafe {
                                let _ = SetWindowPos(
                                    ov_hwnd,
                                    Some(HWND_TOPMOST),
                                    nl,
                                    nt,
                                    0,
                                    0,
                                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                                );
                            }
                        }
                        probe = probe_window_from_point(cursor_x, cursor_y, ov_hwnd);
                    }
                }
                debug!(
                    donor_kind = "Overflow",
                    name = %entry.name,
                    cursor = ?(cursor_x, cursor_y),
                    expected_donor = format_args!("0x{:X}", ov_hwnd.0 as isize),
                    hit_hwnd = format_args!("0x{:X}", probe.hwnd_raw),
                    hit_root = format_args!("0x{:X}", probe.root_hwnd_raw),
                    hit_class = %probe.class_name,
                    hit_pid = probe.pid,
                    matched_donor = probe.matched_donor,
                    used_rgn_fallback,
                    "Phase 2a: PointerWake WindowFromPoint check + micro-move"
                );
                let pre_inject_fg_raw = unsafe { GetForegroundWindow() }.0 as isize;
                send_synthetic_pointer_wake_in_place();
                RightClickDispatchOutcome::PointerWakeSent {
                    donor_kind: RmbDonorKind::Overflow,
                    donor_hwnd_raw,
                    restore_cursor: None,
                    pre_inject_fg_raw,
                }
            }
            RmbDonorKind::MainTray => self.dispatch_right_click_main_tray_atomic(
                index,
                cursor_x,
                cursor_y,
                donor_hwnd_raw,
                local_center,
                target_point,
            ),
        }
    }

    /// Atomic Phase 2 for `MainTray` (`Shell_TrayWnd`):
    /// 1. Ensures `Shell_TrayWnd` is hit-testable (`LWA_ALPHA = 1`, no `WS_EX_TRANSPARENT`,
    ///    `HWND_TOPMOST`) and verifies `WindowFromPoint(target)` hits `Shell_TrayWnd`/`TrayNotifyWnd`.
    /// 2. Reads the live cursor position `orig = GetCursorPos()` right before injection so slight
    ///    user movement during the `20ms` settle is preserved.
    /// 3. Dispatches `[MOVE_ABS(target), RIGHTDOWN, RIGHTUP, MOVE_ABS(orig)]` in one atomic
    ///    `SendInput` call tagged with `AURABAR_SYNTHETIC_INPUT_TAG`, plus a control `SetCursorPos(orig)`.
    /// 4. Transitions straight to `RightUpCompleted` (immediate click-through release + Phase 3 cleanup).
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_right_click_main_tray_atomic(
        &mut self,
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_hwnd_raw: isize,
        local_center: Option<(i32, i32)>,
        target_point: Option<(i32, i32)>,
    ) -> RightClickDispatchOutcome {
        let Some(entry) = self
            .active_rmb_entry
            .clone()
            .or_else(|| self.fallback_entries.get(index).cloned())
        else {
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
            return RightClickDispatchOutcome::Failed;
        };

        set_shell_tray_hit_testable(true);
        let tray_hwnd = if donor_hwnd_raw != 0 {
            Some(HWND(donor_hwnd_raw as *mut _))
        } else {
            find_explorer_shell_tray_wnd()
        }
        .filter(|h| !h.is_invalid() && unsafe { IsWindow(Some(*h)).as_bool() });

        let Some(tray) = tray_hwnd else {
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
            return RightClickDispatchOutcome::Failed;
        };
        let resolved_target = target_point
            .or_else(|| self.resolve_main_tray_target_point(&entry, tray, local_center));
        let Some((tx, ty)) = resolved_target else {
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
            return RightClickDispatchOutcome::Failed;
        };

        let mut probe = probe_window_from_point(tx, ty, tray);
        if !probe.matched_donor {
            set_shell_tray_hit_testable(true);
            probe = probe_window_from_point(tx, ty, tray);
        }

        let mut orig_pt = POINT {
            x: cursor_x,
            y: cursor_y,
        };
        let _ = unsafe { GetCursorPos(&mut orig_pt) };
        let orig = (orig_pt.x, orig_pt.y);

        let pre_inject_fg_raw = unsafe { GetForegroundWindow() }.0 as isize;
        send_atomic_main_tray_rmb((tx, ty), orig);

        debug!(
            donor_kind = "MainTray",
            name = %entry.name,
            target = ?(tx, ty),
            orig_cursor = ?orig,
            expected_donor = format_args!("0x{:X}", tray.0 as isize),
            hit_hwnd = format_args!("0x{:X}", probe.hwnd_raw),
            hit_root = format_args!("0x{:X}", probe.root_hwnd_raw),
            hit_class = %probe.class_name,
            hit_pid = probe.pid,
            matched_donor = probe.matched_donor,
            cleanup_delay_ms = OVERFLOW_DONOR_CLEANUP_DELAY_MS,
            guard_timeout_ms = OVERFLOW_MENU_GUARD_TIMEOUT_MS,
            "Phase 2 (MainTray atomic): sent 4-event SendInput batch + SetCursorPos(orig); entering Phase 3"
        );

        RightClickDispatchOutcome::RightUpCompleted {
            donor_kind: RmbDonorKind::MainTray,
            restore_cursor: None,
            pre_inject_fg_raw,
        }
    }

    /// Phase 2b (RightDown): sends ONLY `MOUSEEVENTF_RIGHTDOWN` after the `25ms` pointer wake.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_right_click_right_down(
        &self,
        index: usize,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    ) -> RightClickDispatchOutcome {
        let name = self
            .active_rmb_entry
            .as_ref()
            .or_else(|| self.fallback_entries.get(index))
            .map_or("<unknown>", |e| e.name.as_str());
        send_synthetic_right_down();
        debug!(
            ?donor_kind,
            name = %name,
            donor_hwnd = format_args!("0x{donor_hwnd_raw:X}"),
            hold_ms = OVERFLOW_RMB_RIGHT_HOLD_DELAY_MS,
            "Phase 2b: sent MOUSEEVENTF_RIGHTDOWN; awaiting right-hold timer"
        );
        RightClickDispatchOutcome::RightDownSent {
            donor_kind,
            donor_hwnd_raw,
            restore_cursor,
            pre_inject_fg_raw,
        }
    }

    /// Phase 2c (RightUp): sends ONLY `MOUSEEVENTF_RIGHTUP` after the `25ms` right-hold pause,
    /// and for `MainTray` immediately restores the cursor to the clicked grid tile so menus open
    /// cleanly beside the clicked icon.
    pub fn dispatch_right_click_right_up(
        &self,
        index: usize,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    ) -> RightClickDispatchOutcome {
        let name = self
            .active_rmb_entry
            .as_ref()
            .or_else(|| self.fallback_entries.get(index))
            .map_or("<unknown>", |e| e.name.as_str());
        send_synthetic_right_up();
        if donor_kind == RmbDonorKind::MainTray {
            if let Some((rx, ry)) = restore_cursor {
                unsafe {
                    let _ = SetCursorPos(rx, ry);
                }
            }
        }
        debug!(
            ?donor_kind,
            name = %name,
            donor_hwnd = format_args!("0x{donor_hwnd_raw:X}"),
            ?restore_cursor,
            cleanup_delay_ms = OVERFLOW_DONOR_CLEANUP_DELAY_MS,
            guard_timeout_ms = OVERFLOW_MENU_GUARD_TIMEOUT_MS,
            "Phase 2c: sent MOUSEEVENTF_RIGHTUP; arming Phase 3 cleanup and guard timers"
        );
        RightClickDispatchOutcome::RightUpCompleted {
            donor_kind,
            restore_cursor,
            pre_inject_fg_raw,
        }
    }

    /// Invokes a previously collected fallback tray icon (`left` click directly; `right` click
    /// delegates to the fast targeted dispatcher).
    pub fn invoke_fallback_icon(&mut self, index: usize, right_click: bool) -> bool {
        if right_click {
            let mut pt = POINT::default();
            let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) };
            return !matches!(
                self.dispatch_right_click_start(index, pt.x, pt.y),
                RightClickDispatchOutcome::Failed
            );
        }
        let Some(entry) = self.fallback_entries.get(index).cloned() else {
            return false;
        };
        if invoke_uia_element(&entry.element) {
            return true;
        }
        if entry.source == TrayIconSource::MainTray && is_taskbar_hidden() {
            let _probe = NativeTaskbarGuard::enter_native_tray_probe();
            let mut invoked = false;
            if let (Some(uia), Some(tray_hwnd)) =
                (self.ensure_uia(), find_explorer_shell_tray_wnd())
            {
                if !tray_hwnd.is_invalid() {
                    if !unsafe { IsWindowVisible(tray_hwnd).as_bool() } {
                        let _ = wake_shell_tray_invisibly();
                    }
                    let lookup_name = if entry.is_unnamed { "" } else { entry.name.as_str() };
                    if let Some(el) =
                        find_target_icon_in_hwnd(&uia, tray_hwnd, lookup_name, &entry.automation_id)
                    {
                        invoked = invoke_uia_element(&el);
                    }
                }
            }
            sleep_shell_tray_after_overflow_wake();
            return invoked;
        }
        false
    }

    /// Tries to activate a pinned `NotifyItemIcon` in `Shell_TrayWnd` via UIA `Invoke` /
    /// `DoDefaultAction` (with a fresh lookup fallback if the cached UIA element became stale).
    pub fn invoke_pinned_icon_uia(&mut self, index: usize) -> bool {
        let Some(entry) = self.pinned_entries.get(index).cloned() else {
            return false;
        };
        if let Some(method) = invoke_uia_element_with_method(&entry.element) {
            debug!(
                index,
                name = %entry.name,
                method,
                "Activated pinned tray icon via cached UIA element"
            );
            return true;
        }
        if !entry.is_unnamed {
            if let (Some(uia), Some(tray_hwnd)) =
                (self.ensure_uia(), find_explorer_shell_tray_wnd())
            {
                if !tray_hwnd.is_invalid() {
                    if let Some(el) =
                        find_target_icon_in_hwnd(&uia, tray_hwnd, &entry.name, &entry.automation_id)
                    {
                        if let Some(method) = invoke_uia_element_with_method(&el) {
                            debug!(
                                index,
                                name = %entry.name,
                                method,
                                "Activated pinned tray icon via refreshed Shell_TrayWnd UIA lookup"
                            );
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Activates an arbitrary Explorer UIA tray entry via left-click (UIA `Invoke` /
    /// `DoDefaultAction`, refreshed lookup, and atomic `Shell_TrayWnd` LMB passthrough for `MainTray`).
    pub fn invoke_entry_left_click(
        &mut self,
        entry: &OverflowIconEntry,
        orig_cursor: (i32, i32),
    ) -> bool {
        if invoke_uia_element(&entry.element) {
            return true;
        }
        let lookup_name = if entry.is_unnamed {
            ""
        } else {
            entry.name.as_str()
        };
        if entry.source == TrayIconSource::MainTray {
            if let (Some(uia), Some(tray_hwnd)) =
                (self.ensure_uia(), find_explorer_shell_tray_wnd())
            {
                if !tray_hwnd.is_invalid() {
                    if let Some(el) =
                        find_target_icon_in_hwnd(&uia, tray_hwnd, lookup_name, &entry.automation_id)
                    {
                        if invoke_uia_element(&el) {
                            return true;
                        }
                    }
                }
            }
            return self.execute_main_tray_left_click_passthrough_for_entry(entry, orig_cursor);
        }

        let _probe = NativeTaskbarGuard::enter_native_tray_probe();
        let _ = wake_shell_tray_invisibly();
        prepare_all_overflow_donors_invisibly(false);
        let _ = self.ensure_overflow_invoked_if_closed();
        prepare_all_overflow_donors_invisibly(false);
        let mut invoked = false;
        if let Some(uia) = self.ensure_uia() {
            for ov_hwnd in find_all_overflow_hwnds() {
                if let Some(el) =
                    find_target_icon_in_hwnd(&uia, ov_hwnd, lookup_name, &entry.automation_id)
                {
                    if invoke_uia_element(&el) {
                        invoked = true;
                        break;
                    }
                }
            }
        }
        dismiss_and_hide_all_overflow_donors();
        sleep_shell_tray_after_overflow_wake();
        invoked
    }

    /// Atomic LMB passthrough into `Shell_TrayWnd` for a pinned `MainTray` entry.
    fn execute_main_tray_left_click_passthrough_for_entry(
        &mut self,
        entry: &OverflowIconEntry,
        orig_cursor: (i32, i32),
    ) -> bool {
        let _ = wake_shell_tray_invisibly();
        set_shell_tray_hit_testable(true);

        let tray_hwnd = find_explorer_shell_tray_wnd()
            .filter(|h| !h.is_invalid() && unsafe { IsWindow(Some(*h)).as_bool() });
        let Some(tray) = tray_hwnd else {
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
            return false;
        };

        let target = self.resolve_main_tray_target_point(entry, tray, entry.local_center);
        let Some((tx, ty)) = target else {
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
            return false;
        };

        let probe = probe_window_from_point(tx, ty, tray);
        debug!(
            name = %entry.name,
            target = ?(tx, ty),
            expected_donor = format_args!("0x{:X}", tray.0 as isize),
            hit_hwnd = format_args!("0x{:X}", probe.hwnd_raw),
            hit_root = format_args!("0x{:X}", probe.root_hwnd_raw),
            hit_class = %probe.class_name,
            matched_donor = probe.matched_donor,
            "Pinned icon atomic LMB passthrough into Shell_TrayWnd"
        );

        unsafe {
            let _ = SetCursorPos(tx, ty);
        }
        send_synthetic_left_click();
        unsafe {
            let _ = SetCursorPos(orig_cursor.0, orig_cursor.1);
        }

        set_shell_tray_hit_testable(false);
        sleep_shell_tray_after_overflow_wake();
        dismiss_explorer_tooltips();
        true
    }

    /// Atomic LMB passthrough into `Shell_TrayWnd` for pinned tray icons whose UIA element does
    /// not support `Invoke` / `DoDefaultAction`:
    /// prepares `Shell_TrayWnd` (`LWA_ALPHA = 1`, hit-testable), verifies `WindowFromPoint`,
    /// moves cursor to the target `NotifyItemIcon`, sends `LEFTDOWN`/`LEFTUP` tagged with
    /// `AURABAR_SYNTHETIC_INPUT_TAG`, restores cursor and `alpha = 0`, and dismisses tooltips.
    ///
    /// Caller must temporarily toggle `WS_EX_TRANSPARENT` + `HWND_NOTOPMOST` on the right segment
    /// around this call so `ZBID_UIACCESS` never intercepts the click.
    pub fn execute_pinned_left_click_passthrough(
        &mut self,
        index: usize,
        orig_cursor: (i32, i32),
    ) -> bool {
        let Some(entry) = self.pinned_entries.get(index).cloned() else {
            return false;
        };
        self.execute_main_tray_left_click_passthrough_for_entry(&entry, orig_cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_reg(
        subkey: &str,
        exe: &str,
        tooltip: &str,
        guid: Option<&str>,
        snapshot: Option<Vec<u8>>,
    ) -> NotifyIconRegEntry {
        NotifyIconRegEntry {
            subkey: subkey.to_string(),
            executable_path: exe.to_string(),
            resolved_exe_path: exe.to_string(),
            initial_tooltip: tooltip.to_string(),
            icon_guid: guid.map(|s| s.to_ascii_uppercase()),
            uid: None,
            is_promoted: None,
            publisher: None,
            icon_snapshot: snapshot,
        }
    }

    fn make_proc(
        pid: u32,
        exe: &str,
        desc: Option<&str>,
        prod: Option<&str>,
    ) -> RunningProcessInfo {
        RunningProcessInfo {
            pid,
            exe_path: exe.to_string(),
            norm_exe_path: normalize_exe_path(exe),
            exe_stem: display_name_from_path(exe).to_lowercase(),
            file_description: desc.map(str::to_string),
            product_name: prod.map(str::to_string),
        }
    }

    #[test]
    fn chevron_and_notify_icon_classifiers() {
        assert_eq!(
            chevron_uia_match_priority("SystemTray.ChevronIconView", "", "", false),
            Some(1)
        );
        assert_eq!(
            chevron_uia_match_priority("SIBTrayButton", "1502", "Отображать скрытые значки", true),
            Some(2)
        );
        assert_eq!(
            chevron_uia_match_priority("", "ChevronButton", "", true),
            Some(2)
        );
        assert_eq!(
            chevron_uia_match_priority("", "SystemTrayIcon", "Show hidden icons", true),
            Some(2)
        );
        assert_eq!(
            chevron_uia_match_priority("", "", "Отображать скрытые значки", true),
            Some(3)
        );
        assert_eq!(
            chevron_uia_match_priority("", "SystemTrayIcon", "Overflow", true),
            Some(4)
        );
        // Must not treat third-party NotifyIconView or built-in system buttons as chevron.
        assert!(!is_chevron_uia_candidate(
            "SystemTray.NotifyIconView",
            "SystemTrayIcon",
            "Discord",
            true
        ));
        assert!(!is_chevron_uia_candidate(
            "SystemTray.OmniButton",
            "SystemTrayIcon",
            "Динамики: 50%",
            true
        ));

        assert_eq!(classic_chevron_button_priority("SIBTrayButton", 1502, ""), Some(1));
        assert_eq!(classic_chevron_button_priority("Button", 1502, ""), Some(1));
        assert_eq!(
            classic_chevron_button_priority("Button", 0, "Show hidden icons"),
            Some(2)
        );
        assert_eq!(classic_chevron_button_priority("Button", 0, ""), Some(3));
        assert!(!is_classic_chevron_button_candidate("ToolbarWindow32", 0, ""));

        assert!(is_notify_icon_uia_candidate(
            "SystemTray.NotifyIconView",
            "NotifyIcon_1",
            "Discord",
            true
        ));
        assert!(is_notify_icon_uia_candidate(
            "SystemTray.NormalButton",
            "NotifyItemIcon",
            "Telegram Desktop",
            true
        ));
        assert!(!is_notify_icon_uia_candidate(
            "SystemTray.NotifyIconView",
            "SystemTrayIcon",
            "Telegram Desktop",
            true
        ));
        assert!(is_notify_icon_uia_candidate_in_context(
            "",
            "",
            "Steam",
            true,
            TrayScanContext::TrayToolbar
        ));
        assert!(is_notify_icon_uia_candidate_in_context(
            "",
            "",
            "Soundpad",
            true,
            TrayScanContext::OverflowWindow
        ));
        assert!(!is_notify_icon_uia_candidate_in_context(
            "",
            "",
            "Динамики: 50%",
            true,
            TrayScanContext::TrayToolbar
        ));
        assert!(!is_notify_icon_uia_candidate_in_context(
            "",
            "",
            "ENG",
            true,
            TrayScanContext::TrayToolbar
        ));
        assert!(!is_notify_icon_uia_candidate(
            "SystemTray.ChevronIconView",
            "",
            "Show hidden icons",
            true
        ));
        assert!(!is_notify_icon_uia_candidate(
            "SystemTray.NotifyIconView",
            "ControlCenterButton",
            "Network",
            true
        ));
        assert!(!is_notify_icon_uia_candidate(
            "SystemTray.NotifyIconView",
            "NotifyIcon_2",
            "   ",
            true
        ));
    }

    #[test]
    fn duplicate_filter_rejects_system_items_and_ignore_list_and_keeps_third_party() {
        let ignore = vec!["HiddenDemo".to_string(), "  custom app  ".to_string()];

        // Must reject built-in system duplicates.
        for sys_name in [
            "Динамики (USB): 18%",
            "Speakers: 50%",
            "Наушники (AirPods): без звука",
            "Сеть: Доступ к Интернету",
            "Ethernet: Нет доступа к Интернету",
            "Центр уведомлений",
            "Индикатор ввода",
            "Системные часы",
            "Show hidden icons",
            "Notification Chevron",
            "Звук: 42%",
            "Battery: 80% remaining",
        ] {
            assert!(
                should_filter_overflow_item("SystemTray.NotifyIconView", "SystemTrayIcon", sys_name, None, None, &ignore),
                "Expected system item to be filtered: {sys_name}"
            );
        }

        // System GUIDs and binaries.
        assert!(should_filter_overflow_item(
            "SystemTray.NotifyIconView",
            "SystemTrayIcon",
            "System Volume",
            Some("{7820AE73-23E3-4229-82C1-E41CB67D5B9C}"),
            Some("C:\\Windows\\explorer.exe"),
            &ignore
        ));
        assert!(should_filter_overflow_item(
            "SystemTray.NotifyIconView",
            "SystemTrayIcon",
            "NetStatus",
            Some("{7820AE74-23E3-4229-82C1-E41CB67D5B9C}"),
            None,
            &ignore
        ));
        assert!(should_filter_overflow_item(
            "SystemTray.NotifyIconView",
            "SystemTrayIcon",
            "Mixer",
            None,
            Some("C:\\Windows\\System32\\SndVol.exe"),
            &ignore
        ));
        assert!(should_filter_overflow_item(
            "SystemTray.NotifyIconView",
            "SystemTrayIcon",
            "AudioObj",
            None,
            Some("C:\\Windows\\System32\\SndVolSSO.dll"),
            &ignore
        ));

        // User ignore patterns.
        assert!(should_filter_overflow_item(
            "SystemTray.NotifyIconView",
            "NotifyIcon_9",
            "My HiddenDemo Tray",
            None,
            None,
            &ignore
        ));
        assert!(should_filter_overflow_item(
            "SystemTray.NotifyIconView",
            "NotifyIcon_10",
            "Custom App v2",
            None,
            None,
            &ignore
        ));

        // Must KEEP third-party apps, Windows Security, OneDrive, Copilot, VPN, NVIDIA.
        for (aid, app_name, guid, exe) in [
            ("Microsoft.Copilot", "Copilot", None, Some("C:\\Program Files (x86)\\Microsoft\\Copilot\\Application\\copilotapp.exe")),
            ("NotifyIcon_1", "Antigravity", None, Some("C:\\Users\\alexi\\AppData\\Local\\Programs\\antigravity\\Antigravity.exe")),
            (
                "NotifyItemIcon",
                "Безопасность Windows - Рекомендуются действия",
                Some("{BA82E2DC-F405-47AD-B032-CF0FAA0E3933}"),
                Some("C:\\Windows\\System32\\SecurityHealthSystray.exe"),
            ),
            ("NotifyIcon_2", "OneDrive - Личная", None, Some("C:\\Users\\alexi\\AppData\\Local\\Microsoft\\OneDrive\\OneDrive.exe")),
            ("NotifyIcon_3", "360 Total Security (бесплатный)", None, Some("C:\\Program Files (x86)\\360\\Total Security\\safemon\\QHSafeTray.exe")),
            ("NotifyIcon_4", "AmneziaVPN", None, Some("C:\\Program Files\\AmneziaVPN\\AmneziaVPN.exe")),
            ("NotifyIcon_5", "RivaTunerStatisticsServer", None, Some("D:\\Apps\\RivaTuner Statistics Server\\RTSS.exe")),
            ("NotifyIcon_6", "RivaTunerStatisticsServer v7.3.4.27560", None, Some("D:\\Apps\\RivaTuner Statistics Server\\RTSS.exe")),
            ("NotifyIcon_7", "Opera", None, Some("C:\\Users\\alexi\\AppData\\Local\\Programs\\Opera\\assistant\\browser_assistant.exe")),
            ("NotifyIcon_8", "NVIDIA", None, Some("C:\\Program Files\\NVIDIA Corporation\\NvContainer\\nvcontainer.exe")),
            ("NotifyIcon_9", "Настройки NVIDIA", None, Some("C:\\Program Files\\NVIDIA Corporation\\NvContainer\\nvcontainer.exe")),
            ("NotifyIcon_10", "Lesta Game Center", None, Some("D:\\Apps\\Lesta\\GameCenter\\lgc.exe")),
            ("NotifyIcon_11", "Soundpad", None, Some("C:\\Program Files\\Soundpad\\Soundpad.exe")),
        ] {
            assert!(
                !should_filter_overflow_item("SystemTray.NotifyIconView", aid, app_name, guid, exe, &ignore),
                "Expected third-party item to PASS filter: {app_name}"
            );
        }
    }

    #[test]
    fn notify_icon_path_expansion_and_matching() {
        let expanded = expand_known_folder_prefix_with(
            "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\SecurityHealthSystray.exe",
            |g| match g {
                "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}" => Some("C:\\Windows\\System32".to_string()),
                _ => None,
            },
        );
        assert_eq!(expanded, "C:\\Windows\\System32\\SecurityHealthSystray.exe");
        assert!(parse_guid_braced("{7820AE73-23E3-4229-82C1-E41CB67D5B9C}").is_some());
        assert!(parse_guid_braced("not-a-guid").is_none());

        let entries = vec![
            make_reg(
                "315930015491280555",
                "C:\\Users\\alexi\\AppData\\Local\\Programs\\antigravity\\Antigravity.exe",
                "",
                None,
                Some(vec![1]),
            ),
            make_reg(
                "8611180149835005737",
                "C:\\Users\\alexi\\AppData\\Local\\Programs\\Opera\\assistant\\browser_assistant.exe",
                "Opera",
                None,
                Some(vec![2]),
            ),
            make_reg(
                "13984970078229782322",
                "D:\\Apps\\Lesta\\GameCenter\\lgc.exe",
                "Lesta Game Center",
                None,
                Some(vec![3]),
            ),
            make_reg(
                "6747211892116600513",
                "D:\\Apps\\RivaTuner Statistics Server\\RTSS.exe",
                "RivaTunerStatisticsServer v7.3.4.27560",
                None,
                Some(vec![4]),
            ),
            make_reg(
                "15114142647540495822",
                "C:\\Program Files (x86)\\360\\Total Security\\safemon\\QHSafeTray.exe",
                "360 Total Security (бесплатный)\nВерсия программы: 11.0.0.1208",
                None,
                Some(vec![5]),
            ),
            make_reg(
                "460342865218755646",
                "C:\\Program Files\\AmneziaVPN\\AmneziaVPN.exe",
                "",
                None,
                Some(vec![6]),
            ),
            make_reg(
                "477649576360560044",
                "C:\\Users\\alexi\\AppData\\Local\\Microsoft\\OneDrive\\OneDrive.exe",
                "OneDrive\nВход не выполнен",
                None,
                Some(vec![7]),
            ),
            make_reg(
                "9526236487214481755",
                "C:\\Program Files\\NVIDIA Corporation\\NvContainer\\nvcontainer.exe",
                "Настройки NVIDIA",
                None,
                Some(vec![8]),
            ),
            make_reg(
                "8193960989941784327",
                "C:\\Windows\\System32\\DriverStore\\FileRepository\\nv\\NVDisplay.Container.exe",
                "Настройки NVIDIA",
                None,
                Some(vec![9]),
            ),
            make_reg(
                "17137986500600233446",
                "C:\\Program Files\\WindowsApps\\Microsoft.MicrosoftOfficeHub\\M365Copilot.exe",
                "",
                Some("{B8F3F6B2-4A1D-4E2C-9F3A-1B2C3D4E5F60}"),
                Some(vec![10]),
            ),
            make_reg(
                "9646206953345751131",
                "C:\\Program Files (x86)\\Microsoft\\Copilot\\Application\\copilotapp.exe",
                "",
                None,
                Some(vec![11]),
            ),
            make_reg(
                "1066249577616857360",
                "C:\\Windows\\System32\\SecurityHealthSystray.exe",
                "",
                Some("{BA82E2DC-F405-47AD-B032-CF0FAA0E3933}"),
                Some(vec![12]),
            ),
            // System volume entry must never match anything.
            make_reg(
                "361165493040642688",
                "C:\\Windows\\explorer.exe",
                "",
                Some("{7820AE73-23E3-4229-82C1-E41CB67D5B9C}"),
                None,
            ),
        ];

        let running = vec![
            make_proc(
                100,
                "C:\\Program Files (x86)\\Microsoft\\Copilot\\Application\\copilotapp.exe",
                Some("Copilot"),
                Some("Copilot"),
            ),
            make_proc(
                101,
                "C:\\Program Files\\NVIDIA Corporation\\NvContainer\\nvcontainer.exe",
                None,
                None,
            ),
            make_proc(
                102,
                "C:\\Users\\alexi\\AppData\\Local\\Programs\\Opera\\assistant\\browser_assistant.exe",
                Some("Opera Browser Assistant"),
                Some("Opera Browser Assistant"),
            ),
        ];

        let cases = [
            ("Antigravity", "", "315930015491280555"),
            ("Opera", "", "8611180149835005737"),
            ("Lesta Game Center", "", "13984970078229782322"),
            ("RivaTunerStatisticsServer v7.3.4.27560", "", "6747211892116600513"),
            ("360 Total Security (бесплатный)", "", "15114142647540495822"),
            ("AmneziaVPN", "", "460342865218755646"),
            ("OneDrive - Личная", "", "477649576360560044"),
            ("Настройки NVIDIA", "", "9526236487214481755"), // prefers running nvcontainer.exe
            ("Copilot", "", "9646206953345751131"), // prefers running copilotapp.exe
            ("Безопасность Windows - Рекомендуются действия", "", "1066249577616857360"),
        ];

        for (uia_name, aid, expected_subkey) in cases {
            let matched = match_notify_icon_entry(uia_name, aid, &entries, &running, |_| true)
                .unwrap_or_else(|| panic!("Expected match for {uia_name}"));
            assert_eq!(matched.subkey, expected_subkey, "Wrong match for {uia_name}");
        }

        // System volume GUID must never be returned.
        assert!(match_notify_icon_entry(
            "Динамики (USB): 18%",
            "{7820AE73-23E3-4229-82C1-E41CB67D5B9C}",
            &entries,
            &running,
            |_| true
        )
        .is_none());
    }

    #[test]
    fn overflow_reposition_centers_above_chevron_and_clamps() {
        let mon = RectPx::new(0, 0, 1920, 1080);
        let ov = RectPx::new(100, 100, 300, 220); // 200x120
        let placed = compute_overflow_reposition_rect(ov, mon, 1750, 1026, 1.0);
        assert_eq!(placed.width(), 200);
        assert_eq!(placed.height(), 120);
        assert_eq!(placed.left, 1650);
        assert_eq!(placed.bottom, 1018);

        // Near right edge on negative-origin secondary monitor
        let sec = RectPx::new(-1920, 0, 0, 1080);
        let clamped = compute_overflow_reposition_rect(ov, sec, -20, 1026, 1.0);
        assert_eq!(clamped.right, -6);
        assert_eq!(clamped.left, -206);
        assert_eq!(clamped.bottom, 1018);
    }

    #[test]
    fn no_blind_chevron_invoke_when_overflow_open_or_already_invoked() {
        let open = OverflowWindowStatus {
            hwnd_raw: 0x100,
            visible: true,
            cloaked: false,
            rect: RectPx::new(1400, 800, 1600, 960),
        };
        let hidden = OverflowWindowStatus {
            visible: false,
            ..open
        };
        let cloaked = OverflowWindowStatus {
            cloaked: true,
            ..open
        };
        let tiny = OverflowWindowStatus {
            rect: RectPx::new(0, 0, 16, 16),
            ..open
        };

        assert!(!should_invoke_chevron_to_open(Some(open), false));
        assert!(!should_invoke_chevron_to_open(Some(open), true));
        assert!(!should_invoke_chevron_to_open(Some(hidden), true));
        assert!(!should_invoke_chevron_to_open(None, true));
        assert!(should_invoke_chevron_to_open(None, false));
        assert!(should_invoke_chevron_to_open(Some(hidden), false));
        assert!(should_invoke_chevron_to_open(Some(cloaked), false));
        assert!(should_invoke_chevron_to_open(Some(tiny), false));
    }

    #[test]
    fn merge_deduplication_and_empty_overflow_truncation_guard() {
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct MockIcon {
            name: &'static str,
            aid: &'static str,
            src: TrayIconSource,
            has_snap: bool,
            has_exe: bool,
        }

        let overflow = vec![
            MockIcon {
                name: "Antigravity",
                aid: "SystemTrayIcon",
                src: TrayIconSource::Overflow,
                has_snap: false,
                has_exe: false,
            },
            MockIcon {
                name: "AmneziaVPN",
                aid: "vpn.aid",
                src: TrayIconSource::Overflow,
                has_snap: true,
                has_exe: true,
            },
        ];
        let main_tray = vec![
            // Duplicate by name: keeps Overflow source and backfills snapshot/exe.
            MockIcon {
                name: "antigravity",
                aid: "SystemTrayIcon",
                src: TrayIconSource::MainTray,
                has_snap: true,
                has_exe: true,
            },
            // Duplicate by specific AutomationId.
            MockIcon {
                name: "Amnezia VPN Client",
                aid: "VPN.AID",
                src: TrayIconSource::MainTray,
                has_snap: false,
                has_exe: false,
            },
            // Distinct MainTray pinned icon.
            MockIcon {
                name: "NVIDIA",
                aid: "SystemTrayIcon",
                src: TrayIconSource::MainTray,
                has_snap: true,
                has_exe: true,
            },
        ];

        let merged = merge_and_deduplicate_tray_icons(
            overflow,
            main_tray,
            |i| i.name,
            |i| i.aid,
            |existing, dup| {
                existing.has_snap |= dup.has_snap;
                existing.has_exe |= dup.has_exe;
            },
        );
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].name, "Antigravity");
        assert_eq!(merged[0].src, TrayIconSource::Overflow);
        assert!(merged[0].has_snap && merged[0].has_exe);
        assert_eq!(merged[1].name, "AmneziaVPN");
        assert_eq!(merged[2].name, "NVIDIA");
        assert_eq!(merged[2].src, TrayIconSource::MainTray);

        // Truncation guard decisions.
        assert_eq!(
            decide_snapshot_commit(8, 2, 8, 3, false),
            SnapshotCommitDecision::UseFresh
        );
        assert_eq!(
            decide_snapshot_commit(0, 2, 8, 3, false),
            SnapshotCommitDecision::RetryOverflowScan
        );
        assert_eq!(
            decide_snapshot_commit(0, 2, 8, 0, false),
            SnapshotCommitDecision::KeepPreviousOverflowMerged
        );
        assert_eq!(
            decide_snapshot_commit(0, 2, 8, 0, true),
            SnapshotCommitDecision::UseFresh
        );
        assert_eq!(
            decide_snapshot_commit(0, 2, 0, 0, false),
            SnapshotCommitDecision::UseFresh
        );
    }

    #[test]
    fn donor_window_alignment_and_virtual_desktop_mapping() {
        let win = RectPx::new(1500, 800, 1700, 920);
        let icon = RectPx::new(1540, 820, 1580, 860); // center (1560, 840)
        let (lx, ly) = compute_icon_local_center(win, icon).expect("valid local center");
        assert_eq!((lx, ly), (60, 40));
        assert_eq!(
            compute_donor_window_origin_for_cursor(1200, 950, lx, ly),
            (1140, 910)
        );
        assert_eq!(
            compute_stationary_donor_click_point(win, lx, ly),
            (1560, 840)
        );

        // Negative-origin secondary monitor alignment.
        assert_eq!(
            compute_donor_window_origin_for_cursor(-300, 900, lx, ly),
            (-360, 860)
        );
        assert!(compute_icon_local_center(RectPx::new(0, 0, 0, 0), icon).is_none());

        // Virtual desktop coordinate mapping across multi-monitor span [-1920..1920) x [0..1080).
        let (ax0, ay0) = screen_to_virtual_desktop_abs(-1920, 0, -1920, 0, 3840, 1080);
        assert!((0..=32).contains(&ax0));
        assert!((0..=64).contains(&ay0));
        let (ax_mid, ay_mid) = screen_to_virtual_desktop_abs(0, 540, -1920, 0, 3840, 1080);
        assert!((32750..=32800).contains(&ax_mid));
        assert!((32750..=32800).contains(&ay_mid));
        let (ax_end, ay_end) = screen_to_virtual_desktop_abs(1919, 1079, -1920, 0, 3840, 1080);
        assert!((65500..=65535).contains(&ax_end));
        assert!((65450..=65535).contains(&ay_end));
    }

    #[test]
    fn win11_25h2_notify_item_icon_matcher_and_rejections() {
        // Real Win11 25H2 pinned 3rd-party tray button passes both ShellTrayRoot and OverflowWindow.
        assert!(is_notify_icon_uia_candidate_in_context(
            "SystemTray.NormalButton",
            "NotifyItemIcon",
            "OneDrive - Личная\nВыполнено резервное копирование и синхронизация",
            true,
            TrayScanContext::ShellTrayRoot,
        ));
        assert!(is_notify_icon_uia_candidate_in_context(
            "SystemTray.NormalButton",
            "NotifyItemIcon",
            "360 Total Security (бесплатный)\nВерсия программы: 12.0.0.1241",
            true,
            TrayScanContext::OverflowWindow,
        ));

        // ClassName containing NotifyIcon or NotifyItem passes regardless of exact class suffix.
        assert!(is_notify_icon_uia_candidate_in_context(
            "Custom.NotifyIconButton",
            "",
            "MyTool",
            true,
            TrayScanContext::ShellTrayRoot,
        ));
        assert!(is_notify_icon_uia_candidate_in_context(
            "SystemTray.NotifyItemHost",
            "",
            "MyTool2",
            false,
            TrayScanContext::ShellTrayRoot,
        ));

        // Built-in 25H2 system buttons with AutomationId == "SystemTrayIcon" are hard-rejected.
        for (cls, aid, name) in [
            ("SystemTray.NormalButton", "SystemTrayIcon", "Индикатор ввода"),
            ("SystemTray.NormalButton", "SystemTrayIcon", "Сеть"),
            ("SystemTray.NormalButton", "SystemTrayIcon", "Том Динамики"),
            ("SystemTray.NormalButton", "SystemTrayIcon", "Часы"),
            ("SystemTray.NormalButton", "SystemTrayIcon", "Показать рабочий стол"),
            (
                "SystemTray.NormalButton",
                "SystemTrayIcon",
                "Показать скрытые значки Скрыть",
            ),
            ("SystemTray.NormalButton", "SystemTrayIcon", "SomeLabel"),
            ("SystemTray.NormalButton", "StartButton", "Пуск"),
            ("SystemTray.NormalButton", "SearchButton", "Поиск"),
            ("SystemTray.NormalButton", "TaskViewButton", "Представление задач"),
            ("Taskbar.TaskListButtonAutomationPeer", "AppId", "Google Chrome"),
        ] {
            assert!(
                !is_notify_icon_uia_candidate_in_context(
                    cls,
                    aid,
                    name,
                    true,
                    TrayScanContext::ShellTrayRoot
                ),
                "Expected rejection on ShellTrayRoot: class={cls} aid={aid} name={name}"
            );
            assert!(
                !is_notify_icon_uia_candidate_in_context(
                    cls,
                    aid,
                    name,
                    true,
                    TrayScanContext::OverflowWindow
                ),
                "Expected rejection on OverflowWindow: class={cls} aid={aid} name={name}"
            );
        }

        // Win11 25H2 chevron button still matches priority 2.
        assert_eq!(
            chevron_uia_match_priority(
                "SystemTray.NormalButton",
                "SystemTrayIcon",
                "Показать скрытые значки Скрыть",
                true,
            ),
            Some(2)
        );
    }

    #[test]
    fn all_seven_real_machine_apps_pass_filter_and_merge_without_collapsing() {
        let onedrive = "OneDrive - Личная\nВыполнено резервное копирование и синхронизация";
        let qh360 = "360 Total Security (бесплатный)\nВерсия программы: 12.0.0.1241";
        let antigravity = "Antigravity";
        let defender = "Безопасность Windows - Рекомендуются действия";
        let amnezia = "AmneziaVPN";
        let lesta = "Lesta Game Center";
        let rtss = "RivaTunerStatisticsServer v7.3.4.27560";

        let main_names = [onedrive, qh360];
        let overflow_names = [defender, antigravity, amnezia, lesta, rtss];
        let all_names = [onedrive, qh360, antigravity, defender, amnezia, lesta, rtss];

        for name in main_names {
            assert!(
                is_notify_icon_uia_candidate_in_context(
                    "SystemTray.NormalButton",
                    "NotifyItemIcon",
                    name,
                    true,
                    TrayScanContext::ShellTrayRoot,
                ),
                "MainTray app rejected by matcher: {name}"
            );
        }
        for name in overflow_names {
            assert!(
                is_notify_icon_uia_candidate_in_context(
                    "SystemTray.NormalButton",
                    "NotifyItemIcon",
                    name,
                    true,
                    TrayScanContext::OverflowWindow,
                ),
                "Overflow app rejected by matcher: {name}"
            );
        }
        for name in all_names {
            assert!(
                !should_filter_overflow_item(
                    "SystemTray.NormalButton",
                    "NotifyItemIcon",
                    name,
                    None,
                    None,
                    &[],
                ),
                "App rejected by duplicate/system filter: {name}"
            );
        }

        // Regression test: all 7 sharing AutomationId="NotifyItemIcon" MUST NOT collapse into 1!
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct Entry {
            name: &'static str,
            aid: &'static str,
            src: TrayIconSource,
        }
        let overflow_entries: Vec<Entry> = overflow_names
            .iter()
            .map(|&name| Entry {
                name,
                aid: "NotifyItemIcon",
                src: TrayIconSource::Overflow,
            })
            .collect();
        let mut main_entries: Vec<Entry> = main_names
            .iter()
            .map(|&name| Entry {
                name,
                aid: "NotifyItemIcon",
                src: TrayIconSource::MainTray,
            })
            .collect();
        // Also add a true duplicate by name to confirm deduplication still works.
        main_entries.push(Entry {
            name: "AmneziaVPN",
            aid: "NotifyItemIcon",
            src: TrayIconSource::MainTray,
        });

        let merged = merge_and_deduplicate_tray_icons(
            overflow_entries,
            main_entries,
            |e| e.name,
            |e| e.aid,
            |_, _| {},
        );
        assert_eq!(merged.len(), 7, "Expected all 7 distinct tray icons, got: {merged:?}");
        for expected in all_names {
            assert!(
                merged.iter().any(|e| e.name == expected),
                "Missing icon after merge: {expected}"
            );
        }

        // Verify NotifyIconSettings registry matching for all 7 exact names.
        let reg_entries = vec![
            make_reg("1", "C:\\Users\\alexi\\AppData\\Local\\Microsoft\\OneDrive\\OneDrive.exe", "OneDrive\nВход не выполнен", None, Some(vec![1])),
            make_reg("2", "C:\\Program Files (x86)\\360\\Total Security\\safemon\\QHSafeTray.exe", "360 Total Security (бесплатный)\nВерсия программы: 11.0.0.1208", None, Some(vec![2])),
            make_reg("3", "C:\\Users\\alexi\\AppData\\Local\\Programs\\antigravity\\Antigravity.exe", "", None, Some(vec![3])),
            make_reg("4", "C:\\Windows\\System32\\SecurityHealthSystray.exe", "", Some("{BA82E2DC-F405-47AD-B032-CF0FAA0E3933}"), Some(vec![4])),
            make_reg("5", "C:\\Program Files\\AmneziaVPN\\AmneziaVPN.exe", "", None, Some(vec![5])),
            make_reg("6", "D:\\Apps\\Lesta\\GameCenter\\lgc.exe", "Lesta Game Center", None, Some(vec![6])),
            make_reg("7", "D:\\Apps\\RivaTuner Statistics Server\\RTSS.exe", "RivaTunerStatisticsServer v7.3.4.27560", None, Some(vec![7])),
        ];
        for (name, expected_subkey) in [
            (onedrive, "1"),
            (qh360, "2"),
            (antigravity, "3"),
            (defender, "4"),
            (amnezia, "5"),
            (lesta, "6"),
            (rtss, "7"),
        ] {
            let matched = match_notify_icon_entry(name, "NotifyItemIcon", &reg_entries, &[], |_| true)
                .unwrap_or_else(|| panic!("Expected registry match for {name}"));
            assert_eq!(matched.subkey, expected_subkey, "Wrong registry match for {name}");
        }
    }

    #[test]
    fn partial_overflow_hydration_retry_policy() {
        assert!(should_retry_partial_overflow_hydration(0, 0, None, 4));
        assert!(should_retry_partial_overflow_hydration(1, 0, None, 4));
        assert!(!should_retry_partial_overflow_hydration(1, 0, Some(1), 3));
        assert!(should_retry_partial_overflow_hydration(2, 5, Some(1), 3));
        assert!(!should_retry_partial_overflow_hydration(5, 5, Some(2), 2));
        assert!(!should_retry_partial_overflow_hydration(0, 5, Some(0), 0));
    }

    #[test]
    fn empty_name_notify_item_icons_pass_filter_and_get_unique_keys() {
        // Real Win11 25H2 dump: Antigravity and AmneziaVPN have AutomationId="NotifyItemIcon" and Name="".
        assert!(is_notify_icon_uia_candidate_in_context(
            "SystemTray.NormalButton",
            "NotifyItemIcon",
            "",
            true,
            TrayScanContext::OverflowWindow,
        ));
        assert!(is_notify_icon_uia_candidate_in_context(
            "SystemTray.NormalButton",
            "NotifyItemIcon",
            "",
            true,
            TrayScanContext::ShellTrayRoot,
        ));
        assert!(!should_filter_overflow_item(
            "SystemTray.NormalButton",
            "NotifyItemIcon",
            "",
            None,
            None,
            &[],
        ));

        // Non-NotifyItemIcon unnamed system buttons must still be rejected.
        assert!(!is_notify_icon_uia_candidate_in_context(
            "SystemTray.NormalButton",
            "SystemTrayIcon",
            "",
            true,
            TrayScanContext::OverflowWindow,
        ));

        // Two unnamed icons at different coordinates receive distinct display names and unique keys
        // and never collapse during merge_and_deduplicate_tray_icons.
        let (label1, key1) = make_unnamed_tray_icon_identity(
            TrayIconSource::Overflow,
            1,
            Some((32, 32)),
            Some((1576, 955)),
        );
        let (label2, key2) = make_unnamed_tray_icon_identity(
            TrayIconSource::Overflow,
            2,
            Some((112, 32)),
            Some((1656, 955)),
        );
        assert_eq!(label1, "Приложение в трее #1");
        assert_eq!(label2, "Приложение в трее #2");
        assert_ne!(key1, key2);
        assert!(!is_generic_tray_aid(&key1));
        assert!(!is_generic_tray_aid(&key2));

        #[derive(Debug, Clone, PartialEq, Eq)]
        struct TestItem {
            name: String,
            unique_key: String,
            is_unnamed: bool,
            aid: String,
        }
        let overflow = vec![
            TestItem {
                name: label1,
                unique_key: key1,
                is_unnamed: true,
                aid: "NotifyItemIcon".to_string(),
            },
            TestItem {
                name: label2,
                unique_key: key2,
                is_unnamed: true,
                aid: "NotifyItemIcon".to_string(),
            },
            TestItem {
                name: "Lesta Game Center".to_string(),
                unique_key: String::new(),
                is_unnamed: false,
                aid: "NotifyItemIcon".to_string(),
            },
        ];
        let main = vec![TestItem {
            name: "OneDrive".to_string(),
            unique_key: String::new(),
            is_unnamed: false,
            aid: "NotifyItemIcon".to_string(),
        }];

        let merged = merge_and_deduplicate_tray_icons(
            overflow,
            main,
            |e| if e.is_unnamed { "" } else { e.name.as_str() },
            |e| {
                if e.is_unnamed {
                    e.unique_key.as_str()
                } else {
                    e.aid.as_str()
                }
            },
            |_, _| {},
        );
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[0].name, "Приложение в трее #1");
        assert_eq!(merged[1].name, "Приложение в трее #2");
        assert_eq!(merged[2].name, "Lesta Game Center");
        assert_eq!(merged[3].name, "OneDrive");
    }

    #[test]
    fn rmb_dispatch_fsm_multistep_phases_early_cleanup_and_guard_from_right_up() {
        assert_eq!(OVERFLOW_RMB_HYDRATE_RETRY_DELAY_MS, 30);
        assert_eq!(OVERFLOW_RMB_HYDRATE_MAX_ATTEMPTS, 6);
        assert_eq!(OVERFLOW_RMB_SETTLE_DELAY_MS, 20);
        assert_eq!(OVERFLOW_RMB_POINTER_WAKE_DELAY_MS, 15);
        assert_eq!(OVERFLOW_RMB_RIGHT_HOLD_DELAY_MS, 20);
        assert_eq!(OVERFLOW_EARLY_CLEANUP_MIN_POPUP_MS, 120);
        assert_eq!(OVERFLOW_DONOR_CLEANUP_DELAY_MS, 350);
        assert_eq!(OVERFLOW_MENU_GUARD_TIMEOUT_MS, 1200);

        let mut fsm = RmbDispatchFsm::new();
        assert!(!fsm.is_active());
        assert!(!fsm.is_click_through_phase());

        // Phase 1a: HydrateWait (30ms step, up to 6 attempts = 180ms).
        let acts = fsm.handle_event(RmbDispatchEvent::BeginHydrateWait {
            index: 1,
            cursor_x: 1612,
            cursor_y: 956,
            max_attempts: OVERFLOW_RMB_HYDRATE_MAX_ATTEMPTS,
        });
        assert!(acts.contains(&RmbDispatchAction::ArmStageTimer {
            delay_ms: OVERFLOW_RMB_HYDRATE_RETRY_DELAY_MS,
        }));
        assert!(fsm.is_preparing_overflow_donor());
        assert!(fsm.is_click_through_phase());

        // Spurious menu event during Phase 1a MUST be ignored.
        assert!(fsm
            .handle_event(RmbDispatchEvent::MenuPopupStarted {
                signal: ExternalMenuSignal::Win32MenuPopupStart,
                now_ms: 1005,
            })
            .is_empty());

        // Poll hydration tick #1 (not final).
        let acts = fsm.handle_event(RmbDispatchEvent::StageTimerFired);
        assert!(acts.contains(&RmbDispatchAction::PollHydration {
            index: 1,
            cursor_x: 1612,
            cursor_y: 956,
            is_final_attempt: false,
        }));

        // Phase 1b: Hydrated live BoundingRectangle found & aligned -> 20ms AlignSettle.
        let acts = fsm.handle_event(RmbDispatchEvent::DonorAlignedForSettle {
            index: 1,
            cursor_x: 1612,
            cursor_y: 956,
            donor_kind: RmbDonorKind::Overflow,
            donor_hwnd_raw: 0x3027E,
            local_center: Some((37, 37)),
            target_point: Some((1612, 956)),
        });
        assert!(acts.contains(&RmbDispatchAction::ArmStageTimer {
            delay_ms: OVERFLOW_RMB_SETTLE_DELAY_MS,
        }));
        assert!(fsm.is_click_through_phase());
        assert!(fsm
            .handle_event(RmbDispatchEvent::MenuPopupStarted {
                signal: ExternalMenuSignal::Win32MenuPopupStart,
                now_ms: 1050,
            })
            .is_empty());

        // Phase 2a: Settle timer fires -> PointerWake (WindowFromPoint + micro-move).
        let acts = fsm.handle_event(RmbDispatchEvent::StageTimerFired);
        assert!(acts.contains(&RmbDispatchAction::ExecutePhase2aPointerWake {
            index: 1,
            cursor_x: 1612,
            cursor_y: 956,
            donor_kind: RmbDonorKind::Overflow,
            donor_hwnd_raw: 0x3027E,
            local_center: Some((37, 37)),
            target_point: Some((1612, 956)),
        }));

        // PointerWake completed -> waits 15ms before Phase 2b RightDown.
        let acts = fsm.handle_event(RmbDispatchEvent::PointerWakeCompleted {
            index: 1,
            cursor_x: 1612,
            cursor_y: 956,
            donor_kind: RmbDonorKind::Overflow,
            donor_hwnd_raw: 0x3027E,
            restore_cursor: None,
            pre_inject_fg_raw: 0x100,
        });
        assert!(acts.contains(&RmbDispatchAction::ArmStageTimer {
            delay_ms: OVERFLOW_RMB_POINTER_WAKE_DELAY_MS,
        }));
        assert!(fsm.is_click_through_phase());
        assert!(fsm
            .handle_event(RmbDispatchEvent::MenuPopupStarted {
                signal: ExternalMenuSignal::Win32MenuPopupStart,
                now_ms: 1080,
            })
            .is_empty());

        // Phase 2b: PointerWake timer fires -> RightDown.
        let acts = fsm.handle_event(RmbDispatchEvent::StageTimerFired);
        assert!(acts.contains(&RmbDispatchAction::ExecutePhase2bRightDown {
            index: 1,
            cursor_x: 1612,
            cursor_y: 956,
            donor_kind: RmbDonorKind::Overflow,
            donor_hwnd_raw: 0x3027E,
            restore_cursor: None,
            pre_inject_fg_raw: 0x100,
        }));

        // RightDown completed -> waits 20ms before Phase 2c RightUp.
        let acts = fsm.handle_event(RmbDispatchEvent::RightDownCompleted {
            index: 1,
            cursor_x: 1612,
            cursor_y: 956,
            donor_kind: RmbDonorKind::Overflow,
            donor_hwnd_raw: 0x3027E,
            restore_cursor: None,
            pre_inject_fg_raw: 0x100,
        });
        assert!(acts.contains(&RmbDispatchAction::ArmStageTimer {
            delay_ms: OVERFLOW_RMB_RIGHT_HOLD_DELAY_MS,
        }));
        assert!(fsm.is_click_through_phase());

        // Phase 2c: RightDown hold timer fires -> RightUp.
        let acts = fsm.handle_event(RmbDispatchEvent::StageTimerFired);
        assert!(acts.contains(&RmbDispatchAction::ExecutePhase2cRightUp {
            index: 1,
            cursor_x: 1612,
            cursor_y: 956,
            donor_kind: RmbDonorKind::Overflow,
            donor_hwnd_raw: 0x3027E,
            restore_cursor: None,
            pre_inject_fg_raw: 0x100,
        }));

        // RightUp completed at t=1200ms (200ms after Phase 1 start at t=1000ms) ->
        // IMMEDIATELY releases click-through and arms 350ms cleanup + 1200ms guard FROM RightUp!
        let acts = fsm.handle_event(RmbDispatchEvent::RightUpCompleted {
            donor_kind: RmbDonorKind::Overflow,
            restore_cursor: None,
            now_ms: 1200,
        });
        assert!(acts.contains(&RmbDispatchAction::ReleaseClickThrough));
        assert!(acts.contains(&RmbDispatchAction::ArmCleanupTimer { delay_ms: 350 }));
        assert!(acts.contains(&RmbDispatchAction::ArmMenuGuardTimer { delay_ms: 1200 }));
        assert!(!fsm.is_click_through_phase());
        assert!(fsm.is_donor_busy());

        // Premature cleanup tick at +160ms MUST NOT clean up yet (needs full 350ms for CEF/Lesta).
        let early = fsm.handle_event(RmbDispatchEvent::CleanupTimerFired { now_ms: 1360 });
        assert!(
            !early
                .iter()
                .any(|a| matches!(a, RmbDispatchAction::CleanupDonor { .. }))
        );
        assert!(early.contains(&RmbDispatchAction::ArmCleanupTimer { delay_ms: 190 }));
        assert!(fsm.is_donor_busy());

        // Cleanup timer at +350ms (t=1550ms) performs deferred donor cleanup and enters AwaitingMenuGuard.
        let acts = fsm.handle_event(RmbDispatchEvent::CleanupTimerFired { now_ms: 1550 });
        assert!(acts.contains(&RmbDispatchAction::CancelCleanupTimer));
        assert!(acts.contains(&RmbDispatchAction::CleanupDonor {
            donor_kind: RmbDonorKind::Overflow,
            restore_cursor: None,
            send_inactive: true,
        }));
        assert!(!fsm.is_donor_busy());
        assert!(fsm.is_awaiting_menu());

        // Guard timer checked at t=2200ms (1200ms from Phase 1 start, but only 1000ms from RightUp)
        // MUST NOT reset yet — proves guard timeout is strictly measured from RightUp!
        let too_early_guard =
            fsm.handle_event(RmbDispatchEvent::MenuGuardTimerFired { now_ms: 2200 });
        assert!(!too_early_guard.contains(&RmbDispatchAction::ResetStuckContextMenu));
        assert!(too_early_guard.contains(&RmbDispatchAction::ArmMenuGuardTimer { delay_ms: 200 }));
        assert!(fsm.is_active());

        // Guard timer at t=2400ms (1200ms after RightUp at t=1200ms) auto-resets stuck context-menu state.
        let acts = fsm.handle_event(RmbDispatchEvent::MenuGuardTimerFired { now_ms: 2400 });
        assert!(acts.contains(&RmbDispatchAction::CancelMenuGuardTimer));
        assert!(acts.contains(&RmbDispatchAction::ResetStuckContextMenu));
        assert!(!fsm.is_active());

        // MainTray atomic Phase 2 path: AlignSettle -> ExecutePhase2MainTrayAtomic (skipping 2a/2b/2c timers)
        // -> RightUpCompleted -> early Win32MenuPopupStart cleanup with send_inactive = false.
        let _ = fsm.handle_event(RmbDispatchEvent::DonorAlignedForSettle {
            index: 2,
            cursor_x: 1500,
            cursor_y: 950,
            donor_kind: RmbDonorKind::MainTray,
            donor_hwnd_raw: 0x30452,
            local_center: Some((1400, 24)),
            target_point: Some((1400, 1056)),
        });
        let main_tray_acts = fsm.handle_event(RmbDispatchEvent::StageTimerFired);
        assert!(main_tray_acts.contains(&RmbDispatchAction::CancelStageTimer));
        assert!(main_tray_acts.contains(&RmbDispatchAction::ExecutePhase2MainTrayAtomic {
            index: 2,
            cursor_x: 1500,
            cursor_y: 950,
            donor_hwnd_raw: 0x30452,
            local_center: Some((1400, 24)),
            target_point: Some((1400, 1056)),
        }));
        assert!(
            !main_tray_acts
                .iter()
                .any(|a| matches!(a, RmbDispatchAction::ExecutePhase2aPointerWake { .. }))
        );
        let right_up_acts = fsm.handle_event(RmbDispatchEvent::RightUpCompleted {
            donor_kind: RmbDonorKind::MainTray,
            restore_cursor: None,
            now_ms: 3000,
        });
        assert!(right_up_acts.contains(&RmbDispatchAction::ReleaseClickThrough));
        assert!(right_up_acts.contains(&RmbDispatchAction::ArmCleanupTimer { delay_ms: 350 }));
        assert!(right_up_acts.contains(&RmbDispatchAction::ArmMenuGuardTimer { delay_ms: 1200 }));
        let acts = fsm.handle_event(RmbDispatchEvent::MenuPopupStarted {
            signal: ExternalMenuSignal::Win32MenuPopupStart,
            now_ms: 3010,
        });
        assert!(acts.contains(&RmbDispatchAction::CancelCleanupTimer));
        assert!(acts.contains(&RmbDispatchAction::CancelMenuGuardTimer));
        assert!(acts.contains(&RmbDispatchAction::CleanupDonor {
            donor_kind: RmbDonorKind::MainTray,
            restore_cursor: None,
            send_inactive: false,
        }));
        assert!(!fsm.is_active());

        // Abort during RightDown releases the held right mouse button AND click-through.
        let _ = fsm.handle_event(RmbDispatchEvent::RightDownCompleted {
            index: 0,
            cursor_x: 1500,
            cursor_y: 950,
            donor_kind: RmbDonorKind::Overflow,
            donor_hwnd_raw: 0x3027E,
            restore_cursor: None,
            pre_inject_fg_raw: 0x200,
        });
        let abort_acts = fsm.handle_event(RmbDispatchEvent::Abort);
        assert!(abort_acts.contains(&RmbDispatchAction::ReleaseStuckRightButton));
        assert!(abort_acts.contains(&RmbDispatchAction::ReleaseClickThrough));
        assert!(!fsm.is_active());
    }

    #[test]
    fn phase3_early_cleanup_ignores_null_explorer_aurabar_and_sub_120ms_foreign_windows() {
        // 1. Real Win32 MENUPOPUPSTART triggers early cleanup immediately (even at 0ms / 10ms).
        assert!(should_trigger_early_donor_cleanup(
            ExternalMenuSignal::Win32MenuPopupStart,
            0
        ));
        assert!(should_trigger_early_donor_cleanup(
            ExternalMenuSignal::Win32MenuPopupStart,
            10
        ));

        // 2. Null HWND (fg_hwnd == 0), invisible hidden message window, explorer.exe, and AuraBar
        //    MUST NEVER trigger early cleanup regardless of elapsed time.
        for elapsed in [10u64, 16, 120, 300] {
            assert!(!should_trigger_early_donor_cleanup(
                ExternalMenuSignal::ForeignPopupWindow {
                    hwnd_raw: 0,
                    is_visible: true,
                    is_explorer: false,
                    is_aurabar: false,
                },
                elapsed
            ));
            assert!(!should_trigger_early_donor_cleanup(
                ExternalMenuSignal::ForeignPopupWindow {
                    hwnd_raw: 0x3027E,
                    is_visible: true,
                    is_explorer: true,
                    is_aurabar: false,
                },
                elapsed
            ));
            assert!(!should_trigger_early_donor_cleanup(
                ExternalMenuSignal::ForeignPopupWindow {
                    hwnd_raw: 0x69F051E,
                    is_visible: true,
                    is_explorer: false,
                    is_aurabar: true,
                },
                elapsed
            ));
            assert!(!should_trigger_early_donor_cleanup(
                ExternalMenuSignal::ForeignPopupWindow {
                    hwnd_raw: 0x7777,
                    is_visible: false,
                    is_explorer: false,
                    is_aurabar: false,
                },
                elapsed
            ));
        }

        // 3. Valid visible foreign popup window (e.g. Qt/CEF/360) is BLOCKED in the first 119ms
        //    after RIGHTUP and ALLOWED at >= 120ms.
        let valid_foreign = ExternalMenuSignal::ForeignPopupWindow {
            hwnd_raw: 0xABCD,
            is_visible: true,
            is_explorer: false,
            is_aurabar: false,
        };
        assert!(!should_trigger_early_donor_cleanup(valid_foreign, 10));
        assert!(!should_trigger_early_donor_cleanup(valid_foreign, 16));
        assert!(!should_trigger_early_donor_cleanup(valid_foreign, 119));
        assert!(should_trigger_early_donor_cleanup(valid_foreign, 120));
        assert!(should_trigger_early_donor_cleanup(valid_foreign, 200));

        // 4. End-to-end FSM check: fg_hwnd=0 and explorer.exe at +10ms/+16ms DO NOT hide donor,
        //    and a valid foreign popup at +40ms waits until either >=120ms or the 350ms timer
        //    (cleaning up cleanly with send_inactive=false without triggering the 1200ms guard).
        let mut fsm = RmbDispatchFsm::new();
        let _ = fsm.handle_event(RmbDispatchEvent::RightUpCompleted {
            donor_kind: RmbDonorKind::Overflow,
            restore_cursor: None,
            now_ms: 1000,
        });
        assert!(fsm
            .handle_event(RmbDispatchEvent::MenuPopupStarted {
                signal: ExternalMenuSignal::ForeignPopupWindow {
                    hwnd_raw: 0,
                    is_visible: true,
                    is_explorer: false,
                    is_aurabar: false,
                },
                now_ms: 1010,
            })
            .is_empty());
        assert!(fsm
            .handle_event(RmbDispatchEvent::MenuPopupStarted {
                signal: ExternalMenuSignal::ForeignPopupWindow {
                    hwnd_raw: 0x3027E,
                    is_visible: true,
                    is_explorer: true,
                    is_aurabar: false,
                },
                now_ms: 1016,
            })
            .is_empty());
        assert!(fsm.is_donor_busy());

        // Valid foreign popup at +40ms does NOT hide donor early, but records menu observation.
        assert!(fsm
            .handle_event(RmbDispatchEvent::MenuPopupStarted {
                signal: valid_foreign,
                now_ms: 1040,
            })
            .is_empty());
        assert!(fsm.is_donor_busy());

        // When 350ms timer fires at t=1350ms, donor cleans up with send_inactive=false & guard cancelled.
        let acts = fsm.handle_event(RmbDispatchEvent::CleanupTimerFired { now_ms: 1350 });
        assert!(acts.contains(&RmbDispatchAction::CancelCleanupTimer));
        assert!(acts.contains(&RmbDispatchAction::CancelMenuGuardTimer));
        assert!(acts.contains(&RmbDispatchAction::CleanupDonor {
            donor_kind: RmbDonorKind::Overflow,
            restore_cursor: None,
            send_inactive: false,
        }));
        assert!(!fsm.is_active());

        // Valid foreign popup arriving at +125ms triggers immediate early cleanup with send_inactive=false.
        let _ = fsm.handle_event(RmbDispatchEvent::RightUpCompleted {
            donor_kind: RmbDonorKind::Overflow,
            restore_cursor: None,
            now_ms: 2000,
        });
        let acts = fsm.handle_event(RmbDispatchEvent::MenuPopupStarted {
            signal: valid_foreign,
            now_ms: 2125,
        });
        assert!(acts.contains(&RmbDispatchAction::CancelCleanupTimer));
        assert!(acts.contains(&RmbDispatchAction::CancelMenuGuardTimer));
        assert!(acts.contains(&RmbDispatchAction::CleanupDonor {
            donor_kind: RmbDonorKind::Overflow,
            restore_cursor: None,
            send_inactive: false,
        }));
        assert!(!fsm.is_active());
    }

    #[test]
    fn live_overflow_candidate_matcher_handles_named_unnamed_and_rejects_unhydrated() {
        let ov_rect = RectPx::new(1500, 900, 1700, 1020); // 200x120

        // Unhydrated XAML (zero-sized BoundingRectangle) MUST return None so Phase 1a keeps polling.
        let unhydrated = vec![LiveOverflowIconCandidate {
            label: "Lesta Game Center".to_string(),
            automation_id: "NotifyItemIcon".to_string(),
            is_unnamed: false,
            rect: RectPx::new(0, 0, 0, 0),
            local_center: None,
        }];
        assert_eq!(
            match_live_overflow_candidate(
                &unhydrated,
                ov_rect,
                "Lesta Game Center",
                "NotifyItemIcon",
                false,
                0,
                None,
                Some((40, 40)),
            ),
            None
        );

        // Hydrated XAML with named (Lesta, RTSS) and unnamed (Antigravity, AmneziaVPN) tiles.
        let hydrated = vec![
            LiveOverflowIconCandidate {
                label: String::new(),
                automation_id: "NotifyItemIcon".to_string(),
                is_unnamed: true,
                rect: RectPx::new(1510, 910, 1550, 950), // local center (30, 30)
                local_center: Some((30, 30)),
            },
            LiveOverflowIconCandidate {
                label: "Lesta Game Center".to_string(),
                automation_id: "NotifyItemIcon".to_string(),
                is_unnamed: false,
                rect: RectPx::new(1560, 910, 1600, 950), // local center (80, 30)
                local_center: Some((80, 30)),
            },
            LiveOverflowIconCandidate {
                label: String::new(),
                automation_id: "NotifyItemIcon".to_string(),
                is_unnamed: true,
                rect: RectPx::new(1610, 910, 1650, 950), // local center (130, 30)
                local_center: Some((130, 30)),
            },
        ];

        // Named match uses LIVE BoundingRectangle even if cached local_center was stale.
        assert_eq!(
            match_live_overflow_candidate(
                &hydrated,
                ov_rect,
                "Lesta Game Center",
                "NotifyItemIcon",
                false,
                1,
                None,
                Some((20, 20)),
            ),
            Some((80, 30))
        );

        // Unnamed #1 (Antigravity) matched by exact source_ordinal = 0.
        assert_eq!(
            match_live_overflow_candidate(
                &hydrated,
                ov_rect,
                "Приложение в трее #1",
                "NotifyItemIcon",
                true,
                0,
                Some(0),
                Some((30, 30)),
            ),
            Some((30, 30))
        );

        // Unnamed #2 (AmneziaVPN) matched by exact source_ordinal = 2 / unnamed_ordinal = 1.
        assert_eq!(
            match_live_overflow_candidate(
                &hydrated,
                ov_rect,
                "Приложение в трее #2",
                "NotifyItemIcon",
                true,
                2,
                Some(1),
                Some((130, 30)),
            ),
            Some((130, 30))
        );
    }

    #[test]
    fn tray_menu_floor_and_repositioned_popup_top_calculation() {
        let mon = RectPx::new(0, 0, 1920, 1080);
        let right_seg = RectPx::new(1650, 1028, 1912, 1074);
        let floor_y = compute_tray_menu_floor_y(right_seg, mon);
        assert_eq!(floor_y, 1024);

        // Clamping floor within monitor bounds.
        assert_eq!(
            compute_tray_menu_floor_y(RectPx::new(1650, 2, 1912, 48), mon),
            1
        );
        assert_eq!(
            compute_tray_menu_floor_y(RectPx::new(1650, 1100, 1912, 1148), mon),
            1080
        );

        // 360 Total Security popup reaching bottom of 1080p screen -> shifted up cleanly above 1024.
        let overlapping_menu = RectPx::new(1580, 680, 1910, 1080); // height = 400
        assert_eq!(
            compute_repositioned_popup_top(overlapping_menu, floor_y, mon),
            Some(624)
        );

        // Menu already strictly above or resting exactly on menu_floor_y -> untouched (None).
        assert_eq!(
            compute_repositioned_popup_top(RectPx::new(1580, 600, 1910, 1020), floor_y, mon),
            None
        );
        assert_eq!(
            compute_repositioned_popup_top(RectPx::new(1580, 624, 1910, 1024), floor_y, mon),
            None
        );

        // Tall menu that would rise past monitor.top -> clamped to monitor.top (0).
        let tall_menu = RectPx::new(1580, 20, 1910, 1070); // height = 1050 < 1080
        assert_eq!(
            compute_repositioned_popup_top(tall_menu, floor_y, mon),
            Some(0)
        );
        // Already at monitor.top -> None (no redundant SetWindowPos).
        assert_eq!(
            compute_repositioned_popup_top(RectPx::new(1580, 0, 1910, 1050), floor_y, mon),
            None
        );

        // Fullscreen/monitor-tall window (height >= monitor.height) -> untouched (None).
        assert_eq!(
            compute_repositioned_popup_top(RectPx::new(0, 0, 1920, 1080), floor_y, mon),
            None
        );

        // Secondary monitor above primary with negative Y coordinates.
        let mon_above = RectPx::new(0, -1080, 1920, 0);
        let floor_above = compute_tray_menu_floor_y(RectPx::new(1650, -52, 1912, -6), mon_above);
        assert_eq!(floor_above, -56);
        assert_eq!(
            compute_repositioned_popup_top(RectPx::new(1580, -400, 1910, 0), floor_above, mon_above),
            Some(-456)
        );
        assert_eq!(
            compute_repositioned_popup_top(
                RectPx::new(1580, -1050, 1910, -10),
                floor_above,
                mon_above
            ),
            Some(-1080)
        );

        // Empty/degenerate rects -> None.
        assert_eq!(
            compute_repositioned_popup_top(RectPx::default(), floor_y, mon),
            None
        );
        assert_eq!(
            compute_repositioned_popup_top(overlapping_menu, floor_y, RectPx::default()),
            None
        );
    }

    #[test]
    fn atomic_main_tray_rmb_batch_and_virtual_desktop_coords() {
        // Virtual desktop spanning DISPLAY2 [-1920..0) on the left and primary DISPLAY1 [0..1920).
        let (vx, vy, vw, vh) = (-1920, 0, 3840, 1080);
        let abs_move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;

        // Verify exact pixel round-trip across DISPLAY2 (negative X) and DISPLAY1 (positive X).
        for (px, py) in [
            (-1920, 0),
            (-960, 540),
            (-260, 1052),
            (-1, 1079),
            (0, 0),
            (1660, 1052),
            (1725, 1056),
            (1919, 1079),
        ] {
            let (ax, ay) = screen_to_virtual_desktop_abs(px, py, vx, vy, vw, vh);
            assert!((0..=65535).contains(&ax));
            assert!((0..=65535).contains(&ay));
            let decoded_x = vx + (((ax as i64) * (vw as i64)) >> 16) as i32;
            let decoded_y = vy + (((ay as i64) * (vh as i64)) >> 16) as i32;
            assert_eq!((decoded_x, decoded_y), (px, py));
        }

        // Case 1: Primary DISPLAY1 pinned icon click (orig = 1660,1052 -> Shell_TrayWnd target = 1725,1056).
        let target_d1 = (1725, 1056);
        let orig_d1 = (1660, 1052);
        let batch_d1 = build_atomic_main_tray_rmb_inputs(target_d1, orig_d1, vx, vy, vw, vh);
        assert_eq!(batch_d1.len(), 4);

        let exp_target = screen_to_virtual_desktop_abs(target_d1.0, target_d1.1, vx, vy, vw, vh);
        let exp_orig_d1 = screen_to_virtual_desktop_abs(orig_d1.0, orig_d1.1, vx, vy, vw, vh);
        unsafe {
            for inp in &batch_d1 {
                assert_eq!(inp.r#type, INPUT_MOUSE);
                assert_eq!(inp.Anonymous.mi.dwExtraInfo, AURABAR_SYNTHETIC_INPUT_TAG);
            }
            assert_eq!(batch_d1[0].Anonymous.mi.dwFlags, abs_move_flags);
            assert_eq!(
                (batch_d1[0].Anonymous.mi.dx, batch_d1[0].Anonymous.mi.dy),
                exp_target
            );
            assert_eq!(batch_d1[1].Anonymous.mi.dwFlags, MOUSEEVENTF_RIGHTDOWN);
            assert_eq!((batch_d1[1].Anonymous.mi.dx, batch_d1[1].Anonymous.mi.dy), (0, 0));
            assert_eq!(batch_d1[2].Anonymous.mi.dwFlags, MOUSEEVENTF_RIGHTUP);
            assert_eq!((batch_d1[2].Anonymous.mi.dx, batch_d1[2].Anonymous.mi.dy), (0, 0));
            assert_eq!(batch_d1[3].Anonymous.mi.dwFlags, abs_move_flags);
            assert_eq!(
                (batch_d1[3].Anonymous.mi.dx, batch_d1[3].Anonymous.mi.dy),
                exp_orig_d1
            );
        }

        // Case 2: Cursor originates on negative-X DISPLAY2 (-260, 1052) targeting primary Shell_TrayWnd.
        let orig_d2 = (-260, 1052);
        let batch_d2 = build_atomic_main_tray_rmb_inputs(target_d1, orig_d2, vx, vy, vw, vh);
        let exp_orig_d2 = screen_to_virtual_desktop_abs(orig_d2.0, orig_d2.1, vx, vy, vw, vh);
        assert!(exp_orig_d2.0 < 32768);
        assert!(exp_target.0 > 32768);
        unsafe {
            assert_eq!(batch_d2[0].Anonymous.mi.dwFlags, abs_move_flags);
            assert_eq!(
                (batch_d2[0].Anonymous.mi.dx, batch_d2[0].Anonymous.mi.dy),
                exp_target
            );
            assert_eq!(batch_d2[1].Anonymous.mi.dwFlags, MOUSEEVENTF_RIGHTDOWN);
            assert_eq!(batch_d2[2].Anonymous.mi.dwFlags, MOUSEEVENTF_RIGHTUP);
            assert_eq!(batch_d2[3].Anonymous.mi.dwFlags, abs_move_flags);
            assert_eq!(
                (batch_d2[3].Anonymous.mi.dx, batch_d2[3].Anonymous.mi.dy),
                exp_orig_d2
            );
        }
    }
}
