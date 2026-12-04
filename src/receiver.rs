//! Receiver side of a session (spec §4.2, §6, §7).
//!
//! ```text
//! socket ─▶ StreamReader (one per connection) ─(24)─▶ Verify+Zstd×Z ─(32)─▶ DiskWriter×D ─▶ BLOCK_ACK
//! ```
//!
//! Every file's state is created from the manifest, so records may arrive in any order.
//! Chunks are hashed in file order as soon as the written prefix becomes contiguous
//! (re-reading from the page cache when a later chunk landed first), and large files
//! leave a checkpoint every 64 MiB so an interrupted transfer can resume.

use anyhow::{Context, Result, bail, ensure};
use crossbeam_channel::{Receiver, Sender, select};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use xxhash_rust::xxh3::{Xxh3, xxh3_64};

use crate::abort::{self, Abort};
use crate::compress::Decompressor;
use crate::conflict::{Conflict, OnConflict};
use crate::conns::{Dialer, RecvConns};
use crate::control::{Control, Out};
use crate::fsio;
use crate::pathutil::{self, RelPathError};
use crate::pool::{Block, SlabPool};
use crate::proto::{
    BLOCK_HDR_LEN, BlockHeader, ConflictInfo, FileAction, FileEntry, Msg, SESSION_FID, SessionTotals, action, attr,
    bflag, comp_algo, file_status, nack_reason, rec,
};
use crate::rangeset::RangeSet;
use crate::records::{Record, RecordIter};
use crate::session::{CKPT_INTERVAL, CKPT_MIN_SIZE, Params, Summary, peer_failed, spawn_in};
use crate::telemetry::{MAX_STREAMS, Printer, Stats, TcpTracker};

#[path = "receiver_fs.rs"]
mod storage;
pub(crate) use storage::Directory as ReceiveDirectory;
use storage::{BUSY, Claim, Stamp};
type Directory = ReceiveDirectory;

const VERIFY_QUEUE: usize = 24;
const DISK_QUEUE: usize = 32;
/// Block payloads are read from the socket in pieces of at most this many bytes.
const IO_SLICE: usize = 256 << 10;
/// Give up on the session after this many failed file writes (e.g. disk full).
const MAX_IO_ERRORS: u64 = 32;
const CKPT_MAGIC: &[u8; 8] = b"TSFTCKP1";
const CKPT_MAGIC_V2: &[u8; 8] = b"TSFTCKP2";
const CKPT_LEN: usize = 48;

struct Slot {
    e: FileEntry,
    action: u8,
    resume: u64,
    expected: Option<Stamp>,
    st: Mutex<St>,
}

impl Slot {
    fn part(&self, path: &Path) -> PathBuf {
        pathutil::part_path(path, &self.e.rel_path, self.e.size, self.e.mtime_ns)
    }
    fn ckpt(&self, path: &Path) -> PathBuf {
        ckpt_path(path, &self.e)
    }
}

fn ckpt_path(path: &Path, e: &FileEntry) -> PathBuf {
    pathutil::ckpt_path(path, &e.rel_path, e.size, e.mtime_ns)
}

#[derive(Default)]
struct St {
    active: Option<Box<Active>>,
    /// Committed, failed or skipped: later records are ignored.
    finished: bool,
}

struct Active {
    /// Taken for commit so the publishing rename runs after the part is closed.
    file: Option<File>,
    /// These stay open until after the part has been committed or cleaned up.
    _claim: Claim,
    _dir: Arc<Directory>,
    path: PathBuf,
    ranges: RangeSet,
    /// Bytes `[0, hashed)` have been fed to `hasher`.
    hashed: u64,
    hasher: Xxh3,
    expect: Option<u64>,
    last_ckpt: u64,
}

impl Active {
    fn file(&self) -> &File {
        self.file.as_ref().expect("open part")
    }
}

#[derive(Default)]
struct Seen {
    done: RangeSet,
    busy: HashSet<u64>,
}

enum Begin {
    New,
    Busy,
    Done,
}

struct Shared<'a> {
    base: Arc<Directory>,
    slots: Vec<Slot>,
    p: &'a Params,
    pool: Arc<SlabPool>,
    stats: Arc<Stats>,
    out: Sender<Out>,
    seen: Mutex<Seen>,
    failures: Mutex<Vec<(u32, String)>>,
    committed: AtomicU64,
    dirs: AtomicU64,
    io_errors: AtomicU64,
    finished: AtomicBool,
    /// The current socket of each data stream (a reconnect replaces the broken one).
    socks: Mutex<HashMap<u8, TcpStream>>,
    /// OS TCP counters of each data stream: the socket generation that may report (bumped
    /// when a reconnect replaces the socket) and the tracker that keeps the totals.
    trackers: [Mutex<(u64, TcpTracker)>; MAX_STREAMS],
    ab: Abort,
    stale_temps: Mutex<StaleTemps>,
}

/// How the receiver treats files that would overwrite different existing files (§8a).
#[derive(Debug, Clone)]
pub enum RecvConflicts {
    /// Overwrite them (no `ASK_CONFLICTS` flag; what every server before tailpipe did).
    Overwrite,
    /// The receiver is the client: decide here with the client's policy.
    Local(OnConflict),
    /// The receiver is the server and the client asked: report them and wait for `RESOLVE`.
    Remote,
}

impl RecvConflicts {
    fn asks(&self) -> bool {
        match self {
            RecvConflicts::Overwrite => false,
            RecvConflicts::Local(p) => p.asks(),
            RecvConflicts::Remote => true,
        }
    }
}

/// Run the receiver side of a session whose handshake is done. `base` must be an
/// existing directory; manifest paths are created below it.
pub fn run(
    ctrl: &Control,
    conns: RecvConns,
    base: &Path,
    p: &Params,
    ab: &Abort,
    mode: RecvConflicts,
) -> Result<Summary> {
    let base = Directory::root(base).with_context(|| format!("cannot open receive base {}", base.display()))?;
    run_at(ctrl, conns, base, p, ab, mode)
}

