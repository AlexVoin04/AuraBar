//! Compact Windows 11 Fluent icon-grid popup for hidden tray icons (`^`),
//! rendered with Direct2D + DirectWrite + DWM Acrylic (`DWMWCP_ROUND`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::Once;

use tracing::warn;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap, ID2D1HwndRenderTarget, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_FEATURE_LEVEL_DEFAULT, D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, DWRITE_MEASURING_MODE_NATURAL, DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, HBRUSH, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_DOWN,
    VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SPACE, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, GetWindowRect, IsWindow, KillTimer, LoadCursorW, PostQuitMessage,
    RegisterClassExW, SetTimer, SetWindowLongPtrW, ShowWindow, TranslateMessage, CS_HREDRAW,
    CS_VREDRAW, GWLP_USERDATA, IDC_ARROW, MSG, SW_SHOW, WA_INACTIVE, WM_ACTIVATE,
    WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_NCLBUTTONDOWN, WM_NCRBUTTONDOWN, WM_PAINT,
    WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::config::{AppearanceConfig, BackdropMode, ColorRgba};
use crate::render::icons::IconImage;
use crate::render::RenderContext;
use crate::taskbar::popup_menu::PopupMenuCommand;
use crate::tray::tooltip::FluentTooltip;
use crate::win32::dpi::{dip_to_px, dpi_to_scale, px_to_dip};
use crate::win32::dwm::apply_segment_backdrop;
use crate::win32::monitor::RectPx;
use crate::win32::window_util::force_foreground_window;

const OVERFLOW_POPUP_CLASS_NAME: PCWSTR = w!("AuraBarOverflowPopupWindow");
static REGISTER_OVERFLOW_POPUP_CLASS: Once = Once::new();

pub const GRID_MAX_COLS: usize = 4;
pub const TILE_SIZE_DIP: f32 = 34.0;
pub const TILE_ICON_SIZE_DIP: f32 = 16.0;
pub const TILE_GAP_DIP: f32 = 3.0;
pub const WINDOW_PAD_DIP: f32 = 6.0;
const EMPTY_WIDTH_DIP: f32 = 176.0;
const EMPTY_HEIGHT_DIP: f32 = 40.0;
const POPUP_GAP_ABOVE_BAR_DIP: f32 = 8.0;
const POPUP_MONITOR_MARGIN_DIP: f32 = 6.0;
const TIMER_OVERFLOW_TOOLTIP: usize = 1;
const OVERFLOW_TOOLTIP_DELAY_MS: u32 = 280;

#[derive(Clone)]
pub struct OverflowGridItem {
    pub index: usize,
    pub name: String,
    pub icon: Option<Rc<IconImage>>,
}

