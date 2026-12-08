#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname -- "$0")/../crates/hub-rpc/proto"
commit=1c84fa48919cbb71d1cc65236fc0ee36740e24c6
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
while read -r hash file; do
  curl --proto '=https' --retry 2 -fsSLo "$tmp/$file" "https://raw.githubusercontent.com/flipperdevices/flipperzero-protobuf/$commit/$file"
done < SHA256SUMS
(cd "$tmp" && sha256sum -c "$OLDPWD/SHA256SUMS")
cp "$tmp"/*.proto .
