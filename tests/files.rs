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

fn start_with_history(owner: &common::Owner, id: &str, old: &str, script: &str) -> Result<serde_json::Value, String> {
    owner.client().call(&Request::Start(StartRequest {
        id: Some(id.into()),
        cmd: vec!["/bin/sh".into(), "-c".into(), script.into()],
        cwd: owner.dir().to_str().unwrap().into(),
        env: common::shell_env(&[]),
        cols: 80,
        rows: 24,
        file: true,
        history: Some(old.into()),
    }))
    .map_err(|e| e.to_string())
}

fn replay_bytes(owner: &common::Owner, id: &str) -> Vec<u8> {
    let mut a = owner.client().attach(id).unwrap();
    let mut bytes = Vec::new();
    loop {
        let f = a.next_frame().unwrap().expect("stream ended before r");
        match f.kind {
            protocol::REPLAYED => return bytes,
            protocol::OUTPUT => bytes.extend(f.payload),
            _ => {}
        }
    }
}

/// The reset a seed ends with, spelled out rather than taken from the code.
/// `ESC 8` also restores the character sets `ESC 7` saved, so G0 is set to
/// ASCII and shifted in after it: a shell killed in line drawing would
/// otherwise leave the new shell drawing line graphics.
fn reset_kept_cursor() -> Vec<u8> {
    [b"\x1b7".to_vec(), keel::modes::Modes::reset_bytes(), b"\x1b8\x1b(B\x0f\x1b[0m\r\n".to_vec()].concat()
}

