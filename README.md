# unlocker-for-ai-ide

Самостоятельный сетевой аналог AI Unlocker для Google Antigravity на Rust. Поддерживает HTTP CONNECT, SOCKS5, прямое подключение и резервирование маршрутов. Доступны графическое окно для Windows и CLI для Linux.

Работает без AI Unlocker, подписки, оплаты и локальных моделей.

## Возможности

- **Типы маршрутов (до 8):** `direct`, HTTP CONNECT (`host:port`, `user:pass@host:port`, `http://user:pass@host:port`) и SOCKS5 (`socks5://host:port`, `socks5://user:pass@host:port` по RFC 1928/1929) с маскировкой паролей в логах (`***@host:port`).
- **Маски доменов и прямой пропуск:** `hosts` поддерживает маски вида `*.googleapis.com`, `*.openai.com`, `*.anthropic.com`, `*.googleusercontent.com`. Домены вне `hosts` (плагины, `npm`, `mcp.*`) пропускаются напрямую (`DIRECT`) без `403` даже при выключенном системном прокси.
- **Профили клиентов:** `Antigravity App`, `Antigravity IDE`, `VS Code`, `Cursor`, `Windsurf`, `Codex CLI`, `Claude Code` и `Claude Desktop` (в Linux клиент задаётся флагом `--client`).
- **Быстрое переключение:** после ошибки или тайм-аута маршрут временно пропускается на 30 секунд; если недоступны все, пробуются снова по порядку.
- **Диагностика и обслуживание:** `check` (DNS + каждый маршрут отдельно с HTTP-кодом, задержкой в мс и внешним IP через `api.ipify.org`), `flush-dns`, `check-update` и автозапуск Windows.
- **Окно (`antigravity-route-ui.exe`):** динамический список до 8 маршрутов (`+ Добавить`, `↑`/`↓`, `×`, `Скрыть/Показать`), цветные бейджи типа, сохранение `client` и `system_proxy`, счётчик активных соединений и трафика, цветная моноширинная консоль журнала.
- **Обход для всех программ (Windows).** Главная кнопка «Запустить обход» (и запуск `antigravity-route.exe` без аргументов или `serve --system-proxy`) поднимает HTTP CONNECT на `127.0.0.1:53141`, временно включает системный HTTPS-прокси Windows и задаёт `HTTPS_PROXY`/`NO_PROXY`/`AGY_LLM_GATEWAY_PROXY_URL` в `HKCU\Environment` для новых процессов (если `HTTPS_PROXY` ещё не задан). Домены из `hosts` идут через настроенные маршруты, остальные — напрямую. При остановке, закрытии окна или через `restore-proxy` все настройки возвращаются из журнала `proxy-restore.json`.
- **Запуск отдельного клиента:** остаётся доступным через кнопку «Запустить …» (или `launch --client ...`). Если обход уже включён, клиент открывается через работающий прокси; закрытие клиента обход не останавливает.

Подробная схема и описание компонентов: [Архитектура.md](Архитектура.md).

## Быстрый запуск

Скачайте исполняемый файл своей системы из [релизов](https://github.com/ohneRE-L/unlocker-for-ai-ide/releases). Настройки по умолчанию встроены. Первый запуск использует маршрут `direct`.

- **Windows x64.** Запустите файл с расширением `.exe`. Настройте маршруты в окне, нажмите «Сохранить» и «Запустить обход» — обход заработает для всех программ. Для автовключения при входе выберите «При входе в Windows → Включать обход».
- **Linux x64.** Дайте скачанному файлу право на запуск. В примере файл переименован в `antigravity-route`.

  ```sh
  chmod +x ./antigravity-route
  ./antigravity-route routes
  ./antigravity-route routes direct socks5://127.0.0.1:1080
  ./antigravity-route check
  ./antigravity-route launch --client ide --backend-proxy
  ```

Второй маршрут в примере предполагает, что SOCKS5-прокси уже работает на указанном адресе. Команда `routes` без аргументов показывает текущий порядок маршрутов.

Настройки сохраняются в профиле пользователя. В Windows это `%LOCALAPPDATA%\AntigravityRoute\settings.dat`, в Linux — `${XDG_CONFIG_HOME:-$HOME/.config}/antigravity-route/settings.dat`. При первом запуске новой версии прежний файл настроек рядом с исполняемым файлом импортируется, если профиль пользователя ещё не создан.

## Сборка и тесты

```powershell
cargo test --locked --release --lib
cargo build --locked --release
```
