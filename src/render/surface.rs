use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;

use tracing::warn;
use windows::core::Result;
use windows::Win32::Foundation::{COLORREF, D2DERR_RECREATE_TARGET, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT,
    D2D_RECT_F, D2D_SIZE_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap, ID2D1DCRenderTarget, ID2D1Factory, ID2D1HwndRenderTarget, ID2D1RenderTarget,
    ID2D1SolidColorBrush, ID2D1StrokeStyle, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_SMALL,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES, D2D1_CAP_STYLE_ROUND,
    D2D1_DASH_STYLE_SOLID, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_ELLIPSE, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_LINE_JOIN_ROUND, D2D1_PRESENT_OPTIONS_NONE,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES, D2D1_SWEEP_DIRECTION_CLOCKWISE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, IDWriteTypography, DWRITE_FONT_FEATURE,
    DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_RANGE,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC,
    HGDIOBJ,
};
use windows::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};

use crate::config::{AppearanceConfig, BackdropMode, ColorRgba, MonitorLayoutStyle, MonitorMetricGroup, SizePreset};
use crate::monitor::items::{
    inline_slot_layout_metrics, AlertLevel, MonitorItemLayout, MonitorVisualSnapshot, SpanTone,
};
use crate::render::icons::{CachedIcon, IconCache, IconKey};
use crate::render::RenderContext;
use crate::taskbar::items::{
    is_center_item_active, CenterItemKind, CenterItemLayout, SystemButtonKind,
};
use crate::tray::items::{TrayItemKind, TrayItemLayout, TrayVisualSnapshot};
use crate::tray::network::NetworkKind;
use crate::tray::overflow_popup::snap_icon_rect_dip;
use crate::tray::volume::VolumeIconState;
use crate::win32::dpi::dpi_to_scale;
use crate::win32::dwm::{
    resolve_segment_corner_mode_and_radius, resolve_segment_tint, segment_uses_swca_acrylic,
    CornerClipMode,
};

macro_rules! pt2 {
    ($x:expr, $y:expr) => {{
        let mut p = D2D1_ELLIPSE::default().point;
        p.X = $x;
        p.Y = $y;
        p
    }};
}

/// RAII 32bpp premultiplied BGRA DIB section + memory DC used by `UpdateLayeredWindow`
/// in `CornerClipMode::LayeredSolid` (`BackdropMode::Solid`).
struct LayeredDibBuffer {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    width_px: u32,
    height_px: u32,
}

impl LayeredDibBuffer {
    fn create(width_px: u32, height_px: u32) -> Result<Self> {
        let w = width_px.max(1);
        let h = height_px.max(1);
        unsafe {
            let mem_dc = CreateCompatibleDC(None);
            if mem_dc.is_invalid() {
                return Err(windows::core::Error::from_thread());
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down 32bpp premultiplied BGRA DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits: *mut c_void = null_mut();
            let bitmap = match CreateDIBSection(
                Some(mem_dc),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            ) {
                Ok(bmp) if !bmp.is_invalid() => bmp,
                Ok(_) => {
                    let _ = DeleteDC(mem_dc);
                    return Err(windows::core::Error::from_thread());
                }
                Err(err) => {
                    let _ = DeleteDC(mem_dc);
                    return Err(err);
                }
            };

            let old_obj = SelectObject(mem_dc, bitmap.into());
            if old_obj.is_invalid() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                return Err(windows::core::Error::from_thread());
            }

            Ok(Self {
                mem_dc,
                bitmap,
                old_obj,
                width_px: w,
                height_px: h,
            })
        }
    }
}

impl Drop for LayeredDibBuffer {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() {
                // Restore original GDI object before deleting DIB and DC (0 GDI leaks).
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

enum SurfaceBackend {
    None,
    Hwnd(ID2D1HwndRenderTarget),
    Layered {
        target: ID2D1DCRenderTarget,
        dib: LayeredDibBuffer,
    },
}

/// Hardware-accelerated Direct2D surface bound to a single taskbar segment HWND.
///
/// Uses `ID2D1HwndRenderTarget` for native DWM/SWCA blur modes and `ID2D1DCRenderTarget` +
/// 32bpp premultiplied DIB + `UpdateLayeredWindow` for `BackdropMode::Solid`.
/// Stores per-target `ID2D1Bitmap` uploads lazily so multiple monitors work cleanly and
/// everything is rebuilt automatically after `D2DERR_RECREATE_TARGET` or backend switches.
pub struct SegmentSurface {
    hwnd: HWND,
    backend: SurfaceBackend,
    bitmap_cache: HashMap<IconKey, (u64, ID2D1Bitmap)>,
    cached_font_size: f32,
    label_fmt_normal: Option<IDWriteTextFormat>,
    label_fmt_active: Option<IDWriteTextFormat>,
    badge_fmt: Option<IDWriteTextFormat>,
    clock_time_fmt: Option<IDWriteTextFormat>,
    clock_date_fmt: Option<IDWriteTextFormat>,
    tray_lang_fmt: Option<IDWriteTextFormat>,
    monitor_label_fmt: Option<IDWriteTextFormat>,
    monitor_value_trailing_fmt: Option<IDWriteTextFormat>,
    monitor_value_leading_fmt: Option<IDWriteTextFormat>,
    monitor_two_line_top_fmt: Option<IDWriteTextFormat>,
    monitor_two_line_muted_fmt: Option<IDWriteTextFormat>,
    tabular_typography: Option<IDWriteTypography>,
    round_stroke: Option<ID2D1StrokeStyle>,
    width_px: u32,
    height_px: u32,
    dpi: f32,
}

impl SegmentSurface {
    pub fn new(hwnd: HWND, width_px: u32, height_px: u32, dpi: u32) -> Self {
        Self {
            hwnd,
            backend: SurfaceBackend::None,
            bitmap_cache: HashMap::new(),
            cached_font_size: 0.0,
            label_fmt_normal: None,
            label_fmt_active: None,
            badge_fmt: None,
            clock_time_fmt: None,
            clock_date_fmt: None,
            tray_lang_fmt: None,
            monitor_label_fmt: None,
            monitor_value_trailing_fmt: None,
            monitor_value_leading_fmt: None,
            monitor_two_line_top_fmt: None,
            monitor_two_line_muted_fmt: None,
            tabular_typography: None,
            round_stroke: None,
            width_px: width_px.max(1),
            height_px: height_px.max(1),
            dpi: dpi.max(96) as f32,
        }
    }

    /// Drops any incompatible render target / GDI DIB buffer before switching between
    /// `LayeredSolid` (`WS_EX_LAYERED`) and standard DWM/SWCA presentation.
    pub fn set_layered_mode(&mut self, layered: bool) {
        let matches = matches!(
            (&self.backend, layered),
            (SurfaceBackend::Layered { .. }, true)
                | (SurfaceBackend::Hwnd(_), false)
                | (SurfaceBackend::None, _)
        );
        if !matches {
            self.drop_target();
        }
    }

    fn acquire_render_target(
        &mut self,
        ctx: &RenderContext,
        layered: bool,
    ) -> Result<(ID2D1RenderTarget, Option<HDC>)> {
        self.set_layered_mode(layered);
        if layered {
            if matches!(self.backend, SurfaceBackend::None) {
                let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: self.dpi,
                    dpiY: self.dpi,
                    usage: D2D1_RENDER_TARGET_USAGE_NONE,
                    minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
                };
                let target = unsafe { ctx.d2d_factory.CreateDCRenderTarget(&rt_props)? };
                unsafe {
                    target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                }
                let dib = LayeredDibBuffer::create(self.width_px, self.height_px)?;
                self.bitmap_cache.clear();
                self.backend = SurfaceBackend::Layered { target, dib };
            }

            let SurfaceBackend::Layered { target, dib } = &mut self.backend else {
                unreachable!("layered backend initialized above");
            };
            if dib.width_px != self.width_px || dib.height_px != self.height_px {
                *dib = LayeredDibBuffer::create(self.width_px, self.height_px)?;
            }
            let sub_rect = RECT {
                left: 0,
                top: 0,
                right: self.width_px as i32,
                bottom: self.height_px as i32,
            };
            unsafe {
                target.SetDpi(self.dpi, self.dpi);
                target.BindDC(dib.mem_dc, &sub_rect)?;
            }
            let rt: ID2D1RenderTarget = (&**target).clone();
            Ok((rt, Some(dib.mem_dc)))
        } else {
            if matches!(self.backend, SurfaceBackend::None) {
                let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: self.dpi,
                    dpiY: self.dpi,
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
                    ctx.d2d_factory
                        .CreateHwndRenderTarget(&rt_props, &hwnd_props)?
                };
                self.bitmap_cache.clear();
                self.backend = SurfaceBackend::Hwnd(rt);
            }

            let SurfaceBackend::Hwnd(rt) = &self.backend else {
                unreachable!("hwnd backend initialized above");
            };
            let base_rt: ID2D1RenderTarget = (&**rt).clone();
            Ok((base_rt, None))
        }
    }

