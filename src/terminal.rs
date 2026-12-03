//! One program in a pseudo-terminal, as the owner holds it: its facts, the
//! output kept so far, and the viewers its output goes to.  A pump thread
//! per terminal reads the pty and, under the terminal's lock, keeps the
//! bytes and hands them to every viewer, so a viewer added under the same
//! lock sees each byte exactly once.

use crate::protocol::{self, StartRequest, TerminalInfo};
use crate::pty::{self, Size};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// How much the pump reads from the pty at once, and the largest `o` frame
/// of a replay.
const CHUNK: usize = 64 * 1024;

/// A viewer with more than this many bytes queued and not yet written to
/// its socket is dropped.
pub const VIEWER_QUEUE_MAX: usize = 16 * 1024 * 1024;

/// Set in a viewer's `queued` when the owner drops it; its writer thread
/// sees it, stops writing and closes the socket.
pub const VIEWER_CLOSED: usize = 1 << (usize::BITS - 1);

/// An attached viewer: frames for it go into `tx`; a writer thread drains
/// them into its socket and subtracts each frame's length from `queued`.
pub struct Viewer {
    pub id: u64,
    pub tx: Sender<Vec<u8>>,
    pub queued: Arc<AtomicUsize>,
}

impl Viewer {
    fn send(&self, frame: Vec<u8>) -> bool {
        self.queued.fetch_add(frame.len(), Ordering::SeqCst);
        self.tx.send(frame).is_ok()
    }
}

pub struct Terminal {
    pub id: String,
    pub cmd: Vec<String>,
    pub start_dir: PathBuf,
    child: pty::Child,
    pub size: Size,
    pub started: SystemTime,
    pub exit: Option<i32>,
    pub ended_at: Option<SystemTime>,
    viewers: Vec<Viewer>,
    next_viewer: u64,
    /// The viewer that typed last; its size wins among several viewers.
    last_typist: Option<u64>,
    /// Sizes other viewers asked for, applied when they next type.
    wanted: BTreeMap<u64, Size>,
    /// Every byte the program printed (a capped tail from Task 8).
    pub kept: Vec<u8>,
    pub title: Option<String>,
}

pub type Shared = Arc<Mutex<Terminal>>;

/// Spawn `req.cmd` and start the pump thread that reads it.
pub fn start(id: String, req: &StartRequest) -> io::Result<Shared> {
    let start_dir = PathBuf::from(&req.cwd);
    let size = Size { cols: req.cols, rows: req.rows };
    let child = pty::spawn(&req.cmd, &start_dir, &req.env, size)?;
    let reader = std::fs::File::from(child.master.try_clone()?);
    let term = Arc::new(Mutex::new(Terminal {
        id,
        cmd: req.cmd.clone(),
        start_dir,
        child,
        size,
        started: SystemTime::now(),
        exit: None,
        ended_at: None,
        viewers: Vec::new(),
        next_viewer: 0,
        last_typist: None,
        wanted: BTreeMap::new(),
        kept: Vec::new(),
        title: None,
    }));
    let pumped = term.clone();
    std::thread::Builder::new()
        .name("pump".into())
        .spawn(move || pump(pumped, reader))?;
    Ok(term)
}

/// Read the pty until it ends, then reap the program and say so.
fn pump(term: Shared, mut reader: std::fs::File) {
    let mut buf = vec![0u8; CHUNK];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut t = term.lock().unwrap();
                t.kept.extend_from_slice(&buf[..n]);
                t.broadcast(&protocol::encode(protocol::OUTPUT, &buf[..n]));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // macOS reports the end as a zero read, Linux as EIO.
            Err(_) => break,
        }
    }
    let pid = term.lock().unwrap().child.pid;
    let code = pty::reap(pid).unwrap_or(-1);
    let mut t = term.lock().unwrap();
    t.exit = Some(code);
    t.ended_at = Some(SystemTime::now());
    t.broadcast(&protocol::encode(protocol::EXIT, code.to_string().as_bytes()));
}

impl Terminal {
    pub fn ended(&self) -> bool {
        self.exit.is_some()
    }

