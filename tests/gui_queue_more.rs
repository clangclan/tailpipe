//! More GUI transfer-queue checks against a real server on 127.0.0.1: failures versus
//! cancels, batches answering the same-name question once, and BUSY retries.
#![cfg(any(windows, target_os = "macos"))]

use std::path::Path;
use std::time::{Duration, Instant};

use tailpipe::gui::queue::{ConflictAsk, Direction, JobSpec, JobState, JobView, Queue};

mod common;
use common::*;

fn queue(srv: &TestServer) -> Queue {
    let cfg = srv.client_cfg();
    Queue::new(move || cfg.clone(), || {})
}

fn push_spec(local: &Path, remote: &str) -> JobSpec {
    JobSpec {
        dir: Direction::Push,
        host: "127.0.0.1".into(),
        host_label: "테스트 PC".into(),
        local: local.to_path_buf(),
        remote: remote.into(),
    }
}

fn job(q: &Queue, id: u64) -> JobView {
    q.jobs().iter().find(|j| j.id == id).cloned().expect("job is listed")
}

fn wait_until(q: &Queue, id: u64, secs: u64, done: impl Fn(&JobView) -> bool) -> JobView {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let j = job(q, id);
        if done(&j) || Instant::now() > deadline {
            return j;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn question(q: &Queue, secs: u64) -> Option<ConflictAsk> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if let Some(a) = q.take_question() {
            return Some(a);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

/// X8: the server going away mid-transfer is a failure, not a cancel.
#[test]
fn queue_server_stop_is_a_failure_not_a_cancel() {
    let dir = scratch("q-more-stop");
    let root = dir.join("root");
    write_big(&dir.join("src").join("big.bin"), 21, 192 * MIB);
    let srv = TestServer::start(&root, |_| {});
    let q = queue(&srv);
    let id = q.add(push_spec(&dir.join("src"), ""));
    let j = wait_until(&q, id, 30, |j| j.done_bytes > 0 || j.state.is_finished());
    assert!(!j.state.is_finished(), "finished before the server stopped: {:?}", j.state);
    drop(srv);
    let j = wait_until(&q, id, 30, |j| j.state.is_finished());
    match &j.state {
        JobState::Failed(msg) => assert!(!msg.is_empty()),
        // A very fast run can still land the whole file before the stop takes effect.
        JobState::Done => {}
        s => panic!("expected Failed after the server stopped, got {s:?}"),
    }
}

/// R3: "overwrite all" + "apply to the rest" answers the batch's later jobs without asking.
#[test]
fn queue_batch_answer_applies_to_the_rest() {
    let dir = scratch("q-more-batch");
    let root = dir.join("root");
    for n in ["a.txt", "b.txt", "c.txt"] {
        write(&root.join(n), b"old");
        write(&dir.join("src").join(n), b"new content");
    }
    let srv = TestServer::start(&root, |_| {});
    let q = queue(&srv);
    let ids =
        q.add_batch(vec![push_spec(&dir.join("src").join("a.txt"), ""), push_spec(&dir.join("src").join("b.txt"), "")]);
    let solo = q.add(push_spec(&dir.join("src").join("c.txt"), ""));
    let ask = question(&q, 15).expect("the first job asks");
    assert_eq!(ask.job, ids[0]);
    assert!(q.batch_has_more(ids[0]), "the second job of the batch is still to come");
    assert!(!q.batch_has_more(solo), "a job of its own has no rest");
    q.apply_to_rest(ask.job, true);
    ask.reply.send(Ok(vec![true; ask.conflicts.len()])).unwrap();
    let second = wait_until(&q, ids[1], 15, |j| j.state.is_finished() || j.state == JobState::NeedsAnswer);
    assert_eq!(second.state, JobState::Done, "the batch's second job should not ask");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"new content");
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"new content");
    // Another batch still asks.
    let ask = question(&q, 15).expect("the separate job asks");
    assert_eq!(ask.job, solo);
    ask.reply.send(Ok(vec![false; ask.conflicts.len()])).unwrap();
    assert_eq!(wait_until(&q, solo, 15, |j| j.state.is_finished()).state, JobState::Done);
    assert_eq!(std::fs::read(root.join("c.txt")).unwrap(), b"old");
}

/// G-M6: a job that meets BUSY keeps retrying and finishes once the server is free.
#[test]
fn queue_retries_while_the_server_is_busy() {
    let dir = scratch("q-more-busy");
    let root = dir.join("root");
    write_big(&dir.join("big").join("big.bin"), 22, 160 * MIB);
    write(&dir.join("small").join("s.txt"), b"small");
    let srv = TestServer::start(&root, |c| c.server.max_sessions = 1);
    let (q1, q2) = (queue(&srv), queue(&srv));
    let first = q1.add(push_spec(&dir.join("big"), ""));
    wait_until(&q1, first, 30, |j| j.done_bytes > 0 || j.state.is_finished());
    let second = q2.add(push_spec(&dir.join("small"), ""));
    let j = wait_until(&q2, second, 40, |j| j.state.is_finished());
    assert_eq!(j.state, JobState::Done, "{:?}", j.state);
    assert_eq!(wait_until(&q1, first, 40, |j| j.state.is_finished()).state, JobState::Done);
    assert_eq!(std::fs::read(root.join("small").join("s.txt")).unwrap(), b"small");
}
