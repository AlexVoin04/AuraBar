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
use std::mem::size_of;
use std::path::Path;

use tracing::debug;
use windows::core::{w, BOOL, GUID, Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, COLORREF, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HANDLE, HWND, LPARAM, POINT, RECT,
    WPARAM,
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
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement,
    IUIAutomationElement6, IUIAutomationInvokePattern, IUIAutomationLegacyIAccessiblePattern,
    TreeScope_Descendants, UIA_ButtonControlTypeId, UIA_InvokePatternId,
    UIA_LegacyIAccessiblePatternId, UIA_ListItemControlTypeId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEINPUT, VK_APPS,
};
use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, FindWindowExW, FindWindowW, GetAncestor, GetDlgCtrlID, GetForegroundWindow,
    GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowRect, IsWindowVisible, PostMessageW,
    SendMessageTimeoutW, SetCursorPos, SetWindowPos, BM_CLICK, GA_ROOTOWNER, GWL_EXSTYLE,
    HWND_TOPMOST, LAYERED_WINDOW_ATTRIBUTES_FLAGS, SMTO_ABORTIFHUNG, SWP_NOACTIVATE, SWP_NOSIZE,
    WA_INACTIVE, WM_ACTIVATE, WM_RBUTTONDOWN, WM_RBUTTONUP, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};

use crate::shyness::occlusion::is_explorer_exe;
use crate::taskbar::jumplist::{expand_env_vars, read_exe_version_strings};
use crate::win32::dpi::dip_to_px;
use crate::win32::failsafe::{wake_shell_tray_invisibly, with_shell_tray_hit_testable};
use crate::win32::monitor::RectPx;
use crate::win32::window_util::{
    display_name_from_path, is_uwp_aumid, is_window_cloaked, normalize_exe_path,
    process_image_path, send_escape_key, send_key_tap, window_class_name, window_title,
};
use crate::win32::{to_wide_null, wide_slice_to_string};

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

