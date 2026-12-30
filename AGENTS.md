# AGENTS.md — Инструкция для ИИ-агента (`AuraBar`)

**AuraBar** — нативная плавающая сегментированная замена панели задач и меню «Пуск» для Windows 11 на Rust (`rust-version = 1.85`, `windows = "0.62"`, Win32 / DWM Acrylic / Direct2D / DirectWrite / WIC / COM / Shell / TSF).

---

## 1. Архитектурные ограничения (нарушать запрещено)

1. **Никакого DLL-инжекта, патчинга памяти и хуков внутрь `explorer.exe`.** Вся логика работает строго в отдельном user-space процессе.
2. **0% CPU в простое:**
   - Никакой постоянной фоновой поллинг-петли и никакого `std::thread::sleep` в Win32 message loop (`GetMessageW`).
   - Все таймеры — строго условные (анимации, keep-alive только при `occluded && (Visible | Showing)`, дебаунс, одноразовые отложенные таймеры, минутный/секундный таймер часов).
   - Не добавлять `tokio`, `notify`, `ctrlc`, `clap`, `winit`, Electron/WebView2.
3. **RAII и защита от зависаний:**
   - Все Win32 / GDI / COM / `HICON` / `PIDL` / `PROPVARIANT` / `HKEY` / `HANDLE` ресурсы оборачивать в RAII (`Drop`).
   - Для обращения к чужим окнам использовать `SendMessageTimeoutW(..., SMTO_ABORTIFHUNG, ...)` вместо блокирующего `SendMessageW`.
4. **Совместимость и безопасность:**
   - Полная поддержка `uiAccess="true"` (`ZBID_UIACCESS`), мультимониторности (включая отрицательные координаты `DISPLAY2` и Per-Monitor DPI v2).
   - Сохранять аварийный возврат штатной панели (`src/win32/failsafe.rs`: `NativeTaskbarGuard`, `panic` hook, `SetConsoleCtrlHandler`, `WM_QUERYENDSESSION`/`WM_ENDSESSION`, `Ctrl+Alt+Shift+Backspace`, `--restore`).

---

## 2. Критические Win32-инварианты (Windows 11 25H2 — не ломать!)

### Прокси-хост `Shell_TrayWnd` (`src/tray/host.rs`)
- **Поиск панели Explorer:** никогда не вызывать `FindWindowW("Shell_TrayWnd", ...)` напрямую — использовать только `find_explorer_shell_tray_wnd()` из `src/win32/failsafe.rs` (фильтр `pid != current_pid`).
- **UIPI whitelist:** обязательный `ChangeWindowMessageFilterEx(..., MSGFLT_ALLOW)` для `WM_COPYDATA`, `TaskbarCreated`, `WM_APPCOMMAND`, `WM_COMMAND`, `0x05C1` (`WM_TOUCHPAD_GESTURE`), иначе в `uiAccess`-сборке Medium-процессы не смогут доставлять иконки и сообщения.
- **Геометрия прокси:** скрытый `proxy_hwnd` (`!WS_VISIBLE`, `HWND_TOPMOST`) и дочерний `TrayNotifyWnd` обязаны получать реальные экранные координаты нижней полосы и правого сегмента через `sync_proxy_bounds()` — иначе `Win+Space` в `uiAccess` прыгает в `(0, 0)`.
- **`SHELLTRAYDATA` (`dwData == 1`, `dwSignature == 0x34753423`):**
  - На x64 используется 32-битная wire-структура `NOTIFYICONDATAW32`: `hWnd`/`hIcon`/`hBalloonIcon` — `u32`, разворачивать через sign-extend `(raw as i32) as isize`; для V4 `cbSize = 956`.
  - Немедленная конвертация `HICON -> 32bppPBGRA` прямо внутри `WM_COPYDATA` до возврата `LRESULT(1)` (чужой `HICON` может быть уничтожен сразу после `Shell_NotifyIconW`).
  - Поддерживать `NIS_HIDDEN` и идентификацию по `NIF_GUID`; никогда не затирать кэшированный битмап при `NIM_MODIFY` с пустым `hIcon` и не затирать ненулевой `callback_message` нулём; очищать мёртвые иконки закрытых окон через `prune_dead_icons` / `prune_dead_icons_if_any`.
