use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::Once;

use tracing::{debug, warn};
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, EndPaint, InvalidateRect, ScreenToClient, UpdateWindow, HBRUSH,
    PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, ReleaseCapture, SetCapture, TrackMouseEvent, TME_CANCEL, TME_LEAVE,
    TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetMessageExtraInfo,
    GetWindowLongPtrW, IsWindow, IsWindowVisible, LoadCursorW, PostMessageW, RegisterClassExW,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, GWL_EXSTYLE,
    GWLP_USERDATA, HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW, MA_NOACTIVATE, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_CAPTURECHANGED, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SIZE, WNDCLASSEXW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::config::{AppearanceConfig, BackdropMode, ResolvedThemePalette, SizePreset};
use crate::monitor::items::{hit_test_monitor_item, MonitorItemLayout, MonitorVisualSnapshot};
use crate::render::icons::IconCache;
use crate::render::surface::SegmentSurface;
use crate::render::RenderContext;
use crate::taskbar::items::{hit_test_center_item, CenterItemLayout, SystemButtonKind};
use crate::taskbar::layout::SegmentKind;
use crate::tray::items::{
    hit_test_tray_item, is_tray_item_active, TrayItemKind, TrayItemLayout, TrayVisualSnapshot,
};
use crate::win32::dpi::{dpi_to_scale, px_to_dip};
use crate::win32::dwm::{apply_segment_shape_and_backdrop, SegmentShapeKey};
use crate::win32::monitor::RectPx;
use crate::win32::{AURABAR_SYNTHETIC_INPUT_TAG, WM_APP_DPI_CHANGED, WM_APP_SEGMENT_EVENT};

const SEGMENT_CLASS_NAME: PCWSTR = w!("AuraBarSegmentWindow");

static REGISTER_SEGMENT_CLASS: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentUiEvent {
    PointerEnter {
        hmonitor_raw: isize,
        kind: SegmentKind,
    },
    PointerLeave {
        hmonitor_raw: isize,
        kind: SegmentKind,
    },
    HoverItemChanged {
        hmonitor_raw: isize,
        kind: SegmentKind,
        item_index: Option<usize>,
    },
    LeftButtonDown {
        hmonitor_raw: isize,
        kind: SegmentKind,
        item_index: Option<usize>,
    },
    RightButtonDown {
        hmonitor_raw: isize,
        kind: SegmentKind,
        item_index: Option<usize>,
    },
    LeftClick {
        hmonitor_raw: isize,
        kind: SegmentKind,
        item_index: usize,
        screen_x: i32,
        screen_y: i32,
    },
    LeftDoubleClick {
        hmonitor_raw: isize,
        kind: SegmentKind,
        item_index: usize,
        screen_x: i32,
        screen_y: i32,
    },
    MiddleClick {
        hmonitor_raw: isize,
        kind: SegmentKind,
        item_index: usize,
        screen_x: i32,
        screen_y: i32,
    },
    RightClick {
        hmonitor_raw: isize,
        kind: SegmentKind,
        item_index: Option<usize>,
        screen_x: i32,
        screen_y: i32,
    },
    MouseWheel {
        hmonitor_raw: isize,
        kind: SegmentKind,
        item_index: usize,
        delta: i16,
    },
}

thread_local! {
    static SEGMENT_EVENT_QUEUE: RefCell<VecDeque<SegmentUiEvent>> = const { RefCell::new(VecDeque::new()) };
}

pub fn drain_segment_events() -> Vec<SegmentUiEvent> {
    SEGMENT_EVENT_QUEUE.with(|q| q.borrow_mut().drain(..).collect())
}

