# Архитектура проекта AuraBar

**AuraBar** — легковесная нативная замена панели задач и меню «Пуск» для Windows 11 на Rust, работающая строго как отдельный пользовательский процесс через документированные Win32 / DWM / Direct2D / DirectWrite / COM / Shell / UIA API.

---

## 1. Ключевые ограничения и гарантии надёжности

1. **Никакого DLL-инжекта, патчинга памяти или хуков внутрь `explorer.exe`.** Все операции с оболочкой, окнами и системными панелями выполняются извне.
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
   - Строго event-driven архитектура: Win32 message loop (`GetMessageW`) + `SetWinEventHook` (Этап 2) + Win32 `FindFirstChangeNotificationW` в отдельном блокирующемся потоке + таймеры только на время анимаций.
   - Цель: `< 20 МБ` RAM, `~0%` CPU в простое.

---

## 2. Список крейтов

### Активные зависимости (Этап 1)

| Крейт | Версия | Назначение |
| --- | --- | --- |
| `windows` | `0.62` | Официальные привязки Win32, DWM, Direct2D, DirectWrite, HiDPI, Shell, Power, Console, FileSystem |
| `serde` | `1` (`derive`) | Сериализация/десериализация конфигурации |
| `toml` | `1` | Формат `%APPDATA%\AuraBar\config.toml` |
| `thiserror` | `2` | Типизированные ошибки |
| `tracing` | `0.1` | Структурированное логирование |
| `tracing-subscriber` | `0.3` (`env-filter`) | Вывод логов с фильтрацией по `RUST_LOG` |

> **Осознанные исключения:** `tokio`, `notify`, `ctrlc`, `clap`, `winit` и WebView2 не добавляются. Горячая перезагрузка конфига реализована через нативный Win32 `FindFirstChangeNotificationW` + `CreateEventW`, `Ctrl+C` — через `SetConsoleCtrlHandler`, CLI-парсер — стандартными средствами `std::env::args_os`.

### Планируемые дополнительные feature-флаги `windows` (Этапы 2–4)

- **Этап 2 (Ядро панели задач и Intelli-Hide):** `Win32_Graphics_Imaging` (WIC для конвертации `HICON` -> `ID2D1Bitmap`), `Win32_UI_Accessibility` (хуки доступности при необходимости).
- **Этап 3 (Правый системный сегмент):** `Win32_Media_Audio`, `Win32_Media_Audio_Endpoints` (CoreAudio `IAudioEndpointVolume`), `Win32_Networking_NetworkListManager` (статус сети Ethernet / Wi-Fi / Offline), `Win32_UI_Accessibility` (UI Automation мост к скрытым иконкам трея).
- **Этап 4 (Меню «Пуск» и настройки):** `Win32_UI_Shell_Common`, `Win32_System_Registry` (автозапуск `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`), `Win32_System_Shutdown` (действия питания).

---

## 3. Структура модулей

```text
AuraBar/
├── Cargo.toml
├── docs/
│   └── ARCHITECTURE.md
└── src/
    ├── lib.rs                  # Экспорт всех модулей
    ├── main.rs                 # Точка входа, CLI (--check-env, --restore, --no-hide-native, --config), RAII-цепочка
    ├── app.rs                  # AppCoordinator: скрытое top-level окно, message loop, broadcast-сообщения, hot-reload
    ├── config/
    │   ├── mod.rs              # AuraConfig, ColorRgba, SizePreset, валидация, %APPDATA%\AuraBar\config.toml
    │   └── watcher.rs          # Нативный Win32 watcher (FindFirstChangeNotificationW + debounce 150мс)
    ├── win32/
    │   ├── mod.rs              # Общие WM_APP_* константы и UTF-16 утилиты
    │   ├── dpi.rs              # Per-Monitor DPI v2 и пересчёт DIP <-> PX
    │   ├── single_instance.rs  # Named mutex Local\AuraBar_SingleInstance_Mutex
    │   ├── monitor.rs          # EnumDisplayMonitors, MONITORINFOEXW, DPI и частота обновления
    │   ├── dwm.rs              # DWM Acrylic / Mica / Solid / SWCA Acrylic fallback, DWMWCP_ROUND, border color
    │   └── failsafe.rs         # Скрытие/восстановление Shell_TrayWnd + Secondary, panic hook, Ctrl+C, emergency hotkey
    ├── render/
    │   ├── mod.rs              # RenderContext (общие ID2D1Factory + IDWriteFactory)
    │   └── surface.rs          # SegmentSurface (ID2D1HwndRenderTarget, Premultiplied BGRA, recreate target)
    ├── taskbar/
    │   ├── mod.rs              # TaskbarManager и MonitorTaskbar (управление сегментами по мониторам)
    │   ├── layout.rs           # Чистая детерминированная функция вычисления RectPx без перекрытий
    │   └── segment.rs          # SegmentWindow (WS_POPUP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE)
    ├── shyness/
    │   └── mod.rs              # Контракт ShynessStateMachine (Этап 2: FSM, occlusion, 2px trigger, animator)
    ├── tray/
    │   └── mod.rs              # Заготовка Этапа 3 (часы, раскладка, CoreAudio, сеть, UIA overflow-трей)
    ├── start_menu/
    │   └── mod.rs              # Заготовка Этапа 4 (двухколоночное меню «Пуск», .lnk/UWP, питание)
    └── settings_ui/
        └── mod.rs              # Заготовка Этапа 4 (нативное окно настроек и автозапуск)
```

