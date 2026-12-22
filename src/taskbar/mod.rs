pub mod items;
pub mod jumplist;
pub mod layout;
pub mod popup_menu;
pub mod segment;
pub mod window_tracker;

pub use popup_menu::{show_fluent_popup_menu, PendingPopupMenu, PopupMenuCommand};

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::core::Result;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_S, VK_TAB};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, KillTimer, PostMessageW, SetTimer, WM_CLOSE,
};

use crate::config::AuraConfig;
use crate::render::icons::IconCache;
use crate::render::RenderContext;
use crate::settings_ui::is_settings_available;
use crate::shyness::occlusion::{
    evaluate_monitors_occlusion_with_hints, find_shell_overlay_window,
    reposition_shell_overlay_window, ActiveShellOverlay, MonitorOcclusionTarget,
    OcclusionEvaluation, ShellOverlayKind, ShellOverlayWindowInfo,
};
use crate::shyness::trigger::{EdgeTriggerWindow, TriggerUiEvent};
use crate::shyness::{
    animation_frame_interval_ms, is_point_in_keep_alive_band, ShynessAction, ShynessEvent,
    ShynessState, ShynessStateMachine,
};
use crate::start_menu::handle_start_button_click;
use crate::taskbar::items::{build_center_items, CenterItemKind, CenterItemLayout, SystemButtonKind};
use crate::taskbar::jumplist::{
    launch_jump_list_target, load_app_jump_list, resolve_app_display_name,
};
use crate::taskbar::layout::{compute_monitor_layout, MonitorLayout, SegmentKind};
use crate::taskbar::popup_menu::{MenuGlyph, MenuRow, MenuRowIcon};
use crate::taskbar::segment::{SegmentUiEvent, SegmentWindow};
use crate::taskbar::window_tracker::TrackedWindow;
use crate::tray::{placeholder_label as tray_placeholder_label, RIGHT_SEGMENT_DEFAULT_WIDTH_DIP};
use crate::win32::dpi::dip_to_px;
use crate::win32::monitor::{enumerate_monitors, MonitorInfo, RectPx};
use crate::win32::window_util::{
    launch_command, normalize_launch_id, send_escape_key, send_win_combo, send_win_key,
    toggle_or_activate_window,
};

pub const STAGE1_LEFT_WIDTH_DIP: f32 = 140.0;
pub const STAGE1_PRIMARY_CENTER_WIDTH_DIP: f32 = 320.0;
pub const STAGE1_SECONDARY_CENTER_WIDTH_DIP: f32 = 220.0;
pub const STAGE1_RIGHT_WIDTH_DIP: f32 = RIGHT_SEGMENT_DEFAULT_WIDTH_DIP;

/// Debounce timer ID for coalescing `EVENT_OBJECT_LOCATIONCHANGE` occlusion scans.
pub const TIMER_OCCLUSION_DEBOUNCE: usize = 900;

/// One-shot non-blocking timer ID for deferred opening when switching between shell overlays.
pub const TIMER_SYSTEM_OVERLAY_SWITCH: usize = 901;

/// One-shot timer ID verifying overlay monitor placement after launch or `SetWindowPos`.
pub const TIMER_OVERLAY_REPOSITION_VERIFY: usize = 902;

/// Grace window accounting for Windows 11 light-dismiss triggered before `WM_LBUTTONUP`.
pub const OVERLAY_LIGHT_DISMISS_GRACE_MS: u64 = 250;

/// Delay before sending the target overlay hotkey after dismissing the previous overlay.
pub const OVERLAY_SWITCH_DELAY_MS: u32 = 90;

/// TTL for remembering the monitor where a Start or Search taskbar button was clicked.
pub const PENDING_OVERLAY_TARGET_TTL_MS: u64 = 1000;

/// Short verification delay catching XAML first-frame repositioning after overlay launch/move.
pub const OVERLAY_REPOSITION_VERIFY_DELAY_MS: u32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingOverlayTarget {
    pub kind: ShellOverlayKind,
    pub target_hmonitor_raw: isize,
    pub created_at: Instant,
    pub seen_open: bool,
    pub repositioned_once: bool,
}

impl PendingOverlayTarget {
    pub fn is_active_for(&self, kind: ShellOverlayKind, now: Instant, ttl: Duration) -> bool {
        self.kind == kind && now.saturating_duration_since(self.created_at) <= ttl
    }
}

const TIMER_DELAY_BASE: usize = 1000;
const TIMER_ANIM_BASE: usize = 2000;
const TIMER_KEEP_ALIVE_BASE: usize = 3000;
const KEEP_ALIVE_POLL_MS: u32 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DismissMethod {
    Escape,
    WinKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemButtonAction {
    NoOp,
    Dismiss(DismissMethod),
    OpenImmediate(SystemButtonKind),
    Switch {
        dismiss_current: Option<DismissMethod>,
        open_target: SystemButtonKind,
    },
}

/// Maps an active shell overlay to its corresponding taskbar system button.
pub fn overlay_to_system_button(overlay: ActiveShellOverlay) -> Option<SystemButtonKind> {
    match overlay {
        ActiveShellOverlay::None => None,
        ActiveShellOverlay::Start { .. } => Some(SystemButtonKind::Start),
        ActiveShellOverlay::Search { .. } => Some(SystemButtonKind::Search),
        ActiveShellOverlay::TaskView => Some(SystemButtonKind::TaskView),
    }
}

/// Resolves the overlay snapshot captured at `WM_LBUTTONDOWN`, falling back to a recently
/// light-dismissed overlay if it closed within `grace`.
pub fn resolve_overlay_on_press(
    active_overlay: ActiveShellOverlay,
    last_closed_overlay: Option<(ActiveShellOverlay, Instant)>,
    now: Instant,
    grace: Duration,
) -> ActiveShellOverlay {
    if active_overlay.is_active() {
        return active_overlay;
    }
    if let Some((closed, closed_at)) = last_closed_overlay {
        if closed.is_active() && now.saturating_duration_since(closed_at) <= grace {
            return closed;
        }
    }
    ActiveShellOverlay::None
}

fn dismiss_method_for_button(btn: SystemButtonKind) -> DismissMethod {
    match btn {
        SystemButtonKind::Start => DismissMethod::WinKey,
        SystemButtonKind::Search | SystemButtonKind::TaskView => DismissMethod::Escape,
    }
}

/// Pure decision matrix for clicking a system button (`Start`, `Search`, `TaskView`)
/// with Windows 11 light-dismiss awareness.
pub fn decide_system_button_action(
    overlay_on_press: ActiveShellOverlay,
    current_active: ActiveShellOverlay,
    target: SystemButtonKind,
) -> SystemButtonAction {
    let on_press_kind = overlay_to_system_button(overlay_on_press);
    let current_kind = overlay_to_system_button(current_active);

    match on_press_kind {
        Some(pressed) if pressed == target => match current_kind {
            Some(cur) if cur == target => {
                SystemButtonAction::Dismiss(dismiss_method_for_button(target))
            }
            Some(_) => SystemButtonAction::Dismiss(DismissMethod::Escape),
            None => SystemButtonAction::NoOp,
        },
        Some(_) => {
            if current_kind == Some(target) {
                SystemButtonAction::NoOp
            } else {
                SystemButtonAction::Switch {
                    dismiss_current: current_kind.map(|_| DismissMethod::Escape),
                    open_target: target,
                }
            }
        }
        None => match current_kind {
            Some(cur) if cur == target => {
                SystemButtonAction::Dismiss(dismiss_method_for_button(target))
            }
            Some(_) => SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: target,
            },
            None => SystemButtonAction::OpenImmediate(target),
        },
    }
}

pub fn stage1_desired_widths(is_primary: bool) -> (f32, f32, f32) {
    let center = if is_primary {
        STAGE1_PRIMARY_CENTER_WIDTH_DIP
    } else {
        STAGE1_SECONDARY_CENTER_WIDTH_DIP
    };
    (STAGE1_LEFT_WIDTH_DIP, center, STAGE1_RIGHT_WIDTH_DIP)
}

fn segment_bit(kind: SegmentKind) -> u8 {
    match kind {
        SegmentKind::Left => 1 << 0,
        SegmentKind::Center => 1 << 1,
        SegmentKind::Right => 1 << 2,
    }
}

