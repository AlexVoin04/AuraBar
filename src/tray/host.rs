//! Native user-space `Shell_TrayWnd` proxy tray host (`WM_COPYDATA` + direct `PostMessageW`).
//!
//! Architecture (no DLL injection, 0% idle CPU):
//! - Finds real `explorer.exe` `Shell_TrayWnd` **before** creating AuraBar's proxy window.
//! - Creates a hidden `WS_POPUP` proxy window with class name `"Shell_TrayWnd"` at
//!   `HWND_TOPMOST` (without `WS_VISIBLE` / `SWP_SHOWWINDOW`) synced to the primary monitor's
//!   taskbar strip (with a hidden `TrayNotifyWnd` child aligned to the right segment) so
//!   `shell32.dll`'s `FindWindowW(L"Shell_TrayWnd", NULL)` delivers `Shell_NotifyIconW`
//!   (`dwData == 1`) and `Shell_NotifyIconGetRect` (`dwData == 3`) directly to AuraBar while
//!   system shell overlays (`Win+Space` `InputSwitcher`) still resolve valid bottom-right bounds.
//! - Adds UIPI allowances (`ChangeWindowMessageFilterEx` / `MSGFLT_ALLOW`) so Medium-integrity
//!   processes can deliver `WM_COPYDATA`, `TaskbarCreated`, and shell messages into `uiAccess`
//!   (`ZBID_UIACCESS`) builds.
//! - Transparently forwards unrelated `WM_COPYDATA` (e.g. `SHAppBarMessage` `dwData == 0`,
//!   `dwData == 2`) and shell messages (`WM_USER + 449`, `WM_APPCOMMAND`, `WM_COMMAND`,
//!   other `WM_USER..=0x7FFF`) to `explorer_tray_hwnd` with strict recursion guards.
//! - Converts incoming `HICON` handles immediately inside `WM_COPYDATA` into CPU-resident
//!   `32bppPBGRA` bitmaps (`IconImage`) before returning `LRESULT(1)`.
//! - Dispatches LMB, double-LMB, MMB, and RMB clicks directly via `PostMessageW` using the
//!   icon's registered `NOTIFYICON_VERSION` (`< 4` vs `>= 4`).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::core::{w, GUID, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_INVALID_WINDOW_HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Storage::FileSystem::{GetLogicalDriveStringsW, QueryDosDeviceW};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId,
};
use windows::Win32::UI::Shell::NIN_SELECT;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsWindow, PeekMessageW,
    PostMessageW, RegisterClassExW, RegisterWindowMessageW, SendMessageW, SendNotifyMessageW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, TranslateMessage, CHANGEFILTERSTRUCT,
    GWLP_USERDATA, HICON, HWND_TOPMOST, MA_NOACTIVATE, MSG, MSGFLT_ALLOW, PM_REMOVE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WINDOW_EX_STYLE, WM_APPCOMMAND,
    WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_COPYDATA, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_NCDESTROY, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_USER, WNDCLASSEXW, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::render::icons::{hicon_to_bgra_premultiplied_scaled, IconImage};
use crate::render::RenderContext;
use crate::taskbar::jumplist::read_exe_version_strings;
use crate::tray::pinned::{
    is_system_duplicate_reg_entry, matches_overflow_ignore, read_notify_icon_settings_registry,
    NotifyIconRegEntry,
};
use crate::win32::failsafe::{
    broadcast_taskbar_created, destroy_proxy_tray_hwnd_if_registered,
    find_explorer_shell_tray_wnd, register_proxy_tray_hwnd,
};
use crate::win32::monitor::RectPx;
use crate::win32::window_util::{display_name_from_path, process_image_path, window_process_id};
use crate::win32::{to_wide_null, wide_slice_to_string, TRAY_EVENT_HOST_CHANGED, WM_APP_TRAY_EVENT};

pub const SHELLTRAYDATA_SIGNATURE: u32 = 0x3475_3423;

pub const COPYDATA_APPBAR: usize = 0;
pub const COPYDATA_TRAY_NOTIFY: usize = 1;
pub const COPYDATA_TRAY_POSITION: usize = 3;

pub const NIM_ADD: u32 = 0;
pub const NIM_MODIFY: u32 = 1;
pub const NIM_DELETE: u32 = 2;
pub const NIM_SETFOCUS: u32 = 3;
pub const NIM_SETVERSION: u32 = 4;

pub const NIF_MESSAGE: u32 = 0x01;
pub const NIF_ICON: u32 = 0x02;
pub const NIF_TIP: u32 = 0x04;
pub const NIF_STATE: u32 = 0x08;
pub const NIF_INFO: u32 = 0x10;
pub const NIF_GUID: u32 = 0x20;
pub const NIF_REALTIME: u32 = 0x40;
pub const NIF_SHOWTIP: u32 = 0x80;

pub const NIS_HIDDEN: u32 = 0x01;
pub const NIS_SHAREDICON: u32 = 0x02;

pub const NOTIFYICON_VERSION_4: u32 = 4;
pub const WM_TOUCHPAD_GESTURE: u32 = WM_USER + 449; // 0x05C1

const SHELL_TRAY_CLASS: PCWSTR = w!("Shell_TrayWnd");
const TRAY_NOTIFY_CLASS: PCWSTR = w!("TrayNotifyWnd");
const MAX_COPYDATA_BYTES: usize = 16 * 1024;
const MAX_HOST_ICON_DIM: u32 = 64;
const MAX_PID_META_CACHE: usize = 256;
const MAX_REPROBE_HWNDS: usize = 512;
const MAX_FORWARD_DEPTH: u32 = 4;
const LAST_CLICK_RECT_TTL_MS: u64 = 5_000;
const TRAY_NOTIFY_FALLBACK_WIDTH_PX: i32 = 300;

static REGISTER_PROXY_CLASS: Once = Once::new();
static REGISTER_TRAY_NOTIFY_CLASS: Once = Once::new();
static EXPLORER_TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static FORWARD_DEPTH: Cell<u32> = const { Cell::new(0) };
}

struct ForwardDepthGuard;

impl ForwardDepthGuard {
    fn enter() -> Option<Self> {
        let cur = FORWARD_DEPTH.with(Cell::get);
        if cur >= MAX_FORWARD_DEPTH {
            return None;
        }
        FORWARD_DEPTH.with(|d| d.set(cur + 1));
        Some(Self)
    }
}

impl Drop for ForwardDepthGuard {
    fn drop(&mut self) {
        FORWARD_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Sign-extends a 32-bit wire handle (`HWND` / `HICON`) from `NOTIFYICONDATAW32` into `isize`.
#[inline]
pub fn sign_extend_u32_handle(raw: u32) -> isize {
    (raw as i32) as isize
}

#[inline]
pub fn is_zero_guid(g: &GUID) -> bool {
    g.data1 == 0 && g.data2 == 0 && g.data3 == 0 && g.data4 == [0u8; 8]
}

#[inline]
pub fn guid_to_u128(g: &GUID) -> u128 {
    let mut bytes = [0u8; 16];
    bytes[0..4].copy_from_slice(&g.data1.to_le_bytes());
    bytes[4..6].copy_from_slice(&g.data2.to_le_bytes());
    bytes[6..8].copy_from_slice(&g.data3.to_le_bytes());
    bytes[8..16].copy_from_slice(&g.data4);
    u128::from_le_bytes(bytes)
}

pub fn format_guid_braced_upper(g: &GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

#[inline]
fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_guid_le(bytes: &[u8], offset: usize) -> Option<GUID> {
    let slice = bytes.get(offset..offset.checked_add(16)?)?;
    let d1 = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
    let d2 = u16::from_le_bytes([slice[4], slice[5]]);
    let d3 = u16::from_le_bytes([slice[6], slice[7]]);
    let mut d4 = [0u8; 8];
    d4.copy_from_slice(&slice[8..16]);
    Some(GUID::from_values(d1, d2, d3, d4))
}

fn decode_utf16_field(bytes: &[u8], start: usize, max_bytes: usize) -> String {
    let Some(slice) = bytes.get(start..) else {
        return String::new();
    };
    let len = slice.len().min(max_bytes) & !1;
    let mut wide = Vec::with_capacity(len / 2);
    for chunk in slice[..len].chunks_exact(2) {
        let ch = u16::from_le_bytes([chunk[0], chunk[1]]);
        if ch == 0 {
            break;
        }
        wide.push(ch);
    }
    String::from_utf16_lossy(&wide)
}

/// Parsed `SHELLTRAYDATA` (`WM_COPYDATA` `dwData == 1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedShellTrayData {
    pub message: u32,
    pub cb_size: u32,
    pub hwnd_raw: isize,
    pub uid: u32,
    pub flags: u32,
    pub callback_message: u32,
    pub hicon_raw: isize,
    pub tip: Option<String>,
    pub state: u32,
    pub state_mask: u32,
    pub info_text: Option<String>,
    pub version_or_timeout: u32,
    pub info_title: Option<String>,
    pub info_flags: u32,
    pub guid: Option<GUID>,
    pub hballoon_icon_raw: isize,
}

/// Bounds-checked parser for `SHELLTRAYDATA` (`dwSignature = 0x34753423`) containing the
/// 32-bit wire `NOTIFYICONDATAW32` sent by `shell32.dll` on both x86 and x64 Windows.
pub fn parse_shell_tray_data(bytes: &[u8]) -> Option<ParsedShellTrayData> {
    if bytes.len() < 32 {
        return None;
    }
    let signature = read_u32_le(bytes, 0)?;
    if signature != SHELLTRAYDATA_SIGNATURE {
        return None;
    }
    let message = read_u32_le(bytes, 4)?;
    let nid = &bytes[8..];
    let cb_size = read_u32_le(nid, 0)?;
    let hwnd_raw = sign_extend_u32_handle(read_u32_le(nid, 4)?);
    let uid = read_u32_le(nid, 8)?;
    let flags = read_u32_le(nid, 12)?;
    let callback_message = read_u32_le(nid, 16)?;
    let hicon_raw = sign_extend_u32_handle(read_u32_le(nid, 20)?);

    if !matches!(cb_size, 0 | 152 | 936 | 952 | 956 | 976) {
        debug!(
            cb_size,
            wire_len = nid.len(),
            message,
            "Parsed SHELLTRAYDATA with non-standard NOTIFYICONDATAW32 cbSize"
        );
    }

    let effective_len = if cb_size == 0 {
        nid.len()
    } else {
        nid.len().min(cb_size as usize)
    };
    let bounded = &nid[..effective_len];
    let is_v1 = (cb_size != 0 && cb_size < 280) || effective_len < 280;

    let tip = if (flags & NIF_TIP) != 0 && effective_len > 24 {
        let max_tip_bytes = if is_v1 { 64 * 2 } else { 128 * 2 };
        Some(decode_utf16_field(bounded, 24, max_tip_bytes))
    } else {
        None
    };

    let (state, state_mask, info_text, version_or_timeout, info_title, info_flags, guid, hballoon_icon_raw) =
        if is_v1 {
            (0, 0, None, 0, None, 0, None, 0)
        } else {
            let state = read_u32_le(bounded, 280).unwrap_or(0);
            let state_mask = read_u32_le(bounded, 284).unwrap_or(0);
            let info_text = if (flags & NIF_INFO) != 0 && effective_len > 288 {
                Some(decode_utf16_field(bounded, 288, 256 * 2))
            } else {
                None
            };
            let version_or_timeout = read_u32_le(bounded, 800).unwrap_or(0);
            let info_title = if (flags & NIF_INFO) != 0 && effective_len > 804 {
                Some(decode_utf16_field(bounded, 804, 64 * 2))
            } else {
                None
            };
            let info_flags = read_u32_le(bounded, 932).unwrap_or(0);
            let guid = if (flags & NIF_GUID) != 0 && effective_len >= 952 {
                read_guid_le(bounded, 936).filter(|g| !is_zero_guid(g))
            } else {
                None
            };
            let hballoon_icon_raw = if effective_len >= 956 {
                read_u32_le(bounded, 952)
                    .map(sign_extend_u32_handle)
                    .unwrap_or(0)
            } else {
                0
            };
            (
                state,
                state_mask,
                info_text,
                version_or_timeout,
                info_title,
                info_flags,
                guid,
                hballoon_icon_raw,
            )
        };

    Some(ParsedShellTrayData {
        message,
        cb_size,
        hwnd_raw,
        uid,
        flags,
        callback_message,
        hicon_raw,
        tip,
        state,
        state_mask,
        info_text,
        version_or_timeout,
        info_title,
        info_flags,
        guid,
        hballoon_icon_raw,
    })
}

/// Parsed `TRAYICONPOSITION` (`WM_COPYDATA` `dwData == 3`, `Shell_NotifyIconGetRect`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTrayIconPosition {
    pub subcmd: u32,
    pub hwnd_raw: isize,
    pub uid: u32,
    pub guid: Option<GUID>,
}

/// Bounds-checked parser for `TRAYICONPOSITION` (`dwSignature = 0x34753423`).
///
/// Supports both:
/// - 36-byte Windows 11 x64 layout `{ dwSignature, subcmd, reserved_or_cbSize (0 | cbSize), hWnd, uID, guidItem }`
/// - legacy 32-byte layout (`cbData == 32`) `{ dwSignature, subcmd, hWnd, uID, guidItem }`
pub fn parse_tray_icon_position(bytes: &[u8]) -> Option<ParsedTrayIconPosition> {
    if bytes.len() < 32 {
        return None;
    }
    let signature = read_u32_le(bytes, 0)?;
    if signature != SHELLTRAYDATA_SIGNATURE {
        return None;
    }
    let subcmd = read_u32_le(bytes, 4)?;
    if subcmd != 1 && subcmd != 2 {
        return None;
    }

    let (hwnd_raw, uid, guid_opt) = if bytes.len() >= 36 {
        (
            sign_extend_u32_handle(read_u32_le(bytes, 12)?),
            read_u32_le(bytes, 16)?,
            read_guid_le(bytes, 20),
        )
    } else if bytes.len() == 32 {
        (
            sign_extend_u32_handle(read_u32_le(bytes, 8)?),
            read_u32_le(bytes, 12)?,
            read_guid_le(bytes, 16),
        )
    } else {
        return None;
    };

    Some(ParsedTrayIconPosition {
        subcmd,
        hwnd_raw,
        uid,
        guid: guid_opt.filter(|g| !is_zero_guid(g)),
    })
}

/// Encodes `RECT` corner coordinates as `MAKELONG(x as i16 as u16, y as i16 as u16)` for
/// `NIM_GETRECT`: `subcmd == 1` returns `(left, top)`, `subcmd == 2` returns `(right, bottom)`.
pub fn encode_tray_icon_position_result(rect: RectPx, subcmd: u32) -> LRESULT {
    let (x, y) = match subcmd {
        1 => (rect.left, rect.top),
        2 => (rect.right, rect.bottom),
        _ => return LRESULT(0),
    };
    let lx = x.clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16 as u32;
    let hy = y.clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16 as u32;
    let packed = (hy << 16) | lx;
    LRESULT(packed as usize as isize)
}

/// Stable deduplication key for a hosted tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrayIconKey {
    Guid(u128),
    HwndUid { hwnd_raw: isize, uid: u32 },
}

impl TrayIconKey {
    pub fn from_parts(hwnd_raw: isize, uid: u32, guid: Option<&GUID>) -> Self {
        match guid.filter(|g| !is_zero_guid(g)) {
            Some(g) => Self::Guid(guid_to_u128(g)),
            None => Self::HwndUid { hwnd_raw, uid },
        }
    }
}

/// Cached per-PID metadata resolved once on icon creation (zero extra syscalls on `NIM_MODIFY`).
#[derive(Debug, Clone, Default)]
pub struct ProcessMeta {
    pub pid: u32,
    pub exe_path: Option<String>,
    pub norm_exe_path: String,
    pub fallback_name: String,
}

/// Single tray icon tracked by `TrayIconRegistry`.
#[derive(Clone)]
pub struct HostedTrayIcon {
    pub key: TrayIconKey,
    pub hwnd_raw: isize,
    pub uid: u32,
    pub guid: Option<GUID>,
    pub guid_string: Option<String>,
    pub callback_message: u32,
    pub version: u32,
    pub state: u32,
    pub show_tip: bool,
    pub tooltip: String,
    pub fallback_name: String,
    pub pid: u32,
    pub exe_path: Option<String>,
    pub norm_exe_path: String,
    pub icon: Option<Rc<IconImage>>,
    pub icon_version: u64,
    pub order_seq: u64,
}

impl HostedTrayIcon {
    pub fn is_hidden(&self) -> bool {
        (self.state & NIS_HIDDEN) != 0
    }

    pub fn is_shared_icon(&self) -> bool {
        (self.state & NIS_SHAREDICON) != 0
    }

