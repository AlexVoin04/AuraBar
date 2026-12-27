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
use std::thread::{self, JoinHandle};

use tracing::{debug, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, HANDLE, HWND, LPARAM, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    WPARAM,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegNotifyChangeKeyValue, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_NOTIFY,
    REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME,
};
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    PostMessageW, CHILDID_SELF, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MENUPOPUPEND,
    EVENT_SYSTEM_MENUPOPUPSTART, OBJID_WINDOW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

use crate::win32::{
    to_wide_null, TRAY_EVENT_NOTIFY_SETTINGS_CHANGED, WM_APP_PINNED_MENU_EVENT, WM_APP_TRAY_EVENT,
};

const NOTIFY_ICON_SETTINGS_SUBKEY: &str = "Control Panel\\NotifyIconSettings";
const REG_BURST_COALESCE_MS: u32 = 50;
const MAX_PINNED_MENU_EVENTS: usize = 128;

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

/// Pure helper deciding which `MainTray` items should still be merged into the `^` overflow grid.
///
/// - When `show_pinned_icons && any_right_segment_shows_pinned && max_pinned_icons > 0`:
///   the first `max_pinned_icons` items (already sorted left-to-right by `Rect.left`) are shown
///   directly on the right segment, so they are skipped here; any `MainTray` items beyond
///   `max_pinned_icons` remain in the returned `Vec` so no tray icon is ever lost.
/// - Otherwise: returns all `main_tray_items` unchanged.
pub fn select_main_tray_items_for_overflow_grid<T>(
    main_tray_items: Vec<T>,
    show_pinned_icons: bool,
    any_right_segment_shows_pinned: bool,
    max_pinned_icons: usize,
) -> Vec<T> {
    if !show_pinned_icons || !any_right_segment_shows_pinned || max_pinned_icons == 0 {
        return main_tray_items;
    }
    main_tray_items.into_iter().skip(max_pinned_icons).collect()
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
    use crate::tray::overflow::merge_and_deduplicate_tray_icons;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct MockTrayIcon {
        name: String,
        aid: String,
    }

    fn icon(name: &str) -> MockTrayIcon {
        MockTrayIcon {
            name: name.to_string(),
            aid: "NotifyItemIcon".to_string(),
        }
    }

    #[test]
    fn grid_deduplication_hides_first_n_pinned_and_keeps_overflow_beyond_limit() {
        let overflow = vec![icon("Steam"), icon("Discord")];
        let main_tray = vec![icon("OneDrive"), icon("360 Total Security"), icon("Telegram")];

        // show_pinned_icons = true, limit = 2 -> OneDrive & 360 stay on right segment;
        // Telegram (3rd, beyond max_pinned_icons=2) moves into the ^ grid so no icon is lost.
        let extra_main = select_main_tray_items_for_overflow_grid(main_tray.clone(), true, true, 2);
        let merged = merge_and_deduplicate_tray_icons(
            overflow.clone(),
            extra_main,
            |e| e.name.as_str(),
            |e| e.aid.as_str(),
            |_, _| {},
        );
        let names: Vec<&str> = merged.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Steam", "Discord", "Telegram"]);

        // show_pinned_icons = true, limit = 8 (larger than main_tray.len()) -> grid shows only Overflow.
        let extra_none = select_main_tray_items_for_overflow_grid(main_tray.clone(), true, true, 8);
        assert!(extra_none.is_empty());
        let merged_only_overflow = merge_and_deduplicate_tray_icons(
            overflow.clone(),
            extra_none,
            |e| e.name.as_str(),
            |e| e.aid.as_str(),
            |_, _| {},
        );
        let names_only_overflow: Vec<&str> =
            merged_only_overflow.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names_only_overflow, vec!["Steam", "Discord"]);

        // show_pinned_icons = false -> all MainTray icons are merged into the ^ grid as before.
        let all_main = select_main_tray_items_for_overflow_grid(main_tray.clone(), false, true, 8);
        let merged_all = merge_and_deduplicate_tray_icons(
            overflow.clone(),
            all_main,
            |e| e.name.as_str(),
            |e| e.aid.as_str(),
            |_, _| {},
        );
        let names_all: Vec<&str> = merged_all.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names_all,
            vec!["Steam", "Discord", "OneDrive", "360 Total Security", "Telegram"]
        );

        // When no right segment shows pinned icons (e.g. show_pinned_icons=true but
        // any_right_segment_shows_pinned=false), MainTray icons are still preserved in the grid.
        let kept_when_hidden =
            select_main_tray_items_for_overflow_grid(main_tray, true, false, 8);
        assert_eq!(kept_when_hidden.len(), 3);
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
