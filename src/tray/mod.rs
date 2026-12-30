//! Right system segment subsystem:
//! - `clock`: minute/second-aligned local clock and date
//! - `volume`: event-driven CoreAudio endpoint volume & mute controller
//! - `network`: event-driven `INetworkListManager` + `IpHelper` / `wlanapi` status
//! - `layout_lang`: foreground-aware keyboard layout indicator and Fluent TSF menu switcher
//! - `host`: native user-space `Shell_TrayWnd` proxy (`WM_COPYDATA` + `NIM_GETRECT` + `PostMessageW`)
//! - `uia_fallback`: minimal isolated UIA fallback (one-shot startup snapshot + `callback_message == 0`)
//! - `overflow_popup`: compact Fluent Direct2D + DWM Acrylic icon grid for hidden tray icons
//! - `pinned`: `NotifyIconSettings` registry helpers, watcher, and scoped menu monitor
//! - `items`: pure DIP layout and hit-testing
//! - `tooltip`: dark Fluent Direct2D + DWM Acrylic tooltip

pub mod clock;
pub mod host;
pub mod items;
pub mod layout_lang;
pub mod network;
pub mod overflow_popup;
pub mod pinned;
pub mod tooltip;
pub mod uia_fallback;
pub mod volume;

use std::rc::Rc;

use windows::Win32::Foundation::HWND;

use crate::config::{AppearanceConfig, ResolvedThemePalette};
use crate::render::icons::IconCache;
use crate::render::RenderContext;
use crate::shyness::occlusion::ActiveShellOverlay;
use crate::tray::clock::{clock_timer_interval_ms, read_local_clock, ClockState};
use crate::tray::host::{HostedTrayIcon, TrayIconHost, TrayIconKey};
use crate::tray::items::{PinnedTrayVisual, TrayItemKind, TrayVisualSnapshot};
use crate::tray::layout_lang::{
    query_keyboard_layout, KeyboardLayoutAnomalyTracker, KeyboardLayoutState,
};
use crate::tray::network::NetworkMonitor;
use crate::tray::pinned::NotifyIconSettingsWatcher;
use crate::tray::tooltip::FluentTooltip;
use crate::tray::uia_fallback::{OverflowIconEntry, UiaTrayFallback};
use crate::tray::volume::VolumeController;
use crate::win32::monitor::RectPx;

/// Identifies which backing source owns a slot inside the overflow grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOverflowSlot {
    Hosted(TrayIconKey),
    SupplementalUia(usize),
}

