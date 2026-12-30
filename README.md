<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-horizontal-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-horizontal-light.svg">
    <img alt="AuraBar" src="assets/logo-horizontal-dark.svg" height="56">
  </picture>
</p>

<p align="center">
  <strong>Нативная плавающая сегментированная панель задач и меню «Пуск» для Windows 11 на Rust</strong>
</p>

**AuraBar** — легковесная нативная замена панели задач и меню «Пуск» для Windows 11 на Rust (Win32 / DWM Acrylic / Direct2D / DirectWrite / WIC / COM / Shell / TSF), работающая строго в user-space без DLL-инжекта и хуков внутрь `explorer.exe`.

## Статус и возможности

- **Релиз `0.3.0` (Этапы 1–3, Стабилизация А, Нативный трей Б, Этап 4B, Системный мониторинг и Полировка + Темы) — завершены:**
  - **Фундамент и безопасность:** мультимониторность (включая отрицательные координаты `DISPLAY2` и режим «Окна на мониторах»: `На этом` / `На всех`), Per-Monitor DPI v2, плавающие сегменты с DWM Acrylic / Mica / SWCA (`0/4/8 px`) и попиксельно-сглаженным `Solid` (`UpdateLayeredWindow`, `0..=24 px`), динамический `rcWork` при выключенном автоскрытии, защита полноэкранных игр и многоуровневый failsafe-возврат штатной панели Windows.
  - **Раздельные темы и «Как в Windows» (`0.3.0`):** настраиваемые независимые палитры `[appearance.dark]` и `[appearance.light]` (`background_color`, `accent_color`, `border_color`, `opacity`) и режим `[appearance].theme_mode` (`dark` / `light` / `system`) с мгновенным откликом на смену темы Windows (`WM_SETTINGCHANGE("ImmersiveColorSet")`) на всех сегментах, во всплывающих меню, трее `^`, тултипах, карточке мониторинга и окне настроек.
  - **Левый сегмент системного мониторинга (`0.2.0`):** user-space телеметрия без драйверов ядра и WMI — ЦП, ОЗУ/Commit, GPU (`nvml.dll` + `DXGI` fallback для AMD/Intel) и сеть в стилях «В строку» (`[CPU 24%] [GPU 41% · 58°] [RAM 52%]`), «В две строки» и «С полосками» с табличными цифрами (`tnum`), anti-jitter защитой ширины и 0% CPU при скрытой панели и в полноэкранных играх.
  - **Раскрываемая Fluent-карточка мониторинга и °C ЦП (`0.2.0`):** по ЛКМ на левом сегменте открывается `AuraBarMonitorFlyout` с 60-секундными Direct2D-графиками, сеткой логических ядер ЦП, деталями GPU/VRAM/ОЗУ/сети, топ-5 процессов по ЦП/ОЗУ и кнопками `Диспетчер` / `Ресурсы` / `⚙`; поддерживается безопасное read-only чтение температуры ЦП из Shared Memory (`HWiNFO64`, `MSI Afterburner`, `RTSS`).
  - **Центральный сегмент и Intelli-Hide:** отслеживание окон через `SetWinEventHook`, WIC-кэш иконок, объединение при переполнении, Fluent-меню ПКМ с user-space Jump Lists, анти-мерцающий `ShynessStateMachine` с полноширинной keep-alive зоной, поддержка `Task View` (`Win+Tab`, слой `ZBID_UIACCESS`), `Start` (`IAppVisibility`) и `Search` (`Win+S`) с единым позиционированием над панелью по `DWMWA_EXTENDED_FRAME_BOUNDS`, `QuickSettings` (`Win+A`) и `NotificationCenter` (`Win+N`).
  - **Нативный трей (`WM_COPYDATA`):** user-space прокси `Shell_TrayWnd` (`TrayIconHost`) с поддержкой `NIS_HIDDEN`, `NIF_GUID`, сохранением кэша иконок и очисткой мёртвых значков (`prune_dead_icons`), прямым `PostMessageW`-диспатчем кликов, мгновенным Fluent-окном `^` в режимах «Сетка» (`grid`) и «Список» (`list`) с фиксацией активной кнопки `^`, закреплёнными иконками (событийная синхронизация с `NotifyIconSettings`, 0% CPU в простое) и минимальным изолированным UIA-fallback (`Opera`/`NVIDIA`, `callback_message == 0`).
  - **Системные виджеты и раскладка:** часы/дата, CoreAudio-громкость (колесо мыши, mute), сеть (`Ethernet` / `Wi-Fi` / `Offline`), Fluent-меню переключения раскладки клавиатуры через COM TSF (`ITfInputProcessorProfileMgr`) по клику на `РУС`/`ENG` без подгрузки фантомных раскладок, пробуждение панели по `Win+Space` и защищённые Fluent-подсказки.
  - **Окно настроек, автозапуск и тихий релиз:** нативное Fluent-окно «Настройки AuraBar» (Win32 + Direct2D + DirectWrite, **6 разделов** включая раздельное редактирование палитр тёмной/светлой темы и раздел «Мониторинг» с перестановкой порядка блоков и диагностикой датчиков, live-применение, полная выгрузка ресурсов при закрытии), автозапуск через `HKCU\...\Run` (`--autostart <status|on|off>` и переключатель в UI), тихая release-сборка без консоли с логом `%APPDATA%\AuraBar\aurabar.log` (ротация `2 MiB`) и преднастройки `[start_menu]`.
