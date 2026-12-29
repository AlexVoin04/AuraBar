use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::mem::size_of;

use tracing::{debug, warn};
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    MonitorFromRect, MonitorFromWindow, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetAncestor, GetDesktopWindow, GetForegroundWindow,
    GetShellWindow, GetWindow, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, IsIconic,
    IsWindow, IsWindowVisible, PostMessageW, CHILDID_SELF, EVENT_OBJECT_CLOAKED,
    EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE,
    EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GA_ROOTOWNER, GWL_EXSTYLE,
    GWL_STYLE, GW_OWNER, OBJID_WINDOW, WINDOWPLACEMENT, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WS_CAPTION, WS_CHILD, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW,
};

use crate::shyness::occlusion::{
    is_classic_start_class, is_control_center_class, is_input_switcher_class,
    is_shell_overlay_host_exe, is_task_view_class, is_task_view_window,
    is_tray_overflow_class, probe_foreground_shell_overlay, ShellOverlayWindowInfo,
};
use crate::win32::window_util::{
    display_name_from_path, is_window_cloaked, normalize_launch_id, process_image_path,
    read_window_app_properties, resolve_launch_command_fs, window_class_name, window_process_id,
    window_title,
};
use crate::win32::WM_APP_WIN_EVENT;

const MAX_QUEUED_EVENTS: usize = 512;

const IGNORED_TASKBAR_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "DV2ControlHost",
    "ImmersiveLauncher",
    "AuraBarSegmentWindow",
    "AuraBarCoordinatorWindow",
    "AuraBarEdgeTriggerWindow",
    "AuraBarPopupMenuWindow",
    "AuraBarMonitorFlyout",
    "AuraBarTooltipWindow",
    "ControlCenterWindow",
    "TopLevelWindowForOverflowXamlIsland",
    "NotifyIconOverflowWindow",
    "Windows.UI.Core.CoreWindow",
    "Shell_InputSwitchTopLevelWindow",
    "InputSwitchWindow",
    "Shell_InputSwitchDismissOverlayWindow",
    "MultitaskingViewFrame",
    "XamlExplorerHostIslandWindow",
    "TaskListThumbnailWnd",
    "ForegroundStaging",
    "ApplicationManager_DesktopShellWindow",
    "EdgeUiInputTopWndClass",
    "NativeHWNDHost",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedWindow {
    pub hwnd_raw: isize,
    pub title: String,
    pub class_name: String,
    pub pid: u32,
    pub exe_path: Option<String>,
    pub launch_command: Option<String>,
    pub app_id: String,
    pub monitor_raw: isize,
    pub is_minimized: bool,
    pub is_active: bool,
    pub order_seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawWinEvent {
    pub event: u32,
    pub hwnd_raw: isize,
}

#[derive(Debug, Default)]
pub struct TrackerDelta {
    pub windows_changed: bool,
    pub destroyed_hwnds: Vec<isize>,
    pub needs_occlusion_check: bool,
    pub location_only: bool,
    pub critical_overlay_event: bool,
    pub foreground_changed: bool,
    pub foreground_overlay: Option<ShellOverlayWindowInfo>,
    pub minimize_changed: bool,
    pub cloak_changed: bool,
    pub show_or_hide_changed: bool,
    pub native_taskbar_resuppressed: bool,
}

thread_local! {
    static WIN_EVENT_TARGET_HWND: Cell<isize> = const { Cell::new(0) };
    static WIN_EVENT_POSTED: Cell<bool> = const { Cell::new(false) };
    static NATIVE_TASKBAR_RESUPPRESSED: Cell<bool> = const { Cell::new(false) };
    static WIN_EVENT_QUEUE: RefCell<VecDeque<RawWinEvent>> = const { RefCell::new(VecDeque::new()) };
}

/// Returns `true` for transient or shell-chrome window classes that can never occlude a monitor
/// and therefore must not trigger an `EnumWindows` occlusion pass on WinEvent bursts.
pub fn is_non_occluding_transient_class(class_name: &str) -> bool {
    let trimmed = class_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("AuraBar"))
        || is_tray_overflow_class(trimmed)
        || crate::win32::failsafe::is_native_taskbar_class(trimmed)
        || matches!(
            trimmed,
            "tooltips_class32" | "SysShadow" | "MSCTFIME UI" | "IME"
        )
}

