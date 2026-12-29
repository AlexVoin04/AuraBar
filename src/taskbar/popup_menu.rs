//! Native dark Windows 11 Fluent popup menu rendered with Direct2D + DirectWrite + DWM Acrylic.
//!
//! Replaces Win32 `CreatePopupMenu` / `TrackPopupMenuEx` everywhere in AuraBar (app right-click
//! menus with Jump Lists, grouped-window picker, and empty-taskbar context menu).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::Once;

use tracing::warn;
use windows::core::{PCWSTR, w};
use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
    D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
    D2D1_ELLIPSE, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, ID2D1Bitmap, ID2D1HwndRenderTarget,
    ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{DWRITE_MEASURING_MODE_NATURAL, IDWriteTextFormat};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, HBRUSH, InvalidateRect, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_DOWN,
    VK_END, VK_ESCAPE, VK_HOME, VK_RETURN, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, IDC_ARROW, IsWindow, LoadCursorW, MSG,
    PostQuitMessage, RegisterClassExW, SW_SHOW, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    WA_INACTIVE, WM_ACTIVATE, WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCLBUTTONDOWN,
    WM_NCRBUTTONDOWN, WM_PAINT, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::config::{AppearanceConfig, BackdropMode, ColorRgba};
use crate::render::RenderContext;
use crate::render::icons::IconImage;
use crate::settings_ui::is_settings_available;
use crate::taskbar::jumplist::JumpListLaunchTarget;
use crate::win32::dpi::{dip_to_px, dpi_to_scale, px_to_dip};
use crate::win32::dwm::apply_segment_backdrop;
use crate::win32::monitor::RectPx;
use crate::win32::window_util::force_foreground_window;

const POPUP_CLASS_NAME: PCWSTR = w!("AuraBarPopupMenuWindow");
static REGISTER_POPUP_CLASS: Once = Once::new();

thread_local! {
    static ACTIVE_POPUP_MENU_HWND: Cell<isize> = const { Cell::new(0) };
}

/// Returns `true` when an `AuraBarPopupMenuWindow` modal popup menu is currently open.
pub fn is_popup_menu_open() -> bool {
    ACTIVE_POPUP_MENU_HWND.with(Cell::get) != 0
}

const PAD_X_DIP: f32 = 5.0;
const PAD_Y_DIP: f32 = 5.0;
const HEADER_HEIGHT_DIP: f32 = 26.0;
const ITEM_HEIGHT_DIP: f32 = 34.0;
const SEPARATOR_HEIGHT_DIP: f32 = 9.0;
const ICON_SIZE_DIP: f32 = 16.0;
const ICON_LEFT_PAD_DIP: f32 = 10.0;
const TEXT_GAP_DIP: f32 = 10.0;
const TEXT_RIGHT_PAD_DIP: f32 = 12.0;
const SCROLLBAR_GUTTER_DIP: f32 = 6.0;
const MIN_MENU_WIDTH_DIP: f32 = 224.0;
const MIN_HEADER_MENU_WIDTH_DIP: f32 = 264.0;
const MAX_MENU_WIDTH_DIP: f32 = 332.0;
const POPUP_GAP_ABOVE_SEGMENT_DIP: f32 = 6.0;
const POPUP_MONITOR_MARGIN_DIP: f32 = 8.0;
const SCROLL_STEP_DIP: f32 = ITEM_HEIGHT_DIP * 1.5;

macro_rules! pt2 {
    ($x:expr, $y:expr) => {{
        let mut p = D2D1_ELLIPSE::default().point;
        p.X = $x;
        p.Y = $y;
        p
    }};
}

