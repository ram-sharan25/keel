mod common;

use keel::modes::{Modes, Scanner};
use keel::protocol::{self, Frame};
use keel::pty::Size;
use std::collections::BTreeSet;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SIZE: Size = Size { cols: 80, rows: 24 };

/// The frames of a replay, up to and not including `r`.
fn replay(owner: &common::Owner, id: &str) -> Vec<Frame> {
    let mut a = owner.client().attach(id).unwrap();
    let mut frames = Vec::new();
    loop {
        let f = a.next_frame().unwrap().expect("stream ended before r");
        if f.kind == protocol::REPLAYED {
            return frames;
        }
        frames.push(f);
    }
}

fn output(frames: &[Frame]) -> Vec<u8> {
    frames.iter().filter(|f| f.kind == protocol::OUTPUT).flat_map(|f| f.payload.clone()).collect()
}

/// Attach until the replay's output satisfies `done`, for at most `limit`.
fn replay_when(
    owner: &common::Owner,
    id: &str,
    limit: Duration,
    done: impl Fn(&[u8]) -> bool,
) -> Vec<Frame> {
    let deadline = Instant::now() + limit;
    loop {
        let frames = replay(owner, id);
        if done(&output(&frames)) {
            return frames;
        }
        assert!(
            Instant::now() < deadline,
            "replay not as wanted within {limit:?}; ends {:?}",
            String::from_utf8_lossy(&output(&frames)[output(&frames).len().saturating_sub(200)..])
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Poll `list` until `pred` holds for `id`.
fn info_when(
    owner: &common::Owner,
    id: &str,
    limit: Duration,
    pred: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + limit;
    loop {
        let t = owner.info(id).expect("terminal in list");
        if pred(&t) {
            return t;
        }
        assert!(Instant::now() < deadline, "not as wanted within {limit:?}: {t}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn cap_holds_and_modes_carry() {
    let owner = common::start_with(&[("KEEL_TAIL_MAX", "65536")]);
    // About 1.1 MB of numbered lines between the two modes, then 200 more.
    let script = "printf '\\033[?2004h'; seq 1 100000 | sed 's/^/line /'; \
                  printf '\\033[?1000h'; seq 100001 100200 | sed 's/^/line /'; sleep 30";
    let id = owner.start_shell(None, script, SIZE);
    let frames = replay_when(&owner, &id, Duration::from_secs(30), |out| out.ends_with(b"line 100200\r\n"));
    let prefix = Modes { bracketed_paste: true, ..Default::default() }.to_bytes();
    let first = frames.iter().find(|f| f.kind == protocol::OUTPUT).unwrap();
    assert!(first.payload.starts_with(&prefix), "{:?}", String::from_utf8_lossy(&first.payload[..40]));
    let out = output(&frames);
    assert!(out.len() <= 65536 + 4096 + prefix.len(), "{}", out.len());
    // The ?1000h was after the cut, so it is in the tail as printed.
    assert!(contains(&out, b"\x1b[?1000h"));
    let t = owner.info(&id).unwrap();
    assert!(t["kept_bytes"].as_u64().unwrap() <= 69632, "{t}");
    assert!(t["kept_bytes"].as_u64().unwrap() > 0, "{t}");
}

#[test]
fn fullscreen_keeps_only_the_entry_and_exit() {
    let owner = common::start();
    // The 100 KB of screen bytes are written in the same printf as ?1049h.
    let script = "printf 'one\\ntwo\\n'; \
                  printf '\\033[?1049h%s' \"$(head -c 100000 /dev/zero | tr '\\0' x)\"; \
                  sleep 1; printf '\\033[?1049l'; printf 'three\\n'; sleep 30";
    let id = owner.start_shell(None, script, SIZE);
    info_when(&owner, &id, Duration::from_secs(5), |t| t["fullscreen"] == true);
    // The kept ?1049h already leaves the viewer in full-screen.
    let want = b"one\r\ntwo\r\n\x1b[?1049h".to_vec();
    let inside = output(&replay(&owner, &id));
    assert_eq!(String::from_utf8_lossy(&inside), String::from_utf8_lossy(&want));
    assert_eq!(owner.info(&id).unwrap()["fullscreen"], true);
    let after = replay_when(&owner, &id, Duration::from_secs(5), |out| contains(out, b"three"));
    assert_eq!(
        String::from_utf8_lossy(&output(&after)),
        "one\r\ntwo\r\n\x1b[?1049h\x1b[?1049lthree\r\n"
    );
    assert_eq!(owner.info(&id).unwrap()["fullscreen"], false);
}

#[test]
fn modes_set_inside_fullscreen_are_replayed() {
    let owner = common::start();
    let script = "printf '\\033[?1049h'; sleep 0.1; printf '\\033[?2004h\\033[?1000h\\033[>1u'; sleep 30";
    let id = owner.start_shell(None, script, SIZE);
    let frames = replay_when(&owner, &id, Duration::from_secs(5), |out| contains(out, b"\x1b[>1u"));
    let out = output(&frames);
    for seq in [&b"\x1b[?2004h"[..], b"\x1b[?1000h", b"\x1b[>1u"] {
        assert!(contains(&out, seq), "{:?} not in {:?}", String::from_utf8_lossy(seq), String::from_utf8_lossy(&out));
    }
    let mut scanner = Scanner::new();
    scanner.feed(&out, |_, _, _| {});
    let want = Modes {
        alt_screen: true,
        bracketed_paste: true,
        mouse: BTreeSet::from([1000]),
        kitty: vec![1],
        ..Default::default()
    };
    assert_eq!(scanner.modes(), &want);
}

/// A viewer's replay output and its live output up to `x`.
fn replay_and_live(socket: std::path::PathBuf, id: &str) -> (Vec<u8>, Vec<u8>) {
    let mut a = keel::client::new(socket).attach(id).unwrap();
    let (mut replayed, mut live, mut done_replay) = (Vec::new(), Vec::new(), false);
    loop {
        let f = a.next_frame().unwrap().expect("stream ended before x");
        match f.kind {
            protocol::OUTPUT if done_replay => live.extend(f.payload),
            protocol::OUTPUT => replayed.extend(f.payload),
            protocol::REPLAYED => done_replay = true,
            protocol::EXIT => return (replayed, live),
            _ => {}
        }
    }
}

/// The pty turns each `\n` into `\r\n`; the file `tee` wrote has `\n`.
fn strip_cr(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().copied().filter(|&b| b != b'\r').collect()
}

/// Replay then live must be the whole output from some offset to the end:
/// no byte doubled, none missing, the replay ending where the live begins.
fn assert_suffix(label: &str, whole: &[u8], replayed: &[u8], live: &[u8]) {
    let mut both = strip_cr(replayed);
    both.extend(strip_cr(live));
    assert!(
        whole.ends_with(&both),
        "{label}: replay {} + live {} bytes is not a suffix of the {} bytes printed",
        replayed.len(),
        live.len(),
        whole.len()
    );
}

/// A pseudo-random number in `0..n` from a seed that changes each call.
fn random_below(seed: &mut u64, n: u64) -> u64 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    (*seed >> 33) % n
}

#[test]
fn attach_during_cut() {
    let owner = common::start_with(&[("KEEL_TAIL_MAX", "65536")]);
    let file = owner.dir().join("whole.txt");
    let script = format!(
        "i=0; while [ $i -lt 300000 ]; do i=$((i+1)); echo n$i the quick brown fox; done | tee {}",
        file.display()
    );
    let id = owner.start_shell(None, &script, SIZE);
    // The viewers come once the tail is full, so every attach meets cuts.
    info_when(&owner, &id, Duration::from_secs(10), |t| t["kept_bytes"].as_u64().unwrap() >= 60000);
    let mut seed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
    let started = Instant::now();
    let readers: Vec<_> = (0..20)
        .map(|_| {
            let at = Duration::from_millis(random_below(&mut seed, 800));
            let socket = owner.paths.socket.clone();
            let id = id.clone();
            std::thread::spawn(move || {
                if let Some(wait) = at.checked_sub(started.elapsed()) {
                    std::thread::sleep(wait);
                }
                (at, replay_and_live(socket, &id))
            })
        })
        .collect();
    let streams: Vec<_> = readers.into_iter().map(|r| r.join().unwrap()).collect();
    owner.wait_ended(&id, Duration::from_secs(60));
    let whole = std::fs::read(&file).unwrap();
    eprintln!("attach_during_cut: whole output {} bytes", whole.len());
    assert!(whole.len() > 10 * 65536, "{}", whole.len());
    let mut mid_flood = 0;
    for (at, (replayed, live)) in &streams {
        assert_suffix(&format!("viewer at {at:?}"), &whole, replayed, live);
        if !live.is_empty() && !replayed.is_empty() {
            mid_flood += 1;
        }
    }
    eprintln!("attach_during_cut: {mid_flood} of 20 viewers attached mid-flood");
    assert!(mid_flood >= 10, "only {mid_flood} of 20 viewers attached mid-flood");
}

#[test]
fn six_viewers_under_the_cap() {
    let owner = common::start_with(&[("KEEL_TAIL_MAX", "1048576")]);
    let file = owner.dir().join("whole.txt");
    // A short wait first, so the first viewer attaches before any output.
    let script = format!(
        "sleep 0.5; i=0; while [ $i -lt 400000 ]; do i=$((i+1)); echo n$i the quick brown fox; done | tee {}",
        file.display()
    );
    let id = owner.start_shell(None, &script, Size { cols: 100, rows: 30 });
    let started = Instant::now();
    let readers: Vec<_> = [0u64, 550, 700, 900, 1200, 1500]
        .into_iter()
        .map(|at| {
            let socket = owner.paths.socket.clone();
            let id = id.clone();
            std::thread::spawn(move || {
                if let Some(wait) = Duration::from_millis(at).checked_sub(started.elapsed()) {
                    std::thread::sleep(wait);
                }
                (at, replay_and_live(socket, &id))
            })
        })
        .collect();
    let streams: Vec<_> = readers.into_iter().map(|r| r.join().unwrap()).collect();
    owner.wait_ended(&id, Duration::from_secs(60));
    let whole = std::fs::read(&file).unwrap();
    eprintln!("six_viewers_under_the_cap: whole output {} bytes", whole.len());
    assert!(whole.len() > 10_000_000, "{}", whole.len());
    for (at, (replayed, live)) in &streams {
        assert_suffix(&format!("viewer at {at} ms"), &whole, replayed, live);
        if *at == 0 {
            let mut both = strip_cr(replayed);
            both.extend(strip_cr(live));
            assert!(both == whole, "the first viewer got {} of {} bytes", both.len(), whole.len());
        }
    }
}

#[test]
fn title_is_noted() {
    let owner = common::start();
    let id = owner.start_shell(None, "printf '\\033]2;my title\\007'; sleep 30", SIZE);
    info_when(&owner, &id, Duration::from_secs(5), |t| t["title"] == "my title");
}

#[test]
fn fullscreen_exit_split_across_reads_is_kept_whole() {
    let owner = common::start();
    let script = "printf 'a\\n\\033[?1049h'; sleep 0.2; printf 'xx\\033[?10'; sleep 0.3; \
                  printf '49lb\\n'; sleep 30";
    let id = owner.start_shell(None, script, SIZE);
    let frames = replay_when(&owner, &id, Duration::from_secs(5), |out| contains(out, b"b\r\n"));
    assert_eq!(String::from_utf8_lossy(&output(&frames)), "a\r\n\x1b[?1049h\x1b[?1049lb\r\n");
}

#[test]
fn reset_leaves_fullscreen() {
    let owner = common::start();
    // A full-screen program that never leaves it, then `reset`'s RIS.
    let script = "printf 'before\\n\\033[?1049hjunk'; sleep 0.2; printf '\\033c'; \
                  printf 'after reset 1\\nafter reset 2\\n'; sleep 30";
    let id = owner.start_shell(None, script, SIZE);
    let frames = replay_when(&owner, &id, Duration::from_secs(5), |out| contains(out, b"after reset 2"));
    assert_eq!(
        String::from_utf8_lossy(&output(&frames)),
        "before\r\n\x1b[?1049h\x1bcafter reset 1\r\nafter reset 2\r\n"
    );
    assert_eq!(owner.info(&id).unwrap()["fullscreen"], false);
}

#[test]
fn modes_left_on_after_fullscreen_are_replayed() {
    let owner = common::start();
    let script = "printf '\\033[?1049h'; sleep 0.1; printf '\\033[?2004h\\033[?1000h\\033[>1u'; sleep 0.1; \
                  printf '\\033[?1049lafter\\n'; sleep 30";
    let id = owner.start_shell(None, script, SIZE);
    info_when(&owner, &id, Duration::from_secs(5), |t| t["fullscreen"] == false && t["kept_bytes"] != 0);
    let frames = replay_when(&owner, &id, Duration::from_secs(5), |out| contains(out, b"after"));
    let mut scanner = Scanner::new();
    scanner.feed(&output(&frames), |_, _, _| {});
    let want = Modes { bracketed_paste: true, mouse: BTreeSet::from([1000]), kitty: vec![1], ..Default::default() };
    assert_eq!(scanner.modes(), &want);
}
