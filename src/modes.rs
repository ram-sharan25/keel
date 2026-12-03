//! A byte scanner that notes, as output passes, the terminal modes a viewer
//! must have set to show it: a fixed set of private modes, keypad mode, the
//! kitty keyboard stack, and the title and directory a program announces.
//! A full reset (RIS, `ESC c`) clears them all; a soft reset (DECSTR,
//! `CSI ! p`) shows the cursor and puts the cursor keys and keypad back.
//! It recognises escape sequences only far enough to stay in step with them;
//! it keeps no screen, cells or cursor.

use std::collections::BTreeSet;

/// The private-mode numbers that are mouse reporting modes.
const MOUSE_MODES: [u16; 8] = [9, 1000, 1002, 1003, 1005, 1006, 1015, 1016];

/// A CSI longer than this (parameters and intermediates) is skipped.
const CSI_MAX: usize = 32;

/// An OSC payload longer than this is dropped.
const OSC_MAX: usize = 4096;

/// The kitty stack is cut from the bottom past this depth, as kitty does.
const KITTY_MAX: usize = 256;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Modes {
    pub alt_screen: bool,
    pub mouse: BTreeSet<u16>,
    pub bracketed_paste: bool,
    pub focus_events: bool,
    pub cursor_keys_app: bool,
    pub keypad_app: bool,
    pub cursor_hidden: bool,
    pub autowrap_off: bool,
    /// The kitty keyboard flags pushed, bottom first.
    pub kitty: Vec<u16>,
}

impl Modes {
    /// The sequences that put a fresh terminal into this state.
    pub fn to_bytes(&self) -> Vec<u8> {
        Modes::transition(&Modes::default(), self)
    }

    /// The sequences that take a terminal in state `from` to state `to`:
    /// nothing for what they share.
    pub fn transition(from: &Modes, to: &Modes) -> Vec<u8> {
        let mut out = Vec::new();
        let private = |out: &mut Vec<u8>, n: u16, set: bool| {
            out.extend_from_slice(format!("\x1b[?{n}{}", if set { 'h' } else { 'l' }).as_bytes());
        };
        if from.cursor_keys_app != to.cursor_keys_app {
            private(&mut out, 1, to.cursor_keys_app);
        }
        if from.keypad_app != to.keypad_app {
            out.extend_from_slice(if to.keypad_app { b"\x1b=" } else { b"\x1b>" });
        }
        if from.autowrap_off != to.autowrap_off {
            private(&mut out, 7, !to.autowrap_off);
        }
        if from.alt_screen != to.alt_screen {
            private(&mut out, 1049, to.alt_screen);
        }
        for &n in from.mouse.difference(&to.mouse) {
            private(&mut out, n, false);
        }
        for &n in to.mouse.difference(&from.mouse) {
            private(&mut out, n, true);
        }
        if from.focus_events != to.focus_events {
            private(&mut out, 1004, to.focus_events);
        }
        if from.bracketed_paste != to.bracketed_paste {
            private(&mut out, 2004, to.bracketed_paste);
        }
        if from.cursor_hidden != to.cursor_hidden {
            private(&mut out, 25, !to.cursor_hidden);
        }
        if from.kitty != to.kitty {
            if !from.kitty.is_empty() {
                out.extend_from_slice(format!("\x1b[<{}u", from.kitty.len()).as_bytes());
            }
            for flags in &to.kitty {
                out.extend_from_slice(format!("\x1b[>{flags}u").as_bytes());
            }
        }
        out
    }

    /// The sequences that take a terminal out of anything a program left it in.
    pub fn reset_bytes() -> Vec<u8> {
        let mut out = b"\x1b[r\x1b[?1049l\x1b[?1047l\x1b[?47l".to_vec();
        for n in MOUSE_MODES {
            out.extend_from_slice(format!("\x1b[?{n}l").as_bytes());
        }
        out.extend_from_slice(b"\x1b[?1004l\x1b[?2004l\x1b[?25h\x1b[?1l\x1b[?7h\x1b>\x1b[<8u\x1b[0m");
        out
    }

