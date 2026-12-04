//! Automatic transfer parameters (design: auto-tune §3-§5): the CPU benchmark, the per-host
//! measurement store and the rules that turn measurements into session parameters.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use crate::bench::NetProfile;
use crate::config::{MIN_POOL_SLABS, TransferConfig};

/// zstd levels the CPU benchmark measures and the adaptive controller steps through.
pub const LEVELS: [u8; 4] = [1, 3, 6, 9];

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CpuProfile {
    /// Logical processors.
    pub cores: u32,
    /// `(level, MB/s of input on one thread)` for every level in [`LEVELS`].
    pub zstd_mbps: Vec<(u8, f64)>,
}

impl CpuProfile {
    /// Single-thread speed for `level` in bytes per second (the nearest measured level at or below it).
    pub fn speed(&self, level: u8) -> Option<f64> {
        self.zstd_mbps.iter().filter(|(l, _)| *l <= level).max_by_key(|(l, _)| *l).map(|(_, m)| m * 1e6)
    }
}

/// About 0.3 s: zstd speed on 4 MiB of synthetic, moderately compressible data.
pub fn cpu_bench() -> CpuProfile {
    let data = bench_text(4 << 20);
    let cores = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1);
    let mut zstd_mbps = Vec::with_capacity(LEVELS.len());
    for level in LEVELS {
        let mut c = match zstd::bulk::Compressor::new(level as i32) {
            Ok(c) => c,
            Err(_) => {
                zstd_mbps.push((level, 0.0));
                continue;
            }
        };
        let mut out = Vec::with_capacity(zstd::zstd_safe::compress_bound(BENCH_CHUNK));
        // Warm up (allocates the context's tables) on a small piece, then time 4 MiB in
        // slab-like 1 MiB calls.
        let _ = c.compress_to_buffer(&data[..64 << 10], &mut out);
        let started = std::time::Instant::now();
        let mut done = 0usize;
        for chunk in data.chunks(BENCH_CHUNK) {
            out.clear();
            if c.compress_to_buffer(chunk, &mut out).is_ok() {
                done += chunk.len();
            }
        }
        let secs = started.elapsed().as_secs_f64().max(1e-6);
        zstd_mbps.push((level, done as f64 / secs / 1e6));
    }
    CpuProfile { cores, zstd_mbps }
}

const BENCH_CHUNK: usize = 1 << 20;

/// Deterministic text-like data: words from a small vocabulary mixed with numbers.
fn bench_text(n: usize) -> Vec<u8> {
    const WORDS: [&str; 16] = [
        "the ",
        "file ",
        "transfer ",
        "block ",
        "network ",
        "status ",
        "error ",
        "value ",
        "time ",
        "data ",
        "user ",
        "path ",
        "= ",
        ", ",
        ";\n",
        "{\n",
    ];
    let mut v = Vec::with_capacity(n + 32);
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    while v.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        if x.is_multiple_of(5) {
            v.extend_from_slice((x >> 40).to_string().as_bytes());
            v.push(b' ');
        } else {
            v.extend_from_slice(WORDS[(x % WORDS.len() as u64) as usize].as_bytes());
        }
    }
    v.truncate(n);
    v
}

/// One host's last measurement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    /// Unix seconds.
    pub measured_at: i64,
    /// Tailpipe version that measured.
    pub version: String,
    pub net: NetProfile,
    pub cpu: CpuProfile,
}

/// The key shared by stored profiles and the hosts that use them.
pub(crate) fn host_key(host: &str) -> String {
    let host = host.trim().trim_end_matches('.');
    match host.parse::<IpAddr>() {
        Ok(ip) => crate::net::canonical_ip(ip).to_string(),
        Err(_) => host.to_ascii_lowercase(),
    }
}

/// `tuning.json`: `{"hosts": {"<host>": Profile}}`, keyed by normalized host.
pub struct Store {
    path: PathBuf,
}

