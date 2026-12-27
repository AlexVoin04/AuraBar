pub mod watcher;

use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_RoamingAppData, SHGetKnownFolderPath, KF_FLAG_CREATE};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to resolve %APPDATA% directory")]
    AppDataNotFound,
    #[error("I/O error accessing config {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse config TOML: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("failed to serialize config TOML: {0}")]
    Serialize(#[from] toml::ser::Error),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct AuraConfig {
    pub general: GeneralConfig,
    pub taskbar: TaskbarConfig,
    pub appearance: AppearanceConfig,
    pub shyness: ShynessConfig,
    pub tray: TrayConfig,
    pub start_menu: StartMenuConfig,
}


impl AuraConfig {
    pub fn validate(&mut self) {
        self.taskbar.bottom_margin_dip = self.taskbar.bottom_margin_dip.clamp(0.0, 64.0);
        self.taskbar.edge_margin_dip = self.taskbar.edge_margin_dip.clamp(0.0, 64.0);
        self.taskbar.segment_gap_dip = self.taskbar.segment_gap_dip.clamp(0.0, 64.0);
        self.taskbar.jump_list_max_items = self.taskbar.jump_list_max_items.clamp(0, 30);

        self.appearance.tint_opacity = self.appearance.tint_opacity.clamp(0.0, 1.0);
        self.appearance.corner_radius_dip = self.appearance.corner_radius_dip.clamp(0.0, 24.0);

        self.shyness.show_delay_ms = self.shyness.show_delay_ms.clamp(0, 2000);
        self.shyness.hide_delay_ms = self.shyness.hide_delay_ms.clamp(0, 5000);
        self.shyness.animation_ms = self.shyness.animation_ms.clamp(50, 1000);
        self.shyness.trigger_height_px = self.shyness.trigger_height_px.clamp(1, 8);

        if !self.tray.volume_wheel_step.is_finite() {
            self.tray.volume_wheel_step = 0.02;
        }
        self.tray.volume_wheel_step = self.tray.volume_wheel_step.clamp(0.01, 0.20);

        if !self.tray.overflow_icon_size_dip.is_finite() {
            self.tray.overflow_icon_size_dip = 16.0;
        }
        self.tray.overflow_icon_size_dip = self.tray.overflow_icon_size_dip.clamp(12.0, 28.0);

        if !self.tray.overflow_tile_size_dip.is_finite() {
            self.tray.overflow_tile_size_dip = 34.0;
        }
        let min_tile_size = (self.tray.overflow_icon_size_dip + 8.0).max(24.0);
        self.tray.overflow_tile_size_dip = self.tray.overflow_tile_size_dip.clamp(min_tile_size, 48.0);
        self.tray.max_pinned_icons = self.tray.max_pinned_icons.clamp(0, 16);

        if let Some(old_backend) = self.tray.legacy_backend.take() {
            tracing::warn!(
                deprecated_backend = %old_backend,
                "Ignoring deprecated [tray].backend; TrayIconHost is always used"
            );
        }
        if let Some(old_overflow_mode) = self.tray.legacy_overflow_mode.take() {
            tracing::warn!(
                deprecated_overflow_mode = %old_overflow_mode,
                "Ignoring deprecated [tray].overflow_mode; AuraBar overflow grid is always used"
            );
        }

        self.start_menu.max_pinned_items = self.start_menu.max_pinned_items.clamp(1, 20);
    }

    pub fn load_from_str(content: &str) -> Result<Self, ConfigError> {
        let mut cfg: Self = toml::from_str(content)?;
        cfg.validate();
        Ok(cfg)
    }

