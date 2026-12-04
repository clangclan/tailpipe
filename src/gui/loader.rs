//! Folder listings run on a few worker threads, so the window never waits on a disk or the network.
//! The sizes of a listing's folders follow on separate threads, newest listing first, so a long
//! walk never holds up a listing.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};

use super::source::{Dir, DirSize, SizeEvent, SizeFeed, Source};
use super::tree::{LoadReq, NodeId};

/// Which tree and node a result belongs to, and the request generation it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadKey {
    pub tree: u32,
    pub node: NodeId,
    pub generation: u64,
}

/// What arrived for a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The listing; `sized` when the sizes of its folders follow.
    Listed { result: Result<Dir, String>, sized: bool },
    /// A listed folder's totals so far.
    Size { name: String, size: DirSize },
    /// No more sizes will come for this listing.
    SizesEnd,
}

#[derive(Debug)]
pub struct Loaded {
    pub key: LoadKey,
    pub event: Event,
}

struct Job {
    key: LoadKey,
    seq: u64,
    source: Arc<dyn Source>,
    path: String,
}

/// A listing's size feed waiting for (or between) its turns on a size thread.
struct FeedJob {
    key: LoadKey,
    /// Request order: the highest goes first.
    seq: u64,
    feed: Box<dyn SizeFeed>,
}

#[derive(Default)]
struct FeedQueue {
    jobs: Vec<FeedJob>,
    closed: bool,
}

/// State shared by the loader and its threads.
struct Shared {
    feeds: Mutex<FeedQueue>,
    ready: Condvar,
    /// The newest request generation of each (tree, node); older feeds stop.
    latest: Mutex<HashMap<(u32, NodeId), u64>>,
    /// Listings queued or running plus feeds not yet ended.
    active: AtomicUsize,
}

impl Shared {
    /// True while no newer request was made for the key's node.
    fn current(&self, key: LoadKey) -> bool {
        self.latest.lock().unwrap().get(&(key.tree, key.node)).is_some_and(|&g| g == key.generation)
    }