- **`NIM_GETRECT` (`dwData == 3`):**
  - На Win11 x64 формат 36 байт: 4-байтный `0` в `[8..12]`, `hWnd` в `[12..16]`, `uID` в `[16..20]`, `guidItem` в `[20..36]`.
  - Отрицательные координаты (`DISPLAY2`) кодировать через `i16 as u16` в упакованном `LRESULT`.
  - Сохранять `last_clicked` **до** `PostMessageW` как при ЛКМ, так и при ПКМ.
- **Forwarding в `explorer_tray_hwnd`:** все `WM_COPYDATA` кроме `dwData == 1/3` (включая `dwData == 0` / `SHAppBarMessage`) и сообщения `WM_USER..=0xFFFF` (кроме собственных / `TaskbarCreated`) пробрасываются в `explorer_tray_hwnd` под защитой `ForwardDepthGuard` (защита от рекурсии).
- **Жизненный цикл `TaskbarCreated`:** однократная рассылка (`HWND_BROADCAST` + `EnumWindows` + `HWND_MESSAGE` до 65536) без спама по таймеру; при `Drop` / `failsafe` прокси уничтожается **до** рассылки `TaskbarCreated`, возвращая иконки в `explorer.exe`.

### Минимальный UIA-fallback (`src/tray/uia_fallback.rs`)
- Используется строго в двух узких случаях:
  1. Одноразовый стартовый снимок `supplemental_uia_icons` (`TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN`) для уже запущенных программ, игнорирующих `TaskbarCreated` (`Opera`, `NVIDIA`).
  2. Целевой fallback-клик для иконок из `supplemental_uia_icons` или иконок хоста с `callback_message == 0` (`SecurityHealthSystray.exe`).
- Запрещено возвращать legacy primary UIA-движок, `PrintWindow`-захват или циклы `wait_sta_ms`.

### Рабочая область (`rcWork`) и временный `SPI_SETWORKAREA` (`src/win32/failsafe.rs`, `src/taskbar/mod.rs`)
- **Динамический `target_work_area`:** при `shyness.enabled == false` (и отсутствии `fullscreen_active`) `rcWork.bottom` на каждом мониторе резервируется выше панели (`bar_top_px - 4 DIP`) строго через `SPI_SETWORKAREA(..., fWinIni = 0)` с мягкой подгонкой `IsZoomed`-окон (сохраняя DWM-рамку `DWMWA_EXTENDED_FRAME_BOUNDS`) и дебаунсом ~180 мс при перетаскивании слайдера `bottom_margin_dip`.
- При `shyness.enabled == true` или `fullscreen_active` целевой `rcWork` равен `rcMonitor` (причём на полноэкранных мониторах `SPI_SETWORKAREA` строго пропускается); завершение временного `rcWork` для `QHSafeTray.exe` восстанавливает актуальный `target_work_area`, а не хардкод `rcMonitor`.
- Временный `SPI_SETWORKAREA` применять **только** по allowlist `requires_temporary_work_area_for_tray_menu` (`QHSafeTray.exe` / `360 Total Security`) с восстановлением сжавшихся `IsZoomed`-окон (`should_restore_shrunk_maximized_window`).
- Никогда не включать временный `SPI_SETWORKAREA` для обычных приложений вроде `OneDrive` — иначе Chromium / VS Code сжимаются до `1022px`.

