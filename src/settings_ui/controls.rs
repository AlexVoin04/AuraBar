//! Data model, section definitions, and pure `AuraConfig` bindings for the native settings UI.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::LPARAM;

use crate::config::{
    AuraConfig, BackdropMode, CombineMode, MonitorLayoutStyle, MonitorMetricGroup,
    MonitorTempSource, MonitorWindowFilter, OverflowStyle, PowerAction, RamDisplayMode, SizePreset,
    ThemeMode,
};
use crate::monitor::gpu::GpuBackendKind;
use crate::monitor::temp_bridge::TempBridgeStatus;
use crate::monitor::MonitorDiagnosticsSnapshot;
use crate::win32::autostart::AutostartStatus;
use crate::win32::dwm::{native_dwm_corner_mode_and_radius, CornerClipMode};
use crate::win32::uiaccess_status_text;

/// Duration (in ms) during which the second click confirms "Reset to defaults".
pub const RESET_CONFIRM_TIMEOUT_MS: u64 = 4_000;

/// Navigation sections shown in the left sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsSection {
    Taskbar,
    Shyness,
    Tray,
    Monitor,
    StartMenu,
    System,
}

impl SettingsSection {
    pub const ALL: [Self; 6] = [
        Self::Taskbar,
        Self::Shyness,
        Self::Tray,
        Self::Monitor,
        Self::StartMenu,
        Self::System,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Taskbar => "Панель задач",
            Self::Shyness => "Автоскрытие",
            Self::Tray => "Системный трей",
            Self::Monitor => "Мониторинг",
            Self::StartMenu => "Меню Пуск",
            Self::System => "Система",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::Taskbar => "Размер, фон, цвета, окна и мониторы",
            Self::Shyness => "Задержки, анимация и зона срабатывания Intelli-Hide",
            Self::Tray => "Виджеты правого сегмента, закреплённые значки и меню ^",
            Self::Monitor => "Левый сегмент телеметрии, метрики, пороги и датчики",
            Self::StartMenu => "Преднастройки фирменного меню «Пуск» (Этап 4A)",
            Self::System => "Автозапуск Windows, файлы конфигурации, сброс и диагностика",
        }
    }

    /// Encodes an optional target section into `WM_APP_OPEN_SETTINGS`'s `LPARAM`.
    pub fn to_lparam(section: Option<Self>) -> LPARAM {
        let code = match section {
            None => 0,
            Some(Self::Taskbar) => 1,
            Some(Self::Shyness) => 2,
            Some(Self::Tray) => 3,
            Some(Self::Monitor) => 4,
            Some(Self::StartMenu) => 5,
            Some(Self::System) => 6,
        };
        LPARAM(code)
    }

    /// Decodes `WM_APP_OPEN_SETTINGS`'s `LPARAM` back into an optional target section.
    pub fn from_lparam(lparam: LPARAM) -> Option<Self> {
        match lparam.0 {
            1 => Some(Self::Taskbar),
            2 => Some(Self::Shyness),
            3 => Some(Self::Tray),
            4 => Some(Self::Monitor),
            5 => Some(Self::StartMenu),
            6 => Some(Self::System),
            _ => None,
        }
    }
}

/// Which theme palette block (`[appearance.dark]` or `[appearance.light]`) is currently being
/// edited in the settings UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EditingPalette {
    #[default]
    Dark,
    Light,
}

impl EditingPalette {
    pub fn from_is_dark(is_dark: bool) -> Self {
        if is_dark {
            Self::Dark
        } else {
            Self::Light
        }
    }

    pub fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }

    pub fn to_index(self) -> usize {
        match self {
            Self::Dark => 0,
            Self::Light => 1,
        }
    }

    pub fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Light,
            _ => Self::Dark,
        }
    }
}

/// Curated dark background tint presets (`#RRGGBB`, label).
pub const DARK_BG_COLOR_PRESETS: &[(&str, &str)] = &[
    ("#1C1C22", "Графит"),
    ("#141418", "Глубокий уголь"),
    ("#161E2E", "Тёмно-синий"),
    ("#1E242B", "Сланцевый"),
    ("#162421", "Тёмный изумруд"),
    ("#241820", "Бордовый нуар"),
];

/// Curated light background tint presets (`#RRGGBB`, label).
pub const LIGHT_BG_COLOR_PRESETS: &[(&str, &str)] = &[
    ("#F3F3F5", "Светлый акрил"),
    ("#F7F4EE", "Тёплый фарфор"),
    ("#E8F0F8", "Ледяной туман"),
    ("#E2E5EC", "Светлый кварц"),
    ("#E6F3F0", "Мятный шёлк"),
    ("#EFEBF7", "Лавандовый дым"),
];

/// Curated Fluent accent color presets for dark theme (`#RRGGBB`, label).
pub const DARK_ACCENT_COLOR_PRESETS: &[(&str, &str)] = &[
    ("#60CDFF", "Голубой"),
    ("#A78BFA", "Лавандовый"),
    ("#34D399", "Изумрудный"),
    ("#FB923C", "Оранжевый"),
    ("#F472B6", "Розовый"),
    ("#FACC15", "Янтарный"),
];

/// Curated deep high-contrast Fluent accent color presets for light theme (`#RRGGBB`, label).
pub const LIGHT_ACCENT_COLOR_PRESETS: &[(&str, &str)] = &[
    ("#0067C0", "Синий"),
    ("#6D28D9", "Фиолетовый"),
    ("#059669", "Изумрудный"),
    ("#D97706", "Янтарный"),
    ("#DB2777", "Малиновый"),
    ("#2563EB", "Королевский синий"),
];

pub fn bg_presets_for(palette: EditingPalette) -> &'static [(&'static str, &'static str)] {
    match palette {
        EditingPalette::Dark => DARK_BG_COLOR_PRESETS,
        EditingPalette::Light => LIGHT_BG_COLOR_PRESETS,
    }
}

pub fn accent_presets_for(palette: EditingPalette) -> &'static [(&'static str, &'static str)] {
    match palette {
        EditingPalette::Dark => DARK_ACCENT_COLOR_PRESETS,
        EditingPalette::Light => LIGHT_ACCENT_COLOR_PRESETS,
    }
}

pub fn editing_palette_for_theme_mode(mode: ThemeMode, system_is_dark: bool) -> EditingPalette {
    let is_dark = match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => system_is_dark,
    };
    EditingPalette::from_is_dark(is_dark)
}

pub fn apply_palette_target_select(index: usize) -> EditingPalette {
    EditingPalette::from_index(index)
}

