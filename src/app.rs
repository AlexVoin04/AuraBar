use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Once;
use std::time::Instant;

use tracing::{debug, error, info, warn};
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, IsWindow, KillTimer, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SetTimer, SetWindowLongPtrW, TranslateMessage, GWLP_USERDATA, MSG,
    PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_ENDSESSION, WM_HOTKEY, WM_INPUTLANGCHANGE, WM_POWERBROADCAST, WM_QUERYENDSESSION,
    WM_SETTINGCHANGE, WM_TIMECHANGE, WM_TIMER, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_OVERLAPPED,
};

use crate::config::watcher::ConfigWatcher;
use crate::config::AuraConfig;
use crate::monitor::flyout::{
    active_monitor_flyout_hmonitor, close_monitor_flyout, is_monitor_flyout_open,
    open_monitor_flyout, update_monitor_flyout, MonitorFlyoutGuard,
};
use crate::render::RenderContext;
use crate::settings_ui::controls::SettingsSection;
use crate::settings_ui::{
    close_settings_window, notify_settings_window_system_theme_changed,
    open_or_focus_settings_window, sync_external_config_to_settings_window,
    take_pending_settings_update, SettingsUi,
};
use crate::shyness::occlusion::ShellOverlayKind;
use crate::shyness::trigger::drain_trigger_events;
use crate::taskbar::segment::drain_segment_events;
use crate::taskbar::window_tracker::WindowTracker;
use crate::taskbar::{
    config_affects_target_work_area, show_fluent_popup_menu, show_overflow_grid_popup,
    MenuCommandOutcome, MonitorFlyoutRequest, OverflowGridAction, PendingPopup, TaskbarManager,
    TIMER_CLOCK, TIMER_KEYBOARD_LAYOUT_POLL, TIMER_LAYOUT_SWITCH_VERIFY, TIMER_OCCLUSION_DEBOUNCE,
    TIMER_OVERFLOW_DONOR_CLEANUP, TIMER_OVERFLOW_MENU_GUARD, TIMER_OVERFLOW_RMB_STAGE,
    TIMER_OVERFLOW_VERIFY, TIMER_OVERLAY_REPOSITION_VERIFY, TIMER_PINNED_MENU_WATCHDOG,
    TIMER_SYSTEM_OVERLAY_SWITCH, TIMER_TRAY_HOST_REBROADCAST, TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN,
    TIMER_TRAY_POST_MENU_PRUNE, TIMER_TRAY_TOOLTIP, TRAY_HOST_REBROADCAST_DELAY_MS,
    TRAY_HOST_SUPPLEMENTAL_SCAN_DELAY_MS,
};
use crate::tray::host::TrayClickKind;
use crate::win32::app_visibility::AppVisibilityMonitor;
use crate::win32::dwm::query_windows_system_is_dark;
use crate::win32::failsafe::{
    any_monitor_work_area_needs_release, broadcast_taskbar_created, clear_coordinator_hwnd,
    is_applying_work_area, is_self_taskbar_created_broadcast,
    is_temporary_tray_menu_work_area_active, is_work_area_release_active,
    register_emergency_hotkey, rehide_native_taskbar_if_active, restore_native_taskbar_emergency,
    set_coordinator_hwnd, should_allow_full_work_area_reapply,
    should_reapply_work_area_on_setting_change, unregister_emergency_hotkey,
    verify_and_reapply_work_areas, EMERGENCY_HOTKEY_ID,
};
use crate::win32::window_util::launch_command;
use crate::win32::{
    MONITOR_FLYOUT_ACTION_RESMON, MONITOR_FLYOUT_ACTION_SETTINGS, MONITOR_FLYOUT_ACTION_TASKMGR,
    WM_APP_CONFIG_RELOADED, WM_APP_DPI_CHANGED, WM_APP_EMERGENCY_EXIT,
    WM_APP_LAUNCHER_VISIBILITY, WM_APP_MONITOR_FLYOUT_ACTION, WM_APP_MONITOR_FLYOUT_CLOSED,
    WM_APP_MONITOR_UPDATED, WM_APP_OPEN_SETTINGS, WM_APP_PINNED_MENU_EVENT, WM_APP_SEGMENT_EVENT,
    WM_APP_SETTINGS_APPLIED, WM_APP_TRAY_EVENT, WM_APP_TRAY_HOST_INIT, WM_APP_TRIGGER_EVENT,
    WM_APP_WIN_EVENT, WM_APP_WORK_AREA_VERIFY,
};

const COORDINATOR_CLASS_NAME: PCWSTR = w!("AuraBarCoordinatorWindow");
const OCCLUSION_BURST_COALESCE_MS: u32 = 16;
const OCCLUSION_DEBOUNCE_MS: u32 = 40;
const POST_MINIMIZE_OCCLUSION_DELAY_MS: u32 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WinEventOcclusionSchedule {
    Immediate,
    CoalesceShort { delay_ms: u32 },
    DebounceLocation { delay_ms: u32 },
}

fn decide_win_event_occlusion_schedule(
    location_only: bool,
    critical_or_active_overlay: bool,
    elapsed_since_last_sync_ms: Option<u64>,
) -> WinEventOcclusionSchedule {
    if critical_or_active_overlay {
        return WinEventOcclusionSchedule::Immediate;
    }
    if location_only {
        return WinEventOcclusionSchedule::DebounceLocation {
            delay_ms: OCCLUSION_DEBOUNCE_MS,
        };
    }
    if let Some(elapsed_ms) = elapsed_since_last_sync_ms {
        if elapsed_ms < OCCLUSION_BURST_COALESCE_MS as u64 {
            let remaining = (OCCLUSION_BURST_COALESCE_MS as u64 - elapsed_ms).max(1) as u32;
            return WinEventOcclusionSchedule::CoalesceShort {
                delay_ms: remaining,
            };
        }
    }
    WinEventOcclusionSchedule::Immediate
}
const TIMER_WORK_AREA_REAPPLY: usize = 911;
const TIMER_WORK_AREA_VERIFY: usize = 913;
const TIMER_WORK_AREA_SETTINGS_DEBOUNCE: usize = 914;
const WORK_AREA_REAPPLY_DEBOUNCE_MS: u32 = 250;
const WORK_AREA_VERIFY_DELAY_MS: u32 = 250;
const WORK_AREA_SETTINGS_DEBOUNCE_MS: u32 = 180;
const TASKBAR_CREATED_WORK_AREA_DELAY_MS: u32 = 300;
const SELF_CONFIG_SAVE_SUPPRESS_MS: u64 = 450;

static REGISTER_COORDINATOR_CLASS: Once = Once::new();

fn ensure_coordinator_class_registered() {
    REGISTER_COORDINATOR_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(coordinator_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: COORDINATOR_CLASS_NAME,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            warn!("RegisterClassExW(AuraBarCoordinatorWindow) returned 0");
        }
    });
}