#[derive(Debug, Clone)]
pub enum PopupMenuCommand {
    ActivateWindow(isize),
    LaunchApp(String),
    LaunchJumpListItem(JumpListLaunchTarget),
    LaunchTaskManager,
    LaunchResourceMonitor,
    ToggleMonitorFlyout,
    TogglePin(String),
    CloseWindows(Vec<isize>),
    ToggleMute,
    OpenSettingsUri(String),
    SelectKeyboardLayout { hkl_raw: isize, target_hwnd_raw: isize },
    InvokeOverflowIcon { index: usize, right_click: bool },
    DisableLeftSegment,
    OpenSettings,
    OpenMonitorSettings,
    ExitAuraBar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuGlyph {
    Pin,
    Unpin,
    Close,
    TaskManager,
    MonitorChart,
    ResourceMonitor,
    Settings,
    Exit,
    AppFallback,
    Volume,
    VolumeMute,
    Mixer,
    Network,
    Clock,
    Check,
}

#[derive(Clone)]
pub enum MenuRowIcon {
    Bitmap(Rc<IconImage>),
    Glyph(MenuGlyph),
    None,
}

#[derive(Clone)]
pub enum MenuRow {
    Header(String),
    Separator,
    Item {
        label: String,
        icon: MenuRowIcon,
        command: PopupMenuCommand,
        checked: bool,
        enabled: bool,
    },
}

pub struct PendingPopupMenu {
    pub hmonitor_raw: isize,
    pub monitor_bounds: RectPx,
    pub dpi: u32,
    pub anchor_center_x: i32,
    pub anchor_top_y: i32,
    pub appearance: AppearanceConfig,
    pub render_ctx: Rc<RenderContext>,
    pub rows: Vec<MenuRow>,
}

#[derive(Debug, Clone, Copy)]
struct RowBand {
    top_dip: f32,
    bottom_dip: f32,
}

fn row_height_dip(row: &MenuRow) -> f32 {
    match row {
        MenuRow::Header(_) => HEADER_HEIGHT_DIP,
        MenuRow::Separator => SEPARATOR_HEIGHT_DIP,
        MenuRow::Item { .. } => ITEM_HEIGHT_DIP,
    }
}

fn build_row_bands(rows: &[MenuRow]) -> (Vec<RowBand>, f32) {
    let mut y = PAD_Y_DIP;
    let mut bands = Vec::with_capacity(rows.len());
    for row in rows {
        let h = row_height_dip(row);
        bands.push(RowBand {
            top_dip: y,
            bottom_dip: y + h,
        });
        y += h;
    }
    (bands, y + PAD_Y_DIP)
}

/// Computes desired popup width and content height in DIP from the menu rows.
pub fn compute_menu_content_size_dip(rows: &[MenuRow]) -> (f32, f32) {
    let (_, content_h) = build_row_bands(rows);
    let has_header = rows.iter().any(|r| matches!(r, MenuRow::Header(_)));
    let max_chars = rows
        .iter()
        .map(|r| match r {
            MenuRow::Header(s) => s.chars().count(),
            MenuRow::Item { label, .. } => label.chars().count(),
            MenuRow::Separator => 0,
        })
        .max()
        .unwrap_or(0);
    let estimated_w = PAD_X_DIP * 2.0
        + ICON_LEFT_PAD_DIP
        + ICON_SIZE_DIP
        + TEXT_GAP_DIP
        + max_chars as f32 * 7.1
        + TEXT_RIGHT_PAD_DIP;
    let min_w = if has_header {
        MIN_HEADER_MENU_WIDTH_DIP
    } else {
        MIN_MENU_WIDTH_DIP
    };
    let width = estimated_w.clamp(min_w, MAX_MENU_WIDTH_DIP);
    (width, content_h.max(PAD_Y_DIP * 2.0 + ITEM_HEIGHT_DIP))
}

/// Positions the popup strictly above `anchor_top_y`, centered over `anchor_center_x`,
/// clamped inside `monitor_bounds`. Returns `(rect_px, scrollable)`.
pub fn compute_popup_menu_rect(
    monitor_bounds: RectPx,
    anchor_center_x: i32,
    anchor_top_y: i32,
    desired_width_px: i32,
    desired_height_px: i32,
    scale: f32,
) -> (RectPx, bool) {
    let eff_scale = if scale > 0.0 { scale } else { 1.0 };
    let margin = dip_to_px(POPUP_MONITOR_MARGIN_DIP, eff_scale).max(4);
    let gap = dip_to_px(POPUP_GAP_ABOVE_SEGMENT_DIP, eff_scale).max(2);

    let safe_left = monitor_bounds.left + margin;
    let safe_right = (monitor_bounds.right - margin).max(safe_left + 1);
    let safe_top = monitor_bounds.top + margin;
    let safe_bottom = (monitor_bounds.bottom - margin).max(safe_top + 1);

    let max_w = (safe_right - safe_left).max(1);
    let width = desired_width_px.max(1).min(max_w);

    let ideal_bottom = (anchor_top_y - gap).min(safe_bottom).max(safe_top + 1);
    let max_h = (ideal_bottom - safe_top).max(1);
    let scrollable = desired_height_px > max_h;
    let height = desired_height_px.max(1).min(max_h);

    let ideal_left = anchor_center_x - width / 2;
    let left = ideal_left.max(safe_left).min(safe_right - width);
    let bottom = ideal_bottom;
    let top = (bottom - height).max(safe_top);

    (RectPx::new(left, top, left + width, bottom), scrollable)
}

fn is_row_enabled_item(row: &MenuRow) -> bool {
    matches!(row, MenuRow::Item { enabled: true, .. })
}

/// Returns the first or last selectable enabled item index.
pub fn first_or_last_enabled_row(rows: &[MenuRow], first: bool) -> Option<usize> {
    if first {
        rows.iter().position(is_row_enabled_item)
    } else {
        rows.iter().rposition(is_row_enabled_item)
    }
}

/// Advances keyboard selection forward or backward across enabled menu items, wrapping cleanly.
pub fn next_enabled_row(rows: &[MenuRow], current: Option<usize>, forward: bool) -> Option<usize> {
    if rows.is_empty() {
        return None;
    }
    let start = match current {
        Some(idx) if idx < rows.len() => idx,
        _ => return first_or_last_enabled_row(rows, forward),
    };
    let len = rows.len();
    for step in 1..=len {
        let idx = if forward {
            (start + step) % len
        } else {
            (start + len - step) % len
        };
        if is_row_enabled_item(&rows[idx]) {
            return Some(idx);
        }
    }
    None
}

fn ensure_popup_class_registered() {
    REGISTER_POPUP_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(popup_wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: POPUP_CLASS_NAME,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            warn!("RegisterClassExW(AuraBarPopupMenuWindow) returned 0");
        }
    });
}

struct PopupMenuState {
    hwnd: HWND,
    dpi: u32,
    width_px: u32,
    height_px: u32,
    appearance: AppearanceConfig,
    render_ctx: Rc<RenderContext>,
    rows: Vec<MenuRow>,
    bands: Vec<RowBand>,
    content_height_dip: f32,
    scrollable: bool,
    scroll_offset_dip: f32,
    selected_idx: Option<usize>,
    pressed_idx: Option<usize>,
    mouse_tracking: bool,
    ready_for_deactivate: bool,
    done: bool,
    chosen: Option<PopupMenuCommand>,
    target: Option<ID2D1HwndRenderTarget>,
    row_bitmaps: HashMap<usize, ID2D1Bitmap>,
    item_fmt: Option<IDWriteTextFormat>,
    header_fmt: Option<IDWriteTextFormat>,
}

impl PopupMenuState {
    fn drop_d2d_resources(&mut self) {
        self.row_bitmaps.clear();
        self.target = None;
        self.item_fmt = None;
        self.header_fmt = None;
    }

    fn viewport_height_dip(&self) -> f32 {
        px_to_dip(self.height_px as i32, dpi_to_scale(self.dpi))
    }

    fn width_dip(&self) -> f32 {
        px_to_dip(self.width_px as i32, dpi_to_scale(self.dpi))
    }

    fn max_scroll_dip(&self) -> f32 {
        (self.content_height_dip - self.viewport_height_dip()).max(0.0)
    }

    fn clamp_scroll(&mut self) {
        let max_s = self.max_scroll_dip();
        self.scroll_offset_dip = self.scroll_offset_dip.clamp(0.0, max_s);
    }

    fn ensure_row_visible(&mut self, idx: usize) {
        let Some(band) = self.bands.get(idx) else {
            return;
        };
        let vh = self.viewport_height_dip();
        let top_limit = self.scroll_offset_dip + PAD_Y_DIP;
        let bottom_limit = self.scroll_offset_dip + vh - PAD_Y_DIP;
        if band.top_dip < top_limit {
            self.scroll_offset_dip = (band.top_dip - PAD_Y_DIP).max(0.0);
        } else if band.bottom_dip > bottom_limit {
            self.scroll_offset_dip = band.bottom_dip + PAD_Y_DIP - vh;
        }
        self.clamp_scroll();
    }

