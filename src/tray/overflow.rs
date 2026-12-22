//! Hybrid user-space bridge for Windows 11 hidden tray icons (`^` overflow chevron).
//!
//! Verified on Windows 11 25H2 (Build 26200): `SystemTray.dll` uses
//! - `SystemTray.ChevronIconView` for the chevron button inside `Shell_TrayWnd`,
//! - `TopLevelWindowForOverflowXamlIsland` for the native overflow flyout window,
//! - `SystemTray.NotifyIconView` for hidden tray icon buttons.
//!
//! Strategy:
//! - **Variant A (preferred):** invoke the native chevron via UI Automation and reposition
//!   `TopLevelWindowForOverflowXamlIsland` strictly above the clicked AuraBar `^` button.
//! - **Variant B (automatic fallback):** if Windows blocks opening the native flyout while
//!   `Shell_TrayWnd` is `SW_HIDE`, enumerate `SystemTray.NotifyIconView` items via UIA and
//!   expose them for rendering inside AuraBar's own dark Fluent popup with LMB/RMB forwarding.

use std::mem::size_of;

use tracing::debug;
use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement,
    IUIAutomationInvokePattern, IUIAutomationLegacyIAccessiblePattern, TreeScope_Descendants,
    UIA_ButtonControlTypeId, UIA_InvokePatternId, UIA_LegacyIAccessiblePatternId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowRect, IsWindowVisible, SetCursorPos, SetWindowPos, HWND_TOPMOST,
    SWP_NOACTIVATE, SWP_NOSIZE,
};

use crate::win32::dpi::dip_to_px;
use crate::win32::monitor::RectPx;
use crate::win32::window_util::{is_window_cloaked, process_image_path};

const UIA_TIMEOUT_MS: u32 = 400;
const OVERFLOW_ABOVE_BAR_GAP_DIP: f32 = 8.0;
const OVERFLOW_MONITOR_MARGIN_DIP: f32 = 6.0;
const MAX_UIA_DESCENDANTS: i32 = 512;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PendingOverflowAnchor {
    pub hmonitor_raw: isize,
    pub monitor_bounds: RectPx,
    pub dpi: u32,
    pub scale: f32,
    pub anchor_center_x: i32,
    pub anchor_top_y: i32,
}

#[derive(Clone)]
pub struct OverflowIconEntry {
    pub name: String,
    pub pid: u32,
    pub exe_path: Option<String>,
    element: IUIAutomationElement,
}

/// Pure classifier identifying the Windows 11 tray overflow chevron button in UIA trees.
pub fn is_chevron_uia_candidate(
    class_name: &str,
    automation_id: &str,
    name: &str,
    is_button: bool,
) -> bool {
    if class_name == "SystemTray.ChevronIconView" {
        return true;
    }
    let aid_lower = automation_id.to_ascii_lowercase();
    if aid_lower.contains("chevron") || aid_lower.contains("showhidden") {
        return true;
    }
    if is_button {
        let name_lower = name.trim().to_lowercase();
        return name_lower.contains("show hidden icons")
            || name_lower.contains("hide hidden icons")
            || name_lower.contains("отображать скрытые")
            || name_lower.contains("скрыть скрытые")
            || name_lower.contains("скрытые значки");
    }
    false
}

/// Pure classifier identifying hidden app tray icon elements inside the UIA tree.
pub fn is_notify_icon_uia_candidate(
    class_name: &str,
    automation_id: &str,
    name: &str,
    is_button: bool,
) -> bool {
    if name.trim().is_empty() {
        return false;
    }
    if is_chevron_uia_candidate(class_name, automation_id, name, is_button) {
        return false;
    }
    let aid_lower = automation_id.to_ascii_lowercase();
    if aid_lower.contains("controlcenter")
        || aid_lower.contains("notificationcenter")
        || aid_lower.contains("clockbutton")
        || aid_lower.contains("volume")
        || aid_lower.contains("network")
    {
        return false;
    }
    class_name == "SystemTray.NotifyIconView"
        || (is_button && (aid_lower.contains("notifyicon") || aid_lower.contains("overflowicon")))
}

/// Pure positioning math placing `TopLevelWindowForOverflowXamlIsland` centered over the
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

/// Finds the native Windows 11 overflow XAML island window, if created.
pub fn find_native_overflow_hwnd() -> Option<HWND> {
    unsafe {
        FindWindowW(w!("TopLevelWindowForOverflowXamlIsland"), PCWSTR::null())
            .ok()
            .filter(|h| !h.is_invalid())
    }
}

