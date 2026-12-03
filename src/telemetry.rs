//! Real-time telemetry (spec §8.2): goodput, wire rate, compression ratio, bypass ratio,
//! pool saturation, printed every second.

use crossbeam_channel::{Sender, select};
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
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
}
