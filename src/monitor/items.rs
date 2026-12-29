//! Formatting, alert classification, tooltips, and anti-jitter DIP layout for the left segment.

use crate::config::{
    MonitorConfig, MonitorLayoutStyle, MonitorMetricGroup, RamDisplayMode, SizePreset,
    TaskbarConfig,
};
use crate::monitor::{MonitorSnapshot, SensorAvailability};

/// Severity classification driving calm/amber/red numeric and progress-bar accents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AlertLevel {
    #[default]
    Normal,
    Warning,
    Critical,
}

pub fn max_alert(a: AlertLevel, b: AlertLevel) -> AlertLevel {
    match (a, b) {
        (AlertLevel::Critical, _) | (_, AlertLevel::Critical) => AlertLevel::Critical,
        (AlertLevel::Warning, _) | (_, AlertLevel::Warning) => AlertLevel::Warning,
        _ => AlertLevel::Normal,
    }
}

pub fn classify_load_alert(load_percent: Option<f32>, warn_threshold: u8) -> AlertLevel {
    let Some(v) = load_percent.filter(|v| v.is_finite()) else {
        return AlertLevel::Normal;
    };
    let warn = warn_threshold as f32;
    let crit = (warn_threshold.saturating_add(10)) as f32;
    if v >= crit {
        AlertLevel::Critical
    } else if v >= warn {
        AlertLevel::Warning
    } else {
        AlertLevel::Normal
    }
}

pub fn classify_temp_alert(temp_celsius: Option<f32>, warn_threshold: u8) -> AlertLevel {
    let Some(v) = temp_celsius.filter(|v| v.is_finite()) else {
        return AlertLevel::Normal;
    };
    let warn = warn_threshold as f32;
    let crit = (warn_threshold.saturating_add(10)) as f32;
    if v >= crit {
        AlertLevel::Critical
    } else if v >= warn {
        AlertLevel::Warning
    } else {
        AlertLevel::Normal
    }
}

pub fn format_percent(value: Option<f32>) -> String {
    match value.filter(|v| v.is_finite()) {
        Some(v) => format!("{}%", v.clamp(0.0, 100.0).round() as u32),
        None => "--%".to_string(),
    }
}

pub fn format_temp(value: Option<f32>) -> String {
    match value.filter(|v| v.is_finite()) {
        Some(v) => format!("{}°", v.clamp(0.0, 150.0).round() as u32),
        None => "--°".to_string(),
    }
}

/// Formats a byte count into compact GiB (`4.2G`, `16.4G`, `128G`).
pub fn format_bytes_gb(bytes: u64) -> String {
    let gb = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if gb >= 100.0 {
        format!("{gb:.0}G")
    } else {
        format!("{gb:.1}G")
    }
}

pub fn format_ram_value(snap: &MonitorSnapshot, mode: RamDisplayMode) -> String {
    match mode {
        RamDisplayMode::Percent => format_percent(snap.ram_load_percent),
        RamDisplayMode::UsedGb => match snap.ram_used_bytes {
            Some(used) => format_bytes_gb(used),
            None => "--G".to_string(),
        },
        RamDisplayMode::UsedTotalGb => match (snap.ram_used_bytes, snap.ram_total_bytes) {
            (Some(used), Some(total)) if total > 0 => {
                let total_gb = total as f64 / (1024.0 * 1024.0 * 1024.0);
                let total_str = format!("{total_gb:.0}");
                format!("{}/{total_str}G", format_bytes_gb(used).trim_end_matches('G'))
            }
            _ => "--/--G".to_string(),
        },
    }
}

/// Formats throughput bytes/sec into compact fixed-friendly notation (`0B`, `512B`, `1.5K`, `1.2M`, `1.2G`).
pub fn format_net_speed(bps: Option<u64>) -> String {
    let Some(bytes) = bps else {
        return "--".to_string();
    };
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b < KIB {
        format!("{bytes}B")
    } else if b < MIB {
        let kb = b / KIB;
        if kb >= 100.0 {
            format!("{kb:.0}K")
        } else {
            format!("{kb:.1}K")
        }
    } else if b < GIB {
        let mb = b / MIB;
        if mb >= 100.0 {
            format!("{mb:.0}M")
        } else {
            format!("{mb:.1}M")
        }
    } else {
        let gb = b / GIB;
        format!("{gb:.1}G")
    }
}

