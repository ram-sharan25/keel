# keel protocol

## Transport

The owner listens on a Unix socket (mode 0600, readable by the user only). A
connection carries one request, sent as a single line of JSON ending in `\n`.
Every verb except `attach` is answered with one line of JSON and the owner
closes the connection. After `attach` the same connection turns into a binary
frame stream (see "attach and frames").

The request line must arrive within 5 seconds of connecting and be at most
32 MiB long, newline included (room for a `write` that fills the whole
input queue). A connection that sends nothing in time is closed; a longer
line gets `"request too long"` and the connection closes.

A whole session as bytes, `>` from the client and `<` from the owner, with
`\n` for a newline and frames written as type, length and payload:

    > {"op":"start","id":"t1","cmd":["/bin/cat"],"cwd":"/tmp","cols":80,"rows":24}\n
    < {"ok":true,"id":"t1"}\n
    (the connection closes; a new one for each request)
    > {"op":"attach","id":"t1"}\n
    < {"ok":true,"id":"t1","alive":true,...}\n
    < 73 00 00 00 07 "[80,24]"        s: the size now
    < 72 00 00 00 00                  r: nothing kept, replay done
    > 69 00 00 00 03 "hi\n"           i: typed input
    < 6f 00 00 00 08 "hi\r\nhi\r\n"   o: the terminal echoes, then cat prints
    (the viewer closes its end; the program keeps running)

## Requests and replies

A request is a JSON object whose `op` is one of `start`, `list`, `write`,
`attach`, `resize`, `kill`. An unknown key in a request is an error, not
ignored, so a misspelt option fails loudly.

    {"op":"start","cmd":["zsh"],"cwd":"/tmp","cols":80,"rows":24}
    {"op":"list"}
    {"op":"write","id":"t1","b64":"bHMK"}
    {"op":"attach","id":"t1"}
    {"op":"resize","id":"t1","cols":100,"rows":30}
    {"op":"kill","id":"t1","forget":true}

`start` takes `cmd` (argv), `cwd`, `cols`, `rows`, and optionally `id`, `env`
(a string map), `file` (default `true`: keep an output file) and `history`.
`kill` takes an optional `forget` (default `false`).

Replies are one line, always with an `ok` boolean:

- `start` → `{"ok":true,"id":"t1"}`
- `list` → `{"ok":true,"instance":"...","terminals":[...]}`; each terminal has
  `id`, `alive`, `exit`, `cmd`, `start_dir`, `cwd`, `pid`, `cols`, `rows`,
  `viewers`, `title`, `fullscreen`, `kept_bytes`, `file`. The fields
  `fullscreen`, `kept_bytes` and `file` are diagnostic: for tests and
  tooling; an adapter may ignore them.
- `write`, `resize`, `kill` → `{"ok":true}`
- `attach` → `{"ok":true, ...terminal info...}` then frames.

## start

Start a program in a new terminal.

    {"op":"start","id":"t1","cmd":["/bin/zsh","-l"],"cwd":"/Users/me/src","env":{"PATH":"/usr/bin:/bin","TERM":"xterm-256color"},"cols":80,"rows":24}
    {"ok":true,"id":"t1"}

- `cmd` is the argv. A name without a slash is looked up in `env`'s `PATH`
  (or `/usr/bin:/bin` when `env` has none), not the owner's.
- `env` is the program's whole environment: the owner adds nothing and
  passes nothing of its own. A shell may add its own (`PWD`, `SHLVL`, `_`).
- Every signal starts at its default disposition, whatever the owner ignores.
- The program's file creation mask (umask) is the one the owner was started
  with. The owner runs with 077 for its own files and does not pass that on.
