//! Compact Windows 11 Fluent icon-grid popup for hidden tray icons (`^`),
//! rendered with Direct2D + DirectWrite + DWM Acrylic (`DWMWCP_ROUND`).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::Once;
use std::time::{Duration, Instant};

use tracing::{debug, warn};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap, ID2D1HwndRenderTarget, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, DWRITE_MEASURING_MODE_NATURAL, DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, InvalidateRect, HBRUSH, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetCapture, ReleaseCapture, SetCapture, TrackMouseEvent, TME_CANCEL,
    TME_LEAVE, TRACKMOUSEEVENT, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RBUTTON, VK_RETURN, VK_RIGHT,
    VK_SPACE, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos,
    GetForegroundWindow, GetMessageExtraInfo, GetMessageW, GetWindowLongPtrW, GetWindowRect,
    IsWindow, IsWindowVisible, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage,
    RegisterClassExW, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    CHILDID_SELF, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MENUPOPUPEND,
    EVENT_SYSTEM_MENUPOPUPSTART, GWL_EXSTYLE, GWL_STYLE, GWLP_USERDATA, HWND_NOTOPMOST,
    HWND_TOPMOST, IDC_ARROW, MSG, OBJID_WINDOW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SW_SHOW, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED,
    WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCLBUTTONDOWN,
    WM_NCRBUTTONDOWN, WM_PAINT, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_TIMER,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::config::{AppearanceConfig, BackdropMode, ColorRgba, OverflowStyle};
use crate::render::icons::IconImage;
use crate::render::RenderContext;
use crate::shyness::occlusion::is_explorer_exe;
use crate::taskbar::popup_menu::is_popup_menu_open;
use crate::tray::uia_fallback::ExternalMenuSignal;
use crate::tray::tooltip::{
    is_mouse_button_down, is_tooltip_blocked, FluentTooltip, TooltipBlockContext,
    TooltipHoverAction, TooltipHoverState,
};
use crate::win32::dpi::{dip_to_px, dpi_to_scale, px_to_dip};
use crate::win32::dwm::apply_segment_backdrop;
use crate::win32::monitor::RectPx;
use crate::win32::window_util::{
    force_foreground_window, is_window_cloaked, process_image_path, send_escape_key,
    window_class_name, window_process_id,
};
use crate::win32::AURABAR_SYNTHETIC_INPUT_TAG;

const OVERFLOW_POPUP_CLASS_NAME: PCWSTR = w!("AuraBarOverflowPopupWindow");
static REGISTER_OVERFLOW_POPUP_CLASS: Once = Once::new();

pub const GRID_MAX_COLS: usize = 4;
pub const TILE_SIZE_DIP: f32 = 34.0;
pub const TILE_ICON_SIZE_DIP: f32 = 16.0;
pub const TILE_GAP_DIP: f32 = 3.0;
pub const WINDOW_PAD_DIP: f32 = 6.0;
const EMPTY_WIDTH_DIP: f32 = 176.0;
const EMPTY_HEIGHT_DIP: f32 = 40.0;
const LIST_HEADER_TEXT: &str = "Скрытые значки";
const LIST_PAD_X_DIP: f32 = 5.0;
const LIST_PAD_Y_DIP: f32 = 5.0;
const LIST_HEADER_HEIGHT_DIP: f32 = 24.0;
const LIST_ROW_HEIGHT_DIP: f32 = 34.0;
const LIST_ROW_GAP_DIP: f32 = 2.0;
const LIST_ICON_LEFT_PAD_DIP: f32 = 10.0;
const LIST_TEXT_GAP_DIP: f32 = 10.0;
const LIST_TEXT_RIGHT_PAD_DIP: f32 = 12.0;
const LIST_SCROLLBAR_GUTTER_DIP: f32 = 6.0;
const LIST_MIN_WIDTH_DIP: f32 = 220.0;
const LIST_MAX_WIDTH_DIP: f32 = 320.0;
const LIST_SCROLL_STEP_DIP: f32 = LIST_ROW_HEIGHT_DIP * 1.5;
const POPUP_GAP_ABOVE_BAR_DIP: f32 = 8.0;
const POPUP_MONITOR_MARGIN_DIP: f32 = 6.0;
const TIMER_OVERFLOW_TOOLTIP: usize = 1;
const OVERFLOW_TOOLTIP_DELAY_MS: u32 = 280;
const TIMER_CONTEXT_MENU_WATCHDOG: usize = 2;
const CONTEXT_MENU_WATCHDOG_MS: u32 = 120;
const TIMER_CONTEXT_MENU_SWITCH: usize = 3;
const TIMER_RBUTTON_RELEASE_POLL: usize = 4;
/// Non-blocking delay (`40ms`) after safely dismissing a custom non-Win32 menu (Qt/CEF/360)
/// before starting Phase 1 for a newly right-clicked tile so two menus never overlap.
pub const CONTEXT_MENU_SWITCH_DELAY_MS: u32 = 40;
/// Non-blocking poll interval (`15ms`) waiting for physical RMB release after `MENUPOPUPEND`
/// when the closing menu consumed `WM_RBUTTONUP`.
pub const RBUTTON_RELEASE_POLL_MS: u32 = 15;
/// Maximum time (`1500ms`) to wait for physical RMB release before falling back to open grid.
pub const RBUTTON_RELEASE_TIMEOUT_MS: u64 = 1500;
const SYNTHETIC_ESCAPE_IGNORE_MS: u64 = 150;
pub const AWAITING_MENU_TIMEOUT_MS: u64 = 1200;
/// Grace period after `ResumeGridOpen` ignoring late `WA_INACTIVE` messages caused by
/// closing a context menu right before `SetForegroundWindow(grid_hwnd)` completes.
pub const RESUME_GRID_IGNORE_INACTIVE_MS: u64 = 220;
const MENU_OPEN_MIN_GRACE_MS: u64 = 200;
const WM_APP_CTX_MENU_EVENT: u32 = WM_APP + 20;
const WM_APP_OVERFLOW_GRID_UPDATE: u32 = WM_APP + 21;
const WM_APP_OVERFLOW_RMB_INJECTED: u32 = WM_APP + 22;
const WM_APP_OVERFLOW_RMB_DEAD: u32 = WM_APP + 23;
const MAX_CTX_MENU_EVENTS: usize = 128;

/// Live actions emitted by the open overflow grid popup without closing its modal loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverflowGridAction {
    LeftClick {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        tile_rect: RectPx,
    },
    DoubleLeftClick {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        tile_rect: RectPx,
    },
    MiddleClick {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        tile_rect: RectPx,
    },
    RightClick {
        index: usize,
        cursor_x: i32,
        cursor_y: i32,
        tile_rect: RectPx,
    },
    AbortPendingRmb,
    ContextMenuModeChanged {
        active: bool,
    },
    ExternalMenuStarted(ExternalMenuSignal),
}

/// Deterministic decision produced when an external tray context menu closes
/// (`EVENT_SYSTEM_MENUPOPUPEND` or custom popup close).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuEndDecision {
    /// Case A: `cursor_in_grid && rbutton_physically_down && cursor_on_tile` (regardless of
    /// `cursor_in_menu`). NEVER send `VK_ESCAPE`; keep grid open and wait for physical RMB
    /// release before immediately dispatching RMB for the newly right-clicked tile.
    KeepGridAndSwitchTile,
    /// Case B (`cursor_in_grid && !rbutton_physically_down`) or Case A on empty grid area:
    /// keep grid open, exit `context_menu_active`, clear `WS_EX_TRANSPARENT`, restore
    /// `HWND_TOPMOST`/focus, arm the `220ms` `WA_INACTIVE` grace window, and refresh hover tile.
    KeepGridOpen,
    /// Case C (`!cursor_in_grid`) or `escape_or_enter_pressed`: close grid and unlock monitor.
    CloseGrid,
}

/// Pure deterministic matrix deciding how AuraBar's overflow grid reacts when a context menu ends.
pub fn decide_menu_end_action(
    cursor_in_grid: bool,
    cursor_on_tile: bool,
    _cursor_in_menu: bool,
    escape_or_enter_pressed: bool,
    rbutton_physically_down: bool,
) -> MenuEndDecision {
    if escape_or_enter_pressed || !cursor_in_grid {
        return MenuEndDecision::CloseGrid;
    }
    // Case A: physical RMB inside AuraBar's grid (even when the old menu overlapped the grid!).
    if rbutton_physically_down {
        return if cursor_on_tile {
            MenuEndDecision::KeepGridAndSwitchTile
        } else {
            MenuEndDecision::KeepGridOpen
        };
    }
    // Case B: cursor inside AuraBar's grid (on tile OR empty padding, regardless of overlapping
    // menu bounds) -> always keep the grid open.
    MenuEndDecision::KeepGridOpen
}

/// Pure guard returning `true` while a late `WA_INACTIVE` after `ResumeGridOpen` must be ignored.
pub fn is_within_resume_inactive_grace(
    now: Instant,
    ignore_inactive_until: Option<Instant>,
) -> bool {
    ignore_inactive_until.is_some_and(|until| now < until)
}

/// Pure guard ensuring AuraBar only sends a synthetic `VK_ESCAPE` when the current foreground
/// window belongs to a foreign process (never `0x0`, never our own grid, never AuraBar's PID).
pub fn can_safely_send_escape_to_foreign_menu(
    fg_hwnd_raw: isize,
    grid_hwnd_raw: isize,
    fg_pid: u32,
    our_pid: u32,
) -> bool {
    fg_hwnd_raw != 0 && fg_hwnd_raw != grid_hwnd_raw && fg_pid != 0 && fg_pid != our_pid
}

/// Pure presentation state of `AuraBarOverflowPopupWindow` and monitor segments across
/// context-menu phases: the grid stays **visible** (never `SW_HIDE`), uses `WS_EX_TRANSPARENT`
/// only during Phases 1–2, stays `HWND_NOTOPMOST` until the menu closes, and restores
/// `HWND_TOPMOST` on the right segment once the menu ends. The left and center segments remain
/// `HWND_TOPMOST` across ALL phases and are never lowered for a tray context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridWindowPresentation {
    pub visible: bool,
    pub click_through: bool,
    pub grid_topmost: bool,
    pub segments_topmost: bool,
    pub left_segment_topmost: bool,
    pub center_segment_topmost: bool,
}

/// Pure helper computing the grid & segment window state for a given context-menu phase and
/// whether Phases 1–2 RMB injection (before `MOUSEEVENTF_RIGHTUP`) is currently in progress.
pub fn compute_grid_window_presentation(
    phase: ContextMenuPhase,
    in_rmb_phases_1_2: bool,
) -> GridWindowPresentation {
    match phase {
        ContextMenuPhase::Idle => GridWindowPresentation {
            visible: true,
            click_through: false,
            grid_topmost: true,
            segments_topmost: true,
            left_segment_topmost: true,
            center_segment_topmost: true,
        },
        ContextMenuPhase::WaitingRbuttonRelease { .. } => GridWindowPresentation {
            visible: true,
            click_through: false,
            grid_topmost: false,
            segments_topmost: false,
            left_segment_topmost: true,
            center_segment_topmost: true,
        },
        ContextMenuPhase::AwaitingMenu { .. }
        | ContextMenuPhase::MenuOpen { .. }
        | ContextMenuPhase::SwitchingMenu { .. } => GridWindowPresentation {
            visible: true,
            click_through: in_rmb_phases_1_2,
            grid_topmost: false,
            segments_topmost: false,
            left_segment_topmost: true,
            center_segment_topmost: true,
        },
    }
}

