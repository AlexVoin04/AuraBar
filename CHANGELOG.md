# Changelog

Краткая хронология завершённых этапов разработки **AuraBar** (Windows 11, Rust).

---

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
