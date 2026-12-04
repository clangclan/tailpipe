#![allow(clippy::field_reassign_with_default)]

//! Folder sizes after a listing (`client_flag::DIR_SIZES`) end to end: a real server on
//! 127.0.0.1 (loopback allowed via `dev.allow_loopback`) and the real client, in one process.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use tailpipe::client::{self, SizeStream};
use tailpipe::dirsize::{self, DirSize, SizeEvent};
use tailpipe::proto::{FileEntry, HelloAck, Msg, attr, client_flag, op, read_msg_pre_auth, status, write_msg};

mod common;
use common::*;

const HOST: &str = "127.0.0.1";

/// `a/` (files several levels down), `empty/`, `top.bin`.
fn sample(root: &Path) {
    write(&root.join("a/one.txt"), b"12345");
    write(&root.join("a/b/two.bin"), &[7u8; 1000]);
    write(&root.join("a/b/c/d/deep.txt"), &vec![1u8; 70_000]);
    std::fs::create_dir_all(root.join("a/b/c/empty inside")).unwrap();
    std::fs::create_dir_all(root.join("empty")).unwrap();
    write(&root.join("top.bin"), &[0u8; 1234]);
}

/// `n` small files spread over a few subfolders of `dir`.
fn many_files(dir: &Path, n: usize) {
    for i in 0..n {
        write(&dir.join(format!("s{}/f{i}.txt", i % 4)), &vec![b'x'; i % 50]);
    }
}

/// Read events until End (at most `limit`), checking on the way that sizes only grow, that
/// nothing follows a folder's done size and that only `folders` are named. Returns every
/// Size event in order.
fn drain(s: &mut SizeStream, folders: &[&str], limit: Duration) -> Vec<(String, DirSize)> {
    let deadline = Instant::now() + limit;
    let mut seen: Vec<(String, DirSize)> = Vec::new();
    let mut last: HashMap<String, DirSize> = HashMap::new();
    loop {
        assert!(Instant::now() < deadline, "no End within {limit:?}; so far {seen:?}");
        match s.next_event() {
            SizeEvent::Size(name, size) => {
                assert!(folders.contains(&name.as_str()), "event for {name:?}, not a listed folder");
                if let Some(prev) = last.get(&name) {
                    assert!(!prev.done, "{name:?} sent again after its done size");
                    assert!(
                        size.bytes >= prev.bytes && size.files >= prev.files,
                        "{name:?} shrank: {prev:?} -> {size:?}"
                    );
                }
                last.insert(name.clone(), size);
                seen.push((name, size));
            }
            SizeEvent::Waiting => {}
            SizeEvent::End => break,
        }
    }
    seen
}

fn finals(events: &[(String, DirSize)]) -> HashMap<String, DirSize> {
    events.iter().filter(|(_, s)| s.done).map(|(n, s)| (n.clone(), *s)).collect()
}

#[test]
fn sizes_follow_the_listing() {
    let dir = scratch("sizes-basic");
    let root = dir.join("root");
    sample(&root);
    let srv = TestServer::start(&root, |_| {});
    let (listing, mut sizes) = client::list_sized(&srv.client_cfg(), HOST, "").unwrap();
    let names: Vec<_> = listing.entries.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
    assert_eq!(names, [("a", true), ("empty", true), ("top.bin", false)]);
    let events = drain(&mut sizes, &["a", "empty"], Duration::from_secs(20));
    let done = finals(&events);
    assert_eq!(done.len(), 2, "{events:?}");
    assert_eq!(done["a"], dirsize::total(&root.join("a")));
    assert_eq!(done["a"], DirSize { bytes: 71_005, files: 3, done: true, partial: false });
    assert_eq!(done["empty"], DirSize { bytes: 0, files: 0, done: true, partial: false });
    assert_eq!(sizes.next_event(), SizeEvent::End, "End stays End");
}