/// Pure helper toggling only `WS_EX_TRANSPARENT` on the grid window's extended style
/// without touching `WS_EX_LAYERED` (so DWM Acrylic stays intact and zero-flicker).
pub fn apply_grid_click_through_ex_style(cur_ex: isize, enabled: bool) -> isize {
    if enabled {
        cur_ex | (WS_EX_TRANSPARENT.0 as isize)
    } else {
        cur_ex & !(WS_EX_TRANSPARENT.0 as isize)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContextMenuPhase {
    #[default]
    Idle,
    AwaitingMenu {
        tile_idx: usize,
        entered_at_ms: u64,
    },
    MenuOpen {
        tile_idx: usize,
        entered_at_ms: u64,
        saw_win32_menu_start: bool,
        win32_menu_depth: u32,
        menu_hwnd_raw: isize,
        menu_rect: Option<RectPx>,
        submenu_rect: Option<RectPx>,
    },
    /// Case A: the previous context menu already closed while physical RMB was held down on a
    /// grid tile (NEVER send `VK_ESCAPE`!). Wait for physical RMB release (`WM_RBUTTONUP` or
    /// 15ms poll, 1500ms timeout), then immediately launch RMB dispatch for the tile under cursor.
    WaitingRbuttonRelease {
        tile_idx: usize,
        entered_at_ms: u64,
    },
    /// User right-clicked another tile while a custom non-Win32 menu was still open:
    /// safely dismiss the foreign menu (if foreground != grid / AuraBar) and wait
    /// `CONTEXT_MENU_SWITCH_DELAY_MS` (`40ms`) before starting Phase 1 for `next_tile_idx`.
    SwitchingMenu {
        next_tile_idx: usize,
        entered_at_ms: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMenuEvent {
    RightClickTile {
        tile_idx: usize,
        now_ms: u64,
    },
    SwitchDelayTimerFired {
        now_ms: u64,
    },
    RbuttonReleased {
        cursor_in_grid: bool,
        hit_tile_idx: Option<usize>,
        now_ms: u64,
    },
    RbuttonReleasePollTick {
        now_ms: u64,
        rbutton_physically_down: bool,
        cursor_in_grid: bool,
        hit_tile_idx: Option<usize>,
    },
    EmptyGridAreaLeftClick,
    Win32MenuPopupStart {
        menu_hwnd_raw: isize,
        menu_rect: Option<RectPx>,
        now_ms: u64,
    },
    Win32MenuPopupEnd {
        cursor_in_grid: bool,
        cursor_on_tile: bool,
        hit_tile_idx: Option<usize>,
        cursor_in_menu: bool,
        escape_or_enter_pressed: bool,
        rbutton_physically_down: bool,
        now_ms: u64,
    },
    ExternalForegroundOrPopupShown {
        hwnd_raw: isize,
        is_our_grid: bool,
        is_our_process: bool,
        is_popup_or_menu_like: bool,
        window_rect: Option<RectPx>,
        cursor_in_grid: bool,
        cursor_on_tile: bool,
        hit_tile_idx: Option<usize>,
        cursor_in_menu: bool,
        escape_or_enter_pressed: bool,
        rbutton_physically_down: bool,
        now_ms: u64,
    },
    TrackedPopupClosed {
        hwnd_raw: isize,
        cursor_in_grid: bool,
        cursor_on_tile: bool,
        hit_tile_idx: Option<usize>,
        cursor_in_menu: bool,
        escape_or_enter_pressed: bool,
        rbutton_physically_down: bool,
        now_ms: u64,
    },
    GridTileMouseDown {
        tile_idx: usize,
        is_right_button: bool,
        now_ms: u64,
    },
    WindowDeactivated,
    WindowActivated,
    EscapePressed,
    ClickedOutsideOwnWindow,
    WatchdogTick {
        now_ms: u64,
        tracked_menu_still_visible: bool,
        foreground_is_our_grid: bool,
        cursor_in_grid: bool,
        cursor_on_tile: bool,
        hit_tile_idx: Option<usize>,
        cursor_in_menu: bool,
        escape_or_enter_pressed: bool,
        rbutton_physically_down: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMenuAction {
    None,
    EnterContextMenuMode,
    WaitForRbuttonRelease { tile_idx: usize },
    SwitchContextMenu { next_tile_idx: usize },
    CompleteMenuSwitch { tile_idx: usize },
    ResumeGridOpen,
    DismissMenuAndCloseGrid,
    CloseGrid,
}

/// Pure state machine managing `context_menu_active` so AuraBar's overflow grid stays open
/// beneath native Win32 (`#32768`), Electron/Chromium, and WinUI/XAML tray context menus.
#[derive(Debug, Default)]
pub struct OverflowContextMenuFsm {
    phase: ContextMenuPhase,
}

impl OverflowContextMenuFsm {
    pub fn new() -> Self {
        Self {
            phase: ContextMenuPhase::Idle,
        }
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.phase, ContextMenuPhase::Idle)
    }

    pub fn phase(&self) -> ContextMenuPhase {
        self.phase
    }

    pub fn tracked_menu_hwnd_raw(&self) -> isize {
        match self.phase {
            ContextMenuPhase::MenuOpen { menu_hwnd_raw, .. } => menu_hwnd_raw,
            _ => 0,
        }
    }

    /// Resets the `AwaitingMenu` entry timestamp once Phase 2c `RIGHTUP` has actually executed,
    /// so the `1200ms` menu timeout is measured strictly from `RIGHTUP` rather than Phase 1 prep.
    pub fn reset_awaiting_timer(&mut self, now_ms: u64) {
        if let ContextMenuPhase::AwaitingMenu { tile_idx, .. } = self.phase {
            self.phase = ContextMenuPhase::AwaitingMenu {
                tile_idx,
                entered_at_ms: now_ms,
            };
        }
    }

    /// Cancels `AwaitingMenu` immediately when the clicked tray icon's window died before opening
    /// a menu, resuming normal interactive popup mode without waiting for the `1200ms` timeout.
    pub fn cancel_awaiting_dead_icon(&mut self) -> ContextMenuAction {
        if matches!(self.phase, ContextMenuPhase::AwaitingMenu { .. }) {
            self.phase = ContextMenuPhase::Idle;
            ContextMenuAction::ResumeGridOpen
        } else {
            ContextMenuAction::None
        }
    }

    pub fn is_point_in_tracked_menu(&self, x: i32, y: i32) -> bool {
        match self.phase {
            ContextMenuPhase::MenuOpen {
                menu_rect,
                submenu_rect,
                ..
            } => {
                let in_rect = |r: Option<RectPx>| {
                    r.is_some_and(|b| x >= b.left && x < b.right && y >= b.top && y < b.bottom)
                };
                in_rect(menu_rect) || in_rect(submenu_rect)
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_menu_action(
        &mut self,
        cursor_in_grid: bool,
        cursor_on_tile: bool,
        hit_tile_idx: Option<usize>,
        cursor_in_menu: bool,
        escape_or_enter_pressed: bool,
        rbutton_physically_down: bool,
        now_ms: u64,
    ) -> ContextMenuAction {
        match decide_menu_end_action(
            cursor_in_grid,
            cursor_on_tile || hit_tile_idx.is_some(),
            cursor_in_menu,
            escape_or_enter_pressed,
            rbutton_physically_down,
        ) {
            MenuEndDecision::KeepGridAndSwitchTile => {
                if let Some(tile_idx) = hit_tile_idx {
                    self.phase = ContextMenuPhase::WaitingRbuttonRelease {
                        tile_idx,
                        entered_at_ms: now_ms,
                    };
                    ContextMenuAction::WaitForRbuttonRelease { tile_idx }
                } else {
                    self.phase = ContextMenuPhase::Idle;
                    ContextMenuAction::ResumeGridOpen
                }
            }
            MenuEndDecision::KeepGridOpen => {
                self.phase = ContextMenuPhase::Idle;
                ContextMenuAction::ResumeGridOpen
            }
            MenuEndDecision::CloseGrid => {
                self.phase = ContextMenuPhase::Idle;
                ContextMenuAction::CloseGrid
            }
        }
    }

    pub fn handle_event(&mut self, event: ContextMenuEvent) -> ContextMenuAction {
        match self.phase {
            ContextMenuPhase::Idle => match event {
                ContextMenuEvent::RightClickTile { tile_idx, now_ms } => {
                    self.phase = ContextMenuPhase::AwaitingMenu {
                        tile_idx,
                        entered_at_ms: now_ms,
                    };
                    ContextMenuAction::EnterContextMenuMode
                }
                ContextMenuEvent::WindowDeactivated
                | ContextMenuEvent::EscapePressed
                | ContextMenuEvent::ClickedOutsideOwnWindow => ContextMenuAction::CloseGrid,
                _ => ContextMenuAction::None,
            },
            ContextMenuPhase::WaitingRbuttonRelease {
                tile_idx,
                entered_at_ms,
            } => match event {
                ContextMenuEvent::RbuttonReleased {
                    cursor_in_grid,
                    hit_tile_idx,
                    now_ms,
                } => {
                    if cursor_in_grid {
                        if let Some(target_tile) = hit_tile_idx {
                            self.phase = ContextMenuPhase::AwaitingMenu {
                                tile_idx: target_tile,
                                entered_at_ms: now_ms,
                            };
                            return ContextMenuAction::CompleteMenuSwitch {
                                tile_idx: target_tile,
                            };
                        }
                    }
                    self.phase = ContextMenuPhase::Idle;
                    if cursor_in_grid {
                        ContextMenuAction::ResumeGridOpen
                    } else {
                        ContextMenuAction::CloseGrid
                    }
                }
                ContextMenuEvent::RbuttonReleasePollTick {
                    now_ms,
                    rbutton_physically_down,
                    cursor_in_grid,
                    hit_tile_idx,
                } => {
                    if !rbutton_physically_down {
                        if cursor_in_grid {
                            if let Some(target_tile) = hit_tile_idx.or(Some(tile_idx)) {
                                // Only switch if cursor is still on a tile; if it moved onto
                                // padding/gap inside the grid, keep the grid open instead.
                                if let Some(actual_tile) = hit_tile_idx {
                                    self.phase = ContextMenuPhase::AwaitingMenu {
                                        tile_idx: actual_tile,
                                        entered_at_ms: now_ms,
                                    };
                                    return ContextMenuAction::CompleteMenuSwitch {
                                        tile_idx: actual_tile,
                                    };
                                }
                                let _ = target_tile;
                            }
                            self.phase = ContextMenuPhase::Idle;
                            return ContextMenuAction::ResumeGridOpen;
                        }
                        self.phase = ContextMenuPhase::Idle;
                        return ContextMenuAction::CloseGrid;
                    }
                    if now_ms.saturating_sub(entered_at_ms) >= RBUTTON_RELEASE_TIMEOUT_MS {
                        self.phase = ContextMenuPhase::Idle;
                        return ContextMenuAction::ResumeGridOpen;
                    }
                    ContextMenuAction::None
                }
                ContextMenuEvent::EscapePressed | ContextMenuEvent::ClickedOutsideOwnWindow => {
                    self.phase = ContextMenuPhase::Idle;
                    ContextMenuAction::CloseGrid
                }
                // Keep grid open while waiting for physical RMB release; ignore stale close/focus noise.
                _ => ContextMenuAction::None,
            },
            ContextMenuPhase::SwitchingMenu {
                next_tile_idx,
                entered_at_ms: _,
            } => match event {
                ContextMenuEvent::SwitchDelayTimerFired { now_ms } => {
                    self.phase = ContextMenuPhase::AwaitingMenu {
                        tile_idx: next_tile_idx,
                        entered_at_ms: now_ms,
                    };
                    ContextMenuAction::CompleteMenuSwitch {
                        tile_idx: next_tile_idx,
                    }
                }
                ContextMenuEvent::RightClickTile {
                    tile_idx: newer_idx,
                    now_ms,
                } => {
                    self.phase = ContextMenuPhase::SwitchingMenu {
                        next_tile_idx: newer_idx,
                        entered_at_ms: now_ms,
                    };
                    ContextMenuAction::SwitchContextMenu {
                        next_tile_idx: newer_idx,
                    }
                }
                ContextMenuEvent::EmptyGridAreaLeftClick => {
                    self.phase = ContextMenuPhase::Idle;
                    ContextMenuAction::ResumeGridOpen
                }
                ContextMenuEvent::EscapePressed | ContextMenuEvent::ClickedOutsideOwnWindow => {
                    self.phase = ContextMenuPhase::Idle;
                    ContextMenuAction::CloseGrid
                }
                // Ignore old menu's closing / focus / watchdog events during the switch window.
                _ => ContextMenuAction::None,
            },
            ContextMenuPhase::AwaitingMenu {
                tile_idx,
                entered_at_ms,
            } => match event {
                ContextMenuEvent::WindowDeactivated
                | ContextMenuEvent::WindowActivated
                | ContextMenuEvent::SwitchDelayTimerFired { .. }
                | ContextMenuEvent::RbuttonReleased { .. }
                | ContextMenuEvent::RbuttonReleasePollTick { .. } => ContextMenuAction::None,
                ContextMenuEvent::Win32MenuPopupStart {
                    menu_hwnd_raw,
                    menu_rect,
                    now_ms,
                } => {
                    self.phase = ContextMenuPhase::MenuOpen {
                        tile_idx,
                        entered_at_ms: now_ms,
                        saw_win32_menu_start: true,
                        win32_menu_depth: 1,
                        menu_hwnd_raw,
                        menu_rect,
                        submenu_rect: None,
                    };
                    ContextMenuAction::None
                }
                ContextMenuEvent::ExternalForegroundOrPopupShown {
                    hwnd_raw,
                    is_our_grid,
                    is_our_process,
                    is_popup_or_menu_like: _,
                    window_rect,
                    now_ms,
                    ..
                } => {
                    if hwnd_raw != 0 && !is_our_grid && !is_our_process {
                        self.phase = ContextMenuPhase::MenuOpen {
                            tile_idx,
                            entered_at_ms: now_ms,
                            saw_win32_menu_start: false,
                            win32_menu_depth: 0,
                            menu_hwnd_raw: hwnd_raw,
                            menu_rect: window_rect,
                            submenu_rect: None,
                        };
                    }
                    ContextMenuAction::None
                }
                ContextMenuEvent::Win32MenuPopupEnd {
                    cursor_in_grid,
                    cursor_on_tile,
                    hit_tile_idx,
                    cursor_in_menu,
                    escape_or_enter_pressed,
                    rbutton_physically_down,
                    now_ms,
                } => self.finish_menu_action(
                    cursor_in_grid,
                    cursor_on_tile,
                    hit_tile_idx,
                    cursor_in_menu,
                    escape_or_enter_pressed,
                    rbutton_physically_down,
                    now_ms,
                ),
                ContextMenuEvent::GridTileMouseDown {
                    is_right_button, ..
                } => {
                    if is_right_button {
                        ContextMenuAction::None
                    } else {
                        self.phase = ContextMenuPhase::Idle;
                        ContextMenuAction::ResumeGridOpen
                    }
                }
                ContextMenuEvent::RightClickTile {
                    tile_idx: new_idx,
                    now_ms,
                } => {
                    self.phase = ContextMenuPhase::SwitchingMenu {
                        next_tile_idx: new_idx,
                        entered_at_ms: now_ms,
                    };
                    ContextMenuAction::SwitchContextMenu {
                        next_tile_idx: new_idx,
                    }
                }
                ContextMenuEvent::WatchdogTick {
                    now_ms,
                    foreground_is_our_grid,
                    cursor_in_grid,
                    escape_or_enter_pressed,
                    ..
                } => {
                    if escape_or_enter_pressed {
                        self.phase = ContextMenuPhase::Idle;
                        return ContextMenuAction::CloseGrid;
                    }
                    if now_ms.saturating_sub(entered_at_ms) >= AWAITING_MENU_TIMEOUT_MS {
                        self.phase = ContextMenuPhase::Idle;
                        if foreground_is_our_grid || cursor_in_grid {
                            return ContextMenuAction::ResumeGridOpen;
                        }
                        return ContextMenuAction::CloseGrid;
                    }
                    ContextMenuAction::None
                }
                ContextMenuEvent::EmptyGridAreaLeftClick => {
                    self.phase = ContextMenuPhase::Idle;
                    ContextMenuAction::ResumeGridOpen
                }
                ContextMenuEvent::ClickedOutsideOwnWindow => {
                    self.phase = ContextMenuPhase::Idle;
                    ContextMenuAction::DismissMenuAndCloseGrid
                }
                ContextMenuEvent::EscapePressed => {
                    self.phase = ContextMenuPhase::Idle;
                    ContextMenuAction::CloseGrid
                }
                ContextMenuEvent::TrackedPopupClosed { .. } => ContextMenuAction::None,
            },
            ContextMenuPhase::MenuOpen {
                tile_idx,
                entered_at_ms,
                saw_win32_menu_start,
                win32_menu_depth,
                menu_hwnd_raw,
                menu_rect,
                submenu_rect,
            } => match event {
                ContextMenuEvent::WindowDeactivated
                | ContextMenuEvent::WindowActivated
                | ContextMenuEvent::SwitchDelayTimerFired { .. }
                | ContextMenuEvent::RbuttonReleased { .. }
                | ContextMenuEvent::RbuttonReleasePollTick { .. } => ContextMenuAction::None,
                ContextMenuEvent::Win32MenuPopupStart {
                    menu_hwnd_raw: new_hwnd,
                    menu_rect: new_rect,
                    ..
                } => {
                    let next_hwnd = if menu_hwnd_raw == 0 {
                        new_hwnd
                    } else {
                        menu_hwnd_raw
                    };
                    let (next_rect, next_sub) = if !saw_win32_menu_start || menu_rect.is_none() {
                        (new_rect.or(menu_rect), submenu_rect)
                    } else {
                        (menu_rect, new_rect.or(submenu_rect))
                    };
                    self.phase = ContextMenuPhase::MenuOpen {
                        tile_idx,
                        entered_at_ms,
                        saw_win32_menu_start: true,
                        win32_menu_depth: win32_menu_depth.saturating_add(1),
                        menu_hwnd_raw: next_hwnd,
                        menu_rect: next_rect,
                        submenu_rect: next_sub,
                    };
                    ContextMenuAction::None
                }
                ContextMenuEvent::Win32MenuPopupEnd {
                    cursor_in_grid,
                    cursor_on_tile,
                    hit_tile_idx,
                    cursor_in_menu,
                    escape_or_enter_pressed,
                    rbutton_physically_down,
                    now_ms,
                } => {
                    let remaining = win32_menu_depth.saturating_sub(1);
                    if remaining > 0 {
                        self.phase = ContextMenuPhase::MenuOpen {
                            tile_idx,
                            entered_at_ms,
                            saw_win32_menu_start: true,
                            win32_menu_depth: remaining,
                            menu_hwnd_raw,
                            menu_rect,
                            submenu_rect: None,
                        };
                        return ContextMenuAction::None;
                    }
                    self.finish_menu_action(
                        cursor_in_grid,
                        cursor_on_tile,
                        hit_tile_idx,
                        cursor_in_menu,
                        escape_or_enter_pressed,
                        rbutton_physically_down,
                        now_ms,
                    )
                }
                ContextMenuEvent::TrackedPopupClosed {
                    hwnd_raw,
                    cursor_in_grid,
                    cursor_on_tile,
                    hit_tile_idx,
                    cursor_in_menu,
                    escape_or_enter_pressed,
                    rbutton_physically_down,
                    now_ms,
                } => {
                    if !saw_win32_menu_start && hwnd_raw != 0 && hwnd_raw == menu_hwnd_raw {
                        self.finish_menu_action(
                            cursor_in_grid,
                            cursor_on_tile,
                            hit_tile_idx,
                            cursor_in_menu,
                            escape_or_enter_pressed,
                            rbutton_physically_down,
                            now_ms,
                        )
                    } else {
                        ContextMenuAction::None
                    }
                }
                ContextMenuEvent::ExternalForegroundOrPopupShown {
                    hwnd_raw,
                    is_our_grid,
                    is_our_process,
                    is_popup_or_menu_like,
                    window_rect,
                    cursor_in_grid,
                    cursor_on_tile,
                    hit_tile_idx,
                    cursor_in_menu,
                    escape_or_enter_pressed,
                    rbutton_physically_down,
                    now_ms,
                } => {
                    if saw_win32_menu_start {
                        return ContextMenuAction::None;
                    }
                    if hwnd_raw == menu_hwnd_raw {
                        self.phase = ContextMenuPhase::MenuOpen {
                            tile_idx,
                            entered_at_ms,
                            saw_win32_menu_start,
                            win32_menu_depth,
                            menu_hwnd_raw,
                            menu_rect: window_rect.or(menu_rect),
                            submenu_rect,
                        };
                        return ContextMenuAction::None;
                    }
                    if !is_our_process && is_popup_or_menu_like {
                        self.phase = ContextMenuPhase::MenuOpen {
                            tile_idx,
                            entered_at_ms,
                            saw_win32_menu_start,
                            win32_menu_depth,
                            menu_hwnd_raw: hwnd_raw,
                            menu_rect: window_rect.or(menu_rect),
                            submenu_rect: window_rect,
                        };
                        return ContextMenuAction::None;
                    }
                    if (is_our_grid && rbutton_physically_down)
                        || now_ms.saturating_sub(entered_at_ms) >= MENU_OPEN_MIN_GRACE_MS
                    {
                        return self.finish_menu_action(
                            cursor_in_grid,
                            cursor_on_tile,
                            hit_tile_idx,
                            cursor_in_menu,
                            escape_or_enter_pressed,
                            rbutton_physically_down,
                            now_ms,
                        );
                    }
                    ContextMenuAction::None
                }
                ContextMenuEvent::WatchdogTick {
                    now_ms,
                    tracked_menu_still_visible,
                    cursor_in_grid,
                    cursor_on_tile,
                    hit_tile_idx,
                    cursor_in_menu,
                    escape_or_enter_pressed,
                    rbutton_physically_down,
                    ..
                } => {
                    if escape_or_enter_pressed && !tracked_menu_still_visible {
                        self.phase = ContextMenuPhase::Idle;
                        return ContextMenuAction::CloseGrid;
                    }
                    if !tracked_menu_still_visible
                        && now_ms.saturating_sub(entered_at_ms) >= MENU_OPEN_MIN_GRACE_MS
                    {
                        return self.finish_menu_action(
                            cursor_in_grid,
                            cursor_on_tile,
                            hit_tile_idx,
                            cursor_in_menu,
                            escape_or_enter_pressed,
                            rbutton_physically_down,
                            now_ms,
                        );
                    }
                    ContextMenuAction::None
                }
                ContextMenuEvent::RightClickTile {
                    tile_idx: new_idx,
                    now_ms,
                } => {
                    self.phase = ContextMenuPhase::SwitchingMenu {
                        next_tile_idx: new_idx,
                        entered_at_ms: now_ms,
                    };
                    ContextMenuAction::SwitchContextMenu {
                        next_tile_idx: new_idx,
                    }
                }
                ContextMenuEvent::GridTileMouseDown {
                    is_right_button, ..
                } => {
                    if is_right_button {
                        ContextMenuAction::None
                    } else {
                        self.phase = ContextMenuPhase::Idle;
                        ContextMenuAction::ResumeGridOpen
                    }
                }
                ContextMenuEvent::EmptyGridAreaLeftClick => {
                    self.phase = ContextMenuPhase::Idle;
                    ContextMenuAction::ResumeGridOpen
                }
                ContextMenuEvent::ClickedOutsideOwnWindow => {
                    self.phase = ContextMenuPhase::Idle;
                    ContextMenuAction::DismissMenuAndCloseGrid
                }
                ContextMenuEvent::EscapePressed => {
                    self.phase = ContextMenuPhase::Idle;
                    ContextMenuAction::CloseGrid
                }
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CtxMenuWinEvent {
    event: u32,
    hwnd_raw: isize,
}

#[derive(Clone, Copy)]
struct ActionCallbackSlot {
    ctx: *mut c_void,
    call: fn(*mut c_void, OverflowGridAction),
}

impl ActionCallbackSlot {
    fn invoke(self, action: OverflowGridAction) {
        (self.call)(self.ctx, action);
    }
}

thread_local! {
    static CTX_MENU_TARGET_HWND: Cell<isize> = const { Cell::new(0) };
    static CTX_MENU_EVENT_POSTED: Cell<bool> = const { Cell::new(false) };
    static CTX_MENU_EVENT_QUEUE: RefCell<VecDeque<CtxMenuWinEvent>> = const { RefCell::new(VecDeque::new()) };
    static CTX_MENU_ACTION_CB: Cell<Option<ActionCallbackSlot>> = const { Cell::new(None) };
    static ACTIVE_OVERFLOW_GRID_HWND: Cell<isize> = const { Cell::new(0) };
    static ACTIVE_OVERFLOW_POPUP_HMONITOR: Cell<isize> = const { Cell::new(0) };
    static PENDING_OVERFLOW_GRID_ITEMS: RefCell<Option<Vec<OverflowGridItem>>> = const { RefCell::new(None) };
}

/// Returns `true` when an AuraBar overflow grid popup is currently open.
pub fn is_overflow_grid_open() -> bool {
    ACTIVE_OVERFLOW_GRID_HWND.with(Cell::get) != 0
}

/// Returns the `HMONITOR` hosting the currently open `AuraBarOverflowPopupWindow` (both
/// `"grid"` and `"list"` modes), or `None` when closed.
pub fn active_overflow_popup_hmonitor() -> Option<isize> {
    if ACTIVE_OVERFLOW_GRID_HWND.with(Cell::get) == 0 {
        return None;
    }
    let hmon = ACTIVE_OVERFLOW_POPUP_HMONITOR.with(Cell::get);
    if hmon != 0 {
        Some(hmon)
    } else {
        None
    }
}

unsafe fn apply_grid_click_through_and_zorder(hwnd: HWND, click_through: bool, topmost: bool) {
    if hwnd.is_invalid() || !IsWindow(Some(hwnd)).as_bool() {
        return;
    }
    let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
    let next_ex = apply_grid_click_through_ex_style(cur_ex, click_through);
    if next_ex != cur_ex {
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex);
    }
    let insert_after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
    let _ = SetWindowPos(
        hwnd,
        Some(insert_after),
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
    );
}

/// Synchronously toggles `WS_EX_TRANSPARENT` on the active visible AuraBar overflow grid popup.
///
/// - `enabled = true`: adds `WS_EX_TRANSPARENT` + `HWND_NOTOPMOST` during Phases 1–2 so synthetic
///   clicks pass cleanly through to the donor without hiding (`SW_HIDE`) the grid.
/// - `enabled = false`: clears `WS_EX_TRANSPARENT` immediately after `MOUSEEVENTF_RIGHTUP`,
///   preserving `HWND_NOTOPMOST` while the external context menu remains open.
pub fn set_active_overflow_grid_click_through(enabled: bool) {
    let raw = ACTIVE_OVERFLOW_GRID_HWND.with(Cell::get);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut _);
    if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
        unsafe {
            let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let next_ex = apply_grid_click_through_ex_style(cur_ex, enabled);
            if next_ex != cur_ex {
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex);
            }
            if enabled {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            } else {
                let _ = SetWindowPos(
                    hwnd,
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
}

/// Notifies an open visible AuraBar overflow grid popup that Phase 2c `RIGHTUP` just ran,
/// passing the foreground HWND captured immediately prior to injection so pre-existing
/// background windows are never mistaken for a newly opened context menu.
pub fn notify_overflow_grid_rmb_injected(pre_inject_fg_raw: isize) {
    let raw = ACTIVE_OVERFLOW_GRID_HWND.with(Cell::get);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut _);
    if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
        unsafe {
            let _ = PostMessageW(
                Some(hwnd),
                WM_APP_OVERFLOW_RMB_INJECTED,
                WPARAM(0),
                LPARAM(pre_inject_fg_raw),
            );
        }
    }
}

/// Notifies an open `AuraBarOverflowPopupWindow` that the right-clicked tray icon died/disappeared,
/// immediately exiting `AwaitingMenu` back to responsive `Idle` mode.
pub fn notify_overflow_grid_rmb_icon_dead() {
    let raw = ACTIVE_OVERFLOW_GRID_HWND.with(Cell::get);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut _);
    if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
        unsafe {
            let _ = PostMessageW(
                Some(hwnd),
                WM_APP_OVERFLOW_RMB_DEAD,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// Asynchronously closes an open AuraBar overflow grid popup (e.g. when the 800ms menu guard
/// expires without an external context menu opening).
pub fn close_active_overflow_grid() {
    let raw = ACTIVE_OVERFLOW_GRID_HWND.with(Cell::get);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut _);
    if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Replaces items inside an already-open AuraBar overflow grid popup asynchronously (e.g.
/// when XAML finishes hydrating additional `NotifyItemIcon` entries after initial open).
pub fn update_active_overflow_grid_items(items: Vec<OverflowGridItem>) -> bool {
    let raw = ACTIVE_OVERFLOW_GRID_HWND.with(Cell::get);
    if raw == 0 {
        return false;
    }
    let hwnd = HWND(raw as *mut _);
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return false;
    }
    PENDING_OVERFLOW_GRID_ITEMS.with(|slot| {
        *slot.borrow_mut() = Some(items);
    });
    unsafe {
        PostMessageW(
            Some(hwnd),
            WM_APP_OVERFLOW_GRID_UPDATE,
            WPARAM(0),
            LPARAM(0),
        )
        .is_ok()
    }
}

fn emit_grid_action(action: OverflowGridAction) {
    if let Some(slot) = CTX_MENU_ACTION_CB.with(Cell::get) {
        slot.invoke(action);
    }
}

struct CtxMenuWinEventHooks(Vec<HWINEVENTHOOK>);

impl CtxMenuWinEventHooks {
    fn install(grid_hwnd: HWND) -> Self {
        CTX_MENU_TARGET_HWND.with(|c| c.set(grid_hwnd.0 as isize));
        CTX_MENU_EVENT_POSTED.with(|c| c.set(false));
        CTX_MENU_EVENT_QUEUE.with(|q| q.borrow_mut().clear());

        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let ranges = [
            (EVENT_SYSTEM_MENUPOPUPSTART, EVENT_SYSTEM_MENUPOPUPEND),
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_DESTROY),
        ];

        let mut hooks = Vec::with_capacity(ranges.len());
        for (min_ev, max_ev) in ranges {
            let h = unsafe {
                SetWinEventHook(
                    min_ev,
                    max_ev,
                    None,
                    Some(ctx_menu_win_event_proc),
                    0,
                    0,
                    flags,
                )
            };
            if h.is_invalid() {
                warn!(min_ev, max_ev, "SetWinEventHook for context menu tracking returned invalid handle");
            } else {
                hooks.push(h);
            }
        }
        debug!(installed = hooks.len(), "Installed temporary context menu WinEvent hooks");
        Self(hooks)
    }
}

impl Drop for CtxMenuWinEventHooks {
    fn drop(&mut self) {
        for hook in self.0.drain(..) {
            if !hook.is_invalid() {
                unsafe {
                    let _ = UnhookWinEvent(hook);
                }
            }
        }
        CTX_MENU_TARGET_HWND.with(|c| c.set(0));
        CTX_MENU_EVENT_POSTED.with(|c| c.set(false));
        CTX_MENU_EVENT_QUEUE.with(|q| q.borrow_mut().clear());
    }
}

fn is_ignored_menu_tracker_class(cls: &str) -> bool {
    matches!(
        cls,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "TopLevelWindowForOverflowXamlIsland"
            | "NotifyIconOverflowWindow"
            | "Shell_InputSwitchTopLevelWindow"
            | "InputSwitchWindow"
            | "Shell_InputSwitchDismissOverlayWindow"
            | "tooltips_class32"
            | "SysShadow"
            | "MSCTFIME UI"
            | "IME"
            | "AuraBarTooltipWindow"
            | "AuraBarOverflowPopupWindow"
            | "AuraBarSegmentWindow"
            | "AuraBarCoordinatorWindow"
            | "AuraBarEdgeTriggerWindow"
    )
}

unsafe extern "system" fn ctx_menu_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    let target_raw = CTX_MENU_TARGET_HWND.with(Cell::get);
    if target_raw == 0 {
        return;
    }

    // Win32 menus emit EVENT_SYSTEM_MENUPOPUPSTART/END with OBJID_MENU (-3), so accept all id_object values.
    let is_menu_popup = matches!(event, EVENT_SYSTEM_MENUPOPUPSTART | EVENT_SYSTEM_MENUPOPUPEND);
    if !is_menu_popup {
        if event == EVENT_SYSTEM_FOREGROUND {
            if id_object != OBJID_WINDOW.0 {
                return;
            }
        } else if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 || hwnd.is_invalid()
        {
            return;
        }
    }

    let hwnd_raw = hwnd.0 as isize;
    CTX_MENU_EVENT_QUEUE.with(|q| {
        let mut queue = q.borrow_mut();
        if queue.len() >= MAX_CTX_MENU_EVENTS {
            queue.pop_front();
        }
        queue.push_back(CtxMenuWinEvent { event, hwnd_raw });
    });

    if !CTX_MENU_EVENT_POSTED.with(|f| f.replace(true)) {
        let _ = PostMessageW(
            Some(HWND(target_raw as *mut _)),
            WM_APP_CTX_MENU_EVENT,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

fn drain_ctx_menu_events() -> Vec<CtxMenuWinEvent> {
    CTX_MENU_EVENT_POSTED.with(|f| f.set(false));
    CTX_MENU_EVENT_QUEUE.with(|q| q.borrow_mut().drain(..).collect())
}

fn is_synthetic_mouse_message() -> bool {
    let extra = unsafe { GetMessageExtraInfo().0 as usize };
    extra == AURABAR_SYNTHETIC_INPUT_TAG
}

fn is_window_popup_or_menu_like(hwnd: HWND, cls: &str) -> bool {
    if cls == "#32768"
        || cls.contains("Menu")
        || cls.contains("Popup")
        || cls.contains("DropDown")
        || cls.contains("Chrome_WidgetWin")
        || cls == "Xaml_WindowedPopupClass"
    {
        return true;
    }
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    (style & WS_POPUP.0) != 0 || (ex_style & WS_EX_TOPMOST.0) != 0
}

fn read_rect_if_nonempty(hwnd: HWND) -> Option<RectPx> {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return None;
    }
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r).is_ok() } {
        let px = RectPx::from(r);
        if px.width() > 0 && px.height() > 0 {
            return Some(px);
        }
    }
    None
}

fn probe_active_win32_menu_hwnd(fallback_hwnd: HWND) -> (isize, Option<RectPx>) {
    if let Ok(menu) = unsafe { FindWindowW(w!("#32768"), PCWSTR::null()) } {
        if !menu.is_invalid() && unsafe { IsWindowVisible(menu).as_bool() } {
            return (menu.0 as isize, read_rect_if_nonempty(menu));
        }
    }
    if !fallback_hwnd.is_invalid() && unsafe { IsWindowVisible(fallback_hwnd).as_bool() } {
        let cls = window_class_name(fallback_hwnd);
        if !is_ignored_menu_tracker_class(&cls) {
            return (fallback_hwnd.0 as isize, read_rect_if_nonempty(fallback_hwnd));
        }
    }
    (0, None)
}

fn is_cursor_inside_hwnd(hwnd: HWND) -> bool {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt).is_err() } {
        return false;
    }
    read_rect_if_nonempty(hwnd)
        .is_some_and(|b| pt.x >= b.left && pt.x < b.right && pt.y >= b.top && pt.y < b.bottom)
}

fn poll_escape_or_enter_latched() -> bool {
    let esc = unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 };
    let ret = unsafe { GetAsyncKeyState(VK_RETURN.0 as i32) as u16 };
    (esc & 0x8001) != 0 || (ret & 0x8001) != 0
}

fn reset_escape_and_enter_latches() {
    unsafe {
        let _ = GetAsyncKeyState(VK_ESCAPE.0 as i32);
        let _ = GetAsyncKeyState(VK_RETURN.0 as i32);
    }
}

#[derive(Clone)]
pub struct OverflowGridItem {
    pub index: usize,
    pub name: String,
    pub icon: Option<Rc<IconImage>>,
}

pub struct PendingOverflowGrid {
    pub style: OverflowStyle,
    pub hmonitor_raw: isize,
    pub monitor_bounds: RectPx,
    pub dpi: u32,
    pub anchor_center_x: i32,
    pub anchor_top_y: i32,
    pub icon_size_dip: f32,
    pub tile_size_dip: f32,
    pub appearance: AppearanceConfig,
    pub render_ctx: Rc<RenderContext>,
    pub items: Vec<OverflowGridItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OverflowGridLayout {
    pub style: OverflowStyle,
    pub cols: usize,
    pub rows: usize,
    pub width_dip: f32,
    pub height_dip: f32,
    pub content_height_dip: f32,
    pub header_rect_dip: Option<[f32; 4]>,
    pub tile_rects_dip: Vec<[f32; 4]>,
}

/// Computes a compact 4-column Fluent tile grid layout in DIP using the default tile size (`34 DIP`).
pub fn compute_overflow_grid_layout(item_count: usize) -> OverflowGridLayout {
    compute_overflow_grid_layout_with_tile_size(item_count, TILE_SIZE_DIP)
}

/// Computes a compact 4-column Fluent tile grid layout in DIP for a configurable `tile_size_dip`.
pub fn compute_overflow_grid_layout_with_tile_size(
    item_count: usize,
    tile_size_dip: f32,
) -> OverflowGridLayout {
    if item_count == 0 {
        return OverflowGridLayout {
            style: OverflowStyle::Grid,
            cols: 0,
            rows: 0,
            width_dip: EMPTY_WIDTH_DIP,
            height_dip: EMPTY_HEIGHT_DIP,
            content_height_dip: EMPTY_HEIGHT_DIP,
            header_rect_dip: None,
            tile_rects_dip: Vec::new(),
        };
    }

    let tile_size = if tile_size_dip.is_finite() {
        tile_size_dip.clamp(24.0, 48.0)
    } else {
        TILE_SIZE_DIP
    };
    let cols = item_count.min(GRID_MAX_COLS);
    let rows = item_count.div_ceil(GRID_MAX_COLS);
    let width_dip = WINDOW_PAD_DIP * 2.0
        + cols as f32 * tile_size
        + (cols.saturating_sub(1)) as f32 * TILE_GAP_DIP;
    let height_dip = WINDOW_PAD_DIP * 2.0
        + rows as f32 * tile_size
        + (rows.saturating_sub(1)) as f32 * TILE_GAP_DIP;

    let mut tile_rects_dip = Vec::with_capacity(item_count);
    for idx in 0..item_count {
        let col = idx % GRID_MAX_COLS;
        let row = idx / GRID_MAX_COLS;
        let left = WINDOW_PAD_DIP + col as f32 * (tile_size + TILE_GAP_DIP);
        let top = WINDOW_PAD_DIP + row as f32 * (tile_size + TILE_GAP_DIP);
        tile_rects_dip.push([left, top, left + tile_size, top + tile_size]);
    }

    OverflowGridLayout {
        style: OverflowStyle::Grid,
        cols,
        rows,
        width_dip,
        height_dip,
        content_height_dip: height_dip,
        header_rect_dip: None,
        tile_rects_dip,
    }
}

/// Computes a single-column vertical Fluent list layout (`icon + label`) in DIP sharing the same
/// `AuraBarOverflowPopupWindow` host and context-menu state machine as `"grid"` mode.
pub fn compute_overflow_list_layout(
    items: &[OverflowGridItem],
    icon_size_dip: f32,
) -> OverflowGridLayout {
    let eff_icon = if icon_size_dip.is_finite() {
        icon_size_dip.clamp(12.0, 28.0)
    } else {
        TILE_ICON_SIZE_DIP
    };
    let max_chars = items
        .iter()
        .map(|it| it.name.chars().count())
        .max()
        .unwrap_or(0)
        .max(LIST_HEADER_TEXT.chars().count());
    let estimated_w = LIST_PAD_X_DIP * 2.0
        + LIST_ICON_LEFT_PAD_DIP
        + eff_icon
        + LIST_TEXT_GAP_DIP
        + max_chars as f32 * 7.1
        + LIST_TEXT_RIGHT_PAD_DIP
        + LIST_SCROLLBAR_GUTTER_DIP;
    let width_dip = if items.is_empty() {
        LIST_MIN_WIDTH_DIP
    } else {
        estimated_w.clamp(LIST_MIN_WIDTH_DIP, LIST_MAX_WIDTH_DIP)
    };
    let header_bottom = LIST_PAD_Y_DIP + LIST_HEADER_HEIGHT_DIP;
    let header_rect_dip = Some([
        LIST_PAD_X_DIP,
        LIST_PAD_Y_DIP,
        (width_dip - LIST_PAD_X_DIP).max(LIST_PAD_X_DIP + 1.0),
        header_bottom,
    ]);

    if items.is_empty() {
        let content_height_dip = header_bottom + LIST_ROW_HEIGHT_DIP + LIST_PAD_Y_DIP;
        return OverflowGridLayout {
            style: OverflowStyle::List,
            cols: 1,
            rows: 0,
            width_dip,
            height_dip: content_height_dip,
            content_height_dip,
            header_rect_dip,
            tile_rects_dip: Vec::new(),
        };
    }

    let mut tile_rects_dip = Vec::with_capacity(items.len());
    let mut y = header_bottom;
    let row_right = (width_dip - LIST_PAD_X_DIP).max(LIST_PAD_X_DIP + 1.0);
    for idx in 0..items.len() {
        if idx > 0 {
            y += LIST_ROW_GAP_DIP;
        }
        tile_rects_dip.push([LIST_PAD_X_DIP, y, row_right, y + LIST_ROW_HEIGHT_DIP]);
        y += LIST_ROW_HEIGHT_DIP;
    }
    let content_height_dip = y + LIST_PAD_Y_DIP;

    OverflowGridLayout {
        style: OverflowStyle::List,
        cols: 1,
        rows: items.len(),
        width_dip,
        height_dip: content_height_dip,
        content_height_dip,
        header_rect_dip,
        tile_rects_dip,
    }
}

/// Computes the overflow popup layout for either `OverflowStyle::Grid` or `OverflowStyle::List`.
pub fn compute_overflow_layout(
    style: OverflowStyle,
    items: &[OverflowGridItem],
    icon_size_dip: f32,
    tile_size_dip: f32,
) -> OverflowGridLayout {
    match style {
        OverflowStyle::Grid => compute_overflow_grid_layout_with_tile_size(items.len(), tile_size_dip),
        OverflowStyle::List => compute_overflow_list_layout(items, icon_size_dip),
    }
}

/// Computes an icon destination rectangle centered inside `tile` and snapped to whole physical
/// pixels at `scale` so 16 DIP icons render crisp without bilinear blurring.
pub fn snap_icon_rect_dip(tile: [f32; 4], icon_size_dip: f32, scale: f32) -> [f32; 4] {
    let eff_scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let [l, t, r, b] = tile;
    let tile_w = (r - l).max(1.0);
    let tile_h = (b - t).max(1.0);
    let eff_icon_dip = icon_size_dip.clamp(1.0, tile_w.min(tile_h));
    let icon_px = (eff_icon_dip * eff_scale).round().max(1.0);
    let snapped_size_dip = icon_px / eff_scale;

    let raw_left = l + (tile_w - snapped_size_dip) * 0.5;
    let raw_top = t + (tile_h - snapped_size_dip) * 0.5;
    let left = (raw_left * eff_scale).round() / eff_scale;
    let top = (raw_top * eff_scale).round() / eff_scale;
    [left, top, left + snapped_size_dip, top + snapped_size_dip]
}

/// Returns the tile index containing `(x_dip, y_dip)`, or `None` for padding/gaps/outside.
pub fn hit_test_overflow_grid_tile(
    layout: &OverflowGridLayout,
    x_dip: f32,
    y_dip: f32,
) -> Option<usize> {
    for (idx, &[l, t, r, b]) in layout.tile_rects_dip.iter().enumerate() {
        if x_dip >= l && x_dip < r && y_dip >= t && y_dip < b {
            return Some(idx);
        }
    }
    None
}

/// Returns the item index containing `(x_dip, y_dip)` for either `"grid"` or `"list"` layout
/// (excluding the `"list"` header and padding, and accounting for `scroll_offset_dip`).
pub fn hit_test_overflow_layout(
    layout: &OverflowGridLayout,
    x_dip: f32,
    y_dip: f32,
    scroll_offset_dip: f32,
    viewport_height_dip: f32,
) -> Option<usize> {
    match layout.style {
        OverflowStyle::Grid => hit_test_overflow_grid_tile(layout, x_dip, y_dip),
        OverflowStyle::List => {
            let header_bottom = layout
                .header_rect_dip
                .map_or(LIST_PAD_Y_DIP, |r| r[3]);
            let body_bottom = (viewport_height_dip - LIST_PAD_Y_DIP).max(header_bottom);
            if y_dip < header_bottom || y_dip >= body_bottom {
                return None;
            }
            let doc_y = y_dip + scroll_offset_dip.max(0.0);
            for (idx, &[l, t, r, b]) in layout.tile_rects_dip.iter().enumerate() {
                if x_dip >= l && x_dip < r && doc_y >= t && doc_y < b {
                    return Some(idx);
                }
            }
            None
        }
    }
}

/// Positions the grid/list popup centered above `anchor_top_y` / `anchor_center_x`, clamped inside
/// `monitor_bounds`.
pub fn compute_overflow_popup_rect(
    monitor_bounds: RectPx,
    anchor_center_x: i32,
    anchor_top_y: i32,
    width_px: i32,
    height_px: i32,
    scale: f32,
) -> RectPx {
    let eff_scale = if scale > 0.0 { scale } else { 1.0 };
    let margin = dip_to_px(POPUP_MONITOR_MARGIN_DIP, eff_scale).max(4);
    let gap = dip_to_px(POPUP_GAP_ABOVE_BAR_DIP, eff_scale).max(4);

    let safe_left = monitor_bounds.left + margin;
    let safe_right = (monitor_bounds.right - margin).max(safe_left + 1);
    let safe_top = monitor_bounds.top + margin;
    let safe_bottom = (monitor_bounds.bottom - margin).max(safe_top + 1);

    let ideal_bottom = (anchor_top_y - gap).min(safe_bottom).max(safe_top + 1);
    let max_h = (ideal_bottom - safe_top).max(1);
    let w = width_px.max(1).min(safe_right - safe_left);
    let h = height_px.max(1).min(max_h);

    let left = (anchor_center_x - w / 2).clamp(safe_left, (safe_right - w).max(safe_left));
    let bottom = ideal_bottom;
    let top = (bottom - h).max(safe_top);
    RectPx::new(left, top, left + w, top + h)
}

/// Moves keyboard selection inside a ragged row-major grid.
pub fn move_grid_selection(
    current: Option<usize>,
    count: usize,
    cols: usize,
    dx: isize,
    dy: isize,
) -> Option<usize> {
    if count == 0 || cols == 0 {
        return None;
    }
    let cur = match current {
        Some(idx) if idx < count => idx,
        _ => {
            return if dx < 0 || dy < 0 {
                Some(count - 1)
            } else {
                Some(0)
            };
        }
    };
    if dx != 0 {
        let len = count as isize;
        let next = (cur as isize + dx).rem_euclid(len) as usize;
        return Some(next);
    }
    if dy != 0 {
        let row = (cur / cols) as isize;
        let col = cur % cols;
        let total_rows = count.div_ceil(cols) as isize;
        let next_row = (row + dy).rem_euclid(total_rows) as usize;
        let candidate = next_row * cols + col;
        let clamped = if candidate < count {
            candidate
        } else {
            count - 1
        };
        return Some(clamped);
    }
    Some(cur)
}

fn ensure_overflow_popup_class_registered() {
    REGISTER_OVERFLOW_POPUP_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(overflow_popup_wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: OVERFLOW_POPUP_CLASS_NAME,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            warn!("RegisterClassExW(AuraBarOverflowPopupWindow) returned 0");
        }
    });
}

const fn rgba_f(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

fn compute_popup_clear_color(appearance: &AppearanceConfig) -> D2D1_COLOR_F {
    let base = ColorRgba::parse_hex(&appearance.tint_color, Some(appearance.tint_opacity))
        .unwrap_or(ColorRgba {
            r: 0x1E,
            g: 0x1E,
            b: 0x24,
            a: 210,
        });

    match appearance.backdrop {
        BackdropMode::SwcaAcrylic => rgba_f(0.0, 0.0, 0.0, 0.0),
        BackdropMode::DwmAcrylic | BackdropMode::Mica => {
            let menu_a = (appearance.tint_opacity.clamp(0.0, 1.0).max(0.76) * 0.86 * 255.0)
                .round() as u8;
            ColorRgba {
                r: base.r,
                g: base.g,
                b: base.b,
                a: menu_a,
            }
            .to_d2d_premultiplied()
        }
        BackdropMode::Solid => ColorRgba {
            r: base.r,
            g: base.g,
            b: base.b,
            a: 255,
        }
        .to_d2d_premultiplied(),
    }
}

struct OverflowPopupState {
    hwnd: HWND,
    style: OverflowStyle,
    our_pid: u32,
    monitor_bounds: RectPx,
    anchor_center_x: i32,
    anchor_top_y: i32,
    dpi: u32,
    width_px: u32,
    height_px: u32,
    icon_size_dip: f32,
    tile_size_dip: f32,
    appearance: AppearanceConfig,
    render_ctx: Rc<RenderContext>,
    items: Vec<OverflowGridItem>,
    layout: OverflowGridLayout,
    scroll_offset_dip: f32,
    selected_idx: Option<usize>,
    pressed_idx: Option<usize>,
    right_pressed_idx: Option<usize>,
    tooltip_hover: TooltipHoverState<usize>,
    tooltip: FluentTooltip,
    context_menu_fsm: OverflowContextMenuFsm,
    ctx_menu_hooks: Option<CtxMenuWinEventHooks>,
    ctx_menu_watchdog_armed: bool,
    ctx_menu_switch_armed: bool,
    ctx_menu_rbutton_poll_armed: bool,
    ignore_synthetic_escape_until_ms: u64,
    ignore_inactive_until: Option<Instant>,
    pending_switch_rmb: Option<(usize, usize, i32, i32)>,
    pre_grid_fg_raw: isize,
    pre_inject_fg_raw: isize,
    rmb_injected: bool,
    started_at: Instant,
    mouse_tracking: bool,
    ready_for_deactivate: bool,
    done: bool,
    target: Option<ID2D1HwndRenderTarget>,
    tile_bitmaps: HashMap<usize, ID2D1Bitmap>,
    badge_fmt: Option<IDWriteTextFormat>,
    empty_fmt: Option<IDWriteTextFormat>,
    list_header_fmt: Option<IDWriteTextFormat>,
    list_item_fmt: Option<IDWriteTextFormat>,
}

impl OverflowPopupState {
    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn viewport_height_dip(&self) -> f32 {
        px_to_dip(self.height_px as i32, dpi_to_scale(self.dpi))
    }

    fn max_scroll_dip(&self) -> f32 {
        if self.style != OverflowStyle::List {
            return 0.0;
        }
        (self.layout.content_height_dip - self.viewport_height_dip()).max(0.0)
    }

    fn clamp_scroll(&mut self) {
        let max_s = self.max_scroll_dip();
        self.scroll_offset_dip = self.scroll_offset_dip.clamp(0.0, max_s);
    }

    fn ensure_selected_visible(&mut self) {
        if self.style != OverflowStyle::List {
            return;
        }
        let Some(idx) = self.selected_idx else {
            return;
        };
        let Some(&[_, row_top, _, row_bottom]) = self.layout.tile_rects_dip.get(idx) else {
            return;
        };
        let header_bottom = self
            .layout
            .header_rect_dip
            .map_or(LIST_PAD_Y_DIP, |r| r[3]);
        let body_h = (self.viewport_height_dip() - header_bottom - LIST_PAD_Y_DIP).max(1.0);
        let vis_top = header_bottom + self.scroll_offset_dip;
        let vis_bottom = vis_top + body_h;
        if row_top < vis_top {
            self.scroll_offset_dip = (row_top - header_bottom).max(0.0);
        } else if row_bottom > vis_bottom {
            self.scroll_offset_dip = row_bottom - header_bottom - body_h;
        }
        self.clamp_scroll();
    }

    fn hit_test_client_dip(&self, x_dip: f32, y_dip: f32) -> Option<usize> {
        hit_test_overflow_layout(
            &self.layout,
            x_dip,
            y_dip,
            self.scroll_offset_dip,
            self.viewport_height_dip(),
        )
    }

    fn drop_d2d_resources(&mut self) {
        self.tile_bitmaps.clear();
        self.target = None;
        self.badge_fmt = None;
        self.empty_fmt = None;
        self.list_header_fmt = None;
        self.list_item_fmt = None;
    }

    fn is_ignoring_synthetic_escape(&self, now_ms: u64) -> bool {
        self.ignore_synthetic_escape_until_ms > now_ms
    }

    fn stop_rbutton_release_poll(&mut self) {
        if self.ctx_menu_rbutton_poll_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_RBUTTON_RELEASE_POLL);
            }
            self.ctx_menu_rbutton_poll_armed = false;
        }
    }

    fn refresh_hover_from_cursor(&mut self) -> bool {
        let mut pt = POINT::default();
        let hit = if unsafe { GetCursorPos(&mut pt).is_ok() } {
            let (_, tile) = self.hit_test_screen_point_tile(pt.x, pt.y);
            tile
        } else {
            None
        };
        let changed = hit != self.selected_idx
            || self.pressed_idx.is_some()
            || self.right_pressed_idx.is_some();
        self.selected_idx = hit;
        self.pressed_idx = None;
        self.right_pressed_idx = None;
        changed
    }

    fn stop_context_menu_tracking(&mut self) {
        if self.ctx_menu_watchdog_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_CONTEXT_MENU_WATCHDOG);
            }
            self.ctx_menu_watchdog_armed = false;
        }
        if self.ctx_menu_switch_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_CONTEXT_MENU_SWITCH);
            }
            self.ctx_menu_switch_armed = false;
        }
        self.stop_rbutton_release_poll();
        self.ignore_synthetic_escape_until_ms = 0;
        self.pending_switch_rmb = None;
        self.ctx_menu_hooks.take();
    }

    fn hit_test_screen_point_tile(&self, sx: i32, sy: i32) -> (bool, Option<usize>) {
        if !unsafe { IsWindowVisible(self.hwnd).as_bool() } {
            return (false, None);
        }
        let Some(b) = read_rect_if_nonempty(self.hwnd) else {
            return (false, None);
        };
        if sx < b.left || sx >= b.right || sy < b.top || sy >= b.bottom {
            return (false, None);
        }
        let scale = dpi_to_scale(self.dpi);
        let tile = self.hit_test_client_dip(
            px_to_dip(sx - b.left, scale),
            px_to_dip(sy - b.top, scale),
        );
        (true, tile)
    }

    fn tile_screen_rect(&self, tile_idx: usize) -> RectPx {
        let win = read_rect_if_nonempty(self.hwnd).unwrap_or_default();
        let Some(&[l, t, r, b]) = self.layout.tile_rects_dip.get(tile_idx) else {
            return win;
        };
        let scale = dpi_to_scale(self.dpi);
        let scroll_y = if self.style == OverflowStyle::List {
            self.scroll_offset_dip
        } else {
            0.0
        };
        let eff_t = (t - scroll_y).max(0.0);
        let eff_b = (b - scroll_y).min(self.viewport_height_dip()).max(eff_t);
        RectPx::new(
            win.left + dip_to_px(l, scale),
            win.top + dip_to_px(eff_t, scale),
            win.left + dip_to_px(r, scale),
            win.top + dip_to_px(eff_b, scale),
        )
    }

    fn screen_point_for_client(&self, cx: i32, cy: i32) -> (i32, i32) {
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt).is_ok() } {
            return (pt.x, pt.y);
        }
        if let Some(win) = read_rect_if_nonempty(self.hwnd) {
            (win.left + cx, win.top + cy)
        } else {
            (cx, cy)
        }
    }

    fn cancel_tooltip(&mut self) {
        if self.tooltip_hover.is_timer_armed() {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_OVERFLOW_TOOLTIP);
            }
        }
        self.tooltip_hover.on_hide();
        self.tooltip.reset_hover_state();
    }

    fn is_tooltip_suppressed(&self) -> bool {
        let (left_down, right_down) = is_mouse_button_down();
        is_tooltip_blocked(TooltipBlockContext {
            overflow_context_menu_active: self.context_menu_fsm.is_active(),
            pinned_menu_session_active: false,
            popup_menu_open: is_popup_menu_open(),
            overflow_grid_open: false,
            left_button_down: self.pressed_idx.is_some() || left_down,
            right_button_down: self.right_pressed_idx.is_some() || right_down,
        })
    }

    fn show_tooltip_for_tile(&mut self, idx: usize) {
        if self.is_tooltip_suppressed() {
            self.cancel_tooltip();
            return;
        }
        let Some(item) = self.items.get(idx) else {
            self.cancel_tooltip();
            return;
        };
        let Some(&[l, _, r, _]) = self.layout.tile_rects_dip.get(idx) else {
            self.cancel_tooltip();
            return;
        };
        let mut wr = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut wr).is_err() } {
            return;
        }
        let scale = dpi_to_scale(self.dpi);
        let anchor_cx = wr.left + dip_to_px((l + r) * 0.5, scale);
        let anchor_top = wr.top;
        self.tooltip.show_or_update(
            self.monitor_bounds,
            self.dpi,
            anchor_cx,
            anchor_top,
            &item.name,
            &self.appearance,
        );
        self.tooltip_hover.set_visible(self.tooltip.is_visible());
    }

    fn schedule_tooltip_for_tile(&mut self, idx: Option<usize>) {
        let blocked = self.is_tooltip_suppressed();
        match self.tooltip_hover.on_hover_changed(idx, blocked) {
            TooltipHoverAction::None => {}
            TooltipHoverAction::HideAndCancel => {
                self.cancel_tooltip();
            }
            TooltipHoverAction::ShowImmediate(i) => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_OVERFLOW_TOOLTIP);
                }
                self.show_tooltip_for_tile(i);
            }
            TooltipHoverAction::ArmTimer(_) => unsafe {
                let _ = SetTimer(
                    Some(self.hwnd),
                    TIMER_OVERFLOW_TOOLTIP,
                    OVERFLOW_TOOLTIP_DELAY_MS,
                    None,
                );
            },
        }
    }

    fn ensure_target(&mut self) -> Option<ID2D1HwndRenderTarget> {
        if self.target.is_none() {
            let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: self.dpi as f32,
                dpiY: self.dpi as f32,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd: self.hwnd,
                pixelSize: D2D_SIZE_U {
                    width: self.width_px.max(1),
                    height: self.height_px.max(1),
                },
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
            };
            let rt = unsafe {
                self.render_ctx
                    .d2d_factory
                    .CreateHwndRenderTarget(&rt_props, &hwnd_props)
                    .ok()?
            };
            self.tile_bitmaps.clear();
            self.target = Some(rt);
        }
        if self.badge_fmt.is_none() {
            let badge_font = (self.icon_size_dip * 0.62).clamp(9.0, 14.0);
            self.badge_fmt = self.render_ctx.create_badge_text_format(badge_font).ok();
        }
        if self.empty_fmt.is_none() {
            let fmt = self.render_ctx.create_text_format(12.0).ok();
            if let Some(ref f) = fmt {
                unsafe {
                    let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                }
            }
            self.empty_fmt = fmt;
        }
        if self.style == OverflowStyle::List {
            if self.list_header_fmt.is_none() {
                self.list_header_fmt = self.render_ctx.create_label_text_format(11.5, true).ok();
            }
            if self.list_item_fmt.is_none() {
                self.list_item_fmt = self.render_ctx.create_label_text_format(13.0, false).ok();
            }
        }
        self.target.clone()
    }

    fn get_or_upload_bitmap(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        idx: usize,
        img: &IconImage,
    ) -> Option<ID2D1Bitmap> {
        if let Some(bmp) = self.tile_bitmaps.get(&idx) {
            return Some(bmp.clone());
        }
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let pitch = img.width.checked_mul(4)?;
        let size = D2D_SIZE_U {
            width: img.width,
            height: img.height,
        };
        let bmp = unsafe {
            rt.CreateBitmap(
                size,
                Some(img.bgra_premultiplied.as_ptr().cast()),
                pitch,
                &props,
            )
            .ok()?
        };
        self.tile_bitmaps.insert(idx, bmp.clone());
        Some(bmp)
    }

    fn paint(&mut self) {
        let Some(rt) = self.ensure_target() else {
            return;
        };

        let mut bitmaps: Vec<Option<ID2D1Bitmap>> = Vec::with_capacity(self.items.len());
        for idx in 0..self.items.len() {
            let bmp = self.items[idx]
                .icon
                .as_ref()
                .cloned()
                .and_then(|img| self.get_or_upload_bitmap(&rt, idx, &img));
            bitmaps.push(bmp);
        }

        let scale = dpi_to_scale(self.dpi);
        let width_dip = px_to_dip(self.width_px as i32, scale);
        let height_dip = px_to_dip(self.height_px as i32, scale);
        let dark = self.appearance.dark_mode;
        let clear_color = compute_popup_clear_color(&self.appearance);

        let text_primary = if dark {
            rgba_f(0.95, 0.96, 0.99, 0.95)
        } else {
            rgba_f(0.09, 0.10, 0.14, 0.95)
        };
        let text_muted = if dark {
            rgba_f(0.80, 0.83, 0.89, 0.72)
        } else {
            rgba_f(0.24, 0.27, 0.34, 0.74)
        };
        let hover_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.10)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.07)
        };
        let press_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.16)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.12)
        };
        let fallback_bg = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.14)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.11)
        };
        let hairline = if dark {
            rgba_f(1.0, 1.0, 1.0, 0.12)
        } else {
            rgba_f(0.0, 0.0, 0.0, 0.10)
        };

        unsafe {
            rt.BeginDraw();
            rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            rt.Clear(Some(&clear_color));

            if let Ok(border_brush) = rt.CreateSolidColorBrush(&hairline, None) {
                let inset = 0.5;
                let frame = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: inset,
                        top: inset,
                        right: (width_dip - inset).max(inset),
                        bottom: (height_dip - inset).max(inset),
                    },
                    radiusX: 8.0,
                    radiusY: 8.0,
                };
                rt.DrawRoundedRectangle(&frame, &border_brush, 1.0, None);
            }

            if self.style == OverflowStyle::List {
                let text_opts =
                    D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT;
                let max_scroll = self.max_scroll_dip();
                let scrollable = max_scroll > 0.01;
                let right_inset = if scrollable {
                    LIST_PAD_X_DIP + LIST_SCROLLBAR_GUTTER_DIP
                } else {
                    LIST_PAD_X_DIP
                };
                let header_bottom = self
                    .layout
                    .header_rect_dip
                    .map_or(LIST_PAD_Y_DIP + LIST_HEADER_HEIGHT_DIP, |r| r[3]);

                if let (Some(fmt), Some(hr), Ok(brush)) = (
                    self.list_header_fmt.as_ref(),
                    self.layout.header_rect_dip,
                    rt.CreateSolidColorBrush(&text_muted, None),
                ) {
                    let tr = D2D_RECT_F {
                        left: hr[0] + LIST_ICON_LEFT_PAD_DIP,
                        top: hr[1],
                        right: (width_dip - right_inset - LIST_TEXT_RIGHT_PAD_DIP)
                            .max(hr[0] + LIST_ICON_LEFT_PAD_DIP),
                        bottom: hr[3],
                    };
                    let utf16: Vec<u16> = LIST_HEADER_TEXT.encode_utf16().collect();
                    rt.DrawText(
                        &utf16,
                        fmt,
                        &tr,
                        &brush,
                        text_opts,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }

                let clip_rect = D2D_RECT_F {
                    left: 1.0,
                    top: header_bottom,
                    right: (width_dip - 1.0).max(1.0),
                    bottom: (height_dip - LIST_PAD_Y_DIP).max(header_bottom),
                };
                rt.PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);

                if self.items.is_empty() {
                    if let (Some(fmt), Ok(brush)) = (
                        self.empty_fmt.as_ref(),
                        rt.CreateSolidColorBrush(&text_muted, None),
                    ) {
                        let tr = D2D_RECT_F {
                            left: LIST_PAD_X_DIP,
                            top: header_bottom,
                            right: (width_dip - LIST_PAD_X_DIP).max(LIST_PAD_X_DIP),
                            bottom: (height_dip - LIST_PAD_Y_DIP).max(header_bottom),
                        };
                        let utf16: Vec<u16> = "Нет скрытых значков".encode_utf16().collect();
                        rt.DrawText(
                            &utf16,
                            fmt,
                            &tr,
                            &brush,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                            DWRITE_MEASURING_MODE_NATURAL,
                        );
                    }
                } else {
                    let brush_hover = rt.CreateSolidColorBrush(&hover_bg, None).ok();
                    let brush_press = rt.CreateSolidColorBrush(&press_bg, None).ok();
                    let brush_fallback = rt.CreateSolidColorBrush(&fallback_bg, None).ok();
                    let brush_text = rt.CreateSolidColorBrush(&text_primary, None).ok();
                    let scroll_y = self.scroll_offset_dip;
                    let row_right = (width_dip - right_inset).max(LIST_PAD_X_DIP + 1.0);

                    for (idx, (item, &[l, raw_t, _, raw_b])) in self
                        .items
                        .iter()
                        .zip(&self.layout.tile_rects_dip)
                        .enumerate()
                    {
                        let t = raw_t - scroll_y;
                        let b = raw_b - scroll_y;
                        if b < clip_rect.top || t > clip_rect.bottom {
                            continue;
                        }
                        let is_pressed =
                            self.pressed_idx == Some(idx) || self.right_pressed_idx == Some(idx);
                        let is_selected = self.selected_idx == Some(idx);

                        let bg = if is_pressed {
                            brush_press.as_ref()
                        } else if is_selected {
                            brush_hover.as_ref()
                        } else {
                            None
                        };
                        if let Some(bg_brush) = bg {
                            let pill = D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: l,
                                    top: t + 1.0,
                                    right: row_right,
                                    bottom: b - 1.0,
                                },
                                radiusX: 5.0,
                                radiusY: 5.0,
                            };
                            rt.FillRoundedRectangle(&pill, bg_brush);
                        }

                        let icon_slot_left = l + LIST_ICON_LEFT_PAD_DIP;
                        let [il, it, ir, ib] = snap_icon_rect_dip(
                            [
                                icon_slot_left,
                                t,
                                icon_slot_left + self.icon_size_dip,
                                b,
                            ],
                            self.icon_size_dip,
                            scale,
                        );
                        let icon_rect = D2D_RECT_F {
                            left: il,
                            top: it,
                            right: ir,
                            bottom: ib,
                        };
                        if let Some(bmp) = bitmaps.get(idx).and_then(|o| o.as_ref()) {
                            rt.DrawBitmap(
                                bmp,
                                Some(&icon_rect),
                                1.0,
                                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                None,
                            );
                        } else if let Some(fb) = brush_fallback.as_ref() {
                            let badge = D2D1_ROUNDED_RECT {
                                rect: icon_rect,
                                radiusX: 4.0,
                                radiusY: 4.0,
                            };
                            rt.FillRoundedRectangle(&badge, fb);
                            if let (Some(fmt), Some(tb)) =
                                (self.badge_fmt.as_ref(), brush_text.as_ref())
                            {
                                let initial: String = item
                                    .name
                                    .trim()
                                    .chars()
                                    .find(|c| c.is_alphanumeric())
                                    .or_else(|| item.name.trim().chars().next())
                                    .unwrap_or('?')
                                    .to_uppercase()
                                    .collect();
                                let utf16: Vec<u16> = initial.encode_utf16().collect();
                                rt.DrawText(
                                    &utf16,
                                    fmt,
                                    &icon_rect,
                                    tb,
                                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                    DWRITE_MEASURING_MODE_NATURAL,
                                );
                            }
                        }

                        let text_left = ir + LIST_TEXT_GAP_DIP;
                        let text_right = (row_right - LIST_TEXT_RIGHT_PAD_DIP).max(text_left + 1.0);
                        if let (Some(fmt), Some(tb)) =
                            (self.list_item_fmt.as_ref(), brush_text.as_ref())
                        {
                            let text_rect = D2D_RECT_F {
                                left: text_left,
                                top: t,
                                right: text_right,
                                bottom: b,
                            };
                            let utf16: Vec<u16> = item.name.encode_utf16().collect();
                            rt.DrawText(
                                &utf16,
                                fmt,
                                &text_rect,
                                tb,
                                text_opts,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );
                        }
                    }
                }

                rt.PopAxisAlignedClip();

                if scrollable {
                    let scrollbar_color = if dark {
                        rgba_f(1.0, 1.0, 1.0, 0.28)
                    } else {
                        rgba_f(0.0, 0.0, 0.0, 0.24)
                    };
                    if let Ok(sb) = rt.CreateSolidColorBrush(&scrollbar_color, None) {
                        let track_top = header_bottom + 2.0;
                        let track_bottom = (height_dip - LIST_PAD_Y_DIP - 2.0).max(track_top + 1.0);
                        let track_h = track_bottom - track_top;
                        let ratio = (height_dip / self.layout.content_height_dip.max(1.0))
                            .clamp(0.1, 1.0);
                        let thumb_h = (track_h * ratio).max(20.0).min(track_h);
                        let frac = (self.scroll_offset_dip / max_scroll.max(1.0)).clamp(0.0, 1.0);
                        let thumb_top = track_top + (track_h - thumb_h) * frac;
                        let thumb = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: width_dip - 6.0,
                                top: thumb_top,
                                right: width_dip - 3.0,
                                bottom: thumb_top + thumb_h,
                            },
                            radiusX: 1.5,
                            radiusY: 1.5,
                        };
                        rt.FillRoundedRectangle(&thumb, &sb);
                    }
                }
            } else if self.items.is_empty() {
                if let (Some(fmt), Ok(brush)) = (
                    self.empty_fmt.as_ref(),
                    rt.CreateSolidColorBrush(&text_muted, None),
                ) {
                    let tr = D2D_RECT_F {
                        left: WINDOW_PAD_DIP,
                        top: WINDOW_PAD_DIP,
                        right: (width_dip - WINDOW_PAD_DIP).max(WINDOW_PAD_DIP),
                        bottom: (height_dip - WINDOW_PAD_DIP).max(WINDOW_PAD_DIP),
                    };
                    let utf16: Vec<u16> = "Нет скрытых значков".encode_utf16().collect();
                    rt.DrawText(
                        &utf16,
                        fmt,
                        &tr,
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            } else {
                let brush_hover = rt.CreateSolidColorBrush(&hover_bg, None).ok();
                let brush_press = rt.CreateSolidColorBrush(&press_bg, None).ok();
                let brush_fallback = rt.CreateSolidColorBrush(&fallback_bg, None).ok();
                let brush_text = rt.CreateSolidColorBrush(&text_primary, None).ok();

                for (idx, (item, &[l, t, r, b])) in self
                    .items
                    .iter()
                    .zip(&self.layout.tile_rects_dip)
                    .enumerate()
                {
                    let is_pressed =
                        self.pressed_idx == Some(idx) || self.right_pressed_idx == Some(idx);
                    let is_selected = self.selected_idx == Some(idx);

                    let bg = if is_pressed {
                        brush_press.as_ref()
                    } else if is_selected {
                        brush_hover.as_ref()
                    } else {
                        None
                    };
                    if let Some(bg_brush) = bg {
                        let pill = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: l,
                                top: t,
                                right: r,
                                bottom: b,
                            },
                            radiusX: 6.0,
                            radiusY: 6.0,
                        };
                        rt.FillRoundedRectangle(&pill, bg_brush);
                    }

                    let [il, it, ir, ib] =
                        snap_icon_rect_dip([l, t, r, b], self.icon_size_dip, scale);
                    let icon_rect = D2D_RECT_F {
                        left: il,
                        top: it,
                        right: ir,
                        bottom: ib,
                    };

                    if let Some(bmp) = bitmaps.get(idx).and_then(|o| o.as_ref()) {
                        rt.DrawBitmap(
                            bmp,
                            Some(&icon_rect),
                            1.0,
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    } else if let Some(fb) = brush_fallback.as_ref() {
                        let badge = D2D1_ROUNDED_RECT {
                            rect: icon_rect,
                            radiusX: 4.0,
                            radiusY: 4.0,
                        };
                        rt.FillRoundedRectangle(&badge, fb);
                        if let (Some(fmt), Some(tb)) = (self.badge_fmt.as_ref(), brush_text.as_ref())
                        {
                            let initial: String = item
                                .name
                                .trim()
                                .chars()
                                .find(|c| c.is_alphanumeric())
                                .or_else(|| item.name.trim().chars().next())
                                .unwrap_or('?')
                                .to_uppercase()
                                .collect();
                            let utf16: Vec<u16> = initial.encode_utf16().collect();
                            rt.DrawText(
                                &utf16,
                                fmt,
                                &icon_rect,
                                tb,
                                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );
                        }
                    }
                }
            }

            if let Err(err) = rt.EndDraw(None, None) {
                if err.code() == D2DERR_RECREATE_TARGET {
                    warn!("D2DERR_RECREATE_TARGET in overflow grid popup; dropping render target");
                    self.drop_d2d_resources();
                } else {
                    warn!(error = %err, "Overflow grid popup D2D EndDraw failed");
                }
            }
        }
    }
}