    fn finish_frame(&mut self, rt: &ID2D1RenderTarget, layered_dc: Option<HDC>, label: &str) {
        if let Err(err) = unsafe { rt.EndDraw(None, None) } {
            if err.code() == D2DERR_RECREATE_TARGET {
                warn!(segment = label, "D2DERR_RECREATE_TARGET encountered; dropping render target and bitmaps");
                self.drop_target();
            } else {
                warn!(segment = label, error = %err, "D2D EndDraw failed");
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
            // NOTE: pptDst = None keeps the current window position and never alters WS_VISIBLE.
            if let Err(err) = unsafe {
                UpdateLayeredWindow(
                    self.hwnd,
                    None,
                    None,
                    Some(&size),
                    Some(mem_dc),
                    Some(&pt_src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
            } {
                warn!(segment = label, error = %err, "UpdateLayeredWindow failed");
            }
        }
    }

    fn ensure_text_formats(&mut self, ctx: &RenderContext, font_size_dip: f32) {
        if (self.cached_font_size - font_size_dip).abs() < 0.01
            && self.label_fmt_normal.is_some()
            && self.label_fmt_active.is_some()
            && self.badge_fmt.is_some()
            && self.clock_time_fmt.is_some()
            && self.clock_date_fmt.is_some()
            && self.tray_lang_fmt.is_some()
            && self.monitor_label_fmt.is_some()
            && self.monitor_value_trailing_fmt.is_some()
            && self.monitor_value_leading_fmt.is_some()
            && self.monitor_two_line_top_fmt.is_some()
            && self.monitor_two_line_muted_fmt.is_some()
        {
            return;
        }
        self.cached_font_size = font_size_dip;
        self.label_fmt_normal = ctx.create_label_text_format(font_size_dip, false).ok();
        self.label_fmt_active = ctx.create_label_text_format(font_size_dip, true).ok();
        self.badge_fmt = ctx
            .create_badge_text_format((font_size_dip - 3.0).max(8.5))
            .ok();
        self.clock_time_fmt = ctx
            .create_badge_text_format((font_size_dip - 0.5).max(11.0))
            .ok();
        let date_fmt = ctx
            .create_label_text_format((font_size_dip - 2.2).max(9.5), false)
            .ok();
        if let Some(ref f) = date_fmt {
            unsafe {
                let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            }
        }
        self.clock_date_fmt = date_fmt;
        self.tray_lang_fmt = ctx
            .create_badge_text_format((font_size_dip - 1.2).max(10.0))
            .ok();

        let mon_inline_size = (font_size_dip - 1.2).max(10.0);
        let mon_top_size = (font_size_dip - 1.0).max(10.0);
        let mon_sub_size = (font_size_dip - 2.4).max(9.0);
        self.monitor_label_fmt = create_monitor_text_format(
            ctx,
            mon_inline_size,
            false,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        );
        self.monitor_value_trailing_fmt = create_monitor_text_format(
            ctx,
            mon_inline_size,
            true,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
        );
        self.monitor_value_leading_fmt = create_monitor_text_format(
            ctx,
            mon_inline_size,
            true,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        );
        self.monitor_two_line_top_fmt = create_monitor_text_format(
            ctx,
            mon_top_size,
            true,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        );
        self.monitor_two_line_muted_fmt = create_monitor_text_format(
            ctx,
            mon_sub_size,
            false,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        );
        if self.tabular_typography.is_none() {
            self.tabular_typography = unsafe {
                ctx.dwrite_factory.CreateTypography().ok().and_then(|typo| {
                    let feat = DWRITE_FONT_FEATURE {
                        nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
                        parameter: 1,
                    };
                    typo.AddFontFeature(feat).ok()?;
                    Some(typo)
                })
            };
        }
    }

    fn ensure_round_stroke(&mut self, ctx: &RenderContext) -> Option<ID2D1StrokeStyle> {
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
        self.round_stroke.clone()
    }

    fn drop_target(&mut self) {
        self.backend = SurfaceBackend::None;
        self.bitmap_cache.clear();
    }

    pub fn resize(&mut self, width_px: u32, height_px: u32, dpi: u32) {
        self.width_px = width_px.max(1);
        self.height_px = height_px.max(1);
        self.dpi = dpi.max(96) as f32;

        let mut recreate = false;
        match &mut self.backend {
            SurfaceBackend::Hwnd(rt) => {
                unsafe {
                    rt.SetDpi(self.dpi, self.dpi);
                }
                let size = D2D_SIZE_U {
                    width: self.width_px,
                    height: self.height_px,
                };
                if let Err(err) = unsafe { rt.Resize(&size) } {
                    warn!(error = %err, "D2D render target Resize failed; will recreate");
                    recreate = true;
                }
            }
            SurfaceBackend::Layered { target, dib } => {
                unsafe {
                    target.SetDpi(self.dpi, self.dpi);
                }
                // Only reallocate the DIB section when physical pixel dimensions actually change.
                if dib.width_px != self.width_px || dib.height_px != self.height_px {
                    match LayeredDibBuffer::create(self.width_px, self.height_px) {
                        Ok(new_dib) => *dib = new_dib,
                        Err(err) => {
                            warn!(error = %err, "LayeredDibBuffer resize failed; will recreate");
                            recreate = true;
                        }
                    }
                }
            }
            SurfaceBackend::None => {}
        }
        if recreate {
            self.drop_target();
        }
    }

    fn get_or_create_bitmap(
        &mut self,
        rt: &ID2D1RenderTarget,
        icon: &CachedIcon,
    ) -> Option<ID2D1Bitmap> {
        if let Some((ver, bmp)) = self.bitmap_cache.get(&icon.key) {
            if *ver == icon.version {
                return Some(bmp.clone());
            }
        }

        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let pitch = icon.image.width.checked_mul(4)?;
        let size = D2D_SIZE_U {
            width: icon.image.width,
            height: icon.image.height,
        };
        let bmp = unsafe {
            rt.CreateBitmap(
                size,
                Some(icon.image.bgra_premultiplied.as_ptr().cast()),
                pitch,
                &props,
            )
            .ok()?
        };
        self.bitmap_cache
            .insert(icon.key.clone(), (icon.version, bmp.clone()));
        Some(bmp)
    }

    /// Renders the Stage 2 interactive center segment: system buttons, pinned apps,
    /// open/grouped windows, WIC-backed icons, DirectWrite ellipsis labels, badges,
    /// hover/press highlights, and active indicator pills.
    #[allow(clippy::too_many_arguments)]
    pub fn paint_center_segment(
        &mut self,
        ctx: &RenderContext,
        appearance: &AppearanceConfig,
        preset: SizePreset,
        items: &[CenterItemLayout],
        separator_x_dip: Option<f32>,
        active_system_button: Option<SystemButtonKind>,
        hovered_idx: Option<usize>,
        pressed_idx: Option<usize>,
        icon_cache: &mut IconCache,
    ) {
        let layered = appearance.backdrop == BackdropMode::Solid;
        let (rt, layered_dc) = match self.acquire_render_target(ctx, layered) {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, layered, "Failed to acquire D2D render target for center segment");
                return;
            }
        };

        let metrics = preset.metrics();
        self.ensure_text_formats(ctx, metrics.font_size_dip);

        // Pre-resolve all icons before BeginDraw so cross-process timeouts never run mid-frame.
        let mut resolved_icons: Vec<Option<CachedIcon>> = Vec::with_capacity(items.len());
        let mut active_keys: HashSet<IconKey> = HashSet::new();
        for item in items {
            let icon = match &item.kind {
                CenterItemKind::System(_) => None,
                CenterItemKind::PinnedApp { exe_path, .. } => {
                    icon_cache.resolve_exe_icon(&ctx.wic_factory, exe_path)
                }
                CenterItemKind::Window { .. } | CenterItemKind::AppGroup { .. } => {
                    if let Some(hwnd_raw) = item.icon_hwnd_raw {
                        icon_cache.resolve_window_icon(
                            &ctx.wic_factory,
                            HWND(hwnd_raw as *mut _),
                            item.icon_exe_path.as_deref(),
                        )
                    } else if let Some(path) = item.icon_exe_path.as_deref() {
                        icon_cache.resolve_exe_icon(&ctx.wic_factory, path)
                    } else {
                        None
                    }
                }
            };
            if let Some(ref ci) = icon {
                active_keys.insert(ci.key.clone());
            }
            resolved_icons.push(icon);
        }

        // Release GPU bitmaps for windows/apps no longer displayed on this monitor.
        self.bitmap_cache.retain(|k, _| active_keys.contains(k));

        let mut bitmaps: Vec<Option<ID2D1Bitmap>> = Vec::with_capacity(resolved_icons.len());
        for opt_icon in &resolved_icons {
            let bmp = opt_icon
                .as_ref()
                .and_then(|ci| self.get_or_create_bitmap(&rt, ci));
            bitmaps.push(bmp);
        }

        let scale = dpi_to_scale(self.dpi as u32);
        let width_dip = self.width_px as f32 / scale;
        let height_dip = self.height_px as f32 / scale;
        let dark = appearance.dark_mode;

        let text_primary = if dark {
            rgba_f(0.95, 0.96, 0.99, 0.96)
        } else {
            rgba_f(0.09, 0.10, 0.14, 0.96)
        };
        let text_muted = if dark {
            rgba_f(0.84, 0.86, 0.91, 0.78)
        } else {
            rgba_f(0.20, 0.22, 0.28, 0.80)
        };
        let accent = ColorRgba::parse_hex(&appearance.accent_color, Some(0.98))
            .unwrap_or(ColorRgba {
                r: 0x60,
                g: 0xCD,
                b: 0xFF,
                a: 0xFA,
            })
            .to_d2d_straight();
        let accent_text = if dark {
            rgba_f(0.06, 0.09, 0.14, 1.0)
        } else {
            rgba_f(1.0, 1.0, 1.0, 1.0)
        };
        let sep_color = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.16)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.14)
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
        let active_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.09)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.06)
        };
        let inactive_pill = if dark {
            rgba_f(0.85, 0.87, 0.92, 0.48)
        } else {
            rgba_f(0.25, 0.27, 0.34, 0.46)
        };
        let fallback_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.14)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.11)
        };

        let icon_dip = metrics.icon_size_dip;
        let text_opts = D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT;

        unsafe {
            rt.BeginDraw();
            paint_segment_background_and_border(&rt, appearance, width_dip, height_dip);

            let brush_text = rt.CreateSolidColorBrush(&text_primary, None).ok();
            let brush_muted = rt.CreateSolidColorBrush(&text_muted, None).ok();
            let brush_accent = rt.CreateSolidColorBrush(&accent, None).ok();
            let brush_accent_text = rt.CreateSolidColorBrush(&accent_text, None).ok();
            let brush_hover = rt.CreateSolidColorBrush(&hover_bg, None).ok();
            let brush_press = rt.CreateSolidColorBrush(&press_bg, None).ok();
            let brush_active_bg = rt.CreateSolidColorBrush(&active_bg, None).ok();
            let brush_inactive_pill = rt.CreateSolidColorBrush(&inactive_pill, None).ok();
            let brush_fallback = rt.CreateSolidColorBrush(&fallback_bg, None).ok();

            if let (Some(sep_x), Ok(sep_brush)) =
                (separator_x_dip, rt.CreateSolidColorBrush(&sep_color, None))
            {
                let mut p0 = D2D1_ELLIPSE::default().point;
                p0.X = sep_x;
                p0.Y = 9.0;
                let mut p1 = D2D1_ELLIPSE::default().point;
                p1.X = sep_x;
                p1.Y = (height_dip - 9.0).max(9.0);
                rt.DrawLine(p0, p1, &sep_brush, 1.0, None);
            }

            for (idx, item) in items.iter().enumerate() {
                let [l, t, r, b] = item.rect_dip;
                let item_w = (r - l).max(1.0);
                let item_h = (b - t).max(1.0);

                let is_hovered = hovered_idx == Some(idx);
                let is_pressed = pressed_idx == Some(idx);
                let is_active = is_center_item_active(item, active_system_button);
                let is_minimized = match &item.kind {
                    CenterItemKind::Window { is_minimized, .. } => *is_minimized,
                    CenterItemKind::AppGroup { windows, .. } => {
                        windows.iter().all(|w| w.is_minimized)
                    }
                    _ => false,
                };

                let bg_brush = if is_pressed {
                    brush_press.as_ref()
                } else if is_hovered {
                    brush_hover.as_ref()
                } else if is_active {
                    brush_active_bg.as_ref()
                } else {
                    None
                };

                if let Some(bg) = bg_brush {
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
                    rt.FillRoundedRectangle(&pill, bg);
                }

                let eff_icon = icon_dip.min((item_w - 6.0).max(12.0)).min((item_h - 8.0).max(12.0));
                let icon_left = if item.show_label {
                    l + 8.0
                } else {
                    l + (item_w - eff_icon) * 0.5
                };
                let lift_icon = matches!(
                    item.kind,
                    CenterItemKind::Window { .. } | CenterItemKind::AppGroup { .. }
                ) || (matches!(item.kind, CenterItemKind::System(_)) && is_active);
                let icon_top = t + (item_h - eff_icon) * 0.5 - if lift_icon { 1.0 } else { 0.0 };
                let icon_rect = D2D_RECT_F {
                    left: icon_left,
                    top: icon_top,
                    right: icon_left + eff_icon,
                    bottom: icon_top + eff_icon,
                };

                match &item.kind {
                    CenterItemKind::System(sys_kind) => {
                        match sys_kind {
                            SystemButtonKind::Start => {
                                if let Some(ab) = brush_accent.as_ref() {
                                    draw_start_glyph(&rt, icon_rect, ab);
                                }
                            }
                            SystemButtonKind::Search => {
                                if let Some(tb) = brush_text.as_ref() {
                                    draw_search_glyph(&rt, icon_rect, tb);
                                }
                            }
                            SystemButtonKind::TaskView => {
                                if let (Some(tb), Some(ab)) =
                                    (brush_text.as_ref(), brush_accent.as_ref())
                                {
                                    draw_task_view_glyph(&rt, icon_rect, tb, ab);
                                }
                            }
                        }
                        if is_active {
                            let pill_w = 16.0_f32.min((item_w - 6.0).max(4.0));
                            let pill_h = 3.0;
                            let pill_x = l + (item_w - pill_w) * 0.5;
                            let pill_y = b - pill_h - 1.0;
                            let indicator = D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: pill_x,
                                    top: pill_y,
                                    right: pill_x + pill_w,
                                    bottom: pill_y + pill_h,
                                },
                                radiusX: 1.5,
                                radiusY: 1.5,
                            };
                            if let Some(ab) = brush_accent.as_ref() {
                                rt.FillRoundedRectangle(&indicator, ab);
                            }
                        }
                    }
                    CenterItemKind::PinnedApp { label, .. }
                    | CenterItemKind::Window { title: label, .. }
                    | CenterItemKind::AppGroup { label, .. } => {
                        let opacity = if is_minimized { 0.62 } else { 1.0 };
                        if let Some(bmp) = bitmaps.get(idx).and_then(|o| o.as_ref()) {
                            rt.DrawBitmap(
                                bmp,
                                Some(&icon_rect),
                                opacity,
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
                            if let (Some(fmt), Some(tb)) =
                                (self.badge_fmt.as_ref(), brush_text.as_ref())
                            {
                                let initial: String = label
                                    .chars()
                                    .next()
                                    .unwrap_or('?')
                                    .to_uppercase()
                                    .collect();
                                let utf16: Vec<u16> = initial.encode_utf16().collect();
                                rt.DrawText(
                                    &utf16,
                                    fmt,
                                    &icon_rect,
                                    tb,
                                    text_opts,
                                    DWRITE_MEASURING_MODE_NATURAL,
                                );
                            }
                        }

                        // Group window count badge in top-right corner of the icon.
                        if let CenterItemKind::AppGroup { windows, .. } = &item.kind {
                            if windows.len() >= 2 {
                                if let (Some(ab), Some(atb), Some(fmt)) = (
                                    brush_accent.as_ref(),
                                    brush_accent_text.as_ref(),
                                    self.badge_fmt.as_ref(),
                                ) {
                                    let count_text = if windows.len() > 9 {
                                        "9+".to_string()
                                    } else {
                                        windows.len().to_string()
                                    };
                                    let bw = if count_text.len() > 1 { 16.0 } else { 13.0 };
                                    let bh = 13.0;
                                    let br = D2D_RECT_F {
                                        left: (icon_rect.right - bw * 0.55).max(l + 1.0),
                                        top: (icon_rect.top - bh * 0.35).max(t + 1.0),
                                        right: (icon_rect.right - bw * 0.55 + bw).min(r - 1.0),
                                        bottom: (icon_rect.top - bh * 0.35 + bh).min(b - 1.0),
                                    };
                                    let rounded = D2D1_ROUNDED_RECT {
                                        rect: br,
                                        radiusX: bh * 0.5,
                                        radiusY: bh * 0.5,
                                    };
                                    rt.FillRoundedRectangle(&rounded, ab);
                                    let utf16: Vec<u16> = count_text.encode_utf16().collect();
                                    rt.DrawText(
                                        &utf16,
                                        fmt,
                                        &br,
                                        atb,
                                        text_opts,
                                        DWRITE_MEASURING_MODE_NATURAL,
                                    );
                                }
                            }
                        }

                        // Optional label text with DirectWrite character-level ellipsis trimming.
                        if item.show_label {
                            let text_left = icon_rect.right + 7.0;
                            let text_right = r - 7.0;
                            if text_right > text_left + 4.0 {
                                let fmt_opt = if is_active {
                                    self.label_fmt_active.as_ref()
                                } else {
                                    self.label_fmt_normal.as_ref()
                                };
                                let tb_opt = if is_active {
                                    brush_text.as_ref()
                                } else {
                                    brush_muted.as_ref()
                                };
                                if let (Some(fmt), Some(tb)) = (fmt_opt, tb_opt) {
                                    let text_rect = D2D_RECT_F {
                                        left: text_left,
                                        top: t,
                                        right: text_right,
                                        bottom: b - 2.0,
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

                        // Bottom activity indicator pill for running windows and groups.
                        if matches!(
                            item.kind,
                            CenterItemKind::Window { .. } | CenterItemKind::AppGroup { .. }
                        ) {
                            let is_group = matches!(item.kind, CenterItemKind::AppGroup { .. });
                            let pill_w = (if is_active {
                                if item.show_label { 22.0_f32 } else { 16.0_f32 }
                            } else if is_group {
                                10.0_f32
                            } else {
                                6.0_f32
                            })
                            .min((item_w - 6.0).max(4.0));
                            let pill_h = 3.0;
                            let pill_x = l + (item_w - pill_w) * 0.5;
                            let pill_y = b - pill_h - 1.0;
                            let indicator = D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: pill_x,
                                    top: pill_y,
                                    right: pill_x + pill_w,
                                    bottom: pill_y + pill_h,
                                },
                                radiusX: 1.5,
                                radiusY: 1.5,
                            };
                            let pill_brush = if is_active {
                                brush_accent.as_ref()
                            } else {
                                brush_inactive_pill.as_ref()
                            };
                            if let Some(pb) = pill_brush {
                                rt.FillRoundedRectangle(&indicator, pb);
                            }
                        }
                    }
                }
            }

            self.finish_frame(&rt, layered_dc, "center");
        }
    }

    /// Renders the Stage 3 interactive right system segment: chevron, volume, network,
    /// keyboard layout, two-line clock/date, and notification bell with crisp Direct2D vectors.
    #[allow(clippy::too_many_arguments)]
    pub fn paint_right_segment(
        &mut self,
        ctx: &RenderContext,
        appearance: &AppearanceConfig,
        preset: SizePreset,
        items: &[TrayItemLayout],
        snapshot: &TrayVisualSnapshot,
        hovered_idx: Option<usize>,
        pressed_idx: Option<usize>,
    ) {
        let layered = appearance.backdrop == BackdropMode::Solid;
        let (rt, layered_dc) = match self.acquire_render_target(ctx, layered) {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, layered, "Failed to acquire D2D render target for right segment");
                return;
            }
        };

        let metrics = preset.metrics();
        self.ensure_text_formats(ctx, metrics.font_size_dip);
        let stroke = self.ensure_round_stroke(ctx);

        // Lazily upload/reuse GPU bitmaps for pinned tray icons before BeginDraw.
        let mut pinned_bitmaps: Vec<Option<ID2D1Bitmap>> =
            Vec::with_capacity(snapshot.pinned_icons.len());
        let mut active_pinned_keys: HashSet<IconKey> = HashSet::new();
        for pin in &snapshot.pinned_icons {
            let bmp = pin.icon.as_ref().and_then(|img| {
                let key = IconKey::Tray(pin.key.clone());
                active_pinned_keys.insert(key.clone());
                let ci = CachedIcon {
                    key,
                    version: pin.icon_version,
                    image: std::rc::Rc::clone(img),
                };
                self.get_or_create_bitmap(&rt, &ci)
            });
            pinned_bitmaps.push(bmp);
        }
        self.bitmap_cache
            .retain(|k, _| active_pinned_keys.contains(k));

        let scale = dpi_to_scale(self.dpi as u32);
        let width_dip = self.width_px as f32 / scale;
        let height_dip = self.height_px as f32 / scale;
        let dark = appearance.dark_mode;

        let text_primary = if dark {
            rgba_f(0.95, 0.96, 0.99, 0.96)
        } else {
            rgba_f(0.09, 0.10, 0.14, 0.96)
        };
        let text_muted = if dark {
            rgba_f(0.84, 0.86, 0.91, 0.78)
        } else {
            rgba_f(0.20, 0.22, 0.28, 0.80)
        };
        let icon_dim = if dark {
            rgba_f(0.84, 0.86, 0.91, 0.36)
        } else {
            rgba_f(0.20, 0.22, 0.28, 0.34)
        };
        let accent = ColorRgba::parse_hex(&appearance.accent_color, Some(0.98))
            .unwrap_or(ColorRgba {
                r: 0x60,
                g: 0xCD,
                b: 0xFF,
                a: 0xFA,
            })
            .to_d2d_straight();
        let warning = rgba_f(0.99, 0.76, 0.28, 0.98);
        let danger = rgba_f(0.96, 0.42, 0.42, 0.96);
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
        let active_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.10)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.07)
        };
        let fallback_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.14)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.11)
        };

        let text_opts = D2D1_DRAW_TEXT_OPTIONS_CLIP;

        unsafe {
            rt.BeginDraw();
            paint_segment_background_and_border(&rt, appearance, width_dip, height_dip);

            let brush_fg = rt.CreateSolidColorBrush(&text_primary, None).ok();
            let brush_muted = rt.CreateSolidColorBrush(&text_muted, None).ok();
            let brush_dim = rt.CreateSolidColorBrush(&icon_dim, None).ok();
            let brush_accent = rt.CreateSolidColorBrush(&accent, None).ok();
            let brush_warning = rt.CreateSolidColorBrush(&warning, None).ok();
            let brush_danger = rt.CreateSolidColorBrush(&danger, None).ok();
            let brush_hover = rt.CreateSolidColorBrush(&hover_bg, None).ok();
            let brush_press = rt.CreateSolidColorBrush(&press_bg, None).ok();
            let brush_active = rt.CreateSolidColorBrush(&active_bg, None).ok();
            let brush_fallback = rt.CreateSolidColorBrush(&fallback_bg, None).ok();

            for (idx, item) in items.iter().enumerate() {
                let [l, t, r, b] = item.rect_dip;
                let item_w = (r - l).max(1.0);
                let item_h = (b - t).max(1.0);
                let is_hovered = hovered_idx == Some(idx);
                let is_pressed = pressed_idx == Some(idx);
                let is_active = match item.kind {
                    TrayItemKind::Chevron => snapshot.active_overflow,
                    TrayItemKind::Volume | TrayItemKind::Network => snapshot.active_quick_settings,
                    TrayItemKind::Clock | TrayItemKind::Notifications => {
                        snapshot.active_notifications
                    }
                    TrayItemKind::PinnedIcon(_) | TrayItemKind::KeyboardLayout => false,
                };

                let bg_brush = if is_pressed {
                    brush_press.as_ref()
                } else if is_hovered {
                    brush_hover.as_ref()
                } else if is_active {
                    brush_active.as_ref()
                } else {
                    None
                };

                if let Some(bg) = bg_brush {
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
                    rt.FillRoundedRectangle(&pill, bg);
                }

                let eff_icon = 16.0_f32
                    .min((item_w - 6.0).max(10.0))
                    .min((item_h - 10.0).max(10.0));
                let cx = (l + r) * 0.5;
                let cy = (t + b) * 0.5 - if is_active { 1.0 } else { 0.0 };
                let icon_rect = D2D_RECT_F {
                    left: cx - eff_icon * 0.5,
                    top: cy - eff_icon * 0.5,
                    right: cx + eff_icon * 0.5,
                    bottom: cy + eff_icon * 0.5,
                };

                match item.kind {
                    TrayItemKind::Chevron => {
                        if let Some(fg) = brush_fg.as_ref() {
                            draw_chevron_glyph(
                                &rt,
                                icon_rect,
                                snapshot.active_overflow,
                                fg,
                                stroke.as_ref(),
                            );
                        }
                    }
                    TrayItemKind::PinnedIcon(pin_idx) => {
                        let snapped = snap_icon_rect_dip(item.rect_dip, 16.0, scale);
                        let pin_rect = D2D_RECT_F {
                            left: snapped[0],
                            top: snapped[1],
                            right: snapped[2],
                            bottom: snapped[3],
                        };
                        if let Some(bmp) = pinned_bitmaps.get(pin_idx).and_then(|o| o.as_ref()) {
                            rt.DrawBitmap(
                                bmp,
                                Some(&pin_rect),
                                1.0,
                                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                None,
                            );
                        } else if let Some(fb) = brush_fallback.as_ref() {
                            let badge = D2D1_ROUNDED_RECT {
                                rect: pin_rect,
                                radiusX: 3.5,
                                radiusY: 3.5,
                            };
                            rt.FillRoundedRectangle(&badge, fb);
                            if let (Some(fmt), Some(fg)) =
                                (self.badge_fmt.as_ref(), brush_fg.as_ref())
                            {
                                let initial: String = snapshot
                                    .pinned_icons
                                    .get(pin_idx)
                                    .and_then(|p| p.label.trim().chars().next())
                                    .map(|c| c.to_uppercase().collect())
                                    .unwrap_or_else(|| "•".to_string());
                                let utf16: Vec<u16> = initial.encode_utf16().collect();
                                rt.DrawText(
                                    &utf16,
                                    fmt,
                                    &pin_rect,
                                    fg,
                                    text_opts,
                                    DWRITE_MEASURING_MODE_NATURAL,
                                );
                            }
                        }
                    }
                    TrayItemKind::Volume => {
                        if let (Some(fg), Some(muted), Some(danger_b)) = (
                            brush_fg.as_ref(),
                            brush_muted.as_ref(),
                            brush_danger.as_ref(),
                        ) {
                            draw_volume_glyph(
                                &ctx.d2d_factory,
                                &rt,
                                icon_rect,
                                snapshot.volume_icon,
                                fg,
                                muted,
                                danger_b,
                                stroke.as_ref(),
                            );
                        }
                    }
                    TrayItemKind::Network => {
                        if let (Some(fg), Some(dim), Some(warn_b), Some(muted)) = (
                            brush_fg.as_ref(),
                            brush_dim.as_ref(),
                            brush_warning.as_ref(),
                            brush_muted.as_ref(),
                        ) {
                            draw_network_glyph(
                                &ctx.d2d_factory,
                                &rt,
                                icon_rect,
                                snapshot.network_kind,
                                fg,
                                dim,
                                warn_b,
                                muted,
                                stroke.as_ref(),
                            );
                        }
                    }
                    TrayItemKind::KeyboardLayout => {
                        if let (Some(fmt), Some(fg)) =
                            (self.tray_lang_fmt.as_ref(), brush_fg.as_ref())
                        {
                            let rect = D2D_RECT_F {
                                left: l + 2.0,
                                top: t,
                                right: r - 2.0,
                                bottom: b,
                            };
                            let utf16: Vec<u16> = snapshot.lang_code.encode_utf16().collect();
                            rt.DrawText(
                                &utf16,
                                fmt,
                                &rect,
                                fg,
                                text_opts,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );
                        }
                    }
                    TrayItemKind::Clock => {
                        let mid_y = t + item_h * 0.50;
                        if let (Some(fmt_t), Some(fg)) =
                            (self.clock_time_fmt.as_ref(), brush_fg.as_ref())
                        {
                            let time_rect = D2D_RECT_F {
                                left: l + 2.0,
                                top: t + 1.0,
                                right: r - 2.0,
                                bottom: mid_y + 2.0,
                            };
                            let utf16: Vec<u16> = snapshot.clock_time.encode_utf16().collect();
                            rt.DrawText(
                                &utf16,
                                fmt_t,
                                &time_rect,
                                fg,
                                text_opts,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );
                        }
                        if let (Some(fmt_d), Some(muted)) =
                            (self.clock_date_fmt.as_ref(), brush_muted.as_ref())
                        {
                            let date_rect = D2D_RECT_F {
                                left: l + 2.0,
                                top: mid_y - 2.0,
                                right: r - 2.0,
                                bottom: b - 1.0,
                            };
                            let utf16: Vec<u16> = snapshot.clock_date.encode_utf16().collect();
                            rt.DrawText(
                                &utf16,
                                fmt_d,
                                &date_rect,
                                muted,
                                text_opts,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );
                        }
                    }
                    TrayItemKind::Notifications => {
                        if let Some(fg) = brush_fg.as_ref() {
                            draw_bell_glyph(&ctx.d2d_factory, &rt, icon_rect, fg, stroke.as_ref());
                        }
                    }
                }

                if is_active {
                    let pill_w = 14.0_f32.min((item_w - 8.0).max(4.0));
                    let pill_h = 2.5;
                    let pill_x = l + (item_w - pill_w) * 0.5;
                    let pill_y = b - pill_h - 1.0;
                    let indicator = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: pill_x,
                            top: pill_y,
                            right: pill_x + pill_w,
                            bottom: pill_y + pill_h,
                        },
                        radiusX: 1.25,
                        radiusY: 1.25,
                    };
                    if let Some(ab) = brush_accent.as_ref() {
                        rt.FillRoundedRectangle(&indicator, ab);
                    }
                }
            }

            self.finish_frame(&rt, layered_dc, "right");
        }
    }

    /// Renders the interactive left system monitoring segment supporting all 3 styles
    /// (`Inline`, `TwoLine`, `Bars`), OpenType tabular figures (`tnum`), alert color thresholds,
    /// and all AuraBar backgrounds (DWM Acrylic / Mica / SWCA / `LayeredSolid`).
    #[allow(clippy::too_many_arguments)]
    pub fn paint_left_segment(
        &mut self,
        ctx: &RenderContext,
        appearance: &AppearanceConfig,
        preset: SizePreset,
        items: &[MonitorItemLayout],
        snapshot: &MonitorVisualSnapshot,
        hovered_idx: Option<usize>,
        pressed_idx: Option<usize>,
    ) {
        let layered = appearance.backdrop == BackdropMode::Solid;
        let (rt, layered_dc) = match self.acquire_render_target(ctx, layered) {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, layered, "Failed to acquire D2D render target for left segment");
                return;
            }
        };

        let metrics = preset.metrics();
        self.ensure_text_formats(ctx, metrics.font_size_dip);

        let scale = dpi_to_scale(self.dpi as u32);
        let width_dip = self.width_px as f32 / scale;
        let height_dip = self.height_px as f32 / scale;
        let dark = appearance.dark_mode;

        let text_primary = if dark {
            rgba_f(0.95, 0.96, 0.99, 0.96)
        } else {
            rgba_f(0.09, 0.10, 0.14, 0.96)
        };
        let text_label = if dark {
            rgba_f(0.76, 0.80, 0.88, 0.66)
        } else {
            rgba_f(0.24, 0.27, 0.34, 0.72)
        };
        let text_sep = if dark {
            rgba_f(0.84, 0.86, 0.91, 0.42)
        } else {
            rgba_f(0.20, 0.22, 0.28, 0.42)
        };
        let accent = ColorRgba::parse_hex(&appearance.accent_color, Some(0.92))
            .unwrap_or(ColorRgba {
                r: 0x60,
                g: 0xCD,
                b: 0xFF,
                a: 0xEB,
            })
            .to_d2d_straight();
        let warn_color = if dark {
            rgba_f(0.99, 0.75, 0.26, 0.98)
        } else {
            rgba_f(0.76, 0.48, 0.04, 0.98)
        };
        let crit_color = if dark {
            rgba_f(0.96, 0.42, 0.42, 0.98)
        } else {
            rgba_f(0.78, 0.18, 0.18, 0.98)
        };
        let capsule_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.05)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.045)
        };
        let hover_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.11)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.08)
        };
        let press_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.17)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.13)
        };
        let track_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.14)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.12)
        };

        let (block_pad_x, label_gap_dip, font_scale) = inline_slot_layout_metrics(preset);
        let text_opts = D2D1_DRAW_TEXT_OPTIONS_CLIP;

        unsafe {
            rt.BeginDraw();
            paint_segment_background_and_border(&rt, appearance, width_dip, height_dip);

            let brush_fg = rt.CreateSolidColorBrush(&text_primary, None).ok();
            let brush_label = rt.CreateSolidColorBrush(&text_label, None).ok();
            let brush_sep = rt.CreateSolidColorBrush(&text_sep, None).ok();
            let brush_accent = rt.CreateSolidColorBrush(&accent, None).ok();
            let brush_warn = rt.CreateSolidColorBrush(&warn_color, None).ok();
            let brush_crit = rt.CreateSolidColorBrush(&crit_color, None).ok();
            let brush_capsule = rt.CreateSolidColorBrush(&capsule_bg, None).ok();
            let brush_hover = rt.CreateSolidColorBrush(&hover_bg, None).ok();
            let brush_press = rt.CreateSolidColorBrush(&press_bg, None).ok();
            let brush_track = rt.CreateSolidColorBrush(&track_bg, None).ok();

            let pick_tone_brush = |tone: SpanTone| -> Option<&ID2D1SolidColorBrush> {
                match tone {
                    SpanTone::Label => brush_label.as_ref(),
                    SpanTone::Separator => brush_sep.as_ref(),
                    SpanTone::Value(AlertLevel::Normal) => brush_fg.as_ref(),
                    SpanTone::Value(AlertLevel::Warning) => brush_warn.as_ref(),
                    SpanTone::Value(AlertLevel::Critical) => brush_crit.as_ref(),
                }
            };

            let pick_alert_brush = |alert: AlertLevel| -> Option<&ID2D1SolidColorBrush> {
                match alert {
                    AlertLevel::Normal => brush_accent.as_ref(),
                    AlertLevel::Warning => brush_warn.as_ref(),
                    AlertLevel::Critical => brush_crit.as_ref(),
                }
            };

            for (idx, item) in items.iter().enumerate() {
                let [l, t, r, b] = item.rect_dip;
                let item_w = (r - l).max(1.0);
                let item_h = (b - t).max(1.0);
                let is_hovered = hovered_idx == Some(idx);
                let is_pressed = pressed_idx == Some(idx);

                let bg_brush = if is_pressed {
                    brush_press.as_ref()
                } else if is_hovered {
                    brush_hover.as_ref()
                } else {
                    brush_capsule.as_ref()
                };
                if let Some(bg) = bg_brush {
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
                    rt.FillRoundedRectangle(&pill, bg);
                }

                let Some(block) = snapshot.blocks.iter().find(|bk| bk.group == item.group) else {
                    continue;
                };

                match snapshot.layout_style {
                    MonitorLayoutStyle::Inline | MonitorLayoutStyle::Bars => {
                        let is_bars = snapshot.layout_style == MonitorLayoutStyle::Bars;
                        let text_top = t;
                        let text_bottom = if is_bars { (b - 5.0).max(t + 10.0) } else { b };
                        let inner_left = l + block_pad_x;
                        let inner_w = (item_w - block_pad_x * 2.0).max(1.0);

                        let mut raw_slots_w = 0.0_f32;
                        let mut total_gaps = 0.0_f32;
                        for (sidx, slot) in block.inline_slots.iter().enumerate() {
                            if sidx > 0 {
                                let prev = &block.inline_slots[sidx - 1];
                                if prev.tone == SpanTone::Label {
                                    total_gaps += label_gap_dip;
                                } else if item.group == MonitorMetricGroup::Net {
                                    total_gaps += 6.0;
                                }
                            }
                            raw_slots_w += (slot.width_dip * font_scale).max(4.0);
                        }
                        let avail_for_slots = (inner_w - total_gaps).max(1.0);
                        let fit_ratio = if raw_slots_w > 0.0 {
                            (avail_for_slots / raw_slots_w).min(1.0)
                        } else {
                            1.0
                        };

                        let mut cursor_x = inner_left;
                        for (sidx, slot) in block.inline_slots.iter().enumerate() {
                            if sidx > 0 {
                                let prev = &block.inline_slots[sidx - 1];
                                if prev.tone == SpanTone::Label {
                                    cursor_x += label_gap_dip;
                                } else if item.group == MonitorMetricGroup::Net {
                                    cursor_x += 6.0;
                                }
                            }
                            let sw = ((slot.width_dip * font_scale).max(4.0)) * fit_ratio;
                            let slot_rect = D2D_RECT_F {
                                left: cursor_x,
                                top: text_top,
                                right: (cursor_x + sw).min(r - block_pad_x).max(cursor_x + 1.0),
                                bottom: text_bottom,
                            };
                            let fmt_opt = match slot.tone {
                                SpanTone::Label => self.monitor_label_fmt.as_ref(),
                                SpanTone::Separator => self.monitor_two_line_muted_fmt.as_ref(),
                                SpanTone::Value(_) if slot.trailing_align => {
                                    self.monitor_value_trailing_fmt.as_ref()
                                }
                                SpanTone::Value(_) => self.monitor_value_leading_fmt.as_ref(),
                            };
                            if let (Some(fmt), Some(brush)) = (fmt_opt, pick_tone_brush(slot.tone))
                            {
                                let use_tabular = matches!(slot.tone, SpanTone::Value(_));
                                draw_text_tabular(
                                    ctx,
                                    &rt,
                                    &slot.text,
                                    fmt,
                                    slot_rect,
                                    brush,
                                    text_opts,
                                    if use_tabular {
                                        self.tabular_typography.as_ref()
                                    } else {
                                        None
                                    },
                                );
                            }
                            cursor_x += sw;
                        }

                        if is_bars {
                            if let (Some(ratio), Some(track_b), Some(fill_b)) = (
                                block.bar_ratio,
                                brush_track.as_ref(),
                                pick_alert_brush(block.bar_alert),
                            ) {
                                let bar_h = 2.0;
                                let bar_left = l + block_pad_x;
                                let bar_right = (r - block_pad_x).max(bar_left + 4.0);
                                let bar_top = (b - 4.0).max(t + 2.0);
                                let track_rect = D2D1_ROUNDED_RECT {
                                    rect: D2D_RECT_F {
                                        left: bar_left,
                                        top: bar_top,
                                        right: bar_right,
                                        bottom: bar_top + bar_h,
                                    },
                                    radiusX: 1.0,
                                    radiusY: 1.0,
                                };
                                rt.FillRoundedRectangle(&track_rect, track_b);

                                let fill_w = ((bar_right - bar_left) * ratio.clamp(0.0, 1.0))
                                    .max(if ratio > 0.0 { 2.0 } else { 0.0 });
                                if fill_w > 0.0 {
                                    let fill_rect = D2D1_ROUNDED_RECT {
                                        rect: D2D_RECT_F {
                                            left: bar_left,
                                            top: bar_top,
                                            right: (bar_left + fill_w).min(bar_right),
                                            bottom: bar_top + bar_h,
                                        },
                                        radiusX: 1.0,
                                        radiusY: 1.0,
                                    };
                                    rt.FillRoundedRectangle(&fill_rect, fill_b);
                                }
                            }
                        }
                    }
                    MonitorLayoutStyle::TwoLine => {
                        let mid_y = t + item_h * 0.50;
                        if let (Some(fmt_t), Some(brush_t)) = (
                            self.monitor_two_line_top_fmt.as_ref(),
                            pick_tone_brush(block.two_line_top_tone),
                        ) {
                            let top_rect = D2D_RECT_F {
                                left: l + 2.0,
                                top: t + 1.0,
                                right: (r - 2.0).max(l + 3.0),
                                bottom: mid_y + 2.0,
                            };
                            draw_text_tabular(
                                ctx,
                                &rt,
                                &block.two_line_top,
                                fmt_t,
                                top_rect,
                                brush_t,
                                text_opts,
                                self.tabular_typography.as_ref(),
                            );
                        }
                        if let (Some(fmt_b), Some(brush_b)) = (
                            self.monitor_two_line_muted_fmt.as_ref(),
                            pick_tone_brush(block.two_line_bottom_tone),
                        ) {
                            let bot_rect = D2D_RECT_F {
                                left: l + 2.0,
                                top: mid_y - 2.0,
                                right: (r - 2.0).max(l + 3.0),
                                bottom: (b - 1.0).max(mid_y),
                            };
                            draw_text_tabular(
                                ctx,
                                &rt,
                                &block.two_line_bottom,
                                fmt_b,
                                bot_rect,
                                brush_b,
                                text_opts,
                                self.tabular_typography.as_ref(),
                            );
                        }
                    }
                }
            }

            self.finish_frame(&rt, layered_dc, "left");
        }
    }
}

