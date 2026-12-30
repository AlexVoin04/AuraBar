use std::mem::size_of;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use tracing::{debug, info, warn};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUERY_USER_NOTIFICATION_STATE, QUNS_ACCEPTS_NOTIFICATIONS,
    QUNS_APP, QUNS_BUSY, QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE, QUNS_QUIET_TIME,
    QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, FindWindowExW, GetAncestor, GetDesktopWindow,
    GetForegroundWindow, GetLayeredWindowAttributes, GetShellWindow, GetWindowLongPtrW,
    GetWindowRect, IsIconic, IsWindowVisible, IsZoomed, SetWindowPos, GA_ROOTOWNER, GWL_EXSTYLE,
    GWL_STYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, SET_WINDOW_POS_FLAGS, SWP_NOACTIVATE,
    SWP_NOSIZE, SWP_NOZORDER, WS_CAPTION, WS_CHILD, WS_EX_APPWINDOW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP, WS_THICKFRAME,
};

use crate::win32::monitor::RectPx;
use crate::win32::window_util::{
    dwm_extended_frame_bounds, extended_frame_bounds, is_window_cloaked, process_image_path,
    window_class_name, window_process_id, window_title,
};

const EDGE_TOL_PX: i32 = 4;

/// Minimum width and height in pixels for a foreground `StartMenuExperienceHost` /
/// `SearchHost` / `SearchApp` window to be treated as an open Start or Search overlay.
pub const SHELL_OVERLAY_MIN_SIZE_PX: i32 = 100;

/// Vertical breathing gap (px) placed between a relocated shell overlay and the top of AuraBar.
pub const OVERLAY_ABOVE_BAR_GAP_PX: i32 = 8;

/// Tolerance (px) within which `Start`/`Search` `CoreWindow` is considered already aligned
/// to `bar_top_px` so redundant `SetWindowPos` / XAML repaints are avoided.
pub const SHELL_FLYOUT_ALIGN_TOLERANCE_PX: i32 = 1;

/// Mandatory `SetWindowPos` flags for all `Start` and `Search` positioning operations:
/// ALWAYS includes `SWP_NOSIZE` so UWP `CoreWindow` dimensions are never mutated.
pub const fn shell_flyout_swp_flags() -> SET_WINDOW_POS_FLAGS {
    SET_WINDOW_POS_FLAGS(SWP_NOSIZE.0 | SWP_NOZORDER.0 | SWP_NOACTIVATE.0)
}

/// Process-wide guard indicating AuraBar is internally waking `TopLevelWindowForOverflowXamlIsland`
/// (`0x3027E`) to collect icons or dispatch RMB Phases 1–3. While active, `occlusion.rs` and
/// `EVENT_SYSTEM_FOREGROUND` must NOT flip `ActiveShellOverlay` to `TrayOverflow` and back.
static OVERFLOW_DONOR_PROBE_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn set_overflow_donor_probe_active(active: bool) {
    OVERFLOW_DONOR_PROBE_ACTIVE.store(active, Ordering::SeqCst);
}

pub fn is_overflow_donor_probe_active() -> bool {
    OVERFLOW_DONOR_PROBE_ACTIVE.load(Ordering::SeqCst)
        || crate::win32::failsafe::is_overflow_donor_active()
}

const IGNORED_OCCLUSION_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "tooltips_class32",
    "SysShadow",
    "MSCTFIME UI",
    "IME",
    "Windows.UI.Core.CoreWindow",
    "Windows.UI.Input.InputSite.WindowClass",
    "DummyDWMListenerWindow",
    "EdgeUiInputTopWndClass",
    "EdgeUiInputWndClass",
    "Shell_Dim",
    "DV2ControlHost",
    "ImmersiveLauncher",
    "SearchHost",
    "Shell_InputSwitchTopLevelWindow",
    "InputSwitchWindow",
    "Shell_InputSwitchDismissOverlayWindow",
    "MultitaskingViewFrame",
    "XamlExplorerHostIslandWindow",
    "TaskListThumbnailWnd",
    "ForegroundStaging",
    "ApplicationManager_DesktopShellWindow",
    "Xaml_WindowedPopupClass",
    "AuraBarSegmentWindow",
    "AuraBarCoordinatorWindow",
    "AuraBarEdgeTriggerWindow",
    "AuraBarPopupMenuWindow",
    "AuraBarOverflowPopupWindow",
    "AuraBarMonitorFlyout",
    "AuraBarTooltipWindow",
    "ControlCenterWindow",
    "TopLevelWindowForOverflowXamlIsland",
    "NotifyIconOverflowWindow",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorOcclusionTarget {
    pub hmonitor_raw: isize,
    pub bounds: RectPx,
    pub work_area: RectPx,
    pub taskbar_zone: RectPx,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OccludingWindowInfo {
    pub hwnd_raw: isize,
    pub class_name: String,
    pub title: String,
    pub rect: RectPx,
    pub is_zoomed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellOverlayKind {
    Start,
    Search,
    QuickSettings,
    NotificationCenter,
    InputSwitcher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveShellOverlay {
    #[default]
    None,
    Start { hmonitor_raw: isize },
    Search { hmonitor_raw: isize },
    QuickSettings { hmonitor_raw: isize },
    NotificationCenter { hmonitor_raw: isize },
    InputSwitcher { hmonitor_raw: isize },
    TaskView,
}

impl ActiveShellOverlay {
    pub fn is_active(self) -> bool {
        !matches!(self, Self::None)
    }

    pub fn kind(self) -> Option<ShellOverlayKind> {
        match self {
            Self::Start { .. } => Some(ShellOverlayKind::Start),
            Self::Search { .. } => Some(ShellOverlayKind::Search),
            Self::QuickSettings { .. } => Some(ShellOverlayKind::QuickSettings),
            Self::NotificationCenter { .. } => Some(ShellOverlayKind::NotificationCenter),
            Self::InputSwitcher { .. } => Some(ShellOverlayKind::InputSwitcher),
            Self::None | Self::TaskView => None,
        }
    }

    pub fn hmonitor_raw(self) -> Option<isize> {
        match self {
            Self::Start { hmonitor_raw }
            | Self::Search { hmonitor_raw }
            | Self::QuickSettings { hmonitor_raw }
            | Self::NotificationCenter { hmonitor_raw }
            | Self::InputSwitcher { hmonitor_raw } => Some(hmonitor_raw),
            Self::None | Self::TaskView => None,
        }
    }

    /// `TaskView` applies to all monitors; per-monitor overlays apply to their own monitor
    /// (or all monitors as a fallback if `hmonitor_raw == 0`).
    pub fn applies_to_monitor(self, target_hmonitor_raw: isize) -> bool {
        match self {
            Self::None => false,
            Self::TaskView => true,
            Self::Start { hmonitor_raw }
            | Self::Search { hmonitor_raw }
            | Self::QuickSettings { hmonitor_raw }
            | Self::NotificationCenter { hmonitor_raw }
            | Self::InputSwitcher { hmonitor_raw } => {
                hmonitor_raw == 0 || hmonitor_raw == target_hmonitor_raw
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayHorizontalAlign {
    Center,
    RightEdge,
    AnchorX(i32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOverlayWindowInfo {
    pub overlay: ActiveShellOverlay,
    pub hwnd_raw: isize,
    pub process_name: String,
    pub class_name: String,
    pub title: String,
    pub rect: RectPx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UserNotificationState {
    #[default]
    Unknown,
    NotPresent,
    Busy,
    RunningD3dFullScreen,
    PresentationMode,
    AcceptsNotifications,
    QuietTime,
    App,
}

impl From<QUERY_USER_NOTIFICATION_STATE> for UserNotificationState {
    fn from(value: QUERY_USER_NOTIFICATION_STATE) -> Self {
        if value == QUNS_NOT_PRESENT {
            Self::NotPresent
        } else if value == QUNS_BUSY {
            Self::Busy
        } else if value == QUNS_RUNNING_D3D_FULL_SCREEN {
            Self::RunningD3dFullScreen
        } else if value == QUNS_PRESENTATION_MODE {
            Self::PresentationMode
        } else if value == QUNS_ACCEPTS_NOTIFICATIONS {
            Self::AcceptsNotifications
        } else if value == QUNS_QUIET_TIME {
            Self::QuietTime
        } else if value == QUNS_APP {
            Self::App
        } else {
            Self::Unknown
        }
    }
}

/// Event-driven snapshot describing an active fullscreen game/application covering a monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullscreenMonitorInfo {
    pub hmonitor_raw: isize,
    pub hwnd_raw: isize,
    pub class_name: String,
    pub process_name: String,
    pub quns_state: UserNotificationState,
    pub style: u32,
    pub is_zoomed: bool,
    pub rect: RectPx,
}

/// Pure input describing the current foreground window for fullscreen classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullscreenWindowCandidate<'a> {
    pub is_visible: bool,
    pub is_cloaked: bool,
    pub is_iconic: bool,
    pub is_our_process: bool,
    pub class_name: &'a str,
    pub exe_path: Option<&'a str>,
    pub rect: RectPx,
    pub monitor_bounds: RectPx,
    pub style: u32,
    pub is_zoomed: bool,
    pub quns_state: UserNotificationState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcclusionEvaluation {
    pub active_overlay: ActiveShellOverlay,
    pub overlay_info: Option<ShellOverlayWindowInfo>,
    pub per_monitor: Vec<Option<OccludingWindowInfo>>,
    pub fullscreen_monitors: Vec<Option<FullscreenMonitorInfo>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub hwnd_raw: isize,
    pub class_name: String,
    pub title: String,
    pub exe_path: Option<String>,
    pub rect: RectPx,
    pub is_zoomed: bool,
    pub monitor_raw: isize,
    pub is_tool_or_noactivate: bool,
    pub is_foreground: bool,
}

fn exe_file_name(exe_path: Option<&str>) -> Option<&str> {
    exe_path
        .and_then(|p| Path::new(p).file_name())
        .and_then(|n| n.to_str())
}

/// Returns `true` for window classes that Windows 11 uses to host Task View (`Win+Tab`).
pub fn is_task_view_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "MultitaskingViewFrame" | "XamlExplorerHostIslandWindow" | "Windows.UI.Core.CoreWindow"
    )
}

/// Returns `true` when `exe_path` points to `explorer.exe` (case-insensitive).
pub fn is_explorer_exe(exe_path: Option<&str>) -> bool {
    exe_file_name(exe_path).is_some_and(|name| name.eq_ignore_ascii_case("explorer.exe"))
}

/// Returns `true` when `exe_path` points to `StartMenuExperienceHost.exe` (case-insensitive).
pub fn is_start_overlay_exe(exe_path: Option<&str>) -> bool {
    exe_file_name(exe_path)
        .is_some_and(|name| name.eq_ignore_ascii_case("StartMenuExperienceHost.exe"))
}

/// Returns `true` when `exe_path` points to `SearchHost.exe` or `SearchApp.exe` (case-insensitive).
pub fn is_search_overlay_exe(exe_path: Option<&str>) -> bool {
    exe_file_name(exe_path).is_some_and(|name| {
        name.eq_ignore_ascii_case("SearchHost.exe") || name.eq_ignore_ascii_case("SearchApp.exe")
    })
}

/// Returns `true` when `exe_path` points to `ShellExperienceHost.exe` (case-insensitive).
pub fn is_shell_experience_host_exe(exe_path: Option<&str>) -> bool {
    exe_file_name(exe_path)
        .is_some_and(|name| name.eq_ignore_ascii_case("ShellExperienceHost.exe"))
}

/// Returns `true` when `exe_path` points to `ShellHost.exe` (Windows 11 24H2/25H2 Quick Settings host).
pub fn is_shell_host_exe(exe_path: Option<&str>) -> bool {
    exe_file_name(exe_path).is_some_and(|name| name.eq_ignore_ascii_case("ShellHost.exe"))
}

/// Returns `true` for the Windows 11 24H2/25H2 Quick Settings top-level window class.
pub fn is_control_center_class(class_name: &str) -> bool {
    class_name == "ControlCenterWindow"
}

/// Returns `true` for the Windows 11 / classic hidden tray overflow flyout window classes.
pub fn is_tray_overflow_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "TopLevelWindowForOverflowXamlIsland" | "NotifyIconOverflowWindow"
    )
}

/// Returns `true` when `exe_path` points to `TextInputHost.exe` (case-insensitive).
pub fn is_text_input_host_exe(exe_path: Option<&str>) -> bool {
    exe_file_name(exe_path).is_some_and(|name| name.eq_ignore_ascii_case("TextInputHost.exe"))
}

/// Returns `true` when `exe_path` may host the Windows 10/11 `Win+Space` Input Switcher popup.
pub fn is_input_switcher_host_exe(exe_path: Option<&str>) -> bool {
    exe_path.is_none() || is_explorer_exe(exe_path) || is_text_input_host_exe(exe_path)
}

/// Returns `true` for the Windows 10/11 `Win+Space` / `Shift+Space` Input Switcher window classes.
pub fn is_input_switcher_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Shell_InputSwitchTopLevelWindow"
            | "InputSwitchWindow"
            | "Shell_InputSwitchDismissOverlayWindow"
    )
}

/// Returns `true` for the auxiliary dismiss overlay companion class used with the Input Switcher.
pub fn is_input_switcher_dismiss_class(class_name: &str) -> bool {
    class_name == "Shell_InputSwitchDismissOverlayWindow"
}

/// Pure monitor fallback selector for `ActiveShellOverlay::InputSwitcher`:
/// prefers the switcher window's own `HMONITOR`, falling back to the foreground window's
/// monitor and then the primary monitor.
pub fn resolve_input_switcher_monitor(
    switcher_hmon: isize,
    fg_hmon: isize,
    primary_hmon: isize,
) -> isize {
    if switcher_hmon != 0 {
        switcher_hmon
    } else if fg_hmon != 0 {
        fg_hmon
    } else {
        primary_hmon
    }
}

/// Returns `true` for Windows shell overlay host processes (`StartMenuExperienceHost.exe`,
/// `SearchHost.exe`, `SearchApp.exe`, `ShellExperienceHost.exe`, `ShellHost.exe`) that should
/// be excluded from normal occlusion and taskbar lists.
pub fn is_shell_overlay_host_exe(exe_path: Option<&str>) -> bool {
    is_start_overlay_exe(exe_path)
        || is_search_overlay_exe(exe_path)
        || is_shell_experience_host_exe(exe_path)
        || is_shell_host_exe(exe_path)
}

/// Returns `true` for classic or third-party Start menu top-level window classes.
pub fn is_classic_start_class(class_name: &str) -> bool {
    matches!(class_name, "DV2ControlHost" | "ImmersiveLauncher")
}

/// Classifies a window as `Start`, `Search`, `QuickSettings`, `NotificationCenter`,
/// or `InputSwitcher` using its executable path, window class, and title.
pub fn classify_shell_overlay_by_exe_class_title(
    exe_path: Option<&str>,
    class_name: &str,
    title: &str,
    pending_hint: Option<ShellOverlayKind>,
) -> Option<ShellOverlayKind> {
    if is_input_switcher_class(class_name) && is_input_switcher_host_exe(exe_path) {
        return Some(ShellOverlayKind::InputSwitcher);
    }
    if is_start_overlay_exe(exe_path) || is_classic_start_class(class_name) {
        return Some(ShellOverlayKind::Start);
    }
    if is_search_overlay_exe(exe_path) {
        return Some(ShellOverlayKind::Search);
    }
    if is_control_center_class(class_name) || is_shell_host_exe(exe_path) {
        return Some(ShellOverlayKind::QuickSettings);
    }
    if is_shell_experience_host_exe(exe_path) {
        let lower = title.trim().to_lowercase();
        if lower.contains("quick settings")
            || lower.contains("control center")
            || lower.contains("быстрые настройки")
            || lower.contains("центр управления")
        {
            return Some(ShellOverlayKind::QuickSettings);
        }
        if lower.contains("notification")
            || lower.contains("action center")
            || lower.contains("calendar")
            || lower.contains("уведомлени")
            || lower.contains("календар")
            || lower.contains("центр действий")
        {
            return Some(ShellOverlayKind::NotificationCenter);
        }
        // Fallback for localized or transient ShellExperienceHost titles when we know which
        // hotkey was just dispatched.
        if matches!(
            pending_hint,
            Some(ShellOverlayKind::QuickSettings | ShellOverlayKind::NotificationCenter)
        ) {
            return pending_hint;
        }
        return Some(ShellOverlayKind::NotificationCenter);
    }
    None
}

/// Classifies a window using its process executable path or class name.
pub fn classify_overlay_kind_by_exe_or_class(
    exe_path: Option<&str>,
    class_name: &str,
) -> Option<ShellOverlayKind> {
    classify_shell_overlay_by_exe_class_title(exe_path, class_name, "", None)
}

fn overlay_from_kind(kind: ShellOverlayKind, hmonitor_raw: isize) -> ActiveShellOverlay {
    match kind {
        ShellOverlayKind::Start => ActiveShellOverlay::Start { hmonitor_raw },
        ShellOverlayKind::Search => ActiveShellOverlay::Search { hmonitor_raw },
        ShellOverlayKind::QuickSettings => ActiveShellOverlay::QuickSettings { hmonitor_raw },
        ShellOverlayKind::NotificationCenter => {
            ActiveShellOverlay::NotificationCenter { hmonitor_raw }
        }
        ShellOverlayKind::InputSwitcher => ActiveShellOverlay::InputSwitcher { hmonitor_raw },
    }
}

/// Pure function computing target coordinates when relocating a shell overlay window
/// from `src_monitor_bounds` onto `dst_monitor_bounds` above AuraBar's top edge (`dst_bar_top_px`),
/// strictly preserving the overlay's original width and height (so `SWP_NOSIZE` is always safe).
pub fn reposition_overlay_rect_aligned_with_gap(
    overlay_rect: RectPx,
    src_monitor_bounds: RectPx,
    dst_monitor_bounds: RectPx,
    dst_bar_top_px: i32,
    align: OverlayHorizontalAlign,
    bottom_gap_px: i32,
) -> RectPx {
    let dst_w = dst_monitor_bounds.width().max(1);
    let dst_h = dst_monitor_bounds.height().max(1);
    let orig_w = overlay_rect.width().max(1);
    let orig_h = overlay_rect.height().max(1);

    let new_left = if orig_w <= dst_w {
        let max_left = dst_monitor_bounds.right - orig_w;
        match align {
            OverlayHorizontalAlign::Center => dst_monitor_bounds.left + (dst_w - orig_w) / 2,
            OverlayHorizontalAlign::RightEdge => dst_monitor_bounds.right - orig_w - 12,
            OverlayHorizontalAlign::AnchorX(cx) => cx - orig_w / 2,
        }
        .clamp(dst_monitor_bounds.left, max_left.max(dst_monitor_bounds.left))
    } else {
        dst_monitor_bounds.left
    };

    let (desired_bottom, bar_strip_h) =
        if dst_bar_top_px > dst_monitor_bounds.top && dst_bar_top_px <= dst_monitor_bounds.bottom {
            (
                dst_bar_top_px.saturating_sub(bottom_gap_px),
                (dst_monitor_bounds.bottom - dst_bar_top_px).max(0),
            )
        } else {
            let src_bottom_gap = (src_monitor_bounds.bottom - overlay_rect.bottom).clamp(0, dst_h);
            (dst_monitor_bounds.bottom - src_bottom_gap, 0)
        };
    let min_top = dst_monitor_bounds.top.saturating_sub(bar_strip_h);
    let max_top = (dst_monitor_bounds.bottom - orig_h).max(min_top);
    let new_top = (desired_bottom - orig_h).clamp(min_top, max_top);

    RectPx::new(new_left, new_top, new_left + orig_w, new_top + orig_h)
}

/// Pure function computing target coordinates when relocating a shell overlay window
/// from `src_monitor_bounds` onto `dst_monitor_bounds` above AuraBar's top edge (`dst_bar_top_px`).
pub fn reposition_overlay_rect_aligned(
    overlay_rect: RectPx,
    src_monitor_bounds: RectPx,
    dst_monitor_bounds: RectPx,
    dst_bar_top_px: i32,
    align: OverlayHorizontalAlign,
) -> RectPx {
    reposition_overlay_rect_aligned_with_gap(
        overlay_rect,
        src_monitor_bounds,
        dst_monitor_bounds,
        dst_bar_top_px,
        align,
        OVERLAY_ABOVE_BAR_GAP_PX,
    )
}

/// Pure function computing target coordinates when relocating a Start or Search overlay window
/// from `src_monitor_bounds` onto `dst_monitor_bounds` flush to AuraBar's top edge
/// (`dst_bar_top_px`, without duplicating the XAML 12-DIP internal margin).
///
/// Strictly preserves original overlay width and height (`SWP_NOSIZE`), centers horizontally on
/// `dst_monitor_bounds`, and handles negative monitor coordinates and mixed resolutions.
pub fn reposition_overlay_rect(
    overlay_rect: RectPx,
    src_monitor_bounds: RectPx,
    dst_monitor_bounds: RectPx,
    dst_bar_top_px: i32,
) -> RectPx {
    reposition_overlay_rect_aligned_with_gap(
        overlay_rect,
        src_monitor_bounds,
        dst_monitor_bounds,
        dst_bar_top_px,
        OverlayHorizontalAlign::Center,
        0,
    )
}

/// Pure classifier determining whether a visible, uncloaked window represents an active
/// Windows 11 Start or Search overlay.
pub fn classify_start_or_search_candidate(
    exe_path: Option<&str>,
    win_rect: RectPx,
    monitor_raw: isize,
    is_foreground_process: bool,
) -> Option<ActiveShellOverlay> {
    if !is_foreground_process {
        return None;
    }
    if win_rect.width() <= SHELL_OVERLAY_MIN_SIZE_PX
        || win_rect.height() <= SHELL_OVERLAY_MIN_SIZE_PX
    {
        return None;
    }
    if is_start_overlay_exe(exe_path) {
        Some(ActiveShellOverlay::Start {
            hmonitor_raw: monitor_raw,
        })
    } else if is_search_overlay_exe(exe_path) {
        Some(ActiveShellOverlay::Search {
            hmonitor_raw: monitor_raw,
        })
    } else {
        None
    }
}

fn is_alt_tab_title(title: &str) -> bool {
    let lower = title.trim().to_lowercase();
    matches!(lower.as_str(), "task switching" | "переключение задач")
}

/// Returns `true` when `win_rect` covers a monitor's full bounds, its work area, or at least
/// 90% of the monitor height across the full width from the top edge (Windows 11 Task View
/// leaves a bottom strip for the taskbar).
pub fn rect_covers_monitor_or_work_area(
    win_rect: RectPx,
    monitor_bounds: RectPx,
    work_area: RectPx,
) -> bool {
    if win_rect.width() <= 0 || win_rect.height() <= 0 {
        return false;
    }
    let covers = |area: RectPx| {
        area.width() > 0
            && area.height() > 0
            && win_rect.left <= area.left + EDGE_TOL_PX
            && win_rect.top <= area.top + EDGE_TOL_PX
            && win_rect.right >= area.right - EDGE_TOL_PX
            && win_rect.bottom >= area.bottom - EDGE_TOL_PX
    };
    if covers(monitor_bounds) || covers(work_area) {
        return true;
    }
    let spans_width_from_top = monitor_bounds.width() > 0
        && monitor_bounds.height() > 0
        && win_rect.left <= monitor_bounds.left + EDGE_TOL_PX
        && win_rect.right >= monitor_bounds.right - EDGE_TOL_PX
        && win_rect.top <= monitor_bounds.top + EDGE_TOL_PX;
    spans_width_from_top && win_rect.height() >= (monitor_bounds.height() * 9) / 10
}

/// Pure predicate checking whether a visible, uncloaked top-level window represents
/// Windows 11 Task View (`Win+Tab`) rather than `Alt+Tab` or a normal application window.
pub fn is_task_view_candidate(
    class_name: &str,
    title: &str,
    exe_path: Option<&str>,
    win_rect: RectPx,
    monitor_bounds: RectPx,
    monitor_work_area: RectPx,
) -> bool {
    if !is_task_view_class(class_name) || is_alt_tab_title(title) {
        return false;
    }
    let exe_ok = match class_name {
        "MultitaskingViewFrame" => exe_path.is_none() || is_explorer_exe(exe_path),
        "XamlExplorerHostIslandWindow" | "Windows.UI.Core.CoreWindow" => is_explorer_exe(exe_path),
        _ => false,
    };
    exe_ok && rect_covers_monitor_or_work_area(win_rect, monitor_bounds, monitor_work_area)
}

/// Pure predicate checking whether a single candidate window occludes a monitor's taskbar zone.
pub fn does_window_occlude_monitor(
    win_rect: RectPx,
    is_zoomed: bool,
    win_monitor_raw: isize,
    target: &MonitorOcclusionTarget,
) -> bool {
    if win_rect.width() <= 0 || win_rect.height() <= 0 {
        return false;
    }
    if is_zoomed && win_monitor_raw == target.hmonitor_raw {
        return true;
    }
    let covers_monitor = win_rect.left <= target.bounds.left
        && win_rect.top <= target.bounds.top
        && win_rect.right >= target.bounds.right
        && win_rect.bottom >= target.bounds.bottom;
    if covers_monitor {
        return true;
    }
    win_rect.intersects(&target.taskbar_zone)
}

/// Returns `true` when `class_name` or `exe_path` belongs to AuraBar, the Windows desktop
/// (`Progman`/`WorkerW`), native taskbars, or a Windows shell overlay (`Start`/`Search`/
/// `TaskView`/`QuickSettings`/`NotificationCenter`/`InputSwitcher`) that must NEVER be
/// classified as a fullscreen game/application.
pub fn is_excluded_fullscreen_window(class_name: &str, exe_path: Option<&str>) -> bool {
    let trimmed = class_name.trim();
    if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("AuraBar"))
    {
        return true;
    }
    if matches!(
        trimmed,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "TopLevelWindowForOverflowXamlIsland"
            | "NotifyIconOverflowWindow"
            | "EdgeUiInputTopWndClass"
            | "EdgeUiInputWndClass"
            | "ApplicationManager_DesktopShellWindow"
            | "ForegroundStaging"
            | "Shell_Dim"
            | "SearchHost"
            | "MultitaskingViewFrame"
            | "XamlExplorerHostIslandWindow"
            | "ControlCenterWindow"
            | "DV2ControlHost"
            | "ImmersiveLauncher"
    ) {
        return true;
    }
    if is_input_switcher_class(trimmed) || is_shell_overlay_host_exe(exe_path) {
        return true;
    }
    if trimmed == "Windows.UI.Core.CoreWindow" && is_explorer_exe(exe_path) {
        return true;
    }
    false
}

/// Returns `true` when an active shell overlay (`Start`, `Search`, `TaskView`, `InputSwitcher`)
/// on `hmonitor_raw` temporarily overrides fullscreen suppression so the user can interact with
/// the taskbar / shell overlay cleanly.
pub fn does_overlay_bypass_fullscreen(overlay: ActiveShellOverlay, hmonitor_raw: isize) -> bool {
    match overlay {
        ActiveShellOverlay::Start { .. }
        | ActiveShellOverlay::Search { .. }
        | ActiveShellOverlay::TaskView
        | ActiveShellOverlay::InputSwitcher { .. } => overlay.applies_to_monitor(hmonitor_raw),
        ActiveShellOverlay::None
        | ActiveShellOverlay::QuickSettings { .. }
        | ActiveShellOverlay::NotificationCenter { .. } => false,
    }
}

/// Pure classifier deciding whether a foreground window is an active fullscreen game/application
/// rather than a normal maximized window (Chrome / VS Code / Explorer with `IsZoomed == true` and
/// `WS_CAPTION | WS_THICKFRAME`).
pub fn is_fullscreen_window_candidate(cand: &FullscreenWindowCandidate<'_>) -> bool {
    if !cand.is_visible
        || cand.is_cloaked
        || cand.is_iconic
        || cand.is_our_process
        || is_excluded_fullscreen_window(cand.class_name, cand.exe_path)
    {
        return false;
    }

    if cand.quns_state == UserNotificationState::RunningD3dFullScreen {
        return true;
    }

    let covers_monitor = cand.monitor_bounds.width() > 0
        && cand.monitor_bounds.height() > 0
        && cand.rect.width() > 0
        && cand.rect.height() > 0
        && cand.rect.left <= cand.monitor_bounds.left
        && cand.rect.top <= cand.monitor_bounds.top
        && cand.rect.right >= cand.monitor_bounds.right
        && cand.rect.bottom >= cand.monitor_bounds.bottom;
    if !covers_monitor {
        return false;
    }

    // WS_CAPTION = WS_BORDER | WS_DLGFRAME (0x00C0_0000); checking full equality ensures a
    // borderless WS_POPUP | WS_BORDER game window is NOT mistaken for having a titlebar.
    let has_caption = (cand.style & WS_CAPTION.0) == WS_CAPTION.0;
    let has_thickframe = (cand.style & WS_THICKFRAME.0) != 0;
    let has_popup = (cand.style & WS_POPUP.0) != 0;
    let is_normal_maximized = cand.is_zoomed && has_caption && has_thickframe;

    let borderless_or_no_frame = !cand.is_zoomed && (!has_caption || !has_thickframe);
    let popup_without_caption = has_popup && !has_caption;
    let quns_busy_fullscreen =
        cand.quns_state == UserNotificationState::Busy && !is_normal_maximized;

    borderless_or_no_frame || popup_without_caption || quns_busy_fullscreen
}

/// Queries Windows Shell's `SHQueryUserNotificationState()` without polling.
pub fn query_user_notification_state() -> UserNotificationState {
    match unsafe { SHQueryUserNotificationState() } {
        Ok(state) => UserNotificationState::from(state),
        Err(_) => UserNotificationState::Unknown,
    }
}

/// Event-driven detector inspecting the current foreground window and
/// `SHQueryUserNotificationState()` (zero `EnumWindows`, zero polling).
/// Returns `Some(FullscreenMonitorInfo)` when the foreground monitor is running an active
/// fullscreen game/application.
pub fn detect_foreground_fullscreen_monitor() -> Option<FullscreenMonitorInfo> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid() {
        return None;
    }
    let shell_hwnd = unsafe { GetShellWindow() };
    let desktop_hwnd = unsafe { GetDesktopWindow() };
    if fg == shell_hwnd || fg == desktop_hwnd {
        return None;
    }
    let is_visible = unsafe { IsWindowVisible(fg).as_bool() };
    let is_iconic = unsafe { IsIconic(fg).as_bool() };
    if !is_visible || is_iconic {
        return None;
    }
    let pid = window_process_id(fg);
    let our_pid = unsafe { GetCurrentProcessId() };
    let is_our_process = pid == 0 || pid == our_pid;
    if is_our_process {
        return None;
    }
    let is_cloaked = is_window_cloaked(fg);
    if is_cloaked {
        return None;
    }

    let class_name = window_class_name(fg);
    let exe_path = process_image_path(pid);
    if is_excluded_fullscreen_window(&class_name, exe_path.as_deref()) {
        return None;
    }

    let hmon = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) };
    if hmon.is_invalid() {
        return None;
    }
    let (monitor_bounds, _) = unsafe { monitor_bounds_and_work(hmon)? };
    let quns_state = query_user_notification_state();

    let mut raw_rect = RECT::default();
    let rect = if unsafe { GetWindowRect(fg, &mut raw_rect).is_ok() } {
        RectPx::from(raw_rect)
    } else if quns_state == UserNotificationState::RunningD3dFullScreen {
        monitor_bounds
    } else {
        return None;
    };

    let style = unsafe { GetWindowLongPtrW(fg, GWL_STYLE) } as u32;
    let is_zoomed = unsafe { IsZoomed(fg).as_bool() };

    let cand = FullscreenWindowCandidate {
        is_visible,
        is_cloaked,
        is_iconic,
        is_our_process,
        class_name: &class_name,
        exe_path: exe_path.as_deref(),
        rect,
        monitor_bounds,
        style,
        is_zoomed,
        quns_state,
    };
    if !is_fullscreen_window_candidate(&cand) {
        return None;
    }

    let process_name = exe_file_name(exe_path.as_deref())
        .unwrap_or("")
        .to_string();
    Some(FullscreenMonitorInfo {
        hmonitor_raw: hmon.0 as isize,
        hwnd_raw: fg.0 as isize,
        class_name,
        process_name,
        quns_state,
        style,
        is_zoomed,
        rect,
    })
}