### Z-order, `ZBID_UIACCESS` и системные оверлеи (`src/shyness/occlusion.rs`, `src/taskbar/mod.rs`)
- Никогда не опускать левый и центральный сегменты в `HWND_NOTOPMOST` ради меню трея.
- Не вызывать `SetWindowPos` на `Shell_InputSwitchTopLevelWindow` (`Win+Space`): при перекрытии только правый сегмент уступает `HWND_NOTOPMOST`.
- Для `Start` (`Win`) и `Search` (`Win+S`) сохраняется единая высота позиционирования над панелью через `lift_shell_overlay_above_bar` с учётом `DWMWA_EXTENDED_FRAME_BOUNDS` без изменения размеров окон.
- Поддерживать self-healing `HWND_TOPMOST` для видимых сегментов и жёсткие инварианты `EdgeTriggerWindow` при входе в `Hidden` (триггер активен только в `Hidden`/`Peeking`, скрыт в `Visible`/`Showing`/`Hiding`).
- **Полноэкранные игры (`fullscreen_active`):** при активной полноэкранной игре/приложении на мониторе (`SHQueryUserNotificationState` + геометрическая проверка foreground-окна, исключая обычные развёрнутые `IsZoomed` окна с `WS_CAPTION | WS_THICKFRAME`) всегда (даже при `shyness.enabled == false`, кроме открытых `Start`/`Search`/`TaskView`/`InputSwitcher`) немедленно скрывать (`SW_HIDE`) все `SegmentWindow` и `EdgeTriggerWindow` этого монитора.
- На полноэкранном мониторе строго запрещены любые `SetWindowPos(..., HWND_TOPMOST)`, `SWP_SHOWWINDOW`, `self_heal_visible_segments_topmost`, `reassert_topmost_after_native_taskbar_event` и `SPI_SETWORKAREA` (включая `WM_DISPLAYCHANGE`); скрытый прокси `TrayIconHost` (`Shell_TrayWnd` + `TrayNotifyWnd`) обязан иметь `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`.
- Coalescing окклюзии обязан учитывать `active_overlay_affected_by_events` (обходить debounce только когда события затрагивают активный или ожидаемый оверлей).

### `RefCell`, модальность, раскладка, настройки и тултипы
- **`RefCell` и реэнтерабельность:** показ `AuraBarPopupMenuWindow`, открытие/фокусировка `AuraBarSettingsWindow`, сохранение `config.toml`, переключение автозапуска, `SendMessageW`, `ReleaseCapture` и `broadcast_taskbar_created` выполнять строго **вне** `RefCell::borrow_mut()`.
- **Окно настроек (`src/settings_ui/`):** single-instance окно `AuraBarSettingsWindow` (не `WS_EX_TOPMOST`), полностью выгружающее `ID2D1HwndRenderTarget`, `IDWriteTextFormat` и состояние в `WM_NCDESTROY` при закрытии; live-применение изменений идёт через `WM_APP_SETTINGS_APPLIED` с дебаунсом записи слайдеров и подавлением ложного self-reload от `ConfigWatcher`.
- **Раздельные темы оформления (`src/config/mod.rs`, `src/win32/dwm.rs`, `src/app.rs`):** `[appearance].theme_mode` (`dark` / `light` / `system` — «Как в Windows») + независимые палитры `[appearance.dark]` и `[appearance.light]` (`background_color`, `accent_color`, `border_color`, `opacity`) с обратной совместимостью по устаревшему `dark_mode`; в режиме `system` тема определяется через `query_windows_system_is_dark()` (`SystemUsesLightTheme` / `AppsUseLightTheme`) и реактивно обновляется по `WM_SETTINGCHANGE("ImmersiveColorSet")` без фонового поллинга; `ResolvedThemePalette` обязана применяться ко всем сегментам, меню, окну трея `^`, тултипам, `AuraBarMonitorFlyout` и `AuraBarSettingsWindow`.
- **Автозапуск и тихий релиз (`src/win32/autostart.rs`, `src/main.rs`):** автозапуск управляется в `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AuraBar` без прав администратора (предпочтительно `C:\Program Files\AuraBar\aurabar.exe`); release-сборка работает без консольного окна (`windows_subsystem = "windows"`) и пишет логи в `%APPDATA%\AuraBar\aurabar.log` с ротацией `2 MiB` (для CLI-флагов подключается к родительской консоли через `AttachConsole`).
- **Раскладка клавиатуры (`src/tray/layout_lang.rs`):** Fluent-меню по ЛКМ на `РУС`/`ENG`; переключение через `ITfInputProcessorProfileMgr::ActivateProfile` + `WM_INPUTLANGCHANGEREQUEST` строго **после** закрытия меню и возврата фокуса целевому окну (`capture_layout_target_hwnd_raw` до открытия меню); при выходе из `Hidden` выполнять синхронный `refresh_keyboard_layout` + `paint_now()` до `ShowWindow`.
- **Тултипы (`src/tray/tooltip.rs`):** немедленное скрытие и сброс на `WM_RBUTTONDOWN` / `WM_LBUTTONDOWN`; строгий запрет показа/перемещения (`is_tooltip_blocked`) при открытом меню, сетке `^` или зажатой кнопке мыши.
- **Скругление сегментов (`CornerClipMode`, `src/win32/dwm.rs`, `src/render/surface.rs`, `src/taskbar/segment.rs`):** на Windows 11 25H2 композитор DWM игнорирует `SetWindowRgn` как для `DWMWA_SYSTEMBACKDROP_TYPE`, так и для `ACCENT_ENABLE_ACRYLICBLURBEHIND`. Поэтому для всех сегментов внешняя рамка DWM отключена (`DWMWA_BORDER_COLOR = DWMWA_COLOR_NONE`, 1.0 DIP рамку рисует Direct2D), для режимов с размытием (`DwmAcrylic`/`Mica`/`SwcaAcrylic`) используются строго нативные пресеты `DWMWCP_DONOTROUND`/`ROUNDSMALL`/`ROUND` (`0 / 4 / 8 DIP`, без `SetWindowRgn`), а для `Solid` — `CornerClipMode::LayeredSolid` (попиксельно-сглаженный `UpdateLayeredWindow` + `WS_EX_LAYERED` + `ID2D1DCRenderTarget` + RAII 32bpp DIB для плавного радиуса `0..=24 DIP` до капсулы с чистым переключением `WS_EX_LAYERED` без `SWP_SHOWWINDOW`).

