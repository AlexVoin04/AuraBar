# Архитектура проекта AuraBar

**AuraBar** — легковесная нативная замена панели задач и меню «Пуск» для Windows 11 на Rust, работающая строго как отдельный пользовательский процесс через документированные Win32 / DWM / Direct2D / DirectWrite / WIC / COM / Shell API.

---

## 1. Ключевые ограничения и гарантии надёжности

1. **Никакого DLL-инжекта, патчинга памяти или хуков внутрь `explorer.exe`.** Все операции с оболочкой, окнами, Jump Lists и системными панелями выполняются извне в user-space.
2. **Гарантированное восстановление штатной панели задач Windows (`Shell_TrayWnd` и всех `Shell_SecondaryTrayWnd`):**
   - `NativeTaskbarGuard` (`Drop`) — при любом штатном выходе.
   - `std::panic::set_hook` — при любой панике (использует стек-буфер `[HWND; 16]`, без аллокаций в куче).
   - `SetConsoleCtrlHandler` — при `Ctrl+C`, `Ctrl+Break`, закрытии консоли, выходе из сеанса и выключении.
   - `WM_QUERYENDSESSION` / `WM_ENDSESSION` — при завершении сеанса Windows.
   - Глобальная аварийная горячая клавиша `Ctrl + Alt + Shift + Backspace` — мгновенное восстановление штатной панели и завершение процесса.
   - CLI-флаг `--restore` — ручное аварийное восстановление, если процесс был завершён через `TerminateProcess`.
   - При перезапуске `explorer.exe` (`TaskbarCreated`) и смене дисплеев (`WM_DISPLAYCHANGE`) штатные панели повторно скрываются без перезаписи сохранённого исходного состояния `ABM_GETSTATE`.
3. **Минимальное потребление ресурсов:**
   - Без Electron / WebView2 / браузерных движков и без `tokio`.
   - Строго event-driven архитектура: Win32 message loop (`GetMessageW`) + `SetWinEventHook` + Win32 `FindFirstChangeNotificationW` в отдельном блокирующемся потоке + таймеры только на время анимаций и условного keep-alive опроса при `occluded && (Visible | Showing)`.
   - Цель: `< 20 МБ` RAM, `~0%` CPU в простое.

---

## 2. Крейты и feature-флаги

### Активные зависимости

| Крейт | Версия | Назначение |
| --- | --- | --- |
| `windows` | `0.62` | Официальные привязки Win32, DWM, Direct2D, DirectWrite, WIC, COM, Shell, HiDPI, Accessibility, Security, Registry, Power, Console, FileSystem |
| `serde` | `1` (`derive`) | Сериализация/десериализация конфигурации |
| `toml` | `1` | Формат `%APPDATA%\AuraBar\config.toml` |
| `thiserror` | `2` | Типизированные ошибки |
| `tracing` | `0.1` | Структурированное логирование |
| `tracing-subscriber` | `0.3` (`env-filter`) | Вывод логов с фильтрацией по `RUST_LOG` |

> **Осознанные исключения:** `tokio`, `notify`, `ctrlc`, `clap`, `winit` и WebView2 не добавляются. Горячая перезагрузка конфига реализована через нативный Win32 `FindFirstChangeNotificationW` + `CreateEventW`, `Ctrl+C` — через `SetConsoleCtrlHandler`, CLI-парсер — стандартными средствами `std::env::args_os`.

### Активные feature-флаги `windows = "0.62"` (подключены в `Cargo.toml`)

- **База, окна, ввод и система:**
  - `Win32_Foundation`, `Win32_UI_WindowsAndMessaging`, `Win32_UI_Controls`, `Win32_UI_HiDpi`, `Win32_UI_Input_KeyboardAndMouse`
  - `Win32_System_LibraryLoader`, `Win32_System_Threading`, `Win32_System_Console`, `Win32_System_Power`, `Win32_System_Registry`, `Win32_System_Variant`
  - `Win32_Security` (проверка `TokenUIAccess` через `GetTokenInformation` для диагностики слоя `ZBID_UIACCESS`)
