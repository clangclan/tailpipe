//! Sender side of a session (spec §4.2, §7).
//!
//! ```text
//! units ─▶ Reader×R ─(16)─▶ Zstd×Z ─(16)─▶ StreamSender×N ─▶ socket
//!            ▲  retransmit requests (NACK, broken stream, stall)
//!            └─ window tokens, returned by BLOCK_ACK on the control thread
//! ```
//!
//! A block's payload is not kept after it is written. Instead every unacknowledged block
//! keeps a small description of its records ([`Seg`]); a retransmission re-reads the
//! source files and rebuilds the block under the same sequence number.

use anyhow::{Context, Result, anyhow, bail, ensure};
use crossbeam_channel::{Receiver, Sender, select};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use xxhash_rust::xxh3::{Xxh3, xxh3_64};

use crate::abort::{self, Abort};
use crate::compress::{Compressor, is_incompressible};
use crate::conflict::{Conflict, OnConflict};
use crate::conns::SendConns;
use crate::control::Control;
use crate::fsio;
use crate::manifest::SourceEntry;
use crate::pool::{Block, SlabPool};
use crate::proto::{
    BLOCK_HDR_LEN, BlockHeader, FileEntry, MANIFEST_BATCH_MAX, Msg, REC_HDR_LEN, SESSION_FID, SessionTotals, action,
    bflag, comp_algo, file_status, rec,
};
use crate::records::{open_data, put_header, put_record};
use crate::session::{Params, Summary, peer_failed, spawn_in};
use crate::telemetry::{Printer, Stats, TcpTracker};
use crate::tune;

/// Maximum sealed-but-unacknowledged blocks (spec §7.2 ring buffer).
const WINDOW: usize = 256;
const COMP_QUEUE: usize = 16;
const SEND_QUEUE: usize = 16;
/// Don't start a chunk in a block with less room than this (unless the file ends).
const MIN_CHUNK: usize = 64 * 1024;
/// Small files are grouped into read units of about this many slabs.
const UNIT_SLABS: u64 = 4;
const STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Block payloads go to the socket in pieces of at most this many bytes.
const IO_SLICE: usize = 256 << 10;
pub(crate) const MAX_NACKS: u32 = 8;
const FINISH_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_ABORT_MSG: usize = 512;

/// One record of a sealed block, enough to rebuild it.
#[derive(Debug, Clone)]
enum Seg {
    Dir { fid: u32 },
    Open { fid: u32, offset: u64 },
    Chunk { fid: u32, offset: u64, len: u32 },
    Commit { fid: u32, hash: u64 },
    Abort { fid: u32, msg: String },
}

struct BlockMeta {
    segs: Vec<Seg>,
    chunk_bytes: u64,
    commits: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fs {
    /// Somewhere between a reader and a socket.
    InPipeline,
    /// Written to data stream `n`, waiting for BLOCK_ACK.
    Sent(u8),
    /// Waiting for a reader to rebuild it.
    Requeued,
}

struct Flight {
    meta: Arc<BlockMeta>,
    state: Fs,
    sent_at: Instant,
    nacks: u32,
    /// A BLOCK_NACK arrived while the block was still `InPipeline` (it can overtake the
    /// stream worker's bookkeeping): resend it as soon as the write is done.
    nack_pending: bool,
}

impl Flight {
    fn new(meta: Arc<BlockMeta>) -> Flight {
        Flight { meta, state: Fs::InPipeline, sent_at: Instant::now(), nacks: 0, nack_pending: false }
    }

    /// The receiver rejected the block. True: requeue it now.
    fn on_nack(&mut self) -> bool {
        match self.state {
            Fs::Sent(_) => {
                self.nacks += 1;
                self.state = Fs::Requeued;
                true
            }
            Fs::InPipeline => {
                self.nacks += 1;
                self.nack_pending = true;
                false
            }
            Fs::Requeued => false,
        }
    }

    /// The block was written to stream `idx`. True: a NACK came first, requeue it now.
    fn on_written(&mut self, idx: u8) -> bool {
        self.sent_at = Instant::now();
        if std::mem::take(&mut self.nack_pending) {
            self.state = Fs::Requeued;
            true
        } else {
            self.state = Fs::Sent(idx);
            false
        }
    }
}

enum Item {
    Dir(u32),
    File { fid: u32, start: u64 },
}

struct Unit {
    items: Vec<Item>,
}

struct Shared<'a> {
    entries: &'a [SourceEntry],
    p: &'a Params,
    pool: Arc<SlabPool>,
    stats: Arc<Stats>,
    inflight: Mutex<HashMap<u64, Flight>>,
    next_seq: AtomicU64,
    readers_done: AtomicUsize,
    /// Files that failed on either side: fid -> reason.
    failures: Mutex<HashMap<u32, String>>,
    socks: Mutex<Vec<Option<TcpStream>>>,
    ab: Abort,
    #[cfg(test)]
    bad_checksum_writes: Mutex<u32>,
}

impl Shared<'_> {
    fn fail(&self, fid: u32, why: String) {
        let mut f = self.failures.lock().unwrap();
        if let std::collections::hash_map::Entry::Vacant(v) = f.entry(fid) {
            log::warn!("{}: {why}", self.rel(fid));
            v.insert(why);
            let is_dir = self.entries.get(fid as usize).is_some_and(|e| e.is_dir());
            Stats::add(if is_dir { &self.stats.dirs_failed } else { &self.stats.files_failed }, 1);
        }
    }

    fn rel(&self, fid: u32) -> &str {
        self.entries.get(fid as usize).map(|e| e.rel.as_str()).unwrap_or("?")
    }

    /// Requeue every block written to stream `idx` that is not yet acknowledged.
    fn requeue_stream(&self, idx: u8, retx: &Sender<u64>) {
        let mut n = 0;
        for (seq, f) in self.inflight.lock().unwrap().iter_mut() {
            if f.state == Fs::Sent(idx) {
                f.state = Fs::Requeued;
                let _ = retx.send(*seq);
                n += 1;
            }
        }
        if n > 0 {
            log::info!("data stream {idx}: {n} unacknowledged blocks queued for retransmission");
        }
    }

    /// Bytes the receiver's kernel acknowledged, summed over the registered data sockets, or
    /// `None` when no socket reports it (an OS without TCP info).
    fn peer_acked(&self) -> Option<u64> {
        let socks = self.socks.lock().unwrap();
        socks.iter().flatten().filter_map(crate::tcpinfo::query).map(|i| i.bytes_acked).reduce(|a, b| a + b)
    }

    fn set_sock(&self, idx: u8, s: &TcpStream) {
        if let Ok(c) = s.try_clone() {
            self.socks.lock().unwrap()[idx as usize] = Some(c);
        }
    }
}

fn handle_file_result(sh_fail: impl Fn(u32, String), file_id: u32, status: u8, message: String) -> Result<()> {
    if file_id == SESSION_FID {
        return Err(peer_failed(&message));
    }
    sh_fail(file_id, format!("{} ({message})", file_status::name(status)));
    Ok(())
}

