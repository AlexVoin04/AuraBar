# Архитектура проекта AuraBar

**AuraBar** — легковесная нативная замена панели задач и меню «Пуск» для Windows 11 на Rust, работающая строго как отдельный пользовательский процесс через документированные Win32 / DWM / Direct2D / DirectWrite / WIC / COM / Shell / TSF API.

---

## 1. Ключевые ограничения и гарантии надёжности

1. **Никакого DLL-инжекта, патчинга памяти или хуков внутрь `explorer.exe`.** Все операции с оболочкой, окнами, Jump Lists, раскладкой и системным треем выполняются извне в user-space.
2. **Гарантированное восстановление штатной панели задач Windows (`Shell_TrayWnd` и всех `Shell_SecondaryTrayWnd`):**
   - `NativeTaskbarGuard` (`Drop`) — при любом штатном выходе; уничтожение прокси-хоста `TrayIconHost` выполняется **до** рассылки `TaskbarCreated`, возвращая иконки трея в `explorer.exe`.
   - `std::panic::set_hook` — при любой панике (использует стек-буфер `[HWND; 16]`, без аллокаций в куче).
   - `SetConsoleCtrlHandler` — при `Ctrl+C`, `Ctrl+Break`, закрытии консоли, выходе из сеанса и выключении.
   - `WM_QUERYENDSESSION` / `WM_ENDSESSION` — при завершении сеанса Windows.
   - Глобальная аварийная горячая клавиша `Ctrl + Alt + Shift + Backspace` — мгновенное восстановление штатной панели и завершение процесса.
   - CLI-флаг `--restore` — ручное аварийное восстановление, если процесс был завершён через `TerminateProcess`.
   - При перезапуске `explorer.exe` (`TaskbarCreated`) и смене дисплеев (`WM_DISPLAYCHANGE`) штатные панели повторно скрываются без перезаписи сохранённого исходного состояния `ABM_GETSTATE`.
3. **Минимальное потребление ресурсов:**
   - Без Electron / WebView2 / браузерных движков и без `tokio`.
   - Строго event-driven архитектура: Win32 message loop (`GetMessageW`) + `SetWinEventHook` + `IAppVisibility` + `RegNotifyChangeKeyValue` + `FindFirstChangeNotificationW` в блокирующихся потоках + таймеры строго на время анимаций, условного keep-alive опроса при `occluded && (Visible | Showing)` и одноразовых дебаунсов.
   - Цель: `< 20 МБ` RAM, `~0%` CPU в простое, компактный release-бинарник (`~2.19 МиБ` с `--features uiaccess`).

---

## 2. Крейты и feature-флаги

### Активные зависимости

| Крейт | Версия | Назначение |
| --- | --- | --- |
| `windows` | `0.62` | Официальные привязки Win32, DWM, Direct2D, DirectWrite, WIC, COM, Shell, TSF, HiDPI, Accessibility, Security, Registry, Power, Console, FileSystem |
| `windows-core` | `0.62` | Базовые COM/HRESULT/интерфейсные примитивы `windows` |
| `serde` | `1` (`derive`) | Сериализация/десериализация конфигурации |
| `toml` | `1` | Формат `%APPDATA%\AuraBar\config.toml` |
| `thiserror` | `2` | Типизированные ошибки |
| `tracing` | `0.1` | Структурированное логирование |
| `tracing-subscriber` | `0.3` (`env-filter`) | Вывод логов с фильтрацией по `RUST_LOG` |

> **Осознанные исключения:** `tokio`, `notify`, `ctrlc`, `clap`, `winit` и WebView2 не добавляются. Горячая перезагрузка конфига реализована через нативный Win32 `FindFirstChangeNotificationW` + `CreateEventW`, `Ctrl+C` — через `SetConsoleCtrlHandler`, CLI-парсер — стандартными средствами `std::env::args_os`.

### Активные feature-флаги `windows = "0.62"` (фактический список из `Cargo.toml`)

- **База, окна, ввод, IPC и система:**
  - `Win32_Foundation`, `Win32_UI_WindowsAndMessaging`, `Win32_UI_Controls`, `Win32_UI_HiDpi`, `Win32_UI_Input_KeyboardAndMouse`
  - `Win32_System_DataExchange` (`COPYDATASTRUCT` / `WM_COPYDATA` для `TrayIconHost`)
  - `Win32_System_Diagnostics_ToolHelp` (`CreateToolhelp32Snapshot` для сопоставления процессов в `uia_fallback`)
  - `Win32_System_Console`, `Win32_System_LibraryLoader`, `Win32_System_Memory` (`OpenFileMappingW` / `MapViewOfFile` / `VirtualQuery` для read-only SHM-мостов °C ЦП), `Win32_System_Ole`, `Win32_System_Power`, `Win32_System_ProcessStatus` (`GetProcessMemoryInfo` / `K32EnumProcesses` для топ-5 процессов в flyout), `Win32_System_Registry`, `Win32_System_SystemInformation` (`GlobalMemoryStatusEx`), `Win32_System_Threading` (`GetSystemTimes`), `Win32_System_Variant`
  - `Win32_Security` (проверка `TokenUIAccess` через `GetTokenInformation` для диагностики слоя `ZBID_UIACCESS`)
