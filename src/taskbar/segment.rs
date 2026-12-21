use std::rc::Rc;
use std::sync::Once;

use tracing::warn;
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, HBRUSH, InvalidateRect, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowLongPtrW, IsWindow,
    LoadCursorW, RegisterClassExW, SetWindowLongPtrW, SetWindowPos, ShowWindow, CS_HREDRAW,
    CS_VREDRAW, GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW, MA_NOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE, WM_DPICHANGED, WM_ERASEBKGND, WM_MOUSEACTIVATE,
    WM_PAINT, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::config::{AppearanceConfig, SizePreset};
use crate::render::surface::SegmentSurface;
use crate::render::RenderContext;
use crate::taskbar::layout::SegmentKind;
use crate::win32::dwm::apply_segment_backdrop;
use crate::win32::monitor::RectPx;

const SEGMENT_CLASS_NAME: PCWSTR = w!("AuraBarSegmentWindow");

static REGISTER_SEGMENT_CLASS: Once = Once::new();

fn ensure_segment_class_registered() {
    REGISTER_SEGMENT_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(segment_wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            // Null brush prevents GDI white flashes behind DWM Acrylic.
            hbrBackground: HBRUSH::default(),
            lpszClassName: SEGMENT_CLASS_NAME,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            warn!("RegisterClassExW(AuraBarSegmentWindow) returned 0");
        }
    });
}

struct SegmentState {
    kind: SegmentKind,
    dpi: u32,
    label: String,
    appearance: AppearanceConfig,
    preset: SizePreset,
    render_ctx: Rc<RenderContext>,
    surface: SegmentSurface,
}

/// Independent floating Win32 HWND representing one AuraBar segment pill.
pub struct SegmentWindow {
    hwnd: HWND,
    rect: RectPx,
}

impl SegmentWindow {
    pub fn create(
        kind: SegmentKind,
        rect: RectPx,
        dpi: u32,
        label: String,
        appearance: AppearanceConfig,
        preset: SizePreset,
        render_ctx: Rc<RenderContext>,
    ) -> Result<Self> {
        ensure_segment_class_registered();

        let hinstance = unsafe { GetModuleHandleW(None)? };
        let ex_style = WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE;
        let style = WS_POPUP;

        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                SEGMENT_CLASS_NAME,
                w!("AuraBar"),
                style,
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

        let surface = SegmentSurface::new(
            hwnd,
            rect.width().max(1) as u32,
            rect.height().max(1) as u32,
            dpi,
        );
        let state = Box::new(SegmentState {
            kind,
            dpi: dpi.max(96),
            label,
            appearance: appearance.clone(),
            preset,
            render_ctx,
            surface,
        });
        let raw_state = Box::into_raw(state);
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_state as isize);
        }

        apply_segment_backdrop(hwnd, &appearance);

        let window = Self { hwnd, rect };
        window.invalidate();
        window.show();
        Ok(window)
    }

    pub fn set_rect(&mut self, rect: RectPx, dpi: u32) {
        self.rect = rect;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                rect.width().max(1),
                rect.height().max(1),
                SWP_NOACTIVATE,
            );
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut SegmentState;
            if let Some(state) = ptr.as_mut() {
                state.dpi = dpi.max(96);
                state.surface.resize(
                    rect.width().max(1) as u32,
                    rect.height().max(1) as u32,
                    state.dpi,
                );
            }
        }
        self.invalidate();
    }

    pub fn update_style(&mut self, appearance: &AppearanceConfig, preset: SizePreset) {
        apply_segment_backdrop(self.hwnd, appearance);
        unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut SegmentState;
            if let Some(state) = ptr.as_mut() {
                state.appearance = appearance.clone();
                state.preset = preset;
            }
        }
        self.invalidate();
    }

    pub fn assert_topmost(&self) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    pub fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
    }

    pub fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    pub fn rect(&self) -> RectPx {
        self.rect
    }
}

impl Drop for SegmentWindow {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let raw = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0) as *mut SegmentState;
                let _ = DestroyWindow(self.hwnd);
                if !raw.is_null() {
                    drop(Box::from_raw(raw));
                }
            }
        }
    }
}

unsafe extern "system" fn segment_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _hdc = BeginPaint(hwnd, &mut ps);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SegmentState;
            if let Some(state) = ptr.as_mut() {
                state.surface.paint_stage1_placeholder(
                    &state.render_ctx,
                    state.kind,
                    &state.appearance,
                    state.preset,
                    &state.label,
                );
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SegmentState;
            if let Some(state) = ptr.as_mut() {
                let mut client = RECT::default();
                if GetClientRect(hwnd, &mut client).is_ok() {
                    state.dpi = new_dpi.max(96);
                    state.surface.resize(
                        (client.right - client.left).max(1) as u32,
                        (client.bottom - client.top).max(1) as u32,
                        state.dpi,
                    );
                }
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