/// Returns `true` when `hmonitor` currently has an active fullscreen game/application in the
/// foreground (lightweight O(1) foreground + `SHQueryUserNotificationState` probe).
pub fn is_monitor_fullscreen_now(hmonitor: HMONITOR) -> bool {
    if hmonitor.is_invalid() {
        return false;
    }
    detect_foreground_fullscreen_monitor()
        .is_some_and(|fs| fs.hmonitor_raw == hmonitor.0 as isize)
}

/// Pure evaluator resolving active shell overlay (`TaskView` / `Start` / `Search`) and
/// per-monitor occlusion over a window snapshot.
pub fn resolve_monitors_occlusion(
    targets: &[MonitorOcclusionTarget],
    windows: &[WindowSnapshot],
) -> OcclusionEvaluation {
    resolve_monitors_occlusion_with_launcher(targets, windows, false, 0)
}

/// Pure evaluator extending `resolve_monitors_occlusion` with the official `IAppVisibility`
/// launcher state (`launcher_visible`) and an optional fallback monitor (`0` = all monitors).
pub fn resolve_monitors_occlusion_with_launcher(
    targets: &[MonitorOcclusionTarget],
    windows: &[WindowSnapshot],
    launcher_visible: bool,
    fallback_start_hmonitor_raw: isize,
) -> OcclusionEvaluation {
    if targets.is_empty() {
        return OcclusionEvaluation {
            active_overlay: ActiveShellOverlay::None,
            overlay_info: None,
            per_monitor: Vec::new(),
            fullscreen_monitors: Vec::new(),
        };
    }

    // Pass 1: Task View (highest priority, applies across all monitors).
    for win in windows {
        if !is_task_view_class(&win.class_name) {
            continue;
        }
        let matches_own_monitor = targets
            .iter()
            .find(|t| t.hmonitor_raw == win.monitor_raw)
            .is_some_and(|t| {
                is_task_view_candidate(
                    &win.class_name,
                    &win.title,
                    win.exe_path.as_deref(),
                    win.rect,
                    t.bounds,
                    t.work_area,
                )
            });
        let matches_any_target = matches_own_monitor
            || targets.iter().any(|t| {
                is_task_view_candidate(
                    &win.class_name,
                    &win.title,
                    win.exe_path.as_deref(),
                    win.rect,
                    t.bounds,
                    t.work_area,
                )
            });
        if matches_any_target {
            let process_name = exe_file_name(win.exe_path.as_deref())
                .unwrap_or("explorer.exe")
                .to_string();
            return OcclusionEvaluation {
                active_overlay: ActiveShellOverlay::TaskView,
                overlay_info: Some(ShellOverlayWindowInfo {
                    overlay: ActiveShellOverlay::TaskView,
                    hwnd_raw: win.hwnd_raw,
                    process_name,
                    class_name: win.class_name.clone(),
                    title: win.title.clone(),
                    rect: win.rect,
                }),
                per_monitor: vec![None; targets.len()],
                fullscreen_monitors: vec![None; targets.len()],
            };
        }
    }

    // Pass 2: Deterministic Start / Search / QuickSettings / NotificationCenter / TrayOverflow.
    //
    // Step 1 (highest priority — foreground window):
    //   - Foreground StartMenuExperienceHost.exe (or classic Start) -> ALWAYS Start,
    //     even if a background SearchHost.exe window is also visible.
    //   - Foreground SearchHost.exe / SearchApp.exe -> Search.
    //   - Foreground ShellHost.exe / ControlCenterWindow -> QuickSettings.
    //   - Foreground ShellExperienceHost.exe -> QuickSettings or NotificationCenter.
    let start_is_fg = windows.iter().any(|w| {
        w.is_foreground
            && (is_start_overlay_exe(w.exe_path.as_deref())
                || is_classic_start_class(&w.class_name))
    });
    let search_is_fg = !start_is_fg
        && windows
            .iter()
            .any(|w| w.is_foreground && is_search_overlay_exe(w.exe_path.as_deref()));
    let qs_is_fg = !start_is_fg
        && !search_is_fg
        && windows.iter().any(|w| {
            w.is_foreground
                && (is_shell_host_exe(w.exe_path.as_deref())
                    || is_control_center_class(&w.class_name)
                    || (is_shell_experience_host_exe(w.exe_path.as_deref())
                        && classify_shell_overlay_by_exe_class_title(
                            w.exe_path.as_deref(),
                            &w.class_name,
                            &w.title,
                            None,
                        ) == Some(ShellOverlayKind::QuickSettings)))
        });
    let nc_is_fg = !start_is_fg
        && !search_is_fg
        && !qs_is_fg
        && windows.iter().any(|w| {
            w.is_foreground
                && is_shell_experience_host_exe(w.exe_path.as_deref())
                && classify_shell_overlay_by_exe_class_title(
                    w.exe_path.as_deref(),
                    &w.class_name,
                    &w.title,
                    None,
                ) == Some(ShellOverlayKind::NotificationCenter)
        });

    let mut first_start: Option<(usize, ShellOverlayWindowInfo)> = None;
    let mut first_search: Option<(usize, ShellOverlayWindowInfo)> = None;
    let mut first_qs: Option<ShellOverlayWindowInfo> = None;
    let mut first_nc: Option<ShellOverlayWindowInfo> = None;
    let mut first_input_switcher: Option<ShellOverlayWindowInfo> = None;
    let input_switcher_is_fg = !start_is_fg
        && !search_is_fg
        && !qs_is_fg
        && !nc_is_fg
        && windows.iter().any(|w| {
            w.is_foreground
                && is_input_switcher_class(&w.class_name)
                && is_input_switcher_host_exe(w.exe_path.as_deref())
        });
    let fallback_fg_hmon = windows
        .iter()
        .find(|w| w.is_foreground && w.monitor_raw != 0)
        .map(|w| w.monitor_raw)
        .unwrap_or(0);
    let fallback_primary_hmon = targets.first().map(|t| t.hmonitor_raw).unwrap_or(0);

    for (z_idx, win) in windows.iter().enumerate() {
        let exe = win.exe_path.as_deref();
        let maybe_kind =
            classify_shell_overlay_by_exe_class_title(exe, &win.class_name, &win.title, None);
        let process_name = exe_file_name(exe).unwrap_or("").to_string();
        match maybe_kind {
            Some(ShellOverlayKind::InputSwitcher) => {
                if win.rect.width() > 16 && win.rect.height() > 16 {
                    let is_primary_cls = !is_input_switcher_dismiss_class(&win.class_name);
                    let replace = first_input_switcher
                        .as_ref()
                        .is_none_or(|prev| {
                            is_primary_cls && is_input_switcher_dismiss_class(&prev.class_name)
                        });
                    if replace {
                        let hmon = resolve_input_switcher_monitor(
                            win.monitor_raw,
                            fallback_fg_hmon,
                            fallback_primary_hmon,
                        );
                        let overlay = ActiveShellOverlay::InputSwitcher { hmonitor_raw: hmon };
                        first_input_switcher = Some(ShellOverlayWindowInfo {
                            overlay,
                            hwnd_raw: win.hwnd_raw,
                            process_name,
                            class_name: win.class_name.clone(),
                            title: win.title.clone(),
                            rect: win.rect,
                        });
                    }
                }
            }
            Some(ShellOverlayKind::Start) if first_start.is_none() => {
                if win.rect.width() > SHELL_OVERLAY_MIN_SIZE_PX
                    && win.rect.height() > SHELL_OVERLAY_MIN_SIZE_PX
                {
                    let overlay = ActiveShellOverlay::Start {
                        hmonitor_raw: win.monitor_raw,
                    };
                    first_start = Some((
                        z_idx,
                        ShellOverlayWindowInfo {
                            overlay,
                            hwnd_raw: win.hwnd_raw,
                            process_name,
                            class_name: win.class_name.clone(),
                            title: win.title.clone(),
                            rect: win.rect,
                        },
                    ));
                }
            }
            Some(ShellOverlayKind::Search) if first_search.is_none() => {
                if let Some(overlay) =
                    classify_start_or_search_candidate(exe, win.rect, win.monitor_raw, true)
                {
                    first_search = Some((
                        z_idx,
                        ShellOverlayWindowInfo {
                            overlay,
                            hwnd_raw: win.hwnd_raw,
                            process_name,
                            class_name: win.class_name.clone(),
                            title: win.title.clone(),
                            rect: win.rect,
                        },
                    ));
                }
            }
            Some(ShellOverlayKind::QuickSettings) if first_qs.is_none() => {
                if win.rect.width() > SHELL_OVERLAY_MIN_SIZE_PX
                    && win.rect.height() > SHELL_OVERLAY_MIN_SIZE_PX
                {
                    let overlay = ActiveShellOverlay::QuickSettings {
                        hmonitor_raw: win.monitor_raw,
                    };
                    first_qs = Some(ShellOverlayWindowInfo {
                        overlay,
                        hwnd_raw: win.hwnd_raw,
                        process_name,
                        class_name: win.class_name.clone(),
                        title: win.title.clone(),
                        rect: win.rect,
                    });
                }
            }
            Some(ShellOverlayKind::NotificationCenter) if first_nc.is_none() => {
                if win.rect.width() > SHELL_OVERLAY_MIN_SIZE_PX
                    && win.rect.height() > SHELL_OVERLAY_MIN_SIZE_PX
                {
                    let overlay = ActiveShellOverlay::NotificationCenter {
                        hmonitor_raw: win.monitor_raw,
                    };
                    first_nc = Some(ShellOverlayWindowInfo {
                        overlay,
                        hwnd_raw: win.hwnd_raw,
                        process_name,
                        class_name: win.class_name.clone(),
                        title: win.title.clone(),
                        rect: win.rect,
                    });
                }
            }
            _ => {}
        }
    }

    let mut overlay_info: Option<ShellOverlayWindowInfo> = None;
    let mut active_overlay = ActiveShellOverlay::None;

    if start_is_fg {
        if let Some((_, info)) = first_start.clone() {
            active_overlay = info.overlay;
            overlay_info = Some(info);
        }
    } else if search_is_fg && launcher_visible {
        // Windows 11 25H2 unified Start menu: pressing `Win` opens StartMenuExperienceHost.exe
        // (`IAppVisibility::IsLauncherVisible == true`) while SearchHost.exe simultaneously
        // receives foreground focus. Treat this as Start, not Search.
        if let Some((_, info)) = first_start.clone() {
            active_overlay = info.overlay;
            overlay_info = Some(info);
        } else {
            let hmon = first_search
                .as_ref()
                .and_then(|(_, i)| i.overlay.hmonitor_raw())
                .filter(|&h| h != 0)
                .unwrap_or(fallback_start_hmonitor_raw);
            active_overlay = ActiveShellOverlay::Start { hmonitor_raw: hmon };
        }
    } else if search_is_fg {
        if let Some((_, info)) = first_search.clone() {
            active_overlay = info.overlay;
            overlay_info = Some(info);
        }
    } else if qs_is_fg {
        if let Some(info) = first_qs {
            active_overlay = info.overlay;
            overlay_info = Some(info);
        }
    } else if nc_is_fg {
        if let Some(info) = first_nc {
            active_overlay = info.overlay;
            overlay_info = Some(info);
        }
    } else if input_switcher_is_fg {
        if let Some(info) = first_input_switcher.clone() {
            active_overlay = info.overlay;
            overlay_info = Some(info);
        }
    }

    // Step 2 (IAppVisibility): if launcher_visible == true, resolve Start
    // (preferring a sized Start window, else fallback monitor).
    if !active_overlay.is_active() && launcher_visible {
        if let Some((_, info)) = first_start {
            active_overlay = info.overlay;
            overlay_info = Some(info);
        } else {
            active_overlay = ActiveShellOverlay::Start {
                hmonitor_raw: fallback_start_hmonitor_raw,
            };
        }
    }

    // Step 3 (Z-order fallback): InputSwitcher when no foreground overlay or launcher is active.
    if !active_overlay.is_active() {
        if let Some(info) = first_input_switcher {
            active_overlay = info.overlay;
            overlay_info = Some(info);
        }
    }

    // Pass 3: Regular per-monitor occlusion (excluding shell overlay hosts and held monitors).
    let mut per_monitor: Vec<Option<OccludingWindowInfo>> = vec![None; targets.len()];
    for win in windows {
        if per_monitor.iter().enumerate().all(|(idx, occ)| {
            occ.is_some() || active_overlay.applies_to_monitor(targets[idx].hmonitor_raw)
        }) {
            break;
        }
        if win.is_tool_or_noactivate
            || IGNORED_OCCLUSION_CLASSES.contains(&win.class_name.as_str())
            || is_tray_overflow_class(&win.class_name)
            || is_classic_start_class(&win.class_name)
            || is_shell_overlay_host_exe(win.exe_path.as_deref())
        {
            continue;
        }
        for (idx, target) in targets.iter().enumerate() {
            if active_overlay.applies_to_monitor(target.hmonitor_raw) {
                continue;
            }
            if per_monitor[idx].is_none()
                && does_window_occlude_monitor(win.rect, win.is_zoomed, win.monitor_raw, target)
            {
                per_monitor[idx] = Some(OccludingWindowInfo {
                    hwnd_raw: win.hwnd_raw,
                    class_name: win.class_name.clone(),
                    title: win.title.clone(),
                    rect: win.rect,
                    is_zoomed: win.is_zoomed,
                });
            }
        }
    }

    OcclusionEvaluation {
        active_overlay,
        overlay_info,
        per_monitor,
        fullscreen_monitors: vec![None; targets.len()],
    }
}

