//! The output the owner keeps for a terminal: a tail capped at `cap` bytes,
//! the sizes the terminal had along it, and the modes in force where it
//! starts, so a viewer attaching late can be put in the state the program
//! left the terminal in.  Offsets are absolute: bytes ever kept, counted
//! from the terminal's start.

use crate::modes::Modes;
use crate::protocol::{self, Frame};
use crate::pty::Size;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The tail kept when `KEEL_TAIL_MAX` is not set.
pub const DEFAULT_CAP: usize = 4 * 1024 * 1024;

/// The largest tail `KEEL_TAIL_MAX` may ask for.
pub const MAX_CAP: usize = 256 * 1024 * 1024;

/// The most a terminal's file holds before it is rewritten from the tail,
/// when `KEEL_FILE_MAX` is not set.
pub const DEFAULT_FILE_CAP: u64 = 8 * 1024 * 1024;

/// A cut moves forward to just after a newline when one lies this close.
const LINE_SEEK: usize = 4096;

/// At most this many mode changes are recorded along the tail; past it a
/// change is folded into the one before (see `History::note_modes`).
pub const MODE_EVENTS_MAX: usize = 4096;

/// The largest `o` frame of a replay.
const CHUNK: usize = 64 * 1024;

pub struct History {
    /// A deque so a cut drops the front without moving the rest.
    tail: VecDeque<u8>,
    /// Each size and the offset it took effect at; the first is at `start`.
    sizes: Vec<(u64, Size)>,
    /// Each change of modes and the offset it took effect at, after `start`.
    mode_events: Vec<(u64, Modes)>,
    modes_at_start: Modes,
    /// The absolute offset of `tail[0]`.
    start: u64,
    /// Bytes ever kept; always `start + tail.len()`.
    total: u64,
    cap: usize,
}

/// `KEEL_TAIL_MAX` in bytes; `DEFAULT_CAP` when unset, not a number or 0,
/// and at most `MAX_CAP`.
pub fn cap_from_env() -> usize {
    match std::env::var("KEEL_TAIL_MAX").ok().and_then(|v| v.trim().parse::<usize>().ok()) {
        Some(n) if n > 0 => n.min(MAX_CAP),
        _ => DEFAULT_CAP,
    }
}

/// `KEEL_FILE_MAX` in bytes; `DEFAULT_FILE_CAP` when unset, not a number or 0.
pub fn file_cap_from_env() -> u64 {
    match std::env::var("KEEL_FILE_MAX").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(n) if n > 0 => n,
        _ => DEFAULT_FILE_CAP,
    }
}

/// End a replay with one `o` that takes the modes the replay leaves a
/// viewer in, as the scanner reads its bytes, to `current`; nothing when
/// they agree.  Modes set where nothing was kept (inside full-screen, which
/// may since have ended) are in no replayed byte; this is how a viewer gets
/// them.
pub fn finish_replay(frames: &mut Vec<Frame>, current: &Modes) {
    let mut scanner = crate::modes::Scanner::new();
    for f in frames.iter().filter(|f| f.kind == protocol::OUTPUT) {
        scanner.feed(&f.payload, |_, _, _| {});
    }
    let rest = Modes::transition(scanner.modes(), current);
    if !rest.is_empty() {
        frames.push(Frame { kind: protocol::OUTPUT, payload: rest });
    }
}

/// `a` and `b` differ, if at all, only in flags that a sequence sets or
/// clears outright and that do not change how output is drawn.
fn draws_alike(a: &Modes, b: &Modes) -> bool {
    a.alt_screen == b.alt_screen && a.autowrap_off == b.autowrap_off && a.kitty == b.kitty
}

