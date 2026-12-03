//! Transfer integrity: unreadable folders, sources that change while queued, two writers of
//! one destination, and honest summary counts.

mod common;
use common::*;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};
use std::time::Duration;

use tailpipe::client::{self, Options};
use tailpipe::receiver::has_partial_files;
use tailpipe::sender::test_hook::{self, Stage};
use tailpipe::session::Summary;
use tailpipe::telemetry::Ui;

fn quiet() -> Options {
    Options { ui: Some(Ui::Quiet), ..Default::default() }
}

fn slash(p: &Path) -> String {
    format!("{}{}", p.display(), std::path::MAIN_SEPARATOR)
}

fn push(srv: &TestServer, src: &str, dst: &str, opts: &Options) -> anyhow::Result<Summary> {
    client::push(&srv.client_cfg(), src, "127.0.0.1", dst, opts)
}

fn pull(srv: &TestServer, remote: &str, dst: &Path, opts: &Options) -> anyhow::Result<Summary> {
    client::pull(&srv.client_cfg(), "127.0.0.1", remote, &dst.to_string_lossy(), opts)
}

/// Denies the current user listing a folder until dropped.
struct Locked {
    dir: PathBuf,
    #[cfg(windows)]
    user: String,
    #[cfg(unix)]
    permissions: std::fs::Permissions,
}

impl Locked {
    #[cfg(windows)]
    fn new(dir: &Path) -> Locked {
        let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
            (Ok(d), Ok(u)) => format!("{d}\\{u}"),
            (_, u) => u.expect("USERNAME"),
        };
        let l = Locked { dir: dir.to_path_buf(), user };
        let ok = std::process::Command::new("icacls")
            .arg(&l.dir)
            .args(["/deny", &format!("{}:(RX)", l.user)])
            .output()
            .expect("run icacls")
            .status
            .success();
        assert!(ok, "icacls /deny failed");
        assert!(std::fs::read_dir(&l.dir).is_err(), "the folder should not be listable now");
        l
    }
    #[cfg(unix)]
    fn new(dir: &Path) -> Locked {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::metadata(dir).unwrap().permissions();
        let lock = Locked { dir: dir.to_owned(), permissions };
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(std::fs::read_dir(dir).is_err());
        lock
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        #[cfg(windows)]
        let _ = std::process::Command::new("icacls").arg(&self.dir).args(["/remove:d", &self.user]).output();
        #[cfg(unix)]
        std::fs::set_permissions(&self.dir, self.permissions.clone()).unwrap();
    }
}

fn permissions_can_deny_listing() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid takes no arguments and has no preconditions.
        (unsafe { libc::geteuid() }) != 0
    }
    #[cfg(windows)]
    {
        true
    }
}

/// `top/a.txt`, `top/locked/secret.txt`, `top/open/b.txt` below `base`.
fn locked_tree(base: &Path) -> PathBuf {
    let top = base.join("top");
    write(&top.join("a.txt"), b"aaa");
    write(&top.join("locked").join("secret.txt"), b"secret");
    write(&top.join("open").join("b.txt"), b"bbb");
    top
}

fn assert_folder_failure(s: &Summary) {
    assert!(!s.ok(), "an unreadable folder must fail the transfer: {s:?}");
    assert_eq!((s.files_failed, s.dirs_failed), (0, 1), "{s:?}");
    assert_eq!(s.files_transferred, 2, "{s:?}");
    assert_eq!(s.failures.len(), 1, "{s:?}");
    let (path, why) = &s.failures[0];
    assert_eq!(path, "top/locked");
    assert!(why.contains("cannot list folder"), "{why}");
    let first = &s.lines()[0];
    assert!(first.contains("1 dirs failed") && first.contains("0 failed"), "{first}");
}

