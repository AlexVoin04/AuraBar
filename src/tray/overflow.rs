//! Hybrid user-space bridge for Windows 11 and classic/StartAllBack hidden tray icons (`^`).
//!
//! Supports both:
//! - Windows 11 XAML tray (`SystemTray.ChevronIconView` + `TopLevelWindowForOverflowXamlIsland`
//!   + `SystemTray.NotifyIconView`),
//! - Classic / StartAllBack Win32 tray (`TrayNotifyWnd` -> `Button` / `SIBTrayButton` +
//!   `NotifyIconOverflowWindow` + `ToolbarWindow32`).
//!
//! Strategy:
//! - **Variant A (preferred):** invisibly wake `Shell_TrayWnd` if `SW_HIDE`, invoke the native
//!   chevron via cascaded UIA / `BM_CLICK`, and reposition the native overflow flyout strictly
//!   above the clicked AuraBar `^` button.
//! - **Variant B (automatic fallback):** if the native flyout still does not open, enumerate
//!   third-party tray icon items via UIA from overflow islands, `NotifyIconOverflowWindow`,
//!   `ToolbarWindow32`, and `Shell_TrayWnd` (excluding built-in system items) and render them
//!   inside AuraBar's dark Fluent popup with LMB/RMB forwarding.

use std::fmt::Write as _;
use std::mem::size_of;

use tracing::debug;
use windows::core::{w, BOOL, Interface, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, WPARAM};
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
    EnumChildWindows, FindWindowExW, FindWindowW, GetAncestor, GetDlgCtrlID, GetForegroundWindow,
    GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowRect, IsWindowVisible, PostMessageW,
    SendMessageTimeoutW, SetCursorPos, SetWindowPos, BM_CLICK, GA_ROOTOWNER, GWL_EXSTYLE,
    HWND_TOPMOST, LAYERED_WINDOW_ATTRIBUTES_FLAGS, SMTO_ABORTIFHUNG, SWP_NOACTIVATE,
    SWP_NOSIZE, WA_INACTIVE, WM_ACTIVATE, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT,
};

use crate::shyness::occlusion::is_explorer_exe;
use crate::win32::dpi::dip_to_px;
use crate::win32::monitor::RectPx;
use crate::win32::window_util::{
    is_window_cloaked, process_image_path, send_escape_key, window_class_name, window_title,
};

const UIA_TIMEOUT_MS: u32 = 400;
const OVERFLOW_ABOVE_BAR_GAP_DIP: f32 = 8.0;
const OVERFLOW_MONITOR_MARGIN_DIP: f32 = 6.0;
const MAX_UIA_DESCENDANTS: i32 = 512;
const MAX_OVERFLOW_HWNDS_PER_CLASS: usize = 16;
const CLASSIC_BM_CLICK_TIMEOUT_MS: u32 = 250;
const CLASSIC_CHEVRON_CTRL_ID: i32 = 1502;

const OVERFLOW_WINDOW_CLASSES: &[PCWSTR] = &[
    w!("TopLevelWindowForOverflowXamlIsland"),
    w!("NotifyIconOverflowWindow"),
];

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

#[derive(Clone)]
pub struct OverflowIconEntry {
    pub name: String,
    pub pid: u32,
    pub exe_path: Option<String>,
    element: IUIAutomationElement,
}

fn name_matches_chevron(name_lower: &str) -> bool {
    name_lower.contains("hidden icons")
        || name_lower.contains("скрытые значки")
        || name_lower.contains("отображать скрытые")
        || name_lower.contains("скрыть скрытые")
        || name_lower.contains("chevron")
}

