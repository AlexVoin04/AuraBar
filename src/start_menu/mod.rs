//! Compact two-column Start menu contract and Stage 4A scaffold.
//!
//! # Planned Stage 4A Architecture (not implemented yet)
//!
//! When `[start_menu].enabled = true` and Stage 4A lands, `AuraBar` will render a lightweight
//! native two-column Fluent popup (`Direct2D` + `DirectWrite` + `DWM Acrylic`) strictly in
//! user-space (0% CPU when closed; UI resources destroyed/unloaded when hidden):
//!
//! - **Left column:**
//!   - Pinned / frequent applications (`[start_menu].pinned_limit`, `1..=24`) with cached WIC/D2D icons.
//!   - "All programs" view enumerating Start Menu `.lnk` shortcuts (`ProgramData` + `%APPDATA%`)
//!     plus an optional "Modern apps" (UWP / `shell:AppsFolder`) folder controlled by
//!     `[start_menu].show_uwp_folder`.
//!   - Incremental instant search box over indexed `.lnk` and UWP entries.
//! - **Right column:**
//!   - Current user avatar and display name.
//!   - Configurable quick links:
//!     - User profile folder (`[start_menu].show_user_folder`)
//!     - Downloads folder (`[start_menu].show_downloads`)
//!     - Recent documents submenu (`[start_menu].show_recent_documents`)
//!   - Power button executing `[start_menu].power_default_action` (`Shutdown`, `Restart`, `Sleep`,
//!     `Lock`, `SignOut`, `SwitchUser`) with a dropdown for secondary actions.
//! - **Optional `Win` key interception (`[start_menu].intercept_win_key`):**
//!   - Disabled by default; when disabled (or while Stage 4A is unimplemented), native Windows 11
//!     Start menu behavior remains untouched.

use tracing::info;

use crate::config::StartMenuConfig;

/// Controller contract for the future Stage 4A two-column AuraBar Start menu.
#[derive(Debug, Default)]
pub struct StartMenuController;

impl StartMenuController {
    /// Returns `false` until the custom two-column Start menu is implemented in Stage 4A.
    pub const fn is_implemented() -> bool {
        false
    }

    /// Handles a Start button activation according to `config`.
    ///
    /// While [`Self::is_implemented`] is `false`, always opens the native Windows 11 Start menu.
    /// If the user explicitly enabled `[start_menu].enabled = true`, logs an informational note
    /// explaining that the custom Start menu is scheduled for Stage 4A.
    pub fn toggle(config: &StartMenuConfig) {
        if config.enabled && !Self::is_implemented() {
            info!(
                "Custom two-column AuraBar Start menu is planned for Stage 4A; opening native Windows 11 Start menu"
            );
        }
        crate::win32::window_util::send_win_key();
    }
}

/// Stage 4 integration hook for the Start button on the center segment.
///
/// Currently delegates to [`StartMenuController::toggle`], which opens the native Windows 11
/// Start menu by sending `VK_LWIN`.
pub fn handle_start_button_click(config: &StartMenuConfig) {
    StartMenuController::toggle(config);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_menu_controller_reports_stage_4a_stub() {
        assert!(!StartMenuController::is_implemented());
    }
}
