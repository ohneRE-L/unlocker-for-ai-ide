# unlocker-for-ai-ide

Самостоятельный сетевой аналог AI Unlocker для Google Antigravity App на Rust (Windows) — локальный HTTP CONNECT-прокси с поддержкой HTTP-прокси, SOCKS5 и `direct`, резервированием маршрутов (с паузой 30 с для недоступного узла), PAC, диагностикой каждого маршрута и графическим окном (`eframe`).

Работает без AI Unlocker, подписки, оплаты и локальных моделей.

## Возможности

- **Типы маршрутов (до 8 в окне и `routes.json`):** `direct`, HTTP CONNECT (`host:port`, `user:pass@host:port`, `http://user:pass@host:port`) и SOCKS5 (`socks5://host:port`, `socks5://user:pass@host:port` по RFC 1928/1929) с маскировкой паролей в логах (`***@host:port`).
- **Маски доменов и прямой пропуск:** `hosts` поддерживает маски вида `*.googleapis.com`, `*.openai.com`, `*.anthropic.com`, `*.googleusercontent.com`. Домены вне `hosts` (плагины, `npm`, `mcp.*`) пропускаются напрямую (`DIRECT`) без `403` даже при выключенном системном прокси.
- **Профили клиентов:** `Antigravity App`, `Antigravity IDE`, `VS Code`, `Cursor`, `Windsurf`, `Codex CLI`, `Claude Code` и `Claude Desktop` (выбор сохраняется в `routes.json`, автопоиск под Windows, macOS и Linux, флаг `--client`).
- **Быстрое переключение:** после ошибки или тайм-аута маршрут временно пропускается на 30 секунд; если недоступны все, пробуются снова по порядку.
- **Диагностика и обслуживание:** `check` (DNS + каждый маршрут отдельно с HTTP-кодом, задержкой в мс и внешним IP через `api.ipify.org`), `flush-dns`, `check-update` и автозапуск Windows.
- **Окно (`antigravity-route-ui.exe`):** динамический список до 8 маршрутов (`+ Добавить`, `↑`/`↓`, `×`, `Скрыть/Показать`), цветные бейджи типа, сохранение `client` и `system_proxy`, счётчик активных соединений и трафика, цветная моноширинная консоль журнала.
- **Фоновый прокси Windows.** Кнопка «Фоновый прокси» запускает HTTP CONNECT на `127.0.0.1:53141`. Кнопка запуска клиента использует уже работающий прокси. Его можно оставить включённым, свернув окно. Закрытие клиента не останавливает прокси, а «Остановить» и закрытие окна завершают его работу.

Подробная схема и описание компонентов: [Архитектура.md](Архитектура.md).

## Быстрый запуск

Поместите `antigravity-route.exe`, `antigravity-route-ui.exe` и `routes.json` в одну папку:

- **Окно:** запустите `antigravity-route-ui.exe`.
- **Прокси при входе в Windows.** Сохраните маршруты и выберите «При входе в Windows → Запускать прокси». При следующем входе Unlocker запустит фоновый прокси со свёрнутым окном и применит сохранённый `routes.json`. Чтобы отменить автозапуск, выберите «Выключен». Фоновый режим передаёт адрес прокси только запускаемому клиенту, сохраняя настройки DNS и системного прокси Windows.
- **CLI:**
  ```powershell
  .\antigravity-route.exe check
  .\antigravity-route.exe launch --backend-proxy
  .\antigravity-route.exe launch --system-proxy
  .\antigravity-route.exe launch --demo --system-proxy
  .\antigravity-route.exe serve --port 53141
  .\antigravity-route.exe restore-proxy
  ```

## Сборка и тесты

```powershell
cargo test --locked --release --lib
cargo build --locked --release
```