pub struct PendingOverflowGrid {
    pub hmonitor_raw: isize,
    pub monitor_bounds: RectPx,
    pub dpi: u32,
    pub anchor_center_x: i32,
    pub anchor_top_y: i32,
    pub icon_size_dip: f32,
    pub tile_size_dip: f32,
    pub appearance: AppearanceConfig,
    pub render_ctx: Rc<RenderContext>,
    pub items: Vec<OverflowGridItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OverflowGridLayout {
    pub cols: usize,
    pub rows: usize,
    pub width_dip: f32,
    pub height_dip: f32,
    pub tile_rects_dip: Vec<[f32; 4]>,
}

/// Computes a compact 4-column Fluent tile grid layout in DIP using the default tile size (`34 DIP`).
pub fn compute_overflow_grid_layout(item_count: usize) -> OverflowGridLayout {
    compute_overflow_grid_layout_with_tile_size(item_count, TILE_SIZE_DIP)
}

/// Computes a compact 4-column Fluent tile grid layout in DIP for a configurable `tile_size_dip`.
pub fn compute_overflow_grid_layout_with_tile_size(
    item_count: usize,
    tile_size_dip: f32,
) -> OverflowGridLayout {
    if item_count == 0 {
        return OverflowGridLayout {
            cols: 0,
            rows: 0,
            width_dip: EMPTY_WIDTH_DIP,
            height_dip: EMPTY_HEIGHT_DIP,
            tile_rects_dip: Vec::new(),
        };
    }

    let tile_size = if tile_size_dip.is_finite() {
        tile_size_dip.clamp(24.0, 48.0)
    } else {
        TILE_SIZE_DIP
    };
    let cols = item_count.min(GRID_MAX_COLS);
    let rows = item_count.div_ceil(GRID_MAX_COLS);
    let width_dip = WINDOW_PAD_DIP * 2.0
        + cols as f32 * tile_size
        + (cols.saturating_sub(1)) as f32 * TILE_GAP_DIP;
    let height_dip = WINDOW_PAD_DIP * 2.0
        + rows as f32 * tile_size
        + (rows.saturating_sub(1)) as f32 * TILE_GAP_DIP;

    let mut tile_rects_dip = Vec::with_capacity(item_count);
    for idx in 0..item_count {
        let col = idx % GRID_MAX_COLS;
        let row = idx / GRID_MAX_COLS;
        let left = WINDOW_PAD_DIP + col as f32 * (tile_size + TILE_GAP_DIP);
        let top = WINDOW_PAD_DIP + row as f32 * (tile_size + TILE_GAP_DIP);
        tile_rects_dip.push([left, top, left + tile_size, top + tile_size]);
    }

    OverflowGridLayout {
        cols,
        rows,
        width_dip,
        height_dip,
        tile_rects_dip,
    }
}

/// Computes an icon destination rectangle centered inside `tile` and snapped to whole physical
/// pixels at `scale` so 16 DIP icons render crisp without bilinear blurring.
pub fn snap_icon_rect_dip(tile: [f32; 4], icon_size_dip: f32, scale: f32) -> [f32; 4] {
    let eff_scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let [l, t, r, b] = tile;
    let tile_w = (r - l).max(1.0);
    let tile_h = (b - t).max(1.0);
    let eff_icon_dip = icon_size_dip.clamp(1.0, tile_w.min(tile_h));
    let icon_px = (eff_icon_dip * eff_scale).round().max(1.0);
    let snapped_size_dip = icon_px / eff_scale;

    let raw_left = l + (tile_w - snapped_size_dip) * 0.5;
    let raw_top = t + (tile_h - snapped_size_dip) * 0.5;
    let left = (raw_left * eff_scale).round() / eff_scale;
    let top = (raw_top * eff_scale).round() / eff_scale;
    [left, top, left + snapped_size_dip, top + snapped_size_dip]
}

/// Returns the tile index containing `(x_dip, y_dip)`, or `None` for padding/gaps/outside.
pub fn hit_test_overflow_grid_tile(
    layout: &OverflowGridLayout,
    x_dip: f32,
    y_dip: f32,
) -> Option<usize> {
    for (idx, &[l, t, r, b]) in layout.tile_rects_dip.iter().enumerate() {
        if x_dip >= l && x_dip < r && y_dip >= t && y_dip < b {
            return Some(idx);
        }
    }
    None
}

/// Positions the grid popup centered above `anchor_top_y` / `anchor_center_x`, clamped inside
/// `monitor_bounds`.
pub fn compute_overflow_popup_rect(
    monitor_bounds: RectPx,
    anchor_center_x: i32,
    anchor_top_y: i32,
    width_px: i32,
    height_px: i32,
    scale: f32,
) -> RectPx {
    let eff_scale = if scale > 0.0 { scale } else { 1.0 };
    let margin = dip_to_px(POPUP_MONITOR_MARGIN_DIP, eff_scale).max(4);
    let gap = dip_to_px(POPUP_GAP_ABOVE_BAR_DIP, eff_scale).max(4);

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

/// Moves keyboard selection inside a ragged row-major grid.
pub fn move_grid_selection(
    current: Option<usize>,
    count: usize,
    cols: usize,
    dx: isize,
    dy: isize,
) -> Option<usize> {
    if count == 0 || cols == 0 {
        return None;
    }
    let cur = match current {
        Some(idx) if idx < count => idx,
        _ => {
            return if dx < 0 || dy < 0 {
                Some(count - 1)
            } else {
                Some(0)
            };
        }
    };
    if dx != 0 {
        let len = count as isize;
        let next = (cur as isize + dx).rem_euclid(len) as usize;
        return Some(next);
    }
    if dy != 0 {
        let row = (cur / cols) as isize;
        let col = cur % cols;
        let total_rows = count.div_ceil(cols) as isize;
        let next_row = (row + dy).rem_euclid(total_rows) as usize;
        let candidate = next_row * cols + col;
        let clamped = if candidate < count {
            candidate
        } else {
            count - 1
        };
        return Some(clamped);
    }
    Some(cur)
}

fn ensure_overflow_popup_class_registered() {
    REGISTER_OVERFLOW_POPUP_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overflow_popup_wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: OVERFLOW_POPUP_CLASS_NAME,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            warn!("RegisterClassExW(AuraBarOverflowPopupWindow) returned 0");
        }
    });
}