/// Returns `true` for window classes belonging to critical shell overlays (`Start`, `Search`,
/// `TaskView`, `QuickSettings`, `NotificationCenter`, `InputSwitcher`) that bypass occlusion
/// burst coalescing for 0 ms response.
pub fn is_critical_shell_overlay_class(class_name: &str) -> bool {
    is_classic_start_class(class_name)
        || is_control_center_class(class_name)
        || is_input_switcher_class(class_name)
        || is_task_view_class(class_name)
        || matches!(
            class_name,
            "Windows.UI.Core.CoreWindow" | "XamlExplorerHostIslandWindow"
        )
}

/// Pure helper producing a stable grouping identifier for a window.
pub fn normalize_app_id(launch_or_exe: Option<&str>, class_name: &str, hwnd_raw: isize) -> String {
    if let Some(path) = launch_or_exe {
        let norm = normalize_launch_id(path);
        if !norm.is_empty() {
            return norm;
        }
    }
    if !class_name.is_empty() {
        return format!("class:{}", class_name.to_lowercase());
    }
    format!("hwnd:{hwnd_raw}")
}

struct WinEventHooks(Vec<HWINEVENTHOOK>);

impl WinEventHooks {
    fn install(coordinator_hwnd: HWND) -> Self {
        WIN_EVENT_TARGET_HWND.with(|c| c.set(coordinator_hwnd.0 as isize));
        WIN_EVENT_POSTED.with(|c| c.set(false));
        NATIVE_TASKBAR_RESUPPRESSED.with(|c| c.set(false));
        WIN_EVENT_QUEUE.with(|q| q.borrow_mut().clear());

        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let ranges = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ];

        let mut hooks = Vec::with_capacity(ranges.len());
        for (min_ev, max_ev) in ranges {
            let h = unsafe {
                SetWinEventHook(min_ev, max_ev, None, Some(win_event_proc), 0, 0, flags)
            };
            if h.is_invalid() {
                warn!(min_ev, max_ev, "SetWinEventHook returned invalid handle");
            } else {
                hooks.push(h);
            }
        }
        debug!(installed = hooks.len(), "Installed SetWinEventHook listeners");
        Self(hooks)
    }
}

impl Drop for WinEventHooks {
    fn drop(&mut self) {
        for hook in self.0.drain(..) {
            if !hook.is_invalid() {
                unsafe {
                    let _ = UnhookWinEvent(hook);
                }
            }
        }
        WIN_EVENT_TARGET_HWND.with(|c| c.set(0));
        WIN_EVENT_POSTED.with(|c| c.set(false));
        NATIVE_TASKBAR_RESUPPRESSED.with(|c| c.set(false));
        WIN_EVENT_QUEUE.with(|q| q.borrow_mut().clear());
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    let hwnd_raw = hwnd.0 as isize;
    let target_raw = WIN_EVENT_TARGET_HWND.with(Cell::get);
    if target_raw == 0 {
        return;
    }

    let is_system = matches!(
        event,
        EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_MINIMIZESTART | EVENT_SYSTEM_MINIMIZEEND
    );
    if is_system {
        if id_object != OBJID_WINDOW.0 {
            return;
        }
    } else if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 || hwnd.is_invalid() {
        return;
    }

    if matches!(
        event,
        EVENT_OBJECT_SHOW | EVENT_OBJECT_UNCLOAKED | EVENT_OBJECT_LOCATIONCHANGE
    ) && crate::win32::failsafe::handle_native_taskbar_win_event(hwnd)
    {
        NATIVE_TASKBAR_RESUPPRESSED.with(|f| f.set(true));
        if !WIN_EVENT_POSTED.with(|flag| flag.replace(true)) {
            let target = HWND(target_raw as *mut _);
            let _ = PostMessageW(Some(target), WM_APP_WIN_EVENT, WPARAM(0), LPARAM(0));
        }
        return;
    }

    WIN_EVENT_QUEUE.with(|q| {
        let mut queue = q.borrow_mut();
        if event == EVENT_OBJECT_LOCATIONCHANGE {
            // Coalesce duplicate location-change events for the same window during drag/resize.
            if queue
                .iter()
                .rev()
                .take(16)
                .any(|e| e.event == EVENT_OBJECT_LOCATIONCHANGE && e.hwnd_raw == hwnd_raw)
            {
                return;
            }
        }
        if queue.len() >= MAX_QUEUED_EVENTS {
            queue.pop_front();
        }
        queue.push_back(RawWinEvent { event, hwnd_raw });
    });

    let already_posted = WIN_EVENT_POSTED.with(|flag| flag.replace(true));
    if !already_posted {
        let target = HWND(target_raw as *mut _);
        let _ = PostMessageW(Some(target), WM_APP_WIN_EVENT, WPARAM(0), LPARAM(0));
    }
}

struct UwpChildSearch {
    frame_pid: u32,
    found_core_pid: Option<u32>,
    found_other_pid: Option<u32>,
}

unsafe extern "system" fn uwp_child_enum_proc(child: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut UwpChildSearch);
    let child_pid = window_process_id(child);
    if child_pid != 0 && child_pid != ctx.frame_pid {
        let class_name = window_class_name(child);
        if class_name == "Windows.UI.Core.CoreWindow" {
            ctx.found_core_pid = Some(child_pid);
            return BOOL(0);
        }
        if ctx.found_other_pid.is_none() {
            ctx.found_other_pid = Some(child_pid);
        }
    }
    BOOL(1)
}