#[test]
fn a_slow_walk_reports_progress() {
    let dir = scratch("sizes-progress");
    let root = dir.join("root");
    many_files(&root.join("many"), 400);
    let srv = TestServer::start(&root, |c| c.dev.dir_size_slow_ms = Some(30));
    let (_, mut sizes) = client::list_sized(&srv.client_cfg(), HOST, "").unwrap();
    let events = drain(&mut sizes, &["many"], Duration::from_secs(20));
    let partial = events.iter().filter(|(_, s)| !s.done).count();
    assert!(partial >= 2, "progress before the done size: {events:?}");
    assert!(events.last().unwrap().1.done, "{events:?}");
    assert_eq!(finals(&events)["many"], dirsize::total(&root.join("many")));
    assert_eq!(finals(&events)["many"].files, 400);
}

#[test]
fn a_plain_listing_still_returns_at_once() {
    let dir = scratch("sizes-plain");
    let root = dir.join("root");
    many_files(&root.join("many"), 300);
    // Sizes would take seconds here; a plain listing does not wait for them.
    let srv = TestServer::start(&root, |c| c.dev.dir_size_slow_ms = Some(1000));
    let t = Instant::now();
    let l = client::list(&srv.client_cfg(), HOST, "").unwrap();
    assert_eq!(l.entries.len(), 1);
    assert!(t.elapsed() < Duration::from_millis(1500), "the listing took {:?}", t.elapsed());
}

#[test]
fn a_truncated_listing_sizes_only_the_listed_folders() {
    let dir = scratch("sizes-truncated");
    let root = dir.join("root");
    for i in 0..8 {
        write(&root.join(format!("d{i}/f.txt")), &vec![b'x'; i + 1]);
    }
    let srv = TestServer::start(&root, |c| c.dev.list_limit = Some(5));
    let (listing, mut sizes) = client::list_sized(&srv.client_cfg(), HOST, "").unwrap();
    assert_eq!((listing.entries.len(), listing.total), (5, 8));
    let listed = ["d0", "d1", "d2", "d3", "d4"];
    let done = finals(&drain(&mut sizes, &listed, Duration::from_secs(20)));
    assert_eq!(done.keys().map(String::as_str).collect::<HashSet<_>>(), listed.into_iter().collect());
    for (i, name) in listed.iter().enumerate() {
        assert_eq!(done[*name], DirSize { bytes: i as u64 + 1, files: 1, done: true, partial: false });
    }
}

#[test]
fn dropped_streams_free_the_walk_slots() {
    let dir = scratch("sizes-slots");
    let root = dir.join("root");
    // About 20 slices of 400 ms: each walk of `big` takes several seconds.
    many_files(&root.join("big"), 1300);
    write(&root.join("small/inner/f.txt"), b"abc");
    let srv = TestServer::start(&root, |c| c.dev.dir_size_slow_ms = Some(400));
    let cfg = srv.client_cfg();
    let mut held = Vec::new();
    for _ in 0..2 {
        let (_, mut s) = client::list_sized(&cfg, HOST, "").unwrap();
        match s.next_event() {
            SizeEvent::Size(name, size) => assert!(name == "big" && !size.done, "{name} {size:?}"),
            e => panic!("expected the first size of big, got {e:?}"),
        }
        held.push(s);
    }
    // Both walk slots are taken: the third waits (heartbeats) for its turn.
    let (_, mut third) = client::list_sized(&cfg, HOST, "small").unwrap();
    assert_eq!(third.next_event(), SizeEvent::Waiting);
    drop(held);
    let t = Instant::now();
    let events = drain(&mut third, &["inner"], Duration::from_secs(20));
    assert_eq!(finals(&events)["inner"], DirSize { bytes: 3, files: 1, done: true, partial: false });
    assert!(t.elapsed() < Duration::from_secs(5), "the slots came free after {:?}", t.elapsed());
}

