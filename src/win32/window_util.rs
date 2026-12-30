use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;

use tracing::debug;
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, PROPERTYKEY, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_AppUserModel_ID, PKEY_AppUserModel_RelaunchCommand,
    PKEY_AppUserModel_RelaunchDisplayNameResource,
};
use windows::Win32::System::Com::StructuredStorage::{
    PropVariantClear, PropVariantToString, PROPVARIANT,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::{VT_EMPTY, VT_NULL};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, SetActiveWindow, SetFocus, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_ESCAPE, VK_LWIN,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{SHLoadIndirectString, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, SetForegroundWindow, ShowWindow,
    SwitchToThisWindow, GA_ROOTOWNER, SW_MINIMIZE, SW_RESTORE, SW_SHOWNORMAL,
};

use crate::win32::monitor::RectPx;
use crate::win32::{to_wide_null, wide_slice_to_string};

const KNOWN_EXEC_EXTS: &[&str] = &[".exe", ".bat", ".cmd", ".lnk", ".com", ".msc"];

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnedPropVariant(PROPVARIANT);

impl Drop for OwnedPropVariant {
    fn drop(&mut self) {
        unsafe {
            let _ = PropVariantClear(&mut self.0);
        }
    }
}

struct ThreadAttachGuard {
    cur_tid: u32,
    attached_fg: u32,
    attached_target: u32,
}

impl ThreadAttachGuard {
    fn attach(cur_tid: u32, fg_tid: u32, target_tid: u32) -> Self {
        let mut attached_fg = 0;
        let mut attached_target = 0;
        unsafe {
            if fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, true).as_bool()
            {
                attached_fg = fg_tid;
            }
            if target_tid != 0
                && target_tid != cur_tid
                && target_tid != fg_tid
                && AttachThreadInput(cur_tid, target_tid, true).as_bool()
            {
                attached_target = target_tid;
            }
        }
        Self {
            cur_tid,
            attached_fg,
            attached_target,
        }
    }
}

impl Drop for ThreadAttachGuard {
    fn drop(&mut self) {
        unsafe {
            if self.attached_target != 0 {
                let _ = AttachThreadInput(self.cur_tid, self.attached_target, false);
            }
            if self.attached_fg != 0 {
                let _ = AttachThreadInput(self.cur_tid, self.attached_fg, false);
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowAppProperties {
    pub relaunch_command: Option<String>,
    pub app_user_model_id: Option<String>,
    pub relaunch_display_name_resource: Option<String>,
}

fn root_owner_or_self(hwnd: HWND) -> HWND {
    if hwnd.is_invalid() {
        return HWND::default();
    }
    let root = unsafe { GetAncestor(hwnd, GA_ROOTOWNER) };
    if !root.is_invalid() {
        root
    } else {
        hwnd
    }
}

/// Returns the Win32 window class name, or an empty string if unavailable.
pub fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

/// Returns the window title text. Cross-process `GetWindowTextW` reads the cached caption
/// without sending `WM_GETTEXT`, so it does not block on hung applications.
pub fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

/// Returns the owning process ID for `hwnd` (or `0` if invalid).
pub fn window_process_id(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

/// Returns `true` if DWM reports the window as cloaked (hidden UWP apps, other virtual desktops).
pub fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    res.is_ok() && cloaked != 0
}

/// Returns the raw DWM extended frame bounds (`DWMWA_EXTENDED_FRAME_BOUNDS`) excluding
/// invisible Win11 resize shadows, or `None` when DWM does not provide them.
pub fn dwm_extended_frame_bounds(hwnd: HWND) -> Option<RectPx> {
    let mut rect = RECT::default();
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast::<c_void>(),
            size_of::<RECT>() as u32,
        )
    };
    res.is_ok().then(|| RectPx::from(rect))
}

/// Returns the DWM extended frame bounds (excluding invisible Win11 resize shadows),
/// falling back to `GetWindowRect` if DWM cannot report them.
pub fn extended_frame_bounds(hwnd: HWND) -> Option<RectPx> {
    dwm_extended_frame_bounds(hwnd).or_else(|| {
        let mut rect = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rect).ok().map(|()| RectPx::from(rect)) }
    })
}

