# Using keel

This guide covers the `keel` command, what the owner keeps, and what comes
back after a restart. The wire protocol is in [PROTOCOL.md](PROTOCOL.md);
installing is in [INSTALL.md](INSTALL.md).

## Terms

- **Owner**: the `keel serve` process. It holds every terminal and listens
  on a Unix socket. There is one per socket.
- **Terminal**: a program running in a pseudo-terminal under the owner,
  with the output the owner keeps for it.
- **Id**: a terminal's name. You choose it with `start --id`, or the owner
  makes one up, like `k1796344376-2`.
- **Instance**: the owner's own id, `<start-seconds>-<pid>`. It changes
  every time the owner starts, so a client can tell that the owner restarted
  and its old terminals are gone.
- **Viewer**: a connection that is attached to a terminal. A terminal can
  have any number of viewers, including none.

## Finding the owner

Every command except `serve` connects to the socket named by `--socket
PATH`, else `KEEL_SOCKET`, else `~/Library/Application Support/keel/keel.sock`.
`--socket` may stand anywhere before a `--`.

The examples below ran against a private owner:

    keel serve --socket /tmp/keel-demo/sock --state-dir /tmp/keel-demo/state &
    export KEEL_SOCKET=/tmp/keel-demo/sock
    cd /tmp/keel-demo/work

On error a command prints `keel: <message>` on stderr and exits 1. A wrong
command line also prints the usage and exits 2. `keel --help` (or `-h`)
prints the usage; `keel --version` prints `keel 0.1.0`.

## Commands

### start

    keel start [--id ID] [--cwd DIR] [--size COLSxROWS] [--no-file]
               [--history OLD-ID] [--env K=V]... -- CMD [ARGS...]

Starts `CMD` in a new terminal and prints its id.

    $ keel start -- /bin/sh
    k1796344376-2
    $ keel start --id demo --size 100x30 -- /bin/sh
    demo

- `--id ID`: the id to use. 1 to 128 characters from `A-Z a-z 0-9 . _ -`,
  not starting with `.`. An id already in the table, running or ended,
  fails with `keel: id in use`.
- `--cwd DIR`: the directory to start in. The default is the current one; a
  relative path is taken from the current one.
