# Changelog

## [Unreleased]

- Clarify rc.1 documentation: dynamic on-demand navigation, local digest checks versus hardware verification, separate physical Esc and Linux KEY_X, and temporary test-service activation. No binary functionality changes.
- Make the native/ARM64 smoke script capture full CLI output before matching it, avoiding intermittent broken pipes from an early-closing grep.

## [0.9.0] — hardware acceptance candidate

- rc.1: explicit SPI framebuffer flush, current physical key mapping, panel autodetection and read-only preflight, offline panel test mode, package verification before install, ARM64 QEMU smoke test, and hardware acceptance document.

- Integrates eight native Rust crates, generated Protobuf, local typed IPC, USB CDC and paired BLE transport, DFU isolation, bounded file/app management and software renderer.
- Removes fixed app category lists; uses actual directory names.
- Adds one-use critical-operation confirmation and connection revision checks.
- Introduces systemd/udev packaging, checksum generation, CI and a draft release workflow.
- Firmware/backup functionality, built-in display ownership, physical button mappings and USB/BLE handover remain subject to hardware acceptance. Some operations are CLI-only; a verified production release is not claimed.