#[test]
fn history_seeds_a_new_terminal_after_a_reset() {
    let owner = common::start();
    let a = owner.start_shell(Some("a"), "printf 'old line\\n\\033[?1049hjunk'; sleep 30", S80);
    let deadline = Instant::now() + Duration::from_secs(5);
    while owner.info(&a).unwrap()["fullscreen"] != true {
        assert!(Instant::now() < deadline, "never full-screen");
        std::thread::sleep(Duration::from_millis(20));
    }
    owner.client().call(&Request::Kill { id: a.clone(), forget: false }).unwrap();
    let ended = owner.wait_ended(&a, Duration::from_secs(10));
    assert_eq!(ended["exit"], 129);
    assert!(raw_path(&owner, &a).exists());

    start_with_history(&owner, "b", &a, "echo new line; sleep 30").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    // The reset keeps the cursor where the old output left it (`CSI r` and
    // `?1049l` move it; a new shell's `CSI J` would then erase the old lines)
    // and ends on a new line below them.
    let want = [b"old line\r\n\x1b[?1049h".to_vec(), reset_kept_cursor(), b"new line\r\n".to_vec()].concat();
    let got = loop {
        let got = replay_bytes(&owner, "b");
        if got.ends_with(b"new line\r\n") || Instant::now() > deadline {
            break got;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(String::from_utf8_lossy(&got), String::from_utf8_lossy(&want));
    assert_eq!(owner.info("b").unwrap()["fullscreen"], false);
    assert!(!raw_path(&owner, &a).exists());
    assert!(!owner.paths.terminals_dir().join("a.meta").exists());
    assert!(owner.info(&a).is_none());
    // The seed is in the new file too.
    let file = output(&read_frames(&raw_path(&owner, "b")).unwrap());
    assert!(file.starts_with(b"old line\r\n\x1b[?1049h"));
    owner.client().call(&Request::Kill { id: "b".into(), forget: true }).unwrap();
}

#[test]
fn history_without_a_file_is_an_error() {
    let owner = common::start();
    assert_eq!(start_with_history(&owner, "b", "nope", "true").unwrap_err(), "no history for nope");
    assert!(owner.info("b").is_none());
}

#[test]
fn history_of_a_running_terminal_is_refused() {
    let owner = common::start();
    let a = owner.start_shell(Some("a"), "echo x; sleep 30", S80);
    assert!(start_with_history(&owner, "b", &a, "true").unwrap_err().contains("still running"));
    assert!(raw_path(&owner, &a).exists());
    owner.client().call(&Request::Kill { id: a, forget: true }).unwrap();
}

#[test]
fn forget_removes_the_file() {
    let owner = common::start();
    let id = owner.start_shell(None, "echo hi; sleep 30", S80);
    wait_kept(&owner, &id, 1);
    assert!(raw_path(&owner, &id).exists());
    owner.client().call(&Request::Kill { id: id.clone(), forget: true }).unwrap();
    assert!(owner.info(&id).is_none());
    // The program ends after the kill; its end must not bring .meta back.
    std::thread::sleep(Duration::from_millis(500));
    assert!(!raw_path(&owner, &id).exists());
    assert!(!owner.paths.terminals_dir().join(format!("{id}.meta")).exists());
}

#[test]
fn ended_files_are_swept() {
    let owner = common::start_with(&[("KEEL_RETENTION_SECS", "2")]);
    let gone = owner.start_shell(Some("gone"), "echo bye", S80);
    let live = owner.start_shell(Some("live"), "echo hi; sleep 60", S80);
    owner.wait_ended(&gone, Duration::from_secs(5));
    assert!(raw_path(&owner, &gone).exists());
    // A .raw with no .meta, older than the retention, goes too.
    let orphan = owner.paths.terminals_dir().join("orphan.raw");
    std::fs::write(&orphan, b"").unwrap();
    std::thread::sleep(Duration::from_secs(4));
    assert!(!raw_path(&owner, &gone).exists());
    assert!(!owner.paths.terminals_dir().join("gone.meta").exists());
    assert!(owner.info(&gone).is_none());
    assert!(!orphan.exists());
    assert!(raw_path(&owner, &live).exists());
    assert_eq!(owner.info(&live).unwrap()["alive"], true);
    owner.client().call(&Request::Kill { id: live, forget: true }).unwrap();
}

#[test]
fn ended_terminals_without_a_file_are_swept() {
    let owner = common::start_with(&[("KEEL_RETENTION_SECS", "2")]);
    owner
        .client()
        .call(&Request::Start(StartRequest {
            id: Some("nofile".into()),
            cmd: vec!["/bin/sh".into(), "-c".into(), "echo bye".into()],
            cwd: owner.dir().to_str().unwrap().into(),
            env: common::shell_env(&[]),
            cols: 80,
            rows: 24,
            file: false,
            history: None,
        }))
        .unwrap();
    let live = owner.start_shell(Some("live"), "sleep 60", S80);
    owner.wait_ended("nofile", Duration::from_secs(5));
    std::thread::sleep(Duration::from_secs(4));
    assert!(owner.info("nofile").is_none());
    assert_eq!(owner.info(&live).unwrap()["alive"], true);
    owner.client().call(&Request::Kill { id: live, forget: true }).unwrap();
}

#[test]
fn an_ended_terminal_replays_from_its_file_and_frees_its_tail() {
    let owner = common::start();
    // A size change and a mode along the tail, then a pause to replay it live.
    let script = "printf '\\033[?2004hone\\n'; sleep 0.5; printf 'two\\n'; sleep 1";
    let id = owner.start_shell(None, script, S80);
    std::thread::sleep(Duration::from_millis(200));
    owner.client().call(&Request::Resize { id: id.clone(), cols: 100, rows: 30 }).unwrap();
    wait_kept(&owner, &id, 15);
    let deadline = Instant::now() + Duration::from_secs(5);
    let live = loop {
        let mut a = owner.client().attach(&id).unwrap();
        let (bytes, sizes) = a.collect_until_replayed().unwrap();
        if bytes.ends_with(b"two\r\n") {
            break (bytes, sizes);
        }
        assert!(Instant::now() < deadline, "no two");
        std::thread::sleep(Duration::from_millis(20));
    };
    let kept = owner.wait_ended(&id, Duration::from_secs(5))["kept_bytes"].clone();
    let mut a = owner.client().attach(&id).unwrap();
    assert_eq!(a.collect_until_replayed().unwrap(), live);
    assert_eq!(owner.info(&id).unwrap()["kept_bytes"], kept);

    // Twelve terminals of 4 MiB each, ended: their tails are not held.
    let ids: Vec<String> = (0..12)
        .map(|_| owner.start_shell(None, "head -c 4400000 /dev/zero | tr '\\0' x | fold -w 100", S80))
        .collect();
    for id in &ids {
        owner.wait_ended(id, Duration::from_secs(30));
    }
    let held = owner.allocated_kib();
    eprintln!("twelve ended 4 MiB terminals: owner holds {held} KiB");
    assert!(held < 8 * 1024, "owner holds {held} KiB");
    let replay = replay_bytes(&owner, &ids[0]);
    assert!(replay.len() > 4_000_000 && replay.ends_with(b"xxxx"), "{}", replay.len());
}
