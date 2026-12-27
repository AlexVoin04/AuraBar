//! Event-driven pinned tray icon watcher (`HKCU\Control Panel\NotifyIconSettings`) and
//! temporary context-menu WinEvent monitor for pinned icons on AuraBar's right segment.
//!
//! Strictly 0% CPU when idle:
//! - `NotifyIconSettingsWatcher` blocks on `WaitForMultipleObjects(&[stop_event, reg_event])`
//!   with `RegNotifyChangeKeyValue(..., fAsynchronous = true)` and posts
//!   `WM_APP_TRAY_EVENT(TRAY_EVENT_NOTIFY_SETTINGS_CHANGED)` to the coordinator UI thread.
//! - `PinnedMenuMonitor` installs a scoped `SetWinEventHook` ONLY while an external context menu
//!   launched via RMB on a pinned icon is active, and unhooks immediately on close.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;
use std::thread::{self, JoinHandle};

use tracing::{debug, warn};
use windows::core::{GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HANDLE, HWND, LPARAM, WAIT_FAILED,
    WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegNotifyChangeKeyValue, RegOpenKeyExW, RegQueryValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_NOTIFY, KEY_READ, REG_BINARY, REG_DWORD, REG_EXPAND_SZ,
    REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};
use windows::Win32::UI::WindowsAndMessaging::{
    PostMessageW, CHILDID_SELF, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MENUPOPUPEND,
    EVENT_SYSTEM_MENUPOPUPSTART, OBJID_WINDOW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

use crate::taskbar::jumplist::expand_env_vars;
use crate::win32::monitor::RectPx;
use crate::win32::{
    to_wide_null, wide_slice_to_string, TRAY_EVENT_NOTIFY_SETTINGS_CHANGED,
    WM_APP_PINNED_MENU_EVENT, WM_APP_TRAY_EVENT,
};

const NOTIFY_ICON_SETTINGS_SUBKEY: &str = "Control Panel\\NotifyIconSettings";
const REG_BURST_COALESCE_MS: u32 = 50;
const MAX_PINNED_MENU_EVENTS: usize = 128;
const MAX_NOTIFY_ICON_SUBKEYS: u32 = 512;
const MAX_ICON_SNAPSHOT_BYTES: usize = 1024 * 1024;

/// Vertical clearance (`4 px`) above the right AuraBar segment reserved for external tray menus.
pub const TRAY_MENU_FLOOR_GAP_PX: i32 = 4;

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
    if buf.is_empty() {
        None
    } else {
        Some(buf)
    }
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

#[derive(Clone, Copy)]
struct SendHandle(isize);
// SAFETY: Win32 kernel event HANDLE is safe to signal/wait across threads.
unsafe impl Send for SendHandle {}

#[derive(Clone, Copy)]
struct SendHwnd(isize);
// SAFETY: Win32 PostMessageW is explicitly documented as thread-safe for valid HWNDs.
unsafe impl Send for SendHwnd {}

/// Watches `HKCU\Control Panel\NotifyIconSettings` using `RegNotifyChangeKeyValue` +
/// `WaitForMultipleObjects` on a dedicated blocking thread (0% CPU when idle).
pub struct NotifyIconSettingsWatcher {
    stop_event: HANDLE,
    thread: Option<JoinHandle<()>>,
}

impl NotifyIconSettingsWatcher {
    pub fn start(target_hwnd: HWND) -> Option<Self> {
        if target_hwnd.is_invalid() {
            return None;
        }
        // SAFETY: Creating a manual-reset unnamed event for graceful thread shutdown.
        let stop_event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(h) => h,
            Err(err) => {
                warn!(error = %err, "Failed to create NotifyIconSettings watcher stop event");
                return None;
            }
        };

        let send_stop = SendHandle(stop_event.0 as isize);
        let send_hwnd = SendHwnd(target_hwnd.0 as isize);

        let thread = thread::Builder::new()
            .name("aurabar-tray-reg-watch".to_string())
            .spawn(move || {
                run_registry_watch_loop(send_stop, send_hwnd);
            });

        match thread {
            Ok(handle) => {
                debug!(
                    subkey = NOTIFY_ICON_SETTINGS_SUBKEY,
                    "Started Win32 NotifyIconSettings registry watcher"
                );
                Some(Self {
                    stop_event,
                    thread: Some(handle),
                })
            }
            Err(err) => {
                warn!(error = %err, "Failed to spawn NotifyIconSettings watcher thread");
                unsafe {
                    let _ = CloseHandle(stop_event);
                }
                None
            }
        }
    }
}

