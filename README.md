# qFlipper Hub — v0.9.0-rc.1 hardware acceptance candidate

Independent community project for managing an operator's own Flipper Zero from a Linux ARM64 host, targeting Flipper One (Rockchip RK3576). Not an official Flipper Devices, qFlipper, FlipCTL or Unleashed release. [Русский](README.ru.md)

**Status:** installation and non-destructive hardware acceptance candidate. The built-in screen and physical keys, USB/BLE on real hardware and firmware installation/recovery require hardware acceptance. Do not use this snapshot as a production firmware updater.

## Architecture

Eight workspace crates: `hub-core` (actions and validation), `hub-transport` (USB CDC, paired BLE and DFU isolation), `hub-rpc` (pinned upstream Protobuf schemas), `hub-github` (release metadata and digest checks), `hub-managers` (device management), `hub-ui-flipctl` (256×144 software renderer, DRM/KMS and evdev), `hub-daemon` (local service), `hub-cli` (local client). No X11/Wayland or desktop UI dependency. No autonomous agent or raw unrestricted RPC shell.

- Files and apps are discovered by walking actual `/ext` and `/int` directories. No fixed app category enum; custom directories are supported. The CLI exposes typed local file/app operations; not every operation has an on-panel form yet.
- Firmware: official, Unleashed and custom GitHub release metadata; verified local archives, pre-update backup and archive history. Rollback is a request to install a previously archived package, not a guarantee of recovery. Hardware validation pending.
- Diagnostics: status, latency, bounded operation event history, read-only diagnostic RPC types, screen mirroring, PNG and FREC v1 recording. Physical Back is mapped separately from X/Esc in the mirror. Device identity is pinned with `--usb-serial` before firmware changes. Connection changes invalidate pending critical actions.
- The local Unix socket is restricted to the owner (or explicitly trusted operator group). Critical typed requests require confirmation; the CLI refuses noninteractive confirmation. This is a local trust boundary, not a remote authorization system.

## Build

On Debian/Ubuntu Linux with Rustup:

```sh
sudo apt-get install build-essential pkg-config protobuf-compiler gcc-aarch64-linux-gnu libc6-dev-arm64-cross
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

Toolchain pinned by `rust-toolchain.toml`; `fetch_proto.sh` verifies the pinned upstream schemas with SHA-256. The package includes two binaries, checksums and installation files. See [hardware acceptance](docs/HARDWARE-ACCEPTANCE.md) and packaging configuration before starting the service. CI runs the packaged ARM64 binaries in QEMU user mode, in addition to the native smoke test. `MemoryHigh=512M` is a systemd pressure threshold, not a measured peak.

## Panel and device acceptance

The upstream [MCU interconnect](https://docs.flipper.net/one/mcu-firmware/mcu-cpu-interconnect) defines SPI display and I²C input. The Linux backend here requires an actual connected 256×144 DRM/KMS mode and an evdev device with distinct Back and Esc keys. The driver, permissions and key codes must be identified on the target OS; the program will not silently choose another resolution. The official panel service may own the display and must not be displaced automatically. The service starts headless unless configured. `--panel` discovers the current Flipper One driver and physical buttons; `--panel-check` probes them without claiming the display. `--offline` prevents all connection discovery. Follow [hardware acceptance](docs/HARDWARE-ACCEPTANCE.md) for a reversible, step-by-step test. `qflipper-hub --render-demo menu.pgm` generates a software preview, not hardware evidence.

## License

GPL-3.0-or-later OR MIT for original project code; upstream Protobuf files follow their respective upstream license. See `LICENSE`, `LICENSE-MIT` and the upstream [schema repository](https://github.com/flipperdevices/flipperzero-protobuf).
