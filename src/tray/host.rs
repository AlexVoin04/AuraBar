//! Native user-space `Shell_TrayWnd` proxy tray host (`WM_COPYDATA` + direct `PostMessageW`).
//!
//! Architecture (no DLL injection, 0% idle CPU):
//! - Finds real `explorer.exe` `Shell_TrayWnd` **before** creating AuraBar's proxy window.
//! - Creates a hidden `0×0` `WS_POPUP` proxy window with class name `"Shell_TrayWnd"` at
//!   `HWND_TOPMOST` (without `WS_VISIBLE` / `SWP_SHOWWINDOW`) so `shell32.dll`'s
//!   `FindWindowW(L"Shell_TrayWnd", NULL)` delivers `Shell_NotifyIconW` (`dwData == 1`) and
//!   `Shell_NotifyIconGetRect` (`dwData == 3`) directly to AuraBar.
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
use std::collections::HashMap;
use std::fmt::Write as _;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::core::{w, GUID, PCWSTR};
use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Storage::FileSystem::{GetLogicalDriveStringsW, QueryDosDeviceW};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Shell::NIN_SELECT;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, FindWindowW, GetWindowLongPtrW, IsWindow, PeekMessageW,
    PostMessageW, RegisterClassExW, RegisterWindowMessageW, SendMessageW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, TranslateMessage, CHANGEFILTERSTRUCT, GWLP_USERDATA, HICON,
    HWND_TOPMOST, MSG, MSGFLT_ALLOW, PM_REMOVE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    WM_APPCOMMAND, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_COPYDATA, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_NCDESTROY, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_USER, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::render::icons::{hicon_to_bgra_premultiplied_scaled, IconImage};
