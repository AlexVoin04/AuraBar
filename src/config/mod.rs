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
    pub monitor: MonitorConfig,
    pub start_menu: StartMenuConfig,
}


impl AuraConfig {
    pub fn validate(&mut self) {
        self.taskbar.bottom_margin_dip = self.taskbar.bottom_margin_dip.clamp(0.0, 64.0);
        self.taskbar.edge_margin_dip = self.taskbar.edge_margin_dip.clamp(0.0, 64.0);
        self.taskbar.segment_gap_dip = self.taskbar.segment_gap_dip.clamp(0.0, 64.0);
        self.taskbar.jump_list_max_items = self.taskbar.jump_list_max_items.clamp(0, 30);

        if !self.appearance.corner_radius_dip.is_finite() {
            self.appearance.corner_radius_dip = 10.0;
        }
        self.appearance.corner_radius_dip = self.appearance.corner_radius_dip.clamp(0.0, 24.0);
        self.appearance
            .dark
            .validate(ThemePaletteConfig::default_dark());
        self.appearance
            .light
            .validate(ThemePaletteConfig::default_light());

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

        self.monitor.refresh_interval_ms = self.monitor.refresh_interval_ms.clamp(500, 10_000);
        self.monitor.warn_load_percent = self.monitor.warn_load_percent.clamp(50, 100);
        self.monitor.warn_temp_celsius = self.monitor.warn_temp_celsius.clamp(50, 105);
        self.monitor.normalize_metric_order();

        self.start_menu.pinned_limit = self.start_menu.pinned_limit.clamp(1, 24);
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

/// Maximum size of `%APPDATA%\AuraBar\aurabar.log` before startup rotation (`2 MiB`).
pub const LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

pub fn default_config_path() -> Result<PathBuf, ConfigError> {
    let base = resolve_roaming_appdata().ok_or(ConfigError::AppDataNotFound)?;
    Ok(base.join("AuraBar").join("config.toml"))
}

/// Returns `%APPDATA%\AuraBar\aurabar.log` (falling back to `%TEMP%\AuraBar\aurabar.log`
/// only if Roaming AppData cannot be resolved).
pub fn log_file_path() -> PathBuf {
    let base = resolve_roaming_appdata().unwrap_or_else(std::env::temp_dir);
    base.join("AuraBar").join("aurabar.log")
}

/// Rotates `path` to `<path>.old` (overwriting any previous `.old` file) if it exists
/// and its byte length strictly exceeds `max_bytes`.
///
/// Returns `Ok(true)` if the file was rotated, `Ok(false)` if no rotation was needed.
pub fn rotate_log_if_needed(path: &Path, max_bytes: u64) -> std::io::Result<bool> {
    let metadata = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };

    if metadata.len() <= max_bytes {
        return Ok(false);
    }

    let mut old_os = path.as_os_str().to_os_string();
    old_os.push(".old");
    let old_path = PathBuf::from(old_os);

    if old_path.exists() {
        fs::remove_file(&old_path)?;
    }
    fs::rename(path, &old_path)?;
    Ok(true)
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

/// Controls which open windows are displayed on each monitor's taskbar (applies symmetrically to
/// both the primary and secondary monitors).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MonitorWindowFilter {
    /// Show only windows located on that specific monitor (default).
    #[default]
    ThisMonitor,
    /// Show all open system windows on every monitor's taskbar.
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
    /// Symmetric multi-monitor window filter applied to **all** monitors (primary and secondary).
    /// Kept under the `secondary_monitor_filter` key for full `config.toml` backward compatibility.
    #[serde(alias = "monitor_window_filter")]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackdropMode {
    #[default]
    DwmAcrylic,
    SwcaAcrylic,
    Mica,
    Solid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemePaletteConfig {
    #[serde(alias = "tint_color")]
    pub background_color: String,
    pub accent_color: String,
    pub border_color: String,
    #[serde(alias = "tint_opacity")]
    pub opacity: f32,
}

impl ThemePaletteConfig {
    pub fn default_dark() -> Self {
        Self {
            background_color: "#1C1C22".to_string(),
            accent_color: "#60CDFF".to_string(),
            border_color: "#3A3A44".to_string(),
            opacity: 0.85,
        }
    }

    pub fn default_light() -> Self {
        Self {
            background_color: "#F3F3F5".to_string(),
            accent_color: "#0067C0".to_string(),
            border_color: "#D0D4DC".to_string(),
            opacity: 0.88,
        }
    }

    pub fn validate(&mut self, defaults: Self) {
        if !self.opacity.is_finite() {
            self.opacity = defaults.opacity;
        }
        self.opacity = self.opacity.clamp(0.0, 1.0);

        if ColorRgba::parse_hex(&self.background_color, None).is_none() {
            self.background_color = defaults.background_color;
        }
        if ColorRgba::parse_hex(&self.accent_color, None).is_none() {
            self.accent_color = defaults.accent_color;
        }
        if ColorRgba::parse_hex(&self.border_color, None).is_none() {
            self.border_color = defaults.border_color;
        }
    }
}

impl Default for ThemePaletteConfig {
    fn default() -> Self {
        Self::default_dark()
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct PartialThemePaletteConfig {
    #[serde(alias = "tint_color")]
    background_color: Option<String>,
    accent_color: Option<String>,
    border_color: Option<String>,
    #[serde(alias = "tint_opacity")]
    opacity: Option<f32>,
}

impl PartialThemePaletteConfig {
    fn merge_into(self, target: &mut ThemePaletteConfig) {
        if let Some(bg) = self.background_color {
            target.background_color = bg;
        }
        if let Some(acc) = self.accent_color {
            target.accent_color = acc;
        }
        if let Some(br) = self.border_color {
            target.border_color = br;
        }
        if let Some(op) = self.opacity {
            target.opacity = op;
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawAppearanceConfig {
    backdrop: Option<BackdropMode>,
    theme_mode: Option<ThemeMode>,
    dark_mode: Option<bool>,
    #[serde(alias = "background_color")]
    tint_color: Option<String>,
    #[serde(alias = "opacity")]
    tint_opacity: Option<f32>,
    accent_color: Option<String>,
    border_color: Option<String>,
    show_border: Option<bool>,
    corner_radius_dip: Option<f32>,
    dark: Option<PartialThemePaletteConfig>,
    light: Option<PartialThemePaletteConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "RawAppearanceConfig")]
pub struct AppearanceConfig {
    pub backdrop: BackdropMode,
    pub theme_mode: ThemeMode,
    pub show_border: bool,
    pub corner_radius_dip: f32,
    pub dark: ThemePaletteConfig,
    pub light: ThemePaletteConfig,
}

impl From<RawAppearanceConfig> for AppearanceConfig {
    fn from(raw: RawAppearanceConfig) -> Self {
        let defaults = Self::default();
        let theme_mode = raw.theme_mode.unwrap_or_else(|| match raw.dark_mode {
            Some(false) => ThemeMode::Light,
            _ => ThemeMode::Dark,
        });

        let mut dark = ThemePaletteConfig::default_dark();
        if let Some(d) = raw.dark {
            d.merge_into(&mut dark);
        } else {
            if let Some(bg) = raw.tint_color {
                dark.background_color = bg;
            }
            if let Some(acc) = raw.accent_color {
                dark.accent_color = acc;
            }
            if let Some(br) = raw.border_color {
                dark.border_color = br;
            }
            if let Some(op) = raw.tint_opacity {
                dark.opacity = op;
            }
        }

        let mut light = ThemePaletteConfig::default_light();
        if let Some(l) = raw.light {
            l.merge_into(&mut light);
        }

        Self {
            backdrop: raw.backdrop.unwrap_or(defaults.backdrop),
            theme_mode,
            show_border: raw.show_border.unwrap_or(defaults.show_border),
            corner_radius_dip: raw.corner_radius_dip.unwrap_or(defaults.corner_radius_dip),
            dark,
            light,
        }
    }
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            backdrop: BackdropMode::DwmAcrylic,
            theme_mode: ThemeMode::Dark,
            show_border: true,
            corner_radius_dip: 10.0,
            dark: ThemePaletteConfig::default_dark(),
            light: ThemePaletteConfig::default_light(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedThemePalette {
    pub is_dark: bool,
    pub background: ColorRgba,
    pub opacity: f32,
    pub border: ColorRgba,
    pub accent: ColorRgba,
    pub text_on_accent: ColorRgba,
    pub text_primary: ColorRgba,
    pub text_secondary: ColorRgba,
    pub text_muted: ColorRgba,
    pub text_disabled: ColorRgba,
    pub icon_glyph: ColorRgba,
    pub icon_dim: ColorRgba,
    pub hover_fill: ColorRgba,
    pub pressed_fill: ColorRgba,
    pub active_fill: ColorRgba,
    pub inactive_pill: ColorRgba,
    pub fallback_badge_fill: ColorRgba,
    pub popup_background: ColorRgba,
    pub popup_border: ColorRgba,
    pub separator: ColorRgba,
    pub scrollbar_thumb: ColorRgba,
    pub warning: ColorRgba,
    pub critical: ColorRgba,
}

fn parse_border_rgba(hex: &str, default_alpha: u8, fallback: ColorRgba) -> ColorRgba {
    let trimmed = hex.trim();
    let Some(stripped) = trimmed.strip_prefix('#') else {
        return fallback;
    };
    let alpha_override = if stripped.len() == 6 {
        Some(default_alpha as f32 / 255.0)
    } else {
        None
    };
    ColorRgba::parse_hex(trimmed, alpha_override).unwrap_or(fallback)
}

impl AppearanceConfig {
    pub fn is_dark_effective(&self, system_is_dark: bool) -> bool {
        match self.theme_mode {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => system_is_dark,
        }
    }

    pub fn palette(&self, is_dark: bool) -> &ThemePaletteConfig {
        if is_dark {
            &self.dark
        } else {
            &self.light
        }
    }

    pub fn palette_mut(&mut self, is_dark: bool) -> &mut ThemePaletteConfig {
        if is_dark {
            &mut self.dark
        } else {
            &mut self.light
        }
    }

    pub fn active_palette(&self, system_is_dark: bool) -> &ThemePaletteConfig {
        self.palette(self.is_dark_effective(system_is_dark))
    }

    pub fn resolve_theme_with_system(&self, system_is_dark: bool) -> ResolvedThemePalette {
        let is_dark = self.is_dark_effective(system_is_dark);
        let pal = self.palette(is_dark);
        let default_opacity = if is_dark { 0.85 } else { 0.88 };
        let opacity = if pal.opacity.is_finite() {
            pal.opacity.clamp(0.0, 1.0)
        } else {
            default_opacity
        };
        let op_a = (opacity * 255.0).round() as u8;

        let (background, border, accent) = if is_dark {
            let bg = ColorRgba::parse_hex(&pal.background_color, Some(opacity))
                .unwrap_or(ColorRgba::new(0x1C, 0x1C, 0x22, op_a));
            let br = parse_border_rgba(
                &pal.border_color,
                0xCC,
                ColorRgba::new(0x3A, 0x3A, 0x44, 0xCC),
            );
            let acc = ColorRgba::parse_hex(&pal.accent_color, Some(1.0))
                .unwrap_or(ColorRgba::new(0x60, 0xCD, 0xFF, 0xFF));
            (bg, br, acc)
        } else {
            let bg = ColorRgba::parse_hex(&pal.background_color, Some(opacity))
                .unwrap_or(ColorRgba::new(0xF3, 0xF3, 0xF5, op_a));
            let br = parse_border_rgba(
                &pal.border_color,
                0xE0,
                ColorRgba::new(0xD0, 0xD4, 0xDC, 0xE0),
            );
            let acc = ColorRgba::parse_hex(&pal.accent_color, Some(1.0))
                .unwrap_or(ColorRgba::new(0x00, 0x67, 0xC0, 0xFF));
            (bg, br, acc)
        };

        let text_on_accent = if accent.relative_luminance() > 0.28 {
            ColorRgba::new(0x0F, 0x17, 0x22, 0xFF)
        } else {
            ColorRgba::new(0xFF, 0xFF, 0xFF, 0xFF)
        };

        if is_dark {
            let popup_background =
                background.with_opacity((opacity.max(0.82) * 0.92).clamp(0.75, 0.96));
            ResolvedThemePalette {
                is_dark: true,
                background,
                opacity,
                border,
                accent,
                text_on_accent,
                text_primary: ColorRgba::new(0xF4, 0xF5, 0xFA, 0xF7),
                text_secondary: ColorRgba::new(0xCC, 0xD1, 0xDE, 0xD9),
                text_muted: ColorRgba::new(0xA8, 0xB0, 0xC2, 0xC4),
                text_disabled: ColorRgba::new(0xA8, 0xB0, 0xC2, 0x66),
                icon_glyph: ColorRgba::new(0xF4, 0xF5, 0xFA, 0xF5),
                icon_dim: ColorRgba::new(0xD6, 0xDC, 0xE8, 0x5C),
                hover_fill: ColorRgba::new(0xFF, 0xFF, 0xFF, 0x1A),
                pressed_fill: ColorRgba::new(0xFF, 0xFF, 0xFF, 0x29),
                active_fill: ColorRgba::new(0xFF, 0xFF, 0xFF, 0x1F),
                inactive_pill: ColorRgba::new(0xD9, 0xDE, 0xEB, 0x7A),
                fallback_badge_fill: ColorRgba::new(0xFF, 0xFF, 0xFF, 0x24),
                popup_background,
                popup_border: border,
                separator: ColorRgba::new(0xFF, 0xFF, 0xFF, 0x24),
                scrollbar_thumb: ColorRgba::new(0xFF, 0xFF, 0xFF, 0x47),
                warning: ColorRgba::new(0xFC, 0xBF, 0x42, 0xFA),
                critical: ColorRgba::new(0xF5, 0x6B, 0x6B, 0xFA),
            }
        } else {
            let popup_background =
                background.with_opacity((opacity.max(0.86) * 0.94).clamp(0.80, 0.97));
            ResolvedThemePalette {
                is_dark: false,
                background,
                opacity,
                border,
                accent,
                text_on_accent,
                text_primary: ColorRgba::new(0x18, 0x18, 0x1D, 0xF8),
                text_secondary: ColorRgba::new(0x36, 0x3A, 0x45, 0xEB),
                text_muted: ColorRgba::new(0x4E, 0x52, 0x5E, 0xE0),
                text_disabled: ColorRgba::new(0x4E, 0x52, 0x5E, 0x73),
                icon_glyph: ColorRgba::new(0x18, 0x18, 0x1D, 0xF5),
                icon_dim: ColorRgba::new(0x4E, 0x52, 0x5E, 0x66),
                hover_fill: ColorRgba::new(0x00, 0x00, 0x00, 0x10),
                pressed_fill: ColorRgba::new(0x00, 0x00, 0x00, 0x24),
                active_fill: ColorRgba::new(0x00, 0x00, 0x00, 0x1C),
                inactive_pill: ColorRgba::new(0x3A, 0x3E, 0x4A, 0x85),
                fallback_badge_fill: ColorRgba::new(0x00, 0x00, 0x00, 0x1A),
                popup_background,
                popup_border: border,
                separator: ColorRgba::new(0x00, 0x00, 0x00, 0x1F),
                scrollbar_thumb: ColorRgba::new(0x00, 0x00, 0x00, 0x40),
                warning: ColorRgba::new(0xB8, 0x6B, 0x00, 0xFA),
                critical: ColorRgba::new(0xC4, 0x23, 0x23, 0xFA),
            }
        }
    }

    pub fn resolve_theme(&self) -> ResolvedThemePalette {
        let system_is_dark = match self.theme_mode {
            ThemeMode::System => crate::win32::dwm::query_windows_system_is_dark(),
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
        };
        self.resolve_theme_with_system(system_is_dark)
    }
}

impl AuraConfig {
    pub fn resolve_theme_with_system(&self, system_is_dark: bool) -> ResolvedThemePalette {
        self.appearance.resolve_theme_with_system(system_is_dark)
    }

    pub fn resolve_theme(&self) -> ResolvedThemePalette {
        self.appearance.resolve_theme()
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MonitorLayoutStyle {
    #[default]
    Inline,
    TwoLine,
    Bars,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RamDisplayMode {
    #[default]
    Percent,
    UsedGb,
    UsedTotalGb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorMetricGroup {
    Cpu,
    Gpu,
    Ram,
    Net,
}

impl MonitorMetricGroup {
    pub const ALL: [Self; 4] = [Self::Cpu, Self::Gpu, Self::Ram, Self::Net];
}

fn default_monitor_metric_order() -> Vec<MonitorMetricGroup> {
    MonitorMetricGroup::ALL.to_vec()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MonitorTempSource {
    #[default]
    Auto,
    BuiltinOnly,
    Hwinfo,
    Afterburner,
    Rtss,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorConfig {
    pub show_on_secondary_monitors: bool,
    pub refresh_interval_ms: u32,
    pub layout_style: MonitorLayoutStyle,
    #[serde(default)]
    pub temp_source: MonitorTempSource,
    pub show_cpu_load: bool,
    pub show_cpu_temp: bool,
    pub show_gpu_load: bool,
    pub show_gpu_temp: bool,
    pub show_vram: bool,
    pub show_ram: bool,
    pub ram_display_mode: RamDisplayMode,
    pub show_network_speed: bool,
    #[serde(default = "default_monitor_metric_order")]
    pub metric_order: Vec<MonitorMetricGroup>,
    pub warn_load_percent: u8,
    pub warn_temp_celsius: u8,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            show_on_secondary_monitors: false,
            refresh_interval_ms: 1500,
            layout_style: MonitorLayoutStyle::Inline,
            temp_source: MonitorTempSource::Auto,
            show_cpu_load: true,
            show_cpu_temp: false,
            show_gpu_load: true,
            show_gpu_temp: true,
            show_vram: false,
            show_ram: true,
            ram_display_mode: RamDisplayMode::Percent,
            show_network_speed: false,
            metric_order: default_monitor_metric_order(),
            warn_load_percent: 85,
            warn_temp_celsius: 80,
        }
    }
}

impl MonitorConfig {
    pub fn any_cpu_metric_enabled(&self) -> bool {
        self.show_cpu_load || self.show_cpu_temp
    }

    pub fn any_gpu_metric_enabled(&self) -> bool {
        self.show_gpu_load || self.show_gpu_temp || self.show_vram
    }

    pub fn any_metric_enabled(&self) -> bool {
        self.any_cpu_metric_enabled()
            || self.any_gpu_metric_enabled()
            || self.show_ram
            || self.show_network_speed
    }

    /// Deduplicates `metric_order` preserving first-seen positions and appends any missing groups
    /// from [`MonitorMetricGroup::ALL`] so every group is represented exactly once.
    pub fn normalize_metric_order(&mut self) {
        let mut normalized = Vec::with_capacity(MonitorMetricGroup::ALL.len());
        for &group in &self.metric_order {
            if !normalized.contains(&group) {
                normalized.push(group);
            }
        }
        for group in MonitorMetricGroup::ALL {
            if !normalized.contains(&group) {
                normalized.push(group);
            }
        }
        self.metric_order = normalized;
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
    SwitchUser,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StartMenuConfig {
    pub enabled: bool,
    pub intercept_win_key: bool,
    #[serde(alias = "max_pinned_items")]
    pub pinned_limit: usize,
    pub show_uwp_folder: bool,
    pub show_user_folder: bool,
    pub show_downloads: bool,
    pub show_recent_documents: bool,
    pub power_default_action: PowerAction,
}

impl Default for StartMenuConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            intercept_win_key: false,
            pinned_limit: 10,
            show_uwp_folder: true,
            show_user_folder: true,
            show_downloads: true,
            show_recent_documents: true,
            power_default_action: PowerAction::Shutdown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ColorRgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl ColorRgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn with_alpha(self, a: u8) -> Self {
        Self {
            r: self.r,
            g: self.g,
            b: self.b,
            a,
        }
    }

    pub fn with_opacity(self, opacity: f32) -> Self {
        let clamped = if opacity.is_finite() {
            opacity.clamp(0.0, 1.0)
        } else {
            1.0
        };
        Self {
            r: self.r,
            g: self.g,
            b: self.b,
            a: (clamped * 255.0).round() as u8,
        }
    }

    /// Computes WCAG 2.1 relative luminance in `0.0..=1.0` from sRGB channels.
    pub fn relative_luminance(self) -> f32 {
        fn linearize(channel: u8) -> f32 {
            let c = channel as f32 / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * linearize(self.r) + 0.7152 * linearize(self.g) + 0.0722 * linearize(self.b)
    }

    /// Computes WCAG 2.1 contrast ratio between two opaque RGB colors (`1.0..=21.0`).
    pub fn contrast_ratio(self, other: Self) -> f32 {
        let l1 = self.relative_luminance();
        let l2 = other.relative_luminance();
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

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
        cfg.appearance.dark.opacity = 2.5;
        cfg.appearance.light.opacity = -0.5;
        cfg.appearance.dark.background_color = "invalid".to_string();
        cfg.appearance.light.accent_color = "#12345".to_string();
        cfg.appearance.corner_radius_dip = -1.0;
        cfg.shyness.animation_ms = 5;
        cfg.shyness.trigger_height_px = 0;
        cfg.tray.volume_wheel_step = 0.50;
        cfg.start_menu.pinned_limit = 99;
        cfg.validate();

        assert_eq!(cfg.taskbar.bottom_margin_dip, 0.0);
        assert_eq!(cfg.taskbar.edge_margin_dip, 64.0);
        assert_eq!(cfg.taskbar.jump_list_max_items, 30);
        assert_eq!(cfg.appearance.dark.opacity, 1.0);
        assert_eq!(cfg.appearance.light.opacity, 0.0);
        assert_eq!(cfg.appearance.dark.background_color, "#1C1C22");
        assert_eq!(cfg.appearance.light.accent_color, "#0067C0");
        assert_eq!(cfg.appearance.corner_radius_dip, 0.0);
        assert_eq!(cfg.shyness.animation_ms, 50);
        assert_eq!(cfg.shyness.trigger_height_px, 1);
        assert!((cfg.tray.volume_wheel_step - 0.20).abs() < 1e-6);
        assert_eq!(cfg.start_menu.pinned_limit, 24);
        assert_eq!(TaskbarConfig::default().jump_list_max_items, 13);

        cfg.start_menu.pinned_limit = 0;
        cfg.validate();
        assert_eq!(cfg.start_menu.pinned_limit, 1);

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

    #[test]
    fn start_menu_config_legacy_defaults_validation_and_roundtrip() {
        // Legacy config without [start_menu] must default to native Win11 Start (`enabled = false`).
        let legacy = r#"
[general]
hide_native_taskbar = true

[taskbar]
size_preset = "M"
"#;
        let parsed = AuraConfig::load_from_str(legacy).expect("parse legacy config without [start_menu]");
        assert!(!parsed.start_menu.enabled);
        assert!(!parsed.start_menu.intercept_win_key);
        assert_eq!(parsed.start_menu.pinned_limit, 10);
        assert!(parsed.start_menu.show_uwp_folder);
        assert!(parsed.start_menu.show_user_folder);
        assert!(parsed.start_menu.show_downloads);
        assert!(parsed.start_menu.show_recent_documents);
        assert_eq!(parsed.start_menu.power_default_action, PowerAction::Shutdown);

        // Legacy field alias (`max_pinned_items`) and unknown legacy fields (`right_column_items`)
        // remain backward-compatible and clamp to 1..=24.
        let old_schema = r#"
[start_menu]
max_pinned_items = 40
right_column_items = ["user_profile", "downloads"]
"#;
        let migrated = AuraConfig::load_from_str(old_schema).expect("parse legacy [start_menu] fields");
        assert_eq!(migrated.start_menu.pinned_limit, 24);
        assert!(!migrated.start_menu.enabled);

        let min_clamped = AuraConfig::load_from_str("[start_menu]\npinned_limit = 0\n")
            .expect("parse zero pinned_limit");
        assert_eq!(min_clamped.start_menu.pinned_limit, 1);

        // Explicit [start_menu] values round-trip cleanly across all fields including SwitchUser.
        let mut custom = AuraConfig::default();
        custom.start_menu = StartMenuConfig {
            enabled: true,
            intercept_win_key: true,
            pinned_limit: 16,
            show_uwp_folder: false,
            show_user_folder: true,
            show_downloads: false,
            show_recent_documents: false,
            power_default_action: PowerAction::SwitchUser,
        };
        let toml_text = toml::to_string_pretty(&custom).expect("serialize custom [start_menu]");
        assert!(toml_text.contains("[start_menu]"));
        assert!(toml_text.contains("pinned_limit = 16"));
        assert!(toml_text.contains("power_default_action = \"switch_user\""));

        let reloaded = AuraConfig::load_from_str(&toml_text).expect("deserialize custom [start_menu]");
        assert_eq!(reloaded.start_menu, custom.start_menu);
    }

    #[test]
    fn rotate_log_if_needed_rotates_and_overwrites_old_file() {
        let dir = std::env::temp_dir().join(format!(
            "aurabar_log_rotate_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");

        let log_path = dir.join("aurabar.log");
        let old_path = dir.join("aurabar.log.old");

        // Missing file -> no rotation.
        assert!(!rotate_log_if_needed(&log_path, 16).expect("missing file check"));
        assert!(!old_path.exists());

        // File at or below limit -> no rotation.
        fs::write(&log_path, b"0123456789abcdef").expect("write small log");
        assert!(!rotate_log_if_needed(&log_path, 16).expect("at-limit check"));
        assert!(log_path.exists());
        assert!(!old_path.exists());

        // File above limit -> renamed to .old.
        fs::write(&log_path, b"0123456789abcdefX").expect("write oversized log 1");
        assert!(rotate_log_if_needed(&log_path, 16).expect("first rotation"));
        assert!(!log_path.exists());
        assert_eq!(fs::read(&old_path).expect("read .old 1"), b"0123456789abcdefX");

        // Second rotation overwrites existing .old on Windows.
        fs::write(&log_path, b"SECOND_OVERSIZED_LOG_PAYLOAD").expect("write oversized log 2");
        assert!(rotate_log_if_needed(&log_path, 16).expect("second rotation"));
        assert!(!log_path.exists());
        assert_eq!(
            fs::read(&old_path).expect("read .old 2"),
            b"SECOND_OVERSIZED_LOG_PAYLOAD"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn secondary_monitor_filter_backward_compat_and_roundtrip() {
        // Default must remain ThisMonitor.
        let default_cfg = AuraConfig::default();
        assert_eq!(
            default_cfg.taskbar.secondary_monitor_filter,
            MonitorWindowFilter::ThisMonitor
        );

        let this_mon =
            AuraConfig::load_from_str("[taskbar]\nsecondary_monitor_filter = \"this_monitor\"\n")
                .expect("parse secondary_monitor_filter = this_monitor");
        assert_eq!(
            this_mon.taskbar.secondary_monitor_filter,
            MonitorWindowFilter::ThisMonitor
        );

        let all_mon =
            AuraConfig::load_from_str("[taskbar]\nsecondary_monitor_filter = \"all_monitors\"\n")
                .expect("parse secondary_monitor_filter = all_monitors");
        assert_eq!(
            all_mon.taskbar.secondary_monitor_filter,
            MonitorWindowFilter::AllMonitors
        );

        // Alias `monitor_window_filter` is also accepted cleanly.
        let alias_all =
            AuraConfig::load_from_str("[taskbar]\nmonitor_window_filter = \"all_monitors\"\n")
                .expect("parse monitor_window_filter alias");
        assert_eq!(
            alias_all.taskbar.secondary_monitor_filter,
            MonitorWindowFilter::AllMonitors
        );

        // Serializes under backward-compatible `secondary_monitor_filter` key and round-trips.
        let serialized = toml::to_string_pretty(&all_mon).expect("serialize all_monitors config");
        assert!(serialized.contains("secondary_monitor_filter = \"all_monitors\""));
        let reparsed = AuraConfig::load_from_str(&serialized).expect("reparse all_monitors config");
        assert_eq!(
            reparsed.taskbar.secondary_monitor_filter,
            MonitorWindowFilter::AllMonitors
        );
    }

    #[test]
    fn monitor_config_legacy_defaults_clamping_and_metric_order_normalization() {
        // Legacy config without [monitor] loads cleanly with Inline style and valid defaults.
        let legacy = r#"
[general]
hide_native_taskbar = true

[taskbar]
size_preset = "M"
"#;
        let parsed = AuraConfig::load_from_str(legacy).expect("parse legacy config without [monitor]");
        assert_eq!(parsed.monitor, MonitorConfig::default());
        assert!(!parsed.taskbar.enable_left_segment);
        assert_eq!(parsed.monitor.layout_style, MonitorLayoutStyle::Inline);
        assert_eq!(parsed.monitor.refresh_interval_ms, 1500);
        assert!(!parsed.monitor.show_on_secondary_monitors);
        assert!(parsed.monitor.show_cpu_load);
        assert!(!parsed.monitor.show_cpu_temp);
        assert!(parsed.monitor.show_gpu_load);
        assert!(parsed.monitor.show_gpu_temp);
        assert!(!parsed.monitor.show_vram);
        assert!(parsed.monitor.show_ram);
        assert_eq!(parsed.monitor.ram_display_mode, RamDisplayMode::Percent);
        assert!(!parsed.monitor.show_network_speed);
        assert_eq!(
            parsed.monitor.metric_order,
            vec![
                MonitorMetricGroup::Cpu,
                MonitorMetricGroup::Gpu,
                MonitorMetricGroup::Ram,
                MonitorMetricGroup::Net,
            ]
        );
        assert_eq!(parsed.monitor.warn_load_percent, 85);
        assert_eq!(parsed.monitor.warn_temp_celsius, 80);

        // Out-of-range values clamp, duplicate metric_order entries deduplicate, missing append.
        let messy = r#"
[monitor]
show_on_secondary_monitors = true
refresh_interval_ms = 50
layout_style = "bars"
ram_display_mode = "used_total_gb"
metric_order = ["gpu", "ram", "gpu"]
warn_load_percent = 10
warn_temp_celsius = 200
"#;
        let clamped = AuraConfig::load_from_str(messy).expect("parse clamped [monitor]");
        assert!(clamped.monitor.show_on_secondary_monitors);
        assert_eq!(clamped.monitor.refresh_interval_ms, 500);
        assert_eq!(clamped.monitor.layout_style, MonitorLayoutStyle::Bars);
        assert_eq!(clamped.monitor.ram_display_mode, RamDisplayMode::UsedTotalGb);
        assert_eq!(clamped.monitor.warn_load_percent, 50);
        assert_eq!(clamped.monitor.warn_temp_celsius, 105);
        assert_eq!(
            clamped.monitor.metric_order,
            vec![
                MonitorMetricGroup::Gpu,
                MonitorMetricGroup::Ram,
                MonitorMetricGroup::Cpu,
                MonitorMetricGroup::Net,
            ]
        );

        // Upper refresh_interval_ms / lower warn_temp / upper warn_load and empty metric_order.
        let extremes = r#"
[monitor]
refresh_interval_ms = 999999
warn_load_percent = 250
warn_temp_celsius = 1
metric_order = []
"#;
        let ext = AuraConfig::load_from_str(extremes).expect("parse extreme [monitor]");
        assert_eq!(ext.monitor.refresh_interval_ms, 10_000);
        assert_eq!(ext.monitor.warn_load_percent, 100);
        assert_eq!(ext.monitor.warn_temp_celsius, 50);
        assert_eq!(ext.monitor.metric_order, MonitorMetricGroup::ALL.to_vec());

        // Round-trip serialization preserves all fields.
        let ser = toml::to_string_pretty(&clamped).expect("serialize monitor config");
        assert!(ser.contains("[monitor]"));
        let reparsed = AuraConfig::load_from_str(&ser).expect("reparse monitor config");
        assert_eq!(reparsed.monitor, clamped.monitor);
    }

    #[test]
    fn monitor_temp_source_variants_roundtrip_and_legacy_compat() {
        // Legacy [monitor] section without temp_source defaults cleanly to Auto.
        let legacy = AuraConfig::load_from_str(
            "[monitor]\nshow_cpu_temp = true\nlayout_style = \"inline\"\n",
        )
        .expect("parse legacy [monitor] without temp_source");
        assert_eq!(legacy.monitor.temp_source, MonitorTempSource::Auto);
        assert!(legacy.monitor.show_cpu_temp);

        let cases = [
            ("auto", MonitorTempSource::Auto),
            ("builtin_only", MonitorTempSource::BuiltinOnly),
            ("hwinfo", MonitorTempSource::Hwinfo),
            ("afterburner", MonitorTempSource::Afterburner),
            ("rtss", MonitorTempSource::Rtss),
        ];

        for (raw, expected) in cases {
            let toml_in = format!("[monitor]\ntemp_source = \"{raw}\"\n");
            let parsed = AuraConfig::load_from_str(&toml_in).expect("parse temp_source variant");
            assert_eq!(parsed.monitor.temp_source, expected);

            let ser = toml::to_string_pretty(&parsed).expect("serialize temp_source variant");
            assert!(ser.contains(&format!("temp_source = \"{raw}\"")));
            let reparsed = AuraConfig::load_from_str(&ser).expect("reparse temp_source variant");
            assert_eq!(reparsed.monitor.temp_source, expected);
        }
    }

    #[test]
    fn legacy_appearance_dark_mode_and_root_fields_migrate_without_breaking_light_palette() {
        // 1. Legacy dark_mode = false without theme_mode -> ThemeMode::Light, light defaults intact.
        let legacy_light = AuraConfig::load_from_str(
            r##"
[appearance]
dark_mode = false
tint_color = "#111216"
tint_opacity = 0.61
accent_color = "#FF6B6B"
border_color = "#444852"
"##,
        )
        .expect("parse legacy dark_mode = false");
        assert_eq!(legacy_light.appearance.theme_mode, ThemeMode::Light);
        assert_eq!(legacy_light.appearance.dark.background_color, "#111216");
        assert!((legacy_light.appearance.dark.opacity - 0.61).abs() < 1e-5);
        assert_eq!(legacy_light.appearance.dark.accent_color, "#FF6B6B");
        assert_eq!(legacy_light.appearance.dark.border_color, "#444852");
        assert_eq!(
            legacy_light.appearance.light,
            ThemePaletteConfig::default_light()
        );

        // 2. Legacy dark_mode = true without theme_mode -> ThemeMode::Dark, root aliases work.
        let legacy_dark = AuraConfig::load_from_str(
            r##"
[appearance]
dark_mode = true
background_color = "#161E2E"
opacity = 0.77
"##,
        )
        .expect("parse legacy dark_mode = true");
        assert_eq!(legacy_dark.appearance.theme_mode, ThemeMode::Dark);
        assert_eq!(legacy_dark.appearance.dark.background_color, "#161E2E");
        assert!((legacy_dark.appearance.dark.opacity - 0.77).abs() < 1e-5);
        assert_eq!(
            legacy_dark.appearance.light,
            ThemePaletteConfig::default_light()
        );

        // 3. Explicit theme_mode takes priority over legacy dark_mode.
        let override_mode = AuraConfig::load_from_str(
            r#"
[appearance]
theme_mode = "system"
dark_mode = false
"#,
        )
        .expect("parse theme_mode overriding dark_mode");
        assert_eq!(override_mode.appearance.theme_mode, ThemeMode::System);

        // 4. Partial [appearance.light] merges onto light defaults, never dark defaults.
        let partial_light = AuraConfig::load_from_str(
            r##"
[appearance]
theme_mode = "light"

[appearance.light]
background_color = "#F7F4EE"
"##,
        )
        .expect("parse partial [appearance.light]");
        assert_eq!(partial_light.appearance.light.background_color, "#F7F4EE");
        assert_eq!(
            partial_light.appearance.light.accent_color,
            ThemePaletteConfig::default_light().accent_color
        );
        assert_eq!(
            partial_light.appearance.light.border_color,
            ThemePaletteConfig::default_light().border_color
        );
        assert!(
            (partial_light.appearance.light.opacity - ThemePaletteConfig::default_light().opacity)
                .abs()
                < 1e-5
        );
        assert_eq!(
            partial_light.appearance.dark,
            ThemePaletteConfig::default_dark()
        );

        // 5. Serialized config emits theme_mode + [appearance.dark] + [appearance.light] and omits legacy dark_mode.
        let ser = toml::to_string_pretty(&partial_light).expect("serialize dual-theme config");
        assert!(ser.contains("theme_mode = \"light\""));
        assert!(ser.contains("[appearance.dark]"));
        assert!(ser.contains("[appearance.light]"));
        assert!(!ser.contains("dark_mode"));
        let reparsed = AuraConfig::load_from_str(&ser).expect("reparse dual-theme config");
        assert_eq!(reparsed.appearance, partial_light.appearance);
    }

    #[test]
    fn independent_dark_and_light_palettes_roundtrip_and_validate() {
        let mut cfg = AuraConfig::default();
        cfg.appearance.theme_mode = ThemeMode::Dark;
        cfg.appearance.dark = ThemePaletteConfig {
            background_color: "#162421".to_string(),
            accent_color: "#34D399".to_string(),
            border_color: "#2E403B".to_string(),
            opacity: 0.78,
        };
        cfg.appearance.light = ThemePaletteConfig {
            background_color: "#E8F0F8".to_string(),
            accent_color: "#2563EB".to_string(),
            border_color: "#C4D2E2".to_string(),
            opacity: 0.92,
        };
        cfg.validate();

        let ser = toml::to_string_pretty(&cfg).expect("serialize custom palettes");
        let reparsed = AuraConfig::load_from_str(&ser).expect("reparse custom palettes");
        assert_eq!(reparsed.appearance.dark, cfg.appearance.dark);
        assert_eq!(reparsed.appearance.light, cfg.appearance.light);

        // Invalid values in one palette reset strictly to that palette's defaults.
        let mut bad = cfg.clone();
        bad.appearance.dark.background_color = "bad".to_string();
        bad.appearance.dark.opacity = f32::NAN;
        bad.appearance.light.accent_color = "not_hex".to_string();
        bad.appearance.light.border_color = "#12".to_string();
        bad.appearance.light.opacity = 1.9;
        bad.validate();

        assert_eq!(bad.appearance.dark.background_color, "#1C1C22");
        assert!((bad.appearance.dark.opacity - 0.85).abs() < 1e-5);
        assert_eq!(bad.appearance.dark.accent_color, "#34D399");
        assert_eq!(bad.appearance.light.background_color, "#E8F0F8");
        assert_eq!(bad.appearance.light.accent_color, "#0067C0");
        assert_eq!(bad.appearance.light.border_color, "#D0D4DC");
        assert!((bad.appearance.light.opacity - 1.0).abs() < 1e-5);
    }

    #[test]
    fn resolved_theme_palette_polarity_and_wcag_aa_contrast() {
        let mut cfg = AuraConfig::default();

        // Dark mode polarity & contrast across curated dark backgrounds.
        cfg.appearance.theme_mode = ThemeMode::Dark;
        for hex in [
            "#1C1C22", "#141418", "#161E2E", "#1E242B", "#162421", "#241820",
        ] {
            cfg.appearance.dark.background_color = hex.to_string();
            let p = cfg.resolve_theme_with_system(false);
            assert!(p.is_dark);
            assert!(p.background.relative_luminance() < 0.05, "dark bg {hex}");
            assert!(p.text_primary.relative_luminance() > 0.8);
            assert!(
                p.text_primary.contrast_ratio(p.background) >= 4.5,
                "dark text_primary contrast on {hex}"
            );
            assert!(
                p.text_secondary.contrast_ratio(p.background) >= 4.5,
                "dark text_secondary contrast on {hex}"
            );
            assert!(
                p.text_muted.contrast_ratio(p.background) >= 4.5,
                "dark text_muted contrast on {hex}"
            );
            assert!(
                p.icon_glyph.contrast_ratio(p.background) >= 4.5,
                "dark icon_glyph contrast on {hex}"
            );
            assert!(
                p.text_on_accent.contrast_ratio(p.accent) >= 4.5,
                "dark text_on_accent contrast"
            );
            // Dark hover fill uses light translucent white.
            assert_eq!((p.hover_fill.r, p.hover_fill.g, p.hover_fill.b), (255, 255, 255));
        }

        // Light mode polarity & contrast across curated light backgrounds.
        cfg.appearance.theme_mode = ThemeMode::Light;
        for hex in [
            "#F3F3F5", "#F7F4EE", "#E8F0F8", "#E2E5EC", "#E6F3F0", "#EFEBF7",
        ] {
            cfg.appearance.light.background_color = hex.to_string();
            let p = cfg.resolve_theme_with_system(true);
            assert!(!p.is_dark);
            assert!(p.background.relative_luminance() > 0.7, "light bg {hex}");
            assert!(p.text_primary.relative_luminance() < 0.05);
            assert!(
                p.text_primary.contrast_ratio(p.background) >= 4.5,
                "light text_primary contrast on {hex}"
            );
            assert!(
                p.text_secondary.contrast_ratio(p.background) >= 4.5,
                "light text_secondary contrast on {hex}"
            );
            assert!(
                p.text_muted.contrast_ratio(p.background) >= 4.5,
                "light text_muted contrast on {hex}"
            );
            assert!(
                p.icon_glyph.contrast_ratio(p.background) >= 4.5,
                "light icon_glyph contrast on {hex}"
            );
            assert!(
                p.text_on_accent.contrast_ratio(p.accent) >= 4.5,
                "light text_on_accent contrast"
            );
            // Light hover/active fills use soft translucent black (never white).
            assert_eq!((p.hover_fill.r, p.hover_fill.g, p.hover_fill.b), (0, 0, 0));
            assert_eq!((p.active_fill.r, p.active_fill.g, p.active_fill.b), (0, 0, 0));
            assert_eq!(
                (p.pressed_fill.r, p.pressed_fill.g, p.pressed_fill.b),
                (0, 0, 0)
            );
        }

        // System mode dynamically follows the supplied Windows system theme flag.
        cfg.appearance.theme_mode = ThemeMode::System;
        assert!(cfg.resolve_theme_with_system(true).is_dark);
        assert!(!cfg.resolve_theme_with_system(false).is_dark);
    }
}