/// The receiver marked would-be overwrites as `CONFLICT` (we sent `ASK_CONFLICTS`): read its
/// `CONFLICTS`, let `on_conflict` decide, answer with `RESOLVE` and turn every conflict into
/// FULL or SKIP. Returns the file ids skipped by choice.
fn resolve_conflicts(
    ctrl: &Control,
    sh: &Shared,
    entries: &[SourceEntry],
    actions: &mut [(u8, u64)],
    on_conflict: &OnConflict,
) -> Result<HashSet<u32>> {
    let conflicted: Vec<usize> = (0..actions.len()).filter(|&i| actions[i].0 == action::CONFLICT).collect();
    if conflicted.is_empty() {
        return Ok(HashSet::new());
    }
    ensure!(on_conflict.asks(), "unexpected CONFLICT action (this side did not ask for conflicts)");
    let infos = loop {
        match ctrl.recv()? {
            Msg::Conflicts(v) => break v,
            Msg::FileResult { file_id, status, message } => {
                handle_file_result(|f, w| sh.fail(f, w), file_id, status, message)?
            }
            m => bail!("unexpected {} while waiting for the conflict list", m.type_name()),
        }
    };
    let mut list = Vec::with_capacity(infos.len());
    for info in &infos {
        let i = info.file_id as usize;
        ensure!(
            actions.get(i).is_some_and(|a| a.0 == action::CONFLICT),
            "CONFLICTS names a file that is not in conflict"
        );
        let e = &entries[i];
        list.push(Conflict {
            rel: e.rel.clone(),
            src_size: e.size,
            src_mtime_ns: e.mtime_ns,
            dst_size: info.size,
            dst_mtime_ns: info.mtime_ns,
        });
    }
    let overwrite = ctrl.wait_for_local_decision(|| on_conflict.resolve(&list))?;
    let chosen: HashSet<u32> = infos.iter().zip(&overwrite).filter(|(_, ow)| **ow).map(|(c, _)| c.file_id).collect();
    let mut ids: Vec<u32> = chosen.iter().copied().collect();
    ids.sort_unstable();
    ctrl.send(Msg::Resolve(ids))?;
    let mut declined = HashSet::new();
    for i in conflicted {
        let ow = chosen.contains(&(i as u32));
        actions[i] = (if ow { action::FULL } else { action::SKIP }, 0);
        if !ow {
            declined.insert(i as u32);
        }
    }
    Ok(declined)
}

/// Run the sender side of a session whose handshake is done.
pub fn run(
    ctrl: &Control,
    conns: SendConns,
    entries: Vec<SourceEntry>,
    warnings: Vec<String>,
    p: &Params,
    ab: &Abort,
    on_conflict: &OnConflict,
) -> Result<Summary> {
    let started = Instant::now();
    ensure!(entries.len() < SESSION_FID as usize, "too many entries in one session");
    let stats = p.stats.clone();
    stats.streams.store(p.streams as u64, Ordering::Relaxed);
    stats.slab.store(p.slab as u64, Ordering::Relaxed);
    let pool = Arc::new(SlabPool::new(p.t.max_pool_slabs_tx, p.slab));
    let sh = Shared {
        entries: &entries,
        p,
        pool: pool.clone(),
        stats: stats.clone(),
        inflight: Mutex::new(HashMap::new()),
        next_seq: AtomicU64::new(0),
        readers_done: AtomicUsize::new(0),
        failures: Mutex::new(HashMap::new()),
        socks: Mutex::new((0..p.streams).map(|_| None).collect()),
        ab: ab.clone(),
        #[cfg(test)]
        bad_checksum_writes: Mutex::new(p.t.bad_checksum_writes),
    };

    // 1. Manifest.
    let batches: Vec<&[SourceEntry]> =
        if entries.is_empty() { vec![&[]] } else { entries.chunks(MANIFEST_BATCH_MAX).collect() };
    let nbatches = batches.len();
    let mut fid = 0u32;
    for (i, batch) in batches.into_iter().enumerate() {
        let list: Vec<FileEntry> = batch
            .iter()
            .map(|e| {
                let fe = e.to_file_entry(fid);
                fid += 1;
                fe
            })
            .collect();
        ctrl.send(Msg::Manifest { seq: i as u32, is_final: i + 1 == nbatches, entries: list })?;
    }
    // Folders this side could not list are failures of the session, on both sides (§ deviation:
    // a FILE_RESULT may also travel from the sender to the receiver, right after the manifest).
    for (i, e) in entries.iter().enumerate() {
        if let Some(why) = &e.unreadable {
            let status = file_status::IO_ERROR;
            ctrl.send(Msg::FileResult { file_id: i as u32, status, message: why.clone() })?;
            sh.fail(i as u32, format!("{} ({why})", file_status::name(status)));
        }
    }

    // 2. Diff.
    let mut actions: Vec<Option<(u8, u64)>> = vec![None; entries.len()];
    let mut got = 0;
    let mut conflict_deadline = None;
    while got < nbatches {
        let message = match conflict_deadline {
            Some(deadline) => ctrl.recv_during_conflict(deadline)?,
            None => ctrl.recv()?,
        };
        match message {
            Msg::ConflictPending if matches!(conns, SendConns::Inbox(_)) && got == 0 && conflict_deadline.is_none() => {
                conflict_deadline = Some(ctrl.conflict_deadline());
            }
            Msg::Diff { actions: acts, .. } => {
                conflict_deadline = None;
                for a in acts {
                    let e = entries
                        .get(a.file_id as usize)
                        .with_context(|| format!("diff for unknown file id {}", a.file_id))?;
                    ensure!(
                        matches!(a.action, action::SKIP | action::FULL | action::RESUME | action::CONFLICT),
                        "invalid diff action {}",
                        a.action
                    );
                    ensure!(
                        a.action != action::RESUME || a.resume_offset <= e.size,
                        "resume offset beyond end of {}",
                        e.rel
                    );
                    actions[a.file_id as usize] =
                        Some((a.action, if a.action == action::RESUME { a.resume_offset } else { 0 }));
                }
                got += 1;
            }
            Msg::FileResult { file_id, status, message } => {
                handle_file_result(|f, w| sh.fail(f, w), file_id, status, message)?
            }
            m => bail!("unexpected {} during the manifest exchange", m.type_name()),
        }
    }
    let mut actions: Vec<(u8, u64)> = actions
        .into_iter()
        .enumerate()
        .map(|(i, a)| a.ok_or_else(|| anyhow!("receiver sent no decision for {}", entries[i].rel)))
        .collect::<Result<_>>()?;
    let declined = resolve_conflicts(ctrl, &sh, &entries, &mut actions, on_conflict)?;

    // 3. Plan.
    let (units, planned_files, planned_bytes, planned_dirs) = plan(&entries, &actions, p.slab as u64);
    Stats::add(&stats.files_total, planned_files);
    Stats::add(&stats.total_data_bytes, planned_bytes);
    log::info!(
        "[{}] {} entries, {} files ({}) to send, {} dirs to create",
        p.label,
        entries.len(),
        planned_files,
        crate::telemetry::fmt_bytes(planned_bytes),
        planned_dirs
    );

    // 4. Data.
    if !units.is_empty() {
        let printer = Printer::spawn(p.label.clone(), stats.clone(), Some(pool.clone()), p.ui);
        let r = data_phase(ctrl, &sh, &conns, units);
        printer.stop();
        r?;
    }

    // 5. Finish.
    let failed_now =
        sh.failures.lock().unwrap().keys().filter(|&&f| entries.get(f as usize).is_some_and(|e| !e.is_dir())).count()
            as u64;
    ctrl.send(Msg::Finish(SessionTotals {
        files: planned_files.saturating_sub(failed_now),
        raw_bytes: Stats::get(&stats.raw_bytes),
        wire_bytes: Stats::get(&stats.wire_bytes),
    }))?;
    let deadline = Instant::now() + FINISH_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match ctrl.recv_timeout(left)? {
            Some(Msg::Finish(_)) => break,
            Some(Msg::FileResult { file_id, status, message }) => {
                handle_file_result(|f, w| sh.fail(f, w), file_id, status, message)?
            }
            Some(Msg::BlockAck(_)) => {}
            Some(m) => bail!("unexpected {} while finishing", m.type_name()),
            None => bail!("the receiver did not confirm the end of the session within {}s", FINISH_TIMEOUT.as_secs()),
        }
    }

    // 6. Summary.
    let failures = sh.failures.lock().unwrap();
    let mut s = Summary {
        files_total: entries.iter().filter(|e| !e.is_dir()).count() as u64,
        elapsed: started.elapsed(),
        data_bytes: Stats::get(&stats.data_bytes),
        raw_bytes: Stats::get(&stats.raw_bytes),
        wire_bytes: Stats::get(&stats.wire_bytes),
        retransmits: Stats::get(&stats.retransmits),
        warnings,
        ..Default::default()
    };
    for (i, (e, (act, _))) in entries.iter().zip(&actions).enumerate() {
        let failed = failures.contains_key(&(i as u32));
        match (e.is_dir(), *act, failed) {
            (_, _, true) => {}
            (true, action::SKIP, _) => {}
            (true, _, _) => s.dirs_created += 1,
            (false, action::SKIP, _) if declined.contains(&(i as u32)) => s.files_skipped += 1,
            (false, action::SKIP, _) => s.files_up_to_date += 1,
            (false, _, _) => s.files_transferred += 1,
        }
    }
    let mut f: Vec<(u32, &String)> = failures.iter().map(|(k, v)| (*k, v)).collect();
    f.sort_by_key(|x| x.0);
    s.dirs_failed = f.iter().filter(|x| entries.get(x.0 as usize).is_some_and(|e| e.is_dir())).count() as u64;
    s.files_failed = f.len() as u64 - s.dirs_failed;
    s.failures = f.into_iter().map(|(fid, why)| (sh.rel(fid).to_string(), why.clone())).collect();
    Ok(s)
}