fn resolve_uwp_child_pid(frame_hwnd: HWND, frame_pid: u32) -> Option<u32> {
    let mut ctx = UwpChildSearch {
        frame_pid,
        found_core_pid: None,
        found_other_pid: None,
    };
    let ptr = (&mut ctx as *mut UwpChildSearch) as isize;
    unsafe {
        let _ = EnumChildWindows(Some(frame_hwnd), Some(uwp_child_enum_proc), LPARAM(ptr));
    }
    ctx.found_core_pid.or(ctx.found_other_pid)
}

fn resolve_effective_foreground_hwnd() -> isize {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid() {
        return 0;
    }
    let root_owner = unsafe { GetAncestor(fg, GA_ROOTOWNER) };
    if !root_owner.is_invalid() {
        root_owner.0 as isize
    } else {
        fg.0 as isize
    }
}

fn resolve_window_monitor(hwnd: HWND, is_minimized: bool, prev_monitor: Option<isize>) -> isize {
    if is_minimized {
        let mut wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if unsafe { GetWindowPlacement(hwnd, &mut wp).is_ok() } {
            let hmon = unsafe { MonitorFromRect(&wp.rcNormalPosition, MONITOR_DEFAULTTONEAREST) };
            if !hmon.is_invalid() {
                return hmon.0 as isize;
            }
        }
        if let Some(prev) = prev_monitor {
            return prev;
        }
    }
    unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize }
}

