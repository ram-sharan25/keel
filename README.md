# keel

## What keel is

keel is a small program that owns terminals. `keel serve` is the owner: it
starts programs in pseudo-terminals, keeps them running, and holds their
recent output. A viewer (an editor, a phone app, the `keel` command itself)
connects to the owner's Unix socket, sees the kept output and then the live
bytes, and can type into the terminal or resize it. A viewer going away does
not touch the program; it keeps running until it ends or is killed.

keel does not parse or draw the terminal: it passes raw bytes and leaves
that to the viewer. The socket speaks a plain protocol, written down in
[docs/PROTOCOL.md](docs/PROTOCOL.md).

## What it keeps on disk

Everything lives under the state directory (default
`~/Library/Application Support/keel`, or `--state-dir` / `KEEL_STATE_DIR`),
which is private to you (0700); every file in it is 0600.

For each terminal started without `--no-file`, `terminals/<id>.raw` holds the
terminal's kept output and sizes as protocol frames (see "Files" in
[docs/PROTOCOL.md](docs/PROTOCOL.md)), and `terminals/<id>.meta` holds its
command, directory, start and end times and exit status. Bytes a full-screen
program draws on the alternate screen are not kept. The `.raw` file is
capped at `KEEL_FILE_MAX` bytes (default 8 MiB): past that it is rewritten
from the in-memory tail, which is at most `KEEL_TAIL_MAX` (default 4 MiB).
When a terminal's program ends, its tail is written to the file and dropped
from memory; a terminal without a file keeps its tail in memory until it is
forgotten or 14 days have passed.

Anything the terminal printed is in the file, including a password or key
that was printed. To remove a terminal's file, delete it; to not keep one,
start the terminal with `--no-file`, or end it with `kill --forget`, which
deletes them. The files are not removed when a terminal ends: they stay for
14 days after the end (`serve --retention-days N` or `KEEL_RETENTION_DAYS`
changes that), and the owner deletes them then, at start and every hour.

## Starting and stopping

The owner runs under launchd as the job `dev.stillness.keel` (template in
`launchd/dev.stillness.keel.plist`): it starts at login, and launchd restarts
it if it dies. Its output goes to `~/Library/Logs/keel.log`. A restart ends
every terminal, so the owner comes back empty with a new instance id.

    launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.stillness.keel.plist   # start
    launchctl bootout gui/$(id -u)/dev.stillness.keel                                  # stop

launchd gives the owner a soft limit of 256 open files; the owner raises
its own limit when it starts (programs in its terminals keep the 256), and
refuses a `start` with "too many open files" rather than failing later
(PROTOCOL.md, "Open files").

`scripts/test-owner.sh start|stop|kickstart|status [--launchd] [DIR]` runs a
separate owner on its own socket and state directory for tests; it never
touches `dev.stillness.keel`. `scripts/ac10-launchd.sh` checks that a
launchd-run test owner, kickstarted, comes back empty with a new instance.

## The CLI

Every command except `serve` finds the owner through `--socket PATH` or the
`KEEL_SOCKET` environment variable, then the default path under
`~/Library/Application Support/keel`. Errors print `keel: <message>` on
stderr and exit 1; a wrong command line exits 2.

    keel list
    keel start [--id ID] [--cwd DIR] [--size COLSxROWS] [--no-file]
               [--history OLD-ID] [--env K=V]... -- CMD [ARGS...]
    keel write [--raw] ID TEXT
    keel resize ID COLS ROWS
    keel kill [--forget] ID
    keel attach [--replay-only] ID

- `list` prints `instance <id>`, then one line per terminal:
  `id alive|ended(<exit>) <cols>x<rows> viewers=<n> pid=<pid> <cwd> -- <cmd...>`.
- `start` prints the id. Without `--env` the program gets `PATH`, `HOME`,
  `TERM` and `USER` from the caller; with any `--env` it gets only those.
  The size defaults to 80x24 and the directory to the current one; a
  relative `--cwd` is taken from the current directory.
- `write` sends `TEXT` and a newline; `--raw` sends it as is.
- `kill` ends the program; `--forget` also drops it from the list.
- `write`, `kill` and `attach` take their flags anywhere before a `--`;
  after `--` nothing is a flag, so `keel write --raw -- ID --raw` sends the
  text `--raw`.
- `attach` prints the kept output and then live output to stdout, and sends
  each line of stdin as input. It exits with the program's exit status when
  the program ends, or when stdin closes. `--replay-only` exits as soon as
  the kept output has been printed, which reads a screen without staying.

## Caps

Two variables set the caps, both read by the owner when it starts:

- `KEEL_TAIL_MAX`: the output kept in memory per terminal, and so the most a
  new viewer is replayed. Default 4194304 (4 MiB).
- `KEEL_FILE_MAX`: the size a terminal's `.raw` file may reach before it is
  rewritten from the tail. Default 8388608 (8 MiB).

`scripts/soak.sh synthetic [MINUTES]` (default 60) floods a terminal with no
viewer on a test owner, samples the owner's memory and the file size every
30 s into `soak.csv`, then checks that the replay is at most `KEEL_TAIL_MAX` +
4096 bytes, the file at most `KEEL_FILE_MAX` + `KEEL_TAIL_MAX`, and the
owner's memory grew by less than 32 MB since the second sample; it ends with
`SOAK synthetic: PASS`. `scripts/soak.sh claude [MINUTES]` (default 30) does
the same with a real `claude` writing an essay, by hand, and saves the replay
to `claude-replay.bin`.

## Tests

    cargo test

The suite starts its own owner for each test, on a scratch socket and state
directory with a scrubbed environment, and kills it afterwards. Nothing
touches a running owner or the real socket path. `tests/cli.rs` drives the
`keel` binary itself; the other files in `tests/` speak to the owner through
`keel::client`.

## Install (the user's gate)

Nothing here is run by a task; the user runs it.

    cargo build --release
    cp target/release/keel /opt/homebrew/bin/keel
    sed "s|HOME|$HOME|" launchd/dev.stillness.keel.plist > ~/Library/LaunchAgents/dev.stillness.keel.plist
    launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.stillness.keel.plist

The sed spells out the home directory, which launchd does not expand. The job
sets no umask: the owner starts every program with the umask it was started
with, so setting one in the job would change every file made in a terminal.

To upgrade, run `scripts/upgrade.sh`. It lists the terminals the upgrade will
end, asks y/N, then boots the job out, copies the new binary and boots it in.