fn create_monitor_text_format(
    ctx: &RenderContext,
    font_size_dip: f32,
    semi_bold: bool,
    alignment: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
) -> Option<IDWriteTextFormat> {
    let weight = if semi_bold {
        DWRITE_FONT_WEIGHT_SEMI_BOLD
    } else {
        DWRITE_FONT_WEIGHT_NORMAL
    };
    let fmt = unsafe {
        ctx.dwrite_factory
            .CreateTextFormat(
                windows::core::w!("Segoe UI Variable"),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_size_dip.max(8.5),
                windows::core::w!(""),
            )
            .ok()?
    };
    unsafe {
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = fmt.SetTextAlignment(alignment);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    }
    Some(fmt)
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_text_tabular(
    ctx: &RenderContext,
    rt: &ID2D1RenderTarget,
    text: &str,
    fmt: &IDWriteTextFormat,
    rect: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
    options: windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS,
    typography: Option<&IDWriteTypography>,
) {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return;
    }
    if let Some(typo) = typography {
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
            rt.DrawTextLayout(pt2!(rect.left, rect.top), &layout, brush, options);
            return;
        }
    }
    rt.DrawText(&utf16, fmt, &rect, brush, options, DWRITE_MEASURING_MODE_NATURAL);
}

const fn rgba_f(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

unsafe fn draw_start_glyph(
    rt: &ID2D1RenderTarget,
    rect: D2D_RECT_F,
    brush: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
) {
    let size = (rect.right - rect.left).min(rect.bottom - rect.top) * 0.78;
    let gap = (size * 0.14).max(1.5);
    let tile = (size - gap) * 0.5;
    let start_x = rect.left + ((rect.right - rect.left) - size) * 0.5;
    let start_y = rect.top + ((rect.bottom - rect.top) - size) * 0.5;

    for row in 0..2 {
        for col in 0..2 {
            let x = start_x + col as f32 * (tile + gap);
            let y = start_y + row as f32 * (tile + gap);
            let cell = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: x,
                    top: y,
                    right: x + tile,
                    bottom: y + tile,
                },
                radiusX: 1.5,
                radiusY: 1.5,
            };
            rt.FillRoundedRectangle(&cell, brush);
        }
    }
}

