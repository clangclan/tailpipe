//! Real-time telemetry (spec §8.2): goodput, wire rate, compression ratio, bypass ratio,
//! pool saturation, printed every second.

use crossbeam_channel::{Sender, select};
use std::io::{IsTerminal, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::pool::SlabPool;

#[derive(Debug, Default)]
pub struct Stats {
    /// Raw (uncompressed) block bytes sent / applied, once per block (resends excluded).
    pub raw_bytes: AtomicU64,
    /// Payload bytes of those blocks (excluding frame headers), once per block.
    pub payload_bytes: AtomicU64,
    /// Bytes on the wire including frame headers and resends.
    pub wire_bytes: AtomicU64,
    pub blocks: AtomicU64,
    pub bypass_blocks: AtomicU64,
    pub retransmits: AtomicU64,
    /// File data bytes (progress).
    pub data_bytes: AtomicU64,
    pub total_data_bytes: AtomicU64,
    pub files_done: AtomicU64,
    pub files_total: AtomicU64,
    pub files_failed: AtomicU64,
    /// Folders that could not be listed or created (not counted in `files_failed`).
    pub dirs_failed: AtomicU64,
    /// OS TCP counters per data stream (index = stream number), see [`TcpTracker`].
    pub net: [NetSlot; MAX_STREAMS],
    /// Whether any data stream has reported OS TCP counters.
    pub net_known: AtomicBool,
    /// Session parameters for display: data streams, slab bytes, current zstd level
    /// (0 = not compressing here, e.g. the receiving side).
    pub streams: AtomicU64,
    pub slab: AtomicU64,
    pub zstd_level: AtomicU64,
}

/// Data streams per session (HELLO allows 1..=8).
pub const MAX_STREAMS: usize = 8;
/// How often a data stream asks the OS for its TCP counters.
pub const SAMPLE_EVERY: Duration = Duration::from_millis(250);

/// OS TCP counters of one data stream, cumulative across reconnects.
#[derive(Debug, Default)]
pub struct NetSlot {
    pub bytes_out: AtomicU64,
    pub bytes_in: AtomicU64,
    pub retrans: AtomicU64,
    /// Last smoothed RTT in microseconds (0 = unknown).
    pub rtt_us: AtomicU64,
    /// Smallest RTT seen in microseconds (0 = unknown).
    pub min_rtt_us: AtomicU64,
}

/// Keeps one data stream's [`NetSlot`] current. The thread that owns the socket calls
/// [`TcpTracker::sample`] after its socket I/O (the OS is asked at most every
/// [`SAMPLE_EVERY`] unless forced) and [`TcpTracker::reconnected`] when the socket is replaced.
pub struct TcpTracker {
    base: crate::tcpinfo::TcpInfo,
    last: crate::tcpinfo::TcpInfo,
    next: Instant,
}

impl Default for TcpTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl TcpTracker {
    pub fn new() -> Self {
        TcpTracker { base: Default::default(), last: Default::default(), next: Instant::now() }
    }

    pub fn sample(&mut self, s: &TcpStream, stats: &Stats, idx: u8, force: bool) {
        let now = Instant::now();
        if !force && now < self.next {
            return;
        }
        self.next = now + SAMPLE_EVERY;
        let Some(mut i) = crate::tcpinfo::query(s) else { return };
        if cfg!(windows) {
            // `TCP_INFO_v0.BytesRetrans` is 32-bit.
            i.bytes_retrans = extend_u32(self.last.bytes_retrans, i.bytes_retrans);
        }
        self.last = i;
        let slot = &stats.net[idx as usize % MAX_STREAMS];
        slot.bytes_out.store(self.base.bytes_out + i.bytes_out, Relaxed);
        slot.bytes_in.store(self.base.bytes_in + i.bytes_in, Relaxed);
        slot.retrans.store(self.base.bytes_retrans + i.bytes_retrans, Relaxed);
        slot.rtt_us.store(i.rtt_us as u64, Relaxed);
        let min = if i.min_rtt_us > 0 { i.min_rtt_us } else { i.rtt_us } as u64;
        if min > 0 {
            let cur = slot.min_rtt_us.load(Relaxed);
            if cur == 0 || min < cur {
                slot.min_rtt_us.store(min, Relaxed);
            }
        }
        stats.net_known.store(true, Relaxed);
    }

    /// The socket was replaced: keep what the old one counted.
    pub fn reconnected(&mut self) {
        self.base.bytes_out += self.last.bytes_out;
        self.base.bytes_in += self.last.bytes_in;
        self.base.bytes_retrans += self.last.bytes_retrans;
        self.last = Default::default();
        self.next = Instant::now();
    }
}

/// The 64-bit value of a 32-bit counter that reads `raw` now and was `prev` (already
/// extended) at the last sample: when `raw` is below `prev`'s low 32 bits, it wrapped.
#[cfg_attr(not(windows), allow(dead_code))]
fn extend_u32(prev: u64, raw: u64) -> u64 {
    let low = prev & 0xFFFF_FFFF;
    let high = prev - low;
    if raw < low { high + (1 << 32) + raw } else { high + raw }
}

/// A consistent-enough copy of a session's counters (each field read once).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Snapshot {
    pub data_bytes: u64,
    pub total_data_bytes: u64,
    pub raw_bytes: u64,
    pub payload_bytes: u64,
    pub wire_bytes: u64,
    pub retransmits: u64,
    pub files_done: u64,
    pub files_total: u64,
    pub net_known: bool,
    pub tcp_out: u64,
    pub tcp_in: u64,
    pub tcp_retrans: u64,
    /// Mean smoothed RTT of the streams that reported one (µs); 0 = unknown.
    pub rtt_us: u64,
    pub streams: u64,
    pub slab: u64,
    pub zstd_level: u64,
}

