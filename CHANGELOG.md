# Changelog

Краткая хронология завершённых этапов разработки **AuraBar** (Windows 11, Rust).

---

## [0.3.0] - 2026-12-31

### Полировка трея, системных оверлеев, раскладки и раздельных тем оформления

- **Раздельные светлая и тёмная темы + режим «Как в Windows» (`src/config/mod.rs`, `src/win32/dwm.rs`, `src/settings_ui/`, `src/render/surface.rs`, `src/taskbar/`, `src/tray/`, `src/monitor/flyout.rs`, `src/app.rs`):** добавлены независимые настраиваемые палитры `[appearance.dark]` и `[appearance.light]` (`background_color`, `accent_color`, `border_color`, `opacity`) и режим `[appearance].theme_mode` (`dark` / `light` / `system`) с реактивным переключением по `WM_SETTINGCHANGE("ImmersiveColorSet")` (чтение `SystemUsesLightTheme` / `AppsUseLightTheme` без поллинга), обратной совместимостью со старым `dark_mode` и единой адаптацией сегментов, всплывающих меню, окна трея `^`, тултипов, `AuraBarMonitorFlyout` и окна настроек.
- **Активное состояние кнопки `^` и унификация режимов трея «Список» / «Сетка» (`src/tray/overflow_popup.rs`, `src/taskbar/mod.rs`, `src/render/surface.rs`):** зафиксировано активное визуальное состояние кнопки `^` на всё время открытия всплывающего окна трея; унифицированы обработка ПКМ и удержание открытого окна в режимах «Список» (`list`) и «Сетка» (`grid`).
- **Корректный жизненный цикл иконок трея (`src/tray/host.rs`, `src/app.rs`):** добавлены полноценная обработка `NIS_HIDDEN` и идентификации по `NIF_GUID`, сохранение кэшированного битмапа иконки при `NIM_MODIFY` без нового `hIcon`, а также автоматическая очистка мёртвых иконок закрытых окон (`prune_dead_icons` / `prune_dead_icons_if_any`).
- **Раскладка клавиатуры (`src/tray/layout_lang.rs`):** устранена подгрузка фантомной раскладки клавиатуры и добавлена диагностика изменений `HKL`.
- **Единая высота меню «Пуск» (`Win`) и «Поиска» (`Win+S`) (`src/shyness/occlusion.rs`, `src/taskbar/mod.rs`, `src/win32/window_util.rs`):** выровнено позиционирование обоих системных оверлеев над панелью с учётом реальной видимой рамки `DWMWA_EXTENDED_FRAME_BOUNDS` без изменения размеров окон.
- **Фирменная иконка и брендинг (`assets/`, `resources/aurabar.rc`, `build.rs`, `src/settings_ui/`, `installer/aurabar.iss`):** встроена иконка `AuraBar` в исполняемый файл, окно настроек, установщик Inno Setup и `README.md`.

## [0.2.0] - 2026-12-30

### Системный мониторинг (левый сегмент, Fluent-карточка деталей и вкладка «Мониторинг»)

