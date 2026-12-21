pub mod surface;

use windows::core::{w, Result};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, D2D1_FACTORY_TYPE_SINGLE_THREADED,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
};

/// Shared Direct2D and DirectWrite factories reused across every segment HWND.
pub struct RenderContext {
    pub d2d_factory: ID2D1Factory,
    pub dwrite_factory: IDWriteFactory,
}

impl RenderContext {
    pub fn new() -> Result<Self> {
        // SAFETY: Single-threaded D2D factory and shared DirectWrite factory created on the UI thread.
        let d2d_factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
        let dwrite_factory: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };

        Ok(Self {
            d2d_factory,
            dwrite_factory,
        })
    }

    pub fn create_text_format(&self, font_size_dip: f32) -> Result<IDWriteTextFormat> {
        let format = unsafe {
            self.dwrite_factory.CreateTextFormat(
                w!("Segoe UI Variable"),
                None,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_size_dip.max(9.0),
                w!(""),
            )?
        };
        unsafe {
            let _ = format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        }
        Ok(format)
    }
}