#[test]
fn unreadable_folder_fails_a_push() {
    if !permissions_can_deny_listing() {
        return;
    }
    let dir = scratch("int-lock-push");
    let top = locked_tree(&dir.join("src"));
    let root = dir.join("root");
    let srv = TestServer::start(&root, |_| {});
    let s = {
        let _lock = Locked::new(&top.join("locked"));
        push(&srv, &top.to_string_lossy(), "", &quiet()).expect("push")
    };
    assert_folder_failure(&s);
    assert!(root.join("top/a.txt").is_file() && root.join("top/open/b.txt").is_file());
    assert!(!root.join("top/locked").exists(), "the unreadable folder is not created empty");
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unreadable_folder_fails_a_pull() {
    if !permissions_can_deny_listing() {
        return;
    }
    let dir = scratch("int-lock-pull");
    let root = dir.join("root");
    let top = locked_tree(&root);
    let back = dir.join("back");
    let srv = TestServer::start(&root, |_| {});
    let s = {
        let _lock = Locked::new(&top.join("locked"));
        pull(&srv, "top", &back, &quiet()).expect("pull")
    };
    assert_folder_failure(&s);
    assert!(back.join("top/a.txt").is_file() && back.join("top/open/b.txt").is_file());
    assert!(!back.join("top/locked").exists());
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unreadable_source_root_is_an_error() {
    if !permissions_can_deny_listing() {
        return;
    }
    let dir = scratch("int-lock-root");
    let top = locked_tree(&dir.join("src"));
    let srv = TestServer::start(&dir.join("root"), |_| {});
    let e = {
        let _lock = Locked::new(&top);
        push(&srv, &slash(&top), "", &quiet()).unwrap_err()
    };
    assert!(format!("{e:#}").contains("cannot"), "{e:#}");
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Source files the hook rewrites, by name: before they are opened, and after they were
/// opened and checked (so only the end-of-read check can notice).
const CHANGED_BEFORE_OPEN: &str = "x3-before-open.txt";
const CHANGED_WHILE_READ: &str = "x3-while-read.txt";

fn install_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        test_hook::set(Some(Arc::new(|p: &Path, stage: Stage| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            // Change each file once: a second transfer sends the new content.
            if ![CHANGED_BEFORE_OPEN, CHANGED_WHILE_READ].contains(&name) || std::fs::read(p).unwrap() != b"FIRST!" {
                return;
            }
            match (name, stage) {
                (CHANGED_BEFORE_OPEN, Stage::BeforeOpen) => std::fs::write(p, b"SECOND-COMPLETE").unwrap(),
                (CHANGED_WHILE_READ, Stage::Opened) => {
                    // Same size, other content, newer mtime.
                    let f = std::fs::File::options().write(true).open(p).unwrap();
                    std::io::Write::write_all(&mut &f, b"SECOND").unwrap();
                    f.set_modified(std::time::SystemTime::now() + Duration::from_secs(5)).unwrap();
                }
                _ => {}
            }
        })));
    });
}

