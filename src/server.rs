//! The owner: a Unix socket, one thread per connection, and the table of
//! terminals.  See `docs/PROTOCOL.md`.

use crate::paths::Paths;
use crate::history::{HistoryFile, Meta};
use crate::protocol::{self, ListReply, Request, StartReply, StartRequest};
use crate::pty::Size;
use crate::terminal::{self, Shared, VIEWER_CLOSED};
use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long a new connection has to send its request line.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Descriptors kept free for connections: a start or an attach that would
/// leave fewer is refused, so `list` and `kill` still answer.
const FD_RESERVE: u64 = 16;

/// Descriptors a start holds for a moment (the pty, its two copies, the
/// spawn's pipe, the file and the `.meta` being written).
const FD_START: u64 = 8;

/// Descriptors a viewer holds: its socket and two copies of it.
const FD_ATTACH: u64 = 3;

/// The refusal when fewer than `need` descriptors (plus the reserve) are
/// free; `None` when there are enough or they cannot be counted.
fn short_of_files(need: u64) -> Option<String> {
    let (open, limit) = crate::pty::open_files().ok()?;
    (open + need + FD_RESERVE > limit).then(|| too_many_files(open, limit))
}

fn too_many_files(open: u64, limit: u64) -> String {
    format!("too many open files ({open} of {limit} in use)")
}

/// "too many open files" for EMFILE and ENFILE, else the error as it is.
fn describe(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::EMFILE | libc::ENFILE) => match crate::pty::open_files() {
            Ok((open, limit)) => too_many_files(open, limit),
            Err(_) => "too many open files".into(),
        },
        _ => e.to_string(),
    }
}

/// `KEEL_RETENTION_SECS` (tests), else `KEEL_RETENTION_DAYS`, else the flag.
fn retention(opts: &Options) -> Duration {
    let env = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    match (env("KEEL_RETENTION_SECS"), env("KEEL_RETENTION_DAYS")) {
        (Some(secs), _) => Duration::from_secs(secs),
        (None, Some(days)) => Duration::from_secs(days.saturating_mul(86400)),
        _ => Duration::from_secs(opts.retention_days.saturating_mul(86400)),
    }
}

pub struct Options {
    pub paths: Paths,
    pub retention_days: u64,
}

pub struct Server {
    terminals: Mutex<BTreeMap<String, Shared>>,
    /// Differs every time the owner starts, so a client can tell an owner
    /// that restarted empty from the one it knew.
    pub instance: String,
    start_secs: u64,
    /// How long an ended terminal's files are kept.
    retention: Duration,
    counter: AtomicU64,
    opts: Options,
}

impl Server {
    pub fn new(opts: Options) -> Server {
        let start_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Server {
            terminals: Mutex::new(BTreeMap::new()),
            instance: format!("{}-{}", start_secs, std::process::id()),
            start_secs,
            retention: retention(&opts),
            counter: AtomicU64::new(0),
            opts,
        }
    }

    /// `k<start-epoch-secs>-<n>`: never repeated within one owner, and
    /// unlike any id an earlier owner minted unless both started in the same
    /// second.
    fn mint_id(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        format!("k{}-{}", self.start_secs, n)
    }