const fn rgba_f(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

fn compute_popup_clear_color(appearance: &AppearanceConfig) -> D2D1_COLOR_F {
    let base = ColorRgba::parse_hex(&appearance.tint_color, Some(appearance.tint_opacity))
        .unwrap_or(ColorRgba {
            r: 0x1E,
            g: 0x1E,
            b: 0x24,
            a: 210,
        });

    match appearance.backdrop {
        BackdropMode::SwcaAcrylic => rgba_f(0.0, 0.0, 0.0, 0.0),
        BackdropMode::DwmAcrylic | BackdropMode::Mica => {
            let menu_a = (appearance.tint_opacity.clamp(0.0, 1.0).max(0.76) * 0.86 * 255.0)
                .round() as u8;
            ColorRgba {
                r: base.r,
                g: base.g,
                b: base.b,
                a: menu_a,
            }
            .to_d2d_premultiplied()
        }
        BackdropMode::Solid => ColorRgba {
            r: base.r,
            g: base.g,
            b: base.b,
            a: 255,
        }
        .to_d2d_premultiplied(),
    }
}

struct OverflowPopupState {
    hwnd: HWND,
    monitor_bounds: RectPx,
    dpi: u32,
    width_px: u32,
    height_px: u32,
    icon_size_dip: f32,
    appearance: AppearanceConfig,
    render_ctx: Rc<RenderContext>,
    items: Vec<OverflowGridItem>,
    layout: OverflowGridLayout,
    selected_idx: Option<usize>,
    pressed_idx: Option<usize>,
    right_pressed_idx: Option<usize>,
    pending_tooltip_idx: Option<usize>,
    tooltip_timer_armed: bool,
    tooltip: FluentTooltip,
    mouse_tracking: bool,
    ready_for_deactivate: bool,
    done: bool,
    chosen: Option<PopupMenuCommand>,
    target: Option<ID2D1HwndRenderTarget>,
    tile_bitmaps: HashMap<usize, ID2D1Bitmap>,
    badge_fmt: Option<IDWriteTextFormat>,
    empty_fmt: Option<IDWriteTextFormat>,
}

impl OverflowPopupState {
    fn drop_d2d_resources(&mut self) {
        self.tile_bitmaps.clear();
        self.target = None;
        self.badge_fmt = None;
        self.empty_fmt = None;
    }

    fn cancel_tooltip(&mut self) {
        if self.tooltip_timer_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_OVERFLOW_TOOLTIP);
            }
            self.tooltip_timer_armed = false;
        }
        self.pending_tooltip_idx = None;
        self.tooltip.hide();
    }

    fn show_tooltip_for_tile(&mut self, idx: usize) {
        let Some(item) = self.items.get(idx) else {
            self.tooltip.hide();
            return;
        };
        let Some(&[l, _, r, _]) = self.layout.tile_rects_dip.get(idx) else {
            self.tooltip.hide();
            return;
        };
        let mut wr = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut wr).is_err() } {
            return;
        }
        let scale = dpi_to_scale(self.dpi);
        let anchor_cx = wr.left + dip_to_px((l + r) * 0.5, scale);
        let anchor_top = wr.top;
        self.tooltip.show_or_update(
            self.monitor_bounds,
            self.dpi,
            anchor_cx,
            anchor_top,
            &item.name,
            &self.appearance,
        );
    }

    fn schedule_tooltip_for_tile(&mut self, idx: Option<usize>) {
        match idx {
            Some(i) => {
                if self.pending_tooltip_idx == Some(i)
                    && (self.tooltip_timer_armed || self.tooltip.is_visible())
                {
                    return;
                }
                self.pending_tooltip_idx = Some(i);
                if self.tooltip.is_visible() {
                    if self.tooltip_timer_armed {
                        unsafe {
                            let _ = KillTimer(Some(self.hwnd), TIMER_OVERFLOW_TOOLTIP);
                        }
                        self.tooltip_timer_armed = false;
                    }
                    self.show_tooltip_for_tile(i);
                } else {
                    unsafe {
                        let _ = SetTimer(
                            Some(self.hwnd),
                            TIMER_OVERFLOW_TOOLTIP,
                            OVERFLOW_TOOLTIP_DELAY_MS,
                            None,
                        );
                    }
                    self.tooltip_timer_armed = true;
                }
            }
            None => {
                self.cancel_tooltip();
            }
        }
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
            let rt = unsafe {
                self.render_ctx
                    .d2d_factory
                    .CreateHwndRenderTarget(&rt_props, &hwnd_props)
                    .ok()?
            };
            self.tile_bitmaps.clear();
            self.target = Some(rt);
        }
        if self.badge_fmt.is_none() {
            let badge_font = (self.icon_size_dip * 0.62).clamp(9.0, 14.0);
            self.badge_fmt = self.render_ctx.create_badge_text_format(badge_font).ok();
        }
        if self.empty_fmt.is_none() {
            let fmt = self.render_ctx.create_text_format(12.0).ok();
            if let Some(ref f) = fmt {
                unsafe {
                    let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                }
            }
            self.empty_fmt = fmt;
        }
        self.target.clone()
    }

    fn get_or_upload_bitmap(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        idx: usize,
        img: &IconImage,
    ) -> Option<ID2D1Bitmap> {
        if let Some(bmp) = self.tile_bitmaps.get(&idx) {
            return Some(bmp.clone());
        }
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let pitch = img.width.checked_mul(4)?;
        let size = D2D_SIZE_U {
            width: img.width,
            height: img.height,
        };
        let bmp = unsafe {
            rt.CreateBitmap(
                size,
                Some(img.bgra_premultiplied.as_ptr().cast()),
                pitch,
                &props,
            )
            .ok()?
        };
        self.tile_bitmaps.insert(idx, bmp.clone());
        Some(bmp)
    }

    fn paint(&mut self) {
        let Some(rt) = self.ensure_target() else {
            return;
        };

        let mut bitmaps: Vec<Option<ID2D1Bitmap>> = Vec::with_capacity(self.items.len());
        for idx in 0..self.items.len() {
            let bmp = self.items[idx]
                .icon
                .as_ref()
                .cloned()
                .and_then(|img| self.get_or_upload_bitmap(&rt, idx, &img));
            bitmaps.push(bmp);
        }

        let scale = dpi_to_scale(self.dpi);
        let width_dip = px_to_dip(self.width_px as i32, scale);
        let height_dip = px_to_dip(self.height_px as i32, scale);
        let dark = self.appearance.dark_mode;
        let clear_color = compute_popup_clear_color(&self.appearance);

        let text_primary = if dark {
            rgba_f(0.95, 0.96, 0.99, 0.95)
        } else {
            rgba_f(0.09, 0.10, 0.14, 0.95)
        };
        let text_muted = if dark {
            rgba_f(0.80, 0.83, 0.89, 0.72)
        } else {
            rgba_f(0.24, 0.27, 0.34, 0.74)
        };
        let hover_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.10)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.07)
        };
        let press_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.16)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.12)
        };
        let fallback_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.14)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.11)
        };
        let hairline = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.12)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.10)
        };

        unsafe {
            rt.BeginDraw();
            rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            rt.Clear(Some(&clear_color));

            if let Ok(border_brush) = rt.CreateSolidColorBrush(&hairline, None) {
                let inset = 0.5;
                let frame = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: inset,
                        top: inset,
                        right: (width_dip - inset).max(inset),
                        bottom: (height_dip - inset).max(inset),
                    },
                    radiusX: 8.0,
                    radiusY: 8.0,
                };
                rt.DrawRoundedRectangle(&frame, &border_brush, 1.0, None);
            }

            if self.items.is_empty() {
                if let (Some(fmt), Ok(brush)) = (
                    self.empty_fmt.as_ref(),
                    rt.CreateSolidColorBrush(&text_muted, None),
                ) {
                    let tr = D2D_RECT_F {
                        left: WINDOW_PAD_DIP,
                        top: WINDOW_PAD_DIP,
                        right: (width_dip - WINDOW_PAD_DIP).max(WINDOW_PAD_DIP),
                        bottom: (height_dip - WINDOW_PAD_DIP).max(WINDOW_PAD_DIP),
                    };
                    let utf16: Vec<u16> = "Нет скрытых значков".encode_utf16().collect();
                    rt.DrawText(
                        &utf16,
                        fmt,
                        &tr,
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            } else {
                let brush_hover = rt.CreateSolidColorBrush(&hover_bg, None).ok();
                let brush_press = rt.CreateSolidColorBrush(&press_bg, None).ok();
                let brush_fallback = rt.CreateSolidColorBrush(&fallback_bg, None).ok();
                let brush_text = rt.CreateSolidColorBrush(&text_primary, None).ok();

                for (idx, (item, &[l, t, r, b])) in self
                    .items
                    .iter()
                    .zip(&self.layout.tile_rects_dip)
                    .enumerate()
                {
                    let is_pressed =
                        self.pressed_idx == Some(idx) || self.right_pressed_idx == Some(idx);
                    let is_selected = self.selected_idx == Some(idx);

                    let bg = if is_pressed {
                        brush_press.as_ref()
                    } else if is_selected {
                        brush_hover.as_ref()
                    } else {
                        None
                    };
                    if let Some(bg_brush) = bg {
                        let pill = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: l,
                                top: t,
                                right: r,
                                bottom: b,
                            },
                            radiusX: 6.0,
                            radiusY: 6.0,
                        };
                        rt.FillRoundedRectangle(&pill, bg_brush);
                    }

                    let [il, it, ir, ib] =
                        snap_icon_rect_dip([l, t, r, b], self.icon_size_dip, scale);
                    let icon_rect = D2D_RECT_F {
                        left: il,
                        top: it,
                        right: ir,
                        bottom: ib,
                    };

                    if let Some(bmp) = bitmaps.get(idx).and_then(|o| o.as_ref()) {
                        rt.DrawBitmap(
                            bmp,
                            Some(&icon_rect),
                            1.0,
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    } else if let Some(fb) = brush_fallback.as_ref() {
                        let badge = D2D1_ROUNDED_RECT {
                            rect: icon_rect,
                            radiusX: 4.0,
                            radiusY: 4.0,
                        };
                        rt.FillRoundedRectangle(&badge, fb);
                        if let (Some(fmt), Some(tb)) = (self.badge_fmt.as_ref(), brush_text.as_ref())
                        {
                            let initial: String = item
                                .name
                                .trim()
                                .chars()
                                .find(|c| c.is_alphanumeric())
                                .or_else(|| item.name.trim().chars().next())
                                .unwrap_or('?')
                                .to_uppercase()
                                .collect();
                            let utf16: Vec<u16> = initial.encode_utf16().collect();
                            rt.DrawText(
                                &utf16,
                                fmt,
                                &icon_rect,
                                tb,
                                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );
                        }
                    }
                }
            }

            if let Err(err) = rt.EndDraw(None, None) {
                if err.code() == D2DERR_RECREATE_TARGET {
                    warn!("D2DERR_RECREATE_TARGET in overflow grid popup; dropping render target");
                    self.drop_d2d_resources();
                } else {
                    warn!(error = %err, "Overflow grid popup D2D EndDraw failed");
                }
            }
        }
    }
}