### Системный мониторинг (`src/monitor/`)
- **Строгий user-space:** запрещены драйверы ядра (`WinRing0`), WMI и требования прав администратора. Используются только `GetSystemTimes`, `GlobalMemoryStatusEx`, динамическая загрузка `nvml.dll` + `DXGI` fallback, `GetIfTable2`, `NtQuerySystemInformation` и read-only Shared Memory.
- **Жизненный цикл `MonitorSampler` (`src/monitor/sampler.rs`):** при `taskbar.enable_left_segment == false` (или при выключенных метриках) фоновый поток **не создаётся**; когда все мониторы в `Hidden` или `fullscreen_active` (и flyout закрыт), поток обязан спать в `WaitForMultipleObjects(..., INFINITE)` с пробуждением через `SetEvent` (0% CPU).
- **`DetailedTelemetry` (`src/monitor/details.rs`):** по-ядерная загрузка ЦП и агрегация топ-5 процессов опрашиваются строго пока открыт `AuraBarMonitorFlyout` (`detailed_mode == true`).
- **Карточка `AuraBarMonitorFlyout` (`src/monitor/flyout.rs`):** ленивое создание и полная выгрузка `ID2D1HwndRenderTarget`/`ID2D1DCRenderTarget`, GDI DIB, `IDWriteTextFormat` и состояния при закрытии (`WM_NCDESTROY`); класс окна исключён в `occlusion.rs` и `window_tracker.rs`; открытие, закрытие, обновление и проба датчиков (`probe_monitor_diagnostics`) выполняются строго **вне** `RefCell::borrow_mut()`.
- **Безопасный SHM-ридер (`src/monitor/temp_bridge.rs`):** строго read-only (`FILE_MAP_READ`), проверка размера региона через `VirtualQuery` с жёстким лимитом `16 MiB`, копирование в буфер и чтение только через checked little-endian срезы без alignment UB; в `Drop` всегда `UnmapViewOfFile` до `CloseHandle`.

---

## 3. Карта модулей `src/`

