//! Wire types: one-line JSON requests and replies, and the binary frames an
//! attached viewer exchanges with the owner.  See `docs/PROTOCOL.md`.

use crate::pty::Size;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read};

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
pub enum Request {
    Start(StartRequest),
    List,
    Write { id: String, b64: String },
    Attach { id: String },
    Resize { id: String, cols: u16, rows: u16 },
    Kill {
        id: String,
        #[serde(default)]
        forget: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartRequest {
    pub id: Option<String>,
    pub cmd: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
    #[serde(default = "yes")]
    pub file: bool,
    pub history: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalInfo {
    pub id: String,
    pub alive: bool,
    pub exit: Option<i32>,
    pub cmd: Vec<String>,
    pub start_dir: String,
    pub cwd: String,
    pub pid: i32,
    pub cols: u16,
    pub rows: u16,
    pub viewers: usize,
    pub title: Option<String>,
    pub fullscreen: bool,
    pub kept_bytes: u64,
    pub file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListReply {
    pub ok: bool,
    pub instance: String,
    pub terminals: Vec<TerminalInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartReply {
    pub ok: bool,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorReply {
    pub ok: bool,
    pub error: String,
}

pub fn ok_line() -> String {
    "{\"ok\":true}\n".to_string()
}

pub fn error_line(msg: &str) -> String {
    let reply = ErrorReply { ok: false, error: msg.to_string() };
    let mut line = serde_json::to_string(&reply).expect("error reply serializes");
    line.push('\n');
    line
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub fn b64encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | (b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Standard base64 with padding; `None` on anything else.
pub fn b64decode(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    if text.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    for (q, quad) in text.chunks(4).enumerate() {
        let last = q == text.len() / 4 - 1;
        let pad = quad.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for (i, &c) in quad[..4 - pad].iter().enumerate() {
            let v = B64.iter().position(|&b| b == c)? as u32;
            n |= v << (18 - 6 * i);
        }
        out.extend_from_slice(&n.to_be_bytes()[1..4 - pad]);
    }
    Some(out)
}

/// Frame types.  `OUTPUT`, `SIZE`, `TITLE`, `REPLAYED` and `EXIT` go from the
/// owner to the viewer; `INPUT` and `SIZE` go from the viewer to the owner.
pub const OUTPUT: u8 = b'o';
pub const SIZE: u8 = b's';
pub const TITLE: u8 = b't';
pub const REPLAYED: u8 = b'r';
pub const EXIT: u8 = b'x';
pub const INPUT: u8 = b'i';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

/// A type byte, a big-endian u32 payload length, then the payload.
pub fn encode(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// The largest payload `read_frame` accepts.
pub const FRAME_MAX: usize = 16 * 1024 * 1024;

/// The longest request line the owner reads, newline included: room for a
/// `write` carrying a whole input queue in base64.
pub const LINE_MAX: usize = 32 * 1024 * 1024;

/// `None` at a clean EOF before a header; an error on a truncated frame or
/// one whose header claims more than `FRAME_MAX`.
pub fn read_frame(r: &mut dyn Read) -> io::Result<Option<Frame>> {
    let mut kind = [0u8; 1];
    loop {
        match r.read(&mut kind) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > FRAME_MAX {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too long"));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some(Frame { kind: kind[0], payload }))
}

pub fn size_payload(size: Size) -> Vec<u8> {
    format!("[{},{}]", size.cols, size.rows).into_bytes()
}

pub fn parse_size(payload: &[u8]) -> Option<Size> {
    let [cols, rows]: [u16; 2] = serde_json::from_slice(payload).ok()?;
    Some(Size { cols, rows })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_request_round_trip() {
        let line = r#"{"op":"start","cmd":["zsh"],"cwd":"/tmp","cols":80,"rows":24}"#;
        let req: Request = serde_json::from_str(line).unwrap();
        let Request::Start(ref s) = req else { panic!("not start") };
        assert!(s.file);
        assert_eq!(s.history, None);
        assert!(s.env.is_empty());
        let again: Request = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(req, again);
    }

    #[test]
    fn kill_defaults() {
        let r: Request = serde_json::from_str(r#"{"op":"kill","id":"t1"}"#).unwrap();
        assert_eq!(r, Request::Kill { id: "t1".into(), forget: false });
        let r: Request = serde_json::from_str(r#"{"op":"kill","id":"t1","forget":true}"#).unwrap();
        assert_eq!(r, Request::Kill { id: "t1".into(), forget: true });
        assert!(serde_json::from_str::<Request>(r#"{"op":"kill","id":"t1","signal":9}"#).is_err());
    }

    #[test]
    fn frame_round_trip() {
        assert_eq!(encode(OUTPUT, b"abc"), [b'o', 0, 0, 0, 3, b'a', b'b', b'c']);
        let mut bytes = encode(OUTPUT, b"abc");
        bytes.extend(encode(EXIT, b"0"));
        let mut r = &bytes[..];
        assert_eq!(read_frame(&mut r).unwrap(), Some(Frame { kind: OUTPUT, payload: b"abc".to_vec() }));
        assert_eq!(read_frame(&mut r).unwrap(), Some(Frame { kind: EXIT, payload: b"0".to_vec() }));
        assert_eq!(read_frame(&mut r).unwrap(), None);
    }

    #[test]
    fn frame_truncated_is_error() {
        let bytes = [b'o', 0, 0, 0, 10, b'a', b'b', b'c'];
        assert!(read_frame(&mut &bytes[..]).is_err());
    }

    #[test]
    fn frame_too_long_is_error() {
        let bytes = [b'i', 0x01, 0, 0, 1];
        let err = read_frame(&mut &bytes[..]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn size_payload_round_trip() {
        let s = Size { cols: 100, rows: 30 };
        assert_eq!(parse_size(&size_payload(s)), Some(s));
    }

    #[test]
    fn b64_round_trip() {
        for (plain, coded) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("hello\n", "aGVsbG8K")] {
            assert_eq!(b64encode(plain.as_bytes()), coded);
            assert_eq!(b64decode(coded).unwrap(), plain.as_bytes());
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(b64decode(&b64encode(&all)).unwrap(), all);
        for bad in ["Zg=", "Z===", "Zg==Zg==", "Zm9!", "Zm 9"] {
            assert_eq!(b64decode(bad), None, "{bad}");
        }
    }
}