pub(crate) fn run_at(
    ctrl: &Control,
    conns: RecvConns,
    base: Arc<Directory>,
    p: &Params,
    ab: &Abort,
    mode: RecvConflicts,
) -> Result<Summary> {
    let started = Instant::now();
    let stats = p.stats.clone();
    stats.streams.store(p.streams as u64, Ordering::Relaxed);
    stats.slab.store(p.slab as u64, Ordering::Relaxed);
    let mut sh = Shared {
        base,
        slots: Vec::new(),
        p,
        pool: Arc::new(SlabPool::new(p.t.max_pool_slabs_rx, p.slab)),
        stats: stats.clone(),
        out: ctrl.out(),
        seen: Mutex::new(Seen::default()),
        failures: Mutex::new(Vec::new()),
        committed: AtomicU64::new(0),
        dirs: AtomicU64::new(0),
        io_errors: AtomicU64::new(0),
        finished: AtomicBool::new(false),
        socks: Mutex::new(HashMap::new()),
        trackers: Default::default(),
        ab: ab.clone(),
        stale_temps: Mutex::default(),
    };

    // 1. Manifest -> (conflicts) -> diff. The whole manifest is read first: conflicts are
    //    decided once, for the whole session, before any diff goes out.
    let tol = p.mtime_tolerance_ns();
    let ask = mode.asks();
    let mut names = HashSet::new();
    let mut batches: Vec<(u32, Range<usize>)> = Vec::new();
    let mut existing: HashMap<usize, (u64, i64)> = HashMap::new();
    // Conflicts the user chose to keep: "skipped", not "up to date".
    let mut declined: HashSet<usize> = HashSet::new();
    loop {
        match ctrl.recv()? {
            Msg::Manifest { seq, is_final, entries } => {
                let start = sh.slots.len();
                for e in entries {
                    ensure!(e.file_id as usize == sh.slots.len(), "manifest file ids are not sequential");
                    let d = decide(&sh.base, &e, tol, &mut names, ask)?;
                    if let Some(x) = d.existing {
                        existing.insert(sh.slots.len(), x);
                    }
                    let slot =
                        Slot { e, action: d.action, resume: d.resume, expected: d.expected, st: Mutex::default() };
                    if let Some((status, msg)) = d.problem {
                        sh.report(&slot, status, msg);
                        slot.st.lock().unwrap().finished = true;
                    }
                    sh.slots.push(slot);
                }
                batches.push((seq, start..sh.slots.len()));
                if is_final {
                    break;
                }
            }
            Msg::FileResult { file_id: SESSION_FID, message, .. } => return Err(peer_failed(&message)),
            m => bail!("unexpected {} during the manifest exchange", m.type_name()),
        }
    }
    let conflicted: Vec<usize> = (0..sh.slots.len()).filter(|&i| sh.slots[i].action == action::CONFLICT).collect();
    match &mode {
        RecvConflicts::Overwrite => send_diffs(ctrl, &sh.slots, &batches)?,
        RecvConflicts::Local(policy) => {
            if !conflicted.is_empty() {
                let list: Vec<Conflict> = conflicted
                    .iter()
                    .map(|&i| {
                        let (e, (dst_size, dst_mtime_ns)) = (&sh.slots[i].e, existing[&i]);
                        Conflict {
                            rel: e.rel_path.clone(),
                            src_size: e.size,
                            src_mtime_ns: e.mtime_ns,
                            dst_size,
                            dst_mtime_ns,
                        }
                    })
                    .collect();
                if matches!(policy, OnConflict::Ask(_)) {
                    ctrl.send(Msg::ConflictPending)?;
                }
                let overwrite = ctrl.wait_for_local_decision(|| policy.resolve(&list))?;
                for (&i, ow) in conflicted.iter().zip(overwrite) {
                    sh.slots[i].action = if ow { action::FULL } else { action::SKIP };
                    if !ow {
                        declined.insert(i);
                    }
                }
            }
            send_diffs(ctrl, &sh.slots, &batches)?;
        }
        RecvConflicts::Remote => {
            send_diffs(ctrl, &sh.slots, &batches)?;
            if !conflicted.is_empty() {
                let infos = conflicted
                    .iter()
                    .map(|&i| {
                        let (size, mtime_ns) = existing[&i];
                        ConflictInfo { file_id: i as u32, size, mtime_ns }
                    })
                    .collect();
                ctrl.send(Msg::Conflicts(infos))?;
                let deadline = ctrl.conflict_deadline();
                let ids = loop {
                    match ctrl.recv_during_conflict(deadline)? {
                        Msg::Resolve(ids) => break ids,
                        Msg::FileResult { file_id, status, message } => sh.sender_result(file_id, status, message)?,
                        m => bail!("unexpected {} while waiting for the conflict decision", m.type_name()),
                    }
                };
                let mut chosen = HashSet::new();
                for id in ids {
                    let ok = sh.slots.get(id as usize).is_some_and(|s| s.action == action::CONFLICT);
                    ensure!(ok, "RESOLVE names a file that is not in conflict");
                    chosen.insert(id as usize);
                }
                for &i in &conflicted {
                    sh.slots[i].action = if chosen.contains(&i) { action::FULL } else { action::SKIP };
                    if !chosen.contains(&i) {
                        declined.insert(i);
                    }
                }
            }
        }
    }
    let wanted: Vec<&Slot> = sh.slots.iter().filter(|s| s.action != action::SKIP).collect();
    let files = wanted.iter().filter(|s| !s.e.is_dir()).count() as u64;
    let bytes: u64 = wanted.iter().filter(|s| !s.e.is_dir()).map(|s| s.e.size - s.resume).sum();
    let need_data = !wanted.is_empty();
    drop(wanted);
    Stats::add(&stats.files_total, files);
    Stats::add(&stats.total_data_bytes, bytes);
    log::info!(
        "[{}] {} entries, {files} files ({}) to receive into {}",
        p.label,
        sh.slots.len(),
        crate::telemetry::fmt_bytes(bytes),
        pathutil::display(sh.base.canonical_path())
    );

    // 2. Data.
    let res = if need_data {
        let printer = Printer::spawn(p.label.clone(), stats.clone(), Some(sh.pool.clone()), p.ui);
        let r = data_phase(ctrl, &sh, conns);
        printer.stop();
        r
    } else {
        wait_finish(ctrl, &sh)
    };
    if res.is_err() {
        // Keep partial files resumable from as far as possible.
        sh.checkpoint_all();
        res?;
    }

    // 3. Anything still open was never completed by the sender.
    for slot in &sh.slots {
        let mut st = slot.st.lock().unwrap();
        if !st.finished && slot.action != action::SKIP {
            sh.keep_partial(slot, &mut st);
            st.finished = true;
            sh.report(slot, file_status::INCOMPLETE, "the sender finished without completing this entry".into());
        }
    }
    let committed = sh.committed.load(Ordering::SeqCst);
    ctrl.send(Msg::Finish(SessionTotals {
        files: committed,
        raw_bytes: Stats::get(&stats.raw_bytes),
        wire_bytes: Stats::get(&stats.wire_bytes),
    }))?;

    let failures = std::mem::take(&mut *sh.failures.lock().unwrap());
    let failed: HashSet<u32> = failures.iter().map(|f| f.0).collect();
    let kept = |s: &&Slot| !s.e.is_dir() && s.action == action::SKIP && !failed.contains(&s.e.file_id);
    let skipped = sh.slots.iter().filter(kept).filter(|s| declined.contains(&(s.e.file_id as usize))).count() as u64;
    let dirs_failed = failures.iter().filter(|f| sh.slots[f.0 as usize].e.is_dir()).count() as u64;
    let mut s = Summary {
        files_total: sh.slots.iter().filter(|s| !s.e.is_dir()).count() as u64,
        files_transferred: committed,
        files_up_to_date: sh.slots.iter().filter(kept).count() as u64 - skipped,
        files_skipped: skipped,
        files_failed: failures.len() as u64 - dirs_failed,
        dirs_created: sh.dirs.load(Ordering::SeqCst),
        dirs_failed,
        data_bytes: Stats::get(&stats.data_bytes),
        raw_bytes: Stats::get(&stats.raw_bytes),
        wire_bytes: Stats::get(&stats.wire_bytes),
        retransmits: 0,
        elapsed: started.elapsed(),
        failures: Vec::new(),
        warnings: Vec::new(),
    };
    s.failures = failures.into_iter().map(|(fid, why)| (sh.slots[fid as usize].e.rel_path.clone(), why)).collect();
    Ok(s)
}

/// Send one DIFF per manifest batch, with the slots' (final) actions.
fn send_diffs(ctrl: &Control, slots: &[Slot], batches: &[(u32, Range<usize>)]) -> Result<()> {
    for (seq, r) in batches {
        let actions = slots[r.clone()]
            .iter()
            .map(|s| FileAction { file_id: s.e.file_id, action: s.action, resume_offset: s.resume })
            .collect();
        ctrl.send(Msg::Diff { seq: *seq, actions })?;
    }
    Ok(())
}

/// Wait for the sender's FINISH, taking note of the entries it reports as failed on its side.
fn wait_finish(ctrl: &Control, sh: &Shared) -> Result<()> {
    loop {
        match ctrl.recv()? {
            Msg::Finish(_) => return Ok(()),
            Msg::FileResult { file_id, status, message } => sh.sender_result(file_id, status, message)?,
            m => bail!("unexpected {} during the data transfer", m.type_name()),
        }
    }
}

/// What to do with one manifest entry.
#[derive(Debug)]
struct Decision {
    action: u8,
    resume: u64,
    /// A per-file problem to report; the entry is skipped.
    problem: Option<(u8, String)>,
    /// Size and mtime of the existing file (`action::CONFLICT` only).
    existing: Option<(u64, i64)>,
    expected: Option<Stamp>,
}

