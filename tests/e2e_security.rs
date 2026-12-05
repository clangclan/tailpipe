#![allow(clippy::field_reassign_with_default)]

//! Security end-to-end tests: mutual authentication, PUSH target checks, pre-auth limits,
//! cancelling a stuck handshake, data stream binding and client-side reply limits.

use std::io::Read;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use tailpipe::abort::Abort;
use tailpipe::auth;
use tailpipe::client::{self, Options, Refused, ServerUnverified};
use tailpipe::config::Config;
use tailpipe::proto::{
    FileEntry, Hello, HelloAck, MANIFEST_BATCH_MAX, Msg, PROTO_VER, encode_data_bind, op, read_msg, server_id, status,
    write_msg,
};
use tailpipe::telemetry::Ui;

mod common;
use common::*;

fn quiet() -> Options {
    Options { ui: Some(Ui::Quiet), ..Default::default() }
}

fn slash(p: &Path) -> String {
    format!("{}{}", p.display(), std::path::MAIN_SEPARATOR)
}

fn cfg_for(port: u16, psk: &str) -> Config {
    let mut cfg = Config::default();
    cfg.psk = psk.into();
    cfg.port = port;
    cfg.dev.allow_loopback = true;
    cfg
}

fn psk_bytes() -> Vec<u8> {
    hex::decode(PSK).unwrap()
}

fn ok_ack(proof_key: Option<(&[u8], [u8; 32], [u8; 32])>) -> HelloAck {
    let mut a = HelloAck {
        status: status::OK,
        session_id: auth::random_bytes(),
        slab_size: 4 << 20,
        streams: 2,
        message: server_id(),
        proof: None,
    };
    if let Some((psk, sn, cn)) = proof_key {
        a.proof = Some(auth::server_proof(psk, &sn, &cn, &a.signed_bytes()));
    }
    a
}

/// How a fake server answers after reading HELLO.
#[derive(Clone, Copy)]
enum Fake {
    /// Challenge, accept any answer, HELLO_ACK(OK) without a proof.
    NoProof,
    /// No challenge at all, just HELLO_ACK(OK).
    NoChallenge,
    /// Challenge, accept any answer, prove with a different key.
    WrongKey,
}

/// A one-connection fake server. Returns its address and a thread that reports every byte
/// the client sent after the HELLO_ACK, and whether a second connection (a data stream) came.
fn fake_server(kind: Fake) -> (SocketAddr, std::thread::JoinHandle<(Vec<u8>, bool)>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let h = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let Msg::Hello(_) = read_msg(&mut s).unwrap() else { panic!("expected HELLO") };
        let ack = match kind {
            Fake::NoChallenge => ok_ack(None),
            Fake::NoProof | Fake::WrongKey => {
                let sn: [u8; 32] = auth::random_bytes();
                write_msg(&mut s, &Msg::AuthChallenge(sn)).unwrap();
                let Msg::AuthResponse { nonce: cn, .. } = read_msg(&mut s).unwrap() else { panic!("expected answer") };
                match kind {
                    Fake::WrongKey => ok_ack(Some((&[0x55u8; 32], sn, cn))),
                    _ => ok_ack(None),
                }
            }
        };
        write_msg(&mut s, &Msg::HelloAck(ack)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut after = Vec::new();
        let _ = s.read_to_end(&mut after);
        l.set_nonblocking(true).unwrap();
        let second = l.accept().is_ok();
        (after, second)
    });
    (addr, h)
}

fn assert_unverified(e: &anyhow::Error) {
    assert!(e.downcast_ref::<ServerUnverified>().is_some(), "not a ServerUnverified error: {e:#}");
    assert!(format!("{e:#}").contains("could not prove"), "{e:#}");
}

