//! One program in a pseudo-terminal, as the owner holds it: its facts, the
//! output kept so far (`History`, under the full-screen rule), the modes a
//! scanner notes as the output passes, and the viewers its output goes to.  A pump thread
//! per terminal reads the pty and, under the terminal's lock, keeps the
//! bytes and hands them to every viewer, so a viewer added under the same
//! lock sees each byte exactly once.  A feed thread per terminal writes
//! input to the pty, so a program that is not reading never holds the lock.

use crate::history::{self, History};
use crate::modes::{Event, Scanner};
use crate::protocol::{self, StartRequest, TerminalInfo};
use crate::pty::{self, Size};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// How much the pump reads from the pty at once.
const CHUNK: usize = 64 * 1024;

/// A viewer with more than this many bytes queued and not yet written to
/// its socket, beyond the kept-output cap, is dropped.  The cap is added so
/// a viewer attaching to a full tail is not dropped by the first live frame.
pub const VIEWER_QUEUE_MAX: usize = 16 * 1024 * 1024;

/// How long a narrower size is held to make a full-screen program redraw
/// (see `Terminal::request_redraw`).
pub const REDRAW_HOLD: Duration = Duration::from_millis(100);

/// Bytes of a full-screen exit sequence held back when a chunk ends inside
/// a sequence (see `Terminal::keep`).
const HELD_MAX: usize = 64;

/// Input waiting for the program, at most this many bytes; a write that
/// would pass it is refused.
pub const INPUT_QUEUE_MAX: usize = 16 * 1024 * 1024;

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
    /// Input for the feed thread, and how many bytes of it it has not
    /// written yet.
    input: Sender<Vec<u8>>,
    input_queued: Arc<AtomicUsize>,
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
    /// The output kept for viewers that attach later.
    history: History,
    scanner: Scanner,
    /// A viewer is dropped past this many queued bytes: the cap plus
    /// `VIEWER_QUEUE_MAX`.
    viewer_queue_max: usize,
    /// The not-kept bytes from the last ESC of a chunk that ended inside
    /// full-screen, in case they begin the sequence that leaves it.
    held: Vec<u8>,
    pub title: Option<String>,
    /// When the pty was last made one column narrower to ask for a redraw;
    /// `Some` means the pty is narrower than `size` until restored.
    redraw_pending: Option<Instant>,
    /// The directory the program last announced with OSC 7.
    pub osc7_dir: Option<String>,
}

pub type Shared = Arc<Mutex<Terminal>>;