- **Графика, DWM, текст и иконки:**
  - `Win32_Graphics_Gdi`, `Win32_Graphics_Dwm`
  - `Win32_Graphics_Direct2D`, `Win32_Graphics_Direct2D_Common`, `Win32_Graphics_DirectWrite`, `Win32_Graphics_Dxgi` (`CreateDXGIFactory1` / `IDXGIAdapter3` fallback VRAM), `Win32_Graphics_Dxgi_Common`
  - `Win32_Graphics_Imaging` (WIC `IWICImagingFactory` для декодирования `HICON` -> premultiplied BGRA -> `ID2D1Bitmap`)
- **Отслеживание окон, COM, Shell и Jump Lists:**
  - `Win32_UI_Accessibility` (`SetWinEventHook` / `UnhookWinEvent`, минимальный UIA-fallback `CUIAutomation8` / `IUIAutomation2`)
  - `Win32_System_Com`, `Win32_System_Com_StructuredStorage` (`IStorage`, `StgOpenStorageEx`, `PROPVARIANT`, `IConnectionPointContainer` / `IConnectionPoint`)
  - `Win32_Storage_FileSystem` (`FindFirstChangeNotificationW`, `GetFileVersionInfoW` / `VerQueryValueW`, `QueryDosDeviceW`)
  - `Win32_Storage_EnhancedStorage` (`PKEY_AppUserModel_ID`, `PKEY_AppUserModel_RelaunchCommand`, `PKEY_AppUserModel_RelaunchDisplayNameResource`, `PKEY_AppUserModel_IsDestListSeparator`, `PKEY_Title`)
  - `Win32_UI_Shell`, `Win32_UI_Shell_Common`, `Win32_UI_Shell_PropertiesSystem` (`SHAppBarMessage`, `SHGetFileInfoW`, `SHGetPropertyStoreForWindow`, `IApplicationDocumentLists`, `IShellLinkW`, `IShellItem`, `ShellExecuteExW`, `IAppVisibility`, `NIN_SELECT`)
- **Правый системный сегмент и TSF-раскладка:**
  - `Win32_Media_Audio`, `Win32_Media_Audio_Endpoints` (CoreAudio `IMMDeviceEnumerator`, `IAudioEndpointVolume`, `IAudioEndpointVolumeCallback`, `IMMNotificationClient`)
  - `Win32_Networking_NetworkListManager` (`INetworkListManager`, `INetworkListManagerEvents`)
  - `Win32_NetworkManagement_IpHelper`, `Win32_NetworkManagement_Ndis`, `Win32_NetworkManagement_WiFi` (`ConvertInterfaceGuidToLuid`, `GetIfEntry2`, `MIB_IF_ROW2`, `WlanOpenHandle` / `WlanQueryInterface`)
  - `Win32_Globalization` (`GetLocalTime`, `GetTimeFormatEx`, `GetDateFormatEx`, `LCIDToLocaleName`, `GetLocaleInfoEx`)
  - `Win32_UI_TextServices` (TSF `CLSID_TF_InputProcessorProfiles`, `ITfInputProcessorProfileMgr::ActivateProfile` для Fluent-переключателя раскладки)

### Опциональная Cargo-фича `uiaccess`

В `Cargo.toml` определена опциональная фича `uiaccess` (**выключена по умолчанию**: `default = []`):

- При обычной сборке (`cargo build` / `cargo test`) бинарник собирается без `uiAccess="true"` и запускается из любой папки без подписи кода (окна размещаются в стандартном слое `ZBID_DESKTOP`).
- При сборке с `--features uiaccess` под target `msvc` скрипт `build.rs` встраивает манифест `resources/aurabar.uiaccess.manifest` (`<requestedExecutionLevel level="asInvoker" uiAccess="true" />`) **только** в бинарный таргет `aurabar` (`cargo:rustc-link-arg-bin=aurabar=/MANIFEST:EMBED`, `/MANIFESTUAC:NO`, `/MANIFESTINPUT:...`), благодаря чему библиотечные unit-тесты (`cargo test --lib --features uiaccess`) по-прежнему запускаются без цифровой подписи.
- После подписи доверенным сертификатом и установки в защищённый каталог (`C:\Program Files\AuraBar\aurabar.exe` через `scripts/install-uiaccess.ps1`) Windows 11 выдаёт процессу токен `TokenUIAccess` и размещает окна панели в слое `ZBID_UIACCESS` — поверх системного экрана «Представление задач» (`Win+Tab`).

### Планируемые дополнительные feature-флаги `windows` (Этап 4)

- **Этап 4 (Меню «Пуск» и настройки):** `Win32_System_Shutdown` (действия питания). Фичи `Win32_UI_Shell_Common` и `Win32_System_Registry` (автозапуск `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`) уже подключены в `Cargo.toml`.

---

## 3. Структура модулей

