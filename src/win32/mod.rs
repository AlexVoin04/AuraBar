pub mod dpi;
pub mod dwm;
pub mod failsafe;
pub mod monitor;
pub mod single_instance;
pub mod window_util;

use windows::Win32::UI::WindowsAndMessaging::WM_APP;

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

/// Encodes a Rust `&str` as a null-terminated UTF-16 buffer for Win32 `*W` APIs.
pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Decodes a null-terminated UTF-16 slice (such as `MONITORINFOEXW::szDevice`).
pub fn wide_slice_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}
