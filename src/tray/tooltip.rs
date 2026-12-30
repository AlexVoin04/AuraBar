//! Compact non-activating Fluent tooltip window rendered with Direct2D + DirectWrite
//! + DWM Acrylic (`WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW`).

use std::cell::RefCell;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::Once;

use tracing::warn;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1HwndRenderTarget, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, DWRITE_MEASURING_MODE_NATURAL, DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, HBRUSH, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, VK_LBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, IsWindow, IsWindowVisible,
    RegisterClassExW, SetWindowLongPtrW, SetWindowPos, ShowWindow, CS_HREDRAW, CS_VREDRAW,
    GWLP_USERDATA, HWND_TOPMOST, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE,
    WM_ERASEBKGND, WM_PAINT, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::config::{AppearanceConfig, BackdropMode, ResolvedThemePalette};
use crate::render::RenderContext;
use crate::win32::dpi::{dip_to_px, dpi_to_scale};
use crate::win32::dwm::apply_segment_backdrop;
use crate::win32::monitor::RectPx;

const TOOLTIP_CLASS_NAME: PCWSTR = w!("AuraBarTooltipWindow");
static REGISTER_TOOLTIP_CLASS: Once = Once::new();

const PAD_X_DIP: f32 = 10.0;
const PAD_Y_DIP: f32 = 6.0;
const FONT_SIZE_DIP: f32 = 12.0;
const LINE_HEIGHT_DIP: f32 = 17.0;
const MAX_WIDTH_DIP: f32 = 360.0;
const GAP_ABOVE_BAR_DIP: f32 = 8.0;
const MONITOR_MARGIN_DIP: f32 = 6.0;

/// Inputs deciding whether `AuraBarTooltipWindow` timer scheduling, display, or movement must be
/// strictly suppressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TooltipBlockContext {
    pub overflow_context_menu_active: bool,
    pub pinned_menu_session_active: bool,
    pub popup_menu_open: bool,
    pub overflow_grid_open: bool,
    pub left_button_down: bool,
    pub right_button_down: bool,
}

/// Pure predicate returning `true` when any context menu, popup, or mouse button press forbids
/// arming, showing, or repositioning tooltips.
pub fn is_tooltip_blocked(ctx: TooltipBlockContext) -> bool {
    ctx.overflow_context_menu_active
        || ctx.pinned_menu_session_active
        || ctx.popup_menu_open
        || ctx.overflow_grid_open
        || ctx.left_button_down
        || ctx.right_button_down
}

/// Returns `(left_down, right_down)` checking both synchronous thread key state (`GetKeyState`)
/// and physical asynchronous button state (`GetAsyncKeyState`).
pub fn is_mouse_button_down() -> (bool, bool) {
    unsafe {
        let left = GetKeyState(VK_LBUTTON.0 as i32) < 0
            || (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0;
        let right = GetKeyState(VK_RBUTTON.0 as i32) < 0
            || (GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16 & 0x8000) != 0;
        (left, right)
    }
}

/// Pure transition output for [`TooltipHoverState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TooltipHoverAction<T> {
    None,
    HideAndCancel,
    ArmTimer(T),
    ShowImmediate(T),
}

/// Pure, Win32-free tracker coordinating hovered tooltip item identity, timer arming,
/// suppression while menus/buttons are active, and clean resets after menu dismissal.
#[derive(Debug, Clone)]
pub struct TooltipHoverState<T> {
    last_hovered: Option<T>,
    timer_armed: bool,
    visible: bool,
}

impl<T> Default for TooltipHoverState<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy + PartialEq> TooltipHoverState<T> {
    pub fn last_hovered(&self) -> Option<T> {
        self.last_hovered
    }