    pub fn load_or_create(path: &Path) -> Result<Self, ConfigError> {
        if path.exists() {
            let content = fs::read_to_string(path).map_err(|source| ConfigError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            return Self::load_from_str(&content);
        }

        let mut cfg = Self::default();
        cfg.validate();
        cfg.save(path)?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
        }

        let serialized = toml::to_string_pretty(self)?;
        let tmp_path = path.with_extension("toml.tmp");
        fs::write(&tmp_path, serialized).map_err(|source| ConfigError::Io {
            path: tmp_path.clone(),
            source,
        })?;

        if let Err(rename_err) = fs::rename(&tmp_path, path) {
            // Fallback on Windows when destination exists and rename fails across FS quirks.
            if path.exists() {
                let _ = fs::remove_file(path);
                fs::rename(&tmp_path, path).map_err(|source| ConfigError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            } else {
                let _ = fs::remove_file(&tmp_path);
                return Err(ConfigError::Io {
                    path: path.to_path_buf(),
                    source: rename_err,
                });
            }
        }

        Ok(())
    }
}

pub fn default_config_path() -> Result<PathBuf, ConfigError> {
    let base = resolve_roaming_appdata().ok_or(ConfigError::AppDataNotFound)?;
    Ok(base.join("AuraBar").join("config.toml"))
}

fn resolve_roaming_appdata() -> Option<PathBuf> {
    // SAFETY: SHGetKnownFolderPath allocates a null-terminated UTF-16 string that we copy
    // and release immediately with CoTaskMemFree.
    let shell_path = unsafe {
        match SHGetKnownFolderPath(&FOLDERID_RoamingAppData, KF_FLAG_CREATE, None) {
            Ok(pwstr) => {
                let converted = pwstr.to_string().ok().map(PathBuf::from);
                CoTaskMemFree(Some(pwstr.0 as *const c_void));
                converted
            }
            Err(_) => None,
        }
    };

    shell_path.or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub hide_native_taskbar: bool,
    pub release_work_area: bool,
    pub autostart: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            hide_native_taskbar: true,
            release_work_area: true,
            autostart: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SizePreset {
    S,
    #[default]
    M,
    L,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SizeMetrics {
    pub bar_height_dip: f32,
    pub icon_size_dip: f32,
    pub padding_x_dip: f32,
    pub item_spacing_dip: f32,
    pub font_size_dip: f32,
}

impl SizePreset {
    pub fn metrics(&self) -> SizeMetrics {
        match self {
            Self::S => SizeMetrics {
                bar_height_dip: 38.0,
                icon_size_dip: 20.0,
                padding_x_dip: 8.0,
                item_spacing_dip: 4.0,
                font_size_dip: 12.0,
            },
            Self::M => SizeMetrics {
                bar_height_dip: 46.0,
                icon_size_dip: 24.0,
                padding_x_dip: 10.0,
                item_spacing_dip: 6.0,
                font_size_dip: 13.0,
            },
            Self::L => SizeMetrics {
                bar_height_dip: 54.0,
                icon_size_dip: 28.0,
                padding_x_dip: 12.0,
                item_spacing_dip: 8.0,
                font_size_dip: 14.0,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CombineMode {
    Never,
    #[default]
    WhenFull,
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MonitorWindowFilter {
    #[default]
    ThisMonitor,
    AllMonitors,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskbarConfig {
    pub size_preset: SizePreset,
    pub bottom_margin_dip: f32,
    pub edge_margin_dip: f32,
    pub segment_gap_dip: f32,
    pub enable_left_segment: bool,
    pub primary_combine_mode: CombineMode,
    pub primary_show_labels: bool,
    pub secondary_combine_mode: CombineMode,
    pub secondary_show_labels: bool,
    pub secondary_monitor_filter: MonitorWindowFilter,
    pub pinned_apps: Vec<String>,
    pub custom_start_icon: Option<String>,
    pub jump_list_max_items: usize,
}

impl Default for TaskbarConfig {
    fn default() -> Self {
        Self {
            size_preset: SizePreset::M,
            bottom_margin_dip: 8.0,
            edge_margin_dip: 12.0,
            segment_gap_dip: 8.0,
            enable_left_segment: false,
            primary_combine_mode: CombineMode::WhenFull,
            primary_show_labels: true,
            secondary_combine_mode: CombineMode::Never,
            secondary_show_labels: false,
            secondary_monitor_filter: MonitorWindowFilter::ThisMonitor,
            pinned_apps: Vec::new(),
            custom_start_icon: None,
            jump_list_max_items: 13,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackdropMode {
    #[default]
    DwmAcrylic,
    SwcaAcrylic,
    Mica,
    Solid,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceConfig {
    pub backdrop: BackdropMode,
    pub dark_mode: bool,
    pub tint_color: String,
    pub tint_opacity: f32,
    pub accent_color: String,
    pub border_color: String,
    pub show_border: bool,
    pub corner_radius_dip: f32,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            backdrop: BackdropMode::DwmAcrylic,
            dark_mode: true,
            tint_color: "#1C1C22".to_string(),
            tint_opacity: 0.72,
            accent_color: "#60CDFF".to_string(),
            border_color: "#3A3A44".to_string(),
            show_border: true,
            corner_radius_dip: 10.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShynessConfig {
    pub enabled: bool,
    pub show_delay_ms: u32,
    pub hide_delay_ms: u32,
    pub animation_ms: u32,
    pub trigger_height_px: i32,
}

impl Default for ShynessConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            show_delay_ms: 120,
            hide_delay_ms: 350,
            animation_ms: 160,
            trigger_height_px: 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OverflowStyle {
    #[default]
    Grid,
    List,
}

fn default_overflow_icon_size_dip() -> f32 {
    16.0
}

fn default_overflow_tile_size_dip() -> f32 {
    34.0
}

fn default_show_pinned_icons() -> bool {
    true
}

fn default_max_pinned_icons() -> usize {
    8
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrayConfig {
    /// Deprecated `[tray].backend` / `tray_backend` field kept strictly for backward-compatible parsing.
    #[serde(default, rename = "backend", alias = "tray_backend", skip_serializing)]
    legacy_backend: Option<String>,
    pub show_on_secondary_monitors: bool,
    pub show_chevron: bool,
    #[serde(default = "default_show_pinned_icons")]
    pub show_pinned_icons: bool,
    #[serde(default)]
    pub show_pinned_on_secondary_monitors: bool,
    #[serde(default = "default_max_pinned_icons")]
    pub max_pinned_icons: usize,
    pub show_volume: bool,
    pub show_network: bool,
    pub show_keyboard_layout: bool,
    pub show_clock: bool,
    pub show_notifications: bool,
    pub clock_show_seconds: bool,
    pub volume_wheel_step: f32,
    pub padding: SizePreset,
    /// Deprecated `[tray].overflow_mode` field kept strictly for backward-compatible parsing.
    #[serde(default, rename = "overflow_mode", skip_serializing)]
    legacy_overflow_mode: Option<String>,
    #[serde(default)]
    pub overflow_style: OverflowStyle,
    #[serde(default)]
    pub overflow_ignore: Vec<String>,
    #[serde(default = "default_overflow_icon_size_dip")]
    pub overflow_icon_size_dip: f32,
    #[serde(default = "default_overflow_tile_size_dip")]
    pub overflow_tile_size_dip: f32,
}

impl Default for TrayConfig {
    fn default() -> Self {
        Self {
            legacy_backend: None,
            show_on_secondary_monitors: true,
            show_chevron: true,
            show_pinned_icons: default_show_pinned_icons(),
            show_pinned_on_secondary_monitors: false,
            max_pinned_icons: default_max_pinned_icons(),
            show_volume: true,
            show_network: true,
            show_keyboard_layout: true,
            show_clock: true,
            show_notifications: true,
            clock_show_seconds: false,
            volume_wheel_step: 0.02,
            padding: SizePreset::M,
            legacy_overflow_mode: None,
            overflow_style: OverflowStyle::Grid,
            overflow_ignore: Vec::new(),
            overflow_icon_size_dip: default_overflow_icon_size_dip(),
            overflow_tile_size_dip: default_overflow_tile_size_dip(),
        }
    }
}

impl TrayConfig {
    pub fn any_widget_enabled(&self) -> bool {
        self.show_chevron
            || self.show_volume
            || self.show_network
            || self.show_keyboard_layout
            || self.show_clock
            || self.show_notifications
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    #[default]
    Shutdown,
    Restart,
    Sleep,
    Lock,
    SignOut,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StartMenuConfig {
    pub enabled: bool,
    pub intercept_win_key: bool,
    pub max_pinned_items: usize,
    pub power_default_action: PowerAction,
    pub right_column_items: Vec<String>,
}

impl Default for StartMenuConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            intercept_win_key: false,
            max_pinned_items: 10,
            power_default_action: PowerAction::Shutdown,
            right_column_items: vec![
                "user_profile".to_string(),
                "downloads".to_string(),
                "recent_documents".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorRgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl ColorRgba {
    pub fn parse_hex(s: &str, alpha_override: Option<f32>) -> Option<Self> {
        let hex = s.trim().strip_prefix('#')?;
        let (a, r, g, b) = match hex.len() {
            6 => (
                255u8,
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
            ),
            8 => (
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
                u8::from_str_radix(&hex[6..8], 16).ok()?,
            ),
            _ => return None,
        };

        let final_a = match alpha_override {
            Some(op) => (op.clamp(0.0, 1.0) * 255.0).round() as u8,
            None => a,
        };

        Some(Self {
            r,
            g,
            b,
            a: final_a,
        })
    }

    pub fn to_d2d_premultiplied(&self) -> D2D1_COLOR_F {
        let a = self.a as f32 / 255.0;
        D2D1_COLOR_F {
            r: (self.r as f32 / 255.0) * a,
            g: (self.g as f32 / 255.0) * a,
            b: (self.b as f32 / 255.0) * a,
            a,
        }
    }

    pub fn to_d2d_straight(&self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: self.r as f32 / 255.0,
            g: self.g as f32 / 255.0,
            b: self.b as f32 / 255.0,
            a: self.a as f32 / 255.0,
        }
    }

    /// Formats as `0xAABBGGRR` for `SetWindowCompositionAttribute` Acrylic policy.
    /// Clamps alpha to at least `1` to avoid a known Win11 SWCA full-transparent glitch.
    pub fn to_swca_abgr(&self) -> u32 {
        let safe_a = self.a.max(1) as u32;
        (safe_a << 24) | ((self.b as u32) << 16) | ((self.g as u32) << 8) | (self.r as u32)
    }

    /// Formats as Win32 `COLORREF` (`0x00BBGGRR`) for `DWMWA_BORDER_COLOR`.
    pub fn to_colorref(&self) -> u32 {
        ((self.b as u32) << 16) | ((self.g as u32) << 8) | (self.r as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrip() {
        let original = AuraConfig::default();
        let serialized = toml::to_string_pretty(&original).expect("serialize default config");
        let parsed = AuraConfig::load_from_str(&serialized).expect("parse serialized config");
        assert_eq!(original, parsed);
    }

    #[test]
    fn partial_config_uses_defaults() {
        let empty = AuraConfig::load_from_str("").expect("parse empty config");
        assert_eq!(empty, AuraConfig::default());

        let partial = AuraConfig::load_from_str("[taskbar]\nsize_preset = \"L\"\n")
            .expect("parse partial config");
        assert_eq!(partial.taskbar.size_preset, SizePreset::L);
        assert_eq!(partial.appearance, AppearanceConfig::default());
        assert_eq!(partial.shyness, ShynessConfig::default());
    }

    #[test]
    fn validate_clamps_invalid_values() {
        let mut cfg = AuraConfig::default();
        cfg.taskbar.bottom_margin_dip = -5.0;
        cfg.taskbar.edge_margin_dip = 999.0;
        cfg.taskbar.jump_list_max_items = 99;
        cfg.appearance.tint_opacity = 2.5;
        cfg.appearance.corner_radius_dip = -1.0;
        cfg.shyness.animation_ms = 5;
        cfg.shyness.trigger_height_px = 0;
        cfg.tray.volume_wheel_step = 0.50;
        cfg.start_menu.max_pinned_items = 99;
        cfg.validate();

        assert_eq!(cfg.taskbar.bottom_margin_dip, 0.0);
        assert_eq!(cfg.taskbar.edge_margin_dip, 64.0);
        assert_eq!(cfg.taskbar.jump_list_max_items, 30);
        assert_eq!(cfg.appearance.tint_opacity, 1.0);
        assert_eq!(cfg.appearance.corner_radius_dip, 0.0);
        assert_eq!(cfg.shyness.animation_ms, 50);
        assert_eq!(cfg.shyness.trigger_height_px, 1);
        assert!((cfg.tray.volume_wheel_step - 0.20).abs() < 1e-6);
        assert_eq!(cfg.start_menu.max_pinned_items, 20);
        assert_eq!(TaskbarConfig::default().jump_list_max_items, 13);

        cfg.tray.volume_wheel_step = -0.1;
        cfg.validate();
        assert!((cfg.tray.volume_wheel_step - 0.01).abs() < 1e-6);

        cfg.tray.volume_wheel_step = f32::NAN;
        cfg.tray.overflow_icon_size_dip = 4.0;
        cfg.tray.overflow_tile_size_dip = 10.0;
        cfg.validate();
        assert!((cfg.tray.volume_wheel_step - 0.02).abs() < 1e-6);
        assert!((cfg.tray.overflow_icon_size_dip - 12.0).abs() < 1e-6);
        assert!((cfg.tray.overflow_tile_size_dip - 24.0).abs() < 1e-6);

        // Tile size must always stay >= icon_size + 8.0 and <= 48.0.
        cfg.tray.overflow_icon_size_dip = 24.0;
        cfg.tray.overflow_tile_size_dip = 26.0;
        cfg.validate();
        assert!((cfg.tray.overflow_icon_size_dip - 24.0).abs() < 1e-6);
        assert!((cfg.tray.overflow_tile_size_dip - 32.0).abs() < 1e-6);

        cfg.tray.overflow_icon_size_dip = 99.0;
        cfg.tray.overflow_tile_size_dip = 99.0;
        cfg.validate();
        assert!((cfg.tray.overflow_icon_size_dip - 28.0).abs() < 1e-6);
        assert!((cfg.tray.overflow_tile_size_dip - 48.0).abs() < 1e-6);

        cfg.tray.overflow_icon_size_dip = f32::NAN;
        cfg.tray.overflow_tile_size_dip = f32::INFINITY;
        cfg.tray.max_pinned_icons = 99;
        cfg.validate();
        assert!((cfg.tray.overflow_icon_size_dip - 16.0).abs() < 1e-6);
        assert!((cfg.tray.overflow_tile_size_dip - 34.0).abs() < 1e-6);
        assert_eq!(cfg.tray.max_pinned_icons, 16);

        cfg.tray.max_pinned_icons = 0;
        cfg.validate();
        assert_eq!(cfg.tray.max_pinned_icons, 0);
    }

    #[test]
    fn legacy_config_without_tray_section_uses_defaults() {
        let legacy = r#"
[general]
hide_native_taskbar = true

[taskbar]
size_preset = "M"

[appearance]
dark_mode = true

[shyness]
enabled = true
"#;
        let parsed = AuraConfig::load_from_str(legacy).expect("parse legacy config without [tray]");
        assert_eq!(parsed.tray, TrayConfig::default());
        assert!(parsed.tray.any_widget_enabled());

        let partial_tray = AuraConfig::load_from_str(
            "[tray]\nshow_chevron = false\nclock_show_seconds = true\nvolume_wheel_step = 0.05\npadding = \"S\"\n",
        )
        .expect("parse partial tray config");
        assert!(!partial_tray.tray.show_chevron);
        assert!(partial_tray.tray.show_volume);
        assert!(partial_tray.tray.clock_show_seconds);
        assert!((partial_tray.tray.volume_wheel_step - 0.05).abs() < 1e-6);
        assert_eq!(partial_tray.tray.padding, SizePreset::S);
        assert_eq!(partial_tray.tray.overflow_style, OverflowStyle::Grid);
        assert!(partial_tray.tray.overflow_ignore.is_empty());
        assert!((partial_tray.tray.overflow_icon_size_dip - 16.0).abs() < 1e-6);
        assert!((partial_tray.tray.overflow_tile_size_dip - 34.0).abs() < 1e-6);

        let custom_overflow = AuraConfig::load_from_str(
            "[tray]\noverflow_mode = \"native\"\noverflow_style = \"list\"\noverflow_ignore = [\"Foo\", \"Bar\"]\noverflow_icon_size_dip = 20.0\noverflow_tile_size_dip = 24.0\n",
        )
        .expect("parse custom tray overflow config with deprecated overflow_mode");
        assert_eq!(custom_overflow.tray.overflow_style, OverflowStyle::List);
        assert_eq!(
            custom_overflow.tray.overflow_ignore,
            vec!["Foo".to_string(), "Bar".to_string()]
        );
        assert!((custom_overflow.tray.overflow_icon_size_dip - 20.0).abs() < 1e-6);
        assert!((custom_overflow.tray.overflow_tile_size_dip - 28.0).abs() < 1e-6);

        let aurabar_mode = AuraConfig::load_from_str("[tray]\noverflow_mode = \"aurabar\"\n")
            .expect("parse deprecated aurabar overflow_mode");
        assert!(aurabar_mode.tray.show_pinned_icons);
        assert!(!aurabar_mode.tray.show_pinned_on_secondary_monitors);
        assert_eq!(aurabar_mode.tray.max_pinned_icons, 8);
    }

    #[test]
    fn tray_pinned_icon_fields_parse_clamp_and_preserve_legacy_compat() {
        // Legacy [tray] section without pinned fields must fall back to defaults.
        let legacy_tray = AuraConfig::load_from_str(
            "[tray]\nshow_on_secondary_monitors = true\noverflow_mode = \"grid\"\n",
        )
        .expect("parse legacy [tray] without pinned fields");
        assert!(legacy_tray.tray.show_pinned_icons);
        assert!(!legacy_tray.tray.show_pinned_on_secondary_monitors);
        assert_eq!(legacy_tray.tray.max_pinned_icons, 8);

        // Explicit custom values including out-of-range max_pinned_icons (> 16).
        let custom = AuraConfig::load_from_str(
            "[tray]\nshow_pinned_icons = false\nshow_pinned_on_secondary_monitors = true\nmax_pinned_icons = 42\n",
        )
        .expect("parse custom pinned tray fields");
        assert!(!custom.tray.show_pinned_icons);
        assert!(custom.tray.show_pinned_on_secondary_monitors);
        assert_eq!(custom.tray.max_pinned_icons, 16);

        // Zero max_pinned_icons is explicitly allowed by 0..=16.
        let zero_max = AuraConfig::load_from_str("[tray]\nmax_pinned_icons = 0\n")
            .expect("parse max_pinned_icons = 0");
        assert!(zero_max.tray.show_pinned_icons);
        assert_eq!(zero_max.tray.max_pinned_icons, 0);
    }

    #[test]
    fn deprecated_tray_backend_and_overflow_mode_are_ignored_and_not_reserialized() {
        let legacy = AuraConfig::load_from_str(
            "[tray]\nbackend = \"uia\"\noverflow_mode = \"native\"\nshow_chevron = true\n",
        )
        .expect("parse deprecated backend and overflow_mode");
        assert_eq!(legacy.tray, TrayConfig::default());

        let alias_uia = AuraConfig::load_from_str("[tray]\ntray_backend = \"uia\"\n")
            .expect("parse deprecated tray_backend alias");
        assert_eq!(alias_uia.tray, TrayConfig::default());

        let serialized = toml::to_string_pretty(&legacy).expect("serialize normalized config");
        assert!(!serialized.contains("backend"));
        assert!(!serialized.contains("overflow_mode"));
    }

    #[test]
    fn color_parsing_and_conversions() {
        let c = ColorRgba::parse_hex("#1C1C22", Some(0.5)).expect("valid rgb hex");
        assert_eq!(c.r, 0x1C);
        assert_eq!(c.g, 0x1C);
        assert_eq!(c.b, 0x22);
        assert_eq!(c.a, 128);

        let premul = c.to_d2d_premultiplied();
        let expected_a = 128.0 / 255.0;
        assert!((premul.a - expected_a).abs() < 1e-5);
        assert!((premul.r - (0x1C as f32 / 255.0) * expected_a).abs() < 1e-5);

        let argb = ColorRgba::parse_hex("#80112233", None).expect("valid argb hex");
        assert_eq!(argb.a, 0x80);
        assert_eq!(argb.r, 0x11);
        assert_eq!(argb.g, 0x22);
        assert_eq!(argb.b, 0x33);
        assert_eq!(argb.to_swca_abgr(), 0x8033_2211);
        assert_eq!(argb.to_colorref(), 0x0033_2211);

        let zero_alpha = ColorRgba::parse_hex("#00112233", None).expect("zero alpha");
        assert_eq!(zero_alpha.to_swca_abgr() >> 24, 1);

        assert!(ColorRgba::parse_hex("112233", None).is_none());
        assert!(ColorRgba::parse_hex("#12345", None).is_none());
        assert!(ColorRgba::parse_hex("#ZZZZZZ", None).is_none());
    }
}
