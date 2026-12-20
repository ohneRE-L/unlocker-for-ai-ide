# unlocker-for-ai-ide

Самостоятельный сетевой аналог AI Unlocker для Google Antigravity App на Rust (Windows) — локальный HTTP CONNECT-прокси с поддержкой HTTP-прокси, SOCKS5 и `direct`, резервированием маршрутов (с паузой 30 с для недоступного узла), PAC, диагностикой каждого маршрута и графическим окном (`eframe`).

Работает без AI Unlocker, подписки, оплаты и локальных моделей.

## Возможности

- **Типы маршрутов (до 8 в окне и `routes.json`):** `direct`, HTTP CONNECT (`host:port`, `user:pass@host:port`, `http://user:pass@host:port`) и SOCKS5 (`socks5://host:port`, `socks5://user:pass@host:port` по RFC 1928/1929) с маскировкой паролей в логах (`***@host:port`).
- **Профили клиентов:** `Antigravity App`, `Antigravity IDE`, `VS Code`, `Cursor`, `Windsurf`, `Codex CLI`, `Claude Code` и `Claude Desktop` (автопоиск под Windows, macOS и Linux, флаг `--client app|ide|vscode|cursor|windsurf|codex|claude|claude-desktop`).
- **Быстрое переключение:** после ошибки или тайм-аута маршрут временно пропускается на 30 секунд; если недоступны все, пробуются снова по порядку.
- **Диагностика и обслуживание:** `check` (DNS + каждый маршрут отдельно с HTTP-кодом и мс), `flush-dns` (`ipconfig /flushdns`), `check-update` (релизы GitHub) и автозапуск Windows (`HKCU\...\Run`).
- **Окно (`antigravity-route-ui.exe`):** динамический список до 8 маршрутов (`+ Добавить`, `↑`/`↓`, `×`, `Скрыть/Показать`), цветные бейджи типа, выбор клиента, автозапуск, сохранение в `routes.json`, цветная моноширинная консоль журнала.

Подробная схема и описание компонентов: [Архитектура.md](Архитектура.md).

## Быстрый запуск

Поместите `antigravity-route.exe`, `antigravity-route-ui.exe` и `routes.json` в одну папку:

- **Окно:** запустите `antigravity-route-ui.exe`.
- **CLI:**
  ```powershell
  .\antigravity-route.exe check
  .\antigravity-route.exe launch --backend-proxy
  .\antigravity-route.exe launch --system-proxy
  .\antigravity-route.exe launch --demo --system-proxy
  .\antigravity-route.exe restore-proxy
  ```

## Сборка и тесты

```powershell
cargo test --locked --release --lib
cargo build --locked --release
```
