//! `update::check` and `update::download` against a tiny local HTTP/1.1 server.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use tailpipe::update::{self, FileEntry, MANIFEST, Manifest, SIGNATURE, Source};

#[derive(Clone)]
enum Reply {
    Body(Vec<u8>),
    /// 302 to this path on the same server.
    Redirect(String),
    /// Claims `claimed` bytes in Content-Length, sends `body`, then closes.
    Short {
        body: Vec<u8>,
        claimed: usize,
    },
}

struct Server {
    port: u16,
    routes: Arc<Mutex<HashMap<String, Reply>>>,
    /// (path, user agent) of every request.
    log: Arc<Mutex<Vec<(String, String)>>>,
}

impl Server {
    fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let routes: Arc<Mutex<HashMap<String, Reply>>> = Arc::default();
        let log: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let (r, l) = (routes.clone(), log.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (r, l) = (r.clone(), l.clone());
                std::thread::spawn(move || {
                    let _ = serve(stream, port, &r, &l);
                });
            }
        });
        Server { port, routes, log }
    }

    fn source(&self, key: &ed25519_dalek::SigningKey) -> Source {
        Source { base: format!("http://127.0.0.1:{}/releases", self.port), key: key.verifying_key().to_bytes() }
    }

    fn set(&self, path: &str, reply: Reply) {
        self.routes.lock().unwrap().insert(path.into(), reply);
    }

    /// Publishes a release signed by `key` and points `/latest/` at it with a 302.
    fn release(&self, key: &ed25519_dalek::SigningKey, version: &str, files: &[(&str, Vec<u8>)]) -> Manifest {
        let m = Manifest {
            version: version.into(),
            files: files
                .iter()
                .map(|(name, bytes)| FileEntry {
                    name: (*name).into(),
                    size: bytes.len() as u64,
                    sha256: hex::encode(Sha256::digest(bytes)),
                })
                .collect(),
        };
        let dir = format!("/releases/download/v{version}");
        for (name, bytes) in files {
            self.set(&format!("{dir}/{name}"), Reply::Body(bytes.clone()));
        }
        let bytes = m.to_bytes();
        self.set(&format!("{dir}/{SIGNATURE}"), Reply::Body(update::sign(key, &bytes).into_bytes()));
        self.set(&format!("{dir}/{MANIFEST}"), Reply::Body(bytes));
        self.set(&format!("/releases/latest/download/{MANIFEST}"), Reply::Redirect(format!("{dir}/{MANIFEST}")));
        m
    }
}