/// Build read units: directories first, then large files (largest first, one per unit),
/// then small files grouped by (directory, extension) for better compression.
fn plan(entries: &[SourceEntry], actions: &[(u8, u64)], slab: u64) -> (Vec<Unit>, u64, u64, u64) {
    let mut dirs = Vec::new();
    let mut big = Vec::new();
    let mut small = Vec::new();
    let mut files = 0;
    let mut bytes = 0;
    for (i, (e, &(act, start))) in entries.iter().zip(actions).enumerate() {
        // A folder that could not be listed already failed: do not create it empty.
        if act == action::SKIP || (e.is_dir() && e.unreadable.is_some()) {
            continue;
        }
        let fid = i as u32;
        if e.is_dir() {
            dirs.push(Item::Dir(fid));
            continue;
        }
        files += 1;
        bytes += e.size - start;
        if e.size >= slab {
            big.push((e.size - start, fid, start));
        } else {
            small.push(fid);
        }
    }
    let ndirs = dirs.len() as u64;
    let mut units = Vec::new();
    if !dirs.is_empty() {
        units.push(Unit { items: dirs });
    }
    big.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (_, fid, start) in big {
        units.push(Unit { items: vec![Item::File { fid, start }] });
    }
    let key = |fid: &u32| {
        let rel = entries[*fid as usize].rel.as_str();
        let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        let ext = name.rsplit_once('.').map(|x| x.1).unwrap_or("");
        (dir, ext)
    };
    small.sort_by(|a, b| key(a).cmp(&key(b)));
    let limit = UNIT_SLABS * slab;
    let mut cur = Vec::new();
    let mut cur_bytes = 0;
    for fid in small {
        cur_bytes += entries[fid as usize].size + 64;
        cur.push(Item::File { fid, start: 0 });
        if cur_bytes >= limit {
            units.push(Unit { items: std::mem::take(&mut cur) });
            cur_bytes = 0;
        }
    }
    if !cur.is_empty() {
        units.push(Unit { items: cur });
    }
    (units, files, bytes, ndirs)
}

