#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname -- "$0")/.." && pwd)
check_only=false
if [[ ${1:-} == --check ]]; then check_only=true; shift; fi
if [[ $# != 1 ]]; then echo "Usage: $0 [--check] <directory with both verified binaries and SHA256SUMS.txt>" >&2; exit 2; fi
bin=$(cd "$1" && pwd)
(
  cd "$bin"
  grep -qE '^[0-9a-f]{64}  qflipper-hub$' SHA256SUMS.txt
  grep -qE '^[0-9a-f]{64}  hub-cli$' SHA256SUMS.txt
  test "$(wc -l < SHA256SUMS.txt)" = 2
  sha256sum --strict -c SHA256SUMS.txt
)
for f in 99-flipper-zero.rules qflipper-hub.service qflipper-hub.conf.example; do
  test -f "$root/packaging/$f"
done
if "$check_only"; then echo 'Package integrity and installation files: OK (no system changes)'; exit 0; fi
if (( EUID != 0 )); then echo 'Run this installer as root.' >&2; exit 1; fi
# Check loader and architecture compatibility before any system changes.
"$bin/qflipper-hub" --version
"$bin/hub-cli" --version
for cmd in systemctl udevadm getent install useradd groupadd usermod; do command -v "$cmd" >/dev/null; done
if ! getent group qflipper-hub >/dev/null; then groupadd --system qflipper-hub; fi
if ! id qflipper-hub >/dev/null 2>&1; then
  useradd --system --gid qflipper-hub --home-dir /var/lib/qflipper-hub --shell /usr/sbin/nologin qflipper-hub
fi
for g in dialout video input; do
  if getent group "$g" >/dev/null; then usermod -a -G "$g" qflipper-hub; fi
done
install -Dm755 "$bin/qflipper-hub" /usr/local/bin/qflipper-hub
install -Dm755 "$bin/hub-cli" /usr/local/bin/hub-cli
install -Dm644 "$root/packaging/99-flipper-zero.rules" /etc/udev/rules.d/99-flipper-zero.rules
install -Dm644 "$root/packaging/qflipper-hub.service" /etc/systemd/system/qflipper-hub.service
if [[ ! -e /etc/qflipper-hub.conf ]]; then
  install -Dm644 "$root/packaging/qflipper-hub.conf.example" /etc/qflipper-hub.conf
fi
udevadm control --reload-rules
systemctl daemon-reload
echo 'Files are installed; the service was not started. Verify /etc/qflipper-hub.conf, reconnect the Zero, then enable and start manually.'
