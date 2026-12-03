//! One program in a pseudo-terminal, as the owner holds it: its facts, the
//! output kept so far (`History`, under the full-screen rule), the modes a
//! scanner notes as the output passes, and the viewers its output goes to.  A pump thread
//! per terminal reads the pty and, under the terminal's lock, keeps the
//! bytes and hands them to every viewer, so a viewer added under the same
//! lock sees each byte exactly once.  A feed thread per terminal writes
//! input to the pty, so a program that is not reading never holds the lock.

use crate::history::{self, History, HistoryFile, Meta};
use crate::modes::{Event, Scanner};
use crate::protocol::{self, Frame, StartRequest, TerminalInfo};
use crate::pty::{self, Size};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use nix::unistd::Pid;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The pump reads the program's current directory at most this often while
/// output flows, and once a tick while it is silent.
const CWD_EVERY: Duration = Duration::from_millis(100);
const CWD_TICK: Duration = Duration::from_secs(1);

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
    pid: Pid,
    /// Set, under the lock and together with `exit`, when the program has
    /// been collected and its pid may belong to someone else.
    reaped: Arc<AtomicBool>,
    /// The pty; `None` once the program has ended, so an ended terminal
    /// holds no descriptor.
    master: Option<OwnedFd>,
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
    /// The output kept for viewers that attach later.  Once the program has
    /// ended and the tail is in the file, this is empty and
    /// `tail_in_file` holds how much the tail was.
    history: History,
    tail_in_file: Option<u64>,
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
    /// The program's current directory as the pump last read it from the
    /// kernel, and when; what `list` reports once the program has ended.
    last_cwd: Option<PathBuf>,
    cwd_read: Option<Instant>,
    /// The terminal's file and the facts beside it; `None` when it has none
    /// or writing it failed.
    file: Option<HistoryFile>,
    meta: Meta,
}

fn epoch_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub type Shared = Arc<Mutex<Terminal>>;

/// Spawn `req.cmd` and start the pump thread that reads it.  Unless
/// `req.file` is false, its file is made in `files_dir` first, so a start
/// that cannot make it spawns nothing.
pub fn start(id: String, req: &StartRequest, files_dir: &Path, seed: Option<&[Frame]>) -> io::Result<Shared> {
    let start_dir = PathBuf::from(&req.cwd);
    let size = Size { cols: req.cols, rows: req.rows };
    let started = SystemTime::now();
    let cap = history::cap_from_env();
    let meta = Meta {
        id: id.clone(),
        cmd: req.cmd.clone(),
        start_dir: req.cwd.clone(),
        cwd: req.cwd.clone(),
        started: epoch_secs(started),
        ended: None,
        exit: None,
    };
    let seeded = seed.map(|frames| {
        let mut h = History::new(size, cap);
        h.seed(frames, size);
        h
    });
    let mut file = None;
    if req.file {
        let mut f = HistoryFile::create(files_dir, &id, &meta)?;
        // A file smaller than twice the tail would be rewritten on every chunk.
        f.cap = f.cap.max(2 * cap as u64);
        // A seeded file holds what the seeded tail holds; its first frame is
        // the old terminal's size.
        let written = match &seeded {
            Some(h) => f.rewrite_from(h),
            None => f.append_frame(protocol::SIZE, &protocol::size_payload(size)),
        };
        if let Err(e) = written {
            f.remove();
            return Err(e);
        }
        file = Some(f);
    }
    let child = match pty::spawn(&req.cmd, &start_dir, &req.env, size) {
        Ok(c) => c,
        Err(e) => {
            if let Some(f) = &file {
                f.remove();
            }
            return Err(e);
        }
    };
    // From here a failure must not leave the program running unwatched.
    let undo = |e: io::Error| {
        let _ = pty::send_signal(child.pid, nix::sys::signal::Signal::SIGKILL);
        let _ = pty::reap(child.pid);
        if let Some(f) = &file {
            f.remove();
        }
        e
    };
    let reader = child.master.try_clone().map_err(undo)?;
    let writer = child.master.try_clone().map_err(undo)?;
    let (input, pending) = mpsc::channel();
    let input_queued = Arc::new(AtomicUsize::new(0));
    let fed = input_queued.clone();
    let writer = std::fs::File::from(writer);
    std::thread::Builder::new()
        .name("feed".into())
        .spawn(move || feed(writer, pending, fed))
        .map_err(undo)?;
    let term = Arc::new(Mutex::new(Terminal {
        id,
        cmd: req.cmd.clone(),
        start_dir,
        pid: child.pid,
        reaped: Arc::new(AtomicBool::new(false)),
        master: Some(child.master),
        input,
        input_queued,
        size,
        started,
        exit: None,
        ended_at: None,
        viewers: Vec::new(),
        next_viewer: 0,
        last_typist: None,
        wanted: BTreeMap::new(),
        history: seeded.unwrap_or_else(|| History::new(size, cap)),
        tail_in_file: None,
        scanner: Scanner::new(),
        viewer_queue_max: cap + VIEWER_QUEUE_MAX,
        held: Vec::new(),
        title: None,
        redraw_pending: None,
        osc7_dir: None,
        last_cwd: None,
        cwd_read: None,
        file,
        meta,
    }));
    let pumped = term.clone();
    let reader = std::fs::File::from(reader);
    if let Err(e) = std::thread::Builder::new().name("pump".into()).spawn(move || pump(pumped, reader)) {
        let mut t = term.lock().unwrap();
        let _ = pty::send_signal(t.pid, nix::sys::signal::Signal::SIGKILL);
        let _ = pty::reap(t.pid);
        t.forget_files();
        t.let_go();
        return Err(e);
    }
    Ok(term)
}