fn data_phase(ctrl: &Control, sh: &Shared, conns: &SendConns, units: Vec<Unit>) -> Result<()> {
    let p = sh.p;
    let ab = &sh.ab;
    let readers = p.t.reader_threads.min(units.len()).max(1);
    let (unit_tx, unit_rx) = crossbeam_channel::unbounded::<Unit>();
    for u in units {
        unit_tx.send(u).expect("unit channel open");
    }
    drop(unit_tx);
    let (retx_tx, retx_rx) = crossbeam_channel::unbounded::<u64>();
    let (done_tx, done_rx) = crossbeam_channel::bounded::<()>(0);
    let (win_tx, win_rx) = crossbeam_channel::bounded::<()>(WINDOW);
    let (comp_tx, comp_rx) = crossbeam_channel::bounded::<Block>(COMP_QUEUE);
    let (send_tx, send_rx) = crossbeam_channel::bounded::<Block>(SEND_QUEUE);
    // The zstd level every compression worker uses, moved by the adaptive controller.
    let level = AtomicU8::new(p.zstd_level.clamp(1, 22) as u8);
    let compressed = AtomicU64::new(0);
    let (level, compressed) = (&level, &compressed);
    sh.stats.zstd_level.store(level.load(Ordering::Relaxed) as u64, Ordering::Relaxed);
    let (adapt_stop, adapt_stop_rx) = crossbeam_channel::bounded::<()>(0);

    std::thread::scope(|s| -> Result<()> {
        for i in 0..readers {
            let mut r = Reader {
                sh,
                retx: retx_rx.clone(),
                done: done_rx.clone(),
                window: win_tx.clone(),
                out: comp_tx.clone(),
                buf: None,
                len: 0,
                segs: Vec::new(),
                chunk_bytes: 0,
                compressible: 0,
                commits: 0,
                scratch: vec![0u8; 1 << 20],
            };
            let units = unit_rx.clone();
            spawn_in(s, ab, format!("reader-{i}"), move || r.run(&units));
        }
        for i in 0..p.t.zstd_workers {
            let (rx, tx) = (comp_rx.clone(), send_tx.clone());
            spawn_in(s, ab, format!("zstd-{i}"), move || zstd_worker(sh, rx, tx, level, compressed));
        }
        if let Some(max) = p.adaptive_zstd {
            // Computed once per session: what the slab pool lets each queue hold.
            let cap = |queue| queue_capacity(queue, sh.pool.count(), p.streams as usize, readers, p.t.zstd_workers);
            let cq = Watched { rx: comp_rx.clone(), cap: cap(COMP_QUEUE) };
            let sq = Watched { rx: send_rx.clone(), cap: cap(SEND_QUEUE) };
            let stop = adapt_stop_rx.clone();
            spawn_in(s, ab, "zstd-adapt".into(), move || adapt_zstd(sh, max, level, compressed, &cq, &sq, &stop));
        }
        for idx in 0..p.streams {
            let (rx, retx) = (send_rx.clone(), retx_tx.clone());
            spawn_in(s, ab, format!("tx-stream-{idx}"), move || stream_worker(sh, idx, conns, rx, retx));
        }
        drop((comp_tx, comp_rx, send_tx, send_rx, win_tx, done_rx, unit_rx, adapt_stop_rx));

        let r = coordinate(ctrl, sh, &win_rx, &retx_tx, readers);
        drop(adapt_stop);
        if let Err(e) = &r {
            ab.trigger(format!("{e:#}"));
        }
        // Let the readers exit; the queues then drain and each stream ends with EOS.
        drop(done_tx);
        r
    })?;
    if ab.is_set() {
        return Err(ab.err());
    }
    Ok(())
}

/// The data phase is stuck when neither an acknowledgement arrived nor bytes went onto the
/// data connections for longer than `limit` (auto-tune §6.4: a slow link with big blocks
/// keeps writing bytes long before the next ACK).
fn stalled(last_ack: Instant, last_bytes: Instant, now: Instant, limit: Duration) -> bool {
    now.saturating_duration_since(last_ack) > limit && now.saturating_duration_since(last_bytes) > limit
}

/// What the stall check watches besides ACKs: bytes the application handed to the data
/// sockets, and bytes the peer's kernel acknowledged on them. The second keeps moving while
/// the last blocks drain from the socket buffers with no new writes (auto-tune §6.4). Where
/// the OS has no TCP info (`peer_acked` is `None`) only the written bytes count, as before:
/// a block that drains for longer than the stall timeout is then resent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Progress {
    wire: u64,
    peer_acked: Option<u64>,
}

impl Progress {
    fn now(sh: &Shared) -> Progress {
        Progress { wire: Stats::get(&sh.stats.wire_bytes), peer_acked: sh.peer_acked() }
    }

    /// Any change counts, also a drop (a socket was replaced): that is activity, not a stall.
    fn moved(self, prev: Progress) -> bool {
        self != prev
    }
}

/// Control-plane loop of the data phase: ACK/NACK bookkeeping and stall detection.
fn coordinate(ctrl: &Control, sh: &Shared, win_rx: &Receiver<()>, retx: &Sender<u64>, readers: usize) -> Result<()> {
    let limit = sh.p.t.debug_stall_timeout_ms.map_or(STALL_TIMEOUT, Duration::from_millis);
    let mut last_ack = Instant::now();
    let mut last_bytes = last_ack;
    let mut progress = Progress::now(sh);
    let mut acked = 0u64;
    loop {
        if sh.readers_done.load(Ordering::SeqCst) == readers && sh.inflight.lock().unwrap().is_empty() {
            return Ok(());
        }
        match ctrl.recv_timeout(Duration::from_millis(200))? {
            Some(Msg::BlockAck(seqs)) => {
                let mut inf = sh.inflight.lock().unwrap();
                for s in seqs {
                    if let Some(f) = inf.remove(&s) {
                        let _ = win_rx.try_recv();
                        Stats::add(&sh.stats.data_bytes, f.meta.chunk_bytes);
                        Stats::add(&sh.stats.files_done, f.meta.commits as u64);
                        acked += 1;
                    }
                }
                last_ack = Instant::now();
                if let Some(n) = sh.p.t.debug_abort_after_acks
                    && acked >= n
                {
                    bail!("debug: aborting after {acked} acknowledged blocks");
                }
            }
            Some(Msg::BlockNack { seq, reason }) => {
                let mut inf = sh.inflight.lock().unwrap();
                if let Some(f) = inf.get_mut(&seq) {
                    let requeue = f.on_nack();
                    ensure!(f.nacks <= MAX_NACKS, "block {seq} exceeded its {MAX_NACKS} retransmissions");
                    log::warn!("block {seq} rejected by the receiver (reason {reason}); retransmitting");
                    if requeue {
                        let _ = retx.send(seq);
                    }
                }
            }
            Some(Msg::FileResult { file_id, status, message }) => {
                handle_file_result(|f, w| sh.fail(f, w), file_id, status, message)?
            }
            Some(m) => bail!("unexpected {} during the data transfer", m.type_name()),
            None => {}
        }
        let now = Instant::now();
        let p = Progress::now(sh);
        if p.moved(progress) {
            progress = p;
            last_bytes = now;
        }
        if stalled(last_ack, last_bytes, now, limit) {
            let mut stale_streams = HashSet::new();
            let mut n = 0;
            for (seq, f) in sh.inflight.lock().unwrap().iter_mut() {
                if let Fs::Sent(idx) = f.state
                    && f.sent_at.elapsed() > limit
                {
                    f.state = Fs::Requeued;
                    let _ = retx.send(*seq);
                    stale_streams.insert(idx);
                    n += 1;
                }
            }
            if n > 0 {
                log::warn!(
                    "no acknowledgement and no data written or delivered for {}s; resending {n} blocks and reconnecting streams {stale_streams:?}",
                    limit.as_secs()
                );
                let socks = sh.socks.lock().unwrap();
                for idx in stale_streams {
                    if let Some(s) = &socks[idx as usize] {
                        crate::net::shutdown_now(s);
                    }
                }
            }
            (last_ack, last_bytes) = (now, now);
        }
    }
}

struct Reader<'s, 'a> {
    sh: &'s Shared<'a>,
    retx: Receiver<u64>,
    done: Receiver<()>,
    window: Sender<()>,
    out: Sender<Block>,
    buf: Option<Box<[u8]>>,
    len: usize,
    segs: Vec<Seg>,
    chunk_bytes: u64,
    compressible: u64,
    commits: u32,
    scratch: Vec<u8>,
}

