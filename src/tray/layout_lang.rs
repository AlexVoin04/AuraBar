//! Active keyboard layout reader, enumerator, and switcher for the last non-AuraBar foreground window.
//!
//! Handles UWP `ApplicationFrameWindow` apps by inspecting the child `CoreWindow` thread,
//! formats compact Windows 11-style uppercase tags (`РУС`, `ENG`), enumerates enabled user
//! keyboard layouts cross-checked with `HKCU\Control Panel\International\User Profile\Languages`
//! and TSF `EnumProfiles(0)`, switches strictly to already-installed enabled profiles via
//! `ITfInputProcessorProfileMgr::ActivateProfile(TF_IPPMF_FORSESSION)` + `WM_INPUTLANGCHANGEREQUEST`
//! (never calling `LoadKeyboardLayoutW` or `TF_IPPMF_ENABLEPROFILE`), and logs diagnostic warnings
//! if an unexpected `HKL` appears in the session.

use std::mem::size_of;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use tracing::{debug, warn};
use windows::core::{w, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HWND, LPARAM, WPARAM};
use windows::Win32::Globalization::{
    GetLocaleInfoEx, LCIDToLocaleName, LocaleNameToLCID, ResolveLocaleName,
    LOCALE_SABBREVLANGNAME, LOCALE_SISO639LANGNAME, LOCALE_SLOCALIZEDDISPLAYNAME,
    LOCALE_SNATIVELANGUAGENAME,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_MULTI_SZ, REG_SZ,
    REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, GetKeyboardLayoutList, HKL, VK_SPACE,
};
use windows::Win32::UI::TextServices::{
    CLSID_TF_InputProcessorProfiles, ITfInputProcessorProfileMgr, TF_INPUTPROCESSORPROFILE,
    TF_IPPMF_FORSESSION, TF_IPP_FLAG_ENABLED, TF_IPP_FLAG_SUBSTITUTEDBYINPUTPROCESSOR,
    TF_PROFILETYPE_INPUTPROCESSOR, TF_PROFILETYPE_KEYBOARDLAYOUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, IsWindow,
    PostMessageW, GUITHREADINFO, INPUTLANGCHANGE_FORWARD, WM_INPUTLANGCHANGEREQUEST,
};

use crate::win32::window_util::{
    process_image_path, resolve_indirect_string, send_win_combo, toggle_or_activate_window,
    window_class_name, window_process_id,
};
use crate::win32::{to_wide_null, wide_slice_to_string};

/// Service, desktop, taskbar/tray, popup menu, and tooltip window classes whose `HKL` must never
/// be sampled as the user's active application keyboard layout.
const IGNORED_LAYOUT_WINDOW_CLASSES: &[&str] = &[
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "TopLevelWindowForOverflowXamlIsland",
    "NotifyIconOverflowWindow",
    "Shell_InputSwitchTopLevelWindow",
    "InputSwitchWindow",
    "Shell_InputSwitchDismissOverlayWindow",
    "#32768",
    "Xaml_WindowedPopupClass",
    "tooltips_class32",
    "Progman",
    "WorkerW",
];

/// Returns `true` when `class_name` belongs to a desktop/shell/tray/popup/tooltip window or any
/// `AuraBar*` window that must be ignored when tracking foreground keyboard layout (`HKL`).
pub fn is_ignored_layout_window_class(class_name: &str) -> bool {
    let trimmed = class_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("AuraBar"))
        || IGNORED_LAYOUT_WINDOW_CLASSES
            .iter()
            .any(|&ignored| ignored.eq_ignore_ascii_case(trimmed))
}

/// Pure selector choosing between the live foreground window and the previously recorded
/// non-AuraBar user application window when querying keyboard layout (`HKL`).
pub fn select_effective_layout_hwnd_raw(
    fg_hwnd_raw: isize,
    fg_pid: u32,
    fg_class: &str,
    our_pid: u32,
    last_fg_hwnd_raw: isize,
    last_fg_valid: bool,
    last_fg_class: &str,
) -> isize {
    if fg_hwnd_raw != 0
        && fg_pid != 0
        && fg_pid != our_pid
        && !is_ignored_layout_window_class(fg_class)
    {
        return fg_hwnd_raw;
    }
    if last_fg_hwnd_raw != 0
        && last_fg_valid
        && !is_ignored_layout_window_class(last_fg_class)
    {
        return last_fg_hwnd_raw;
    }
    0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardLayoutState {
    pub hkl_raw: isize,
    pub short_code: String,
    pub full_name: String,
}

impl Default for KeyboardLayoutState {
    fn default() -> Self {
        Self {
            hkl_raw: 0,
            short_code: "ENG".to_string(),
            full_name: "Английский".to_string(),
        }
    }
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(s.len());
    for c in first.to_uppercase() {
        out.push(c);
    }
    out.push_str(chars.as_str());
    out
}

fn is_latin_or_cyrillic_alpha(c: char) -> bool {
    c.is_ascii_alphabetic() || ('\u{0400}'..='\u{04FF}').contains(&c)
}

/// Formats a Windows 11-style 3-letter uppercase indicator tag (e.g., `РУС`, `ENG`, `DEU`).
pub fn format_layout_short_code(native_lang: &str, abbrev: &str, iso639: &str) -> String {
    let native_word = native_lang
        .split(|c: char| !c.is_alphabetic())
        .find(|s| !s.is_empty())
        .unwrap_or("");
    if native_word.chars().count() >= 3
        && native_word.chars().take(3).all(is_latin_or_cyrillic_alpha)
    {
        return native_word
            .chars()
            .take(3)
            .flat_map(char::to_uppercase)
            .collect();
    }

    let trimmed_abbrev = abbrev.trim();
    if !trimmed_abbrev.is_empty() {
        return trimmed_abbrev
            .chars()
            .take(3)
            .flat_map(char::to_uppercase)
            .collect();
    }

    let trimmed_iso = iso639.trim();
    if !trimmed_iso.is_empty() {
        return trimmed_iso
            .chars()
            .take(3)
            .flat_map(char::to_uppercase)
            .collect();
    }

    "???".to_string()
}

struct ChildInputSearch {
    frame_pid: u32,
    core_hwnd: HWND,
    other_child: HWND,
}

unsafe extern "system" fn find_uwp_child_proc(child: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut ChildInputSearch);
    let child_pid = window_process_id(child);
    if child_pid != 0 && child_pid != ctx.frame_pid {
        if window_class_name(child) == "Windows.UI.Core.CoreWindow" {
            ctx.core_hwnd = child;
            return BOOL(0);
        }
        if ctx.other_child.is_invalid() {
            ctx.other_child = child;
        }
    }
    BOOL(1)
}

fn resolve_target_input_hwnd(hwnd: HWND) -> HWND {
    if hwnd.is_invalid() {
        return HWND::default();
    }
    if window_class_name(hwnd) == "ApplicationFrameWindow" {
        let mut ctx = ChildInputSearch {
            frame_pid: window_process_id(hwnd),
            core_hwnd: HWND::default(),
            other_child: HWND::default(),
        };
        let ptr = (&mut ctx as *mut ChildInputSearch) as isize;
        unsafe {
            let _ = EnumChildWindows(Some(hwnd), Some(find_uwp_child_proc), LPARAM(ptr));
        }
        if !ctx.core_hwnd.is_invalid() {
            return ctx.core_hwnd;
        }
        if !ctx.other_child.is_invalid() {
            return ctx.other_child;
        }
    }
    hwnd
}

/// Captures the top-level non-AuraBar user application HWND (BEFORE opening a popup menu
/// that would take foreground focus), falling back to `last_fg_hwnd_raw`.
pub fn capture_layout_target_hwnd_raw(last_fg_hwnd_raw: isize) -> isize {
    let our_pid = unsafe { GetCurrentProcessId() };
    let fg = unsafe { GetForegroundWindow() };
    let (fg_raw, fg_pid, fg_class) = if !fg.is_invalid() {
        (fg.0 as isize, window_process_id(fg), window_class_name(fg))
    } else {
        (0, 0, String::new())
    };

    let (last_valid, last_class) = if last_fg_hwnd_raw != 0 {
        let saved = HWND(last_fg_hwnd_raw as *mut _);
        if !saved.is_invalid()
            && unsafe { IsWindow(Some(saved)).as_bool() }
            && window_process_id(saved) != our_pid
        {
            (true, window_class_name(saved))
        } else {
            (false, String::new())
        }
    } else {
        (false, String::new())
    };

    select_effective_layout_hwnd_raw(
        fg_raw,
        fg_pid,
        &fg_class,
        our_pid,
        last_fg_hwnd_raw,
        last_valid,
        &last_class,
    )
}

