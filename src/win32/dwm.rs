use std::ffi::c_void;
use std::mem::{size_of, transmute};
use std::sync::OnceLock;

use tracing::{debug, warn};
use windows::core::{s, w, BOOL};
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_MAINWINDOW, DWMSBT_NONE,
    DWMSBT_TRANSIENTWINDOW, DWMWA_BORDER_COLOR, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    DWMWCP_ROUND, DWMWCP_ROUNDSMALL, DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::SetWindowRgn;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
    REG_VALUE_TYPE,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, IsWindowVisible, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_EX_LAYERED,
};

use crate::config::{AppearanceConfig, BackdropMode, ColorRgba, ResolvedThemePalette};

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// Pure resolver mapping Windows Personalize registry DWORD values
/// (`SystemUsesLightTheme` with fallback to `AppsUseLightTheme`) into `is_dark`.
pub fn resolve_system_is_dark_from_reg_values(
    system_uses_light: Option<u32>,
    apps_use_light: Option<u32>,
) -> bool {
    match system_uses_light.or(apps_use_light) {
        Some(v) => v == 0,
        None => true,
    }
}

fn reg_read_dword(key: HKEY, name: windows::core::PCWSTR) -> Option<u32> {
    let mut val_type = REG_VALUE_TYPE(0);
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    let err = unsafe {
        RegQueryValueExW(
            key,
            name,
            None,
            Some(&mut val_type),
            Some((&mut value as *mut u32).cast::<u8>()),
            Some(&mut size),
        )
    };
    if err == ERROR_SUCCESS && val_type == REG_DWORD && size == size_of::<u32>() as u32 {
        Some(value)
    } else {
        None
    }
}

/// Reads the current Windows 11 system theme from
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize`
/// (`SystemUsesLightTheme`, falling back to `AppsUseLightTheme`, defaulting to dark).
pub fn query_windows_system_is_dark() -> bool {
    let mut raw_key = HKEY::default();
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            None,
            KEY_READ,
            &mut raw_key,
        )
    };
    if err != ERROR_SUCCESS || raw_key.is_invalid() {
        return true;
    }
    let key = OwnedRegKey(raw_key);
    let system_uses_light = reg_read_dword(key.0, w!("SystemUsesLightTheme"));
    let apps_use_light = reg_read_dword(key.0, w!("AppsUseLightTheme"));
    resolve_system_is_dark_from_reg_values(system_uses_light, apps_use_light)
}

const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
const WCA_ACCENT_POLICY: i32 = 19;
const ACCENT_DISABLED: i32 = 0;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: i32 = 4;
const ACCENT_FLAG_DRAW_ALL_BORDERS: i32 = 2;

/// Window corner rounding and presentation strategy for a taskbar segment.
///
/// On Windows 11 25H2, the DWM compositor ignores `SetWindowRgn` for both
/// `DWMWA_SYSTEMBACKDROP_TYPE` and `ACCENT_ENABLE_ACRYLICBLURBEHIND`. Therefore:
/// - Blur modes (`DwmAcrylic`, `Mica`, `SwcaAcrylic`) map strictly to the three native DWM
///   presets (`0 / 4 / 8 DIP`).
/// - `Solid` uses `LayeredSolid` (`WS_EX_LAYERED` + `ID2D1DCRenderTarget` + `UpdateLayeredWindow`)
///   for smooth per-pixel anti-aliased corners from `0` up to a full capsule (`height / 2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CornerClipMode {
    /// Sharp 90-degree corners (`DWMWCP_DONOTROUND`, `0.0 DIP`).
    NativeSquare,
    /// Native Win11 small rounded corners (`DWMWCP_ROUNDSMALL`, `4.0 DIP`).
    NativeSmall,
    /// Native Win11 standard rounded corners (`DWMWCP_ROUND`, `8.0 DIP`).
    NativeRound,
    /// `BackdropMode::Solid` rendered via per-pixel anti-aliased `UpdateLayeredWindow`.
    LayeredSolid,
}

/// Cached window-level presentation key gating DWM, SWCA, and `WS_EX_LAYERED` transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SegmentShapeKey {
    pub clip_mode: CornerClipMode,
    pub backdrop_kind: BackdropMode,
    pub bg_color: ColorRgba,
    pub dark_mode: bool,
}