/// Resolves the full executable path for `pid` using `PROCESS_QUERY_LIMITED_INFORMATION`.
pub fn process_image_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let owned = OwnedHandle(handle);

    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let res = unsafe {
        QueryFullProcessImageNameW(
            owned.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    if res.is_err() || len == 0 {
        return None;
    }
    Some(wide_slice_to_string(&buf[..len as usize]))
}

/// Reliably activates (or minimizes if already foreground) a target window from a
/// `WS_EX_NOACTIVATE` taskbar process using `AttachThreadInput`, `BringWindowToTop`,
/// `SetForegroundWindow`, `SetActiveWindow`, and `SwitchToThisWindow` fallback.
pub fn toggle_or_activate_window(target: HWND, allow_minimize: bool) {
    if target.is_invalid() {
        return;
    }

    let fg = unsafe { GetForegroundWindow() };
    let fg_root = root_owner_or_self(fg);
    let is_iconic = unsafe { IsIconic(target).as_bool() };
    let target_raw = target.0 as isize;

    if allow_minimize && (fg == target || fg_root == target) && !is_iconic {
        unsafe {
            let _ = ShowWindow(target, SW_MINIMIZE);
        }
        debug!(hwnd = format_args!("0x{target_raw:X}"), "Minimized foreground window");
        return;
    }

    let was_iconic = is_iconic;
    if was_iconic {
        unsafe {
            let _ = ShowWindow(target, SW_RESTORE);
        }
    }

    let cur_tid = unsafe { GetCurrentThreadId() };
    let fg_tid = if !fg.is_invalid() {
        unsafe { GetWindowThreadProcessId(fg, None) }
    } else {
        0
    };
    let target_tid = unsafe { GetWindowThreadProcessId(target, None) };

    let fg_ok = {
        let _attach = ThreadAttachGuard::attach(cur_tid, fg_tid, target_tid);
        unsafe {
            let _ = BringWindowToTop(target);
            let ok = SetForegroundWindow(target).as_bool();
            let _ = SetActiveWindow(target);
            ok
        }
    };

    let new_fg = unsafe { GetForegroundWindow() };
    let new_fg_root = root_owner_or_self(new_fg);
    let activated = fg_ok && (new_fg == target || new_fg_root == target);
    let mut fallback_used = false;
    if !activated {
        fallback_used = true;
        unsafe {
            SwitchToThisWindow(target, true);
        }
    }

    debug!(
        hwnd = format_args!("0x{target_raw:X}"),
        was_iconic,
        cur_tid,
        fg_tid,
        target_tid,
        fg_ok,
        fallback_used,
        "Activated window"
    );
}

/// Brings `target` to the foreground reliably even when invoked from a `WS_EX_NOACTIVATE`
/// taskbar segment window, attaching briefly to the foreground thread if needed.
pub fn force_foreground_window(target: HWND) {
    if target.is_invalid() {
        return;
    }

    unsafe {
        let _ = BringWindowToTop(target);
        let _ = SetForegroundWindow(target);
        let _ = SetActiveWindow(target);
        let _ = SetFocus(Some(target));
    }

    if unsafe { GetForegroundWindow() } == target {
        return;
    }

    let fg = unsafe { GetForegroundWindow() };
    let cur_tid = unsafe { GetCurrentThreadId() };
    let fg_tid = if !fg.is_invalid() {
        unsafe { GetWindowThreadProcessId(fg, None) }
    } else {
        0
    };
    let target_tid = unsafe { GetWindowThreadProcessId(target, None) };
    let _attach = ThreadAttachGuard::attach(cur_tid, fg_tid, target_tid);
    unsafe {
        let _ = BringWindowToTop(target);
        let _ = SetForegroundWindow(target);
        let _ = SetActiveWindow(target);
        let _ = SetFocus(Some(target));
    }
}

/// Reads a string property value from an `IPropertyStore`, returning `None` if missing or empty.
pub fn read_property_store_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    let raw = unsafe { store.GetValue(key).ok()? };
    let owned = OwnedPropVariant(raw);
    let vt = unsafe { owned.0.Anonymous.Anonymous.vt };
    if vt == VT_EMPTY || vt == VT_NULL {
        return None;
    }
    let mut buf = [0u16; 1024];
    unsafe {
        PropVariantToString(&owned.0, &mut buf).ok()?;
    }
    let s = wide_slice_to_string(&buf);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Resolves Windows indirect resource strings (`@dll,-id`) via `SHLoadIndirectString`.
/// Non-resource strings and resolution failures fall back to the trimmed original string.
pub fn resolve_indirect_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with('@') {
        return trimmed.to_string();
    }
    let wide = to_wide_null(trimmed);
    let mut out = [0u16; 512];
    let ok = unsafe { SHLoadIndirectString(PCWSTR(wide.as_ptr()), &mut out, None).is_ok() };
    if ok {
        let decoded = wide_slice_to_string(&out);
        let resolved = decoded.trim();
        if !resolved.is_empty() {
            return resolved.to_string();
        }
    }
    trimmed.to_string()
}

