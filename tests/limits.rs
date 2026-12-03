//! Open files: the owner raises its own limit, gives programs back the one
//! it started with, lets go of an ended terminal's descriptors, and says so
//! plainly when it runs out.

mod common;

use keel::protocol::{Request, StartRequest};
use keel::pty::Size;
use std::time::Duration;

const SIZE: Size = Size { cols: 80, rows: 24 };

fn start_req(script: &str, dir: &std::path::Path) -> Request {
    Request::Start(StartRequest {
        id: None,
        cmd: vec!["/bin/sh".into(), "-c".into(), script.into()],
        cwd: dir.to_str().unwrap().to_string(),
        env: common::shell_env(&[]),
        cols: SIZE.cols,
        rows: SIZE.rows,
        file: true,
        history: None,
    })
}

fn count(owner: &common::Owner) -> usize {
    let reply = owner.client().call(&Request::List).expect("list answers");
    reply["terminals"].as_array().unwrap().len()
}

#[test]
fn many_terminals_under_launchds_soft_limit() {
    // launchd's default soft limit is 256; at 4 descriptors a terminal the
    // owner used to stop at the 63rd.
    let owner = common::start_with_nofile(256, None);
    let ids: Vec<String> = (0..100).map(|_| owner.start_shell(None, "sleep 60", SIZE)).collect();
    let viewers: Vec<_> = ids.iter().take(10).map(|id| owner.client().attach(id).unwrap()).collect();
    assert_eq!(count(&owner), 100);
    drop(viewers);
}

#[test]
fn programs_get_the_limit_the_owner_started_with() {
    let owner = common::start_with_nofile(256, None);
    let out = owner.dir().join("limit.txt");
    let id = owner.start_shell(None, &format!("ulimit -n > {}", out.display()), SIZE);
    owner.wait_ended(&id, Duration::from_secs(5));
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "256");
}

#[test]
fn ended_terminals_let_go_of_their_descriptors() {
    let owner = common::start_with_nofile(128, Some(128));
    let dir = owner.dir();
    for _ in 0..60 {
        let id = owner.start_shell(None, "true", SIZE);
        owner.wait_ended(&id, Duration::from_secs(5));
    }
    // 60 ended terminals holding 3 each would be 180, past the limit.
    for _ in 0..10 {
        owner.client().call(&start_req("sleep 60", &dir)).expect("start after many ended");
    }
    assert_eq!(count(&owner), 70);
}

#[test]
fn running_out_is_a_clear_error() {
    let owner = common::start_with_nofile(128, Some(128));
    let dir = owner.dir();
    let mut started = Vec::new();
    let err = loop {
        match owner.client().call(&start_req("sleep 60", &dir)) {
            Ok(reply) => started.push(reply["id"].as_str().unwrap().to_string()),
            Err(e) => break e.to_string(),
        }
        assert!(started.len() < 128, "no limit reached");
    };
    eprintln!("running_out_is_a_clear_error: {} started, then: {err}", started.len());
    assert!(err.contains("too many open files"), "{err}");
    assert!(started.len() >= 10, "only {} started", started.len());
    // The owner still answers, and a viewer either attaches or is told why.
    let (mut viewers, mut refused) = (Vec::new(), 0);
    for id in started.iter().cycle().take(40) {
        match owner.client().attach(id) {
            Ok(a) => viewers.push(a),
            Err(e) => {
                assert!(e.to_string().contains("too many open files"), "{e}");
                refused += 1;
            }
        }
    }
    assert!(refused > 0, "40 viewers all attached");
    assert_eq!(count(&owner), started.len());
    drop(viewers);
    assert_eq!(count(&owner), started.len());
}