```text
AuraBar/
├── Cargo.toml
├── build.rs                            # Условное встраивание resources/aurabar.uiaccess.manifest при --features uiaccess
├── .gitattributes                      # Нормализация окончаний строк (LF по умолчанию, CRLF для .ps1/.cmd)
├── AGENTS.md                           # Справочник-инструкция и критические Win32-инварианты для ИИ-агентов
├── CHANGELOG.md                        # Хронология завершённых этапов развития
├── README.md                           # Руководство по сборке, разработке, UIAccess-установке и failsafe
├── docs/
│   └── ARCHITECTURE.md                 # Архитектурная спецификация проекта
├── resources/
│   └── aurabar.uiaccess.manifest       # Win32-манифест с level="asInvoker" uiAccess="true" для ZBID_UIACCESS
├── scripts/
│   └── install-uiaccess.ps1            # Сборка --features uiaccess, локальный сертификат, подпись и установка в Program Files
└── src/
    ├── lib.rs                          # Экспорт всех модулей библиотеки
    ├── main.rs                         # Точка входа, CLI (--check-env, --dump-tray-host, --restore, --autostart, --no-hide-native, --config), тихий release-лог, RAII-цепочка
    ├── app.rs                          # AppCoordinator: скрытое top-level окно, message loop, broadcast-сообщения, hot-reload, таймеры
    ├── config/
    │   ├── mod.rs                      # AuraConfig, ThemeMode (Dark/Light/System), раздельные [appearance.dark]/[appearance.light] (ThemePaletteConfig -> ResolvedThemePalette), валидация, %APPDATA%\AuraBar\config.toml
    │   └── watcher.rs                  # Нативный Win32 watcher (FindFirstChangeNotificationW + debounce 150 мс)
    ├── win32/
    │   ├── mod.rs                      # Общие WM_APP_* константы, проверка TokenUIAccess и UTF-16 утилиты
    │   ├── dpi.rs                      # Per-Monitor DPI v2 и пересчёт DIP <-> PX
    │   ├── single_instance.rs          # Named mutex Local\AuraBar_SingleInstance_Mutex
    │   ├── monitor.rs                  # EnumDisplayMonitors, MONITORINFOEXW, DPI и частота обновления
    │   ├── dwm.rs                      # DWM Acrylic / Mica / Solid / SWCA Acrylic fallback, DWMWCP_ROUND, query_windows_system_is_dark (SystemUsesLightTheme / AppsUseLightTheme)
    │   ├── failsafe.rs                 # find_explorer_shell_tray_wnd, скрытие/восстановление Shell_TrayWnd + Secondary, broadcast_taskbar_created, SPI_SETWORKAREA allowlist, panic hook, Ctrl+C, emergency hotkey
    │   ├── window_util.rs              # DWMWA_EXTENDED_FRAME_BOUNDS / CLOAKED, IPropertyStore, SHLoadIndirectString, AUMID, git-bash.exe fallback
    │   ├── app_visibility.rs           # COM-подписка IAppVisibility / IAppVisibilityEvents (мгновенная детекция меню «Пуск» без поллинга)
    │   └── autostart.rs                # Автозапуск Windows через HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AuraBar (без прав администратора)
    ├── render/
    │   ├── mod.rs                      # RenderContext (общие ID2D1Factory + IDWriteFactory + IWICImagingFactory)
    │   ├── surface.rs                  # SegmentSurface (ID2D1HwndRenderTarget, Premultiplied BGRA, рендер кнопок с учётом ResolvedThemePalette, recreate target)
    │   └── icons.rs                    # Извлечение HICON (WM_GETICON / GCLP_HICON / SHGetFileInfoW), WIC -> 32bppPBGRA, IconCache
    ├── taskbar/
    │   ├── mod.rs                      # TaskbarManager и MonitorTaskbar (сегменты, shyness, Z-order self-healing, оверлеи, клики и меню)
    │   ├── layout.rs                   # Чистая детерминированная функция вычисления RectPx без перекрытий
    │   ├── segment.rs                  # SegmentWindow (WS_POPUP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE)
    │   ├── window_tracker.rs           # SetWinEventHook, фильтрация окон (WS_VISIBLE, TOOLWINDOW, CLOAKED, Task View), дельта-обновления
    │   ├── items.rs                    # Построение списка элементов центрального сегмента (системные, pinned, окна, группы, overflow-combine)
    │   ├── jumplist.rs                 # User-space чтение Jump Lists (CustomDestinations, AutomaticDestinations, Shell CRC-64, Display Name)
    │   └── popup_menu.rs               # Нативное Fluent-меню (светлая/тёмная тема) на Direct2D + DirectWrite + DWM Acrylic
    ├── shyness/
    │   ├── mod.rs                      # Чистый детерминированный ShynessStateMachine, ease_out_cubic, is_point_in_keep_alive_band
    │   ├── occlusion.rs                # Оценка перекрытия taskbar_zone, ActiveShellOverlay (Start/Search/QuickSettings/NotificationCenter/InputSwitcher/TaskView), единое позиционирование Start/Search по DWMWA_EXTENDED_FRAME_BOUNDS
    │   └── trigger.rs                  # EdgeTriggerWindow: 2px невидимое (alpha=1) окно-триггер у нижнего края монитора
    ├── tray/
    │   ├── mod.rs                      # TrayService (координация провайдеров, TrayIconHost, UiaTrayFallback, закреплённых значков и тултипов)
    │   ├── host.rs                     # Нативный user-space прокси Shell_TrayWnd (WM_COPYDATA, SHELLTRAYDATA, NIS_HIDDEN, NIF_GUID, prune_dead_icons, NIM_GETRECT, forwarding, PostMessageW)
    │   ├── uia_fallback.rs             # Минимальный изолированный UIA-fallback (стартовый снимок Opera/NVIDIA + клики для callback_message == 0)
    │   ├── pinned.rs                   # Событийный watcher HKCU\Control Panel\NotifyIconSettings (RegNotifyChangeKeyValue) и PinnedMenuMonitor
    │   ├── overflow_popup.rs           # Компактное Fluent-окно скрытых значков ^ в режимах «Сетка» (grid) и «Список» (list) (Direct2D + DWM Acrylic + светлая/тёмная тема)
    │   ├── clock.rs                    # Локальные часы/дата, выровненный по границе минуты/секунды таймер
    │   ├── volume.rs                   # CoreAudio (IAudioEndpointVolumeCallback + IMMNotificationClient, колесо, mute)
    │   ├── network.rs                  # INetworkListManagerEvents + GetIfEntry2 + wlanapi (Ethernet / Wi-Fi / Offline)
    │   ├── layout_lang.rs              # GetKeyboardLayout для last_foreground_hwnd (с UWP CoreWindow), диагностика HKL без фантомной подгрузки и Fluent TSF-переключатель раскладки
    │   ├── items.rs                    # Чистая DIP-раскладка ([ ^ ] [ Pinned_0..N ] [ Громкость ] ... [ Колокольчик ]) и hit-testing правого сегмента
    │   └── tooltip.rs                  # Fluent-подсказка (светлая/тёмная тема, Direct2D + DirectWrite + DWM Acrylic, NOACTIVATE/TRANSPARENT, защита от кликов/меню)
    ├── monitor/
    │   ├── mod.rs                      # MonitorSnapshot, HistoryRing (60 сэмплов без аллокаций), SensorAvailability, probe_monitor_diagnostics / probe_sensors_report
    │   ├── cpu_ram.rs                  # User-space загрузка ЦП (GetSystemTimes) и ОЗУ/Commit (GlobalMemoryStatusEx)
    │   ├── gpu.rs                      # Динамический nvml.dll (нагрузка, °C, VRAM, мощность, вентилятор) + DXGI IDXGIAdapter3 fallback
    │   ├── net.rs                      # Суммарная скорость активных физических интерфейсов (GetIfTable2)
    │   ├── temp_bridge.rs              # Read-only SHM-мосты °C ЦП (HWiNFO64 / MSI Afterburner / RTSS) с VirtualQuery + cap 16 MiB
    │   ├── details.rs                  # Детальная телеметрия: по-ядерная загрузка ЦП (NtQuerySystemInformation) и топ-5 процессов с агрегацией
    │   ├── sampler.rs                  # Паузируемый фоновый поток MonitorSampler (WaitForMultipleObjects(..., INFINITE) в Hidden / fullscreen_active)
    │   ├── items.rs                    # Раскладка левого сегмента (Inline / TwoLine / Bars), табличные цифры (tnum), anti-jitter ширина, пороги и тултипы
    │   └── flyout.rs                   # Ленивая Fluent-карточка AuraBarMonitorFlyout (графики, ядра, GPU/VRAM/ОЗУ/сеть, топ-5 процессов, выгрузка D2D)
    ├── start_menu/
    │   └── mod.rs                      # Заготовка Этапа 4A (двухколоночное меню «Пуск», .lnk/UWP, питание)
    └── settings_ui/
        ├── mod.rs                      # Нативное single-instance Fluent-окно настроек (Win32 + D2D/DWrite, целевой переход на раздел, live-применение, выгрузка при закрытии)
        ├── controls.rs                 # Модель 6 разделов (включая «Мониторинг»), контролы (Toggle/Segmented/Stepper/Slider/ColorPicker/OrderList/ActionButton), мутации AuraConfig
        └── layout.rs                   # Чистая DIP-раскладка, hit-testing, скролл, слайдеры, перестановка блоков и центрирование на мониторе
```