impl Decision {
    fn of(action: u8, resume: u64) -> Self {
        Decision { action, resume, problem: None, existing: None, expected: None }
    }

    fn problem(status: u8, msg: impl Into<String>) -> Self {
        Decision { problem: Some((status, msg.into())), ..Self::of(action::SKIP, 0) }
    }
}

/// Decide what to do with one manifest entry. `Err` = the session must be refused.
/// With `ask`, an existing regular file that is neither up to date nor resumable is a
/// `CONFLICT` instead of being overwritten.
fn decide(
    base: &Arc<Directory>,
    e: &FileEntry,
    tol_ns: u64,
    names: &mut HashSet<String>,
    ask: bool,
) -> Result<Decision> {
    match pathutil::check_rel(&e.rel_path) {
        Err(RelPathError::Unsafe(m)) => bail!("the manifest contains an unsafe path ({m}); refusing the session"),
        Err(RelPathError::InvalidName(m)) => return Ok(Decision::problem(file_status::INVALID_NAME, m)),
        Ok(()) => {}
    }
    if pathutil::names_transfer_temp(&e.rel_path) {
        // Would clobber another transfer's part file or checkpoint.
        return Ok(Decision::problem(file_status::INVALID_NAME, "name is reserved for transfer temp files"));
    }
    if cfg!(windows) && !names.insert(e.rel_path.to_lowercase()) {
        return Ok(Decision::problem(file_status::INVALID_NAME, "name differs only in letter case from another entry"));
    }
    Ok(inspect_destination(base, e, tol_ns, ask)
        .unwrap_or_else(|error| Decision::problem(file_status::IO_ERROR, format!("inspect destination: {error}"))))
}

fn inspect_destination(base: &Arc<Directory>, e: &FileEntry, tol_ns: u64, ask: bool) -> io::Result<Decision> {
    let (dir, name) = match base.parent(&e.rel_path, false) {
        Ok(parent) => parent,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Decision::of(action::FULL, 0)),
        Err(e) => return Err(e),
    };
    let path = dir.path().join(name);
    let md = storage::metadata(&path)?;
    let path = storage::final_path(path)?;
    if e.is_dir() {
        return Ok(match md {
            Some(m) if m.is_dir() => Decision::of(action::SKIP, 0),
            Some(_) => Decision::problem(file_status::IO_ERROR, "a file with this name already exists"),
            None => Decision::of(action::FULL, 0),
        });
    }
    if md.is_some_and(|m| m.is_dir()) {
        return Ok(Decision::problem(file_status::IO_ERROR, "a directory with this name already exists"));
    }
    let expected = Stamp::read(&path)?;
    if expected.is_some_and(|s| s.len == e.size && s.mtime.abs_diff(e.mtime_ns) <= tol_ns) {
        return Ok(Decision::of(action::SKIP, 0));
    }
    if e.size >= CKPT_MIN_SIZE
        && let Some(hwm) = read_ckpt(&path, e, expected, !ask)?
        && hwm > 0
    {
        // A resume point means the overwrite was already decided when the transfer began.
        return Ok(Decision { expected, ..Decision::of(action::RESUME, hwm) });
    }
    let existing = expected.map(|s| (s.len, s.mtime));
    if ask && existing.is_some() {
        return Ok(Decision { existing, expected, ..Decision::of(action::CONFLICT, 0) });
    }
    Ok(Decision { expected, ..Decision::of(action::FULL, 0) })
}