/// Builds a rich Russian tooltip string for the hovered left-segment metric group.
pub fn format_block_tooltip(group: MonitorMetricGroup, snap: &MonitorSnapshot) -> String {
    match group {
        MonitorMetricGroup::Cpu => {
            let mut lines = vec![format!("ЦП: {}", format_percent(snap.cpu_load_percent))];
            if let Some(temp) = snap.cpu_temp_c.filter(|v| v.is_finite()) {
                lines.push(format!("Температура: {:.0}°C", temp.round()));
            }
            lines.join("\n")
        }
        MonitorMetricGroup::Gpu => {
            let mut lines = Vec::with_capacity(5);
            if let Some(name) = snap.gpu_name.as_deref().filter(|s| !s.trim().is_empty()) {
                lines.push(name.trim().to_string());
            } else {
                lines.push("Видеокарта".to_string());
            }
            if snap.gpu_load_percent.is_some() {
                lines.push(format!("Нагрузка: {}", format_percent(snap.gpu_load_percent)));
            }
            if let Some(temp) = snap.gpu_temp_celsius.filter(|v| v.is_finite()) {
                lines.push(format!("Температура: {:.0}°C", temp.round()));
            }
            if let (Some(used), Some(total)) = (snap.vram_used_bytes, snap.vram_total_bytes) {
                lines.push(format!(
                    "VRAM: {} / {}",
                    format_bytes_gb(used),
                    format_bytes_gb(total)
                ));
            }
            if let Some(power) = snap.gpu_power_watts.filter(|v| v.is_finite()) {
                lines.push(format!("Мощность: {power:.0} Вт"));
            }
            if let Some(fan) = snap.gpu_fan_percent {
                lines.push(format!("Кулер: {fan}%"));
            }
            lines.join("\n")
        }
        MonitorMetricGroup::Ram => {
            let mut lines = Vec::with_capacity(2);
            match (snap.ram_used_bytes, snap.ram_total_bytes) {
                (Some(used), Some(total)) => {
                    lines.push(format!(
                        "ОЗУ: {} / {} ({})",
                        format_bytes_gb(used),
                        format_bytes_gb(total),
                        format_percent(snap.ram_load_percent)
                    ));
                }
                _ => {
                    lines.push(format!("ОЗУ: {}", format_percent(snap.ram_load_percent)));
                }
            }
            if let (Some(cu), Some(ct)) = (snap.commit_used_bytes, snap.commit_total_bytes) {
                lines.push(format!(
                    "Выделено: {} / {}",
                    format_bytes_gb(cu),
                    format_bytes_gb(ct)
                ));
            }
            lines.join("\n")
        }
        MonitorMetricGroup::Net => format!(
            "Сеть\nПриём: ↓{}/с\nОтдача: ↑{}/с",
            format_net_speed(snap.net_rx_bytes_per_sec),
            format_net_speed(snap.net_tx_bytes_per_sec)
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanTone {
    Label,
    Separator,
    Value(AlertLevel),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MonitorSlot {
    pub text: String,
    pub tone: SpanTone,
    pub width_dip: f32,
    pub trailing_align: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MonitorBlockVisual {
    pub group: MonitorMetricGroup,
    pub inline_slots: Vec<MonitorSlot>,
    pub two_line_top: String,
    pub two_line_top_tone: SpanTone,
    pub two_line_bottom: String,
    pub two_line_bottom_tone: SpanTone,
    pub bar_ratio: Option<f32>,
    pub bar_alert: AlertLevel,
}

impl MonitorBlockVisual {
    /// Human-readable single-line representation used for diagnostics and unit tests.
    pub fn inline_display_text(&self) -> String {
        let mut out = String::new();
        for (idx, slot) in self.inline_slots.iter().enumerate() {
            if slot.tone == SpanTone::Separator {
                out.push_str(" · ");
            } else if slot.tone == SpanTone::Label && !slot.text.is_empty() {
                out.push_str(&slot.text);
                out.push(' ');
            } else {
                if self.group == MonitorMetricGroup::Net && idx > 0 {
                    out.push(' ');
                }
                out.push_str(&slot.text);
            }
        }
        out.trim().to_string()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MonitorVisualSnapshot {
    pub layout_style: MonitorLayoutStyle,
    pub availability: SensorAvailability,
    pub blocks: Vec<MonitorBlockVisual>,
}

impl Default for MonitorVisualSnapshot {
    fn default() -> Self {
        Self {
            layout_style: MonitorLayoutStyle::Inline,
            availability: SensorAvailability::default(),
            blocks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MonitorMetrics {
    outer_pad_x_dip: f32,
    block_gap_dip: f32,
    block_pad_x_dip: f32,
    font_scale: f32,
    inline_label_gap_dip: f32,
    inline_sep_w_dip: f32,
}

fn metrics_for_preset(preset: SizePreset) -> MonitorMetrics {
    match preset {
        SizePreset::S => MonitorMetrics {
            outer_pad_x_dip: 5.0,
            block_gap_dip: 3.0,
            block_pad_x_dip: 6.0,
            font_scale: 0.92,
            inline_label_gap_dip: 3.5,
            inline_sep_w_dip: 9.0,
        },
        SizePreset::M => MonitorMetrics {
            outer_pad_x_dip: 6.0,
            block_gap_dip: 4.0,
            block_pad_x_dip: 8.0,
            font_scale: 1.0,
            inline_label_gap_dip: 4.5,
            inline_sep_w_dip: 10.0,
        },
        SizePreset::L => MonitorMetrics {
            outer_pad_x_dip: 8.0,
            block_gap_dip: 5.0,
            block_pad_x_dip: 9.0,
            font_scale: 1.08,
            inline_label_gap_dip: 5.0,
            inline_sep_w_dip: 11.0,
        },
    }
}

fn quantize_ratio(ratio: Option<f32>) -> Option<f32> {
    ratio
        .filter(|v| v.is_finite())
        .map(|v| (v.clamp(0.0, 1.0) * 100.0).round() / 100.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GroupFlags {
    cpu_load: bool,
    cpu_temp: bool,
    gpu_load: bool,
    gpu_temp: bool,
    gpu_vram: bool,
    ram: bool,
    net: bool,
}

impl GroupFlags {
    fn from_config_and_avail(cfg: &MonitorConfig, avail: SensorAvailability) -> Self {
        Self {
            cpu_load: cfg.show_cpu_load,
            cpu_temp: cfg.show_cpu_temp && avail.cpu_temp,
            gpu_load: cfg.show_gpu_load && avail.gpu_load,
            gpu_temp: cfg.show_gpu_temp && avail.gpu_temp,
            gpu_vram: cfg.show_vram && avail.gpu_vram,
            ram: cfg.show_ram,
            net: cfg.show_network_speed,
        }
    }

    fn is_group_active(self, group: MonitorMetricGroup) -> bool {
        match group {
            MonitorMetricGroup::Cpu => self.cpu_load || self.cpu_temp,
            MonitorMetricGroup::Gpu => self.gpu_load || self.gpu_temp || self.gpu_vram,
            MonitorMetricGroup::Ram => self.ram,
            MonitorMetricGroup::Net => self.net,
        }
    }
}

fn scaled(base: f32, m: MonitorMetrics) -> f32 {
    (base * m.font_scale).ceil()
}

fn ram_value_slot_width(mode: RamDisplayMode, m: MonitorMetrics) -> f32 {
    match mode {
        RamDisplayMode::Percent => scaled(31.0, m),
        RamDisplayMode::UsedGb => scaled(37.0, m),
        RamDisplayMode::UsedTotalGb => scaled(63.0, m),
    }
}

fn build_inline_slots_for_group(
    group: MonitorMetricGroup,
    flags: GroupFlags,
    ram_mode: RamDisplayMode,
    warn_load: u8,
    warn_temp: u8,
    m: MonitorMetrics,
    snap: &MonitorSnapshot,
) -> Vec<MonitorSlot> {
    let mut slots = Vec::with_capacity(6);
    match group {
        MonitorMetricGroup::Cpu => {
            slots.push(MonitorSlot {
                text: "CPU".to_string(),
                tone: SpanTone::Label,
                width_dip: scaled(25.0, m),
                trailing_align: false,
            });
            let mut has_val = false;
            if flags.cpu_load {
                let alert = classify_load_alert(snap.cpu_load_percent, warn_load);
                slots.push(MonitorSlot {
                    text: format_percent(snap.cpu_load_percent),
                    tone: SpanTone::Value(alert),
                    width_dip: scaled(31.0, m),
                    trailing_align: true,
                });
                has_val = true;
            }
            if flags.cpu_temp {
                if has_val {
                    slots.push(MonitorSlot {
                        text: "·".to_string(),
                        tone: SpanTone::Separator,
                        width_dip: m.inline_sep_w_dip,
                        trailing_align: false,
                    });
                }
                let alert = classify_temp_alert(snap.cpu_temp_c, warn_temp);
                slots.push(MonitorSlot {
                    text: format_temp(snap.cpu_temp_c),
                    tone: SpanTone::Value(alert),
                    width_dip: scaled(24.0, m),
                    trailing_align: true,
                });
            }
        }
        MonitorMetricGroup::Gpu => {
            slots.push(MonitorSlot {
                text: "GPU".to_string(),
                tone: SpanTone::Label,
                width_dip: scaled(26.0, m),
                trailing_align: false,
            });
            let mut has_val = false;
            if flags.gpu_load {
                let alert = classify_load_alert(snap.gpu_load_percent, warn_load);
                slots.push(MonitorSlot {
                    text: format_percent(snap.gpu_load_percent),
                    tone: SpanTone::Value(alert),
                    width_dip: scaled(31.0, m),
                    trailing_align: true,
                });
                has_val = true;
            }
            if flags.gpu_temp {
                if has_val {
                    slots.push(MonitorSlot {
                        text: "·".to_string(),
                        tone: SpanTone::Separator,
                        width_dip: m.inline_sep_w_dip,
                        trailing_align: false,
                    });
                }
                let alert = classify_temp_alert(snap.gpu_temp_celsius, warn_temp);
                slots.push(MonitorSlot {
                    text: format_temp(snap.gpu_temp_celsius),
                    tone: SpanTone::Value(alert),
                    width_dip: scaled(24.0, m),
                    trailing_align: true,
                });
                has_val = true;
            }
            if flags.gpu_vram {
                if has_val {
                    slots.push(MonitorSlot {
                        text: "·".to_string(),
                        tone: SpanTone::Separator,
                        width_dip: m.inline_sep_w_dip,
                        trailing_align: false,
                    });
                }
                let vram_text = snap
                    .vram_used_bytes
                    .map(format_bytes_gb)
                    .unwrap_or_else(|| "--G".to_string());
                let vram_pct = match (snap.vram_used_bytes, snap.vram_total_bytes) {
                    (Some(u), Some(t)) if t > 0 => Some((u as f64 / t as f64 * 100.0) as f32),
                    _ => None,
                };
                let alert = classify_load_alert(vram_pct, warn_load);
                slots.push(MonitorSlot {
                    text: vram_text,
                    tone: SpanTone::Value(alert),
                    width_dip: scaled(35.0, m),
                    trailing_align: true,
                });
            }
        }
        MonitorMetricGroup::Ram => {
            slots.push(MonitorSlot {
                text: "RAM".to_string(),
                tone: SpanTone::Label,
                width_dip: scaled(28.0, m),
                trailing_align: false,
            });
            let alert = classify_load_alert(snap.ram_load_percent, warn_load);
            slots.push(MonitorSlot {
                text: format_ram_value(snap, ram_mode),
                tone: SpanTone::Value(alert),
                width_dip: ram_value_slot_width(ram_mode, m),
                trailing_align: true,
            });
        }
        MonitorMetricGroup::Net => {
            slots.push(MonitorSlot {
                text: format!("↓{}", format_net_speed(snap.net_rx_bytes_per_sec)),
                tone: SpanTone::Value(AlertLevel::Normal),
                width_dip: scaled(44.0, m),
                trailing_align: true,
            });
            slots.push(MonitorSlot {
                text: format!("↑{}", format_net_speed(snap.net_tx_bytes_per_sec)),
                tone: SpanTone::Value(AlertLevel::Normal),
                width_dip: scaled(44.0, m),
                trailing_align: true,
            });
        }
    }
    slots
}

fn measure_inline_block_width(
    group: MonitorMetricGroup,
    flags: GroupFlags,
    ram_mode: RamDisplayMode,
    m: MonitorMetrics,
) -> f32 {
    let dummy = MonitorSnapshot::default();
    let slots = build_inline_slots_for_group(group, flags, ram_mode, 85, 80, m, &dummy);
    let mut w = m.block_pad_x_dip * 2.0;
    for (idx, slot) in slots.iter().enumerate() {
        if idx > 0 {
            let prev = &slots[idx - 1];
            if prev.tone == SpanTone::Label {
                w += m.inline_label_gap_dip;
            } else if group == MonitorMetricGroup::Net {
                w += 6.0;
            }
        }
        w += slot.width_dip;
    }
    w
}

fn measure_two_line_block_width(
    group: MonitorMetricGroup,
    flags: GroupFlags,
    ram_mode: RamDisplayMode,
    m: MonitorMetrics,
) -> f32 {
    let inner = match group {
        MonitorMetricGroup::Cpu => scaled(54.0, m),
        MonitorMetricGroup::Gpu => {
            if flags.gpu_vram && (flags.gpu_temp || flags.gpu_load) {
                scaled(68.0, m)
            } else if flags.gpu_load && flags.gpu_temp {
                scaled(58.0, m)
            } else {
                scaled(54.0, m)
            }
        }
        MonitorMetricGroup::Ram => match ram_mode {
            RamDisplayMode::Percent => scaled(54.0, m),
            RamDisplayMode::UsedGb => scaled(58.0, m),
            RamDisplayMode::UsedTotalGb => scaled(76.0, m),
        },
        MonitorMetricGroup::Net => scaled(58.0, m),
    };
    inner + m.block_pad_x_dip * 2.0
}

impl MonitorVisualSnapshot {
    pub fn from_snapshot(snap: &MonitorSnapshot, cfg: &MonitorConfig) -> Self {
        let availability = SensorAvailability::from_snapshot(snap);
        let flags = GroupFlags::from_config_and_avail(cfg, availability);
        // Width slots depend only on config + availability, using size M as canonical metadata.
        let m = metrics_for_preset(SizePreset::M);

        let mut blocks = Vec::with_capacity(4);
        for &group in &cfg.metric_order {
            if !flags.is_group_active(group) {
                continue;
            }
            let inline_slots = build_inline_slots_for_group(
                group,
                flags,
                cfg.ram_display_mode,
                cfg.warn_load_percent,
                cfg.warn_temp_celsius,
                m,
                snap,
            );
            let (two_line_top, two_line_top_tone, two_line_bottom, two_line_bottom_tone, bar_ratio, bar_alert) =
                match group {
                    MonitorMetricGroup::Cpu => {
                        let load_alert = classify_load_alert(snap.cpu_load_percent, cfg.warn_load_percent);
                        let temp_alert = classify_temp_alert(snap.cpu_temp_c, cfg.warn_temp_celsius);
                        let top = if flags.cpu_load {
                            format!("CPU {}", format_percent(snap.cpu_load_percent))
                        } else {
                            format!("CPU {}", format_temp(snap.cpu_temp_c))
                        };
                        let top_tone = if flags.cpu_load {
                            SpanTone::Value(load_alert)
                        } else {
                            SpanTone::Value(temp_alert)
                        };
                        let (bottom, bottom_tone) = if flags.cpu_load && flags.cpu_temp {
                            (format_temp(snap.cpu_temp_c), SpanTone::Value(temp_alert))
                        } else {
                            ("ЦП".to_string(), SpanTone::Label)
                        };
                        let ratio = quantize_ratio(snap.cpu_load_percent.map(|v| v / 100.0));
                        (top, top_tone, bottom, bottom_tone, ratio, max_alert(load_alert, temp_alert))
                    }
                    MonitorMetricGroup::Gpu => {
                        let load_alert = classify_load_alert(snap.gpu_load_percent, cfg.warn_load_percent);
                        let temp_alert = classify_temp_alert(snap.gpu_temp_celsius, cfg.warn_temp_celsius);
                        let vram_pct = match (snap.vram_used_bytes, snap.vram_total_bytes) {
                            (Some(u), Some(t)) if t > 0 => Some((u as f64 / t as f64 * 100.0) as f32),
                            _ => None,
                        };
                        let vram_alert = classify_load_alert(vram_pct, cfg.warn_load_percent);
                        let (top, top_tone) = if flags.gpu_load {
                            (
                                format!("GPU {}", format_percent(snap.gpu_load_percent)),
                                SpanTone::Value(load_alert),
                            )
                        } else if flags.gpu_temp {
                            (
                                format!("GPU {}", format_temp(snap.gpu_temp_celsius)),
                                SpanTone::Value(temp_alert),
                            )
                        } else {
                            let v = snap
                                .vram_used_bytes
                                .map(format_bytes_gb)
                                .unwrap_or_else(|| "--G".to_string());
                            (format!("VRAM {v}"), SpanTone::Value(vram_alert))
                        };

                        let mut sub_parts = Vec::with_capacity(2);
                        let mut sub_alert = AlertLevel::Normal;
                        if flags.gpu_load && flags.gpu_temp {
                            sub_parts.push(format_temp(snap.gpu_temp_celsius));
                            sub_alert = max_alert(sub_alert, temp_alert);
                        }
                        if flags.gpu_vram && (flags.gpu_load || flags.gpu_temp) {
                            let v = snap
                                .vram_used_bytes
                                .map(format_bytes_gb)
                                .unwrap_or_else(|| "--G".to_string());
                            sub_parts.push(v);
                            sub_alert = max_alert(sub_alert, vram_alert);
                        }
                        let (bottom, bottom_tone) = if sub_parts.is_empty() {
                            ("ГП".to_string(), SpanTone::Label)
                        } else {
                            (sub_parts.join(" · "), SpanTone::Value(sub_alert))
                        };
                        let ratio = if flags.gpu_load {
                            quantize_ratio(snap.gpu_load_percent.map(|v| v / 100.0))
                        } else {
                            quantize_ratio(vram_pct.map(|v| v / 100.0))
                        };
                        (
                            top,
                            top_tone,
                            bottom,
                            bottom_tone,
                            ratio,
                            max_alert(load_alert, max_alert(temp_alert, vram_alert)),
                        )
                    }
                    MonitorMetricGroup::Ram => {
                        let alert = classify_load_alert(snap.ram_load_percent, cfg.warn_load_percent);
                        let top = format!("RAM {}", format_ram_value(snap, cfg.ram_display_mode));
                        let bottom = match (snap.ram_used_bytes, snap.ram_total_bytes, cfg.ram_display_mode) {
                            (Some(u), Some(t), RamDisplayMode::Percent) if t > 0 => {
                                format!("{}/{}", format_bytes_gb(u), format_bytes_gb(t))
                            }
                            (_, _, RamDisplayMode::UsedGb | RamDisplayMode::UsedTotalGb) => {
                                format_percent(snap.ram_load_percent)
                            }
                            _ => "ОЗУ".to_string(),
                        };
                        let ratio = quantize_ratio(snap.ram_load_percent.map(|v| v / 100.0));
                        (top, SpanTone::Value(alert), bottom, SpanTone::Label, ratio, alert)
                    }
                    MonitorMetricGroup::Net => (
                        format!("↓{}", format_net_speed(snap.net_rx_bytes_per_sec)),
                        SpanTone::Value(AlertLevel::Normal),
                        format!("↑{}", format_net_speed(snap.net_tx_bytes_per_sec)),
                        SpanTone::Label,
                        None,
                        AlertLevel::Normal,
                    ),
                };

            blocks.push(MonitorBlockVisual {
                group,
                inline_slots,
                two_line_top,
                two_line_top_tone,
                two_line_bottom,
                two_line_bottom_tone,
                bar_ratio,
                bar_alert,
            });
        }

        Self {
            layout_style: cfg.layout_style,
            availability,
            blocks,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MonitorItemLayout {
    pub group: MonitorMetricGroup,
    /// `[left, top, right, bottom]` in DIP relative to the left segment client origin.
    pub rect_dip: [f32; 4],
}

#[derive(Debug, Clone, PartialEq)]
pub struct LeftLayoutPlan {
    pub items: Vec<MonitorItemLayout>,
    pub desired_left_dip: f32,
}

/// Computes the deterministic, anti-jitter DIP layout for the left monitoring segment.
///
/// Width depends strictly on config, size preset, monitor role, and [`SensorAvailability`] —
/// never on live numeric values (`9% -> 100%` causes zero width change).
pub fn build_left_items(
    monitor_cfg: &MonitorConfig,
    taskbar_cfg: &TaskbarConfig,
    is_primary: bool,
    avail: SensorAvailability,
) -> Option<LeftLayoutPlan> {
    if !taskbar_cfg.enable_left_segment {
        return None;
    }
    if !is_primary && !monitor_cfg.show_on_secondary_monitors {
        return None;
    }
    if !monitor_cfg.any_metric_enabled() {
        return None;
    }

    let flags = GroupFlags::from_config_and_avail(monitor_cfg, avail);
    let m = metrics_for_preset(taskbar_cfg.size_preset);
    let bar_h = taskbar_cfg.size_preset.metrics().bar_height_dip;
    let item_top = 4.0;
    let item_bottom = (bar_h - 4.0).max(item_top + 12.0);

    let mut cursor_x = m.outer_pad_x_dip;
    let mut items = Vec::with_capacity(MonitorMetricGroup::ALL.len());

    for &group in &monitor_cfg.metric_order {
        if !flags.is_group_active(group) {
            continue;
        }
        let w = match monitor_cfg.layout_style {
            MonitorLayoutStyle::Inline | MonitorLayoutStyle::Bars => {
                measure_inline_block_width(group, flags, monitor_cfg.ram_display_mode, m)
            }
            MonitorLayoutStyle::TwoLine => {
                measure_two_line_block_width(group, flags, monitor_cfg.ram_display_mode, m)
            }
        };
        if !items.is_empty() {
            cursor_x += m.block_gap_dip;
        }
        items.push(MonitorItemLayout {
            group,
            rect_dip: [cursor_x, item_top, cursor_x + w, item_bottom],
        });
        cursor_x += w;
    }

    if items.is_empty() {
        return None;
    }

    Some(LeftLayoutPlan {
        items,
        desired_left_dip: cursor_x + m.outer_pad_x_dip,
    })
}

/// Computes preset-scaled slot widths for rendering a group inside `paint_left_segment`.
pub fn inline_slot_layout_metrics(preset: SizePreset) -> (f32, f32, f32) {
    let m = metrics_for_preset(preset);
    (m.block_pad_x_dip, m.inline_label_gap_dip, m.font_scale)
}

/// Returns the index of the left-segment metric block containing `(x_dip, y_dip)`.
pub fn hit_test_monitor_item(items: &[MonitorItemLayout], x_dip: f32, y_dip: f32) -> Option<usize> {
    items.iter().position(|item| {
        let [l, t, r, b] = item.rect_dip;
        x_dip >= l && x_dip < r && y_dip >= t && y_dip < b
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::gpu::GpuBackendKind;

    fn sample_snap() -> MonitorSnapshot {
        MonitorSnapshot {
            cpu_load_percent: Some(24.0),
            cpu_temp_c: None,
            temp_bridge: crate::monitor::temp_bridge::TempBridgeStatus::None,
            gpu_available: true,
            gpu_backend: GpuBackendKind::Nvml,
            gpu_name: Some("NVIDIA GeForce RTX 4080".to_string()),
            gpu_load_percent: Some(41.0),
            gpu_temp_celsius: Some(58.0),
            vram_used_bytes: Some(4_509_715_660), // ~4.2 GiB
            vram_total_bytes: Some(17_179_869_184), // 16.0 GiB
            gpu_power_watts: Some(185.0),
            gpu_fan_percent: Some(42),
            ram_load_percent: Some(52.0),
            ram_used_bytes: Some(17_609_365_913), // ~16.4 GiB
            ram_total_bytes: Some(34_359_738_368), // 32.0 GiB
            commit_used_bytes: Some(21_474_836_480), // 20.0 GiB
            commit_total_bytes: Some(42_949_672_960), // 40.0 GiB
            net_rx_bytes_per_sec: Some(1_258_291), // ~1.2 MiB/s
            net_tx_bytes_per_sec: Some(314_572), // ~307 KiB/s
            has_initial_sample: true,
            history: Default::default(),
            detailed: None,
        }
    }

    #[test]
    fn formats_inline_blocks_ram_modes_vram_net_and_hides_missing_cpu_temp() {
        let mut cfg = MonitorConfig::default();
        cfg.show_cpu_temp = true; // reserved under Step 1 -> safely hidden when None
        let snap = sample_snap();

        let vis = MonitorVisualSnapshot::from_snapshot(&snap, &cfg);
        assert_eq!(vis.blocks.len(), 3);
        assert_eq!(vis.blocks[0].inline_display_text(), "CPU 24%");
        assert_eq!(vis.blocks[1].inline_display_text(), "GPU 41% · 58°");
        assert_eq!(vis.blocks[2].inline_display_text(), "RAM 52%");

        // Enable VRAM and network speed.
        cfg.show_vram = true;
        cfg.show_network_speed = true;
        cfg.ram_display_mode = RamDisplayMode::UsedGb;
        let vis_gb = MonitorVisualSnapshot::from_snapshot(&snap, &cfg);
        assert_eq!(vis_gb.blocks.len(), 4);
        assert_eq!(vis_gb.blocks[1].inline_display_text(), "GPU 41% · 58° · 4.2G");
        assert_eq!(vis_gb.blocks[2].inline_display_text(), "RAM 16.4G");
        assert_eq!(vis_gb.blocks[3].inline_display_text(), "↓1.2M ↑307K");

        // UsedTotalGb mode.
        cfg.ram_display_mode = RamDisplayMode::UsedTotalGb;
        assert_eq!(format_ram_value(&snap, cfg.ram_display_mode), "16.4/32G");

        // Net speed formatting edge cases.
        assert_eq!(format_net_speed(None), "--");
        assert_eq!(format_net_speed(Some(0)), "0B");
        assert_eq!(format_net_speed(Some(512)), "512B");
        assert_eq!(format_net_speed(Some(1536)), "1.5K");
        assert_eq!(format_net_speed(Some(430_080)), "420K");
        assert_eq!(format_net_speed(Some(104_857_600)), "100M");
        assert_eq!(format_net_speed(Some(1_610_612_736)), "1.5G");

        // GPU tooltip contains adapter name, load, temp, VRAM, power, fan.
        let gpu_tip = format_block_tooltip(MonitorMetricGroup::Gpu, &snap);
        assert!(gpu_tip.contains("NVIDIA GeForce RTX 4080"));
        assert!(gpu_tip.contains("41%"));
        assert!(gpu_tip.contains("58°C"));
        assert!(gpu_tip.contains("4.2G / 16.0G"));
        assert!(gpu_tip.contains("185 Вт"));
        assert!(gpu_tip.contains("42%"));

        // RAM tooltip includes Commit info.
        let ram_tip = format_block_tooltip(MonitorMetricGroup::Ram, &snap);
        assert!(ram_tip.contains("16.4G / 32.0G"));
        assert!(ram_tip.contains("20.0G / 40.0G"));
    }

    #[test]
    fn alert_thresholds_classify_normal_warning_and_critical() {
        assert_eq!(classify_load_alert(None, 85), AlertLevel::Normal);
        assert_eq!(classify_load_alert(Some(84.9), 85), AlertLevel::Normal);
        assert_eq!(classify_load_alert(Some(85.0), 85), AlertLevel::Warning);
        assert_eq!(classify_load_alert(Some(94.9), 85), AlertLevel::Warning);
        assert_eq!(classify_load_alert(Some(95.0), 85), AlertLevel::Critical);

        assert_eq!(classify_temp_alert(Some(79.0), 80), AlertLevel::Normal);
        assert_eq!(classify_temp_alert(Some(80.0), 80), AlertLevel::Warning);
        assert_eq!(classify_temp_alert(Some(89.9), 80), AlertLevel::Warning);
        assert_eq!(classify_temp_alert(Some(90.0), 80), AlertLevel::Critical);
    }

    #[test]
    fn anti_jitter_layout_width_is_invariant_to_metric_values() {
        let mut taskbar_cfg = TaskbarConfig::default();
        taskbar_cfg.enable_left_segment = true;
        let mut monitor_cfg = MonitorConfig::default();
        monitor_cfg.show_network_speed = true;

        let mut low = sample_snap();
        low.cpu_load_percent = Some(9.0);
        low.gpu_load_percent = Some(1.0);
        low.gpu_temp_celsius = Some(35.0);
        low.ram_load_percent = Some(8.0);
        low.net_rx_bytes_per_sec = Some(0);
        low.net_tx_bytes_per_sec = Some(0);

        let mut high = sample_snap();
        high.cpu_load_percent = Some(100.0);
        high.gpu_load_percent = Some(100.0);
        high.gpu_temp_celsius = Some(99.0);
        high.ram_load_percent = Some(100.0);
        high.net_rx_bytes_per_sec = Some(104_752_742); // 99.9 MiB/s
        high.net_tx_bytes_per_sec = Some(104_752_742);

        let vis_low = MonitorVisualSnapshot::from_snapshot(&low, &monitor_cfg);
        let vis_high = MonitorVisualSnapshot::from_snapshot(&high, &monitor_cfg);
        assert_eq!(vis_low.availability, vis_high.availability);

        let plan_low = build_left_items(&monitor_cfg, &taskbar_cfg, true, vis_low.availability)
            .expect("left plan low");
        let plan_high = build_left_items(&monitor_cfg, &taskbar_cfg, true, vis_high.availability)
            .expect("left plan high");
        assert_eq!(plan_low.desired_left_dip, plan_high.desired_left_dip);
        assert_eq!(plan_low.items, plan_high.items);

        // Hit-testing matches each block center.
        for (idx, item) in plan_low.items.iter().enumerate() {
            let [l, t, r, b] = item.rect_dip;
            assert_eq!(hit_test_monitor_item(&plan_low.items, (l + r) * 0.5, (t + b) * 0.5), Some(idx));
        }
        assert_eq!(hit_test_monitor_item(&plan_low.items, 0.0, 20.0), None);
    }

    #[test]
    fn left_segment_visibility_respects_enable_flag_secondary_and_empty_metrics() {
        let mut taskbar_cfg = TaskbarConfig::default();
        let mut monitor_cfg = MonitorConfig::default();
        let avail = SensorAvailability::default();

        // Disabled by default in TaskbarConfig.
        assert!(build_left_items(&monitor_cfg, &taskbar_cfg, true, avail).is_none());

        taskbar_cfg.enable_left_segment = true;
        assert!(build_left_items(&monitor_cfg, &taskbar_cfg, true, avail).is_some());
        assert!(build_left_items(&monitor_cfg, &taskbar_cfg, false, avail).is_none());

        monitor_cfg.show_on_secondary_monitors = true;
        assert!(build_left_items(&monitor_cfg, &taskbar_cfg, false, avail).is_some());

        // Zero active metrics hides the segment even when enabled.
        monitor_cfg.show_cpu_load = false;
        monitor_cfg.show_cpu_temp = true; // unavailable -> hidden
        monitor_cfg.show_gpu_load = false;
        monitor_cfg.show_gpu_temp = false;
        monitor_cfg.show_vram = false;
        monitor_cfg.show_ram = false;
        monitor_cfg.show_network_speed = false;
        let no_cpu_temp = SensorAvailability {
            cpu_temp: false,
            ..avail
        };
        assert!(build_left_items(&monitor_cfg, &taskbar_cfg, true, no_cpu_temp).is_none());
    }

    #[test]
    fn cpu_temp_anti_jitter_formats_inline_twoline_and_escalates_alerts() {
        let mut taskbar_cfg = TaskbarConfig::default();
        taskbar_cfg.enable_left_segment = true;
        let mut cfg = MonitorConfig::default();
        cfg.show_cpu_temp = true;
        cfg.warn_temp_celsius = 80;

        let mut snap = sample_snap();
        snap.cpu_temp_c = None;
        let vis_none = MonitorVisualSnapshot::from_snapshot(&snap, &cfg);
        assert!(!vis_none.availability.cpu_temp);
        assert_eq!(vis_none.blocks[0].inline_display_text(), "CPU 24%");
        let plan_none =
            build_left_items(&cfg, &taskbar_cfg, true, vis_none.availability).expect("plan none");

        // Sensor appears at 54°C -> widens once, renders inline + two-line value cleanly.
        snap.cpu_temp_c = Some(54.0);
        let vis_54 = MonitorVisualSnapshot::from_snapshot(&snap, &cfg);
        assert!(vis_54.availability.cpu_temp);
        assert_eq!(vis_54.blocks[0].inline_display_text(), "CPU 24% · 54°");
        assert_eq!(vis_54.blocks[0].two_line_bottom, "54°");
        assert_eq!(
            vis_54.blocks[0].two_line_bottom_tone,
            SpanTone::Value(AlertLevel::Normal)
        );
        let plan_54 =
            build_left_items(&cfg, &taskbar_cfg, true, vis_54.availability).expect("plan 54");
        assert!(plan_54.desired_left_dip > plan_none.desired_left_dip);

        // Temperature transitions across warning (82°C) and critical (99°C) with zero width churn.
        snap.cpu_temp_c = Some(82.0);
        let vis_82 = MonitorVisualSnapshot::from_snapshot(&snap, &cfg);
        assert_eq!(vis_82.blocks[0].inline_display_text(), "CPU 24% · 82°");
        assert_eq!(
            vis_82.blocks[0].two_line_bottom_tone,
            SpanTone::Value(AlertLevel::Warning)
        );
        let plan_82 =
            build_left_items(&cfg, &taskbar_cfg, true, vis_82.availability).expect("plan 82");
        assert_eq!(plan_54.desired_left_dip, plan_82.desired_left_dip);

        snap.cpu_temp_c = Some(99.0);
        let vis_99 = MonitorVisualSnapshot::from_snapshot(&snap, &cfg);
        assert_eq!(vis_99.blocks[0].inline_display_text(), "CPU 24% · 99°");
        assert_eq!(
            vis_99.blocks[0].two_line_bottom_tone,
            SpanTone::Value(AlertLevel::Critical)
        );
        let plan_99 =
            build_left_items(&cfg, &taskbar_cfg, true, vis_99.availability).expect("plan 99");
        assert_eq!(plan_54.desired_left_dip, plan_99.desired_left_dip);
    }
}