unsafe fn draw_search_glyph(
    rt: &ID2D1RenderTarget,
    rect: D2D_RECT_F,
    brush: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
) {
    let size = (rect.right - rect.left).min(rect.bottom - rect.top);
    let r = (size * 0.25).max(3.5);
    let cx = (rect.left + rect.right) * 0.5 - size * 0.08;
    let cy = (rect.top + rect.bottom) * 0.5 - size * 0.08;

    let mut ellipse = D2D1_ELLIPSE::default();
    ellipse.point.X = cx;
    ellipse.point.Y = cy;
    ellipse.radiusX = r;
    ellipse.radiusY = r;
    rt.DrawEllipse(&ellipse, brush, 1.6, None);

    let diag = 0.707_106_8_f32;
    let mut p0 = D2D1_ELLIPSE::default().point;
    p0.X = cx + r * diag;
    p0.Y = cy + r * diag;
    let mut p1 = D2D1_ELLIPSE::default().point;
    p1.X = p0.X + size * 0.20;
    p1.Y = p0.Y + size * 0.20;
    rt.DrawLine(p0, p1, brush, 1.7, None);
}

unsafe fn draw_task_view_glyph(
    rt: &ID2D1RenderTarget,
    rect: D2D_RECT_F,
    fg_brush: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
    accent_brush: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
) {
    let w = (rect.right - rect.left) * 0.78;
    let h = (rect.bottom - rect.top) * 0.66;
    let left = rect.left + ((rect.right - rect.left) - w) * 0.5;
    let top = rect.top + ((rect.bottom - rect.top) - h) * 0.5;

    let back = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left,
            top,
            right: left + w * 0.70,
            bottom: top + h * 0.76,
        },
        radiusX: 1.5,
        radiusY: 1.5,
    };
    rt.DrawRoundedRectangle(&back, fg_brush, 1.3, None);

    let front = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: left + w * 0.28,
            top: top + h * 0.24,
            right: left + w,
            bottom: top + h,
        },
        radiusX: 1.5,
        radiusY: 1.5,
    };
    rt.FillRoundedRectangle(&front, accent_brush);
    rt.DrawRoundedRectangle(&front, fg_brush, 1.2, None);
}

