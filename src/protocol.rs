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

/// `None` at a clean EOF before a header; an error on a truncated frame.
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
    let mut payload = vec![0u8; u32::from_be_bytes(len) as usize];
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
    fn size_payload_round_trip() {
        let s = Size { cols: 100, rows: 30 };
        assert_eq!(parse_size(&size_payload(s)), Some(s));
    }
}