    pub fn display_name(&self) -> &str {
        let tip = self.tooltip.trim();
        if !tip.is_empty() {
            return tip;
        }
        let fb = self.fallback_name.trim();
        if !fb.is_empty() {
            return fb;
        }
        "Приложение в трее"
    }

    pub fn cache_key(&self) -> String {
        match &self.guid_string {
            Some(g) => format!("host:guid:{g}"),
            None => format!("host:hwnd:{:x}:{}", self.hwnd_raw, self.uid),
        }
    }
}

/// Pure, Win32-free registry tracking active tray icons received via `SHELLTRAYDATA`.
#[derive(Default)]
pub struct TrayIconRegistry {
    icons: HashMap<TrayIconKey, HostedTrayIcon>,
    next_seq: u64,
    next_icon_ver: u64,
}

impl TrayIconRegistry {
    pub fn new() -> Self {
        Self {
            icons: HashMap::new(),
            next_seq: 1,
            next_icon_ver: 1,
        }
    }

    pub fn len(&self) -> usize {
        self.icons.len()
    }

    pub fn is_empty(&self) -> bool {
        self.icons.is_empty()
    }

    fn alloc_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        s
    }

    fn alloc_icon_ver(&mut self) -> u64 {
        let v = self.next_icon_ver;
        self.next_icon_ver = self.next_icon_ver.wrapping_add(1).max(1);
        v
    }

    fn find_existing_key(&self, hwnd_raw: isize, uid: u32, guid: Option<&GUID>) -> Option<TrayIconKey> {
        if let Some(g) = guid.filter(|g| !is_zero_guid(g)) {
            let guid_key = TrayIconKey::Guid(guid_to_u128(g));
            if self.icons.contains_key(&guid_key) {
                return Some(guid_key);
            }
            if let Some((k, _)) = self
                .icons
                .iter()
                .find(|(_, item)| item.guid.as_ref().is_some_and(|ig| ig == g))
            {
                return Some(*k);
            }
        }
        if hwnd_raw != 0 {
            let hwnd_key = TrayIconKey::HwndUid { hwnd_raw, uid };
            if self.icons.contains_key(&hwnd_key) {
                return Some(hwnd_key);
            }
            // Fallback: if an icon was previously registered with a GUID and is now addressed by (hwnd, uid).
            return self
                .icons
                .iter()
                .find(|(_, item)| item.hwnd_raw == hwnd_raw && item.uid == uid)
                .map(|(k, _)| *k);
        }
        None
    }

    pub fn remove_key(&mut self, key: &TrayIconKey) -> bool {
        self.icons.remove(key).is_some()
    }

    /// Applies one parsed `SHELLTRAYDATA` packet. Returns `true` when registry state changed.
    pub fn apply_parsed(
        &mut self,
        parsed: &ParsedShellTrayData,
        decoded_icon: Option<Rc<IconImage>>,
        meta_lookup: impl FnOnce(isize) -> ProcessMeta,
    ) -> (bool, Option<TrayIconKey>) {
        match parsed.message {
            NIM_ADD => {
                let target_key =
                    TrayIconKey::from_parts(parsed.hwnd_raw, parsed.uid, parsed.guid.as_ref());
                let existing_key =
                    self.find_existing_key(parsed.hwnd_raw, parsed.uid, parsed.guid.as_ref());

                if let Some(old_key) = existing_key {
                    let mut entry = self.icons.remove(&old_key).expect("checked present");
                    let hwnd_changed = parsed.hwnd_raw != 0 && entry.hwnd_raw != parsed.hwnd_raw;
                    entry.key = target_key;
                    if parsed.hwnd_raw != 0 {
                        entry.hwnd_raw = parsed.hwnd_raw;
                        if !(parsed.guid.is_some() && parsed.uid == 0) {
                            entry.uid = parsed.uid;
                        }
                    }
                    if let Some(g) = parsed.guid {
                        entry.guid = Some(g);
                        entry.guid_string = Some(format_guid_braced_upper(&g));
                    }
                    if (parsed.flags & NIF_MESSAGE) != 0 && parsed.callback_message != 0 {
                        entry.callback_message = parsed.callback_message;
                    }
                    if (parsed.flags & NIF_ICON) != 0 {
                        if let Some(new_icon) = decoded_icon {
                            entry.icon = Some(new_icon);
                            entry.icon_version = self.alloc_icon_ver();
                        }
                    }
                    if (parsed.flags & NIF_TIP) != 0 {
                        if let Some(tip) = &parsed.tip {
                            entry.tooltip = tip.clone();
                        }
                    }
                    if (parsed.flags & NIF_STATE) != 0 {
                        entry.state =
                            (entry.state & !parsed.state_mask) | (parsed.state & parsed.state_mask);
                    }
                    if (parsed.flags & NIF_SHOWTIP) != 0 {
                        entry.show_tip = true;
                    }
                    if hwnd_changed || entry.pid == 0 {
                        let meta = meta_lookup(parsed.hwnd_raw);
                        entry.pid = meta.pid;
                        entry.exe_path = meta.exe_path;
                        entry.norm_exe_path = meta.norm_exe_path;
                        entry.fallback_name = meta.fallback_name;
                    }
                    self.icons.insert(target_key, entry);
                    (true, Some(target_key))
                } else {
                    let meta = meta_lookup(parsed.hwnd_raw);
                    let icon_ver = if decoded_icon.is_some() {
                        self.alloc_icon_ver()
                    } else {
                        0
                    };
                    let guid_string = parsed.guid.as_ref().map(format_guid_braced_upper);
                    let entry = HostedTrayIcon {
                        key: target_key,
                        hwnd_raw: parsed.hwnd_raw,
                        uid: parsed.uid,
                        guid: parsed.guid,
                        guid_string,
                        callback_message: if (parsed.flags & NIF_MESSAGE) != 0 {
                            parsed.callback_message
                        } else {
                            0
                        },
                        version: 0,
                        state: if (parsed.flags & NIF_STATE) != 0 {
                            parsed.state & parsed.state_mask
                        } else {
                            0
                        },
                        show_tip: (parsed.flags & NIF_SHOWTIP) != 0,
                        tooltip: if (parsed.flags & NIF_TIP) != 0 {
                            parsed.tip.clone().unwrap_or_default()
                        } else {
                            String::new()
                        },
                        fallback_name: meta.fallback_name,
                        pid: meta.pid,
                        exe_path: meta.exe_path,
                        norm_exe_path: meta.norm_exe_path,
                        icon: if (parsed.flags & NIF_ICON) != 0 {
                            decoded_icon
                        } else {
                            None
                        },
                        icon_version: icon_ver,
                        order_seq: self.alloc_seq(),
                    };
                    self.icons.insert(target_key, entry);
                    (true, Some(target_key))
                }
            }
            NIM_MODIFY => {
                let existing_key =
                    self.find_existing_key(parsed.hwnd_raw, parsed.uid, parsed.guid.as_ref());
                let Some(old_key) = existing_key else {
                    // Upsert gracefully if an app modifies an icon added before AuraBar started.
                    if parsed.hwnd_raw != 0
                        && (parsed.flags
                            & (NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_GUID | NIF_STATE))
                            != 0
                    {
                        let mut synthetic = parsed.clone();
                        synthetic.message = NIM_ADD;
                        return self.apply_parsed(&synthetic, decoded_icon, meta_lookup);
                    }
                    return (false, None);
                };

                let mut entry = self.icons.remove(&old_key).expect("checked present");
                let mut changed = false;
                let new_key = if let Some(g) = parsed.guid {
                    entry.guid = Some(g);
                    entry.guid_string = Some(format_guid_braced_upper(&g));
                    TrayIconKey::Guid(guid_to_u128(&g))
                } else {
                    old_key
                };
                if new_key != old_key {
                    entry.key = new_key;
                    changed = true;
                }
                if entry.hwnd_raw != parsed.hwnd_raw && parsed.hwnd_raw != 0 {
                    entry.hwnd_raw = parsed.hwnd_raw;
                    changed = true;
                }
                if entry.uid != parsed.uid
                    && parsed.hwnd_raw != 0
                    && parsed.guid.is_some()
                    && parsed.uid != 0
                {
                    entry.uid = parsed.uid;
                    changed = true;
                }
                if (parsed.flags & NIF_MESSAGE) != 0
                    && parsed.callback_message != 0
                    && entry.callback_message != parsed.callback_message
                {
                    entry.callback_message = parsed.callback_message;
                    changed = true;
                }
                if (parsed.flags & NIF_ICON) != 0 {
                    if let Some(new_icon) = decoded_icon {
                        entry.icon = Some(new_icon);
                        entry.icon_version = self.alloc_icon_ver();
                        changed = true;
                    }
                }
                if (parsed.flags & NIF_TIP) != 0 {
                    if let Some(tip) = &parsed.tip {
                        if entry.tooltip != *tip {
                            entry.tooltip = tip.clone();
                            changed = true;
                        }
                    }
                }
                if (parsed.flags & NIF_STATE) != 0 {
                    let next_state =
                        (entry.state & !parsed.state_mask) | (parsed.state & parsed.state_mask);
                    if next_state != entry.state {
                        entry.state = next_state;
                        changed = true;
                    }
                }
                if (parsed.flags & NIF_SHOWTIP) != 0 && !entry.show_tip {
                    entry.show_tip = true;
                    changed = true;
                }
                self.icons.insert(new_key, entry);
                (changed, Some(new_key))
            }
            NIM_DELETE => {
                if let Some(old_key) =
                    self.find_existing_key(parsed.hwnd_raw, parsed.uid, parsed.guid.as_ref())
                {
                    self.icons.remove(&old_key);
                    (true, Some(old_key))
                } else {
                    (false, None)
                }
            }
            NIM_SETVERSION => {
                if let Some(old_key) =
                    self.find_existing_key(parsed.hwnd_raw, parsed.uid, parsed.guid.as_ref())
                {
                    if let Some(entry) = self.icons.get_mut(&old_key) {
                        let changed = entry.version != parsed.version_or_timeout;
                        entry.version = parsed.version_or_timeout;
                        return (changed, Some(old_key));
                    }
                }
                (false, None)
            }
            NIM_SETFOCUS => (false, None),
            _ => (false, None),
        }
    }

    pub fn get(&self, key: &TrayIconKey) -> Option<&HostedTrayIcon> {
        self.icons.get(key)
    }

    pub fn find_by_position(
        &self,
        hwnd_raw: isize,
        uid: u32,
        guid: Option<&GUID>,
    ) -> Option<&HostedTrayIcon> {
        let key = self.find_existing_key(hwnd_raw, uid, guid)?;
        self.icons.get(&key)
    }

    pub fn has_hwnd(&self, hwnd_raw: isize) -> bool {
        self.icons.values().any(|i| i.hwnd_raw == hwnd_raw)
    }

    pub fn prune_where(&mut self, is_alive: impl Fn(isize) -> bool) -> usize {
        let before = self.icons.len();
        self.icons
            .retain(|_, icon| icon.hwnd_raw == 0 || is_alive(icon.hwnd_raw));
        before - self.icons.len()
    }

    pub fn ordered_icons(&self) -> Vec<HostedTrayIcon> {
        let mut out: Vec<HostedTrayIcon> = self.icons.values().cloned().collect();
        out.sort_by_key(|i| i.order_seq);
        out
    }
}

/// Builds a lowercase mapping from NT device prefixes (e.g. `\device\harddiskvolume3\`)
/// to DOS drive prefixes (e.g. `c:\`) via `GetLogicalDriveStringsW` + `QueryDosDeviceW`.
pub fn build_dos_device_map() -> Vec<(String, String)> {
    let mut drives_buf = [0u16; 256];
    let len = unsafe { GetLogicalDriveStringsW(Some(&mut drives_buf)) } as usize;
    if len == 0 || len > drives_buf.len() {
        return Vec::new();
    }

    let mut map = Vec::new();
    let mut start = 0usize;
    while start < len {
        let rel_end = drives_buf[start..len]
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(len - start);
        if rel_end == 0 {
            break;
        }
        let drive = String::from_utf16_lossy(&drives_buf[start..start + rel_end]);
        let drive_no_slash = drive.trim_end_matches('\\');
        if !drive_no_slash.is_empty() {
            let dev_name_w = to_wide_null(drive_no_slash);
            let mut target_buf = [0u16; 512];
            let tlen = unsafe { QueryDosDeviceW(PCWSTR(dev_name_w.as_ptr()), Some(&mut target_buf)) };
            if tlen > 0 {
                let nt_prefix = wide_slice_to_string(&target_buf[..tlen as usize])
                    .trim_end_matches('\\')
                    .to_ascii_lowercase();
                if !nt_prefix.is_empty() {
                    map.push((
                        format!("{nt_prefix}\\"),
                        format!("{}\\", drive_no_slash.to_ascii_lowercase()),
                    ));
                }
            }
        }
        start += rel_end + 1;
    }
    map
}

/// Normalizes an executable path for `NotifyIconSettings` matching (strips quotes, `\\?\`,
/// `\??\`, unifies slashes, lowercases, and translates `\Device\HarddiskVolumeX\...`).
pub fn normalize_tray_path_with_map(raw: &str, device_map: &[(String, String)]) -> String {
    let mut s = raw.trim().trim_matches('"').replace('/', "\\");
    if let Some(rest) = s.strip_prefix("\\\\?\\") {
        s = rest.to_string();
    } else if let Some(rest) = s.strip_prefix("\\??\\") {
        s = rest.to_string();
    }
    let lower = s.to_lowercase();
    for (nt_prefix, dos_prefix) in device_map {
        if let Some(rest) = lower.strip_prefix(nt_prefix.as_str()) {
            return format!("{dos_prefix}{rest}");
        }
    }
    lower
}

/// Resolves whether `icon` is pinned (`IsPromoted == Some(true)`) in `HKCU\Control Panel\NotifyIconSettings`.
///
/// Match priority:
/// 1. `IconGuid` (exact case-insensitive match)
/// 2. `(ExecutablePath + UID)`
/// 3. `ExecutablePath` (preferring entries without conflicting `IconGuid`/`UID`, then tooltip match)
pub fn resolve_host_icon_promotion(
    icon: &HostedTrayIcon,
    reg_entries: &[NotifyIconRegEntry],
    device_map: &[(String, String)],
) -> Option<bool> {
    if let Some(guid_str) = icon.guid_string.as_deref() {
        if let Some(entry) = reg_entries.iter().find(|e| {
            e.icon_guid
                .as_deref()
                .is_some_and(|eg| eg.eq_ignore_ascii_case(guid_str))
        }) {
            return Some(entry.is_promoted.unwrap_or(false));
        }
    }

    if !icon.norm_exe_path.is_empty() {
        let icon_norm = normalize_tray_path_with_map(&icon.norm_exe_path, device_map);

        if let Some(entry) = reg_entries.iter().find(|e| {
            let reg_raw = if !e.resolved_exe_path.is_empty() {
                e.resolved_exe_path.as_str()
            } else {
                e.executable_path.as_str()
            };
            !reg_raw.is_empty()
                && e.uid == Some(icon.uid)
                && normalize_tray_path_with_map(reg_raw, device_map) == icon_norm
        }) {
            return Some(entry.is_promoted.unwrap_or(false));
        }

        let path_matches: Vec<&NotifyIconRegEntry> = reg_entries
            .iter()
            .filter(|e| {
                let reg_raw = if !e.resolved_exe_path.is_empty() {
                    e.resolved_exe_path.as_str()
                } else {
                    e.executable_path.as_str()
                };
                !reg_raw.is_empty()
                    && normalize_tray_path_with_map(reg_raw, device_map) == icon_norm
            })
            .collect();

        if !path_matches.is_empty() {
            let tip_lower = icon.tooltip.trim().to_lowercase();
            let chosen = if !tip_lower.is_empty() {
                path_matches.iter().copied().find(|e| {
                    let rt = e.initial_tooltip.trim().to_lowercase();
                    !rt.is_empty() && (rt == tip_lower || tip_lower.contains(&rt) || rt.contains(&tip_lower))
                })
            } else {
                None
            }
            .or_else(|| {
                path_matches
                    .iter()
                    .copied()
                    .find(|e| e.icon_guid.is_none() && e.uid.is_none())
            })
            .or_else(|| path_matches.first().copied());

            if let Some(entry) = chosen {
                return Some(entry.is_promoted.unwrap_or(false));
            }
        }
    }

    None
}

fn should_skip_hosted_icon(icon: &HostedTrayIcon, ignore_patterns: &[String]) -> bool {
    if icon.is_hidden() {
        return true;
    }
    if is_system_duplicate_reg_entry(icon.guid_string.as_deref(), icon.exe_path.as_deref()) {
        return true;
    }
    if matches_overflow_ignore(icon.display_name(), ignore_patterns)
        || matches_overflow_ignore(&icon.tooltip, ignore_patterns)
    {
        return true;
    }
    if let Some(exe) = icon.exe_path.as_deref() {
        if matches_overflow_ignore(exe, ignore_patterns) {
            return true;
        }
    }
    if let Some(guid) = icon.guid_string.as_deref() {
        if matches_overflow_ignore(guid, ignore_patterns) {
            return true;
        }
    }
    false
}