impl History {
    pub fn new(size: Size, cap: usize) -> History {
        History {
            tail: VecDeque::new(),
            sizes: vec![(0, size)],
            mode_events: Vec::new(),
            modes_at_start: Modes::default(),
            start: 0,
            total: 0,
            cap: cap.max(1),
        }
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Keep `bytes`, then cut the front so at most `cap` bytes stay.  The
    /// buffer grows by doubling only up to the cap and two chunks, so a full
    /// tail does not sit in a buffer twice its size.
    pub fn append(&mut self, bytes: &[u8]) {
        let need = self.tail.len() + bytes.len();
        if need > self.tail.capacity() {
            let room = (self.tail.capacity() * 2).min(self.cap + 2 * CHUNK).max(need);
            self.tail.reserve_exact(room - self.tail.len());
        }
        self.tail.extend(bytes);
        self.total += bytes.len() as u64;
        if self.tail.len() > self.cap {
            self.cut(self.tail.len() - self.cap);
        }
    }

    fn cut(&mut self, at: usize) {
        let seek_end = (at + LINE_SEEK).min(self.tail.len());
        let at = self.tail.range(at..seek_end).position(|&b| b == b'\n').map_or(at, |i| at + i + 1);
        self.tail.drain(..at);
        self.start += at as u64;
        let start = self.start;
        // The last size at or before the cut is the size at the new start.
        let before = self.sizes.iter().take_while(|(off, _)| *off <= start).count();
        if before > 0 {
            self.sizes.drain(..before - 1);
            self.sizes[0].0 = start;
        }
        // Each event is the whole state, so the last one before the cut wins.
        let before = self.mode_events.iter().take_while(|(off, _)| *off <= start).count();
        if let Some((_, modes)) = self.mode_events.drain(..before).next_back() {
            self.modes_at_start = modes;
        }
        if self.mode_events.capacity() > 64 && self.mode_events.len() < self.mode_events.capacity() / 4 {
            self.mode_events.shrink_to(self.mode_events.len() * 2);
        }
    }

    /// Start from an old terminal's frames: `s` frames set the size, `o`
    /// frames are kept (the cap applies as to any bytes).  Then the reset
    /// that leaves anything the old program left on (`seed_end_bytes`, which
    /// keeps the old lines on screen), and the size the new
    /// terminal starts with.  The scanner does not see the old bytes, so the
    /// modes at the start stay empty.
    pub fn seed(&mut self, frames: &[Frame], size: Size) {
        for f in frames {
            match f.kind {
                protocol::SIZE => {
                    if let Some(s) = protocol::parse_size(&f.payload) {
                        self.note_size(s);
                    }
                }
                protocol::OUTPUT => self.append(&f.payload),
                _ => {}
            }
        }
        self.append(&Modes::seed_end_bytes());
        self.note_size(size);
    }

    /// The terminal took `size` here.
    pub fn note_size(&mut self, size: Size) {
        let (off, last) = *self.sizes.last().expect("the size at start");
        if last == size {
            return;
        }
        if off != self.total {
            self.sizes.push((self.total, size));
            return;
        }
        // Nothing kept since the last change: only the newest counts, and
        // none at all when it is back to the size before.
        let n = self.sizes.len();
        if n > 1 && self.sizes[n - 2].1 == size {
            self.sizes.pop();
        } else {
            self.sizes[n - 1].1 = size;
        }
    }

    /// The modes became `modes` here.
    ///
    /// When the change from the last recorded state touches only modes
    /// that set or clear a flag and do not change how output is drawn (the
    /// alternate screen, autowrap and the kitty stack stay as they were), it
    /// replaces that state at that state's offset instead of adding one.  A
    /// cut between the two offsets then starts the replay with the newer
    /// state, and the sequence that made it, still in the tail, sets the
    /// same flags again: the viewer ends in the same modes, and the bytes
    /// between are drawn the same.  So a program that hides and shows the
    /// cursor on every frame adds nothing.  Past `MODE_EVENTS_MAX` records
    /// every change is folded this way, at the cost of a replay that may
    /// draw the bytes near its start under the newer autowrap or screen.
    pub fn note_modes(&mut self, modes: &Modes) {
        let full = self.mode_events.len() >= MODE_EVENTS_MAX;
        match self.mode_events.last_mut() {
            // Inside full-screen nothing is kept, so a program toggling its
            // cursor on every redraw must not grow this list.
            Some((off, last)) if *off == self.total => *last = modes.clone(),
            Some((_, last)) if full || draws_alike(last, modes) => *last = modes.clone(),
            _ => self.mode_events.push((self.total, modes.clone())),
        }
    }

    /// The frames that bring a fresh viewer up to now: `s` with the size at
    /// the start of the tail, the modes in force there, the tail with an `s`
    /// at each size change, and the sequences that take the modes the replay
    /// leaves to `current_modes` (see `finish_replay`).  The caller adds `r`.
    pub fn replay_frames(&self, current_size: Size, current_modes: &Modes) -> Vec<Frame> {
        let mut frames = self.kept_frames(current_size);
        finish_replay(&mut frames, current_modes);
        frames
    }

    /// The replay without its last step: what the file holds.
    fn kept_frames(&self, current_size: Size) -> Vec<Frame> {
        let size_frame = |s: Size| Frame { kind: protocol::SIZE, payload: protocol::size_payload(s) };
        if self.tail.is_empty() {
            return vec![size_frame(current_size)];
        }
        let mut frames = vec![size_frame(self.sizes[0].1)];
        let modes = self.modes_at_start.to_bytes();
        if !modes.is_empty() {
            frames.push(Frame { kind: protocol::OUTPUT, payload: modes });
        }
        let mut from = self.start;
        for &(off, size) in self.sizes.iter().skip(1) {
            self.push_tail(&mut frames, from, off);
            frames.push(size_frame(size));
            from = off;
        }
        self.push_tail(&mut frames, from, self.total);
        frames
    }

    /// `o` frames for the absolute range `from..to` of the tail.
    fn push_tail(&self, frames: &mut Vec<Frame>, from: u64, to: u64) {
        let (mut a, b) = ((from - self.start) as usize, (to - self.start) as usize);
        while a < b {
            let end = (a + CHUNK).min(b);
            frames.push(Frame { kind: protocol::OUTPUT, payload: self.tail.range(a..end).copied().collect() });
            a = end;
        }
    }

    /// Bytes in the tail now.
    pub fn kept_bytes(&self) -> u64 {
        self.tail.len() as u64
    }

    /// The size the terminal has now.
    pub fn current_size(&self) -> Size {
        self.sizes.last().expect("the size at start").1
    }

    pub fn modes_at_start(&self) -> &Modes {
        &self.modes_at_start
    }
}

/// The facts about a terminal kept beside its file, as `<id>.meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub cmd: Vec<String>,
    pub start_dir: String,
    pub cwd: String,
    pub started: u64,
    pub ended: Option<u64>,
    pub exit: Option<i32>,
}

