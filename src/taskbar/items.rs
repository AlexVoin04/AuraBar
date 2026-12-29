use std::collections::{HashMap, HashSet};

use crate::config::{CombineMode, MonitorWindowFilter, SizePreset, TaskbarConfig};
use crate::taskbar::window_tracker::TrackedWindow;
use crate::win32::dpi::{dip_to_px, px_to_dip};
use crate::win32::monitor::MonitorInfo;
use crate::win32::window_util::{display_name_from_launch_target, normalize_launch_id};

const MIN_COMPRESSED_BUTTON_DIP: f32 = 18.0;
const SEPARATOR_GAP_DIP: f32 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemButtonKind {
    Start,
    Search,
    TaskView,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupWindowEntry {
    pub hwnd_raw: isize,
    pub title: String,
    pub is_active: bool,
    pub is_minimized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CenterItemKind {
    System(SystemButtonKind),
    PinnedApp {
        exe_path: String,
        app_id: String,
        label: String,
    },
    Window {
        hwnd_raw: isize,
        exe_path: Option<String>,
        launch_command: Option<String>,
        app_id: String,
        title: String,
        is_active: bool,
        is_minimized: bool,
        is_pinned: bool,
    },
    AppGroup {
        app_id: String,
        exe_path: Option<String>,
        launch_command: Option<String>,
        label: String,
        windows: Vec<GroupWindowEntry>,
        is_active: bool,
        is_pinned: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CenterItemLayout {
    pub kind: CenterItemKind,
    /// `[left, top, right, bottom]` in DIP relative to the center segment client origin.
    pub rect_dip: [f32; 4],
    pub show_label: bool,
    pub icon_hwnd_raw: Option<isize>,
    pub icon_exe_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CenterLayoutPlan {
    pub items: Vec<CenterItemLayout>,
    pub separator_x_dip: Option<f32>,
    pub desired_center_dip: f32,
    pub combined_due_to_overflow: bool,
}

/// Computes the maximum width in DIP that the center segment may occupy without
/// overlapping the right (or optional left) segment, matching `compute_monitor_layout`.
pub fn compute_available_center_dip(
    monitor: &MonitorInfo,
    config: &TaskbarConfig,
    desired_left_dip: f32,
    desired_right_dip: f32,
) -> f32 {
    let scale = if monitor.scale > 0.0 {
        monitor.scale
    } else {
        1.0
    };
    let edge_margin = dip_to_px(config.edge_margin_dip, scale).max(0);
    let gap = dip_to_px(config.segment_gap_dip, scale).max(0);

    let inner_left = monitor.bounds.left + edge_margin;
    let inner_right = monitor.bounds.right - edge_margin;
    let usable_w = (inner_right - inner_left).max(1);

    let min_center_w = dip_to_px(48.0, scale).min(usable_w);
    let right_left_opt = if desired_right_dip > 0.0 {
        let raw_right_w = dip_to_px(desired_right_dip, scale).max(1);
        let max_right_w = (usable_w - min_center_w - gap).max(1);
        let right_w = raw_right_w.min(max_right_w);
        Some(inner_right - right_w)
    } else {
        None
    };

    let right_edge_limit = match right_left_opt {
        Some(right_left) => right_left - gap,
        None => inner_right,
    };
    let left_right = if config.enable_left_segment && desired_left_dip > 0.0 {
        let raw_left_w = dip_to_px(desired_left_dip, scale).max(1);
        let max_left_w = (right_edge_limit - inner_left - min_center_w - gap).max(0);
        let left_w = raw_left_w.min(max_left_w);
        if left_w > 0 {
            inner_left + left_w
        } else {
            inner_left
        }
    } else {
        inner_left
    };

    let center_min_left = if config.enable_left_segment && desired_left_dip > 0.0 && left_right > inner_left {
        left_right + gap
    } else {
        inner_left
    };
    let center_max_right = match right_left_opt {
        Some(right_left) => (right_left - gap).max(center_min_left + 1),
        None => inner_right.max(center_min_left + 1),
    };
    let avail_px = (center_max_right - center_min_left)
        .min(monitor.bounds.width().max(1))
        .max(1);

    px_to_dip(avail_px, scale)
}

#[derive(Clone)]
struct AppSlot {
    kind: CenterItemKind,
    is_pinned_only: bool,
    icon_hwnd_raw: Option<isize>,
    icon_exe_path: Option<String>,
}

fn filter_windows_for_monitor<'a>(
    monitor: &MonitorInfo,
    config: &TaskbarConfig,
    windows: &'a [TrackedWindow],
    all_monitor_handles: &[isize],
) -> Vec<&'a TrackedWindow> {
    match config.secondary_monitor_filter {
        MonitorWindowFilter::AllMonitors => windows.iter().collect(),
        MonitorWindowFilter::ThisMonitor => windows
            .iter()
            .filter(|w| {
                if monitor.is_primary {
                    w.monitor_raw == monitor.hmonitor_raw
                        || !all_monitor_handles.contains(&w.monitor_raw)
                } else {
                    w.monitor_raw == monitor.hmonitor_raw
                }
            })
            .collect(),
    }
}

fn build_app_slots(
    pinned_apps: &[String],
    windows: &[&TrackedWindow],
    combine: bool,
) -> Vec<AppSlot> {
    let mut seen_pins = HashSet::new();
    let mut normalized_pins: Vec<(String, String)> = Vec::new();
    for raw in pinned_apps {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let norm = normalize_launch_id(trimmed);
        if !norm.is_empty() && seen_pins.insert(norm.clone()) {
            normalized_pins.push((norm, trimmed.to_string()));
        }
    }

    let pinned_set: HashSet<&str> = normalized_pins.iter().map(|(n, _)| n.as_str()).collect();
    let mut used_hwnds: HashSet<isize> = HashSet::new();
    let mut slots: Vec<AppSlot> = Vec::new();

    // 1. Pinned slots first, merging any open windows with matching app_id in place.
    for (norm_id, raw_path) in &normalized_pins {
        let matching: Vec<&TrackedWindow> = windows
            .iter()
            .copied()
            .filter(|w| &w.app_id == norm_id)
            .collect();

        if matching.is_empty() {
            slots.push(AppSlot {
                kind: CenterItemKind::PinnedApp {
                    exe_path: raw_path.clone(),
                    app_id: norm_id.clone(),
                    label: display_name_from_launch_target(raw_path),
                },
                is_pinned_only: true,
                icon_hwnd_raw: None,
                icon_exe_path: Some(raw_path.clone()),
            });
            continue;
        }

        for w in &matching {
            used_hwnds.insert(w.hwnd_raw);
        }

        if combine && matching.len() >= 2 {
            let entries: Vec<GroupWindowEntry> = matching
                .iter()
                .map(|w| GroupWindowEntry {
                    hwnd_raw: w.hwnd_raw,
                    title: w.title.clone(),
                    is_active: w.is_active,
                    is_minimized: w.is_minimized,
                })
                .collect();
            let is_active = matching.iter().any(|w| w.is_active);
            let rep = matching
                .iter()
                .copied()
                .find(|w| w.is_active)
                .unwrap_or(matching[0]);
            let label = display_name_from_launch_target(raw_path);
            slots.push(AppSlot {
                kind: CenterItemKind::AppGroup {
                    app_id: norm_id.clone(),
                    exe_path: rep.exe_path.clone().or_else(|| Some(raw_path.clone())),
                    launch_command: rep
                        .launch_command
                        .clone()
                        .or_else(|| Some(raw_path.clone())),
                    label,
                    windows: entries,
                    is_active,
                    is_pinned: true,
                },
                is_pinned_only: false,
                icon_hwnd_raw: Some(rep.hwnd_raw),
                icon_exe_path: rep.exe_path.clone().or_else(|| Some(raw_path.clone())),
            });
        } else {
            for w in matching {
                slots.push(AppSlot {
                    kind: CenterItemKind::Window {
                        hwnd_raw: w.hwnd_raw,
                        exe_path: w.exe_path.clone().or_else(|| Some(raw_path.clone())),
                        launch_command: w
                            .launch_command
                            .clone()
                            .or_else(|| Some(raw_path.clone())),
                        app_id: w.app_id.clone(),
                        title: w.title.clone(),
                        is_active: w.is_active,
                        is_minimized: w.is_minimized,
                        is_pinned: true,
                    },
                    is_pinned_only: false,
                    icon_hwnd_raw: Some(w.hwnd_raw),
                    icon_exe_path: w.exe_path.clone().or_else(|| Some(raw_path.clone())),
                });
            }
        }
    }

    // 2. Remaining non-pinned windows in stable order_seq order.
    if combine {
        let mut group_order: Vec<String> = Vec::new();
        let mut grouped: HashMap<String, Vec<&TrackedWindow>> = HashMap::new();
        for &w in windows {
            if used_hwnds.contains(&w.hwnd_raw) {
                continue;
            }
            let entry = grouped.entry(w.app_id.clone()).or_insert_with(|| {
                group_order.push(w.app_id.clone());
                Vec::new()
            });
            entry.push(w);
        }

        for app_id in group_order {
            let group = grouped.remove(&app_id).unwrap_or_default();
            if group.len() == 1 {
                let w = group[0];
                slots.push(AppSlot {
                    kind: CenterItemKind::Window {
                        hwnd_raw: w.hwnd_raw,
                        exe_path: w.exe_path.clone(),
                        launch_command: w.launch_command.clone(),
                        app_id: w.app_id.clone(),
                        title: w.title.clone(),
                        is_active: w.is_active,
                        is_minimized: w.is_minimized,
                        is_pinned: pinned_set.contains(w.app_id.as_str()),
                    },
                    is_pinned_only: false,
                    icon_hwnd_raw: Some(w.hwnd_raw),
                    icon_exe_path: w.exe_path.clone(),
                });
            } else if !group.is_empty() {
                let entries: Vec<GroupWindowEntry> = group
                    .iter()
                    .map(|w| GroupWindowEntry {
                        hwnd_raw: w.hwnd_raw,
                        title: w.title.clone(),
                        is_active: w.is_active,
                        is_minimized: w.is_minimized,
                    })
                    .collect();
                let is_active = group.iter().any(|w| w.is_active);
                let rep = group
                    .iter()
                    .copied()
                    .find(|w| w.is_active)
                    .unwrap_or(group[0]);
                let label = rep
                    .launch_command
                    .as_deref()
                    .or(rep.exe_path.as_deref())
                    .map(display_name_from_launch_target)
                    .unwrap_or_else(|| rep.title.clone());
                slots.push(AppSlot {
                    kind: CenterItemKind::AppGroup {
                        app_id,
                        exe_path: rep.exe_path.clone(),
                        launch_command: rep.launch_command.clone(),
                        label,
                        windows: entries,
                        is_active,
                        is_pinned: false,
                    },
                    is_pinned_only: false,
                    icon_hwnd_raw: Some(rep.hwnd_raw),
                    icon_exe_path: rep.exe_path.clone(),
                });
            }
        }
    } else {
        for &w in windows {
            if used_hwnds.contains(&w.hwnd_raw) {
                continue;
            }
            slots.push(AppSlot {
                kind: CenterItemKind::Window {
                    hwnd_raw: w.hwnd_raw,
                    exe_path: w.exe_path.clone(),
                    launch_command: w.launch_command.clone(),
                    app_id: w.app_id.clone(),
                    title: w.title.clone(),
                    is_active: w.is_active,
                    is_minimized: w.is_minimized,
                    is_pinned: pinned_set.contains(w.app_id.as_str()),
                },
                is_pinned_only: false,
                icon_hwnd_raw: Some(w.hwnd_raw),
                icon_exe_path: w.exe_path.clone(),
            });
        }
    }

    slots
}

fn has_combinable_app(windows: &[&TrackedWindow]) -> bool {
    let mut seen: HashSet<&str> = HashSet::new();
    for w in windows {
        if !seen.insert(w.app_id.as_str()) {
            return true;
        }
    }
    false
}

fn labeled_widths(preset: SizePreset) -> (f32, f32) {
    match preset {
        SizePreset::S => (144.0, 88.0),
        SizePreset::M => (168.0, 100.0),
        SizePreset::L => (192.0, 116.0),
    }
}

fn measure_total_width(
    pad_x: f32,
    spacing: f32,
    compact_w: f32,
    labeled_w: f32,
    show_labels: bool,
    slots: &[AppSlot],
) -> f32 {
    let sys_count = 3usize;
    let mut width = pad_x * 2.0 + sys_count as f32 * compact_w + (sys_count - 1) as f32 * spacing;
    if !slots.is_empty() {
        width += SEPARATOR_GAP_DIP;
        for (idx, slot) in slots.iter().enumerate() {
            if idx > 0 {
                width += spacing;
            }
            let item_w = if show_labels && !slot.is_pinned_only {
                labeled_w
            } else {
                compact_w
            };
            width += item_w;
        }
    }
    width
}

/// Builds the complete pure DIP layout plan for a monitor's center segment, including
/// system buttons, pinned apps, open windows, and "Combine when full" overflow logic.
pub fn build_center_items(
    monitor: &MonitorInfo,
    config: &TaskbarConfig,
    windows: &[TrackedWindow],
    all_monitor_handles: &[isize],
    desired_left_dip: f32,
    desired_right_dip: f32,
) -> CenterLayoutPlan {
    let metrics = config.size_preset.metrics();
    let bar_h = metrics.bar_height_dip;
    let pad_x = metrics.padding_x_dip;
    let spacing = metrics.item_spacing_dip;
    let compact_w = (bar_h - 6.0).max(32.0);
    let (labeled_ideal_w, labeled_min_w) = labeled_widths(config.size_preset);

    let (combine_mode, base_show_labels) = if monitor.is_primary {
        (config.primary_combine_mode, config.primary_show_labels)
    } else {
        (config.secondary_combine_mode, config.secondary_show_labels)
    };

    let available_dip =
        compute_available_center_dip(monitor, config, desired_left_dip, desired_right_dip);
    let filtered = filter_windows_for_monitor(monitor, config, windows, all_monitor_handles);

    let mut combined_due_to_overflow = false;
    let slots = match combine_mode {
        CombineMode::Never => build_app_slots(&config.pinned_apps, &filtered, false),
        CombineMode::Always => build_app_slots(&config.pinned_apps, &filtered, true),
        CombineMode::WhenFull => {
            let uncombined = build_app_slots(&config.pinned_apps, &filtered, false);
            let uncombined_total = measure_total_width(
                pad_x,
                spacing,
                compact_w,
                labeled_ideal_w,
                base_show_labels,
                &uncombined,
            );
            if uncombined_total > available_dip && has_combinable_app(&filtered) {
                combined_due_to_overflow = true;
                build_app_slots(&config.pinned_apps, &filtered, true)
            } else {
                uncombined
            }
        }
    };

    let mut show_labels = base_show_labels;
    let mut active_labeled_w = labeled_ideal_w;
    let mut active_compact_w = compact_w;
    let mut active_spacing = spacing;
    let mut active_pad_x = pad_x;
    let mut sep_gap = if slots.is_empty() {
        0.0
    } else {
        SEPARATOR_GAP_DIP
    };

    let total_for = |px: f32, sp: f32, sg: f32, cw: f32, lw: f32, labels: bool| -> f32 {
        let mut w = px * 2.0 + 3.0 * cw + 2.0 * sp;
        if !slots.is_empty() {
            w += sg;
            for (i, s) in slots.iter().enumerate() {
                if i > 0 {
                    w += sp;
                }
                w += if labels && !s.is_pinned_only { lw } else { cw };
            }
        }
        w
    };

    let mut total = total_for(
        active_pad_x,
        active_spacing,
        sep_gap,
        active_compact_w,
        active_labeled_w,
        show_labels,
    );

    // Step 1: shrink labeled buttons evenly down to `labeled_min_w`.
    if total > available_dip && show_labels {
        let labeled_count = slots.iter().filter(|s| !s.is_pinned_only).count();
        if labeled_count > 0 {
            let fixed = total - (labeled_count as f32 * active_labeled_w);
            let fit_w = (available_dip - fixed) / labeled_count as f32;
            if fit_w >= labeled_min_w {
                active_labeled_w = fit_w;
                total = available_dip;
            } else {
                // Step 2: drop labels to reclaim horizontal space.
                show_labels = false;
                total = total_for(
                    active_pad_x,
                    active_spacing,
                    sep_gap,
                    active_compact_w,
                    active_labeled_w,
                    false,
                );
            }
        }
    }

    // Step 3: uniformly compress compact button widths if still overflowing (e.g. narrow screen).
    if total > available_dip {
        let total_items = 3 + slots.len();
        let gaps_count = 2 + slots.len().saturating_sub(1);
        let min_pad = active_pad_x.min(4.0);
        let min_spacing = active_spacing.min(2.0);
        let min_sep = if slots.is_empty() {
            0.0
        } else {
            sep_gap.min(4.0)
        };
        active_pad_x = min_pad;
        active_spacing = min_spacing;
        sep_gap = min_sep;

        let chrome = active_pad_x * 2.0 + sep_gap + gaps_count as f32 * active_spacing;
        let fit_item_w = ((available_dip - chrome) / total_items as f32).max(MIN_COMPRESSED_BUTTON_DIP);
        active_compact_w = fit_item_w.min(active_compact_w);
        total = total_for(
            active_pad_x,
            active_spacing,
            sep_gap,
            active_compact_w,
            active_labeled_w,
            false,
        );
    }

    let item_top = 3.0;
    let item_bottom = (bar_h - 3.0).max(item_top + 12.0);
    let mut cursor_x = active_pad_x;
    let mut items = Vec::with_capacity(3 + slots.len());

    for (i, sys_kind) in [
        SystemButtonKind::Start,
        SystemButtonKind::Search,
        SystemButtonKind::TaskView,
    ]
    .into_iter()
    .enumerate()
    {
        if i > 0 {
            cursor_x += active_spacing;
        }
        items.push(CenterItemLayout {
            kind: CenterItemKind::System(sys_kind),
            rect_dip: [cursor_x, item_top, cursor_x + active_compact_w, item_bottom],
            show_label: false,
            icon_hwnd_raw: None,
            icon_exe_path: None,
        });
        cursor_x += active_compact_w;
    }

    let separator_x_dip = if !slots.is_empty() {
        let sep_x = cursor_x + sep_gap * 0.5;
        cursor_x += sep_gap;
        for (idx, slot) in slots.into_iter().enumerate() {
            if idx > 0 {
                cursor_x += active_spacing;
            }
            let item_show_label = show_labels && !slot.is_pinned_only;
            let w = if item_show_label {
                active_labeled_w
            } else {
                active_compact_w
            };
            items.push(CenterItemLayout {
                kind: slot.kind,
                rect_dip: [cursor_x, item_top, cursor_x + w, item_bottom],
                show_label: item_show_label,
                icon_hwnd_raw: slot.icon_hwnd_raw,
                icon_exe_path: slot.icon_exe_path,
            });
            cursor_x += w;
        }
        Some(sep_x)
    } else {
        None
    };

    let desired_center_dip = total.min(available_dip).max(48.0_f32.min(available_dip));

    CenterLayoutPlan {
        items,
        separator_x_dip,
        desired_center_dip,
        combined_due_to_overflow,
    }
}

/// Returns the index of the center item containing `(x_dip, y_dip)`, if any.
pub fn hit_test_center_item(items: &[CenterItemLayout], x_dip: f32, y_dip: f32) -> Option<usize> {
    items.iter().position(|item| {
        let [l, t, r, b] = item.rect_dip;
        x_dip >= l && x_dip < r && y_dip >= t && y_dip < b
    })
}

/// Pure helper determining whether a `CenterItemLayout` should render its active highlight and
/// bottom accent pill given the monitor's currently active system button (`Start` / `Search` / `TaskView`).
pub fn is_center_item_active(
    item: &CenterItemLayout,
    active_system_button: Option<SystemButtonKind>,
) -> bool {
    match &item.kind {
        CenterItemKind::System(sys_kind) => active_system_button == Some(*sys_kind),
        CenterItemKind::Window { is_active, .. } | CenterItemKind::AppGroup { is_active, .. } => {
            *is_active
        }
        CenterItemKind::PinnedApp { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskbar::layout::compute_monitor_layout;
    use crate::win32::monitor::RectPx;

    fn make_monitor(hmon: isize, bounds: RectPx, dpi: u32, is_primary: bool) -> MonitorInfo {
        MonitorInfo {
            hmonitor_raw: hmon,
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

    fn make_win(hwnd: isize, app: &str, title: &str, mon: isize, seq: u64) -> TrackedWindow {
        let exe = format!("C:\\Apps\\{app}.exe");
        TrackedWindow {
            hwnd_raw: hwnd,
            title: title.to_string(),
            class_name: "TestClass".to_string(),
            pid: hwnd as u32,
            app_id: normalize_launch_id(&exe),
            launch_command: Some(exe.clone()),
            exe_path: Some(exe),
            monitor_raw: mon,
            is_minimized: false,
            is_active: seq == 1,
            order_seq: seq,
        }
    }

    #[test]
    fn primary_default_fits_uncombined_with_labels() {
        let mon = make_monitor(1, RectPx::new(0, 0, 1920, 1080), 96, true);
        let cfg = TaskbarConfig::default();
        let wins = vec![
            make_win(10, "chrome", "Tab 1", 1, 1),
            make_win(11, "chrome", "Tab 2", 1, 2),
            make_win(12, "code", "AuraBar", 1, 3),
        ];

        let plan = build_center_items(&mon, &cfg, &wins, &[1], 140.0, 210.0);
        assert!(!plan.combined_due_to_overflow);
        assert!(plan.separator_x_dip.is_some());
        assert_eq!(plan.items.len(), 3 + 3);
        assert!(plan.items[3..].iter().all(|i| i.show_label));
        assert!(
            matches!(plan.items[0].kind, CenterItemKind::System(SystemButtonKind::Start))
        );
        assert!(
            matches!(plan.items[1].kind, CenterItemKind::System(SystemButtonKind::Search))
        );
        assert!(
            matches!(plan.items[2].kind, CenterItemKind::System(SystemButtonKind::TaskView))
        );
    }

    #[test]
    fn primary_overflow_triggers_combine_when_full() {
        let mon = make_monitor(1, RectPx::new(0, 0, 1280, 720), 96, true);
        let cfg = TaskbarConfig::default(); // primary_combine_mode = WhenFull
        let wins: Vec<TrackedWindow> = (0..8)
            .map(|i| {
                let app = if i < 4 { "chrome" } else { "code" };
                make_win(100 + i, app, &format!("Window {i}"), 1, (i + 1) as u64)
            })
            .collect();

        let avail = compute_available_center_dip(&mon, &cfg, 140.0, 210.0);
        let plan = build_center_items(&mon, &cfg, &wins, &[1], 140.0, 210.0);
        assert!(plan.combined_due_to_overflow);
        assert!(plan.desired_center_dip <= avail + 0.01);

        let app_items = &plan.items[3..];
        assert_eq!(app_items.len(), 2);
        match &app_items[0].kind {
            CenterItemKind::AppGroup { windows, .. } => assert_eq!(windows.len(), 4),
            other => panic!("expected AppGroup, got {other:?}"),
        }
        match &app_items[1].kind {
            CenterItemKind::AppGroup { windows, .. } => assert_eq!(windows.len(), 4),
            other => panic!("expected AppGroup, got {other:?}"),
        }

        // Dynamic layout must never overlap right segment.
        let layout = compute_monitor_layout(&mon, &cfg, 140.0, plan.desired_center_dip, 210.0);
        let right = layout.right.expect("right segment should exist");
        assert!(layout.center.right + 8 <= right.left);
        assert!(!layout.center.intersects(&right));
    }

    #[test]
    fn combine_never_keeps_individual_windows_and_fits_layout() {
        let mon = make_monitor(1, RectPx::new(0, 0, 1024, 768), 96, true);
        let cfg = TaskbarConfig {
            primary_combine_mode: CombineMode::Never,
            ..TaskbarConfig::default()
        };
        let wins: Vec<TrackedWindow> = (0..6)
            .map(|i| make_win(100 + i, "chrome", &format!("Win {i}"), 1, (i + 1) as u64))
            .collect();

        let plan = build_center_items(&mon, &cfg, &wins, &[1], 140.0, 210.0);
        assert!(!plan.combined_due_to_overflow);
        assert_eq!(plan.items.len(), 3 + 6);
        assert!(plan.items[3..]
            .iter()
            .all(|i| matches!(i.kind, CenterItemKind::Window { .. })));

        let layout = compute_monitor_layout(&mon, &cfg, 140.0, plan.desired_center_dip, 210.0);
        let right = layout.right.expect("right segment should exist");
        assert!(!layout.center.intersects(&right));
    }

    #[test]
    fn combine_always_groups_even_with_ample_width() {
        let mon = make_monitor(1, RectPx::new(0, 0, 2560, 1440), 96, true);
        let cfg = TaskbarConfig {
            primary_combine_mode: CombineMode::Always,
            ..TaskbarConfig::default()
        };
        let wins = vec![
            make_win(10, "chrome", "Tab 1", 1, 1),
            make_win(11, "chrome", "Tab 2", 1, 2),
        ];

        let plan = build_center_items(&mon, &cfg, &wins, &[1], 140.0, 210.0);
        assert_eq!(plan.items.len(), 4);
        assert!(matches!(plan.items[3].kind, CenterItemKind::AppGroup { .. }));
    }

    #[test]
    fn secondary_monitor_defaults_to_icon_only_never_combine_and_filters() {
        let sec = make_monitor(2, RectPx::new(1920, 0, 3840, 1080), 96, false);
        let mut cfg = TaskbarConfig::default();
        let wins = vec![
            make_win(10, "chrome", "Primary Only", 1, 1),
            make_win(20, "code", "Sec 1", 2, 2),
            make_win(21, "code", "Sec 2", 2, 3),
        ];

        let plan = build_center_items(&sec, &cfg, &wins, &[1, 2], 140.0, 210.0);
        assert!(!plan.combined_due_to_overflow);
        assert_eq!(plan.items.len(), 3 + 2);
        assert!(plan.items[3..].iter().all(|i| !i.show_label));
        assert!(plan.items[3..]
            .iter()
            .all(|i| matches!(i.kind, CenterItemKind::Window { .. })));

        cfg.secondary_monitor_filter = MonitorWindowFilter::AllMonitors;
        let all_plan = build_center_items(&sec, &cfg, &wins, &[1, 2], 140.0, 210.0);
        assert_eq!(all_plan.items.len(), 3 + 3);
    }

    #[test]
    fn pinned_apps_merge_without_duplication_and_preserve_order() {
        let mon = make_monitor(1, RectPx::new(0, 0, 1920, 1080), 96, true);
        let cfg = TaskbarConfig {
            pinned_apps: vec![
                "C:\\Apps\\notepad.exe".to_string(),
                "C:\\Apps\\code.exe".to_string(),
            ],
            ..TaskbarConfig::default()
        };
        let wins = vec![
            make_win(10, "chrome", "Browser", 1, 1),
            make_win(11, "code", "Project", 1, 2),
        ];

        let plan = build_center_items(&mon, &cfg, &wins, &[1], 140.0, 210.0);
        assert_eq!(plan.items.len(), 3 + 3); // notepad (pinned), code (merged), chrome (open)

        match &plan.items[3].kind {
            CenterItemKind::PinnedApp { label, .. } => assert_eq!(label, "notepad"),
            other => panic!("expected PinnedApp notepad, got {other:?}"),
        }
        assert!(!plan.items[3].show_label);

        match &plan.items[4].kind {
            CenterItemKind::Window {
                hwnd_raw,
                is_pinned,
                ..
            } => {
                assert_eq!(*hwnd_raw, 11);
                assert!(*is_pinned);
            }
            other => panic!("expected merged Window code, got {other:?}"),
        }

        match &plan.items[5].kind {
            CenterItemKind::Window {
                hwnd_raw,
                is_pinned,
                ..
            } => {
                assert_eq!(*hwnd_raw, 10);
                assert!(!*is_pinned);
            }
            other => panic!("expected open Window chrome, got {other:?}"),
        }
    }

    #[test]
    fn hit_test_matches_expected_button() {
        let mon = make_monitor(1, RectPx::new(0, 0, 1920, 1080), 96, true);
        let cfg = TaskbarConfig::default();
        let plan = build_center_items(&mon, &cfg, &[], &[1], 140.0, 210.0);
        let [l, t, r, b] = plan.items[1].rect_dip;
        let cx = (l + r) * 0.5;
        let cy = (t + b) * 0.5;
        assert_eq!(hit_test_center_item(&plan.items, cx, cy), Some(1));
        assert_eq!(hit_test_center_item(&plan.items, -5.0, cy), None);
    }

    #[test]
    fn git_bash_launch_command_merges_with_pinned_entry() {
        let mon = make_monitor(1, RectPx::new(0, 0, 1920, 1080), 96, true);
        let cfg = TaskbarConfig {
            pinned_apps: vec!["\"C:\\Program Files\\Git\\git-bash.exe\"".to_string()],
            ..TaskbarConfig::default()
        };
        let git_bash = TrackedWindow {
            hwnd_raw: 77,
            title: "MINGW64:~".to_string(),
            class_name: "mintty".to_string(),
            pid: 77,
            exe_path: Some("C:\\Program Files\\Git\\usr\\bin\\mintty.exe".to_string()),
            launch_command: Some("C:\\Program Files\\Git\\git-bash.exe".to_string()),
            app_id: normalize_launch_id("C:\\Program Files\\Git\\git-bash.exe"),
            monitor_raw: 1,
            is_minimized: false,
            is_active: true,
            order_seq: 1,
        };

        let plan = build_center_items(&mon, &cfg, &[git_bash], &[1], 140.0, 210.0);
        assert_eq!(plan.items.len(), 4);
        match &plan.items[3].kind {
            CenterItemKind::Window {
                hwnd_raw,
                is_pinned,
                launch_command,
                ..
            } => {
                assert_eq!(*hwnd_raw, 77);
                assert!(*is_pinned);
                assert_eq!(
                    launch_command.as_deref(),
                    Some("C:\\Program Files\\Git\\git-bash.exe")
                );
            }
            other => panic!("expected merged Git Bash window, got {other:?}"),
        }
    }

    #[test]
    fn active_shell_overlay_highlights_exact_system_button_in_center_items() {
        use crate::shyness::occlusion::ActiveShellOverlay;
        use crate::taskbar::overlay_to_system_button;

        let hmon: isize = 55_051_421;
        let mon = make_monitor(hmon, RectPx::new(0, 0, 1920, 1080), 96, true);
        let cfg = TaskbarConfig::default();
        let plan = build_center_items(&mon, &cfg, &[], &[hmon], 140.0, 210.0);

        assert_eq!(plan.items.len(), 3);
        assert_eq!(plan.items[0].kind, CenterItemKind::System(SystemButtonKind::Start));
        assert_eq!(plan.items[1].kind, CenterItemKind::System(SystemButtonKind::Search));
        assert_eq!(plan.items[2].kind, CenterItemKind::System(SystemButtonKind::TaskView));

        let eval_states = |overlay: ActiveShellOverlay| -> [bool; 3] {
            let active_btn = if overlay.applies_to_monitor(hmon) {
                overlay_to_system_button(overlay)
            } else {
                None
            };
            [
                is_center_item_active(&plan.items[0], active_btn),
                is_center_item_active(&plan.items[1], active_btn),
                is_center_item_active(&plan.items[2], active_btn),
            ]
        };

        assert_eq!(eval_states(ActiveShellOverlay::None), [false, false, false]);
        assert_eq!(
            eval_states(ActiveShellOverlay::Start { hmonitor_raw: hmon }),
            [true, false, false]
        );
        assert_eq!(
            eval_states(ActiveShellOverlay::Search { hmonitor_raw: hmon }),
            [false, true, false]
        );
        assert_eq!(eval_states(ActiveShellOverlay::TaskView), [false, false, true]);
        // Overlay active on another monitor must NOT highlight buttons on this monitor.
        assert_eq!(
            eval_states(ActiveShellOverlay::Start { hmonitor_raw: 999 }),
            [false, false, false]
        );
    }

    #[test]
    fn multi_monitor_filter_applies_symmetrically_without_pin_duplicates() {
        let mon_a = make_monitor(1, RectPx::new(0, 0, 1920, 1080), 96, true);
        let mon_b = make_monitor(2, RectPx::new(-1920, 0, 0, 1080), 96, false);
        let all_mons = [mon_a.hmonitor_raw, mon_b.hmonitor_raw];

        // One pinned app (`code.exe`) opened ONLY on secondary monitor `mon_b` (and active there),
        // plus distinct windows on `mon_a` and `mon_b`.
        let mut win_a1 = make_win(101, "chrome", "Primary Chrome 1", mon_a.hmonitor_raw, 1);
        win_a1.is_active = false;
        let mut win_a2 = make_win(102, "chrome", "Primary Chrome 2", mon_a.hmonitor_raw, 2);
        win_a2.is_active = false;
        let mut win_b_pinned = make_win(201, "code", "AuraBar Workspace", mon_b.hmonitor_raw, 3);
        win_b_pinned.is_active = true;
        let mut win_b_other = make_win(202, "notepad", "Notes", mon_b.hmonitor_raw, 4);
        win_b_other.is_active = false;
        let wins = vec![win_a1, win_a2, win_b_pinned, win_b_other];

        let mut cfg = TaskbarConfig {
            pinned_apps: vec!["C:\\Apps\\code.exe".to_string()],
            primary_combine_mode: CombineMode::Always,
            primary_show_labels: true,
            secondary_combine_mode: CombineMode::Never,
            secondary_show_labels: false,
            secondary_monitor_filter: MonitorWindowFilter::ThisMonitor,
            ..TaskbarConfig::default()
        };

        // 1. ThisMonitor: mon_a sees only mon_a windows (+ unlaunched PinnedApp for `code`),
        //    mon_b sees only mon_b windows (with `code` merged in place).
        let plan_a_this = build_center_items(&mon_a, &cfg, &wins, &all_mons, 140.0, 210.0);
        let plan_b_this = build_center_items(&mon_b, &cfg, &wins, &all_mons, 140.0, 210.0);

        let app_a_this = &plan_a_this.items[3..];
        assert_eq!(app_a_this.len(), 2); // PinnedApp(code) + AppGroup(chrome x2)
        assert!(matches!(
            app_a_this[0].kind,
            CenterItemKind::PinnedApp { .. }
        ));
        assert!(matches!(
            &app_a_this[1].kind,
            CenterItemKind::AppGroup { windows, is_active: false, .. } if windows.len() == 2
        ));

        let app_b_this = &plan_b_this.items[3..];
        assert_eq!(app_b_this.len(), 2); // Window(code, pinned, active) + Window(notepad)
        assert!(matches!(
            app_b_this[0].kind,
            CenterItemKind::Window {
                hwnd_raw: 201,
                is_pinned: true,
                is_active: true,
                ..
            }
        ));
        assert!(matches!(
            app_b_this[1].kind,
            CenterItemKind::Window {
                hwnd_raw: 202,
                is_pinned: false,
                is_active: false,
                ..
            }
        ));

        // 2. AllMonitors: BOTH mon_a (primary) and mon_b (secondary) show windows from BOTH
        //    monitors, merge the pinned app without duplication, preserve each monitor's own
        //    combine/label settings, and highlight the active window on both monitors.
        cfg.secondary_monitor_filter = MonitorWindowFilter::AllMonitors;
        let plan_a_all = build_center_items(&mon_a, &cfg, &wins, &all_mons, 140.0, 210.0);
        let plan_b_all = build_center_items(&mon_b, &cfg, &wins, &all_mons, 140.0, 210.0);

        // Primary (`mon_a`): CombineMode::Always + labels -> code (merged pinned Window),
        // chrome (AppGroup of 2), notepad (Window).
        let app_a_all = &plan_a_all.items[3..];
        assert_eq!(app_a_all.len(), 3);
        assert!(
            !app_a_all
                .iter()
                .any(|it| matches!(it.kind, CenterItemKind::PinnedApp { .. })),
            "pinned app opened on mon_b must merge on mon_a without duplication"
        );
        assert!(matches!(
            app_a_all[0].kind,
            CenterItemKind::Window {
                hwnd_raw: 201,
                is_pinned: true,
                is_active: true,
                ..
            }
        ));
        assert!(is_center_item_active(&app_a_all[0], None));
        assert!(app_a_all[0].show_label);
        assert!(matches!(
            &app_a_all[1].kind,
            CenterItemKind::AppGroup { windows, .. } if windows.len() == 2
        ));
        assert!(matches!(
            app_a_all[2].kind,
            CenterItemKind::Window { hwnd_raw: 202, .. }
        ));

        // Secondary (`mon_b`): CombineMode::Never + no labels -> code (merged pinned Window),
        // chrome 1, chrome 2, notepad (4 individual Window items, no duplicates).
        let app_b_all = &plan_b_all.items[3..];
        assert_eq!(app_b_all.len(), 4);
        assert!(
            !app_b_all
                .iter()
                .any(|it| matches!(it.kind, CenterItemKind::PinnedApp { .. })),
            "pinned app must not duplicate on mon_b"
        );
        assert!(app_b_all.iter().all(|it| !it.show_label));
        assert!(matches!(
            app_b_all[0].kind,
            CenterItemKind::Window {
                hwnd_raw: 201,
                is_pinned: true,
                is_active: true,
                ..
            }
        ));
        assert!(is_center_item_active(&app_b_all[0], None));
        let b_hwnds: Vec<isize> = app_b_all
            .iter()
            .filter_map(|it| match it.kind {
                CenterItemKind::Window { hwnd_raw, .. } => Some(hwnd_raw),
                _ => None,
            })
            .collect();
        assert_eq!(b_hwnds, vec![201, 101, 102, 202]);

        // Dynamic center width never overlaps right segment on either monitor (including negative-X DISPLAY2).
        for (mon, plan) in [(&mon_a, &plan_a_all), (&mon_b, &plan_b_all)] {
            let layout = compute_monitor_layout(mon, &cfg, 140.0, plan.desired_center_dip, 210.0);
            let right = layout.right.expect("right segment should exist");
            assert!(!layout.center.intersects(&right));
        }
    }
}