/// Strongly-typed identifier for every interactive control in the settings UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingId {
    // Section 1: Taskbar & Appearance
    SizePreset,
    ThemeMode,
    PaletteTarget,
    BackdropMode,
    TintOpacity,
    TintColor,
    AccentColor,
    ShowBorder,
    CornerRadiusDip,
    BottomMarginDip,
    EdgeMarginDip,
    SegmentGapDip,
    EnableLeftSegment,
    PrimaryCombineMode,
    PrimaryShowLabels,
    SecondaryCombineMode,
    SecondaryShowLabels,
    MonitorWindowFilter,
    JumpListMaxItems,

    // Section 2: Shyness
    ShynessEnabled,
    ShowDelayMs,
    HideDelayMs,
    AnimationMs,
    TriggerHeightPx,

    // Section 3: System Tray
    TrayShowOnSecondary,
    TrayPadding,
    TrayShowChevron,
    TrayShowPinnedIcons,
    TrayShowPinnedOnSecondary,
    TrayMaxPinnedIcons,
    TrayShowVolume,
    TrayVolumeWheelStep,
    TrayShowNetwork,
    TrayShowKeyboardLayout,
    TrayShowClock,
    TrayClockShowSeconds,
    TrayShowNotifications,
    TrayOverflowStyle,
    TrayOverflowIconSizeDip,
    TrayOverflowTileSizeDip,

    // Section 4: System Monitoring
    MonitorShowOnSecondary,
    MonitorLayoutStyle,
    MonitorRefreshIntervalMs,
    MonitorShowCpuLoad,
    MonitorShowCpuTemp,
    MonitorShowGpuLoad,
    MonitorShowGpuTemp,
    MonitorShowVram,
    MonitorShowRam,
    MonitorRamDisplayMode,
    MonitorShowNetworkSpeed,
    MonitorMetricOrder,
    MonitorWarnLoadPercent,
    MonitorWarnTempCelsius,
    MonitorTempSource,
    MonitorRefreshDiagnostics,

    // Section 5: Start Menu (Stage 4A scaffold)
    StartMenuEnabled,
    StartMenuInterceptWinKey,
    StartMenuPinnedLimit,
    StartMenuShowUwpFolder,
    StartMenuShowUserFolder,
    StartMenuShowDownloads,
    StartMenuShowRecentDocuments,
    StartMenuPowerDefaultAction,

    // Section 6: System
    AutostartToggle,
    OpenConfigFile,
    OpenLogFile,
    ResetDefaults,
}

/// Interactive control variant rendered inside a setting card.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlKind {
    Toggle {
        checked: bool,
    },
    Segmented {
        options: &'static [&'static str],
        selected: usize,
    },
    Stepper {
        current_label: &'static str,
        index: usize,
        count: usize,
    },
    Slider {
        value: f32,
        min: f32,
        max: f32,
        step: f32,
        value_text: String,
    },
    ColorPicker {
        current_hex: String,
        presets: &'static [(&'static str, &'static str)],
    },
    OrderList {
        items: Vec<&'static str>,
    },
    ActionButton {
        button_label: String,
        danger: bool,
        armed: bool,
    },
}

/// Visual items displayed inside the scrollable right content pane.
#[derive(Debug, Clone, PartialEq)]
pub enum ContentItem {
    SectionHeading(String),
    InfoBanner {
        title: String,
        body: String,
    },
    SettingCard {
        id: SettingId,
        title: String,
        subtitle: Option<String>,
        badge: Option<String>,
        enabled: bool,
        control: ControlKind,
    },
    DiagnosticsCard {
        title: String,
        rows: Vec<(String, String)>,
    },
}

/// Live system metadata injected into Section 5 («Система»).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemDiagnosticsSnapshot {
    pub autostart: AutostartStatus,
    pub uiaccess_enabled: bool,
    pub config_path_display: String,
    pub log_path_display: String,
    pub version: &'static str,
}

/// Two-step confirmation state machine for "Reset to defaults" without a modal `MessageBoxW`.
#[derive(Debug, Clone, Default)]
pub struct ResetConfirmState {
    armed_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetClickOutcome {
    Armed,
    Confirmed,
}

impl ResetConfirmState {
    pub fn new() -> Self {
        Self { armed_at: None }
    }

    pub fn is_armed(&self, now: Instant) -> bool {
        self.armed_at.is_some_and(|t| {
            now.saturating_duration_since(t) < Duration::from_millis(RESET_CONFIRM_TIMEOUT_MS)
        })
    }

    pub fn click(&mut self, now: Instant) -> ResetClickOutcome {
        if self.is_armed(now) {
            self.armed_at = None;
            ResetClickOutcome::Confirmed
        } else {
            self.armed_at = Some(now);
            ResetClickOutcome::Armed
        }
    }

    pub fn expire_if_needed(&mut self, now: Instant) -> bool {
        if let Some(t) = self.armed_at {
            if now.saturating_duration_since(t) >= Duration::from_millis(RESET_CONFIRM_TIMEOUT_MS) {
                self.armed_at = None;
                return true;
            }
        }
        false
    }

    pub fn disarm(&mut self) {
        self.armed_at = None;
    }
}

const SIZE_PRESET_LABELS: &[&str] = &["S", "M", "L"];
const THEME_MODE_LABELS: &[&str] = &["Тёмная", "Светлая", "Как в Windows"];
const PALETTE_TARGET_LABELS: &[&str] = &["Тёмная", "Светлая"];
const BACKDROP_LABELS: &[&str] = &["Acrylic", "SWCA", "Mica", "Solid"];
const CORNER_PRESET_LABELS: &[&str] = &["0 px", "4 px", "8 px"];
const COMBINE_LABELS: &[&str] = &["Никогда", "Авто", "Всегда"];
const MONITOR_FILTER_LABELS: &[&str] = &["На этом", "На всех"];
const OVERFLOW_STYLE_LABELS: &[&str] = &["Сетка", "Список"];
const MONITOR_LAYOUT_LABELS: &[&str] = &["В строку", "В две строки", "С полосками"];
const RAM_DISPLAY_LABELS: &[&str] = &["%", "Занято ГБ", "ГБ / Всего"];
const TEMP_SOURCES: [MonitorTempSource; 5] = [
    MonitorTempSource::Auto,
    MonitorTempSource::BuiltinOnly,
    MonitorTempSource::Hwinfo,
    MonitorTempSource::Afterburner,
    MonitorTempSource::Rtss,
];
const POWER_ACTIONS: [PowerAction; 6] = [
    PowerAction::Shutdown,
    PowerAction::Restart,
    PowerAction::Sleep,
    PowerAction::Lock,
    PowerAction::SignOut,
    PowerAction::SwitchUser,
];

fn size_preset_to_index(p: SizePreset) -> usize {
    match p {
        SizePreset::S => 0,
        SizePreset::M => 1,
        SizePreset::L => 2,
    }
}

fn index_to_size_preset(idx: usize) -> SizePreset {
    match idx {
        0 => SizePreset::S,
        2 => SizePreset::L,
        _ => SizePreset::M,
    }
}

fn theme_mode_to_index(m: ThemeMode) -> usize {
    match m {
        ThemeMode::Dark => 0,
        ThemeMode::Light => 1,
        ThemeMode::System => 2,
    }
}

fn index_to_theme_mode(idx: usize) -> ThemeMode {
    match idx {
        1 => ThemeMode::Light,
        2 => ThemeMode::System,
        _ => ThemeMode::Dark,
    }
}

fn backdrop_to_index(m: BackdropMode) -> usize {
    match m {
        BackdropMode::DwmAcrylic => 0,
        BackdropMode::SwcaAcrylic => 1,
        BackdropMode::Mica => 2,
        BackdropMode::Solid => 3,
    }
}

fn index_to_backdrop(idx: usize) -> BackdropMode {
    match idx {
        1 => BackdropMode::SwcaAcrylic,
        2 => BackdropMode::Mica,
        3 => BackdropMode::Solid,
        _ => BackdropMode::DwmAcrylic,
    }
}

fn corner_radius_to_native_preset_index(radius_dip: f32) -> usize {
    match native_dwm_corner_mode_and_radius(radius_dip).0 {
        CornerClipMode::NativeSquare => 0,
        CornerClipMode::NativeSmall => 1,
        CornerClipMode::NativeRound | CornerClipMode::LayeredSolid => 2,
    }
}

fn native_preset_index_to_corner_radius(idx: usize) -> f32 {
    match idx {
        0 => 0.0,
        1 => 4.0,
        _ => 8.0,
    }
}

fn combine_to_index(c: CombineMode) -> usize {
    match c {
        CombineMode::Never => 0,
        CombineMode::WhenFull => 1,
        CombineMode::Always => 2,
    }
}

fn index_to_combine(idx: usize) -> CombineMode {
    match idx {
        0 => CombineMode::Never,
        2 => CombineMode::Always,
        _ => CombineMode::WhenFull,
    }
}

fn monitor_filter_to_index(f: MonitorWindowFilter) -> usize {
    match f {
        MonitorWindowFilter::ThisMonitor => 0,
        MonitorWindowFilter::AllMonitors => 1,
    }
}

fn index_to_monitor_filter(idx: usize) -> MonitorWindowFilter {
    match idx {
        1 => MonitorWindowFilter::AllMonitors,
        _ => MonitorWindowFilter::ThisMonitor,
    }
}

fn overflow_style_to_index(s: OverflowStyle) -> usize {
    match s {
        OverflowStyle::Grid => 0,
        OverflowStyle::List => 1,
    }
}

fn index_to_overflow_style(idx: usize) -> OverflowStyle {
    match idx {
        1 => OverflowStyle::List,
        _ => OverflowStyle::Grid,
    }
}

fn power_action_to_index(p: PowerAction) -> usize {
    POWER_ACTIONS.iter().position(|&x| x == p).unwrap_or(0)
}

fn power_action_label(p: PowerAction) -> &'static str {
    match p {
        PowerAction::Shutdown => "Завершение работы",
        PowerAction::Restart => "Перезагрузка",
        PowerAction::Sleep => "Сон",
        PowerAction::Lock => "Блокировка",
        PowerAction::SignOut => "Выход из системы",
        PowerAction::SwitchUser => "Смена пользователя",
    }
}

