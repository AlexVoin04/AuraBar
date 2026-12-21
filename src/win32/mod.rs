pub mod dpi;
pub mod dwm;
pub mod failsafe;
pub mod monitor;
pub mod single_instance;

use windows::Win32::UI::WindowsAndMessaging::WM_APP;

/// Posted by `ConfigWatcher` when `config.toml` changes on disk.
pub const WM_APP_CONFIG_RELOADED: u32 = WM_APP + 1;

/// Reserved for internal emergency exit signaling (e.g., future tray menu or IPC).
pub const WM_APP_EMERGENCY_EXIT: u32 = WM_APP + 2;

/// Encodes a Rust `&str` as a null-terminated UTF-16 buffer for Win32 `*W` APIs.
pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Decodes a null-terminated UTF-16 slice (such as `MONITORINFOEXW::szDevice`).
pub fn wide_slice_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}
