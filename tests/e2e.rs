#![allow(clippy::field_reassign_with_default)]

//! End-to-end tests: a real server on 127.0.0.1 (loopback allowed via `dev.allow_loopback`)
//! and the real client, in one process.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tailpipe::abort::Abort;
use tailpipe::client::{self, Options};
use tailpipe::conflict::{Conflict, OnConflict, Resolver};
use tailpipe::receiver::has_partial_files;
use tailpipe::session::Summary;
use tailpipe::telemetry::{Stats, Ui};

mod common;
use common::*;

fn quiet() -> Options {
    Options { ui: Some(Ui::Quiet), ..Default::default() }
}

fn push(srv: &TestServer, src: &str, remote: &str, opts: &Options) -> anyhow::Result<Summary> {
    client::push(&srv.client_cfg(), src, "127.0.0.1", remote, opts)
}

fn pull(srv: &TestServer, remote: &str, local: &str, opts: &Options) -> anyhow::Result<Summary> {
    client::pull(&srv.client_cfg(), "127.0.0.1", remote, local, opts)
}

/// Push, waiting out "server busy" while the server still winds down an interrupted session.
fn push_when_free(srv: &TestServer, src: &str, opts: &Options) -> Summary {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        match push(srv, src, "", opts) {
            Err(e) if format!("{e:#}").contains("server busy") && std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100))
            }
            r => return r.expect("push after the interrupted one"),
        }
    }
}

/// Resume point recorded in a checkpoint file (0 if there is none).
fn ckpt_hwm(ckpt: &Path) -> u64 {
    match std::fs::read(ckpt) {
        Ok(d) if d.len() >= 32 => u64::from_le_bytes(d[24..32].try_into().unwrap()),
        _ => 0,
    }
}

fn slash(p: &Path) -> String {
    format!("{}{}", p.display(), std::path::MAIN_SEPARATOR)
}

fn random(seed: u64, n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    xorshift_fill(seed, &mut v);
    v
}

fn text(seed: u64, n: usize) -> Vec<u8> {
    let words = ["alpha ", "beta ", "gamma ", "delta ", "tailscale ", "transfer ", "block ", "\n"];
    let mut v = Vec::with_capacity(n + 16);
    let mut x = seed | 1;
    while v.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(words[(x % words.len() as u64) as usize].as_bytes());
    }
    v.truncate(n);
    v
}

/// A tree with the awkward cases: empty file, empty folder, nesting, many small files,
/// incompressible data, a non-ASCII name and files larger than one slab.
fn make_tree(root: &Path) -> usize {
    let mut files = 0;
    let mut put = |rel: &str, data: Vec<u8>| {
        write(&root.join(rel), &data);
        files += 1;
    };
    put("readme.txt", text(1, 300_000));
    put("empty.bin", Vec::new());
    put("nested/deep/x/random.bin", random(2, 5 * MIB + 12_345));
    put("nested/photo.jpg", random(3, MIB + 7));
    put("한글 폴더/노트 1.md", text(4, 10_000));
    put("big/mixed.dat", {
        let mut v = text(5, 9 * MIB);
        v.extend(random(6, 9 * MIB + 3));
        v
    });
    for i in 0..150u64 {
        let size = (i as usize * 97) % 5000;
        put(&format!("many/{}/f{i}.{}", i % 7, ["txt", "log", "bin"][i as usize % 3]), text(100 + i, size));
    }
    std::fs::create_dir_all(root.join("emptydir/inner")).unwrap();
    files
}

/// Compare two trees: same entries, same file contents, same modification times.
fn assert_same_tree(a: &Path, b: &Path) {
    fn list(root: &Path, dir: &Path, out: &mut Vec<(String, bool)>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            let is_dir = e.file_type().unwrap().is_dir();
            out.push((rel, is_dir));
            if is_dir {
                list(root, &p, out);
            }
        }
    }
    let (mut la, mut lb) = (Vec::new(), Vec::new());
    list(a, a, &mut la);
    list(b, b, &mut lb);
    la.sort();
    lb.sort();
    assert_eq!(la, lb, "trees differ: {} vs {}", a.display(), b.display());
    for (rel, is_dir) in la {
        if is_dir {
            continue;
        }
        let (pa, pb) = (a.join(&rel), b.join(&rel));
        assert_same_file(&pa, &pb);
        let (ma, mb) = (std::fs::metadata(&pa).unwrap(), std::fs::metadata(&pb).unwrap());
        assert_eq!(ma.modified().unwrap(), mb.modified().unwrap(), "mtime differs: {rel}");
    }
}

fn assert_same_file(a: &Path, b: &Path) {
    let (mut fa, mut fb) = (std::fs::File::open(a).unwrap(), std::fs::File::open(b).unwrap());
    assert_eq!(fa.metadata().unwrap().len(), fb.metadata().unwrap().len(), "size differs: {}", b.display());
    let (mut ba, mut bb) = (vec![0u8; MIB], vec![0u8; MIB]);
    let mut off = 0u64;
    loop {
        let n = fa.read(&mut ba).unwrap();
        if n == 0 {
            break;
        }
        fb.read_exact(&mut bb[..n]).unwrap();
        assert!(ba[..n] == bb[..n], "content differs near offset {off}: {}", b.display());
        off += n as u64;
    }
}