struct OverflowPopupGuard {
    hwnd: HWND,
}

impl Drop for OverflowPopupGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_OVERFLOW_TOOLTIP);
            if IsWindow(Some(self.hwnd)).as_bool() {
                let raw = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0)
                    as *mut RefCell<OverflowPopupState>;
                if !raw.is_null() {
                    let st = Box::from_raw(raw);
                    if let Ok(mut inner) = st.try_borrow_mut() {
                        inner.cancel_tooltip();
                        inner.drop_d2d_resources();
                    }
                    drop(st);
                }
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

fn client_coords_from_lparam(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

unsafe extern "system" fn overflow_popup_wnd_proc(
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
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.paint();
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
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
                    let scale = dpi_to_scale(st.dpi);
                    let hit = hit_test_overflow_grid_tile(
                        &st.layout,
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    );
                    let changed = hit != st.selected_idx;
                    st.selected_idx = hit;
                    st.schedule_tooltip_for_tile(hit);
                    changed
                } else {
                    false
                }
            } else {
                false
            };
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_OVERFLOW_TOOLTIP => {
            let _ = KillTimer(Some(hwnd), TIMER_OVERFLOW_TOOLTIP);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.tooltip_timer_armed = false;
                    if let Some(idx) = st.pending_tooltip_idx {
                        st.show_tooltip_for_tile(idx);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = ptr
                .as_ref()
                .and_then(|c| c.try_borrow_mut().ok())
                .map(|mut st| {
                    st.mouse_tracking = false;
                    st.cancel_tooltip();
                    st.selected_idx.take().is_some()
                        || st.pressed_idx.take().is_some()
                        || st.right_pressed_idx.take().is_some()
                })
                .unwrap_or(false);
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let (captured, repaint) = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = hit_test_overflow_grid_tile(
                        &st.layout,
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    );
                    let changed = hit != st.pressed_idx || hit != st.selected_idx;
                    st.pressed_idx = hit;
                    st.selected_idx = hit;
                    (hit.is_some(), changed)
                } else {
                    (false, false)
                }
            } else {
                (false, false)
            };
            if captured {
                let _ = SetCapture(hwnd);
            }
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    let prev_pressed = st.pressed_idx.take();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = hit_test_overflow_grid_tile(
                        &st.layout,
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    );
                    if let (Some(p), Some(h)) = (prev_pressed, hit) {
                        if p == h {
                            if let Some(item) = st.items.get(h) {
                                st.chosen = Some(PopupMenuCommand::InvokeOverflowIcon {
                                    index: item.index,
                                    right_click: false,
                                });
                                st.done = true;
                            }
                        }
                    }
                    prev_pressed.is_some()
                } else {
                    false
                }
            } else {
                false
            };
            if GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = hit_test_overflow_grid_tile(
                        &st.layout,
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    );
                    let changed = hit != st.right_pressed_idx || hit != st.selected_idx;
                    st.right_pressed_idx = hit;
                    st.selected_idx = hit;
                    changed
                } else {
                    false
                }
            } else {
                false
            };
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    let prev_pressed = st.right_pressed_idx.take();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = hit_test_overflow_grid_tile(
                        &st.layout,
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    );
                    if let (Some(p), Some(h)) = (prev_pressed, hit) {
                        if p == h {
                            if let Some(item) = st.items.get(h) {
                                st.chosen = Some(PopupMenuCommand::InvokeOverflowIcon {
                                    index: item.index,
                                    right_click: true,
                                });
                                st.done = true;
                            }
                        }
                    }
                    prev_pressed.is_some()
                } else {
                    false
                }
            } else {
                false
            };
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = ptr
                .as_ref()
                .and_then(|c| c.try_borrow_mut().ok())
                .map(|mut st| {
                    st.pressed_idx.take().is_some() || st.right_pressed_idx.take().is_some()
                })
                .unwrap_or(false);
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = (wparam.0 & 0xFFFF) as u16;
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    if vk == VK_ESCAPE.0 {
                        st.done = true;
                        false
                    } else if vk == VK_LEFT.0 {
                        st.selected_idx = move_grid_selection(
                            st.selected_idx,
                            st.items.len(),
                            st.layout.cols,
                            -1,
                            0,
                        );
                        true
                    } else if vk == VK_RIGHT.0 {
                        st.selected_idx = move_grid_selection(
                            st.selected_idx,
                            st.items.len(),
                            st.layout.cols,
                            1,
                            0,
                        );
                        true
                    } else if vk == VK_UP.0 {
                        st.selected_idx = move_grid_selection(
                            st.selected_idx,
                            st.items.len(),
                            st.layout.cols,
                            0,
                            -1,
                        );
                        true
                    } else if vk == VK_DOWN.0 {
                        st.selected_idx = move_grid_selection(
                            st.selected_idx,
                            st.items.len(),
                            st.layout.cols,
                            0,
                            1,
                        );
                        true
                    } else if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
                        if let Some(idx) = st.selected_idx {
                            if let Some(item) = st.items.get(idx) {
                                st.chosen = Some(PopupMenuCommand::InvokeOverflowIcon {
                                    index: item.index,
                                    right_click: false,
                                });
                                st.done = true;
                            }
                        }
                        false
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                let ptr =
                    GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
                if let Some(cell) = ptr.as_ref() {
                    if let Ok(mut st) = cell.try_borrow_mut() {
                        if st.ready_for_deactivate {
                            st.cancel_tooltip();
                            st.done = true;
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    st.done = true;
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Displays the compact Windows 11 Fluent icon-grid overflow popup modally and returns
/// the invoked icon command, if any.
///
/// Must be called OUTSIDE any `RefCell` borrow on `CoordinatorState`.
pub fn show_overflow_grid_popup(grid: &PendingOverflowGrid) -> Option<PopupMenuCommand> {
    ensure_overflow_popup_class_registered();

    let eff_dpi = grid.dpi.max(96);
    let scale = dpi_to_scale(eff_dpi);
    let eff_icon_size = if grid.icon_size_dip.is_finite() {
        grid.icon_size_dip.clamp(12.0, 28.0)
    } else {
        TILE_ICON_SIZE_DIP
    };
    let eff_tile_size = if grid.tile_size_dip.is_finite() {
        grid.tile_size_dip.clamp((eff_icon_size + 8.0).max(24.0), 48.0)
    } else {
        TILE_SIZE_DIP.max(eff_icon_size + 8.0)
    };
    let layout = compute_overflow_grid_layout_with_tile_size(grid.items.len(), eff_tile_size);
    let rect = compute_overflow_popup_rect(
        grid.monitor_bounds,
        grid.anchor_center_x,
        grid.anchor_top_y,
        dip_to_px(layout.width_dip, scale),
        dip_to_px(layout.height_dip, scale),
        scale,
    );

    let hinstance = unsafe { GetModuleHandleW(None).ok()? };
    // NO WS_EX_NOACTIVATE so WA_INACTIVE and keyboard navigation work natively.
    let ex_style = WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            OVERFLOW_POPUP_CLASS_NAME,
            w!("AuraBarOverflowGrid"),
            WS_POPUP,
            rect.left,
            rect.top,
            rect.width().max(1),
            rect.height().max(1),
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .ok()?
    };

    let mut popup_appearance = grid.appearance.clone();
    popup_appearance.show_border = true;
    popup_appearance.corner_radius_dip = 8.0;

    let tooltip = FluentTooltip::new(Rc::clone(&grid.render_ctx));
    let state = Box::new(RefCell::new(OverflowPopupState {
        hwnd,
        monitor_bounds: grid.monitor_bounds,
        dpi: eff_dpi,
        width_px: rect.width().max(1) as u32,
        height_px: rect.height().max(1) as u32,
        icon_size_dip: eff_icon_size,
        appearance: popup_appearance.clone(),
        render_ctx: Rc::clone(&grid.render_ctx),
        items: grid.items.clone(),
        layout,
        selected_idx: None,
        pressed_idx: None,
        right_pressed_idx: None,
        pending_tooltip_idx: None,
        tooltip_timer_armed: false,
        tooltip,
        mouse_tracking: false,
        ready_for_deactivate: false,
        done: false,
        chosen: None,
        target: None,
        tile_bitmaps: HashMap::new(),
        badge_fmt: None,
        empty_fmt: None,
    }));
    let raw_state = Box::into_raw(state);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_state as isize);
    }
    let _guard = OverflowPopupGuard { hwnd };

    apply_segment_backdrop(hwnd, &popup_appearance);

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    force_foreground_window(hwnd);

    unsafe {
        if let Some(cell) = (raw_state as *const RefCell<OverflowPopupState>).as_ref() {
            if let Ok(mut st) = cell.try_borrow_mut() {
                st.ready_for_deactivate = true;
            }
        }
    }

    let mut msg = MSG::default();
    loop {
        let is_done = unsafe {
            (raw_state as *const RefCell<OverflowPopupState>)
                .as_ref()
                .and_then(|c| c.try_borrow().ok())
                .is_some_and(|st| st.done)
        };
        if is_done {
            break;
        }

        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            if msg.message == WM_QUIT {
                unsafe {
                    PostQuitMessage(msg.wParam.0 as i32);
                }
            }
            break;
        }

        if msg.hwnd != hwnd
            && matches!(
                msg.message,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN
            )
        {
            break;
        }

        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe {
        (raw_state as *const RefCell<OverflowPopupState>)
            .as_ref()
            .and_then(|c| c.try_borrow_mut().ok())
            .and_then(|mut st| {
                st.cancel_tooltip();
                st.chosen.take()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_layout_columns_rows_and_hit_testing() {
        let empty = compute_overflow_grid_layout(0);
        assert_eq!(empty.cols, 0);
        assert_eq!(empty.rows, 0);
        assert!(empty.tile_rects_dip.is_empty());
        assert_eq!(hit_test_overflow_grid_tile(&empty, 10.0, 10.0), None);

        let one = compute_overflow_grid_layout(1);
        assert_eq!(one.cols, 1);
        assert_eq!(one.rows, 1);
        assert_eq!(one.width_dip, 46.0); // 6*2 + 34
        assert_eq!(one.height_dip, 46.0);
        assert_eq!(hit_test_overflow_grid_tile(&one, 23.0, 23.0), Some(0));
        assert_eq!(hit_test_overflow_grid_tile(&one, 4.0, 23.0), None);

        let two = compute_overflow_grid_layout(2);
        assert_eq!(two.cols, 2);
        assert_eq!(two.rows, 1);
        assert_eq!(two.width_dip, 83.0); // 6*2 + 34*2 + 3
        assert_eq!(two.height_dip, 46.0);

        let three = compute_overflow_grid_layout(3);
        assert_eq!(three.cols, 3);
        assert_eq!(three.rows, 1);
        assert_eq!(three.width_dip, 120.0); // 6*2 + 34*3 + 3*2

        let four = compute_overflow_grid_layout(4);
        assert_eq!(four.cols, 4);
        assert_eq!(four.rows, 1);
        assert_eq!(four.width_dip, 157.0); // 6*2 + 34*4 + 3*3
        assert_eq!(four.height_dip, 46.0);

        let five = compute_overflow_grid_layout(5);
        assert_eq!(five.cols, 4);
        assert_eq!(five.rows, 2);
        assert_eq!(five.width_dip, 157.0);
        assert_eq!(five.height_dip, 83.0); // 6*2 + 34*2 + 3
        // Tile 0: [6..40, 6..40], gap [40..43], Tile 1: [43..77, 6..40], Tile 4: [6..40, 43..77]
        assert_eq!(hit_test_overflow_grid_tile(&five, 6.0, 6.0), Some(0));
        assert_eq!(hit_test_overflow_grid_tile(&five, 39.9, 39.9), Some(0));
        assert_eq!(hit_test_overflow_grid_tile(&five, 41.0, 20.0), None);
        assert_eq!(hit_test_overflow_grid_tile(&five, 43.0, 20.0), Some(1));
        assert_eq!(hit_test_overflow_grid_tile(&five, 20.0, 41.0), None);
        assert_eq!(hit_test_overflow_grid_tile(&five, 20.0, 43.0), Some(4));
        assert_eq!(hit_test_overflow_grid_tile(&five, 50.0, 50.0), None);

        let eight = compute_overflow_grid_layout(8);
        assert_eq!(eight.cols, 4);
        assert_eq!(eight.rows, 2);
        let nine = compute_overflow_grid_layout(9);
        assert_eq!(nine.cols, 4);
        assert_eq!(nine.rows, 3);
        assert_eq!(nine.height_dip, 120.0); // 6*2 + 34*3 + 3*2

        // Custom tile size layout (e.g. 40 DIP tiles).
        let custom = compute_overflow_grid_layout_with_tile_size(4, 40.0);
        assert_eq!(custom.width_dip, 181.0); // 6*2 + 40*4 + 3*3
        assert_eq!(custom.height_dip, 52.0); // 6*2 + 40

        // Pixel snapping aligns icon coordinates and size to exact physical pixels.
        for scale in [1.0_f32, 1.25, 1.5, 2.0] {
            let tile = [6.0, 6.0, 40.0, 40.0];
            let snapped = snap_icon_rect_dip(tile, 16.0, scale);
            for coord in snapped {
                let px = coord * scale;
                assert!(
                    (px - px.round()).abs() < 1e-4,
                    "Expected whole physical pixel at scale {scale}, got {px} (coord={coord})"
                );
            }
            assert!(((snapped[2] - snapped[0]) * scale - (16.0 * scale).round()).abs() < 1e-4);
            assert!(((snapped[3] - snapped[1]) * scale - (16.0 * scale).round()).abs() < 1e-4);
        }

        // Keyboard movement on 5-item ragged 4-column grid.
        assert_eq!(move_grid_selection(None, 5, 4, 1, 0), Some(0));
        assert_eq!(move_grid_selection(None, 5, 4, -1, 0), Some(4));
        assert_eq!(move_grid_selection(Some(0), 5, 4, 1, 0), Some(1));
        assert_eq!(move_grid_selection(Some(4), 5, 4, 1, 0), Some(0));
        assert_eq!(move_grid_selection(Some(0), 5, 4, -1, 0), Some(4));
        assert_eq!(move_grid_selection(Some(0), 5, 4, 0, 1), Some(4));
        assert_eq!(move_grid_selection(Some(2), 5, 4, 0, 1), Some(4)); // clamped to last item
        assert_eq!(move_grid_selection(Some(4), 5, 4, 0, -1), Some(0));
    }

    #[test]
    fn overflow_popup_positioning_primary_and_secondary_monitors() {
        let primary = RectPx::new(0, 0, 1920, 1080);
        let centered = compute_overflow_popup_rect(primary, 1700, 1026, 188, 100, 1.0);
        assert_eq!(centered.left, 1606);
        assert_eq!(centered.right, 1794);
        assert_eq!(centered.bottom, 1018);
        assert_eq!(centered.top, 918);

        // Right edge clamp on primary monitor.
        let clamped_primary = compute_overflow_popup_rect(primary, 1910, 1026, 188, 100, 1.0);
        assert_eq!(clamped_primary.right, 1914);
        assert_eq!(clamped_primary.left, 1726);

        // Negative-origin HiDPI secondary monitor at 150%.
        let secondary = RectPx::new(-1920, 0, 0, 1080);
        let w_px = dip_to_px(188.0, 1.5);
        let h_px = dip_to_px(100.0, 1.5);
        let sec_placed = compute_overflow_popup_rect(secondary, -10, 1010, w_px, h_px, 1.5);
        assert_eq!(sec_placed.right, -9); // 6 DIP * 1.5 = 9px margin
        assert_eq!(sec_placed.left, -9 - w_px);
        assert_eq!(sec_placed.bottom, 1010 - 12); // 8 DIP * 1.5 = 12px gap
        assert_eq!(sec_placed.top, sec_placed.bottom - h_px);
    }
}
