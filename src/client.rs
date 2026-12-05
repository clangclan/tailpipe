//! `tailpipe-cli push` / `tailpipe-cli pull`: the client side. The client always opens the control and
//! data connections; `Op` decides which side sends the files.

use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::abort::{Abort, Slot};
use crate::auth;
use crate::config::{Config, MIN_POOL_SLABS};
use crate::conflict::OnConflict;
use crate::conns::{Dialer, RecvConns, SendConns};
use crate::control::Control;
use crate::dirsize::{DirSize, SizeEvent};
use crate::manifest;
use crate::net;
use crate::pathutil;
use crate::proto::{
    Hello, HelloAck, Msg, PROTO_VER, SESSION_FID, client_flag, file_status, op, read_msg, read_msg_pre_auth, status,
    write_msg,
};
use crate::receiver::RecvConflicts;
use crate::session::{self, Params, Summary};
use crate::telemetry::{Stats, Ui};
use crate::tune;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// A listing is at most `LIST_LIMIT` entries in batches, plus a truncation note.
const MAX_LIST_MESSAGES: usize = 1000;

/// Per-run overrides of `[transfer]` settings, plus hooks for an embedding UI.
#[derive(Clone, Default)]
pub struct Options {
    pub streams: Option<u8>,
    pub zstd_level: Option<u8>,
    pub slab_mib: Option<u32>,
    pub ui: Option<Ui>,
    /// Counters the caller can read while the transfer runs.
    pub stats: Option<Arc<Stats>>,
    /// Lets the caller cancel the transfer (`trigger`); the reason becomes the error.
    pub abort: Option<Abort>,
    /// Same-name files with different content: overwrite (default), skip, or ask.
    pub on_conflict: OnConflict,
    /// While the server answers BUSY, retry the handshake (every 300 ms) for this long,
    /// counted from the first BUSY. The local tree is not enumerated again.
    pub busy_retry: Option<Duration>,
    pub debug_drop_stream_after: Option<u64>,
    pub debug_abort_after_acks: Option<u64>,
    /// Automatic mode: the measurement store to read instead of [`tune::Store::default_path`].
    pub tuning_store: Option<PathBuf>,
}

impl Options {
    /// The effective config for one transfer with `host`, and whether the sending side may
    /// adapt its zstd level. Automatic mode (`transfer.auto`) first chooses the session
    /// parameters from the stored measurement (design auto-tune §4); the per-run overrides
    /// apply on top either way.
    fn apply(&self, cfg: &Config, host: &str, addr: IpAddr, push: bool) -> Result<(Config, bool)> {
        let mut c = cfg.clone();
        let adaptive = c.transfer.auto && {
            let store = tune::Store::open(&self.tuning_store.clone().unwrap_or_else(tune::Store::default_path));
            let profile = store.get_for_peer(host, addr);
            let mut p = tune::choose(profile.as_ref(), push, &c.transfer);
            // An explicit level is kept fixed; an explicit slab keeps the pools' memory.
            if let Some(v) = self.zstd_level {
                p.zstd_level = v;
                p.adaptive = false;
            }
            if let Some(v) = self.slab_mib {
                tune::refit_pools(&mut p, v, c.transfer.memory_budget_mib)?;
            }
            if let Some(v) = self.streams {
                p.streams = v;
            }
            tune::apply(&mut c.transfer, &p);
            let source = match &profile {
                Some(pr) => format!("from the measurement of {}", measured_at(pr.measured_at)),
                None => "no measurement, defaults".to_string(),
            };
            log::info!("auto-tune {} {host}: {p} ({source})", if push { "push to" } else { "pull from" });
            p.adaptive
        };
        if let Some(v) = self.streams {
            c.transfer.data_streams = v;
        }
        if let Some(v) = self.zstd_level {
            c.transfer.zstd_level = v;
        }
        if let Some(v) = self.slab_mib {
            c.transfer.slab_size_mib = v;
        }
        c.transfer.debug_drop_stream_after = self.debug_drop_stream_after;
        c.transfer.debug_abort_after_acks = self.debug_abort_after_acks;
        c.transfer.validate()?;
        c.psk_bytes()?;
        Ok((c, adaptive))
    }
}