impl Drop for NotifyIconSettingsWatcher {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop_event);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        unsafe {
            let _ = CloseHandle(self.stop_event);
        }
    }
}

fn run_registry_watch_loop(send_stop: SendHandle, send_hwnd: SendHwnd) {
    let stop_event = HANDLE(send_stop.0 as *mut _);
    let target_hwnd = HWND(send_hwnd.0 as *mut _);

    let subkey_wide = to_wide_null(NOTIFY_ICON_SETTINGS_SUBKEY);
    let mut hkey = HKEY::default();
    let open_res = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_wide.as_ptr()),
            Some(0),
            KEY_NOTIFY,
            &mut hkey,
        )
    };
    if open_res != ERROR_SUCCESS || hkey.is_invalid() {
        warn!(
            subkey = NOTIFY_ICON_SETTINGS_SUBKEY,
            code = open_res.0,
            "Failed to open HKCU\\Control Panel\\NotifyIconSettings for KEY_NOTIFY; watcher disabled"
        );
        return;
    }

    // Auto-reset kernel event signaled asynchronously by RegNotifyChangeKeyValue.
    let reg_event = match unsafe { CreateEventW(None, false, false, PCWSTR::null()) } {
        Ok(h) => h,
        Err(err) => {
            warn!(error = %err, "Failed to create registry notify event");
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            return;
        }
    };

    let notify_filter = REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET;
    let handles = [stop_event, reg_event];

    loop {
        let arm_res = unsafe {
            RegNotifyChangeKeyValue(hkey, true, notify_filter, Some(reg_event), true)
        };
        if arm_res != ERROR_SUCCESS {
            warn!(
                code = arm_res.0,
                "RegNotifyChangeKeyValue failed; stopping NotifyIconSettings watcher"
            );
            break;
        }

        let wait_res = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if wait_res == WAIT_OBJECT_0 {
            break;
        }
        if wait_res == WAIT_FAILED {
            warn!("NotifyIconSettings watcher WaitForMultipleObjects failed");
            break;
        }

        // Briefly coalesce bursts of registry updates while staying responsive to stop_event.
        let coalesce = unsafe { WaitForSingleObject(stop_event, REG_BURST_COALESCE_MS) };
        if coalesce == WAIT_OBJECT_0 {
            break;
        }
        if coalesce != WAIT_TIMEOUT {
            break;
        }

        if let Err(err) = unsafe {
            PostMessageW(
                Some(target_hwnd),
                WM_APP_TRAY_EVENT,
                WPARAM(TRAY_EVENT_NOTIFY_SETTINGS_CHANGED),
                LPARAM(0),
            )
        } {
            debug!(error = %err, "Failed to post WM_APP_TRAY_EVENT(TRAY_EVENT_NOTIFY_SETTINGS_CHANGED)");
            break;
        }
    }

    unsafe {
        let _ = CloseHandle(reg_event);
        let _ = RegCloseKey(hkey);
    }
}

/// Raw WinEvent forwarded by [`PinnedMenuMonitor`] while an external context menu opened via
/// RMB on a pinned icon is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinnedMenuWinEvent {
    pub event: u32,
    pub hwnd_raw: isize,
}

thread_local! {
    static PINNED_MENU_TARGET_HWND: Cell<isize> = const { Cell::new(0) };
    static PINNED_MENU_POSTED: Cell<bool> = const { Cell::new(false) };
    static PINNED_MENU_QUEUE: RefCell<VecDeque<PinnedMenuWinEvent>> =
        const { RefCell::new(VecDeque::new()) };
}

/// Drains queued WinEvents posted by [`PinnedMenuMonitor`].
pub fn drain_pinned_menu_events() -> Vec<PinnedMenuWinEvent> {
    PINNED_MENU_POSTED.with(|f| f.set(false));
    PINNED_MENU_QUEUE.with(|q| q.borrow_mut().drain(..).collect())
}