    fn hit_test_item(&self, x_dip: f32, y_dip: f32) -> Option<usize> {
        let w = self.width_dip();
        let h = self.viewport_height_dip();
        if x_dip < PAD_X_DIP || x_dip >= w - PAD_X_DIP || y_dip < PAD_Y_DIP || y_dip >= h - PAD_Y_DIP
        {
            return None;
        }
        let doc_y = y_dip + self.scroll_offset_dip;
        for (idx, (row, band)) in self.rows.iter().zip(&self.bands).enumerate() {
            if is_row_enabled_item(row) && doc_y >= band.top_dip && doc_y < band.bottom_dip {
                return Some(idx);
            }
        }
        None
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
            self.row_bitmaps.clear();
            self.target = Some(rt);
        }
        if self.item_fmt.is_none() {
            self.item_fmt = self.render_ctx.create_label_text_format(13.0, false).ok();
        }
        if self.header_fmt.is_none() {
            self.header_fmt = self.render_ctx.create_label_text_format(11.5, true).ok();
        }
        self.target.clone()
    }

    fn get_or_upload_bitmap(&mut self, rt: &ID2D1HwndRenderTarget, idx: usize, img: &IconImage) -> Option<ID2D1Bitmap> {
        if let Some(bmp) = self.row_bitmaps.get(&idx) {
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
            rt.CreateBitmap(size, Some(img.bgra_premultiplied.as_ptr().cast()), pitch, &props)
                .ok()?
        };
        self.row_bitmaps.insert(idx, bmp.clone());
        Some(bmp)
    }

    fn paint(&mut self) {
        let Some(rt) = self.ensure_target() else {
            return;
        };

        // Upload any needed bitmaps before BeginDraw.
        let mut bitmaps: Vec<Option<ID2D1Bitmap>> = Vec::with_capacity(self.rows.len());
        for idx in 0..self.rows.len() {
            let bmp = match &self.rows[idx] {
                MenuRow::Item {
                    icon: MenuRowIcon::Bitmap(img),
                    ..
                } => {
                    let img_rc = Rc::clone(img);
                    self.get_or_upload_bitmap(&rt, idx, &img_rc)
                }
                _ => None,
            };
            bitmaps.push(bmp);
        }

        let width_dip = self.width_dip();
        let height_dip = self.viewport_height_dip();
        let dark = self.appearance.dark_mode;
        let clear_color = compute_popup_clear_color(&self.appearance);

        let text_primary = if dark {
            rgba_f(0.96, 0.97, 0.99, 0.97)
        } else {
            rgba_f(0.08, 0.09, 0.13, 0.97)
        };
        let text_muted = if dark {
            rgba_f(0.80, 0.83, 0.89, 0.66)
        } else {
            rgba_f(0.24, 0.27, 0.34, 0.72)
        };
        let text_disabled = if dark {
            rgba_f(0.80, 0.82, 0.88, 0.38)
        } else {
            rgba_f(0.20, 0.22, 0.28, 0.40)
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
        let hairline = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.12)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.10)
        };
        let sep_color = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.13)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.12)
        };
        let scrollbar_color = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.28)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.24)
        };
        let accent = ColorRgba::parse_hex(&self.appearance.accent_color, Some(0.98))
            .unwrap_or(ColorRgba {
                r: 0x60,
                g: 0xCD,
                b: 0xFF,
                a: 0xFA,
            })
            .to_d2d_straight();

        let text_opts = D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT;
        let right_inset = if self.scrollable {
            PAD_X_DIP + SCROLLBAR_GUTTER_DIP
        } else {
            PAD_X_DIP
        };
        let scroll_y = self.scroll_offset_dip;
        let clip_rect = D2D_RECT_F {
            left: 1.0,
            top: PAD_Y_DIP - 1.0,
            right: (width_dip - 1.0).max(1.0),
            bottom: (height_dip - PAD_Y_DIP + 1.0).max(PAD_Y_DIP),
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

            let brush_text = rt.CreateSolidColorBrush(&text_primary, None).ok();
            let brush_muted = rt.CreateSolidColorBrush(&text_muted, None).ok();
            let brush_disabled = rt.CreateSolidColorBrush(&text_disabled, None).ok();
            let brush_hover = rt.CreateSolidColorBrush(&hover_bg, None).ok();
            let brush_press = rt.CreateSolidColorBrush(&press_bg, None).ok();
            let brush_sep = rt.CreateSolidColorBrush(&sep_color, None).ok();
            let brush_accent = rt.CreateSolidColorBrush(&accent, None).ok();
            let brush_scroll = rt.CreateSolidColorBrush(&scrollbar_color, None).ok();

            rt.PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);

            for (idx, (row, band)) in self.rows.iter().zip(&self.bands).enumerate() {
                let top = band.top_dip - scroll_y;
                let bottom = band.bottom_dip - scroll_y;
                if bottom < clip_rect.top || top > clip_rect.bottom {
                    continue;
                }

                match row {
                    MenuRow::Header(title) => {
                        if let (Some(fmt), Some(brush)) =
                            (self.header_fmt.as_ref(), brush_muted.as_ref())
                        {
                            let tr = D2D_RECT_F {
                                left: PAD_X_DIP + ICON_LEFT_PAD_DIP,
                                top,
                                right: (width_dip - right_inset - TEXT_RIGHT_PAD_DIP)
                                    .max(PAD_X_DIP + ICON_LEFT_PAD_DIP),
                                bottom,
                            };
                            let utf16: Vec<u16> = title.encode_utf16().collect();
                            rt.DrawText(
                                &utf16,
                                fmt,
                                &tr,
                                brush,
                                text_opts,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );
                        }
                    }
                    MenuRow::Separator => {
                        if let Some(sb) = brush_sep.as_ref() {
                            let y = ((top + bottom) * 0.5).floor() + 0.5;
                            let p0 = pt2!(PAD_X_DIP + 10.0, y);
                            let p1 = pt2!((width_dip - right_inset - 10.0).max(PAD_X_DIP + 10.0), y);
                            rt.DrawLine(p0, p1, sb, 1.0, None);
                        }
                    }
                    MenuRow::Item {
                        label,
                        icon,
                        checked,
                        enabled,
                        ..
                    } => {
                        let row_right = (width_dip - right_inset).max(PAD_X_DIP + 1.0);
                        let is_selected = *enabled && self.selected_idx == Some(idx);
                        let is_pressed = *enabled && self.pressed_idx == Some(idx);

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
                                    left: PAD_X_DIP,
                                    top: top + 1.0,
                                    right: row_right,
                                    bottom: bottom - 1.0,
                                },
                                radiusX: 5.0,
                                radiusY: 5.0,
                            };
                            rt.FillRoundedRectangle(&pill, bg_brush);
                        }

                        if *checked {
                            if let Some(ab) = brush_accent.as_ref() {
                                let indicator_h = 14.0;
                                let iy = top + (bottom - top - indicator_h) * 0.5;
                                let pill = D2D1_ROUNDED_RECT {
                                    rect: D2D_RECT_F {
                                        left: PAD_X_DIP + 2.0,
                                        top: iy,
                                        right: PAD_X_DIP + 5.0,
                                        bottom: iy + indicator_h,
                                    },
                                    radiusX: 1.5,
                                    radiusY: 1.5,
                                };
                                rt.FillRoundedRectangle(&pill, ab);
                            }
                        }

                        let icon_left = PAD_X_DIP + ICON_LEFT_PAD_DIP;
                        let icon_top = top + (bottom - top - ICON_SIZE_DIP) * 0.5;
                        let icon_rect = D2D_RECT_F {
                            left: icon_left,
                            top: icon_top,
                            right: icon_left + ICON_SIZE_DIP,
                            bottom: icon_top + ICON_SIZE_DIP,
                        };
                        let fg_brush = if *enabled {
                            brush_text.as_ref()
                        } else {
                            brush_disabled.as_ref()
                        };
                        let opacity = if *enabled { 1.0 } else { 0.45 };

                        match icon {
                            MenuRowIcon::Bitmap(_) => {
                                if let Some(bmp) = bitmaps.get(idx).and_then(|o| o.as_ref()) {
                                    rt.DrawBitmap(
                                        bmp,
                                        Some(&icon_rect),
                                        opacity,
                                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                        None,
                                    );
                                }
                            }
                            MenuRowIcon::Glyph(glyph) => {
                                if let Some(fb) = fg_brush {
                                    draw_menu_glyph(
                                        &rt,
                                        icon_rect,
                                        *glyph,
                                        fb,
                                        brush_accent.as_ref().unwrap_or(fb),
                                    );
                                }
                            }
                            MenuRowIcon::None => {}
                        }

                        let text_left = icon_rect.right + TEXT_GAP_DIP;
                        let text_right = (row_right - TEXT_RIGHT_PAD_DIP).max(text_left + 1.0);
                        if let (Some(fmt), Some(tb)) = (self.item_fmt.as_ref(), fg_brush) {
                            let text_rect = D2D_RECT_F {
                                left: text_left,
                                top,
                                right: text_right,
                                bottom,
                            };
                            let utf16: Vec<u16> = label.encode_utf16().collect();
                            rt.DrawText(
                                &utf16,
                                fmt,
                                &text_rect,
                                tb,
                                text_opts,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );
                        }
                    }
                }
            }

            rt.PopAxisAlignedClip();

            if self.scrollable {
                if let Some(sb) = brush_scroll.as_ref() {
                    let track_top = PAD_Y_DIP + 4.0;
                    let track_bottom = (height_dip - PAD_Y_DIP - 4.0).max(track_top + 1.0);
                    let track_h = track_bottom - track_top;
                    let ratio = (height_dip / self.content_height_dip.max(1.0)).clamp(0.1, 1.0);
                    let thumb_h = (track_h * ratio).max(20.0).min(track_h);
                    let max_s = self.max_scroll_dip().max(1.0);
                    let frac = (self.scroll_offset_dip / max_s).clamp(0.0, 1.0);
                    let thumb_top = track_top + (track_h - thumb_h) * frac;
                    let thumb = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: width_dip - 6.0,
                            top: thumb_top,
                            right: width_dip - 3.0,
                            bottom: thumb_top + thumb_h,
                        },
                        radiusX: 1.5,
                        radiusY: 1.5,
                    };
                    rt.FillRoundedRectangle(&thumb, sb);
                }
            }

            if let Err(err) = rt.EndDraw(None, None) {
                if err.code() == D2DERR_RECREATE_TARGET {
                    warn!("D2DERR_RECREATE_TARGET in popup menu; dropping render target");
                    self.drop_d2d_resources();
                } else {
                    warn!(error = %err, "Popup menu D2D EndDraw failed");
                }
            }
        }
    }
}