#[test]
fn push_skip_and_pull_roundtrip() {
    let dir = scratch("roundtrip");
    let (src, root, back) = (dir.join("src"), dir.join("root"), dir.join("back"));
    let files = make_tree(&src) as u64;
    let srv = TestServer::start(&root, |_| {});

    // Folder contents into a nested remote folder.
    let s = push(&srv, &slash(&src), "inbox/2026", &quiet()).expect("push");
    assert!(s.ok(), "push failures: {:?}", s.failures);
    assert_eq!(s.files_transferred, files);
    assert!(!has_partial_files(&root));
    assert_same_tree(&src, &root.join("inbox/2026"));

    // Unchanged files are skipped.
    let s = push(&srv, &slash(&src), "inbox/2026", &quiet()).expect("second push");
    assert!(s.ok());
    assert_eq!(s.files_transferred, 0);
    assert_eq!(s.files_up_to_date, files);
    assert_eq!(s.data_bytes, 0);

    // A changed file is sent again.
    std::thread::sleep(Duration::from_millis(20));
    write(&src.join("readme.txt"), &text(77, 123_456));
    let s = push(&srv, &slash(&src), "inbox/2026", &quiet()).expect("third push");
    assert_eq!(s.files_transferred, 1);
    assert_same_tree(&src, &root.join("inbox/2026"));

    // Folder itself (no trailing separator) lands as `<remote>/src`.
    let s = push(&srv, &src.to_string_lossy(), "", &quiet()).expect("push folder");
    assert!(s.ok());
    assert_same_tree(&src, &root.join("src"));

    // Single file.
    let s = push(&srv, &src.join("nested/photo.jpg").to_string_lossy(), "one", &quiet()).expect("push file");
    assert_eq!(s.files_transferred, 1);
    assert_same_file(&src.join("nested/photo.jpg"), &root.join("one/photo.jpg"));

    // Pull it all back.
    let s = pull(&srv, "inbox/2026/", &back.to_string_lossy(), &quiet()).expect("pull");
    assert!(s.ok(), "pull failures: {:?}", s.failures);
    assert_eq!(s.files_transferred, files);
    assert_same_tree(&src, &back);
    assert!(!has_partial_files(&back));

    // Pull a single file and a folder by name.
    let s = pull(&srv, "inbox/2026/big/mixed.dat", &dir.join("one").to_string_lossy(), &quiet()).expect("pull file");
    assert_eq!(s.files_transferred, 1);
    assert_same_file(&src.join("big/mixed.dat"), &dir.join("one/mixed.dat"));
    let s = pull(&srv, "inbox/2026/nested", &dir.join("two").to_string_lossy(), &quiet()).expect("pull folder");
    assert!(s.ok());
    assert_same_tree(&src.join("nested"), &dir.join("two/nested"));

    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn refuses_bad_paths_and_keys() {
    let dir = scratch("refuse");
    let (src, root) = (dir.join("src"), dir.join("root"));
    write(&src.join("a.txt"), b"hello");
    let srv = TestServer::start(&root, |_| {});

    let e = push(&srv, &slash(&src), "../escape", &quiet()).unwrap_err();
    assert!(format!("{e:#}").contains("bad path"), "{e:#}");
    let e = pull(&srv, "does/not/exist", &dir.join("x").to_string_lossy(), &quiet()).unwrap_err();
    assert!(format!("{e:#}").contains("bad path"), "{e:#}");

    let mut cfg = srv.client_cfg();
    cfg.psk = "ff".repeat(32);
    let e = client::push(&cfg, &slash(&src), "127.0.0.1", "", &quiet()).unwrap_err();
    assert!(format!("{e:#}").contains("authentication failed"), "{e:#}");
    assert!(!dir.join("escape").exists());

    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "macos")]