fn monitor_layout_to_index(s: MonitorLayoutStyle) -> usize {
    match s {
        MonitorLayoutStyle::Inline => 0,
        MonitorLayoutStyle::TwoLine => 1,
        MonitorLayoutStyle::Bars => 2,
    }
}

fn index_to_monitor_layout(idx: usize) -> MonitorLayoutStyle {
    match idx {
        1 => MonitorLayoutStyle::TwoLine,
        2 => MonitorLayoutStyle::Bars,
        _ => MonitorLayoutStyle::Inline,
    }
}

fn ram_display_to_index(m: RamDisplayMode) -> usize {
    match m {
        RamDisplayMode::Percent => 0,
        RamDisplayMode::UsedGb => 1,
        RamDisplayMode::UsedTotalGb => 2,
    }
}

fn index_to_ram_display(idx: usize) -> RamDisplayMode {
    match idx {
        1 => RamDisplayMode::UsedGb,
        2 => RamDisplayMode::UsedTotalGb,
        _ => RamDisplayMode::Percent,
    }
}

fn temp_source_to_index(s: MonitorTempSource) -> usize {
    TEMP_SOURCES.iter().position(|&x| x == s).unwrap_or(0)
}

fn temp_source_label(s: MonitorTempSource) -> &'static str {
    match s {
        MonitorTempSource::Auto => "Авто",
        MonitorTempSource::BuiltinOnly => "Встроенные",
        MonitorTempSource::Hwinfo => "HWiNFO64",
        MonitorTempSource::Afterburner => "Afterburner",
        MonitorTempSource::Rtss => "RTSS",
    }
}

fn metric_group_label(g: MonitorMetricGroup) -> &'static str {
    match g {
        MonitorMetricGroup::Cpu => "ЦП",
        MonitorMetricGroup::Gpu => "GPU",
        MonitorMetricGroup::Ram => "ОЗУ",
        MonitorMetricGroup::Net => "Сеть",
    }
}

/// Formats `monitor.refresh_interval_ms` concisely (`500 мс`, `1.5 с`, `2 с`).
pub fn format_refresh_interval_ms(ms: u32) -> String {
    if ms < 1000 {
        format!("{ms} мс")
    } else if ms % 1000 == 0 {
        format!("{} с", ms / 1000)
    } else if ms % 100 == 0 {
        format!("{:.1} с", ms as f32 / 1000.0)
    } else {
        format!("{:.2} с", ms as f32 / 1000.0)
    }
}

/// Builds the list of content items for the currently selected section.
pub fn build_section_items(
    section: SettingsSection,
    config: &AuraConfig,
    editing_palette: EditingPalette,
    system_is_dark: bool,
    sys: &SystemDiagnosticsSnapshot,
    monitor_diag: &MonitorDiagnosticsSnapshot,
    reset_armed: bool,
) -> Vec<ContentItem> {
    match section {
        SettingsSection::Taskbar => {
            build_taskbar_section(config, editing_palette, system_is_dark)
        }
        SettingsSection::Shyness => build_shyness_section(config),
        SettingsSection::Tray => build_tray_section(config),
        SettingsSection::Monitor => build_monitor_section(config, monitor_diag),
        SettingsSection::StartMenu => build_start_menu_section(config),
        SettingsSection::System => build_system_section(sys, reset_armed),
    }
}

