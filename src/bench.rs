//! Bandwidth measurement against a peer: `op::BENCH` (design: auto-tune §3).
//!
//! The client opens a BENCH session in one direction with N data streams, moves throwaway
//! bytes for a fixed time and reports the steady-state rate (the first 0.5 s excluded).

use anyhow::{Result, anyhow, bail, ensure};
use crossbeam_channel::select;
use serde::{Deserialize, Serialize};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::abort::Abort;
use crate::client::{self, Refused};
use crate::config::Config;
use crate::control::Control;
use crate::proto::{Hello, Msg, PROTO_VER, SESSION_FID, SessionTotals, file_status, op, status};
use crate::tcpinfo::{self, TcpInfo};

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

impl RunResult {
    pub(crate) fn valid_rate(&self) -> bool {
        self.bytes_per_sec.is_finite() && self.bytes_per_sec > 0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct NetProfile {
    pub up: DirResult,
    pub down: DirResult,
}

/// Why a peer refused a measurement. Kept typed (inside the `anyhow::Error`) so the window
/// can say it in Korean; `Display` is the English text the CLI prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchError {
    /// The peer has no free session slot (another transfer is running).
    Busy,
    /// The peer refused, e.g. nothing is shared; the server's message.
    Denied(String),
    /// The peer's Tailpipe is older than 0.4.0 and does not know `op::BENCH`; the server's message.
    Unsupported(String),
}

impl std::fmt::Display for BenchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BenchError::Busy => write!(f, "the peer is busy with another transfer"),
            BenchError::Denied(m) => write!(f, "{m}"),
            BenchError::Unsupported(m) => write!(f, "the peer's Tailpipe cannot measure (0.4.0 or newer needed): {m}"),
        }
    }
}

impl std::error::Error for BenchError {}

/// Time each run lasts on the client: 0.5 s warm-up + 1.5 s measured.
pub const RUN_TIME: Duration = Duration::from_millis(2000);
/// The warm-up that is not counted.
pub const WARMUP: Duration = Duration::from_millis(500);
/// The server ends a BENCH session after this long whatever the client does.
pub const SERVER_LIMIT: Duration = Duration::from_secs(10);

/// Size of the random buffer the client writes over and over (upload), and of each read.
const BUF: usize = 256 << 10;
/// How long closing the control connection may wait for the server.
const CLOSE_LINGER: Duration = Duration::from_secs(2);
/// After SESSION_FINISH, how long the server gets to close the data streams itself.
const FINISH_WAIT: Duration = Duration::from_secs(1);
/// A shorter interval is too sensitive to report timing or a late warm-up sample.
const MIN_SAMPLE_TIME: Duration = Duration::from_millis(250);

/// One BENCH session: `streams` data connections in `dir` for `time`.
pub fn run(cfg: &Config, host: &str, dir: Dir, streams: u8, time: Duration, ab: &Abort) -> Result<RunResult> {
    if ab.is_set() {
        return Err(ab.err());
    }
    run_at(cfg, host, client::peer_address(cfg, host)?, dir, streams, time, ab)
}

fn run_at(
    cfg: &Config,
    host: &str,
    addr: SocketAddr,
    dir: Dir,
    streams: u8,
    time: Duration,
    ab: &Abort,
) -> Result<RunResult> {
    ensure!((1..=8).contains(&streams), "a measurement uses 1 to 8 streams, not {streams}");
    ensure!(time < SERVER_LIMIT, "a measurement lasts less than {} s", SERVER_LIMIT.as_secs());
    ensure!(time - WARMUP.min(time / 2) >= MIN_SAMPLE_TIME, "the measurement interval is too short");
    if ab.is_set() {
        bail!("{}", ab.reason().unwrap_or_else(|| "cancelled by the user".into()));
    }
    // A session-local abort, so that ending this run does not set the caller's.
    let sab = Abort::new();
    std::thread::scope(|sc| {
        std::thread::Builder::new()
            .name("bench-cancel".into())
            .spawn_scoped(sc, || {
                select! {
                    recv(ab.rx()) -> _ => sab.trigger(ab.reason().unwrap_or_else(|| "cancelled by the user".into())),
                    recv(sab.rx()) -> _ => {}
                }
            })
            .expect("spawn bench thread");
        let res = session(cfg, host, addr, dir, streams, time, &sab);
        sab.trigger("measurement finished");
        res
    })
}

