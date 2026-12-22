# AuraBar

**AuraBar** — легковесная нативная замена панели задач и меню «Пуск» для Windows 11 на Rust (Win32 / DWM Acrylic / Direct2D / DirectWrite / WIC / COM / Shell), работающая строго в user-space без DLL-инжекта и хуков внутрь `explorer.exe`.

## Статус проекта

- **Этапы 1–2 — готовы:** фундамент и failsafe-восстановление штатной панели, мультимониторность и Per-Monitor DPI v2, плавающие сегменты с DWM Acrylic, отслеживание окон через `SetWinEventHook`, WIC-кэш иконок, центральный сегмент с объединением при переполнении, нативное Fluent-меню ПКМ с user-space Jump Lists, анти-мерцающий Intelli-Hide (`ShynessStateMachine` с полноширинной keep-alive зоной) и поддержка экрана «Представление задач» (`Win+Tab`) через `ZBID_UIACCESS`.
- **Этапы 3–4 — в работе:** правый системный сегмент (часы, раскладка, CoreAudio громкость, сеть, UIA-трей), двухколоночное меню «Пуск», окно настроек и автозапуск.

Подробная архитектура, список крейтов/feature-флагов и диаграмма состояний: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

---

## Сборка и запуск в режиме разработки

Требуется Rust (`rust-version = 1.85+`) с тулчейном `x86_64-pc-windows-msvc` под Windows 11.

```powershell
# Проверка окружения без скрытия штатной панели (DPI, мониторы, конфиг, D2D/DWrite/WIC, UIAccess)
cargo run --target x86_64-pc-windows-msvc -- --check-env

# Безопасный debug-запуск без скрытия штатной панели Windows
cargo run --target x86_64-pc-windows-msvc -- --no-hide-native

# Обычный debug-запуск (скрывает штатную панель и восстанавливает её при выходе)
cargo run --target x86_64-pc-windows-msvc

# Включение подробных логов
$env:RUST_LOG = "aurabar=debug"
cargo run --target x86_64-pc-windows-msvc -- --no-hide-native

# Запуск unit-тестов
cargo test --target x86_64-pc-windows-msvc
```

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
- **Файл конфигурации:** `%APPDATA%\AuraBar\config.toml` (создаётся автоматически при первом запуске; поддерживается передача альтернативного пути через `--config <PATH>`).
- **Hot-reload:** изменения в `config.toml` применяются на лету (через нативный Win32 `FindFirstChangeNotificationW` с debounce 150 мс) без перезапуска приложения.