struct HwndGuard(Option<HWND>);

impl Drop for HwndGuard {
    fn drop(&mut self) {
        if let Some(hwnd) = self.0.take() {
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }
}

struct CoordinatorState {
    config_path: PathBuf,
    taskbar_created_msg: u32,
    taskbar_manager: TaskbarManager,
    window_tracker: WindowTracker,
    app_visibility: Option<AppVisibilityMonitor>,
    occlusion_debounce_armed: bool,
    occlusion_coalesce_short_armed: bool,
    pending_post_event_verify: bool,
    last_sync_occlusion_eval: Option<Instant>,
    last_self_config_save: Option<Instant>,
    work_area_reapply_armed: bool,
    work_area_verify_armed: bool,
    work_area_settings_debounce_armed: bool,
    work_area_verify_reason: &'static str,
    popup_menu_open: bool,
}

/// Hidden top-level coordinator window (NOT `HWND_MESSAGE` so it receives system broadcasts:
/// `WM_DISPLAYCHANGE`, `WM_POWERBROADCAST`, `WM_QUERYENDSESSION`, `WM_ENDSESSION`, `TaskbarCreated`).
pub struct AppCoordinator {
    hwnd: HWND,
    watcher: Option<ConfigWatcher>,
    settings_ui: SettingsUi,
    monitor_flyout: MonitorFlyoutGuard,
}

impl AppCoordinator {
    pub fn new(config_path: PathBuf, config: AuraConfig) -> Result<Self> {
        ensure_coordinator_class_registered();

        let hinstance = unsafe { GetModuleHandleW(None)? };
        // NOTE: Do NOT use HWND_MESSAGE; message-only windows miss top-level broadcasts.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                COORDINATOR_CLASS_NAME,
                w!("AuraBarCoordinator"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            )?
        };
        let mut hwnd_guard = HwndGuard(Some(hwnd));

        let render_ctx = Rc::new(RenderContext::new()?);
        let mut taskbar_manager = TaskbarManager::new(hwnd, render_ctx, config)?;
        let window_tracker = WindowTracker::new(hwnd);
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };

        let app_visibility = match AppVisibilityMonitor::subscribe(hwnd) {
            Ok(monitor) => Some(monitor),
            Err(err) => {
                warn!(
                    error = %err,
                    "Failed to subscribe to IAppVisibility; continuing with WinEvent fallback"
                );
                None
            }
        };
        taskbar_manager
            .set_initial_launcher_visible(app_visibility.as_ref().and_then(|m| m.is_launcher_visible()));
        taskbar_manager.set_last_foreground_hwnd(window_tracker.last_foreground_hwnd_raw());
        taskbar_manager.handle_input_lang_change(window_tracker.windows());
        taskbar_manager.sync_windows(window_tracker.windows());
        taskbar_manager.evaluate_occlusions();

        let should_init_tray_host = taskbar_manager.has_tray_host();
        let arm_startup_work_area_verify = is_work_area_release_active();
        let state = Box::new(RefCell::new(CoordinatorState {
            config_path: config_path.clone(),
            taskbar_created_msg,
            taskbar_manager,
            window_tracker,
            app_visibility,
            occlusion_debounce_armed: false,
            occlusion_coalesce_short_armed: false,
            pending_post_event_verify: false,
            last_sync_occlusion_eval: None,
            last_self_config_save: None,
            work_area_reapply_armed: false,
            work_area_verify_armed: arm_startup_work_area_verify,
            work_area_settings_debounce_armed: false,
            work_area_verify_reason: "startup_verify",
            popup_menu_open: false,
        }));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        }
        // Ownership transferred to the live window and cleaned up in Drop.
        hwnd_guard.0 = None;

        set_coordinator_hwnd(hwnd);
        if arm_startup_work_area_verify {
            unsafe {
                let _ = SetTimer(
                    Some(hwnd),
                    TIMER_WORK_AREA_VERIFY,
                    WORK_AREA_VERIFY_DELAY_MS,
                    None,
                );
            }
        }
        if let Err(err) = register_emergency_hotkey(hwnd) {
            warn!(error = %err, "Proceeding without global emergency hotkey");
        }

        let watcher = ConfigWatcher::start(&config_path, hwnd);
        if should_init_tray_host {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_TRAY_HOST_INIT, WPARAM(0), LPARAM(0));
            }
        }

        Ok(Self {
            hwnd,
            watcher,
            settings_ui: SettingsUi::new(),
            monitor_flyout: MonitorFlyoutGuard::new(),
        })
    }

    pub fn run_message_loop(&self) {
        let mut msg = MSG::default();
        // Strictly event-driven Win32 loop (~0% CPU when idle).
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for AppCoordinator {
    fn drop(&mut self) {
        // Close auxiliary flyout and settings windows first so their HWNDs and D2D resources unload cleanly before exit.
        self.monitor_flyout.close("AppCoordinator::drop");
        self.settings_ui.close();
        // Stop watcher thread first so it never posts to a destroyed HWND.
        self.watcher.take();

        unregister_emergency_hotkey(self.hwnd);
        clear_coordinator_hwnd();

        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_OCCLUSION_DEBOUNCE);
            let _ = KillTimer(Some(self.hwnd), TIMER_SYSTEM_OVERLAY_SWITCH);
            let _ = KillTimer(Some(self.hwnd), TIMER_OVERLAY_REPOSITION_VERIFY);
            let _ = KillTimer(Some(self.hwnd), TIMER_CLOCK);
            let _ = KillTimer(Some(self.hwnd), TIMER_KEYBOARD_LAYOUT_POLL);
            let _ = KillTimer(Some(self.hwnd), TIMER_LAYOUT_SWITCH_VERIFY);
            let _ = KillTimer(Some(self.hwnd), TIMER_TRAY_TOOLTIP);
            let _ = KillTimer(Some(self.hwnd), TIMER_OVERFLOW_VERIFY);
            let _ = KillTimer(Some(self.hwnd), TIMER_OVERFLOW_RMB_STAGE);
            let _ = KillTimer(Some(self.hwnd), TIMER_OVERFLOW_DONOR_CLEANUP);
            let _ = KillTimer(Some(self.hwnd), TIMER_OVERFLOW_MENU_GUARD);
            let _ = KillTimer(Some(self.hwnd), TIMER_PINNED_MENU_WATCHDOG);
            let _ = KillTimer(Some(self.hwnd), TIMER_TRAY_HOST_REBROADCAST);
            let _ = KillTimer(Some(self.hwnd), TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN);
            let _ = KillTimer(Some(self.hwnd), TIMER_TRAY_POST_MENU_PRUNE);
            let _ = KillTimer(Some(self.hwnd), TIMER_WORK_AREA_REAPPLY);
            let _ = KillTimer(Some(self.hwnd), TIMER_WORK_AREA_VERIFY);
            let _ = KillTimer(Some(self.hwnd), TIMER_WORK_AREA_SETTINGS_DEBOUNCE);
            if IsWindow(Some(self.hwnd)).as_bool() {
                let raw = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0)
                    as *mut RefCell<CoordinatorState>;
                if !raw.is_null() {
                    drop(Box::from_raw(raw));
                }
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

fn rebuild_for_display_or_power(hwnd: HWND, state: &mut CoordinatorState, rehide_native: bool) {
    if state.work_area_reapply_armed {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_WORK_AREA_REAPPLY);
        }
        state.work_area_reapply_armed = false;
    }
    if state.work_area_verify_armed {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_WORK_AREA_VERIFY);
        }
        state.work_area_verify_armed = false;
    }
    if state.work_area_settings_debounce_armed {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_WORK_AREA_SETTINGS_DEBOUNCE);
        }
        state.work_area_settings_debounce_armed = false;
    }
    if rehide_native {
        rehide_native_taskbar_if_active();
    }
    if state.occlusion_debounce_armed {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_OCCLUSION_DEBOUNCE);
        }
        state.occlusion_debounce_armed = false;
        state.occlusion_coalesce_short_armed = false;
        state.pending_post_event_verify = false;
    }
    state.window_tracker.rescan_all();
    if let Err(err) = state.taskbar_manager.rebuild_for_monitors() {
        error!(error = %err, "Failed to rebuild segments after display/power/DPI change");
        return;
    }
    let st = &mut *state;
    st.taskbar_manager
        .set_last_foreground_hwnd(st.window_tracker.last_foreground_hwnd_raw());
    st.taskbar_manager
        .refresh_tray_after_display_or_power(st.window_tracker.windows());
    st.taskbar_manager
        .sync_windows(st.window_tracker.windows());
    st.taskbar_manager.evaluate_occlusions();
    st.taskbar_manager.handle_display_or_power_reset();
    if rehide_native
        && is_work_area_release_active()
        && any_monitor_work_area_needs_release()
    {
        state.work_area_verify_reason = "display_or_power_verify";
        state.work_area_verify_armed = true;
        unsafe {
            let _ = SetTimer(
                Some(hwnd),
                TIMER_WORK_AREA_VERIFY,
                WORK_AREA_VERIFY_DELAY_MS,
                None,
            );
        }
    }
}

