use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::rc::Rc;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{DeleteObject, HBITMAP, HGDIOBJ, HPALETTE};
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory, IWICPalette,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICBitmapUseAlpha, WICDecodeMetadataCacheOnDemand, WICRect,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::UI::Shell::{
    ExtractIconExW, IShellItemImageFactory, SHCreateItemFromParsingName, SHGetFileInfoW,
    SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    SIIGBF_RESIZETOFIT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetClassLongPtrW, SendMessageTimeoutW, GCLP_HICON, GCLP_HICONSM, HICON,
    ICON_BIG, ICON_SMALL, ICON_SMALL2, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_GETICON,
};

use crate::win32::to_wide_null;
use crate::win32::window_util::{normalize_exe_path, split_command_line};

const ICON_MSG_TIMEOUT_MS: u32 = 60;
const MAX_EXE_CACHE_ENTRIES: usize = 256;
const MAX_TRAY_CACHE_ENTRIES: usize = 128;
const MAX_ICON_DIMENSION: u32 = 1024;
const MAX_TRAY_SNAPSHOT_SCALE_DIM: u32 = 64;
const SHELL_ITEM_ICON_PX: i32 = 48;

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

struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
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
    Tray(String),
}

#[derive(Clone)]
pub struct CachedIcon {
    pub key: IconKey,
    pub version: u64,
    pub image: Rc<IconImage>,
}

/// Caches decoded icon images in RAM by `HWND`, normalized executable path, and tray snapshot key.
pub struct IconCache {
    by_hwnd: HashMap<isize, (u64, Rc<IconImage>)>,
    by_exe: HashMap<String, (u64, Rc<IconImage>)>,
    by_tray: HashMap<String, (u64, Rc<IconImage>)>,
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
            by_tray: HashMap::new(),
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

    fn insert_exe_cache(&mut self, norm: String, img: IconImage) -> CachedIcon {
        if self.by_exe.len() >= MAX_EXE_CACHE_ENTRIES {
            // Evict an arbitrary stale entry to keep memory strictly bounded.
            if let Some(evict_key) = self.by_exe.keys().next().cloned() {
                self.by_exe.remove(&evict_key);
            }
        }
        let rc = Rc::new(img);
        let version = self.alloc_version();
        self.by_exe.insert(norm.clone(), (version, Rc::clone(&rc)));
        CachedIcon {
            key: IconKey::ExePath(norm),
            version,
            image: rc,
        }
    }

    fn insert_exe_miss(&mut self, norm: String) {
        if self.exe_miss.len() >= MAX_EXE_CACHE_ENTRIES {
            if let Some(evict_key) = self.exe_miss.iter().next().cloned() {
                self.exe_miss.remove(&evict_key);
            }
        }
        self.exe_miss.insert(norm);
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

    /// Resolves and caches a shell item icon (e.g., `shell:AppsFolder\<AUMID>`) via
    /// `IShellItemImageFactory`.
    pub fn resolve_shell_item_icon(
        &mut self,
        wic: &IWICImagingFactory,
        parsing_name: &str,
    ) -> Option<CachedIcon> {
        let trimmed = parsing_name.trim();
        let norm = trimmed.replace('/', "\\").to_lowercase();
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

        let wide = to_wide_null(trimmed);
        let factory: Option<IShellItemImageFactory> =
            unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok() };
        let extracted = factory.and_then(|f| {
            let sz = SIZE {
                cx: SHELL_ITEM_ICON_PX,
                cy: SHELL_ITEM_ICON_PX,
            };
            let hbmp = unsafe {
                f.GetImage(sz, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK)
                    .or_else(|_| f.GetImage(sz, SIIGBF_RESIZETOFIT))
                    .ok()?
            };
            let owned = OwnedBitmap(hbmp);
            let bitmap = unsafe {
                wic.CreateBitmapFromHBITMAP(owned.0, HPALETTE::default(), WICBitmapUseAlpha)
                    .ok()?
            };
            let src = bitmap.cast::<IWICBitmapSource>().ok()?;
            wic_source_to_bgra_premultiplied(wic, &src, Some(MAX_TRAY_SNAPSHOT_SCALE_DIM))
        });

        match extracted {
            Some(img) => Some(self.insert_exe_cache(norm, img)),
            None => {
                self.insert_exe_miss(norm);
                None
            }
        }
    }

