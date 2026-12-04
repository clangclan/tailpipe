//! Things shared by both ends of a transfer session: negotiated parameters, the result
//! summary, thread supervision and session teardown.

use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;

use crate::abort::Abort;
use crate::config::TransferConfig;
use crate::control::Control;
use crate::proto::{Msg, SESSION_FID, file_status};
use crate::telemetry::{Stats, Ui, fmt_bytes, fmt_duration};

/// Files at least this large get resume checkpoints.
pub const CKPT_MIN_SIZE: u64 = 16 << 20;
/// Checkpoint every time the contiguous written prefix grows by this much.
pub const CKPT_INTERVAL: u64 = 64 << 20;

/// Negotiated session parameters plus this machine's local tuning.
#[derive(Debug, Clone)]
pub struct Params {
    pub slab: usize,
    pub streams: u8,
    /// Level used when this side is the sender (the starting level when adaptive).
    pub zstd_level: i32,
    /// Adaptive zstd (design auto-tune §5) when this side is the sender: the highest level
    /// the controller may move to. `None` = the level stays fixed.
    pub adaptive_zstd: Option<u8>,
    pub t: TransferConfig,
    pub ui: Ui,
    /// Label for telemetry and log lines.
    pub label: String,
    /// Live counters of this session (shared with an embedding UI).
    pub stats: Arc<Stats>,
}

impl Params {
    /// Two mtimes closer than this are considered equal (1 µs covers NTFS's 100 ns ticks).
    pub fn mtime_tolerance_ns(&self) -> u64 {
        1_000 + self.t.mtime_tolerance_ms * 1_000_000
    }
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    /// Regular files listed in the manifest.
    pub files_total: u64,
    pub files_transferred: u64,
    /// Already up to date (same size and mtime).
    pub files_up_to_date: u64,
    /// Different file kept by choice (a conflict skipped by `--on-conflict skip` or the dialog).
    pub files_skipped: u64,
    pub files_failed: u64,
    pub dirs_created: u64,
    /// Folders that could not be listed or created (not counted as files).
    pub dirs_failed: u64,
    /// File content bytes moved in this session (excludes resumed prefixes).
    pub data_bytes: u64,
    /// Solid-block bytes before compression, once per block (resends excluded).
    pub raw_bytes: u64,
    /// Bytes on the data streams.
    pub wire_bytes: u64,
    pub retransmits: u64,
    pub elapsed: Duration,
    /// `(relative path, reason)`.
    pub failures: Vec<(String, String)>,
    pub warnings: Vec<String>,
}

impl Summary {
    pub fn ok(&self) -> bool {
        self.files_failed == 0 && self.dirs_failed == 0
    }

    pub fn lines(&self) -> Vec<String> {
        let secs = self.elapsed.as_secs_f64().max(1e-3);
        let mut first = format!(
            "{} files: {} transferred, {} up to date, {} skipped, {} failed; {} dirs created",
            self.files_total,
            self.files_transferred,
            self.files_up_to_date,
            self.files_skipped,
            self.files_failed,
            self.dirs_created
        );
        if self.dirs_failed > 0 {
            first += &format!(", {} dirs failed", self.dirs_failed);
        }
        let mut v = vec![first];
        if self.data_bytes > 0 || self.wire_bytes > 0 {
            let saved = if self.raw_bytes > 0 && self.wire_bytes < self.raw_bytes {
                (1.0 - self.wire_bytes as f64 / self.raw_bytes as f64) * 100.0
            } else {
                0.0
            };
            v.push(format!(
                "{} in {} ({:.1} MB/s goodput), {} on the wire ({saved:.1}% saved by compression), {} retransmitted blocks",
                fmt_bytes(self.data_bytes),
                fmt_duration(self.elapsed),
                self.data_bytes as f64 / secs / 1e6,
                fmt_bytes(self.wire_bytes),
                self.retransmits,
            ));
        }
        for (path, why) in self.failures.iter().take(50) {
            v.push(format!("  FAILED {path}: {why}"));
        }
        if self.failures.len() > 50 {
            v.push(format!("  ... and {} more failures", self.failures.len() - 50));
        }
        v
    }
}

/// Run a pipeline thread body; any error or panic aborts the whole session.
pub fn supervise(ab: &Abort, name: &str, f: impl FnOnce() -> Result<()>) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            if !ab.is_set() {
                log::debug!("{name}: {e:#}");
            }
            ab.trigger(format!("{name}: {e:#}"));
        }
        Err(p) => {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".into());
            ab.trigger(format!("{name} panicked: {msg}"));
        }
    }
}

/// Spawn a named, supervised thread inside a scope.
pub fn spawn_in<'scope, 'env>(
    s: &'scope std::thread::Scope<'scope, 'env>,
    ab: &'scope Abort,
    name: String,
    f: impl FnOnce() -> Result<()> + Send + 'scope,
) {
    std::thread::Builder::new()
        .name(name.clone())
        .spawn_scoped(s, move || supervise(ab, &name, f))
        .expect("spawn pipeline thread");
}

/// Close the control connection at the end of a session. On failure, tell the peer why
/// (a FILE_RESULT for [`SESSION_FID`]) before closing.
pub fn close(ctrl: Control, res: &Result<Summary>) {
    match res {
        Ok(_) => ctrl.close(Duration::from_secs(5)),
        Err(e) => {
            let _ = ctrl.send(Msg::FileResult {
                file_id: SESSION_FID,
                status: file_status::IO_ERROR,
                message: format!("{e:#}"),
            });
            ctrl.close(Duration::from_secs(2));
        }
    }
}

/// How [`peer_failed`] errors start (the GUI recognises them by it).
pub const PEER_FAILED: &str = "the other side ended the session: ";

/// Error for a FILE_RESULT that reports a fatal error of the peer.
pub fn peer_failed(message: &str) -> anyhow::Error {
    anyhow::anyhow!("{PEER_FAILED}{message}")
}