/// Spawn `req.cmd` and start the pump thread that reads it.
pub fn start(id: String, req: &StartRequest) -> io::Result<Shared> {
    let start_dir = PathBuf::from(&req.cwd);
    let size = Size { cols: req.cols, rows: req.rows };
    let child = pty::spawn(&req.cmd, &start_dir, &req.env, size)?;
    let reader = std::fs::File::from(child.master.try_clone()?);
    let writer = std::fs::File::from(child.master.try_clone()?);
    let (input, pending) = mpsc::channel();
    let input_queued = Arc::new(AtomicUsize::new(0));
    let fed = input_queued.clone();
    std::thread::Builder::new()
        .name("feed".into())
        .spawn(move || feed(writer, pending, fed))?;
    let cap = history::cap_from_env();
    let term = Arc::new(Mutex::new(Terminal {
        id,
        cmd: req.cmd.clone(),
        start_dir,
        child,
        input,
        input_queued,
        size,
        started: SystemTime::now(),
        exit: None,
        ended_at: None,
        viewers: Vec::new(),
        next_viewer: 0,
        last_typist: None,
        wanted: BTreeMap::new(),
        history: History::new(size, cap),
        scanner: Scanner::new(),
        viewer_queue_max: cap + VIEWER_QUEUE_MAX,
        held: Vec::new(),
        title: None,
        redraw_pending: None,
        osc7_dir: None,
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
                t.end_redraw();
                t.broadcast(&protocol::encode(protocol::OUTPUT, &buf[..n]));
                t.keep(&buf[..n]);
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

/// Write input to the pty in order, blocking as long as the program is not
/// reading, until the terminal is dropped.  After a failed write (the
/// program has ended) the rest is discarded.
fn feed(mut pty: std::fs::File, pending: Receiver<Vec<u8>>, queued: Arc<AtomicUsize>) {
    let mut broken = false;
    while let Ok(bytes) = pending.recv() {
        if !broken && pty.write_all(&bytes).is_err() {
            broken = true;
        }
        queued.fetch_sub(bytes.len(), Ordering::SeqCst);
    }
}

impl Terminal {
    /// Ask a full-screen program to repaint: a program only redraws when its
    /// size changes, so the pty is held one column narrower, which raises
    /// SIGWINCH, and put back by the pump before the next output chunk or
    /// after `REDRAW_HOLD`, whichever is first.  The program must still see
    /// the narrow size when it handles the signal, hence the hold.  Viewers
    /// are told nothing and `list` keeps the real size.  Nothing is done
    /// once the program has ended or when the width is 1.
    pub fn request_redraw(this: &Shared) {
        let at = Instant::now();
        {
            let mut t = this.lock().unwrap();
            if t.ended() || t.size.cols <= 1 {
                return;
            }
            let narrow = Size { cols: t.size.cols - 1, rows: t.size.rows };
            if pty::set_size(std::os::fd::AsFd::as_fd(&t.child.master), narrow).is_err() {
                return;
            }
            t.redraw_pending = Some(at);
        }
        let this = this.clone();
        let _ = std::thread::Builder::new().name("redraw".into()).spawn(move || {
            std::thread::sleep(REDRAW_HOLD);
            let mut t = this.lock().unwrap();
            // A later request owns the hold now; leave it to its own timer.
            if t.redraw_pending == Some(at) {
                t.end_redraw();
            }
        });
    }

    pub fn ended(&self) -> bool {
        self.exit.is_some()
    }

    pub fn fullscreen(&self) -> bool {
        self.scanner.modes().alt_screen
    }

    /// Scan a chunk of output and keep it under the full-screen rule.  The
    /// chunk is cut into segments at the start and end of every sequence the
    /// scanner reports, so a sequence that changes the modes is a segment of
    /// its own; a segment is kept unless the alternate screen was on both
    /// before and after it.  So `?1049h` is kept (off before), `?1049l` is
    /// kept (off after), and nothing between them is.
    fn keep(&mut self, chunk: &[u8]) {
        let mut alt = self.scanner.modes().alt_screen;
        let mut events = Vec::new();
        self.scanner.feed(chunk, |start, end, e| events.push((start, end, e)));
        let mut at = 0;
        let mut held = std::mem::take(&mut self.held);
        for (start, end, event) in events {
            // A sequence begun in the last chunk reports start 0; if that
            // chunk ended inside full-screen, its first bytes were held.
            if start == 0 && !held.is_empty() && chunk.first() != Some(&0x1b) {
                if let Event::Mode(m) = &event {
                    if !m.alt_screen {
                        self.history.append(&held);
                    }
                }
            }
            held.clear();
            if start > at && !alt {
                self.history.append(&chunk[at..start]);
            }
            let after = match &event {
                Event::Mode(m) => m.alt_screen,
                _ => alt,
            };
            if !(alt && after) {
                self.history.append(&chunk[start.max(at)..end]);
            }
            match event {
                Event::Mode(m) => self.history.note_modes(&m),
                Event::Title(title) => {
                    self.broadcast(&protocol::encode(protocol::TITLE, title.as_bytes()));
                    self.title = Some(title);
                }
                Event::Directory(dir) => self.osc7_dir = Some(dir),
            }
            alt = after;
            at = end;
        }
        let rest = &chunk[at..];
        if !alt {
            self.history.append(rest);
        } else if let Some(esc) = rest.iter().rposition(|&b| b == 0x1b) {
            if rest.len() - esc <= HELD_MAX {
                self.held = rest[esc..].to_vec();
            }
        } else if !held.is_empty() && held.len() + rest.len() <= HELD_MAX {
            // A sequence still unfinished across a third chunk.
            held.extend_from_slice(rest);
            self.held = held;
        }
    }

    /// Put the pty back at the real size if a redraw hold is pending.  The
    /// size viewers know never changed, so nobody is told.
    fn end_redraw(&mut self) {
        if self.redraw_pending.take().is_some() {
            let _ = pty::set_size(std::os::fd::AsFd::as_fd(&self.child.master), self.size);
        }
    }

    /// Add a viewer.  The caller holds the lock, so the pump cannot run in
    /// between: the viewer gets the replay (see `History::replay_frames`),
    /// `r` (and `x` if the program has ended), then every live frame, each
    /// byte exactly once.
    /// `queued` is shared with the writer thread that drains `tx`.
    pub fn attach(&mut self, tx: Sender<Vec<u8>>, queued: Arc<AtomicUsize>) -> u64 {
        self.next_viewer += 1;
        let viewer = Viewer { id: self.next_viewer, tx, queued };
        let mut frames: Vec<Vec<u8>> = self
            .history
            .replay_frames(self.size, self.scanner.modes())
            .iter()
            .map(|f| protocol::encode(f.kind, &f.payload))
            .collect();
        frames.push(protocol::encode(protocol::REPLAYED, b""));
        if let Some(title) = &self.title {
            frames.push(protocol::encode(protocol::TITLE, title.as_bytes()));
        }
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
    /// whose queue would pass `viewer_queue_max`, is dropped: its sender
    /// goes with it and its writer is told to close the socket.
    fn broadcast(&mut self, frame: &[u8]) {
        let max = self.viewer_queue_max;
        self.viewers.retain(|v| {
            let queued = v.queued.load(Ordering::SeqCst) & !VIEWER_CLOSED;
            if queued + frame.len() > max {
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

    /// Bytes for the program, as if typed: queued for the feed thread, so
    /// this never waits for the program to read.  Ignored once it has ended;
    /// refused when the queue would pass `INPUT_QUEUE_MAX`.
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.ended() || bytes.is_empty() {
            return Ok(());
        }
        if self.input_queued.load(Ordering::SeqCst) + bytes.len() > INPUT_QUEUE_MAX {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "input queue full"));
        }
        self.input_queued.fetch_add(bytes.len(), Ordering::SeqCst);
        self.input
            .send(bytes.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "input closed"))
    }

    /// Change the terminal's size and tell every viewer.  Nothing happens
    /// once the program has ended or when the size is the same.
    pub fn resize(&mut self, size: Size) -> io::Result<()> {
        if self.ended() || size == self.size {
            return Ok(());
        }
        pty::set_size(std::os::fd::AsFd::as_fd(&self.child.master), size)?;
        self.redraw_pending = None;
        self.size = size;
        self.history.note_size(size);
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
            fullscreen: self.fullscreen(),
            kept_bytes: self.history.kept_bytes(),
            file,
        }
    }
}