#[test]
fn mac_push_normalizes_source_and_destination_names() {
    use unicode_normalization::UnicodeNormalization;

    fn sole_name(dir: &Path) -> String {
        let names: Vec<_> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert_eq!(names.len(), 1, "{names:?}");
        names.into_iter().next().unwrap()
    }

    let dir = scratch("nfc-mac");
    let src = dir.join("src");
    let root = dir.join("share");
    let folder: String = "한글 폴더".nfd().collect();
    let file: String = "받침 있는 파일.txt".nfd().collect();
    write(&src.join(&folder).join(&file), b"content");
    assert_eq!(sole_name(&src), folder);
    assert_eq!(sole_name(&src.join(&folder)), file);
    let srv = TestServer::start(&root, |_| {});

    let s = push(&srv, &src.join(&folder).to_string_lossy(), "", &quiet()).unwrap();
    assert!(s.ok(), "{:?}", s.failures);
    assert_eq!(s.files_transferred, 1);
    for base in [&src, &root] {
        assert_eq!(sole_name(base), "한글 폴더");
        assert_eq!(sole_name(&base.join("한글 폴더")), "받침 있는 파일.txt");
        assert_eq!(std::fs::read(base.join("한글 폴더/받침 있는 파일.txt")).unwrap(), b"content");
    }
    drop(srv);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn recovers_from_dropped_data_streams() {
    let dir = scratch("drop");
    let (src, root, back) = (dir.join("src"), dir.join("root"), dir.join("back"));
    write_big(&src.join("a.bin"), 10, 24 * MIB + 5);
    write(&src.join("b.txt"), &text(11, 3 * MIB));
    for i in 0..40u64 {
        write(&src.join(format!("small/{i}.txt")), &text(200 + i, 1000 + i as usize));
    }
    // The server sends during pull: make its stream 0 drop as well.
    let srv = TestServer::start(&root, |c| c.transfer.debug_drop_stream_after = Some(3));

    // Push: the client's stream 0 is cut after 3 blocks; it must reconnect and resend.
    let opts = Options { slab_mib: Some(1), streams: Some(3), debug_drop_stream_after: Some(3), ..quiet() };
    let s = push(&srv, &slash(&src), "", &opts).expect("push with a dropped stream");
    assert!(s.ok(), "{:?}", s.failures);
    assert_same_tree(&src, &root);
    assert!(!has_partial_files(&root));

    // Pull: the server's stream 0 is cut; the client re-dials it.
    let opts = Options { slab_mib: Some(1), streams: Some(3), ..quiet() };
    let s = pull(&srv, "", &back.to_string_lossy(), &opts).expect("pull with a dropped stream");
    assert!(s.ok(), "{:?}", s.failures);
    assert_same_tree(&src, &back);
    assert!(!has_partial_files(&back));

    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resumes_an_interrupted_push() {
    let dir = scratch("resume");
    let (src, root) = (dir.join("src"), dir.join("root"));
    let size = 160 * MIB + 123;
    write_big(&src.join("huge.bin"), 42, size);
    // One session at a time, so the second push waits for the first one to finish cleaning up.
    let srv = TestServer::start(&root, |c| c.server.max_sessions = 1);

    let opts = Options { slab_mib: Some(1), debug_abort_after_acks: Some(100), ..quiet() };
    let e = push(&srv, &slash(&src), "", &opts).expect_err("the first push must abort");
    assert!(format!("{e:#}").contains("debug"), "{e:#}");

    // Blocks are applied out of order, so the resume point is whatever contiguous prefix the
    // server saved, not a fixed size. It only grows until the aborted session is torn down,
    // so the value read before the push that gets the slot is a lower bound of the one used.
    let ckpt = ckpt_of(&root.join("huge.bin"), "huge.bin", &src.join("huge.bin"));
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut hwm = 0;
    while hwm == 0 {
        assert!(std::time::Instant::now() < deadline, "the aborted push left no resume point");
        std::thread::sleep(Duration::from_millis(10));
        hwm = ckpt_hwm(&ckpt);
    }
    let (s, hwm) = loop {
        // A read can fail while the server replaces the file; keep the largest value seen.
        hwm = hwm.max(ckpt_hwm(&ckpt));
        match push(&srv, &slash(&src), "", &Options { slab_mib: Some(1), ..quiet() }) {
            Err(e) if format!("{e:#}").contains("server busy") && std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100))
            }
            r => break (r.expect("push after the interrupted one"), hwm),
        }
    };
    assert!(s.ok(), "{:?}", s.failures);
    assert_eq!(s.files_transferred, 1);
    assert!(
        s.data_bytes <= size as u64 - hwm,
        "resume should skip the checkpointed prefix of {hwm} bytes, but {} of {size} bytes were sent",
        s.data_bytes
    );
    assert_same_tree(&src, &root);
    assert!(!has_partial_files(&root));

    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resumes_an_interrupted_pull() {
    let dir = scratch("resume-pull");
    let (root, back) = (dir.join("root"), dir.join("back"));
    let size = 128 * MIB + 123;
    let source = root.join("huge.bin");
    let destination = back.join("huge.bin");
    write_big(&source, 43, size);
    let opts = Options { slab_mib: Some(1), streams: Some(1), ..quiet() };
    let srv = TestServer::start(&root, |c| c.transfer.debug_abort_after_acks = Some(32));
    let err = pull(&srv, "huge.bin", &back.to_string_lossy(), &opts).expect_err("the first pull must abort");
    assert!(format!("{err:#}").contains("debug: aborting"), "{err:#}");
    assert!(!destination.exists());
    let hwm = ckpt_hwm(&ckpt_of(&destination, "huge.bin", &source));
    assert!(hwm > 0 && hwm < size as u64, "invalid client checkpoint offset {hwm}");
    drop(srv);

    let srv = TestServer::start(&root, |_| {});
    let sum = pull(&srv, "huge.bin", &back.to_string_lossy(), &opts).unwrap();
    assert!(sum.ok(), "{:?}", sum.failures);
    assert_eq!(sum.files_transferred, 1);
    assert_eq!(sum.data_bytes, size as u64 - hwm);
    assert_same_tree(&root, &back);
    assert!(!has_partial_files(&back));
    assert_eq!(std::fs::read_dir(&back).unwrap().count(), 1, "resume should also clean up the destination lock");
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn caller_sees_progress_through_shared_stats() {
    let dir = scratch("stats");
    let root = dir.join("root");
    let src = dir.join("src");
    write_big(&src.join("eight.bin"), 8, 8 * MIB);
    let srv = TestServer::start(&root, |_| {});
    let stats = Arc::new(Stats::default());
    let opts = Options { stats: Some(stats.clone()), ..quiet() };
    let s = push(&srv, &slash(&src), "", &opts).unwrap();
    assert_eq!(s.files_transferred, 1);
    assert_eq!(Stats::get(&stats.data_bytes), 8 * MIB as u64);
    assert_eq!(Stats::get(&stats.total_data_bytes), 8 * MIB as u64);
    assert_eq!(Stats::get(&stats.files_total), 1);
}

#[test]
fn push_reports_tcp_and_wire_bytes() {
    let dir = scratch("tcp-wire");
    let root = dir.join("root");
    let src = dir.join("src");
    write(&src.join("random.bin"), &random(32, 32 * MIB));
    let srv = TestServer::start(&root, |_| {});
    let stats = Arc::new(Stats::default());
    let opts = Options { stats: Some(stats.clone()), streams: Some(3), slab_mib: Some(2), ..quiet() };
    let s = push(&srv, &slash(&src), "", &opts).unwrap();
    assert_eq!(s.files_transferred, 1);
    let snap = stats.snapshot();
    assert!(snap.wire_bytes >= 32 * MIB as u64, "wire bytes {}", snap.wire_bytes);
    if cfg!(windows) {
        assert!(snap.net_known, "no TCP counters reported");
        assert!(snap.tcp_out >= 32 * MIB as u64, "tcp out {}", snap.tcp_out);
    }
    assert_eq!(snap.streams, 3);
    assert_eq!(snap.slab, 2 * MIB as u64);
}

#[test]
fn two_eight_stream_pushes_allow_concurrent_listings_and_probes() {
    let dir = scratch("eight-stream-concurrent");
    let src = dir.join("source.bin");
    let root = dir.join("root");
    write_big(&src, 51, 12 * MIB);
    for folder in ["first", "second"] {
        write(&root.join(folder).join("source.bin"), b"old content");
    }
    let srv = TestServer::start(&root, |_| {});
    let (ready, conflicts) = crossbeam_channel::bounded(2);
    let (release, start) = crossbeam_channel::bounded::<()>(0);
    let opts = Options {
        streams: Some(8),
        slab_mib: Some(1),
        on_conflict: OnConflict::Ask(Arc::new(move |files| {
            ready.send(()).map_err(|err| err.to_string())?;
            let _ = start.recv();
            Ok(vec![true; files.len()])
        })),
        ..quiet()
    };
    std::thread::scope(|scope| {
        let (srv, src, opts) = (&srv, &src, &opts);
        let transfers: Vec<_> = ["first", "second"]
            .into_iter()
            .map(|folder| scope.spawn(move || push(srv, &src.to_string_lossy(), folder, opts)))
            .collect();
        for _ in 0..2 {
            conflicts.recv_timeout(Duration::from_secs(10)).expect("both transfer sessions must be active");
        }
        let browsing: Vec<_> =
            (0..4).map(|_| scope.spawn(move || client::list(&srv.client_cfg(), "127.0.0.1", ""))).collect();
        drop(release);
        for _ in 0..8 {
            let _ = std::net::TcpStream::connect_timeout(&srv.addr, Duration::from_secs(3)).expect("port probe");
        }
        for thread in browsing {
            assert_eq!(thread.join().unwrap().unwrap().entries.len(), 2);
        }
        for thread in transfers {
            assert_eq!(thread.join().unwrap().unwrap().files_transferred, 1);
        }
    });
    let data = std::fs::read(&src).unwrap();
    for folder in ["first", "second"] {
        assert_eq!(std::fs::read(root.join(folder).join("source.bin")).unwrap(), data);
    }
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn caller_can_cancel_a_running_push() {
    let dir = scratch("cancel");
    let root = dir.join("root");
    let src = dir.join("src");
    write_big(&src.join("big.bin"), 9, 160 * MIB);
    let srv = TestServer::start(&root, |_| {});
    let ab = Abort::new();
    // Cancel once the receiver has a resume point on disk: blocks are applied out of order,
    // so "N bytes acknowledged" alone does not mean a contiguous prefix exists yet.
    let ckpt = ckpt_of(&root.join("big.bin"), "big.bin", &src.join("big.bin"));
    let watcher = {
        let ab = ab.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while !ckpt.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            ab.trigger("cancelled by the user");
        })
    };
    let opts = Options { abort: Some(ab), slab_mib: Some(1), ..quiet() };
    let err = push(&srv, &slash(&src), "", &opts).unwrap_err();
    watcher.join().unwrap();
    assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
    let s = push_when_free(&srv, &slash(&src), &quiet());
    // On a fast run the sender can have sent everything before the cancel lands; then the
    // server completes the file and there is nothing left to resume.
    if s.files_transferred == 1 {
        assert!(s.data_bytes < 160 * MIB as u64, "the second push started over instead of resuming");
    } else {
        assert_eq!(s.files_up_to_date, 1, "{s:?}");
    }
    assert_same_file(&src.join("big.bin"), &root.join("big.bin"));
}

