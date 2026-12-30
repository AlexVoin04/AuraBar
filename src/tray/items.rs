//! Pure DIP layout builder and hit-testing for AuraBar's right system segment.
//!
//! Element order left-to-right (Windows 11 floating style):
//! `[ ^ ] [ Pinned_0 ] [ Pinned_1 ] ... [ Volume ] [ Network ] [ РУС/ENG ] [ 0:40 / 22.12.2026 ] [ Bell ]`

use std::fmt;
use std::rc::Rc;

use crate::config::{SizePreset, TaskbarConfig, TrayConfig};
use crate::render::icons::IconImage;
use crate::tray::network::NetworkKind;
use crate::tray::volume::VolumeIconState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayItemKind {
    Chevron,
    PinnedIcon(usize),
    Volume,
    Network,
    KeyboardLayout,
    Clock,
    Notifications,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrayItemLayout {
    pub kind: TrayItemKind,
    /// `[left, top, right, bottom]` in DIP relative to the right segment client origin.
    pub rect_dip: [f32; 4],
    pub is_active: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RightLayoutPlan {
    pub items: Vec<TrayItemLayout>,
    pub desired_right_dip: f32,
}

/// Visual representation of a single pinned `MainTray` icon rendered on AuraBar's right segment.
#[derive(Clone)]
pub struct PinnedTrayVisual {
    /// Stable cache/diff identity (e.g. `reg:...`, `exe:...`, `unnamed:...`, or normalized name).
    pub key: String,
    /// Full UIA `Name` (used for Fluent hover tooltips and fallback initial glyph).
    pub label: String,
    /// Pre-decoded 32bppPBGRA icon bitmap (uploaded lazily per monitor render target).
    pub icon: Option<Rc<IconImage>>,
    /// Monotonic/content version used to detect bitmap changes without comparing pixel buffers.
    pub icon_version: u64,
}

impl fmt::Debug for PinnedTrayVisual {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedTrayVisual")
            .field("key", &self.key)
            .field("label", &self.label)
            .field("has_icon", &self.icon.is_some())
            .field("icon_version", &self.icon_version)
            .finish()
    }
}

impl PartialEq for PinnedTrayVisual {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
            && self.label == other.label
            && self.icon_version == other.icon_version
            && self.icon.is_some() == other.icon.is_some()
    }
}

impl Eq for PinnedTrayVisual {}

/// Visual state snapshot rendered inside the right system segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayVisualSnapshot {
    pub clock_time: String,
    pub clock_date: String,
    pub volume_icon: VolumeIconState,
    pub network_kind: NetworkKind,
    pub lang_code: String,
    pub pinned_icons: Vec<PinnedTrayVisual>,
    pub active_quick_settings: bool,
    pub active_notifications: bool,
    pub overflow_open: bool,
}

impl Default for TrayVisualSnapshot {
    fn default() -> Self {
        Self {
            clock_time: "0:00".to_string(),
            clock_date: "01.01.2026".to_string(),
            volume_icon: VolumeIconState::NoAudioDevice,
            network_kind: NetworkKind::Offline,
            lang_code: "ENG".to_string(),
            pinned_icons: Vec::new(),
            active_quick_settings: false,
            active_notifications: false,
            overflow_open: false,
        }
    }
}

/// Returns whether a right-segment tray item should render in its active/selected state.
pub fn is_tray_item_active(kind: TrayItemKind, snapshot: &TrayVisualSnapshot) -> bool {
    match kind {
        TrayItemKind::Chevron => snapshot.overflow_open,
        TrayItemKind::Volume | TrayItemKind::Network => snapshot.active_quick_settings,
        TrayItemKind::Clock | TrayItemKind::Notifications => snapshot.active_notifications,
        TrayItemKind::PinnedIcon(_) | TrayItemKind::KeyboardLayout => false,
    }
}

#[derive(Debug, Clone, Copy)]
struct TrayPaddingMetrics {
    outer_pad_x_dip: f32,
    item_gap_dip: f32,
    icon_btn_w_dip: f32,
    pinned_btn_w_dip: f32,
    chevron_btn_w_dip: f32,
    extra_text_pad_dip: f32,
}