use crate::render::RenderContext;
use crate::taskbar::jumplist::read_exe_version_strings;
use crate::tray::overflow::{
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
const MAX_COPYDATA_BYTES: usize = 16 * 1024;
const MAX_HOST_ICON_DIM: u32 = 64;
const MAX_PID_META_CACHE: usize = 256;
const MAX_FORWARD_DEPTH: u32 = 4;
const LAST_CLICK_RECT_TTL_MS: u64 = 5_000;

static REGISTER_PROXY_CLASS: Once = Once::new();
static EXPLORER_TRAY_HWND: AtomicIsize = AtomicIsize::new(0);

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
/// - 32-byte `{ dwSignature, subcmd, hWnd, uID, guidItem }`
/// - 36-byte Windows `WINNOTIFYICONIDENTIFIER` `{ dwSignature, subcmd, cbSize (28|32|36|40), hWnd, uID, guidItem }`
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

    let has_cb_size = bytes.len() >= 36
        && matches!(read_u32_le(bytes, 8), Some(28 | 32 | 36 | 40));

    let (hwnd_raw, uid, guid_opt) = if has_cb_size {
        (
            sign_extend_u32_handle(read_u32_le(bytes, 12)?),
            read_u32_le(bytes, 16)?,
            read_guid_le(bytes, 20),
        )
    } else {
        (
            sign_extend_u32_handle(read_u32_le(bytes, 8)?),
            read_u32_le(bytes, 12)?,
            read_guid_le(bytes, 16),
        )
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
        }
        let hwnd_key = TrayIconKey::HwndUid { hwnd_raw, uid };
        if self.icons.contains_key(&hwnd_key) {
            return Some(hwnd_key);
        }
        // Fallback: if an icon was previously registered with a GUID and is now addressed by (hwnd, uid).
        self.icons
            .iter()
            .find(|(_, item)| item.hwnd_raw == hwnd_raw && item.uid == uid)
            .map(|(k, _)| *k)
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
                    let hwnd_changed = entry.hwnd_raw != parsed.hwnd_raw;
                    entry.key = target_key;
                    entry.hwnd_raw = parsed.hwnd_raw;
                    entry.uid = parsed.uid;
                    if let Some(g) = parsed.guid {
                        entry.guid = Some(g);
                        entry.guid_string = Some(format_guid_braced_upper(&g));
                    }
                    if (parsed.flags & NIF_MESSAGE) != 0 {
                        entry.callback_message = parsed.callback_message;
                    }
                    if (parsed.flags & NIF_ICON) != 0
                        && (decoded_icon.is_some() || parsed.hicon_raw == 0)
                    {
                        entry.icon = decoded_icon;
                        entry.icon_version = self.alloc_icon_ver();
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
                    if parsed.hwnd_raw != 0 && (parsed.flags & (NIF_ICON | NIF_MESSAGE)) != 0 {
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
                if entry.uid != parsed.uid && parsed.guid.is_some() {
                    entry.uid = parsed.uid;
                    changed = true;
                }
                if (parsed.flags & NIF_MESSAGE) != 0
                    && entry.callback_message != parsed.callback_message
                {
                    entry.callback_message = parsed.callback_message;
                    changed = true;
                }
                if (parsed.flags & NIF_ICON) != 0
                    && (decoded_icon.is_some() || parsed.hicon_raw == 0)
                {
                    entry.icon = decoded_icon;
                    entry.icon_version = self.alloc_icon_ver();
                    changed = true;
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
            .retain(|_, icon| icon.hwnd_raw != 0 && is_alive(icon.hwnd_raw));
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayClickKind {
    Left,
    DoubleLeft,
    Middle,
    Right,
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
    pinned_rects: HashMap<TrayIconKey, RectPx>,
    overflow_tile_rects: HashMap<TrayIconKey, RectPx>,
    chevron_rect: Option<RectPx>,
    last_clicked: Option<(TrayIconKey, RectPx, Instant)>,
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

    fn resolve_position_rect(&self, pos: &ParsedTrayIconPosition) -> Option<RectPx> {
        let icon_opt = self
            .registry
            .find_by_position(pos.hwnd_raw, pos.uid, pos.guid.as_ref());
        let key_opt = icon_opt.map(|i| i.key);

        if let (Some(key), Some((clicked_key, rect, at))) = (key_opt, &self.last_clicked) {
            if key == *clicked_key && at.elapsed() <= Duration::from_millis(LAST_CLICK_RECT_TTL_MS)
            {
                return Some(*rect);
            }
        }
        if let Some(key) = key_opt {
            if let Some(rect) = self.overflow_tile_rects.get(&key) {
                return Some(*rect);
            }
            if let Some(rect) = self.pinned_rects.get(&key) {
                return Some(*rect);
            }
        }
        self.chevron_rect
    }

    fn handle_tray_notify_copydata(&mut self, bytes: &[u8]) -> LRESULT {
        let Some(parsed) = parse_shell_tray_data(bytes) else {
            return LRESULT(0);
        };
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

        let msg_name = match parsed.message {
            NIM_ADD => "NIM_ADD",
            NIM_MODIFY => "NIM_MODIFY",
            NIM_DELETE => "NIM_DELETE",
            NIM_SETFOCUS => "NIM_SETFOCUS",
            NIM_SETVERSION => "NIM_SETVERSION",
            _ => "NIM_UNKNOWN",
        };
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
            } else {
                debug!(
                    msg = msg_name,
                    hwnd = format_args!("0x{:X}", parsed.hwnd_raw),
                    uid = parsed.uid,
                    changed,
                    "TrayIconHost WM_COPYDATA (removed)"
                );
            }
        }

        if changed {
            self.schedule_notify_coordinator();
        }
        LRESULT(1)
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

unsafe extern "system" fn host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COPYDATA => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let cds = &*(lparam.0 as *const COPYDATASTRUCT);
            match cds.dwData {
                COPYDATA_TRAY_NOTIFY => {
                    let cb = cds.cbData as usize;
                    if cds.lpData.is_null() || cb == 0 || cb > MAX_COPYDATA_BYTES {
                        return LRESULT(0);
                    }
                    let bytes = std::slice::from_raw_parts(cds.lpData.cast::<u8>(), cb);
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA)
                        as *const RefCell<HostInnerState>;
                    if let Some(cell) = ptr.as_ref() {
                        if let Ok(mut st) = cell.try_borrow_mut() {
                            return st.handle_tray_notify_copydata(bytes);
                        }
                    }
                    LRESULT(0)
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
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA)
                        as *const RefCell<HostInnerState>;
                    let rect_opt = ptr
                        .as_ref()
                        .and_then(|cell| cell.try_borrow().ok())
                        .and_then(|st| st.resolve_position_rect(&pos));
                    if let Some(rect) = rect_opt {
                        let res = encode_tray_icon_position_result(rect, pos.subcmd);
                        debug!(
                            subcmd = pos.subcmd,
                            hwnd = format_args!("0x{:X}", pos.hwnd_raw),
                            uid = pos.uid,
                            guid = ?pos.guid.as_ref().map(format_guid_braced_upper),
                            ?rect,
                            lresult = format_args!("0x{:X}", res.0),
                            "TrayIconHost NIM_GETRECT"
                        );
                        res
                    } else {
                        forward_to_explorer_tray(hwnd, WM_COPYDATA, wparam, lparam)
                    }
                }
                _ => forward_to_explorer_tray(hwnd, WM_COPYDATA, wparam, lparam),
            }
        }
        WM_APPCOMMAND | WM_COMMAND => forward_to_explorer_tray(hwnd, msg, wparam, lparam),
        WM_USER..=0x7FFF => forward_to_explorer_tray(hwnd, msg, wparam, lparam),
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
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Native `Shell_TrayWnd` proxy host owned on AuraBar's UI thread.
pub struct TrayIconHost {
    proxy_hwnd: HWND,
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
        let hinstance = unsafe { GetModuleHandleW(None)? };
        let ex_style = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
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
            pinned_rects: HashMap::new(),
            overflow_tile_rects: HashMap::new(),
            chevron_rect: None,
            last_clicked: None,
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
            notify_settings = inner.borrow().reg_entries.len(),
            "Initialized native TrayIconHost proxy Shell_TrayWnd"
        );

        Ok(Self {
            proxy_hwnd,
            taskbar_created_msg,
            inner,
        })
    }

    pub fn proxy_hwnd(&self) -> HWND {
        self.proxy_hwnd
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

    pub fn prune_dead_icons(&self) -> usize {
        let removed = self.inner.borrow_mut().registry.prune_where(|hwnd_raw| {
            let hwnd = HWND(hwnd_raw as *mut _);
            !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() }
        });
        if removed > 0 {
            debug!(removed, "Pruned dead tray icons from TrayIconHost");
        }
        removed
    }

    pub fn prune_dead_icons_if_any(&self, destroyed_hwnds: &[isize]) -> usize {
        let should_prune = {
            let st = self.inner.borrow();
            destroyed_hwnds
                .iter()
                .any(|&h| h != 0 && st.registry.has_hwnd(h))
        };
        if should_prune {
            self.prune_dead_icons()
        } else {
            0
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

    pub fn set_right_segment_rects(
        &self,
        chevron_rect: Option<RectPx>,
        pinned_rects: HashMap<TrayIconKey, RectPx>,
    ) {
        let mut st = self.inner.borrow_mut();
        st.chevron_rect = chevron_rect;
        st.pinned_rects = pinned_rects;
    }

    pub fn set_overflow_tile_rects(&self, rects: HashMap<TrayIconKey, RectPx>) {
        self.inner.borrow_mut().overflow_tile_rects = rects;
    }

    pub fn clear_overflow_tile_rects(&self) {
        self.inner.borrow_mut().overflow_tile_rects.clear();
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
        if target_pid != 0 {
            let _ = unsafe { AllowSetForegroundWindow(target_pid) };
        }
        // Only raise target window on RMB so legacy TrackPopupMenu dismisses cleanly;
        // single LMB keeps an open overflow grid focused for double-click apps (RTSS/360).
        if kind == TrayClickKind::Right {
            let _ = unsafe { SetForegroundWindow(hwnd) };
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
                        "PostMessageW tray click failed"
                    );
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

        // 36-byte WINNOTIFYICONIDENTIFIER layout (with cbSize = 28).
        let mut raw36 = vec![0u8; 36];
        put_u32(&mut raw36, 0, SHELLTRAYDATA_SIGNATURE);
        put_u32(&mut raw36, 4, 2);
        put_u32(&mut raw36, 8, 28);
        put_u32(&mut raw36, 12, 0x0044_5566);
        put_u32(&mut raw36, 16, 55);
        put_guid(&mut raw36, 20, &g);
        let pos36 = parse_tray_icon_position(&raw36).expect("parse 36-byte position");
        assert_eq!(pos36.subcmd, 2);
        assert_eq!(pos36.hwnd_raw, 0x0044_5566);
        assert_eq!(pos36.uid, 55);
        assert_eq!(pos36.guid, Some(g));

        // Invalid signature / subcmd / short buffer rejected.
        assert!(parse_tray_icon_position(&raw32[..20]).is_none());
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
}
