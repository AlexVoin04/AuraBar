//! Active keyboard layout reader and switcher for the last non-AuraBar foreground window.
//!
//! Handles UWP `ApplicationFrameWindow` apps by inspecting the child `CoreWindow` thread,
//! formats compact Windows 11-style uppercase tags (`РУС`, `ENG`), and switches layouts via
//! `WM_INPUTLANGCHANGEREQUEST` with a safe `Win+Space` fallback when needed.

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Globalization::{
    GetLocaleInfoEx, LCIDToLocaleName, LOCALE_SABBREVLANGNAME, LOCALE_SISO639LANGNAME,
    LOCALE_SLOCALIZEDDISPLAYNAME, LOCALE_SNATIVELANGUAGENAME,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, GetKeyboardLayoutList, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetForegroundWindow, GetWindowThreadProcessId, IsWindow, PostMessageW,
    INPUTLANGCHANGE_FORWARD, WM_INPUTLANGCHANGEREQUEST,
};

use crate::win32::window_util::{send_win_combo, window_class_name, window_process_id};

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

fn pick_effective_hwnd(last_fg_hwnd_raw: isize) -> HWND {
    let our_pid = unsafe { GetCurrentProcessId() };
    let fg = unsafe { GetForegroundWindow() };
    let (fg_raw, fg_pid, fg_class) = if !fg.is_invalid() {
        (fg.0 as isize, window_process_id(fg), window_class_name(fg))
    } else {
        (0, 0, String::new())
    };

    let (last_valid, last_class) = if last_fg_hwnd_raw != 0 {
        let saved = HWND(last_fg_hwnd_raw as *mut _);
        if !saved.is_invalid() && unsafe { IsWindow(Some(saved)).as_bool() } {
            (true, window_class_name(saved))
        } else {
            (false, String::new())
        }
    } else {
        (false, String::new())
    };

    let chosen_raw = select_effective_layout_hwnd_raw(
        fg_raw,
        fg_pid,
        &fg_class,
        our_pid,
        last_fg_hwnd_raw,
        last_valid,
        &last_class,
    );
    if chosen_raw != 0 {
        return resolve_target_input_hwnd(HWND(chosen_raw as *mut _));
    }
    HWND::default()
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
    let hkl_raw = hkl.0 as isize;
    let lang_id = (hkl.0 as usize & 0xFFFF) as u32;

    let mut locale_buf = [0u16; 85];
    let locale_len = unsafe { LCIDToLocaleName(lang_id, Some(&mut locale_buf), 0) };
    if locale_len <= 0 {
        return KeyboardLayoutState {
            hkl_raw,
            short_code: format!("{lang_id:03X}"),
            full_name: format!("Язык 0x{lang_id:04X}"),
        };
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

    KeyboardLayoutState {
        hkl_raw,
        short_code,
        full_name,
    }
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

    let before = query_keyboard_layout(last_fg_hwnd_raw).hkl_raw;
    let target = pick_effective_hwnd(last_fg_hwnd_raw);
    let cls = if !target.is_invalid() {
        window_class_name(target)
    } else {
        String::new()
    };

    let is_desktop = matches!(cls.as_str(), "Progman" | "WorkerW" | "");
    if target.is_invalid() || is_desktop {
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
}
