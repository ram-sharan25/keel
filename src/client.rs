//! A blocking client for the owner's socket, for tests, scripts and tools.

use crate::protocol::{self, Frame, Request};
use crate::pty::Size;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

pub struct Client {
    pub socket: PathBuf,
}

pub fn new(socket: impl Into<PathBuf>) -> Client {
    Client { socket: socket.into() }
}

/// Reads one line and parses it; an `ok: false` reply becomes an error.
fn read_reply(stream: &mut UnixStream) -> io::Result<serde_json::Value> {
    // Read byte by byte so nothing past the newline is consumed: after an
    // attach reply the frames follow on the same stream.
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if stream.read(&mut byte)? == 0 {
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
    }
    if line.is_empty() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "no reply from owner"));
    }
    let value: serde_json::Value = serde_json::from_slice(&line)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if value.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        let msg = value.get("error").and_then(|v| v.as_str()).unwrap_or("error");
        return Err(io::Error::other(msg.to_string()));
    }
    Ok(value)
}

fn send_request(stream: &mut UnixStream, request: &Request) -> io::Result<()> {
    let mut line = serde_json::to_string(request).map_err(io::Error::other)?;
    line.push('\n');
    stream.write_all(line.as_bytes())
}

impl Client {
    /// Connect, write one line, read one line, parse it.
    pub fn call(&self, request: &Request) -> io::Result<serde_json::Value> {
        let mut stream = UnixStream::connect(&self.socket)?;
        send_request(&mut stream, request)?;
        read_reply(&mut stream)
    }

    /// Attach to a terminal; the reply line is `info`, frames follow.
    pub fn attach(&self, id: &str) -> io::Result<Attached> {
        let mut stream = UnixStream::connect(&self.socket)?;
        send_request(&mut stream, &Request::Attach { id: id.to_string() })?;
        let info = read_reply(&mut stream)?;
        Ok(Attached { info, stream })
    }
}

pub struct Attached {
    pub info: serde_json::Value,
    stream: UnixStream,
}

impl Attached {
    pub fn next_frame(&mut self) -> io::Result<Option<Frame>> {
        protocol::read_frame(&mut self.stream)
    }

    /// A second handle on the stream, for a thread that sends input while
    /// this one reads frames.
    pub fn writer(&self) -> io::Result<UnixStream> {
        self.stream.try_clone()
    }

    pub fn send_input(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.write_all(&protocol::encode(protocol::INPUT, bytes))
    }

    pub fn send_size(&mut self, size: Size) -> io::Result<()> {
        self.stream
            .write_all(&protocol::encode(protocol::SIZE, &protocol::size_payload(size)))
    }

    /// Output bytes and sizes seen before the `r` frame.
    pub fn collect_until_replayed(&mut self) -> io::Result<(Vec<u8>, Vec<Size>)> {
        let (mut bytes, mut sizes) = (Vec::new(), Vec::new());
        loop {
            match self.next_frame()? {
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "stream ended before the replayed frame",
                    ))
                }
                Some(f) => match f.kind {
                    protocol::OUTPUT => bytes.extend(f.payload),
                    protocol::SIZE => sizes.extend(protocol::parse_size(&f.payload)),
                    protocol::REPLAYED => return Ok((bytes, sizes)),
                    _ => {}
                },
            }
        }
    }
}