/// Upload 1 stream, upload 4 streams, download 1 stream, download 4 streams (about 9 s).
/// `progress` gets a step number 1..=4 before each run.
pub fn network(cfg: &Config, host: &str, ab: &Abort, progress: impl Fn(u32)) -> Result<NetProfile> {
    network_with_peer(cfg, host, ab, progress).map(|(profile, _)| profile)
}

/// Measure the four runs on the same permitted peer and return its authenticated address.
pub fn network_with_peer(cfg: &Config, host: &str, ab: &Abort, progress: impl Fn(u32)) -> Result<(NetProfile, IpAddr)> {
    if ab.is_set() {
        return Err(ab.err());
    }
    let addr = client::peer_address(cfg, host)?;
    let mut p = NetProfile::default();
    let steps: [(Dir, u8, &mut RunResult); 4] = [
        (Dir::Upload, 1, &mut p.up.one),
        (Dir::Upload, 4, &mut p.up.four),
        (Dir::Download, 1, &mut p.down.one),
        (Dir::Download, 4, &mut p.down.four),
    ];
    for (i, (dir, streams, out)) in steps.into_iter().enumerate() {
        progress(i as u32 + 1);
        *out = run_at(cfg, host, addr, dir, streams, RUN_TIME, ab)?;
    }
    log::info!(
        "measured {host}: up {:.1}/{:.1} MB/s, down {:.1}/{:.1} MB/s (1/4 streams), RTT {:.1} ms",
        p.up.one.bytes_per_sec / 1e6,
        p.up.four.bytes_per_sec / 1e6,
        p.down.one.bytes_per_sec / 1e6,
        p.down.four.bytes_per_sec / 1e6,
        p.up.one.rtt_ms,
    );
    Ok((p, addr.ip()))
}

/// The handshake's refusals, in words for a measurement.
fn explain(e: anyhow::Error) -> anyhow::Error {
    let Some(r) = e.downcast_ref::<Refused>() else { return e };
    match r.status {
        status::BUSY => anyhow::Error::new(BenchError::Busy),
        status::DENIED => anyhow::Error::new(BenchError::Denied(r.message.clone())),
        // A wrong key is not an old version: keep the usual refusal (the GUI recognises it).
        status::AUTH_FAILED => e,
        // A 0.3.x server answers the unknown op with INTERNAL "unknown operation 4".
        _ => anyhow::Error::new(BenchError::Unsupported(r.message.clone())),
    }
}

fn session(
    cfg: &Config,
    host: &str,
    addr: SocketAddr,
    dir: Dir,
    streams: u8,
    time: Duration,
    sab: &Abort,
) -> Result<RunResult> {
    let hello = Hello {
        proto_ver: PROTO_VER,
        slab_size: 1 << 20,
        streams,
        zstd_level: 1,
        client_flags: 0,
        op: op::BENCH,
        namespace: String::new(),
        path: dir.wire_name().into(),
    };
    let o = client::open(cfg, host, addr, hello, sab, None).map_err(explain)?;
    let res = measure(&o.ctrl, &o.dialer, o.ack.streams, dir, time, sab, host);
    if let Err(e) = &res {
        // Tell the server why, as a failed transfer does (`session::close`).
        let message = format!("{e:#}");
        let _ = o.ctrl.send(Msg::FileResult { file_id: SESSION_FID, status: file_status::IO_ERROR, message });
    }
    o.ctrl.close(CLOSE_LINGER);
    let (rate, infos) = res?;
    let rtt_ms = smallest_rtt_us(&infos).map_or(o.connect_time.as_secs_f64() * 1e3, |us| us as f64 / 1e3);
    let retrans_pct = if dir == Dir::Upload { retrans_pct(&infos) } else { None };
    Ok(RunResult { bytes_per_sec: rate, rtt_ms, retrans_pct })
}