struct PopupWindowGuard {
    hwnd: HWND,
}

impl Drop for PopupWindowGuard {
    fn drop(&mut self) {
        ACTIVE_POPUP_MENU_HWND.with(|c| {
            if c.get() == self.hwnd.0 as isize {
                c.set(0);
            }
        });
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let raw = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0)
                    as *mut RefCell<PopupMenuState>;
                // Drop D2D render target, bitmaps, and text formats before DestroyWindow.
                if !raw.is_null() {
                    let st = Box::from_raw(raw);
                    if let Ok(mut inner) = st.try_borrow_mut() {
                        inner.drop_d2d_resources();
                    }
                    drop(st);
                }
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// Displays the dark Win11 Fluent popup menu modally and returns the selected command, if any.
///
/// Must be called OUTSIDE any `RefCell` borrow on `CoordinatorState`.
pub fn show_fluent_popup_menu(menu: &PendingPopupMenu) -> Option<PopupMenuCommand> {
    if menu.rows.is_empty() {
        return None;
    }

    ensure_popup_class_registered();

    let scale = dpi_to_scale(menu.dpi);
    let (content_w_dip, content_h_dip) = compute_menu_content_size_dip(&menu.rows);
    let (bands, _) = build_row_bands(&menu.rows);

    let desired_w_px = dip_to_px(content_w_dip, scale).max(160);
    let desired_h_px = dip_to_px(content_h_dip, scale).max(40);
    let (rect, scrollable) = compute_popup_menu_rect(
        menu.monitor_bounds,
        menu.anchor_center_x,
        menu.anchor_top_y,
        desired_w_px,
        desired_h_px,
        scale,
    );
    let final_w_px = if scrollable {
        let extra = dip_to_px(SCROLLBAR_GUTTER_DIP, scale);
        compute_popup_menu_rect(
            menu.monitor_bounds,
            menu.anchor_center_x,
            menu.anchor_top_y,
            desired_w_px + extra,
            desired_h_px,
            scale,
        )
        .0
        .width()
    } else {
        rect.width()
    };
    let final_rect = compute_popup_menu_rect(
        menu.monitor_bounds,
        menu.anchor_center_x,
        menu.anchor_top_y,
        final_w_px,
        desired_h_px,
        scale,
    )
    .0;

    let hinstance = unsafe { GetModuleHandleW(None).ok()? };
    // NO WS_EX_NOACTIVATE so WA_INACTIVE and Esc/arrows/Enter work natively.
    let ex_style = WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            POPUP_CLASS_NAME,
            w!("AuraBarMenu"),
            WS_POPUP,
            final_rect.left,
            final_rect.top,
            final_rect.width().max(1),
            final_rect.height().max(1),
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .ok()?
    };

    let mut menu_appearance = menu.appearance.clone();
    menu_appearance.show_border = true;
    menu_appearance.corner_radius_dip = 8.0;