/// Read-only snapshot of one `HKCU\Control Panel\NotifyIconSettings\*` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyIconRegEntry {
    pub subkey: String,
    pub executable_path: String,
    pub resolved_exe_path: String,
    pub initial_tooltip: String,
    pub icon_guid: Option<String>,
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
    pub automation_id: String,
    pub pid: u32,
    pub exe_path: Option<String>,
    pub aumid: Option<String>,
    pub icon_snapshot: Option<Vec<u8>>,
    pub snapshot_cache_key: Option<String>,
    pub source_hwnd: HWND,
    pub source_ctx: TrayScanContext,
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
        } else {
            "none"
        }
    }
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
        let is_promoted = reg_query_dword(child.0, "IsPromoted").map(|v| v != 0);
        let publisher = reg_query_string(child.0, "Publisher");
        let icon_snapshot = reg_query_binary(child.0, "IconSnapshot", MAX_ICON_SNAPSHOT_BYTES);

        out.push(NotifyIconRegEntry {
            subkey,
            executable_path,
            resolved_exe_path,
            initial_tooltip,
            icon_guid,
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
    ) {
        return true;
    }

    let aid_lower = automation_id.to_ascii_lowercase();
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
    }
    if let Ok(el6) = el.cast::<IUIAutomationElement6>() {
        if let Ok(b) = unsafe { el6.CurrentFullDescription() } {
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

/// Strictly read-only diagnostic dump of `Shell_TrayWnd`, overflow flyout windows,
/// `NotifyIconSettings`, child HWNDs, and UIA tray trees (used by `aurabar.exe --dump-tray-uia`).
pub fn dump_tray_uia_report() -> String {
    let mut out = String::new();
    let _ = writeln!(out, "=== AuraBar Tray UIA Diagnostic (read-only) ===");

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
        .collect_fallback_overflow_icons(&[])
        .iter()
        .map(|e| {
            format!(
                "{} (pid={}, icon={}, exe={})",
                e.name,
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

    out
}

/// Lazily initializes `IUIAutomation` with tight timeouts and manages both Variant A
/// (native overflow flyout) and Variant B (fallback Fluent grid/list of UIA tray icons).
pub struct OverflowTrayBridge {
    uia: Option<IUIAutomation>,
    fallback_entries: Vec<OverflowIconEntry>,
    version_cache: HashMap<String, (Option<String>, Option<String>)>,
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
            version_cache: HashMap::new(),
        }
    }

    pub fn reset_cache(&mut self) {
        self.fallback_entries.clear();
        self.version_cache.clear();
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
        reg_entries: &[NotifyIconRegEntry],
        running: &[RunningProcessInfo],
        overflow_ignore: &[String],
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
            let mut name = read_uia_element_label(&el);
            let ct = unsafe { el.CurrentControlType() }.ok();
            let is_button = ct == Some(UIA_ButtonControlTypeId);
            let is_list_item = ct == Some(UIA_ListItemControlTypeId);
            let is_actionable_kind = is_button
                || cls == "SystemTray.NotifyIconView"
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

            let candidate_is_button = is_button || (ctx == TrayScanContext::OverflowWindow && is_list_item);
            if !is_notify_icon_uia_candidate_in_context(&cls, &aid, &name, candidate_is_button, ctx)
            {
                continue;
            }

            let matched_reg = match_notify_icon_entry(&name, &aid, reg_entries, running, |p| {
                Path::new(p).is_file()
            });
            let matched_proc = if matched_reg.is_none() {
                match_running_process(&name, &aid, running)
            } else {
                None
            };

            let matched_guid = matched_reg.and_then(|r| r.icon_guid.as_deref());
            let name_lower = name.to_lowercase();
            let alias_default_exe = well_known_tray_aliases(&name_lower)
                .and_then(|(_, _, default_path)| default_path.map(expand_notify_icon_path))
                .filter(|p| Path::new(p).is_file());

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

            if should_filter_overflow_item(
                &cls,
                &aid,
                &name,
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
                        matched_reg.and_then(|r| extract_windows_apps_aumid_hint(&r.resolved_exe_path))
                    })
            };

            let new_entry = OverflowIconEntry {
                name: name.clone(),
                automation_id: aid,
                pid: resolved_pid,
                exe_path,
                aumid,
                icon_snapshot,
                snapshot_cache_key,
                source_hwnd: hwnd,
                source_ctx: ctx,
                element: el.clone(),
            };

            let new_is_better_kind =
                is_button || cls == "SystemTray.NotifyIconView" || has_invoke_pattern(&el);
            let dup_idx = out.iter().position(|existing| {
                existing.name.eq_ignore_ascii_case(&name)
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
                    *existing = new_entry;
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
                }
                continue;
            }

            out.push(new_entry);
        }
        out.len() - before
    }

    /// Variant B fallback: enumerates third-party tray icons across Win11 XAML overflow islands,
    /// classic `NotifyIconOverflowWindow`, descendant `ToolbarWindow32` bars, and `Shell_TrayWnd`,
    /// enriching each entry with `NotifyIconSettings` / running process metadata.
    pub fn collect_fallback_overflow_icons(
        &mut self,
        overflow_ignore: &[String],
    ) -> &[OverflowIconEntry] {
        self.fallback_entries.clear();
        let Some(uia) = self.ensure_uia() else {
            return &self.fallback_entries;
        };

        let reg_entries = read_notify_icon_settings_registry();
        let running = collect_running_process_infos(&mut self.version_cache);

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
                &reg_entries,
                &running,
                overflow_ignore,
                &mut collected,
            );
        }

        for ov_hwnd in find_all_hwnds_for_class(w!("NotifyIconOverflowWindow")) {
            for tb in find_toolbar_children(ov_hwnd) {
                classic_ov_toolbar_added += Self::scan_window_for_icons(
                    &uia,
                    tb,
                    TrayScanContext::TrayToolbar,
                    &reg_entries,
                    &running,
                    overflow_ignore,
                    &mut collected,
                );
            }
            classic_ov_added += Self::scan_window_for_icons(
                &uia,
                ov_hwnd,
                TrayScanContext::OverflowWindow,
                &reg_entries,
                &running,
                overflow_ignore,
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
                                &reg_entries,
                                &running,
                                overflow_ignore,
                                &mut collected,
                            );
                        }
                    }
                }
                shell_tray_added += Self::scan_window_for_icons(
                    &uia,
                    tray_hwnd,
                    TrayScanContext::ShellTrayRoot,
                    &reg_entries,
                    &running,
                    overflow_ignore,
                    &mut collected,
                );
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

        let _ = wake_shell_tray_invisibly();

        // 1. Classic ToolbarWindow32 direct client-coordinate right-click messages.
        if entry.source_ctx == TrayScanContext::TrayToolbar && !entry.source_hwnd.is_invalid() {
            if let Ok(rect) = unsafe { entry.element.CurrentBoundingRectangle() } {
                let r = RectPx::from(rect);
                if r.width() > 0 && r.height() > 0 {
                    let mut pt = POINT {
                        x: r.left + r.width() / 2,
                        y: r.top + r.height() / 2,
                    };
                    if unsafe { ScreenToClient(entry.source_hwnd, &mut pt).as_bool() } {
                        let lp = LPARAM(((pt.y as i16 as u16 as usize) << 16 | (pt.x as i16 as u16 as usize)) as isize);
                        unsafe {
                            let _ = PostMessageW(
                                Some(entry.source_hwnd),
                                WM_RBUTTONDOWN,
                                WPARAM(MK_RBUTTON_FLAG),
                                lp,
                            );
                            let _ = PostMessageW(Some(entry.source_hwnd), WM_RBUTTONUP, WPARAM(0), lp);
                        }
                        return true;
                    }
                }
            }
        }

        // 2. On-screen UIA element right-click while Shell_TrayWnd is temporarily hit-testable (still alpha=0).
        let is_offscreen = unsafe { entry.element.CurrentIsOffscreen() }.is_ok_and(|b| b.as_bool());
        if !is_offscreen {
            let mut pt = POINT::default();
            let target_pt = if unsafe { entry.element.GetClickablePoint(&mut pt) }
                .is_ok_and(|ok| ok.as_bool())
            {
                Some((pt.x, pt.y))
            } else if let Ok(rect) = unsafe { entry.element.CurrentBoundingRectangle() } {
                let r = RectPx::from(rect);
                if r.width() > 0 && r.height() > 0 {
                    Some((r.left + r.width() / 2, r.top + r.height() / 2))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((tx, ty)) = target_pt {
                with_shell_tray_hit_testable(|| {
                    unsafe {
                        let _ = SetCursorPos(tx, ty);
                    }
                    send_synthetic_right_click();
                });
                return true;
            }
        }

        // 3. Keyboard context menu fallback (`SetFocus` + `VK_APPS`).
        if unsafe { entry.element.SetFocus().is_ok() } {
            send_key_tap(VK_APPS);
            return true;
        }

        // 4. Final fallback: default UIA invoke action.
        invoke_uia_element(&entry.element)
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
                "SystemTrayIcon",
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
}