/// A terminal's file: `<id>.raw` holds frames in the protocol's encoding
/// (`s` for each size, `o` for each kept segment), `<id>.meta` the `Meta`.
/// Both are created private (0600).
pub struct HistoryFile {
    pub path: PathBuf,
    pub meta_path: PathBuf,
    /// Bytes in the file now.
    pub len: u64,
    /// The file is rewritten from the tail when it grows past this.
    pub cap: u64,
    /// `None` once closed: the program has ended and nothing more is written.
    file: Option<File>,
}

fn private_file() -> OpenOptions {
    let mut o = OpenOptions::new();
    o.write(true).mode(0o600);
    o
}

/// Create `<dir>/<id>.raw` (it must not exist) and `<dir>/<id>.meta`.  The
/// cap is `KEEL_FILE_MAX`.
pub fn create(dir: &Path, id: &str, meta: &Meta) -> io::Result<HistoryFile> {
    HistoryFile::create(dir, id, meta)
}

/// The frames in a file, up to a frame the end of the file cuts short (the
/// owner may have died mid-write).
pub fn read_frames(path: &Path) -> io::Result<Vec<Frame>> {
    HistoryFile::read_frames(path)
}

impl HistoryFile {
    pub fn create(dir: &Path, id: &str, meta: &Meta) -> io::Result<HistoryFile> {
        let path = dir.join(format!("{id}.raw"));
        let meta_path = dir.join(format!("{id}.meta"));
        let file = private_file().append(true).create_new(true).open(&path)?;
        let file = HistoryFile { path, meta_path, len: 0, cap: file_cap_from_env(), file: Some(file) };
        if let Err(e) = file.write_meta(meta) {
            file.remove();
            return Err(e);
        }
        Ok(file)
    }

    pub fn read_frames(path: &Path) -> io::Result<Vec<Frame>> {
        let mut r = BufReader::new(File::open(path)?);
        let mut frames = Vec::new();
        loop {
            match protocol::read_frame(&mut r) {
                Ok(Some(f)) => frames.push(f),
                Ok(None) => break,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }
        }
        Ok(frames)
    }

    pub fn append_frame(&mut self, kind: u8, payload: &[u8]) -> io::Result<()> {
        let file = self.file.as_mut().ok_or_else(|| io::Error::other("file closed"))?;
        let frame = protocol::encode(kind, payload);
        file.write_all(&frame)?;
        self.len += frame.len() as u64;
        Ok(())
    }