/// Reads `PKEY_AppUserModel_RelaunchCommand`, `PKEY_AppUserModel_ID`, and
/// `PKEY_AppUserModel_RelaunchDisplayNameResource` from a window's `IPropertyStore`.
pub fn read_window_app_properties(hwnd: HWND) -> WindowAppProperties {
    if hwnd.is_invalid() {
        return WindowAppProperties::default();
    }
    let Ok(store) = (unsafe { SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) }) else {
        return WindowAppProperties::default();
    };
    let relaunch_command = read_property_store_string(&store, &PKEY_AppUserModel_RelaunchCommand);
    let app_user_model_id = read_property_store_string(&store, &PKEY_AppUserModel_ID);
    let relaunch_display_name_resource =
        read_property_store_string(&store, &PKEY_AppUserModel_RelaunchDisplayNameResource);
    WindowAppProperties {
        relaunch_command,
        app_user_model_id,
        relaunch_display_name_resource,
    }
}

/// Returns `true` when `aumid` matches the UWP PackageFamilyName!ApplicationId format.
pub fn is_uwp_aumid(aumid: &str) -> bool {
    let trimmed = aumid.trim();
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.chars().any(char::is_whitespace)
    {
        return false;
    }
    let Some((pkg_family, app_id)) = trimmed.split_once('!') else {
        return false;
    };
    if pkg_family.is_empty() || app_id.is_empty() || app_id.contains('!') {
        return false;
    }
    let Some((_, publisher_id)) = pkg_family.rsplit_once('_') else {
        return false;
    };
    publisher_id.len() == 13 && publisher_id.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Special fallback for Git Bash / MSYS2 Mintty: when `exe_path` ends with
/// `\usr\bin\mintty.exe` and `..\..\git-bash.exe` exists relative to `\usr\bin`,
/// returns that `git-bash.exe` path instead of bare `mintty.exe`.
pub fn resolve_mintty_git_bash<F: Fn(&Path) -> bool>(exe_path: &str, exists: F) -> Option<String> {
    let trimmed = exe_path.trim().trim_matches('"');
    let norm = normalize_exe_path(trimmed);
    if !norm.ends_with("\\usr\\bin\\mintty.exe") {
        return None;
    }
    let p = Path::new(trimmed);
    // ...\usr\bin\mintty.exe -> ...\usr\bin -> ...\usr -> <git_root>
    let git_root = p.parent()?.parent()?.parent()?;
    let candidate = git_root.join("git-bash.exe");
    if exists(&candidate) {
        Some(candidate.to_string_lossy().to_string())
    } else {
        None
    }
}

/// Determines the preferred launch/pin command for a window:
/// 1. `PKEY_AppUserModel_RelaunchCommand`
/// 2. UWP `PKEY_AppUserModel_ID` -> `shell:AppsFolder\<AUMID>`
/// 3. Git Bash Mintty fallback -> `..\..\git-bash.exe`
/// 4. Raw executable path
pub fn resolve_launch_command<F: Fn(&Path) -> bool>(
    props: &WindowAppProperties,
    exe_path: Option<&str>,
    exists: F,
) -> Option<String> {
    if let Some(cmd) = props
        .relaunch_command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(cmd.to_string());
    }
    if let Some(aumid) = props
        .app_user_model_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && is_uwp_aumid(s))
    {
        return Some(format!("shell:AppsFolder\\{aumid}"));
    }
    if let Some(exe) = exe_path.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(git_bash) = resolve_mintty_git_bash(exe, exists) {
            return Some(git_bash);
        }
        return Some(exe.to_string());
    }
    None
}