#[test]
fn a_stopping_server_ends_the_walk() {
    let dir = scratch("sizes-stop");
    let root = dir.join("root");
    many_files(&root.join("big"), 1300);
    let srv = TestServer::start(&root, |c| c.dev.dir_size_slow_ms = Some(300));
    let (_, mut sizes) = client::list_sized(&srv.client_cfg(), HOST, "").unwrap();
    assert!(matches!(sizes.next_event(), SizeEvent::Size(_, s) if !s.done));
    drop(srv);
    let t = Instant::now();
    let events = drain(&mut sizes, &["big"], Duration::from_secs(20));
    assert!(events.iter().all(|(_, s)| !s.done), "the walk went on: {events:?}");
    assert!(t.elapsed() < Duration::from_secs(3), "End after {:?}", t.elapsed());
}

/// A server on 127.0.0.1 that authenticates the client as the real one does (with the
/// server proof), answers a LIST with `entries`, then sends `after` and closes. Returns its
/// port and a receiver that gets the client's HELLO flags.
fn fake_server(entries: Vec<FileEntry>, after: Vec<Msg>) -> (u16, crossbeam_channel::Receiver<u32>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let Msg::Hello(h) = read_msg_pre_auth(&mut s).unwrap() else { panic!("expected HELLO") };
        assert_eq!(h.op, op::LIST);
        let server_nonce: [u8; 32] = tailpipe::auth::random_bytes();
        write_msg(&mut s, &Msg::AuthChallenge(server_nonce)).unwrap();
        let Msg::AuthResponse { nonce, mac } = read_msg_pre_auth(&mut s).unwrap() else { panic!("expected AUTH") };
        let psk = hex::decode(PSK).unwrap();
        assert!(tailpipe::auth::verify(&psk, &server_nonce, &nonce, &mac));
        let mut ack = HelloAck {
            status: status::OK,
            session_id: [0; 16],
            slab_size: 0,
            streams: 0,
            message: "tailpipe/0.4.0".into(),
            proof: None,
        };
        ack.proof = Some(tailpipe::auth::server_proof(&psk, &server_nonce, &nonce, &ack.signed_bytes()));
        write_msg(&mut s, &Msg::HelloAck(ack)).unwrap();
        write_msg(&mut s, &Msg::Manifest { seq: 0, is_final: true, entries }).unwrap();
        for m in &after {
            write_msg(&mut s, m).unwrap();
        }
        let _ = s.shutdown(std::net::Shutdown::Write);
        tx.send(h.client_flags).unwrap();
        let mut rest = Vec::new();
        let _ = std::io::Read::read_to_end(&mut s, &mut rest);
    });
    (port, rx)
}

fn entry(id: u32, name: &str, dir: bool) -> FileEntry {
    FileEntry { file_id: id, size: 0, mtime_ns: 0, attr: if dir { attr::DIR } else { 0 }, rel_path: name.into() }
}

fn cfg_for(port: u16) -> tailpipe::config::Config {
    let mut cfg = tailpipe::config::Config::default();
    cfg.psk = PSK.into();
    cfg.port = port;
    cfg.dev.allow_loopback = true;
    cfg
}

#[test]
fn an_old_server_sends_no_sizes() {
    init_log();
    // A 0.4.0 server ignores the flag: listing, then close.
    let (port, flags) = fake_server(vec![entry(0, "photos", true), entry(1, "notes.txt", false)], Vec::new());
    let (listing, mut sizes) = client::list_sized(&cfg_for(port), HOST, "").unwrap();
    assert_eq!(listing.entries.len(), 2);
    assert_eq!(flags.recv_timeout(Duration::from_secs(5)).unwrap() & client_flag::DIR_SIZES, client_flag::DIR_SIZES);
    let t = Instant::now();
    assert_eq!(sizes.next_event(), SizeEvent::End);
    assert!(t.elapsed() < Duration::from_secs(2), "End took {:?}", t.elapsed());
    assert_eq!(sizes.next_event(), SizeEvent::End);
}