impl Store {
    /// `%LOCALAPPDATA%\Tailpipe\tuning.json` on Windows, `~/.config/tailpipe/tuning.json` elsewhere.
    pub fn default_path() -> PathBuf {
        #[cfg(windows)]
        let base =
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("Tailpipe");
        #[cfg(not(windows))]
        let base = crate::config::program_data_dir();
        base.join("tuning.json")
    }
    pub fn open(path: &Path) -> Store {
        Store { path: path.to_path_buf() }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// Every stored host (an unreadable or missing file is empty).
    pub fn all(&self) -> BTreeMap<String, Profile> {
        self.snapshot().hosts
    }

    pub(crate) fn snapshot(&self) -> StoreFile {
        self.read().unwrap_or_default()
    }
    pub fn get(&self, host: &str) -> Option<Profile> {
        self.all().remove(&host_key(host))
    }
    /// A named profile from a different address must not override the current peer.
    pub(crate) fn get_for_peer(&self, host: &str, ip: IpAddr) -> Option<Profile> {
        self.read().ok()?.for_peer(host, ip).cloned()
    }
    /// Replace `host`'s entry, serializing the read and atomic write across processes.
    pub fn put(&self, host: &str, p: &Profile) -> Result<()> {
        self.put_inner(host, None, p)
    }

    /// Save a measurement for the host and the authenticated peer address.
    pub fn put_for_peer(&self, host: &str, ip: IpAddr, p: &Profile) -> Result<()> {
        self.put_inner(host, Some(crate::net::canonical_ip(ip)), p)
    }

    fn put_inner(&self, host: &str, ip: Option<IpAddr>, p: &Profile) -> Result<()> {
        let mut name = self.path.file_name().context("missing tuning store filename")?.to_os_string();
        name.push(".lock");
        let lock_path = self.path.with_file_name(name);
        if let Some(dir) = lock_path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        // Atomic publication replaces the store's filesystem identity. The lock lives on a
        // stable sibling shared by the GUI and CLI and is released when its handle closes.
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("open {}", lock_path.display()))?;
        lock.lock().with_context(|| format!("lock {}", lock_path.display()))?;
        let mut file = match self.load()? {
            Ok(file) => file,
            Err(e) => self.set_aside(e)?,
        };
        let host = host_key(host);
        if let Some(ip) = ip {
            let address = ip.to_string();
            if host != address {
                file.addresses.insert(host.clone(), ip);
                file.hosts.insert(address, p.clone());
            }
        } else {
            file.addresses.remove(&host);
        }
        file.hosts.insert(host, p.clone());
        let mut text = serde_json::to_vec_pretty(&file)?;
        text.push(b'\n');
        crate::config::write_atomic(&self.path, &text)
    }

    fn read(&self) -> Result<StoreFile> {
        self.load()?.with_context(|| format!("read {}", self.path.display()))
    }

    /// A corrupt store would block every later measurement. Keep it as `tuning.json.bad`
    /// (replacing an older one) for inspection and start an empty store.
    fn set_aside(&self, e: serde_json::Error) -> Result<StoreFile> {
        let mut name = self.path.as_os_str().to_os_string();
        name.push(".bad");
        let bad = PathBuf::from(name);
        crate::fsio::replace_file(&self.path, &bad)
            .with_context(|| format!("move {} to {}", self.path.display(), bad.display()))?;
        log::warn!(
            "{}: cannot parse ({e}); moved it to {} and started a new store",
            self.path.display(),
            bad.display()
        );
        Ok(StoreFile::default())
    }

    /// The outer error is an I/O failure, the inner one a file that does not parse.
    fn load(&self) -> Result<std::result::Result<StoreFile, serde_json::Error>> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Ok(StoreFile::default())),
            Err(e) => return Err(e).with_context(|| format!("read {}", self.path.display())),
        };
        let file: StoreFile = match serde_json::from_slice(&bytes) {
            Ok(file) => file,
            Err(e) => return Ok(Err(e)),
        };
        let mut normalized = StoreFile::default();
        for (host, profile) in file.hosts {
            let key = host_key(&host);
            if normalized.hosts.get(&key).is_none_or(|previous| previous.measured_at <= profile.measured_at) {
                if let Some(&ip) = file.addresses.get(&host) {
                    normalized.addresses.insert(key.clone(), crate::net::canonical_ip(ip));
                } else {
                    normalized.addresses.remove(&key);
                }
                normalized.hosts.insert(key, profile);
            }
        }
        Ok(Ok(normalized))
    }
}

