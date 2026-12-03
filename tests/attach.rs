mod common;

use keel::protocol::{self, Frame, Request};
use keel::pty::Size;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// A viewer on a raw stream, so a test can time out a read and keep a
/// stream it never reads from.
struct Viewer {
    stream: BufReader<UnixStream>,
}

fn attach(owner: &common::Owner, id: &str) -> Viewer {
    let mut stream = UnixStream::connect(&owner.paths.socket).unwrap();
    let line = serde_json::to_string(&Request::Attach { id: id.to_string() }).unwrap();
    stream.write_all(format!("{line}\n").as_bytes()).unwrap();
    let mut stream = BufReader::new(stream);
    let mut reply = String::new();
    stream.read_line(&mut reply).unwrap();
    let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(v["ok"], true, "{reply}");
    assert_eq!(v["id"], id, "{reply}");
    Viewer { stream }
}

impl Viewer {
    /// The next frame, failing the test after `limit`.
    fn frame(&mut self, limit: Duration) -> Option<Frame> {
        self.stream.get_ref().set_read_timeout(Some(limit)).unwrap();
        protocol::read_frame(&mut self.stream).unwrap()
    }

    fn send(&mut self, kind: u8, payload: &[u8]) {
        self.stream.get_mut().write_all(&protocol::encode(kind, payload)).unwrap();
    }

    fn send_size(&mut self, size: Size) {
        self.send(protocol::SIZE, &protocol::size_payload(size));
    }

    /// Output bytes until `x`; returns them and the exit payload.
    fn read_to_exit(&mut self, limit: Duration) -> (Vec<u8>, String) {
        let deadline = Instant::now() + limit;
        let mut out = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no exit frame within {limit:?}");
            let f = self.frame(left).expect("stream ended before the exit frame");
            match f.kind {
                protocol::OUTPUT => out.extend(f.payload),
                protocol::EXIT => return (out, String::from_utf8(f.payload).unwrap()),
                _ => {}
            }
        }
    }

    /// Read frames until the output since this call contains `text`;
    /// returns the sizes seen on the way.
    fn wait_for(&mut self, text: &str, limit: Duration) -> Vec<Size> {
        let deadline = Instant::now() + limit;
        let (mut out, mut sizes) = (Vec::new(), Vec::new());
        loop {
            if String::from_utf8_lossy(&out).contains(text) {
                return sizes;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "{text:?} not seen within {limit:?}; saw {:?}",
                String::from_utf8_lossy(&out)
            );
            let f = match self.stream.get_ref().set_read_timeout(Some(left)) {
                Ok(()) => match protocol::read_frame(&mut self.stream) {
                    Ok(Some(f)) => f,
                    Ok(None) => panic!("stream ended waiting for {text:?}"),
                    Err(_) => continue,
                },
                Err(e) => panic!("{e}"),
            };
            match f.kind {
                protocol::OUTPUT => out.extend(f.payload),
                protocol::SIZE => sizes.extend(protocol::parse_size(&f.payload)),
                _ => {}
            }
        }
    }
}

