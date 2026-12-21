use std::cell::RefCell;
use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::Once;

use tracing::{debug, warn};
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, FillRect, GetStockObject, InvalidateRect, UpdateWindow, BLACK_BRUSH,
    HBRUSH, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, IsWindow, PostMessageW,
    RegisterClassExW, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    GWLP_USERDATA, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, SWP_HIDEWINDOW, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WM_ERASEBKGND,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::win32::monitor::RectPx;
use crate::win32::WM_APP_TRIGGER_EVENT;

const TRIGGER_CLASS_NAME: PCWSTR = w!("AuraBarEdgeTriggerWindow");
static REGISTER_TRIGGER_CLASS: Once = Once::new();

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
}

/// Thin 2px invisible bottom-edge window used solely in `Hidden` / `Peeking` states to
/// detect when the pointer reaches the monitor edge without competing with visible segments.
pub struct EdgeTriggerWindow {
    hwnd: HWND,
    hmonitor_raw: isize,
    rect: RectPx,
    active: bool,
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
        })
    }

    pub fn set_active(&mut self, active: bool) {
        if self.active == active {
            return;
        }
        self.active = active;
        unsafe {
            if active {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    self.rect.left,
                    self.rect.top,
                    self.rect.width().max(1),
                    self.rect.height().max(1),
                    SWP_SHOWWINDOW | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = InvalidateRect(Some(self.hwnd), None, false);
                let _ = UpdateWindow(self.hwnd);
                debug!(
                    hmonitor = self.hmonitor_raw,
                    left = self.rect.left,
                    top = self.rect.top,
                    width = self.rect.width(),
                    height = self.rect.height(),
                    "EdgeTriggerWindow activated"
                );
            } else {
                let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<TriggerState>;
                if let Some(cell) = ptr.as_ref() {
                    if let Ok(mut st) = cell.try_borrow_mut() {
                        st.is_hovered = false;
                    }
                }
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                debug!(hmonitor = self.hmonitor_raw, "EdgeTriggerWindow hidden");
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
        unsafe {
            let flags = if self.active {
                SWP_SHOWWINDOW | SWP_NOACTIVATE
            } else {
                SWP_NOACTIVATE | SWP_HIDEWINDOW
            };
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                self.rect.left,
                self.rect.top,
                self.rect.width().max(1),
                self.rect.height().max(1),
                flags,
            );
            if self.active {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
                let _ = UpdateWindow(self.hwnd);
            }
        }
    }

    pub fn assert_topmost_if_active(&self) {
        if self.active {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                );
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
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<TriggerState>;
            let emit = ptr.as_ref().and_then(|cell| {
                let mut st = cell.try_borrow_mut().ok()?;
                if st.is_hovered {
                    return None;
                }
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut tme).is_ok() {
                    st.is_hovered = true;
                    Some((st.coordinator_hwnd, st.hmonitor_raw))
                } else {
                    None
                }
            });
            if let Some((coord, hmon)) = emit {
                debug!(hmonitor = hmon, "EdgeTriggerEnter");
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