    let state = Box::new(RefCell::new(PopupMenuState {
        hwnd,
        dpi: menu.dpi.max(96),
        width_px: final_rect.width().max(1) as u32,
        height_px: final_rect.height().max(1) as u32,
        appearance: menu_appearance.clone(),
        render_ctx: Rc::clone(&menu.render_ctx),
        rows: menu.rows.clone(),
        bands,
        content_height_dip: content_h_dip,
        scrollable,
        scroll_offset_dip: 0.0,
        selected_idx: None,
        pressed_idx: None,
        mouse_tracking: false,
        ready_for_deactivate: false,
        done: false,
        chosen: None,
        target: None,
        row_bitmaps: HashMap::new(),
        item_fmt: None,
        header_fmt: None,
    }));
    let raw_state = Box::into_raw(state);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_state as isize);
    }
    ACTIVE_POPUP_MENU_HWND.with(|c| c.set(hwnd.0 as isize));
    let _guard = PopupWindowGuard { hwnd };

    apply_segment_backdrop(hwnd, &menu_appearance);

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    force_foreground_window(hwnd);

    unsafe {
        if let Some(cell) = (raw_state as *const RefCell<PopupMenuState>).as_ref() {
            if let Ok(mut st) = cell.try_borrow_mut() {
                st.ready_for_deactivate = true;
            }
        }
    }

    let mut msg = MSG::default();
    loop {
        let is_done = unsafe {
            (raw_state as *const RefCell<PopupMenuState>)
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
        (raw_state as *const RefCell<PopupMenuState>)
            .as_ref()
            .and_then(|c| c.try_borrow_mut().ok())
            .and_then(|mut st| st.chosen.take())
    }
}