unsafe fn draw_arc(
    factory: &ID2D1Factory,
    rt: &ID2D1RenderTarget,
    cx: f32,
    cy: f32,
    radius: f32,
    start_deg: f32,
    end_deg: f32,
    brush: &ID2D1SolidColorBrush,
    width: f32,
    stroke: Option<&ID2D1StrokeStyle>,
) {
    let Ok(geo) = factory.CreatePathGeometry() else {
        return;
    };
    let Ok(sink) = geo.Open() else {
        return;
    };
    let s_rad = start_deg.to_radians();
    let e_rad = end_deg.to_radians();
    let start_pt = pt2!(cx + radius * s_rad.cos(), cy + radius * s_rad.sin());
    let end_pt = pt2!(cx + radius * e_rad.cos(), cy + radius * e_rad.sin());
    sink.BeginFigure(start_pt, D2D1_FIGURE_BEGIN_HOLLOW);
    let arc = D2D1_ARC_SEGMENT {
        point: end_pt,
        size: D2D_SIZE_F {
            width: radius,
            height: radius,
        },
        rotationAngle: 0.0,
        sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
        arcSize: D2D1_ARC_SIZE_SMALL,
    };
    sink.AddArc(&arc);
    sink.EndFigure(D2D1_FIGURE_END_OPEN);
    let _ = sink.Close();
    rt.DrawGeometry(&geo, brush, width, stroke);
}