fn padding_metrics(preset: SizePreset) -> TrayPaddingMetrics {
    match preset {
        SizePreset::S => TrayPaddingMetrics {
            outer_pad_x_dip: 5.0,
            item_gap_dip: 2.0,
            icon_btn_w_dip: 28.0,
            pinned_btn_w_dip: 28.0,
            chevron_btn_w_dip: 24.0,
            extra_text_pad_dip: 10.0,
        },
        SizePreset::M => TrayPaddingMetrics {
            outer_pad_x_dip: 7.0,
            item_gap_dip: 3.0,
            icon_btn_w_dip: 32.0,
            pinned_btn_w_dip: 30.0,
            chevron_btn_w_dip: 28.0,
            extra_text_pad_dip: 14.0,
        },
        SizePreset::L => TrayPaddingMetrics {
            outer_pad_x_dip: 9.0,
            item_gap_dip: 4.0,
            icon_btn_w_dip: 36.0,
            pinned_btn_w_dip: 32.0,
            chevron_btn_w_dip: 32.0,
            extra_text_pad_dip: 18.0,
        },
    }
}

fn estimate_lang_width_dip(lang_code: &str, pad: TrayPaddingMetrics) -> f32 {
    let chars = lang_code.chars().count().max(2) as f32;
    (chars * 8.2 + pad.extra_text_pad_dip).max(34.0)
}

fn estimate_clock_width_dip(
    clock_time: &str,
    clock_date: &str,
    show_seconds: bool,
    pad: TrayPaddingMetrics,
) -> f32 {
    let time_chars = clock_time.chars().count() as f32;
    let date_chars = clock_date.chars().count() as f32;
    let time_w = time_chars * 8.2;
    let date_w = date_chars * 6.4;
    let min_w = if show_seconds { 82.0 } else { 68.0 };
    (time_w.max(date_w) + pad.extra_text_pad_dip).max(min_w)
}

/// Computes the deterministic DIP layout for the right system segment.
/// Returns `None` when the segment should be hidden on this monitor.
pub fn build_right_items(
    tray_cfg: &TrayConfig,
    taskbar_cfg: &TaskbarConfig,
    is_primary: bool,
    snapshot: &TrayVisualSnapshot,
) -> Option<RightLayoutPlan> {
    if !is_primary && !tray_cfg.show_on_secondary_monitors {
        return None;
    }

    let show_pinned_here = tray_cfg.show_pinned_icons
        && tray_cfg.max_pinned_icons > 0
        && (is_primary || tray_cfg.show_pinned_on_secondary_monitors);
    let pinned_count = if show_pinned_here {
        snapshot.pinned_icons.len().min(tray_cfg.max_pinned_icons)
    } else {
        0
    };

    if !tray_cfg.any_widget_enabled() && pinned_count == 0 {
        return None;
    }

    let pad = padding_metrics(tray_cfg.padding);
    let bar_h = taskbar_cfg.size_preset.metrics().bar_height_dip;
    let item_top = 3.0;
    let item_bottom = (bar_h - 3.0).max(item_top + 12.0);

    let mut cursor_x = pad.outer_pad_x_dip;
    let mut items = Vec::with_capacity(6 + pinned_count);

    let mut push = |kind: TrayItemKind, width_dip: f32| {
        if !items.is_empty() {
            cursor_x += pad.item_gap_dip;
        }
        items.push(TrayItemLayout {
            kind,
            rect_dip: [cursor_x, item_top, cursor_x + width_dip, item_bottom],
            is_active: is_tray_item_active(kind, snapshot),
        });
        cursor_x += width_dip;
    };

    if tray_cfg.show_chevron {
        push(TrayItemKind::Chevron, pad.chevron_btn_w_dip);
    }
    for pinned_idx in 0..pinned_count {
        push(TrayItemKind::PinnedIcon(pinned_idx), pad.pinned_btn_w_dip);
    }
    if tray_cfg.show_volume {
        push(TrayItemKind::Volume, pad.icon_btn_w_dip);
    }
    if tray_cfg.show_network {
        push(TrayItemKind::Network, pad.icon_btn_w_dip);
    }
    if tray_cfg.show_keyboard_layout {
        push(
            TrayItemKind::KeyboardLayout,
            estimate_lang_width_dip(&snapshot.lang_code, pad),
        );
    }
    if tray_cfg.show_clock {
        push(
            TrayItemKind::Clock,
            estimate_clock_width_dip(
                &snapshot.clock_time,
                &snapshot.clock_date,
                tray_cfg.clock_show_seconds,
                pad,
            ),
        );
    }
    if tray_cfg.show_notifications {
        push(TrayItemKind::Notifications, pad.icon_btn_w_dip);
    }

    if items.is_empty() {
        return None;
    }

    let desired_right_dip = cursor_x + pad.outer_pad_x_dip;
    Some(RightLayoutPlan {
        items,
        desired_right_dip,
    })
}