---

## 4. Ключевые подсистемы

### 4.1. `ShynessStateMachine`, защита от мерцания, `ActiveShellOverlay` и оптимизация окклюзии

Конечный автомат работает независимо **для каждого монитора** и является чистой детерминированной логикой (без прямых Win32 вызовов), покрытой unit-тестами.

```mermaid
stateDiagram-v2
    [*] --> Visible

    Visible --> Hiding : OcclusionChanged(true) & !locked & pointer_outside (after hide_delay_ms)
    Hiding --> Hidden : AnimationDone(progress = 1.0)
    Hiding --> Showing : OcclusionChanged(false) / EdgeTriggerEnter / SegmentPointerEnter / LockChanged(true) [preserve progress t]

    Hidden --> Peeking : EdgeTriggerEnter
    Hidden --> Showing : OcclusionChanged(false) / LockChanged(true)
    Peeking --> Hidden : EdgeTriggerLeave (cancel show_delay_ms timer)
    Peeking --> Showing : TimerTick(show_delay_ms elapsed)

    Showing --> Visible : AnimationDone(progress = 1.0) & !occluded
    Showing --> Visible : AnimationDone(progress = 1.0) & (occluded & (pointer_inside | locked))
    Showing --> Hiding : OcclusionChanged(true) & !locked & pointer_outside [preserve progress t]

    Visible --> Visible : DisplayOrPowerReset (re-evaluate occlusion)
    Hidden --> Visible : DisplayOrPowerReset (if !occluded)
```