fn pick_effective_hwnd(last_fg_hwnd_raw: isize) -> HWND {
    let chosen_raw = capture_layout_target_hwnd_raw(last_fg_hwnd_raw);
    if chosen_raw != 0 {
        return resolve_target_input_hwnd(HWND(chosen_raw as *mut _));
    }
    HWND::default()
}

/// Extracts the 16-bit `LANGID` from a raw `HKL` handle.
#[inline]
pub fn hkl_langid(hkl_raw: isize) -> u16 {
    (hkl_raw as usize & 0xFFFF) as u16
}

/// Compares two raw `HKL` handles, tolerating sign-extension differences on 64-bit Windows.
#[inline]
pub fn hkl_matches(a: isize, b: isize) -> bool {
    a == b || (a != 0 && b != 0 && (a as u32) == (b as u32))
}

fn read_locale_info(locale_name_w: &[u16], lctype: u32) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe {
        GetLocaleInfoEx(
            windows::core::PCWSTR(locale_name_w.as_ptr()),
            lctype,
            Some(&mut buf),
        )
    };
    if len <= 1 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..(len as usize - 1)])
        .trim()
        .to_string()
}

fn resolve_locale_names_for_langid(lang_id: u16) -> (String, String) {
    let lcid = lang_id as u32;
    let mut locale_buf = [0u16; 85];
    let locale_len = unsafe { LCIDToLocaleName(lcid, Some(&mut locale_buf), 0) };
    if locale_len <= 0 {
        return (format!("{lcid:03X}"), format!("Язык 0x{lcid:04X}"));
    }

    let native_lang = read_locale_info(&locale_buf, LOCALE_SNATIVELANGUAGENAME);
    let abbrev = read_locale_info(&locale_buf, LOCALE_SABBREVLANGNAME);
    let iso639 = read_locale_info(&locale_buf, LOCALE_SISO639LANGNAME);
    let localized_display = read_locale_info(&locale_buf, LOCALE_SLOCALIZEDDISPLAYNAME);

    let short_code = format_layout_short_code(&native_lang, &abbrev, &iso639);
    let full_name = if !localized_display.is_empty() {
        capitalize_first(&localized_display)
    } else if !native_lang.is_empty() {
        capitalize_first(&native_lang)
    } else {
        short_code.clone()
    };

    (short_code, full_name)
}

/// Builds a `KeyboardLayoutState` directly from a raw `HKL` handle.
pub fn keyboard_layout_state_from_hkl(hkl_raw: isize) -> KeyboardLayoutState {
    let lang_id = (hkl_raw as usize & 0xFFFF) as u16;
    let (short_code, full_name) = resolve_locale_names_for_langid(lang_id);
    KeyboardLayoutState {
        hkl_raw,
        short_code,
        full_name,
    }
}

/// Queries the active keyboard layout (`HKL`) of the current non-AuraBar foreground window,
/// falling back to `last_fg_hwnd_raw` and then `GetKeyboardLayout(0)`.
pub fn query_keyboard_layout(last_fg_hwnd_raw: isize) -> KeyboardLayoutState {
    let target = pick_effective_hwnd(last_fg_hwnd_raw);
    let tid = if !target.is_invalid() {
        unsafe { GetWindowThreadProcessId(target, None) }
    } else {
        0
    };
    let mut hkl = unsafe { GetKeyboardLayout(tid) };
    if hkl.is_invalid() || hkl.0.is_null() {
        hkl = unsafe { GetKeyboardLayout(0) };
    }
    keyboard_layout_state_from_hkl(hkl.0 as isize)
}

/// Installed keyboard layout descriptor for the Fluent language switcher menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardLayoutEntry {
    pub hkl_raw: isize,
    pub short_tag: String,
    pub language_name: String,
    pub layout_name: String,
    pub is_active: bool,
}

impl KeyboardLayoutEntry {
    /// Formats a clean, readable menu row label distinguishing multiple layouts of the same language.
    pub fn menu_label(&self) -> String {
        format_keyboard_layout_menu_label(&self.short_tag, &self.language_name, &self.layout_name)
    }
}

/// Pure formatter for a keyboard layout popup menu item label:
/// `"{short_tag}  {language_name}"` plus `" — {layout_name}"` whenever `layout_name` is
/// non-empty and does not duplicate `language_name`.
pub fn format_keyboard_layout_menu_label(
    short_tag: &str,
    language_name: &str,
    layout_name: &str,
) -> String {
    let tag = short_tag.trim();
    let lang = language_name.trim();
    let layout = layout_name.trim();

    let base = match (tag.is_empty(), lang.is_empty()) {
        (false, false) => format!("{tag}  {lang}"),
        (true, false) => lang.to_string(),
        (false, true) => tag.to_string(),
        (true, true) => String::new(),
    };

    if layout.is_empty() || layout.to_lowercase() == lang.to_lowercase() {
        base
    } else if base.is_empty() {
        layout.to_string()
    } else {
        format!("{base} — {layout}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum KlidLookup {
    Direct(String),
    ByLayoutId(u16),
}

fn klid_lookup_plan(hkl_raw: isize) -> KlidLookup {
    let lang_id = (hkl_raw as usize & 0xFFFF) as u16;
    let device_id = ((hkl_raw as usize >> 16) & 0xFFFF) as u16;
    if device_id >= 0xF000 {
        KlidLookup::ByLayoutId(device_id & 0x0FFF)
    } else if device_id != 0 {
        KlidLookup::Direct(format!("0000{device_id:04X}"))
    } else {
        KlidLookup::Direct(format!("0000{lang_id:04X}"))
    }
}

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

fn reg_read_string_value(hkey: HKEY, value_name: &str) -> Option<String> {
    let name_w = to_wide_null(value_name);
    let mut val_type = REG_VALUE_TYPE(0);
    let mut byte_len = 0u32;
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS || byte_len == 0 || !matches!(val_type, REG_SZ | REG_EXPAND_SZ) {
        return None;
    }
    let mut buf = vec![0u8; byte_len as usize];
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr()),
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    let usable_u16 = (byte_len as usize).min(buf.len()) / 2;
    let wide: Vec<u16> = buf[..usable_u16 * 2]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let s = wide_slice_to_string(&wide);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn read_layout_name_from_subkey(subkey: HKEY) -> String {
    if let Some(display_raw) = reg_read_string_value(subkey, "Layout Display Name") {
        let resolved = resolve_indirect_string(&display_raw);
        let trimmed = resolved.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('@') {
            return trimmed.to_string();
        }
    }
    reg_read_string_value(subkey, "Layout Text").unwrap_or_default()
}

fn resolve_keyboard_layout_name(hkl_raw: isize) -> String {
    let mut root_raw = HKEY::default();
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Control\\Keyboard Layouts"),
            None,
            KEY_READ,
            &mut root_raw,
        )
    };
    if err != ERROR_SUCCESS || root_raw.is_invalid() {
        return String::new();
    }
    let root = OwnedRegKey(root_raw);

    match klid_lookup_plan(hkl_raw) {
        KlidLookup::Direct(klid) => {
            let klid_w = to_wide_null(&klid);
            let mut sub_raw = HKEY::default();
            let err = unsafe {
                RegOpenKeyExW(root.0, PCWSTR(klid_w.as_ptr()), None, KEY_READ, &mut sub_raw)
            };
            if err != ERROR_SUCCESS || sub_raw.is_invalid() {
                return String::new();
            }
            let sub = OwnedRegKey(sub_raw);
            read_layout_name_from_subkey(sub.0)
        }
        KlidLookup::ByLayoutId(expected_id) => {
            let mut index = 0u32;
            let mut name_buf = [0u16; 64];
            loop {
                let mut name_len = name_buf.len() as u32;
                let err = unsafe {
                    RegEnumKeyExW(
                        root.0,
                        index,
                        Some(PWSTR(name_buf.as_mut_ptr())),
                        &mut name_len,
                        None,
                        None,
                        None,
                        None,
                    )
                };
                if err == ERROR_NO_MORE_ITEMS {
                    break;
                }
                index = index.saturating_add(1);
                if err != ERROR_SUCCESS || name_len == 0 {
                    continue;
                }
                let sub_name = wide_slice_to_string(&name_buf[..(name_len as usize).min(name_buf.len())]);
                let sub_name_w = to_wide_null(&sub_name);
                let mut sub_raw = HKEY::default();
                let open_err = unsafe {
                    RegOpenKeyExW(
                        root.0,
                        PCWSTR(sub_name_w.as_ptr()),
                        None,
                        KEY_READ,
                        &mut sub_raw,
                    )
                };
                if open_err != ERROR_SUCCESS || sub_raw.is_invalid() {
                    continue;
                }
                let sub = OwnedRegKey(sub_raw);
                if let Some(id_str) = reg_read_string_value(sub.0, "Layout Id") {
                    if u16::from_str_radix(id_str.trim(), 16).ok() == Some(expected_id) {
                        return read_layout_name_from_subkey(sub.0);
                    }
                }
            }
            String::new()
        }
    }
}

