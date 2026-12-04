//! The settings panel's 측정 button: CPU and bandwidth against one device, on a thread, saved
//! to the tuning store (auto-tune spec §3, §7).

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use crossbeam_channel::{Receiver, TryRecvError, bounded};

use crate::abort::Abort;
use crate::config::Config;
use crate::tune::{Profile, Store, host_key};

/// Steps `bench::network` reports (upload 1/4 streams, download 1/4 streams).
pub const STEPS: u32 = 4;

/// A row's note when a transfer stopped its measurement.
pub const PREEMPTED: &str = "전송이 시작되어 측정을 멈췄습니다";

struct Job {
    host: String,
    step: Arc<AtomicU32>,
    rx: Receiver<Result<Profile, String>>,
    abort: Abort,
    /// A transfer started and stopped it ([`Measurer::preempt`]).
    preempted: bool,
}

/// At most one measurement at a time, and how the last one ended per host
/// ([`RowState::Failed`] or [`RowState::Stopped`]).
#[derive(Default)]
pub struct Measurer {
    job: Option<Job>,
    ended: HashMap<String, RowState>,
}

/// What a device's row shows about measuring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowState {
    Idle,
    /// Measuring; the step (0 while the CPU is measured, then 1..=4).
    Running(u32),
    Failed(String),
    /// Stopped for a reason that is not a failure (a transfer started).
    Stopped(String),
}

/// What a row shows while measuring step `step` (0: the CPU, then `bench::network`'s 1..=4).
pub fn step_label(step: u32) -> String {
    let what = match step {
        0 => "CPU",
        1 => "올리기 1/2",
        2 => "올리기 2/2",
        3 => "내려받기 1/2",
        _ => "내려받기 2/2",
    };
    format!("측정 중… ({what})")
}

impl Measurer {
    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub fn state(&self, host: &str) -> RowState {
        let host = host_key(host);
        match &self.job {
            Some(j) if j.host == host && j.preempted => RowState::Stopped(PREEMPTED.into()),
            Some(j) if j.host == host => RowState::Running(j.step.load(Relaxed)),
            _ => self.ended.get(&host).cloned().unwrap_or(RowState::Idle),
        }
    }

    /// Show `e` as `host`'s last failure (pictures and tests).
    pub fn set_error(&mut self, host: &str, e: String) {
        self.ended.insert(host_key(host), RowState::Failed(e));
    }

    /// Measure `host` with `cfg` and save the result to `store`. `wake` repaints the window.
    pub fn start(&mut self, cfg: Config, host: String, store: Option<PathBuf>, wake: Arc<dyn Fn() + Send + Sync>) {
        let h2 = host.clone();
        self.start_with(host, store, wake, move |ab, progress| measure(&cfg, &h2, ab, progress));
    }

    /// [`Measurer::start`] with `run` doing the measuring (tests).
    fn start_with<F>(&mut self, host: String, store: Option<PathBuf>, wake: Arc<dyn Fn() + Send + Sync>, run: F)
    where
        F: FnOnce(&Abort, &dyn Fn(u32)) -> Result<(Profile, IpAddr), String> + Send + 'static,
    {
        if self.job.is_some() {
            return;
        }
        let host = host_key(&host);
        self.ended.remove(&host);
        let (tx, rx) = bounded(1);
        let (step, abort) = (Arc::new(AtomicU32::new(0)), Abort::new());
        let (s2, ab2, key) = (step.clone(), abort.clone(), host.clone());
        let spawned = std::thread::Builder::new().name("measure".into()).spawn(move || {
            let w2 = wake.clone();
            let ab3 = ab2.clone();
            // The measurement runs on its own thread: a panic there is a failure, not a crash.
            let inner = std::thread::Builder::new().name("measure-run".into()).spawn(move || {
                let progress = move |n: u32| {
                    s2.store(n, Relaxed);
                    w2();
                };
                run(&ab3, &progress)
            });
            let res = match inner.map(|h| h.join()) {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err("측정 중 내부 오류가 났습니다.".to_string()),
                Err(e) => Err(format!("측정을 시작하지 못했습니다: {e}")),
            };
            let res = res.and_then(|(p, ip)| match &store {
                // Stopped (a transfer started, the window closed): whatever was measured is
                // not trusted, so nothing is saved.
                _ if ab2.is_set() => Err("측정을 멈췄습니다.".to_string()),
                Some(path) => Store::open(path).put_for_peer(&key, ip, &p).map(|()| p).map_err(|e| {
                    log::warn!("save the measurement to {}: {e:#}", path.display());
                    format!("측정 결과를 저장하지 못했습니다: {}", super::fmt::error(&e))
                }),
                None => Ok(p),
            });
            let _ = tx.send(res);
            wake();
        });
        match spawned {
            Ok(_) => self.job = Some(Job { host, step, rx, abort, preempted: false }),
            Err(e) => {
                self.ended.insert(host, RowState::Failed(format!("측정을 시작하지 못했습니다: {e}")));
            }
        }
    }