fn measured_at(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "?".into())
}

struct Connected {
    ctrl: Control,
    dialer: Dialer,
    params: Params,
    abort: Abort,
}

/// Error for a transfer whose abort was triggered before it started.
fn check_cancelled(ab: &Abort) -> Result<()> {
    if ab.is_set() {
        bail!("{}", ab.reason().unwrap_or_else(|| "cancelled by the user".into()));
    }
    Ok(())
}

/// The server said no during the handshake (bad path, wrong key, busy, …). Callers that
/// show their own text (the GUI) downcast the `anyhow::Error` to this.
#[derive(Debug, Clone)]
pub struct Refused {
    pub host: String,
    pub status: u8,
    pub message: String,
}

impl Refused {
    /// A server from before an operation existed answers it this way.
    pub fn is_old_server(&self) -> bool {
        self.status == status::INTERNAL && self.message.starts_with("unknown operation")
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} refused the session: {} ({})", self.host, status::name(self.status), self.message)
    }
}

impl std::error::Error for Refused {}

/// The server accepted the session but could not prove that it knows this machine's
/// pre-shared key: a different key, or something that is not a Tailpipe server. Nothing was
/// sent to it. Callers that show their own text (the GUI) downcast the `anyhow::Error` to this.
#[derive(Debug, Clone)]
pub struct ServerUnverified {
    pub host: String,
}

impl std::fmt::Display for ServerUnverified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} could not prove it has the same pre-shared key as this machine (different keys, or not a Tailpipe server); nothing was sent",
            self.host
        )
    }
}

impl std::error::Error for ServerUnverified {}

/// Connect, send HELLO, answer the challenge, check the server's proof and return the
/// accepted HELLO_ACK and how long the TCP connect took. `ab` cancels the connect and the
/// handshake at once.
fn handshake(
    cfg: &Config,
    host: &str,
    addr: SocketAddr,
    hello: Hello,
    ab: &Abort,
) -> Result<(TcpStream, HelloAck, Duration)> {
    let psk = cfg.psk_bytes()?;
    let started = Instant::now();
    let mut s = net::connect_abortable(addr, cfg.transfer.socket_buf(), Duration::from_secs(10), ab)?;
    let connect_time = started.elapsed();
    ab.register(Slot::Handshake, &s);
    let res = authenticate(&mut s, &psk, host, addr, hello);
    // From here on the socket is the control connection, which `Control` closes itself
    // (after telling the server why, if the session fails).
    ab.deregister(Slot::Handshake);
    check_cancelled(ab)?;
    let ack = res?;
    Ok((s, ack, connect_time))
}

pub(crate) fn peer_address(cfg: &Config, host: &str) -> Result<SocketAddr> {
    cfg.psk_bytes()?;
    net::resolve_peer(host, cfg.port, cfg.dev.allow_loopback)
}

fn authenticate(s: &mut TcpStream, psk: &[u8], host: &str, addr: SocketAddr, hello: Hello) -> Result<HelloAck> {
    net::tune_control(s)?;
    s.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    s.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    write_msg(s, &Msg::Hello(hello))?;
    let mut nonces: Option<([u8; 32], [u8; 32])> = None;
    let ack = loop {
        match read_msg_pre_auth(s).with_context(|| format!("handshake with {addr}"))? {
            Msg::AuthChallenge(server_nonce) if nonces.is_none() => {
                let client_nonce: [u8; 32] = auth::random_bytes();
                let mac = auth::respond(psk, &server_nonce, &client_nonce);
                write_msg(s, &Msg::AuthResponse { nonce: client_nonce, mac })?;
                nonces = Some((server_nonce, client_nonce));
            }
            Msg::HelloAck(a) => break a,
            m => bail!("unexpected {} during the handshake", m.type_name()),
        }
    };
    if ack.status != status::OK {
        return Err(Refused { host: host.to_string(), status: ack.status, message: ack.message }.into());
    }
    let proven = match (nonces, &ack.proof) {
        (Some((sn, cn)), Some(proof)) => auth::verify_server(psk, &sn, &cn, &ack.signed_bytes(), proof),
        _ => false,
    };
    if !proven {
        net::shutdown_now(s);
        return Err(ServerUnverified { host: host.to_string() }.into());
    }
    Ok(ack)
}

