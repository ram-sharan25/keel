//! A test owner: `keel serve` on a scratch socket and state directory, with
//! a scrubbed environment, killed when dropped.
#![allow(dead_code)]

use keel::client::{self, Client};
use keel::paths::Paths;
use keel::protocol::{Request, StartRequest};
use keel::pty::Size;
use std::collections::BTreeMap;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct Owner {
    pub paths: Paths,
    child: std::process::Child,
    _dir: tempfile::TempDir,
}

pub fn start() -> Owner {
    start_with(&[])
}

/// The owner sees only PATH, HOME, TMPDIR and `env`.
pub fn start_with(env: &[(&str, &str)]) -> Owner {
    start_full(env, None)
}

/// An owner started with the file creation mask `mask`.
pub fn start_with_umask(mask: libc::mode_t) -> Owner {
    start_full(&[], Some(mask))
}

/// An owner started with the open-files limit `soft`, and `hard` too when
/// given (otherwise the hard limit is left as it is).
pub fn start_with_nofile(soft: u64, hard: Option<u64>) -> Owner {
    start_limited(&[], None, Some((soft, hard)))
}

fn start_full(env: &[(&str, &str)], umask: Option<libc::mode_t>) -> Owner {
    start_limited(env, umask, None)
}

fn start_limited(env: &[(&str, &str)], umask: Option<libc::mode_t>, nofile: Option<(u64, Option<u64>)>) -> Owner {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        socket: dir.path().join("keel.sock"),
        state_dir: dir.path().join("state"),
    };
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_keel"));
    cmd.arg("serve")
        .arg("--socket")
        .arg(&paths.socket)
        .arg("--state-dir")
        .arg(&paths.state_dir)
        .env_clear()
        .stdin(Stdio::null());
    for name in ["PATH", "HOME", "TMPDIR"] {
        if let Ok(v) = std::env::var(name) {
            cmd.env(name, v);
        }
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    if let Some(mask) = umask {
        use std::os::unix::process::CommandExt;
        // SAFETY: umask is async-signal-safe and touches nothing else.
        unsafe {
            cmd.pre_exec(move || {
                libc::umask(mask);
                Ok(())
            });
        }
    }
    if let Some((soft, hard)) = nofile {
        use std::os::unix::process::CommandExt;
        // SAFETY: getrlimit and setrlimit are async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
                libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim);
                lim.rlim_max = hard.unwrap_or(lim.rlim_max);
                lim.rlim_cur = soft.min(lim.rlim_max);
                if libc::setrlimit(libc::RLIMIT_NOFILE, &lim) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while UnixStream::connect(&paths.socket).is_err() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("owner did not accept on {:?} within 5 s", paths.socket);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Owner { paths, child, _dir: dir }
}

impl Owner {
    pub fn client(&self) -> Client {
        client::new(&self.paths.socket)
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The bytes the owner's malloc zones have handed out and not had back,
    /// in KiB, as `vmmap` reports them.  Unlike the resident size it leaves
    /// out freed blocks malloc keeps for reuse.
    pub fn allocated_kib(&self) -> u64 {
        let out = Command::new("/usr/bin/vmmap").args(["--summary", &self.pid().to_string()]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let kib = |v: &str| -> u64 {
            let (n, unit) = v.split_at(v.len() - 1);
            let n: f64 = n.parse().unwrap_or_else(|_| panic!("vmmap size {v:?}"));
            let scale = match unit {
                "K" => 1.0,
                "M" => 1024.0,
                "G" => 1024.0 * 1024.0,
                _ => 1.0 / 1024.0,
            };
            (n * scale) as u64
        };
        let zones: Vec<u64> = text
            .lines()
            .skip_while(|l| !l.starts_with("MALLOC ZONE"))
            .skip(2)
            .take_while(|l| !l.trim().is_empty() && !l.starts_with('='))
            .map(|l| kib(l.split_whitespace().nth(6).expect("ALLOCATED column")))
            .collect();
        assert!(!zones.is_empty(), "no malloc zones in vmmap output: {text}");
        zones.iter().sum()
    }

    /// A directory that lives as long as the owner, for programs to run in.
    pub fn dir(&self) -> PathBuf {
        self._dir.path().to_path_buf()
    }

    /// Start `/bin/sh -c script` in the owner's directory; returns the id.
    pub fn start_shell(&self, id: Option<&str>, script: &str, size: Size) -> String {
        let env = shell_env(&[]);
        self.start_cmd(id, &["/bin/sh", "-c", script], &self.dir(), env, size)
    }

    pub fn start_cmd(
        &self,
        id: Option<&str>,
        cmd: &[&str],
        cwd: &Path,
        env: BTreeMap<String, String>,
        size: Size,
    ) -> String {
        let reply = self
            .client()
            .call(&Request::Start(StartRequest {
                id: id.map(str::to_string),
                cmd: cmd.iter().map(|s| s.to_string()).collect(),
                cwd: cwd.to_str().unwrap().to_string(),
                env,
                cols: size.cols,
                rows: size.rows,
                file: true,
                history: None,
            }))
            .unwrap();
        reply["id"].as_str().unwrap().to_string()
    }

    /// The terminal `id` as `list` reports it, if it is in the table.
    pub fn info(&self, id: &str) -> Option<serde_json::Value> {
        let reply = self.client().call(&Request::List).unwrap();
        reply["terminals"].as_array().unwrap().iter().find(|t| t["id"] == id).cloned()
    }

    /// Poll `list` until `id` has ended, for at most `limit`.
    pub fn wait_ended(&self, id: &str, limit: Duration) -> serde_json::Value {
        let deadline = Instant::now() + limit;
        loop {
            let t = self.info(id).expect("terminal in list");
            if t["alive"] == false {
                return t;
            }
            assert!(Instant::now() < deadline, "{id} still alive after {limit:?}: {t}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// PATH, HOME and TERM, plus `extra`.
pub fn shell_env(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = [
        ("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
        ("TERM", "xterm-256color"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    env.insert("HOME".into(), std::env::var("HOME").unwrap_or_else(|_| "/".into()));
    for (k, v) in extra {
        env.insert(k.to_string(), v.to_string());
    }
    env
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
