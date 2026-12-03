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
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// How much the pump reads from the pty at once.
const CHUNK: usize = 64 * 1024;

/// An attached viewer: frames for it go into `tx`; a writer thread drains
/// them into its socket.
pub struct Viewer {
    pub id: u64,
    pub tx: Sender<Vec<u8>>,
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
    // The size rule between several viewers is Task 5's.
    #[allow(dead_code)]
    last_typist: Option<u64>,
    #[allow(dead_code)]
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

    /// Hand `frame` to every viewer; a viewer whose writer has gone is dropped.
    fn broadcast(&mut self, frame: &[u8]) {
        self.viewers.retain(|v| v.tx.send(frame.to_vec()).is_ok());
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