/// A session the server accepted: its control connection, a dialer for its data streams and
/// the server's answer.
pub(crate) struct Opened {
    pub ctrl: Control,
    pub dialer: Dialer,
    pub ack: HelloAck,
    /// How long the TCP connect of the control connection took (a rough RTT).
    pub connect_time: Duration,
}

/// Handshake (retrying a BUSY answer for `busy_retry`, counted from the first one), check the
/// parameters the server chose and start the control channel. Shared by transfers and
/// `crate::bench`.
pub(crate) fn open(
    cfg: &Config,
    host: &str,
    addr: SocketAddr,
    hello: Hello,
    abort: &Abort,
    busy_retry: Option<Duration>,
) -> Result<Opened> {
    let t = &cfg.transfer;
    let mut first_busy: Option<Instant> = None;
    let (s, ack, connect_time) = loop {
        match handshake(cfg, host, addr, hello.clone(), abort) {
            Err(e)
                if e.downcast_ref::<Refused>().is_some_and(|r| r.status == status::BUSY)
                    && busy_retry.is_some_and(|w| first_busy.get_or_insert_with(Instant::now).elapsed() < w) =>
            {
                abort.sleep(Duration::from_millis(300))?;
            }
            r => break r?,
        }
    };
    if !(1 << 20..=16 << 20).contains(&ack.slab_size) || !(1..=8).contains(&ack.streams) {
        bail!("server proposed invalid parameters (slab {}, streams {})", ack.slab_size, ack.streams);
    }
    s.set_read_timeout(None)?;
    s.set_write_timeout(Some(crate::conns::DATA_WRITE_TIMEOUT))?;
    check_cancelled(abort)?;
    let ctrl = Control::spawn(s, abort.clone(), Duration::from_secs(t.heartbeat_timeout_s))?;
    let dialer = Dialer { addr, session_id: ack.session_id, sockbuf: t.socket_buf(), abort: abort.clone() };
    Ok(Opened { ctrl, dialer, ack, connect_time })
}

fn connect(
    cfg: &Config,
    host: &str,
    addr: SocketAddr,
    operation: u8,
    remote: &str,
    opts: &Options,
    flags: u32,
) -> Result<Connected> {
    let abort = opts.abort.clone().unwrap_or_default();
    check_cancelled(&abort)?;
    let ui = opts.ui.unwrap_or(Ui::Console);
    let t = &cfg.transfer;
    let hello = Hello {
        proto_ver: PROTO_VER,
        slab_size: t.slab_size_mib << 20,
        streams: t.data_streams,
        zstd_level: t.zstd_level,
        client_flags: flags,
        op: operation,
        namespace: String::new(),
        path: remote.to_string(),
    };
    let Opened { ctrl, dialer, ack, .. } = open(cfg, host, addr, hello, &abort, opts.busy_retry)?;
    let mut transfer = t.clone();
    if t.auto {
        let cap = tune::pool_capacity(ack.slab_size as usize, t.memory_budget_mib);
        ensure!(cap >= MIN_POOL_SLABS, "the peer's slab size exceeds the local slab pool budget");
        transfer.max_pool_slabs_tx = t.max_pool_slabs_tx.min(cap);
        transfer.max_pool_slabs_rx = t.max_pool_slabs_rx.min(cap);
    }
    let params = Params {
        slab: ack.slab_size as usize,
        streams: ack.streams,
        zstd_level: t.zstd_level as i32,
        adaptive_zstd: None,
        t: transfer,
        ui,
        label: if operation == op::PUSH { "push".into() } else { "pull".into() },
        stats: opts.stats.clone().unwrap_or_default(),
    };
    params.stats.streams.store(ack.streams as u64, std::sync::atomic::Ordering::Relaxed);
    params.stats.slab.store(ack.slab_size as u64, std::sync::atomic::Ordering::Relaxed);
    log::info!("connected to {host} ({addr}): slab {} MiB, {} streams", ack.slab_size >> 20, ack.streams);
    Ok(Connected { ctrl, dialer, params, abort })
}

