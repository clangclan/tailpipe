//! The transfer queue: one job per chosen item, run one at a time per peer on background
//! threads. The window only reads snapshots ([`Queue::jobs`]) and answers conflict questions.

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, select, unbounded};

use crate::abort::Abort;
use crate::client::{self, Options};
use crate::config::Config;
use crate::conflict::{CANCELLED, Conflict, OnConflict, Resolver};
use crate::session::Summary;
use crate::telemetry::{Stats, Ui};

/// How long a job keeps retrying, from the first "busy" answer, while the peer says it is busy.
const BUSY_RETRY: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// This PC → peer.
    Push,
    /// Peer → this PC.
    Pull,
}

/// What to move. Push: `local` (a file or folder) into the peer folder `remote` ("" = share
/// root). Pull: the peer item `remote` into the local folder `local`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSpec {
    pub dir: Direction,
    pub host: String,
    pub host_label: String,
    pub local: PathBuf,
    pub remote: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobState {
    Waiting,
    Connecting,
    /// Waiting for the user to decide same-name files.
    NeedsAnswer,
    Running,
    Done,
    /// Finished, but some files failed (see [`JobView::failures`]).
    PartlyFailed,
    Failed(String),
    Cancelled,
}

impl JobState {
    pub fn is_finished(&self) -> bool {
        matches!(self, JobState::Done | JobState::PartlyFailed | JobState::Failed(_) | JobState::Cancelled)
    }
}

/// A job as the window draws it.
#[derive(Debug, Clone)]
pub struct JobView {
    pub id: u64,
    pub spec: JobSpec,
    pub state: JobState,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub files_done: u64,
    pub files_total: u64,
    /// Bytes per second, smoothed over about a second.
    pub speed: f64,
    pub eta: Option<Duration>,
    /// Shared with the queue: never copied per frame.
    pub summary: Option<Arc<Summary>>,
}

impl JobView {
    /// `(relative path, reason)` of files that failed.
    pub fn failures(&self) -> &[(String, String)] {
        self.summary.as_deref().map_or(&[], |s| s.failures.as_slice())
    }

