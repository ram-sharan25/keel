mod common;

use keel::protocol::{b64encode, Request};
use keel::pty::Size;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const SIZE: Size = Size { cols: 80, rows: 24 };

fn wait_for_file(path: &std::path::Path, limit: Duration) -> String {
    let deadline = Instant::now() + limit;
    loop {
        if let Ok(s) = std::fs::read_to_string(path) {
            if s.ends_with('\n') {
                return s;
            }
        }
        assert!(Instant::now() < deadline, "{path:?} not written within {limit:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn start_list_shows_facts() {
    let owner = common::start();
    let dir = tempfile::tempdir().unwrap();
    let id = owner.start_cmd(
        Some("t-facts"),
        &["/bin/sh", "-c", "echo ready; sleep 30"],
        dir.path(),
        common::shell_env(&[]),
        SIZE,
    );
    assert_eq!(id, "t-facts");
    let reply = owner.client().call(&Request::List).unwrap();
    let terms = reply["terminals"].as_array().unwrap();
    assert_eq!(terms.len(), 1, "{reply}");
    let t = &terms[0];
    assert_eq!(t["id"], "t-facts");
    assert_eq!(t["alive"], true);
    assert!(t["exit"].is_null());
    assert_eq!(t["cmd"][0], "/bin/sh");
    assert_eq!(t["start_dir"], dir.path().to_str().unwrap());
    assert!(t["pid"].as_i64().unwrap() > 0);
    assert_eq!(t["cols"], 80);
    assert_eq!(t["rows"], 24);
    assert_eq!(t["viewers"], 0);
    let instance = reply["instance"].as_str().unwrap();
    assert!(!instance.is_empty());
    let again = owner.client().call(&Request::List).unwrap();
    assert_eq!(again["instance"], instance);
}

#[test]
fn start_minted_ids_differ_and_never_repeat() {
    let owner = common::start();
    let ids: Vec<String> = (0..3).map(|_| owner.start_shell(None, "sleep 30", SIZE)).collect();
    for id in &ids {
        assert!(id.starts_with('k'), "{id}");
    }
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2], "{ids:?}");
    owner
        .client()
        .call(&Request::Kill { id: ids[1].clone(), forget: true })
        .unwrap();
    let fourth = owner.start_shell(None, "sleep 30", SIZE);
    assert!(!ids.contains(&fourth), "{fourth} repeats {ids:?}");
}

#[test]
fn start_id_in_use_is_an_error() {
    let owner = common::start();
    owner.start_shell(Some("t-dup"), "sleep 30", SIZE);
    let mut stream = UnixStream::connect(&owner.paths.socket).unwrap();
    let line = format!(
        "{{\"op\":\"start\",\"id\":\"t-dup\",\"cmd\":[\"/bin/sh\"],\"cwd\":{:?},\"cols\":80,\"rows\":24}}\n",
        owner.dir().to_str().unwrap()
    );
    stream.write_all(line.as_bytes()).unwrap();
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).unwrap();
    let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"], "id in use");
}

#[test]
fn env_is_exactly_what_was_passed() {
    let owner = common::start();
    let out = owner.dir().join("env.txt");
    let env = [("OUT", out.to_str().unwrap()), ("PATH", "/bin:/usr/bin")]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let id = owner.start_cmd(None, &["/bin/sh", "-c", "env | sort > $OUT"], &owner.dir(), env, SIZE);
    owner.wait_ended(&id, Duration::from_secs(5));
    let text = std::fs::read_to_string(&out).unwrap();
    for line in text.lines() {
        assert!(
            ["OUT=", "PATH=", "PWD=", "SHLVL=", "_="].iter().any(|p| line.starts_with(p)),
            "unexpected variable {line:?} in {text}"
        );
    }
    for p in ["HOME=", "KEEL_", "TMUX=", "USER=", "EMACS_"] {
        assert!(!text.lines().any(|l| l.starts_with(p)), "{p} leaked: {text}");
    }
}

#[test]
fn write_reaches_the_program() {
    let owner = common::start();
    let out = owner.dir().join("x.txt");
    let env = common::shell_env(&[("OUT", out.to_str().unwrap())]);
    let id = owner.start_cmd(
        None,
        &["/bin/sh", "-c", "read x; echo \"$x\" > $OUT"],
        &owner.dir(),
        env,
        SIZE,
    );
    owner
        .client()
        .call(&Request::Write { id, b64: b64encode(b"hello\n") })
        .unwrap();
    assert_eq!(wait_for_file(&out, Duration::from_secs(2)), "hello\n");
}

#[test]
fn kill_ends_and_forget_removes() {
    let owner = common::start();
    let id = owner.start_shell(None, "sleep 60", SIZE);
    owner.client().call(&Request::Kill { id: id.clone(), forget: false }).unwrap();
    let t = owner.wait_ended(&id, Duration::from_secs(2));
    assert_eq!(t["exit"], 129, "{t}");
    owner.client().call(&Request::Kill { id: id.clone(), forget: true }).unwrap();
    assert!(owner.info(&id).is_none());
    let err = owner
        .client()
        .call(&Request::Kill { id: "nosuch".into(), forget: false })
        .unwrap_err();
    assert_eq!(err.to_string(), "no such terminal");
}