unsafe extern "system" fn pinned_menu_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    let is_menu_or_fg = matches!(
        event,
        EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_MENUPOPUPSTART | EVENT_SYSTEM_MENUPOPUPEND
    );
    if !is_menu_or_fg
        && (id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 || hwnd.is_invalid())
    {
        return;
    }

    let target_raw = PINNED_MENU_TARGET_HWND.with(Cell::get);
    if target_raw == 0 {
        return;
    }

    PINNED_MENU_QUEUE.with(|q| {
        let mut queue = q.borrow_mut();
        if queue.len() >= MAX_PINNED_MENU_EVENTS {
            queue.pop_front();
        }
        queue.push_back(PinnedMenuWinEvent {
            event,
            hwnd_raw: hwnd.0 as isize,
        });
    });

    if !PINNED_MENU_POSTED.with(|f| f.replace(true)) {
        let target = HWND(target_raw as *mut _);
        let _ = PostMessageW(Some(target), WM_APP_PINNED_MENU_EVENT, WPARAM(0), LPARAM(0));
    }
}

/// Window classes that must never be latched as an external tray context menu popup (tooltips,
/// shadows, IME overlays, desktop/shell taskbars, InputSwitcher, or any `AuraBar*` window).
const IGNORED_PINNED_MENU_CLASSES: &[&str] = &[
    "tooltips_class32",
    "SysShadow",
    "MSCTFIME UI",
    "IME",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "TopLevelWindowForOverflowXamlIsland",
    "NotifyIconOverflowWindow",
    "Progman",
    "WorkerW",
    "CabinetWClass",
    "Shell_InputSwitchTopLevelWindow",
    "InputSwitchWindow",
    "Shell_InputSwitchDismissOverlayWindow",
];

/// Pure filter rejecting non-menu transient/service windows when monitoring pinned tray RMB popups.
pub fn is_ignored_pinned_menu_class(class_name: &str) -> bool {
    let trimmed = class_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("AuraBar"))
        || IGNORED_PINNED_MENU_CLASSES
            .iter()
            .any(|&ignored| ignored.eq_ignore_ascii_case(trimmed))
}

/// Scoped WinEvent hook monitoring external context menu open/close events ONLY while a pinned
/// tray icon's RMB context menu session is active (0% CPU when idle).
pub struct PinnedMenuMonitor {
    hooks: Vec<HWINEVENTHOOK>,
}

impl PinnedMenuMonitor {
    pub fn start(coordinator_hwnd: HWND) -> Self {
        PINNED_MENU_TARGET_HWND.with(|c| c.set(coordinator_hwnd.0 as isize));
        PINNED_MENU_POSTED.with(|f| f.set(false));
        PINNED_MENU_QUEUE.with(|q| q.borrow_mut().clear());

        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let ranges = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MENUPOPUPSTART, EVENT_SYSTEM_MENUPOPUPEND),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ];
        let mut hooks = Vec::with_capacity(ranges.len());
        for (min_ev, max_ev) in ranges {
            let h = unsafe {
                SetWinEventHook(
                    min_ev,
                    max_ev,
                    None,
                    Some(pinned_menu_win_event_proc),
                    0,
                    0,
                    flags,
                )
            };
            if !h.is_invalid() {
                hooks.push(h);
            }
        }
        Self { hooks }
    }
}

