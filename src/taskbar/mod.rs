pub mod items;
pub mod layout;
pub mod segment;
pub mod window_tracker;

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;

use tracing::{debug, info, warn};
use windows::core::{Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_S, VK_TAB};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, KillTimer, PostMessageW,
    SetForegroundWindow, SetTimer, TrackPopupMenuEx, HMENU, MF_CHECKED, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WM_CLOSE, WM_NULL,
};

use crate::config::AuraConfig;
use crate::render::icons::IconCache;
use crate::render::RenderContext;
use crate::settings_ui::is_settings_available;
use crate::shyness::occlusion::{evaluate_monitors_occlusion, MonitorOcclusionTarget};
use crate::shyness::trigger::{EdgeTriggerWindow, TriggerUiEvent};
use crate::shyness::{
    animation_frame_interval_ms, ShynessAction, ShynessEvent, ShynessState, ShynessStateMachine,
};
use crate::start_menu::handle_start_button_click;
use crate::taskbar::items::{build_center_items, CenterItemKind, CenterItemLayout};
use crate::taskbar::layout::{compute_monitor_layout, MonitorLayout, SegmentKind};
use crate::taskbar::segment::{SegmentUiEvent, SegmentWindow};
use crate::taskbar::window_tracker::TrackedWindow;
use crate::tray::{placeholder_label as tray_placeholder_label, RIGHT_SEGMENT_DEFAULT_WIDTH_DIP};
use crate::win32::monitor::{enumerate_monitors, MonitorInfo, RectPx};
use crate::win32::to_wide_null;
use crate::win32::window_util::{
    launch_command, normalize_launch_id, send_win_combo, toggle_or_activate_window,
};

pub const STAGE1_LEFT_WIDTH_DIP: f32 = 140.0;
pub const STAGE1_PRIMARY_CENTER_WIDTH_DIP: f32 = 320.0;
pub const STAGE1_SECONDARY_CENTER_WIDTH_DIP: f32 = 220.0;
pub const STAGE1_RIGHT_WIDTH_DIP: f32 = RIGHT_SEGMENT_DEFAULT_WIDTH_DIP;

/// Debounce timer ID for coalescing `EVENT_OBJECT_LOCATIONCHANGE` occlusion scans.
pub const TIMER_OCCLUSION_DEBOUNCE: usize = 900;

const TIMER_DELAY_BASE: usize = 1000;
const TIMER_ANIM_BASE: usize = 2000;

pub fn stage1_desired_widths(is_primary: bool) -> (f32, f32, f32) {
    let center = if is_primary {
        STAGE1_PRIMARY_CENTER_WIDTH_DIP
    } else {
        STAGE1_SECONDARY_CENTER_WIDTH_DIP
    };
    (STAGE1_LEFT_WIDTH_DIP, center, STAGE1_RIGHT_WIDTH_DIP)
}

#[derive(Debug, Clone)]
pub enum PopupMenuCommand {
    ActivateWindow(isize),
    LaunchApp(String),
    TogglePin(String),
    CloseWindows(Vec<isize>),
    ExitAuraBar,
}

#[derive(Debug, Clone)]
enum PopupMenuEntry {
    Item {
        label: String,
        command: PopupMenuCommand,
        checked: bool,
        enabled: bool,
    },
    Separator,
}

#[derive(Debug, Clone)]
pub struct PendingPopupMenu {
    pub hmonitor_raw: isize,
    pub screen_x: i32,
    pub screen_y: i32,
    entries: Vec<PopupMenuEntry>,
}

struct OwnedMenu(HMENU);

impl Drop for OwnedMenu {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }
}

