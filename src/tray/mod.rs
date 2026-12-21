//! Right system segment module scaffold.
//!
//! Stage 3 roadmap:
//! - Two-line clock & date (`HH:MM` / `DD.MM.YYYY`) + `Win+N` notification center trigger.
//! - Keyboard layout indicator (`GetKeyboardLayout`) with click-to-switch.
//! - Volume indicator via CoreAudio `IAudioEndpointVolume` (wheel scroll, middle-click mute, `Win+A`).
//! - Network connectivity indicator (Ethernet / Wi-Fi / Offline) via `NetworkListManager`.
//! - UI Automation bridge to the Windows hidden overflow tray (`^`).

/// Default width in DIP reserved for the right system segment until Stage 3 widgets land.
pub const RIGHT_SEGMENT_DEFAULT_WIDTH_DIP: f32 = 210.0;

/// Placeholder caption rendered in the right system segment during Stages 1–2.
pub fn placeholder_label() -> &'static str {
    "AuraBar • System"
}