/// Upload `source` (file or folder; trailing separator = folder contents) to `remote_dir`
/// below the server's shared folder.
pub fn push(cfg: &Config, source: &str, host: &str, remote_dir: &str, opts: &Options) -> Result<Summary> {
    check_cancelled(&opts.abort.clone().unwrap_or_default())?;
    let addr = peer_address(cfg, host)?;
    let (cfg, adaptive) = opts.apply(cfg, host, addr.ip(), true)?;
    let (src, contents_only) = pathutil::local_source(source)?;
    let en = manifest::enumerate(&src, contents_only)?;
    for w in &en.warnings {
        log::warn!("{w}");
    }
    log::info!(
        "{} files, {} in {}",
        en.file_count(),
        crate::telemetry::fmt_bytes(en.total_bytes()),
        pathutil::display(&src)
    );
    let mut flags = if opts.on_conflict.asks() { client_flag::ASK_CONFLICTS } else { 0 };
    if adaptive {
        flags |= client_flag::ADAPTIVE_ZSTD;
    }
    let mut c = connect(&cfg, host, addr, op::PUSH, remote_dir, opts, flags)?;
    if adaptive {
        c.params.adaptive_zstd = Some(tune::AUTO_MAX_LEVEL.max(cfg.transfer.zstd_level));
    }
    #[cfg(target_os = "macos")]
    let en = match en.rename_originals(&c.abort) {
        Ok(en) => en,
        Err(e) => {
            let res = Err(e);
            session::close(c.ctrl, &res);
            return res;
        }
    };
    let res = crate::sender::run(
        &c.ctrl,
        SendConns::Dial(c.dialer),
        en.entries,
        en.warnings,
        &c.params,
        &c.abort,
        &opts.on_conflict,
    );
    session::close(c.ctrl, &res);
    res
}

/// Download `remote` (file or folder below the server's shared folder) into `local_dir`.
pub fn pull(cfg: &Config, host: &str, remote: &str, local_dir: &str, opts: &Options) -> Result<Summary> {
    check_cancelled(&opts.abort.clone().unwrap_or_default())?;
    let addr = peer_address(cfg, host)?;
    let (cfg, adaptive) = opts.apply(cfg, host, addr.ip(), false)?;
    let dir = PathBuf::from(local_dir);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let base = crate::receiver::ReceiveDirectory::root(&dir).with_context(|| format!("open {}", dir.display()))?;
    // The server is the sender: the flag lets it adapt (an old server ignores it and keeps
    // the requested starting level).
    let flags = if adaptive { client_flag::ADAPTIVE_ZSTD } else { 0 };
    let c = connect(&cfg, host, addr, op::PULL, remote, opts, flags)?;
    let mode = RecvConflicts::Local(opts.on_conflict.clone());
    let res = crate::receiver::run_at(&c.ctrl, RecvConns::Dial(c.dialer), base, &c.params, &c.abort, mode);
    session::close(c.ctrl, &res);
    res
}

/// One child of a remote folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ns: i64,
}

/// A remote folder's direct children, folders first. `total > entries.len()` means the
/// server cut the list short.
#[derive(Debug, Clone)]
pub struct Listing {
    pub entries: Vec<RemoteEntry>,
    pub total: u64,
    /// The server's identity (`tailpipe/<version>`).
    pub server: String,
}

/// List the direct children of `path` (below the server's shared folder; "" = the root).
pub fn list(cfg: &Config, host: &str, path: &str) -> Result<Listing> {
    Ok(list_on(cfg, host, path, 0)?.0)
}