    fn push(&self, job: FeedJob) {
        if let Some(job) = self.requeue(job) {
            // The loader is gone.
            let _ = catch_unwind(AssertUnwindSafe(move || drop(job)));
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Put `job` back in line; hands it back if the loader is gone.
    fn requeue(&self, job: FeedJob) -> Option<FeedJob> {
        let mut q = self.feeds.lock().unwrap();
        if q.closed {
            return Some(job);
        }
        q.jobs.push(job);
        drop(q);
        self.ready.notify_one();
        None
    }

    /// The newest waiting feed; `None` once the loader is gone.
    fn pop(&self) -> Option<FeedJob> {
        let mut q = self.feeds.lock().unwrap();
        loop {
            if q.closed {
                return None;
            }
            if let Some(i) = (0..q.jobs.len()).max_by_key(|&i| q.jobs[i].seq) {
                return Some(q.jobs.swap_remove(i));
            }
            q = self.ready.wait(q).unwrap();
        }
    }
}

/// How many threads walk folder sizes per loader.
const SIZE_THREADS: usize = 2;

pub struct Loader {
    jobs: Sender<Job>,
    done: Receiver<Loaded>,
    shared: Arc<Shared>,
    next_seq: u64,
}

impl Loader {
    /// Start `workers` listing threads (and the size threads). `wake` is called after each
    /// result (to repaint the window). The threads end when the loader is dropped.
    pub fn new(workers: usize, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (jobs, job_rx) = unbounded::<Job>();
        let (done_tx, done) = unbounded::<Loaded>();
        let wake = Arc::new(wake);
        let shared = Arc::new(Shared {
            feeds: Mutex::new(FeedQueue::default()),
            ready: Condvar::new(),
            latest: Mutex::new(HashMap::new()),
            active: AtomicUsize::new(0),
        });
        for i in 0..workers.max(1) {
            let (rx, tx, wake, shared) = (job_rx.clone(), done_tx.clone(), wake.clone(), shared.clone());
            std::thread::Builder::new()
                .name(format!("list-{i}"))
                .spawn(move || {
                    for job in rx {
                        let (result, feed) = match catch_unwind(AssertUnwindSafe(|| job.source.list_sized(&job.path))) {
                            Ok(Ok(l)) => (Ok(l.dir), l.sizes),
                            Ok(Err(e)) => (Err(super::fmt::error(&e)), None),
                            Err(_) => (Err("목록을 읽다가 내부 오류가 났습니다".to_string()), None),
                        };
                        let feed = feed.filter(|_| shared.current(job.key));
                        let sized = feed.is_some();
                        let sent = tx.send(Loaded { key: job.key, event: Event::Listed { result, sized } });
                        if let Some(feed) = feed {
                            // Counted before the listing is let go, so the loader never looks idle between.
                            shared.active.fetch_add(1, Ordering::SeqCst);
                            shared.push(FeedJob { key: job.key, seq: job.seq, feed });
                        }
                        shared.active.fetch_sub(1, Ordering::SeqCst);
                        if sent.is_err() {
                            return;
                        }
                        wake();
                    }
                })
                .expect("spawn a listing thread");
        }
        for i in 0..SIZE_THREADS {
            let (tx, wake, shared) = (done_tx.clone(), wake.clone(), shared.clone());
            std::thread::Builder::new()
                .name(format!("sizes-{i}"))
                .spawn(move || size_thread(&shared, &tx, &*wake))
                .expect("spawn a size thread");
        }
        Loader { jobs, done, shared, next_seq: 0 }
    }

    /// Queue a listing of `req.path` from `source` for tree `tree`. Sizes still coming for an
    /// older request of the same node stop.
    pub fn request(&mut self, tree: u32, source: Arc<dyn Source>, req: LoadReq) {
        let key = LoadKey { tree, node: req.node, generation: req.generation };
        self.next_seq += 1;
        self.shared.latest.lock().unwrap().insert((tree, req.node), req.generation);
        self.shared.active.fetch_add(1, Ordering::SeqCst);
        if self.jobs.send(Job { key, seq: self.next_seq, source, path: req.path }).is_err() {
            self.shared.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Results that arrived since the last call, in the order they came.
    pub fn poll(&self) -> Vec<Loaded> {
        self.done.try_iter().collect()
    }

    /// Nothing queued, running or waiting to be polled.
    pub fn is_idle(&self) -> bool {
        self.shared.active.load(Ordering::SeqCst) == 0 && self.done.is_empty()
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        let waiting = {
            let mut q = self.shared.feeds.lock().unwrap();
            q.closed = true;
            std::mem::take(&mut q.jobs)
        };
        self.shared.ready.notify_all();
        for job in waiting {
            let _ = catch_unwind(AssertUnwindSafe(move || drop(job)));
        }
    }
}

/// Run feeds one step at a time, always the newest listing's first, until the loader is dropped.
/// A feed goes back in line after each step, so a long walk only ever holds a thread for one step.
fn size_thread(shared: &Shared, tx: &Sender<Loaded>, wake: &(dyn Fn() + Send + Sync)) {
    let finish = |job: FeedJob| {
        // A feed that panicked may panic again while it is dropped.
        let _ = catch_unwind(AssertUnwindSafe(move || drop(job)));
        shared.active.fetch_sub(1, Ordering::SeqCst);
    };
    while let Some(mut job) = shared.pop() {
        if !shared.current(job.key) {
            finish(job);
            continue;
        }
        let ev = catch_unwind(AssertUnwindSafe(|| job.feed.next())).unwrap_or_else(|_| {
            log::warn!("folder size feed panicked (tree {}, node {})", job.key.tree, job.key.node);
            SizeEvent::End
        });
        let waiting = ev == SizeEvent::Waiting;
        let out = match ev {
            SizeEvent::Size(name, size) => Some(Event::Size { name, size }),
            SizeEvent::Waiting => None,
            SizeEvent::End => Some(Event::SizesEnd),
        };
        let end = out == Some(Event::SizesEnd);
        if let Some(event) = out
            && shared.current(job.key)
        {
            if tx.send(Loaded { key: job.key, event }).is_err() {
                finish(job);
                return;
            }
            wake();
        }
        if end {
            finish(job);
            continue;
        }
        if waiting {
            // The other side is busy: let other feeds have the thread meanwhile.
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(job) = shared.requeue(job) {
            finish(job);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::source::{Entry, Listed};
    use std::time::Instant;

    /// A feed that reports `name` growing forever, `delay` per step, and counts its drops.
    struct Endless {
        delay: Duration,
        bytes: u64,
        dropped: Arc<AtomicUsize>,
    }
    impl SizeFeed for Endless {
        fn next(&mut self) -> SizeEvent {
            std::thread::sleep(self.delay);
            self.bytes += 1;
            SizeEvent::Size(
                "endless-child".into(),
                DirSize { bytes: self.bytes, files: 1, done: false, partial: false },
            )
        }
    }
    impl Drop for Endless {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Sizes known at once: `(name, bytes)` each, then the end.
    struct Quick(Vec<(String, u64)>);
    impl SizeFeed for Quick {
        fn next(&mut self) -> SizeEvent {
            if self.0.is_empty() {
                return SizeEvent::End;
            }
            let (name, bytes) = self.0.remove(0);
            SizeEvent::Size(name, DirSize { bytes, files: 2, done: true, partial: false })
        }
    }

    struct Explodes;
    impl SizeFeed for Explodes {
        fn next(&mut self) -> SizeEvent {
            panic!("size feed blew up")
        }
    }

    #[derive(Default)]
    struct Fake {
        dropped: Arc<AtomicUsize>,
    }
    impl Source for Fake {
        fn list(&self, path: &str) -> anyhow::Result<Dir> {
            match path {
                "boom" => panic!("listing blew up"),
                "bad" => anyhow::bail!("no such folder"),
                "slow" => {
                    std::thread::sleep(Duration::from_millis(300));
                    Ok(Dir { entries: Vec::new(), total: 0 })
                }
                _ => Ok(Dir {
                    entries: vec![Entry { name: format!("{path}-child"), is_dir: true, size: 0, mtime_ns: 0 }],
                    total: 1,
                }),
            }
        }
        fn label(&self) -> String {
            "fake".into()
        }
        fn list_sized(&self, path: &str) -> anyhow::Result<Listed> {
            let dir = self.list(path)?;
            let sizes: Option<Box<dyn SizeFeed>> = match path {
                "sized" => Some(Box::new(Quick(vec![("sized-child".into(), 7), ("other".into(), 9)]))),
                "endless" => Some(Box::new(Endless {
                    delay: Duration::from_millis(40),
                    bytes: 0,
                    dropped: self.dropped.clone(),
                })),
                "explode" => Some(Box::new(Explodes)),
                _ => None,
            };
            Ok(Listed { dir, sizes })
        }
    }

    fn req(node: NodeId, generation: u64, path: &str) -> LoadReq {
        LoadReq { node, generation, path: path.into() }
    }

    fn wait_for(loader: &Loader, n: usize) -> Vec<Loaded> {
        wait_until(loader, |got| got.len() >= n)
    }

    fn wait_until(loader: &Loader, mut enough: impl FnMut(&[Loaded]) -> bool) -> Vec<Loaded> {
        let t = Instant::now();
        let mut got = Vec::new();
        while !enough(&got) && t.elapsed() < Duration::from_secs(5) {
            got.extend(loader.poll());
            std::thread::sleep(Duration::from_millis(5));
        }
        got
    }

    fn listed(l: &Loaded) -> &Result<Dir, String> {
        match &l.event {
            Event::Listed { result, .. } => result,
            e => panic!("not a listing: {e:?}"),
        }
    }

    fn wait_idle(loader: &Loader) -> Vec<Loaded> {
        let t = Instant::now();
        let mut got = Vec::new();
        while !loader.is_idle() && t.elapsed() < Duration::from_secs(5) {
            got.extend(loader.poll());
            std::thread::sleep(Duration::from_millis(5));
        }
        got.extend(loader.poll());
        assert!(loader.is_idle(), "the loader went idle");
        got
    }

    #[test]
    fn delivers_results_errors_and_panics() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = wakes.clone();
        let mut loader = Loader::new(2, move || {
            w.fetch_add(1, Ordering::SeqCst);
        });
        let src: Arc<dyn Source> = Arc::new(Fake::default());
        for (i, p) in ["a", "bad", "boom", "c"].into_iter().enumerate() {
            loader.request(7, src.clone(), req(i, 10 + i as u64, p));
        }
        let mut got = wait_for(&loader, 4);
        got.sort_by_key(|l| l.key.node);
        assert_eq!(got.len(), 4);
        assert_eq!(got[0].key, LoadKey { tree: 7, node: 0, generation: 10 });
        assert_eq!(listed(&got[0]).as_ref().unwrap().entries[0].name, "a-child");
        assert!(listed(&got[1]).as_ref().unwrap_err().contains("no such folder"));
        assert!(listed(&got[2]).is_err(), "a panicking listing becomes an error");
        assert_eq!(listed(&got[3]).as_ref().unwrap().entries[0].name, "c-child");
        assert!(wakes.load(Ordering::SeqCst) >= 4);
        wait_idle(&loader);
    }

    #[test]
    fn sizes_arrive_after_the_listing() {
        let mut loader = Loader::new(2, || {});
        let src: Arc<dyn Source> = Arc::new(Fake::default());
        loader.request(3, src.clone(), req(4, 20, "sized"));
        loader.request(3, src, req(5, 21, "plain"));
        let got = wait_idle(&loader);
        let sized: Vec<&Event> = got.iter().filter(|l| l.key.node == 4).map(|l| &l.event).collect();
        assert!(matches!(sized[0], Event::Listed { result: Ok(_), sized: true }), "{sized:?}");
        let done = |b| DirSize { bytes: b, files: 2, done: true, partial: false };
        assert_eq!(
            &sized[1..],
            [
                &Event::Size { name: "sized-child".into(), size: done(7) },
                &Event::Size { name: "other".into(), size: done(9) },
                &Event::SizesEnd,
            ]
        );
        assert!(got.iter().all(|l| l.key.node != 4 || l.key.generation == 20));
        let plain: Vec<&Event> = got.iter().filter(|l| l.key.node == 5).map(|l| &l.event).collect();
        assert!(matches!(plain[..], [Event::Listed { result: Ok(_), sized: false }]), "{plain:?}");
    }

    #[test]
    fn never_ending_feeds_delay_neither_listings_nor_newer_sizes() {
        let mut loader = Loader::new(2, || {});
        let fake = Arc::new(Fake::default());
        let src: Arc<dyn Source> = fake.clone();
        // Enough endless walks to keep every size thread busy.
        for node in 0..3 {
            loader.request(1, src.clone(), req(node, 1, "endless"));
        }
        let got = wait_until(&loader, |g| g.iter().filter(|l| matches!(l.event, Event::Size { .. })).count() >= 6);
        assert!(got.iter().filter(|l| matches!(l.event, Event::Size { .. })).count() >= 6, "the walks run");
        let t = Instant::now();
        loader.request(1, src.clone(), req(10, 1, "a"));
        loader.request(1, src, req(11, 1, "sized"));
        let got = wait_until(&loader, |g| g.iter().any(|l| l.key.node == 11 && l.event == Event::SizesEnd));
        let listed_at = got.iter().position(|l| l.key.node == 10);
        assert!(listed_at.is_some(), "a later listing came through");
        assert!(got.iter().any(|l| l.key.node == 11 && l.event == Event::SizesEnd), "the newer sizes came too");
        assert!(t.elapsed() < Duration::from_secs(2), "took {:?}", t.elapsed());
        assert!(!loader.is_idle(), "the endless walks still run");
        drop(loader);
        let t = Instant::now();
        while fake.dropped.load(Ordering::SeqCst) < 3 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fake.dropped.load(Ordering::SeqCst), 3, "dropping the loader stops every feed");
    }

    #[test]
    fn a_newer_request_for_the_node_stops_its_old_feed() {
        let mut loader = Loader::new(2, || {});
        let fake = Arc::new(Fake::default());
        let src: Arc<dyn Source> = fake.clone();
        loader.request(2, src.clone(), req(8, 1, "endless"));
        loader.request(3, src.clone(), req(8, 1, "endless"));
        wait_until(&loader, |g| g.iter().filter(|l| matches!(l.event, Event::Size { .. })).count() >= 4);
        // The same node of tree 2 again: its old walk stops; tree 3's node 8 is another node.
        loader.request(2, src, req(8, 2, "a"));
        let t = Instant::now();
        while fake.dropped.load(Ordering::SeqCst) < 1 && t.elapsed() < Duration::from_secs(5) {
            loader.poll();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fake.dropped.load(Ordering::SeqCst), 1, "only the replaced feed stopped");
        loader.poll();
        let later = wait_until(&loader, |g| g.iter().filter(|l| l.key.tree == 3).count() >= 3);
        assert!(later.iter().all(|l| l.key.tree == 3 || l.key.generation == 2), "{later:?}");
        assert!(
            later.iter().any(|l| l.key.tree == 3 && matches!(l.event, Event::Size { .. })),
            "the other walk goes on"
        );
    }

    #[test]
    fn a_panicking_feed_just_ends() {
        let mut loader = Loader::new(1, || {});
        let src: Arc<dyn Source> = Arc::new(Fake::default());
        loader.request(1, src.clone(), req(0, 1, "explode"));
        loader.request(1, src, req(1, 1, "sized"));
        let got = wait_idle(&loader);
        let explode: Vec<&Event> = got.iter().filter(|l| l.key.node == 0).map(|l| &l.event).collect();
        assert!(matches!(explode[..], [Event::Listed { result: Ok(_), sized: true }, Event::SizesEnd]), "{explode:?}");
        assert!(got.iter().any(|l| l.key.node == 1 && l.event == Event::SizesEnd), "other feeds go on");
    }
}