#[test]
fn kill_reaches_a_program_that_ignores_hup() {
    let owner = common::start();
    let id = owner.start_shell(None, "trap '' HUP; sleep 60", SIZE);
    // Let the shell install its trap before the hangup arrives.
    std::thread::sleep(Duration::from_millis(300));
    owner.client().call(&Request::Kill { id: id.clone(), forget: false }).unwrap();
    let t = owner.wait_ended(&id, Duration::from_secs(4));
    assert_eq!(t["exit"], 137, "{t}");
}

#[test]
fn socket_and_state_are_private() {
    let owner = common::start();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&owner.paths.socket), 0o600);
    assert_eq!(mode(&owner.paths.state_dir), 0o700);
}

#[test]
fn unknown_op_is_an_error() {
    let owner = common::start();
    let mut stream = UnixStream::connect(&owner.paths.socket).unwrap();
    stream.write_all(b"{\"op\":\"dance\"}\n").unwrap();
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).unwrap();
    let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(v["ok"], false, "{reply}");
}

/// `call` on its own thread; `None` if no reply came within `limit`.
fn call_within(owner: &common::Owner, request: Request, limit: Duration) -> Option<std::io::Result<serde_json::Value>> {
    let client = owner.client();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(client.call(&request));
    });
    rx.recv_timeout(limit).ok()
}

#[test]
fn a_large_write_to_a_program_that_never_reads_blocks_nothing() {
    let owner = common::start();
    let id = owner.start_shell(Some("t-raw"), "stty raw -echo; sleep 30", SIZE);
    // Let stty put the terminal in raw mode before the paste arrives.
    std::thread::sleep(Duration::from_millis(300));
    let paste = Request::Write { id: id.clone(), b64: b64encode(&vec![b'a'; 64 * 1024]) };
    let wrote = call_within(&owner, paste, Duration::from_secs(1)).expect("write did not answer within 1 s");
    wrote.unwrap();
    call_within(&owner, Request::List, Duration::from_secs(1)).expect("list hung behind the write").unwrap();
    call_within(&owner, Request::Kill { id: id.clone(), forget: false }, Duration::from_secs(1))
        .expect("kill hung behind the write")
        .unwrap();
    owner.wait_ended(&id, Duration::from_secs(4));
}

#[test]
fn programs_get_the_umask_the_owner_started_with() {
    for (mask, shown) in [(0o022, "0022"), (0o002, "0002")] {
        let owner = common::start_with_umask(mask);
        let out = owner.dir().join("umask.txt");
        let env = common::shell_env(&[("OUT", out.to_str().unwrap())]);
        owner.start_cmd(None, &["/bin/sh", "-c", "umask > $OUT"], &owner.dir(), env, SIZE);
        assert_eq!(wait_for_file(&out, Duration::from_secs(2)).trim(), shown);
        // The owner's own files stay private whatever the mask.
        let mode = std::fs::metadata(&owner.paths.state_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}

#[test]
fn start_refuses_an_id_that_is_not_a_safe_file_name() {
    let owner = common::start();
    let long = "a".repeat(129);
    for bad in ["../../escape", "a b/c", "", ".hidden", "x/y", "é", long.as_str()] {
        let err = owner
            .client()
            .call(&Request::Start(keel::protocol::StartRequest {
                id: Some(bad.to_string()),
                cmd: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
                cwd: owner.dir().to_str().unwrap().to_string(),
                env: common::shell_env(&[]),
                cols: 80,
                rows: 24,
                file: true,
                history: None,
            }))
            .unwrap_err();
        assert_eq!(err.to_string(), "bad id", "{bad:?}");
    }
    let err = owner
        .client()
        .call(&Request::Start(keel::protocol::StartRequest {
            id: None,
            cmd: vec!["/bin/sh".into()],
            cwd: owner.dir().to_str().unwrap().to_string(),
            env: common::shell_env(&[]),
            cols: 80,
            rows: 24,
            file: true,
            history: Some("../old".into()),
        }))
        .unwrap_err();
    assert_eq!(err.to_string(), "bad id");
    let reply = owner.client().call(&Request::List).unwrap();
    assert_eq!(reply["terminals"].as_array().unwrap().len(), 0, "{reply}");
    let max = "b".repeat(128);
    for good in ["12345-7", "a.b_c-D", max.as_str()] {
        assert_eq!(owner.start_shell(Some(good), "sleep 30", SIZE), good);
    }
}

/// Reads `stream` until the owner closes it; fails after `limit`.
fn read_until_closed(stream: &mut UnixStream, limit: Duration) -> Vec<u8> {
    use std::io::Read;
    // macOS refuses the option on a socket the owner has already closed;
    // the read below then ends at once.
    let _ = stream.set_read_timeout(Some(limit));
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return got,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return got,
            Err(e) => panic!("the owner kept the connection open: {e}"),
        }
    }
}