#[derive(Serialize, Deserialize, Default)]
pub(crate) struct StoreFile {
    #[serde(default)]
    hosts: BTreeMap<String, Profile>,
    /// A DNS name's address at measurement time (older profiles may lack a binding).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    addresses: BTreeMap<String, IpAddr>,
}

impl StoreFile {
    fn for_peer(&self, host: &str, ip: IpAddr) -> Option<&Profile> {
        let host = host_key(host);
        let ip = crate::net::canonical_ip(ip);
        let by_address = self.hosts.get(&ip.to_string());
        match self.addresses.get(&host) {
            Some(&old) if old == ip => {
                self.hosts.get(&host).into_iter().chain(by_address).max_by_key(|p| p.measured_at)
            }
            Some(_) => by_address,
            None => by_address.or_else(|| self.hosts.get(&host)),
        }
    }

    /// The last profile the settings table can associate without resolving DNS on the UI thread.
    #[cfg_attr(not(windows), allow(dead_code))] // only the Windows GUI shows profiles
    pub(crate) fn for_display(&self, host: &str, known_ip: Option<IpAddr>) -> Option<&Profile> {
        let host = host_key(host);
        match known_ip.or_else(|| self.addresses.get(&host).copied()) {
            Some(ip) => self.for_peer(&host, ip),
            None => self.hosts.get(&host),
        }
    }
}

#[cfg(test)]
mod store_tests {
    use super::*;