unsafe fn is_invisible_layered(hwnd: HWND, ex_style: u32) -> bool {
    if (ex_style & WS_EX_LAYERED.0) == 0 {
        return false;
    }
    // Click-through layered overlays are transparent service chrome, not real occluders.
    if (ex_style & WS_EX_TRANSPARENT.0) != 0 {
        return true;
    }
    let mut alpha = 255u8;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_ok()
        && (flags.0 & LWA_ALPHA.0) != 0
        && alpha == 0
}

unsafe fn monitor_bounds_and_work(hmon: HMONITOR) -> Option<(RectPx, RectPx)> {
    if hmon.is_invalid() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(hmon, &mut info).as_bool() {
        return None;
    }
    Some((RectPx::from(info.rcMonitor), RectPx::from(info.rcWork)))
}

fn overlay_window_bounds(hwnd: HWND) -> Option<RectPx> {
    if let Some(r) = extended_frame_bounds(hwnd) {
        if r.width() > 0 && r.height() > 0 {
            return Some(r);
        }
    }
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect).is_ok() } {
        let r = RectPx::from(rect);
        if r.width() > 0 && r.height() > 0 {
            return Some(r);
        }
    }
    None
}

fn window_rect_for_reposition(hwnd: HWND) -> Option<RectPx> {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect).is_ok() } {
        let r = RectPx::from(rect);
        if r.width() > 0 && r.height() > 0 {
            return Some(r);
        }
    }
    extended_frame_bounds(hwnd).filter(|r| r.width() > 0 && r.height() > 0)
}

fn is_large_overlay_rect(rect: RectPx) -> bool {
    rect.width() > SHELL_OVERLAY_MIN_SIZE_PX && rect.height() > SHELL_OVERLAY_MIN_SIZE_PX
}

fn inspect_shell_overlay_hwnd(
    hwnd: HWND,
    expected_kind: Option<ShellOverlayKind>,
    launcher_visible: Option<bool>,
    pending_kind_hint: Option<ShellOverlayKind>,
    allow_small_or_cloaked_if_fg: bool,
) -> Option<ShellOverlayWindowInfo> {
    if hwnd.is_invalid()
        || !unsafe { IsWindowVisible(hwnd).as_bool() }
        || unsafe { IsIconic(hwnd).as_bool() }
    {
        return None;
    }
    let pid = window_process_id(hwnd);
    if pid == 0 {
        return None;
    }
    let exe_path = process_image_path(pid);
    let class_name = window_class_name(hwnd);
    let title = window_title(hwnd);
    let kind = classify_shell_overlay_by_exe_class_title(
        exe_path.as_deref(),
        &class_name,
        &title,
        pending_kind_hint,
    )?;
    if expected_kind.is_some_and(|exp| exp != kind) {
        return None;
    }

    let cloaked = is_window_cloaked(hwnd);
    let rect = overlay_window_bounds(hwnd).unwrap_or_else(|| RectPx::new(0, 0, 0, 0));
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let hmon_raw = hmon.0 as isize;
    let process_name = exe_file_name(exe_path.as_deref())
        .unwrap_or("")
        .to_string();

    if kind == ShellOverlayKind::InputSwitcher {
        debug!(
            hwnd = format_args!("0x{:X}", hwnd.0 as isize),
            class = %class_name,
            process = %process_name,
            rect = ?rect,
            visible = true,
            cloaked,
            hmonitor = hmon_raw,
            "Inspected InputSwitcher candidate window"
        );
    } else {
        debug!(
            ?kind,
            hwnd = format_args!("0x{:X}", hwnd.0 as isize),
            class = %class_name,
            process = %process_name,
            visible = true,
            cloaked,
            rect = ?rect,
            hmonitor = hmon_raw,
            launcher_visible = ?launcher_visible,
            "Inspected shell overlay window"
        );
    }

    match kind {
        ShellOverlayKind::Start => {
            if launcher_visible == Some(false) && cloaked {
                return None;
            }
            if cloaked && !allow_small_or_cloaked_if_fg && launcher_visible != Some(true) {
                return None;
            }
        }
        ShellOverlayKind::Search
        | ShellOverlayKind::QuickSettings
        | ShellOverlayKind::NotificationCenter => {
            if cloaked {
                return None;
            }
        }
        ShellOverlayKind::InputSwitcher => {
            let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
            if cloaked || (ex_style & WS_EX_TRANSPARENT.0) != 0 {
                return None;
            }
            if !is_input_switcher_dismiss_class(&class_name)
                && unsafe { is_invisible_layered(hwnd, ex_style) }
            {
                return None;
            }
        }
    }

    let min_size_ok = if kind == ShellOverlayKind::InputSwitcher {
        rect.width() > 16 && rect.height() > 16
    } else {
        is_large_overlay_rect(rect)
    };
    let has_bounds = rect.width() > 0 && rect.height() > 0;
    let target_hmon = if kind == ShellOverlayKind::InputSwitcher {
        let fg_hmon = unsafe {
            let fg = GetForegroundWindow();
            if !fg.is_invalid() {
                MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST).0 as isize
            } else {
                0
            }
        };
        let primary_hmon =
            unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY).0 as isize };
        resolve_input_switcher_monitor(if has_bounds { hmon_raw } else { 0 }, fg_hmon, primary_hmon)
    } else if has_bounds {
        hmon_raw
    } else {
        0
    };
    if min_size_ok
        || allow_small_or_cloaked_if_fg
        || (kind == ShellOverlayKind::Start && launcher_visible == Some(true))
    {
        let overlay = overlay_from_kind(kind, target_hmon);
        Some(ShellOverlayWindowInfo {
            overlay,
            hwnd_raw: hwnd.0 as isize,
            process_name,
            class_name,
            title,
            rect,
        })
    } else {
        None
    }
}

/// Probes `GetForegroundWindow()` (and its `GA_ROOTOWNER`) directly, bypassing `EnumWindows`,
/// so Windows 11 Start (`StartMenuExperienceHost.exe`), Quick Settings (`ShellHost.exe` /
/// `ShellExperienceHost.exe`), Notification Center (`ShellExperienceHost.exe`), and overflow
/// flyout are detected immediately on `EVENT_SYSTEM_FOREGROUND`.
pub fn probe_foreground_shell_overlay(
    launcher_visible: Option<bool>,
) -> Option<ShellOverlayWindowInfo> {
    probe_foreground_shell_overlay_with_hint(launcher_visible, None)
}

pub fn probe_foreground_shell_overlay_with_hint(
    launcher_visible: Option<bool>,
    pending_kind_hint: Option<ShellOverlayKind>,
) -> Option<ShellOverlayWindowInfo> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid() {
        return None;
    }
    let root = unsafe { GetAncestor(fg, GA_ROOTOWNER) };
    let candidates = if !root.is_invalid() && root != fg {
        [Some(fg), Some(root)]
    } else {
        [Some(fg), None]
    };

    for cand in candidates.into_iter().flatten() {
        if let Some(info) =
            inspect_shell_overlay_hwnd(cand, None, launcher_visible, pending_kind_hint, true)
        {
            if is_large_overlay_rect(info.rect)
                || info.overlay.kind() == Some(ShellOverlayKind::InputSwitcher)
            {
                return Some(info);
            }
            if let Some(kind) = info.overlay.kind() {
                if let Some(better) = find_shell_overlay_window(kind, launcher_visible) {
                    if is_large_overlay_rect(better.rect) {
                        return Some(better);
                    }
                }
            }
            return Some(info);
        }
    }
    None
}

/// Finds the best active, visible, uncloaked `Start` (`StartMenuExperienceHost.exe` / classic Start)
/// or `Search` (`SearchHost.exe` / `SearchApp.exe`) top-level window, prioritizing
/// `Windows.UI.Core.CoreWindow`, non-fullscreen bounds, foreground match, and largest area.
pub fn find_active_start_or_search_window(
    kind: ShellOverlayKind,
) -> Option<ShellOverlayWindowInfo> {
    if !matches!(kind, ShellOverlayKind::Start | ShellOverlayKind::Search) {
        return None;
    }

    let fg = unsafe { GetForegroundWindow() };
    let fg_root = if !fg.is_invalid() {
        unsafe { GetAncestor(fg, GA_ROOTOWNER) }
    } else {
        HWND::default()
    };

    let mut best: Option<(i32, i64, ShellOverlayWindowInfo)> = None;
    let mut consider = |hwnd: HWND| {
        if hwnd.is_invalid()
            || !unsafe { IsWindowVisible(hwnd).as_bool() }
            || unsafe { IsIconic(hwnd).as_bool() }
            || is_window_cloaked(hwnd)
        {
            return;
        }
        let pid = window_process_id(hwnd);
        if pid == 0 {
            return;
        }
        let exe_path = process_image_path(pid);
        let class_name = window_class_name(hwnd);
        let matches_kind = match kind {
            ShellOverlayKind::Start => {
                is_start_overlay_exe(exe_path.as_deref()) || is_classic_start_class(&class_name)
            }
            ShellOverlayKind::Search => is_search_overlay_exe(exe_path.as_deref()),
            _ => false,
        };
        if !matches_kind {
            return;
        }

        let mut raw = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut raw).is_err() } {
            return;
        }
        let win_rect = RectPx::from(raw);
        if win_rect.width() <= 16 || win_rect.height() <= 16 {
            return;
        }

        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let hmon_raw = hmon.0 as isize;
        let mon_bounds = unsafe { monitor_bounds_and_work(hmon) }
            .map(|(b, _)| b)
            .unwrap_or_else(|| RectPx::new(0, 0, 0, 0));

        let mut score = 0i32;
        if class_name == "Windows.UI.Core.CoreWindow" {
            score += 1000;
        }
        if is_safe_overlay_rect_to_lift(win_rect, mon_bounds) {
            score += 500;
        }
        if hwnd == fg || (!fg_root.is_invalid() && hwnd == fg_root) {
            score += 100;
        }
        let area = (win_rect.width() as i64) * (win_rect.height() as i64);

        if best
            .as_ref()
            .is_none_or(|(best_score, best_area, _)| score > *best_score || (score == *best_score && area > *best_area))
        {
            let process_name = exe_file_name(exe_path.as_deref())
                .unwrap_or("")
                .to_string();
            let title = window_title(hwnd);
            best = Some((
                score,
                area,
                ShellOverlayWindowInfo {
                    overlay: overlay_from_kind(kind, hmon_raw),
                    hwnd_raw: hwnd.0 as isize,
                    process_name,
                    class_name,
                    title,
                    rect: win_rect,
                },
            ));
        }
    };

    if !fg.is_invalid() {
        consider(fg);
        if !fg_root.is_invalid() && fg_root != fg {
            consider(fg_root);
        }
    }

    let classes: &[PCWSTR] = match kind {
        ShellOverlayKind::Start => &[
            w!("Windows.UI.Core.CoreWindow"),
            w!("XamlExplorerHostIslandWindow"),
            w!("DV2ControlHost"),
            w!("ImmersiveLauncher"),
        ],
        ShellOverlayKind::Search => &[
            w!("Windows.UI.Core.CoreWindow"),
            w!("XamlExplorerHostIslandWindow"),
        ],
        _ => &[],
    };
    for &cls in classes {
        let mut prev: Option<HWND> = None;
        for _ in 0..64 {
            let Ok(hwnd) = (unsafe { FindWindowExW(None, prev, cls, PCWSTR::null()) }) else {
                break;
            };
            if hwnd.is_invalid() {
                break;
            }
            prev = Some(hwnd);
            consider(hwnd);
        }
    }

    best.map(|(_, _, info)| info)
}

/// Discovers an active shell overlay window via foreground inspection and `FindWindowExW`.
pub fn find_shell_overlay_window(
    kind: ShellOverlayKind,
    launcher_visible: Option<bool>,
) -> Option<ShellOverlayWindowInfo> {
    if matches!(kind, ShellOverlayKind::Start | ShellOverlayKind::Search) {
        if let Some(info) = find_active_start_or_search_window(kind) {
            return Some(info);
        }
    }
    let fg = unsafe { GetForegroundWindow() };
    let mut fg_small_fallback: Option<ShellOverlayWindowInfo> = None;

    if !fg.is_invalid() {
        let root = unsafe { GetAncestor(fg, GA_ROOTOWNER) };
        let fg_candidates = if !root.is_invalid() && root != fg {
            [Some(fg), Some(root)]
        } else {
            [Some(fg), None]
        };
        for cand in fg_candidates.into_iter().flatten() {
            if let Some(info) =
                inspect_shell_overlay_hwnd(cand, Some(kind), launcher_visible, Some(kind), true)
            {
                if is_large_overlay_rect(info.rect)
                    || (kind == ShellOverlayKind::InputSwitcher
                        && info.rect.width() > 16
                        && info.rect.height() > 16)
                {
                    return Some(info);
                }
                if fg_small_fallback.is_none() {
                    fg_small_fallback = Some(info);
                }
            }
        }
    }

    let classes: &[PCWSTR] = match kind {
        ShellOverlayKind::Start => &[
            w!("Windows.UI.Core.CoreWindow"),
            w!("XamlExplorerHostIslandWindow"),
            w!("DV2ControlHost"),
            w!("ImmersiveLauncher"),
        ],
        ShellOverlayKind::Search => &[
            w!("Windows.UI.Core.CoreWindow"),
            w!("XamlExplorerHostIslandWindow"),
        ],
        ShellOverlayKind::QuickSettings => &[
            w!("ControlCenterWindow"),
            w!("Windows.UI.Core.CoreWindow"),
            w!("XamlExplorerHostIslandWindow"),
        ],
        ShellOverlayKind::NotificationCenter => &[
            w!("Windows.UI.Core.CoreWindow"),
            w!("XamlExplorerHostIslandWindow"),
        ],
        ShellOverlayKind::InputSwitcher => &[
            w!("Shell_InputSwitchTopLevelWindow"),
            w!("InputSwitchWindow"),
            w!("Shell_InputSwitchDismissOverlayWindow"),
        ],
    };

    let mut best: Option<(i64, ShellOverlayWindowInfo)> = None;
    for &cls in classes {
        let mut prev: Option<HWND> = None;
        for _ in 0..64 {
            let Ok(hwnd) = (unsafe { FindWindowExW(None, prev, cls, PCWSTR::null()) }) else {
                break;
            };
            if hwnd.is_invalid() {
                break;
            }
            prev = Some(hwnd);
            if !unsafe { IsWindowVisible(hwnd).as_bool() } {
                continue;
            }

            let require_large = true;
            if let Some(info) = inspect_shell_overlay_hwnd(
                hwnd,
                Some(kind),
                launcher_visible,
                Some(kind),
                !require_large,
            ) {
                let sized_ok = if kind == ShellOverlayKind::InputSwitcher {
                    info.rect.width() > 16 && info.rect.height() > 16
                } else {
                    is_large_overlay_rect(info.rect)
                };
                if sized_ok {
                    let area = (info.rect.width() as i64) * (info.rect.height() as i64);
                    let replace = if kind == ShellOverlayKind::InputSwitcher {
                        let is_primary_cls = !is_input_switcher_dismiss_class(&info.class_name);
                        best.as_ref().is_none_or(|(best_area, prev_info)| {
                            let prev_primary = !is_input_switcher_dismiss_class(&prev_info.class_name);
                            (is_primary_cls && !prev_primary)
                                || (is_primary_cls == prev_primary && area > *best_area)
                        })
                    } else {
                        best.as_ref().is_none_or(|(best_area, _)| area > *best_area)
                    };
                    if replace {
                        best = Some((area, info));
                    }
                }
            }
        }
    }

    best.map(|(_, info)| info).or(fg_small_fallback)
}

/// Moves a shell overlay window onto `target_hmonitor_raw` with the specified horizontal alignment.
///
/// ALWAYS passes `SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE` so resident UWP `CoreWindow`
/// dimensions are never corrupted across mixed-resolution monitors. Never shifts `X` when
/// `hwnd` is already on `target_hmonitor_raw`.
pub fn reposition_shell_overlay_window_aligned(
    kind: ShellOverlayKind,
    hwnd: HWND,
    target_hmonitor_raw: isize,
    dst_monitor_bounds: RectPx,
    dst_bar_top_px: i32,
    align: OverlayHorizontalAlign,
) -> Option<RectPx> {
    if hwnd.is_invalid() || target_hmonitor_raw == 0 {
        return None;
    }
    let cur_rect = window_rect_for_reposition(hwnd)?;
    if cur_rect.width() <= 16 || cur_rect.height() <= 16 {
        return None;
    }
    let cur_hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let cur_hmon_raw = cur_hmon.0 as isize;
    if cur_hmon_raw == target_hmonitor_raw {
        return None;
    }

    let src_bounds = unsafe { monitor_bounds_and_work(cur_hmon) }
        .map(|(b, _)| b)
        .unwrap_or(cur_rect);
    let bottom_gap_px = match kind {
        ShellOverlayKind::Start | ShellOverlayKind::Search => 0,
        _ => OVERLAY_ABOVE_BAR_GAP_PX,
    };
    let new_rect = reposition_overlay_rect_aligned_with_gap(
        cur_rect,
        src_bounds,
        dst_monitor_bounds,
        dst_bar_top_px,
        align,
        bottom_gap_px,
    );
    let is_start_or_search = matches!(kind, ShellOverlayKind::Start | ShellOverlayKind::Search);
    let before_ext = if is_start_or_search {
        dwm_extended_frame_bounds(hwnd).filter(|r| r.width() > 0 && r.height() > 0)
    } else {
        None
    };

    let res = unsafe {
        SetWindowPos(
            hwnd,
            None,
            new_rect.left,
            new_rect.top,
            0,
            0,
            shell_flyout_swp_flags(),
        )
    };
    let swp_ok = res.is_ok();
    if is_start_or_search {
        let pid = window_process_id(hwnd);
        let exe = process_image_path(pid);
        let process = exe_file_name(exe.as_deref()).unwrap_or("");
        let class = window_class_name(hwnd);
        let after_win = window_rect_for_reposition(hwnd).unwrap_or(new_rect);
        info!(
            ?kind,
            hwnd = format_args!("0x{:X}", hwnd.0 as isize),
            %process,
            %class,
            monitor_bounds = ?dst_monitor_bounds,
            bar_top_px = dst_bar_top_px,
            before_win = ?cur_rect,
            before_ext = ?before_ext,
            decision = "repositioned_monitor",
            target_x = new_rect.left,
            target_y = new_rect.top,
            after_win = ?after_win,
            swp_ok,
            "Shell flyout monitor reposition"
        );
    }
    match res {
        Ok(()) => {
            debug!(
                ?kind,
                hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                from_hmon = cur_hmon_raw,
                to_hmon = target_hmonitor_raw,
                old_rect = ?cur_rect,
                new_rect = ?new_rect,
                ?align,
                "Repositioned shell overlay window to target monitor"
            );
            Some(new_rect)
        }
        Err(err) => {
            warn!(
                ?kind,
                hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                from_hmon = cur_hmon_raw,
                to_hmon = target_hmonitor_raw,
                old_rect = ?cur_rect,
                new_rect = ?new_rect,
                error = %err,
                "SetWindowPos failed while repositioning shell overlay window"
            );
            None
        }
    }
}

