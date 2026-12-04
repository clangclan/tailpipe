//! Folder listings run on a few worker threads, so the window never waits on a disk or the network.
//! The sizes of a listing's folders follow on separate threads, so a long walk never holds up a
//! listing.
//!
//! One listing and one walk per folder: every tree that asks for the same folder of the same
//! source while it is being walked shares it (a late one gets the totals so far at once). Disk
//! walks take turns on a few threads in background I/O mode; a walk that mostly waits on the
//! network gets a thread of its own. A walk stops once no tree shows it any more.

use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use crossbeam_channel::{Receiver, Sender, unbounded};

use super::source::{Dir, DirSize, SizeEvent, SizeFeed, Source};
use super::tree::{LoadReq, NodeId};

// TODO(merge): use `crate::dirsize::BackgroundGuard` (added by the dirsize fixes) and delete this
// stand-in, which keeps the same signature and does nothing.
mod background {
    /// Background I/O priority for the current thread until dropped (stand-in: does nothing).
    pub struct BackgroundGuard;
    impl BackgroundGuard {
        pub fn enter() -> BackgroundGuard {
            BackgroundGuard
        }
    }
}
use background::BackgroundGuard;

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

/// A folder to list (then walk) for walk `walk`.
struct Job {
    walk: u64,
    source: Arc<dyn Source>,
    path: String,
}

/// One listing of a folder and the walk of its folders, shared by every request that joined.
struct Walk {
    /// Which source (its address) and folder.
    source: usize,
    path: String,
    /// The batch of requests it was started in.
    batch: u64,
    /// The requests it answers.
    subs: Vec<LoadKey>,
    /// The listing once delivered, for requests that join later.
    listed: Option<Dir>,
    /// The latest totals of each folder, in the order they first came.
    sizes: Vec<(String, DirSize)>,
}

/// Who asked for what; one lock, so a request joining a walk never misses an event.
#[derive(Default)]
struct Book {
    walks: HashMap<u64, Walk>,
    /// The newest walk of each (source, folder).
    newest: HashMap<(usize, String), u64>,
    /// The newest request generation of each (tree, node) that still wants sizes.
    latest: HashMap<(u32, NodeId), u64>,
    next_walk: u64,
}

impl Book {
    /// True while no newer request was made for the key's node and it was not stopped.
    fn wants(latest: &HashMap<(u32, NodeId), u64>, key: LoadKey) -> bool {
        latest.get(&(key.tree, key.node)).is_some_and(|&g| g == key.generation)
    }

    fn remove(&mut self, walk: u64) {
        if let Some(w) = self.walks.remove(&walk) {
            let k = (w.source, w.path);
            if self.newest.get(&k) == Some(&walk) {
                self.newest.remove(&k);
            }
        }
    }

    /// Send `event` to every request of `walk` that still wants it; false if the window is gone.
    fn send(&mut self, walk: u64, tx: &Sender<Loaded>, event: &Event) -> bool {
        let Book { walks, latest, .. } = self;
        let Some(w) = walks.get_mut(&walk) else { return true };
        w.subs.retain(|&k| Book::wants(latest, k));
        w.subs.iter().all(|&key| tx.send(Loaded { key, event: event.clone() }).is_ok())
    }
}

/// A walk's size feed waiting for (or between) its turns on a size thread.
struct FeedJob {
    walk: u64,
    feed: Box<dyn SizeFeed>,
}

#[derive(Default)]
struct FeedQueue {
    jobs: VecDeque<FeedJob>,
    closed: bool,
}

/// State shared by the loader and its threads.
struct Shared {
    book: Mutex<Book>,
    feeds: Mutex<FeedQueue>,
    ready: Condvar,
    /// Listings queued or running plus feeds not yet ended.
    active: AtomicUsize,
}

impl Shared {
    fn book(&self) -> MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn closed(&self) -> bool {
        self.feeds.lock().unwrap().closed
    }

    /// Put `job` in line: a new walk first (once), a walk between turns last. Hands it back if
    /// the loader is gone.
    fn queue(&self, job: FeedJob, new: bool) -> Option<FeedJob> {
        let mut q = self.feeds.lock().unwrap();
        if q.closed {
            return Some(job);
        }
        if new {
            q.jobs.push_front(job);
        } else {
            q.jobs.push_back(job);
        }
        drop(q);
        self.ready.notify_one();
        None
    }

