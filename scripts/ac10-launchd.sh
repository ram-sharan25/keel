#!/bin/bash
# AC10, owner half: a launchd-run owner that is restarted comes back empty with
# a new instance id.  Loads only dev.stillness.keel-test, on a scratch socket.
DIR=$(mktemp -d "${TMPDIR:-/tmp}/keel-ac10.XXXXXX")
trap 'launchctl bootout gui/$(id -u)/dev.stillness.keel-test 2>/dev/null; rm -f "$DIR/dev.stillness.keel-test.plist"; rm -rf "$DIR"' EXIT
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib.sh"
cd "$ROOT"
cargo build --release
BIN=$ROOT/target/release/keel
export KEEL_SOCKET=$DIR/sock

bash scripts/test-owner.sh start --launchd "$DIR"
[ "${KEEL_AC10_FAIL:-}" = 1 ] && { echo "forced failure" >&2; exit 1; }

before=$(scrub "$BIN" list | sed -n 's/^instance //p')
[ -n "$before" ] || { echo "no instance before" >&2; exit 1; }
scrub "$BIN" start -- /bin/sh -c 'sleep 300' >/dev/null
[ "$(scrub "$BIN" list | grep -c ' alive ')" = 1 ] || { echo "terminal not running" >&2; exit 1; }

bash scripts/test-owner.sh kickstart
after=
for _ in $(seq 50); do
  after=$(scrub "$BIN" list 2>/dev/null | sed -n 's/^instance //p') || true
  [ -n "$after" ] && [ "$after" != "$before" ] && break
  sleep 0.1
done
[ -n "$after" ] && [ "$after" != "$before" ] || { echo "instance did not change ($before -> $after)" >&2; exit 1; }
[ "$(scrub "$BIN" list | wc -l | tr -d ' ')" = 1 ] || { echo "list not empty after restart" >&2; exit 1; }
echo "AC10 owner half: PASS"