/// Returns `true` when the native overflow window is visibly shown and non-trivial in size.
pub fn is_native_overflow_visible() -> bool {
    let Some(hwnd) = find_native_overflow_hwnd() else {
        return false;
    };
    if !unsafe { IsWindowVisible(hwnd).as_bool() } || is_window_cloaked(hwnd) {
        return false;
    }
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect).is_err() } {
        return false;
    }
    let r = RectPx::from(rect);
    r.width() > 32 && r.height() > 32
}

fn invoke_uia_element(el: &IUIAutomationElement) -> bool {
    if let Ok(invoke) =
        unsafe { el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }
    {
        if unsafe { invoke.Invoke().is_ok() } {
            return true;
        }
    }
    if let Ok(legacy) = unsafe {
        el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
            UIA_LegacyIAccessiblePatternId,
        )
    } {
        if unsafe { legacy.DoDefaultAction().is_ok() } {
            return true;
        }
    }
    false
}

fn send_synthetic_right_click() {
    let inputs = [
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: MOUSEEVENTF_RIGHTDOWN,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: MOUSEEVENTF_RIGHTUP,
                    ..Default::default()
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

/// Lazily initializes `IUIAutomation` with tight timeouts and manages both Variant A
/// (native overflow flyout) and Variant B (fallback Fluent popup of UIA tray icons).
pub struct OverflowTrayBridge {
    uia: Option<IUIAutomation>,
    fallback_entries: Vec<OverflowIconEntry>,
}

impl Default for OverflowTrayBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl OverflowTrayBridge {
    pub fn new() -> Self {
        Self {
            uia: None,
            fallback_entries: Vec::new(),
        }
    }

    pub fn reset_cache(&mut self) {
        self.fallback_entries.clear();
        self.uia = None;
    }

    pub fn clear_fallback_entries(&mut self) {
        self.fallback_entries.clear();
    }

    fn ensure_uia(&mut self) -> Option<IUIAutomation> {
        if let Some(existing) = &self.uia {
            return Some(existing.clone());
        }
        let created = unsafe {
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                .or_else(|_| {
                    CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                })
        };
        match created {
            Ok(uia) => {
                if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
                    let _ = unsafe { uia2.SetConnectionTimeout(UIA_TIMEOUT_MS) };
                    let _ = unsafe { uia2.SetTransactionTimeout(UIA_TIMEOUT_MS) };
                }
                self.uia = Some(uia.clone());
                Some(uia)
            }
            Err(err) => {
                debug!(error = %err, "Failed to initialize IUIAutomation for overflow bridge");
                None
            }
        }
    }

    /// Variant A: invokes the Windows 11 chevron button inside `Shell_TrayWnd` via UIA.
    pub fn try_invoke_native_chevron(&mut self) -> bool {
        let tray_hwnd = match unsafe { FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) } {
            Ok(h) if !h.is_invalid() => h,
            _ => {
                debug!("Shell_TrayWnd not found for UIA chevron invoke");
                return false;
            }
        };

        let Some(uia) = self.ensure_uia() else {
            return false;
        };
        let root = match unsafe { uia.ElementFromHandle(tray_hwnd) } {
            Ok(el) => el,
            Err(err) => {
                debug!(error = %err, "UIA ElementFromHandle(Shell_TrayWnd) failed");
                return false;
            }
        };
        let cond = match unsafe { uia.CreateTrueCondition() } {
            Ok(c) => c,
            Err(err) => {
                debug!(error = %err, "UIA CreateTrueCondition failed");
                return false;
            }
        };
        let all = match unsafe { root.FindAll(TreeScope_Descendants, &cond) } {
            Ok(arr) => arr,
            Err(err) => {
                debug!(error = %err, "UIA FindAll(Shell_TrayWnd) failed");
                return false;
            }
        };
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
            let name = unsafe { el.CurrentName() }
                .map(|b| b.to_string())
                .unwrap_or_default();
            let is_button = unsafe { el.CurrentControlType() }
                .is_ok_and(|ct| ct == UIA_ButtonControlTypeId);

            if is_chevron_uia_candidate(&cls, &aid, &name, is_button) {
                let invoked = invoke_uia_element(&el);
                debug!(
                    %cls,
                    %aid,
                    %name,
                    invoked,
                    "Matched tray chevron button in Shell_TrayWnd UIA tree"
                );
                return invoked;
            }
        }

        debug!(scanned = len, "Tray chevron button not found in Shell_TrayWnd UIA tree");
        false
    }

    /// Repositions `TopLevelWindowForOverflowXamlIsland` strictly above the clicked `^` anchor.
    pub fn reposition_native_overflow(&self, anchor: &PendingOverflowAnchor) -> bool {
        let Some(hwnd) = find_native_overflow_hwnd() else {
            return false;
        };
        if !unsafe { IsWindowVisible(hwnd).as_bool() } {
            return false;
        }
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
        if let Err(err) = res {
            debug!(error = %err, "SetWindowPos failed for TopLevelWindowForOverflowXamlIsland");
            return false;
        }
        debug!(?overflow_rect, ?target, "Repositioned native overflow flyout");
        true
    }

    fn scan_window_for_icons(
        uia: &IUIAutomation,
        hwnd: HWND,
        out: &mut Vec<OverflowIconEntry>,
    ) {
        let Ok(root) = (unsafe { uia.ElementFromHandle(hwnd) }) else {
            return;
        };
        let Ok(cond) = (unsafe { uia.CreateTrueCondition() }) else {
            return;
        };
        let Ok(all) = (unsafe { root.FindAll(TreeScope_Descendants, &cond) }) else {
            return;
        };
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
            let name = unsafe { el.CurrentName() }
                .map(|b| b.to_string())
                .unwrap_or_default();
            let is_button = unsafe { el.CurrentControlType() }
                .is_ok_and(|ct| ct == UIA_ButtonControlTypeId);

            if !is_notify_icon_uia_candidate(&cls, &aid, &name, is_button) {
                continue;
            }
            let pid = unsafe { el.CurrentProcessId() }
                .ok()
                .filter(|&p| p > 0)
                .map(|p| p as u32)
                .unwrap_or(0);
            let exe_path = if pid != 0 {
                process_image_path(pid)
            } else {
                None
            };
            if out.iter().any(|existing| existing.name == name) {
                continue;
            }
            out.push(OverflowIconEntry {
                name: name.trim().to_string(),
                pid,
                exe_path,
                element: el,
            });
        }
    }

    /// Variant B fallback: enumerates hidden tray icons via UIA from the overflow island
    /// (and `Shell_TrayWnd` overflow panel if present) and caches their handles for invocation.
    pub fn collect_fallback_overflow_icons(&mut self) -> &[OverflowIconEntry] {
        self.fallback_entries.clear();
        let Some(uia) = self.ensure_uia() else {
            return &self.fallback_entries;
        };

        let mut collected = Vec::new();
        if let Some(ov_hwnd) = find_native_overflow_hwnd() {
            Self::scan_window_for_icons(&uia, ov_hwnd, &mut collected);
        }
        if collected.is_empty() {
            if let Ok(tray_hwnd) = unsafe { FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) } {
                if !tray_hwnd.is_invalid() {
                    Self::scan_window_for_icons(&uia, tray_hwnd, &mut collected);
                }
            }
        }
        debug!(count = collected.len(), "Collected fallback UIA overflow tray icons");
        self.fallback_entries = collected;
        &self.fallback_entries
    }

    /// Invokes a previously collected fallback tray icon (`left` or `right` click).
    pub fn invoke_fallback_icon(&self, index: usize, right_click: bool) -> bool {
        let Some(entry) = self.fallback_entries.get(index) else {
            return false;
        };
        if !right_click {
            return invoke_uia_element(&entry.element);
        }

        let mut pt = windows::Win32::Foundation::POINT::default();
        let has_point = unsafe { entry.element.GetClickablePoint(&mut pt) }
            .is_ok_and(|ok| ok.as_bool());
        if has_point {
            unsafe {
                let _ = SetCursorPos(pt.x, pt.y);
            }
            send_synthetic_right_click();
            return true;
        }
        if let Ok(rect) = unsafe { entry.element.CurrentBoundingRectangle() } {
            let r = RectPx::from(rect);
            if r.width() > 0 && r.height() > 0 {
                unsafe {
                    let _ = SetCursorPos(r.left + r.width() / 2, r.top + r.height() / 2);
                }
                send_synthetic_right_click();
                return true;
            }
        }
        invoke_uia_element(&entry.element)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chevron_and_notify_icon_classifiers() {
        assert!(is_chevron_uia_candidate("SystemTray.ChevronIconView", "", "", false));
        assert!(is_chevron_uia_candidate("", "ChevronButton", "", true));
        assert!(is_chevron_uia_candidate("", "", "Отображать скрытые значки", true));
        assert!(is_chevron_uia_candidate("", "", "Show hidden icons", true));
        assert!(!is_chevron_uia_candidate("SystemTray.NotifyIconView", "", "Discord", true));

        assert!(is_notify_icon_uia_candidate(
            "SystemTray.NotifyIconView",
            "NotifyIcon_1",
            "Discord",
            true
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
}
