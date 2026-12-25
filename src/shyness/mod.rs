//! Intelli-Hide ("Dynamic Shyness") subsystem.
//!
//! Contains:
//! - Pure deterministic per-monitor `ShynessStateMachine` matching `docs/ARCHITECTURE.md`
//! - `occlusion`: `DWMWA_EXTENDED_FRAME_BOUNDS` occlusion evaluator per monitor
//! - `trigger`: 2px bottom-edge transparent trigger window active only in `Hidden`/`Peeking`

pub mod occlusion;
pub mod trigger;

use tracing::debug;

use crate::config::ShynessConfig;
use crate::win32::monitor::RectPx;

/// Extra vertical pixels above the taskbar top edge included in the keep-alive band.
pub const KEEP_ALIVE_TOP_MARGIN_PX: i32 = 4;

/// Returns `true` when `(cursor_x, cursor_y)` falls inside the full-width bottom keep-alive
/// band for a monitor whose floating segments start at `bar_top_px`.
pub fn is_point_in_keep_alive_band(
    monitor_bounds: RectPx,
    bar_top_px: i32,
    cursor_x: i32,
    cursor_y: i32,
) -> bool {
    let band_top = (bar_top_px - KEEP_ALIVE_TOP_MARGIN_PX).max(monitor_bounds.top);
    cursor_x >= monitor_bounds.left
        && cursor_x < monitor_bounds.right
        && cursor_y >= band_top
        && cursor_y <= monitor_bounds.bottom
}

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
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ShynessEvent {
    OcclusionChanged(bool),
    EdgeTriggerEnter,
    EdgeTriggerLeave,
    SegmentPointerEnter,
    SegmentPointerLeave,
    LockChanged(bool),
    TimerTick,
    AnimationStep { dt_ms: f32 },
    DisplayOrPowerReset,
}

/// Side effects requested by the FSM; executed by the Win32 coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShynessAction {
    ArmShowDelayTimer { delay_ms: u32 },
    ArmHideDelayTimer { delay_ms: u32 },
    CancelDelayTimer,
    StartSlideAnimation { to_hidden: bool },
    StopSlideAnimation,
    SetTriggerWindowActive(bool),
    /// Normalized slide offset in permille (`0` = fully visible, `1000` = fully hidden).
    ApplySlideOffset { progress: u16 },
}

/// Cubic ease-out curve matching `docs/ARCHITECTURE.md`: `1 - (1 - t)^3`.
pub fn ease_out_cubic(t: f32) -> f32 {
    let u = t.clamp(0.0, 1.0);
    1.0 - (1.0 - u).powi(3)
}

/// Computes an animation timer interval adapted to the target monitor's refresh rate.
pub fn animation_frame_interval_ms(refresh_hz: u32) -> u32 {
    let clamped_hz = refresh_hz.clamp(30, 240) as f32;
    (1000.0 / clamped_hz).round().clamp(6.0, 33.0) as u32
}

/// Pure, Win32-free state machine controlling Intelli-Hide per monitor.
#[derive(Debug, Clone)]
pub struct ShynessStateMachine {
    config: ShynessConfig,
    state: ShynessState,
    occluded: bool,
    locked: bool,
    pointer_inside_segment: bool,
    pointer_on_trigger: bool,
    delay_timer_armed: bool,
    trigger_active: bool,
    /// Visual progress in `[0.0, 1.0]` (`0.0` = visible, `1.0` = hidden).
    visual_progress: f32,
    anim_start: f32,
    anim_target: f32,
    anim_elapsed_ms: f32,
    anim_duration_ms: f32,
}

impl ShynessStateMachine {
    pub fn new(config: ShynessConfig) -> Self {
        Self {
            config,
            state: ShynessState::Visible,
            occluded: false,
            locked: false,
            pointer_inside_segment: false,
            pointer_on_trigger: false,
            delay_timer_armed: false,
            trigger_active: false,
            visual_progress: 0.0,
            anim_start: 0.0,
            anim_target: 0.0,
            anim_elapsed_ms: 0.0,
            anim_duration_ms: 1.0,
        }
    }

    pub fn state(&self) -> ShynessState {
        self.state
    }

    pub fn visual_progress(&self) -> f32 {
        self.visual_progress
    }

    pub fn progress_permille(&self) -> u16 {
        (self.visual_progress.clamp(0.0, 1.0) * 1000.0).round() as u16
    }

