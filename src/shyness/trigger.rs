use std::cell::RefCell;
use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::Once;
use std::time::Instant;

use tracing::{debug, warn};
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, FillRect, GetStockObject, InvalidateRect, UpdateWindow, BLACK_BRUSH,
    HBRUSH, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_CANCEL, TME_LEAVE, TME_QUERY, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetLayeredWindowAttributes,
    GetWindowLongPtrW, GetWindowRect, IsWindow, IsWindowVisible, PostMessageW, RegisterClassExW,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE,
    GWLP_USERDATA, HWND_TOPMOST, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, MA_NOACTIVATE,
    SWP_FRAMECHANGED, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WM_ERASEBKGND, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT,
    WM_RBUTTONDBLCLK, WM_RBUTTONDOWN, WM_RBUTTONUP, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::win32::monitor::RectPx;
use crate::win32::WM_APP_TRIGGER_EVENT;

const TRIGGER_CLASS_NAME: PCWSTR = w!("AuraBarEdgeTriggerWindow");
static REGISTER_TRIGGER_CLASS: Once = Once::new();

/// Minimum interval (ms) between recovery `EdgeTriggerEnter` emissions when `WM_MOUSEMOVE`
/// arrives while `is_hovered` was stuck `true` and the FSM is still in `Hidden`.
pub const TRIGGER_RECOVERY_COOLDOWN_MS: u64 = 80;

const REQUIRED_TRIGGER_EX_STYLE: isize =
    (WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0 | WS_EX_NOACTIVATE.0 | WS_EX_LAYERED.0) as isize;

/// Pure guard deciding whether `EdgeTriggerWindow` may be activated/shown on a monitor.
/// Always returns `false` while an active fullscreen game/application occupies that monitor.
pub fn should_activate_trigger_window(requested_active: bool, fullscreen_suppressed: bool) -> bool {
    requested_active && !fullscreen_suppressed
}

/// Pure helper enforcing `EdgeTriggerWindow` extended-style invariants:
/// strips `WS_EX_TRANSPARENT` and guarantees `WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_LAYERED`.
pub fn sanitize_trigger_ex_style(cur_ex: isize) -> isize {
    (cur_ex & !(WS_EX_TRANSPARENT.0 as isize)) | REQUIRED_TRIGGER_EX_STYLE
}

/// Pure hit-test checking whether `(x, y)` lies inside `rect` (supports negative monitor coordinates).
pub fn is_point_in_trigger_rect(rect: RectPx, x: i32, y: i32) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

