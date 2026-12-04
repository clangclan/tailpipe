//! The settings panel's 측정 button: CPU and bandwidth against one device, on a thread, saved
//! to the tuning store (auto-tune spec §3, §7).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use crossbeam_channel::{Receiver, TryRecvError, bounded};

use crate::abort::Abort;
use crate::config::Config;
use crate::tune::{Profile, Store};

/// Steps `bench::network` reports (upload 1/4 streams, download 1/4 streams).
pub const STEPS: u32 = 4;

struct Job {
    host: String,
    step: Arc<AtomicU32>,
    rx: Receiver<Result<Profile, String>>,
    abort: Abort,
}

/// At most one measurement at a time, and the last error per host.
#[derive(Default)]
pub struct Measurer {
    job: Option<Job>,
    errors: HashMap<String, String>,
}

/// What a device's row shows about measuring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowState {
    Idle,
    /// Measuring; the step (0 while the CPU is measured, then 1..=4).
    Running(u32),
    Failed(String),
}

impl Measurer {
    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub fn state(&self, host: &str) -> RowState {
        match &self.job {
            Some(j) if j.host == host => RowState::Running(j.step.load(Relaxed)),
            _ => self.errors.get(host).map_or(RowState::Idle, |e| RowState::Failed(e.clone())),
        }
    }

    /// Show `e` as `host`'s last failure (pictures and tests).
    pub fn set_error(&mut self, host: &str, e: String) {
        self.errors.insert(host.to_string(), e);
    }

    /// Measure `host` with `cfg` and save the result to `store`. `wake` repaints the window.
    pub fn start(&mut self, cfg: Config, host: String, store: Option<PathBuf>, wake: Arc<dyn Fn() + Send + Sync>) {
        if self.job.is_some() {
            return;
        }
        self.errors.remove(&host);
        let (tx, rx) = bounded(1);
        let (step, abort) = (Arc::new(AtomicU32::new(0)), Abort::new());
        let (s2, ab2, h2, key) = (step.clone(), abort.clone(), host.clone(), host.clone());
        let spawned = std::thread::Builder::new().name("measure".into()).spawn(move || {
            let w2 = wake.clone();
            // The measurement runs on its own thread: a panic there is a failure, not a crash.
            let inner = std::thread::Builder::new().name("measure-run".into()).spawn(move || {
                let progress = move |n: u32| {
                    s2.store(n, Relaxed);
                    w2();
                };
                measure(&cfg, &h2, &ab2, progress)
            });
            let res = match inner.map(|h| h.join()) {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err("측정 중 내부 오류가 났습니다.".to_string()),
                Err(e) => Err(format!("측정을 시작하지 못했습니다: {e}")),
            };
            let res = res.and_then(|p| match &store {
                // Keyed by the host string transfers use (the device's address).
                Some(path) => Store::open(path)
                    .put(&key, &p)
                    .map(|()| p)
                    .map_err(|e| format!("측정 결과를 저장하지 못했습니다 ({}): {e:#}", path.display())),
                None => Ok(p),
            });
            let _ = tx.send(res);
            wake();
        });
        match spawned {
            Ok(_) => self.job = Some(Job { host, step, rx, abort }),
            Err(e) => {
                self.errors.insert(host, format!("측정을 시작하지 못했습니다: {e}"));
            }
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
        let host = self.job.take()?.host;
        match res {
            Ok(_) => Some(host),
            Err(e) => {
                self.errors.insert(host, e);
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

fn measure(cfg: &Config, host: &str, ab: &Abort, progress: impl Fn(u32)) -> Result<Profile, String> {
    let cpu = crate::tune::cpu_bench();
    if ab.is_set() {
        return Err("측정을 멈췄습니다.".into());
    }
    let net = crate::bench::network(cfg, host, ab, progress).map_err(|e| super::fmt::error(&e))?;
    Ok(Profile {
        measured_at: chrono::Utc::now().timestamp(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        net,
        cpu,
    })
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
}
