use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::rc::Rc;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, IWICPalette, WICBitmapDitherTypeNone,
    WICBitmapPaletteTypeCustom, WICRect,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetClassLongPtrW, SendMessageTimeoutW, GCLP_HICON, GCLP_HICONSM, HICON, ICON_BIG,
    ICON_SMALL, ICON_SMALL2, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_GETICON,
};

use crate::win32::to_wide_null;
use crate::win32::window_util::{normalize_exe_path, split_command_line};

const ICON_MSG_TIMEOUT_MS: u32 = 60;
const MAX_EXE_CACHE_ENTRIES: usize = 256;
const MAX_ICON_DIMENSION: u32 = 512;

/// RAII wrapper for *owned* `HICON` handles (such as those returned by `SHGetFileInfoW`).
///
/// Do NOT wrap borrowed handles returned by `WM_GETICON` or `GetClassLongPtrW`; those belong
/// to the target window/class and must not be destroyed by AuraBar.
pub struct OwnedIcon(HICON);

impl OwnedIcon {
    pub fn from_raw(hicon: HICON) -> Option<Self> {
        if hicon.is_invalid() {
            None
        } else {
            Some(Self(hicon))
        }
    }

    pub fn raw(&self) -> HICON {
        self.0
    }
}

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

/// CPU-resident icon decoded into 32bpp premultiplied BGRA so each monitor's
/// `ID2D1HwndRenderTarget` can lazily upload its own GPU `ID2D1Bitmap` and survive
/// `D2DERR_RECREATE_TARGET`.
pub struct IconImage {
    pub width: u32,
    pub height: u32,
    pub bgra_premultiplied: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IconKey {
    Hwnd(isize),
    ExePath(String),
}

#[derive(Clone)]
pub struct CachedIcon {
    pub key: IconKey,
    pub version: u64,
    pub image: Rc<IconImage>,
}

/// Caches decoded icon images in RAM by `HWND` and normalized executable path.
pub struct IconCache {
    by_hwnd: HashMap<isize, (u64, Rc<IconImage>)>,
    by_exe: HashMap<String, (u64, Rc<IconImage>)>,
    hwnd_miss: HashSet<isize>,
    exe_miss: HashSet<String>,
    next_version: u64,
}

impl Default for IconCache {
    fn default() -> Self {
        Self::new()
    }
}

impl IconCache {
    pub fn new() -> Self {
        Self {
            by_hwnd: HashMap::new(),
            by_exe: HashMap::new(),
            hwnd_miss: HashSet::new(),
            exe_miss: HashSet::new(),
            next_version: 1,
        }
    }

    fn alloc_version(&mut self) -> u64 {
        let v = self.next_version;
        self.next_version = self.next_version.wrapping_add(1).max(1);
        v
    }

    /// Resolves an icon for a live window using the non-blocking fallback chain:
    /// `WM_GETICON (BIG/SMALL2/SMALL)` via `SendMessageTimeoutW` -> `GetClassLongPtrW` ->
    /// `SHGetFileInfoW(exe_path)`.
    pub fn resolve_window_icon(
        &mut self,
        wic: &IWICImagingFactory,
        hwnd: HWND,
        exe_path: Option<&str>,
    ) -> Option<CachedIcon> {
        let hwnd_raw = hwnd.0 as isize;
        if let Some((version, image)) = self.by_hwnd.get(&hwnd_raw) {
            return Some(CachedIcon {
                key: IconKey::Hwnd(hwnd_raw),
                version: *version,
                image: Rc::clone(image),
            });
        }

        if !self.hwnd_miss.contains(&hwnd_raw) {
            if let Some(hicon) = query_borrowed_window_icon(hwnd) {
                if let Some(img) = hicon_to_bgra_premultiplied(wic, hicon) {
                    let rc = Rc::new(img);
                    let version = self.alloc_version();
                    self.by_hwnd.insert(hwnd_raw, (version, Rc::clone(&rc)));
                    return Some(CachedIcon {
                        key: IconKey::Hwnd(hwnd_raw),
                        version,
                        image: rc,
                    });
                }
            }
            self.hwnd_miss.insert(hwnd_raw);
        }

        if let Some(path) = exe_path {
            return self.resolve_exe_icon(wic, path);
        }

        None
    }