#[test]
fn cancel_before_connect_fails_fast() {
    let dir = scratch("cancel-early");
    let root = dir.join("root");
    let src = dir.join("src");
    write(&src.join("a.txt"), b"hello");
    let srv = TestServer::start(&root, |_| {});
    let ab = Abort::new();
    ab.trigger("cancelled by the user");
    let t = std::time::Instant::now();
    let err = push(&srv, &slash(&src), "", &Options { abort: Some(ab), ..quiet() }).unwrap_err();
    assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
    assert!(t.elapsed() < Duration::from_secs(2));
    assert!(!root.join("a.txt").exists());
}

fn refused(e: &anyhow::Error) -> u8 {
    e.downcast_ref::<client::Refused>().unwrap_or_else(|| panic!("not a refusal: {e:#}")).status
}

#[test]
fn list_shows_direct_children() {
    let dir = scratch("list");
    let root = dir.join("root");
    write(&root.join("사진 2026").join("inside.jpg"), b"jpg");
    write(&root.join("b.bin"), &[7u8; 1234]);
    write(&root.join("A.txt"), b"");
    write(&root.join(".0123456789abcdef0123456789abcdef.tsft.part"), b"partial");
    let when = std::time::UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_700);
    std::fs::File::options().write(true).open(root.join("b.bin")).unwrap().set_modified(when).unwrap();
    let srv = TestServer::start(&root, |_| {});
    let cfg = srv.client_cfg();

    let l = client::list(&cfg, "127.0.0.1", "").unwrap();
    let names: Vec<&str> = l.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["사진 2026", "A.txt", "b.bin"]);
    assert!(l.entries[0].is_dir && !l.entries[1].is_dir);
    assert_eq!(l.entries[2].size, 1234);
    assert_eq!(l.entries[2].mtime_ns, 1_700_000_000_123_456_700);
    assert_eq!(l.total, 3);
    assert!(l.server.starts_with(tailpipe::proto::SERVER_ID_PREFIX), "{}", l.server);

    let l = client::list(&cfg, "127.0.0.1", "사진 2026").unwrap();
    assert_eq!(l.entries.len(), 1);
    assert_eq!(l.entries[0].name, "inside.jpg");
    assert_eq!(l.entries[0].size, 3);
}

