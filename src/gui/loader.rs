//! Folder listings run on a few worker threads, so the window never waits on a disk or the network.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender, unbounded};

use super::source::{Dir, Source};
use super::tree::{LoadReq, NodeId};

/// Which tree and node a result belongs to, and the request generation it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadKey {
    pub tree: u32,
    pub node: NodeId,
    pub generation: u64,
}

pub struct Loaded {
    pub key: LoadKey,
    pub result: Result<Dir, String>,
}

struct Job {
    key: LoadKey,
    source: Arc<dyn Source>,
    path: String,
}

pub struct Loader {
    jobs: Sender<Job>,
    done: Receiver<Loaded>,
}

impl Loader {
    /// Start `workers` threads. `wake` is called after each result (to repaint the window).
    /// The threads end when the loader is dropped.
    pub fn new(workers: usize, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (jobs, job_rx) = unbounded::<Job>();
        let (done_tx, done) = unbounded::<Loaded>();
        let wake = Arc::new(wake);
        for i in 0..workers.max(1) {
            let (rx, tx, wake) = (job_rx.clone(), done_tx.clone(), wake.clone());
            std::thread::Builder::new()
                .name(format!("list-{i}"))
                .spawn(move || {
                    for job in rx {
                        let result = match catch_unwind(AssertUnwindSafe(|| job.source.list(&job.path))) {
                            Ok(Ok(dir)) => Ok(dir),
                            Ok(Err(e)) => Err(super::fmt::error(&e)),
                            Err(_) => Err("목록을 읽다가 내부 오류가 났습니다".to_string()),
                        };
                        if tx.send(Loaded { key: job.key, result }).is_err() {
                            return;
                        }
                        wake();
                    }
                })
                .expect("spawn a listing thread");
        }
        Loader { jobs, done }
    }

    /// Queue a listing of `req.path` from `source` for tree `tree`.
    pub fn request(&self, tree: u32, source: Arc<dyn Source>, req: LoadReq) {
        let key = LoadKey { tree, node: req.node, generation: req.generation };
        let _ = self.jobs.send(Job { key, source, path: req.path });
    }

    /// Results that arrived since the last call.
    pub fn poll(&self) -> Vec<Loaded> {
        self.done.try_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::source::Entry;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    struct Fake;
    impl Source for Fake {
        fn list(&self, path: &str) -> anyhow::Result<Dir> {
            match path {
                "boom" => panic!("listing blew up"),
                "bad" => anyhow::bail!("no such folder"),
                _ => Ok(Dir {
                    entries: vec![Entry { name: format!("{path}-child"), is_dir: true, size: 0, mtime_ns: 0 }],
                    total: 1,
                }),
            }
        }
        fn label(&self) -> String {
            "fake".into()
        }
    }

    fn wait_for(loader: &Loader, n: usize) -> Vec<Loaded> {
        let t = Instant::now();
        let mut got = Vec::new();
        while got.len() < n && t.elapsed() < Duration::from_secs(5) {
            got.extend(loader.poll());
            std::thread::sleep(Duration::from_millis(5));
        }
        got
    }

    #[test]
    fn delivers_results_errors_and_panics() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = wakes.clone();
        let loader = Loader::new(2, move || {
            w.fetch_add(1, Ordering::SeqCst);
        });
        let src: Arc<dyn Source> = Arc::new(Fake);
        for (i, p) in ["a", "bad", "boom", "c"].into_iter().enumerate() {
            loader.request(7, src.clone(), LoadReq { node: i, generation: 10 + i as u64, path: p.into() });
        }
        let mut got = wait_for(&loader, 4);
        got.sort_by_key(|l| l.key.node);
        assert_eq!(got.len(), 4);
        assert_eq!(got[0].key, LoadKey { tree: 7, node: 0, generation: 10 });
        assert_eq!(got[0].result.as_ref().unwrap().entries[0].name, "a-child");
        assert!(got[1].result.as_ref().unwrap_err().contains("no such folder"));
        assert!(got[2].result.is_err(), "a panicking listing becomes an error");
        assert_eq!(got[3].result.as_ref().unwrap().entries[0].name, "c-child");
        assert!(wakes.load(Ordering::SeqCst) >= 4);
    }
}