    /// The next walk in line; `None` once the loader is gone.
    fn pop(&self) -> Option<FeedJob> {
        let mut q = self.feeds.lock().unwrap();
        loop {
            if q.closed {
                return None;
            }
            if let Some(job) = q.jobs.pop_front() {
                return Some(job);
            }
            q = self.ready.wait(q).unwrap();
        }
    }

    /// A feed is over: drop it (it may panic again while dropped) and count it out.
    fn finish(&self, feed: Box<dyn SizeFeed>) {
        let _ = catch_unwind(AssertUnwindSafe(move || drop(feed)));
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How many threads walk this PC's folders per loader.
const SIZE_THREADS: usize = 2;

type Wake = Arc<dyn Fn() + Send + Sync>;

pub struct Loader {
    jobs: Sender<Job>,
    done: Receiver<Loaded>,
    /// For the totals sent at once to a request that joins a walk.
    done_tx: Sender<Loaded>,
    wake: Wake,
    shared: Arc<Shared>,
    batch: u64,
}

impl Loader {
    /// Start `workers` listing threads (and the size threads). `wake` is called after each
    /// result (to repaint the window). The threads end when the loader is dropped.
    pub fn new(workers: usize, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (jobs, job_rx) = unbounded::<Job>();
        let (done_tx, done) = unbounded::<Loaded>();
        let wake: Wake = Arc::new(wake);
        let shared = Arc::new(Shared {
            book: Mutex::new(Book::default()),
            feeds: Mutex::new(FeedQueue::default()),
            ready: Condvar::new(),
            active: AtomicUsize::new(0),
        });
        for i in 0..workers.max(1) {
            let (rx, tx, wake, shared) = (job_rx.clone(), done_tx.clone(), wake.clone(), shared.clone());
            std::thread::Builder::new()
                .name(format!("list-{i}"))
                .spawn(move || {
                    for job in rx {
                        if !list(&shared, &tx, &wake, job) {
                            return;
                        }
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
        Loader { jobs, done, done_tx, wake, shared, batch: 0 }
    }

    /// Start a new batch of requests (one frame's worth): a fresh request shares only walks
    /// started in the same batch.
    pub fn begin_batch(&mut self) {
        self.batch += 1;
    }

    /// Queue a listing of `req.path` from `source` for tree `tree`. An older request of the same
    /// node no longer gets sizes. While the same folder of `source` is being walked, the request
    /// joins that walk (unless `req.fresh` and it started in an earlier batch).
    pub fn request(&mut self, tree: u32, source: Arc<dyn Source>, req: LoadReq) {
        let key = LoadKey { tree, node: req.node, generation: req.generation };
        let id = Arc::as_ptr(&source) as *const () as usize;
        let mut book = self.shared.book();
        book.latest.insert((tree, req.node), req.generation);
        let found = book.newest.get(&(id, req.path.clone())).copied();
        if let Some(walk) = found
            && let Some(w) = book.walks.get_mut(&walk)
            && (!req.fresh || w.batch == self.batch)
        {
            w.subs.push(key);
            if let Some(dir) = &w.listed {
                // Listed already: the listing and the totals so far, at once.
                let mut events = vec![Event::Listed { result: Ok(dir.clone()), sized: true }];
                events.extend(w.sizes.iter().map(|(name, size)| Event::Size { name: name.clone(), size: *size }));
                for event in events {
                    let _ = self.done_tx.send(Loaded { key, event });
                }
                drop(book);
                (self.wake)();
            }
            return;
        }
        let walk = book.next_walk;
        book.next_walk += 1;
        let w = Walk {
            source: id,
            path: req.path.clone(),
            batch: self.batch,
            subs: vec![key],
            listed: None,
            sizes: Vec::new(),
        };
        book.walks.insert(walk, w);
        book.newest.insert((id, req.path.clone()), walk);
        drop(book);
        self.shared.active.fetch_add(1, Ordering::SeqCst);
        if self.jobs.send(Job { walk, source, path: req.path }).is_err() {
            self.shared.active.fetch_sub(1, Ordering::SeqCst);
            self.shared.book().remove(walk);
        }
    }

    /// The node's request `generation` no longer wants sizes (it was collapsed); its walk stops
    /// unless another request shares it. Its listing still arrives, without sizes.
    pub fn stop(&mut self, tree: u32, node: NodeId, generation: u64) {
        let mut book = self.shared.book();
        if book.latest.get(&(tree, node)) == Some(&generation) {
            book.latest.remove(&(tree, node));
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

/// List one folder for every request of its walk, then start the walk if any of them wants
/// sizes. False once the window is gone.
fn list(shared: &Arc<Shared>, tx: &Sender<Loaded>, wake: &Wake, job: Job) -> bool {
    let (result, feed) = match catch_unwind(AssertUnwindSafe(|| job.source.list_sized(&job.path))) {
        Ok(Ok(l)) => (Ok(l.dir), l.sizes),
        Ok(Err(e)) => (Err(super::fmt::error(&e)), None),
        Err(_) => (Err("목록을 읽다가 내부 오류가 났습니다".to_string()), None),
    };
    let mut book = shared.book();
    let Book { walks, latest, .. } = &mut *book;
    let subs = walks.get(&job.walk).map(|w| w.subs.clone()).unwrap_or_default();
    let sized = feed.is_some() && subs.iter().any(|&k| Book::wants(latest, k));
    let mut sent = true;
    for &key in &subs {
        let event = Event::Listed { result: result.clone(), sized: sized && Book::wants(latest, key) };
        sent &= tx.send(Loaded { key, event }).is_ok();
    }
    let feed = match (feed, result) {
        (Some(feed), Ok(dir)) if sized && sent => {
            let w = walks.get_mut(&job.walk).expect("checked above");
            w.listed = Some(dir);
            w.subs.retain(|&k| Book::wants(latest, k));
            // Counted before the listing is let go, so the loader never looks idle between.
            shared.active.fetch_add(1, Ordering::SeqCst);
            Some(feed)
        }
        (feed, _) => {
            book.remove(job.walk);
            drop(book);
            if let Some(f) = feed {
                let _ = catch_unwind(AssertUnwindSafe(move || drop(f)));
            }
            None
        }
    };
    if let Some(feed) = feed {
        start_walk(shared, tx, wake, FeedJob { walk: job.walk, feed });
    }
    shared.active.fetch_sub(1, Ordering::SeqCst);
    if sent {
        wake();
    }
    sent
}

/// Give a new walk its first turn: a network one on a thread of its own, a disk one first in line.
fn start_walk(shared: &Arc<Shared>, tx: &Sender<Loaded>, wake: &Wake, job: FeedJob) {
    let job = if job.feed.waits_on_network() {
        let slot = Arc::new(Mutex::new(Some(job)));
        let (shared2, tx, wake, slot2) = (shared.clone(), tx.clone(), wake.clone(), slot.clone());
        let spawned = std::thread::Builder::new().name("sizes-net".into()).spawn(move || {
            let Some(mut job) = slot2.lock().unwrap().take() else { return };
            let _background = BackgroundGuard::enter();
            while !shared2.closed() {
                if let Turn::Over = turn(&shared2, &tx, &*wake, job.walk, &mut job.feed) {
                    break;
                }
            }
            shared2.finish(job.feed);
        });
        if spawned.is_ok() {
            return;
        }
        // No thread to be had: take turns with the disk walks.
        let Some(job) = slot.lock().unwrap().take() else { return };
        job
    } else {
        job
    };
    if let Some(job) = shared.queue(job, true) {
        shared.finish(job.feed);
    }
}

enum Turn {
    /// More to come; `waiting` when the feed had nothing new (the other side is busy).
    Again {
        waiting: bool,
    },
    Over,
}

/// One step of walk `walk`: its next event goes to every request that still wants it.
fn turn(
    shared: &Shared,
    tx: &Sender<Loaded>,
    wake: &(dyn Fn() + Send + Sync),
    walk: u64,
    feed: &mut Box<dyn SizeFeed>,
) -> Turn {
    {
        let mut book = shared.book();
        let Book { walks, latest, .. } = &mut *book;
        let Some(w) = walks.get_mut(&walk) else { return Turn::Over };
        w.subs.retain(|&k| Book::wants(latest, k));
        if w.subs.is_empty() {
            // Nobody shows it any more (collapsed, refreshed, another peer).
            book.remove(walk);
            return Turn::Over;
        }
    }
    let ev = catch_unwind(AssertUnwindSafe(|| feed.next())).unwrap_or_else(|_| {
        log::warn!("folder size feed panicked (walk {walk})");
        SizeEvent::End
    });
    let mut book = shared.book();
    let Some(w) = book.walks.get_mut(&walk) else { return Turn::Over };
    let event = match ev {
        SizeEvent::Size(name, size) => {
            match w.sizes.iter_mut().find(|(n, _)| *n == name) {
                Some(slot) => slot.1 = size,
                None => w.sizes.push((name.clone(), size)),
            }
            Event::Size { name, size }
        }
        SizeEvent::Waiting => return Turn::Again { waiting: true },
        SizeEvent::End => Event::SizesEnd,
    };
    let end = event == Event::SizesEnd;
    let sent = book.send(walk, tx, &event);
    if end || !sent {
        book.remove(walk);
    }
    drop(book);
    if sent {
        wake();
    }
    if end || !sent { Turn::Over } else { Turn::Again { waiting: false } }
}

/// Run disk walks a step at a time, in turn, until the loader is dropped. A walk goes back in
/// line after each step, so a long walk only ever holds a thread for one step.
fn size_thread(shared: &Shared, tx: &Sender<Loaded>, wake: &(dyn Fn() + Send + Sync)) {
    let _background = BackgroundGuard::enter();
    while let Some(mut job) = shared.pop() {
        match turn(shared, tx, wake, job.walk, &mut job.feed) {
            Turn::Again { waiting } => {
                if waiting {
                    // Let the other walks have the thread meanwhile.
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                if let Some(job) = shared.queue(job, false) {
                    shared.finish(job.feed);
                }
            }
            Turn::Over => shared.finish(job.feed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::source::{Entry, Listed};
    use std::time::{Duration, Instant};

    /// A feed that reports `name` growing forever, `delay` per step, and counts its drops.
    /// A network one also counts how many of its kind wait at the same time (now, most).
    struct Endless {
        delay: Duration,
        bytes: u64,
        dropped: Arc<AtomicUsize>,
        network: Option<(Arc<AtomicUsize>, Arc<AtomicUsize>)>,
    }
    impl SizeFeed for Endless {
        fn next(&mut self) -> SizeEvent {
            if let Some((now, most)) = &self.network {
                let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(n, Ordering::SeqCst);
            }
            std::thread::sleep(self.delay);
            if let Some((now, _)) = &self.network {
                now.fetch_sub(1, Ordering::SeqCst);
            }
            self.bytes += 1;
            SizeEvent::Size(
                "endless-child".into(),
                DirSize { bytes: self.bytes, files: 1, done: false, partial: false },
            )
        }
        fn waits_on_network(&self) -> bool {
            self.network.is_some()
        }
    }
    impl Drop for Endless {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Sizes known at once (or after `delay` each): `(name, bytes)` each, then the end.
    struct Quick(Vec<(String, u64)>, Duration);
    impl SizeFeed for Quick {
        fn next(&mut self) -> SizeEvent {
            std::thread::sleep(self.1);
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

    /// Paths: `endless…` walk forever (a disk), `net…` forever on the network, `slow-endless`
    /// lists slowly then walks forever, `sized` and `slow-sized` end after two sizes.
    #[derive(Default)]
    struct Fake {
        dropped: Arc<AtomicUsize>,
        /// How often each path was listed with sizes.
        lists: Mutex<HashMap<String, usize>>,
        net_now: Arc<AtomicUsize>,
        net_most: Arc<AtomicUsize>,
    }
    impl Fake {
        fn lists(&self, path: &str) -> usize {
            self.lists.lock().unwrap().get(path).copied().unwrap_or(0)
        }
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
                _ => {
                    if path == "slow-endless" {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    Ok(Dir {
                        entries: vec![Entry { name: format!("{path}-child"), is_dir: true, size: 0, mtime_ns: 0 }],
                        total: 1,
                    })
                }
            }
        }
        fn label(&self) -> String {
            "fake".into()
        }
        fn list_sized(&self, path: &str) -> anyhow::Result<Listed> {
            *self.lists.lock().unwrap().entry(path.to_string()).or_default() += 1;
            let dir = self.list(path)?;
            let endless = |delay, network| {
                Some(Box::new(Endless { delay, bytes: 0, dropped: self.dropped.clone(), network }) as Box<dyn SizeFeed>)
            };
            let two = || vec![("sized-child".to_string(), 7), ("other".to_string(), 9)];
            let sizes: Option<Box<dyn SizeFeed>> = match path {
                "sized" => Some(Box::new(Quick(two(), Duration::ZERO))),
                "slow-sized" => Some(Box::new(Quick(two(), Duration::from_millis(30)))),
                p if p.starts_with("endless") || p == "slow-endless" => endless(Duration::from_millis(40), None),
                p if p.starts_with("net") => {
                    endless(Duration::from_millis(150), Some((self.net_now.clone(), self.net_most.clone())))
                }
                "explode" => Some(Box::new(Explodes)),
                _ => None,
            };
            Ok(Listed { dir, sizes })
        }
    }

    fn req(node: NodeId, generation: u64, path: &str) -> LoadReq {
        LoadReq { node, generation, path: path.into(), fresh: false }
    }

    fn fresh(node: NodeId, generation: u64, path: &str) -> LoadReq {
        LoadReq { fresh: true, ..req(node, generation, path) }
    }

    /// The events of `tree`'s node `node`, in order.
    fn of(got: &[Loaded], tree: u32, node: NodeId) -> Vec<Event> {
        got.iter().filter(|l| l.key.tree == tree && l.key.node == node).map(|l| l.event.clone()).collect()
    }

    fn sizes_of(got: &[Loaded], tree: u32, node: NodeId) -> usize {
        of(got, tree, node).iter().filter(|e| matches!(e, Event::Size { .. })).count()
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
            loader.request(1, src.clone(), req(node, 1, &format!("endless-{node}")));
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
        loader.request(3, src.clone(), req(8, 1, "endless-too"));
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

    fn wait_dropped(fake: &Fake, loader: &Loader, n: usize) {
        let t = Instant::now();
        while fake.dropped.load(Ordering::SeqCst) < n && t.elapsed() < Duration::from_secs(5) {
            loader.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn one_walk_per_folder_for_every_tree_that_asks() {
        let mut loader = Loader::new(2, || {});
        let fake = Arc::new(Fake::default());
        let src: Arc<dyn Source> = fake.clone();
        // The share root, asked for by the tree, the folders pane and the table on connecting.
        for tree in [1, 2, 3] {
            loader.request(tree, src.clone(), req(0, 5, "slow-sized"));
        }
        let got = wait_idle(&loader);
        assert_eq!(fake.lists("slow-sized"), 1, "one listing and one walk");
        let first = of(&got, 1, 0);
        assert!(matches!(first[0], Event::Listed { result: Ok(_), sized: true }), "{first:?}");
        let done = |b| DirSize { bytes: b, files: 2, done: true, partial: false };
        assert_eq!(
            first[1..],
            [
                Event::Size { name: "sized-child".into(), size: done(7) },
                Event::Size { name: "other".into(), size: done(9) },
                Event::SizesEnd,
            ]
        );
        assert_eq!(of(&got, 2, 0), first, "every tree gets every event");
        assert_eq!(of(&got, 3, 0), first);
    }

    #[test]
    fn a_late_request_takes_in_the_walk_with_its_totals_so_far() {
        let mut loader = Loader::new(2, || {});
        let fake = Arc::new(Fake::default());
        let src: Arc<dyn Source> = fake.clone();
        loader.request(1, src.clone(), req(3, 1, "endless"));
        let got = wait_until(&loader, |g| sizes_of(g, 1, 3) >= 3);
        let last = got
            .iter()
            .rev()
            .find_map(|l| match &l.event {
                Event::Size { size, .. } => Some(size.bytes),
                _ => None,
            })
            .unwrap();
        // The folder was expanded; now it is clicked and the table asks for it too.
        loader.begin_batch();
        loader.request(2, src, req(0, 9, "endless"));
        let now = of(&loader.poll(), 2, 0);
        assert!(matches!(now.first(), Some(Event::Listed { result: Ok(_), sized: true })), "{now:?}");
        assert!(
            matches!(now.get(1), Some(Event::Size { size, .. }) if size.bytes >= last),
            "the totals so far, at once: {now:?}"
        );
        assert_eq!(fake.lists("endless"), 1, "no second walk");
        let more = wait_until(&loader, |g| sizes_of(g, 2, 0) >= 2 && sizes_of(g, 1, 3) >= 2);
        assert!(sizes_of(&more, 2, 0) >= 2 && sizes_of(&more, 1, 3) >= 2, "both go on getting sizes");
    }

    #[test]
    fn a_refresh_walks_again_once_for_every_tree_that_refreshes() {
        let mut loader = Loader::new(2, || {});
        let fake = Arc::new(Fake::default());
        let src: Arc<dyn Source> = fake.clone();
        loader.request(1, src.clone(), req(0, 1, "endless"));
        wait_until(&loader, |g| sizes_of(g, 1, 0) >= 2);
        // After a transfer: the tree and the table read the folder again in the same frame.
        loader.begin_batch();
        loader.request(1, src.clone(), fresh(0, 2, "endless"));
        loader.request(3, src, fresh(0, 7, "endless"));
        let got = wait_until(&loader, |g| sizes_of(g, 1, 0) >= 2 && sizes_of(g, 3, 0) >= 2);
        assert_eq!(fake.lists("endless"), 2, "one new walk, shared");
        assert!(got.iter().all(|l| l.key.tree != 1 || l.key.generation == 2), "the old walk is not taken in");
        wait_dropped(&fake, &loader, 1);
        assert_eq!(fake.dropped.load(Ordering::SeqCst), 1, "nobody shows the old walk any more");
    }

    #[test]
    fn every_disk_walk_gets_its_turn() {
        let mut loader = Loader::new(2, || {});
        let src: Arc<dyn Source> = Arc::new(Fake::default());
        // More walks than size threads; the oldest must not wait for the newer ones to end.
        for node in 0..4 {
            loader.request(1, src.clone(), req(node, 1, &format!("endless-{node}")));
            std::thread::sleep(Duration::from_millis(5));
        }
        let got = wait_until(&loader, |g| (0..4).all(|n| sizes_of(g, 1, n) >= 5));
        for n in 0..4 {
            assert!(sizes_of(&got, 1, n) >= 5, "walk {n} had {} turns", sizes_of(&got, 1, n));
        }
    }

    #[test]
    fn network_walks_wait_on_their_own_threads() {
        let mut loader = Loader::new(4, || {});
        let fake = Arc::new(Fake::default());
        let src: Arc<dyn Source> = fake.clone();
        for node in 0..4 {
            loader.request(1, src.clone(), req(node, 1, &format!("net-{node}")));
        }
        let got = wait_until(&loader, |g| (0..4).all(|n| sizes_of(g, 1, n) >= 2));
        assert!((0..4).all(|n| sizes_of(&got, 1, n) >= 2), "every network walk goes on");
        assert_eq!(fake.net_most.load(Ordering::SeqCst), 4, "all four wait at the same time");
        loader.request(1, src, req(9, 1, "sized"));
        let got = wait_until(&loader, |g| of(g, 1, 9).contains(&Event::SizesEnd));
        assert!(of(&got, 1, 9).contains(&Event::SizesEnd), "a disk walk is not held up behind them");
    }

    #[test]
    fn a_collapsed_folder_stops_its_walk_unless_another_tree_shows_it() {
        let mut loader = Loader::new(2, || {});
        let fake = Arc::new(Fake::default());
        let src: Arc<dyn Source> = fake.clone();
        loader.request(1, src.clone(), req(0, 1, "endless"));
        loader.request(2, src, req(4, 1, "endless"));
        wait_until(&loader, |g| sizes_of(g, 1, 0) >= 2 && sizes_of(g, 2, 4) >= 2);
        loader.stop(1, 0, 0);
        loader.stop(1, 0, 1);
        std::thread::sleep(Duration::from_millis(60));
        loader.poll();
        let got = wait_until(&loader, |g| sizes_of(g, 2, 4) >= 3);
        assert_eq!(sizes_of(&got, 1, 0), 0, "the collapsed tree gets no more sizes");
        assert!(sizes_of(&got, 2, 4) >= 3, "the other tree still does");
        assert_eq!(fake.dropped.load(Ordering::SeqCst), 0, "the walk goes on for the other tree");
        loader.stop(2, 4, 1);
        wait_dropped(&fake, &loader, 1);
        assert_eq!(fake.dropped.load(Ordering::SeqCst), 1, "nobody shows it: the walk stops");
        wait_idle(&loader);
    }

    #[test]
    fn a_folder_collapsed_while_listing_gets_its_listing_without_sizes() {
        let mut loader = Loader::new(2, || {});
        let fake = Arc::new(Fake::default());
        let src: Arc<dyn Source> = fake.clone();
        loader.request(1, src, req(0, 1, "slow-endless"));
        loader.stop(1, 0, 1);
        let got = wait_idle(&loader);
        let events = of(&got, 1, 0);
        assert!(matches!(events[..], [Event::Listed { result: Ok(_), sized: false }]), "{events:?}");
        assert_eq!(fake.dropped.load(Ordering::SeqCst), 1, "the walk never started");
    }
}