    /// Delete the files of every terminal that ended more than the
    /// retention ago (and its table entry), then any `.raw` nothing
    /// describes that has not been touched for as long, then the table entry
    /// of every terminal, with a file or without, that ended that long ago.
    /// Never touches a terminal that is running.
    pub fn sweep(&self) {
        let dir = self.opts.paths.terminals_dir();
        let Ok(entries) = fs::read_dir(&dir) else { return };
        let now = SystemTime::now();
        let age = |secs: u64| now.duration_since(UNIX_EPOCH + Duration::from_secs(secs)).unwrap_or_default();
        let mtime_age = |p: &Path| {
            fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok()).unwrap_or_default()
        };
        let remove = |id: &str| {
            let _ = fs::remove_file(dir.join(format!("{id}.raw")));
            let _ = fs::remove_file(dir.join(format!("{id}.meta")));
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let (Some(stem), Some(ext)) = (path.file_stem().and_then(|s| s.to_str()), path.extension()) else {
                continue;
            };
            let id = stem.to_string();
            if ext == "meta" {
                let meta = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Meta>(&b).ok());
                let old = match meta.and_then(|m| m.ended) {
                    Some(ended) => age(ended) > self.retention,
                    // An owner that died took the end with it: judge by the file.
                    None => !self.alive(&id) && mtime_age(&dir.join(format!("{id}.raw"))) > self.retention,
                };
                if !old {
                    continue;
                }
                let mut table = self.terminals.lock().unwrap();
                if let Some(term) = table.get(&id).cloned() {
                    let mut t = term.lock().unwrap();
                    if !t.ended() {
                        continue;
                    }
                    t.forget_files();
                    drop(t);
                    table.remove(&id);
                }
                remove(&id);
            } else if ext == "raw" && !dir.join(format!("{id}.meta")).exists() && mtime_age(&path) > self.retention {
                let _ = fs::remove_file(&path);
            }
        }
        // A terminal with no file has no `.meta` to be found by.
        self.terminals.lock().unwrap().retain(|_, term| {
            let mut t = term.lock().unwrap();
            let old = t.ended_at.is_some_and(|at| now.duration_since(at).unwrap_or_default() > self.retention);
            if old {
                t.forget_files();
            }
            !old
        });
    }

    fn alive(&self, id: &str) -> bool {
        self.find(id).is_some_and(|t| !t.lock().unwrap().ended())
    }

    fn find(&self, id: &str) -> Option<Shared> {
        self.terminals.lock().unwrap().get(id).cloned()
    }
}

/// Make the state directory, bind the socket, and serve until the process
/// is killed.
pub fn serve(opts: Options) -> io::Result<()> {
    // The owner's files are private; the programs it starts get the mask the
    // owner was started with, as they would in any other terminal.
    // SAFETY: umask only sets the process's file creation mask.
    let started_with = unsafe { libc::umask(0o077) };
    crate::pty::set_child_umask(started_with);
    // launchd starts jobs with a soft limit of 256 open files, about 60
    // terminals; programs get the limit the owner started with.
    match crate::pty::raise_open_files() {
        Ok(limit) => eprintln!("keel: open files limit {limit}"),
        Err(e) => eprintln!("keel: cannot raise the open files limit: {e}"),
    }
    make_private_dir(&opts.paths.state_dir)?;
    make_private_dir(&opts.paths.terminals_dir())?;
    let socket = opts.paths.socket.clone();
    if let Some(dir) = socket.parent() {
        fs::create_dir_all(dir)?;
    }
    if let Ok(meta) = fs::symlink_metadata(&socket) {
        // Only a stale socket is removed: a typo'd path must not cost a file.
        if !meta.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", socket.display()),
            ));
        }
        if UnixStream::connect(&socket).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("an owner is already listening on {}", socket.display()),
            ));
        }
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, Permissions::from_mode(0o600))?;
    eprintln!("keel: listening on {}", socket.display());
    let server = Arc::new(Server::new(opts));
    // Hourly; when a test shortens the retention, twice per retention.
    let every = if std::env::var("KEEL_RETENTION_SECS").is_ok() {
        (server.retention / 2).max(Duration::from_secs(1))
    } else {
        Duration::from_secs(3600)
    };
    let sweeper = server.clone();
    std::thread::Builder::new().name("sweep".into()).spawn(move || loop {
        sweeper.sweep();
        std::thread::sleep(every);
    })?;
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("keel: accept: {e}");
                // Out of descriptors: wait for some to free rather than spin.
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        let server = server.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("conn".into())
            .spawn(move || handle(server, stream))
        {
            eprintln!("keel: cannot start a connection thread: {e}");
        }
    }
    Ok(())
}

fn make_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, Permissions::from_mode(0o700))
}

/// Read one request line, answer it, close; or, for `attach`, serve the
/// viewer until it goes.
fn handle(server: Arc<Server>, stream: UnixStream) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            let _ = (&stream).write_all(protocol::error_line(&describe(&e)).as_bytes());
            return;
        }
    });
    // A client that connects and sends nothing, or sends a line without end,
    // must not hold a thread or memory for long.
    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
    let mut line = String::new();
    if reader.by_ref().take(protocol::LINE_MAX as u64).read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    if !line.ends_with('\n') && line.len() == protocol::LINE_MAX {
        let _ = (&stream).write_all(protocol::error_line("request too long").as_bytes());
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }
    let _ = stream.set_read_timeout(None);
    let reply = match serde_json::from_str::<Request>(&line) {
        Ok(Request::Attach { id }) => return attach(&server, &id, stream, reader),
        Ok(request) => dispatch(&server, request),
        Err(e) => Err(bad_request(&line, e)),
    };
    let line = reply.unwrap_or_else(|msg| protocol::error_line(&msg));
    let _ = (&stream).write_all(line.as_bytes());
}