- **User-space ядро мониторинга (`src/monitor/`):** реализован сбор телеметрии строго в user-space без драйверов ядра (`WinRing0`), WMI и прав администратора — ЦП (`GetSystemTimes`), ОЗУ и Commit (`GlobalMemoryStatusEx`), видеокарта (динамическая загрузка `nvml.dll` с `DXGI` `IDXGIAdapter3` fallback для AMD/Intel), сетевой трафик (`GetIfTable2`).
- **Левый сегмент `AuraBar` (`src/monitor/items.rs`, `src/render/surface.rs`, `src/taskbar/`):** компактный однострочный HUD по умолчанию (`[CPU 24%] [GPU 41% · 58°] [RAM 52%]`), стили `TwoLine` («В две строки») и `Bars` («С полосками»), табличные цифры (`tnum`), anti-jitter защита ширины, цветовые пороги предупреждений (`warn_load_percent`, `warn_temp_celsius`) и симметричная раскладка без коллизий с центральным сегментом.
- **0% CPU при скрытой панели и в полноэкранных играх (`src/monitor/sampler.rs`):** при `enable_left_segment == false` фоновый поток `MonitorSampler` не создаётся; в состояниях `Hidden` и `fullscreen_active` поток полностью засыпает на `WaitForMultipleObjects(..., INFINITE)` с мгновенным пробуждением по `SetEvent`.
- **Раскрываемая Fluent-карточка `AuraBarMonitorFlyout` (`src/monitor/flyout.rs`, `src/monitor/details.rs`):** открывается по ЛКМ на левом сегменте; содержит 60-секундные Direct2D-графики (ring buffer без аллокаций), сетку логических ядер ЦП (`NtQuerySystemInformation`), подробности GPU/VRAM/ОЗУ/сети, топ-5 процессов по ЦП и ОЗУ с агрегацией одноимённых процессов, быстрые кнопки `Диспетчер` / `Ресурсы` / `⚙` и полную выгрузку Direct2D/DirectWrite-ресурсов при закрытии (`WM_NCDESTROY`).
- **User-space Shared Memory мосты температур ЦП (`src/monitor/temp_bridge.rs`):** безопасное read-only чтение °C ЦП из `HWiNFO64` (`HWiNFO_SENS_SM2`), `MSI Afterburner` (`MAHMSharedMemory`) и `RTSS` (`RTSSSharedMemoryV2`) с проверкой границ `VirtualQuery`, лимитом буфера `16 MiB` и разбором байтовых срезов без alignment UB.
- **Новая вкладка «Мониторинг» в `SettingsUi` и диагностика `--check-env` (`src/settings_ui/`, `src/main.rs`):** левая навигация окна настроек расширена до 6 разделов; добавлены live-настройка метрик, стилей, интервала, перестановка порядка блоков (`ЦП` / `GPU` / `ОЗУ` / `Сеть`), пороги подсветки, выбор источника температуры ЦП, карточка статуса датчиков с кнопкой «Обновить статус» без фонового поллинга, целевой переход сразу в раздел «Мониторинг» по кнопке `⚙` из flyout и пункту «Настройки мониторинга» в ПКМ-меню левого сегмента, а также диагностика датчиков в `--check-env`.

## Этап 4B.3 — Полноэкранная защита, динамический `rcWork`, скругления и окна на мониторах

- **Полноэкранные игры и динамическая рабочая область (`src/shyness/occlusion.rs`, `src/win32/failsafe.rs`, `src/taskbar/mod.rs`):** автоматическое скрытие `SegmentWindow` и `EdgeTriggerWindow` на полноэкранных мониторах без вызовов `HWND_TOPMOST`/`SPI_SETWORKAREA`; при выключенном автоскрытии (`shyness.enabled = false`) `rcWork.bottom` динамически резервируется выше панели с мягкой подгонкой `IsZoomed`-окон.
- **Скругления сегментов и настройка мониторов (`src/win32/dwm.rs`, `src/render/surface.rs`, `src/taskbar/items.rs`, `src/settings_ui/`):** нативные пресеты `0/4/8 px` для blur-фонов и попиксельно-сглаженный `UpdateLayeredWindow` (`0..=24 px` до капсулы) для `Solid`; добавлена симметричная настройка «Окна на мониторах» (`На этом` / `На всех`) с live-применением на всех мониторах.

## Этап 4B — Нативное окно настроек, автозапуск и тихий релиз (4B.1 + 4B.2)

