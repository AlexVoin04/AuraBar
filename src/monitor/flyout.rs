//! Lazy single-instance Windows 11 Fluent flyout card (`AuraBarMonitorFlyout`) showing
//! live CPU/GPU/RAM/Network telemetry, 60-sample Direct2D sparklines, per-logical-core bars,
//! and aggregated Top-5 processes by CPU or RAM.
//!
//! Lifecycle guarantees:
//! - Window is created **lazily** on demand and completely destroyed (`DestroyWindow`) on close,
//!   releasing `ID2D1HwndRenderTarget` / `ID2D1DCRenderTarget`, GDI DIB, DirectWrite formats, and
//!   all state in `WM_NCDESTROY` (~0 MB RAM when closed).
//! - Not `WS_EX_NOACTIVATE` so `WM_ACTIVATE(WA_INACTIVE)` and `Esc` dismiss naturally.
//! - Supports `DwmAcrylic`, `Mica`, `SwcaAcrylic` (`DWMWCP_ROUND`), and `Solid` (`UpdateLayeredWindow`).

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::Once;

use tracing::{debug, warn};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, D2DERR_RECREATE_TARGET, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_GRADIENT_STOP,
    D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1DCRenderTarget, ID2D1HwndRenderTarget, ID2D1RenderTarget, ID2D1SolidColorBrush,
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_SOLID,
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE, D2D1_EXTEND_MODE_CLAMP, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_GAMMA_2_2, D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES,
    D2D1_LINE_JOIN_ROUND, D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
    D2D1_STROKE_STYLE_PROPERTIES, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, IDWriteTypography, DWRITE_FONT_FEATURE,
    DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_RANGE,
    DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EndPaint,
    InvalidateRect, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HBRUSH, HDC, HGDIOBJ, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, IsWindow, LoadCursorW,
    PostMessageW, RegisterClassExW, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    UpdateLayeredWindow, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW,
    SWP_NOACTIVATE, SW_SHOW, ULW_ALPHA, WA_INACTIVE, WM_ACTIVATE, WM_CLOSE, WM_DESTROY,
    WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_NCDESTROY, WM_PAINT, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::config::{AppearanceConfig, BackdropMode, ColorRgba, MonitorConfig};
use crate::monitor::details::TopProcessEntry;
use crate::monitor::items::{classify_load_alert, classify_temp_alert, format_bytes_gb, AlertLevel};
use crate::monitor::temp_bridge::TempBridgeStatus;
use crate::monitor::{HistoryRing, MonitorSnapshot, HISTORY_CAPACITY};
use crate::render::RenderContext;
use crate::settings_ui::is_settings_available;
use crate::win32::dpi::{dip_to_px, dpi_to_scale, px_to_dip, DEFAULT_DPI};
use crate::win32::dwm::{
    apply_segment_shape_and_backdrop, resolve_segment_tint, segment_uses_swca_acrylic,
    SegmentShapeKey,
};
use crate::win32::monitor::RectPx;
use crate::win32::window_util::force_foreground_window;
use crate::win32::{
    MONITOR_FLYOUT_ACTION_RESMON, MONITOR_FLYOUT_ACTION_SETTINGS, MONITOR_FLYOUT_ACTION_TASKMGR,
    WM_APP_MONITOR_FLYOUT_ACTION, WM_APP_MONITOR_FLYOUT_CLOSED,
};

const FLYOUT_CLASS_NAME: PCWSTR = w!("AuraBarMonitorFlyout");
static REGISTER_FLYOUT_CLASS: Once = Once::new();

pub const FLYOUT_WIDTH_DIP: f32 = 392.0;
const FLYOUT_GAP_ABOVE_BAR_DIP: f32 = 8.0;
const FLYOUT_MONITOR_MARGIN_DIP: f32 = 8.0;
const OUTER_PAD_DIP: f32 = 12.0;
const CARD_GAP_DIP: f32 = 8.0;
const CARD_PAD_X_DIP: f32 = 12.0;
const CARD_PAD_Y_DIP: f32 = 10.0;
const HEADER_HEIGHT_DIP: f32 = 28.0;
const BTN_TASKMGR_W_DIP: f32 = 76.0;
const BTN_RESMON_W_DIP: f32 = 66.0;
const BTN_SETTINGS_W_DIP: f32 = 26.0;
const BTN_HEIGHT_DIP: f32 = 25.0;
const BTN_GAP_DIP: f32 = 5.0;
const CPU_CHART_H_DIP: f32 = 54.0;
const GPU_CHART_H_DIP: f32 = 44.0;
const CORE_BAR_H_DIP: f32 = 11.0;
const CORE_ROW_GAP_DIP: f32 = 4.0;
const CORE_COL_GAP_DIP: f32 = 4.0;
const MAX_RENDERED_CORES: usize = 64;
const PROC_ROW_H_DIP: f32 = 22.0;
const PROC_ROW_GAP_DIP: f32 = 3.0;
const PROC_TAB_W_DIP: f32 = 124.0;
const PROC_TAB_H_DIP: f32 = 23.0;
const SCROLL_STEP_DIP: f32 = 36.0;

