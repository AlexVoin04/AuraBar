use tracing::debug;
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetDesktopWindow, GetLayeredWindowAttributes, GetShellWindow,
    GetWindowLongPtrW, IsIconic, IsWindowVisible, IsZoomed, GWL_EXSTYLE, GWL_STYLE,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, WS_CHILD, WS_EX_APPWINDOW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};

use crate::win32::monitor::RectPx;
use crate::win32::window_util::{
    extended_frame_bounds, is_window_cloaked, window_class_name, window_process_id, window_title,
};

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
    occluded: Vec<Option<OccludingWindowInfo>>,
}

unsafe extern "system" fn occlusion_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut OcclusionScanCtx<'_>);
    if ctx.occluded.iter().all(Option::is_some) {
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
    let is_app = (ex_style & WS_EX_APPWINDOW.0) != 0;
    if ((ex_style & WS_EX_TOOLWINDOW.0) != 0 || (ex_style & WS_EX_NOACTIVATE.0) != 0) && !is_app {
        return BOOL(1);
    }
    if (ex_style & WS_EX_LAYERED.0) != 0 {
        // Click-through layered overlays are transparent service chrome, not real occluders.
        if (ex_style & WS_EX_TRANSPARENT.0) != 0 {
            return BOOL(1);
        }
        let mut alpha = 255u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        if GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_ok()
            && (flags.0 & LWA_ALPHA.0) != 0
            && alpha == 0
        {
            return BOOL(1);
        }
    }

    let class_name = window_class_name(hwnd);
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

/// Evaluates occlusion state for all monitors in a single `EnumWindows` pass, returning
/// diagnostic info for the first occluding window per monitor.
pub fn evaluate_monitors_occlusion(
    targets: &[MonitorOcclusionTarget],
) -> Vec<Option<OccludingWindowInfo>> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut ctx = OcclusionScanCtx {
        our_pid: unsafe { GetCurrentProcessId() },
        shell_hwnd: unsafe { GetShellWindow() },
        desktop_hwnd: unsafe { GetDesktopWindow() },
        targets,
        occluded: vec![None; targets.len()],
    };
    let ptr = (&mut ctx as *mut OcclusionScanCtx<'_>) as isize;
    unsafe {
        let _ = EnumWindows(Some(occlusion_enum_proc), LPARAM(ptr));
    }
    ctx.occluded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn primary_target() -> MonitorOcclusionTarget {
        MonitorOcclusionTarget {
            hmonitor_raw: 1,
            bounds: RectPx::new(0, 0, 1920, 1080),
            taskbar_zone: RectPx::new(0, 1026, 1920, 1080),
        }
    }

    fn secondary_target() -> MonitorOcclusionTarget {
        MonitorOcclusionTarget {
            hmonitor_raw: 2,
            bounds: RectPx::new(1920, 0, 3840, 1080),
            taskbar_zone: RectPx::new(1920, 1026, 3840, 1080),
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
}