/// Splits hosted icons into `(pinned_for_right_segment, overflow_for_chevron_grid)` using
/// `NotifyIconSettings` `IsPromoted`, `show_pinned_icons`, `max_pinned_icons`, and `overflow_ignore`.
pub fn partition_host_icons(
    icons: &[HostedTrayIcon],
    reg_entries: &[NotifyIconRegEntry],
    device_map: &[(String, String)],
    show_pinned_icons: bool,
    any_right_segment_shows_pinned: bool,
    max_pinned_icons: usize,
    ignore_patterns: &[String],
) -> (Vec<HostedTrayIcon>, Vec<HostedTrayIcon>) {
    let allow_pinned = show_pinned_icons && any_right_segment_shows_pinned && max_pinned_icons > 0;
    let mut pinned = Vec::new();
    let mut overflow = Vec::new();

    for icon in icons {
        if should_skip_hosted_icon(icon, ignore_patterns) {
            continue;
        }
        let promoted = resolve_host_icon_promotion(icon, reg_entries, device_map) == Some(true);
        if allow_pinned && promoted && pinned.len() < max_pinned_icons {
            pinned.push(icon.clone());
        } else {
            overflow.push(icon.clone());
        }
    }

    (pinned, overflow)
}

/// Pure deduplication check testing whether a UIA-discovered Explorer tray icon already exists
/// in `TrayIconHost`'s non-hidden icon list.
pub fn is_uia_icon_present_in_host(
    uia_name: &str,
    uia_exe_path: Option<&str>,
    uia_is_unnamed: bool,
    hosted_icons: &[HostedTrayIcon],
    device_map: &[(String, String)],
) -> bool {
    let norm_uia_exe = uia_exe_path
        .map(|p| normalize_tray_path_with_map(p, device_map))
        .filter(|p| !p.is_empty());
    let uia_lower = if uia_is_unnamed {
        String::new()
    } else {
        uia_name.trim().to_lowercase()
    };
    let uia_chars = uia_lower.chars().count();

    for icon in hosted_icons {
        if let Some(ref exe_norm) = norm_uia_exe {
            if !icon.norm_exe_path.is_empty() {
                let host_norm = normalize_tray_path_with_map(&icon.norm_exe_path, device_map);
                if host_norm == *exe_norm {
                    return true;
                }
            }
        }
        if !uia_lower.is_empty() {
            let tip_lower = icon.tooltip.trim().to_lowercase();
            let disp_lower = icon.display_name().trim().to_lowercase();
            for candidate in [tip_lower, disp_lower] {
                if candidate.is_empty() {
                    continue;
                }
                if candidate == uia_lower {
                    return true;
                }
                if uia_chars >= 4
                    && candidate.chars().count() >= 4
                    && (candidate.contains(&uia_lower) || uia_lower.contains(&candidate))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Pure filter deciding whether an Explorer UIA icon should be kept in `supplemental_uia_icons`.
/// Unnamed UIA placeholders without an executable path are excluded so apps already hosted in
/// `TrayIconHost` are never duplicated.
pub fn should_include_supplemental_uia_icon(
    uia_name: &str,
    uia_exe_path: Option<&str>,
    uia_is_unnamed: bool,
    hosted_icons: &[HostedTrayIcon],
    device_map: &[(String, String)],
) -> bool {
    if uia_is_unnamed && uia_exe_path.is_none() {
        return false;
    }
    !is_uia_icon_present_in_host(uia_name, uia_exe_path, uia_is_unnamed, hosted_icons, device_map)
}

/// Per-monitor right-segment screen coordinates used for `NIM_GETRECT` positioning across
/// primary and secondary monitors (including negative virtual-desktop coordinates).
#[derive(Debug, Clone, Default)]
pub struct MonitorRightSegmentRects {
    pub hmonitor_raw: isize,
    pub monitor_bounds: RectPx,
    pub is_primary: bool,
    pub chevron_rect: Option<RectPx>,
    pub pinned_rects: HashMap<TrayIconKey, RectPx>,
}

fn rect_contains_point(b: RectPx, x: i32, y: i32) -> bool {
    x >= b.left && x < b.right && y >= b.top && y < b.bottom
}

/// Pure `NIM_GETRECT` coordinate resolver with deterministic priority:
/// 1. `last_clicked` (within TTL, exact clicked button rect on clicked monitor)
/// 2. `grid_tile` (currently open overflow grid tile rect)
/// 3. `pinned_button` (monitor under cursor -> primary -> any)
/// 4. `chevron_fallback` (monitor under cursor -> primary -> any)
pub fn resolve_tray_icon_position_rect(
    registry: &TrayIconRegistry,
    pos: &ParsedTrayIconPosition,
    last_clicked: Option<(TrayIconKey, RectPx, bool)>,
    overflow_tile_rects: &HashMap<TrayIconKey, RectPx>,
    monitor_rects: &[MonitorRightSegmentRects],
    cursor_pt: Option<(i32, i32)>,
) -> Option<(RectPx, &'static str)> {
    let icon_opt = registry.find_by_position(pos.hwnd_raw, pos.uid, pos.guid.as_ref());
    let key_opt = icon_opt.map(|i| i.key);

    if let (Some(key), Some((clicked_key, rect, within_ttl))) = (key_opt, last_clicked) {
        if key == clicked_key && within_ttl {
            return Some((rect, "last_clicked"));
        }
    }
    if let Some(key) = key_opt {
        if let Some(&rect) = overflow_tile_rects.get(&key) {
            return Some((rect, "grid_tile"));
        }
    }

    let cursor_mon_idx = cursor_pt.and_then(|(cx, cy)| {
        monitor_rects
            .iter()
            .position(|m| rect_contains_point(m.monitor_bounds, cx, cy))
    });
    let primary_mon_idx = monitor_rects.iter().position(|m| m.is_primary);

    if let Some(key) = key_opt {
        if let Some(idx) = cursor_mon_idx {
            if let Some(&rect) = monitor_rects[idx].pinned_rects.get(&key) {
                return Some((rect, "pinned_button"));
            }
        }
        if let Some(idx) = primary_mon_idx {
            if let Some(&rect) = monitor_rects[idx].pinned_rects.get(&key) {
                return Some((rect, "pinned_button"));
            }
        }
        for mon in monitor_rects {
            if let Some(&rect) = mon.pinned_rects.get(&key) {
                return Some((rect, "pinned_button"));
            }
        }
    }

    if let Some(idx) = cursor_mon_idx {
        if let Some(rect) = monitor_rects[idx].chevron_rect {
            return Some((rect, "chevron_fallback"));
        }
    }
    if let Some(idx) = primary_mon_idx {
        if let Some(rect) = monitor_rects[idx].chevron_rect {
            return Some((rect, "chevron_fallback"));
        }
    }
    for mon in monitor_rects {
        if let Some(rect) = mon.chevron_rect {
            return Some((rect, "chevron_fallback"));
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayClickKind {
    Left,
    DoubleLeft,
    Middle,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayClickOrigin {
    PinnedSegment,
    OverflowGrid,
}

/// Pure predicate deciding whether AuraBar must actively grant and transfer foreground focus
/// to the owning tray icon window before `PostMessageW`.
///
/// - Any click from the `WS_EX_NOACTIVATE` right segment (`PinnedSegment`) transfers focus so
///   WinUI flyouts like `OneDrive` reliably open on both LMB and RMB.
/// - Any `Right` or `DoubleLeft` click transfers focus.
/// - In `OverflowGrid`, single `Left` clicks transfer focus for `NOTIFYICON_VERSION_4` apps
///   (modern flyouts), while legacy `version < 4` single LMB keeps the grid open for double-clicks.
pub fn should_transfer_foreground_on_tray_click(
    origin: TrayClickOrigin,
    kind: TrayClickKind,
    version: u32,
) -> bool {
    origin == TrayClickOrigin::PinnedSegment
        || matches!(kind, TrayClickKind::Right | TrayClickKind::DoubleLeft)
        || (kind == TrayClickKind::Left && version >= NOTIFYICON_VERSION_4)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayCallbackMessage {
    pub msg: u32,
    pub wparam: usize,
    pub lparam: isize,
}

#[inline]
fn pack_i16_pair_usize(x: i32, y: i32) -> usize {
    let lx = x.clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16 as u32;
    let hy = y.clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16 as u32;
    ((hy << 16) | lx) as usize
}

/// Builds the exact `PostMessageW` `(msg, wparam, lparam)` sequence for a tray icon click
/// following the icon's registered `NOTIFYICON_VERSION` (`>= 4` vs legacy `0` / `3`).
pub fn build_tray_click_messages(
    uid: u32,
    version: u32,
    click_x: i32,
    click_y: i32,
    kind: TrayClickKind,
) -> Vec<TrayCallbackMessage> {
    if version >= NOTIFYICON_VERSION_4 {
        let wp = pack_i16_pair_usize(click_x, click_y);
        let mk = |msg: u32| TrayCallbackMessage {
            msg,
            wparam: wp,
            lparam: (((uid & 0xFFFF) << 16) | (msg & 0xFFFF)) as isize,
        };
        match kind {
            TrayClickKind::Left => vec![mk(WM_LBUTTONDOWN), mk(WM_LBUTTONUP), mk(NIN_SELECT)],
            TrayClickKind::DoubleLeft => vec![mk(WM_LBUTTONDBLCLK)],
            TrayClickKind::Middle => vec![mk(WM_MBUTTONDOWN), mk(WM_MBUTTONUP)],
            TrayClickKind::Right => vec![mk(WM_RBUTTONDOWN), mk(WM_RBUTTONUP), mk(WM_CONTEXTMENU)],
        }
    } else {
        let wp = uid as usize;
        let mk = |msg: u32| TrayCallbackMessage {
            msg,
            wparam: wp,
            lparam: msg as isize,
        };
        match kind {
            TrayClickKind::Left => vec![mk(WM_LBUTTONDOWN), mk(WM_LBUTTONUP)],
            TrayClickKind::DoubleLeft => vec![mk(WM_LBUTTONDBLCLK)],
            TrayClickKind::Middle => vec![mk(WM_MBUTTONDOWN), mk(WM_MBUTTONUP)],
            TrayClickKind::Right => {
                let mut seq = vec![mk(WM_RBUTTONDOWN), mk(WM_RBUTTONUP)];
                if version == 3 {
                    seq.push(mk(WM_CONTEXTMENU));
                }
                seq
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostClickOutcome {
    Sent,
    IconMissing,
    IconDead,
    NoCallbackMessage,
}

fn query_process_meta(hwnd_raw: isize, cache: &mut HashMap<u32, ProcessMeta>, device_map: &[(String, String)]) -> ProcessMeta {
    let hwnd = HWND(hwnd_raw as *mut _);
    if hwnd.is_invalid() {
        return ProcessMeta::default();
    }
    let pid = window_process_id(hwnd);
    if pid == 0 {
        return ProcessMeta::default();
    }
    if let Some(cached) = cache.get(&pid) {
        return cached.clone();
    }
    let exe_path = process_image_path(pid);
    let norm_exe_path = exe_path
        .as_deref()
        .map(|p| normalize_tray_path_with_map(p, device_map))
        .unwrap_or_default();
    let fallback_name = match exe_path.as_deref() {
        Some(p) => {
            let (file_desc, product_name) = read_exe_version_strings(p);
            file_desc
                .filter(|s| !s.trim().is_empty())
                .or_else(|| product_name.filter(|s| !s.trim().is_empty()))
                .unwrap_or_else(|| display_name_from_path(p))
        }
        None => String::new(),
    };
    let meta = ProcessMeta {
        pid,
        exe_path,
        norm_exe_path,
        fallback_name,
    };
    if cache.len() >= MAX_PID_META_CACHE {
        if let Some(&evict_pid) = cache.keys().next() {
            cache.remove(&evict_pid);
        }
    }
    cache.insert(pid, meta.clone());
    meta
}

struct HostInnerState {
    coordinator_hwnd: HWND,
    render_ctx: Rc<RenderContext>,
    registry: TrayIconRegistry,
    pid_meta_cache: HashMap<u32, ProcessMeta>,
    device_map: Vec<(String, String)>,
    reg_entries: Vec<NotifyIconRegEntry>,
    monitor_rects: Vec<MonitorRightSegmentRects>,
    overflow_tile_rects: HashMap<TrayIconKey, RectPx>,
    last_clicked: Option<(TrayIconKey, RectPx, Instant)>,
    taskbar_created_msg: u32,
    reprobe_sent_hwnds: HashSet<isize>,
    notify_posted: bool,
}

impl HostInnerState {
    fn schedule_notify_coordinator(&mut self) {
        if self.notify_posted || self.coordinator_hwnd.is_invalid() {
            return;
        }
        self.notify_posted = true;
        unsafe {
            let _ = PostMessageW(
                Some(self.coordinator_hwnd),
                WM_APP_TRAY_EVENT,
                WPARAM(TRAY_EVENT_HOST_CHANGED),
                LPARAM(0),
            );
        }
    }

    fn resolve_position_rect(
        &self,
        pos: &ParsedTrayIconPosition,
        cursor_pt: Option<(i32, i32)>,
    ) -> Option<(RectPx, &'static str)> {
        let last_clicked = self.last_clicked.as_ref().map(|(k, r, at)| {
            (*k, *r, at.elapsed() <= Duration::from_millis(LAST_CLICK_RECT_TTL_MS))
        });
        resolve_tray_icon_position_rect(
            &self.registry,
            pos,
            last_clicked,
            &self.overflow_tile_rects,
            &self.monitor_rects,
            cursor_pt,
        )
    }

    fn handle_tray_notify_copydata(&mut self, bytes: &[u8]) -> (LRESULT, Option<(HWND, u32)>) {
        let Some(parsed) = parse_shell_tray_data(bytes) else {
            return (LRESULT(0), None);
        };
        let msg_name = match parsed.message {
            NIM_ADD => "NIM_ADD",
            NIM_MODIFY => "NIM_MODIFY",
            NIM_DELETE => "NIM_DELETE",
            NIM_SETFOCUS => "NIM_SETFOCUS",
            NIM_SETVERSION => "NIM_SETVERSION",
            _ => "NIM_UNKNOWN",
        };
        debug!(
            msg = msg_name,
            dw_message = parsed.message,
            cb_size = parsed.cb_size,
            u_flags = format_args!("0x{:X}", parsed.flags),
            u_callback_message = format_args!("0x{:X}", parsed.callback_message),
            hwnd = format_args!("0x{:X}", parsed.hwnd_raw),
            uid = parsed.uid,
            "TrayIconHost SHELLTRAYDATA packet"
        );

        let was_missing = self
            .registry
            .find_by_position(parsed.hwnd_raw, parsed.uid, parsed.guid.as_ref())
            .is_none();

        let decoded_icon = if (parsed.flags & NIF_ICON) != 0 && parsed.hicon_raw != 0 {
            let hicon = HICON(parsed.hicon_raw as *mut _);
            // Immediately copy HICON into CPU RAM before returning from WM_COPYDATA because
            // callers often invoke DestroyIcon(hIcon) right after Shell_NotifyIconW returns.
            hicon_to_bgra_premultiplied_scaled(
                &self.render_ctx.wic_factory,
                hicon,
                Some(MAX_HOST_ICON_DIM),
            )
            .map(Rc::new)
        } else {
            None
        };

        let meta_cache = &mut self.pid_meta_cache;
        let device_map = &self.device_map;
        let (changed, key_opt) =
            self.registry
                .apply_parsed(&parsed, decoded_icon, |hwnd_raw| {
                    query_process_meta(hwnd_raw, meta_cache, device_map)
                });

        let mut reprobe_target: Option<(HWND, u32)> = None;
        if let Some(key) = key_opt {
            if let Some(icon) = self.registry.get(&key) {
                let promoted =
                    resolve_host_icon_promotion(icon, &self.reg_entries, &self.device_map);
                debug!(
                    msg = msg_name,
                    hwnd = format_args!("0x{:X}", icon.hwnd_raw),
                    uid = icon.uid,
                    guid = icon.guid_string.as_deref().unwrap_or(""),
                    pid = icon.pid,
                    exe = icon.exe_path.as_deref().unwrap_or(""),
                    version = icon.version,
                    callback_msg = format_args!("0x{:X}", icon.callback_message),
                    tip = icon.tooltip.as_str(),
                    hidden = icon.is_hidden(),
                    promoted = ?promoted,
                    has_icon = icon.icon.is_some(),
                    changed,
                    "TrayIconHost WM_COPYDATA"
                );
                if parsed.message == NIM_MODIFY
                    && parsed.hwnd_raw != 0
                    && (was_missing || icon.callback_message == 0)
                    && self.taskbar_created_msg != 0
                    && self.reprobe_sent_hwnds.len() < MAX_REPROBE_HWNDS
                    && self.reprobe_sent_hwnds.insert(parsed.hwnd_raw)
                {
                    reprobe_target = Some((
                        HWND(parsed.hwnd_raw as *mut _),
                        self.taskbar_created_msg,
                    ));
                }
            } else {
                debug!(
                    msg = msg_name,
                    hwnd = format_args!("0x{:X}", parsed.hwnd_raw),
                    uid = parsed.uid,
                    changed,
                    "TrayIconHost WM_COPYDATA (removed)"
                );
            }
        } else if parsed.message == NIM_MODIFY
            && parsed.hwnd_raw != 0
            && was_missing
            && self.taskbar_created_msg != 0
            && self.reprobe_sent_hwnds.len() < MAX_REPROBE_HWNDS
            && self.reprobe_sent_hwnds.insert(parsed.hwnd_raw)
        {
            reprobe_target = Some((
                HWND(parsed.hwnd_raw as *mut _),
                self.taskbar_created_msg,
            ));
        }

        if changed {
            self.schedule_notify_coordinator();
        }
        (LRESULT(1), reprobe_target)
    }
}

fn ensure_proxy_class_registered() {
    REGISTER_PROXY_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(host_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: SHELL_TRAY_CLASS,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            let err = GetLastError();
            warn!(
                code = err.0,
                "RegisterClassExW(\"Shell_TrayWnd\") returned 0 in AuraBar process"
            );
        }
    });
}

unsafe extern "system" fn tray_notify_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn ensure_tray_notify_class_registered() {
    REGISTER_TRAY_NOTIFY_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_notify_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: TRAY_NOTIFY_CLASS,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            let err = GetLastError();
            debug!(
                code = err.0,
                "RegisterClassExW(\"TrayNotifyWnd\") returned 0 in AuraBar process"
            );
        }
    });
}

fn grant_foreground_for_tray_icon(hwnd: HWND, target_pid: u32) {
    if target_pid != 0 {
        let _ = unsafe { AllowSetForegroundWindow(target_pid) };
    }
    let fg_ok = unsafe { SetForegroundWindow(hwnd).as_bool() };
    if fg_ok {
        if target_pid != 0 {
            let _ = unsafe { AllowSetForegroundWindow(target_pid) };
        }
        return;
    }
    let fg = unsafe { GetForegroundWindow() };
    let cur_tid = unsafe { GetCurrentThreadId() };
    let fg_tid = if !fg.is_invalid() {
        unsafe { GetWindowThreadProcessId(fg, None) }
    } else {
        0
    };
    if fg_tid != 0 && fg_tid != cur_tid {
        let attached = unsafe { AttachThreadInput(cur_tid, fg_tid, true).as_bool() };
        if attached {
            if target_pid != 0 {
                let _ = unsafe { AllowSetForegroundWindow(target_pid) };
            }
            let _ = unsafe { SetForegroundWindow(hwnd) };
            unsafe {
                let _ = AttachThreadInput(cur_tid, fg_tid, false);
            }
        }
    }
}

fn allow_uipi_message(hwnd: HWND, message: u32, label: &str) {
    if message == 0 {
        return;
    }
    let mut cfs = CHANGEFILTERSTRUCT {
        cbSize: size_of::<CHANGEFILTERSTRUCT>() as u32,
        ..Default::default()
    };
    let res = unsafe { ChangeWindowMessageFilterEx(hwnd, message, MSGFLT_ALLOW, Some(&mut cfs)) };
    if let Err(err) = res {
        debug!(
            message = format_args!("0x{message:X}"),
            label,
            error = %err,
            "ChangeWindowMessageFilterEx(MSGFLT_ALLOW) failed"
        );
    }
}

fn forward_to_explorer_tray(proxy_hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(_depth) = ForwardDepthGuard::enter() else {
        return LRESULT(0);
    };
    let target_raw = EXPLORER_TRAY_HWND.load(Ordering::SeqCst);
    if target_raw == 0 || target_raw == proxy_hwnd.0 as isize {
        return LRESULT(0);
    }
    let target = HWND(target_raw as *mut _);
    if target.is_invalid() || !unsafe { IsWindow(Some(target)).as_bool() } {
        return LRESULT(0);
    }
    let self_pid = unsafe { GetCurrentProcessId() };
    let target_pid = window_process_id(target);
    if target_pid == 0 || target_pid == self_pid {
        return LRESULT(0);
    }
    unsafe { SendMessageW(target, msg, Some(wparam), Some(lparam)) }
}

/// Routing classification for messages arriving at `TrayIconHost`'s `Shell_TrayWnd` proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMessageAction {
    /// Handled natively by `TrayIconHost` (`WM_COPYDATA` `dwData == 1 | 3`, `WM_CLOSE`, `WM_NCDESTROY`, own `TaskbarCreated`).
    Host,
    /// Transparently forwarded to `explorer.exe`'s real `Shell_TrayWnd` under `ForwardDepthGuard`.
    ForwardToExplorer,
    /// Passed to `DefWindowProcW`.
    DefWindowProc,
}

/// Pure classifier for `host_wnd_proc` message forwarding ranges:
/// - `WM_COPYDATA` with `dwData == 1` (`COPYDATA_TRAY_NOTIFY`) or `3` (`COPYDATA_TRAY_POSITION`) → `Host`
/// - `WM_COPYDATA` with any other `dwData` (e.g. `SHAppBarMessage` `0`, `2`) → `ForwardToExplorer`
/// - `WM_APPCOMMAND`, `WM_COMMAND`, `WM_USER..=0x7FFF`, and `0x8000..=0xFFFF` excluding `taskbar_created_msg` → `ForwardToExplorer`
/// - `taskbar_created_msg`, `WM_CLOSE`, `WM_NCDESTROY` → `Host`
/// - Everything else → `DefWindowProc`
pub fn classify_host_window_message(
    msg: u32,
    copydata_dw_data: Option<usize>,
    taskbar_created_msg: u32,
) -> HostMessageAction {
    if taskbar_created_msg != 0 && msg == taskbar_created_msg {
        return HostMessageAction::Host;
    }
    match msg {
        WM_COPYDATA => match copydata_dw_data {
            Some(COPYDATA_TRAY_NOTIFY | COPYDATA_TRAY_POSITION) => HostMessageAction::Host,
            Some(_) => HostMessageAction::ForwardToExplorer,
            None => HostMessageAction::Host,
        },
        WM_APPCOMMAND | WM_COMMAND => HostMessageAction::ForwardToExplorer,
        WM_USER..=0x7FFF => HostMessageAction::ForwardToExplorer,
        0x8000..=0xFFFF => HostMessageAction::ForwardToExplorer,
        WM_CLOSE | WM_NCDESTROY => HostMessageAction::Host,
        _ => HostMessageAction::DefWindowProc,
    }
}

unsafe extern "system" fn host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    let taskbar_created_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if msg == WM_COPYDATA {
        if lparam.0 == 0 {
            return LRESULT(0);
        }
        let cds = &*(lparam.0 as *const COPYDATASTRUCT);
        match classify_host_window_message(msg, Some(cds.dwData), taskbar_created_msg) {
            HostMessageAction::Host => match cds.dwData {
                COPYDATA_TRAY_NOTIFY => {
                    let cb = cds.cbData as usize;
                    if cds.lpData.is_null() || cb == 0 || cb > MAX_COPYDATA_BYTES {
                        return LRESULT(0);
                    }
                    let bytes = std::slice::from_raw_parts(cds.lpData.cast::<u8>(), cb);
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA)
                        as *const RefCell<HostInnerState>;
                    let (result, reprobe_target) = if let Some(cell) = ptr.as_ref() {
                        if let Ok(mut st) = cell.try_borrow_mut() {
                            st.handle_tray_notify_copydata(bytes)
                        } else {
                            (LRESULT(0), None)
                        }
                    } else {
                        (LRESULT(0), None)
                    };
                    if let Some((target_hwnd, tc_msg)) = reprobe_target {
                        let self_pid = GetCurrentProcessId();
                        let target_pid = window_process_id(target_hwnd);
                        if !target_hwnd.is_invalid()
                            && IsWindow(Some(target_hwnd)).as_bool()
                            && target_pid != 0
                            && target_pid != self_pid
                        {
                            let _ = SendNotifyMessageW(target_hwnd, tc_msg, WPARAM(0), LPARAM(0));
                            debug!(
                                hwnd = format_args!("0x{:X}", target_hwnd.0 as isize),
                                pid = target_pid,
                                "Sent one-shot TaskbarCreated reprobe for NIM_MODIFY with missing/zero callback_message"
                            );
                        }
                    }
                    return result;
                }
                COPYDATA_TRAY_POSITION => {
                    let cb = cds.cbData as usize;
                    if cds.lpData.is_null() || cb == 0 || cb > MAX_COPYDATA_BYTES {
                        return LRESULT(0);
                    }
                    let bytes = std::slice::from_raw_parts(cds.lpData.cast::<u8>(), cb);
                    let Some(pos) = parse_tray_icon_position(bytes) else {
                        return LRESULT(0);
                    };
                    let mut pt = POINT::default();
                    let cursor_pt = if GetCursorPos(&mut pt).is_ok() {
                        Some((pt.x, pt.y))
                    } else {
                        None
                    };
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA)
                        as *const RefCell<HostInnerState>;
                    let resolved = ptr
                        .as_ref()
                        .and_then(|cell| cell.try_borrow().ok())
                        .and_then(|st| st.resolve_position_rect(&pos, cursor_pt));
                    return if let Some((rect, matched_source)) = resolved {
                        let res = encode_tray_icon_position_result(rect, pos.subcmd);
                        debug!(
                            cb_data = cb,
                            subcmd = pos.subcmd,
                            hwnd = format_args!("0x{:X}", pos.hwnd_raw),
                            uid = pos.uid,
                            guid = ?pos.guid.as_ref().map(format_guid_braced_upper),
                            matched_source,
                            ?rect,
                            lresult = format_args!("0x{:X}", res.0),
                            "TrayIconHost NIM_GETRECT"
                        );
                        res
                    } else {
                        forward_to_explorer_tray(hwnd, WM_COPYDATA, wparam, lparam)
                    };
                }
                _ => return LRESULT(0),
            },
            HostMessageAction::ForwardToExplorer => {
                return forward_to_explorer_tray(hwnd, WM_COPYDATA, wparam, lparam);
            }
            HostMessageAction::DefWindowProc => {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
        }
    }

    match classify_host_window_message(msg, None, taskbar_created_msg) {
        HostMessageAction::ForwardToExplorer => {
            forward_to_explorer_tray(hwnd, msg, wparam, lparam)
        }
        HostMessageAction::Host => match msg {
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_NCDESTROY => {
                let raw = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0)
                    as *const RefCell<HostInnerState>;
                if !raw.is_null() {
                    drop(Rc::from_raw(raw));
                }
                LRESULT(0)
            }
            _ => LRESULT(0),
        },
        HostMessageAction::DefWindowProc => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Pure geometry helper computing screen-space bounds for the hidden proxy `Shell_TrayWnd`
/// (`(primary.left, bar_top_px, primary.right, primary.bottom)`) and client-space bounds for its
/// hidden child `TrayNotifyWnd` aligned horizontally to `right_segment_rect` (or the rightmost
/// 300px of the proxy bar when no right segment exists).
pub fn compute_proxy_and_tray_notify_rects(
    primary_bounds: RectPx,
    bar_top_px: i32,
    right_segment_rect: Option<RectPx>,
) -> (RectPx, RectPx) {
    let proxy_left = primary_bounds.left;
    let proxy_w = primary_bounds.width().max(1);
    let proxy_right = proxy_left.saturating_add(proxy_w);

    let max_top = primary_bounds.bottom.saturating_sub(1);
    let proxy_top = if primary_bounds.top <= max_top {
        bar_top_px.clamp(primary_bounds.top, max_top)
    } else {
        bar_top_px
    };
    let proxy_bottom = primary_bounds.bottom.max(proxy_top.saturating_add(1));
    let proxy_h = (proxy_bottom - proxy_top).max(1);
    let proxy_rect = RectPx::new(proxy_left, proxy_top, proxy_right, proxy_bottom);

    let (notify_left, notify_right) = match right_segment_rect.filter(|r| r.width() > 0) {
        Some(r) => {
            let max_left = proxy_w.saturating_sub(1);
            let rel_left = (r.left - proxy_left).clamp(0, max_left);
            let rel_right = (r.right - proxy_left).clamp(rel_left.saturating_add(1), proxy_w);
            (rel_left, rel_right)
        }
        None => {
            let fallback_w = TRAY_NOTIFY_FALLBACK_WIDTH_PX.min(proxy_w).max(1);
            (proxy_w - fallback_w, proxy_w)
        }
    };
    let tray_notify_client_rect = RectPx::new(notify_left, 0, notify_right, proxy_h);

    (proxy_rect, tray_notify_client_rect)
}

/// Required extended window styles for the hidden `Shell_TrayWnd` proxy and its hidden
/// `TrayNotifyWnd` child: both carry `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` (and never
/// `WS_VISIBLE`) so they can never intercept mouse clicks or steal focus from fullscreen games.
pub fn proxy_window_ex_styles() -> (WINDOW_EX_STYLE, WINDOW_EX_STYLE) {
    (
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOPMOST,
        WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
    )
}

/// Native `Shell_TrayWnd` proxy host owned on AuraBar's UI thread.
pub struct TrayIconHost {
    proxy_hwnd: HWND,
    tray_notify_hwnd: Option<HWND>,
    last_synced_bounds: Cell<Option<(RectPx, RectPx)>>,
    taskbar_created_msg: u32,
    inner: Rc<RefCell<HostInnerState>>,
}

impl TrayIconHost {
    pub fn new(
        coordinator_hwnd: HWND,
        render_ctx: Rc<RenderContext>,
    ) -> windows::core::Result<Self> {
        let explorer_hwnd = find_explorer_shell_tray_wnd();
        let explorer_raw = explorer_hwnd.map_or(0, |h| h.0 as isize);
        EXPLORER_TRAY_HWND.store(explorer_raw, Ordering::SeqCst);

        ensure_proxy_class_registered();
        ensure_tray_notify_class_registered();
        let hinstance = unsafe { GetModuleHandleW(None)? };
        let (ex_style, tray_notify_ex_style) = proxy_window_ex_styles();
        let proxy_hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                SHELL_TRAY_CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            )?
        };

        // Hidden "TrayNotifyWnd" child satisfies drivers/apps checking
        // FindWindowExW(Shell_TrayWnd, NULL, "TrayNotifyWnd", NULL) before NIM_ADD
        // and provides real taskbar notification-area bounds for system overlays (Win+Space).
        let tray_notify_child = unsafe {
            CreateWindowExW(
                tray_notify_ex_style,
                TRAY_NOTIFY_CLASS,
                w!(""),
                WS_CHILD,
                0,
                0,
                0,
                0,
                Some(proxy_hwnd),
                None,
                Some(hinstance.into()),
                None,
            )
        };
        let tray_notify_hwnd = tray_notify_child
            .as_ref()
            .ok()
            .copied()
            .filter(|h| !h.is_invalid());
        let has_tray_notify_child = tray_notify_hwnd.is_some();
        if let Err(ref err) = tray_notify_child {
            debug!(error = %err, "Failed to create hidden TrayNotifyWnd child inside proxy Shell_TrayWnd");
        }

        // Keep hidden (no SWP_SHOWWINDOW) while placing above explorer.exe's Shell_TrayWnd in Z-order
        // so shell32.dll's FindWindowW("Shell_TrayWnd", NULL) hits our proxy window first.
        unsafe {
            let _ = SetWindowPos(
                proxy_hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }

        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        TASKBAR_CREATED_MSG.store(taskbar_created_msg, Ordering::Relaxed);

        // UIPI whitelist (mandatory for uiAccess="true" / ZBID_UIACCESS builds).
        allow_uipi_message(proxy_hwnd, WM_COPYDATA, "WM_COPYDATA");
        allow_uipi_message(proxy_hwnd, taskbar_created_msg, "TaskbarCreated");
        allow_uipi_message(proxy_hwnd, WM_APPCOMMAND, "WM_APPCOMMAND");
        allow_uipi_message(proxy_hwnd, WM_COMMAND, "WM_COMMAND");
        allow_uipi_message(proxy_hwnd, WM_TOUCHPAD_GESTURE, "WM_TOUCHPAD_GESTURE");

        let device_map = build_dos_device_map();
        let reg_entries = read_notify_icon_settings_registry();
        let inner = Rc::new(RefCell::new(HostInnerState {
            coordinator_hwnd,
            render_ctx,
            registry: TrayIconRegistry::new(),
            pid_meta_cache: HashMap::new(),
            device_map,
            reg_entries,
            monitor_rects: Vec::new(),
            overflow_tile_rects: HashMap::new(),
            last_clicked: None,
            taskbar_created_msg,
            reprobe_sent_hwnds: HashSet::new(),
            notify_posted: false,
        }));

        let raw_ptr = Rc::into_raw(Rc::clone(&inner));
        unsafe {
            SetWindowLongPtrW(proxy_hwnd, GWLP_USERDATA, raw_ptr as isize);
        }
        register_proxy_tray_hwnd(proxy_hwnd, taskbar_created_msg);

        let found_hwnd = unsafe { FindWindowW(SHELL_TRAY_CLASS, PCWSTR::null()) }
            .ok()
            .map_or(0, |h| h.0 as isize);
        info!(
            proxy_hwnd = format_args!("0x{:X}", proxy_hwnd.0 as isize),
            explorer_hwnd = format_args!("0x{explorer_raw:X}"),
            find_window_match = (found_hwnd == proxy_hwnd.0 as isize),
            find_window_hwnd = format_args!("0x{found_hwnd:X}"),
            has_tray_notify_child,
            notify_settings = inner.borrow().reg_entries.len(),
            "Initialized native TrayIconHost proxy Shell_TrayWnd"
        );

        Ok(Self {
            proxy_hwnd,
            tray_notify_hwnd,
            last_synced_bounds: Cell::new(None),
            taskbar_created_msg,
            inner,
        })
    }

    pub fn proxy_hwnd(&self) -> HWND {
        self.proxy_hwnd
    }

    pub fn proxy_rect(&self) -> Option<RectPx> {
        if self.proxy_hwnd.is_invalid() || !unsafe { IsWindow(Some(self.proxy_hwnd)).as_bool() } {
            return None;
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(self.proxy_hwnd, &mut r).is_ok() } {
            Some(RectPx::from(r))
        } else {
            None
        }
    }

    /// Positions the hidden proxy `Shell_TrayWnd` across the primary monitor's taskbar strip and
    /// its hidden `TrayNotifyWnd` child in client coordinates aligned horizontally to
    /// `right_segment_rect` (or the rightmost 300px when absent), strictly without `SWP_SHOWWINDOW`.
    pub fn sync_proxy_bounds(
        &self,
        primary_bar_rect: RectPx,
        right_segment_rect: Option<RectPx>,
    ) {
        if self.proxy_hwnd.is_invalid() || !unsafe { IsWindow(Some(self.proxy_hwnd)).as_bool() } {
            return;
        }
        let (proxy_rect, tray_notify_rect) = compute_proxy_and_tray_notify_rects(
            primary_bar_rect,
            primary_bar_rect.top,
            right_segment_rect,
        );
        if self.last_synced_bounds.get() == Some((proxy_rect, tray_notify_rect))
            && self.proxy_rect() == Some(proxy_rect)
        {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                self.proxy_hwnd,
                None,
                proxy_rect.left,
                proxy_rect.top,
                proxy_rect.width(),
                proxy_rect.height(),
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
            if let Some(child) = self.tray_notify_hwnd {
                if !child.is_invalid() && IsWindow(Some(child)).as_bool() {
                    let _ = SetWindowPos(
                        child,
                        None,
                        tray_notify_rect.left,
                        tray_notify_rect.top,
                        tray_notify_rect.width(),
                        tray_notify_rect.height(),
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
            }
        }
        self.last_synced_bounds
            .set(Some((proxy_rect, tray_notify_rect)));
        debug!(
            proxy_hwnd = format_args!("0x{:X}", self.proxy_hwnd.0 as isize),
            ?proxy_rect,
            ?tray_notify_rect,
            "Synced hidden proxy Shell_TrayWnd and TrayNotifyWnd bounds"
        );
    }

    pub fn taskbar_created_msg(&self) -> u32 {
        self.taskbar_created_msg
    }

    pub fn clear_notify_posted(&self) {
        self.inner.borrow_mut().notify_posted = false;
    }

    pub fn reload_notify_icon_settings(&self) {
        let entries = read_notify_icon_settings_registry();
        let mut st = self.inner.borrow_mut();
        st.reg_entries = entries;
        debug!(
            count = st.reg_entries.len(),
            "Reloaded NotifyIconSettings cache for TrayIconHost"
        );
    }

    pub fn prune_dead_icons(&self) -> bool {
        let removed = self.inner.borrow_mut().registry.prune_where(|hwnd_raw| {
            let hwnd = HWND(hwnd_raw as *mut _);
            !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() }
        });
        if removed > 0 {
            debug!(removed, "Pruned dead tray icons from TrayIconHost");
            true
        } else {
            false
        }
    }

    pub fn has_any_hwnd(&self, hwnds: &[isize]) -> bool {
        let st = self.inner.borrow();
        hwnds.iter().any(|&h| h != 0 && st.registry.has_hwnd(h))
    }

    pub fn prune_dead_icons_if_any(&self, destroyed_hwnds: &[isize]) -> bool {
        if self.has_any_hwnd(destroyed_hwnds) {
            self.prune_dead_icons()
        } else {
            false
        }
    }

    pub fn partition_icons(
        &self,
        show_pinned_icons: bool,
        any_right_segment_shows_pinned: bool,
        max_pinned_icons: usize,
        ignore_patterns: &[String],
    ) -> (Vec<HostedTrayIcon>, Vec<HostedTrayIcon>) {
        let st = self.inner.borrow();
        let ordered = st.registry.ordered_icons();
        partition_host_icons(
            &ordered,
            &st.reg_entries,
            &st.device_map,
            show_pinned_icons,
            any_right_segment_shows_pinned,
            max_pinned_icons,
            ignore_patterns,
        )
    }

    pub fn set_monitor_right_segment_rects(&self, rects: Vec<MonitorRightSegmentRects>) {
        self.inner.borrow_mut().monitor_rects = rects;
    }

    pub fn set_overflow_tile_rects(&self, rects: HashMap<TrayIconKey, RectPx>) {
        self.inner.borrow_mut().overflow_tile_rects = rects;
    }

    pub fn clear_overflow_tile_rects(&self) {
        self.inner.borrow_mut().overflow_tile_rects.clear();
    }

    pub fn all_icons(&self) -> Vec<HostedTrayIcon> {
        self.inner.borrow().registry.ordered_icons()
    }

    pub fn all_non_hidden_icons(&self) -> Vec<HostedTrayIcon> {
        self.inner
            .borrow()
            .registry
            .ordered_icons()
            .into_iter()
            .filter(|i| !i.is_hidden())
            .collect()
    }

    pub fn device_map(&self) -> Vec<(String, String)> {
        self.inner.borrow().device_map.clone()
    }

    pub fn icon_exe_and_name(&self, key: TrayIconKey) -> Option<(Option<String>, String)> {
        let st = self.inner.borrow();
        let icon = st.registry.get(&key)?;
        Some((icon.exe_path.clone(), icon.display_name().to_string()))
    }

    pub fn icon_lookup_info(&self, key: TrayIconKey) -> Option<(String, String, Option<String>)> {
        let st = self.inner.borrow();
        let icon = st.registry.get(&key)?;
        Some((
            icon.display_name().to_string(),
            icon.tooltip.clone(),
            icon.exe_path.clone(),
        ))
    }

    /// Refreshes `explorer_tray_hwnd` and re-lifts `proxy_hwnd` after a real `explorer.exe` restart.
    /// Returns `true` when Explorer created a new `Shell_TrayWnd` handle.
    pub fn on_explorer_restarted(&self) -> bool {
        let prev_raw = EXPLORER_TRAY_HWND.load(Ordering::SeqCst);
        let new_hwnd = find_explorer_shell_tray_wnd();
        let new_raw = new_hwnd.map_or(0, |h| h.0 as isize);
        EXPLORER_TRAY_HWND.store(new_raw, Ordering::SeqCst);

        if !self.proxy_hwnd.is_invalid() && unsafe { IsWindow(Some(self.proxy_hwnd)).as_bool() } {
            unsafe {
                let _ = SetWindowPos(
                    self.proxy_hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        self.inner.borrow_mut().reprobe_sent_hwnds.clear();
        let _ = self.prune_dead_icons();
        self.reload_notify_icon_settings();
        let changed = new_raw != 0 && new_raw != prev_raw;
        info!(
            prev_explorer = format_args!("0x{prev_raw:X}"),
            new_explorer = format_args!("0x{new_raw:X}"),
            changed,
            "Refreshed TrayIconHost after Explorer restart"
        );
        changed
    }

    /// Dispatches a direct `PostMessageW` click to the owning window of `key`.
    pub fn dispatch_click(
        &self,
        key: TrayIconKey,
        kind: TrayClickKind,
        click_x: i32,
        click_y: i32,
        icon_rect: Option<RectPx>,
        origin: TrayClickOrigin,
    ) -> HostClickOutcome {
        let (hwnd_raw, uid, version, callback_msg, pid, tip) = {
            let mut st = self.inner.borrow_mut();
            let Some(icon) = st.registry.get(&key) else {
                return HostClickOutcome::IconMissing;
            };
            let info = (
                icon.hwnd_raw,
                icon.uid,
                icon.version,
                icon.callback_message,
                icon.pid,
                icon.display_name().to_string(),
            );
            if let Some(rect) = icon_rect {
                st.last_clicked = Some((key, rect, Instant::now()));
            }
            info
        };

        let hwnd = HWND(hwnd_raw as *mut _);
        if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            let _ = self.inner.borrow_mut().registry.remove_key(&key);
            let _ = self.prune_dead_icons();
            return HostClickOutcome::IconDead;
        }
        if callback_msg == 0 {
            debug!(
                hwnd = format_args!("0x{hwnd_raw:X}"),
                uid,
                name = %tip,
                "Hosted tray icon has callback_message == 0; skipping PostMessageW"
            );
            return HostClickOutcome::NoCallbackMessage;
        }

        let target_pid = if pid != 0 {
            pid
        } else {
            window_process_id(hwnd)
        };
        if should_transfer_foreground_on_tray_click(origin, kind, version) {
            grant_foreground_for_tray_icon(hwnd, target_pid);
        } else if target_pid != 0 {
            let _ = unsafe { AllowSetForegroundWindow(target_pid) };
        }

        let messages = build_tray_click_messages(uid, version, click_x, click_y, kind);
        for m in messages {
            let res = unsafe {
                PostMessageW(Some(hwnd), callback_msg, WPARAM(m.wparam), LPARAM(m.lparam))
            };
            match res {
                Ok(()) => debug!(
                    name = %tip,
                    ?kind,
                    hwnd = format_args!("0x{hwnd_raw:X}"),
                    uid,
                    version,
                    cb_msg = format_args!("0x{callback_msg:X}"),
                    msg = format_args!("0x{:X}", m.msg),
                    wparam = format_args!("0x{:X}", m.wparam),
                    lparam = format_args!("0x{:X}", m.lparam),
                    click = ?(click_x, click_y),
                    "PostMessageW tray click OK"
                ),
                Err(err) => {
                    let gle = unsafe { GetLastError().0 };
                    let invalid_hwnd = err.code() == ERROR_INVALID_WINDOW_HANDLE.to_hresult()
                        || gle == ERROR_INVALID_WINDOW_HANDLE.0
                        || !unsafe { IsWindow(Some(hwnd)).as_bool() };
                    warn!(
                        name = %tip,
                        ?kind,
                        hwnd = format_args!("0x{hwnd_raw:X}"),
                        uid,
                        version,
                        cb_msg = format_args!("0x{callback_msg:X}"),
                        msg = format_args!("0x{:X}", m.msg),
                        error = %err,
                        get_last_error = gle,
                        invalid_hwnd,
                        "PostMessageW tray click failed"
                    );
                    if invalid_hwnd {
                        let _ = self.inner.borrow_mut().registry.remove_key(&key);
                        let _ = self.prune_dead_icons();
                        return HostClickOutcome::IconDead;
                    }
                }
            }
        }
        HostClickOutcome::Sent
    }
}

impl Drop for TrayIconHost {
    fn drop(&mut self) {
        let had_proxy = destroy_proxy_tray_hwnd_if_registered();
        if had_proxy {
            let notified = broadcast_taskbar_created(self.taskbar_created_msg);
            info!(
                hwnd_message_notified = notified,
                "Destroyed proxy Shell_TrayWnd and broadcast TaskbarCreated to restore Explorer tray"
            );
        }
    }
}

/// Diagnostic CLI probe (`--dump-tray-host`): temporarily spawns a `TrayIconHost`, broadcasts
/// `TaskbarCreated` once, collects responses for 600ms, prints a report, and restores Explorer.
pub fn dump_tray_host_report() -> String {
    let mut out = String::new();
    let render_ctx = match RenderContext::new() {
        Ok(ctx) => Rc::new(ctx),
        Err(err) => {
            let _ = writeln!(out, "RenderContext::new failed: {err}");
            return out;
        }
    };
    let host = match TrayIconHost::new(HWND::default(), render_ctx) {
        Ok(h) => h,
        Err(err) => {
            let _ = writeln!(out, "TrayIconHost::new failed: {err}");
            return out;
        }
    };

    let explorer_raw = EXPLORER_TRAY_HWND.load(Ordering::SeqCst);
    let found_raw = unsafe { FindWindowW(SHELL_TRAY_CLASS, PCWSTR::null()) }
        .ok()
        .map_or(0, |h| h.0 as isize);
    let _ = writeln!(out, "AuraBar TrayIconHost Diagnostic Report");
    let _ = writeln!(out, "  proxy_hwnd      : 0x{:X}", host.proxy_hwnd().0 as isize);
    let _ = writeln!(out, "  explorer_hwnd   : 0x{explorer_raw:X}");
    let _ = writeln!(
        out,
        "  FindWindowW hit : 0x{found_raw:X} (matches_proxy={})",
        found_raw == host.proxy_hwnd().0 as isize
    );

    let msg_count = broadcast_taskbar_created(host.taskbar_created_msg());
    let _ = writeln!(out, "  HWND_MESSAGE notified: {msg_count}");

    let deadline = Instant::now() + Duration::from_millis(600);
    let mut msg = MSG::default();
    while Instant::now() < deadline {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let _ = host.prune_dead_icons();
    let st = host.inner.borrow();
    let icons = st.registry.ordered_icons();
    let _ = writeln!(
        out,
        "  NotifyIconSettings entries: {}\n  Intercepted icons: {}",
        st.reg_entries.len(),
        icons.len()
    );
    for (idx, icon) in icons.iter().enumerate() {
        let promoted = resolve_host_icon_promotion(icon, &st.reg_entries, &st.device_map);
        let _ = writeln!(
            out,
            "  [{idx}] name={:?} tip={:?} hwnd=0x{:X} uid={} guid={} pid={} ver={} cb=0x{:X} hidden={} icon={} promoted={:?} exe={}",
            icon.display_name(),
            icon.tooltip,
            icon.hwnd_raw,
            icon.uid,
            icon.guid_string.as_deref().unwrap_or("-"),
            icon.pid,
            icon.version,
            icon.callback_message,
            icon.is_hidden(),
            icon.icon.as_ref().map_or("none".to_string(), |i| format!("{}x{}", i.width, i.height)),
            promoted,
            icon.exe_path.as_deref().unwrap_or("-"),
        );
    }
    drop(st);
    drop(host);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_u32(buf: &mut [u8], offset: usize, val: u32) {
        buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
    }

    fn put_utf16(buf: &mut [u8], offset: usize, text: &str) {
        for (i, unit) in text.encode_utf16().enumerate() {
            let pos = offset + i * 2;
            if pos + 2 <= buf.len() {
                buf[pos..pos + 2].copy_from_slice(&unit.to_le_bytes());
            }
        }
    }

    fn put_guid(buf: &mut [u8], offset: usize, g: &GUID) {
        buf[offset..offset + 4].copy_from_slice(&g.data1.to_le_bytes());
        buf[offset + 4..offset + 6].copy_from_slice(&g.data2.to_le_bytes());
        buf[offset + 6..offset + 8].copy_from_slice(&g.data3.to_le_bytes());
        buf[offset + 8..offset + 16].copy_from_slice(&g.data4);
    }

    fn mock_reg_entry(
        exe: &str,
        guid: Option<&str>,
        uid: Option<u32>,
        tooltip: &str,
        promoted: Option<bool>,
    ) -> NotifyIconRegEntry {
        NotifyIconRegEntry {
            subkey: "test".to_string(),
            executable_path: exe.to_string(),
            resolved_exe_path: exe.to_string(),
            initial_tooltip: tooltip.to_string(),
            icon_guid: guid.map(|s| s.to_ascii_uppercase()),
            uid,
            is_promoted: promoted,
            publisher: None,
            icon_snapshot: None,
        }
    }

    fn mock_meta(pid: u32, exe: &str, fallback: &str) -> ProcessMeta {
        ProcessMeta {
            pid,
            exe_path: Some(exe.to_string()),
            norm_exe_path: exe.replace('/', "\\").to_lowercase(),
            fallback_name: fallback.to_string(),
        }
    }

    #[test]
    fn parse_shell_tray_data_v1_v2_v3_v4_and_invalid_buffers() {
        // Too short and invalid signature rejected cleanly.
        assert!(parse_shell_tray_data(&[]).is_none());
        assert!(parse_shell_tray_data(&[0u8; 31]).is_none());
        let mut bad_sig = vec![0u8; 160];
        put_u32(&mut bad_sig, 0, 0xDEAD_BEEF);
        assert!(parse_shell_tray_data(&bad_sig).is_none());

        // V1 (cbSize = 152, 64-wchar tip).
        let mut v1 = vec![0u8; 8 + 152];
        put_u32(&mut v1, 0, SHELLTRAYDATA_SIGNATURE);
        put_u32(&mut v1, 4, NIM_ADD);
        put_u32(&mut v1, 8, 152);
        put_u32(&mut v1, 12, 0x8001_0020); // high bit set -> sign-extend
        put_u32(&mut v1, 16, 7);
        put_u32(&mut v1, 20, NIF_MESSAGE | NIF_ICON | NIF_TIP);
        put_u32(&mut v1, 24, 0x8500);
        put_u32(&mut v1, 28, 0xFFFF_0011);
        put_utf16(&mut v1, 32, "LegacyApp");
        let p1 = parse_shell_tray_data(&v1).expect("parse v1");
        assert_eq!(p1.message, NIM_ADD);
        assert_eq!(p1.cb_size, 152);
        assert_eq!(p1.hwnd_raw, 0x8001_0020u32 as i32 as isize);
        assert_eq!(p1.hicon_raw, 0xFFFF_0011u32 as i32 as isize);
        assert_eq!(p1.uid, 7);
        assert_eq!(p1.callback_message, 0x8500);
        assert_eq!(p1.tip.as_deref(), Some("LegacyApp"));
        assert!(p1.guid.is_none());

        // V4 (cbSize = 976) with state, version, GUID, and balloon icon.
        let sample_guid = GUID::from_values(
            0x1234_5678,
            0x9ABC,
            0xDEF0,
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
        );
        let mut v4 = vec![0u8; 8 + 976];
        put_u32(&mut v4, 0, SHELLTRAYDATA_SIGNATURE);
        put_u32(&mut v4, 4, NIM_MODIFY);
        put_u32(&mut v4, 8, 976);
        put_u32(&mut v4, 12, 0x0002_0040);
        put_u32(&mut v4, 16, 42);
        put_u32(&mut v4, 20, NIF_TIP | NIF_STATE | NIF_GUID | NIF_SHOWTIP);
        put_utf16(&mut v4, 8 + 24, "Steam Client");
        put_u32(&mut v4, 8 + 280, NIS_HIDDEN);
        put_u32(&mut v4, 8 + 284, NIS_HIDDEN);
        put_u32(&mut v4, 8 + 800, NOTIFYICON_VERSION_4);
        put_guid(&mut v4, 8 + 936, &sample_guid);
        put_u32(&mut v4, 8 + 952, 0x0000_BEEF);
        let p4 = parse_shell_tray_data(&v4).expect("parse v4");
        assert_eq!(p4.tip.as_deref(), Some("Steam Client"));
        assert_eq!(p4.state, NIS_HIDDEN);
        assert_eq!(p4.state_mask, NIS_HIDDEN);
        assert_eq!(p4.version_or_timeout, NOTIFYICON_VERSION_4);
        assert_eq!(p4.guid, Some(sample_guid));
        assert_eq!(p4.hballoon_icon_raw, 0xBEEF);

        // Unflagged garbage in guidItem must be ignored.
        put_u32(&mut v4, 20, NIF_TIP);
        let p_no_guid = parse_shell_tray_data(&v4).expect("parse without NIF_GUID");
        assert!(p_no_guid.guid.is_none());

        // V4 32-bit wire (cbSize = 956): hBalloonIcon ends at byte 956 (offset 952..956).
        let mut v4_956 = vec![0u8; 8 + 956];
        put_u32(&mut v4_956, 0, SHELLTRAYDATA_SIGNATURE);
        put_u32(&mut v4_956, 4, NIM_ADD);
        put_u32(&mut v4_956, 8, 956);
        put_u32(&mut v4_956, 12, 0x0001_0414);
        put_u32(&mut v4_956, 16, 501);
        put_u32(&mut v4_956, 20, NIF_MESSAGE | NIF_TIP | NIF_GUID);
        put_u32(&mut v4_956, 24, 0x8123);
        put_utf16(&mut v4_956, 8 + 24, "NVIDIA");
        put_guid(&mut v4_956, 8 + 936, &sample_guid);
        put_u32(&mut v4_956, 8 + 952, 0x0000_CAFE);
        let p4_956 = parse_shell_tray_data(&v4_956).expect("parse v4 956");
        assert_eq!(p4_956.cb_size, 956);
        assert_eq!(p4_956.tip.as_deref(), Some("NVIDIA"));
        assert_eq!(p4_956.callback_message, 0x8123);
        assert_eq!(p4_956.guid, Some(sample_guid));
        assert_eq!(p4_956.hballoon_icon_raw, 0xCAFE);

        // Truncated V2 buffer claiming cbSize = 952 must never panic or read out of bounds.
        let mut trunc = vec![0u8; 8 + 60];
        put_u32(&mut trunc, 0, SHELLTRAYDATA_SIGNATURE);
        put_u32(&mut trunc, 4, NIM_ADD);
        put_u32(&mut trunc, 8, 952);
        put_u32(&mut trunc, 20, NIF_TIP | NIF_GUID);
        put_utf16(&mut trunc, 8 + 24, "Clip");
        let pt = parse_shell_tray_data(&trunc).expect("parse truncated safely");
        assert_eq!(pt.tip.as_deref(), Some("Clip"));
        assert!(pt.guid.is_none());
    }

    #[test]
    fn parse_tray_icon_position_and_encode_negative_coords() {
        let g = GUID::from_values(1, 2, 3, [4, 5, 6, 7, 8, 9, 10, 11]);
        // 32-byte layout.
        let mut raw32 = vec![0u8; 32];
        put_u32(&mut raw32, 0, SHELLTRAYDATA_SIGNATURE);
        put_u32(&mut raw32, 4, 1);
        put_u32(&mut raw32, 8, 0x0011_2233);
        put_u32(&mut raw32, 12, 99);
        put_guid(&mut raw32, 16, &g);
        let pos32 = parse_tray_icon_position(&raw32).expect("parse 32-byte position");
        assert_eq!(pos32.subcmd, 1);
        assert_eq!(pos32.hwnd_raw, 0x0011_2233);
        assert_eq!(pos32.uid, 99);
        assert_eq!(pos32.guid, Some(g));

        // 36-byte Windows 11 x64 dump (subcmd=1 and 2, 4-byte zero pad at [8..12],
        // hwnd=0x10414=66580, uid=501=0x1F5, guid at [20..36]).
        for subcmd in [1u32, 2u32] {
            let mut raw36 = vec![0u8; 36];
            put_u32(&mut raw36, 0, SHELLTRAYDATA_SIGNATURE);
            put_u32(&mut raw36, 4, subcmd);
            put_u32(&mut raw36, 8, 0);
            put_u32(&mut raw36, 12, 0x0001_0414);
            put_u32(&mut raw36, 16, 501);
            put_guid(&mut raw36, 20, &g);
            let pos36 = parse_tray_icon_position(&raw36).expect("parse 36-byte Win11 x64 dump");
            assert_eq!(pos36.subcmd, subcmd);
            assert_eq!(pos36.hwnd_raw, 0x0001_0414);
            assert_eq!(pos36.uid, 501);
            assert_eq!(pos36.guid, Some(g));
        }

        // Invalid signature / subcmd / short / 34-byte buffer rejected.
        assert!(parse_tray_icon_position(&raw32[..20]).is_none());
        let raw34 = vec![0u8; 34];
        assert!(parse_tray_icon_position(&raw34).is_none());
        let mut bad_sub = raw32.clone();
        put_u32(&mut bad_sub, 4, 9);
        assert!(parse_tray_icon_position(&bad_sub).is_none());
        let mut bad_sig = raw32.clone();
        put_u32(&mut bad_sig, 0, 0);
        assert!(parse_tray_icon_position(&bad_sig).is_none());

        // Negative secondary monitor coordinates round-trip cleanly via signed i16.
        let rect = RectPx::new(-1920, -200, -1888, -168);
        let lr1 = encode_tray_icon_position_result(rect, 1).0 as u32;
        assert_eq!((lr1 & 0xFFFF) as u16 as i16 as i32, -1920);
        assert_eq!((lr1 >> 16) as u16 as i16 as i32, -200);
        let lr2 = encode_tray_icon_position_result(rect, 2).0 as u32;
        assert_eq!((lr2 & 0xFFFF) as u16 as i16 as i32, -1888);
        assert_eq!((lr2 >> 16) as u16 as i16 as i32, -168);
    }

    #[test]
    fn registry_deduplicates_by_guid_and_hwnd_uid_hides_and_prunes() {
        let mut reg = TrayIconRegistry::new();
        let intel_guid = GUID::from_values(0xAABBCCDD, 1, 2, [0, 1, 2, 3, 4, 5, 6, 7]);

        let add1 = ParsedShellTrayData {
            message: NIM_ADD,
            cb_size: 952,
            hwnd_raw: 0x100,
            uid: 1,
            flags: NIF_MESSAGE | NIF_TIP | NIF_GUID,
            callback_message: 0x8001,
            hicon_raw: 0,
            tip: Some("Intel Graphics".to_string()),
            state: 0,
            state_mask: 0,
            info_text: None,
            version_or_timeout: 0,
            info_title: None,
            info_flags: 0,
            guid: Some(intel_guid),
            hballoon_icon_raw: 0,
        };
        let (changed, k1) = reg.apply_parsed(&add1, None, |_| mock_meta(10, "C:\\Intel.exe", "Intel"));
        assert!(changed);
        assert_eq!(reg.len(), 1);

        // Recreated HWND after TaskbarCreated with the SAME GUID must deduplicate in place.
        let mut add2 = add1.clone();
        add2.hwnd_raw = 0x200;
        add2.uid = 2;
        let (_, k2) = reg.apply_parsed(&add2, None, |_| mock_meta(10, "C:\\Intel.exe", "Intel"));
        assert_eq!(k1, k2);
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.get(&k2.unwrap()).unwrap().hwnd_raw, 0x200);

        // Zero-GUID icons deduplicate by (hwnd, uid).
        let legacy_a = ParsedShellTrayData {
            message: NIM_ADD,
            cb_size: 936,
            hwnd_raw: 0x300,
            uid: 1,
            flags: NIF_MESSAGE | NIF_TIP,
            callback_message: 0x8002,
            hicon_raw: 0,
            tip: Some("App A".to_string()),
            state: 0,
            state_mask: 0,
            info_text: None,
            version_or_timeout: 0,
            info_title: None,
            info_flags: 0,
            guid: None,
            hballoon_icon_raw: 0,
        };
        let mut legacy_b = legacy_a.clone();
        legacy_b.uid = 2;
        reg.apply_parsed(&legacy_a, None, |_| mock_meta(20, "C:\\A.exe", "A"));
        reg.apply_parsed(&legacy_b, None, |_| mock_meta(20, "C:\\A.exe", "A"));
        assert_eq!(reg.len(), 3);

        // Hide via NIF_STATE + NIS_HIDDEN stays in registry.
        let hide_b = ParsedShellTrayData {
            message: NIM_MODIFY,
            flags: NIF_STATE,
            state: NIS_HIDDEN,
            state_mask: NIS_HIDDEN,
            ..legacy_b.clone()
        };
        reg.apply_parsed(&hide_b, None, |_| mock_meta(20, "C:\\A.exe", "A"));
        assert_eq!(reg.len(), 3);
        let key_b = TrayIconKey::HwndUid { hwnd_raw: 0x300, uid: 2 };
        assert!(reg.get(&key_b).unwrap().is_hidden());

        // Set version 4.
        let set_ver = ParsedShellTrayData {
            message: NIM_SETVERSION,
            version_or_timeout: NOTIFYICON_VERSION_4,
            ..legacy_a.clone()
        };
        reg.apply_parsed(&set_ver, None, |_| mock_meta(20, "C:\\A.exe", "A"));
        let key_a = TrayIconKey::HwndUid { hwnd_raw: 0x300, uid: 1 };
        assert_eq!(reg.get(&key_a).unwrap().version, NOTIFYICON_VERSION_4);

        // Prune dead HWND 0x300 removes both legacy entries and keeps Intel.
        let pruned = reg.prune_where(|h| h == 0x200);
        assert_eq!(pruned, 2);
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn click_message_sequences_for_legacy_v3_and_v4() {
        // Legacy v0.
        let left_v0 = build_tray_click_messages(7, 0, 100, 200, TrayClickKind::Left);
        assert_eq!(
            left_v0,
            vec![
                TrayCallbackMessage { msg: WM_LBUTTONDOWN, wparam: 7, lparam: WM_LBUTTONDOWN as isize },
                TrayCallbackMessage { msg: WM_LBUTTONUP, wparam: 7, lparam: WM_LBUTTONUP as isize },
            ]
        );
        let dbl_v0 = build_tray_click_messages(7, 0, 100, 200, TrayClickKind::DoubleLeft);
        assert_eq!(dbl_v0.len(), 1);
        assert_eq!(dbl_v0[0].msg, WM_LBUTTONDBLCLK);

        let mid_v0 = build_tray_click_messages(7, 0, 100, 200, TrayClickKind::Middle);
        assert_eq!(mid_v0.iter().map(|m| m.msg).collect::<Vec<_>>(), vec![WM_MBUTTONDOWN, WM_MBUTTONUP]);

        let right_v0 = build_tray_click_messages(7, 0, 100, 200, TrayClickKind::Right);
        assert_eq!(right_v0.iter().map(|m| m.msg).collect::<Vec<_>>(), vec![WM_RBUTTONDOWN, WM_RBUTTONUP]);

        let right_v3 = build_tray_click_messages(7, 3, 100, 200, TrayClickKind::Right);
        assert_eq!(
            right_v3.iter().map(|m| m.msg).collect::<Vec<_>>(),
            vec![WM_RBUTTONDOWN, WM_RBUTTONUP, WM_CONTEXTMENU]
        );

        // NOTIFYICON_VERSION_4 with negative secondary monitor coordinates.
        let wp_expected = pack_i16_pair_usize(-1500, 1050);
        let left_v4 = build_tray_click_messages(9, 4, -1500, 1050, TrayClickKind::Left);
        assert_eq!(
            left_v4.iter().map(|m| m.msg).collect::<Vec<_>>(),
            vec![WM_LBUTTONDOWN, WM_LBUTTONUP, NIN_SELECT]
        );
        assert_eq!(left_v4[0].wparam, wp_expected);
        assert_eq!((left_v4[0].wparam & 0xFFFF) as u16 as i16 as i32, -1500);
        assert_eq!((left_v4[0].wparam >> 16) as u16 as i16 as i32, 1050);
        assert_eq!(left_v4[2].lparam, (((9u32) << 16) | NIN_SELECT) as isize);

        let right_v4 = build_tray_click_messages(9, 4, -1500, 1050, TrayClickKind::Right);
        assert_eq!(
            right_v4.iter().map(|m| m.msg).collect::<Vec<_>>(),
            vec![WM_RBUTTONDOWN, WM_RBUTTONUP, WM_CONTEXTMENU]
        );
        assert_eq!(right_v4[2].lparam, (((9u32) << 16) | WM_CONTEXTMENU) as isize);
    }

    #[test]
    fn promotion_matching_partitioning_and_ignore_rules() {
        let dev_map = vec![("\\device\\harddiskvolume3\\".to_string(), "c:\\".to_string())];
        let mut reg = TrayIconRegistry::new();
        let guid_promoted = GUID::from_values(0x1111_2222, 0, 0, [1, 2, 3, 4, 5, 6, 7, 8]);

        // 1. Promoted by IconGuid.
        reg.apply_parsed(
            &ParsedShellTrayData {
                message: NIM_ADD,
                cb_size: 952,
                hwnd_raw: 1,
                uid: 10,
                flags: NIF_MESSAGE | NIF_TIP | NIF_GUID,
                callback_message: 0x8001,
                hicon_raw: 0,
                tip: Some("OneDrive".to_string()),
                state: 0,
                state_mask: 0,
                info_text: None,
                version_or_timeout: 0,
                info_title: None,
                info_flags: 0,
                guid: Some(guid_promoted),
                hballoon_icon_raw: 0,
            },
            None,
            |_| mock_meta(1, "C:\\Apps\\OneDrive.exe", "OneDrive"),
        );

        // 2. Promoted by NT Device Path + UID.
        reg.apply_parsed(
            &ParsedShellTrayData {
                message: NIM_ADD,
                cb_size: 936,
                hwnd_raw: 2,
                uid: 55,
                flags: NIF_MESSAGE,
                callback_message: 0x8002,
                hicon_raw: 0,
                tip: None,
                state: 0,
                state_mask: 0,
                info_text: None,
                version_or_timeout: 0,
                info_title: None,
                info_flags: 0,
                guid: None,
                hballoon_icon_raw: 0,
            },
            None,
            |_| mock_meta(2, "\\Device\\HarddiskVolume3\\Apps\\VPN.exe", "AmneziaVPN"),
        );

        // 3. Hidden icon (NIS_HIDDEN) must not appear in either bucket.
        reg.apply_parsed(
            &ParsedShellTrayData {
                message: NIM_ADD,
                cb_size: 936,
                hwnd_raw: 3,
                uid: 1,
                flags: NIF_MESSAGE | NIF_STATE | NIF_TIP,
                callback_message: 0x8003,
                hicon_raw: 0,
                tip: Some("Secret".to_string()),
                state: NIS_HIDDEN,
                state_mask: NIS_HIDDEN,
                info_text: None,
                version_or_timeout: 0,
                info_title: None,
                info_flags: 0,
                guid: None,
                hballoon_icon_raw: 0,
            },
            None,
            |_| mock_meta(3, "C:\\Apps\\Hidden.exe", "Hidden"),
        );

        // 4. Unpromoted app -> overflow.
        reg.apply_parsed(
            &ParsedShellTrayData {
                message: NIM_ADD,
                cb_size: 936,
                hwnd_raw: 4,
                uid: 1,
                flags: NIF_MESSAGE | NIF_TIP,
                callback_message: 0x8004,
                hicon_raw: 0,
                tip: Some("Steam".to_string()),
                state: 0,
                state_mask: 0,
                info_text: None,
                version_or_timeout: 0,
                info_title: None,
                info_flags: 0,
                guid: None,
                hballoon_icon_raw: 0,
            },
            None,
            |_| mock_meta(4, "C:\\Apps\\Steam.exe", "Steam"),
        );

        let settings = vec![
            mock_reg_entry(
                "C:\\Different.exe",
                Some(&format_guid_braced_upper(&guid_promoted)),
                None,
                "",
                Some(true),
            ),
            mock_reg_entry("C:\\Apps\\VPN.exe", None, Some(55), "", Some(true)),
            mock_reg_entry("C:\\Apps\\VPN.exe", None, Some(99), "", Some(false)),
            mock_reg_entry("C:\\Apps\\Steam.exe", None, None, "Steam", Some(false)),
        ];

        let ordered = reg.ordered_icons();
        // Empty tip falls back to FileDescription / fallback_name.
        assert_eq!(ordered[1].display_name(), "AmneziaVPN");

        // Normal split with max_pinned = 2.
        let (pinned, overflow) =
            partition_host_icons(&ordered, &settings, &dev_map, true, true, 2, &[]);
        assert_eq!(
            pinned.iter().map(HostedTrayIcon::display_name).collect::<Vec<_>>(),
            vec!["OneDrive", "AmneziaVPN"]
        );
        assert_eq!(
            overflow.iter().map(HostedTrayIcon::display_name).collect::<Vec<_>>(),
            vec!["Steam"]
        );

        // max_pinned = 1 -> second promoted icon spills into overflow grid (never lost).
        let (p1, o1) = partition_host_icons(&ordered, &settings, &dev_map, true, true, 1, &[]);
        assert_eq!(p1.len(), 1);
        assert_eq!(
            o1.iter().map(HostedTrayIcon::display_name).collect::<Vec<_>>(),
            vec!["AmneziaVPN", "Steam"]
        );

        // show_pinned_icons = false -> all visible icons move into overflow grid.
        let (p0, o0) = partition_host_icons(&ordered, &settings, &dev_map, false, true, 8, &[]);
        assert!(p0.is_empty());
        assert_eq!(o0.len(), 3);

        // overflow_ignore filters matching apps cleanly.
        let (_, o_ign) = partition_host_icons(
            &ordered,
            &settings,
            &dev_map,
            false,
            true,
            8,
            &["steam".to_string()],
        );
        assert_eq!(
            o_ign.iter().map(HostedTrayIcon::display_name).collect::<Vec<_>>(),
            vec!["OneDrive", "AmneziaVPN"]
        );
    }

    #[test]
    fn nim_getrect_priority_supports_display2_negative_coords_and_fallbacks() {
        let mut reg = TrayIconRegistry::new();
        let onedrive_add = ParsedShellTrayData {
            message: NIM_ADD,
            cb_size: 956,
            hwnd_raw: 0x10414,
            uid: 501,
            flags: NIF_MESSAGE | NIF_TIP,
            callback_message: 0x8055,
            hicon_raw: 0,
            tip: Some("OneDrive".to_string()),
            state: 0,
            state_mask: 0,
            info_text: None,
            version_or_timeout: NOTIFYICON_VERSION_4,
            info_title: None,
            info_flags: 0,
            guid: None,
            hballoon_icon_raw: 0,
        };
        let (_, key_opt) = reg.apply_parsed(&onedrive_add, None, |_| {
            mock_meta(100, "C:\\OneDrive.exe", "OneDrive")
        });
        let key = key_opt.expect("onedrive key");

        let pos = ParsedTrayIconPosition {
            subcmd: 2,
            hwnd_raw: 0x10414,
            uid: 501,
            guid: None,
        };
        let rect_display2_clicked = RectPx::new(-280, 1029, -252, 1069);
        let rect_grid_tile = RectPx::new(1500, 960, 1540, 1000);
        let rect_primary_pin = RectPx::new(1579, 1029, 1607, 1069);
        let rect_secondary_chevron = RectPx::new(-320, 1029, -292, 1069);
        let rect_primary_chevron = RectPx::new(1540, 1029, 1568, 1069);

        let mut primary_pins = HashMap::new();
        primary_pins.insert(key, rect_primary_pin);
        let mut secondary_pins = HashMap::new();
        secondary_pins.insert(key, rect_display2_clicked);

        let monitors = vec![
            MonitorRightSegmentRects {
                hmonitor_raw: 1,
                monitor_bounds: RectPx::new(0, 0, 1920, 1080),
                is_primary: true,
                chevron_rect: Some(rect_primary_chevron),
                pinned_rects: primary_pins,
            },
            MonitorRightSegmentRects {
                hmonitor_raw: 2,
                monitor_bounds: RectPx::new(-1920, 0, 0, 1080),
                is_primary: false,
                chevron_rect: Some(rect_secondary_chevron),
                pinned_rects: secondary_pins,
            },
        ];

        let mut tiles = HashMap::new();
        tiles.insert(key, rect_grid_tile);

        // 1. Priority 1: last_clicked within TTL returns DISPLAY2 rect (-280..-252).
        let (r, src) = resolve_tray_icon_position_rect(
            &reg,
            &pos,
            Some((key, rect_display2_clicked, true)),
            &tiles,
            &monitors,
            Some((1580, 1040)),
        )
        .expect("resolved last_clicked");
        assert_eq!(src, "last_clicked");
        assert_eq!(r, rect_display2_clicked);

        // 2. Priority 2: expired last_clicked falls back to grid_tile.
        let (r, src) = resolve_tray_icon_position_rect(
            &reg,
            &pos,
            Some((key, rect_display2_clicked, false)),
            &tiles,
            &monitors,
            Some((-260, 1040)),
        )
        .expect("resolved grid_tile");
        assert_eq!(src, "grid_tile");
        assert_eq!(r, rect_grid_tile);

        // 3. Priority 3: pinned_button prefers monitor under cursor (DISPLAY2).
        let (r, src) = resolve_tray_icon_position_rect(
            &reg,
            &pos,
            None,
            &HashMap::new(),
            &monitors,
            Some((-260, 1040)),
        )
        .expect("resolved pinned_button");
        assert_eq!(src, "pinned_button");
        assert_eq!(r, rect_display2_clicked);

        // 4. Priority 4: unknown icon falls back to chevron of monitor under cursor.
        let unknown = ParsedTrayIconPosition {
            subcmd: 1,
            hwnd_raw: 0x9999,
            uid: 1,
            guid: None,
        };
        let (r, src) = resolve_tray_icon_position_rect(
            &reg,
            &unknown,
            None,
            &HashMap::new(),
            &monitors,
            Some((-260, 1040)),
        )
        .expect("resolved chevron_fallback");
        assert_eq!(src, "chevron_fallback");
        assert_eq!(r, rect_secondary_chevron);
    }

    #[test]
    fn callback_message_never_overwritten_with_zero_on_add_or_modify() {
        let mut reg = TrayIconRegistry::new();
        let add_ok = ParsedShellTrayData {
            message: NIM_ADD,
            cb_size: 956,
            hwnd_raw: 0x10406,
            uid: 100,
            flags: NIF_MESSAGE | NIF_TIP,
            callback_message: 0x8020,
            hicon_raw: 0,
            tip: Some("Безопасность Windows".to_string()),
            state: 0,
            state_mask: 0,
            info_text: None,
            version_or_timeout: 0,
            info_title: None,
            info_flags: 0,
            guid: None,
            hballoon_icon_raw: 0,
        };
        let (_, key_opt) = reg.apply_parsed(&add_ok, None, |_| {
            mock_meta(10, "C:\\Windows\\System32\\SecurityHealthSystray.exe", "SecurityHealth")
        });
        let key = key_opt.expect("security health key");
        assert_eq!(reg.get(&key).unwrap().callback_message, 0x8020);

        // NIM_MODIFY without NIF_MESSAGE and zero callback_message preserves 0x8020.
        let mod_no_flag = ParsedShellTrayData {
            message: NIM_MODIFY,
            flags: NIF_TIP,
            callback_message: 0,
            tip: Some("Безопасность Windows - ОК".to_string()),
            ..add_ok.clone()
        };
        reg.apply_parsed(&mod_no_flag, None, |_| {
            mock_meta(10, "C:\\Windows\\System32\\SecurityHealthSystray.exe", "SecurityHealth")
        });
        assert_eq!(reg.get(&key).unwrap().callback_message, 0x8020);

        // NIM_MODIFY with NIF_MESSAGE set but callback_message == 0 still preserves 0x8020.
        let mod_zero_cb = ParsedShellTrayData {
            message: NIM_MODIFY,
            flags: NIF_MESSAGE,
            callback_message: 0,
            ..add_ok.clone()
        };
        reg.apply_parsed(&mod_zero_cb, None, |_| {
            mock_meta(10, "C:\\Windows\\System32\\SecurityHealthSystray.exe", "SecurityHealth")
        });
        assert_eq!(reg.get(&key).unwrap().callback_message, 0x8020);

        // NIM_ADD update branch with callback_message == 0 also preserves 0x8020.
        let readd_zero = ParsedShellTrayData {
            message: NIM_ADD,
            flags: NIF_MESSAGE | NIF_TIP,
            callback_message: 0,
            ..add_ok.clone()
        };
        reg.apply_parsed(&readd_zero, None, |_| {
            mock_meta(10, "C:\\Windows\\System32\\SecurityHealthSystray.exe", "SecurityHealth")
        });
        assert_eq!(reg.get(&key).unwrap().callback_message, 0x8020);

        // Non-zero NIF_MESSAGE legitimately updates callback_message.
        let mod_new = ParsedShellTrayData {
            message: NIM_MODIFY,
            flags: NIF_MESSAGE,
            callback_message: 0x8099,
            ..add_ok
        };
        reg.apply_parsed(&mod_new, None, |_| {
            mock_meta(10, "C:\\Windows\\System32\\SecurityHealthSystray.exe", "SecurityHealth")
        });
        assert_eq!(reg.get(&key).unwrap().callback_message, 0x8099);
    }

    #[test]
    fn foreground_transfer_and_supplemental_uia_dedup_rules() {
        // Pinned clicks always transfer foreground (LMB and RMB); v4 overflow LMB also does.
        assert!(should_transfer_foreground_on_tray_click(
            TrayClickOrigin::PinnedSegment,
            TrayClickKind::Left,
            0
        ));
        assert!(should_transfer_foreground_on_tray_click(
            TrayClickOrigin::PinnedSegment,
            TrayClickKind::Right,
            0
        ));
        assert!(should_transfer_foreground_on_tray_click(
            TrayClickOrigin::OverflowGrid,
            TrayClickKind::Left,
            NOTIFYICON_VERSION_4
        ));
        assert!(!should_transfer_foreground_on_tray_click(
            TrayClickOrigin::OverflowGrid,
            TrayClickKind::Left,
            0
        ));
        assert!(should_transfer_foreground_on_tray_click(
            TrayClickOrigin::OverflowGrid,
            TrayClickKind::Right,
            0
        ));

        // Supplemental UIA dedup: excludes matching exe/name and unnamed without exe,
        // keeps missing NVIDIA/Opera, and removes once added to TrayIconHost.
        let mut reg = TrayIconRegistry::new();
        reg.apply_parsed(
            &ParsedShellTrayData {
                message: NIM_ADD,
                cb_size: 956,
                hwnd_raw: 0x101,
                uid: 1,
                flags: NIF_MESSAGE | NIF_TIP,
                callback_message: 0x8001,
                hicon_raw: 0,
                tip: Some("Antigravity".to_string()),
                state: 0,
                state_mask: 0,
                info_text: None,
                version_or_timeout: 0,
                info_title: None,
                info_flags: 0,
                guid: None,
                hballoon_icon_raw: 0,
            },
            None,
            |_| mock_meta(1, "C:\\Apps\\Antigravity.exe", "Antigravity"),
        );
        let hosted = reg.ordered_icons();
        let dev_map = vec![("\\device\\harddiskvolume3\\".to_string(), "c:\\".to_string())];

        assert!(!should_include_supplemental_uia_icon(
            "Antigravity",
            Some("C:\\Apps\\Antigravity.exe"),
            false,
            &hosted,
            &dev_map
        ));
        assert!(!should_include_supplemental_uia_icon(
            "",
            None,
            true,
            &hosted,
            &dev_map
        ));
        assert!(should_include_supplemental_uia_icon(
            "Настройки NVIDIA",
            Some("C:\\Program Files\\NVIDIA Corporation\\NvContainer\\nvcontainer.exe"),
            false,
            &hosted,
            &dev_map
        ));
        assert!(should_include_supplemental_uia_icon(
            "Opera",
            Some("C:\\Users\\a\\AppData\\Local\\Programs\\Opera\\assistant\\browser_assistant.exe"),
            false,
            &hosted,
            &dev_map
        ));

        // Once Opera registers via NIM_ADD, it is excluded from supplemental UIA.
        reg.apply_parsed(
            &ParsedShellTrayData {
                message: NIM_ADD,
                cb_size: 956,
                hwnd_raw: 0x202,
                uid: 2,
                flags: NIF_MESSAGE | NIF_TIP,
                callback_message: 0x8002,
                hicon_raw: 0,
                tip: Some("Opera".to_string()),
                state: 0,
                state_mask: 0,
                info_text: None,
                version_or_timeout: 0,
                info_title: None,
                info_flags: 0,
                guid: None,
                hballoon_icon_raw: 0,
            },
            None,
            |_| mock_meta(2, "C:\\Users\\a\\AppData\\Local\\Programs\\Opera\\assistant\\browser_assistant.exe", "Opera"),
        );
        let hosted_with_opera = reg.ordered_icons();
        assert!(!should_include_supplemental_uia_icon(
            "Opera",
            Some("C:\\Users\\a\\AppData\\Local\\Programs\\Opera\\assistant\\browser_assistant.exe"),
            false,
            &hosted_with_opera,
            &dev_map
        ));
    }

    #[test]
    fn compute_proxy_and_tray_notify_rects_aligns_primary_strip_and_client_coords() {
        let primary = RectPx::new(0, 0, 1920, 1080);
        let right_seg = RectPx::new(1580, 1026, 1908, 1072);

        // With a right segment on the primary monitor: proxy spans the full bottom taskbar strip,
        // and TrayNotifyWnd sits in proxy client coordinates aligned horizontally to right_seg.
        let (proxy, notify) =
            compute_proxy_and_tray_notify_rects(primary, 1026, Some(right_seg));
        assert_eq!(proxy, RectPx::new(0, 1026, 1920, 1080));
        assert_eq!(notify, RectPx::new(1580, 0, 1908, 54));

        // Without a right segment: TrayNotifyWnd falls back to the rightmost 300px of proxy_hwnd.
        let (proxy_no_right, notify_fallback) =
            compute_proxy_and_tray_notify_rects(primary, 1026, None);
        assert_eq!(proxy_no_right, RectPx::new(0, 1026, 1920, 1080));
        assert_eq!(notify_fallback, RectPx::new(1620, 0, 1920, 54));

        // Negative virtual-desktop primary origin converts TrayNotifyWnd to client coordinates
        // relative to proxy.left (0..width) and proxy.top (0..height).
        let neg_primary = RectPx::new(-1920, -1080, 0, 0);
        let neg_right = RectPx::new(-340, -54, -12, -8);
        let (neg_proxy, neg_notify) =
            compute_proxy_and_tray_notify_rects(neg_primary, -54, Some(neg_right));
        assert_eq!(neg_proxy, RectPx::new(-1920, -54, 0, 0));
        assert_eq!(neg_notify, RectPx::new(1580, 0, 1908, 54));

        // Narrow monitor (< 300px) clamps fallback width to proxy width without underflow.
        let narrow = RectPx::new(0, 0, 240, 480);
        let (narrow_proxy, narrow_notify) =
            compute_proxy_and_tray_notify_rects(narrow, 432, None);
        assert_eq!(narrow_proxy, RectPx::new(0, 432, 240, 480));
        assert_eq!(narrow_notify, RectPx::new(0, 0, 240, 48));
    }

    #[test]
    fn host_wnd_proc_message_forwarding_classification_covers_user_app_and_registered_ranges() {
        let taskbar_created = 0xC123;

        // WM_COPYDATA dwData == 1 (TrayNotify) and dwData == 3 (TrayPosition) are handled by host.
        assert_eq!(
            classify_host_window_message(WM_COPYDATA, Some(COPYDATA_TRAY_NOTIFY), taskbar_created),
            HostMessageAction::Host
        );
        assert_eq!(
            classify_host_window_message(
                WM_COPYDATA,
                Some(COPYDATA_TRAY_POSITION),
                taskbar_created
            ),
            HostMessageAction::Host
        );
        // Other WM_COPYDATA (e.g., SHAppBarMessage dwData == 0, 2) forward to explorer.exe.
        assert_eq!(
            classify_host_window_message(WM_COPYDATA, Some(COPYDATA_APPBAR), taskbar_created),
            HostMessageAction::ForwardToExplorer
        );
        assert_eq!(
            classify_host_window_message(WM_COPYDATA, Some(2), taskbar_created),
            HostMessageAction::ForwardToExplorer
        );

        // WM_USER..=0x7FFF and 0x8000..=0xFFFF (WM_APP + RegisterWindowMessageW) forward to explorer.
        for msg in [WM_USER, WM_TOUCHPAD_GESTURE, 0x7FFF, 0x8000, 0xBFFF, 0xC000, 0xC124, 0xFFFF] {
            assert_eq!(
                classify_host_window_message(msg, None, taskbar_created),
                HostMessageAction::ForwardToExplorer,
                "expected msg 0x{msg:X} to forward to explorer"
            );
        }
        assert_eq!(
            classify_host_window_message(WM_APPCOMMAND, None, taskbar_created),
            HostMessageAction::ForwardToExplorer
        );
        assert_eq!(
            classify_host_window_message(WM_COMMAND, None, taskbar_created),
            HostMessageAction::ForwardToExplorer
        );

        // Own TaskbarCreated, WM_CLOSE, and WM_NCDESTROY stay on TrayIconHost (never forwarded).
        assert_eq!(
            classify_host_window_message(taskbar_created, None, taskbar_created),
            HostMessageAction::Host
        );
        assert_eq!(
            classify_host_window_message(WM_CLOSE, None, taskbar_created),
            HostMessageAction::Host
        );
        assert_eq!(
            classify_host_window_message(WM_NCDESTROY, None, taskbar_created),
            HostMessageAction::Host
        );

        // Standard window lifecycle/painting messages go to DefWindowProcW.
        assert_eq!(
            classify_host_window_message(0x0001, None, taskbar_created),
            HostMessageAction::DefWindowProc
        );
    }

    #[test]
    fn proxy_and_tray_notify_ex_styles_include_transparent_and_noactivate() {
        let (proxy_ex, child_ex) = proxy_window_ex_styles();
        assert_ne!(proxy_ex.0 & WS_EX_TRANSPARENT.0, 0);
        assert_ne!(proxy_ex.0 & WS_EX_NOACTIVATE.0, 0);
        assert_ne!(proxy_ex.0 & WS_EX_TOOLWINDOW.0, 0);
        assert_ne!(child_ex.0 & WS_EX_TRANSPARENT.0, 0);
        assert_ne!(child_ex.0 & WS_EX_NOACTIVATE.0, 0);
    }

    fn mock_icon_image(seed: u8) -> Rc<IconImage> {
        Rc::new(IconImage {
            width: 2,
            height: 2,
            bgra_premultiplied: vec![seed; 16],
        })
    }

    #[test]
    fn nif_state_nis_hidden_hides_and_restores_preserving_cached_icon_and_suppresses_uia_ghost() {
        let mut reg = TrayIconRegistry::new();
        let bt_guid = GUID::from_values(
            0x7820_AE78,
            0x23E3,
            0x4229,
            [0x82, 0xC1, 0xE4, 0x1C, 0xB6, 0x7D, 0x5B, 0x9C],
        );
        let initial_img = mock_icon_image(0x42);
        let settings = vec![mock_reg_entry(
            "C:\\Windows\\System32\\bthprops.cpl",
            Some(&format_guid_braced_upper(&bt_guid)),
            None,
            "Устройства Bluetooth",
            Some(true),
        )];

        let add = ParsedShellTrayData {
            message: NIM_ADD,
            cb_size: 956,
            hwnd_raw: 0x5010,
            uid: 1,
            flags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_GUID | NIF_STATE,
            callback_message: 0x8050,
            hicon_raw: 0x1234,
            tip: Some("Устройства Bluetooth".to_string()),
            state: 0,
            state_mask: NIS_HIDDEN,
            info_text: None,
            version_or_timeout: 0,
            info_title: None,
            info_flags: 0,
            guid: Some(bt_guid),
            hballoon_icon_raw: 0,
        };
        let (changed, key_opt) = reg.apply_parsed(&add, Some(Rc::clone(&initial_img)), |_| {
            mock_meta(500, "C:\\Windows\\System32\\bthprops.cpl", "Bluetooth")
        });
        assert!(changed);
        let key = key_opt.expect("bluetooth key");
        assert!(!reg.get(&key).unwrap().is_hidden());
        assert_eq!(reg.get(&key).unwrap().icon.as_ref().unwrap().bgra_premultiplied[0], 0x42);
        let (pinned_initial, overflow_initial) =
            partition_host_icons(&reg.ordered_icons(), &settings, &[], true, true, 8, &[]);
        assert_eq!(pinned_initial.len(), 1);
        assert!(overflow_initial.is_empty());

        // Turn off Bluetooth: NIS_HIDDEN set + NIF_ICON with hIcon == 0 must preserve cached bitmap
        // and exclude the icon from both pinned and overflow lists AND suppress UIA resurrection.
        let hide = ParsedShellTrayData {
            message: NIM_MODIFY,
            flags: NIF_STATE | NIF_ICON,
            hicon_raw: 0,
            state: NIS_HIDDEN,
            state_mask: NIS_HIDDEN | NIS_SHAREDICON,
            tip: None,
            ..add.clone()
        };
        let (changed_hide, _) = reg.apply_parsed(&hide, None, |_| {
            mock_meta(500, "C:\\Windows\\System32\\bthprops.cpl", "Bluetooth")
        });
        assert!(changed_hide);
        assert!(reg.get(&key).unwrap().is_hidden());
        assert_eq!(
            reg.get(&key).unwrap().icon.as_ref().unwrap().bgra_premultiplied[0],
            0x42,
            "hiding icon with hIcon==0 must keep cached PbgraIcon"
        );
        let ordered_hidden = reg.ordered_icons();
        assert_eq!(ordered_hidden.len(), 1);
        assert!(ordered_hidden[0].is_hidden());
        let (pinned, overflow) =
            partition_host_icons(&ordered_hidden, &settings, &[], true, true, 8, &[]);
        assert!(pinned.is_empty());
        assert!(overflow.is_empty());
        assert!(
            !should_include_supplemental_uia_icon(
                "Устройства Bluetooth",
                Some("C:\\Windows\\System32\\bthprops.cpl"),
                false,
                &ordered_hidden,
                &[],
            ),
            "NIS_HIDDEN hosted icon must suppress stale UIA ghost"
        );

        // Turn Bluetooth back on: clearing NIS_HIDDEN restores visibility with the exact cached icon.
        let show = ParsedShellTrayData {
            message: NIM_MODIFY,
            flags: NIF_STATE,
            state: 0,
            state_mask: NIS_HIDDEN,
            hicon_raw: 0,
            tip: None,
            ..add
        };
        let (changed_show, _) = reg.apply_parsed(&show, None, |_| {
            mock_meta(500, "C:\\Windows\\System32\\bthprops.cpl", "Bluetooth")
        });
        assert!(changed_show);
        assert!(!reg.get(&key).unwrap().is_hidden());
        let ordered_shown = reg.ordered_icons();
        let (pinned2, overflow2) =
            partition_host_icons(&ordered_shown, &settings, &[], true, true, 8, &[]);
        assert_eq!(pinned2.len(), 1);
        assert!(overflow2.is_empty());
        assert_eq!(pinned2[0].icon.as_ref().unwrap().bgra_premultiplied[0], 0x42);
    }

    #[test]
    fn nim_modify_and_delete_match_by_nif_guid_even_with_zero_hwnd_or_changed_uid() {
        let mut reg = TrayIconRegistry::new();
        let guid = GUID::from_values(0xCAFE_BABE, 0x1111, 0x2222, [1, 2, 3, 4, 5, 6, 7, 8]);
        let add = ParsedShellTrayData {
            message: NIM_ADD,
            cb_size: 956,
            hwnd_raw: 0x7001,
            uid: 42,
            flags: NIF_MESSAGE | NIF_TIP | NIF_GUID,
            callback_message: 0x8123,
            hicon_raw: 0,
            tip: Some("Initial".to_string()),
            state: 0,
            state_mask: 0,
            info_text: None,
            version_or_timeout: 0,
            info_title: None,
            info_flags: 0,
            guid: Some(guid),
            hballoon_icon_raw: 0,
        };
        let (_, key_opt) = reg.apply_parsed(&add, None, |_| mock_meta(77, "C:\\App.exe", "App"));
        let key = key_opt.unwrap();

        // NIM_MODIFY with hwnd==0 and uid==0 matched strictly by NIF_GUID must preserve hwnd/uid.
        let mod_guid = ParsedShellTrayData {
            message: NIM_MODIFY,
            hwnd_raw: 0,
            uid: 0,
            flags: NIF_TIP | NIF_GUID | NIF_STATE,
            tip: Some("Updated via GUID".to_string()),
            state: NIS_HIDDEN,
            state_mask: NIS_HIDDEN,
            guid: Some(guid),
            ..add.clone()
        };
        let (changed, mod_key) =
            reg.apply_parsed(&mod_guid, None, |_| mock_meta(0, "", ""));
        assert!(changed);
        assert_eq!(mod_key, Some(key));
        let entry = reg.get(&key).unwrap();
        assert_eq!(entry.hwnd_raw, 0x7001);
        assert_eq!(entry.uid, 42);
        assert_eq!(entry.tooltip, "Updated via GUID");
        assert!(entry.is_hidden());

        // NIM_DELETE with hwnd==0 and different uid matched by NIF_GUID removes the icon.
        let del_guid = ParsedShellTrayData {
            message: NIM_DELETE,
            hwnd_raw: 0,
            uid: 999,
            flags: NIF_GUID,
            guid: Some(guid),
            ..add
        };
        let (deleted, del_key) =
            reg.apply_parsed(&del_guid, None, |_| mock_meta(0, "", ""));
        assert!(deleted);
        assert_eq!(del_key, Some(key));
        assert!(reg.is_empty());
    }

    #[test]
    fn nim_modify_with_zero_hicon_preserves_existing_icon_and_replaces_only_with_valid_icon() {
        let mut reg = TrayIconRegistry::new();
        let img1 = mock_icon_image(0x11);
        let img2 = mock_icon_image(0x99);
        let add = ParsedShellTrayData {
            message: NIM_ADD,
            cb_size: 956,
            hwnd_raw: 0x8001,
            uid: 7,
            flags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            callback_message: 0x8007,
            hicon_raw: 0x101,
            tip: Some("IconApp".to_string()),
            state: 0,
            state_mask: 0,
            info_text: None,
            version_or_timeout: 0,
            info_title: None,
            info_flags: 0,
            guid: None,
            hballoon_icon_raw: 0,
        };
        let (_, key_opt) = reg.apply_parsed(&add, Some(img1), |_| mock_meta(88, "C:\\I.exe", "I"));
        let key = key_opt.unwrap();
        let ver1 = reg.get(&key).unwrap().icon_version;

        // NIM_MODIFY with NIF_ICON + hIcon == 0 keeps existing image and version.
        let mod_zero = ParsedShellTrayData {
            message: NIM_MODIFY,
            flags: NIF_ICON,
            hicon_raw: 0,
            tip: None,
            ..add.clone()
        };
        let (changed_zero, _) =
            reg.apply_parsed(&mod_zero, None, |_| mock_meta(88, "C:\\I.exe", "I"));
        assert!(!changed_zero);
        assert_eq!(reg.get(&key).unwrap().icon_version, ver1);
        assert_eq!(reg.get(&key).unwrap().icon.as_ref().unwrap().bgra_premultiplied[0], 0x11);

        // NIM_ADD update branch with hIcon == 0 also preserves existing image.
        let readd_zero = ParsedShellTrayData {
            message: NIM_ADD,
            flags: NIF_ICON | NIF_TIP,
            hicon_raw: 0,
            tip: Some("IconApp2".to_string()),
            ..add.clone()
        };
        reg.apply_parsed(&readd_zero, None, |_| mock_meta(88, "C:\\I.exe", "I"));
        assert_eq!(reg.get(&key).unwrap().icon_version, ver1);
        assert_eq!(reg.get(&key).unwrap().icon.as_ref().unwrap().bgra_premultiplied[0], 0x11);

        // Valid new bitmap replaces cached icon and increments version.
        let mod_valid = ParsedShellTrayData {
            message: NIM_MODIFY,
            flags: NIF_ICON,
            hicon_raw: 0x202,
            tip: None,
            ..add
        };
        let (changed_valid, _) =
            reg.apply_parsed(&mod_valid, Some(img2), |_| mock_meta(88, "C:\\I.exe", "I"));
        assert!(changed_valid);
        assert!(reg.get(&key).unwrap().icon_version > ver1);
        assert_eq!(reg.get(&key).unwrap().icon.as_ref().unwrap().bgra_premultiplied[0], 0x99);
    }

    #[test]
    fn prune_dead_icons_removes_only_dead_nonzero_hwnds() {
        let mut reg = TrayIconRegistry::new();
        let make = |hwnd_raw: isize, uid: u32, tip: &str| ParsedShellTrayData {
            message: NIM_ADD,
            cb_size: 956,
            hwnd_raw,
            uid,
            flags: NIF_MESSAGE | NIF_TIP,
            callback_message: 0x8001,
            hicon_raw: 0,
            tip: Some(tip.to_string()),
            state: 0,
            state_mask: 0,
            info_text: None,
            version_or_timeout: 0,
            info_title: None,
            info_flags: 0,
            guid: None,
            hballoon_icon_raw: 0,
        };
        let guid_zero_hwnd = GUID::from_values(0x9999, 1, 2, [0, 1, 2, 3, 4, 5, 6, 7]);
        let mut zero_hwnd = make(0, 1, "ZeroHwnd");
        zero_hwnd.flags |= NIF_GUID;
        zero_hwnd.guid = Some(guid_zero_hwnd);

        reg.apply_parsed(&make(0x101, 1, "Alive"), None, |_| mock_meta(1, "C:\\A.exe", "A"));
        reg.apply_parsed(&make(0x202, 2, "Dead"), None, |_| mock_meta(2, "C:\\D.exe", "D"));
        reg.apply_parsed(&zero_hwnd, None, |_| mock_meta(0, "", ""));

        let pruned = reg.prune_where(|h| h == 0x101);
        assert_eq!(pruned, 1);
        assert_eq!(reg.len(), 2);
        assert!(reg.has_hwnd(0x101));
        assert!(!reg.has_hwnd(0x202));
        assert!(reg.has_hwnd(0));
    }
}
