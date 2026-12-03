use keel::paths::{resolve, Paths};
use std::path::{Path, PathBuf};
use std::process::Command;

#[test]
fn version_prints() {
    let out = Command::new(env!("CARGO_BIN_EXE_keel"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "keel 0.1.0\n");
}

#[test]
fn paths_flag_beats_env_beats_default() {
    let home = Path::new("/h");
    let none = |_: &str| None;
    let Paths { socket, state_dir } = resolve(None, None, &none, home);
    assert_eq!(socket, PathBuf::from("/h/Library/Application Support/keel/keel.sock"));
    assert_eq!(state_dir, PathBuf::from("/h/Library/Application Support/keel"));

    let env = |k: &str| (k == "KEEL_SOCKET").then(|| "/s".to_string());
    assert_eq!(resolve(None, None, &env, home).socket, PathBuf::from("/s"));
    assert_eq!(
        resolve(Some(PathBuf::from("/f")), None, &env, home).socket,
        PathBuf::from("/f")
    );
    let env2 = |k: &str| (k == "KEEL_STATE_DIR").then(|| "/d".to_string());
    let p = resolve(None, None, &env2, home);
    assert_eq!(p.state_dir, PathBuf::from("/d"));
    assert_eq!(p.terminals_dir(), PathBuf::from("/d/terminals"));
}