enum Ev<T> {
    Retx(u64),
    Item(T),
    Closed,
    Aborted,
}

impl Reader<'_, '_> {
    fn run(&mut self, units: &Receiver<Unit>) -> Result<()> {
        let ab = self.sh.ab.clone();
        loop {
            if let Ok(seq) = self.retx.try_recv() {
                self.rebuild(seq)?;
                continue;
            }
            let ev = select! {
                recv(self.retx) -> m => m.map(Ev::Retx).unwrap_or(Ev::Closed),
                recv(units) -> u => u.map(Ev::Item).unwrap_or(Ev::Closed),
                recv(ab.rx()) -> _ => Ev::Aborted,
            };
            match ev {
                Ev::Retx(seq) => self.rebuild(seq)?,
                Ev::Item(u) => self.unit(u)?,
                Ev::Closed => break,
                Ev::Aborted => return Err(ab.err()),
            }
        }
        self.seal()?;
        self.sh.readers_done.fetch_add(1, Ordering::SeqCst);
        // Keep serving retransmissions until every block is acknowledged.
        loop {
            let ev: Ev<()> = select! {
                recv(self.retx) -> m => m.map(Ev::Retx).unwrap_or(Ev::Closed),
                recv(self.done) -> _ => Ev::Closed,
                recv(ab.rx()) -> _ => Ev::Aborted,
            };
            match ev {
                Ev::Retx(seq) => self.rebuild(seq)?,
                Ev::Item(()) | Ev::Closed => return Ok(()),
                Ev::Aborted => return Err(ab.err()),
            }
        }
    }

    fn unit(&mut self, u: Unit) -> Result<()> {
        for item in u.items {
            match item {
                Item::Dir(fid) => self.put_small(Seg::Dir { fid }, rec::DIR_CREATE, fid, 0, &[])?,
                Item::File { fid, start } => self.file(fid, start)?,
            }
        }
        Ok(())
    }

    /// Make sure a slab is open with at least `need` free bytes.
    fn ensure(&mut self, need: usize) -> Result<()> {
        if self.buf.is_some() && self.sh.p.slab - self.len < need {
            self.seal()?;
        }
        if self.buf.is_none() {
            self.buf = Some(self.sh.pool.acquire(&self.sh.ab)?);
            self.len = 0;
        }
        Ok(())
    }

    fn put_small(&mut self, seg: Seg, rtype: u8, fid: u32, offset: u64, data: &[u8]) -> Result<()> {
        self.ensure(REC_HDR_LEN + data.len())?;
        let buf = self.buf.as_mut().expect("slab open");
        put_record(buf, &mut self.len, rtype, fid, offset, data);
        self.segs.push(seg);
        Ok(())
    }

    fn abort_file(&mut self, fid: u32, why: String) -> Result<()> {
        let msg = truncate(&why, MAX_ABORT_MSG).to_string();
        self.sh.fail(fid, why);
        self.put_small(Seg::Abort { fid, msg: msg.clone() }, rec::FILE_ABORT, fid, 0, msg.as_bytes())
    }

    fn file(&mut self, fid: u32, start: u64) -> Result<()> {
        let e = &self.sh.entries[fid as usize];
        let compressible = !is_incompressible(&e.rel);
        test_hook::run(&e.abs, test_hook::Stage::BeforeOpen);
        let f = match fsio::open_read(&e.abs, e.size) {
            Ok(f) => f,
            Err(err) => return self.abort_file(fid, format!("cannot open source file: {err}")),
        };
        if let Err(why) = unchanged(&f, e) {
            return self.abort_file(fid, why);
        }
        test_hook::run(&e.abs, test_hook::Stage::Opened);
        let mut h = Xxh3::new();
        if start > 0 {
            // Resume: the receiver already has [0, start); hash it without sending it.
            let mut pos = 0;
            while pos < start {
                let n = ((start - pos) as usize).min(self.scratch.len());
                if let Err(err) = fsio::read_exact_at(&f, &mut self.scratch[..n], pos) {
                    return self.abort_file(fid, format!("read error at offset {pos}: {err}"));
                }
                h.update(&self.scratch[..n]);
                pos += n as u64;
            }
        }
        self.put_small(Seg::Open { fid, offset: start }, rec::FILE_OPEN, fid, start, &open_data(e.size, e.mtime_ns))?;
        let mut pos = start;
        while pos < e.size {
            let remaining = e.size - pos;
            self.ensure(REC_HDR_LEN + 1)?;
            let space = self.sh.p.slab - self.len - REC_HDR_LEN;
            if space < MIN_CHUNK && (space as u64) < remaining {
                self.seal()?;
                continue;
            }
            let n = (space as u64).min(remaining) as usize;
            let at = self.len + REC_HDR_LEN;
            let buf = self.buf.as_mut().expect("slab open");
            if let Err(err) = fsio::read_exact_at(&f, &mut buf[at..at + n], pos) {
                return self.abort_file(fid, format!("read error at offset {pos}: {err}"));
            }
            h.update(&buf[at..at + n]);
            put_header(buf, self.len, rec::FILE_CHUNK, fid, pos, n as u32);
            self.len = at + n;
            self.segs.push(Seg::Chunk { fid, offset: pos, len: n as u32 });
            self.chunk_bytes += n as u64;
            if compressible {
                self.compressible += n as u64;
            }
            if e.size >= fsio::FADVISE_THRESHOLD {
                fsio::advise_dontneed(&f, pos, n as u64);
            }
            pos += n as u64;
        }
        // A file that grew, shrank or was rewritten while we read it must never commit.
        if let Err(why) = unchanged(&f, e) {
            return self.abort_file(fid, why);
        }
        let hash = h.digest();
        self.put_small(Seg::Commit { fid, hash }, rec::FILE_COMMIT, fid, e.size, &hash.to_le_bytes())?;
        self.commits += 1;
        Ok(())
    }

    /// Hand the open slab to the compressors under a new sequence number.
    fn seal(&mut self) -> Result<()> {
        let Some(buf) = self.buf.take() else { return Ok(()) };
        if self.segs.is_empty() {
            self.sh.pool.release(buf);
            return Ok(());
        }
        // Wait for a window token; serve retransmissions meanwhile (they already own one).
        let ab = self.sh.ab.clone();
        loop {
            let ev: Ev<()> = select! {
                send(self.window, ()) -> r => if r.is_ok() { Ev::Item(()) } else { Ev::Aborted },
                recv(self.retx) -> m => m.map(Ev::Retx).unwrap_or(Ev::Closed),
                recv(ab.rx()) -> _ => Ev::Aborted,
            };
            match ev {
                Ev::Item(()) => break,
                Ev::Retx(seq) => self.rebuild(seq)?,
                Ev::Closed => {}
                Ev::Aborted => {
                    self.sh.pool.release(buf);
                    return Err(ab.err());
                }
            }
        }
        let seq = self.sh.next_seq.fetch_add(1, Ordering::SeqCst);
        let meta = Arc::new(BlockMeta {
            segs: std::mem::take(&mut self.segs),
            chunk_bytes: self.chunk_bytes,
            commits: self.commits,
        });
        self.sh.inflight.lock().unwrap().insert(seq, Flight::new(meta));
        let mut b = Block::new(buf);
        b.len = self.len;
        b.raw_len = self.len;
        b.seq = seq;
        b.chunk_bytes = self.chunk_bytes;
        b.compressible_bytes = self.compressible;
        self.len = 0;
        self.chunk_bytes = 0;
        self.compressible = 0;
        self.commits = 0;
        abort::send(&self.out, b, &self.sh.ab)
    }

