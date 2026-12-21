use tracing::{debug, warn};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

pub const DEFAULT_DPI: u32 = 96;

/// Enables Per-Monitor DPI Awareness v2 before any HWND is created.
pub fn init_dpi_awareness() {
    // SAFETY: Standard Win32 initialization call; safe to call once at process start.
    match unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) } {
        Ok(()) => debug!("Enabled Per-Monitor DPI Awareness v2"),
        Err(err) => {
            // ERROR_ACCESS_DENIED happens if already set via manifest or earlier call.
            warn!(error = %err, "SetProcessDpiAwarenessContext(PMv2) did not apply");
        }
    }
}

pub fn dpi_to_scale(dpi: u32) -> f32 {
    let effective = if dpi == 0 { DEFAULT_DPI } else { dpi };
    effective as f32 / DEFAULT_DPI as f32
}

pub fn dip_to_px(dip: f32, scale: f32) -> i32 {
    (dip * scale).round() as i32
}

pub fn px_to_dip(px: i32, scale: f32) -> f32 {
    let safe_scale = if scale <= 0.0 { 1.0 } else { scale };
    px as f32 / safe_scale
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpi_scaling_math() {
        assert_eq!(dpi_to_scale(0), 1.0);
        assert_eq!(dpi_to_scale(96), 1.0);
        assert!((dpi_to_scale(120) - 1.25).abs() < 1e-6);
        assert!((dpi_to_scale(144) - 1.5).abs() < 1e-6);
        assert!((dpi_to_scale(192) - 2.0).abs() < 1e-6);

        assert_eq!(dip_to_px(46.0, 1.0), 46);
        assert_eq!(dip_to_px(46.0, 1.5), 69);
        assert_eq!(dip_to_px(10.0, 1.25), 13);

        assert!((px_to_dip(69, 1.5) - 46.0).abs() < 1e-4);
        assert_eq!(px_to_dip(46, 0.0), 46.0);
    }
}