#[test]
fn list_rejects_bad_paths() {
    use tailpipe::proto::status;
    let dir = scratch("list-bad");
    let root = dir.join("root");
    write(&root.join("b.bin"), b"x");
    let srv = TestServer::start(&root, |_| {});
    let cfg = srv.client_cfg();
    for (path, want) in [("nope", status::BAD_PATH), ("../x", status::BAD_PATH), ("b.bin", status::BAD_PATH)] {
        let e = client::list(&cfg, "127.0.0.1", path).unwrap_err();
        assert_eq!(refused(&e), want, "{path}: {e:#}");
    }
    let mut bad = cfg.clone();
    bad.psk = "ff".repeat(32);
    assert_eq!(refused(&client::list(&bad, "127.0.0.1", "").unwrap_err()), status::AUTH_FAILED);
    drop(srv);

    let srv = TestServer::start(&root, |c| {
        c.server.allow_push = false;
        c.server.allow_pull = false;
    });
    assert_eq!(refused(&client::list(&srv.client_cfg(), "127.0.0.1", "").unwrap_err()), status::DENIED);
}

#[test]
fn list_truncates_large_folders() {
    let dir = scratch("list-many");
    let root = dir.join("root");
    for i in 0..8 {
        write(&root.join(format!("f{i}.txt")), b"x");
    }
    let srv = TestServer::start(&root, |c| c.dev.list_limit = Some(5));
    let l = client::list(&srv.client_cfg(), "127.0.0.1", "").unwrap();
    assert_eq!(l.entries.len(), 5);
    assert_eq!(l.total, 8);
}

#[test]
fn list_does_not_take_a_session_slot() {
    let dir = scratch("list-slot");
    let (src, dst) = conflict_layout(&dir);
    let srv = TestServer::start(&dst, |c| c.server.max_sessions = 1);
    // A push that holds the only session slot while it waits for an answer.
    let (asked_tx, asked_rx) = crossbeam_channel::bounded::<()>(1);
    let (go_tx, go_rx) = crossbeam_channel::bounded::<()>(1);
    let resolver: Resolver = Arc::new(move |c: &[Conflict]| {
        asked_tx.send(()).unwrap();
        go_rx.recv().unwrap();
        Ok(vec![true; c.len()])
    });
    let pusher = {
        let (cfg, src) = (srv.client_cfg(), slash(&src));
        std::thread::spawn(move || {
            let opts = Options { on_conflict: OnConflict::Ask(resolver), ..quiet() };
            client::push(&cfg, &src, "127.0.0.1", "", &opts)
        })
    };
    asked_rx.recv_timeout(Duration::from_secs(20)).expect("the push asked");
    let busy = push(&srv, &slash(&src), "", &quiet()).unwrap_err();
    assert!(format!("{busy:#}").contains("server busy"), "{busy:#}");
    let l = client::list(&srv.client_cfg(), "127.0.0.1", "").unwrap();
    assert_eq!(l.entries.len(), 3);
    go_tx.send(()).unwrap();
    let s = pusher.join().unwrap().unwrap();
    assert_eq!(s.files_transferred, 3);
}

// ---- Ask before overwriting (§8a) ----

/// `src` and `dst` trees that differ in two files: `a.txt` and `b.txt` exist on both sides with
/// different content, `same.txt` is identical (content and mtime), `new.txt` only exists in `src`.
fn conflict_layout(dir: &Path) -> (PathBuf, PathBuf) {
    let (src, dst) = (dir.join("src"), dir.join("dst"));
    write(&dst.join("a.txt"), b"old-a");
    write(&dst.join("b.txt"), b"old-b");
    write(&src.join("a.txt"), b"new-a!");
    write(&src.join("b.txt"), b"new-b!");
    write(&src.join("new.txt"), b"brand new");
    let when = std::time::UNIX_EPOCH + Duration::from_secs(1_750_000_000);
    for p in [src.join("same.txt"), dst.join("same.txt")] {
        write(&p, b"same");
        std::fs::File::options().write(true).open(&p).unwrap().set_modified(when).unwrap();
    }
    (src, dst)
}