struct OverflowPopupGuard {
    hwnd: HWND,
}

impl Drop for OverflowPopupGuard {
    fn drop(&mut self) {
        CTX_MENU_ACTION_CB.with(|c| c.set(None));
        ACTIVE_OVERFLOW_GRID_HWND.with(|c| c.set(0));
        ACTIVE_OVERFLOW_POPUP_HMONITOR.with(|c| c.set(0));
        PENDING_OVERFLOW_GRID_ITEMS.with(|slot| {
            slot.borrow_mut().take();
        });
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_OVERFLOW_TOOLTIP);
            let _ = KillTimer(Some(self.hwnd), TIMER_CONTEXT_MENU_WATCHDOG);
            let _ = KillTimer(Some(self.hwnd), TIMER_CONTEXT_MENU_SWITCH);
            let _ = KillTimer(Some(self.hwnd), TIMER_RBUTTON_RELEASE_POLL);
            if IsWindow(Some(self.hwnd)).as_bool() {
                let raw = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0)
                    as *mut RefCell<OverflowPopupState>;
                if !raw.is_null() {
                    let st = Box::from_raw(raw);
                    if let Ok(mut inner) = st.try_borrow_mut() {
                        inner.stop_context_menu_tracking();
                        inner.cancel_tooltip();
                        inner.drop_d2d_resources();
                    }
                    drop(st);
                }
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

enum DeferredGridEffect {
    EnterContextMenu,
    BeginWaitRbuttonRelease { tile_idx: usize },
    BeginMenuSwitch,
    ResumeGridOpen,
    DismissMenuAndCloseGrid,
    CloseGrid,
    Notify(OverflowGridAction),
}

unsafe fn send_safe_escape_to_foreign_menu(hwnd: HWND, cell: &RefCell<OverflowPopupState>) {
    let fg = GetForegroundWindow();
    let fg_raw = fg.0 as isize;
    let fg_pid = if fg.is_invalid() {
        0
    } else {
        window_process_id(fg)
    };
    let our_pid = GetCurrentProcessId();
    if can_safely_send_escape_to_foreign_menu(fg_raw, hwnd.0 as isize, fg_pid, our_pid) {
        if let Ok(mut st) = cell.try_borrow_mut() {
            st.ignore_synthetic_escape_until_ms =
                st.now_ms().saturating_add(SYNTHETIC_ESCAPE_IGNORE_MS);
        }
        send_escape_key();
    } else {
        debug!(
            fg_hwnd = format_args!("0x{fg_raw:X}"),
            grid_hwnd = format_args!("0x{:X}", hwnd.0 as isize),
            fg_pid,
            our_pid,
            "Skipped synthetic VK_ESCAPE because foreground window is not a foreign process"
        );
    }
}

unsafe fn apply_deferred_grid_effects(
    hwnd: HWND,
    cell: &RefCell<OverflowPopupState>,
    effects: Vec<DeferredGridEffect>,
) {
    for effect in effects {
        match effect {
            DeferredGridEffect::EnterContextMenu => {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    st.stop_rbutton_release_poll();
                    st.rmb_injected = false;
                    st.pre_inject_fg_raw = 0;
                    if st.ctx_menu_hooks.is_none() {
                        st.ctx_menu_hooks = Some(CtxMenuWinEventHooks::install(hwnd));
                    }
                    if !st.ctx_menu_watchdog_armed {
                        let _ = SetTimer(
                            Some(hwnd),
                            TIMER_CONTEXT_MENU_WATCHDOG,
                            CONTEXT_MENU_WATCHDOG_MS,
                            None,
                        );
                        st.ctx_menu_watchdog_armed = true;
                    }
                }
                debug!(
                    hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                    "Entering overflow grid context_menu_active mode"
                );
                reset_escape_and_enter_latches();
                // Keep the AuraBar grid VISIBLE (never SW_HIDE!) behind the context menu.
                // Never enable WS_EX_TRANSPARENT: TrayIconHost dispatches direct PostMessageW.
                apply_grid_click_through_and_zorder(hwnd, false, false);
                emit_grid_action(OverflowGridAction::ContextMenuModeChanged { active: true });
            }
            DeferredGridEffect::BeginWaitRbuttonRelease { tile_idx } => {
                debug!(
                    hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                    tile_idx,
                    poll_ms = RBUTTON_RELEASE_POLL_MS,
                    "Previous menu already closed while RMB held on tile: keeping grid open (NO VK_ESCAPE) and waiting for physical RMB release"
                );
                // Immediately clear WS_EX_TRANSPARENT so the grid can receive WM_RBUTTONUP and
                // refresh hover highlight without releasing LockChanged(true) or hiding the grid.
                apply_grid_click_through_and_zorder(hwnd, false, false);
                let mut repaint = false;
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    st.rmb_injected = false;
                    st.pre_inject_fg_raw = 0;
                    if st.selected_idx != Some(tile_idx) {
                        st.selected_idx = Some(tile_idx);
                        repaint = true;
                    }
                    let _ = SetTimer(
                        Some(hwnd),
                        TIMER_RBUTTON_RELEASE_POLL,
                        RBUTTON_RELEASE_POLL_MS,
                        None,
                    );
                    st.ctx_menu_rbutton_poll_armed = true;
                }
                if repaint {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                // Abort any lingering donor timers from the previous tile without releasing LockChanged(true).
                emit_grid_action(OverflowGridAction::AbortPendingRmb);
            }
            DeferredGridEffect::BeginMenuSwitch => {
                debug!(
                    hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                    delay_ms = CONTEXT_MENU_SWITCH_DELAY_MS,
                    "Switching RMB to another tile while custom menu active: dismissing foreign menu safely and arming switch timer"
                );
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    st.stop_rbutton_release_poll();
                    st.rmb_injected = false;
                    st.pre_inject_fg_raw = 0;
                    let _ = SetTimer(
                        Some(hwnd),
                        TIMER_CONTEXT_MENU_SWITCH,
                        CONTEXT_MENU_SWITCH_DELAY_MS,
                        None,
                    );
                    st.ctx_menu_switch_armed = true;
                }
                // Abort any previous pending RMB donor timers before dismissing the foreign menu.
                emit_grid_action(OverflowGridAction::AbortPendingRmb);
                send_safe_escape_to_foreign_menu(hwnd, cell);
            }
            DeferredGridEffect::ResumeGridOpen => {
                debug!(
                    hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                    grace_ms = RESUME_GRID_IGNORE_INACTIVE_MS,
                    "Exiting context_menu_active mode -> resuming open grid"
                );
                let grace_deadline =
                    Instant::now() + Duration::from_millis(RESUME_GRID_IGNORE_INACTIVE_MS);
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.stop_context_menu_tracking();
                    st.rmb_injected = false;
                    st.pre_inject_fg_raw = 0;
                    st.ready_for_deactivate = false;
                    st.ignore_inactive_until = Some(grace_deadline);
                }
                emit_grid_action(OverflowGridAction::ContextMenuModeChanged { active: false });
                if !IsWindowVisible(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                }
                // Immediately clear WS_EX_TRANSPARENT, restore HWND_TOPMOST, and refresh hover tile.
                apply_grid_click_through_and_zorder(hwnd, false, true);
                force_foreground_window(hwnd);
                let post_focus_deadline =
                    Instant::now() + Duration::from_millis(RESUME_GRID_IGNORE_INACTIVE_MS);
                let mut repaint = false;
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_CANCEL | TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                    st.mouse_tracking = false;
                    repaint = st.refresh_hover_from_cursor();
                    st.ignore_inactive_until = Some(post_focus_deadline);
                    st.ready_for_deactivate = true;
                }
                if repaint {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            DeferredGridEffect::DismissMenuAndCloseGrid => {
                debug!(
                    hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                    "Dismissing foreign context menu (if active) and closing overflow grid"
                );
                send_safe_escape_to_foreign_menu(hwnd, cell);
                apply_grid_click_through_and_zorder(hwnd, false, false);
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.stop_context_menu_tracking();
                    st.cancel_tooltip();
                    st.done = true;
                }
                emit_grid_action(OverflowGridAction::ContextMenuModeChanged { active: false });
            }
            DeferredGridEffect::CloseGrid => {
                debug!(
                    hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                    "Closing overflow grid"
                );
                apply_grid_click_through_and_zorder(hwnd, false, false);
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.stop_context_menu_tracking();
                    st.cancel_tooltip();
                    st.done = true;
                }
                emit_grid_action(OverflowGridAction::ContextMenuModeChanged { active: false });
            }
            DeferredGridEffect::Notify(action) => {
                emit_grid_action(action);
            }
        }
    }
}

