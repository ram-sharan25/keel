mod common;

use std::process::{Command, Output};

/// Run the `keel` binary against the test owner's socket.
fn keel(owner: &common::Owner, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_keel"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", std::env::var("HOME").unwrap_or_else(|_| "/".into()))
        .env("KEEL_SOCKET", &owner.paths.socket)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

fn ok(owner: &common::Owner, args: &[&str]) -> String {
    let out = keel(owner, args);
    assert!(
        out.status.success(),
        "keel {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn cli_round_trip() {
    let owner = common::start();
    let id = ok(
        &owner,
        &["start", "--id", "c1", "--", "/bin/sh", "-c", "read x; echo got $x; sleep 30"],
    );
    assert_eq!(id.trim(), "c1");

    let list = ok(&owner, &["list"]);
    assert!(list.starts_with("instance "), "{list}");
    assert!(list.contains("c1 alive"), "{list}");

    ok(&owner, &["resize", "c1", "100", "30"]);
    assert!(ok(&owner, &["list"]).contains("100x30"));

    ok(&owner, &["write", "c1", "hello"]);
    let mut stream = String::new();
    for _ in 0..100 {
        stream = ok(&owner, &["attach", "--replay-only", "c1"]);
        if stream.contains("got hello") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(stream.contains("got hello"), "{stream:?}");

    ok(&owner, &["kill", "--forget", "c1"]);
    assert!(!ok(&owner, &["list"]).contains("c1"));
}

#[test]
fn cli_reports_owner_errors() {
    let owner = common::start();
    let out = keel(&owner, &["write", "nosuch", "x"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("keel: no such terminal"));
}