- **Инварианты Anti-Flicker, `EdgeTriggerWindow` и Z-order:**
  1. **`EdgeTriggerWindow` (2px, `alpha = 1`)** активен строго в состояниях `Hidden` и `Peeking` (скрыт в `Visible`, `Showing`, `Hiding`) и гарантированно восстанавливается по координатам и `HWND_TOPMOST` при каждом входе в `Hidden`.
  2. **Полноширинная нижняя зона удержания (`keep-alive band`)** `bar_top_px - 4 ..= monitor.bottom` с условным таймером `GetCursorPos` (`90 мс`), работающим только при `enabled && occluded && matches!(state, Visible | Showing)` (0% CPU в простое).
  3. **Self-healing `HWND_TOPMOST`** для видимых сегментов и прерываемая анимация `ease_out_cubic(t) = 1 - (1 - t)^3` с сохранением прогресса `t`.
  4. **Coalescing окклюзии (`active_overlay_affected_by_events`):** пакеты `WinEvent` схлопываются таймером без лишних `EnumWindows`, а обход задержки выполняется только если события затрагивают активный или ожидаемый системный оверлей.
- **Системные оверлеи `ActiveShellOverlay` (`src/shyness/occlusion.rs`, `src/win32/app_visibility.rs`):**
  - Поддерживаются варианты: `None`, `Start`, `Search`, `QuickSettings`, `NotificationCenter`, `InputSwitcher`, `TaskView` (устаревший `TrayOverflow` удалён после перехода на нативную сетку `TrayIconHost`).
  - **`Start` (`Win`) и `Search` (`Win+S`):** мгновенная детекция «Пуска» без поллинга через COM `IAppVisibility` / `IAppVisibilityEvents`, обнаружение `SearchHost.exe` / `SearchApp.exe` и единая высота позиционирования обоих оверлеев над панелью с учётом реальной видимой рамки `DWMWA_EXTENDED_FRAME_BOUNDS` без изменения размеров окон (`lift_shell_overlay_above_bar`).
  - **`InputSwitcher` (`Win+Space`):** пробуждение панели при открытии `Shell_InputSwitchTopLevelWindow`; `SetWindowPos` к самому оверлею **не применяется** — при перекрытии только правый сегмент временно уступает `HWND_NOTOPMOST`, а корректное позиционирование в `uiAccess` обеспечивается синхронизацией координат скрытого прокси `Shell_TrayWnd` (`sync_proxy_bounds`).
  - **`QuickSettings` (`Win+A`) и `NotificationCenter` (`Win+N`):** поддержка `ShellHost.exe` / `ControlCenterWindow` (Win11 24H2/25H2) и `ShellExperienceHost.exe` (22H2/23H2).
  - **`TaskView` (`Win+Tab`):** сброс окклюзии на всех мониторах с исключением `Alt+Tab` (`Task Switching`); отображение `AuraBar` поверх Task View обеспечивается сборкой `--features uiaccess` (`ZBID_UIACCESS`).

### 4.2. Раздельные темы оформления, Fluent-меню ПКМ и Jump Lists

- **Раздельные светлая и тёмная темы (`src/config/mod.rs`, `src/win32/dwm.rs`, `src/app.rs`):** в `[appearance]` задаётся режим `theme_mode` (`"dark"` / `"light"` / `"system"` — «Тёмная» / «Светлая» / «Как в Windows») и две полностью независимые палитры `[appearance.dark]` и `[appearance.light]` (`ThemePaletteConfig`: `background_color`, `accent_color`, `border_color`, `opacity`), сохраняется обратная совместимость со старыми полями (`dark_mode`, `tint_color`, `tint_opacity`). В режиме `system` активная тема Windows читается из `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize` (`SystemUsesLightTheme` с fallback на `AppsUseLightTheme`) и мгновенно обновляется по системному сообщению `WM_SETTINGCHANGE("ImmersiveColorSet")` (0% CPU в простое). Вычисленная `ResolvedThemePalette` единообразно применяется к сегментам, `AuraBarPopupMenuWindow`, `AuraBarOverflowPopupWindow`, `AuraBarTooltipWindow`, `AuraBarMonitorFlyout` и `AuraBarSettingsWindow` (включая `DWMWA_USE_IMMERSIVE_DARK_MODE`).
- **Fluent-меню (`src/taskbar/popup_menu.rs`):** единое адаптивное окно `AuraBarPopupMenuWindow` (Direct2D + DirectWrite + DWM Acrylic, `DWMWCP_ROUND`) обслуживает меню ПКМ приложений с Jump Lists, выбор окна из группы, меню пустой области панели и Fluent-меню выбора раскладки клавиатуры. Показ меню и все реэнтерабельные Win32-вызовы выполняются строго вне `RefCell::borrow_mut()`.
- **User-space Jump Lists (`src/taskbar/jumplist.rs`):** чтение `.customDestinations-ms` (бинарный парсер с футером `0xBABF_FBAB`) и `.automaticDestinations-ms` (`IApplicationDocumentLists` + fallback `StgOpenStorageEx`), хеширование AppID нативным Shell CRC-64 (`0x92C6_4265_D321_39A4`), цепочка резолва `App Display Name` и спец-резолв `mintty.exe -> git-bash.exe`.

