use std::mem::size_of;
use std::path::Path;

use tracing::debug;
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetAncestor, GetDesktopWindow, GetForegroundWindow,
    GetLayeredWindowAttributes, GetShellWindow, GetWindowLongPtrW, IsIconic, IsWindowVisible,
    IsZoomed, GA_ROOTOWNER, GWL_EXSTYLE, GWL_STYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA,
    WS_CHILD, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT,
};

use crate::win32::monitor::RectPx;
use crate::win32::window_util::{
    extended_frame_bounds, is_window_cloaked, process_image_path, window_class_name,
    window_process_id, window_title,
};

const EDGE_TOL_PX: i32 = 4;

/// Minimum width and height in pixels for a foreground `StartMenuExperienceHost` /
/// `SearchHost` / `SearchApp` window to be treated as an open Start or Search overlay.
pub const SHELL_OVERLAY_MIN_SIZE_PX: i32 = 100;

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
    "ImmersiveLauncher",
    "SearchHost",
    "Shell_InputSwitchTopLevelWindow",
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveShellOverlay {
    #[default]
    None,
    Start { hmonitor_raw: isize },
    Search { hmonitor_raw: isize },
    TaskView,
}

impl ActiveShellOverlay {
    pub fn is_active(self) -> bool {
        !matches!(self, Self::None)
    }

    pub fn hmonitor_raw(self) -> Option<isize> {
        match self {
            Self::Start { hmonitor_raw } | Self::Search { hmonitor_raw } => Some(hmonitor_raw),
            Self::None | Self::TaskView => None,
        }
    }