fn push_segment_event(coordinator_hwnd: HWND, event: SegmentUiEvent) {
    SEGMENT_EVENT_QUEUE.with(|q| {
        q.borrow_mut().push_back(event);
    });
    if !coordinator_hwnd.is_invalid() {
        unsafe {
            let _ = PostMessageW(
                Some(coordinator_hwnd),
                WM_APP_SEGMENT_EVENT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn ensure_segment_class_registered() {
    REGISTER_SEGMENT_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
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
    hmonitor_raw: isize,
    coordinator_hwnd: HWND,
    dpi: u32,
    appearance: AppearanceConfig,
    palette: ResolvedThemePalette,
    preset: SizePreset,
    render_ctx: Rc<RenderContext>,
    icon_cache: Rc<RefCell<IconCache>>,
    surface: SegmentSurface,
    left_items: Vec<MonitorItemLayout>,
    monitor_snapshot: MonitorVisualSnapshot,
    items: Vec<CenterItemLayout>,
    right_items: Vec<TrayItemLayout>,
    tray_snapshot: TrayVisualSnapshot,
    separator_x_dip: Option<f32>,
    active_system_button: Option<SystemButtonKind>,
    hovered_idx: Option<usize>,
    pressed_idx: Option<usize>,
    mouse_tracking: bool,
    last_shape_key: Option<SegmentShapeKey>,
}

impl SegmentState {
    fn is_layered(&self) -> bool {
        self.appearance.backdrop == BackdropMode::Solid
    }

    fn take_shape_transition(&mut self) -> Option<(Option<SegmentShapeKey>, SegmentShapeKey)> {
        let next = SegmentShapeKey::from_appearance_and_palette(&self.appearance, &self.palette);
        if self.last_shape_key == Some(next) {
            return None;
        }
        let prev = self.last_shape_key.replace(next);
        Some((prev, next))
    }

    fn paint_current(&mut self) {
        match self.kind {
            SegmentKind::Center => {
                let SegmentState {
                    render_ctx,
                    appearance,
                    palette,
                    preset,
                    items,
                    separator_x_dip,
                    active_system_button,
                    hovered_idx,
                    pressed_idx,
                    icon_cache,
                    surface,
                    ..
                } = self;
                if let Ok(mut cache) = icon_cache.try_borrow_mut() {
                    surface.paint_center_segment(
                        render_ctx,
                        appearance,
                        palette,
                        *preset,
                        items,
                        *separator_x_dip,
                        *active_system_button,
                        *hovered_idx,
                        *pressed_idx,
                        &mut cache,
                    );
                }
            }
            SegmentKind::Right => {
                let SegmentState {
                    render_ctx,
                    appearance,
                    palette,
                    preset,
                    right_items,
                    tray_snapshot,
                    hovered_idx,
                    pressed_idx,
                    surface,
                    ..
                } = self;
                surface.paint_right_segment(
                    render_ctx,
                    appearance,
                    palette,
                    *preset,
                    right_items,
                    tray_snapshot,
                    *hovered_idx,
                    *pressed_idx,
                );
            }
            SegmentKind::Left => {
                let SegmentState {
                    render_ctx,
                    appearance,
                    palette,
                    preset,
                    left_items,
                    monitor_snapshot,
                    hovered_idx,
                    pressed_idx,
                    surface,
                    ..
                } = self;
                surface.paint_left_segment(
                    render_ctx,
                    appearance,
                    palette,
                    *preset,
                    left_items,
                    monitor_snapshot,
                    *hovered_idx,
                    *pressed_idx,
                );
            }
        }
    }
}

/// Repaints a segment window in the appropriate presentation mode:
/// - `LayeredSolid` (`WS_EX_LAYERED` + `ULW_ALPHA`): commits immediately via `UpdateLayeredWindow`
///   because `InvalidateRect` does not trigger `WM_PAINT` for `UpdateLayeredWindow` HWNDs.
/// - Native DWM / SWCA modes: queues standard `WM_PAINT` via `InvalidateRect`.
fn request_segment_repaint(hwnd: HWND) {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }
    let painted_layered = unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
        if let Some(cell) = ptr.as_ref() {
            if let Ok(mut st) = cell.try_borrow_mut() {
                if st.is_layered() {
                    st.paint_current();
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        }
    };
    if !painted_layered {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

/// Pure helper toggling only `WS_EX_TRANSPARENT` on a segment's extended window style
/// (never touches `WS_EX_LAYERED`, preserving both DWM Acrylic and `LayeredSolid` rendering).
pub fn apply_click_through_ex_style(cur_ex: isize, enabled: bool) -> isize {
    if enabled {
        cur_ex | (WS_EX_TRANSPARENT.0 as isize)
    } else {
        cur_ex & !(WS_EX_TRANSPARENT.0 as isize)
    }
}

/// Independent floating Win32 HWND representing one AuraBar segment pill.
pub struct SegmentWindow {
    hwnd: HWND,
    rect: RectPx,
    visible: bool,
    click_through: bool,
    lowered_notopmost: Cell<bool>,
}

impl SegmentWindow {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        kind: SegmentKind,
        hmonitor_raw: isize,
        coordinator_hwnd: HWND,
        rect: RectPx,
        dpi: u32,
        appearance: AppearanceConfig,
        palette: ResolvedThemePalette,
        preset: SizePreset,
        render_ctx: Rc<RenderContext>,
        icon_cache: Rc<RefCell<IconCache>>,
    ) -> Result<Self> {
        Self::create_with_visibility(
            kind,
            hmonitor_raw,
            coordinator_hwnd,
            rect,
            dpi,
            appearance,
            palette,
            preset,
            render_ctx,
            icon_cache,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_with_visibility(
        kind: SegmentKind,
        hmonitor_raw: isize,
        coordinator_hwnd: HWND,
        rect: RectPx,
        dpi: u32,
        appearance: AppearanceConfig,
        palette: ResolvedThemePalette,
        preset: SizePreset,
        render_ctx: Rc<RenderContext>,
        icon_cache: Rc<RefCell<IconCache>>,
        initially_visible: bool,
    ) -> Result<Self> {
        ensure_segment_class_registered();

        let hinstance = unsafe { GetModuleHandleW(None)? };
        let ex_style = if initially_visible {
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE
        } else {
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
        };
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
        let initial_shape_key =
            SegmentShapeKey::from_appearance_and_palette(&appearance, &palette);
        let state = Box::new(RefCell::new(SegmentState {
            kind,
            hmonitor_raw,
            coordinator_hwnd,
            dpi: dpi.max(96),
            appearance: appearance.clone(),
            palette,
            preset,
            render_ctx,
            icon_cache,
            surface,
            left_items: Vec::new(),
            monitor_snapshot: MonitorVisualSnapshot::default(),
            items: Vec::new(),
            right_items: Vec::new(),
            tray_snapshot: TrayVisualSnapshot::default(),
            separator_x_dip: None,
            active_system_button: None,
            hovered_idx: None,
            pressed_idx: None,
            mouse_tracking: false,
            last_shape_key: Some(initial_shape_key),
        }));
        let raw_state = Box::into_raw(state);
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_state as isize);
        }

        apply_segment_shape_and_backdrop(hwnd, None, initial_shape_key);

        let window = Self {
            hwnd,
            rect,
            visible: initially_visible,
            click_through: false,
            lowered_notopmost: Cell::new(false),
        };
        if initially_visible {
            window.invalidate();
            window.show();
        }
        Ok(window)
    }

    /// Immediately hides this segment with `SW_HIDE` without calling `SetWindowPos` or touching
    /// Z-order (used when a fullscreen game/application takes over this monitor).
    pub fn hide_for_fullscreen(&mut self) {
        self.visible = false;
        if self.hwnd.is_invalid() || !unsafe { IsWindow(Some(self.hwnd)).as_bool() } {
            return;
        }
        unsafe {
            if IsWindowVisible(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    /// Updates segment geometry with a vertical slide offset and visibility flag while
    /// avoiding redundant `SetWindowPos` and `ID2D1HwndRenderTarget::Resize` calls.
    pub fn set_rect_with_offset(
        &mut self,
        base_rect: RectPx,
        y_offset_px: i32,
        dpi: u32,
        visible: bool,
    ) {
        let target_rect = RectPx::new(
            base_rect.left,
            base_rect.top + y_offset_px,
            base_rect.right,
            base_rect.bottom + y_offset_px,
        );
        let eff_dpi = dpi.max(96);
        let size_changed =
            target_rect.width() != self.rect.width() || target_rect.height() != self.rect.height();
        let rect_changed = target_rect != self.rect;
        let vis_changed = self.visible != visible;

        let mut dpi_changed = false;
        unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    dpi_changed = state.dpi != eff_dpi;
                    if size_changed || dpi_changed {
                        state.dpi = eff_dpi;
                        state.surface.resize(
                            target_rect.width().max(1) as u32,
                            target_rect.height().max(1) as u32,
                            eff_dpi,
                        );
                    }
                }
            }
        }

        if rect_changed || (vis_changed && visible) {
            unsafe {
                if visible {
                    let z_after = if self.lowered_notopmost.get() {
                        HWND_NOTOPMOST
                    } else {
                        HWND_TOPMOST
                    };
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(z_after),
                        target_rect.left,
                        target_rect.top,
                        target_rect.width().max(1),
                        target_rect.height().max(1),
                        SWP_SHOWWINDOW | SWP_NOACTIVATE,
                    );
                } else {
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        target_rect.left,
                        target_rect.top,
                        target_rect.width().max(1),
                        target_rect.height().max(1),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            self.rect = target_rect;
        }

        if vis_changed {
            self.visible = visible;
            unsafe {
                let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
            }
        }

        if size_changed || dpi_changed || (vis_changed && visible) {
            self.invalidate();
        }
    }

    /// Fast move-only update used during Intelli-Hide slide animations.
    pub fn set_slide_position(&mut self, base_rect: RectPx, y_offset_px: i32, visible: bool) {
        let target_rect = RectPx::new(
            base_rect.left,
            base_rect.top + y_offset_px,
            base_rect.right,
            base_rect.bottom + y_offset_px,
        );
        let vis_changed = self.visible != visible;
        let moved = target_rect.left != self.rect.left || target_rect.top != self.rect.top;

        if moved || (vis_changed && visible) {
            unsafe {
                if visible {
                    let z_after = if self.lowered_notopmost.get() {
                        HWND_NOTOPMOST
                    } else {
                        HWND_TOPMOST
                    };
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(z_after),
                        target_rect.left,
                        target_rect.top,
                        0,
                        0,
                        SWP_NOSIZE | SWP_SHOWWINDOW | SWP_NOACTIVATE,
                    );
                } else {
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        target_rect.left,
                        target_rect.top,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            self.rect = target_rect;
        }

        if vis_changed {
            self.visible = visible;
            unsafe {
                let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
            }
            if visible {
                self.invalidate();
            }
        }
    }

    /// Guarantees the segment is unhidden, placed at `base_rect` shifted by `y_offset_px`,
    /// lifted to `HWND_TOPMOST` (or kept `HWND_NOTOPMOST` while lowered for an external menu),
    /// and repainted (used on `Hidden -> Showing` and `progress == 0`).
    pub fn ensure_visible_topmost(&mut self, base_rect: RectPx, y_offset_px: i32) {
        let target_rect = RectPx::new(
            base_rect.left,
            base_rect.top + y_offset_px,
            base_rect.right,
            base_rect.bottom + y_offset_px,
        );
        self.rect = target_rect;
        self.visible = true;
        let z_after = if self.lowered_notopmost.get() {
            HWND_NOTOPMOST
        } else {
            HWND_TOPMOST
        };
        let is_layered = self.is_layered();
        if is_layered {
            // Commit the layered DIB bitmap BEFORE revealing the window so the first frame is crisp.
            self.paint_now();
        }
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(z_after),
                target_rect.left,
                target_rect.top,
                0,
                0,
                SWP_NOSIZE | SWP_SHOWWINDOW | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            if !is_layered {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
                let _ = UpdateWindow(self.hwnd);
            }
        }
    }

    fn is_layered(&self) -> bool {
        if self.hwnd.is_invalid() || !unsafe { IsWindow(Some(self.hwnd)).as_bool() } {
            return false;
        }
        unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            ptr.as_ref()
                .and_then(|cell| cell.try_borrow().ok())
                .is_some_and(|st| st.is_layered())
        }
    }

    /// Synchronously paints the segment's D2D surface right now (including while `SW_HIDE`, so
    /// the very first visible frame after revealing from `Hidden` already shows fresh state).
    pub fn paint_now(&self) {
        if self.hwnd.is_invalid() || !unsafe { IsWindow(Some(self.hwnd)).as_bool() } {
            return;
        }
        unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.paint_current();
                }
            }
        }
    }

    pub fn is_yielding_zorder(&self) -> bool {
        self.lowered_notopmost.get() || self.click_through
    }

    pub fn set_center_model(
        &mut self,
        items: Vec<CenterItemLayout>,
        separator_x_dip: Option<f32>,
    ) {
        let changed = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let diff = state.items != items || state.separator_x_dip != separator_x_dip;
                    state.items = items;
                    state.separator_x_dip = separator_x_dip;
                    if let Some(h) = state.hovered_idx {
                        if h >= state.items.len() {
                            state.hovered_idx = None;
                        }
                    }
                    if let Some(p) = state.pressed_idx {
                        if p >= state.items.len() {
                            state.pressed_idx = None;
                        }
                    }
                    diff
                } else {
                    false
                }
            } else {
                false
            }
        };
        if changed {
            self.invalidate();
        }
    }

    pub fn set_active_system_button(&mut self, active: Option<SystemButtonKind>) {
        let changed = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let diff = state.active_system_button != active;
                    state.active_system_button = active;
                    diff
                } else {
                    false
                }
            } else {
                false
            }
        };
        if changed {
            self.invalidate();
        }
    }

    pub fn set_right_model(
        &mut self,
        items: Vec<TrayItemLayout>,
        snapshot: TrayVisualSnapshot,
    ) {
        let changed = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let diff = state.right_items != items || state.tray_snapshot != snapshot;
                    state.right_items = items;
                    state.tray_snapshot = snapshot;
                    if let Some(h) = state.hovered_idx {
                        if h >= state.right_items.len() {
                            state.hovered_idx = None;
                        }
                    }
                    if let Some(p) = state.pressed_idx {
                        if p >= state.right_items.len() {
                            state.pressed_idx = None;
                        }
                    }
                    diff
                } else {
                    false
                }
            } else {
                false
            }
        };
        if changed {
            self.invalidate();
        }
    }

    pub fn set_tray_snapshot(&mut self, snapshot: TrayVisualSnapshot) {
        let changed = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let diff = state.tray_snapshot != snapshot;
                    state.tray_snapshot = snapshot;
                    let SegmentState {
                        right_items,
                        tray_snapshot,
                        ..
                    } = &mut *state;
                    for it in right_items {
                        it.is_active = is_tray_item_active(it.kind, tray_snapshot);
                    }
                    diff
                } else {
                    false
                }
            } else {
                false
            }
        };
        if changed {
            self.invalidate();
        }
    }

    pub fn set_left_model(
        &mut self,
        items: Vec<MonitorItemLayout>,
        snapshot: MonitorVisualSnapshot,
    ) {
        let changed = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let diff = state.left_items != items || state.monitor_snapshot != snapshot;
                    state.left_items = items;
                    state.monitor_snapshot = snapshot;
                    if let Some(h) = state.hovered_idx {
                        if h >= state.left_items.len() {
                            state.hovered_idx = None;
                        }
                    }
                    if let Some(p) = state.pressed_idx {
                        if p >= state.left_items.len() {
                            state.pressed_idx = None;
                        }
                    }
                    diff
                } else {
                    false
                }
            } else {
                false
            }
        };
        if changed {
            self.invalidate();
        }
    }

    pub fn set_monitor_snapshot(&mut self, snapshot: MonitorVisualSnapshot) {
        let changed = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let diff = state.monitor_snapshot != snapshot;
                    state.monitor_snapshot = snapshot;
                    diff
                } else {
                    false
                }
            } else {
                false
            }
        };
        if changed {
            self.invalidate();
        }
    }

    pub fn update_style(
        &mut self,
        appearance: &AppearanceConfig,
        palette: ResolvedThemePalette,
        preset: SizePreset,
    ) {
        let shape_transition = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            ptr.as_ref().and_then(|cell| {
                let mut state = cell.try_borrow_mut().ok()?;
                state.appearance = appearance.clone();
                state.palette = palette;
                state.preset = preset;
                state
                    .surface
                    .set_layered_mode(appearance.backdrop == BackdropMode::Solid);
                state.take_shape_transition()
            })
        };
        let left_layered = shape_transition
            .and_then(|(prev, _)| prev)
            .is_some_and(SegmentShapeKey::is_layered);
        if let Some((prev, next)) = shape_transition {
            apply_segment_shape_and_backdrop(self.hwnd, prev, next);
        }
        self.invalidate();
        // When returning from LayeredSolid to DWM/SWCA on a visible segment, paint synchronously
        // so the newly recreated ID2D1HwndRenderTarget presents immediately without a blank frame.
        if left_layered && self.visible && appearance.backdrop != BackdropMode::Solid {
            self.paint_now();
        }
    }

    pub fn assert_topmost(&self) {
        self.lowered_notopmost.set(false);
        if !self.visible || self.hwnd.is_invalid() || !unsafe { IsWindow(Some(self.hwnd)).as_bool() }
        {
            return;
        }
        unsafe {
            let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            if !IsWindowVisible(self.hwnd).as_bool() {
                flags |= SWP_SHOWWINDOW;
            }
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
        }
    }

    /// Re-asserts `HWND_TOPMOST` for a visible segment when it is NOT intentionally yielding
    /// Z-order for a tray context menu. Checks `WS_EX_TOPMOST` drift for diagnostics without
    /// triggering unnecessary redraw loops.
    pub fn self_heal_topmost(&self) {
        if !self.visible
            || self.is_yielding_zorder()
            || self.hwnd.is_invalid()
            || !unsafe { IsWindow(Some(self.hwnd)).as_bool() }
        {
            return;
        }
        unsafe {
            let ex_style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let lost_topmost = (ex_style & (WS_EX_TOPMOST.0 as isize)) == 0;
            if lost_topmost {
                debug!(
                    hwnd = format_args!("0x{:X}", self.hwnd.0 as isize),
                    ex_style = format_args!("0x{ex_style:X}"),
                    "Segment lost WS_EX_TOPMOST; self-healing HWND_TOPMOST"
                );
            }
            let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            if !IsWindowVisible(self.hwnd).as_bool() {
                flags |= SWP_SHOWWINDOW;
            }
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
        }
    }

    pub fn set_notopmost(&self) {
        self.lowered_notopmost.set(true);
        if !self.visible {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    /// Clears any highlighted item hover/pressed state without disturbing segment-level mouse tracking.
    pub fn clear_item_hover(&self) {
        if self.hwnd.is_invalid() || !unsafe { IsWindow(Some(self.hwnd)).as_bool() } {
            return;
        }
        let changed = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    let had_hover = state.hovered_idx.take().is_some();
                    let had_press = state.pressed_idx.take().is_some();
                    had_hover || had_press
                } else {
                    false
                }
            } else {
                false
            }
        };
        if changed {
            self.invalidate();
        }
    }

    /// Clears hover/pressed item state AND cancels `TrackMouseEvent(TME_LEAVE)` so the next hover
    /// after closing a context menu or popup cleanly re-arms hover/tooltip tracking on the first try.
    pub fn reset_hover_and_mouse_tracking(&self) {
        if self.hwnd.is_invalid() || !unsafe { IsWindow(Some(self.hwnd)).as_bool() } {
            return;
        }
        let changed = unsafe {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_CANCEL | TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut tme);
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.mouse_tracking = false;
                    let had_hover = state.hovered_idx.take().is_some();
                    let had_press = state.pressed_idx.take().is_some();
                    had_hover || had_press
                } else {
                    false
                }
            } else {
                false
            }
        };
        if changed {
            self.invalidate();
        }
    }

    /// Temporarily toggles `WS_EX_TRANSPARENT` on this segment (and lowers to `HWND_NOTOPMOST`
    /// while enabled) so Phases 1–2 `MainTray` RMB clicks pass cleanly to `Shell_TrayWnd` even
    /// under `uiAccess="true"` / `ZBID_UIACCESS`, without hiding the segment.
    pub fn set_click_through(&mut self, enabled: bool) {
        if enabled {
            self.lowered_notopmost.set(true);
        }
        let state_changed = self.click_through != enabled;
        self.click_through = enabled;
        if self.hwnd.is_invalid() || !unsafe { IsWindow(Some(self.hwnd)).as_bool() } {
            return;
        }
        if enabled || state_changed {
            self.clear_item_hover();
        }
        unsafe {
            let cur_ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let next_ex = apply_click_through_ex_style(cur_ex, enabled);
            let style_differs = next_ex != cur_ex;
            if !state_changed && !style_differs {
                return;
            }
            if style_differs {
                let _ = SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, next_ex);
            }
            if enabled && self.visible {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            } else if style_differs || state_changed {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER | SWP_FRAMECHANGED,
                );
            }
        }
    }

    pub fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
    }

    pub fn invalidate(&self) {
        request_segment_repaint(self.hwnd);
    }

    pub fn rect(&self) -> RectPx {
        self.rect
    }

    pub fn contains_screen_point(&self, x: i32, y: i32) -> bool {
        self.visible
            && x >= self.rect.left
            && x < self.rect.right
            && y >= self.rect.top
            && y < self.rect.bottom
    }
}