### 4.3. Нативный системный трей (`TrayIconHost`, `UiaTrayFallback`, закреплённые иконки и `^`)

- **Прокси-хост `TrayIconHost` (`src/tray/host.rs`):**
  - Перед созданием собственного прокси находит настоящий `Shell_TrayWnd` процесса `explorer.exe` строго через `find_explorer_shell_tray_wnd()` (фильтр `pid != current_pid`).
  - Создаёт скрытое окно `"Shell_TrayWnd"` (`!WS_VISIBLE`, `HWND_TOPMOST`) и дочернее `"TrayNotifyWnd"`, синхронизируя их экранные координаты с нижней полосой и правым сегментом через `sync_proxy_bounds()`.
  - Открывает UIPI whitelist (`ChangeWindowMessageFilterEx(..., MSGFLT_ALLOW)` для `WM_COPYDATA`, `TaskbarCreated`, `WM_APPCOMMAND`, `WM_COMMAND`, `0x05C1`), чтобы Medium-процессы могли доставлять иконки в `uiAccess`-сборку.
  - Разбирает `SHELLTRAYDATA` (`dwData == 1`, `dwSignature == 0x34753423`) с 32-битной wire-структурой `NOTIFYICONDATAW32` на x64 (sign-extend 32-битных `HWND`/`HICON`, `cbSize = 956` для V4), поддерживает `NIS_HIDDEN` и идентификацию по `NIF_GUID`, немедленно конвертирует `HICON -> 32bppPBGRA` до возврата `LRESULT(1)`, сохраняет кэш битмапа и ненулевой `callback_message` при `NIM_MODIFY` и автоматически удаляет мёртвые иконки закрытых окон (`prune_dead_icons` / `prune_dead_icons_if_any`).
  - Отвечает на `NIM_GETRECT` (`dwData == 3`, 36-байтный формат Win11 x64: `0` в `[8..12]`, `hWnd` в `[12..16]`, `uID` в `[16..20]`, `guidItem` в `[20..36]`, кодирование отрицательных координат `DISPLAY2` через `i16 as u16`) и фиксирует `last_clicked` до `PostMessageW`.
  - Прозрачно пробрасывает прочие `WM_COPYDATA` (включая `dwData == 0` / `SHAppBarMessage`) и `WM_USER..=0xFFFF` в `explorer_tray_hwnd` под защитой `ForwardDepthGuard`.
  - Выполняет однократную рассылку `TaskbarCreated` (`HWND_BROADCAST` + `EnumWindows` + `HWND_MESSAGE` до 65536) без таймерного спама; при `Drop` / `failsafe` сначала уничтожает прокси, затем рассылает `TaskbarCreated`, возвращая иконки в `explorer.exe`.
  - Доставляет клики (ЛКМ, двойной ЛКМ, СКМ, ПКМ) напрямую через `PostMessageW` с учётом `NOTIFYICON_VERSION` (`< 4` vs `>= 4`).
- **Минимальный `UiaTrayFallback` (`src/tray/uia_fallback.rs`):**
  - Изолирован и вызывается строго в двух случаях: (1) одноразовый стартовый снимок `supplemental_uia_icons` (`TIMER_TRAY_HOST_SUPPLEMENTAL_SCAN`) для уже запущенных приложений, игнорирующих `TaskbarCreated` (`Opera`, `NVIDIA`); (2) целевой fallback-клик для иконок из `supplemental_uia_icons` или иконок хоста с `callback_message == 0` (`SecurityHealthSystray.exe`).
- **Закреплённые значки, Fluent-сетка `^` и контекстные меню (`src/tray/pinned.rs`, `src/tray/overflow_popup.rs`, `src/tray/items.rs`, `src/tray/tooltip.rs`):**
  - Закрепление синхронизируется с `HKCU\Control Panel\NotifyIconSettings` событийно через `NotifyIconSettingsWatcher` (`RegNotifyChangeKeyValue` + `WaitForMultipleObjects`, 0% CPU в простое) с ограничением `max_pinned_icons` (по умолчанию `8`, `0..=16`).
  - Кнопка `^` сохраняет активное визуальное состояние на всё время открытия и мгновенно показывает Fluent-окно `AuraBarOverflowPopupWindow` в режимах «Сетка» (`grid`) и «Список» (`list`) с унифицированным ПКМ и удержанием окна (Direct2D + DWM Acrylic + pixel snapping, светлая/тёмная тема) со всеми незакреплёнными иконками `TrayIconHost` и `supplemental_uia_icons` без дублирования закреплённых.
  - Левый и центральный сегменты никогда не опускаются в `HWND_NOTOPMOST` ради меню трея; для правого сегмента на время внешнего меню запускается условный `PinnedMenuMonitor`.
  - Временный `SPI_SETWORKAREA` используется **строго** по allowlist `requires_temporary_work_area_for_tray_menu` (`QHSafeTray.exe` / `360 Total Security`) с автовосстановлением сжавшихся `IsZoomed`-окон (`should_restore_shrunk_maximized_window`).
  - `FluentTooltip` (`AuraBarTooltipWindow`) мгновенно скрывается на `WM_LBUTTONDOWN` / `WM_RBUTTONDOWN` и блокируется (`is_tooltip_blocked`) при открытых меню, сетке `^` или зажатых кнопках мыши.