    pub fn is_occluded(&self) -> bool {
        self.occluded
    }

    pub fn is_locked(&self) -> bool {
        self.locked
    }

    pub fn is_trigger_active(&self) -> bool {
        self.trigger_active
    }

    pub fn is_pointer_inside(&self) -> bool {
        self.pointer_inside_segment
    }

    /// Returns `true` only while the bottom keep-alive cursor polling timer should run.
    pub fn should_poll_keep_alive(&self) -> bool {
        self.config.enabled
            && self.occluded
            && matches!(self.state, ShynessState::Visible | ShynessState::Showing)
    }

    fn can_hide(&self) -> bool {
        self.config.enabled && self.occluded && !self.locked && !self.pointer_inside_segment
    }

    fn set_trigger(&mut self, active: bool, actions: &mut Vec<ShynessAction>) {
        if !active {
            // Hiding the trigger HWND suppresses WM_MOUSELEAVE, so reset hover flag here.
            self.pointer_on_trigger = false;
        }
        if self.trigger_active != active {
            self.trigger_active = active;
            actions.push(ShynessAction::SetTriggerWindowActive(active));
        }
    }

    fn cancel_delay(&mut self, actions: &mut Vec<ShynessAction>) {
        if self.delay_timer_armed {
            self.delay_timer_armed = false;
            actions.push(ShynessAction::CancelDelayTimer);
        }
    }

    fn arm_hide_delay(&mut self, actions: &mut Vec<ShynessAction>) {
        self.delay_timer_armed = true;
        actions.push(ShynessAction::ArmHideDelayTimer {
            delay_ms: self.config.hide_delay_ms,
        });
    }

    fn arm_show_delay(&mut self, actions: &mut Vec<ShynessAction>) {
        self.delay_timer_armed = true;
        actions.push(ShynessAction::ArmShowDelayTimer {
            delay_ms: self.config.show_delay_ms,
        });
    }

    fn begin_animation(&mut self, to_hidden: bool, actions: &mut Vec<ShynessAction>) {
        let target = if to_hidden { 1.0 } else { 0.0 };
        self.cancel_delay(actions);
        self.set_trigger(false, actions);

        self.anim_start = self.visual_progress;
        self.anim_target = target;
        self.anim_elapsed_ms = 0.0;
        let distance = (target - self.visual_progress).abs();
        self.anim_duration_ms = (self.config.animation_ms as f32 * distance).max(1.0);

        self.state = if to_hidden {
            ShynessState::Hiding
        } else {
            ShynessState::Showing
        };
        actions.push(ShynessAction::StartSlideAnimation { to_hidden });
    }

    fn snap_visible(&mut self, actions: &mut Vec<ShynessAction>) {
        let was_animating = matches!(self.state, ShynessState::Hiding | ShynessState::Showing);
        self.cancel_delay(actions);
        if was_animating {
            actions.push(ShynessAction::StopSlideAnimation);
        }
        self.set_trigger(false, actions);
        self.state = ShynessState::Visible;
        if self.visual_progress != 0.0 {
            self.visual_progress = 0.0;
            actions.push(ShynessAction::ApplySlideOffset { progress: 0 });
        }
    }

    fn snap_hidden(&mut self, actions: &mut Vec<ShynessAction>) {
        let was_animating = matches!(self.state, ShynessState::Hiding | ShynessState::Showing);
        self.cancel_delay(actions);
        if was_animating {
            actions.push(ShynessAction::StopSlideAnimation);
        }
        self.state = ShynessState::Hidden;
        if self.visual_progress != 1.0 {
            self.visual_progress = 1.0;
            actions.push(ShynessAction::ApplySlideOffset { progress: 1000 });
        }
        self.set_trigger(true, actions);
    }

    /// Updates runtime configuration (e.g. after `config.toml` hot-reload).
    pub fn update_config(&mut self, config: ShynessConfig) -> Vec<ShynessAction> {
        let was_enabled = self.config.enabled;
        self.config = config;
        let mut actions = Vec::new();

        if !self.config.enabled {
            self.snap_visible(&mut actions);
            return actions;
        }

        if !was_enabled && self.state == ShynessState::Visible && self.can_hide() {
            self.arm_hide_delay(&mut actions);
        }
        actions
    }

