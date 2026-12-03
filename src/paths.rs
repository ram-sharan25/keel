use std::path::{Path, PathBuf};

pub struct Paths {
    pub socket: PathBuf,
    pub state_dir: PathBuf,
}

/// A flag wins, then `KEEL_SOCKET` / `KEEL_STATE_DIR`, then the defaults
/// under `<home>/Library/Application Support/keel`.
pub fn resolve(
    socket: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    env: &dyn Fn(&str) -> Option<String>,
    home: &Path,
) -> Paths {
    let base = home.join("Library/Application Support/keel");
    let state_dir = state_dir
        .or_else(|| env("KEEL_STATE_DIR").map(PathBuf::from))
        .unwrap_or_else(|| base.clone());
    let socket = socket
        .or_else(|| env("KEEL_SOCKET").map(PathBuf::from))
        .unwrap_or_else(|| base.join("keel.sock"));
    Paths { socket, state_dir }
}

impl Paths {
    pub fn terminals_dir(&self) -> PathBuf {
        self.state_dir.join("terminals")
    }
}