- `id` is optional; without it the owner mints one (see "Ids and the
  instance id"). The reply always carries the id in use.
- `history` names an old terminal (a valid id) whose `<old>.raw` seeds the
  new one: the old frames become the start of the new terminal's kept
  output and file, then the reset sequences (the ones that leave the
  alternate screen, the mouse, bracketed paste and the rest), a new line and
  the new size. The reset is wrapped in save and restore cursor (`ESC 7`,
  `ESC 8`), because `CSI r` and `CSI ? 1049 l` move the cursor and a new
  shell's erase-below would then wipe the old lines. After `ESC 8`, which
  also restores the saved character sets and attributes, come `ESC ( B`,
  `SI` and `CSI 0 m`, so a shell killed in line drawing does not leave the
  new one drawing line graphics. So a viewer replays the
  old output and the new program starts on the line below it, and the new
  terminal is not full-screen. The seed counts toward the caps like any
  bytes. Once the new terminal is running, the old `.raw` and `.meta` are
  deleted and the old terminal leaves the table if it was there (ended).
- The program leads its own session with the terminal as its controlling
  terminal. A program that cannot be executed still starts and ends at once
  with exit 127.

Errors: `"no history for <old>"` (`<old>.raw` does not exist),
`"history terminal <old> is still running"`, `"history is the new id"`,
`"bad id"` (`id` or `history` is not a valid id, see "Ids and the
instance id"), `"cwd must be absolute"`, `"bad size"` (`cols` or `rows` is
0), `"id in use"` (the table already has `id`, alive or ended), `"no such
directory"` (`cwd` is not a directory), `"empty command"`, `"cannot start:
<reason>"`, where the reason is `too many open files (<n> of <limit> in
use)` when the owner is short of descriptors (see "Open files").

## list

Every terminal in the table, alive or ended, oldest first.

    {"op":"list"}
    {"ok":true,"instance":"1796277471-26941","terminals":[{"id":"t1","alive":true,"exit":null,"cmd":["/bin/zsh","-l"],"start_dir":"/Users/me/src","cwd":"/Users/me/src","pid":26963,"cols":80,"rows":24,"viewers":0,"title":null,"fullscreen":false,"kept_bytes":1043,"file":null}]}

- `alive` is false once the program has ended; `exit` is then its status:
  the exit code, or 128 + the signal that ended it (129 after `SIGHUP`, 137
  after `SIGKILL`). It is `null` while the program runs.
- `start_dir` is the `cwd` given to `start`, as given. `cwd` is the
  program's current directory as the kernel reports it (so `/tmp` shows as
  `/private/tmp`); if that cannot be read, the last path the program sent
  with OSC 7 (`file://host/path`, as `/path`); else `start_dir`. Once the
  program has ended, `cwd` is the last directory read while it ran: the
  owner reads it with each burst of output (at most every 100 ms) and once a
  second while the program is silent.
- `pid` leads the terminal's process group.
- An ended terminal stays in the list until `kill` with `forget` removes it.

`list` has no errors of its own.

## write

Bytes for the program, as if typed. `b64` is standard base64 with padding.

    {"op":"write","id":"t1","b64":"bHMK"}
    {"ok":true}

