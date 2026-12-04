#![allow(clippy::field_reassign_with_default)]

//! `op::BENCH` end to end: a real server on 127.0.0.1 (loopback allowed via
//! `dev.allow_loopback`) and the real measuring client, in one process.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tailpipe::abort::Abort;
use tailpipe::bench::{self, BenchError, Dir};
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
fn bench_waits_for_all_streams_and_resets_a_duplicate() {
    use tailpipe::proto::{Hello, Msg, PROTO_VER, SessionTotals, encode_data_bind, op, read_msg, status, write_msg};

    fn report(ctrl: &mut TcpStream) -> (u32, u64) {
        loop {
            match read_msg(ctrl).unwrap() {
                Msg::BenchReport { elapsed_ms, bytes } => return (elapsed_ms, bytes),
                Msg::Heartbeat(_) => {}
                msg => panic!("unexpected {} during a measurement", msg.type_name()),
            }
        }
    }

    let dir = scratch("bench-bind");
    let srv = TestServer::start(&dir.join("root"), |_| {});
    let mut ctrl = TcpStream::connect(srv.addr).unwrap();
    ctrl.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let hello = Hello {
        proto_ver: PROTO_VER,
        slab_size: MIB as u32,
        streams: 2,
        zstd_level: 1,
        client_flags: 0,
        op: op::BENCH,
        namespace: String::new(),
        path: "upload".into(),
    };
    write_msg(&mut ctrl, &Msg::Hello(hello)).unwrap();
    let Msg::AuthChallenge(sn) = read_msg(&mut ctrl).unwrap() else { panic!("expected AUTH_CHALLENGE") };
    let nonce = tailpipe::auth::random_bytes();
    let psk = hex::decode(PSK).unwrap();
    let mac = tailpipe::auth::respond(&psk, &sn, &nonce);
    write_msg(&mut ctrl, &Msg::AuthResponse { nonce, mac }).unwrap();
    let Msg::HelloAck(ack) = read_msg(&mut ctrl).unwrap() else { panic!("expected HELLO_ACK") };
    assert_eq!(ack.status, status::OK);

    let bind = |idx| {
        let mut data = TcpStream::connect(srv.addr).unwrap();
        data.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        data.write_all(&encode_data_bind(&ack.session_id, idx)).unwrap();
        data
    };
    let mut first = bind(0);
    first.write_all(&[7; 1024]).unwrap();
    assert_eq!(report(&mut ctrl), (0, 0));
    assert_eq!(report(&mut ctrl), (0, 0));
    let mut second = bind(1);
    second.write_all(&[8; 1024]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let (elapsed_ms, bytes) = report(&mut ctrl);
        if bytes == 2048 {
            assert!(elapsed_ms > 0);
            break;
        }
        assert!(Instant::now() < deadline, "both streams did not start");
    }

    let mut duplicate = bind(0);
    assert_eq!(duplicate.read(&mut [0]).unwrap_err().kind(), ErrorKind::ConnectionReset);
    first.write_all(&[9; 1024]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while report(&mut ctrl).1 < 3072 {
        assert!(Instant::now() < deadline, "the original stream stopped");
    }
    write_msg(&mut ctrl, &Msg::Finish(SessionTotals { files: 0, raw_bytes: 0, wire_bytes: 0 })).unwrap();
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

/// A 0.3.x server on 127.0.0.1: authenticates the client as the real one does, then answers
/// op 4 with INTERNAL "unknown operation 4" and closes. Returns its address and a receiver
/// that gets whether the client's MAC was right once the server is done.
fn old_server() -> (u16, crossbeam_channel::Receiver<bool>) {
    use tailpipe::proto::{HelloAck, Msg, read_msg_pre_auth, status, write_msg};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (done_tx, done_rx) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let Msg::Hello(h) = read_msg_pre_auth(&mut s).unwrap() else { panic!("expected HELLO") };
        assert_eq!(h.op, 4);
        let server_nonce: [u8; 32] = tailpipe::auth::random_bytes();
        write_msg(&mut s, &Msg::AuthChallenge(server_nonce)).unwrap();
        let Msg::AuthResponse { nonce, mac } = read_msg_pre_auth(&mut s).unwrap() else { panic!("expected AUTH") };
        let psk = hex::decode(PSK).unwrap();
        let authed = tailpipe::auth::verify(&psk, &server_nonce, &nonce, &mac);
        let ack = HelloAck {
            status: status::INTERNAL,
            session_id: [0; 16],
            slab_size: 0,
            streams: 0,
            message: "unknown operation 4".into(),
            proof: None,
        };
        write_msg(&mut s, &Msg::HelloAck(ack)).unwrap();
        let _ = s.shutdown(std::net::Shutdown::Write);
        // The client closes its end; nothing else arrives.
        let mut rest = Vec::new();
        let _ = std::io::Read::read_to_end(&mut s, &mut rest);
        done_tx.send(authed && rest.is_empty()).unwrap();
    });
    (port, done_rx)
}

#[test]
fn bench_against_an_old_server_is_unsupported() {
    let (port, done) = old_server();
    let mut cfg = tailpipe::config::Config::default();
    cfg.psk = PSK.into();
    cfg.port = port;
    cfg.dev.allow_loopback = true;
    let t = Instant::now();
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || tx.send(bench::run(&cfg, HOST, Dir::Upload, 1, SHORT, &Abort::new())).unwrap());
    let res = rx.recv_timeout(Duration::from_secs(10)).expect("the measurement hangs");
    let e = res.unwrap_err();
    assert_eq!(e.downcast_ref::<BenchError>(), Some(&BenchError::Unsupported("unknown operation 4".into())), "{e:#}");
    assert!(format!("{e:#}").contains("0.4.1 or newer needed"), "{e:#}");
    assert!(t.elapsed() < Duration::from_secs(5), "the refusal took {:?}", t.elapsed());
    assert!(done.recv_timeout(Duration::from_secs(5)).expect("the old server hangs"), "authenticated, then closed");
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
    let (p, ip) =
        bench::network_with_peer(&srv.client_cfg(), "LOCALHOST", &Abort::new(), |s| steps.lock().unwrap().push(s))
            .unwrap();
    assert_eq!(ip, srv.addr.ip());
    assert_eq!(*steps.lock().unwrap(), [1, 2, 3, 4]);
    assert!(p.up.scaling() > 0.0 && p.down.scaling() > 0.0, "{p:?}");
    for r in [p.up.one, p.up.four, p.down.one, p.down.four] {
        assert!(r.bytes_per_sec > 0.0, "{p:?}");
    }
    assert!(t.elapsed() < Duration::from_secs(20), "four runs took {:?}", t.elapsed());
}