    #[test]
    fn store_round_trip_and_missing_file() {
        let dir = std::env::temp_dir().join(format!("tailpipe-tune-{}", hex::encode(crate::auth::random_bytes::<8>())));
        let st = Store::open(&dir.join("tuning.json"));
        assert!(st.all().is_empty());
        let p = Profile {
            measured_at: 1_780_000_000,
            version: "0.4.0".into(),
            net: NetProfile::default(),
            cpu: CpuProfile { cores: 8, zstd_mbps: vec![(1, 500.0), (3, 300.0)] },
        };
        st.put("desk-pc", &p).unwrap();
        st.put("home-nas", &p).unwrap();
        assert_eq!(st.get("desk-pc"), Some(p.clone()));
        assert_eq!(st.all().len(), 2);
        assert_eq!(p.cpu.speed(6), Some(300e6));
        assert_eq!(p.cpu.speed(0), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_corrupt_store_is_set_aside_and_saved_fresh() {
        let dir = std::env::temp_dir().join(format!("tailpipe-tune-{}", hex::encode(crate::auth::random_bytes::<8>())));
        let st = Store::open(&dir.join("tuning.json"));
        let bad = dir.join("tuning.json.bad");
        let p = Profile { measured_at: 1, version: "0.4.0".into(), net: Default::default(), cpu: Default::default() };
        fs::create_dir_all(&dir).unwrap();
        fs::write(&bad, b"older bad").unwrap();
        fs::write(st.path(), b"{not json").unwrap();
        assert!(st.all().is_empty());
        st.put("home-nas", &p).unwrap();
        assert_eq!(st.get("home-nas"), Some(p.clone()));
        assert_eq!(st.all().len(), 1);
        assert_eq!(fs::read(&bad).unwrap(), b"{not json");
        // A store that cannot be read at all is not replaced.
        fs::remove_file(st.path()).unwrap();
        fs::create_dir(st.path()).unwrap();
        assert!(st.put("home-nas", &p).is_err());
        assert!(st.path().is_dir());
        assert_eq!(fs::read(&bad).unwrap(), b"{not json");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_spellings_resolve_to_the_latest_profile() {
        let dir = std::env::temp_dir().join(format!("tailpipe-tune-{}", hex::encode(crate::auth::random_bytes::<8>())));
        let st = Store::open(&dir.join("tuning.json"));
        let mut newer =
            Profile { measured_at: 2, version: "0.4.0".into(), net: Default::default(), cpu: Default::default() };
        let older = Profile { measured_at: 1, ..newer.clone() };
        let hosts = BTreeMap::from([
            ("HOME-NAS.tailnet.ts.net.".into(), newer.clone()),
            ("home-nas.tailnet.ts.net".into(), older),
            ("FD7A:115C:A1E0:0:0:0:0:1".into(), newer.clone()),
        ]);
        let file = StoreFile { hosts, ..Default::default() };
        crate::config::write_atomic(st.path(), &serde_json::to_vec(&file).unwrap()).unwrap();
        assert_eq!(st.get("Home-NAS.Tailnet.TS.NET"), Some(newer.clone()));
        assert_eq!(st.get("fd7a:115c:a1e0::1"), Some(newer.clone()));
        newer.measured_at = 3;
        st.put("HOME-NAS.tailnet.ts.net.", &newer).unwrap();
        assert_eq!(st.get("home-nas.tailnet.ts.net"), Some(newer));
        assert_eq!(st.all().len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_name_uses_the_profile_of_its_current_address() {
        let dir = std::env::temp_dir().join(format!("tailpipe-tune-{}", hex::encode(crate::auth::random_bytes::<8>())));
        let st = Store::open(&dir.join("tuning.json"));
        let mut p =
            Profile { measured_at: 10, version: "0.4.1".into(), net: Default::default(), cpu: Default::default() };
        let a = "100.64.0.1".parse().unwrap();
        let b = "100.64.0.2".parse().unwrap();
        st.put_for_peer("NAS.tailnet.ts.net", a, &p).unwrap();
        assert_eq!(st.get_for_peer("100.64.0.1", a), Some(p.clone()));
        assert_eq!(st.get_for_peer("nas.tailnet.ts.net", b), None);
        p.measured_at = 5;
        st.put_for_peer("100.64.0.2", b, &p).unwrap();
        assert_eq!(st.get_for_peer("nas.tailnet.ts.net", b), Some(p.clone()));
        p.measured_at = 15;
        st.put_for_peer("100.64.0.1", a, &p).unwrap();
        assert_eq!(st.get_for_peer("nas.tailnet.ts.net", a), Some(p));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_writes_keep_every_hosts_profile() {
        let dir = std::env::temp_dir().join(format!("tailpipe-tune-{}", hex::encode(crate::auth::random_bytes::<8>())));
        let path = dir.join("tuning.json");
        let writers = 12;
        let ready = std::sync::Barrier::new(writers);
        std::thread::scope(|scope| {
            for i in 0..writers {
                let (path, ready) = (&path, &ready);
                scope.spawn(move || {
                    let profile = Profile {
                        measured_at: i as i64,
                        version: "0.4.0".into(),
                        net: Default::default(),
                        cpu: Default::default(),
                    };
                    ready.wait();
                    Store::open(path).put(&format!("peer-{i}"), &profile).unwrap();
                });
            }
        });
        let hosts = Store::open(&path).all();
        assert_eq!(hosts.len(), writers);
        for i in 0..writers {
            assert_eq!(hosts[&format!("peer-{i}")].measured_at, i as i64);
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// Session parameters for one transfer direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Params {
    pub slab_mib: u32,
    pub streams: u8,
    /// SO_SNDBUF / SO_RCVBUF for the data connections, bytes.
    pub socket_buf: usize,
    pub pool_tx: usize,
    pub pool_rx: usize,
    /// Starting zstd level (also what HELLO asks for in a pull).
    pub zstd_level: u8,
    pub zstd_workers: usize,
    /// Let the sender move the zstd level (`client_flag::ADAPTIVE_ZSTD` in a pull).
    pub adaptive: bool,
}

/// Parameters for sending (`push = true`, uses `net.up`) or receiving (`net.down`).
/// Without a profile: configured defaults within the slab pool budget, with `adaptive = true`.
/// `t.auto == false` is the caller's business (it does not call this).
pub fn choose(profile: Option<&Profile>, push: bool, t: &TransferConfig) -> Params {
    let budget = t.memory_budget_mib;
    let Some((pr, d)) = profile
        .map(|pr| (pr, if push { &pr.net.up } else { &pr.net.down }))
        .filter(|(_, d)| d.one.valid_rate() && d.four.valid_rate())
    else {
        let slab_mib = t.slab_size_mib.min(max_pool_slab_mib(budget));
        let cap = pool_capacity(slab_mib as usize * MIB_BYTES, budget);
        return Params {
            slab_mib,
            streams: t.data_streams,
            socket_buf: t.socket_buf(),
            pool_tx: t.max_pool_slabs_tx.min(cap),
            pool_rx: t.max_pool_slabs_rx.min(cap),
            zstd_level: t.zstd_level,
            zstd_workers: t.zstd_workers,
            adaptive: true,
        };
    };
    let scaling = d.scaling();
    let streams: u8 = if scaling >= 3.5 {
        8
    } else if scaling >= 2.5 {
        6
    } else if scaling >= 1.15 {
        4
    } else {
        2
    };
    let run = if streams == 2 { &d.one } else { &d.four };
    let r = run.bytes_per_sec;
    let rtt = if run.rtt_ms.is_finite() && run.rtt_ms > 0.0 { run.rtt_ms / 1000.0 } else { 0.0 };
    let n = streams as f64;

    let per_stream = r / n;
    let mut slab_mib = 1u32;
    let slab_limit = max_pool_slab_mib(budget);
    while slab_mib * 2 <= slab_limit && f64::from(slab_mib) * MIB < per_stream {
        slab_mib *= 2;
    }
    let slab = slab_mib as f64 * MIB;

    let socket_buf = (4.0 * r * rtt / n).ceil().clamp(512.0 * 1024.0, 16.0 * MIB) as usize;

    let cap = pool_capacity(slab_mib as usize * MIB_BYTES, budget);
    // `as usize` saturates (an absurd stored rate gives usize::MAX), so add without overflow.
    let in_flight = (r * (4.0 * rtt).max(2.0) / slab).ceil() as usize;
    let pool_tx = in_flight.saturating_add(2 * streams as usize + MIN_POOL_SLABS).min(cap);
    let pool_rx = ((pool_tx as f64 * 1.5).ceil() as usize).min(cap);

    let w = (pr.cpu.cores as usize / 2).clamp(2, 8);
    let speed = |l: u8| pr.cpu.speed(l).filter(|s| *s > 0.0);
    let zstd_level = LEVELS
        .iter()
        .rev()
        .copied()
        .filter(|&l| l <= AUTO_MAX_LEVEL)
        .find(|&l| speed(l).is_some_and(|s| w as f64 * s >= 2.0 * r))
        .unwrap_or(1);
    let zstd_workers = match speed(zstd_level) {
        Some(s) => ((2.0 * r / s).ceil() as usize).clamp(2, w),
        None => w,
    };
    // In a pull the server compresses, with its own CPU, and a 0.3.x server keeps the
    // requested level fixed: start at the configured level (0.3.0's default is 1) and let a
    // 0.4.0 server adapt upward (`client_flag::ADAPTIVE_ZSTD`).
    let zstd_level = if push { zstd_level } else { zstd_level.min(t.zstd_level.max(1)) };
    Params { slab_mib, streams, socket_buf, pool_tx, pool_rx, zstd_level, zstd_workers, adaptive: true }
}

const MIB_BYTES: usize = 1 << 20;
const MIB: f64 = MIB_BYTES as f64;

/// The pool allocates a compression bound for each slab, including uncompressed blocks.
pub(crate) fn pool_capacity(slab_bytes: usize, budget_mib: u32) -> usize {
    let budget_bytes = u64::from(budget_mib) * MIB_BYTES as u64;
    (budget_bytes / crate::pool::buf_len_for(slab_bytes) as u64) as usize
}

pub(crate) fn max_pool_slab_mib(budget_mib: u32) -> u32 {
    (1..=16).rev().find(|&slab| pool_capacity(slab as usize * MIB_BYTES, budget_mib) >= MIN_POOL_SLABS).unwrap_or(1)
}

/// The highest level automatic mode starts at or adapts to when this side sends (a server's
/// pull is capped by its own `server.max_zstd_level` instead).
pub const AUTO_MAX_LEVEL: u8 = 9;

/// Overwrite `t`'s session fields with `p` (slab, streams, buffers, pools, zstd).
pub fn apply(t: &mut TransferConfig, p: &Params) {
    t.slab_size_mib = p.slab_mib;
    t.data_streams = p.streams;
    t.socket_buf_mib = (p.socket_buf.div_ceil(1 << 20) as u32).max(1);
    t.socket_buf_bytes = if p.socket_buf == t.socket_buf_mib as usize * (1 << 20) { None } else { Some(p.socket_buf) };
    t.max_pool_slabs_tx = p.pool_tx;
    t.max_pool_slabs_rx = p.pool_rx;
    t.zstd_level = p.zstd_level;
    t.zstd_workers = p.zstd_workers;
}

/// An explicit slab size keeps the pools' approximate memory within the budget.
pub fn refit_pools(p: &mut Params, slab_mib: u32, budget_mib: u32) -> Result<()> {
    ensure!((1..=16).contains(&slab_mib), "transfer.slab_size_mib must be 1..=16");
    let (old, new) = (p.slab_mib as usize * MIB_BYTES, slab_mib as usize * MIB_BYTES);
    let cap = pool_capacity(new, budget_mib);
    ensure!(
        cap >= MIN_POOL_SLABS,
        "{slab_mib} MiB slabs require more than transfer.memory_budget_mib = {budget_mib} for {MIN_POOL_SLABS} buffers"
    );
    let refit = |count: usize| {
        let bytes = (count as u64).saturating_mul(crate::pool::buf_len_for(old) as u64);
        (bytes.div_ceil(crate::pool::buf_len_for(new) as u64) as usize).clamp(MIN_POOL_SLABS, cap)
    };
    p.pool_tx = refit(p.pool_tx);
    p.pool_rx = refit(p.pool_rx);
    p.slab_mib = slab_mib;
    Ok(())
}

impl std::fmt::Display for Params {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "slab {} MiB, {} streams, socket buffer {} KiB, pools {}/{} slabs, zstd {}{} with {} workers",
            self.slab_mib,
            self.streams,
            self.socket_buf / 1024,
            self.pool_tx,
            self.pool_rx,
            self.zstd_level,
            if self.adaptive { " (adaptive)" } else { "" },
            self.zstd_workers
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench::{DirResult, RunResult};

    fn run(bps: f64, rtt_ms: f64) -> RunResult {
        RunResult { bytes_per_sec: bps, rtt_ms, retrans_pct: None }
    }

    fn dir(one: f64, four: f64, rtt_ms: f64) -> DirResult {
        DirResult { one: run(one, rtt_ms), four: run(four, rtt_ms) }
    }

    fn cpu() -> CpuProfile {
        CpuProfile { cores: 24, zstd_mbps: vec![(1, 500.0), (3, 250.0), (6, 90.0), (9, 50.0)] }
    }

    fn profile(up: DirResult, down: DirResult) -> Profile {
        Profile { measured_at: 1_780_000_000, version: "0.4.0".into(), net: NetProfile { up, down }, cpu: cpu() }
    }

    fn params(
        slab_mib: u32,
        streams: u8,
        socket_buf: usize,
        pool_tx: usize,
        pool_rx: usize,
        zstd_level: u8,
        zstd_workers: usize,
    ) -> Params {
        Params { slab_mib, streams, socket_buf, pool_tx, pool_rx, zstd_level, zstd_workers, adaptive: true }
    }

    #[test]
    fn no_profile_keeps_defaults_within_budget() {
        let t = TransferConfig::default();
        let p = choose(None, true, &t);
        assert_eq!(p, params(4, 4, 8 << 20, 63, 63, 1, 4));
        assert_eq!(choose(None, false, &t), p);
        let t = TransferConfig { memory_budget_mib: 64, ..t };
        assert_eq!(choose(None, false, &t), params(4, 4, 8 << 20, 15, 15, 1, 4));
        let t = TransferConfig { slab_size_mib: 16, ..t };
        assert_eq!(choose(None, true, &t), params(7, 4, 8 << 20, 9, 9, 1, 4));
        let failed = profile(dir(10e6, 0.0, 30.0), DirResult::default());
        assert_eq!(choose(Some(&failed), true, &t), choose(None, true, &t));
    }

    #[test]
    fn wifi_internet_link() {
        let pr = profile(dir(6.0e6, 9.8e6, 31.0), DirResult::default());
        let p = choose(Some(&pr), true, &TransferConfig::default());
        assert_eq!(p, params(4, 4, 524_288, 21, 32, 9, 2));
    }

    #[test]
    fn fast_lan() {
        let pr = profile(dir(110e6, 280e6, 0.5), DirResult::default());
        let p = choose(Some(&pr), true, &TransferConfig::default());
        assert_eq!(p, params(16, 6, 524_288, 15, 15, 6, 7));
    }

    #[test]
    fn very_slow_link() {
        // A pull uses the download measurement; the upload one must not matter.
        let pr = profile(dir(110e6, 280e6, 0.5), dir(200e3, 210e3, 50.0));
        assert_eq!(choose(Some(&pr), true, &TransferConfig::default()).streams, 6, "the upload measurement");
        let p = choose(Some(&pr), false, &TransferConfig::default());
        // A pull starts at the configured level (the server compresses; see the next test).
        assert_eq!(p, params(1, 2, 524_288, 13, 20, 1, 2));
    }

    #[test]
    fn pull_starts_at_the_configured_level() {
        // The server compresses in a pull, and an old server keeps the requested level
        // fixed: this machine's fast CPU must not make a slow server start at level 6.
        let pr = profile(dir(110e6, 280e6, 0.5), dir(110e6, 280e6, 0.5));
        assert_eq!(choose(Some(&pr), true, &TransferConfig::default()).zstd_level, 6);
        let p = choose(Some(&pr), false, &TransferConfig::default());
        assert_eq!(p.zstd_level, 1);
        assert!(p.adaptive, "a 0.4.0 server adapts upward from there");
        // A higher configured level is the start, still not above what this side would pick.
        let t = TransferConfig { zstd_level: 3, ..TransferConfig::default() };
        assert_eq!(choose(Some(&pr), false, &t).zstd_level, 3);
        let t = TransferConfig { zstd_level: 19, ..TransferConfig::default() };
        assert_eq!(choose(Some(&pr), false, &t).zstd_level, 6);
    }

    #[test]
    fn absurd_stored_values_do_not_overflow() {
        let t = TransferConfig::default();
        for (bps, rtt) in [
            (1e300, 1e300),
            (1e300, 0.5),
            (f64::MAX, f64::MAX),
            (f64::INFINITY, f64::INFINITY),
            (f64::NAN, f64::NAN),
            (-5e6, -3.0),
            (0.0, 0.0),
        ] {
            let mut pr = profile(dir(bps, bps, rtt), dir(bps, bps, rtt));
            pr.cpu.zstd_mbps = vec![(1, bps), (3, f64::NAN), (6, -1.0), (9, 1e300)];
            for push in [true, false] {
                let p = choose(Some(&pr), push, &t);
                let mut t2 = t.clone();
                apply(&mut t2, &p);
                t2.validate().unwrap_or_else(|e| panic!("{bps} {rtt} {push}: {p}: {e:#}"));
                let cap = pool_capacity(p.slab_mib as usize * MIB_BYTES, t.memory_budget_mib);
                assert!((8..=cap).contains(&p.pool_tx), "{p}");
                assert!((8..=cap).contains(&p.pool_rx), "{p}");
            }
        }
    }

    #[test]
    fn refit_pools_keeps_the_memory_for_another_slab() {
        let budget = TransferConfig::default().memory_budget_mib;
        // 15 x 16 MiB chosen, then a 1 MiB slab, keeping about the same memory.
        let mut p = params(16, 6, 524_288, 15, 15, 6, 7);
        refit_pools(&mut p, 1, budget).unwrap();
        assert_eq!((p.slab_mib, p.pool_tx, p.pool_rx), (1, 240, 240));
        // 4 MiB x 21/32 -> 16 MiB: never below 8 slabs.
        let mut p = params(4, 4, 524_288, 21, 32, 9, 2);
        refit_pools(&mut p, 16, budget).unwrap();
        assert_eq!((p.slab_mib, p.pool_tx, p.pool_rx), (16, 8, 8));
        assert!(refit_pools(&mut p, 16, 64).is_err());
        // Never above budget / slab.
        let mut p = params(4, 4, 524_288, 64, 96, 1, 4);
        refit_pools(&mut p, 8, budget).unwrap();
        assert_eq!((p.slab_mib, p.pool_tx, p.pool_rx), (8, 31, 31));
        let mut p = params(4, 4, 524_288, 21, 32, 9, 2);
        refit_pools(&mut p, 2, budget).unwrap();
        assert_eq!((p.slab_mib, p.pool_tx, p.pool_rx), (2, 42, 64));
    }

    #[test]
    fn big_rtt_grows_socket_buffers_and_pools() {
        // 50 MB/s over 200 ms with 6 streams: socket 4*50e6*0.2/6, slab 8 MiB.
        let pr = profile(dir(20e6, 50e6, 200.0), DirResult::default());
        let p = choose(Some(&pr), true, &TransferConfig::default());
        assert_eq!(p.streams, 6);
        assert_eq!(p.slab_mib, 8);
        assert_eq!(p.socket_buf, (4.0 * 50e6 * 0.2 / 6.0f64).ceil() as usize);
        assert_eq!(p.pool_tx, 31);
        assert_eq!(p.pool_rx, 31);
    }

    #[test]
    fn budget_caps_pools() {
        let pr = profile(dir(6.0e6, 9.8e6, 31.0), DirResult::default());
        let t = TransferConfig { memory_budget_mib: 64, ..TransferConfig::default() };
        let p = choose(Some(&pr), true, &t);
        // A 64 MiB budget fits fifteen 4 MiB slabs including compression headroom.
        assert_eq!((p.pool_tx, p.pool_rx), (15, 15));
        // A faster link cannot choose a slab that would fit fewer than eight buffers.
        let pr = profile(dir(110e6, 280e6, 0.5), DirResult::default());
        let p = choose(Some(&pr), true, &t);
        assert_eq!(p.slab_mib, 4);
        assert_eq!((p.pool_tx, p.pool_rx), (15, 15));
    }

    #[test]
    fn weak_cpu_lowers_the_level_and_caps_workers() {
        let mut pr = profile(dir(110e6, 280e6, 0.5), DirResult::default());
        pr.cpu.cores = 4;
        let p = choose(Some(&pr), true, &TransferConfig::default());
        // W = 2: 2*500 MB/s >= 560 MB/s only at level 1.
        assert_eq!((p.zstd_level, p.zstd_workers), (1, 2));
        pr.cpu.zstd_mbps = vec![(1, 100.0), (3, 50.0), (6, 20.0), (9, 10.0)];
        let p = choose(Some(&pr), true, &TransferConfig::default());
        assert_eq!((p.zstd_level, p.zstd_workers), (1, 2));
    }

    #[test]
    fn apply_writes_the_session_fields() {
        let mut t = TransferConfig::default();
        apply(&mut t, &params(1, 2, 524_288, 13, 20, 9, 2));
        assert_eq!((t.slab_size_mib, t.data_streams, t.socket_buf_mib), (1, 2, 1));
        assert_eq!(t.socket_buf(), 524_288);
        assert_eq!((t.max_pool_slabs_tx, t.max_pool_slabs_rx, t.zstd_level, t.zstd_workers), (13, 20, 9, 2));
        t.validate().unwrap();
        apply(&mut t, &params(4, 4, 3 << 20 | 5, 21, 32, 3, 2));
        assert_eq!(t.socket_buf_mib, 4);
        assert_eq!(t.socket_buf(), 3 << 20 | 5);
    }

    #[test]
    fn cpu_bench_reports_every_level() {
        let started = std::time::Instant::now();
        let c = cpu_bench();
        assert!(c.cores >= 1);
        assert_eq!(c.zstd_mbps.iter().map(|x| x.0).collect::<Vec<_>>(), LEVELS);
        assert!(c.zstd_mbps.iter().all(|x| x.1 > 0.0), "{c:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }
}