/// Guard predicate ensuring `lift_shell_overlay_above_bar` never moves uninitialized/tiny
/// (`width <= 16 || height <= 16`) or truly full-monitor (`width >= mon_w && height >= mon_h`)
/// windows while allowing tall Windows 11 25H2 `Start` menus (`width < mon_w`).
pub fn is_safe_overlay_rect_to_lift(rect: RectPx, monitor_bounds: RectPx) -> bool {
    let w = rect.width();
    let h = rect.height();
    if w <= 16 || h <= 16 {
        return false;
    }
    let mon_w = monitor_bounds.width();
    let mon_h = monitor_bounds.height();
    if mon_w > 0 && mon_h > 0 && w >= mon_w && h >= mon_h {
        return false;
    }
    true
}

/// Computes the invisible bottom DWM frame/shadow inset between `GetWindowRect` and
/// `DWMWA_EXTENDED_FRAME_BOUNDS`, returning `0` when the DWM attribute is unavailable or empty.
pub fn compute_shell_flyout_bottom_inset(win_rect: RectPx, ext_rect: Option<RectPx>) -> i32 {
    ext_rect
        .filter(|r| r.width() > 0 && r.height() > 0)
        .map_or(0, |ext| (win_rect.bottom - ext.bottom).max(0))
}

/// Pure alignment decision returned by [`evaluate_shell_flyout_alignment`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlyoutAlignDecision {
    MoveToY(i32),
    AlreadyAligned,
    SkippedTinyRect,
    SkippedFullscreenRect,
    SkippedInvalidBarTop,
}

/// Pure deterministic evaluator aligning the **visible** bottom edge (`ext_rect.bottom` when
/// available, otherwise `win_rect.bottom`) of `Start` (`Win`) or `Search` (`Win+S`) flush to
/// `bar_top_px` (without duplicating the XAML internal 12-DIP margin).
///
/// Allows tall narrow Windows 11 25H2 Start menus (`height >= mon_h - 48`, `width < mon_w`)
/// to lift above AuraBar by clamping `min_y = monitor_bounds.top - (monitor_bounds.bottom - bar_top_px)`.
pub fn evaluate_shell_flyout_alignment(
    win_rect: RectPx,
    ext_rect: Option<RectPx>,
    monitor_bounds: RectPx,
    bar_top_px: i32,
) -> FlyoutAlignDecision {
    if win_rect.width() <= 16 || win_rect.height() <= 16 {
        return FlyoutAlignDecision::SkippedTinyRect;
    }
    let valid_ext = ext_rect.filter(|r| r.width() > 0 && r.height() > 0);
    if let Some(ext) = valid_ext {
        if ext.width() <= 16 || ext.height() <= 16 {
            return FlyoutAlignDecision::SkippedTinyRect;
        }
    }
    let mon_w = monitor_bounds.width();
    let mon_h = monitor_bounds.height();
    if mon_w > 0 && mon_h > 0 {
        let win_full = win_rect.width() >= mon_w && win_rect.height() >= mon_h;
        let ext_full = valid_ext.is_some_and(|e| e.width() >= mon_w && e.height() >= mon_h);
        if win_full || ext_full {
            return FlyoutAlignDecision::SkippedFullscreenRect;
        }
    }
    if mon_h > 0 && (bar_top_px <= monitor_bounds.top || bar_top_px > monitor_bounds.bottom) {
        return FlyoutAlignDecision::SkippedInvalidBarTop;
    }

    let bottom_inset = compute_shell_flyout_bottom_inset(win_rect, valid_ext);
    let visible_bottom = win_rect.bottom.saturating_sub(bottom_inset);
    let delta_y = bar_top_px.saturating_sub(visible_bottom);
    if delta_y.abs() <= SHELL_FLYOUT_ALIGN_TOLERANCE_PX {
        return FlyoutAlignDecision::AlreadyAligned;
    }

    let bar_strip_h = (monitor_bounds.bottom - bar_top_px).max(0);
    let min_y = monitor_bounds.top.saturating_sub(bar_strip_h);
    let target_y = win_rect.top.saturating_add(delta_y).max(min_y);
    if (target_y - win_rect.top).abs() <= SHELL_FLYOUT_ALIGN_TOLERANCE_PX {
        FlyoutAlignDecision::AlreadyAligned
    } else {
        FlyoutAlignDecision::MoveToY(target_y)
    }
}

/// Pure deterministic helper returning the target `Y` coordinate for `Start` (`Win`) or `Search`
/// (`Win+S`) so its visible bottom aligns flush to `bar_top_px`, or `None` if already aligned
/// (within `±1 px`) or skipped.
pub fn compute_shell_flyout_lifted_y(
    win_rect: RectPx,
    ext_rect: Option<RectPx>,
    monitor_bounds: RectPx,
    bar_top_px: i32,
) -> Option<i32> {
    match evaluate_shell_flyout_alignment(win_rect, ext_rect, monitor_bounds, bar_top_px) {
        FlyoutAlignDecision::MoveToY(y) => Some(y),
        _ => None,
    }
}

/// Outcome returned by [`lift_shell_overlay_above_bar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiftOverlayOutcome {
    AlreadyClear,
    Moved { new_y: i32, still_overlaps_bar: bool },
    Failed { overlaps_bar: bool },
}

/// Aligns a visible `Start` (`Win`) or `Search` (`Win+S`) overlay window vertically so its
/// **visible** bottom edge (`DWMWA_EXTENDED_FRAME_BOUNDS`, fallback `GetWindowRect`) sits flush
/// at `bar_top_px`, strictly preserving `X` (`before_win.left`), size (`SWP_NOSIZE`), Z-order
/// (`SWP_NOZORDER`), and focus (`SWP_NOACTIVATE`).
pub fn lift_shell_overlay_above_bar(
    kind: ShellOverlayKind,
    hwnd: HWND,
    monitor_bounds: RectPx,
    bar_top_px: i32,
    log_if_unchanged: bool,
) -> LiftOverlayOutcome {
    if hwnd.is_invalid() {
        return LiftOverlayOutcome::AlreadyClear;
    }
    let mut raw_rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut raw_rect).is_err() } {
        return LiftOverlayOutcome::AlreadyClear;
    }
    let before_win = RectPx::from(raw_rect);
    let before_ext = dwm_extended_frame_bounds(hwnd).filter(|r| r.width() > 0 && r.height() > 0);
    let bottom_inset = compute_shell_flyout_bottom_inset(before_win, before_ext);
    let pid = window_process_id(hwnd);
    let exe = process_image_path(pid);
    let process = exe_file_name(exe.as_deref()).unwrap_or("");
    let class = window_class_name(hwnd);

    let decision = evaluate_shell_flyout_alignment(before_win, before_ext, monitor_bounds, bar_top_px);
    let target_y = match decision {
        FlyoutAlignDecision::MoveToY(y) => y,
        FlyoutAlignDecision::AlreadyAligned => {
            if log_if_unchanged {
                info!(
                    ?kind,
                    hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                    %process,
                    %class,
                    monitor_bounds = ?monitor_bounds,
                    bar_top_px,
                    before_win = ?before_win,
                    before_ext = ?before_ext,
                    decision = "already_aligned",
                    target_x = before_win.left,
                    target_y = before_win.top,
                    after_win = ?before_win,
                    swp_ok = true,
                    "Shell flyout alignment"
                );
            }
            return LiftOverlayOutcome::AlreadyClear;
        }
        skip => {
            if log_if_unchanged {
                let label = match skip {
                    FlyoutAlignDecision::SkippedTinyRect => "skipped:tiny_rect",
                    FlyoutAlignDecision::SkippedFullscreenRect => "skipped:fullscreen_rect",
                    FlyoutAlignDecision::SkippedInvalidBarTop => "skipped:invalid_bar_top",
                    FlyoutAlignDecision::AlreadyAligned | FlyoutAlignDecision::MoveToY(_) => unreachable!(),
                };
                info!(
                    ?kind,
                    hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                    %process,
                    %class,
                    monitor_bounds = ?monitor_bounds,
                    bar_top_px,
                    before_win = ?before_win,
                    before_ext = ?before_ext,
                    decision = label,
                    target_x = before_win.left,
                    target_y = before_win.top,
                    after_win = ?before_win,
                    swp_ok = true,
                    "Shell flyout alignment"
                );
            }
            return LiftOverlayOutcome::AlreadyClear;
        }
    };

    let target_x = before_win.left;
    let res = unsafe {
        SetWindowPos(
            hwnd,
            None,
            target_x,
            target_y,
            0,
            0,
            shell_flyout_swp_flags(),
        )
    };
    let mut after_raw = RECT::default();
    let after_win = if unsafe { GetWindowRect(hwnd, &mut after_raw).is_ok() } {
        RectPx::from(after_raw)
    } else {
        RectPx::new(
            target_x,
            target_y,
            target_x + before_win.width(),
            target_y + before_win.height(),
        )
    };
    let swp_ok = res.is_ok();
    info!(
        ?kind,
        hwnd = format_args!("0x{:X}", hwnd.0 as isize),
        %process,
        %class,
        monitor_bounds = ?monitor_bounds,
        bar_top_px,
        before_win = ?before_win,
        before_ext = ?before_ext,
        decision = if swp_ok { "lifted" } else { "skipped:swp_failed" },
        target_x,
        target_y,
        after_win = ?after_win,
        swp_ok,
        "Shell flyout alignment"
    );

    match res {
        Ok(()) => {
            let after_ext =
                dwm_extended_frame_bounds(hwnd).filter(|r| r.width() > 0 && r.height() > 0);
            let visible_after_bottom =
                after_ext.map_or(after_win.bottom - bottom_inset, |r| r.bottom);
            let still_overlaps_bar = visible_after_bottom > bar_top_px;
            LiftOverlayOutcome::Moved {
                new_y: target_y,
                still_overlaps_bar,
            }
        }
        Err(_) => {
            let visible_bottom = before_ext.map_or(before_win.bottom, |r| r.bottom);
            let overlaps_bar = visible_bottom > bar_top_px;
            LiftOverlayOutcome::Failed { overlaps_bar }
        }
    }
}

/// Finds the primary visible `InputSwitcher` popup (`Shell_InputSwitchTopLevelWindow` or
/// `InputSwitchWindow`), strictly ignoring `Shell_InputSwitchDismissOverlayWindow`.
pub fn find_primary_input_switcher_hwnd() -> Option<HWND> {
    for cls in [
        w!("Shell_InputSwitchTopLevelWindow"),
        w!("InputSwitchWindow"),
    ] {
        let mut prev: Option<HWND> = None;
        for _ in 0..16 {
            let Ok(hwnd) = (unsafe { FindWindowExW(None, prev, cls, PCWSTR::null()) }) else {
                break;
            };
            if hwnd.is_invalid() {
                break;
            }
            prev = Some(hwnd);
            if unsafe { IsWindowVisible(hwnd).as_bool() } && !is_window_cloaked(hwnd) {
                if let Some(rect) = window_rect_for_reposition(hwnd) {
                    if rect.width() > 16 && rect.height() > 16 {
                        return Some(hwnd);
                    }
                }
            }
        }
    }
    None
}

/// Moves a Start or Search overlay window onto `target_hmonitor_raw` when it spawned on a
/// different monitor.
pub fn reposition_shell_overlay_window(
    kind: ShellOverlayKind,
    hwnd: HWND,
    target_hmonitor_raw: isize,
    dst_monitor_bounds: RectPx,
    dst_bar_top_px: i32,
) -> Option<RectPx> {
    reposition_shell_overlay_window_aligned(
        kind,
        hwnd,
        target_hmonitor_raw,
        dst_monitor_bounds,
        dst_bar_top_px,
        OverlayHorizontalAlign::Center,
    )
}

/// Returns `true` when `hwnd` is an active, visible, uncloaked Windows 11 Task View window.
pub fn is_task_view_window(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if (style & WS_CHILD.0) != 0 {
            return false;
        }
        let class_name = window_class_name(hwnd);
        if !is_task_view_class(&class_name) {
            return false;
        }
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if is_invisible_layered(hwnd, ex_style) || is_window_cloaked(hwnd) {
            return false;
        }
        let pid = window_process_id(hwnd);
        if pid == 0 {
            return false;
        }
        let exe_path = process_image_path(pid);
        let Some(win_rect) = extended_frame_bounds(hwnd) else {
            return false;
        };
        let title = window_title(hwnd);
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let Some((bounds, work_area)) = monitor_bounds_and_work(hmon) else {
            return false;
        };
        is_task_view_candidate(
            &class_name,
            &title,
            exe_path.as_deref(),
            win_rect,
            bounds,
            work_area,
        )
    }
}

struct NonHostChildSearch {
    frame_pid: u32,
    found: bool,
}

unsafe extern "system" fn non_host_child_proc(child: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut NonHostChildSearch);
    let child_pid = window_process_id(child);
    if child_pid != 0 && child_pid != ctx.frame_pid {
        ctx.found = true;
        return BOOL(0);
    }
    BOOL(1)
}

unsafe fn has_non_host_child(frame_hwnd: HWND, frame_pid: u32) -> bool {
    let mut ctx = NonHostChildSearch {
        frame_pid,
        found: false,
    };
    let ptr = (&mut ctx as *mut NonHostChildSearch) as isize;
    let _ = EnumChildWindows(Some(frame_hwnd), Some(non_host_child_proc), LPARAM(ptr));
    ctx.found
}

fn is_candidate_shell_overlay_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Windows.UI.Core.CoreWindow"
            | "XamlExplorerHostIslandWindow"
            | "SearchHost"
            | "ControlCenterWindow"
            | "DV2ControlHost"
            | "ImmersiveLauncher"
    )
}

/// Pure deterministic 3-step selector for active shell overlay (`Start` vs `Search` vs
/// `QuickSettings` / `NotificationCenter` / `TrayOverflow`):
/// 1. Foreground window (`fg_info`) with Windows 11 25H2 unified Start menu disambiguation:
///    - Foreground `StartMenuExperienceHost` ALWAYS resolves to `Start`.
///    - Foreground `SearchHost` / `SearchApp` resolves to `Start` when `IAppVisibility` reports
///      `launcher_visible == Some(true)` (or when `launcher_visible == None` and an uncloaked
///      `StartMenuExperienceHost` window is present) unless the user explicitly clicked Search
///      (`pending_kind_hint == Some(Search)`); otherwise resolves to `Search`.
/// 2. `IAppVisibility`: when `launcher_visible == Some(true)` (and no higher-priority overlay
///    resolved in Step 1), resolves to `Start`.
/// 3. `EnumWindows` Z-order fallback: handles `TrayOverflow` and pending hints.
#[allow(clippy::too_many_arguments)]
pub fn select_shell_overlay_deterministic(
    fg_info: Option<ShellOverlayWindowInfo>,
    fg_is_search_process: bool,
    launcher_visible: Option<bool>,
    fallback_start_hmonitor_raw: isize,
    start_win: Option<(usize, ShellOverlayWindowInfo)>,
    search_win: Option<(usize, ShellOverlayWindowInfo)>,
    pending_kind_hint: Option<ShellOverlayKind>,
) -> (ActiveShellOverlay, Option<ShellOverlayWindowInfo>, &'static str) {
    // Step 1: Foreground window has highest priority.
    if let Some(fg) = fg_info {
        match fg.overlay.kind() {
            Some(ShellOverlayKind::Start) => {
                if !is_large_overlay_rect(fg.rect) {
                    if let Some((_, sw)) = start_win {
                        if is_large_overlay_rect(sw.rect) {
                            return (sw.overlay, Some(sw), "step1_fg_start_refined");
                        }
                    }
                }
                let ov = fg.overlay;
                return (ov, Some(fg), "step1_fg_start");
            }
            Some(ShellOverlayKind::Search) => {
                // Windows 11 25H2 unified Start menu: pressing `Win` sets `IAppVisibility`
                // `launcher_visible = true` and shows `StartMenuExperienceHost.exe` while
                // `SearchHost.exe` simultaneously uncloaks and holds foreground focus.
                let win11_start_is_open = pending_kind_hint != Some(ShellOverlayKind::Search)
                    && (launcher_visible == Some(true)
                        || (launcher_visible.is_none() && start_win.is_some()));
                if win11_start_is_open {
                    if let Some((_, sw)) = start_win {
                        return (sw.overlay, Some(sw), "step1_win11_start_with_fg_search_win");
                    }
                    let hmon = fg
                        .overlay
                        .hmonitor_raw()
                        .filter(|&h| h != 0)
                        .unwrap_or(fallback_start_hmonitor_raw);
                    return (
                        ActiveShellOverlay::Start { hmonitor_raw: hmon },
                        None,
                        "step1_win11_start_with_fg_search_launcher",
                    );
                }
                if !is_large_overlay_rect(fg.rect) {
                    if let Some((_, qw)) = search_win {
                        if is_large_overlay_rect(qw.rect) {
                            return (qw.overlay, Some(qw), "step1_fg_search_refined");
                        }
                    }
                }
                let ov = fg.overlay;
                return (ov, Some(fg), "step1_fg_search");
            }
            Some(ShellOverlayKind::QuickSettings) => {
                let ov = fg.overlay;
                return (ov, Some(fg), "step1_fg_quick_settings");
            }
            Some(ShellOverlayKind::NotificationCenter) => {
                let ov = fg.overlay;
                return (ov, Some(fg), "step1_fg_notification_center");
            }
            Some(ShellOverlayKind::InputSwitcher) => {
                let ov = fg.overlay;
                return (ov, Some(fg), "step1_fg_input_switcher");
            }
            None => {}
        }
    }

    // Step 2: IAppVisibility launcher state (also covers Win11 25H2 when foreground is a
    // momentarily cloaked SearchHost.exe window while launcher_visible == Some(true)).
    if launcher_visible == Some(true)
        && (!fg_is_search_process || pending_kind_hint != Some(ShellOverlayKind::Search))
    {
        if let Some((_, sw)) = start_win {
            return (sw.overlay, Some(sw), "step2_launcher_visible_start_win");
        }
        return (
            ActiveShellOverlay::Start {
                hmonitor_raw: fallback_start_hmonitor_raw,
            },
            None,
            "step2_launcher_visible_fallback",
        );
    }

    // Step 3: EnumWindows Z-order fallback (top-to-bottom).
    if pending_kind_hint == Some(ShellOverlayKind::Start) {
        if let Some((_, sw)) = start_win {
            return (sw.overlay, Some(sw), "step3_zorder_pending_start");
        }
    } else if pending_kind_hint == Some(ShellOverlayKind::Search) {
        match (start_win, search_win) {
            (Some((sz, sw)), Some((qz, qw))) => {
                if qz < sz && is_large_overlay_rect(qw.rect) {
                    return (qw.overlay, Some(qw), "step3_zorder_search_above_start");
                }
                return (sw.overlay, Some(sw), "step3_zorder_start_over_bg_search");
            }
            (None, Some((_, qw))) if is_large_overlay_rect(qw.rect) => {
                return (qw.overlay, Some(qw), "step3_zorder_pending_search");
            }
            (Some((_, sw)), None) => {
                return (sw.overlay, Some(sw), "step3_zorder_start_fallback");
            }
            _ => {}
        }
    }

    (ActiveShellOverlay::None, None, "none")
}

struct OcclusionScanCtx<'a> {
    our_pid: u32,
    shell_hwnd: HWND,
    desktop_hwnd: HWND,
    fg_hwnd: HWND,
    fg_root_owner: HWND,
    fg_pid: u32,
    fg_exe_path: Option<String>,
    fg_is_shell_overlay_host: bool,
    launcher_visible: Option<bool>,
    pending_kind_hint: Option<ShellOverlayKind>,
    targets: &'a [MonitorOcclusionTarget],
    z_index: usize,
    task_view_overlay: Option<ShellOverlayWindowInfo>,
    first_start_window: Option<(usize, ShellOverlayWindowInfo)>,
    first_start_is_uncloaked: bool,
    first_search_window: Option<(usize, ShellOverlayWindowInfo)>,
    first_input_switcher: Option<ShellOverlayWindowInfo>,
    occluded: Vec<Option<OccludingWindowInfo>>,
}