thread_local! {
    static ACTIVE_FLYOUT_HWND: Cell<isize> = const { Cell::new(0) };
    static ACTIVE_FLYOUT_HMONITOR: Cell<isize> = const { Cell::new(0) };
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

/// Returns `true` when `AuraBarMonitorFlyout` is currently open and alive.
pub fn is_monitor_flyout_open() -> bool {
    let raw = ACTIVE_FLYOUT_HWND.with(Cell::get);
    if raw == 0 {
        return false;
    }
    let hwnd = HWND(raw as *mut _);
    if unsafe { IsWindow(Some(hwnd)).as_bool() } {
        true
    } else {
        ACTIVE_FLYOUT_HWND.with(|c| c.set(0));
        ACTIVE_FLYOUT_HMONITOR.with(|c| c.set(0));
        false
    }
}

/// Returns the `HMONITOR` raw handle for which the flyout is currently open, if any.
pub fn active_monitor_flyout_hmonitor() -> Option<isize> {
    if is_monitor_flyout_open() {
        let hmon = ACTIVE_FLYOUT_HMONITOR.with(Cell::get);
        (hmon != 0).then_some(hmon)
    } else {
        None
    }
}

/// RAII guard owned by `AppCoordinator` to ensure `AuraBarMonitorFlyout` is destroyed on exit.
#[must_use = "dropping MonitorFlyoutGuard immediately closes AuraBarMonitorFlyout"]
#[derive(Default)]
pub struct MonitorFlyoutGuard;

impl MonitorFlyoutGuard {
    pub fn new() -> Self {
        Self
    }

    pub fn close(&self, reason: &str) {
        close_monitor_flyout(reason);
    }
}

impl Drop for MonitorFlyoutGuard {
    fn drop(&mut self) {
        close_monitor_flyout("MonitorFlyoutGuard::drop");
    }
}

/// Inputs needed to lazily create and display `AuraBarMonitorFlyout`.
pub struct OpenMonitorFlyoutParams {
    pub coordinator_hwnd: HWND,
    pub hmonitor_raw: isize,
    pub monitor_bounds: RectPx,
    pub dpi: u32,
    pub anchor_left_x: i32,
    pub bar_top_px: i32,
    pub render_ctx: Rc<RenderContext>,
    pub appearance: AppearanceConfig,
    pub monitor_cfg: MonitorConfig,
    pub snapshot: MonitorSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProcessSortTab {
    #[default]
    Cpu,
    Ram,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectDip {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl RectDip {
    pub const fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn width(self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    pub fn height(self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn offset_y(self, dy: f32) -> Self {
        Self::new(self.left, self.top + dy, self.right, self.bottom + dy)
    }

    fn to_d2d(self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.left,
            top: self.top,
            right: self.right,
            bottom: self.bottom,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlyoutHitTarget {
    TaskManagerBtn,
    ResourceMonitorBtn,
    SettingsBtn,
    ProcessTabCpu,
    ProcessTabRam,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GpuCardLayout {
    pub card: RectDip,
    pub chart: Option<RectDip>,
    pub vram_label: Option<RectDip>,
    pub vram_bar: Option<RectDip>,
    pub extra_row: Option<RectDip>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlyoutLayout {
    pub width_dip: f32,
    pub content_height_dip: f32,
    pub header_title: RectDip,
    pub taskmgr_btn: RectDip,
    pub resmon_btn: RectDip,
    pub settings_btn: RectDip,
    pub cpu_card: RectDip,
    pub cpu_chart: RectDip,
    pub core_rects: Vec<RectDip>,
    pub gpu: Option<GpuCardLayout>,
    pub ram_card: RectDip,
    pub ram_bar: RectDip,
    pub ram_subline: RectDip,
    pub ram_divider_y: f32,
    pub net_row: RectDip,
    pub proc_card: RectDip,
    pub proc_tab_cpu: RectDip,
    pub proc_tab_ram: RectDip,
    pub proc_rows: Vec<RectDip>,
}

impl FlyoutLayout {
    pub fn hit_test(&self, x_dip: f32, y_dip: f32, scroll_y: f32) -> Option<FlyoutHitTarget> {
        // Header stays pinned at the top (does not scroll).
        if self.taskmgr_btn.contains(x_dip, y_dip) {
            return Some(FlyoutHitTarget::TaskManagerBtn);
        }
        if self.resmon_btn.contains(x_dip, y_dip) {
            return Some(FlyoutHitTarget::ResourceMonitorBtn);
        }
        if is_settings_available() && self.settings_btn.contains(x_dip, y_dip) {
            return Some(FlyoutHitTarget::SettingsBtn);
        }

        let header_bottom = self.header_title.bottom + 4.0;
        if y_dip < header_bottom {
            return None;
        }
        let doc_y = y_dip + scroll_y;
        if self.proc_tab_cpu.contains(x_dip, doc_y) {
            return Some(FlyoutHitTarget::ProcessTabCpu);
        }
        if self.proc_tab_ram.contains(x_dip, doc_y) {
            return Some(FlyoutHitTarget::ProcessTabRam);
        }
        None
    }
}

pub fn adaptive_core_columns(core_count: usize) -> usize {
    if core_count <= 8 {
        4
    } else if core_count <= 12 {
        6
    } else if core_count <= 32 {
        8
    } else {
        12
    }
}

/// Computes the deterministic DIP layout for every section of `AuraBarMonitorFlyout`.
pub fn compute_flyout_layout(snap: &MonitorSnapshot, logical_cpus: usize) -> FlyoutLayout {
    let inner_left = OUTER_PAD_DIP;
    let inner_right = FLYOUT_WIDTH_DIP - OUTER_PAD_DIP;
    let inner_w = inner_right - inner_left;

    // Pinned header bar.
    let hy = OUTER_PAD_DIP;
    let btn_y = hy + (HEADER_HEIGHT_DIP - BTN_HEIGHT_DIP) * 0.5;
    let settings_btn = RectDip::new(
        inner_right - BTN_SETTINGS_W_DIP,
        btn_y,
        inner_right,
        btn_y + BTN_HEIGHT_DIP,
    );
    let resmon_btn = RectDip::new(
        settings_btn.left - BTN_GAP_DIP - BTN_RESMON_W_DIP,
        btn_y,
        settings_btn.left - BTN_GAP_DIP,
        btn_y + BTN_HEIGHT_DIP,
    );
    let taskmgr_btn = RectDip::new(
        resmon_btn.left - BTN_GAP_DIP - BTN_TASKMGR_W_DIP,
        btn_y,
        resmon_btn.left - BTN_GAP_DIP,
        btn_y + BTN_HEIGHT_DIP,
    );
    let header_title = RectDip::new(inner_left, hy, taskmgr_btn.left - 8.0, hy + HEADER_HEIGHT_DIP);

    let mut y = hy + HEADER_HEIGHT_DIP + CARD_GAP_DIP;

    // CPU card.
    let core_count = snap
        .detailed
        .as_ref()
        .map_or(0, |d| d.per_core_cpu.len())
        .max(logical_cpus)
        .min(MAX_RENDERED_CORES);
    let cols = adaptive_core_columns(core_count.max(1));
    let rows = if core_count > 0 {
        core_count.div_ceil(cols)
    } else {
        0
    };
    let cores_h = if rows > 0 {
        8.0 + rows as f32 * CORE_BAR_H_DIP + (rows.saturating_sub(1)) as f32 * CORE_ROW_GAP_DIP
    } else {
        0.0
    };
    let cpu_title_h = 26.0;
    let cpu_card_h = CARD_PAD_Y_DIP + cpu_title_h + 6.0 + CPU_CHART_H_DIP + cores_h + CARD_PAD_Y_DIP;
    let cpu_card = RectDip::new(inner_left, y, inner_right, y + cpu_card_h);
    let cpu_chart_top = cpu_card.top + CARD_PAD_Y_DIP + cpu_title_h + 6.0;
    let cpu_chart = RectDip::new(
        cpu_card.left + CARD_PAD_X_DIP,
        cpu_chart_top,
        cpu_card.right - CARD_PAD_X_DIP,
        cpu_chart_top + CPU_CHART_H_DIP,
    );

    let mut core_rects = Vec::with_capacity(core_count);
    if core_count > 0 {
        let grid_w = cpu_chart.width();
        let cell_w = ((grid_w - (cols.saturating_sub(1)) as f32 * CORE_COL_GAP_DIP) / cols as f32)
            .max(6.0);
        let grid_top = cpu_chart.bottom + 8.0;
        for i in 0..core_count {
            let r = i / cols;
            let c = i % cols;
            let cl = cpu_chart.left + c as f32 * (cell_w + CORE_COL_GAP_DIP);
            let ct = grid_top + r as f32 * (CORE_BAR_H_DIP + CORE_ROW_GAP_DIP);
            core_rects.push(RectDip::new(cl, ct, cl + cell_w, ct + CORE_BAR_H_DIP));
        }
    }
    y = cpu_card.bottom + CARD_GAP_DIP;

    // GPU card (hidden gracefully when neither adapter info nor VRAM exists).
    let show_gpu =
        snap.gpu_available || snap.gpu_name.is_some() || snap.vram_total_bytes.is_some();
    let gpu = if show_gpu {
        let has_chart = snap.gpu_load_percent.is_some() || !snap.history.gpu_load.is_empty();
        let has_vram = snap.vram_total_bytes.is_some_and(|t| t > 0);
        let has_extra = snap.gpu_power_watts.is_some() || snap.gpu_fan_percent.is_some();

        let mut gy = y + CARD_PAD_Y_DIP + 22.0;
        let chart = if has_chart {
            gy += 6.0;
            let r = RectDip::new(
                inner_left + CARD_PAD_X_DIP,
                gy,
                inner_right - CARD_PAD_X_DIP,
                gy + GPU_CHART_H_DIP,
            );
            gy = r.bottom;
            Some(r)
        } else {
            None
        };

        let (vram_label, vram_bar) = if has_vram {
            gy += 7.0;
            let lbl = RectDip::new(
                inner_left + CARD_PAD_X_DIP,
                gy,
                inner_right - CARD_PAD_X_DIP,
                gy + 16.0,
            );
            gy = lbl.bottom + 3.0;
            let bar = RectDip::new(
                inner_left + CARD_PAD_X_DIP,
                gy,
                inner_right - CARD_PAD_X_DIP,
                gy + 5.0,
            );
            gy = bar.bottom;
            (Some(lbl), Some(bar))
        } else {
            (None, None)
        };

        let extra_row = if has_extra {
            gy += 6.0;
            let r = RectDip::new(
                inner_left + CARD_PAD_X_DIP,
                gy,
                inner_right - CARD_PAD_X_DIP,
                gy + 15.0,
            );
            gy = r.bottom;
            Some(r)
        } else {
            None
        };

        let card = RectDip::new(inner_left, y, inner_right, gy + CARD_PAD_Y_DIP);
        y = card.bottom + CARD_GAP_DIP;
        Some(GpuCardLayout {
            card,
            chart,
            vram_label,
            vram_bar,
            extra_row,
        })
    } else {
        None
    };

    // RAM & Network card.
    let mut ry = y + CARD_PAD_Y_DIP + 20.0 + 4.0;
    let ram_bar = RectDip::new(
        inner_left + CARD_PAD_X_DIP,
        ry,
        inner_right - CARD_PAD_X_DIP,
        ry + 6.0,
    );
    ry = ram_bar.bottom + 6.0;
    let ram_subline = RectDip::new(
        inner_left + CARD_PAD_X_DIP,
        ry,
        inner_right - CARD_PAD_X_DIP,
        ry + 16.0,
    );
    let ram_divider_y = ram_subline.bottom + 7.0;
    let net_row = RectDip::new(
        inner_left + CARD_PAD_X_DIP,
        ram_divider_y + 6.0,
        inner_right - CARD_PAD_X_DIP,
        ram_divider_y + 24.0,
    );
    let ram_card = RectDip::new(inner_left, y, inner_right, net_row.bottom + CARD_PAD_Y_DIP);
    y = ram_card.bottom + CARD_GAP_DIP;

    // Top-5 Processes card (always reserve 5 rows for stable height while open).
    let proc_header_top = y + CARD_PAD_Y_DIP;
    let tab_right = inner_right - CARD_PAD_X_DIP;
    let tab_left = tab_right - PROC_TAB_W_DIP;
    let tab_mid = tab_left + PROC_TAB_W_DIP * 0.5;
    let proc_tab_cpu = RectDip::new(tab_left, proc_header_top, tab_mid, proc_header_top + PROC_TAB_H_DIP);
    let proc_tab_ram = RectDip::new(tab_mid, proc_header_top, tab_right, proc_header_top + PROC_TAB_H_DIP);

    let mut py = proc_header_top + PROC_TAB_H_DIP + 8.0;
    let mut proc_rows = Vec::with_capacity(5);
    for i in 0..5 {
        if i > 0 {
            py += PROC_ROW_GAP_DIP;
        }
        let r = RectDip::new(
            inner_left + CARD_PAD_X_DIP,
            py,
            inner_right - CARD_PAD_X_DIP,
            py + PROC_ROW_H_DIP,
        );
        py = r.bottom;
        proc_rows.push(r);
    }
    let proc_card = RectDip::new(inner_left, y, inner_right, py + CARD_PAD_Y_DIP);
    let content_height_dip = proc_card.bottom + OUTER_PAD_DIP;

    let _ = inner_w;
    FlyoutLayout {
        width_dip: FLYOUT_WIDTH_DIP,
        content_height_dip,
        header_title,
        taskmgr_btn,
        resmon_btn,
        settings_btn,
        cpu_card,
        cpu_chart,
        core_rects,
        gpu,
        ram_card,
        ram_bar,
        ram_subline,
        ram_divider_y,
        net_row,
        proc_card,
        proc_tab_cpu,
        proc_tab_ram,
        proc_rows,
    }
}

/// Pure positioning function aligning `AuraBarMonitorFlyout` to `anchor_left_x`
/// (`left_rect.left`), `8 DIP` above `bar_top_px`, clamped inside `monitor_bounds`.
/// Works identically on primary monitors and negative-X secondary monitors (`DISPLAY2`).
pub fn compute_flyout_rect(
    monitor_bounds: RectPx,
    anchor_left_x: i32,
    bar_top_px: i32,
    desired_width_px: i32,
    desired_height_px: i32,
    scale: f32,
) -> RectPx {
    let eff_scale = if scale > 0.0 && scale.is_finite() {
        scale
    } else {
        1.0
    };
    let margin = dip_to_px(FLYOUT_MONITOR_MARGIN_DIP, eff_scale).max(4);
    let gap = dip_to_px(FLYOUT_GAP_ABOVE_BAR_DIP, eff_scale).max(4);

    let safe_left = monitor_bounds.left + margin;
    let safe_right = (monitor_bounds.right - margin).max(safe_left + 1);
    let safe_top = monitor_bounds.top + margin;
    let safe_bottom = (monitor_bounds.bottom - margin).max(safe_top + 1);

    let max_w = (safe_right - safe_left).max(1);
    let width = desired_width_px.max(1).min(max_w);

    let bottom = (bar_top_px - gap).clamp(safe_top + 1, safe_bottom);
    let max_h = (bottom - safe_top).max(1);
    let height = desired_height_px.max(1).min(max_h);

    let left = anchor_left_x.clamp(safe_left, (safe_right - width).max(safe_left));
    let top = (bottom - height).max(safe_top);
    RectPx::new(left, top, left + width, bottom)
}

fn format_gb_ru(bytes: u64) -> String {
    let gb = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if gb >= 100.0 {
        format!("{gb:.0} ГБ")
    } else {
        format!("{gb:.1} ГБ")
    }
}

fn format_ram_entry_ru(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} ГБ", b / GIB)
    } else {
        format!("{:.0} МБ", (b / MIB).max(1.0))
    }
}

fn format_net_speed_ru(bps: Option<u64>) -> String {
    let Some(bytes) = bps else {
        return "--".to_string();
    };
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b < KIB {
        format!("{bytes} Б/с")
    } else if b < MIB {
        let kb = b / KIB;
        if kb >= 100.0 {
            format!("{kb:.0} КБ/с")
        } else {
            format!("{kb:.1} КБ/с")
        }
    } else if b < GIB {
        let mb = b / MIB;
        if mb >= 100.0 {
            format!("{mb:.0} МБ/с")
        } else {
            format!("{mb:.1} МБ/с")
        }
    } else {
        format!("{:.1} ГБ/с", b / GIB)
    }
}

fn format_cpu_temp_status(snap: &MonitorSnapshot) -> (String, AlertLevel, bool) {
    if let Some(temp) = snap.cpu_temp_c.filter(|v| v.is_finite()) {
        return (format!("{:.0}°C", temp.round()), AlertLevel::Normal, true);
    }
    let muted = match snap.temp_bridge {
        TempBridgeStatus::Disabled => "°C: отключено",
        TempBridgeStatus::Hwinfo => "°C: HWiNFO (нет)",
        TempBridgeStatus::Afterburner => "°C: AB (нет)",
        TempBridgeStatus::Rtss => "°C: RTSS (нет OSD)",
        TempBridgeStatus::None => "°C: нет моста",
    };
    (muted.to_string(), AlertLevel::Normal, false)
}

fn ensure_flyout_class_registered() {
    REGISTER_FLYOUT_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(flyout_wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: FLYOUT_CLASS_NAME,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            warn!("RegisterClassExW(AuraBarMonitorFlyout) returned 0");
        }
    });
}

fn flyout_appearance_for(appearance: &AppearanceConfig) -> AppearanceConfig {
    let mut ap = appearance.clone();
    ap.show_border = true;
    ap.corner_radius_dip = if ap.backdrop == BackdropMode::Solid {
        10.0
    } else {
        8.0
    };
    ap
}

struct FlyoutDibBuffer {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    width_px: u32,
    height_px: u32,
}

impl FlyoutDibBuffer {
    fn create(width_px: u32, height_px: u32) -> Option<Self> {
        let w = width_px.max(1);
        let h = height_px.max(1);
        unsafe {
            let mem_dc = CreateCompatibleDC(None);
            if mem_dc.is_invalid() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                let _ = DeleteDC(mem_dc);
                return None;
            };
            if bitmap.is_invalid() {
                let _ = DeleteDC(mem_dc);
                return None;
            }
            let old_obj = SelectObject(mem_dc, bitmap.into());
            if old_obj.is_invalid() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                return None;
            }
            Some(Self {
                mem_dc,
                bitmap,
                old_obj,
                width_px: w,
                height_px: h,
            })
        }
    }
}

impl Drop for FlyoutDibBuffer {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.old_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.old_obj);
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(self.bitmap.into());
                }
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}

enum FlyoutBackend {
    None,
    Hwnd(ID2D1HwndRenderTarget),
    Layered {
        target: ID2D1DCRenderTarget,
        dib: FlyoutDibBuffer,
    },
}

struct FlyoutResources {
    backend: FlyoutBackend,
    title_fmt: Option<IDWriteTextFormat>,
    card_title_fmt: Option<IDWriteTextFormat>,
    big_value_fmt: Option<IDWriteTextFormat>,
    value_right_fmt: Option<IDWriteTextFormat>,
    body_left_fmt: Option<IDWriteTextFormat>,
    body_muted_fmt: Option<IDWriteTextFormat>,
    btn_fmt: Option<IDWriteTextFormat>,
    tab_fmt: Option<IDWriteTextFormat>,
    small_right_fmt: Option<IDWriteTextFormat>,
    tabular_typo: Option<IDWriteTypography>,
    round_stroke: Option<windows::Win32::Graphics::Direct2D::ID2D1StrokeStyle>,
}

impl FlyoutResources {
    fn new() -> Self {
        Self {
            backend: FlyoutBackend::None,
            title_fmt: None,
            card_title_fmt: None,
            big_value_fmt: None,
            value_right_fmt: None,
            body_left_fmt: None,
            body_muted_fmt: None,
            btn_fmt: None,
            tab_fmt: None,
            small_right_fmt: None,
            tabular_typo: None,
            round_stroke: None,
        }
    }

    fn drop_all(&mut self) {
        *self = Self::new();
    }

    fn ensure_formats(&mut self, ctx: &RenderContext) {
        if self.title_fmt.is_none() {
            self.title_fmt = make_fmt(ctx, 15.0, true, DWRITE_TEXT_ALIGNMENT_LEADING);
        }
        if self.card_title_fmt.is_none() {
            self.card_title_fmt = make_fmt(ctx, 12.5, true, DWRITE_TEXT_ALIGNMENT_LEADING);
        }
        if self.big_value_fmt.is_none() {
            self.big_value_fmt = make_fmt(ctx, 20.0, true, DWRITE_TEXT_ALIGNMENT_TRAILING);
        }
        if self.value_right_fmt.is_none() {
            self.value_right_fmt = make_fmt(ctx, 12.0, true, DWRITE_TEXT_ALIGNMENT_TRAILING);
        }
        if self.body_left_fmt.is_none() {
            self.body_left_fmt = make_fmt(ctx, 11.5, false, DWRITE_TEXT_ALIGNMENT_LEADING);
        }
        if self.body_muted_fmt.is_none() {
            self.body_muted_fmt = make_fmt(ctx, 10.6, false, DWRITE_TEXT_ALIGNMENT_LEADING);
        }
        if self.btn_fmt.is_none() {
            self.btn_fmt = make_fmt(ctx, 11.0, false, DWRITE_TEXT_ALIGNMENT_CENTER);
        }
        if self.tab_fmt.is_none() {
            self.tab_fmt = make_fmt(ctx, 10.8, true, DWRITE_TEXT_ALIGNMENT_CENTER);
        }
        if self.small_right_fmt.is_none() {
            self.small_right_fmt = make_fmt(ctx, 11.2, true, DWRITE_TEXT_ALIGNMENT_TRAILING);
        }
        if self.tabular_typo.is_none() {
            self.tabular_typo = unsafe {
                ctx.dwrite_factory.CreateTypography().ok().and_then(|typo| {
                    typo.AddFontFeature(DWRITE_FONT_FEATURE {
                        nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
                        parameter: 1,
                    })
                    .ok()?;
                    Some(typo)
                })
            };
        }
        if self.round_stroke.is_none() {
            let props = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 10.0,
                dashStyle: D2D1_DASH_STYLE_SOLID,
                dashOffset: 0.0,
            };
            self.round_stroke = unsafe { ctx.d2d_factory.CreateStrokeStyle(&props, None).ok() };
        }
    }

    fn acquire_target(
        &mut self,
        ctx: &RenderContext,
        hwnd: HWND,
        width_px: u32,
        height_px: u32,
        dpi: u32,
        layered: bool,
    ) -> Option<(ID2D1RenderTarget, Option<HDC>)> {
        let matches = matches!(
            (&self.backend, layered),
            (FlyoutBackend::Layered { .. }, true)
                | (FlyoutBackend::Hwnd(_), false)
                | (FlyoutBackend::None, _)
        );
        if !matches {
            self.backend = FlyoutBackend::None;
        }

        let w = width_px.max(1);
        let h = height_px.max(1);
        let dpi_f = dpi.max(DEFAULT_DPI) as f32;

        if layered {
            if matches!(self.backend, FlyoutBackend::None) {
                let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: dpi_f,
                    dpiY: dpi_f,
                    usage: D2D1_RENDER_TARGET_USAGE_NONE,
                    minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
                };
                let target = unsafe { ctx.d2d_factory.CreateDCRenderTarget(&rt_props).ok()? };
                unsafe {
                    target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                }
                let dib = FlyoutDibBuffer::create(w, h)?;
                self.backend = FlyoutBackend::Layered { target, dib };
            }
            let FlyoutBackend::Layered { target, dib } = &mut self.backend else {
                return None;
            };
            if dib.width_px != w || dib.height_px != h {
                *dib = FlyoutDibBuffer::create(w, h)?;
            }
            let sub_rect = RECT {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            };
            unsafe {
                target.SetDpi(dpi_f, dpi_f);
                target.BindDC(dib.mem_dc, &sub_rect).ok()?;
            }
            Some(((&**target).clone(), Some(dib.mem_dc)))
        } else {
            if matches!(self.backend, FlyoutBackend::None) {
                let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: dpi_f,
                    dpiY: dpi_f,
                    usage: D2D1_RENDER_TARGET_USAGE_NONE,
                    minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
                };
                let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                    hwnd,
                    pixelSize: D2D_SIZE_U {
                        width: w,
                        height: h,
                    },
                    presentOptions: D2D1_PRESENT_OPTIONS_NONE,
                };
                let rt = unsafe {
                    ctx.d2d_factory
                        .CreateHwndRenderTarget(&rt_props, &hwnd_props)
                        .ok()?
                };
                self.backend = FlyoutBackend::Hwnd(rt);
            }
            let FlyoutBackend::Hwnd(rt) = &self.backend else {
                return None;
            };
            Some(((&**rt).clone(), None))
        }
    }
}

