//! Right system segment subsystem:
//! - `clock`: minute/second-aligned local clock and date
//! - `volume`: event-driven CoreAudio endpoint volume & mute controller
//! - `network`: event-driven `INetworkListManager` + `IpHelper` / `wlanapi` status
//! - `layout_lang`: foreground-aware keyboard layout indicator and switcher
//! - `host`: native user-space `Shell_TrayWnd` proxy (`WM_COPYDATA` + direct `PostMessageW`)
//! - `overflow`: hybrid UIA bridge to Windows 11 hidden tray icons (`^`) (temporary fallback)
//! - `overflow_popup`: compact Fluent Direct2D + DWM Acrylic icon grid for hidden tray icons
//! - `items`: pure DIP layout and hit-testing
//! - `tooltip`: dark Fluent Direct2D + DWM Acrylic tooltip

pub mod clock;
pub mod host;
pub mod items;
pub mod layout_lang;
pub mod network;
pub mod overflow;
pub mod overflow_popup;
pub mod pinned;
pub mod tooltip;
pub mod volume;

use std::rc::Rc;

use windows::Win32::Foundation::HWND;

use crate::config::{AppearanceConfig, TrayBackend};
use crate::render::icons::{IconCache, IconImage};
use crate::render::RenderContext;
use crate::shyness::occlusion::ActiveShellOverlay;
use crate::tray::clock::{clock_timer_interval_ms, read_local_clock, ClockState};
use crate::tray::host::{HostedTrayIcon, TrayIconHost, TrayIconKey};
use crate::tray::items::{PinnedTrayVisual, TrayItemKind, TrayVisualSnapshot};
use crate::tray::layout_lang::{query_keyboard_layout, KeyboardLayoutState};
use crate::tray::network::NetworkMonitor;
use crate::tray::overflow::{OverflowIconEntry, OverflowTrayBridge};
use crate::tray::pinned::NotifyIconSettingsWatcher;
use crate::tray::tooltip::FluentTooltip;
use crate::tray::volume::VolumeController;
use crate::win32::monitor::RectPx;

/// Identifies which backing source owns a slot inside the overflow grid in `TrayBackend::Host`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOverflowSlot {
    Hosted(TrayIconKey),
    SupplementalUia(usize),
}

/// Coordinates all Stage 3 system tray data providers, native `TrayIconHost` (default) or
/// UIA overflow bridge (fallback), pinned tray icons, and Fluent tooltip.
pub struct TrayService {
    pub clock: ClockState,
    pub next_clock_interval_ms: u32,
    pub volume: VolumeController,
    pub network: NetworkMonitor,
    pub layout_lang: KeyboardLayoutState,
    pub host: Option<TrayIconHost>,
    pub host_pinned_keys: Vec<TrayIconKey>,
    pub host_overflow_slots: Vec<HostOverflowSlot>,
    pub explorer_fallback_entries: Vec<OverflowIconEntry>,
    pub supplemental_uia_icons: Vec<OverflowIconEntry>,
    pub overflow: OverflowTrayBridge,
    pub pinned_visuals: Vec<PinnedTrayVisual>,
    _pinned_watcher: Option<NotifyIconSettingsWatcher>,
    pub tooltip: FluentTooltip,
}

