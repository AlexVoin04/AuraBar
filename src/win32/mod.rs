pub mod app_visibility;
pub mod autostart;
pub mod dpi;
pub mod dwm;
pub mod failsafe;
pub mod monitor;
pub mod single_instance;
pub mod window_util;

use std::ffi::c_void;
use std::mem::size_of;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenUIAccess, TOKEN_QUERY};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::WindowsAndMessaging::WM_APP;

struct OwnedToken(HANDLE);

impl Drop for OwnedToken {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Returns `true` when the current process token has `TokenUIAccess` enabled
/// (required by Windows 11 for `ZBID_UIACCESS` topmost placement above Task View).
pub fn is_uiaccess_enabled() -> bool {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let owned = OwnedToken(token);

    let mut ui_access = 0u32;
    let mut return_len = 0u32;
    let res = unsafe {
        GetTokenInformation(
            owned.0,
            TokenUIAccess,
            Some((&mut ui_access as *mut u32).cast::<c_void>()),
            size_of::<u32>() as u32,
            &mut return_len,
        )
    };
    res.is_ok() && ui_access != 0
}

/// Formats the diagnostic status string for `is_uiaccess_enabled()`.
pub fn uiaccess_status_text(enabled: bool) -> &'static str {
    if enabled {
        "enabled (ZBID_UIACCESS)"
    } else {
        "disabled (ZBID_DESKTOP — Task View overlay requires Program Files signed uiaccess build)"
    }
}

/// Posted by `ConfigWatcher` when `config.toml` changes on disk.
pub const WM_APP_CONFIG_RELOADED: u32 = WM_APP + 1;

/// Reserved for internal emergency exit signaling (e.g., future tray menu or IPC).
pub const WM_APP_EMERGENCY_EXIT: u32 = WM_APP + 2;

/// Posted by the `SetWinEventHook` callback when new window events are queued.
pub const WM_APP_WIN_EVENT: u32 = WM_APP + 3;

/// Posted by `SegmentWindow` when pointer or click events are queued for the coordinator.
pub const WM_APP_SEGMENT_EVENT: u32 = WM_APP + 4;

/// Posted by `EdgeTriggerWindow` when the cursor enters or leaves a 2px bottom trigger strip.
pub const WM_APP_TRIGGER_EVENT: u32 = WM_APP + 5;

/// Posted by `SegmentWindow` when `WM_DPICHANGED` reports a DPI change on a monitor.
pub const WM_APP_DPI_CHANGED: u32 = WM_APP + 6;

/// Posted by `IAppVisibilityEvents::LauncherVisibilityChange` when Windows Start menu visibility changes.
pub const WM_APP_LAUNCHER_VISIBILITY: u32 = WM_APP + 7;

/// Posted by background CoreAudio / NetworkListManager COM callbacks to the UI coordinator.
pub const WM_APP_TRAY_EVENT: u32 = WM_APP + 8;

/// Posted by `failsafe` (e.g. after waking/sleeping `Shell_TrayWnd`) to schedule a non-blocking
/// work-area verification timer on the coordinator window.
pub const WM_APP_WORK_AREA_VERIFY: u32 = WM_APP + 9;

/// Posted by the temporary pinned-tray context-menu WinEvent hook to notify the coordinator
/// when an external menu opens or closes after RMB on a pinned icon.
pub const WM_APP_PINNED_MENU_EVENT: u32 = WM_APP + 10;

/// One-shot post-loop-start message triggering the initial `TaskbarCreated` broadcast
/// outside any `RefCell` borrow when `TrayIconHost` is active.
pub const WM_APP_TRAY_HOST_INIT: u32 = WM_APP + 11;

/// Posted by `AuraBarSettingsWindow` when the user edits settings (live preview or persisted save).
pub const WM_APP_SETTINGS_APPLIED: u32 = WM_APP + 12;

/// Posted by `AppCoordinator` after `AuraBarPopupMenuWindow` closes to open/focus
/// `AuraBarSettingsWindow` on the next message-loop tick outside any popup or `RefCell` borrow.
pub const WM_APP_OPEN_SETTINGS: u32 = WM_APP + 13;

/// Posted by background `MonitorSampler` when visible left-segment metrics or sensor availability changed.
pub const WM_APP_MONITOR_UPDATED: u32 = WM_APP + 14;

/// Posted by `AuraBarMonitorFlyout` when the card closes (`wparam = hmonitor_raw`).
pub const WM_APP_MONITOR_FLYOUT_CLOSED: u32 = WM_APP + 15;

/// Posted by `AuraBarMonitorFlyout` when a header action button is clicked
/// (`wparam = MONITOR_FLYOUT_ACTION_*`, `lparam = hmonitor_raw`).
pub const WM_APP_MONITOR_FLYOUT_ACTION: u32 = WM_APP + 16;

pub const MONITOR_FLYOUT_ACTION_TASKMGR: usize = 1;
pub const MONITOR_FLYOUT_ACTION_RESMON: usize = 2;
pub const MONITOR_FLYOUT_ACTION_SETTINGS: usize = 3;

/// `WM_APP_TRAY_EVENT` payload: default endpoint volume level or mute state changed.
pub const TRAY_EVENT_VOLUME_CHANGED: usize = 1;

/// `WM_APP_TRAY_EVENT` payload: audio endpoints added, removed, or default device changed.
pub const TRAY_EVENT_AUDIO_DEVICE_CHANGED: usize = 2;

/// `WM_APP_TRAY_EVENT` payload: network connectivity changed via `INetworkListManagerEvents`.
pub const TRAY_EVENT_NETWORK_CHANGED: usize = 3;

/// `WM_APP_TRAY_EVENT` payload: native `TrayIconHost` received `WM_COPYDATA` icon updates.
pub const TRAY_EVENT_HOST_CHANGED: usize = 5;

/// `WM_APP_TRAY_EVENT` payload: `HKCU\Control Panel\NotifyIconSettings` registry changed.
pub const TRAY_EVENT_NOTIFY_SETTINGS_CHANGED: usize = 6;

/// Extra info tag attached to AuraBar's synthetic `SendInput` mouse events so own windows
/// can recognize and ignore self-injected clicks via `GetMessageExtraInfo()`.
pub const AURABAR_SYNTHETIC_INPUT_TAG: usize = 0x4155_5241;

/// Encodes a Rust `&str` as a null-terminated UTF-16 buffer for Win32 `*W` APIs.
pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Decodes a null-terminated UTF-16 slice (such as `MONITORINFOEXW::szDevice`).
pub fn wide_slice_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uiaccess_status_formatting_and_probe() {
        assert_eq!(uiaccess_status_text(true), "enabled (ZBID_UIACCESS)");
        assert_eq!(
            uiaccess_status_text(false),
            "disabled (ZBID_DESKTOP — Task View overlay requires Program Files signed uiaccess build)"
        );
        // Smoke check that querying the current process token never panics.
        let _ = is_uiaccess_enabled();
    }
}