fn read_ckpt(path: &Path, e: &FileEntry, expected: Option<Stamp>, allow_unbound: bool) -> io::Result<Option<u64>> {
    let ckpt = match storage::open_temp(&ckpt_path(path, e), false, false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut data = Vec::with_capacity(CKPT_LEN);
    ckpt.take(CKPT_LEN as u64 + 1).read_to_end(&mut data)?;
    let u = |i: usize| u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
    let matched = match data.len() {
        40 => &data[..8] == CKPT_MAGIC && (expected.is_none() || allow_unbound),
        CKPT_LEN => &data[..8] == CKPT_MAGIC_V2 && (u(40) == Stamp::checkpoint_key(expected) || allow_unbound),
        _ => false,
    };
    if !matched {
        return Ok(None);
    }
    let (size, mtime, hwm, name) = (u(8), u(16) as i64, u(24), u(32));
    if size != e.size || mtime != e.mtime_ns || hwm > size || name != xxh3_64(e.rel_path.as_bytes()) {
        return Ok(None);
    }
    let part = match storage::open_temp(&pathutil::part_path(path, &e.rel_path, e.size, e.mtime_ns), false, false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok((part.metadata()?.len() >= hwm).then_some(hwm))
}

fn write_ckpt(path: &Path, e: &FileEntry, hwm: u64, expected: Option<Stamp>) -> io::Result<()> {
    let mut d = Vec::with_capacity(CKPT_LEN);
    d.extend_from_slice(CKPT_MAGIC_V2);
    d.extend_from_slice(&e.size.to_le_bytes());
    d.extend_from_slice(&e.mtime_ns.to_le_bytes());
    d.extend_from_slice(&hwm.to_le_bytes());
    d.extend_from_slice(&xxh3_64(e.rel_path.as_bytes()).to_le_bytes());
    d.extend_from_slice(&Stamp::checkpoint_key(expected).to_le_bytes());
    let ckpt = ckpt_path(path, e);
    let tmp = pathutil::ckpt_tmp_path(path, &e.rel_path, e.size, e.mtime_ns);
    storage::remove_temp(&tmp)?;
    let result = (|| {
        let mut file = storage::open_temp(&tmp, true, true)?;
        file.write_all(&d)?;
        file.sync_data()?;
        let expected = Stamp::read(&ckpt)?;
        storage::commit(&tmp, file, &ckpt, expected, false)
    })();
    if result.is_err() {
        let _ = storage::remove_temp(&tmp);
    }
    result
}

impl Shared<'_> {
    /// Record a per-entry failure.
    fn record(&self, slot: &Slot, status: u8, msg: &str) {
        log::warn!("{}: {}: {msg}", slot.e.rel_path, file_status::name(status));
        self.failures.lock().unwrap().push((slot.e.file_id, format!("{} ({msg})", file_status::name(status))));
        Stats::add(if slot.e.is_dir() { &self.stats.dirs_failed } else { &self.stats.files_failed }, 1);
    }

    /// Record a per-entry failure and tell the sender.
    fn report(&self, slot: &Slot, status: u8, msg: String) {
        self.record(slot, status, &msg);
        let _ = self.out.send(Out::Msg(Msg::FileResult { file_id: slot.e.file_id, status, message: msg }));
    }

    /// A FILE_RESULT from the sender: the session failed, or one entry failed on its side
    /// (e.g. a folder it could not list). The entry ends here; no reply.
    fn sender_result(&self, file_id: u32, status: u8, message: String) -> Result<()> {
        if file_id == SESSION_FID {
            return Err(peer_failed(&message));
        }
        let slot = self.slots.get(file_id as usize).with_context(|| format!("FILE_RESULT for unknown id {file_id}"))?;
        let mut st = slot.st.lock().unwrap();
        if !st.finished {
            st.finished = true;
            self.keep_partial(slot, &mut st);
            self.record(slot, status, &message);
        }
        Ok(())
    }

    /// Fail a file. Partial data of a large file is kept for I/O errors (resumable),
    /// discarded otherwise.
    fn fail(&self, slot: &Slot, st: &mut St, status: u8, msg: String) {
        if st.finished {
            return;
        }
        st.finished = true;
        if let Some(mut a) = st.active.take() {
            if status == file_status::IO_ERROR && slot.e.size >= CKPT_MIN_SIZE {
                let _ = self.checkpoint(slot, &mut a, true);
            } else {
                discard_partial(slot, *a);
            }
        }
        self.report(slot, status, msg);
    }

    /// `activate` failed: another writer owns the path, or an I/O error.
    fn open_failure(&self, slot: &Slot, st: &mut St, err: io::Error) -> Result<()> {
        if err.kind() == io::ErrorKind::ResourceBusy {
            self.fail(slot, st, file_status::IO_ERROR, BUSY.into());
            return Ok(());
        }
        self.io_failure(slot, st, "open", err)
    }

    fn io_failure(&self, slot: &Slot, st: &mut St, what: &str, err: io::Error) -> Result<()> {
        self.fail(slot, st, file_status::IO_ERROR, format!("{what}: {err}"));
        let n = self.io_errors.fetch_add(1, Ordering::SeqCst) + 1;
        ensure!(n < MAX_IO_ERRORS, "too many write errors (last: {} {what}: {err})", slot.e.rel_path);
        Ok(())
    }

    /// Open (or reopen for resume) the part file on first use.
    fn activate(&self, slot: &Slot, st: &mut St, scratch: &mut [u8]) -> io::Result<()> {
        if st.finished || st.active.is_some() {
            return Ok(());
        }
        let (dir, name) = self.base.parent(&slot.e.rel_path, true)?;
        let path = dir.path().join(name);
        storage::revalidate(&path, slot.expected)?;
        let path = storage::final_path(path)?;
        let claim = Claim::take(&path)?;
        storage::revalidate(&path, slot.expected)?;
        let part = slot.part(&path);
        let resume = slot.resume;
        if resume == 0 {
            storage::remove_temp(&slot.ckpt(&path))?;
            storage::remove_temp(&pathutil::ckpt_tmp_path(&path, &slot.e.rel_path, slot.e.size, slot.e.mtime_ns))?;
            storage::remove_temp(&part)?;
            if slot.e.size >= CKPT_MIN_SIZE {
                self.stale_temps.lock().unwrap().remove(&dir, &slot.e);
            }
        } else if read_ckpt(&path, &slot.e, slot.expected, true)?.is_none_or(|hwm| hwm < resume) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "resume checkpoint no longer matches the part"));
        }
        let file = storage::open_temp(&part, true, resume == 0)?;
        let a = st.active.insert(Box::new(Active {
            file: Some(file),
            _claim: claim,
            _dir: dir,
            path,
            ranges: RangeSet::new(),
            hashed: 0,
            hasher: Xxh3::new(),
            expect: None,
            last_ckpt: resume,
        }));
        // Also on resume: a longer part file must not commit with trailing bytes.
        a.file().set_len(slot.e.size)?;
        if resume > 0 {
            let mut pos = 0;
            while pos < resume {
                let n = ((resume - pos) as usize).min(scratch.len());
                fsio::read_exact_at(a.file(), &mut scratch[..n], pos)?;
                a.hasher.update(&scratch[..n]);
                pos += n as u64;
            }
            a.ranges.insert(0, resume);
            a.hashed = resume;
        }
        Ok(())
    }

    fn apply(&self, r: Record, scratch: &mut [u8]) -> Result<()> {
        let slot = self.slots.get(r.fid as usize).with_context(|| format!("record for unknown file id {}", r.fid))?;
        ensure!(slot.action != action::SKIP, "record for `{}`, which was not requested", slot.e.rel_path);
        match r.rtype {
            rec::DIR_CREATE => {
                ensure!(slot.e.is_dir(), "DIR_CREATE for file `{}`", slot.e.rel_path);
                let mut st = slot.st.lock().unwrap();
                if st.finished {
                    return Ok(());
                }
                match self.base.parent(&slot.e.rel_path, true).and_then(|(dir, name)| dir.subdir(&name, true)) {
                    Ok(_) => {
                        st.finished = true;
                        self.dirs.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                    Err(e) => self.io_failure(slot, &mut st, "create directory", e),
                }
            }
            rec::FILE_OPEN => {
                ensure!(!slot.e.is_dir() && r.data.len() == 16, "malformed FILE_OPEN for `{}`", slot.e.rel_path);
                let size = u64::from_le_bytes(r.data[..8].try_into().unwrap());
                let mtime = i64::from_le_bytes(r.data[8..].try_into().unwrap());
                let mut st = slot.st.lock().unwrap();
                if size != slot.e.size || mtime != slot.e.mtime_ns || r.offset != slot.resume {
                    self.fail(slot, &mut st, file_status::INCOMPLETE, "FILE_OPEN does not match the manifest".into());
                    return Ok(());
                }
                match self.activate(slot, &mut st, scratch) {
                    Ok(()) => Ok(()),
                    Err(e) => self.open_failure(slot, &mut st, e),
                }
            }
            rec::FILE_CHUNK => self.chunk(slot, r.offset, r.data, scratch),
            rec::FILE_COMMIT => {
                ensure!(r.data.len() == 8, "malformed FILE_COMMIT for `{}`", slot.e.rel_path);
                let hash = u64::from_le_bytes(r.data.try_into().unwrap());
                let mut st = slot.st.lock().unwrap();
                if r.offset != slot.e.size {
                    self.fail(
                        slot,
                        &mut st,
                        file_status::INCOMPLETE,
                        "FILE_COMMIT size does not match the manifest".into(),
                    );
                    return Ok(());
                }
                if let Err(e) = self.activate(slot, &mut st, scratch) {
                    return self.open_failure(slot, &mut st, e);
                }
                let Some(a) = st.active.as_mut() else { return Ok(()) };
                a.expect = Some(hash);
                if a.hashed == slot.e.size {
                    self.finalize(slot, &mut st)?;
                }
                Ok(())
            }
            rec::FILE_ABORT => {
                let msg = String::from_utf8_lossy(r.data).into_owned();
                let mut st = slot.st.lock().unwrap();
                self.fail(slot, &mut st, file_status::ABORTED, msg);
                Ok(())
            }
            t => bail!("unexpected record type {t}"),
        }
    }

    fn chunk(&self, slot: &Slot, off: u64, data: &[u8], scratch: &mut [u8]) -> Result<()> {
        // `off` comes from the wire: an offset near u64::MAX must not wrap past the bound check.
        let inside = off.checked_add(data.len() as u64).is_some_and(|end| end <= slot.e.size);
        let end = off.saturating_add(data.len() as u64);
        let mut st = slot.st.lock().unwrap();
        if slot.e.is_dir() || !inside || off < slot.resume {
            self.fail(slot, &mut st, file_status::INCOMPLETE, format!("chunk [{off}, {end}) is outside the file"));
            return Ok(());
        }
        if let Err(e) = self.activate(slot, &mut st, scratch) {
            return self.open_failure(slot, &mut st, e);
        }
        let Some(a) = st.active.as_mut() else { return Ok(()) };
        // The slot lock keeps writes, hash advancement, and the final rename ordered.
        if let Err(e) = fsio::write_all_at(a.file(), data, off) {
            return self.io_failure(slot, &mut st, "write", e);
        }
        Stats::add(&self.stats.data_bytes, data.len() as u64);
        a.ranges.insert(off, end);
        if let Err(e) = advance_hash(a, off, data, scratch) {
            return self.io_failure(slot, &mut st, "read back", e);
        }
        if a.hashed < slot.e.size {
            if let Err(e) = self.checkpoint(slot, a, false) {
                log::warn!("{}: cannot write resume checkpoint: {e}", slot.e.rel_path);
            }
        } else if a.expect.is_some() {
            self.finalize(slot, &mut st)?;
        }
        Ok(())
    }

    /// Persist the contiguous prefix as a resume point (large files only).
    fn checkpoint(&self, slot: &Slot, a: &mut Active, force: bool) -> io::Result<()> {
        let due = a.hashed >= a.last_ckpt + if force { 1 } else { CKPT_INTERVAL };
        if slot.e.size < CKPT_MIN_SIZE || !due {
            return Ok(());
        }
        if let Some(file) = &a.file {
            file.sync_data()?;
        } else {
            // A failed commit already closed the part and synced it for this checkpoint.
            storage::open_temp(&slot.part(&a.path), false, false)?;
        }
        write_ckpt(&a.path, &slot.e, a.hashed, slot.expected)?;
        a.last_ckpt = a.hashed;
        Ok(())
    }

    fn checkpoint_all(&self) {
        for slot in &self.slots {
            let mut st = slot.st.lock().unwrap();
            self.keep_partial(slot, &mut st);
        }
    }

    fn keep_partial(&self, slot: &Slot, st: &mut St) {
        if let Some(mut a) = st.active.take() {
            if slot.e.size >= CKPT_MIN_SIZE {
                let _ = self.checkpoint(slot, &mut a, true);
            } else {
                discard_partial(slot, *a);
            }
        }
    }

    /// Verify the whole-file hash and atomically move the part file into place.
    fn finalize(&self, slot: &Slot, st: &mut St) -> Result<()> {
        let a = st.active.as_mut().expect("active file");
        let got = a.hasher.digest();
        let expect = a.expect.unwrap_or_default();
        if got != expect {
            self.fail(slot, st, file_status::HASH_MISMATCH, format!("expected {expect:016x}, got {got:016x}"));
            return Ok(());
        }
        let r = (|| -> io::Result<()> {
            let times = std::fs::FileTimes::new().set_modified(fsio::ns_to_system_time(slot.e.mtime_ns));
            a.file().set_times(times)?;
            if slot.e.size >= CKPT_MIN_SIZE {
                a.file().sync_data()?;
            }
            let file = a.file.take().expect("open part");
            storage::commit(&slot.part(&a.path), file, &a.path, slot.expected, slot.e.attr & attr::READONLY != 0)
        })();
        if let Err(e) = r {
            return self.io_failure(slot, st, "commit", e);
        }
        let _ = storage::remove_temp(&slot.ckpt(&a.path));
        st.active = None;
        st.finished = true;
        self.committed.fetch_add(1, Ordering::SeqCst);
        Stats::add(&self.stats.files_done, 1);
        Ok(())
    }

    fn begin(&self, seq: u64) -> Begin {
        let mut s = self.seen.lock().unwrap();
        if s.done.contiguous_from(seq) > seq {
            Begin::Done
        } else if !s.busy.insert(seq) {
            Begin::Busy
        } else {
            Begin::New
        }
    }

    fn finish_seq(&self, seq: u64, applied: bool) {
        let mut s = self.seen.lock().unwrap();
        s.busy.remove(&seq);
        if applied {
            s.done.insert(seq, seq + 1);
        }
    }

    /// Remember `s` as stream `idx`'s socket; the one it replaces (a broken stream the sender
    /// reconnected) is shut down and closed. Returns the socket's tracker generation, for
    /// [`Shared::sample`].
    fn add_sock(&self, idx: u8, s: &TcpStream) -> u64 {
        let mut t = self.trackers[idx as usize % MAX_STREAMS].lock().unwrap();
        t.0 += 1;
        let generation = t.0;
        if let Ok(c) = s.try_clone() {
            // Check under the lock, so that `shutdown_socks` cannot run between the check
            // and the insert and miss this socket.
            let mut v = self.socks.lock().unwrap();
            if self.finished.load(Ordering::SeqCst) {
                crate::net::shutdown_now(&c);
            }
            if let Some(old) = v.insert(idx, c) {
                // Keep what the old connection counted before it goes away.
                t.1.sample(&old, &self.stats, idx, true);
                t.1.reconnected();
                crate::net::shutdown_now(&old);
            }
        }
        generation
    }

    /// Update stream `idx`'s TCP counters from `s`, unless a newer socket replaced it.
    fn sample(&self, idx: u8, generation: u64, s: &TcpStream, force: bool) {
        let mut t = self.trackers[idx as usize % MAX_STREAMS].lock().unwrap();
        if t.0 == generation {
            t.1.sample(s, &self.stats, idx, force);
        }
    }

    fn shutdown_socks(&self) {
        for s in self.socks.lock().unwrap().values() {
            crate::net::shutdown_now(s);
        }
    }
}