unsafe fn draw_chevron_glyph(
    rt: &ID2D1RenderTarget,
    rect: D2D_RECT_F,
    flipped_down: bool,
    fg: &ID2D1SolidColorBrush,
    stroke: Option<&ID2D1StrokeStyle>,
) {
    let cx = (rect.left + rect.right) * 0.5;
    let cy = (rect.top + rect.bottom) * 0.5;
    let half_w = (rect.right - rect.left) * 0.28;
    let half_h = (rect.bottom - rect.top) * 0.16;
    let (y_tip, y_wings) = if flipped_down {
        (cy + half_h, cy - half_h)
    } else {
        (cy - half_h, cy + half_h)
    };
    rt.DrawLine(pt2!(cx - half_w, y_wings), pt2!(cx, y_tip), fg, 1.5, stroke);
    rt.DrawLine(pt2!(cx, y_tip), pt2!(cx + half_w, y_wings), fg, 1.5, stroke);
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_volume_glyph(
    factory: &ID2D1Factory,
    rt: &ID2D1RenderTarget,
    rect: D2D_RECT_F,
    state: VolumeIconState,
    fg: &ID2D1SolidColorBrush,
    muted_brush: &ID2D1SolidColorBrush,
    danger_brush: &ID2D1SolidColorBrush,
    stroke: Option<&ID2D1StrokeStyle>,
) {
    let s = (rect.right - rect.left).min(rect.bottom - rect.top);
    let l = rect.left;
    let cy = (rect.top + rect.bottom) * 0.5;

    let body_brush = if matches!(state, VolumeIconState::NoAudioDevice) {
        muted_brush
    } else {
        fg
    };

    if let Ok(geo) = factory.CreatePathGeometry() {
        if let Ok(sink) = geo.Open() {
            sink.BeginFigure(pt2!(l + s * 0.06, cy - s * 0.17), D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(pt2!(l + s * 0.23, cy - s * 0.17));
            sink.AddLine(pt2!(l + s * 0.44, cy - s * 0.36));
            sink.AddLine(pt2!(l + s * 0.44, cy + s * 0.36));
            sink.AddLine(pt2!(l + s * 0.23, cy + s * 0.17));
            sink.AddLine(pt2!(l + s * 0.06, cy + s * 0.17));
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            let _ = sink.Close();
            rt.FillGeometry(&geo, body_brush, None);
        }
    }

    let origin_x = l + s * 0.42;
    match state {
        VolumeIconState::NoAudioDevice => {
            rt.DrawLine(
                pt2!(l + s * 0.62, cy - s * 0.20),
                pt2!(l + s * 0.90, cy + s * 0.20),
                danger_brush,
                1.4,
                stroke,
            );
            rt.DrawLine(
                pt2!(l + s * 0.90, cy - s * 0.20),
                pt2!(l + s * 0.62, cy + s * 0.20),
                danger_brush,
                1.4,
                stroke,
            );
        }
        VolumeIconState::Muted => {
            rt.DrawLine(
                pt2!(l + s * 0.60, cy - s * 0.18),
                pt2!(l + s * 0.88, cy + s * 0.18),
                muted_brush,
                1.45,
                stroke,
            );
            rt.DrawLine(
                pt2!(l + s * 0.88, cy - s * 0.18),
                pt2!(l + s * 0.60, cy + s * 0.18),
                muted_brush,
                1.45,
                stroke,
            );
        }
        VolumeIconState::Low => {
            draw_arc(factory, rt, origin_x, cy, s * 0.20, -45.0, 45.0, fg, 1.35, stroke);
        }
        VolumeIconState::Medium => {
            draw_arc(factory, rt, origin_x, cy, s * 0.20, -45.0, 45.0, fg, 1.35, stroke);
            draw_arc(factory, rt, origin_x, cy, s * 0.36, -45.0, 45.0, fg, 1.35, stroke);
        }
        VolumeIconState::High => {
            draw_arc(factory, rt, origin_x, cy, s * 0.19, -45.0, 45.0, fg, 1.3, stroke);
            draw_arc(factory, rt, origin_x, cy, s * 0.34, -45.0, 45.0, fg, 1.3, stroke);
            draw_arc(factory, rt, origin_x, cy, s * 0.49, -45.0, 45.0, fg, 1.3, stroke);
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_network_glyph(
    factory: &ID2D1Factory,
    rt: &ID2D1RenderTarget,
    rect: D2D_RECT_F,
    kind: NetworkKind,
    fg: &ID2D1SolidColorBrush,
    dim: &ID2D1SolidColorBrush,
    warn_brush: &ID2D1SolidColorBrush,
    muted: &ID2D1SolidColorBrush,
    stroke: Option<&ID2D1StrokeStyle>,
) {
    let s = (rect.right - rect.left).min(rect.bottom - rect.top);
    let cx = (rect.left + rect.right) * 0.5;
    let cy = (rect.top + rect.bottom) * 0.5;

    match kind {
        NetworkKind::Ethernet { has_internet } => {
            let monitor = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - s * 0.38,
                    top: cy - s * 0.32,
                    right: cx + s * 0.38,
                    bottom: cy + s * 0.18,
                },
                radiusX: 1.5,
                radiusY: 1.5,
            };
            rt.DrawRoundedRectangle(&monitor, fg, 1.3, stroke);
            rt.DrawLine(
                pt2!(cx, cy + s * 0.18),
                pt2!(cx, cy + s * 0.36),
                fg,
                1.3,
                stroke,
            );
            rt.DrawLine(
                pt2!(cx - s * 0.24, cy + s * 0.36),
                pt2!(cx + s * 0.24, cy + s * 0.36),
                fg,
                1.4,
                stroke,
            );
            if !has_internet {
                let mut dot = D2D1_ELLIPSE::default();
                dot.point = pt2!(rect.right - s * 0.14, rect.bottom - s * 0.16);
                dot.radiusX = s * 0.16;
                dot.radiusY = s * 0.16;
                rt.FillEllipse(&dot, warn_brush);
            }
        }
        NetworkKind::WiFi {
            has_internet,
            signal_quality,
        } => {
            let base_y = cy + s * 0.30;
            let q = signal_quality.unwrap_or(100);
            let mut dot = D2D1_ELLIPSE::default();
            dot.point = pt2!(cx, base_y);
            dot.radiusX = s * 0.085;
            dot.radiusY = s * 0.085;
            rt.FillEllipse(&dot, fg);

            let b1 = if q >= 15 { fg } else { dim };
            let b2 = if q >= 45 { fg } else { dim };
            let b3 = if q >= 75 { fg } else { dim };
            draw_arc(factory, rt, cx, base_y, s * 0.26, -135.0, -45.0, b1, 1.35, stroke);
            draw_arc(factory, rt, cx, base_y, s * 0.45, -135.0, -45.0, b2, 1.35, stroke);
            draw_arc(factory, rt, cx, base_y, s * 0.64, -135.0, -45.0, b3, 1.35, stroke);

            if !has_internet {
                let mut badge = D2D1_ELLIPSE::default();
                badge.point = pt2!(rect.right - s * 0.14, rect.bottom - s * 0.16);
                badge.radiusX = s * 0.16;
                badge.radiusY = s * 0.16;
                rt.FillEllipse(&badge, warn_brush);
            }
        }
        NetworkKind::Offline => {
            let r = s * 0.36;
            let mut globe = D2D1_ELLIPSE::default();
            globe.point = pt2!(cx, cy);
            globe.radiusX = r;
            globe.radiusY = r;
            rt.DrawEllipse(&globe, muted, 1.25, stroke);

            let mut merid = D2D1_ELLIPSE::default();
            merid.point = pt2!(cx, cy);
            merid.radiusX = r * 0.46;
            merid.radiusY = r;
            rt.DrawEllipse(&merid, muted, 1.0, stroke);

            rt.DrawLine(pt2!(cx - r, cy), pt2!(cx + r, cy), muted, 1.0, stroke);
            rt.DrawLine(
                pt2!(rect.left + s * 0.14, rect.bottom - s * 0.14),
                pt2!(rect.right - s * 0.14, rect.top + s * 0.14),
                fg,
                1.45,
                stroke,
            );
        }
    }
}

unsafe fn draw_bell_glyph(
    factory: &ID2D1Factory,
    rt: &ID2D1RenderTarget,
    rect: D2D_RECT_F,
    fg: &ID2D1SolidColorBrush,
    stroke: Option<&ID2D1StrokeStyle>,
) {
    let cx = (rect.left + rect.right) * 0.5;
    let cy = (rect.top + rect.bottom) * 0.5;
    let s = (rect.right - rect.left).min(rect.bottom - rect.top);

    if let Ok(geo) = factory.CreatePathGeometry() {
        if let Ok(sink) = geo.Open() {
            let rim_y = cy + s * 0.22;
            sink.BeginFigure(pt2!(cx - s * 0.34, rim_y), D2D1_FIGURE_BEGIN_HOLLOW);
            sink.AddLine(pt2!(cx - s * 0.24, cy + s * 0.08));
            sink.AddLine(pt2!(cx - s * 0.24, cy - s * 0.10));
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: pt2!(cx + s * 0.24, cy - s * 0.10),
                size: D2D_SIZE_F {
                    width: s * 0.24,
                    height: s * 0.24,
                },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                arcSize: D2D1_ARC_SIZE_SMALL,
            });
            sink.AddLine(pt2!(cx + s * 0.24, cy + s * 0.08));
            sink.AddLine(pt2!(cx + s * 0.34, rim_y));
            sink.AddLine(pt2!(cx - s * 0.34, rim_y));
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            let _ = sink.Close();
            rt.DrawGeometry(&geo, fg, 1.3, stroke);
        }
    }
    // Small clapper below the rim.
    draw_arc(
        factory,
        rt,
        cx,
        cy + s * 0.24,
        s * 0.10,
        15.0,
        165.0,
        fg,
        1.3,
        stroke,
    );
}

fn compute_segment_border_color(appearance: &AppearanceConfig) -> D2D1_COLOR_F {
    let trimmed = appearance.border_color.trim();
    if !trimmed.eq_ignore_ascii_case("#3A3A44") {
        let hex = trimmed.strip_prefix('#').unwrap_or("");
        let alpha_override = if hex.len() == 6 { Some(0.65) } else { None };
        if let Some(parsed) = ColorRgba::parse_hex(trimmed, alpha_override) {
            return parsed.to_d2d_straight();
        }
    }
    if appearance.dark_mode {
        rgba_f(1.0, 1.0, 1.0, 0.12)
    } else {
        rgba_f(0.0, 0.0, 0.0, 0.10)
    }
}

/// Clears/fills the segment surface in sync with `CornerClipMode` and draws the 1.0 DIP
/// anti-aliased Direct2D border (inset `0.5 DIP`) using the exact effective corner radius:
/// - `LayeredSolid` (`Solid`): transparent clear + anti-aliased premultiplied rounded fill (`0..=height/2`).
/// - `DwmAcrylic` / `Mica`: transparent clear + translucent tint rounded fill using quantized `0 / 4 / 8 DIP`.
/// - `SwcaAcrylic`: transparent clear so SWCA provides blur + tint, with quantized `0 / 4 / 8 DIP` border.
unsafe fn paint_segment_background_and_border(
    rt: &ID2D1RenderTarget,
    appearance: &AppearanceConfig,
    width_dip: f32,
    height_dip: f32,
) {
    let (clip_mode, eff_radius) = resolve_segment_corner_mode_and_radius(
        appearance.corner_radius_dip,
        height_dip,
        appearance.backdrop,
    );
    let base = resolve_segment_tint(appearance);

    let transparent = rgba_f(0.0, 0.0, 0.0, 0.0);
    rt.Clear(Some(&transparent));

    match clip_mode {
        CornerClipMode::LayeredSolid => {
            // Solid mode draws directly into the premultiplied alpha DIB with anti-aliased
            // corners up to full capsule; transparent corner pixels pass clicks through.
            let solid_straight = ColorRgba {
                r: base.r,
                g: base.g,
                b: base.b,
                a: 255,
            }
            .to_d2d_straight();
            if let Ok(bg_brush) = rt.CreateSolidColorBrush(&solid_straight, None) {
                let bg_rect = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: 0.0,
                        top: 0.0,
                        right: width_dip.max(1.0),
                        bottom: height_dip.max(1.0),
                    },
                    radiusX: eff_radius,
                    radiusY: eff_radius,
                };
                rt.FillRoundedRectangle(&bg_rect, &bg_brush);
            }
        }
        CornerClipMode::NativeSquare | CornerClipMode::NativeSmall | CornerClipMode::NativeRound => {
            if !segment_uses_swca_acrylic(appearance.backdrop) {
                // DwmAcrylic / Mica: leave headroom for native blur while matching the quantized
                // 0 / 4 / 8 DIP native DWM corner radius.
                let translucent_a =
                    (appearance.tint_opacity.clamp(0.0, 1.0) * 0.65 * 255.0).round() as u8;
                if translucent_a > 0 {
                    let tint_straight = ColorRgba {
                        r: base.r,
                        g: base.g,
                        b: base.b,
                        a: translucent_a,
                    }
                    .to_d2d_straight();
                    if let Ok(bg_brush) = rt.CreateSolidColorBrush(&tint_straight, None) {
                        let bg_rect = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: width_dip.max(1.0),
                                bottom: height_dip.max(1.0),
                            },
                            radiusX: eff_radius,
                            radiusY: eff_radius,
                        };
                        rt.FillRoundedRectangle(&bg_rect, &bg_brush);
                    }
                }
            }
        }
    }

    if appearance.show_border {
        let border_color = compute_segment_border_color(appearance);
        if let Ok(border_brush) = rt.CreateSolidColorBrush(&border_color, None) {
            let inset = 0.5;
            let max_stroke_radius = ((height_dip.min(width_dip) - inset * 2.0) * 0.5).max(0.0);
            let stroke_radius = (eff_radius - inset).clamp(0.0, max_stroke_radius);
            let frame = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: inset,
                    top: inset,
                    right: (width_dip - inset).max(inset),
                    bottom: (height_dip - inset).max(inset),
                },
                radiusX: stroke_radius,
                radiusY: stroke_radius,
            };
            rt.DrawRoundedRectangle(&frame, &border_brush, 1.0, None);
        }
    }
}