/// Pure recovery guard deciding whether a `WM_MOUSEMOVE` on the trigger strip should emit
/// `EdgeTriggerEnter`. Prevents lost `WM_MOUSELEAVE` messages (e.g. after foreign modal menus
/// or `WS_EX_TRANSPARENT` transitions) from permanently sticking the trigger in `is_hovered = true`.
pub fn should_emit_trigger_enter_on_mousemove(
    is_hovered: bool,
    tme_leave_active: bool,
    fsm_is_hidden: bool,
    cursor_in_trigger: bool,
    elapsed_since_last_enter_ms: Option<u64>,
) -> bool {
    if !cursor_in_trigger {
        return false;
    }
    if !is_hovered || !tme_leave_active {
        return true;
    }
    fsm_is_hidden && elapsed_since_last_enter_ms.is_none_or(|ms| ms >= TRIGGER_RECOVERY_COOLDOWN_MS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerUiEvent {
    pub hmonitor_raw: isize,
    pub entered: bool,
}

thread_local! {
    static TRIGGER_EVENT_QUEUE: RefCell<VecDeque<TriggerUiEvent>> = const { RefCell::new(VecDeque::new()) };
}

pub fn drain_trigger_events() -> Vec<TriggerUiEvent> {
    TRIGGER_EVENT_QUEUE.with(|q| q.borrow_mut().drain(..).collect())
}

fn push_trigger_event(coordinator_hwnd: HWND, event: TriggerUiEvent) {
    TRIGGER_EVENT_QUEUE.with(|q| {
        q.borrow_mut().push_back(event);
    });
    if !coordinator_hwnd.is_invalid() {
        unsafe {
            let _ = PostMessageW(
                Some(coordinator_hwnd),
                WM_APP_TRIGGER_EVENT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn ensure_trigger_class_registered() {
    REGISTER_TRIGGER_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let black_brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(trigger_wnd_proc),
            hInstance: hinstance.into(),
            // Non-null brush + WM_PAINT FillRect ensures Windows 11 DWM hit-tests alpha=1 layered surface.
            hbrBackground: black_brush,
            lpszClassName: TRIGGER_CLASS_NAME,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            warn!("RegisterClassExW(AuraBarEdgeTriggerWindow) returned 0");
        }
    });
}

struct TriggerState {
    hmonitor_raw: isize,
    coordinator_hwnd: HWND,
    is_hovered: bool,
    fsm_is_hidden: bool,
    last_enter_sent_at: Option<Instant>,
}

unsafe fn reset_hover_and_cancel_tracking(hwnd: HWND, fsm_is_hidden: bool) {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<TriggerState>;
    if let Some(cell) = ptr.as_ref() {
        if let Ok(mut st) = cell.try_borrow_mut() {
            st.is_hovered = false;
            st.fsm_is_hidden = fsm_is_hidden;
            st.last_enter_sent_at = None;
        }
    }
    let mut tme = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_CANCEL | TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    let _ = TrackMouseEvent(&mut tme);
}

/// Thin 2px invisible bottom-edge window used solely in `Hidden` / `Peeking` states to
/// detect when the pointer reaches the monitor edge without competing with visible segments.
pub struct EdgeTriggerWindow {
    hwnd: HWND,
    hmonitor_raw: isize,
    rect: RectPx,
    active: bool,
    fullscreen_suppressed: bool,
}

impl EdgeTriggerWindow {
    pub fn create(
        hmonitor_raw: isize,
        coordinator_hwnd: HWND,
        monitor_bounds: RectPx,
        height_px: i32,
    ) -> Result<Self> {
        ensure_trigger_class_registered();

        let h = height_px.clamp(1, 8);
        let rect = RectPx::new(
            monitor_bounds.left,
            monitor_bounds.bottom - h,
            monitor_bounds.right,
            monitor_bounds.bottom,
        );

        let hinstance = unsafe { GetModuleHandleW(None)? };
        // NOTE: Do NOT add WS_EX_TRANSPARENT or use alpha=0; alpha=1/255 with painted content
        // is visually invisible while reliably receiving WM_MOUSEMOVE / WM_MOUSELEAVE hit-tests.
        let ex_style = WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_LAYERED;
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                TRIGGER_CLASS_NAME,
                w!("AuraBarTrigger"),
                WS_POPUP,
                rect.left,
                rect.top,
                rect.width().max(1),
                rect.height().max(1),
                None,
                None,
                Some(hinstance.into()),
                None,
            )?
        };

        if let Err(err) = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA) } {
            warn!(error = %err, "SetLayeredWindowAttributes failed for edge trigger");
        }

        let state = Box::new(RefCell::new(TriggerState {
            hmonitor_raw,
            coordinator_hwnd,
            is_hovered: false,
            fsm_is_hidden: false,
            last_enter_sent_at: None,
        }));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }

        Ok(Self {
            hwnd,
            hmonitor_raw,
            rect,
            active: false,
            fullscreen_suppressed: false,
        })
    }

    unsafe fn ensure_style_and_alpha_invariants(&self) -> bool {
        let cur_ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
        let next_ex = sanitize_trigger_ex_style(cur_ex);
        let ex_changed = next_ex != cur_ex;
        if ex_changed {
            let _ = SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, next_ex);
            debug!(
                hmonitor = self.hmonitor_raw,
                cur_ex = format_args!("0x{cur_ex:X}"),
                next_ex = format_args!("0x{next_ex:X}"),
                "Repaired EdgeTriggerWindow extended style invariants"
            );
        }

        let mut alpha = 0u8;
        let mut lwa_flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        let alpha_ok =
            GetLayeredWindowAttributes(self.hwnd, None, Some(&mut alpha), Some(&mut lwa_flags))
                .is_ok()
                && (lwa_flags.0 & LWA_ALPHA.0) != 0
                && alpha == 1;
        if !alpha_ok {
            if let Err(err) = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), 1, LWA_ALPHA) {
                warn!(error = %err, "SetLayeredWindowAttributes repair failed for edge trigger");
            } else {
                debug!(
                    hmonitor = self.hmonitor_raw,
                    prev_alpha = alpha,
                    prev_flags = lwa_flags.0,
                    "Repaired EdgeTriggerWindow LWA_ALPHA=1 invariant"
                );
            }
        }
        ex_changed
    }

    unsafe fn enforce_hidden_invariants(&self) {
        if self.hwnd.is_invalid() || !IsWindow(Some(self.hwnd)).as_bool() {
            return;
        }
        reset_hover_and_cancel_tracking(self.hwnd, true);
        let ex_changed = self.ensure_style_and_alpha_invariants();
        let mut flags = SWP_SHOWWINDOW | SWP_NOACTIVATE;
        if ex_changed {
            flags |= SWP_FRAMECHANGED;
        }
        let _ = SetWindowPos(
            self.hwnd,
            Some(HWND_TOPMOST),
            self.rect.left,
            self.rect.top,
            self.rect.width().max(1),
            self.rect.height().max(1),
            flags,
        );
        let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        let _ = InvalidateRect(Some(self.hwnd), None, false);
        let _ = UpdateWindow(self.hwnd);
    }

    /// Suppresses or re-enables `EdgeTriggerWindow` for fullscreen games/applications on this
    /// monitor. While `suppressed == true`, the trigger is strictly `SW_HIDE` and NO
    /// `SetWindowPos(..., HWND_TOPMOST | SWP_SHOWWINDOW)` calls are ever issued on it.
    pub fn set_fullscreen_suppressed(&mut self, suppressed: bool) {
        self.fullscreen_suppressed = suppressed;
        if suppressed {
            self.active = false;
            unsafe {
                if !self.hwnd.is_invalid() && IsWindow(Some(self.hwnd)).as_bool() {
                    reset_hover_and_cancel_tracking(self.hwnd, false);
                    if IsWindowVisible(self.hwnd).as_bool() {
                        let _ = ShowWindow(self.hwnd, SW_HIDE);
                    }
                }
            }
            debug!(
                hmonitor = self.hmonitor_raw,
                "EdgeTriggerWindow suppressed (SW_HIDE) for fullscreen monitor"
            );
        }
    }

    pub fn set_active(&mut self, active: bool) {
        let effective = should_activate_trigger_window(active, self.fullscreen_suppressed);
        unsafe {
            if effective {
                // Always enforce invariants on entry to Hidden/active (even if already active)
                // so a missed WM_MOUSELEAVE or Z-order/style drift can never stick the trigger.
                self.active = true;
                self.enforce_hidden_invariants();
                debug!(
                    hmonitor = self.hmonitor_raw,
                    left = self.rect.left,
                    top = self.rect.top,
                    width = self.rect.width(),
                    height = self.rect.height(),
                    "EdgeTriggerWindow activated"
                );
            } else if self.active || IsWindowVisible(self.hwnd).as_bool() {
                self.active = false;
                reset_hover_and_cancel_tracking(self.hwnd, false);
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                debug!(hmonitor = self.hmonitor_raw, "EdgeTriggerWindow hidden");
            }
        }
    }

    pub fn rearm_for_hidden(&mut self) {
        if self.active && !self.fullscreen_suppressed {
            unsafe {
                self.enforce_hidden_invariants();
            }
            debug!(
                hmonitor = self.hmonitor_raw,
                "Re-armed EdgeTriggerWindow invariants on Hidden entry"
            );
        }
    }

    pub fn set_fsm_hidden(&self, is_hidden: bool) {
        if self.hwnd.is_invalid() || !unsafe { IsWindow(Some(self.hwnd)).as_bool() } {
            return;
        }
        if is_hidden && self.active && !self.fullscreen_suppressed {
            unsafe {
                reset_hover_and_cancel_tracking(self.hwnd, true);
            }
            return;
        }
        unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<TriggerState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.fsm_is_hidden = is_hidden;
                }
            }
        }
    }

    pub fn update_bounds(&mut self, monitor_bounds: RectPx, height_px: i32) {
        let h = height_px.clamp(1, 8);
        let new_rect = RectPx::new(
            monitor_bounds.left,
            monitor_bounds.bottom - h,
            monitor_bounds.right,
            monitor_bounds.bottom,
        );
        if self.rect == new_rect {
            return;
        }
        self.rect = new_rect;
        if self.fullscreen_suppressed {
            return;
        }
        unsafe {
            if self.active {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    self.rect.left,
                    self.rect.top,
                    self.rect.width().max(1),
                    self.rect.height().max(1),
                    SWP_SHOWWINDOW | SWP_NOACTIVATE,
                );
                let _ = InvalidateRect(Some(self.hwnd), None, false);
                let _ = UpdateWindow(self.hwnd);
            } else {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    self.rect.left,
                    self.rect.top,
                    self.rect.width().max(1),
                    self.rect.height().max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_HIDEWINDOW,
                );
            }
        }
    }

    pub fn assert_topmost_if_active(&self) {
        if self.active && !self.fullscreen_suppressed {
            unsafe {
                if self.hwnd.is_invalid() || !IsWindow(Some(self.hwnd)).as_bool() {
                    return;
                }
                let ex_changed = self.ensure_style_and_alpha_invariants();
                let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                if !IsWindowVisible(self.hwnd).as_bool() {
                    flags |= SWP_SHOWWINDOW;
                }
                if ex_changed {
                    flags |= SWP_FRAMECHANGED;
                }
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
            }
            debug!(
                hmonitor = self.hmonitor_raw,
                "Re-asserted EdgeTriggerWindow HWND_TOPMOST"
            );
        }
    }
}