impl TrayService {
    pub fn new(
        coordinator_hwnd: HWND,
        render_ctx: Rc<RenderContext>,
        backend: TrayBackend,
        clock_show_seconds: bool,
        last_fg_hwnd_raw: isize,
    ) -> Self {
        let (parts, clock) = read_local_clock(clock_show_seconds);
        let next_clock_interval_ms = clock_timer_interval_ms(parts, clock_show_seconds);
        let volume = VolumeController::new(coordinator_hwnd);
        let network = NetworkMonitor::new(coordinator_hwnd);
        let layout_lang = query_keyboard_layout(last_fg_hwnd_raw);
        let pinned_watcher = NotifyIconSettingsWatcher::start(coordinator_hwnd);
        let host = match backend {
            TrayBackend::Host => match TrayIconHost::new(coordinator_hwnd, Rc::clone(&render_ctx)) {
                Ok(h) => Some(h),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Failed to initialize TrayIconHost; falling back to UIA tray backend"
                    );
                    None
                }
            },
            TrayBackend::Uia => None,
        };

        Self {
            clock,
            next_clock_interval_ms,
            volume,
            network,
            layout_lang,
            host,
            host_pinned_keys: Vec::new(),
            host_overflow_slots: Vec::new(),
            explorer_fallback_entries: Vec::new(),
            supplemental_uia_icons: Vec::new(),
            overflow: OverflowTrayBridge::new(),
            pinned_visuals: Vec::new(),
            _pinned_watcher: pinned_watcher,
            tooltip: FluentTooltip::new(render_ctx),
        }
    }

    /// Switches between `TrayBackend::Host` and `TrayBackend::Uia` during config hot-reload.
    /// Returns `Some(taskbar_created_msg)` when a new `TrayIconHost` was created and needs a
    /// one-shot `TaskbarCreated` broadcast outside any `RefCell` borrow.
    pub fn set_backend(
        &mut self,
        coordinator_hwnd: HWND,
        render_ctx: Rc<RenderContext>,
        backend: TrayBackend,
    ) -> Option<u32> {
        match backend {
            TrayBackend::Host => {
                if self.host.is_some() {
                    return None;
                }
                match TrayIconHost::new(coordinator_hwnd, render_ctx) {
                    Ok(h) => {
                        let msg = h.taskbar_created_msg();
                        self.host = Some(h);
                        self.host_pinned_keys.clear();
                        self.host_overflow_slots.clear();
                        self.explorer_fallback_entries.clear();
                        self.supplemental_uia_icons.clear();
                        self.pinned_visuals.clear();
                        Some(msg)
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "Failed to initialize TrayIconHost during hot-reload; keeping UIA fallback"
                        );
                        None
                    }
                }
            }
            TrayBackend::Uia => {
                if self.host.take().is_some() {
                    self.host_pinned_keys.clear();
                    self.host_overflow_slots.clear();
                    self.explorer_fallback_entries.clear();
                    self.supplemental_uia_icons.clear();
                    self.pinned_visuals.clear();
                }
                None
            }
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

    /// Resolves `self.overflow.pinned_entries()` into cached `PinnedTrayVisual` entries via
    /// `icon_cache`, returning `(changed, count_changed)`.
    pub fn sync_pinned_visuals_from_entries(
        &mut self,
        render_ctx: &RenderContext,
        icon_cache: &mut IconCache,
    ) -> (bool, bool) {
        let entries: Vec<OverflowIconEntry> = self.overflow.pinned_entries().to_vec();
        let next = resolve_pinned_visuals(&entries, render_ctx, icon_cache);
        let count_changed = next.len() != self.pinned_visuals.len();
        let changed = next != self.pinned_visuals;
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
            pinned_icons: self.pinned_visuals.clone(),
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
        );
    }

    pub fn hide_tooltip(&mut self) {
        self.tooltip.reset_hover_state();
    }
}

fn hash_icon_image_bytes(img: &IconImage) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in img.width.to_le_bytes().into_iter().chain(img.height.to_le_bytes()) {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    for &b in &img.bgra_premultiplied {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash.max(1)
}

fn resolve_pinned_visuals(
    entries: &[OverflowIconEntry],
    render_ctx: &RenderContext,
    icon_cache: &mut IconCache,
) -> Vec<PinnedTrayVisual> {
    let wic = &render_ctx.wic_factory;
    let mut out = Vec::with_capacity(entries.len());
    for (idx, e) in entries.iter().enumerate() {
        let mut resolved_icon: Option<(String, u64, Rc<IconImage>)> = None;

        if let Some(bytes) = e.icon_snapshot.as_deref() {
            let key = e.snapshot_cache_key.as_deref().unwrap_or(e.name.as_str());
            if let Some(ci) = icon_cache.resolve_bytes_icon(wic, key, bytes) {
                resolved_icon = Some((format!("pinned:{key}"), ci.version, ci.image));
            }
        }
        if resolved_icon.is_none() {
            if let Some(path) = e.exe_path.as_deref() {
                if let Some(ci) = icon_cache.resolve_exe_icon(wic, path) {
                    resolved_icon = Some((format!("pinned:exe:{path}"), ci.version, ci.image));
                }
            }
        }
        if resolved_icon.is_none() {
            if let Some(id) = e.aumid.as_deref() {
                let target = format!("shell:AppsFolder\\{id}");
                if let Some(ci) = icon_cache.resolve_shell_item_icon(wic, &target) {
                    resolved_icon = Some((format!("pinned:aumid:{id}"), ci.version, ci.image));
                }
            }
        }
        if resolved_icon.is_none() {
            if let Some(captured) = e.captured_icon.as_ref() {
                let ver = hash_icon_image_bytes(captured);
                let base_key = if !e.unique_key.is_empty() {
                    e.unique_key.as_str()
                } else {
                    e.name.as_str()
                };
                resolved_icon = Some((
                    format!("pinned:cap:{base_key}"),
                    ver,
                    Rc::clone(captured),
                ));
            }
        }

        let stable_key = if let Some((k, _, _)) = &resolved_icon {
            k.clone()
        } else if !e.unique_key.is_empty() {
            format!("pinned:{}", e.unique_key)
        } else {
            format!("pinned:{}:{idx}", e.name)
        };
        let (icon, icon_version) = match resolved_icon {
            Some((_, ver, img)) => (Some(img), ver),
            None => (None, 0),
        };

        out.push(PinnedTrayVisual {
            key: stable_key,
            label: e.name.clone(),
            icon,
            icon_version,
        });
    }
    out
}
