# qFlipper Hub

[Русский](README.ru.md)

qFlipper Hub is a companion app for Flipper Zero that runs directly on Flipper One. Inspired by qFlipper and qUnleashed, I aim to bring their familiar features to the One’s built-in screen and buttons and improve on them, without the need for a separate PC or smartphone. The app runs on the One and manages the connected Zero.

## What the app is for

- **See and control the Zero's screen.** Mirror its display on the One, send button presses and capture screenshots or a screen recording in FREC v1 format.
- **Browse files and installed apps.** Open the Zero's SD card, internal storage and app folders, including custom folders. Some file and app operations are available only in the local CLI.
- **Check the connection and back up files.** View device status, check connection latency and copy accessible files into a local archive on the One. A file backup is not a full device image.
- **Update the connected Zero when needed.** Updates and installation of third-party firmware are one part of the project, not its main purpose. The experimental firmware menu lists release information and local history, and can request installation of a local update archive. This is about firmware for the connected Zero, not the One. Installation and recovery are outside the current hardware test scope.

## What is ready to test

**Development preview.** Menu navigation and rendering can be tested without hardware. The real Flipper One panel and buttons, USB/BLE, and operation with a physical Zero still need verification. Start offline, then optionally connect your own Zero over USB and follow the non-destructive checks in the [hardware test guide](docs/HARDWARE-ACCEPTANCE.md). Paired BLE is implemented but has not been tested on hardware. Do not rely on this preview for firmware installation or recovery.

qFlipper Hub is an independent Rust project targeting Linux ARM64. The official qFlipper desktop application is built with Qt; qUnleashed is a separate companion app built with Flutter. They are references for the intended workflows, not bundled components or a claim of feature parity. qFlipper Hub is not an official release from Flipper Devices or DarkFlippers and does not run as a FlipCTL plug-in.

## Build and preview

On Debian/Ubuntu with Rustup:

```sh
sudo apt-get install build-essential pkg-config protobuf-compiler gcc-aarch64-linux-gnu libc6-dev-arm64-cross
rustup target add aarch64-unknown-linux-gnu
bash scripts/fetch_proto.sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --all-features
cargo build --locked --workspace
bash scripts/smoke.sh target/debug
./target/debug/qflipper-hub --render-demo menu.pgm
cargo build --locked --release --target aarch64-unknown-linux-gnu
bash scripts/package.sh aarch64-unknown-linux-gnu
```

`menu.pgm` is a software preview that does not connect to a Zero or use a hardware display. Rust is pinned in `rust-toolchain.toml`, and the protobuf fetch script verifies the upstream schemas by SHA-256. The ARM64 package includes `qflipper-hub`, `hub-cli`, installation files and checksums. CI runs the packaged binaries under QEMU user-mode; it does not emulate the panel or validate USB/BLE.

## Running on Flipper One

Use the [hardware test guide](docs/HARDWARE-ACCEPTANCE.md) on a development image. The service defaults to headless. `--panel-check` probes the panel and buttons without taking over, `--panel` enables the interface, and `--offline` prevents device discovery. The display backend needs a 256×144 DRM/KMS mode and evdev input, not X11 or Wayland. Do not run it alongside another service that owns the display.

## License

Original project code: GPL-3.0-or-later OR MIT. See [`LICENSE`](LICENSE) and [`LICENSE-MIT`](LICENSE-MIT). The pinned [upstream Protobuf schemas](https://github.com/flipperdevices/flipperzero-protobuf) retain their upstream license.