| Файл | Ответственность |
| --- | --- |
| `src/main.rs`, `src/lib.rs` | Точка входа, CLI (`--check-env`, `--dump-tray-host`, `--restore`, `--autostart`, `--no-hide-native`, `--config`), тихий release-лог (`aurabar.log`), STA COM, RAII-цепочка |
| `src/app.rs` | `AppCoordinator`: скрытое top-level окно, Win32 message loop, таймеры, `TaskbarCreated`, hot-reload, маршрутизация событий |
| `src/config/mod.rs` | `AuraConfig`, раздельные `[appearance.dark]` / `[appearance.light]` + `ThemeMode` (`dark`/`light`/`system`) и `ResolvedThemePalette`, валидация, `%APPDATA%\AuraBar\config.toml`, обратная совместимость deprecated полей |
| `src/config/watcher.rs` | Нативный Win32 watcher конфига (`FindFirstChangeNotificationW`, debounce 150 мс) |
| `src/win32/mod.rs` | Общие `WM_APP_*` сообщения, проверка `TokenUIAccess`, UTF-16 утилиты |
| `src/win32/dpi.rs` | Per-Monitor DPI v2 и пересчёт `DIP <-> PX` |
| `src/win32/monitor.rs` | `EnumDisplayMonitors`, `MONITORINFOEXW`, DPI и частота обновления мониторов |
| `src/win32/single_instance.rs` | Named mutex `Local\AuraBar_SingleInstance_Mutex` |
| `src/win32/dwm.rs` | DWM Acrylic / Mica / Solid / SWCA fallback, `DWMWCP_ROUND`, `query_windows_system_is_dark`, цвет рамки |
| `src/win32/failsafe.rs` | `find_explorer_shell_tray_wnd`, скрытие/восстановление `Shell_TrayWnd` + `Secondary`, `broadcast_taskbar_created`, allowlist временного `SPI_SETWORKAREA`, panic hook, `Ctrl+C`, emergency hotkey |
| `src/win32/window_util.rs` | `DWMWA_EXTENDED_FRAME_BOUNDS` / `CLOAKED`, `IPropertyStore`, `SHLoadIndirectString`, AUMID, Git Bash fallback |
| `src/win32/app_visibility.rs` | COM-подписка `IAppVisibility` (`IAppVisibilityEvents`) для мгновенной детекции меню «Пуск» без поллинга |
| `src/win32/autostart.rs` | Автозапуск Windows через `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AuraBar` (без прав администратора) |
| `src/render/mod.rs` | `RenderContext` (общие `ID2D1Factory`, `IDWriteFactory`, `IWICImagingFactory`) |
| `src/render/surface.rs` | `SegmentSurface` (`ID2D1HwndRenderTarget`, premultiplied BGRA, пересоздание на `D2DERR_RECREATE_TARGET`) |
| `src/render/icons.rs` | Извлечение `HICON`, конвертация `HICON -> 32bppPBGRA`, `IconCache` |
| `src/taskbar/mod.rs` | `TaskbarManager` и `MonitorTaskbar`: сегменты, shyness, Z-order self-healing, оверлеи, клики и меню |
| `src/taskbar/layout.rs` | Чистая детерминированная функция вычисления `RectPx` сегментов без перекрытий |
| `src/taskbar/segment.rs` | `SegmentWindow` (`WS_POPUP \| WS_EX_TOOLWINDOW \| WS_EX_TOPMOST \| WS_EX_NOACTIVATE`) |
| `src/taskbar/window_tracker.rs` | `SetWinEventHook`, фильтрация окон (`WS_VISIBLE`, `TOOLWINDOW`, `CLOAKED`), дельта-обновления |
| `src/taskbar/items.rs` | Элементы центрального сегмента (системные, pinned, открытые окна, группы, overflow-combine) |
| `src/taskbar/jumplist.rs` | User-space Jump Lists (`CustomDestinations`, `AutomaticDestinations`, Shell CRC-64, резолв имён) |
| `src/taskbar/popup_menu.rs` | Адаптивное Fluent-меню `AuraBarPopupMenuWindow` (светлая/тёмная тема, Direct2D + DirectWrite + DWM Acrylic) |
| `src/shyness/mod.rs` | Чистый `ShynessStateMachine`, `ease_out_cubic`, полноширинная keep-alive зона |
| `src/shyness/occlusion.rs` | Оценка перекрытия `taskbar_zone`, `ActiveShellOverlay` (`Start`, `Search`, `QuickSettings`, `NotificationCenter`, `InputSwitcher`, `TaskView`) и `lift_shell_overlay_above_bar` (`DWMWA_EXTENDED_FRAME_BOUNDS`) |
| `src/shyness/trigger.rs` | `EdgeTriggerWindow`: 2px невидимое (`alpha=1`) окно-триггер у нижнего края монитора |
| `src/tray/mod.rs` | `TrayService`: координация провайдеров, `TrayIconHost`, `UiaTrayFallback`, закреплённых иконок и тултипов |
| `src/tray/host.rs` | Прокси-хост `Shell_TrayWnd` (`WM_COPYDATA`, `SHELLTRAYDATA`, `NIS_HIDDEN`, `NIF_GUID`, `prune_dead_icons`, `NIM_GETRECT`, forwarding, `PostMessageW`) |
| `src/tray/uia_fallback.rs` | Минимальный изолированный UIA-fallback (стартовый снимок `Opera`/`NVIDIA` + клики `callback_message == 0`) |
| `src/tray/pinned.rs` | Событийный `NotifyIconSettingsWatcher` (`RegNotifyChangeKeyValue`) и `PinnedMenuMonitor` |
| `src/tray/overflow_popup.rs` | Компактное Fluent-окно скрытых значков `^` в режимах `grid` и `list` (светлая/тёмная тема, Direct2D + DWM Acrylic) |
| `src/tray/clock.rs`, `volume.rs`, `network.rs` | Часы/дата (минутный/секундный таймер), CoreAudio громкость/mute, `INetworkListManager` + `GetIfEntry2` + `wlanapi` |
| `src/tray/layout_lang.rs` | Индикатор раскладки (с UWP `CoreWindow`) и Fluent-меню переключения через TSF |
| `src/tray/items.rs`, `tooltip.rs` | Чистая DIP-раскладка/hit-testing правого сегмента и `AuraBarTooltipWindow` с защитой от кликов/меню |
| `src/monitor/mod.rs`, `sampler.rs`, `items.rs` | Ядро мониторинга (`MonitorSnapshot`, `HistoryRing`, `probe_monitor_diagnostics`), паузируемый поток `MonitorSampler`, anti-jitter раскладка левого сегмента |
| `src/monitor/cpu_ram.rs`, `gpu.rs`, `net.rs`, `details.rs` | User-space датчики ЦП/ОЗУ, динамический `nvml.dll` + `DXGI` fallback, сеть (`GetIfTable2`), по-ядерная загрузка и топ-5 процессов (только при открытом flyout) |
| `src/monitor/temp_bridge.rs`, `flyout.rs` | Read-only SHM-мосты °C ЦП (`HWiNFO64`/`Afterburner`/`RTSS`, `VirtualQuery` + cap `16 MiB`) и ленивая Fluent-карточка `AuraBarMonitorFlyout` |
| `src/start_menu/mod.rs` | Заготовка Этапа 4A (фирменное двухколоночное меню «Пуск») |
| `src/settings_ui/{mod,controls,layout}.rs` | Нативное Fluent-окно настроек `AuraBarSettingsWindow` (Direct2D + DirectWrite, 6 разделов включая «Мониторинг», live-применение, автозапуск, полная выгрузка ресурсов при закрытии) |

