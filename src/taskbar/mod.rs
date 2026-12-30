pub mod items;
pub mod jumplist;
pub mod layout;
pub mod popup_menu;
pub mod segment;
pub mod window_tracker;

pub use popup_menu::{show_fluent_popup_menu, PendingPopupMenu, PopupMenuCommand};
pub use crate::tray::overflow_popup::{
    show_overflow_grid_popup, OverflowGridAction, OverflowGridItem, PendingOverflowGrid,
};

pub enum MenuCommandOutcome {
    None,
    LaunchTaskManager,
    LaunchResourceMonitor,
    ToggleMonitorFlyout,
    DisableLeftSegment,
    OpenSettings(Option<crate::settings_ui::controls::SettingsSection>),
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorFlyoutRequest {
    Toggle(isize),
    Close(&'static str),
}

pub enum PendingPopup {
    Menu(PendingPopupMenu),
    LanguageMenu(PendingPopupMenu),
    OverflowGrid(PendingOverflowGrid),
}

impl PendingPopup {
    pub fn hmonitor_raw(&self) -> isize {
        match self {
            Self::Menu(m) | Self::LanguageMenu(m) => m.hmonitor_raw,
            Self::OverflowGrid(g) => g.hmonitor_raw,
        }
    }

    pub fn is_overflow(&self) -> bool {
        matches!(self, Self::OverflowGrid(_))
    }

    pub fn is_language_menu(&self) -> bool {
        matches!(self, Self::LanguageMenu(_))
    }
}

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_A, VK_N, VK_S, VK_TAB};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, IsWindow,
    IsWindowVisible, KillTimer, PostMessageW, SetCursorPos, SetTimer, SetWindowPos,
    EVENT_OBJECT_CLOAKED, EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MENUPOPUPEND, EVENT_SYSTEM_MENUPOPUPSTART, GWL_EXSTYLE,
    GWL_STYLE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, WM_CLOSE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::config::{AuraConfig, MonitorMetricGroup, ResolvedThemePalette, ThemeMode};
use crate::monitor::flyout::{
    active_monitor_flyout_hmonitor, is_monitor_flyout_open, OpenMonitorFlyoutParams,
};
use crate::monitor::items::{
    build_left_items, format_block_tooltip, MonitorItemLayout, MonitorVisualSnapshot,
};
use crate::monitor::sampler::MonitorSampler;
use crate::monitor::{MonitorSnapshot, SensorAvailability};
use crate::render::icons::IconCache;
use crate::render::RenderContext;
use crate::shyness::occlusion::{
    detect_foreground_fullscreen_monitor, does_overlay_bypass_fullscreen,
    evaluate_monitors_occlusion_with_hints_and_pending, find_active_start_or_search_window,
    find_primary_input_switcher_hwnd, find_shell_overlay_window, is_explorer_exe,
    is_input_switcher_dismiss_class, lift_shell_overlay_above_bar, query_user_notification_state,
    reposition_shell_overlay_window_aligned, set_overflow_donor_probe_active, ActiveShellOverlay,
    FullscreenMonitorInfo, LiftOverlayOutcome, MonitorOcclusionTarget, OcclusionEvaluation,
    OverlayHorizontalAlign, ShellOverlayKind, ShellOverlayWindowInfo,
};
use crate::shyness::trigger::{EdgeTriggerWindow, TriggerUiEvent};
use crate::shyness::{
    animation_frame_interval_ms, is_point_in_keep_alive_band, ShynessAction, ShynessEvent,
    ShynessState, ShynessStateMachine,
};
use crate::start_menu::handle_start_button_click;
use crate::taskbar::items::{build_center_items, CenterItemKind, CenterItemLayout, SystemButtonKind};
use crate::taskbar::jumplist::{
    launch_jump_list_target, load_app_jump_list, resolve_app_display_name,
};
use crate::taskbar::layout::{compute_monitor_layout, MonitorLayout, SegmentKind};
use crate::taskbar::popup_menu::{
    is_popup_menu_open, push_left_monitor_menu_rows, push_standard_taskbar_menu_rows, MenuGlyph,
    MenuRow, MenuRowIcon,
};
use crate::taskbar::segment::{SegmentUiEvent, SegmentWindow};
use crate::taskbar::window_tracker::{RawWinEvent, TrackedWindow};
use crate::tray::host::{
    compute_proxy_and_tray_notify_rects, should_include_supplemental_uia_icon, HostedTrayIcon,
    HostClickOutcome, MonitorRightSegmentRects, TrayClickKind, TrayClickOrigin, TrayIconKey,
};
use crate::tray::items::{build_right_items, TrayItemKind, TrayItemLayout, TrayVisualSnapshot};
use crate::tray::layout_lang::{
    capture_layout_target_hwnd_raw, enumerate_keyboard_layouts, fallback_switch_with_win_space,
    keyboard_layout_state_from_hkl, query_keyboard_layout, request_layout_switch,
    switch_to_keyboard_layout, KeyboardLayoutState,
};
use crate::tray::overflow_popup::{
    active_overflow_popup_hmonitor, close_active_overflow_grid, compute_overflow_layout,
    compute_overflow_popup_rect, is_overflow_grid_open, notify_overflow_grid_rmb_icon_dead,
    notify_overflow_grid_rmb_injected, set_active_overflow_grid_click_through,
    update_active_overflow_grid_items, TILE_ICON_SIZE_DIP, TILE_SIZE_DIP,
};
use crate::tray::pinned::{
    compute_repositioned_popup_top, compute_tray_menu_floor_y, drain_pinned_menu_events,
    is_ignored_pinned_menu_class, PinnedMenuMonitor,
};
use crate::tray::tooltip::{
    is_mouse_button_down, is_tooltip_blocked, TooltipBlockContext, TooltipHoverAction,
    TooltipHoverState,
};
use crate::tray::uia_fallback::{
    cleanup_overflow_donors_after_rmb, dismiss_and_hide_all_overflow_donors,
    dismiss_explorer_tooltips, log_tray_donor_states, match_explorer_entry_for_hosted_icon,
    prepare_all_overflow_donors_invisibly, probe_overflow_window_status, send_synthetic_right_up,
    should_invoke_chevron_to_open, ExternalMenuSignal, OverflowIconEntry,
    RightClickDispatchOutcome, RmbDispatchAction, RmbDispatchEvent, RmbDispatchFsm,
    RmbDispatchPhase, RmbDonorKind, TrayIconSource, OVERFLOW_RMB_HYDRATE_MAX_ATTEMPTS,
    OVERFLOW_RMB_HYDRATE_RETRY_DELAY_MS,
};
use crate::tray::{HostOverflowSlot, TrayService};
use crate::win32::dpi::{dip_to_px, dpi_to_scale};
use crate::win32::failsafe::{
    any_monitor_work_area_needs_release, compute_target_work_area, find_explorer_shell_tray_wnd,
    is_overflow_donor_active, is_shell_tray_hit_test_active, is_shell_tray_wake_active,
    is_work_area_release_active, request_work_area_verify_on_coordinator,
    requires_temporary_work_area_for_tray_menu, set_shell_tray_hit_testable, set_target_work_areas,
    sleep_shell_tray_after_overflow_wake, sync_target_work_areas, wake_shell_tray_invisibly,
    NativeTaskbarGuard, WORK_AREA_BAR_GAP_DIP,
};
use crate::win32::monitor::{enumerate_monitors, MonitorInfo, RectPx};
use crate::win32::window_util::{
    is_window_cloaked, launch_command, normalize_launch_id, process_image_path, send_escape_key,
    send_win_combo, send_win_key, toggle_or_activate_window, window_class_name, window_process_id,
};
use crate::win32::{
    TRAY_EVENT_AUDIO_DEVICE_CHANGED, TRAY_EVENT_HOST_CHANGED, TRAY_EVENT_NETWORK_CHANGED,
    TRAY_EVENT_NOTIFY_SETTINGS_CHANGED, TRAY_EVENT_VOLUME_CHANGED,
};

pub const STAGE1_LEFT_WIDTH_DIP: f32 = 140.0;
pub const STAGE1_PRIMARY_CENTER_WIDTH_DIP: f32 = 320.0;
pub const STAGE1_SECONDARY_CENTER_WIDTH_DIP: f32 = 220.0;
pub const STAGE1_RIGHT_WIDTH_DIP: f32 = 210.0;

/// Debounce timer ID for coalescing `EVENT_OBJECT_LOCATIONCHANGE` occlusion scans.
pub const TIMER_OCCLUSION_DEBOUNCE: usize = 900;

/// One-shot non-blocking timer ID for deferred opening when switching between shell overlays.
pub const TIMER_SYSTEM_OVERLAY_SWITCH: usize = 901;

/// One-shot timer ID verifying overlay monitor placement after launch or `SetWindowPos`.
pub const TIMER_OVERLAY_REPOSITION_VERIFY: usize = 902;

/// Minute-aligned (or second-aligned) timer updating the right-segment clock.
pub const TIMER_CLOCK: usize = 903;

/// Conditional 300ms poll detecting Alt+Shift/Win+Space inside a single window (ONLY when visible).
pub const TIMER_KEYBOARD_LAYOUT_POLL: usize = 904;

/// One-shot timer verifying `WM_INPUTLANGCHANGEREQUEST` took effect before `Win+Space` fallback.
pub const TIMER_LAYOUT_SWITCH_VERIFY: usize = 905;

/// One-shot hover timer delaying Fluent tooltip appearance by ~450ms.
pub const TIMER_TRAY_TOOLTIP: usize = 906;

/// One-shot timer polling the one-shot supplemental UIA snapshot while XAML overflow hydrates.
pub const TIMER_OVERFLOW_VERIFY: usize = 907;

/// Conditional watchdog timer sleeping `Shell_TrayWnd` back to `SW_HIDE` if an overflow donor
/// remains awake after isolated UIA fallback probing.
pub const TIMER_OVERFLOW_WAKE_GUARD: usize = 908;

/// Short non-blocking timer staging Phase 1 hydration/settle and Phase 2 pointer-wake/down/up.
pub const TIMER_OVERFLOW_RMB_STAGE: usize = 909;

/// Delayed non-blocking timer (`350ms`) hiding and restoring donor window(s) after Phase 2c `RIGHTUP`.
pub const TIMER_OVERFLOW_DONOR_CLEANUP: usize = 910;

/// Failsafe non-blocking timer (`1200ms` from `RIGHTUP`) auto-resetting stuck
/// `overflow_context_menu_active` and `ShynessStateMachine` lock if no external context menu opens.
pub const TIMER_OVERFLOW_MENU_GUARD: usize = 912;

/// Conditional `120ms` watchdog active ONLY while an external RMB context menu opened from a
/// pinned right-segment tray icon is open (0% CPU when idle).
pub const TIMER_PINNED_MENU_WATCHDOG: usize = 915;

/// One-shot delayed `TaskbarCreated` re-broadcast triggered only if `explorer.exe` restarts
/// and creates a new `Shell_TrayWnd` while `TrayIconHost` is active.
pub const TIMER_TRAY_HOST_REBROADCAST: usize = 916;

pub const TRAY_HOST_REBROADCAST_DELAY_MS: u32 = 250;

/// One-shot quiet supplemental UIA snapshot (`~500ms` after `TaskbarCreated`) to discover
/// stubborn pre-existing tray apps that ignore `TaskbarCreated` (e.g. Opera, NVIDIA).
pub const TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN: usize = 917;

pub const TRAY_HOST_SUPPLEMENTAL_SCAN_DELAY_MS: u32 = 500;
const MAX_SUPPLEMENTAL_SCAN_POSTPONES: u8 = 2;

/// One-shot post-context-menu dead-icon prune chain (`400ms`, then `+1100ms = 1500ms`)
/// catching apps that exit asynchronously after clicking "Exit"/"Quit" in their tray menu.
/// Stops automatically after the second shot (0% idle CPU).
pub const TIMER_TRAY_POST_MENU_PRUNE: usize = 918;
pub const TRAY_POST_MENU_PRUNE_FIRST_MS: u32 = 400;
pub const TRAY_POST_MENU_PRUNE_SECOND_DELTA_MS: u32 = 1100;

/// Grace window accounting for Windows 11 light-dismiss triggered before `WM_LBUTTONUP`.
pub const OVERLAY_LIGHT_DISMISS_GRACE_MS: u64 = 250;

/// Delay before sending the target overlay hotkey after dismissing the previous overlay.
pub const OVERLAY_SWITCH_DELAY_MS: u32 = 90;

/// TTL for remembering the monitor where a shell overlay button was clicked.
pub const PENDING_OVERLAY_TARGET_TTL_MS: u64 = 1000;

/// Short verification delay catching XAML first-frame repositioning after overlay launch/move.
pub const OVERLAY_REPOSITION_VERIFY_DELAY_MS: u32 = 50;

/// Follow-up verification delay catching late Start/Search opening-animation adjustments.
pub const OVERLAY_REPOSITION_FOLLOWUP_DELAY_MS: u32 = 120;

const KEYBOARD_LAYOUT_POLL_MS: u32 = 300;
const LAYOUT_SWITCH_VERIFY_MS: u32 = 80;
const TRAY_TOOLTIP_DELAY_MS: u32 = 450;
const OVERFLOW_POPULATE_RETRY_DELAY_MS: u32 = 50;
const OVERFLOW_POPULATE_MAX_RETRIES: u8 = 4;
const OVERFLOW_WAKE_GUARD_MS: u32 = 400;
const PINNED_MENU_WATCHDOG_MS: u32 = 120;
const PINNED_MENU_OPEN_GRACE_MS: u64 = 200;
const PINNED_MENU_IDLE_TIMEOUT_MS: u64 = 1500;

struct PinnedContextMenuSession {
    hmonitor_raw: isize,
    monitor_rect: RectPx,
    menu_floor_y: i32,
    _monitor: PinnedMenuMonitor,
    started_at: Instant,
    menu_opened_at: Option<Instant>,
    saw_win32_menu: bool,
    win32_menu_depth: u32,
    tracked_menu_hwnd_raw: isize,
    tracked_menu_pid: u32,
    pre_click_fg_hwnd_raw: isize,
    repositioned_once: bool,
}

fn is_window_visible_uncloaked(hwnd: HWND) -> bool {
    !hwnd.is_invalid()
        && unsafe { IsWindow(Some(hwnd)).as_bool() }
        && unsafe { IsWindowVisible(hwnd).as_bool() }
        && !is_window_cloaked(hwnd)
}

fn read_window_rect_px(hwnd: HWND) -> Option<RectPx> {
    if hwnd.is_invalid() {
        return None;
    }
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r).is_ok() } {
        Some(RectPx::from(r))
    } else {
        None
    }
}

fn is_popup_like_window(hwnd: HWND, monitor_rect: RectPx) -> bool {
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    let is_popup_style = (style & WS_POPUP.0) != 0
        || (ex_style & (WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0)) != 0;
    if !is_popup_style {
        return false;
    }
    let Some(rect) = read_window_rect_px(hwnd) else {
        return false;
    };
    rect.width() >= 16
        && rect.height() >= 16
        && (monitor_rect.height() <= 0 || rect.height() < monitor_rect.height())
}

#[derive(Debug, Clone, Copy)]
struct PendingOverflowAnchor {
    hmonitor_raw: isize,
    monitor_bounds: RectPx,
    dpi: u32,
    anchor_center_x: i32,
    anchor_top_y: i32,
}

#[derive(Debug, Clone, Copy)]
struct PendingSupplementalScan {
    retries_left: u8,
    last_overflow_count: Option<usize>,
    started_at: Instant,
}

