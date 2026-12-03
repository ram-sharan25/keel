#!/bin/bash
# The user's upgrade step.  Run by the user, never by a task.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
cargo build --release
out=$(/opt/homebrew/bin/keel list 2>/dev/null || true)
echo "$out"
n=$(echo "$out" | grep -c ' alive ' || true)
echo "Upgrading ends these $n terminals; their agents can be resumed from the dashboard's log, their shells are lost"
printf 'Continue? [y/N] '
read -r ans
[ "$ans" = y ] || [ "$ans" = Y ] || { echo "cancelled"; exit 1; }
launchctl bootout "gui/$(id -u)/dev.stillness.keel" 2>/dev/null || true
cp target/release/keel /opt/homebrew/bin/keel
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/dev.stillness.keel.plist"
