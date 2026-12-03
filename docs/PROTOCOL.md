# keel protocol

## Transport

The owner listens on a Unix socket (mode 0600, readable by the user only). A
connection carries one request, sent as a single line of JSON ending in `\n`.
Every verb except `attach` is answered with one line of JSON and the owner
closes the connection. After `attach` the same connection turns into a binary
frame stream (see "attach and frames").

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
  `viewers`, `title`, `fullscreen`, `kept_bytes`, `file`.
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
- `id` is optional; without it the owner mints one (see "Ids and the
  instance id"). The reply always carries the id in use.
- The program leads its own session with the terminal as its controlling
  terminal. A program that cannot be executed still starts and ends at once
  with exit 127.

Errors: `"id in use"` (the table already has `id`, alive or ended),
`"no such directory"` (`cwd` is not a directory), `"empty command"`,
`"cannot start: <reason>"`.

## list

Every terminal in the table, alive or ended, oldest first.

    {"op":"list"}
    {"ok":true,"instance":"1796277471-26941","terminals":[{"id":"t1","alive":true,"exit":null,"cmd":["/bin/zsh","-l"],"start_dir":"/Users/me/src","cwd":"/Users/me/src","pid":26963,"cols":80,"rows":24,"viewers":0,"title":null,"fullscreen":false,"kept_bytes":1043,"file":null}]}

- `alive` is false once the program has ended; `exit` is then its status:
  the exit code, or 128 + the signal that ended it (129 after `SIGHUP`, 137
  after `SIGKILL`). It is `null` while the program runs.
- `start_dir` is the `cwd` given to `start`, as given. `cwd` is the same
  until the owner learns the current directory from the program.
- `pid` leads the terminal's process group.
- An ended terminal stays in the list until `kill` with `forget` removes it.

`list` has no errors of its own.

## write

Bytes for the program, as if typed. `b64` is standard base64 with padding.

    {"op":"write","id":"t1","b64":"bHMK"}
    {"ok":true}

A write to an ended terminal succeeds and does nothing.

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

A viewer sending `s` resizes the terminal. A reader sees a clean end of
stream (no bytes where a header would start) as the connection closing; a
header with fewer payload bytes than it claims is an error.

## resize

Written in Task N.

## kill

End the program: `SIGHUP` to its process group now, then `SIGKILL` to the
group two seconds later if the program has not ended. The reply comes at
once; `list` shows the terminal ended when the program has gone.

    {"op":"kill","id":"t1"}
    {"op":"kill","id":"t1","forget":true}
    {"ok":true}

With `forget` the terminal also leaves the table at once, whether it was
still running or had already ended. An ended terminal is not signalled
again: its pid may belong to another process by then.

Errors: `"no such terminal"`.

## The full-screen rule

Written in Task N.

## Ids and the instance id

A terminal's id is any string the client chose at `start`, or one the
owner minted: `k<secs>-<n>`, where `<secs>` is when the owner started (Unix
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