pub fn resolve_launch_command_fs(
    props: &WindowAppProperties,
    exe_path: Option<&str>,
) -> Option<String> {
    resolve_launch_command(props, exe_path, |p| p.is_file())
}

fn ends_with_known_exec_ext(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    KNOWN_EXEC_EXTS.iter().any(|ext| lower.ends_with(ext))
}

/// Splits a launch command line into `(program, optional_arguments)`.
pub fn split_command_line(command: &str) -> Option<(String, Option<String>)> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.to_ascii_lowercase().starts_with("shell:appsfolder\\") {
        return Some(("explorer.exe".to_string(), Some(trimmed.to_string())));
    }

    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end_quote) = rest.find('"') {
            let program = rest[..end_quote].trim();
            let args = rest[end_quote + 1..].trim();
            if program.is_empty() {
                return None;
            }
            return Some((
                program.to_string(),
                if args.is_empty() {
                    None
                } else {
                    Some(args.to_string())
                },
            ));
        }
    }

    if ends_with_known_exec_ext(trimmed) || !trimmed.chars().any(char::is_whitespace) {
        return Some((trimmed.to_string(), None));
    }

    let lower = trimmed.to_ascii_lowercase();
    let mut best_split: Option<usize> = None;
    for ext in KNOWN_EXEC_EXTS {
        let mut search_from = 0;
        while let Some(pos) = lower[search_from..].find(ext) {
            let abs_end = search_from + pos + ext.len();
            if abs_end == lower.len()
                || lower[abs_end..]
                    .chars()
                    .next()
                    .is_some_and(char::is_whitespace)
            {
                best_split = Some(best_split.map_or(abs_end, |cur| cur.min(abs_end)));
                break;
            }
            search_from = abs_end;
        }
    }

    if let Some(split_at) = best_split {
        let program = trimmed[..split_at].trim();
        let args = trimmed[split_at..].trim();
        if !program.is_empty() {
            return Some((
                program.to_string(),
                if args.is_empty() {
                    None
                } else {
                    Some(args.to_string())
                },
            ));
        }
    }

    match trimmed.find(char::is_whitespace) {
        Some(idx) => {
            let program = trimmed[..idx].trim();
            let args = trimmed[idx..].trim();
            if program.is_empty() {
                None
            } else {
                Some((
                    program.to_string(),
                    if args.is_empty() {
                        None
                    } else {
                        Some(args.to_string())
                    },
                ))
            }
        }
        None => Some((trimmed.to_string(), None)),
    }
}