impl SegmentShapeKey {
    pub fn from_appearance_and_palette(
        appearance: &AppearanceConfig,
        palette: &ResolvedThemePalette,
    ) -> Self {
        let (clip_mode, _) = match appearance.backdrop {
            BackdropMode::Solid => (CornerClipMode::LayeredSolid, 0.0),
            BackdropMode::DwmAcrylic | BackdropMode::Mica | BackdropMode::SwcaAcrylic => {
                native_dwm_corner_mode_and_radius(appearance.corner_radius_dip)
            }
        };
        Self {
            clip_mode,
            backdrop_kind: appearance.backdrop,
            bg_color: palette.background,
            dark_mode: palette.is_dark,
        }
    }

    pub fn is_layered(self) -> bool {
        self.clip_mode == CornerClipMode::LayeredSolid
    }
}

/// Clamps the requested corner radius to the valid physical range `0.0..=(segment_height_dip * 0.5)`.
pub fn effective_corner_radius_dip(requested_dip: f32, segment_height_dip: f32) -> f32 {
    if !requested_dip.is_finite() || !segment_height_dip.is_finite() {
        return 0.0;
    }
    let max_radius = (segment_height_dip * 0.5).max(0.0);
    requested_dip.clamp(0.0, max_radius)
}

/// Quantizes `requested_dip` strictly to the three native Windows 11 DWM corner presets:
/// - `<= 2.0` → `(NativeSquare, 0.0)` (`DWMWCP_DONOTROUND`)
/// - `<= 6.0` → `(NativeSmall, 4.0)` (`DWMWCP_ROUNDSMALL`)
/// - `> 6.0` → `(NativeRound, 8.0)` (`DWMWCP_ROUND`)
pub fn native_dwm_corner_mode_and_radius(requested_dip: f32) -> (CornerClipMode, f32) {
    let r = if requested_dip.is_finite() {
        requested_dip.max(0.0)
    } else {
        0.0
    };
    if r <= 2.0 {
        (CornerClipMode::NativeSquare, 0.0)
    } else if r <= 6.0 {
        (CornerClipMode::NativeSmall, 4.0)
    } else {
        (CornerClipMode::NativeRound, 8.0)
    }
}

/// Resolves both the [`CornerClipMode`] and the exact effective radius in DIP that Direct2D
/// must render so background fills and the `1.0 DIP` border match the window corners precisely.
pub fn resolve_segment_corner_mode_and_radius(
    requested_dip: f32,
    segment_height_dip: f32,
    backdrop: BackdropMode,
) -> (CornerClipMode, f32) {
    match backdrop {
        BackdropMode::Solid => (
            CornerClipMode::LayeredSolid,
            effective_corner_radius_dip(requested_dip, segment_height_dip),
        ),
        BackdropMode::DwmAcrylic | BackdropMode::Mica | BackdropMode::SwcaAcrylic => {
            let (mode, quantized) = native_dwm_corner_mode_and_radius(requested_dip);
            (mode, effective_corner_radius_dip(quantized, segment_height_dip))
        }
    }
}

/// Returns `true` when the segment uses explicit SWCA Acrylic (`BackdropMode::SwcaAcrylic`).
/// `DwmAcrylic` and `Mica` always stay on their native `DWMWA_SYSTEMBACKDROP_TYPE`.
pub fn segment_uses_swca_acrylic(backdrop: BackdropMode) -> bool {
    backdrop == BackdropMode::SwcaAcrylic
}

/// Pure helper toggling only `WS_EX_LAYERED` on a segment's extended window style.
pub fn apply_layered_ex_style(cur_ex: isize, enabled: bool) -> isize {
    if enabled {
        cur_ex | (WS_EX_LAYERED.0 as isize)
    } else {
        cur_ex & !(WS_EX_LAYERED.0 as isize)
    }
}

/// Returns `Some(true)` / `Some(false)` when transitioning `prev -> next` requires enabling or
/// disabling `WS_EX_LAYERED`, or `None` if the layered mode did not change.
pub fn should_toggle_layered_ex_style(
    prev: Option<SegmentShapeKey>,
    next: SegmentShapeKey,
) -> Option<bool> {
    let next_layered = next.is_layered();
    match prev {
        None => Some(next_layered),
        Some(p) if p.is_layered() != next_layered => Some(next_layered),
        Some(_) => None,
    }
}

fn dwm_corner_for_mode(mode: CornerClipMode) -> DWM_WINDOW_CORNER_PREFERENCE {
    match mode {
        CornerClipMode::NativeSquare | CornerClipMode::LayeredSolid => DWMWCP_DONOTROUND,
        CornerClipMode::NativeSmall => DWMWCP_ROUNDSMALL,
        CornerClipMode::NativeRound => DWMWCP_ROUND,
    }
}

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

