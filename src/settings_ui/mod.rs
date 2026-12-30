//! Native Windows 11 Fluent settings window (`AuraBarSettingsWindow`) rendered with Direct2D +
//! DirectWrite + dark title bar (`DWMWA_USE_IMMERSIVE_DARK_MODE`).
//!
//! Guarantees:
//! - Single-instance window: re-invoking focuses/restores the existing window instead of creating a
//!   duplicate.
//! - Not `WS_EX_TOPMOST`: allows seeing live changes on AuraBar immediately while tweaking controls.
//! - 0% CPU when idle: timers are strictly one-shot (250 ms slider save debounce and 4 s two-step
//!   reset confirmation timeout).
//! - Full resource unloading on close: `WM_NCDESTROY` releases `ID2D1HwndRenderTarget`, all
//!   DirectWrite text formats, and all window state from memory.

pub mod controls;
pub mod layout;

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Once;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{
    D2DERR_RECREATE_TARGET, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1HwndRenderTarget, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_ELLIPSE, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, HBRUSH, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VK_ESCAPE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetSystemMetrics,
    GetWindowLongPtrW, IsIconic, IsWindow, IsWindowVisible, KillTimer, LoadCursorW, LoadImageW,
    PostMessageW, RegisterClassExW, SendMessageW, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HICON, ICON_BIG, ICON_SMALL, IDC_ARROW,
    IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, SM_CXICON, SM_CXSMICON, SM_CYICON,
    SM_CYSMICON, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SW_RESTORE, SW_SHOWNORMAL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CAPTURECHANGED, WM_CLOSE,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT, WM_SETICON, WM_SIZE, WM_TIMER,
    WNDCLASSEXW, WS_CAPTION, WS_EX_APPWINDOW, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU,
};

use crate::config::{
    log_file_path, AuraConfig, ColorRgba, MonitorTempSource, ResolvedThemePalette, ThemeMode,
};
use crate::monitor::{probe_monitor_diagnostics, MonitorDiagnosticsSnapshot};
use crate::render::RenderContext;
use crate::settings_ui::controls::{
    apply_color_preset, apply_order_move, apply_palette_target_select, apply_segment_select,
    apply_slider_value, apply_stepper_delta, apply_toggle, build_section_items,
    editing_palette_for_theme_mode, ContentItem, ControlKind, EditingPalette, ResetClickOutcome,
    ResetConfirmState, SettingId, SettingsSection, SystemDiagnosticsSnapshot,
    RESET_CONFIRM_TIMEOUT_MS,
};
use crate::settings_ui::layout::{
    apply_wheel_scroll, clamp_scroll_offset, compute_centered_window_rect, compute_settings_layout,
    slider_value_from_x, snap_and_clamp_slider, ControlLayout, HitTarget, RectDip, SettingsLayout,
    SETTINGS_CLIENT_HEIGHT_DIP, SETTINGS_CLIENT_WIDTH_DIP,
};
use crate::win32::autostart::{
    disable_autostart, enable_autostart_preferred, get_autostart_status,
};
use crate::win32::dpi::{dip_to_px, dpi_to_scale, px_to_dip, DEFAULT_DPI};
use crate::win32::monitor::{MonitorInfo, RectPx};
use crate::win32::window_util::force_foreground_window;
use crate::win32::{is_uiaccess_enabled, to_wide_null, WM_APP_SETTINGS_APPLIED};

const SETTINGS_CLASS_NAME: PCWSTR = w!("AuraBarSettingsWindow");
const APP_ICON_RESOURCE_ID: PCWSTR = PCWSTR(1 as *const u16);
const SETTINGS_WINDOW_STYLE: WINDOW_STYLE = WINDOW_STYLE(
    WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0,
);
const SETTINGS_WINDOW_EX_STYLE: WINDOW_EX_STYLE = WS_EX_APPWINDOW;
const TIMER_SAVE_DEBOUNCE: usize = 1;
const TIMER_RESET_CONFIRM: usize = 2;
const SAVE_DEBOUNCE_MS: u32 = 250;
const SLIDER_LIVE_THROTTLE_MS: u64 = 24;

static REGISTER_SETTINGS_CLASS: Once = Once::new();

/// Pending live/persisted configuration update queued for `AppCoordinator` outside any borrow.
#[derive(Debug, Clone)]
pub struct PendingSettingsUpdate {
    pub config: AuraConfig,
    pub should_save: bool,
    /// `true` while the user is actively dragging a slider thumb; `AppCoordinator` updates
    /// AuraBar's visuals smoothly while debouncing `SPI_SETWORKAREA` and `IsZoomed` window resize.
    pub is_slider_drag: bool,
}

thread_local! {
    static ACTIVE_SETTINGS_HWND: Cell<isize> = const { Cell::new(0) };
    static PENDING_SETTINGS_UPDATE: RefCell<Option<PendingSettingsUpdate>> = const { RefCell::new(None) };
}

/// Returns `true` now that the native Fluent settings window is implemented.
pub fn is_settings_available() -> bool {
    true
}

/// Returns `true` if the single-instance settings window is currently open.
pub fn is_settings_window_open() -> bool {
    let raw = ACTIVE_SETTINGS_HWND.with(Cell::get);
    if raw == 0 {
        return false;
    }
    let hwnd = HWND(raw as *mut _);
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

/// Drains the latest queued config update emitted by the settings window.
pub fn take_pending_settings_update() -> Option<PendingSettingsUpdate> {
    PENDING_SETTINGS_UPDATE.with(|slot| slot.borrow_mut().take())
}

fn enqueue_settings_update(
    coordinator_hwnd: HWND,
    config: AuraConfig,
    should_save: bool,
    is_slider_drag: bool,
) {
    PENDING_SETTINGS_UPDATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let merged_save = guard.as_ref().is_some_and(|prev| prev.should_save) || should_save;
        *guard = Some(PendingSettingsUpdate {
            config,
            should_save: merged_save,
            is_slider_drag: is_slider_drag && !merged_save,
        });
    });
    if !coordinator_hwnd.is_invalid() {
        unsafe {
            let _ = PostMessageW(
                Some(coordinator_hwnd),
                WM_APP_SETTINGS_APPLIED,
                WPARAM(usize::from(should_save)),
                LPARAM(0),
            );
        }
    }
}

/// RAII shutdown guard owned strictly by `AppCoordinator` to close the settings window cleanly on
/// application exit.
///
/// NOTE: Do NOT construct temporary `SettingsUi` values to open or sync the window — use the free
/// functions [`open_or_focus_settings_window`], [`sync_external_config_to_settings_window`], and
/// [`close_settings_window`] instead, because dropping a `SettingsUi` destroys the active window.
#[must_use = "dropping SettingsUi immediately closes AuraBarSettingsWindow"]
#[derive(Default)]
pub struct SettingsUi;

impl SettingsUi {
    pub fn new() -> Self {
        Self
    }

    /// Closes and destroys the settings window if currently open.
    pub fn close(&self) {
        close_settings_window("SettingsUi::close");
    }
}

impl Drop for SettingsUi {
    fn drop(&mut self) {
        close_settings_window("SettingsUi::drop");
    }
}

/// Opens the single-instance settings window centered on `target_monitor` (or brings the
/// existing window to the foreground if already open, optionally switching to `initial_section`).
///
/// Must be called OUTSIDE any `RefCell::borrow_mut()` on `CoordinatorState`.
pub fn open_or_focus_settings_window(
    coordinator_hwnd: HWND,
    render_ctx: Rc<RenderContext>,
    config: AuraConfig,
    system_is_dark: bool,
    config_path: PathBuf,
    target_monitor: Option<MonitorInfo>,
    initial_section: Option<SettingsSection>,
) {
    open_or_focus_settings_window_impl(
        coordinator_hwnd,
        render_ctx,
        config,
        system_is_dark,
        config_path,
        target_monitor,
        initial_section,
        true,
    );
}

#[allow(clippy::too_many_arguments)]
fn open_or_focus_settings_window_impl(
    coordinator_hwnd: HWND,
    render_ctx: Rc<RenderContext>,
    config: AuraConfig,
    system_is_dark: bool,
    config_path: PathBuf,
    target_monitor: Option<MonitorInfo>,
    initial_section: Option<SettingsSection>,
    show_on_screen: bool,
) {
    let existing_raw = ACTIVE_SETTINGS_HWND.with(Cell::get);
    if existing_raw != 0 {
        let hwnd = HWND(existing_raw as *mut _);
        if unsafe { IsWindow(Some(hwnd)).as_bool() } {
            if let Some(sec) = initial_section {
                // Probe hardware sensors strictly OUTSIDE any RefCell::borrow_mut().
                let fresh_diag = if sec == SettingsSection::Monitor {
                    Some(probe_monitor_diagnostics(config.monitor.temp_source))
                } else {
                    None
                };
                let fresh_autostart = if sec == SettingsSection::System {
                    Some(get_autostart_status())
                } else {
                    None
                };
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
                    as *const RefCell<SettingsWindowState>;
                if let Some(cell) = unsafe { ptr.as_ref() } {
                    if let Ok(mut st) = cell.try_borrow_mut() {
                        st.active_section = sec;
                        st.scroll_offset_dip = 0.0;
                        st.reset_confirm.disarm();
                        unsafe {
                            let _ = KillTimer(Some(hwnd), TIMER_RESET_CONFIRM);
                        }
                        if let Some(diag) = fresh_diag {
                            st.monitor_diag = diag;
                        }
                        if let Some(auto) = fresh_autostart {
                            st.sys_snapshot.autostart = auto;
                        }
                        st.rebuild_content();
                        unsafe {
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
            }
            if show_on_screen {
                unsafe {
                    if IsIconic(hwnd).as_bool() {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    } else {
                        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
                    }
                }
                force_foreground_window(hwnd);
            }
            info!(
                hwnd = format_args!("0x{:X}", hwnd.0 as usize),
                section = ?initial_section,
                "Focused existing native AuraBar Settings window"
            );
            return;
        }
        ACTIVE_SETTINGS_HWND.with(|c| c.set(0));
    }

    ensure_settings_class_registered();

    let active_section = initial_section.unwrap_or(SettingsSection::Taskbar);
    // Probe hardware sensors strictly OUTSIDE any RefCell::borrow_mut().
    let initial_monitor_diag = if active_section == SettingsSection::Monitor {
        probe_monitor_diagnostics(config.monitor.temp_source)
    } else {
        MonitorDiagnosticsSnapshot::default()
    };

    let (dpi, monitor_area) = match target_monitor {
        Some(mon) => {
            let area = if mon.work_area.width() > 0 && mon.work_area.height() > 0 {
                mon.work_area
            } else {
                mon.bounds
            };
            (mon.dpi_x.max(DEFAULT_DPI), area)
        }
        None => (DEFAULT_DPI, RectPx::new(0, 0, 1920, 1080)),
    };

    let scale = dpi_to_scale(dpi);
    let client_w_px = dip_to_px(SETTINGS_CLIENT_WIDTH_DIP, scale).max(480);
    let client_h_px = dip_to_px(SETTINGS_CLIENT_HEIGHT_DIP, scale).max(360);

    let style = SETTINGS_WINDOW_STYLE;
    let ex_style = SETTINGS_WINDOW_EX_STYLE;

    let mut outer = RECT {
        left: 0,
        top: 0,
        right: client_w_px,
        bottom: client_h_px,
    };
    let _ = unsafe { AdjustWindowRectExForDpi(&mut outer, style, false, ex_style, dpi) };
    let outer_w = (outer.right - outer.left).max(client_w_px);
    let outer_h = (outer.bottom - outer.top).max(client_h_px);
    let placed = compute_centered_window_rect(monitor_area, outer_w, outer_h);

    let hinstance = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => h,
        Err(err) => {
            warn!(error = %err, "GetModuleHandleW failed while creating settings window");
            return;
        }
    };

    // NOTE: hwndParent is strictly None so the window is an independent top-level WS_EX_APPWINDOW.
    let hwnd = match unsafe {
        CreateWindowExW(
            ex_style,
            SETTINGS_CLASS_NAME,
            w!("Настройки AuraBar"),
            style,
            placed.left,
            placed.top,
            placed.width(),
            placed.height(),
            None,
            None,
            Some(hinstance.into()),
            None,
        )
    } {
        Ok(h) => h,
        Err(err) => {
            warn!(error = %err, "CreateWindowExW(AuraBarSettingsWindow) failed");
            return;
        }
    };

    let initial_is_dark = config.appearance.is_dark_effective(system_is_dark);
    apply_titlebar_theme_and_rounding(hwnd, initial_is_dark);
    apply_settings_window_icons(hwnd, hinstance.into());

    let mut cr = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut cr) };
    let actual_w_px = (cr.right - cr.left).max(1) as u32;
    let actual_h_px = (cr.bottom - cr.top).max(1) as u32;

    let state = Box::new(RefCell::new(SettingsWindowState::new(
        hwnd,
        coordinator_hwnd,
        render_ctx,
        config,
        system_is_dark,
        Some(initial_is_dark),
        config_path,
        dpi,
        actual_w_px,
        actual_h_px,
        active_section,
        initial_monitor_diag,
    )));

    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
    }
    ACTIVE_SETTINGS_HWND.with(|c| c.set(hwnd.0 as isize));

    if show_on_screen {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        force_foreground_window(hwnd);
    }
    info!(
        hwnd = format_args!("0x{:X}", hwnd.0 as usize),
        dpi,
        x = placed.left,
        y = placed.top,
        width = placed.width(),
        height = placed.height(),
        "Opened native AuraBar Settings window"
    );
}

/// Synchronizes an externally reloaded `AuraConfig` into the open settings window, if any.
pub fn sync_external_config_to_settings_window(config: &AuraConfig) {
    let raw = ACTIVE_SETTINGS_HWND.with(Cell::get);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut _);
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        ACTIVE_SETTINGS_HWND.with(|c| c.set(0));
        return;
    }
    let mut titlebar_dark_update: Option<bool> = None;
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
        as *const RefCell<SettingsWindowState>;
    if let Some(cell) = unsafe { ptr.as_ref() } {
        if let Ok(mut st) = cell.try_borrow_mut() {
            if st.config != *config && st.active_drag.is_none() {
                let prev_mode = st.config.appearance.theme_mode;
                st.config = config.clone();
                if st.config.appearance.theme_mode != prev_mode {
                    st.editing_palette = editing_palette_for_theme_mode(
                        st.config.appearance.theme_mode,
                        st.system_is_dark,
                    );
                }
                let eff_dark = st.config.appearance.is_dark_effective(st.system_is_dark);
                if st.applied_titlebar_dark != Some(eff_dark) {
                    st.applied_titlebar_dark = Some(eff_dark);
                    titlebar_dark_update = Some(eff_dark);
                }
                st.rebuild_content();
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
        }
    }
    if let Some(is_dark) = titlebar_dark_update {
        apply_titlebar_theme_and_rounding(hwnd, is_dark);
    }
}

/// Notifies the open settings window that the Windows system theme changed (`WM_SETTINGCHANGE`).
///
/// Must be called strictly outside any `RefCell::borrow_mut()`.
pub fn notify_settings_window_system_theme_changed(system_is_dark: bool) {
    let raw = ACTIVE_SETTINGS_HWND.with(Cell::get);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut _);
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        ACTIVE_SETTINGS_HWND.with(|c| c.set(0));
        return;
    }
    let mut titlebar_dark_update: Option<bool> = None;
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
        as *const RefCell<SettingsWindowState>;
    if let Some(cell) = unsafe { ptr.as_ref() } {
        if let Ok(mut st) = cell.try_borrow_mut() {
            if st.system_is_dark != system_is_dark {
                st.system_is_dark = system_is_dark;
                if st.config.appearance.theme_mode == ThemeMode::System {
                    st.editing_palette = editing_palette_for_theme_mode(
                        st.config.appearance.theme_mode,
                        system_is_dark,
                    );
                    let eff_dark = st.config.appearance.is_dark_effective(system_is_dark);
                    if st.applied_titlebar_dark != Some(eff_dark) {
                        st.applied_titlebar_dark = Some(eff_dark);
                        titlebar_dark_update = Some(eff_dark);
                    }
                    st.rebuild_content();
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            }
        }
    }
    if let Some(is_dark) = titlebar_dark_update {
        apply_titlebar_theme_and_rounding(hwnd, is_dark);
    }
}

/// Closes and destroys the active settings window if open, logging the reason at `INFO`.
pub fn close_settings_window(reason: &str) {
    let raw = ACTIVE_SETTINGS_HWND.with(|c| c.replace(0));
    if raw != 0 {
        let hwnd = HWND(raw as *mut _);
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                info!(
                    hwnd = format_args!("0x{:X}", hwnd.0 as usize),
                    reason,
                    "Closing native AuraBar Settings window"
                );
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

fn load_shared_app_icon(hinstance: HINSTANCE, cx: i32, cy: i32) -> HICON {
    let flags = LR_DEFAULTCOLOR | LR_SHARED;
    unsafe {
        if !hinstance.is_invalid() {
            if let Ok(handle) = LoadImageW(
                Some(hinstance),
                APP_ICON_RESOURCE_ID,
                IMAGE_ICON,
                cx,
                cy,
                flags,
            ) {
                if !handle.is_invalid() {
                    return HICON(handle.0);
                }
            }
        }
        LoadImageW(None, IDI_APPLICATION, IMAGE_ICON, cx, cy, flags)
            .ok()
            .filter(|handle| !handle.is_invalid())
            .map(|handle| HICON(handle.0))
            .unwrap_or_default()
    }
}

fn load_settings_window_icons(hinstance: HINSTANCE) -> (HICON, HICON) {
    let (big_w, big_h, small_w, small_h) = unsafe {
        (
            GetSystemMetrics(SM_CXICON),
            GetSystemMetrics(SM_CYICON),
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
        )
    };
    let icon_big = load_shared_app_icon(hinstance, big_w, big_h);
    let icon_small = load_shared_app_icon(hinstance, small_w, small_h);
    (icon_big, icon_small)
}

fn apply_settings_window_icons(hwnd: HWND, hinstance: HINSTANCE) {
    let (icon_big, icon_small) = load_settings_window_icons(hinstance);
    unsafe {
        if !icon_big.is_invalid() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(icon_big.0 as isize)),
            );
        }
        if !icon_small.is_invalid() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(icon_small.0 as isize)),
            );
        }
    }
}

fn ensure_settings_class_registered() {
    REGISTER_SETTINGS_CLASS.call_once(|| unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let (icon_big, icon_small) = load_settings_window_icons(hinstance);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(settings_wnd_proc),
            hInstance: hinstance,
            hIcon: icon_big,
            hIconSm: icon_small,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: SETTINGS_CLASS_NAME,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            warn!("RegisterClassExW(AuraBarSettingsWindow) returned 0");
        }
    });
}