fn push_fsm_action(effects: &mut Vec<DeferredGridEffect>, action: ContextMenuAction) {
    match action {
        ContextMenuAction::None => {}
        ContextMenuAction::EnterContextMenuMode => {
            effects.push(DeferredGridEffect::EnterContextMenu);
        }
        ContextMenuAction::WaitForRbuttonRelease { tile_idx } => {
            effects.push(DeferredGridEffect::BeginWaitRbuttonRelease { tile_idx });
        }
        ContextMenuAction::SwitchContextMenu { .. } => {
            effects.push(DeferredGridEffect::BeginMenuSwitch);
        }
        ContextMenuAction::CompleteMenuSwitch { .. } => {
            effects.push(DeferredGridEffect::EnterContextMenu);
        }
        ContextMenuAction::ResumeGridOpen => {
            effects.push(DeferredGridEffect::ResumeGridOpen);
        }
        ContextMenuAction::DismissMenuAndCloseGrid => {
            effects.push(DeferredGridEffect::DismissMenuAndCloseGrid);
        }
        ContextMenuAction::CloseGrid => {
            effects.push(DeferredGridEffect::CloseGrid);
        }
    }
}

fn client_coords_from_lparam(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

unsafe extern "system" fn overflow_popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.paint();
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if is_synthetic_mouse_message() {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if !st.mouse_tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        if TrackMouseEvent(&mut tme).is_ok() {
                            st.mouse_tracking = true;
                        }
                    }
                    let scale = dpi_to_scale(st.dpi);
                    let hit = st.hit_test_client_dip(
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    );
                    let changed = hit != st.selected_idx;
                    st.selected_idx = hit;
                    if st.is_tooltip_suppressed() {
                        st.cancel_tooltip();
                    } else {
                        st.schedule_tooltip_for_tile(hit);
                    }
                    changed
                } else {
                    false
                }
            } else {
                false
            };
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_OVERFLOW_TOOLTIP => {
            let _ = KillTimer(Some(hwnd), TIMER_OVERFLOW_TOOLTIP);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let blocked = st.is_tooltip_suppressed();
                    match st.tooltip_hover.on_timer_fired(blocked) {
                        TooltipHoverAction::ShowImmediate(idx) => {
                            st.show_tooltip_for_tile(idx);
                        }
                        _ => {
                            st.cancel_tooltip();
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_CONTEXT_MENU_WATCHDOG => {
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let mut effects = Vec::new();
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if !st.context_menu_fsm.is_active() {
                        st.stop_context_menu_tracking();
                    } else {
                        let now_ms = st.now_ms();
                        let tracked_raw = st.context_menu_fsm.tracked_menu_hwnd_raw();
                        let tracked_visible = if tracked_raw != 0 {
                            let mh = HWND(tracked_raw as *mut _);
                            IsWindow(Some(mh)).as_bool()
                                && IsWindowVisible(mh).as_bool()
                                && !is_window_cloaked(mh)
                        } else if matches!(
                            st.context_menu_fsm.phase(),
                            ContextMenuPhase::MenuOpen {
                                saw_win32_menu_start: true,
                                ..
                            }
                        ) {
                            FindWindowW(w!("#32768"), PCWSTR::null())
                                .ok()
                                .is_some_and(|h| !h.is_invalid() && IsWindowVisible(h).as_bool())
                        } else {
                            false
                        };
                        let fg_is_our_grid = IsWindowVisible(hwnd).as_bool()
                            && GetForegroundWindow() == hwnd;
                        let mut pt = POINT::default();
                        let has_cursor = GetCursorPos(&mut pt).is_ok();
                        let (cursor_in_grid, cursor_tile_idx) = if has_cursor {
                            st.hit_test_screen_point_tile(pt.x, pt.y)
                        } else {
                            (false, None)
                        };
                        let cursor_in_menu =
                            has_cursor && st.context_menu_fsm.is_point_in_tracked_menu(pt.x, pt.y);
                        let escape_or_enter_pressed =
                            !st.is_ignoring_synthetic_escape(now_ms) && poll_escape_or_enter_latched();
                        let rbutton_physically_down =
                            (GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16 & 0x8000) != 0;
                        let act = st.context_menu_fsm.handle_event(ContextMenuEvent::WatchdogTick {
                            now_ms,
                            tracked_menu_still_visible: tracked_visible,
                            foreground_is_our_grid: fg_is_our_grid,
                            cursor_in_grid,
                            cursor_on_tile: cursor_tile_idx.is_some(),
                            hit_tile_idx: cursor_tile_idx,
                            cursor_in_menu,
                            escape_or_enter_pressed,
                            rbutton_physically_down,
                        });
                        push_fsm_action(&mut effects, act);
                    }
                }
                if !effects.is_empty() {
                    apply_deferred_grid_effects(hwnd, cell, effects);
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_RBUTTON_RELEASE_POLL => {
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let mut effects = Vec::new();
            let mut repaint = false;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let now_ms = st.now_ms();
                    let rbutton_physically_down =
                        (GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16 & 0x8000) != 0;
                    let mut pt = POINT::default();
                    let has_cursor = GetCursorPos(&mut pt).is_ok();
                    let (cursor_in_grid, hit_tile_idx) = if has_cursor {
                        st.hit_test_screen_point_tile(pt.x, pt.y)
                    } else {
                        (false, None)
                    };
                    if hit_tile_idx != st.selected_idx {
                        st.selected_idx = hit_tile_idx;
                        repaint = true;
                    }
                    let act = st.context_menu_fsm.handle_event(
                        ContextMenuEvent::RbuttonReleasePollTick {
                            now_ms,
                            rbutton_physically_down,
                            cursor_in_grid,
                            hit_tile_idx,
                        },
                    );
                    if !matches!(
                        st.context_menu_fsm.phase(),
                        ContextMenuPhase::WaitingRbuttonRelease { .. }
                    ) {
                        st.stop_rbutton_release_poll();
                    }
                    if let ContextMenuAction::CompleteMenuSwitch { tile_idx } = act {
                        if let Some(item) = st.items.get(tile_idx) {
                            let item_index = item.index;
                            let tile_rect = st.tile_screen_rect(tile_idx);
                            st.selected_idx = Some(tile_idx);
                            repaint = true;
                            effects.push(DeferredGridEffect::EnterContextMenu);
                            effects.push(DeferredGridEffect::Notify(
                                OverflowGridAction::RightClick {
                                    index: item_index,
                                    cursor_x: pt.x,
                                    cursor_y: pt.y,
                                    tile_rect,
                                },
                            ));
                        } else {
                            effects.push(DeferredGridEffect::ResumeGridOpen);
                        }
                    } else {
                        push_fsm_action(&mut effects, act);
                    }
                }
                if !effects.is_empty() {
                    apply_deferred_grid_effects(hwnd, cell, effects);
                }
            }
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_CONTEXT_MENU_SWITCH => {
            let _ = KillTimer(Some(hwnd), TIMER_CONTEXT_MENU_SWITCH);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let mut effects = Vec::new();
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.ctx_menu_switch_armed = false;
                    st.ignore_synthetic_escape_until_ms = 0;
                    reset_escape_and_enter_latches();
                    let now_ms = st.now_ms();
                    let act = st
                        .context_menu_fsm
                        .handle_event(ContextMenuEvent::SwitchDelayTimerFired { now_ms });
                    if let ContextMenuAction::CompleteMenuSwitch { tile_idx } = act {
                        if let Some((saved_tile, item_index, cx, cy)) = st.pending_switch_rmb.take()
                        {
                            if saved_tile == tile_idx {
                                let tile_rect = st.tile_screen_rect(saved_tile);
                                effects.push(DeferredGridEffect::EnterContextMenu);
                                effects.push(DeferredGridEffect::Notify(
                                    OverflowGridAction::RightClick {
                                        index: item_index,
                                        cursor_x: cx,
                                        cursor_y: cy,
                                        tile_rect,
                                    },
                                ));
                            }
                        }
                    } else {
                        push_fsm_action(&mut effects, act);
                    }
                }
                if !effects.is_empty() {
                    apply_deferred_grid_effects(hwnd, cell, effects);
                }
            }
            LRESULT(0)
        }
        WM_APP_OVERFLOW_GRID_UPDATE => {
            let Some(new_items) = PENDING_OVERFLOW_GRID_ITEMS.with(|slot| slot.borrow_mut().take())
            else {
                return LRESULT(0);
            };
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            if let Some(cell) = ptr.as_ref() {
                let maybe_rect = if let Ok(mut st) = cell.try_borrow_mut() {
                    let scale = dpi_to_scale(st.dpi);
                    st.items = new_items;
                    st.layout = compute_overflow_layout(
                        st.style,
                        &st.items,
                        st.icon_size_dip,
                        st.tile_size_dip,
                    );
                    let rect = compute_overflow_popup_rect(
                        st.monitor_bounds,
                        st.anchor_center_x,
                        st.anchor_top_y,
                        dip_to_px(st.layout.width_dip, scale),
                        dip_to_px(st.layout.height_dip, scale),
                        scale,
                    );
                    st.width_px = rect.width().max(1) as u32;
                    st.height_px = rect.height().max(1) as u32;
                    st.clamp_scroll();
                    st.drop_d2d_resources();
                    if st.selected_idx.is_some_and(|i| i >= st.items.len()) {
                        st.selected_idx = None;
                    }
                    if st.pressed_idx.is_some_and(|i| i >= st.items.len()) {
                        st.pressed_idx = None;
                    }
                    if st.right_pressed_idx.is_some_and(|i| i >= st.items.len()) {
                        st.right_pressed_idx = None;
                    }
                    Some(rect)
                } else {
                    None
                };
                if let Some(rect) = maybe_rect {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        rect.left,
                        rect.top,
                        rect.width().max(1),
                        rect.height().max(1),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_APP_OVERFLOW_RMB_INJECTED => {
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let now_ms = st.now_ms();
                    st.rmb_injected = true;
                    st.pre_inject_fg_raw = lparam.0;
                    st.context_menu_fsm.reset_awaiting_timer(now_ms);
                }
            }
            LRESULT(0)
        }
        WM_APP_OVERFLOW_RMB_DEAD => {
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            if let Some(cell) = ptr.as_ref() {
                let mut effects = Vec::new();
                if let Ok(mut st) = cell.try_borrow_mut() {
                    let act = st.context_menu_fsm.cancel_awaiting_dead_icon();
                    push_fsm_action(&mut effects, act);
                }
                if !effects.is_empty() {
                    apply_deferred_grid_effects(hwnd, cell, effects);
                }
            }
            LRESULT(0)
        }
        WM_APP_CTX_MENU_EVENT => {
            let events = drain_ctx_menu_events();
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let mut effects = Vec::new();
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if st.context_menu_fsm.is_active() {
                        for ev in events {
                            let ev_hwnd = HWND(ev.hwnd_raw as *mut _);
                            let cls = if !ev_hwnd.is_invalid() {
                                window_class_name(ev_hwnd)
                            } else {
                                String::new()
                            };
                            let now_ms = st.now_ms();
                            let mut pt = POINT::default();
                            let has_cursor = GetCursorPos(&mut pt).is_ok();
                            let (cursor_in_grid, cursor_tile_idx) = if has_cursor {
                                st.hit_test_screen_point_tile(pt.x, pt.y)
                            } else {
                                (false, None)
                            };
                            let cursor_on_tile = cursor_tile_idx.is_some();
                            let cursor_in_menu = has_cursor
                                && st.context_menu_fsm.is_point_in_tracked_menu(pt.x, pt.y);
                            let escape_or_enter_pressed =
                                !st.is_ignoring_synthetic_escape(now_ms)
                                    && poll_escape_or_enter_latched();
                            let rbutton_physically_down =
                                (GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16 & 0x8000) != 0;

                            match ev.event {
                                EVENT_SYSTEM_MENUPOPUPSTART => {
                                    reset_escape_and_enter_latches();
                                    let (menu_hwnd_raw, menu_rect) =
                                        probe_active_win32_menu_hwnd(ev_hwnd);
                                    debug!(
                                        menu_hwnd = format_args!("0x{menu_hwnd_raw:X}"),
                                        ?menu_rect,
                                        "EVENT_SYSTEM_MENUPOPUPSTART observed"
                                    );
                                    let act = st.context_menu_fsm.handle_event(
                                        ContextMenuEvent::Win32MenuPopupStart {
                                            menu_hwnd_raw,
                                            menu_rect,
                                            now_ms,
                                        },
                                    );
                                    effects.push(DeferredGridEffect::Notify(
                                        OverflowGridAction::ExternalMenuStarted(
                                            ExternalMenuSignal::Win32MenuPopupStart,
                                        ),
                                    ));
                                    push_fsm_action(&mut effects, act);
                                }
                                EVENT_SYSTEM_MENUPOPUPEND => {
                                    // MENUPOPUPEND means the Win32 menu is ALREADY closed.
                                    // NEVER send VK_ESCAPE here; evaluate the deterministic decision matrix.
                                    debug!(
                                        cursor_in_grid,
                                        cursor_on_tile,
                                        cursor_in_menu,
                                        escape_or_enter_pressed,
                                        rbutton_physically_down,
                                        "EVENT_SYSTEM_MENUPOPUPEND observed"
                                    );
                                    let act = st.context_menu_fsm.handle_event(
                                        ContextMenuEvent::Win32MenuPopupEnd {
                                            cursor_in_grid,
                                            cursor_on_tile,
                                            hit_tile_idx: cursor_tile_idx,
                                            cursor_in_menu,
                                            escape_or_enter_pressed,
                                            rbutton_physically_down,
                                            now_ms,
                                        },
                                    );
                                    push_fsm_action(&mut effects, act);
                                }
                                EVENT_SYSTEM_FOREGROUND => {
                                    if ev_hwnd.is_invalid() || !st.rmb_injected {
                                        continue;
                                    }
                                    if ev_hwnd != hwnd && is_ignored_menu_tracker_class(&cls) {
                                        continue;
                                    }
                                    let is_our_grid = ev_hwnd == hwnd;
                                    let ev_pid = window_process_id(ev_hwnd);
                                    let is_our_process = ev_pid == st.our_pid;
                                    let is_explorer = !is_our_process
                                        && ev_pid != 0
                                        && is_explorer_exe(process_image_path(ev_pid).as_deref());
                                    let window_rect = read_rect_if_nonempty(ev_hwnd);
                                    let is_visible = IsWindowVisible(ev_hwnd).as_bool()
                                        && !is_window_cloaked(ev_hwnd)
                                        && window_rect.is_some();
                                    let is_popup_or_menu_like =
                                        !is_our_grid && is_window_popup_or_menu_like(ev_hwnd, &cls);
                                    let is_preexisting_bg = (ev.hwnd_raw == st.pre_grid_fg_raw
                                        || ev.hwnd_raw == st.pre_inject_fg_raw)
                                        && !is_popup_or_menu_like;
                                    let was_awaiting = matches!(
                                        st.context_menu_fsm.phase(),
                                        ContextMenuPhase::AwaitingMenu { .. }
                                    );
                                    if was_awaiting
                                        && (is_preexisting_bg || is_explorer || !is_visible)
                                    {
                                        debug!(
                                            hwnd = format_args!("0x{:X}", ev.hwnd_raw),
                                            class = %cls,
                                            is_preexisting_bg,
                                            is_explorer,
                                            is_visible,
                                            "Ignored non-menu foreground transition while awaiting tray context menu"
                                        );
                                        continue;
                                    }
                                    let act = st.context_menu_fsm.handle_event(
                                        ContextMenuEvent::ExternalForegroundOrPopupShown {
                                            hwnd_raw: ev.hwnd_raw,
                                            is_our_grid,
                                            is_our_process,
                                            is_popup_or_menu_like,
                                            window_rect,
                                            cursor_in_grid,
                                            cursor_on_tile,
                                            hit_tile_idx: cursor_tile_idx,
                                            cursor_in_menu,
                                            escape_or_enter_pressed,
                                            rbutton_physically_down,
                                            now_ms,
                                        },
                                    );
                                    if was_awaiting && !is_our_grid && !is_our_process && is_visible && !is_explorer {
                                        effects.push(DeferredGridEffect::Notify(
                                            OverflowGridAction::ExternalMenuStarted(
                                                ExternalMenuSignal::ForeignPopupWindow {
                                                    hwnd_raw: ev.hwnd_raw,
                                                    is_visible,
                                                    is_explorer,
                                                    is_aurabar: is_our_process,
                                                },
                                            ),
                                        ));
                                    }
                                    push_fsm_action(&mut effects, act);
                                }
                                EVENT_OBJECT_SHOW => {
                                    if ev_hwnd.is_invalid()
                                        || !st.rmb_injected
                                        || ev_hwnd == hwnd
                                        || is_ignored_menu_tracker_class(&cls)
                                    {
                                        continue;
                                    }
                                    let ev_pid = window_process_id(ev_hwnd);
                                    let is_our_process = ev_pid == st.our_pid;
                                    if is_our_process {
                                        continue;
                                    }
                                    let is_explorer = ev_pid != 0
                                        && is_explorer_exe(process_image_path(ev_pid).as_deref());
                                    if is_explorer {
                                        continue;
                                    }
                                    let is_popup_or_menu_like =
                                        is_window_popup_or_menu_like(ev_hwnd, &cls);
                                    if !is_popup_or_menu_like {
                                        continue;
                                    }
                                    let window_rect = read_rect_if_nonempty(ev_hwnd);
                                    let is_visible = IsWindowVisible(ev_hwnd).as_bool()
                                        && !is_window_cloaked(ev_hwnd)
                                        && window_rect.is_some();
                                    if !is_visible {
                                        continue;
                                    }
                                    let was_awaiting = matches!(
                                        st.context_menu_fsm.phase(),
                                        ContextMenuPhase::AwaitingMenu { .. }
                                    );
                                    let act = st.context_menu_fsm.handle_event(
                                        ContextMenuEvent::ExternalForegroundOrPopupShown {
                                            hwnd_raw: ev.hwnd_raw,
                                            is_our_grid: false,
                                            is_our_process: false,
                                            is_popup_or_menu_like: true,
                                            window_rect,
                                            cursor_in_grid,
                                            cursor_on_tile,
                                            hit_tile_idx: cursor_tile_idx,
                                            cursor_in_menu,
                                            escape_or_enter_pressed,
                                            rbutton_physically_down,
                                            now_ms,
                                        },
                                    );
                                    if was_awaiting {
                                        effects.push(DeferredGridEffect::Notify(
                                            OverflowGridAction::ExternalMenuStarted(
                                                ExternalMenuSignal::ForeignPopupWindow {
                                                    hwnd_raw: ev.hwnd_raw,
                                                    is_visible: true,
                                                    is_explorer: false,
                                                    is_aurabar: false,
                                                },
                                            ),
                                        ));
                                    }
                                    push_fsm_action(&mut effects, act);
                                }
                                EVENT_OBJECT_HIDE | EVENT_OBJECT_DESTROY => {
                                    let act = st.context_menu_fsm.handle_event(
                                        ContextMenuEvent::TrackedPopupClosed {
                                            hwnd_raw: ev.hwnd_raw,
                                            cursor_in_grid,
                                            cursor_on_tile,
                                            hit_tile_idx: cursor_tile_idx,
                                            cursor_in_menu,
                                            escape_or_enter_pressed,
                                            rbutton_physically_down,
                                            now_ms,
                                        },
                                    );
                                    push_fsm_action(&mut effects, act);
                                }
                                _ => {}
                            }
                            if !st.context_menu_fsm.is_active() {
                                break;
                            }
                        }
                    }
                }
                if !effects.is_empty() {
                    apply_deferred_grid_effects(hwnd, cell, effects);
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = ptr
                .as_ref()
                .and_then(|c| c.try_borrow_mut().ok())
                .map(|mut st| {
                    st.mouse_tracking = false;
                    st.cancel_tooltip();
                    st.selected_idx.take().is_some()
                        || st.pressed_idx.take().is_some()
                        || st.right_pressed_idx.take().is_some()
                })
                .unwrap_or(false);
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if is_synthetic_mouse_message() {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let mut effects = Vec::new();
            let (captured, repaint) = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = st.hit_test_client_dip(
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    );
                    if let Some(tile_idx) = hit {
                        if st.context_menu_fsm.is_active() {
                            let now_ms = st.now_ms();
                            let act = st.context_menu_fsm.handle_event(
                                ContextMenuEvent::GridTileMouseDown {
                                    tile_idx,
                                    is_right_button: false,
                                    now_ms,
                                },
                            );
                            push_fsm_action(&mut effects, act);
                        }
                    } else if st.context_menu_fsm.is_active() {
                        let act = st
                            .context_menu_fsm
                            .handle_event(ContextMenuEvent::EmptyGridAreaLeftClick);
                        push_fsm_action(&mut effects, act);
                    }
                    let changed = hit != st.pressed_idx || hit != st.selected_idx;
                    st.pressed_idx = hit;
                    st.selected_idx = hit;
                    (hit.is_some(), changed)
                } else {
                    (false, false)
                }
            } else {
                (false, false)
            };
            if let Some(cell) = ptr.as_ref() {
                if !effects.is_empty() {
                    apply_deferred_grid_effects(hwnd, cell, effects);
                }
            }
            if captured {
                let _ = SetCapture(hwnd);
            }
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if is_synthetic_mouse_message() {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let mut deferred_click: Option<OverflowGridAction> = None;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    let prev_pressed = st.pressed_idx.take();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = st.hit_test_client_dip(
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    );
                    if let (Some(p), Some(h)) = (prev_pressed, hit) {
                        if p == h {
                            if let Some(item) = st.items.get(h) {
                                let item_index = item.index;
                                let (sx, sy) = st.screen_point_for_client(cx, cy);
                                let tile_rect = st.tile_screen_rect(h);
                                st.ignore_inactive_until = None;
                                deferred_click = Some(OverflowGridAction::LeftClick {
                                    index: item_index,
                                    cursor_x: sx,
                                    cursor_y: sy,
                                    tile_rect,
                                });
                            }
                        }
                    }
                    prev_pressed.is_some()
                } else {
                    false
                }
            } else {
                false
            };
            if GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
            if let Some(action) = deferred_click {
                emit_grid_action(action);
            }
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            if is_synthetic_mouse_message() {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let mut effects = Vec::new();
            let mut deferred_dbl: Option<OverflowGridAction> = None;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = st.hit_test_client_dip(
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    );
                    if let Some(h) = hit {
                        if let Some(item_index) = st.items.get(h).map(|item| item.index) {
                            let (sx, sy) = st.screen_point_for_client(cx, cy);
                            let tile_rect = st.tile_screen_rect(h);
                            st.pressed_idx = None;
                            st.selected_idx = Some(h);
                            st.done = true;
                            deferred_dbl = Some(OverflowGridAction::DoubleLeftClick {
                                index: item_index,
                                cursor_x: sx,
                                cursor_y: sy,
                                tile_rect,
                            });
                        }
                        true
                    } else {
                        if st.context_menu_fsm.is_active() {
                            let act = st
                                .context_menu_fsm
                                .handle_event(ContextMenuEvent::EmptyGridAreaLeftClick);
                            push_fsm_action(&mut effects, act);
                        }
                        st.pressed_idx.take().is_some() || st.selected_idx.take().is_some()
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if let Some(cell) = ptr.as_ref() {
                if !effects.is_empty() {
                    apply_deferred_grid_effects(hwnd, cell, effects);
                }
            }
            if let Some(action) = deferred_dbl {
                emit_grid_action(action);
            }
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            if is_synthetic_mouse_message() {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let deferred_mid: Option<OverflowGridAction> = ptr
                .as_ref()
                .and_then(|cell| cell.try_borrow_mut().ok())
                .and_then(|mut st| {
                    st.cancel_tooltip();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = st.hit_test_client_dip(
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    )?;
                    let item = st.items.get(hit)?;
                    let (sx, sy) = st.screen_point_for_client(cx, cy);
                    let tile_rect = st.tile_screen_rect(hit);
                    Some(OverflowGridAction::MiddleClick {
                        index: item.index,
                        cursor_x: sx,
                        cursor_y: sy,
                        tile_rect,
                    })
                });
            if let Some(action) = deferred_mid {
                emit_grid_action(action);
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            if is_synthetic_mouse_message() {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = st.hit_test_client_dip(
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    );
                    let changed = hit != st.right_pressed_idx || hit != st.selected_idx;
                    st.right_pressed_idx = hit;
                    st.selected_idx = hit;
                    changed
                } else {
                    false
                }
            } else {
                false
            };
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if is_synthetic_mouse_message() {
                return LRESULT(0);
            }
            let (cx, cy) = client_coords_from_lparam(lparam);
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let mut effects = Vec::new();
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    let prev_pressed = st.right_pressed_idx.take();
                    let scale = dpi_to_scale(st.dpi);
                    let hit = st.hit_test_client_dip(
                        px_to_dip(cx, scale),
                        px_to_dip(cy, scale),
                    );
                    let mut cursor = POINT::default();
                    if GetCursorPos(&mut cursor).is_err() {
                        cursor = POINT { x: cx, y: cy };
                    }
                    let now_ms = st.now_ms();
                    if matches!(
                        st.context_menu_fsm.phase(),
                        ContextMenuPhase::WaitingRbuttonRelease { .. }
                    ) {
                        st.stop_rbutton_release_poll();
                        let act = st.context_menu_fsm.handle_event(
                            ContextMenuEvent::RbuttonReleased {
                                cursor_in_grid: true,
                                hit_tile_idx: hit,
                                now_ms,
                            },
                        );
                        if let ContextMenuAction::CompleteMenuSwitch { tile_idx } = act {
                            if let Some(item) = st.items.get(tile_idx) {
                                let item_index = item.index;
                                let tile_rect = st.tile_screen_rect(tile_idx);
                                st.selected_idx = Some(tile_idx);
                                effects.push(DeferredGridEffect::EnterContextMenu);
                                effects.push(DeferredGridEffect::Notify(
                                    OverflowGridAction::RightClick {
                                        index: item_index,
                                        cursor_x: cursor.x,
                                        cursor_y: cursor.y,
                                        tile_rect,
                                    },
                                ));
                            } else {
                                effects.push(DeferredGridEffect::ResumeGridOpen);
                            }
                        } else {
                            push_fsm_action(&mut effects, act);
                        }
                        true
                    } else {
                        let direct_custom_switch = prev_pressed.is_none()
                            && matches!(
                                st.context_menu_fsm.phase(),
                                ContextMenuPhase::MenuOpen {
                                    saw_win32_menu_start: false,
                                    ..
                                }
                            );
                        let target_tile = match (prev_pressed, hit) {
                            (Some(p), Some(h)) if p == h => Some(h),
                            (None, Some(h)) if direct_custom_switch => Some(h),
                            _ => None,
                        };
                        if let Some(h) = target_tile {
                            if let Some(item) = st.items.get(h) {
                                let item_index = item.index;
                                let tile_rect = st.tile_screen_rect(h);
                                st.selected_idx = Some(h);
                                let act = st.context_menu_fsm.handle_event(
                                    ContextMenuEvent::RightClickTile {
                                        tile_idx: h,
                                        now_ms,
                                    },
                                );
                                match act {
                                    ContextMenuAction::EnterContextMenuMode => {
                                        st.pending_switch_rmb = None;
                                        effects.push(DeferredGridEffect::EnterContextMenu);
                                        effects.push(DeferredGridEffect::Notify(
                                            OverflowGridAction::RightClick {
                                                index: item_index,
                                                cursor_x: cursor.x,
                                                cursor_y: cursor.y,
                                                tile_rect,
                                            },
                                        ));
                                    }
                                    ContextMenuAction::SwitchContextMenu { .. } => {
                                        // Dismiss foreign custom menu safely and wait ~40ms before
                                        // starting Phase 1 for the new tile so two menus never overlap.
                                        st.pending_switch_rmb =
                                            Some((h, item_index, cursor.x, cursor.y));
                                        effects.push(DeferredGridEffect::BeginMenuSwitch);
                                    }
                                    other => {
                                        push_fsm_action(&mut effects, other);
                                    }
                                }
                            }
                        }
                        prev_pressed.is_some() || target_tile.is_some()
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if let Some(cell) = ptr.as_ref() {
                if !effects.is_empty() {
                    apply_deferred_grid_effects(hwnd, cell, effects);
                }
            }
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16 as f32;
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if st.style != OverflowStyle::List || st.max_scroll_dip() <= 0.01 {
                        false
                    } else {
                        st.cancel_tooltip();
                        let old = st.scroll_offset_dip;
                        let step = -(delta / 120.0) * LIST_SCROLL_STEP_DIP;
                        st.scroll_offset_dip += step;
                        st.clamp_scroll();
                        (st.scroll_offset_dip - old).abs() > 0.01
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let repaint = ptr
                .as_ref()
                .and_then(|c| c.try_borrow_mut().ok())
                .map(|mut st| {
                    st.pressed_idx.take().is_some() || st.right_pressed_idx.take().is_some()
                })
                .unwrap_or(false);
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = (wparam.0 & 0xFFFF) as u16;
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let mut effects = Vec::new();
            let mut deferred_click: Option<OverflowGridAction> = None;
            let repaint = if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.cancel_tooltip();
                    if vk == VK_ESCAPE.0 {
                        let now_ms = st.now_ms();
                        if st.is_ignoring_synthetic_escape(now_ms) {
                            debug!(
                                hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                                "Ignored synthetic VK_ESCAPE on overflow grid window"
                            );
                        } else {
                            let act = st
                                .context_menu_fsm
                                .handle_event(ContextMenuEvent::EscapePressed);
                            push_fsm_action(&mut effects, act);
                        }
                        false
                    } else if vk == VK_LEFT.0 {
                        st.selected_idx = move_grid_selection(
                            st.selected_idx,
                            st.items.len(),
                            st.layout.cols,
                            -1,
                            0,
                        );
                        st.ensure_selected_visible();
                        true
                    } else if vk == VK_RIGHT.0 {
                        st.selected_idx = move_grid_selection(
                            st.selected_idx,
                            st.items.len(),
                            st.layout.cols,
                            1,
                            0,
                        );
                        st.ensure_selected_visible();
                        true
                    } else if vk == VK_UP.0 {
                        st.selected_idx = move_grid_selection(
                            st.selected_idx,
                            st.items.len(),
                            st.layout.cols,
                            0,
                            -1,
                        );
                        st.ensure_selected_visible();
                        true
                    } else if vk == VK_DOWN.0 {
                        st.selected_idx = move_grid_selection(
                            st.selected_idx,
                            st.items.len(),
                            st.layout.cols,
                            0,
                            1,
                        );
                        st.ensure_selected_visible();
                        true
                    } else if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
                        if let Some(idx) = st.selected_idx {
                            if let Some(item_index) = st.items.get(idx).map(|item| item.index) {
                                let tile_rect = st.tile_screen_rect(idx);
                                let cx = tile_rect.left + tile_rect.width() / 2;
                                let cy = tile_rect.top + tile_rect.height() / 2;
                                st.ignore_inactive_until = None;
                                deferred_click = Some(OverflowGridAction::LeftClick {
                                    index: item_index,
                                    cursor_x: cx,
                                    cursor_y: cy,
                                    tile_rect,
                                });
                            }
                        }
                        false
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if let Some(cell) = ptr.as_ref() {
                if !effects.is_empty() {
                    apply_deferred_grid_effects(hwnd, cell, effects);
                }
            }
            if let Some(action) = deferred_click {
                emit_grid_action(action);
            }
            if repaint {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active_state = (wparam.0 & 0xFFFF) as u32;
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            let mut effects = Vec::new();
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if active_state == WA_INACTIVE {
                        if st.ready_for_deactivate {
                            if st.context_menu_fsm.is_active() {
                                let _ = st
                                    .context_menu_fsm
                                    .handle_event(ContextMenuEvent::WindowDeactivated);
                                debug!("Ignored WA_INACTIVE while context_menu_active == true");
                            } else if is_within_resume_inactive_grace(
                                Instant::now(),
                                st.ignore_inactive_until,
                            ) {
                                debug!(
                                    hwnd = format_args!("0x{:X}", hwnd.0 as isize),
                                    grace_ms = RESUME_GRID_IGNORE_INACTIVE_MS,
                                    "Ignored late WA_INACTIVE within ResumeGridOpen grace window"
                                );
                            } else {
                                let act = st
                                    .context_menu_fsm
                                    .handle_event(ContextMenuEvent::WindowDeactivated);
                                push_fsm_action(&mut effects, act);
                            }
                        }
                    } else {
                        let _ = st
                            .context_menu_fsm
                            .handle_event(ContextMenuEvent::WindowActivated);
                    }
                }
                if !effects.is_empty() {
                    apply_deferred_grid_effects(hwnd, cell, effects);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            let ptr =
                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverflowPopupState>;
            if let Some(cell) = ptr.as_ref() {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.stop_context_menu_tracking();
                    st.cancel_tooltip();
                    st.done = true;
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn callback_trampoline<F: FnMut(OverflowGridAction)>(ctx: *mut c_void, action: OverflowGridAction) {
    let f = unsafe { &mut *(ctx as *mut F) };
    f(action);
}

/// Displays the compact Windows 11 Fluent icon-grid overflow popup modally, keeping it open
/// underneath external application context menus triggered by right-clicking a tile.
///
/// Must be called OUTSIDE any `RefCell` borrow on `CoordinatorState`.
pub fn show_overflow_grid_popup<F>(grid: &PendingOverflowGrid, mut on_action: F)
where
    F: FnMut(OverflowGridAction),
{
    ensure_overflow_popup_class_registered();

    let eff_dpi = grid.dpi.max(96);
    let scale = dpi_to_scale(eff_dpi);
    let eff_icon_size = if grid.icon_size_dip.is_finite() {
        grid.icon_size_dip.clamp(12.0, 28.0)
    } else {
        TILE_ICON_SIZE_DIP
    };
    let eff_tile_size = if grid.tile_size_dip.is_finite() {
        grid.tile_size_dip.clamp((eff_icon_size + 8.0).max(24.0), 48.0)
    } else {
        TILE_SIZE_DIP.max(eff_icon_size + 8.0)
    };
    let layout = compute_overflow_layout(grid.style, &grid.items, eff_icon_size, eff_tile_size);
    let rect = compute_overflow_popup_rect(
        grid.monitor_bounds,
        grid.anchor_center_x,
        grid.anchor_top_y,
        dip_to_px(layout.width_dip, scale),
        dip_to_px(layout.height_dip, scale),
        scale,
    );

    let Ok(hinstance) = (unsafe { GetModuleHandleW(None) }) else {
        return;
    };
    // NO WS_EX_NOACTIVATE so WA_INACTIVE and keyboard navigation work natively.
    let ex_style = WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            ex_style,
            OVERFLOW_POPUP_CLASS_NAME,
            w!("AuraBarOverflowGrid"),
            WS_POPUP,
            rect.left,
            rect.top,
            rect.width().max(1),
            rect.height().max(1),
            None,
            None,
            Some(hinstance.into()),
            None,
        )
    }) else {
        return;
    };

    let mut popup_appearance = grid.appearance.clone();
    popup_appearance.show_border = true;
    popup_appearance.corner_radius_dip = 8.0;

    let pre_grid_fg_raw = unsafe { GetForegroundWindow() }.0 as isize;
    let tooltip = FluentTooltip::new(Rc::clone(&grid.render_ctx));
    let state = Box::new(RefCell::new(OverflowPopupState {
        hwnd,
        style: grid.style,
        our_pid: unsafe { GetCurrentProcessId() },
        monitor_bounds: grid.monitor_bounds,
        anchor_center_x: grid.anchor_center_x,
        anchor_top_y: grid.anchor_top_y,
        dpi: eff_dpi,
        width_px: rect.width().max(1) as u32,
        height_px: rect.height().max(1) as u32,
        icon_size_dip: eff_icon_size,
        tile_size_dip: eff_tile_size,
        appearance: popup_appearance.clone(),
        render_ctx: Rc::clone(&grid.render_ctx),
        items: grid.items.clone(),
        layout,
        scroll_offset_dip: 0.0,
        selected_idx: None,
        pressed_idx: None,
        right_pressed_idx: None,
        tooltip_hover: TooltipHoverState::new(),
        tooltip,
        context_menu_fsm: OverflowContextMenuFsm::new(),
        ctx_menu_hooks: None,
        ctx_menu_watchdog_armed: false,
        ctx_menu_switch_armed: false,
        ctx_menu_rbutton_poll_armed: false,
        ignore_synthetic_escape_until_ms: 0,
        ignore_inactive_until: None,
        pending_switch_rmb: None,
        pre_grid_fg_raw,
        pre_inject_fg_raw: 0,
        rmb_injected: false,
        started_at: Instant::now(),
        mouse_tracking: false,
        ready_for_deactivate: false,
        done: false,
        target: None,
        tile_bitmaps: HashMap::new(),
        badge_fmt: None,
        empty_fmt: None,
        list_header_fmt: None,
        list_item_fmt: None,
    }));
    let raw_state = Box::into_raw(state);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_state as isize);
    }
    let _guard = OverflowPopupGuard { hwnd };
    ACTIVE_OVERFLOW_GRID_HWND.with(|c| c.set(hwnd.0 as isize));
    ACTIVE_OVERFLOW_POPUP_HMONITOR.with(|c| c.set(grid.hmonitor_raw));

    CTX_MENU_ACTION_CB.with(|c| {
        c.set(Some(ActionCallbackSlot {
            ctx: (&mut on_action as *mut F).cast::<c_void>(),
            call: callback_trampoline::<F>,
        }));
    });

    apply_segment_backdrop(hwnd, &popup_appearance);

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    force_foreground_window(hwnd);

    unsafe {
        if let Some(cell) = (raw_state as *const RefCell<OverflowPopupState>).as_ref() {
            if let Ok(mut st) = cell.try_borrow_mut() {
                st.ready_for_deactivate = true;
            }
        }
    }

    let mut msg = MSG::default();
    loop {
        let is_done = unsafe {
            (raw_state as *const RefCell<OverflowPopupState>)
                .as_ref()
                .and_then(|c| c.try_borrow().ok())
                .is_some_and(|st| st.done)
        };
        if is_done {
            break;
        }

        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            if msg.message == WM_QUIT {
                unsafe {
                    PostQuitMessage(msg.wParam.0 as i32);
                }
            }
            break;
        }

        let outside_click = msg.hwnd != hwnd
            && !is_synthetic_mouse_message()
            && matches!(
                msg.message,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN
            );
        if outside_click {
            let outside_on_grid = is_cursor_inside_hwnd(hwnd);
            if !outside_on_grid {
                if let Some(cell) =
                    unsafe { (raw_state as *const RefCell<OverflowPopupState>).as_ref() }
                {
                    let mut effects = Vec::new();
                    if let Ok(mut st) = cell.try_borrow_mut() {
                        let act = st
                            .context_menu_fsm
                            .handle_event(ContextMenuEvent::ClickedOutsideOwnWindow);
                        push_fsm_action(&mut effects, act);
                    }
                    if !effects.is_empty() {
                        unsafe {
                            apply_deferred_grid_effects(hwnd, cell, effects);
                        }
                    }
                }
                break;
            }
        }

        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe {
        if let Some(mut st) = (raw_state as *const RefCell<OverflowPopupState>)
            .as_ref()
            .and_then(|c| c.try_borrow_mut().ok())
        {
            st.stop_context_menu_tracking();
            st.cancel_tooltip();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_layout_columns_rows_and_hit_testing() {
        let empty = compute_overflow_grid_layout(0);
        assert_eq!(empty.cols, 0);
        assert_eq!(empty.rows, 0);
        assert!(empty.tile_rects_dip.is_empty());
        assert_eq!(hit_test_overflow_grid_tile(&empty, 10.0, 10.0), None);

        let one = compute_overflow_grid_layout(1);
        assert_eq!(one.cols, 1);
        assert_eq!(one.rows, 1);
        assert_eq!(one.width_dip, 46.0); // 6*2 + 34
        assert_eq!(one.height_dip, 46.0);
        assert_eq!(hit_test_overflow_grid_tile(&one, 23.0, 23.0), Some(0));
        assert_eq!(hit_test_overflow_grid_tile(&one, 4.0, 23.0), None);

        let two = compute_overflow_grid_layout(2);
        assert_eq!(two.cols, 2);
        assert_eq!(two.rows, 1);
        assert_eq!(two.width_dip, 83.0); // 6*2 + 34*2 + 3
        assert_eq!(two.height_dip, 46.0);

        let three = compute_overflow_grid_layout(3);
        assert_eq!(three.cols, 3);
        assert_eq!(three.rows, 1);
        assert_eq!(three.width_dip, 120.0); // 6*2 + 34*3 + 3*2

        let four = compute_overflow_grid_layout(4);
        assert_eq!(four.cols, 4);
        assert_eq!(four.rows, 1);
        assert_eq!(four.width_dip, 157.0); // 6*2 + 34*4 + 3*3
        assert_eq!(four.height_dip, 46.0);

        let five = compute_overflow_grid_layout(5);
        assert_eq!(five.cols, 4);
        assert_eq!(five.rows, 2);
        assert_eq!(five.width_dip, 157.0);
        assert_eq!(five.height_dip, 83.0); // 6*2 + 34*2 + 3
        // Tile 0: [6..40, 6..40], gap [40..43], Tile 1: [43..77, 6..40], Tile 4: [6..40, 43..77]
        assert_eq!(hit_test_overflow_grid_tile(&five, 6.0, 6.0), Some(0));
        assert_eq!(hit_test_overflow_grid_tile(&five, 39.9, 39.9), Some(0));
        assert_eq!(hit_test_overflow_grid_tile(&five, 41.0, 20.0), None);
        assert_eq!(hit_test_overflow_grid_tile(&five, 43.0, 20.0), Some(1));
        assert_eq!(hit_test_overflow_grid_tile(&five, 20.0, 41.0), None);
        assert_eq!(hit_test_overflow_grid_tile(&five, 20.0, 43.0), Some(4));
        assert_eq!(hit_test_overflow_grid_tile(&five, 50.0, 50.0), None);

        let eight = compute_overflow_grid_layout(8);
        assert_eq!(eight.cols, 4);
        assert_eq!(eight.rows, 2);
        let nine = compute_overflow_grid_layout(9);
        assert_eq!(nine.cols, 4);
        assert_eq!(nine.rows, 3);
        assert_eq!(nine.height_dip, 120.0); // 6*2 + 34*3 + 3*2

        // Custom tile size layout (e.g. 40 DIP tiles).
        let custom = compute_overflow_grid_layout_with_tile_size(4, 40.0);
        assert_eq!(custom.width_dip, 181.0); // 6*2 + 40*4 + 3*3
        assert_eq!(custom.height_dip, 52.0); // 6*2 + 40

        // Pixel snapping aligns icon coordinates and size to exact physical pixels.
        for scale in [1.0_f32, 1.25, 1.5, 2.0] {
            let tile = [6.0, 6.0, 40.0, 40.0];
            let snapped = snap_icon_rect_dip(tile, 16.0, scale);
            for coord in snapped {
                let px = coord * scale;
                assert!(
                    (px - px.round()).abs() < 1e-4,
                    "Expected whole physical pixel at scale {scale}, got {px} (coord={coord})"
                );
            }
            assert!(((snapped[2] - snapped[0]) * scale - (16.0 * scale).round()).abs() < 1e-4);
            assert!(((snapped[3] - snapped[1]) * scale - (16.0 * scale).round()).abs() < 1e-4);
        }

        // Keyboard movement on 5-item ragged 4-column grid.
        assert_eq!(move_grid_selection(None, 5, 4, 1, 0), Some(0));
        assert_eq!(move_grid_selection(None, 5, 4, -1, 0), Some(4));
        assert_eq!(move_grid_selection(Some(0), 5, 4, 1, 0), Some(1));
        assert_eq!(move_grid_selection(Some(4), 5, 4, 1, 0), Some(0));
        assert_eq!(move_grid_selection(Some(0), 5, 4, -1, 0), Some(4));
        assert_eq!(move_grid_selection(Some(0), 5, 4, 0, 1), Some(4));
        assert_eq!(move_grid_selection(Some(2), 5, 4, 0, 1), Some(4)); // clamped to last item
        assert_eq!(move_grid_selection(Some(4), 5, 4, 0, -1), Some(0));
    }

    #[test]
    fn overflow_popup_positioning_primary_and_secondary_monitors() {
        let primary = RectPx::new(0, 0, 1920, 1080);
        let centered = compute_overflow_popup_rect(primary, 1700, 1026, 188, 100, 1.0);
        assert_eq!(centered.left, 1606);
        assert_eq!(centered.right, 1794);
        assert_eq!(centered.bottom, 1018);
        assert_eq!(centered.top, 918);

        // Right edge clamp on primary monitor.
        let clamped_primary = compute_overflow_popup_rect(primary, 1910, 1026, 188, 100, 1.0);
        assert_eq!(clamped_primary.right, 1914);
        assert_eq!(clamped_primary.left, 1726);

        // Negative-origin HiDPI secondary monitor at 150%.
        let secondary = RectPx::new(-1920, 0, 0, 1080);
        let w_px = dip_to_px(188.0, 1.5);
        let h_px = dip_to_px(100.0, 1.5);
        let sec_placed = compute_overflow_popup_rect(secondary, -10, 1010, w_px, h_px, 1.5);
        assert_eq!(sec_placed.right, -9); // 6 DIP * 1.5 = 9px margin
        assert_eq!(sec_placed.left, -9 - w_px);
        assert_eq!(sec_placed.bottom, 1010 - 12); // 8 DIP * 1.5 = 12px gap
        assert_eq!(sec_placed.top, sec_placed.bottom - h_px);
    }

    #[test]
    fn context_menu_fsm_ignores_deactivate_and_closes_on_menu_end_esc_and_outside() {
        let mut fsm = OverflowContextMenuFsm::new();
        assert!(!fsm.is_active());

        // In Idle, WA_INACTIVE closes the grid immediately.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::WindowDeactivated),
            ContextMenuAction::CloseGrid
        );

        // Right-clicking a tile enters AwaitingMenu and lowers the grid.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 2,
                now_ms: 100,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert!(fsm.is_active());

        // WA_INACTIVE while waiting for external menu must be ignored.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::WindowDeactivated),
            ContextMenuAction::None
        );

        // Classic Win32 menu opens (depth 1) + submenu opens (depth 2).
        let menu_rect = RectPx::new(100, 100, 260, 240);
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupStart {
                menu_hwnd_raw: 0x1111,
                menu_rect: Some(menu_rect),
                now_ms: 150,
            }),
            ContextMenuAction::None
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupStart {
                menu_hwnd_raw: 0x2222,
                menu_rect: Some(RectPx::new(260, 120, 380, 200)),
                now_ms: 180,
            }),
            ContextMenuAction::None
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::WindowDeactivated),
            ContextMenuAction::None
        );

        // Closing submenu decrements depth 2 -> 1 without closing grid.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupEnd {
                cursor_in_grid: false,
                cursor_on_tile: false,
                hit_tile_idx: None,
                cursor_in_menu: false,
                escape_or_enter_pressed: false,
                rbutton_physically_down: false,
                now_ms: 210,
            }),
            ContextMenuAction::None
        );
        assert!(fsm.is_active());

        // Closing root menu with cursor outside grid closes grid cleanly.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupEnd {
                cursor_in_grid: false,
                cursor_on_tile: false,
                hit_tile_idx: None,
                cursor_in_menu: false,
                escape_or_enter_pressed: false,
                rbutton_physically_down: false,
                now_ms: 250,
            }),
            ContextMenuAction::CloseGrid
        );
        assert!(!fsm.is_active());

        // LMB inside grid (even if old menu overlapped the grid) keeps grid open with ResumeGridOpen.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 0,
                now_ms: 300,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupStart {
                menu_hwnd_raw: 0x3333,
                menu_rect: Some(menu_rect),
                now_ms: 320,
            }),
            ContextMenuAction::None
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupEnd {
                cursor_in_grid: true,
                cursor_on_tile: true,
                hit_tile_idx: Some(1),
                cursor_in_menu: true,
                escape_or_enter_pressed: false,
                rbutton_physically_down: false,
                now_ms: 400,
            }),
            ContextMenuAction::ResumeGridOpen
        );
        assert!(!fsm.is_active());

        // Esc closes grid even if cursor is inside grid.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 1,
                now_ms: 500,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupEnd {
                cursor_in_grid: true,
                cursor_on_tile: true,
                hit_tile_idx: Some(1),
                cursor_in_menu: false,
                escape_or_enter_pressed: true,
                rbutton_physically_down: false,
                now_ms: 560,
            }),
            ContextMenuAction::CloseGrid
        );

        // Case B: clicking empty grid area (padding/gap outside menu) keeps grid open (resumes).
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 1,
                now_ms: 600,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::EmptyGridAreaLeftClick),
            ContextMenuAction::ResumeGridOpen
        );
        assert!(!fsm.is_active());

        // Clicking outside own window (e.g. re-clicking `^` button) while menu is open dismisses menu & closes grid.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 1,
                now_ms: 650,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::ClickedOutsideOwnWindow),
            ContextMenuAction::DismissMenuAndCloseGrid
        );
        assert!(!fsm.is_active());

        // Electron/XAML popup (no MENUPOPUPSTART/END) closes on TrackedPopupClosed when cursor outside.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 3,
                now_ms: 700,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::ExternalForegroundOrPopupShown {
                hwnd_raw: 0x4444,
                is_our_grid: false,
                is_our_process: false,
                is_popup_or_menu_like: true,
                window_rect: Some(RectPx::new(500, 500, 700, 700)),
                cursor_in_grid: false,
                cursor_on_tile: false,
                hit_tile_idx: None,
                cursor_in_menu: false,
                escape_or_enter_pressed: false,
                rbutton_physically_down: false,
                now_ms: 740,
            }),
            ContextMenuAction::None
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::TrackedPopupClosed {
                hwnd_raw: 0x4444,
                cursor_in_grid: false,
                cursor_on_tile: false,
                hit_tile_idx: None,
                cursor_in_menu: false,
                escape_or_enter_pressed: false,
                rbutton_physically_down: false,
                now_ms: 820,
            }),
            ContextMenuAction::CloseGrid
        );
    }

    #[test]
    fn context_menu_fsm_resumes_grid_on_click_back_inside_grid_and_timeout_recovery() {
        let mut fsm = OverflowContextMenuFsm::new();
        assert_eq!(AWAITING_MENU_TIMEOUT_MS, 1200);

        // After menu ends with cursor back on a grid tile (not in menu, no Esc/Enter), resume grid open.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 0,
                now_ms: 0,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupStart {
                menu_hwnd_raw: 0x5555,
                menu_rect: Some(RectPx::new(100, 100, 200, 200)),
                now_ms: 30,
            }),
            ContextMenuAction::None
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupEnd {
                cursor_in_grid: true,
                cursor_on_tile: true,
                hit_tile_idx: Some(1),
                cursor_in_menu: false,
                escape_or_enter_pressed: false,
                rbutton_physically_down: false,
                now_ms: 150,
            }),
            ContextMenuAction::ResumeGridOpen
        );
        assert!(!fsm.is_active());

        // Case B: menu ending with LMB on empty grid padding outside menu MUST keep grid open.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 0,
                now_ms: 160,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupEnd {
                cursor_in_grid: true,
                cursor_on_tile: false,
                hit_tile_idx: None,
                cursor_in_menu: false,
                escape_or_enter_pressed: false,
                rbutton_physically_down: false,
                now_ms: 190,
            }),
            ContextMenuAction::ResumeGridOpen
        );

        // Left-clicking another tile while menu is open resumes normal grid interaction.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 1,
                now_ms: 200,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::GridTileMouseDown {
                tile_idx: 2,
                is_right_button: false,
                now_ms: 260,
            }),
            ContextMenuAction::ResumeGridOpen
        );

        // Watchdog recovers from AwaitingMenu timeout: resume if cursor in grid, close if outside.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 0,
                now_ms: 1000,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::WatchdogTick {
                now_ms: 1000 + AWAITING_MENU_TIMEOUT_MS,
                tracked_menu_still_visible: false,
                foreground_is_our_grid: false,
                cursor_in_grid: true,
                cursor_on_tile: true,
                hit_tile_idx: Some(0),
                cursor_in_menu: false,
                escape_or_enter_pressed: false,
                rbutton_physically_down: false,
            }),
            ContextMenuAction::ResumeGridOpen
        );

        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 0,
                now_ms: 3000,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::WatchdogTick {
                now_ms: 3000 + AWAITING_MENU_TIMEOUT_MS,
                tracked_menu_still_visible: false,
                foreground_is_our_grid: false,
                cursor_in_grid: false,
                cursor_on_tile: false,
                hit_tile_idx: None,
                cursor_in_menu: false,
                escape_or_enter_pressed: false,
                rbutton_physically_down: false,
            }),
            ContextMenuAction::CloseGrid
        );
    }

    #[test]
    fn grid_window_presentation_stays_visible_uses_transparent_only_in_phases_1_2_and_restores_topmost() {
        let base_ex = (WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0) as isize;
        let during_p1_p2_ex = apply_grid_click_through_ex_style(base_ex, true);
        assert_ne!((during_p1_p2_ex as u32) & WS_EX_TRANSPARENT.0, 0);
        let after_right_up_ex = apply_grid_click_through_ex_style(during_p1_p2_ex, false);
        assert_eq!((after_right_up_ex as u32) & WS_EX_TRANSPARENT.0, 0);
        assert_eq!(after_right_up_ex, base_ex);

        // Idle: visible, no WS_EX_TRANSPARENT, grid and all segments are HWND_TOPMOST.
        let idle = compute_grid_window_presentation(ContextMenuPhase::Idle, false);
        assert!(idle.visible);
        assert!(!idle.click_through);
        assert!(idle.grid_topmost);
        assert!(idle.segments_topmost);
        assert!(idle.left_segment_topmost);
        assert!(idle.center_segment_topmost);

        // Phases 1-2 (AwaitingMenu before RIGHTUP): STILL visible (never SW_HIDE!),
        // temporary WS_EX_TRANSPARENT enabled, grid & right segment dropped to HWND_NOTOPMOST,
        // while left and center segments stay HWND_TOPMOST.
        let p1_p2 = compute_grid_window_presentation(
            ContextMenuPhase::AwaitingMenu {
                tile_idx: 1,
                entered_at_ms: 100,
            },
            true,
        );
        assert!(p1_p2.visible);
        assert!(p1_p2.click_through);
        assert!(!p1_p2.grid_topmost);
        assert!(!p1_p2.segments_topmost);
        assert!(p1_p2.left_segment_topmost);
        assert!(p1_p2.center_segment_topmost);

        // Immediately after RIGHTUP (MenuOpen): STILL visible, WS_EX_TRANSPARENT REMOVED,
        // grid & right segment stay HWND_NOTOPMOST until menu closes; left & center stay TOPMOST.
        let menu_open = compute_grid_window_presentation(
            ContextMenuPhase::MenuOpen {
                tile_idx: 1,
                entered_at_ms: 200,
                saw_win32_menu_start: true,
                win32_menu_depth: 1,
                menu_hwnd_raw: 0x7777,
                menu_rect: None,
                submenu_rect: None,
            },
            false,
        );
        assert!(menu_open.visible);
        assert!(!menu_open.click_through);
        assert!(!menu_open.grid_topmost);
        assert!(!menu_open.segments_topmost);
        assert!(menu_open.left_segment_topmost);
        assert!(menu_open.center_segment_topmost);

        // WaitingRbuttonRelease: visible, WS_EX_TRANSPARENT cleared immediately; left & center stay TOPMOST.
        let waiting = compute_grid_window_presentation(
            ContextMenuPhase::WaitingRbuttonRelease {
                tile_idx: 2,
                entered_at_ms: 250,
            },
            true,
        );
        assert!(waiting.visible);
        assert!(!waiting.click_through);
        assert!(!waiting.grid_topmost);
        assert!(!waiting.segments_topmost);
        assert!(waiting.left_segment_topmost);
        assert!(waiting.center_segment_topmost);

        // After menu closes -> Idle restores HWND_TOPMOST on right segment as well.
        let after_close = compute_grid_window_presentation(ContextMenuPhase::Idle, false);
        assert!(after_close.segments_topmost);
        assert!(after_close.left_segment_topmost);
        assert!(after_close.center_segment_topmost);
        assert!(!after_close.click_through);
    }

    #[test]
    fn decide_menu_end_action_covers_all_four_cases_and_safe_escape_guard() {
        // Case A1: RMB on grid tile OUTSIDE old menu -> KeepGridAndSwitchTile (NO VK_ESCAPE).
        assert_eq!(
            decide_menu_end_action(true, true, false, false, true),
            MenuEndDecision::KeepGridAndSwitchTile
        );
        // Case A2: RMB on grid tile INSIDE overlapping old menu (e.g. Antigravity bottom=1002)
        // -> STILL KeepGridAndSwitchTile (cursor_in_menu MUST NOT close grid when RMB is down!).
        assert_eq!(
            decide_menu_end_action(true, true, true, false, true),
            MenuEndDecision::KeepGridAndSwitchTile
        );
        // Case A3: RMB on empty grid padding -> KeepGridOpen (never closes grid).
        assert_eq!(
            decide_menu_end_action(true, false, false, false, true),
            MenuEndDecision::KeepGridOpen
        );
        // Case B1: LMB inside grid outside menu (both on tile and on empty grid area) -> KeepGridOpen.
        assert_eq!(
            decide_menu_end_action(true, true, false, false, false),
            MenuEndDecision::KeepGridOpen
        );
        assert_eq!(
            decide_menu_end_action(true, false, false, false, false),
            MenuEndDecision::KeepGridOpen
        );
        // Case B2: cursor_in_grid == true (tile OR empty padding) ALWAYS keeps grid open
        // even when cursor_in_menu == true, preventing accidental close on RMB+LMB sequences.
        assert_eq!(
            decide_menu_end_action(true, true, true, false, false),
            MenuEndDecision::KeepGridOpen
        );
        assert_eq!(
            decide_menu_end_action(true, false, true, false, false),
            MenuEndDecision::KeepGridOpen
        );
        // Case C: Click outside grid or Esc/Enter -> CloseGrid.
        assert_eq!(
            decide_menu_end_action(false, false, false, false, false),
            MenuEndDecision::CloseGrid
        );
        assert_eq!(
            decide_menu_end_action(false, false, true, false, true),
            MenuEndDecision::CloseGrid
        );
        assert_eq!(
            decide_menu_end_action(true, true, false, true, false),
            MenuEndDecision::CloseGrid
        );

        // Safe synthetic VK_ESCAPE guard: never allow sending Esc to null, own grid, or own PID.
        assert!(!can_safely_send_escape_to_foreign_menu(0, 0x100, 1234, 999));
        assert!(!can_safely_send_escape_to_foreign_menu(0x100, 0x100, 1234, 999));
        assert!(!can_safely_send_escape_to_foreign_menu(0x200, 0x100, 999, 999));
        assert!(!can_safely_send_escape_to_foreign_menu(0x200, 0x100, 0, 999));
        assert!(can_safely_send_escape_to_foreign_menu(0x200, 0x100, 1234, 999));
    }

    #[test]
    fn context_menu_fsm_consecutive_rmb_on_win32_never_sends_escape_and_dispatches_on_release() {
        let mut fsm = OverflowContextMenuFsm::new();

        // 1. RMB on tile 0 opens Win32 menu A (e.g. Antigravity overlapping grid).
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 0,
                now_ms: 100,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupStart {
                menu_hwnd_raw: 0xAAA1,
                menu_rect: Some(RectPx::new(1500, 700, 1800, 1002)),
                now_ms: 130,
            }),
            ContextMenuAction::None
        );

        // 2. User right-clicks tile 3 inside overlapping menu rect -> MENUPOPUPEND fires while
        //    rbutton_physically_down == true and cursor_in_menu == true.
        //    MUST return WaitForRbuttonRelease (NOT SwitchContextMenu/VK_ESCAPE and NOT CloseGrid!).
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupEnd {
                cursor_in_grid: true,
                cursor_on_tile: true,
                hit_tile_idx: Some(3),
                cursor_in_menu: true,
                escape_or_enter_pressed: false,
                rbutton_physically_down: true,
                now_ms: 250,
            }),
            ContextMenuAction::WaitForRbuttonRelease { tile_idx: 3 }
        );
        assert!(matches!(
            fsm.phase(),
            ContextMenuPhase::WaitingRbuttonRelease { tile_idx: 3, .. }
        ));
        assert!(fsm.is_active());

        // Still held at +15ms poll -> keep waiting.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RbuttonReleasePollTick {
                now_ms: 265,
                rbutton_physically_down: true,
                cursor_in_grid: true,
                hit_tile_idx: Some(3),
            }),
            ContextMenuAction::None
        );

        // Physical RMB released (either via WM_RBUTTONUP or 15ms poll) -> immediately dispatches tile 3!
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RbuttonReleasePollTick {
                now_ms: 280,
                rbutton_physically_down: false,
                cursor_in_grid: true,
                hit_tile_idx: Some(3),
            }),
            ContextMenuAction::CompleteMenuSwitch { tile_idx: 3 }
        );
        assert!(matches!(
            fsm.phase(),
            ContextMenuPhase::AwaitingMenu {
                tile_idx: 3,
                entered_at_ms: 280
            }
        ));

        // 3. Timeout fallback (1500ms) if RMB release is never observed -> safely resumes open grid.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupEnd {
                cursor_in_grid: true,
                cursor_on_tile: true,
                hit_tile_idx: Some(2),
                cursor_in_menu: false,
                escape_or_enter_pressed: false,
                rbutton_physically_down: true,
                now_ms: 500,
            }),
            ContextMenuAction::WaitForRbuttonRelease { tile_idx: 2 }
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RbuttonReleasePollTick {
                now_ms: 500 + RBUTTON_RELEASE_TIMEOUT_MS,
                rbutton_physically_down: true,
                cursor_in_grid: true,
                hit_tile_idx: Some(2),
            }),
            ContextMenuAction::ResumeGridOpen
        );
        assert!(!fsm.is_active());
    }

    #[test]
    fn context_menu_fsm_switches_rmb_between_custom_menus_via_40ms_delay_without_overlapping() {
        assert_eq!(CONTEXT_MENU_SWITCH_DELAY_MS, 40);
        let mut fsm = OverflowContextMenuFsm::new();

        // 1. RMB on tile 0 opens custom Qt/CEF menu A (no MENUPOPUPSTART/END).
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 0,
                now_ms: 100,
            }),
            ContextMenuAction::EnterContextMenuMode
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::ExternalForegroundOrPopupShown {
                hwnd_raw: 0xAAA1,
                is_our_grid: false,
                is_our_process: false,
                is_popup_or_menu_like: true,
                window_rect: Some(RectPx::new(200, 200, 340, 340)),
                cursor_in_grid: true,
                cursor_on_tile: true,
                hit_tile_idx: Some(0),
                cursor_in_menu: false,
                escape_or_enter_pressed: false,
                rbutton_physically_down: false,
                now_ms: 150,
            }),
            ContextMenuAction::None
        );

        // 2. User RMBs tile 2 directly on grid -> enters SwitchingMenu (safe dismiss + 40ms timer).
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::RightClickTile {
                tile_idx: 2,
                now_ms: 300,
            }),
            ContextMenuAction::SwitchContextMenu { next_tile_idx: 2 }
        );
        assert!(matches!(
            fsm.phase(),
            ContextMenuPhase::SwitchingMenu { next_tile_idx: 2, .. }
        ));
        assert!(fsm.is_active());

        // 3. Old menu A closes during the 40ms window -> MUST NOT close the grid!
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::TrackedPopupClosed {
                hwnd_raw: 0xAAA1,
                cursor_in_grid: true,
                cursor_on_tile: true,
                hit_tile_idx: Some(2),
                cursor_in_menu: false,
                escape_or_enter_pressed: true,
                rbutton_physically_down: false,
                now_ms: 315,
            }),
            ContextMenuAction::None
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::WindowDeactivated),
            ContextMenuAction::None
        );
        assert!(matches!(
            fsm.phase(),
            ContextMenuPhase::SwitchingMenu { next_tile_idx: 2, .. }
        ));

        // 4. 40ms timer fires -> transitions to AwaitingMenu for tile 2 and launches Phase 1 cleanly.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::SwitchDelayTimerFired { now_ms: 340 }),
            ContextMenuAction::CompleteMenuSwitch { tile_idx: 2 }
        );
        assert!(matches!(
            fsm.phase(),
            ContextMenuPhase::AwaitingMenu {
                tile_idx: 2,
                entered_at_ms: 340
            }
        ));

        // 5. Menu B opens for tile 2 and later closes with cursor outside -> grid closes cleanly.
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupStart {
                menu_hwnd_raw: 0xBBB2,
                menu_rect: Some(RectPx::new(250, 200, 390, 340)),
                now_ms: 420,
            }),
            ContextMenuAction::None
        );
        assert_eq!(
            fsm.handle_event(ContextMenuEvent::Win32MenuPopupEnd {
                cursor_in_grid: false,
                cursor_on_tile: false,
                hit_tile_idx: None,
                cursor_in_menu: false,
                escape_or_enter_pressed: false,
                rbutton_physically_down: false,
                now_ms: 600,
            }),
            ContextMenuAction::CloseGrid
        );
        assert!(!fsm.is_active());
    }

    #[test]
    fn resume_grid_inactive_grace_period_matches_220ms() {
        assert_eq!(RESUME_GRID_IGNORE_INACTIVE_MS, 220);
        let t0 = Instant::now();
        let until = Some(t0 + Duration::from_millis(RESUME_GRID_IGNORE_INACTIVE_MS));
        assert!(is_within_resume_inactive_grace(t0, until));
        assert!(is_within_resume_inactive_grace(
            t0 + Duration::from_millis(219),
            until
        ));
        assert!(!is_within_resume_inactive_grace(
            t0 + Duration::from_millis(220),
            until
        ));
        assert!(!is_within_resume_inactive_grace(t0, None));
    }

    #[test]
    fn unified_grid_and_list_layout_hit_test_and_context_menu_fsm() {
        let items: Vec<OverflowGridItem> = (0..5)
            .map(|i| OverflowGridItem {
                index: i,
                name: format!("Application Number {i}"),
                icon: None,
            })
            .collect();

        // Grid layout stays compact 4-column with no header.
        let grid_layout = compute_overflow_layout(OverflowStyle::Grid, &items, 16.0, 34.0);
        assert_eq!(grid_layout.style, OverflowStyle::Grid);
        assert_eq!(grid_layout.cols, 4);
        assert_eq!(grid_layout.rows, 2);
        assert!(grid_layout.header_rect_dip.is_none());
        assert_eq!(
            hit_test_overflow_layout(&grid_layout, 10.0, 10.0, 0.0, grid_layout.height_dip),
            Some(0)
        );

        // List layout is single-column with header and full-width row hit-testing (plus scroll).
        let list_layout = compute_overflow_layout(OverflowStyle::List, &items, 16.0, 34.0);
        assert_eq!(list_layout.style, OverflowStyle::List);
        assert_eq!(list_layout.cols, 1);
        assert_eq!(list_layout.rows, 5);
        let header = list_layout.header_rect_dip.expect("list has header");
        // Clicking header never selects an item.
        assert_eq!(
            hit_test_overflow_layout(
                &list_layout,
                header[0] + 10.0,
                header[1] + 5.0,
                0.0,
                list_layout.height_dip,
            ),
            None
        );
        // Clicking row 0 and row 2 without scroll hits exact rows.
        let row0 = list_layout.tile_rects_dip[0];
        let row2 = list_layout.tile_rects_dip[2];
        assert_eq!(
            hit_test_overflow_layout(
                &list_layout,
                row0[0] + 40.0,
                (row0[1] + row0[3]) * 0.5,
                0.0,
                list_layout.height_dip,
            ),
            Some(0)
        );
        assert_eq!(
            hit_test_overflow_layout(
                &list_layout,
                row2[0] + 40.0,
                (row2[1] + row2[3]) * 0.5,
                0.0,
                list_layout.height_dip,
            ),
            Some(2)
        );
        // When scrolled down by one row step, clicking row 0 viewport Y hits row 1.
        let scroll_step = LIST_ROW_HEIGHT_DIP + LIST_ROW_GAP_DIP;
        let clipped_vh = header[3] + LIST_ROW_HEIGHT_DIP * 2.0 + LIST_PAD_Y_DIP;
        assert_eq!(
            hit_test_overflow_layout(
                &list_layout,
                row0[0] + 40.0,
                (row0[1] + row0[3]) * 0.5,
                scroll_step,
                clipped_vh,
            ),
            Some(1)
        );
        // Below clipped viewport returns None.
        assert_eq!(
            hit_test_overflow_layout(
                &list_layout,
                row0[0] + 40.0,
                clipped_vh - 1.0,
                scroll_step,
                clipped_vh,
            ),
            None
        );

        // Unified context-menu FSM behaves identically for both grid and list modes.
        for _style in [OverflowStyle::Grid, OverflowStyle::List] {
            let mut fsm = OverflowContextMenuFsm::new();
            assert_eq!(
                fsm.handle_event(ContextMenuEvent::RightClickTile {
                    tile_idx: 1,
                    now_ms: 100,
                }),
                ContextMenuAction::EnterContextMenuMode
            );
            assert!(fsm.is_active());
            assert_eq!(
                fsm.handle_event(ContextMenuEvent::WindowDeactivated),
                ContextMenuAction::None
            );
            assert_eq!(
                fsm.handle_event(ContextMenuEvent::Win32MenuPopupStart {
                    menu_hwnd_raw: 0x3333,
                    menu_rect: Some(RectPx::new(100, 100, 240, 260)),
                    now_ms: 130,
                }),
                ContextMenuAction::None
            );
            assert_eq!(
                fsm.handle_event(ContextMenuEvent::Win32MenuPopupEnd {
                    cursor_in_grid: true,
                    cursor_on_tile: true,
                    hit_tile_idx: Some(2),
                    cursor_in_menu: false,
                    escape_or_enter_pressed: false,
                    rbutton_physically_down: true,
                    now_ms: 200,
                }),
                ContextMenuAction::WaitForRbuttonRelease { tile_idx: 2 }
            );
            assert_eq!(
                fsm.handle_event(ContextMenuEvent::RbuttonReleased {
                    cursor_in_grid: true,
                    hit_tile_idx: Some(2),
                    now_ms: 220,
                }),
                ContextMenuAction::CompleteMenuSwitch { tile_idx: 2 }
            );
            // Dead icon during AwaitingMenu resumes immediately without waiting 1200ms.
            assert_eq!(
                fsm.cancel_awaiting_dead_icon(),
                ContextMenuAction::ResumeGridOpen
            );
            assert!(!fsm.is_active());
        }
    }
}