/// Diagnostic window (ms) checking whether AuraBar itself initiated a layout switch before
/// an unexpected `HKL` appeared.
pub const AURABAR_LAYOUT_SWITCH_WINDOW_MS: u64 = 3_000;

static LAYOUT_SWITCH_EPOCH: OnceLock<Instant> = OnceLock::new();
static LAST_AURABAR_SWITCH_MS_PLUS_1: AtomicU64 = AtomicU64::new(0);

fn layout_switch_epoch() -> Instant {
    *LAYOUT_SWITCH_EPOCH.get_or_init(Instant::now)
}

fn record_aurabar_layout_switch() {
    let elapsed_ms = layout_switch_epoch().elapsed().as_millis() as u64;
    LAST_AURABAR_SWITCH_MS_PLUS_1.store(elapsed_ms.saturating_add(1), Ordering::Relaxed);
}

/// Returns milliseconds elapsed since AuraBar last initiated a keyboard layout switch, or `None`
/// if AuraBar has never switched layouts in this process lifetime.
pub fn ms_since_last_aurabar_layout_switch() -> Option<u64> {
    let stored = LAST_AURABAR_SWITCH_MS_PLUS_1.load(Ordering::Relaxed);
    if stored == 0 {
        return None;
    }
    let now_ms = layout_switch_epoch().elapsed().as_millis() as u64;
    Some(now_ms.saturating_sub(stored - 1))
}

/// Pure predicate checking whether `ms_since` falls within `window_ms`.
pub fn was_aurabar_switch_within(ms_since: Option<u64>, window_ms: u64) -> bool {
    ms_since.is_some_and(|ms| ms <= window_ms)
}

/// User-configured language tags and resolved `LANGID`s read from
/// `HKCU\Control Panel\International\User Profile`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserProfileLanguages {
    pub tags: Vec<String>,
    pub langids: Vec<u16>,
}

/// Parses a UTF-16 `REG_MULTI_SZ` slice, stopping at the first empty string (double-null terminator).
pub fn parse_reg_multi_sz(wide: &[u16]) -> Vec<String> {
    let mut out = Vec::new();
    for segment in wide.split(|&c| c == 0) {
        if segment.is_empty() {
            break;
        }
        let s = String::from_utf16_lossy(segment);
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Parses the leading 4-hex-digit `LANGID` from a `User Profile\<tag>` value name such as
/// `"0409:00000409"` or `"0411:{CLSID}{GUID}"`.
pub fn parse_profile_value_langid(value_name: &str) -> Option<u16> {
    let (prefix, suffix) = value_name.split_once(':')?;
    let p = prefix.trim();
    if p.len() != 4 || !p.bytes().all(|b| b.is_ascii_hexdigit()) || suffix.trim().is_empty() {
        return None;
    }
    let langid = u16::from_str_radix(p, 16).ok()?;
    (langid != 0).then_some(langid)
}

fn reg_read_multi_sz_value(hkey: HKEY, value_name: &str) -> Option<Vec<String>> {
    let name_w = to_wide_null(value_name);
    let mut val_type = REG_VALUE_TYPE(0);
    let mut byte_len = 0u32;
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS
        || byte_len == 0
        || !matches!(val_type, REG_MULTI_SZ | REG_SZ | REG_EXPAND_SZ)
    {
        return None;
    }
    let mut buf = vec![0u8; byte_len as usize];
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr()),
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    let usable_u16 = (byte_len as usize).min(buf.len()) / 2;
    let wide: Vec<u16> = buf[..usable_u16 * 2]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    if val_type == REG_MULTI_SZ {
        let items = parse_reg_multi_sz(&wide);
        (!items.is_empty()).then_some(items)
    } else {
        let s = wide_slice_to_string(&wide);
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| vec![trimmed.to_string()])
    }
}

fn resolve_bcp47_tag_to_langid(tag: &str) -> Option<u16> {
    let tag_w = to_wide_null(tag);
    let mut resolved = [0u16; 85];
    let resolved_len =
        unsafe { ResolveLocaleName(PCWSTR(tag_w.as_ptr()), Some(&mut resolved)) };
    let name_ptr = if resolved_len > 0 {
        PCWSTR(resolved.as_ptr())
    } else {
        PCWSTR(tag_w.as_ptr())
    };
    let lcid = unsafe { LocaleNameToLCID(name_ptr, 0) };
    // Reject invalid (0) and LOCALE_CUSTOM_UNSPECIFIED (0x1000).
    if lcid == 0 || lcid == 0x1000 {
        return None;
    }
    let langid = (lcid & 0xFFFF) as u16;
    (langid != 0).then_some(langid)
}

/// Reads the user's configured languages and resolved `LANGID`s from
/// `HKCU\Control Panel\International\User Profile`.
pub fn read_user_profile_languages() -> Option<UserProfileLanguages> {
    let mut root_raw = HKEY::default();
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\International\\User Profile"),
            None,
            KEY_READ,
            &mut root_raw,
        )
    };
    if err != ERROR_SUCCESS || root_raw.is_invalid() {
        return None;
    }
    let root = OwnedRegKey(root_raw);
    let tags = reg_read_multi_sz_value(root.0, "Languages")?;
    if tags.is_empty() {
        return None;
    }

    let mut langids = Vec::new();
    let mut push_unique = |lid: u16| {
        if lid != 0 && !langids.contains(&lid) {
            langids.push(lid);
        }
    };

    for tag in &tags {
        let sub_w = to_wide_null(tag);
        let mut sub_raw = HKEY::default();
        let open_err = unsafe {
            RegOpenKeyExW(root.0, PCWSTR(sub_w.as_ptr()), None, KEY_READ, &mut sub_raw)
        };
        if open_err == ERROR_SUCCESS && !sub_raw.is_invalid() {
            let sub = OwnedRegKey(sub_raw);
            let mut index = 0u32;
            let mut name_buf = [0u16; 256];
            loop {
                let mut name_len = name_buf.len() as u32;
                let enum_err = unsafe {
                    RegEnumValueW(
                        sub.0,
                        index,
                        Some(PWSTR(name_buf.as_mut_ptr())),
                        &mut name_len,
                        None,
                        None,
                        None,
                        None,
                    )
                };
                if enum_err == ERROR_NO_MORE_ITEMS {
                    break;
                }
                index = index.saturating_add(1);
                if enum_err != ERROR_SUCCESS || name_len == 0 {
                    continue;
                }
                let val_name =
                    wide_slice_to_string(&name_buf[..(name_len as usize).min(name_buf.len())]);
                if let Some(lid) = parse_profile_value_langid(&val_name) {
                    push_unique(lid);
                }
            }
        }
        if let Some(lid) = resolve_bcp47_tag_to_langid(tag) {
            push_unique(lid);
        }
    }

    Some(UserProfileLanguages { tags, langids })
}