#[test]
fn source_changed_after_the_manifest_never_commits() {
    install_hook();
    let dir = scratch("int-changed");
    let (src, root) = (dir.join("src"), dir.join("root"));
    write(&src.join(CHANGED_BEFORE_OPEN), b"FIRST!");
    write(&src.join(CHANGED_WHILE_READ), b"FIRST!");
    write(&src.join("steady.txt"), b"steady");
    let srv = TestServer::start(&root, |_| {});
    let s = push(&srv, &slash(&src), "", &quiet()).expect("push");
    assert!(!s.ok());
    assert_eq!((s.files_transferred, s.files_failed), (1, 2), "{s:?}");
    for (path, why) in &s.failures {
        assert!([CHANGED_BEFORE_OPEN, CHANGED_WHILE_READ].contains(&path.as_str()), "{path}");
        assert!(why.contains("changed during transfer"), "{path}: {why}");
    }
    assert!(!root.join(CHANGED_BEFORE_OPEN).exists(), "a changed file must not commit truncated");
    assert!(!root.join(CHANGED_WHILE_READ).exists());
    assert_eq!(std::fs::read(root.join("steady.txt")).unwrap(), b"steady");
    assert!(!has_partial_files(&root), "the receiver discards the part");

    // Sent again, the new content arrives whole.
    let s = push(&srv, &slash(&src), "", &quiet()).expect("second push");
    assert!(s.ok(), "{:?}", s.failures);
    assert_eq!(std::fs::read(root.join(CHANGED_BEFORE_OPEN)).unwrap(), b"SECOND-COMPLETE");
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn two_devices_pull_the_same_name_into_one_folder() {
    let dir = scratch("int-same-name");
    let (r1, r2, dst) = (dir.join("nas1"), dir.join("nas2"), dir.join("dst"));
    let size = 48 * MIB;
    write_big(&r1.join("same.bin"), 1, size);
    write_big(&r2.join("same.bin"), 2, size);
    std::fs::create_dir_all(&dst).unwrap();
    let (s1, s2) = (TestServer::start(&r1, |_| {}), TestServer::start(&r2, |_| {}));
    let gate = std::sync::Barrier::new(2);
    let opts = || Options { slab_mib: Some(1), ..quiet() };
    let (a, b) = std::thread::scope(|sc| {
        let a = sc.spawn(|| {
            gate.wait();
            pull(&s1, "same.bin", &dst, &opts())
        });
        let b = sc.spawn(|| {
            gate.wait();
            pull(&s2, "same.bin", &dst, &opts())
        });
        (a.join().unwrap().expect("pull 1"), b.join().unwrap().expect("pull 2"))
    });
    assert!(a.ok() || b.ok(), "one of the two must land: {a:?} / {b:?}");
    for s in [&a, &b] {
        for (_, why) in &s.failures {
            assert!(
                why.contains("another transfer is writing this file")
                    || why.contains("the destination changed after the transfer was planned"),
                "{why}"
            );
        }
    }
    let got = std::fs::read(dst.join("same.bin")).unwrap();
    let ok1 = got == std::fs::read(r1.join("same.bin")).unwrap();
    let ok2 = got == std::fs::read(r2.join("same.bin")).unwrap();
    assert!(ok1 || ok2, "the destination must be one whole source, not a mix");
    assert!(!has_partial_files(&dst));
    drop((s1, s2));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn download_waiting_for_a_conflict_preserves_a_file_another_job_created() {
    use tailpipe::conflict::OnConflict;

    let dir = scratch("int-stale-answer");
    let (a, b, dst) = (dir.join("a"), dir.join("b"), dir.join("local"));
    write(&a.join("same.txt"), b"first result");
    write(&b.join("same.txt"), b"second result");
    write(&b.join("question.txt"), b"incoming");
    write(&dst.join("question.txt"), b"keep this one");
    let (first, second) = (TestServer::start(&a, |_| {}), TestServer::start(&b, |_| {}));
    let (asked, pending) = crossbeam_channel::bounded(1);
    let (answer, answered) = crossbeam_channel::bounded(1);
    let options = Options {
        on_conflict: OnConflict::Ask(Arc::new(move |files| {
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].rel, "question.txt");
            asked.send(()).unwrap();
            answered.recv_timeout(Duration::from_secs(10)).map_err(|e| e.to_string())?;
            Ok(vec![false])
        })),
        ..quiet()
    };
    std::thread::scope(|s| {
        let delayed = s.spawn(|| pull(&second, "", &dst, &options).unwrap());
        pending.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(pull(&first, "same.txt", &dst, &quiet()).unwrap().ok());
        answer.send(()).unwrap();
        let summary = delayed.join().unwrap();
        assert_eq!(summary.files_failed, 1, "{summary:?}");
        assert_eq!(summary.failures[0].0, "same.txt");
        assert!(summary.failures[0].1.contains("destination changed"));
    });
    assert_eq!(std::fs::read(dst.join("same.txt")).unwrap(), b"first result");
    assert_eq!(std::fs::read(dst.join("question.txt")).unwrap(), b"keep this one");
    drop((first, second));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn resent_blocks_do_not_inflate_raw_bytes() {
    let dir = scratch("int-raw");
    let src = dir.join("src");
    write_big(&src.join("eight.bin"), 8, 8 * MIB);
    let clean = TestServer::start(&dir.join("clean"), |_| {});
    let flaky = TestServer::start(&dir.join("flaky"), |c| c.transfer.debug_drop_stream_after = Some(2));
    let opts = Options { slab_mib: Some(1), streams: Some(2), ..quiet() };
    let base = push(&clean, &slash(&src), "", &opts).expect("clean push");
    let drop_opts = Options { debug_drop_stream_after: Some(2), slab_mib: Some(1), streams: Some(2), ..quiet() };
    let s = push(&flaky, &slash(&src), "", &drop_opts).expect("push with a dropped stream");
    assert!(s.ok(), "{:?}", s.failures);
    assert_eq!(s.raw_bytes, base.raw_bytes, "push: resent blocks counted again ({} retransmits)", s.retransmits);
    let back = pull(&clean, "eight.bin", &dir.join("back1"), &opts).expect("clean pull");
    let s = pull(&flaky, "eight.bin", &dir.join("back2"), &opts).expect("pull with a dropped stream");
    assert!(s.ok(), "{:?}", s.failures);
    assert_eq!(s.raw_bytes, back.raw_bytes, "pull: resent blocks counted again");
    drop((clean, flaky));
    let _ = std::fs::remove_dir_all(&dir);
}