/// Applies Windows 11 rounded corners and immersive dark/light title bar styling.
/// Must be called outside any `RefCell::borrow_mut()` on `SettingsWindowState`.
fn apply_titlebar_theme_and_rounding(hwnd: HWND, is_dark: bool) {
    let dark = BOOL::from(is_dark);
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const BOOL).cast::<c_void>(),
            size_of::<BOOL>() as u32,
        )
    };
    let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast::<c_void>(),
            size_of_val(&corner) as u32,
        )
    };
    unsafe {
        if IsWindowVisible(hwnd).as_bool() {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

/// Complete resolved Fluent palette for `AuraBarSettingsWindow` (dark and high-contrast light).
#[derive(Debug, Clone, Copy)]
pub struct SettingsUiPalette {
    pub is_dark: bool,
    pub accent: D2D1_COLOR_F,
    pub accent_soft: D2D1_COLOR_F,
    pub accent_banner_bg: D2D1_COLOR_F,
    pub accent_banner_border: D2D1_COLOR_F,
    pub bg_content: D2D1_COLOR_F,
    pub bg_sidebar: D2D1_COLOR_F,
    pub card_bg: D2D1_COLOR_F,
    pub card_bg_disabled: D2D1_COLOR_F,
    pub card_border: D2D1_COLOR_F,
    pub divider: D2D1_COLOR_F,
    pub recessed_bg: D2D1_COLOR_F,
    pub hover_bg: D2D1_COLOR_F,
    pub active_nav_bg: D2D1_COLOR_F,
    pub text_primary: D2D1_COLOR_F,
    pub text_muted: D2D1_COLOR_F,
    pub text_disabled: D2D1_COLOR_F,
    pub text_on_accent: D2D1_COLOR_F,
    pub danger_bg: D2D1_COLOR_F,
    pub danger_border: D2D1_COLOR_F,
    pub danger_text: D2D1_COLOR_F,
    pub btn_bg: D2D1_COLOR_F,
    pub btn_hover_bg: D2D1_COLOR_F,
    pub toggle_knob_off: D2D1_COLOR_F,
    pub track_off_bg: D2D1_COLOR_F,
    pub slider_thumb_outer: D2D1_COLOR_F,
    pub swatch_selected_ring: D2D1_COLOR_F,
    pub swatch_border: D2D1_COLOR_F,
    pub scrollbar: D2D1_COLOR_F,
}

impl SettingsUiPalette {
    pub fn from_resolved(theme: &ResolvedThemePalette) -> Self {
        let accent = theme.accent.with_alpha(255).to_d2d_straight();
        let text_on_accent = theme.text_on_accent.to_d2d_straight();
        if theme.is_dark {
            Self {
                is_dark: true,
                accent,
                accent_soft: rgba_f(accent.r, accent.g, accent.b, 0.16),
                accent_banner_bg: rgba_f(accent.r, accent.g, accent.b, 0.11),
                accent_banner_border: rgba_f(accent.r, accent.g, accent.b, 0.35),
                bg_content: rgba_f(0.118, 0.122, 0.149, 1.0),
                bg_sidebar: rgba_f(0.094, 0.098, 0.122, 1.0),
                card_bg: rgba_f(0.153, 0.157, 0.192, 1.0),
                card_bg_disabled: rgba_f(0.137, 0.141, 0.172, 0.85),
                card_border: rgba_f(1.0, 1.0, 1.0, 0.075),
                divider: rgba_f(1.0, 1.0, 1.0, 0.08),
                recessed_bg: rgba_f(0.094, 0.098, 0.122, 1.0),
                hover_bg: rgba_f(1.0, 1.0, 1.0, 0.085),
                active_nav_bg: rgba_f(1.0, 1.0, 1.0, 0.075),
                text_primary: rgba_f(0.95, 0.96, 0.98, 0.98),
                text_muted: rgba_f(0.75, 0.78, 0.85, 0.72),
                text_disabled: rgba_f(0.75, 0.78, 0.85, 0.40),
                text_on_accent,
                danger_bg: rgba_f(0.78, 0.16, 0.20, 0.95),
                danger_border: rgba_f(0.95, 0.35, 0.38, 0.80),
                danger_text: rgba_f(1.0, 1.0, 1.0, 1.0),
                btn_bg: rgba_f(0.20, 0.208, 0.255, 1.0),
                btn_hover_bg: rgba_f(0.255, 0.265, 0.325, 1.0),
                toggle_knob_off: rgba_f(0.92, 0.94, 0.98, 0.95),
                track_off_bg: rgba_f(0.25, 0.26, 0.32, 1.0),
                slider_thumb_outer: rgba_f(0.255, 0.265, 0.325, 1.0),
                swatch_selected_ring: rgba_f(0.96, 0.97, 0.99, 0.98),
                swatch_border: rgba_f(1.0, 1.0, 1.0, 0.16),
                scrollbar: rgba_f(1.0, 1.0, 1.0, 0.24),
            }
        } else {
            Self {
                is_dark: false,
                accent,
                accent_soft: rgba_f(accent.r, accent.g, accent.b, 0.14),
                accent_banner_bg: rgba_f(accent.r, accent.g, accent.b, 0.08),
                accent_banner_border: rgba_f(accent.r, accent.g, accent.b, 0.28),
                bg_content: rgba_f(0.953, 0.953, 0.965, 1.0),
                bg_sidebar: rgba_f(0.918, 0.922, 0.941, 1.0),
                card_bg: rgba_f(1.0, 1.0, 1.0, 0.96),
                card_bg_disabled: rgba_f(0.965, 0.968, 0.978, 0.85),
                card_border: rgba_f(0.0, 0.0, 0.0, 0.08),
                divider: rgba_f(0.0, 0.0, 0.0, 0.09),
                recessed_bg: rgba_f(0.925, 0.929, 0.945, 1.0),
                hover_bg: rgba_f(0.0, 0.0, 0.0, 0.055),
                active_nav_bg: rgba_f(0.0, 0.0, 0.0, 0.075),
                text_primary: theme.text_primary.to_d2d_straight(),
                text_muted: theme.text_muted.to_d2d_straight(),
                text_disabled: theme.text_disabled.to_d2d_straight(),
                text_on_accent,
                danger_bg: rgba_f(0.76, 0.14, 0.18, 0.96),
                danger_border: rgba_f(0.84, 0.20, 0.24, 0.88),
                danger_text: rgba_f(1.0, 1.0, 1.0, 1.0),
                btn_bg: rgba_f(0.93, 0.935, 0.95, 1.0),
                btn_hover_bg: rgba_f(0.875, 0.882, 0.906, 1.0),
                toggle_knob_off: rgba_f(0.34, 0.36, 0.42, 0.96),
                track_off_bg: rgba_f(0.86, 0.87, 0.90, 1.0),
                slider_thumb_outer: rgba_f(1.0, 1.0, 1.0, 1.0),
                swatch_selected_ring: rgba_f(0.094, 0.094, 0.114, 0.96),
                swatch_border: rgba_f(0.0, 0.0, 0.0, 0.18),
                scrollbar: rgba_f(0.0, 0.0, 0.0, 0.24),
            }
        }
    }
}

macro_rules! pt2 {
    ($x:expr, $y:expr) => {{
        let mut p = D2D1_ELLIPSE::default().point;
        p.X = $x;
        p.Y = $y;
        p
    }};
}

fn rgba_f(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

fn to_d2d_rect(r: RectDip) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn create_dwrite_format(
    ctx: &RenderContext,
    size_dip: f32,
    bold: bool,
    align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
    para_align: windows::Win32::Graphics::DirectWrite::DWRITE_PARAGRAPH_ALIGNMENT,
    wrap: bool,
) -> Option<IDWriteTextFormat> {
    let weight = if bold {
        DWRITE_FONT_WEIGHT_SEMI_BOLD
    } else {
        DWRITE_FONT_WEIGHT_NORMAL
    };
    let fmt = unsafe {
        ctx.dwrite_factory
            .CreateTextFormat(
                w!("Segoe UI Variable"),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size_dip.max(9.0),
                w!(""),
            )
            .ok()?
    };
    unsafe {
        let _ = fmt.SetTextAlignment(align);
        let _ = fmt.SetParagraphAlignment(para_align);
        let _ = fmt.SetWordWrapping(if wrap {
            DWRITE_WORD_WRAPPING_WRAP
        } else {
            DWRITE_WORD_WRAPPING_NO_WRAP
        });
        if !wrap && align == DWRITE_TEXT_ALIGNMENT_LEADING {
            if let Ok(ellipsis) = ctx.dwrite_factory.CreateEllipsisTrimmingSign(&fmt) {
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                let _ = fmt.SetTrimming(&trimming, &ellipsis);
            }
        }
    }
    Some(fmt)
}

#[derive(Debug, Clone, Copy)]
struct SliderDragState {
    id: SettingId,
    track_left: f32,
    track_right: f32,
    min: f32,
    max: f32,
    step: f32,
}

enum DeferredUiAction {
    None,
    EmitConfig {
        config: AuraConfig,
        should_save: bool,
        is_slider_drag: bool,
        refresh_monitor_diag: bool,
    },
    ToggleAutostart,
    RefreshMonitorDiagnostics {
        temp_source: MonitorTempSource,
    },
    OpenPath(PathBuf),
}

struct SettingsD2dResources {
    target: ID2D1HwndRenderTarget,
    brand_fmt: Option<IDWriteTextFormat>,
    page_title_fmt: Option<IDWriteTextFormat>,
    section_fmt: Option<IDWriteTextFormat>,
    card_title_fmt: Option<IDWriteTextFormat>,
    subtitle_fmt: Option<IDWriteTextFormat>,
    wrap_body_fmt: Option<IDWriteTextFormat>,
    center_fmt: Option<IDWriteTextFormat>,
    center_bold_fmt: Option<IDWriteTextFormat>,
    value_right_fmt: Option<IDWriteTextFormat>,
    badge_fmt: Option<IDWriteTextFormat>,
}

struct SettingsWindowState {
    hwnd: HWND,
    coordinator_hwnd: HWND,
    render_ctx: Rc<RenderContext>,
    config: AuraConfig,
    system_is_dark: bool,
    editing_palette: EditingPalette,
    applied_titlebar_dark: Option<bool>,
    config_path: PathBuf,
    dpi: u32,
    width_px: u32,
    height_px: u32,
    active_section: SettingsSection,
    scroll_offset_dip: f32,
    sys_snapshot: SystemDiagnosticsSnapshot,
    monitor_diag: MonitorDiagnosticsSnapshot,
    reset_confirm: ResetConfirmState,
    items: Vec<ContentItem>,
    layout: SettingsLayout,
    hovered: Option<HitTarget>,
    active_drag: Option<SliderDragState>,
    mouse_tracking: bool,
    pending_debounced_save: bool,
    last_live_emit: Option<Instant>,
    d2d: Option<SettingsD2dResources>,
}

impl SettingsWindowState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        hwnd: HWND,
        coordinator_hwnd: HWND,
        render_ctx: Rc<RenderContext>,
        config: AuraConfig,
        system_is_dark: bool,
        applied_titlebar_dark: Option<bool>,
        config_path: PathBuf,
        dpi: u32,
        width_px: u32,
        height_px: u32,
        active_section: SettingsSection,
        monitor_diag: MonitorDiagnosticsSnapshot,
    ) -> Self {
        let log_path = log_file_path();
        let sys_snapshot = SystemDiagnosticsSnapshot {
            autostart: get_autostart_status(),
            uiaccess_enabled: is_uiaccess_enabled(),
            config_path_display: config_path.display().to_string(),
            log_path_display: log_path.display().to_string(),
            version: env!("CARGO_PKG_VERSION"),
        };
        let editing_palette =
            editing_palette_for_theme_mode(config.appearance.theme_mode, system_is_dark);
        let items = build_section_items(
            active_section,
            &config,
            editing_palette,
            system_is_dark,
            &sys_snapshot,
            &monitor_diag,
            false,
        );
        let scale = dpi_to_scale(dpi);
        let w_dip = px_to_dip(width_px as i32, scale);
        let h_dip = px_to_dip(height_px as i32, scale);
        let layout = compute_settings_layout(w_dip, h_dip, &items);

        Self {
            hwnd,
            coordinator_hwnd,
            render_ctx,
            config,
            system_is_dark,
            editing_palette,
            applied_titlebar_dark,
            config_path,
            dpi,
            width_px,
            height_px,
            active_section,
            scroll_offset_dip: 0.0,
            sys_snapshot,
            monitor_diag,
            reset_confirm: ResetConfirmState::new(),
            items,
            layout,
            hovered: None,
            active_drag: None,
            mouse_tracking: false,
            pending_debounced_save: false,
            last_live_emit: None,
            d2d: None,
        }
    }

    fn width_dip(&self) -> f32 {
        px_to_dip(self.width_px as i32, dpi_to_scale(self.dpi))
    }

    fn height_dip(&self) -> f32 {
        px_to_dip(self.height_px as i32, dpi_to_scale(self.dpi))
    }

    fn drop_d2d_resources(&mut self) {
        self.d2d = None;
    }

    fn rebuild_content(&mut self) {
        let armed = self.reset_confirm.is_armed(Instant::now());
        self.items = build_section_items(
            self.active_section,
            &self.config,
            self.editing_palette,
            self.system_is_dark,
            &self.sys_snapshot,
            &self.monitor_diag,
            armed,
        );
        self.layout = compute_settings_layout(self.width_dip(), self.height_dip(), &self.items);
        self.scroll_offset_dip = clamp_scroll_offset(
            self.scroll_offset_dip,
            self.layout.content_height_dip,
            self.layout.viewport_height_dip(),
        );
    }

    fn ensure_d2d(&mut self) -> Option<&SettingsD2dResources> {
        if self.d2d.is_none() {
            let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: self.dpi as f32,
                dpiY: self.dpi as f32,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd: self.hwnd,
                pixelSize: D2D_SIZE_U {
                    width: self.width_px.max(1),
                    height: self.height_px.max(1),
                },
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
            };
            let target = unsafe {
                self.render_ctx
                    .d2d_factory
                    .CreateHwndRenderTarget(&rt_props, &hwnd_props)
                    .ok()?
            };
            let ctx = &self.render_ctx;
            self.d2d = Some(SettingsD2dResources {
                target,
                brand_fmt: create_dwrite_format(
                    ctx,
                    16.0,
                    true,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                ),
                page_title_fmt: create_dwrite_format(
                    ctx,
                    20.0,
                    true,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                    false,
                ),
                section_fmt: create_dwrite_format(
                    ctx,
                    12.0,
                    true,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                ),
                card_title_fmt: create_dwrite_format(
                    ctx,
                    13.5,
                    true,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                ),
                subtitle_fmt: create_dwrite_format(
                    ctx,
                    11.5,
                    false,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                ),
                wrap_body_fmt: create_dwrite_format(
                    ctx,
                    12.0,
                    false,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                    true,
                ),
                center_fmt: create_dwrite_format(
                    ctx,
                    12.0,
                    false,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                ),
                center_bold_fmt: create_dwrite_format(
                    ctx,
                    12.5,
                    true,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                ),
                value_right_fmt: create_dwrite_format(
                    ctx,
                    12.5,
                    true,
                    DWRITE_TEXT_ALIGNMENT_TRAILING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                ),
                badge_fmt: create_dwrite_format(
                    ctx,
                    10.5,
                    true,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                ),
            });
        }
        self.d2d.as_ref()
    }

    fn handle_resize(&mut self, width_px: u32, height_px: u32) {
        self.width_px = width_px.max(1);
        self.height_px = height_px.max(1);
        if let Some(d2d) = &self.d2d {
            unsafe {
                let _ = d2d.target.Resize(&D2D_SIZE_U {
                    width: self.width_px,
                    height: self.height_px,
                });
            }
        }
        self.rebuild_content();
    }

    fn handle_dpi_changed(&mut self, new_dpi: u32) {
        self.dpi = new_dpi.max(DEFAULT_DPI);
        if let Some(d2d) = &self.d2d {
            unsafe {
                d2d.target.SetDpi(self.dpi as f32, self.dpi as f32);
            }
        }
        self.rebuild_content();
    }

    fn paint(&mut self) {
        if self.ensure_d2d().is_none() {
            return;
        }

        let resolved_theme = self
            .config
            .appearance
            .resolve_theme_with_system(self.system_is_dark);
        let ui_pal = SettingsUiPalette::from_resolved(&resolved_theme);

        let accent = ui_pal.accent;
        let accent_soft = ui_pal.accent_soft;
        let accent_banner_bg = ui_pal.accent_banner_bg;
        let accent_banner_border = ui_pal.accent_banner_border;

        let bg_content = ui_pal.bg_content;
        let bg_sidebar = ui_pal.bg_sidebar;
        let card_bg = ui_pal.card_bg;
        let card_bg_disabled = ui_pal.card_bg_disabled;
        let card_border = ui_pal.card_border;
        let divider_color = ui_pal.divider;
        let recessed_bg = ui_pal.recessed_bg;
        let hover_bg = ui_pal.hover_bg;
        let active_nav_bg = ui_pal.active_nav_bg;
        let text_primary = ui_pal.text_primary;
        let text_muted = ui_pal.text_muted;
        let text_disabled = ui_pal.text_disabled;
        let text_on_accent = ui_pal.text_on_accent;
        let danger_bg = ui_pal.danger_bg;
        let danger_border = ui_pal.danger_border;
        let danger_text = ui_pal.danger_text;
        let btn_bg = ui_pal.btn_bg;
        let btn_hover_bg = ui_pal.btn_hover_bg;
        let toggle_knob_off = ui_pal.toggle_knob_off;
        let track_off_bg = ui_pal.track_off_bg;
        let slider_thumb_outer = ui_pal.slider_thumb_outer;
        let swatch_selected_ring = ui_pal.swatch_selected_ring;
        let swatch_border = ui_pal.swatch_border;
        let scrollbar_col = ui_pal.scrollbar;

        let hovered_key = self.hovered.map(|h| h.hover_key());
        let scroll_y = self.scroll_offset_dip;
        let active_section = self.active_section;
        let layout = &self.layout;
        let items = &self.items;
        let d2d = self.d2d.as_ref().expect("d2d initialized");
        let rt = &d2d.target;

        let recreate = unsafe {
            rt.BeginDraw();
            rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            rt.Clear(Some(&bg_content));

            let b_sidebar = rt.CreateSolidColorBrush(&bg_sidebar, None).ok();
            let b_card = rt.CreateSolidColorBrush(&card_bg, None).ok();
            let b_card_dis = rt.CreateSolidColorBrush(&card_bg_disabled, None).ok();
            let b_border = rt.CreateSolidColorBrush(&card_border, None).ok();
            let b_divider = rt.CreateSolidColorBrush(&divider_color, None).ok();
            let b_recessed = rt.CreateSolidColorBrush(&recessed_bg, None).ok();
            let b_hover = rt.CreateSolidColorBrush(&hover_bg, None).ok();
            let b_nav_active = rt.CreateSolidColorBrush(&active_nav_bg, None).ok();
            let b_text = rt.CreateSolidColorBrush(&text_primary, None).ok();
            let b_muted = rt.CreateSolidColorBrush(&text_muted, None).ok();
            let b_disabled = rt.CreateSolidColorBrush(&text_disabled, None).ok();
            let b_dark_on_acc = rt.CreateSolidColorBrush(&text_on_accent, None).ok();
            let b_accent = rt.CreateSolidColorBrush(&accent, None).ok();
            let b_accent_soft = rt.CreateSolidColorBrush(&accent_soft, None).ok();
            let b_banner_bg = rt.CreateSolidColorBrush(&accent_banner_bg, None).ok();
            let b_banner_border = rt.CreateSolidColorBrush(&accent_banner_border, None).ok();
            let b_danger = rt.CreateSolidColorBrush(&danger_bg, None).ok();
            let b_danger_border = rt.CreateSolidColorBrush(&danger_border, None).ok();
            let b_danger_text = rt.CreateSolidColorBrush(&danger_text, None).ok();
            let b_btn = rt.CreateSolidColorBrush(&btn_bg, None).ok();
            let b_btn_hover = rt.CreateSolidColorBrush(&btn_hover_bg, None).ok();
            let b_thumb = rt.CreateSolidColorBrush(&toggle_knob_off, None).ok();
            let b_track_off = rt.CreateSolidColorBrush(&track_off_bg, None).ok();
            let b_slider_thumb_outer = rt.CreateSolidColorBrush(&slider_thumb_outer, None).ok();
            let b_swatch_sel = rt.CreateSolidColorBrush(&swatch_selected_ring, None).ok();
            let b_swatch_border = rt.CreateSolidColorBrush(&swatch_border, None).ok();
            let b_scroll = rt.CreateSolidColorBrush(&scrollbar_col, None).ok();

            // 1. Sidebar background and right divider.
            if let Some(sb) = b_sidebar.as_ref() {
                rt.FillRectangle(&to_d2d_rect(layout.sidebar_rect), sb);
            }
            if let Some(div) = b_divider.as_ref() {
                let x = layout.sidebar_rect.right.floor() + 0.5;
                rt.DrawLine(
                    pt2!(x, 0.0),
                    pt2!(x, layout.client_height_dip),
                    div,
                    1.0,
                    None,
                );
            }

            // Sidebar header: brand title + version.
            if let (Some(fmt), Some(tb)) = (d2d.brand_fmt.as_ref(), b_text.as_ref()) {
                let brand_rect = D2D_RECT_F {
                    left: 18.0,
                    top: 16.0,
                    right: layout.sidebar_rect.right - 14.0,
                    bottom: 38.0,
                };
                draw_text(rt, "AuraBar", fmt, &brand_rect, tb);
            }
            if let (Some(fmt), Some(mb)) = (d2d.subtitle_fmt.as_ref(), b_muted.as_ref()) {
                let ver_rect = D2D_RECT_F {
                    left: 18.0,
                    top: 38.0,
                    right: layout.sidebar_rect.right - 14.0,
                    bottom: 54.0,
                };
                draw_text(
                    rt,
                    &format!("Настройки • v{}", self.sys_snapshot.version),
                    fmt,
                    &ver_rect,
                    mb,
                );
            }

            // Sidebar navigation buttons.
            for nav in &layout.nav_items {
                let is_active = nav.section == active_section;
                let is_hovered = hovered_key == Some(HitTarget::NavSection(nav.section).hover_key());
                let bg = if is_active {
                    b_nav_active.as_ref()
                } else if is_hovered {
                    b_hover.as_ref()
                } else {
                    None
                };
                if let Some(brush) = bg {
                    let rr = D2D1_ROUNDED_RECT {
                        rect: to_d2d_rect(nav.rect),
                        radiusX: 6.0,
                        radiusY: 6.0,
                    };
                    rt.FillRoundedRectangle(&rr, brush);
                }
                if is_active {
                    if let Some(ab) = b_accent.as_ref() {
                        let ind = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: nav.rect.left + 2.0,
                                top: nav.rect.top + 9.0,
                                right: nav.rect.left + 5.0,
                                bottom: nav.rect.bottom - 9.0,
                            },
                            radiusX: 1.5,
                            radiusY: 1.5,
                        };
                        rt.FillRoundedRectangle(&ind, ab);
                    }
                }
                let text_fmt = if is_active {
                    d2d.card_title_fmt.as_ref()
                } else {
                    d2d.subtitle_fmt.as_ref()
                };
                let text_brush = if is_active {
                    b_text.as_ref()
                } else {
                    b_muted.as_ref()
                };
                if let (Some(fmt), Some(tb)) = (text_fmt, text_brush) {
                    let tr = D2D_RECT_F {
                        left: nav.rect.left + 14.0,
                        top: nav.rect.top,
                        right: nav.rect.right - 8.0,
                        bottom: nav.rect.bottom,
                    };
                    draw_text(rt, nav.section.title(), fmt, &tr, tb);
                }
            }

            // Sidebar footer hint.
            if let (Some(fmt), Some(mb)) = (d2d.subtitle_fmt.as_ref(), b_disabled.as_ref()) {
                let foot1 = D2D_RECT_F {
                    left: 16.0,
                    top: layout.client_height_dip - 42.0,
                    right: layout.sidebar_rect.right - 12.0,
                    bottom: layout.client_height_dip - 26.0,
                };
                draw_text(rt, "Применяется в реальном времени", fmt, &foot1, mb);
                let foot2 = D2D_RECT_F {
                    left: 16.0,
                    top: layout.client_height_dip - 24.0,
                    right: layout.sidebar_rect.right - 12.0,
                    bottom: layout.client_height_dip - 8.0,
                };
                draw_text(rt, "Esc — закрыть окно", fmt, &foot2, mb);
            }

            // 2. Sticky section header.
            if let (Some(fmt), Some(tb)) = (d2d.page_title_fmt.as_ref(), b_text.as_ref()) {
                let hr = D2D_RECT_F {
                    left: layout.header_rect.left + 20.0,
                    top: 14.0,
                    right: layout.header_rect.right - 18.0,
                    bottom: 40.0,
                };
                draw_text(rt, active_section.title(), fmt, &hr, tb);
            }
            if let (Some(fmt), Some(mb)) = (d2d.subtitle_fmt.as_ref(), b_muted.as_ref()) {
                let sr = D2D_RECT_F {
                    left: layout.header_rect.left + 20.0,
                    top: 40.0,
                    right: layout.header_rect.right - 18.0,
                    bottom: 60.0,
                };
                draw_text(rt, active_section.subtitle(), fmt, &sr, mb);
            }
            if let Some(div) = b_divider.as_ref() {
                let y = layout.header_rect.bottom.floor() + 0.5;
                rt.DrawLine(
                    pt2!(layout.header_rect.left, y),
                    pt2!(layout.header_rect.right, y),
                    div,
                    1.0,
                    None,
                );
            }

            // 3. Scrollable content viewport.
            let vp_d2d = to_d2d_rect(layout.viewport_rect);
            rt.PushAxisAlignedClip(&vp_d2d, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);

            let dy = layout.viewport_rect.top - scroll_y;
            for placed in &layout.placed_items {
                let rect = placed.rect.offset_y(dy);
                if rect.bottom < layout.viewport_rect.top - 4.0
                    || rect.top > layout.viewport_rect.bottom + 4.0
                {
                    continue;
                }
                let Some(item) = items.get(placed.index) else {
                    continue;
                };

                match item {
                    ContentItem::SectionHeading(title) => {
                        if let (Some(fmt), Some(mb)) = (d2d.section_fmt.as_ref(), b_muted.as_ref()) {
                            draw_text(rt, title, fmt, &to_d2d_rect(rect), mb);
                        }
                    }
                    ContentItem::InfoBanner { title, body } => {
                        let rr = D2D1_ROUNDED_RECT {
                            rect: to_d2d_rect(rect),
                            radiusX: 8.0,
                            radiusY: 8.0,
                        };
                        if let Some(bg) = b_banner_bg.as_ref() {
                            rt.FillRoundedRectangle(&rr, bg);
                        }
                        if let Some(br) = b_banner_border.as_ref() {
                            rt.DrawRoundedRectangle(&rr, br, 1.0, None);
                        }
                        if let Some(ab) = b_accent.as_ref() {
                            let bar = D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: rect.left + 4.0,
                                    top: rect.top + 10.0,
                                    right: rect.left + 7.5,
                                    bottom: rect.bottom - 10.0,
                                },
                                radiusX: 1.5,
                                radiusY: 1.5,
                            };
                            rt.FillRoundedRectangle(&bar, ab);
                        }
                        let tr = placed.text_rect.offset_y(dy);
                        if let (Some(fmt), Some(ab)) = (d2d.card_title_fmt.as_ref(), b_accent.as_ref()) {
                            let title_r = D2D_RECT_F {
                                left: tr.left,
                                top: tr.top,
                                right: tr.right,
                                bottom: tr.top + 18.0,
                            };
                            draw_text(rt, title, fmt, &title_r, ab);
                        }
                        if let (Some(fmt), Some(tb)) = (d2d.wrap_body_fmt.as_ref(), b_text.as_ref()) {
                            let body_r = D2D_RECT_F {
                                left: tr.left,
                                top: tr.top + 20.0,
                                right: tr.right,
                                bottom: tr.bottom,
                            };
                            draw_text(rt, body, fmt, &body_r, tb);
                        }
                    }
                    ContentItem::DiagnosticsCard { title, rows } => {
                        let rr = D2D1_ROUNDED_RECT {
                            rect: to_d2d_rect(rect),
                            radiusX: 8.0,
                            radiusY: 8.0,
                        };
                        if let Some(bg) = b_card.as_ref() {
                            rt.FillRoundedRectangle(&rr, bg);
                        }
                        if let Some(br) = b_border.as_ref() {
                            rt.DrawRoundedRectangle(&rr, br, 1.0, None);
                        }
                        let tr = placed.text_rect.offset_y(dy);
                        if let (Some(fmt), Some(tb)) = (d2d.card_title_fmt.as_ref(), b_text.as_ref()) {
                            let title_r = D2D_RECT_F {
                                left: tr.left,
                                top: tr.top,
                                right: tr.right,
                                bottom: tr.top + 20.0,
                            };
                            draw_text(rt, title, fmt, &title_r, tb);
                        }
                        for (row_idx, (k, v)) in rows.iter().enumerate() {
                            let ry = tr.top + 28.0 + row_idx as f32 * 24.0;
                            let key_r = D2D_RECT_F {
                                left: tr.left,
                                top: ry,
                                right: tr.left + 132.0,
                                bottom: ry + 20.0,
                            };
                            let val_r = D2D_RECT_F {
                                left: tr.left + 138.0,
                                top: ry,
                                right: tr.right,
                                bottom: ry + 20.0,
                            };
                            if let (Some(fmt), Some(mb)) =
                                (d2d.subtitle_fmt.as_ref(), b_muted.as_ref())
                            {
                                draw_text(rt, k, fmt, &key_r, mb);
                            }
                            if let (Some(fmt), Some(tb)) =
                                (d2d.subtitle_fmt.as_ref(), b_text.as_ref())
                            {
                                draw_text(rt, v, fmt, &val_r, tb);
                            }
                        }
                    }
                    ContentItem::SettingCard {
                        id,
                        title,
                        subtitle,
                        badge,
                        enabled,
                        control,
                    } => {
                        let rr = D2D1_ROUNDED_RECT {
                            rect: to_d2d_rect(rect),
                            radiusX: 8.0,
                            radiusY: 8.0,
                        };
                        let bg = if *enabled {
                            b_card.as_ref()
                        } else {
                            b_card_dis.as_ref()
                        };
                        if let Some(bg) = bg {
                            rt.FillRoundedRectangle(&rr, bg);
                        }
                        if let Some(br) = b_border.as_ref() {
                            rt.DrawRoundedRectangle(&rr, br, 1.0, None);
                        }

                        let tr = placed.text_rect.offset_y(dy);
                        let title_brush = if *enabled {
                            b_text.as_ref()
                        } else {
                            b_disabled.as_ref()
                        };
                        let sub_brush = if *enabled {
                            b_muted.as_ref()
                        } else {
                            b_disabled.as_ref()
                        };

                        if let Some(sub) = subtitle {
                            let title_r = D2D_RECT_F {
                                left: tr.left,
                                top: tr.top + 2.0,
                                right: tr.right,
                                bottom: tr.top + 22.0,
                            };
                            let sub_r = D2D_RECT_F {
                                left: tr.left,
                                top: tr.top + 22.0,
                                right: tr.right,
                                bottom: tr.bottom,
                            };
                            if let (Some(fmt), Some(tb)) =
                                (d2d.card_title_fmt.as_ref(), title_brush)
                            {
                                draw_text(rt, title, fmt, &title_r, tb);
                            }
                            if let (Some(fmt), Some(sb)) = (d2d.subtitle_fmt.as_ref(), sub_brush) {
                                draw_text(rt, sub, fmt, &sub_r, sb);
                            }
                        } else if let (Some(fmt), Some(tb)) =
                            (d2d.card_title_fmt.as_ref(), title_brush)
                        {
                            draw_text(rt, title, fmt, &to_d2d_rect(tr), tb);
                        }

                        if let Some(badge_text) = badge {
                            let bw = (badge_text.chars().count() as f32 * 6.4 + 14.0).clamp(64.0, 132.0);
                            let badge_r = D2D_RECT_F {
                                left: (tr.right - bw).max(tr.left),
                                top: tr.top + 2.0,
                                right: tr.right,
                                bottom: tr.top + 20.0,
                            };
                            let brr = D2D1_ROUNDED_RECT {
                                rect: badge_r,
                                radiusX: 4.0,
                                radiusY: 4.0,
                            };
                            if let Some(asoft) = b_accent_soft.as_ref() {
                                rt.FillRoundedRectangle(&brr, asoft);
                            }
                            if let (Some(fmt), Some(ab)) =
                                (d2d.badge_fmt.as_ref(), b_accent.as_ref())
                            {
                                draw_text(rt, badge_text, fmt, &badge_r, ab);
                            }
                        }

                        if let Some(ctrl_layout) = &placed.control_layout {
                            match (ctrl_layout, control) {
                                (ControlLayout::Toggle { track }, ControlKind::Toggle { checked }) => {
                                    let t = track.offset_y(dy);
                                    let trr = D2D1_ROUNDED_RECT {
                                        rect: to_d2d_rect(t),
                                        radiusX: t.height() * 0.5,
                                        radiusY: t.height() * 0.5,
                                    };
                                    let is_hov = *enabled
                                        && hovered_key == Some(HitTarget::Toggle(*id).hover_key());
                                    if *checked && *enabled {
                                        if let Some(ab) = b_accent.as_ref() {
                                            rt.FillRoundedRectangle(&trr, ab);
                                        }
                                    } else {
                                        if let Some(bg) = if is_hov {
                                            b_btn_hover.as_ref()
                                        } else {
                                            b_track_off.as_ref()
                                        } {
                                            rt.FillRoundedRectangle(&trr, bg);
                                        }
                                        if let Some(br) = b_border.as_ref() {
                                            rt.DrawRoundedRectangle(&trr, br, 1.0, None);
                                        }
                                    }

                                    let knob_r = if is_hov { 7.2 } else { 6.5 };
                                    let knob_cx = if *checked {
                                        t.right - t.height() * 0.5
                                    } else {
                                        t.left + t.height() * 0.5
                                    };
                                    let knob_cy = (t.top + t.bottom) * 0.5;
                                    let mut ell = D2D1_ELLIPSE::default();
                                    ell.point = pt2!(knob_cx, knob_cy);
                                    ell.radiusX = knob_r;
                                    ell.radiusY = knob_r;
                                    let kb = if !*enabled {
                                        b_disabled.as_ref()
                                    } else if *checked {
                                        b_dark_on_acc.as_ref()
                                    } else {
                                        b_thumb.as_ref()
                                    };
                                    if let Some(kb) = kb {
                                        rt.FillEllipse(&ell, kb);
                                    }
                                }
                                (
                                    ControlLayout::Segmented { frame, segments },
                                    ControlKind::Segmented { options, selected },
                                ) => {
                                    let f = frame.offset_y(dy);
                                    let frr = D2D1_ROUNDED_RECT {
                                        rect: to_d2d_rect(f),
                                        radiusX: 6.0,
                                        radiusY: 6.0,
                                    };
                                    if let Some(bg) = b_recessed.as_ref() {
                                        rt.FillRoundedRectangle(&frr, bg);
                                    }
                                    if let Some(br) = b_border.as_ref() {
                                        rt.DrawRoundedRectangle(&frr, br, 1.0, None);
                                    }
                                    for (idx, (seg, label)) in
                                        segments.iter().zip(options.iter()).enumerate()
                                    {
                                        let sr = seg.offset_y(dy);
                                        let srr = D2D1_ROUNDED_RECT {
                                            rect: to_d2d_rect(sr),
                                            radiusX: 4.5,
                                            radiusY: 4.5,
                                        };
                                        let is_sel = idx == *selected;
                                        let is_hov = *enabled
                                            && hovered_key
                                                == Some(
                                                    HitTarget::SegmentOption {
                                                        id: *id,
                                                        index: idx,
                                                    }
                                                    .hover_key(),
                                                );
                                        if is_sel {
                                            if let Some(ab) = b_accent_soft.as_ref() {
                                                rt.FillRoundedRectangle(&srr, ab);
                                            }
                                            if let Some(ab) = b_accent.as_ref() {
                                                rt.DrawRoundedRectangle(&srr, ab, 1.0, None);
                                            }
                                        } else if is_hov {
                                            if let Some(hb) = b_hover.as_ref() {
                                                rt.FillRoundedRectangle(&srr, hb);
                                            }
                                        }
                                        let fmt = if is_sel {
                                            d2d.center_bold_fmt.as_ref()
                                        } else {
                                            d2d.center_fmt.as_ref()
                                        };
                                        let tb = if !*enabled {
                                            b_disabled.as_ref()
                                        } else if is_sel {
                                            b_text.as_ref()
                                        } else {
                                            b_muted.as_ref()
                                        };
                                        if let (Some(fmt), Some(tb)) = (fmt, tb) {
                                            draw_text(rt, label, fmt, &to_d2d_rect(sr), tb);
                                        }
                                    }
                                }
                                (
                                    ControlLayout::Stepper {
                                        frame,
                                        prev_btn,
                                        label_rect,
                                        next_btn,
                                    },
                                    ControlKind::Stepper { current_label, .. },
                                ) => {
                                    let f = frame.offset_y(dy);
                                    let frr = D2D1_ROUNDED_RECT {
                                        rect: to_d2d_rect(f),
                                        radiusX: 6.0,
                                        radiusY: 6.0,
                                    };
                                    if let Some(bg) = b_recessed.as_ref() {
                                        rt.FillRoundedRectangle(&frr, bg);
                                    }
                                    if let Some(br) = b_border.as_ref() {
                                        rt.DrawRoundedRectangle(&frr, br, 1.0, None);
                                    }
                                    let pb = prev_btn.offset_y(dy);
                                    let nb = next_btn.offset_y(dy);
                                    let lr = label_rect.offset_y(dy);
                                    if *enabled
                                        && hovered_key == Some(HitTarget::StepperPrev(*id).hover_key())
                                    {
                                        if let Some(hb) = b_hover.as_ref() {
                                            let prr = D2D1_ROUNDED_RECT {
                                                rect: to_d2d_rect(pb),
                                                radiusX: 5.0,
                                                radiusY: 5.0,
                                            };
                                            rt.FillRoundedRectangle(&prr, hb);
                                        }
                                    }
                                    if *enabled
                                        && hovered_key == Some(HitTarget::StepperNext(*id).hover_key())
                                    {
                                        if let Some(hb) = b_hover.as_ref() {
                                            let nrr = D2D1_ROUNDED_RECT {
                                                rect: to_d2d_rect(nb),
                                                radiusX: 5.0,
                                                radiusY: 5.0,
                                            };
                                            rt.FillRoundedRectangle(&nrr, hb);
                                        }
                                    }
                                    let fg = if *enabled {
                                        b_text.as_ref()
                                    } else {
                                        b_disabled.as_ref()
                                    };
                                    if let (Some(fmt), Some(fg)) = (d2d.center_bold_fmt.as_ref(), fg) {
                                        draw_text(rt, "‹", fmt, &to_d2d_rect(pb), fg);
                                        draw_text(rt, "›", fmt, &to_d2d_rect(nb), fg);
                                    }
                                    if let (Some(fmt), Some(fg)) = (d2d.center_fmt.as_ref(), fg) {
                                        draw_text(rt, current_label, fmt, &to_d2d_rect(lr), fg);
                                    }
                                }
                                (
                                    ControlLayout::Slider {
                                        value_rect,
                                        minus_btn,
                                        track_rect,
                                        plus_btn,
                                        ..
                                    },
                                    ControlKind::Slider {
                                        value,
                                        min,
                                        max,
                                        value_text,
                                        ..
                                    },
                                ) => {
                                    let vr = value_rect.offset_y(dy);
                                    let mb = minus_btn.offset_y(dy);
                                    let trk = track_rect.offset_y(dy);
                                    let pb = plus_btn.offset_y(dy);

                                    let val_brush = if *enabled {
                                        b_text.as_ref()
                                    } else {
                                        b_disabled.as_ref()
                                    };
                                    if let (Some(fmt), Some(vb)) =
                                        (d2d.value_right_fmt.as_ref(), val_brush)
                                    {
                                        draw_text(rt, value_text, fmt, &to_d2d_rect(vr), vb);
                                    }

                                    // Minus / Plus buttons.
                                    let minus_hov = *enabled
                                        && hovered_key
                                            == Some(
                                                HitTarget::SliderMinus {
                                                    id: *id,
                                                    current: *value,
                                                    min: *min,
                                                    max: *max,
                                                    step: 1.0,
                                                }
                                                .hover_key(),
                                            );
                                    let plus_hov = *enabled
                                        && hovered_key
                                            == Some(
                                                HitTarget::SliderPlus {
                                                    id: *id,
                                                    current: *value,
                                                    min: *min,
                                                    max: *max,
                                                    step: 1.0,
                                                }
                                                .hover_key(),
                                            );
                                    for (btn_r, is_hov, sym) in
                                        [(mb, minus_hov, "−"), (pb, plus_hov, "+")]
                                    {
                                        let brr = D2D1_ROUNDED_RECT {
                                            rect: to_d2d_rect(btn_r),
                                            radiusX: 5.0,
                                            radiusY: 5.0,
                                        };
                                        let bg = if is_hov {
                                            b_btn_hover.as_ref()
                                        } else {
                                            b_btn.as_ref()
                                        };
                                        if let Some(bg) = bg {
                                            rt.FillRoundedRectangle(&brr, bg);
                                        }
                                        if let (Some(fmt), Some(vb)) =
                                            (d2d.center_bold_fmt.as_ref(), val_brush)
                                        {
                                            draw_text(rt, sym, fmt, &to_d2d_rect(btn_r), vb);
                                        }
                                    }

                                    // Track + filled portion + thumb knob.
                                    let span = (*max - *min).max(1e-4);
                                    let frac = ((*value - *min) / span).clamp(0.0, 1.0);
                                    let thumb_x = trk.left + trk.width() * frac;
                                    let trk_rr = D2D1_ROUNDED_RECT {
                                        rect: to_d2d_rect(trk),
                                        radiusX: 2.0,
                                        radiusY: 2.0,
                                    };
                                    if let Some(bg) = b_track_off.as_ref() {
                                        rt.FillRoundedRectangle(&trk_rr, bg);
                                    }
                                    let fill_rr = D2D1_ROUNDED_RECT {
                                        rect: D2D_RECT_F {
                                            left: trk.left,
                                            top: trk.top,
                                            right: thumb_x.max(trk.left),
                                            bottom: trk.bottom,
                                        },
                                        radiusX: 2.0,
                                        radiusY: 2.0,
                                    };
                                    if let Some(fb) = if *enabled {
                                        b_accent.as_ref()
                                    } else {
                                        b_disabled.as_ref()
                                    } {
                                        rt.FillRoundedRectangle(&fill_rr, fb);
                                    }

                                    let knob_cy = (trk.top + trk.bottom) * 0.5;
                                    let dragging_this =
                                        self.active_drag.is_some_and(|d| d.id == *id);
                                    let track_hov = *enabled
                                        && (dragging_this
                                            || hovered_key
                                                == Some(
                                                    HitTarget::SliderTrack {
                                                        id: *id,
                                                        track_left: 0.0,
                                                        track_right: 1.0,
                                                        min: 0.0,
                                                        max: 1.0,
                                                        step: 1.0,
                                                    }
                                                    .hover_key(),
                                                ));
                                    let mut outer = D2D1_ELLIPSE::default();
                                    outer.point = pt2!(thumb_x, knob_cy);
                                    outer.radiusX = 7.5;
                                    outer.radiusY = 7.5;
                                    if let Some(ob) = b_slider_thumb_outer.as_ref() {
                                        rt.FillEllipse(&outer, ob);
                                    }
                                    if let Some(br) = b_border.as_ref() {
                                        rt.DrawEllipse(&outer, br, 1.0, None);
                                    }
                                    let mut inner = D2D1_ELLIPSE::default();
                                    inner.point = pt2!(thumb_x, knob_cy);
                                    inner.radiusX = if track_hov { 5.0 } else { 4.2 };
                                    inner.radiusY = inner.radiusX;
                                    if let Some(ib) = if *enabled {
                                        b_accent.as_ref()
                                    } else {
                                        b_disabled.as_ref()
                                    } {
                                        rt.FillEllipse(&inner, ib);
                                    }
                                }
                                (
                                    ControlLayout::ColorPicker { hex_rect, swatches },
                                    ControlKind::ColorPicker {
                                        current_hex,
                                        presets,
                                    },
                                ) => {
                                    let hr = hex_rect.offset_y(dy);
                                    let hrr = D2D1_ROUNDED_RECT {
                                        rect: to_d2d_rect(hr),
                                        radiusX: 4.5,
                                        radiusY: 4.5,
                                    };
                                    if let Some(bg) = b_recessed.as_ref() {
                                        rt.FillRoundedRectangle(&hrr, bg);
                                    }
                                    if let Some(br) = b_border.as_ref() {
                                        rt.DrawRoundedRectangle(&hrr, br, 1.0, None);
                                    }
                                    if let (Some(fmt), Some(tb)) =
                                        (d2d.center_fmt.as_ref(), b_muted.as_ref())
                                    {
                                        let upper = current_hex.to_ascii_uppercase();
                                        draw_text(rt, &upper, fmt, &to_d2d_rect(hr), tb);
                                    }

                                    for (idx, (sw, (hex, _))) in
                                        swatches.iter().zip(presets.iter()).enumerate()
                                    {
                                        let sr = sw.offset_y(dy);
                                        let is_sel = current_hex.eq_ignore_ascii_case(hex);
                                        let is_hov = *enabled
                                            && hovered_key
                                                == Some(
                                                    HitTarget::ColorSwatch {
                                                        id: *id,
                                                        preset_idx: idx,
                                                    }
                                                    .hover_key(),
                                                );
                                        let col = ColorRgba::parse_hex(hex, Some(1.0))
                                            .unwrap_or(ColorRgba {
                                                r: 0x30,
                                                g: 0x30,
                                                b: 0x38,
                                                a: 0xFF,
                                            })
                                            .to_d2d_straight();
                                        let srr = D2D1_ROUNDED_RECT {
                                            rect: to_d2d_rect(sr),
                                            radiusX: 5.0,
                                            radiusY: 5.0,
                                        };
                                        if let Ok(sb) = rt.CreateSolidColorBrush(&col, None) {
                                            rt.FillRoundedRectangle(&srr, &sb);
                                        }
                                        if is_sel {
                                            if let Some(tb) = b_swatch_sel.as_ref() {
                                                rt.DrawRoundedRectangle(&srr, tb, 2.0, None);
                                            }
                                        } else if is_hov {
                                            if let Some(ab) = b_accent.as_ref() {
                                                rt.DrawRoundedRectangle(&srr, ab, 1.4, None);
                                            }
                                            } else if let Some(br) = b_swatch_border.as_ref() {
                                                rt.DrawRoundedRectangle(&srr, br, 1.0, None);
                                            }
                                        }
                                    }
                                    (
                                        ControlLayout::OrderList { chips },
                                        ControlKind::OrderList { items: order_items },
                                    ) => {
                                        let count = order_items.len();
                                        for (idx, (chip, label)) in
                                            chips.iter().zip(order_items.iter()).enumerate()
                                        {
                                            let cr = chip.chip_rect.offset_y(dy);
                                            let lb = chip.left_btn.offset_y(dy);
                                            let lr = chip.label_rect.offset_y(dy);
                                            let rb = chip.right_btn.offset_y(dy);
                                            let crr = D2D1_ROUNDED_RECT {
                                                rect: to_d2d_rect(cr),
                                                radiusX: 6.0,
                                                radiusY: 6.0,
                                            };
                                            if let Some(bg) = b_recessed.as_ref() {
                                                rt.FillRoundedRectangle(&crr, bg);
                                            }
                                            if let Some(br) = b_border.as_ref() {
                                                rt.DrawRoundedRectangle(&crr, br, 1.0, None);
                                            }

                                            let can_left = *enabled && idx > 0;
                                            let can_right = *enabled && idx + 1 < count;
                                            let left_hov = can_left
                                                && hovered_key
                                                    == Some(
                                                        HitTarget::OrderMoveLeft {
                                                            id: *id,
                                                            index: idx,
                                                        }
                                                        .hover_key(),
                                                    );
                                            let right_hov = can_right
                                                && hovered_key
                                                    == Some(
                                                        HitTarget::OrderMoveRight {
                                                            id: *id,
                                                            index: idx,
                                                        }
                                                        .hover_key(),
                                                    );

                                            if left_hov {
                                                if let Some(hb) = b_hover.as_ref() {
                                                    let lrr = D2D1_ROUNDED_RECT {
                                                        rect: to_d2d_rect(lb),
                                                        radiusX: 4.5,
                                                        radiusY: 4.5,
                                                    };
                                                    rt.FillRoundedRectangle(&lrr, hb);
                                                }
                                            }
                                            if right_hov {
                                                if let Some(hb) = b_hover.as_ref() {
                                                    let rrr = D2D1_ROUNDED_RECT {
                                                        rect: to_d2d_rect(rb),
                                                        radiusX: 4.5,
                                                        radiusY: 4.5,
                                                    };
                                                    rt.FillRoundedRectangle(&rrr, hb);
                                                }
                                            }

                                            if let Some(fmt) = d2d.center_bold_fmt.as_ref() {
                                                if let Some(lfg) = if can_left {
                                                    b_text.as_ref()
                                                } else {
                                                    b_disabled.as_ref()
                                                } {
                                                    draw_text(rt, "←", fmt, &to_d2d_rect(lb), lfg);
                                                }
                                                if let Some(rfg) = if can_right {
                                                    b_text.as_ref()
                                                } else {
                                                    b_disabled.as_ref()
                                                } {
                                                    draw_text(rt, "→", fmt, &to_d2d_rect(rb), rfg);
                                                }
                                                if let Some(tfg) = if *enabled {
                                                    b_text.as_ref()
                                                } else {
                                                    b_disabled.as_ref()
                                                } {
                                                    draw_text(rt, label, fmt, &to_d2d_rect(lr), tfg);
                                                }
                                            }
                                        }
                                    }
                                    (
                                        ControlLayout::ActionButton { button },
                                    ControlKind::ActionButton {
                                        button_label,
                                        danger,
                                        armed,
                                    },
                                ) => {
                                    let br = button.offset_y(dy);
                                    let brr = D2D1_ROUNDED_RECT {
                                        rect: to_d2d_rect(br),
                                        radiusX: 6.0,
                                        radiusY: 6.0,
                                    };
                                    let is_hov = *enabled
                                        && hovered_key
                                            == Some(HitTarget::ActionButton(*id).hover_key());
                                    let bg = if *armed {
                                        b_danger.as_ref()
                                    } else if is_hov {
                                        b_btn_hover.as_ref()
                                    } else {
                                        b_btn.as_ref()
                                    };
                                    if let Some(bg) = bg {
                                        rt.FillRoundedRectangle(&brr, bg);
                                    }
                                    let outline = if *armed || (*danger && is_hov) {
                                        b_danger_border.as_ref()
                                    } else {
                                        b_border.as_ref()
                                    };
                                    if let Some(outline) = outline {
                                        rt.DrawRoundedRectangle(&brr, outline, 1.0, None);
                                    }
                                    let fmt = if *armed {
                                        d2d.center_bold_fmt.as_ref()
                                    } else {
                                        d2d.center_fmt.as_ref()
                                    };
                                    let btn_text_brush = if *armed {
                                        b_danger_text.as_ref()
                                    } else {
                                        b_text.as_ref()
                                    };
                                    if let (Some(fmt), Some(tb)) = (fmt, btn_text_brush) {
                                        draw_text(rt, button_label, fmt, &to_d2d_rect(br), tb);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }

            rt.PopAxisAlignedClip();

            // 4. Custom slim vertical scrollbar when content overflows.
            let max_s = layout.max_scroll_dip();
            if max_s > 0.5 {
                if let Some(sb) = b_scroll.as_ref() {
                    let track_top = layout.viewport_rect.top + 8.0;
                    let track_bottom = (layout.viewport_rect.bottom - 8.0).max(track_top + 1.0);
                    let track_h = track_bottom - track_top;
                    let ratio = (layout.viewport_height_dip() / layout.content_height_dip.max(1.0))
                        .clamp(0.08, 1.0);
                    let thumb_h = (track_h * ratio).max(26.0).min(track_h);
                    let frac = (scroll_y / max_s).clamp(0.0, 1.0);
                    let thumb_top = track_top + (track_h - thumb_h) * frac;
                    let thumb = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: layout.client_width_dip - 8.0,
                            top: thumb_top,
                            right: layout.client_width_dip - 4.0,
                            bottom: thumb_top + thumb_h,
                        },
                        radiusX: 2.0,
                        radiusY: 2.0,
                    };
                    rt.FillRoundedRectangle(&thumb, sb);
                }
            }

            match rt.EndDraw(None, None) {
                Ok(()) => false,
                Err(err) if err.code() == D2DERR_RECREATE_TARGET => {
                    warn!("D2DERR_RECREATE_TARGET in settings window; dropping render target");
                    true
                }
                Err(err) => {
                    warn!(error = %err, "Settings window D2D EndDraw failed");
                    false
                }
            }
        };

        if recreate {
            self.drop_d2d_resources();
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
    }
}

unsafe fn draw_text(
    rt: &ID2D1HwndRenderTarget,
    text: &str,
    fmt: &IDWriteTextFormat,
    rect: &D2D_RECT_F,
    brush: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
) {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    rt.DrawText(
        &utf16,
        fmt,
        rect,
        brush,
        D2D1_DRAW_TEXT_OPTIONS_CLIP,
        DWRITE_MEASURING_MODE_NATURAL,
    );
}

fn lparam_client_dip(lparam: LPARAM, dpi: u32) -> (f32, f32) {
    let x_px = (lparam.0 & 0xFFFF) as i16 as i32;
    let y_px = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    let scale = dpi_to_scale(dpi);
    (px_to_dip(x_px, scale), px_to_dip(y_px, scale))
}

fn open_path_in_shell(path: &Path) {
    let wide = to_wide_null(&path.to_string_lossy());
    debug!(path = %path.display(), "Opening path via ShellExecuteW from Settings UI");
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SettingsWindowState>;

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.paint();
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            if w > 0 && h > 0 {
                if let Some(cell) = ptr.as_ref() {
                    if let Ok(mut st) = cell.try_borrow_mut() {
                        st.handle_resize(w, h);
                    }
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let suggested = lparam.0 as *const RECT;
            if let Some(r) = suggested.as_ref() {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    (r.right - r.left).max(1),
                    (r.bottom - r.top).max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.handle_dpi_changed(new_dpi);
                }
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_ESCAPE.0 {
                info!(
                    hwnd = format_args!("0x{:X}", hwnd.0 as usize),
                    reason = "Escape key",
                    "Closing native AuraBar Settings window"
                );
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEWHEEL => {
            let wheel_delta = ((wparam.0 >> 16) as u16) as i16;
            let notches = wheel_delta as f32 / 120.0;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let next = apply_wheel_scroll(
                        st.scroll_offset_dip,
                        notches,
                        st.layout.content_height_dip,
                        st.layout.viewport_height_dip(),
                    );
                    if (next - st.scroll_offset_dip).abs() > 0.1 {
                        st.scroll_offset_dip = next;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let mut deferred = DeferredUiAction::None;
            let mut coordinator_hwnd = HWND::default();
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    coordinator_hwnd = st.coordinator_hwnd;
                    if !st.mouse_tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        if TrackMouseEvent(&mut tme).is_ok() {
                            st.mouse_tracking = true;
                        }
                    }

                    let (x_dip, y_dip) = lparam_client_dip(lparam, st.dpi);
                    if let Some(drag) = st.active_drag {
                        let new_val = slider_value_from_x(
                            x_dip,
                            drag.track_left,
                            drag.track_right,
                            drag.min,
                            drag.max,
                            drag.step,
                        );
                        let edit_pal = st.editing_palette;
                        if apply_slider_value(&mut st.config, drag.id, new_val, edit_pal) {
                            st.rebuild_content();
                            let _ = InvalidateRect(Some(hwnd), None, false);
                            st.pending_debounced_save = true;
                            let _ = SetTimer(Some(hwnd), TIMER_SAVE_DEBOUNCE, SAVE_DEBOUNCE_MS, None);
                            let now = Instant::now();
                            let allow_live = st.last_live_emit.is_none_or(|t| {
                                now.saturating_duration_since(t)
                                    >= Duration::from_millis(SLIDER_LIVE_THROTTLE_MS)
                            });
                            if allow_live {
                                st.last_live_emit = Some(now);
                                deferred = DeferredUiAction::EmitConfig {
                                    config: st.config.clone(),
                                    should_save: false,
                                    is_slider_drag: true,
                                    refresh_monitor_diag: false,
                                };
                            }
                        }
                    } else {
                        let next_hover =
                            st.layout
                                .hit_test(&st.items, st.scroll_offset_dip, x_dip, y_dip);
                        let prev_key = st.hovered.map(|h| h.hover_key());
                        let next_key = next_hover.map(|h| h.hover_key());
                        st.hovered = next_hover;
                        if prev_key != next_key {
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
            }
            if let DeferredUiAction::EmitConfig {
                config,
                should_save,
                is_slider_drag,
                ..
            } = deferred
            {
                enqueue_settings_update(coordinator_hwnd, config, should_save, is_slider_drag);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.mouse_tracking = false;
                    if st.hovered.take().is_some() {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let _ = SetFocus(Some(hwnd));
            let mut deferred = DeferredUiAction::None;
            let mut titlebar_dark_update: Option<bool> = None;
            let mut coordinator_hwnd = HWND::default();
            let mut start_capture = false;

            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    coordinator_hwnd = st.coordinator_hwnd;
                    let (x_dip, y_dip) = lparam_client_dip(lparam, st.dpi);
                    let target =
                        st.layout
                            .hit_test(&st.items, st.scroll_offset_dip, x_dip, y_dip);

                    if let Some(hit) = target {
                        match hit {
                            HitTarget::NavSection(sec) => {
                                if st.active_section != sec {
                                    st.active_section = sec;
                                    st.scroll_offset_dip = 0.0;
                                    st.reset_confirm.disarm();
                                    let _ = KillTimer(Some(hwnd), TIMER_RESET_CONFIRM);
                                    if sec == SettingsSection::System {
                                        st.sys_snapshot.autostart = get_autostart_status();
                                    }
                                    if sec == SettingsSection::Monitor {
                                        deferred = DeferredUiAction::RefreshMonitorDiagnostics {
                                            temp_source: st.config.monitor.temp_source,
                                        };
                                    }
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                }
                            }
                            HitTarget::Toggle(SettingId::AutostartToggle) => {
                                deferred = DeferredUiAction::ToggleAutostart;
                            }
                            HitTarget::Toggle(id) => {
                                if apply_toggle(&mut st.config, id) {
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                    deferred = DeferredUiAction::EmitConfig {
                                        config: st.config.clone(),
                                        should_save: true,
                                        is_slider_drag: false,
                                        refresh_monitor_diag: false,
                                    };
                                }
                            }
                            HitTarget::SegmentOption {
                                id: SettingId::PaletteTarget,
                                index,
                            } => {
                                let next_pal = apply_palette_target_select(index);
                                if st.editing_palette != next_pal {
                                    st.editing_palette = next_pal;
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                }
                            }
                            HitTarget::SegmentOption { id, index } => {
                                if apply_segment_select(&mut st.config, id, index) {
                                    if id == SettingId::ThemeMode {
                                        st.editing_palette = editing_palette_for_theme_mode(
                                            st.config.appearance.theme_mode,
                                            st.system_is_dark,
                                        );
                                        let eff_dark = st
                                            .config
                                            .appearance
                                            .is_dark_effective(st.system_is_dark);
                                        if st.applied_titlebar_dark != Some(eff_dark) {
                                            st.applied_titlebar_dark = Some(eff_dark);
                                            titlebar_dark_update = Some(eff_dark);
                                        }
                                    }
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                    deferred = DeferredUiAction::EmitConfig {
                                        config: st.config.clone(),
                                        should_save: true,
                                        is_slider_drag: false,
                                        refresh_monitor_diag: false,
                                    };
                                }
                            }
                            HitTarget::StepperPrev(id) => {
                                if apply_stepper_delta(&mut st.config, id, -1) {
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                    deferred = DeferredUiAction::EmitConfig {
                                        config: st.config.clone(),
                                        should_save: true,
                                        is_slider_drag: false,
                                        refresh_monitor_diag: id == SettingId::MonitorTempSource,
                                    };
                                }
                            }
                            HitTarget::StepperNext(id) => {
                                if apply_stepper_delta(&mut st.config, id, 1) {
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                    deferred = DeferredUiAction::EmitConfig {
                                        config: st.config.clone(),
                                        should_save: true,
                                        is_slider_drag: false,
                                        refresh_monitor_diag: id == SettingId::MonitorTempSource,
                                    };
                                }
                            }
                            HitTarget::SliderMinus {
                                id,
                                current,
                                min,
                                max,
                                step,
                            } => {
                                let next = snap_and_clamp_slider(current - step, min, max, step);
                                let edit_pal = st.editing_palette;
                                if apply_slider_value(&mut st.config, id, next, edit_pal) {
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                    deferred = DeferredUiAction::EmitConfig {
                                        config: st.config.clone(),
                                        should_save: true,
                                        is_slider_drag: false,
                                        refresh_monitor_diag: false,
                                    };
                                }
                            }
                            HitTarget::SliderPlus {
                                id,
                                current,
                                min,
                                max,
                                step,
                            } => {
                                let next = snap_and_clamp_slider(current + step, min, max, step);
                                let edit_pal = st.editing_palette;
                                if apply_slider_value(&mut st.config, id, next, edit_pal) {
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                    deferred = DeferredUiAction::EmitConfig {
                                        config: st.config.clone(),
                                        should_save: true,
                                        is_slider_drag: false,
                                        refresh_monitor_diag: false,
                                    };
                                }
                            }
                            HitTarget::SliderTrack {
                                id,
                                track_left,
                                track_right,
                                min,
                                max,
                                step,
                            } => {
                                st.active_drag = Some(SliderDragState {
                                    id,
                                    track_left,
                                    track_right,
                                    min,
                                    max,
                                    step,
                                });
                                start_capture = true;
                                let new_val = slider_value_from_x(
                                    x_dip,
                                    track_left,
                                    track_right,
                                    min,
                                    max,
                                    step,
                                );
                                let edit_pal = st.editing_palette;
                                if apply_slider_value(&mut st.config, id, new_val, edit_pal) {
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                    st.pending_debounced_save = true;
                                    st.last_live_emit = Some(Instant::now());
                                    let _ = SetTimer(
                                        Some(hwnd),
                                        TIMER_SAVE_DEBOUNCE,
                                        SAVE_DEBOUNCE_MS,
                                        None,
                                    );
                                    deferred = DeferredUiAction::EmitConfig {
                                        config: st.config.clone(),
                                        should_save: false,
                                        is_slider_drag: true,
                                        refresh_monitor_diag: false,
                                    };
                                }
                            }
                            HitTarget::ColorSwatch { id, preset_idx } => {
                                let edit_pal = st.editing_palette;
                                if apply_color_preset(&mut st.config, id, preset_idx, edit_pal) {
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                    deferred = DeferredUiAction::EmitConfig {
                                        config: st.config.clone(),
                                        should_save: true,
                                        is_slider_drag: false,
                                        refresh_monitor_diag: false,
                                    };
                                }
                            }
                            HitTarget::OrderMoveLeft { id, index } => {
                                if apply_order_move(&mut st.config, id, index, -1) {
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                    deferred = DeferredUiAction::EmitConfig {
                                        config: st.config.clone(),
                                        should_save: true,
                                        is_slider_drag: false,
                                        refresh_monitor_diag: false,
                                    };
                                }
                            }
                            HitTarget::OrderMoveRight { id, index } => {
                                if apply_order_move(&mut st.config, id, index, 1) {
                                    st.rebuild_content();
                                    let _ = InvalidateRect(Some(hwnd), None, false);
                                    deferred = DeferredUiAction::EmitConfig {
                                        config: st.config.clone(),
                                        should_save: true,
                                        is_slider_drag: false,
                                        refresh_monitor_diag: false,
                                    };
                                }
                            }
                            HitTarget::ActionButton(SettingId::MonitorRefreshDiagnostics) => {
                                deferred = DeferredUiAction::RefreshMonitorDiagnostics {
                                    temp_source: st.config.monitor.temp_source,
                                };
                            }
                            HitTarget::ActionButton(SettingId::OpenConfigFile) => {
                                deferred = DeferredUiAction::OpenPath(st.config_path.clone());
                            }
                            HitTarget::ActionButton(SettingId::OpenLogFile) => {
                                let lp = log_file_path();
                                let open_target = if lp.is_file() {
                                    lp
                                } else {
                                    lp.parent()
                                        .map(Path::to_path_buf)
                                        .unwrap_or_else(|| lp.clone())
                                };
                                deferred = DeferredUiAction::OpenPath(open_target);
                            }
                            HitTarget::ActionButton(SettingId::ResetDefaults) => {
                                match st.reset_confirm.click(Instant::now()) {
                                    ResetClickOutcome::Armed => {
                                        let _ = SetTimer(
                                            Some(hwnd),
                                            TIMER_RESET_CONFIRM,
                                            RESET_CONFIRM_TIMEOUT_MS as u32,
                                            None,
                                        );
                                        st.rebuild_content();
                                        let _ = InvalidateRect(Some(hwnd), None, false);
                                    }
                                    ResetClickOutcome::Confirmed => {
                                        let _ = KillTimer(Some(hwnd), TIMER_RESET_CONFIRM);
                                        let mut fresh = AuraConfig::default();
                                        fresh.general.autostart = st.sys_snapshot.autostart.enabled;
                                        fresh.validate();
                                        st.config = fresh.clone();
                                        st.editing_palette = editing_palette_for_theme_mode(
                                            st.config.appearance.theme_mode,
                                            st.system_is_dark,
                                        );
                                        let eff_dark = st
                                            .config
                                            .appearance
                                            .is_dark_effective(st.system_is_dark);
                                        if st.applied_titlebar_dark != Some(eff_dark) {
                                            st.applied_titlebar_dark = Some(eff_dark);
                                            titlebar_dark_update = Some(eff_dark);
                                        }
                                        st.rebuild_content();
                                        let _ = InvalidateRect(Some(hwnd), None, false);
                                        deferred = DeferredUiAction::EmitConfig {
                                            config: fresh,
                                            should_save: true,
                                            is_slider_drag: false,
                                            refresh_monitor_diag: false,
                                        };
                                    }
                                }
                            }
                            HitTarget::ActionButton(_) => {}
                        }
                    }
                }
            }

            if start_capture {
                let _ = SetCapture(hwnd);
            }

            if let Some(is_dark) = titlebar_dark_update {
                apply_titlebar_theme_and_rounding(hwnd, is_dark);
            }

            // Execute side-effectful actions strictly OUTSIDE any RefCell borrow.
            match deferred {
                DeferredUiAction::None => {}
                DeferredUiAction::EmitConfig {
                    config,
                    should_save,
                    is_slider_drag,
                    refresh_monitor_diag,
                } => {
                    let temp_source = config.monitor.temp_source;
                    enqueue_settings_update(coordinator_hwnd, config, should_save, is_slider_drag);
                    if refresh_monitor_diag {
                        let diag = probe_monitor_diagnostics(temp_source);
                        if let Some(cell) = ptr.as_ref() {
                            if let Ok(mut st) = cell.try_borrow_mut() {
                                st.monitor_diag = diag;
                                st.rebuild_content();
                                let _ = InvalidateRect(Some(hwnd), None, false);
                            }
                        }
                    }
                }
                DeferredUiAction::RefreshMonitorDiagnostics { temp_source } => {
                    let diag = probe_monitor_diagnostics(temp_source);
                    if let Some(cell) = ptr.as_ref() {
                        if let Ok(mut st) = cell.try_borrow_mut() {
                            st.monitor_diag = diag;
                            st.rebuild_content();
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
                DeferredUiAction::ToggleAutostart => {
                    let current = get_autostart_status();
                    let res = if current.enabled {
                        disable_autostart()
                    } else {
                        enable_autostart_preferred().map(|_| ())
                    };
                    if let Err(err) = res {
                        warn!(error = %err, "Failed to toggle AuraBar autostart from Settings UI");
                    }
                    let updated_status = get_autostart_status();
                    let mut cfg_to_emit = None;
                    if let Some(cell) = ptr.as_ref() {
                        if let Ok(mut st) = cell.try_borrow_mut() {
                            st.sys_snapshot.autostart = updated_status.clone();
                            if st.config.general.autostart != updated_status.enabled {
                                st.config.general.autostart = updated_status.enabled;
                                cfg_to_emit = Some(st.config.clone());
                            }
                            st.rebuild_content();
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                    if let Some(cfg) = cfg_to_emit {
                        enqueue_settings_update(coordinator_hwnd, cfg, true, false);
                    }
                }
                DeferredUiAction::OpenPath(path) => {
                    open_path_in_shell(&path);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            let mut final_emit: Option<(HWND, AuraConfig)> = None;
            let mut should_release_capture = false;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if st.active_drag.take().is_some() {
                        should_release_capture = msg == WM_LBUTTONUP && GetCapture() == hwnd;
                        let _ = KillTimer(Some(hwnd), TIMER_SAVE_DEBOUNCE);
                        if st.pending_debounced_save {
                            st.pending_debounced_save = false;
                            final_emit = Some((st.coordinator_hwnd, st.config.clone()));
                        }
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            }
            if should_release_capture {
                let _ = ReleaseCapture();
            }
            if let Some((coord, cfg)) = final_emit {
                enqueue_settings_update(coord, cfg, true, false);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let timer_id = wparam.0;
            let mut debounced_emit: Option<(HWND, AuraConfig)> = None;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if timer_id == TIMER_SAVE_DEBOUNCE {
                        let _ = KillTimer(Some(hwnd), TIMER_SAVE_DEBOUNCE);
                        if st.pending_debounced_save {
                            st.pending_debounced_save = false;
                            debounced_emit = Some((st.coordinator_hwnd, st.config.clone()));
                        }
                    } else if timer_id == TIMER_RESET_CONFIRM {
                        let _ = KillTimer(Some(hwnd), TIMER_RESET_CONFIRM);
                        if st.reset_confirm.expire_if_needed(Instant::now()) {
                            st.rebuild_content();
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
            }
            if let Some((coord, cfg)) = debounced_emit {
                enqueue_settings_update(coord, cfg, true, false);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            info!(
                hwnd = format_args!("0x{:X}", hwnd.0 as usize),
                reason = "WM_CLOSE",
                "Closing native AuraBar Settings window"
            );
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            info!(
                hwnd = format_args!("0x{:X}", hwnd.0 as usize),
                "Destroyed native AuraBar Settings window (WM_DESTROY)"
            );
            let _ = KillTimer(Some(hwnd), TIMER_SAVE_DEBOUNCE);
            let _ = KillTimer(Some(hwnd), TIMER_RESET_CONFIRM);
            ACTIVE_SETTINGS_HWND.with(|c| {
                if c.get() == hwnd.0 as isize {
                    c.set(0);
                }
            });
            let mut flush_emit: Option<(HWND, AuraConfig)> = None;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if st.pending_debounced_save {
                        st.pending_debounced_save = false;
                        flush_emit = Some((st.coordinator_hwnd, st.config.clone()));
                    }
                    // Release Direct2D / DirectWrite resources before HWND teardown finishes.
                    st.drop_d2d_resources();
                }
            }
            if let Some((coord, cfg)) = flush_emit {
                enqueue_settings_update(coord, cfg, true, false);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            ACTIVE_SETTINGS_HWND.with(|c| {
                if c.get() == hwnd.0 as isize {
                    c.set(0);
                }
            });
            let raw =
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut RefCell<SettingsWindowState>;
            if !raw.is_null() {
                let boxed = Box::from_raw(raw);
                if let Ok(mut st) = boxed.try_borrow_mut() {
                    st.drop_d2d_resources();
                }
                drop(boxed);
                debug!("Unloaded AuraBar Settings window Direct2D/DirectWrite resources");
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        BackdropMode, CombineMode, MonitorLayoutStyle, MonitorMetricGroup, MonitorTempSource,
        MonitorWindowFilter, OverflowStyle, PowerAction, RamDisplayMode, SizePreset,
    };
    use crate::monitor::gpu::GpuBackendKind;
    use crate::monitor::temp_bridge::TempBridgeStatus;
    use crate::win32::autostart::AutostartStatus;

    fn sample_sys() -> SystemDiagnosticsSnapshot {
        SystemDiagnosticsSnapshot {
            autostart: AutostartStatus {
                enabled: false,
                command: None,
                points_to_installed_uiaccess: false,
            },
            uiaccess_enabled: false,
            config_path_display: r"C:\Users\Test\AppData\Roaming\AuraBar\config.toml".to_string(),
            log_path_display: r"C:\Users\Test\AppData\Roaming\AuraBar\aurabar.log".to_string(),
            version: env!("CARGO_PKG_VERSION"),
        }
    }

    fn sample_monitor_diag() -> MonitorDiagnosticsSnapshot {
        MonitorDiagnosticsSnapshot {
            probed: true,
            gpu_backend: GpuBackendKind::Nvml,
            gpu_name: Some("NVIDIA GeForce RTX 4070".to_string()),
            temp_bridge_status: TempBridgeStatus::None,
            cpu_temp_c: None,
            hwinfo_alive: false,
            afterburner_alive: false,
            rtss_alive: false,
        }
    }

    fn active_section_for_test() -> Option<SettingsSection> {
        let raw = ACTIVE_SETTINGS_HWND.with(Cell::get);
        if raw == 0 {
            return None;
        }
        let hwnd = HWND(raw as *mut _);
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
            as *const RefCell<SettingsWindowState>;
        unsafe { ptr.as_ref() }
            .and_then(|cell| cell.try_borrow().ok())
            .map(|st| st.active_section)
    }

    #[test]
    fn settings_window_is_marked_available() {
        assert!(is_settings_available());
    }

    #[test]
    fn layout_and_hit_test_cover_navigation_scroll_and_controls() {
        let cfg = AuraConfig::default();
        let sys = sample_sys();
        let mdiag = sample_monitor_diag();
        let items = build_section_items(
            SettingsSection::Taskbar,
            &cfg,
            EditingPalette::Dark,
            true,
            &sys,
            &mdiag,
            false,
        );
        let lay = compute_settings_layout(
            SETTINGS_CLIENT_WIDTH_DIP,
            SETTINGS_CLIENT_HEIGHT_DIP,
            &items,
        );

        // Sidebar navigation hits all 6 sections (including Monitor).
        assert_eq!(lay.nav_items.len(), 6);
        assert_eq!(lay.nav_items[3].section, SettingsSection::Monitor);
        for nav in &lay.nav_items {
            let cx = (nav.rect.left + nav.rect.right) * 0.5;
            let cy = (nav.rect.top + nav.rect.bottom) * 0.5;
            assert_eq!(
                lay.hit_test(&items, 0.0, cx, cy),
                Some(HitTarget::NavSection(nav.section))
            );
        }

        // Taskbar section overflows the 560 DIP viewport -> scrollable.
        assert!(lay.max_scroll_dip() > 0.0);
        let scrolled = apply_wheel_scroll(0.0, -2.0, lay.content_height_dip, lay.viewport_height_dip());
        assert!(scrolled > 0.0 && scrolled <= lay.max_scroll_dip());
        assert_eq!(
            apply_wheel_scroll(0.0, 5.0, lay.content_height_dip, lay.viewport_height_dip()),
            0.0
        );

        // Hit-test Segmented (SizePreset, ThemeMode, PaletteTarget), Slider (TintOpacity), Toggle (ShowBorder), ColorSwatch.
        let mut saw_segmented = false;
        let mut saw_theme_mode = false;
        let mut saw_palette_target = false;
        let mut saw_slider = false;
        let mut saw_toggle = false;
        let mut saw_swatch = false;

        for placed in &lay.placed_items {
            let Some(ContentItem::SettingCard { id, .. }) = items.get(placed.index) else {
                continue;
            };
            // Scroll so this card sits cleanly near the top of the viewport.
            let scroll = clamp_scroll_offset(
                (placed.rect.top - 16.0).max(0.0),
                lay.content_height_dip,
                lay.viewport_height_dip(),
            );
            let dy = lay.viewport_rect.top - scroll;

            match (&placed.control_layout, *id) {
                (Some(ControlLayout::Segmented { segments, .. }), SettingId::SizePreset) => {
                    let s2 = segments[2].offset_y(dy);
                    let hit = lay.hit_test(
                        &items,
                        scroll,
                        (s2.left + s2.right) * 0.5,
                        (s2.top + s2.bottom) * 0.5,
                    );
                    assert_eq!(
                        hit,
                        Some(HitTarget::SegmentOption {
                            id: SettingId::SizePreset,
                            index: 2
                        })
                    );
                    saw_segmented = true;
                }
                (Some(ControlLayout::Segmented { frame, segments }), SettingId::ThemeMode) => {
                    assert_eq!(segments.len(), 3);
                    assert!(
                        frame.left - placed.text_rect.right >= layout::CARD_TEXT_CONTROL_GAP_DIP - 1e-4,
                        "expected >= 16 DIP gap between ThemeMode label and segmented control"
                    );
                    for idx in 0..3 {
                        let s = segments[idx].offset_y(dy);
                        assert_eq!(
                            lay.hit_test(&items, scroll, (s.left + s.right) * 0.5, (s.top + s.bottom) * 0.5),
                            Some(HitTarget::SegmentOption {
                                id: SettingId::ThemeMode,
                                index: idx,
                            })
                        );
                    }
                    saw_theme_mode = true;
                }
                (Some(ControlLayout::Segmented { frame, segments }), SettingId::PaletteTarget) => {
                    assert_eq!(segments.len(), 2);
                    assert!(
                        frame.left - placed.text_rect.right >= layout::CARD_TEXT_CONTROL_GAP_DIP - 1e-4,
                        "expected >= 16 DIP gap between PaletteTarget label and segmented control"
                    );
                    for idx in 0..2 {
                        let s = segments[idx].offset_y(dy);
                        assert_eq!(
                            lay.hit_test(&items, scroll, (s.left + s.right) * 0.5, (s.top + s.bottom) * 0.5),
                            Some(HitTarget::SegmentOption {
                                id: SettingId::PaletteTarget,
                                index: idx,
                            })
                        );
                    }
                    saw_palette_target = true;
                }
                (
                    Some(ControlLayout::Slider {
                        minus_btn,
                        track_rect,
                        plus_btn,
                        ..
                    }),
                    SettingId::TintOpacity,
                ) => {
                    let mb = minus_btn.offset_y(dy);
                    let pb = plus_btn.offset_y(dy);
                    let tr = track_rect.offset_y(dy);
                    assert!(matches!(
                        lay.hit_test(&items, scroll, (mb.left + mb.right) * 0.5, (mb.top + mb.bottom) * 0.5),
                        Some(HitTarget::SliderMinus { id: SettingId::TintOpacity, .. })
                    ));
                    assert!(matches!(
                        lay.hit_test(&items, scroll, (pb.left + pb.right) * 0.5, (pb.top + pb.bottom) * 0.5),
                        Some(HitTarget::SliderPlus { id: SettingId::TintOpacity, .. })
                    ));
                    assert!(matches!(
                        lay.hit_test(&items, scroll, (tr.left + tr.right) * 0.5, (tr.top + tr.bottom) * 0.5),
                        Some(HitTarget::SliderTrack { id: SettingId::TintOpacity, .. })
                    ));
                    saw_slider = true;
                }
                (Some(ControlLayout::Toggle { track }), SettingId::ShowBorder) => {
                    let t = track.offset_y(dy);
                    assert_eq!(
                        lay.hit_test(&items, scroll, (t.left + t.right) * 0.5, (t.top + t.bottom) * 0.5),
                        Some(HitTarget::Toggle(SettingId::ShowBorder))
                    );
                    saw_toggle = true;
                }
                (Some(ControlLayout::ColorPicker { swatches, .. }), SettingId::AccentColor) => {
                    let sw = swatches[3].offset_y(dy);
                    assert_eq!(
                        lay.hit_test(&items, scroll, (sw.left + sw.right) * 0.5, (sw.top + sw.bottom) * 0.5),
                        Some(HitTarget::ColorSwatch {
                            id: SettingId::AccentColor,
                            preset_idx: 3
                        })
                    );
                    saw_swatch = true;
                }
                _ => {}
            }
        }
        assert!(
            saw_segmented
                && saw_theme_mode
                && saw_palette_target
                && saw_slider
                && saw_toggle
                && saw_swatch
        );
    }

    #[test]
    fn start_menu_stepper_hit_test_and_disabled_stage4a_toggles() {
        let cfg = AuraConfig::default();
        let sys = sample_sys();
        let mdiag = sample_monitor_diag();
        let items = build_section_items(
            SettingsSection::StartMenu,
            &cfg,
            EditingPalette::Dark,
            true,
            &sys,
            &mdiag,
            false,
        );
        let lay = compute_settings_layout(
            SETTINGS_CLIENT_WIDTH_DIP,
            SETTINGS_CLIENT_HEIGHT_DIP,
            &items,
        );

        let mut checked_disabled = 0;
        let mut checked_stepper = false;
        for placed in &lay.placed_items {
            let Some(ContentItem::SettingCard { id, enabled, .. }) = items.get(placed.index) else {
                continue;
            };
            let scroll = clamp_scroll_offset(
                (placed.rect.top - 16.0).max(0.0),
                lay.content_height_dip,
                lay.viewport_height_dip(),
            );
            let dy = lay.viewport_rect.top - scroll;

            if matches!(
                id,
                SettingId::StartMenuEnabled | SettingId::StartMenuInterceptWinKey
            ) {
                assert!(!enabled);
                if let Some(ControlLayout::Toggle { track }) = &placed.control_layout {
                    let t = track.offset_y(dy);
                    // Disabled Stage 4A toggles must never produce a HitTarget.
                    assert_eq!(
                        lay.hit_test(&items, scroll, (t.left + t.right) * 0.5, (t.top + t.bottom) * 0.5),
                        None
                    );
                    checked_disabled += 1;
                }
            } else if *id == SettingId::StartMenuPowerDefaultAction {
                if let Some(ControlLayout::Stepper {
                    prev_btn, next_btn, ..
                }) = &placed.control_layout
                {
                    let pb = prev_btn.offset_y(dy);
                    let nb = next_btn.offset_y(dy);
                    assert_eq!(
                        lay.hit_test(&items, scroll, (pb.left + pb.right) * 0.5, (pb.top + pb.bottom) * 0.5),
                        Some(HitTarget::StepperPrev(SettingId::StartMenuPowerDefaultAction))
                    );
                    assert_eq!(
                        lay.hit_test(&items, scroll, (nb.left + nb.right) * 0.5, (nb.top + nb.bottom) * 0.5),
                        Some(HitTarget::StepperNext(SettingId::StartMenuPowerDefaultAction))
                    );
                    checked_stepper = true;
                }
            }
        }
        assert_eq!(checked_disabled, 2);
        assert!(checked_stepper);
    }

    #[test]
    fn slider_value_clamping_and_monitor_centering_on_negative_display2() {
        assert_eq!(slider_value_from_x(0.0, 100.0, 200.0, 0.0, 100.0, 2.0), 0.0);
        assert_eq!(slider_value_from_x(500.0, 100.0, 200.0, 0.0, 100.0, 2.0), 100.0);
        assert_eq!(slider_value_from_x(150.0, 100.0, 200.0, 0.0, 100.0, 2.0), 50.0);
        assert_eq!(slider_value_from_x(151.0, 100.0, 200.0, 0.0, 100.0, 5.0), 50.0);
        assert_eq!(snap_and_clamp_slider(f32::NAN, 12.0, 28.0, 1.0), 12.0);

        // Negative-X secondary monitor (DISPLAY2: -1920..0 x 0..1080).
        let display2 = RectPx::new(-1920, 0, 0, 1080);
        let centered = compute_centered_window_rect(display2, 760, 560);
        assert_eq!(centered.width(), 760);
        assert_eq!(centered.height(), 560);
        assert_eq!(centered.left, -1920 + (1920 - 760) / 2);
        assert_eq!(centered.top, (1080 - 560) / 2);
        assert!(centered.left >= display2.left && centered.right <= display2.right);
    }

    #[test]
    fn reset_confirmation_requires_second_click_within_timeout() {
        let mut rc = ResetConfirmState::new();
        let t0 = Instant::now();
        assert!(!rc.is_armed(t0));

        // First click arms.
        assert_eq!(rc.click(t0), ResetClickOutcome::Armed);
        assert!(rc.is_armed(t0 + Duration::from_millis(1500)));

        // Timeout expires confirmation back to idle.
        let after_timeout = t0 + Duration::from_millis(RESET_CONFIRM_TIMEOUT_MS + 10);
        assert!(!rc.is_armed(after_timeout));
        assert!(rc.expire_if_needed(after_timeout));
        assert!(!rc.expire_if_needed(after_timeout));

        // Clicking again after timeout re-arms rather than confirming immediately.
        assert_eq!(rc.click(after_timeout), ResetClickOutcome::Armed);
        // Second click within 4 seconds confirms and disarms.
        let t_confirm = after_timeout + Duration::from_millis(2000);
        assert_eq!(rc.click(t_confirm), ResetClickOutcome::Confirmed);
        assert!(!rc.is_armed(t_confirm));
    }

    #[test]
    fn config_mutations_apply_correctly_and_pass_validation() {
        let mut cfg = AuraConfig::default();

        // Taskbar & Appearance mutations.
        assert!(apply_segment_select(&mut cfg, SettingId::SizePreset, 2));
        assert_eq!(cfg.taskbar.size_preset, SizePreset::L);

        assert!(apply_segment_select(&mut cfg, SettingId::BackdropMode, 2));
        assert_eq!(cfg.appearance.backdrop, BackdropMode::Mica);

        assert!(apply_slider_value(
            &mut cfg,
            SettingId::TintOpacity,
            84.0,
            EditingPalette::Dark
        ));
        assert!((cfg.appearance.dark.opacity - 0.84).abs() < 1e-5);

        assert!(apply_color_preset(
            &mut cfg,
            SettingId::TintColor,
            1,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.appearance.dark.background_color, "#141418");

        assert!(apply_color_preset(
            &mut cfg,
            SettingId::AccentColor,
            2,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.appearance.dark.accent_color, "#34D399");

        // Light palette must remain completely untouched while editing dark.
        assert_eq!(
            cfg.appearance.light,
            crate::config::ThemePaletteConfig::default_light()
        );

        assert!(apply_segment_select(&mut cfg, SettingId::PrimaryCombineMode, 2));
        assert_eq!(cfg.taskbar.primary_combine_mode, CombineMode::Always);

        assert!(apply_segment_select(&mut cfg, SettingId::MonitorWindowFilter, 1));
        assert_eq!(cfg.taskbar.secondary_monitor_filter, MonitorWindowFilter::AllMonitors);

        assert!(apply_slider_value(
            &mut cfg,
            SettingId::JumpListMaxItems,
            20.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.taskbar.jump_list_max_items, 20);

        // Shyness mutations.
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::ShowDelayMs,
            240.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.shyness.show_delay_ms, 240);
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::HideDelayMs,
            500.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.shyness.hide_delay_ms, 500);
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::AnimationMs,
            220.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.shyness.animation_ms, 220);

        // Tray mutations (including icon/tile size coupling enforced by AuraConfig::validate).
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::TrayMaxPinnedIcons,
            12.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.tray.max_pinned_icons, 12);
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::TrayVolumeWheelStep,
            5.0,
            EditingPalette::Dark
        ));
        assert!((cfg.tray.volume_wheel_step - 0.05).abs() < 1e-5);
        assert!(apply_toggle(&mut cfg, SettingId::TrayClockShowSeconds));
        assert!(cfg.tray.clock_show_seconds);
        assert!(apply_segment_select(&mut cfg, SettingId::TrayOverflowStyle, 1));
        assert_eq!(cfg.tray.overflow_style, OverflowStyle::List);
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::TrayOverflowIconSizeDip,
            26.0,
            EditingPalette::Dark
        ));
        assert!(cfg.tray.overflow_tile_size_dip >= cfg.tray.overflow_icon_size_dip + 8.0);

        // Start menu pre-settings & disabled Stage 4A guards.
        assert!(!apply_toggle(&mut cfg, SettingId::StartMenuEnabled));
        assert!(!cfg.start_menu.enabled);
        assert!(!apply_toggle(&mut cfg, SettingId::StartMenuInterceptWinKey));
        assert!(!cfg.start_menu.intercept_win_key);
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::StartMenuPinnedLimit,
            16.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.start_menu.pinned_limit, 16);
        assert!(apply_stepper_delta(&mut cfg, SettingId::StartMenuPowerDefaultAction, 1));
        assert_eq!(cfg.start_menu.power_default_action, PowerAction::Restart);
        assert!(apply_stepper_delta(&mut cfg, SettingId::StartMenuPowerDefaultAction, -1));
        assert_eq!(cfg.start_menu.power_default_action, PowerAction::Shutdown);

        // Resulting config must roundtrip cleanly through TOML and validate identically.
        let mut validated = cfg.clone();
        validated.validate();
        assert_eq!(cfg, validated);
        let serialized = toml::to_string_pretty(&cfg).expect("serialize mutated config");
        let reparsed = AuraConfig::load_from_str(&serialized).expect("reparse mutated config");
        assert_eq!(cfg, reparsed);
    }

    #[test]
    fn system_section_actions_armed_reset_label_and_conditional_disabling() {
        let mut cfg = AuraConfig::default();
        let sys = sample_sys();
        let mdiag = sample_monitor_diag();

        // System section: idle vs armed reset button and action hit-testing.
        let idle_items = build_section_items(
            SettingsSection::System,
            &cfg,
            EditingPalette::Dark,
            true,
            &sys,
            &mdiag,
            false,
        );
        let armed_items = build_section_items(
            SettingsSection::System,
            &cfg,
            EditingPalette::Dark,
            true,
            &sys,
            &mdiag,
            true,
        );
        let armed_lay = compute_settings_layout(
            SETTINGS_CLIENT_WIDTH_DIP,
            SETTINGS_CLIENT_HEIGHT_DIP,
            &armed_items,
        );

        let mut saw_autostart = false;
        let mut saw_open_cfg = false;
        let mut saw_open_log = false;
        let mut saw_reset_armed = false;
        let mut saw_diag = false;

        for placed in &armed_lay.placed_items {
            let scroll = clamp_scroll_offset(
                (placed.rect.top - 16.0).max(0.0),
                armed_lay.content_height_dip,
                armed_lay.viewport_height_dip(),
            );
            let dy = armed_lay.viewport_rect.top - scroll;
            match armed_items.get(placed.index) {
                Some(ContentItem::SettingCard {
                    id: SettingId::AutostartToggle,
                    ..
                }) => {
                    if let Some(ControlLayout::Toggle { track }) = &placed.control_layout {
                        let t = track.offset_y(dy);
                        assert_eq!(
                            armed_lay.hit_test(&armed_items, scroll, (t.left + t.right) * 0.5, (t.top + t.bottom) * 0.5),
                            Some(HitTarget::Toggle(SettingId::AutostartToggle))
                        );
                        saw_autostart = true;
                    }
                }
                Some(ContentItem::SettingCard {
                    id: SettingId::OpenConfigFile,
                    ..
                }) => {
                    if let Some(ControlLayout::ActionButton { button }) = &placed.control_layout {
                        let b = button.offset_y(dy);
                        assert_eq!(
                            armed_lay.hit_test(&armed_items, scroll, (b.left + b.right) * 0.5, (b.top + b.bottom) * 0.5),
                            Some(HitTarget::ActionButton(SettingId::OpenConfigFile))
                        );
                        saw_open_cfg = true;
                    }
                }
                Some(ContentItem::SettingCard {
                    id: SettingId::OpenLogFile,
                    ..
                }) => {
                    if let Some(ControlLayout::ActionButton { button }) = &placed.control_layout {
                        let b = button.offset_y(dy);
                        assert_eq!(
                            armed_lay.hit_test(&armed_items, scroll, (b.left + b.right) * 0.5, (b.top + b.bottom) * 0.5),
                            Some(HitTarget::ActionButton(SettingId::OpenLogFile))
                        );
                        saw_open_log = true;
                    }
                }
                Some(ContentItem::SettingCard {
                    id: SettingId::ResetDefaults,
                    control:
                        ControlKind::ActionButton {
                            button_label,
                            danger: true,
                            armed: true,
                        },
                    ..
                }) => {
                    assert_eq!(button_label, "Нажмите ещё раз для сброса");
                    if let Some(ControlLayout::ActionButton { button }) = &placed.control_layout {
                        let b = button.offset_y(dy);
                        assert_eq!(
                            armed_lay.hit_test(&armed_items, scroll, (b.left + b.right) * 0.5, (b.top + b.bottom) * 0.5),
                            Some(HitTarget::ActionButton(SettingId::ResetDefaults))
                        );
                        saw_reset_armed = true;
                    }
                }
                Some(ContentItem::DiagnosticsCard { rows, .. }) => {
                    assert!(rows.iter().any(|(_, v)| v.contains(env!("CARGO_PKG_VERSION"))));
                    assert!(rows.iter().any(|(_, v)| v.contains("Ctrl + Alt + Shift + Backspace")));
                    saw_diag = true;
                }
                _ => {}
            }
        }
        assert!(saw_autostart && saw_open_cfg && saw_open_log && saw_reset_armed && saw_diag);
        assert!(idle_items.iter().any(|it| matches!(
            it,
            ContentItem::SettingCard {
                id: SettingId::ResetDefaults,
                control: ControlKind::ActionButton { armed: false, .. },
                ..
            }
        )));

        // Disabling shyness disables its dependent timing sliders.
        cfg.shyness.enabled = false;
        let shy_items = build_section_items(
            SettingsSection::Shyness,
            &cfg,
            EditingPalette::Dark,
            true,
            &sys,
            &mdiag,
            false,
        );
        assert!(shy_items.iter().any(|it| matches!(
            it,
            ContentItem::SettingCard {
                id: SettingId::ShowDelayMs,
                enabled: false,
                ..
            }
        )));
    }

    #[test]
    fn settings_window_styles_are_top_level_appwindow_without_topmost_or_toolwindow() {
        use windows::Win32::UI::WindowsAndMessaging::{
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        };

        assert_eq!(
            SETTINGS_WINDOW_STYLE.0,
            WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0
        );
        assert_ne!(SETTINGS_WINDOW_EX_STYLE.0 & WS_EX_APPWINDOW.0, 0);
        assert_eq!(SETTINGS_WINDOW_EX_STYLE.0 & WS_EX_TOPMOST.0, 0);
        assert_eq!(SETTINGS_WINDOW_EX_STYLE.0 & WS_EX_TOOLWINDOW.0, 0);
        assert_eq!(SETTINGS_WINDOW_EX_STYLE.0 & WS_EX_NOACTIVATE.0, 0);
    }

    #[test]
    fn settings_window_survives_open_and_sync_until_guard_drop() {
        use windows::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
        };

        struct ComTestGuard(bool);
        impl Drop for ComTestGuard {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }

        let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
        let _com = ComTestGuard(com_ok);
        let render_ctx = Rc::new(RenderContext::new().expect("create RenderContext for test"));

        // Ensure clean initial state.
        close_settings_window("test_pre_cleanup");
        assert!(!is_settings_window_open());

        // Hold the coordinator-level shutdown guard while opening and syncing via free functions.
        let guard = SettingsUi::new();
        let cfg = AuraConfig::default();
        let cfg_path = PathBuf::from(r"C:\Temp\aurabar_test_config.toml");

        open_or_focus_settings_window_impl(
            HWND::default(),
            Rc::clone(&render_ctx),
            cfg.clone(),
            true,
            cfg_path.clone(),
            None,
            None,
            false,
        );
        assert!(
            is_settings_window_open(),
            "settings window must remain alive after open_or_focus_settings_window returns"
        );
        assert_eq!(active_section_for_test(), Some(SettingsSection::Taskbar));
        let first_hwnd = ACTIVE_SETTINGS_HWND.with(Cell::get);
        assert_ne!(first_hwnd, 0);

        // External config sync must NOT destroy or replace the active HWND.
        let mut updated = cfg.clone();
        updated.appearance.dark.opacity = 0.55;
        sync_external_config_to_settings_window(&updated);
        assert!(is_settings_window_open());
        assert_eq!(ACTIVE_SETTINGS_HWND.with(Cell::get), first_hwnd);

        // Single-instance check with targeted section: re-opening reuses the exact same HWND
        // and switches active section directly to SettingsSection::Monitor.
        open_or_focus_settings_window_impl(
            HWND::default(),
            Rc::clone(&render_ctx),
            updated.clone(),
            true,
            cfg_path.clone(),
            None,
            Some(SettingsSection::Monitor),
            false,
        );
        assert!(is_settings_window_open());
        assert_eq!(ACTIVE_SETTINGS_HWND.with(Cell::get), first_hwnd);
        assert_eq!(active_section_for_test(), Some(SettingsSection::Monitor));

        // Re-opening with None keeps the current section without changing HWND.
        open_or_focus_settings_window_impl(
            HWND::default(),
            Rc::clone(&render_ctx),
            updated.clone(),
            true,
            cfg_path.clone(),
            None,
            None,
            false,
        );
        assert_eq!(ACTIVE_SETTINGS_HWND.with(Cell::get), first_hwnd);
        assert_eq!(active_section_for_test(), Some(SettingsSection::Monitor));

        // Dropping the coordinator shutdown guard cleanly destroys the window and clears state.
        drop(guard);
        assert!(!is_settings_window_open());
        assert_eq!(ACTIVE_SETTINGS_HWND.with(Cell::get), 0);

        // Fresh open directly targeting SettingsSection::Monitor starts on Monitor.
        let guard2 = SettingsUi::new();
        open_or_focus_settings_window_impl(
            HWND::default(),
            render_ctx,
            updated,
            true,
            cfg_path,
            None,
            Some(SettingsSection::Monitor),
            false,
        );
        assert!(is_settings_window_open());
        assert_eq!(active_section_for_test(), Some(SettingsSection::Monitor));
        drop(guard2);
        assert!(!is_settings_window_open());
    }

    #[test]
    fn corner_radius_control_adapts_to_backdrop_and_preserves_solid_radius() {
        let mut cfg = AuraConfig::default();
        let sys = sample_sys();
        let mdiag = sample_monitor_diag();

        // 1. Solid mode -> Slider 0..=24, and setting 20.0 works.
        cfg.appearance.backdrop = BackdropMode::Solid;
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::CornerRadiusDip,
            20.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.appearance.corner_radius_dip, 20.0);

        let solid_items = build_section_items(
            SettingsSection::Taskbar,
            &cfg,
            EditingPalette::Dark,
            true,
            &sys,
            &mdiag,
            false,
        );
        let solid_corner = solid_items.iter().find_map(|it| match it {
            ContentItem::SettingCard {
                id: SettingId::CornerRadiusDip,
                control,
                ..
            } => Some(control.clone()),
            _ => None,
        });
        assert!(matches!(
            solid_corner,
            Some(ControlKind::Slider {
                value,
                min,
                max,
                step,
                ..
            }) if (value - 20.0).abs() < 1e-4
                && min == 0.0
                && max == 24.0
                && step == 1.0
        ));

        // 2. Switching Solid -> DwmAcrylic preserves corner_radius_dip = 20.0 and switches to
        //    Segmented ["0 px", "4 px", "8 px"] with index 2 ("8 px") selected.
        assert!(apply_segment_select(&mut cfg, SettingId::BackdropMode, 0));
        assert_eq!(cfg.appearance.backdrop, BackdropMode::DwmAcrylic);
        assert_eq!(cfg.appearance.corner_radius_dip, 20.0);

        for backdrop in [
            BackdropMode::DwmAcrylic,
            BackdropMode::Mica,
            BackdropMode::SwcaAcrylic,
        ] {
            cfg.appearance.backdrop = backdrop;
            let blur_items = build_section_items(
                SettingsSection::Taskbar,
                &cfg,
                EditingPalette::Dark,
                true,
                &sys,
                &mdiag,
                false,
            );
            let blur_corner = blur_items.iter().find_map(|it| match it {
                ContentItem::SettingCard {
                    id: SettingId::CornerRadiusDip,
                    control,
                    ..
                } => Some(control.clone()),
                _ => None,
            });
            assert_eq!(
                blur_corner,
                Some(ControlKind::Segmented {
                    options: &["0 px", "4 px", "8 px"],
                    selected: 2,
                })
            );
        }

        // 3. Explicit click on "4 px" updates corner_radius_dip to 4.0.
        assert!(apply_segment_select(&mut cfg, SettingId::CornerRadiusDip, 1));
        assert_eq!(cfg.appearance.corner_radius_dip, 4.0);

        // 4. Layout preserves >= 12 DIP gap between subtitle text_rect and every control.
        let layout = compute_settings_layout(
            SETTINGS_CLIENT_WIDTH_DIP,
            SETTINGS_CLIENT_HEIGHT_DIP,
            &solid_items,
        );
        for placed in &layout.placed_items {
            let Some(ctrl) = &placed.control_layout else {
                continue;
            };
            let ctrl_left = match ctrl {
                ControlLayout::Toggle { track } => track.left,
                ControlLayout::Segmented { frame, .. } => frame.left,
                ControlLayout::Stepper { frame, .. } => frame.left,
                ControlLayout::Slider { value_rect, .. } => value_rect.left,
                ControlLayout::ColorPicker { hex_rect, .. } => hex_rect.left,
                ControlLayout::OrderList { .. } => continue,
                ControlLayout::ActionButton { button } => button.left,
            };
            assert!(
                ctrl_left - placed.text_rect.right >= 12.0 - 1e-4,
                "text_rect right ({}) too close to control left ({})",
                placed.text_rect.right,
                ctrl_left
            );
        }
    }

    #[test]
    fn monitor_window_filter_control_mutates_config_validates_and_fits_layout() {
        let mut cfg = AuraConfig::default();
        let sys = sample_sys();
        assert_eq!(
            cfg.taskbar.secondary_monitor_filter,
            MonitorWindowFilter::ThisMonitor
        );

        // Verify card copy, segmented options, hit-testing, and 16 DIP text-to-control gap.
        let items = build_section_items(
            SettingsSection::Taskbar,
            &cfg,
            EditingPalette::Dark,
            true,
            &sys,
            &sample_monitor_diag(),
            false,
        );
        let lay = compute_settings_layout(
            SETTINGS_CLIENT_WIDTH_DIP,
            SETTINGS_CLIENT_HEIGHT_DIP,
            &items,
        );

        let placed = lay
            .placed_items
            .iter()
            .find(|p| {
                matches!(
                    items.get(p.index),
                    Some(ContentItem::SettingCard {
                        id: SettingId::MonitorWindowFilter,
                        ..
                    })
                )
            })
            .expect("MonitorWindowFilter card must exist in Taskbar section");

        match items.get(placed.index) {
            Some(ContentItem::SettingCard {
                title,
                subtitle,
                enabled,
                control: ControlKind::Segmented { options, selected },
                ..
            }) => {
                assert_eq!(title, "Окна на мониторах");
                assert_eq!(
                    subtitle.as_deref(),
                    Some("Показывать на каждом экране только его окна или все")
                );
                assert!(*enabled);
                assert_eq!(*options, &["На этом", "На всех"]);
                assert_eq!(*selected, 0);
            }
            other => panic!("unexpected MonitorWindowFilter item: {other:?}"),
        }

        let scroll = clamp_scroll_offset(
            (placed.rect.top - 16.0).max(0.0),
            lay.content_height_dip,
            lay.viewport_height_dip(),
        );
        let dy = lay.viewport_rect.top - scroll;

        match &placed.control_layout {
            Some(ControlLayout::Segmented { frame, segments }) => {
                assert_eq!(segments.len(), 2);
                assert!(
                    frame.left - placed.text_rect.right >= layout::CARD_TEXT_CONTROL_GAP_DIP - 1e-4,
                    "expected >= 16 DIP gap between subtitle and segmented control"
                );
                assert!(
                    segments[0].width() >= 72.0 && segments[1].width() >= 72.0,
                    "each segmented option must comfortably fit compact Russian labels without clipping"
                );
                for idx in 0..2 {
                    let s = segments[idx].offset_y(dy);
                    assert_eq!(
                        lay.hit_test(
                            &items,
                            scroll,
                            (s.left + s.right) * 0.5,
                            (s.top + s.bottom) * 0.5,
                        ),
                        Some(HitTarget::SegmentOption {
                            id: SettingId::MonitorWindowFilter,
                            index: idx,
                        })
                    );
                }
            }
            other => panic!("expected Segmented control layout, got {other:?}"),
        }

        // Toggle ThisMonitor -> AllMonitors -> ThisMonitor and verify validation + TOML roundtrip.
        assert!(apply_segment_select(&mut cfg, SettingId::MonitorWindowFilter, 1));
        assert_eq!(
            cfg.taskbar.secondary_monitor_filter,
            MonitorWindowFilter::AllMonitors
        );
        let mut validated = cfg.clone();
        validated.validate();
        assert_eq!(cfg, validated);

        // Selecting already-active option returns false (no-op).
        assert!(!apply_segment_select(&mut cfg, SettingId::MonitorWindowFilter, 1));

        // Switch back to ThisMonitor.
        assert!(apply_segment_select(&mut cfg, SettingId::MonitorWindowFilter, 0));
        assert_eq!(
            cfg.taskbar.secondary_monitor_filter,
            MonitorWindowFilter::ThisMonitor
        );
        let mut validated_back = cfg.clone();
        validated_back.validate();
        assert_eq!(cfg, validated_back);
    }

    #[test]
    fn monitor_section_layout_scroll_hit_test_and_diagnostics_hint() {
        let cfg = AuraConfig::default();
        let sys = sample_sys();
        let mdiag = sample_monitor_diag();
        let items = build_section_items(
            SettingsSection::Monitor,
            &cfg,
            EditingPalette::Dark,
            true,
            &sys,
            &mdiag,
            false,
        );
        let lay = compute_settings_layout(
            SETTINGS_CLIENT_WIDTH_DIP,
            SETTINGS_CLIENT_HEIGHT_DIP,
            &items,
        );

        assert_eq!(lay.nav_items.len(), 6);
        assert!(
            lay.max_scroll_dip() > 0.0,
            "Monitor section has enough cards to scroll cleanly inside 560 DIP viewport"
        );

        let mut saw_toggles = 0usize;
        let mut saw_layout_seg = false;
        let mut saw_ram_seg = false;
        let mut saw_interval_slider = false;
        let mut saw_warn_load_slider = false;
        let mut saw_warn_temp_slider = false;
        let mut saw_temp_stepper = false;
        let mut saw_order_list = false;
        let mut saw_diag_card = false;
        let mut saw_hint_banner = false;
        let mut saw_refresh_btn = false;

        for placed in &lay.placed_items {
            let scroll = clamp_scroll_offset(
                (placed.rect.top - 16.0).max(0.0),
                lay.content_height_dip,
                lay.viewport_height_dip(),
            );
            let dy = lay.viewport_rect.top - scroll;

            match items.get(placed.index) {
                Some(ContentItem::DiagnosticsCard { rows, .. }) => {
                    assert!(rows.iter().any(|(k, v)| k == "GPU" && v.contains("NVML") && v.contains("RTX 4070")));
                    assert!(rows.iter().any(|(k, v)| k == "Мост °C ЦП" && v == "Не найден"));
                    saw_diag_card = true;
                }
                Some(ContentItem::InfoBanner { body, .. }) => {
                    assert!(body.contains("HWiNFO64") && body.contains("MSI Afterburner"));
                    saw_hint_banner = true;
                }
                Some(ContentItem::SettingCard { id, .. }) => {
                    match (&placed.control_layout, *id) {
                        (Some(ControlLayout::Toggle { track }), tid) => {
                            let t = track.offset_y(dy);
                            assert_eq!(
                                lay.hit_test(&items, scroll, (t.left + t.right) * 0.5, (t.top + t.bottom) * 0.5),
                                Some(HitTarget::Toggle(tid))
                            );
                            saw_toggles += 1;
                        }
                        (Some(ControlLayout::Segmented { frame, segments }), SettingId::MonitorLayoutStyle) => {
                            assert_eq!(segments.len(), 3);
                            assert!(frame.left - placed.text_rect.right >= layout::CARD_TEXT_CONTROL_GAP_DIP - 1e-4);
                            for (idx, seg) in segments.iter().enumerate() {
                                let s = seg.offset_y(dy);
                                assert_eq!(
                                    lay.hit_test(&items, scroll, (s.left + s.right) * 0.5, (s.top + s.bottom) * 0.5),
                                    Some(HitTarget::SegmentOption {
                                        id: SettingId::MonitorLayoutStyle,
                                        index: idx,
                                    })
                                );
                            }
                            saw_layout_seg = true;
                        }
                        (Some(ControlLayout::Segmented { frame, segments }), SettingId::MonitorRamDisplayMode) => {
                            assert_eq!(segments.len(), 3);
                            assert!(frame.left - placed.text_rect.right >= layout::CARD_TEXT_CONTROL_GAP_DIP - 1e-4);
                            for (idx, seg) in segments.iter().enumerate() {
                                let s = seg.offset_y(dy);
                                assert_eq!(
                                    lay.hit_test(&items, scroll, (s.left + s.right) * 0.5, (s.top + s.bottom) * 0.5),
                                    Some(HitTarget::SegmentOption {
                                        id: SettingId::MonitorRamDisplayMode,
                                        index: idx,
                                    })
                                );
                            }
                            saw_ram_seg = true;
                        }
                        (
                            Some(ControlLayout::Slider {
                                minus_btn,
                                track_rect,
                                plus_btn,
                                ..
                            }),
                            sid @ (SettingId::MonitorRefreshIntervalMs
                            | SettingId::MonitorWarnLoadPercent
                            | SettingId::MonitorWarnTempCelsius),
                        ) => {
                            let mb = minus_btn.offset_y(dy);
                            let pb = plus_btn.offset_y(dy);
                            let tr = track_rect.offset_y(dy);
                            assert!(matches!(
                                lay.hit_test(&items, scroll, (mb.left + mb.right) * 0.5, (mb.top + mb.bottom) * 0.5),
                                Some(HitTarget::SliderMinus { id, .. }) if id == sid
                            ));
                            assert!(matches!(
                                lay.hit_test(&items, scroll, (pb.left + pb.right) * 0.5, (pb.top + pb.bottom) * 0.5),
                                Some(HitTarget::SliderPlus { id, .. }) if id == sid
                            ));
                            assert!(matches!(
                                lay.hit_test(&items, scroll, (tr.left + tr.right) * 0.5, (tr.top + tr.bottom) * 0.5),
                                Some(HitTarget::SliderTrack { id, .. }) if id == sid
                            ));
                            match sid {
                                SettingId::MonitorRefreshIntervalMs => saw_interval_slider = true,
                                SettingId::MonitorWarnLoadPercent => saw_warn_load_slider = true,
                                SettingId::MonitorWarnTempCelsius => saw_warn_temp_slider = true,
                                _ => {}
                            }
                        }
                        (
                            Some(ControlLayout::Stepper {
                                prev_btn, next_btn, ..
                            }),
                            SettingId::MonitorTempSource,
                        ) => {
                            let pb = prev_btn.offset_y(dy);
                            let nb = next_btn.offset_y(dy);
                            assert_eq!(
                                lay.hit_test(&items, scroll, (pb.left + pb.right) * 0.5, (pb.top + pb.bottom) * 0.5),
                                Some(HitTarget::StepperPrev(SettingId::MonitorTempSource))
                            );
                            assert_eq!(
                                lay.hit_test(&items, scroll, (nb.left + nb.right) * 0.5, (nb.top + nb.bottom) * 0.5),
                                Some(HitTarget::StepperNext(SettingId::MonitorTempSource))
                            );
                            saw_temp_stepper = true;
                        }
                        (Some(ControlLayout::OrderList { chips }), SettingId::MonitorMetricOrder) => {
                            assert_eq!(chips.len(), 4);
                            // Leftmost chip's left button and rightmost chip's right button are inactive.
                            let c0_left = chips[0].left_btn.offset_y(dy);
                            assert_eq!(
                                lay.hit_test(&items, scroll, (c0_left.left + c0_left.right) * 0.5, (c0_left.top + c0_left.bottom) * 0.5),
                                None
                            );
                            let c0_right = chips[0].right_btn.offset_y(dy);
                            assert_eq!(
                                lay.hit_test(&items, scroll, (c0_right.left + c0_right.right) * 0.5, (c0_right.top + c0_right.bottom) * 0.5),
                                Some(HitTarget::OrderMoveRight {
                                    id: SettingId::MonitorMetricOrder,
                                    index: 0,
                                })
                            );
                            let c2_left = chips[2].left_btn.offset_y(dy);
                            assert_eq!(
                                lay.hit_test(&items, scroll, (c2_left.left + c2_left.right) * 0.5, (c2_left.top + c2_left.bottom) * 0.5),
                                Some(HitTarget::OrderMoveLeft {
                                    id: SettingId::MonitorMetricOrder,
                                    index: 2,
                                })
                            );
                            let c3_right = chips[3].right_btn.offset_y(dy);
                            assert_eq!(
                                lay.hit_test(&items, scroll, (c3_right.left + c3_right.right) * 0.5, (c3_right.top + c3_right.bottom) * 0.5),
                                None
                            );
                            saw_order_list = true;
                        }
                        (Some(ControlLayout::ActionButton { button }), SettingId::MonitorRefreshDiagnostics) => {
                            let b = button.offset_y(dy);
                            assert_eq!(
                                lay.hit_test(&items, scroll, (b.left + b.right) * 0.5, (b.top + b.bottom) * 0.5),
                                Some(HitTarget::ActionButton(SettingId::MonitorRefreshDiagnostics))
                            );
                            saw_refresh_btn = true;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        // 2 main toggles (EnableLeftSegment, MonitorShowOnSecondary) + 7 metric toggles = 9 toggles.
        assert_eq!(saw_toggles, 9);
        assert!(saw_layout_seg);
        assert!(saw_ram_seg);
        assert!(saw_interval_slider);
        assert!(saw_warn_load_slider);
        assert!(saw_warn_temp_slider);
        assert!(saw_temp_stepper);
        assert!(saw_order_list);
        assert!(saw_diag_card);
        assert!(saw_hint_banner);
        assert!(saw_refresh_btn);

        // When CPU temperature is actively reported by HWiNFO64, hint banner is omitted.
        let active_diag = MonitorDiagnosticsSnapshot {
            probed: true,
            gpu_backend: GpuBackendKind::Dxgi,
            gpu_name: Some("AMD Radeon RX 7800 XT".to_string()),
            temp_bridge_status: TempBridgeStatus::Hwinfo,
            cpu_temp_c: Some(54.0),
            hwinfo_alive: true,
            afterburner_alive: false,
            rtss_alive: false,
        };
        let active_items = build_section_items(
            SettingsSection::Monitor,
            &cfg,
            EditingPalette::Dark,
            true,
            &sys,
            &active_diag,
            false,
        );
        assert!(
            !active_items
                .iter()
                .any(|it| matches!(it, ContentItem::InfoBanner { .. }))
        );
        assert!(active_items.iter().any(|it| matches!(
            it,
            ContentItem::DiagnosticsCard { rows, .. }
                if rows.iter().any(|(k, v)| k == "GPU" && v.contains("DXGI fallback"))
                    && rows.iter().any(|(k, v)| k == "Мост °C ЦП" && v.contains("HWiNFO64") && v.contains("54°C"))
        )));
    }

    #[test]
    fn monitor_section_config_mutations_clamping_order_swap_and_validate() {
        let mut cfg = AuraConfig::default();

        // Toggles.
        assert!(!cfg.taskbar.enable_left_segment);
        assert!(apply_toggle(&mut cfg, SettingId::EnableLeftSegment));
        assert!(cfg.taskbar.enable_left_segment);

        assert!(apply_toggle(&mut cfg, SettingId::MonitorShowOnSecondary));
        assert!(cfg.monitor.show_on_secondary_monitors);
        assert!(apply_toggle(&mut cfg, SettingId::MonitorShowCpuTemp));
        assert!(cfg.monitor.show_cpu_temp);
        assert!(apply_toggle(&mut cfg, SettingId::MonitorShowVram));
        assert!(cfg.monitor.show_vram);
        assert!(apply_toggle(&mut cfg, SettingId::MonitorShowNetworkSpeed));
        assert!(cfg.monitor.show_network_speed);
        assert!(apply_toggle(&mut cfg, SettingId::MonitorShowCpuLoad));
        assert!(!cfg.monitor.show_cpu_load);
        assert!(apply_toggle(&mut cfg, SettingId::MonitorShowGpuLoad));
        assert!(!cfg.monitor.show_gpu_load);
        assert!(apply_toggle(&mut cfg, SettingId::MonitorShowGpuTemp));
        assert!(!cfg.monitor.show_gpu_temp);
        assert!(apply_toggle(&mut cfg, SettingId::MonitorShowRam));
        assert!(!cfg.monitor.show_ram);

        // Segmented controls.
        assert!(apply_segment_select(&mut cfg, SettingId::MonitorLayoutStyle, 1));
        assert_eq!(cfg.monitor.layout_style, MonitorLayoutStyle::TwoLine);
        assert!(apply_segment_select(&mut cfg, SettingId::MonitorLayoutStyle, 2));
        assert_eq!(cfg.monitor.layout_style, MonitorLayoutStyle::Bars);

        assert!(apply_segment_select(&mut cfg, SettingId::MonitorRamDisplayMode, 1));
        assert_eq!(cfg.monitor.ram_display_mode, RamDisplayMode::UsedGb);
        assert!(apply_segment_select(&mut cfg, SettingId::MonitorRamDisplayMode, 2));
        assert_eq!(cfg.monitor.ram_display_mode, RamDisplayMode::UsedTotalGb);

        // Temp source stepper cycles through all 5 options cleanly.
        assert_eq!(cfg.monitor.temp_source, MonitorTempSource::Auto);
        assert!(apply_stepper_delta(&mut cfg, SettingId::MonitorTempSource, 1));
        assert_eq!(cfg.monitor.temp_source, MonitorTempSource::BuiltinOnly);
        assert!(apply_stepper_delta(&mut cfg, SettingId::MonitorTempSource, 1));
        assert_eq!(cfg.monitor.temp_source, MonitorTempSource::Hwinfo);
        assert!(apply_stepper_delta(&mut cfg, SettingId::MonitorTempSource, 1));
        assert_eq!(cfg.monitor.temp_source, MonitorTempSource::Afterburner);
        assert!(apply_stepper_delta(&mut cfg, SettingId::MonitorTempSource, 1));
        assert_eq!(cfg.monitor.temp_source, MonitorTempSource::Rtss);
        assert!(apply_stepper_delta(&mut cfg, SettingId::MonitorTempSource, 1));
        assert_eq!(cfg.monitor.temp_source, MonitorTempSource::Auto);
        assert!(apply_stepper_delta(&mut cfg, SettingId::MonitorTempSource, -1));
        assert_eq!(cfg.monitor.temp_source, MonitorTempSource::Rtss);

        // Metric order swap + boundary guards.
        assert_eq!(
            cfg.monitor.metric_order,
            vec![
                MonitorMetricGroup::Cpu,
                MonitorMetricGroup::Gpu,
                MonitorMetricGroup::Ram,
                MonitorMetricGroup::Net,
            ]
        );
        assert!(!apply_order_move(&mut cfg, SettingId::MonitorMetricOrder, 0, -1));
        assert!(!apply_order_move(&mut cfg, SettingId::MonitorMetricOrder, 3, 1));
        assert!(apply_order_move(&mut cfg, SettingId::MonitorMetricOrder, 0, 1));
        assert_eq!(
            cfg.monitor.metric_order,
            vec![
                MonitorMetricGroup::Gpu,
                MonitorMetricGroup::Cpu,
                MonitorMetricGroup::Ram,
                MonitorMetricGroup::Net,
            ]
        );
        assert!(apply_order_move(&mut cfg, SettingId::MonitorMetricOrder, 3, -1));
        assert_eq!(
            cfg.monitor.metric_order,
            vec![
                MonitorMetricGroup::Gpu,
                MonitorMetricGroup::Cpu,
                MonitorMetricGroup::Net,
                MonitorMetricGroup::Ram,
            ]
        );

        // Slider clamping and snapping.
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::MonitorRefreshIntervalMs,
            100.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.monitor.refresh_interval_ms, 500);
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::MonitorRefreshIntervalMs,
            99_999.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.monitor.refresh_interval_ms, 10_000);
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::MonitorRefreshIntervalMs,
            1600.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.monitor.refresh_interval_ms, 1500);

        assert!(apply_slider_value(
            &mut cfg,
            SettingId::MonitorWarnLoadPercent,
            10.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.monitor.warn_load_percent, 50);
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::MonitorWarnLoadPercent,
            150.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.monitor.warn_load_percent, 100);
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::MonitorWarnLoadPercent,
            73.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.monitor.warn_load_percent, 75);

        assert!(apply_slider_value(
            &mut cfg,
            SettingId::MonitorWarnTempCelsius,
            20.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.monitor.warn_temp_celsius, 50);
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::MonitorWarnTempCelsius,
            180.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.monitor.warn_temp_celsius, 105);
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::MonitorWarnTempCelsius,
            88.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.monitor.warn_temp_celsius, 90);

        // Validate + TOML roundtrip.
        let mut validated = cfg.clone();
        validated.validate();
        assert_eq!(cfg, validated);
        let serialized = toml::to_string_pretty(&cfg).expect("serialize monitor config");
        let reparsed = AuraConfig::load_from_str(&serialized).expect("reparse monitor config");
        assert_eq!(cfg, reparsed);
    }

    #[test]
    fn settings_section_lparam_roundtrip_covers_all_six_sections() {
        assert_eq!(SettingsSection::from_lparam(SettingsSection::to_lparam(None)), None);
        assert_eq!(SettingsSection::from_lparam(LPARAM(0)), None);
        assert_eq!(SettingsSection::from_lparam(LPARAM(999)), None);
        for sec in SettingsSection::ALL {
            assert_eq!(
                SettingsSection::from_lparam(SettingsSection::to_lparam(Some(sec))),
                Some(sec)
            );
        }
        assert_eq!(controls::format_refresh_interval_ms(500), "500 мс");
        assert_eq!(controls::format_refresh_interval_ms(1000), "1 с");
        assert_eq!(controls::format_refresh_interval_ms(1250), "1.25 с");
        assert_eq!(controls::format_refresh_interval_ms(1500), "1.5 с");
        assert_eq!(controls::format_refresh_interval_ms(10_000), "10 с");
    }

    #[test]
    fn settings_window_icons_load_with_shared_fallback() {
        let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
        let (icon_big, icon_small) = load_settings_window_icons(hinstance);
        assert!(
            !icon_big.is_invalid(),
            "expected valid large HICON (embedded resource or IDI_APPLICATION fallback)"
        );
        assert!(
            !icon_small.is_invalid(),
            "expected valid small HICON (embedded resource or IDI_APPLICATION fallback)"
        );
    }

    #[test]
    fn theme_mode_and_independent_dark_light_palette_editing() {
        let mut cfg = AuraConfig::default();
        let sys = sample_sys();
        let mdiag = sample_monitor_diag();

        // Switch theme mode: Dark -> Light -> System -> Dark.
        assert_eq!(cfg.appearance.theme_mode, ThemeMode::Dark);
        assert!(apply_segment_select(&mut cfg, SettingId::ThemeMode, 1));
        assert_eq!(cfg.appearance.theme_mode, ThemeMode::Light);
        assert_eq!(
            editing_palette_for_theme_mode(cfg.appearance.theme_mode, true),
            EditingPalette::Light
        );
        assert!(apply_segment_select(&mut cfg, SettingId::ThemeMode, 2));
        assert_eq!(cfg.appearance.theme_mode, ThemeMode::System);
        assert_eq!(
            editing_palette_for_theme_mode(cfg.appearance.theme_mode, true),
            EditingPalette::Dark
        );
        assert_eq!(
            editing_palette_for_theme_mode(cfg.appearance.theme_mode, false),
            EditingPalette::Light
        );
        assert_eq!(apply_palette_target_select(0), EditingPalette::Dark);
        assert_eq!(apply_palette_target_select(1), EditingPalette::Light);

        // Edit Light palette independently.
        assert!(apply_color_preset(
            &mut cfg,
            SettingId::TintColor,
            2,
            EditingPalette::Light
        ));
        assert!(apply_color_preset(
            &mut cfg,
            SettingId::AccentColor,
            3,
            EditingPalette::Light
        ));
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::TintOpacity,
            94.0,
            EditingPalette::Light
        ));
        assert_eq!(cfg.appearance.light.background_color, "#E8F0F8");
        assert_eq!(cfg.appearance.light.accent_color, "#D97706");
        assert!((cfg.appearance.light.opacity - 0.94).abs() < 1e-5);
        assert_eq!(
            cfg.appearance.dark,
            crate::config::ThemePaletteConfig::default_dark()
        );

        // Edit Dark palette independently without altering Light.
        assert!(apply_color_preset(
            &mut cfg,
            SettingId::TintColor,
            4,
            EditingPalette::Dark
        ));
        assert!(apply_color_preset(
            &mut cfg,
            SettingId::AccentColor,
            1,
            EditingPalette::Dark
        ));
        assert!(apply_slider_value(
            &mut cfg,
            SettingId::TintOpacity,
            66.0,
            EditingPalette::Dark
        ));
        assert_eq!(cfg.appearance.dark.background_color, "#162421");
        assert_eq!(cfg.appearance.dark.accent_color, "#A78BFA");
        assert!((cfg.appearance.dark.opacity - 0.66).abs() < 1e-5);
        assert_eq!(cfg.appearance.light.background_color, "#E8F0F8");
        assert_eq!(cfg.appearance.light.accent_color, "#D97706");
        assert!((cfg.appearance.light.opacity - 0.94).abs() < 1e-5);

        // Verify Taskbar section exposes light presets when editing Light palette.
        let light_items = build_section_items(
            SettingsSection::Taskbar,
            &cfg,
            EditingPalette::Light,
            false,
            &sys,
            &mdiag,
            false,
        );
        assert!(light_items.iter().any(|it| matches!(
            it,
            ContentItem::SettingCard {
                id: SettingId::TintColor,
                control: ControlKind::ColorPicker { current_hex, presets },
                ..
            } if current_hex == "#E8F0F8" && *presets == controls::LIGHT_BG_COLOR_PRESETS
        )));
        assert!(light_items.iter().any(|it| matches!(
            it,
            ContentItem::SettingCard {
                id: SettingId::AccentColor,
                control: ControlKind::ColorPicker { current_hex, presets },
                ..
            } if current_hex == "#D97706" && *presets == controls::LIGHT_ACCENT_COLOR_PRESETS
        )));

        // Verify Dark presets are shown when switching PaletteTarget back to Dark.
        let dark_items = build_section_items(
            SettingsSection::Taskbar,
            &cfg,
            EditingPalette::Dark,
            false,
            &sys,
            &mdiag,
            false,
        );
        assert!(dark_items.iter().any(|it| matches!(
            it,
            ContentItem::SettingCard {
                id: SettingId::TintColor,
                control: ControlKind::ColorPicker { current_hex, presets },
                ..
            } if current_hex == "#162421" && *presets == controls::DARK_BG_COLOR_PRESETS
        )));

        // Verify SettingsUiPalette polarity and readable contrast in both modes.
        let dark_ui = SettingsUiPalette::from_resolved(&cfg.resolve_theme_with_system(true));
        let light_ui = SettingsUiPalette::from_resolved(&cfg.resolve_theme_with_system(false));
        assert!(dark_ui.is_dark);
        assert!(!light_ui.is_dark);
        assert!(dark_ui.bg_content.r < 0.2 && dark_ui.text_primary.r > 0.85);
        assert!(light_ui.bg_content.r > 0.85 && light_ui.text_primary.r < 0.2);
        assert!(light_ui.swatch_selected_ring.r < 0.2);
        assert!(dark_ui.swatch_selected_ring.r > 0.85);
    }
}
