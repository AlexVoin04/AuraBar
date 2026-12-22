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
    EnumChildWindows, EnumWindows, GetDesktopWindow, GetLayeredWindowAttributes, GetShellWindow,
    GetWindowLongPtrW, IsIconic, IsWindowVisible, IsZoomed, GWL_EXSTYLE, GWL_STYLE,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, WS_CHILD, WS_EX_APPWINDOW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};

use crate::win32::monitor::RectPx;
use crate::win32::window_util::{
    extended_frame_bounds, is_window_cloaked, process_image_path, window_class_name,
    window_process_id, window_title,
};

const EDGE_TOL_PX: i32 = 4;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskViewWindowInfo {
    pub hwnd_raw: isize,
    pub class_name: String,
    pub title: String,
    pub rect: RectPx,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcclusionEvaluation {
    pub task_view: Option<TaskViewWindowInfo>,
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
    exe_path
        .and_then(|p| Path::new(p).file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("explorer.exe"))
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

/// Pure evaluator resolving Task View override and per-monitor occlusion over a window snapshot.
pub fn resolve_monitors_occlusion(
    targets: &[MonitorOcclusionTarget],
    windows: &[WindowSnapshot],
) -> OcclusionEvaluation {
    if targets.is_empty() {
        return OcclusionEvaluation {
            task_view: None,
            per_monitor: Vec::new(),
        };
    }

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
            return OcclusionEvaluation {
                task_view: Some(TaskViewWindowInfo {
                    hwnd_raw: win.hwnd_raw,
                    class_name: win.class_name.clone(),
                    title: win.title.clone(),
                    rect: win.rect,
                }),
                per_monitor: vec![None; targets.len()],
            };
        }
    }

    let mut per_monitor: Vec<Option<OccludingWindowInfo>> = vec![None; targets.len()];
    for win in windows {
        if per_monitor.iter().all(Option::is_some) {
            break;
        }
        if win.is_tool_or_noactivate || IGNORED_OCCLUSION_CLASSES.contains(&win.class_name.as_str())
        {
            continue;
        }
        for (idx, target) in targets.iter().enumerate() {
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
        task_view: None,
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
    targets: &'a [MonitorOcclusionTarget],
    task_view: Option<TaskViewWindowInfo>,
    occluded: Vec<Option<OccludingWindowInfo>>,
}

unsafe extern "system" fn occlusion_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut OcclusionScanCtx<'_>);
    if ctx.task_view.is_some() {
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
                    ctx.task_view = Some(TaskViewWindowInfo {
                        hwnd_raw: hwnd.0 as isize,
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

    // Keep scanning above for Task View even if every monitor already has a regular occluder.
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
/// per-monitor occlusion to `None` whenever Windows 11 Task View (`Win+Tab`) is open.
pub fn evaluate_monitors_occlusion(targets: &[MonitorOcclusionTarget]) -> OcclusionEvaluation {
    if targets.is_empty() {
        return OcclusionEvaluation {
            task_view: None,
            per_monitor: Vec::new(),
        };
    }
    let mut ctx = OcclusionScanCtx {
        our_pid: unsafe { GetCurrentProcessId() },
        shell_hwnd: unsafe { GetShellWindow() },
        desktop_hwnd: unsafe { GetDesktopWindow() },
        targets,
        task_view: None,
        occluded: vec![None; targets.len()],
    };
    let ptr = (&mut ctx as *mut OcclusionScanCtx<'_>) as isize;
    unsafe {
        let _ = EnumWindows(Some(occlusion_enum_proc), LPARAM(ptr));
    }
    if ctx.task_view.is_some() {
        ctx.occluded.fill(None);
    }
    OcclusionEvaluation {
        task_view: ctx.task_view,
        per_monitor: ctx.occluded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ShynessConfig;
    use crate::shyness::{ShynessEvent, ShynessState, ShynessStateMachine};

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
        };

        let mut fsm = ShynessStateMachine::new(test_shyness_cfg());

        // 1. Maximized window alone hides the taskbar.
        let eval_max = resolve_monitors_occlusion(&targets, std::slice::from_ref(&maximized));
        assert!(eval_max.task_view.is_none());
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
            assert_eq!(
                eval_tv.task_view.as_ref().map(|t| t.hwnd_raw),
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
        assert!(eval_after_close.task_view.is_none());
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
        assert!(eval_alt_tab.task_view.is_none());
        assert!(eval_alt_tab.per_monitor[0].is_some());
    }
}