fn make_fmt(
    ctx: &RenderContext,
    size_dip: f32,
    bold: bool,
    align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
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
                size_dip.max(8.5),
                w!(""),
            )
            .ok()?
    };
    unsafe {
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = fmt.SetTextAlignment(align);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        if align == DWRITE_TEXT_ALIGNMENT_LEADING {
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

#[allow(clippy::too_many_arguments)]
unsafe fn draw_text(
    ctx: &RenderContext,
    rt: &ID2D1RenderTarget,
    text: &str,
    fmt: &IDWriteTextFormat,
    rect: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
    tabular: Option<&IDWriteTypography>,
) {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return;
    }
    if let Some(typo) = tabular {
        let max_w = (rect.right - rect.left).max(1.0);
        let max_h = (rect.bottom - rect.top).max(1.0);
        if let Ok(layout) = ctx
            .dwrite_factory
            .CreateTextLayout(&utf16, fmt, max_w, max_h)
        {
            let range = DWRITE_TEXT_RANGE {
                startPosition: 0,
                length: utf16.len() as u32,
            };
            let _ = layout.SetTypography(typo, range);
            rt.DrawTextLayout(
                pt2!(rect.left, rect.top),
                &layout,
                brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
            );
            return;
        }
    }
    rt.DrawText(
        &utf16,
        fmt,
        &rect,
        brush,
        D2D1_DRAW_TEXT_OPTIONS_CLIP,
        DWRITE_MEASURING_MODE_NATURAL,
    );
}

unsafe fn draw_gear_glyph(rt: &ID2D1RenderTarget, rect: RectDip, fg: &ID2D1SolidColorBrush) {
    let cx = (rect.left + rect.right) * 0.5;
    let cy = (rect.top + rect.bottom) * 0.5;
    let s = rect.width().min(rect.height()) * 0.62;
    let mut outer = D2D1_ELLIPSE::default();
    outer.point = pt2!(cx, cy);
    outer.radiusX = s * 0.28;
    outer.radiusY = s * 0.28;
    rt.DrawEllipse(&outer, fg, 1.3, None);

    let mut inner = D2D1_ELLIPSE::default();
    inner.point = pt2!(cx, cy);
    inner.radiusX = s * 0.10;
    inner.radiusY = s * 0.10;
    rt.DrawEllipse(&inner, fg, 1.15, None);

    for i in 0..8 {
        let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
        let cos_a = angle.cos();
        let sin_a = angle.sin();
        rt.DrawLine(
            pt2!(cx + cos_a * s * 0.28, cy + sin_a * s * 0.28),
            pt2!(cx + cos_a * s * 0.43, cy + sin_a * s * 0.43),
            fg,
            1.25,
            None,
        );
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_sparkline(
    ctx: &RenderContext,
    rt: &ID2D1RenderTarget,
    rect: RectDip,
    history: &HistoryRing,
    line_color: D2D1_COLOR_F,
    bg_color: D2D1_COLOR_F,
    guide_color: D2D1_COLOR_F,
    stroke: Option<&windows::Win32::Graphics::Direct2D::ID2D1StrokeStyle>,
) {
    let bg = D2D1_ROUNDED_RECT {
        rect: rect.to_d2d(),
        radiusX: 5.0,
        radiusY: 5.0,
    };
    if let Ok(bg_b) = rt.CreateSolidColorBrush(&bg_color, None) {
        rt.FillRoundedRectangle(&bg, &bg_b);
    }
    if let Ok(gb) = rt.CreateSolidColorBrush(&guide_color, None) {
        let y1 = rect.top + rect.height() * 0.33;
        let y2 = rect.top + rect.height() * 0.66;
        rt.DrawLine(pt2!(rect.left + 4.0, y1), pt2!(rect.right - 4.0, y1), &gb, 0.8, None);
        rt.DrawLine(pt2!(rect.left + 4.0, y2), pt2!(rect.right - 4.0, y2), &gb, 0.8, None);
    }

    let mut samples = [0.0f32; HISTORY_CAPACITY];
    let count = history.copy_chronological(&mut samples);
    if count == 0 {
        return;
    }

    let pad_x = 3.0;
    let pad_top = 5.0;
    let pad_bot = 3.0;
    let plot_l = rect.left + pad_x;
    let plot_r = (rect.right - pad_x).max(plot_l + 1.0);
    let plot_t = rect.top + pad_top;
    let plot_b = (rect.bottom - pad_bot).max(plot_t + 1.0);
    let plot_w = plot_r - plot_l;
    let plot_h = plot_b - plot_t;

    let slots = (HISTORY_CAPACITY - 1) as f32;
    let start_slot = (HISTORY_CAPACITY - count) as f32;
    let pt_for = |i: usize, val: f32| {
        let x = plot_l + ((start_slot + i as f32) / slots) * plot_w;
        let frac = (val.clamp(0.0, 100.0) / 100.0).clamp(0.0, 1.0);
        let y = plot_b - frac * plot_h;
        pt2!(x, y)
    };

    if count == 1 {
        let p = pt_for(0, samples[0]);
        if let Ok(lb) = rt.CreateSolidColorBrush(&line_color, None) {
            let mut dot = D2D1_ELLIPSE::default();
            dot.point = p;
            dot.radiusX = 2.6;
            dot.radiusY = 2.6;
            rt.FillEllipse(&dot, &lb);
        }
        return;
    }

    let first_pt = pt_for(0, samples[0]);
    let last_pt = pt_for(count - 1, samples[count - 1]);

    // Area fill with vertical linear gradient.
    if let (Ok(fill_geo), Ok(stops)) = (
        ctx.d2d_factory.CreatePathGeometry(),
        rt.CreateGradientStopCollection(
            &[
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: rgba_f(line_color.r, line_color.g, line_color.b, 0.30),
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: rgba_f(line_color.r, line_color.g, line_color.b, 0.02),
                },
            ],
            D2D1_GAMMA_2_2,
            D2D1_EXTEND_MODE_CLAMP,
        ),
    ) {
        if let Ok(sink) = fill_geo.Open() {
            sink.BeginFigure(pt2!(first_pt.X, plot_b), D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(first_pt);
            for (i, &v) in samples[..count].iter().enumerate().skip(1) {
                sink.AddLine(pt_for(i, v));
            }
            sink.AddLine(pt2!(last_pt.X, plot_b));
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            if sink.Close().is_ok() {
                let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                    startPoint: pt2!(0.0, plot_t),
                    endPoint: pt2!(0.0, plot_b),
                };
                if let Ok(grad) = rt.CreateLinearGradientBrush(&props, None, &stops) {
                    rt.FillGeometry(&fill_geo, &grad, None);
                }
            }
        }
    }

    // Crisp anti-aliased curve line.
    if let (Ok(line_geo), Ok(lb)) = (
        ctx.d2d_factory.CreatePathGeometry(),
        rt.CreateSolidColorBrush(&line_color, None),
    ) {
        if let Ok(sink) = line_geo.Open() {
            sink.BeginFigure(first_pt, D2D1_FIGURE_BEGIN_HOLLOW);
            for (i, &v) in samples[..count].iter().enumerate().skip(1) {
                sink.AddLine(pt_for(i, v));
            }
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            if sink.Close().is_ok() {
                rt.DrawGeometry(&line_geo, &lb, 1.75, stroke);
            }
        }
        let mut dot = D2D1_ELLIPSE::default();
        dot.point = last_pt;
        dot.radiusX = 2.5;
        dot.radiusY = 2.5;
        rt.FillEllipse(&dot, &lb);
    }
}

struct FlyoutState {
    hwnd: HWND,
    coordinator_hwnd: HWND,
    hmonitor_raw: isize,
    monitor_bounds: RectPx,
    dpi: u32,
    anchor_left_x: i32,
    bar_top_px: i32,
    width_px: u32,
    height_px: u32,
    render_ctx: Rc<RenderContext>,
    appearance: AppearanceConfig,
    last_shape_key: Option<SegmentShapeKey>,
    monitor_cfg: MonitorConfig,
    snapshot: MonitorSnapshot,
    logical_cpus: usize,
    layout: FlyoutLayout,
    process_tab: ProcessSortTab,
    scroll_y_dip: f32,
    hovered: Option<FlyoutHitTarget>,
    pressed: Option<FlyoutHitTarget>,
    mouse_tracking: bool,
    ready_for_deactivate: bool,
    res: FlyoutResources,
}

impl FlyoutState {
    fn is_layered(&self) -> bool {
        self.appearance.backdrop == BackdropMode::Solid
    }

    fn viewport_height_dip(&self) -> f32 {
        px_to_dip(self.height_px as i32, dpi_to_scale(self.dpi))
    }

    fn max_scroll_dip(&self) -> f32 {
        (self.layout.content_height_dip - self.viewport_height_dip()).max(0.0)
    }

    fn clamp_scroll(&mut self) {
        self.scroll_y_dip = self.scroll_y_dip.clamp(0.0, self.max_scroll_dip());
    }

    fn update_geometry_if_needed(&mut self) {
        let scale = dpi_to_scale(self.dpi);
        let desired_w_px = dip_to_px(FLYOUT_WIDTH_DIP, scale).max(260);
        let desired_h_px = dip_to_px(self.layout.content_height_dip, scale).max(160);
        let rect = compute_flyout_rect(
            self.monitor_bounds,
            self.anchor_left_x,
            self.bar_top_px,
            desired_w_px,
            desired_h_px,
            scale,
        );
        let new_w = rect.width().max(1) as u32;
        let new_h = rect.height().max(1) as u32;
        if new_w != self.width_px || new_h != self.height_px {
            self.width_px = new_w;
            self.height_px = new_h;
            if let FlyoutBackend::Hwnd(ref rt) = self.res.backend {
                let sz = D2D_SIZE_U {
                    width: new_w,
                    height: new_h,
                };
                if unsafe { rt.Resize(&sz) }.is_err() {
                    self.res.backend = FlyoutBackend::None;
                }
            }
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    rect.left,
                    rect.top,
                    new_w as i32,
                    new_h as i32,
                    SWP_NOACTIVATE,
                );
            }
        }
        self.clamp_scroll();
    }

    fn request_repaint(&mut self) {
        if self.is_layered() {
            self.paint();
        } else {
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
    }

    fn paint(&mut self) {
        let layered = self.is_layered();
        let Some((rt, layered_dc)) = self.res.acquire_target(
            &self.render_ctx,
            self.hwnd,
            self.width_px,
            self.height_px,
            self.dpi,
            layered,
        ) else {
            return;
        };
        self.res.ensure_formats(&self.render_ctx);

        let scale = dpi_to_scale(self.dpi);
        let width_dip = self.width_px as f32 / scale;
        let height_dip = self.height_px as f32 / scale;
        let ap = &self.appearance;
        let dark = ap.dark_mode;

        let text_primary = if dark {
            rgba_f(0.96, 0.97, 0.99, 0.97)
        } else {
            rgba_f(0.08, 0.09, 0.13, 0.97)
        };
        let text_muted = if dark {
            rgba_f(0.78, 0.82, 0.89, 0.68)
        } else {
            rgba_f(0.24, 0.27, 0.34, 0.72)
        };
        let card_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.055)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.04)
        };
        let card_border = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.085)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.08)
        };
        let btn_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.07)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.055)
        };
        let btn_hover = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.13)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.10)
        };
        let btn_press = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.19)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.14)
        };
        let track_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.12)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.10)
        };
        let chart_bg = if dark {
            rgba_f(0.0, 0.0, 0.0, 0.22)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.04)
        };
        let guide_color = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.08)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.08)
        };
        let accent = ColorRgba::parse_hex(&ap.accent_color, Some(0.96))
            .unwrap_or(ColorRgba {
                r: 0x60,
                g: 0xCD,
                b: 0xFF,
                a: 0xF5,
            })
            .to_d2d_straight();
        let warn_col = if dark {
            rgba_f(0.99, 0.75, 0.26, 0.98)
        } else {
            rgba_f(0.76, 0.48, 0.04, 0.98)
        };
        let crit_col = if dark {
            rgba_f(0.96, 0.42, 0.42, 0.98)
        } else {
            rgba_f(0.78, 0.18, 0.18, 0.98)
        };
        let divider_col = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.10)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.10)
        };
        let proc_bar_col = rgba_f(accent.r, accent.g, accent.b, if dark { 0.20 } else { 0.16 });
        let outer_border = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.14)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.12)
        };

        let pick_alert_col = |level: AlertLevel| match level {
            AlertLevel::Normal => accent,
            AlertLevel::Warning => warn_col,
            AlertLevel::Critical => crit_col,
        };
        let pick_value_col = |level: AlertLevel| match level {
            AlertLevel::Normal => text_primary,
            AlertLevel::Warning => warn_col,
            AlertLevel::Critical => crit_col,
        };

        let base_tint = resolve_segment_tint(ap);
        let eff_radius = if ap.backdrop == BackdropMode::Solid {
            10.0
        } else {
            8.0
        };
        let snap = &self.snapshot;
        let lay = &self.layout;
        let scroll_y = self.scroll_y_dip;
        let header_bottom = lay.header_title.bottom + 4.0;
        let ctx = &self.render_ctx;
        let typo = self.res.tabular_typo.as_ref();

        unsafe {
            rt.BeginDraw();
            rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            let transparent = rgba_f(0.0, 0.0, 0.0, 0.0);
            rt.Clear(Some(&transparent));

            // Background fill matching AuraBar backdrop mode.
            if layered {
                let solid = ColorRgba {
                    r: base_tint.r,
                    g: base_tint.g,
                    b: base_tint.b,
                    a: 255,
                }
                .to_d2d_straight();
                if let Ok(b) = rt.CreateSolidColorBrush(&solid, None) {
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: width_dip.max(1.0),
                                bottom: height_dip.max(1.0),
                            },
                            radiusX: eff_radius,
                            radiusY: eff_radius,
                        },
                        &b,
                    );
                }
            } else if !segment_uses_swca_acrylic(ap.backdrop) {
                let alpha = (ap.tint_opacity.clamp(0.0, 1.0) * 0.78 * 255.0)
                    .max(175.0)
                    .min(242.0)
                    .round() as u8;
                let tint = ColorRgba {
                    r: base_tint.r,
                    g: base_tint.g,
                    b: base_tint.b,
                    a: alpha,
                }
                .to_d2d_straight();
                if let Ok(b) = rt.CreateSolidColorBrush(&tint, None) {
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: width_dip.max(1.0),
                                bottom: height_dip.max(1.0),
                            },
                            radiusX: eff_radius,
                            radiusY: eff_radius,
                        },
                        &b,
                    );
                }
            }

            if let Ok(ob) = rt.CreateSolidColorBrush(&outer_border, None) {
                let inset = 0.5;
                rt.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: inset,
                            top: inset,
                            right: (width_dip - inset).max(inset),
                            bottom: (height_dip - inset).max(inset),
                        },
                        radiusX: (eff_radius - inset).max(0.0),
                        radiusY: (eff_radius - inset).max(0.0),
                    },
                    &ob,
                    1.0,
                    None,
                );
            }

            let brush_fg = rt.CreateSolidColorBrush(&text_primary, None).ok();
            let brush_muted = rt.CreateSolidColorBrush(&text_muted, None).ok();
            let brush_card = rt.CreateSolidColorBrush(&card_bg, None).ok();
            let brush_card_border = rt.CreateSolidColorBrush(&card_border, None).ok();
            let brush_btn = rt.CreateSolidColorBrush(&btn_bg, None).ok();
            let brush_btn_hover = rt.CreateSolidColorBrush(&btn_hover, None).ok();
            let brush_btn_press = rt.CreateSolidColorBrush(&btn_press, None).ok();
            let brush_track = rt.CreateSolidColorBrush(&track_bg, None).ok();
            let brush_accent = rt.CreateSolidColorBrush(&accent, None).ok();
            let brush_warn = rt.CreateSolidColorBrush(&warn_col, None).ok();
            let brush_crit = rt.CreateSolidColorBrush(&crit_col, None).ok();
            let brush_divider = rt.CreateSolidColorBrush(&divider_col, None).ok();
            let brush_proc_bar = rt.CreateSolidColorBrush(&proc_bar_col, None).ok();

            let draw_card = |r: RectDip| {
                let rr = D2D1_ROUNDED_RECT {
                    rect: r.to_d2d(),
                    radiusX: 7.0,
                    radiusY: 7.0,
                };
                if let Some(cb) = brush_card.as_ref() {
                    rt.FillRoundedRectangle(&rr, cb);
                }
                if let Some(cbb) = brush_card_border.as_ref() {
                    rt.DrawRoundedRectangle(&rr, cbb, 1.0, None);
                }
            };

            let draw_header_btn = |r: RectDip, target: FlyoutHitTarget, label: Option<&str>| {
                let bg = if self.pressed == Some(target) {
                    brush_btn_press.as_ref()
                } else if self.hovered == Some(target) {
                    brush_btn_hover.as_ref()
                } else {
                    brush_btn.as_ref()
                };
                if let Some(b) = bg {
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: r.to_d2d(),
                            radiusX: 5.0,
                            radiusY: 5.0,
                        },
                        b,
                    );
                }
                if let Some(fb) = brush_fg.as_ref() {
                    if let Some(text) = label {
                        if let Some(fmt) = self.res.btn_fmt.as_ref() {
                            draw_text(ctx, &rt, text, fmt, r.to_d2d(), fb, None);
                        }
                    } else {
                        draw_gear_glyph(&rt, r, fb);
                    }
                }
            };

            // 1. Pinned header.
            if let (Some(fmt), Some(fb)) = (self.res.title_fmt.as_ref(), brush_fg.as_ref()) {
                draw_text(ctx, &rt, "Мониторинг", fmt, lay.header_title.to_d2d(), fb, None);
            }
            draw_header_btn(lay.taskmgr_btn, FlyoutHitTarget::TaskManagerBtn, Some("Диспетчер"));
            draw_header_btn(lay.resmon_btn, FlyoutHitTarget::ResourceMonitorBtn, Some("Ресурсы"));
            draw_header_btn(lay.settings_btn, FlyoutHitTarget::SettingsBtn, None);

            // Scrollable body clip.
            let body_clip = D2D_RECT_F {
                left: 1.0,
                top: header_bottom,
                right: (width_dip - 1.0).max(1.0),
                bottom: (height_dip - 2.0).max(header_bottom),
            };
            rt.PushAxisAlignedClip(&body_clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);

            // 2. CPU card.
            let cpu_card = lay.cpu_card.offset_y(-scroll_y);
            draw_card(cpu_card);
            let cpu_alert = classify_load_alert(snap.cpu_load_percent, self.monitor_cfg.warn_load_percent);
            let cpu_temp_alert = classify_temp_alert(snap.cpu_temp_c, self.monitor_cfg.warn_temp_celsius);
            let cpu_title_rect = RectDip::new(
                cpu_card.left + CARD_PAD_X_DIP,
                cpu_card.top + CARD_PAD_Y_DIP,
                cpu_card.left + CARD_PAD_X_DIP + 90.0,
                cpu_card.top + CARD_PAD_Y_DIP + 26.0,
            );
            if let (Some(fmt), Some(fb)) = (self.res.card_title_fmt.as_ref(), brush_fg.as_ref()) {
                draw_text(ctx, &rt, "Процессор", fmt, cpu_title_rect.to_d2d(), fb, None);
            }
            let cpu_pct_str = snap
                .cpu_load_percent
                .filter(|v| v.is_finite())
                .map(|v| format!("{:.0}%", v.clamp(0.0, 100.0).round()))
                .unwrap_or_else(|| "--%".to_string());
            let cpu_pct_rect = RectDip::new(
                cpu_card.right - CARD_PAD_X_DIP - 68.0,
                cpu_card.top + CARD_PAD_Y_DIP - 2.0,
                cpu_card.right - CARD_PAD_X_DIP,
                cpu_card.top + CARD_PAD_Y_DIP + 26.0,
            );
            if let Some(fmt) = self.res.big_value_fmt.as_ref() {
                if let Ok(vb) = rt.CreateSolidColorBrush(&pick_value_col(cpu_alert), None) {
                    draw_text(ctx, &rt, &cpu_pct_str, fmt, cpu_pct_rect.to_d2d(), &vb, typo);
                }
            }
            let (temp_str, _, temp_live) = format_cpu_temp_status(snap);
            let cpu_temp_rect = RectDip::new(
                cpu_title_rect.right + 4.0,
                cpu_card.top + CARD_PAD_Y_DIP,
                cpu_pct_rect.left - 8.0,
                cpu_card.top + CARD_PAD_Y_DIP + 26.0,
            );
            if let Some(fmt) = self.res.small_right_fmt.as_ref() {
                let tc = if temp_live {
                    pick_value_col(cpu_temp_alert)
                } else {
                    text_muted
                };
                if let Ok(tb) = rt.CreateSolidColorBrush(&tc, None) {
                    draw_text(ctx, &rt, &temp_str, fmt, cpu_temp_rect.to_d2d(), &tb, typo);
                }
            }
            let cpu_chart = lay.cpu_chart.offset_y(-scroll_y);
            draw_sparkline(
                ctx,
                &rt,
                cpu_chart,
                &snap.history.cpu_load,
                pick_alert_col(cpu_alert),
                chart_bg,
                guide_color,
                self.res.round_stroke.as_ref(),
            );
            // Adaptive per-core mini-bars grid.
            let per_core = snap
                .detailed
                .as_ref()
                .map(|d| d.per_core_cpu.as_slice())
                .unwrap_or(&[]);
            for (i, cr) in lay.core_rects.iter().enumerate() {
                let rr = cr.offset_y(-scroll_y);
                let val = per_core.get(i).copied().unwrap_or(0.0).clamp(0.0, 100.0);
                let core_alert = classify_load_alert(Some(val), self.monitor_cfg.warn_load_percent);
                if let Some(tb) = brush_track.as_ref() {
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: rr.to_d2d(),
                            radiusX: 2.5,
                            radiusY: 2.5,
                        },
                        tb,
                    );
                }
                if val > 0.5 {
                    let fh = (rr.height() * (val / 100.0)).max(2.0).min(rr.height());
                    let fill_rect = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: rr.left,
                            top: rr.bottom - fh,
                            right: rr.right,
                            bottom: rr.bottom,
                        },
                        radiusX: 2.0,
                        radiusY: 2.0,
                    };
                    let fb = match core_alert {
                        AlertLevel::Normal => brush_accent.as_ref(),
                        AlertLevel::Warning => brush_warn.as_ref(),
                        AlertLevel::Critical => brush_crit.as_ref(),
                    };
                    if let Some(fb) = fb {
                        rt.FillRoundedRectangle(&fill_rect, fb);
                    }
                }
            }

            // 3. GPU card.
            if let Some(gpu_lay) = &lay.gpu {
                let gc = gpu_lay.card.offset_y(-scroll_y);
                draw_card(gc);
                let gpu_name = snap
                    .gpu_name
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Видеокарта");
                let gpu_alert =
                    classify_load_alert(snap.gpu_load_percent, self.monitor_cfg.warn_load_percent);
                let gpu_temp_alert =
                    classify_temp_alert(snap.gpu_temp_celsius, self.monitor_cfg.warn_temp_celsius);
                let gpu_metrics_str = match (snap.gpu_load_percent, snap.gpu_temp_celsius) {
                    (Some(l), Some(t)) => format!("{:.0}% · {:.0}°C", l.round(), t.round()),
                    (Some(l), None) => format!("{:.0}%", l.round()),
                    (None, Some(t)) => format!("{:.0}°C", t.round()),
                    (None, None) => "VRAM (DXGI)".to_string(),
                };
                let metrics_w = 104.0;
                let name_rect = RectDip::new(
                    gc.left + CARD_PAD_X_DIP,
                    gc.top + CARD_PAD_Y_DIP,
                    gc.right - CARD_PAD_X_DIP - metrics_w - 6.0,
                    gc.top + CARD_PAD_Y_DIP + 22.0,
                );
                let metrics_rect = RectDip::new(
                    name_rect.right + 6.0,
                    gc.top + CARD_PAD_Y_DIP,
                    gc.right - CARD_PAD_X_DIP,
                    gc.top + CARD_PAD_Y_DIP + 22.0,
                );
                if let (Some(fmt), Some(fb)) = (self.res.card_title_fmt.as_ref(), brush_fg.as_ref()) {
                    draw_text(ctx, &rt, gpu_name, fmt, name_rect.to_d2d(), fb, None);
                }
                if let Some(fmt) = self.res.value_right_fmt.as_ref() {
                    let mc = if snap.gpu_load_percent.is_none() && snap.gpu_temp_celsius.is_none() {
                        text_muted
                    } else {
                        pick_value_col(match (gpu_alert, gpu_temp_alert) {
                            (AlertLevel::Critical, _) | (_, AlertLevel::Critical) => AlertLevel::Critical,
                            (AlertLevel::Warning, _) | (_, AlertLevel::Warning) => AlertLevel::Warning,
                            _ => AlertLevel::Normal,
                        })
                    };
                    if let Ok(mb) = rt.CreateSolidColorBrush(&mc, None) {
                        draw_text(ctx, &rt, &gpu_metrics_str, fmt, metrics_rect.to_d2d(), &mb, typo);
                    }
                }
                if let Some(chart_r) = gpu_lay.chart {
                    draw_sparkline(
                        ctx,
                        &rt,
                        chart_r.offset_y(-scroll_y),
                        &snap.history.gpu_load,
                        pick_alert_col(gpu_alert),
                        chart_bg,
                        guide_color,
                        self.res.round_stroke.as_ref(),
                    );
                }
                if let (Some(lbl_r), Some(bar_r), Some(total)) =
                    (gpu_lay.vram_label, gpu_lay.vram_bar, snap.vram_total_bytes.filter(|&t| t > 0))
                {
                    let used = snap.vram_used_bytes.unwrap_or(0);
                    let pct = (used as f64 / total as f64 * 100.0).clamp(0.0, 100.0) as f32;
                    let lr = lbl_r.offset_y(-scroll_y);
                    let br = bar_r.offset_y(-scroll_y);
                    if let (Some(fmt), Some(mb)) = (self.res.body_muted_fmt.as_ref(), brush_muted.as_ref()) {
                        draw_text(ctx, &rt, "Видеопамять (VRAM)", fmt, lr.to_d2d(), mb, None);
                    }
                    let vram_txt = format!("{} / {}", format_gb_ru(used), format_gb_ru(total));
                    if let (Some(fmt), Some(fb)) = (self.res.small_right_fmt.as_ref(), brush_fg.as_ref()) {
                        draw_text(ctx, &rt, &vram_txt, fmt, lr.to_d2d(), fb, typo);
                    }
                    let vram_alert = classify_load_alert(Some(pct), self.monitor_cfg.warn_load_percent);
                    if let Some(tb) = brush_track.as_ref() {
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: br.to_d2d(),
                                radiusX: 2.5,
                                radiusY: 2.5,
                            },
                            tb,
                        );
                    }
                    let fw = (br.width() * (pct / 100.0)).max(if used > 0 { 3.0 } else { 0.0 });
                    if fw > 0.0 {
                        let fc = pick_alert_col(vram_alert);
                        if let Ok(fb) = rt.CreateSolidColorBrush(&fc, None) {
                            rt.FillRoundedRectangle(
                                &D2D1_ROUNDED_RECT {
                                    rect: D2D_RECT_F {
                                        left: br.left,
                                        top: br.top,
                                        right: (br.left + fw).min(br.right),
                                        bottom: br.bottom,
                                    },
                                    radiusX: 2.5,
                                    radiusY: 2.5,
                                },
                                &fb,
                            );
                        }
                    }
                }
                if let Some(er) = gpu_lay.extra_row {
                    let mut parts = Vec::with_capacity(2);
                    if let Some(w) = snap.gpu_power_watts.filter(|v| v.is_finite()) {
                        parts.push(format!("{w:.1} Вт"));
                    }
                    if let Some(fan) = snap.gpu_fan_percent {
                        parts.push(format!("Кулер {fan}%"));
                    }
                    if !parts.is_empty() {
                        if let (Some(fmt), Some(mb)) =
                            (self.res.body_muted_fmt.as_ref(), brush_muted.as_ref())
                        {
                            draw_text(
                                ctx,
                                &rt,
                                &parts.join(" · "),
                                fmt,
                                er.offset_y(-scroll_y).to_d2d(),
                                mb,
                                typo,
                            );
                        }
                    }
                }
            }

            // 4. RAM & Network card.
            let rc = lay.ram_card.offset_y(-scroll_y);
            draw_card(rc);
            let ram_hdr = RectDip::new(
                rc.left + CARD_PAD_X_DIP,
                rc.top + CARD_PAD_Y_DIP,
                rc.right - CARD_PAD_X_DIP,
                rc.top + CARD_PAD_Y_DIP + 20.0,
            );
            let ram_alert =
                classify_load_alert(snap.ram_load_percent, self.monitor_cfg.warn_load_percent);
            if let (Some(fmt), Some(fb)) = (self.res.card_title_fmt.as_ref(), brush_fg.as_ref()) {
                draw_text(ctx, &rt, "ОЗУ", fmt, ram_hdr.to_d2d(), fb, None);
            }
            let ram_val_txt = match (snap.ram_used_bytes, snap.ram_total_bytes, snap.ram_load_percent)
            {
                (Some(u), Some(t), Some(p)) if t > 0 => {
                    format!("{} / {} · {:.0}%", format_gb_ru(u), format_gb_ru(t), p.round())
                }
                (Some(u), Some(t), None) if t > 0 => {
                    format!("{} / {}", format_gb_ru(u), format_gb_ru(t))
                }
                _ => "--".to_string(),
            };
            if let Some(fmt) = self.res.value_right_fmt.as_ref() {
                if let Ok(vb) = rt.CreateSolidColorBrush(&pick_value_col(ram_alert), None) {
                    draw_text(ctx, &rt, &ram_val_txt, fmt, ram_hdr.to_d2d(), &vb, typo);
                }
            }
            let rbar = lay.ram_bar.offset_y(-scroll_y);
            if let Some(tb) = brush_track.as_ref() {
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: rbar.to_d2d(),
                        radiusX: 3.0,
                        radiusY: 3.0,
                    },
                    tb,
                );
            }
            let ram_ratio = snap.ram_load_percent.unwrap_or(0.0).clamp(0.0, 100.0) / 100.0;
            if ram_ratio > 0.0 {
                let fc = pick_alert_col(ram_alert);
                if let Ok(fb) = rt.CreateSolidColorBrush(&fc, None) {
                    let fw = (rbar.width() * ram_ratio).max(3.0);
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: rbar.left,
                                top: rbar.top,
                                right: (rbar.left + fw).min(rbar.right),
                                bottom: rbar.bottom,
                            },
                            radiusX: 3.0,
                            radiusY: 3.0,
                        },
                        &fb,
                    );
                }
            }
            let ram_free_str = match (snap.ram_used_bytes, snap.ram_total_bytes) {
                (Some(u), Some(t)) => format_bytes_gb(t.saturating_sub(u)),
                _ => "--".to_string(),
            };
            let commit_str = match (snap.commit_used_bytes, snap.commit_total_bytes) {
                (Some(cu), Some(ct)) => {
                    format!("{} / {}", format_bytes_gb(cu), format_bytes_gb(ct))
                }
                _ => "--".to_string(),
            };
            let subline_txt = format!("Свободно: {ram_free_str} · Выделено (Commit): {commit_str}");
            if let (Some(fmt), Some(mb)) = (self.res.body_muted_fmt.as_ref(), brush_muted.as_ref()) {
                draw_text(
                    ctx,
                    &rt,
                    &subline_txt,
                    fmt,
                    lay.ram_subline.offset_y(-scroll_y).to_d2d(),
                    mb,
                    typo,
                );
            }
            if let Some(db) = brush_divider.as_ref() {
                let dy = (lay.ram_divider_y - scroll_y).floor() + 0.5;
                rt.DrawLine(
                    pt2!(rc.left + CARD_PAD_X_DIP, dy),
                    pt2!(rc.right - CARD_PAD_X_DIP, dy),
                    db,
                    1.0,
                    None,
                );
            }
            let net_r = lay.net_row.offset_y(-scroll_y);
            if let (Some(fmt), Some(mb)) = (self.res.body_left_fmt.as_ref(), brush_muted.as_ref()) {
                draw_text(ctx, &rt, "Сеть", fmt, net_r.to_d2d(), mb, None);
            }
            let net_txt = format!(
                "↓ {} · ↑ {}",
                format_net_speed_ru(snap.net_rx_bytes_per_sec),
                format_net_speed_ru(snap.net_tx_bytes_per_sec)
            );
            if let (Some(fmt), Some(fb)) = (self.res.small_right_fmt.as_ref(), brush_fg.as_ref()) {
                draw_text(ctx, &rt, &net_txt, fmt, net_r.to_d2d(), fb, typo);
            }

            // 5. Top-5 Processes card.
            let pc = lay.proc_card.offset_y(-scroll_y);
            draw_card(pc);
            let t_cpu = lay.proc_tab_cpu.offset_y(-scroll_y);
            let t_ram = lay.proc_tab_ram.offset_y(-scroll_y);
            let proc_hdr = RectDip::new(
                pc.left + CARD_PAD_X_DIP,
                t_cpu.top,
                t_cpu.left - 8.0,
                t_cpu.bottom,
            );
            if let (Some(fmt), Some(fb)) = (self.res.card_title_fmt.as_ref(), brush_fg.as_ref()) {
                draw_text(ctx, &rt, "Топ-5 процессов", fmt, proc_hdr.to_d2d(), fb, None);
            }

            let tab_frame = RectDip::new(t_cpu.left, t_cpu.top, t_ram.right, t_ram.bottom);
            if let Some(tb) = brush_track.as_ref() {
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: tab_frame.to_d2d(),
                        radiusX: 5.0,
                        radiusY: 5.0,
                    },
                    tb,
                );
            }
            let active_tab_rect = match self.process_tab {
                ProcessSortTab::Cpu => t_cpu,
                ProcessSortTab::Ram => t_ram,
            };
            let active_tab_pill = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: active_tab_rect.left + 1.5,
                    top: active_tab_rect.top + 1.5,
                    right: active_tab_rect.right - 1.5,
                    bottom: active_tab_rect.bottom - 1.5,
                },
                radiusX: 4.0,
                radiusY: 4.0,
            };
            if let Some(ab) = brush_accent.as_ref() {
                let soft = rgba_f(accent.r, accent.g, accent.b, if dark { 0.28 } else { 0.24 });
                if let Ok(sb) = rt.CreateSolidColorBrush(&soft, None) {
                    rt.FillRoundedRectangle(&active_tab_pill, &sb);
                }
                let _ = ab;
            }
            for (rect, label, is_sel) in [
                (t_cpu, "По ЦП", self.process_tab == ProcessSortTab::Cpu),
                (t_ram, "По ОЗУ", self.process_tab == ProcessSortTab::Ram),
            ] {
                if let Some(fmt) = self.res.tab_fmt.as_ref() {
                    let b = if is_sel {
                        brush_fg.as_ref()
                    } else {
                        brush_muted.as_ref()
                    };
                    if let Some(b) = b {
                        draw_text(ctx, &rt, label, fmt, rect.to_d2d(), b, None);
                    }
                }
            }

            let empty_slice: &[TopProcessEntry] = &[];
            let entries = match (&snap.detailed, self.process_tab) {
                (Some(d), ProcessSortTab::Cpu) => d.top_by_cpu.as_slice(),
                (Some(d), ProcessSortTab::Ram) => d.top_by_ram.as_slice(),
                (None, _) => empty_slice,
            };
            if entries.is_empty() {
                let msg_r = RectDip::new(
                    pc.left + CARD_PAD_X_DIP,
                    lay.proc_rows[0].top - scroll_y,
                    pc.right - CARD_PAD_X_DIP,
                    lay.proc_rows[4].bottom - scroll_y,
                );
                if let (Some(fmt), Some(mb)) = (self.res.btn_fmt.as_ref(), brush_muted.as_ref()) {
                    draw_text(ctx, &rt, "Сбор данных...", fmt, msg_r.to_d2d(), mb, None);
                }
            } else {
                let max_cpu = entries
                    .iter()
                    .map(|e| e.cpu_percent)
                    .fold(0.0_f32, f32::max)
                    .max(25.0);
                let max_ram = entries.iter().map(|e| e.ram_bytes).max().unwrap_or(1).max(1);
                for (i, row_r) in lay.proc_rows.iter().enumerate() {
                    let Some(entry) = entries.get(i) else {
                        break;
                    };
                    let rr = row_r.offset_y(-scroll_y);
                    let ratio = match self.process_tab {
                        ProcessSortTab::Cpu => (entry.cpu_percent / max_cpu).clamp(0.0, 1.0),
                        ProcessSortTab::Ram => (entry.ram_bytes as f64 / max_ram as f64) as f32,
                    };
                    if ratio > 0.01 {
                        if let Some(pb) = brush_proc_bar.as_ref() {
                            rt.FillRoundedRectangle(
                                &D2D1_ROUNDED_RECT {
                                    rect: D2D_RECT_F {
                                        left: rr.left,
                                        top: rr.top + 1.0,
                                        right: (rr.left + rr.width() * ratio).min(rr.right),
                                        bottom: rr.bottom - 1.0,
                                    },
                                    radiusX: 4.0,
                                    radiusY: 4.0,
                                },
                                pb,
                            );
                        }
                    }
                    let val_w = 68.0;
                    let name_r = RectDip::new(rr.left + 6.0, rr.top, rr.right - val_w - 6.0, rr.bottom);
                    let val_r = RectDip::new(rr.right - val_w, rr.top, rr.right - 6.0, rr.bottom);
                    if let (Some(fmt), Some(fb)) = (self.res.body_left_fmt.as_ref(), brush_fg.as_ref()) {
                        draw_text(ctx, &rt, &entry.display_name(), fmt, name_r.to_d2d(), fb, None);
                    }
                    let val_str = match self.process_tab {
                        ProcessSortTab::Cpu => format!("{:.1}%", entry.cpu_percent.clamp(0.0, 100.0)),
                        ProcessSortTab::Ram => format_ram_entry_ru(entry.ram_bytes),
                    };
                    if let (Some(fmt), Some(fb)) =
                        (self.res.small_right_fmt.as_ref(), brush_fg.as_ref())
                    {
                        draw_text(ctx, &rt, &val_str, fmt, val_r.to_d2d(), fb, typo);
                    }
                }
            }

            rt.PopAxisAlignedClip();

            // Thin scrollbar when content exceeds viewport height.
            let max_s = self.max_scroll_dip();
            if max_s > 1.0 {
                if let Some(sb) = rt
                    .CreateSolidColorBrush(
                        &rgba_f(1.0, 1.0, 1.0, if dark { 0.24 } else { 0.20 }),
                        None,
                    )
                    .ok()
                {
                    let track_t = header_bottom + 4.0;
                    let track_b = (height_dip - 8.0).max(track_t + 1.0);
                    let track_h = track_b - track_t;
                    let ratio = (height_dip / lay.content_height_dip.max(1.0)).clamp(0.15, 1.0);
                    let thumb_h = (track_h * ratio).max(20.0).min(track_h);
                    let thumb_t = track_t + (track_h - thumb_h) * (scroll_y / max_s).clamp(0.0, 1.0);
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: width_dip - 5.5,
                                top: thumb_t,
                                right: width_dip - 2.5,
                                bottom: thumb_t + thumb_h,
                            },
                            radiusX: 1.5,
                            radiusY: 1.5,
                        },
                        &sb,
                    );
                }
            }

            if let Err(err) = rt.EndDraw(None, None) {
                if err.code() == D2DERR_RECREATE_TARGET {
                    warn!("D2DERR_RECREATE_TARGET in AuraBarMonitorFlyout; dropping resources");
                    self.res.drop_all();
                } else {
                    warn!(error = %err, "AuraBarMonitorFlyout EndDraw failed");
                }
                return;
            }

            if let Some(mem_dc) = layered_dc {
                let size = SIZE {
                    cx: self.width_px as i32,
                    cy: self.height_px as i32,
                };
                let pt_src = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let _ = UpdateLayeredWindow(
                    self.hwnd,
                    None,
                    None,
                    Some(&size),
                    Some(mem_dc),
                    Some(&pt_src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
            }
        }
    }
}