/// Read the pty until it ends, then reap the program and say so.  The
/// program's current directory is noted with each chunk (at most every
/// `CWD_EVERY`) and every `CWD_TICK` of silence, so a `cd` that prints
/// nothing is still seen before the program ends.
fn pump(term: Shared, mut reader: std::fs::File) {
    let mut buf = vec![0u8; CHUNK];
    loop {
        let mut fds = [PollFd::new(reader.as_fd(), PollFlags::POLLIN)];
        let tick = PollTimeout::try_from(CWD_TICK).unwrap_or(PollTimeout::NONE);
        match poll(&mut fds, tick) {
            Ok(0) => {
                term.lock().unwrap().note_cwd(Duration::ZERO);
                continue;
            }
            Ok(_) => {}
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => break,
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut t = term.lock().unwrap();
                t.end_redraw();
                t.broadcast(&protocol::encode(protocol::OUTPUT, &buf[..n]));
                t.keep(&buf[..n]);
                t.note_cwd(CWD_EVERY);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // macOS reports the end as a zero read, Linux as EIO.
            Err(_) => break,
        }
    }
    drop(reader);
    let pid = term.lock().unwrap().pid;
    // Collected only under the lock, where `exit` is set with it, so a
    // `kill` never signals a pid that has been freed.
    let _ = pty::wait_exited(pid);
    let mut t = term.lock().unwrap();
    let code = pty::reap(pid).unwrap_or(-1);
    t.reaped.store(true, Ordering::SeqCst);
    let now = SystemTime::now();
    t.ended_at = Some(now);
    // The file's facts are final before `list` says the program has ended.
    t.meta.ended = Some(epoch_secs(now));
    t.meta.cwd = t.cwd().to_string_lossy().into_owned();
    t.meta.exit = Some(code);
    if let Some(f) = &t.file {
        if let Err(e) = f.write_meta(&t.meta) {
            eprintln!("keel: {}: {e}", f.meta_path.display());
        }
    }
    t.exit = Some(code);
    t.park_tail();
    t.let_go();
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
            let Some(master) = &t.master else { return };
            if pty::set_size(master.as_fd(), narrow).is_err() {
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

    /// Keep `bytes` in the tail and in the file; a file that cannot be
    /// written is closed (the terminal goes on without it), and one past its
    /// cap is rewritten from the tail.
    fn store(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.history.append(bytes);
        let Some(f) = &mut self.file else { return };
        let result = f.append_frame(protocol::OUTPUT, bytes).and_then(|()| {
            if f.len > f.cap {
                f.rewrite_from(&self.history)
            } else {
                Ok(())
            }
        });
        if let Err(e) = result {
            eprintln!("keel: {}: {e}; no longer written", f.path.display());
            self.file = None;
        }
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
                        self.store(&held);
                    }
                }
            }
            held.clear();
            if start > at && !alt {
                self.store(&chunk[at..start]);
            }
            let after = match &event {
                Event::Mode(m) => m.alt_screen,
                _ => alt,
            };
            if !(alt && after) {
                self.store(&chunk[start.max(at)..end]);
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
            self.store(rest);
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
            if let Some(master) = &self.master {
                let _ = pty::set_size(master.as_fd(), self.size);
            }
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
        let replay = match self.tail_in_file {
            Some(_) => self.replay_from_file(),
            None => self.history.replay_frames(self.size, self.scanner.modes()),
        };
        let mut frames: Vec<Vec<u8>> = replay.iter().map(|f| protocol::encode(f.kind, &f.payload)).collect();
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
        let Some(master) = &self.master else { return Ok(()) };
        pty::set_size(master.as_fd(), size)?;
        self.redraw_pending = None;
        self.size = size;
        self.history.note_size(size);
        if let Some(f) = &mut self.file {
            if let Err(e) = f.append_frame(protocol::SIZE, &protocol::size_payload(size)) {
                eprintln!("keel: {}: {e}; no longer written", f.path.display());
                self.file = None;
            }
        }
        self.broadcast(&protocol::encode(protocol::SIZE, &protocol::size_payload(size)));
        Ok(())
    }

    /// SIGHUP to the program's group, SIGKILL after the grace period.  An
    /// ended program is not signalled: its pid may belong to someone else.
    pub fn kill(&mut self) {
        if !self.ended() {
            pty::hangup_then_kill(self.pid, self.reaped.clone());
        }
    }

    /// Read the program's current directory from the kernel, unless it was
    /// read less than `every` ago.  A failed read keeps the last value.
    fn note_cwd(&mut self, every: Duration) {
        if self.ended() || self.cwd_read.is_some_and(|at| at.elapsed() < every) {
            return;
        }
        self.cwd_read = Some(Instant::now());
        if let Some(dir) = pty::current_dir(self.pid) {
            self.last_cwd = Some(dir);
        }
    }

    /// The program's current directory: the kernel's while it runs (the
    /// last one read once it has ended), else the last OSC 7 path, else the
    /// directory it started in.
    pub fn cwd(&self) -> PathBuf {
        let live = if self.ended() { None } else { pty::current_dir(self.pid) };
        live.or_else(|| self.last_cwd.clone())
            .or_else(|| self.osc7_dir.as_deref().and_then(osc7_path))
            .unwrap_or_else(|| self.start_dir.clone())
    }

    /// Once the program has ended nothing is added to the tail, so the file
    /// is rewritten to hold exactly the tail's replay and the tail is let go;
    /// a viewer is replayed from the file.  Without a file, or when the
    /// rewrite fails, the tail stays in memory.
    fn park_tail(&mut self) {
        let Some(f) = &mut self.file else { return };
        if let Err(e) = f.rewrite_from(&self.history) {
            eprintln!("keel: {}: {e}; the tail stays in memory", f.path.display());
            return;
        }
        self.tail_in_file = Some(self.history.kept_bytes());
        self.history = History::new(self.size, self.history.cap());
    }

    /// The replay of a parked tail: the file's frames, then, as
    /// `History::replay_frames` does, the modes the replay lacks.  A file that
    /// cannot be read replays as the size alone.
    fn replay_from_file(&self) -> Vec<Frame> {
        let size = Frame { kind: protocol::SIZE, payload: protocol::size_payload(self.size) };
        let mut frames = match self.file.as_ref().map(|f| HistoryFile::read_frames(&f.path)) {
            Some(Ok(frames)) if !frames.is_empty() => frames,
            Some(Err(e)) => {
                eprintln!("keel: {}: {e}", self.id);
                vec![size]
            }
            _ => vec![size],
        };
        history::finish_replay(&mut frames, self.scanner.modes());
        frames
    }

    /// Close what only a running program needs: the pty, the feed thread
    /// (its sender goes, so it ends and closes its copy of the pty) and the
    /// open `.raw`.
    fn let_go(&mut self) {
        self.redraw_pending = None;
        self.master = None;
        self.input = mpsc::channel().0;
        if let Some(f) = &mut self.file {
            f.close();
        }
    }

    /// Delete the terminal's files and stop writing them (the pump would
    /// otherwise write `.meta` again when the program ends).
    pub fn forget_files(&mut self) {
        if let Some(f) = self.file.take() {
            f.remove();
        }
    }

    pub fn info(&self) -> TerminalInfo {
        let start_dir = self.start_dir.to_string_lossy().into_owned();
        TerminalInfo {
            id: self.id.clone(),
            alive: !self.ended(),
            exit: self.exit,
            cmd: self.cmd.clone(),
            cwd: self.cwd().to_string_lossy().into_owned(),
            start_dir,
            pid: self.pid.as_raw(),
            cols: self.size.cols,
            rows: self.size.rows,
            viewers: self.viewers.len(),
            title: self.title.clone(),
            fullscreen: self.fullscreen(),
            kept_bytes: self.tail_in_file.unwrap_or_else(|| self.history.kept_bytes()),
            file: self.file.as_ref().map(|f| f.path.to_string_lossy().into_owned()),
        }
    }
}

/// The path of an OSC 7 `file://host/path` URL, percent-decoded; `None`
/// when it is not one.
fn osc7_path(url: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let rest = url.strip_prefix("file://")?;
    let path = &rest[rest.find('/')?..];
    let raw = path.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let hex = raw.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
        match (raw[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc7_path_drops_the_host_and_decodes() {
        assert_eq!(osc7_path("file://mac/Users/me/a%20b"), Some(PathBuf::from("/Users/me/a b")));
        assert_eq!(osc7_path("file:///tmp"), Some(PathBuf::from("/tmp")));
        assert_eq!(osc7_path("file://mac"), None);
        assert_eq!(osc7_path("/tmp"), None);
    }
}