### 4.4. Раскладка клавиатуры и Fluent-меню TSF (`src/tray/layout_lang.rs`)

- Индикатор (`РУС`, `ENG`, ...) отслеживает `HKL` последнего не-AuraBar foreground-окна (для UWP `ApplicationFrameWindow` — поток дочернего `CoreWindow`), исключая служебные/всплывающие классы окон, без подгрузки фантомных раскладок и с диагностикой изменений `HKL`.
- При выходе панели из `Hidden` выполняется синхронный `refresh_keyboard_layout` + `paint_now()` **до** `ShowWindow`, исключая показ устаревшей раскладки.
- По ЛКМ на индикатор `РУС`/`ENG` предварительно фиксируется целевое окно (`capture_layout_target_hwnd_raw`) и открывается Fluent-меню со списком установленных раскладок (в текущей теме оформления); после закрытия меню и возврата фокуса целевому окну выполняется переключение через COM TSF `ITfInputProcessorProfileMgr::ActivateProfile` + `WM_INPUTLANGCHANGEREQUEST`.

### 4.5. Системный мониторинг, `AuraBarMonitorFlyout` и 6 разделов `SettingsUi` (`src/monitor/`, `src/settings_ui/`)

- **Левый сегмент и `MonitorSampler` (`src/monitor/{mod,cpu_ram,gpu,net,sampler,items}.rs`):** чистая user-space телеметрия без драйверов ядра и WMI (ЦП `GetSystemTimes`, ОЗУ/Commit `GlobalMemoryStatusEx`, видеокарта через динамический `nvml.dll` с `DXGI` fallback, сеть через `GetIfTable2`). При `taskbar.enable_left_segment == false` поток не создаётся; в состояниях `Hidden` и `fullscreen_active` поток полностью блокируется на `WaitForMultipleObjects(..., INFINITE)` (0% CPU) и мгновенно просыпается по `SetEvent`. Левый сегмент поддерживает стили `Inline`, `TwoLine`, `Bars`, табличные цифры (`tnum`), anti-jitter ширину и цветовые пороги предупреждений.
- **SHM-мосты температур ЦП (`src/monitor/temp_bridge.rs`):** строго read-only (`FILE_MAP_READ`) чтение Shared Memory (`HWiNFO64`, `MSI Afterburner`, `RTSS`) с проверкой региона `VirtualQuery`, лимитом `16 MiB` и безопасным байтовым декодированием без alignment UB.
- **Раскрываемая Fluent-карточка `AuraBarMonitorFlyout` (`src/monitor/{flyout,details}.rs`):** открывается по ЛКМ на левом сегменте, включает 60-секундные Direct2D-графики, сетку логических ядер ЦП (`NtQuerySystemInformation`), подробности GPU/VRAM/ОЗУ/сети, агрегированный топ-5 процессов по ЦП/ОЗУ и быстрые кнопки `Диспетчер` / `Ресурсы` / `⚙`. Детальный опрос активен только пока открыт flyout; при закрытии (`WM_NCDESTROY`) все D2D/DWrite/DIB-ресурсы полностью выгружаются.
- **Окно настроек (`src/settings_ui/`):** 6 разделов («Панель задач», «Автоскрытие», «Системный трей», «Мониторинг», «Меню Пуск», «Система»), поддержка целевого открытия раздела (`initial_section`), live-перестановка `metric_order` (`←` / `→`) и разовая диагностика датчиков (GPU + SHM-мост) строго вне `RefCell::borrow_mut()`.

---

## 5. План реализации по этапам

