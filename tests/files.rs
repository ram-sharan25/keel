mod common;

use keel::history::read_frames;
use keel::protocol::{self, Frame, Request, StartRequest};
use keel::pty::Size;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

const S80: Size = Size { cols: 80, rows: 24 };

fn raw_path(owner: &common::Owner, id: &str) -> std::path::PathBuf {
    owner.paths.terminals_dir().join(format!("{id}.raw"))
}

/// The file's frames with adjacent `o` frames joined.
fn flat(frames: &[Frame]) -> Vec<(u8, Vec<u8>)> {
    let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
    for f in frames {
        match out.last_mut() {
            Some((protocol::OUTPUT, p)) if f.kind == protocol::OUTPUT => p.extend(&f.payload),
            _ => out.push((f.kind, f.payload.clone())),
        }
    }
    out
}

fn output(frames: &[Frame]) -> Vec<u8> {
    frames.iter().filter(|f| f.kind == protocol::OUTPUT).flat_map(|f| f.payload.clone()).collect()
}

fn wait_kept(owner: &common::Owner, id: &str, at_least: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while owner.info(id).unwrap()["kept_bytes"].as_u64().unwrap() < at_least {
        assert!(Instant::now() < deadline, "nothing kept");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn file_holds_frames_and_sizes() {
    let owner = common::start();
    // \r\n: the pty turns each \n the program prints into \r\n.
    let id = owner.start_shell(None, "printf 'a\\nb\\n'; sleep 1; printf 'c\\n'", S80);
    wait_kept(&owner, &id, 6);
    owner.client().call(&Request::Resize { id: id.clone(), cols: 100, rows: 30 }).unwrap();
    let t = owner.wait_ended(&id, Duration::from_secs(10));
    let path = raw_path(&owner, &id);
    assert_eq!(t["file"], path.to_str().unwrap());
    let size = |c: u16, r: u16| (protocol::SIZE, protocol::size_payload(Size { cols: c, rows: r }));
    assert_eq!(
        flat(&read_frames(&path).unwrap()),
        vec![
            size(80, 24),
            (protocol::OUTPUT, b"a\r\nb\r\n".to_vec()),
            size(100, 30),
            (protocol::OUTPUT, b"c\r\n".to_vec()),
        ]
    );
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    let meta_path = owner.paths.terminals_dir().join(format!("{id}.meta"));
    assert_eq!(std::fs::metadata(&meta_path).unwrap().permissions().mode() & 0o777, 0o600);
    let meta: serde_json::Value = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["id"], id.as_str());
    assert_eq!(meta["cmd"][0], "/bin/sh");
    assert_eq!(meta["start_dir"], owner.dir().to_str().unwrap());
    assert_eq!(meta["exit"], 0);
    assert!(meta["started"].as_u64().unwrap() > 0 && meta["ended"].as_u64().is_some());
}

#[test]
fn file_is_capped() {
    let owner = common::start_with(&[("KEEL_FILE_MAX", "131072"), ("KEEL_TAIL_MAX", "65536")]);
    let id = owner.start_shell(None, "seq 1 150000 | sed 's/^/line /'", S80);
    owner.wait_ended(&id, Duration::from_secs(30));
    let path = raw_path(&owner, &id);
    let size = std::fs::metadata(&path).unwrap().len();
    assert!(size <= 131072 + 65536, "file is {size} bytes");
    assert!(size > 65536, "file is {size} bytes");
    // What the owner shows a viewer after the exit is the end of the file.
    let mut a = owner.client().attach(&id).unwrap();
    let mut replayed = Vec::new();
    loop {
        let f = a.next_frame().unwrap().expect("stream ended before r");
        if f.kind == protocol::REPLAYED {
            break;
        }
        if f.kind == protocol::OUTPUT {
            replayed.extend(f.payload);
        }
    }
    let file = output(&read_frames(&path).unwrap());
    assert!(replayed.len() <= file.len());
    assert!(file.ends_with(&replayed), "the file does not end with the owner's replay");
    assert!(file.ends_with(b"line 150000\r\n"));
}

#[test]
fn no_file_option() {
    let owner = common::start();
    let reply = owner
        .client()
        .call(&Request::Start(StartRequest {
            id: Some("nofile".into()),
            cmd: vec!["/bin/sh".into(), "-c".into(), "echo hi".into()],
            cwd: owner.dir().to_str().unwrap().into(),
            env: common::shell_env(&[]),
            cols: 80,
            rows: 24,
            file: false,
            history: None,
        }))
        .unwrap();
    assert_eq!(reply["id"], "nofile");
    let t = owner.wait_ended("nofile", Duration::from_secs(5));
    assert!(t["file"].is_null());
    assert!(!raw_path(&owner, "nofile").exists());
    assert!(!owner.paths.terminals_dir().join("nofile.meta").exists());
}

#[test]
fn fullscreen_bytes_are_not_in_the_file() {
    let owner = common::start();
    let script = "printf 'one\\ntwo\\n'; \
                  printf '\\033[?1049h%s' \"$(head -c 100000 /dev/zero | tr '\\0' x)\"; \
                  sleep 0.5; printf '\\033[?1049l'; printf 'three\\n'";
    let id = owner.start_shell(None, script, S80);
    owner.wait_ended(&id, Duration::from_secs(10));
    assert_eq!(
        String::from_utf8_lossy(&output(&read_frames(&raw_path(&owner, &id)).unwrap())),
        "one\r\ntwo\r\n\x1b[?1049h\x1b[?1049lthree\r\n"
    );
}
