#!/usr/bin/env bash
set -euo pipefail
bin=${1:-target/debug}
work=$(mktemp -d)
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
"${cli[@]}" status | grep -Eq '"link": "(offline|dfu-isolated)"'
if "${cli[@]}" action '{"action":"delete","path":"/ext/smoke-test","recursive":false}' </dev/null >"$work/out" 2>&1; then exit 1; fi
grep -q 'require interactive confirmation' "$work/out"
if "${cli[@]}" ls /ext/../../int >"$work/out" 2>&1; then exit 1; fi
grep -Eq 'Invalid.*path|[Ii]nvalid.*storage|[Ii]nvalid.*configuration' "$work/out"
"${cli[@]}" logs | grep -q '"operation": "read"'
"$bin/qflipper-hub" --render-demo "$work/menu.pgm"
test "$(wc -c < "$work/menu.pgm")" = 36879
"$bin/qflipper-hub" --version | grep -q "0.9.0"
"$bin/hub-cli" --version | grep -q "0.9.0"
kill "$pid"
wait "$pid"
pid=''
test ! -e "$work/control.sock"
echo 'Offline daemon / CLI / confirmation / path validation / renderer smoke: OK'