fn read_text(p: &Path) -> String {
    String::from_utf8(std::fs::read(p).unwrap()).unwrap()
}

#[test]
fn push_asks_and_applies_choices() {
    let dir = scratch("ask-push");
    let (src, dst) = conflict_layout(&dir);
    let srv = TestServer::start(&dst, |_| {});
    let seen: Arc<std::sync::Mutex<Vec<Conflict>>> = Default::default();
    let resolver: Resolver = {
        let seen = seen.clone();
        Arc::new(move |c: &[Conflict]| {
            seen.lock().unwrap().extend_from_slice(c);
            Ok(c.iter().map(|x| x.rel == "a.txt").collect())
        })
    };
    let opts = Options { on_conflict: OnConflict::Ask(resolver), ..quiet() };
    let s = push(&srv, &slash(&src), "", &opts).expect("push");
    let seen = seen.lock().unwrap();
    let rels: Vec<&str> = seen.iter().map(|c| c.rel.as_str()).collect();
    assert_eq!(rels, ["a.txt", "b.txt"]);
    assert_eq!((seen[0].src_size, seen[0].dst_size), (6, 5));
    assert_eq!(read_text(&dst.join("a.txt")), "new-a!");
    assert_eq!(read_text(&dst.join("b.txt")), "old-b");
    assert_eq!(read_text(&dst.join("new.txt")), "brand new");
    assert_eq!((s.files_transferred, s.files_skipped, s.files_up_to_date), (2, 1, 1), "{s:?}");
}

#[test]
fn pull_skip_keeps_local_files() {
    let dir = scratch("ask-pull");
    let (src, dst) = conflict_layout(&dir);
    let srv = TestServer::start(&src, |_| {});
    let opts = Options { on_conflict: OnConflict::Skip, ..quiet() };
    let s = pull(&srv, "", &dst.to_string_lossy(), &opts).expect("pull");
    assert_eq!(read_text(&dst.join("a.txt")), "old-a");
    assert_eq!(read_text(&dst.join("b.txt")), "old-b");
    assert_eq!(read_text(&dst.join("new.txt")), "brand new");
    assert_eq!((s.files_transferred, s.files_skipped, s.files_up_to_date), (1, 2, 1), "{s:?}");
}

#[test]
fn pull_asks_and_applies_choices() {
    let dir = scratch("ask-pull-some");
    let (src, dst) = conflict_layout(&dir);
    let srv = TestServer::start(&src, |_| {});
    let resolver: Resolver = Arc::new(|c: &[Conflict]| Ok(c.iter().map(|x| x.rel == "b.txt").collect()));
    let opts = Options { on_conflict: OnConflict::Ask(resolver), ..quiet() };
    pull(&srv, "", &dst.to_string_lossy(), &opts).expect("pull");
    assert_eq!(read_text(&dst.join("a.txt")), "old-a");
    assert_eq!(read_text(&dst.join("b.txt")), "new-b!");
}

#[test]
fn ask_cancel_ends_the_session_cleanly() {
    let dir = scratch("ask-cancel");
    let (src, dst) = conflict_layout(&dir);
    let srv = TestServer::start(&dst, |_| {});
    let resolver: Resolver = Arc::new(|_: &[Conflict]| Err(tailpipe::conflict::CANCELLED.to_string()));
    let opts = Options { on_conflict: OnConflict::Ask(resolver), ..quiet() };
    let e = push(&srv, &slash(&src), "", &opts).unwrap_err();
    assert!(format!("{e:#}").contains("cancelled"), "{e:#}");
    assert_eq!(read_text(&dst.join("a.txt")), "old-a");
    assert!(!dst.join("new.txt").exists());
    let s = push_when_free(&srv, &slash(&src), &Options { on_conflict: OnConflict::Overwrite, ..quiet() });
    assert_eq!(s.files_transferred, 3);
    assert_eq!(read_text(&dst.join("a.txt")), "new-a!");

    // The same on a pull: nothing local changes.
    let srv2 = TestServer::start(&src, |_| {});
    let back = dir.join("back");
    write(&back.join("a.txt"), b"mine");
    let resolver: Resolver = Arc::new(|_: &[Conflict]| Err(tailpipe::conflict::CANCELLED.to_string()));
    let e = pull(&srv2, "", &back.to_string_lossy(), &Options { on_conflict: OnConflict::Ask(resolver), ..quiet() })
        .unwrap_err();
    assert!(format!("{e:#}").contains("cancelled"), "{e:#}");
    assert_eq!(read_text(&back.join("a.txt")), "mine");
    assert!(!back.join("new.txt").exists());
}

#[test]
fn no_question_when_nothing_conflicts() {
    let dir = scratch("ask-none");
    let (src, _) = conflict_layout(&dir);
    let root = dir.join("empty");
    std::fs::create_dir_all(&root).unwrap();
    let srv = TestServer::start(&root, |_| {});
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let resolver: Resolver = {
        let calls = calls.clone();
        Arc::new(move |c: &[Conflict]| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![false; c.len()])
        })
    };
    let opts = Options { on_conflict: OnConflict::Ask(resolver), busy_retry: Some(Duration::from_secs(3)), ..quiet() };
    assert_eq!(push(&srv, &slash(&src), "", &opts).expect("first push").files_transferred, 4);
    assert_eq!(push(&srv, &slash(&src), "", &opts).expect("second push").files_up_to_date, 4);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn overwrite_policy_is_the_library_default() {
    let dir = scratch("ask-default");
    let (src, dst) = conflict_layout(&dir);
    let srv = TestServer::start(&dst, |_| {});
    push(&srv, &slash(&src), "", &quiet()).expect("push");
    assert_eq!(read_text(&dst.join("a.txt")), "new-a!");
    assert_eq!(read_text(&dst.join("b.txt")), "new-b!");
}

