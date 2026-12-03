#!/bin/bash
# Bounded memory and file size under a long stream, on a test owner of its own.
#   soak.sh synthetic [MINUTES]   a flood with no viewer, checked at the end (default 60)
#   soak.sh claude [MINUTES]      a real claude, by hand (default 30); saves its replay
# Samples go to DIR/soak.csv: seconds, owner RSS in KiB, file size in bytes.
# DIR is KEEL_SOAK_DIR or a fresh scratch directory; a passing synthetic run
# removes it, anything else leaves it for inspection.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib.sh"

mode=${1:-}
case $mode in synthetic|claude) ;; *) echo "usage: soak.sh synthetic|claude [MINUTES]" >&2; exit 2 ;; esac
if [ $mode = synthetic ]; then MINUTES=${2:-60}; else MINUTES=${2:-30}; fi

DIR=${KEEL_SOAK_DIR:-$(mktemp -d "${TMPDIR:-/tmp}/keel-soak.XXXXXX")}
DIR=${DIR%/}
mkdir -p "$DIR"
BIN=$ROOT/target/release/keel
export KEEL_SOCKET=$DIR/sock
export KEEL_TAIL_MAX=${KEEL_TAIL_MAX:-4194304}
export KEEL_FILE_MAX=${KEEL_FILE_MAX:-8388608}
ID=soak
RAW=$DIR/state/terminals/$ID.raw

keep=1
cleanup() {
  "$ROOT/scripts/test-owner.sh" stop "$DIR" || true
  if [ $keep = 0 ]; then rm -rf "$DIR"; else echo "soak: files left in $DIR" >&2; fi
}
trap cleanup EXIT
fail() { echo "SOAK $mode: FAIL: $*" >&2; exit 1; }

"$ROOT/scripts/test-owner.sh" start "$DIR"
OWNER=$(cat "$DIR/owner.pid")
keel() { scrub "$BIN" "$@"; }

if [ $mode = synthetic ]; then
  # Numbered 80-byte lines; a mode change (application cursor keys on or off,
  # which the owner keeps) every 10000 lines; a short pause every 2000 lines.
  keel start --id $ID -- perl -e '
    use Time::HiRes qw(sleep); $| = 1;
    for ($i = 1; ; $i++) {
      printf "%09d %s\n", $i, "x" x 70;
      print "\e[?1" . ($i / 10000 % 2 ? "h" : "l") if $i % 10000 == 0;
      sleep 0.001 if $i % 2000 == 0;
    }' >/dev/null
else
  work=$(mktemp -d "${TMPDIR:-/tmp}/keel-soak-work.XXXXXX")
  git -C "$work" init -q
  keel start --id $ID --cwd "$work" -- claude >/dev/null
  sleep 20
  keel write $ID "" || true                       # accept a first-run prompt
  sleep 5
  keel write $ID "write a 3000 word essay on the history of the printing press, with a heading for each century"
fi

size() { stat -f %z "$RAW" 2>/dev/null || echo 0; }
echo "seconds,rss_kib,file_bytes" > "$DIR/soak.csv"
samples=$((MINUTES * 2))
for n in $(seq 0 "$samples"); do
  [ "$n" -gt 0 ] && sleep 30
  kill -0 "$OWNER" 2>/dev/null || fail "the owner died"
  echo "$((n * 30)),$(ps -o rss= -p "$OWNER" | tr -d ' '),$(size)" >> "$DIR/soak.csv"
done
cat "$DIR/soak.csv"

if [ $mode = claude ]; then
  keel attach --replay-only $ID > "$DIR/claude-replay.bin"
  echo "SOAK claude: samples above; replay $(wc -c < "$DIR/claude-replay.bin") bytes in $DIR/claude-replay.bin"
  keel kill --forget $ID || true
  exit 0
fi

# The checks.
replay=$(keel attach --replay-only $ID | wc -c | tr -d ' ')
file=$(size)
first=$(sed -n 3p "$DIR/soak.csv" | cut -d, -f2)     # the second sample
last=$(tail -n 1 "$DIR/soak.csv" | cut -d, -f2)
growth_kib=$((last - first))
[ "$replay" -le $((KEEL_TAIL_MAX + 4096)) ] || fail "replay $replay > KEEL_TAIL_MAX + 4096"
[ "$file" -le $((KEEL_FILE_MAX + KEEL_TAIL_MAX)) ] || fail "file $file > KEEL_FILE_MAX + KEEL_TAIL_MAX"
[ "$growth_kib" -lt 32768 ] || fail "owner RSS grew ${growth_kib} KiB (limit 32768)"
[ "$replay" -gt 0 ] || fail "replay is empty"
keel kill --forget $ID
sleep 1
[ ! -e "$RAW" ] || fail "the file is still there after forget"
keep=0
echo "SOAK synthetic: PASS minutes=$MINUTES replay=${replay}B file=${file}B rss_growth=${growth_kib}KiB (second sample ${first} -> last ${last} KiB)"
