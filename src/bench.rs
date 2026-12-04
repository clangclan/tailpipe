//! Bandwidth measurement against a peer: `op::BENCH` (design: auto-tune §3).
//!
//! The client opens a BENCH session in one direction with N data streams, moves throwaway
//! bytes for a fixed time and reports the steady-state rate (the first 0.5 s excluded).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::abort::Abort;
use crate::config::Config;

/// Seen from the client: upload = client -> server, download = server -> client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Upload,
    Download,
}

impl Dir {
    /// The `HELLO.path` value for this direction.
    pub fn wire_name(self) -> &'static str {
        match self {
            Dir::Upload => "upload",
            Dir::Download => "download",
        }
    }
}

/// One timed run.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct RunResult {
    /// Steady-state rate in bytes per second, measured where the bytes arrive.
    pub bytes_per_sec: f64,
    /// Smallest RTT seen on the data connections (ms); the control connect time when unknown.
    pub rtt_ms: f64,
    /// Retransmitted / sent bytes in percent, when the client was the sender and the OS reports it.
    pub retrans_pct: Option<f64>,
}

/// Both stream counts in one direction.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct DirResult {
    pub one: RunResult,
    pub four: RunResult,
}

impl DirResult {
    /// R4 / R1 (1.0 when R1 is zero).
    pub fn scaling(&self) -> f64 {
        if self.one.bytes_per_sec > 0.0 { self.four.bytes_per_sec / self.one.bytes_per_sec } else { 1.0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct NetProfile {
    pub up: DirResult,
    pub down: DirResult,
}

/// Time each run lasts on the client: 0.5 s warm-up + 1.5 s measured.
pub const RUN_TIME: Duration = Duration::from_millis(2000);
/// The warm-up that is not counted.
pub const WARMUP: Duration = Duration::from_millis(500);
/// The server ends a BENCH session after this long whatever the client does.
pub const SERVER_LIMIT: Duration = Duration::from_secs(10);

/// One BENCH session: `streams` data connections in `dir` for `time`.
pub fn run(cfg: &Config, host: &str, dir: Dir, streams: u8, time: Duration, ab: &Abort) -> Result<RunResult> {
    let _ = (cfg, host, dir, streams, time, ab);
    anyhow::bail!("bench::run is not implemented yet") // plan Task 2
}

/// Upload 1 stream, upload 4 streams, download 1 stream, download 4 streams (about 9 s).
/// `progress` gets a step number 1..=4 before each run.
pub fn network(cfg: &Config, host: &str, ab: &Abort, progress: impl Fn(u32)) -> Result<NetProfile> {
    let _ = (cfg, host, ab, progress);
    anyhow::bail!("bench::network is not implemented yet") // plan Task 2
}
