//! The 전송 현황 window's record: one sample a second of every live transfer added together,
//! kept for five minutes (auto-tune spec §7). It is fed every frame and keeps counting while
//! the window is closed.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::telemetry::Snapshot;

/// Samples kept: five minutes at one a second.
pub const CAPACITY: usize = 300;
/// Time between samples.
pub const STEP: Duration = Duration::from_secs(1);

/// Rates over one second, in bytes per second (`rtt_ms`: the largest RTT of the jobs).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sample {
    /// What went over the network (OS TCP counters when known, else the application's bytes).
    pub net_bps: f64,
    /// File data moved (실질).
    pub data_bps: f64,
    /// Blocks before compression.
    pub raw_bps: f64,
    /// The same blocks as sent (after compression).
    pub payload_bps: f64,
    pub tcp_retrans_bps: f64,
    pub tcp_out_bps: f64,
    pub rtt_ms: f64,
}

impl Sample {
    fn add(&mut self, o: &Sample) {
        self.net_bps += o.net_bps;
        self.data_bps += o.data_bps;
        self.raw_bps += o.raw_bps;
        self.payload_bps += o.payload_bps;
        self.tcp_retrans_bps += o.tcp_retrans_bps;
        self.tcp_out_bps += o.tcp_out_bps;
        self.rtt_ms = self.rtt_ms.max(o.rtt_ms);
    }

    fn scaled(mut self, k: f64) -> Sample {
        self.net_bps *= k;
        self.data_bps *= k;
        self.raw_bps *= k;
        self.payload_bps *= k;
        self.tcp_retrans_bps *= k;
        self.tcp_out_bps *= k;
        self
    }

    /// Rates between two readings of one job, `dt` seconds apart. A counter that went back
    /// (a stream reconnected) counts as zero.
    fn between(prev: &Snapshot, cur: &Snapshot, sending: bool, dt: f64) -> Sample {
        let d = |a: u64, b: u64| b.saturating_sub(a) as f64 / dt;
        // When the OS counters appear mid-job, the two kinds of count do not line up: use the
        // application's bytes for that second.
        let net = if prev.net_known == cur.net_known {
            d(prev.net_bytes(sending), cur.net_bytes(sending))
        } else {
            d(prev.wire_bytes, cur.wire_bytes)
        };
        Sample {
            net_bps: net,
            data_bps: d(prev.data_bytes, cur.data_bytes),
            raw_bps: d(prev.raw_bytes, cur.raw_bytes),
            payload_bps: d(prev.payload_bytes, cur.payload_bytes),
            tcp_retrans_bps: d(prev.tcp_retrans, cur.tcp_retrans),
            tcp_out_bps: d(prev.tcp_out, cur.tcp_out),
            rtt_ms: cur.rtt_us as f64 / 1000.0,
        }
    }
}

#[derive(Default)]
pub struct History {
    samples: VecDeque<Sample>,
    /// Each live job's last reading.
    last: HashMap<u64, Snapshot>,
    /// Each live job's rates over the last second.
    rates: HashMap<u64, Sample>,
    at: Option<Instant>,
}

impl History {
    pub fn new() -> History {
        History::default()
    }

    /// True if [`History::update`] would take a sample at `now` (or start the clock).
    pub fn due(&self, now: Instant) -> bool {
        self.at.is_none_or(|at| now.saturating_duration_since(at) >= STEP)
    }

    pub(super) fn start_clock(&mut self, now: Instant) {
        self.at.get_or_insert(now);
    }

    /// Take a sample if a second has passed since the last one. `live` is every job that is
    /// connecting or running: `(id, this side sends, its counters)`. A job seen for the first
    /// time counts from zero; a job no longer listed is dropped.
    pub fn update(&mut self, now: Instant, live: &[(u64, bool, Snapshot)]) {
        let Some(at) = self.at else {
            // The first call only starts the clock.
            self.at = Some(now);
            self.last = live.iter().map(|(id, _, s)| (*id, *s)).collect();
            return;
        };
        let dt = now.saturating_duration_since(at);
        if dt < STEP {
            return;
        }
        let secs = dt.as_secs_f64();
        let mut total = Sample::default();
        let mut rates = HashMap::with_capacity(live.len());
        let mut last = HashMap::with_capacity(live.len());
        for (id, sending, cur) in live {
            let prev = self.last.get(id).copied().unwrap_or_default();
            let r = Sample::between(&prev, cur, *sending, secs);
            total.add(&r);
            rates.insert(*id, r);
            last.insert(*id, *cur);
        }
        self.last = last;
        self.rates = rates;
        // A long gap (no frames while idle) fills the missing seconds with the average rate.
        let n = ((secs / STEP.as_secs_f64()) as usize).clamp(1, CAPACITY);
        for _ in 0..n {
            self.push(total);
        }
        self.at = Some(now);
    }

    /// Add one sample directly (pictures and tests).
    pub fn push(&mut self, s: Sample) {
        if self.samples.len() == CAPACITY {
            self.samples.pop_front();
        }
        self.samples.push_back(s);
    }

    /// Oldest first.
    pub fn samples(&self) -> &VecDeque<Sample> {
        &self.samples
    }