- **Графика, DWM, текст и иконки:**
  - `Win32_Graphics_Gdi`, `Win32_Graphics_Dwm`
  - `Win32_Graphics_Direct2D`, `Win32_Graphics_Direct2D_Common`, `Win32_Graphics_DirectWrite`, `Win32_Graphics_Dxgi_Common`
  - `Win32_Graphics_Imaging` (WIC `IWICImagingFactory` для декодирования `HICON` -> premultiplied BGRA -> `ID2D1Bitmap`)
- **Отслеживание окон, COM, Shell и Jump Lists:**
  - `Win32_UI_Accessibility` (`SetWinEventHook` / `UnhookWinEvent`, UI Automation `CUIAutomation8` / `IUIAutomation2` для моста к скрытым иконкам трея)
  - `Win32_System_Com`, `Win32_System_Com_StructuredStorage` (`IStorage`, `StgOpenStorageEx`, `PROPVARIANT`, `IConnectionPointContainer` / `IConnectionPoint`)
  - `Win32_Storage_FileSystem` (`FindFirstChangeNotificationW`, `GetFileVersionInfoW` / `VerQueryValueW`)
  - `Win32_Storage_EnhancedStorage` (`PKEY_AppUserModel_ID`, `PKEY_AppUserModel_RelaunchCommand`, `PKEY_AppUserModel_RelaunchDisplayNameResource`, `PKEY_AppUserModel_IsDestListSeparator`, `PKEY_Title`)
  - `Win32_UI_Shell`, `Win32_UI_Shell_Common`, `Win32_UI_Shell_PropertiesSystem` (`SHAppBarMessage`, `SHGetFileInfoW`, `SHGetPropertyStoreForWindow`, `IApplicationDocumentLists`, `IShellLinkW`, `IShellItem`, `ShellExecuteExW`, `IAppVisibility`)
