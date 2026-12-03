//! A program in a pseudo-terminal: start it, resize it, signal its process
//! group and collect its exit code.

use nix::errno::Errno;
use nix::pty::{forkpty, ForkptyResult, Winsize};
use nix::sys::signal::{killpg, Signal};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

impl Size {
    fn winsize(self) -> Winsize {
        Winsize { ws_row: self.rows, ws_col: self.cols, ws_xpixel: 0, ws_ypixel: 0 }
    }
}

pub struct Child {
    pub pid: Pid,
    pub master: OwnedFd,
}

/// How long `hangup_then_kill` waits after SIGHUP before SIGKILL.
pub const KILL_GRACE: Duration = Duration::from_secs(2);

/// The search path `execvp` uses when the environment has no PATH.
const DEFAULT_PATH: &str = "/usr/bin:/bin";

/// One past the highest signal number the child resets to its default.
const MAX_SIGNAL: libc::c_int = 65;

/// Highest descriptor the child closes before exec, whatever the limit says.
const MAX_CLOSE_FD: libc::c_int = 1 << 16;

/// `OPEN_MAX` in macOS's `<sys/syslimits.h>`.
const OPEN_MAX: u64 = 10240;

/// The open-files soft limit a child gets before exec; `NO_LIMIT` keeps ours.
static CHILD_NOFILE: AtomicU64 = AtomicU64::new(NO_LIMIT);
const NO_LIMIT: u64 = u64::MAX;

/// The file creation mask a child gets before exec; `NO_UMASK` keeps ours.
static CHILD_UMASK: AtomicU32 = AtomicU32::new(NO_UMASK);
const NO_UMASK: u32 = u32::MAX;

/// Give every program started from now on `mask` as its file creation
/// mask, rather than the one this process runs with.  The owner sets its
/// own mask to 077 for its files and hands programs the mask it started
/// with.
pub fn set_child_umask(mask: libc::mode_t) {
    CHILD_UMASK.store(mask as u32, Ordering::SeqCst);
}

/// Raise this process's open-files soft limit as far as the system lets
/// it, and give every program started from now on the soft limit we had
/// before.  Returns the limit now in force.
pub fn raise_open_files() -> io::Result<u64> {
    let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit writes one rlimit.
    Errno::result(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) })?;
    CHILD_NOFILE.store(lim.rlim_cur, Ordering::SeqCst);
    // macOS refuses a soft limit past kern.maxfilesperproc even when the
    // hard limit is higher, so try the hard limit, then that, then OPEN_MAX.
    let mut per_proc: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is NUL-terminated and the kernel writes at most `len` bytes.
    let got = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            &mut per_proc as *mut libc::c_int as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let mut tries = vec![lim.rlim_max];
    if got == 0 && per_proc > 0 {
        tries.push(per_proc as u64);
    }
    tries.push(OPEN_MAX);
    for want in tries {
        let want = want.min(lim.rlim_max);
        if want <= lim.rlim_cur {
            break;
        }
        let raised = libc::rlimit { rlim_cur: want, rlim_max: lim.rlim_max };
        // SAFETY: setrlimit reads one rlimit.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
            return Ok(want);
        }
    }
    Ok(lim.rlim_cur)
}

/// How many descriptors this process has open, and its soft limit.
pub fn open_files() -> io::Result<(u64, u64)> {
    let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit writes one rlimit.
    Errno::result(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) })?;
    let pid = std::process::id() as libc::c_int;
    let entry = std::mem::size_of::<libc::proc_fdinfo>();
    // With no buffer the kernel answers the size of the descriptor table,
    // which is at least the number open; a few spare in case it grows.
    // SAFETY: a null buffer of size 0 asks only for the size.
    let table = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if table <= 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf: Vec<libc::proc_fdinfo> = Vec::with_capacity(table as usize / entry + 16);
    let size = (buf.capacity() * entry) as libc::c_int;
    // SAFETY: the kernel writes at most `size` bytes into the buffer.
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buf.as_mut_ptr() as *mut libc::c_void, size) };
    if n <= 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((n as u64 / entry as u64, lim.rlim_cur))
}

