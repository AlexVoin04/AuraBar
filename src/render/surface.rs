use tracing::warn;
use windows::core::Result;
use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, HWND};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1HwndRenderTarget, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

use crate::config::{AppearanceConfig, BackdropMode, ColorRgba, SizePreset};
use crate::render::RenderContext;
use crate::taskbar::layout::SegmentKind;
use crate::win32::dpi::dpi_to_scale;

/// Hardware-accelerated Direct2D surface bound to a single taskbar segment HWND.
pub struct SegmentSurface {
    hwnd: HWND,
    target: Option<ID2D1HwndRenderTarget>,
    width_px: u32,
    height_px: u32,
    dpi: f32,
}

impl SegmentSurface {
    pub fn new(hwnd: HWND, width_px: u32, height_px: u32, dpi: u32) -> Self {
        Self {
            hwnd,
            target: None,
            width_px: width_px.max(1),
            height_px: height_px.max(1),
            dpi: dpi.max(96) as f32,
        }
    }

    fn ensure_target(&mut self, ctx: &RenderContext) -> Result<&ID2D1HwndRenderTarget> {
        if self.target.is_none() {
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
            self.target = Some(rt);
        }
        Ok(self.target.as_ref().expect("target initialized"))
    }

    pub fn resize(&mut self, width_px: u32, height_px: u32, dpi: u32) {
        self.width_px = width_px.max(1);
        self.height_px = height_px.max(1);
        self.dpi = dpi.max(96) as f32;

        if let Some(rt) = &self.target {
            unsafe {
                rt.SetDpi(self.dpi, self.dpi);
            }
            let size = D2D_SIZE_U {
                width: self.width_px,
                height: self.height_px,
            };
            if let Err(err) = unsafe { rt.Resize(&size) } {
                warn!(error = %err, "D2D render target Resize failed; will recreate");
                self.target = None;
            }
        }
    }

    pub fn paint_stage1_placeholder(
        &mut self,
        ctx: &RenderContext,
        kind: SegmentKind,
        appearance: &AppearanceConfig,
        preset: SizePreset,
        label: &str,
    ) {
        let rt = match self.ensure_target(ctx) {
            Ok(rt) => rt.clone(),
            Err(err) => {
                warn!(error = %err, "Failed to create D2D HWND render target");
                return;
            }
        };

        let clear_color = compute_clear_color(appearance);
        let scale = dpi_to_scale(self.dpi as u32);
        let width_dip = self.width_px as f32 / scale;
        let height_dip = self.height_px as f32 / scale;
        let metrics = preset.metrics();

        let text_color = if appearance.dark_mode {
            D2D1_COLOR_F {
                r: 0.94,
                g: 0.95,
                b: 0.98,
                a: 0.95,
            }
        } else {
            D2D1_COLOR_F {
                r: 0.10,
                g: 0.11,
                b: 0.14,
                a: 0.95,
            }
        };

        let accent = ColorRgba::parse_hex(&appearance.accent_color, Some(0.95))
            .unwrap_or(ColorRgba {
                r: 0x60,
                g: 0xCD,
                b: 0xFF,
                a: 0xF2,
            })
            .to_d2d_straight();

        let hairline = if appearance.dark_mode {
            D2D1_COLOR_F {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 0.10,
            }
        } else {
            D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.08,
            }
        };

        let text_format = ctx.create_text_format(metrics.font_size_dip).ok();
        let label_utf16: Vec<u16> = label.encode_utf16().collect();

        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&clear_color));

            // Subtle inner hairline frame to accent the floating glass pill.
            if let Ok(hairline_brush) = rt.CreateSolidColorBrush(&hairline, None) {
                let inset = 0.5;
                let frame = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: inset,
                        top: inset,
                        right: (width_dip - inset).max(inset),
                        bottom: (height_dip - inset).max(inset),
                    },
                    radiusX: appearance.corner_radius_dip,
                    radiusY: appearance.corner_radius_dip,
                };
                rt.DrawRoundedRectangle(&frame, &hairline_brush, 1.0, None);
            }

            // Stage 1 visual emblem: 2x2 Start mark + accent bottom pill on Center segment.
            let text_left_pad = if kind == SegmentKind::Center {
                if let Ok(accent_brush) = rt.CreateSolidColorBrush(&accent, None) {
                    let tile = (metrics.icon_size_dip * 0.36).clamp(6.0, 10.0);
                    let gap = 2.0;
                    let total = tile * 2.0 + gap;
                    let start_x = metrics.padding_x_dip + 4.0;
                    let start_y = (height_dip - total) * 0.5;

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
                            rt.FillRoundedRectangle(&cell, &accent_brush);
                        }
                    }

                    // Active-indicator pill at bottom center.
                    let pill_w = 24.0;
                    let pill_h = 3.0;
                    let pill_x = (width_dip - pill_w) * 0.5;
                    let pill_y = height_dip - pill_h - 3.0;
                    let pill = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: pill_x,
                            top: pill_y,
                            right: pill_x + pill_w,
                            bottom: pill_y + pill_h,
                        },
                        radiusX: 1.5,
                        radiusY: 1.5,
                    };
                    rt.FillRoundedRectangle(&pill, &accent_brush);

                    start_x + total + 6.0
                } else {
                    metrics.padding_x_dip
                }
            } else {
                metrics.padding_x_dip
            };

            if let (Some(fmt), Ok(brush)) = (text_format, rt.CreateSolidColorBrush(&text_color, None)) {
                let text_rect = D2D_RECT_F {
                    left: text_left_pad,
                    top: 0.0,
                    right: (width_dip - metrics.padding_x_dip).max(text_left_pad),
                    bottom: height_dip,
                };
                rt.DrawText(
                    &label_utf16,
                    &fmt,
                    &text_rect,
                    &brush,
                    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }

            if let Err(err) = rt.EndDraw(None, None) {
                if err.code() == D2DERR_RECREATE_TARGET {
                    warn!("D2DERR_RECREATE_TARGET encountered; dropping render target");
                    self.target = None;
                } else {
                    warn!(error = %err, "D2D EndDraw failed");
                }
            }
        }
    }
}

fn compute_clear_color(appearance: &AppearanceConfig) -> D2D1_COLOR_F {
    let base = ColorRgba::parse_hex(&appearance.tint_color, Some(appearance.tint_opacity))
        .unwrap_or(ColorRgba {
            r: 0x1C,
            g: 0x1C,
            b: 0x22,
            a: (appearance.tint_opacity.clamp(0.0, 1.0) * 255.0).round() as u8,
        });

    match appearance.backdrop {
        BackdropMode::SwcaAcrylic => D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        BackdropMode::DwmAcrylic | BackdropMode::Mica => {
            // Leave headroom so DWM Acrylic / Mica blur shows cleanly behind the tint.
            let translucent_a = (appearance.tint_opacity.clamp(0.0, 1.0) * 0.65 * 255.0).round() as u8;
            ColorRgba {
                r: base.r,
                g: base.g,
                b: base.b,
                a: translucent_a,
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
