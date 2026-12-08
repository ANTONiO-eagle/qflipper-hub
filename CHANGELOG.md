# Changelog

## [0.9.0] — integration preview

- Integrates eight native Rust crates, generated Protobuf, local typed IPC, USB CDC and paired BLE transport, DFU isolation, bounded file/app management and software renderer.
- Removes fixed app category lists; uses actual directory names.
- Adds one-use critical-operation confirmation and connection revision checks.
- Introduces systemd/udev packaging, checksum generation, CI and a draft release workflow.
- Firmware/backup functionality, built-in display ownership, physical button mappings and USB/BLE handover remain subject to hardware acceptance. Some operations are CLI-only; a verified production release is not claimed.
