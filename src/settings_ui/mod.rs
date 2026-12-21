//! Lightweight settings UI and autostart integration scaffold.
//!
//! Stage 4 roadmap:
//! - Opened from taskbar right-click -> "AuraBar Settings"; destroys and unloads UI resources
//!   completely on close to keep steady-state RAM minimal.
//! - Sections: Taskbar (size, margins, backdrop/color, secondary monitors, Intelli-Hide timings),
//!   Start menu (enable toggle, right column items, default power action), and Windows autostart
//!   (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`).