    /// Replace the file with the frames of `history`'s tail: written to
    /// `<id>.raw.tmp`, then renamed over `<id>.raw`.
    pub fn rewrite_from(&mut self, history: &History) -> io::Result<()> {
        let tmp = self.path.with_extension("raw.tmp");
        let _ = fs::remove_file(&tmp);
        let mut out = private_file().create_new(true).open(&tmp)?;
        let mut len = 0;
        let frames = history.kept_frames(history.current_size());
        let result = (|| {
            for f in &frames {
                let bytes = protocol::encode(f.kind, &f.payload);
                out.write_all(&bytes)?;
                len += bytes.len() as u64;
            }
            fs::rename(&tmp, &self.path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
            return result;
        }
        self.file = Some(private_file().append(true).open(&self.path)?);
        self.len = len;
        Ok(())
    }

    pub fn write_meta(&self, meta: &Meta) -> io::Result<()> {
        let tmp = self.meta_path.with_extension("meta.tmp");
        let _ = fs::remove_file(&tmp);
        let mut out = private_file().create_new(true).open(&tmp)?;
        out.write_all(&serde_json::to_vec(meta).map_err(io::Error::other)?)?;
        fs::rename(&tmp, &self.meta_path)
    }

    /// Let go of the open `.raw`; the files stay where they are.
    pub fn close(&mut self) {
        self.file = None;
    }

    /// Delete both files.
    pub fn remove(&self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(&self.meta_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S80: Size = Size { cols: 80, rows: 24 };
    const S100: Size = Size { cols: 100, rows: 30 };

    fn flat(frames: &[Frame]) -> Vec<(u8, Vec<u8>)> {
        // Adjacent `o` frames joined, so the tests do not depend on chunking.
        let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
        for f in frames {
            match out.last_mut() {
                Some((protocol::OUTPUT, p)) if f.kind == protocol::OUTPUT => p.extend(&f.payload),
                _ => out.push((f.kind, f.payload.clone())),
            }
        }
        out
    }

    fn s(size: Size) -> (u8, Vec<u8>) {
        (protocol::SIZE, protocol::size_payload(size))
    }

    fn o(bytes: &[u8]) -> (u8, Vec<u8>) {
        (protocol::OUTPUT, bytes.to_vec())
    }

    #[test]
    fn empty_replays_the_current_size_and_modes() {
        let h = History::new(S80, 100);
        let modes = Modes { bracketed_paste: true, ..Default::default() };
        assert_eq!(flat(&h.replay_frames(S100, &Modes::default())), vec![s(S100)]);
        assert_eq!(flat(&h.replay_frames(S100, &modes)), vec![s(S100), o(b"\x1b[?2004h")]);
    }

    #[test]
    fn sizes_split_the_tail() {
        let mut h = History::new(S80, 100);
        h.append(b"ab");
        h.note_size(S100);
        h.append(b"cd");
        h.note_size(S80);
        assert_eq!(
            flat(&h.replay_frames(S80, &Modes::default())),
            vec![s(S80), o(b"ab"), s(S100), o(b"cd"), s(S80)]
        );
    }

    #[test]
    fn sizes_with_nothing_between_collapse() {
        let mut h = History::new(S80, 100);
        h.append(b"ab");
        h.note_size(S100);
        h.note_size(Size { cols: 90, rows: 20 });
        h.note_size(S80);
        assert_eq!(h.sizes.len(), 1);
        assert_eq!(flat(&h.replay_frames(S80, &Modes::default())), vec![s(S80), o(b"ab")]);
    }

    #[test]
    fn cut_moves_to_a_line_start_and_keeps_the_size_there() {
        let mut h = History::new(S80, 10);
        h.append(b"aaaa");
        h.note_size(S100);
        h.append(b"bb\ncccccccc");
        // 15 bytes, cap 10: the cut at 5 moves past the newline at 6.
        assert_eq!(h.kept_bytes(), 8);
        assert_eq!(h.start, 7);
        assert_eq!(h.total, 15);
        assert_eq!(flat(&h.replay_frames(S100, &Modes::default())), vec![s(S100), o(b"cccccccc")]);
    }

    #[test]
    fn cut_without_a_near_newline_cuts_at_the_cap() {
        let mut h = History::new(S80, 10);
        h.append(&[b'x'; 25]);
        assert_eq!(h.kept_bytes(), 10);
        assert_eq!(h.start, 15);
    }

    #[test]
    fn modes_before_the_cut_fold_into_the_start() {
        let mut h = History::new(S80, 13);
        let paste = Modes { bracketed_paste: true, ..Default::default() };
        let both = Modes { bracketed_paste: true, focus_events: true, ..Default::default() };
        h.append(b"\x1b[?2004h");
        h.note_modes(&paste);
        h.append(b"1234\n");
        h.append(b"\x1b[?1004h");
        h.note_modes(&both);
        // 21 bytes, cap 13: the cut at 8 moves past the newline at 12, taking
        // the ?2004h with it; its state is now the state at the start.
        assert_eq!(h.modes_at_start(), &paste);
        assert_eq!(h.mode_events.len(), 1);
        h.append(b"5678\n");
        assert_eq!(
            flat(&h.replay_frames(S80, &both)),
            vec![s(S80), o(b"\x1b[?2004h\x1b[?1004h5678\n")]
        );
        h.append(b"9\n");
        assert_eq!(h.modes_at_start(), &both);
        assert!(h.mode_events.is_empty());
        assert_eq!(flat(&h.replay_frames(S80, &both)), vec![s(S80), o(b"\x1b[?1004h\x1b[?2004h9\n")]);
    }

    #[test]
    fn mode_events_at_one_offset_collapse() {
        let mut h = History::new(S80, 100);
        let hidden = Modes { cursor_hidden: true, ..Default::default() };
        h.append(b"x");
        for _ in 0..1000 {
            h.note_modes(&hidden);
            h.note_modes(&Modes::default());
        }
        assert_eq!(h.mode_events.len(), 1);
    }

    /// What a viewer's modes are after the replay, by our scanner.
    fn replayed_modes(h: &History, current: &Modes) -> Modes {
        let mut scanner = crate::modes::Scanner::new();
        for f in h.replay_frames(S80, current) {
            if f.kind == protocol::OUTPUT {
                scanner.feed(&f.payload, |_, _, _| {});
            }
        }
        scanner.modes().clone()
    }

    #[test]
    fn toggling_the_cursor_does_not_grow_the_mode_events() {
        let mut h = History::new(S80, 64 * 1024);
        let base = Modes { mouse: [1000, 1006].into(), kitty: vec![1], ..Default::default() };
        let hidden = Modes { cursor_hidden: true, ..base.clone() };
        h.append(&base.to_bytes());
        h.note_modes(&base);
        for i in 0..100_000 {
            h.append(b"\x1b[?25l");
            h.note_modes(&hidden);
            h.append(format!("frame {i}\n").as_bytes());
            h.append(b"\x1b[?25h");
            h.note_modes(&base);
            h.append(b"x");
        }
        assert!(h.mode_events.len() <= 2, "{} mode events", h.mode_events.len());
        assert_eq!(replayed_modes(&h, &base), base);
        h.append(b"\x1b[?25l");
        h.note_modes(&hidden);
        assert_eq!(replayed_modes(&h, &hidden), hidden);
    }

    #[test]
    fn mode_events_are_bounded() {
        let mut h = History::new(S80, 64 * 1024 * 1024);
        let off = Modes { autowrap_off: true, ..Default::default() };
        for _ in 0..100_000 {
            h.append(b"\x1b[?7lx");
            h.note_modes(&off);
            h.append(b"\x1b[?7hx");
            h.note_modes(&Modes::default());
        }
        assert!(h.mode_events.len() <= MODE_EVENTS_MAX, "{} mode events", h.mode_events.len());
    }

    #[test]
    fn fullscreen_appends_the_current_modes() {
        let mut h = History::new(S80, 100);
        let alt = Modes { alt_screen: true, ..Default::default() };
        let more = Modes { alt_screen: true, bracketed_paste: true, ..Default::default() };
        h.append(b"one\n\x1b[?1049h");
        h.note_modes(&alt);
        h.note_modes(&more);
        assert_eq!(
            flat(&h.replay_frames(S80, &more)),
            vec![s(S80), o(b"one\n\x1b[?1049h\x1b[?2004h")]
        );
    }

    #[test]
    fn the_tail_buffer_stays_near_the_cap() {
        let cap = 4 * 1024 * 1024;
        let mut h = History::new(S80, cap);
        for _ in 0..200 {
            h.append(&vec![b'z'; 64 * 1024 - 7]);
        }
        assert_eq!(h.kept_bytes() as usize, cap);
        assert!(h.tail.capacity() <= cap + 2 * CHUNK, "capacity {}", h.tail.capacity());
    }

    #[test]
    fn replay_chunks_are_at_most_64_kib() {
        let mut h = History::new(S80, 1 << 20);
        h.append(&vec![b'y'; 200_000]);
        let frames = h.replay_frames(S80, &Modes::default());
        assert!(frames.iter().all(|f| f.payload.len() <= CHUNK));
        let total: usize = frames.iter().filter(|f| f.kind == protocol::OUTPUT).map(|f| f.payload.len()).sum();
        assert_eq!(total, 200_000);
    }
}