/// How long [`SizeStream::next_event`] waits for the server before giving up.
const SIZE_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A LIST with `flags`: the listing, the connection (right after the final MANIFEST_BATCH)
/// and the listed folders by FileID.
fn list_on(cfg: &Config, host: &str, path: &str, flags: u32) -> Result<(Listing, TcpStream, HashMap<u32, String>)> {
    let t = &cfg.transfer;
    let hello = Hello {
        proto_ver: PROTO_VER,
        slab_size: t.slab_size_mib << 20,
        streams: t.data_streams,
        zstd_level: t.zstd_level,
        client_flags: flags,
        op: op::LIST,
        namespace: String::new(),
        path: path.to_string(),
    };
    let addr = peer_address(cfg, host)?;
    let (mut s, ack, _) = handshake(cfg, host, addr, hello, &Abort::new())?;
    let mut entries = Vec::new();
    let mut folders = HashMap::new();
    let mut total = None;
    let mut messages = 0usize;
    loop {
        messages += 1;
        if messages > MAX_LIST_MESSAGES {
            bail!("{host} sent a listing of more than {MAX_LIST_MESSAGES} messages");
        }
        match read_msg(&mut s).with_context(|| format!("listing from {addr}"))? {
            Msg::Manifest { is_final, entries: batch, .. } => {
                if entries.len() + batch.len() > crate::server::LIST_LIMIT {
                    bail!("{host} sent a listing of more than {} entries", crate::server::LIST_LIMIT);
                }
                for e in batch {
                    let bad =
                        e.rel_path.is_empty() || e.rel_path.contains('/') || e.rel_path == "." || e.rel_path == "..";
                    if bad {
                        log::warn!("ignored listing entry {:?} from {host}", e.rel_path);
                        continue;
                    }
                    if e.is_dir() {
                        folders.insert(e.file_id, e.rel_path.clone());
                    }
                    entries.push(RemoteEntry {
                        is_dir: e.is_dir(),
                        name: e.rel_path,
                        size: e.size,
                        mtime_ns: e.mtime_ns,
                    });
                }
                if is_final {
                    break;
                }
            }
            Msg::FileResult { file_id: SESSION_FID, status: file_status::OK, message }
                if message.starts_with("truncated:") =>
            {
                total = message["truncated:".len()..].parse::<u64>().ok();
            }
            Msg::FileResult { file_id: SESSION_FID, message, .. } => bail!("{host} could not list {path:?}: {message}"),
            m => bail!("unexpected {} in a listing", m.type_name()),
        }
    }
    let total = total.unwrap_or(entries.len() as u64).max(entries.len() as u64);
    Ok((Listing { entries, total, server: ack.message }, s, folders))
}

/// The sizes of the folders in a listing, sent by the server after [`list_sized`] on the same
/// connection (0.4.1 servers; older ones send none). Dropping it closes the connection.
pub struct SizeStream {
    /// `None` once the stream has ended.
    conn: Option<TcpStream>,
    /// The listed folders by their MANIFEST FileID.
    folders: HashMap<u32, String>,
    host: String,
}

impl SizeStream {
    /// The next event; [`SizeEvent::End`] once the server has sent everything (at once from
    /// servers before 0.4.1) or the connection broke.
    pub fn next_event(&mut self) -> SizeEvent {
        loop {
            let Some(s) = self.conn.as_mut() else { return SizeEvent::End };
            let problem = match read_msg(s) {
                Ok(Msg::DirSize { file_id, bytes, files, done, partial }) => match self.folders.get(&file_id) {
                    Some(name) => return SizeEvent::Size(name.clone(), DirSize { bytes, files, done, partial }),
                    // A file or an id that was not listed: not ours to show.
                    None => continue,
                },
                Ok(Msg::Heartbeat(_)) => return SizeEvent::Waiting,
                Ok(m) => Some(format!("unexpected {} after the listing", m.type_name())),
                Err(e) => match e.downcast_ref::<std::io::Error>().map(|e| e.kind()) {
                    // The server closes the connection after the last folder.
                    Some(std::io::ErrorKind::UnexpectedEof) => None,
                    Some(std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
                        Some(format!("nothing for {} s", SIZE_READ_TIMEOUT.as_secs()))
                    }
                    _ => Some(format!("{e:#}")),
                },
            };
            if let Some(p) = problem {
                log::warn!("folder sizes from {}: {p}", self.host);
            }
            self.conn = None;
            return SizeEvent::End;
        }
    }
}

