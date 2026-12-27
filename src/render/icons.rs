use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::rc::Rc;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, SelectObject,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, HPALETTE,
};
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory, IWICPalette,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICBitmapUseAlpha, WICDecodeMetadataCacheOnDemand, WICRect,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::Shell::{
    ExtractIconExW, IShellItemImageFactory, SHCreateItemFromParsingName, SHGetFileInfoW,
    SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    SIIGBF_RESIZETOFIT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetClassLongPtrW, GetWindowRect, SendMessageTimeoutW, GCLP_HICON, GCLP_HICONSM,
    HICON, ICON_BIG, ICON_SMALL, ICON_SMALL2, PW_RENDERFULLCONTENT, SMTO_ABORTIFHUNG, SMTO_BLOCK,
    WM_GETICON,
};

use crate::win32::monitor::RectPx;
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

struct OwnedDc(HDC);

impl Drop for OwnedDc {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

/// Pure helper computing a clamped local crop rectangle inside `window_rect` (screen coordinates)
/// for a child UIA `Image` element at `image_rect` (screen coordinates).
pub fn compute_print_window_crop_rect(window_rect: RectPx, image_rect: RectPx) -> Option<RectPx> {
    let win_w = window_rect.width();
    let win_h = window_rect.height();
    if win_w <= 0 || win_h <= 0 || image_rect.width() <= 0 || image_rect.height() <= 0 {
        return None;
    }
    let left = (image_rect.left - window_rect.left).clamp(0, win_w);
    let top = (image_rect.top - window_rect.top).clamp(0, win_h);
    let right = (image_rect.right - window_rect.left).clamp(0, win_w);
    let bottom = (image_rect.bottom - window_rect.top).clamp(0, win_h);
    if right <= left || bottom <= top {
        return None;
    }
    Some(RectPx::new(left, top, right, bottom))
}

/// Pure helper cropping a top-down 32bpp BGRA surface to `crop` and normalizing pixels to
/// valid `32bppPBGRA` (premultiplied BGRA) suitable for Direct2D `ID2D1Bitmap`.
pub fn crop_bgra_to_pbgra_icon(
    src_bgra: &[u8],
    src_w: u32,
    src_h: u32,
    crop: RectPx,
) -> Option<IconImage> {
    if src_w == 0 || src_h == 0 || crop.left < 0 || crop.top < 0 {
        return None;
    }
    let crop_w = u32::try_from(crop.width()).ok()?;
    let crop_h = u32::try_from(crop.height()).ok()?;
    if crop_w == 0 || crop_h == 0 || crop_w > MAX_ICON_DIMENSION || crop_h > MAX_ICON_DIMENSION {
        return None;
    }
    let right = u32::try_from(crop.right).ok()?;
    let bottom = u32::try_from(crop.bottom).ok()?;
    if right > src_w || bottom > src_h {
        return None;
    }
    let src_stride = (src_w as usize).checked_mul(4)?;
    let expected_src_len = src_stride.checked_mul(src_h as usize)?;
    if src_bgra.len() < expected_src_len {
        return None;
    }

    let dst_stride = (crop_w as usize).checked_mul(4)?;
    let mut out = vec![0u8; dst_stride.checked_mul(crop_h as usize)?];
    let x0 = (crop.left as usize).checked_mul(4)?;
    for row in 0..(crop_h as usize) {
        let src_row_start = (crop.top as usize + row).checked_mul(src_stride)? + x0;
        let dst_row_start = row * dst_stride;
        out[dst_row_start..dst_row_start + dst_stride]
            .copy_from_slice(&src_bgra[src_row_start..src_row_start + dst_stride]);
    }

    let any_rgb = out
        .chunks_exact(4)
        .any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0);
    let any_alpha = out.chunks_exact(4).any(|px| px[3] != 0);
    if !any_rgb && !any_alpha {
        return None;
    }

    if !any_alpha {
        // GDI PrintWindow wrote BGR pixels with alpha=0; lift alpha to 255 for valid 32bppPBGRA.
        for px in out.chunks_exact_mut(4) {
            px[3] = 255;
        }
    } else {
        // Enforce premultiplied alpha invariant (b,g,r <= a) for D2D1_ALPHA_MODE_PREMULTIPLIED.
        for px in out.chunks_exact_mut(4) {
            px[3] = px[3].max(px[0]).max(px[1]).max(px[2]);
        }
    }

    Some(IconImage {
        width: crop_w,
        height: crop_h,
        bgra_premultiplied: out,
    })
}

/// CPU-resident 32bpp top-down BGRA snapshot of a rendered top-level window captured via
/// `PrintWindow(..., PW_RENDERFULLCONTENT)`, used to crop live `16x16` tray icons.
pub struct CapturedWindowSurface {
    pub window_rect: RectPx,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl CapturedWindowSurface {
    /// Captures `hwnd`'s live visual content once using `PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT)`.
    pub fn capture_window(hwnd: HWND) -> Option<Self> {
        if hwnd.is_invalid() {
            return None;
        }
        let mut raw_rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut raw_rect).is_err() } {
            return None;
        }
        let window_rect = RectPx::from(raw_rect);
        let w = window_rect.width();
        let h = window_rect.height();
        if w <= 0 || h <= 0 || w > 4096 || h > 4096 {
            return None;
        }