#[test]
fn push_to_a_server_that_cannot_prove_the_key_sends_nothing() {
    let dir = scratch("sec-fake-push");
    write(&dir.join("src/secret.txt"), b"top secret contents");
    for kind in [Fake::NoProof, Fake::NoChallenge, Fake::WrongKey] {
        let (addr, h) = fake_server(kind);
        let e =
            client::push(&cfg_for(addr.port(), PSK), &slash(&dir.join("src")), "127.0.0.1", "", &quiet()).unwrap_err();
        assert_unverified(&e);
        let (after, second) = h.join().unwrap();
        assert!(after.is_empty(), "the client sent {} bytes after an unproven HELLO_ACK", after.len());
        assert!(!second, "the client opened a data stream");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pull_and_list_from_a_server_that_cannot_prove_the_key_fail() {
    let dir = scratch("sec-fake-pull");
    let (addr, h) = fake_server(Fake::NoProof);
    let e = client::pull(&cfg_for(addr.port(), PSK), "127.0.0.1", "x", &dir.join("dst").to_string_lossy(), &quiet())
        .unwrap_err();
    assert_unverified(&e);
    assert!(h.join().unwrap().0.is_empty());
    let (addr, h) = fake_server(Fake::WrongKey);
    assert_unverified(&client::list(&cfg_for(addr.port(), PSK), "127.0.0.1", "").unwrap_err());
    assert!(h.join().unwrap().0.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_real_server_with_another_key_is_refused() {
    let dir = scratch("sec-otherkey");
    write(&dir.join("src/a.txt"), b"hello");
    let srv = TestServer::start(&dir.join("root"), |c| c.psk = "ab".repeat(32));
    let e =
        client::push(&cfg_for(srv.addr.port(), PSK), &slash(&dir.join("src")), "127.0.0.1", "", &quiet()).unwrap_err();
    let r = e.downcast_ref::<Refused>().unwrap_or_else(|| panic!("not a refusal: {e:#}"));
    assert_eq!(r.status, status::AUTH_FAILED);
    assert!(!dir.join("root/a.txt").exists());
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn push_and_pull_still_work_with_mutual_auth() {
    let dir = scratch("sec-roundtrip");
    write(&dir.join("src/a.txt"), b"hello");
    write(&dir.join("src/sub/b.bin"), &vec![7u8; 300_000]);
    let srv = TestServer::start(&dir.join("root"), |_| {});
    let cfg = srv.client_cfg();
    let s = client::push(&cfg, &slash(&dir.join("src")), "127.0.0.1", "up", &quiet()).unwrap();
    assert_eq!((s.files_transferred, s.files_failed), (2, 0));
    let s = client::pull(&cfg, "127.0.0.1", "up/", &dir.join("back").to_string_lossy(), &quiet()).unwrap();
    assert_eq!((s.files_transferred, s.files_failed), (2, 0));
    assert_eq!(std::fs::read(dir.join("back/sub/b.bin")).unwrap(), vec![7u8; 300_000]);
    let l = client::list(&cfg, "127.0.0.1", "up").unwrap();
    assert_eq!(l.entries.len(), 2);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn current_server_refuses_version_one_before_challenging() {
    let dir = scratch("sec-v1-client");
    let srv = TestServer::start(&dir.join("root"), |_| {});
    let mut s = TcpStream::connect(srv.addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let hello = Hello {
        proto_ver: 1,
        slab_size: 1 << 20,
        streams: 2,
        zstd_level: 1,
        client_flags: 0,
        op: op::PUSH,
        namespace: String::new(),
        path: "unused".into(),
    };
    write_msg(&mut s, &Msg::Hello(hello)).unwrap();
    let Msg::HelloAck(ack) = read_msg(&mut s).unwrap() else { panic!("expected an immediate refusal") };
    assert_eq!(ack.status, status::VERSION_MISMATCH);
    assert_eq!(ack.proof, None);
    assert_eq!(ack.message, "this server speaks protocol 2, the client 1");
    assert!(!dir.join("root/unused").exists());
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn current_client_reports_a_version_one_servers_refusal() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let Msg::Hello(hello) = read_msg(&mut s).unwrap() else { panic!("expected HELLO") };
        assert_eq!(hello.proto_ver, 2);
        let ack = HelloAck {
            status: status::VERSION_MISMATCH,
            session_id: [0; 16],
            slab_size: 0,
            streams: 0,
            message: "this server speaks protocol 1, the client 2".into(),
            proof: None,
        };
        write_msg(&mut s, &Msg::HelloAck(ack)).unwrap();
        let mut byte = [0u8; 1];
        let closed = match s.read(&mut byte) {
            Ok(n) => n == 0,
            Err(e) => matches!(e.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted),
        };
        assert!(closed, "client continued after the rejection or left the connection open");
    });
    let err = client::list(&cfg_for(addr.port(), PSK), "127.0.0.1", "").unwrap_err();
    let refused = err.downcast_ref::<Refused>().expect("client returns a version refusal");
    assert_eq!(refused.status, status::VERSION_MISMATCH);
    assert!(refused.to_string().contains("protocol version mismatch"));
    peer.join().unwrap();
}

/// An authenticated raw control connection (the server's session stays open while it lives).
fn raw_session(addr: SocketAddr, operation: u8, path: &str) -> (TcpStream, HelloAck) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let hello = Hello {
        proto_ver: PROTO_VER,
        slab_size: 1 << 20,
        streams: 2,
        zstd_level: 1,
        client_flags: 0,
        op: operation,
        namespace: String::new(),
        path: path.into(),
    };
    write_msg(&mut s, &Msg::Hello(hello)).unwrap();
    let Msg::AuthChallenge(sn) = read_msg(&mut s).unwrap() else { panic!("expected a challenge") };
    let cn: [u8; 32] = auth::random_bytes();
    write_msg(&mut s, &Msg::AuthResponse { nonce: cn, mac: auth::respond(&psk_bytes(), &sn, &cn) }).unwrap();
    let Msg::HelloAck(ack) = read_msg(&mut s).unwrap() else { panic!("expected HELLO_ACK") };
    assert_eq!(ack.status, status::OK, "{}", ack.message);
    let proof = ack.proof.expect("a successful HELLO_ACK carries a proof");
    assert!(auth::verify_server(&psk_bytes(), &sn, &cn, &ack.signed_bytes(), &proof));
    (s, ack)
}

fn refusal(e: &anyhow::Error) -> u8 {
    e.downcast_ref::<Refused>().unwrap_or_else(|| panic!("not a refusal: {e:#}")).status
}

#[cfg(windows)]
#[test]
fn rejected_push_through_a_junction_creates_nothing_outside() {
    let dir = scratch("sec-junction");
    let (root, outside) = (dir.join("root"), dir.join("outside"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let ok = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(root.join("link"))
        .arg(&outside)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "mklink /J failed");
    write(&dir.join("src/a.txt"), b"hello");
    let srv = TestServer::start(&root, |_| {});
    let cfg = srv.client_cfg();
    for remote in ["link/new/deeper", "link/new", "link"] {
        let e = client::push(&cfg, &slash(&dir.join("src")), "127.0.0.1", remote, &quiet()).unwrap_err();
        assert_eq!(refusal(&e), status::BAD_PATH, "{remote}: {e:#}");
    }
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "something was created outside the share");
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn busy_and_colliding_pushes_leave_no_new_folder() {
    let dir = scratch("sec-busy");
    let root = dir.join("root");
    write(&dir.join("src/a.txt"), b"hello");
    let srv = TestServer::start(&root, |c| c.server.max_sessions = 0);
    let e = client::push(&srv.client_cfg(), &slash(&dir.join("src")), "127.0.0.1", "fresh/dir", &quiet()).unwrap_err();
    assert_eq!(refusal(&e), status::BUSY, "{e:#}");
    assert!(!root.join("fresh").exists());
    drop(srv);

    let srv = TestServer::start(&root, |_| {});
    let (_held, _) = raw_session(srv.addr, op::PUSH, "a");
    let e = client::push(&srv.client_cfg(), &slash(&dir.join("src")), "127.0.0.1", "a/new", &quiet()).unwrap_err();
    assert_eq!(refusal(&e), status::BUSY, "{e:#}");
    assert!(root.join("a").is_dir() && !root.join("a/new").exists());
    drop(_held);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn push_into_a_file_is_refused_without_creating_anything() {
    let dir = scratch("sec-intofile");
    let root = dir.join("root");
    write(&root.join("f.txt"), b"x");
    write(&dir.join("src/a.txt"), b"hello");
    let srv = TestServer::start(&root, |_| {});
    let e = client::push(&srv.client_cfg(), &slash(&dir.join("src")), "127.0.0.1", "f.txt/sub", &quiet()).unwrap_err();
    assert_eq!(refusal(&e), status::BAD_PATH, "{e:#}");
    assert_eq!(std::fs::read(root.join("f.txt")).unwrap(), b"x");
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn data_bind_with_a_bad_stream_index_is_reset() {
    let dir = scratch("sec-bind");
    let srv = TestServer::start(&dir.join("root"), |_| {});
    let (_ctrl, ack) = raw_session(srv.addr, op::PUSH, "");
    let mut d = TcpStream::connect(srv.addr).unwrap();
    use std::io::Write;
    d.write_all(&encode_data_bind(&ack.session_id, ack.streams + 5)).unwrap();
    d.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let r = d.read(&mut [0u8; 8]);
    assert!(
        matches!(&r, Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset || e.kind() == std::io::ErrorKind::ConnectionAborted),
        "{r:?}"
    );
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unauthenticated_connections_are_capped_per_address() {
    let dir = scratch("sec-preauth");
    let srv = TestServer::start(&dir.join("root"), |_| {});
    let silent: Vec<TcpStream> =
        (0..tailpipe::server::MAX_PRE_AUTH_PER_IP).map(|_| TcpStream::connect(srv.addr).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(300));
    let extra = socket2::Socket::new(socket2::Domain::for_address(srv.addr), socket2::Type::STREAM, None).unwrap();
    extra.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let t = Instant::now();
    // The peer's reset can arrive before connect returns, especially on macOS.
    let r = extra
        .connect_timeout(&srv.addr.into(), Duration::from_secs(5))
        .and_then(|()| TcpStream::from(extra).read(&mut [0u8; 8]));
    let reset = matches!(&r, Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted));
    assert!((matches!(r, Ok(0)) || reset) && t.elapsed() < Duration::from_secs(3), "{r:?} after {:?}", t.elapsed());
    drop(silent);
    // The places come back once those connections end.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match client::list(&srv.client_cfg(), "127.0.0.1", "") {
            Ok(_) => break,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => panic!("listing still fails: {e:#}"),
        }
    }
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cancel_during_a_stuck_handshake_returns_at_once() {
    let dir = scratch("sec-stuck-hs");
    write(&dir.join("src/a.txt"), b"hello");
    // Accepts the connection, then never answers (nor reads).
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let hold = std::thread::spawn(move || {
        let c = l.accept().unwrap();
        std::thread::sleep(Duration::from_secs(6));
        drop(c);
    });
    let ab = Abort::new();
    let ab2 = ab.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        ab2.trigger("cancelled by the user");
    });
    let t = Instant::now();
    let opts = Options { abort: Some(ab), ..quiet() };
    let e = client::push(&cfg_for(port, PSK), &slash(&dir.join("src")), "127.0.0.1", "", &opts).unwrap_err();
    assert!(format!("{e:#}").contains("cancelled"), "{e:#}");
    assert!(t.elapsed() < Duration::from_secs(3), "cancel took {:?}", t.elapsed());
    hold.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_caps_the_listing_it_accepts() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let h = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let Msg::Hello(_) = read_msg(&mut s).unwrap() else { panic!() };
        let sn: [u8; 32] = auth::random_bytes();
        write_msg(&mut s, &Msg::AuthChallenge(sn)).unwrap();
        let Msg::AuthResponse { nonce: cn, .. } = read_msg(&mut s).unwrap() else { panic!() };
        let mut ack = ok_ack(Some((&psk_bytes(), sn, cn)));
        ack.session_id = [0; 16];
        ack.slab_size = 0;
        ack.streams = 0;
        ack.proof = Some(auth::server_proof(&psk_bytes(), &sn, &cn, &ack.signed_bytes()));
        write_msg(&mut s, &Msg::HelloAck(ack)).unwrap();
        // Endless batches of distinct names, never final.
        for seq in 0u32.. {
            let entries = (0..MANIFEST_BATCH_MAX as u32)
                .map(|i| FileEntry { file_id: i, size: 1, mtime_ns: 0, attr: 0, rel_path: format!("f{seq}_{i}") })
                .collect();
            if write_msg(&mut s, &Msg::Manifest { seq, is_final: false, entries }).is_err() {
                break;
            }
        }
    });
    let e = client::list(&cfg_for(port, PSK), "127.0.0.1", "").unwrap_err();
    assert!(format!("{e:#}").contains("more than"), "{e:#}");
    h.join().unwrap();
}