/// Dial the data streams, move bytes for `time` and return the steady-state rate plus each
/// data connection's TCP statistics (taken just before the end).
fn measure(
    ctrl: &Control,
    dialer: &crate::conns::Dialer,
    streams: u8,
    dir: Dir,
    time: Duration,
    sab: &Abort,
    host: &str,
) -> Result<(f64, Vec<Option<TcpInfo>>)> {
    // Dial in parallel even when the peer predates starting its timer on the last bind.
    let socks: Vec<TcpStream> = std::thread::scope(|sc| {
        let workers = (0..streams)
            .map(|idx| {
                std::thread::Builder::new().name(format!("bench-dial-{idx}")).spawn_scoped(sc, move || {
                    dialer.dial(idx).inspect_err(|e| sab.trigger(format!("data stream {idx}: {e:#}")))
                })
            })
            .collect::<std::io::Result<Vec<_>>>()
            .inspect_err(|e| sab.trigger(format!("could not start a data dial: {e}")))?;
        let sockets = workers.into_iter().map(|w| w.join().expect("bench dial thread")).collect();
        if sab.is_set() { Err(sab.err()) } else { sockets }
    })?;
    let handles: Vec<TcpStream> = socks.iter().map(|s| s.try_clone()).collect::<std::io::Result<_>>()?;
    let received = AtomicU64::new(0);
    let mut payload = vec![0u8; BUF];
    getrandom::getrandom(&mut payload).map_err(|e| anyhow!("random bytes: {e}"))?;
    let warm = WARMUP.min(time / 2);
    // Set once the measurement is over: from then on a failing data stream is expected.
    let finishing = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let t0 = Instant::now();
        let mut workers = Vec::new();
        for (i, s) in socks.into_iter().enumerate() {
            let (received, payload, finishing) = (&received, &payload[..], &finishing);
            let w = std::thread::Builder::new().name(format!("bench-data-{i}")).spawn_scoped(sc, move || {
                let r = if dir == Dir::Upload { send_all(s, payload) } else { count_all(s, received) };
                if let Err(e) = r
                    && !sab.is_set()
                    && !finishing.load(Ordering::SeqCst)
                {
                    sab.trigger(format!("data stream {i}: {e}"));
                }
            });
            match w {
                Ok(w) => workers.push(w),
                Err(e) => sab.trigger(format!("data stream {i}: {e}")),
            }
        }
        let mut reports: Vec<(u32, u64)> = Vec::new();
        let mut at_warm: Option<(Instant, u64)> = None;
        let timed = (|| -> Result<(Instant, u64)> {
            loop {
                if sab.is_set() {
                    return Err(sab.err());
                }
                let now = Instant::now();
                if at_warm.is_none() && now >= t0 + warm {
                    at_warm = Some((now, received.load(Ordering::SeqCst)));
                }
                if now >= t0 + time {
                    return Ok((now, received.load(Ordering::SeqCst)));
                }
                let until = if at_warm.is_none() { t0 + warm } else { t0 + time };
                match ctrl.recv_timeout(until - now)? {
                    None => {}
                    Some(Msg::BenchReport { elapsed_ms, bytes }) => reports.push((elapsed_ms, bytes)),
                    Some(Msg::FileResult { file_id: SESSION_FID, message, .. }) => {
                        return Err(crate::session::peer_failed(&message));
                    }
                    Some(m) => bail!("unexpected {} from {host} during a measurement", m.type_name()),
                }
            }
        })();
        let infos: Vec<Option<TcpInfo>> = handles.iter().map(tcpinfo::query).collect();
        finishing.store(true, Ordering::SeqCst);
        if timed.is_ok() {
            // SESSION_FINISH, then let the server close the data streams, so that it ends on
            // the FINISH rather than on streams this side closed.
            let _ = ctrl.send(Msg::Finish(SessionTotals { files: 0, raw_bytes: 0, wire_bytes: 0 }));
            let deadline = Instant::now() + FINISH_WAIT;
            while !workers.iter().all(|w| w.is_finished()) && Instant::now() < deadline && !sab.is_set() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // Whatever happened, stop the data streams now (the scope waits for them).
        sab.shutdown_sockets();
        for h in &handles {
            crate::net::shutdown_now(h);
        }
        let end = timed?;
        let rate = match dir {
            Dir::Upload => upload_rate(&reports, warm.as_millis() as u32),
            Dir::Download => at_warm.and_then(|start| download_rate(start, end)),
        }
        .ok_or_else(|| anyhow!("{host} did not provide a valid {} measurement interval", dir.wire_name()))?;
        Ok((rate, infos))
    })
}