unsafe extern "system" fn occlusion_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut OcclusionScanCtx<'_>);
    if ctx.task_view_overlay.is_some() {
        return BOOL(0);
    }
    if hwnd.is_invalid() || hwnd == ctx.shell_hwnd || hwnd == ctx.desktop_hwnd {
        return BOOL(1);
    }
    if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
        return BOOL(1);
    }
    let pid = window_process_id(hwnd);
    if pid == 0 || pid == ctx.our_pid {
        return BOOL(1);
    }

    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
    if (style & WS_CHILD.0) != 0 {
        return BOOL(1);
    }

    let class_name = window_class_name(hwnd);
    // Explicitly ignore native Windows taskbars and overflow donor windows before any DWM/OpenProcess probes.
    if crate::win32::failsafe::is_native_taskbar_class(&class_name)
        || is_tray_overflow_class(&class_name)
    {
        return BOOL(1);
    }

    let cur_z = ctx.z_index;
    ctx.z_index = ctx.z_index.saturating_add(1);

    let is_classic_start = is_classic_start_class(&class_name);
    let is_control_center = is_control_center_class(&class_name);
    let is_input_switcher = is_input_switcher_class(&class_name);

    // Inspect Start / Search / QuickSettings / NotificationCenter / InputSwitcher
    // BEFORE filtering layered/transparent chrome, and never treat them as regular occluders.
    let matches_fg_overlay = ctx.fg_is_shell_overlay_host
        && (hwnd == ctx.fg_hwnd || hwnd == ctx.fg_root_owner || pid == ctx.fg_pid);
    if matches_fg_overlay
        || is_classic_start
        || is_control_center
        || is_input_switcher
        || is_candidate_shell_overlay_class(&class_name)
    {
        let owned_exe = if matches_fg_overlay {
            None
        } else {
            process_image_path(pid)
        };
        let exe_opt = if matches_fg_overlay {
            ctx.fg_exe_path.as_deref()
        } else {
            owned_exe.as_deref()
        };
        let is_input_switcher_win = is_input_switcher && is_input_switcher_host_exe(exe_opt);
        let is_shell_host = is_shell_overlay_host_exe(exe_opt)
            || is_classic_start
            || is_control_center
            || is_input_switcher_win;

        if is_shell_host {
            let cloaked = is_window_cloaked(hwnd);
            let win_rect = overlay_window_bounds(hwnd).unwrap_or_else(|| RectPx::new(0, 0, 0, 0));
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let hmon_raw = hmon.0 as isize;
            let title = window_title(hwnd);
            let maybe_kind = classify_shell_overlay_by_exe_class_title(
                exe_opt,
                &class_name,
                &title,
                ctx.pending_kind_hint,
            );
            let process_name = exe_file_name(exe_opt).unwrap_or("").to_string();
            match maybe_kind {
                Some(ShellOverlayKind::InputSwitcher) => {
                    let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
                    let is_dismiss = is_input_switcher_dismiss_class(&class_name);
                    let visible = IsWindowVisible(hwnd).as_bool();
                    let transparent = (ex_style & WS_EX_TRANSPARENT.0) != 0;
                    let invisible_layered = !is_dismiss && is_invisible_layered(hwnd, ex_style);
                    debug!(
                        hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                        class = %class_name,
                        process = %process_name,
                        rect = ?win_rect,
                        visible,
                        cloaked,
                        hmonitor = hmon_raw,
                        "EnumWindows matched InputSwitcher candidate"
                    );
                    if visible
                        && !cloaked
                        && !transparent
                        && !invisible_layered
                        && win_rect.width() > 16
                        && win_rect.height() > 16
                    {
                        let fg_hmon = if !ctx.fg_hwnd.is_invalid() {
                            MonitorFromWindow(ctx.fg_hwnd, MONITOR_DEFAULTTONEAREST).0 as isize
                        } else {
                            0
                        };
                        let primary_hmon = ctx.targets.first().map(|t| t.hmonitor_raw).unwrap_or(0);
                        let resolved_hmon = resolve_input_switcher_monitor(
                            hmon_raw,
                            fg_hmon,
                            primary_hmon,
                        );
                        let replace = ctx.first_input_switcher.as_ref().is_none_or(|prev| {
                            !is_dismiss && is_input_switcher_dismiss_class(&prev.class_name)
                        });
                        if replace {
                            ctx.first_input_switcher = Some(ShellOverlayWindowInfo {
                                overlay: ActiveShellOverlay::InputSwitcher {
                                    hmonitor_raw: resolved_hmon,
                                },
                                hwnd_raw: hwnd.0 as isize,
                                process_name,
                                class_name,
                                title,
                                rect: win_rect,
                            });
                        }
                    }
                }
                Some(ShellOverlayKind::Start) => {
                    let cloaked_ok = !cloaked || ctx.launcher_visible == Some(true);
                    let replace = ctx.first_start_window.is_none()
                        || (!cloaked
                            && !ctx.first_start_is_uncloaked
                            && class_name == "Windows.UI.Core.CoreWindow");
                    if replace && cloaked_ok && is_large_overlay_rect(win_rect) {
                        ctx.first_start_is_uncloaked = !cloaked;
                        ctx.first_start_window = Some((
                            cur_z,
                            ShellOverlayWindowInfo {
                                overlay: ActiveShellOverlay::Start {
                                    hmonitor_raw: hmon_raw,
                                },
                                hwnd_raw: hwnd.0 as isize,
                                process_name,
                                class_name,
                                title,
                                rect: win_rect,
                            },
                        ));
                    }
                }
                Some(ShellOverlayKind::Search) if ctx.first_search_window.is_none() => {
                    if !cloaked && is_large_overlay_rect(win_rect) {
                        ctx.first_search_window = Some((
                            cur_z,
                            ShellOverlayWindowInfo {
                                overlay: ActiveShellOverlay::Search {
                                    hmonitor_raw: hmon_raw,
                                },
                                hwnd_raw: hwnd.0 as isize,
                                process_name,
                                class_name,
                                title,
                                rect: win_rect,
                            },
                        ));
                    }
                }
                _ => {}
            }
            return BOOL(1);
        }
    }

    let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    if is_invisible_layered(hwnd, ex_style) {
        return BOOL(1);
    }

    if is_task_view_class(&class_name) {
        if !is_window_cloaked(hwnd) {
            if let Some(win_rect) = extended_frame_bounds(hwnd) {
                let exe_path = process_image_path(pid);
                let title = window_title(hwnd);
                let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let win_mon = hmon.0 as isize;
                let matches_target = ctx
                    .targets
                    .iter()
                    .find(|t| t.hmonitor_raw == win_mon)
                    .is_some_and(|t| {
                        is_task_view_candidate(
                            &class_name,
                            &title,
                            exe_path.as_deref(),
                            win_rect,
                            t.bounds,
                            t.work_area,
                        )
                    })
                    || ctx.targets.iter().any(|t| {
                        is_task_view_candidate(
                            &class_name,
                            &title,
                            exe_path.as_deref(),
                            win_rect,
                            t.bounds,
                            t.work_area,
                        )
                    })
                    || monitor_bounds_and_work(hmon).is_some_and(|(bounds, work_area)| {
                        is_task_view_candidate(
                            &class_name,
                            &title,
                            exe_path.as_deref(),
                            win_rect,
                            bounds,
                            work_area,
                        )
                    });
                if matches_target {
                    let process_name = exe_file_name(exe_path.as_deref())
                        .unwrap_or("explorer.exe")
                        .to_string();
                    ctx.task_view_overlay = Some(ShellOverlayWindowInfo {
                        overlay: ActiveShellOverlay::TaskView,
                        hwnd_raw: hwnd.0 as isize,
                        process_name,
                        class_name,
                        title,
                        rect: win_rect,
                    });
                    ctx.occluded.fill(None);
                    return BOOL(0);
                }
            }
        }
        return BOOL(1);
    }

    // Keep scanning above for Task View (and Start/Search) even if every monitor already has a regular occluder.
    if ctx.occluded.iter().all(Option::is_some) {
        return BOOL(1);
    }

    let is_app = (ex_style & WS_EX_APPWINDOW.0) != 0;
    if ((ex_style & WS_EX_TOOLWINDOW.0) != 0 || (ex_style & WS_EX_NOACTIVATE.0) != 0) && !is_app {
        return BOOL(1);
    }

    if IGNORED_OCCLUSION_CLASSES.contains(&class_name.as_str()) {
        return BOOL(1);
    }
    if is_window_cloaked(hwnd) {
        return BOOL(1);
    }

    let title = window_title(hwnd);
    if class_name == "ApplicationFrameWindow"
        && title.trim().is_empty()
        && !has_non_host_child(hwnd, pid)
    {
        return BOOL(1);
    }

    let Some(win_rect) = extended_frame_bounds(hwnd) else {
        return BOOL(1);
    };
    let is_zoomed = IsZoomed(hwnd).as_bool();
    let win_mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize;

    let matches_any_unoccluded = ctx.targets.iter().enumerate().any(|(idx, target)| {
        ctx.occluded[idx].is_none()
            && does_window_occlude_monitor(win_rect, is_zoomed, win_mon, target)
    });
    if !matches_any_unoccluded {
        return BOOL(1);
    }

    // Guarantee background non-foreground Start/Search host windows of any class are excluded.
    let exe_path = process_image_path(pid);
    if is_shell_overlay_host_exe(exe_path.as_deref()) {
        return BOOL(1);
    }

    for (idx, target) in ctx.targets.iter().enumerate() {
        if ctx.occluded[idx].is_none()
            && does_window_occlude_monitor(win_rect, is_zoomed, win_mon, target)
        {
            let info = OccludingWindowInfo {
                hwnd_raw: hwnd.0 as isize,
                class_name: class_name.clone(),
                title: title.clone(),
                rect: win_rect,
                is_zoomed,
            };
            ctx.occluded[idx] = Some(info);
        }
    }

    BOOL(1)
}

/// Evaluates occlusion state for all monitors in a single `EnumWindows` pass, overriding
/// per-monitor occlusion to `None` for monitors covered by an active Windows 11 shell overlay
/// (`Start`, `Search`, or `TaskView`).
pub fn evaluate_monitors_occlusion(targets: &[MonitorOcclusionTarget]) -> OcclusionEvaluation {
    evaluate_monitors_occlusion_with_hints(targets, None, 0)
}

/// Evaluates occlusion state using `EnumWindows`, direct `GetForegroundWindow()` probing,
/// `FindWindowExW` fallback discovery, and the official `IAppVisibility` launcher state hint.
pub fn evaluate_monitors_occlusion_with_hints(
    targets: &[MonitorOcclusionTarget],
    launcher_visible: Option<bool>,
    fallback_start_hmonitor_raw: isize,
) -> OcclusionEvaluation {
    evaluate_monitors_occlusion_with_hints_and_pending(
        targets,
        launcher_visible,
        fallback_start_hmonitor_raw,
        None,
    )
}