/// Lazily creates and displays the single-instance `AuraBarMonitorFlyout` window.
///
/// Must be called strictly OUTSIDE any `RefCell::borrow_mut()` on `CoordinatorState`.
pub fn open_monitor_flyout(params: OpenMonitorFlyoutParams) -> bool {
    // Destroy any existing instance cleanly first.
    if is_monitor_flyout_open() {
        close_monitor_flyout("reopen");
    }

    ensure_flyout_class_registered();

    let logical_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8)
        .clamp(1, MAX_RENDERED_CORES);
    let dpi = params.dpi.max(DEFAULT_DPI);
    let scale = dpi_to_scale(dpi);
    let layout = compute_flyout_layout(&params.snapshot, logical_cpus);
    let desired_w_px = dip_to_px(layout.width_dip, scale).max(260);
    let desired_h_px = dip_to_px(layout.content_height_dip, scale).max(160);
    let rect = compute_flyout_rect(
        params.monitor_bounds,
        params.anchor_left_x,
        params.bar_top_px,
        desired_w_px,
        desired_h_px,
        scale,
    );

    let Ok(hinstance) = (unsafe { GetModuleHandleW(None) }) else {
        warn!("GetModuleHandleW failed while opening AuraBarMonitorFlyout");
        return false;
    };

    // NO WS_EX_NOACTIVATE so WA_INACTIVE and VK_ESCAPE work natively.
    let ex_style = WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
    let hwnd = match unsafe {
        CreateWindowExW(
            ex_style,
            FLYOUT_CLASS_NAME,
            w!("Мониторинг"),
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
    } {
        Ok(h) => h,
        Err(err) => {
            warn!(error = %err, "CreateWindowExW(AuraBarMonitorFlyout) failed");
            return false;
        }
    };

    let flyout_ap = flyout_appearance_for(&params.appearance);
    let shape_key = SegmentShapeKey::from_appearance(&flyout_ap);

    let state = Box::new(RefCell::new(FlyoutState {
        hwnd,
        coordinator_hwnd: params.coordinator_hwnd,
        hmonitor_raw: params.hmonitor_raw,
        monitor_bounds: params.monitor_bounds,
        dpi,
        anchor_left_x: params.anchor_left_x,
        bar_top_px: params.bar_top_px,
        width_px: rect.width().max(1) as u32,
        height_px: rect.height().max(1) as u32,
        render_ctx: params.render_ctx,
        appearance: flyout_ap,
        last_shape_key: Some(shape_key),
        monitor_cfg: params.monitor_cfg,
        snapshot: params.snapshot,
        logical_cpus,
        layout,
        process_tab: ProcessSortTab::Cpu,
        scroll_y_dip: 0.0,
        hovered: None,
        pressed: None,
        mouse_tracking: false,
        ready_for_deactivate: false,
        res: FlyoutResources::new(),
    }));

    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
    }
    ACTIVE_FLYOUT_HWND.with(|c| c.set(hwnd.0 as isize));
    ACTIVE_FLYOUT_HMONITOR.with(|c| c.set(params.hmonitor_raw));

    apply_segment_shape_and_backdrop(hwnd, None, shape_key);

    // Paint synchronously before ShowWindow so the first frame is crisp (especially LayeredSolid).
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<FlyoutState>;
        if let Some(cell) = ptr.as_ref() {
            if let Ok(mut st) = cell.try_borrow_mut() {
                st.paint();
            }
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    force_foreground_window(hwnd);
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<FlyoutState>;
        if let Some(cell) = ptr.as_ref() {
            if let Ok(mut st) = cell.try_borrow_mut() {
                st.ready_for_deactivate = true;
            }
        }
    }
    debug!(
        hwnd = format_args!("0x{:X}", hwnd.0 as usize),
        hmonitor = params.hmonitor_raw,
        x = rect.left,
        y = rect.top,
        w = rect.width(),
        h = rect.height(),
        "Opened lazy AuraBarMonitorFlyout"
    );
    true
}