fn inspect_taskbar_window(
    hwnd: HWND,
    our_pid: u32,
    shell_hwnd: HWND,
    desktop_hwnd: HWND,
    prev: Option<&TrackedWindow>,
    active_hwnd_raw: isize,
    order_seq: u64,
) -> Option<TrackedWindow> {
    if hwnd.is_invalid() || hwnd == shell_hwnd || hwnd == desktop_hwnd {
        return None;
    }
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return None;
    }
    if !unsafe { IsWindowVisible(hwnd).as_bool() } {
        return None;
    }

    let pid = window_process_id(hwnd);
    if pid == 0 || pid == our_pid {
        return None;
    }

    let class_name = window_class_name(hwnd);
    if IGNORED_TASKBAR_CLASSES.contains(&class_name.as_str()) || is_classic_start_class(&class_name)
    {
        return None;
    }
    if is_task_view_window(hwnd) {
        return None;
    }

    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    if (style & WS_CHILD.0) != 0 {
        return None;
    }

    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    let is_app = (ex_style & WS_EX_APPWINDOW.0) != 0;
    let is_tool = (ex_style & WS_EX_TOOLWINDOW.0) != 0;
    let is_noactivate = (ex_style & WS_EX_NOACTIVATE.0) != 0;
    if (is_tool || is_noactivate) && !is_app {
        return None;
    }

    let owner = unsafe { GetWindow(hwnd, GW_OWNER) }.unwrap_or_default();
    if !owner.is_invalid() && !is_app {
        return None;
    }

    if is_window_cloaked(hwnd) {
        return None;
    }

    let is_minimized = unsafe { IsIconic(hwnd).as_bool() };
    if !is_minimized {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect).is_err() } {
            return None;
        }
        if rect.right - rect.left <= 0 || rect.bottom - rect.top <= 0 {
            return None;
        }
    }

    let raw_title = window_title(hwnd);
    let is_uwp_frame = class_name == "ApplicationFrameWindow";

    let (effective_pid, exe_path) = if is_uwp_frame {
        match resolve_uwp_child_pid(hwnd, pid) {
            Some(child_pid) => (child_pid, process_image_path(child_pid)),
            None if is_minimized => {
                if let Some(p) = prev {
                    (p.pid, p.exe_path.clone())
                } else {
                    (pid, process_image_path(pid))
                }
            }
            None => {
                // Skip empty ghost ApplicationFrameWindow hosts.
                if raw_title.trim().is_empty() {
                    return None;
                }
                (pid, process_image_path(pid))
            }
        }
    } else if let Some(p) = prev.filter(|p| p.pid == pid && p.exe_path.is_some()) {
        (pid, p.exe_path.clone())
    } else {
        (pid, process_image_path(pid))
    };

    if is_shell_overlay_host_exe(exe_path.as_deref()) {
        return None;
    }

    if raw_title.trim().is_empty() && (style & WS_CAPTION.0) == 0 && !is_app {
        return None;
    }

    let hwnd_raw = hwnd.0 as isize;
    let title = if raw_title.trim().is_empty() {
        exe_path
            .as_deref()
            .map(display_name_from_path)
            .unwrap_or_else(|| class_name.clone())
    } else {
        raw_title
    };

    let launch_command = if let Some(p) =
        prev.filter(|p| p.pid == effective_pid && p.exe_path == exe_path && p.launch_command.is_some())
    {
        p.launch_command.clone()
    } else {
        let props = read_window_app_properties(hwnd);
        resolve_launch_command_fs(&props, exe_path.as_deref())
    };

    let app_id = if is_uwp_frame && is_minimized && prev.is_some() {
        prev.expect("checked Some").app_id.clone()
    } else {
        normalize_app_id(
            launch_command.as_deref().or(exe_path.as_deref()),
            &class_name,
            hwnd_raw,
        )
    };

    let monitor_raw = resolve_window_monitor(hwnd, is_minimized, prev.map(|p| p.monitor_raw));

    Some(TrackedWindow {
        hwnd_raw,
        title,
        class_name,
        pid: effective_pid,
        exe_path,
        launch_command,
        app_id,
        monitor_raw,
        is_minimized,
        is_active: hwnd_raw == active_hwnd_raw,
        order_seq,
    })
}

struct EnumWindowsCtx {
    our_pid: u32,
    shell_hwnd: HWND,
    desktop_hwnd: HWND,
    active_hwnd_raw: isize,
    prev_map: HashMap<isize, TrackedWindow>,
    next_seq: u64,
    out: Vec<TrackedWindow>,
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut EnumWindowsCtx);
    let hwnd_raw = hwnd.0 as isize;
    let prev = ctx.prev_map.get(&hwnd_raw);
    let seq = match prev {
        Some(p) => p.order_seq,
        None => {
            let s = ctx.next_seq;
            ctx.next_seq += 1;
            s
        }
    };
    if let Some(win) = inspect_taskbar_window(
        hwnd,
        ctx.our_pid,
        ctx.shell_hwnd,
        ctx.desktop_hwnd,
        prev,
        ctx.active_hwnd_raw,
        seq,
    ) {
        ctx.out.push(win);
    }
    BOOL(1)
}

/// Tracks open taskbar-eligible top-level windows using `EnumWindows` + `SetWinEventHook`.
pub struct WindowTracker {
    _hooks: WinEventHooks,
    our_pid: u32,
    by_hwnd: HashMap<isize, TrackedWindow>,
    sorted: Vec<TrackedWindow>,
    active_hwnd_raw: isize,
    last_non_aurabar_fg_hwnd_raw: isize,
    next_seq: u64,
}

