# unlocker-for-ai-ide

Самостоятельный сетевой аналог AI Unlocker для Google Antigravity App на Rust (Windows) — локальный HTTP CONNECT-прокси с резервированием маршрутов, PAC, диагностикой DNS/HTTPS и графическим окном (`eframe`).

Работает без AI Unlocker, подписки, оплаты и локальных моделей.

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