unsafe fn toggle_monitor_flyout_outside_borrow(
    cell: &RefCell<CoordinatorState>,
    hmon: isize,
) {
    if active_monitor_flyout_hmonitor() == Some(hmon) {
        close_monitor_flyout("toggle_close");
        return;
    }
    let open_params = cell
        .try_borrow_mut()
        .ok()
        .and_then(|mut state| state.taskbar_manager.prepare_open_monitor_flyout(hmon));
    if let Some(params) = open_params {
        if !open_monitor_flyout(params) {
            if let Ok(mut state) = cell.try_borrow_mut() {
                state.taskbar_manager.on_monitor_flyout_closed(hmon);
            }
        }
    }
}

unsafe fn process_pending_monitor_flyout_request(cell: &RefCell<CoordinatorState>) {
    let req = cell
        .try_borrow_mut()
        .ok()
        .and_then(|mut state| state.taskbar_manager.take_pending_flyout_request());
    match req {
        Some(MonitorFlyoutRequest::Close(reason)) => {
            close_monitor_flyout(reason);
        }
        Some(MonitorFlyoutRequest::Toggle(hmon)) => {
            toggle_monitor_flyout_outside_borrow(cell, hmon);
        }
        None => {}
    }
}

unsafe fn sync_open_monitor_flyout(cell: &RefCell<CoordinatorState>) {
    if !is_monitor_flyout_open() {
        return;
    }
    let payload = cell
        .try_borrow()
        .ok()
        .map(|state| state.taskbar_manager.monitor_snapshot_and_config());
    if let Some((snap, appearance, palette, monitor_cfg)) = payload {
        update_monitor_flyout(&snap, &appearance, &palette, &monitor_cfg);
    }
}

/// Returns `true` when `WM_SETTINGCHANGE`'s `lParam` points to `"ImmersiveColorSet"`.
unsafe fn is_immersive_color_set_setting_change(lparam: LPARAM) -> bool {
    if lparam.0 == 0 {
        return false;
    }
    let ptr = lparam.0 as *const u16;
    const MAX_LEN: usize = 128;
    let mut len = 0usize;
    while len < MAX_LEN {
        if *ptr.add(len) == 0 {
            break;
        }
        len += 1;
    }
    if len == 0 || len == MAX_LEN {
        return false;
    }
    let slice = std::slice::from_raw_parts(ptr, len);
    String::from_utf16_lossy(slice).eq_ignore_ascii_case("ImmersiveColorSet")
}