---

## 4. Диаграмма состояний `ShynessStateMachine` (Динамическая стеснительность)

Конечный автомат работает независимо **для каждого монитора** и является чистой детерминированной логикой (без прямых Win32 вызовов), что позволяет покрыть все переходы и анти-мерцающие сценарии unit-тестами.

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
  - `EdgeTriggerEnter` / `EdgeTriggerLeave` — вход/выход курсора в невидимое 2px окно-триггер у нижнего края монитора.
  - `SegmentPointerEnter` / `SegmentPointerLeave` — вход/выход курсора в любой сегмент данного монитора.
  - `LockChanged(bool)` — жёсткая блокировка скрытия (открыто меню «Пуск», контекстное меню, системный flyout).
  - `TimerTick` — срабатывание таймера гистерезиса (`show_delay_ms = 120`, `hide_delay_ms = 350`) или шага анимации.
  - `DisplayOrPowerReset` — `WM_DISPLAYCHANGE`, `WM_DPICHANGED`, выход из сна (`WM_POWERBROADCAST`).
- **Анимация скольжения:** `ease_out_cubic(t) = 1 - (1 - t)^3`, длительность `150–180 мс` (по умолчанию `160 мс`), шаг таймера согласован с `monitor.refresh_hz`.

### 5 инвариантов защиты от мерцания (Anti-Flicker)

1. **Окно-триггер 2px активно только в состоянии `Hidden`.** В остальных состояниях оно скрыто/отключено и не конкурирует с сегментами за события мыши.
2. **Жёсткая блокировка скрытия.** Пока `locked == true` или курсор находится внутри любого сегмента монитора, переход `Visible -> Hiding` невозможен и таймер скрытия отменяется.
3. **Прерываемая анимация с сохранением прогресса `t`.** Разворот `Hiding <-> Showing` продолжает движение от текущего смещения `progress ∈ [0, 1]`, без телепортации и рывков.
4. **Независимые FSM на каждом мониторе.** Полноэкранное окно на втором мониторе не скрывает панель на основном мониторе.
5. **Фильтрация шумовых окон.** При расчёте перекрытия игнорируются `Progman`, `WorkerW`, всплывающие подсказки (`tooltips_class32`), `DWMWA_CLOAKED`-окна, прозрачные служебные оверлеи и окна самой `AuraBar`.

---

## 5. План реализации по этапам

- **Этап 1 (Фундамент и Безопасность) — текущий:** структура проекта, `config.toml` + Win32 watcher, failsafe скрытия/восстановления штатной панели (panic hook, Ctrl+C, `WM_QUERYENDSESSION`/`WM_ENDSESSION`, `Ctrl+Alt+Shift+Backspace`, `Drop`), мультимониторность и DPI, раскладка и базовые сегментированные HWND-окна с DWM Acrylic / SWCA fallback и нативным скруглением Win11.
- **Этап 2 (Ядро панели задач и Анти-мерцание):** `SetWinEventHook`, фильтрация окон (`WS_VISIBLE`, `WS_EX_TOOLWINDOW`, `DWMWA_CLOAKED`), извлечение и кэш иконок (WIC -> `ID2D1Bitmap`), Direct2D-рендер центрального сегмента (закреплённые + открытые окна, режим «Объединять при переполнении»), клики/ПКМ-меню, полная реализация и unit-тесты `ShynessStateMachine`.
- **Этап 3 (Правый системный сегмент):** часы/дата, раскладка клавиатуры (`GetKeyboardLayout`), громкость через CoreAudio (`IAudioEndpointVolume` + колесо мыши + mute), индикатор сети, вызов `Win+A` / `Win+N`, UIA-мост к скрытым иконкам трея.
- **Этап 4 (Меню «Пуск» и Настройки):** двухколоночное меню «Пуск» (`.lnk` + UWP, поиск, правая колонка, питание), легковесное окно настроек (выгрузка UI-ресурсов при закрытии) и автозапуск через `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