/// Normalizes a launch target (executable path, quoted `RelaunchCommand`, or
/// `shell:AppsFolder\<AUMID>`) for reliable deduplication and pin matching.
pub fn normalize_launch_id(command: &str) -> String {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.to_ascii_lowercase().starts_with("shell:appsfolder\\") {
        return trimmed.replace('/', "\\").to_lowercase();
    }
    match split_command_line(trimmed) {
        Some((prog, Some(args))) => format!(
            "{} {}",
            normalize_exe_path(&prog),
            args.trim().to_lowercase()
        ),
        Some((prog, None)) => normalize_exe_path(&prog),
        None => normalize_exe_path(trimmed),
    }
}

/// Extracts a readable label from a launch target (exe path, command line, or AppsFolder AUMID).
pub fn display_name_from_launch_target(target: &str) -> String {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return "App".to_string();
    }
    if let Some(rest) = trimmed
        .strip_prefix("shell:AppsFolder\\")
        .or_else(|| trimmed.strip_prefix("shell:appsfolder\\"))
    {
        let pkg = rest.split('!').next().unwrap_or(rest);
        let short = pkg.split('_').next().unwrap_or(pkg);
        let name = short.rsplit('.').next().unwrap_or(short).trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    match split_command_line(trimmed) {
        Some((prog, _)) => display_name_from_path(&prog),
        None => display_name_from_path(trimmed),
    }
}

fn make_key_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if key_up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Synthesizes a single virtual key tap (`key down` + `key up`).
pub fn send_key_tap(vk: VIRTUAL_KEY) {
    let inputs = [make_key_input(vk, false), make_key_input(vk, true)];
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    debug!(vk = vk.0, sent, "Sent virtual key tap");
}

/// Synthesizes a single Escape key tap (`VK_ESCAPE`) to dismiss active shell overlays.
pub fn send_escape_key() {
    send_key_tap(VK_ESCAPE);
}

/// Synthesizes a single Left Windows key tap (`VK_LWIN`).
pub fn send_win_key() {
    let inputs = [make_key_input(VK_LWIN, false), make_key_input(VK_LWIN, true)];
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    debug!(sent, "Sent VK_LWIN");
}

/// Synthesizes a `Win + <vk>` chord (e.g., `Win+S` for Search, `Win+Tab` for Task View).
pub fn send_win_combo(vk: VIRTUAL_KEY) {
    let inputs = [
        make_key_input(VK_LWIN, false),
        make_key_input(vk, false),
        make_key_input(vk, true),
        make_key_input(VK_LWIN, true),
    ];
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    debug!(vk = vk.0, sent, "Sent Win+<vk> combo");
}