/// Coordinates all Stage 3 system tray data providers, native `TrayIconHost`, minimal isolated
/// `UiaTrayFallback`, pinned tray icons, and Fluent tooltip.
pub struct TrayService {
    pub clock: ClockState,
    pub next_clock_interval_ms: u32,
    pub volume: VolumeController,
    pub network: NetworkMonitor,
    pub layout_lang: KeyboardLayoutState,
    layout_anomaly_tracker: KeyboardLayoutAnomalyTracker,
    pub host: Option<TrayIconHost>,
    pub host_pinned_keys: Vec<TrayIconKey>,
    pub host_overflow_slots: Vec<HostOverflowSlot>,
    pub explorer_fallback_entries: Vec<OverflowIconEntry>,
    pub supplemental_uia_icons: Vec<OverflowIconEntry>,
    pub uia_fallback: UiaTrayFallback,
    pub pinned_visuals: Vec<PinnedTrayVisual>,
    _pinned_watcher: Option<NotifyIconSettingsWatcher>,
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
        let mut layout_anomaly_tracker = KeyboardLayoutAnomalyTracker::default();
        layout_anomaly_tracker.observe();
        let layout_lang = query_keyboard_layout(last_fg_hwnd_raw);
        let pinned_watcher = NotifyIconSettingsWatcher::start(coordinator_hwnd);
        let host = match TrayIconHost::new(coordinator_hwnd, Rc::clone(&render_ctx)) {
            Ok(h) => Some(h),
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "Failed to initialize TrayIconHost; native tray proxy unavailable"
                );
                None
            }
        };

        Self {
            clock,
            next_clock_interval_ms,
            volume,
            network,
            layout_lang,
            layout_anomaly_tracker,
            host,
            host_pinned_keys: Vec::new(),
            host_overflow_slots: Vec::new(),
            explorer_fallback_entries: Vec::new(),
            supplemental_uia_icons: Vec::new(),
            uia_fallback: UiaTrayFallback::new(),
            pinned_visuals: Vec::new(),
            _pinned_watcher: pinned_watcher,
            tooltip: FluentTooltip::new(render_ctx),
        }
    }

    /// Resolves `TrayIconHost` pinned icons into cached `PinnedTrayVisual` entries, returning
    /// `(changed, count_changed)`.
    pub fn sync_pinned_visuals_from_host(
        &mut self,
        icons: &[HostedTrayIcon],
        render_ctx: &RenderContext,
        icon_cache: &mut IconCache,
    ) -> (bool, bool) {
        let wic = &render_ctx.wic_factory;
        let mut next = Vec::with_capacity(icons.len());
        let mut next_keys = Vec::with_capacity(icons.len());
        for icon in icons {
            next_keys.push(icon.key);
            let (resolved_img, icon_ver) = if let Some(img) = icon.icon.as_ref() {
                (Some(Rc::clone(img)), icon.icon_version.max(1))
            } else if let Some(path) = icon.exe_path.as_deref() {
                match icon_cache.resolve_exe_icon(wic, path) {
                    Some(ci) => (Some(ci.image), ci.version),
                    None => (None, 0),
                }
            } else {
                (None, 0)
            };
            next.push(PinnedTrayVisual {
                key: icon.cache_key(),
                label: icon.display_name().to_string(),
                icon: resolved_img,
                icon_version: icon_ver,
            });
        }
        let count_changed = next.len() != self.pinned_visuals.len();
        let changed = next != self.pinned_visuals || next_keys != self.host_pinned_keys;
        self.host_pinned_keys = next_keys;
        if changed {
            self.pinned_visuals = next;
        }
        (changed, count_changed)
    }

    pub fn refresh_clock(&mut self, clock_show_seconds: bool) -> bool {
        let prev = self.clock.clone();
        let (parts, next) = read_local_clock(clock_show_seconds);
        self.next_clock_interval_ms = clock_timer_interval_ms(parts, clock_show_seconds);
        self.clock = next;
        self.clock != prev
    }

    pub fn observe_keyboard_layout_anomalies(&mut self) {
        self.layout_anomaly_tracker.observe();
    }

    pub fn refresh_keyboard_layout(&mut self, last_fg_hwnd_raw: isize) -> bool {
        self.layout_anomaly_tracker.observe();
        let next = query_keyboard_layout(last_fg_hwnd_raw);
        let changed = next != self.layout_lang;
        self.layout_lang = next;
        changed
    }

    pub fn build_snapshot(
        &self,
        active_overlay: ActiveShellOverlay,
        overflow_open: bool,
    ) -> TrayVisualSnapshot {
        TrayVisualSnapshot {
            clock_time: self.clock.time_text.clone(),
            clock_date: self.clock.date_text.clone(),
            volume_icon: self.volume.state().icon_state(),
            network_kind: self.network.state().kind,
            lang_code: self.layout_lang.short_code.clone(),
            pinned_icons: self.pinned_visuals.clone(),
            active_quick_settings: matches!(
                active_overlay,
                ActiveShellOverlay::QuickSettings { .. }
            ),
            active_notifications: matches!(
                active_overlay,
                ActiveShellOverlay::NotificationCenter { .. }
            ),
            overflow_open,
        }
    }

    pub fn tooltip_for_item(&self, kind: TrayItemKind) -> String {
        match kind {
            TrayItemKind::Chevron => "Скрытые значки".to_string(),
            TrayItemKind::PinnedIcon(idx) => self
                .pinned_visuals
                .get(idx)
                .map(|p| p.label.clone())
                .unwrap_or_default(),
            TrayItemKind::Volume => self.volume.state().tooltip_text(),
            TrayItemKind::Network => self.network.state().tooltip_text.clone(),
            TrayItemKind::KeyboardLayout => self.layout_lang.full_name.clone(),
            TrayItemKind::Clock => self.clock.tooltip_text.clone(),
            TrayItemKind::Notifications => "Центр уведомлений".to_string(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show_tooltip(
        &mut self,
        monitor_bounds: RectPx,
        dpi: u32,
        anchor_center_x: i32,
        anchor_top_y: i32,
        kind: TrayItemKind,
        appearance: &AppearanceConfig,
        palette: &ResolvedThemePalette,
    ) {
        let text = self.tooltip_for_item(kind);
        if text.trim().is_empty() {
            self.tooltip.hide();
            return;
        }
        self.tooltip.show_or_update(
            monitor_bounds,
            dpi,
            anchor_center_x,
            anchor_top_y,
            &text,
            appearance,
            palette,
        );
    }

    pub fn hide_tooltip(&mut self) {
        self.tooltip.reset_hover_state();
    }
}
