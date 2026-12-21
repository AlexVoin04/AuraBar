use std::mem::size_of;

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW, ENUM_CURRENT_SETTINGS,
    HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

use crate::win32::dpi::{dpi_to_scale, DEFAULT_DPI};
use crate::win32::wide_slice_to_string;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectPx {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(&self) -> i32 {
        self.right - self.left
    }

    pub const fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub const fn intersects(&self, other: &Self) -> bool {
        self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }
}

impl From<RECT> for RectPx {
    fn from(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

impl From<RectPx> for RECT {
    fn from(r: RectPx) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MonitorInfo {
    pub hmonitor_raw: isize,
    pub device_name: String,
    pub bounds: RectPx,
    pub work_area: RectPx,
    pub is_primary: bool,
    pub dpi_x: u32,
    pub dpi_y: u32,
    pub scale: f32,
    pub refresh_hz: u32,
}

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut monitors: Vec<MonitorInfo> = Vec::new();
    let ptr = (&mut monitors as *mut Vec<MonitorInfo>) as isize;

    // SAFETY: `monitors` lives for the entire synchronous EnumDisplayMonitors call.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(monitor_enum_proc), LPARAM(ptr));
    }

    monitors.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.bounds.left.cmp(&b.bounds.left))
            .then_with(|| a.bounds.top.cmp(&b.bounds.top))
    });

    monitors
}

unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let out = &mut *(data.0 as *mut Vec<MonitorInfo>);

    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

    if !GetMonitorInfoW(hmonitor, &mut info.monitorInfo).as_bool() {
        return BOOL(1);
    }

    let device_name = wide_slice_to_string(&info.szDevice);
    let bounds = RectPx::from(info.monitorInfo.rcMonitor);
    let work_area = RectPx::from(info.monitorInfo.rcWork);
    let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;

    let mut dpi_x = DEFAULT_DPI;
    let mut dpi_y = DEFAULT_DPI;
    if GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_err() {
        dpi_x = DEFAULT_DPI;
        dpi_y = DEFAULT_DPI;
    }

    let mut devmode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let refresh_hz = if EnumDisplaySettingsW(
        PCWSTR(info.szDevice.as_ptr()),
        ENUM_CURRENT_SETTINGS,
        &mut devmode,
    )
    .as_bool()
        && devmode.dmDisplayFrequency > 1
    {
        devmode.dmDisplayFrequency
    } else {
        60
    };

    out.push(MonitorInfo {
        hmonitor_raw: hmonitor.0 as isize,
        device_name,
        bounds,
        work_area,
        is_primary,
        dpi_x,
        dpi_y,
        scale: dpi_to_scale(dpi_x),
        refresh_hz,
    });

    BOOL(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_px_geometry_and_intersection() {
        let a = RectPx::new(10, 20, 110, 70);
        assert_eq!(a.width(), 100);
        assert_eq!(a.height(), 50);

        let overlapping = RectPx::new(100, 60, 200, 100);
        assert!(a.intersects(&overlapping));

        let adjacent_right = RectPx::new(110, 20, 210, 70);
        assert!(!a.intersects(&adjacent_right));

        let adjacent_bottom = RectPx::new(10, 70, 110, 120);
        assert!(!a.intersects(&adjacent_bottom));

        let win_rect: RECT = a.into();
        assert_eq!(RectPx::from(win_rect), a);
    }
}