fn cstring(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

/// The files `execvp` would try for `program`, looked up in `env`'s PATH
/// rather than ours.  A name with a slash is used as it is.
fn candidates(program: &str, env: &BTreeMap<String, String>) -> io::Result<Vec<CString>> {
    if program.contains('/') {
        return Ok(vec![cstring(program.as_bytes())?]);
    }
    let path = env.get("PATH").map(String::as_str).unwrap_or(DEFAULT_PATH);
    path.split(':')
        .map(|dir| {
            let dir = if dir.is_empty() { "." } else { dir };
            cstring(Path::new(dir).join(program).as_os_str().as_bytes())
        })
        .collect()
}

/// Start `cmd` in a new pseudo-terminal of `size`, in `cwd`, with exactly
/// `env`.  The child leads its own session with the terminal as its
/// controlling terminal.  When it cannot start, it exits with 127.
pub fn spawn(
    cmd: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    size: Size,
) -> io::Result<Child> {
    let program = cmd
        .first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
    // Everything the child needs is built here: between fork and exec in a
    // threaded process it may only make async-signal-safe calls, so no
    // allocation.
    let files = candidates(program, env)?;
    let args = cmd.iter().map(|a| cstring(a.as_bytes())).collect::<io::Result<Vec<_>>>()?;
    let envs = env
        .iter()
        .map(|(k, v)| cstring(format!("{k}={v}").as_bytes()))
        .collect::<io::Result<Vec<_>>>()?;
    let dir = cstring(OsStr::as_bytes(cwd.as_os_str()))?;
    let mut argv: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    let mut envp: Vec<*const libc::c_char> = envs.iter().map(|e| e.as_ptr()).collect();
    envp.push(std::ptr::null());
    let umask = CHILD_UMASK.load(Ordering::SeqCst);
    let nofile = CHILD_NOFILE.load(Ordering::SeqCst);
    let max_fd = match unsafe { libc::sysconf(libc::_SC_OPEN_MAX) } {
        n if n > 0 => (n as libc::c_int).min(MAX_CLOSE_FD),
        _ => MAX_CLOSE_FD,
    };

    // The child holds the write end until exec closes it, so the parent's
    // read ends once the child leads its own process group and a signal to
    // the group can reach it.
    let (ready_r, ready_w) = nix::unistd::pipe()?;
    set_cloexec(ready_r.as_fd())?;
    set_cloexec(ready_w.as_fd())?;
    let keep = ready_w.as_raw_fd();

    // SAFETY: the child branch makes only async-signal-safe calls and ends
    // in exec or _exit.
    match unsafe { forkpty(&size.winsize(), None) }? {
        ForkptyResult::Parent { child, master } => {
            drop(ready_w);
            set_cloexec(master.as_fd())?;
            let mut ready = std::fs::File::from(ready_r);
            let mut buf = [0u8; 1];
            loop {
                match io::Read::read(&mut ready, &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(Child { pid: child, master })
        }
        ForkptyResult::Child => unsafe {
            // Descriptors of the owner (or of other terminals) stay out.
            for fd in 3..max_fd {
                if fd != keep {
                    libc::close(fd);
                }
            }
            // An ignored signal stays ignored across exec: Rust ignores
            // SIGPIPE in the owner, and whoever started the owner may have
            // ignored others (`nohup`, `&` in a script).  The program gets
            // every disposition at its default; SIGKILL and SIGSTOP fail
            // harmlessly, as do numbers past the last signal.
            for sig in 1..MAX_SIGNAL {
                libc::signal(sig, libc::SIG_DFL);
            }
            let empty: libc::sigset_t = std::mem::zeroed();
            libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            if umask != NO_UMASK {
                libc::umask(umask as libc::mode_t);
            }
            if nofile != NO_LIMIT {
                let mut lim: libc::rlimit = std::mem::zeroed();
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
                    lim.rlim_cur = nofile.min(lim.rlim_max);
                    libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
                }
            }
            if libc::chdir(dir.as_ptr()) != 0 {
                libc::_exit(127);
            }
            for file in &files {
                libc::execve(file.as_ptr(), argv.as_ptr(), envp.as_ptr());
            }
            libc::_exit(127)
        },
    }
}

fn set_cloexec(fd: BorrowedFd) -> io::Result<()> {
    use nix::fcntl::{fcntl, FcntlArg, FdFlag};
    fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    Ok(())
}

pub fn set_size(master: BorrowedFd, size: Size) -> io::Result<()> {
    let ws = size.winsize();
    // SAFETY: TIOCSWINSZ reads one winsize from the pointer.
    let res = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
    Errno::result(res)?;
    Ok(())
}

/// Send `signal` to the process group `pid` leads.
pub fn send_signal(pid: Pid, signal: Signal) -> io::Result<()> {
    killpg(pid, signal)?;
    Ok(())
}

/// SIGHUP to the group now, SIGKILL to the group after `KILL_GRACE` if any
/// of it is still running then, the leader or not.  The group's number
/// cannot be reused while one of its members is alive: the system hands out
/// no pid that is still a group's number.  So once `reaped` says the leader
/// has been collected, a live process with its number is a newcomer whose
/// group, if any, is not ours, and nothing is sent.
pub fn hangup_then_kill(pid: Pid, reaped: Arc<AtomicBool>) {
    let _ = send_signal(pid, Signal::SIGHUP);
    let _ = std::thread::Builder::new().name("kill".into()).spawn(move || {
        std::thread::sleep(KILL_GRACE);
        if reaped.load(Ordering::SeqCst) && nix::sys::signal::kill(pid, None).is_ok() {
            return;
        }
        if killpg(pid, None).is_ok() {
            let _ = send_signal(pid, Signal::SIGKILL);
        }
    });
}

/// Wait for `pid` to end without collecting it: until `reap`, its number
/// stays taken, so a signal sent to it in between still reaches our
/// program's group.
pub fn wait_exited(pid: Pid) -> io::Result<()> {
    loop {
        // SAFETY: siginfo_t is plain old data; waitid writes one.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        let res = unsafe {
            libc::waitid(libc::P_PID, pid.as_raw() as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT)
        };
        match Errno::result(res) {
            Ok(_) => return Ok(()),
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// The current directory of `pid`, from the kernel; `None` when it cannot
/// be read (the process has ended, or is not ours to inspect).
pub fn current_dir(pid: Pid) -> Option<PathBuf> {
    // SAFETY: proc_vnodepathinfo is plain old data; zeroes are a valid value.
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: the kernel writes at most `size` bytes into `info`.
    let n = unsafe {
        libc::proc_pidinfo(
            pid.as_raw(),
            libc::PROC_PIDVNODEPATHINFO,
            0,
            &mut info as *mut libc::proc_vnodepathinfo as *mut libc::c_void,
            size,
        )
    };
    if n != size {
        return None;
    }
    // libc splits `vip_path` into 32 rows of 32; it is one MAXPATHLEN buffer.
    let path = &info.pvi_cdir.vip_path;
    // SAFETY: `path` is 1024 contiguous c_chars, viewed as bytes.
    let bytes = unsafe { std::slice::from_raw_parts(path.as_ptr() as *const u8, 32 * 32) };
    let len = bytes.iter().position(|&b| b == 0)?;
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(OsStr::from_bytes(&bytes[..len])))
}

/// The shell's convention: the code of a normal exit, 128 + the signal for
/// a program a signal ended, `None` while it has not ended.
pub fn exit_code(status: WaitStatus) -> Option<i32> {
    match status {
        WaitStatus::Exited(_, code) => Some(code),
        WaitStatus::Signaled(_, signal, _) => Some(128 + signal as i32),
        _ => None,
    }
}

/// The exit code if `pid` has ended, collecting it; `None` while it runs.
pub fn try_reap(pid: Pid) -> io::Result<Option<i32>> {
    loop {
        match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => return Ok(None),
            Ok(status) => match exit_code(status) {
                Some(code) => return Ok(Some(code)),
                None => return Ok(None),
            },
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Wait for `pid` to end and return its exit code.
pub fn reap(pid: Pid) -> io::Result<i32> {
    loop {
        match waitpid(pid, None) {
            Ok(status) => {
                if let Some(code) = exit_code(status) {
                    return Ok(code);
                }
            }
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::signal::Signal;
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::time::{Duration, Instant};

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn current_dir_is_the_kernels() {
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(current_dir(nix::unistd::getpid()), Some(here));
        // No such process.
        assert_eq!(current_dir(Pid::from_raw(i32::MAX)), None);
    }

    /// Everything the child printed, up to the end of the terminal.  macOS
    /// reports the end as a zero read, Linux as EIO.
    fn read_all(child: &Child) -> String {
        let mut file = std::fs::File::from(child.master.try_clone().unwrap());
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => panic!("read: {e}"),
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    const SIZE: Size = Size { cols: 80, rows: 24 };

    #[test]
    fn spawn_runs_in_cwd_with_env_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let child = spawn(
            &argv(&["/bin/sh", "-c", "stty size; echo hi; pwd; echo $KEEL_T"]),
            dir.path(),
            &env(&[("KEEL_T", "yes"), ("PATH", "/usr/bin:/bin")]),
            SIZE,
        )
        .unwrap();
        let out = read_all(&child);
        let canon = dir.path().canonicalize().unwrap();
        assert!(out.contains("24 80"), "{out:?}");
        assert!(out.contains("hi"), "{out:?}");
        assert!(out.contains(canon.to_str().unwrap()), "{out:?}");
        assert!(out.contains("yes"), "{out:?}");
        assert_eq!(reap(child.pid).unwrap(), 0);
    }

    #[test]
    fn set_size_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let child = spawn(
            &argv(&["/bin/sh", "-c", "sleep 0.3; stty size"]),
            dir.path(),
            &env(&[("PATH", "/usr/bin:/bin")]),
            SIZE,
        )
        .unwrap();
        set_size(child.master.as_fd(), Size { cols: 100, rows: 30 }).unwrap();
        let out = read_all(&child);
        assert!(out.contains("30 100"), "{out:?}");
        reap(child.pid).unwrap();
    }

    #[test]
    fn missing_program_exits_127() {
        let dir = tempfile::tempdir().unwrap();
        let child = spawn(&argv(&["/nonexistent/keel-no-such"]), dir.path(), &env(&[]), SIZE).unwrap();
        assert_eq!(reap(child.pid).unwrap(), 127);
    }

    #[test]
    fn hup_ends_the_group() {
        let dir = tempfile::tempdir().unwrap();
        let child = spawn(
            &argv(&["/bin/sh", "-c", "sleep 60"]),
            dir.path(),
            &env(&[("PATH", "/usr/bin:/bin")]),
            SIZE,
        )
        .unwrap();
        let start = Instant::now();
        send_signal(child.pid, Signal::SIGHUP).unwrap();
        assert_eq!(reap(child.pid).unwrap(), 129);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn hangup_then_kill_ends_a_program_that_ignores_hup() {
        let dir = tempfile::tempdir().unwrap();
        let child = spawn(
            &argv(&["/bin/sh", "-c", "trap '' HUP; sleep 60"]),
            dir.path(),
            &env(&[("PATH", "/usr/bin:/bin")]),
            SIZE,
        )
        .unwrap();
        // Let the shell install its trap before the hangup arrives.
        std::thread::sleep(Duration::from_millis(200));
        let start = Instant::now();
        hangup_then_kill(child.pid, Arc::new(AtomicBool::new(false)));
        assert_eq!(reap(child.pid).unwrap(), 137);
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn hangup_then_kill_ends_group_members_that_outlive_the_leader() {
        let dir = tempfile::tempdir().unwrap();
        let child = spawn(
            &argv(&["/bin/sh", "-c", "(trap '' HUP; exec sleep 30) & echo $!; sleep 30"]),
            dir.path(),
            &env(&[("PATH", "/usr/bin:/bin")]),
            SIZE,
        )
        .unwrap();
        let mut file = std::fs::File::from(child.master.try_clone().unwrap());
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while !line.ends_with(b"\n") {
            assert_eq!(file.read(&mut byte).unwrap(), 1);
            line.push(byte[0]);
        }
        let member = Pid::from_raw(String::from_utf8(line).unwrap().trim().parse().unwrap());
        // Let the subshell install its trap before the hangup arrives.
        std::thread::sleep(Duration::from_millis(300));
        hangup_then_kill(child.pid, Arc::new(AtomicBool::new(false)));
        // The leader ends at the hangup; the member ignores it.
        assert_eq!(reap(child.pid).unwrap(), 129);
        let deadline = Instant::now() + Duration::from_secs(4);
        while nix::sys::signal::kill(member, None).is_ok() {
            assert!(Instant::now() < deadline, "{member} still running after the grace period");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn the_late_kill_spares_a_reused_pid() {
        // A process that has the number of a leader already reaped is not
        // that leader's group: the delayed SIGKILL must leave it alone.
        let dir = tempfile::tempdir().unwrap();
        let other = spawn(
            &argv(&["/bin/sh", "-c", "trap '' HUP; sleep 30"]),
            dir.path(),
            &env(&[("PATH", "/usr/bin:/bin")]),
            SIZE,
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        hangup_then_kill(other.pid, Arc::new(AtomicBool::new(true)));
        std::thread::sleep(KILL_GRACE + Duration::from_millis(500));
        let alive = try_reap(other.pid).unwrap().is_none();
        let _ = send_signal(other.pid, Signal::SIGKILL);
        let _ = reap(other.pid);
        assert!(alive, "the delayed SIGKILL hit a process that was not the reaped leader");
    }

    #[test]
    fn ignored_signals_are_default_in_the_child() {
        // The test binary, like the owner, ignores SIGPIPE; ignore SIGQUIT
        // too, as a parent started with `&` would.
        let old = unsafe { libc::signal(libc::SIGQUIT, libc::SIG_IGN) };
        let dir = tempfile::tempdir().unwrap();
        let child = spawn(
            &argv(&["/usr/bin/perl", "-e", "print join(',', map { $SIG{$_} // 'DEFAULT' } qw(PIPE QUIT INT HUP)), qq(\\n)"]),
            dir.path(),
            &env(&[("PATH", "/usr/bin:/bin")]),
            SIZE,
        )
        .unwrap();
        unsafe { libc::signal(libc::SIGQUIT, old) };
        let out = read_all(&child);
        assert!(out.contains("DEFAULT,DEFAULT,DEFAULT,DEFAULT"), "{out:?}");
        assert_eq!(reap(child.pid).unwrap(), 0);
    }
}