impl Drop for SegmentWindow {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let raw = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0)
                    as *mut RefCell<SegmentState>;
                let _ = DestroyWindow(self.hwnd);
                if !raw.is_null() {
                    drop(Box::from_raw(raw));
                }
            }
        }
    }
}

fn client_coords_from_lparam(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

fn hit_test_segment_item(st: &SegmentState, cx: i32, cy: i32) -> Option<usize> {
    let scale = dpi_to_scale(st.dpi);
    let x_dip = px_to_dip(cx, scale);
    let y_dip = px_to_dip(cy, scale);
    match st.kind {
        SegmentKind::Center => hit_test_center_item(&st.items, x_dip, y_dip),
        SegmentKind::Right => hit_test_tray_item(&st.right_items, x_dip, y_dip),
        SegmentKind::Left => hit_test_monitor_item(&st.left_items, x_dip, y_dip),
    }
}

fn to_screen_point(hwnd: HWND, x: i32, y: i32) -> (i32, i32) {
    let mut pt = POINT { x, y };
    unsafe {
        let _ = ClientToScreen(hwnd, &mut pt);
    }
    (pt.x, pt.y)
}

fn screen_to_client_point(hwnd: HWND, sx: i32, sy: i32) -> (i32, i32) {
    let mut pt = POINT { x: sx, y: sy };
    unsafe {
        let _ = ScreenToClient(hwnd, &mut pt);
    }
    (pt.x, pt.y)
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
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.paint_current();
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if unsafe { GetMessageExtraInfo().0 as usize } == AURABAR_SYNTHETIC_INPUT_TAG {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            let (emit_enter, emit_hover, needs_repaint) = match ptr.as_ref() {
                Some(cell) => match cell.try_borrow_mut() {
                    Ok(mut st) => {
                        let mut enter = None;
                        if !st.mouse_tracking {
                            let mut tme = TRACKMOUSEEVENT {
                                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                                dwFlags: TME_LEAVE,
                                hwndTrack: hwnd,
                                dwHoverTime: 0,
                            };
                            if TrackMouseEvent(&mut tme).is_ok() {
                                st.mouse_tracking = true;
                                enter = Some((st.coordinator_hwnd, st.hmonitor_raw, st.kind));
                            }
                        }
                        let mut repaint = false;
                        let mut hover = None;
                        let hit = hit_test_segment_item(&st, cx, cy);
                        if hit != st.hovered_idx {
                            st.hovered_idx = hit;
                            repaint = true;
                            if matches!(st.kind, SegmentKind::Left | SegmentKind::Right) {
                                hover = Some((
                                    st.coordinator_hwnd,
                                    SegmentUiEvent::HoverItemChanged {
                                        hmonitor_raw: st.hmonitor_raw,
                                        kind: st.kind,
                                        item_index: hit,
                                    },
                                ));
                            }
                        }
                        (enter, hover, repaint)
                    }
                    Err(_) => (None, None, false),
                },
                None => (None, None, false),
            };
            if needs_repaint {
                request_segment_repaint(hwnd);
            }
            if let Some((coord, hmon, kind)) = emit_enter {
                push_segment_event(
                    coord,
                    SegmentUiEvent::PointerEnter {
                        hmonitor_raw: hmon,
                        kind,
                    },
                );
            }
            if let Some((coord, ev)) = emit_hover {
                push_segment_event(coord, ev);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            let (emit_leave, emit_hover_clear, needs_repaint) = match ptr.as_ref() {
                Some(cell) => match cell.try_borrow_mut() {
                    Ok(mut st) => {
                        st.mouse_tracking = false;
                        let had_hover = st.hovered_idx.take().is_some();
                        let had_press = st.pressed_idx.take().is_some();
                        let hover_clear =
                            if matches!(st.kind, SegmentKind::Left | SegmentKind::Right) && had_hover
                            {
                                Some((
                                    st.coordinator_hwnd,
                                    SegmentUiEvent::HoverItemChanged {
                                        hmonitor_raw: st.hmonitor_raw,
                                        kind: st.kind,
                                        item_index: None,
                                    },
                                ))
                            } else {
                                None
                            };
                        (
                            Some((st.coordinator_hwnd, st.hmonitor_raw, st.kind)),
                            hover_clear,
                            had_hover || had_press,
                        )
                    }
                    Err(_) => (None, None, false),
                },
                None => (None, None, false),
            };
            if needs_repaint {
                request_segment_repaint(hwnd);
            }
            if let Some((coord, ev)) = emit_hover_clear {
                push_segment_event(coord, ev);
            }
            if let Some((coord, hmon, kind)) = emit_leave {
                push_segment_event(
                    coord,
                    SegmentUiEvent::PointerLeave {
                        hmonitor_raw: hmon,
                        kind,
                    },
                );
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if unsafe { GetMessageExtraInfo().0 as usize } == AURABAR_SYNTHETIC_INPUT_TAG {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            let mut captured = false;
            let mut repaint = false;
            let mut down_event = None;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let hit = hit_test_segment_item(&st, cx, cy);
                    debug!(
                        hmonitor = st.hmonitor_raw,
                        kind = ?st.kind,
                        cx,
                        cy,
                        dpi = st.dpi,
                        ?hit,
                        "Segment WM_LBUTTONDOWN"
                    );
                    repaint = hit != st.pressed_idx;
                    st.pressed_idx = hit;
                    captured = hit.is_some();
                    down_event = Some((
                        st.coordinator_hwnd,
                        SegmentUiEvent::LeftButtonDown {
                            hmonitor_raw: st.hmonitor_raw,
                            kind: st.kind,
                            item_index: hit,
                        },
                    ));
                }
            }
            if captured {
                let _ = SetCapture(hwnd);
            }
            if repaint {
                request_segment_repaint(hwnd);
            }
            if let Some((coord, ev)) = down_event {
                push_segment_event(coord, ev);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if unsafe { GetMessageExtraInfo().0 as usize } == AURABAR_SYNTHETIC_INPUT_TAG {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            // Extract pressed item and hit-test BEFORE ReleaseCapture() so synchronous
            // WM_CAPTURECHANGED cannot clear pressed_idx or conflict with RefCell borrowing.
            let (click_event, repaint) = match ptr.as_ref() {
                Some(cell) => match cell.try_borrow_mut() {
                    Ok(mut st) => {
                        let prev_pressed = st.pressed_idx.take();
                        let repaint = prev_pressed.is_some();
                        let click = {
                            let hit = hit_test_segment_item(&st, cx, cy);
                            debug!(
                                hmonitor = st.hmonitor_raw,
                                kind = ?st.kind,
                                cx,
                                cy,
                                dpi = st.dpi,
                                ?prev_pressed,
                                ?hit,
                                "Segment WM_LBUTTONUP"
                            );
                            if let (Some(p), Some(h)) = (prev_pressed, hit) {
                                if p == h {
                                    let (sx, sy) = to_screen_point(hwnd, cx, cy);
                                    Some((
                                        st.coordinator_hwnd,
                                        SegmentUiEvent::LeftClick {
                                            hmonitor_raw: st.hmonitor_raw,
                                            kind: st.kind,
                                            item_index: h,
                                            screen_x: sx,
                                            screen_y: sy,
                                        },
                                    ))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        };
                        (click, repaint)
                    }
                    Err(_) => {
                        warn!("Segment WM_LBUTTONUP failed to borrow SegmentState");
                        (None, false)
                    }
                },
                None => (None, false),
            };
            if GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
            if repaint {
                request_segment_repaint(hwnd);
            }
            if let Some((coord, ev)) = click_event {
                push_segment_event(coord, ev);
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            let repaint = ptr
                .as_ref()
                .and_then(|c| c.try_borrow_mut().ok())
                .map(|mut st| st.pressed_idx.take().is_some())
                .unwrap_or(false);
            if repaint {
                request_segment_repaint(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            if unsafe { GetMessageExtraInfo().0 as usize } == AURABAR_SYNTHETIC_INPUT_TAG {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let (sx, sy) = to_screen_point(hwnd, cx, cy);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            let mut captured = false;
            let mut repaint = false;
            let mut emit_event: Option<(HWND, SegmentUiEvent)> = None;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let hit = hit_test_segment_item(&st, cx, cy);
                    let is_pinned_tray = st.kind == SegmentKind::Right
                        && hit
                            .and_then(|i| st.right_items.get(i))
                            .is_some_and(|it| matches!(it.kind, TrayItemKind::PinnedIcon(_)));
                    if is_pinned_tray {
                        let idx = hit.expect("checked Some");
                        repaint = st.pressed_idx.take().is_some();
                        emit_event = Some((
                            st.coordinator_hwnd,
                            SegmentUiEvent::LeftDoubleClick {
                                hmonitor_raw: st.hmonitor_raw,
                                kind: st.kind,
                                item_index: idx,
                                screen_x: sx,
                                screen_y: sy,
                            },
                        ));
                    } else {
                        // Treat rapid clicks on non-pinned items identically to WM_LBUTTONDOWN.
                        repaint = hit != st.pressed_idx;
                        st.pressed_idx = hit;
                        captured = hit.is_some();
                        emit_event = Some((
                            st.coordinator_hwnd,
                            SegmentUiEvent::LeftButtonDown {
                                hmonitor_raw: st.hmonitor_raw,
                                kind: st.kind,
                                item_index: hit,
                            },
                        ));
                    }
                }
            }
            if captured {
                let _ = SetCapture(hwnd);
            }
            if repaint {
                request_segment_repaint(hwnd);
            }
            if let Some((coord, ev)) = emit_event {
                push_segment_event(coord, ev);
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            let (cx, cy) = client_coords_from_lparam(lparam);
            let (sx, sy) = to_screen_point(hwnd, cx, cy);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            let click = ptr.as_ref().and_then(|cell| {
                let st = cell.try_borrow().ok()?;
                if !matches!(st.kind, SegmentKind::Center | SegmentKind::Right) {
                    return None;
                }
                let hit = hit_test_segment_item(&st, cx, cy)?;
                Some((
                    st.coordinator_hwnd,
                    SegmentUiEvent::MiddleClick {
                        hmonitor_raw: st.hmonitor_raw,
                        kind: st.kind,
                        item_index: hit,
                        screen_x: sx,
                        screen_y: sy,
                    },
                ))
            });
            if let Some((coord, ev)) = click {
                push_segment_event(coord, ev);
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            if unsafe { GetMessageExtraInfo().0 as usize } == AURABAR_SYNTHETIC_INPUT_TAG {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            let (down_event, repaint) = match ptr.as_ref() {
                Some(cell) => match cell.try_borrow_mut() {
                    Ok(mut st) => {
                        let item_index = hit_test_segment_item(&st, cx, cy);
                        let repaint = if matches!(st.kind, SegmentKind::Left | SegmentKind::Right) {
                            st.hovered_idx.take().is_some()
                        } else {
                            false
                        };
                        (
                            Some((
                                st.coordinator_hwnd,
                                SegmentUiEvent::RightButtonDown {
                                    hmonitor_raw: st.hmonitor_raw,
                                    kind: st.kind,
                                    item_index,
                                },
                            )),
                            repaint,
                        )
                    }
                    Err(_) => (None, false),
                },
                None => (None, false),
            };
            if repaint {
                request_segment_repaint(hwnd);
            }
            if let Some((coord, ev)) = down_event {
                push_segment_event(coord, ev);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if unsafe { GetMessageExtraInfo().0 as usize } == AURABAR_SYNTHETIC_INPUT_TAG {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let (sx, sy) = to_screen_point(hwnd, cx, cy);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            let click = ptr.as_ref().and_then(|cell| {
                let st = cell.try_borrow().ok()?;
                let item_index = hit_test_segment_item(&st, cx, cy);
                Some((
                    st.coordinator_hwnd,
                    SegmentUiEvent::RightClick {
                        hmonitor_raw: st.hmonitor_raw,
                        kind: st.kind,
                        item_index,
                        screen_x: sx,
                        screen_y: sy,
                    },
                ))
            });
            if let Some((coord, ev)) = click {
                push_segment_event(coord, ev);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            // NOTE: WM_MOUSEWHEEL delivers screen coordinates in lparam, NOT client coordinates.
            let (sx, sy) = client_coords_from_lparam(lparam);
            let (cx, cy) = screen_to_client_point(hwnd, sx, sy);
            let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16;
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            let wheel_ev = ptr.as_ref().and_then(|cell| {
                let st = cell.try_borrow().ok()?;
                if st.kind != SegmentKind::Right || delta == 0 {
                    return None;
                }
                let item_index = hit_test_segment_item(&st, cx, cy)?;
                Some((
                    st.coordinator_hwnd,
                    SegmentUiEvent::MouseWheel {
                        hmonitor_raw: st.hmonitor_raw,
                        kind: st.kind,
                        item_index,
                        delta,
                    },
                ))
            });
            if let Some((coord, ev)) = wheel_ev {
                push_segment_event(coord, ev);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            let new_w = (lparam.0 & 0xFFFF) as u16 as u32;
            let new_h = ((lparam.0 >> 16) & 0xFFFF) as u16 as u32;
            if new_w > 0 && new_h > 0 {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
                if let Some(cell) = ptr.as_ref() {
                    if let Ok(mut st) = cell.try_borrow_mut() {
                        let dpi = st.dpi;
                        st.surface.resize(new_w, new_h, dpi);
                    }
                }
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SegmentState>;
            let notify_coord = ptr.as_ref().and_then(|cell| {
                let mut st = cell.try_borrow_mut().ok()?;
                let clamped = new_dpi.max(96);
                let changed = st.dpi != clamped;
                st.dpi = clamped;
                let mut client = RECT::default();
                if GetClientRect(hwnd, &mut client).is_ok() {
                    let cw = (client.right - client.left).max(1) as u32;
                    let ch = (client.bottom - client.top).max(1) as u32;
                    let dpi = st.dpi;
                    st.surface.resize(cw, ch, dpi);
                }
                if changed {
                    Some(st.coordinator_hwnd)
                } else {
                    None
                }
            });
            request_segment_repaint(hwnd);
            if let Some(coord) = notify_coord {
                if !coord.is_invalid() {
                    let _ = PostMessageW(Some(coord), WM_APP_DPI_CHANGED, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::dwm::{should_toggle_layered_ex_style, CornerClipMode};

    #[test]
    fn segment_click_through_toggles_only_ws_ex_transparent() {
        let base = (WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0 | WS_EX_NOACTIVATE.0) as isize;
        let enabled = apply_click_through_ex_style(base, true);
        assert_ne!((enabled as u32) & WS_EX_TRANSPARENT.0, 0);
        assert_eq!(enabled & !(WS_EX_TRANSPARENT.0 as isize), base);
        let disabled = apply_click_through_ex_style(enabled, false);
        assert_eq!((disabled as u32) & WS_EX_TRANSPARENT.0, 0);
        assert_eq!(disabled, base);
    }

    #[test]
    fn segment_shape_key_transitions_cleanly_between_layered_solid_and_native_round() {
        let mut solid = AppearanceConfig::default();
        solid.backdrop = BackdropMode::Solid;
        solid.corner_radius_dip = 20.0;

        let mut acrylic = solid.clone();
        acrylic.backdrop = BackdropMode::DwmAcrylic;
        acrylic.corner_radius_dip = 20.0;

        let k_solid = SegmentShapeKey::from_appearance_and_palette(
            &solid,
            &solid.resolve_theme_with_system(true),
        );
        let k_acrylic = SegmentShapeKey::from_appearance_and_palette(
            &acrylic,
            &acrylic.resolve_theme_with_system(true),
        );

        assert_eq!(k_solid.clip_mode, CornerClipMode::LayeredSolid);
        assert_eq!(k_acrylic.clip_mode, CornerClipMode::NativeRound);
        assert_eq!(
            should_toggle_layered_ex_style(Some(k_solid), k_acrylic),
            Some(false)
        );
        assert_eq!(
            should_toggle_layered_ex_style(Some(k_acrylic), k_solid),
            Some(true)
        );
    }
}
