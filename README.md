# keel

keel keeps terminals running when the program showing them goes away.

## The problem

A terminal inside an editor or a terminal app lives and dies with that app.
Quit or restart the editor and every shell and agent in it ends. keel moves
the terminals out: one owner process, `keel serve`, starts programs in
pseudo-terminals and holds them. Any client (an editor, a script, the `keel`
command) connects to the owner's Unix socket to watch a terminal, type into
it or resize it, and can leave and come back. The program keeps running
until it ends or is killed.

## What it does

- Starts programs in terminals and keeps them running with no viewer.
- Keeps each terminal's recent output (4 MiB by default) and replays it to a
  viewer that attaches later, then streams live output. Any number of
  viewers can watch one terminal.
- Writes that output to a private file per terminal, so a new terminal can
  start with an old one's output after the owner restarts.
- Speaks a small, documented protocol: JSON lines, then binary frames.

## What it does not do

- It does not draw or parse the screen. It passes raw bytes; the client
  draws them. `keel attach` is a line-based viewer for checks and scripts,
  not a terminal emulator.
- It does not keep full-screen programs' redraws (vim, less, TUIs). A late
  viewer gets the program's modes, and the program is asked to redraw.
- It does not keep terminals across an owner restart or a reboot. The
  programs end with the owner; only their output files remain.
- It has no network access, accounts or sharing: one user, one Unix socket,
  mode 0600.
- It runs on macOS only.

## Quick start

    cargo build --release
    target/release/keel serve --socket /tmp/keel-try/sock --state-dir /tmp/keel-try/state &
    export KEEL_SOCKET=/tmp/keel-try/sock
    K=target/release/keel

    $K start --id demo -- /bin/sh          # prints: demo
    $K write demo 'echo hello'
    $K attach --replay-only demo           # what the terminal printed
    $K list                                # every terminal, alive or ended
    $K kill --forget demo                  # end it and delete its files
    kill %1                                # stop this owner

To run the owner at login under launchd, see [docs/INSTALL.md](docs/INSTALL.md).

## Documentation

- [docs/INSTALL.md](docs/INSTALL.md): building, the launchd job, file
  locations, upgrading, uninstalling.
- [docs/USAGE.md](docs/USAGE.md): every command with examples, history and
  the full-screen rule, restarts, the private files, settings,
  troubleshooting, and the Emacs client.
- [docs/PROTOCOL.md](docs/PROTOCOL.md): the socket protocol, for writing a
  client.

## Tests

    cargo test

Each test starts its own owner on a scratch socket and stops it afterwards.