fn dedup_hkls(hkls: &[isize]) -> Vec<isize> {
    let mut out = Vec::with_capacity(hkls.len());
    for &h in hkls {
        if h == 0 || hkl_langid(h) == 0 {
            continue;
        }
        if !out.iter().any(|&existing| hkl_matches(existing, h)) {
            out.push(h);
        }
    }
    out
}

fn query_session_hkls_into_stack(buf: &mut [HKL; 16]) -> Option<usize> {
    let count = unsafe { GetKeyboardLayoutList(None) };
    if count < 0 || count as usize > buf.len() {
        return None;
    }
    if count == 0 {
        return Some(0);
    }
    let written = unsafe { GetKeyboardLayoutList(Some(&mut buf[..count as usize])) };
    if written < 0 || written as usize > buf.len() {
        return None;
    }
    Some(written as usize)
}

/// Returns non-zero deduplicated session `HKL` handles from `GetKeyboardLayoutList`.
pub fn query_session_hkls() -> Vec<isize> {
    let count = unsafe { GetKeyboardLayoutList(None) };
    if count <= 0 {
        return Vec::new();
    }
    let mut list = vec![HKL::default(); count as usize];
    let written = unsafe { GetKeyboardLayoutList(Some(&mut list)) };
    if written <= 0 {
        return Vec::new();
    }
    list.truncate((written as usize).min(list.len()));
    let raw: Vec<isize> = list.into_iter().map(|h| h.0 as isize).collect();
    dedup_hkls(&raw)
}

fn enumerate_tsf_profiles() -> Option<Vec<TF_INPUTPROCESSORPROFILE>> {
    let mgr: ITfInputProcessorProfileMgr = unsafe {
        CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)
    }
    .ok()?;
    let enumerator = unsafe { mgr.EnumProfiles(0) }.ok()?;

    let mut profiles = Vec::new();
    loop {
        let mut batch = [TF_INPUTPROCESSORPROFILE::default(); 16];
        let mut fetched = 0u32;
        if unsafe { enumerator.Next(&mut batch, &mut fetched) }.is_err() || fetched == 0 {
            break;
        }
        let count = (fetched as usize).min(batch.len());
        profiles.extend_from_slice(&batch[..count]);
    }
    Some(profiles)
}

/// Validates that `target_hkl` is already installed in `installed_hkls` and allowed by
/// `allowed_langids` (when present and non-empty), returning the canonical `HKL` handle.
pub fn validate_switch_target_hkl(
    target_hkl: isize,
    installed_hkls: &[isize],
    allowed_langids: Option<&[u16]>,
) -> Option<isize> {
    if target_hkl == 0 || hkl_langid(target_hkl) == 0 {
        return None;
    }
    let canonical = installed_hkls
        .iter()
        .copied()
        .find(|&h| hkl_matches(h, target_hkl))?;
    if let Some(lids) = allowed_langids {
        if !lids.is_empty() && !lids.contains(&hkl_langid(canonical)) {
            return None;
        }
    }
    Some(canonical)
}

/// Returns `true` strictly when `profile` has `TF_IPP_FLAG_ENABLED`, a non-zero `langid`
/// allowed by `allowed_langids` (if non-empty), and matches an already-installed `HKL`
/// in `installed_hkls` (if non-empty).
pub fn is_tsf_profile_enabled_and_valid(
    profile: &TF_INPUTPROCESSORPROFILE,
    installed_hkls: &[isize],
    allowed_langids: Option<&[u16]>,
) -> bool {
    if (profile.dwFlags & TF_IPP_FLAG_ENABLED) == 0 || profile.langid == 0 {
        return false;
    }
    if !matches!(
        profile.dwProfileType,
        TF_PROFILETYPE_KEYBOARDLAYOUT | TF_PROFILETYPE_INPUTPROCESSOR
    ) {
        return false;
    }
    if let Some(lids) = allowed_langids {
        if !lids.is_empty() && !lids.contains(&profile.langid) {
            return false;
        }
    }
    if installed_hkls.is_empty() {
        return true;
    }

    let hkl_raw = profile.hkl.0 as isize;
    let subst_raw = profile.hklSubstitute.0 as isize;
    match profile.dwProfileType {
        TF_PROFILETYPE_KEYBOARDLAYOUT => {
            hkl_raw != 0
                && hkl_langid(hkl_raw) == profile.langid
                && installed_hkls.iter().any(|&h| hkl_matches(h, hkl_raw))
        }
        TF_PROFILETYPE_INPUTPROCESSOR => {
            if subst_raw != 0 {
                hkl_langid(subst_raw) == profile.langid
                    && installed_hkls.iter().any(|&h| hkl_matches(h, subst_raw))
            } else if hkl_raw != 0 {
                hkl_langid(hkl_raw) == profile.langid
                    && installed_hkls.iter().any(|&h| hkl_matches(h, hkl_raw))
            } else {
                installed_hkls
                    .iter()
                    .any(|&h| hkl_langid(h) == profile.langid)
            }
        }
        _ => false,
    }
}

/// Filters raw TSF `EnumProfiles(0)` entries down to strictly enabled, valid user profiles.
pub fn filter_enabled_tsf_profiles(
    profiles: &[TF_INPUTPROCESSORPROFILE],
    installed_hkls: &[isize],
    allowed_langids: Option<&[u16]>,
) -> Vec<TF_INPUTPROCESSORPROFILE> {
    profiles
        .iter()
        .copied()
        .filter(|p| is_tsf_profile_enabled_and_valid(p, installed_hkls, allowed_langids))
        .collect()
}

/// Filters session `HKL`s for the Fluent language menu against `User Profile\Languages` and
/// enabled TSF profiles, preventing phantom or disabled layouts from appearing.
pub fn filter_menu_hkls(
    session_hkls: &[isize],
    allowed_langids: Option<&[u16]>,
    tsf_profiles: Option<&[TF_INPUTPROCESSORPROFILE]>,
) -> Vec<isize> {
    let deduped = dedup_hkls(session_hkls);
    let stage1: Vec<isize> = match allowed_langids {
        Some(lids) if !lids.is_empty() => deduped
            .iter()
            .copied()
            .filter(|&h| lids.contains(&hkl_langid(h)))
            .collect(),
        _ => deduped.clone(),
    };
    let stage2: Vec<isize> = match tsf_profiles {
        Some(profiles) if !profiles.is_empty() && !stage1.is_empty() => stage1
            .iter()
            .copied()
            .filter(|&h| select_best_tsf_profile(profiles, h, &stage1, allowed_langids).is_some())
            .collect(),
        _ => Vec::new(),
    };
    if !stage2.is_empty() {
        stage2
    } else if !stage1.is_empty() {
        stage1
    } else {
        deduped
    }
}

/// Diagnostic report emitted when an unexpected `HKL` list growth or unconfigured `LANGID`
/// is detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HklAnomalyReport {
    pub prev_hkls: Vec<isize>,
    pub new_hkls: Vec<isize>,
    pub count_increased: bool,
    pub unexpected_langids: Vec<u16>,
}

/// Pure anomaly detector comparing previous and current session `HKL` lists against
/// `HKCU\Control Panel\International\User Profile\Languages`.
pub fn evaluate_hkl_list_anomaly(
    prev_hkls: &[isize],
    curr_hkls: &[isize],
    user_profile_langids: Option<&[u16]>,
) -> Option<HklAnomalyReport> {
    let same_list = prev_hkls.len() == curr_hkls.len()
        && prev_hkls
            .iter()
            .zip(curr_hkls.iter())
            .all(|(a, b)| hkl_matches(*a, *b));
    if same_list {
        return None;
    }

    let count_increased = !prev_hkls.is_empty() && curr_hkls.len() > prev_hkls.len();
    let mut unexpected_langids = Vec::new();
    if let Some(allowed) = user_profile_langids {
        if !allowed.is_empty() {
            for &h in curr_hkls {
                let lid = hkl_langid(h);
                if lid != 0 && !allowed.contains(&lid) && !unexpected_langids.contains(&lid) {
                    unexpected_langids.push(lid);
                }
            }
        }
    }

    if count_increased || !unexpected_langids.is_empty() {
        Some(HklAnomalyReport {
            prev_hkls: prev_hkls.to_vec(),
            new_hkls: curr_hkls.to_vec(),
            count_increased,
            unexpected_langids,
        })
    } else {
        None
    }
}