    pub fn is_timer_armed(&self) -> bool {
        self.timer_armed
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    pub fn on_hover_changed(&mut self, item: Option<T>, blocked: bool) -> TooltipHoverAction<T> {
        if blocked {
            return self.on_hide();
        }
        match item {
            None => self.on_hide(),
            Some(target) => {
                if self.last_hovered == Some(target) && (self.timer_armed || self.visible) {
                    return TooltipHoverAction::None;
                }
                self.last_hovered = Some(target);
                if self.visible {
                    self.timer_armed = false;
                    TooltipHoverAction::ShowImmediate(target)
                } else {
                    self.timer_armed = true;
                    TooltipHoverAction::ArmTimer(target)
                }
            }
        }
    }

    pub fn on_mouse_button_down(&mut self) -> TooltipHoverAction<T> {
        self.on_hide()
    }

    pub fn on_timer_fired(&mut self, blocked: bool) -> TooltipHoverAction<T> {
        self.timer_armed = false;
        if blocked {
            return self.on_hide();
        }
        match self.last_hovered {
            Some(target) => {
                self.visible = true;
                TooltipHoverAction::ShowImmediate(target)
            }
            None => TooltipHoverAction::HideAndCancel,
        }
    }

    pub fn reset_after_menu_close(&mut self) -> TooltipHoverAction<T> {
        self.on_hide()
    }

    pub fn on_hide(&mut self) -> TooltipHoverAction<T> {
        self.last_hovered = None;
        self.timer_armed = false;
        self.visible = false;
        TooltipHoverAction::HideAndCancel
    }
}

impl<T> TooltipHoverState<T> {
    pub const fn new() -> Self {
        Self {
            last_hovered: None,
            timer_armed: false,
            visible: false,
        }
    }
}

fn ensure_tooltip_class_registered() {
    REGISTER_TOOLTIP_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(tooltip_wnd_proc),
            hInstance: hinstance.into(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: TOOLTIP_CLASS_NAME,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            warn!("RegisterClassExW(AuraBarTooltipWindow) returned 0");
        }
    });
}

/// Pure function estimating tooltip size in DIP from 1..N lines of text.
pub fn estimate_tooltip_size_dip(text: &str) -> (f32, f32) {
    let lines: Vec<&str> = text.lines().collect();
    let line_count = lines.len().max(1) as f32;
    let max_chars = lines
        .iter()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(1) as f32;
    let width = (max_chars * 6.8 + PAD_X_DIP * 2.0).clamp(52.0, MAX_WIDTH_DIP);
    let height = (line_count * LINE_HEIGHT_DIP + PAD_Y_DIP * 2.0).max(28.0);
    (width, height)
}

/// Pure positioning math placing the tooltip centered above `anchor_center_x` /
/// `anchor_top_y`, clamped cleanly inside `monitor_bounds`.
pub fn compute_tooltip_rect(
    monitor_bounds: RectPx,
    anchor_center_x: i32,
    anchor_top_y: i32,
    width_px: i32,
    height_px: i32,
    scale: f32,
) -> RectPx {
    let eff_scale = if scale > 0.0 { scale } else { 1.0 };
    let margin = dip_to_px(MONITOR_MARGIN_DIP, eff_scale).max(4);
    let gap = dip_to_px(GAP_ABOVE_BAR_DIP, eff_scale).max(4);

    let safe_left = monitor_bounds.left + margin;
    let safe_right = (monitor_bounds.right - margin).max(safe_left + 1);
    let safe_top = monitor_bounds.top + margin;
    let safe_bottom = (monitor_bounds.bottom - margin).max(safe_top + 1);

    let w = width_px.max(1).min(safe_right - safe_left);
    let h = height_px.max(1).min(safe_bottom - safe_top);

    let left = (anchor_center_x - w / 2).clamp(safe_left, (safe_right - w).max(safe_left));
    let bottom = (anchor_top_y - gap).clamp(safe_top + h, safe_bottom);
    let top = (bottom - h).max(safe_top);
    RectPx::new(left, top, left + w, top + h)
}

struct TooltipPaintState {
    hwnd: HWND,
    render_ctx: Rc<RenderContext>,
    target: Option<ID2D1HwndRenderTarget>,
    text_fmt: Option<IDWriteTextFormat>,
    text: String,
    appearance: AppearanceConfig,
    palette: ResolvedThemePalette,
    width_px: u32,
    height_px: u32,
    dpi: u32,
}

impl TooltipPaintState {
    fn drop_target(&mut self) {
        self.target = None;
    }

    fn ensure_target(&mut self) -> Option<ID2D1HwndRenderTarget> {
        if self.target.is_none() {
            let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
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
            self.target = unsafe {
                self.render_ctx
                    .d2d_factory
                    .CreateHwndRenderTarget(&rt_props, &hwnd_props)
                    .ok()
            };
        }
        self.target.clone()
    }