    /// Re-create a lost or rejected block from its description.
    fn rebuild(&mut self, seq: u64) -> Result<()> {
        let meta = {
            let mut inf = self.sh.inflight.lock().unwrap();
            match inf.get_mut(&seq) {
                Some(f) if f.state == Fs::Requeued => {
                    f.state = Fs::InPipeline;
                    f.meta.clone()
                }
                _ => return Ok(()), // acknowledged meanwhile, or already being resent
            }
        };
        let mut buf = self.sh.pool.acquire(&self.sh.ab)?;
        let mut pos = 0usize;
        let mut chunk_bytes = 0u64;
        let mut compressible = 0u64;
        let mut open: Option<(u32, File)> = None;
        for seg in &meta.segs {
            match seg {
                Seg::Dir { fid } => put_record(&mut buf, &mut pos, rec::DIR_CREATE, *fid, 0, &[]),
                Seg::Open { fid, offset } => {
                    let e = &self.sh.entries[*fid as usize];
                    put_record(&mut buf, &mut pos, rec::FILE_OPEN, *fid, *offset, &open_data(e.size, e.mtime_ns));
                }
                Seg::Chunk { fid, offset, len } => {
                    let e = &self.sh.entries[*fid as usize];
                    let n = *len as usize;
                    let at = pos + REC_HDR_LEN;
                    match read_seg(&mut open, *fid, e, &mut buf[at..at + n], *offset) {
                        Ok(()) => {
                            put_header(&mut buf, pos, rec::FILE_CHUNK, *fid, *offset, *len);
                            pos = at + n;
                            chunk_bytes += n as u64;
                            if !is_incompressible(&e.rel) {
                                compressible += n as u64;
                            }
                        }
                        Err(err) => {
                            let why = format!("source changed during retransmission: {err}");
                            let msg = truncate(&why, n.min(MAX_ABORT_MSG)).to_string();
                            self.sh.fail(*fid, why);
                            put_record(&mut buf, &mut pos, rec::FILE_ABORT, *fid, 0, msg.as_bytes());
                        }
                    }
                }
                Seg::Commit { fid, hash } => {
                    let size = self.sh.entries[*fid as usize].size;
                    put_record(&mut buf, &mut pos, rec::FILE_COMMIT, *fid, size, &hash.to_le_bytes());
                }
                Seg::Abort { fid, msg } => put_record(&mut buf, &mut pos, rec::FILE_ABORT, *fid, 0, msg.as_bytes()),
            }
        }
        let mut b = Block::new(buf);
        b.len = pos;
        b.raw_len = pos;
        b.seq = seq;
        b.chunk_bytes = chunk_bytes;
        b.compressible_bytes = compressible;
        b.retransmit = true;
        Stats::add(&self.sh.stats.retransmits, 1);
        abort::send(&self.out, b, &self.sh.ab)
    }
}

fn read_seg(
    open: &mut Option<(u32, File)>,
    fid: u32,
    e: &SourceEntry,
    dst: &mut [u8],
    offset: u64,
) -> std::io::Result<()> {
    if open.as_ref().map(|o| o.0) != Some(fid) {
        let f = fsio::open_read(&e.abs, e.size)?;
        unchanged(&f, e).map_err(std::io::Error::other)?;
        *open = Some((fid, f));
    }
    fsio::read_exact_at(&open.as_ref().expect("just opened").1, dst, offset)
}

/// Fail with "changed during transfer" unless the open source still has the size and mtime
/// the manifest announced.
fn unchanged(f: &File, e: &SourceEntry) -> std::result::Result<(), String> {
    let md = f.metadata().map_err(|err| format!("cannot read source file attributes: {err}"))?;
    let (size, mtime) = (md.len(), fsio::mtime_ns(&md));
    if size != e.size || mtime != e.mtime_ns {
        return Err(format!(
            "changed during transfer (size {} -> {size}, modified {} -> {mtime}); send it again",
            e.size, e.mtime_ns
        ));
    }
    Ok(())
}

/// Lets integration tests change a source file at a precise point of the transfer.
#[doc(hidden)]
pub mod test_hook {
    use std::path::Path;
    use std::sync::{Arc, RwLock};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Stage {
        /// Before the source file is opened for sending.
        BeforeOpen,
        /// After it was opened and checked, before its data is read.
        Opened,
    }

    type Hook = Arc<dyn Fn(&Path, Stage) + Send + Sync>;
    static HOOK: RwLock<Option<Hook>> = RwLock::new(None);

    /// Install (or with `None` remove) the process-wide hook.
    pub fn set(h: Option<Hook>) {
        *HOOK.write().unwrap() = h;
    }