    /// Resolves and caches an executable's shell icon via `SHGetFileInfoW` / `ExtractIconExW`,
    /// or `IShellItemImageFactory` for `shell:AppsFolder\<AUMID>` targets.
    /// Accepts raw exe paths as well as quoted `RelaunchCommand` strings.
    pub fn resolve_exe_icon(
        &mut self,
        wic: &IWICImagingFactory,
        exe_path: &str,
    ) -> Option<CachedIcon> {
        let trimmed = exe_path.trim();
        if trimmed.to_ascii_lowercase().starts_with("shell:appsfolder\\") {
            return self.resolve_shell_item_icon(wic, trimmed);
        }

        let icon_path = split_command_line(trimmed)
            .map(|(prog, _)| prog)
            .unwrap_or_else(|| trimmed.to_string());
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
            Some(img) => Some(self.insert_exe_cache(norm, img)),
            None => {
                self.insert_exe_miss(norm);
                None
            }
        }
    }

    /// Decodes and caches raw tray snapshot image bytes (PNG / ICO / BMP / DIB) keyed by
    /// `cache_key` + 64-bit FNV-1a content hash so dynamic status badges stay fresh.
    pub fn resolve_bytes_icon(
        &mut self,
        wic: &IWICImagingFactory,
        cache_key: &str,
        bytes: &[u8],
    ) -> Option<CachedIcon> {
        if bytes.is_empty() {
            return None;
        }
        let hash = fnv1a_64(bytes);
        let key_str = format!("{cache_key}#{hash:016x}");
        if let Some((version, image)) = self.by_tray.get(&key_str) {
            return Some(CachedIcon {
                key: IconKey::Tray(key_str),
                version: *version,
                image: Rc::clone(image),
            });
        }

        let img = decode_image_bytes_to_bgra(wic, bytes)?;
        if self.by_tray.len() >= MAX_TRAY_CACHE_ENTRIES {
            if let Some(evict_key) = self.by_tray.keys().next().cloned() {
                self.by_tray.remove(&evict_key);
            }
        }
        let rc = Rc::new(img);
        let version = self.alloc_version();
        self.by_tray.insert(key_str.clone(), (version, Rc::clone(&rc)));
        Some(CachedIcon {
            key: IconKey::Tray(key_str),
            version,
            image: rc,
        })
    }

    /// Releases cached per-HWND icon state when a window is destroyed.
    pub fn invalidate_hwnd(&mut self, hwnd_raw: isize) {
        self.by_hwnd.remove(&hwnd_raw);
        self.hwnd_miss.remove(&hwnd_raw);
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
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

/// Extracts an owned `HICON` from an executable path via `SHGetFileInfoW`, falling back to
/// `ExtractIconExW`.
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
    if ok != 0 {
        if let Some(owned) = OwnedIcon::from_raw(sfi.hIcon) {
            return Some(owned);
        }
    }

    let mut large = HICON::default();
    let mut small = HICON::default();
    let count = unsafe {
        ExtractIconExW(
            PCWSTR(wide.as_ptr()),
            0,
            Some(&mut large),
            Some(&mut small),
            1,
        )
    };
    if count > 0 {
        let owned_large = OwnedIcon::from_raw(large);
        let owned_small = OwnedIcon::from_raw(small);
        return owned_large.or(owned_small);
    }
    None
}