fn should_retry_supplemental_hydration(
    fresh_overflow_count: usize,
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
    fresh_overflow_count <= 1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingOverlayTarget {
    pub kind: ShellOverlayKind,
    pub target_hmonitor_raw: isize,
    pub created_at: Instant,
    pub seen_open: bool,
    pub repositioned_once: bool,
}

impl PendingOverlayTarget {
    pub fn is_active_for(&self, kind: ShellOverlayKind, now: Instant, ttl: Duration) -> bool {
        self.kind == kind && now.saturating_duration_since(self.created_at) <= ttl
    }
}

const TIMER_DELAY_BASE: usize = 1000;
const TIMER_ANIM_BASE: usize = 2000;
const TIMER_KEEP_ALIVE_BASE: usize = 3000;
const KEEP_ALIVE_POLL_MS: u32 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DismissMethod {
    Escape,
    WinKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayTriggerKind {
    Start,
    Search,
    TaskView,
    QuickSettings,
    NotificationCenter,
}

impl From<SystemButtonKind> for OverlayTriggerKind {
    fn from(btn: SystemButtonKind) -> Self {
        match btn {
            SystemButtonKind::Start => Self::Start,
            SystemButtonKind::Search => Self::Search,
            SystemButtonKind::TaskView => Self::TaskView,
        }
    }
}

impl OverlayTriggerKind {
    pub fn to_system_button(self) -> Option<SystemButtonKind> {
        match self {
            Self::Start => Some(SystemButtonKind::Start),
            Self::Search => Some(SystemButtonKind::Search),
            Self::TaskView => Some(SystemButtonKind::TaskView),
            Self::QuickSettings | Self::NotificationCenter => None,
        }
    }

    pub fn to_shell_overlay_kind(self) -> Option<ShellOverlayKind> {
        match self {
            Self::Start => Some(ShellOverlayKind::Start),
            Self::Search => Some(ShellOverlayKind::Search),
            Self::QuickSettings => Some(ShellOverlayKind::QuickSettings),
            Self::NotificationCenter => Some(ShellOverlayKind::NotificationCenter),
            Self::TaskView => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayTriggerAction {
    NoOp,
    Dismiss(DismissMethod),
    OpenImmediate(OverlayTriggerKind),
    Switch {
        dismiss_current: Option<DismissMethod>,
        open_target: OverlayTriggerKind,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemButtonAction {
    NoOp,
    Dismiss(DismissMethod),
    OpenImmediate(SystemButtonKind),
    Switch {
        dismiss_current: Option<DismissMethod>,
        open_target: SystemButtonKind,
    },
}

/// Maps an active shell overlay to its corresponding overlay trigger button.
pub fn overlay_to_trigger(overlay: ActiveShellOverlay) -> Option<OverlayTriggerKind> {
    match overlay {
        ActiveShellOverlay::None | ActiveShellOverlay::InputSwitcher { .. } => None,
        ActiveShellOverlay::Start { .. } => Some(OverlayTriggerKind::Start),
        ActiveShellOverlay::Search { .. } => Some(OverlayTriggerKind::Search),
        ActiveShellOverlay::TaskView => Some(OverlayTriggerKind::TaskView),
        ActiveShellOverlay::QuickSettings { .. } => Some(OverlayTriggerKind::QuickSettings),
        ActiveShellOverlay::NotificationCenter { .. } => {
            Some(OverlayTriggerKind::NotificationCenter)
        }
    }
}

/// Pure helper determining whether a WinEvent batch affects the currently active (or pending)
/// shell overlay (`Start`, `Search`, `TaskView`, `QuickSettings`, `NotificationCenter`,
/// `InputSwitcher`) and therefore must bypass occlusion burst coalescing.
pub fn is_active_overlay_affected_by_events(
    active_overlay: ActiveShellOverlay,
    active_overlay_hwnd_raw: isize,
    search_lift_hwnd_raw: isize,
    has_pending_overlay: bool,
    events: &[RawWinEvent],
    foreground_changed: bool,
) -> bool {
    if !active_overlay.is_active() && !has_pending_overlay {
        return false;
    }
    if foreground_changed {
        return true;
    }
    if active_overlay_hwnd_raw != 0
        && events.iter().any(|ev| ev.hwnd_raw == active_overlay_hwnd_raw)
    {
        return true;
    }
    if search_lift_hwnd_raw != 0 && events.iter().any(|ev| ev.hwnd_raw == search_lift_hwnd_raw) {
        return true;
    }
    if has_pending_overlay
        && events.iter().any(|ev| {
            matches!(
                ev.event,
                EVENT_OBJECT_CREATE
                    | EVENT_OBJECT_SHOW
                    | EVENT_OBJECT_UNCLOAKED
                    | EVENT_OBJECT_LOCATIONCHANGE
                    | EVENT_SYSTEM_FOREGROUND
            )
        })
    {
        return true;
    }
    if active_overlay.is_active()
        && active_overlay_hwnd_raw == 0
        && events.iter().any(|ev| {
            matches!(
                ev.event,
                EVENT_OBJECT_HIDE
                    | EVENT_OBJECT_CLOAKED
                    | EVENT_OBJECT_DESTROY
                    | EVENT_OBJECT_SHOW
                    | EVENT_OBJECT_UNCLOAKED
                    | EVENT_SYSTEM_FOREGROUND
            )
        })
    {
        return true;
    }
    false
}

/// Desired `HWND_TOPMOST` policy per floating segment pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentZOrderPolicy {
    pub left_topmost: bool,
    pub center_topmost: bool,
    pub right_topmost: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FlyoutLiftVerifyState {
    kind: ShellOverlayKind,
    hwnd_raw: isize,
    opened_at: Instant,
    followup_remaining: bool,
    last_moved: bool,
    last_win_rect: Option<RectPx>,
}

/// Pure two-stage verification guard deciding whether to arm the 120ms follow-up
/// `TIMER_OVERLAY_REPOSITION_VERIFY` check after the initial 50ms check for `Start`/`Search`.
pub fn should_arm_flyout_followup_verify(
    still_active_start_or_search: bool,
    followup_remaining: bool,
    moved_on_verify: bool,
    rect_changed_or_missing: bool,
    within_animation_window: bool,
) -> bool {
    still_active_start_or_search
        && followup_remaining
        && (moved_on_verify || rect_changed_or_missing || within_animation_window)
}

/// Policy action deciding how AuraBar reacts to vertical overlap of an active shell overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayOverlapAction {
    /// Leave both the overlay window and taskbar Z-order untouched.
    None,
    /// Vertically align the overlay window above AuraBar via `SetWindowPos` (`Start` and `Search`).
    LiftWindowViaSetWindowPos,
    /// Never move the overlay window; temporarily yield ONLY the monitor's right segment to
    /// `HWND_NOTOPMOST` while the overlay overlaps `bar_top_px` (`InputSwitcher`).
    YieldRightSegmentOnly,
}

/// Pure overlap policy for active shell overlays:
/// - `Start` (`Win`) and `Search` (`Win+S`): align via `SetWindowPos`
///   (`lift_shell_overlay_above_bar`) so both share the exact same visible gap above AuraBar.
/// - `InputSwitcher` (`Win+Space`): NEVER moves `Shell_InputSwitchTopLevelWindow` via
///   `SetWindowPos`; yields ONLY the right segment (`HWND_NOTOPMOST`) when `rect.bottom > bar_top_px`.
/// - All other overlays: no vertical lift or right-segment yielding.
pub fn decide_overlay_overlap_action(
    overlay: ActiveShellOverlay,
    overlay_rect: Option<RectPx>,
    bar_top_px: i32,
) -> OverlayOverlapAction {
    match overlay {
        ActiveShellOverlay::Start { .. } | ActiveShellOverlay::Search { .. } => {
            OverlayOverlapAction::LiftWindowViaSetWindowPos
        }
        ActiveShellOverlay::InputSwitcher { .. } => {
            if overlay_rect
                .is_some_and(|r| r.width() > 0 && r.height() > 0 && r.bottom > bar_top_px)
            {
                OverlayOverlapAction::YieldRightSegmentOnly
            } else {
                OverlayOverlapAction::None
            }
        }
        _ => OverlayOverlapAction::None,
    }
}

/// Pure Z-order invariant: opening a tray context menu, native overflow flyout, or overlapping
/// `InputSwitcher` may ONLY yield Z-order on the right segment; the left and center segments NEVER
/// drop to `HWND_NOTOPMOST`.
pub fn compute_segment_zorder_policy(tray_menu_yielding_zorder: bool) -> SegmentZOrderPolicy {
    SegmentZOrderPolicy {
        left_topmost: true,
        center_topmost: true,
        right_topmost: !tray_menu_yielding_zorder,
    }
}

/// Pure guard deciding whether any `SetWindowPos(..., HWND_TOPMOST)` or `SWP_SHOWWINDOW`
/// operation is permitted on a monitor. Always returns `false` while a fullscreen game/app is
/// active on that monitor.
pub fn should_allow_monitor_topmost(fullscreen_active: bool) -> bool {
    !fullscreen_active
}

/// Pure predicate deciding whether `on_foreground_changed` / popup-close self-healing may
/// re-assert `HWND_TOPMOST` for a specific segment without interfering with an active popup menu.
pub fn should_self_heal_segment_topmost(
    state: ShynessState,
    segment_yielding_zorder: bool,
    popup_menu_open: bool,
    foreground_is_win32_menu: bool,
) -> bool {
    matches!(state, ShynessState::Visible | ShynessState::Showing)
        && !segment_yielding_zorder
        && !popup_menu_open
        && !foreground_is_win32_menu
}

/// Extends [`should_self_heal_segment_topmost`] with hard fullscreen-monitor suppression.
pub fn should_allow_monitor_self_heal_topmost(
    state: ShynessState,
    segment_yielding_zorder: bool,
    popup_menu_open: bool,
    foreground_is_win32_menu: bool,
    fullscreen_active: bool,
) -> bool {
    should_allow_monitor_topmost(fullscreen_active)
        && should_self_heal_segment_topmost(
            state,
            segment_yielding_zorder,
            popup_menu_open,
            foreground_is_win32_menu,
        )
}

/// Required atomic exit ordering when terminating a pinned tray icon RMB context-menu session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinnedRmbExitStep {
    ClearRightClickThrough,
    RestoreMonitorSegmentsTopmost,
    ReleaseShynessLockAndReevaluate,
}

pub const PINNED_RMB_EXIT_SEQUENCE: [PinnedRmbExitStep; 3] = [
    PinnedRmbExitStep::ClearRightClickThrough,
    PinnedRmbExitStep::RestoreMonitorSegmentsTopmost,
    PinnedRmbExitStep::ReleaseShynessLockAndReevaluate,
];

/// Maps an active shell overlay to its corresponding center-segment system button.
pub fn overlay_to_system_button(overlay: ActiveShellOverlay) -> Option<SystemButtonKind> {
    overlay_to_trigger(overlay).and_then(OverlayTriggerKind::to_system_button)
}

/// Resolves the overlay snapshot captured at `WM_LBUTTONDOWN`, falling back to a recently
/// light-dismissed overlay if it closed within `grace`.
pub fn resolve_overlay_on_press(
    active_overlay: ActiveShellOverlay,
    last_closed_overlay: Option<(ActiveShellOverlay, Instant)>,
    now: Instant,
    grace: Duration,
) -> ActiveShellOverlay {
    if active_overlay.is_active() {
        return active_overlay;
    }
    if let Some((closed, closed_at)) = last_closed_overlay {
        if closed.is_active() && now.saturating_duration_since(closed_at) <= grace {
            return closed;
        }
    }
    ActiveShellOverlay::None
}

fn dismiss_method_for_trigger(btn: OverlayTriggerKind) -> DismissMethod {
    match btn {
        OverlayTriggerKind::Start => DismissMethod::WinKey,
        OverlayTriggerKind::Search
        | OverlayTriggerKind::TaskView
        | OverlayTriggerKind::QuickSettings
        | OverlayTriggerKind::NotificationCenter => DismissMethod::Escape,
    }
}

/// Pure decision matrix for clicking any shell overlay trigger (`Start`, `Search`,
/// `TaskView`, `QuickSettings`, `NotificationCenter`) with Windows 11 light-dismiss awareness.
pub fn decide_overlay_trigger_action(
    overlay_on_press: ActiveShellOverlay,
    current_active: ActiveShellOverlay,
    target: OverlayTriggerKind,
) -> OverlayTriggerAction {
    let on_press_kind = overlay_to_trigger(overlay_on_press);
    let current_kind = overlay_to_trigger(current_active);

    match on_press_kind {
        Some(pressed) if pressed == target => match current_kind {
            Some(cur) if cur == target => {
                OverlayTriggerAction::Dismiss(dismiss_method_for_trigger(target))
            }
            Some(_) => OverlayTriggerAction::Dismiss(DismissMethod::Escape),
            None => OverlayTriggerAction::NoOp,
        },
        Some(_) => {
            if current_kind == Some(target) {
                OverlayTriggerAction::NoOp
            } else {
                OverlayTriggerAction::Switch {
                    dismiss_current: current_kind.map(|_| DismissMethod::Escape),
                    open_target: target,
                }
            }
        }
        None => match current_kind {
            Some(cur) if cur == target => {
                OverlayTriggerAction::Dismiss(dismiss_method_for_trigger(target))
            }
            Some(_) => OverlayTriggerAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: target,
            },
            None => OverlayTriggerAction::OpenImmediate(target),
        },
    }
}

/// Pure decision matrix for clicking a system button (`Start`, `Search`, `TaskView`)
/// with Windows 11 light-dismiss awareness.
pub fn decide_system_button_action(
    overlay_on_press: ActiveShellOverlay,
    current_active: ActiveShellOverlay,
    target: SystemButtonKind,
) -> SystemButtonAction {
    match decide_overlay_trigger_action(overlay_on_press, current_active, target.into()) {
        OverlayTriggerAction::NoOp => SystemButtonAction::NoOp,
        OverlayTriggerAction::Dismiss(m) => SystemButtonAction::Dismiss(m),
        OverlayTriggerAction::OpenImmediate(t) => {
            SystemButtonAction::OpenImmediate(t.to_system_button().unwrap_or(target))
        }
        OverlayTriggerAction::Switch {
            dismiss_current,
            open_target,
        } => SystemButtonAction::Switch {
            dismiss_current,
            open_target: open_target.to_system_button().unwrap_or(target),
        },
    }
}

/// Pure toggle / light-dismiss predicate for clicking the `РУС`/`ENG` language button.
/// Returns `true` when the language menu was open at mouse-down or just dismissed on the same
/// monitor within `grace`, so the click keeps the menu closed instead of immediately reopening it.
pub fn should_suppress_language_menu_open(
    was_open_on_press: bool,
    last_closed: Option<(isize, Instant)>,
    hmonitor_raw: isize,
    now: Instant,
    grace: Duration,
) -> bool {
    if was_open_on_press {
        return true;
    }
    if let Some((closed_hmon, closed_at)) = last_closed {
        if closed_hmon == hmonitor_raw && now.saturating_duration_since(closed_at) <= grace {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayoutVerifyMode {
    /// Cyclic MMB switch: fall back to `Win+Space` if HKL did not change from `before_hkl`.
    CyclicFallback { before_hkl: isize },
    /// Explicit Fluent language-menu switch or post-`Win+Space` close: re-read actual HKL and sync UI.
    ResyncOnly { target_hwnd_raw: isize },
}

/// Pure guard deciding whether keyboard layout indicator updates (`EVENT_SYSTEM_FOREGROUND`
/// and `TIMER_KEYBOARD_LAYOUT_POLL`) must stay frozen while a tray donor probe or external
/// tray context menu session (including `PinnedContextMenuSession`) is active.
pub fn should_freeze_keyboard_layout_updates(
    overflow_donor_probe_active: bool,
    overflow_context_menu_active: bool,
    pinned_menu_session_active: bool,
) -> bool {
    overflow_donor_probe_active || overflow_context_menu_active || pinned_menu_session_active
}

/// Applies `candidate` keyboard layout state to `current` only when tray-session freeze is inactive.
/// Returns `true` when `current` changed.
pub fn apply_keyboard_layout_if_unfrozen(
    current: &mut KeyboardLayoutState,
    candidate: KeyboardLayoutState,
    overflow_donor_probe_active: bool,
    overflow_context_menu_active: bool,
    pinned_menu_session_active: bool,
) -> bool {
    if should_freeze_keyboard_layout_updates(
        overflow_donor_probe_active,
        overflow_context_menu_active,
        pinned_menu_session_active,
    ) {
        return false;
    }
    if *current == candidate {
        return false;
    }
    *current = candidate;
    true
}

pub fn stage1_desired_widths(is_primary: bool) -> (f32, f32, f32) {
    let center = if is_primary {
        STAGE1_PRIMARY_CENTER_WIDTH_DIP
    } else {
        STAGE1_SECONDARY_CENTER_WIDTH_DIP
    };
    (STAGE1_LEFT_WIDTH_DIP, center, STAGE1_RIGHT_WIDTH_DIP)
}

/// Returns `true` when any setting that influences per-monitor target work areas (`rcWork`)
/// changed between `prev` and `next`.
pub fn config_affects_target_work_area(prev: &AuraConfig, next: &AuraConfig) -> bool {
    prev.shyness.enabled != next.shyness.enabled
        || prev.taskbar.size_preset != next.taskbar.size_preset
        || (prev.taskbar.bottom_margin_dip - next.taskbar.bottom_margin_dip).abs() > 1e-4
        || prev.tray.show_on_secondary_monitors != next.tray.show_on_secondary_monitors
        || prev.general.release_work_area != next.general.release_work_area
}

/// Pre-computes per-monitor target work areas from `monitors` and `config` before
/// `NativeTaskbarGuard::acquire` runs at startup, preventing a double work-area jump when
/// `shyness.enabled == false`.
pub fn precompute_target_work_areas_for_monitors(
    monitors: &[MonitorInfo],
    config: &AuraConfig,
) -> std::collections::HashMap<isize, RectPx> {
    let detected_fs = detect_foreground_fullscreen_monitor();
    let metrics = config.taskbar.size_preset.metrics();
    let mut targets = std::collections::HashMap::with_capacity(monitors.len());
    for mon in monitors {
        let scale = if mon.scale > 0.0 { mon.scale } else { 1.0 };
        let bar_h = dip_to_px(metrics.bar_height_dip, scale).max(24);
        let bottom_margin = dip_to_px(config.taskbar.bottom_margin_dip, scale).max(0);
        let bar_top_px = mon.bounds.bottom - bottom_margin - bar_h;
        let gap_px = dip_to_px(WORK_AREA_BAR_GAP_DIP, scale).max(1);
        let fullscreen_active = detected_fs
            .as_ref()
            .is_some_and(|fs| fs.hmonitor_raw == mon.hmonitor_raw);
        let target = compute_target_work_area(
            mon.bounds,
            true,
            config.shyness.enabled,
            fullscreen_active,
            Some(bar_top_px),
            gap_px,
        );
        targets.insert(mon.hmonitor_raw, target);
    }
    targets
}

fn segment_bit(kind: SegmentKind) -> u8 {
    match kind {
        SegmentKind::Left => 1 << 0,
        SegmentKind::Center => 1 << 1,
        SegmentKind::Right => 1 << 2,
    }
}

fn close_windows_async(hwnds: &[isize]) {
    for &raw in hwnds {
        if raw != 0 {
            let hwnd = HWND(raw as *mut _);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TooltipTarget {
    Right(TrayItemKind),
    Left(MonitorMetricGroup),
}

/// Pure lifecycle policy: never spawn the background monitor worker thread when the left
/// segment is disabled or when zero metrics are enabled.
pub fn should_run_monitor_sampler(config: &AuraConfig) -> bool {
    config.taskbar.enable_left_segment && config.monitor.any_metric_enabled()
}

/// Pure pause policy: block `MonitorSampler` indefinitely (`WaitForMultipleObjects(..., INFINITE)`)
/// whenever no eligible left-segment monitor is visible or animating.
pub fn should_pause_monitor_sampler(any_eligible_left_visible: bool) -> bool {
    !any_eligible_left_visible
}

pub struct MonitorTaskbar {
    monitor: MonitorInfo,
    base_layout: MonitorLayout,
    left: Option<SegmentWindow>,
    center: SegmentWindow,
    right: Option<SegmentWindow>,
    trigger: EdgeTriggerWindow,
    shyness: ShynessStateMachine,
    last_executed_state: ShynessState,
    fullscreen_active: bool,
    fullscreen_info: Option<FullscreenMonitorInfo>,
    popup_locked: bool,
    overlay_locked: bool,
    hovered_segments_mask: u8,
    slide_progress_permille: u16,
    anim_last_tick: Option<Instant>,
    left_items: Vec<MonitorItemLayout>,
    center_items: Vec<CenterItemLayout>,
    right_items: Vec<TrayItemLayout>,
    delay_timer_id: usize,
    anim_timer_id: usize,
    keep_alive_timer_id: usize,
    keep_alive_timer_active: bool,
}

impl MonitorTaskbar {
    #[allow(clippy::too_many_arguments)]
    fn create(
        idx: usize,
        monitor: MonitorInfo,
        coordinator_hwnd: HWND,
        config: &AuraConfig,
        palette: ResolvedThemePalette,
        tray_snapshot: &TrayVisualSnapshot,
        monitor_visual: &MonitorVisualSnapshot,
        render_ctx: &Rc<RenderContext>,
        icon_cache: &Rc<RefCell<IconCache>>,
        initially_fullscreen: Option<FullscreenMonitorInfo>,
    ) -> Result<Self> {
        let (_, center_w, _) = stage1_desired_widths(monitor.is_primary);
        let left_plan = build_left_items(
            &config.monitor,
            &config.taskbar,
            monitor.is_primary,
            monitor_visual.availability,
        );
        let desired_left_dip = left_plan.as_ref().map_or(0.0, |p| p.desired_left_dip);
        let right_plan = build_right_items(
            &config.tray,
            &config.taskbar,
            monitor.is_primary,
            tray_snapshot,
        );
        let desired_right_dip = right_plan.as_ref().map_or(0.0, |p| p.desired_right_dip);
        let base_layout = compute_monitor_layout(
            &monitor,
            &config.taskbar,
            desired_left_dip,
            center_w,
            desired_right_dip,
        );
        let initially_visible = initially_fullscreen.is_none();

        let (left, left_items) = match (base_layout.left, left_plan) {
            (Some(rect), Some(plan)) => {
                let mut win = SegmentWindow::create_with_visibility(
                    SegmentKind::Left,
                    monitor.hmonitor_raw,
                    coordinator_hwnd,
                    rect,
                    monitor.dpi_x,
                    config.appearance.clone(),
                    palette,
                    config.taskbar.size_preset,
                    Rc::clone(render_ctx),
                    Rc::clone(icon_cache),
                    initially_visible,
                )?;
                win.set_left_model(plan.items.clone(), monitor_visual.clone());
                (Some(win), plan.items)
            }
            _ => (None, Vec::new()),
        };

        let center = SegmentWindow::create_with_visibility(
            SegmentKind::Center,
            monitor.hmonitor_raw,
            coordinator_hwnd,
            base_layout.center,
            monitor.dpi_x,
            config.appearance.clone(),
            palette,
            config.taskbar.size_preset,
            Rc::clone(render_ctx),
            Rc::clone(icon_cache),
            initially_visible,
        )?;

        let (right, right_items) = match (base_layout.right, right_plan) {
            (Some(rect), Some(plan)) => {
                let mut win = SegmentWindow::create_with_visibility(
                    SegmentKind::Right,
                    monitor.hmonitor_raw,
                    coordinator_hwnd,
                    rect,
                    monitor.dpi_x,
                    config.appearance.clone(),
                    palette,
                    config.taskbar.size_preset,
                    Rc::clone(render_ctx),
                    Rc::clone(icon_cache),
                    initially_visible,
                )?;
                win.set_right_model(plan.items.clone(), tray_snapshot.clone());
                (Some(win), plan.items)
            }
            _ => (None, Vec::new()),
        };

        let mut trigger = EdgeTriggerWindow::create(
            monitor.hmonitor_raw,
            coordinator_hwnd,
            monitor.bounds,
            config.shyness.trigger_height_px,
        )?;
        let fullscreen_active = initially_fullscreen.is_some();
        if fullscreen_active {
            trigger.set_fullscreen_suppressed(true);
        }

        Ok(Self {
            monitor,
            base_layout,
            left,
            center,
            right,
            trigger,
            shyness: ShynessStateMachine::new(config.shyness.clone()),
            last_executed_state: ShynessState::Visible,
            fullscreen_active,
            fullscreen_info: initially_fullscreen,
            popup_locked: false,
            overlay_locked: false,
            hovered_segments_mask: 0,
            slide_progress_permille: 0,
            anim_last_tick: None,
            left_items,
            center_items: Vec::new(),
            right_items,
            delay_timer_id: TIMER_DELAY_BASE + idx,
            anim_timer_id: TIMER_ANIM_BASE + idx,
            keep_alive_timer_id: TIMER_KEEP_ALIVE_BASE + idx,
            keep_alive_timer_active: false,
        })
    }

    fn enter_fullscreen(&mut self, coordinator_hwnd: HWND, info: FullscreenMonitorInfo) {
        self.fullscreen_active = true;
        self.fullscreen_info = Some(info);
        self.kill_timers(coordinator_hwnd);
        if let Some(left) = &mut self.left {
            left.hide_for_fullscreen();
        }
        self.center.hide_for_fullscreen();
        if let Some(right) = &mut self.right {
            right.hide_for_fullscreen();
        }
        self.trigger.set_fullscreen_suppressed(true);
    }

    fn exit_fullscreen(&mut self, coordinator_hwnd: HWND, trigger_height_px: i32) {
        self.fullscreen_active = false;
        self.fullscreen_info = None;
        self.trigger.set_fullscreen_suppressed(false);
        self.trigger
            .update_bounds(self.monitor.bounds, trigger_height_px);

        if matches!(
            self.shyness.state(),
            ShynessState::Hidden | ShynessState::Peeking
        ) {
            self.trigger.set_active(true);
            self.trigger
                .set_fsm_hidden(self.shyness.state() == ShynessState::Hidden);
        } else {
            let y_off = self.current_y_offset_px();
            let visible = self.is_slide_visible();
            if let (Some(left), Some(rect)) = (&mut self.left, self.base_layout.left) {
                left.set_rect_with_offset(rect, y_off, self.monitor.dpi_x, visible);
                if visible && self.slide_progress_permille == 0 {
                    left.ensure_visible_topmost(rect, 0);
                }
            }
            self.center.set_rect_with_offset(
                self.base_layout.center,
                y_off,
                self.monitor.dpi_x,
                visible,
            );
            if visible && self.slide_progress_permille == 0 {
                self.center.ensure_visible_topmost(self.base_layout.center, 0);
            }
            if let (Some(right), Some(rect)) = (&mut self.right, self.base_layout.right) {
                right.set_rect_with_offset(rect, y_off, self.monitor.dpi_x, visible);
                if visible && self.slide_progress_permille == 0 {
                    right.ensure_visible_topmost(rect, 0);
                }
            }
            self.sync_keep_alive_timer(coordinator_hwnd);
        }
    }

    fn is_left_segment_visible(&self) -> bool {
        !self.fullscreen_active
            && self.left.is_some()
            && matches!(
                self.shyness.state(),
                ShynessState::Visible | ShynessState::Showing | ShynessState::Hiding
            )
    }

    fn is_right_segment_visible(&self) -> bool {
        !self.fullscreen_active
            && self.right.is_some()
            && matches!(
                self.shyness.state(),
                ShynessState::Visible | ShynessState::Showing | ShynessState::Hiding
            )
    }

    fn current_y_offset_px(&self) -> i32 {
        let max_slide_px = (self.monitor.bounds.bottom - self.base_layout.center.top).max(1) + 4;
        ((max_slide_px as f32) * (self.slide_progress_permille as f32 / 1000.0)).round() as i32
    }

    fn is_slide_visible(&self) -> bool {
        self.slide_progress_permille < 1000
    }

    fn kill_timers(&mut self, coordinator_hwnd: HWND) {
        if !coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(coordinator_hwnd), self.delay_timer_id);
                let _ = KillTimer(Some(coordinator_hwnd), self.anim_timer_id);
                let _ = KillTimer(Some(coordinator_hwnd), self.keep_alive_timer_id);
            }
        }
        self.anim_last_tick = None;
        self.keep_alive_timer_active = false;
    }

    fn poll_keep_alive_actions(&mut self) -> Vec<ShynessAction> {
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt).is_err() } {
            return Vec::new();
        }
        let in_band = is_point_in_keep_alive_band(
            self.monitor.bounds,
            self.base_layout.center.top,
            pt.x,
            pt.y,
        );
        if in_band != self.shyness.is_pointer_inside() {
            let ev = if in_band {
                ShynessEvent::SegmentPointerEnter
            } else {
                ShynessEvent::SegmentPointerLeave
            };
            self.shyness.handle_event(ev)
        } else {
            Vec::new()
        }
    }

    fn poll_keep_alive(&mut self, coordinator_hwnd: HWND) {
        let acts = self.poll_keep_alive_actions();
        if !acts.is_empty() {
            self.execute_shyness_actions(coordinator_hwnd, acts);
        }
    }

    fn sync_keep_alive_timer(&mut self, coordinator_hwnd: HWND) {
        if self.fullscreen_active {
            if self.keep_alive_timer_active {
                self.keep_alive_timer_active = false;
                if !coordinator_hwnd.is_invalid() {
                    unsafe {
                        let _ = KillTimer(Some(coordinator_hwnd), self.keep_alive_timer_id);
                    }
                }
            }
            return;
        }
        let should_poll = self.shyness.should_poll_keep_alive();
        if should_poll && !self.keep_alive_timer_active {
            // Mark active before polling immediately so nested calls never recurse.
            self.keep_alive_timer_active = true;
            if !coordinator_hwnd.is_invalid() {
                unsafe {
                    let _ = SetTimer(
                        Some(coordinator_hwnd),
                        self.keep_alive_timer_id,
                        KEEP_ALIVE_POLL_MS,
                        None,
                    );
                }
            }
            self.poll_keep_alive(coordinator_hwnd);
        } else if !should_poll && self.keep_alive_timer_active {
            self.keep_alive_timer_active = false;
            if !coordinator_hwnd.is_invalid() {
                unsafe {
                    let _ = KillTimer(Some(coordinator_hwnd), self.keep_alive_timer_id);
                }
            }
            if !self.shyness.is_occluded() {
                let on_segment = self.hovered_segments_mask != 0;
                if on_segment != self.shyness.is_pointer_inside() {
                    let ev = if on_segment {
                        ShynessEvent::SegmentPointerEnter
                    } else {
                        ShynessEvent::SegmentPointerLeave
                    };
                    let acts = self.shyness.handle_event(ev);
                    self.execute_shyness_actions(coordinator_hwnd, acts);
                }
            }
        }
    }

    fn execute_shyness_actions(&mut self, coordinator_hwnd: HWND, actions: Vec<ShynessAction>) {
        if self.fullscreen_active {
            return;
        }
        let had_trigger_activate = actions
            .iter()
            .any(|a| matches!(a, ShynessAction::SetTriggerWindowActive(true)));
        for action in actions {
            match action {
                ShynessAction::ArmShowDelayTimer { delay_ms }
                | ShynessAction::ArmHideDelayTimer { delay_ms } => {
                    unsafe {
                        let _ = SetTimer(
                            Some(coordinator_hwnd),
                            self.delay_timer_id,
                            delay_ms.max(1),
                            None,
                        );
                    }
                }
                ShynessAction::CancelDelayTimer => unsafe {
                    let _ = KillTimer(Some(coordinator_hwnd), self.delay_timer_id);
                },
                ShynessAction::StartSlideAnimation { to_hidden } => {
                    self.anim_last_tick = Some(Instant::now());
                    if !to_hidden {
                        let y_off = self.current_y_offset_px();
                        if let Some(left) = &mut self.left {
                            left.ensure_visible_topmost(
                                self.base_layout.left.unwrap_or(left.rect()),
                                y_off,
                            );
                        }
                        self.center
                            .ensure_visible_topmost(self.base_layout.center, y_off);
                        if let (Some(right), Some(rect)) = (&mut self.right, self.base_layout.right)
                        {
                            right.ensure_visible_topmost(rect, y_off);
                        }
                    }
                    let interval = animation_frame_interval_ms(self.monitor.refresh_hz);
                    unsafe {
                        let _ = SetTimer(Some(coordinator_hwnd), self.anim_timer_id, interval, None);
                    }
                }
                ShynessAction::StopSlideAnimation => {
                    unsafe {
                        let _ = KillTimer(Some(coordinator_hwnd), self.anim_timer_id);
                    }
                    self.anim_last_tick = None;
                }
                ShynessAction::SetTriggerWindowActive(active) => {
                    self.trigger.set_active(active);
                }
                ShynessAction::ApplySlideOffset { progress } => {
                    self.slide_progress_permille = progress;
                    let y_off = self.current_y_offset_px();
                    let visible = self.is_slide_visible();
                    if progress == 0 {
                        if let Some(left) = &mut self.left {
                            left.ensure_visible_topmost(
                                self.base_layout.left.unwrap_or(left.rect()),
                                0,
                            );
                        }
                        self.center
                            .ensure_visible_topmost(self.base_layout.center, 0);
                        if let (Some(right), Some(rect)) = (&mut self.right, self.base_layout.right)
                        {
                            right.ensure_visible_topmost(rect, 0);
                        }
                    } else {
                        if let Some(left) = &mut self.left {
                            left.set_slide_position(
                                self.base_layout.left.unwrap_or(left.rect()),
                                y_off,
                                visible,
                            );
                        }
                        self.center
                            .set_slide_position(self.base_layout.center, y_off, visible);
                        if let (Some(right), Some(rect)) = (&mut self.right, self.base_layout.right)
                        {
                            right.set_slide_position(rect, y_off, visible);
                        }
                    }
                }
            }
        }
        let is_hidden = self.shyness.state() == ShynessState::Hidden;
        self.trigger.set_fsm_hidden(is_hidden);
        if is_hidden && !had_trigger_activate && self.last_executed_state != ShynessState::Hidden {
            self.trigger.rearm_for_hidden();
        }
        self.sync_keep_alive_timer(coordinator_hwnd);
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_config(
        &mut self,
        coordinator_hwnd: HWND,
        config: &AuraConfig,
        palette: ResolvedThemePalette,
        tray_snapshot: &TrayVisualSnapshot,
        monitor_visual: &MonitorVisualSnapshot,
        windows: &[TrackedWindow],
        all_monitors: &[isize],
        render_ctx: &Rc<RenderContext>,
        icon_cache: &Rc<RefCell<IconCache>>,
    ) {
        self.trigger
            .update_bounds(self.monitor.bounds, config.shyness.trigger_height_px);

        let shy_actions = self.shyness.update_config(config.shyness.clone());
        self.execute_shyness_actions(coordinator_hwnd, shy_actions);

        self.sync_windows(
            coordinator_hwnd,
            windows,
            all_monitors,
            config,
            palette,
            tray_snapshot,
            monitor_visual,
            render_ctx,
            icon_cache,
        );

        if let Some(left) = &mut self.left {
            left.update_style(&config.appearance, palette, config.taskbar.size_preset);
        }
        self.center
            .update_style(&config.appearance, palette, config.taskbar.size_preset);
        if let Some(right) = &mut self.right {
            right.update_style(&config.appearance, palette, config.taskbar.size_preset);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_windows(
        &mut self,
        coordinator_hwnd: HWND,
        windows: &[TrackedWindow],
        all_monitors: &[isize],
        config: &AuraConfig,
        palette: ResolvedThemePalette,
        tray_snapshot: &TrayVisualSnapshot,
        monitor_visual: &MonitorVisualSnapshot,
        render_ctx: &Rc<RenderContext>,
        icon_cache: &Rc<RefCell<IconCache>>,
    ) {
        let left_plan = build_left_items(
            &config.monitor,
            &config.taskbar,
            self.monitor.is_primary,
            monitor_visual.availability,
        );
        let desired_left_dip = left_plan.as_ref().map_or(0.0, |p| p.desired_left_dip);

        let right_plan = build_right_items(
            &config.tray,
            &config.taskbar,
            self.monitor.is_primary,
            tray_snapshot,
        );
        let desired_right_dip = right_plan.as_ref().map_or(0.0, |p| p.desired_right_dip);

        let plan = build_center_items(
            &self.monitor,
            &config.taskbar,
            windows,
            all_monitors,
            desired_left_dip,
            desired_right_dip,
        );

        self.base_layout = compute_monitor_layout(
            &self.monitor,
            &config.taskbar,
            desired_left_dip,
            plan.desired_center_dip,
            desired_right_dip,
        );

        let y_off = self.current_y_offset_px();
        let visible = !self.fullscreen_active && self.is_slide_visible();

        match (self.base_layout.left, left_plan, &mut self.left) {
            (Some(rect), Some(lplan), Some(win)) => {
                if !self.fullscreen_active {
                    win.set_rect_with_offset(rect, y_off, self.monitor.dpi_x, visible);
                }
                self.left_items = lplan.items.clone();
                win.set_left_model(lplan.items, monitor_visual.clone());
            }
            (Some(rect), Some(lplan), None) => {
                let shifted = RectPx::new(
                    rect.left,
                    rect.top + y_off,
                    rect.right,
                    rect.bottom + y_off,
                );
                if let Ok(mut win) = SegmentWindow::create_with_visibility(
                    SegmentKind::Left,
                    self.monitor.hmonitor_raw,
                    coordinator_hwnd,
                    shifted,
                    self.monitor.dpi_x,
                    config.appearance.clone(),
                    palette,
                    config.taskbar.size_preset,
                    Rc::clone(render_ctx),
                    Rc::clone(icon_cache),
                    visible,
                ) {
                    if !visible && !self.fullscreen_active {
                        win.set_slide_position(rect, y_off, false);
                    }
                    win.set_left_model(lplan.items.clone(), monitor_visual.clone());
                    self.left_items = lplan.items;
                    self.left = Some(win);
                }
            }
            (_, _, slot @ Some(_)) => {
                *slot = None;
                self.left_items.clear();
                self.hovered_segments_mask &= !segment_bit(SegmentKind::Left);
            }
            (_, _, None) => {
                self.left_items.clear();
            }
        }

        if !self.fullscreen_active {
            self.center
                .set_rect_with_offset(self.base_layout.center, y_off, self.monitor.dpi_x, visible);
        }

        match (self.base_layout.right, right_plan, &mut self.right) {
            (Some(rect), Some(rplan), Some(win)) => {
                if !self.fullscreen_active {
                    win.set_rect_with_offset(rect, y_off, self.monitor.dpi_x, visible);
                }
                self.right_items = rplan.items.clone();
                win.set_right_model(rplan.items, tray_snapshot.clone());
            }
            (Some(rect), Some(rplan), None) => {
                let shifted = RectPx::new(
                    rect.left,
                    rect.top + y_off,
                    rect.right,
                    rect.bottom + y_off,
                );
                if let Ok(mut win) = SegmentWindow::create_with_visibility(
                    SegmentKind::Right,
                    self.monitor.hmonitor_raw,
                    coordinator_hwnd,
                    shifted,
                    self.monitor.dpi_x,
                    config.appearance.clone(),
                    palette,
                    config.taskbar.size_preset,
                    Rc::clone(render_ctx),
                    Rc::clone(icon_cache),
                    visible,
                ) {
                    if !visible && !self.fullscreen_active {
                        win.set_slide_position(rect, y_off, false);
                    }
                    win.set_right_model(rplan.items.clone(), tray_snapshot.clone());
                    self.right_items = rplan.items;
                    self.right = Some(win);
                }
            }
            (_, _, slot @ Some(_)) => {
                *slot = None;
                self.right_items.clear();
                self.hovered_segments_mask &= !segment_bit(SegmentKind::Right);
            }
            (_, _, None) => {
                self.right_items.clear();
            }
        }

        self.center_items = plan.items.clone();
        self.center
            .set_center_model(plan.items, plan.separator_x_dip);
    }

    fn update_monitor_snapshot(&mut self, snapshot: &MonitorVisualSnapshot) {
        if let Some(left) = &mut self.left {
            left.set_monitor_snapshot(snapshot.clone());
        }
    }

    fn update_tray_snapshot(&mut self, snapshot: &TrayVisualSnapshot) {
        if let Some(right) = &mut self.right {
            right.set_tray_snapshot(snapshot.clone());
        }
    }

    fn assert_topmost(&self) {
        if !should_allow_monitor_topmost(self.fullscreen_active) {
            return;
        }
        if let Some(left) = &self.left {
            left.assert_topmost();
        }
        self.center.assert_topmost();
        if let Some(right) = &self.right {
            right.assert_topmost();
        }
        self.trigger.assert_topmost_if_active();
    }

    /// Lowers ONLY the right segment to `HWND_NOTOPMOST` so external tray context menus or native
    /// overflow flyouts sit above it; left and center segments NEVER drop from `HWND_TOPMOST`.
    fn set_right_notopmost(&self) {
        if self.fullscreen_active {
            return;
        }
        if let Some(right) = &self.right {
            right.set_notopmost();
        }
    }

    fn self_heal_visible_segments_topmost(&self, right_yielding_zorder: bool) {
        if !should_allow_monitor_topmost(self.fullscreen_active) {
            return;
        }
        let policy = compute_segment_zorder_policy(right_yielding_zorder);
        if policy.left_topmost {
            if let Some(left) = &self.left {
                left.self_heal_topmost();
            }
        }
        if policy.center_topmost {
            self.center.self_heal_topmost();
        }
        if policy.right_topmost {
            if let Some(right) = &self.right {
                right.self_heal_topmost();
            }
        }
    }

    fn reset_left_hover(&self) {
        if let Some(left) = &self.left {
            left.reset_hover_and_mouse_tracking();
        }
    }

    fn reset_right_hover(&self) {
        if let Some(right) = &self.right {
            right.reset_hover_and_mouse_tracking();
        }
    }

    fn set_popup_lock_actions(&mut self, locked: bool) -> Vec<ShynessAction> {
        self.popup_locked = locked;
        let combined = self.popup_locked || self.overlay_locked;
        self.shyness.handle_event(ShynessEvent::LockChanged(combined))
    }

    fn set_overlay_lock_actions(&mut self, locked: bool) -> Vec<ShynessAction> {
        self.overlay_locked = locked;
        let combined = self.popup_locked || self.overlay_locked;
        self.shyness.handle_event(ShynessEvent::LockChanged(combined))
    }

    fn refresh_pointer_presence_actions(&mut self) -> Vec<ShynessAction> {
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt).is_err() } {
            return Vec::new();
        }
        let mut new_mask = 0u8;
        if self
            .left
            .as_ref()
            .is_some_and(|w| w.contains_screen_point(pt.x, pt.y))
        {
            new_mask |= segment_bit(SegmentKind::Left);
        }
        if self.center.contains_screen_point(pt.x, pt.y) {
            new_mask |= segment_bit(SegmentKind::Center);
        }
        if self
            .right
            .as_ref()
            .is_some_and(|w| w.contains_screen_point(pt.x, pt.y))
        {
            new_mask |= segment_bit(SegmentKind::Right);
        }

        let is_inside = if self.shyness.is_occluded() {
            is_point_in_keep_alive_band(
                self.monitor.bounds,
                self.base_layout.center.top,
                pt.x,
                pt.y,
            )
        } else {
            new_mask != 0
        };
        self.hovered_segments_mask = new_mask;

        if is_inside != self.shyness.is_pointer_inside() {
            let ev = if is_inside {
                ShynessEvent::SegmentPointerEnter
            } else {
                ShynessEvent::SegmentPointerLeave
            };
            self.shyness.handle_event(ev)
        } else {
            Vec::new()
        }
    }
}

/// Builds the per-monitor [`TrayVisualSnapshot`] so `overflow_open`, `active_quick_settings`,
/// and `active_notifications` never bleed across monitors or get overwritten by clock ticks.
pub fn build_monitor_tray_snapshot(
    base: &TrayVisualSnapshot,
    active_overlay: ActiveShellOverlay,
    extra_locked_hmonitor_raw: Option<isize>,
    overflow_open_hmonitor_raw: Option<isize>,
    monitor_hmonitor_raw: isize,
) -> TrayVisualSnapshot {
    let overlay_here = active_overlay.applies_to_monitor(monitor_hmonitor_raw)
        || extra_locked_hmonitor_raw == Some(monitor_hmonitor_raw);
    TrayVisualSnapshot {
        active_quick_settings: overlay_here
            && matches!(active_overlay, ActiveShellOverlay::QuickSettings { .. }),
        active_notifications: overlay_here
            && matches!(active_overlay, ActiveShellOverlay::NotificationCenter { .. }),
        overflow_open: overflow_open_hmonitor_raw == Some(monitor_hmonitor_raw),
        ..base.clone()
    }
}

/// Manages one floating segment set and independent Intelli-Hide FSM per connected monitor.
pub struct TaskbarManager {
    coordinator_hwnd: HWND,
    render_ctx: Rc<RenderContext>,
    icon_cache: Rc<RefCell<IconCache>>,
    monitors: Vec<MonitorTaskbar>,
    tray: TrayService,
    monitor_sampler: Option<MonitorSampler>,
    monitor_snapshot: MonitorSnapshot,
    monitor_availability: SensorAvailability,
    monitor_visual: MonitorVisualSnapshot,
    monitor_flyout_locked_hmon: Option<isize>,
    last_monitor_flyout_closed: Option<(isize, Instant)>,
    monitor_flyout_was_open_on_press: bool,
    pending_flyout_request: Option<MonitorFlyoutRequest>,
    last_fg_hwnd_raw: isize,
    active_overlay: ActiveShellOverlay,
    active_overlay_info: Option<ShellOverlayWindowInfo>,
    last_closed_overlay: Option<(ActiveShellOverlay, Instant)>,
    overlay_on_press: Option<(OverlayTriggerKind, ActiveShellOverlay)>,
    pending_overlay_switch: Option<(OverlayTriggerKind, isize)>,
    pending_overlay_target: Option<PendingOverlayTarget>,
    extra_locked_hmonitor_raw: Option<isize>,
    pending_layout_verify: Option<LayoutVerifyMode>,
    last_language_menu_closed: Option<(isize, Instant)>,
    language_menu_was_open_on_press: bool,
    tooltip_hover: TooltipHoverState<(isize, TooltipTarget)>,
    refresh_layout_on_next_debounce: bool,
    pending_supplemental_scan: Option<PendingSupplementalScan>,
    rmb_fsm: RmbDispatchFsm,
    rmb_epoch: Instant,
    rmb_started_at: Option<Instant>,
    overflow_context_menu_active: bool,
    input_switcher_lowering_hmonitor: Option<isize>,
    flyout_lift_verify: Option<FlyoutLiftVerifyState>,
    supplemental_scan_postpones: u8,
    fallback_overflow_hmonitor: Option<isize>,
    last_overflow_closed: Option<(isize, Instant)>,
    overflow_was_open_on_press: bool,
    overflow_wake_guard_active: bool,
    pinned_menu_session: Option<PinnedContextMenuSession>,
    tray_post_menu_prune_stage: u8,
    layout_poll_active: bool,
    launcher_visible: Option<bool>,
    system_is_dark: bool,
    config: AuraConfig,
}

impl TaskbarManager {
    pub fn new(
        coordinator_hwnd: HWND,
        render_ctx: Rc<RenderContext>,
        config: AuraConfig,
    ) -> Result<Self> {
        let tray = TrayService::new(
            coordinator_hwnd,
            Rc::clone(&render_ctx),
            config.tray.clock_show_seconds,
            0,
        );
        let monitor_snapshot = MonitorSnapshot::default();
        let monitor_availability = SensorAvailability::default();
        let mut monitor_visual =
            MonitorVisualSnapshot::from_snapshot(&monitor_snapshot, &config.monitor);
        monitor_visual.availability = monitor_availability;
        let mut mgr = Self {
            coordinator_hwnd,
            render_ctx,
            icon_cache: Rc::new(RefCell::new(IconCache::new())),
            monitors: Vec::new(),
            tray,
            monitor_sampler: None,
            monitor_snapshot,
            monitor_availability,
            monitor_visual,
            monitor_flyout_locked_hmon: None,
            last_monitor_flyout_closed: None,
            monitor_flyout_was_open_on_press: false,
            pending_flyout_request: None,
            last_fg_hwnd_raw: 0,
            active_overlay: ActiveShellOverlay::None,
            active_overlay_info: None,
            last_closed_overlay: None,
            overlay_on_press: None,
            pending_overlay_switch: None,
            pending_overlay_target: None,
            extra_locked_hmonitor_raw: None,
            pending_layout_verify: None,
            last_language_menu_closed: None,
            language_menu_was_open_on_press: false,
            tooltip_hover: TooltipHoverState::new(),
            refresh_layout_on_next_debounce: false,
            pending_supplemental_scan: None,
            rmb_fsm: RmbDispatchFsm::new(),
            rmb_epoch: Instant::now(),
            rmb_started_at: None,
            overflow_context_menu_active: false,
            input_switcher_lowering_hmonitor: None,
            flyout_lift_verify: None,
            supplemental_scan_postpones: 0,
            fallback_overflow_hmonitor: None,
            last_overflow_closed: None,
            overflow_was_open_on_press: false,
            overflow_wake_guard_active: false,
            pinned_menu_session: None,
            tray_post_menu_prune_stage: 0,
            layout_poll_active: false,
            launcher_visible: None,
            system_is_dark: crate::win32::dwm::query_windows_system_is_dark(),
            config,
        };
        mgr.rebuild_for_monitors()?;
        mgr.sync_monitor_sampler_lifecycle();
        mgr.arm_clock_timer();
        Ok(mgr)
    }

    pub fn system_is_dark(&self) -> bool {
        self.system_is_dark
    }

    pub fn resolved_theme(&self) -> ResolvedThemePalette {
        self.config
            .appearance
            .resolve_theme_with_system(self.system_is_dark)
    }

    /// Updates cached Windows system theme and hot-reloads all segments + visible tooltips
    /// when `theme_mode == ThemeMode::System`. Returns `true` if the active polarity changed.
    pub fn handle_system_theme_change(&mut self, new_system_is_dark: bool) -> bool {
        if self.system_is_dark == new_system_is_dark {
            return false;
        }
        self.system_is_dark = new_system_is_dark;
        if self.config.appearance.theme_mode != ThemeMode::System {
            return false;
        }
        let palette = self.resolved_theme();
        for tb in &mut self.monitors {
            if let Some(left) = &mut tb.left {
                left.update_style(&self.config.appearance, palette, self.config.taskbar.size_preset);
            }
            tb.center
                .update_style(&self.config.appearance, palette, self.config.taskbar.size_preset);
            if let Some(right) = &mut tb.right {
                right.update_style(&self.config.appearance, palette, self.config.taskbar.size_preset);
            }
        }
        self.tray
            .tooltip
            .refresh_theme_if_visible(&self.config.appearance, &palette);
        true
    }

    pub fn has_tray_host(&self) -> bool {
        self.tray.host.is_some()
    }

    pub fn tray_host_taskbar_created_msg(&self) -> Option<u32> {
        self.tray.host.as_ref().map(|h| h.taskbar_created_msg())
    }

    pub fn clear_host_overflow_tile_rects(&self) {
        if let Some(host) = &self.tray.host {
            host.clear_overflow_tile_rects();
        }
    }

    /// Handles a genuine `explorer.exe` restart (`TaskbarCreated`).
    /// Returns `true` when `TrayIconHost` should schedule a one-shot `TaskbarCreated` re-broadcast.
    pub fn on_explorer_restarted(&mut self) -> bool {
        self.reset_overflow_cache();
        self.tray.explorer_fallback_entries.clear();
        self.tray.supplemental_uia_icons.clear();
        self.supplemental_scan_postpones = 0;
        if let Some(host) = &self.tray.host {
            let changed = host.on_explorer_restarted();
            self.sync_host_icon_rects();
            changed
        } else {
            false
        }
    }

    fn is_right_yielding_for_monitor(&self, hmonitor_raw: isize) -> bool {
        self.overflow_context_menu_active
            || self.pinned_menu_session.is_some()
            || self.input_switcher_lowering_hmonitor == Some(hmonitor_raw)
    }

    fn arm_supplemental_scan_timer(&self, delay_ms: u32) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN,
                    delay_ms.max(1),
                    None,
                );
            }
        }
    }

    fn kill_supplemental_scan_timer(&self) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN);
            }
        }
    }

    fn kill_post_menu_prune_timer(&mut self) {
        self.tray_post_menu_prune_stage = 0;
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_TRAY_POST_MENU_PRUNE);
            }
        }
    }

    fn schedule_post_menu_icon_prune(&mut self) {
        if self.tray.host.is_none() || self.coordinator_hwnd.is_invalid() {
            return;
        }
        self.tray_post_menu_prune_stage = 1;
        unsafe {
            let _ = SetTimer(
                Some(self.coordinator_hwnd),
                TIMER_TRAY_POST_MENU_PRUNE,
                TRAY_POST_MENU_PRUNE_FIRST_MS,
                None,
            );
        }
    }

    fn should_use_temp_work_area_for_exe_and_name(exe: Option<&str>, name: &str) -> bool {
        if requires_temporary_work_area_for_tray_menu(exe) {
            return true;
        }
        exe.is_none() && name.to_lowercase().contains("360 total security")
    }

    fn should_use_temp_work_area_for_host_icon(&self, key: TrayIconKey) -> bool {
        let Some((exe, name)) = self
            .tray
            .host
            .as_ref()
            .and_then(|h| h.icon_exe_and_name(key))
        else {
            return false;
        };
        Self::should_use_temp_work_area_for_exe_and_name(exe.as_deref(), &name)
    }

    /// Syncs the hidden proxy `Shell_TrayWnd` and child `TrayNotifyWnd` to the primary monitor's
    /// taskbar strip and right-segment horizontal bounds (strictly hidden, no `SWP_SHOWWINDOW`).
    pub fn sync_host_proxy_bounds(&self) {
        let Some(host) = &self.tray.host else {
            return;
        };
        let Some(primary) = self
            .monitors
            .iter()
            .find(|tb| tb.monitor.is_primary)
            .or_else(|| self.monitors.first())
        else {
            return;
        };
        if primary.fullscreen_active {
            return;
        }
        let right_rect = primary.base_layout.right;
        let bar_top_px = right_rect.unwrap_or(primary.base_layout.center).top;
        let (primary_bar_rect, _) =
            compute_proxy_and_tray_notify_rects(primary.monitor.bounds, bar_top_px, right_rect);
        host.sync_proxy_bounds(primary_bar_rect, right_rect);
    }

    /// Computes exact screen-space `RectPx` for Chevron and pinned tray icons across ALL monitors
    /// with a right segment and stores them in `TrayIconHost` for multi-monitor `NIM_GETRECT`.
    pub fn sync_host_icon_rects(&self) {
        self.sync_host_proxy_bounds();
        let Some(host) = &self.tray.host else {
            return;
        };
        let mut all_rects = Vec::with_capacity(self.monitors.len());
        for tb in &self.monitors {
            let Some(rw) = &tb.right else {
                continue;
            };
            let win_rect = rw.rect();
            let scale = tb.monitor.scale;
            let mut chevron_rect = None;
            let mut pinned_rects = std::collections::HashMap::new();
            for it in &tb.right_items {
                let [l, t, r, b] = it.rect_dip;
                let px = RectPx::new(
                    win_rect.left + dip_to_px(l, scale),
                    win_rect.top + dip_to_px(t, scale),
                    win_rect.left + dip_to_px(r, scale),
                    win_rect.top + dip_to_px(b, scale),
                );
                match it.kind {
                    TrayItemKind::Chevron => chevron_rect = Some(px),
                    TrayItemKind::PinnedIcon(pin_idx) => {
                        if let Some(&key) = self.tray.host_pinned_keys.get(pin_idx) {
                            pinned_rects.insert(key, px);
                        }
                    }
                    _ => {}
                }
            }
            all_rects.push(MonitorRightSegmentRects {
                hmonitor_raw: tb.monitor.hmonitor_raw,
                monitor_bounds: tb.monitor.bounds,
                is_primary: tb.monitor.is_primary,
                chevron_rect,
                pinned_rects,
            });
        }
        host.set_monitor_right_segment_rects(all_rects);
    }

    fn populate_supplemental_uia_icons_from_snapshot(&mut self) {
        let Some(host) = &self.tray.host else {
            self.tray.supplemental_uia_icons.clear();
            return;
        };
        if self.tray.explorer_fallback_entries.is_empty() {
            self.tray.supplemental_uia_icons.clear();
            return;
        }
        // Include hidden (`NIS_HIDDEN`) hosted icons so they never resurrect as UIA ghosts.
        let hosted = host.all_icons();
        let dev_map = host.device_map();
        let mut next = Vec::new();
        for entry in &self.tray.explorer_fallback_entries {
            if should_include_supplemental_uia_icon(
                &entry.name,
                entry.exe_path.as_deref(),
                entry.is_unnamed,
                &hosted,
                &dev_map,
            ) {
                next.push(entry.clone());
            }
        }
        debug!(
            next_len = next.len(),
            explorer_total = self.tray.explorer_fallback_entries.len(),
            hosted_total = hosted.len(),
            "Populated supplemental_uia_icons from startup Explorer snapshot"
        );
        self.tray.supplemental_uia_icons = next;
    }

    fn reconcile_supplemental_uia_icons(&mut self) {
        let Some(host) = &self.tray.host else {
            self.tray.supplemental_uia_icons.clear();
            return;
        };
        if self.tray.supplemental_uia_icons.is_empty() {
            return;
        }
        // Strictly prune already-collected supplemental entries if they later register in
        // TrayIconHost (including hidden `NIS_HIDDEN` icons). Never resurrect stale entries from
        // `explorer_fallback_entries` after `NIM_DELETE` or `prune_dead_icons`.
        let hosted = host.all_icons();
        let dev_map = host.device_map();
        let prev_len = self.tray.supplemental_uia_icons.len();
        self.tray.supplemental_uia_icons.retain(|entry| {
            should_include_supplemental_uia_icon(
                &entry.name,
                entry.exe_path.as_deref(),
                entry.is_unnamed,
                &hosted,
                &dev_map,
            )
        });
        let next_len = self.tray.supplemental_uia_icons.len();
        if next_len != prev_len {
            debug!(
                prev_len,
                next_len,
                hosted_total = hosted.len(),
                "Pruned supplemental_uia_icons against TrayIconHost"
            );
        }
    }

    fn resolve_explorer_entry_for_host_icon(
        &mut self,
        key: TrayIconKey,
        for_pinned: bool,
    ) -> Option<OverflowIconEntry> {
        let (display_name, tooltip, exe_path, device_map) = {
            let host = self.tray.host.as_ref()?;
            let (disp, tip, exe) = host.icon_lookup_info(key)?;
            (disp, tip, exe, host.device_map())
        };
        if let Some(found) = match_explorer_entry_for_hosted_icon(
            &self.tray.explorer_fallback_entries,
            &display_name,
            &tooltip,
            exe_path.as_deref(),
            &device_map,
        ) {
            return Some(found.clone());
        }
        if for_pinned {
            let _probe = NativeTaskbarGuard::enter_native_tray_probe();
            let ignore = self.config.tray.overflow_ignore.clone();
            let max_pinned = self.config.tray.max_pinned_icons.max(16);
            let scanned = self
                .tray
                .uia_fallback
                .scan_pinned_for_host_fallback(&ignore, max_pinned);
            return match_explorer_entry_for_hosted_icon(
                &scanned,
                &display_name,
                &tooltip,
                exe_path.as_deref(),
                &device_map,
            )
            .cloned();
        }
        None
    }

    fn resolve_host_merged_grid_items(
        &self,
        hosted: &[HostedTrayIcon],
        supplemental: &[OverflowIconEntry],
    ) -> Vec<OverflowGridItem> {
        let mut resolved = Vec::with_capacity(hosted.len() + supplemental.len());
        let mut cache = self.icon_cache.borrow_mut();
        let wic = &self.render_ctx.wic_factory;
        for icon in hosted {
            let img = if let Some(bmp) = icon.icon.as_ref() {
                Some(Rc::clone(bmp))
            } else if let Some(path) = icon.exe_path.as_deref() {
                cache.resolve_exe_icon(wic, path).map(|ci| ci.image)
            } else {
                None
            };
            resolved.push(OverflowGridItem {
                index: resolved.len(),
                name: icon.display_name().to_string(),
                icon: img,
            });
        }
        for entry in supplemental {
            let mut image = None;
            if let Some(bytes) = entry.icon_snapshot.as_deref() {
                let key = entry
                    .snapshot_cache_key
                    .as_deref()
                    .unwrap_or(entry.name.as_str());
                image = cache.resolve_bytes_icon(wic, key, bytes).map(|ci| ci.image);
            }
            if image.is_none() {
                if let Some(path) = entry.exe_path.as_deref() {
                    image = cache.resolve_exe_icon(wic, path).map(|ci| ci.image);
                }
            }
            if image.is_none() {
                if let Some(id) = entry.aumid.as_deref() {
                    let target = format!("shell:AppsFolder\\{id}");
                    image = cache.resolve_shell_item_icon(wic, &target).map(|ci| ci.image);
                }
            }
            resolved.push(OverflowGridItem {
                index: resolved.len(),
                name: entry.name.clone(),
                icon: image,
            });
        }
        resolved
    }

    /// Re-partitions icons received by `TrayIconHost`, reconciles `supplemental_uia_icons`,
    /// updates right-segment pinned visuals, refreshes `NIM_GETRECT` coordinates, and live-updates
    /// an open overflow grid.
    pub fn sync_host_tray_icons(&mut self, windows: &[TrackedWindow]) {
        let (pinned, overflow) = {
            let Some(host) = &self.tray.host else {
                return;
            };
            host.clear_notify_posted();
            let any_shows_pinned = self.any_right_segment_shows_pinned();
            host.partition_icons(
                self.config.tray.show_pinned_icons,
                any_shows_pinned,
                self.config.tray.max_pinned_icons,
                &self.config.tray.overflow_ignore,
            )
        };
        self.reconcile_supplemental_uia_icons();

        let (changed, count_changed) = {
            let mut cache = self.icon_cache.borrow_mut();
            self.tray
                .sync_pinned_visuals_from_host(&pinned, &self.render_ctx, &mut cache)
        };
        let mut slots = Vec::with_capacity(overflow.len() + self.tray.supplemental_uia_icons.len());
        for icon in &overflow {
            slots.push(HostOverflowSlot::Hosted(icon.key));
        }
        for i in 0..self.tray.supplemental_uia_icons.len() {
            slots.push(HostOverflowSlot::SupplementalUia(i));
        }
        self.tray.host_overflow_slots = slots;

        if count_changed {
            self.sync_windows(windows);
        } else if changed {
            self.push_tray_snapshot();
            if self.tray.tooltip.is_visible() {
                if let Some((hmon, TooltipTarget::Right(kind @ TrayItemKind::PinnedIcon(_)))) =
                    self.tooltip_hover.last_hovered()
                {
                    self.show_tooltip_for_monitor_item(hmon, kind);
                }
            }
        }
        self.sync_host_icon_rects();

        if is_overflow_grid_open() {
            let items =
                self.resolve_host_merged_grid_items(&overflow, &self.tray.supplemental_uia_icons);
            let _ = update_active_overflow_grid_items(items);
        }
    }

    fn compute_item_screen_rect(&self, hmonitor_raw: isize, kind: TrayItemKind) -> Option<RectPx> {
        let tb = self
            .monitors
            .iter()
            .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;
        let rw = tb.right.as_ref()?;
        let it = tb.right_items.iter().find(|it| it.kind == kind)?;
        let [l, t, r, b] = it.rect_dip;
        let wr = rw.rect();
        let s = tb.monitor.scale;
        Some(RectPx::new(
            wr.left + dip_to_px(l, s),
            wr.top + dip_to_px(t, s),
            wr.left + dip_to_px(r, s),
            wr.top + dip_to_px(b, s),
        ))
    }

    fn invoke_host_single_icon_left_fallback(
        &mut self,
        entry: &OverflowIconEntry,
        cursor_pt: (i32, i32),
    ) {
        let is_main = entry.source == TrayIconSource::MainTray;
        if is_main {
            self.set_right_segments_click_through(true);
        }
        let _ = self
            .tray
            .uia_fallback
            .invoke_entry_left_click(entry, cursor_pt);
        if is_main {
            self.set_right_segments_click_through(false);
            self.assert_topmost();
        }
    }

    fn dispatch_host_pinned_click(
        &mut self,
        hmonitor_raw: isize,
        pin_idx: usize,
        kind: TrayClickKind,
        screen_x: i32,
        screen_y: i32,
        windows: &[TrackedWindow],
    ) {
        let Some(&key) = self.tray.host_pinned_keys.get(pin_idx) else {
            return;
        };
        let rect_opt = self.compute_item_screen_rect(hmonitor_raw, TrayItemKind::PinnedIcon(pin_idx));
        let (cx, cy) = if screen_x != 0 || screen_y != 0 {
            (screen_x, screen_y)
        } else if let Some(r) = rect_opt {
            (r.left + r.width() / 2, r.top + r.height() / 2)
        } else {
            (0, 0)
        };
        let outcome = self.tray.host.as_ref().map(|h| {
            h.dispatch_click(key, kind, cx, cy, rect_opt, TrayClickOrigin::PinnedSegment)
        });
        match outcome {
            Some(HostClickOutcome::IconDead | HostClickOutcome::IconMissing) => {
                self.sync_host_tray_icons(windows);
            }
            Some(HostClickOutcome::NoCallbackMessage) => {
                if let Some(entry) = self.resolve_explorer_entry_for_host_icon(key, true) {
                    debug!(
                        name = %entry.name,
                        ?kind,
                        "Falling back to OverflowTrayBridge LMB for pinned icon with callback_message == 0"
                    );
                    self.invoke_host_single_icon_left_fallback(&entry, (cx, cy));
                }
            }
            _ => {}
        }
    }

    /// Dispatches a direct `PostMessageW` click on an overflow grid tile in `TrayBackend::Host`
    /// (or falls back to `OverflowTrayBridge` for `SupplementalUia` and `callback_message == 0`).
    pub fn dispatch_host_overflow_click(
        &mut self,
        index: usize,
        kind: TrayClickKind,
        cursor_x: i32,
        cursor_y: i32,
        tile_rect: RectPx,
        windows: &[TrackedWindow],
    ) {
        let Some(slot) = self.tray.host_overflow_slots.get(index).copied() else {
            return;
        };
        match slot {
            HostOverflowSlot::Hosted(key) => {
                let outcome = self.tray.host.as_ref().map(|h| {
                    h.dispatch_click(
                        key,
                        kind,
                        cursor_x,
                        cursor_y,
                        Some(tile_rect),
                        TrayClickOrigin::OverflowGrid,
                    )
                });
                match outcome {
                    Some(HostClickOutcome::IconDead | HostClickOutcome::IconMissing) => {
                        self.sync_host_tray_icons(windows);
                    }
                    Some(HostClickOutcome::NoCallbackMessage) => {
                        if let Some(entry) = self.resolve_explorer_entry_for_host_icon(key, false) {
                            debug!(
                                name = %entry.name,
                                ?kind,
                                "Falling back to OverflowTrayBridge LMB for overflow icon with callback_message == 0"
                            );
                            self.invoke_host_single_icon_left_fallback(
                                &entry,
                                (cursor_x, cursor_y),
                            );
                        }
                    }
                    _ => {}
                }
            }
            HostOverflowSlot::SupplementalUia(supp_idx) => {
                if let Some(entry) = self.tray.supplemental_uia_icons.get(supp_idx).cloned() {
                    self.invoke_host_single_icon_left_fallback(&entry, (cursor_x, cursor_y));
                }
            }
        }
    }

    pub fn on_windows_destroyed(
        &mut self,
        destroyed_hwnds: &[isize],
        tracked_window_destroyed: bool,
        windows: &[TrackedWindow],
    ) {
        for &destroyed in destroyed_hwnds {
            self.invalidate_icon_hwnd(destroyed);
        }
        if !destroyed_hwnds.is_empty() {
            let (matched_tray_hwnd, pruned) = match &self.tray.host {
                Some(host) => {
                    let matched = host.has_any_hwnd(destroyed_hwnds);
                    let pruned = if matched || tracked_window_destroyed {
                        host.prune_dead_icons()
                    } else {
                        false
                    };
                    (matched, pruned)
                }
                None => (false, false),
            };
            if pruned {
                self.sync_host_tray_icons(windows);
            } else if matched_tray_hwnd {
                self.schedule_post_menu_icon_prune();
            }
        }
    }

    fn open_overflow_hmonitor(&self) -> Option<isize> {
        self.fallback_overflow_hmonitor
            .or_else(active_overflow_popup_hmonitor)
    }

    fn tray_snapshot_for_monitor(
        &self,
        base: &TrayVisualSnapshot,
        hmonitor_raw: isize,
    ) -> TrayVisualSnapshot {
        build_monitor_tray_snapshot(
            base,
            self.active_overlay,
            self.extra_locked_hmonitor_raw,
            self.open_overflow_hmonitor(),
            hmonitor_raw,
        )
    }

    fn any_right_segment_shows_pinned(&self) -> bool {
        self.config.tray.show_pinned_icons
            && self.config.tray.max_pinned_icons > 0
            && self.monitors.iter().any(|tb| {
                tb.right.is_some()
                    && (tb.monitor.is_primary
                        || self.config.tray.show_pinned_on_secondary_monitors)
            })
    }

    fn current_tray_snapshot(&self) -> TrayVisualSnapshot {
        self.tray.build_snapshot(self.active_overlay, false)
    }

    fn arm_clock_timer(&self) {
        if !self.coordinator_hwnd.is_invalid() && self.config.tray.show_clock {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_CLOCK,
                    self.tray.next_clock_interval_ms.max(50),
                    None,
                );
            }
        } else if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_CLOCK);
            }
        }
    }

    fn compute_should_pause_monitor_sampler(&self) -> bool {
        if is_monitor_flyout_open() || self.monitor_flyout_locked_hmon.is_some() {
            return false;
        }
        let any_eligible_visible = self
            .monitors
            .iter()
            .any(MonitorTaskbar::is_left_segment_visible);
        should_pause_monitor_sampler(any_eligible_visible)
    }

    pub fn take_pending_flyout_request(&mut self) -> Option<MonitorFlyoutRequest> {
        self.pending_flyout_request.take()
    }

    pub fn monitor_snapshot_and_config(
        &self,
    ) -> (
        MonitorSnapshot,
        crate::config::AppearanceConfig,
        ResolvedThemePalette,
        crate::config::MonitorConfig,
    ) {
        (
            self.monitor_snapshot.clone(),
            self.config.appearance.clone(),
            self.resolved_theme(),
            self.config.monitor.clone(),
        )
    }

    /// Prepares monitor lock, enables `detailed_mode` on `MonitorSampler`, and collects geometry
    /// needed to lazily open `AuraBarMonitorFlyout` strictly outside any `RefCell` borrow.
    pub fn prepare_open_monitor_flyout(
        &mut self,
        hmonitor_raw: isize,
    ) -> Option<OpenMonitorFlyoutParams> {
        let Some(tb) = self
            .monitors
            .iter()
            .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
        else {
            return None;
        };
        if tb.fullscreen_active || !tb.is_left_segment_visible() {
            return None;
        }
        let left_rect = tb.left.as_ref()?.rect();
        let monitor_bounds = tb.monitor.bounds;
        let dpi = tb.monitor.dpi_x;

        if let Some(prev_hmon) = self.monitor_flyout_locked_hmon.replace(hmonitor_raw) {
            if prev_hmon != hmonitor_raw {
                self.set_monitor_lock(prev_hmon, false);
            }
        }
        self.set_monitor_lock(hmonitor_raw, true);
        if let Some(sampler) = &self.monitor_sampler {
            sampler.set_detailed_mode(true);
            sampler.set_paused(false);
        }

        Some(OpenMonitorFlyoutParams {
            coordinator_hwnd: self.coordinator_hwnd,
            hmonitor_raw,
            monitor_bounds,
            dpi,
            anchor_left_x: left_rect.left,
            bar_top_px: left_rect.top,
            render_ctx: Rc::clone(&self.render_ctx),
            appearance: self.config.appearance.clone(),
            palette: self.resolved_theme(),
            monitor_cfg: self.config.monitor.clone(),
            snapshot: self.monitor_snapshot.clone(),
        })
    }

    /// Releases flyout monitor lock and disables `detailed_mode` when `AuraBarMonitorFlyout` closes.
    pub fn on_monitor_flyout_closed(&mut self, closed_hmon: isize) {
        if is_monitor_flyout_open() {
            return;
        }
        self.last_monitor_flyout_closed = Some((closed_hmon, Instant::now()));
        let unlock_hmon = self.monitor_flyout_locked_hmon.take().unwrap_or(closed_hmon);
        if let Some(sampler) = &self.monitor_sampler {
            sampler.set_detailed_mode(false);
        }
        self.set_monitor_lock(unlock_hmon, false);
        self.refresh_pointer_presence(unlock_hmon);
        self.sync_monitor_sampler_pause();
    }

    fn sync_monitor_sampler_pause(&self) {
        if let Some(sampler) = &self.monitor_sampler {
            sampler.set_paused(self.compute_should_pause_monitor_sampler());
        }
    }

    fn sync_monitor_sampler_lifecycle(&mut self) {
        if should_run_monitor_sampler(&self.config) {
            let paused = self.compute_should_pause_monitor_sampler();
            if let Some(sampler) = &self.monitor_sampler {
                sampler.update_config(self.config.monitor.clone());
                sampler.set_paused(paused);
            } else {
                self.monitor_sampler =
                    MonitorSampler::start(self.coordinator_hwnd, self.config.monitor.clone(), paused);
            }
        } else {
            self.monitor_sampler = None;
            self.monitor_snapshot = MonitorSnapshot::default();
            self.monitor_availability = SensorAvailability::default();
            let mut vis = MonitorVisualSnapshot::from_snapshot(
                &self.monitor_snapshot,
                &self.config.monitor,
            );
            vis.availability = self.monitor_availability;
            self.monitor_visual = vis;
        }
    }

    /// Consumes a `WM_APP_MONITOR_UPDATED` signal from the background `MonitorSampler`.
    /// Relayouts segments ONLY when physical [`SensorAvailability`] changed; numeric ticks
    /// repaint only the left segment with zero geometry churn.
    pub fn handle_monitor_updated(&mut self, windows: &[TrackedWindow]) {
        let Some(snap) = self
            .monitor_sampler
            .as_ref()
            .map(MonitorSampler::latest_snapshot)
        else {
            return;
        };
        let next_visual = MonitorVisualSnapshot::from_snapshot(&snap, &self.config.monitor);
        let avail_changed = next_visual.availability != self.monitor_availability;
        self.monitor_snapshot = snap;
        self.monitor_availability = next_visual.availability;
        self.monitor_visual = next_visual;

        if avail_changed {
            self.sync_windows(windows);
        } else {
            for tb in &mut self.monitors {
                tb.update_monitor_snapshot(&self.monitor_visual);
            }
        }

        if self.tray.tooltip.is_visible() {
            if let Some((hmon, TooltipTarget::Left(group))) = self.tooltip_hover.last_hovered() {
                self.show_left_tooltip_for_monitor(hmon, group);
            }
        }
    }

    fn sync_layout_poll_timer(&mut self) {
        self.sync_monitor_sampler_pause();
        let should_poll = self.config.tray.show_keyboard_layout
            && self.monitors.iter().any(MonitorTaskbar::is_right_segment_visible);
        if should_poll && !self.layout_poll_active {
            self.layout_poll_active = true;
            if !self.coordinator_hwnd.is_invalid() {
                unsafe {
                    let _ = SetTimer(
                        Some(self.coordinator_hwnd),
                        TIMER_KEYBOARD_LAYOUT_POLL,
                        KEYBOARD_LAYOUT_POLL_MS,
                        None,
                    );
                }
            }
        } else if !should_poll && self.layout_poll_active {
            self.layout_poll_active = false;
            if !self.coordinator_hwnd.is_invalid() {
                unsafe {
                    let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_KEYBOARD_LAYOUT_POLL);
                }
            }
        }
    }

    fn current_tooltip_block_context(&self) -> TooltipBlockContext {
        let (left_button_down, right_button_down) = is_mouse_button_down();
        TooltipBlockContext {
            overflow_context_menu_active: self.overflow_context_menu_active || self.rmb_fsm.is_active(),
            pinned_menu_session_active: self.pinned_menu_session.is_some(),
            popup_menu_open: is_popup_menu_open() || is_monitor_flyout_open(),
            overflow_grid_open: self.fallback_overflow_hmonitor.is_some() || is_overflow_grid_open(),
            left_button_down,
            right_button_down,
        }
    }

    fn cancel_tooltip(&mut self) {
        self.tooltip_hover.on_hide();
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_TRAY_TOOLTIP);
            }
        }
        self.tray.hide_tooltip();
    }

    fn reset_right_segments_hover_and_tooltip(&mut self) {
        self.cancel_tooltip();
        for tb in &self.monitors {
            tb.reset_left_hover();
            tb.reset_right_hover();
        }
    }

    /// Resets right-segment hover/tooltip tracking and self-heals visible segments' `HWND_TOPMOST`
    /// right after any AuraBar popup menu or overflow grid closes.
    pub fn reset_after_popup_or_menu_close(&mut self) {
        self.reset_right_segments_hover_and_tooltip();
        self.on_foreground_changed();
    }

    /// Consumes the one-shot flag requesting an extra keyboard-layout refresh on the 60ms
    /// occlusion debounce after `InputSwitcher` (`Win+Space`) closes.
    pub fn take_refresh_layout_on_debounce(&mut self) -> bool {
        std::mem::take(&mut self.refresh_layout_on_next_debounce)
    }

    fn refresh_keyboard_layout_immediately(&mut self) {
        if !self.config.tray.show_keyboard_layout || self.is_keyboard_layout_frozen() {
            return;
        }
        if self.tray.refresh_keyboard_layout(self.last_fg_hwnd_raw) {
            self.sync_active_overlay_highlights();
            for tb in &self.monitors {
                if tb.is_right_segment_visible() {
                    if let Some(right) = &tb.right {
                        right.paint_now();
                    }
                }
            }
        }
    }

    /// Synchronously refreshes the active window's keyboard layout (`РУС`/`ENG`) and paints the
    /// target monitor's right segment D2D surface strictly BEFORE `ShowWindow(SW_SHOWNOACTIVATE)`
    /// so the very first revealed frame already displays the current language.
    fn prepare_monitor_for_show(&mut self, mon_idx: usize) {
        if self.config.tray.show_keyboard_layout && !self.is_keyboard_layout_frozen() {
            if self.tray.refresh_keyboard_layout(self.last_fg_hwnd_raw) {
                self.sync_active_overlay_highlights();
            }
        }
        if let Some(tb) = self.monitors.get(mon_idx) {
            if let Some(left) = &tb.left {
                if let Some(sampler) = &self.monitor_sampler {
                    sampler.set_paused(false);
                }
                left.paint_now();
            }
            if let Some(right) = &tb.right {
                right.paint_now();
            }
        }
    }

    /// Cleans up any stale pinned/overflow context-menu state when a monitor enters `Hidden` and
    /// guarantees the monitor's 2px bottom trigger window has clean invariants (`is_hovered = false`,
    /// no `WS_EX_TRANSPARENT`, `LWA_ALPHA = 1`, `HWND_TOPMOST`).
    fn on_monitor_entered_hidden(&mut self, mon_idx: usize) {
        let Some(hmon) = self.monitors.get(mon_idx).map(|tb| tb.monitor.hmonitor_raw) else {
            return;
        };
        let grid_open = is_overflow_grid_open();
        let had_pinned_for_mon = self
            .pinned_menu_session
            .as_ref()
            .is_some_and(|s| s.hmonitor_raw == hmon);

        if had_pinned_for_mon {
            let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
            if let Some(session) = self.pinned_menu_session.take() {
                if !self.coordinator_hwnd.is_invalid() {
                    unsafe {
                        let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_PINNED_MENU_WATCHDOG);
                    }
                }
                drop(session._monitor);
            }
            self.tray.uia_fallback.clear_active_rmb_entry();
            if !grid_open {
                let abort_actions = self.rmb_fsm.handle_event(RmbDispatchEvent::Abort);
                self.execute_rmb_actions(abort_actions);
                self.overflow_context_menu_active = false;
            }
            self.release_rmb_click_through();
            if let Some(tb) = self.monitors.get_mut(mon_idx) {
                tb.popup_locked = false;
                tb.assert_topmost();
            }
            self.reset_right_segments_hover_and_tooltip();
            debug!(
                hmonitor = hmon,
                "Cleared pinned context-menu state on monitor transition to Hidden"
            );
        } else if self.overflow_context_menu_active
            && !grid_open
            && self.pinned_menu_session.is_none()
        {
            self.overflow_context_menu_active = false;
            self.release_rmb_click_through();
            for tb in &self.monitors {
                tb.assert_topmost();
            }
            self.reset_right_segments_hover_and_tooltip();
        }

        if self
            .tooltip_hover
            .last_hovered()
            .is_some_and(|(tip_hmon, _)| tip_hmon == hmon)
            || (!self.monitors.iter().any(MonitorTaskbar::is_right_segment_visible)
                && !self.monitors.iter().any(MonitorTaskbar::is_left_segment_visible))
        {
            self.cancel_tooltip();
        }
        if let Some(tb) = self.monitors.get_mut(mon_idx) {
            tb.trigger.rearm_for_hidden();
        }
    }

    fn execute_monitor_shyness_actions(&mut self, mon_idx: usize, actions: Vec<ShynessAction>) {
        if mon_idx >= self.monitors.len() || self.monitors[mon_idx].fullscreen_active {
            return;
        }
        let prev_state = self.monitors[mon_idx].last_executed_state;
        let was_hidden = !self.monitors[mon_idx].is_slide_visible()
            || matches!(prev_state, ShynessState::Hidden | ShynessState::Peeking);
        let will_reveal = actions.iter().any(|a| {
            matches!(
                a,
                ShynessAction::StartSlideAnimation { to_hidden: false }
                    | ShynessAction::ApplySlideOffset { progress: 0 }
            )
        });
        if was_hidden && will_reveal {
            self.prepare_monitor_for_show(mon_idx);
        }
        let coord = self.coordinator_hwnd;
        self.monitors[mon_idx].execute_shyness_actions(coord, actions);
        let new_state = self.monitors[mon_idx].shyness.state();
        self.monitors[mon_idx].last_executed_state = new_state;
        if new_state == ShynessState::Hidden && prev_state != ShynessState::Hidden {
            self.on_monitor_entered_hidden(mon_idx);
        }
        if new_state != prev_state {
            self.sync_monitor_sampler_pause();
        }
    }

    fn show_tooltip_target(&mut self, hmonitor_raw: isize, target: TooltipTarget) {
        match target {
            TooltipTarget::Right(kind) => self.show_tooltip_for_monitor_item(hmonitor_raw, kind),
            TooltipTarget::Left(group) => self.show_left_tooltip_for_monitor(hmonitor_raw, group),
        }
    }

    fn show_left_tooltip_for_monitor(&mut self, hmonitor_raw: isize, group: MonitorMetricGroup) {
        if is_tooltip_blocked(self.current_tooltip_block_context()) {
            self.cancel_tooltip();
            return;
        }
        let Some(tb) = self
            .monitors
            .iter()
            .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
        else {
            self.cancel_tooltip();
            return;
        };
        let Some(left_win) = &tb.left else {
            self.cancel_tooltip();
            return;
        };
        if !tb.is_left_segment_visible() {
            self.cancel_tooltip();
            return;
        }
        let Some(item) = tb.left_items.iter().find(|it| it.group == group) else {
            self.cancel_tooltip();
            return;
        };
        let text = format_block_tooltip(group, &self.monitor_snapshot);
        if text.trim().is_empty() {
            self.cancel_tooltip();
            return;
        }
        let [l, _, r, _] = item.rect_dip;
        let anchor_cx = left_win.rect().left + dip_to_px((l + r) * 0.5, tb.monitor.scale);
        let anchor_top = left_win.rect().top;
        let palette = self.resolved_theme();
        self.tray.tooltip.show_or_update(
            tb.monitor.bounds,
            tb.monitor.dpi_x,
            anchor_cx,
            anchor_top,
            &text,
            &self.config.appearance,
            &palette,
        );
        self.tooltip_hover.set_visible(self.tray.tooltip.is_visible());
    }

    fn show_tooltip_for_monitor_item(&mut self, hmonitor_raw: isize, kind: TrayItemKind) {
        if is_tooltip_blocked(self.current_tooltip_block_context()) {
            self.cancel_tooltip();
            return;
        }
        let Some(tb) = self
            .monitors
            .iter()
            .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
        else {
            self.cancel_tooltip();
            return;
        };
        let Some(right_win) = &tb.right else {
            self.cancel_tooltip();
            return;
        };
        if !tb.is_right_segment_visible() {
            self.cancel_tooltip();
            return;
        }
        let Some(item) = tb.right_items.iter().find(|it| it.kind == kind) else {
            self.cancel_tooltip();
            return;
        };
        let [l, _, r, _] = item.rect_dip;
        let anchor_cx = right_win.rect().left + dip_to_px((l + r) * 0.5, tb.monitor.scale);
        let anchor_top = right_win.rect().top;
        let palette = self.resolved_theme();
        self.tray.show_tooltip(
            tb.monitor.bounds,
            tb.monitor.dpi_x,
            anchor_cx,
            anchor_top,
            kind,
            &self.config.appearance,
            &palette,
        );
        self.tooltip_hover.set_visible(self.tray.tooltip.is_visible());
    }

    fn push_tray_snapshot(&mut self) {
        let base = self.current_tray_snapshot();
        let active_overlay = self.active_overlay;
        let extra_locked = self.extra_locked_hmonitor_raw;
        let overflow_hmon = self.open_overflow_hmonitor();
        for tb in &mut self.monitors {
            let mon_snap = build_monitor_tray_snapshot(
                &base,
                active_overlay,
                extra_locked,
                overflow_hmon,
                tb.monitor.hmonitor_raw,
            );
            tb.update_tray_snapshot(&mon_snap);
        }
    }

    fn push_tray_snapshot_and_relayout_if_needed(&mut self, windows: &[TrackedWindow]) {
        let prev_time_len = self.tray.clock.time_text.len();
        let prev_date_len = self.tray.clock.date_text.len();
        let prev_lang_len = self.tray.layout_lang.short_code.len();
        let base = self.current_tray_snapshot();
        let needs_resize = base.clock_time.len() != prev_time_len
            || base.clock_date.len() != prev_date_len
            || base.lang_code.len() != prev_lang_len;
        if needs_resize {
            self.sync_windows(windows);
        } else {
            let active_overlay = self.active_overlay;
            let extra_locked = self.extra_locked_hmonitor_raw;
            let overflow_hmon = self.open_overflow_hmonitor();
            for tb in &mut self.monitors {
                let mon_snap = build_monitor_tray_snapshot(
                    &base,
                    active_overlay,
                    extra_locked,
                    overflow_hmon,
                    tb.monitor.hmonitor_raw,
                );
                tb.update_tray_snapshot(&mon_snap);
            }
        }
    }

    fn trigger_overlay_hotkey(&self, target: OverlayTriggerKind) {
        match target {
            OverlayTriggerKind::Start => handle_start_button_click(&self.config.start_menu),
            OverlayTriggerKind::Search => send_win_combo(VK_S),
            OverlayTriggerKind::TaskView => send_win_combo(VK_TAB),
            OverlayTriggerKind::QuickSettings => send_win_combo(VK_A),
            OverlayTriggerKind::NotificationCenter => send_win_combo(VK_N),
        }
    }

    fn arm_overlay_verify_timer_ms(&self, delay_ms: u32) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_OVERLAY_REPOSITION_VERIFY,
                    delay_ms.max(1),
                    None,
                );
            }
        }
    }

    fn arm_overlay_verify_timer(&self) {
        self.arm_overlay_verify_timer_ms(OVERLAY_REPOSITION_VERIFY_DELAY_MS);
    }

    fn kill_overlay_verify_timer(&self) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERLAY_REPOSITION_VERIFY);
            }
        }
    }

    fn clear_pending_overlay_target(&mut self) {
        self.pending_overlay_target = None;
        if self.flyout_lift_verify.is_none() {
            self.kill_overlay_verify_timer();
        }
    }

    fn arm_overflow_verify_timer(&self, delay_ms: u32) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_OVERFLOW_VERIFY,
                    delay_ms.max(1),
                    None,
                );
            }
        }
    }

    fn kill_overflow_verify_timer(&self) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERFLOW_VERIFY);
            }
        }
    }

    fn arm_overflow_rmb_stage_timer(&self, delay_ms: u32) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_OVERFLOW_RMB_STAGE,
                    delay_ms.max(1),
                    None,
                );
            }
        }
    }

    fn kill_overflow_rmb_stage_timer(&self) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERFLOW_RMB_STAGE);
            }
        }
    }

    fn arm_overflow_donor_cleanup_timer(&self, delay_ms: u32) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_OVERFLOW_DONOR_CLEANUP,
                    delay_ms.max(1),
                    None,
                );
            }
        }
    }

    fn kill_overflow_donor_cleanup_timer(&self) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERFLOW_DONOR_CLEANUP);
            }
        }
    }

    fn arm_overflow_menu_guard_timer(&self, delay_ms: u32) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_OVERFLOW_MENU_GUARD,
                    delay_ms.max(1),
                    None,
                );
            }
        }
    }

    fn kill_overflow_menu_guard_timer(&self) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERFLOW_MENU_GUARD);
            }
        }
    }

    fn rmb_now_ms(&self) -> u64 {
        self.rmb_epoch.elapsed().as_millis() as u64
    }

    /// Returns `true` while AuraBar is internally waking `0x3027E` (`TopLevelWindowForOverflowXamlIsland`)
    /// to collect the one-shot supplemental UIA snapshot or dispatch fallback RMB Phases 1–3 (`is_donor_busy`).
    pub fn is_overflow_donor_probe_active(&self) -> bool {
        self.pending_supplemental_scan.is_some()
            || self.rmb_fsm.is_donor_busy()
            || is_overflow_donor_active()
    }

    fn sync_overflow_donor_probe_flag(&self) {
        set_overflow_donor_probe_active(self.is_overflow_donor_probe_active());
    }

    /// Lightweight re-suppression of `0x3027E` during internal probing without running `EnumWindows`.
    pub fn maintain_overflow_donor_suppression_if_probing(&self) {
        if self.pending_supplemental_scan.is_some() || self.rmb_fsm.is_preparing_overflow_donor() {
            prepare_all_overflow_donors_invisibly(self.rmb_fsm.is_preparing_overflow_donor());
        }
    }

    fn sync_overflow_wake_guard(&mut self) {
        let should_guard = (is_shell_tray_wake_active()
            || is_shell_tray_hit_test_active()
            || is_overflow_donor_active())
            && self.pending_supplemental_scan.is_none()
            && !self.rmb_fsm.is_donor_busy();
        if should_guard && !self.overflow_wake_guard_active {
            self.overflow_wake_guard_active = true;
            if !self.coordinator_hwnd.is_invalid() {
                unsafe {
                    let _ = SetTimer(
                        Some(self.coordinator_hwnd),
                        TIMER_OVERFLOW_WAKE_GUARD,
                        OVERFLOW_WAKE_GUARD_MS,
                        None,
                    );
                }
            }
        } else if !should_guard && self.overflow_wake_guard_active {
            self.overflow_wake_guard_active = false;
            if !self.coordinator_hwnd.is_invalid() {
                unsafe {
                    let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERFLOW_WAKE_GUARD);
                }
            }
        }
    }

    fn finish_overflow_wake_if_closed(&mut self) {
        if self.pending_supplemental_scan.is_none()
            && !self.rmb_fsm.is_donor_busy()
            && (is_shell_tray_wake_active()
                || is_shell_tray_hit_test_active()
                || is_overflow_donor_active())
        {
            dismiss_and_hide_all_overflow_donors();
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
        }
        self.sync_overflow_wake_guard();
    }

    fn begin_pending_overlay_open(
        &mut self,
        target: OverlayTriggerKind,
        target_hmonitor_raw: isize,
    ) {
        let kind = target.to_shell_overlay_kind();
        if let Some(kind) = kind {
            let fg_hwnd = unsafe { GetForegroundWindow() };
            let fg_hmon = if !fg_hwnd.is_invalid() {
                unsafe { MonitorFromWindow(fg_hwnd, MONITOR_DEFAULTTONEAREST).0 as isize }
            } else {
                0
            };
            debug!(
                ?kind,
                target_hmonitor = target_hmonitor_raw,
                fg_hmonitor = fg_hmon,
                ttl_ms = PENDING_OVERLAY_TARGET_TTL_MS,
                "Recorded pending_overlay_target for overlay trigger click"
            );
            self.pending_overlay_target = Some(PendingOverlayTarget {
                kind,
                target_hmonitor_raw,
                created_at: Instant::now(),
                seen_open: false,
                repositioned_once: false,
            });
            if matches!(
                kind,
                ShellOverlayKind::QuickSettings | ShellOverlayKind::NotificationCenter
            ) {
                self.extra_locked_hmonitor_raw = Some(target_hmonitor_raw);
            } else {
                self.extra_locked_hmonitor_raw = None;
            }
            self.arm_overlay_verify_timer();
        } else {
            self.extra_locked_hmonitor_raw = None;
            self.clear_pending_overlay_target();
        }
        self.trigger_overlay_hotkey(target);
    }

    fn fallback_start_hmonitor_raw(&self) -> isize {
        let ttl = Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS);
        let now = Instant::now();
        if let Some(pending) = self.pending_overlay_target {
            if pending.is_active_for(ShellOverlayKind::Start, now, ttl) {
                return pending.target_hmonitor_raw;
            }
        }
        0
    }

    fn apply_pending_overlay_reposition(
        &mut self,
        eval: &mut OcclusionEvaluation,
        targets: &[MonitorOcclusionTarget],
    ) {
        let Some(mut pending) = self.pending_overlay_target else {
            return;
        };
        let ttl = Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS);
        if !pending.is_active_for(pending.kind, Instant::now(), ttl) {
            debug!(
                kind = ?pending.kind,
                target_hmonitor = pending.target_hmonitor_raw,
                "pending_overlay_target expired"
            );
            self.clear_pending_overlay_target();
            return;
        }
        if eval.active_overlay == ActiveShellOverlay::TaskView {
            return;
        }

        let overlay_hwnd_raw = if matches!(
            pending.kind,
            ShellOverlayKind::Start | ShellOverlayKind::Search
        ) {
            find_active_start_or_search_window(pending.kind)
                .map(|i| i.hwnd_raw)
                .or_else(|| {
                    eval.overlay_info
                        .as_ref()
                        .filter(|i| i.overlay.kind() == Some(pending.kind))
                        .map(|i| i.hwnd_raw)
                })
                .or_else(|| {
                    find_shell_overlay_window(pending.kind, self.launcher_visible)
                        .map(|i| i.hwnd_raw)
                })
        } else {
            eval.overlay_info
                .as_ref()
                .filter(|i| i.overlay.kind() == Some(pending.kind))
                .map(|i| i.hwnd_raw)
                .or_else(|| {
                    find_shell_overlay_window(pending.kind, self.launcher_visible)
                        .map(|i| i.hwnd_raw)
                })
        };

        if let Some(hwnd_raw) = overlay_hwnd_raw.filter(|&h| h != 0) {
            pending.seen_open = true;
            if let Some(dst_tb) = self
                .monitors
                .iter()
                .find(|m| m.monitor.hmonitor_raw == pending.target_hmonitor_raw)
            {
                let dst_bounds = dst_tb.monitor.bounds;
                let dst_bar_top = dst_tb.base_layout.center.top;
                let hwnd = HWND(hwnd_raw as *mut _);
                let cur_hmon =
                    unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize };
                if cur_hmon != pending.target_hmonitor_raw {
                    let align = match pending.kind {
                        ShellOverlayKind::QuickSettings
                        | ShellOverlayKind::NotificationCenter => OverlayHorizontalAlign::RightEdge,
                        _ => OverlayHorizontalAlign::Center,
                    };
                    if let Some(new_rect) = reposition_shell_overlay_window_aligned(
                        pending.kind,
                        hwnd,
                        pending.target_hmonitor_raw,
                        dst_bounds,
                        dst_bar_top,
                        align,
                    ) {
                        pending.repositioned_once = true;
                        self.arm_overlay_verify_timer();
                        *eval = evaluate_monitors_occlusion_with_hints_and_pending(
                            targets,
                            self.launcher_visible,
                            pending.target_hmonitor_raw,
                            Some(pending.kind),
                        );
                        if eval.active_overlay.kind() == Some(pending.kind)
                            && eval.active_overlay.hmonitor_raw()
                                != Some(pending.target_hmonitor_raw)
                        {
                            debug!(
                                kind = ?pending.kind,
                                expected_hmon = pending.target_hmonitor_raw,
                                actual_overlay = ?eval.active_overlay,
                                moved_rect = ?new_rect,
                                "Overlay monitor differs immediately after SetWindowPos; verify timer armed"
                            );
                        }
                    }
                }
            }
            self.pending_overlay_target = Some(pending);
        } else if pending.seen_open && !eval.active_overlay.is_active() {
            self.clear_pending_overlay_target();
        }
    }

    pub fn set_initial_launcher_visible(&mut self, visible: Option<bool>) {
        self.launcher_visible = visible;
    }

    pub fn is_launcher_marked_visible(&self) -> bool {
        self.launcher_visible == Some(true)
    }

    pub fn sync_launcher_visibility_from_query(&mut self, visible: Option<bool>) {
        if let Some(v) = visible {
            if self.launcher_visible != Some(v) {
                debug!(
                    from = ?self.launcher_visible,
                    to = v,
                    "Synchronized launcher_visible via IAppVisibility::IsLauncherVisible"
                );
                self.launcher_visible = Some(v);
            }
        }
    }

    pub fn handle_launcher_visibility_change(&mut self, visible: bool) {
        debug!(
            visible,
            prev = ?self.launcher_visible,
            "Handling WM_APP_LAUNCHER_VISIBILITY"
        );
        self.launcher_visible = Some(visible);
        if visible {
            self.arm_overlay_verify_timer();
        }
        self.evaluate_occlusions();
    }

    fn cancel_pending_overlay_switch(&mut self) {
        self.pending_overlay_switch = None;
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_SYSTEM_OVERLAY_SWITCH);
            }
        }
    }

    fn schedule_overlay_switch(&mut self, target: OverlayTriggerKind, target_hmonitor_raw: isize) {
        self.cancel_pending_overlay_switch();
        self.pending_overlay_switch = Some((target, target_hmonitor_raw));
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_SYSTEM_OVERLAY_SWITCH,
                    OVERLAY_SWITCH_DELAY_MS,
                    None,
                );
            }
        }
        debug!(
            ?target,
            target_hmonitor = target_hmonitor_raw,
            delay_ms = OVERLAY_SWITCH_DELAY_MS,
            "Scheduled deferred system overlay switch"
        );
    }

    fn sync_active_overlay_highlights(&mut self) {
        let base = self.current_tray_snapshot();
        let active_overlay = self.active_overlay;
        let extra_locked = self.extra_locked_hmonitor_raw;
        let overflow_hmon = self.open_overflow_hmonitor();
        for tb in &mut self.monitors {
            let active_btn = if active_overlay.applies_to_monitor(tb.monitor.hmonitor_raw) {
                overlay_to_system_button(active_overlay)
            } else {
                None
            };
            tb.center.set_active_system_button(active_btn);
            let mon_snap = build_monitor_tray_snapshot(
                &base,
                active_overlay,
                extra_locked,
                overflow_hmon,
                tb.monitor.hmonitor_raw,
            );
            tb.update_tray_snapshot(&mon_snap);
        }
    }

    pub fn kill_all_timers(&mut self) {
        self.cancel_pending_overlay_switch();
        self.flyout_lift_verify = None;
        self.clear_pending_overlay_target();
        self.cancel_tooltip();
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_CLOCK);
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_KEYBOARD_LAYOUT_POLL);
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_LAYOUT_SWITCH_VERIFY);
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERFLOW_VERIFY);
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERFLOW_WAKE_GUARD);
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERFLOW_RMB_STAGE);
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERFLOW_DONOR_CLEANUP);
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERFLOW_MENU_GUARD);
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_PINNED_MENU_WATCHDOG);
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_TRAY_HOST_REBROADCAST);
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN);
            }
        }
        self.kill_post_menu_prune_timer();
        self.layout_poll_active = false;
        self.pending_layout_verify = None;
        self.last_language_menu_closed = None;
        self.language_menu_was_open_on_press = false;
        self.monitor_flyout_was_open_on_press = false;
        if is_monitor_flyout_open() || self.monitor_flyout_locked_hmon.is_some() {
            self.pending_flyout_request = Some(MonitorFlyoutRequest::Close("display_change"));
        }
        self.pending_supplemental_scan = None;
        self.rmb_fsm = RmbDispatchFsm::new();
        self.rmb_started_at = None;
        self.overflow_context_menu_active = false;
        self.input_switcher_lowering_hmonitor = None;
        self.flyout_lift_verify = None;
        self.supplemental_scan_postpones = 0;
        self.last_overflow_closed = None;
        self.overflow_was_open_on_press = false;
        self.overflow_wake_guard_active = false;
        self.pinned_menu_session = None;
        let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
        self.tray.uia_fallback.clear_active_rmb_entry();
        set_overflow_donor_probe_active(false);
        for tb in &mut self.monitors {
            tb.kill_timers(self.coordinator_hwnd);
        }
    }

    pub fn rebuild_for_monitors(&mut self) -> Result<()> {
        self.kill_all_timers();
        dismiss_and_hide_all_overflow_donors();
        sleep_shell_tray_after_overflow_wake();
        self.overlay_on_press = None;
        self.clear_pending_overlay_target();
        self.monitors.clear();

        let detected = enumerate_monitors();
        let detected_fs = detect_foreground_fullscreen_monitor();
        info!(count = detected.len(), "Building taskbar segments for monitors");
        let snap = self.current_tray_snapshot();

        for (idx, mon) in detected.into_iter().enumerate() {
            let mon_fs = detected_fs.as_ref().and_then(|fs| {
                if fs.hmonitor_raw == mon.hmonitor_raw
                    && !does_overlay_bypass_fullscreen(self.active_overlay, mon.hmonitor_raw)
                {
                    Some(fs.clone())
                } else {
                    None
                }
            });
            if let Some(ref fs_info) = mon_fs {
                info!(
                    hmonitor = format_args!("0x{:X}", mon.hmonitor_raw),
                    hwnd = format_args!("0x{:X}", fs_info.hwnd_raw),
                    class = %fs_info.class_name,
                    process = %fs_info.process_name,
                    quns_state = ?fs_info.quns_state,
                    style = format_args!("0x{:08X}", fs_info.style),
                    is_zoomed = fs_info.is_zoomed,
                    rect = ?fs_info.rect,
                    "Monitor entered fullscreen suppression mode (monitor rebuild)"
                );
            }
            let mon_snap = self.tray_snapshot_for_monitor(&snap, mon.hmonitor_raw);
            let tb = MonitorTaskbar::create(
                idx,
                mon,
                self.coordinator_hwnd,
                &self.config,
                self.resolved_theme(),
                &mon_snap,
                &self.monitor_visual,
                &self.render_ctx,
                &self.icon_cache,
                mon_fs,
            )?;
            self.monitors.push(tb);
        }
        self.sync_active_overlay_highlights();
        self.sync_host_icon_rects();
        self.sync_target_work_areas("monitor_rebuild");
        self.arm_clock_timer();
        self.sync_layout_poll_timer();
        Ok(())
    }

    pub fn invalidate_icon_hwnd(&self, hwnd_raw: isize) {
        self.icon_cache.borrow_mut().invalidate_hwnd(hwnd_raw);
    }

    /// Returns `true` while keyboard layout indicator updates must remain frozen
    /// (`overflow_donor_probe_active`, `overflow_context_menu_active`, or active
    /// `PinnedContextMenuSession`).
    pub fn is_keyboard_layout_frozen(&self) -> bool {
        should_freeze_keyboard_layout_updates(
            self.is_overflow_donor_probe_active()
                || crate::shyness::occlusion::is_overflow_donor_probe_active(),
            self.overflow_context_menu_active,
            self.pinned_menu_session.is_some(),
        )
    }

    pub fn set_last_foreground_hwnd(&mut self, hwnd_raw: isize) {
        if self.is_keyboard_layout_frozen() {
            return;
        }
        self.last_fg_hwnd_raw = hwnd_raw;
    }

    pub fn reset_overflow_cache(&mut self) {
        self.tray.uia_fallback.reset_cache();
    }

    pub fn set_fallback_overflow_active(&mut self, hmonitor_raw: isize, active: bool) {
        self.fallback_overflow_hmonitor = if active { Some(hmonitor_raw) } else { None };
        if active {
            self.cancel_tooltip();
        }
        self.sync_active_overlay_highlights();
        if let Some(tb) = self
            .monitors
            .iter()
            .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
        {
            if tb.is_right_segment_visible() {
                if let Some(right) = &tb.right {
                    right.paint_now();
                }
            }
        }
    }

    pub fn is_any_monitor_fullscreen(&self) -> bool {
        self.monitors.iter().any(|tb| tb.fullscreen_active)
    }

    /// Lightweight foreground probe deciding whether any monitor is entering or exiting
    /// fullscreen suppression right now (used by `AppCoordinator` to bypass burst coalescing).
    pub fn has_fullscreen_transition_pending(&self) -> bool {
        let live_fs_hmon = detect_foreground_fullscreen_monitor().map(|fs| fs.hmonitor_raw);
        self.monitors.iter().any(|tb| {
            let want_fs = live_fs_hmon == Some(tb.monitor.hmonitor_raw)
                && !does_overlay_bypass_fullscreen(self.active_overlay, tb.monitor.hmonitor_raw);
            want_fs != tb.fullscreen_active
        })
    }

    /// Re-asserts `HWND_TOPMOST` on AuraBar's trigger strips and visible segments after a native
    /// Windows taskbar window attempted to reveal itself behind AuraBar.
    pub fn reassert_topmost_after_native_taskbar_event(&self) {
        let live_fs_hmon = detect_foreground_fullscreen_monitor().map(|fs| fs.hmonitor_raw);
        for tb in &self.monitors {
            let mon_fs = tb.fullscreen_active
                || (live_fs_hmon == Some(tb.monitor.hmonitor_raw)
                    && !does_overlay_bypass_fullscreen(
                        self.active_overlay,
                        tb.monitor.hmonitor_raw,
                    ));
            if !should_allow_monitor_topmost(mon_fs) {
                continue;
            }
            let right_yielding = self.is_right_yielding_for_monitor(tb.monitor.hmonitor_raw);
            match tb.shyness.state() {
                ShynessState::Hidden | ShynessState::Peeking => {
                    tb.trigger.assert_topmost_if_active();
                }
                ShynessState::Visible | ShynessState::Showing => {
                    tb.self_heal_visible_segments_topmost(right_yielding);
                }
                _ => {}
            }
        }
    }

    fn set_right_segments_click_through(&mut self, enabled: bool) {
        let pinned_hmon = self.pinned_menu_session.as_ref().map(|s| s.hmonitor_raw);
        for tb in &mut self.monitors {
            if enabled {
                let target_mon = tb.monitor.is_primary
                    || self.fallback_overflow_hmonitor == Some(tb.monitor.hmonitor_raw)
                    || pinned_hmon == Some(tb.monitor.hmonitor_raw);
                if target_mon {
                    if let Some(right) = &mut tb.right {
                        right.set_click_through(true);
                    }
                }
            } else if let Some(right) = &mut tb.right {
                right.set_click_through(false);
            }
        }
    }

    fn release_rmb_click_through(&mut self) {
        set_active_overflow_grid_click_through(false);
        self.set_right_segments_click_through(false);
    }

    /// Toggles `overflow_context_menu_active`: cancels taskbar tooltips and temporarily lowers
    /// ONLY the right segment from `HWND_TOPMOST` so donor windows (`Shell_TrayWnd` / overflow island)
    /// and external tray context menus sit reliably on top (including under `uiAccess="true"`).
    /// Left and center segments NEVER drop to `HWND_NOTOPMOST`.
    pub fn set_overflow_context_menu_active(&mut self, active: bool) {
        if self.overflow_context_menu_active == active {
            if !active {
                self.release_rmb_click_through();
                if self.pinned_menu_session.is_none() {
                    for tb in &self.monitors {
                        if !self.is_right_yielding_for_monitor(tb.monitor.hmonitor_raw) {
                            tb.assert_topmost();
                        } else {
                            tb.self_heal_visible_segments_topmost(true);
                        }
                    }
                }
            }
            return;
        }
        self.overflow_context_menu_active = active;
        debug!(active, "Updated overflow_context_menu_active");
        if active {
            self.cancel_tooltip();
            for tb in &self.monitors {
                tb.set_right_notopmost();
            }
        } else {
            self.release_rmb_click_through();
            self.reset_right_segments_hover_and_tooltip();
            if self.pinned_menu_session.is_none() {
                for tb in &self.monitors {
                    if !self.is_right_yielding_for_monitor(tb.monitor.hmonitor_raw) {
                        tb.assert_topmost();
                    } else {
                        tb.self_heal_visible_segments_topmost(true);
                    }
                }
            }
            self.schedule_post_menu_icon_prune();
        }
    }

    fn perform_rmb_donor_cleanup(
        &mut self,
        donor_kind: RmbDonorKind,
        restore_cursor: Option<(i32, i32)>,
        send_inactive: bool,
    ) {
        if let Some((rx, ry)) = restore_cursor {
            let mut cur = POINT::default();
            if unsafe { GetCursorPos(&mut cur).is_ok() }
                && ((cur.x - rx).abs() > 2 || (cur.y - ry).abs() > 2)
            {
                let inside_tray = find_explorer_shell_tray_wnd().is_some_and(|tray| {
                    let mut r = windows::Win32::Foundation::RECT::default();
                    let got_rect = unsafe { GetWindowRect(tray, &mut r).is_ok() };
                    got_rect
                        && cur.x >= r.left
                        && cur.x < r.right
                        && cur.y >= r.top
                        && cur.y < r.bottom
                });
                if inside_tray {
                    unsafe {
                        let _ = SetCursorPos(rx, ry);
                    }
                }
            }
        }

        let used_overflow_donor = donor_kind == RmbDonorKind::Overflow;
        let used_shell_tray_donor = donor_kind == RmbDonorKind::MainTray;

        // End any temporary tray-menu rcWork reservation BEFORE sleeping Shell_TrayWnd so
        // `tray_wake_verify` scheduled by `sleep_shell_tray_after_overflow_wake` verifies 1080px.
        let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();

        if used_overflow_donor || is_overflow_donor_active() {
            cleanup_overflow_donors_after_rmb(send_inactive);
        }
        if used_shell_tray_donor || is_shell_tray_hit_test_active() || is_shell_tray_wake_active() {
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
            dismiss_explorer_tooltips();
        }
        let duration_ms = self
            .rmb_started_at
            .map_or(0, |s| s.elapsed().as_millis());
        debug!(
            duration_ms,
            used_overflow_donor,
            used_shell_tray_donor,
            send_inactive,
            "Phase 3: finished overflow RMB donor cleanup"
        );
        log_tray_donor_states("rmb_after");
    }

    fn compute_tray_menu_floor_for_monitor(
        &self,
        hmonitor_raw: isize,
    ) -> Option<(HMONITOR, RectPx, i32)> {
        let tb = self
            .monitors
            .iter()
            .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;
        let mon_rect = tb.monitor.bounds;
        let right_rect = tb
            .base_layout
            .right
            .or_else(|| tb.right.as_ref().map(|w| w.rect()))
            .unwrap_or(tb.base_layout.center);
        let menu_floor_y = compute_tray_menu_floor_y(right_rect, mon_rect);
        Some((HMONITOR(hmonitor_raw as *mut _), mon_rect, menu_floor_y))
    }

    fn is_pinned_session_menu_alive(session: &PinnedContextMenuSession) -> bool {
        if session.saw_win32_menu {
            return session.win32_menu_depth > 0;
        }
        if session.tracked_menu_hwnd_raw != 0 {
            let tracked = HWND(session.tracked_menu_hwnd_raw as *mut _);
            return is_window_visible_uncloaked(tracked);
        }
        false
    }

    /// Best-effort single reposition check for a newly opened tray context menu popup that still
    /// extends below `menu_floor_y` (`right_segment_rect.top - 4`).
    /// Calmly ignores `ERROR_ACCESS_DENIED` from antivirus/self-protected processes.
    fn try_reposition_pinned_popup_above_bar(
        &mut self,
        candidate_hwnd_raw: isize,
        is_win32_menu: bool,
    ) {
        let Some((session_hmon, session_mon_rect, session_floor_y)) =
            self.pinned_menu_session.as_ref().and_then(|s| {
                if s.repositioned_once {
                    None
                } else {
                    Some((s.hmonitor_raw, s.monitor_rect, s.menu_floor_y))
                }
            })
        else {
            return;
        };

        let menu_hwnd = if is_win32_menu {
            let direct = if candidate_hwnd_raw != 0 {
                Some(HWND(candidate_hwnd_raw as *mut _))
            } else {
                None
            }
            .filter(|&h| is_window_visible_uncloaked(h) && window_class_name(h) == "#32768");

            direct.or_else(|| {
                unsafe { FindWindowW(w!("#32768"), PCWSTR::null()) }
                    .ok()
                    .filter(|&h| is_window_visible_uncloaked(h))
            })
        } else if candidate_hwnd_raw != 0 {
            let h = HWND(candidate_hwnd_raw as *mut _);
            if is_window_visible_uncloaked(h) {
                Some(h)
            } else {
                None
            }
        } else {
            None
        };

        let Some(menu_hwnd) = menu_hwnd else {
            return;
        };
        let Some(menu_rect) = read_window_rect_px(menu_hwnd) else {
            return;
        };
        if menu_rect.width() < 16 || menu_rect.height() < 16 {
            return;
        }

        let popup_hmon_raw =
            unsafe { MonitorFromWindow(menu_hwnd, MONITOR_DEFAULTTONEAREST).0 as isize };
        let (target_mon_rect, target_floor_y) = if popup_hmon_raw == session_hmon {
            (session_mon_rect, session_floor_y)
        } else if let Some((_, mon_rect, floor_y)) =
            self.compute_tray_menu_floor_for_monitor(popup_hmon_raw)
        {
            (mon_rect, floor_y)
        } else {
            (session_mon_rect, session_floor_y)
        };

        let Some(new_top) =
            compute_repositioned_popup_top(menu_rect, target_floor_y, target_mon_rect)
        else {
            return;
        };

        if let Some(sess) = self.pinned_menu_session.as_mut() {
            sess.repositioned_once = true;
        }

        let res = unsafe {
            SetWindowPos(
                menu_hwnd,
                None,
                menu_rect.left,
                new_top,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
        match res {
            Ok(()) => debug!(
                hwnd = format_args!("0x{:X}", menu_hwnd.0 as isize),
                old_rect = ?menu_rect,
                new_top,
                menu_floor_y = target_floor_y,
                "Repositioned tray context menu popup above right segment"
            ),
            Err(err) => debug!(
                hwnd = format_args!("0x{:X}", menu_hwnd.0 as isize),
                old_rect = ?menu_rect,
                new_top,
                menu_floor_y = target_floor_y,
                error = %err,
                "Best-effort SetWindowPos on tray context menu popup denied/failed; ignoring"
            ),
        }
    }

    fn try_adopt_live_pinned_menu(&mut self) -> bool {
        let Some((pre_fg, mon_rect, already_tracking)) =
            self.pinned_menu_session.as_ref().map(|s| {
                (
                    s.pre_click_fg_hwnd_raw,
                    s.monitor_rect,
                    s.saw_win32_menu || s.tracked_menu_hwnd_raw != 0,
                )
            })
        else {
            return false;
        };
        if already_tracking {
            return false;
        }

        // First probe live Win32 popup menus (`#32768`) even if MENUPOPUPSTART fired before our hook.
        if let Ok(menu_hwnd) = unsafe { FindWindowW(w!("#32768"), PCWSTR::null()) } {
            if is_window_visible_uncloaked(menu_hwnd) {
                let menu_raw = menu_hwnd.0 as isize;
                let pid = window_process_id(menu_hwnd);
                if let Some(sess) = self.pinned_menu_session.as_mut() {
                    sess.saw_win32_menu = true;
                    sess.win32_menu_depth = sess.win32_menu_depth.max(1);
                    sess.tracked_menu_hwnd_raw = menu_raw;
                    sess.tracked_menu_pid = pid;
                    if sess.menu_opened_at.is_none() {
                        sess.menu_opened_at = Some(Instant::now());
                    }
                }
                self.try_reposition_pinned_popup_above_bar(menu_raw, true);
                let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
                self.on_overflow_external_menu_started(ExternalMenuSignal::Win32MenuPopupStart);
                return true;
            }
        }

        // Next check foreground window for custom (Qt/CEF/Electron/WinUI/XAML) popup menus.
        let fg = unsafe { GetForegroundWindow() };
        let fg_raw = fg.0 as isize;
        if fg_raw != 0 && fg_raw != pre_fg && is_window_visible_uncloaked(fg) {
            let our_pid = unsafe { GetCurrentProcessId() };
            let pid = window_process_id(fg);
            let is_aurabar = pid == 0 || pid == our_pid;
            let cls = window_class_name(fg);
            if !is_aurabar && !is_ignored_pinned_menu_class(&cls) {
                let exe_path = process_image_path(pid);
                let is_explorer = is_explorer_exe(exe_path.as_deref());
                let is_known_menu_cls = cls == "#32768" || cls == "Xaml_WindowedPopupClass";
                if is_known_menu_cls || (!is_explorer && is_popup_like_window(fg, mon_rect)) {
                    let is_win32 = cls == "#32768";
                    if let Some(sess) = self.pinned_menu_session.as_mut() {
                        if is_win32 {
                            sess.saw_win32_menu = true;
                            sess.win32_menu_depth = sess.win32_menu_depth.max(1);
                        }
                        sess.tracked_menu_hwnd_raw = fg_raw;
                        sess.tracked_menu_pid = pid;
                        if sess.menu_opened_at.is_none() {
                            sess.menu_opened_at = Some(Instant::now());
                        }
                    }
                    self.try_reposition_pinned_popup_above_bar(fg_raw, is_win32);
                    let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
                    let signal = if is_win32 {
                        ExternalMenuSignal::Win32MenuPopupStart
                    } else {
                        ExternalMenuSignal::ForeignPopupWindow {
                            hwnd_raw: fg_raw,
                            is_visible: true,
                            is_explorer: is_explorer && !is_known_menu_cls,
                            is_aurabar: false,
                        }
                    };
                    self.on_overflow_external_menu_started(signal);
                    return true;
                }
            }
        }
        false
    }

    fn reset_stuck_overflow_context_menu(&mut self) {
        let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
        debug!(
            was_active = self.overflow_context_menu_active,
            fallback_hmon = ?self.fallback_overflow_hmonitor,
            has_pinned_session = self.pinned_menu_session.is_some(),
            "Auto-resetting stuck overflow_context_menu_active after 1200ms menu guard timeout"
        );
        if self.pinned_menu_session.is_some() {
            let _ = self.try_adopt_live_pinned_menu();
            if let Some(session) = self.pinned_menu_session.as_ref() {
                if Self::is_pinned_session_menu_alive(session) {
                    debug!(
                        tracked_hwnd = format_args!("0x{:X}", session.tracked_menu_hwnd_raw),
                        saw_win32_menu = session.saw_win32_menu,
                        win32_menu_depth = session.win32_menu_depth,
                        "1200ms menu guard fired while pinned tray menu is still visibly open; preserving right-segment yield"
                    );
                    self.release_rmb_click_through();
                    return;
                }
            }
            self.end_pinned_context_menu_session();
            return;
        }
        self.release_rmb_click_through();
        self.set_overflow_context_menu_active(false);
        if let Some(hmon) = self.fallback_overflow_hmonitor {
            self.set_monitor_lock(hmon, false);
            self.refresh_pointer_presence(hmon);
        } else {
            let len = self.monitors.len();
            for i in 0..len {
                if self.monitors[i].popup_locked {
                    let acts = self.monitors[i].set_popup_lock_actions(false);
                    self.execute_monitor_shyness_actions(i, acts);
                }
            }
        }
        close_active_overflow_grid();
    }

    fn end_pinned_context_menu_session(&mut self) {
        let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
        let Some(session) = self.pinned_menu_session.take() else {
            return;
        };
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_PINNED_MENU_WATCHDOG);
            }
        }
        drop(session._monitor);
        self.tray.uia_fallback.clear_active_rmb_entry();
        let grid_open = is_overflow_grid_open();
        if !grid_open {
            let abort_actions = self.rmb_fsm.handle_event(RmbDispatchEvent::Abort);
            self.execute_rmb_actions(abort_actions);
        }

        // Strict atomic exit order (`PINNED_RMB_EXIT_SEQUENCE`):
        // 1) Strip WS_EX_TRANSPARENT from right segment (and reset hover/tooltip state).
        self.release_rmb_click_through();
        self.reset_right_segments_hover_and_tooltip();

        // 2) Restore HWND_TOPMOST on the monitor's segments unconditionally (clears lowered_notopmost).
        if !grid_open {
            self.overflow_context_menu_active = false;
        }
        if !grid_open {
            for tb in &self.monitors {
                if !self.is_right_yielding_for_monitor(tb.monitor.hmonitor_raw) {
                    tb.assert_topmost();
                } else {
                    tb.self_heal_visible_segments_topmost(true);
                }
            }
        }

        // 3) Only AFTER click-through is cleared and HWND_TOPMOST is restored, release
        //    LockChanged(false) and re-evaluate occlusion + cursor presence.
        self.set_monitor_lock(session.hmonitor_raw, false);
        self.evaluate_occlusions();
        self.refresh_pointer_presence(session.hmonitor_raw);
        self.schedule_post_menu_icon_prune();
        debug!(
            hmonitor = session.hmonitor_raw,
            saw_win32_menu = session.saw_win32_menu,
            tracked_hwnd = format_args!("0x{:X}", session.tracked_menu_hwnd_raw),
            repositioned_once = session.repositioned_once,
            elapsed_ms = session.started_at.elapsed().as_millis(),
            "Ended pinned tray icon context-menu session (1:clear WS_EX_TRANSPARENT, 2:restore HWND_TOPMOST, 3:LockChanged=false)"
        );
    }

    fn begin_pinned_right_click(
        &mut self,
        hmonitor_raw: isize,
        pin_index: usize,
        cursor_x: i32,
        cursor_y: i32,
        windows: &[TrackedWindow],
    ) {
        self.cancel_tooltip();
        self.end_pinned_context_menu_session();
        self.finish_overflow_donor_cleanup();
        self.rmb_started_at = Some(Instant::now());

        let pre_click_fg_hwnd_raw = unsafe { GetForegroundWindow() }.0 as isize;
        let Some(&key) = self.tray.host_pinned_keys.get(pin_index) else {
            return;
        };

        let needs_temp_work_area = self.should_use_temp_work_area_for_host_icon(key);
        let (monitor_rect, menu_floor_y) =
            if let Some((hmon, mon_rect, floor_y)) =
                self.compute_tray_menu_floor_for_monitor(hmonitor_raw)
            {
                if needs_temp_work_area {
                    // Only reserve rcWork.bottom for self-protected apps like QHSafeTray.exe that
                    // ignore NIM_GETRECT and hard-anchor their popup to rcWork.bottom.
                    let _ = NativeTaskbarGuard::begin_temporary_tray_menu_work_area(hmon, floor_y);
                }
                (mon_rect, floor_y)
            } else {
                (RectPx::default(), 0)
            };

        let monitor = PinnedMenuMonitor::start(self.coordinator_hwnd);
        self.pinned_menu_session = Some(PinnedContextMenuSession {
            hmonitor_raw,
            monitor_rect,
            menu_floor_y,
            _monitor: monitor,
            started_at: Instant::now(),
            menu_opened_at: None,
            saw_win32_menu: false,
            win32_menu_depth: 0,
            tracked_menu_hwnd_raw: 0,
            tracked_menu_pid: 0,
            pre_click_fg_hwnd_raw,
            repositioned_once: false,
        });
        // Lower ONLY the right segment so left/center stay HWND_TOPMOST throughout.
        // Never set WS_EX_TRANSPARENT or touch Shell_TrayWnd in normal host dispatch.
        self.set_overflow_context_menu_active(true);
        self.set_monitor_lock(hmonitor_raw, true);
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_PINNED_MENU_WATCHDOG,
                    PINNED_MENU_WATCHDOG_MS,
                    None,
                );
            }
        }
        let rect_opt =
            self.compute_item_screen_rect(hmonitor_raw, TrayItemKind::PinnedIcon(pin_index));
        let (cx, cy) = if cursor_x != 0 || cursor_y != 0 {
            (cursor_x, cursor_y)
        } else if let Some(r) = rect_opt {
            (r.left + r.width() / 2, r.top + r.height() / 2)
        } else {
            (0, 0)
        };
        let outcome = self.tray.host.as_ref().map(|h| {
            h.dispatch_click(
                key,
                TrayClickKind::Right,
                cx,
                cy,
                rect_opt,
                TrayClickOrigin::PinnedSegment,
            )
        });
        match outcome {
            Some(HostClickOutcome::IconDead | HostClickOutcome::IconMissing) => {
                self.end_pinned_context_menu_session();
                self.sync_host_tray_icons(windows);
            }
            Some(HostClickOutcome::NoCallbackMessage) => {
                if let Some(entry) = self.resolve_explorer_entry_for_host_icon(key, true) {
                    debug!(
                        name = %entry.name,
                        "Falling back to UiaTrayFallback RMB for pinned icon with callback_message == 0"
                    );
                    set_overflow_donor_probe_active(true);
                    if entry.source == TrayIconSource::MainTray {
                        self.set_right_segments_click_through(true);
                    }
                    let rmb_out = self
                        .tray
                        .uia_fallback
                        .dispatch_right_click_start_for_entry_direct(0, entry, cx, cy);
                    self.apply_rmb_dispatch_outcome(0, cx, cy, rmb_out);
                } else {
                    self.end_pinned_context_menu_session();
                }
            }
            _ => {}
        }
    }

    /// Processes WinEvents from the temporary [`PinnedMenuMonitor`] while an external context menu
    /// launched via RMB on a pinned right-segment tray icon is active.
    pub fn handle_pinned_menu_events(&mut self) {
        let events = drain_pinned_menu_events();
        if self.pinned_menu_session.is_none() || events.is_empty() {
            return;
        }
        let our_pid = unsafe { GetCurrentProcessId() };
        let mut should_end = false;

        for ev in events {
            if self.pinned_menu_session.is_none() {
                break;
            }
            match ev.event {
                EVENT_SYSTEM_MENUPOPUPSTART => {
                    if let Some(session) = self.pinned_menu_session.as_mut() {
                        session.saw_win32_menu = true;
                        session.win32_menu_depth = session.win32_menu_depth.saturating_add(1);
                        if session.menu_opened_at.is_none() {
                            session.menu_opened_at = Some(Instant::now());
                        }
                    }
                    self.try_reposition_pinned_popup_above_bar(ev.hwnd_raw, true);
                    let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
                    self.on_overflow_external_menu_started(ExternalMenuSignal::Win32MenuPopupStart);
                }
                EVENT_SYSTEM_MENUPOPUPEND => {
                    if let Some(session) = self.pinned_menu_session.as_mut() {
                        if session.saw_win32_menu {
                            session.win32_menu_depth = session.win32_menu_depth.saturating_sub(1);
                            if session.win32_menu_depth == 0 {
                                should_end = true;
                                break;
                            }
                        }
                    }
                }
                EVENT_SYSTEM_FOREGROUND | EVENT_OBJECT_SHOW | EVENT_OBJECT_UNCLOAKED => {
                    if ev.hwnd_raw == 0 {
                        continue;
                    }
                    let hwnd = HWND(ev.hwnd_raw as *mut _);
                    let cls = window_class_name(hwnd);
                    if is_ignored_pinned_menu_class(&cls) {
                        continue;
                    }
                    let pid = window_process_id(hwnd);
                    let is_aurabar = pid == 0 || pid == our_pid;
                    let exe_path = if pid != 0 { process_image_path(pid) } else { None };
                    let is_explorer = is_explorer_exe(exe_path.as_deref());
                    let is_known_menu_cls = cls == "#32768" || cls == "Xaml_WindowedPopupClass";
                    let is_visible = is_window_visible_uncloaked(hwnd);
                    let signal = ExternalMenuSignal::ForeignPopupWindow {
                        hwnd_raw: ev.hwnd_raw,
                        is_visible,
                        is_explorer: is_explorer && !is_known_menu_cls,
                        is_aurabar,
                    };
                    let after_right_down = !self.rmb_fsm.is_click_through_phase()
                        || matches!(self.rmb_fsm.phase(), RmbDispatchPhase::RightDown { .. });
                    if signal.is_valid_foreign_popup() {
                        if after_right_down {
                            let popup_rect = read_window_rect_px(hwnd);
                            let non_trivial_popup =
                                popup_rect.is_some_and(|r| r.width() >= 16 && r.height() >= 16);
                            let mon_rect = self
                                .pinned_menu_session
                                .as_ref()
                                .map(|s| s.monitor_rect)
                                .unwrap_or_default();
                            let popup_like =
                                is_known_menu_cls || is_popup_like_window(hwnd, mon_rect);
                            if !non_trivial_popup || !popup_like {
                                continue;
                            }

                            let mut should_try_reposition = false;
                            let mut should_end_temp_work = false;
                            let is_win32 = cls == "#32768";
                            if let Some(sess) = self.pinned_menu_session.as_mut() {
                                if sess.tracked_menu_hwnd_raw == 0 {
                                    if is_win32 {
                                        sess.saw_win32_menu = true;
                                        sess.win32_menu_depth = sess.win32_menu_depth.max(1);
                                    }
                                    sess.tracked_menu_hwnd_raw = ev.hwnd_raw;
                                    sess.tracked_menu_pid = pid;
                                    if sess.menu_opened_at.is_none() {
                                        sess.menu_opened_at = Some(Instant::now());
                                    }
                                    should_try_reposition = true;
                                    should_end_temp_work = true;
                                } else if sess.tracked_menu_hwnd_raw == ev.hwnd_raw {
                                    should_try_reposition = !sess.repositioned_once;
                                    should_end_temp_work = true;
                                } else if !sess.saw_win32_menu {
                                    let prev_hwnd = HWND(sess.tracked_menu_hwnd_raw as *mut _);
                                    let prev_visible = is_window_visible_uncloaked(prev_hwnd);
                                    if pid != 0 && pid == sess.tracked_menu_pid {
                                        let new_area = popup_rect.map_or(0i64, |r| {
                                            (r.width() as i64) * (r.height() as i64)
                                        });
                                        let prev_area = read_window_rect_px(prev_hwnd)
                                            .map_or(0i64, |r| {
                                                (r.width() as i64) * (r.height() as i64)
                                            });
                                        let within_grace = sess.menu_opened_at.is_none_or(|t| {
                                            (t.elapsed().as_millis() as u64)
                                                < PINNED_MENU_OPEN_GRACE_MS
                                        });
                                        if !prev_visible || (within_grace && new_area > prev_area) {
                                            sess.tracked_menu_hwnd_raw = ev.hwnd_raw;
                                            should_try_reposition = !sess.repositioned_once;
                                        }
                                        should_end_temp_work = true;
                                    } else if ev.event == EVENT_SYSTEM_FOREGROUND
                                        && !prev_visible
                                        && sess.menu_opened_at.is_some_and(|t| {
                                            t.elapsed().as_millis() as u64
                                                >= PINNED_MENU_OPEN_GRACE_MS
                                        })
                                    {
                                        should_end = true;
                                        break;
                                    }
                                }
                            }
                            if should_try_reposition {
                                self.try_reposition_pinned_popup_above_bar(ev.hwnd_raw, is_win32);
                            }
                            if should_end_temp_work {
                                let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
                            }
                            if !self.rmb_fsm.is_click_through_phase() {
                                let notify_sig = if is_win32 {
                                    ExternalMenuSignal::Win32MenuPopupStart
                                } else {
                                    signal
                                };
                                self.on_overflow_external_menu_started(notify_sig);
                            }
                        }
                    } else if ev.event == EVENT_SYSTEM_FOREGROUND
                        && !self.rmb_fsm.is_click_through_phase()
                        && !is_explorer
                    {
                        if let Some(sess) = self.pinned_menu_session.as_ref() {
                            if !sess.saw_win32_menu
                                && sess.tracked_menu_hwnd_raw != 0
                                && !is_window_visible_uncloaked(HWND(
                                    sess.tracked_menu_hwnd_raw as *mut _,
                                ))
                                && sess.menu_opened_at.is_some_and(|t| {
                                    t.elapsed().as_millis() as u64 >= PINNED_MENU_OPEN_GRACE_MS
                                })
                            {
                                should_end = true;
                                break;
                            }
                        }
                    }
                }
                EVENT_OBJECT_HIDE | EVENT_OBJECT_DESTROY | EVENT_OBJECT_CLOAKED => {
                    let matched_tracked = self.pinned_menu_session.as_ref().and_then(|sess| {
                        if !sess.saw_win32_menu
                            && sess.tracked_menu_hwnd_raw != 0
                            && ev.hwnd_raw == sess.tracked_menu_hwnd_raw
                        {
                            Some((sess.tracked_menu_pid, sess.monitor_rect))
                        } else {
                            None
                        }
                    });
                    if let Some((tracked_pid, mon_rect)) = matched_tracked {
                        // Before terminating, check if a live #32768 or sibling popup from the
                        // same process replaced the hidden/cloaked window.
                        if let Ok(win32_menu) = unsafe { FindWindowW(w!("#32768"), PCWSTR::null()) }
                        {
                            if is_window_visible_uncloaked(win32_menu) {
                                if let Some(sess) = self.pinned_menu_session.as_mut() {
                                    sess.saw_win32_menu = true;
                                    sess.win32_menu_depth = sess.win32_menu_depth.max(1);
                                    sess.tracked_menu_hwnd_raw = win32_menu.0 as isize;
                                }
                                continue;
                            }
                        }
                        let fg = unsafe { GetForegroundWindow() };
                        if is_window_visible_uncloaked(fg)
                            && fg.0 as isize != ev.hwnd_raw
                            && tracked_pid != 0
                            && window_process_id(fg) == tracked_pid
                            && !is_ignored_pinned_menu_class(&window_class_name(fg))
                            && is_popup_like_window(fg, mon_rect)
                        {
                            if let Some(sess) = self.pinned_menu_session.as_mut() {
                                sess.tracked_menu_hwnd_raw = fg.0 as isize;
                            }
                            continue;
                        }
                        should_end = true;
                        break;
                    }
                }
                _ => {}
            }
        }

        if should_end {
            self.end_pinned_context_menu_session();
        }
    }

    fn poll_pinned_menu_watchdog(&mut self) {
        if self.pinned_menu_session.is_none() {
            if !self.coordinator_hwnd.is_invalid() {
                unsafe {
                    let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_PINNED_MENU_WATCHDOG);
                }
            }
            return;
        }

        // Fallback adoption if a Win32 or custom popup opened without emitting an observed
        // post-RIGHTUP WinEvent (e.g. reused HWND or opened during RightDown).
        if !self.rmb_fsm.is_click_through_phase() {
            let _ = self.try_adopt_live_pinned_menu();
        }

        // Wait while RMB Phases 1-3 or 1200ms guard are actively managing the transition.
        if self.rmb_fsm.is_active() {
            return;
        }

        let Some(session) = self.pinned_menu_session.as_ref() else {
            return;
        };

        let mut should_end = false;
        if session.saw_win32_menu {
            if session.win32_menu_depth == 0 {
                should_end = true;
            }
        } else if session.tracked_menu_hwnd_raw != 0 {
            let tracked = HWND(session.tracked_menu_hwnd_raw as *mut _);
            let still_visible = is_window_visible_uncloaked(tracked);
            let past_grace = session
                .menu_opened_at
                .is_none_or(|t| t.elapsed().as_millis() as u64 >= PINNED_MENU_OPEN_GRACE_MS);
            if !still_visible && past_grace {
                should_end = true;
            }
        } else if session.started_at.elapsed().as_millis() as u64 >= PINNED_MENU_IDLE_TIMEOUT_MS {
            should_end = true;
        }

        if should_end {
            self.end_pinned_context_menu_session();
        }
    }

    fn execute_rmb_actions(&mut self, actions: Vec<RmbDispatchAction>) {
        for action in actions {
            match action {
                RmbDispatchAction::ArmStageTimer { delay_ms } => {
                    self.arm_overflow_rmb_stage_timer(delay_ms);
                }
                RmbDispatchAction::CancelStageTimer => {
                    self.kill_overflow_rmb_stage_timer();
                }
                RmbDispatchAction::PollHydration {
                    index,
                    cursor_x,
                    cursor_y,
                    is_final_attempt,
                } => {
                    let outcome = self.tray.uia_fallback.dispatch_right_click_hydrate_poll(
                        index,
                        cursor_x,
                        cursor_y,
                        is_final_attempt,
                    );
                    self.apply_rmb_dispatch_outcome(index, cursor_x, cursor_y, outcome);
                }
                RmbDispatchAction::ExecutePhase2aPointerWake {
                    index,
                    cursor_x,
                    cursor_y,
                    donor_kind,
                    donor_hwnd_raw,
                    local_center,
                    target_point,
                } => {
                    let outcome = self.tray.uia_fallback.dispatch_right_click_pointer_wake(
                        index,
                        cursor_x,
                        cursor_y,
                        donor_kind,
                        donor_hwnd_raw,
                        local_center,
                        target_point,
                    );
                    self.apply_rmb_dispatch_outcome(index, cursor_x, cursor_y, outcome);
                }
                RmbDispatchAction::ExecutePhase2MainTrayAtomic {
                    index,
                    cursor_x,
                    cursor_y,
                    donor_hwnd_raw,
                    local_center,
                    target_point,
                } => {
                    // Ensure right segment still carries WS_EX_TRANSPARENT + HWND_NOTOPMOST right
                    // before the sub-millisecond atomic SendInput batch hits Shell_TrayWnd.
                    self.set_right_segments_click_through(true);
                    let outcome = self.tray.uia_fallback.dispatch_right_click_main_tray_atomic(
                        index,
                        cursor_x,
                        cursor_y,
                        donor_hwnd_raw,
                        local_center,
                        target_point,
                    );
                    self.apply_rmb_dispatch_outcome(index, cursor_x, cursor_y, outcome);
                }
                RmbDispatchAction::ExecutePhase2bRightDown {
                    index,
                    cursor_x,
                    cursor_y,
                    donor_kind,
                    donor_hwnd_raw,
                    restore_cursor,
                    pre_inject_fg_raw,
                } => {
                    let outcome = self.tray.uia_fallback.dispatch_right_click_right_down(
                        index,
                        donor_kind,
                        donor_hwnd_raw,
                        restore_cursor,
                        pre_inject_fg_raw,
                    );
                    self.apply_rmb_dispatch_outcome(index, cursor_x, cursor_y, outcome);
                }
                RmbDispatchAction::ExecutePhase2cRightUp {
                    index,
                    cursor_x,
                    cursor_y,
                    donor_kind,
                    donor_hwnd_raw,
                    restore_cursor,
                    pre_inject_fg_raw,
                } => {
                    let outcome = self.tray.uia_fallback.dispatch_right_click_right_up(
                        index,
                        donor_kind,
                        donor_hwnd_raw,
                        restore_cursor,
                        pre_inject_fg_raw,
                    );
                    self.apply_rmb_dispatch_outcome(index, cursor_x, cursor_y, outcome);
                }
                RmbDispatchAction::ReleaseClickThrough => {
                    self.release_rmb_click_through();
                }
                RmbDispatchAction::ReleaseStuckRightButton => {
                    send_synthetic_right_up();
                }
                RmbDispatchAction::ArmCleanupTimer { delay_ms } => {
                    self.arm_overflow_donor_cleanup_timer(delay_ms);
                }
                RmbDispatchAction::CancelCleanupTimer => {
                    self.kill_overflow_donor_cleanup_timer();
                }
                RmbDispatchAction::ArmMenuGuardTimer { delay_ms } => {
                    self.arm_overflow_menu_guard_timer(delay_ms);
                }
                RmbDispatchAction::CancelMenuGuardTimer => {
                    self.kill_overflow_menu_guard_timer();
                }
                RmbDispatchAction::CleanupDonor {
                    donor_kind,
                    restore_cursor,
                    send_inactive,
                } => {
                    self.perform_rmb_donor_cleanup(donor_kind, restore_cursor, send_inactive);
                }
                RmbDispatchAction::ResetStuckContextMenu => {
                    self.reset_stuck_overflow_context_menu();
                }
            }
        }
        self.sync_overflow_wake_guard();
        self.sync_overflow_donor_probe_flag();
    }

    fn apply_rmb_dispatch_outcome(
        &mut self,
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        outcome: RightClickDispatchOutcome,
    ) {
        let now_ms = self.rmb_now_ms();
        match outcome {
            RightClickDispatchOutcome::CompletedNoCleanupNeeded => {
                self.release_rmb_click_through();
                let pre_fg = unsafe { GetForegroundWindow() }.0 as isize;
                notify_overflow_grid_rmb_injected(pre_fg);
                let actions = self
                    .rmb_fsm
                    .handle_event(RmbDispatchEvent::ImmediatePostCompleted { now_ms });
                self.execute_rmb_actions(actions);
                debug!(
                    index,
                    duration_ms = self.rmb_started_at.map_or(0, |s| s.elapsed().as_millis()),
                    "Overflow RMB completed via classic PostMessage (1200ms menu guard armed)"
                );
                log_tray_donor_states("rmb_after");
            }
            RightClickDispatchOutcome::AwaitingHydration => {
                if !matches!(self.rmb_fsm.phase(), RmbDispatchPhase::HydrateWait { .. }) {
                    let actions = self
                        .rmb_fsm
                        .handle_event(RmbDispatchEvent::BeginHydrateWait {
                            index,
                            cursor_x,
                            cursor_y,
                            max_attempts: OVERFLOW_RMB_HYDRATE_MAX_ATTEMPTS,
                        });
                    self.execute_rmb_actions(actions);
                } else {
                    self.arm_overflow_rmb_stage_timer(OVERFLOW_RMB_HYDRATE_RETRY_DELAY_MS);
                }
            }
            RightClickDispatchOutcome::AlignedAwaitingSettle {
                donor_kind,
                donor_hwnd_raw,
                local_center,
                target_point,
            } => {
                if donor_kind == RmbDonorKind::MainTray {
                    self.set_right_segments_click_through(true);
                }
                let actions = self
                    .rmb_fsm
                    .handle_event(RmbDispatchEvent::DonorAlignedForSettle {
                        index,
                        cursor_x,
                        cursor_y,
                        donor_kind,
                        donor_hwnd_raw,
                        local_center,
                        target_point,
                    });
                self.execute_rmb_actions(actions);
            }
            RightClickDispatchOutcome::PointerWakeSent {
                donor_kind,
                donor_hwnd_raw,
                restore_cursor,
                pre_inject_fg_raw,
            } => {
                let actions = self
                    .rmb_fsm
                    .handle_event(RmbDispatchEvent::PointerWakeCompleted {
                        index,
                        cursor_x,
                        cursor_y,
                        donor_kind,
                        donor_hwnd_raw,
                        restore_cursor,
                        pre_inject_fg_raw,
                    });
                self.execute_rmb_actions(actions);
            }
            RightClickDispatchOutcome::RightDownSent {
                donor_kind,
                donor_hwnd_raw,
                restore_cursor,
                pre_inject_fg_raw,
            } => {
                let actions = self
                    .rmb_fsm
                    .handle_event(RmbDispatchEvent::RightDownCompleted {
                        index,
                        cursor_x,
                        cursor_y,
                        donor_kind,
                        donor_hwnd_raw,
                        restore_cursor,
                        pre_inject_fg_raw,
                    });
                self.execute_rmb_actions(actions);
            }
            RightClickDispatchOutcome::RightUpCompleted {
                donor_kind,
                restore_cursor,
                pre_inject_fg_raw,
            } => {
                // Immediately release WS_EX_TRANSPARENT from grid & right segment right after
                // RIGHTUP (leaving HWND_NOTOPMOST until the context menu closes).
                self.release_rmb_click_through();
                notify_overflow_grid_rmb_injected(pre_inject_fg_raw);
                let actions = self
                    .rmb_fsm
                    .handle_event(RmbDispatchEvent::RightUpCompleted {
                        donor_kind,
                        restore_cursor,
                        now_ms,
                    });
                self.execute_rmb_actions(actions);
            }
            RightClickDispatchOutcome::Failed => {
                let actions = self.rmb_fsm.handle_event(RmbDispatchEvent::Abort);
                self.execute_rmb_actions(actions);
                self.release_rmb_click_through();
                if is_overflow_donor_active() {
                    cleanup_overflow_donors_after_rmb(true);
                }
                if is_shell_tray_hit_test_active() || is_shell_tray_wake_active() {
                    set_shell_tray_hit_testable(false);
                    sleep_shell_tray_after_overflow_wake();
                }
                debug!(
                    index,
                    duration_ms = self.rmb_started_at.map_or(0, |s| s.elapsed().as_millis()),
                    "Overflow RMB dispatch failed; donors restored and context-menu state reset"
                );
                self.reset_stuck_overflow_context_menu();
                log_tray_donor_states("rmb_after");
            }
        }
        self.sync_overflow_wake_guard();
        self.sync_overflow_donor_probe_flag();
    }

    /// Starts the non-blocking multi-step targeted right-click on a cached overflow icon entry
    /// (or dispatches a direct `PostMessageW` RMB click in `TrayBackend::Host`, with automatic
    /// `OverflowTrayBridge` fallback for `SupplementalUia` and `callback_message == 0`).
    pub fn begin_overflow_right_click(
        &mut self,
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        tile_rect: Option<RectPx>,
        windows: &[TrackedWindow],
    ) {
        self.cancel_tooltip();
        self.finish_overflow_donor_cleanup();
        self.rmb_started_at = Some(Instant::now());

        let Some(slot) = self.tray.host_overflow_slots.get(index).copied() else {
            return;
        };
        let needs_temp_work_area = match slot {
            HostOverflowSlot::Hosted(key) => self.should_use_temp_work_area_for_host_icon(key),
            HostOverflowSlot::SupplementalUia(supp_idx) => self
                .tray
                .supplemental_uia_icons
                .get(supp_idx)
                .is_some_and(|e| {
                    Self::should_use_temp_work_area_for_exe_and_name(
                        e.exe_path.as_deref(),
                        &e.name,
                    )
                }),
        };
        if needs_temp_work_area {
            if let Some(hmon_raw) = self.fallback_overflow_hmonitor {
                if let Some((hmon, _, floor_y)) =
                    self.compute_tray_menu_floor_for_monitor(hmon_raw)
                {
                    let _ =
                        NativeTaskbarGuard::begin_temporary_tray_menu_work_area(hmon, floor_y);
                }
            }
        }

        match slot {
            HostOverflowSlot::Hosted(key) => {
                let pre_fg = unsafe { GetForegroundWindow() }.0 as isize;
                let outcome = self.tray.host.as_ref().map(|h| {
                    h.dispatch_click(
                        key,
                        TrayClickKind::Right,
                        cursor_x,
                        cursor_y,
                        tile_rect,
                        TrayClickOrigin::OverflowGrid,
                    )
                });
                match outcome {
                    Some(HostClickOutcome::Sent) => {
                        notify_overflow_grid_rmb_injected(pre_fg);
                    }
                    Some(HostClickOutcome::IconDead | HostClickOutcome::IconMissing) => {
                        let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
                        notify_overflow_grid_rmb_icon_dead();
                        self.sync_host_tray_icons(windows);
                    }
                    Some(HostClickOutcome::NoCallbackMessage) => {
                        if let Some(entry) = self.resolve_explorer_entry_for_host_icon(key, false) {
                            debug!(
                                name = %entry.name,
                                "Falling back to UiaTrayFallback RMB for overflow icon with callback_message == 0"
                            );
                            set_overflow_donor_probe_active(true);
                            set_active_overflow_grid_click_through(true);
                            if entry.source == TrayIconSource::MainTray {
                                self.set_right_segments_click_through(true);
                            }
                            let rmb_out = self
                                .tray
                                .uia_fallback
                                .dispatch_right_click_start_for_entry_direct(
                                    index, entry, cursor_x, cursor_y,
                                );
                            self.apply_rmb_dispatch_outcome(index, cursor_x, cursor_y, rmb_out);
                        } else {
                            let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
                        }
                    }
                    _ => {
                        let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
                    }
                }
            }
            HostOverflowSlot::SupplementalUia(supp_idx) => {
                if let Some(entry) = self.tray.supplemental_uia_icons.get(supp_idx).cloned() {
                    set_overflow_donor_probe_active(true);
                    set_active_overflow_grid_click_through(true);
                    if entry.source == TrayIconSource::MainTray {
                        self.set_right_segments_click_through(true);
                    }
                    let rmb_out = self
                        .tray
                        .uia_fallback
                        .dispatch_right_click_start_for_entry_direct(
                            index, entry, cursor_x, cursor_y,
                        );
                    self.apply_rmb_dispatch_outcome(index, cursor_x, cursor_y, rmb_out);
                } else {
                    let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
                }
            }
        }
    }

    /// Called when an external context menu opened (`EVENT_SYSTEM_MENUPOPUPSTART` or a verified
    /// visible foreign popup/foreground after Phase 2c `RIGHTUP`): forwards the typed signal to
    /// `RmbDispatchFsm` so Win32 menus trigger immediate early cleanup while custom popups respect
    /// the `120ms` Phase 3 guard.
    pub fn on_overflow_external_menu_started(&mut self, signal: ExternalMenuSignal) {
        if !self.rmb_fsm.is_click_through_phase()
            && (signal == ExternalMenuSignal::Win32MenuPopupStart || signal.is_valid_foreign_popup())
        {
            let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
        }
        let now_ms = self.rmb_now_ms();
        let actions = self
            .rmb_fsm
            .handle_event(RmbDispatchEvent::MenuPopupStarted { signal, now_ms });
        self.execute_rmb_actions(actions);
    }

    /// Immediately hides/restores any active overflow or `Shell_TrayWnd` donor windows and
    /// cancels pending RMB staging, cleanup, and menu-guard timers.
    pub fn finish_overflow_donor_cleanup(&mut self) {
        let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
        let had_active_fsm = self.rmb_fsm.is_active();
        let actions = self.rmb_fsm.handle_event(RmbDispatchEvent::Abort);
        self.execute_rmb_actions(actions);

        if !had_active_fsm
            && self.pending_supplemental_scan.is_none()
            && (is_overflow_donor_active()
                || is_shell_tray_hit_test_active()
                || is_shell_tray_wake_active())
        {
            cleanup_overflow_donors_after_rmb(true);
            set_shell_tray_hit_testable(false);
            sleep_shell_tray_after_overflow_wake();
            log_tray_donor_states("rmb_after_defensive");
        }
        self.sync_overflow_wake_guard();
        self.sync_overflow_donor_probe_flag();
    }

    pub fn mark_fallback_overflow_closed(&mut self, hmonitor_raw: isize) {
        self.last_overflow_closed = Some((hmonitor_raw, Instant::now()));
        self.finish_overflow_donor_cleanup();
    }

    pub fn mark_language_menu_closed(&mut self, hmonitor_raw: isize) {
        self.last_language_menu_closed = Some((hmonitor_raw, Instant::now()));
    }

    fn arm_layout_switch_verify(&mut self, mode: LayoutVerifyMode) {
        self.pending_layout_verify = Some(mode);
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_LAYOUT_SWITCH_VERIFY,
                    LAYOUT_SWITCH_VERIFY_MS,
                    None,
                );
            }
        }
    }

    pub fn handle_tray_event(&mut self, event_code: usize, windows: &[TrackedWindow]) {
        if event_code == TRAY_EVENT_HOST_CHANGED {
            self.sync_host_tray_icons(windows);
            return;
        }
        if event_code == TRAY_EVENT_NOTIFY_SETTINGS_CHANGED {
            if let Some(host) = &self.tray.host {
                host.reload_notify_icon_settings();
                let _ = host.prune_dead_icons();
                self.sync_host_tray_icons(windows);
            }
            return;
        }
        let changed = match event_code {
            TRAY_EVENT_VOLUME_CHANGED => self.tray.volume.sync_from_notification(),
            TRAY_EVENT_AUDIO_DEVICE_CHANGED => self.tray.volume.rebind_default_endpoint(),
            TRAY_EVENT_NETWORK_CHANGED => self.tray.network.refresh(),
            _ => false,
        };
        if changed {
            self.push_tray_snapshot();
            if self.tray.tooltip.is_visible() {
                if let Some((hmon, TooltipTarget::Right(kind))) =
                    self.tooltip_hover.last_hovered()
                {
                    self.show_tooltip_for_monitor_item(hmon, kind);
                }
            }
        }
    }

    pub fn handle_time_change(&mut self, windows: &[TrackedWindow]) {
        let _ = self.tray.refresh_clock(self.config.tray.clock_show_seconds);
        self.arm_clock_timer();
        self.push_tray_snapshot_and_relayout_if_needed(windows);
    }

    pub fn handle_input_lang_change(&mut self, windows: &[TrackedWindow]) {
        if self.is_keyboard_layout_frozen() {
            return;
        }
        if self.tray.refresh_keyboard_layout(self.last_fg_hwnd_raw) {
            self.push_tray_snapshot_and_relayout_if_needed(windows);
        }
    }

    pub fn refresh_tray_after_display_or_power(&mut self, windows: &[TrackedWindow]) {
        let _ = self.tray.refresh_clock(self.config.tray.clock_show_seconds);
        let _ = self.tray.volume.rebind_default_endpoint();
        let _ = self.tray.network.refresh();
        let _ = self.tray.refresh_keyboard_layout(self.last_fg_hwnd_raw);
        self.arm_clock_timer();
        self.push_tray_snapshot_and_relayout_if_needed(windows);
        self.sync_host_tray_icons(windows);
        self.sync_layout_poll_timer();
    }

    pub fn config(&self) -> &AuraConfig {
        &self.config
    }

    pub fn render_ctx(&self) -> Rc<RenderContext> {
        Rc::clone(&self.render_ctx)
    }

    pub fn monitor_info_for_hmonitor(&self, hmonitor_raw: isize) -> Option<MonitorInfo> {
        self.monitors
            .iter()
            .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
            .or_else(|| self.monitors.iter().find(|m| m.monitor.is_primary))
            .or_else(|| self.monitors.first())
            .map(|m| m.monitor.clone())
    }

    pub fn compute_monitor_target_work_areas(&self) -> std::collections::HashMap<isize, RectPx> {
        let mut targets = std::collections::HashMap::with_capacity(self.monitors.len());
        for tb in &self.monitors {
            let scale = if tb.monitor.scale > 0.0 {
                tb.monitor.scale
            } else {
                1.0
            };
            let gap_px = dip_to_px(WORK_AREA_BAR_GAP_DIP, scale).max(1);
            let bar_top_px = Some(tb.base_layout.center.top);
            let target = compute_target_work_area(
                tb.monitor.bounds,
                true,
                self.config.shyness.enabled,
                tb.fullscreen_active,
                bar_top_px,
                gap_px,
            );
            targets.insert(tb.monitor.hmonitor_raw, target);
        }
        targets
    }

    /// Recomputes per-monitor target work areas from current layouts/config/fullscreen state,
    /// reconciles `SPI_SETWORKAREA` (`fWinIni = 0`) on non-fullscreen monitors, adapts `IsZoomed`
    /// windows, and refreshes each monitor's cached `work_area`.
    pub fn sync_target_work_areas(&mut self, reason: &str) {
        let targets = self.compute_monitor_target_work_areas();
        let report = sync_target_work_areas(targets, reason);
        if report.updated > 0 || report.refreshed_windows > 0 {
            debug!(
                reason,
                updated = report.updated,
                refreshed_windows = report.refreshed_windows,
                mismatched_after = report.shrunk_after,
                "Synced per-monitor target work areas"
            );
        }
        self.refresh_monitor_work_areas();
    }

    pub fn apply_config(&mut self, config: AuraConfig, windows: &[TrackedWindow]) {
        self.apply_config_inner(config, windows, true);
    }

    /// Applies config immediately to AuraBar visuals/segments without calling `SPI_SETWORKAREA`
    /// yet (used during continuous slider drags while `AppCoordinator` debounces `rcWork` updates).
    pub fn apply_config_deferred_work_area(
        &mut self,
        config: AuraConfig,
        windows: &[TrackedWindow],
    ) {
        self.apply_config_inner(config, windows, false);
    }

    fn apply_config_inner(
        &mut self,
        config: AuraConfig,
        windows: &[TrackedWindow],
        sync_work_areas_now: bool,
    ) {
        if self.config == config {
            return;
        }
        let work_area_inputs_changed = config_affects_target_work_area(&self.config, &config);
        let was_left_enabled = should_run_monitor_sampler(&self.config);
        self.config = config;
        let now_left_enabled = should_run_monitor_sampler(&self.config);
        if !was_left_enabled && now_left_enabled {
            self.monitor_availability = SensorAvailability::default();
        }
        let mut next_visual =
            MonitorVisualSnapshot::from_snapshot(&self.monitor_snapshot, &self.config.monitor);
        if !self.monitor_snapshot.has_initial_sample {
            next_visual.availability = self.monitor_availability;
        }
        self.monitor_visual = next_visual;

        let _ = self.tray.refresh_clock(self.config.tray.clock_show_seconds);
        let _ = self.tray.refresh_keyboard_layout(self.last_fg_hwnd_raw);
        if self.tray.host.is_some() {
            self.sync_host_tray_icons(windows);
        }
        let snap = self.current_tray_snapshot();
        let palette = self.resolved_theme();
        let active_overlay = self.active_overlay;
        let extra_locked = self.extra_locked_hmonitor_raw;
        let overflow_hmon = self.open_overflow_hmonitor();
        let all_monitors: Vec<isize> = self.monitors.iter().map(|m| m.monitor.hmonitor_raw).collect();
        let mut entered_hidden = Vec::new();
        for (i, tb) in self.monitors.iter_mut().enumerate() {
            let prev_state = tb.last_executed_state;
            let mon_snap = build_monitor_tray_snapshot(
                &snap,
                active_overlay,
                extra_locked,
                overflow_hmon,
                tb.monitor.hmonitor_raw,
            );
            tb.apply_config(
                self.coordinator_hwnd,
                &self.config,
                palette,
                &mon_snap,
                &self.monitor_visual,
                windows,
                &all_monitors,
                &self.render_ctx,
                &self.icon_cache,
            );
            let new_state = tb.shyness.state();
            tb.last_executed_state = new_state;
            if new_state == ShynessState::Hidden && prev_state != ShynessState::Hidden {
                entered_hidden.push(i);
            }
        }
        self.tray
            .tooltip
            .refresh_theme_if_visible(&self.config.appearance, &palette);
        for i in entered_hidden {
            self.on_monitor_entered_hidden(i);
        }
        self.sync_monitor_sampler_lifecycle();
        if let Some(fh) = active_monitor_flyout_hmonitor().or(self.monitor_flyout_locked_hmon) {
            let still_valid = should_run_monitor_sampler(&self.config)
                && self
                    .monitors
                    .iter()
                    .any(|m| m.monitor.hmonitor_raw == fh && m.left.is_some() && !m.fullscreen_active);
            if !still_valid {
                self.pending_flyout_request =
                    Some(MonitorFlyoutRequest::Close("left_segment_disabled"));
            }
        }
        self.sync_active_overlay_highlights();
        self.sync_host_icon_rects();
        if work_area_inputs_changed {
            if sync_work_areas_now {
                self.sync_target_work_areas("config_change");
            } else {
                set_target_work_areas(self.compute_monitor_target_work_areas());
            }
        }
        self.arm_clock_timer();
        self.sync_layout_poll_timer();
    }

    pub fn sync_windows(&mut self, windows: &[TrackedWindow]) {
        let snap = self.current_tray_snapshot();
        let palette = self.resolved_theme();
        let active_overlay = self.active_overlay;
        let extra_locked = self.extra_locked_hmonitor_raw;
        let overflow_hmon = self.open_overflow_hmonitor();
        let all_monitors: Vec<isize> = self.monitors.iter().map(|m| m.monitor.hmonitor_raw).collect();
        for tb in &mut self.monitors {
            let mon_snap = build_monitor_tray_snapshot(
                &snap,
                active_overlay,
                extra_locked,
                overflow_hmon,
                tb.monitor.hmonitor_raw,
            );
            tb.sync_windows(
                self.coordinator_hwnd,
                windows,
                &all_monitors,
                &self.config,
                palette,
                &mon_snap,
                &self.monitor_visual,
                &self.render_ctx,
                &self.icon_cache,
            );
        }
        self.sync_active_overlay_highlights();
        self.sync_host_icon_rects();
        self.sync_layout_poll_timer();
    }

    /// Refreshes each monitor's cached `work_area` (`rcWork`) from live `GetMonitorInfoW`.
    pub fn refresh_monitor_work_areas(&mut self) {
        for tb in &mut self.monitors {
            let hmon = HMONITOR(tb.monitor.hmonitor_raw as *mut _);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if unsafe { GetMonitorInfoW(hmon, &mut info).as_bool() } {
                tb.monitor.work_area = RectPx::from(info.rcWork);
            }
        }
    }

    fn apply_shell_overlay_alignment(
        &mut self,
        eval: &OcclusionEvaluation,
        entered_flyout: bool,
        entered_input_switcher: bool,
    ) {
        let release_input_switcher_lowering = |mgr: &mut Self, keep_hmon: Option<isize>| {
            if let Some(prev_hmon) = mgr.input_switcher_lowering_hmonitor {
                if Some(prev_hmon) != keep_hmon {
                    mgr.input_switcher_lowering_hmonitor = None;
                    if !mgr.is_right_yielding_for_monitor(prev_hmon) {
                        if let Some(tb) = mgr
                            .monitors
                            .iter()
                            .find(|m| m.monitor.hmonitor_raw == prev_hmon)
                        {
                            if matches!(
                                tb.shyness.state(),
                                ShynessState::Visible | ShynessState::Showing
                            ) {
                                tb.assert_topmost();
                            }
                        }
                    }
                }
            }
        };

        match eval.active_overlay {
            ActiveShellOverlay::Start { hmonitor_raw }
            | ActiveShellOverlay::Search { hmonitor_raw } => {
                release_input_switcher_lowering(self, None);
                let kind = match eval.active_overlay {
                    ActiveShellOverlay::Start { .. } => ShellOverlayKind::Start,
                    _ => ShellOverlayKind::Search,
                };
                let flyout_hwnd = find_active_start_or_search_window(kind)
                    .filter(|info| info.hwnd_raw != 0)
                    .map(|info| HWND(info.hwnd_raw as *mut core::ffi::c_void))
                    .or_else(|| {
                        eval.overlay_info
                            .as_ref()
                            .filter(|info| {
                                info.hwnd_raw != 0
                                    && info.overlay.kind() == Some(kind)
                                    && is_window_visible_uncloaked(HWND(
                                        info.hwnd_raw as *mut core::ffi::c_void,
                                    ))
                            })
                            .map(|info| HWND(info.hwnd_raw as *mut core::ffi::c_void))
                    })
                    .or_else(|| {
                        find_shell_overlay_window(kind, self.launcher_visible)
                            .filter(|info| info.hwnd_raw != 0)
                            .map(|info| HWND(info.hwnd_raw as *mut core::ffi::c_void))
                    });
                let Some(hwnd) = flyout_hwnd else {
                    if entered_flyout || self.flyout_lift_verify.is_none_or(|s| s.kind != kind) {
                        info!(
                            ?kind,
                            hwnd = "0x0",
                            process = "",
                            class = "",
                            monitor_bounds = ?Option::<RectPx>::None,
                            bar_top_px = ?Option::<i32>::None,
                            before_win = ?Option::<RectPx>::None,
                            before_ext = ?Option::<RectPx>::None,
                            decision = "skipped:no_hwnd",
                            target_x = 0,
                            target_y = 0,
                            after_win = ?Option::<RectPx>::None,
                            swp_ok = false,
                            "Shell flyout alignment"
                        );
                        self.flyout_lift_verify = Some(FlyoutLiftVerifyState {
                            kind,
                            hwnd_raw: 0,
                            opened_at: Instant::now(),
                            followup_remaining: true,
                            last_moved: false,
                            last_win_rect: None,
                        });
                        self.arm_overlay_verify_timer();
                    }
                    return;
                };
                let hwnd_raw = hwnd.0 as isize;
                let log_if_unchanged = entered_flyout
                    || self
                        .flyout_lift_verify
                        .is_none_or(|s| s.kind != kind || s.hwnd_raw != hwnd_raw);
                let target_hmon = {
                    let h = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                    if !h.is_invalid() {
                        h.0 as isize
                    } else {
                        hmonitor_raw
                    }
                };
                let mut moved_now = false;
                if let Some(tb) = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == target_hmon)
                {
                    if matches!(
                        decide_overlay_overlap_action(
                            eval.active_overlay,
                            read_window_rect_px(hwnd),
                            tb.base_layout.center.top,
                        ),
                        OverlayOverlapAction::LiftWindowViaSetWindowPos
                    ) {
                        let outcome = lift_shell_overlay_above_bar(
                            kind,
                            hwnd,
                            tb.monitor.bounds,
                            tb.base_layout.center.top,
                            log_if_unchanged,
                        );
                        moved_now = matches!(outcome, LiftOverlayOutcome::Moved { .. });
                    }
                }
                let after_win_rect = read_window_rect_px(hwnd);
                if log_if_unchanged {
                    self.flyout_lift_verify = Some(FlyoutLiftVerifyState {
                        kind,
                        hwnd_raw,
                        opened_at: Instant::now(),
                        followup_remaining: true,
                        last_moved: moved_now,
                        last_win_rect: after_win_rect,
                    });
                    self.arm_overlay_verify_timer();
                } else if let Some(state) = self.flyout_lift_verify.as_mut() {
                    state.last_moved = moved_now;
                    state.last_win_rect = after_win_rect;
                }
            }
            ActiveShellOverlay::InputSwitcher { hmonitor_raw } => {
                // NEVER call SetWindowPos on Shell_InputSwitchTopLevelWindow: under uiAccess it
                // can reset the switcher to (0, 0). Windows positions Win+Space in the bottom-right
                // using our hidden proxy Shell_TrayWnd / TrayNotifyWnd bounds; if it still extends
                // below bar_top_px on a specific Windows 11 build, safely yield ONLY the right
                // segment to HWND_NOTOPMOST while InputSwitcher is open.
                self.flyout_lift_verify = None;
                let switcher_hwnd = eval
                    .overlay_info
                    .as_ref()
                    .filter(|info| {
                        info.hwnd_raw != 0 && !is_input_switcher_dismiss_class(&info.class_name)
                    })
                    .map(|info| HWND(info.hwnd_raw as *mut core::ffi::c_void))
                    .or_else(find_primary_input_switcher_hwnd);
                let Some(hwnd) = switcher_hwnd else {
                    let prev_lowering = self.input_switcher_lowering_hmonitor;
                    release_input_switcher_lowering(self, None);
                    if entered_input_switcher || prev_lowering.is_some() {
                        let proxy_rect = self.tray.host.as_ref().and_then(|h| h.proxy_rect());
                        let bar_top_px = self
                            .monitors
                            .iter()
                            .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                            .map(|tb| tb.base_layout.right.unwrap_or(tb.base_layout.center).top);
                        let rect = eval.overlay_info.as_ref().map(|i| i.rect);
                        debug!(
                            hwnd = format_args!(
                                "0x{:X}",
                                eval.overlay_info.as_ref().map_or(0, |i| i.hwnd_raw)
                            ),
                            rect = ?rect,
                            proxy_rect = ?proxy_rect,
                            bar_top_px = ?bar_top_px,
                            yielded_right_segment = false,
                            "InputSwitcher overlay active (no primary switcher HWND)"
                        );
                    }
                    return;
                };
                let target_hmon = {
                    let h = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                    if !h.is_invalid() {
                        h.0 as isize
                    } else {
                        hmonitor_raw
                    }
                };
                let switcher_rect = read_window_rect_px(hwnd)
                    .or_else(|| eval.overlay_info.as_ref().map(|info| info.rect));
                let bar_top_px = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == target_hmon)
                    .map(|tb| tb.base_layout.right.unwrap_or(tb.base_layout.center).top);
                let needs_lowering = bar_top_px.is_some_and(|bar_top| {
                    matches!(
                        decide_overlay_overlap_action(eval.active_overlay, switcher_rect, bar_top),
                        OverlayOverlapAction::YieldRightSegmentOnly
                    )
                });
                let prev_lowering = self.input_switcher_lowering_hmonitor;
                if needs_lowering {
                    release_input_switcher_lowering(self, Some(target_hmon));
                    self.input_switcher_lowering_hmonitor = Some(target_hmon);
                    if let Some(tb) = self
                        .monitors
                        .iter()
                        .find(|m| m.monitor.hmonitor_raw == target_hmon)
                    {
                        tb.set_right_notopmost();
                    }
                } else {
                    release_input_switcher_lowering(self, None);
                }
                if entered_input_switcher || prev_lowering != self.input_switcher_lowering_hmonitor {
                    let proxy_rect = self.tray.host.as_ref().and_then(|h| h.proxy_rect());
                    debug!(
                        hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                        rect = ?switcher_rect,
                        proxy_rect = ?proxy_rect,
                        bar_top_px = ?bar_top_px,
                        yielded_right_segment = needs_lowering,
                        target_hmon,
                        "InputSwitcher overlay active (no SetWindowPos lift)"
                    );
                }
            }
            _ => {
                self.flyout_lift_verify = None;
                if self.pending_overlay_target.is_none() {
                    self.kill_overlay_verify_timer();
                }
                release_input_switcher_lowering(self, None);
            }
        }
    }

    pub fn active_overlay_affected_by_events(
        &self,
        events: &[RawWinEvent],
        foreground_changed: bool,
    ) -> bool {
        let active_hwnd = self
            .active_overlay_info
            .as_ref()
            .map_or(0, |info| info.hwnd_raw);
        let has_pending = self.pending_overlay_target.is_some_and(|p| {
            p.is_active_for(
                p.kind,
                Instant::now(),
                Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS),
            )
        });
        is_active_overlay_affected_by_events(
            self.active_overlay,
            active_hwnd,
            self.flyout_lift_verify.map_or(0, |s| s.hwnd_raw),
            has_pending,
            events,
            foreground_changed,
        )
    }

    pub fn evaluate_occlusions(&mut self) {
        let targets: Vec<MonitorOcclusionTarget> = self
            .monitors
            .iter()
            .map(|tb| MonitorOcclusionTarget {
                hmonitor_raw: tb.monitor.hmonitor_raw,
                bounds: tb.monitor.bounds,
                work_area: tb.monitor.work_area,
                taskbar_zone: tb.base_layout.taskbar_zone,
            })
            .collect();

        let pending_hint = self.pending_overlay_target.and_then(|p| {
            let ttl = Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS);
            if p.is_active_for(p.kind, Instant::now(), ttl) {
                Some(p.kind)
            } else {
                None
            }
        });
        let mut eval = evaluate_monitors_occlusion_with_hints_and_pending(
            &targets,
            self.launcher_visible,
            self.fallback_start_hmonitor_raw(),
            pending_hint,
        );
        self.apply_pending_overlay_reposition(&mut eval, &targets);

        if self.pending_supplemental_scan.is_some() || self.rmb_fsm.is_preparing_overflow_donor() {
            prepare_all_overflow_donors_invisibly(self.rmb_fsm.is_preparing_overflow_donor());
        }

        let prev_flyout_kind = match self.active_overlay {
            ActiveShellOverlay::Start { .. } => Some(ShellOverlayKind::Start),
            ActiveShellOverlay::Search { .. } => Some(ShellOverlayKind::Search),
            _ => None,
        };
        let next_flyout_kind = match eval.active_overlay {
            ActiveShellOverlay::Start { .. } => Some(ShellOverlayKind::Start),
            ActiveShellOverlay::Search { .. } => Some(ShellOverlayKind::Search),
            _ => None,
        };
        let entered_flyout = next_flyout_kind.is_some() && next_flyout_kind != prev_flyout_kind;
        let entered_input_switcher = matches!(
            eval.active_overlay,
            ActiveShellOverlay::InputSwitcher { .. }
        ) && !matches!(
            self.active_overlay,
            ActiveShellOverlay::InputSwitcher { .. }
        );

        if self.active_overlay != eval.active_overlay {
            let prev_overlay = self.active_overlay;
            if prev_overlay.is_active() && !eval.active_overlay.is_active() {
                self.last_closed_overlay = Some((prev_overlay, Instant::now()));
                self.extra_locked_hmonitor_raw = None;
            }
            if !matches!(
                eval.active_overlay,
                ActiveShellOverlay::QuickSettings { .. }
                    | ActiveShellOverlay::NotificationCenter { .. }
            ) && self.pending_overlay_target.is_none()
            {
                self.extra_locked_hmonitor_raw = None;
            }
            let log_info = eval
                .overlay_info
                .as_ref()
                .or(self.active_overlay_info.as_ref());
            let process_name = log_info.map_or("", |i| i.process_name.as_str());
            let class_name = log_info.map_or("", |i| i.class_name.as_str());
            let hwnd_raw = log_info.map_or(0, |i| i.hwnd_raw);
            let hmonitor = eval
                .active_overlay
                .hmonitor_raw()
                .or_else(|| prev_overlay.hmonitor_raw());
            debug!(
                from = ?prev_overlay,
                to = ?eval.active_overlay,
                process = %process_name,
                class = %class_name,
                hwnd = format_args!("0x{:X}", hwnd_raw),
                ?hmonitor,
                "ActiveShellOverlay changed"
            );
            let exited_input_switcher = matches!(
                prev_overlay,
                ActiveShellOverlay::InputSwitcher { .. }
            ) && !matches!(
                eval.active_overlay,
                ActiveShellOverlay::InputSwitcher { .. }
            );
            if entered_input_switcher {
                debug!(
                    hwnd = format_args!("0x{:X}", hwnd_raw),
                    class = %class_name,
                    process = %process_name,
                    ?hmonitor,
                    "InputSwitcher overlay detected — waking target monitor immediately"
                );
            }
            self.active_overlay = eval.active_overlay;
            self.active_overlay_info = eval.overlay_info.clone();
            self.sync_active_overlay_highlights();
            if exited_input_switcher {
                debug!(
                    ?hmonitor,
                    "InputSwitcher overlay closed — refreshing keyboard layout immediately and arming 80ms verify timer"
                );
                self.refresh_keyboard_layout_immediately();
                self.refresh_layout_on_next_debounce = true;
                self.arm_layout_switch_verify(LayoutVerifyMode::ResyncOnly {
                    target_hwnd_raw: 0,
                });
            }
        } else {
            self.active_overlay_info = eval.overlay_info.clone();
        }

        // Align Start (Win) and Search (Win+S) to the same visible gap above AuraBar and apply
        // safe right-segment Z-order yielding for InputSwitcher (Win+Space) before per-monitor
        // topmost healing runs.
        self.apply_shell_overlay_alignment(&eval, entered_flyout, entered_input_switcher);

        let coord = self.coordinator_hwnd;
        let trigger_height_px = self.config.shyness.trigger_height_px;
        let mut any_entered_fullscreen = false;
        let mut any_exited_fullscreen = false;
        let mut fullscreen_iter = eval.fullscreen_monitors.into_iter();
        for (mon_idx, occluder) in eval.per_monitor.into_iter().enumerate() {
            if mon_idx >= self.monitors.len() {
                break;
            }
            let mon_hmon = self.monitors[mon_idx].monitor.hmonitor_raw;
            let raw_fs = fullscreen_iter.next().flatten();
            let effective_fs = raw_fs
                .filter(|_| !does_overlay_bypass_fullscreen(self.active_overlay, mon_hmon));

            if let Some(fs_info) = effective_fs {
                if !self.monitors[mon_idx].fullscreen_active {
                    info!(
                        hmonitor = format_args!("0x{:X}", mon_hmon),
                        hwnd = format_args!("0x{:X}", fs_info.hwnd_raw),
                        class = %fs_info.class_name,
                        process = %fs_info.process_name,
                        quns_state = ?fs_info.quns_state,
                        style = format_args!("0x{:08X}", fs_info.style),
                        is_zoomed = fs_info.is_zoomed,
                        rect = ?fs_info.rect,
                        "Monitor entered fullscreen suppression mode"
                    );
                    if self
                        .tooltip_hover
                        .last_hovered()
                        .is_some_and(|(tip_hmon, _)| tip_hmon == mon_hmon)
                    {
                        self.cancel_tooltip();
                    }
                    if active_monitor_flyout_hmonitor() == Some(mon_hmon)
                        || self.monitor_flyout_locked_hmon == Some(mon_hmon)
                    {
                        self.pending_flyout_request =
                            Some(MonitorFlyoutRequest::Close("fullscreen_active"));
                    }
                    self.monitors[mon_idx].enter_fullscreen(coord, fs_info);
                    any_entered_fullscreen = true;
                } else {
                    self.monitors[mon_idx].fullscreen_info = Some(fs_info);
                }
                continue;
            } else if self.monitors[mon_idx].fullscreen_active {
                let prev = self.monitors[mon_idx].fullscreen_info.clone();
                let current_quns = query_user_notification_state();
                info!(
                    hmonitor = format_args!("0x{:X}", mon_hmon),
                    hwnd = format_args!("0x{:X}", prev.as_ref().map_or(0, |p| p.hwnd_raw)),
                    class = %prev.as_ref().map_or("", |p| p.class_name.as_str()),
                    process = %prev.as_ref().map_or("", |p| p.process_name.as_str()),
                    quns_state = ?current_quns,
                    style = format_args!("0x{:08X}", prev.as_ref().map_or(0, |p| p.style)),
                    is_zoomed = prev.as_ref().is_some_and(|p| p.is_zoomed),
                    rect = ?prev.as_ref().map(|p| p.rect),
                    overlay = ?self.active_overlay,
                    "Monitor exited fullscreen suppression mode"
                );
                self.prepare_monitor_for_show(mon_idx);
                self.monitors[mon_idx].exit_fullscreen(coord, trigger_height_px);
                any_exited_fullscreen = true;
            }

            let right_yielding = self.is_right_yielding_for_monitor(mon_hmon);
            let overlay_applies = self.active_overlay.applies_to_monitor(mon_hmon)
                || (matches!(
                    self.active_overlay,
                    ActiveShellOverlay::QuickSettings { .. }
                        | ActiveShellOverlay::NotificationCenter { .. }
                ) && self.extra_locked_hmonitor_raw == Some(mon_hmon));
            let occluded = occluder.is_some();
            if self.monitors[mon_idx].shyness.is_occluded() != occluded {
                match occluder {
                    Some(info) => debug!(
                        monitor = %self.monitors[mon_idx].monitor.device_name,
                        hwnd = format_args!("0x{:X}", info.hwnd_raw),
                        class = %info.class_name,
                        title = %info.title,
                        rect = ?info.rect,
                        is_zoomed = info.is_zoomed,
                        "Monitor occlusion changed -> true"
                    ),
                    None => debug!(
                        monitor = %self.monitors[mon_idx].monitor.device_name,
                        "Monitor occlusion changed -> false"
                    ),
                }
            }
            if overlay_applies {
                let lock_acts = self.monitors[mon_idx].set_overlay_lock_actions(true);
                self.execute_monitor_shyness_actions(mon_idx, lock_acts);
                let occ_acts = self.monitors[mon_idx]
                    .shyness
                    .handle_event(ShynessEvent::OcclusionChanged(occluded));
                self.execute_monitor_shyness_actions(mon_idx, occ_acts);
                if matches!(
                    self.monitors[mon_idx].shyness.state(),
                    ShynessState::Visible | ShynessState::Showing
                ) {
                    if !right_yielding {
                        self.monitors[mon_idx].assert_topmost();
                    } else {
                        self.monitors[mon_idx].self_heal_visible_segments_topmost(true);
                    }
                }
            } else {
                let occ_acts = self.monitors[mon_idx]
                    .shyness
                    .handle_event(ShynessEvent::OcclusionChanged(occluded));
                self.execute_monitor_shyness_actions(mon_idx, occ_acts);
                let lock_acts = self.monitors[mon_idx].set_overlay_lock_actions(false);
                self.execute_monitor_shyness_actions(mon_idx, lock_acts);
            }
        }
        if any_exited_fullscreen {
            self.sync_target_work_areas("fullscreen_exit");
            self.sync_host_proxy_bounds();
            if is_work_area_release_active() && any_monitor_work_area_needs_release() {
                request_work_area_verify_on_coordinator();
            }
        } else if any_entered_fullscreen {
            // Update stored target work areas in memory only — strictly NEVER call SPI_SETWORKAREA
            // on a monitor with an active fullscreen game/application.
            set_target_work_areas(self.compute_monitor_target_work_areas());
        }
        if self.pending_supplemental_scan.is_none() && !self.rmb_fsm.is_donor_busy() {
            self.finish_overflow_wake_if_closed();
        } else {
            self.sync_overflow_wake_guard();
        }
        self.sync_layout_poll_timer();
    }

    /// Re-asserts Z-order after a foreground window switch:
    /// - ALWAYS keeps hidden/peeking monitors' 2px bottom trigger windows on top (even during
    ///   an active context menu or overflow session) — EXCEPT on monitors with an active
    ///   fullscreen game/application.
    /// - Self-heals `HWND_TOPMOST` on visible/showing segments that are NOT intentionally yielding
    ///   Z-order (never interfering with `AuraBarPopupMenuWindow`, a live `#32768` menu, or a
    ///   fullscreen game).
    pub fn on_foreground_changed(&self) {
        let popup_open = is_popup_menu_open();
        let fg = unsafe { GetForegroundWindow() };
        let fg_is_win32_menu = !fg.is_invalid() && window_class_name(fg) == "#32768";
        let live_fs_hmon = detect_foreground_fullscreen_monitor().map(|fs| fs.hmonitor_raw);

        for tb in &self.monitors {
            let mon_fs = tb.fullscreen_active
                || (live_fs_hmon == Some(tb.monitor.hmonitor_raw)
                    && !does_overlay_bypass_fullscreen(
                        self.active_overlay,
                        tb.monitor.hmonitor_raw,
                    ));
            if !should_allow_monitor_topmost(mon_fs) {
                continue;
            }
            let right_yielding = self.is_right_yielding_for_monitor(tb.monitor.hmonitor_raw);
            match tb.shyness.state() {
                ShynessState::Hidden | ShynessState::Peeking => {
                    tb.trigger.assert_topmost_if_active();
                }
                state @ (ShynessState::Visible | ShynessState::Showing) => {
                    let policy = compute_segment_zorder_policy(right_yielding);
                    if policy.left_topmost
                        && should_allow_monitor_self_heal_topmost(
                            state,
                            false,
                            popup_open,
                            fg_is_win32_menu,
                            mon_fs,
                        )
                    {
                        if let Some(left) = &tb.left {
                            left.self_heal_topmost();
                        }
                    }
                    if policy.center_topmost
                        && should_allow_monitor_self_heal_topmost(
                            state,
                            false,
                            popup_open,
                            fg_is_win32_menu,
                            mon_fs,
                        )
                    {
                        tb.center.self_heal_topmost();
                    }
                    if should_allow_monitor_self_heal_topmost(
                        state,
                        !policy.right_topmost,
                        popup_open,
                        fg_is_win32_menu,
                        mon_fs,
                    ) {
                        if let Some(right) = &tb.right {
                            right.self_heal_topmost();
                        }
                    }
                }
                _ => {}
            }
        }
    }

    pub fn handle_display_or_power_reset(&mut self) {
        let len = self.monitors.len();
        for i in 0..len {
            if self.monitors[i].fullscreen_active {
                continue;
            }
            let acts = self.monitors[i]
                .shyness
                .handle_event(ShynessEvent::DisplayOrPowerReset);
            self.execute_monitor_shyness_actions(i, acts);
        }
        self.sync_layout_poll_timer();
    }

    pub fn handle_trigger_event(&mut self, event: TriggerUiEvent) {
        if let Some(mon_idx) = self
            .monitors
            .iter()
            .position(|m| m.monitor.hmonitor_raw == event.hmonitor_raw)
        {
            if self.monitors[mon_idx].fullscreen_active {
                return;
            }
            // Ignore stale trigger events whenever the trigger window is hidden.
            if !matches!(
                self.monitors[mon_idx].shyness.state(),
                ShynessState::Hidden | ShynessState::Peeking
            ) {
                return;
            }
            let shy_ev = if event.entered {
                ShynessEvent::EdgeTriggerEnter
            } else {
                ShynessEvent::EdgeTriggerLeave
            };
            let acts = self.monitors[mon_idx].shyness.handle_event(shy_ev);
            self.execute_monitor_shyness_actions(mon_idx, acts);
        }
        self.sync_layout_poll_timer();
    }

    fn build_host_overflow_popup(
        &mut self,
        anchor: PendingOverflowAnchor,
        windows: &[TrackedWindow],
    ) -> PendingPopup {
        let (pinned, overflow) = if let Some(host) = &self.tray.host {
            let _ = host.prune_dead_icons();
            let any_shows_pinned = self.any_right_segment_shows_pinned();
            host.partition_icons(
                self.config.tray.show_pinned_icons,
                any_shows_pinned,
                self.config.tray.max_pinned_icons,
                &self.config.tray.overflow_ignore,
            )
        } else {
            (Vec::new(), Vec::new())
        };
        self.reconcile_supplemental_uia_icons();
        let (changed, count_changed) = {
            let mut cache = self.icon_cache.borrow_mut();
            self.tray
                .sync_pinned_visuals_from_host(&pinned, &self.render_ctx, &mut cache)
        };
        let mut slots = Vec::with_capacity(overflow.len() + self.tray.supplemental_uia_icons.len());
        for icon in &overflow {
            slots.push(HostOverflowSlot::Hosted(icon.key));
        }
        for i in 0..self.tray.supplemental_uia_icons.len() {
            slots.push(HostOverflowSlot::SupplementalUia(i));
        }
        self.tray.host_overflow_slots = slots;
        if count_changed {
            self.sync_windows(windows);
        } else if changed {
            self.push_tray_snapshot();
            self.sync_host_icon_rects();
        }

        let resolved =
            self.resolve_host_merged_grid_items(&overflow, &self.tray.supplemental_uia_icons);
        let eff_dpi = anchor.dpi.max(96);
        let scale = dpi_to_scale(eff_dpi);
        let eff_icon_size = if self.config.tray.overflow_icon_size_dip.is_finite() {
            self.config.tray.overflow_icon_size_dip.clamp(12.0, 28.0)
        } else {
            TILE_ICON_SIZE_DIP
        };
        let eff_tile_size = if self.config.tray.overflow_tile_size_dip.is_finite() {
            self.config
                .tray
                .overflow_tile_size_dip
                .clamp((eff_icon_size + 8.0).max(24.0), 48.0)
        } else {
            TILE_SIZE_DIP.max(eff_icon_size + 8.0)
        };
        let layout = compute_overflow_layout(
            self.config.tray.overflow_style,
            &resolved,
            eff_icon_size,
            eff_tile_size,
        );
        let popup_rect = compute_overflow_popup_rect(
            anchor.monitor_bounds,
            anchor.anchor_center_x,
            anchor.anchor_top_y,
            dip_to_px(layout.width_dip, scale),
            dip_to_px(layout.height_dip, scale),
            scale,
        );
        if let Some(host) = &self.tray.host {
            let mut tile_rects = std::collections::HashMap::with_capacity(overflow.len());
            for (idx, icon) in overflow.iter().enumerate() {
                if let Some(&[l, t, r, b]) = layout.tile_rects_dip.get(idx) {
                    tile_rects.insert(
                        icon.key,
                        RectPx::new(
                            popup_rect.left + dip_to_px(l, scale),
                            popup_rect.top + dip_to_px(t, scale),
                            popup_rect.left + dip_to_px(r, scale),
                            popup_rect.top + dip_to_px(b, scale),
                        ),
                    );
                }
            }
            host.set_overflow_tile_rects(tile_rects);
        }

        // Unify both `"grid"` and `"list"` modes onto `AuraBarOverflowPopupWindow` so both share
        // the exact same context-menu FSM, `WA_INACTIVE` suppression, Z-order lowering, and RMB dispatch.
        PendingPopup::OverflowGrid(PendingOverflowGrid {
            style: self.config.tray.overflow_style,
            hmonitor_raw: anchor.hmonitor_raw,
            monitor_bounds: anchor.monitor_bounds,
            dpi: anchor.dpi,
            anchor_center_x: anchor.anchor_center_x,
            anchor_top_y: anchor.anchor_top_y,
            icon_size_dip: self.config.tray.overflow_icon_size_dip,
            tile_size_dip: self.config.tray.overflow_tile_size_dip,
            appearance: self.config.appearance.clone(),
            palette: self.resolved_theme(),
            render_ctx: Rc::clone(&self.render_ctx),
            items: resolved,
        })
    }

    fn try_complete_supplemental_scan(
        &mut self,
        retries_left: u8,
        last_overflow_count: Option<usize>,
        started_at: Instant,
    ) {
        if self.tray.host.is_none() {
            return;
        }
        let ignore = self.config.tray.overflow_ignore.clone();
        let (ov_count, main_count, merged) = self
            .tray
            .uia_fallback
            .scan_explorer_tray_snapshot_for_host(&ignore);
        let should_retry_partial =
            should_retry_supplemental_hydration(ov_count, last_overflow_count, retries_left);
        if should_retry_partial {
            debug!(
                retries_left,
                ov_count,
                last_overflow_count = ?last_overflow_count,
                main_count,
                "Supplemental UIA tray snapshot empty or partially hydrated; retrying via short timer"
            );
            self.pending_supplemental_scan = Some(PendingSupplementalScan {
                retries_left: retries_left.saturating_sub(1),
                last_overflow_count: Some(ov_count),
                started_at,
            });
            self.arm_overflow_verify_timer(OVERFLOW_POPULATE_RETRY_DELAY_MS);
            self.sync_overflow_donor_probe_flag();
            return;
        }

        dismiss_and_hide_all_overflow_donors();
        sleep_shell_tray_after_overflow_wake();
        self.pending_supplemental_scan = None;
        self.sync_overflow_wake_guard();
        self.sync_overflow_donor_probe_flag();

        self.tray.explorer_fallback_entries = merged;
        self.populate_supplemental_uia_icons_from_snapshot();

        let overflow_opt = self.tray.host.as_ref().map(|host| {
            let any_shows_pinned = self.any_right_segment_shows_pinned();
            host.partition_icons(
                self.config.tray.show_pinned_icons,
                any_shows_pinned,
                self.config.tray.max_pinned_icons,
                &self.config.tray.overflow_ignore,
            )
            .1
        });
        if let Some(overflow) = overflow_opt {
            let mut slots =
                Vec::with_capacity(overflow.len() + self.tray.supplemental_uia_icons.len());
            for icon in &overflow {
                slots.push(HostOverflowSlot::Hosted(icon.key));
            }
            for i in 0..self.tray.supplemental_uia_icons.len() {
                slots.push(HostOverflowSlot::SupplementalUia(i));
            }
            self.tray.host_overflow_slots = slots;
            if is_overflow_grid_open() {
                let items = self
                    .resolve_host_merged_grid_items(&overflow, &self.tray.supplemental_uia_icons);
                let _ = update_active_overflow_grid_items(items);
            }
        }
        debug!(
            ov_count,
            main_count,
            explorer_total = self.tray.explorer_fallback_entries.len(),
            supplemental_count = self.tray.supplemental_uia_icons.len(),
            elapsed_ms = started_at.elapsed().as_millis(),
            "Completed one-shot supplemental UIA snapshot for TrayIconHost"
        );
    }

    pub fn handle_timer(
        &mut self,
        timer_id: usize,
        windows: &[TrackedWindow],
    ) -> (bool, Option<PendingPopup>) {
        let coord = self.coordinator_hwnd;
        if timer_id == TIMER_CLOCK {
            let changed = self.tray.refresh_clock(self.config.tray.clock_show_seconds);
            self.arm_clock_timer();
            if changed {
                self.push_tray_snapshot_and_relayout_if_needed(windows);
                if self.tray.tooltip.is_visible() {
                    if let Some((hmon, TooltipTarget::Right(TrayItemKind::Clock))) =
                        self.tooltip_hover.last_hovered()
                    {
                        self.show_tooltip_for_monitor_item(hmon, TrayItemKind::Clock);
                    }
                }
            }
            return (true, None);
        }
        if timer_id == TIMER_KEYBOARD_LAYOUT_POLL {
            let any_visible = self.config.tray.show_keyboard_layout
                && self.monitors.iter().any(MonitorTaskbar::is_right_segment_visible);
            if !any_visible {
                self.sync_layout_poll_timer();
                return (true, None);
            }
            if self.is_keyboard_layout_frozen() {
                return (true, None);
            }
            if self.tray.refresh_keyboard_layout(self.last_fg_hwnd_raw) {
                self.push_tray_snapshot_and_relayout_if_needed(windows);
            }
            return (true, None);
        }
        if timer_id == TIMER_LAYOUT_SWITCH_VERIFY {
            if !coord.is_invalid() {
                unsafe {
                    let _ = KillTimer(Some(coord), TIMER_LAYOUT_SWITCH_VERIFY);
                }
            }
            match self.pending_layout_verify.take() {
                Some(LayoutVerifyMode::CyclicFallback { before_hkl }) => {
                    let changed = self.tray.refresh_keyboard_layout(self.last_fg_hwnd_raw);
                    if self.tray.layout_lang.hkl_raw == before_hkl {
                        fallback_switch_with_win_space();
                        let _ = self.tray.refresh_keyboard_layout(self.last_fg_hwnd_raw);
                        self.push_tray_snapshot_and_relayout_if_needed(windows);
                    } else if changed {
                        self.push_tray_snapshot_and_relayout_if_needed(windows);
                    }
                }
                Some(LayoutVerifyMode::ResyncOnly { target_hwnd_raw }) => {
                    if !self.is_keyboard_layout_frozen() {
                        let query_hwnd = if target_hwnd_raw != 0 {
                            target_hwnd_raw
                        } else {
                            self.last_fg_hwnd_raw
                        };
                        if self.tray.refresh_keyboard_layout(query_hwnd) {
                            self.push_tray_snapshot_and_relayout_if_needed(windows);
                            for tb in &self.monitors {
                                if tb.is_right_segment_visible() {
                                    if let Some(right) = &tb.right {
                                        right.paint_now();
                                    }
                                }
                            }
                        }
                    }
                }
                None => {}
            }
            return (true, None);
        }
        if timer_id == TIMER_TRAY_TOOLTIP {
            if !coord.is_invalid() {
                unsafe {
                    let _ = KillTimer(Some(coord), TIMER_TRAY_TOOLTIP);
                }
            }
            let blocked = is_tooltip_blocked(self.current_tooltip_block_context());
            match self.tooltip_hover.on_timer_fired(blocked) {
                TooltipHoverAction::ShowImmediate((hmon, target)) => {
                    self.show_tooltip_target(hmon, target);
                }
                _ => {
                    self.cancel_tooltip();
                }
            }
            return (true, None);
        }
        if timer_id == TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN {
            self.kill_supplemental_scan_timer();
            if self.tray.host.is_none() {
                return (true, None);
            }
            if is_overflow_grid_open()
                || self.overflow_context_menu_active
                || self.pinned_menu_session.is_some()
                || self.rmb_fsm.is_active()
                || self.pending_supplemental_scan.is_some()
                || self.is_any_monitor_fullscreen()
            {
                if self.supplemental_scan_postpones < MAX_SUPPLEMENTAL_SCAN_POSTPONES {
                    self.supplemental_scan_postpones += 1;
                    debug!(
                        postpones = self.supplemental_scan_postpones,
                        "Postponing one-shot supplemental UIA scan while tray UI is busy"
                    );
                    self.arm_supplemental_scan_timer(TRAY_HOST_SUPPLEMENTAL_SCAN_DELAY_MS);
                }
                return (true, None);
            }
            let started_at = Instant::now();
            set_overflow_donor_probe_active(true);
            let _ = wake_shell_tray_invisibly();
            prepare_all_overflow_donors_invisibly(false);
            let ov_status = probe_overflow_window_status();
            if !should_invoke_chevron_to_open(ov_status, false) {
                self.try_complete_supplemental_scan(
                    OVERFLOW_POPULATE_MAX_RETRIES,
                    None,
                    started_at,
                );
                return (true, None);
            }
            let (invoked, _) = self.tray.uia_fallback.ensure_overflow_invoked_if_closed();
            prepare_all_overflow_donors_invisibly(false);
            if invoked {
                self.pending_supplemental_scan = Some(PendingSupplementalScan {
                    retries_left: OVERFLOW_POPULATE_MAX_RETRIES,
                    last_overflow_count: None,
                    started_at,
                });
                self.arm_overflow_verify_timer(OVERFLOW_POPULATE_RETRY_DELAY_MS);
                self.sync_overflow_wake_guard();
                self.sync_overflow_donor_probe_flag();
            } else {
                self.try_complete_supplemental_scan(0, None, started_at);
            }
            return (true, None);
        }
        if timer_id == TIMER_OVERFLOW_VERIFY {
            self.kill_overflow_verify_timer();
            let Some(pending) = self.pending_supplemental_scan.take() else {
                self.finish_overflow_wake_if_closed();
                return (true, None);
            };
            prepare_all_overflow_donors_invisibly(false);
            self.try_complete_supplemental_scan(
                pending.retries_left,
                pending.last_overflow_count,
                pending.started_at,
            );
            return (true, None);
        }
        if timer_id == TIMER_OVERFLOW_RMB_STAGE {
            self.kill_overflow_rmb_stage_timer();
            let actions = self
                .rmb_fsm
                .handle_event(RmbDispatchEvent::StageTimerFired);
            self.execute_rmb_actions(actions);
            return (true, None);
        }
        if timer_id == TIMER_OVERFLOW_DONOR_CLEANUP {
            let now_ms = self.rmb_now_ms();
            let actions = self
                .rmb_fsm
                .handle_event(RmbDispatchEvent::CleanupTimerFired { now_ms });
            self.execute_rmb_actions(actions);
            return (true, None);
        }
        if timer_id == TIMER_OVERFLOW_MENU_GUARD {
            let now_ms = self.rmb_now_ms();
            let actions = self
                .rmb_fsm
                .handle_event(RmbDispatchEvent::MenuGuardTimerFired { now_ms });
            self.execute_rmb_actions(actions);
            return (true, None);
        }
        if timer_id == TIMER_PINNED_MENU_WATCHDOG {
            self.poll_pinned_menu_watchdog();
            return (true, None);
        }
        if timer_id == TIMER_TRAY_POST_MENU_PRUNE {
            if !coord.is_invalid() {
                unsafe {
                    let _ = KillTimer(Some(coord), TIMER_TRAY_POST_MENU_PRUNE);
                }
            }
            let pruned = self
                .tray
                .host
                .as_ref()
                .is_some_and(crate::tray::host::TrayIconHost::prune_dead_icons);
            if pruned {
                self.sync_host_tray_icons(windows);
            }
            if self.tray_post_menu_prune_stage == 1 && !coord.is_invalid() {
                self.tray_post_menu_prune_stage = 2;
                unsafe {
                    let _ = SetTimer(
                        Some(coord),
                        TIMER_TRAY_POST_MENU_PRUNE,
                        TRAY_POST_MENU_PRUNE_SECOND_DELTA_MS,
                        None,
                    );
                }
            } else {
                self.tray_post_menu_prune_stage = 0;
            }
            return (true, None);
        }
        if timer_id == TIMER_OVERFLOW_WAKE_GUARD {
            if !is_shell_tray_wake_active()
                && !is_shell_tray_hit_test_active()
                && !is_overflow_donor_active()
            {
                self.overflow_wake_guard_active = false;
                if !coord.is_invalid() {
                    unsafe {
                        let _ = KillTimer(Some(coord), TIMER_OVERFLOW_WAKE_GUARD);
                    }
                }
            } else if self.pending_supplemental_scan.is_none() && !self.rmb_fsm.is_donor_busy() {
                dismiss_and_hide_all_overflow_donors();
                set_shell_tray_hit_testable(false);
                sleep_shell_tray_after_overflow_wake();
                self.overflow_wake_guard_active = false;
                if !coord.is_invalid() {
                    unsafe {
                        let _ = KillTimer(Some(coord), TIMER_OVERFLOW_WAKE_GUARD);
                    }
                }
                self.evaluate_occlusions();
            }
            return (true, None);
        }
        if timer_id == TIMER_SYSTEM_OVERLAY_SWITCH {
            if !coord.is_invalid() {
                unsafe {
                    let _ = KillTimer(Some(coord), TIMER_SYSTEM_OVERLAY_SWITCH);
                }
            }
            if let Some((target, target_hmonitor_raw)) = self.pending_overlay_switch.take() {
                debug!(
                    ?target,
                    target_hmonitor = target_hmonitor_raw,
                    "Executing deferred system overlay switch hotkey"
                );
                self.begin_pending_overlay_open(target, target_hmonitor_raw);
            }
            return (true, None);
        }
        if timer_id == TIMER_OVERLAY_REPOSITION_VERIFY {
            self.kill_overlay_verify_timer();
            let prev_verify = self.flyout_lift_verify;
            self.evaluate_occlusions();
            if let Some(pending) = self.pending_overlay_target {
                let confirmed = self.active_overlay.kind() == Some(pending.kind)
                    && self.active_overlay.hmonitor_raw() == Some(pending.target_hmonitor_raw);
                let expired = !pending.is_active_for(
                    pending.kind,
                    Instant::now(),
                    Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS),
                );
                if confirmed || expired {
                    debug!(
                        kind = ?pending.kind,
                        target_hmonitor = pending.target_hmonitor_raw,
                        confirmed,
                        expired,
                        "Cleared pending_overlay_target after verify timer"
                    );
                    self.pending_overlay_target = None;
                }
            }
            let still_active_start_or_search = matches!(
                self.active_overlay,
                ActiveShellOverlay::Start { .. } | ActiveShellOverlay::Search { .. }
            );
            if let Some(mut state) = self.flyout_lift_verify {
                let rect_changed_or_missing = state.hwnd_raw == 0
                    || prev_verify.is_none_or(|p| {
                        p.hwnd_raw != state.hwnd_raw || p.last_win_rect != state.last_win_rect
                    });
                let within_animation_window = state.opened_at.elapsed() < Duration::from_millis(200);
                if should_arm_flyout_followup_verify(
                    still_active_start_or_search,
                    state.followup_remaining,
                    state.last_moved,
                    rect_changed_or_missing,
                    within_animation_window,
                ) {
                    state.followup_remaining = false;
                    self.flyout_lift_verify = Some(state);
                    self.arm_overlay_verify_timer_ms(OVERLAY_REPOSITION_FOLLOWUP_DELAY_MS);
                }
            }
            return (true, None);
        }
        let mut handled_mon_timer = false;
        let mut hide_tip = false;
        let len = self.monitors.len();
        for i in 0..len {
            if timer_id == self.monitors[i].delay_timer_id {
                unsafe {
                    let _ = KillTimer(Some(coord), self.monitors[i].delay_timer_id);
                }
                if self.monitors[i].fullscreen_active {
                    handled_mon_timer = true;
                    break;
                }
                let acts = self.monitors[i]
                    .shyness
                    .handle_event(ShynessEvent::TimerTick);
                self.execute_monitor_shyness_actions(i, acts);
                hide_tip = !self.monitors[i].is_right_segment_visible()
                    && !self.monitors[i].is_left_segment_visible();
                handled_mon_timer = true;
                break;
            }
            if timer_id == self.monitors[i].anim_timer_id {
                if self.monitors[i].fullscreen_active {
                    unsafe {
                        let _ = KillTimer(Some(coord), self.monitors[i].anim_timer_id);
                    }
                    self.monitors[i].anim_last_tick = None;
                    handled_mon_timer = true;
                    break;
                }
                let now = Instant::now();
                let dt_ms = self.monitors[i]
                    .anim_last_tick
                    .map(|prev| now.saturating_duration_since(prev).as_secs_f32() * 1000.0)
                    .unwrap_or_else(|| {
                        animation_frame_interval_ms(self.monitors[i].monitor.refresh_hz) as f32
                    });
                self.monitors[i].anim_last_tick = Some(now);
                let acts = self.monitors[i]
                    .shyness
                    .handle_event(ShynessEvent::AnimationStep { dt_ms });
                self.execute_monitor_shyness_actions(i, acts);
                hide_tip = !self.monitors[i].is_right_segment_visible()
                    && !self.monitors[i].is_left_segment_visible();
                handled_mon_timer = true;
                break;
            }
            if timer_id == self.monitors[i].keep_alive_timer_id {
                if !self.monitors[i].fullscreen_active
                    && self.monitors[i].shyness.should_poll_keep_alive()
                {
                    let acts = self.monitors[i].poll_keep_alive_actions();
                    self.execute_monitor_shyness_actions(i, acts);
                } else {
                    self.monitors[i].sync_keep_alive_timer(coord);
                }
                handled_mon_timer = true;
                break;
            }
        }
        if handled_mon_timer {
            self.sync_layout_poll_timer();
            if hide_tip {
                self.cancel_tooltip();
            }
            return (true, None);
        }
        (false, None)
    }

    pub fn set_monitor_lock(&mut self, hmonitor_raw: isize, locked: bool) {
        if let Some(mon_idx) = self
            .monitors
            .iter()
            .position(|m| m.monitor.hmonitor_raw == hmonitor_raw)
        {
            let acts = self.monitors[mon_idx].set_popup_lock_actions(locked);
            self.execute_monitor_shyness_actions(mon_idx, acts);
        }
    }

    pub fn refresh_pointer_presence(&mut self, hmonitor_raw: isize) {
        if let Some(mon_idx) = self
            .monitors
            .iter()
            .position(|m| m.monitor.hmonitor_raw == hmonitor_raw)
        {
            let acts = self.monitors[mon_idx].refresh_pointer_presence_actions();
            self.execute_monitor_shyness_actions(mon_idx, acts);
        }
    }

    fn execute_overlay_trigger_click(&mut self, trigger: OverlayTriggerKind, hmonitor_raw: isize) {
        self.evaluate_occlusions();
        let pressed = self.overlay_on_press.take();
        let overlay_on_press = match pressed {
            Some((btn, snap)) if btn == trigger => snap,
            _ => resolve_overlay_on_press(
                self.active_overlay,
                self.last_closed_overlay,
                Instant::now(),
                Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS),
            ),
        };
        let action = decide_overlay_trigger_action(overlay_on_press, self.active_overlay, trigger);
        debug!(
            hmonitor = hmonitor_raw,
            target = ?trigger,
            ?overlay_on_press,
            current_active = ?self.active_overlay,
            ?action,
            "Overlay trigger click decision"
        );
        self.last_closed_overlay = None;
        match action {
            OverlayTriggerAction::NoOp => {
                self.clear_pending_overlay_target();
            }
            OverlayTriggerAction::Dismiss(DismissMethod::Escape) => {
                self.clear_pending_overlay_target();
                send_escape_key();
            }
            OverlayTriggerAction::Dismiss(DismissMethod::WinKey) => {
                self.clear_pending_overlay_target();
                send_win_key();
            }
            OverlayTriggerAction::OpenImmediate(target) => {
                self.begin_pending_overlay_open(target, hmonitor_raw);
            }
            OverlayTriggerAction::Switch {
                dismiss_current,
                open_target,
            } => {
                self.clear_pending_overlay_target();
                if let Some(method) = dismiss_current {
                    match method {
                        DismissMethod::Escape => send_escape_key(),
                        DismissMethod::WinKey => send_win_key(),
                    }
                }
                self.schedule_overlay_switch(open_target, hmonitor_raw);
            }
        }
    }

    /// Processes a single UI event from a segment HWND. Returns a `PendingPopup` when a
    /// click should display a dark Fluent menu or overflow grid outside any `RefCell` borrow.
    pub fn handle_segment_event(
        &mut self,
        event: SegmentUiEvent,
        windows: &[TrackedWindow],
    ) -> Option<PendingPopup> {
        let coord = self.coordinator_hwnd;
        match event {
            SegmentUiEvent::PointerEnter { hmonitor_raw, kind } => {
                if let Some(mon_idx) = self
                    .monitors
                    .iter()
                    .position(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                {
                    let was_empty = self.monitors[mon_idx].hovered_segments_mask == 0;
                    self.monitors[mon_idx].hovered_segments_mask |= segment_bit(kind);
                    if self.monitors[mon_idx].shyness.is_occluded() {
                        if self.monitors[mon_idx].shyness.state() == ShynessState::Hiding {
                            let acts = self.monitors[mon_idx]
                                .shyness
                                .handle_event(ShynessEvent::SegmentPointerEnter);
                            self.execute_monitor_shyness_actions(mon_idx, acts);
                        } else {
                            let acts = self.monitors[mon_idx].poll_keep_alive_actions();
                            self.execute_monitor_shyness_actions(mon_idx, acts);
                        }
                    } else if was_empty {
                        let acts = self.monitors[mon_idx]
                            .shyness
                            .handle_event(ShynessEvent::SegmentPointerEnter);
                        self.execute_monitor_shyness_actions(mon_idx, acts);
                    }
                }
                self.sync_layout_poll_timer();
                None
            }
            SegmentUiEvent::PointerLeave { hmonitor_raw, kind } => {
                if matches!(kind, SegmentKind::Left | SegmentKind::Right) {
                    self.cancel_tooltip();
                }
                if let Some(mon_idx) = self
                    .monitors
                    .iter()
                    .position(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                {
                    self.monitors[mon_idx].hovered_segments_mask &= !segment_bit(kind);
                    if self.monitors[mon_idx].shyness.is_occluded() {
                        // Keep-alive band is the source of truth while occluded so crossing gaps
                        // or resting at y = monitor.bottom - 1 never triggers premature hiding.
                        let acts = self.monitors[mon_idx].poll_keep_alive_actions();
                        self.execute_monitor_shyness_actions(mon_idx, acts);
                    } else if self.monitors[mon_idx].hovered_segments_mask == 0 {
                        let acts = self.monitors[mon_idx]
                            .shyness
                            .handle_event(ShynessEvent::SegmentPointerLeave);
                        self.execute_monitor_shyness_actions(mon_idx, acts);
                    }
                }
                self.sync_layout_poll_timer();
                None
            }
            SegmentUiEvent::HoverItemChanged {
                hmonitor_raw,
                kind,
                item_index,
            } => {
                if !matches!(kind, SegmentKind::Left | SegmentKind::Right) {
                    return None;
                }
                let blocked = is_tooltip_blocked(self.current_tooltip_block_context());
                let target = item_index.and_then(|idx| {
                    let tb = self
                        .monitors
                        .iter()
                        .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;
                    match kind {
                        SegmentKind::Right => tb
                            .right_items
                            .get(idx)
                            .map(|it| (hmonitor_raw, TooltipTarget::Right(it.kind))),
                        SegmentKind::Left => tb
                            .left_items
                            .get(idx)
                            .map(|it| (hmonitor_raw, TooltipTarget::Left(it.group))),
                        SegmentKind::Center => None,
                    }
                });
                match self.tooltip_hover.on_hover_changed(target, blocked) {
                    TooltipHoverAction::None => {}
                    TooltipHoverAction::HideAndCancel => {
                        self.cancel_tooltip();
                    }
                    TooltipHoverAction::ShowImmediate((hmon, tgt)) => {
                        unsafe {
                            let _ = KillTimer(Some(coord), TIMER_TRAY_TOOLTIP);
                        }
                        self.show_tooltip_target(hmon, tgt);
                    }
                    TooltipHoverAction::ArmTimer(_) => {
                        if !coord.is_invalid() {
                            unsafe {
                                let _ = SetTimer(
                                    Some(coord),
                                    TIMER_TRAY_TOOLTIP,
                                    TRAY_TOOLTIP_DELAY_MS,
                                    None,
                                );
                            }
                        }
                    }
                }
                None
            }
            SegmentUiEvent::MouseWheel {
                hmonitor_raw,
                kind,
                item_index,
                delta,
            } => {
                if kind != SegmentKind::Right {
                    return None;
                }
                let tray_kind = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                    .and_then(|tb| tb.right_items.get(item_index))
                    .map(|it| it.kind);
                if tray_kind == Some(TrayItemKind::Volume) {
                    let changed = self
                        .tray
                        .volume
                        .adjust_volume_by_wheel(delta, self.config.tray.volume_wheel_step);
                    if changed {
                        self.push_tray_snapshot();
                    }
                    if is_tooltip_blocked(self.current_tooltip_block_context()) {
                        self.cancel_tooltip();
                    } else {
                        // Immediately show/refresh percentage tooltip while scrolling volume.
                        let _ = self.tooltip_hover.on_hover_changed(
                            Some((hmonitor_raw, TooltipTarget::Right(TrayItemKind::Volume))),
                            false,
                        );
                        if !coord.is_invalid() {
                            unsafe {
                                let _ = KillTimer(Some(coord), TIMER_TRAY_TOOLTIP);
                            }
                        }
                        self.show_tooltip_for_monitor_item(hmonitor_raw, TrayItemKind::Volume);
                    }
                }
                None
            }
            SegmentUiEvent::RightButtonDown { .. } => {
                let _ = self.tooltip_hover.on_mouse_button_down();
                self.cancel_tooltip();
                None
            }
            SegmentUiEvent::LeftButtonDown {
                hmonitor_raw,
                kind,
                item_index,
            } => {
                self.cancel_pending_overlay_switch();
                let _ = self.tooltip_hover.on_mouse_button_down();
                self.cancel_tooltip();
                if kind == SegmentKind::Left {
                    self.monitor_flyout_was_open_on_press = should_suppress_language_menu_open(
                        active_monitor_flyout_hmonitor() == Some(hmonitor_raw),
                        self.last_monitor_flyout_closed,
                        hmonitor_raw,
                        Instant::now(),
                        Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS),
                    );
                } else {
                    self.monitor_flyout_was_open_on_press = false;
                }
                let Some(item_index) = item_index else {
                    self.overflow_was_open_on_press = false;
                    self.overlay_on_press = None;
                    return None;
                };
                let trigger = match kind {
                    SegmentKind::Center => self
                        .monitors
                        .iter()
                        .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                        .and_then(|tb| tb.center_items.get(item_index))
                        .and_then(|item| match item.kind {
                            CenterItemKind::System(sys) => Some(OverlayTriggerKind::from(sys)),
                            _ => None,
                        }),
                    SegmentKind::Right => self
                        .monitors
                        .iter()
                        .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                        .and_then(|tb| tb.right_items.get(item_index))
                        .and_then(|item| match item.kind {
                            TrayItemKind::Volume | TrayItemKind::Network => {
                                Some(OverlayTriggerKind::QuickSettings)
                            }
                            TrayItemKind::Clock | TrayItemKind::Notifications => {
                                Some(OverlayTriggerKind::NotificationCenter)
                            }
                            TrayItemKind::Chevron
                            | TrayItemKind::PinnedIcon(_)
                            | TrayItemKind::KeyboardLayout => None,
                        }),
                    SegmentKind::Left => None,
                };
                let right_down_kind = if kind == SegmentKind::Right {
                    self.monitors
                        .iter()
                        .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                        .and_then(|tb| tb.right_items.get(item_index))
                        .map(|item| item.kind)
                } else {
                    None
                };
                if right_down_kind == Some(TrayItemKind::Chevron) {
                    self.overflow_was_open_on_press = should_suppress_language_menu_open(
                        is_overflow_grid_open() || is_popup_menu_open(),
                        self.last_overflow_closed,
                        hmonitor_raw,
                        Instant::now(),
                        Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS),
                    );
                    self.overlay_on_press = None;
                } else {
                    self.overflow_was_open_on_press = false;
                }
                if right_down_kind == Some(TrayItemKind::KeyboardLayout) {
                    self.language_menu_was_open_on_press = should_suppress_language_menu_open(
                        is_popup_menu_open(),
                        self.last_language_menu_closed,
                        hmonitor_raw,
                        Instant::now(),
                        Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS),
                    );
                } else {
                    self.language_menu_was_open_on_press = false;
                }
                if let Some(trig) = trigger {
                    self.evaluate_occlusions();
                    let snap = resolve_overlay_on_press(
                        self.active_overlay,
                        self.last_closed_overlay,
                        Instant::now(),
                        Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS),
                    );
                    debug!(
                        target = ?trig,
                        ?snap,
                        active = ?self.active_overlay,
                        "Captured overlay_on_press"
                    );
                    self.overlay_on_press = Some((trig, snap));
                } else {
                    self.overlay_on_press = None;
                }
                None
            }
            SegmentUiEvent::LeftClick {
                hmonitor_raw,
                kind,
                item_index,
                screen_x,
                screen_y,
            } => {
                self.cancel_pending_overlay_switch();
                self.cancel_tooltip();
                self.end_pinned_context_menu_session();

                if kind == SegmentKind::Left {
                    self.clear_pending_overlay_target();
                    self.overlay_on_press = None;
                    let suppress = std::mem::take(&mut self.monitor_flyout_was_open_on_press);
                    self.pending_flyout_request = Some(if suppress {
                        MonitorFlyoutRequest::Close("left_segment_toggle")
                    } else {
                        MonitorFlyoutRequest::Toggle(hmonitor_raw)
                    });
                    return None;
                }
                if is_monitor_flyout_open() {
                    self.pending_flyout_request = Some(MonitorFlyoutRequest::Close("other_click"));
                }

                if kind == SegmentKind::Right {
                    let (tray_kind, anchor_opt) = {
                        let Some(tb) = self
                            .monitors
                            .iter()
                            .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                        else {
                            return None;
                        };
                        let Some(it) = tb.right_items.get(item_index) else {
                            return None;
                        };
                        let anchor = tb.right.as_ref().map(|rw| {
                            let [l, _, r, _] = it.rect_dip;
                            PendingOverflowAnchor {
                                hmonitor_raw,
                                monitor_bounds: tb.monitor.bounds,
                                dpi: tb.monitor.dpi_x,
                                anchor_center_x: rw.rect().left
                                    + dip_to_px((l + r) * 0.5, tb.monitor.scale),
                                anchor_top_y: rw.rect().top,
                            }
                        });
                        (it.kind, anchor)
                    };

                    match tray_kind {
                        TrayItemKind::Chevron => {
                            self.clear_pending_overlay_target();
                            self.overlay_on_press = None;
                            let was_open_on_press =
                                std::mem::take(&mut self.overflow_was_open_on_press);
                            if should_suppress_language_menu_open(
                                was_open_on_press,
                                self.last_overflow_closed,
                                hmonitor_raw,
                                Instant::now(),
                                Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS),
                            ) {
                                self.last_overflow_closed = None;
                                self.finish_overflow_wake_if_closed();
                                return None;
                            }
                            let Some(anchor) = anchor_opt else {
                                return None;
                            };
                            let cancelled_supplemental =
                                self.pending_supplemental_scan.take().is_some();
                            if cancelled_supplemental {
                                self.kill_overflow_verify_timer();
                                dismiss_and_hide_all_overflow_donors();
                                sleep_shell_tray_after_overflow_wake();
                                self.sync_overflow_wake_guard();
                                self.sync_overflow_donor_probe_flag();
                                if self.supplemental_scan_postpones < MAX_SUPPLEMENTAL_SCAN_POSTPONES {
                                    self.supplemental_scan_postpones += 1;
                                    self.arm_supplemental_scan_timer(
                                        TRAY_HOST_SUPPLEMENTAL_SCAN_DELAY_MS,
                                    );
                                }
                            }
                            self.finish_overflow_donor_cleanup();
                            return Some(self.build_host_overflow_popup(anchor, windows));
                        }
                        TrayItemKind::PinnedIcon(pin_idx) => {
                            self.clear_pending_overlay_target();
                            self.overlay_on_press = None;
                            self.dispatch_host_pinned_click(
                                hmonitor_raw,
                                pin_idx,
                                TrayClickKind::Left,
                                screen_x,
                                screen_y,
                                windows,
                            );
                            return None;
                        }
                        TrayItemKind::Volume | TrayItemKind::Network => {
                            self.execute_overlay_trigger_click(
                                OverlayTriggerKind::QuickSettings,
                                hmonitor_raw,
                            );
                        }
                        TrayItemKind::Clock | TrayItemKind::Notifications => {
                            self.execute_overlay_trigger_click(
                                OverlayTriggerKind::NotificationCenter,
                                hmonitor_raw,
                            );
                        }
                        TrayItemKind::KeyboardLayout => {
                            self.clear_pending_overlay_target();
                            self.overlay_on_press = None;
                            let was_open_on_press =
                                std::mem::take(&mut self.language_menu_was_open_on_press);
                            if should_suppress_language_menu_open(
                                was_open_on_press,
                                self.last_language_menu_closed,
                                hmonitor_raw,
                                Instant::now(),
                                Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS),
                            ) {
                                self.last_language_menu_closed = None;
                                return None;
                            }
                            self.last_language_menu_closed = None;
                            let Some(anchor) = anchor_opt else {
                                return None;
                            };
                            let target_hwnd_raw =
                                capture_layout_target_hwnd_raw(self.last_fg_hwnd_raw);
                            self.tray.observe_keyboard_layout_anomalies();
                            let current_state = query_keyboard_layout(target_hwnd_raw);
                            if current_state != self.tray.layout_lang {
                                self.tray.layout_lang = current_state.clone();
                                self.push_tray_snapshot();
                            }
                            let layouts = enumerate_keyboard_layouts(current_state.hkl_raw);
                            let mut rows = Vec::with_capacity(layouts.len() + 3);
                            rows.push(MenuRow::Header("Раскладка клавиатуры".to_string()));
                            for entry in layouts {
                                rows.push(MenuRow::Item {
                                    label: entry.menu_label(),
                                    icon: if entry.is_active {
                                        MenuRowIcon::Glyph(MenuGlyph::Check)
                                    } else {
                                        MenuRowIcon::None
                                    },
                                    command: PopupMenuCommand::SelectKeyboardLayout {
                                        hkl_raw: entry.hkl_raw,
                                        target_hwnd_raw,
                                    },
                                    checked: entry.is_active,
                                    enabled: true,
                                });
                            }
                            rows.push(MenuRow::Separator);
                            rows.push(MenuRow::Item {
                                label: "Дополнительные параметры клавиатуры".to_string(),
                                icon: MenuRowIcon::Glyph(MenuGlyph::Settings),
                                command: PopupMenuCommand::OpenSettingsUri(
                                    "ms-settings:typing".to_string(),
                                ),
                                checked: false,
                                enabled: true,
                            });
                            return Some(PendingPopup::LanguageMenu(PendingPopupMenu {
                                hmonitor_raw,
                                monitor_bounds: anchor.monitor_bounds,
                                dpi: anchor.dpi,
                                anchor_center_x: anchor.anchor_center_x,
                                anchor_top_y: anchor.anchor_top_y,
                                appearance: self.config.appearance.clone(),
                                palette: self.resolved_theme(),
                                render_ctx: Rc::clone(&self.render_ctx),
                                rows,
                            }));
                        }
                    }
                    return None;
                }

                let sys_btn = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                    .and_then(|tb| tb.center_items.get(item_index))
                    .and_then(|item| match item.kind {
                        CenterItemKind::System(sys) => Some(sys),
                        _ => None,
                    });
                if let Some(sys) = sys_btn {
                    self.execute_overlay_trigger_click(sys.into(), hmonitor_raw);
                    return None;
                }

                self.clear_pending_overlay_target();
                self.overlay_on_press = None;
                let tb = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;
                let item = tb.center_items.get(item_index)?;
                debug!(
                    hmonitor = hmonitor_raw,
                    item_index,
                    kind = ?item.kind,
                    "Handling LeftClick on center item"
                );
                match &item.kind {
                    CenterItemKind::System(_) => None,
                    CenterItemKind::PinnedApp { exe_path, .. } => {
                        launch_command(exe_path);
                        None
                    }
                    CenterItemKind::Window { hwnd_raw, .. } => {
                        toggle_or_activate_window(HWND(*hwnd_raw as *mut _), true);
                        None
                    }
                    CenterItemKind::AppGroup {
                        exe_path,
                        launch_command: cmd,
                        windows,
                        ..
                    } => {
                        let rep_hwnd = windows
                            .iter()
                            .find(|w| w.is_active)
                            .or_else(|| windows.first())
                            .map(|w| w.hwnd_raw);
                        let header_name = resolve_app_display_name(
                            rep_hwnd,
                            cmd.as_deref(),
                            exe_path.as_deref(),
                        );
                        let [l, _, r, _] = item.rect_dip;
                        let anchor_center_x =
                            tb.center.rect().left + dip_to_px((l + r) * 0.5, tb.monitor.scale);
                        let anchor_top_y = tb.center.rect().top;

                        let mut rows = Vec::with_capacity(windows.len() + 1);
                        rows.push(MenuRow::Header(header_name));
                        {
                            let mut cache = self.icon_cache.borrow_mut();
                            for w in windows {
                                let icon = cache
                                    .resolve_window_icon(
                                        &self.render_ctx.wic_factory,
                                        HWND(w.hwnd_raw as *mut _),
                                        exe_path.as_deref(),
                                    )
                                    .map(|ci| MenuRowIcon::Bitmap(ci.image))
                                    .unwrap_or(MenuRowIcon::Glyph(MenuGlyph::AppFallback));
                                rows.push(MenuRow::Item {
                                    label: w.title.clone(),
                                    icon,
                                    command: PopupMenuCommand::ActivateWindow(w.hwnd_raw),
                                    checked: w.is_active,
                                    enabled: true,
                                });
                            }
                        }

                        Some(PendingPopup::Menu(PendingPopupMenu {
                            hmonitor_raw,
                            monitor_bounds: tb.monitor.bounds,
                            dpi: tb.monitor.dpi_x,
                            anchor_center_x,
                            anchor_top_y,
                            appearance: self.config.appearance.clone(),
                            palette: self.resolved_theme(),
                            render_ctx: Rc::clone(&self.render_ctx),
                            rows,
                        }))
                    }
                }
            }
            SegmentUiEvent::LeftDoubleClick {
                hmonitor_raw,
                kind,
                item_index,
                screen_x,
                screen_y,
            } => {
                self.cancel_pending_overlay_switch();
                self.clear_pending_overlay_target();
                self.cancel_tooltip();
                self.overlay_on_press = None;
                if kind == SegmentKind::Right && self.tray.host.is_some() {
                    let tray_kind = self
                        .monitors
                        .iter()
                        .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                        .and_then(|tb| tb.right_items.get(item_index))
                        .map(|it| it.kind);
                    if let Some(TrayItemKind::PinnedIcon(pin_idx)) = tray_kind {
                        self.dispatch_host_pinned_click(
                            hmonitor_raw,
                            pin_idx,
                            TrayClickKind::DoubleLeft,
                            screen_x,
                            screen_y,
                            windows,
                        );
                    }
                }
                None
            }
            SegmentUiEvent::MiddleClick {
                hmonitor_raw,
                kind,
                item_index,
                screen_x,
                screen_y,
            } => {
                self.cancel_pending_overlay_switch();
                self.clear_pending_overlay_target();
                self.cancel_tooltip();
                self.overlay_on_press = None;
                if kind == SegmentKind::Right {
                    let tray_kind = self
                        .monitors
                        .iter()
                        .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                        .and_then(|tb| tb.right_items.get(item_index))
                        .map(|it| it.kind);
                    if let Some(TrayItemKind::PinnedIcon(pin_idx)) = tray_kind {
                        if self.tray.host.is_some() {
                            self.dispatch_host_pinned_click(
                                hmonitor_raw,
                                pin_idx,
                                TrayClickKind::Middle,
                                screen_x,
                                screen_y,
                                windows,
                            );
                        }
                        return None;
                    }
                    if tray_kind == Some(TrayItemKind::Volume) && self.tray.volume.toggle_mute() {
                        self.push_tray_snapshot();
                    } else if tray_kind == Some(TrayItemKind::KeyboardLayout) {
                        if let Some(before_hkl) = request_layout_switch(self.last_fg_hwnd_raw) {
                            self.tray.observe_keyboard_layout_anomalies();
                            self.arm_layout_switch_verify(LayoutVerifyMode::CyclicFallback {
                                before_hkl,
                            });
                        } else {
                            let _ = self.tray.refresh_keyboard_layout(self.last_fg_hwnd_raw);
                            self.push_tray_snapshot();
                        }
                    }
                    return None;
                }
                let tb = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;
                let item = tb.center_items.get(item_index)?;
                debug!(
                    hmonitor = hmonitor_raw,
                    item_index,
                    kind = ?item.kind,
                    "Handling MiddleClick on center item"
                );
                match &item.kind {
                    CenterItemKind::PinnedApp { exe_path, .. } => launch_command(exe_path),
                    CenterItemKind::Window {
                        launch_command: cmd,
                        exe_path,
                        ..
                    }
                    | CenterItemKind::AppGroup {
                        launch_command: cmd,
                        exe_path,
                        ..
                    } => {
                        if let Some(target) = cmd.as_deref().or(exe_path.as_deref()) {
                            launch_command(target);
                        }
                    }
                    _ => {}
                }
                None
            }
            SegmentUiEvent::RightClick {
                hmonitor_raw,
                kind,
                item_index,
                screen_x,
                screen_y,
            } => {
                self.cancel_pending_overlay_switch();
                self.clear_pending_overlay_target();
                self.cancel_tooltip();
                self.overlay_on_press = None;
                debug!(
                    hmonitor = hmonitor_raw,
                    ?kind,
                    ?item_index,
                    screen_x,
                    screen_y,
                    "Handling RightClick"
                );
                let tb = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;

                let seg_rect = match kind {
                    SegmentKind::Left => tb
                        .left
                        .as_ref()
                        .map(|w| w.rect())
                        .unwrap_or(tb.base_layout.center),
                    SegmentKind::Center => tb.center.rect(),
                    SegmentKind::Right => tb
                        .right
                        .as_ref()
                        .map(|w| w.rect())
                        .unwrap_or(tb.base_layout.center),
                };

                if is_monitor_flyout_open() {
                    self.pending_flyout_request = Some(MonitorFlyoutRequest::Close("right_click"));
                }
                if kind == SegmentKind::Left {
                    self.end_pinned_context_menu_session();
                    let tb = self
                        .monitors
                        .iter()
                        .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;
                    let left_item = item_index.and_then(|idx| tb.left_items.get(idx));
                    let (anchor_center_x, anchor_top_y) = match (left_item, tb.left.as_ref()) {
                        (Some(it), Some(lw)) => {
                            let [l, _, r, _] = it.rect_dip;
                            (
                                lw.rect().left + dip_to_px((l + r) * 0.5, tb.monitor.scale),
                                lw.rect().top,
                            )
                        }
                        _ => (screen_x, seg_rect.top),
                    };
                    let mut rows = Vec::with_capacity(7);
                    push_left_monitor_menu_rows(&mut rows);
                    return Some(PendingPopup::Menu(PendingPopupMenu {
                        hmonitor_raw,
                        monitor_bounds: tb.monitor.bounds,
                        dpi: tb.monitor.dpi_x,
                        anchor_center_x,
                        anchor_top_y,
                        appearance: self.config.appearance.clone(),
                        palette: self.resolved_theme(),
                        render_ctx: Rc::clone(&self.render_ctx),
                        rows,
                    }));
                }

                if kind == SegmentKind::Right {
                    let tray_item = item_index.and_then(|idx| tb.right_items.get(idx)).cloned();
                    if let Some(TrayItemKind::PinnedIcon(pin_idx)) = tray_item.as_ref().map(|it| it.kind)
                    {
                        self.begin_pinned_right_click(
                            hmonitor_raw,
                            pin_idx,
                            screen_x,
                            screen_y,
                            windows,
                        );
                        return None;
                    }
                    self.end_pinned_context_menu_session();
                    let tb = self
                        .monitors
                        .iter()
                        .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;
                    let (anchor_center_x, anchor_top_y) =
                        match (tray_item.as_ref(), tb.right.as_ref()) {
                            (Some(it), Some(rw)) => {
                                let [l, _, r, _] = it.rect_dip;
                                (
                                    rw.rect().left + dip_to_px((l + r) * 0.5, tb.monitor.scale),
                                    rw.rect().top,
                                )
                            }
                            _ => (screen_x, seg_rect.top),
                        };
                    let mut rows = Vec::new();
                    match tray_item.as_ref().map(|it| it.kind) {
                        Some(TrayItemKind::PinnedIcon(_)) => unreachable!(),
                        Some(TrayItemKind::Chevron) | None => {
                            rows.push(MenuRow::Item {
                                label: "Значки области уведомлений".to_string(),
                                icon: MenuRowIcon::Glyph(MenuGlyph::Settings),
                                command: PopupMenuCommand::OpenSettingsUri(
                                    "ms-settings:taskbar".to_string(),
                                ),
                                checked: false,
                                enabled: true,
                            });
                            rows.push(MenuRow::Separator);
                            push_standard_taskbar_menu_rows(&mut rows);
                        }
                        Some(TrayItemKind::Volume) => {
                            let vol = self.tray.volume.state();
                            rows.push(MenuRow::Item {
                                label: if vol.muted {
                                    "Включить звук"
                                } else {
                                    "Выключить звук"
                                }
                                .to_string(),
                                icon: MenuRowIcon::Glyph(if vol.muted {
                                    MenuGlyph::Volume
                                } else {
                                    MenuGlyph::VolumeMute
                                }),
                                command: PopupMenuCommand::ToggleMute,
                                checked: vol.muted,
                                enabled: vol.available,
                            });
                            rows.push(MenuRow::Item {
                                label: "Открыть микшер громкости".to_string(),
                                icon: MenuRowIcon::Glyph(MenuGlyph::Mixer),
                                command: PopupMenuCommand::OpenSettingsUri(
                                    "ms-settings:apps-volume".to_string(),
                                ),
                                checked: false,
                                enabled: true,
                            });
                            rows.push(MenuRow::Item {
                                label: "Параметры звука".to_string(),
                                icon: MenuRowIcon::Glyph(MenuGlyph::Settings),
                                command: PopupMenuCommand::OpenSettingsUri(
                                    "ms-settings:sound".to_string(),
                                ),
                                checked: false,
                                enabled: true,
                            });
                        }
                        Some(TrayItemKind::Network) => {
                            rows.push(MenuRow::Item {
                                label: "Параметры сети и Интернета".to_string(),
                                icon: MenuRowIcon::Glyph(MenuGlyph::Network),
                                command: PopupMenuCommand::OpenSettingsUri(
                                    "ms-settings:network".to_string(),
                                ),
                                checked: false,
                                enabled: true,
                            });
                        }
                        Some(TrayItemKind::Clock) => {
                            rows.push(MenuRow::Item {
                                label: "Настройка даты и времени".to_string(),
                                icon: MenuRowIcon::Glyph(MenuGlyph::Clock),
                                command: PopupMenuCommand::OpenSettingsUri(
                                    "ms-settings:dateandtime".to_string(),
                                ),
                                checked: false,
                                enabled: true,
                            });
                        }
                        Some(TrayItemKind::KeyboardLayout) => {
                            rows.push(MenuRow::Item {
                                label: "Языковые параметры".to_string(),
                                icon: MenuRowIcon::Glyph(MenuGlyph::Settings),
                                command: PopupMenuCommand::OpenSettingsUri(
                                    "ms-settings:regionlanguage".to_string(),
                                ),
                                checked: false,
                                enabled: true,
                            });
                            rows.push(MenuRow::Item {
                                label: "Дополнительные параметры клавиатуры".to_string(),
                                icon: MenuRowIcon::Glyph(MenuGlyph::Settings),
                                command: PopupMenuCommand::OpenSettingsUri(
                                    "ms-settings:typing".to_string(),
                                ),
                                checked: false,
                                enabled: true,
                            });
                            rows.push(MenuRow::Separator);
                            push_standard_taskbar_menu_rows(&mut rows);
                        }
                        _ => {
                            push_standard_taskbar_menu_rows(&mut rows);
                        }
                    }

                    return Some(PendingPopup::Menu(PendingPopupMenu {
                        hmonitor_raw,
                        monitor_bounds: tb.monitor.bounds,
                        dpi: tb.monitor.dpi_x,
                        anchor_center_x,
                        anchor_top_y,
                        appearance: self.config.appearance.clone(),
                        palette: self.resolved_theme(),
                        render_ctx: Rc::clone(&self.render_ctx),
                        rows,
                    }));
                }

                let item = if kind == SegmentKind::Center {
                    item_index.and_then(|idx| tb.center_items.get(idx))
                } else {
                    None
                };

                let (anchor_center_x, anchor_top_y) = match item {
                    Some(it)
                        if matches!(
                            it.kind,
                            CenterItemKind::PinnedApp { .. }
                                | CenterItemKind::Window { .. }
                                | CenterItemKind::AppGroup { .. }
                        ) =>
                    {
                        let [l, _, r, _] = it.rect_dip;
                        (
                            tb.center.rect().left + dip_to_px((l + r) * 0.5, tb.monitor.scale),
                            tb.center.rect().top,
                        )
                    }
                    _ => (screen_x, seg_rect.top),
                };

                let mut rows = Vec::new();
                match item.map(|i| &i.kind) {
                    Some(CenterItemKind::PinnedApp { exe_path, .. }) => {
                        let display_name =
                            resolve_app_display_name(None, Some(exe_path), Some(exe_path));
                        let jl = load_app_jump_list(
                            &self.render_ctx.wic_factory,
                            None,
                            Some(exe_path),
                            Some(exe_path),
                            self.config.taskbar.jump_list_max_items,
                        );
                        push_jump_list_rows(&mut rows, jl);
                        let app_icon = self
                            .icon_cache
                            .borrow_mut()
                            .resolve_exe_icon(&self.render_ctx.wic_factory, exe_path)
                            .map(|ci| MenuRowIcon::Bitmap(ci.image))
                            .unwrap_or(MenuRowIcon::Glyph(MenuGlyph::AppFallback));
                        rows.push(MenuRow::Item {
                            label: display_name,
                            icon: app_icon,
                            command: PopupMenuCommand::LaunchApp(exe_path.clone()),
                            checked: false,
                            enabled: true,
                        });
                        rows.push(MenuRow::Item {
                            label: "Открепить от панели задач".to_string(),
                            icon: MenuRowIcon::Glyph(MenuGlyph::Unpin),
                            command: PopupMenuCommand::TogglePin(exe_path.clone()),
                            checked: false,
                            enabled: true,
                        });
                    }
                    Some(CenterItemKind::Window {
                        hwnd_raw,
                        exe_path,
                        launch_command: cmd,
                        is_pinned,
                        ..
                    }) => {
                        let display_name = resolve_app_display_name(
                            Some(*hwnd_raw),
                            cmd.as_deref(),
                            exe_path.as_deref(),
                        );
                        let jl = load_app_jump_list(
                            &self.render_ctx.wic_factory,
                            Some(*hwnd_raw),
                            exe_path.as_deref(),
                            cmd.as_deref(),
                            self.config.taskbar.jump_list_max_items,
                        );
                        push_jump_list_rows(&mut rows, jl);
                        let app_icon = self
                            .icon_cache
                            .borrow_mut()
                            .resolve_window_icon(
                                &self.render_ctx.wic_factory,
                                HWND(*hwnd_raw as *mut _),
                                exe_path.as_deref(),
                            )
                            .map(|ci| MenuRowIcon::Bitmap(ci.image))
                            .unwrap_or(MenuRowIcon::Glyph(MenuGlyph::AppFallback));
                        if let Some(target) = cmd.as_deref().or(exe_path.as_deref()) {
                            rows.push(MenuRow::Item {
                                label: display_name,
                                icon: app_icon,
                                command: PopupMenuCommand::LaunchApp(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                            rows.push(MenuRow::Item {
                                label: if *is_pinned {
                                    "Открепить от панели задач"
                                } else {
                                    "Закрепить на панели задач"
                                }
                                .to_string(),
                                icon: MenuRowIcon::Glyph(if *is_pinned {
                                    MenuGlyph::Unpin
                                } else {
                                    MenuGlyph::Pin
                                }),
                                command: PopupMenuCommand::TogglePin(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                        }
                        rows.push(MenuRow::Item {
                            label: "Закрыть окно".to_string(),
                            icon: MenuRowIcon::Glyph(MenuGlyph::Close),
                            command: PopupMenuCommand::CloseWindows(vec![*hwnd_raw]),
                            checked: false,
                            enabled: true,
                        });
                    }
                    Some(CenterItemKind::AppGroup {
                        exe_path,
                        launch_command: cmd,
                        windows,
                        is_pinned,
                        ..
                    }) => {
                        let rep_hwnd = windows
                            .iter()
                            .find(|w| w.is_active)
                            .or_else(|| windows.first())
                            .map(|w| w.hwnd_raw);
                        let display_name = resolve_app_display_name(
                            rep_hwnd,
                            cmd.as_deref(),
                            exe_path.as_deref(),
                        );
                        let jl = load_app_jump_list(
                            &self.render_ctx.wic_factory,
                            rep_hwnd,
                            exe_path.as_deref(),
                            cmd.as_deref(),
                            self.config.taskbar.jump_list_max_items,
                        );
                        push_jump_list_rows(&mut rows, jl);
                        let app_icon = {
                            let mut cache = self.icon_cache.borrow_mut();
                            match rep_hwnd {
                                Some(raw) => cache.resolve_window_icon(
                                    &self.render_ctx.wic_factory,
                                    HWND(raw as *mut _),
                                    exe_path.as_deref(),
                                ),
                                None => exe_path
                                    .as_deref()
                                    .and_then(|p| cache.resolve_exe_icon(&self.render_ctx.wic_factory, p)),
                            }
                            .map(|ci| MenuRowIcon::Bitmap(ci.image))
                            .unwrap_or(MenuRowIcon::Glyph(MenuGlyph::AppFallback))
                        };
                        if let Some(target) = cmd.as_deref().or(exe_path.as_deref()) {
                            rows.push(MenuRow::Item {
                                label: display_name,
                                icon: app_icon,
                                command: PopupMenuCommand::LaunchApp(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                            rows.push(MenuRow::Item {
                                label: if *is_pinned {
                                    "Открепить от панели задач"
                                } else {
                                    "Закрепить на панели задач"
                                }
                                .to_string(),
                                icon: MenuRowIcon::Glyph(if *is_pinned {
                                    MenuGlyph::Unpin
                                } else {
                                    MenuGlyph::Pin
                                }),
                                command: PopupMenuCommand::TogglePin(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                        }
                        rows.push(MenuRow::Item {
                            label: format!("Закрыть все окна ({})", windows.len()),
                            icon: MenuRowIcon::Glyph(MenuGlyph::Close),
                            command: PopupMenuCommand::CloseWindows(
                                windows.iter().map(|w| w.hwnd_raw).collect(),
                            ),
                            checked: false,
                            enabled: true,
                        });
                    }
                    Some(CenterItemKind::System(_)) | None => {
                        push_standard_taskbar_menu_rows(&mut rows);
                    }
                }

                Some(PendingPopup::Menu(PendingPopupMenu {
                    hmonitor_raw,
                    monitor_bounds: tb.monitor.bounds,
                    dpi: tb.monitor.dpi_x,
                    anchor_center_x,
                    anchor_top_y,
                    appearance: self.config.appearance.clone(),
                    palette: self.resolved_theme(),
                    render_ctx: Rc::clone(&self.render_ctx),
                    rows,
                }))
            }
        }
    }

    /// Executes a selected popup menu command.
    pub fn execute_menu_command(
        &mut self,
        command: PopupMenuCommand,
        config_path: &Path,
        windows: &[TrackedWindow],
    ) -> MenuCommandOutcome {
        self.cancel_pending_overlay_switch();
        self.clear_pending_overlay_target();
        self.overlay_on_press = None;
        debug!(?command, "Executing popup menu command");
        match command {
            PopupMenuCommand::ActivateWindow(hwnd_raw) => {
                toggle_or_activate_window(HWND(hwnd_raw as *mut _), false);
                MenuCommandOutcome::None
            }
            PopupMenuCommand::LaunchApp(target) => {
                launch_command(&target);
                MenuCommandOutcome::None
            }
            PopupMenuCommand::LaunchJumpListItem(target) => {
                launch_jump_list_target(&target);
                MenuCommandOutcome::None
            }
            PopupMenuCommand::LaunchTaskManager => MenuCommandOutcome::LaunchTaskManager,
            PopupMenuCommand::LaunchResourceMonitor => MenuCommandOutcome::LaunchResourceMonitor,
            PopupMenuCommand::ToggleMonitorFlyout => MenuCommandOutcome::ToggleMonitorFlyout,
            PopupMenuCommand::DisableLeftSegment => MenuCommandOutcome::DisableLeftSegment,
            PopupMenuCommand::TogglePin(target) => {
                self.toggle_pin_app(config_path, &target, windows);
                MenuCommandOutcome::None
            }
            PopupMenuCommand::CloseWindows(hwnds) => {
                close_windows_async(&hwnds);
                MenuCommandOutcome::None
            }
            PopupMenuCommand::ToggleMute => {
                if self.tray.volume.toggle_mute() {
                    self.push_tray_snapshot();
                }
                MenuCommandOutcome::None
            }
            PopupMenuCommand::OpenSettingsUri(uri) => {
                launch_command(&uri);
                MenuCommandOutcome::None
            }
            PopupMenuCommand::SelectKeyboardLayout {
                hkl_raw,
                target_hwnd_raw,
            } => {
                let target_hwnd = if target_hwnd_raw != 0 {
                    Some(HWND(target_hwnd_raw as *mut _))
                } else {
                    None
                };
                let switched = switch_to_keyboard_layout(target_hwnd, hkl_raw);
                self.tray.observe_keyboard_layout_anomalies();
                if switched {
                    if target_hwnd_raw != 0 {
                        self.last_fg_hwnd_raw = target_hwnd_raw;
                    }
                    let optimistic = keyboard_layout_state_from_hkl(hkl_raw);
                    if self.tray.layout_lang != optimistic {
                        self.tray.layout_lang = optimistic;
                        self.push_tray_snapshot_and_relayout_if_needed(windows);
                        for tb in &self.monitors {
                            if tb.is_right_segment_visible() {
                                if let Some(right) = &tb.right {
                                    right.paint_now();
                                }
                            }
                        }
                    }
                    self.arm_layout_switch_verify(LayoutVerifyMode::ResyncOnly { target_hwnd_raw });
                } else if self.tray.refresh_keyboard_layout(self.last_fg_hwnd_raw) {
                    self.push_tray_snapshot_and_relayout_if_needed(windows);
                }
                MenuCommandOutcome::None
            }
            PopupMenuCommand::OpenSettings => MenuCommandOutcome::OpenSettings(None),
            PopupMenuCommand::OpenMonitorSettings => {
                MenuCommandOutcome::OpenSettings(Some(crate::settings_ui::controls::SettingsSection::Monitor))
            }
            PopupMenuCommand::ExitAuraBar => MenuCommandOutcome::Exit,
        }
    }

    fn toggle_pin_app(&mut self, config_path: &Path, target: &str, windows: &[TrackedWindow]) {
        let target_norm = normalize_launch_id(target);
        if target_norm.is_empty() {
            return;
        }
        if let Some(pos) = self
            .config
            .taskbar
            .pinned_apps
            .iter()
            .position(|p| normalize_launch_id(p) == target_norm)
        {
            self.config.taskbar.pinned_apps.remove(pos);
            info!(target, "Unpinned application from taskbar");
        } else {
            self.config.taskbar.pinned_apps.push(target.to_string());
            info!(target, "Pinned application to taskbar");
        }

        if let Err(err) = self.config.save(config_path) {
            warn!(path = %config_path.display(), error = %err, "Failed to persist pinned_apps to config.toml");
        }
        self.sync_windows(windows);
    }

    pub fn assert_topmost(&self) {
        let live_fs_hmon = detect_foreground_fullscreen_monitor().map(|fs| fs.hmonitor_raw);
        for tb in &self.monitors {
            let mon_fs = tb.fullscreen_active
                || (live_fs_hmon == Some(tb.monitor.hmonitor_raw)
                    && !does_overlay_bypass_fullscreen(
                        self.active_overlay,
                        tb.monitor.hmonitor_raw,
                    ));
            if !should_allow_monitor_topmost(mon_fs) {
                continue;
            }
            let right_yielding = self.is_right_yielding_for_monitor(tb.monitor.hmonitor_raw);
            if matches!(tb.shyness.state(), ShynessState::Hidden | ShynessState::Peeking) {
                tb.trigger.assert_topmost_if_active();
            } else if right_yielding {
                tb.self_heal_visible_segments_topmost(true);
            } else {
                tb.assert_topmost();
            }
        }
    }
}

impl Drop for TaskbarManager {
    fn drop(&mut self) {
        self.monitor_sampler = None;
        let _ = NativeTaskbarGuard::end_temporary_tray_menu_work_area();
        self.kill_all_timers();
        self.finish_overflow_donor_cleanup();
        dismiss_and_hide_all_overflow_donors();
        sleep_shell_tray_after_overflow_wake();
        set_overflow_donor_probe_active(false);
    }
}

fn push_jump_list_rows(rows: &mut Vec<MenuRow>, jl: jumplist::AppJumpList) {
    let mut added = false;
    for cat in jl.categories {
        if cat.items.is_empty() {
            continue;
        }
        added = true;
        rows.push(MenuRow::Header(cat.title));
        for entry in cat.items {
            let icon = entry
                .icon
                .map(MenuRowIcon::Bitmap)
                .unwrap_or(MenuRowIcon::Glyph(MenuGlyph::AppFallback));
            rows.push(MenuRow::Item {
                label: entry.title,
                icon,
                command: PopupMenuCommand::LaunchJumpListItem(entry.launch),
                checked: false,
                enabled: true,
            });
        }
    }
    if added {
        rows.push(MenuRow::Separator);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_light_dismissed_within_grace_returns_noop() {
        let closed_at = Instant::now();
        let grace = Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS);
        let search = ActiveShellOverlay::Search { hmonitor_raw: 1 };

        let on_press = resolve_overlay_on_press(
            ActiveShellOverlay::None,
            Some((search, closed_at)),
            closed_at + Duration::from_millis(120),
            grace,
        );
        assert_eq!(on_press, search);
        assert_eq!(
            decide_system_button_action(on_press, ActiveShellOverlay::None, SystemButtonKind::Search),
            SystemButtonAction::NoOp
        );
    }

    #[test]
    fn search_closed_past_grace_reopens_immediately() {
        let closed_at = Instant::now();
        let grace = Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS);
        let search = ActiveShellOverlay::Search { hmonitor_raw: 1 };

        let on_press = resolve_overlay_on_press(
            ActiveShellOverlay::None,
            Some((search, closed_at)),
            closed_at + Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS + 1),
            grace,
        );
        assert_eq!(on_press, ActiveShellOverlay::None);
        assert_eq!(
            decide_system_button_action(on_press, ActiveShellOverlay::None, SystemButtonKind::Search),
            SystemButtonAction::OpenImmediate(SystemButtonKind::Search)
        );
    }

    #[test]
    fn still_open_overlay_reclick_dismisses() {
        let start = ActiveShellOverlay::Start { hmonitor_raw: 1 };
        let search = ActiveShellOverlay::Search { hmonitor_raw: 1 };
        let task_view = ActiveShellOverlay::TaskView;

        assert_eq!(
            decide_system_button_action(search, search, SystemButtonKind::Search),
            SystemButtonAction::Dismiss(DismissMethod::Escape)
        );
        assert_eq!(
            decide_system_button_action(task_view, task_view, SystemButtonKind::TaskView),
            SystemButtonAction::Dismiss(DismissMethod::Escape)
        );
        assert_eq!(
            decide_system_button_action(start, start, SystemButtonKind::Start),
            SystemButtonAction::Dismiss(DismissMethod::WinKey)
        );
    }

    #[test]
    fn start_to_task_view_and_search_switches_with_deferred_open() {
        let start = ActiveShellOverlay::Start { hmonitor_raw: 1 };

        // Still open when WM_LBUTTONUP fires.
        assert_eq!(
            decide_system_button_action(start, start, SystemButtonKind::TaskView),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::TaskView,
            }
        );
        assert_eq!(
            decide_system_button_action(start, start, SystemButtonKind::Search),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::Search,
            }
        );

        // Already light-dismissed within grace window.
        assert_eq!(
            decide_system_button_action(start, ActiveShellOverlay::None, SystemButtonKind::TaskView),
            SystemButtonAction::Switch {
                dismiss_current: None,
                open_target: SystemButtonKind::TaskView,
            }
        );
        assert_eq!(
            decide_system_button_action(start, ActiveShellOverlay::None, SystemButtonKind::Search),
            SystemButtonAction::Switch {
                dismiss_current: None,
                open_target: SystemButtonKind::Search,
            }
        );
    }

    #[test]
    fn search_to_task_view_and_start_switches_with_deferred_open() {
        let search = ActiveShellOverlay::Search { hmonitor_raw: 2 };

        assert_eq!(
            decide_system_button_action(search, search, SystemButtonKind::TaskView),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::TaskView,
            }
        );
        assert_eq!(
            decide_system_button_action(search, search, SystemButtonKind::Start),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::Start,
            }
        );

        assert_eq!(
            decide_system_button_action(search, ActiveShellOverlay::None, SystemButtonKind::TaskView),
            SystemButtonAction::Switch {
                dismiss_current: None,
                open_target: SystemButtonKind::TaskView,
            }
        );
        assert_eq!(
            decide_system_button_action(search, ActiveShellOverlay::None, SystemButtonKind::Start),
            SystemButtonAction::Switch {
                dismiss_current: None,
                open_target: SystemButtonKind::Start,
            }
        );
    }

    #[test]
    fn task_view_to_start_and_search_dismisses_and_defers_open() {
        let tv = ActiveShellOverlay::TaskView;

        assert_eq!(
            decide_system_button_action(tv, tv, SystemButtonKind::Start),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::Start,
            }
        );
        assert_eq!(
            decide_system_button_action(tv, tv, SystemButtonKind::Search),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::Search,
            }
        );
    }

    #[test]
    fn no_active_overlay_opens_target_immediately() {
        for target in [
            SystemButtonKind::Start,
            SystemButtonKind::Search,
            SystemButtonKind::TaskView,
        ] {
            assert_eq!(
                decide_system_button_action(
                    ActiveShellOverlay::None,
                    ActiveShellOverlay::None,
                    target
                ),
                SystemButtonAction::OpenImmediate(target)
            );
        }
    }

    #[test]
    fn pending_overlay_target_ttl_and_kind_matching() {
        let created = Instant::now();
        let ttl = Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS);
        let pending = PendingOverlayTarget {
            kind: ShellOverlayKind::Start,
            target_hmonitor_raw: 2,
            created_at: created,
            seen_open: false,
            repositioned_once: false,
        };

        assert!(pending.is_active_for(ShellOverlayKind::Start, created, ttl));
        assert!(pending.is_active_for(
            ShellOverlayKind::Start,
            created + Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS),
            ttl
        ));
        assert!(!pending.is_active_for(ShellOverlayKind::Search, created, ttl));
        assert!(!pending.is_active_for(
            ShellOverlayKind::Start,
            created + Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS + 1),
            ttl
        ));
    }

    #[test]
    fn quick_settings_and_notification_center_matrix_and_light_dismiss() {
        let qs = ActiveShellOverlay::QuickSettings { hmonitor_raw: 1 };
        let nc = ActiveShellOverlay::NotificationCenter { hmonitor_raw: 1 };
        let start = ActiveShellOverlay::Start { hmonitor_raw: 1 };
        let closed_at = Instant::now();
        let grace = Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS);

        // Light-dismiss within grace returns NoOp so re-clicking closes rather than reopens.
        let on_press_qs = resolve_overlay_on_press(
            ActiveShellOverlay::None,
            Some((qs, closed_at)),
            closed_at + Duration::from_millis(100),
            grace,
        );
        assert_eq!(
            decide_overlay_trigger_action(
                on_press_qs,
                ActiveShellOverlay::None,
                OverlayTriggerKind::QuickSettings
            ),
            OverlayTriggerAction::NoOp
        );

        let on_press_nc = resolve_overlay_on_press(
            ActiveShellOverlay::None,
            Some((nc, closed_at)),
            closed_at + Duration::from_millis(100),
            grace,
        );
        assert_eq!(
            decide_overlay_trigger_action(
                on_press_nc,
                ActiveShellOverlay::None,
                OverlayTriggerKind::NotificationCenter
            ),
            OverlayTriggerAction::NoOp
        );

        // Still-open re-click dismisses with Escape.
        assert_eq!(
            decide_overlay_trigger_action(qs, qs, OverlayTriggerKind::QuickSettings),
            OverlayTriggerAction::Dismiss(DismissMethod::Escape)
        );
        assert_eq!(
            decide_overlay_trigger_action(nc, nc, OverlayTriggerKind::NotificationCenter),
            OverlayTriggerAction::Dismiss(DismissMethod::Escape)
        );

        // Cross-switching between QuickSettings, NotificationCenter, and Start.
        assert_eq!(
            decide_overlay_trigger_action(qs, qs, OverlayTriggerKind::NotificationCenter),
            OverlayTriggerAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: OverlayTriggerKind::NotificationCenter,
            }
        );
        assert_eq!(
            decide_overlay_trigger_action(nc, nc, OverlayTriggerKind::QuickSettings),
            OverlayTriggerAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: OverlayTriggerKind::QuickSettings,
            }
        );
        assert_eq!(
            decide_overlay_trigger_action(start, ActiveShellOverlay::None, OverlayTriggerKind::QuickSettings),
            OverlayTriggerAction::Switch {
                dismiss_current: None,
                open_target: OverlayTriggerKind::QuickSettings,
            }
        );
        assert_eq!(
            decide_overlay_trigger_action(
                ActiveShellOverlay::None,
                ActiveShellOverlay::None,
                OverlayTriggerKind::NotificationCenter
            ),
            OverlayTriggerAction::OpenImmediate(OverlayTriggerKind::NotificationCenter)
        );
    }

    #[test]
    fn keyboard_layout_stays_rus_and_frozen_during_tray_session_then_resumes() {
        let rus = KeyboardLayoutState {
            hkl_raw: 0x0419_0419,
            short_code: "РУС".to_string(),
            full_name: "Русский".to_string(),
        };
        let eng = KeyboardLayoutState {
            hkl_raw: 0x0409_0409,
            short_code: "ENG".to_string(),
            full_name: "Английский".to_string(),
        };

        let mut displayed = rus.clone();

        // Donor probe active (e.g. waking Shell_TrayWnd / 0x3027E): stays РУС, no ENG flicker.
        assert!(should_freeze_keyboard_layout_updates(true, false, false));
        assert!(!apply_keyboard_layout_if_unfrozen(
            &mut displayed,
            eng.clone(),
            true,
            false,
            false
        ));
        assert_eq!(displayed.short_code, "РУС");

        // Overflow / pinned context menu active (QHSafeTray.exe / OneDrive / #32768 popup): stays РУС.
        assert!(should_freeze_keyboard_layout_updates(false, true, false));
        assert!(!apply_keyboard_layout_if_unfrozen(
            &mut displayed,
            eng.clone(),
            false,
            true,
            false
        ));
        assert_eq!(displayed.short_code, "РУС");

        // PinnedContextMenuSession active: stays РУС.
        assert!(should_freeze_keyboard_layout_updates(false, false, true));
        assert!(!apply_keyboard_layout_if_unfrozen(
            &mut displayed,
            eng.clone(),
            false,
            false,
            true
        ));
        assert_eq!(displayed.short_code, "РУС");

        // Combined active tray flags: stays РУС.
        assert!(should_freeze_keyboard_layout_updates(true, true, true));
        assert!(!apply_keyboard_layout_if_unfrozen(
            &mut displayed,
            eng.clone(),
            true,
            true,
            true
        ));
        assert_eq!(displayed.short_code, "РУС");

        // Session ended and focus returned to a normal app: layout tracking resumes normally.
        assert!(!should_freeze_keyboard_layout_updates(false, false, false));
        assert!(apply_keyboard_layout_if_unfrozen(
            &mut displayed,
            eng.clone(),
            false,
            false,
            false
        ));
        assert_eq!(displayed, eng);

        // Switching back to a РУС app updates normally again.
        assert!(apply_keyboard_layout_if_unfrozen(
            &mut displayed,
            rus.clone(),
            false,
            false,
            false
        ));
        assert_eq!(displayed, rus);
    }

    #[test]
    fn tray_menu_zorder_policy_never_lowers_left_or_center_and_self_heal_rules() {
        let normal = compute_segment_zorder_policy(false);
        assert!(normal.left_topmost);
        assert!(normal.center_topmost);
        assert!(normal.right_topmost);

        let yielding = compute_segment_zorder_policy(true);
        assert!(yielding.left_topmost);
        assert!(yielding.center_topmost);
        assert!(!yielding.right_topmost);

        // Self-healing runs only for Visible/Showing segments that are NOT yielding Z-order
        // and when neither AuraBarPopupMenuWindow nor a Win32 #32768 menu is open.
        assert!(should_self_heal_segment_topmost(
            ShynessState::Visible,
            false,
            false,
            false
        ));
        assert!(should_self_heal_segment_topmost(
            ShynessState::Showing,
            false,
            false,
            false
        ));
        assert!(!should_self_heal_segment_topmost(
            ShynessState::Hidden,
            false,
            false,
            false
        ));
        assert!(!should_self_heal_segment_topmost(
            ShynessState::Peeking,
            false,
            false,
            false
        ));
        assert!(!should_self_heal_segment_topmost(
            ShynessState::Hiding,
            false,
            false,
            false
        ));
        assert!(!should_self_heal_segment_topmost(
            ShynessState::Visible,
            true,
            false,
            false
        ));
        assert!(!should_self_heal_segment_topmost(
            ShynessState::Visible,
            false,
            true,
            false
        ));
        assert!(!should_self_heal_segment_topmost(
            ShynessState::Visible,
            false,
            false,
            true
        ));

        // Atomic pinned RMB exit sequence order.
        assert_eq!(
            PINNED_RMB_EXIT_SEQUENCE,
            [
                PinnedRmbExitStep::ClearRightClickThrough,
                PinnedRmbExitStep::RestoreMonitorSegmentsTopmost,
                PinnedRmbExitStep::ReleaseShynessLockAndReevaluate,
            ]
        );
    }

    #[test]
    fn input_switcher_overlay_has_no_trigger_button() {
        let sw = ActiveShellOverlay::InputSwitcher { hmonitor_raw: 1 };
        assert_eq!(overlay_to_trigger(sw), None);
        assert_eq!(overlay_to_system_button(sw), None);
        assert_eq!(sw.kind(), Some(ShellOverlayKind::InputSwitcher));
        assert!(sw.applies_to_monitor(1));
        assert!(!sw.applies_to_monitor(2));
    }

    #[test]
    fn input_switcher_never_lifts_via_set_window_pos_and_yields_right_segment_on_overlap() {
        let bar_top_px = 1026;
        let sw = ActiveShellOverlay::InputSwitcher { hmonitor_raw: 1 };
        let start = ActiveShellOverlay::Start { hmonitor_raw: 1 };
        let search = ActiveShellOverlay::Search { hmonitor_raw: 1 };

        // Start and Search both use unified SetWindowPos vertical alignment.
        assert_eq!(
            decide_overlay_overlap_action(start, Some(RectPx::new(640, 320, 1280, 1060)), bar_top_px),
            OverlayOverlapAction::LiftWindowViaSetWindowPos
        );
        assert_eq!(
            decide_overlay_overlap_action(search, Some(RectPx::new(640, 340, 1280, 1072)), bar_top_px),
            OverlayOverlapAction::LiftWindowViaSetWindowPos
        );

        // InputSwitcher overlapping AuraBar (rect.bottom > bar_top_px):
        // NEVER returns LiftWindowViaSetWindowPos; activates right_yielding only.
        let overlapping = RectPx::new(1600, 820, 1900, 1072);
        let action_overlap = decide_overlay_overlap_action(sw, Some(overlapping), bar_top_px);
        assert_eq!(action_overlap, OverlayOverlapAction::YieldRightSegmentOnly);
        assert_ne!(action_overlap, OverlayOverlapAction::LiftWindowViaSetWindowPos);

        // Right-segment yielding keeps Left & Center topmost and protects Right from self-healing.
        let right_yielding = action_overlap == OverlayOverlapAction::YieldRightSegmentOnly;
        let policy = compute_segment_zorder_policy(right_yielding);
        assert!(policy.left_topmost);
        assert!(policy.center_topmost);
        assert!(!policy.right_topmost);
        assert!(!should_self_heal_segment_topmost(
            ShynessState::Visible,
            !policy.right_topmost,
            false,
            false
        ));

        // InputSwitcher positioned cleanly above AuraBar (rect.bottom <= bar_top_px):
        // no SetWindowPos lift and no right-segment yielding.
        for clear_rect in [
            RectPx::new(1600, 760, 1900, 1026),
            RectPx::new(1600, 700, 1900, 1014),
            RectPx::new(0, 0, 0, 0),
        ] {
            assert_eq!(
                decide_overlay_overlap_action(sw, Some(clear_rect), bar_top_px),
                OverlayOverlapAction::None
            );
        }
        assert_eq!(
            decide_overlay_overlap_action(sw, None, bar_top_px),
            OverlayOverlapAction::None
        );
    }

    #[test]
    fn flyout_followup_verify_arms_once_for_active_start_or_search() {
        assert!(should_arm_flyout_followup_verify(true, true, true, false, false));
        assert!(should_arm_flyout_followup_verify(true, true, false, true, false));
        assert!(should_arm_flyout_followup_verify(true, true, false, false, true));
        assert!(!should_arm_flyout_followup_verify(true, true, false, false, false));
        assert!(!should_arm_flyout_followup_verify(true, false, true, true, true));
        assert!(!should_arm_flyout_followup_verify(false, true, true, true, true));
    }

    #[test]
    fn language_button_toggle_and_light_dismiss_suppresses_reopen_within_grace() {
        let t0 = Instant::now();
        let grace = Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS);

        // Fresh click with no open or recently closed menu opens the Fluent language menu.
        assert!(!should_suppress_language_menu_open(false, None, 10, t0, grace));

        // Clicking the button while the menu was open at mouse-down toggles it closed (no reopen).
        assert!(should_suppress_language_menu_open(true, None, 10, t0, grace));

        // Clicking again within the 250ms light-dismiss grace on the same monitor suppresses reopen.
        let closed_same = Some((10, t0));
        assert!(should_suppress_language_menu_open(
            false,
            closed_same,
            10,
            t0 + Duration::from_millis(120),
            grace
        ));
        assert!(should_suppress_language_menu_open(
            false,
            closed_same,
            10,
            t0 + grace,
            grace
        ));

        // Clicking on a different monitor opens immediately without being blocked.
        assert!(!should_suppress_language_menu_open(
            false,
            closed_same,
            20,
            t0 + Duration::from_millis(50),
            grace
        ));

        // Clicking after the grace window expires opens the language menu normally.
        assert!(!should_suppress_language_menu_open(
            false,
            closed_same,
            10,
            t0 + grace + Duration::from_millis(1),
            grace
        ));
    }

    #[test]
    fn active_overlay_affected_by_events_bypasses_coalescing_only_for_active_or_pending_overlays() {
        let unrelated_loc = [RawWinEvent {
            event: EVENT_OBJECT_LOCATIONCHANGE,
            hwnd_raw: 0x1111,
        }];
        let overlay_loc = [RawWinEvent {
            event: EVENT_OBJECT_LOCATIONCHANGE,
            hwnd_raw: 0x2222,
        }];

        // No active or pending overlay: even foreground change can follow normal coalescing.
        assert!(!is_active_overlay_affected_by_events(
            ActiveShellOverlay::None,
            0,
            0,
            false,
            &unrelated_loc,
            false,
        ));
        assert!(!is_active_overlay_affected_by_events(
            ActiveShellOverlay::None,
            0,
            0,
            false,
            &unrelated_loc,
            true,
        ));

        // Active overlays bypass coalescing on foreground change or matching HWND events,
        // while unrelated background window location noise can still coalesce.
        for overlay in [
            ActiveShellOverlay::Start { hmonitor_raw: 1 },
            ActiveShellOverlay::Search { hmonitor_raw: 1 },
            ActiveShellOverlay::TaskView,
            ActiveShellOverlay::QuickSettings { hmonitor_raw: 1 },
            ActiveShellOverlay::NotificationCenter { hmonitor_raw: 1 },
            ActiveShellOverlay::InputSwitcher { hmonitor_raw: 1 },
        ] {
            assert!(is_active_overlay_affected_by_events(
                overlay,
                0x2222,
                0,
                false,
                &unrelated_loc,
                true,
            ));
            assert!(is_active_overlay_affected_by_events(
                overlay,
                0x2222,
                0,
                false,
                &overlay_loc,
                false,
            ));
            assert!(!is_active_overlay_affected_by_events(
                overlay,
                0x2222,
                0,
                false,
                &unrelated_loc,
                false,
            ));
        }

        // Pending overlay target (e.g. just clicked Start/Search/QuickSettings) wakes immediately
        // on show/location events so first-frame repositioning is never delayed.
        assert!(is_active_overlay_affected_by_events(
            ActiveShellOverlay::None,
            0,
            0,
            true,
            &unrelated_loc,
            false,
        ));
    }

    #[test]
    fn fullscreen_active_suppresses_monitor_topmost_and_self_heal() {
        assert!(!should_allow_monitor_topmost(true));
        assert!(should_allow_monitor_topmost(false));

        assert!(!should_allow_monitor_self_heal_topmost(
            ShynessState::Visible,
            false,
            false,
            false,
            true,
        ));
        assert!(!should_allow_monitor_self_heal_topmost(
            ShynessState::Showing,
            false,
            false,
            false,
            true,
        ));
        assert!(should_allow_monitor_self_heal_topmost(
            ShynessState::Visible,
            false,
            false,
            false,
            false,
        ));
    }

    #[test]
    fn config_affects_target_work_area_filters_non_geometry_changes() {
        let base = AuraConfig::default();
        let mut cosmetic = base.clone();
        cosmetic.appearance.dark.opacity = 0.5;
        cosmetic.appearance.light.opacity = 0.6;
        cosmetic.appearance.corner_radius_dip = 16.0;
        cosmetic.taskbar.edge_margin_dip = 24.0;
        assert!(!config_affects_target_work_area(&base, &cosmetic));

        let mut shy = base.clone();
        shy.shyness.enabled = !base.shyness.enabled;
        assert!(config_affects_target_work_area(&base, &shy));

        let mut preset = base.clone();
        preset.taskbar.size_preset = crate::config::SizePreset::L;
        assert!(config_affects_target_work_area(&base, &preset));

        let mut margin = base.clone();
        margin.taskbar.bottom_margin_dip = 28.0;
        assert!(config_affects_target_work_area(&base, &margin));
    }

    #[test]
    fn monitor_sampler_lifecycle_and_pause_policy() {
        let mut cfg = AuraConfig::default();
        assert!(!should_run_monitor_sampler(&cfg));

        cfg.taskbar.enable_left_segment = true;
        assert!(should_run_monitor_sampler(&cfg));

        cfg.monitor.show_cpu_load = false;
        cfg.monitor.show_cpu_temp = false;
        cfg.monitor.show_gpu_load = false;
        cfg.monitor.show_gpu_temp = false;
        cfg.monitor.show_vram = false;
        cfg.monitor.show_ram = false;
        cfg.monitor.show_network_speed = false;
        assert!(!should_run_monitor_sampler(&cfg));

        assert!(should_pause_monitor_sampler(false));
        assert!(!should_pause_monitor_sampler(true));
    }

    #[test]
    fn monitor_tray_snapshot_preserves_overflow_open_across_clock_updates_and_isolates_monitors() {
        let base_t1 = TrayVisualSnapshot {
            clock_time: "12:00:01".to_string(),
            clock_date: "31.12.2026".to_string(),
            overflow_open: false,
            active_quick_settings: true,
            active_notifications: false,
            ..TrayVisualSnapshot::default()
        };
        let qs_mon1 = ActiveShellOverlay::QuickSettings { hmonitor_raw: 1 };

        // Monitor 1 has overflow open; monitor 2 must stay inactive (no bleed).
        let m1 = build_monitor_tray_snapshot(&base_t1, qs_mon1, None, Some(1), 1);
        let m2 = build_monitor_tray_snapshot(&base_t1, qs_mon1, None, Some(1), 2);
        assert!(m1.overflow_open);
        assert!(m1.active_quick_settings);
        assert!(!m2.overflow_open);
        assert!(!m2.active_quick_settings);

        // Next clock tick builds a fresh base snapshot with overflow_open = false,
        // yet monitor 1 keeps overflow_open = true while the popup remains open.
        let base_t2 = TrayVisualSnapshot {
            clock_time: "12:00:02".to_string(),
            overflow_open: false,
            active_quick_settings: false,
            ..base_t1
        };
        let m1_after_tick = build_monitor_tray_snapshot(
            &base_t2,
            ActiveShellOverlay::None,
            None,
            Some(1),
            1,
        );
        assert!(m1_after_tick.overflow_open);
        assert_eq!(m1_after_tick.clock_time, "12:00:02");
        assert!(!m1_after_tick.active_quick_settings);

        // Once the popup closes, monitor 1 immediately clears overflow_open.
        let m1_closed =
            build_monitor_tray_snapshot(&base_t2, ActiveShellOverlay::None, None, None, 1);
        assert!(!m1_closed.overflow_open);
    }
}