- **Нативное Fluent-окно настроек (`src/settings_ui/{mod,controls,layout}.rs`):** реализовано single-instance окно `AuraBarSettingsWindow` (Win32 + Direct2D + DirectWrite + тёмная строка заголовка Win11, Per-Monitor DPI v2, центрирование на целевом мониторе с поддержкой отрицательных координат `DISPLAY2`) без `WS_EX_TOPMOST`, с 5 разделами («Панель задач», «Автоскрытие», «Системный трей», «Меню Пуск», «Система»), живым применением (`WM_APP_SETTINGS_APPLIED`, дебаунс записи на диск при перетаскивании слайдеров, подавление ложного reload от `ConfigWatcher`), двухшаговым сбросом настроек и полной выгрузкой Direct2D/DirectWrite-ресурсов при закрытии (`WM_NCDESTROY`).
- **Меню ПКМ:** активирован пункт «Настройки AuraBar» (`PopupMenuCommand::OpenSettings`), открытие окна выполняется строго после закрытия меню и вне `RefCell`-заимствования координатора.
- **Автозапуск и установщик (`src/win32/autostart.rs`, `scripts/install-uiaccess.ps1`):** добавлен пользовательский автозапуск через `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AuraBar` (CLI `--autostart <status|on|off>` и живой переключатель в разделе «Система») без прав администратора.
- **Тихий GUI-релиз и логирование (`src/main.rs`, `src/config/mod.rs`):** release-сборка запускается без консольного окна (`windows_subsystem = "windows"`, с `AttachConsole` для CLI-флагов) и пишет логи в `%APPDATA%\AuraBar\aurabar.log` с ротацией `2 MiB`; добавлен задел `[start_menu]` в `AuraConfig` для Этапа 4A.

## Этап Б.2 — Очистка legacy UIA-трея, оптимизация окклюзии и документация

- Удалён устаревший primary UIA-движок (`src/tray/overflow.rs`), кэши и `PrintWindow`-захват; устаревшие поля `[tray].backend` и `[tray].overflow_mode` оставлены только для обратно-совместимого парсинга конфига.
- Выделен минимальный изолированный `src/tray/uia_fallback.rs` строго для двух случаев: одноразовый стартовый снимок `supplemental_uia_icons` (`Opera`, `NVIDIA`) и целевой fallback-клик для иконок с `callback_message == 0` (`SecurityHealthSystray.exe`).
- Удалён устаревший `ActiveShellOverlay::TrayOverflow`; оптимизирован coalescing окклюзии (`active_overlay_affected_by_events`).
- Добавлены `AGENTS.md`, `CHANGELOG.md`, `.gitattributes`; актуализированы `docs/ARCHITECTURE.md` и `README.md`.
- Итог проверки: 149/149 unit-тестов, 0 ошибок, 0 предупреждений, release `--features uiaccess` = `2.19 МиБ`.

## Этап Б.1 — Нативный user-space трей (`TrayIconHost`) и Fluent-меню раскладки (TSF)

- Реализован нативный user-space прокси `Shell_TrayWnd` (`src/tray/host.rs`) без DLL-инжекта: UIPI whitelist (`ChangeWindowMessageFilterEx` / `MSGFLT_ALLOW`), 32-битный wire-парсер `SHELLTRAYDATA` / `NOTIFYICONDATAW32`, немедленная конвертация `HICON -> 32bppPBGRA`, ответ на `NIM_GETRECT` (36-байтный формат Win11 x64 с `i16 as u16` для `DISPLAY2`), прозрачный forwarding прочих `WM_COPYDATA` / `WM_USER..=0xFFFF` в `explorer.exe` под `ForwardDepthGuard`, прямой `PostMessageW` (ЛКМ/dbl-LMB/СКМ/ПКМ), CLI `--dump-tray-host` и возврат иконок в `explorer.exe` при выходе.
- Исправлена позиция `Win+Space` (`InputSwitcher`) в `uiAccess` через синхронизацию координат скрытого прокси `Shell_TrayWnd` и дочернего `TrayNotifyWnd` (`sync_proxy_bounds`).
- Реализовано тёмное Fluent-меню выбора раскладки клавиатуры по ЛКМ на `РУС`/`ENG` с переключением через COM TSF (`ITfInputProcessorProfileMgr::ActivateProfile` + `WM_INPUTLANGCHANGEREQUEST`) после возврата фокуса целевому окну.
- Временный `SPI_SETWORKAREA` ограничен строгим allowlist (`requires_temporary_work_area_for_tray_menu`: `QHSafeTray.exe` / `360 Total Security`) с восстановлением сжавшихся `IsZoomed`-окон; добавлен автоподъём `Search` (`Win+S`) над панелью (`lift_shell_overlay_above_bar`).