/// Poll `list` until `id`'s size is `size`.
fn wait_size(owner: &common::Owner, id: &str, size: Size, limit: Duration) {
    let deadline = Instant::now() + limit;
    loop {
        let t = owner.info(id).unwrap();
        if t["cols"] == size.cols && t["rows"] == size.rows {
            return;
        }
        assert!(Instant::now() < deadline, "size {size:?} not applied within {limit:?}: {t}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn replay_then_live_has_no_gap_or_overlap() {
    let owner = common::start();
    let script = "i=0; while [ $i -lt 400 ]; do i=$((i+1)); echo tick $i; sleep 0.01; done";
    let id = owner.start_shell(None, script, Size { cols: 80, rows: 24 });
    let mut a = attach(&owner, &id);
    for _ in 0..40 {
        a.frame(Duration::from_secs(10)).expect("frame for A");
    }
    drop(a);
    std::thread::sleep(Duration::from_millis(500));
    let mut b = attach(&owner, &id);
    let (out, exit) = b.read_to_exit(Duration::from_secs(60));
    assert_eq!(exit, "0");
    let ticks: Vec<u32> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter_map(|l| l.strip_prefix("tick ").map(|n| n.parse().unwrap()))
        .collect();
    assert_eq!(ticks, (1..=400).collect::<Vec<_>>());
}

#[test]
fn six_viewers_at_random_moments_match_the_program() {
    // A 32 MiB tail, so the test keeps meaning "every byte" once the cap exists.
    let owner = common::start_with(&[("KEEL_TAIL_MAX", "33554432")]);
    let script = "i=0; while [ $i -lt 400000 ]; do i=$((i+1)); echo n$i the quick brown fox; done";
    let id = owner.start_shell(None, script, Size { cols: 100, rows: 30 });
    let started = Instant::now();
    let readers: Vec<_> = [0u64, 50, 200, 400, 700, 1000]
        .into_iter()
        .map(|at| {
            let socket = owner.paths.socket.clone();
            let id = id.clone();
            std::thread::spawn(move || {
                if let Some(wait) = Duration::from_millis(at).checked_sub(started.elapsed()) {
                    std::thread::sleep(wait);
                }
                let mut a = keel::client::new(socket).attach(&id).unwrap();
                let mut out = Vec::new();
                loop {
                    let f = a.next_frame().unwrap().expect("stream ended before x");
                    match f.kind {
                        protocol::OUTPUT => out.extend(f.payload),
                        protocol::EXIT => return (at, out),
                        _ => {}
                    }
                }
            })
        })
        .collect();
    let streams: Vec<_> = readers.into_iter().map(|r| r.join().unwrap()).collect();
    let (whole, exit) = attach(&owner, &id).read_to_exit(Duration::from_secs(30));
    assert_eq!(exit, "0");
    eprintln!("six_viewers: whole output {} bytes", whole.len());
    assert!(whole.len() > 10_000_000, "{}", whole.len());
    for (at, out) in streams {
        assert!(out == whole, "viewer at {at} ms: {} bytes, whole {}", out.len(), whole.len());
    }
}

#[test]
fn exit_frame_carries_status() {
    let owner = common::start();
    let id = owner.start_shell(None, "exit 3", Size { cols: 80, rows: 24 });
    let (_, exit) = attach(&owner, &id).read_to_exit(Duration::from_secs(5));
    assert_eq!(exit, "3");
    assert_eq!(owner.wait_ended(&id, Duration::from_secs(5))["exit"], 3);
}

#[test]
fn resize_verb_and_frame_reach_the_program() {
    let owner = common::start();
    let id = owner.start_shell(None, "while true; do stty size; sleep 0.2; done", Size { cols: 80, rows: 24 });
    let mut v = attach(&owner, &id);
    v.wait_for("24 80", Duration::from_secs(5));
    owner
        .client()
        .call(&Request::Resize { id: id.clone(), cols: 100, rows: 30 })
        .unwrap();
    let sizes = v.wait_for("30 100", Duration::from_secs(1));
    assert!(sizes.contains(&Size { cols: 100, rows: 30 }), "{sizes:?}");
    v.send_size(Size { cols: 120, rows: 40 });
    v.wait_for("40 120", Duration::from_secs(1));
    let err = owner
        .client()
        .call(&Request::Resize { id: "nosuch".into(), cols: 10, rows: 10 })
        .unwrap_err();
    assert_eq!(err.to_string(), "no such terminal");
    owner.client().call(&Request::Kill { id: id.clone(), forget: false }).unwrap();
    owner.wait_ended(&id, Duration::from_secs(4));
    owner
        .client()
        .call(&Request::Resize { id: id.clone(), cols: 50, rows: 20 })
        .unwrap();
    assert_eq!(owner.info(&id).unwrap()["cols"], 120);
}

#[test]
fn last_typist_decides_the_size() {
    let owner = common::start();
    let id = owner.start_shell(None, "while true; do read l; stty size; done", Size { cols: 70, rows: 20 });
    let mut a = attach(&owner, &id);
    let mut b = attach(&owner, &id);
    let small = Size { cols: 80, rows: 24 };
    let large = Size { cols: 100, rows: 30 };
    // Nobody has typed: any viewer's size applies, so B's, sent last, wins.
    a.send_size(small);
    wait_size(&owner, &id, small, Duration::from_secs(2));
    b.send_size(large);
    wait_size(&owner, &id, large, Duration::from_secs(2));
    // A types and becomes the typist.
    a.send(protocol::INPUT, b"a\n");
    a.wait_for("30 100", Duration::from_secs(2));
    a.send_size(small);
    a.send(protocol::INPUT, b"a\n");
    a.wait_for("24 80", Duration::from_secs(2));
    b.wait_for("24 80", Duration::from_secs(2));
    // B is not the typist: its size is remembered, not applied.
    b.send_size(large);
    std::thread::sleep(Duration::from_millis(300));
    a.send(protocol::INPUT, b"a\n");
    b.wait_for("24 80", Duration::from_secs(2));
    assert_eq!(owner.info(&id).unwrap()["cols"], 80);
    // B types: its remembered size applies first.
    b.send(protocol::INPUT, b"b\n");
    b.wait_for("30 100", Duration::from_secs(2));
    wait_size(&owner, &id, large, Duration::from_secs(1));
}

#[test]
fn slow_viewer_is_dropped() {
    let owner = common::start();
    // About 42 MB, well past the queue limit, so a viewer that never reads
    // must pass it.
    let id = owner.start_shell(None, "yes 'the quick brown fox' | head -n 2000000", Size { cols: 80, rows: 24 });
    let mut slow = attach(&owner, &id);
    let deadline = Instant::now() + Duration::from_secs(10);
    while owner.info(&id).unwrap()["viewers"] != 0 {
        assert!(Instant::now() < deadline, "slow viewer still attached after 10 s");
        std::thread::sleep(Duration::from_millis(20));
    }
    // What the socket already holds may still be read; then it is closed.
    let mut read = 0usize;
    loop {
        assert!(Instant::now() < deadline, "socket still open after 10 s ({read} bytes read)");
        // macOS refuses the option once the owner has closed the socket;
        // the read then ends at once.
        let _ = slow.stream.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
        match protocol::read_frame(&mut slow.stream) {
            Ok(Some(f)) => read += f.payload.len(),
            Ok(None) | Err(_) => break,
        }
    }
    assert!(read < 16 * 1024 * 1024, "{read} bytes reached a dropped viewer");
    let t = owner.wait_ended(&id, Duration::from_secs(30));
    assert_eq!(t["exit"], 0, "{t}");
    assert_eq!(t["viewers"], 0, "{t}");
}

#[test]
fn attach_unknown_id_is_an_error() {
    let owner = common::start();
    let err = owner.client().attach("nosuch").err().expect("attach to an unknown id fails");
    assert_eq!(err.to_string(), "no such terminal");
}
