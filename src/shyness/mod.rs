//! Intelli-Hide ("Dynamic Shyness") state machine contracts.
//!
//! Stage 2 will implement the full deterministic per-monitor FSM, occlusion detector
//! (`DWMWA_EXTENDED_FRAME_BOUNDS`), 2px bottom edge trigger windows, cubic ease-out slide
//! animator, and comprehensive anti-flicker unit tests.

/// High-level visibility state for a monitor's floating taskbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShynessState {
    #[default]
    Visible,
    Peeking,
    Hiding,
    Hidden,
    Showing,
}

/// Inputs accepted by the deterministic per-monitor `ShynessStateMachine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShynessEvent {
    OcclusionChanged(bool),
    EdgeTriggerEnter,
    EdgeTriggerLeave,
    SegmentPointerEnter,
    SegmentPointerLeave,
    LockChanged(bool),
    TimerTick,
    DisplayOrPowerReset,
}

/// Side effects requested by the FSM; executed by the Win32 coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShynessAction {
    ArmShowDelayTimer { delay_ms: u32 },
    ArmHideDelayTimer { delay_ms: u32 },
    CancelDelayTimer,
    StartSlideAnimation { to_hidden: bool },
    SetTriggerWindowActive(bool),
    ApplySlideOffset { progress: u16 },
}