    /// 0.0–1.0, by bytes.
    pub fn fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            if self.state == JobState::Done { 1.0 } else { 0.0 }
        } else {
            (self.done_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

/// A job's same-name files, waiting for the user. Send the answer on `reply`:
/// `Ok(v)` overwrites `conflicts[i]` where `v[i]`, `Err(_)` cancels the job.
#[derive(Debug, Clone)]
pub struct ConflictAsk {
    pub job: u64,
    pub host_label: String,
    pub dir: Direction,
    pub conflicts: Vec<Conflict>,
    pub reply: Sender<Result<Vec<bool>, String>>,
}

/// A job that ended, in the order they ended (`seq` counts from 1).
#[derive(Debug, Clone)]
pub struct Finished {
    pub seq: u64,
    pub id: u64,
    pub spec: JobSpec,
    pub state: JobState,
}

struct Rec {
    id: u64,
    /// Jobs queued by one user action share a batch.
    batch: u64,
    spec: JobSpec,
    state: JobState,
    stats: Arc<Stats>,
    abort: Abort,
    cancelled: bool,
    summary: Option<Arc<Summary>>,
    meter: Meter,
}

impl Rec {
    /// The job as the window draws it, with its progress read now.
    fn view(&mut self) -> JobView {
        let done_bytes = Stats::get(&self.stats.data_bytes);
        let total_bytes = Stats::get(&self.stats.total_data_bytes);
        let files_total = Stats::get(&self.stats.files_total);
        let mut state = self.state.clone();
        if state == JobState::Connecting && (files_total > 0 || total_bytes > 0) {
            state = JobState::Running;
        }
        let speed = if state == JobState::Running { self.meter.sample(done_bytes) } else { 0.0 };
        let eta = (speed > 1.0 && total_bytes > done_bytes)
            .then(|| Duration::from_secs_f64((total_bytes - done_bytes) as f64 / speed));
        JobView {
            id: self.id,
            spec: self.spec.clone(),
            state,
            done_bytes,
            total_bytes,
            files_done: Stats::get(&self.stats.files_done),
            files_total,
            speed,
            eta,
            summary: self.summary.clone(),
        }
    }

    /// Its progress moves without the queue being told.
    fn is_live(&self) -> bool {
        matches!(self.state, JobState::Connecting | JobState::Running | JobState::NeedsAnswer)
    }
}

/// The last [`Queue::jobs`] answer, rebuilt only when the queue changed.
#[derive(Default)]
struct Snapshot {
    rev: u64,
    views: Arc<Vec<JobView>>,
    /// Indexes of jobs whose progress is re-read every time.
    live: Vec<usize>,
}

/// Bytes-per-second, smoothed with a one-second time constant.
#[derive(Default)]
struct Meter {
    last: Option<(Instant, u64)>,
    rate: f64,
}

impl Meter {
    fn sample(&mut self, done: u64) -> f64 {
        let now = Instant::now();
        match self.last {
            None => self.last = Some((now, done)),
            Some((t, b)) => {
                let dt = now.duration_since(t).as_secs_f64();
                if dt >= 0.2 {
                    let inst = done.saturating_sub(b) as f64 / dt;
                    let a = 1.0 - (-dt).exp();
                    self.rate = if self.rate == 0.0 { inst } else { self.rate + a * (inst - self.rate) };
                    self.last = Some((now, done));
                }
            }
        }
        self.rate
    }
}

#[derive(Default)]
struct State {
    next_id: u64,
    jobs: Vec<Rec>,
    pending: HashMap<String, VecDeque<u64>>,
    /// Hosts with a running worker thread.
    workers: HashSet<String>,
    finished: Vec<Finished>,
    /// Kept until the graph takes its next sample, even if the user clears the queue.
    final_counters: Vec<(u64, bool, crate::telemetry::Snapshot)>,
    finish_seq: u64,
    closing: bool,
    next_batch: u64,
    /// "Overwrite all" (true) or "skip all" (false), applied to the rest of a batch.
    batch_answers: HashMap<u64, bool>,
    /// Counts changes to `jobs` (other than progress), so [`Queue::jobs`] rebuilds only then.
    rev: u64,
    snap: Snapshot,
}

impl State {
    /// `id`'s record, to change it.
    fn rec(&mut self, id: u64) -> Option<&mut Rec> {
        self.rev += 1;
        self.jobs.iter_mut().find(|r| r.id == id)
    }

    /// The answer the user chose for the rest of `id`'s batch, if any.
    fn batch_answer(&mut self, id: u64) -> Option<bool> {
        let batch = self.rec(id)?.batch;
        self.batch_answers.get(&batch).copied()
    }

    fn finish(&mut self, id: u64, state: JobState) {
        self.rev += 1;
        let Some(r) = self.jobs.iter_mut().find(|r| r.id == id) else { return };
        r.state = state.clone();
        self.final_counters.push((id, r.spec.dir == Direction::Push, r.stats.snapshot()));
        self.finish_seq += 1;
        self.finished.push(Finished { seq: self.finish_seq, id, spec: r.spec.clone(), state });
    }
}

struct Inner {
    cfg: Box<dyn Fn() -> Config + Send + Sync>,
    wake: Box<dyn Fn() + Send + Sync>,
    state: Mutex<State>,
    ask_tx: Sender<ConflictAsk>,
    ask_rx: Receiver<ConflictAsk>,
    /// The measurement store automatic mode reads ([`Queue::set_tuning_store`]).
    tuning_store: Mutex<PathBuf>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_state(&self, id: u64, s: JobState) {
        if let Some(r) = self.lock().rec(id) {
            r.state = s;
        }
        (self.wake)();
    }
}

pub struct Queue {
    inner: Arc<Inner>,
}

fn worker(inner: Arc<Inner>, host: String) {
    loop {
        let id = {
            let mut st = inner.lock();
            let next = if st.closing { None } else { st.pending.get_mut(&host).and_then(VecDeque::pop_front) };
            match next {
                Some(id) => id,
                None => {
                    st.workers.remove(&host);
                    drop(st);
                    (inner.wake)();
                    return;
                }
            }
        };
        let ran = catch_unwind(AssertUnwindSafe(|| run_job(&inner, id)));
        if ran.is_err() {
            inner.lock().finish(id, JobState::Failed("전송 중 내부 오류가 났습니다.".into()));
            (inner.wake)();
        }
    }
}

/// A store path that names no file: `client::Options.tuning_store = None` would read the
/// user's real store, which a queue without one (tests) must not.
fn no_store() -> PathBuf {
    std::env::temp_dir().join("tailpipe-no-tuning-store").join("none.json")
}

fn run_job(inner: &Arc<Inner>, id: u64) {
    let (spec, stats, abort) = {
        let mut st = inner.lock();
        let Some(r) = st.rec(id) else { return };
        if r.state != JobState::Waiting {
            return;
        }
        r.state = JobState::Connecting;
        (r.spec.clone(), r.stats.clone(), r.abort.clone())
    };
    (inner.wake)();
    let cfg = (inner.cfg)();
    let resolver: Resolver = {
        let (inner, abort, label, dir) = (inner.clone(), abort.clone(), spec.host_label.clone(), spec.dir);
        Arc::new(move |c: &[Conflict]| {
            if let Some(overwrite) = inner.lock().batch_answer(id) {
                return Ok(vec![overwrite; c.len()]);
            }
            let (tx, rx) = bounded(1);
            inner.set_state(id, JobState::NeedsAnswer);
            let ask = ConflictAsk { job: id, host_label: label.clone(), dir, conflicts: c.to_vec(), reply: tx };
            if inner.ask_tx.send(ask).is_err() {
                return Err(CANCELLED.to_string());
            }
            (inner.wake)();
            let answer = select! {
                recv(rx) -> r => r.unwrap_or_else(|_| Err(CANCELLED.to_string())),
                // An internal stop (the connection failed) keeps its own reason.
                recv(abort.rx()) -> _ => Err(abort.reason().unwrap_or_else(|| CANCELLED.to_string())),
            };
            inner.set_state(id, JobState::Connecting);
            answer
        })
    };
    let opts = Options {
        ui: Some(Ui::Quiet),
        stats: Some(stats),
        abort: Some(abort.clone()),
        on_conflict: OnConflict::Ask(resolver),
        busy_retry: Some(BUSY_RETRY),
        // Always a path: `None` would mean the default store even in tests.
        tuning_store: Some(inner.tuning_store.lock().unwrap_or_else(|e| e.into_inner()).clone()),
        ..Default::default()
    };
    let local = spec.local.to_string_lossy().into_owned();
    let res = match spec.dir {
        Direction::Push => client::push(&cfg, &local, &spec.host, &spec.remote, &opts),
        Direction::Pull => client::pull(&cfg, &spec.host, &spec.remote, &local, &opts),
    };
    let mut st = inner.lock();
    // Only the user's cancel (or the window closing) is "cancelled"; the session's own abort
    // after a failure (peer gone, connection lost) is a failure.
    let cancelled = st.rec(id).is_some_and(|r| r.cancelled) || abort.reason().as_deref() == Some(CANCELLED);
    let state = match res {
        Ok(s) => {
            let ok = s.ok();
            if let Some(r) = st.rec(id) {
                r.summary = Some(Arc::new(s));
            }
            if ok { JobState::Done } else { JobState::PartlyFailed }
        }
        Err(e) if cancelled || format!("{e:#}").contains(CANCELLED) => JobState::Cancelled,
        Err(e) => {
            log::warn!("transfer {id} failed: {e:#}");
            JobState::Failed(super::fmt::error(&e))
        }
    };
    st.finish(id, state);
    drop(st);
    (inner.wake)();
}

impl Queue {
    /// `cfg` is read when a job starts (so settings changes apply to later jobs);
    /// `wake` is called whenever something changes (to repaint the window).
    pub fn new(cfg: impl Fn() -> Config + Send + Sync + 'static, wake: impl Fn() + Send + Sync + 'static) -> Queue {
        let (ask_tx, ask_rx) = unbounded();
        let inner = Inner {
            cfg: Box::new(cfg),
            wake: Box::new(wake),
            state: Mutex::new(State { next_id: 1, ..State::default() }),
            ask_tx,
            ask_rx,
            tuning_store: Mutex::new(no_store()),
        };
        Queue { inner: Arc::new(inner) }
    }

    /// Queue one job (a batch of its own).
    pub fn add(&self, spec: JobSpec) -> u64 {
        self.add_batch(vec![spec])[0]
    }

    /// Queue the jobs of one user action as one batch (see [`Queue::apply_to_rest`]).
    pub fn add_batch(&self, specs: Vec<JobSpec>) -> Vec<u64> {
        let batch = {
            let mut st = self.inner.lock();
            st.next_batch += 1;
            st.next_batch
        };
        let ids = specs.into_iter().map(|s| self.add_to(batch, s)).collect();
        (self.inner.wake)();
        ids
    }

    fn add_to(&self, batch: u64, spec: JobSpec) -> u64 {
        let mut st = self.inner.lock();
        let id = st.next_id;
        st.next_id += 1;
        let host = spec.host.clone();
        st.rev += 1;
        st.jobs.push(Rec {
            id,
            batch,
            spec,
            state: JobState::Waiting,
            stats: Arc::new(Stats::default()),
            abort: Abort::new(),
            cancelled: false,
            summary: None,
            meter: Meter::default(),
        });
        if st.closing {
            st.finish(id, JobState::Cancelled);
        } else {
            st.pending.entry(host.clone()).or_default().push_back(id);
            if st.workers.insert(host.clone()) {
                let (inner, h) = (self.inner.clone(), host.clone());
                let spawned = std::thread::Builder::new().name(format!("queue-{host}")).spawn(move || worker(inner, h));
                if spawned.is_err() {
                    st.workers.remove(&host);
                    st.finish(id, JobState::Failed("작업 스레드를 만들 수 없습니다.".into()));
                }
            }
        }
        id
    }

    /// True if `job`'s batch has other jobs that have not finished (so a same-name answer
    /// could apply to them too).
    pub fn batch_has_more(&self, job: u64) -> bool {
        let mut st = self.inner.lock();
        let Some(batch) = st.rec(job).map(|r| r.batch) else { return false };
        st.jobs.iter().any(|r| r.batch == batch && r.id != job && !r.state.is_finished())
    }

    /// Answer every later same-name question of `job`'s batch with "overwrite all"
    /// (`overwrite`) or "skip all", without asking.
    pub fn apply_to_rest(&self, job: u64, overwrite: bool) {
        let mut st = self.inner.lock();
        if let Some(batch) = st.rec(job).map(|r| r.batch) {
            st.batch_answers.insert(batch, overwrite);
        }
    }

    pub fn cancel(&self, id: u64) {
        let mut st = self.inner.lock();
        let Some(r) = st.rec(id) else { return };
        if r.state.is_finished() {
            return;
        }
        r.cancelled = true;
        r.abort.trigger(CANCELLED);
        if r.state == JobState::Waiting {
            let host = r.spec.host.clone();
            if let Some(q) = st.pending.get_mut(&host) {
                q.retain(|&j| j != id);
            }
            st.finish(id, JobState::Cancelled);
        }
        drop(st);
        (self.inner.wake)();
    }

    /// Forget finished jobs.
    pub fn clear_finished(&self) {
        let mut st = self.inner.lock();
        st.jobs.retain(|r| !r.state.is_finished());
        let live_batches: HashSet<_> = st.jobs.iter().map(|r| r.batch).collect();
        st.batch_answers.retain(|batch, _| live_batches.contains(batch));
        st.rev += 1;
        drop(st);
        (self.inner.wake)();
    }

    /// The jobs as the window draws them. Rebuilt only when the queue changed; otherwise the
    /// same list comes back, with the progress of running jobs read again.
    pub fn jobs(&self) -> Arc<Vec<JobView>> {
        let mut guard = self.inner.lock();
        let st = &mut *guard;
        if st.snap.rev != st.rev || st.snap.views.len() != st.jobs.len() {
            let views = st.jobs.iter_mut().map(Rec::view).collect();
            let live = st.jobs.iter().enumerate().filter(|(_, r)| r.is_live()).map(|(i, _)| i).collect();
            st.snap = Snapshot { rev: st.rev, views: Arc::new(views), live };
        } else if !st.snap.live.is_empty() {
            let Snapshot { views, live, .. } = &mut st.snap;
            let views = Arc::make_mut(views);
            for &i in live.iter() {
                views[i] = st.jobs[i].view();
            }
        }
        st.snap.views.clone()
    }

    /// Read measurements for automatic mode from `path` in jobs that start from now on; `None`
    /// reads none (every host is unmeasured). A new queue reads none.
    pub fn set_tuning_store(&self, path: Option<PathBuf>) {
        *self.inner.tuning_store.lock().unwrap_or_else(|e| e.into_inner()) = path.unwrap_or_else(no_store);
    }

    /// Job `id`'s counters, finished or not (tests).
    pub fn stats(&self, id: u64) -> Option<crate::telemetry::Snapshot> {
        let mut st = self.inner.lock();
        st.rec(id).map(|r| r.stats.snapshot())
    }

    /// The counters of every job that is connecting or running, for the 전송 현황 window.
    pub fn live_stats(&self) -> Vec<(u64, JobSpec, crate::telemetry::Snapshot)> {
        Self::live_counters(&self.inner.lock())
    }

    fn live_counters(st: &State) -> Vec<(u64, JobSpec, crate::telemetry::Snapshot)> {
        st.jobs
            .iter()
            .filter(|r| matches!(r.state, JobState::Connecting | JobState::Running))
            .map(|r| (r.id, r.spec.clone(), r.stats.snapshot()))
            .collect()
    }

    pub(super) fn has_final_counters(&self) -> bool {
        !self.inner.lock().final_counters.is_empty()
    }

    /// Read final and live counters under the same lock, so a completion cannot be skipped
    /// between the two reads or counted twice.
    pub fn sample_history(
        &self,
        history: &mut super::history::History,
        now: Instant,
    ) -> Vec<(u64, JobSpec, crate::telemetry::Snapshot)> {
        let mut st = self.inner.lock();
        let live = Self::live_counters(&st);
        history.start_clock(now);
        if !history.due(now) {
            return live;
        }
        let mut feed = std::mem::take(&mut st.final_counters);
        drop(st);
        feed.extend(live.iter().map(|(id, spec, stats)| (*id, spec.dir == Direction::Push, *stats)));
        history.update(now, &feed);
        live
    }

    /// Jobs waiting for a same-name answer.
    pub fn waiting_for_answer(&self) -> HashSet<u64> {
        let st = self.inner.lock();
        st.jobs.iter().filter(|r| r.state == JobState::NeedsAnswer).map(|r| r.id).collect()
    }

    /// The next conflict question, if a job is waiting for one.
    pub fn take_question(&self) -> Option<ConflictAsk> {
        self.inner.ask_rx.try_recv().ok()
    }

    /// Jobs that ended after the one numbered `mark`. Passing `mark` says the ones up to it
    /// were read, so they are forgotten (callers only move their mark forward).
    pub fn finished_since(&self, mark: u64) -> Vec<Finished> {
        let mut st = self.inner.lock();
        st.finished.retain(|f| f.seq > mark);
        st.finished.clone()
    }

    /// True while a job is waiting or running.
    pub fn busy(&self) -> bool {
        let st = self.inner.lock();
        !st.workers.is_empty() || st.jobs.iter().any(|r| !r.state.is_finished())
    }

    /// Cancel everything and wait up to `wait` for the transfers to stop.
    /// Returns false if some are still running.
    pub fn shutdown(&self, wait: Duration) -> bool {
        let ids: Vec<u64> = {
            let mut st = self.inner.lock();
            st.closing = true;
            st.jobs.iter().filter(|r| !r.state.is_finished()).map(|r| r.id).collect()
        };
        for id in ids {
            self.cancel(id);
        }
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if self.inner.lock().workers.is_empty() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.inner.lock().workers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(i: usize) -> JobSpec {
        JobSpec {
            dir: Direction::Push,
            host: format!("100.64.0.{}", i % 7),
            host_label: "pc".into(),
            local: PathBuf::from(format!(r"C:\data\{i}")),
            remote: String::new(),
        }
    }

    #[test]
    fn thousands_of_unchanged_jobs_are_listed_without_rebuilding() {
        let q = Queue::new(Config::default, || {});
        // A closing queue ends new jobs at once, without starting transfers.
        assert!(q.shutdown(Duration::from_secs(1)));
        let ids = q.add_batch((0..5000).map(spec).collect());
        let a = q.jobs();
        assert_eq!(a.len(), 5000);
        assert!(a.iter().all(|j| j.state == JobState::Cancelled));
        assert!(Arc::ptr_eq(&a, &q.jobs()), "nothing changed: the same list");

        q.add(spec(9));
        let b = q.jobs();
        assert!(!Arc::ptr_eq(&a, &b) && b.len() == 5001, "a change rebuilds it");

        let fin = q.finished_since(0);
        assert_eq!(fin.len(), 5001);
        assert_eq!(fin[0].id, ids[0]);
        let last = fin.last().unwrap().seq;
        assert!(q.finished_since(last).is_empty());
        assert!(q.inner.lock().finished.is_empty(), "read entries are forgotten");

        q.clear_finished();
        assert!(q.jobs().is_empty());
    }

    #[test]
    fn a_connecting_job_shows_progress_without_a_change() {
        let q = Queue::new(Config::default, || {});
        let mut st = q.inner.lock();
        st.jobs.push(Rec {
            id: 1,
            batch: 1,
            spec: spec(1),
            state: JobState::Connecting,
            stats: Arc::new(Stats::default()),
            abort: Abort::new(),
            cancelled: false,
            summary: None,
            meter: Meter::default(),
        });
        st.rev += 1;
        let stats = st.jobs[0].stats.clone();
        drop(st);
        assert_eq!(q.jobs()[0].state, JobState::Connecting);
        stats.data_bytes.store(42, std::sync::atomic::Ordering::Relaxed);
        let live = q.live_stats();
        assert_eq!(live.len(), 1);
        assert_eq!((live[0].0, live[0].2.data_bytes), (1, 42));
        stats.files_total.store(3, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(q.jobs()[0].state, JobState::Running, "progress is read again without a change");
        q.inner.lock().finish(1, JobState::Done);
        assert_eq!(q.jobs()[0].state, JobState::Done);
        assert!(q.live_stats().is_empty(), "a finished job is not live");
        assert_eq!(q.waiting_for_answer().len(), 0);
    }
}