    pub(super) fn run(p: &Path, stage: Stage) {
        let h = HOOK.read().unwrap().clone();
        if let Some(h) = h {
            h(p, stage);
        }
    }
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn zstd_worker(
    sh: &Shared,
    rx: Receiver<Block>,
    tx: Sender<Block>,
    level: &AtomicU8,
    compressed: &AtomicU64,
) -> Result<()> {
    let mut mine = level.load(Ordering::Relaxed);
    let mut c = Compressor::new(mine as i32, sh.pool.buf_len())?;
    while let Some(mut b) = abort::recv(&rx, &sh.ab)? {
        let want = level.load(Ordering::Relaxed);
        if want != mine {
            c.set_level(want as i32)?;
            mine = want;
        }
        let all_incompressible = b.chunk_bytes > 0 && b.compressible_bytes == 0;
        let (d, n) = c.process(&mut b.buf, b.raw_len, all_incompressible)?;
        b.len = n;
        b.flags = if b.retransmit { bflag::RETRANSMIT } else { 0 };
        if d.compressed() {
            compressed.fetch_add(1, Ordering::Relaxed);
            b.flags |= bflag::COMPRESSED;
            b.comp = comp_algo::ZSTD;
        } else {
            b.comp = comp_algo::NONE;
        }
        b.hash = xxh3_64(&b.buf[..n]);
        abort::send(&tx, b, &sh.ab)?;
    }
    Ok(())
}

/// The adaptive controller's decision for the next 2 s (design auto-tune §5), given the
/// average fill of the send queue and of the compression queue (0..=1) over the last 2 s and
/// the blocks compressed in that time. Steps through [`tune::LEVELS`], within `1..=max`.
pub(crate) fn next_level(cur: u8, max: u8, send_fill: f64, comp_fill: f64, compressed_blocks: u64) -> u8 {
    let max = max.max(1);
    let cur = cur.clamp(1, max);
    let next = if send_fill >= 0.75 && compressed_blocks > 0 {
        // Network-bound: spend CPU to send fewer bytes.
        tune::LEVELS.iter().copied().find(|&l| l > cur).map_or(cur, |l| l.min(max))
    } else if send_fill <= 0.25 && comp_fill >= 0.75 {
        // CPU-bound: compress faster.
        tune::LEVELS.iter().rev().copied().find(|&l| l < cur).unwrap_or(1)
    } else {
        cur
    };
    next.clamp(1, max)
}

/// How many blocks a queue of `queue` slots can really hold: every slab not held by a stream
/// worker, a reader or a compression worker, but at most the channel bound and at least 1.
/// With a small pool the channel bound is never reached, so dividing by it would keep the
/// adaptive controller's 75% thresholds out of reach.
pub(crate) fn queue_capacity(queue: usize, pool: usize, streams: usize, readers: usize, workers: usize) -> usize {
    pool.saturating_sub(streams + readers + workers).min(queue).max(1)
}

/// The fill of a queue holding `len` blocks out of `cap` (0..=1; the channel can briefly
/// hold more than the conservative capacity).
pub(crate) fn queue_fill(len: usize, cap: usize) -> f64 {
    (len as f64 / cap.max(1) as f64).min(1.0)
}

/// A queue the adaptive controller samples, with its effective capacity ([`queue_capacity`]).
struct Watched {
    rx: Receiver<Block>,
    cap: usize,
}

impl Watched {
    fn fill(&self) -> f64 {
        queue_fill(self.rx.len(), self.cap)
    }
}

/// The adaptive controller's sampling period and decision period.
const ADAPT_SAMPLE: Duration = Duration::from_millis(100);
const ADAPT_DECIDE: Duration = Duration::from_secs(2);

/// Adaptive zstd (design auto-tune §5): sample both queues every 100 ms, move the shared
/// level every 2 s, until `stop` is closed.
fn adapt_zstd(
    sh: &Shared,
    max: u8,
    level: &AtomicU8,
    compressed: &AtomicU64,
    comp_q: &Watched,
    send_q: &Watched,
    stop: &Receiver<()>,
) -> Result<()> {
    let (mut send_sum, mut comp_sum, mut samples) = (0.0, 0.0, 0u32);
    let mut window_start = Instant::now();
    let mut compressed_before = compressed.load(Ordering::Relaxed);
    loop {
        match stop.recv_timeout(ADAPT_SAMPLE) {
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            _ => return Ok(()),
        }
        if sh.ab.is_set() {
            return Ok(());
        }
        send_sum += send_q.fill();
        comp_sum += comp_q.fill();
        samples += 1;
        if window_start.elapsed() < ADAPT_DECIDE {
            continue;
        }
        let now_compressed = compressed.load(Ordering::Relaxed);
        let cur = level.load(Ordering::Relaxed);
        let n = samples.max(1) as f64;
        let next = next_level(cur, max, send_sum / n, comp_sum / n, now_compressed - compressed_before);
        if next != cur {
            log::debug!(
                "[{}] zstd level {cur} -> {next} (send queue {:.0}%, compression queue {:.0}%)",
                sh.p.label,
                100.0 * send_sum / n,
                100.0 * comp_sum / n
            );
            level.store(next, Ordering::Relaxed);
            sh.stats.zstd_level.store(next as u64, Ordering::Relaxed);
        }
        (send_sum, comp_sum, samples) = (0.0, 0.0, 0);
        compressed_before = now_compressed;
        window_start = Instant::now();
    }
}

/// Write one block: the header, then the payload in pieces of at most [`IO_SLICE`] bytes.
/// `on_piece(sock, n)` runs after each piece with the bytes it put on the wire, so the
/// counters move while a large block is still being written (auto-tune §5).
fn write_block(
    sock: &mut TcpStream,
    b: &Block,
    hash: u64,
    mut on_piece: impl FnMut(&TcpStream, u64),
) -> std::io::Result<()> {
    let h = BlockHeader {
        seq: b.seq,
        flags: b.flags,
        comp: b.comp,
        raw_len: b.raw_len as u32,
        payload_len: b.len as u32,
        hash,
    };
    sock.write_all(&h.encode())?;
    // The header is counted with the first slice (an empty payload is one empty slice).
    let mut extra = BLOCK_HDR_LEN as u64;
    let payload = &b.buf[..b.len];
    for piece in payload.chunks(IO_SLICE) {
        sock.write_all(piece)?;
        on_piece(sock, extra + piece.len() as u64);
        extra = 0;
    }
    if extra > 0 {
        on_piece(sock, extra);
    }
    Ok(())
}

fn stream_worker(sh: &Shared, idx: u8, conns: &SendConns, rx: Receiver<Block>, retx: Sender<u64>) -> Result<()> {
    let mut sock = conns.get(idx, true)?;
    sh.set_sock(idx, &sock);
    let st = &sh.stats;
    let mut tracker = TcpTracker::new();
    let mut written = 0u64;
    while let Some(b) = abort::recv(&rx, &sh.ab)? {
        let hash = b.hash;
        #[cfg(test)]
        let hash = if b.seq == 0 {
            let mut remaining = sh.bad_checksum_writes.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                hash ^ 1
            } else {
                hash
            }
        } else {
            hash
        };
        loop {
            let on_piece = |s: &TcpStream, n: u64| {
                Stats::add(&st.wire_bytes, n);
                tracker.sample(s, st, idx, false);
            };
            match write_block(&mut sock, &b, hash, on_piece) {
                Ok(()) => break,
                Err(e) => {
                    if sh.ab.is_set() {
                        sh.pool.release(b.buf);
                        return Err(sh.ab.err());
                    }
                    log::warn!("data stream {idx} failed ({e}); reconnecting");
                    tracker.sample(&sock, st, idx, true);
                    tracker.reconnected();
                    let _ = sock.shutdown(Shutdown::Both);
                    sh.requeue_stream(idx, &retx);
                    sock = match conns.get(idx, false) {
                        Ok(s) => s,
                        Err(e) => {
                            sh.pool.release(b.buf);
                            return Err(e);
                        }
                    };
                    sh.set_sock(idx, &sock);
                }
            }
        }
        if let Some(f) = sh.inflight.lock().unwrap().get_mut(&b.seq)
            && f.on_written(idx)
        {
            let _ = retx.send(b.seq);
        }
        // Block counters once per block; only the wire counts every resend (per piece, above).
        if !b.retransmit {
            Stats::add(&st.blocks, 1);
            Stats::add(&st.raw_bytes, b.raw_len as u64);
            Stats::add(&st.payload_bytes, b.len as u64);
            if b.flags & bflag::COMPRESSED == 0 {
                Stats::add(&st.bypass_blocks, 1);
            }
        }
        sh.pool.release(b.buf);
        written += 1;
        if idx == 0 && sh.p.t.debug_drop_stream_after == Some(written) {
            log::warn!("debug: dropping data stream 0 after {written} blocks");
            let _ = sock.shutdown(Shutdown::Both);
        }
    }
    let _ = sock.write_all(&BlockHeader::eos().encode());
    let _ = sock.shutdown(Shutdown::Write);
    // The final sample. `rx` only closes after `coordinate` saw every block acknowledged
    // (it returns, the readers then exit, then the compression workers), so the OS counters
    // here already include every byte written above but the end-of-stream header.
    tracker.sample(&sock, st, idx, true);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flight() -> Flight {
        Flight::new(Arc::new(BlockMeta { segs: Vec::new(), chunk_bytes: 0, commits: 0 }))
    }