fn close_windows_async(hwnds: &[isize]) {
    for &raw in hwnds {
        if raw != 0 {
            let hwnd = HWND(raw as *mut _);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub struct MonitorTaskbar {
    monitor: MonitorInfo,
    base_layout: MonitorLayout,
    left: Option<SegmentWindow>,
    center: SegmentWindow,
    right: SegmentWindow,
    trigger: EdgeTriggerWindow,
    shyness: ShynessStateMachine,
    popup_locked: bool,
    overlay_locked: bool,
    hovered_segments_mask: u8,
    slide_progress_permille: u16,
    anim_last_tick: Option<Instant>,
    center_items: Vec<CenterItemLayout>,
    delay_timer_id: usize,
    anim_timer_id: usize,
    keep_alive_timer_id: usize,
    keep_alive_timer_active: bool,
}

impl MonitorTaskbar {
    #[allow(clippy::too_many_arguments)]
    fn create(
        idx: usize,
        monitor: MonitorInfo,
        coordinator_hwnd: HWND,
        config: &AuraConfig,
        render_ctx: &Rc<RenderContext>,
        icon_cache: &Rc<RefCell<IconCache>>,
    ) -> Result<Self> {
        let (_, center_w, right_w) = stage1_desired_widths(monitor.is_primary);
        let base_layout = compute_monitor_layout(
            &monitor,
            &config.taskbar,
            STAGE1_LEFT_WIDTH_DIP,
            center_w,
            right_w,
        );

        let left = match base_layout.left {
            Some(rect) => Some(SegmentWindow::create(
                SegmentKind::Left,
                monitor.hmonitor_raw,
                coordinator_hwnd,
                rect,
                monitor.dpi_x,
                "AuraBar • Left".to_string(),
                config.appearance.clone(),
                config.taskbar.size_preset,
                Rc::clone(render_ctx),
                Rc::clone(icon_cache),
            )?),
            None => None,
        };

        let center = SegmentWindow::create(
            SegmentKind::Center,
            monitor.hmonitor_raw,
            coordinator_hwnd,
            base_layout.center,
            monitor.dpi_x,
            String::new(),
            config.appearance.clone(),
            config.taskbar.size_preset,
            Rc::clone(render_ctx),
            Rc::clone(icon_cache),
        )?;

        let right = SegmentWindow::create(
            SegmentKind::Right,
            monitor.hmonitor_raw,
            coordinator_hwnd,
            base_layout.right,
            monitor.dpi_x,
            tray_placeholder_label().to_string(),
            config.appearance.clone(),
            config.taskbar.size_preset,
            Rc::clone(render_ctx),
            Rc::clone(icon_cache),
        )?;

        let trigger = EdgeTriggerWindow::create(
            monitor.hmonitor_raw,
            coordinator_hwnd,
            monitor.bounds,
            config.shyness.trigger_height_px,
        )?;

        Ok(Self {
            monitor,
            base_layout,
            left,
            center,
            right,
            trigger,
            shyness: ShynessStateMachine::new(config.shyness.clone()),
            popup_locked: false,
            overlay_locked: false,
            hovered_segments_mask: 0,
            slide_progress_permille: 0,
            anim_last_tick: None,
            center_items: Vec::new(),
            delay_timer_id: TIMER_DELAY_BASE + idx,
            anim_timer_id: TIMER_ANIM_BASE + idx,
            keep_alive_timer_id: TIMER_KEEP_ALIVE_BASE + idx,
            keep_alive_timer_active: false,
        })
    }

    fn current_y_offset_px(&self) -> i32 {
        let max_slide_px = (self.monitor.bounds.bottom - self.base_layout.center.top).max(1) + 4;
        ((max_slide_px as f32) * (self.slide_progress_permille as f32 / 1000.0)).round() as i32
    }

    fn is_slide_visible(&self) -> bool {
        self.slide_progress_permille < 1000
    }

    fn kill_timers(&mut self, coordinator_hwnd: HWND) {
        if !coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(coordinator_hwnd), self.delay_timer_id);
                let _ = KillTimer(Some(coordinator_hwnd), self.anim_timer_id);
                let _ = KillTimer(Some(coordinator_hwnd), self.keep_alive_timer_id);
            }
        }
        self.anim_last_tick = None;
        self.keep_alive_timer_active = false;
    }

    fn poll_keep_alive(&mut self, coordinator_hwnd: HWND) {
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt).is_err() } {
            return;
        }
        let in_band = is_point_in_keep_alive_band(
            self.monitor.bounds,
            self.base_layout.center.top,
            pt.x,
            pt.y,
        );
        if in_band != self.shyness.is_pointer_inside() {
            let ev = if in_band {
                ShynessEvent::SegmentPointerEnter
            } else {
                ShynessEvent::SegmentPointerLeave
            };
            let acts = self.shyness.handle_event(ev);
            self.execute_shyness_actions(coordinator_hwnd, acts);
        }
    }

    fn sync_keep_alive_timer(&mut self, coordinator_hwnd: HWND) {
        let should_poll = self.shyness.should_poll_keep_alive();
        if should_poll && !self.keep_alive_timer_active {
            // Mark active before polling immediately so nested calls never recurse.
            self.keep_alive_timer_active = true;
            if !coordinator_hwnd.is_invalid() {
                unsafe {
                    let _ = SetTimer(
                        Some(coordinator_hwnd),
                        self.keep_alive_timer_id,
                        KEEP_ALIVE_POLL_MS,
                        None,
                    );
                }
            }
            self.poll_keep_alive(coordinator_hwnd);
        } else if !should_poll && self.keep_alive_timer_active {
            self.keep_alive_timer_active = false;
            if !coordinator_hwnd.is_invalid() {
                unsafe {
                    let _ = KillTimer(Some(coordinator_hwnd), self.keep_alive_timer_id);
                }
            }
            if !self.shyness.is_occluded() {
                let on_segment = self.hovered_segments_mask != 0;
                if on_segment != self.shyness.is_pointer_inside() {
                    let ev = if on_segment {
                        ShynessEvent::SegmentPointerEnter
                    } else {
                        ShynessEvent::SegmentPointerLeave
                    };
                    let acts = self.shyness.handle_event(ev);
                    self.execute_shyness_actions(coordinator_hwnd, acts);
                }
            }
        }
    }

    fn execute_shyness_actions(&mut self, coordinator_hwnd: HWND, actions: Vec<ShynessAction>) {
        for action in actions {
            match action {
                ShynessAction::ArmShowDelayTimer { delay_ms }
                | ShynessAction::ArmHideDelayTimer { delay_ms } => {
                    unsafe {
                        let _ = SetTimer(
                            Some(coordinator_hwnd),
                            self.delay_timer_id,
                            delay_ms.max(1),
                            None,
                        );
                    }
                }
                ShynessAction::CancelDelayTimer => unsafe {
                    let _ = KillTimer(Some(coordinator_hwnd), self.delay_timer_id);
                },
                ShynessAction::StartSlideAnimation { to_hidden } => {
                    self.anim_last_tick = Some(Instant::now());
                    if !to_hidden {
                        let y_off = self.current_y_offset_px();
                        if let Some(left) = &mut self.left {
                            left.ensure_visible_topmost(
                                self.base_layout.left.unwrap_or(left.rect()),
                                y_off,
                            );
                        }
                        self.center
                            .ensure_visible_topmost(self.base_layout.center, y_off);
                        self.right
                            .ensure_visible_topmost(self.base_layout.right, y_off);
                    }
                    let interval = animation_frame_interval_ms(self.monitor.refresh_hz);
                    unsafe {
                        let _ = SetTimer(Some(coordinator_hwnd), self.anim_timer_id, interval, None);
                    }
                }
                ShynessAction::StopSlideAnimation => {
                    unsafe {
                        let _ = KillTimer(Some(coordinator_hwnd), self.anim_timer_id);
                    }
                    self.anim_last_tick = None;
                }
                ShynessAction::SetTriggerWindowActive(active) => {
                    self.trigger.set_active(active);
                }
                ShynessAction::ApplySlideOffset { progress } => {
                    self.slide_progress_permille = progress;
                    let y_off = self.current_y_offset_px();
                    let visible = self.is_slide_visible();
                    if progress == 0 {
                        if let Some(left) = &mut self.left {
                            left.ensure_visible_topmost(
                                self.base_layout.left.unwrap_or(left.rect()),
                                0,
                            );
                        }
                        self.center
                            .ensure_visible_topmost(self.base_layout.center, 0);
                        self.right
                            .ensure_visible_topmost(self.base_layout.right, 0);
                    } else {
                        if let Some(left) = &mut self.left {
                            left.set_slide_position(
                                self.base_layout.left.unwrap_or(left.rect()),
                                y_off,
                                visible,
                            );
                        }
                        self.center
                            .set_slide_position(self.base_layout.center, y_off, visible);
                        self.right
                            .set_slide_position(self.base_layout.right, y_off, visible);
                    }
                }
            }
        }
        self.sync_keep_alive_timer(coordinator_hwnd);
    }

    fn apply_config(
        &mut self,
        coordinator_hwnd: HWND,
        config: &AuraConfig,
        windows: &[TrackedWindow],
        all_monitors: &[isize],
        render_ctx: &Rc<RenderContext>,
        icon_cache: &Rc<RefCell<IconCache>>,
    ) {
        self.trigger
            .update_bounds(self.monitor.bounds, config.shyness.trigger_height_px);

        let shy_actions = self.shyness.update_config(config.shyness.clone());
        self.execute_shyness_actions(coordinator_hwnd, shy_actions);

        self.sync_windows(coordinator_hwnd, windows, all_monitors, config, render_ctx, icon_cache);

        if let Some(left) = &mut self.left {
            left.update_style(&config.appearance, config.taskbar.size_preset);
        }
        self.center
            .update_style(&config.appearance, config.taskbar.size_preset);
        self.right
            .update_style(&config.appearance, config.taskbar.size_preset);
    }

    fn sync_windows(
        &mut self,
        coordinator_hwnd: HWND,
        windows: &[TrackedWindow],
        all_monitors: &[isize],
        config: &AuraConfig,
        render_ctx: &Rc<RenderContext>,
        icon_cache: &Rc<RefCell<IconCache>>,
    ) {
        let plan = build_center_items(
            &self.monitor,
            &config.taskbar,
            windows,
            all_monitors,
            STAGE1_LEFT_WIDTH_DIP,
            STAGE1_RIGHT_WIDTH_DIP,
        );

        self.base_layout = compute_monitor_layout(
            &self.monitor,
            &config.taskbar,
            STAGE1_LEFT_WIDTH_DIP,
            plan.desired_center_dip,
            STAGE1_RIGHT_WIDTH_DIP,
        );

        let y_off = self.current_y_offset_px();
        let visible = self.is_slide_visible();

        match (self.base_layout.left, &mut self.left) {
            (Some(rect), Some(win)) => {
                win.set_rect_with_offset(rect, y_off, self.monitor.dpi_x, visible);
            }
            (Some(rect), None) => {
                let shifted = RectPx::new(
                    rect.left,
                    rect.top + y_off,
                    rect.right,
                    rect.bottom + y_off,
                );
                if let Ok(mut win) = SegmentWindow::create(
                    SegmentKind::Left,
                    self.monitor.hmonitor_raw,
                    coordinator_hwnd,
                    shifted,
                    self.monitor.dpi_x,
                    "AuraBar • Left".to_string(),
                    config.appearance.clone(),
                    config.taskbar.size_preset,
                    Rc::clone(render_ctx),
                    Rc::clone(icon_cache),
                ) {
                    if !visible {
                        win.set_slide_position(rect, y_off, false);
                    }
                    self.left = Some(win);
                }
            }
            (None, slot @ Some(_)) => {
                *slot = None;
                self.hovered_segments_mask &= !segment_bit(SegmentKind::Left);
            }
            (None, None) => {}
        }

        self.center
            .set_rect_with_offset(self.base_layout.center, y_off, self.monitor.dpi_x, visible);
        self.right
            .set_rect_with_offset(self.base_layout.right, y_off, self.monitor.dpi_x, visible);

        self.center_items = plan.items.clone();
        self.center
            .set_center_model(plan.items, plan.separator_x_dip);
    }

    fn assert_topmost(&self) {
        if let Some(left) = &self.left {
            left.assert_topmost();
        }
        self.center.assert_topmost();
        self.right.assert_topmost();
        self.trigger.assert_topmost_if_active();
    }

    fn sync_shyness_lock(&mut self, coordinator_hwnd: HWND) {
        let combined = self.popup_locked || self.overlay_locked;
        let acts = self
            .shyness
            .handle_event(ShynessEvent::LockChanged(combined));
        self.execute_shyness_actions(coordinator_hwnd, acts);
    }

    fn set_popup_lock(&mut self, coordinator_hwnd: HWND, locked: bool) {
        self.popup_locked = locked;
        self.sync_shyness_lock(coordinator_hwnd);
    }

    fn set_overlay_lock(&mut self, coordinator_hwnd: HWND, locked: bool) {
        self.overlay_locked = locked;
        self.sync_shyness_lock(coordinator_hwnd);
    }

    fn refresh_pointer_presence(&mut self, coordinator_hwnd: HWND) {
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt).is_err() } {
            return;
        }
        let mut new_mask = 0u8;
        if self
            .left
            .as_ref()
            .is_some_and(|w| w.contains_screen_point(pt.x, pt.y))
        {
            new_mask |= segment_bit(SegmentKind::Left);
        }
        if self.center.contains_screen_point(pt.x, pt.y) {
            new_mask |= segment_bit(SegmentKind::Center);
        }
        if self.right.contains_screen_point(pt.x, pt.y) {
            new_mask |= segment_bit(SegmentKind::Right);
        }

        let is_inside = if self.shyness.is_occluded() {
            is_point_in_keep_alive_band(
                self.monitor.bounds,
                self.base_layout.center.top,
                pt.x,
                pt.y,
            )
        } else {
            new_mask != 0
        };
        self.hovered_segments_mask = new_mask;

        if is_inside != self.shyness.is_pointer_inside() {
            let ev = if is_inside {
                ShynessEvent::SegmentPointerEnter
            } else {
                ShynessEvent::SegmentPointerLeave
            };
            let acts = self.shyness.handle_event(ev);
            self.execute_shyness_actions(coordinator_hwnd, acts);
        }
    }
}

