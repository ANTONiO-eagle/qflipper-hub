#!/usr/bin/env bash
set -euo pipefail
bin=${1:-target/debug}
work=$(mktemp -d)
version=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$(dirname -- "$0")/../Cargo.toml")
[[ -n "$version" ]]
pid=''
cleanup() { if [[ -n "$pid" ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi; rm -rf "$work"; }
trap cleanup EXIT
"$bin/qflipper-hub" --socket "$work/control.sock" --data-dir "$work/data" --offline >"$work/hub.log" 2>&1 &
pid=$!
for ((i=0;i<50;i++)); do
  if [[ -S "$work/control.sock" ]]; then break; fi
  sleep 0.1
done
[[ -S "$work/control.sock" ]]
cli=("$bin/hub-cli" --socket "$work/control.sock")
# Capture stdout before matching. A consumer that exits early (grep -q)
# can close a pipe while the native or emulated Rust CLI is still writing.
"${cli[@]}" status >"$work/status"
grep -Eq '"link": "offline"' "$work/status"
if "${cli[@]}" action '{"action":"delete","path":"/ext/smoke-test","recursive":false}' </dev/null >"$work/out" 2>&1; then exit 1; fi
grep -q 'require interactive confirmation' "$work/out"
if "${cli[@]}" ls /ext/../../int >"$work/out" 2>&1; then exit 1; fi
grep -Eq 'Invalid.*path|[Ii]nvalid.*storage|[Ii]nvalid.*configuration' "$work/out"
"${cli[@]}" action '{"action":"link-options"}' >"$work/links"
grep -q '"enabled": false' "$work/links"
if "${cli[@]}" action '{"action":"select-link","preference":{"mode":"auto-usb"}}' >"$work/out" 2>&1; then exit 1; fi
grep -q 'disabled by startup options' "$work/out"
mkdir -p "$work/data/imports"
printf 'test\n' > "$work/data/imports/fixture.fap"
ln -s fixture.fap "$work/data/imports/ignored.fap"
"${cli[@]}" action '{"action":"local-files"}' >"$work/files"
grep -q 'fixture.fap' "$work/files"
if grep -q 'ignored.fap' "$work/files"; then exit 1; fi
"${cli[@]}" logs >"$work/logs"
grep -q '"operation": "read"' "$work/logs"
"$bin/qflipper-hub" --render-demo "$work/menu.pgm"
test "$(wc -c < "$work/menu.pgm")" = 36879
"$bin/qflipper-hub" --version >"$work/hub-version"
"$bin/hub-cli" --version >"$work/cli-version"
grep -Fxq "hub-daemon $version" "$work/hub-version"
grep -Fxq "hub-cli $version" "$work/cli-version"
kill "$pid"
wait "$pid"
pid=''
test ! -e "$work/control.sock"
echo 'Offline daemon / CLI / confirmation / path validation / renderer smoke: OK'