/// Pure filter deciding whether a foreground window may update `last_non_aurabar_fg_hwnd_raw`.
/// Rejects AuraBar's own process, native taskbar/tray hosts, popup menus (`#32768`,
/// `Xaml_WindowedPopupClass`), tooltips (`tooltips_class32`), desktop (`Progman`/`WorkerW`),
/// `AuraBar*` classes, and Windows shell overlay hosts.
pub fn should_record_last_non_aurabar_foreground(
    hwnd_raw: isize,
    pid: u32,
    our_pid: u32,
    class_name: &str,
    exe_path: Option<&str>,
) -> bool {
    if hwnd_raw == 0 || pid == 0 || pid == our_pid {
        return false;
    }
    if crate::win32::failsafe::is_native_taskbar_class(class_name)
        || crate::tray::layout_lang::is_ignored_layout_window_class(class_name)
    {
        return false;
    }
    if is_shell_overlay_host_exe(exe_path) {
        return false;
    }
    true
}

impl WindowTracker {
    pub fn new(coordinator_hwnd: HWND) -> Self {
        let hooks = WinEventHooks::install(coordinator_hwnd);
        let mut tracker = Self {
            _hooks: hooks,
            our_pid: unsafe { GetCurrentProcessId() },
            by_hwnd: HashMap::new(),
            sorted: Vec::new(),
            active_hwnd_raw: 0,
            last_non_aurabar_fg_hwnd_raw: 0,
            next_seq: 1,
        };
        tracker.rescan_all();
        tracker
    }

    fn update_last_non_aurabar_foreground(&mut self) {
        if crate::shyness::occlusion::is_overflow_donor_probe_active() {
            return;
        }
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_invalid() {
            return;
        }
        let pid = window_process_id(fg);
        let cls = window_class_name(fg);
        let exe = if pid != 0 && pid != self.our_pid {
            process_image_path(pid)
        } else {
            None
        };
        if !should_record_last_non_aurabar_foreground(
            fg.0 as isize,
            pid,
            self.our_pid,
            &cls,
            exe.as_deref(),
        ) {
            return;
        }
        self.last_non_aurabar_fg_hwnd_raw = fg.0 as isize;
    }

    /// Drains all queued out-of-context WinEvents and re-arms the posted notification flag.
    pub fn drain_queued_events() -> Vec<RawWinEvent> {
        WIN_EVENT_POSTED.with(|flag| flag.set(false));
        WIN_EVENT_QUEUE.with(|q| q.borrow_mut().drain(..).collect())
    }

    /// Returns and clears whether a native taskbar window was reactively re-suppressed
    /// inside `win_event_proc` since the previous drain.
    pub fn take_native_taskbar_resuppressed() -> bool {
        NATIVE_TASKBAR_RESUPPRESSED.with(|f| f.replace(false))
    }

    /// Performs a full `EnumWindows` scan while preserving existing window ordering.
    pub fn rescan_all(&mut self) {
        let active_hwnd_raw = resolve_effective_foreground_hwnd();
        self.active_hwnd_raw = active_hwnd_raw;
        self.update_last_non_aurabar_foreground();

        let mut ctx = EnumWindowsCtx {
            our_pid: self.our_pid,
            shell_hwnd: unsafe { GetShellWindow() },
            desktop_hwnd: unsafe { GetDesktopWindow() },
            active_hwnd_raw,
            prev_map: std::mem::take(&mut self.by_hwnd),
            next_seq: self.next_seq,
            out: Vec::new(),
        };
        let ptr = (&mut ctx as *mut EnumWindowsCtx) as isize;
        unsafe {
            let _ = EnumWindows(Some(enum_windows_proc), LPARAM(ptr));
        }
        self.next_seq = ctx.next_seq;
        ctx.out.sort_by_key(|w| w.order_seq);

        let mut new_map = HashMap::with_capacity(ctx.out.len());
        for w in &ctx.out {
            new_map.insert(w.hwnd_raw, w.clone());
        }
        self.by_hwnd = new_map;
        self.sorted = ctx.out;
    }

    fn rebuild_sorted(&mut self) {
        self.sorted.clear();
        self.sorted.extend(self.by_hwnd.values().cloned());
        self.sorted.sort_by_key(|w| w.order_seq);
    }