---

## 4. Обязательные команды проверки, установки и диагностики

Перед завершением любой кодовой задачи все 4 команды должны проходить с **0 ошибок и 0 предупреждений**:

```powershell
cargo test --target x86_64-pc-windows-msvc
cargo test --lib --features uiaccess --target x86_64-pc-windows-msvc
cargo check --all-targets --target x86_64-pc-windows-msvc
cargo build --release --features uiaccess --target x86_64-pc-windows-msvc
```

Установка и запуск `uiAccess`-сборки (Windows 11, слой `ZBID_UIACCESS`):

```powershell
# 1. В PowerShell от имени Администратора (сборка, сертификат, подпись, C:\Program Files\AuraBar):
powershell -ExecutionPolicy Bypass -File .\scripts\install-uiaccess.ps1

# 2. В обычной сессии пользователя (строго через Start-Process / ShellExecute, не через '&'):
Start-Process "C:\Program Files\AuraBar\aurabar.exe"
```

Диагностика и аварийное восстановление:

```powershell
# Снимок иконок через временный TrayIconHost с возвратом Explorer:
cargo run --target x86_64-pc-windows-msvc -- --dump-tray-host

# Проверка окружения (DPI, мониторы, конфиг, D2D/DWrite/WIC, UIAccess):
cargo run --target x86_64-pc-windows-msvc -- --check-env

# Подробные debug-логи без скрытия штатной панели:
$env:RUST_LOG = "aurabar=debug"
cargo run --target x86_64-pc-windows-msvc -- --no-hide-native

# Принудительное восстановление штатной панели задач (также горячая клавиша Ctrl+Alt+Shift+Backspace):
cargo run --target x86_64-pc-windows-msvc -- --restore
```
