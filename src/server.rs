//! The owner: a Unix socket, one thread per connection, and the table of
//! terminals.  See `docs/PROTOCOL.md`.

use crate::paths::Paths;
use crate::protocol::{self, ListReply, Request, StartReply, StartRequest};
use crate::terminal::{self, Shared};
use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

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
    counter: AtomicU64,
    #[allow(dead_code)]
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

    fn find(&self, id: &str) -> Option<Shared> {
        self.terminals.lock().unwrap().get(id).cloned()
    }
}

/// Make the state directory, bind the socket, and serve until the process
/// is killed.
pub fn serve(opts: Options) -> io::Result<()> {
    // SAFETY: umask only sets the process's file creation mask.
    unsafe { libc::umask(0o077) };
    make_private_dir(&opts.paths.state_dir)?;
    make_private_dir(&opts.paths.terminals_dir())?;
    let socket = opts.paths.socket.clone();
    if let Some(dir) = socket.parent() {
        fs::create_dir_all(dir)?;
    }
    if fs::symlink_metadata(&socket).is_ok() {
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
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("keel: accept: {e}");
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

/// Read one request line, answer it, close.
fn handle(server: Arc<Server>, stream: UnixStream) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let reply = match serde_json::from_str::<Request>(&line) {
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
        Request::Kill { id, forget } => kill(server, &id, forget),
        // Attach and resize are Task 5's.
        Request::Attach { .. } | Request::Resize { .. } => Err("unknown op".into()),
    }
}

fn start(server: &Server, req: StartRequest) -> Reply {
    if !Path::new(&req.cwd).is_dir() {
        return Err("no such directory".into());
    }
    if req.cmd.is_empty() {
        return Err("empty command".into());
    }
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
    let term = terminal::start(id.clone(), &req).map_err(|e| format!("cannot start: {e}"))?;
    table.insert(id.clone(), term);
    json_line(&StartReply { ok: true, id })
}

fn list(server: &Server) -> Reply {
    let terms: Vec<Shared> = server.terminals.lock().unwrap().values().cloned().collect();
    let mut infos: Vec<_> = terms
        .iter()
        .map(|t| {
            let t = t.lock().unwrap();
            (t.started, t.info(None))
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
        // The pump thread holds its own reference and finishes on its own.
        server.terminals.lock().unwrap().remove(id);
    }
    Ok(protocol::ok_line())
}
