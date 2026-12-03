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

Written in Task N.

## list

Written in Task N.

## write

Written in Task N.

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

Written in Task N.

## The full-screen rule

Written in Task N.

## Ids and the instance id

Written in Task N.

## Errors

A failed request gets one line, `{"ok":false,"error":"<message>"}`, and the
connection closes. The message is for people; clients should test only `ok`.
The blocking client in `src/client.rs` turns such a reply into an
`io::Error` carrying the message.