/// Feed newly contiguous bytes to the file hash, in order.
fn advance_hash(a: &mut Active, off: u64, data: &[u8], scratch: &mut [u8]) -> io::Result<()> {
    let c = a.ranges.contiguous_from(a.hashed);
    let end = off + data.len() as u64;
    let mut pos = a.hashed;
    while pos < c {
        if pos >= off && pos < end {
            let s = (pos - off) as usize;
            let e = (c.min(end) - off) as usize;
            a.hasher.update(&data[s..e]);
            pos = off + e as u64;
        } else {
            let lim = if off > pos && off < c { off } else { c };
            let n = ((lim - pos) as usize).min(scratch.len());
            fsio::read_exact_at(a.file(), &mut scratch[..n], pos)?;
            a.hasher.update(&scratch[..n]);
            pos += n as u64;
        }
    }
    a.hashed = c;
    Ok(())
}

fn data_phase(ctrl: &Control, sh: &Shared, conns: RecvConns) -> Result<()> {
    let ab = &sh.ab;
    let p = sh.p;
    let (verify_tx, verify_rx) = crossbeam_channel::bounded::<Block>(VERIFY_QUEUE);
    let (disk_tx, disk_rx) = crossbeam_channel::bounded::<Block>(DISK_QUEUE);
    let (done_tx, done_rx) = crossbeam_channel::bounded::<()>(0);

    std::thread::scope(|s| -> Result<()> {
        match conns {
            RecvConns::Inbox(inbox) => {
                let done = done_rx.clone();
                let tx = verify_tx.clone();
                spawn_in(s, ab, "rx-accept".into(), move || {
                    loop {
                        let next = select! {
                            recv(inbox) -> m => m.ok(),
                            recv(done) -> _ => None,
                            recv(ab.rx()) -> _ => None,
                        };
                        let Some((idx, sock)) = next else { return Ok(()) };
                        let generation = sh.add_sock(idx, &sock);
                        let tx = tx.clone();
                        spawn_in(s, ab, format!("rx-stream-{idx}"), move || {
                            if let End::Broken(why) = read_stream(sh, idx, generation, sock, &tx)?
                                && !sh.finished.load(Ordering::SeqCst)
                                && !sh.ab.is_set()
                            {
                                log::warn!("data stream {idx} broke ({why}); waiting for the sender to reconnect");
                            }
                            Ok(())
                        });
                    }
                });
            }
            RecvConns::Dial(d) => {
                for idx in 0..p.streams {
                    let (d, tx) = (d.clone(), verify_tx.clone());
                    spawn_in(s, ab, format!("rx-stream-{idx}"), move || dial_stream(sh, &d, idx, &tx));
                }
            }
        }
        for i in 0..p.t.zstd_workers {
            let (rx, tx) = (verify_rx.clone(), disk_tx.clone());
            spawn_in(s, ab, format!("verify-{i}"), move || verify_worker(sh, rx, tx));
        }
        for i in 0..p.t.disk_workers {
            let rx = disk_rx.clone();
            spawn_in(s, ab, format!("disk-{i}"), move || disk_worker(sh, rx));
        }
        drop((verify_tx, verify_rx, disk_tx, disk_rx, done_rx));

        let r = wait_finish(ctrl, sh);
        if let Err(e) = &r {
            ab.trigger(format!("{e:#}"));
        }
        sh.finished.store(true, Ordering::SeqCst);
        drop(done_tx);
        sh.shutdown_socks();
        r
    })?;
    if ab.is_set() {
        return Err(ab.err());
    }
    Ok(())
}

enum End {
    Eos,
    Broken(String),
}

