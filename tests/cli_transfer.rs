//! Exercise command-line status codes against a real loopback server.
mod common;

use common::{TestServer, scratch, write};
use std::path::Path;
use std::process::{Command, Output};

fn cli(config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tailpipe-cli")).arg("--config").arg(config).args(args).output().expect("run CLI")
}

#[test]
fn binary_preserves_user_files_and_reports_transfer_outcomes() {
    let dir = scratch("cli-outcomes");
    let share = dir.join("share");
    let server = TestServer::start(&share, |_| {});
    let config = dir.join("client.toml");
    write(&config, toml::to_string(&server.client_cfg()).unwrap().as_bytes());
    let name = ".notes.tsft.ckpt.manual.txt";
    let source = dir.join("source").join(name);
    write(&source, b"ordinary user data");
    let src = source.to_str().unwrap();
    let sent = cli(&config, &["push", src, "127.0.0.1:", "--quiet"]);
    assert_eq!(sent.status.code(), Some(0), "{}", String::from_utf8_lossy(&sent.stderr));
    let back = dir.join("back");
    let received = cli(&config, &["pull", &format!("127.0.0.1:{name}"), back.to_str().unwrap(), "--quiet"]);
    assert!(received.status.success(), "{}", String::from_utf8_lossy(&received.stderr));
    assert_eq!(std::fs::read(back.join(name)).unwrap(), b"ordinary user data");
    // A directory in the place of the destination file is a per-file failure.
    std::fs::create_dir_all(share.join("conflict").join(name)).unwrap();
    let partial = cli(&config, &["push", src, "127.0.0.1:conflict", "--quiet"]);
    assert_eq!(partial.status.code(), Some(2), "{}", String::from_utf8_lossy(&partial.stderr));
    let invalid = cli(&config, &["push", src, "missing-host-separator"]);
    assert_eq!(invalid.status.code(), Some(1));
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn sigint_shuts_down_the_console_server_successfully() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use tailpipe::config::Config;

    let dir = scratch("cli-sigint");
    let mut cfg = Config { psk: common::PSK.into(), port: 0, ..Default::default() };
    cfg.server.root = dir.to_str().unwrap().into();
    cfg.server.bind = vec!["127.0.0.1".into()];
    cfg.dev.allow_loopback = true;
    let config = dir.join("serve.toml");
    write(&config, toml::to_string(&cfg).unwrap().as_bytes());
    let mut child = Command::new(env!("CARGO_BIN_EXE_tailpipe-cli"))
        .arg("--config")
        .arg(config)
        .arg("serve")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("listening on") {
                let _ = tx.send(());
            }
        }
    });
    let ready = rx.recv_timeout(Duration::from_secs(10)).is_ok();
    if ready {
        // SAFETY: this is the live child process we just started.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if !ready || Instant::now() >= deadline {
            let _ = child.kill();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    reader.join().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(ready && status.success(), "console server exited with {status}");
}