/// Displays a native Win32 popup menu. Must be called OUTSIDE any `RefCell` borrow because
/// `TrackPopupMenuEx` runs a nested modal message loop.
pub fn show_native_popup_menu(
    owner_hwnd: HWND,
    menu: &PendingPopupMenu,
) -> Option<PopupMenuCommand> {
    let hmenu = unsafe { CreatePopupMenu().ok()? };
    let owned = OwnedMenu(hmenu);

    let mut commands: Vec<PopupMenuCommand> = Vec::new();
    for entry in &menu.entries {
        match entry {
            PopupMenuEntry::Separator => {
                unsafe {
                    let _ = AppendMenuW(owned.0, MF_SEPARATOR, 0, PCWSTR::null());
                }
            }
            PopupMenuEntry::Item {
                label,
                command,
                checked,
                enabled,
            } => {
                commands.push(command.clone());
                let cmd_id = commands.len();
                let mut flags = MF_STRING;
                if *checked {
                    flags |= MF_CHECKED;
                }
                if !*enabled {
                    flags |= MF_GRAYED;
                }
                let wide = to_wide_null(label);
                unsafe {
                    let _ = AppendMenuW(owned.0, flags, cmd_id, PCWSTR(wide.as_ptr()));
                }
            }
        }
    }

    let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN;
    let selected = unsafe {
        let _ = SetForegroundWindow(owner_hwnd);
        let res = TrackPopupMenuEx(
            owned.0,
            flags.0,
            menu.screen_x,
            menu.screen_y,
            owner_hwnd,
            None,
        );
        let _ = PostMessageW(Some(owner_hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        res.0
    };

    if selected > 0 {
        commands.get((selected - 1) as usize).cloned()
    } else {
        None
    }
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

fn truncate_menu_label(text: &str, max_chars: usize) -> String {
    let mut iter = text.chars();
    let collected: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{collected}…")
    } else {
        collected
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
    hovered_segments_mask: u8,
    slide_progress_permille: u16,
    anim_last_tick: Option<Instant>,
    center_items: Vec<CenterItemLayout>,
    delay_timer_id: usize,
    anim_timer_id: usize,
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
            hovered_segments_mask: 0,
            slide_progress_permille: 0,
            anim_last_tick: None,
            center_items: Vec::new(),
            delay_timer_id: TIMER_DELAY_BASE + idx,
            anim_timer_id: TIMER_ANIM_BASE + idx,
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
            }
        }
        self.anim_last_tick = None;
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

        let was_inside = self.hovered_segments_mask != 0;
        let is_inside = new_mask != 0;
        self.hovered_segments_mask = new_mask;

        if was_inside != is_inside {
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
            config,
        };
        mgr.rebuild_for_monitors()?;
        Ok(mgr)
    }

    pub fn kill_all_timers(&mut self) {
        for tb in &mut self.monitors {
            tb.kill_timers(self.coordinator_hwnd);
        }
    }

    pub fn rebuild_for_monitors(&mut self) -> Result<()> {
        self.kill_all_timers();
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
                taskbar_zone: tb.base_layout.taskbar_zone,
            })
            .collect();

        let results = evaluate_monitors_occlusion(&targets);
        for (tb, occluder) in self.monitors.iter_mut().zip(results) {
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
            let acts = tb
                .shyness
                .handle_event(ShynessEvent::OcclusionChanged(occluded));
            tb.execute_shyness_actions(self.coordinator_hwnd, acts);
        }
    }

    /// Re-asserts Z-order after a foreground window switch: keeps hidden monitors' 2px
    /// trigger windows on top and visible unoccluded bars above newly focused windows.
    pub fn on_foreground_changed(&self) {
        for tb in &self.monitors {
            match tb.shyness.state() {
                ShynessState::Hidden | ShynessState::Peeking => {
                    tb.trigger.assert_topmost_if_active();
                }
                ShynessState::Visible if !tb.shyness.is_occluded() => {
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
            let acts = tb.shyness.handle_event(ShynessEvent::LockChanged(locked));
            tb.execute_shyness_actions(coord, acts);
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
    /// click should display a modal Win32 menu outside any `RefCell` borrow.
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
                    if was_empty {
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
                    if tb.hovered_segments_mask == 0 {
                        let acts = tb.shyness.handle_event(ShynessEvent::SegmentPointerLeave);
                        tb.execute_shyness_actions(coord, acts);
                    }
                }
                None
            }
            SegmentUiEvent::LeftClick {
                hmonitor_raw,
                item_index,
                screen_x,
                screen_y,
            } => {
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
                    CenterItemKind::System(sys) => {
                        match sys {
                            items::SystemButtonKind::Start => {
                                handle_start_button_click(&self.config.start_menu);
                            }
                            items::SystemButtonKind::Search => {
                                send_win_combo(VK_S);
                            }
                            items::SystemButtonKind::TaskView => {
                                send_win_combo(VK_TAB);
                            }
                        }
                        None
                    }
                    CenterItemKind::PinnedApp { exe_path, .. } => {
                        launch_command(exe_path);
                        None
                    }
                    CenterItemKind::Window { hwnd_raw, .. } => {
                        toggle_or_activate_window(HWND(*hwnd_raw as *mut _), true);
                        None
                    }
                    CenterItemKind::AppGroup { windows, .. } => {
                        let entries = windows
                            .iter()
                            .map(|w| PopupMenuEntry::Item {
                                label: truncate_menu_label(&w.title, 64),
                                command: PopupMenuCommand::ActivateWindow(w.hwnd_raw),
                                checked: w.is_active,
                                enabled: true,
                            })
                            .collect();
                        Some(PendingPopupMenu {
                            hmonitor_raw,
                            screen_x,
                            screen_y,
                            entries,
                        })
                    }
                }
            }
            SegmentUiEvent::MiddleClick {
                hmonitor_raw,
                item_index,
            } => {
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
                debug!(
                    hmonitor = hmonitor_raw,
                    ?kind,
                    ?item_index,
                    screen_x,
                    screen_y,
                    "Handling RightClick"
                );
                let item = if kind == SegmentKind::Center {
                    let tb = self
                        .monitors
                        .iter()
                        .find(|m| m.monitor.hmonitor_raw == hmonitor_raw)?;
                    item_index.and_then(|idx| tb.center_items.get(idx))
                } else {
                    None
                };

                let mut entries = Vec::new();
                match item.map(|i| &i.kind) {
                    Some(CenterItemKind::PinnedApp { exe_path, .. }) => {
                        entries.push(PopupMenuEntry::Item {
                            label: "Запустить".to_string(),
                            command: PopupMenuCommand::LaunchApp(exe_path.clone()),
                            checked: false,
                            enabled: true,
                        });
                        entries.push(PopupMenuEntry::Item {
                            label: "Открепить от панели задач".to_string(),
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
                        if let Some(target) = cmd.as_deref().or(exe_path.as_deref()) {
                            entries.push(PopupMenuEntry::Item {
                                label: if *is_pinned {
                                    "Открепить от панели задач"
                                } else {
                                    "Закрепить на панели задач"
                                }
                                .to_string(),
                                command: PopupMenuCommand::TogglePin(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                            entries.push(PopupMenuEntry::Item {
                                label: "Новое окно".to_string(),
                                command: PopupMenuCommand::LaunchApp(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                        }
                        entries.push(PopupMenuEntry::Item {
                            label: "Закрыть окно".to_string(),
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
                        if let Some(target) = cmd.as_deref().or(exe_path.as_deref()) {
                            entries.push(PopupMenuEntry::Item {
                                label: if *is_pinned {
                                    "Открепить от панели задач"
                                } else {
                                    "Закрепить на панели задач"
                                }
                                .to_string(),
                                command: PopupMenuCommand::TogglePin(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                            entries.push(PopupMenuEntry::Item {
                                label: "Новое окно".to_string(),
                                command: PopupMenuCommand::LaunchApp(target.to_string()),
                                checked: false,
                                enabled: true,
                            });
                        }
                        entries.push(PopupMenuEntry::Item {
                            label: "Закрыть все окна".to_string(),
                            command: PopupMenuCommand::CloseWindows(
                                windows.iter().map(|w| w.hwnd_raw).collect(),
                            ),
                            checked: false,
                            enabled: true,
                        });
                    }
                    Some(CenterItemKind::System(_)) | None => {
                        entries.push(PopupMenuEntry::Item {
                            label: "Настройки AuraBar (Этап 4)".to_string(),
                            command: PopupMenuCommand::ExitAuraBar,
                            checked: false,
                            enabled: is_settings_available(),
                        });
                    }
                }

                entries.push(PopupMenuEntry::Separator);
                entries.push(PopupMenuEntry::Item {
                    label: "Выход из AuraBar".to_string(),
                    command: PopupMenuCommand::ExitAuraBar,
                    checked: false,
                    enabled: true,
                });

                Some(PendingPopupMenu {
                    hmonitor_raw,
                    screen_x,
                    screen_y,
                    entries,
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
            PopupMenuCommand::TogglePin(target) => {
                self.toggle_pin_app(config_path, &target, windows);
                false
            }
            PopupMenuCommand::CloseWindows(hwnds) => {
                close_windows_async(&hwnds);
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
