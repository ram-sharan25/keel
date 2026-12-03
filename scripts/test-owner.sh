#!/bin/bash
# A test owner on its own socket and state directory, never the user's.
#   test-owner.sh start|stop|kickstart|status [--launchd] [DIR]
# Without --launchd it is a plain background process (pid in DIR/owner.pid);
# with --launchd it is the job dev.stillness.keel-test, which this script alone
# loads and unloads.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib.sh"

cmd=${1:-}; shift || true
launchd=0; DIR=
for a in "$@"; do
  case $a in
    --launchd) launchd=1 ;;
    *) DIR=$a ;;
  esac
done
DIR=${DIR:-${TMPDIR:-/tmp}/keel-test-owner}
DIR=${DIR%/}
LABEL=dev.stillness.keel-test
PLIST=$DIR/$LABEL.plist
BIN=$ROOT/target/release/keel
DOMAIN=gui/$(id -u)

build_if_stale() {
  if [ ! -x "$BIN" ] || [ -n "$(find "$ROOT/src" "$ROOT/Cargo.toml" -newer "$BIN" -print -quit)" ]; then
    (cd "$ROOT" && cargo build --release)
  fi
}

case $cmd in
  start)
    build_if_stale
    mkdir -p "$DIR"
    if [ $launchd = 1 ]; then
      cat > "$PLIST" <<PL
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>$BIN</string><string>serve</string>
    <string>--socket</string><string>$DIR/sock</string>
    <string>--state-dir</string><string>$DIR/state</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardOutPath</key><string>$DIR/owner.log</string>
  <key>StandardErrorPath</key><string>$DIR/owner.log</string>
</dict>
</plist>
PL
      launchctl bootstrap "$DOMAIN" "$PLIST"
    else
      # The shell writes its own pid, then becomes the owner, so the pid file
      # names the owner itself and not a wrapper.
      scrub sh -c 'echo $$ > "$1"; shift; exec "$@"' _ "$DIR/owner.pid" \
        "$BIN" serve --socket "$DIR/sock" --state-dir "$DIR/state" \
        >"$DIR/owner.log" 2>&1 </dev/null &
    fi
    # Wait for the socket to answer.
    for _ in $(seq 50); do
      KEEL_SOCKET=$DIR/sock "$BIN" list >/dev/null 2>&1 && exit 0
      sleep 0.1
    done
    echo "test-owner: owner did not come up; see $DIR/owner.log" >&2
    exit 1
    ;;
  kickstart)
    launchctl kickstart -k "$DOMAIN/$LABEL"
    ;;
  stop)
    if [ $launchd = 1 ]; then
      launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
      rm -f "$PLIST"
    elif [ -f "$DIR/owner.pid" ]; then
      kill "$(cat "$DIR/owner.pid")" 2>/dev/null || true
      rm -f "$DIR/owner.pid"
    fi
    ;;
  status)
    KEEL_SOCKET=$DIR/sock scrub "$BIN" list
    ;;
  *)
    echo "usage: test-owner.sh start|stop|kickstart|status [--launchd] [DIR]" >&2
    exit 2
    ;;
esac