    #[test]
    fn next_level_steps() {
        // Network-bound (send queue full) and compressing: one step up.
        assert_eq!(next_level(1, 9, 0.9, 0.1, 5), 3);
        assert_eq!(next_level(3, 9, 0.75, 0.0, 1), 6);
        assert_eq!(next_level(6, 9, 1.0, 1.0, 1), 9);
        // CPU-bound (send queue empty, compression queue full): one step down.
        assert_eq!(next_level(9, 9, 0.1, 0.9, 5), 6);
        assert_eq!(next_level(3, 9, 0.25, 0.75, 0), 1);
        // In between: stay.
        assert_eq!(next_level(3, 9, 0.5, 0.9, 5), 3);
        assert_eq!(next_level(3, 9, 0.1, 0.5, 5), 3);
        // Nothing was compressed (incompressible data): raising the level is pointless.
        assert_eq!(next_level(1, 9, 1.0, 0.0, 0), 1);
        // The cap.
        assert_eq!(next_level(9, 9, 1.0, 0.0, 5), 9);
        assert_eq!(next_level(3, 5, 1.0, 0.0, 5), 5);
        assert_eq!(next_level(5, 5, 1.0, 0.0, 5), 5);
        assert_eq!(next_level(6, 3, 0.5, 0.5, 5), 3);
        // The floor.
        assert_eq!(next_level(1, 9, 0.0, 1.0, 5), 1);
        assert_eq!(next_level(0, 9, 0.5, 0.5, 0), 1);
        assert_eq!(next_level(1, 0, 1.0, 0.0, 5), 1);
        // A level between the steps moves to the neighbouring step.
        assert_eq!(next_level(5, 19, 1.0, 0.0, 5), 6);
        assert_eq!(next_level(12, 19, 0.0, 1.0, 5), 9);
        assert_eq!(next_level(12, 19, 1.0, 0.0, 5), 12);
    }

    #[test]
    fn queue_capacity_is_what_the_pool_leaves() {
        // Plenty of slabs: the channel bound.
        assert_eq!(queue_capacity(16, 64, 4, 2, 4), 16);
        // Pool 16, 6 streams, 2 readers, 7 workers: one slab is left for the queues.
        assert_eq!(queue_capacity(16, 16, 6, 2, 7), 1);
        assert_eq!(queue_capacity(16, 20, 6, 2, 7), 5);
        // Never below one (and never a division by zero).
        assert_eq!(queue_capacity(16, 8, 8, 2, 8), 1);
        assert_eq!(queue_fill(3, 0), 1.0);
    }

    #[test]
    fn full_effective_send_queue_raises_the_level() {
        // With these parameters the 16-slot send queue can never be 75% full; filled to
        // what the pool allows, it counts as full and the level goes up.
        let cap = queue_capacity(SEND_QUEUE, 16, 6, 2, 7);
        assert_eq!(queue_fill(cap, cap), 1.0);
        assert_eq!(next_level(1, 9, queue_fill(cap, cap), 0.0, 5), 3);
        // More blocks in the channel than the conservative capacity: still just full.
        assert_eq!(queue_fill(10, cap), 1.0);
        // Empty send queue, full effective compression queue: the level goes down.
        let ccap = queue_capacity(COMP_QUEUE, 16, 6, 2, 7);
        assert_eq!(next_level(6, 9, queue_fill(0, cap), queue_fill(ccap, ccap), 5), 3);
    }

    #[test]
    fn nack_before_the_write_is_recorded_resends_once_written() {
        // The receiver's NACK overtakes the stream worker's bookkeeping.
        let mut f = flight();
        assert!(!f.on_nack(), "still in the pipeline: nothing to requeue yet");
        assert_eq!((f.nacks, f.state), (1, Fs::InPipeline));
        assert!(f.on_written(2), "the pending NACK requeues the block right after the write");
        assert_eq!(f.state, Fs::Requeued);
        // The resend is written normally afterwards.
        f.state = Fs::InPipeline;
        assert!(!f.on_written(1));
        assert_eq!(f.state, Fs::Sent(1));
        // A NACK for a sent block requeues it at once.
        assert!(f.on_nack());
        assert_eq!((f.nacks, f.state), (2, Fs::Requeued));
        // A second NACK while it waits for a reader changes nothing.
        assert!(!f.on_nack());
        assert_eq!(f.nacks, 2);
    }

    #[test]
    fn stall_check_counts_written_bytes() {
        let limit = Duration::from_secs(60);
        let t0 = Instant::now();
        let now = t0 + Duration::from_secs(100);
        // No ACK for 100 s, but bytes went out 10 s ago: a slow link, not a stall.
        assert!(!stalled(t0, now - Duration::from_secs(10), now, limit));
        // A recent ACK alone is progress too.
        assert!(!stalled(now - Duration::from_secs(5), t0, now, limit));
        // Neither for longer than the limit: stalled.
        assert!(stalled(t0, t0 + Duration::from_secs(30), now, limit));
        // Exactly at the limit is not yet a stall.
        assert!(!stalled(now - limit, now - limit, now, limit));
    }

    #[test]
    fn draining_socket_buffers_are_progress() {
        let p = |wire, peer_acked| Progress { wire, peer_acked };
        // The tail of a slow transfer: nothing new written, the peer acknowledges more.
        assert!(p(100, Some(60)).moved(p(100, Some(40))));
        // Written bytes alone still count.
        assert!(p(200, Some(40)).moved(p(100, Some(40))));
        // Nothing moved: no progress (retransmissions to a dead peer do not count, since
        // they do not move `bytes_acked`).
        assert!(!p(100, Some(40)).moved(p(100, Some(40))));
        // No TCP info: only written bytes, as before.
        assert!(!p(100, None).moved(p(100, None)));
        assert!(p(101, None).moved(p(100, None)));
        // A replaced socket restarts its counter: activity, not a stall.
        assert!(p(100, Some(0)).moved(p(100, Some(40))));
    }
}
