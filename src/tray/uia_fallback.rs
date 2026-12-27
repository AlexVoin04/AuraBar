//! Minimal, isolated UIA fallback for `TrayIconHost`.
//!
//! Strictly limited to two narrow cases:
//! 1. One-shot quiet startup snapshot (`TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN`) for pre-existing
//!    apps that ignore `TaskbarCreated` (e.g. `Opera`, `NVIDIA`).
//! 2. Targeted single-icon LMB/RMB fallback click for icons sourced from
//!    `supplemental_uia_icons` or hosted icons with `callback_message == 0`
//!    (e.g. `SecurityHealthSystray.exe`).
//!
//! No DLL injection, no `PrintWindow` capture, no `wait_sta_ms` loops, and no legacy primary
//! UIA tray engine caches.

use std::collections::{HashMap, HashSet};
use std::mem::{size_of, ManuallyDrop};
use std::path::Path;

use tracing::debug;
use windows::core::{w, BOOL, BSTR, Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Variant::{
    VariantClear, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BSTR, VT_I4,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationCondition,
    IUIAutomationElement, IUIAutomationElement6, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, TreeScope_Descendants, UIA_AutomationIdPropertyId,
    UIA_ButtonControlTypeId, UIA_ClassNamePropertyId, UIA_ControlTypePropertyId,
    UIA_InvokePatternId, UIA_LegacyIAccessiblePatternId, UIA_ListItemControlTypeId,
    UIA_NamePropertyId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, MOUSE_EVENT_FLAGS, VK_APPS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, FindWindowExW, GetAncestor, GetCursorPos, GetDlgCtrlID, GetForegroundWindow,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, IsChild, IsWindow, IsWindowVisible,
    PostMessageW, SendMessageTimeoutW, SetCursorPos, SetWindowPos, ShowWindow, WindowFromPoint,
    BM_CLICK, GA_ROOT, GA_ROOTOWNER, GWL_EXSTYLE, HWND_TOPMOST, SMTO_ABORTIFHUNG,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, WM_RBUTTONDOWN, WM_RBUTTONUP, WS_EX_NOREDIRECTIONBITMAP,
};

use crate::shyness::occlusion::is_explorer_exe;
use crate::taskbar::jumplist::read_exe_version_strings;
use crate::tray::pinned::{
    expand_notify_icon_path, is_system_duplicate_reg_entry, matches_overflow_ignore,
    read_notify_icon_settings_registry, NotifyIconRegEntry,
};
use crate::win32::failsafe::{
    apply_overflow_donor_hit_test_rgn_fallback, find_explorer_shell_tray_wnd,
    force_show_tray_xaml_bridge_if_still_hidden, is_taskbar_hidden, is_tray_xaml_bridge_visible,
    nudge_collapsed_shell_tray_for_bridge_wake, prepare_overflow_donor_invisibly,
    restore_and_hide_overflow_donor, set_shell_tray_hit_testable,
    sleep_shell_tray_after_overflow_wake, wake_shell_tray_invisibly, NativeTaskbarGuard,
};
use crate::win32::monitor::RectPx;
use crate::win32::window_util::{
    display_name_from_path, is_uwp_aumid, is_window_cloaked, normalize_exe_path,
    process_image_path, send_escape_key, send_key_tap, window_class_name, window_process_id,
    window_title,
};
use crate::win32::AURABAR_SYNTHETIC_INPUT_TAG;

const UIA_TIMEOUT_MS: u32 = 400;
const MAX_UIA_DESCENDANTS: i32 = 2048;
const MAX_OVERFLOW_HWNDS_PER_CLASS: usize = 16;
const CLASSIC_BM_CLICK_TIMEOUT_MS: u32 = 250;
const CLASSIC_CHEVRON_CTRL_ID: i32 = 1502;
const MK_RBUTTON_FLAG: usize = 0x0002;

const OVERFLOW_WINDOW_CLASSES: &[PCWSTR] = &[
    w!("TopLevelWindowForOverflowXamlIsland"),
    w!("NotifyIconOverflowWindow"),
];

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

/// Pure guard preventing blind double-toggle `ChevronIconView.Invoke()` calls when an overflow
/// donor window is already open and readable.
pub fn should_invoke_chevron_to_open(
    status: Option<OverflowWindowStatus>,
    already_invoked: bool,
) -> bool {
    if already_invoked {
        return false;
    }
    !status.is_some_and(|s| s.is_open_and_readable())
}

/// Computes an icon's center relative to its containing window's top-left corner.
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

/// Computes the top-left origin for an invisible overflow donor window so the target icon's local
/// center lands directly beneath `(cursor_x, cursor_y)`.
pub fn compute_donor_window_origin_for_cursor(
    cursor_x: i32,
    cursor_y: i32,
    local_center_x: i32,
    local_center_y: i32,
) -> (i32, i32) {
    (cursor_x - local_center_x, cursor_y - local_center_y)
}

/// Computes the screen click coordinates inside a stationary donor window (`Shell_TrayWnd`).
pub fn compute_stationary_donor_click_point(
    win_rect: RectPx,
    local_center_x: i32,
    local_center_y: i32,
) -> (i32, i32) {
    (win_rect.left + local_center_x, win_rect.top + local_center_y)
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
/// deduplication on `name` or non-generic `automation_id`.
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

/// Non-blocking polling interval (`30ms`) while waiting for XAML overflow island hydration.
pub const OVERFLOW_RMB_HYDRATE_RETRY_DELAY_MS: u32 = 30;
/// Maximum hydration poll attempts (`6 × 30ms = 180ms`) before falling back on cached geometry.
pub const OVERFLOW_RMB_HYDRATE_MAX_ATTEMPTS: u8 = 6;
/// Non-blocking settle pause (`20ms`) after `SetWindowPos` before Phase 2a pointer wake.
pub const OVERFLOW_RMB_SETTLE_DELAY_MS: u32 = 20;
/// Non-blocking pause (`15ms`) after Phase 2a pointer micro-move before Phase 2b `RIGHTDOWN`.
pub const OVERFLOW_RMB_POINTER_WAKE_DELAY_MS: u32 = 15;
/// Non-blocking pause (`20ms`) between Phase 2b `RIGHTDOWN` and Phase 2c `RIGHTUP`.
pub const OVERFLOW_RMB_RIGHT_HOLD_DELAY_MS: u32 = 20;
/// Minimum elapsed time (`120ms` after `RIGHTUP`) before a non-Win32 foreign popup triggers cleanup.
pub const OVERFLOW_EARLY_CLEANUP_MIN_POPUP_MS: u64 = 120;
/// Delayed donor cleanup interval (`350ms` after `RIGHTUP`).
pub const OVERFLOW_DONOR_CLEANUP_DELAY_MS: u32 = 350;
/// Failsafe guard timeout (`1200ms` from `RIGHTUP`) to clear a stuck context-menu lock.
pub const OVERFLOW_MENU_GUARD_TIMEOUT_MS: u32 = 1200;

/// Signal indicating an external context menu appeared after Phase 2c `MOUSEEVENTF_RIGHTUP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalMenuSignal {
    Win32MenuPopupStart,
    ForeignPopupWindow {
        hwnd_raw: isize,
        is_visible: bool,
        is_explorer: bool,
        is_aurabar: bool,
    },
}

impl ExternalMenuSignal {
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
    HydrateWait {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        attempts_left: u8,
    },
    AlignSettle {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        local_center: Option<(i32, i32)>,
        target_point: Option<(i32, i32)>,
    },
    PointerWake {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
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
    CleanupDelay {
        donor_kind: RmbDonorKind,
        restore_cursor: Option<(i32, i32)>,
        right_up_at_ms: u64,
        foreign_menu_observed: bool,
    },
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
    ReleaseClickThrough,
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

/// Non-blocking state machine governing rare fallback RMB forwarding to Explorer donors.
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
                    self.phase = if is_final {
                        RmbDispatchPhase::Idle
                    } else {
                        RmbDispatchPhase::HydrateWait {
                            index,
                            cursor_x,
                            cursor_y,
                            attempts_left: attempts_left.saturating_sub(1),
                        }
                    };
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
                _ => actions.push(RmbDispatchAction::CancelStageTimer),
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
                        actions.push(RmbDispatchAction::CleanupDonor {
                            donor_kind,
                            restore_cursor,
                            send_inactive: false,
                        });
                    } else if signal.is_valid_foreign_popup() {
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
                _ => actions.push(RmbDispatchAction::CancelMenuGuardTimer),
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
    CompletedNoCleanupNeeded,
    AwaitingHydration,
    AlignedAwaitingSettle {
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        local_center: Option<(i32, i32)>,
        target_point: Option<(i32, i32)>,
    },
    PointerWakeSent {
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
    RightDownSent {
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
    RightUpCompleted {
        donor_kind: RmbDonorKind,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    },
    Failed,
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveOverflowIconCandidate {
    pub label: String,
    pub automation_id: String,
    pub is_unnamed: bool,
    pub rect: RectPx,
    pub local_center: Option<(i32, i32)>,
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

fn collect_running_process_infos(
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
    haystack
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_alphanumeric()))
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

/// Pure classifier rejecting built-in Windows system tray controls while keeping 3rd-party apps.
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
    const SYSTEM_GUIDS_LOWER: &[&str] = &[
        "7820ae72-23e3-4229-82c1-e41cb67d5b9c",
        "7820ae73-23e3-4229-82c1-e41cb67d5b9c",
        "7820ae74-23e3-4229-82c1-e41cb67d5b9c",
        "7820ae75-23e3-4229-82c1-e41cb67d5b9c",
        "7820ae76-23e3-4229-82c1-e41cb67d5b9c",
        "7820ae77-23e3-4229-82c1-e41cb67d5b9c",
    ];
    if SYSTEM_GUIDS_LOWER.iter().any(|g| aid_lower.contains(g)) {
        return true;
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
        "volume", "audio", "sound", "speaker", "speakers", "network", "wifi", "ethernet",
        "language", "battery", "power",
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

fn should_filter_overflow_item(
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

fn match_notify_icon_entry<'a, F: Fn(&str) -> bool>(
    uia_name: &str,
    automation_id: &str,
    entries: &'a [NotifyIconRegEntry],
    running: &[RunningProcessInfo],
    exe_exists: F,
) -> Option<&'a NotifyIconRegEntry> {
    let name_trim = uia_name.trim();
    let name_lower = name_trim.to_lowercase();
    let name_first_line = name_trim
        .lines()
        .next()
        .unwrap_or(name_trim)
        .trim()
        .to_lowercase();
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
        let tip_first = tip_trim
            .lines()
            .next()
            .unwrap_or(tip_trim)
            .trim()
            .to_lowercase();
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
            let matches_compact_stem = !stem_compact.is_empty() && primary_compact == stem_compact;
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
                    dc.len() >= 4
                        && (dc.contains(&primary_compact) || primary_compact.contains(&dc))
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

fn match_running_process<'a>(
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
                if compact_alnum(meta) == primary_compact {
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
                    dc.len() >= 4
                        && (dc.contains(&primary_compact) || primary_compact.contains(&dc))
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
                    mc.len() >= 4
                        && (mc.starts_with(&primary_compact) || primary_compact.starts_with(&mc))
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
        let (lx, ly) = c
            .local_center
            .or_else(|| compute_icon_local_center(ov_rect, c.rect))?;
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

/// Matches a hosted tray icon (e.g. `SecurityHealthSystray.exe` with `callback_message == 0`)
/// against a snapshot of Explorer UIA tray entries for a single-icon fallback click.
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
        if en.chars().count() < 4 {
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

fn find_visible_native_overflow_hwnd() -> Option<HWND> {
    find_all_overflow_hwnds()
        .into_iter()
        .find(|&hwnd| is_overflow_hwnd_visible_sized(hwnd))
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

pub fn probe_overflow_window_status() -> Option<OverflowWindowStatus> {
    let mut first_status: Option<OverflowWindowStatus> = None;
    for hwnd in find_all_overflow_hwnds() {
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

pub fn log_tray_donor_states(phase: &str) {
    if let Some(tray) = find_explorer_shell_tray_wnd() {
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
    }
    for hwnd in find_all_overflow_hwnds() {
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

pub fn prepare_all_overflow_donors_invisibly(hit_testable: bool) {
    for hwnd in find_all_overflow_hwnds() {
        let _ = prepare_overflow_donor_invisibly(hwnd, hit_testable);
    }
}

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
    if !fg.is_invalid() && donors.iter().any(|&h| h == fg || h == fg_root) {
        send_escape_key();
    }
    for hwnd in donors {
        restore_and_hide_overflow_donor(Some(hwnd), true);
    }
    dismiss_explorer_tooltips();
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
    let notify =
        unsafe { FindWindowExW(Some(tray_hwnd), None, w!("TrayNotifyWnd"), PCWSTR::null()) }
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

fn make_mouse_input(dx: i32, dy: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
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

fn send_synthetic_pointer_wake_in_place() {
    let inputs = [
        make_mouse_input(1, 0, MOUSEEVENTF_MOVE),
        make_mouse_input(-1, 0, MOUSEEVENTF_MOVE),
    ];
    send_synthetic_input_batch(&inputs);
}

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

fn send_synthetic_right_down() {
    send_synthetic_input_batch(&[make_mouse_input(0, 0, MOUSEEVENTF_RIGHTDOWN)]);
}

pub fn send_synthetic_right_up() {
    send_synthetic_input_batch(&[make_mouse_input(0, 0, MOUSEEVENTF_RIGHTUP)]);
}

fn send_synthetic_left_click() {
    send_synthetic_input_batch(&[
        make_mouse_input(0, 0, MOUSEEVENTF_LEFTDOWN),
        make_mouse_input(0, 0, MOUSEEVENTF_LEFTUP),
    ]);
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
            debug!(error = %err, "Failed to initialize IUIAutomation for minimal tray fallback");
            None
        }
    }
}

/// Minimal UIA fallback owned by `TrayService`. Holds only the lazy COM client, cached chevron
/// button, active RMB fallback entry, and PE version-info cache — no duplicate icon lists.
#[derive(Default)]
pub struct UiaTrayFallback {
    uia: Option<IUIAutomation>,
    cached_chevron: Option<IUIAutomationElement>,
    active_rmb_entry: Option<OverflowIconEntry>,
    version_cache: HashMap<String, (Option<String>, Option<String>)>,
}

impl UiaTrayFallback {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset_cache(&mut self) {
        self.cached_chevron = None;
        self.active_rmb_entry = None;
        self.version_cache.clear();
        self.uia = None;
    }

    pub fn clear_active_rmb_entry(&mut self) {
        self.active_rmb_entry = None;
    }

    fn ensure_uia(&mut self) -> Option<IUIAutomation> {
        if let Some(existing) = &self.uia {
            return Some(existing.clone());
        }
        let uia = create_uia_client()?;
        self.uia = Some(uia.clone());
        Some(uia)
    }

    /// Checks whether an overflow donor window is already open before invoking the native chevron.
    pub fn ensure_overflow_invoked_if_closed(&mut self) -> (bool, Option<OverflowWindowStatus>) {
        let status = probe_overflow_window_status();
        if !should_invoke_chevron_to_open(status, false) {
            return (false, status);
        }
        let invoked = self.try_invoke_native_chevron();
        (invoked, status)
    }

    /// Non-blocking chevron invoke used strictly when opening an overflow donor for a fallback
    /// click on a `supplemental_uia_icons` or `callback_message == 0` item.
    pub fn try_invoke_native_chevron(&mut self) -> bool {
        let Some(tray_hwnd) = find_explorer_shell_tray_wnd() else {
            return false;
        };

        let _probe = NativeTaskbarGuard::enter_native_tray_probe();
        if is_taskbar_hidden() && !unsafe { IsWindowVisible(tray_hwnd).as_bool() } {
            let _ = wake_shell_tray_invisibly();
        }
        if is_tray_xaml_bridge_visible(tray_hwnd) == Some(false)
            && nudge_collapsed_shell_tray_for_bridge_wake(tray_hwnd)
            && is_tray_xaml_bridge_visible(tray_hwnd) == Some(false)
        {
            let _ = force_show_tray_xaml_bridge_if_still_hidden(tray_hwnd);
        }

        if let Some(cached) = self.cached_chevron.clone() {
            if invoke_uia_element_with_method(&cached).is_some() {
                return true;
            }
            self.cached_chevron = None;
        }

        let uia = self.ensure_uia();
        if let Some(uia_ref) = uia.as_ref() {
            if let Some(el) = find_chevron_fast(uia_ref, tray_hwnd) {
                if invoke_uia_element_with_method(&el).is_some() {
                    self.cached_chevron = Some(el);
                    return true;
                }
            }
            if let Ok(root) = unsafe { uia_ref.ElementFromHandle(tray_hwnd) } {
                if let Ok(all) = unsafe { uia_ref.CreateTrueCondition() }
                    .and_then(|c| unsafe { root.FindAll(TreeScope_Descendants, &c) })
                {
                    let len = unsafe { all.Length() }.unwrap_or(0).min(MAX_UIA_DESCENDANTS);
                    let mut best: Option<(u8, IUIAutomationElement)> = None;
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
                            if best.as_ref().is_none_or(|(bp, _)| prio < *bp) {
                                best = Some((prio, el));
                                if prio == 1 {
                                    break;
                                }
                            }
                        }
                    }
                    if let Some((_, el)) = best {
                        if invoke_uia_element_with_method(&el).is_some() {
                            self.cached_chevron = Some(el);
                            return true;
                        }
                    }
                }
            }
        }

        if let Some((_prio, btn_hwnd, _cls, _ctrl_id, _text)) =
            find_best_classic_chevron_button(tray_hwnd)
        {
            if let Some(uia_ref) = uia.as_ref() {
                if let Ok(el) = unsafe { uia_ref.ElementFromHandle(btn_hwnd) } {
                    if invoke_uia_element_with_method(&el).is_some() {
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
            return if sent.0 != 0 {
                true
            } else {
                unsafe { PostMessageW(Some(btn_hwnd), BM_CLICK, WPARAM(0), LPARAM(0)).is_ok() }
            };
        }
        false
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
        let Some(cond) = build_tray_icon_condition(uia, ctx)
            .or_else(|| unsafe { uia.CreateTrueCondition() }.ok())
        else {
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
            let non_explorer_el_exe = if el_pid != 0 {
                process_image_path(el_pid).filter(|p| !is_explorer_exe(Some(p)))
            } else {
                None
            };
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
                let same_unique_key = !unique_key.is_empty() && existing.unique_key == unique_key;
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
        let dup_has_snap = dup.icon_snapshot.as_ref().is_some_and(|b| !b.is_empty());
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

    fn scan_shell_tray_main_icons(
        uia: &IUIAutomation,
        reg_entries: &[NotifyIconRegEntry],
        running: &[RunningProcessInfo],
        overflow_ignore: &[String],
        unnamed_counter: &mut usize,
    ) -> Vec<OverflowIconEntry> {
        let mut main_tray_items = Vec::new();
        if let Some(tray_hwnd) = find_explorer_shell_tray_wnd() {
            if !tray_hwnd.is_invalid() {
                if let Ok(notify_hwnd) = unsafe {
                    FindWindowExW(Some(tray_hwnd), None, w!("TrayNotifyWnd"), PCWSTR::null())
                } {
                    if !notify_hwnd.is_invalid() {
                        for tb in find_toolbar_children(notify_hwnd) {
                            let _ = Self::scan_window_for_icons(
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
                let _ = Self::scan_window_for_icons(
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
        main_tray_items.sort_by_key(|e| e.rect_left.unwrap_or(i32::MAX));
        for (i, e) in main_tray_items.iter_mut().enumerate() {
            e.source_index = i;
        }
        main_tray_items
    }

    /// One-shot quiet Explorer UIA snapshot (`Overflow` + `MainTray`) strictly for
    /// `TrayIconHost` supplemental discovery of pre-existing apps that ignore `TaskbarCreated`.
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
        let main_tray_items = Self::scan_shell_tray_main_icons(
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

    /// Targeted stateless read of pinned `Shell_TrayWnd` items strictly for single-icon
    /// `callback_message == 0` fallback resolution (does not cache a persistent pinned list).
    pub fn scan_pinned_for_host_fallback(
        &mut self,
        overflow_ignore: &[String],
        max_pinned_icons: usize,
    ) -> Vec<OverflowIconEntry> {
        if max_pinned_icons == 0 {
            return Vec::new();
        }
        let Some(uia) = self.ensure_uia() else {
            return Vec::new();
        };
        let reg_entries = read_notify_icon_settings_registry();
        let running = collect_running_process_infos(&mut self.version_cache);
        let mut unnamed_counter = 0usize;
        let mut items = Self::scan_shell_tray_main_icons(
            &uia,
            &reg_entries,
            &running,
            overflow_ignore,
            &mut unnamed_counter,
        );
        items.truncate(max_pinned_icons);
        for (i, e) in items.iter_mut().enumerate() {
            e.source_index = i;
        }
        items
    }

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
            if !(is_button
                || is_notify_icon_class(&cls)
                || aid.trim().eq_ignore_ascii_case("NotifyItemIcon")
                || is_list_item)
            {
                continue;
            }
            if !is_notify_icon_uia_candidate_in_context(
                &cls,
                &aid,
                &label,
                is_button || is_list_item,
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
        match_live_overflow_candidate(
            &candidates,
            ov_rect,
            &entry.name,
            &entry.automation_id,
            entry.is_unnamed,
            entry.source_ordinal,
            entry.unnamed_ordinal,
            entry.local_center,
        )
    }

    fn align_overflow_donor_for_settle(
        entry_name: &str,
        ov_hwnd: HWND,
        cursor_x: i32,
        cursor_y: i32,
        lx: i32,
        ly: i32,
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
            "Aligned overflow donor invisibly for fallback RMB settle"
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

    /// Phase 1 start for an explicit `OverflowIconEntry` (`supplemental_uia_icons` or single-icon
    /// `callback_message == 0` fallback).
    pub fn dispatch_right_click_start_for_entry_direct(
        &mut self,
        index: usize,
        entry: OverflowIconEntry,
        cursor_x: i32,
        cursor_y: i32,
    ) -> RightClickDispatchOutcome {
        self.active_rmb_entry = Some(entry.clone());
        debug!(
            index,
            name = %entry.name,
            source = ?entry.source,
            "Starting isolated UIA fallback RMB dispatch"
        );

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

        if entry.source == TrayIconSource::MainTray {
            let _ = wake_shell_tray_invisibly();
            set_shell_tray_hit_testable(true);
            if let Some(tray) = find_explorer_shell_tray_wnd() {
                let target_point =
                    self.resolve_main_tray_target_point(&entry, tray, entry.local_center);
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
                );
            }
            return RightClickDispatchOutcome::AwaitingHydration;
        }

        let _ = wake_shell_tray_invisibly();
        prepare_all_overflow_donors_invisibly(true);
        if !self.try_invoke_native_chevron() {
            cleanup_overflow_donors_after_rmb(true);
            sleep_shell_tray_after_overflow_wake();
            return RightClickDispatchOutcome::Failed;
        }
        prepare_all_overflow_donors_invisibly(true);
        RightClickDispatchOutcome::AwaitingHydration
    }

    pub fn dispatch_right_click_hydrate_poll(
        &mut self,
        _index: usize,
        cursor_x: i32,
        cursor_y: i32,
        is_final_attempt: bool,
    ) -> RightClickDispatchOutcome {
        let Some(entry) = self.active_rmb_entry.clone() else {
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
                );
            }
        }
        if !is_final_attempt {
            return RightClickDispatchOutcome::AwaitingHydration;
        }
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
                    );
                }
            }
        }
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
        let Some(_entry) = self.active_rmb_entry.clone() else {
            return RightClickDispatchOutcome::Failed;
        };
        match donor_kind {
            RmbDonorKind::Overflow => {
                let ov_hwnd = HWND(donor_hwnd_raw as *mut _);
                if ov_hwnd.is_invalid() || !unsafe { IsWindow(Some(ov_hwnd)).as_bool() } {
                    return RightClickDispatchOutcome::Failed;
                }
                let probe = probe_window_from_point(cursor_x, cursor_y, ov_hwnd);
                if !probe.matched_donor {
                    let ex = unsafe { GetWindowLongPtrW(ov_hwnd, GWL_EXSTYLE) } as u32;
                    let has_noredir = (ex & WS_EX_NOREDIRECTIONBITMAP.0) != 0;
                    if let Some((lx, ly)) = local_center {
                        if !(has_noredir
                            && apply_overflow_donor_hit_test_rgn_fallback(ov_hwnd, lx, ly))
                        {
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
                    }
                }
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

    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_right_click_main_tray_atomic(
        &mut self,
        _index: usize,
        cursor_x: i32,
        cursor_y: i32,
        donor_hwnd_raw: isize,
        local_center: Option<(i32, i32)>,
        target_point: Option<(i32, i32)>,
    ) -> RightClickDispatchOutcome {
        let Some(entry) = self.active_rmb_entry.clone() else {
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
        let Some((tx, ty)) = target_point
            .or_else(|| self.resolve_main_tray_target_point(&entry, tray, local_center))
        else {
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
            return RightClickDispatchOutcome::Failed;
        };

        let mut orig_pt = POINT {
            x: cursor_x,
            y: cursor_y,
        };
        let _ = unsafe { GetCursorPos(&mut orig_pt) };
        let orig = (orig_pt.x, orig_pt.y);
        let pre_inject_fg_raw = unsafe { GetForegroundWindow() }.0 as isize;
        send_atomic_main_tray_rmb((tx, ty), orig);

        RightClickDispatchOutcome::RightUpCompleted {
            donor_kind: RmbDonorKind::MainTray,
            restore_cursor: None,
            pre_inject_fg_raw,
        }
    }

    pub fn dispatch_right_click_right_down(
        &self,
        _index: usize,
        donor_kind: RmbDonorKind,
        donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    ) -> RightClickDispatchOutcome {
        send_synthetic_right_down();
        RightClickDispatchOutcome::RightDownSent {
            donor_kind,
            donor_hwnd_raw,
            restore_cursor,
            pre_inject_fg_raw,
        }
    }

    pub fn dispatch_right_click_right_up(
        &self,
        _index: usize,
        donor_kind: RmbDonorKind,
        _donor_hwnd_raw: isize,
        restore_cursor: Option<(i32, i32)>,
        pre_inject_fg_raw: isize,
    ) -> RightClickDispatchOutcome {
        send_synthetic_right_up();
        if donor_kind == RmbDonorKind::MainTray {
            if let Some((rx, ry)) = restore_cursor {
                unsafe {
                    let _ = SetCursorPos(rx, ry);
                }
            }
        }
        RightClickDispatchOutcome::RightUpCompleted {
            donor_kind,
            restore_cursor,
            pre_inject_fg_raw,
        }
    }

    /// Activates a supplemental UIA or `callback_message == 0` tray entry via left-click.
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
            return self.execute_main_tray_left_click_passthrough(entry, orig_cursor);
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

    fn execute_main_tray_left_click_passthrough(
        &mut self,
        entry: &OverflowIconEntry,
        orig_cursor: (i32, i32),
    ) -> bool {
        let _ = wake_shell_tray_invisibly();
        set_shell_tray_hit_testable(true);
        let Some(tray) = find_explorer_shell_tray_wnd()
            .filter(|h| !h.is_invalid() && unsafe { IsWindow(Some(*h)).as_bool() })
        else {
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
            return false;
        };
        let Some((tx, ty)) = self.resolve_main_tray_target_point(entry, tray, entry.local_center)
        else {
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
            return false;
        };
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifiers_keep_third_party_and_reject_system_controls() {
        assert_eq!(
            chevron_uia_match_priority("SystemTray.ChevronIconView", "", "", false),
            Some(1)
        );
        assert_eq!(classic_chevron_button_priority("Button", 1502, ""), Some(1));
        assert!(is_notify_icon_uia_candidate_in_context(
            "SystemTray.NotifyIconView",
            "NotifyItemIcon",
            "Opera",
            true,
            TrayScanContext::OverflowWindow
        ));
        assert!(is_notify_icon_uia_candidate_in_context(
            "",
            "NotifyItemIcon",
            "",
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
            "SystemTray.ChevronIconView",
            "",
            "Show hidden icons",
            true,
            TrayScanContext::ShellTrayRoot
        ));
    }

    #[test]
    fn rmb_fsm_early_cleanup_and_abort_guards() {
        assert!(should_trigger_early_donor_cleanup(
            ExternalMenuSignal::Win32MenuPopupStart,
            0
        ));
        let foreign = ExternalMenuSignal::ForeignPopupWindow {
            hwnd_raw: 0x1234,
            is_visible: true,
            is_explorer: false,
            is_aurabar: false,
        };
        assert!(!should_trigger_early_donor_cleanup(foreign, 119));
        assert!(should_trigger_early_donor_cleanup(foreign, 120));

        let mut fsm = RmbDispatchFsm::new();
        let a = fsm.handle_event(RmbDispatchEvent::BeginHydrateWait {
            index: 0,
            cursor_x: 100,
            cursor_y: 200,
            max_attempts: 2,
        });
        assert!(fsm.is_click_through_phase());
        assert!(a.contains(&RmbDispatchAction::ArmStageTimer {
            delay_ms: OVERFLOW_RMB_HYDRATE_RETRY_DELAY_MS
        }));
        let abort = fsm.handle_event(RmbDispatchEvent::Abort);
        assert!(!fsm.is_active());
        assert!(abort.contains(&RmbDispatchAction::ReleaseClickThrough));
    }

    #[test]
    fn donor_origin_and_virtual_desktop_mapping() {
        assert_eq!(
            compute_icon_local_center(
                RectPx::new(100, 200, 300, 320),
                RectPx::new(110, 210, 140, 240)
            ),
            Some((25, 25))
        );
        assert_eq!(
            compute_donor_window_origin_for_cursor(500, 600, 25, 25),
            (475, 575)
        );
        let (dx, dy) = screen_to_virtual_desktop_abs(0, 0, 0, 0, 1920, 1080);
        assert!((0..=65535).contains(&dx) && (0..=65535).contains(&dy));
    }

    #[test]
    fn merge_deduplicates_case_insensitively_and_preserves_overflow_priority() {
        let out = merge_and_deduplicate_tray_icons(
            vec![("Opera", "NotifyItemIcon", None)],
            vec![("opera", "NotifyItemIcon", Some("C:\\opera.exe")), ("NVIDIA", "nv", None)],
            |e| e.0,
            |e| e.1,
            |dst, src| {
                if dst.2.is_none() {
                    dst.2 = src.2;
                }
            },
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].2, Some("C:\\opera.exe"));
        assert_eq!(out[1].0, "NVIDIA");
    }
}