    fn resize(&mut self, width_px: u32, height_px: u32, dpi: u32) {
        self.width_px = width_px.max(1);
        self.height_px = height_px.max(1);
        self.dpi = dpi.max(96);
        if let Some(rt) = &self.target {
            unsafe {
                rt.SetDpi(self.dpi as f32, self.dpi as f32);
            }
            let size = D2D_SIZE_U {
                width: self.width_px,
                height: self.height_px,
            };
            if unsafe { rt.Resize(&size) }.is_err() {
                self.drop_target();
            }
        }
    }

    fn paint(&mut self) {
        let Some(rt) = self.ensure_target() else {
            return;
        };
        if self.text_fmt.is_none() {
            let fmt = self.render_ctx.create_text_format(FONT_SIZE_DIP).ok();
            if let Some(ref f) = fmt {
                unsafe {
                    let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                }
            }
            self.text_fmt = fmt;
        }
        let scale = dpi_to_scale(self.dpi);
        let width_dip = self.width_px as f32 / scale;
        let height_dip = self.height_px as f32 / scale;
        let palette = &self.palette;

        let clear_color = match self.appearance.backdrop {
            BackdropMode::Solid => palette.background.with_alpha(255).to_d2d_premultiplied(),
            BackdropMode::DwmAcrylic | BackdropMode::Mica => {
                palette.popup_background.to_d2d_premultiplied()
            }
            BackdropMode::SwcaAcrylic => D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            },
        };
        let fg = palette.text_primary.to_d2d_straight();
        let hairline = palette.popup_border.to_d2d_straight();

        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&clear_color));

            if let Ok(border_brush) = rt.CreateSolidColorBrush(&hairline, None) {
                let frame = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: 0.5,
                        top: 0.5,
                        right: (width_dip - 0.5).max(0.5),
                        bottom: (height_dip - 0.5).max(0.5),
                    },
                    radiusX: 6.0,
                    radiusY: 6.0,
                };
                rt.DrawRoundedRectangle(&frame, &border_brush, 1.0, None);
            }

            if let (Some(fmt), Ok(brush)) = (
                self.text_fmt.as_ref(),
                rt.CreateSolidColorBrush(&fg, None),
            ) {
                let text_rect = D2D_RECT_F {
                    left: PAD_X_DIP * 0.6,
                    top: PAD_Y_DIP * 0.5,
                    right: (width_dip - PAD_X_DIP * 0.6).max(PAD_X_DIP * 0.6),
                    bottom: (height_dip - PAD_Y_DIP * 0.5).max(PAD_Y_DIP * 0.5),
                };
                let utf16: Vec<u16> = self.text.encode_utf16().collect();
                rt.DrawText(
                    &utf16,
                    fmt,
                    &text_rect,
                    &brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }

            if let Err(err) = rt.EndDraw(None, None) {
                if err.code() == D2DERR_RECREATE_TARGET {
                    self.drop_target();
                } else {
                    warn!(error = %err, "Tooltip D2D EndDraw failed");
                }
            }
        }
    }
}

unsafe extern "system" fn tooltip_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<TooltipPaintState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.paint();
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Reusable RAII Fluent tooltip window (created lazily on first hover).
pub struct FluentTooltip {
    render_ctx: Rc<RenderContext>,
    hwnd: Option<HWND>,
    visible: bool,
    last_text: Option<String>,
}