impl Drop for EdgeTriggerWindow {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let raw = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0)
                    as *mut RefCell<TriggerState>;
                let _ = DestroyWindow(self.hwnd);
                if !raw.is_null() {
                    drop(Box::from_raw(raw));
                }
            }
        }
    }
}

unsafe extern "system" fn trigger_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN
        | WM_LBUTTONUP
        | WM_LBUTTONDBLCLK
        | WM_RBUTTONDOWN
        | WM_RBUTTONUP
        | WM_RBUTTONDBLCLK
        | WM_MBUTTONDOWN
        | WM_MBUTTONUP => LRESULT(0),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_invalid() {
                let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                let _ = FillRect(hdc, &ps.rcPaint, brush);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let mut wr = RECT::default();
            let mut pt = POINT::default();
            let cursor_in_trigger = GetWindowRect(hwnd, &mut wr).is_ok()
                && GetCursorPos(&mut pt).is_ok()
                && is_point_in_trigger_rect(RectPx::from(wr), pt.x, pt.y);
            if !cursor_in_trigger {
                return LRESULT(0);
            }

            let mut query_tme = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_QUERY,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let tme_leave_active = TrackMouseEvent(&mut query_tme).is_ok()
                && (query_tme.dwFlags.0 & TME_LEAVE.0) != 0;

            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<TriggerState>;
            let emit = ptr.as_ref().and_then(|cell| {
                let mut st = cell.try_borrow_mut().ok()?;
                let elapsed_ms = st
                    .last_enter_sent_at
                    .map(|t| t.elapsed().as_millis() as u64);
                if !should_emit_trigger_enter_on_mousemove(
                    st.is_hovered,
                    tme_leave_active,
                    st.fsm_is_hidden,
                    cursor_in_trigger,
                    elapsed_ms,
                ) {
                    return None;
                }
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut tme).is_ok() {
                    let recovered = st.is_hovered;
                    st.is_hovered = true;
                    st.last_enter_sent_at = Some(Instant::now());
                    Some((st.coordinator_hwnd, st.hmonitor_raw, recovered, tme_leave_active))
                } else {
                    None
                }
            });
            if let Some((coord, hmon, recovered, had_tme)) = emit {
                debug!(
                    hmonitor = hmon,
                    recovered,
                    had_tme,
                    "EdgeTriggerEnter"
                );
                push_trigger_event(
                    coord,
                    TriggerUiEvent {
                        hmonitor_raw: hmon,
                        entered: true,
                    },
                );
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<TriggerState>;
            let emit = ptr.as_ref().and_then(|cell| {
                let mut st = cell.try_borrow_mut().ok()?;
                st.last_enter_sent_at = None;
                if !st.is_hovered {
                    return None;
                }
                st.is_hovered = false;
                Some((st.coordinator_hwnd, st.hmonitor_raw))
            });
            if let Some((coord, hmon)) = emit {
                debug!(hmonitor = hmon, "EdgeTriggerLeave");
                push_trigger_event(
                    coord,
                    TriggerUiEvent {
                        hmonitor_raw: hmon,
                        entered: false,
                    },
                );
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_trigger_ex_style_strips_transparent_and_enforces_required_bits() {
        let corrupted = WS_EX_TRANSPARENT.0 as isize;
        let sanitized = sanitize_trigger_ex_style(corrupted);
        assert_eq!((sanitized as u32) & WS_EX_TRANSPARENT.0, 0);
        assert_ne!((sanitized as u32) & WS_EX_TOOLWINDOW.0, 0);
        assert_ne!((sanitized as u32) & WS_EX_TOPMOST.0, 0);
        assert_ne!((sanitized as u32) & WS_EX_NOACTIVATE.0, 0);
        assert_ne!((sanitized as u32) & WS_EX_LAYERED.0, 0);

        let clean = REQUIRED_TRIGGER_EX_STYLE;
        assert_eq!(sanitize_trigger_ex_style(clean), clean);
    }

    #[test]
    fn trigger_rect_hit_test_supports_negative_multi_monitor_coords() {
        let primary = RectPx::new(0, 1078, 1920, 1080);
        assert!(is_point_in_trigger_rect(primary, 0, 1078));
        assert!(is_point_in_trigger_rect(primary, 1919, 1079));
        assert!(!is_point_in_trigger_rect(primary, 500, 1077));
        assert!(!is_point_in_trigger_rect(primary, 1920, 1079));

        let left_mon = RectPx::new(-1920, 1078, 0, 1080);
        assert!(is_point_in_trigger_rect(left_mon, -1920, 1078));
        assert!(is_point_in_trigger_rect(left_mon, -1, 1079));
        assert!(!is_point_in_trigger_rect(left_mon, 0, 1079));
        assert!(!is_point_in_trigger_rect(left_mon, -100, 1077));
    }

    #[test]
    fn trigger_mousemove_recovers_from_stuck_hover_or_dropped_tme_when_hidden() {
        // Outside trigger rect never emits.
        assert!(!should_emit_trigger_enter_on_mousemove(
            false, false, true, false, None
        ));

        // Normal fresh enter.
        assert!(should_emit_trigger_enter_on_mousemove(
            false, false, true, true, None
        ));

        // Stuck is_hovered == true with TME_LEAVE missing (missed WM_MOUSELEAVE) recovers immediately.
        assert!(should_emit_trigger_enter_on_mousemove(
            true,
            false,
            true,
            true,
            Some(5)
        ));

        // Stuck is_hovered == true while TME_LEAVE still armed and FSM still Hidden:
        // debounces within cooldown, then recovers automatically.
        assert!(!should_emit_trigger_enter_on_mousemove(
            true,
            true,
            true,
            true,
            Some(TRIGGER_RECOVERY_COOLDOWN_MS - 1)
        ));
        assert!(should_emit_trigger_enter_on_mousemove(
            true,
            true,
            true,
            true,
            Some(TRIGGER_RECOVERY_COOLDOWN_MS)
        ));
        assert!(should_emit_trigger_enter_on_mousemove(
            true, true, true, true, None
        ));

        // Already Peeking (fsm_is_hidden == false) with active tracking does NOT spam enter.
        assert!(!should_emit_trigger_enter_on_mousemove(
            true,
            true,
            false,
            true,
            Some(500)
        ));
    }

    #[test]
    fn trigger_activation_is_suppressed_while_fullscreen_active() {
        assert!(!should_activate_trigger_window(true, true));
        assert!(!should_activate_trigger_window(false, true));
        assert!(should_activate_trigger_window(true, false));
        assert!(!should_activate_trigger_window(false, false));
    }
}
