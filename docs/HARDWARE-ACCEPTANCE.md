# Hardware acceptance — v0.9.0-rc.1

This is an independent community build prepared for feedback, not an official FlipCTL application or a claim of Flipper One hardware compatibility. The intended first test is non-destructive; no firmware update, recovery or device-data writes are required to validate this candidate.

## 1. Before installing

Download the ARM64 package from Releases, extract it to its own directory and `cd` there. The exact shipped binaries are tested on an ARM64 CPU emulator in CI; this does not emulate the SPI panel, MCU, USB or Bluetooth.

```sh
bash packaging/install_flipper_os.sh --check .
./qflipper-hub --version
./hub-cli --version
./qflipper-hub --panel-check
```

The last command looks for driver `flipper_one_display`, a connected 256×144 mode and the physical input device `Flipper One Buttons`; it does not acquire DRM master, grab input or connect to a Zero. If access is denied, repeat only under the intended service user after installation. Capture the error text, not private device identifiers. On a different kernel revision, explicit `--drm-card` and `--input-device` can be used together. The target code mapping is the one in [`flipper-ui/src/key.rs`](https://github.com/flipperdevices/flipctl-slint/blob/f130714f473ed2c374ca03ef9218abce681dbc9e/crates/flipper-ui/src/key.rs): Back=14, Esc=44, View=45, Edit=47, Run=48. The physical Esc is not Linux KEY_ESC on that revision. Linux KEY_X is View, not the physical Escape button. The [KMS sink](https://github.com/flipperdevices/flipctl-slint/blob/f130714f473ed2c374ca03ef9218abce681dbc9e/crates/flipper-ui/src/kms.rs) documents the explicit SPI frame commit; the candidate uses XRGB8888 and DIRTYFB/same-mode commit fallback.

## 2. Install and test the panel without a Zero

Only use a development board/test image. The installer checks the two hashes and native executable startup before installation; its final message mentions enabling the service, but do not enable it for this first temporary test. it does not enable/start a service, alter official FlipCTL files or kill another display owner.

```sh
sudo bash packaging/install_flipper_os.sh .
sudo -u qflipper-hub /usr/local/bin/qflipper-hub --panel-check
```

Edit `/etc/qflipper-hub.conf` to contain `HUB_ARGS="--panel --offline"`. On a test image with the official panel service running, stop it manually for the duration of this test to avoid competing DRM owners. Do not modify the official service configuration. Then start the candidate:

```sh
sudo systemctl start qflipper-hub
sudo systemctl status qflipper-hub --no-pager
sudo /usr/local/bin/hub-cli --socket /run/qflipper-hub/control.sock status
```

Expected: 256×144 menu, status `offline`, D-pad selection moves, OK opens the device page, Back returns, Refresh does not accumulate pages, no request to connect to Zero. No blank screen after navigation; no permission errors. Record actual OS image date, kernel (`uname -r`), whether DRM/evdev auto-detection worked, and PASS/FAIL for each observation. On exit, `sudo systemctl stop qflipper-hub`, then restart the pre-existing panel service if it was running. Do not enable the experimental service at boot for the first tests.

## 3. Optional connected read-only test (own device)

Use an owned Flipper Zero, with test data and no other qFlipper client active. Remove `--offline` from the config, restart qflipper-hub, then connect a single Zero via USB. Verify only device status, connection latency, ordinary directory listings and menu navigation. Test screen rendering and physical Back/Esc separation with the Zero on its normal home screen; Esc leaves the mirror, Back must not leave it. Do not use this candidate as a verified firmware updater. Do not test personal files/credentials or transmit captures containing sensitive information. Report disconnect/reconnect behavior and any error; never publish a serial number, BLE address, backup or raw personal device data. If testing paired BLE, report pairing and read-only status separately, not an assumption of seamless handover.

## 4. Feedback matrix

| ID | Observation | Result |
|---|---|---|
| H1 | Hashes, loader, versions; installer check | Not run |
| H2 | Auto-discovery and permissions | Not run |
| H3 | 256×144 screen refresh and D-pad/OK/Back | Not run |
| H4 | Headless status and clean stop, original panel restored | Not run |
| H5 | USB read-only status and latency | Not run |
| H6 | Mirror, Back/Esc, disconnect/reconnect | Not run |
| H7 | Paired BLE read-only status | Not run |

If a step fails, report the first failed ID, expected/actual behavior, kernel/image version, and minimal redacted `sudo journalctl -u qflipper-hub -n 100 --no-pager` output. No coding work is requested from testers.

## Scope of this candidate

Native and emulated ARM64 software smoke tests, path/confirmation guards, menu rendering/navigation are independently reproducible via CI. Hardware-specific acceptance remains open. Full on-panel file/app/firmware forms, app catalogue integration and production-safe update/rollback are not part of this acceptance release. Critical operations are intentionally not in the first hardware test scope. The systemd memory threshold is 512 MiB; actual memory and timing have not been measured on One. This is a direct DRM panel application, not an AppImage hosted in current FlipCTL's compositor. No X11/Wayland is required, and it will not automatically take over the official panel service.