/// A measurement store holding `up`/`down` (1-stream and 4-stream rates) for the loopback host.
fn tuning_store(dir: &Path, up: (f64, f64), down: (f64, f64)) -> PathBuf {
    use tailpipe::bench::{DirResult, NetProfile, RunResult};
    use tailpipe::tune::{CpuProfile, Profile, Store};
    let run = |bps: f64| RunResult { bytes_per_sec: bps, rtt_ms: 1.0, retrans_pct: None };
    let d = |(one, four): (f64, f64)| DirResult { one: run(one), four: run(four) };
    let path = dir.join("tuning.json");
    let profile = Profile {
        measured_at: 1_780_000_000,
        version: "0.4.0".into(),
        net: NetProfile { up: d(up), down: d(down) },
        cpu: CpuProfile { cores: 8, zstd_mbps: vec![(1, 500.0), (3, 250.0), (6, 90.0), (9, 50.0)] },
    };
    Store::open(&path).put("127.0.0.1", &profile).unwrap();
    path
}

#[test]
fn auto_push_uses_the_stored_measurement() {
    let dir = scratch("auto-push");
    let (src, root, back) = (dir.join("src"), dir.join("root"), dir.join("back"));
    write(&src.join("notes.txt"), &text(7, 3 * MIB));
    write_big(&src.join("random.bin"), 8, 5 * MIB + 3);
    // Upload: 200 kB/s that does not scale (-> 2 streams, 1 MiB slabs). Download: 15 MB/s
    // with 1 stream, 30 MB/s with 4 (-> 4 streams, 8 MiB slabs).
    let store = tuning_store(&dir, (200e3, 210e3), (15e6, 30e6));
    let srv = TestServer::start(&root, |_| {});
    let stats = Arc::new(Stats::default());
    let opts = Options { stats: Some(stats.clone()), tuning_store: Some(store.clone()), ..quiet() };
    let s =
        client::push(&srv.client_cfg(), &slash(&src), "localhost", "", &opts).expect("auto push through a host name");
    assert!(s.ok(), "{:?}", s.failures);
    assert_same_tree(&src, &root);
    let snap = stats.snapshot();
    assert_eq!((snap.streams, snap.slab), (2, 1 << 20));
    // Adaptive zstd starts at the chosen level (9 for this CPU and link) and stays in 1..=9.
    assert!((1..=9).contains(&snap.zstd_level), "zstd level {}", snap.zstd_level);

    // A pull from the same host uses the download measurement and asks the server to adapt.
    let stats = Arc::new(Stats::default());
    let opts = Options {
        stats: Some(stats.clone()),
        tuning_store: Some(store),
        busy_retry: Some(Duration::from_secs(3)),
        ..quiet()
    };
    let s = pull(&srv, "", &back.to_string_lossy(), &opts).expect("auto pull");
    assert!(s.ok(), "{:?}", s.failures);
    assert_same_tree(&src, &back);
    let snap = stats.snapshot();
    assert_eq!((snap.streams, snap.slab), (4, 8 << 20));
}

#[test]
fn manual_mode_keeps_config_values() {
    let dir = scratch("manual-mode");
    let (src, root) = (dir.join("src"), dir.join("root"));
    write(&src.join("notes.txt"), &text(9, 3 * MIB));
    let store = tuning_store(&dir, (200e3, 210e3), (200e3, 210e3));
    let srv = TestServer::start(&root, |_| {});
    let mut cfg = srv.client_cfg();
    cfg.transfer.auto = false;
    cfg.transfer.slab_size_mib = 2;
    cfg.transfer.data_streams = 3;
    cfg.transfer.zstd_level = 4;
    let stats = Arc::new(Stats::default());
    let opts = Options { stats: Some(stats.clone()), tuning_store: Some(store), ..quiet() };
    let s = client::push(&cfg, &slash(&src), "127.0.0.1", "", &opts).expect("manual push");
    assert!(s.ok(), "{:?}", s.failures);
    assert_same_tree(&src, &root);
    let snap = stats.snapshot();
    assert_eq!((snap.streams, snap.slab, snap.zstd_level), (3, 2 << 20, 4));
}

#[test]
fn server_negotiates_a_slab_that_keeps_its_pool_within_budget() {
    let dir = scratch("auto-slab-budget");
    let (src, root) = (dir.join("src"), dir.join("root"));
    write_big(&src.join("data.bin"), 16, 15 * MIB);
    let srv = TestServer::start(&root, |c| c.transfer.memory_budget_mib = 64);
    let stats = Arc::new(Stats::default());
    let opts = Options {
        slab_mib: Some(16),
        stats: Some(stats.clone()),
        tuning_store: Some(dir.join("tuning.json")),
        ..quiet()
    };
    let s = push(&srv, &slash(&src), "", &opts).expect("push with a negotiated slab");
    assert!(s.ok(), "{:?}", s.failures);
    assert_eq!(stats.snapshot().slab, 7 << 20);
    assert_same_tree(&src, &root);
}