fn format_hkl_list_for_log(hkls: &[isize]) -> String {
    hkls.iter()
        .map(|&hkl| {
            let h = hkl as u32;
            let lid = hkl_langid(hkl);
            let (_, name) = resolve_locale_names_for_langid(lid);
            format!("0x{h:08X} (LANGID=0x{lid:04X}, {name})")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Stateful one-shot anomaly monitor with an allocation-free, registry-free steady-state fast path.
#[derive(Debug, Default)]
pub struct KeyboardLayoutAnomalyTracker {
    initialized: bool,
    last_raw_hkls: Vec<isize>,
    last_warned_hkls: Vec<isize>,
}

impl KeyboardLayoutAnomalyTracker {
    /// Checks the current session `HKL` list and emits a single `tracing::warn!` when the list
    /// grows or includes a `LANGID` absent from `HKCU\Control Panel\International\User Profile\Languages`.
    pub fn observe(&mut self) {
        let mut stack = [HKL::default(); 16];
        if let Some(n) = query_session_hkls_into_stack(&mut stack) {
            if self.initialized
                && self.last_raw_hkls.len() == n
                && stack[..n]
                    .iter()
                    .zip(self.last_raw_hkls.iter())
                    .all(|(a, b)| hkl_matches(a.0 as isize, *b))
            {
                return;
            }
        }

        let curr_hkls = query_session_hkls();
        let user_profile = read_user_profile_languages();
        let allowed_langids = user_profile.as_ref().map(|u| u.langids.as_slice());

        if let Some(report) =
            evaluate_hkl_list_anomaly(&self.last_raw_hkls, &curr_hkls, allowed_langids)
        {
            let already_warned = self.last_warned_hkls.len() == curr_hkls.len()
                && self
                    .last_warned_hkls
                    .iter()
                    .zip(curr_hkls.iter())
                    .all(|(a, b)| hkl_matches(*a, *b));
            if !already_warned {
                let prev_fmt = format_hkl_list_for_log(&report.prev_hkls);
                let new_fmt = format_hkl_list_for_log(&report.new_hkls);
                let unexpected_fmt = report
                    .unexpected_langids
                    .iter()
                    .map(|id| format!("0x{id:04X}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let fg_hwnd = unsafe { GetForegroundWindow() };
                let (fg_hwnd_raw, fg_class, fg_process) = if !fg_hwnd.is_invalid() {
                    let pid = window_process_id(fg_hwnd);
                    let exe = process_image_path(pid).unwrap_or_default();
                    let proc_name = Path::new(&exe)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    (fg_hwnd.0 as isize, window_class_name(fg_hwnd), proc_name)
                } else {
                    (0, String::new(), String::new())
                };
                let ms_since_switch = ms_since_last_aurabar_layout_switch();
                let aurabar_switched_recently =
                    was_aurabar_switch_within(ms_since_switch, AURABAR_LAYOUT_SWITCH_WINDOW_MS);
                warn!(
                    count_increased = report.count_increased,
                    unexpected_langids = %unexpected_fmt,
                    prev_hkls = %prev_fmt,
                    new_hkls = %new_fmt,
                    user_profile_tags = ?user_profile.as_ref().map(|u| u.tags.as_slice()),
                    foreground_hwnd = format_args!("0x{fg_hwnd_raw:X}"),
                    foreground_class = %fg_class,
                    foreground_process = %fg_process,
                    aurabar_switched_within_3s = aurabar_switched_recently,
                    ms_since_aurabar_switch = ?ms_since_switch,
                    "Detected unexpected keyboard layout (HKL) list change"
                );
                self.last_warned_hkls = curr_hkls.clone();
            }
        } else {
            self.last_warned_hkls.clear();
        }

        self.last_raw_hkls = curr_hkls;
        self.initialized = true;
    }
}

/// Enumerates enabled user keyboard layouts in system order, cross-checked against
/// `HKCU\Control Panel\International\User Profile\Languages` and TSF `EnumProfiles(0)`.
pub fn enumerate_keyboard_layouts(current_hkl: isize) -> Vec<KeyboardLayoutEntry> {
    let session_hkls = query_session_hkls();
    if session_hkls.is_empty() {
        return Vec::new();
    }
    let user_profile = read_user_profile_languages();
    let allowed_langids = user_profile.as_ref().map(|u| u.langids.as_slice());
    let tsf_profiles = enumerate_tsf_profiles();
    let list = filter_menu_hkls(&session_hkls, allowed_langids, tsf_profiles.as_deref());

    let mut entries = Vec::with_capacity(list.len());
    for hkl_raw in list {
        let lang_id = hkl_langid(hkl_raw);
        let (short_tag, language_name) = resolve_locale_names_for_langid(lang_id);
        let layout_name = resolve_keyboard_layout_name(hkl_raw);
        entries.push(KeyboardLayoutEntry {
            hkl_raw,
            short_tag,
            language_name,
            layout_name,
            is_active: hkl_matches(hkl_raw, current_hkl),
        });
    }
    entries
}

fn select_best_tsf_profile(
    profiles: &[TF_INPUTPROCESSORPROFILE],
    target_hkl: isize,
    installed_hkls: &[isize],
    allowed_langids: Option<&[u16]>,
) -> Option<TF_INPUTPROCESSORPROFILE> {
    let canonical_target =
        validate_switch_target_hkl(target_hkl, installed_hkls, allowed_langids)?;
    let target_langid = hkl_langid(canonical_target);
    let mut best: Option<(u8, TF_INPUTPROCESSORPROFILE)> = None;

    for &profile in profiles {
        if !is_tsf_profile_enabled_and_valid(&profile, installed_hkls, allowed_langids)
            || profile.langid != target_langid
        {
            continue;
        }
        let is_kbd = profile.dwProfileType == TF_PROFILETYPE_KEYBOARDLAYOUT;
        let hkl_raw = profile.hkl.0 as isize;
        let subst_raw = profile.hklSubstitute.0 as isize;

        let rank = if is_kbd && hkl_matches(hkl_raw, canonical_target) {
            if (profile.dwFlags & TF_IPP_FLAG_SUBSTITUTEDBYINPUTPROCESSOR) == 0 {
                Some(60)
            } else {
                Some(55)
            }
        } else if !is_kbd && subst_raw != 0 && hkl_matches(subst_raw, canonical_target) {
            Some(58)
        } else if !is_kbd && hkl_raw != 0 && hkl_matches(hkl_raw, canonical_target) {
            Some(40)
        } else if !is_kbd && hkl_raw == 0 && subst_raw == 0 && profile.langid == target_langid {
            // Pure IME TIP without a concrete HKL/substitute; never pick a mismatched keyboard layout.
            Some(20)
        } else {
            None
        };

        if let Some(score) = rank {
            if best.is_none_or(|(best_score, _)| score > best_score) {
                best = Some((score, profile));
            }
        }
    }

    best.map(|(_, p)| p)
}

fn activate_tsf_profile_for_hkl(
    canonical_hkl: isize,
    installed_hkls: &[isize],
    allowed_langids: Option<&[u16]>,
) -> bool {
    let Ok(mgr): windows::core::Result<ITfInputProcessorProfileMgr> = (unsafe {
        CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)
    }) else {
        return false;
    };

    let Ok(enumerator) = (unsafe { mgr.EnumProfiles(0) }) else {
        return false;
    };

    let mut profiles = Vec::new();
    loop {
        let mut batch = [TF_INPUTPROCESSORPROFILE::default(); 16];
        let mut fetched = 0u32;
        if unsafe { enumerator.Next(&mut batch, &mut fetched) }.is_err() || fetched == 0 {
            break;
        }
        let count = (fetched as usize).min(batch.len());
        profiles.extend_from_slice(&batch[..count]);
    }

    let Some(chosen) =
        select_best_tsf_profile(&profiles, canonical_hkl, installed_hkls, allowed_langids)
    else {
        return false;
    };

    // Never call SPI_SETDEFAULTINPUTLANG or pass TF_IPPMF_ENABLEPROFILE: activate strictly an
    // already-enabled profile for the current session only.
    unsafe {
        mgr.ActivateProfile(
            chosen.dwProfileType,
            chosen.langid,
            &chosen.clsid,
            &chosen.guidProfile,
            chosen.hkl,
            TF_IPPMF_FORSESSION,
        )
        .is_ok()
    }
}

fn resolve_focus_hwnd_for_layout_message(target_hwnd: HWND) -> HWND {
    if target_hwnd.is_invalid() {
        return HWND::default();
    }
    let input_hwnd = resolve_target_input_hwnd(target_hwnd);
    let query_hwnd = if !input_hwnd.is_invalid() {
        input_hwnd
    } else {
        target_hwnd
    };
    let tid = unsafe { GetWindowThreadProcessId(query_hwnd, None) };
    if tid != 0 {
        let mut gti = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetGUIThreadInfo(tid, &mut gti) }.is_ok() && !gti.hwndFocus.is_invalid() {
            return gti.hwndFocus;
        }
    }
    query_hwnd
}

/// Switches the active keyboard layout to `target_hkl` reliably across modern Windows 11 apps
/// (UWP, Explorer, VS Code, Chrome, Terminal) and classic Win32 apps:
/// 1. Validates `target_hkl` against `GetKeyboardLayoutList` and `User Profile\Languages`.
/// 2. Restores foreground to `target_hwnd` if still valid and not owned by AuraBar.
/// 3. Activates the matching already-enabled profile via TSF
///    `ITfInputProcessorProfileMgr::ActivateProfile(..., TF_IPPMF_FORSESSION)` (never passing
///    `TF_IPPMF_ENABLEPROFILE` and never calling `SPI_SETDEFAULTINPUTLANG` / `LoadKeyboardLayoutW`).
/// 4. Posts `WM_INPUTLANGCHANGEREQUEST(0, canonical_hkl)` to `focus_hwnd` (and `target_hwnd` if distinct).
pub fn switch_to_keyboard_layout(target_hwnd: Option<HWND>, target_hkl: isize) -> bool {
    let session_hkls = query_session_hkls();
    let user_profile = read_user_profile_languages();
    let allowed_langids = user_profile.as_ref().map(|u| u.langids.as_slice());

    let Some(canonical_hkl) =
        validate_switch_target_hkl(target_hkl, &session_hkls, allowed_langids)
    else {
        warn!(
            target_hkl = format_args!("0x{:08X}", target_hkl as u32),
            target_langid = format_args!("0x{:04X}", hkl_langid(target_hkl)),
            session_hkls = %format_hkl_list_for_log(&session_hkls),
            user_profile_tags = ?user_profile.as_ref().map(|u| u.tags.as_slice()),
            "Refused to switch to uninstalled or disallowed keyboard layout HKL"
        );
        return false;
    };

    record_aurabar_layout_switch();

    let our_pid = unsafe { GetCurrentProcessId() };
    let valid_target = target_hwnd.filter(|h| {
        !h.is_invalid()
            && unsafe { IsWindow(Some(*h)).as_bool() }
            && window_process_id(*h) != our_pid
            && !is_ignored_layout_window_class(&window_class_name(*h))
    });

    if let Some(hwnd) = valid_target {
        if unsafe { GetForegroundWindow() } != hwnd {
            toggle_or_activate_window(hwnd, false);
        }
    }

    let tsf_ok = activate_tsf_profile_for_hkl(canonical_hkl, &session_hkls, allowed_langids);

    let mut focus_hwnd_raw = 0isize;
    let mut post_msg_ok = false;
    if let Some(hwnd) = valid_target {
        let focus_hwnd = resolve_focus_hwnd_for_layout_message(hwnd);
        if !focus_hwnd.is_invalid() && window_process_id(focus_hwnd) != our_pid {
            focus_hwnd_raw = focus_hwnd.0 as isize;
            if unsafe {
                PostMessageW(
                    Some(focus_hwnd),
                    WM_INPUTLANGCHANGEREQUEST,
                    WPARAM(0),
                    LPARAM(canonical_hkl),
                )
            }
            .is_ok()
            {
                post_msg_ok = true;
            }
        }
        if focus_hwnd != hwnd
            && unsafe {
                PostMessageW(
                    Some(hwnd),
                    WM_INPUTLANGCHANGEREQUEST,
                    WPARAM(0),
                    LPARAM(canonical_hkl),
                )
            }
            .is_ok()
        {
            post_msg_ok = true;
        }
    }

    debug!(
        tsf_ok,
        post_msg_ok,
        target_hwnd = format_args!("0x{:X}", valid_target.map_or(0, |h| h.0 as isize)),
        focus_hwnd = format_args!("0x{:X}", focus_hwnd_raw),
        target_hkl = format_args!("0x{:08X}", canonical_hkl as u32),
        "Switched keyboard layout"
    );

    tsf_ok || post_msg_ok
}

/// Returns the number of installed keyboard layouts in the current session.
pub fn installed_layout_count() -> usize {
    let count = unsafe { GetKeyboardLayoutList(None) };
    count.max(0) as usize
}

/// Requests a forward keyboard layout switch for `last_fg_hwnd_raw`.
///
/// Returns `Some(pre_switch_hkl_raw)` when `WM_INPUTLANGCHANGEREQUEST` was posted to a
/// concrete window so the coordinator can verify ~90ms later and fall back to `Win+Space`
/// if the target ignored the message. Returns `None` if `Win+Space` was used directly or
/// fewer than 2 layouts are installed.
pub fn request_layout_switch(last_fg_hwnd_raw: isize) -> Option<isize> {
    if installed_layout_count() < 2 {
        return None;
    }

    record_aurabar_layout_switch();

    let before = query_keyboard_layout(last_fg_hwnd_raw).hkl_raw;
    let target = pick_effective_hwnd(last_fg_hwnd_raw);
    let our_pid = unsafe { GetCurrentProcessId() };
    let cls = if !target.is_invalid() {
        window_class_name(target)
    } else {
        String::new()
    };

    let is_desktop = matches!(cls.as_str(), "Progman" | "WorkerW" | "");
    if target.is_invalid() || is_desktop || window_process_id(target) == our_pid {
        send_win_combo(VK_SPACE);
        return None;
    }

    let posted = unsafe {
        PostMessageW(
            Some(target),
            WM_INPUTLANGCHANGEREQUEST,
            WPARAM(INPUTLANGCHANGE_FORWARD as usize),
            LPARAM(0),
        )
    };
    if posted.is_ok() {
        Some(before)
    } else {
        send_win_combo(VK_SPACE);
        None
    }
}

/// Fallback invoked if `WM_INPUTLANGCHANGEREQUEST` did not change the target window's HKL.
pub fn fallback_switch_with_win_space() {
    if installed_layout_count() >= 2 {
        record_aurabar_layout_switch();
        send_win_combo(VK_SPACE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_win11_style_short_codes() {
        assert_eq!(format_layout_short_code("русский", "RUS", "ru"), "РУС");
        assert_eq!(format_layout_short_code("English", "ENU", "en"), "ENG");
        assert_eq!(format_layout_short_code("Deutsch", "DEU", "de"), "DEU");
        assert_eq!(format_layout_short_code("українська", "UKR", "uk"), "УКР");
        // Non-Latin/Cyrillic falls back cleanly to Windows abbreviated tag or ISO-639.
        assert_eq!(format_layout_short_code("日本語", "JPN", "ja"), "JPN");
        assert_eq!(format_layout_short_code("", "", "fr"), "FR");
        assert_eq!(format_layout_short_code("", "", ""), "???");
    }

    #[test]
    fn capitalize_first_handles_cyrillic_and_empty() {
        assert_eq!(capitalize_first(""), "");
        assert_eq!(capitalize_first("русский (россия)"), "Русский (россия)");
        assert_eq!(capitalize_first("english"), "English");
    }

    #[test]
    fn ignores_service_popup_and_aurabar_classes_and_preserves_last_user_hwnd() {
        let ignored = [
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "TopLevelWindowForOverflowXamlIsland",
            "NotifyIconOverflowWindow",
            "Shell_InputSwitchTopLevelWindow",
            "InputSwitchWindow",
            "Shell_InputSwitchDismissOverlayWindow",
            "#32768",
            "Xaml_WindowedPopupClass",
            "tooltips_class32",
            "Progman",
            "WorkerW",
            "AuraBarSegmentWindow",
            "AuraBarCoordinatorWindow",
            "AuraBarPopupMenuWindow",
            "AuraBarOverflowGridWindow",
            "AuraBarTooltipWindow",
        ];
        for cls in ignored {
            assert!(
                is_ignored_layout_window_class(cls),
                "expected {cls} to be ignored for layout HKL sampling"
            );
            // When foreground momentarily jumps to a tray/popup/AuraBar window, selector MUST
            // preserve the saved user app HWND instead of sampling the service window's HKL.
            assert_eq!(
                select_effective_layout_hwnd_raw(
                    0x2222,
                    900,
                    cls,
                    100,
                    0x1111,
                    true,
                    "Chrome_WidgetWin_1",
                ),
                0x1111,
                "foreground class {cls} must fall back to last user app HWND"
            );
        }

        for normal in [
            "Chrome_WidgetWin_1",
            "Notepad",
            "CabinetWClass",
            "ApplicationFrameWindow",
            "MozillaWindowClass",
        ] {
            assert!(
                !is_ignored_layout_window_class(normal),
                "normal app class {normal} must not be ignored"
            );
            assert_eq!(
                select_effective_layout_hwnd_raw(
                    0x3333,
                    901,
                    normal,
                    100,
                    0x1111,
                    true,
                    "Notepad",
                ),
                0x3333
            );
        }

        // Own process foreground falls back to last user window; invalid saved HWND returns 0.
        assert_eq!(
            select_effective_layout_hwnd_raw(0x4444, 100, "CustomWnd", 100, 0x1111, true, "Notepad"),
            0x1111
        );
        assert_eq!(
            select_effective_layout_hwnd_raw(
                0x2222,
                900,
                "Shell_TrayWnd",
                100,
                0x1111,
                false,
                "Notepad",
            ),
            0
        );
    }

    #[test]
    fn formats_keyboard_layout_entries_and_distinguishes_multiple_layouts_per_language() {
        let ru_std = KeyboardLayoutEntry {
            hkl_raw: 0x0419_0419,
            short_tag: "РУС".to_string(),
            language_name: "Русский (Россия)".to_string(),
            layout_name: "Русская".to_string(),
            is_active: true,
        };
        let ru_typewriter = KeyboardLayoutEntry {
            hkl_raw: 0xF008_0419u32 as i32 as isize,
            short_tag: "РУС".to_string(),
            language_name: "Русский (Россия)".to_string(),
            layout_name: "Русская (машинопись)".to_string(),
            is_active: false,
        };
        let en_us = KeyboardLayoutEntry {
            hkl_raw: 0x0409_0409,
            short_tag: "ENG".to_string(),
            language_name: "Английский (США)".to_string(),
            layout_name: "США".to_string(),
            is_active: false,
        };
        let en_dvorak = KeyboardLayoutEntry {
            hkl_raw: 0xF002_0409u32 as i32 as isize,
            short_tag: "ENG".to_string(),
            language_name: "Английский (США)".to_string(),
            layout_name: "США — Дворак".to_string(),
            is_active: false,
        };
        let de_same = KeyboardLayoutEntry {
            hkl_raw: 0x0407_0407,
            short_tag: "DEU".to_string(),
            language_name: "Немецкий".to_string(),
            layout_name: "Немецкий".to_string(),
            is_active: false,
        };
        let fr_no_layout = KeyboardLayoutEntry {
            hkl_raw: 0x040C_040C,
            short_tag: "FRA".to_string(),
            language_name: "Французский".to_string(),
            layout_name: String::new(),
            is_active: false,
        };

        assert!(ru_std.is_active);
        assert!(!ru_typewriter.is_active);
        assert_eq!(ru_std.menu_label(), "РУС  Русский (Россия) — Русская");
        assert_eq!(
            ru_typewriter.menu_label(),
            "РУС  Русский (Россия) — Русская (машинопись)"
        );
        assert_ne!(ru_std.menu_label(), ru_typewriter.menu_label());
        assert_eq!(en_us.menu_label(), "ENG  Английский (США) — США");
        assert_eq!(en_dvorak.menu_label(), "ENG  Английский (США) — США — Дворак");
        assert_ne!(en_us.menu_label(), en_dvorak.menu_label());
        // Duplicate layout_name matching language_name is not repeated; empty layout_name is omitted.
        assert_eq!(de_same.menu_label(), "DEU  Немецкий");
        assert_eq!(fr_no_layout.menu_label(), "FRA  Французский");

        // KLID lookup plan handles standard HKLs and >= 0xF000 special Layout Id HKLs.
        assert_eq!(klid_lookup_plan(0x0419_0419), KlidLookup::Direct("00000419".to_string()));
        assert_eq!(klid_lookup_plan(0x0000_0409), KlidLookup::Direct("00000409".to_string()));
        assert_eq!(
            klid_lookup_plan(0xF002_0409u32 as i32 as isize),
            KlidLookup::ByLayoutId(0x0002)
        );
        assert!(hkl_matches(0xF002_0409u32 as isize, 0xF002_0409u32 as i32 as isize));
    }

    #[test]
    fn tsf_profile_selector_prioritizes_exact_keyboard_layout_over_substitute_and_pure_ime() {
        let target_hkl = 0x0419_0419isize;
        let installed = [target_hkl, 0xF008_0419u32 as i32 as isize];
        let allowed = [0x0419u16];
        let p_other_kbd = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0419,
            hkl: HKL(0xF008_0419usize as *mut _),
            dwFlags: TF_IPP_FLAG_ENABLED,
            ..Default::default()
        };
        let p_pure_ime = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_INPUTPROCESSOR,
            langid: 0x0419,
            hkl: HKL::default(),
            hklSubstitute: HKL::default(),
            dwFlags: TF_IPP_FLAG_ENABLED,
            ..Default::default()
        };
        let p_subst = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_INPUTPROCESSOR,
            langid: 0x0419,
            hklSubstitute: HKL(target_hkl as *mut _),
            dwFlags: TF_IPP_FLAG_ENABLED,
            ..Default::default()
        };
        let p_exact = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0419,
            hkl: HKL(target_hkl as *mut _),
            dwFlags: TF_IPP_FLAG_ENABLED,
            ..Default::default()
        };
        let p_exact_substituted = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0419,
            hkl: HKL(target_hkl as *mut _),
            dwFlags: TF_IPP_FLAG_ENABLED | TF_IPP_FLAG_SUBSTITUTEDBYINPUTPROCESSOR,
            ..Default::default()
        };

        let chosen = select_best_tsf_profile(
            &[p_other_kbd, p_pure_ime, p_subst, p_exact],
            target_hkl,
            &installed,
            Some(&allowed),
        )
        .expect("expected exact enabled keyboard layout match");
        assert_eq!(chosen.dwProfileType, TF_PROFILETYPE_KEYBOARDLAYOUT);
        assert_eq!(chosen.hkl.0 as isize, target_hkl);

        // When the keyboard layout is marked substituted by a TIP, prefer the TIP substitute.
        let chosen_subst = select_best_tsf_profile(
            &[p_exact_substituted, p_subst],
            target_hkl,
            &installed,
            Some(&allowed),
        )
        .expect("expected TIP substitute match");
        assert_eq!(chosen_subst.dwProfileType, TF_PROFILETYPE_INPUTPROCESSOR);
        assert_eq!(chosen_subst.hklSubstitute.0 as isize, target_hkl);

        // Pure IME TIP matches when no exact/substitute profile exists.
        let chosen_ime = select_best_tsf_profile(
            &[p_other_kbd, p_pure_ime],
            target_hkl,
            &installed,
            Some(&allowed),
        )
        .expect("expected pure IME TIP match");
        assert_eq!(chosen_ime.dwProfileType, TF_PROFILETYPE_INPUTPROCESSOR);

        // Mismatched keyboard layout HKL MUST NOT be chosen even if langid matches.
        assert!(select_best_tsf_profile(
            &[p_other_kbd],
            target_hkl,
            &installed,
            Some(&allowed),
        )
        .is_none());
    }

    #[test]
    fn tsf_profile_filtering_rejects_disabled_foreign_langid_and_uninstalled_hkls() {
        let ru_hkl = 0x0419_0419isize;
        let en_us_hkl = 0x0409_0409isize;
        let en_au_hkl = 0x0409_0C09isize;
        let installed = [ru_hkl, en_us_hkl];
        let allowed = [0x0419u16, 0x0409u16];

        let p_enabled_ru = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0419,
            hkl: HKL(ru_hkl as *mut _),
            dwFlags: TF_IPP_FLAG_ENABLED,
            ..Default::default()
        };
        let p_disabled_en = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0409,
            hkl: HKL(en_us_hkl as *mut _),
            dwFlags: 0, // missing TF_IPP_FLAG_ENABLED
            ..Default::default()
        };
        let p_phantom_au = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0C09,
            hkl: HKL(en_au_hkl as *mut _),
            dwFlags: TF_IPP_FLAG_ENABLED,
            ..Default::default()
        };
        let p_uninstalled_de = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0407,
            hkl: HKL(0x0407_0407usize as *mut _),
            dwFlags: TF_IPP_FLAG_ENABLED,
            ..Default::default()
        };
        let p_mismatched_langid = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0409,
            hkl: HKL(en_au_hkl as *mut _),
            dwFlags: TF_IPP_FLAG_ENABLED,
            ..Default::default()
        };

        let filtered = filter_enabled_tsf_profiles(
            &[
                p_enabled_ru,
                p_disabled_en,
                p_phantom_au,
                p_uninstalled_de,
                p_mismatched_langid,
            ],
            &installed,
            Some(&allowed),
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].hkl.0 as isize, ru_hkl);

        // validate_switch_target_hkl rejects 0, uninstalled HKLs, and disallowed LANGIDs (0x0C09).
        assert_eq!(validate_switch_target_hkl(0, &installed, Some(&allowed)), None);
        assert_eq!(
            validate_switch_target_hkl(ru_hkl, &installed, Some(&allowed)),
            Some(ru_hkl)
        );
        assert_eq!(
            validate_switch_target_hkl(en_au_hkl, &installed, Some(&allowed)),
            None
        );
        assert_eq!(
            validate_switch_target_hkl(en_au_hkl, &[ru_hkl, en_us_hkl, en_au_hkl], Some(&allowed)),
            None
        );
        // Sign-extended match still returns canonical handle from installed list.
        let sign_ext = 0xF008_0419u32 as i32 as isize;
        let zero_ext = 0xF008_0419u32 as isize;
        assert_eq!(
            validate_switch_target_hkl(zero_ext, &[sign_ext], Some(&allowed)),
            Some(sign_ext)
        );
    }

    #[test]
    fn filter_menu_hkls_and_user_profile_parsers() {
        let mut multi_sz: Vec<u16> = "ru\0en-US\0\0trailing\0".encode_utf16().collect();
        assert_eq!(parse_reg_multi_sz(&multi_sz), vec!["ru", "en-US"]);
        multi_sz.truncate(2); // "ru" without null terminator
        assert_eq!(parse_reg_multi_sz(&multi_sz), vec!["ru"]);
        assert!(parse_reg_multi_sz(&[0, 0]).is_empty());

        assert_eq!(parse_profile_value_langid("0409:00000409"), Some(0x0409));
        assert_eq!(parse_profile_value_langid("0419:00000419"), Some(0x0419));
        assert_eq!(parse_profile_value_langid("0411:{CLSID}{GUID}"), Some(0x0411));
        assert_eq!(parse_profile_value_langid("0000:00000000"), None);
        assert_eq!(parse_profile_value_langid("CachedLanguageName"), None);
        assert_eq!(parse_profile_value_langid("0409:"), None);
        assert_eq!(parse_profile_value_langid("04Z9:00000409"), None);

        let ru = 0x0419_0419isize;
        let en_us = 0x0409_0409isize;
        let en_au = 0x0409_0C09isize;
        let allowed = [0x0419u16, 0x0409u16];
        let profiles = [
            TF_INPUTPROCESSORPROFILE {
                dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
                langid: 0x0419,
                hkl: HKL(ru as *mut _),
                dwFlags: TF_IPP_FLAG_ENABLED,
                ..Default::default()
            },
            TF_INPUTPROCESSORPROFILE {
                dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
                langid: 0x0409,
                hkl: HKL(en_us as *mut _),
                dwFlags: TF_IPP_FLAG_ENABLED,
                ..Default::default()
            },
            TF_INPUTPROCESSORPROFILE {
                dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
                langid: 0x0C09,
                hkl: HKL(en_au as *mut _),
                dwFlags: TF_IPP_FLAG_ENABLED,
                ..Default::default()
            },
        ];

        // Phantom 0x0409_0C09 is excluded even if present in session_hkls and TSF profiles.
        assert_eq!(
            filter_menu_hkls(&[ru, en_us, en_au, ru], Some(&allowed), Some(&profiles)),
            vec![ru, en_us]
        );

        // Disabled TSF profile (en_us without TF_IPP_FLAG_ENABLED) is excluded from menu.
        let mut only_ru_enabled = profiles;
        only_ru_enabled[1].dwFlags = 0;
        assert_eq!(
            filter_menu_hkls(&[ru, en_us, en_au], Some(&allowed), Some(&only_ru_enabled)),
            vec![ru]
        );

        // If all TSF profiles are disabled, falls back safely to user-profile-filtered HKLs.
        let all_disabled = [only_ru_enabled[1]];
        assert_eq!(
            filter_menu_hkls(&[ru, en_us, en_au], Some(&allowed), Some(&all_disabled)),
            vec![ru, en_us]
        );
    }

    #[test]
    fn hkl_anomaly_detector_flags_growth_and_unexpected_langid_and_tracks_switch_window() {
        let ru = 0x0419_0419isize;
        let en_us = 0x0409_0409isize;
        let en_au = 0x0409_0C09isize;
        let allowed = [0x0419u16, 0x0409u16];

        // Unchanged list or simple reorder with allowed LANGIDs produces no warning.
        assert_eq!(
            evaluate_hkl_list_anomaly(&[ru, en_us], &[ru, en_us], Some(&allowed)),
            None
        );
        assert_eq!(
            evaluate_hkl_list_anomaly(&[ru, en_us], &[en_us, ru], Some(&allowed)),
            None
        );

        // Phantom 0x0C09 appended -> reports both count_increased and unexpected_langids.
        let report = evaluate_hkl_list_anomaly(&[ru, en_us], &[ru, en_us, en_au], Some(&allowed))
            .expect("expected anomaly report");
        assert!(report.count_increased);
        assert_eq!(report.unexpected_langids, vec![0x0C09]);
        assert_eq!(report.prev_hkls, vec![ru, en_us]);
        assert_eq!(report.new_hkls, vec![ru, en_us, en_au]);

        // Even on initial startup (empty prev), an unconfigured LANGID (0x0C09) triggers a report.
        let startup_report = evaluate_hkl_list_anomaly(&[], &[ru, en_us, en_au], Some(&allowed))
            .expect("expected startup anomaly report");
        assert!(!startup_report.count_increased);
        assert_eq!(startup_report.unexpected_langids, vec![0x0C09]);

        // Switch recency window check around 3000 ms.
        assert!(!was_aurabar_switch_within(None, AURABAR_LAYOUT_SWITCH_WINDOW_MS));
        assert!(was_aurabar_switch_within(Some(0), AURABAR_LAYOUT_SWITCH_WINDOW_MS));
        assert!(was_aurabar_switch_within(Some(3000), AURABAR_LAYOUT_SWITCH_WINDOW_MS));
        assert!(!was_aurabar_switch_within(Some(3001), AURABAR_LAYOUT_SWITCH_WINDOW_MS));
    }
}
