//! Right system segment subsystem:
//! - `clock`: minute/second-aligned local clock and date
//! - `volume`: event-driven CoreAudio endpoint volume & mute controller
//! - `network`: event-driven `INetworkListManager` + `IpHelper` / `wlanapi` status
//! - `layout_lang`: foreground-aware keyboard layout indicator and switcher
//! - `overflow`: hybrid UIA bridge to Windows 11 hidden tray icons (`^`)
//! - `overflow_popup`: compact Fluent Direct2D + DWM Acrylic icon grid for hidden tray icons
//! - `items`: pure DIP layout and hit-testing
//! - `tooltip`: dark Fluent Direct2D + DWM Acrylic tooltip

pub mod clock;
pub mod items;
pub mod layout_lang;
pub mod network;
pub mod overflow;
pub mod overflow_popup;
pub mod tooltip;
pub mod volume;

use std::rc::Rc;

use windows::Win32::Foundation::HWND;

use crate::config::AppearanceConfig;
use crate::render::RenderContext;
use crate::shyness::occlusion::ActiveShellOverlay;
use crate::tray::clock::{clock_timer_interval_ms, read_local_clock, ClockState};
use crate::tray::items::{TrayItemKind, TrayVisualSnapshot};
use crate::tray::layout_lang::{query_keyboard_layout, KeyboardLayoutState};
use crate::tray::network::NetworkMonitor;
use crate::tray::overflow::OverflowTrayBridge;
use crate::tray::tooltip::FluentTooltip;
use crate::tray::volume::VolumeController;
use crate::win32::monitor::RectPx;

/// Coordinates all Stage 3 system tray data providers, UIA overflow bridge, and tooltip.
pub struct TrayService {
    pub clock: ClockState,
    pub next_clock_interval_ms: u32,
    pub volume: VolumeController,
    pub network: NetworkMonitor,
    pub layout_lang: KeyboardLayoutState,
    pub overflow: OverflowTrayBridge,
    pub tooltip: FluentTooltip,
}

impl TrayService {
    pub fn new(
        coordinator_hwnd: HWND,
        render_ctx: Rc<RenderContext>,
        clock_show_seconds: bool,
        last_fg_hwnd_raw: isize,
    ) -> Self {
        let (parts, clock) = read_local_clock(clock_show_seconds);
        let next_clock_interval_ms = clock_timer_interval_ms(parts, clock_show_seconds);
        let volume = VolumeController::new(coordinator_hwnd);
        let network = NetworkMonitor::new(coordinator_hwnd);
        let layout_lang = query_keyboard_layout(last_fg_hwnd_raw);

        Self {
            clock,
            next_clock_interval_ms,
            volume,
            network,
            layout_lang,
            overflow: OverflowTrayBridge::new(),
            tooltip: FluentTooltip::new(render_ctx),
        }
    }

    pub fn refresh_clock(&mut self, clock_show_seconds: bool) -> bool {
        let prev = self.clock.clone();
        let (parts, next) = read_local_clock(clock_show_seconds);
        self.next_clock_interval_ms = clock_timer_interval_ms(parts, clock_show_seconds);
        self.clock = next;
        self.clock != prev
    }

    pub fn refresh_keyboard_layout(&mut self, last_fg_hwnd_raw: isize) -> bool {
        let next = query_keyboard_layout(last_fg_hwnd_raw);
        let changed = next != self.layout_lang;
        self.layout_lang = next;
        changed
    }

    pub fn build_snapshot(&self, active_overlay: ActiveShellOverlay) -> TrayVisualSnapshot {
        TrayVisualSnapshot {
            clock_time: self.clock.time_text.clone(),
            clock_date: self.clock.date_text.clone(),
            volume_icon: self.volume.state().icon_state(),
            network_kind: self.network.state().kind,
            lang_code: self.layout_lang.short_code.clone(),
            active_quick_settings: matches!(active_overlay, ActiveShellOverlay::QuickSettings { .. }),
            active_notifications: matches!(
                active_overlay,
                ActiveShellOverlay::NotificationCenter { .. }
            ),
            active_overflow: matches!(active_overlay, ActiveShellOverlay::TrayOverflow { .. }),
        }
    }

    pub fn tooltip_for_item(&self, kind: TrayItemKind) -> String {
        match kind {
            TrayItemKind::Chevron => "Скрытые значки".to_string(),
            TrayItemKind::Volume => self.volume.state().tooltip_text(),
            TrayItemKind::Network => self.network.state().tooltip_text.clone(),
            TrayItemKind::KeyboardLayout => self.layout_lang.full_name.clone(),
            TrayItemKind::Clock => self.clock.tooltip_text.clone(),
            TrayItemKind::Notifications => "Центр уведомлений".to_string(),
        }
    }

    pub fn show_tooltip(
        &mut self,
        monitor_bounds: RectPx,
        dpi: u32,
        anchor_center_x: i32,
        anchor_top_y: i32,
        kind: TrayItemKind,
        appearance: &AppearanceConfig,
    ) {
        let text = self.tooltip_for_item(kind);
        self.tooltip.show_or_update(
            monitor_bounds,
            dpi,
            anchor_center_x,
            anchor_top_y,
            &text,
            appearance,
        );
    }

    pub fn hide_tooltip(&mut self) {
        self.tooltip.hide();
    }
}