        let mem_dc = OwnedDc(unsafe { CreateCompatibleDC(None) });
        if mem_dc.0.is_invalid() {
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits_ptr: *mut c_void = std::ptr::null_mut();
        let dib = OwnedBitmap(
            unsafe {
                CreateDIBSection(
                    Some(mem_dc.0),
                    &bmi,
                    DIB_RGB_COLORS,
                    &mut bits_ptr,
                    None,
                    0,
                )
            }
            .ok()?,
        );
        if dib.0.is_invalid() || bits_ptr.is_null() {
            return None;
        }

        let byte_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        let old_obj = unsafe { SelectObject(mem_dc.0, HGDIOBJ(dib.0 .0)) };
        if old_obj.is_invalid() {
            return None;
        }

        // Zero-initialize the DIB surface so unwritten pixels remain deterministic.
        unsafe {
            std::ptr::write_bytes(bits_ptr.cast::<u8>(), 0, byte_len);
        }

        let printed = unsafe {
            PrintWindow(hwnd, mem_dc.0, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool()
                || PrintWindow(hwnd, mem_dc.0, PRINT_WINDOW_FLAGS(0)).as_bool()
        };
        let _ = unsafe { GdiFlush() };

        let bgra = if printed {
            let slice = unsafe { std::slice::from_raw_parts(bits_ptr.cast::<u8>(), byte_len) };
            Some(slice.to_vec())
        } else {
            None
        };

        unsafe {
            let _ = SelectObject(mem_dc.0, old_obj);
        }

        bgra.map(|pixels| Self {
            window_rect,
            width: w as u32,
            height: h as u32,
            bgra: pixels,
        })
    }

    /// Crops a screen-space `image_rect` (typically a child UIA `ControlType=Image` 16x16 rect)
    /// into a premultiplied `32bppPBGRA` `IconImage`.
    pub fn crop_screen_rect(&self, image_rect: RectPx) -> Option<IconImage> {
        let local_crop = compute_print_window_crop_rect(self.window_rect, image_rect)?;
        crop_bgra_to_pbgra_icon(&self.bgra, self.width, self.height, local_crop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_window_crop_rect_and_pbgra_conversion() {
        let win = RectPx::new(1544, 923, 1720, 1020); // 176 x 97
        let img = RectPx::new(1568, 947, 1584, 963); // 16 x 16
        let crop = compute_print_window_crop_rect(win, img).expect("valid local crop");
        assert_eq!(crop, RectPx::new(24, 24, 40, 40));
        assert_eq!(crop.width(), 16);
        assert_eq!(crop.height(), 16);

        // Partial overlap clamps to window bounds.
        let partial = RectPx::new(1540, 920, 1560, 940);
        let clamped = compute_print_window_crop_rect(win, partial).expect("clamped crop");
        assert_eq!(clamped, RectPx::new(0, 0, 16, 17));

        // Disjoint or degenerate rects return None.
        assert!(compute_print_window_crop_rect(win, RectPx::new(100, 100, 116, 116)).is_none());
        assert!(compute_print_window_crop_rect(win, RectPx::new(1568, 947, 1568, 963)).is_none());
        assert!(compute_print_window_crop_rect(RectPx::new(0, 0, 0, 0), img).is_none());

        // Negative-origin secondary monitor coordinates work identically.
        let sec_win = RectPx::new(-400, 900, -200, 1000);
        let sec_img = RectPx::new(-380, 920, -364, 936);
        assert_eq!(
            compute_print_window_crop_rect(sec_win, sec_img),
            Some(RectPx::new(20, 20, 36, 36))
        );

        // GDI zero-alpha BGR capture is promoted to opaque 32bppPBGRA.
        let mut src = vec![0u8; 4 * 4 * 4];
        // Pixel at (1, 1): B=10, G=120, R=240, A=0
        let off = (1 * 4 + 1) * 4;
        src[off] = 10;
        src[off + 1] = 120;
        src[off + 2] = 240;
        src[off + 3] = 0;
        let icon = crop_bgra_to_pbgra_icon(&src, 4, 4, RectPx::new(1, 1, 3, 3))
            .expect("valid cropped icon");
        assert_eq!(icon.width, 2);
        assert_eq!(icon.height, 2);
        assert_eq!(&icon.bgra_premultiplied[0..4], &[10, 120, 240, 255]);

        // All-zero capture returns None.
        let blank = vec![0u8; 4 * 4 * 4];
        assert!(crop_bgra_to_pbgra_icon(&blank, 4, 4, RectPx::new(0, 0, 2, 2)).is_none());
    }
}
