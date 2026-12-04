#![allow(clippy::field_reassign_with_default)]

//! `op::BENCH` end to end: a real server on 127.0.0.1 (loopback allowed via
//! `dev.allow_loopback`) and the real measuring client, in one process.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tailpipe::abort::Abort;
use tailpipe::bench::{self, Dir};
use tailpipe::client::{self, Options};
use tailpipe::conflict::{Conflict, OnConflict, Resolver};
use tailpipe::telemetry::Ui;

mod common;
use common::*;

const HOST: &str = "127.0.0.1";
const SHORT: Duration = Duration::from_millis(1500);

fn quiet() -> Options {
    Options { ui: Some(Ui::Quiet), ..Default::default() }
}

fn slash(p: &Path) -> String {
    format!("{}{}", p.display(), std::path::MAIN_SEPARATOR)
}

#[test]
fn bench_upload_and_download_measure_a_rate() {
    let dir = scratch("bench-rate");
    let srv = TestServer::start(&dir.join("root"), |_| {});
    let cfg = srv.client_cfg();
    for d in [Dir::Upload, Dir::Download] {
        let t = Instant::now();
        let r = bench::run(&cfg, HOST, d, 2, SHORT, &Abort::new()).unwrap_or_else(|e| panic!("{d:?}: {e:#}"));
        // The server stops its streams on SESSION_FINISH at once; the client only closes
        // them itself a second later.
        assert!(t.elapsed() < SHORT + Duration::from_millis(800), "{d:?} took {:?}", t.elapsed());
        assert!(r.bytes_per_sec > 1e6, "{d:?}: {r:?}");
        assert!(r.rtt_ms >= 0.0, "{d:?}: {r:?}");
        if d == Dir::Download {
            assert_eq!(r.retrans_pct, None, "retransmissions are only known when the client sends");
        }
    }
}

#[test]
fn bench_frees_the_session_slot() {
    let dir = scratch("bench-slot");
    let root = dir.join("root");
    let src = dir.join("src");
    write(&src.join("a.txt"), b"after the measurements");
    let srv = TestServer::start(&root, |c| c.server.max_sessions = 1);
    let cfg = srv.client_cfg();
    bench::run(&cfg, HOST, Dir::Upload, 1, SHORT, &Abort::new()).unwrap();
    bench::run(&cfg, HOST, Dir::Download, 1, SHORT, &Abort::new()).unwrap();
    let s = client::push(&cfg, &slash(&src), HOST, "", &quiet()).unwrap();
    assert_eq!(s.files_transferred, 1);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"after the measurements");
}

#[test]
fn bench_denied_when_nothing_is_shared() {
    let dir = scratch("bench-denied");
    let srv = TestServer::start(&dir.join("root"), |c| {
        c.server.allow_push = false;
        c.server.allow_pull = false;
    });
    let e = bench::run(&srv.client_cfg(), HOST, Dir::Upload, 1, SHORT, &Abort::new()).unwrap_err();
    assert!(format!("{e:#}").contains("transfers are disabled on this server"), "{e:#}");
}

#[test]
fn bench_busy_server() {
    let dir = scratch("bench-busy");
    let (src, root) = (dir.join("src"), dir.join("root"));
    // `a.txt` differs on both sides: the push asks, and holds the only slot while it waits.
    write(&src.join("a.txt"), b"new");
    write(&root.join("a.txt"), b"old content");
    let srv = TestServer::start(&root, |c| c.server.max_sessions = 1);
    let (asked_tx, asked_rx) = crossbeam_channel::bounded::<()>(1);
    let (go_tx, go_rx) = crossbeam_channel::bounded::<()>(1);
    let resolver: Resolver = Arc::new(move |c: &[Conflict]| {
        asked_tx.send(()).unwrap();
        go_rx.recv().unwrap();
        Ok(vec![false; c.len()])
    });
    let pusher = {
        let (cfg, src) = (srv.client_cfg(), slash(&src));
        std::thread::spawn(move || {
            let opts = Options { on_conflict: OnConflict::Ask(resolver), ..quiet() };
            client::push(&cfg, &src, HOST, "", &opts)
        })
    };
    asked_rx.recv_timeout(Duration::from_secs(20)).expect("the push asked");
    let t = Instant::now();
    let e = bench::run(&srv.client_cfg(), HOST, Dir::Upload, 1, SHORT, &Abort::new()).unwrap_err();
    assert!(format!("{e:#}").contains("busy"), "{e:#}");
    assert!(t.elapsed() < Duration::from_secs(5), "a refusal took {:?}", t.elapsed());
    go_tx.send(()).unwrap();
    assert!(pusher.join().unwrap().unwrap().ok());
}

#[test]
fn bench_can_be_cancelled() {
    let dir = scratch("bench-cancel");
    let srv = TestServer::start(&dir.join("root"), |c| c.server.max_sessions = 1);
    let ab = Abort::new();
    let canceller = {
        let ab = ab.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            ab.trigger("cancelled by the user");
        })
    };
    let t = Instant::now();
    let e = bench::run(&srv.client_cfg(), HOST, Dir::Download, 2, Duration::from_secs(5), &ab).unwrap_err();
    canceller.join().unwrap();
    assert!(format!("{e:#}").contains("cancelled"), "{e:#}");
    assert!(t.elapsed() < Duration::from_secs(4), "the cancel took {:?}", t.elapsed());
    // The server frees its slot: the next measurement gets in.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match bench::run(&srv.client_cfg(), HOST, Dir::Upload, 1, SHORT, &Abort::new()) {
            Err(e) if format!("{e:#}").contains("busy") && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100))
            }
            r => break assert!(r.unwrap().bytes_per_sec > 0.0),
        }
    }
}

#[test]
fn network_runs_four_steps() {
    let dir = scratch("bench-network");
    let srv = TestServer::start(&dir.join("root"), |c| c.server.max_sessions = 1);
    let steps = Mutex::new(Vec::new());
    let t = Instant::now();
    let p = bench::network(&srv.client_cfg(), HOST, &Abort::new(), |s| steps.lock().unwrap().push(s)).unwrap();
    assert_eq!(*steps.lock().unwrap(), [1, 2, 3, 4]);
    assert!(p.up.scaling() > 0.0 && p.down.scaling() > 0.0, "{p:?}");
    for r in [p.up.one, p.up.four, p.down.one, p.down.four] {
        assert!(r.bytes_per_sec > 0.0, "{p:?}");
    }
    assert!(t.elapsed() < Duration::from_secs(20), "four runs took {:?}", t.elapsed());
}