/// Launches an application, `RelaunchCommand`, or `shell:AppsFolder\<AUMID>` target via
/// `ShellExecuteW("open", program, args, ...)`.
pub fn launch_command(command: &str) {
    let Some((program, args)) = split_command_line(command) else {
        return;
    };
    let prog_wide = to_wide_null(&program);
    let args_wide = args.as_deref().map(to_wide_null);
    let args_ptr = args_wide
        .as_ref()
        .map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
    debug!(%program, ?args, "Launching command via ShellExecuteW");
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(prog_wide.as_ptr()),
            args_ptr,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Normalizes an executable path for case-insensitive matching and deduplication.
pub fn normalize_exe_path(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// Extracts a human-friendly display label from an executable path (file stem).
pub fn display_name_from_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return "App".to_string();
    }
    Path::new(trimmed)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_and_display_name() {
        assert_eq!(
            normalize_exe_path("  C:/Windows/System32/Notepad.EXE "),
            "c:\\windows\\system32\\notepad.exe"
        );
        assert_eq!(
            display_name_from_path("C:\\Windows\\System32\\notepad.exe"),
            "notepad"
        );
        assert_eq!(display_name_from_path(""), "App");
    }

    #[test]
    fn uwp_aumid_detection() {
        assert!(is_uwp_aumid(
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
        ));
        assert!(is_uwp_aumid(
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"
        ));
        assert!(!is_uwp_aumid("C:\\Program Files\\Git\\git-bash.exe"));
        assert!(!is_uwp_aumid("MyCustomWin32App"));
        assert!(!is_uwp_aumid("Pkg_short!App"));
        assert!(!is_uwp_aumid("Pkg_8wekyb3d8bbwe!App!Extra"));
    }

    #[test]
    fn mintty_git_bash_fallback() {
        let mintty = "C:\\Program Files\\Git\\usr\\bin\\mintty.exe";
        let resolved = resolve_mintty_git_bash(mintty, |p| {
            p == Path::new("C:\\Program Files\\Git\\git-bash.exe")
        });
        assert_eq!(
            resolved.as_deref(),
            Some("C:\\Program Files\\Git\\git-bash.exe")
        );

        assert_eq!(resolve_mintty_git_bash(mintty, |_| false), None);
        assert_eq!(
            resolve_mintty_git_bash("C:\\msys64\\usr\\bin\\mintty.exe", |_| false),
            None
        );
        assert_eq!(
            resolve_mintty_git_bash("C:\\Windows\\System32\\notepad.exe", |_| true),
            None
        );
    }

    #[test]
    fn launch_command_priority_order() {
        let mintty = Some("C:\\Program Files\\Git\\usr\\bin\\mintty.exe");
        let git_bash_exists = |p: &Path| p == Path::new("C:\\Program Files\\Git\\git-bash.exe");

        // 1. RelaunchCommand wins over AUMID and Mintty fallback.
        let props1 = WindowAppProperties {
            relaunch_command: Some("\"C:\\Program Files\\Git\\git-bash.exe\" --cd-to-home".into()),
            app_user_model_id: Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_launch_command(&props1, mintty, git_bash_exists).as_deref(),
            Some("\"C:\\Program Files\\Git\\git-bash.exe\" --cd-to-home")
        );

        // 2. UWP AUMID wins over exe path.
        let props2 = WindowAppProperties {
            relaunch_command: None,
            app_user_model_id: Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_launch_command(&props2, Some("C:\\Windows\\System32\\ApplicationFrameHost.exe"), |_| false)
                .as_deref(),
            Some("shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App")
        );

        // 3. Git Bash Mintty fallback when RelaunchCommand and UWP AUMID are absent.
        let props3 = WindowAppProperties {
            relaunch_command: None,
            app_user_model_id: Some("GitForWindows.Bash".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_launch_command(&props3, mintty, git_bash_exists).as_deref(),
            Some("C:\\Program Files\\Git\\git-bash.exe")
        );

        // 4. Plain exe fallback.
        assert_eq!(
            resolve_launch_command(&WindowAppProperties::default(), Some("C:\\Apps\\foo.exe"), |_| false)
                .as_deref(),
            Some("C:\\Apps\\foo.exe")
        );
    }

    #[test]
    fn command_line_splitting_and_normalization() {
        assert_eq!(
            split_command_line("\"C:\\Program Files\\Git\\git-bash.exe\" --cd-to-home"),
            Some((
                "C:\\Program Files\\Git\\git-bash.exe".to_string(),
                Some("--cd-to-home".to_string())
            ))
        );
        assert_eq!(
            split_command_line("C:\\Program Files\\Git\\git-bash.exe"),
            Some(("C:\\Program Files\\Git\\git-bash.exe".to_string(), None))
        );
        assert_eq!(
            split_command_line("C:\\Program Files\\App\\tool.exe --flag 1"),
            Some((
                "C:\\Program Files\\App\\tool.exe".to_string(),
                Some("--flag 1".to_string())
            ))
        );
        assert_eq!(
            split_command_line("shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
            Some((
                "explorer.exe".to_string(),
                Some("shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".to_string())
            ))
        );

        assert_eq!(
            normalize_launch_id("\"C:/Program Files/Git/git-bash.exe\""),
            normalize_launch_id("C:\\Program Files\\Git\\git-bash.exe")
        );
        assert_eq!(
            display_name_from_launch_target(
                "shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
            ),
            "WindowsCalculator"
        );
    }
}
