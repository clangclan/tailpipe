//! Minimal logger: stderr and/or an append-only file, rotated to `<file>.old` past 10 MiB.

use log::{LevelFilter, Log, Metadata, Record};
use std::fs::{File, OpenOptions};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A log file larger than this is moved to `<file>.old` (at start and while running).
const MAX_LOG: u64 = 10 << 20;
const ROTATE_RETRY: Duration = Duration::from_secs(30);

struct Logger {
    level: LevelFilter,
    stderr: bool,
    tty: bool,
    file: Option<Mutex<LogFile>>,
}

/// The open log file and how big it is, so it can be rotated while running.
struct LogFile {
    path: PathBuf,
    /// `None` after a failed reopen; the next line tries again.
    file: Option<File>,
    len: u64,
    max: u64,
    retry_rotation: Option<Instant>,
}

fn old_path(p: &Path) -> PathBuf {
    p.with_extension("log.old")
}

fn open_append(p: &Path) -> std::io::Result<File> {
    OpenOptions::new().create(true).append(true).open(p)
}

impl LogFile {
    fn open(path: &Path, max: u64) -> std::io::Result<LogFile> {
        let retry_rotation = (std::fs::metadata(path).is_ok_and(|m| m.len() > max)
            && std::fs::rename(path, old_path(path)).is_err())
        .then(|| Instant::now() + ROTATE_RETRY);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let file = open_append(path)?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(LogFile { path: path.to_path_buf(), file: Some(file), len, max, retry_rotation })
    }

    fn write_line(&mut self, line: &str) {
        let n = line.len() as u64 + 1;
        if self.len > 0 && self.len + n > self.max && self.retry_rotation.is_none_or(|at| Instant::now() >= at) {
            // Close before the rename, then start a fresh file (same scheme as at start).
            if let Some(mut f) = self.file.take() {
                let _ = f.flush();
            }
            self.retry_rotation =
                std::fs::rename(&self.path, old_path(&self.path)).err().map(|_| Instant::now() + ROTATE_RETRY);
            self.len = 0;
        }
        if self.file.is_none() {
            self.file = open_append(&self.path).ok();
            self.len = self.file.as_ref().and_then(|f| f.metadata().ok()).map_or(0, |m| m.len());
        }
        if let Some(f) = &mut self.file
            && writeln!(f, "{line}").is_ok()
        {
            self.len += n;
        }
    }
}

impl Log for Logger {
    fn enabled(&self, m: &Metadata) -> bool {
        m.level() <= self.level && (m.target().starts_with("tailpipe") || m.level() <= log::Level::Warn)
    }

    fn log(&self, r: &Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let line = format!("{ts} {:<5} {}", r.level(), r.args());
        if self.stderr {
            let mut e = std::io::stderr().lock();
            // Overwrite a telemetry status line that may be on screen.
            let _ = if self.tty { writeln!(e, "\r{line:<140}") } else { writeln!(e, "{line}") };
        }
        if let Some(f) = &self.file {
            f.lock().unwrap_or_else(|e| e.into_inner()).write_line(&line);
        }
    }

    fn flush(&self) {
        if let Some(f) = &self.file
            && let Some(file) = &mut f.lock().unwrap_or_else(|e| e.into_inner()).file
        {
            let _ = file.flush();
        }
    }
}

/// Install the global logger. A log file larger than 10 MiB is rotated to `<file>.old`,
/// at start and whenever it grows past that while running.
pub fn init(level: LevelFilter, stderr: bool, file: Option<&Path>) -> anyhow::Result<()> {
    let file = match file {
        Some(p) => Some(Mutex::new(LogFile::open(p, MAX_LOG)?)),
        None => None,
    };
    let logger = Logger { level, stderr, tty: std::io::stderr().is_terminal(), file };
    log::set_boxed_logger(Box::new(logger)).map_err(|e| anyhow::anyhow!("{e}"))?;
    log::set_max_level(level);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_rotation_keeps_writing_and_retries_after_backoff() {
        let dir = std::env::temp_dir().join(format!("tailpipe-logbackoff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tailpipe.log");
        let archive = old_path(&path);
        std::fs::create_dir(&archive).unwrap();
        let mut log = LogFile::open(&path, 5).unwrap();
        log.write_line("one");
        log.write_line("two");
        let retry = log.retry_rotation.unwrap();
        std::fs::remove_dir(&archive).unwrap();
        log.write_line("three");
        assert_eq!(log.retry_rotation, Some(retry));
        assert!(!archive.exists());
        log.retry_rotation = Some(Instant::now());
        log.write_line("four");
        drop(log);
        assert_eq!(std::fs::read_to_string(archive).unwrap(), "one\ntwo\nthree\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotates_while_running() {
        let dir = std::env::temp_dir().join(format!("tailpipe-logrot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("tailpipe.log");
        let logger = Logger {
            level: LevelFilter::Info,
            stderr: false,
            tty: false,
            file: Some(Mutex::new(LogFile::open(&path, 4096).unwrap())),
        };
        std::thread::scope(|s| {
            for t in 0..4 {
                let logger = &logger;
                s.spawn(move || {
                    for i in 0..200 {
                        let args = format_args!("thread {t} line {i:04} padding padding padding");
                        let rec = Record::builder().level(log::Level::Info).target("tailpipe::test").args(args).build();
                        logger.log(&rec);
                    }
                });
            }
        });
        logger.flush();
        let cur = std::fs::metadata(&path).unwrap().len();
        let old = std::fs::metadata(old_path(&path)).unwrap().len();
        assert!(cur <= 4096, "current log is {cur} bytes");
        assert!(old > 0 && old <= 4096, "old log is {old} bytes");
        // Every line is whole: rotation never splits one.
        for p in [&path, &old_path(&path)] {
            let text = std::fs::read_to_string(p).unwrap();
            assert!(text.lines().all(|l| l.ends_with("padding padding padding")), "{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
