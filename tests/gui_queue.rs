//! The GUI transfer queue against a real server on 127.0.0.1, without a window.
#![cfg(any(windows, target_os = "macos"))]

use std::path::Path;
use std::time::{Duration, Instant};

use tailpipe::gui::queue::{Direction, JobSpec, JobState, JobView, Queue};
use tailpipe::receiver::has_partial_files;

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

/// Poll `jobs()` (as the window does) until `done` holds for job `id`.
fn wait_until(q: &Queue, id: u64, secs: u64, done: impl Fn(&JobView) -> bool) -> JobView {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let j = job(q, id);
        if done(&j) || Instant::now() > deadline {
            return j;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn queue_runs_a_push_and_reports_done() {
    let dir = scratch("q-push");
    let root = dir.join("root");
    let contents = vec![b'x'; 1 << 20];
    write(&dir.join("src").join("보고서 최종.txt"), &contents);
    let srv = TestServer::start(&root, |_| {});
    let q = queue(&srv);
    let mut history = tailpipe::gui::history::History::new();
    let start = Instant::now();
    q.sample_history(&mut history, start);
    let id = q.add(push_spec(&dir.join("src").join("보고서 최종.txt"), ""));
    let j = wait_until(&q, id, 15, |j| j.state.is_finished());
    assert_eq!(j.state, JobState::Done);
    assert_eq!(j.fraction(), 1.0);
    assert_eq!(std::fs::read(root.join("보고서 최종.txt")).unwrap(), contents);
    let fin = q.finished_since(0);
    assert!(fin.iter().any(|f| f.id == id && f.seq >= 1), "{fin:?}");
    assert!(q.finished_since(fin.last().unwrap().seq).is_empty());
    q.clear_finished();
    assert!(q.jobs().is_empty());
    let step = Duration::from_secs(1);
    assert!(q.sample_history(&mut history, start + step).is_empty());
    let last = history.samples().back().unwrap();
    assert_eq!(last.data_bps, contents.len() as f64);
    assert!(last.net_bps > 0.0);
    q.sample_history(&mut history, start + step * 2);
    assert_eq!(history.samples().back().unwrap().data_bps, 0.0);
}

/// Automatic mode in the queue reads the store it is given, and none without one (never the
/// user's real `%LOCALAPPDATA%\Tailpipe\tuning.json`).
#[test]
fn queue_reads_the_tuning_store_it_is_given() {
    use tailpipe::bench::{DirResult, NetProfile, RunResult};
    use tailpipe::tune::{CpuProfile, Profile, Store};
    let dir = scratch("q-tuning");
    let root = dir.join("root");
    let src = dir.join("src").join("notes.txt");
    write(&src, &vec![b'a'; 64 << 10]);
    // An upload that does not scale with streams: automatic mode picks 2 (the config says 4).
    let run = |bps: f64| RunResult { bytes_per_sec: bps, rtt_ms: 1.0, retrans_pct: None };
    let flat = DirResult { one: run(200e3), four: run(210e3) };
    let profile = Profile {
        measured_at: 1_780_000_000,
        version: "0.4.0".into(),
        net: NetProfile { up: flat, down: flat },
        cpu: CpuProfile { cores: 8, zstd_mbps: vec![(1, 500.0), (3, 250.0), (6, 90.0), (9, 50.0)] },
    };
    let store = dir.join("tuning.json");
    Store::open(&store).put("127.0.0.1", &profile).unwrap();

    let srv = TestServer::start(&root, |_| {});
    assert!(srv.client_cfg().transfer.auto && srv.client_cfg().transfer.data_streams == 4);
    let q = queue(&srv);
    q.set_tuning_store(Some(store));
    let id = q.add(push_spec(&src, ""));
    assert_eq!(wait_until(&q, id, 15, |j| j.state.is_finished()).state, JobState::Done);
    assert_eq!(q.stats(id).unwrap().streams, 2, "the stored measurement chose the streams");

    q.set_tuning_store(None);
    let id = q.add(push_spec(&src, "again"));
    assert_eq!(wait_until(&q, id, 15, |j| j.state.is_finished()).state, JobState::Done);
    assert_eq!(q.stats(id).unwrap().streams, 4, "no store: the defaults");
}

#[test]
fn queue_runs_jobs_for_one_host_in_order() {
    let dir = scratch("q-order");
    let root = dir.join("root");
    write_big(&dir.join("a").join("big.bin"), 3, 48 * MIB);
    write(&dir.join("b").join("small.txt"), b"small");
    std::fs::create_dir_all(root.join("in")).unwrap();
    let srv = TestServer::start(&root, |_| {});
    let q = queue(&srv);
    let first = q.add(push_spec(&dir.join("a"), "in"));
    let second = q.add(push_spec(&dir.join("b"), "in"));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (a, b) = (job(&q, first), job(&q, second));
        if b.state != JobState::Waiting {
            assert!(a.state.is_finished(), "the second job started while the first was {:?}", a.state);
        }
        if b.state.is_finished() || Instant::now() > deadline {
            assert_eq!((a.state, b.state), (JobState::Done, JobState::Done));
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(root.join("in").join("a").join("big.bin").is_file());
    assert!(root.join("in").join("b").join("small.txt").is_file());
}

#[test]
fn queue_conflict_roundtrip_large() {
    const N: usize = 3_000;
    let dir = scratch("q-conflicts");
    let (root, src) = (dir.join("root"), dir.join("src").join("many"));
    std::fs::create_dir_all(root.join("many")).unwrap();
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..N {
        std::fs::write(root.join("many").join(format!("f{i:04}.txt")), b"old").unwrap();
        std::fs::write(src.join(format!("f{i:04}.txt")), b"newer content").unwrap();
    }
    let srv = TestServer::start(&root, |_| {});
    let q = queue(&srv);
    let id = q.add(push_spec(&src, ""));
    let deadline = Instant::now() + Duration::from_secs(60);
    let ask = loop {
        if let Some(a) = q.take_question() {
            break a;
        }
        assert!(Instant::now() < deadline, "no question; job is {:?}", job(&q, id).state);
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(ask.job, id);
    assert_eq!(ask.conflicts.len(), N);
    assert_eq!(job(&q, id).state, JobState::NeedsAnswer);
    ask.reply.send(Ok(vec![false; N])).unwrap();
    let j = wait_until(&q, id, 60, |j| j.state.is_finished());
    assert_eq!(j.state, JobState::Done, "{:?}", j.failures());
    assert_eq!(std::fs::read(root.join("many").join("f0000.txt")).unwrap(), b"old");
    assert_eq!(std::fs::read(root.join("many").join(format!("f{:04}.txt", N - 1))).unwrap(), b"old");
}

#[test]
fn queue_cancel_while_waiting_for_answer() {
    let dir = scratch("q-cancel-ask");
    let root = dir.join("root");
    write(&root.join("a.txt"), b"old");
    write(&dir.join("src").join("a.txt"), b"new content");
    let srv = TestServer::start(&root, |_| {});
    let q = queue(&srv);
    let id = q.add(push_spec(&dir.join("src").join("a.txt"), ""));
    let deadline = Instant::now() + Duration::from_secs(15);
    let _ask = loop {
        if let Some(a) = q.take_question() {
            break a;
        }
        assert!(Instant::now() < deadline, "no question; job is {:?}", job(&q, id).state);
        std::thread::sleep(Duration::from_millis(10));
    };
    let t = Instant::now();
    q.cancel(id);
    let j = wait_until(&q, id, 2, |j| j.state.is_finished());
    assert_eq!(j.state, JobState::Cancelled, "after {:?}", t.elapsed());
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"old");
}

#[test]
fn queue_reports_unreachable_host() {
    let dir = scratch("q-unreachable");
    write(&dir.join("a.txt"), b"x");
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut cfg = tailpipe::config::Config { psk: PSK.into(), port: closed, ..Default::default() };
    cfg.dev.allow_loopback = true;
    let q = Queue::new(move || cfg.clone(), || {});
    let id = q.add(push_spec(&dir.join("a.txt"), ""));
    let t = Instant::now();
    let j = wait_until(&q, id, 15, |j| j.state.is_finished());
    match &j.state {
        JobState::Failed(msg) => assert!(msg.contains("연결할 수 없습니다"), "{msg}"),
        s => panic!("expected Failed, got {s:?} after {:?}", t.elapsed()),
    }
    // The worker thread exits just after it marks the job finished.
    let t = Instant::now();
    while q.busy() && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!q.busy(), "the worker should exit after the job fails");
}

#[test]
fn queue_shutdown_cancels_running_jobs() {
    let dir = scratch("q-shutdown");
    let root = dir.join("root");
    write_big(&dir.join("src").join("big.bin"), 11, 200 * MIB);
    let srv = TestServer::start(&root, |_| {});
    let q = queue(&srv);
    let id = q.add(push_spec(&dir.join("src"), ""));
    let waiting = q.add(push_spec(&dir.join("src"), "later"));
    let ckpt = ckpt_of(&root.join("src").join("big.bin"), "src/big.bin", &dir.join("src").join("big.bin"));
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ckpt.exists() && !job(&q, id).state.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let t = Instant::now();
    assert!(q.shutdown(Duration::from_secs(5)), "transfers still running after {:?}", t.elapsed());
    assert!(t.elapsed() < Duration::from_secs(5));
    assert_eq!(job(&q, waiting).state, JobState::Cancelled);
    let j = job(&q, id);
    // On a fast run the whole file can land before the cancel does — sometimes after the
    // server committed it but before the client heard so, which leaves it Cancelled.
    if j.state == JobState::Cancelled {
        let landed = std::fs::metadata(root.join("src").join("big.bin")).is_ok_and(|m| m.len() == (200 * MIB) as u64);
        assert!(landed || has_partial_files(&root.join("src")), "the server should keep a resumable partial file");
    } else {
        assert_eq!(j.state, JobState::Done);
    }
    assert!(!q.busy());
}