#[test]
fn stray_sizes_are_ignored_and_other_messages_end_the_stream() {
    init_log();
    let size = |file_id, bytes, done| Msg::DirSize { file_id, bytes, files: 1, done, partial: false };
    let after = vec![
        size(1, 10, true),  // a file
        size(99, 10, true), // not listed
        Msg::Heartbeat(1),
        size(0, 5, false),
        size(0, 6, true),
        Msg::BenchReport { elapsed_ms: 1, bytes: 2 },
        size(2, 7, true), // after the stream broke
    ];
    let (port, _) =
        fake_server(vec![entry(0, "photos", true), entry(1, "notes.txt", false), entry(2, "x", true)], after);
    let (_, mut sizes) = client::list_sized(&cfg_for(port), HOST, "").unwrap();
    let got: Vec<_> = std::iter::from_fn(|| match sizes.next_event() {
        SizeEvent::End => None,
        e => Some(e),
    })
    .take(10)
    .collect();
    let s = |bytes, done| DirSize { bytes, files: 1, done, partial: false };
    assert_eq!(
        got,
        [
            SizeEvent::Waiting,
            SizeEvent::Size("photos".into(), s(5, false)),
            SizeEvent::Size("photos".into(), s(6, true)),
        ]
    );
    assert_eq!(sizes.next_event(), SizeEvent::End);
}

#[test]
fn unreadable_folders_are_sent_as_partial() {
    if !permissions_can_deny_listing() {
        return;
    }
    let dir = scratch("sizes-partial");
    let root = dir.join("root");
    write(&root.join("mixed/a.txt"), b"abc");
    write(&root.join("mixed/locked/secret.txt"), &[0u8; 5000]);
    write(&root.join("locked/secret.txt"), &[0u8; 7000]);
    write(&root.join("open/b.txt"), b"bb");
    let _locks = [Locked::new(&root.join("mixed/locked")), Locked::new(&root.join("locked"))];
    let srv = TestServer::start(&root, |_| {});
    let (_, mut sizes) = client::list_sized(&srv.client_cfg(), HOST, "").unwrap();
    let done = finals(&drain(&mut sizes, &["locked", "mixed", "open"], Duration::from_secs(20)));
    assert_eq!(done["mixed"], DirSize { bytes: 3, files: 1, done: true, partial: true });
    assert_eq!(done["locked"], DirSize { bytes: 0, files: 0, done: true, partial: true });
    assert_eq!(done["open"], DirSize { bytes: 2, files: 1, done: true, partial: false });
}

#[test]
fn a_small_folder_is_sized_quickly_behind_big_walks() {
    let dir = scratch("sizes-fair");
    let root = dir.join("root");
    // Each walk of `big` takes about 25 slices of 400 ms, ten seconds or more.
    many_files(&root.join("big"), 1300);
    write(&root.join("small/inner/f.txt"), b"abc");
    let srv = TestServer::start(&root, |c| c.dev.dir_size_slow_ms = Some(400));
    let cfg = srv.client_cfg();
    // Two big walks take both walk slots.
    let mut big = Vec::new();
    for _ in 0..2 {
        let (_, mut s) = client::list_sized(&cfg, HOST, "").unwrap();
        match s.next_event() {
            SizeEvent::Size(name, size) => assert!(name == "big" && !size.done, "{name} {size:?}"),
            e => panic!("expected the first size of big, got {e:?}"),
        }
        big.push(s);
    }
    // Keep reading them so that they go on walking, until the small folder is done.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let readers: Vec<_> = big
        .into_iter()
        .map(|mut s| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    if s.next_event() == SizeEvent::End {
                        break;
                    }
                }
            })
        })
        .collect();
    let t = Instant::now();
    let (_, mut small) = client::list_sized(&cfg, HOST, "small").unwrap();
    let events = drain(&mut small, &["inner"], Duration::from_secs(30));
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(finals(&events)["inner"], DirSize { bytes: 3, files: 1, done: true, partial: false });
    assert!(t.elapsed() < Duration::from_secs(2), "the small folder waited {:?} behind the big walks", t.elapsed());
    for r in readers {
        r.join().unwrap();
    }
}