impl Snapshot {
    /// Bytes this side moved over the network: the OS TCP counter for the direction when
    /// known (`sending`: bytes out, else bytes in), otherwise the application's `wire_bytes`.
    pub fn net_bytes(&self, sending: bool) -> u64 {
        match (self.net_known, sending) {
            (true, true) => self.tcp_out,
            (true, false) => self.tcp_in,
            (false, _) => self.wire_bytes,
        }
    }
}

impl Stats {
    pub fn add(c: &AtomicU64, v: u64) {
        c.fetch_add(v, Relaxed);
    }
    pub fn get(c: &AtomicU64) -> u64 {
        c.load(Relaxed)
    }
    /// `(1 - payload/raw) * 100`.
    pub fn comp_ratio(&self) -> f64 {
        let raw = Self::get(&self.raw_bytes) as f64;
        if raw == 0.0 { 0.0 } else { (1.0 - Self::get(&self.payload_bytes) as f64 / raw).max(0.0) * 100.0 }
    }
    pub fn snapshot(&self) -> Snapshot {
        let g = Self::get;
        let (mut out, mut inn, mut re, mut rtt, mut n) = (0, 0, 0, 0, 0);
        for slot in &self.net {
            out += g(&slot.bytes_out);
            inn += g(&slot.bytes_in);
            re += g(&slot.retrans);
            let r = g(&slot.rtt_us);
            if r > 0 {
                rtt += r;
                n += 1;
            }
        }
        Snapshot {
            data_bytes: g(&self.data_bytes),
            total_data_bytes: g(&self.total_data_bytes),
            raw_bytes: g(&self.raw_bytes),
            payload_bytes: g(&self.payload_bytes),
            wire_bytes: g(&self.wire_bytes),
            retransmits: g(&self.retransmits),
            files_done: g(&self.files_done),
            files_total: g(&self.files_total),
            net_known: self.net_known.load(Relaxed),
            tcp_out: out,
            tcp_in: inn,
            tcp_retrans: re,
            rtt_us: rtt.checked_div(n).unwrap_or(0),
            streams: g(&self.streams),
            slab: g(&self.slab),
            zstd_level: g(&self.zstd_level),
        }
    }
    pub fn bypass_ratio(&self) -> f64 {
        let b = Self::get(&self.blocks) as f64;
        if b == 0.0 { 0.0 } else { Self::get(&self.bypass_blocks) as f64 / b * 100.0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ui {
    /// Status line on stderr every second.
    Console,
    /// Log line every 10 seconds (service).
    Log,
    Quiet,
}

pub struct Printer {
    stop: Option<Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl Printer {
    pub fn spawn(label: String, stats: Arc<Stats>, pool: Option<Arc<SlabPool>>, ui: Ui) -> Printer {
        if ui == Ui::Quiet {
            return Printer { stop: None, handle: None };
        }
        let (tx, rx) = crossbeam_channel::bounded::<()>(0);
        let interval = if ui == Ui::Console { Duration::from_secs(1) } else { Duration::from_secs(10) };
        let tty = std::io::stderr().is_terminal();
        let handle = std::thread::Builder::new()
            .name("telemetry".into())
            .spawn(move || {
                let start = Instant::now();
                let mut last_t = start;
                let mut last_raw = 0u64;
                let mut last_wire = 0u64;
                loop {
                    let stopped = select! {
                        recv(rx) -> _ => true,
                        default(interval) => false,
                    };
                    let now = Instant::now();
                    let dt = now.duration_since(last_t).as_secs_f64().max(1e-3);
                    let raw = Stats::get(&stats.raw_bytes);
                    let wire = Stats::get(&stats.wire_bytes);
                    let line = status_line(
                        &label,
                        &stats,
                        pool.as_deref(),
                        (raw - last_raw) as f64 / dt,
                        (wire - last_wire) as f64 / dt,
                        now - start,
                    );
                    last_t = now;
                    last_raw = raw;
                    last_wire = wire;
                    match ui {
                        Ui::Console if tty => {
                            let mut e = std::io::stderr().lock();
                            let _ = write!(e, "\r{line:<140}");
                            if stopped {
                                let _ = writeln!(e);
                            }
                            let _ = e.flush();
                        }
                        Ui::Console => {
                            if !stopped {
                                eprintln!("{line}");
                            }
                        }
                        _ => {
                            if !stopped {
                                log::info!("{line}");
                            }
                        }
                    }
                    if stopped {
                        break;
                    }
                }
            })
            .expect("spawn telemetry thread");
        Printer { stop: Some(tx), handle: Some(handle) }
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Printer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn status_line(
    label: &str,
    s: &Stats,
    pool: Option<&SlabPool>,
    raw_rate: f64,
    wire_rate: f64,
    elapsed: Duration,
) -> String {
    let data = Stats::get(&s.data_bytes);
    let total = Stats::get(&s.total_data_bytes);
    let pct = if total == 0 { 100.0 } else { data as f64 / total as f64 * 100.0 };
    let avg = data as f64 / elapsed.as_secs_f64().max(1e-3);
    let eta = if avg > 0.0 && total > data {
        fmt_duration(Duration::from_secs_f64((total - data) as f64 / avg))
    } else {
        "--:--".into()
    };
    format!(
        "[{label}] {pct:5.1}% {}/{} files | goodput {:7.1} MB/s | wire {:7.1} Mbps | comp {:4.1}% | bypass {:5.1}% | pool {:3.0}% | ETA {eta}",
        Stats::get(&s.files_done),
        Stats::get(&s.files_total),
        raw_rate / 1e6,
        wire_rate * 8.0 / 1e6,
        s.comp_ratio(),
        s.bypass_ratio(),
        pool.map(|p| p.saturation() * 100.0).unwrap_or(0.0),
    )
}

pub fn fmt_bytes(b: u64) -> String {
    const U: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.2} {}", U[i]) }
}

pub fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1536), "1.50 KiB");
        assert_eq!(fmt_duration(Duration::from_secs(3725)), "1:02:05");
        assert_eq!(fmt_duration(Duration::from_secs(65)), "01:05");
        let s = Stats::default();
        Stats::add(&s.raw_bytes, 100);
        Stats::add(&s.payload_bytes, 40);
        assert!((s.comp_ratio() - 60.0).abs() < 1e-9);
    }

    #[test]
    fn retrans_counter_wraps_at_32_bits() {
        const W: u64 = 1 << 32;
        // Normal growth.
        assert_eq!(extend_u32(0, 100), 100);
        assert_eq!(extend_u32(100, 5000), 5000);
        // The 32-bit counter wrapped: add 2^32.
        assert_eq!(extend_u32(W - 10, 20), W + 20);
        // Later samples stay in the upper range, and a second wrap adds again.
        assert_eq!(extend_u32(W + 20, 500), W + 500);
        assert_eq!(extend_u32(W + 0xFFFF_FF00, 3), 2 * W + 3);
        // Unchanged.
        assert_eq!(extend_u32(W + 20, 20), W + 20);
    }
}