fn serve(
    stream: TcpStream,
    port: u16,
    routes: &Mutex<HashMap<String, Reply>>,
    log: &Mutex<Vec<(String, String)>>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut agent = String::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h == "\r\n" {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("user-agent")
        {
            agent = v.trim().to_string();
        }
    }
    log.lock().unwrap().push((path.clone(), agent));
    let reply = routes.lock().unwrap().get(&path).cloned();
    let mut out = stream;
    match reply {
        None => {
            out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        }
        Some(Reply::Redirect(to)) => {
            write!(
                out,
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}{to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
        }
        Some(Reply::Body(body)) => {
            write!(out, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
            out.write_all(&body)?;
        }
        Some(Reply::Short { body, claimed }) => {
            write!(out, "HTTP/1.1 200 OK\r\nContent-Length: {claimed}\r\nConnection: close\r\n\r\n")?;
            out.write_all(&body)?;
        }
    }
    out.flush()?;
    out.shutdown(std::net::Shutdown::Both)
}

fn key(seed: u8) -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let d = std::env::temp_dir().join(format!("tailpipe-update-http-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn exes() -> Vec<(&'static str, Vec<u8>)> {
    let gui: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let cli: Vec<u8> = (0..70_000u32).map(|i| (i % 13) as u8).collect();
    vec![("tailpipe.exe", gui), ("tailpipe-cli.exe", cli)]
}

fn fetch(src: &Source, m: &Manifest, dir: &Path, cancel: &AtomicBool) -> (anyhow::Result<PathBuf>, Vec<(u64, u64)>) {
    let mut seen = Vec::new();
    let r = update::download(src, m, dir, cancel, &mut |done, total| seen.push((done, total)));
    (r, seen)
}

#[test]
fn check_finds_newer_signed_release() {
    let s = Server::start();
    let k = key(1);
    let m = s.release(&k, "9.9.9", &exes());
    let found = update::check(&s.source(&k), "0.2.1").unwrap().expect("newer release");
    assert_eq!(found, m);
    let log = s.log.lock().unwrap().clone();
    let paths: Vec<&str> = log.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/releases/latest/download/tailpipe-update.json",
            "/releases/download/v9.9.9/tailpipe-update.json",
            "/releases/download/v9.9.9/tailpipe-update.json.sig",
        ]
    );
    let ua = format!("tailpipe/{}", env!("CARGO_PKG_VERSION"));
    assert!(log.iter().all(|(_, a)| *a == ua), "{log:?}");
}

#[test]
fn check_none_when_same_or_older() {
    let s = Server::start();
    let k = key(1);
    s.release(&k, "0.2.1", &exes());
    assert_eq!(update::check(&s.source(&k), "0.2.1").unwrap(), None);
    assert_eq!(update::check(&s.source(&k), "v0.3.0").unwrap(), None);
    assert!(update::check(&s.source(&k), "0.2.0").unwrap().is_some());
}

#[test]
fn check_errors_on_bad_signature() {
    let s = Server::start();
    s.release(&key(2), "9.9.9", &exes());
    assert!(update::check(&s.source(&key(1)), "0.2.1").is_err());

    // A missing signature (404) is an error too.
    let s = Server::start();
    s.release(&key(1), "9.9.9", &exes());
    s.routes.lock().unwrap().remove(&format!("/releases/download/v9.9.9/{SIGNATURE}"));
    assert!(update::check(&s.source(&key(1)), "0.2.1").is_err());

    // A path in the version is refused before any URL is built from it.
    let s = Server::start();
    let bytes = br#"{"version":"../../x","files":[]}"#.to_vec();
    s.set(&format!("/releases/latest/download/{MANIFEST}"), Reply::Body(bytes));
    assert!(update::check(&s.source(&key(1)), "0.2.1").is_err());
    assert_eq!(s.log.lock().unwrap().len(), 1);
}

#[test]
fn download_writes_verified_files() {
    let s = Server::start();
    let k = key(1);
    let files = exes();
    let m = s.release(&k, "9.9.9", &files);
    let dir = temp_dir("ok").join("9.9.9");
    let (r, seen) = fetch(&s.source(&k), &m, &dir, &AtomicBool::new(false));
    assert_eq!(r.unwrap(), dir.join("tailpipe.exe"));
    for (name, bytes) in &files {
        assert_eq!(&std::fs::read(dir.join(name)).unwrap(), bytes);
    }
    let mut names: Vec<_> =
        std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["tailpipe-cli.exe", MANIFEST, SIGNATURE, "tailpipe.exe"]);
    let bytes = std::fs::read(dir.join(MANIFEST)).unwrap();
    let signature = std::fs::read_to_string(dir.join(SIGNATURE)).unwrap();
    assert_eq!(update::verify(&k.verifying_key().to_bytes(), &bytes, &signature).unwrap(), m);
    let total: u64 = files.iter().map(|(_, b)| b.len() as u64).sum();
    assert_eq!(seen.last(), Some(&(total, total)));
    assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0));
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn download_preserves_an_existing_directory() {
    let s = Server::start();
    let k = key(1);
    let m = s.release(&k, "9.9.9", &exes());
    let root = temp_dir("existing");
    let dir = root.join("9.9.9");
    std::fs::create_dir(&dir).unwrap();
    let part = dir.join("tailpipe.exe.part");
    std::fs::write(&part, b"another download").unwrap();
    assert!(fetch(&s.source(&k), &m, &dir, &AtomicBool::new(false)).0.is_err());
    assert_eq!(std::fs::read(part).unwrap(), b"another download");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn download_refuses_wrong_hash_and_removes_dir() {
    let s = Server::start();
    let k = key(1);
    let files = exes();
    let m = s.release(&k, "9.9.9", &files);
    let mut evil = files[0].1.clone();
    evil[1000] ^= 0xff;
    s.set("/releases/download/v9.9.9/tailpipe.exe", Reply::Body(evil));
    let dir = temp_dir("hash").join("9.9.9");
    let (r, _) = fetch(&s.source(&k), &m, &dir, &AtomicBool::new(false));
    assert!(format!("{:#}", r.unwrap_err()).contains("SHA-256"));
    assert!(!dir.exists());

    // Longer than the manifest size: refused once past it.
    let mut long = files[0].1.clone();
    long.push(0);
    s.set("/releases/download/v9.9.9/tailpipe.exe", Reply::Body(long));
    let (r, _) = fetch(&s.source(&k), &m, &dir, &AtomicBool::new(false));
    assert!(format!("{:#}", r.unwrap_err()).contains("larger"));
    assert!(!dir.exists());
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn download_refuses_short_body() {
    let s = Server::start();
    let k = key(1);
    let files = exes();
    let m = s.release(&k, "9.9.9", &files);
    let full = &files[0].1;
    // Content-Length is right but the connection drops early.
    s.set(
        "/releases/download/v9.9.9/tailpipe.exe",
        Reply::Short { body: full[..full.len() / 2].to_vec(), claimed: full.len() },
    );
    let dir = temp_dir("short").join("9.9.9");
    let (r, _) = fetch(&s.source(&k), &m, &dir, &AtomicBool::new(false));
    assert!(r.is_err());
    assert!(!dir.exists());

    // A complete response that is simply shorter than the manifest says.
    s.set("/releases/download/v9.9.9/tailpipe.exe", Reply::Body(full[..full.len() - 1].to_vec()));
    let (r, _) = fetch(&s.source(&k), &m, &dir, &AtomicBool::new(false));
    assert!(format!("{:#}", r.unwrap_err()).contains("ended after"));
    assert!(!dir.exists());
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn download_stops_on_cancel() {
    let s = Server::start();
    let k = key(1);
    let m = s.release(&k, "9.9.9", &exes());
    let dir = temp_dir("cancel").join("9.9.9");
    let cancel = AtomicBool::new(false);
    let mut last = (0, 0);
    let r = update::download(&s.source(&k), &m, &dir, &cancel, &mut |done, total| {
        last = (done, total);
        if done > 0 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert!(format!("{:#}", r.unwrap_err()).contains("cancelled"));
    assert!(last.0 > 0 && last.0 < last.1, "{last:?}");
    assert!(!dir.exists());
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}