unsafe fn present_popup_outside_borrow(
    hwnd: HWND,
    cell: &RefCell<CoordinatorState>,
    popup: PendingPopup,
) -> bool {
    let hmon = popup.hmonitor_raw();
    let is_overflow = popup.is_overflow();
    let is_language_menu = popup.is_language_menu();
    // RefCell borrow is strictly dropped across the popup's modal loop.
    let chosen = match &popup {
        PendingPopup::Menu(m) | PendingPopup::LanguageMenu(m) => show_fluent_popup_menu(m),
        PendingPopup::OverflowGrid(g) => {
            show_overflow_grid_popup(g, |action| {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    match action {
                        OverflowGridAction::LeftClick {
                            index,
                            cursor_x,
                            cursor_y,
                            tile_rect,
                        } => {
                            let st = &mut *state;
                            st.taskbar_manager.dispatch_host_overflow_click(
                                index,
                                TrayClickKind::Left,
                                cursor_x,
                                cursor_y,
                                tile_rect,
                                st.window_tracker.windows(),
                            );
                        }
                        OverflowGridAction::DoubleLeftClick {
                            index,
                            cursor_x,
                            cursor_y,
                            tile_rect,
                        } => {
                            let st = &mut *state;
                            st.taskbar_manager.dispatch_host_overflow_click(
                                index,
                                TrayClickKind::DoubleLeft,
                                cursor_x,
                                cursor_y,
                                tile_rect,
                                st.window_tracker.windows(),
                            );
                        }
                        OverflowGridAction::MiddleClick {
                            index,
                            cursor_x,
                            cursor_y,
                            tile_rect,
                        } => {
                            let st = &mut *state;
                            st.taskbar_manager.dispatch_host_overflow_click(
                                index,
                                TrayClickKind::Middle,
                                cursor_x,
                                cursor_y,
                                tile_rect,
                                st.window_tracker.windows(),
                            );
                        }
                        OverflowGridAction::RightClick {
                            index,
                            cursor_x,
                            cursor_y,
                            tile_rect,
                        } => {
                            let st = &mut *state;
                            st.taskbar_manager.begin_overflow_right_click(
                                index,
                                cursor_x,
                                cursor_y,
                                Some(tile_rect),
                                st.window_tracker.windows(),
                            );
                        }
                        OverflowGridAction::AbortPendingRmb => {
                            state.taskbar_manager.finish_overflow_donor_cleanup();
                        }
                        OverflowGridAction::ContextMenuModeChanged { active } => {
                            state
                                .taskbar_manager
                                .set_overflow_context_menu_active(active);
                        }
                        OverflowGridAction::ExternalMenuStarted(signal) => {
                            state
                                .taskbar_manager
                                .on_overflow_external_menu_started(signal);
                        }
                    }
                }
            });
            None
        }
    };
    let mut should_exit = false;
    let mut open_settings_req: Option<(isize, Option<SettingsSection>)> = None;
    let mut launch_task_mgr = false;
    let mut launch_resmon = false;
    let mut toggle_flyout_hmon: Option<isize> = None;
    let mut disable_left_cfg: Option<(AuraConfig, PathBuf)> = None;
    if let Ok(mut state) = cell.try_borrow_mut() {
        state.popup_menu_open = false;
        if is_overflow {
            state.taskbar_manager.clear_host_overflow_tile_rects();
            state
                .taskbar_manager
                .set_overflow_context_menu_active(false);
            state.taskbar_manager.finish_overflow_donor_cleanup();
            state
                .taskbar_manager
                .set_fallback_overflow_active(hmon, false);
        }
        state.taskbar_manager.reset_after_popup_or_menu_close();
        state.taskbar_manager.set_monitor_lock(hmon, false);
        state.taskbar_manager.refresh_pointer_presence(hmon);
        if let Some(cmd) = chosen {
            let st = &mut *state;
            match st.taskbar_manager.execute_menu_command(
                cmd,
                &st.config_path,
                st.window_tracker.windows(),
            ) {
                MenuCommandOutcome::None => {}
                MenuCommandOutcome::LaunchTaskManager => {
                    launch_task_mgr = true;
                }
                MenuCommandOutcome::LaunchResourceMonitor => {
                    launch_resmon = true;
                }
                MenuCommandOutcome::ToggleMonitorFlyout => {
                    toggle_flyout_hmon = Some(hmon);
                }
                MenuCommandOutcome::DisableLeftSegment => {
                    let mut next_cfg = st.taskbar_manager.config().clone();
                    next_cfg.taskbar.enable_left_segment = false;
                    disable_left_cfg = Some((next_cfg, st.config_path.clone()));
                }
                MenuCommandOutcome::OpenSettings(section) => {
                    open_settings_req = Some((hmon, section));
                }
                MenuCommandOutcome::Exit => {
                    should_exit = true;
                }
            }
        } else if is_overflow {
            state.taskbar_manager.mark_fallback_overflow_closed(hmon);
        } else if is_language_menu {
            state.taskbar_manager.mark_language_menu_closed(hmon);
        }
    }
    // Execute external process launch, config save, flyout toggle, and Settings UI sync strictly
    // OUTSIDE any RefCell::borrow_mut().
    if launch_task_mgr {
        launch_command("taskmgr.exe");
    }
    if launch_resmon {
        launch_command("resmon.exe");
    }
    if let Some(fhmon) = toggle_flyout_hmon {
        toggle_monitor_flyout_outside_borrow(cell, fhmon);
    }
    if let Some((next_cfg, path)) = disable_left_cfg {
        let mut saved_now = false;
        match next_cfg.save(&path) {
            Ok(()) => {
                saved_now = true;
                info!(path = %path.display(), "Disabled left segment and saved config.toml");
            }
            Err(err) => {
                warn!(
                    path = %path.display(),
                    error = %err,
                    "Failed to save config.toml after disabling left segment"
                );
            }
        }
        sync_external_config_to_settings_window(&next_cfg);
        if let Ok(mut state) = cell.try_borrow_mut() {
            if saved_now {
                state.last_self_config_save = Some(Instant::now());
            }
            let st = &mut *state;
            st.taskbar_manager
                .apply_config(next_cfg, st.window_tracker.windows());
            st.taskbar_manager.evaluate_occlusions();
            st.last_sync_occlusion_eval = Some(Instant::now());
        }
        process_pending_monitor_flyout_request(cell);
    }
    // Defer opening the settings window to the next message-loop tick strictly AFTER
    // AuraBarPopupMenuWindow has finished tearing down and outside any RefCell borrow.
    if let Some((target_hmon, initial_section)) = open_settings_req {
        let _ = PostMessageW(
            Some(hwnd),
            WM_APP_OPEN_SETTINGS,
            WPARAM(target_hmon as usize),
            SettingsSection::to_lparam(initial_section),
        );
    }
    if should_exit {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    should_exit
}