## Этап А — Стабилизация Z-order, `EdgeTriggerWindow`, раскладки и тултипов

- Обеспечено гарантированное восстановление `EdgeTriggerWindow` при входе в `Hidden` и self-healing `HWND_TOPMOST` для видимых сегментов.
- Добавлено синхронное обновление индикатора раскладки (`refresh_keyboard_layout` + `paint_now()`) до `ShowWindow` при выходе панели из `Hidden`.
- Добавлено пробуждение панели по `Win+Space` (`ActiveShellOverlay::InputSwitcher`) без вызова `SetWindowPos` на `Shell_InputSwitchTopLevelWindow`.
- Усилена защита `FluentTooltip` (`is_tooltip_blocked`): мгновенное скрытие на `WM_LBUTTONDOWN`/`WM_RBUTTONDOWN` и запрет показа при открытых меню или зажатой кнопке мыши.

## Этап 3 — Правый системный сегмент

- Добавлена секция `[tray]` в `config.toml` с hot-reload и отображением правого сегмента на мониторах.
- Реализованы провайдеры: часы/дата с выровненным минутным/секундным таймером, CoreAudio-громкость (`IAudioEndpointVolumeCallback` + `IMMNotificationClient`, колесо мыши, mute), сеть (`INetworkListManagerEvents`, `GetIfEntry2`, `wlanapi`), раскладка клавиатуры с поддержкой UWP `CoreWindow`.
- Реализованы закреплённые значки трея с событийным `NotifyIconSettingsWatcher` (`RegNotifyChangeKeyValue`, 0% CPU в простое), тёмная Fluent-сетка `^` (`AuraBarOverflowPopupWindow`) и Fluent-подсказки (`AuraBarTooltipWindow`).
- Интегрированы `QuickSettings` (`Win+A`), `NotificationCenter` (`Win+N`) и COM-подписка `IAppVisibility` (`src/win32/app_visibility.rs`) для мгновенной детекции меню «Пуск».

## Этап 2 — Ядро панели задач, Intelli-Hide, Fluent-меню, Jump Lists и `UIAccess`

- Реализовано отслеживание окон через `SetWinEventHook` с фильтрацией (`WS_VISIBLE`, `WS_EX_TOOLWINDOW`, `DWMWA_CLOAKED`), WIC-кэш иконок и Direct2D-рендер центрального сегмента (системные кнопки, закреплённые и открытые окна, объединение при переполнении).
- Создано тёмное Fluent-меню `AuraBarPopupMenuWindow` (Direct2D + DirectWrite + DWM Acrylic) и user-space парсер Jump Lists (`CustomDestinations`, `AutomaticDestinations`, Shell CRC-64, спец-резолв `git-bash.exe`).
- Реализован `ShynessStateMachine` с полноширинной keep-alive зоной без осцилляции, детекцией Task View (`Win+Tab`) и опциональной сборкой `--features uiaccess` (`ZBID_UIACCESS`, `scripts/install-uiaccess.ps1`).

## Этап 1 — Фундамент и Безопасность

- Создан каркас проекта на Rust (`windows = "0.62"`), загрузка/валидация `%APPDATA%\AuraBar\config.toml` и нативный hot-reload watcher (`FindFirstChangeNotificationW`).
- Реализована многоуровневая failsafe-защита штатной панели Windows (`NativeTaskbarGuard`, panic hook, `SetConsoleCtrlHandler`, `WM_QUERYENDSESSION`/`WM_ENDSESSION`, `Ctrl+Alt+Shift+Backspace`, `--restore`).
- Реализована мультимониторность, Per-Monitor DPI v2, детерминированный расчёт `RectPx` и плавающие сегменты с DWM Acrylic / Mica / SWCA fallback и скруглением Windows 11.
