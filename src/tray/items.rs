//! Pure DIP layout builder and hit-testing for AuraBar's right system segment.
//!
//! Element order left-to-right (Windows 11 floating style):
//! `[ ^ ] [ Volume ] [ Network ] [ РУС/ENG ] [ 0:40 / 22.12.2026 ] [ Bell ]`

use crate::config::{SizePreset, TaskbarConfig, TrayConfig};
use crate::tray::network::NetworkKind;
use crate::tray::volume::VolumeIconState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayItemKind {
    Chevron,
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct RightLayoutPlan {
    pub items: Vec<TrayItemLayout>,
    pub desired_right_dip: f32,
}

/// Visual state snapshot rendered inside the right system segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayVisualSnapshot {
    pub clock_time: String,
    pub clock_date: String,
    pub volume_icon: VolumeIconState,
    pub network_kind: NetworkKind,
    pub lang_code: String,
    pub active_quick_settings: bool,
    pub active_notifications: bool,
    pub active_overflow: bool,
}

impl Default for TrayVisualSnapshot {
    fn default() -> Self {
        Self {
            clock_time: "0:00".to_string(),
            clock_date: "01.01.2026".to_string(),
            volume_icon: VolumeIconState::NoAudioDevice,
            network_kind: NetworkKind::Offline,
            lang_code: "ENG".to_string(),
            active_quick_settings: false,
            active_notifications: false,
            active_overflow: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TrayPaddingMetrics {
    outer_pad_x_dip: f32,
    item_gap_dip: f32,
    icon_btn_w_dip: f32,
    chevron_btn_w_dip: f32,
    extra_text_pad_dip: f32,
}

fn padding_metrics(preset: SizePreset) -> TrayPaddingMetrics {
    match preset {
        SizePreset::S => TrayPaddingMetrics {
            outer_pad_x_dip: 5.0,
            item_gap_dip: 2.0,
            icon_btn_w_dip: 28.0,
            chevron_btn_w_dip: 24.0,
            extra_text_pad_dip: 10.0,
        },
        SizePreset::M => TrayPaddingMetrics {
            outer_pad_x_dip: 7.0,
            item_gap_dip: 3.0,
            icon_btn_w_dip: 32.0,
            chevron_btn_w_dip: 28.0,
            extra_text_pad_dip: 14.0,
        },
        SizePreset::L => TrayPaddingMetrics {
            outer_pad_x_dip: 9.0,
            item_gap_dip: 4.0,
            icon_btn_w_dip: 36.0,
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
    if (!is_primary && !tray_cfg.show_on_secondary_monitors) || !tray_cfg.any_widget_enabled() {
        return None;
    }

    let pad = padding_metrics(tray_cfg.padding);
    let bar_h = taskbar_cfg.size_preset.metrics().bar_height_dip;
    let item_top = 3.0;
    let item_bottom = (bar_h - 3.0).max(item_top + 12.0);

    let mut cursor_x = pad.outer_pad_x_dip;
    let mut items = Vec::with_capacity(6);

    let mut push = |kind: TrayItemKind, width_dip: f32| {
        if !items.is_empty() {
            cursor_x += pad.item_gap_dip;
        }
        items.push(TrayItemLayout {
            kind,
            rect_dip: [cursor_x, item_top, cursor_x + width_dip, item_bottom],
        });
        cursor_x += width_dip;
    };

    if tray_cfg.show_chevron {
        push(TrayItemKind::Chevron, pad.chevron_btn_w_dip);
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
        let tray_cfg = TrayConfig {
            clock_show_seconds: true,
            padding: SizePreset::L,
            ..TrayConfig::default()
        };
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
}