/// Pushes a live telemetry/config update into the currently open flyout without recreating its HWND.
///
/// Must be called strictly OUTSIDE any `RefCell::borrow_mut()` on `CoordinatorState`.
pub fn update_monitor_flyout(snapshot: &MonitorSnapshot, appearance: &AppearanceConfig, monitor_cfg: &MonitorConfig) {
    let raw = ACTIVE_FLYOUT_HWND.with(Cell::get);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut _);
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        ACTIVE_FLYOUT_HWND.with(|c| c.set(0));
        ACTIVE_FLYOUT_HMONITOR.with(|c| c.set(0));
        return;
    }

    let shape_transition = unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<FlyoutState>;
        ptr.as_ref().and_then(|cell| {
            let mut st = cell.try_borrow_mut().ok()?;
            let next_ap = flyout_appearance_for(appearance);
            let next_key = SegmentShapeKey::from_appearance(&next_ap);
            let trans = if st.last_shape_key != Some(next_key) {
                let prev = st.last_shape_key.replace(next_key);
                Some((prev, next_key))
            } else {
                None
            };
            st.appearance = next_ap;
            st.monitor_cfg = monitor_cfg.clone();
            st.snapshot = snapshot.clone();
            st.layout = compute_flyout_layout(&st.snapshot, st.logical_cpus);
            st.update_geometry_if_needed();
            if trans.is_some() {
                st.res.drop_all();
            }
            trans
        })
    };

    if let Some((prev, next)) = shape_transition {
        apply_segment_shape_and_backdrop(hwnd, prev, next);
    }

    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<FlyoutState>;
        if let Some(cell) = ptr.as_ref() {
            if let Ok(mut st) = cell.try_borrow_mut() {
                st.request_repaint();
            }
        }
    }
}

