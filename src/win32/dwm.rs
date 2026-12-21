use std::ffi::c_void;
use std::mem::{size_of, transmute};
use std::sync::OnceLock;

use tracing::{debug, warn};
use windows::core::{s, w, BOOL};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_MAINWINDOW, DWMSBT_NONE,
    DWMSBT_TRANSIENTWINDOW, DWMWA_BORDER_COLOR, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::Controls::MARGINS;

use crate::config::{AppearanceConfig, BackdropMode, ColorRgba};

const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
const WCA_ACCENT_POLICY: i32 = 19;
const ACCENT_DISABLED: i32 = 0;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: i32 = 4;
const ACCENT_FLAG_DRAW_ALL_BORDERS: i32 = 2;

#[repr(C)]
struct AccentPolicy {
    accent_state: i32,
    accent_flags: i32,
    gradient_color: u32,
    animation_id: i32,
}

#[repr(C)]
struct WindowCompositionAttribData {
    attrib: i32,
    pv_data: *mut c_void,
    cb_data: usize,
}

type SetWindowCompositionAttributeFn =
    unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> BOOL;

fn get_swca_fn() -> Option<SetWindowCompositionAttributeFn> {
    static SWCA: OnceLock<Option<usize>> = OnceLock::new();
    let addr = *SWCA.get_or_init(|| unsafe {
        let hmod = GetModuleHandleW(w!("user32.dll")).ok()?;
        let proc = GetProcAddress(hmod, s!("SetWindowCompositionAttribute"))?;
        Some(proc as usize)
    });
    // SAFETY: Address comes directly from GetProcAddress("SetWindowCompositionAttribute") in user32.dll.
    addr.map(|p| unsafe { transmute::<usize, SetWindowCompositionAttributeFn>(p) })
}

fn set_swca_accent(hwnd: HWND, accent_state: i32, accent_flags: i32, gradient_color: u32) -> bool {
    let Some(swca) = get_swca_fn() else {
        return false;
    };

    let mut policy = AccentPolicy {
        accent_state,
        accent_flags,
        gradient_color,
        animation_id: 0,
    };
    let mut data = WindowCompositionAttribData {
        attrib: WCA_ACCENT_POLICY,
        pv_data: (&mut policy as *mut AccentPolicy).cast::<c_void>(),
        cb_data: size_of::<AccentPolicy>(),
    };

    unsafe { swca(hwnd, &mut data).as_bool() }
}

/// Applies Win11 rounded corners, dark mode, optional border color, and configured backdrop.
pub fn apply_segment_backdrop(hwnd: HWND, appearance: &AppearanceConfig) {
    let dark = BOOL::from(appearance.dark_mode);
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const BOOL).cast::<c_void>(),
            size_of::<BOOL>() as u32,
        )
    };

    let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
    if let Err(err) = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast::<c_void>(),
            size_of_val(&corner) as u32,
        )
    } {
        warn!(error = %err, "Failed to apply DWMWCP_ROUND corner preference");
    }

    let border_color = if appearance.show_border {
        ColorRgba::parse_hex(&appearance.border_color, None)
            .map(|c| c.to_colorref())
            .unwrap_or(0x0044_3A3A)
    } else {
        DWMWA_COLOR_NONE
    };
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&border_color as *const u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };

    let tint = ColorRgba::parse_hex(&appearance.tint_color, Some(appearance.tint_opacity))
        .unwrap_or(ColorRgba {
            r: 0x1C,
            g: 0x1C,
            b: 0x22,
            a: (appearance.tint_opacity.clamp(0.0, 1.0) * 255.0).round() as u8,
        });

    let full_glass = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    let no_glass = MARGINS {
        cxLeftWidth: 0,
        cxRightWidth: 0,
        cyTopHeight: 0,
        cyBottomHeight: 0,
    };

    match appearance.backdrop {
        BackdropMode::DwmAcrylic => {
            // Clear any previously active SWCA accent during hot-reload.
            let _ = set_swca_accent(hwnd, ACCENT_DISABLED, 0, 0);
            let _ = unsafe { DwmExtendFrameIntoClientArea(hwnd, &full_glass) };
            let backdrop: DWM_SYSTEMBACKDROP_TYPE = DWMSBT_TRANSIENTWINDOW;
            if let Err(err) = unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_SYSTEMBACKDROP_TYPE,
                    (&backdrop as *const DWM_SYSTEMBACKDROP_TYPE).cast::<c_void>(),
                    size_of_val(&backdrop) as u32,
                )
            } {
                warn!(
                    error = %err,
                    "DWMWA_SYSTEMBACKDROP_TYPE(TransientWindow) unavailable; falling back to SWCA Acrylic"
                );
                let _ = set_swca_accent(
                    hwnd,
                    ACCENT_ENABLE_ACRYLICBLURBEHIND,
                    ACCENT_FLAG_DRAW_ALL_BORDERS,
                    tint.to_swca_abgr(),
                );
            } else {
                debug!("Applied DWM Acrylic backdrop");
            }
        }
        BackdropMode::SwcaAcrylic => {
            let _ = unsafe { DwmExtendFrameIntoClientArea(hwnd, &full_glass) };
            let none: DWM_SYSTEMBACKDROP_TYPE = DWMSBT_NONE;
            let _ = unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_SYSTEMBACKDROP_TYPE,
                    (&none as *const DWM_SYSTEMBACKDROP_TYPE).cast::<c_void>(),
                    size_of_val(&none) as u32,
                )
            };
            if !set_swca_accent(
                hwnd,
                ACCENT_ENABLE_ACRYLICBLURBEHIND,
                ACCENT_FLAG_DRAW_ALL_BORDERS,
                tint.to_swca_abgr(),
            ) {
                warn!("SetWindowCompositionAttribute Acrylic failed");
            }
        }
        BackdropMode::Mica => {
            let _ = set_swca_accent(hwnd, ACCENT_DISABLED, 0, 0);
            let _ = unsafe { DwmExtendFrameIntoClientArea(hwnd, &full_glass) };
            let backdrop: DWM_SYSTEMBACKDROP_TYPE = DWMSBT_MAINWINDOW;
            let _ = unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_SYSTEMBACKDROP_TYPE,
                    (&backdrop as *const DWM_SYSTEMBACKDROP_TYPE).cast::<c_void>(),
                    size_of_val(&backdrop) as u32,
                )
            };
        }
        BackdropMode::Solid => {
            let _ = set_swca_accent(hwnd, ACCENT_DISABLED, 0, 0);
            let _ = unsafe { DwmExtendFrameIntoClientArea(hwnd, &no_glass) };
            let none: DWM_SYSTEMBACKDROP_TYPE = DWMSBT_NONE;
            let _ = unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_SYSTEMBACKDROP_TYPE,
                    (&none as *const DWM_SYSTEMBACKDROP_TYPE).cast::<c_void>(),
                    size_of_val(&none) as u32,
                )
            };
        }
    }
}
