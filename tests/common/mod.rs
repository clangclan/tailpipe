//! Helpers shared by the integration tests: a real server on 127.0.0.1 and scratch files.
#![allow(dead_code, clippy::field_reassign_with_default)]

use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::thread::JoinHandle;

use tailpipe::config::Config;
use tailpipe::server::Server;
use tailpipe::telemetry::Ui;

pub const PSK: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
pub const MIB: usize = 1 << 20;

pub fn init_log() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = tailpipe::logger::init(log::LevelFilter::Info, true, None);
    });
}

/// A fresh scratch folder for one test.
pub fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tailpipe-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub struct TestServer {
    pub addr: SocketAddr,
    stop: Option<crossbeam_channel::Sender<()>>,
    thread: Option<JoinHandle<anyhow::Result<()>>>,
}

impl TestServer {
    pub fn start(root: &Path, tweak: impl FnOnce(&mut Config)) -> TestServer {
        init_log();
        let mut cfg = Config::default();
        cfg.psk = PSK.into();
        cfg.port = 0;
        cfg.server.root = root.to_string_lossy().into_owned();
        cfg.server.bind = vec!["127.0.0.1".into()];
        cfg.dev.allow_loopback = true;
        tweak(&mut cfg);
        let srv = Server::bind(cfg, Ui::Quiet).expect("bind server");
        let addr = srv.local_addrs()[0];
        let (tx, rx) = crossbeam_channel::bounded(1);
        let thread = std::thread::spawn(move || srv.run(rx));
        TestServer { addr, stop: Some(tx), thread: Some(thread) }
    }

    pub fn client_cfg(&self) -> Config {
        let mut cfg = Config::default();
        cfg.psk = PSK.into();
        cfg.port = self.addr.port();
        cfg.dev.allow_loopback = true;
        cfg
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.thread.take() {
            t.join().expect("server thread").expect("server result");
        }
    }
}

pub fn xorshift_fill(seed: u64, buf: &mut [u8]) {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    for c in buf.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        c.copy_from_slice(&x.to_le_bytes()[..c.len()]);
    }
}

pub fn write(path: &Path, data: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

/// Write `size` bytes of pseudo-random data without holding it all in memory.
pub fn write_big(path: &Path, seed: u64, size: usize) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut buf = vec![0u8; 4 * MIB];
    let mut left = size;
    let mut i = 0;
    while left > 0 {
        let n = left.min(buf.len());
        xorshift_fill(seed + i, &mut buf[..n]);
        f.write_all(&buf[..n]).unwrap();
        left -= n;
        i += 1;
    }
    f.flush().unwrap();
}

/// The resume checkpoint the receiver keeps at `dst` (manifest path `rel`) while it receives
/// `src` (part and checkpoint names depend on the source file's size and mtime).
pub fn ckpt_of(dst: &Path, rel: &str, src: &Path) -> PathBuf {
    let md = std::fs::metadata(src).unwrap();
    tailpipe::pathutil::ckpt_path(dst, rel, md.len(), tailpipe::fsio::mtime_ns(&md))
}

/// Denies the current user listing a folder until dropped.
pub struct Locked {
    dir: PathBuf,
    #[cfg(windows)]
    user: String,
    #[cfg(unix)]
    permissions: std::fs::Permissions,
}

impl Locked {
    #[cfg(windows)]
    pub fn new(dir: &Path) -> Locked {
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
    pub fn new(dir: &Path) -> Locked {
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

pub fn permissions_can_deny_listing() -> bool {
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