/// Manages one floating segment set and independent Intelli-Hide FSM per connected monitor.
pub struct TaskbarManager {
    coordinator_hwnd: HWND,
    render_ctx: Rc<RenderContext>,
    icon_cache: Rc<RefCell<IconCache>>,
    monitors: Vec<MonitorTaskbar>,
    active_overlay: ActiveShellOverlay,
    active_overlay_info: Option<ShellOverlayWindowInfo>,
    last_closed_overlay: Option<(ActiveShellOverlay, Instant)>,
    overlay_on_press: Option<(SystemButtonKind, ActiveShellOverlay)>,
    pending_overlay_switch: Option<(SystemButtonKind, isize)>,
    pending_overlay_target: Option<PendingOverlayTarget>,
    launcher_visible: Option<bool>,
    config: AuraConfig,
}

impl TaskbarManager {
    pub fn new(
        coordinator_hwnd: HWND,
        render_ctx: Rc<RenderContext>,
        config: AuraConfig,
    ) -> Result<Self> {
        let mut mgr = Self {
            coordinator_hwnd,
            render_ctx,
            icon_cache: Rc::new(RefCell::new(IconCache::new())),
            monitors: Vec::new(),
            active_overlay: ActiveShellOverlay::None,
            active_overlay_info: None,
            last_closed_overlay: None,
            overlay_on_press: None,
            pending_overlay_switch: None,
            pending_overlay_target: None,
            launcher_visible: None,
            config,
        };
        mgr.rebuild_for_monitors()?;
        Ok(mgr)
    }

    fn trigger_system_button_hotkey(&self, target: SystemButtonKind) {
        match target {
            SystemButtonKind::Start => handle_start_button_click(&self.config.start_menu),
            SystemButtonKind::Search => send_win_combo(VK_S),
            SystemButtonKind::TaskView => send_win_combo(VK_TAB),
        }
    }