- **Правый системный сегмент (Этап 3):**
  - `Win32_Media_Audio`, `Win32_Media_Audio_Endpoints` (CoreAudio `IMMDeviceEnumerator`, `IAudioEndpointVolume`, `IAudioEndpointVolumeCallback`, `IMMNotificationClient`)
  - `Win32_Networking_NetworkListManager` (`INetworkListManager`, `INetworkListManagerEvents`)
  - `Win32_NetworkManagement_IpHelper`, `Win32_NetworkManagement_Ndis`, `Win32_NetworkManagement_WiFi` (`ConvertInterfaceGuidToLuid`, `GetIfEntry2`, `MIB_IF_ROW2`, `WlanOpenHandle` / `WlanQueryInterface` для типа адаптера и сигнала Wi-Fi)
  - `Win32_Globalization`, `Win32_System_SystemInformation` (`GetLocalTime`, `GetTimeFormatEx`, `GetDateFormatEx`, `LCIDToLocaleName`, `GetLocaleInfoEx`)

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
├── README.md                           # Руководство по сборке, разработке, UIAccess-установке и failsafe
├── docs/
│   └── ARCHITECTURE.md                 # Архитектурная спецификация проекта
├── resources/
│   └── aurabar.uiaccess.manifest       # Win32-манифест с level="asInvoker" uiAccess="true" для ZBID_UIACCESS
├── scripts/
│   └── install-uiaccess.ps1            # Сборка --features uiaccess, локальный сертификат, подпись и установка в Program Files
└── src/
    ├── lib.rs                          # Экспорт всех модулей библиотеки
    ├── main.rs                         # Точка входа, CLI (--check-env, --restore, --no-hide-native, --config), RAII-цепочка
    ├── app.rs                          # AppCoordinator: скрытое top-level окно, message loop, broadcast-сообщения, hot-reload, таймеры
    ├── config/
    │   ├── mod.rs                      # AuraConfig, ColorRgba, SizePreset, CombineMode, валидация, %APPDATA%\AuraBar\config.toml
    │   └── watcher.rs                  # Нативный Win32 watcher (FindFirstChangeNotificationW + debounce 150мс)
    ├── win32/
    │   ├── mod.rs                      # Общие WM_APP_* константы, проверка TokenUIAccess и UTF-16 утилиты
    │   ├── dpi.rs                      # Per-Monitor DPI v2 и пересчёт DIP <-> PX
    │   ├── single_instance.rs          # Named mutex Local\AuraBar_SingleInstance_Mutex
    │   ├── monitor.rs                  # EnumDisplayMonitors, MONITORINFOEXW, DPI и частота обновления
    │   ├── dwm.rs                      # DWM Acrylic / Mica / Solid / SWCA Acrylic fallback, DWMWCP_ROUND, border color
    │   ├── failsafe.rs                 # Скрытие/восстановление Shell_TrayWnd + Secondary, panic hook, Ctrl+C, emergency hotkey
    │   └── window_util.rs              # DWMWA_EXTENDED_FRAME_BOUNDS / CLOAKED, IPropertyStore, SHLoadIndirectString, AUMID, git-bash.exe fallback, force_foreground_window
    ├── render/
    │   ├── mod.rs                      # RenderContext (общие ID2D1Factory + IDWriteFactory + IWICImagingFactory)
    │   ├── surface.rs                  # SegmentSurface (ID2D1HwndRenderTarget, Premultiplied BGRA, рендер кнопок, recreate target)
    │   └── icons.rs                    # Извлечение HICON (WM_GETICON / GCLP_HICON / SHGetFileInfoW), WIC -> BGRA, IconCache
    ├── taskbar/
    │   ├── mod.rs                      # TaskbarManager и MonitorTaskbar (управление сегментами, shyness, keep-alive, клики и меню по мониторам)
    │   ├── layout.rs                   # Чистая детерминированная функция вычисления RectPx без перекрытий
    │   ├── segment.rs                  # SegmentWindow (WS_POPUP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE)
    │   ├── window_tracker.rs           # SetWinEventHook, фильтрация окон (WS_VISIBLE, TOOLWINDOW, CLOAKED, Task View), дельта-обновления
    │   ├── items.rs                    # Построение списка элементов центрального сегмента (системные, pinned, окна, группы, overflow-combine)
    │   ├── jumplist.rs                 # User-space чтение Jump Lists (CustomDestinations, AutomaticDestinations, Shell CRC-64, Display Name)
    │   └── popup_menu.rs               # Нативное тёмное Fluent-меню ПКМ на Direct2D + DirectWrite + DWM Acrylic
    ├── shyness/
    │   ├── mod.rs                      # Чистый детерминированный ShynessStateMachine, ease_out_cubic, is_point_in_keep_alive_band
    │   ├── occlusion.rs                # Оценка перекрытия taskbar_zone (DWMWA_EXTENDED_FRAME_BOUNDS) и детекция Task View (Win+Tab)
    │   └── trigger.rs                  # EdgeTriggerWindow: 2px невидимое (alpha=1) окно-триггер у нижнего края монитора
    ├── tray/
    │   ├── mod.rs                      # TrayService (координация подмодулей, снапшот, кэш визуалов закреплённых значков, подсказки)
    │   ├── clock.rs                    # Локальные часы/дата, выровненный по границе минуты/секунды таймер
    │   ├── volume.rs                   # CoreAudio (IAudioEndpointVolumeCallback + IMMNotificationClient, колесо, mute)
    │   ├── network.rs                  # INetworkListManagerEvents + GetIfEntry2 + wlanapi (Ethernet / Wi-Fi / Offline)
    │   ├── layout_lang.rs              # GetKeyboardLayout для last_foreground_hwnd (с поддержкой UWP CoreWindow) и переключение
    │   ├── overflow.rs                 # Гибридный UIA-мост ^ (режимы native и grid), прямое чтение MainTray из Shell_TrayWnd, 3-фазный RMB и атомарный LMB
    │   ├── overflow_popup.rs           # Компактная тёмная Fluent-сетка скрытых значков (Direct2D + DWM Acrylic + pixel snapping)
    │   ├── pinned.rs                   # Событийный watcher HKCU\Control Panel\NotifyIconSettings (RegNotifyChangeKeyValue), PinnedMenuMonitor и дедупликация grid
    │   ├── items.rs                    # Чистая DIP-раскладка ([ ^ ] [ Pinned_0..N ] [ Громкость ] ... [ Колокольчик ]) и hit-testing правого сегмента
    │   └── tooltip.rs                  # Тёмная Fluent-подсказка (Direct2D + DirectWrite + DWM Acrylic, NOACTIVATE/TRANSPARENT)
    ├── start_menu/
    │   └── mod.rs                      # Заготовка Этапа 4 (двухколоночное меню «Пуск», .lnk/UWP, питание)
    └── settings_ui/
        └── mod.rs                      # Заготовка Этапа 4 (нативное окно настроек и автозапуск)