/// [`list`], asking the server to go on with the size of each listed folder
/// (`client_flag::DIR_SIZES`).
pub fn list_sized(cfg: &Config, host: &str, path: &str) -> Result<(Listing, SizeStream)> {
    let (listing, s, folders) = list_on(cfg, host, path, client_flag::DIR_SIZES)?;
    s.set_read_timeout(Some(SIZE_READ_TIMEOUT))?;
    Ok((listing, SizeStream { conn: Some(s), folders, host: host.to_string() }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench::{DirResult, NetProfile, RunResult};
    use crate::tune::{CpuProfile, Profile, Store};

    const HOST: &str = "test-peer";
    const IP: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    /// A store with a fast-LAN measurement of `HOST` (-> 16 MiB slabs, 6 streams, level 6).
    fn setup(name: &str) -> (Config, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("tailpipe-client-{name}-{}", hex::encode(auth::random_bytes::<6>())));
        let path = dir.join("tuning.json");
        let run = |bps: f64| RunResult { bytes_per_sec: bps, rtt_ms: 0.5, retrans_pct: None };
        let d = DirResult { one: run(110e6), four: run(280e6) };
        let profile = Profile {
            measured_at: 1_780_000_000,
            version: "0.4.0".into(),
            net: NetProfile { up: d, down: d },
            cpu: CpuProfile { cores: 24, zstd_mbps: vec![(1, 500.0), (3, 250.0), (6, 90.0), (9, 50.0)] },
        };
        Store::open(&path).put(HOST, &profile).unwrap();
        let cfg = Config {
            psk: "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff".into(),
            ..Default::default()
        };
        (cfg, path)
    }

    #[test]
    fn automatic_mode_without_overrides() {
        let (cfg, store) = setup("auto");
        let opts = Options { tuning_store: Some(store.clone()), ..Default::default() };
        let (c, adaptive) = opts.apply(&cfg, "TEST-PEER", IP, true).unwrap();
        assert!(adaptive);
        let t = &c.transfer;
        assert_eq!((t.slab_size_mib, t.data_streams, t.zstd_level), (16, 6, 6));
        assert_eq!((t.max_pool_slabs_tx, t.max_pool_slabs_rx), (15, 15));
        let _ = std::fs::remove_dir_all(store.parent().unwrap());
    }

    #[test]
    fn a_level_override_turns_adaptation_off() {
        let (cfg, store) = setup("level");
        let opts = Options { zstd_level: Some(3), tuning_store: Some(store.clone()), ..Default::default() };
        for push in [true, false] {
            let (c, adaptive) = opts.apply(&cfg, HOST, IP, push).unwrap();
            assert_eq!(c.transfer.zstd_level, 3, "push {push}");
            assert!(!adaptive, "an explicit level stays fixed (push {push})");
            // The rest is still automatic.
            assert_eq!(c.transfer.slab_size_mib, 16);
        }
        let _ = std::fs::remove_dir_all(store.parent().unwrap());
    }

    #[test]
    fn a_slab_override_refits_the_pools() {
        let (cfg, store) = setup("slab");
        // 15 x 16 MiB chosen; with 1 MiB slabs the same memory is 240 slabs.
        let opts = Options { slab_mib: Some(1), tuning_store: Some(store.clone()), ..Default::default() };
        let (c, adaptive) = opts.apply(&cfg, HOST, IP, true).unwrap();
        assert!(adaptive);
        let t = &c.transfer;
        assert_eq!((t.slab_size_mib, t.max_pool_slabs_tx, t.max_pool_slabs_rx), (1, 240, 240));
        // Manual mode keeps the configured pools.
        let mut manual = cfg.clone();
        manual.transfer.auto = false;
        let (c, adaptive) = opts.apply(&manual, HOST, IP, true).unwrap();
        assert!(!adaptive);
        let t = &c.transfer;
        assert_eq!((t.slab_size_mib, t.max_pool_slabs_tx, t.max_pool_slabs_rx), (1, 64, 96));
        let opts = Options { slab_mib: Some(16), ..opts };
        assert_eq!(opts.apply(&cfg, HOST, IP, true).unwrap().0.transfer.slab_size_mib, 16);
        let mut limited = cfg;
        limited.transfer.memory_budget_mib = 64;
        let err = opts.apply(&limited, HOST, IP, true).unwrap_err();
        assert!(err.to_string().contains("transfer.memory_budget_mib = 64"), "{err:#}");
        let _ = std::fs::remove_dir_all(store.parent().unwrap());
    }
}