- **Этап 1 (Фундамент и Безопасность) — завершён:** структура проекта, `config.toml` + Win32 watcher, failsafe скрытия/восстановления штатной панели (panic hook, `Ctrl+C`, `WM_QUERYENDSESSION`/`WM_ENDSESSION`, `Ctrl+Alt+Shift+Backspace`, `--restore`, `Drop`), мультимониторность и Per-Monitor DPI v2, раскладка и базовые сегментированные HWND-окна с DWM Acrylic / SWCA fallback и нативным скруглением Win11.
- **Этап 2 (Ядро панели задач, Анти-мерцание, Fluent-меню, Jump Lists и Task View) — завершён:** `SetWinEventHook`, фильтрация окон (`WS_VISIBLE`, `WS_EX_TOOLWINDOW`, `DWMWA_CLOAKED`), извлечение и кэш иконок (WIC -> premultiplied BGRA -> `ID2D1Bitmap`), Direct2D-рендер центрального сегмента (системные кнопки, закреплённые + открытые окна, режим «Объединять при переполнении»), собственное Fluent-меню ПКМ на Direct2D + DWM Acrylic с user-space Jump Lists, `ShynessStateMachine` с полноширинной keep-alive зоной без осцилляции, детекция Task View (`Win+Tab`) и опциональная сборка `--features uiaccess` (`ZBID_UIACCESS`).
- **Этап 3 (Правый системный сегмент) — завершён:** секция `[tray]` с hot-reload; часы/дата с выровненным по границе минуты/секунды таймером; CoreAudio-громкость (`IAudioEndpointVolumeCallback` + `IMMNotificationClient`, колесо мыши, средний клик); сеть (`INetworkListManagerEvents`, `GetIfEntry2`, `wlanapi`); раскладка клавиатуры с учётом UWP `CoreWindow`; тёмный Direct2D-рендер правого сегмента, Fluent-меню и подсказки; интеграция `QuickSettings` (`Win+A`), `NotificationCenter` (`Win+N`) и `IAppVisibility` (`Start`).
- **Этап А (Стабилизация Z-order, триггеров и раскладки) — завершён:** восстановление `EdgeTriggerWindow` при входе в `Hidden`, self-healing `HWND_TOPMOST` видимых сегментов, синхронное обновление раскладки до `ShowWindow`, пробуждение панели по `Win+Space` (`InputSwitcher`) и строгая защита тултипов от кликов/меню (`is_tooltip_blocked`).
- **Этап Б (Нативный трей Б.1 + Б.2) — завершён:**
  - *Этап Б.1:* нативный user-space прокси `Shell_TrayWnd` (`TrayIconHost`, `WM_COPYDATA`, `SHELLTRAYDATA`, `NIM_GETRECT`, UIPI whitelist, `PostMessageW`, возврат иконок в `explorer.exe`), корректная позиция `Win+Space` в `uiAccess` (`sync_proxy_bounds`), Fluent-меню переключения раскладки через COM TSF (`ITfInputProcessorProfileMgr`), точечный allowlist временного `SPI_SETWORKAREA` (`QHSafeTray.exe`) и автоподъём `Search` (`Win+S`).
  - *Этап Б.2:* удаление legacy UIA-движка (`src/tray/overflow.rs`), выделение минимального изолированного `src/tray/uia_fallback.rs`, удаление устаревшего `ActiveShellOverlay::TrayOverflow`, оптимизация coalescing окклюзии (`active_overlay_affected_by_events`), актуализация документации (`AGENTS.md`, `CHANGELOG.md`, `README.md`, `docs/ARCHITECTURE.md`) и `.gitattributes`; 149/149 unit-тестов, release `--features uiaccess` = `2.19 МиБ`.
- **Этап 4B (Окно настроек, автозапуск, установщик и тихий релиз) — завершён:**
  - *Этап 4B.1:* тихая release-сборка (`windows_subsystem = "windows"` с `AttachConsole` для CLI-флагов), файловое логирование `%APPDATA%\AuraBar\aurabar.log` с ротацией `2 MiB`, автозапуск через `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AuraBar` (`src/win32/autostart.rs`, CLI `--autostart <status|on|off>`), поддержка `-Autostart` в `scripts/install-uiaccess.ps1` и задел `[start_menu]` в `config.toml`.
  - *Этап 4B.2:* нативное single-instance Fluent-окно настроек `AuraBarSettingsWindow` (`src/settings_ui/{mod,controls,layout}.rs`, Win32 + Direct2D + DirectWrite + `DWMWA_USE_IMMERSIVE_DARK_MODE`) с live-применением (`WM_APP_SETTINGS_APPLIED`, дебаунс записи слайдеров и подавление ложного self-reload), активным пунктом «Настройки AuraBar» в меню ПКМ, переключением автозапуска, двухшаговым сбросом и полной выгрузкой Direct2D/DirectWrite-ресурсов в `WM_NCDESTROY`.
- **Релиз `0.2.0` (Системный мониторинг — левый сегмент, Fluent-карточка и вкладка «Мониторинг») — завершён:** user-space ядро мониторинга (`src/monitor/`: ЦП, ОЗУ/Commit, `nvml.dll` + `DXGI`, сеть, SHM-мосты °C ЦП для `HWiNFO64` / `MSI Afterburner` / `RTSS`), паузируемый `MonitorSampler` (0% CPU в `Hidden` и полноэкранных играх), левый сегмент (`Inline` / `TwoLine` / `Bars`, `tnum`, anti-jitter), раскрываемая карточка `AuraBarMonitorFlyout` (60-секундные графики, сетка ядер ЦП, топ-5 процессов, быстрые кнопки), 6-й раздел «Мониторинг» в `SettingsUi` с диагностикой датчиков и расширение `--check-env`.
- **Релиз `0.3.0` (Полировка трея, оверлеев, раскладки и раздельные темы) — завершён:** независимые настраиваемые палитры `[appearance.dark]` и `[appearance.light]` + режим `theme_mode = "system"` («Как в Windows» с живым `WM_SETTINGCHANGE("ImmersiveColorSet")`) во всех окнах и `SettingsUi`, фиксация активного состояния кнопки `^`, `NIS_HIDDEN` / `NIF_GUID` / сохранение кэша иконок / `prune_dead_icons`, унификация ПКМ и удержания в режимах трея `list` и `grid`, устранение фантомной подгрузки раскладки и диагностика `HKL`, единая высота `Start`/`Search` над панелью по `DWMWA_EXTENDED_FRAME_BOUNDS` и встроенная фирменная иконка `AuraBar`.
- **Этап 4A (Фирменное меню «Пуск») — следующий:** двухколоночное меню «Пуск» (`.lnk` + UWP, поиск, правая колонка, действия питания).