```

---

## 4. `ShynessStateMachine`, защита от мерцания и Task View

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

### Входные события и параметры

- **События:**
  - `OcclusionChanged(bool)` — пересекает ли видимое активное/развёрнутое/полноэкранное окно (`DWMWA_EXTENDED_FRAME_BOUNDS`) прямоугольник `taskbar_zone` текущего монитора.
  - `EdgeTriggerEnter` / `EdgeTriggerLeave` — вход/выход курсора в невидимое (`alpha=1`, `LWA_ALPHA`) 2px окно-триггер у нижнего края монитора.
  - `SegmentPointerEnter` / `SegmentPointerLeave` — вход/выход курсора в любой сегмент данного монитора (а также удержание через нижнюю keep-alive зону).
  - `LockChanged(bool)` — жёсткая блокировка скрытия (открыто Fluent-меню ПКМ, выбор окна из группы, будущее меню «Пуск» / flyout).
  - `TimerTick` — срабатывание таймера гистерезиса (`show_delay_ms = 120`, `hide_delay_ms = 350`) или шага анимации (`AnimationStep { dt_ms }`).
  - `DisplayOrPowerReset` — `WM_DISPLAYCHANGE`, `WM_DPICHANGED`, выход из сна (`WM_POWERBROADCAST`).
- **Анимация скольжения:** `ease_out_cubic(t) = 1 - (1 - t)^3`, длительность `150–180 мс` (по умолчанию `160 мс`), шаг таймера согласован с `monitor.refresh_hz`.

### Инварианты защиты от мерцания (Anti-Flicker) и устранение осцилляции

1. **Окно-триггер 2px активно только в состояниях `Hidden` и `Peeking`.** В остальных состояниях (`Visible`, `Showing`, `Hiding`) оно скрыто и не конкурирует с сегментами за события мыши.
2. **Жёсткая блокировка скрытия.** Пока `locked == true` или курсор находится внутри любого сегмента монитора (либо в keep-alive зоне), переход `Visible -> Hiding` невозможен и таймер скрытия отменяется.
3. **Полноширинная нижняя зона удержания (`keep-alive band`) и условный опрос `GetCursorPos`:**
   - В плавающем макете между сегментами и ниже нижнего края сегментов (`edge_margin_dip`) есть зазоры: без дополнительной защиты курсор, вызвавший панель у самого нижнего края экрана (`y == monitor.bottom - 1`), оказывается вне HWND сегмента и вызывает цикл `Showing -> Visible -> Hiding -> Hidden -> Peeking -> Showing` (осцилляцию).
   - Для устранения осцилляции введена полноширинная нижняя полоса удержания `bar_top_px - 4 ..= monitor.bottom` (`KEEP_ALIVE_TOP_MARGIN_PX = 4` в `is_point_in_keep_alive_band`).
   - В `TaskbarManager` запускается лёгкий таймер опроса `GetCursorPos` (`KEEP_ALIVE_POLL_MS = 90` мс), который включается **строго условно** (`ShynessStateMachine::should_poll_keep_alive()`): только когда `enabled && occluded && matches!(state, Visible | Showing)`. В покое (когда панель скрыта или не перекрыта) таймер полностью остановлен и даёт `0%` CPU.
4. **Прерываемая анимация с сохранением прогресса `t`.** Разворот `Hiding <-> Showing` продолжает движение от текущего смещения `progress ∈ [0, 1]`, без телепортации и рывков.
5. **Независимые FSM на каждом мониторе.** Полноэкранное окно на втором мониторе не скрывает панель на основном мониторе.
6. **Фильтрация шумовых окон.** При расчёте перекрытия игнорируются `Progman`, `WorkerW`, `Shell_TrayWnd`, `Shell_SecondaryTrayWnd`, всплывающие подсказки (`tooltips_class32`), `DWMWA_CLOAKED`-окна, прозрачные служебные оверлеи и окна самой `AuraBar`.
7. **Поддержка экрана «Представление задач» (`Win+Tab` / Task View):**
   - В `src/shyness/occlusion.rs` (`is_task_view_candidate`, `resolve_monitors_occlusion`) выполняется детекция активного окна Task View по классам `MultitaskingViewFrame`, `XamlExplorerHostIslandWindow`, `Windows.UI.Core.CoreWindow` от `explorer.exe` с проверкой покрытия монитора/рабочей области (`>= 90%` высоты по всей ширине) и явным исключением `Alt+Tab` (`Task Switching` / `Переключение задач`).
   - При обнаружении Task View перекрытие для всех мониторов сбрасывается (`per_monitor = [None; N]`), удерживая панель видимой и кликабельной.
   - Чтобы окна `AuraBar` отображались **поверх** системного полотна Task View в Windows 11, используется сборка с `--features uiaccess` (`uiAccess="true"`), подписанная и установленная в `C:\Program Files\AuraBar\aurabar.exe` (слой `ZBID_UIACCESS`).

---

### Fluent-меню ПКМ и Jump Lists

- **Fluent-меню (`src/taskbar/popup_menu.rs`):**
  - Вместо устаревших GDI-меню `CreatePopupMenu` / `TrackPopupMenuEx` во всей `AuraBar` используется собственное тёмное Fluent-окно `AuraBarPopupMenuWindow`, отрисовываемое через **Direct2D + DirectWrite + DWM Acrylic** (`DWMWCP_ROUND`, акцентная рамка, hover/focus-подсветка).
  - Единый компонент обслуживает все всплывающие сценарии: меню ПКМ по приложению (с разделами Jump List), выбор окна из сгруппированной кнопки и меню ПКМ по пустой области панели.
  - Поддерживает автоматическое позиционирование над сегментом в пределах монитора, прокрутку колесом мыши со скроллбаром при длинных списках, кастомные векторные глифы (`Pin`, `Unpin`, `Close`, `TaskManager`, `Settings`, `Exit`) и полную навигацию с клавиатуры (`Up`, `Down`, `Home`, `End`, `Enter`, `Esc`).
  - На время отображения меню в `ShynessStateMachine` выставляется `LockChanged(true)`, исключая случайное скрытие панели.
- **User-space Jump Lists (`src/taskbar/jumplist.rs`):**
  - Читает списки переходов приложений полностью в user-space, без хуков и инжекта в `explorer.exe`:
    - **`CustomDestinations` (`.customDestinations-ms`):** бинарный парсер с проверкой лимитов и футера `0xBABF_FBAB` — извлекает пользовательские категории (например, `Recent Folders`), ссылки на известные категории (`Frequent` / `Recent`) и `Tasks` («Задачи»).
    - **`AutomaticDestinations` (`.automaticDestinations-ms`):** чтение через документированный COM API `IApplicationDocumentLists` (`ADLT_RECENT` / `ADLT_FREQUENT`) с fallback-разбором compound-файла (`StgOpenStorageEx` -> поток `DestList` + нумерованные потоки `IShellLinkW`).
  - **Хеширование AppID:** реализован нативный Windows Shell CRC-64 (отражённый LSB-first полином `0x92C6_4265_D321_39A4`, начальное значение `0xFFFF_FFFF_FFFF_FFFF`, без финального XOR, по UTF-16LE байтам в верхнем регистре) с подстановкой `FOLDERID_*` GUID для известных системных каталогов и проверкой как unpadded (`%I64x`), так и 16-символьного zero-padded имени файла.
  - **Резолв имени приложения и команды запуска (`jumplist.rs`, `win32/window_util.rs`):**
    - `App Display Name`: приоритетная цепочка `PKEY_AppUserModel_RelaunchDisplayNameResource` (через `SHLoadIndirectString`) -> UWP `IShellItem` (`SIGDN_NORMALDISPLAY`) -> версия PE (`FileDescription` / `ProductName` через `GetFileVersionInfoW` / `VerQueryValueW`) -> имя исполняемого файла.
    - Спец-резолв для Git Bash / MSYS2 Mintty: для процессов `...\usr\bin\mintty.exe` автоматически определяется `..\..\git-bash.exe`, чтобы закрепление, объединение с pinned-элементом, запуск нового окна и Jump List работали корректно.

### Закреплённые значки трея на правом сегменте (`src/tray/pinned.rs`, `src/tray/overflow.rs`, `src/tray/items.rs`)

- **Чтение без пробуждения overflow:** поскольку штатная `Shell_TrayWnd` постоянно жива (`visible=true, alpha=0`), закреплённые значки (`AutomationId == "NotifyItemIcon"`) читаются напрямую из `Shell_TrayWnd` в порядке слева направо по `BoundingRectangle.left` (с ограничением `max_pinned_icons`, по умолчанию `8`, допустимо `0..=16`) — без вызова `Chevron.Invoke()` и без обращения к `TopLevelWindowForOverflowXamlIsland`. Поддерживаются как именованные, так и безымянные (`Name == ""`) значки; иконки `16×16 DIP` резолвятся и кэшируются через `IconCache` (`NotifyIconSettings` → `IconSnapshot` → `ExecutablePath` → `AUMID` → запущенные процессы → `PrintWindow` crop) и отрисовываются с pixel snapping (`snap_icon_rect_dip`).
- **Событийная синхронизация (0% CPU в простое):**
  - `NotifyIconSettingsWatcher` (`src/tray/pinned.rs`) открывает `HKCU\Control Panel\NotifyIconSettings` с `KEY_NOTIFY` и в выделенном блокирующемся потоке вызывает `RegNotifyChangeKeyValue(..., fAsynchronous = true)` + `WaitForMultipleObjects(&[stop_event, reg_event], false, INFINITE)` (завершается чисто по `stop_event` в `Drop`).
  - Дополнительно пересинхронизация инициируется по `EVENT_OBJECT_CREATE`/`DESTROY` на `Shell_TrayWnd` (пропуская собственные пробы `AuraBar`), при `TaskbarCreated`, `WM_DISPLAYCHANGE`, `WM_POWERBROADCAST`, а также при открытии/закрытии `^`.
  - Все триггеры отправляют `WM_APP_TRAY_EVENT(TRAY_EVENT_PINNED_CHANGED)` на UI-поток координатора и схлопываются Win32-таймером дебаунса (`TIMER_PINNED_TRAY_DEBOUNCE = 280 мс`); перерасчёт ширины правого сегмента (`sync_windows`) выполняется только при изменении количества значков, а при обновлении текста/битмапа перерисовывается только снапшот правого сегмента.
- **Интеграция с `overflow_mode = "native"` и `"grid"`:**
  - В режиме `"native"` закреплённые значки отображаются на правом сегменте рядом с `^`, а `^` открывает нативное окно `TopLevelWindowForOverflowXamlIsland`.
  - В режиме `"grid"` при `show_pinned_icons = true` (и наличии хотя бы одного правого сегмента с закреплёнными значками) первые `max_pinned_icons` `MainTray`-значков не дублируются в сетке `^` (`select_main_tray_items_for_overflow_grid`), тогда как `MainTray`-значки сверх `max_pinned_icons` попадают в сетку `^`, чтобы ни один значок не потерялся. При `show_pinned_icons = false` сетка объединяет и `Overflow`, и `MainTray`.
- **Интерактивность и `uiAccess` (`ZBID_UIACCESS`):**
  - **Hover (~450 мс):** показывает `AuraBarTooltipWindow` с полным многострочным `Name` из UIA.
  - **ЛКМ:** сначала пробует UIA `Invoke` / `DoDefaultAction` (с fallback-поиском в `Shell_TrayWnd`), при отказе выполняет чистый атомарный проброс ЛКМ (`LWA_ALPHA = 1` на `Shell_TrayWnd`, временный `WS_EX_TRANSPARENT` + `HWND_NOTOPMOST` на правом сегменте, `WindowFromPoint`, `SendInput(LEFTDOWN/LEFTUP)`, мгновенное восстановление курсора, click-through и `alpha = 0`).
  - **ПКМ:** запускает отлаженный 3-фазный `MainTray` RMB-диспатч в `Shell_TrayWnd` и временную сессию `PinnedContextMenuSession` (`PinnedMenuMonitor` + условный watchdog `120 мс`, активные только пока открыто меню): удерживает панель видимой через `LockChanged(true)`, временно опускает сегменты в `HWND_NOTOPMOST` (чтобы `ZBID_UIACCESS` не перекрывал сторонние меню вроде `360 Total Security`), выполняет отложенную уборку `alpha = 0` + `dismiss_explorer_tooltips`, а после закрытия меню снимает хук, выключает watchdog, вызывает `LockChanged(false)` и возвращает `HWND_TOPMOST`.
  - В контекстном меню ПКМ по `^` и пустой области правого сегмента доступен пункт **«Значки области уведомлений»** (`ms-settings:taskbar`).

---

## 5. План реализации по этапам

- **Этап 1 (Фундамент и Безопасность) — завершён:** структура проекта, `config.toml` + Win32 watcher, failsafe скрытия/восстановления штатной панели (panic hook, Ctrl+C, `WM_QUERYENDSESSION`/`WM_ENDSESSION`, `Ctrl+Alt+Shift+Backspace`, `--restore`, `Drop`), мультимониторность и Per-Monitor DPI v2, раскладка и базовые сегментированные HWND-окна с DWM Acrylic / SWCA fallback и нативным скруглением Win11.
- **Этап 2 (Ядро панели задач, Анти-мерцание, Fluent-меню, Jump Lists и Task View) — завершён:** `SetWinEventHook`, фильтрация окон (`WS_VISIBLE`, `WS_EX_TOOLWINDOW`, `DWMWA_CLOAKED`), извлечение и кэш иконок (WIC -> premultiplied BGRA -> `ID2D1Bitmap`), Direct2D-рендер центрального сегмента (системные кнопки, закреплённые + открытые окна, режим «Объединять при переполнении»), собственное Fluent-меню ПКМ на Direct2D + DWM Acrylic с user-space Jump Lists, полная реализация `ShynessStateMachine` с полноширинной keep-alive зоной без осцилляции, детекцией Task View (`Win+Tab`) и опциональной сборкой `--features uiaccess` (`ZBID_UIACCESS`); покрыто 49 unit-тестами.
- **Этап 3 (Правый системный сегмент) — завершён:** секция `[tray]` с hot-reload и обратной совместимостью; часы/дата с выровненным по границе минуты/секунды таймером (`WM_TIMECHANGE` / `WM_POWERBROADCAST`); CoreAudio-громкость (`IAudioEndpointVolumeCallback` + `IMMNotificationClient`, переподключение устройства, колесо мыши с авто-снятием mute, средний клик); сеть (`INetworkListManagerEvents` через `IConnectionPoint`, ранжирование физических адаптеров над VPN/Hyper-V через `GetIfEntry2`, сигнал Wi-Fi через `wlanapi`); раскладка клавиатуры с учётом UWP `CoreWindow` и условным таймером `300 мс` (выключается при скрытой панели для 0% CPU); гибридный UIA-мост кнопки `^` (Вариант А с авто-fallback на Вариант Б); тёмный Direct2D-рендер правого сегмента, Fluent-меню ПКМ, Fluent-подсказки; интеграция `QuickSettings` (`Win+A`, включая `ShellHost.exe` / `ControlCenterWindow` на Win11 24H2/25H2 и `ShellExperienceHost.exe` на 22H2/23H2), `NotificationCenter` (`Win+N`) и `TrayOverflow` в `ActiveShellOverlay`.
- **Этап 4 (Меню «Пуск» и Настройки) — в планах:** двухколоночное меню «Пуск» (`.lnk` + UWP, поиск, правая колонка, питание), легковесное окно настроек (выгрузка UI-ресурсов при закрытии) и автозапуск через `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
