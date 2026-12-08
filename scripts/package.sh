#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname -- "$0")/.."
if [[ $# != 1 ]]; then echo 'Usage: package.sh <target-triple>' >&2; exit 2; fi
triple=$1
case "$triple" in aarch64-unknown-linux-gnu|x86_64-unknown-linux-gnu);; *) exit 2;; esac
input="${CARGO_TARGET_DIR:-target}/$triple/release"
folder="dist/qflipper-hub-$triple"
install -d "$folder/packaging" "$folder/docs"
install -m 755 "$input/qflipper-hub" "$input/hub-cli" "$folder/"
install -m 755 packaging/install_flipper_os.sh "$folder/packaging/"
install -m 644 packaging/{99-flipper-zero.rules,qflipper-hub.service,qflipper-hub.conf.example} "$folder/packaging/"
install -m 644 LICENSE LICENSE-MIT README.md README.ru.md "$folder/"
install -m 644 docs/HARDWARE-ACCEPTANCE.md "$folder/docs/"
(cd "$folder" && sha256sum qflipper-hub hub-cli > SHA256SUMS.txt && sha256sum -c SHA256SUMS.txt)
tar -C dist -czf "dist/qflipper-hub-$triple.tar.gz" "qflipper-hub-$triple"