/// Extends `evaluate_monitors_occlusion_with_hints` with an optional pending overlay kind hint
/// to disambiguate localized `ShellExperienceHost` titles during `Win+A` / `Win+N` launches.
pub fn evaluate_monitors_occlusion_with_hints_and_pending(
    targets: &[MonitorOcclusionTarget],
    launcher_visible: Option<bool>,
    fallback_start_hmonitor_raw: isize,
    pending_kind_hint: Option<ShellOverlayKind>,
) -> OcclusionEvaluation {
    if targets.is_empty() {
        return OcclusionEvaluation {
            active_overlay: ActiveShellOverlay::None,
            overlay_info: None,
            per_monitor: Vec::new(),
            fullscreen_monitors: Vec::new(),
        };
    }

    let fg_hwnd = unsafe { GetForegroundWindow() };
    let fg_pid = if fg_hwnd.is_invalid() {
        0
    } else {
        window_process_id(fg_hwnd)
    };
    let fg_root_owner = if fg_hwnd.is_invalid() {
        HWND::default()
    } else {
        let root = unsafe { GetAncestor(fg_hwnd, GA_ROOTOWNER) };
        if !root.is_invalid() {
            root
        } else {
            fg_hwnd
        }
    };
    let fg_exe_path = if fg_pid != 0 {
        process_image_path(fg_pid)
    } else {
        None
    };
    let fg_is_shell_overlay_host = is_shell_overlay_host_exe(fg_exe_path.as_deref());
    let fg_is_start_process = is_start_overlay_exe(fg_exe_path.as_deref());
    let fg_is_search_process = is_search_overlay_exe(fg_exe_path.as_deref());
    let fg_process_name = exe_file_name(fg_exe_path.as_deref())
        .unwrap_or("")
        .to_string();

    let mut ctx = OcclusionScanCtx {
        our_pid: unsafe { GetCurrentProcessId() },
        shell_hwnd: unsafe { GetShellWindow() },
        desktop_hwnd: unsafe { GetDesktopWindow() },
        fg_hwnd,
        fg_root_owner,
        fg_pid,
        fg_exe_path,
        fg_is_shell_overlay_host,
        launcher_visible,
        pending_kind_hint,
        targets,
        z_index: 0,
        task_view_overlay: None,
        first_start_window: None,
        first_start_is_uncloaked: false,
        first_search_window: None,
        first_input_switcher: None,
        occluded: vec![None; targets.len()],
    };
    let ptr = (&mut ctx as *mut OcclusionScanCtx<'_>) as isize;
    unsafe {
        let _ = EnumWindows(Some(occlusion_enum_proc), LPARAM(ptr));
    }

    let (active_overlay, overlay_info) = if let Some(tv) = ctx.task_view_overlay {
        (ActiveShellOverlay::TaskView, Some(tv))
    } else {
        // Step 1 probe: direct GetForegroundWindow() (and GA_ROOTOWNER) inspection,
        // catching StartMenuExperienceHost / SearchHost / ShellHost / ShellExperienceHost
        // even in immersive Z-order bands skipped by EnumWindows.
        let mut fg_info =
            probe_foreground_shell_overlay_with_hint(launcher_visible, pending_kind_hint);

        let mut start_candidate = ctx.first_start_window;
        if start_candidate.is_none()
            && (launcher_visible == Some(true)
                || fg_is_start_process
                || (fg_is_search_process && launcher_visible != Some(false))
                || fg_info.as_ref().is_some_and(|i| i.overlay.kind() == Some(ShellOverlayKind::Start))
                || pending_kind_hint == Some(ShellOverlayKind::Start))
        {
            if let Some(found) = find_shell_overlay_window(ShellOverlayKind::Start, launcher_visible)
            {
                start_candidate = Some((usize::MAX, found));
            }
        }

        let start_win_for_log = start_candidate
            .as_ref()
            .map(|(z, i)| (*z, format!("0x{:X}", i.hwnd_raw), i.rect));
        let search_win_for_log = ctx
            .first_search_window
            .as_ref()
            .map(|(z, i)| (*z, format!("0x{:X}", i.hwnd_raw), i.rect));

        // Step 1 guarantee: if GetForegroundWindow() belongs to StartMenuExperienceHost.exe
        // (and launcher is not explicitly closed), ALWAYS resolve to ActiveShellOverlay::Start
        // even if the foreground proxy HWND is momentarily small/cloaked.
        if fg_info.is_none() && fg_is_start_process && launcher_visible != Some(false) {
            if let Some((_, ref sw)) = start_candidate {
                fg_info = Some(sw.clone());
            } else if !fg_hwnd.is_invalid() {
                let hmon_raw =
                    unsafe { MonitorFromWindow(fg_hwnd, MONITOR_DEFAULTTONEAREST).0 as isize };
                let rect = overlay_window_bounds(fg_hwnd)
                    .unwrap_or_else(|| RectPx::new(0, 0, 0, 0));
                fg_info = Some(ShellOverlayWindowInfo {
                    overlay: ActiveShellOverlay::Start {
                        hmonitor_raw: hmon_raw,
                    },
                    hwnd_raw: fg_hwnd.0 as isize,
                    process_name: fg_process_name.clone(),
                    class_name: window_class_name(fg_hwnd),
                    title: window_title(fg_hwnd),
                    rect,
                });
            }
        }

        let mut input_switcher = ctx.first_input_switcher;
        if input_switcher.is_none() && launcher_visible != Some(true) {
            input_switcher = find_shell_overlay_window(ShellOverlayKind::InputSwitcher, launcher_visible);
        }

        let (mut chosen_overlay, mut chosen_info, mut reason) =
            select_shell_overlay_deterministic(
                fg_info,
                fg_is_search_process,
                launcher_visible,
                fallback_start_hmonitor_raw,
                start_candidate,
                ctx.first_search_window,
                pending_kind_hint,
            );

        if !chosen_overlay.is_active() {
            if let Some(sw) = input_switcher {
                chosen_overlay = sw.overlay;
                chosen_info = Some(sw);
                reason = "step3_input_switcher";
            }
        }

        if fg_is_shell_overlay_host
            || launcher_visible == Some(true)
            || start_win_for_log.is_some()
            || search_win_for_log.is_some()
            || chosen_overlay.is_active()
        {
            debug!(
                fg_process = %fg_process_name,
                fg_hwnd = format_args!("0x{:X}", fg_hwnd.0 as isize),
                launcher_visible = ?launcher_visible,
                start_win = ?start_win_for_log,
                search_win = ?search_win_for_log,
                chosen = ?chosen_overlay,
                reason,
                "Resolved shell overlay Start vs Search priority"
            );
        }

        (chosen_overlay, chosen_info)
    };

    let detected_fs = detect_foreground_fullscreen_monitor();
    let mut fullscreen_monitors: Vec<Option<FullscreenMonitorInfo>> = vec![None; targets.len()];

    for (idx, target) in targets.iter().enumerate() {
        if active_overlay.applies_to_monitor(target.hmonitor_raw) {
            ctx.occluded[idx] = None;
        }
        if let Some(ref fs) = detected_fs {
            if fs.hmonitor_raw == target.hmonitor_raw
                && !does_overlay_bypass_fullscreen(active_overlay, target.hmonitor_raw)
            {
                fullscreen_monitors[idx] = Some(fs.clone());
            }
        }
    }

    OcclusionEvaluation {
        active_overlay,
        overlay_info,
        per_monitor: ctx.occluded,
        fullscreen_monitors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ShynessConfig;
    use crate::shyness::{ShynessAction, ShynessEvent, ShynessState, ShynessStateMachine};

    fn primary_target() -> MonitorOcclusionTarget {
        MonitorOcclusionTarget {
            hmonitor_raw: 1,
            bounds: RectPx::new(0, 0, 1920, 1080),
            work_area: RectPx::new(0, 0, 1920, 1032),
            taskbar_zone: RectPx::new(0, 1026, 1920, 1080),
        }
    }

    fn secondary_target() -> MonitorOcclusionTarget {
        MonitorOcclusionTarget {
            hmonitor_raw: 2,
            bounds: RectPx::new(1920, 0, 3840, 1080),
            work_area: RectPx::new(1920, 0, 3840, 1032),
            taskbar_zone: RectPx::new(1920, 1026, 3840, 1080),
        }
    }

    fn test_shyness_cfg() -> ShynessConfig {
        ShynessConfig {
            enabled: true,
            show_delay_ms: 120,
            hide_delay_ms: 350,
            animation_ms: 160,
            trigger_height_px: 2,
        }
    }

    #[test]
    fn occlusion_geometry_cases() {
        let p = primary_target();
        let s = secondary_target();

        // Normal window well above taskbar zone.
        assert!(!does_window_occlude_monitor(
            RectPx::new(100, 100, 1000, 800),
            false,
            1,
            &p
        ));

        // Window touching top edge only does not intersect.
        assert!(!does_window_occlude_monitor(
            RectPx::new(100, 100, 1000, 1026),
            false,
            1,
            &p
        ));

        // Window overlapping taskbar zone by 1 px occludes.
        assert!(does_window_occlude_monitor(
            RectPx::new(100, 100, 1000, 1027),
            false,
            1,
            &p
        ));

        // Maximized window occludes its own monitor only.
        assert!(does_window_occlude_monitor(
            RectPx::new(0, 0, 1920, 1000),
            true,
            1,
            &p
        ));
        assert!(!does_window_occlude_monitor(
            RectPx::new(0, 0, 1920, 1000),
            true,
            1,
            &s
        ));

        // Fullscreen window on secondary monitor must not occlude primary monitor.
        let sec_fullscreen = RectPx::new(1920, 0, 3840, 1080);
        assert!(does_window_occlude_monitor(sec_fullscreen, false, 2, &s));
        assert!(!does_window_occlude_monitor(sec_fullscreen, false, 2, &p));

        // Zero-size window never occludes.
        assert!(!does_window_occlude_monitor(
            RectPx::new(0, 1050, 0, 1080),
            false,
            1,
            &p
        ));
    }

    #[test]
    fn task_view_detection_handles_win11_classes_and_rejects_alt_tab() {
        let p = primary_target();
        let explorer = Some(r"C:\Windows\explorer.exe");

        // Classic MultitaskingViewFrame covering the full monitor.
        assert!(is_task_view_candidate(
            "MultitaskingViewFrame",
            "",
            None,
            p.bounds,
            p.bounds,
            p.work_area
        ));

        // Win11 XamlExplorerHostIslandWindow variants (empty, EN, RU, and bottom strip reserved).
        assert!(is_task_view_candidate(
            "XamlExplorerHostIslandWindow",
            "",
            explorer,
            p.bounds,
            p.bounds,
            p.work_area
        ));
        assert!(is_task_view_candidate(
            "XamlExplorerHostIslandWindow",
            "Task View",
            explorer,
            p.work_area,
            p.bounds,
            p.work_area
        ));
        assert!(is_task_view_candidate(
            "XamlExplorerHostIslandWindow",
            "Представление задач",
            Some("C:/Windows/Explorer.EXE"),
            RectPx::new(0, 0, 1920, 1012),
            p.bounds,
            p.bounds
        ));

        // Explorer-hosted CoreWindow covering the monitor.
        assert!(is_task_view_candidate(
            "Windows.UI.Core.CoreWindow",
            "Task View",
            explorer,
            p.bounds,
            p.bounds,
            p.work_area
        ));
        // Non-explorer CoreWindow (e.g. UWP app) must NOT trigger Task View.
        assert!(!is_task_view_candidate(
            "Windows.UI.Core.CoreWindow",
            "Task View",
            Some(r"C:\Windows\System32\ApplicationFrameHost.exe"),
            p.bounds,
            p.bounds,
            p.work_area
        ));

        // Compact Alt+Tab switcher must NOT trigger Task View.
        assert!(!is_task_view_candidate(
            "MultitaskingViewFrame",
            "",
            explorer,
            RectPx::new(560, 340, 1360, 740),
            p.bounds,
            p.work_area
        ));
        assert!(!is_task_view_candidate(
            "XamlExplorerHostIslandWindow",
            "",
            explorer,
            RectPx::new(400, 300, 1520, 780),
            p.bounds,
            p.work_area
        ));

        // Even fullscreen Alt+Tab titles must be rejected.
        assert!(!is_task_view_candidate(
            "MultitaskingViewFrame",
            "Task Switching",
            explorer,
            p.bounds,
            p.bounds,
            p.work_area
        ));
        assert!(!is_task_view_candidate(
            "XamlExplorerHostIslandWindow",
            "Переключение задач",
            explorer,
            p.bounds,
            p.bounds,
            p.work_area
        ));

        // Normal app window merely titled "Task View" must be ignored.
        assert!(!is_task_view_candidate(
            "Chrome_WidgetWin_1",
            "Task View",
            Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            p.bounds,
            p.bounds,
            p.work_area
        ));
    }

    #[test]
    fn task_view_overrides_maximized_occlusion_and_restores_on_close() {
        let targets = [primary_target(), secondary_target()];
        let maximized = WindowSnapshot {
            hwnd_raw: 0x100,
            class_name: "Chrome_WidgetWin_1".to_string(),
            title: "Docs".to_string(),
            exe_path: Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string()),
            rect: RectPx::new(0, 0, 1920, 1032),
            is_zoomed: true,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: true,
        };
        let task_view = WindowSnapshot {
            hwnd_raw: 0x200,
            class_name: "XamlExplorerHostIslandWindow".to_string(),
            title: "Представление задач".to_string(),
            exe_path: Some(r"C:\Windows\explorer.exe".to_string()),
            rect: RectPx::new(0, 0, 1920, 1020),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: true,
            is_foreground: false,
        };
        let alt_tab = WindowSnapshot {
            hwnd_raw: 0x300,
            class_name: "XamlExplorerHostIslandWindow".to_string(),
            title: "Task Switching".to_string(),
            exe_path: Some(r"C:\Windows\explorer.exe".to_string()),
            rect: RectPx::new(560, 340, 1360, 740),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: true,
            is_foreground: false,
        };

        let mut fsm = ShynessStateMachine::new(test_shyness_cfg());

        // 1. Maximized window alone hides the taskbar.
        let eval_max = resolve_monitors_occlusion(&targets, std::slice::from_ref(&maximized));
        assert_eq!(eval_max.active_overlay, ActiveShellOverlay::None);
        assert!(eval_max.overlay_info.is_none());
        assert!(eval_max.per_monitor[0].is_some());
        assert!(eval_max.per_monitor[1].is_none());
        fsm.handle_event(ShynessEvent::OcclusionChanged(eval_max.per_monitor[0].is_some()));
        fsm.handle_event(ShynessEvent::TimerTick);
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Hidden);

        // 2. Maximized window + open Task View (in either Z-order) keeps every monitor visible.
        for order in [
            vec![task_view.clone(), maximized.clone()],
            vec![maximized.clone(), task_view.clone()],
        ] {
            let eval_tv = resolve_monitors_occlusion(&targets, &order);
            assert_eq!(eval_tv.active_overlay, ActiveShellOverlay::TaskView);
            assert_eq!(
                eval_tv.overlay_info.as_ref().map(|t| t.hwnd_raw),
                Some(task_view.hwnd_raw)
            );
            assert_eq!(eval_tv.per_monitor, vec![None, None]);
        }
        let eval_tv = resolve_monitors_occlusion(&targets, &[maximized.clone(), task_view]);
        fsm.handle_event(ShynessEvent::OcclusionChanged(eval_tv.per_monitor[0].is_some()));
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Visible);
        assert!(!fsm.is_occluded());

        // 3. Closing Task View immediately re-applies the maximized window's occlusion.
        let eval_after_close =
            resolve_monitors_occlusion(&targets, std::slice::from_ref(&maximized));
        assert_eq!(eval_after_close.active_overlay, ActiveShellOverlay::None);
        assert!(eval_after_close.overlay_info.is_none());
        assert!(eval_after_close.per_monitor[0].is_some());
        fsm.handle_event(ShynessEvent::OcclusionChanged(
            eval_after_close.per_monitor[0].is_some(),
        ));
        assert!(fsm.is_occluded());
        fsm.handle_event(ShynessEvent::TimerTick);
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Hidden);

        // 4. Compact Alt+Tab alongside the maximized window keeps normal occlusion active.
        let eval_alt_tab = resolve_monitors_occlusion(&targets, &[alt_tab, maximized]);
        assert_eq!(eval_alt_tab.active_overlay, ActiveShellOverlay::None);
        assert!(eval_alt_tab.overlay_info.is_none());
        assert!(eval_alt_tab.per_monitor[0].is_some());
    }

    #[test]
    fn shell_overlay_exe_and_candidate_detection_filters_background_and_small_windows() {
        let start_exe = r"C:\Windows\SystemApps\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\StartMenuExperienceHost.exe";
        let search_exe = r"C:\Windows\SystemApps\MicrosoftWindows.Client.CBS_cw5n1h2txyewy\SearchHost.exe";
        let search_app_exe = r"C:\Windows\SystemApps\Microsoft.Windows.Search_cw5n1h2txyewy\SearchApp.exe";

        assert!(is_start_overlay_exe(Some(start_exe)));
        assert!(is_start_overlay_exe(Some("c:/windows/startmenuexperiencehost.EXE")));
        assert!(!is_start_overlay_exe(Some(search_exe)));
        assert!(!is_start_overlay_exe(Some(r"C:\Windows\explorer.exe")));

        assert!(is_search_overlay_exe(Some(search_exe)));
        assert!(is_search_overlay_exe(Some(search_app_exe)));
        assert!(is_search_overlay_exe(Some("C:/Windows/searchapp.EXE")));
        assert!(!is_search_overlay_exe(Some(start_exe)));
        assert!(!is_search_overlay_exe(Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe")));

        assert!(is_shell_overlay_host_exe(Some(start_exe)));
        assert!(is_shell_overlay_host_exe(Some(search_exe)));
        assert!(is_shell_overlay_host_exe(Some(search_app_exe)));
        assert!(!is_shell_overlay_host_exe(Some(r"C:\Windows\explorer.exe")));
        assert!(!is_shell_overlay_host_exe(Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe")));

        let large_rect = RectPx::new(640, 300, 1280, 1026);
        let boundary_rect = RectPx::new(0, 0, SHELL_OVERLAY_MIN_SIZE_PX, SHELL_OVERLAY_MIN_SIZE_PX);

        // Requires foreground process AND strictly larger than 100x100.
        assert_eq!(
            classify_start_or_search_candidate(Some(start_exe), large_rect, 1, true),
            Some(ActiveShellOverlay::Start { hmonitor_raw: 1 })
        );
        assert_eq!(
            classify_start_or_search_candidate(Some(search_exe), large_rect, 2, true),
            Some(ActiveShellOverlay::Search { hmonitor_raw: 2 })
        );
        assert_eq!(
            classify_start_or_search_candidate(Some(search_app_exe), large_rect, 1, true),
            Some(ActiveShellOverlay::Search { hmonitor_raw: 1 })
        );
        assert_eq!(
            classify_start_or_search_candidate(Some(start_exe), large_rect, 1, false),
            None
        );
        assert_eq!(
            classify_start_or_search_candidate(Some(search_exe), boundary_rect, 1, true),
            None
        );

        let targets = [primary_target(), secondary_target()];

        // Background visible/uncloaked Start & Search windows with non-ignored classes must
        // neither trigger ActiveShellOverlay nor count as regular occluders.
        let bg_start = WindowSnapshot {
            hwnd_raw: 0x401,
            class_name: "NonIgnoredCustomStartClass".to_string(),
            title: "Start".to_string(),
            exe_path: Some(start_exe.to_string()),
            rect: RectPx::new(0, 0, 1920, 1080),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: false,
        };
        let bg_search = WindowSnapshot {
            hwnd_raw: 0x402,
            class_name: "NonIgnoredCustomSearchClass".to_string(),
            title: "Search".to_string(),
            exe_path: Some(search_exe.to_string()),
            rect: RectPx::new(1920, 0, 3840, 1080),
            is_zoomed: false,
            monitor_raw: 2,
            is_tool_or_noactivate: false,
            is_foreground: false,
        };
        let eval_bg = resolve_monitors_occlusion(&targets, &[bg_start, bg_search]);
        assert_eq!(eval_bg.active_overlay, ActiveShellOverlay::None);
        assert!(eval_bg.overlay_info.is_none());
        assert_eq!(eval_bg.per_monitor, vec![None, None]);

        // Small foreground popup paired with a large window of the same Start process resolves Start.
        let small_fg_popup = WindowSnapshot {
            hwnd_raw: 0x501,
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: "".to_string(),
            exe_path: Some(start_exe.to_string()),
            rect: RectPx::new(100, 100, 180, 160), // 80x60
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: true,
        };
        let large_start = WindowSnapshot {
            hwnd_raw: 0x502,
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: "Пуск".to_string(),
            exe_path: Some(start_exe.to_string()),
            rect: RectPx::new(640, 300, 1280, 1026), // 640x726
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: false,
        };
        let eval_start = resolve_monitors_occlusion(&targets, &[small_fg_popup, large_start]);
        assert_eq!(
            eval_start.active_overlay,
            ActiveShellOverlay::Start { hmonitor_raw: 1 }
        );
        assert_eq!(
            eval_start.overlay_info.as_ref().map(|i| i.hwnd_raw),
            Some(0x502)
        );
        assert_eq!(eval_start.per_monitor, vec![None, None]);
    }

    #[test]
    fn start_and_search_wake_shyness_from_hidden_peeking_hiding_per_monitor_and_rehide_on_close() {
        let targets = [primary_target(), secondary_target()];
        let start_exe = r"C:\Windows\SystemApps\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\StartMenuExperienceHost.exe";
        let search_exe = r"C:\Windows\SystemApps\MicrosoftWindows.Client.CBS_cw5n1h2txyewy\SearchHost.exe";

        let max_primary = WindowSnapshot {
            hwnd_raw: 0x101,
            class_name: "Chrome_WidgetWin_1".to_string(),
            title: "Primary".to_string(),
            exe_path: Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string()),
            rect: RectPx::new(0, 0, 1920, 1032),
            is_zoomed: true,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: true,
        };
        let max_secondary = WindowSnapshot {
            hwnd_raw: 0x102,
            class_name: "Chrome_WidgetWin_1".to_string(),
            title: "Secondary".to_string(),
            exe_path: Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string()),
            rect: RectPx::new(1920, 0, 3840, 1032),
            is_zoomed: true,
            monitor_raw: 2,
            is_tool_or_noactivate: false,
            is_foreground: false,
        };

        let mut fsm1 = ShynessStateMachine::new(test_shyness_cfg());
        let mut fsm2 = ShynessStateMachine::new(test_shyness_cfg());

        // 1. Both monitors occluded -> both reach Hidden.
        let eval_max =
            resolve_monitors_occlusion(&targets, &[max_primary.clone(), max_secondary.clone()]);
        assert_eq!(eval_max.active_overlay, ActiveShellOverlay::None);
        assert!(eval_max.per_monitor[0].is_some());
        assert!(eval_max.per_monitor[1].is_some());
        for fsm in [&mut fsm1, &mut fsm2] {
            fsm.handle_event(ShynessEvent::OcclusionChanged(true));
            fsm.handle_event(ShynessEvent::TimerTick);
            fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
            assert_eq!(fsm.state(), ShynessState::Hidden);
        }

        // 2. Start opens on Monitor 1 -> Monitor 1 wakes immediately (no show_delay), Monitor 2 stays Hidden.
        let start_win = WindowSnapshot {
            hwnd_raw: 0x201,
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: "Start".to_string(),
            exe_path: Some(start_exe.to_string()),
            rect: RectPx::new(640, 300, 1280, 1026),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: true,
            is_foreground: true,
        };
        let eval_start = resolve_monitors_occlusion(
            &targets,
            &[start_win, max_primary.clone(), max_secondary.clone()],
        );
        assert_eq!(
            eval_start.active_overlay,
            ActiveShellOverlay::Start { hmonitor_raw: 1 }
        );
        assert!(eval_start.per_monitor[0].is_none());
        assert!(eval_start.per_monitor[1].is_some());

        let wake1 = fsm1.handle_event(ShynessEvent::OcclusionChanged(
            eval_start.per_monitor[0].is_some(),
        ));
        assert!(wake1.contains(&ShynessAction::SetTriggerWindowActive(false)));
        assert!(wake1.contains(&ShynessAction::StartSlideAnimation { to_hidden: false }));
        assert!(!wake1
            .iter()
            .any(|a| matches!(a, ShynessAction::ArmShowDelayTimer { .. })));
        assert_eq!(fsm1.state(), ShynessState::Showing);
        fsm1.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm1.state(), ShynessState::Visible);

        let stay2 = fsm2.handle_event(ShynessEvent::OcclusionChanged(
            eval_start.per_monitor[1].is_some(),
        ));
        assert!(stay2.is_empty());
        assert_eq!(fsm2.state(), ShynessState::Hidden);

        // 3. Closing Start re-applies occlusion on Monitor 1 -> hide delay -> Hiding -> Hidden.
        let eval_after_start =
            resolve_monitors_occlusion(&targets, &[max_primary.clone(), max_secondary.clone()]);
        assert_eq!(eval_after_start.active_overlay, ActiveShellOverlay::None);
        assert!(eval_after_start.per_monitor[0].is_some());
        let rehide_acts = fsm1.handle_event(ShynessEvent::OcclusionChanged(true));
        assert_eq!(
            rehide_acts,
            vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]
        );
        fsm1.handle_event(ShynessEvent::TimerTick);
        fsm1.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm1.state(), ShynessState::Hidden);

        // 4. Search on Monitor 2 wakes Monitor 2 immediately from Peeking (cancelling show_delay timer).
        let peek_acts = fsm2.handle_event(ShynessEvent::EdgeTriggerEnter);
        assert_eq!(
            peek_acts,
            vec![ShynessAction::ArmShowDelayTimer { delay_ms: 120 }]
        );
        assert_eq!(fsm2.state(), ShynessState::Peeking);

        let search_win = WindowSnapshot {
            hwnd_raw: 0x301,
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: "Search".to_string(),
            exe_path: Some(search_exe.to_string()),
            rect: RectPx::new(2560, 280, 3200, 1026),
            is_zoomed: false,
            monitor_raw: 2,
            is_tool_or_noactivate: true,
            is_foreground: true,
        };
        let eval_search = resolve_monitors_occlusion(
            &targets,
            &[search_win.clone(), max_primary.clone(), max_secondary.clone()],
        );
        assert_eq!(
            eval_search.active_overlay,
            ActiveShellOverlay::Search { hmonitor_raw: 2 }
        );
        assert!(eval_search.per_monitor[0].is_some());
        assert!(eval_search.per_monitor[1].is_none());

        let wake_peek = fsm2.handle_event(ShynessEvent::OcclusionChanged(false));
        assert!(wake_peek.contains(&ShynessAction::CancelDelayTimer));
        assert!(wake_peek.contains(&ShynessAction::SetTriggerWindowActive(false)));
        assert!(wake_peek.contains(&ShynessAction::StartSlideAnimation { to_hidden: false }));
        assert_eq!(fsm2.state(), ShynessState::Showing);
        fsm2.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm2.state(), ShynessState::Visible);

        // 5. Close Search, start Hiding on Monitor 2, then reopen Search mid-hide to verify smooth reversal.
        let eval_after_search = resolve_monitors_occlusion(&targets, &[max_primary, max_secondary]);
        assert_eq!(eval_after_search.active_overlay, ActiveShellOverlay::None);
        assert!(eval_after_search.per_monitor[1].is_some());
        fsm2.handle_event(ShynessEvent::OcclusionChanged(true));
        fsm2.handle_event(ShynessEvent::TimerTick);
        fsm2.handle_event(ShynessEvent::AnimationStep { dt_ms: 60.0 });
        assert_eq!(fsm2.state(), ShynessState::Hiding);
        let mid_progress = fsm2.visual_progress();
        assert!(mid_progress > 0.1 && mid_progress < 0.9);

        let wake_hiding = fsm2.handle_event(ShynessEvent::OcclusionChanged(false));
        assert_eq!(
            wake_hiding,
            vec![ShynessAction::StartSlideAnimation { to_hidden: false }]
        );
        assert_eq!(fsm2.state(), ShynessState::Showing);
        assert!((fsm2.visual_progress() - mid_progress).abs() < 1e-6);
        fsm2.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm2.state(), ShynessState::Visible);

        // Close Search -> returns to Hidden.
        fsm2.handle_event(ShynessEvent::OcclusionChanged(true));
        fsm2.handle_event(ShynessEvent::TimerTick);
        fsm2.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm2.state(), ShynessState::Hidden);
    }

    #[test]
    fn reposition_overlay_rect_primary_to_left_monitor() {
        let primary = RectPx::new(0, 0, 1920, 1080);
        let left_secondary = RectPx::new(-1920, 0, 0, 1080);
        let overlay = RectPx::new(640, 290, 1280, 1018); // 640x728 on primary
        let dst_bar_top = 1026;

        let moved = reposition_overlay_rect(overlay, primary, left_secondary, dst_bar_top);
        assert_eq!(moved.width(), 640);
        assert_eq!(moved.height(), 728);
        assert_eq!(moved.left, -1280);
        assert_eq!(moved.right, -640);
        // Start/Search align flush to dst_bar_top without duplicating the XAML 12-DIP margin.
        assert_eq!(moved.bottom, dst_bar_top);
        assert_eq!(moved.top, moved.bottom - 728);
        assert!(moved.left >= left_secondary.left && moved.right <= left_secondary.right);
        assert!(moved.top >= left_secondary.top && moved.bottom <= left_secondary.bottom);

        // Mandatory SWP flags always include SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE.
        let flags = shell_flyout_swp_flags();
        assert_ne!(flags.0 & SWP_NOSIZE.0, 0);
        assert_ne!(flags.0 & SWP_NOZORDER.0, 0);
        assert_ne!(flags.0 & SWP_NOACTIVATE.0, 0);
    }

    #[test]
    fn reposition_overlay_rect_mixed_resolutions_negative_y_and_clamping() {
        let primary = RectPx::new(0, 0, 1920, 1080);
        let tall_right = RectPx::new(1920, -360, 4480, 1080); // 2560x1440 with negative top
        let overlay = RectPx::new(640, 290, 1280, 1018); // 640x728

        let moved_tall = reposition_overlay_rect(overlay, primary, tall_right, 1020);
        assert_eq!(moved_tall.width(), 640);
        assert_eq!(moved_tall.height(), 728);
        assert_eq!(moved_tall.left, 1920 + (2560 - 640) / 2);
        assert_eq!(moved_tall.bottom, 1020);
        assert!(moved_tall.top >= tall_right.top && moved_tall.bottom <= tall_right.bottom);

        // Oversized 4K/1440p overlay moved onto a smaller 1280x720 display MUST preserve its
        // exact original dimensions (never shrinks resident UWP CoreWindow size!).
        let small_dst = RectPx::new(1920, 0, 3200, 720);
        let huge_overlay = RectPx::new(100, 0, 1700, 1200); // 1600x1200
        let preserved = reposition_overlay_rect(huge_overlay, primary, small_dst, 666);
        assert_eq!(preserved.width(), 1600);
        assert_eq!(preserved.height(), 1200);
        assert_eq!(preserved.left, small_dst.left);
        assert_eq!(preserved.top, small_dst.top - (720 - 666));

        // Out-of-bounds dst_bar_top_px falls back to preserving source bottom margin and size.
        let src_with_margin = RectPx::new(640, 300, 1280, 1030); // 640x730, bottom margin = 50px
        let fallback = reposition_overlay_rect(src_with_margin, primary, small_dst, 0);
        assert_eq!(fallback.width(), 640);
        assert_eq!(fallback.height(), 730);
        assert_eq!(fallback.top, 0);
        assert_eq!(fallback.bottom, 730);

        let small_overlay = RectPx::new(640, 500, 1280, 1030); // 640x530, bottom margin = 50px
        let fallback_small = reposition_overlay_rect(small_overlay, primary, small_dst, -10);
        assert_eq!(fallback_small.width(), 640);
        assert_eq!(fallback_small.height(), 530);
        assert_eq!(fallback_small.bottom, small_dst.bottom - 50);
        assert_eq!(fallback_small.top, fallback_small.bottom - 530);
        assert_eq!(fallback_small.left, 1920 + (1280 - 640) / 2);
    }

    #[test]
    fn launcher_visibility_wakes_hidden_shyness_immediately_and_rehides_on_close() {
        let targets = [primary_target(), secondary_target()];
        let start_exe = r"C:\Windows\SystemApps\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\StartMenuExperienceHost.exe";

        let max_primary = WindowSnapshot {
            hwnd_raw: 0x101,
            class_name: "Chrome_WidgetWin_1".to_string(),
            title: "Primary".to_string(),
            exe_path: Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string()),
            rect: RectPx::new(0, 0, 1920, 1032),
            is_zoomed: true,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: true,
        };
        let max_secondary = WindowSnapshot {
            hwnd_raw: 0x102,
            class_name: "Chrome_WidgetWin_1".to_string(),
            title: "Secondary".to_string(),
            exe_path: Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string()),
            rect: RectPx::new(1920, 0, 3840, 1032),
            is_zoomed: true,
            monitor_raw: 2,
            is_tool_or_noactivate: false,
            is_foreground: false,
        };

        let mut fsm1 = ShynessStateMachine::new(test_shyness_cfg());
        let mut fsm2 = ShynessStateMachine::new(test_shyness_cfg());
        for fsm in [&mut fsm1, &mut fsm2] {
            fsm.handle_event(ShynessEvent::OcclusionChanged(true));
            fsm.handle_event(ShynessEvent::TimerTick);
            fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
            assert_eq!(fsm.state(), ShynessState::Hidden);
        }

        // 1. LauncherVisibilityChange(true) arrives before StartMenuExperienceHost window is enumerated.
        let eval_early = resolve_monitors_occlusion_with_launcher(
            &targets,
            &[max_primary.clone(), max_secondary.clone()],
            true,
            0,
        );
        assert_eq!(
            eval_early.active_overlay,
            ActiveShellOverlay::Start { hmonitor_raw: 0 }
        );
        assert!(eval_early.per_monitor[0].is_none());
        assert!(eval_early.per_monitor[1].is_none());

        for fsm in [&mut fsm1, &mut fsm2] {
            let wake = fsm.handle_event(ShynessEvent::LockChanged(true));
            assert!(wake.contains(&ShynessAction::SetTriggerWindowActive(false)));
            assert!(wake.contains(&ShynessAction::StartSlideAnimation { to_hidden: false }));
            assert!(!wake
                .iter()
                .any(|a| matches!(a, ShynessAction::ArmShowDelayTimer { .. })));
            assert_eq!(fsm.state(), ShynessState::Showing);
            fsm.handle_event(ShynessEvent::OcclusionChanged(false));
            fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
            assert_eq!(fsm.state(), ShynessState::Visible);

            // Even if OcclusionChanged(true) arrives while locked, bar must remain Visible.
            assert!(fsm.handle_event(ShynessEvent::OcclusionChanged(true)).is_empty());
            assert_eq!(fsm.state(), ShynessState::Visible);
        }

        // 2. Fallback to a specific clicked monitor restricts the early Start wake to that monitor.
        let eval_specific = resolve_monitors_occlusion_with_launcher(
            &targets,
            &[max_primary.clone(), max_secondary.clone()],
            true,
            2,
        );
        assert_eq!(
            eval_specific.active_overlay,
            ActiveShellOverlay::Start { hmonitor_raw: 2 }
        );
        assert!(eval_specific.per_monitor[0].is_some());
        assert!(eval_specific.per_monitor[1].is_none());

        // 3. Start window appears on monitor 1 -> monitor 1 stays locked Visible, monitor 2 unlocks and hides.
        let start_win = WindowSnapshot {
            hwnd_raw: 0x301,
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: "Start".to_string(),
            exe_path: Some(start_exe.to_string()),
            rect: RectPx::new(640, 290, 1280, 1018),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: true,
            is_foreground: false,
        };
        let eval_refined = resolve_monitors_occlusion_with_launcher(
            &targets,
            &[start_win, max_primary.clone(), max_secondary.clone()],
            true,
            0,
        );
        assert_eq!(
            eval_refined.active_overlay,
            ActiveShellOverlay::Start { hmonitor_raw: 1 }
        );
        assert!(eval_refined.per_monitor[0].is_none());
        assert!(eval_refined.per_monitor[1].is_some());

        fsm1.handle_event(ShynessEvent::OcclusionChanged(false));
        assert_eq!(fsm1.state(), ShynessState::Visible);
        assert!(fsm1.is_locked());

        let unlock2 = fsm2.handle_event(ShynessEvent::LockChanged(false));
        assert_eq!(
            unlock2,
            vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]
        );
        fsm2.handle_event(ShynessEvent::TimerTick);
        fsm2.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm2.state(), ShynessState::Hidden);

        // 4. LauncherVisibilityChange(false) + Start closed -> monitor 1 unlocks and hides.
        let eval_closed = resolve_monitors_occlusion_with_launcher(
            &targets,
            &[max_primary, max_secondary],
            false,
            0,
        );
        assert_eq!(eval_closed.active_overlay, ActiveShellOverlay::None);
        assert!(eval_closed.per_monitor[0].is_some());
        fsm1.handle_event(ShynessEvent::OcclusionChanged(true));
        let unlock1 = fsm1.handle_event(ShynessEvent::LockChanged(false));
        assert_eq!(
            unlock1,
            vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]
        );
        fsm1.handle_event(ShynessEvent::TimerTick);
        fsm1.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm1.state(), ShynessState::Hidden);
    }

    #[test]
    fn classic_start_classes_recognized_and_excluded_from_occlusion() {
        let targets = [primary_target(), secondary_target()];

        for cls in ["DV2ControlHost", "ImmersiveLauncher"] {
            assert!(is_classic_start_class(cls));
            assert_eq!(
                classify_overlay_kind_by_exe_or_class(None, cls),
                Some(ShellOverlayKind::Start)
            );

            let fg_classic = WindowSnapshot {
                hwnd_raw: 0x601,
                class_name: cls.to_string(),
                title: "Start".to_string(),
                exe_path: Some(r"C:\Windows\explorer.exe".to_string()),
                rect: RectPx::new(0, 300, 500, 1026),
                is_zoomed: false,
                monitor_raw: 1,
                is_tool_or_noactivate: false,
                is_foreground: true,
            };
            let eval_fg = resolve_monitors_occlusion(&targets, &[fg_classic.clone()]);
            assert_eq!(
                eval_fg.active_overlay,
                ActiveShellOverlay::Start { hmonitor_raw: 1 }
            );
            assert_eq!(eval_fg.per_monitor, vec![None, None]);

            let mut bg_classic = fg_classic;
            bg_classic.is_foreground = false;
            let eval_bg = resolve_monitors_occlusion(&targets, &[bg_classic]);
            assert_eq!(eval_bg.active_overlay, ActiveShellOverlay::None);
            assert_eq!(eval_bg.per_monitor, vec![None, None]);
        }

        assert!(!is_classic_start_class("Chrome_WidgetWin_1"));
    }

    #[test]
    fn quick_settings_notification_center_and_overflow_detected_and_excluded() {
        let targets = [primary_target(), secondary_target()];
        let max_primary = WindowSnapshot {
            hwnd_raw: 0x101,
            class_name: "Chrome_WidgetWin_1".to_string(),
            title: "Browser".to_string(),
            exe_path: Some(r"C:\Apps\chrome.exe".to_string()),
            rect: RectPx::new(0, 0, 1920, 1080),
            is_zoomed: true,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: false,
        };

        // Win11 25H2 Quick Settings via ShellHost.exe / ControlCenterWindow.
        let qs_25h2 = WindowSnapshot {
            hwnd_raw: 0x701,
            class_name: "ControlCenterWindow".to_string(),
            title: "Control Center".to_string(),
            exe_path: Some(r"C:\Windows\System32\ShellHost.exe".to_string()),
            rect: RectPx::new(1540, 560, 1908, 1018),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: true,
        };
        let eval_qs = resolve_monitors_occlusion(&targets, &[qs_25h2, max_primary.clone()]);
        assert_eq!(
            eval_qs.active_overlay,
            ActiveShellOverlay::QuickSettings { hmonitor_raw: 1 }
        );
        assert!(eval_qs.per_monitor[0].is_none());

        // Win11 22H2/23H2 Quick Settings via ShellExperienceHost.exe title.
        assert_eq!(
            classify_shell_overlay_by_exe_class_title(
                Some(r"C:\Windows\SystemApps\ShellExperienceHost\ShellExperienceHost.exe"),
                "Windows.UI.Core.CoreWindow",
                "Быстрые настройки",
                None,
            ),
            Some(ShellOverlayKind::QuickSettings)
        );

        // Notification Center via ShellExperienceHost.exe.
        let nc = WindowSnapshot {
            hwnd_raw: 0x702,
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: "Центр уведомлений".to_string(),
            exe_path: Some(
                r"C:\Windows\SystemApps\ShellExperienceHost_cw5n1h2txyewy\ShellExperienceHost.exe"
                    .to_string(),
            ),
            rect: RectPx::new(1500, 100, 1908, 1018),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: true,
        };
        let eval_nc = resolve_monitors_occlusion(&targets, &[nc, max_primary.clone()]);
        assert_eq!(
            eval_nc.active_overlay,
            ActiveShellOverlay::NotificationCenter { hmonitor_raw: 1 }
        );
        assert!(eval_nc.per_monitor[0].is_none());

        // Overflow flyout keeps its monitor visible even when not foreground.
        let ov = WindowSnapshot {
            hwnd_raw: 0x703,
            class_name: "TopLevelWindowForOverflowXamlIsland".to_string(),
            title: String::new(),
            exe_path: Some(r"C:\Windows\explorer.exe".to_string()),
            rect: RectPx::new(1650, 900, 1850, 1018),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: true,
            is_foreground: false,
        };
        let eval_ov = resolve_monitors_occlusion(&targets, &[ov, max_primary.clone()]);
        assert_eq!(eval_ov.active_overlay, ActiveShellOverlay::None);
        assert!(eval_ov.per_monitor[0].is_some());

        // Classic / StartAllBack NotifyIconOverflowWindow is likewise skipped as neither overlay nor occluder.
        let classic_ov = WindowSnapshot {
            hwnd_raw: 0x704,
            class_name: "NotifyIconOverflowWindow".to_string(),
            title: String::new(),
            exe_path: Some(r"C:\Windows\explorer.exe".to_string()),
            rect: RectPx::new(1650, 900, 1850, 1018),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: true,
            is_foreground: false,
        };
        let eval_classic_ov = resolve_monitors_occlusion(&targets, &[classic_ov, max_primary]);
        assert_eq!(eval_classic_ov.active_overlay, ActiveShellOverlay::None);
        assert!(eval_classic_ov.per_monitor[0].is_some());

        // RightEdge alignment on negative-origin secondary monitor.
        let moved = reposition_overlay_rect_aligned(
            RectPx::new(1540, 560, 1908, 1018),
            RectPx::new(0, 0, 1920, 1080),
            RectPx::new(-1920, 0, 0, 1080),
            1026,
            OverlayHorizontalAlign::RightEdge,
        );
        assert_eq!(moved.right, -12);
        assert_eq!(moved.bottom, 1018);
    }

    #[test]
    fn start_vs_search_deterministic_priority_and_visible_shell_tray_ignored() {
        let targets = [primary_target(), secondary_target()];
        let start_exe = r"C:\Windows\SystemApps\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\StartMenuExperienceHost.exe";
        let search_exe = r"C:\Windows\SystemApps\MicrosoftWindows.Client.CBS_cw5n1h2txyewy\SearchHost.exe";

        let bg_search = WindowSnapshot {
            hwnd_raw: 0x801,
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: "Search".to_string(),
            exe_path: Some(search_exe.to_string()),
            rect: RectPx::new(600, 260, 1320, 1020),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: false,
        };
        let fg_start = WindowSnapshot {
            hwnd_raw: 0x802,
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: "Пуск".to_string(),
            exe_path: Some(start_exe.to_string()),
            rect: RectPx::new(640, 300, 1280, 1020),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: true,
        };

        // 1. StartMenuExperienceHost.exe in foreground + background SearchHost.exe visible
        //    (even when SearchHost appears earlier in Z-order) -> ALWAYS returns Start.
        let eval_fg_start = resolve_monitors_occlusion_with_launcher(
            &targets,
            &[bg_search.clone(), fg_start.clone()],
            false,
            0,
        );
        assert_eq!(
            eval_fg_start.active_overlay,
            ActiveShellOverlay::Start { hmonitor_raw: 1 }
        );
        assert_eq!(
            eval_fg_start.overlay_info.as_ref().map(|i| i.hwnd_raw),
            Some(0x802)
        );

        // 2. SearchHost.exe in foreground when launcher_visible == false (real Win+S Search)
        //    -> returns Search.
        let mut fg_search = bg_search.clone();
        fg_search.is_foreground = true;
        let mut bg_start = fg_start.clone();
        bg_start.is_foreground = false;
        let eval_fg_search = resolve_monitors_occlusion_with_launcher(
            &targets,
            &[bg_start.clone(), fg_search.clone()],
            false,
            1,
        );
        assert_eq!(
            eval_fg_search.active_overlay,
            ActiveShellOverlay::Search { hmonitor_raw: 1 }
        );
        assert_eq!(
            eval_fg_search.overlay_info.as_ref().map(|i| i.hwnd_raw),
            Some(0x801)
        );

        // 2b. Win11 25H2: SearchHost.exe in foreground WHILE launcher_visible == true
        //     (Start menu open) -> returns Start, NOT Search!
        let eval_25h2_start = resolve_monitors_occlusion_with_launcher(
            &targets,
            &[bg_start.clone(), fg_search.clone()],
            true,
            1,
        );
        assert_eq!(
            eval_25h2_start.active_overlay,
            ActiveShellOverlay::Start { hmonitor_raw: 1 }
        );
        assert_eq!(
            eval_25h2_start.overlay_info.as_ref().map(|i| i.hwnd_raw),
            Some(0x802)
        );

        // 3. launcher_visible == true and foreground is NOT SearchHost (e.g. a normal app),
        //    while background SearchHost.exe is visible -> returns Start.
        let fg_app = WindowSnapshot {
            hwnd_raw: 0x803,
            class_name: "Chrome_WidgetWin_1".to_string(),
            title: "Docs".to_string(),
            exe_path: Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string()),
            rect: RectPx::new(0, 0, 1920, 1032),
            is_zoomed: true,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: true,
        };
        let eval_launcher_only = resolve_monitors_occlusion_with_launcher(
            &targets,
            &[bg_search.clone(), fg_app.clone()],
            true,
            1,
        );
        assert_eq!(
            eval_launcher_only.active_overlay,
            ActiveShellOverlay::Start { hmonitor_raw: 1 }
        );

        // 4. Pure 3-step selector directly verifies StartMenuExperienceHost foreground,
        //    Win11 25H2 Start with SearchHost foreground, real Win+S Search, and launcher fallback.
        let start_info = ShellOverlayWindowInfo {
            overlay: ActiveShellOverlay::Start { hmonitor_raw: 1 },
            hwnd_raw: 0x802,
            process_name: "StartMenuExperienceHost.exe".to_string(),
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: "Пуск".to_string(),
            rect: fg_start.rect,
        };
        let search_info = ShellOverlayWindowInfo {
            overlay: ActiveShellOverlay::Search { hmonitor_raw: 1 },
            hwnd_raw: 0x801,
            process_name: "SearchHost.exe".to_string(),
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: "Search".to_string(),
            rect: bg_search.rect,
        };

        let (ov1, _, _) = select_shell_overlay_deterministic(
            Some(start_info.clone()),
            false,
            Some(false),
            0,
            Some((2, start_info.clone())),
            Some((0, search_info.clone())),
            None,
        );
        assert_eq!(ov1, ActiveShellOverlay::Start { hmonitor_raw: 1 });

        // Win+S: SearchHost foreground + launcher_visible == Some(false) -> Search.
        let (ov2, _, _) = select_shell_overlay_deterministic(
            Some(search_info.clone()),
            true,
            Some(false),
            1,
            None,
            Some((1, search_info.clone())),
            None,
        );
        assert_eq!(ov2, ActiveShellOverlay::Search { hmonitor_raw: 1 });

        // Win key on Win11 25H2: SearchHost foreground + launcher_visible == Some(true) -> Start.
        let (ov2b, _, _) = select_shell_overlay_deterministic(
            Some(search_info.clone()),
            true,
            Some(true),
            1,
            Some((0, start_info.clone())),
            Some((1, search_info.clone())),
            None,
        );
        assert_eq!(ov2b, ActiveShellOverlay::Start { hmonitor_raw: 1 });

        // Explicit Search button click (pending_kind_hint == Search) -> Search even during transition.
        let (ov2c, _, _) = select_shell_overlay_deterministic(
            Some(search_info.clone()),
            true,
            Some(true),
            1,
            Some((0, start_info)),
            Some((1, search_info.clone())),
            Some(ShellOverlayKind::Search),
        );
        assert_eq!(ov2c, ActiveShellOverlay::Search { hmonitor_raw: 1 });

        let (ov3, _, _) = select_shell_overlay_deterministic(
            None,
            false,
            Some(true),
            1,
            None,
            Some((0, search_info)),
            None,
        );
        assert_eq!(ov3, ActiveShellOverlay::Start { hmonitor_raw: 1 });

        // 5. Visible Shell_TrayWnd (kept IsWindowVisible == true for live UIA) never occludes.
        let visible_shell_tray = WindowSnapshot {
            hwnd_raw: 0x900,
            class_name: "Shell_TrayWnd".to_string(),
            title: String::new(),
            exe_path: Some(r"C:\Windows\explorer.exe".to_string()),
            rect: RectPx::new(0, 1032, 1920, 1080),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: false,
            is_foreground: false,
        };
        let eval_tray = resolve_monitors_occlusion(&targets, &[visible_shell_tray]);
        assert_eq!(eval_tray.active_overlay, ActiveShellOverlay::None);
        assert_eq!(eval_tray.per_monitor, vec![None, None]);
    }

    #[test]
    fn win11_25h2_real_log_win_key_press_resolves_start_not_search() {
        // Exact reproduction of real Windows 11 25H2 debug log when pressing the `Win` key:
        // - hmonitor = 55051421
        // - fg_hwnd = 0x15096A (SearchHost.exe, Windows.UI.Core.CoreWindow, visible=true, cloaked=false, rect=(0,142,858,1032))
        // - StartMenuExperienceHost.exe hwnd = 0x2706D8 (Windows.UI.Core.CoreWindow, visible=true, cloaked=false, rect=(0,0,1920,1032))
        // - IAppVisibility::LauncherVisibilityChange visible=true -> launcher_visible = Some(true)
        let hmon: isize = 55_051_421;
        let search_fg = ShellOverlayWindowInfo {
            overlay: ActiveShellOverlay::Search { hmonitor_raw: hmon },
            hwnd_raw: 0x15096A,
            process_name: "SearchHost.exe".to_string(),
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: String::new(),
            rect: RectPx::new(0, 142, 858, 1032),
        };
        let start_win = ShellOverlayWindowInfo {
            overlay: ActiveShellOverlay::Start { hmonitor_raw: hmon },
            hwnd_raw: 0x2706D8,
            process_name: "StartMenuExperienceHost.exe".to_string(),
            class_name: "Windows.UI.Core.CoreWindow".to_string(),
            title: String::new(),
            rect: RectPx::new(0, 0, 1920, 1032),
        };

        // Case A: Exact steady-state from the log (both SearchHost foreground and StartMenuExperienceHost visible).
        let (chosen, info, reason) = select_shell_overlay_deterministic(
            Some(search_fg.clone()),
            true,
            Some(true),
            0,
            Some((usize::MAX, start_win.clone())),
            None,
            None,
        );
        assert_eq!(chosen, ActiveShellOverlay::Start { hmonitor_raw: hmon });
        assert_eq!(info.as_ref().map(|i| i.hwnd_raw), Some(0x2706D8));
        assert_eq!(reason, "step1_win11_start_with_fg_search_win");

        // Case B: First millisecond after LauncherVisibilityChange(true) before StartMenuExperienceHost is found.
        let (chosen_early, _, reason_early) = select_shell_overlay_deterministic(
            Some(search_fg.clone()),
            true,
            Some(true),
            0,
            None,
            None,
            None,
        );
        assert_eq!(chosen_early, ActiveShellOverlay::Start { hmonitor_raw: hmon });
        assert_eq!(reason_early, "step1_win11_start_with_fg_search_launcher");

        // Case C: Real Win+S Search press (`launcher_visible == Some(false)`, StartMenuExperienceHost cloaked/absent).
        let (chosen_search, info_search, reason_search) = select_shell_overlay_deterministic(
            Some(search_fg),
            true,
            Some(false),
            0,
            None,
            None,
            None,
        );
        assert_eq!(chosen_search, ActiveShellOverlay::Search { hmonitor_raw: hmon });
        assert_eq!(info_search.as_ref().map(|i| i.hwnd_raw), Some(0x15096A));
        assert_eq!(reason_search, "step1_fg_search");
    }

    #[test]
    fn tray_overflow_windows_are_skipped_without_overlay_or_occlusion() {
        let targets = [primary_target(), secondary_target()];
        let hmon = targets[0].hmonitor_raw;
        let windows = [
            WindowSnapshot {
                hwnd_raw: 0x3027E,
                class_name: "TopLevelWindowForOverflowXamlIsland".to_string(),
                title: String::new(),
                exe_path: Some(r"C:\Windows\explorer.exe".to_string()),
                rect: RectPx::new(1500, 880, 1720, 1020),
                is_zoomed: false,
                monitor_raw: hmon,
                is_tool_or_noactivate: false,
                is_foreground: true,
            },
            WindowSnapshot {
                hwnd_raw: 0x5555,
                class_name: "Chrome_WidgetWin_1".to_string(),
                title: "Browser".to_string(),
                exe_path: Some(r"C:\Program Files\Browser\browser.exe".to_string()),
                rect: RectPx::new(0, 0, 1920, 1080),
                is_zoomed: true,
                monitor_raw: hmon,
                is_tool_or_noactivate: false,
                is_foreground: false,
            },
        ];

        let eval = resolve_monitors_occlusion_with_launcher(&targets, &windows, false, 0);
        assert_eq!(eval.active_overlay, ActiveShellOverlay::None);
        assert!(eval.per_monitor[0].is_some());
        assert!(eval.per_monitor[1].is_none());
        assert!(is_tray_overflow_class("TopLevelWindowForOverflowXamlIsland"));
        assert!(is_tray_overflow_class("NotifyIconOverflowWindow"));
        assert!(!is_tray_overflow_class("Chrome_WidgetWin_1"));
    }

    #[test]
    fn input_switcher_classification_monitor_fallback_and_shyness_wake() {
        let primary = primary_target();
        let left_secondary = MonitorOcclusionTarget {
            hmonitor_raw: 2,
            bounds: RectPx::new(-1920, 0, 0, 1080),
            work_area: RectPx::new(-1920, 0, 0, 1080),
            taskbar_zone: RectPx::new(-1920, 1026, 0, 1080),
        };
        let targets = [primary, left_secondary];

        // Classification accepts explorer.exe and TextInputHost.exe for all Win10/11 InputSwitcher classes.
        for cls in [
            "Shell_InputSwitchTopLevelWindow",
            "InputSwitchWindow",
            "Shell_InputSwitchDismissOverlayWindow",
        ] {
            assert!(is_input_switcher_class(cls));
            assert_eq!(
                classify_overlay_kind_by_exe_or_class(Some(r"C:\Windows\explorer.exe"), cls),
                Some(ShellOverlayKind::InputSwitcher)
            );
            assert_eq!(
                classify_overlay_kind_by_exe_or_class(
                    Some(r"C:\Windows\SystemApps\MicrosoftWindows.Client.CBS\TextInputHost.exe"),
                    cls
                ),
                Some(ShellOverlayKind::InputSwitcher)
            );
            assert_eq!(
                classify_overlay_kind_by_exe_or_class(
                    Some(r"C:\Program Files\Other\app.exe"),
                    cls
                ),
                None
            );
            assert!(IGNORED_OCCLUSION_CLASSES.contains(&cls));
        }

        // Monitor fallback resolution: switcher -> foreground -> primary.
        assert_eq!(resolve_input_switcher_monitor(2, 1, 1), 2);
        assert_eq!(resolve_input_switcher_monitor(0, 2, 1), 2);
        assert_eq!(resolve_input_switcher_monitor(0, 0, 1), 1);

        // Maximized window on left monitor (-1920..0) + Shell_InputSwitchTopLevelWindow on left monitor.
        let maximized_left = WindowSnapshot {
            hwnd_raw: 0x7001,
            class_name: "Chrome_WidgetWin_1".to_string(),
            title: "Browser".to_string(),
            exe_path: Some(r"C:\Program Files\Browser\browser.exe".to_string()),
            rect: RectPx::new(-1920, 0, 0, 1080),
            is_zoomed: true,
            monitor_raw: 2,
            is_tool_or_noactivate: false,
            is_foreground: true,
        };
        let dismiss_overlay = WindowSnapshot {
            hwnd_raw: 0x7002,
            class_name: "Shell_InputSwitchDismissOverlayWindow".to_string(),
            title: String::new(),
            exe_path: Some(r"C:\Windows\explorer.exe".to_string()),
            rect: RectPx::new(-1920, 0, 0, 1080),
            is_zoomed: false,
            monitor_raw: 1,
            is_tool_or_noactivate: true,
            is_foreground: false,
        };
        let switcher = WindowSnapshot {
            hwnd_raw: 0x7003,
            class_name: "Shell_InputSwitchTopLevelWindow".to_string(),
            title: String::new(),
            exe_path: Some(r"C:\Windows\explorer.exe".to_string()),
            rect: RectPx::new(-280, 620, -20, 960),
            is_zoomed: false,
            monitor_raw: 2,
            is_tool_or_noactivate: true,
            is_foreground: false,
        };

        // 1. Primary monitor unaffected; left monitor occluded -> Hidden.
        let eval_hidden =
            resolve_monitors_occlusion(&targets, std::slice::from_ref(&maximized_left));
        assert_eq!(eval_hidden.active_overlay, ActiveShellOverlay::None);
        assert!(eval_hidden.per_monitor[0].is_none());
        assert!(eval_hidden.per_monitor[1].is_some());

        let mut fsm_left = ShynessStateMachine::new(test_shyness_cfg());
        fsm_left.handle_event(ShynessEvent::OcclusionChanged(true));
        fsm_left.handle_event(ShynessEvent::TimerTick);
        fsm_left.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm_left.state(), ShynessState::Hidden);

        // 2. Win+Space opens: prefers Shell_InputSwitchTopLevelWindow over dismiss overlay
        //    and immediately wakes left monitor from Hidden without show_delay_ms!
        let eval_open = resolve_monitors_occlusion(
            &targets,
            &[dismiss_overlay, switcher.clone(), maximized_left.clone()],
        );
        assert_eq!(
            eval_open.active_overlay,
            ActiveShellOverlay::InputSwitcher { hmonitor_raw: 2 }
        );
        assert_eq!(
            eval_open.overlay_info.as_ref().map(|i| i.hwnd_raw),
            Some(switcher.hwnd_raw)
        );
        assert!(eval_open.per_monitor[0].is_none());
        assert!(eval_open.per_monitor[1].is_none());
        assert!(eval_open.active_overlay.applies_to_monitor(2));
        assert!(!eval_open.active_overlay.applies_to_monitor(1));

        let wake_acts = fsm_left.handle_event(ShynessEvent::LockChanged(true));
        assert!(
            wake_acts.contains(&ShynessAction::StartSlideAnimation { to_hidden: false }),
            "InputSwitcher must immediately start Showing without show_delay_ms"
        );
        assert!(
            !wake_acts
                .iter()
                .any(|a| matches!(a, ShynessAction::ArmShowDelayTimer { .. }))
        );
        fsm_left.handle_event(ShynessEvent::OcclusionChanged(false));
        fsm_left.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm_left.state(), ShynessState::Visible);

        // 3. Win+Space closes: occlusion returns and monitor smoothly hides again.
        let eval_close = resolve_monitors_occlusion(&targets, &[maximized_left]);
        assert_eq!(eval_close.active_overlay, ActiveShellOverlay::None);
        assert!(eval_close.per_monitor[1].is_some());
        fsm_left.handle_event(ShynessEvent::OcclusionChanged(true));
        let unlock_acts = fsm_left.handle_event(ShynessEvent::LockChanged(false));
        assert_eq!(
            unlock_acts,
            vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]
        );
        fsm_left.handle_event(ShynessEvent::TimerTick);
        fsm_left.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm_left.state(), ShynessState::Hidden);
    }

    #[test]
    fn compute_shell_flyout_lifted_y_aligns_start_and_search_with_different_insets_across_dpi_and_monitors() {
        // 1. Live DISPLAY1 geometry (2560x1440, 96 DPI, AuraBar top = 1386):
        //    SearchHost CoreWindow has win == ext and sits flush to bar_top_px (no double 12px gap).
        let disp1 = RectPx::new(0, 0, 2560, 1440);
        let bar_top_1 = 1386;

        let search_win_1 = RectPx::new(0, 550, 858, 1440);
        let search_y_1 =
            compute_shell_flyout_lifted_y(search_win_1, Some(search_win_1), disp1, bar_top_1)
                .expect("search aligned flush to bar_top_px");
        assert_eq!(search_y_1, 496);
        assert_eq!(search_y_1 + search_win_1.height(), bar_top_1);

        // Already aligned within +-1 px tolerance -> AlreadyAligned / None (zero redundant SWP).
        for bottom in [bar_top_1 - 1, bar_top_1, bar_top_1 + 1] {
            let win = RectPx::new(851, bottom - 890, 1709, bottom);
            assert_eq!(
                evaluate_shell_flyout_alignment(win, Some(win), disp1, bar_top_1),
                FlyoutAlignDecision::AlreadyAligned
            );
            assert_eq!(
                compute_shell_flyout_lifted_y(win, Some(win), disp1, bar_top_1),
                None
            );
        }

        // Tall Windows 11 25H2 Start menu (858x1392 on 2560x1440, bottom = 1440) MUST NOT be skipped!
        let start_tall_1440 = RectPx::new(851, 48, 1709, 1440); // height = 1392 == 1440 - 48
        assert!(is_safe_overlay_rect_to_lift(start_tall_1440, disp1));
        let start_y_1440 = compute_shell_flyout_lifted_y(
            start_tall_1440,
            Some(start_tall_1440),
            disp1,
            bar_top_1,
        )
        .expect("tall 1440p Start menu must lift");
        assert_eq!(start_y_1440, -6);
        assert_eq!(start_y_1440 + start_tall_1440.height(), bar_top_1);

        // Different DWM bottom insets still align visible bottom (ext.bottom) to bar_top_px.
        let start_win_inset = RectPx::new(640, 320, 1280, 1440);
        let start_ext_inset = RectPx::new(656, 328, 1264, 1424); // inset = 16
        assert_eq!(
            compute_shell_flyout_bottom_inset(start_win_inset, Some(start_ext_inset)),
            16
        );
        let y_inset = compute_shell_flyout_lifted_y(
            start_win_inset,
            Some(start_ext_inset),
            disp1,
            bar_top_1,
        )
        .expect("inset Start aligned");
        assert_eq!(y_inset + start_win_inset.height() - 16, bar_top_1);

        // Opened too HIGH -> lowered so visible bottom sits flush at bar_top_px.
        let search_high = RectPx::new(640, 200, 1280, 1090);
        let search_high_ext = RectPx::new(646, 206, 1274, 1084); // inset = 6
        let y_high = compute_shell_flyout_lifted_y(
            search_high,
            Some(search_high_ext),
            disp1,
            bar_top_1,
        )
        .expect("high Search lowered flush to bar_top_px");
        assert_eq!(y_high + search_high.height() - 6, bar_top_1);

        // 2. Live DISPLAY2 (-1920, 243, 0, 1323) — 1920x1080, bar_top = 1269, tall 1040px Start.
        let disp2 = RectPx::new(-1920, 243, 0, 1323);
        let bar_top_2 = 1269;
        let start_tall_disp2 = RectPx::new(-1280, 283, -640, 1323); // height = 1040
        assert!(is_safe_overlay_rect_to_lift(start_tall_disp2, disp2));
        let y_disp2 = compute_shell_flyout_lifted_y(
            start_tall_disp2,
            Some(start_tall_disp2),
            disp2,
            bar_top_2,
        )
        .expect("tall 1080p Start menu on DISPLAY2 must lift");
        assert_eq!(y_disp2, 229); // 243 - 14 >= min_y (243 - 54 = 189)
        assert_eq!(y_disp2 + start_tall_disp2.height(), bar_top_2);

        // 3. Live DISPLAY3 (2560, 243, 4480, 1323) — 1920x1080, bar_top = 1269.
        let disp3 = RectPx::new(2560, 243, 4480, 1323);
        let search_disp3 = RectPx::new(3091, 433, 3949, 1323); // 858x890
        let y_disp3 = compute_shell_flyout_lifted_y(search_disp3, None, disp3, bar_top_2)
            .expect("Search on DISPLAY3 aligned without ext_rect");
        assert_eq!(y_disp3 + search_disp3.height(), bar_top_2);

        // Tall narrow window equal to monitor height (w < mon_w) lifts up to min_y = mon.top - bar_strip_h.
        let full_height_narrow = RectPx::new(640, 0, 1280, 1440);
        assert!(is_safe_overlay_rect_to_lift(full_height_narrow, disp1));
        assert_eq!(
            compute_shell_flyout_lifted_y(full_height_narrow, None, disp1, bar_top_1),
            Some(-54)
        );
    }

    #[test]
    fn lift_shell_overlay_guard_rejects_empty_tiny_and_fullscreen_windows() {
        let primary = RectPx::new(0, 0, 1920, 1080);
        let bar_top_px = 1026;

        // Empty (0x0) and tiny (<= 16px) uninitialized windows must NEVER be moved.
        for bad_rect in [
            RectPx::new(0, 0, 0, 0),
            RectPx::new(1600, 1040, 1600, 1040),
            RectPx::new(1600, 1040, 1616, 1056),
            RectPx::new(1600, 1040, 1616, 1072),
            RectPx::new(1600, 1060, 1900, 1076),
        ] {
            assert!(
                !is_safe_overlay_rect_to_lift(bad_rect, primary),
                "expected {bad_rect:?} to be rejected"
            );
            assert_eq!(
                evaluate_shell_flyout_alignment(bad_rect, None, primary, bar_top_px),
                FlyoutAlignDecision::SkippedTinyRect
            );
            assert_eq!(
                compute_shell_flyout_lifted_y(bad_rect, None, primary, bar_top_px),
                None
            );
        }

        // Truly full-monitor windows (width >= mon_w && height >= mon_h) MUST be rejected.
        for fullscreen_rect in [
            RectPx::new(0, 0, 1920, 1080),
            RectPx::new(-8, -8, 1928, 1088),
        ] {
            assert!(
                !is_safe_overlay_rect_to_lift(fullscreen_rect, primary),
                "expected fullscreen {fullscreen_rect:?} to be rejected"
            );
            assert_eq!(
                evaluate_shell_flyout_alignment(fullscreen_rect, None, primary, bar_top_px),
                FlyoutAlignDecision::SkippedFullscreenRect
            );
            assert_eq!(
                compute_shell_flyout_lifted_y(fullscreen_rect, None, primary, bar_top_px),
                None
            );
        }

        // Tall narrow Start menus (1040px on 1080p, 1392px on 1440p) ARE accepted!
        let tall_start_1080 = RectPx::new(640, 40, 1280, 1080); // 640x1040
        assert!(is_safe_overlay_rect_to_lift(tall_start_1080, primary));
        assert_eq!(
            compute_shell_flyout_lifted_y(tall_start_1080, None, primary, bar_top_px),
            Some(bar_top_px - tall_start_1080.height())
        );

        let mon_1440 = RectPx::new(0, 0, 2560, 1440);
        let tall_start_1440 = RectPx::new(851, 48, 1709, 1440); // 858x1392
        assert!(is_safe_overlay_rect_to_lift(tall_start_1440, mon_1440));
        assert_eq!(
            compute_shell_flyout_lifted_y(tall_start_1440, None, mon_1440, 1386),
            Some(-6)
        );

        // Normal Search overlay (640x732) aligns flush to bar_top_px.
        let search_rect = RectPx::new(640, 340, 1280, 1072);
        assert!(is_safe_overlay_rect_to_lift(search_rect, primary));
        assert_eq!(
            compute_shell_flyout_lifted_y(search_rect, None, primary, bar_top_px),
            Some(bar_top_px - search_rect.height())
        );

        // Calling lift_shell_overlay_above_bar with an invalid HWND cleanly returns AlreadyClear.
        assert_eq!(
            lift_shell_overlay_above_bar(
                ShellOverlayKind::Start,
                HWND::default(),
                primary,
                bar_top_px,
                false
            ),
            LiftOverlayOutcome::AlreadyClear
        );
        assert_eq!(
            lift_shell_overlay_above_bar(
                ShellOverlayKind::Search,
                HWND::default(),
                primary,
                bar_top_px,
                false
            ),
            LiftOverlayOutcome::AlreadyClear
        );
    }

    #[test]
    fn fullscreen_classifier_distinguishes_games_from_maximized_chrome_and_vscode() {
        use windows::Win32::UI::WindowsAndMessaging::{WS_BORDER, WS_VISIBLE};

        let primary = RectPx::new(0, 0, 1920, 1080);
        let left_mon = RectPx::new(-1920, 0, 0, 1080);

        let base = FullscreenWindowCandidate {
            is_visible: true,
            is_cloaked: false,
            is_iconic: false,
            is_our_process: false,
            class_name: "Chrome_WidgetWin_1",
            exe_path: Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            rect: RectPx::new(-8, -8, 1928, 1088),
            monitor_bounds: primary,
            style: WS_VISIBLE.0 | WS_CAPTION.0 | WS_THICKFRAME.0,
            is_zoomed: true,
            quns_state: UserNotificationState::AcceptsNotifications,
        };

        // Maximized Chrome and VS Code (IsZoomed + WS_CAPTION | WS_THICKFRAME) are NEVER fullscreen games.
        assert!(!is_fullscreen_window_candidate(&base));
        assert!(!is_fullscreen_window_candidate(&FullscreenWindowCandidate {
            quns_state: UserNotificationState::Busy,
            ..base
        }));
        assert!(!is_fullscreen_window_candidate(&FullscreenWindowCandidate {
            exe_path: Some(r"C:\Users\dev\AppData\Local\Programs\Microsoft VS Code\Code.exe"),
            ..base
        }));

        // Manually resized normal window with WS_CAPTION | WS_THICKFRAME covering monitor is NOT fullscreen.
        assert!(!is_fullscreen_window_candidate(&FullscreenWindowCandidate {
            is_zoomed: false,
            rect: primary,
            ..base
        }));

        // Borderless fullscreen game (WS_POPUP, no WS_CAPTION, !IsZoomed) -> true.
        assert!(is_fullscreen_window_candidate(&FullscreenWindowCandidate {
            class_name: "UnrealWindow",
            exe_path: Some(r"D:\Games\Game.exe"),
            rect: primary,
            style: WS_VISIBLE.0 | WS_POPUP.0,
            is_zoomed: false,
            ..base
        }));

        // Borderless WS_POPUP | WS_BORDER game (WS_BORDER is a sub-bit of WS_CAPTION, not a full caption) -> true.
        assert!(is_fullscreen_window_candidate(&FullscreenWindowCandidate {
            class_name: "UnityWndClass",
            exe_path: Some(r"D:\Games\UnityGame.exe"),
            rect: primary,
            style: WS_VISIBLE.0 | WS_POPUP.0 | WS_BORDER.0,
            is_zoomed: false,
            ..base
        }));

        // Popup fullscreen game even when IsZoomed == true -> true.
        assert!(is_fullscreen_window_candidate(&FullscreenWindowCandidate {
            class_name: "SDL_app",
            exe_path: Some(r"D:\Games\SdlGame.exe"),
            rect: primary,
            style: WS_VISIBLE.0 | WS_POPUP.0,
            is_zoomed: true,
            ..base
        }));

        // Non-zoomed frameless window (missing WS_THICKFRAME) covering monitor -> true.
        assert!(is_fullscreen_window_candidate(&FullscreenWindowCandidate {
            class_name: "GameWindow",
            exe_path: Some(r"D:\Games\Dx12Game.exe"),
            rect: primary,
            style: WS_VISIBLE.0 | WS_CAPTION.0,
            is_zoomed: false,
            ..base
        }));

        // Exclusive D3D fullscreen (QUNS_RUNNING_D3D_FULL_SCREEN) -> true even with standard styles.
        assert!(is_fullscreen_window_candidate(&FullscreenWindowCandidate {
            class_name: "Direct3DWindow",
            exe_path: Some(r"D:\Games\Dx9Game.exe"),
            rect: primary,
            style: WS_VISIBLE.0 | WS_CAPTION.0 | WS_THICKFRAME.0,
            is_zoomed: true,
            quns_state: UserNotificationState::RunningD3dFullScreen,
            ..base
        }));

        // Negative-origin secondary monitor borderless game -> true.
        assert!(is_fullscreen_window_candidate(&FullscreenWindowCandidate {
            class_name: "UnrealWindow",
            exe_path: Some(r"D:\Games\Game.exe"),
            rect: left_mon,
            monitor_bounds: left_mon,
            style: WS_VISIBLE.0 | WS_POPUP.0,
            is_zoomed: false,
            ..base
        }));

        // Desktop, AuraBar windows, shell overlays, and hidden/cloaked/iconic windows are always excluded.
        for (cls, exe) in [
            ("Progman", Some(r"C:\Windows\explorer.exe")),
            ("WorkerW", Some(r"C:\Windows\explorer.exe")),
            ("AuraBarSegmentWindow", Some(r"C:\Program Files\AuraBar\aurabar.exe")),
            ("Windows.UI.Core.CoreWindow", Some(r"C:\Windows\SystemApps\Microsoft.Windows.StartMenuExperienceHost\StartMenuExperienceHost.exe")),
            ("Windows.UI.Core.CoreWindow", Some(r"C:\Windows\SystemApps\MicrosoftWindows.Client.CBS\SearchHost.exe")),
            ("MultitaskingViewFrame", Some(r"C:\Windows\explorer.exe")),
            ("Shell_InputSwitchTopLevelWindow", Some(r"C:\Windows\explorer.exe")),
        ] {
            assert!(
                !is_fullscreen_window_candidate(&FullscreenWindowCandidate {
                    class_name: cls,
                    exe_path: exe,
                    rect: primary,
                    style: WS_VISIBLE.0 | WS_POPUP.0,
                    is_zoomed: false,
                    quns_state: UserNotificationState::RunningD3dFullScreen,
                    ..base
                }),
                "expected excluded class {cls} ({exe:?}) to never trigger fullscreen suppression"
            );
        }

        assert!(!is_fullscreen_window_candidate(&FullscreenWindowCandidate {
            class_name: "UnrealWindow",
            exe_path: Some(r"D:\Games\Game.exe"),
            rect: primary,
            style: WS_VISIBLE.0 | WS_POPUP.0,
            is_zoomed: false,
            is_iconic: true,
            quns_state: UserNotificationState::RunningD3dFullScreen,
            ..base
        }));
        assert!(!is_fullscreen_window_candidate(&FullscreenWindowCandidate {
            class_name: "UnrealWindow",
            exe_path: Some(r"D:\Games\Game.exe"),
            rect: primary,
            style: WS_VISIBLE.0 | WS_POPUP.0,
            is_zoomed: false,
            is_cloaked: true,
            quns_state: UserNotificationState::RunningD3dFullScreen,
            ..base
        }));
    }

    #[test]
    fn overlay_bypass_fullscreen_rules() {
        assert!(does_overlay_bypass_fullscreen(
            ActiveShellOverlay::Start { hmonitor_raw: 1 },
            1
        ));
        assert!(!does_overlay_bypass_fullscreen(
            ActiveShellOverlay::Start { hmonitor_raw: 2 },
            1
        ));
        assert!(does_overlay_bypass_fullscreen(
            ActiveShellOverlay::Search { hmonitor_raw: 1 },
            1
        ));
        assert!(does_overlay_bypass_fullscreen(
            ActiveShellOverlay::InputSwitcher { hmonitor_raw: 1 },
            1
        ));
        assert!(does_overlay_bypass_fullscreen(
            ActiveShellOverlay::TaskView,
            1
        ));
        assert!(!does_overlay_bypass_fullscreen(
            ActiveShellOverlay::None,
            1
        ));
        assert!(!does_overlay_bypass_fullscreen(
            ActiveShellOverlay::QuickSettings { hmonitor_raw: 1 },
            1
        ));
        assert!(!does_overlay_bypass_fullscreen(
            ActiveShellOverlay::NotificationCenter { hmonitor_raw: 1 },
            1
        ));
    }
}
