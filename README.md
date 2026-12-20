# unlocker-for-ai-ide

Самостоятельный сетевой аналог AI Unlocker для Google Antigravity App на Rust (Windows) — локальный HTTP CONNECT-прокси с поддержкой HTTP-прокси, SOCKS5 и `direct`, резервированием маршрутов (с паузой 30 с для недоступного узла), PAC, диагностикой каждого маршрута и графическим окном (`eframe`).

Работает без AI Unlocker, подписки, оплаты и локальных моделей.

## Возможности

- **Типы маршрутов:** `direct`, HTTP CONNECT (`host:port`, `http://user:pass@host:port` или `user:pass@host:port` с `Proxy-Authorization: Basic` и маскировкой пароля в логах) и SOCKS5 без авторизации (`socks5://host:port`).
- **Быстрое переключение:** после ошибки или тайм-аута маршрут временно пропускается на 30 секунд; если недоступны все, пробуются снова по порядку.
- **Диагностика (`check`):** проверяет системный DNS и отдельно каждый настроенный маршрут (HTTP-статус и задержка в мс).
- **Окно (`antigravity-route-ui.exe`):** настройка основного и резервного маршрутов, сохранение в `routes.json`, раскрывающийся блок «Дополнительные настройки» (`timeout_seconds`, `check_host`, путь к `Antigravity.exe`, список `hosts`), кнопка очистки и копирования журнала, тест отказа и восстановление системного прокси Windows.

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