    /// `TaskView` applies to all monitors; `Start`/`Search` apply to their own monitor
    /// (or all monitors as a fallback if `hmonitor_raw == 0`).
    pub fn applies_to_monitor(self, target_hmonitor_raw: isize) -> bool {
        match self {
            Self::None => false,
            Self::TaskView => true,
            Self::Start { hmonitor_raw } | Self::Search { hmonitor_raw } => {
                hmonitor_raw == 0 || hmonitor_raw == target_hmonitor_raw
            }
        }
    }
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcclusionEvaluation {
    pub active_overlay: ActiveShellOverlay,
    pub overlay_info: Option<ShellOverlayWindowInfo>,
    pub per_monitor: Vec<Option<OccludingWindowInfo>>,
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

/// Returns `true` for Windows shell overlay host processes (`StartMenuExperienceHost.exe`,
/// `SearchHost.exe`, `SearchApp.exe`) that should be excluded from normal occlusion and taskbar lists.
pub fn is_shell_overlay_host_exe(exe_path: Option<&str>) -> bool {
    is_start_overlay_exe(exe_path) || is_search_overlay_exe(exe_path)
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

/// Pure evaluator resolving active shell overlay (`TaskView` / `Start` / `Search`) and
/// per-monitor occlusion over a window snapshot.
pub fn resolve_monitors_occlusion(
    targets: &[MonitorOcclusionTarget],
    windows: &[WindowSnapshot],
) -> OcclusionEvaluation {
    if targets.is_empty() {
        return OcclusionEvaluation {
            active_overlay: ActiveShellOverlay::None,
            overlay_info: None,
            per_monitor: Vec::new(),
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
            };
        }
    }

    // Pass 2: Start / Search (scoped to the monitor hosting the active overlay window).
    let start_is_fg = windows
        .iter()
        .any(|w| w.is_foreground && is_start_overlay_exe(w.exe_path.as_deref()));
    let search_is_fg = windows
        .iter()
        .any(|w| w.is_foreground && is_search_overlay_exe(w.exe_path.as_deref()));

    let mut overlay_info: Option<ShellOverlayWindowInfo> = None;
    for win in windows {
        let exe = win.exe_path.as_deref();
        let is_fg_proc = (is_start_overlay_exe(exe) && start_is_fg)
            || (is_search_overlay_exe(exe) && search_is_fg);
        if let Some(overlay) =
            classify_start_or_search_candidate(exe, win.rect, win.monitor_raw, is_fg_proc)
        {
            overlay_info = Some(ShellOverlayWindowInfo {
                overlay,
                hwnd_raw: win.hwnd_raw,
                process_name: exe_file_name(exe).unwrap_or("").to_string(),
                class_name: win.class_name.clone(),
                title: win.title.clone(),
                rect: win.rect,
            });
            break;
        }
    }

    let active_overlay = overlay_info
        .as_ref()
        .map_or(ActiveShellOverlay::None, |info| info.overlay);

    // Pass 3: Regular per-monitor occlusion (excluding shell overlay hosts and held monitors).
    let mut per_monitor: Vec<Option<OccludingWindowInfo>> = vec![None; targets.len()];
    for win in windows {
        if per_monitor
            .iter()
            .enumerate()
            .all(|(idx, occ)| occ.is_some() || active_overlay.applies_to_monitor(targets[idx].hmonitor_raw))
        {
            break;
        }
        if win.is_tool_or_noactivate
            || IGNORED_OCCLUSION_CLASSES.contains(&win.class_name.as_str())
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

struct OcclusionScanCtx<'a> {
    our_pid: u32,
    shell_hwnd: HWND,
    desktop_hwnd: HWND,
    fg_hwnd: HWND,
    fg_root_owner: HWND,
    fg_pid: u32,
    fg_exe_path: Option<String>,
    fg_is_shell_overlay_host: bool,
    targets: &'a [MonitorOcclusionTarget],
    overlay: Option<ShellOverlayWindowInfo>,
    occluded: Vec<Option<OccludingWindowInfo>>,
}

unsafe extern "system" fn occlusion_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut OcclusionScanCtx<'_>);
    if ctx
        .overlay
        .as_ref()
        .is_some_and(|o| o.overlay == ActiveShellOverlay::TaskView)
    {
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
    let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    if is_invisible_layered(hwnd, ex_style) {
        return BOOL(1);
    }

    let class_name = window_class_name(hwnd);

    // Detect active Start / Search overlays hosted by the foreground shell overlay process,
    // and never treat them as regular occluding windows.
    if ctx.fg_is_shell_overlay_host
        && (hwnd == ctx.fg_hwnd || hwnd == ctx.fg_root_owner || pid == ctx.fg_pid)
    {
        if ctx.overlay.is_none() && !is_window_cloaked(hwnd) {
            if let Some(win_rect) = extended_frame_bounds(hwnd) {
                let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                if let Some(overlay) = classify_start_or_search_candidate(
                    ctx.fg_exe_path.as_deref(),
                    win_rect,
                    hmon.0 as isize,
                    true,
                ) {
                    let process_name = exe_file_name(ctx.fg_exe_path.as_deref())
                        .unwrap_or("")
                        .to_string();
                    ctx.overlay = Some(ShellOverlayWindowInfo {
                        overlay,
                        hwnd_raw: hwnd.0 as isize,
                        process_name,
                        class_name,
                        title: window_title(hwnd),
                        rect: win_rect,
                    });
                }
            }
        }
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
                    ctx.overlay = Some(ShellOverlayWindowInfo {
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
    let active_overlay = ctx
        .overlay
        .as_ref()
        .map_or(ActiveShellOverlay::None, |o| o.overlay);

    let matches_any_unoccluded = ctx.targets.iter().enumerate().any(|(idx, target)| {
        !active_overlay.applies_to_monitor(target.hmonitor_raw)
            && ctx.occluded[idx].is_none()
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
        if active_overlay.applies_to_monitor(target.hmonitor_raw) {
            continue;
        }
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
            debug!(
                hmonitor = target.hmonitor_raw,
                hwnd = format_args!("0x{:X}", info.hwnd_raw),
                class = %info.class_name,
                title = %info.title,
                rect = ?info.rect,
                is_zoomed = info.is_zoomed,
                "Occlusion detected"
            );
            ctx.occluded[idx] = Some(info);
        }
    }

    BOOL(1)
}

/// Evaluates occlusion state for all monitors in a single `EnumWindows` pass, overriding
/// per-monitor occlusion to `None` for monitors covered by an active Windows 11 shell overlay
/// (`Start`, `Search`, or `TaskView`).
pub fn evaluate_monitors_occlusion(targets: &[MonitorOcclusionTarget]) -> OcclusionEvaluation {
    if targets.is_empty() {
        return OcclusionEvaluation {
            active_overlay: ActiveShellOverlay::None,
            overlay_info: None,
            per_monitor: Vec::new(),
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

    let mut ctx = OcclusionScanCtx {
        our_pid: unsafe { GetCurrentProcessId() },
        shell_hwnd: unsafe { GetShellWindow() },
        desktop_hwnd: unsafe { GetDesktopWindow() },
        fg_hwnd,
        fg_root_owner,
        fg_pid,
        fg_exe_path,
        fg_is_shell_overlay_host,
        targets,
        overlay: None,
        occluded: vec![None; targets.len()],
    };
    let ptr = (&mut ctx as *mut OcclusionScanCtx<'_>) as isize;
    unsafe {
        let _ = EnumWindows(Some(occlusion_enum_proc), LPARAM(ptr));
    }

    let active_overlay = ctx
        .overlay
        .as_ref()
        .map_or(ActiveShellOverlay::None, |o| o.overlay);
    for (idx, target) in targets.iter().enumerate() {
        if active_overlay.applies_to_monitor(target.hmonitor_raw) {
            ctx.occluded[idx] = None;
        }
    }

    OcclusionEvaluation {
        active_overlay,
        overlay_info: ctx.overlay,
        per_monitor: ctx.occluded,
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
}