/// "unknown op" when `op` names no verb, else what serde found wrong.
fn bad_request(line: &str, e: serde_json::Error) -> String {
    const OPS: [&str; 6] = ["start", "list", "write", "attach", "resize", "kill"];
    let op = serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|v| v.get("op").and_then(|op| op.as_str()).map(str::to_string));
    match op {
        Some(op) if OPS.contains(&op.as_str()) => format!("bad request: {e}"),
        _ => "unknown op".to_string(),
    }
}

type Reply = Result<String, String>;

fn json_line<T: serde::Serialize>(value: &T) -> Reply {
    let mut line = serde_json::to_string(value).map_err(|e| e.to_string())?;
    line.push('\n');
    Ok(line)
}

fn dispatch(server: &Server, request: Request) -> Reply {
    match request {
        Request::Start(req) => start(server, req),
        Request::List => list(server),
        Request::Write { id, b64 } => write(server, &id, &b64),
        Request::Resize { id, cols, rows } => resize(server, &id, Size { cols, rows }),
        Request::Kill { id, forget } => kill(server, &id, forget),
        Request::Attach { .. } => unreachable!("attach is served by handle"),
    }
}

/// An id names the terminal's files under the state directory, so it is a
/// plain file name: 1 to 128 of `A-Z a-z 0-9 . _ -`, not starting with `.`.
pub fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && !id.starts_with('.')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn start(server: &Server, req: StartRequest) -> Reply {
    if [&req.id, &req.history].iter().any(|id| id.as_deref().is_some_and(|id| !valid_id(id))) {
        return Err("bad id".into());
    }
    if !Path::new(&req.cwd).is_absolute() {
        return Err("cwd must be absolute".into());
    }
    if req.cols == 0 || req.rows == 0 {
        return Err("bad size".into());
    }
    if !Path::new(&req.cwd).is_dir() {
        return Err("no such directory".into());
    }
    if req.cmd.is_empty() {
        return Err("empty command".into());
    }
    let seed = match &req.history {
        Some(old) => {
            let path = server.opts.paths.terminals_dir().join(format!("{old}.raw"));
            if !path.is_file() {
                return Err(format!("no history for {old}"));
            }
            Some(HistoryFile::read_frames(&path).map_err(|e| format!("no history for {old}: {e}"))?)
        }
        None => None,
    };
    // The table stays locked from the id check to the insert, so two starts
    // with one id cannot both win.
    let mut table = server.terminals.lock().unwrap();
    let id = match &req.id {
        Some(id) if table.contains_key(id) => return Err("id in use".into()),
        Some(id) => id.clone(),
        None => loop {
            let id = server.mint_id();
            if !table.contains_key(&id) {
                break id;
            }
        },
    };
    if let Some(old) = &req.history {
        // A running terminal's file is still being written.
        if let Some(t) = table.get(old) {
            if !t.lock().unwrap().ended() {
                return Err(format!("history terminal {old} is still running"));
            }
        }
        if *old == id {
            return Err("history is the new id".into());
        }
    }
    if let Some(msg) = short_of_files(FD_START) {
        return Err(format!("cannot start: {msg}"));
    }
    let term = terminal::start(id.clone(), &req, &server.opts.paths.terminals_dir(), seed.as_deref())
        .map_err(|e| format!("cannot start: {}", describe(&e)))?;
    table.insert(id.clone(), term);
    // The old terminal's output now lives in the new one.
    if let Some(old) = &req.history {
        if let Some(t) = table.remove(old) {
            t.lock().unwrap().forget_files();
        }
        let dir = server.opts.paths.terminals_dir();
        let _ = fs::remove_file(dir.join(format!("{old}.raw")));
        let _ = fs::remove_file(dir.join(format!("{old}.meta")));
    }
    json_line(&StartReply { ok: true, id })
}

fn list(server: &Server) -> Reply {
    let terms: Vec<Shared> = server.terminals.lock().unwrap().values().cloned().collect();
    let mut infos: Vec<_> = terms
        .iter()
        .map(|t| {
            let t = t.lock().unwrap();
            (t.started, t.info())
        })
        .collect();
    infos.sort_by_key(|(started, _)| *started);
    json_line(&ListReply {
        ok: true,
        instance: server.instance.clone(),
        terminals: infos.into_iter().map(|(_, info)| info).collect(),
    })
}

