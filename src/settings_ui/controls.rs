//! Data model, section definitions, and pure `AuraConfig` bindings for the native settings UI.

use std::time::{Duration, Instant};

use crate::config::{
    AuraConfig, BackdropMode, CombineMode, MonitorWindowFilter, OverflowStyle, PowerAction,
    SizePreset,
};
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
    StartMenu,
    System,
}

impl SettingsSection {
    pub const ALL: [Self; 5] = [
        Self::Taskbar,
        Self::Shyness,
        Self::Tray,
        Self::StartMenu,
        Self::System,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Taskbar => "Панель задач",
            Self::Shyness => "Автоскрытие",
            Self::Tray => "Системный трей",
            Self::StartMenu => "Меню Пуск",
            Self::System => "Система",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::Taskbar => "Размер, фон, цвета, окна и мониторы",
            Self::Shyness => "Задержки, анимация и зона срабатывания Intelli-Hide",
            Self::Tray => "Виджеты правого сегмента, закреплённые значки и меню ^",
            Self::StartMenu => "Преднастройки фирменного меню «Пуск» (Этап 4A)",
            Self::System => "Автозапуск Windows, файлы конфигурации, сброс и диагностика",
        }
    }
}

/// Curated dark background tint presets (`#RRGGBB`, label).
pub const TINT_COLOR_PRESETS: &[(&str, &str)] = &[
    ("#1C1C22", "Графит"),
    ("#141418", "Обсидиан"),
    ("#181C26", "Полночь"),
    ("#1E1B24", "Слива"),
    ("#17211F", "Хвоя"),
    ("#25252C", "Сталь"),
    ("#0E0E12", "Чёрный"),
];

/// Curated Fluent accent color presets (`#RRGGBB`, label).
pub const ACCENT_COLOR_PRESETS: &[(&str, &str)] = &[
    ("#60CDFF", "Голубой"),
    ("#4CC2FF", "Лазурный"),
    ("#7B8BFF", "Индиго"),
    ("#C084FC", "Фиолетовый"),
    ("#34D399", "Изумрудный"),
    ("#FBBF24", "Янтарный"),
    ("#FB7185", "Коралловый"),
];

/// Strongly-typed identifier for every interactive control in the settings UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingId {
    // Section 1: Taskbar & Appearance
    SizePreset,
    BackdropMode,
    TintOpacity,
    TintColor,
    AccentColor,
    DarkMode,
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
    SecondaryMonitorFilter,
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

    // Section 4: Start Menu (Stage 4A scaffold)
    StartMenuEnabled,
    StartMenuInterceptWinKey,
    StartMenuPinnedLimit,
    StartMenuShowUwpFolder,
    StartMenuShowUserFolder,
    StartMenuShowDownloads,
    StartMenuShowRecentDocuments,
    StartMenuPowerDefaultAction,

    // Section 5: System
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
const BACKDROP_LABELS: &[&str] = &["Acrylic", "SWCA", "Mica", "Solid"];
const CORNER_PRESET_LABELS: &[&str] = &["0 px", "4 px", "8 px"];
const COMBINE_LABELS: &[&str] = &["Никогда", "Авто", "Всегда"];
const MONITOR_FILTER_LABELS: &[&str] = &["Этот экран", "Все экраны"];
const OVERFLOW_STYLE_LABELS: &[&str] = &["Сетка", "Список"];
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

/// Builds the list of content items for the currently selected section.
pub fn build_section_items(
    section: SettingsSection,
    config: &AuraConfig,
    sys: &SystemDiagnosticsSnapshot,
    reset_armed: bool,
) -> Vec<ContentItem> {
    match section {
        SettingsSection::Taskbar => build_taskbar_section(config),
        SettingsSection::Shyness => build_shyness_section(config),
        SettingsSection::Tray => build_tray_section(config),
        SettingsSection::StartMenu => build_start_menu_section(config),
        SettingsSection::System => build_system_section(sys, reset_armed),
    }
}

fn build_taskbar_section(config: &AuraConfig) -> Vec<ContentItem> {
    let tb = &config.taskbar;
    let ap = &config.appearance;
    let opacity_pct = (ap.tint_opacity * 100.0).round() as i32;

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
            subtitle: Some("Плотность тонирующего слоя поверх материала (alpha)".to_string()),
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
            subtitle: Some("Основной оттенок плавающих сегментов".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::ColorPicker {
                current_hex: ap.tint_color.clone(),
                presets: TINT_COLOR_PRESETS,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::AccentColor,
            title: "Акцентный цвет".to_string(),
            subtitle: Some("Индикаторы активных окон и выделения".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::ColorPicker {
                current_hex: ap.accent_color.clone(),
                presets: ACCENT_COLOR_PRESETS,
            },
        },
        ContentItem::SettingCard {
            id: SettingId::DarkMode,
            title: "Тёмная тема панели".to_string(),
            subtitle: Some("Светлый текст и тёмные системные акценты Windows 11".to_string()),
            badge: None,
            enabled: true,
            control: ControlKind::Toggle {
                checked: ap.dark_mode,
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
            id: SettingId::SecondaryMonitorFilter,
            title: "Окна на доп. мониторах".to_string(),
            subtitle: Some("Какие окна отображаются на дополнительных экранах".to_string()),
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
        SettingId::DarkMode => {
            config.appearance.dark_mode = !config.appearance.dark_mode;
            true
        }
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
        SettingId::SecondaryMonitorFilter => {
            config.taskbar.secondary_monitor_filter = index_to_monitor_filter(index);
        }
        SettingId::TrayPadding => {
            config.tray.padding = index_to_size_preset(index);
        }
        SettingId::TrayOverflowStyle => {
            config.tray.overflow_style = index_to_overflow_style(index);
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

/// Applies a slider value (in the slider's displayed units) to `config`, clamping and validating.
pub fn apply_slider_value(config: &mut AuraConfig, id: SettingId, raw_value: f32) -> bool {
    if !raw_value.is_finite() {
        return false;
    }
    let before = config.clone();
    match id {
        SettingId::TintOpacity => {
            let pct = raw_value.clamp(0.0, 100.0).round();
            config.appearance.tint_opacity = (pct / 100.0).clamp(0.0, 1.0);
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
        SettingId::StartMenuPinnedLimit => {
            config.start_menu.pinned_limit = raw_value.clamp(1.0, 24.0).round() as usize;
        }
        _ => return false,
    }
    config.validate();
    *config != before
}

/// Applies a color preset selection by index to `config` and validates.
pub fn apply_color_preset(config: &mut AuraConfig, id: SettingId, preset_idx: usize) -> bool {
    let before = config.clone();
    match id {
        SettingId::TintColor => {
            let Some((hex, _)) = TINT_COLOR_PRESETS.get(preset_idx) else {
                return false;
            };
            config.appearance.tint_color = (*hex).to_string();
        }
        SettingId::AccentColor => {
            let Some((hex, _)) = ACCENT_COLOR_PRESETS.get(preset_idx) else {
                return false;
            };
            config.appearance.accent_color = (*hex).to_string();
        }
        _ => return false,
    }
    config.validate();
    *config != before
}