/// Upload: write `payload` until the socket is shut down.
fn send_all(mut s: TcpStream, payload: &[u8]) -> std::io::Result<()> {
    loop {
        s.write_all(payload)?;
    }
}

/// Download: count what arrives until the server stops.
fn count_all(mut s: TcpStream, received: &AtomicU64) -> std::io::Result<()> {
    let mut buf = vec![0u8; BUF];
    loop {
        match s.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                received.fetch_add(n as u64, Ordering::SeqCst);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Bytes per second between `warm_ms` and the last report, from the server's
/// `(elapsed_ms, bytes)` reports. The count at `warm_ms` is interpolated between the reports
/// around it (the session start counts as `(0, 0)`).
fn upload_rate(reports: &[(u32, u64)], warm_ms: u32) -> Option<f64> {
    let &(end_ms, end_bytes) = reports.last()?;
    let measured = Duration::from_millis(u64::from(end_ms.checked_sub(warm_ms)?));
    if measured < MIN_SAMPLE_TIME || reports.windows(2).any(|w| w[0].0 > w[1].0 || w[0].1 > w[1].1) {
        return None;
    }
    let mut before = (0u32, 0u64);
    let mut after = (end_ms, end_bytes);
    for &r in reports {
        if r.0 <= warm_ms {
            before = r;
        } else {
            after = r;
            break;
        }
    }
    let span = f64::from(after.0 - before.0);
    let frac = if span > 0.0 { f64::from(warm_ms - before.0) / span } else { 0.0 };
    let at_warm = before.1 as f64 + after.1.saturating_sub(before.1) as f64 * frac;
    let bytes = end_bytes as f64 - at_warm;
    (bytes > 0.0).then(|| bytes / measured.as_secs_f64())
}

fn download_rate(start: (Instant, u64), end: (Instant, u64)) -> Option<f64> {
    let elapsed = end.0.checked_duration_since(start.0)?;
    let bytes = end.1.checked_sub(start.1)?;
    (elapsed >= MIN_SAMPLE_TIME && bytes > 0).then(|| bytes as f64 / elapsed.as_secs_f64())
}

/// The smallest RTT the OS reports for any data connection (its minimum when known), in µs.
fn smallest_rtt_us(infos: &[Option<TcpInfo>]) -> Option<u32> {
    infos.iter().flatten().map(|i| if i.min_rtt_us > 0 { i.min_rtt_us } else { i.rtt_us }).filter(|&us| us > 0).min()
}

/// Retransmitted / sent bytes over all data connections, in percent. `None` unless the OS
/// reported every connection.
fn retrans_pct(infos: &[Option<TcpInfo>]) -> Option<f64> {
    let all: Option<Vec<&TcpInfo>> = infos.iter().map(Option::as_ref).collect();
    let all = all.filter(|v| !v.is_empty())?;
    let out: u64 = all.iter().map(|i| i.bytes_out).sum();
    let re: u64 = all.iter().map(|i| i.bytes_retrans).sum();
    (out > 0).then(|| re as f64 / out as f64 * 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_rate_interpolates_the_warmup_point() {
        // 1 MB every 250 ms = 4 MB/s.
        let reports: Vec<(u32, u64)> = (1..=6).map(|k| (k * 250, u64::from(k) * 1_000_000)).collect();
        let r = upload_rate(&reports, 500).unwrap();
        assert!((r - 4e6).abs() < 1.0, "{r}");
        // A warm-up point between two reports.
        let r = upload_rate(&reports, 600).unwrap();
        assert!((r - 4e6).abs() < 1.0, "{r}");
        // Before the first report the session start (0, 0) is the other end.
        let r = upload_rate(&[(400, 1_600_000), (1400, 5_600_000)], 100).unwrap();
        assert!((r - 4e6).abs() < 1.0, "{r}");
        assert_eq!(upload_rate(&[], 500), None);
        assert_eq!(upload_rate(&[(250, 10), (500, 20)], 500), None, "nothing after the warm-up");
        assert_eq!(upload_rate(&[(500, 20), (501, 21)], 500), None);
        assert_eq!(upload_rate(&[(500, 20), (1000, 20)], 500), None);
        assert_eq!(upload_rate(&[(500, 20), (750, 10), (1000, 40)], 500), None);
    }

    #[test]
    fn download_rate_requires_a_measured_interval_with_bytes() {
        let start = Instant::now();
        let end = start + Duration::from_millis(500);
        assert_eq!(download_rate((start, 200), (end, 300)), Some(200.0));
        assert_eq!(download_rate((end, 200), (end, 300)), None);
        assert_eq!(download_rate((start, 200), (end, 200)), None);
        assert_eq!(download_rate((start, 200), (end, 100)), None);
    }

    #[test]
    fn rtt_and_retransmissions_from_tcp_info() {
        let a = TcpInfo { rtt_us: 900, min_rtt_us: 700, bytes_out: 1000, bytes_retrans: 10, ..Default::default() };
        let b = TcpInfo { rtt_us: 500, min_rtt_us: 0, bytes_out: 3000, bytes_retrans: 30, ..Default::default() };
        assert_eq!(smallest_rtt_us(&[Some(a), Some(b)]), Some(500));
        assert_eq!(smallest_rtt_us(&[None, None]), None);
        assert_eq!(smallest_rtt_us(&[Some(TcpInfo::default())]), None, "0 means unknown");
        assert_eq!(retrans_pct(&[Some(a), Some(b)]), Some(1.0));
        assert_eq!(retrans_pct(&[Some(a), None]), None, "only when every stream reports");
        assert_eq!(retrans_pct(&[]), None);
    }

    #[test]
    fn refusals_are_explained() {
        let refused = |status, message: &str| -> anyhow::Error {
            Refused { host: "HOME-NAS".into(), status, message: message.into() }.into()
        };
        let old = explain(refused(status::INTERNAL, "unknown operation 4"));
        assert_eq!(
            format!("{old:#}"),
            "the peer's Tailpipe cannot measure (0.4.0 or newer needed): unknown operation 4"
        );
        assert_eq!(
            format!("{}", explain(refused(status::BUSY, "1 sessions already running"))),
            "the peer is busy with another transfer"
        );
        let denied = explain(refused(status::DENIED, "transfers are disabled on this server"));
        assert_eq!(format!("{denied}"), "transfers are disabled on this server");
        let typed = |e: &anyhow::Error| e.downcast_ref::<BenchError>().cloned();
        assert_eq!(typed(&old), Some(BenchError::Unsupported("unknown operation 4".into())));
        assert_eq!(typed(&explain(refused(status::BUSY, "x"))), Some(BenchError::Busy));
        assert_eq!(typed(&denied), Some(BenchError::Denied("transfers are disabled on this server".into())));
        let key = explain(refused(status::AUTH_FAILED, "wrong pre-shared key"));
        assert_eq!(key.downcast_ref::<Refused>().map(|r| r.status), Some(status::AUTH_FAILED));
        let other = explain(anyhow!("connect to 100.64.0.2:47800: timed out"));
        assert_eq!(format!("{other}"), "connect to 100.64.0.2:47800: timed out");
    }
}