The reply comes as soon as the bytes are queued, without waiting for the
program to read them. The owner writes each terminal's input to it in the
order it arrived (from `write` and from viewers' `i` frames alike), as fast
as the program reads. A program that is not reading (busy, stopped, or in
raw mode between reads) holds up only its own input: `list`, `kill`, other
writes and the program's output go on. Up to 16 MiB of input may wait; a
write that would pass that is refused whole with `"write failed: input
queue full"`.

A write to an ended terminal succeeds and does nothing, and input still
queued when the program ends is discarded.

Errors: `"bad base64"`, `"no such terminal"`, `"write failed: <reason>"`.

## attach and frames

After the `attach` reply line the connection carries frames in both
directions. A frame is one type byte, a big-endian `u32` payload length, then
the payload:

    'o' 0 0 0 3 'a' 'b' 'c'     an output frame carrying "abc"

| Type | Direction | Payload |
|---|---|---|
| `o` output | owner → viewer | raw terminal bytes |
| `s` size | both ways | JSON `[cols,rows]` |
| `t` title | owner → viewer | UTF-8 title |
| `r` replayed | owner → viewer | empty; everything before it is replay, everything after is live |
| `x` exit | owner → viewer | decimal exit status |
| `i` input | viewer → owner | bytes to write to the terminal |

A reader sees a clean end of stream (no bytes where a header would start)
as the connection closing; a header with fewer payload bytes than it claims
is an error. A payload is at most 16 MiB: a viewer that sends a header
claiming more is detached and its connection closed.

### The attach sequence

    {"op":"attach","id":"t1"}
    {"ok":true,"id":"t1","alive":true,...}      the reply: list's facts plus ok
    s [80,24]                                    the size where the kept output starts
    o ...  s [100,30]  o ...                     the kept output, 64 KiB at most each
    r                                            replay done
    t "my title"                                 only if the program has set a title
    x 0                                          only if the program has already ended
    o ...  s [100,30]  t ...  x 0                live, from here on

The reply line comes first and carries the same facts as a terminal in
`list` (its `viewers` does not yet count this viewer). Then the replay (see
"The full-screen rule" for its exact shape), `r`, and `x` with the exit
status when the program has already ended. After `r` every frame is
live: `o` as the program prints, `s` when the size changes (from any viewer
or the `resize` verb), `t` when the title changes, and `x` once when the
program ends. The owner does not close the connection after `x`; the viewer
does.

After `r` (and before `x`) the owner sends a `t` frame with the current
title when the program has set one, so a viewer that attaches later still
learns it; every later title change is broadcast as `t`.

### The redraw

When the program is in full-screen (see "The full-screen rule") at the
moment a viewer attaches, the owner asks it to repaint: the kept output
holds only the entry and exit of full-screen, so the screen itself must come
from the program. A program repaints when its size changes, so the owner sets
the pty one column narrower (`cols - 1`, nothing is done when `cols` is 1
or the program has ended), which raises SIGWINCH, and sets the real size back
as soon as the program prints its next output or after 100 ms, whichever
comes first (the program reads the size when it handles the signal, so the
narrow size must outlast the signal). Viewers are not told: no `s` frame is
sent for the hold, and `list` keeps reporting the real size. The repaint
arrives as ordinary live `o` frames, after `r`. A shell, which is not in
full-screen, is not asked.

Replay and joining the live stream happen in one step under the terminal's
lock, so the viewer sees every byte the program printed exactly once: no
byte is missing between the replay and the live output, and none appears in
both.

From the viewer, `i` is input, queued for the program as `write` queues it
(see "write"; input past the 16 MiB limit is dropped), and `s`
asks for a size (see "The size rule"). Other frame types from a viewer are
ignored. Frames may follow the request line at once, without waiting for
the reply. When the viewer closes its end, it is detached.

Attaching to an id not in the table gets the error reply
`"no such terminal"` and the connection closes.

### The queue limit

Each viewer has a queue of frames not yet written to its socket, replay
included. A viewer that stops reading lets its queue grow; when a frame
would take it past 16 MiB plus the kept-output cap (see "Caps"), the owner
drops the viewer and closes its connection. The cap is added so that a
viewer attaching to a full tail has 16 MiB of room for live output while it
reads the replay, whatever the cap is set to. A dropped viewer may still read what its socket already holds,
then sees the end of stream. The program is never slowed by a viewer's
reading, and a viewer's input never blocks the owner (see "write").

### The size rule

Several viewers may want different sizes. The terminal takes the size of
the viewer that typed last:

- A size from the `resize` verb always applies.
- A size with 0 columns or rows from a viewer is ignored.
- A size from a viewer applies when nobody has typed yet, when that viewer
  typed last, or when it is the only viewer.
- Otherwise the size is remembered for that viewer and applied when it next
  types (before its input is written), making it the last typist.
- A viewer that detaches is forgotten, with its remembered size; if it was
  the last typist, nobody is until someone types.

A size that is the current size changes nothing and sends no `s` frame.

## resize

Set the terminal's size, as if the user resized it. Every attached viewer
gets an `s` frame and the program gets `SIGWINCH`.

    {"op":"resize","id":"t1","cols":100,"rows":30}
    {"ok":true}

It always applies, whoever typed last (see "The size rule"). Resizing an
ended terminal succeeds and does nothing.

Errors: `"bad size"` (`cols` or `rows` is 0), `"no such terminal"`,
`"resize failed: <reason>"`.

## kill

End the program: `SIGHUP` to its process group now, then `SIGKILL` to the
group two seconds later if anything in it is still running, the program
itself or a job it left behind that ignores `SIGHUP`. The reply comes at
once; `list` shows the terminal ended when the program has gone.

    {"op":"kill","id":"t1"}
    {"op":"kill","id":"t1","forget":true}
    {"ok":true}

With `forget` the terminal also leaves the table at once, whether it was
still running or had already ended, and its `.raw` and `.meta` are deleted
(see "Files"). An ended terminal is not signalled
again: its pid may belong to another process by then. For the same reason
the late `SIGKILL` is skipped when, by then, the program has been collected
and its pid belongs to a new process (the system never reuses a pid while
a process group of that number still has members, so the old group is
gone).

Errors: `"no such terminal"`.

## The full-screen rule

The owner keeps the output a late viewer needs to see the terminal as the
program left it, but not the redraws of a full-screen program, which only
matter until the next redraw. While the alternate screen is on (`?1049h`,
`?1047h` or `?47h`), output is passed to viewers and not kept. The
sequence that enters it and the one that leaves it are kept, each as its
own piece, even when they arrive in the same read as screen bytes. So for a
program that prints `one`, enters the alternate screen, draws, leaves it,
and prints `three`, the kept output is

    one\r\n ESC[?1049h ESC[?1049l three\r\n

The owner notes, as the output passes, a fixed set of modes: application
cursor keys (`?1`), keypad mode (`ESC =`), autowrap (`?7`), the alternate
screen, the mouse modes (`?9`, `?1000`, `?1002`, `?1003`, `?1005`, `?1006`,
`?1015`, `?1016`), focus events (`?1004`), bracketed paste (`?2004`), the
cursor's visibility (`?25`) and the kitty keyboard stack (`CSI > n u`). It
also notes the title (OSC 0 and 2; `list`'s `title` and the `t` frame) and
the directory (OSC 7). A full reset (RIS, `ESC c`, which `reset` sends)
sets every noted mode back to off, the alternate screen included, so output
after it is kept again even when the program that entered full-screen never
left it. A soft reset (DECSTR, `CSI ! p`) shows the cursor and puts the
cursor keys and keypad back to normal. `list`'s `fullscreen` says whether
the alternate screen is on now.

A replay has this shape:

1. `s` with the size the terminal had where the kept output starts.
2. When modes were set before the kept output starts (the cut, below,
   dropped the bytes that set them): one `o` with the sequences that set
   them.
3. The kept output as `o` frames of at most 64 KiB, with an `s` frame at
   each point where the terminal's size changed, ending with the current
   size.
4. When the modes the replay's bytes leave a viewer in differ from the
   modes in force now: one `o` with the sequences that change just the ones
   that differ. Modes a full-screen program set after entering it are in no
   kept byte, whether it is still in full-screen or has left it with them
   still on, so this is how a viewer gets them.
5. `r`.

When nothing is kept, the replay is `s` with the current size, an `o` with
the current modes when any are set, and `r`.

A viewer that attaches while the alternate screen is on therefore gets the
alternate screen with the right modes and no picture: the program draws
again when it next redraws.

## Files

Unless `start` says `"file":false`, the owner keeps two files per terminal
in `<state-dir>/terminals/`, both mode 0600 (the directory is 0700):

- `<id>.raw`, created when the terminal starts and never overwritten (a
  `start` whose id already has a `.raw` fails with `cannot start: File
  exists`). It holds frames in the encoding of the attach stream, a type
  byte, a big-endian u32 length and the payload: an `s` frame with the size
  at the start, then each kept `o` segment and each size change as an `s`
  frame, in order. It is what the replay would have been with no cap, under
  the same full-screen rule: bytes drawn between `?1049h` and `?1049l` are
  not in it. A reader that finds a frame cut short at the end of the file
  (the owner died mid-write) stops there.
- `<id>.meta`, one JSON object: `id`, `cmd`, `start_dir`, `cwd` (`start_dir`
  until the program ends, then the `cwd` `list` reports), `started` (epoch seconds), and `ended` and `exit`,
  which are `null` until the program ends and are final before `list` says
  `alive:false`.

`list` reports `file` as the path of the `.raw`, or `null` for a terminal
started with `"file":false`. The files are not removed when the program
ends. `kill` with `forget` deletes them, and `start` with `history` deletes
the old terminal's; the rest go by "Retention".

The file's cap is `KEEL_FILE_MAX` bytes (default 8388608, 8 MiB; read when
each terminal starts; a value that is not a positive number gives the
default), raised to twice the tail cap if that is larger. When an append
takes the file past the cap, the owner writes the tail's replay frames (as
an attach would send them, first `s`, then the modes in force, then the
tail with its size changes) to `<id>.raw.tmp` and renames it over `<id>.raw`.
So the file holds between one tail and the cap plus one segment, and what
the owner would replay now is always the end of it. If a write to the file
fails, the owner logs it, stops writing that terminal's file and carries on.

When the program ends, the owner rewrites the file once more from the tail,
so it holds exactly the replay, and lets go of the tail in memory; a viewer
that attaches to the ended terminal is replayed from the file (the same
frames it would have had from memory). If that rewrite fails, the tail stays
in memory. A terminal with no file keeps its tail in memory until it is
forgotten or swept.

## Retention

A sweep runs when the owner starts and every hour. It deletes the `.raw`
and `.meta` of every terminal whose `.meta` says it ended more than the
retention ago, and takes that terminal out of the table, so `list` no
longer shows it. A terminal that is running is never swept. A `.raw` whose
`.meta` is missing, or whose `.meta` has no end (an owner died with it) and
that no running terminal owns, goes when its last change is older than the
retention. A terminal started with `"file":false` has no `.meta`; it leaves
the table, and its tail leaves memory, when it ended more than the retention
ago. The retention is 14 days: `serve --retention-days N` sets it,
`KEEL_RETENTION_DAYS` overrides the flag, and `KEEL_RETENTION_SECS` (for
tests) overrides both and makes the sweep run every half retention, at
least every second.

## Caps

The kept output is a tail of at most `KEEL_TAIL_MAX` bytes, an environment
variable read by the owner when each terminal starts (default 4194304, that
is 4 MiB; at most 256 MiB; a value that is not a positive number gives the
default). When output takes the tail past the cap, the front is cut: the
cut moves forward to just after the next newline when one lies within 4096
bytes, so the tail usually starts at the start of a line. The sizes and
modes before the cut are not lost: the size at the cut is the replay's
first `s`, and the modes in force there are its first `o`. `list`'s
`kept_bytes` is the tail's length now.

The other limits, for reference: a frame's payload is at most 16 MiB, a
request line at most 32 MiB, the input queue 16 MiB, and a viewer's queue
16 MiB plus the tail cap (see "The queue limit").

### Open files

When it starts, the owner raises its own open-files soft limit as far as
macOS allows (the hard limit, else `kern.maxfilesperproc`, else 10240);
launchd starts jobs at 256, which held about 60 terminals. The programs it
starts get back the soft limit the owner was started with. A running
terminal holds four descriptors (the pty, a copy for reading, a copy for
writing, its `.raw`), a viewer three; an ended terminal holds none. The
owner keeps 16 free for connections: a `start` that would leave fewer is
refused with `"cannot start: too many open files (<n> of <limit> in use)"`,
and an `attach` with `"too many open files (<n> of <limit> in use)"`, so
`list` and `kill` still answer. A connection the owner cannot serve for
want of a descriptor gets the same error line rather than a silent close.

## Ids and the instance id

A terminal's id is one the client chose at `start`, or one the owner
minted. A chosen id names the terminal's files in the state directory, so
it must be a plain file name: 1 to 128 characters from `A-Z`, `a-z`, `0-9`,
`.`, `_` and `-`, not starting with `.`; any other id gets `"bad id"`. A
minted id is `k<secs>-<n>`, where `<secs>` is when the owner started (Unix
seconds) and `<n>` counts up from 1. An owner never mints the same id twice,
even after a terminal is forgotten, and skips a minted id a client already
chose. Ids are only unique within one owner's table.

`instance` in the `list` reply is `<secs>-<pid>` of the owner process. It is
the same for every reply of one owner and differs when the owner restarts,
so a client that sees it change knows the owner restarted empty and that
every terminal it knew is gone.

## Errors

A line that is not a request gets `"unknown op"` when `op` is missing or
names no verb, and `"bad request: <detail>"` when the verb is known but its
fields are wrong (a missing field, a wrong type, an unknown key).

A failed request gets one line, `{"ok":false,"error":"<message>"}`, and the
connection closes. The message is for people; clients should test only `ok`.
The blocking client in `src/client.rs` turns such a reply into an
`io::Error` carrying the message.