    fn update_active_flags(&mut self, new_active: isize) -> bool {
        if self.active_hwnd_raw == new_active {
            return false;
        }
        self.active_hwnd_raw = new_active;
        let mut changed = false;
        for w in self.by_hwnd.values_mut() {
            let should_be_active = w.hwnd_raw == new_active;
            if w.is_active != should_be_active {
                w.is_active = should_be_active;
                changed = true;
            }
        }
        changed
    }

    /// Incrementally processes a batch of raw `SetWinEventHook` events.
    pub fn process_events(&mut self, events: &[RawWinEvent]) -> TrackerDelta {
        let mut delta = TrackerDelta::default();
        if events.is_empty() {
            return delta;
        }

        let shell_hwnd = unsafe { GetShellWindow() };
        let desktop_hwnd = unsafe { GetDesktopWindow() };
        let mut all_location_only = true;

        for ev in events {
            match ev.event {
                EVENT_OBJECT_DESTROY => {
                    if ev.hwnd_raw != 0 {
                        delta.destroyed_hwnds.push(ev.hwnd_raw);
                        if self.by_hwnd.remove(&ev.hwnd_raw).is_some() {
                            delta.windows_changed = true;
                            all_location_only = false;
                            delta.needs_occlusion_check = true;
                        } else {
                            let cls = window_class_name(HWND(ev.hwnd_raw as *mut _));
                            if !is_non_occluding_transient_class(&cls) {
                                all_location_only = false;
                                delta.needs_occlusion_check = true;
                                if is_critical_shell_overlay_class(&cls) {
                                    delta.critical_overlay_event = true;
                                }
                            }
                        }
                    }
                }
                EVENT_SYSTEM_FOREGROUND => {
                    all_location_only = false;
                    delta.needs_occlusion_check = true;
                    delta.foreground_changed = true;
                    if let Some(overlay_info) = probe_foreground_shell_overlay(None) {
                        debug!(
                            overlay = ?overlay_info.overlay,
                            hwnd = format_args!("0x{:X}", overlay_info.hwnd_raw),
                            process = %overlay_info.process_name,
                            class = %overlay_info.class_name,
                            rect = ?overlay_info.rect,
                            "EVENT_SYSTEM_FOREGROUND matched shell overlay directly"
                        );
                        delta.critical_overlay_event = true;
                        delta.foreground_overlay = Some(overlay_info);
                    } else {
                        self.update_last_non_aurabar_foreground();
                    }
                    let fg = resolve_effective_foreground_hwnd();
                    if self.update_active_flags(fg) {
                        delta.windows_changed = true;
                    }
                    if fg != 0 && !self.by_hwnd.contains_key(&fg) {
                        let hwnd = HWND(fg as *mut _);
                        let seq = self.next_seq;
                        if let Some(win) = inspect_taskbar_window(
                            hwnd,
                            self.our_pid,
                            shell_hwnd,
                            desktop_hwnd,
                            None,
                            self.active_hwnd_raw,
                            seq,
                        ) {
                            self.next_seq += 1;
                            self.by_hwnd.insert(fg, win);
                            delta.windows_changed = true;
                        }
                    }
                }
                EVENT_OBJECT_HIDE | EVENT_OBJECT_CLOAKED => {
                    let removed = ev.hwnd_raw != 0 && self.by_hwnd.remove(&ev.hwnd_raw).is_some();
                    if removed {
                        delta.windows_changed = true;
                    }
                    let cls = if ev.hwnd_raw != 0 {
                        window_class_name(HWND(ev.hwnd_raw as *mut _))
                    } else {
                        String::new()
                    };
                    if removed || !is_non_occluding_transient_class(&cls) {
                        all_location_only = false;
                        delta.needs_occlusion_check = true;
                        if ev.event == EVENT_OBJECT_HIDE {
                            delta.show_or_hide_changed = true;
                        } else {
                            delta.cloak_changed = true;
                        }
                        if is_critical_shell_overlay_class(&cls) {
                            delta.critical_overlay_event = true;
                        }
                    }
                }
                EVENT_OBJECT_NAMECHANGE => {
                    // Title changes never alter monitor occlusion or overlay geometry.
                    if ev.hwnd_raw != 0 && self.by_hwnd.contains_key(&ev.hwnd_raw) {
                        let hwnd = HWND(ev.hwnd_raw as *mut _);
                        let prev = self.by_hwnd.get(&ev.hwnd_raw);
                        let seq = prev.map(|p| p.order_seq).unwrap_or(self.next_seq);
                        if let Some(updated) = inspect_taskbar_window(
                            hwnd,
                            self.our_pid,
                            shell_hwnd,
                            desktop_hwnd,
                            prev,
                            self.active_hwnd_raw,
                            seq,
                        ) {
                            if prev != Some(&updated) {
                                self.by_hwnd.insert(ev.hwnd_raw, updated);
                                delta.windows_changed = true;
                            }
                        }
                    }
                }
                EVENT_OBJECT_CREATE
                | EVENT_OBJECT_SHOW
                | EVENT_OBJECT_UNCLOAKED
                | EVENT_SYSTEM_MINIMIZESTART
                | EVENT_SYSTEM_MINIMIZEEND => {
                    if ev.hwnd_raw == 0 {
                        continue;
                    }
                    let hwnd = HWND(ev.hwnd_raw as *mut _);
                    let cls = window_class_name(hwnd);
                    if is_non_occluding_transient_class(&cls) {
                        continue;
                    }
                    if ev.event == EVENT_OBJECT_CREATE && !unsafe { IsWindowVisible(hwnd).as_bool() }
                    {
                        continue;
                    }
                    all_location_only = false;
                    delta.needs_occlusion_check = true;
                    if is_critical_shell_overlay_class(&cls) {
                        delta.critical_overlay_event = true;
                    }
                    if ev.event == EVENT_OBJECT_SHOW {
                        delta.show_or_hide_changed = true;
                    }
                    if ev.event == EVENT_OBJECT_UNCLOAKED {
                        delta.cloak_changed = true;
                    }
                    if matches!(ev.event, EVENT_SYSTEM_MINIMIZESTART | EVENT_SYSTEM_MINIMIZEEND) {
                        delta.minimize_changed = true;
                    }
                    let prev = self.by_hwnd.get(&ev.hwnd_raw);
                    let seq = prev.map(|p| p.order_seq).unwrap_or(self.next_seq);
                    match inspect_taskbar_window(
                        hwnd,
                        self.our_pid,
                        shell_hwnd,
                        desktop_hwnd,
                        prev,
                        self.active_hwnd_raw,
                        seq,
                    ) {
                        Some(updated) => {
                            let is_new = prev.is_none();
                            let differs = prev.map(|p| p != &updated).unwrap_or(true);
                            if is_new {
                                self.next_seq += 1;
                            }
                            if differs {
                                self.by_hwnd.insert(ev.hwnd_raw, updated);
                                delta.windows_changed = true;
                            }
                        }
                        None => {
                            if self.by_hwnd.remove(&ev.hwnd_raw).is_some() {
                                delta.windows_changed = true;
                            }
                        }
                    }
                }
                EVENT_OBJECT_LOCATIONCHANGE => {
                    if ev.hwnd_raw != 0 {
                        let cls = window_class_name(HWND(ev.hwnd_raw as *mut _));
                        if is_non_occluding_transient_class(&cls) {
                            continue;
                        }
                        delta.needs_occlusion_check = true;
                        if is_input_switcher_class(&cls) {
                            all_location_only = false;
                            delta.show_or_hide_changed = true;
                            delta.critical_overlay_event = true;
                        }
                    } else {
                        delta.needs_occlusion_check = true;
                    }
                    if let Some(prev) = self.by_hwnd.get(&ev.hwnd_raw) {
                        let hwnd = HWND(ev.hwnd_raw as *mut _);
                        if !prev.is_minimized && unsafe { IsWindowVisible(hwnd).as_bool() } {
                            let new_mon = resolve_window_monitor(hwnd, false, Some(prev.monitor_raw));
                            if new_mon != prev.monitor_raw {
                                let mut updated = prev.clone();
                                updated.monitor_raw = new_mon;
                                self.by_hwnd.insert(ev.hwnd_raw, updated);
                                delta.windows_changed = true;
                                all_location_only = false;
                            }
                        }
                    } else if ev.hwnd_raw != 0 {
                        let hwnd = HWND(ev.hwnd_raw as *mut _);
                        if unsafe { IsWindowVisible(hwnd).as_bool() } {
                            let seq = self.next_seq;
                            if let Some(win) = inspect_taskbar_window(
                                hwnd,
                                self.our_pid,
                                shell_hwnd,
                                desktop_hwnd,
                                None,
                                self.active_hwnd_raw,
                                seq,
                            ) {
                                self.next_seq += 1;
                                self.by_hwnd.insert(ev.hwnd_raw, win);
                                delta.windows_changed = true;
                                all_location_only = false;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if delta.windows_changed {
            self.rebuild_sorted();
        }
        delta.location_only = all_location_only && !delta.windows_changed;
        delta
    }

    pub fn windows(&self) -> &[TrackedWindow] {
        &self.sorted
    }

    pub fn active_hwnd_raw(&self) -> isize {
        self.active_hwnd_raw
    }

    pub fn last_foreground_hwnd_raw(&self) -> isize {
        self.last_non_aurabar_fg_hwnd_raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_id_normalization() {
        assert_eq!(
            normalize_app_id(Some("C:/Program Files/App/Foo.EXE"), "MyClass", 42),
            "c:\\program files\\app\\foo.exe"
        );
        assert_eq!(
            normalize_app_id(None, "Notepad", 42),
            "class:notepad"
        );
        assert_eq!(normalize_app_id(Some("   "), "", 99), "hwnd:99");
    }

    #[test]
    fn last_non_aurabar_foreground_filter_rejects_tray_popups_and_aurabar() {
        let our_pid = 4242;
        for cls in [
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "TopLevelWindowForOverflowXamlIsland",
            "NotifyIconOverflowWindow",
            "#32768",
            "Xaml_WindowedPopupClass",
            "tooltips_class32",
            "Progman",
            "WorkerW",
            "AuraBarSegmentWindow",
            "AuraBarPopupMenuWindow",
            "AuraBarOverflowGridWindow",
        ] {
            assert!(
                !should_record_last_non_aurabar_foreground(
                    0x5000,
                    1234,
                    our_pid,
                    cls,
                    Some("C:\\Windows\\explorer.exe"),
                ),
                "class {cls} must never overwrite last_non_aurabar_foreground"
            );
        }

        // Own PID and null HWND are rejected.
        assert!(!should_record_last_non_aurabar_foreground(
            0x5001,
            our_pid,
            our_pid,
            "Notepad",
            Some("C:\\Program Files\\AuraBar\\aurabar.exe"),
        ));
        assert!(!should_record_last_non_aurabar_foreground(
            0,
            1234,
            our_pid,
            "Notepad",
            Some("C:\\Windows\\System32\\notepad.exe"),
        ));

        // Normal user app foreground updates last_non_aurabar_foreground.
        assert!(should_record_last_non_aurabar_foreground(
            0x6001,
            5555,
            our_pid,
            "Notepad",
            Some("C:\\Windows\\System32\\notepad.exe"),
        ));
    }

    #[test]
    fn transient_and_critical_shell_overlay_classifiers() {
        for cls in [
            "tooltips_class32",
            "SysShadow",
            "MSCTFIME UI",
            "IME",
            "TopLevelWindowForOverflowXamlIsland",
            "NotifyIconOverflowWindow",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "AuraBarSegmentWindow",
            "AuraBarTooltipWindow",
        ] {
            assert!(
                is_non_occluding_transient_class(cls),
                "expected {cls} to be filtered as non-occluding transient class"
            );
        }
        assert!(!is_non_occluding_transient_class("Chrome_WidgetWin_1"));
        assert!(!is_non_occluding_transient_class("Windows.UI.Core.CoreWindow"));

        for cls in [
            "Windows.UI.Core.CoreWindow",
            "XamlExplorerHostIslandWindow",
            "ControlCenterWindow",
            "Shell_InputSwitchTopLevelWindow",
            "InputSwitchWindow",
            "MultitaskingViewFrame",
            "DV2ControlHost",
            "ImmersiveLauncher",
        ] {
            assert!(
                is_critical_shell_overlay_class(cls),
                "expected {cls} to bypass burst coalescing"
            );
        }
        assert!(!is_critical_shell_overlay_class("Chrome_WidgetWin_1"));
    }
}