#[test]
fn an_oversized_request_line_or_frame_closes_only_that_connection() {
    let owner = common::start();
    // A request line past the limit, with no newline in sight.
    let mut stream = UnixStream::connect(&owner.paths.socket).unwrap();
    let chunk = vec![b'a'; 1024 * 1024];
    for _ in 0..33 {
        if stream.write_all(&chunk).is_err() {
            break;
        }
    }
    let reply = read_until_closed(&mut stream, Duration::from_secs(2));
    assert!(String::from_utf8_lossy(&reply).contains("request too long"), "{reply:?}");

    // A viewer frame whose header claims 1 GiB.
    let id = owner.start_shell(None, "sleep 30", SIZE);
    let mut stream = UnixStream::connect(&owner.paths.socket).unwrap();
    stream.write_all(format!("{{\"op\":\"attach\",\"id\":\"{id}\"}}\n").as_bytes()).unwrap();
    stream.write_all(&[b'i', 0x40, 0, 0, 0]).unwrap();
    stream.write_all(&[b'a'; 4096]).unwrap();
    read_until_closed(&mut stream, Duration::from_secs(2));
    assert_eq!(owner.info(&id).unwrap()["viewers"], 0);
}

#[test]
fn a_connection_that_sends_nothing_is_closed() {
    let owner = common::start();
    let mut stream = UnixStream::connect(&owner.paths.socket).unwrap();
    let start = Instant::now();
    read_until_closed(&mut stream, Duration::from_secs(8));
    assert!(start.elapsed() >= Duration::from_secs(4), "{:?}", start.elapsed());
}

#[test]
fn serve_refuses_a_socket_path_that_is_not_a_socket() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, "keep me\n").unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_keel"))
        .arg("serve")
        .arg("--socket")
        .arg(&notes)
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .env_clear()
        .env("HOME", dir.path())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("serve took over {notes:?} and kept running");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a socket"), "{out:?}");
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "keep me\n");
}

#[test]
fn start_and_resize_refuse_a_relative_cwd_and_a_zero_size() {
    let owner = common::start();
    let start = |cwd: &str, cols: u16, rows: u16| {
        owner.client().call(&Request::Start(keel::protocol::StartRequest {
            id: None,
            cmd: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: cwd.to_string(),
            env: common::shell_env(&[]),
            cols,
            rows,
            file: true,
            history: None,
        }))
    };
    let dir = owner.dir();
    let dir = dir.to_str().unwrap();
    assert_eq!(start(".", 80, 24).unwrap_err().to_string(), "cwd must be absolute");
    assert_eq!(start(dir, 0, 24).unwrap_err().to_string(), "bad size");
    assert_eq!(start(dir, 80, 0).unwrap_err().to_string(), "bad size");
    let id = start(dir, 80, 24).unwrap()["id"].as_str().unwrap().to_string();
    let err = owner.client().call(&Request::Resize { id: id.clone(), cols: 0, rows: 30 }).unwrap_err();
    assert_eq!(err.to_string(), "bad size");
    assert_eq!(owner.info(&id).unwrap()["cols"], 80);
}

/// Poll `list` until `id`'s `cwd` is `want`, for at most `limit`; returns
/// the last `list` entry either way.
fn wait_cwd(owner: &common::Owner, id: &str, want: &str, limit: Duration) -> serde_json::Value {
    let deadline = Instant::now() + limit;
    loop {
        let t = owner.info(id).expect("terminal in list");
        if t["cwd"] == want || Instant::now() >= deadline {
            return t;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn cwd_follows_the_shell() {
    let owner = common::start();
    let dir = tempfile::tempdir().unwrap();
    let id = owner.start_cmd(
        None,
        &["/bin/sh", "-c", "cd /tmp; sleep 30"],
        dir.path(),
        common::shell_env(&[]),
        SIZE,
    );
    let t = wait_cwd(&owner, &id, "/private/tmp", Duration::from_secs(1));
    assert_eq!(t["cwd"], "/private/tmp", "{t}");
    assert_eq!(t["start_dir"], dir.path().to_str().unwrap());
}

#[test]
fn cwd_of_an_ended_terminal_is_its_last() {
    let owner = common::start();
    let id = owner.start_shell(None, "cd /tmp; echo x; sleep 0.5; exit 0", SIZE);
    let t = owner.wait_ended(&id, Duration::from_secs(5));
    assert_eq!(t["cwd"], "/private/tmp", "{t}");
}

#[test]
fn cwd_is_seen_without_output() {
    let owner = common::start();
    // Nothing is printed, so only the pump's tick can read the cd before
    // the program ends; `list` of an ended terminal shows what it read.
    let id = owner.start_shell(None, "cd /tmp; sleep 1.5", SIZE);
    let t = wait_cwd(&owner, &id, "/private/tmp", Duration::from_secs(2));
    assert_eq!(t["cwd"], "/private/tmp", "{t}");
    let t = owner.wait_ended(&id, Duration::from_secs(5));
    assert_eq!(t["cwd"], "/private/tmp", "{t}");
}