- `--size COLSxROWS`: the starting size. The default is `80x24`.
- `--no-file`: keep no files on disk for this terminal (see "Private
  files").
- `--history OLD-ID`: start with an ended terminal's output (see "History").
- `--env K=V`: the program's environment. Without any `--env`, the program
  gets `PATH`, `HOME`, `TERM` and `USER` from your shell and nothing else.
  With one or more, it gets exactly those and nothing else.

A command name without a slash is looked up in the program's `PATH`, not the
owner's. A program that cannot run still starts, and ends at once with exit
127.

### list

    $ keel list
    instance 1796344376-63747
    k1796344376-2 alive 80x24 viewers=0 pid=64709 /private/tmp/keel-demo/work -- /bin/sh
    demo alive 100x30 viewers=0 pid=64711 /private/tmp/keel-demo/work -- /bin/sh

The first line is the owner's instance. Then one line per terminal, oldest
first: id, `alive` or `ended(<exit>)`, size, attached viewers, pid, current
directory, and the command. The directory is the one the program is in now,
as the kernel reports it (`/tmp` shows as `/private/tmp`).

### write

    keel write [--raw] ID TEXT

Sends `TEXT` and a newline to the terminal, as if typed. `--raw` sends the
text without the newline.

    $ keel write demo 'echo hello'

It prints nothing and returns as soon as the input is queued. Flags count
only before a `--`: `keel write --raw -- demo --raw` sends the text `--raw`.

### attach

    keel attach [--replay-only] ID

Prints the terminal's kept output, then its live output, to stdout, and
sends each line you type as input.

    $ keel attach --replay-only demo | cat -v
    ^[[?1034hsh-3.2$ echo hello^M
    hello^M
    sh-3.2$

The output is the raw bytes the program wrote, escape sequences and
carriage returns included (`cat -v` shows them; `^[[?1034h` is bash's).

`--replay-only` prints the kept output and exits 0. It is the way to read a
terminal's screen from a script.

Without it, `attach` stays until one of these happens:

- the program ends: `attach` exits with the program's exit status;
- stdin closes (Ctrl-D, or the end of a pipe): `attach` exits 0;
- `attach` is interrupted (Ctrl-C): it exits, and the signal does not reach
  the program.

In each case the program keeps running unless it was the one that ended.
Detaching never touches it.

    $ (echo 'exit 3'; sleep 1) | keel attach demo2
    ...
    sh-3.2$ exit 3
    exit
    $ echo $?
    3

Attaching to a terminal that has already ended prints its output and exits
at once with its status.

`keel attach` is a simple line-based viewer for checks and scripts. It does
not put your terminal in raw mode, so keys are sent a line at a time and
your own terminal echoes what you type. For real
interactive use, use a client that draws the terminal, such as the Emacs
client below.

### resize

    keel resize ID COLS ROWS

    $ keel resize demo 120 40

Sets the size, sends the program `SIGWINCH` and tells every viewer. It
always applies. Resizing an ended terminal does nothing.

Viewers can also ask for a size. When several viewers want different sizes,
the terminal takes the size of the viewer that typed last; a viewer alone
gets its size at once. The rule is in [PROTOCOL.md](PROTOCOL.md), "The size
rule".

### kill

    keel kill [--forget] ID

Ends the program: `SIGHUP` to its process group, then `SIGKILL` two seconds
later if anything in the group is still running. The terminal stays in the
list as ended, with its files.

    $ keel kill demo
    $ keel list
    instance 1796344376-63747
    k1796344376-2 alive 80x24 viewers=0 pid=64709 /private/tmp/keel-demo/work -- /bin/sh
    demo ended(129) 100x30 viewers=0 pid=64711 /private/tmp/keel-demo/work -- /bin/sh

129 is 128 + `SIGHUP`. `--forget` also removes the terminal from the list
and deletes its files, whether it was running or had ended.

### serve

    keel serve [--socket P] [--state-dir D] [--retention-days N]

Runs the owner in the foreground until it is killed. It logs to stderr. It
refuses to start when another owner is listening on the socket, and when
the socket path exists and is not a socket. A stale socket left by a dead
owner is removed. Normally launchd runs it (see [INSTALL.md](INSTALL.md)).

## History and the full-screen rule

The owner keeps the recent output of each terminal, so a viewer that
attaches late sees what was printed before. It keeps at most `KEEL_TAIL_MAX`
bytes (4 MiB by default) per terminal in memory, cutting old output from the
front, at a line start where it can.

It does not keep what a full-screen program draws. While the alternate
screen is on (`vim`, `less`, `htop` and most other full-screen programs turn
it on), output goes to viewers and is dropped. Only the sequences that
enter and leave the alternate screen are kept. So for a program that prints
`one`, draws a full screen, leaves it, and prints `three`, a late viewer is
replayed:

    one
    ESC[?1049h ESC[?1049l three

A viewer that attaches while a full-screen program is running gets the
alternate screen with the right modes but no picture. The owner then makes
the program redraw, by narrowing the terminal one column for a moment.

The owner also tracks terminal modes (cursor keys, mouse, bracketed paste,
the cursor's visibility and others) and the title, and replays the ones in
force, so a late viewer ends up in the same state as one that watched from
the start.

### Seeding a new terminal with old output

`start --history OLD-ID` starts a new terminal whose kept output begins with
an ended terminal's output, followed by a reset of the terminal modes and a
new line. The new program starts below the old lines. Once the new terminal
runs, the old terminal's files are deleted and it leaves the list.

    $ keel start --id demo2 --history demo -- /bin/sh
    demo2
    $ keel attach --replay-only demo2

which a terminal draws as the old lines, then the new shell's prompt:

    sh-3.2$ echo hello
    hello
    sh-3.2$
    sh-3.2$

It needs the old terminal's `.raw` file (`keel: no history for <id>`
otherwise), and the old terminal must have ended (`keel: history terminal
<id> is still running` otherwise). The files outlive the owner, so this
works after a restart too.

## Restarts

**A viewer restarting** (Emacs, or any client) changes nothing. The
terminals keep running under the owner; the client attaches again and is
replayed what it missed, within the cap.

**The owner restarting** (an upgrade, `launchctl bootout`, a crash, a
logout, a reboot) ends every terminal. When the owner exits, the programs
lose their terminal and get `SIGHUP`. launchd starts a new owner, which is
empty and has a new instance id. What comes back:

- the per-terminal files, for 14 days (see "Retention");
- nothing else. Programs, their shells and their state are gone.

A client that wants terminals back starts new ones, seeded with the old
output through `start --history`. The Emacs client below does this with `R`.

## Private files

Unless a terminal was started with `--no-file`, the owner writes two files
for it in `<state directory>/terminals/` (by default
`~/Library/Application Support/keel/terminals/`):

- `<id>.raw`: the terminal's kept output and size changes, in the frame
  format of the protocol. It grows up to `KEEL_FILE_MAX` (8 MiB by default)
  and is then rewritten from the in-memory tail.
- `<id>.meta`: one line of JSON with the command, directories, start and
  end times and the exit status.

The directory is mode 0700 and the files 0600, so only you can read them.

**These files hold whatever the terminal printed, including passwords,
tokens or keys that appeared on screen.** They stay on disk after the
program ends. To avoid them, start the terminal with `--no-file` (its
output is then kept only in memory, and nothing comes back after an owner
restart), end it with `keel kill --forget`, or delete the files yourself.

### Retention

The files of a terminal that ended more than 14 days ago are deleted, and
the terminal leaves the list. The owner checks when it starts and then
every hour. `serve --retention-days N` or `KEEL_RETENTION_DAYS` changes the
14 days. A running terminal is never deleted. Files left by an owner that
died go when they have not changed for that long.

## Environment variables and flags

| Name | Read by | Effect | Default |
|---|---|---|---|
| `--socket P`, `KEEL_SOCKET` | every command | the owner's socket | `~/Library/Application Support/keel/keel.sock` |
| `--state-dir D`, `KEEL_STATE_DIR` | `serve` | where the files go | `~/Library/Application Support/keel` |
| `--retention-days N`, `KEEL_RETENTION_DAYS` | `serve` | how long ended terminals' files stay; the variable wins | 14 |
| `KEEL_TAIL_MAX` | `serve`, per terminal | bytes of output kept in memory and replayed; at most 256 MiB | 4194304 (4 MiB) |
| `KEEL_FILE_MAX` | `serve`, per terminal | size at which a `.raw` file is rewritten; at least twice `KEEL_TAIL_MAX` | 8388608 (8 MiB) |
| `KEEL_RETENTION_SECS` | `serve` | retention in seconds, for tests; wins over both above | unset |

The owner reads the variables from its own environment, not the client's:
to change them under launchd, add an `EnvironmentVariables` dictionary to
the plist and restart the owner. The caps are read when each terminal
starts, so they apply to terminals started after the change. A value that
is not a positive number gives the default.

`--state-dir` and `KEEL_STATE_DIR` do not move the socket; set both when you
run a second owner.

## Troubleshooting

**`keel: cannot reach the owner at <path>: No such file or directory`** or
**`... Connection refused`**: no owner is listening there. Check
`launchctl print gui/$(id -u)/dev.stillness.keel` and
`~/Library/Logs/keel.log`, and that `KEEL_SOCKET` is not set to another
socket.

**My terminals are gone and the instance changed**: the owner restarted.
See "Restarts". The log shows a new `listening on` line each start.

**`keel: an owner is already listening on <path>`**: `serve` found an owner
on that socket. Use another `--socket` for a second owner.

**`keel: path must be shorter than SUN_LEN`**: the socket path is over 103
bytes. Use a shorter one.

**`keel: id in use`**: a terminal with that id is in the list, perhaps
ended. Pick another id or `keel kill --forget` the old one.

**`keel: no history for <id>`**: there is no `<id>.raw`. It was started
with `--no-file`, forgotten, or swept by retention.

**`keel: cannot start: too many open files (<n> of <limit> in use)`**: the
owner is short of file descriptors. Each running terminal holds four and
each viewer three. End or forget terminals you no longer need.

**`attach` shows no picture for a full-screen program**: expected; see the
full-screen rule. The program redraws on attach. Press a key the program
redraws on (Ctrl-L in many) if it does not.

**`attach` returned at once with status 0 when I piped input**: stdin
closed at the end of the pipe. Keep it open, for example `(echo cmd; sleep
1) | keel attach ID`, or use `keel write`.

## The Emacs client

The one client that exists today is the agent-sessions dashboard in the
`customize-agents` repository, in `emacs/agent-sessions/`:

- `agent-sessions-keel.el`: talks to the owner, shows each terminal in a
  ghostel buffer, and adopts terminals that are already running when Emacs
  starts.
- `agent-sessions-keel-layout.el`: split sets, the `C-b` keys, the chooser,
  and restarting.
- `agent-sessions-keel-move.el`: moves agents between tmux and keel.

Its design notes are in that directory's `CLAUDE.md`, section "The keel
backend". It connects to `KEEL_SOCKET` or the default socket, and starts
shells with `TERM=xterm-256color`.

What it adds on top of keel:

- **A dashboard** of every terminal, with the agent (Claude Code, Codex, Pi)
  running in it and its state. Each terminal has a buffer, shown or hidden,
  so hooks and messages reach it without a window.
- **Closing a buffer asks** whether to end the terminal too. The default,
  "n", only detaches: the terminal keeps running under the owner.
- **Split sets**: terminals split from each other with `C-b %` or `C-b "`
  stay together. The set and its layout are saved, and come back after an
  Emacs or owner restart.
- **`R` to restart**: after the owner restarted, the dashboard shows the
  lost terminals as not-running rows (`◌`). `R` on such a row starts a new
  terminal seeded with the old output (`start --history`) and resumes the
  agent's conversation in it; on a folder or repository heading it restarts
  every not-running row under it.

So after an Emacs restart the terminals are simply there again; after a
reboot they come back with `R`, with their old output on screen and the
agents resumed, but any shell state (running jobs, variables) is lost.