    /// The samples with each one the mean of itself and up to `n - 1` before it (for drawing).
    pub fn smoothed(&self, n: usize) -> Vec<Sample> {
        let n = n.max(1);
        let v: Vec<Sample> = self.samples.iter().copied().collect();
        (0..v.len())
            .map(|i| {
                let from = (i + 1).saturating_sub(n);
                let w = &v[from..=i];
                let mut s = Sample::default();
                for x in w {
                    s.add(x);
                }
                let rtt = s.rtt_ms;
                let mut m = s.scaled(1.0 / w.len() as f64);
                m.rtt_ms = rtt;
                m
            })
            .collect()
    }

    /// The sums of the last `n` samples (for ratios over a window); RTT is the latest.
    pub fn recent_sum(&self, n: usize) -> Sample {
        let mut s = Sample::default();
        for x in self.samples.iter().rev().take(n) {
            s.add(x);
        }
        s.rtt_ms = self.samples.back().map_or(0.0, |x| x.rtt_ms);
        s
    }

    /// `id`'s rates over the last second, if it is live.
    pub fn job_rate(&self, id: u64) -> Option<Sample> {
        self.rates.get(&id).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(net: u64, data: u64) -> Snapshot {
        Snapshot { wire_bytes: net, data_bytes: data, raw_bytes: data, payload_bytes: data / 2, ..Default::default() }
    }

    #[test]
    fn sums_deltas_per_second_and_drops_vanished_jobs() {
        let t0 = Instant::now();
        let mut h = History::new();
        h.update(t0, &[(1, true, snap(1_000, 900)), (2, false, snap(5_000, 4_000))]);
        assert!(h.samples().is_empty(), "the first call starts the clock");
        h.update(t0 + Duration::from_millis(500), &[(1, true, snap(1_500, 1_000))]);
        assert!(h.samples().is_empty(), "less than a second: no sample");
        assert!(!h.due(t0 + Duration::from_millis(500)) && h.due(t0 + STEP));

        h.update(t0 + STEP, &[(1, true, snap(3_000, 2_900)), (2, false, snap(6_000, 4_500))]);
        let s = h.samples()[0];
        assert_eq!(s.net_bps, 2_000.0 + 1_000.0);
        assert_eq!(s.data_bps, 2_000.0 + 500.0);
        assert_eq!(s.raw_bps, 2_500.0);
        assert_eq!(h.job_rate(2).unwrap().net_bps, 1_000.0);

        // Job 2 is gone; job 3 is new and counts from zero.
        h.update(t0 + 2 * STEP, &[(1, true, snap(4_000, 3_900)), (3, true, snap(700, 600))]);
        let s = h.samples()[1];
        assert_eq!(s.net_bps, 1_000.0 + 700.0);
        assert_eq!(h.job_rate(2), None);

        // Nothing live: zero.
        h.update(t0 + 3 * STEP, &[]);
        assert_eq!(h.samples()[2], Sample::default());
        assert_eq!(h.samples().len(), 3);
    }

    #[test]
    fn reconnect_never_goes_negative() {
        let t0 = Instant::now();
        let mut h = History::new();
        let known = |out: u64, re: u64| Snapshot {
            net_known: true,
            tcp_out: out,
            tcp_retrans: re,
            wire_bytes: out,
            rtt_us: 31_000,
            ..Default::default()
        };
        h.update(t0, &[(1, true, known(10_000, 300))]);
        h.update(t0 + STEP, &[(1, true, known(4_000, 100))]);
        let s = h.samples()[0];
        assert_eq!((s.net_bps, s.tcp_out_bps, s.tcp_retrans_bps), (0.0, 0.0, 0.0));
        assert_eq!(s.rtt_ms, 31.0);
        h.update(t0 + 2 * STEP, &[(1, true, known(5_000, 100))]);
        assert_eq!(h.samples()[1].net_bps, 1_000.0);

        // The OS counters appearing mid-job do not count as a jump.
        let mut h = History::new();
        h.update(t0, &[(1, true, snap(1_000_000, 0))]);
        let mut cur = known(5_000, 0);
        cur.wire_bytes = 1_002_000;
        h.update(t0 + STEP, &[(1, true, cur)]);
        assert_eq!(h.samples()[0].net_bps, 2_000.0);
    }

    #[test]
    fn keeps_300_samples() {
        let t0 = Instant::now();
        let mut h = History::new();
        h.update(t0, &[]);
        for i in 1..=400u64 {
            h.update(t0 + STEP * i as u32, &[(1, true, snap(i * 10, i))]);
        }
        assert_eq!(h.samples().len(), CAPACITY);
        assert_eq!(h.samples().back().unwrap().net_bps, 10.0);
        // A long gap fills the missing seconds, never past five minutes.
        h.update(t0 + STEP * 2000, &[]);
        assert_eq!(h.samples().len(), CAPACITY);
        assert!(h.samples().iter().all(|s| s.net_bps == 0.0));
    }

    #[test]
    fn smoothing_is_a_trailing_mean() {
        let mut h = History::new();
        for v in [3.0, 6.0, 9.0, 0.0] {
            h.push(Sample { net_bps: v, ..Default::default() });
        }
        let m: Vec<f64> = h.smoothed(3).iter().map(|s| s.net_bps).collect();
        assert_eq!(m, [3.0, 4.5, 6.0, 5.0]);
        assert_eq!(h.recent_sum(2).net_bps, 9.0);
    }
}