fn set_window_layered_style(hwnd: HWND, enabled: bool) {
    unsafe {
        let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next_ex = apply_layered_ex_style(cur_ex, enabled);
        if next_ex != cur_ex {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex);
            // Strictly omit SWP_SHOWWINDOW so hidden / fullscreen-suppressed segments never appear.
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

/// Applies Win11 rounded corners, dark/light mode, optional border color, and configured backdrop
/// for auxiliary popup windows (context menus, overflow grid, tooltips).
pub fn apply_segment_backdrop(
    hwnd: HWND,
    appearance: &AppearanceConfig,
    palette: &ResolvedThemePalette,
) {
    let dark = BOOL::from(palette.is_dark);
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
        palette.popup_border.to_colorref()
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

    let tint = palette.background;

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

/// Applies taskbar segment corner preference, disabled DWM outer border
/// (`DWMWA_BORDER_COLOR = DWMWA_COLOR_NONE`), `WS_EX_LAYERED` switching, and native backdrop.
///
/// - For blur modes (`DwmAcrylic` / `Mica` / `SwcaAcrylic`): clears `WS_EX_LAYERED` (when leaving
///   `LayeredSolid`), clears any window region, applies native `DWMWCP_DONOTROUND` / `ROUNDSMALL`
///   / `ROUND`, and applies the configured native backdrop.
/// - For `Solid` (`LayeredSolid`): disables DWM backdrop/SWCA/rounding, clears any window region,
///   and enables `WS_EX_LAYERED` so `SegmentSurface` can present per-pixel anti-aliased frames
///   via `UpdateLayeredWindow`.
pub fn apply_segment_shape_and_backdrop(
    hwnd: HWND,
    prev: Option<SegmentShapeKey>,
    next: SegmentShapeKey,
) {
    if prev == Some(next) {
        return;
    }

    // Avoid redundant DWM attribute churn during Solid color/opacity drags when theme polarity is unchanged.
    if next.is_layered()
        && prev.is_some_and(|p| p.is_layered() && p.dark_mode == next.dark_mode)
    {
        return;
    }

    // For native DwmAcrylic / Mica, Direct2D paints the tint color and opacity, so only update DWM
    // when clip mode, backdrop kind, layered state, or dark/light polarity actually changes.
    if !next.is_layered()
        && prev.is_some_and(|p| {
            !p.is_layered()
                && p.clip_mode == next.clip_mode
                && p.backdrop_kind == next.backdrop_kind
                && matches!(next.backdrop_kind, BackdropMode::DwmAcrylic | BackdropMode::Mica)
                && p.dark_mode == next.dark_mode
        })
    {
        return;
    }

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

    let redraw_region = unsafe { IsWindowVisible(hwnd).as_bool() };

    if next.is_layered() {
        // Disable DWM backdrop, SWCA, corner rounding, and border BEFORE enabling WS_EX_LAYERED.
        let _ = set_swca_accent(hwnd, ACCENT_DISABLED, 0, 0);
        let _ = unsafe { SetWindowRgn(hwnd, None, redraw_region) };

        let dark = BOOL::from(next.dark_mode);
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark as *const BOOL).cast::<c_void>(),
                size_of::<BOOL>() as u32,
            )
        };
        let no_border = DWMWA_COLOR_NONE;
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                (&no_border as *const u32).cast::<c_void>(),
                size_of::<u32>() as u32,
            )
        };
        let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_DONOTROUND;
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast::<c_void>(),
                size_of_val(&corner) as u32,
            )
        };
        let none: DWM_SYSTEMBACKDROP_TYPE = DWMSBT_NONE;
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                (&none as *const DWM_SYSTEMBACKDROP_TYPE).cast::<c_void>(),
                size_of_val(&none) as u32,
            )
        };
        let _ = unsafe { DwmExtendFrameIntoClientArea(hwnd, &no_glass) };

        if should_toggle_layered_ex_style(prev, next) == Some(true) {
            set_window_layered_style(hwnd, true);
        }
        return;
    }

    // Leaving LayeredSolid (or initializing a non-layered blur segment): strip WS_EX_LAYERED
    // BEFORE applying DwmExtendFrameIntoClientArea and DWMWA_SYSTEMBACKDROP_TYPE.
    if should_toggle_layered_ex_style(prev, next) == Some(false) {
        set_window_layered_style(hwnd, false);
    }

    if prev.is_none() || prev.is_some_and(SegmentShapeKey::is_layered) {
        let _ = unsafe { SetWindowRgn(hwnd, None, redraw_region) };
    }

    let dark = BOOL::from(next.dark_mode);
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const BOOL).cast::<c_void>(),
            size_of::<BOOL>() as u32,
        )
    };

    // Direct2D draws the anti-aliased 1.0 DIP border; disable DWM's outer border.
    let no_border = DWMWA_COLOR_NONE;
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&no_border as *const u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };

    let corner = dwm_corner_for_mode(next.clip_mode);
    if let Err(err) = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast::<c_void>(),
            size_of_val(&corner) as u32,
        )
    } {
        warn!(error = %err, mode = ?next.clip_mode, "Failed to apply DWM corner preference");
    }

    match next.backdrop_kind {
        BackdropMode::DwmAcrylic => {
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
                    next.bg_color.to_swca_abgr(),
                );
            } else {
                debug!(mode = ?next.clip_mode, "Applied native DWM Acrylic backdrop");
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
                next.bg_color.to_swca_abgr(),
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
            // Unreachable because Solid maps to CornerClipMode::LayeredSolid above.
            let _ = set_swca_accent(hwnd, ACCENT_DISABLED, 0, 0);
            let _ = unsafe { DwmExtendFrameIntoClientArea(hwnd, &no_glass) };
        }
    }

    // Force DWM to immediately flip blur luminosity between Light and Dark on visible segments.
    // Strictly omit SWP_SHOWWINDOW and skip completely when hidden or fullscreen-suppressed.
    if redraw_region && prev.is_some_and(|p| p.dark_mode != next.dark_mode) {
        unsafe {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_corner_radius_clamps_to_zero_and_half_height() {
        assert_eq!(effective_corner_radius_dip(-5.0, 40.0), 0.0);
        assert_eq!(effective_corner_radius_dip(0.0, 40.0), 0.0);
        assert_eq!(effective_corner_radius_dip(8.0, 40.0), 8.0);
        assert_eq!(effective_corner_radius_dip(24.0, 40.0), 20.0);
        assert_eq!(effective_corner_radius_dip(24.0, 46.0), 23.0);
        assert_eq!(effective_corner_radius_dip(10.0, 0.0), 0.0);
        assert_eq!(effective_corner_radius_dip(10.0, -12.0), 0.0);
        assert_eq!(effective_corner_radius_dip(f32::NAN, 40.0), 0.0);
        assert_eq!(effective_corner_radius_dip(12.0, f32::INFINITY), 0.0);
    }

    #[test]
    fn blur_modes_quantize_strictly_to_native_0_4_8_presets() {
        for backdrop in [
            BackdropMode::DwmAcrylic,
            BackdropMode::Mica,
            BackdropMode::SwcaAcrylic,
        ] {
            assert_eq!(
                resolve_segment_corner_mode_and_radius(0.0, 46.0, backdrop),
                (CornerClipMode::NativeSquare, 0.0)
            );
            assert_eq!(
                resolve_segment_corner_mode_and_radius(2.0, 46.0, backdrop),
                (CornerClipMode::NativeSquare, 0.0)
            );
            assert_eq!(
                resolve_segment_corner_mode_and_radius(4.0, 46.0, backdrop),
                (CornerClipMode::NativeSmall, 4.0)
            );
            assert_eq!(
                resolve_segment_corner_mode_and_radius(6.0, 46.0, backdrop),
                (CornerClipMode::NativeSmall, 4.0)
            );
            assert_eq!(
                resolve_segment_corner_mode_and_radius(7.0, 46.0, backdrop),
                (CornerClipMode::NativeRound, 8.0)
            );
            assert_eq!(
                resolve_segment_corner_mode_and_radius(8.0, 46.0, backdrop),
                (CornerClipMode::NativeRound, 8.0)
            );
            assert_eq!(
                resolve_segment_corner_mode_and_radius(20.0, 46.0, backdrop),
                (CornerClipMode::NativeRound, 8.0)
            );
        }
    }

    #[test]
    fn solid_mode_uses_layered_solid_with_full_clamped_radius_range() {
        assert_eq!(
            resolve_segment_corner_mode_and_radius(0.0, 40.0, BackdropMode::Solid),
            (CornerClipMode::LayeredSolid, 0.0)
        );
        assert_eq!(
            resolve_segment_corner_mode_and_radius(7.0, 40.0, BackdropMode::Solid),
            (CornerClipMode::LayeredSolid, 7.0)
        );
        assert_eq!(
            resolve_segment_corner_mode_and_radius(16.0, 40.0, BackdropMode::Solid),
            (CornerClipMode::LayeredSolid, 16.0)
        );
        assert_eq!(
            resolve_segment_corner_mode_and_radius(24.0, 40.0, BackdropMode::Solid),
            (CornerClipMode::LayeredSolid, 20.0)
        );
    }

    #[test]
    fn swca_acrylic_is_only_used_for_explicit_swca_backdrop() {
        assert!(!segment_uses_swca_acrylic(BackdropMode::DwmAcrylic));
        assert!(!segment_uses_swca_acrylic(BackdropMode::Mica));
        assert!(segment_uses_swca_acrylic(BackdropMode::SwcaAcrylic));
        assert!(!segment_uses_swca_acrylic(BackdropMode::Solid));
    }

    #[test]
    fn shape_key_transitions_between_layered_solid_and_native_round_toggle_ws_ex_layered() {
        let mut solid_ap = AppearanceConfig::default();
        solid_ap.backdrop = BackdropMode::Solid;
        solid_ap.corner_radius_dip = 20.0;

        let mut dwm_ap = solid_ap.clone();
        dwm_ap.backdrop = BackdropMode::DwmAcrylic;
        dwm_ap.corner_radius_dip = 20.0;

        let k_solid = SegmentShapeKey::from_appearance_and_palette(
            &solid_ap,
            &solid_ap.resolve_theme_with_system(true),
        );
        let k_dwm = SegmentShapeKey::from_appearance_and_palette(
            &dwm_ap,
            &dwm_ap.resolve_theme_with_system(true),
        );

        assert_eq!(k_solid.clip_mode, CornerClipMode::LayeredSolid);
        assert!(k_solid.is_layered());
        assert_eq!(k_dwm.clip_mode, CornerClipMode::NativeRound);
        assert!(!k_dwm.is_layered());

        // Initial apply sets WS_EX_LAYERED according to mode.
        assert_eq!(should_toggle_layered_ex_style(None, k_solid), Some(true));
        assert_eq!(should_toggle_layered_ex_style(None, k_dwm), Some(false));

        // Transitioning Solid <-> DwmAcrylic flips WS_EX_LAYERED.
        assert_eq!(
            should_toggle_layered_ex_style(Some(k_solid), k_dwm),
            Some(false)
        );
        assert_eq!(
            should_toggle_layered_ex_style(Some(k_dwm), k_solid),
            Some(true)
        );

        // Staying in LayeredSolid (e.g. radius 20 -> 12) does not toggle WS_EX_LAYERED.
        let mut solid_12 = solid_ap.clone();
        solid_12.corner_radius_dip = 12.0;
        let k_solid_12 = SegmentShapeKey::from_appearance_and_palette(
            &solid_12,
            &solid_12.resolve_theme_with_system(true),
        );
        assert_eq!(k_solid, k_solid_12);
        assert_eq!(should_toggle_layered_ex_style(Some(k_solid), k_solid_12), None);

        // Switching Dark -> Light updates both dark_mode and bg_color on SegmentShapeKey.
        let mut light_dwm = dwm_ap.clone();
        light_dwm.theme_mode = crate::config::ThemeMode::Light;
        let k_light_dwm = SegmentShapeKey::from_appearance_and_palette(
            &light_dwm,
            &light_dwm.resolve_theme_with_system(true),
        );
        assert!(k_dwm.dark_mode);
        assert!(!k_light_dwm.dark_mode);
        assert_ne!(k_dwm.bg_color, k_light_dwm.bg_color);
        assert_eq!(
            should_toggle_layered_ex_style(Some(k_dwm), k_light_dwm),
            None
        );

        // Pure ex-style bit manipulation touches ONLY WS_EX_LAYERED.
        let base = 0x0800_0088_isize; // WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST
        let with_layered = apply_layered_ex_style(base, true);
        assert_ne!((with_layered as u32) & WS_EX_LAYERED.0, 0);
        assert_eq!(with_layered & !(WS_EX_LAYERED.0 as isize), base);
        assert_eq!(apply_layered_ex_style(with_layered, false), base);
    }

    #[test]
    fn windows_system_theme_resolver_prefers_system_value_with_apps_fallback() {
        assert!(resolve_system_is_dark_from_reg_values(Some(0), Some(1)));
        assert!(!resolve_system_is_dark_from_reg_values(Some(1), Some(0)));
        assert!(resolve_system_is_dark_from_reg_values(None, Some(0)));
        assert!(!resolve_system_is_dark_from_reg_values(None, Some(1)));
        assert!(resolve_system_is_dark_from_reg_values(None, None));
    }
}