fn wic_source_to_bgra_premultiplied(
    wic: &IWICImagingFactory,
    source: &IWICBitmapSource,
    downscale_max_dim: Option<u32>,
) -> Option<IconImage> {
    let mut src_w = 0u32;
    let mut src_h = 0u32;
    unsafe {
        source.GetSize(&mut src_w, &mut src_h).ok()?;
    }
    if src_w == 0 || src_h == 0 || src_w > MAX_ICON_DIMENSION || src_h > MAX_ICON_DIMENSION {
        return None;
    }

    let converter = unsafe { wic.CreateFormatConverter().ok()? };
    let scaled_source: Option<IWICBitmapSource> = match downscale_max_dim {
        Some(max_d) if max_d > 0 && (src_w > max_d || src_h > max_d) => {
            let (dst_w, dst_h) = if src_w >= src_h {
                let h = ((src_h as u64 * max_d as u64) / src_w as u64).max(1) as u32;
                (max_d, h)
            } else {
                let w = ((src_w as u64 * max_d as u64) / src_h as u64).max(1) as u32;
                (w, max_d)
            };
            let scaler = unsafe { wic.CreateBitmapScaler().ok()? };
            unsafe {
                scaler
                    .Initialize(source, dst_w, dst_h, WICBitmapInterpolationModeFant)
                    .ok()?;
            }
            scaler.cast::<IWICBitmapSource>().ok()
        }
        _ => None,
    };

    let init_source = scaled_source.as_ref().unwrap_or(source);
    unsafe {
        converter
            .Initialize(
                init_source,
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

    if buf.chunks_exact(4).all(|px| px[3] == 0) {
        return None;
    }

    Some(IconImage {
        width,
        height,
        bgra_premultiplied: buf,
    })
}

fn decode_stream_bytes_with_wic(wic: &IWICImagingFactory, bytes: &[u8]) -> Option<IconImage> {
    let stream = unsafe { wic.CreateStream().ok()? };
    unsafe {
        stream.InitializeFromMemory(bytes).ok()?;
    }
    let decoder = unsafe {
        wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?
    };
    let frame = unsafe { decoder.GetFrame(0).ok()? };
    let source = frame.cast::<IWICBitmapSource>().ok()?;
    wic_source_to_bgra_premultiplied(wic, &source, Some(MAX_TRAY_SNAPSHOT_SCALE_DIM))
}

fn wrap_headerless_dib_as_bmp(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    if header_size != 40 {
        return None;
    }
    let bpp = u16::from_le_bytes(bytes[14..16].try_into().ok()?);
    let colors_used = u32::from_le_bytes(bytes[32..36].try_into().ok()?);
    let palette_entries = if colors_used != 0 {
        colors_used
    } else if bpp <= 8 && bpp > 0 {
        1u32 << bpp
    } else {
        0
    };
    let palette_bytes = palette_entries.checked_mul(4)?;
    let pixel_offset = 14u32.checked_add(header_size)?.checked_add(palette_bytes)?;
    let total_size = 14u32.checked_add(u32::try_from(bytes.len()).ok()?)?;

    let mut bmp = Vec::with_capacity(total_size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&total_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(bytes);
    Some(bmp)
}

/// Decodes raw image bytes (PNG, ICO, BMP, or headerless 40-byte DIB) via WIC into
/// premultiplied 32bpp BGRA pixels, downscaling oversized snapshots cleanly to <= 64px.
pub fn decode_image_bytes_to_bgra(wic: &IWICImagingFactory, bytes: &[u8]) -> Option<IconImage> {
    if bytes.is_empty() {
        return None;
    }
    if let Some(img) = decode_stream_bytes_with_wic(wic, bytes) {
        return Some(img);
    }
    let bmp = wrap_headerless_dib_as_bmp(bytes)?;
    decode_stream_bytes_with_wic(wic, &bmp)
}

/// Converts any `HICON` to a premultiplied 32bpp BGRA pixel buffer using WIC, optionally
/// downscaling oversized icons so neither dimension exceeds `max_dim`.
pub(crate) fn hicon_to_bgra_premultiplied_scaled(
    wic: &IWICImagingFactory,
    hicon: HICON,
    max_dim: Option<u32>,
) -> Option<IconImage> {
    if hicon.is_invalid() {
        return None;
    }
    let bitmap = unsafe { wic.CreateBitmapFromHICON(hicon).ok()? };
    let source = bitmap.cast::<IWICBitmapSource>().ok()?;
    wic_source_to_bgra_premultiplied(wic, &source, max_dim)
}

/// Converts any `HICON` to a premultiplied 32bpp BGRA pixel buffer using WIC.
pub(crate) fn hicon_to_bgra_premultiplied(wic: &IWICImagingFactory, hicon: HICON) -> Option<IconImage> {
    hicon_to_bgra_premultiplied_scaled(wic, hicon, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_headerless_dib_and_fnv1a_hash() {
        assert!(wrap_headerless_dib_as_bmp(&[]).is_none());
        assert!(wrap_headerless_dib_as_bmp(&[0u8; 39]).is_none());

        // Header size != 40 must be rejected.
        let mut bad_hdr = vec![0u8; 44];
        bad_hdr[0..4].copy_from_slice(&108u32.to_le_bytes());
        assert!(wrap_headerless_dib_as_bmp(&bad_hdr).is_none());

        // Valid 40-byte BITMAPINFOHEADER, 32bpp, 4 bytes of pixel data -> 14 + 44 = 58 bytes.
        let mut dib = vec![0u8; 44];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[40..44].copy_from_slice(&[0x11, 0x22, 0x33, 0xFF]);
        let bmp = wrap_headerless_dib_as_bmp(&dib).expect("valid BMP wrapper");
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(u32::from_le_bytes(bmp[2..6].try_into().unwrap()), 58);
        assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 54);
        assert_eq!(&bmp[14..], dib.as_slice());

        // 8bpp DIB with default palette reserves 256 * 4 = 1024 palette bytes.
        let mut dib8 = vec![0u8; 44];
        dib8[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib8[14..16].copy_from_slice(&8u16.to_le_bytes());
        let bmp8 = wrap_headerless_dib_as_bmp(&dib8).expect("valid 8bpp BMP wrapper");
        assert_eq!(
            u32::from_le_bytes(bmp8[10..14].try_into().unwrap()),
            14 + 40 + 1024
        );

        assert_eq!(fnv1a_64(b"aurabar"), fnv1a_64(b"aurabar"));
        assert_ne!(fnv1a_64(b"aurabar"), fnv1a_64(b"AuraBar"));
    }
}
