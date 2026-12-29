//! Pure deterministic DIP geometry, scrolling, slider math, and hit-testing for the settings UI.

use crate::settings_ui::controls::{ContentItem, ControlKind, SettingId, SettingsSection};
use crate::win32::monitor::RectPx;

pub const SETTINGS_CLIENT_WIDTH_DIP: f32 = 760.0;
pub const SETTINGS_CLIENT_HEIGHT_DIP: f32 = 560.0;
pub const SIDEBAR_WIDTH_DIP: f32 = 196.0;
pub const CONTENT_HEADER_HEIGHT_DIP: f32 = 68.0;
pub const CONTENT_PAD_X_DIP: f32 = 18.0;
pub const CONTENT_PAD_Y_DIP: f32 = 14.0;
pub const SCROLLBAR_GUTTER_DIP: f32 = 12.0;
pub const CARD_GAP_DIP: f32 = 8.0;
pub const CARD_PAD_X_DIP: f32 = 14.0;
pub const CARD_TEXT_CONTROL_GAP_DIP: f32 = 16.0;
pub const WHEEL_SCROLL_STEP_DIP: f32 = 44.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectDip {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl RectDip {
    pub const fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn width(&self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    pub fn height(&self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn offset_y(&self, dy: f32) -> Self {
        Self {
            left: self.left,
            top: self.top + dy,
            right: self.right,
            bottom: self.bottom + dy,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NavItemLayout {
    pub section: SettingsSection,
    pub rect: RectDip,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderChipLayout {
    pub chip_rect: RectDip,
    pub left_btn: RectDip,
    pub label_rect: RectDip,
    pub right_btn: RectDip,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ControlLayout {
    Toggle {
        track: RectDip,
    },
    Segmented {
        frame: RectDip,
        segments: Vec<RectDip>,
    },
    Stepper {
        frame: RectDip,
        prev_btn: RectDip,
        label_rect: RectDip,
        next_btn: RectDip,
    },
    Slider {
        value_rect: RectDip,
        minus_btn: RectDip,
        track_rect: RectDip,
        track_hit_rect: RectDip,
        plus_btn: RectDip,
    },
    ColorPicker {
        hex_rect: RectDip,
        swatches: Vec<RectDip>,
    },
    OrderList {
        chips: Vec<OrderChipLayout>,
    },
    ActionButton {
        button: RectDip,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlacedItem {
    pub index: usize,
    pub rect: RectDip,
    pub text_rect: RectDip,
    pub control_layout: Option<ControlLayout>,
}

/// Complete deterministic layout computed for the current client size and section items.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsLayout {
    pub client_width_dip: f32,
    pub client_height_dip: f32,
    pub sidebar_rect: RectDip,
    pub header_rect: RectDip,
    pub viewport_rect: RectDip,
    pub nav_items: Vec<NavItemLayout>,
    pub placed_items: Vec<PlacedItem>,
    pub content_height_dip: f32,
}

/// Semantic target returned by pure hit-testing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HitTarget {
    NavSection(SettingsSection),
    Toggle(SettingId),
    SegmentOption {
        id: SettingId,
        index: usize,
    },
    StepperPrev(SettingId),
    StepperNext(SettingId),
    SliderMinus {
        id: SettingId,
        current: f32,
        min: f32,
        max: f32,
        step: f32,
    },
    SliderPlus {
        id: SettingId,
        current: f32,
        min: f32,
        max: f32,
        step: f32,
    },
    SliderTrack {
        id: SettingId,
        track_left: f32,
        track_right: f32,
        min: f32,
        max: f32,
        step: f32,
    },
    ColorSwatch {
        id: SettingId,
        preset_idx: usize,
    },
    OrderMoveLeft {
        id: SettingId,
        index: usize,
    },
    OrderMoveRight {
        id: SettingId,
        index: usize,
    },
    ActionButton(SettingId),
}

impl HitTarget {
    /// Coarse hover key used to avoid redundant repaints when moving inside the same control.
    pub fn hover_key(&self) -> (u8, usize) {
        match *self {
            Self::NavSection(sec) => (1, sec as usize),
            Self::Toggle(id) => (2, id as usize),
            Self::SegmentOption { id, index } => (3, (id as usize) * 16 + index),
            Self::StepperPrev(id) => (4, id as usize),
            Self::StepperNext(id) => (5, id as usize),
            Self::SliderMinus { id, .. } => (6, id as usize),
            Self::SliderPlus { id, .. } => (7, id as usize),
            Self::SliderTrack { id, .. } => (8, id as usize),
            Self::ColorSwatch { id, preset_idx } => (9, (id as usize) * 32 + preset_idx),
            Self::ActionButton(id) => (10, id as usize),
            Self::OrderMoveLeft { id, index } => (11, (id as usize) * 16 + index),
            Self::OrderMoveRight { id, index } => (12, (id as usize) * 16 + index),
        }
    }
}

/// Clamps vertical scroll offset to `[0.0, max_scroll]`.
pub fn clamp_scroll_offset(
    scroll_dip: f32,
    content_height_dip: f32,
    viewport_height_dip: f32,
) -> f32 {
    if !scroll_dip.is_finite() {
        return 0.0;
    }
    let max_scroll = (content_height_dip - viewport_height_dip).max(0.0);
    scroll_dip.clamp(0.0, max_scroll)
}

/// Applies mouse-wheel notches (`delta_notches > 0` scrolls up) and clamps cleanly.
pub fn apply_wheel_scroll(
    current_scroll_dip: f32,
    delta_notches: f32,
    content_height_dip: f32,
    viewport_height_dip: f32,
) -> f32 {
    let next = current_scroll_dip - delta_notches * WHEEL_SCROLL_STEP_DIP;
    clamp_scroll_offset(next, content_height_dip, viewport_height_dip)
}

/// Maps a pointer X coordinate along `[track_left, track_right]` to a snapped & clamped slider value.
pub fn slider_value_from_x(
    x_dip: f32,
    track_left: f32,
    track_right: f32,
    min: f32,
    max: f32,
    step: f32,
) -> f32 {
    let span = (track_right - track_left).max(1.0);
    let ratio = ((x_dip - track_left) / span).clamp(0.0, 1.0);
    let raw = min + (max - min) * ratio;
    snap_and_clamp_slider(raw, min, max, step)
}

/// Snaps `value` to `step` relative to `min` and clamps strictly into `[min, max]`.
pub fn snap_and_clamp_slider(value: f32, min: f32, max: f32, step: f32) -> f32 {
    if !value.is_finite() {
        return min;
    }
    let eff_step = if step.is_finite() && step > 0.0 {
        step
    } else {
        1.0
    };
    let steps = ((value - min) / eff_step).round();
    (min + steps * eff_step).clamp(min, max)
}

/// Computes the outer pixel rectangle centered inside `monitor_area` (supports negative `x` on
/// secondary monitors like `DISPLAY2` and clamps if the monitor is smaller than the window).
pub fn compute_centered_window_rect(
    monitor_area: RectPx,
    window_width_px: i32,
    window_height_px: i32,
) -> RectPx {
    let area_w = monitor_area.width().max(1);
    let area_h = monitor_area.height().max(1);
    let w = window_width_px.max(1).min(area_w);
    let h = window_height_px.max(1).min(area_h);

    let left = (monitor_area.left + (area_w - w) / 2)
        .max(monitor_area.left)
        .min(monitor_area.right - w);
    let top = (monitor_area.top + (area_h - h) / 2)
        .max(monitor_area.top)
        .min(monitor_area.bottom - h);

    RectPx::new(left, top, left + w, top + h)
}

/// Builds the full DIP layout for the settings window.
pub fn compute_settings_layout(
    client_width_dip: f32,
    client_height_dip: f32,
    items: &[ContentItem],
) -> SettingsLayout {
    let width = client_width_dip.max(480.0);
    let height = client_height_dip.max(360.0);

    let sidebar_rect = RectDip::new(0.0, 0.0, SIDEBAR_WIDTH_DIP, height);
    let header_rect = RectDip::new(SIDEBAR_WIDTH_DIP, 0.0, width, CONTENT_HEADER_HEIGHT_DIP);
    let viewport_rect = RectDip::new(SIDEBAR_WIDTH_DIP, CONTENT_HEADER_HEIGHT_DIP, width, height);

    let mut nav_items = Vec::with_capacity(SettingsSection::ALL.len());
    let mut nav_y = 66.0;
    for section in SettingsSection::ALL {
        nav_items.push(NavItemLayout {
            section,
            rect: RectDip::new(10.0, nav_y, SIDEBAR_WIDTH_DIP - 10.0, nav_y + 38.0),
        });
        nav_y += 42.0;
    }

    let card_left = viewport_rect.left + CONTENT_PAD_X_DIP;
    let card_right = (viewport_rect.right - CONTENT_PAD_X_DIP - SCROLLBAR_GUTTER_DIP)
        .max(card_left + 120.0);
    let card_width = card_right - card_left;

    let mut placed_items = Vec::with_capacity(items.len());
    let mut y = CONTENT_PAD_Y_DIP;

    for (index, item) in items.iter().enumerate() {
        match item {
            ContentItem::SectionHeading(_) => {
                if index > 0 {
                    y += 8.0;
                }
                let h = 24.0;
                let rect = RectDip::new(card_left, y, card_right, y + h);
                placed_items.push(PlacedItem {
                    index,
                    rect,
                    text_rect: rect,
                    control_layout: None,
                });
                y += h + 4.0;
            }
            ContentItem::InfoBanner { .. } => {
                let h = 72.0;
                let rect = RectDip::new(card_left, y, card_right, y + h);
                let text_rect = RectDip::new(
                    rect.left + 16.0,
                    rect.top + 8.0,
                    rect.right - 14.0,
                    rect.bottom - 8.0,
                );
                placed_items.push(PlacedItem {
                    index,
                    rect,
                    text_rect,
                    control_layout: None,
                });
                y += h + CARD_GAP_DIP;
            }
            ContentItem::DiagnosticsCard { rows, .. } => {
                let h = 38.0 + (rows.len() as f32) * 24.0 + 10.0;
                let rect = RectDip::new(card_left, y, card_right, y + h);
                let text_rect = RectDip::new(
                    rect.left + CARD_PAD_X_DIP,
                    rect.top + 10.0,
                    rect.right - CARD_PAD_X_DIP,
                    rect.bottom - 10.0,
                );
                placed_items.push(PlacedItem {
                    index,
                    rect,
                    text_rect,
                    control_layout: None,
                });
                y += h + CARD_GAP_DIP;
            }
            ContentItem::SettingCard {
                subtitle, control, ..
            } => {
                let h = match control {
                    ControlKind::OrderList { .. } => 100.0,
                    ControlKind::ColorPicker { .. } => 70.0,
                    ControlKind::Slider { .. } => 62.0,
                    _ if subtitle.is_some() => 60.0,
                    _ => 50.0,
                };
                let rect = RectDip::new(card_left, y, card_right, y + h);
                let cy = rect.top + h * 0.5;
                let right_edge = rect.right - CARD_PAD_X_DIP;

                let (full_width_text, ctrl_left, ctrl_layout) = match control {
                    ControlKind::Toggle { .. } => {
                        let tw = 42.0;
                        let th = 22.0;
                        let track = RectDip::new(
                            right_edge - tw,
                            cy - th * 0.5,
                            right_edge,
                            cy + th * 0.5,
                        );
                        (false, track.left, ControlLayout::Toggle { track })
                    }
                    ControlKind::Segmented { options, .. } => {
                        let count = options.len().max(1);
                        let max_chars = options
                            .iter()
                            .map(|s| s.chars().count())
                            .max()
                            .unwrap_or(1);
                        let text_seg_w = (max_chars as f32 * 6.8 + 14.0).ceil();
                        let base_seg_w: f32 = match count {
                            2 => 84.0,
                            3 => 62.0,
                            _ => 56.0,
                        };
                        let seg_w = base_seg_w.max(text_seg_w);
                        let total_w = (seg_w * count as f32 + 4.0)
                            .min((card_width * 0.56).max(120.0));
                        let frame_h = 30.0;
                        let frame = RectDip::new(
                            right_edge - total_w,
                            cy - frame_h * 0.5,
                            right_edge,
                            cy + frame_h * 0.5,
                        );
                        let inner_w = (frame.width() - 4.0) / count as f32;
                        let mut segments = Vec::with_capacity(count);
                        for i in 0..count {
                            let sl = frame.left + 2.0 + inner_w * i as f32;
                            segments.push(RectDip::new(
                                sl,
                                frame.top + 2.0,
                                sl + inner_w,
                                frame.bottom - 2.0,
                            ));
                        }
                        (false, frame.left, ControlLayout::Segmented { frame, segments })
                    }
                    ControlKind::Stepper { .. } => {
                        let total_w = 212.0_f32.min((card_width * 0.48).max(160.0));
                        let frame_h = 30.0;
                        let btn_w = 28.0;
                        let frame = RectDip::new(
                            right_edge - total_w,
                            cy - frame_h * 0.5,
                            right_edge,
                            cy + frame_h * 0.5,
                        );
                        let prev_btn = RectDip::new(frame.left, frame.top, frame.left + btn_w, frame.bottom);
                        let next_btn = RectDip::new(frame.right - btn_w, frame.top, frame.right, frame.bottom);
                        let label_rect = RectDip::new(prev_btn.right + 4.0, frame.top, next_btn.left - 4.0, frame.bottom);
                        (
                            false,
                            frame.left,
                            ControlLayout::Stepper {
                                frame,
                                prev_btn,
                                label_rect,
                                next_btn,
                            },
                        )
                    }
                    ControlKind::Slider { .. } => {
                        let btn_s = 24.0;
                        let gap = 6.0;
                        let track_w = 114.0;
                        let val_w = 54.0;
                        let plus_btn = RectDip::new(
                            right_edge - btn_s,
                            cy - btn_s * 0.5,
                            right_edge,
                            cy + btn_s * 0.5,
                        );
                        let track_right = plus_btn.left - gap;
                        let track_left = track_right - track_w;
                        let track_rect = RectDip::new(track_left, cy - 2.0, track_right, cy + 2.0);
                        let track_hit_rect = RectDip::new(
                            track_left - 4.0,
                            cy - 12.0,
                            track_right + 4.0,
                            cy + 12.0,
                        );
                        let minus_btn = RectDip::new(
                            track_left - gap - btn_s,
                            cy - btn_s * 0.5,
                            track_left - gap,
                            cy + btn_s * 0.5,
                        );
                        let value_rect = RectDip::new(
                            minus_btn.left - 6.0 - val_w,
                            cy - 11.0,
                            minus_btn.left - 6.0,
                            cy + 11.0,
                        );
                        (
                            false,
                            value_rect.left,
                            ControlLayout::Slider {
                                value_rect,
                                minus_btn,
                                track_rect,
                                track_hit_rect,
                                plus_btn,
                            },
                        )
                    }
                    ControlKind::ColorPicker { presets, .. } => {
                        let count = presets.len();
                        let swatch_s = 20.0;
                        let swatch_gap = 6.0;
                        let row_w = if count > 0 {
                            count as f32 * swatch_s + (count - 1) as f32 * swatch_gap
                        } else {
                            0.0
                        };
                        let hex_w = 68.0;
                        let total_w = (hex_w + 10.0 + row_w).min((card_width * 0.56).max(180.0));
                        let group_left = right_edge - total_w;
                        let hex_rect = RectDip::new(group_left, cy - 12.0, group_left + hex_w, cy + 12.0);
                        let swatches_start = right_edge - row_w;
                        let mut swatches = Vec::with_capacity(count);
                        for i in 0..count {
                            let sx = swatches_start + i as f32 * (swatch_s + swatch_gap);
                            swatches.push(RectDip::new(
                                sx,
                                cy - swatch_s * 0.5,
                                sx + swatch_s,
                                cy + swatch_s * 0.5,
                            ));
                        }
                        (
                            false,
                            group_left,
                            ControlLayout::ColorPicker { hex_rect, swatches },
                        )
                    }
                    ControlKind::OrderList { items: order_items } => {
                        let count = order_items.len().max(1);
                        let row_left = rect.left + CARD_PAD_X_DIP;
                        let row_right = right_edge;
                        let chip_gap = 8.0;
                        let chip_top = rect.top + 54.0;
                        let chip_bottom = rect.bottom - 12.0;
                        let avail_w = (row_right - row_left - chip_gap * (count.saturating_sub(1) as f32)).max(40.0);
                        let chip_w = avail_w / count as f32;
                        let btn_w = (chip_w * 0.24).clamp(22.0, 28.0);
                        let mut chips = Vec::with_capacity(count);
                        for i in 0..count {
                            let cl = row_left + i as f32 * (chip_w + chip_gap);
                            let cr = cl + chip_w;
                            let chip_rect = RectDip::new(cl, chip_top, cr, chip_bottom);
                            let left_btn = RectDip::new(cl + 2.0, chip_top + 2.0, cl + 2.0 + btn_w, chip_bottom - 2.0);
                            let right_btn = RectDip::new(cr - 2.0 - btn_w, chip_top + 2.0, cr - 2.0, chip_bottom - 2.0);
                            let label_rect = RectDip::new(left_btn.right + 2.0, chip_top + 2.0, right_btn.left - 2.0, chip_bottom - 2.0);
                            chips.push(OrderChipLayout {
                                chip_rect,
                                left_btn,
                                label_rect,
                                right_btn,
                            });
                        }
                        (true, row_left, ControlLayout::OrderList { chips })
                    }
                    ControlKind::ActionButton { button_label, .. } => {
                        let est_w = (button_label.chars().count() as f32 * 7.2 + 28.0)
                            .clamp(92.0, 232.0);
                        let btn_h = 30.0;
                        let button = RectDip::new(
                            right_edge - est_w,
                            cy - btn_h * 0.5,
                            right_edge,
                            cy + btn_h * 0.5,
                        );
                        (false, button.left, ControlLayout::ActionButton { button })
                    }
                };

                let text_rect = if full_width_text {
                    RectDip::new(
                        rect.left + CARD_PAD_X_DIP,
                        rect.top + 8.0,
                        right_edge,
                        rect.top + 50.0,
                    )
                } else {
                    RectDip::new(
                        rect.left + CARD_PAD_X_DIP,
                        rect.top + 8.0,
                        (ctrl_left - CARD_TEXT_CONTROL_GAP_DIP).max(rect.left + CARD_PAD_X_DIP + 40.0),
                        rect.bottom - 8.0,
                    )
                };
                placed_items.push(PlacedItem {
                    index,
                    rect,
                    text_rect,
                    control_layout: Some(ctrl_layout),
                });
                y += h + CARD_GAP_DIP;
            }
        }
    }

    let content_height_dip = y + CONTENT_PAD_Y_DIP;

    SettingsLayout {
        client_width_dip: width,
        client_height_dip: height,
        sidebar_rect,
        header_rect,
        viewport_rect,
        nav_items,
        placed_items,
        content_height_dip,
    }
}

impl SettingsLayout {
    pub fn viewport_height_dip(&self) -> f32 {
        self.viewport_rect.height()
    }

    pub fn max_scroll_dip(&self) -> f32 {
        (self.content_height_dip - self.viewport_height_dip()).max(0.0)
    }

    /// Hit-tests pointer coordinates in client DIP space against navigation and scrolled controls.
    pub fn hit_test(
        &self,
        items: &[ContentItem],
        scroll_offset_dip: f32,
        x_dip: f32,
        y_dip: f32,
    ) -> Option<HitTarget> {
        // 1. Sidebar navigation buttons.
        if self.sidebar_rect.contains(x_dip, y_dip) {
            for nav in &self.nav_items {
                if nav.rect.contains(x_dip, y_dip) {
                    return Some(HitTarget::NavSection(nav.section));
                }
            }
            return None;
        }

        // 2. Scrollable content viewport.
        if !self.viewport_rect.contains(x_dip, y_dip) {
            return None;
        }
        let doc_y = (y_dip - self.viewport_rect.top) + scroll_offset_dip;

        for placed in &self.placed_items {
            if !placed.rect.contains(x_dip, doc_y) {
                continue;
            }
            let Some(ContentItem::SettingCard {
                id,
                enabled,
                control,
                ..
            }) = items.get(placed.index)
            else {
                return None;
            };
            if !enabled {
                return None;
            }
            let Some(ctrl_layout) = &placed.control_layout else {
                return None;
            };

            match (ctrl_layout, control) {
                (ControlLayout::Toggle { track }, ControlKind::Toggle { .. }) => {
                    // Clicking anywhere on the toggle track (or generously inside its 4px halo) toggles.
                    let hit = RectDip::new(
                        track.left - 6.0,
                        track.top - 6.0,
                        track.right + 6.0,
                        track.bottom + 6.0,
                    );
                    if hit.contains(x_dip, doc_y) {
                        return Some(HitTarget::Toggle(*id));
                    }
                }
                (ControlLayout::Segmented { segments, .. }, ControlKind::Segmented { .. }) => {
                    for (idx, seg) in segments.iter().enumerate() {
                        if seg.contains(x_dip, doc_y) {
                            return Some(HitTarget::SegmentOption {
                                id: *id,
                                index: idx,
                            });
                        }
                    }
                }
                (
                    ControlLayout::Stepper {
                        prev_btn, next_btn, ..
                    },
                    ControlKind::Stepper { .. },
                ) => {
                    if prev_btn.contains(x_dip, doc_y) {
                        return Some(HitTarget::StepperPrev(*id));
                    }
                    if next_btn.contains(x_dip, doc_y) {
                        return Some(HitTarget::StepperNext(*id));
                    }
                }
                (
                    ControlLayout::Slider {
                        minus_btn,
                        track_rect,
                        track_hit_rect,
                        plus_btn,
                        ..
                    },
                    ControlKind::Slider {
                        value,
                        min,
                        max,
                        step,
                        ..
                    },
                ) => {
                    if minus_btn.contains(x_dip, doc_y) {
                        return Some(HitTarget::SliderMinus {
                            id: *id,
                            current: *value,
                            min: *min,
                            max: *max,
                            step: *step,
                        });
                    }
                    if plus_btn.contains(x_dip, doc_y) {
                        return Some(HitTarget::SliderPlus {
                            id: *id,
                            current: *value,
                            min: *min,
                            max: *max,
                            step: *step,
                        });
                    }
                    if track_hit_rect.contains(x_dip, doc_y) {
                        return Some(HitTarget::SliderTrack {
                            id: *id,
                            track_left: track_rect.left,
                            track_right: track_rect.right,
                            min: *min,
                            max: *max,
                            step: *step,
                        });
                    }
                }
                (ControlLayout::ColorPicker { swatches, .. }, ControlKind::ColorPicker { .. }) => {
                    for (preset_idx, sw) in swatches.iter().enumerate() {
                        if sw.contains(x_dip, doc_y) {
                            return Some(HitTarget::ColorSwatch {
                                id: *id,
                                preset_idx,
                            });
                        }
                    }
                }
                (ControlLayout::OrderList { chips }, ControlKind::OrderList { items: order_items }) => {
                    let count = order_items.len();
                    for (idx, chip) in chips.iter().enumerate() {
                        if idx > 0 && chip.left_btn.contains(x_dip, doc_y) {
                            return Some(HitTarget::OrderMoveLeft {
                                id: *id,
                                index: idx,
                            });
                        }
                        if idx + 1 < count && chip.right_btn.contains(x_dip, doc_y) {
                            return Some(HitTarget::OrderMoveRight {
                                id: *id,
                                index: idx,
                            });
                        }
                    }
                }
                (ControlLayout::ActionButton { button }, ControlKind::ActionButton { .. }) => {
                    if button.contains(x_dip, doc_y) {
                        return Some(HitTarget::ActionButton(*id));
                    }
                }
                _ => {}
            }
            return None;
        }
        None
    }
}