/// Client side: keep stream `idx` connected until the sender ends it with EOS.
fn dial_stream(sh: &Shared, d: &Dialer, idx: u8, tx: &Sender<Block>) -> Result<()> {
    loop {
        if sh.finished.load(Ordering::SeqCst) {
            return Ok(());
        }
        let sock = d.dial_retry(idx)?;
        let generation = sh.add_sock(idx, &sock);
        match read_stream(sh, idx, generation, sock, tx)? {
            End::Eos => return Ok(()),
            End::Broken(why) => {
                if sh.finished.load(Ordering::SeqCst) || sh.ab.is_set() {
                    return Ok(());
                }
                log::warn!("data stream {idx} broke ({why}); reconnecting");
            }
        }
    }
}

fn read_stream(sh: &Shared, idx: u8, generation: u64, mut sock: TcpStream, tx: &Sender<Block>) -> Result<End> {
    let max_raw = sh.p.slab;
    let max_payload = sh.pool.buf_len();
    loop {
        let mut h = [0u8; BLOCK_HDR_LEN];
        if let Err(e) = sock.read_exact(&mut h) {
            return Ok(End::Broken(e.to_string()));
        }
        let hdr = match BlockHeader::decode(&h) {
            Ok(h) => h,
            Err(e) => return Ok(End::Broken(format!("{e:#}"))),
        };
        if hdr.flags & bflag::END_OF_STREAM != 0 {
            sh.sample(idx, generation, &sock, true);
            return Ok(End::Eos);
        }
        let (raw, payload) = (hdr.raw_len as usize, hdr.payload_len as usize);
        let compressed = hdr.flags & bflag::COMPRESSED != 0;
        if raw > max_raw || payload > max_payload || (!compressed && raw != payload) {
            return Ok(End::Broken(format!("invalid block header (raw {raw}, payload {payload})")));
        }
        let mut buf = sh.pool.acquire(&sh.ab)?;
        // Every block on the wire, resends included, counted per piece read (the header with
        // the first one); the per-block counters follow once a block passes verification for
        // the first time (verify_worker).
        let mut got = 0;
        let mut extra = BLOCK_HDR_LEN;
        loop {
            let n = (payload - got).min(IO_SLICE);
            if let Err(e) = sock.read_exact(&mut buf[got..got + n]) {
                sh.pool.release(buf);
                return Ok(End::Broken(e.to_string()));
            }
            got += n;
            Stats::add(&sh.stats.wire_bytes, (extra + n) as u64);
            extra = 0;
            sh.sample(idx, generation, &sock, false);
            if got == payload {
                break;
            }
        }
        let mut b = Block::new(buf);
        b.len = payload;
        b.raw_len = raw;
        b.seq = hdr.seq;
        b.flags = hdr.flags;
        b.comp = hdr.comp;
        b.hash = hdr.hash;
        abort::send(tx, b, &sh.ab)?;
    }
}

fn verify_worker(sh: &Shared, rx: Receiver<Block>, tx: Sender<Block>) -> Result<()> {
    let mut d = Decompressor::new(sh.pool.buf_len())?;
    while let Some(mut b) = abort::recv(&rx, &sh.ab)? {
        match sh.begin(b.seq) {
            Begin::Done => {
                // Duplicate of an applied block (retransmitted after a reconnect): re-ACK.
                let _ = sh.out.send(Out::Ack(b.seq));
                sh.pool.release(b.buf);
                continue;
            }
            Begin::Busy => {
                sh.pool.release(b.buf);
                continue;
            }
            Begin::New => {}
        }
        let nack = if xxh3_64(&b.buf[..b.len]) != b.hash {
            Some((nack_reason::CHECKSUM, "checksum mismatch".to_string()))
        } else if b.flags & bflag::COMPRESSED != 0 {
            if b.comp != comp_algo::ZSTD {
                Some((nack_reason::DECODE, format!("unknown compression {}", b.comp)))
            } else {
                d.process(&mut b.buf, b.len, b.raw_len).err().map(|e| (nack_reason::DECODE, format!("{e:#}")))
            }
        } else {
            None
        };
        if let Some((reason, why)) = nack {
            log::warn!("block {} rejected: {why}", b.seq);
            sh.finish_seq(b.seq, false);
            let _ = sh.out.send(Out::Msg(Msg::BlockNack { seq: b.seq, reason }));
            sh.pool.release(b.buf);
            continue;
        }
        let st = &sh.stats;
        Stats::add(&st.blocks, 1);
        Stats::add(&st.raw_bytes, b.raw_len as u64);
        Stats::add(&st.payload_bytes, b.len as u64);
        if b.flags & bflag::COMPRESSED == 0 {
            Stats::add(&st.bypass_blocks, 1);
        }
        b.len = b.raw_len;
        abort::send(&tx, b, &sh.ab)?;
    }
    Ok(())
}

fn disk_worker(sh: &Shared, rx: Receiver<Block>) -> Result<()> {
    let mut scratch = vec![0u8; 1 << 20];
    while let Some(b) = abort::recv(&rx, &sh.ab)? {
        for r in RecordIter::new(&b.buf[..b.len]) {
            let r = r.with_context(|| format!("malformed block {}", b.seq))?;
            sh.apply(r, &mut scratch)?;
        }
        sh.finish_seq(b.seq, true);
        let _ = sh.out.send(Out::Ack(b.seq));
        sh.pool.release(b.buf);
    }
    Ok(())
}

/// Part files and checkpoints of other sources untouched for this long are abandoned.
const STALE_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

type TempNames = HashMap<String, Vec<std::ffi::OsString>>;

/// Index old in-progress files once per directory. Removal is deferred until a clean
/// restart of that destination acquires its claim, so active or recent parts stay.
#[derive(Default)]
struct StaleTemps(HashMap<[u64; 2], TempNames>);

impl StaleTemps {
    fn remove(&mut self, dir: &Directory, entry: &FileEntry) {
        let Ok(id) = dir.id() else { return };
        let path = dir.path();
        let by_destination = self.0.entry(id).or_insert_with(|| {
            let mut index = TempNames::new();
            if let Ok(rd) = std::fs::read_dir(&path) {
                for ent in rd.flatten() {
                    let name = ent.file_name();
                    let Some(s) = name.to_str() else { continue };
                    if pathutil::is_transfer_temp(s) && !pathutil::is_receive_lock(s) && stale(&ent.path()) {
                        index.entry(s[..17].to_owned()).or_default().push(name);
                    }
                }
            }
            index
        });
        if let Some(names) = by_destination.remove(&pathutil::temp_name_prefix(&entry.rel_path)) {
            for name in names {
                let path = path.join(name);
                if stale(&path) {
                    let _ = storage::remove_temp(&path);
                }
            }
        }
    }
}

fn stale(path: &Path) -> bool {
    storage::metadata(path)
        .ok()
        .flatten()
        .filter(|m| m.is_file())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age >= STALE_TEMP_AGE)
}

fn discard_partial(slot: &Slot, a: Active) {
    let Active { file, _claim, _dir, path, .. } = a;
    drop(file);
    let _ = storage::remove_temp(&slot.part(&path));
    let _ = storage::remove_temp(&slot.ckpt(&path));
    let _ = storage::remove_temp(&pathutil::ckpt_tmp_path(&path, &slot.e.rel_path, slot.e.size, slot.e.mtime_ns));
    drop(_claim);
}