    /// Add a viewer.  The caller holds the lock, so the pump cannot run in
    /// between: the viewer gets `s`, the kept output, `r` (and `x` if the
    /// program has ended), then every live frame, each byte exactly once.
    /// `queued` is shared with the writer thread that drains `tx`.
    pub fn attach(&mut self, tx: Sender<Vec<u8>>, queued: Arc<AtomicUsize>) -> u64 {
        self.next_viewer += 1;
        let viewer = Viewer { id: self.next_viewer, tx, queued };
        let mut frames = vec![protocol::encode(protocol::SIZE, &protocol::size_payload(self.size))];
        frames.extend(self.kept.chunks(CHUNK).map(|c| protocol::encode(protocol::OUTPUT, c)));
        frames.push(protocol::encode(protocol::REPLAYED, b""));
        if let Some(code) = self.exit {
            frames.push(protocol::encode(protocol::EXIT, code.to_string().as_bytes()));
        }
        // A writer cannot have gone yet; if it has, the next broadcast drops it.
        for frame in frames {
            viewer.send(frame);
        }
        self.viewers.push(viewer);
        self.next_viewer
    }

    /// Forget a viewer, its wanted size, and its claim as the last typist.
    pub fn detach(&mut self, viewer: u64) {
        self.viewers.retain(|v| v.id != viewer);
        self.wanted.remove(&viewer);
        if self.last_typist == Some(viewer) {
            self.last_typist = None;
        }
    }

    /// Hand `frame` to every viewer.  A viewer whose writer has gone, or
    /// whose queue would pass `VIEWER_QUEUE_MAX`, is dropped: its sender
    /// goes with it and its writer is told to close the socket.
    fn broadcast(&mut self, frame: &[u8]) {
        self.viewers.retain(|v| {
            let queued = v.queued.load(Ordering::SeqCst) & !VIEWER_CLOSED;
            if queued + frame.len() > VIEWER_QUEUE_MAX {
                v.queued.fetch_or(VIEWER_CLOSED, Ordering::SeqCst);
                return false;
            }
            v.send(frame.to_vec())
        });
    }

    /// Bytes a viewer typed.  That viewer becomes the last typist, and a
    /// size it asked for while another viewer was typing applies now.
    pub fn input(&mut self, viewer: u64, bytes: &[u8]) -> io::Result<()> {
        if !self.viewers.iter().any(|v| v.id == viewer) {
            return Ok(());
        }
        self.last_typist = Some(viewer);
        if let Some(size) = self.wanted.remove(&viewer) {
            self.resize(size)?;
        }
        self.write(bytes)
    }

    /// A size from the `resize` verb (`viewer` is `None`) always applies.
    /// A size from a viewer applies when nobody has typed yet, when that
    /// viewer typed last, or when it is the only viewer; otherwise it is
    /// kept until that viewer types.
    pub fn resize_from(&mut self, viewer: Option<u64>, size: Size) -> io::Result<()> {
        if let Some(v) = viewer {
            let applies = self.last_typist.is_none()
                || self.last_typist == Some(v)
                || self.viewers.len() == 1;
            if !applies {
                self.wanted.insert(v, size);
                return Ok(());
            }
            self.wanted.remove(&v);
        }
        self.resize(size)
    }

    /// Bytes for the program, as if typed.  Ignored once it has ended.
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.ended() {
            return Ok(());
        }
        let mut rest = bytes;
        while !rest.is_empty() {
            match nix::unistd::write(&self.child.master, rest) {
                Ok(n) => rest = &rest[n..],
                Err(nix::errno::Errno::EINTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Change the terminal's size and tell every viewer.  Nothing happens
    /// once the program has ended or when the size is the same.
    pub fn resize(&mut self, size: Size) -> io::Result<()> {
        if self.ended() || size == self.size {
            return Ok(());
        }
        pty::set_size(std::os::fd::AsFd::as_fd(&self.child.master), size)?;
        self.size = size;
        self.broadcast(&protocol::encode(protocol::SIZE, &protocol::size_payload(size)));
        Ok(())
    }

    /// SIGHUP to the program's group, SIGKILL after the grace period.  An
    /// ended program is not signalled: its pid may belong to someone else.
    pub fn kill(&mut self) {
        if !self.ended() {
            pty::hangup_then_kill(self.child.pid);
        }
    }

    pub fn info(&self, file: Option<String>) -> TerminalInfo {
        let start_dir = self.start_dir.to_string_lossy().into_owned();
        TerminalInfo {
            id: self.id.clone(),
            alive: !self.ended(),
            exit: self.exit,
            cmd: self.cmd.clone(),
            cwd: start_dir.clone(),
            start_dir,
            pid: self.child.pid.as_raw(),
            cols: self.size.cols,
            rows: self.size.rows,
            viewers: self.viewers.len(),
            title: self.title.clone(),
            fullscreen: false,
            kept_bytes: self.kept.len() as u64,
            file,
        }
    }
}