    /// A transfer started: stop the measurement, save nothing, and say why on its row.
    pub fn preempt(&mut self) {
        if let Some(j) = &mut self.job {
            j.abort.trigger("a transfer started");
            j.preempted = true;
        }
    }

    /// Take in a finished measurement. `Some(host)` when one succeeded (the store changed).
    pub fn poll(&mut self) -> Option<String> {
        let j = self.job.as_ref()?;
        let res = match j.rx.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Ok(r) => r,
            Err(TryRecvError::Disconnected) => Err("측정 작업이 중간에 멈췄습니다.".into()),
        };
        let Job { host, preempted, .. } = self.job.take()?;
        match res {
            Ok(_) => Some(host),
            Err(_) if preempted => {
                self.ended.insert(host, RowState::Stopped(PREEMPTED.into()));
                None
            }
            Err(e) => {
                self.ended.insert(host, RowState::Failed(e));
                None
            }
        }
    }

    /// Stop a running measurement (the window closes).
    pub fn abort(&self) {
        if let Some(j) = &self.job {
            j.abort.trigger("the window closed");
        }
    }
}

fn measure(cfg: &Config, host: &str, ab: &Abort, progress: &dyn Fn(u32)) -> Result<(Profile, IpAddr), String> {
    let cpu = crate::tune::cpu_bench();
    if ab.is_set() {
        return Err("측정을 멈췄습니다.".into());
    }
    let (net, ip) = crate::bench::network_with_peer(cfg, host, ab, progress).map_err(|e| super::fmt::error(&e))?;
    Ok((
        Profile {
            measured_at: chrono::Utc::now().timestamp(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            net,
            cpu,
        },
        ip,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_show_running_and_failed_states() {
        let mut m = Measurer::default();
        assert_eq!(m.state("100.64.0.2"), RowState::Idle);
        m.set_error("100.64.0.2", "연결할 수 없습니다".into());
        assert_eq!(m.state("100.64.0.2"), RowState::Failed("연결할 수 없습니다".into()));
        assert!(!m.busy() && m.poll().is_none());
    }

    /// A profile with nothing measured.
    fn blank() -> (Profile, IpAddr) {
        let p = Profile {
            measured_at: 1_780_000_000,
            version: "0.4.0".into(),
            net: Default::default(),
            cpu: Default::default(),
        };
        (p, "100.64.0.2".parse().unwrap())
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tailpipe-measure-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Poll until the job ends (at most 10 s); what `poll` returned last.
    fn finish(m: &mut Measurer) -> Option<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while m.busy() {
            if let Some(h) = m.poll() {
                return Some(h);
            }
            assert!(std::time::Instant::now() < deadline, "the measurement did not end");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn a_transfer_stops_the_measurement_and_nothing_is_saved() {
        let dir = scratch("preempt");
        let store = dir.join("tuning.json");
        let mut m = Measurer::default();
        let (started_tx, started_rx) = bounded(1);
        // A measurement that still succeeds once it is told to stop: the worst case, since its
        // result must not be saved either.
        m.start_with("100.64.0.2".into(), Some(store.clone()), Arc::new(|| {}), move |ab, progress| {
            progress(2);
            let _ = started_tx.send(());
            while !ab.is_set() {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Ok(blank())
        });
        started_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(m.state("100.64.0.2"), RowState::Running(2));
        m.preempt();
        assert_eq!(m.state("100.64.0.2"), RowState::Stopped(PREEMPTED.into()), "said at once");
        assert_eq!(finish(&mut m), None, "nothing to reload");
        assert_eq!(m.state("100.64.0.2"), RowState::Stopped(PREEMPTED.into()));
        assert!(!store.exists(), "nothing saved");
        assert_eq!(PREEMPTED, "전송이 시작되어 측정을 멈췄습니다");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_save_reads_in_korean() {
        let dir = scratch("save");
        let file = dir.join("not-a-folder");
        std::fs::write(&file, b"x").unwrap();
        let mut m = Measurer::default();
        m.start_with("100.64.0.3".into(), Some(file.join("tuning.json")), Arc::new(|| {}), |_, _| Ok(blank()));
        assert_eq!(finish(&mut m), None);
        match m.state("100.64.0.3") {
            RowState::Failed(e) => assert!(e.starts_with("측정 결과를 저장하지 못했습니다: "), "{e}"),
            s => panic!("{s:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn steps_read_as_the_spec_says() {
        let labels: Vec<String> = (0..=STEPS).map(step_label).collect();
        assert_eq!(
            labels,
            [
                "측정 중… (CPU)",
                "측정 중… (올리기 1/2)",
                "측정 중… (올리기 2/2)",
                "측정 중… (내려받기 1/2)",
                "측정 중… (내려받기 2/2)",
            ]
        );
    }
}