/// Used by tests and diagnostics: does `dir` contain leftover part/checkpoint files?
pub fn has_partial_files(dir: &Path) -> bool {
    fn walk(d: &Path) -> bool {
        let Ok(rd) = std::fs::read_dir(d) else { return false };
        rd.flatten().any(|e| {
            let p = e.path();
            let n = e.file_name().to_string_lossy().into_owned();
            (pathutil::is_transfer_temp(&n) && !pathutil::is_receive_lock(&n))
                || (storage::metadata(&p).is_ok_and(|m| m.is_some_and(|m| m.is_dir())) && walk(&p))
        })
    }
    walk(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(rel: &str, size: u64, mtime_ns: i64) -> FileEntry {
        FileEntry { file_id: 0, size, mtime_ns, attr: 0, rel_path: rel.into() }
    }

    #[test]
    fn checkpoint_beats_conflict() {
        let base = std::env::temp_dir().join(format!("tailpipe-decide-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let dir = Directory::root(&base).unwrap();
        let ask = |e: &FileEntry| decide(&dir, e, 0, &mut HashSet::new(), true).unwrap();

        // An interrupted large transfer: existing (older) file, part file and checkpoint.
        let big = entry("big.bin", 20 << 20, 1_000);
        std::fs::write(base.join("big.bin"), vec![1u8; 20 << 20]).unwrap();
        std::fs::write(pathutil::part_path(&base.join("big.bin"), "big.bin", 20 << 20, 1_000), vec![2u8; 8 << 20])
            .unwrap();
        let stamp = Stamp::read(&base.join("big.bin")).unwrap();
        write_ckpt(&base.join("big.bin"), &big, 8 << 20, stamp).unwrap();
        let d = ask(&big);
        assert_eq!((d.action, d.resume), (action::RESUME, 8 << 20));
        std::fs::write(base.join("big.bin"), b"a different file").unwrap();
        assert_eq!(ask(&big).action, action::CONFLICT, "a checkpoint cannot grant consent for a different file");

        // Same name, different content, no checkpoint: a conflict carrying the existing file's details.
        std::fs::write(base.join("a.txt"), b"old").unwrap();
        let d = ask(&entry("a.txt", 5, 1_000));
        assert_eq!(d.action, action::CONFLICT);
        assert_eq!(d.existing.map(|x| x.0), Some(3));
        // Without asking, the same file is simply overwritten.
        let d = decide(&dir, &entry("a.txt", 5, 1_000), 0, &mut HashSet::new(), false).unwrap();
        assert_eq!(d.action, action::FULL);

        // Up to date: skipped, never asked about.
        let md = std::fs::metadata(base.join("a.txt")).unwrap();
        assert_eq!(ask(&entry("a.txt", 3, fsio::mtime_ns(&md))).action, action::SKIP);
        // Missing: plain transfer.
        assert_eq!(ask(&entry("new.txt", 5, 1_000)).action, action::FULL);
        // Folders merge.
        std::fs::create_dir_all(base.join("d")).unwrap();
        let folder = FileEntry { attr: attr::DIR, ..entry("d", 0, 1_000) };
        assert_eq!(ask(&folder).action, action::SKIP);
        drop(dir);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn only_abandoned_temps_of_other_sources_are_removed() {
        let base = std::env::temp_dir().join(format!("tailpipe-stale-temps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join("big.bin");
        let e = entry("big.bin", 100 << 20, 7);
        let other = entry("big.bin", 50 << 20, 9);
        let own_part = pathutil::part_path(&path, &e.rel_path, e.size, e.mtime_ns);
        let fresh_part = pathutil::part_path(&path, &other.rel_path, other.size, other.mtime_ns);
        let fresh_ckpt = ckpt_path(&path, &other);
        let old_other = pathutil::part_path(&path, "big.bin", 1, 1);
        let old_build = base.join(format!("{}.tsft.ckpt.tmp", pathutil::temp_name_prefix("big.bin")));
        let unrelated = base.join(".notes.tsft.ckpt.manual.txt");
        for p in [&own_part, &ckpt_path(&path, &e), &fresh_part, &fresh_ckpt, &old_other, &old_build, &unrelated] {
            std::fs::write(p, b"x").unwrap();
        }
        let day_ago = std::time::SystemTime::now() - STALE_TEMP_AGE - std::time::Duration::from_secs(60);
        for p in [&old_other, &old_build, &unrelated] {
            File::options().write(true).open(p).unwrap().set_modified(day_ago).unwrap();
        }
        let dir = Directory::root(&base).unwrap();
        let mut stale_temps = StaleTemps::default();
        stale_temps.remove(&dir, &e);
        assert!(own_part.exists() && ckpt_path(&path, &e).exists());
        assert!(fresh_part.exists() && fresh_ckpt.exists(), "another source's recent resume state stays");
        assert!(!old_other.exists() && !old_build.exists(), "abandoned ones go");
        assert!(unrelated.exists());
        std::fs::write(&old_build, b"created after the directory scan").unwrap();
        File::options().write(true).open(&old_build).unwrap().set_modified(day_ago).unwrap();
        stale_temps.remove(&dir, &e);
        assert!(old_build.exists(), "the directory is scanned once per session");
        drop(dir);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_reconnected_stream_replaces_and_closes_its_old_socket() {
        let base = std::env::temp_dir();
        let p = params();
        let (sh, _rx) = shared(&base, &p, vec![]);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let pair = || {
            let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            (c, l.accept().unwrap().0)
        };
        let ((mut c1, s1), (_c2, s2), (_c3, s3)) = (pair(), pair(), pair());
        sh.add_sock(0, &s1);
        sh.add_sock(1, &s3);
        sh.add_sock(0, &s2);
        assert_eq!(sh.socks.lock().unwrap().len(), 2, "one socket per stream");
        drop(s1);
        c1.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let mut b = [0u8; 1];
        assert_eq!(c1.read(&mut b).unwrap(), 0, "the replaced socket is shut down");
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn tcp_counters_survive_a_reconnect() {
        let base = std::env::temp_dir();
        let p = params();
        let (sh, _rx) = shared(&base, &p, vec![]);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let pair = || {
            let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            (c, l.accept().unwrap().0)
        };
        const N: usize = 1 << 20;
        let mut buf = vec![0u8; N];
        let bytes_in = || Stats::get(&sh.stats.net[0].bytes_in);

        let (mut c1, mut s1) = pair();
        let g1 = sh.add_sock(0, &s1);
        c1.write_all(&buf).unwrap();
        s1.read_exact(&mut buf).unwrap();
        sh.sample(0, g1, &s1, true);
        let first = bytes_in();
        assert!(first >= N as u64, "first connection counted {first}");

        let (mut c2, mut s2) = pair();
        let g2 = sh.add_sock(0, &s2);
        assert!(g2 > g1);
        // The old socket's reader may still report: it must not overwrite the new totals.
        sh.sample(0, g1, &s1, true);
        c2.write_all(&buf).unwrap();
        s2.read_exact(&mut buf).unwrap();
        sh.sample(0, g2, &s2, true);
        let second = bytes_in();
        assert!(second >= first + N as u64, "totals carried across the reconnect: {first} -> {second}");
        sh.sample(0, g1, &s1, true);
        assert_eq!(bytes_in(), second, "a replaced socket's samples are ignored");
    }

    #[test]
    fn temp_file_names_are_rejected() {
        let base = Directory::root(&std::env::temp_dir()).unwrap();
        let hex = "0123456789abcdef0123456789abcdef";
        for name in [format!(".{hex}.tsft.part"), format!("d/.{hex}.tsft.ckpt"), format!(".{hex}.tsft.ckpt.tmp")] {
            let d = decide(&base, &entry(&name, 5, 1), 0, &mut HashSet::new(), false).unwrap();
            assert_eq!(d.action, action::SKIP, "{name}");
            assert_eq!(d.problem.map(|p| p.0), Some(file_status::INVALID_NAME), "{name}");
        }
        let upper = format!(".{}.TSFT.PART", hex.to_uppercase());
        for name in [".0123456789abcdef.tsft.part", ".0123456789abcdef.tsft.ckpt", upper.as_str()] {
            let d = decide(&base, &entry(name, 5, 1), 0, &mut HashSet::new(), false).unwrap();
            let refused = d.problem.map(|p| p.0) == Some(file_status::INVALID_NAME);
            assert_eq!(refused, cfg!(windows) || !name.contains("TSFT"), "{name}");
        }
        // A user file that merely contains `.tsft.ckpt` is an ordinary file.
        let d = decide(&base, &entry(".notes.tsft.ckpt.manual.txt", 5, 1), 0, &mut HashSet::new(), false).unwrap();
        assert_eq!((d.action, d.problem), (action::FULL, None));
    }

    fn params() -> Params {
        Params {
            slab: 1 << 20,
            streams: 1,
            zstd_level: 3,
            adaptive_zstd: None,
            t: crate::config::TransferConfig::default(),
            ui: crate::telemetry::Ui::Quiet,
            label: "test".into(),
            stats: Arc::default(),
        }
    }

    fn shared<'a>(base: &Path, p: &'a Params, slots: Vec<Slot>) -> (Shared<'a>, Receiver<Out>) {
        let (out, rx) = crossbeam_channel::unbounded();
        let sh = Shared {
            base: Directory::root(base).unwrap(),
            slots,
            p,
            pool: Arc::new(SlabPool::new(2, p.slab)),
            stats: p.stats.clone(),
            out,
            seen: Mutex::new(Seen::default()),
            failures: Mutex::new(Vec::new()),
            committed: AtomicU64::new(0),
            dirs: AtomicU64::new(0),
            io_errors: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            socks: Mutex::new(HashMap::new()),
            trackers: Default::default(),
            ab: Abort::new(),
            stale_temps: Mutex::default(),
        };
        (sh, rx)
    }

    fn slot(e: FileEntry, action: u8, resume: u64) -> Slot {
        Slot { e, action, resume, expected: None, st: Mutex::new(St::default()) }
    }

    #[test]
    fn resume_cuts_a_longer_part_file_to_size() {
        let base = std::env::temp_dir().join(format!("tailpipe-resume-len-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let e = entry("big.bin", 20 << 20, 1_000);
        let part = pathutil::part_path(&base.join("big.bin"), "big.bin", e.size, e.mtime_ns);
        // The part file is longer than the file (e.g. left by an older, larger attempt).
        std::fs::write(&part, vec![7u8; 24 << 20]).unwrap();
        write_ckpt(&base.join("big.bin"), &e, 8 << 20, None).unwrap();
        let p = params();
        let (sh, _rx) = shared(&base, &p, vec![slot(e, action::RESUME, 8 << 20)]);
        let mut st = St::default();
        sh.activate(&sh.slots[0], &mut st, &mut [0u8; 1 << 16]).unwrap();
        assert_eq!(st.active.as_ref().unwrap().hashed, 8 << 20);
        drop(st);
        assert_eq!(std::fs::metadata(&part).unwrap().len(), 20 << 20);
        drop(sh);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn chunk_offset_near_the_end_of_u64_fails_the_file() {
        let base = std::env::temp_dir();
        let p = params();
        let name = format!("tailpipe-chunk-wrap-{}.bin", std::process::id());
        let (sh, rx) = shared(&base, &p, vec![slot(entry(&name, 100, 1), action::FULL, 0)]);
        sh.chunk(&sh.slots[0], u64::MAX - 2, &[0u8; 10], &mut [0u8; 64]).unwrap();
        assert!(sh.slots[0].st.lock().unwrap().finished);
        let f = sh.failures.lock().unwrap();
        assert!(f[0].1.contains("outside the file"), "{f:?}");
        assert!(matches!(rx.try_recv(), Ok(Out::Msg(Msg::FileResult { status: file_status::INCOMPLETE, .. }))));
        assert!(!base.join(&name).exists(), "nothing may be written");
    }

    #[test]
    fn two_transfers_from_the_same_plan_keep_the_first_commit() {
        let base = std::env::temp_dir().join(format!("tailpipe-stale-choice-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let p = params();
        let e = entry("new.bin", 3, 1_000);
        let (first, _) = shared(&base, &p, vec![slot(e.clone(), action::FULL, 0)]);
        let (second, _) = shared(&base, &p, vec![slot(e, action::FULL, 0)]);
        let mut scratch = [0u8; 64];
        first.chunk(&first.slots[0], 0, b"one", &mut scratch).unwrap();
        apply_commit(&first, b"one", &mut scratch).unwrap();
        second.chunk(&second.slots[0], 0, b"two", &mut scratch).unwrap();
        assert_eq!(std::fs::read(base.join("new.bin")).unwrap(), b"one");
        assert!(second.failures.lock().unwrap()[0].1.contains("destination changed"));
        assert!(!has_partial_files(&base));
        drop((first, second));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn commit_checks_the_plan_and_counts_the_failure() {
        let base = std::env::temp_dir().join(format!("tailpipe-commit-stale-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let p = params();
        let (sh, _) = shared(&base, &p, vec![slot(entry("item.bin", 3, 1_000), action::FULL, 0)]);
        let mut scratch = [0u8; 64];
        sh.chunk(&sh.slots[0], 0, b"new", &mut scratch).unwrap();
        std::fs::write(base.join("item.bin"), b"arrived while receiving").unwrap();
        sh.io_errors.store(MAX_IO_ERRORS - 1, Ordering::SeqCst);
        assert!(apply_commit(&sh, b"new", &mut scratch).unwrap_err().to_string().contains("too many write errors"));
        assert_eq!(std::fs::read(base.join("item.bin")).unwrap(), b"arrived while receiving");
        assert!(!has_partial_files(&base));
        drop(sh);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn replaces_readonly_destination_with_a_readonly_source() {
        let base = std::env::temp_dir().join(format!("tailpipe-readonly-commit-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join("readonly.bin");
        std::fs::write(&path, b"old").unwrap();
        fsio::set_readonly(&path, true).unwrap();
        let p = params();
        let e = FileEntry { attr: attr::READONLY, ..entry("readonly.bin", 3, 1_000) };
        let make_slot = || Slot { expected: Stamp::read(&path).unwrap(), ..slot(e.clone(), action::FULL, 0) };
        let (sh, _) = shared(&base, &p, vec![make_slot()]);
        let mut scratch = [0u8; 64];
        sh.chunk(&sh.slots[0], 0, b"new", &mut scratch).unwrap();
        apply_commit(&sh, b"new", &mut scratch).unwrap();
        assert_eq!(sh.committed.load(Ordering::SeqCst), 1, "{:?}", sh.failures.lock().unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert!(std::fs::metadata(&path).unwrap().permissions().readonly());
        assert!(!has_partial_files(&base));
        fsio::set_readonly(&path, false).unwrap();
        drop(sh);
        std::fs::remove_dir_all(&base).unwrap();
    }

    fn apply_commit(sh: &Shared, data: &[u8], scratch: &mut [u8]) -> Result<()> {
        let hash = xxh3_64(data).to_le_bytes();
        sh.apply(Record { rtype: rec::FILE_COMMIT, fid: 0, offset: data.len() as u64, data: &hash }, scratch)
    }

    #[test]
    fn one_writer_per_destination() {
        let name = format!("tailpipe-claim-test-{}.bin", std::process::id());
        let path = std::env::temp_dir().join(&name);
        let a = Claim::take(&path).expect("first writer");
        let alias = if cfg!(windows) { path.with_file_name(name.to_uppercase()) } else { path.clone() };
        assert!(matches!(Claim::take(&alias), Err(e) if e.kind() == io::ErrorKind::ResourceBusy));
        let child = |busy: bool| {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "receiver::tests::claim_child", "--nocapture"])
                .env("TAILPIPE_CLAIM_TEST_PATH", &alias)
                .env("TAILPIPE_CLAIM_TEST_BUSY", if busy { "1" } else { "0" })
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        };
        child(true);
        drop(a);
        child(false);
        assert!(!path.with_file_name(pathutil::receive_lock_name(path.file_name().unwrap())).exists());
    }

    #[test]
    fn claim_child() {
        let Some(path) = std::env::var_os("TAILPIPE_CLAIM_TEST_PATH") else { return };
        let result = Claim::take(Path::new(&path));
        let busy = std::env::var("TAILPIPE_CLAIM_TEST_BUSY").unwrap() == "1";
        if busy {
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::ResourceBusy));
        } else {
            assert!(result.is_ok());
        }
    }
}