/// Returns the index of the right-segment tray item containing `(x_dip, y_dip)`.
pub fn hit_test_tray_item(items: &[TrayItemLayout], x_dip: f32, y_dip: f32) -> Option<usize> {
    items.iter().position(|item| {
        let [l, t, r, b] = item.rect_dip;
        x_dip >= l && x_dip < r && y_dip >= t && y_dip < b
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskbar::items::build_center_items;
    use crate::taskbar::layout::compute_monitor_layout;
    use crate::win32::monitor::{MonitorInfo, RectPx};

    fn make_monitor(bounds: RectPx, dpi: u32, is_primary: bool) -> MonitorInfo {
        MonitorInfo {
            hmonitor_raw: if is_primary { 1 } else { 2 },
            device_name: "DISPLAY".to_string(),
            bounds,
            work_area: bounds,
            is_primary,
            dpi_x: dpi,
            dpi_y: dpi,
            scale: dpi as f32 / 96.0,
            refresh_hz: 60,
        }
    }

    #[test]
    fn right_segment_default_order_and_hit_testing() {
        let tray_cfg = TrayConfig::default();
        let taskbar_cfg = TaskbarConfig::default();
        let snap = TrayVisualSnapshot {
            clock_time: "19:55".to_string(),
            clock_date: "22.12.2026".to_string(),
            lang_code: "РУС".to_string(),
            ..TrayVisualSnapshot::default()
        };

        let plan = build_right_items(&tray_cfg, &taskbar_cfg, true, &snap).expect("plan exists");
        let kinds: Vec<TrayItemKind> = plan.items.iter().map(|i| i.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TrayItemKind::Chevron,
                TrayItemKind::Volume,
                TrayItemKind::Network,
                TrayItemKind::KeyboardLayout,
                TrayItemKind::Clock,
                TrayItemKind::Notifications,
            ]
        );

        for (idx, item) in plan.items.iter().enumerate() {
            let [l, t, r, b] = item.rect_dip;
            assert!(r > l && b > t);
            assert_eq!(hit_test_tray_item(&plan.items, (l + r) * 0.5, (t + b) * 0.5), Some(idx));
        }
        assert_eq!(hit_test_tray_item(&plan.items, 0.0, 10.0), None);
        assert_eq!(hit_test_tray_item(&plan.items, plan.desired_right_dip + 5.0, 10.0), None);
    }

    #[test]
    fn secondary_visibility_and_padding_and_seconds_width() {
        let mut tray_cfg = TrayConfig::default();
        let taskbar_cfg = TaskbarConfig::default();
        let snap_min = TrayVisualSnapshot {
            clock_time: "0:40".to_string(),
            clock_date: "22.12.2026".to_string(),
            ..TrayVisualSnapshot::default()
        };
        let snap_sec = TrayVisualSnapshot {
            clock_time: "19:55:48".to_string(),
            clock_date: "22.12.2026".to_string(),
            ..TrayVisualSnapshot::default()
        };

        tray_cfg.show_on_secondary_monitors = false;
        assert!(build_right_items(&tray_cfg, &taskbar_cfg, false, &snap_min).is_none());
        assert!(build_right_items(&tray_cfg, &taskbar_cfg, true, &snap_min).is_some());

        tray_cfg.padding = SizePreset::S;
        let w_s = build_right_items(&tray_cfg, &taskbar_cfg, true, &snap_min)
            .unwrap()
            .desired_right_dip;
        tray_cfg.padding = SizePreset::M;
        let w_m = build_right_items(&tray_cfg, &taskbar_cfg, true, &snap_min)
            .unwrap()
            .desired_right_dip;
        tray_cfg.padding = SizePreset::L;
        let w_l = build_right_items(&tray_cfg, &taskbar_cfg, true, &snap_min)
            .unwrap()
            .desired_right_dip;
        assert!(w_s < w_m && w_m < w_l);

        tray_cfg.padding = SizePreset::M;
        tray_cfg.clock_show_seconds = true;
        let w_sec = build_right_items(&tray_cfg, &taskbar_cfg, true, &snap_sec)
            .unwrap()
            .desired_right_dip;
        assert!(w_sec > w_m);

        tray_cfg.show_chevron = false;
        tray_cfg.show_volume = false;
        tray_cfg.show_network = false;
        tray_cfg.show_keyboard_layout = false;
        tray_cfg.show_clock = false;
        tray_cfg.show_notifications = false;
        assert!(build_right_items(&tray_cfg, &taskbar_cfg, true, &snap_min).is_none());
    }

    #[test]
    fn dynamic_right_width_never_collides_with_center_across_dpis() {
        let mut tray_cfg = TrayConfig::default();
        tray_cfg.clock_show_seconds = true;
        tray_cfg.padding = SizePreset::L;
        let taskbar_cfg = TaskbarConfig::default();
        let snap = TrayVisualSnapshot {
            clock_time: "23:59:59".to_string(),
            clock_date: "31.12.2026".to_string(),
            lang_code: "РУС".to_string(),
            ..TrayVisualSnapshot::default()
        };

        for dpi in [96u32, 120, 144, 192] {
            let mon = make_monitor(RectPx::new(0, 0, 1920, 1080), dpi, true);
            let right_plan = build_right_items(&tray_cfg, &taskbar_cfg, true, &snap).unwrap();
            let center_plan =
                build_center_items(&mon, &taskbar_cfg, &[], &[1], 140.0, right_plan.desired_right_dip);
            let layout = compute_monitor_layout(
                &mon,
                &taskbar_cfg,
                140.0,
                center_plan.desired_center_dip,
                right_plan.desired_right_dip,
            );
            let right_rect = layout.right.expect("right segment should exist");
            assert!(!layout.center.intersects(&right_rect), "overlap at dpi={dpi}");
            assert!(layout.center.right <= right_rect.left, "gap missing at dpi={dpi}");
            assert!(right_rect.right <= mon.bounds.right);
        }
    }

    fn make_pinned_visuals(count: usize) -> Vec<PinnedTrayVisual> {
        (0..count)
            .map(|i| PinnedTrayVisual {
                key: format!("pinned:app_{i}"),
                label: format!("Pinned App {i}"),
                icon: None,
                icon_version: i as u64 + 1,
            })
            .collect()
    }

    #[test]
    fn right_segment_layout_and_hit_testing_with_0_2_and_8_pinned_icons() {
        let tray_cfg = TrayConfig::default();
        let taskbar_cfg = TaskbarConfig::default();
        let mon_primary = make_monitor(RectPx::new(0, 0, 1920, 1080), 96, true);
        let mon_secondary = make_monitor(RectPx::new(1920, 0, 3840, 1080), 120, false);

        let snap0 = TrayVisualSnapshot {
            clock_time: "19:55".to_string(),
            clock_date: "22.12.2026".to_string(),
            lang_code: "РУС".to_string(),
            pinned_icons: make_pinned_visuals(0),
            ..TrayVisualSnapshot::default()
        };
        let snap2 = TrayVisualSnapshot {
            pinned_icons: make_pinned_visuals(2),
            ..snap0.clone()
        };
        let snap8 = TrayVisualSnapshot {
            pinned_icons: make_pinned_visuals(8),
            ..snap0.clone()
        };

        let plan0 = build_right_items(&tray_cfg, &taskbar_cfg, true, &snap0).unwrap();
        let plan2 = build_right_items(&tray_cfg, &taskbar_cfg, true, &snap2).unwrap();
        let plan8 = build_right_items(&tray_cfg, &taskbar_cfg, true, &snap8).unwrap();

        // Width grows strictly with 0 < 2 < 8 pinned icons.
        assert!(plan0.desired_right_dip < plan2.desired_right_dip);
        assert!(plan2.desired_right_dip < plan8.desired_right_dip);

        // Exact left-to-right element order for 2 pinned icons:
        // [ ^ ] [ Pinned_0 ] [ Pinned_1 ] [ Volume ] [ Network ] [ Lang ] [ Clock ] [ Bell ]
        let kinds2: Vec<TrayItemKind> = plan2.items.iter().map(|i| i.kind).collect();
        assert_eq!(
            kinds2,
            vec![
                TrayItemKind::Chevron,
                TrayItemKind::PinnedIcon(0),
                TrayItemKind::PinnedIcon(1),
                TrayItemKind::Volume,
                TrayItemKind::Network,
                TrayItemKind::KeyboardLayout,
                TrayItemKind::Clock,
                TrayItemKind::Notifications,
            ]
        );

        // 8 pinned icons -> 6 built-in + 8 pinned = 14 items, all hit-testable without overlap.
        assert_eq!(plan8.items.len(), 14);
        for (idx, item) in plan8.items.iter().enumerate() {
            let [l, t, r, b] = item.rect_dip;
            assert!(r > l && b > t);
            assert_eq!(
                hit_test_tray_item(&plan8.items, (l + r) * 0.5, (t + b) * 0.5),
                Some(idx)
            );
            if idx > 0 {
                assert!(l > plan8.items[idx - 1].rect_dip[2]);
            }
        }

        // Dynamic width with 8 pinned icons never collides with center segment on primary monitor.
        for (count, plan) in [(0usize, &plan0), (2, &plan2), (8, &plan8)] {
            let center_plan = build_center_items(
                &mon_primary,
                &taskbar_cfg,
                &[],
                &[mon_primary.hmonitor_raw],
                140.0,
                plan.desired_right_dip,
            );
            let layout = compute_monitor_layout(
                &mon_primary,
                &taskbar_cfg,
                140.0,
                center_plan.desired_center_dip,
                plan.desired_right_dip,
            );
            let right_rect = layout.right.expect("right segment exists");
            assert!(
                !layout.center.intersects(&right_rect),
                "center overlaps right with {count} pinned icons"
            );
            assert!(
                layout.center.right <= right_rect.left,
                "missing gap with {count} pinned icons"
            );
        }

        // Secondary monitor: pinned icons are hidden by default (show_pinned_on_secondary_monitors = false).
        let sec_plan_default = build_right_items(&tray_cfg, &taskbar_cfg, false, &snap8).unwrap();
        assert!(!sec_plan_default
            .items
            .iter()
            .any(|i| matches!(i.kind, TrayItemKind::PinnedIcon(_))));
        assert_eq!(sec_plan_default.desired_right_dip, plan0.desired_right_dip);

        // Secondary monitor with show_pinned_on_secondary_monitors = true shows pinned icons.
        let mut tray_sec_pinned = tray_cfg.clone();
        tray_sec_pinned.show_pinned_on_secondary_monitors = true;
        let sec_plan_enabled =
            build_right_items(&tray_sec_pinned, &taskbar_cfg, false, &snap2).unwrap();
        assert_eq!(
            sec_plan_enabled
                .items
                .iter()
                .filter(|i| matches!(i.kind, TrayItemKind::PinnedIcon(_)))
                .count(),
            2
        );

        // Secondary monitor center/right layout still never collides.
        let sec_center = build_center_items(
            &mon_secondary,
            &taskbar_cfg,
            &[],
            &[mon_primary.hmonitor_raw, mon_secondary.hmonitor_raw],
            140.0,
            sec_plan_enabled.desired_right_dip,
        );
        let sec_layout = compute_monitor_layout(
            &mon_secondary,
            &taskbar_cfg,
            140.0,
            sec_center.desired_center_dip,
            sec_plan_enabled.desired_right_dip,
        );
        let sec_right = sec_layout.right.expect("secondary right segment exists");
        assert!(!sec_layout.center.intersects(&sec_right));
        assert!(sec_layout.center.right <= sec_right.left);
    }

    #[test]
    fn chevron_is_active_when_overflow_open_and_survives_clock_updates() {
        let tray_cfg = TrayConfig::default();
        let taskbar_cfg = TaskbarConfig::default();

        let snap_closed = TrayVisualSnapshot {
            clock_time: "12:00:01".to_string(),
            clock_date: "31.12.2026".to_string(),
            overflow_open: false,
            ..TrayVisualSnapshot::default()
        };
        let plan_closed = build_right_items(&tray_cfg, &taskbar_cfg, true, &snap_closed).unwrap();
        let chev_closed = plan_closed
            .items
            .iter()
            .find(|i| i.kind == TrayItemKind::Chevron)
            .unwrap();
        assert!(!chev_closed.is_active);
        assert!(!is_tray_item_active(TrayItemKind::Chevron, &snap_closed));

        let snap_open = TrayVisualSnapshot {
            clock_time: "12:00:02".to_string(),
            overflow_open: true,
            ..snap_closed
        };
        let plan_open = build_right_items(&tray_cfg, &taskbar_cfg, true, &snap_open).unwrap();
        let chev_open = plan_open
            .items
            .iter()
            .find(|i| i.kind == TrayItemKind::Chevron)
            .unwrap();
        assert!(chev_open.is_active);
        assert!(is_tray_item_active(TrayItemKind::Chevron, &snap_open));

        // Subsequent clock tick preserves chevron active state.
        let snap_next_tick = TrayVisualSnapshot {
            clock_time: "12:00:03".to_string(),
            ..snap_open
        };
        assert!(is_tray_item_active(TrayItemKind::Chevron, &snap_next_tick));
    }
}