fn write(server: &Server, id: &str, b64: &str) -> Reply {
    let bytes = protocol::b64decode(b64).ok_or("bad base64")?;
    let term = server.find(id).ok_or("no such terminal")?;
    let result = term.lock().unwrap().write(&bytes);
    result.map_err(|e| format!("write failed: {e}"))?;
    Ok(protocol::ok_line())
}

fn kill(server: &Server, id: &str, forget: bool) -> Reply {
    let term = server.find(id).ok_or("no such terminal")?;
    term.lock().unwrap().kill();
    if forget {
        term.lock().unwrap().forget_files();
        // The pump thread holds its own reference and finishes on its own.
        server.terminals.lock().unwrap().remove(id);
    }
    Ok(protocol::ok_line())
}

fn resize(server: &Server, id: &str, size: Size) -> Reply {
    if size.cols == 0 || size.rows == 0 {
        return Err("bad size".into());
    }
    let term = server.find(id).ok_or("no such terminal")?;
    let result = term.lock().unwrap().resize_from(None, size);
    result.map_err(|e| format!("resize failed: {e}"))?;
    Ok(protocol::ok_line())
}

/// The reply line, then frames: a writer thread sends the viewer's queue to
/// the socket while this thread reads the viewer's `i` and `s` frames.
/// `reader` may already hold frames sent right behind the request line.
fn attach(server: &Server, id: &str, stream: UnixStream, mut reader: BufReader<UnixStream>) {
    let Some(term) = server.find(id) else {
        let _ = (&stream).write_all(protocol::error_line("no such terminal").as_bytes());
        return;
    };
    let refuse = |msg: &str| {
        let _ = (&stream).write_all(protocol::error_line(msg).as_bytes());
    };
    if let Some(msg) = short_of_files(FD_ATTACH) {
        return refuse(&msg);
    }
    let out = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => return refuse(&describe(&e)),
    };
    let info = term.lock().unwrap().info();
    let mut reply = match serde_json::to_value(info) {
        Ok(v) => v,
        Err(_) => return,
    };
    reply["ok"] = true.into();
    if (&stream).write_all(format!("{reply}\n").as_bytes()).is_err() {
        return;
    }
    let (tx, rx) = mpsc::channel();
    let queued = Arc::new(AtomicUsize::new(0));
    let (viewer, fullscreen) = {
        let mut t = term.lock().unwrap();
        (t.attach(tx, queued.clone()), t.fullscreen())
    };
    if fullscreen {
        terminal::Terminal::request_redraw(&term);
    }
    let writer = std::thread::Builder::new()
        .name("viewer".into())
        .spawn(move || write_frames(out, rx, queued));
    if writer.is_err() {
        term.lock().unwrap().detach(viewer);
        return;
    }
    while let Ok(Some(frame)) = protocol::read_frame(&mut reader) {
        let mut t = term.lock().unwrap();
        // A failed write or resize is the program's trouble, not the viewer's.
        let _ = match frame.kind {
            protocol::INPUT => t.input(viewer, &frame.payload),
            protocol::SIZE => match protocol::parse_size(&frame.payload) {
                Some(size) if size.cols > 0 && size.rows > 0 => t.resize_from(Some(viewer), size),
                _ => Ok(()),
            },
            _ => Ok(()),
        };
    }
    term.lock().unwrap().detach(viewer);
}

/// Drain a viewer's queue into its socket until the terminal lets go of the
/// viewer, the socket fails, or the owner drops the viewer for falling too
/// far behind; then close the socket, which also ends the reading thread.
fn write_frames(mut stream: UnixStream, rx: Receiver<Vec<u8>>, queued: Arc<AtomicUsize>) {
    // A viewer that stops reading blocks the write; the timeout lets the
    // writer look for the closed mark now and then.
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let closed = || queued.load(Ordering::SeqCst) & VIEWER_CLOSED != 0;
    'frames: while let Ok(frame) = rx.recv() {
        let mut rest = &frame[..];
        while !rest.is_empty() {
            if closed() {
                break 'frames;
            }
            match stream.write(rest) {
                Ok(0) => break 'frames,
                Ok(n) => rest = &rest[n..],
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => break 'frames,
            }
        }
        queued.fetch_sub(frame.len(), Ordering::SeqCst);
    }
    let _ = stream.shutdown(Shutdown::Both);
}
