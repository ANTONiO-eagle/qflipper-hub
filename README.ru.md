# qFlipper Hub — кандидат для аппаратных испытаний v0.9.0-rc.1

Независимый community-проект для управления собственным Flipper Zero с Linux ARM64; целевая платформа — Flipper One (Rockchip RK3576). Не официальный релиз Flipper Devices, qFlipper, FlipCTL или Unleashed. [English](README.md)

**Статус:** кандидат для установки и неразрушающих аппаратных испытаний. Требуются испытания встроенной панели и физических кнопок, USB/BLE, обновления и восстановления на действительном оборудовании. Не использовать как проверенную утилиту прошивки.

- Восемь крейтов: ядро, транспорт, RPC, GitHub, менеджеры, FlipCTL UI, daemon и CLI. Без зависимости от X11/Wayland и десктопного интерфейса.
- Приложения и файлы: UI открывает фактические каталоги `/ext/apps`, `/ext`, `/int` по запросу, включая пользовательские папки. Фиксированного списка категорий нет. Часть операций доступна через типизированный CLI, не через формы встроенного UI.
- Прошивки: метаданные Official, Unleashed и произвольных репозиториев GitHub; контроль SHA-256, предварительный бэкап и локальная история архивов. Откат — запрос установки ранее сохранённого архива, а не гарантия восстановления.
- Диагностика: состояние, задержка, ограниченная история операций, диагностические RPC, зеркалирование, PNG и FREC v1. Back отделён от нижней Esc (в актуальном upstream событие KEY_Z; KEY_X — View). Проверена программная схема, не доставка физических нажатий. До прошивки требуется закрепить идентификатор Zero через `--usb-serial`.
- Локальный Unix-сокет ограничен владельцем или доверенной группой операторов. Критические операции требуют подтверждения; при исполнении проверяется сохранённая ревизия подключения; реальные переподключения не испытаны. Автономного агента и неограниченной RPC-консоли нет.

## Сборка

На Debian/Ubuntu с Rustup установите `build-essential pkg-config protobuf-compiler gcc-aarch64-linux-gnu libc6-dev-arm64-cross`, затем:

```sh
rustup target add aarch64-unknown-linux-gnu
bash scripts/fetch_proto.sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --locked --workspace
bash scripts/smoke.sh target/debug
cargo build --locked --release --target aarch64-unknown-linux-gnu
bash scripts/package.sh aarch64-unknown-linux-gnu
```

Пакет включает оба бинарника, контрольные суммы и файлы установки. `MemoryHigh=512M` — настройка systemd, а не замер потребления. По умолчанию сервис запускается без экрана. `--panel` автоматически находит драйвер и физические кнопки Flipper One; `--panel-check` проверяет доступность без захвата экрана; `--offline` исключает подключения к Zero. Перед запуском выполните [пошаговую матрицу аппаратных испытаний](docs/HARDWARE-ACCEPTANCE.md). CI запускает упакованные ARM64-бинарники под QEMU user-mode; это не эмуляция панели, USB/BLE или SPI. Для панели нужны DRM/KMS 256×144, evdev, отдельные коды Back и Esc (14 и 44 по актуальному upstream) и корректные права; необходимо исключить конфликт с официальным сервисом панели. `qflipper-hub --render-demo menu.pgm` сохраняет программный предпросмотр без подключения к железу.

## Лицензии

Оригинальный код — GPL-3.0-or-later OR MIT. Схемы Protobuf — по лицензии [upstream](https://github.com/flipperdevices/flipperzero-protobuf). См. `LICENSE` и `LICENSE-MIT`.