    /// Resolves and caches an executable's shell icon via `SHGetFileInfoW`.
    /// Accepts raw exe paths as well as quoted `RelaunchCommand` strings.
    pub fn resolve_exe_icon(
        &mut self,
        wic: &IWICImagingFactory,
        exe_path: &str,
    ) -> Option<CachedIcon> {
        let icon_path = split_command_line(exe_path)
            .map(|(prog, _)| prog)
            .unwrap_or_else(|| exe_path.trim().to_string());
        let norm = normalize_exe_path(&icon_path);
        if norm.is_empty() {
            return None;
        }

        if let Some((version, image)) = self.by_exe.get(&norm) {
            return Some(CachedIcon {
                key: IconKey::ExePath(norm),
                version: *version,
                image: Rc::clone(image),
            });
        }
        if self.exe_miss.contains(&norm) {
            return None;
        }

        let extracted = extract_exe_icon(&icon_path)
            .and_then(|owned| hicon_to_bgra_premultiplied(wic, owned.raw()));

        match extracted {
            Some(img) => {
                if self.by_exe.len() >= MAX_EXE_CACHE_ENTRIES {
                    // Evict an arbitrary stale entry to keep memory strictly bounded.
                    if let Some(evict_key) = self.by_exe.keys().next().cloned() {
                        self.by_exe.remove(&evict_key);
                    }
                }
                let rc = Rc::new(img);
                let version = self.alloc_version();
                self.by_exe.insert(norm.clone(), (version, Rc::clone(&rc)));
                Some(CachedIcon {
                    key: IconKey::ExePath(norm),
                    version,
                    image: rc,
                })
            }
            None => {
                if self.exe_miss.len() >= MAX_EXE_CACHE_ENTRIES {
                    if let Some(evict_key) = self.exe_miss.iter().next().cloned() {
                        self.exe_miss.remove(&evict_key);
                    }
                }
                self.exe_miss.insert(norm);
                None
            }
        }
    }

    /// Releases cached per-HWND icon state when a window is destroyed.
    pub fn invalidate_hwnd(&mut self, hwnd_raw: isize) {
        self.by_hwnd.remove(&hwnd_raw);
        self.hwnd_miss.remove(&hwnd_raw);
    }
}

/// Queries borrowed window/class `HICON` handles without ever blocking on hung apps.
fn query_borrowed_window_icon(hwnd: HWND) -> Option<HICON> {
    let flags = SMTO_ABORTIFHUNG | SMTO_BLOCK;
    for icon_kind in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
        let mut result: usize = 0;
        let sent = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(icon_kind as usize),
                LPARAM(0),
                flags,
                ICON_MSG_TIMEOUT_MS,
                Some(&mut result),
            )
        };
        if sent.0 != 0 && result != 0 {
            let hicon = HICON(result as *mut _);
            if !hicon.is_invalid() {
                return Some(hicon);
            }
        }
    }

    for index in [GCLP_HICON, GCLP_HICONSM] {
        let raw = unsafe { GetClassLongPtrW(hwnd, index) };
        if raw != 0 {
            let hicon = HICON(raw as *mut _);
            if !hicon.is_invalid() {
                return Some(hicon);
            }
        }
    }

    None
}

/// Extracts an owned `HICON` from an executable path via `SHGetFileInfoW`.
fn extract_exe_icon(exe_path: &str) -> Option<OwnedIcon> {
    let wide = to_wide_null(exe_path.trim());
    let mut sfi = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok == 0 {
        return None;
    }
    OwnedIcon::from_raw(sfi.hIcon)
}

/// Converts any `HICON` to a premultiplied 32bpp BGRA pixel buffer using WIC.
pub(crate) fn hicon_to_bgra_premultiplied(wic: &IWICImagingFactory, hicon: HICON) -> Option<IconImage> {
    if hicon.is_invalid() {
        return None;
    }
    let bitmap = unsafe { wic.CreateBitmapFromHICON(hicon).ok()? };
    let converter = unsafe { wic.CreateFormatConverter().ok()? };
    unsafe {
        converter
            .Initialize(
                &bitmap,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None::<&IWICPalette>,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
    }

    let mut width = 0u32;
    let mut height = 0u32;
    unsafe {
        converter.GetSize(&mut width, &mut height).ok()?;
    }
    if width == 0 || height == 0 || width > MAX_ICON_DIMENSION || height > MAX_ICON_DIMENSION {
        return None;
    }

    let stride = width.checked_mul(4)?;
    let byte_len = stride.checked_mul(height)? as usize;
    let mut buf = vec![0u8; byte_len];
    let rect = WICRect {
        X: 0,
        Y: 0,
        Width: width as i32,
        Height: height as i32,
    };
    unsafe {
        converter.CopyPixels(&rect, stride, &mut buf).ok()?;
    }

    Some(IconImage {
        width,
        height,
        bgra_premultiplied: buf,
    })
}