- **Этап 4A — следующий:** фирменное двухколоночное меню «Пуск» (`.lnk` + UWP, поиск, правая колонка и питание).

Документация проекта:
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — подробная архитектура, список зависимостей/feature-флагов, структура модулей и диаграмма состояний.
- [AGENTS.md](AGENTS.md) — справочник-инструкция и критические Win32-инварианты для ИИ-агентов.
- [CHANGELOG.md](CHANGELOG.md) — хронология завершённых этапов.

---

## Установка на любой ПК (из GitHub Releases)

Готовые сборки для **Windows 11 (x64)** публикуются на странице [GitHub Releases](https://github.com/AlexVoin04/AuraBar/releases) — Rust и исходники не требуются:

- **`AuraBar-<версия>-windows-x64-setup.exe`** *(рекомендуется)* — установщик Inno Setup: устанавливает программу в `C:\Program Files\AuraBar`, автоматически создаёт локальный сертификат `CN=AuraBar Local UIAccess`, подписывает `aurabar.exe`, создаёт ярлыки в меню «Пуск» и при желании добавляет автозапуск. Обеспечивает полноценный режим **`UIAccess` (`ZBID_UIACCESS`)**, благодаря которому панель остаётся поверх «Представления задач» (`Win+Tab`). При удалении через «Установленные приложения» штатная панель Windows возвращается автоматически, а локальный сертификат удаляется.
- **`AuraBar-<версия>-windows-x64-portable.zip`** — портативный архив без установки и прав администратора. Работает в стандартном слое **`ZBID_DESKTOP`** (`Win+Tab` перекрывает панель).
- **`SHA256SUMS.txt`** — контрольные суммы SHA-256 для проверки целостности скачанных файлов (`Get-FileHash <файл> -Algorithm SHA256`).

> **Предупреждение Windows Defender SmartScreen:** релизные сборки не подписаны платным коммерческим сертификатом, поэтому Windows может показать окно SmartScreen. Нажмите **«Подробнее»** → **«Выполнить в любом случае»**, предварительно при желании сверив хэш файла с `SHA256SUMS.txt`.

---

## Сборка, CLI-флаги и запуск в режиме разработки

Требуется Rust (`rust-version = 1.85+`) с тулчейном `x86_64-pc-windows-msvc` под Windows 11.

```powershell
# Проверка окружения без скрытия штатной панели (DPI, мониторы, конфиг, D2D/DWrite/WIC, UIAccess)
cargo run --target x86_64-pc-windows-msvc -- --check-env

# Диагностический снимок иконок через временный TrayIconHost с возвратом Explorer
cargo run --target x86_64-pc-windows-msvc -- --dump-tray-host

# Безопасный debug-запуск без скрытия штатной панели Windows
cargo run --target x86_64-pc-windows-msvc -- --no-hide-native

# Обычный debug-запуск (скрывает штатную панель и восстанавливает её при выходе)
cargo run --target x86_64-pc-windows-msvc

# Запуск с альтернативным файлом конфигурации
cargo run --target x86_64-pc-windows-msvc -- --config C:\path\to\config.toml

# Включение подробных логов
$env:RUST_LOG = "aurabar=debug"
cargo run --target x86_64-pc-windows-msvc -- --no-hide-native

# Запуск unit-тестов
cargo test --target x86_64-pc-windows-msvc
```

### Справка по CLI-флагам

| Флаг | Назначение |
| --- | --- |
| `--check-env` | Read-only диагностика окружения (DPI, мониторы, конфиг, датчики мониторинга GPU/SHM, D2D/DWrite/WIC, статус `UIAccess`) |
| `--dump-tray-host` | Запуск временного `TrayIconHost`, однократная рассылка `TaskbarCreated`, дамп иконок и возврат в `explorer.exe` |
| `--restore` | Принудительное восстановление штатной панели задач Windows (`Shell_TrayWnd` / `Secondary`) и выход |
| `--autostart <status\|on\|off>` | Просмотр, включение или отключение автозапуска Windows (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AuraBar`) |
| `--no-hide-native` | Запуск `AuraBar` без скрытия штатной панели Windows (режим разработки) |
| `--config <PATH>` | Использование указанного `config.toml` вместо `%APPDATA%\AuraBar\config.toml` |
| `-h`, `--help` | Вывод справки по аргументам |

---

## Установка и запуск с `UIAccess` (поверх `Win+Tab` / Task View)

Обычная сборка работает в слое `ZBID_DESKTOP`, поэтому системный экран «Представление задач» (`Win+Tab`) перекрывает панель. Чтобы Windows 11 поместила окна `AuraBar` в слой `ZBID_UIACCESS` поверх Task View, используется опциональная фича `--features uiaccess` (`resources/aurabar.uiaccess.manifest`), локальная подпись кода и установка в `C:\Program Files\AuraBar`.

### Установка

Откройте PowerShell **от имени Администратора** и выполните:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\install-uiaccess.ps1
```

Скрипт соберёт release-бинарник с `--features uiaccess`, создаст (или переиспользует) локальный самоподписанный сертификат `CN=AuraBar Local UIAccess`, добавит его в `LocalMachine\Root` и `LocalMachine\TrustedPublisher`, скопирует бинарник в `C:\Program Files\AuraBar\aurabar.exe` и подпишет его встроенными средствами Windows PowerShell (Windows SDK / `signtool.exe` не требуются).

### Запуск установленного `aurabar.exe`

Запускайте установленную версию из **обычной** (не администраторской) сессии пользователя через `Start-Process`, диалог `Win+R` или Проводник:

```powershell
Start-Process "C:\Program Files\AuraBar\aurabar.exe"
```

> **Важно:** не запускайте `C:\Program Files\AuraBar\aurabar.exe` из обычного терминала через оператор `&` (`& "C:\Program Files\AuraBar\aurabar.exe"`). Прямой вызов через `CreateProcess` отклоняет манифест с `uiAccess="true"` с ошибкой повышения прав (`740` / `ERROR_ELEVATION_REQUIRED`), тогда как `Start-Process` (и `Win+R` / Проводник) использует `ShellExecute`, и Windows выдаёт процессу токен `UIAccess` автоматически и без окна UAC.
>
> Для проверки окружения с выводом в консоль удобно использовать обычную debug-сборку (`cargo run --target x86_64-pc-windows-msvc -- --check-env`), а для установленного UIAccess-бинарника (собранного в release с `windows_subsystem = "windows"`) передавать флаг через `Start-Process "C:\Program Files\AuraBar\aurabar.exe" -ArgumentList '--check-env'`.

### Удаление бинарника и локального сертификата

В PowerShell **от имени Администратора**:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\install-uiaccess.ps1 -Uninstall
```

Команда аккуратно остановит `aurabar.exe` (при необходимости восстановит штатную панель), удалит каталог `C:\Program Files\AuraBar` и очистит сертификат `CN=AuraBar Local UIAccess` из хранилищ `LocalMachine\My`, `LocalMachine\TrustedPublisher` и `LocalMachine\Root`.

---

## Безопасность, восстановление и конфигурация

- **Аварийный выход с мгновенным возвратом штатной панели Windows:**
  `Ctrl + Alt + Shift + Backspace`
- **Принудительное восстановление штатной панели** (если процесс был снят жёстко через Диспетчер задач / `TerminateProcess`):
  ```powershell
  aurabar.exe --restore
  ```
- **Файл конфигурации:** `%APPDATA%\AuraBar\config.toml` (создаётся автоматически при первом запуске; поддерживается передача альтернативного пути через `--config <PATH>` и редактирование через «Настройки AuraBar» в меню ПКМ).
- **Лог release-сборки:** `%APPDATA%\AuraBar\aurabar.log` (автоматическая ротация при превышении `2 MiB` в `aurabar.log.old`; открывается из раздела «Система» окна настроек).
- **Hot-reload:** изменения в `config.toml` применяются на лету (через нативный Win32 `FindFirstChangeNotificationW` с debounce 150 мс) без перезапуска приложения.

---

## Как выпустить новый релиз (для мейнтейнера)

Релиз собирается автоматически в GitHub Actions (`.github/workflows/release.yml`) при пуше тега `v*`:

1. Обновите `version` в `Cargo.toml` (и при необходимости `CHANGELOG.md`) и закоммитьте изменения в `main`.
2. Создайте аннотированный или легковесный тег и отправьте ветку с тегами:
   ```powershell
   git tag v0.3.0
   git push origin main --tags
   ```
3. Workflow проверит совпадение версии тега с `Cargo.toml`, прогонит тесты, соберёт `setup.exe` (`UIAccess`), `portable.zip`, `SHA256SUMS.txt`, сгенерирует русские release notes и опубликует GitHub Release (теги с суффиксом вроде `v0.3.0-beta.1` автоматически помечаются как pre-release).
4. Для тестовой прогонки без публикации релиза запустите workflow **Release** вручную через `Actions → Release → Run workflow` (`workflow_dispatch`) — готовые файлы и `release-notes.md` будут загружены как build artifacts.