/// Closes and completely destroys `AuraBarMonitorFlyout`, unloading all Direct2D/DirectWrite resources.
///
/// Must be called strictly OUTSIDE any `RefCell::borrow_mut()` on `CoordinatorState`.
pub fn close_monitor_flyout(reason: &str) {
    let raw = ACTIVE_FLYOUT_HWND.with(Cell::get);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut _);
    if unsafe { IsWindow(Some(hwnd)).as_bool() } {
        debug!(
            hwnd = format_args!("0x{:X}", hwnd.0 as usize),
            reason,
            "Closing lazy AuraBarMonitorFlyout"
        );
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    } else {
        ACTIVE_FLYOUT_HWND.with(|c| c.set(0));
        ACTIVE_FLYOUT_HMONITOR.with(|c| c.set(0));
    }
}

fn client_coords(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

unsafe extern "system" fn flyout_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<FlyoutState>;

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if !st.is_layered() {
                        st.paint();
                    }
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let state_code = (wparam.0 & 0xFFFF) as u32;
            if state_code == WA_INACTIVE {
                let should_close = ptr
                    .as_ref()
                    .and_then(|cell| cell.try_borrow().ok())
                    .is_some_and(|st| st.ready_for_deactivate);
                if should_close {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_ESCAPE.0 {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            let (cx, cy) = client_coords(lparam);
            if let Some(cell) = ptr.as_ref() {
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
                    let hit = st
                        .layout
                        .hit_test(px_to_dip(cx, scale), px_to_dip(cy, scale), st.scroll_y_dip);
                    if hit != st.hovered {
                        st.hovered = hit;
                        st.request_repaint();
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.mouse_tracking = false;
                    let changed = st.hovered.take().is_some() || st.pressed.take().is_some();
                    if changed {
                        st.request_repaint();
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (cx, cy) = client_coords(lparam);
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let scale = dpi_to_scale(st.dpi);
                    let hit = st
                        .layout
                        .hit_test(px_to_dip(cx, scale), px_to_dip(cy, scale), st.scroll_y_dip);
                    if hit != st.pressed {
                        st.pressed = hit;
                        st.request_repaint();
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (cx, cy) = client_coords(lparam);
            let mut deferred_action: Option<(HWND, usize, isize)> = None;
            let mut should_close = false;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let prev_pressed = st.pressed.take();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = st
                        .layout
                        .hit_test(px_to_dip(cx, scale), px_to_dip(cy, scale), st.scroll_y_dip);
                    match (prev_pressed, hit) {
                        (Some(a), Some(b)) if a == b => match b {
                            FlyoutHitTarget::TaskManagerBtn => {
                                deferred_action = Some((
                                    st.coordinator_hwnd,
                                    MONITOR_FLYOUT_ACTION_TASKMGR,
                                    st.hmonitor_raw,
                                ));
                                should_close = true;
                            }
                            FlyoutHitTarget::ResourceMonitorBtn => {
                                deferred_action = Some((
                                    st.coordinator_hwnd,
                                    MONITOR_FLYOUT_ACTION_RESMON,
                                    st.hmonitor_raw,
                                ));
                                should_close = true;
                            }
                            FlyoutHitTarget::SettingsBtn => {
                                deferred_action = Some((
                                    st.coordinator_hwnd,
                                    MONITOR_FLYOUT_ACTION_SETTINGS,
                                    st.hmonitor_raw,
                                ));
                                should_close = true;
                            }
                            FlyoutHitTarget::ProcessTabCpu => {
                                st.process_tab = ProcessSortTab::Cpu;
                                st.request_repaint();
                            }
                            FlyoutHitTarget::ProcessTabRam => {
                                st.process_tab = ProcessSortTab::Ram;
                                st.request_repaint();
                            }
                        },
                        _ => {
                            if prev_pressed.is_some() {
                                st.request_repaint();
                            }
                        }
                    }
                }
            }
            if let Some((coord, action, hmon)) = deferred_action {
                if !coord.is_invalid() {
                    let _ = PostMessageW(
                        Some(coord),
                        WM_APP_MONITOR_FLYOUT_ACTION,
                        WPARAM(action),
                        LPARAM(hmon),
                    );
                }
            }
            if should_close {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16;
            if delta != 0 {
                if let Some(cell) = ptr.as_ref() {
                    if let Ok(mut st) = cell.try_borrow_mut() {
                        let max_s = st.max_scroll_dip();
                        if max_s > 0.0 {
                            let step = -(delta as f32 / 120.0) * SCROLL_STEP_DIP;
                            let next = (st.scroll_y_dip + step).clamp(0.0, max_s);
                            if (next - st.scroll_y_dip).abs() > 0.1 {
                                st.scroll_y_dip = next;
                                st.request_repaint();
                            }
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let mut notify: Option<(HWND, isize)> = None;
            if ACTIVE_FLYOUT_HWND.with(Cell::get) == hwnd.0 as isize {
                ACTIVE_FLYOUT_HWND.with(|c| c.set(0));
                ACTIVE_FLYOUT_HMONITOR.with(|c| c.set(0));
            }
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.res.drop_all();
                    notify = Some((st.coordinator_hwnd, st.hmonitor_raw));
                }
            }
            if let Some((coord, hmon)) = notify {
                if !coord.is_invalid() {
                    let _ = PostMessageW(
                        Some(coord),
                        WM_APP_MONITOR_FLYOUT_CLOSED,
                        WPARAM(hmon as usize),
                        LPARAM(0),
                    );
                }
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            if ACTIVE_FLYOUT_HWND.with(Cell::get) == hwnd.0 as isize {
                ACTIVE_FLYOUT_HWND.with(|c| c.set(0));
                ACTIVE_FLYOUT_HMONITOR.with(|c| c.set(0));
            }
            let raw = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut RefCell<FlyoutState>;
            if !raw.is_null() {
                let boxed = Box::from_raw(raw);
                if let Ok(mut st) = boxed.try_borrow_mut() {
                    st.res.drop_all();
                }
                drop(boxed);
                debug!("Unloaded AuraBarMonitorFlyout Direct2D/DirectWrite resources");
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::details::DetailedTelemetry;
    use crate::monitor::gpu::GpuBackendKind;

    #[test]
    fn compute_flyout_rect_aligns_and_clamps_on_primary_and_display2() {
        // Primary monitor: 1920x1080 @ 100%, bar top at 1026, left segment at x=12.
        let primary = RectPx::new(0, 0, 1920, 1080);
        let r = compute_flyout_rect(primary, 12, 1026, 392, 520, 1.0);
        assert_eq!(r.left, 12);
        assert_eq!(r.width(), 392);
        assert_eq!(r.bottom, 1018); // 8 px gap above bar_top_px
        assert_eq!(r.top, 498);

        // Right-edge clamping on primary.
        let r_right = compute_flyout_rect(primary, 1800, 1026, 392, 400, 1.0);
        assert_eq!(r_right.right, 1912); // 1920 - 8 margin
        assert_eq!(r_right.left, 1520);

        // Tall flyout clamped strictly inside monitor top margin.
        let r_tall = compute_flyout_rect(primary, 12, 1026, 392, 2000, 1.0);
        assert_eq!(r_tall.top, 8);
        assert_eq!(r_tall.bottom, 1018);

        // Secondary left monitor (DISPLAY2: negative X -1920..0 x 0..1080).
        let display2 = RectPx::new(-1920, 0, 0, 1080);
        let r2 = compute_flyout_rect(display2, -1908, 1026, 392, 480, 1.0);
        assert_eq!(r2.left, -1908);
        assert_eq!(r2.right, -1516);
        assert_eq!(r2.bottom, 1018);
        assert!(r2.left >= display2.left && r2.right <= display2.right);

        // Overflowing negative edge clamps to -1920 + 8 = -1912.
        let r2_clamped = compute_flyout_rect(display2, -1920, 1026, 392, 480, 1.0);
        assert_eq!(r2_clamped.left, -1912);
        assert_eq!(r2_clamped.right, -1520);

        // High DPI (150%): 8 DIP gap/margin -> 12 px.
        let r_hidpi = compute_flyout_rect(primary, 10, 1000, 588, 600, 1.5);
        assert_eq!(r_hidpi.left, 12);
        assert_eq!(r_hidpi.bottom, 988);
    }

    #[test]
    fn flyout_layout_adapts_core_grid_gpu_card_and_hit_tests() {
        let mut snap = MonitorSnapshot {
            cpu_load_percent: Some(32.0),
            cpu_temp_c: Some(54.0),
            temp_bridge: TempBridgeStatus::Hwinfo,
            gpu_available: true,
            gpu_backend: GpuBackendKind::Nvml,
            gpu_name: Some("NVIDIA GeForce RTX 4060 Ti".to_string()),
            gpu_load_percent: Some(15.0),
            gpu_temp_celsius: Some(42.0),
            vram_used_bytes: Some(2_000_000_000),
            vram_total_bytes: Some(8_589_934_592),
            gpu_power_watts: Some(12.5),
            gpu_fan_percent: Some(0),
            ram_load_percent: Some(52.0),
            ram_used_bytes: Some(17_000_000_000),
            ram_total_bytes: Some(34_359_738_368),
            commit_used_bytes: Some(20_000_000_000),
            commit_total_bytes: Some(40_000_000_000),
            net_rx_bytes_per_sec: Some(1_048_576),
            net_tx_bytes_per_sec: Some(262_144),
            has_initial_sample: true,
            history: Default::default(),
            detailed: Some(DetailedTelemetry {
                per_core_cpu: vec![10.0; 16],
                top_by_cpu: Vec::new(),
                top_by_ram: Vec::new(),
            }),
        };

        let lay_full = compute_flyout_layout(&snap, 16);
        assert_eq!(lay_full.core_rects.len(), 16);
        assert!(lay_full.gpu.is_some());
        assert_eq!(lay_full.proc_rows.len(), 5);

        // Hit-test header buttons (unscrolled).
        let center = |r: RectDip| ((r.left + r.right) * 0.5, (r.top + r.bottom) * 0.5);
        let (x, y) = center(lay_full.taskmgr_btn);
        assert_eq!(lay_full.hit_test(x, y, 0.0), Some(FlyoutHitTarget::TaskManagerBtn));
        let (x, y) = center(lay_full.resmon_btn);
        assert_eq!(lay_full.hit_test(x, y, 0.0), Some(FlyoutHitTarget::ResourceMonitorBtn));
        let (x, y) = center(lay_full.settings_btn);
        assert_eq!(lay_full.hit_test(x, y, 0.0), Some(FlyoutHitTarget::SettingsBtn));

        // Hit-test process tabs with scroll offset.
        let scroll = 40.0;
        let (x, y) = center(lay_full.proc_tab_cpu.offset_y(-scroll));
        assert_eq!(lay_full.hit_test(x, y, scroll), Some(FlyoutHitTarget::ProcessTabCpu));
        let (x, y) = center(lay_full.proc_tab_ram.offset_y(-scroll));
        assert_eq!(lay_full.hit_test(x, y, scroll), Some(FlyoutHitTarget::ProcessTabRam));

        // Without GPU info, GPU card disappears and total height shrinks cleanly.
        snap.gpu_available = false;
        snap.gpu_name = None;
        snap.vram_total_bytes = None;
        let lay_no_gpu = compute_flyout_layout(&snap, 16);
        assert!(lay_no_gpu.gpu.is_none());
        assert!(lay_no_gpu.content_height_dip < lay_full.content_height_dip);
    }
}