impl FluentTooltip {
    pub fn new(render_ctx: Rc<RenderContext>) -> Self {
        Self {
            render_ctx,
            hwnd: None,
            visible: false,
            last_text: None,
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn last_text(&self) -> Option<&str> {
        self.last_text.as_deref()
    }

    pub fn reset_hover_state(&mut self) {
        self.last_text = None;
        self.hide();
    }

    fn ensure_window(
        &mut self,
        appearance: &AppearanceConfig,
        palette: &ResolvedThemePalette,
    ) -> Option<HWND> {
        if let Some(hwnd) = self.hwnd {
            if unsafe { IsWindow(Some(hwnd)).as_bool() } {
                return Some(hwnd);
            }
            self.hwnd = None;
        }
        ensure_tooltip_class_registered();
        let hinstance = unsafe { GetModuleHandleW(None).ok()? };
        let ex_style =
            WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                TOOLTIP_CLASS_NAME,
                w!("AuraBarTooltip"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .ok()?
        };

        let mut tip_appearance = appearance.clone();
        tip_appearance.show_border = true;
        tip_appearance.corner_radius_dip = 6.0;

        let state = Box::new(RefCell::new(TooltipPaintState {
            hwnd,
            render_ctx: Rc::clone(&self.render_ctx),
            target: None,
            text_fmt: None,
            text: String::new(),
            appearance: tip_appearance.clone(),
            palette: *palette,
            width_px: 1,
            height_px: 1,
            dpi: 96,
        }));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        }
        apply_segment_backdrop(hwnd, &tip_appearance, palette);
        self.hwnd = Some(hwnd);
        Some(hwnd)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show_or_update(
        &mut self,
        monitor_bounds: RectPx,
        dpi: u32,
        anchor_center_x: i32,
        anchor_top_y: i32,
        text: &str,
        appearance: &AppearanceConfig,
        palette: &ResolvedThemePalette,
    ) {
        if text.trim().is_empty() {
            self.reset_hover_state();
            return;
        }
        let (left_down, right_down) = is_mouse_button_down();
        if left_down || right_down {
            self.reset_hover_state();
            return;
        }
        let Some(hwnd) = self.ensure_window(appearance, palette) else {
            return;
        };
        let eff_dpi = dpi.max(96);
        let scale = dpi_to_scale(eff_dpi);
        let (w_dip, h_dip) = estimate_tooltip_size_dip(text);
        let rect = compute_tooltip_rect(
            monitor_bounds,
            anchor_center_x,
            anchor_top_y,
            dip_to_px(w_dip, scale),
            dip_to_px(h_dip, scale),
            scale,
        );

        let mut tip_appearance = appearance.clone();
        tip_appearance.show_border = true;
        tip_appearance.corner_radius_dip = 6.0;

        let backdrop_changed = unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<TooltipPaintState>;
            ptr.as_ref()
                .and_then(|c| c.try_borrow_mut().ok())
                .map(|mut st| {
                    let bd_diff = st.appearance.backdrop != tip_appearance.backdrop
                        || st.palette.is_dark != palette.is_dark
                        || st.palette.background != palette.background
                        || st.palette.popup_border != palette.popup_border;
                    st.text = text.to_string();
                    st.appearance = tip_appearance.clone();
                    st.palette = *palette;
                    st.resize(rect.width().max(1) as u32, rect.height().max(1) as u32, eff_dpi);
                    bd_diff
                })
                .unwrap_or(false)
        };
        if backdrop_changed {
            apply_segment_backdrop(hwnd, &tip_appearance, palette);
        }

        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                rect.width().max(1),
                rect.height().max(1),
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        self.visible = true;
        self.last_text = Some(text.to_string());
    }

    /// Immediately refreshes DWM backdrop and repaints an already-visible tooltip when theme
    /// settings or the Windows system theme change.
    pub fn refresh_theme_if_visible(
        &mut self,
        appearance: &AppearanceConfig,
        palette: &ResolvedThemePalette,
    ) {
        if !self.visible {
            return;
        }
        let Some(hwnd) = self.hwnd else {
            return;
        };
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            self.hwnd = None;
            self.visible = false;
            return;
        }

        let mut tip_appearance = appearance.clone();
        tip_appearance.show_border = true;
        tip_appearance.corner_radius_dip = 6.0;

        let backdrop_changed = unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<TooltipPaintState>;
            ptr.as_ref()
                .and_then(|c| c.try_borrow_mut().ok())
                .map(|mut st| {
                    let bd_diff = st.appearance.backdrop != tip_appearance.backdrop
                        || st.palette.is_dark != palette.is_dark
                        || st.palette.background != palette.background
                        || st.palette.popup_border != palette.popup_border;
                    st.appearance = tip_appearance.clone();
                    st.palette = *palette;
                    bd_diff
                })
                .unwrap_or(false)
        };
        if backdrop_changed {
            apply_segment_backdrop(hwnd, &tip_appearance, palette);
        }
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    pub fn hide(&mut self) {
        self.visible = false;
        if let Some(hwnd) = self.hwnd {
            if unsafe { IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() } {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
    }
}

impl Drop for FluentTooltip {
    fn drop(&mut self) {
        if let Some(hwnd) = self.hwnd.take() {
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    let raw = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0)
                        as *mut RefCell<TooltipPaintState>;
                    let _ = DestroyWindow(hwnd);
                    if !raw.is_null() {
                        drop(Box::from_raw(raw));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_rect_centers_and_clamps_on_monitor() {
        let mon = RectPx::new(0, 0, 1920, 1080);
        let r = compute_tooltip_rect(mon, 1700, 1026, 120, 32, 1.0);
        assert_eq!(r.left, 1640);
        assert_eq!(r.right, 1760);
        assert_eq!(r.bottom, 1018);

        // Near right edge clamps inward.
        let r2 = compute_tooltip_rect(mon, 1900, 1026, 140, 32, 1.0);
        assert_eq!(r2.right, 1914);
        assert_eq!(r2.left, 1774);

        let (w1, h1) = estimate_tooltip_size_dip("Громкость: 64%");
        let (w2, h2) = estimate_tooltip_size_dip("Вторник, 22 декабря 2026 г.\nВторник");
        assert!(w1 >= 52.0 && w2 > w1);
        assert!(h2 > h1);
    }

    #[test]
    fn tooltip_blocked_by_any_menu_or_mouse_button_down() {
        let clear = TooltipBlockContext::default();
        assert!(!is_tooltip_blocked(clear));

        assert!(is_tooltip_blocked(TooltipBlockContext {
            overflow_context_menu_active: true,
            ..clear
        }));
        assert!(is_tooltip_blocked(TooltipBlockContext {
            pinned_menu_session_active: true,
            ..clear
        }));
        assert!(is_tooltip_blocked(TooltipBlockContext {
            popup_menu_open: true,
            ..clear
        }));
        assert!(is_tooltip_blocked(TooltipBlockContext {
            overflow_grid_open: true,
            ..clear
        }));
        assert!(is_tooltip_blocked(TooltipBlockContext {
            left_button_down: true,
            ..clear
        }));
        assert!(is_tooltip_blocked(TooltipBlockContext {
            right_button_down: true,
            ..clear
        }));
    }

    #[test]
    fn tooltip_hover_state_cancels_on_rmb_blocks_movement_and_resets_after_menu() {
        let mut st = TooltipHoverState::<u32>::new();

        // Hover icon 1 -> arms timer.
        assert_eq!(
            st.on_hover_changed(Some(1), false),
            TooltipHoverAction::ArmTimer(1)
        );
        assert!(st.is_timer_armed());
        assert_eq!(st.last_hovered(), Some(1));

        // Duplicate hover on icon 1 while timer is armed is a no-op.
        assert_eq!(st.on_hover_changed(Some(1), false), TooltipHoverAction::None);

        // Timer fires -> shows tooltip for icon 1.
        assert_eq!(
            st.on_timer_fired(false),
            TooltipHoverAction::ShowImmediate(1)
        );
        assert!(st.is_visible());
        assert!(!st.is_timer_armed());

        // WM_RBUTTONDOWN immediately cancels and hides tooltip.
        assert_eq!(
            st.on_mouse_button_down(),
            TooltipHoverAction::HideAndCancel
        );
        assert!(!st.is_visible());
        assert!(!st.is_timer_armed());
        assert_eq!(st.last_hovered(), None);

        // Moving across icons while blocked (RMB held or context menu open) never arms or moves.
        assert_eq!(
            st.on_hover_changed(Some(2), true),
            TooltipHoverAction::HideAndCancel
        );
        assert_eq!(st.last_hovered(), None);
        assert!(!st.is_timer_armed());
        assert!(!st.is_visible());

        // Timer firing while blocked suppresses tooltip display.
        assert_eq!(
            st.on_timer_fired(true),
            TooltipHoverAction::HideAndCancel
        );
        assert!(!st.is_visible());

        // Closing menu resets internal hover state so re-hovering icon 1 arms cleanly first try.
        assert_eq!(
            st.reset_after_menu_close(),
            TooltipHoverAction::HideAndCancel
        );
        assert_eq!(st.last_hovered(), None);
        assert_eq!(
            st.on_hover_changed(Some(1), false),
            TooltipHoverAction::ArmTimer(1)
        );
        assert!(st.is_timer_armed());
    }
}