unsafe extern "system" fn coordinator_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<CoordinatorState>;

    if let Some(cell) = ptr.as_ref() {
        if let Ok(mut state) = cell.try_borrow_mut() {
            if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
                if is_self_taskbar_created_broadcast() {
                    return LRESULT(0);
                }
                info!("Explorer restarted (TaskbarCreated) — re-hiding native taskbar, refreshing SPI_SETWORKAREA and IAppVisibility");
                rehide_native_taskbar_if_active();
                if is_work_area_release_active() {
                    let _ = SetTimer(
                        Some(hwnd),
                        TIMER_WORK_AREA_REAPPLY,
                        TASKBAR_CREATED_WORK_AREA_DELAY_MS,
                        None,
                    );
                    state.work_area_reapply_armed = true;
                }
                if state.taskbar_manager.on_explorer_restarted() {
                    let _ = SetTimer(
                        Some(hwnd),
                        TIMER_TRAY_HOST_REBROADCAST,
                        TRAY_HOST_REBROADCAST_DELAY_MS,
                        None,
                    );
                }
                state.app_visibility = None;
                state.app_visibility = match AppVisibilityMonitor::subscribe(hwnd) {
                    Ok(monitor) => Some(monitor),
                    Err(err) => {
                        warn!(
                            error = %err,
                            "Failed to re-subscribe to IAppVisibility after TaskbarCreated"
                        );
                        None
                    }
                };
                let initial_vis = state
                    .app_visibility
                    .as_ref()
                    .and_then(|m| m.is_launcher_visible());
                state
                    .taskbar_manager
                    .set_initial_launcher_visible(initial_vis);
                state.taskbar_manager.evaluate_occlusions();
                state.taskbar_manager.assert_topmost();
                return LRESULT(0);
            }
        }
    }

    match msg {
        WM_HOTKEY if wparam.0 as i32 == EMERGENCY_HOTKEY_ID => {
            warn!("Emergency hotkey Ctrl+Alt+Shift+Backspace pressed — restoring native taskbar and exiting");
            close_monitor_flyout("WM_HOTKEY emergency exit");
            close_settings_window("WM_HOTKEY emergency exit");
            restore_native_taskbar_emergency();
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_APP_EMERGENCY_EXIT => {
            warn!("Emergency exit requested — restoring native taskbar and exiting");
            close_monitor_flyout("WM_APP_EMERGENCY_EXIT");
            close_settings_window("WM_APP_EMERGENCY_EXIT");
            restore_native_taskbar_emergency();
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            info!("WM_QUERYENDSESSION received — restoring native taskbar");
            restore_native_taskbar_emergency();
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                info!("WM_ENDSESSION received — restoring native taskbar and exiting");
                close_monitor_flyout("WM_ENDSESSION");
                close_settings_window("WM_ENDSESSION");
                restore_native_taskbar_emergency();
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            info!("WM_DISPLAYCHANGE received — rebuilding per-monitor segments");
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    rebuild_for_display_or_power(hwnd, &mut state, true);
                }
                process_pending_monitor_flyout_request(cell);
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            if is_immersive_color_set_setting_change(lparam) {
                // Read registry strictly outside any RefCell::borrow_mut().
                let new_sys_dark = query_windows_system_is_dark();
                let mut theme_changed = false;
                if let Some(cell) = ptr.as_ref() {
                    if let Ok(mut state) = cell.try_borrow_mut() {
                        theme_changed = state
                            .taskbar_manager
                            .handle_system_theme_change(new_sys_dark);
                        if theme_changed {
                            info!(
                                system_is_dark = new_sys_dark,
                                "WM_SETTINGCHANGE(ImmersiveColorSet) — hot-reloaded System theme palette"
                            );
                        }
                    }
                }
                notify_settings_window_system_theme_changed(new_sys_dark);
                if theme_changed {
                    if let Some(cell) = ptr.as_ref() {
                        sync_open_monitor_flyout(cell);
                    }
                }
                return LRESULT(0);
            }
            if !is_temporary_tray_menu_work_area_active()
                && should_reapply_work_area_on_setting_change(
                    is_work_area_release_active(),
                    is_applying_work_area(),
                    wparam.0,
                    any_monitor_work_area_needs_release(),
                )
            {
                if let Some(cell) = ptr.as_ref() {
                    if let Ok(mut state) = cell.try_borrow_mut() {
                        if !state.work_area_reapply_armed {
                            debug!(
                                "WM_SETTINGCHANGE(SPI_SETWORKAREA) shrank work area; scheduling debounced re-apply"
                            );
                            let _ = SetTimer(
                                Some(hwnd),
                                TIMER_WORK_AREA_REAPPLY,
                                WORK_AREA_REAPPLY_DEBOUNCE_MS,
                                None,
                            );
                            state.work_area_reapply_armed = true;
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_APP_DPI_CHANGED => {
            info!("Monitor DPI change reported — refreshing segments and occlusion");
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    rebuild_for_display_or_power(hwnd, &mut state, false);
                }
                process_pending_monitor_flyout_request(cell);
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            let event = wparam.0 as u32;
            if event == PBT_APMRESUMEAUTOMATIC || event == PBT_APMRESUMESUSPEND {
                info!("System resumed from sleep — refreshing monitors and taskbars");
                if let Some(cell) = ptr.as_ref() {
                    if let Ok(mut state) = cell.try_borrow_mut() {
                        rebuild_for_display_or_power(hwnd, &mut state, true);
                    }
                    process_pending_monitor_flyout_request(cell);
                }
            }
            LRESULT(1)
        }
        WM_APP_CONFIG_RELOADED => {
            let mut external_cfg_for_ui: Option<AuraConfig> = None;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let suppress_self = state.last_self_config_save.is_some_and(|t| {
                        (t.elapsed().as_millis() as u64) < SELF_CONFIG_SAVE_SUPPRESS_MS
                    });
                    if suppress_self {
                        debug!("Suppressed self-triggered ConfigWatcher reload after settings save");
                    } else {
                        match AuraConfig::load_or_create(&state.config_path) {
                            Ok(new_cfg) => {
                                if new_cfg != *state.taskbar_manager.config() {
                                    info!(path = %state.config_path.display(), "Hot-reloaded AuraBar config");
                                    external_cfg_for_ui = Some(new_cfg.clone());
                                    if state.work_area_settings_debounce_armed {
                                        let _ = KillTimer(
                                            Some(hwnd),
                                            TIMER_WORK_AREA_SETTINGS_DEBOUNCE,
                                        );
                                        state.work_area_settings_debounce_armed = false;
                                    }
                                    let st = &mut *state;
                                    st.taskbar_manager
                                        .apply_config(new_cfg, st.window_tracker.windows());
                                    st.taskbar_manager.evaluate_occlusions();
                                    st.last_sync_occlusion_eval = Some(Instant::now());
                                }
                            }
                            Err(err) => {
                                warn!(
                                    path = %state.config_path.display(),
                                    error = %err,
                                    "Ignoring invalid config reload; keeping previous valid settings"
                                );
                            }
                        }
                    }
                }
            }
            if let Some(cfg) = external_cfg_for_ui {
                sync_external_config_to_settings_window(&cfg);
            }
            if let Some(cell) = ptr.as_ref() {
                process_pending_monitor_flyout_request(cell);
                sync_open_monitor_flyout(cell);
            }
            LRESULT(0)
        }
        WM_APP_OPEN_SETTINGS => {
            let target_hmon = wparam.0 as isize;
            let initial_section = SettingsSection::from_lparam(lparam);
            let open_args = ptr
                .as_ref()
                .and_then(|cell| cell.try_borrow().ok())
                .map(|state| {
                    (
                        state.taskbar_manager.render_ctx(),
                        state.taskbar_manager.config().clone(),
                        state.taskbar_manager.system_is_dark(),
                        state.config_path.clone(),
                        state
                            .taskbar_manager
                            .monitor_info_for_hmonitor(target_hmon),
                    )
                });
            if let Some((render_ctx, cfg, system_is_dark, config_path, target_mon)) = open_args {
                open_or_focus_settings_window(
                    hwnd,
                    render_ctx,
                    cfg,
                    system_is_dark,
                    config_path,
                    target_mon,
                    initial_section,
                );
            }
            LRESULT(0)
        }
        WM_APP_SETTINGS_APPLIED => {
            if let Some(update) = take_pending_settings_update() {
                if let Some(cell) = ptr.as_ref() {
                    let config_path = if update.should_save {
                        cell.try_borrow().ok().map(|s| s.config_path.clone())
                    } else {
                        None
                    };
                    // Save config.toml strictly OUTSIDE any RefCell::borrow_mut().
                    let mut saved_now = false;
                    if let Some(path) = config_path {
                        match update.config.save(&path) {
                            Ok(()) => {
                                saved_now = true;
                                debug!(path = %path.display(), "Saved config.toml from Settings UI");
                            }
                            Err(err) => {
                                warn!(
                                    path = %path.display(),
                                    error = %err,
                                    "Failed to save config.toml from Settings UI"
                                );
                            }
                        }
                    }
                    if let Ok(mut state) = cell.try_borrow_mut() {
                        if saved_now {
                            state.last_self_config_save = Some(Instant::now());
                        }
                        let st = &mut *state;
                        let work_area_changed = config_affects_target_work_area(
                            st.taskbar_manager.config(),
                            &update.config,
                        );
                        if update.is_slider_drag {
                            st.taskbar_manager.apply_config_deferred_work_area(
                                update.config,
                                st.window_tracker.windows(),
                            );
                            if work_area_changed {
                                let _ = SetTimer(
                                    Some(hwnd),
                                    TIMER_WORK_AREA_SETTINGS_DEBOUNCE,
                                    WORK_AREA_SETTINGS_DEBOUNCE_MS,
                                    None,
                                );
                                st.work_area_settings_debounce_armed = true;
                            }
                        } else {
                            let had_pending_debounce = st.work_area_settings_debounce_armed;
                            if had_pending_debounce {
                                let _ =
                                    KillTimer(Some(hwnd), TIMER_WORK_AREA_SETTINGS_DEBOUNCE);
                                st.work_area_settings_debounce_armed = false;
                            }
                            st.taskbar_manager
                                .apply_config(update.config, st.window_tracker.windows());
                            if had_pending_debounce && !work_area_changed {
                                st.taskbar_manager
                                    .sync_target_work_areas("settings_slider_commit");
                            }
                        }
                        st.taskbar_manager.evaluate_occlusions();
                        st.last_sync_occlusion_eval = Some(Instant::now());
                    }
                    process_pending_monitor_flyout_request(cell);
                    sync_open_monitor_flyout(cell);
                }
            }
            LRESULT(0)
        }
        WM_TIMECHANGE => {
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let st = &mut *state;
                    st.taskbar_manager
                        .handle_time_change(st.window_tracker.windows());
                }
            }
            LRESULT(0)
        }
        WM_INPUTLANGCHANGE => {
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let st = &mut *state;
                    st.taskbar_manager
                        .handle_input_lang_change(st.window_tracker.windows());
                }
            }
            LRESULT(0)
        }
        WM_APP_TRAY_HOST_INIT => {
            let msg = ptr
                .as_ref()
                .and_then(|cell| cell.try_borrow().ok())
                .and_then(|state| state.taskbar_manager.tray_host_taskbar_created_msg());
            if let Some(msg) = msg {
                broadcast_taskbar_created(msg);
                let _ = SetTimer(
                    Some(hwnd),
                    TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN,
                    TRAY_HOST_SUPPLEMENTAL_SCAN_DELAY_MS,
                    None,
                );
            }
            LRESULT(0)
        }
        WM_APP_TRAY_EVENT => {
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let st = &mut *state;
                    st.taskbar_manager
                        .handle_tray_event(wparam.0, st.window_tracker.windows());
                }
            }
            LRESULT(0)
        }
        WM_APP_MONITOR_UPDATED => {
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let st = &mut *state;
                    st.taskbar_manager
                        .handle_monitor_updated(st.window_tracker.windows());
                }
                sync_open_monitor_flyout(cell);
            }
            LRESULT(0)
        }
        WM_APP_MONITOR_FLYOUT_CLOSED => {
            let closed_hmon = wparam.0 as isize;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.taskbar_manager.on_monitor_flyout_closed(closed_hmon);
                }
            }
            LRESULT(0)
        }
        WM_APP_MONITOR_FLYOUT_ACTION => {
            let action = wparam.0;
            let hmon = lparam.0;
            match action {
                MONITOR_FLYOUT_ACTION_TASKMGR => launch_command("taskmgr.exe"),
                MONITOR_FLYOUT_ACTION_RESMON => launch_command("resmon.exe"),
                MONITOR_FLYOUT_ACTION_SETTINGS => {
                    let _ = PostMessageW(
                        Some(hwnd),
                        WM_APP_OPEN_SETTINGS,
                        WPARAM(hmon as usize),
                        SettingsSection::to_lparam(Some(SettingsSection::Monitor)),
                    );
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_PINNED_MENU_EVENT => {
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.taskbar_manager.handle_pinned_menu_events();
                }
            }
            LRESULT(0)
        }
        WM_APP_WORK_AREA_VERIFY => {
            if should_allow_full_work_area_reapply(
                is_work_area_release_active(),
                is_temporary_tray_menu_work_area_active(),
            ) {
                if let Some(cell) = ptr.as_ref() {
                    if let Ok(mut state) = cell.try_borrow_mut() {
                        state.work_area_verify_reason = "tray_wake_verify";
                        state.work_area_verify_armed = true;
                        let _ = SetTimer(
                            Some(hwnd),
                            TIMER_WORK_AREA_VERIFY,
                            WORK_AREA_VERIFY_DELAY_MS,
                            None,
                        );
                    }
                }
            }
            LRESULT(0)
        }
        WM_APP_LAUNCHER_VISIBILITY => {
            let visible = wparam.0 != 0;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state
                        .taskbar_manager
                        .handle_launcher_visibility_change(visible);
                    if !visible {
                        let _ = SetTimer(
                            Some(hwnd),
                            TIMER_OCCLUSION_DEBOUNCE,
                            POST_MINIMIZE_OCCLUSION_DELAY_MS,
                            None,
                        );
                        state.occlusion_debounce_armed = true;
                    }
                }
            }
            LRESULT(0)
        }
        WM_APP_WIN_EVENT => {
            let events = WindowTracker::drain_queued_events();
            let native_resuppressed = WindowTracker::take_native_taskbar_resuppressed();
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let mut delta = state.window_tracker.process_events(&events);
                    delta.native_taskbar_resuppressed = native_resuppressed;
                    if delta.native_taskbar_resuppressed {
                        state
                            .taskbar_manager
                            .reassert_topmost_after_native_taskbar_event();
                        if should_allow_full_work_area_reapply(
                            is_work_area_release_active(),
                            is_temporary_tray_menu_work_area_active(),
                        ) && !state.work_area_reapply_armed
                            && any_monitor_work_area_needs_release()
                        {
                            let _ = SetTimer(
                                Some(hwnd),
                                TIMER_WORK_AREA_REAPPLY,
                                WORK_AREA_REAPPLY_DEBOUNCE_MS,
                                None,
                            );
                            state.work_area_reapply_armed = true;
                        }
                    }
                    {
                        let st = &mut *state;
                        let tracked_window_destroyed =
                            delta.windows_changed && !delta.destroyed_hwnds.is_empty();
                        st.taskbar_manager.on_windows_destroyed(
                            &delta.destroyed_hwnds,
                            tracked_window_destroyed,
                            st.window_tracker.windows(),
                        );
                    }
                    if delta.windows_changed {
                        let st = &mut *state;
                        st.taskbar_manager
                            .sync_windows(st.window_tracker.windows());
                    }
                    if delta.foreground_changed {
                        let st = &mut *state;
                        st.taskbar_manager
                            .set_last_foreground_hwnd(st.window_tracker.last_foreground_hwnd_raw());
                        st.taskbar_manager
                            .handle_input_lang_change(st.window_tracker.windows());
                    }
                    if let Some(cached) = state
                        .app_visibility
                        .as_ref()
                        .and_then(AppVisibilityMonitor::cached_launcher_visible)
                    {
                        state
                            .taskbar_manager
                            .sync_launcher_visibility_from_query(Some(cached));
                    }
                    if delta.foreground_changed
                        && delta
                            .foreground_overlay
                            .as_ref()
                            .and_then(|o| o.overlay.kind())
                            != Some(ShellOverlayKind::Start)
                        && state.taskbar_manager.is_launcher_marked_visible()
                    {
                        let queried = state
                            .app_visibility
                            .as_ref()
                            .and_then(|m| m.is_launcher_visible());
                        state
                            .taskbar_manager
                            .sync_launcher_visibility_from_query(queried);
                    }
                    if state.taskbar_manager.is_overflow_donor_probe_active() {
                        state
                            .taskbar_manager
                            .maintain_overflow_donor_suppression_if_probing();
                        // Suppress immediate EnumWindows occlusion storms while AuraBar internally
                        // wakes/moves/hides 0x3027E during icon collection or RMB Phases 1-3.
                        if delta.needs_occlusion_check && !state.occlusion_debounce_armed {
                            let _ = SetTimer(
                                Some(hwnd),
                                TIMER_OCCLUSION_DEBOUNCE,
                                OCCLUSION_DEBOUNCE_MS,
                                None,
                            );
                            state.occlusion_debounce_armed = true;
                        }
                    } else if delta.needs_occlusion_check {
                        let critical_or_active_overlay = delta.critical_overlay_event
                            || state
                                .taskbar_manager
                                .active_overlay_affected_by_events(&events, delta.foreground_changed)
                            || state.taskbar_manager.has_fullscreen_transition_pending();
                        let needs_post_verify = delta.minimize_changed
                            || delta.foreground_changed
                            || delta.cloak_changed
                            || delta.show_or_hide_changed
                            || delta.foreground_overlay.is_some();
                        let elapsed_ms = state
                            .last_sync_occlusion_eval
                            .map(|t| t.elapsed().as_millis() as u64);
                        match decide_win_event_occlusion_schedule(
                            delta.location_only,
                            critical_or_active_overlay,
                            elapsed_ms,
                        ) {
                            WinEventOcclusionSchedule::Immediate => {
                                if state.occlusion_debounce_armed {
                                    let _ = KillTimer(Some(hwnd), TIMER_OCCLUSION_DEBOUNCE);
                                    state.occlusion_debounce_armed = false;
                                    state.occlusion_coalesce_short_armed = false;
                                }
                                state.taskbar_manager.evaluate_occlusions();
                                state.last_sync_occlusion_eval = Some(Instant::now());
                                if delta.foreground_changed {
                                    state.taskbar_manager.on_foreground_changed();
                                }
                                if needs_post_verify || state.pending_post_event_verify {
                                    state.pending_post_event_verify = false;
                                    let _ = SetTimer(
                                        Some(hwnd),
                                        TIMER_OCCLUSION_DEBOUNCE,
                                        POST_MINIMIZE_OCCLUSION_DELAY_MS,
                                        None,
                                    );
                                    state.occlusion_debounce_armed = true;
                                }
                            }
                            WinEventOcclusionSchedule::CoalesceShort { delay_ms } => {
                                if needs_post_verify {
                                    state.pending_post_event_verify = true;
                                }
                                if !state.occlusion_coalesce_short_armed {
                                    let _ = SetTimer(
                                        Some(hwnd),
                                        TIMER_OCCLUSION_DEBOUNCE,
                                        delay_ms,
                                        None,
                                    );
                                    state.occlusion_debounce_armed = true;
                                    state.occlusion_coalesce_short_armed = true;
                                }
                                if delta.foreground_changed {
                                    state.taskbar_manager.on_foreground_changed();
                                }
                            }
                            WinEventOcclusionSchedule::DebounceLocation { delay_ms } => {
                                if !state.occlusion_debounce_armed {
                                    let _ = SetTimer(
                                        Some(hwnd),
                                        TIMER_OCCLUSION_DEBOUNCE,
                                        delay_ms,
                                        None,
                                    );
                                    state.occlusion_debounce_armed = true;
                                }
                                if delta.foreground_changed {
                                    state.taskbar_manager.on_foreground_changed();
                                }
                            }
                        }
                    } else if delta.foreground_changed {
                        if state.taskbar_manager.has_fullscreen_transition_pending() {
                            state.taskbar_manager.evaluate_occlusions();
                            state.last_sync_occlusion_eval = Some(Instant::now());
                        }
                        state.taskbar_manager.on_foreground_changed();
                    }
                }
                process_pending_monitor_flyout_request(cell);
            }
            LRESULT(0)
        }
        WM_APP_TRIGGER_EVENT => {
            let events = drain_trigger_events();
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    for ev in events {
                        state.taskbar_manager.handle_trigger_event(ev);
                    }
                }
            }
            LRESULT(0)
        }
        WM_APP_SEGMENT_EVENT => {
            let events = drain_segment_events();
            if let Some(cell) = ptr.as_ref() {
                for ev in events {
                    let pending_popup: Option<PendingPopup> = {
                        match cell.try_borrow_mut() {
                            Ok(mut state) => {
                                let st = &mut *state;
                                let popup = st
                                    .taskbar_manager
                                    .handle_segment_event(ev, st.window_tracker.windows());
                                if st.popup_menu_open {
                                    None
                                } else if let Some(p) = popup {
                                    let hmon = p.hmonitor_raw();
                                    st.popup_menu_open = true;
                                    st.taskbar_manager.set_monitor_lock(hmon, true);
                                    if p.is_overflow() {
                                        st.taskbar_manager
                                            .set_fallback_overflow_active(hmon, true);
                                    }
                                    Some(p)
                                } else {
                                    None
                                }
                            }
                            Err(_) => None,
                        }
                    };

                    process_pending_monitor_flyout_request(cell);
                    if let Some(popup) = pending_popup {
                        if present_popup_outside_borrow(hwnd, cell, popup) {
                            break;
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let timer_id = wparam.0;
            if let Some(cell) = ptr.as_ref() {
                if timer_id == TIMER_TRAY_HOST_REBROADCAST {
                    let _ = KillTimer(Some(hwnd), TIMER_TRAY_HOST_REBROADCAST);
                    let msg = cell
                        .try_borrow()
                        .ok()
                        .and_then(|state| state.taskbar_manager.tray_host_taskbar_created_msg());
                    if let Some(msg) = msg {
                        broadcast_taskbar_created(msg);
                        let _ = SetTimer(
                            Some(hwnd),
                            TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN,
                            TRAY_HOST_SUPPLEMENTAL_SCAN_DELAY_MS,
                            None,
                        );
                    }
                    return LRESULT(0);
                }
                let pending_popup = {
                    if let Ok(mut state) = cell.try_borrow_mut() {
                        if timer_id == TIMER_OCCLUSION_DEBOUNCE {
                            let _ = KillTimer(Some(hwnd), TIMER_OCCLUSION_DEBOUNCE);
                            state.occlusion_debounce_armed = false;
                            state.occlusion_coalesce_short_armed = false;
                            if state.taskbar_manager.is_overflow_donor_probe_active() {
                                let _ = SetTimer(
                                    Some(hwnd),
                                    TIMER_OCCLUSION_DEBOUNCE,
                                    OCCLUSION_DEBOUNCE_MS,
                                    None,
                                );
                                state.occlusion_debounce_armed = true;
                            } else {
                                if let Some(cached) = state
                                    .app_visibility
                                    .as_ref()
                                    .and_then(AppVisibilityMonitor::cached_launcher_visible)
                                {
                                    state
                                        .taskbar_manager
                                        .sync_launcher_visibility_from_query(Some(cached));
                                }
                                state.taskbar_manager.evaluate_occlusions();
                                state.last_sync_occlusion_eval = Some(Instant::now());
                                if state.taskbar_manager.take_refresh_layout_on_debounce() {
                                    let st = &mut *state;
                                    st.taskbar_manager
                                        .handle_input_lang_change(st.window_tracker.windows());
                                }
                                if state.pending_post_event_verify {
                                    state.pending_post_event_verify = false;
                                    let _ = SetTimer(
                                        Some(hwnd),
                                        TIMER_OCCLUSION_DEBOUNCE,
                                        POST_MINIMIZE_OCCLUSION_DELAY_MS,
                                        None,
                                    );
                                    state.occlusion_debounce_armed = true;
                                }
                            }
                            None
                        } else if timer_id == TIMER_WORK_AREA_REAPPLY {
                            let _ = KillTimer(Some(hwnd), TIMER_WORK_AREA_REAPPLY);
                            state.work_area_reapply_armed = false;
                            let report = verify_and_reapply_work_areas("shell_change");
                            if report.updated > 0 {
                                debug!(
                                    updated = report.updated,
                                    refreshed_windows = report.refreshed_windows,
                                    shrunk_after = report.shrunk_after,
                                    "Re-applied full-monitor SPI_SETWORKAREA(fWinIni=0) after shell change"
                                );
                                state.taskbar_manager.refresh_monitor_work_areas();
                                state.taskbar_manager.evaluate_occlusions();
                            }
                            None
                        } else if timer_id == TIMER_WORK_AREA_SETTINGS_DEBOUNCE {
                            let _ = KillTimer(Some(hwnd), TIMER_WORK_AREA_SETTINGS_DEBOUNCE);
                            state.work_area_settings_debounce_armed = false;
                            state
                                .taskbar_manager
                                .sync_target_work_areas("settings_slider_debounce");
                            state.taskbar_manager.evaluate_occlusions();
                            None
                        } else if timer_id == TIMER_WORK_AREA_VERIFY {
                            let _ = KillTimer(Some(hwnd), TIMER_WORK_AREA_VERIFY);
                            state.work_area_verify_armed = false;
                            let reason = state.work_area_verify_reason;
                            let report = verify_and_reapply_work_areas(reason);
                            if report.updated > 0 {
                                debug!(
                                    reason,
                                    updated = report.updated,
                                    refreshed_windows = report.refreshed_windows,
                                    shrunk_after = report.shrunk_after,
                                    "Work area verification restored full-monitor rcWork"
                                );
                                state.taskbar_manager.refresh_monitor_work_areas();
                                state.taskbar_manager.evaluate_occlusions();
                            }
                            None
                        } else {
                            let st = &mut *state;
                            let (_, popup) =
                                st.taskbar_manager.handle_timer(timer_id, st.window_tracker.windows());
                            if state.popup_menu_open {
                                None
                            } else if let Some(p) = popup {
                                let hmon = p.hmonitor_raw();
                                state.popup_menu_open = true;
                                state.taskbar_manager.set_monitor_lock(hmon, true);
                                if p.is_overflow() {
                                    state
                                        .taskbar_manager
                                        .set_fallback_overflow_active(hmon, true);
                                }
                                Some(p)
                            } else {
                                None
                            }
                        }
                    } else {
                        None
                    }
                };
                if let Some(popup) = pending_popup {
                    let _ = present_popup_outside_borrow(hwnd, cell, popup);
                }
                process_pending_monitor_flyout_request(cell);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            close_monitor_flyout("coordinator WM_CLOSE");
            close_settings_window("coordinator WM_CLOSE");
            unregister_emergency_hotkey(hwnd);
            clear_coordinator_hwnd();
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_DESTROY => {
            close_monitor_flyout("coordinator WM_DESTROY");
            close_settings_window("coordinator WM_DESTROY");
            unregister_emergency_hotkey(hwnd);
            clear_coordinator_hwnd();
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_event_occlusion_burst_coalescing_rules() {
        // Leading edge always evaluates immediately.
        assert_eq!(
            decide_win_event_occlusion_schedule(false, false, None),
            WinEventOcclusionSchedule::Immediate
        );
        // Critical shell overlay / active overlay events always bypass coalescing.
        assert_eq!(
            decide_win_event_occlusion_schedule(false, true, Some(2)),
            WinEventOcclusionSchedule::Immediate
        );
        assert_eq!(
            decide_win_event_occlusion_schedule(true, true, Some(0)),
            WinEventOcclusionSchedule::Immediate
        );
        // Non-critical burst events inside 16ms coalesce for the remaining window.
        assert_eq!(
            decide_win_event_occlusion_schedule(false, false, Some(4)),
            WinEventOcclusionSchedule::CoalesceShort { delay_ms: 12 }
        );
        assert_eq!(
            decide_win_event_occlusion_schedule(false, false, Some(16)),
            WinEventOcclusionSchedule::Immediate
        );
        // Location-only changes keep the 40ms debounce.
        assert_eq!(
            decide_win_event_occlusion_schedule(true, false, Some(500)),
            WinEventOcclusionSchedule::DebounceLocation {
                delay_ms: OCCLUSION_DEBOUNCE_MS
            }
        );
    }
}