/// A TCP proxy in front of `upstream`: bytes towards the server are paced to `rate` bytes per
/// second per connection, everything else is forwarded as is. Its client-facing sockets have
/// a small receive buffer, so the sender's kernel really waits for the pacing (and the
/// sender's own send buffer holds the backlog, as on a slow link). Returns the proxy address.
#[cfg(any(windows, target_os = "linux"))]
fn throttling_proxy(upstream: std::net::SocketAddr, rate: u64) -> std::net::SocketAddr {
    use std::io::Write;
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::time::Instant;

    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    sock.set_recv_buffer_size(16 << 10).unwrap();
    sock.bind(&"127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap().into()).unwrap();
    sock.listen(16).unwrap();
    let listener: TcpListener = sock.into();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for down in listener.incoming() {
            let Ok(down) = down else { return };
            let _ = socket2::SockRef::from(&down).set_recv_buffer_size(16 << 10);
            let Ok(up) = TcpStream::connect(upstream) else { continue };
            let _ = (down.set_nodelay(true), up.set_nodelay(true));
            let (mut d_rd, mut d_wr) = (down.try_clone().unwrap(), down);
            let (mut u_rd, mut u_wr) = (up.try_clone().unwrap(), up);
            // Towards the server: paced.
            std::thread::spawn(move || {
                let start = Instant::now();
                let mut sent = 0u64;
                let mut buf = vec![0u8; 4096];
                loop {
                    let due = Duration::from_secs_f64(sent as f64 / rate as f64);
                    if let Some(wait) = due.checked_sub(start.elapsed()) {
                        std::thread::sleep(wait);
                    }
                    match d_rd.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if u_wr.write_all(&buf[..n]).is_err() {
                                break;
                            }
                            sent += n as u64;
                        }
                    }
                }
                let _ = u_wr.shutdown(Shutdown::Write);
                let _ = d_rd.shutdown(Shutdown::Read);
            });
            // Towards the client: as fast as it comes.
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut u_rd, &mut d_wr);
                let _ = d_wr.shutdown(Shutdown::Write);
            });
        }
    });
    addr
}

/// The tail of a slow push: the last block sits in the socket buffers for longer than the
/// stall timeout with no new application writes. The peer's acknowledgements still move, so
/// it is not a stall and nothing may be resent.
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn slow_tail_is_not_a_stall() {
    let dir = scratch("slow-tail");
    let (src, root) = (dir.join("src"), dir.join("root"));
    write(&src.join("random.bin"), &random(41, MIB));
    let srv = TestServer::start(&root, |_| {});
    let proxy = throttling_proxy(srv.addr, 128 << 10);
    let mut cfg = srv.client_cfg();
    cfg.port = proxy.port();
    cfg.transfer.auto = false;
    cfg.transfer.debug_stall_timeout_ms = Some(3000);
    let stats = Arc::new(Stats::default());
    let ab = Abort::new();
    // A resend loop never finishes: give up after 25 s so the test fails instead of hanging.
    let (done_tx, done_rx) = crossbeam_channel::bounded::<()>(1);
    let watchdog = {
        let ab = ab.clone();
        std::thread::spawn(move || {
            if done_rx.recv_timeout(Duration::from_secs(25)).is_err() {
                ab.trigger("watchdog: the slow push did not finish in 25 s");
            }
        })
    };
    let opts = Options { stats: Some(stats.clone()), abort: Some(ab), streams: Some(1), slab_mib: Some(1), ..quiet() };
    let r = client::push(&cfg, &slash(&src), "127.0.0.1", "", &opts);
    let _ = done_tx.send(());
    watchdog.join().unwrap();
    let s = r.expect("slow push");
    assert!(s.ok(), "{:?}", s.failures);
    assert_same_file(&src.join("random.bin"), &root.join("random.bin"));
    assert_eq!(Stats::get(&stats.retransmits), 0, "blocks were resent");
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The sender's last TCP sample is taken once everything is acknowledged, so the OS byte
/// counter covers every byte the application wrote (no tail still in the socket buffers).
#[cfg(windows)]
#[test]
fn final_tcp_sample_covers_all_written_bytes() {
    let dir = scratch("final-sample");
    let (src, root) = (dir.join("src"), dir.join("root"));
    write(&src.join("random.bin"), &random(43, 12 * MIB));
    let srv = TestServer::start(&root, |_| {});
    let proxy = throttling_proxy(srv.addr, 8 << 20);
    let mut cfg = srv.client_cfg();
    cfg.port = proxy.port();
    cfg.transfer.auto = false;
    let stats = Arc::new(Stats::default());
    let opts = Options { stats: Some(stats.clone()), streams: Some(2), slab_mib: Some(1), ..quiet() };
    let s = client::push(&cfg, &slash(&src), "127.0.0.1", "", &opts).expect("push");
    assert!(s.ok(), "{:?}", s.failures);
    let snap = stats.snapshot();
    assert!(snap.net_known, "no TCP counters reported");
    // Slack: the end-of-stream headers written right before the last sample.
    let slack = 4096;
    assert!(
        snap.tcp_out + slack >= snap.wire_bytes,
        "tcp out {} < wire bytes {} (data still draining at the last sample)",
        snap.tcp_out,
        snap.wire_bytes
    );
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}