    fn arm_overlay_verify_timer(&self) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_OVERLAY_REPOSITION_VERIFY,
                    OVERLAY_REPOSITION_VERIFY_DELAY_MS,
                    None,
                );
            }
        }
    }

    fn kill_overlay_verify_timer(&self) {
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_OVERLAY_REPOSITION_VERIFY);
            }
        }
    }

    fn clear_pending_overlay_target(&mut self) {
        self.pending_overlay_target = None;
        self.kill_overlay_verify_timer();
    }

    fn begin_pending_overlay_open(&mut self, target: SystemButtonKind, target_hmonitor_raw: isize) {
        let kind = match target {
            SystemButtonKind::Start => Some(ShellOverlayKind::Start),
            SystemButtonKind::Search => Some(ShellOverlayKind::Search),
            SystemButtonKind::TaskView => None,
        };
        if let Some(kind) = kind {
            let fg_hwnd = unsafe { GetForegroundWindow() };
            let fg_hmon = if !fg_hwnd.is_invalid() {
                unsafe { MonitorFromWindow(fg_hwnd, MONITOR_DEFAULTTONEAREST).0 as isize }
            } else {
                0
            };
            debug!(
                ?kind,
                target_hmonitor = target_hmonitor_raw,
                fg_hmonitor = fg_hmon,
                ttl_ms = PENDING_OVERLAY_TARGET_TTL_MS,
                "Recorded pending_overlay_target for system button click"
            );
            self.pending_overlay_target = Some(PendingOverlayTarget {
                kind,
                target_hmonitor_raw,
                created_at: Instant::now(),
                seen_open: false,
                repositioned_once: false,
            });
            self.arm_overlay_verify_timer();
        } else {
            self.clear_pending_overlay_target();
        }
        self.trigger_system_button_hotkey(target);
    }

    fn fallback_start_hmonitor_raw(&self) -> isize {
        let ttl = Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS);
        let now = Instant::now();
        if let Some(pending) = self.pending_overlay_target {
            if pending.is_active_for(ShellOverlayKind::Start, now, ttl) {
                return pending.target_hmonitor_raw;
            }
        }
        0
    }

    fn apply_pending_overlay_reposition(
        &mut self,
        eval: &mut OcclusionEvaluation,
        targets: &[MonitorOcclusionTarget],
    ) {
        let Some(mut pending) = self.pending_overlay_target else {
            return;
        };
        let ttl = Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS);
        if !pending.is_active_for(pending.kind, Instant::now(), ttl) {
            debug!(
                kind = ?pending.kind,
                target_hmonitor = pending.target_hmonitor_raw,
                "pending_overlay_target expired"
            );
            self.clear_pending_overlay_target();
            return;
        }
        if eval.active_overlay == ActiveShellOverlay::TaskView {
            return;
        }

        let overlay_hwnd_raw = eval
            .overlay_info
            .as_ref()
            .filter(|i| i.overlay.kind() == Some(pending.kind))
            .map(|i| i.hwnd_raw)
            .or_else(|| {
                find_shell_overlay_window(pending.kind, self.launcher_visible)
                    .map(|i| i.hwnd_raw)
            });

        if let Some(hwnd_raw) = overlay_hwnd_raw.filter(|&h| h != 0) {
            pending.seen_open = true;
            if let Some(dst_tb) = self
                .monitors
                .iter()
                .find(|m| m.monitor.hmonitor_raw == pending.target_hmonitor_raw)
            {
                let dst_bounds = dst_tb.monitor.bounds;
                let dst_bar_top = dst_tb.base_layout.center.top;
                let hwnd = HWND(hwnd_raw as *mut _);
                let cur_hmon =
                    unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize };
                if cur_hmon != pending.target_hmonitor_raw {
                    if let Some(new_rect) = reposition_shell_overlay_window(
                        hwnd,
                        pending.target_hmonitor_raw,
                        dst_bounds,
                        dst_bar_top,
                    ) {
                        pending.repositioned_once = true;
                        self.arm_overlay_verify_timer();
                        *eval = evaluate_monitors_occlusion_with_hints(
                            targets,
                            self.launcher_visible,
                            pending.target_hmonitor_raw,
                        );
                        if eval.active_overlay.kind() == Some(pending.kind)
                            && eval.active_overlay.hmonitor_raw()
                                != Some(pending.target_hmonitor_raw)
                        {
                            debug!(
                                kind = ?pending.kind,
                                expected_hmon = pending.target_hmonitor_raw,
                                actual_overlay = ?eval.active_overlay,
                                moved_rect = ?new_rect,
                                "Overlay monitor differs immediately after SetWindowPos; verify timer armed"
                            );
                        }
                    }
                }
            }
            self.pending_overlay_target = Some(pending);
        } else if pending.seen_open && !eval.active_overlay.is_active() {
            self.clear_pending_overlay_target();
        }
    }

    pub fn set_initial_launcher_visible(&mut self, visible: Option<bool>) {
        self.launcher_visible = visible;
    }

    pub fn is_launcher_marked_visible(&self) -> bool {
        self.launcher_visible == Some(true)
    }

    pub fn sync_launcher_visibility_from_query(&mut self, visible: Option<bool>) {
        if let Some(v) = visible {
            if self.launcher_visible != Some(v) {
                debug!(
                    from = ?self.launcher_visible,
                    to = v,
                    "Synchronized launcher_visible via IAppVisibility::IsLauncherVisible"
                );
                self.launcher_visible = Some(v);
            }
        }
    }

    pub fn handle_launcher_visibility_change(&mut self, visible: bool) {
        debug!(
            visible,
            prev = ?self.launcher_visible,
            "Handling WM_APP_LAUNCHER_VISIBILITY"
        );
        self.launcher_visible = Some(visible);
        if visible {
            self.arm_overlay_verify_timer();
        }
        self.evaluate_occlusions();
    }

    fn cancel_pending_overlay_switch(&mut self) {
        self.pending_overlay_switch = None;
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.coordinator_hwnd), TIMER_SYSTEM_OVERLAY_SWITCH);
            }
        }
    }

    fn schedule_overlay_switch(&mut self, target: SystemButtonKind, target_hmonitor_raw: isize) {
        self.cancel_pending_overlay_switch();
        self.pending_overlay_switch = Some((target, target_hmonitor_raw));
        if !self.coordinator_hwnd.is_invalid() {
            unsafe {
                let _ = SetTimer(
                    Some(self.coordinator_hwnd),
                    TIMER_SYSTEM_OVERLAY_SWITCH,
                    OVERLAY_SWITCH_DELAY_MS,
                    None,
                );
            }
        }
        debug!(
            ?target,
            target_hmonitor = target_hmonitor_raw,
            delay_ms = OVERLAY_SWITCH_DELAY_MS,
            "Scheduled deferred system overlay switch"
        );
    }

    fn sync_active_overlay_highlights(&mut self) {
        for tb in &mut self.monitors {
            let active_btn = if self.active_overlay.applies_to_monitor(tb.monitor.hmonitor_raw) {
                overlay_to_system_button(self.active_overlay)
            } else {
                None
            };
            tb.center.set_active_system_button(active_btn);
        }
    }

    pub fn kill_all_timers(&mut self) {
        self.cancel_pending_overlay_switch();
        self.clear_pending_overlay_target();
        for tb in &mut self.monitors {
            tb.kill_timers(self.coordinator_hwnd);
        }
    }

    pub fn rebuild_for_monitors(&mut self) -> Result<()> {
        self.kill_all_timers();
        self.overlay_on_press = None;
        self.clear_pending_overlay_target();
        self.monitors.clear();

        let detected = enumerate_monitors();
        info!(count = detected.len(), "Building taskbar segments for monitors");

        for (idx, mon) in detected.into_iter().enumerate() {
            let tb = MonitorTaskbar::create(
                idx,
                mon,
                self.coordinator_hwnd,
                &self.config,
                &self.render_ctx,
                &self.icon_cache,
            )?;
            self.monitors.push(tb);
        }
        self.sync_active_overlay_highlights();
        Ok(())
    }

    pub fn invalidate_icon_hwnd(&self, hwnd_raw: isize) {
        self.icon_cache.borrow_mut().invalidate_hwnd(hwnd_raw);
    }

    pub fn apply_config(&mut self, config: AuraConfig, windows: &[TrackedWindow]) {
        self.config = config;
        let all_monitors: Vec<isize> = self.monitors.iter().map(|m| m.monitor.hmonitor_raw).collect();
        for tb in &mut self.monitors {
            tb.apply_config(
                self.coordinator_hwnd,
                &self.config,
                windows,
                &all_monitors,
                &self.render_ctx,
                &self.icon_cache,
            );
        }
    }

    pub fn sync_windows(&mut self, windows: &[TrackedWindow]) {
        let all_monitors: Vec<isize> = self.monitors.iter().map(|m| m.monitor.hmonitor_raw).collect();
        for tb in &mut self.monitors {
            tb.sync_windows(
                self.coordinator_hwnd,
                windows,
                &all_monitors,
                &self.config,
                &self.render_ctx,
                &self.icon_cache,
            );
        }
    }

    pub fn evaluate_occlusions(&mut self) {
        let targets: Vec<MonitorOcclusionTarget> = self
            .monitors
            .iter()
            .map(|tb| MonitorOcclusionTarget {
                hmonitor_raw: tb.monitor.hmonitor_raw,
                bounds: tb.monitor.bounds,
                work_area: tb.monitor.work_area,
                taskbar_zone: tb.base_layout.taskbar_zone,
            })
            .collect();

        let mut eval = evaluate_monitors_occlusion_with_hints(
            &targets,
            self.launcher_visible,
            self.fallback_start_hmonitor_raw(),
        );
        self.apply_pending_overlay_reposition(&mut eval, &targets);

        if self.active_overlay != eval.active_overlay {
            let prev_overlay = self.active_overlay;
            if prev_overlay.is_active() && !eval.active_overlay.is_active() {
                self.last_closed_overlay = Some((prev_overlay, Instant::now()));
            }
            let log_info = eval
                .overlay_info
                .as_ref()
                .or(self.active_overlay_info.as_ref());
            let process_name = log_info.map_or("", |i| i.process_name.as_str());
            let class_name = log_info.map_or("", |i| i.class_name.as_str());
            let hwnd_raw = log_info.map_or(0, |i| i.hwnd_raw);
            let hmonitor = eval
                .active_overlay
                .hmonitor_raw()
                .or_else(|| prev_overlay.hmonitor_raw());
            debug!(
                from = ?prev_overlay,
                to = ?eval.active_overlay,
                process = %process_name,
                class = %class_name,
                hwnd = format_args!("0x{:X}", hwnd_raw),
                ?hmonitor,
                "ActiveShellOverlay changed"
            );
            self.active_overlay = eval.active_overlay;
            self.active_overlay_info = eval.overlay_info;
            self.sync_active_overlay_highlights();
        } else {
            self.active_overlay_info = eval.overlay_info;
        }

        let coord = self.coordinator_hwnd;
        for (tb, occluder) in self.monitors.iter_mut().zip(eval.per_monitor) {
            let overlay_applies = self.active_overlay.applies_to_monitor(tb.monitor.hmonitor_raw);
            let occluded = occluder.is_some();
            if tb.shyness.is_occluded() != occluded {
                match occluder {
                    Some(info) => debug!(
                        monitor = %tb.monitor.device_name,
                        hwnd = format_args!("0x{:X}", info.hwnd_raw),
                        class = %info.class_name,
                        title = %info.title,
                        rect = ?info.rect,
                        is_zoomed = info.is_zoomed,
                        "Monitor occlusion changed -> true"
                    ),
                    None => debug!(
                        monitor = %tb.monitor.device_name,
                        "Monitor occlusion changed -> false"
                    ),
                }
            }
            if overlay_applies {
                tb.set_overlay_lock(coord, true);
                let acts = tb
                    .shyness
                    .handle_event(ShynessEvent::OcclusionChanged(occluded));
                tb.execute_shyness_actions(coord, acts);
                if matches!(tb.shyness.state(), ShynessState::Visible | ShynessState::Showing) {
                    tb.assert_topmost();
                }
            } else {
                let acts = tb
                    .shyness
                    .handle_event(ShynessEvent::OcclusionChanged(occluded));
                tb.execute_shyness_actions(coord, acts);
                tb.set_overlay_lock(coord, false);
            }
        }
    }

    /// Re-asserts Z-order after a foreground window switch: keeps hidden monitors' 2px
    /// trigger windows on top and visible unoccluded (or overlay-held) bars above newly focused windows.
    pub fn on_foreground_changed(&self) {
        for tb in &self.monitors {
            match tb.shyness.state() {
                ShynessState::Hidden | ShynessState::Peeking => {
                    tb.trigger.assert_topmost_if_active();
                }
                ShynessState::Visible
                    if !tb.shyness.is_occluded()
                        || self.active_overlay.applies_to_monitor(tb.monitor.hmonitor_raw) =>
                {
                    tb.assert_topmost();
                }
                _ => {}
            }
        }
    }

    pub fn handle_display_or_power_reset(&mut self) {
        for tb in &mut self.monitors {
            let acts = tb.shyness.handle_event(ShynessEvent::DisplayOrPowerReset);
            tb.execute_shyness_actions(self.coordinator_hwnd, acts);
        }
    }

    pub fn handle_trigger_event(&mut self, event: TriggerUiEvent) {
        let coord = self.coordinator_hwnd;
        if let Some(tb) = self
            .monitors
            .iter_mut()
            .find(|m| m.monitor.hmonitor_raw == event.hmonitor_raw)
        {
            // Ignore stale trigger events whenever the trigger window is hidden.
            if !matches!(tb.shyness.state(), ShynessState::Hidden | ShynessState::Peeking) {
                return;
            }
            let shy_ev = if event.entered {
                ShynessEvent::EdgeTriggerEnter
            } else {
                ShynessEvent::EdgeTriggerLeave
            };
            let acts = tb.shyness.handle_event(shy_ev);
            tb.execute_shyness_actions(coord, acts);
        }
    }

    pub fn handle_timer(&mut self, timer_id: usize) -> bool {
        let coord = self.coordinator_hwnd;
        if timer_id == TIMER_SYSTEM_OVERLAY_SWITCH {
            if !coord.is_invalid() {
                unsafe {
                    let _ = KillTimer(Some(coord), TIMER_SYSTEM_OVERLAY_SWITCH);
                }
            }
            if let Some((target, target_hmonitor_raw)) = self.pending_overlay_switch.take() {
                debug!(
                    ?target,
                    target_hmonitor = target_hmonitor_raw,
                    "Executing deferred system overlay switch hotkey"
                );
                self.begin_pending_overlay_open(target, target_hmonitor_raw);
            }
            return true;
        }
        if timer_id == TIMER_OVERLAY_REPOSITION_VERIFY {
            self.kill_overlay_verify_timer();
            self.evaluate_occlusions();
            if let Some(pending) = self.pending_overlay_target {
                let confirmed = self.active_overlay.kind() == Some(pending.kind)
                    && self.active_overlay.hmonitor_raw() == Some(pending.target_hmonitor_raw);
                let expired =
                    !pending.is_active_for(pending.kind, Instant::now(), Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS));
                if confirmed || expired {
                    debug!(
                        kind = ?pending.kind,
                        target_hmonitor = pending.target_hmonitor_raw,
                        confirmed,
                        expired,
                        "Cleared pending_overlay_target after verify timer"
                    );
                    self.pending_overlay_target = None;
                }
            }
            return true;
        }
        for tb in &mut self.monitors {
            if timer_id == tb.delay_timer_id {
                unsafe {
                    let _ = KillTimer(Some(coord), tb.delay_timer_id);
                }
                let acts = tb.shyness.handle_event(ShynessEvent::TimerTick);
                tb.execute_shyness_actions(coord, acts);
                return true;
            }
            if timer_id == tb.anim_timer_id {
                let now = Instant::now();
                let dt_ms = tb
                    .anim_last_tick
                    .map(|prev| now.saturating_duration_since(prev).as_secs_f32() * 1000.0)
                    .unwrap_or_else(|| animation_frame_interval_ms(tb.monitor.refresh_hz) as f32);
                tb.anim_last_tick = Some(now);
                let acts = tb
                    .shyness
                    .handle_event(ShynessEvent::AnimationStep { dt_ms });
                tb.execute_shyness_actions(coord, acts);
                return true;
            }
            if timer_id == tb.keep_alive_timer_id {
                if tb.shyness.should_poll_keep_alive() {
                    tb.poll_keep_alive(coord);
                } else {
                    tb.sync_keep_alive_timer(coord);
                }
                return true;
            }
        }
        false
    }

    pub fn set_monitor_lock(&mut self, hmonitor_raw: isize, locked: bool) {
        let coord = self.coordinator_hwnd;
        if let Some(tb) = self
            .monitors
            .iter_mut()
            .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
        {
            tb.set_popup_lock(coord, locked);
        }
    }

    pub fn refresh_pointer_presence(&mut self, hmonitor_raw: isize) {
        let coord = self.coordinator_hwnd;
        if let Some(tb) = self
            .monitors
            .iter_mut()
            .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
        {
            tb.refresh_pointer_presence(coord);
        }
    }

    /// Processes a single UI event from a segment HWND. Returns a `PendingPopupMenu` when a
    /// click should display the dark Fluent menu outside any `RefCell` borrow.
    pub fn handle_segment_event(&mut self, event: SegmentUiEvent) -> Option<PendingPopupMenu> {
        let coord = self.coordinator_hwnd;
        match event {
            SegmentUiEvent::PointerEnter { hmonitor_raw, kind } => {
                if let Some(tb) = self
                    .monitors
                    .iter_mut()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                {
                    let was_empty = tb.hovered_segments_mask == 0;
                    tb.hovered_segments_mask |= segment_bit(kind);
                    if tb.shyness.is_occluded() {
                        if tb.shyness.state() == ShynessState::Hiding {
                            let acts = tb.shyness.handle_event(ShynessEvent::SegmentPointerEnter);
                            tb.execute_shyness_actions(coord, acts);
                        } else {
                            tb.poll_keep_alive(coord);
                        }
                    } else if was_empty {
                        let acts = tb.shyness.handle_event(ShynessEvent::SegmentPointerEnter);
                        tb.execute_shyness_actions(coord, acts);
                    }
                }
                None
            }
            SegmentUiEvent::PointerLeave { hmonitor_raw, kind } => {
                if let Some(tb) = self
                    .monitors
                    .iter_mut()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                {
                    tb.hovered_segments_mask &= !segment_bit(kind);
                    if tb.shyness.is_occluded() {
                        // Keep-alive band is the source of truth while occluded so crossing gaps
                        // or resting at y = monitor.bottom - 1 never triggers premature hiding.
                        tb.poll_keep_alive(coord);
                    } else if tb.hovered_segments_mask == 0 {
                        let acts = tb.shyness.handle_event(ShynessEvent::SegmentPointerLeave);
                        tb.execute_shyness_actions(coord, acts);
                    }
                }
                None
            }
            SegmentUiEvent::LeftButtonDown {
                hmonitor_raw,
                item_index,
            } => {
                self.cancel_pending_overlay_switch();
                let sys_btn = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                    .and_then(|tb| tb.center_items.get(item_index))
                    .and_then(|item| match item.kind {
                        CenterItemKind::System(sys) => Some(sys),
                        _ => None,
                    });
                if let Some(sys) = sys_btn {
                    self.evaluate_occlusions();
                    let snap = resolve_overlay_on_press(
                        self.active_overlay,
                        self.last_closed_overlay,
                        Instant::now(),
                        Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS),
                    );
                    debug!(
                        target = ?sys,
                        ?snap,
                        active = ?self.active_overlay,
                        "Captured overlay_on_press"
                    );
                    self.overlay_on_press = Some((sys, snap));
                } else {
                    self.overlay_on_press = None;
                }
                None
            }
            SegmentUiEvent::LeftClick {
                hmonitor_raw,
                item_index,
                screen_x: _,
                screen_y: _,
            } => {
                self.cancel_pending_overlay_switch();
                let sys_btn = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)
                    .and_then(|tb| tb.center_items.get(item_index))
                    .and_then(|item| match item.kind {
                        CenterItemKind::System(sys) => Some(sys),
                        _ => None,
                    });
                if let Some(sys) = sys_btn {
                    self.evaluate_occlusions();
                    let pressed = self.overlay_on_press.take();
                    let overlay_on_press = match pressed {
                        Some((btn, snap)) if btn == sys => snap,
                        _ => resolve_overlay_on_press(
                            self.active_overlay,
                            self.last_closed_overlay,
                            Instant::now(),
                            Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS),
                        ),
                    };
                    let action = decide_system_button_action(overlay_on_press, self.active_overlay, sys);
                    debug!(
                        hmonitor = hmonitor_raw,
                        target = ?sys,
                        ?overlay_on_press,
                        current_active = ?self.active_overlay,
                        ?action,
                        "System button click decision"
                    );
                    self.last_closed_overlay = None;
                    match action {
                        SystemButtonAction::NoOp => {
                            self.clear_pending_overlay_target();
                        }
                        SystemButtonAction::Dismiss(DismissMethod::Escape) => {
                            self.clear_pending_overlay_target();
                            send_escape_key();
                        }
                        SystemButtonAction::Dismiss(DismissMethod::WinKey) => {
                            self.clear_pending_overlay_target();
                            send_win_key();
                        }
                        SystemButtonAction::OpenImmediate(target) => {
                            self.begin_pending_overlay_open(target, hmonitor_raw);
                        }
                        SystemButtonAction::Switch {
                            dismiss_current,
                            open_target,
                        } => {
                            self.clear_pending_overlay_target();
                            if let Some(method) = dismiss_current {
                                match method {
                                    DismissMethod::Escape => send_escape_key(),
                                    DismissMethod::WinKey => send_win_key(),
                                }
                            }
                            self.schedule_overlay_switch(open_target, hmonitor_raw);
                        }
                    }
                    return None;
                }

                self.clear_pending_overlay_target();
                self.overlay_on_press = None;
                let tb = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;
                let item = tb.center_items.get(item_index)?;
                debug!(
                    hmonitor = hmonitor_raw,
                    item_index,
                    kind = ?item.kind,
                    "Handling LeftClick on center item"
                );
                match &item.kind {
                    CenterItemKind::System(_) => None,
                    CenterItemKind::PinnedApp { exe_path, .. } => {
                        launch_command(exe_path);
                        None
                    }
                    CenterItemKind::Window { hwnd_raw, .. } => {
                        toggle_or_activate_window(HWND(*hwnd_raw as *mut _), true);
                        None
                    }
                    CenterItemKind::AppGroup {
                        exe_path,
                        launch_command: cmd,
                        windows,
                        ..
                    } => {
                        let rep_hwnd = windows
                            .iter()
                            .find(|w| w.is_active)
                            .or_else(|| windows.first())
                            .map(|w| w.hwnd_raw);
                        let header_name = resolve_app_display_name(
                            rep_hwnd,
                            cmd.as_deref(),
                            exe_path.as_deref(),
                        );
                        let [l, _, r, _] = item.rect_dip;
                        let anchor_center_x =
                            tb.center.rect().left + dip_to_px((l + r) * 0.5, tb.monitor.scale);
                        let anchor_top_y = tb.center.rect().top;

                        let mut rows = Vec::with_capacity(windows.len() + 1);
                        rows.push(MenuRow::Header(header_name));
                        {
                            let mut cache = self.icon_cache.borrow_mut();
                            for w in windows {
                                let icon = cache
                                    .resolve_window_icon(
                                        &self.render_ctx.wic_factory,
                                        HWND(w.hwnd_raw as *mut _),
                                        exe_path.as_deref(),
                                    )
                                    .map(|ci| MenuRowIcon::Bitmap(ci.image))
                                    .unwrap_or(MenuRowIcon::Glyph(MenuGlyph::AppFallback));
                                rows.push(MenuRow::Item {
                                    label: w.title.clone(),
                                    icon,
                                    command: PopupMenuCommand::ActivateWindow(w.hwnd_raw),
                                    checked: w.is_active,
                                    enabled: true,
                                });
                            }
                        }

                        Some(PendingPopupMenu {
                            hmonitor_raw,
                            monitor_bounds: tb.monitor.bounds,
                            dpi: tb.monitor.dpi_x,
                            anchor_center_x,
                            anchor_top_y,
                            appearance: self.config.appearance.clone(),
                            render_ctx: Rc::clone(&self.render_ctx),
                            rows,
                        })
                    }
                }
            }
            SegmentUiEvent::MiddleClick {
                hmonitor_raw,
                item_index,
            } => {
                self.cancel_pending_overlay_switch();
                self.clear_pending_overlay_target();
                self.overlay_on_press = None;
                let tb = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;
                let item = tb.center_items.get(item_index)?;
                debug!(
                    hmonitor = hmonitor_raw,
                    item_index,
                    kind = ?item.kind,
                    "Handling MiddleClick on center item"
                );
                match &item.kind {
                    CenterItemKind::PinnedApp { exe_path, .. } => launch_command(exe_path),
                    CenterItemKind::Window {
                        launch_command: cmd,
                        exe_path,
                        ..
                    }
                    | CenterItemKind::AppGroup {
                        launch_command: cmd,
                        exe_path,
                        ..
                    } => {
                        if let Some(target) = cmd.as_deref().or(exe_path.as_deref()) {
                            launch_command(target);
                        }
                    }
                    _ => {}
                }
                None
            }
            SegmentUiEvent::RightClick {
                hmonitor_raw,
                kind,
                item_index,
                screen_x,
                screen_y,
            } => {
                self.cancel_pending_overlay_switch();
                self.clear_pending_overlay_target();
                self.overlay_on_press = None;
                debug!(
                    hmonitor = hmonitor_raw,
                    ?kind,
                    ?item_index,
                    screen_x,
                    screen_y,
                    "Handling RightClick"
                );
                let tb = self
                    .monitors
                    .iter()
                    .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;
                let item = if kind == SegmentKind::Center {
                    item_index.and_then(|idx| tb.center_items.get(idx))
                } else {
                    None
                };

                let seg_rect = match kind {
                    SegmentKind::Left => tb
                        .left
                        .as_ref()
                        .map(|w| w.rect())
                        .unwrap_or(tb.base_layout.center),
                    SegmentKind::Center => tb.center.rect(),
                    SegmentKind::Right => tb.right.rect(),
                };

                let (anchor_center_x, anchor_top_y) = match item {
                    Some(it)
                        if matches!(
                            it.kind,
                            CenterItemKind::PinnedApp { .. }
                                | CenterItemKind::Window { .. }
                                | CenterItemKind::AppGroup { .. }
                        ) =>
                    {
                        let [l, _, r, _] = it.rect_dip;
                        (
                            tb.center.rect().left + dip_to_px((l + r) * 0.5, tb.monitor.scale),
                            tb.center.rect().top,
                        )
                    }
                    _ => (screen_x, seg_rect.top),
                };

                let mut rows = Vec::new();
                match item.map(|i| &i.kind) {
                    Some(CenterItemKind::PinnedApp { exe_path, .. }) => {
                        let display_name =
                            resolve_app_display_name(None, Some(exe_path), Some(exe_path));
                        let jl = load_app_jump_list(
                            &self.render_ctx.wic_factory,
                            None,
                            Some(exe_path),
                            Some(exe_path),
                            self.config.taskbar.jump_list_max_items,
                        );
                        push_jump_list_rows(&mut rows, jl);
                        let app_icon = self
                            .icon_cache
                            .borrow_mut()
                            .resolve_exe_icon(&self.render_ctx.wic_factory, exe_path)
                            .map(|ci| MenuRowIcon::Bitmap(ci.image))
                            .unwrap_or(MenuRowIcon::Glyph(MenuGlyph::AppFallback));
                        rows.push(MenuRow::Item {
                            label: display_name,
                            icon: app_icon,
                            command: PopupMenuCommand::LaunchApp(exe_path.clone()),
                            checked: false,
                            enabled: true,
                        });
                        rows.push(MenuRow::Item {
                            label: "Открепить от панели задач".to_string(),
                            icon: MenuRowIcon::Glyph(MenuGlyph::Unpin),
                            command: PopupMenuCommand::TogglePin(exe_path.clone()),
                            checked: false,
                            enabled: true,
                        });
                    }
                    Some(CenterItemKind::Window {
                        hwnd_raw,
                        exe_path,
                        launch_command: cmd,
                        is_pinned,
                        ..
                    }) => {
                        let display_name = resolve_app_display_name(
                            Some(*hwnd_raw),
                            cmd.as_deref(),
                            exe_path.as_deref(),
                        );
                        let jl = load_app_jump_list(
                            &self.render_ctx.wic_factory,
                            Some(*hwnd_raw),
                            exe_path.as_deref(),
                            cmd.as_deref(),
                            self.config.taskbar.jump_list_max_items,
                        );
                        push_jump_list_rows(&mut rows, jl);
                        let app_icon = self
                            .icon_cache
                            .borrow_mut()
                            .resolve_window_icon(
                                &self.render_ctx.wic_factory,
                                HWND(*hwnd_raw as *mut _),
                                exe_path.as_deref(),
                            )
                            .map(|ci| MenuRowIcon::Bitmap(ci.image))
                            .unwrap_or(MenuRowIcon::Glyph(MenuGlyph::AppFallback));
                        if let Some(target) = cmd.as_deref().or(exe_path.as_deref()) {
                            rows.push(MenuRow::Item {
                                label: display_name,
                                icon: app_icon,
                                command: PopupMenuCommand::LaunchApp(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                            rows.push(MenuRow::Item {
                                label: if *is_pinned {
                                    "Открепить от панели задач"
                                } else {
                                    "Закрепить на панели задач"
                                }
                                .to_string(),
                                icon: MenuRowIcon::Glyph(if *is_pinned {
                                    MenuGlyph::Unpin
                                } else {
                                    MenuGlyph::Pin
                                }),
                                command: PopupMenuCommand::TogglePin(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                        }
                        rows.push(MenuRow::Item {
                            label: "Закрыть окно".to_string(),
                            icon: MenuRowIcon::Glyph(MenuGlyph::Close),
                            command: PopupMenuCommand::CloseWindows(vec![*hwnd_raw]),
                            checked: false,
                            enabled: true,
                        });
                    }
                    Some(CenterItemKind::AppGroup {
                        exe_path,
                        launch_command: cmd,
                        windows,
                        is_pinned,
                        ..
                    }) => {
                        let rep_hwnd = windows
                            .iter()
                            .find(|w| w.is_active)
                            .or_else(|| windows.first())
                            .map(|w| w.hwnd_raw);
                        let display_name = resolve_app_display_name(
                            rep_hwnd,
                            cmd.as_deref(),
                            exe_path.as_deref(),
                        );
                        let jl = load_app_jump_list(
                            &self.render_ctx.wic_factory,
                            rep_hwnd,
                            exe_path.as_deref(),
                            cmd.as_deref(),
                            self.config.taskbar.jump_list_max_items,
                        );
                        push_jump_list_rows(&mut rows, jl);
                        let app_icon = {
                            let mut cache = self.icon_cache.borrow_mut();
                            match rep_hwnd {
                                Some(raw) => cache.resolve_window_icon(
                                    &self.render_ctx.wic_factory,
                                    HWND(raw as *mut _),
                                    exe_path.as_deref(),
                                ),
                                None => exe_path
                                    .as_deref()
                                    .and_then(|p| cache.resolve_exe_icon(&self.render_ctx.wic_factory, p)),
                            }
                            .map(|ci| MenuRowIcon::Bitmap(ci.image))
                            .unwrap_or(MenuRowIcon::Glyph(MenuGlyph::AppFallback))
                        };
                        if let Some(target) = cmd.as_deref().or(exe_path.as_deref()) {
                            rows.push(MenuRow::Item {
                                label: display_name,
                                icon: app_icon,
                                command: PopupMenuCommand::LaunchApp(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                            rows.push(MenuRow::Item {
                                label: if *is_pinned {
                                    "Открепить от панели задач"
                                } else {
                                    "Закрепить на панели задач"
                                }
                                .to_string(),
                                icon: MenuRowIcon::Glyph(if *is_pinned {
                                    MenuGlyph::Unpin
                                } else {
                                    MenuGlyph::Pin
                                }),
                                command: PopupMenuCommand::TogglePin(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                        }
                        rows.push(MenuRow::Item {
                            label: format!("Закрыть все окна ({})", windows.len()),
                            icon: MenuRowIcon::Glyph(MenuGlyph::Close),
                            command: PopupMenuCommand::CloseWindows(
                                windows.iter().map(|w| w.hwnd_raw).collect(),
                            ),
                            checked: false,
                            enabled: true,
                        });
                    }
                    Some(CenterItemKind::System(_)) | None => {
                        rows.push(MenuRow::Item {
                            label: "Диспетчер задач".to_string(),
                            icon: MenuRowIcon::Glyph(MenuGlyph::TaskManager),
                            command: PopupMenuCommand::LaunchTaskManager,
                            checked: false,
                            enabled: true,
                        });
                        rows.push(MenuRow::Item {
                            label: "Настройки AuraBar".to_string(),
                            icon: MenuRowIcon::Glyph(MenuGlyph::Settings),
                            command: PopupMenuCommand::OpenSettings,
                            checked: false,
                            enabled: is_settings_available(),
                        });
                        rows.push(MenuRow::Separator);
                        rows.push(MenuRow::Item {
                            label: "Выход из AuraBar".to_string(),
                            icon: MenuRowIcon::Glyph(MenuGlyph::Exit),
                            command: PopupMenuCommand::ExitAuraBar,
                            checked: false,
                            enabled: true,
                        });
                    }
                }

                Some(PendingPopupMenu {
                    hmonitor_raw,
                    monitor_bounds: tb.monitor.bounds,
                    dpi: tb.monitor.dpi_x,
                    anchor_center_x,
                    anchor_top_y,
                    appearance: self.config.appearance.clone(),
                    render_ctx: Rc::clone(&self.render_ctx),
                    rows,
                })
            }
        }
    }

    /// Executes a selected popup menu command. Returns `true` if AuraBar should exit.
    pub fn execute_menu_command(
        &mut self,
        command: PopupMenuCommand,
        config_path: &Path,
        windows: &[TrackedWindow],
    ) -> bool {
        self.cancel_pending_overlay_switch();
        self.clear_pending_overlay_target();
        self.overlay_on_press = None;
        debug!(?command, "Executing popup menu command");
        match command {
            PopupMenuCommand::ActivateWindow(hwnd_raw) => {
                toggle_or_activate_window(HWND(hwnd_raw as *mut _), false);
                false
            }
            PopupMenuCommand::LaunchApp(target) => {
                launch_command(&target);
                false
            }
            PopupMenuCommand::LaunchJumpListItem(target) => {
                launch_jump_list_target(&target);
                false
            }
            PopupMenuCommand::LaunchTaskManager => {
                launch_command("taskmgr.exe");
                false
            }
            PopupMenuCommand::TogglePin(target) => {
                self.toggle_pin_app(config_path, &target, windows);
                false
            }
            PopupMenuCommand::CloseWindows(hwnds) => {
                close_windows_async(&hwnds);
                false
            }
            PopupMenuCommand::OpenSettings => {
                debug!("AuraBar Settings placeholder clicked (Stage 4)");
                false
            }
            PopupMenuCommand::ExitAuraBar => true,
        }
    }

    fn toggle_pin_app(&mut self, config_path: &Path, target: &str, windows: &[TrackedWindow]) {
        let target_norm = normalize_launch_id(target);
        if target_norm.is_empty() {
            return;
        }
        if let Some(pos) = self
            .config
            .taskbar
            .pinned_apps
            .iter()
            .position(|p| normalize_launch_id(p) == target_norm)
        {
            self.config.taskbar.pinned_apps.remove(pos);
            info!(target, "Unpinned application from taskbar");
        } else {
            self.config.taskbar.pinned_apps.push(target.to_string());
            info!(target, "Pinned application to taskbar");
        }

        if let Err(err) = self.config.save(config_path) {
            warn!(path = %config_path.display(), error = %err, "Failed to persist pinned_apps to config.toml");
        }
        self.sync_windows(windows);
    }

    pub fn assert_topmost(&self) {
        for tb in &self.monitors {
            tb.assert_topmost();
        }
    }
}

impl Drop for TaskbarManager {
    fn drop(&mut self) {
        self.kill_all_timers();
    }
}

fn push_jump_list_rows(rows: &mut Vec<MenuRow>, jl: jumplist::AppJumpList) {
    let mut added = false;
    for cat in jl.categories {
        if cat.items.is_empty() {
            continue;
        }
        added = true;
        rows.push(MenuRow::Header(cat.title));
        for entry in cat.items {
            let icon = entry
                .icon
                .map(MenuRowIcon::Bitmap)
                .unwrap_or(MenuRowIcon::Glyph(MenuGlyph::AppFallback));
            rows.push(MenuRow::Item {
                label: entry.title,
                icon,
                command: PopupMenuCommand::LaunchJumpListItem(entry.launch),
                checked: false,
                enabled: true,
            });
        }
    }
    if added {
        rows.push(MenuRow::Separator);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_light_dismissed_within_grace_returns_noop() {
        let closed_at = Instant::now();
        let grace = Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS);
        let search = ActiveShellOverlay::Search { hmonitor_raw: 1 };

        let on_press = resolve_overlay_on_press(
            ActiveShellOverlay::None,
            Some((search, closed_at)),
            closed_at + Duration::from_millis(120),
            grace,
        );
        assert_eq!(on_press, search);
        assert_eq!(
            decide_system_button_action(on_press, ActiveShellOverlay::None, SystemButtonKind::Search),
            SystemButtonAction::NoOp
        );
    }

    #[test]
    fn search_closed_past_grace_reopens_immediately() {
        let closed_at = Instant::now();
        let grace = Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS);
        let search = ActiveShellOverlay::Search { hmonitor_raw: 1 };

        let on_press = resolve_overlay_on_press(
            ActiveShellOverlay::None,
            Some((search, closed_at)),
            closed_at + Duration::from_millis(OVERLAY_LIGHT_DISMISS_GRACE_MS + 1),
            grace,
        );
        assert_eq!(on_press, ActiveShellOverlay::None);
        assert_eq!(
            decide_system_button_action(on_press, ActiveShellOverlay::None, SystemButtonKind::Search),
            SystemButtonAction::OpenImmediate(SystemButtonKind::Search)
        );
    }

    #[test]
    fn still_open_overlay_reclick_dismisses() {
        let start = ActiveShellOverlay::Start { hmonitor_raw: 1 };
        let search = ActiveShellOverlay::Search { hmonitor_raw: 1 };
        let task_view = ActiveShellOverlay::TaskView;

        assert_eq!(
            decide_system_button_action(search, search, SystemButtonKind::Search),
            SystemButtonAction::Dismiss(DismissMethod::Escape)
        );
        assert_eq!(
            decide_system_button_action(task_view, task_view, SystemButtonKind::TaskView),
            SystemButtonAction::Dismiss(DismissMethod::Escape)
        );
        assert_eq!(
            decide_system_button_action(start, start, SystemButtonKind::Start),
            SystemButtonAction::Dismiss(DismissMethod::WinKey)
        );
    }

    #[test]
    fn start_to_task_view_and_search_switches_with_deferred_open() {
        let start = ActiveShellOverlay::Start { hmonitor_raw: 1 };

        // Still open when WM_LBUTTONUP fires.
        assert_eq!(
            decide_system_button_action(start, start, SystemButtonKind::TaskView),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::TaskView,
            }
        );
        assert_eq!(
            decide_system_button_action(start, start, SystemButtonKind::Search),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::Search,
            }
        );

        // Already light-dismissed within grace window.
        assert_eq!(
            decide_system_button_action(start, ActiveShellOverlay::None, SystemButtonKind::TaskView),
            SystemButtonAction::Switch {
                dismiss_current: None,
                open_target: SystemButtonKind::TaskView,
            }
        );
        assert_eq!(
            decide_system_button_action(start, ActiveShellOverlay::None, SystemButtonKind::Search),
            SystemButtonAction::Switch {
                dismiss_current: None,
                open_target: SystemButtonKind::Search,
            }
        );
    }

    #[test]
    fn search_to_task_view_and_start_switches_with_deferred_open() {
        let search = ActiveShellOverlay::Search { hmonitor_raw: 2 };

        assert_eq!(
            decide_system_button_action(search, search, SystemButtonKind::TaskView),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::TaskView,
            }
        );
        assert_eq!(
            decide_system_button_action(search, search, SystemButtonKind::Start),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::Start,
            }
        );

        assert_eq!(
            decide_system_button_action(search, ActiveShellOverlay::None, SystemButtonKind::TaskView),
            SystemButtonAction::Switch {
                dismiss_current: None,
                open_target: SystemButtonKind::TaskView,
            }
        );
        assert_eq!(
            decide_system_button_action(search, ActiveShellOverlay::None, SystemButtonKind::Start),
            SystemButtonAction::Switch {
                dismiss_current: None,
                open_target: SystemButtonKind::Start,
            }
        );
    }

    #[test]
    fn task_view_to_start_and_search_dismisses_and_defers_open() {
        let tv = ActiveShellOverlay::TaskView;

        assert_eq!(
            decide_system_button_action(tv, tv, SystemButtonKind::Start),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::Start,
            }
        );
        assert_eq!(
            decide_system_button_action(tv, tv, SystemButtonKind::Search),
            SystemButtonAction::Switch {
                dismiss_current: Some(DismissMethod::Escape),
                open_target: SystemButtonKind::Search,
            }
        );
    }

    #[test]
    fn no_active_overlay_opens_target_immediately() {
        for target in [
            SystemButtonKind::Start,
            SystemButtonKind::Search,
            SystemButtonKind::TaskView,
        ] {
            assert_eq!(
                decide_system_button_action(
                    ActiveShellOverlay::None,
                    ActiveShellOverlay::None,
                    target
                ),
                SystemButtonAction::OpenImmediate(target)
            );
        }
    }

    #[test]
    fn pending_overlay_target_ttl_and_kind_matching() {
        let created = Instant::now();
        let ttl = Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS);
        let pending = PendingOverlayTarget {
            kind: ShellOverlayKind::Start,
            target_hmonitor_raw: 2,
            created_at: created,
            seen_open: false,
            repositioned_once: false,
        };

        assert!(pending.is_active_for(ShellOverlayKind::Start, created, ttl));
        assert!(pending.is_active_for(
            ShellOverlayKind::Start,
            created + Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS),
            ttl
        ));
        assert!(!pending.is_active_for(ShellOverlayKind::Search, created, ttl));
        assert!(!pending.is_active_for(
            ShellOverlayKind::Start,
            created + Duration::from_millis(PENDING_OVERLAY_TARGET_TTL_MS + 1),
            ttl
        ));
    }
}
