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

#[test]
fn cli_double_dash_ends_the_options() {
    let owner = common::start();
    let out = owner.dir().join("x.txt");
    let script = format!("read x; echo \"$x\" > {}; sleep 30", out.display());
    ok(&owner, &["start", "--id", "d1", "--", "/bin/sh", "-c", &script]);
    // Flags may follow the id, as before; after `--` nothing is a flag.
    ok(&owner, &["write", "--raw", "--", "d1", "--raw\n"]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::fs::read_to_string(&out).map_or(true, |s| !s.ends_with('\n')) {
        assert!(std::time::Instant::now() < deadline, "nothing written to {out:?}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "--raw\n");
    ok(&owner, &["attach", "d1", "--replay-only"]);
    ok(&owner, &["kill", "d1", "--forget"]);
    assert!(!ok(&owner, &["list"]).contains("d1"));
}

#[test]
fn cli_start_resolves_a_relative_cwd_against_its_own() {
    let owner = common::start();
    std::fs::create_dir(owner.dir().join("sub")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_keel"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", std::env::var("HOME").unwrap_or_else(|_| "/".into()))
        .env("KEEL_SOCKET", &owner.paths.socket)
        .current_dir(owner.dir())
        .args(["start", "--id", "r1", "--cwd", "sub", "--", "/bin/sh", "-c", "sleep 30"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let t = owner.info("r1").unwrap();
    let sub = owner.dir().join("sub").canonicalize().unwrap();
    assert_eq!(t["start_dir"], sub.to_str().unwrap(), "{t}");
}