    /// Feeds one event into the state machine and returns the actions to execute.
    pub fn handle_event(&mut self, event: ShynessEvent) -> Vec<ShynessAction> {
        let prev_state = self.state;
        let mut actions = Vec::new();

        match event {
            ShynessEvent::OcclusionChanged(new_occluded) => {
                if self.occluded == new_occluded {
                    return actions;
                }
                self.occluded = new_occluded;

                if !self.config.enabled {
                    return actions;
                }

                match self.state {
                    ShynessState::Visible => {
                        if new_occluded {
                            if self.can_hide() && !self.delay_timer_armed {
                                self.arm_hide_delay(&mut actions);
                            }
                        } else {
                            self.cancel_delay(&mut actions);
                        }
                    }
                    ShynessState::Hiding => {
                        if !new_occluded {
                            // Interrupt hiding and smoothly reverse from current progress `t`.
                            self.begin_animation(false, &mut actions);
                        }
                    }
                    ShynessState::Hidden | ShynessState::Peeking => {
                        if !new_occluded {
                            self.begin_animation(false, &mut actions);
                        }
                    }
                    ShynessState::Showing => {
                        if new_occluded && self.can_hide() && !self.pointer_on_trigger {
                            // Interrupt showing and smoothly reverse back to hidden.
                            self.begin_animation(true, &mut actions);
                        }
                    }
                }
            }
            ShynessEvent::EdgeTriggerEnter => {
                if !self.trigger_active {
                    return actions;
                }
                self.pointer_on_trigger = true;
                if !self.config.enabled {
                    return actions;
                }
                match self.state {
                    ShynessState::Hidden => {
                        self.state = ShynessState::Peeking;
                        // Trigger window stays active while peeking so leave events cancel the timer.
                        self.arm_show_delay(&mut actions);
                    }
                    ShynessState::Hiding => {
                        self.begin_animation(false, &mut actions);
                    }
                    _ => {}
                }
            }
            ShynessEvent::EdgeTriggerLeave => {
                self.pointer_on_trigger = false;
                if self.state == ShynessState::Peeking {
                    self.cancel_delay(&mut actions);
                    self.state = ShynessState::Hidden;
                    // Remain Hidden with trigger window active.
                    self.set_trigger(true, &mut actions);
                }
            }
            ShynessEvent::SegmentPointerEnter => {
                self.pointer_inside_segment = true;
                match self.state {
                    ShynessState::Visible => {
                        self.cancel_delay(&mut actions);
                    }
                    ShynessState::Hiding => {
                        self.begin_animation(false, &mut actions);
                    }
                    _ => {}
                }
            }
            ShynessEvent::SegmentPointerLeave => {
                self.pointer_inside_segment = false;
                if self.state == ShynessState::Visible && self.can_hide() && !self.delay_timer_armed
                {
                    self.arm_hide_delay(&mut actions);
                }
            }
            ShynessEvent::LockChanged(new_locked) => {
                if self.locked == new_locked {
                    return actions;
                }
                self.locked = new_locked;

                if new_locked {
                    match self.state {
                        ShynessState::Visible => {
                            self.cancel_delay(&mut actions);
                        }
                        ShynessState::Hiding | ShynessState::Hidden | ShynessState::Peeking => {
                            self.begin_animation(false, &mut actions);
                        }
                        ShynessState::Showing => {}
                    }
                } else if self.state == ShynessState::Visible
                    && self.can_hide()
                    && !self.delay_timer_armed
                {
                    self.arm_hide_delay(&mut actions);
                }
            }
            ShynessEvent::TimerTick => {
                if !self.delay_timer_armed {
                    return actions;
                }
                self.delay_timer_armed = false;

                if !self.config.enabled {
                    return actions;
                }

                match self.state {
                    ShynessState::Visible => {
                        if self.can_hide() {
                            self.begin_animation(true, &mut actions);
                        }
                    }
                    ShynessState::Peeking => {
                        self.begin_animation(false, &mut actions);
                    }
                    _ => {}
                }
            }
            ShynessEvent::AnimationStep { dt_ms } => {
                if !matches!(self.state, ShynessState::Hiding | ShynessState::Showing) {
                    return actions;
                }
                self.anim_elapsed_ms += dt_ms.max(0.0);
                let local_t = (self.anim_elapsed_ms / self.anim_duration_ms).clamp(0.0, 1.0);
                let eased = ease_out_cubic(local_t);
                self.visual_progress =
                    (self.anim_start + (self.anim_target - self.anim_start) * eased).clamp(0.0, 1.0);
                actions.push(ShynessAction::ApplySlideOffset {
                    progress: self.progress_permille(),
                });

                if local_t >= 1.0 {
                    actions.push(ShynessAction::StopSlideAnimation);
                    if self.state == ShynessState::Hiding {
                        self.visual_progress = 1.0;
                        self.state = ShynessState::Hidden;
                        self.set_trigger(true, &mut actions);
                    } else {
                        self.visual_progress = 0.0;
                        self.state = ShynessState::Visible;
                        self.set_trigger(false, &mut actions);
                        if self.can_hide() && !self.pointer_on_trigger {
                            self.arm_hide_delay(&mut actions);
                        }
                    }
                }
            }
            ShynessEvent::DisplayOrPowerReset => {
                self.pointer_inside_segment = false;
                self.pointer_on_trigger = false;
                if !self.config.enabled {
                    self.snap_visible(&mut actions);
                    return actions;
                }

                match self.state {
                    ShynessState::Visible => {
                        self.cancel_delay(&mut actions);
                        self.set_trigger(false, &mut actions);
                        if self.can_hide() {
                            self.arm_hide_delay(&mut actions);
                        }
                    }
                    ShynessState::Hidden | ShynessState::Peeking => {
                        if self.occluded && !self.locked {
                            self.snap_hidden(&mut actions);
                        } else {
                            self.snap_visible(&mut actions);
                        }
                    }
                    ShynessState::Hiding | ShynessState::Showing => {
                        if self.can_hide() {
                            self.snap_hidden(&mut actions);
                        } else {
                            self.snap_visible(&mut actions);
                        }
                    }
                }
            }
        }

        if prev_state != self.state {
            debug!(
                from = ?prev_state,
                to = ?self.state,
                ?event,
                occluded = self.occluded,
                locked = self.locked,
                pointer_inside = self.pointer_inside_segment,
                pointer_on_trigger = self.pointer_on_trigger,
                progress = self.progress_permille(),
                "ShynessStateMachine transition"
            );
        }

        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> ShynessConfig {
        ShynessConfig {
            enabled: true,
            show_delay_ms: 120,
            hide_delay_ms: 350,
            animation_ms: 160,
            trigger_height_px: 2,
        }
    }

    #[test]
    fn visible_to_hidden_full_lifecycle() {
        let mut fsm = ShynessStateMachine::new(test_cfg());
        assert_eq!(fsm.state(), ShynessState::Visible);
        assert!(!fsm.is_trigger_active());

        let acts = fsm.handle_event(ShynessEvent::OcclusionChanged(true));
        assert_eq!(acts, vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]);
        assert_eq!(fsm.state(), ShynessState::Visible);

        let acts = fsm.handle_event(ShynessEvent::TimerTick);
        assert_eq!(
            acts,
            vec![ShynessAction::StartSlideAnimation { to_hidden: true }]
        );
        assert_eq!(fsm.state(), ShynessState::Hiding);
        assert!(!fsm.is_trigger_active());

        let mid = fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 80.0 });
        assert!(matches!(mid[0], ShynessAction::ApplySlideOffset { progress } if progress > 0 && progress < 1000));
        assert_eq!(fsm.state(), ShynessState::Hiding);
        assert!(!fsm.is_trigger_active());

        let done = fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 100.0 });
        assert_eq!(
            done,
            vec![
                ShynessAction::ApplySlideOffset { progress: 1000 },
                ShynessAction::StopSlideAnimation,
                ShynessAction::SetTriggerWindowActive(true),
            ]
        );
        assert_eq!(fsm.state(), ShynessState::Hidden);
        assert!(fsm.is_trigger_active());
    }

    #[test]
    fn hidden_peek_show_and_cancel_before_delay() {
        let mut fsm = ShynessStateMachine::new(test_cfg());
        fsm.handle_event(ShynessEvent::OcclusionChanged(true));
        fsm.handle_event(ShynessEvent::TimerTick);
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Hidden);

        // Hover bottom 2px trigger, then leave before show_delay_ms completes.
        let enter = fsm.handle_event(ShynessEvent::EdgeTriggerEnter);
        assert_eq!(
            enter,
            vec![ShynessAction::ArmShowDelayTimer { delay_ms: 120 }]
        );
        assert_eq!(fsm.state(), ShynessState::Peeking);
        assert!(fsm.is_trigger_active());

        let leave = fsm.handle_event(ShynessEvent::EdgeTriggerLeave);
        assert_eq!(leave, vec![ShynessAction::CancelDelayTimer]);
        assert_eq!(fsm.state(), ShynessState::Hidden);
        assert!(fsm.is_trigger_active());

        // Stale timer tick must be ignored.
        assert!(fsm.handle_event(ShynessEvent::TimerTick).is_empty());
        assert_eq!(fsm.state(), ShynessState::Hidden);

        // Hover again and let show_delay_ms expire.
        fsm.handle_event(ShynessEvent::EdgeTriggerEnter);
        let show = fsm.handle_event(ShynessEvent::TimerTick);
        assert_eq!(
            show,
            vec![
                ShynessAction::SetTriggerWindowActive(false),
                ShynessAction::StartSlideAnimation { to_hidden: false },
            ]
        );
        assert_eq!(fsm.state(), ShynessState::Showing);
        assert!(!fsm.is_trigger_active());

        let done = fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert!(done.contains(&ShynessAction::StopSlideAnimation));
        assert!(done.contains(&ShynessAction::ApplySlideOffset { progress: 0 }));
        assert_eq!(fsm.state(), ShynessState::Visible);
    }

    #[test]
    fn lock_prevents_hide_and_forces_show() {
        let mut fsm = ShynessStateMachine::new(test_cfg());
        fsm.handle_event(ShynessEvent::OcclusionChanged(true));
        let lock_acts = fsm.handle_event(ShynessEvent::LockChanged(true));
        assert_eq!(lock_acts, vec![ShynessAction::CancelDelayTimer]);
        assert!(fsm.handle_event(ShynessEvent::TimerTick).is_empty());
        assert_eq!(fsm.state(), ShynessState::Visible);

        // Unlock while still occluded re-arms hide delay.
        let unlock = fsm.handle_event(ShynessEvent::LockChanged(false));
        assert_eq!(
            unlock,
            vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]
        );

        // Locking mid-hide interrupts into Showing.
        fsm.handle_event(ShynessEvent::TimerTick);
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 60.0 });
        let locked_mid = fsm.handle_event(ShynessEvent::LockChanged(true));
        assert_eq!(
            locked_mid,
            vec![ShynessAction::StartSlideAnimation { to_hidden: false }]
        );
        assert_eq!(fsm.state(), ShynessState::Showing);

        // Finish showing; while locked, Visible must NOT arm hide delay.
        let done = fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert!(!done
            .iter()
            .any(|a| matches!(a, ShynessAction::ArmHideDelayTimer { .. })));
        assert_eq!(fsm.state(), ShynessState::Visible);
    }

    #[test]
    fn pointer_inside_segment_blocks_hiding_and_interrupts_slide() {
        let mut fsm = ShynessStateMachine::new(test_cfg());
        fsm.handle_event(ShynessEvent::OcclusionChanged(true));
        let enter = fsm.handle_event(ShynessEvent::SegmentPointerEnter);
        assert_eq!(enter, vec![ShynessAction::CancelDelayTimer]);
        assert_eq!(fsm.state(), ShynessState::Visible);

        let leave = fsm.handle_event(ShynessEvent::SegmentPointerLeave);
        assert_eq!(
            leave,
            vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]
        );
        fsm.handle_event(ShynessEvent::TimerTick);
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 50.0 });
        assert_eq!(fsm.state(), ShynessState::Hiding);

        let rescue = fsm.handle_event(ShynessEvent::SegmentPointerEnter);
        assert_eq!(
            rescue,
            vec![ShynessAction::StartSlideAnimation { to_hidden: false }]
        );
        assert_eq!(fsm.state(), ShynessState::Showing);
    }

    #[test]
    fn interruptible_animation_preserves_progress_without_jumps() {
        let mut fsm = ShynessStateMachine::new(test_cfg());
        fsm.handle_event(ShynessEvent::OcclusionChanged(true));
        fsm.handle_event(ShynessEvent::TimerTick);

        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 40.0 });
        let p_before_reverse = fsm.visual_progress();
        assert!(p_before_reverse > 0.1 && p_before_reverse < 0.9);

        // Reverse Hiding -> Showing.
        fsm.handle_event(ShynessEvent::OcclusionChanged(false));
        assert_eq!(fsm.state(), ShynessState::Showing);
        assert!((fsm.visual_progress() - p_before_reverse).abs() < 1e-6);

        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 16.0 });
        let p_after_reverse_step = fsm.visual_progress();
        assert!(p_after_reverse_step < p_before_reverse);

        // Reverse Showing -> Hiding again.
        fsm.handle_event(ShynessEvent::OcclusionChanged(true));
        assert_eq!(fsm.state(), ShynessState::Hiding);
        assert!((fsm.visual_progress() - p_after_reverse_step).abs() < 1e-6);

        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 16.0 });
        assert!(fsm.visual_progress() > p_after_reverse_step);
    }

    #[test]
    fn rapid_occlusion_jitter_never_flickers() {
        let mut fsm = ShynessStateMachine::new(test_cfg());
        for _ in 0..10 {
            let a = fsm.handle_event(ShynessEvent::OcclusionChanged(true));
            assert_eq!(a, vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]);
            let b = fsm.handle_event(ShynessEvent::OcclusionChanged(false));
            assert_eq!(b, vec![ShynessAction::CancelDelayTimer]);
            assert_eq!(fsm.state(), ShynessState::Visible);
            assert_eq!(fsm.visual_progress(), 0.0);
        }
        // Redundant OcclusionChanged(true) must not re-arm timer.
        assert_eq!(
            fsm.handle_event(ShynessEvent::OcclusionChanged(true)),
            vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]
        );
        assert!(fsm
            .handle_event(ShynessEvent::OcclusionChanged(true))
            .is_empty());
    }

    #[test]
    fn display_or_power_reset_and_disable_config() {
        let mut fsm = ShynessStateMachine::new(test_cfg());
        fsm.handle_event(ShynessEvent::OcclusionChanged(true));
        fsm.handle_event(ShynessEvent::TimerTick);
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Hidden);

        // Reset while still occluded stays hidden with trigger active.
        assert!(fsm
            .handle_event(ShynessEvent::DisplayOrPowerReset)
            .is_empty());
        assert_eq!(fsm.state(), ShynessState::Hidden);
        assert!(fsm.is_trigger_active());

        // Disabling shyness immediately restores Visible and turns trigger off.
        let mut disabled = test_cfg();
        disabled.enabled = false;
        let acts = fsm.update_config(disabled);
        assert!(acts.contains(&ShynessAction::SetTriggerWindowActive(false)));
        assert!(acts.contains(&ShynessAction::ApplySlideOffset { progress: 0 }));
        assert_eq!(fsm.state(), ShynessState::Visible);
        assert!(!fsm.is_trigger_active());

        // Re-enabling while occluded arms hide timer.
        let reenable = fsm.update_config(test_cfg());
        assert_eq!(
            reenable,
            vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]
        );
    }

    #[test]
    fn easing_and_refresh_rate_intervals() {
        assert!((ease_out_cubic(0.0) - 0.0).abs() < 1e-6);
        assert!((ease_out_cubic(1.0) - 1.0).abs() < 1e-6);
        assert!((ease_out_cubic(0.5) - 0.875).abs() < 1e-6);
        assert!((ease_out_cubic(-1.0) - 0.0).abs() < 1e-6);
        assert!((ease_out_cubic(2.0) - 1.0).abs() < 1e-6);

        assert_eq!(animation_frame_interval_ms(60), 17);
        assert_eq!(animation_frame_interval_ms(75), 13);
        assert_eq!(animation_frame_interval_ms(144), 7);
        assert_eq!(animation_frame_interval_ms(180), 6);
        assert_eq!(animation_frame_interval_ms(0), 33);
    }

    #[test]
    fn repeated_edge_trigger_enter_while_peeking_is_noop() {
        let mut fsm = ShynessStateMachine::new(test_cfg());
        fsm.handle_event(ShynessEvent::OcclusionChanged(true));
        fsm.handle_event(ShynessEvent::TimerTick);
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Hidden);

        let first = fsm.handle_event(ShynessEvent::EdgeTriggerEnter);
        assert_eq!(
            first,
            vec![ShynessAction::ArmShowDelayTimer { delay_ms: 120 }]
        );
        assert_eq!(fsm.state(), ShynessState::Peeking);

        // Repeated WM_MOUSEMOVE-derived enter events must NOT re-arm show_delay_ms.
        let second = fsm.handle_event(ShynessEvent::EdgeTriggerEnter);
        assert!(second.is_empty());
        assert_eq!(fsm.state(), ShynessState::Peeking);
    }

    #[test]
    fn peek_show_resets_pointer_on_trigger_and_rearms_hide_when_occluded() {
        let mut fsm = ShynessStateMachine::new(test_cfg());
        fsm.handle_event(ShynessEvent::OcclusionChanged(true));
        fsm.handle_event(ShynessEvent::TimerTick);
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Hidden);

        fsm.handle_event(ShynessEvent::EdgeTriggerEnter);
        let show_acts = fsm.handle_event(ShynessEvent::TimerTick);
        assert!(show_acts.contains(&ShynessAction::SetTriggerWindowActive(false)));
        assert_eq!(fsm.state(), ShynessState::Showing);

        // Even without a synthetic EdgeTriggerLeave, completing Showing while occluded
        // must return to Visible at progress 0 and arm the hide delay timer.
        let done_acts = fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert!(done_acts.contains(&ShynessAction::ApplySlideOffset { progress: 0 }));
        assert!(done_acts.contains(&ShynessAction::StopSlideAnimation));
        assert!(done_acts.contains(&ShynessAction::ArmHideDelayTimer { delay_ms: 350 }));
        assert_eq!(fsm.state(), ShynessState::Visible);
        assert!(!fsm.is_trigger_active());
    }

    #[test]
    fn keep_alive_band_geometry_and_boundaries() {
        let primary = RectPx::new(0, 0, 1920, 1080);
        let bar_top = 1026;

        // Full width including horizontal gaps and bottom margin (y = monitor.bottom - 1 and bottom).
        assert!(is_point_in_keep_alive_band(primary, bar_top, 0, 1079));
        assert!(is_point_in_keep_alive_band(primary, bar_top, 400, 1079));
        assert!(is_point_in_keep_alive_band(primary, bar_top, 1919, 1080));
        assert!(is_point_in_keep_alive_band(
            primary,
            bar_top,
            960,
            bar_top - KEEP_ALIVE_TOP_MARGIN_PX
        ));

        // Outside vertical/horizontal boundaries.
        assert!(!is_point_in_keep_alive_band(
            primary,
            bar_top,
            960,
            bar_top - KEEP_ALIVE_TOP_MARGIN_PX - 1
        ));
        assert!(!is_point_in_keep_alive_band(primary, bar_top, -1, 1079));
        assert!(!is_point_in_keep_alive_band(primary, bar_top, 1920, 1079));

        // Negative-origin multi-monitor setup.
        let left_mon = RectPx::new(-1920, 0, 0, 1080);
        assert!(is_point_in_keep_alive_band(left_mon, 1026, -1920, 1079));
        assert!(is_point_in_keep_alive_band(left_mon, 1026, -1, 1079));
        assert!(!is_point_in_keep_alive_band(left_mon, 1026, 0, 1079));
    }

    #[test]
    fn cursor_at_bottom_edge_stays_visible_without_oscillation() {
        let monitor = RectPx::new(0, 0, 1920, 1080);
        let bar_top = 1026;
        let mut fsm = ShynessStateMachine::new(test_cfg());
        assert!(!fsm.should_poll_keep_alive());

        // Hide under occlusion.
        fsm.handle_event(ShynessEvent::OcclusionChanged(true));
        assert!(fsm.should_poll_keep_alive());
        fsm.handle_event(ShynessEvent::TimerTick);
        assert_eq!(fsm.state(), ShynessState::Hiding);
        assert!(!fsm.should_poll_keep_alive());
        assert!(!fsm.is_trigger_active());
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Hidden);
        assert!(fsm.is_trigger_active());
        assert!(!fsm.should_poll_keep_alive());

        // Hover at bottom edge (x=400 is outside segments, y=1079 is monitor.bottom - 1).
        let enter_acts = fsm.handle_event(ShynessEvent::EdgeTriggerEnter);
        assert_eq!(
            enter_acts,
            vec![ShynessAction::ArmShowDelayTimer { delay_ms: 120 }]
        );
        assert_eq!(fsm.state(), ShynessState::Peeking);
        assert!(fsm.is_trigger_active());

        let show_acts = fsm.handle_event(ShynessEvent::TimerTick);
        assert!(show_acts.contains(&ShynessAction::SetTriggerWindowActive(false)));
        assert_eq!(fsm.state(), ShynessState::Showing);
        assert!(!fsm.is_trigger_active());
        assert!(fsm.should_poll_keep_alive());

        // Keep-alive poll sees cursor in bottom margin -> marks pointer inside.
        assert!(is_point_in_keep_alive_band(monitor, bar_top, 400, 1079));
        fsm.handle_event(ShynessEvent::SegmentPointerEnter);

        let done_acts = fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Visible);
        assert!(!fsm.is_trigger_active());
        assert!(fsm.should_poll_keep_alive());
        assert!(
            !done_acts
                .iter()
                .any(|a| matches!(a, ShynessAction::ArmHideDelayTimer { .. })),
            "bar must NOT arm hide timer while cursor stays at y = monitor.bottom - 1"
        );

        // Repeated keep-alive polls moving across empty horizontal gaps at y=1079 stay Visible.
        for x in [10, 400, 960, 1400, 1919] {
            assert!(is_point_in_keep_alive_band(monitor, bar_top, x, 1079));
            let acts = fsm.handle_event(ShynessEvent::SegmentPointerEnter);
            assert!(acts.is_empty());
            assert_eq!(fsm.state(), ShynessState::Visible);
            assert!(!fsm.is_trigger_active());
            assert!(fsm.should_poll_keep_alive());
        }

        // Moving cursor above the band triggers hide cleanly.
        assert!(!is_point_in_keep_alive_band(monitor, bar_top, 960, 900));
        let leave_acts = fsm.handle_event(ShynessEvent::SegmentPointerLeave);
        assert_eq!(
            leave_acts,
            vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]
        );
        fsm.handle_event(ShynessEvent::TimerTick);
        assert_eq!(fsm.state(), ShynessState::Hiding);
        assert!(!fsm.should_poll_keep_alive());
        assert!(!fsm.is_trigger_active());
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Hidden);
        assert!(fsm.is_trigger_active());
        assert!(!fsm.should_poll_keep_alive());

        // Losing occlusion stops polling even when Visible.
        fsm.handle_event(ShynessEvent::OcclusionChanged(false));
        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Visible);
        assert!(!fsm.should_poll_keep_alive());
    }

    #[test]
    fn pinned_rmb_lock_unlock_while_occluded_recovers_via_edge_trigger() {
        let mut fsm = ShynessStateMachine::new(test_cfg());
        fsm.handle_event(ShynessEvent::OcclusionChanged(true));
        fsm.handle_event(ShynessEvent::LockChanged(true));
        assert_eq!(fsm.state(), ShynessState::Visible);
        assert!(!fsm.is_trigger_active());

        // Pinned RMB session ends while maximized app still occludes monitor.
        let unlock = fsm.handle_event(ShynessEvent::LockChanged(false));
        assert_eq!(
            unlock,
            vec![ShynessAction::ArmHideDelayTimer { delay_ms: 350 }]
        );

        // Panel hides smoothly and activates the 2px bottom edge trigger.
        fsm.handle_event(ShynessEvent::TimerTick);
        let hide_done = fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert!(hide_done.contains(&ShynessAction::SetTriggerWindowActive(true)));
        assert_eq!(fsm.state(), ShynessState::Hidden);
        assert!(fsm.is_trigger_active());

        // Hovering the bottom edge trigger must wake the bar cleanly into Showing -> Visible.
        let enter = fsm.handle_event(ShynessEvent::EdgeTriggerEnter);
        assert_eq!(
            enter,
            vec![ShynessAction::ArmShowDelayTimer { delay_ms: 120 }]
        );
        assert_eq!(fsm.state(), ShynessState::Peeking);
        let show = fsm.handle_event(ShynessEvent::TimerTick);
        assert!(show.contains(&ShynessAction::SetTriggerWindowActive(false)));
        assert!(show.contains(&ShynessAction::StartSlideAnimation { to_hidden: false }));
        assert_eq!(fsm.state(), ShynessState::Showing);

        fsm.handle_event(ShynessEvent::AnimationStep { dt_ms: 200.0 });
        assert_eq!(fsm.state(), ShynessState::Visible);
        assert!(!fsm.is_trigger_active());
    }
}
