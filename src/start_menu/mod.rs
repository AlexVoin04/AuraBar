//! Compact two-column Start menu module scaffold.
//!
//! Stage 4 roadmap:
//! - Left column: up to 10 pinned/frequent apps, "All programs" toggle (`.lnk` + UWP),
//!   and incremental instant search with cached icons.
//! - Right column: user avatar/name, configurable quick links (`%USERPROFILE%`, Downloads,
//!   Recent documents submenu), and power button with dropdown actions.
//! - Optional `Win` key hook with clean disable switch and passthrough to native Win11 Start.

use crate::config::StartMenuConfig;

/// Stage 4 integration hook for the Start button on the center segment.
///
/// Currently delegates to the native Windows 11 Start menu by sending `VK_LWIN`.
/// Stage 4 will toggle the custom two-column AuraBar Start menu when enabled.
pub fn handle_start_button_click(_config: &StartMenuConfig) {
    crate::win32::window_util::send_win_key();
}