impl Drop for PinnedMenuMonitor {
    fn drop(&mut self) {
        for hook in self.hooks.drain(..) {
            if !hook.is_invalid() {
                unsafe {
                    let _ = UnhookWinEvent(hook);
                }
            }
        }
        PINNED_MENU_TARGET_HWND.with(|c| c.set(0));
        PINNED_MENU_POSTED.with(|f| f.set(false));
        PINNED_MENU_QUEUE.with(|q| q.borrow_mut().clear());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_and_known_folder_expansion() {
        let g = parse_guid_braced("{6D809377-6AF0-444B-8957-A3773F02200E}").expect("valid guid");
        assert_eq!(g.data1, 0x6D80_9377);
        assert_eq!(g.data2, 0x6AF0);
        assert_eq!(g.data3, 0x444B);
        assert_eq!(g.data4, [0x89, 0x57, 0xA3, 0x77, 0x3F, 0x02, 0x20, 0x0E]);
        assert!(parse_guid_braced("6D809377-6AF0-444B-8957-A3773F02200E").is_none());
        assert!(parse_guid_braced("{invalid}").is_none());

        let expanded = expand_known_folder_prefix_with(
            "\"{6D809377-6AF0-444B-8957-A3773F02200E}/App/foo.exe\"",
            |id| {
                if id == "{6D809377-6AF0-444B-8957-A3773F02200E}" {
                    Some("C:\\Program Files\\".to_string())
                } else {
                    None
                }
            },
        );
        assert_eq!(expanded, "C:\\Program Files\\App\\foo.exe");

        let unchanged = expand_known_folder_prefix_with("C:\\Tools\\app.exe", |_| None);
        assert_eq!(unchanged, "C:\\Tools\\app.exe");
    }

    #[test]
    fn system_duplicate_and_ignore_filters() {
        assert!(is_system_duplicate_reg_entry(
            Some("{7820ae73-23e3-4229-82c1-e41cb67d5b9c}"),
            None
        ));
        assert!(is_system_duplicate_reg_entry(
            None,
            Some("C:\\Windows\\System32\\SndVolSSO.dll")
        ));
        assert!(!is_system_duplicate_reg_entry(
            Some("{BA82E2DC-F405-47AD-B032-CF0FAA0E3933}"),
            Some("C:\\Windows\\System32\\SecurityHealthSystray.exe")
        ));

        let ignore = vec!["Steam".to_string(), "  ".to_string()];
        assert!(matches_overflow_ignore("steam client", &ignore));
        assert!(!matches_overflow_ignore("Telegram", &ignore));
        assert!(!matches_overflow_ignore("", &ignore));
    }

    #[test]
    fn tray_menu_floor_and_reposition_math() {
        let mon = RectPx::new(0, 0, 1920, 1080);
        let right = RectPx::new(1500, 1026, 1908, 1072);
        let floor = compute_tray_menu_floor_y(right, mon);
        assert_eq!(floor, 1022);

        // Menu extending under right segment is lifted so bottom sits at floor.
        let low_menu = RectPx::new(1600, 800, 1820, 1060);
        assert_eq!(compute_repositioned_popup_top(low_menu, floor, mon), Some(762));

        // Menu already clearing the bar returns None.
        let ok_menu = RectPx::new(1600, 700, 1820, 1022);
        assert_eq!(compute_repositioned_popup_top(ok_menu, floor, mon), None);

        // Tall menu exceeding monitor height is never shifted off-screen.
        let tall_menu = RectPx::new(1600, 0, 1820, 1080);
        assert_eq!(compute_repositioned_popup_top(tall_menu, floor, mon), None);
    }

    #[test]
    fn ignored_pinned_menu_classes_reject_tooltips_shadows_and_shell_chrome() {
        for cls in [
            "tooltips_class32",
            "SysShadow",
            "MSCTFIME UI",
            "IME",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "TopLevelWindowForOverflowXamlIsland",
            "NotifyIconOverflowWindow",
            "Progman",
            "WorkerW",
            "CabinetWClass",
            "Shell_InputSwitchTopLevelWindow",
            "InputSwitchWindow",
            "Shell_InputSwitchDismissOverlayWindow",
            "AuraBarSegmentWindow",
            "AuraBarTooltipWindow",
            "AuraBarPopupMenuWindow",
            "AuraBarOverflowPopupWindow",
        ] {
            assert!(
                is_ignored_pinned_menu_class(cls),
                "expected {cls} to be ignored as a pinned menu candidate"
            );
        }

        for menu_cls in [
            "#32768",
            "Xaml_WindowedPopupClass",
            "Qt5152QWindowPopupDropShadowSaveBits",
            "Chrome_WidgetWin_1",
        ] {
            assert!(
                !is_ignored_pinned_menu_class(menu_cls),
                "real menu class {menu_cls} must be allowed"
            );
        }
    }
}