fn build_taskbar_section(
    config: &AuraConfig,
    editing_palette: EditingPalette,
    system_is_dark: bool,
) -> Vec<ContentItem> {
    let tb = &config.taskbar;
    let ap = &config.appearance;
    let active_is_dark = ap.is_dark_effective(system_is_dark);
    let edit_pal = ap.palette(editing_palette.is_dark());
    let opacity_pct = (edit_pal.opacity * 100.0).round() as i32;
    let theme_subtitle = match ap.theme_mode {
        ThemeMode::Dark => "Тёмная тема для панели, попапов и окна настроек".to_string(),
        ThemeMode::Light => "Светлая тема для панели, попапов и окна настроек".to_string(),
        ThemeMode::System => {
            let cur = if system_is_dark { "тёмная" } else { "светлая" };
            format!("Следует теме Windows (сейчас: {cur})")
        }
    };
    let palette_is_active = editing_palette.is_dark() == active_is_dark;
    let palette_name = if editing_palette.is_dark() {
        "тёмная"
    } else {
        "светлая"
    };
    let palette_subtitle = if palette_is_active {
        format!("Редактируется активная палитра ({palette_name})")
    } else {
        format!("Редактируется неактивная палитра ({palette_name}) — цвета сохраняются отдельно")
    };

    vec![
        ContentItem::SectionHeading("Внешний вид".to_string()),
        ContentItem::SettingCard {
            id: SettingId::SizePreset,
            title: "Размер панели".to_string(),
            subtitle: Some("Высота сегментов, размер иконок и отступы (S / M / L)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Segmented {
                options: SIZE_PRESET_LABELS,
                selected: size_preset_to_index(tb.size_preset),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::ThemeMode,
            title: "Тема оформления".to_string(),
            subtitle: Some(theme_subtitle),
            badge: None,
            enabled: true,
            control: ControlKind::Segmented {
                options: THEME_MODE_LABELS,
                selected: theme_mode_to_index(ap.theme_mode),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::PaletteTarget,
            title: "Настройка палитры".to_string(),
            subtitle: Some(palette_subtitle),
            badge: None,
            enabled: true,
            control: ControlKind::Segmented {
                options: PALETTE_TARGET_LABELS,
                selected: editing_palette.to_index(),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::BackdropMode,
            title: "Стиль фона".to_string(),
            subtitle: Some("Материал поверхности DWM Acrylic / SWCA / Mica / Solid".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Segmented {
                options: BACKDROP_LABELS,
                selected: backdrop_to_index(ap.backdrop),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TintOpacity,
            title: "Прозрачность фона".to_string(),
            subtitle: Some(format!("Плотность тонирующего слоя ({palette_name} палитра)")),
            badge: None,
            enabled: true,
            control: ControlKind::Slider {
                value: opacity_pct as f32,
                min: 0.0,
                max: 100.0,
                step: 2.0,
                value_text: format!("{opacity_pct}%"),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TintColor,
            title: "Цвет фона".to_string(),
            subtitle: Some(format!("Оттенок плавающих сегментов ({palette_name} палитра)")),
            badge: None,
            enabled: true,
            control: ControlKind::ColorPicker {
                current_hex: edit_pal.background_color.clone(),
                presets: bg_presets_for(editing_palette),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::AccentColor,
            title: "Акцентный цвет".to_string(),
            subtitle: Some(format!("Индикаторы и выделения ({palette_name} палитра)")),
            badge: None,
            enabled: true,
            control: ControlKind::ColorPicker {
                current_hex: edit_pal.accent_color.clone(),
                presets: accent_presets_for(editing_palette),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::ShowBorder,
            title: "Контурная рамка".to_string(),
            subtitle: Some("Тонкая 1px граница вокруг каждого сегмента".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: ap.show_border,
            },
        },
        if ap.backdrop == BackdropMode::Solid {
            ContentItem::SettingCard {
                id: SettingId::CornerRadiusDip,
                title: "Скругление углов".to_string(),
                subtitle: Some("Сглаженный радиус (0 — углы, 24 — капсула)".to_string()),
                badge: None,
                enabled: true,
                control: ControlKind::Slider {
                    value: ap.corner_radius_dip.round(),
                    min: 0.0,
                    max: 24.0,
                    step: 1.0,
                    value_text: format!("{} px", ap.corner_radius_dip.round() as i32),
                },
            }
        } else {
            ContentItem::SettingCard {
                id: SettingId::CornerRadiusDip,
                title: "Скругление углов".to_string(),
                subtitle: Some("Пресет Win11 (капсула — в Solid)".to_string()),
                badge: None,
                enabled: true,
                control: ControlKind::Segmented {
                    options: CORNER_PRESET_LABELS,
                    selected: corner_radius_to_native_preset_index(ap.corner_radius_dip),
                },
            }
        },
        ContentItem::SectionHeading("Отступы и сегменты".to_string()),
        ContentItem::SettingCard {
            id: SettingId::BottomMarginDip,
            title: "Отступ снизу".to_string(),
            subtitle: Some("Расстояние от нижнего края монитора до панели".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Slider {
                value: tb.bottom_margin_dip.round(),
                min: 0.0,
                max: 64.0,
                step: 1.0,
                value_text: format!("{} px", tb.bottom_margin_dip.round() as i32),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::EdgeMarginDip,
            title: "Боковой отступ".to_string(),
            subtitle: Some("Минимальный отступ от левого и правого краёв экрана".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Slider {
                value: tb.edge_margin_dip.round(),
                min: 0.0,
                max: 64.0,
                step: 1.0,
                value_text: format!("{} px", tb.edge_margin_dip.round() as i32),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::SegmentGapDip,
            title: "Зазор между сегментами".to_string(),
            subtitle: Some("Промежуток между левым, центральным и правым сегментами".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Slider {
                value: tb.segment_gap_dip.round(),
                min: 0.0,
                max: 64.0,
                step: 1.0,
                value_text: format!("{} px", tb.segment_gap_dip.round() as i32),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::EnableLeftSegment,
            title: "Левый сегмент".to_string(),
            subtitle: Some("Показывать дополнительный левый плавающий сегмент".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tb.enable_left_segment,
            },
        },
        ContentItem::SectionHeading("Окна, мониторы и Jump Lists".to_string()),
        ContentItem::SettingCard {
            id: SettingId::PrimaryCombineMode,
            title: "Группировка (основной монитор)".to_string(),
            subtitle: Some("Объединение нескольких окон одного приложения".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Segmented {
                options: COMBINE_LABELS,
                selected: combine_to_index(tb.primary_combine_mode),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::PrimaryShowLabels,
            title: "Подписи окон (основной монитор)".to_string(),
            subtitle: Some("Показывать заголовки рядом с иконками приложений".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tb.primary_show_labels,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::SecondaryCombineMode,
            title: "Группировка (доп. мониторы)".to_string(),
            subtitle: Some("Режим объединения окон на дополнительных экранах".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Segmented {
                options: COMBINE_LABELS,
                selected: combine_to_index(tb.secondary_combine_mode),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::SecondaryShowLabels,
            title: "Подписи окон (доп. мониторы)".to_string(),
            subtitle: Some("Показывать заголовки окон на дополнительных экранах".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tb.secondary_show_labels,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorWindowFilter,
            title: "Окна на мониторах".to_string(),
            subtitle: Some("Показывать на каждом экране только его окна или все".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Segmented {
                options: MONITOR_FILTER_LABELS,
                selected: monitor_filter_to_index(tb.secondary_monitor_filter),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::JumpListMaxItems,
            title: "Лимит элементов Jump List".to_string(),
            subtitle: Some("Максимум недавних файлов и задач в меню ПКМ (0 — выкл.)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Slider {
                value: tb.jump_list_max_items as f32,
                min: 0.0,
                max: 30.0,
                step: 1.0,
                value_text: format!("{}", tb.jump_list_max_items),
            },
        },
    ]
}

fn build_shyness_section(config: &AuraConfig) -> Vec<ContentItem> {
    let sh = &config.shyness;
    vec![
        ContentItem::SectionHeading("Интеллектуальное автоскрытие (Intelli-Hide)".to_string()),
        ContentItem::SettingCard {
            id: SettingId::ShynessEnabled,
            title: "Включить автоскрытие".to_string(),
            subtitle: Some("Скрывать панель, когда окно перекрывает нижнюю зону экрана".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: sh.enabled,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::ShowDelayMs,
            title: "Задержка появления".to_string(),
            subtitle: Some("Пауза у нижнего края экрана перед показом панели".to_string()),
            badge: None,
            enabled: sh.enabled,
            control: ControlKind::Slider {
                value: sh.show_delay_ms as f32,
                min: 0.0,
                max: 2000.0,
                step: 20.0,
                value_text: format!("{} мс", sh.show_delay_ms),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::HideDelayMs,
            title: "Задержка скрытия".to_string(),
            subtitle: Some("Пауза после ухода курсора из нижней зоны панели".to_string()),
            badge: None,
            enabled: sh.enabled,
            control: ControlKind::Slider {
                value: sh.hide_delay_ms as f32,
                min: 0.0,
                max: 5000.0,
                step: 50.0,
                value_text: format!("{} мс", sh.hide_delay_ms),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::AnimationMs,
            title: "Длительность анимации".to_string(),
            subtitle: Some("Плавный выезд и скрытие сегментов (ease-out cubic)".to_string()),
            badge: None,
            enabled: sh.enabled,
            control: ControlKind::Slider {
                value: sh.animation_ms as f32,
                min: 50.0,
                max: 1000.0,
                step: 10.0,
                value_text: format!("{} мс", sh.animation_ms),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TriggerHeightPx,
            title: "Высота зоны-триггера".to_string(),
            subtitle: Some("Толщина невидимой полосы у нижнего края монитора".to_string()),
            badge: None,
            enabled: sh.enabled,
            control: ControlKind::Slider {
                value: sh.trigger_height_px as f32,
                min: 1.0,
                max: 8.0,
                step: 1.0,
                value_text: format!("{} px", sh.trigger_height_px),
            },
        },
    ]
}

fn build_tray_section(config: &AuraConfig) -> Vec<ContentItem> {
    let tr = &config.tray;
    let vol_step_pct = (tr.volume_wheel_step * 100.0).round() as i32;

    vec![
        ContentItem::SectionHeading("Общие параметры трея".to_string()),
        ContentItem::SettingCard {
            id: SettingId::TrayShowOnSecondary,
            title: "Трей на доп. мониторах".to_string(),
            subtitle: Some("Показывать правый системный сегмент на всех экранах".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tr.show_on_secondary_monitors,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayPadding,
            title: "Плотность виджетов".to_string(),
            subtitle: Some("Внутренние отступы элементов правого сегмента".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Segmented {
                options: SIZE_PRESET_LABELS,
                selected: size_preset_to_index(tr.padding),
            },
        },
        ContentItem::SectionHeading("Значки приложений и закрепление".to_string()),
        ContentItem::SettingCard {
            id: SettingId::TrayShowChevron,
            title: "Кнопка скрытых значков «^»".to_string(),
            subtitle: Some("Открывает Fluent-сетку значков системного трея".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tr.show_chevron,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayShowPinnedIcons,
            title: "Закреплённые значки трея".to_string(),
            subtitle: Some("Показывать выбранные в Windows значки прямо на панели".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tr.show_pinned_icons,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayShowPinnedOnSecondary,
            title: "Закреплённые на доп. мониторах".to_string(),
            subtitle: Some("Дублировать закреплённые значки трея на вторичных экранах".to_string()),
            badge: None,
            enabled: tr.show_pinned_icons && tr.show_on_secondary_monitors,
            control: ControlKind::Toggle {
                checked: tr.show_pinned_on_secondary_monitors,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayMaxPinnedIcons,
            title: "Максимум закреплённых значков".to_string(),
            subtitle: Some("Ограничение числа значков на панели (0..16)".to_string()),
            badge: None,
            enabled: tr.show_pinned_icons,
            control: ControlKind::Slider {
                value: tr.max_pinned_icons as f32,
                min: 0.0,
                max: 16.0,
                step: 1.0,
                value_text: format!("{}", tr.max_pinned_icons),
            },
        },
        ContentItem::SectionHeading("Системные виджеты".to_string()),
        ContentItem::SettingCard {
            id: SettingId::TrayShowVolume,
            title: "Громкость".to_string(),
            subtitle: Some("Индикатор звука CoreAudio, mute по СКМ и колесо мыши".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tr.show_volume,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayVolumeWheelStep,
            title: "Шаг громкости колесом мыши".to_string(),
            subtitle: Some("Изменение уровня звука за один щелчок колеса (1%..20%)".to_string()),
            badge: None,
            enabled: tr.show_volume,
            control: ControlKind::Slider {
                value: vol_step_pct as f32,
                min: 1.0,
                max: 20.0,
                step: 1.0,
                value_text: format!("{vol_step_pct}%"),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayShowNetwork,
            title: "Сеть".to_string(),
            subtitle: Some("Индикатор Ethernet / Wi-Fi / автономного режима".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tr.show_network,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayShowKeyboardLayout,
            title: "Раскладка клавиатуры".to_string(),
            subtitle: Some("Индикатор РУС / ENG и Fluent-меню переключения TSF".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tr.show_keyboard_layout,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayShowClock,
            title: "Часы и дата".to_string(),
            subtitle: Some("Локальное время с таймером, выровненным по границе".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tr.show_clock,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayClockShowSeconds,
            title: "Показывать секунды в часах".to_string(),
            subtitle: Some("Отображать формат ЧЧ:ММ:СС в правом сегменте".to_string()),
            badge: None,
            enabled: tr.show_clock,
            control: ControlKind::Toggle {
                checked: tr.clock_show_seconds,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayShowNotifications,
            title: "Колокольчик уведомлений".to_string(),
            subtitle: Some("Открывает Центр уведомлений Windows 11 (Win+N)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tr.show_notifications,
            },
        },
        ContentItem::SectionHeading("Всплывающий трей «^»".to_string()),
        ContentItem::SettingCard {
            id: SettingId::TrayOverflowStyle,
            title: "Стиль всплывающего трея".to_string(),
            subtitle: Some("Компактная сетка плиток или вертикальный список".to_string()),
            badge: None,
            enabled: tr.show_chevron,
            control: ControlKind::Segmented {
                options: OVERFLOW_STYLE_LABELS,
                selected: overflow_style_to_index(tr.overflow_style),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayOverflowIconSizeDip,
            title: "Размер иконки в меню «^»".to_string(),
            subtitle: Some("Размер значка внутри плитки (12..28 px)".to_string()),
            badge: None,
            enabled: tr.show_chevron,
            control: ControlKind::Slider {
                value: tr.overflow_icon_size_dip.round(),
                min: 12.0,
                max: 28.0,
                step: 1.0,
                value_text: format!("{} px", tr.overflow_icon_size_dip.round() as i32),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::TrayOverflowTileSizeDip,
            title: "Размер плитки в меню «^»".to_string(),
            subtitle: Some("Размер ячейки сетки (не меньше иконки + 8 px)".to_string()),
            badge: None,
            enabled: tr.show_chevron,
            control: ControlKind::Slider {
                value: tr.overflow_tile_size_dip.round(),
                min: 24.0,
                max: 48.0,
                step: 1.0,
                value_text: format!("{} px", tr.overflow_tile_size_dip.round() as i32),
            },
        },
    ]
}

fn build_monitor_section(
    config: &AuraConfig,
    diag: &MonitorDiagnosticsSnapshot,
) -> Vec<ContentItem> {
    let tb = &config.taskbar;
    let mon = &config.monitor;
    let mut normalized_order = mon.clone();
    normalized_order.normalize_metric_order();
    let order_labels: Vec<&'static str> = normalized_order
        .metric_order
        .iter()
        .copied()
        .map(metric_group_label)
        .collect();

    let gpu_status = match diag.gpu_backend {
        GpuBackendKind::Nvml => format!(
            "NVML — {}",
            diag.gpu_name.as_deref().unwrap_or("NVIDIA GPU")
        ),
        GpuBackendKind::Dxgi => format!(
            "DXGI fallback — {}",
            diag.gpu_name.as_deref().unwrap_or("GPU")
        ),
        GpuBackendKind::None => {
            if diag.probed {
                "Не найден".to_string()
            } else {
                "Не проверено".to_string()
            }
        }
    };

    let bridge_status = match diag.temp_bridge_status {
        TempBridgeStatus::Disabled => "Отключён (только встроенные)".to_string(),
        TempBridgeStatus::Hwinfo => match diag.cpu_temp_c {
            Some(t) => format!("HWiNFO64 • {t:.0}°C"),
            None => "HWiNFO64 (активен, без °C ЦП)".to_string(),
        },
        TempBridgeStatus::Afterburner => match diag.cpu_temp_c {
            Some(t) => format!("Afterburner • {t:.0}°C"),
            None => "Afterburner (активен, без °C ЦП)".to_string(),
        },
        TempBridgeStatus::Rtss => match diag.cpu_temp_c {
            Some(t) => format!("RTSS • {t:.0}°C"),
            None => "RTSS (активен, без °C ЦП)".to_string(),
        },
        TempBridgeStatus::None => {
            if diag.probed {
                "Не найден".to_string()
            } else {
                "Не проверено".to_string()
            }
        }
    };

    let show_temp_hint = diag.temp_bridge_status != TempBridgeStatus::Disabled
        && diag.cpu_temp_c.is_none();

    let mut items = vec![
        ContentItem::SectionHeading("Основные".to_string()),
        ContentItem::SettingCard {
            id: SettingId::EnableLeftSegment,
            title: "Левый сегмент мониторинга".to_string(),
            subtitle: Some("Показывать компактный сегмент телеметрии слева от панели задач".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: tb.enable_left_segment,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorShowOnSecondary,
            title: "Показывать на доп. мониторах".to_string(),
            subtitle: Some("Отображать сегмент мониторинга на вторичных экранах".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: mon.show_on_secondary_monitors,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorLayoutStyle,
            title: "Стиль панели".to_string(),
            subtitle: Some("Компоновка метрик на левом сегменте".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Segmented {
                options: MONITOR_LAYOUT_LABELS,
                selected: monitor_layout_to_index(mon.layout_style),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorRefreshIntervalMs,
            title: "Интервал обновления".to_string(),
            subtitle: Some("Пауза между замерами при видимой панели (0.5..10 с)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Slider {
                value: mon.refresh_interval_ms as f32,
                min: 500.0,
                max: 10_000.0,
                step: 250.0,
                value_text: format_refresh_interval_ms(mon.refresh_interval_ms),
            },
        },
        ContentItem::SectionHeading("Отображаемые метрики".to_string()),
        ContentItem::SettingCard {
            id: SettingId::MonitorShowCpuLoad,
            title: "Загрузка ЦП (%)".to_string(),
            subtitle: Some("Общая загрузка процессора (GetSystemTimes)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: mon.show_cpu_load,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorShowCpuTemp,
            title: "Температура ЦП (°C)".to_string(),
            subtitle: Some("Показывается при активном SHM-мосте температуры ЦП".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: mon.show_cpu_temp,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorShowGpuLoad,
            title: "Загрузка GPU (%)".to_string(),
            subtitle: Some("Нагрузка графического процессора (через nvml.dll)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: mon.show_gpu_load,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorShowGpuTemp,
            title: "Температура GPU (°C)".to_string(),
            subtitle: Some("Температура видеоядра (через nvml.dll)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: mon.show_gpu_temp,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorShowVram,
            title: "Видеопамять (VRAM)".to_string(),
            subtitle: Some("Занятый объём видеопамяти (NVML или DXGI fallback)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: mon.show_vram,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorShowRam,
            title: "Память (ОЗУ)".to_string(),
            subtitle: Some("Использование оперативной памяти (GlobalMemoryStatusEx)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: mon.show_ram,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorRamDisplayMode,
            title: "Формат ОЗУ".to_string(),
            subtitle: Some("Отображение памяти на левом сегменте".to_string()),
            badge: None,
            enabled: mon.show_ram,
            control: ControlKind::Segmented {
                options: RAM_DISPLAY_LABELS,
                selected: ram_display_to_index(mon.ram_display_mode),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorShowNetworkSpeed,
            title: "Скорость сети (↓ / ↑)".to_string(),
            subtitle: Some("Суммарная скорость приёма и отдачи (GetIfTable2)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: mon.show_network_speed,
            },
        },
        ContentItem::SectionHeading("Порядок блоков".to_string()),
        ContentItem::SettingCard {
            id: SettingId::MonitorMetricOrder,
            title: "Порядок групп на панели".to_string(),
            subtitle: Some("Переставляйте блоки стрелками ← / → — порядок применяется мгновенно".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::OrderList {
                items: order_labels,
            },
        },
        ContentItem::SectionHeading("Пороги подсветки".to_string()),
        ContentItem::SettingCard {
            id: SettingId::MonitorWarnLoadPercent,
            title: "Порог предупреждения нагрузки (%)".to_string(),
            subtitle: Some("Подсветка высокой загрузки ЦП, GPU и ОЗУ (50..100%)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Slider {
                value: mon.warn_load_percent as f32,
                min: 50.0,
                max: 100.0,
                step: 5.0,
                value_text: format!("{}%", mon.warn_load_percent),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::MonitorWarnTempCelsius,
            title: "Порог предупреждения температуры (°C)".to_string(),
            subtitle: Some("Подсветка высокой температуры ЦП и GPU (50..105°C)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Slider {
                value: mon.warn_temp_celsius as f32,
                min: 50.0,
                max: 105.0,
                step: 5.0,
                value_text: format!("{}°C", mon.warn_temp_celsius),
            },
        },
        ContentItem::SectionHeading("Температура ЦП и диагностика датчиков".to_string()),
        ContentItem::SettingCard {
            id: SettingId::MonitorTempSource,
            title: "Источник температуры ЦП".to_string(),
            subtitle: Some("User-space Shared Memory мост без драйверов ядра и WMI".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Stepper {
                current_label: temp_source_label(mon.temp_source),
                index: temp_source_to_index(mon.temp_source),
                count: TEMP_SOURCES.len(),
            },
        },
        ContentItem::DiagnosticsCard {
            title: "Статус датчиков".to_string(),
            rows: vec![
                ("GPU".to_string(), gpu_status),
                ("Мост °C ЦП".to_string(), bridge_status),
            ],
        },
    ];

    if show_temp_hint {
        items.push(ContentItem::InfoBanner {
            title: "Как получить °C ЦП без драйвера".to_string(),
            body: "Для °C ЦП без драйвера включите Shared Memory в HWiNFO64 или запустите MSI Afterburner.".to_string(),
        });
    }

    items.push(ContentItem::SettingCard {
        id: SettingId::MonitorRefreshDiagnostics,
        title: "Проверка датчиков".to_string(),
        subtitle: Some("Разовая проверка GPU и мостов Shared Memory (без фонового опроса)".to_string()),
        badge: None,
        enabled: true,
        control: ControlKind::ActionButton {
            button_label: "Обновить статус".to_string(),
            danger: false,
            armed: false,
        },
    });

    items
}

fn build_start_menu_section(config: &AuraConfig) -> Vec<ContentItem> {
    let sm = &config.start_menu;
    let power_idx = power_action_to_index(sm.power_default_action);

    vec![
        ContentItem::InfoBanner {
            title: "Задел Этапа 4A".to_string(),
            body: "Фирменное меню «Пуск» запланировано на Этап 4A. Сейчас используется штатное меню Windows 11.".to_string(),
        },
        ContentItem::SectionHeading("Активация".to_string()),
        ContentItem::SettingCard {
            id: SettingId::StartMenuEnabled,
            title: "Фирменное меню «Пуск» AuraBar".to_string(),
            subtitle: Some("Заменяет стандартный запуск меню по кнопке «Пуск»".to_string()),
            badge: Some("Скоро (Этап 4A)".to_string()),
            enabled: false,
            control: ControlKind::Toggle { checked: false },
        },
        ContentItem::SettingCard {
            id: SettingId::StartMenuInterceptWinKey,
            title: "Перехват клавиши Win".to_string(),
            subtitle: Some("Открывать меню AuraBar при нажатии аппаратной клавиши Win".to_string()),
            badge: Some("Скоро (Этап 4A)".to_string()),
            enabled: false,
            control: ControlKind::Toggle { checked: false },
        },
        ContentItem::SectionHeading("Преднастройки секции [start_menu]".to_string()),
        ContentItem::SettingCard {
            id: SettingId::StartMenuPinnedLimit,
            title: "Лимит закреплённых приложений".to_string(),
            subtitle: Some("Количество плиток в левой колонке меню (1..24)".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Slider {
                value: sm.pinned_limit as f32,
                min: 1.0,
                max: 24.0,
                step: 1.0,
                value_text: format!("{}", sm.pinned_limit),
            },
        },
        ContentItem::SettingCard {
            id: SettingId::StartMenuShowUwpFolder,
            title: "Папка приложений UWP / Store".to_string(),
            subtitle: Some("Включить раздел современных приложений в списке".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: sm.show_uwp_folder,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::StartMenuShowUserFolder,
            title: "Папка пользователя".to_string(),
            subtitle: Some("Быстрый переход к профилю пользователя в правой колонке".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: sm.show_user_folder,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::StartMenuShowDownloads,
            title: "Папка «Загрузки»".to_string(),
            subtitle: Some("Быстрый ярлык «Загрузки» в правой колонке".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: sm.show_downloads,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::StartMenuShowRecentDocuments,
            title: "Недавние документы".to_string(),
            subtitle: Some("Отображать последние открытые файлы пользователя".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: sm.show_recent_documents,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::StartMenuPowerDefaultAction,
            title: "Действие питания по умолчанию".to_string(),
            subtitle: Some("Основная кнопка питания в правом нижнем углу меню".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Stepper {
                current_label: power_action_label(sm.power_default_action),
                index: power_idx,
                count: POWER_ACTIONS.len(),
            },
        },
    ]
}

fn build_system_section(sys: &SystemDiagnosticsSnapshot, reset_armed: bool) -> Vec<ContentItem> {
    let autostart_subtitle = if sys.autostart.enabled {
        let cmd = sys
            .autostart
            .command
            .as_deref()
            .unwrap_or("(путь не указан)");
        let uiaccess_note = if sys.autostart.points_to_installed_uiaccess {
            "UIAccess OK (Program Files)"
        } else {
            "Без UIAccess (не из Program Files)"
        };
        format!("{cmd} • {uiaccess_note}")
    } else {
        "Выключен • HKCU\\...\\Run (не требует прав администратора)".to_string()
    };

    let reset_label = if reset_armed {
        "Нажмите ещё раз для сброса".to_string()
    } else {
        "Сбросить по умолчанию".to_string()
    };

    vec![
        ContentItem::SectionHeading("Запуск и интеграция".to_string()),
        ContentItem::SettingCard {
            id: SettingId::AutostartToggle,
            title: "Автозапуск с Windows".to_string(),
            subtitle: Some(autostart_subtitle),
            badge: if sys.autostart.enabled && sys.autostart.points_to_installed_uiaccess {
                Some("ZBID_UIACCESS".to_string())
            } else {
                None
            },
            enabled: true,
            control: ControlKind::Toggle {
                checked: sys.autostart.enabled,
            },
        },
        ContentItem::SectionHeading("Файлы и сброс".to_string()),
        ContentItem::SettingCard {
            id: SettingId::OpenConfigFile,
            title: "Открыть config.toml".to_string(),
            subtitle: Some(sys.config_path_display.clone()),
            badge: None,
            enabled: true,
            control: ControlKind::ActionButton {
                button_label: "Открыть".to_string(),
                danger: false,
                armed: false,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::OpenLogFile,
            title: "Открыть файл лога".to_string(),
            subtitle: Some(sys.log_path_display.clone()),
            badge: None,
            enabled: true,
            control: ControlKind::ActionButton {
                button_label: "Открыть".to_string(),
                danger: false,
                armed: false,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::ResetDefaults,
            title: "Сбросить настройки по умолчанию".to_string(),
            subtitle: Some(if reset_armed {
                "Повторный клик в течение 4 секунд восстановит AuraConfig::default()".to_string()
            } else {
                "Восстановит стандартные значения всех разделов config.toml".to_string()
            }),
            badge: None,
            enabled: true,
            control: ControlKind::ActionButton {
                button_label: reset_label,
                danger: true,
                armed: reset_armed,
            },
        },
        ContentItem::SectionHeading("Диагностика".to_string()),
        ContentItem::DiagnosticsCard {
            title: "Состояние процесса AuraBar".to_string(),
            rows: vec![
                ("Версия".to_string(), format!("AuraBar {}", sys.version)),
                (
                    "Слой UIAccess".to_string(),
                    uiaccess_status_text(sys.uiaccess_enabled).to_string(),
                ),
                (
                    "Аварийный выход".to_string(),
                    "Ctrl + Alt + Shift + Backspace".to_string(),
                ),
            ],
        },
    ]
}

/// Applies a toggle click to `config` and validates the resulting config.
/// Returns `true` if `config` was modified.
pub fn apply_toggle(config: &mut AuraConfig, id: SettingId) -> bool {
    let changed = match id {
        SettingId::ShowBorder => {
            config.appearance.show_border = !config.appearance.show_border;
            true
        }
        SettingId::EnableLeftSegment => {
            config.taskbar.enable_left_segment = !config.taskbar.enable_left_segment;
            true
        }
        SettingId::PrimaryShowLabels => {
            config.taskbar.primary_show_labels = !config.taskbar.primary_show_labels;
            true
        }
        SettingId::SecondaryShowLabels => {
            config.taskbar.secondary_show_labels = !config.taskbar.secondary_show_labels;
            true
        }
        SettingId::ShynessEnabled => {
            config.shyness.enabled = !config.shyness.enabled;
            true
        }
        SettingId::TrayShowOnSecondary => {
            config.tray.show_on_secondary_monitors = !config.tray.show_on_secondary_monitors;
            true
        }
        SettingId::TrayShowChevron => {
            config.tray.show_chevron = !config.tray.show_chevron;
            true
        }
        SettingId::TrayShowPinnedIcons => {
            config.tray.show_pinned_icons = !config.tray.show_pinned_icons;
            true
        }
        SettingId::TrayShowPinnedOnSecondary => {
            config.tray.show_pinned_on_secondary_monitors =
                !config.tray.show_pinned_on_secondary_monitors;
            true
        }
        SettingId::TrayShowVolume => {
            config.tray.show_volume = !config.tray.show_volume;
            true
        }
        SettingId::TrayShowNetwork => {
            config.tray.show_network = !config.tray.show_network;
            true
        }
        SettingId::TrayShowKeyboardLayout => {
            config.tray.show_keyboard_layout = !config.tray.show_keyboard_layout;
            true
        }
        SettingId::TrayShowClock => {
            config.tray.show_clock = !config.tray.show_clock;
            true
        }
        SettingId::TrayClockShowSeconds => {
            config.tray.clock_show_seconds = !config.tray.clock_show_seconds;
            true
        }
        SettingId::TrayShowNotifications => {
            config.tray.show_notifications = !config.tray.show_notifications;
            true
        }
        SettingId::MonitorShowOnSecondary => {
            config.monitor.show_on_secondary_monitors = !config.monitor.show_on_secondary_monitors;
            true
        }
        SettingId::MonitorShowCpuLoad => {
            config.monitor.show_cpu_load = !config.monitor.show_cpu_load;
            true
        }
        SettingId::MonitorShowCpuTemp => {
            config.monitor.show_cpu_temp = !config.monitor.show_cpu_temp;
            true
        }
        SettingId::MonitorShowGpuLoad => {
            config.monitor.show_gpu_load = !config.monitor.show_gpu_load;
            true
        }
        SettingId::MonitorShowGpuTemp => {
            config.monitor.show_gpu_temp = !config.monitor.show_gpu_temp;
            true
        }
        SettingId::MonitorShowVram => {
            config.monitor.show_vram = !config.monitor.show_vram;
            true
        }
        SettingId::MonitorShowRam => {
            config.monitor.show_ram = !config.monitor.show_ram;
            true
        }
        SettingId::MonitorShowNetworkSpeed => {
            config.monitor.show_network_speed = !config.monitor.show_network_speed;
            true
        }
        SettingId::StartMenuShowUwpFolder => {
            config.start_menu.show_uwp_folder = !config.start_menu.show_uwp_folder;
            true
        }
        SettingId::StartMenuShowUserFolder => {
            config.start_menu.show_user_folder = !config.start_menu.show_user_folder;
            true
        }
        SettingId::StartMenuShowDownloads => {
            config.start_menu.show_downloads = !config.start_menu.show_downloads;
            true
        }
        SettingId::StartMenuShowRecentDocuments => {
            config.start_menu.show_recent_documents = !config.start_menu.show_recent_documents;
            true
        }
        // Disabled Stage 4A toggles or non-config controls must never mutate config.
        SettingId::StartMenuEnabled | SettingId::StartMenuInterceptWinKey => false,
        _ => false,
    };
    if changed {
        config.validate();
    }
    changed
}

/// Applies a segmented selector choice to `config` and validates.
pub fn apply_segment_select(config: &mut AuraConfig, id: SettingId, index: usize) -> bool {
    let before = config.clone();
    match id {
        SettingId::SizePreset => {
            config.taskbar.size_preset = index_to_size_preset(index);
        }
        SettingId::ThemeMode => {
            config.appearance.theme_mode = index_to_theme_mode(index);
        }
        SettingId::BackdropMode => {
            config.appearance.backdrop = index_to_backdrop(index);
        }
        SettingId::CornerRadiusDip => {
            config.appearance.corner_radius_dip = native_preset_index_to_corner_radius(index);
        }
        SettingId::PrimaryCombineMode => {
            config.taskbar.primary_combine_mode = index_to_combine(index);
        }
        SettingId::SecondaryCombineMode => {
            config.taskbar.secondary_combine_mode = index_to_combine(index);
        }
        SettingId::MonitorWindowFilter => {
            config.taskbar.secondary_monitor_filter = index_to_monitor_filter(index);
        }
        SettingId::TrayPadding => {
            config.tray.padding = index_to_size_preset(index);
        }
        SettingId::TrayOverflowStyle => {
            config.tray.overflow_style = index_to_overflow_style(index);
        }
        SettingId::MonitorLayoutStyle => {
            config.monitor.layout_style = index_to_monitor_layout(index);
        }
        SettingId::MonitorRamDisplayMode => {
            config.monitor.ram_display_mode = index_to_ram_display(index);
        }
        _ => return false,
    }
    config.validate();
    *config != before
}

/// Steps a cyclic enum stepper backward (`delta < 0`) or forward (`delta > 0`).
pub fn apply_stepper_delta(config: &mut AuraConfig, id: SettingId, delta: i32) -> bool {
    let before = config.clone();
    match id {
        SettingId::MonitorTempSource => {
            let len = TEMP_SOURCES.len() as i32;
            let cur = temp_source_to_index(config.monitor.temp_source) as i32;
            let next = (cur + delta).rem_euclid(len) as usize;
            config.monitor.temp_source = TEMP_SOURCES[next];
        }
        SettingId::StartMenuPowerDefaultAction => {
            let len = POWER_ACTIONS.len() as i32;
            let cur = power_action_to_index(config.start_menu.power_default_action) as i32;
            let next = (cur + delta).rem_euclid(len) as usize;
            config.start_menu.power_default_action = POWER_ACTIONS[next];
        }
        _ => return false,
    }
    config.validate();
    *config != before
}

/// Moves an item inside an ordered list (`delta < 0` moves left/earlier, `delta > 0` moves right/later).
pub fn apply_order_move(config: &mut AuraConfig, id: SettingId, index: usize, delta: i32) -> bool {
    if delta == 0 {
        return false;
    }
    let before = config.clone();
    match id {
        SettingId::MonitorMetricOrder => {
            config.monitor.normalize_metric_order();
            let len = config.monitor.metric_order.len();
            if index >= len {
                return false;
            }
            let target = index as isize + delta.signum() as isize;
            if target < 0 || target as usize >= len {
                return false;
            }
            config.monitor.metric_order.swap(index, target as usize);
        }
        _ => return false,
    }
    config.validate();
    *config != before
}

/// Applies a slider value (in the slider's displayed units) to `config`, clamping and validating.
pub fn apply_slider_value(
    config: &mut AuraConfig,
    id: SettingId,
    raw_value: f32,
    editing_palette: EditingPalette,
) -> bool {
    if !raw_value.is_finite() {
        return false;
    }
    let before = config.clone();
    match id {
        SettingId::TintOpacity => {
            let pct = raw_value.clamp(0.0, 100.0).round();
            config.appearance.palette_mut(editing_palette.is_dark()).opacity =
                (pct / 100.0).clamp(0.0, 1.0);
        }
        SettingId::CornerRadiusDip => {
            config.appearance.corner_radius_dip = raw_value.clamp(0.0, 24.0).round();
        }
        SettingId::BottomMarginDip => {
            config.taskbar.bottom_margin_dip = raw_value.clamp(0.0, 64.0).round();
        }
        SettingId::EdgeMarginDip => {
            config.taskbar.edge_margin_dip = raw_value.clamp(0.0, 64.0).round();
        }
        SettingId::SegmentGapDip => {
            config.taskbar.segment_gap_dip = raw_value.clamp(0.0, 64.0).round();
        }
        SettingId::JumpListMaxItems => {
            config.taskbar.jump_list_max_items = raw_value.clamp(0.0, 30.0).round() as usize;
        }
        SettingId::ShowDelayMs => {
            let snapped = ((raw_value / 20.0).round() * 20.0).clamp(0.0, 2000.0);
            config.shyness.show_delay_ms = snapped as u32;
        }
        SettingId::HideDelayMs => {
            let snapped = ((raw_value / 50.0).round() * 50.0).clamp(0.0, 5000.0);
            config.shyness.hide_delay_ms = snapped as u32;
        }
        SettingId::AnimationMs => {
            let snapped = ((raw_value / 10.0).round() * 10.0).clamp(50.0, 1000.0);
            config.shyness.animation_ms = snapped as u32;
        }
        SettingId::TriggerHeightPx => {
            config.shyness.trigger_height_px = raw_value.clamp(1.0, 8.0).round() as i32;
        }
        SettingId::TrayMaxPinnedIcons => {
            config.tray.max_pinned_icons = raw_value.clamp(0.0, 16.0).round() as usize;
        }
        SettingId::TrayVolumeWheelStep => {
            let pct = raw_value.clamp(1.0, 20.0).round();
            config.tray.volume_wheel_step = (pct / 100.0).clamp(0.01, 0.20);
        }
        SettingId::TrayOverflowIconSizeDip => {
            config.tray.overflow_icon_size_dip = raw_value.clamp(12.0, 28.0).round();
        }
        SettingId::TrayOverflowTileSizeDip => {
            config.tray.overflow_tile_size_dip = raw_value.clamp(24.0, 48.0).round();
        }
        SettingId::MonitorRefreshIntervalMs => {
            let snapped = ((raw_value / 250.0).round() * 250.0).clamp(500.0, 10_000.0);
            config.monitor.refresh_interval_ms = snapped as u32;
        }
        SettingId::MonitorWarnLoadPercent => {
            let snapped = ((raw_value / 5.0).round() * 5.0).clamp(50.0, 100.0);
            config.monitor.warn_load_percent = snapped as u8;
        }
        SettingId::MonitorWarnTempCelsius => {
            let snapped = ((raw_value / 5.0).round() * 5.0).clamp(50.0, 105.0);
            config.monitor.warn_temp_celsius = snapped as u8;
        }
        SettingId::StartMenuPinnedLimit => {
            config.start_menu.pinned_limit = raw_value.clamp(1.0, 24.0).round() as usize;
        }
        _ => return false,
    }
    config.validate();
    *config != before
}

/// Applies a color preset selection by index to `config` for `editing_palette` and validates.
pub fn apply_color_preset(
    config: &mut AuraConfig,
    id: SettingId,
    preset_idx: usize,
    editing_palette: EditingPalette,
) -> bool {
    let before = config.clone();
    match id {
        SettingId::TintColor => {
            let Some((hex, _)) = bg_presets_for(editing_palette).get(preset_idx) else {
                return false;
            };
            config
                .appearance
                .palette_mut(editing_palette.is_dark())
                .background_color = (*hex).to_string();
        }
        SettingId::AccentColor => {
            let Some((hex, _)) = accent_presets_for(editing_palette).get(preset_idx) else {
                return false;
            };
            config
                .appearance
                .palette_mut(editing_palette.is_dark())
                .accent_color = (*hex).to_string();
        }
        _ => return false,
    }
    config.validate();
    *config != before
}