    /// What ends a seed: the reset, done where the old output left the
    /// cursor (`CSI r` homes it and `?1049l` restores a saved one, so a new
    /// shell's `CSI J` would erase the old lines), the character set and the
    /// attributes cleared again (`ESC 8` restores them too: G0 to ASCII,
    /// shifted in), and a new line below the old output.  Origin mode, which
    /// `ESC 8` also restores, is left: changing it homes the cursor, and
    /// with the margins reset by `CSI r` it changes no addressing.
    pub fn seed_end_bytes() -> Vec<u8> {
        [b"\x1b7".to_vec(), Modes::reset_bytes(), b"\x1b8\x1b(B\x0f\x1b[0m\r\n".to_vec()].concat()
    }

    /// Applies `CSI ? n h` (`set`) or `CSI ? n l`; false when `n` is not noted.
    fn set_private(&mut self, n: u16, set: bool) -> bool {
        match n {
            1 => self.cursor_keys_app = set,
            7 => self.autowrap_off = !set,
            25 => self.cursor_hidden = !set,
            47 | 1047 | 1049 => self.alt_screen = set,
            1004 => self.focus_events = set,
            2004 => self.bracketed_paste = set,
            n if MOUSE_MODES.contains(&n) => {
                if set {
                    self.mouse.insert(n);
                } else {
                    self.mouse.remove(&n);
                }
            }
            _ => return false,
        }
        true
    }

