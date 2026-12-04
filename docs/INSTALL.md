# Installing keel

keel runs on macOS only: it uses macOS calls (`proc_pidinfo`,
`kern.maxfilesperproc`) and launchd. It is one binary, `keel`, which is both
the owner (`keel serve`) and the command-line client.

## Prerequisites

- macOS.
- A Rust toolchain with `cargo` (from rustup or Homebrew). The crate uses
  the 2021 edition and four dependencies (`nix`, `libc`, `serde`,
  `serde_json`), which cargo downloads on the first build.

## Build

    git clone <this repository> keel
    cd keel
    cargo build --release

The binary is `target/release/keel`. Check it:

    $ target/release/keel --version
    keel 0.1.0

To run the tests:

    cargo test

Each test starts its own owner on a scratch socket and state directory,
with a cleared environment, and stops it afterwards. The tests never touch
a running owner or the default socket.

## Put the binary on your PATH

The launchd job in `launchd/` runs `/opt/homebrew/bin/keel`, so that is the
expected place:

    cp target/release/keel /opt/homebrew/bin/keel

`/opt/homebrew/bin` exists on Apple silicon Macs with Homebrew. If you put
the binary anywhere else, change the first string under `ProgramArguments`
in your copy of the plist to match.

## Run the owner at login (launchd)

`launchd/dev.stillness.keel.plist` is a template for a per-user launchd job
named `dev.stillness.keel`. The job:

- runs `keel serve` with no flags, so the owner uses the default socket and
  state directory (below);
- starts it at login and when the job is loaded (`RunAtLoad`);
- starts it again if it exits for any reason (`KeepAlive`);
- writes its output and errors to `~/Library/Logs/keel.log`.

The template spells the home directory as `HOME`, because launchd does not
expand `~` or `$HOME`. Copy it with the real path filled in, then load it:

    sed "s|HOME|$HOME|" launchd/dev.stillness.keel.plist > ~/Library/LaunchAgents/dev.stillness.keel.plist
    launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.stillness.keel.plist

The job sets no umask on purpose. The owner keeps its own files private
(mode 0700 and 0600) whatever its umask, and starts every program with the
umask it was started with. A umask set in the job would change the mode of
every file made in every terminal.

### Check it

    launchctl print gui/$(id -u)/dev.stillness.keel | grep -E 'state =|pid ='
    keel list

A running job shows `state = running` and a pid. `keel list` prints
`instance <id>` and one line per terminal. The log starts like this:

    keel: open files limit <n>
    keel: listening on <home>/Library/Application Support/keel/keel.sock

### Stop it or remove it

    launchctl bootout gui/$(id -u)/dev.stillness.keel

This stops the owner and unloads the job until the next login. **Stopping
the owner ends every terminal it holds** (see "Restarting ends terminals").
To keep it from starting at the next login, also delete the plist:

    rm ~/Library/LaunchAgents/dev.stillness.keel.plist

### Without launchd

You can run the owner by hand instead, for example to try keel out:

    keel serve --socket /tmp/keel-try/sock --state-dir /tmp/keel-try/state &
    export KEEL_SOCKET=/tmp/keel-try/sock
    keel list

A second owner on a socket where one is already listening refuses to
start: `keel: an owner is already listening on <path>`.

## Where things live

| What | Default | Changed by |
|---|---|---|
| Socket | `~/Library/Application Support/keel/keel.sock` | `--socket`, `KEEL_SOCKET` |
| State directory | `~/Library/Application Support/keel` | `serve --state-dir`, `KEEL_STATE_DIR` |
| Per-terminal files | `<state directory>/terminals/` | follows the state directory |
| Owner log (launchd) | `~/Library/Logs/keel.log` | the plist |

A flag wins over the variable, and the variable over the default. The
socket and the state directory are set separately: moving the state
directory does not move the socket. The socket is mode 0600, the state
directory and `terminals/` 0700, and every file in them 0600.

A socket path must fit in a Unix socket address: at most 103 bytes on
macOS. A longer one fails with `keel: path must be shorter than SUN_LEN`.

## Upgrading

Restarting the owner ends every terminal it holds, so an upgrade does too:
the programs in them get `SIGHUP` when the owner exits, and the new owner
starts empty, with a new instance id. Their output files stay, so a client
can start a new terminal seeded with an old one's output (`start
--history`, see [USAGE.md](USAGE.md)), but the programs themselves are
gone. Pick a moment when nothing important is running.

`scripts/upgrade.sh` does the whole upgrade for the launchd setup above:

    scripts/upgrade.sh

It builds the release binary, prints `keel list`, says how many live
terminals the upgrade will end, and asks `Continue? [y/N]`. On `y` it unloads
the job, copies `target/release/keel` to `/opt/homebrew/bin/keel` and loads
the job again. By hand, the same steps are:

    cargo build --release
    keel list                                   # what will end
    launchctl bootout gui/$(id -u)/dev.stillness.keel
    cp target/release/keel /opt/homebrew/bin/keel
    launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.stillness.keel.plist

A new binary takes effect only when the owner restarts; until then the
running owner is the old one.

## Uninstalling

    launchctl bootout gui/$(id -u)/dev.stillness.keel   # ends every terminal
    rm ~/Library/LaunchAgents/dev.stillness.keel.plist
    rm /opt/homebrew/bin/keel
    rm -rf ~/"Library/Application Support/keel"         # all kept output
    rm ~/Library/Logs/keel.log

The state directory holds the kept output of every terminal (see "Private
files" in [USAGE.md](USAGE.md)); delete it unless you want to keep that.

## Test owners

`scripts/test-owner.sh start|stop|kickstart|status [--launchd] [DIR]` runs a
separate owner on `DIR/sock` and `DIR/state` (default
`$TMPDIR/keel-test-owner`), building the release binary first if it is out
of date. With `--launchd` it runs it as the job `dev.stillness.keel-test`.
It never touches `dev.stillness.keel`. `scripts/ac10-launchd.sh` checks that
a launchd-run test owner, kickstarted, comes back empty with a new instance
id. `scripts/soak.sh` floods a terminal on a test owner and checks that
memory and file sizes stay within the caps.
