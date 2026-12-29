use crate::config::TaskbarConfig;
use crate::win32::dpi::dip_to_px;
use crate::win32::monitor::{MonitorInfo, RectPx};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorLayout {
    pub left: Option<RectPx>,
    pub center: RectPx,
    pub right: Option<RectPx>,
    /// Full-width bottom strip used by Stage 2 Intelli-Hide occlusion detection.
    pub taskbar_zone: RectPx,
}

/// Pure, deterministic layout computation in physical pixels with guaranteed non-overlapping
/// segments across single, multi-monitor, negative-origin, and mixed-DPI setups.
pub fn compute_monitor_layout(
    monitor: &MonitorInfo,
    config: &TaskbarConfig,
    desired_left_dip: f32,
    desired_center_dip: f32,
    desired_right_dip: f32,
) -> MonitorLayout {
    let scale = if monitor.scale > 0.0 {
        monitor.scale
    } else {
        1.0
    };
    let metrics = config.size_preset.metrics();

    let bar_h = dip_to_px(metrics.bar_height_dip, scale).max(24);
    let bottom_margin = dip_to_px(config.bottom_margin_dip, scale).max(0);
    let edge_margin = dip_to_px(config.edge_margin_dip, scale).max(0);
    let gap = dip_to_px(config.segment_gap_dip, scale).max(0);

    let bounds = monitor.bounds;
    let mon_w = bounds.width().max(1);
    let bottom = bounds.bottom - bottom_margin;
    let top = bottom - bar_h;

    let inner_left = bounds.left + edge_margin;
    let inner_right = bounds.right - edge_margin;
    let usable_w = (inner_right - inner_left).max(1);

    let min_center_w = dip_to_px(48.0, scale).min(usable_w);
    let right = if desired_right_dip > 0.0 {
        let raw_right_w = dip_to_px(desired_right_dip, scale).max(1);
        let max_right_w = (usable_w - min_center_w - gap).max(1);
        let right_w = raw_right_w.min(max_right_w);
        let right_left = inner_right - right_w;
        Some(RectPx::new(right_left, top, inner_right, bottom))
    } else {
        None
    };

    let right_edge_limit = match right {
        Some(r) => r.left - gap,
        None => inner_right,
    };

    let left = if config.enable_left_segment && desired_left_dip > 0.0 {
        let raw_left_w = dip_to_px(desired_left_dip, scale).max(1);
        let max_left_w = (right_edge_limit - inner_left - min_center_w - gap).max(0);
        let left_w = raw_left_w.min(max_left_w);
        if left_w > 0 {
            Some(RectPx::new(inner_left, top, inner_left + left_w, bottom))
        } else {
            None
        }
    } else {
        None
    };

    let center_min_left = match left {
        Some(l) => l.right + gap,
        None => inner_left,
    };
    let center_max_right = match right {
        Some(r) => (r.left - gap).max(center_min_left + 1),
        None => inner_right.max(center_min_left + 1),
    };
    let available_center_w = (center_max_right - center_min_left).max(1);

    let desired_center_w = dip_to_px(desired_center_dip, scale).max(1);
    let center_w = desired_center_w.min(available_center_w).min(mon_w);

    // Aim for exact horizontal center relative to the monitor, then clamp inside [center_min_left, center_max_right].
    let ideal_center_left = bounds.left + (mon_w - center_w) / 2;
    let center_left = ideal_center_left
        .max(center_min_left)
        .min(center_max_right - center_w);
    let center = RectPx::new(center_left, top, center_left + center_w, bottom);

    let taskbar_zone = RectPx::new(bounds.left, top, bounds.right, bounds.bottom);

    MonitorLayout {
        left,
        center,
        right,
        taskbar_zone,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SizePreset;

    fn make_monitor(bounds: RectPx, dpi: u32, is_primary: bool) -> MonitorInfo {
        MonitorInfo {
            hmonitor_raw: 1,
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
    fn layout_primary_1080p_default_two_segments() {
        let mon = make_monitor(RectPx::new(0, 0, 1920, 1080), 96, true);
        let cfg = TaskbarConfig::default();
        let layout = compute_monitor_layout(&mon, &cfg, 140.0, 320.0, 210.0);
        let right = layout.right.expect("right segment should be present");

        assert!(layout.left.is_none());
        assert_eq!(layout.center.width(), 320);
        assert_eq!(layout.center.left, (1920 - 320) / 2);
        assert_eq!(right.right, 1920 - 12);
        assert_eq!(right.width(), 210);
        assert_eq!(layout.center.bottom, 1080 - 8);
        assert_eq!(right.bottom, 1080 - 8);
        assert_eq!(layout.taskbar_zone, RectPx::new(0, layout.center.top, 1920, 1080));
        assert!(!layout.center.intersects(&right));
    }

    #[test]
    fn layout_three_segments_with_left_enabled() {
        let mon = make_monitor(RectPx::new(0, 0, 1920, 1080), 96, true);
        let cfg = TaskbarConfig {
            enable_left_segment: true,
            segment_gap_dip: 8.0,
            ..TaskbarConfig::default()
        };
        let layout = compute_monitor_layout(&mon, &cfg, 140.0, 320.0, 210.0);

        let left = layout.left.expect("left segment should be present");
        let right = layout.right.expect("right segment should be present");
        assert_eq!(left.left, 12);
        assert!(left.right + 8 <= layout.center.left);
        assert!(layout.center.right + 8 <= right.left);
    }

    #[test]
    fn layout_negative_coordinates_secondary_hidpi() {
        let mon = make_monitor(RectPx::new(-1920, 0, 0, 1080), 144, false);
        let cfg = TaskbarConfig::default();
        let layout = compute_monitor_layout(&mon, &cfg, 140.0, 220.0, 210.0);
        let right = layout.right.expect("right segment should be present");

        assert!(layout.center.left >= mon.bounds.left);
        assert!(right.right <= mon.bounds.right);
        assert_eq!(layout.center.width(), 330); // 220 * 1.5
        assert_eq!(layout.center.height(), 69); // 46 * 1.5
        assert_eq!(right.right, -18); // 0 - (12 * 1.5)
        assert!(!layout.center.intersects(&right));
    }

    #[test]
    fn layout_narrow_screen_never_overlaps() {
        let mon = make_monitor(RectPx::new(0, 0, 500, 800), 96, true);
        let cfg = TaskbarConfig {
            enable_left_segment: true,
            segment_gap_dip: 8.0,
            edge_margin_dip: 12.0,
            ..TaskbarConfig::default()
        };
        let layout = compute_monitor_layout(&mon, &cfg, 180.0, 400.0, 220.0);
        let right = layout.right.expect("right segment should be present");

        assert!(right.right <= 500 - 12);
        assert!(layout.center.right + 8 <= right.left);
        assert!(layout.center.width() > 0);
        if let Some(left) = layout.left {
            assert!(left.right + 8 <= layout.center.left);
            assert!(!left.intersects(&layout.center));
        }
        assert!(!layout.center.intersects(&right));
    }

    #[test]
    fn layout_without_right_segment_expands_center_budget() {
        let mon = make_monitor(RectPx::new(0, 0, 1920, 1080), 96, false);
        let cfg = TaskbarConfig::default();
        let layout = compute_monitor_layout(&mon, &cfg, 140.0, 1900.0, 0.0);
        assert!(layout.right.is_none());
        assert_eq!(layout.center.left, 12);
        assert_eq!(layout.center.right, 1920 - 12);
    }

    #[test]
    fn size_presets_scale_monotonically() {
        let s = SizePreset::S.metrics().bar_height_dip;
        let m = SizePreset::M.metrics().bar_height_dip;
        let l = SizePreset::L.metrics().bar_height_dip;
        assert!(s < m && m < l);
    }

    #[test]
    fn layout_zero_desired_left_hides_left_even_when_enabled() {
        let mon = make_monitor(RectPx::new(0, 0, 1920, 1080), 96, true);
        let cfg = TaskbarConfig {
            enable_left_segment: true,
            ..TaskbarConfig::default()
        };
        let layout = compute_monitor_layout(&mon, &cfg, 0.0, 320.0, 210.0);
        assert!(layout.left.is_none());
        assert_eq!(layout.center.width(), 320);
        assert!(layout.right.is_some());
    }

    #[test]
    fn layout_three_segments_symmetric_gaps_across_dpis_and_negative_origin() {
        let cfg = TaskbarConfig {
            enable_left_segment: true,
            segment_gap_dip: 8.0,
            edge_margin_dip: 12.0,
            ..TaskbarConfig::default()
        };

        for dpi in [96u32, 120, 144, 192] {
            let scale = dpi as f32 / 96.0;
            let gap_px = dip_to_px(cfg.segment_gap_dip, scale);
            let mon = make_monitor(RectPx::new(0, 0, 1920, 1080), dpi, true);
            let layout = compute_monitor_layout(&mon, &cfg, 240.0, 620.0, 260.0);
            let left = layout.left.expect("left present");
            let right = layout.right.expect("right present");
            assert!(
                left.right + gap_px <= layout.center.left,
                "left/center gap violated at dpi={dpi}"
            );
            assert!(
                layout.center.right + gap_px <= right.left,
                "center/right gap violated at dpi={dpi}"
            );
            assert!(!left.intersects(&layout.center));
            assert!(!layout.center.intersects(&right));
        }

        // Secondary monitor with negative X coordinates.
        let sec = make_monitor(RectPx::new(-1920, 0, 0, 1080), 120, false);
        let sec_gap = dip_to_px(cfg.segment_gap_dip, sec.scale);
        let sec_layout = compute_monitor_layout(&sec, &cfg, 220.0, 500.0, 210.0);
        let left = sec_layout.left.expect("secondary left present");
        let right = sec_layout.right.expect("secondary right present");
        assert!(left.left >= sec.bounds.left);
        assert!(right.right <= sec.bounds.right);
        assert!(left.right + sec_gap <= sec_layout.center.left);
        assert!(sec_layout.center.right + sec_gap <= right.left);
        assert!(!left.intersects(&sec_layout.center));
        assert!(!sec_layout.center.intersects(&right));

        // Secondary monitor with zero desired_left (e.g. show_on_secondary_monitors = false).
        let sec_no_left = compute_monitor_layout(&sec, &cfg, 0.0, 500.0, 210.0);
        assert!(sec_no_left.left.is_none());
    }
}