    /// Applies a kitty keyboard sequence `CSI <prefix> params u`.
    fn kitty(&mut self, prefix: u8, params: &[Option<u16>]) {
        let p = |i: usize| params.get(i).copied().flatten();
        match prefix {
            b'>' => {
                if self.kitty.len() == KITTY_MAX {
                    self.kitty.remove(0);
                }
                self.kitty.push(p(0).unwrap_or(0));
            }
            b'<' => {
                let n = p(0).unwrap_or(1).max(1) as usize;
                self.kitty.truncate(self.kitty.len().saturating_sub(n));
            }
            b'=' => {
                let flags = p(0).unwrap_or(0);
                // With nothing pushed, the change lands on a pushed level so
                // that `to_bytes` can restore it.
                if self.kitty.is_empty() {
                    self.kitty.push(0);
                }
                let top = self.kitty.last_mut().unwrap();
                match p(1).unwrap_or(1) {
                    1 => *top = flags,
                    2 => *top |= flags,
                    3 => *top &= !flags,
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The full state after the change.
    Mode(Modes),
    Title(String),
    Directory(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    /// After ESC.
    Esc,
    /// After ESC and an intermediate byte, until the final byte.
    EscIntermediate,
    /// After `ESC [`, collecting into `pending`.
    Csi,
    /// After `ESC ]`, collecting into `pending`.
    Osc,
    /// After an ESC inside an OSC: `\` ends it.
    OscEsc,
    /// Inside a DCS, APC, PM or SOS string, which is skipped.
    Str,
    /// After an ESC inside a skipped string.
    StrEsc,
}

pub struct Scanner {
    state: State,
    modes: Modes,
    pending: Vec<u8>,
    /// The sequence being collected outgrew its limit and will be skipped.
    overflow: bool,
}

const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;

impl Default for Scanner {
    fn default() -> Self {
        Scanner::new()
    }
}

impl Scanner {
    pub fn new() -> Scanner {
        Scanner { state: State::Ground, modes: Modes::default(), pending: Vec::new(), overflow: false }
    }

    pub fn modes(&self) -> &Modes {
        &self.modes
    }

    /// Scans `bytes`, calling `on_event` with the offsets within `bytes` of
    /// the start of the sequence that caused the event (0 when it began in an
    /// earlier chunk) and of the byte just after it.  A `Mode` event is given
    /// only when a sequence changed the modes.
    pub fn feed(&mut self, bytes: &[u8], mut on_event: impl FnMut(usize, usize, Event)) {
        let mut start = 0;
        for (i, &b) in bytes.iter().enumerate() {
            match self.state {
                State::Ground => {
                    if b == ESC {
                        self.begin();
                        start = i;
                    }
                }
                State::Esc => {
                    if b == ESC {
                        start = i;
                    } else if let Some(e) = self.esc(b) {
                        on_event(start, i + 1, e);
                    }
                }
                State::EscIntermediate => match b {
                    ESC => {
                        self.begin();
                        start = i;
                    }
                    CAN | SUB => self.state = State::Ground,
                    0x00..=0x2f | 0x7f => {}
                    _ => self.state = State::Ground,
                },
                State::Csi => match b {
                    ESC => {
                        self.begin();
                        start = i;
                    }
                    CAN | SUB => self.state = State::Ground,
                    0x00..=0x1f | 0x7f => {}
                    0x20..=0x3f => self.collect(b, CSI_MAX),
                    0x40..=0x7e => {
                        self.state = State::Ground;
                        if let Some(e) = self.csi(b) {
                            on_event(start, i + 1, e);
                        }
                    }
                    // Not part of any CSI: give up on it.
                    _ => self.state = State::Ground,
                },
                State::Osc => match b {
                    BEL => {
                        self.state = State::Ground;
                        if let Some(e) = self.osc() {
                            on_event(start, i + 1, e);
                        }
                    }
                    ESC => self.state = State::OscEsc,
                    CAN | SUB => self.state = State::Ground,
                    _ => self.collect(b, OSC_MAX + 8),
                },
                State::Str => match b {
                    ESC => self.state = State::StrEsc,
                    CAN | SUB => self.state = State::Ground,
                    _ => {}
                },
                State::OscEsc | State::StrEsc if b == b'\\' => {
                    let osc = self.state == State::OscEsc;
                    self.state = State::Ground;
                    if osc {
                        if let Some(e) = self.osc() {
                            on_event(start, i + 1, e);
                        }
                    }
                }
                State::OscEsc | State::StrEsc => {
                    // The ESC began a new sequence; the string is dropped.
                    self.begin();
                    start = i.saturating_sub(1);
                    if b == ESC {
                        start = i;
                    } else if let Some(e) = self.esc(b) {
                        on_event(start, i + 1, e);
                    }
                }
            }
        }
    }

    /// Handles `b`, not ESC, as the byte after an ESC.
    fn esc(&mut self, b: u8) -> Option<Event> {
        self.state = match b {
            0x00..=0x1f | 0x7f if b != CAN && b != SUB => State::Esc,
            0x20..=0x2f => State::EscIntermediate,
            b'[' => State::Csi,
            b']' => State::Osc,
            b'P' | b'_' | b'^' | b'X' => State::Str,
            _ => State::Ground,
        };
        if b == b'c' {
            // RIS, as `reset` sends: everything back to how a fresh terminal
            // starts, the alternate screen included.
            let before = std::mem::take(&mut self.modes);
            return (self.modes != before).then(|| Event::Mode(self.modes.clone()));
        }
        if b != b'=' && b != b'>' {
            return None;
        }
        let before = self.modes.keypad_app;
        self.modes.keypad_app = b == b'=';
        (self.modes.keypad_app != before).then(|| Event::Mode(self.modes.clone()))
    }

    fn begin(&mut self) {
        self.state = State::Esc;
        self.pending.clear();
        self.overflow = false;
    }

    fn collect(&mut self, b: u8, max: usize) {
        if self.pending.len() < max {
            self.pending.push(b);
        } else {
            self.overflow = true;
        }
    }

    /// Acts on a complete CSI with final byte `fin`.
    fn csi(&mut self, fin: u8) -> Option<Event> {
        if self.overflow {
            return None;
        }
        if self.pending == b"!" && fin == b'p' {
            // DECSTR, a soft reset: only what every terminal agrees it resets.
            let before = self.modes.clone();
            self.modes.cursor_hidden = false;
            self.modes.cursor_keys_app = false;
            self.modes.keypad_app = false;
            return (self.modes != before).then(|| Event::Mode(self.modes.clone()));
        }
        let (prefix, rest) = match self.pending.first() {
            Some(&p @ (b'<' | b'=' | b'>' | b'?')) => (p, &self.pending[1..]),
            _ => (0, &self.pending[..]),
        };
        if !rest.iter().all(|&c| c.is_ascii_digit() || c == b';') {
            return None;
        }
        let params: Vec<Option<u16>> = if rest.is_empty() {
            Vec::new()
        } else {
            rest.split(|&c| c == b';')
                .map(|p| std::str::from_utf8(p).ok()?.parse::<u32>().ok().map(|n| n.min(u16::MAX as u32) as u16))
                .collect()
        };
        let before = self.modes.clone();
        match (prefix, fin) {
            (b'?', b'h' | b'l') => {
                for n in params.into_iter().flatten() {
                    self.modes.set_private(n, fin == b'h');
                }
            }
            (b'<' | b'=' | b'>', b'u') => self.modes.kitty(prefix, &params),
            _ => return None,
        }
        (self.modes != before).then(|| Event::Mode(self.modes.clone()))
    }

    /// Acts on a complete OSC.
    fn osc(&mut self) -> Option<Event> {
        if self.overflow {
            return None;
        }
        let semi = self.pending.iter().position(|&c| c == b';')?;
        let payload = &self.pending[semi + 1..];
        if payload.len() > OSC_MAX {
            return None;
        }
        let text = String::from_utf8_lossy(payload).into_owned();
        match &self.pending[..semi] {
            b"0" | b"2" => Some(Event::Title(text)),
            b"7" => Some(Event::Directory(text)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(s: &mut Scanner, bytes: &[u8]) -> Vec<(usize, usize, Event)> {
        let mut out = Vec::new();
        s.feed(bytes, |a, b, e| out.push((a, b, e)));
        out
    }

    #[test]
    fn alt_screen_on_and_off() {
        let mut s = Scanner::new();
        let ev = events(&mut s, b"\x1b[?1049h");
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].0, ev[0].1), (0, 8));
        match &ev[0].2 {
            Event::Mode(m) => assert!(m.alt_screen),
            e => panic!("{e:?}"),
        }
        let ev = events(&mut s, b"\x1b[?1049l");
        assert_eq!(ev.len(), 1);
        assert!(!s.modes().alt_screen);
    }

    #[test]
    fn split_across_chunks() {
        let mut s = Scanner::new();
        assert!(events(&mut s, b"\x1b[?10").is_empty());
        let ev = events(&mut s, b"49h");
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].0, ev[0].1), (0, 3));
        assert!(s.modes().alt_screen);
    }

    #[test]
    fn offsets_mark_the_sequence() {
        let mut s = Scanner::new();
        let ev = events(&mut s, b"ab\x1b[?2004hcd");
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].0, ev[0].1), (2, 10));
    }

    #[test]
    fn several_params_in_one_sequence() {
        let mut s = Scanner::new();
        let ev = events(&mut s, b"\x1b[?1000;1006;2004h");
        assert_eq!(ev.len(), 1);
        assert_eq!(s.modes().mouse, BTreeSet::from([1000, 1006]));
        assert!(s.modes().bracketed_paste);
    }

    #[test]
    fn title_bel_and_st() {
        let mut s = Scanner::new();
        let ev = events(&mut s, b"\x1b]2;hello\x07");
        assert_eq!(ev, vec![(0, 10, Event::Title("hello".into()))]);
        let ev = events(&mut s, b"\x1b]0;w\x1b\\");
        assert_eq!(ev, vec![(0, 7, Event::Title("w".into()))]);
        let mut long = b"\x1b]2;".to_vec();
        long.extend(std::iter::repeat(b'x').take(5000));
        long.push(0x07);
        assert!(events(&mut s, &long).is_empty());
        let ev = events(&mut s, b"\x1b[?2004h");
        assert_eq!(ev.len(), 1);
        assert!(s.modes().bracketed_paste);
    }

    #[test]
    fn osc7_directory() {
        let mut s = Scanner::new();
        let ev = events(&mut s, b"\x1b]7;file://mac/Users/me/x\x07");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].2, Event::Directory("file://mac/Users/me/x".into()));
    }

    #[test]
    fn kitty_stack() {
        let mut s = Scanner::new();
        events(&mut s, b"\x1b[>1u");
        assert_eq!(s.modes().kitty, vec![1]);
        events(&mut s, b"\x1b[>5u");
        assert_eq!(s.modes().kitty, vec![1, 5]);
        events(&mut s, b"\x1b[<u");
        assert_eq!(s.modes().kitty, vec![1]);
        events(&mut s, b"\x1b[=3;1u");
        assert_eq!(s.modes().kitty, vec![3]);
    }

    #[test]
    fn to_bytes_round_trips() {
        let modes = Modes {
            alt_screen: true,
            mouse: BTreeSet::from([1002, 1006]),
            bracketed_paste: true,
            cursor_hidden: true,
            kitty: vec![1],
            ..Modes::default()
        };
        let mut s = Scanner::new();
        events(&mut s, &modes.to_bytes());
        assert_eq!(s.modes(), &modes);
    }

    #[test]
    fn ris_resets_every_mode() {
        let mut s = Scanner::new();
        events(&mut s, b"\x1b[?1049h\x1b[?1000h\x1b[?2004h\x1b[>1u\x1b=");
        let ev = events(&mut s, b"x\x1bcy");
        assert_eq!(ev, vec![(1, 3, Event::Mode(Modes::default()))]);
        assert_eq!(s.modes(), &Modes::default());
        // Nothing to reset: no event.
        assert!(events(&mut s, b"\x1bc").is_empty());
    }

    #[test]
    fn decstr_resets_the_soft_modes() {
        let mut s = Scanner::new();
        events(&mut s, b"\x1b[?1049h\x1b[?2004h\x1b[?25l\x1b[?1h\x1b=");
        let ev = events(&mut s, b"\x1b[!p");
        assert_eq!(ev.len(), 1);
        let want = Modes { alt_screen: true, bracketed_paste: true, ..Default::default() };
        assert_eq!(s.modes(), &want);
    }

    #[test]
    fn transition_reaches_the_target() {
        let a = Modes { alt_screen: true, mouse: BTreeSet::from([1000, 1006]), kitty: vec![1, 3], keypad_app: true, ..Default::default() };
        let b = Modes { mouse: BTreeSet::from([1002, 1006]), kitty: vec![5], cursor_hidden: true, autowrap_off: true, ..Default::default() };
        for (from, to) in [(&a, &b), (&b, &a), (&a, &a)] {
            let mut s = Scanner::new();
            events(&mut s, &from.to_bytes());
            events(&mut s, &Modes::transition(from, to));
            assert_eq!(s.modes(), to);
        }
        assert!(Modes::transition(&a, &a).is_empty());
    }

    #[test]
    fn unknown_sequences_do_not_desync() {
        let mut s = Scanner::new();
        let ev = events(&mut s, b"\x1b[38;2;1;2;3mX\x1bP0;1|hi\x1b\\\x1b[?25l");
        assert_eq!(ev.len(), 1);
        assert!(matches!(ev[0].2, Event::Mode(_)));
        assert!(s.modes().cursor_hidden);
    }
}