fn client_coords_from_lparam(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

unsafe extern "system" fn popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _hdc = BeginPaint(hwnd, &mut ps);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupMenuState>;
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
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupMenuState>;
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
                    let hit = st.hit_test_item(px_to_dip(cx, scale), px_to_dip(cy, scale));
                    if hit != st.selected_idx {
                        st.selected_idx = hit;
                        true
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
        WM_MOUSELEAVE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupMenuState>;
            let repaint = ptr
                .as_ref()
                .and_then(|c| c.try_borrow_mut().ok())
                .map(|mut st| {
                    st.mouse_tracking = false;
                    st.selected_idx.take().is_some() || st.pressed_idx.take().is_some()
                })
                .unwrap_or(false);
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupMenuState>;
            let (captured, repaint) = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let scale = dpi_to_scale(st.dpi);
                    let hit = st.hit_test_item(px_to_dip(cx, scale), px_to_dip(cy, scale));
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
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupMenuState>;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let prev_pressed = st.pressed_idx.take();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = st.hit_test_item(px_to_dip(cx, scale), px_to_dip(cy, scale));
                    if let (Some(p), Some(h)) = (prev_pressed, hit) {
                        if p == h {
                            if let Some(MenuRow::Item {
                                command,
                                enabled: true,
                                ..
                            }) = st.rows.get(h)
                            {
                                st.chosen = Some(command.clone());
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
        WM_RBUTTONUP => {
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupMenuState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let scale = dpi_to_scale(st.dpi);
                    if let Some(h) = st.hit_test_item(px_to_dip(cx, scale), px_to_dip(cy, scale)) {
                        if let Some(MenuRow::Item {
                            command: PopupMenuCommand::InvokeOverflowIcon { index, .. },
                            enabled: true,
                            ..
                        }) = st.rows.get(h)
                        {
                            st.chosen = Some(PopupMenuCommand::InvokeOverflowIcon {
                                index: *index,
                                right_click: true,
                            });
                            st.done = true;
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupMenuState>;
            let repaint = ptr
                .as_ref()
                .and_then(|c| c.try_borrow_mut().ok())
                .map(|mut st| st.pressed_idx.take().is_some())
                .unwrap_or(false);
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16 as f32;
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupMenuState>;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if !st.scrollable {
                        false
                    } else {
                        let old = st.scroll_offset_dip;
                        let step = -(delta / 120.0) * SCROLL_STEP_DIP;
                        st.scroll_offset_dip += step;
                        st.clamp_scroll();
                        (st.scroll_offset_dip - old).abs() > 0.01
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
        WM_KEYDOWN => {
            let vk = (wparam.0 & 0xFFFF) as u16;
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupMenuState>;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if vk == VK_ESCAPE.0 {
                        st.done = true;
                        false
                    } else if vk == VK_DOWN.0 {
                        let next = next_enabled_row(&st.rows, st.selected_idx, true);
                        st.selected_idx = next;
                        if let Some(i) = next {
                            st.ensure_row_visible(i);
                        }
                        true
                    } else if vk == VK_UP.0 {
                        let next = next_enabled_row(&st.rows, st.selected_idx, false);
                        st.selected_idx = next;
                        if let Some(i) = next {
                            st.ensure_row_visible(i);
                        }
                        true
                    } else if vk == VK_HOME.0 {
                        let next = first_or_last_enabled_row(&st.rows, true);
                        st.selected_idx = next;
                        if let Some(i) = next {
                            st.ensure_row_visible(i);
                        }
                        true
                    } else if vk == VK_END.0 {
                        let next = first_or_last_enabled_row(&st.rows, false);
                        st.selected_idx = next;
                        if let Some(i) = next {
                            st.ensure_row_visible(i);
                        }
                        true
                    } else if vk == VK_RETURN.0 {
                        if let Some(idx) = st.selected_idx {
                            if let Some(MenuRow::Item {
                                command,
                                enabled: true,
                                ..
                            }) = st.rows.get(idx)
                            {
                                st.chosen = Some(command.clone());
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
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupMenuState>;
                if let Some(cell) = ptr.as_ref() {
                    if let Ok(mut st) = cell.try_borrow_mut() {
                        if st.ready_for_deactivate {
                            st.done = true;
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupMenuState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.done = true;
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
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
            // Slightly richer opacity than taskbar pills so menu labels remain crisp over any app.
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

unsafe fn draw_menu_glyph(
    rt: &ID2D1HwndRenderTarget,
    rect: D2D_RECT_F,
    glyph: MenuGlyph,
    fg: &ID2D1SolidColorBrush,
    accent: &ID2D1SolidColorBrush,
) {
    let cx = (rect.left + rect.right) * 0.5;
    let cy = (rect.top + rect.bottom) * 0.5;
    let s = (rect.right - rect.left).min(rect.bottom - rect.top);

    match glyph {
        MenuGlyph::Pin | MenuGlyph::Unpin => {
            let head = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - s * 0.24,
                    top: rect.top + s * 0.14,
                    right: cx + s * 0.24,
                    bottom: rect.top + s * 0.30,
                },
                radiusX: 1.0,
                radiusY: 1.0,
            };
            rt.DrawRoundedRectangle(&head, fg, 1.25, None);
            rt.DrawLine(
                pt2!(cx - s * 0.14, rect.top + s * 0.30),
                pt2!(cx - s * 0.14, rect.top + s * 0.52),
                fg,
                1.25,
                None,
            );
            rt.DrawLine(
                pt2!(cx + s * 0.14, rect.top + s * 0.30),
                pt2!(cx + s * 0.14, rect.top + s * 0.52),
                fg,
                1.25,
                None,
            );
            rt.DrawLine(
                pt2!(cx - s * 0.28, rect.top + s * 0.56),
                pt2!(cx + s * 0.28, rect.top + s * 0.56),
                fg,
                1.3,
                None,
            );
            rt.DrawLine(
                pt2!(cx, rect.top + s * 0.56),
                pt2!(cx, rect.bottom - s * 0.12),
                fg,
                1.3,
                None,
            );
            if glyph == MenuGlyph::Unpin {
                rt.DrawLine(
                    pt2!(rect.left + s * 0.12, rect.top + s * 0.12),
                    pt2!(rect.right - s * 0.12, rect.bottom - s * 0.12),
                    fg,
                    1.35,
                    None,
                );
            }
        }
        MenuGlyph::Close => {
            let pad = s * 0.22;
            rt.DrawLine(
                pt2!(rect.left + pad, rect.top + pad),
                pt2!(rect.right - pad, rect.bottom - pad),
                fg,
                1.4,
                None,
            );
            rt.DrawLine(
                pt2!(rect.right - pad, rect.top + pad),
                pt2!(rect.left + pad, rect.bottom - pad),
                fg,
                1.4,
                None,
            );
        }
        MenuGlyph::TaskManager => {
            let frame = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: rect.left + s * 0.08,
                    top: rect.top + s * 0.14,
                    right: rect.right - s * 0.08,
                    bottom: rect.bottom - s * 0.14,
                },
                radiusX: 1.5,
                radiusY: 1.5,
            };
            rt.DrawRoundedRectangle(&frame, fg, 1.2, None);
            let y_base = cy + s * 0.10;
            rt.DrawLine(
                pt2!(rect.left + s * 0.16, y_base),
                pt2!(cx - s * 0.12, y_base),
                accent,
                1.3,
                None,
            );
            rt.DrawLine(
                pt2!(cx - s * 0.12, y_base),
                pt2!(cx - s * 0.02, cy - s * 0.20),
                accent,
                1.3,
                None,
            );
            rt.DrawLine(
                pt2!(cx - s * 0.02, cy - s * 0.20),
                pt2!(cx + s * 0.10, cy + s * 0.18),
                accent,
                1.3,
                None,
            );
            rt.DrawLine(
                pt2!(cx + s * 0.10, cy + s * 0.18),
                pt2!(rect.right - s * 0.16, y_base - s * 0.06),
                accent,
                1.3,
                None,
            );
        }
        MenuGlyph::MonitorChart => {
            let base_y = rect.bottom - s * 0.14;
            rt.DrawLine(
                pt2!(rect.left + s * 0.12, rect.top + s * 0.14),
                pt2!(rect.left + s * 0.12, base_y),
                fg,
                1.2,
                None,
            );
            rt.DrawLine(
                pt2!(rect.left + s * 0.12, base_y),
                pt2!(rect.right - s * 0.12, base_y),
                fg,
                1.2,
                None,
            );
            for (i, h_frac) in [0.28_f32, 0.56, 0.42, 0.70].into_iter().enumerate() {
                let x = rect.left + s * (0.26 + i as f32 * 0.16);
                let bar = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: x,
                        top: base_y - s * h_frac,
                        right: x + s * 0.10,
                        bottom: base_y - 1.0,
                    },
                    radiusX: 1.0,
                    radiusY: 1.0,
                };
                rt.FillRoundedRectangle(&bar, if i == 3 { accent } else { fg });
            }
        }
        MenuGlyph::ResourceMonitor => {
            let mut ring = D2D1_ELLIPSE::default();
            ring.point = pt2!(cx, cy);
            ring.radiusX = s * 0.36;
            ring.radiusY = s * 0.36;
            rt.DrawEllipse(&ring, fg, 1.25, None);
            rt.DrawLine(
                pt2!(cx, cy),
                pt2!(cx + s * 0.22, cy - s * 0.18),
                accent,
                1.4,
                None,
            );
            let mut hub = D2D1_ELLIPSE::default();
            hub.point = pt2!(cx, cy);
            hub.radiusX = s * 0.08;
            hub.radiusY = s * 0.08;
            rt.FillEllipse(&hub, fg);
        }
        MenuGlyph::Settings => {
            let mut outer = D2D1_ELLIPSE::default();
            outer.point = pt2!(cx, cy);
            outer.radiusX = s * 0.30;
            outer.radiusY = s * 0.30;
            rt.DrawEllipse(&outer, fg, 1.35, None);

            let mut inner = D2D1_ELLIPSE::default();
            inner.point = pt2!(cx, cy);
            inner.radiusX = s * 0.11;
            inner.radiusY = s * 0.11;
            rt.DrawEllipse(&inner, fg, 1.2, None);

            for i in 0..8 {
                let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
                let cos_a = angle.cos();
                let sin_a = angle.sin();
                rt.DrawLine(
                    pt2!(cx + cos_a * s * 0.30, cy + sin_a * s * 0.30),
                    pt2!(cx + cos_a * s * 0.44, cy + sin_a * s * 0.44),
                    fg,
                    1.3,
                    None,
                );
            }
        }
        MenuGlyph::Exit => {
            let pad = s * 0.18;
            rt.DrawLine(
                pt2!(rect.left + pad, rect.top + pad),
                pt2!(rect.left + pad, rect.bottom - pad),
                fg,
                1.3,
                None,
            );
            rt.DrawLine(
                pt2!(rect.left + pad, rect.top + pad),
                pt2!(cx + s * 0.06, rect.top + pad),
                fg,
                1.3,
                None,
            );
            rt.DrawLine(
                pt2!(rect.left + pad, rect.bottom - pad),
                pt2!(cx + s * 0.06, rect.bottom - pad),
                fg,
                1.3,
                None,
            );
            rt.DrawLine(
                pt2!(cx - s * 0.04, cy),
                pt2!(rect.right - s * 0.14, cy),
                fg,
                1.3,
                None,
            );
            rt.DrawLine(
                pt2!(cx + s * 0.14, cy - s * 0.20),
                pt2!(rect.right - s * 0.14, cy),
                fg,
                1.3,
                None,
            );
            rt.DrawLine(
                pt2!(cx + s * 0.14, cy + s * 0.20),
                pt2!(rect.right - s * 0.14, cy),
                fg,
                1.3,
                None,
            );
        }
        MenuGlyph::AppFallback => {
            let cell = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: rect.left + s * 0.14,
                    top: rect.top + s * 0.14,
                    right: rect.right - s * 0.14,
                    bottom: rect.bottom - s * 0.14,
                },
                radiusX: 2.5,
                radiusY: 2.5,
            };
            rt.DrawRoundedRectangle(&cell, fg, 1.3, None);
        }
        MenuGlyph::Volume | MenuGlyph::VolumeMute => {
            let body = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: rect.left + s * 0.12,
                    top: cy - s * 0.18,
                    right: cx - s * 0.04,
                    bottom: cy + s * 0.18,
                },
                radiusX: 1.0,
                radiusY: 1.0,
            };
            rt.FillRoundedRectangle(&body, fg);
            rt.DrawLine(
                pt2!(cx - s * 0.04, cy - s * 0.16),
                pt2!(cx + s * 0.12, cy - s * 0.32),
                fg,
                1.35,
                None,
            );
            rt.DrawLine(
                pt2!(cx - s * 0.04, cy + s * 0.16),
                pt2!(cx + s * 0.12, cy + s * 0.32),
                fg,
                1.35,
                None,
            );
            rt.DrawLine(
                pt2!(cx + s * 0.12, cy - s * 0.32),
                pt2!(cx + s * 0.12, cy + s * 0.32),
                fg,
                1.35,
                None,
            );
            if glyph == MenuGlyph::VolumeMute {
                rt.DrawLine(
                    pt2!(cx + s * 0.22, cy - s * 0.16),
                    pt2!(rect.right - s * 0.10, cy + s * 0.16),
                    fg,
                    1.3,
                    None,
                );
                rt.DrawLine(
                    pt2!(rect.right - s * 0.10, cy - s * 0.16),
                    pt2!(cx + s * 0.22, cy + s * 0.16),
                    fg,
                    1.3,
                    None,
                );
            } else {
                rt.DrawLine(
                    pt2!(cx + s * 0.26, cy - s * 0.14),
                    pt2!(cx + s * 0.26, cy + s * 0.14),
                    accent,
                    1.3,
                    None,
                );
                rt.DrawLine(
                    pt2!(cx + s * 0.40, cy - s * 0.26),
                    pt2!(cx + s * 0.40, cy + s * 0.26),
                    accent,
                    1.3,
                    None,
                );
            }
        }
        MenuGlyph::Mixer => {
            for (i, pos_ratio) in [0.24_f32, 0.50, 0.76].into_iter().enumerate() {
                let x = rect.left + s * pos_ratio;
                rt.DrawLine(
                    pt2!(x, rect.top + s * 0.16),
                    pt2!(x, rect.bottom - s * 0.16),
                    fg,
                    1.2,
                    None,
                );
                let knob_y = match i {
                    0 => rect.top + s * 0.36,
                    1 => rect.top + s * 0.64,
                    _ => rect.top + s * 0.44,
                };
                let mut knob = D2D1_ELLIPSE::default();
                knob.point = pt2!(x, knob_y);
                knob.radiusX = s * 0.10;
                knob.radiusY = s * 0.10;
                rt.FillEllipse(&knob, accent);
            }
        }
        MenuGlyph::Network => {
            let mut globe = D2D1_ELLIPSE::default();
            globe.point = pt2!(cx, cy);
            globe.radiusX = s * 0.34;
            globe.radiusY = s * 0.34;
            rt.DrawEllipse(&globe, fg, 1.25, None);
            let mut merid = D2D1_ELLIPSE::default();
            merid.point = pt2!(cx, cy);
            merid.radiusX = s * 0.16;
            merid.radiusY = s * 0.34;
            rt.DrawEllipse(&merid, fg, 1.0, None);
            rt.DrawLine(
                pt2!(cx - s * 0.34, cy),
                pt2!(cx + s * 0.34, cy),
                fg,
                1.0,
                None,
            );
        }
        MenuGlyph::Clock => {
            let mut dial = D2D1_ELLIPSE::default();
            dial.point = pt2!(cx, cy);
            dial.radiusX = s * 0.36;
            dial.radiusY = s * 0.36;
            rt.DrawEllipse(&dial, fg, 1.25, None);
            rt.DrawLine(pt2!(cx, cy), pt2!(cx, cy - s * 0.20), accent, 1.35, None);
            rt.DrawLine(pt2!(cx, cy), pt2!(cx + s * 0.16, cy + s * 0.06), fg, 1.35, None);
        }
        MenuGlyph::Check => {
            rt.DrawLine(
                pt2!(rect.left + s * 0.18, cy + s * 0.02),
                pt2!(cx - s * 0.06, rect.bottom - s * 0.24),
                accent,
                1.6,
                None,
            );
            rt.DrawLine(
                pt2!(cx - s * 0.06, rect.bottom - s * 0.24),
                pt2!(rect.right - s * 0.16, rect.top + s * 0.24),
                accent,
                1.6,
                None,
            );
        }
    }
}

/// Appends the standard empty-taskbar context menu entries (Task Manager, AuraBar Settings, Exit).
pub fn push_standard_taskbar_menu_rows(rows: &mut Vec<MenuRow>) {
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

/// Appends the left monitoring segment context menu entries.
pub fn push_left_monitor_menu_rows(rows: &mut Vec<MenuRow>) {
    rows.push(MenuRow::Item {
        label: "Подробный мониторинг".to_string(),
        icon: MenuRowIcon::Glyph(MenuGlyph::MonitorChart),
        command: PopupMenuCommand::ToggleMonitorFlyout,
        checked: false,
        enabled: true,
    });
    rows.push(MenuRow::Separator);
    rows.push(MenuRow::Item {
        label: "Диспетчер задач".to_string(),
        icon: MenuRowIcon::Glyph(MenuGlyph::TaskManager),
        command: PopupMenuCommand::LaunchTaskManager,
        checked: false,
        enabled: true,
    });
    rows.push(MenuRow::Item {
        label: "Монитор ресурсов".to_string(),
        icon: MenuRowIcon::Glyph(MenuGlyph::ResourceMonitor),
        command: PopupMenuCommand::LaunchResourceMonitor,
        checked: false,
        enabled: true,
    });
    rows.push(MenuRow::Item {
        label: "Настройки мониторинга".to_string(),
        icon: MenuRowIcon::Glyph(MenuGlyph::Settings),
        command: PopupMenuCommand::OpenMonitorSettings,
        checked: false,
        enabled: is_settings_available(),
    });
    rows.push(MenuRow::Separator);
    rows.push(MenuRow::Item {
        label: "Отключить левый сегмент".to_string(),
        icon: MenuRowIcon::Glyph(MenuGlyph::Close),
        command: PopupMenuCommand::DisableLeftSegment,
        checked: false,
        enabled: true,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_item(label: &str, enabled: bool) -> MenuRow {
        MenuRow::Item {
            label: label.to_string(),
            icon: MenuRowIcon::None,
            command: PopupMenuCommand::ExitAuraBar,
            checked: false,
            enabled,
        }
    }

    #[test]
    fn popup_menu_positioning_and_clamping() {
        let mon = RectPx::new(0, 0, 1920, 1080);

        // Normal centered positioning above segment at y=1026.
        let (rect, scrollable) = compute_popup_menu_rect(mon, 960, 1026, 260, 300, 1.0);
        assert!(!scrollable);
        assert_eq!(rect.width(), 260);
        assert_eq!(rect.height(), 300);
        assert_eq!(rect.bottom, 1020);
        assert_eq!(rect.top, 720);
        assert_eq!(rect.left, 830);

        // Clamp against left edge and right edge.
        let (left_clamped, _) = compute_popup_menu_rect(mon, 20, 1026, 260, 200, 1.0);
        assert_eq!(left_clamped.left, 8);
        assert_eq!(left_clamped.right, 268);

        let (right_clamped, _) = compute_popup_menu_rect(mon, 1910, 1026, 260, 200, 1.0);
        assert_eq!(right_clamped.right, 1912);
        assert_eq!(right_clamped.left, 1652);

        // Tall menu exceeding monitor height becomes scrollable and clamps to top margin.
        let (tall, is_scroll) = compute_popup_menu_rect(mon, 960, 1026, 260, 2000, 1.0);
        assert!(is_scroll);
        assert_eq!(tall.top, 8);
        assert_eq!(tall.bottom, 1020);

        // Negative-origin monitor clamping.
        let sec = RectPx::new(-1920, 0, 0, 1080);
        let (sec_rect, _) = compute_popup_menu_rect(sec, -1900, 1026, 260, 200, 1.0);
        assert_eq!(sec_rect.left, -1912);
        assert!(sec_rect.right <= -8);
    }

    #[test]
    fn menu_content_size_clamps_width_and_counts_rows() {
        let rows = vec![
            MenuRow::Header("Recent Folders".to_string()),
            dummy_item("Short", true),
            MenuRow::Separator,
            dummy_item("A very very very very very long menu item title exceeding width", true),
        ];
        let (w, h) = compute_menu_content_size_dip(&rows);
        assert!(w >= MIN_HEADER_MENU_WIDTH_DIP && w <= MAX_MENU_WIDTH_DIP);
        assert!((h - (PAD_Y_DIP * 2.0 + HEADER_HEIGHT_DIP + ITEM_HEIGHT_DIP * 2.0 + SEPARATOR_HEIGHT_DIP)).abs() < 0.01);
    }

    #[test]
    fn keyboard_navigation_skips_headers_separators_and_disabled() {
        let rows = vec![
            MenuRow::Header("Recent".to_string()),
            dummy_item("Item 1", true),
            MenuRow::Separator,
            dummy_item("Disabled", false),
            dummy_item("Item 2", true),
            dummy_item("Item 3", true),
        ];
        assert_eq!(first_or_last_enabled_row(&rows, true), Some(1));
        assert_eq!(first_or_last_enabled_row(&rows, false), Some(5));
        assert_eq!(next_enabled_row(&rows, None, true), Some(1));
        assert_eq!(next_enabled_row(&rows, None, false), Some(5));
        assert_eq!(next_enabled_row(&rows, Some(1), true), Some(4));
        assert_eq!(next_enabled_row(&rows, Some(4), true), Some(5));
        assert_eq!(next_enabled_row(&rows, Some(5), true), Some(1));
        assert_eq!(next_enabled_row(&rows, Some(1), false), Some(5));
        assert_eq!(next_enabled_row(&rows, Some(4), false), Some(1));

        let none_enabled = vec![MenuRow::Header("H".into()), MenuRow::Separator, dummy_item("D", false)];
        assert_eq!(first_or_last_enabled_row(&none_enabled, true), None);
        assert_eq!(next_enabled_row(&none_enabled, None, true), None);
    }

    #[test]
    fn standard_taskbar_menu_enables_aurabar_settings_entry() {
        let mut rows = Vec::new();
        push_standard_taskbar_menu_rows(&mut rows);

        let settings_row = rows.iter().find_map(|row| match row {
            MenuRow::Item {
                label,
                command: PopupMenuCommand::OpenSettings,
                enabled,
                ..
            } => Some((label.as_str(), *enabled)),
            _ => None,
        });
        assert_eq!(settings_row, Some(("Настройки AuraBar", true)));
    }

    #[test]
    fn left_monitor_menu_contains_expected_entries() {
        let mut rows = Vec::new();
        push_left_monitor_menu_rows(&mut rows);
        assert_eq!(rows.len(), 7);
        assert!(matches!(
            &rows[0],
            MenuRow::Item {
                label,
                command: PopupMenuCommand::ToggleMonitorFlyout,
                enabled: true,
                ..
            } if label == "Подробный мониторинг"
        ));
        assert!(matches!(&rows[1], MenuRow::Separator));
        assert!(matches!(
            &rows[2],
            MenuRow::Item {
                label,
                command: PopupMenuCommand::LaunchTaskManager,
                enabled: true,
                ..
            } if label == "Диспетчер задач"
        ));
        assert!(matches!(
            &rows[3],
            MenuRow::Item {
                label,
                command: PopupMenuCommand::LaunchResourceMonitor,
                enabled: true,
                ..
            } if label == "Монитор ресурсов"
        ));
        assert!(matches!(
            &rows[4],
            MenuRow::Item {
                label,
                command: PopupMenuCommand::OpenMonitorSettings,
                enabled: true,
                ..
            } if label == "Настройки мониторинга"
        ));
        assert!(matches!(&rows[5], MenuRow::Separator));
        assert!(matches!(
            &rows[6],
            MenuRow::Item {
                label,
                command: PopupMenuCommand::DisableLeftSegment,
                enabled: true,
                ..
            } if label == "Отключить левый сегмент"
        ));
    }
}