/// Pure classifier rejecting built-in Windows system tray controls (clock, volume, network,
/// language, notifications, show desktop, battery, containers) while keeping 3rd-party apps.
pub fn is_system_tray_builtin_item(class_name: &str, automation_id: &str, name: &str) -> bool {
    if matches!(
        class_name,
        "SystemTray.OmniButton"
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
    ) {
        return true;
    }

    let aid_lower = automation_id.to_ascii_lowercase();
    const SYSTEM_AID_PARTS: &[&str] = &[
        "controlcenter",
        "notificationcenter",
        "actioncenter",
        "quicksettings",
        "clockbutton",
        "systemtray.clock",
        "trayclock",
        "dateandtime",
        "volume",
        "audio",
        "sound",
        "speaker",
        "network",
        "wifi",
        "ethernet",
        "netcenter",
        "inputindicator",
        "keyboardlayout",
        "language",
        "touchkeyboard",
        "penworkspace",
        "virtualtouchpad",
        "showdesktop",
        "trayshowdesktop",
        "battery",
        "power",
        "startbutton",
        "searchbutton",
        "taskviewbutton",
        "widgetsbutton",
        "copilot",
    ];
    if SYSTEM_AID_PARTS.iter().any(|p| aid_lower.contains(p)) {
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
    ) {
        return true;
    }

    const SYSTEM_NAME_PARTS: &[&str] = &[
        "system clock",
        "системные часы",
        "notification center",
        "центр уведомлений",
        "action center",
        "центр действий",
        "no new notifications",
        "новых уведомлений нет",
        "непрочитанные уведомления",
        "speakers:",
        "динамики:",
        "volume:",
        "громкость",
        "звук:",
        "headphones:",
        "наушники:",
        "микшер громкости",
        "internet access",
        "доступ к интернету",
        "no internet access",
        "нет доступа к интернету",
        "network:",
        "сеть:",
        "wi-fi:",
        "ethernet:",
        "раскладка",
        "keyboard layout",
        "touch keyboard",
        "сенсорная клавиатура",
        "tray input indicator",
        "show desktop",
        "свернуть все окна",
        "показать рабочий стол",
    ];
    if SYSTEM_NAME_PARTS.iter().any(|p| name_lower.contains(p)) {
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
        && class_name != "SystemTray.NotifyIconView"
        && !is_system_tray_builtin_item(class_name, automation_id, name)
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
pub fn is_notify_icon_uia_candidate_in_context(
    class_name: &str,
    automation_id: &str,
    name: &str,
    is_button: bool,
    ctx: TrayScanContext,
) -> bool {
    if name.trim().is_empty() {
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
        TrayScanContext::OverflowWindow => class_name == "SystemTray.NotifyIconView" || is_button,
        TrayScanContext::TrayToolbar => is_button,
        TrayScanContext::ShellTrayRoot => {
            class_name == "SystemTray.NotifyIconView"
                || (is_button
                    && (aid_lower.contains("notifyicon")
                        || aid_lower.contains("overflowicon")
                        || automation_id == "SystemTrayIcon"))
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
        let name = unsafe { el.CurrentName() }
            .map(|b| b.to_string())
            .unwrap_or_default();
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

/// Strictly read-only diagnostic dump of `Shell_TrayWnd`, overflow flyout windows, child HWNDs,
/// and UIA tray trees (used by `aurabar.exe --dump-tray-uia`).
pub fn dump_tray_uia_report() -> String {
    let mut out = String::new();
    let _ = writeln!(out, "=== AuraBar Tray UIA Diagnostic (read-only) ===");

    let tray_hwnd = unsafe { FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) }
        .ok()
        .filter(|h| !h.is_invalid());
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

    let mut bridge = OverflowTrayBridge::new();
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
        .collect_fallback_overflow_icons()
        .iter()
        .map(|e| format!("{} (pid={})", e.name, e.pid))
        .collect();
    let _ = writeln!(out, "Fallback icons found ({}):", icons.len());
    for ic in icons {
        let _ = writeln!(out, "  - {ic}");
    }

    out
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
        let uia = create_uia_client()?;
        self.uia = Some(uia.clone());
        Some(uia)
    }

    /// Variant A: invokes the Windows 11 / classic / StartAllBack chevron button inside
    /// `Shell_TrayWnd` using a prioritized UIA cascade followed by Win32 `TrayNotifyWnd` fallback.
    pub fn try_invoke_native_chevron(&mut self) -> bool {
        let tray_hwnd = match unsafe { FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) } {
            Ok(h) if !h.is_invalid() => h,
            _ => {
                debug!("Shell_TrayWnd not found for chevron invoke");
                return false;
            }
        };
        let tray_visible = unsafe { IsWindowVisible(tray_hwnd).as_bool() };
        debug!(
            hwnd = format_args!("0x{:X}", tray_hwnd.0 as isize),
            visible = tray_visible,
            "Starting cascaded tray chevron invoke"
        );

        let uia = self.ensure_uia();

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
                            let name = unsafe { el.CurrentName() }
                                .map(|b| b.to_string())
                                .unwrap_or_default();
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

    fn scan_window_for_icons(
        uia: &IUIAutomation,
        hwnd: HWND,
        ctx: TrayScanContext,
        out: &mut Vec<OverflowIconEntry>,
    ) -> usize {
        let before = out.len();
        let Ok(root) = (unsafe { uia.ElementFromHandle(hwnd) }) else {
            return 0;
        };
        let Ok(cond) = (unsafe { uia.CreateTrueCondition() }) else {
            return 0;
        };
        let Ok(all) = (unsafe { root.FindAll(TreeScope_Descendants, &cond) }) else {
            return 0;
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
            let raw_name = unsafe { el.CurrentName() }
                .map(|b| b.to_string())
                .unwrap_or_default();
            let name = raw_name.trim().to_string();
            let is_button = unsafe { el.CurrentControlType() }
                .is_ok_and(|ct| ct == UIA_ButtonControlTypeId);

            if !is_notify_icon_uia_candidate_in_context(&cls, &aid, &name, is_button, ctx) {
                continue;
            }
            if out.iter().any(|existing| existing.name == name) {
                continue;
            }
            let pid = unsafe { el.CurrentProcessId() }
                .ok()
                .filter(|&p| p > 0)
                .map(|p| p as u32)
                .unwrap_or(0);
            let raw_exe = if pid != 0 {
                process_image_path(pid)
            } else {
                None
            };
            // Tray icons hosted by explorer.exe should show the neutral app glyph rather than Explorer's folder icon.
            let exe_path = raw_exe.filter(|p| !is_explorer_exe(Some(p)));
            out.push(OverflowIconEntry {
                name,
                pid,
                exe_path,
                element: el,
            });
        }
        out.len() - before
    }

    /// Variant B fallback: enumerates third-party tray icons across Win11 XAML overflow islands,
    /// classic `NotifyIconOverflowWindow`, descendant `ToolbarWindow32` bars, and `Shell_TrayWnd`.
    pub fn collect_fallback_overflow_icons(&mut self) -> &[OverflowIconEntry] {
        self.fallback_entries.clear();
        let Some(uia) = self.ensure_uia() else {
            return &self.fallback_entries;
        };

        let mut collected = Vec::new();
        let mut xaml_ov_added = 0usize;
        let mut classic_ov_toolbar_added = 0usize;
        let mut classic_ov_added = 0usize;
        let mut tray_toolbar_added = 0usize;
        let mut shell_tray_added = 0usize;

        for ov_hwnd in find_all_hwnds_for_class(w!("TopLevelWindowForOverflowXamlIsland")) {
            xaml_ov_added += Self::scan_window_for_icons(
                &uia,
                ov_hwnd,
                TrayScanContext::OverflowWindow,
                &mut collected,
            );
        }

        for ov_hwnd in find_all_hwnds_for_class(w!("NotifyIconOverflowWindow")) {
            for tb in find_toolbar_children(ov_hwnd) {
                classic_ov_toolbar_added += Self::scan_window_for_icons(
                    &uia,
                    tb,
                    TrayScanContext::TrayToolbar,
                    &mut collected,
                );
            }
            classic_ov_added += Self::scan_window_for_icons(
                &uia,
                ov_hwnd,
                TrayScanContext::OverflowWindow,
                &mut collected,
            );
        }

        if let Ok(tray_hwnd) = unsafe { FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) } {
            if !tray_hwnd.is_invalid() {
                if let Ok(notify_hwnd) = unsafe {
                    FindWindowExW(Some(tray_hwnd), None, w!("TrayNotifyWnd"), PCWSTR::null())
                } {
                    if !notify_hwnd.is_invalid() {
                        for tb in find_toolbar_children(notify_hwnd) {
                            tray_toolbar_added += Self::scan_window_for_icons(
                                &uia,
                                tb,
                                TrayScanContext::TrayToolbar,
                                &mut collected,
                            );
                        }
                    }
                }
                shell_tray_added += Self::scan_window_for_icons(
                    &uia,
                    tray_hwnd,
                    TrayScanContext::ShellTrayRoot,
                    &mut collected,
                );
            }
        }

        debug!(
            xaml_ov_added,
            classic_ov_toolbar_added,
            classic_ov_added,
            tray_toolbar_added,
            shell_tray_added,
            total = collected.len(),
            "Collected fallback UIA overflow tray icons"
        );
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

        let is_offscreen = unsafe { entry.element.CurrentIsOffscreen() }
            .is_ok_and(|b| b.as_bool());
        if !is_offscreen {
            let mut pt = POINT::default();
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
        }
        invoke_uia_element(&entry.element)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
