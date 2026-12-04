//! The server (service or `tailpipe-cli serve`): accepts sessions from other machines on the tailnet.
//!
//! One port carries both connection kinds; the first byte tells them apart
//! (`0x01` = HELLO on a new control connection, `'T'` = DATA_BIND of a data stream).

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Receiver, Sender, select};
use polling::{Event, Events, Poller};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::abort::{Abort, Slot};
use crate::auth;
use crate::config::Config;
use crate::conflict::OnConflict;
use crate::conns::{DATA_WRITE_TIMEOUT, InboxRouter, RecvConns, SendConns};
use crate::control::{CONFLICT_TIMEOUT, Control};
use crate::manifest;
use crate::net;
use crate::pathutil::{self, join_rel, normalize_remote};
use crate::proto::{
    DATA_BIND_LEN, FileEntry, Hello, HelloAck, MANIFEST_BATCH_MAX, Msg, PROTO_VER, SESSION_FID, attr, client_flag,
    decode_data_bind, file_status, msg, op, read_msg_pre_auth, status, write_msg,
};
use crate::receiver::{ReceiveDirectory, RecvConflicts};
use crate::session::{self, Params, Summary};
use crate::telemetry::Ui;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Most connections that may be open at once without having authenticated (HELLO +
/// challenge, or DATA_BIND). More are reset at once.
pub const MAX_PRE_AUTH: usize = 128;
/// Headroom for two eight-stream sessions plus control, browsing and probes from one peer.
pub const MAX_PRE_AUTH_PER_IP: usize = 32;
const MIN_SLAB: u32 = 1 << 20;
const MAX_SLAB: u32 = 16 << 20;
/// Most entries one folder listing returns.
pub const LIST_LIMIT: usize = 100_000;

struct Entry {
    peer: IpAddr,
    inbox: Sender<(u8, TcpStream)>,
    abort: Abort,
    /// Canonical folder or file the session works on.
    target: PathBuf,
    push: bool,
    streams: u8,
}

/// Two sessions collide when one writes into a tree the other uses. A PUSH target may not exist
/// yet (not canonical), so on Windows names are compared ignoring case, as NTFS does.
fn collides(a: &Path, a_push: bool, b: &Path, b_push: bool) -> bool {
    let fold = |p: &Path| if cfg!(windows) { PathBuf::from(p.to_string_lossy().to_lowercase()) } else { p.into() };
    let (a, b) = (fold(a), fold(b));
    (a_push || b_push) && (a.starts_with(&b) || b.starts_with(&a))
}

struct Inner {
    cfg: Config,
    psk: Vec<u8>,
    root: PathBuf,
    receive_root: Arc<ReceiveDirectory>,
    ui: Ui,
    sessions: Mutex<HashMap<[u8; 16], Entry>>,
    /// Sessions past authentication (reserved slots).
    active: AtomicUsize,
    /// Connections not authenticated yet (see [`MAX_PRE_AUTH`]).
    pre_auth: Arc<Mutex<PreAuthCount>>,
    stopping: AtomicBool,
    conflict_timeout: Duration,
}

/// Unauthenticated connections: in all and per source address.
#[derive(Default)]
struct PreAuthCount {
    total: usize,
    per_ip: HashMap<IpAddr, usize>,
}

/// One of the [`MAX_PRE_AUTH`] places (at most [`MAX_PRE_AUTH_PER_IP`] per address), held until
/// the connection authenticates or ends (released on drop, so on every exit path).
struct PreAuth(Option<(Arc<Mutex<PreAuthCount>>, IpAddr)>);

impl PreAuth {
    fn take(n: &Arc<Mutex<PreAuthCount>>, ip: IpAddr) -> Option<PreAuth> {
        let mut c = n.lock().unwrap();
        let mine = c.per_ip.get(&ip).copied().unwrap_or(0);
        if c.total >= MAX_PRE_AUTH || mine >= MAX_PRE_AUTH_PER_IP {
            return None;
        }
        c.total += 1;
        c.per_ip.insert(ip, mine + 1);
        Some(PreAuth(Some((n.clone(), ip))))
    }

    fn release(&mut self) {
        if let Some((n, ip)) = self.0.take() {
            let mut c = n.lock().unwrap();
            c.total -= 1;
            if let Some(k) = c.per_ip.get_mut(&ip) {
                *k -= 1;
                if *k == 0 {
                    c.per_ip.remove(&ip);
                }
            }
        }
    }
}

impl Drop for PreAuth {
    fn drop(&mut self) {
        self.release();
    }
}

/// Both nonces of an authenticated handshake: every successful HELLO_ACK carries the
/// server's proof over them.
struct Authed<'a> {
    psk: &'a [u8],
    server_nonce: [u8; 32],
    client_nonce: [u8; 32],
}

impl Authed<'_> {
    fn ok_ack(&self, session_id: [u8; 16], slab_size: u32, streams: u8) -> HelloAck {
        let mut a = HelloAck {
            status: status::OK,
            session_id,
            slab_size,
            streams,
            message: crate::proto::server_id(),
            proof: None,
        };
        a.proof = Some(auth::server_proof(self.psk, &self.server_nonce, &self.client_nonce, &a.signed_bytes()));
        a
    }
}

pub struct Server {
    inner: Arc<Inner>,
    listeners: Vec<TcpListener>,
}

/// Releases a session slot (and its registry entry) when the session ends.
struct SlotGuard<'a> {
    inner: &'a Inner,
    sid: Option<[u8; 16]>,
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        if let Some(sid) = self.sid {
            self.inner.sessions.lock().unwrap().remove(&sid);
        }
        self.inner.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Server {
    /// Bind the listeners. Fails if no usable (Tailscale) address is available.
    pub fn bind(cfg: Config, ui: Ui) -> Result<Server> {
        let psk = cfg.psk_bytes()?;
        if cfg.server.root.trim().is_empty() {
            bail!("server.root is not set in the config file");
        }
        let root = PathBuf::from(cfg.server.root.trim());
        std::fs::create_dir_all(&root).with_context(|| format!("create server root {}", root.display()))?;
        let receive_root =
            ReceiveDirectory::root(&root).with_context(|| format!("open server root {}", root.display()))?;
        let root = receive_root.canonical_path().to_path_buf();
        let allow_lo = cfg.dev.allow_loopback;
        let ips: Vec<IpAddr> = if cfg.server.bind.is_empty() {
            let (ips, identified) = net::tailscale_addrs_checked();
            if !ips.is_empty() && !identified {
                log::warn!(
                    "could not identify the Tailscale network adapter; listening on every 100.64.0.0/10 address \
                     (set server.bind to limit this)"
                );
            }
            ips
        } else {
            cfg.server
                .bind
                .iter()
                .map(|s| s.trim().parse::<IpAddr>().with_context(|| format!("server.bind: `{s}` is not an IP address")))
                .collect::<Result<_>>()?
        };
        if ips.is_empty() {
            bail!("no Tailscale address found on this machine (is Tailscale running and logged in?)");
        }
        let mut listeners = Vec::new();
        for ip in ips {
            if !net::peer_allowed(ip, allow_lo) {
                bail!("refusing to listen on {ip}: only Tailscale addresses are allowed");
            }
            let l = net::listen(SocketAddr::new(ip, cfg.port), cfg.transfer.socket_buf())?;
            log::info!("listening on {}", l.local_addr()?);
            listeners.push(l);
        }
        log::info!("serving {}", pathutil::display(&root));
        let inner = Arc::new(Inner {
            cfg,
            psk,
            root,
            receive_root,
            ui,
            sessions: Mutex::new(HashMap::new()),
            active: AtomicUsize::new(0),
            pre_auth: Arc::new(Mutex::new(PreAuthCount::default())),
            stopping: AtomicBool::new(false),
            conflict_timeout: CONFLICT_TIMEOUT,
        });
        Ok(Server { inner, listeners })
    }

    pub fn local_addrs(&self) -> Vec<SocketAddr> {
        self.listeners.iter().filter_map(|l| l.local_addr().ok()).collect()
    }

    /// Serve until `stop` receives a message or is disconnected.
    pub fn run(self, stop: Receiver<()>) -> Result<()> {
        let poller = Arc::new(Poller::new()?);
        let inner = self.inner.clone();
        let listeners = self.listeners;
        let accept_poller = poller.clone();
        let (done, ended) = crossbeam_channel::bounded::<()>(0);
        let accept = std::thread::Builder::new().name("accept".into()).spawn(move || {
            let _done = done;
            accept_loop(&inner, &listeners, &accept_poller)
        })?;
        select! {
            recv(stop) -> _ => {}
            recv(ended) -> _ => {}
        }
        log::info!("stopping server");
        self.inner.stopping.store(true, Ordering::SeqCst);
        // Wake the readiness wait without relying on a listener or network interface.
        let wake = poller.notify();
        let accept_result = accept.join().map_err(|_| anyhow::anyhow!("accept thread panicked"));
        for e in self.inner.sessions.lock().unwrap().values() {
            e.abort.trigger("server is shutting down");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.inner.active.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        accept_result??;
        wake.context("wake the server accept loop")
    }
}

/// Bind and serve; while no Tailscale address exists yet (e.g. at boot), retry every 10 s.
pub fn serve(cfg: Config, ui: Ui, stop: Receiver<()>) -> Result<()> {
    loop {
        match Server::bind(cfg.clone(), ui) {
            Ok(s) => return s.run(stop),
            Err(e) if cfg.server.bind.is_empty() && net::tailscale_addrs().is_empty() => {
                log::warn!("{e:#}; retrying in 10 s");
                match stop.recv_timeout(Duration::from_secs(10)) {
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                    _ => return Ok(()),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

struct RegisteredListeners<'a> {
    poller: &'a Poller,
    listeners: &'a [TcpListener],
}

impl Drop for RegisteredListeners<'_> {
    fn drop(&mut self) {
        for l in self.listeners {
            let _ = self.poller.delete(l);
        }
    }
}

fn accept_loop(inner: &Arc<Inner>, listeners: &[TcpListener], poller: &Poller) -> Result<()> {
    let mut registered = RegisteredListeners { poller, listeners: &[] };
    for (key, l) in listeners.iter().enumerate() {
        l.set_nonblocking(true)?;
        // SAFETY: the guard deregisters every added listener before the owner can drop it.
        unsafe { poller.add(l, Event::readable(key))? };
        registered.listeners = &listeners[..=key];
    }
    let mut events = Events::new();
    while !inner.stopping.load(Ordering::SeqCst) {
        events.clear();
        poller.wait(&mut events, None)?;
        for event in events.iter() {
            let l = &listeners[event.key];
            // Limit the batch so a busy address does not delay another listener.
            for _ in 0..MAX_PRE_AUTH_PER_IP {
                if inner.stopping.load(Ordering::SeqCst) {
                    return Ok(());
                }
                match l.accept() {
                    Ok((s, peer)) => start_conn(inner, s, peer),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => {
                        log::warn!("accept failed: {e}");
                        std::thread::sleep(Duration::from_millis(200));
                        break;
                    }
                }
            }
            // Poller readiness is one-shot.
            poller.modify(l, Event::readable(event.key))?;
        }
    }
    Ok(())
}

fn start_conn(inner: &Arc<Inner>, s: TcpStream, peer: SocketAddr) {
    let Some(mut pre) = PreAuth::take(&inner.pre_auth, net::canonical_ip(peer.ip())) else {
        log::debug!("{peer}: too many unauthenticated connections; reset");
        net::reset(s);
        return;
    };
    let inner = inner.clone();
    let _ = std::thread::Builder::new().name("conn".into()).spawn(move || {
        if let Err(e) = handle_conn(&inner, s, peer, &mut pre) {
            log::warn!("{peer}: {e:#}");
        }
    });
}

fn handle_conn(inner: &Inner, s: TcpStream, peer: SocketAddr, pre: &mut PreAuth) -> Result<()> {
    let ip = net::canonical_ip(peer.ip());
    if !net::peer_allowed(ip, inner.cfg.dev.allow_loopback) {
        net::reset(s);
        bail!("connection from a non-Tailscale address refused");
    }
    s.set_nonblocking(false)?;
    s.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    s.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut first = [0u8; 1];
    if s.peek(&mut first)? == 0 {
        return Ok(());
    }
    match first[0] {
        msg::HELLO => control_session(inner, s, ip, pre),
        b'T' => data_bind(inner, s, ip, pre),
        b => {
            net::reset(s);
            bail!("unknown connection type 0x{b:02x}")
        }
    }
}

fn data_bind(inner: &Inner, mut s: TcpStream, ip: IpAddr, pre: &mut PreAuth) -> Result<()> {
    let mut b = [0u8; DATA_BIND_LEN];
    s.read_exact(&mut b)?;
    let (sid, idx) = decode_data_bind(&b)?;
    let sessions = inner.sessions.lock().unwrap();
    let Some(e) = sessions.get(&sid) else {
        net::reset(s);
        bail!("DATA_BIND for an unknown session");
    };
    if e.peer != ip {
        net::reset(s);
        bail!("DATA_BIND for a session that belongs to {}", e.peer);
    }
    if idx >= e.streams {
        net::reset(s);
        bail!("DATA_BIND for stream {idx} of a session with {} streams", e.streams);
    }
    net::tune_data(&s, inner.cfg.transfer.socket_buf())?;
    s.set_read_timeout(None)?;
    s.set_write_timeout(Some(DATA_WRITE_TIMEOUT))?;
    e.abort.register(Slot::Data(idx), &s);
    pre.release();
    let _ = e.inbox.send((idx, s));
    Ok(())
}

fn reject(s: &mut TcpStream, code: u8, message: String) -> Result<()> {
    let ack =
        HelloAck { status: code, session_id: [0; 16], slab_size: 0, streams: 0, message: message.clone(), proof: None };
    let _ = write_msg(s, &Msg::HelloAck(ack));
    let _ = s.shutdown(std::net::Shutdown::Write);
    bail!("session refused: {}: {message}", status::name(code))
}

fn control_session(inner: &Inner, mut s: TcpStream, ip: IpAddr, pre: &mut PreAuth) -> Result<()> {
    net::tune_control(&s)?;
    let hello = match read_msg_pre_auth(&mut s)? {
        Msg::Hello(h) => h,
        m => bail!("expected HELLO, got {}", m.type_name()),
    };
    if hello.proto_ver != PROTO_VER {
        return reject(
            &mut s,
            status::VERSION_MISMATCH,
            format!("this server speaks protocol {PROTO_VER}, the client {}", hello.proto_ver),
        );
    }
    let server_nonce: [u8; 32] = auth::random_bytes();
    write_msg(&mut s, &Msg::AuthChallenge(server_nonce))?;
    let (client_nonce, mac) = match read_msg_pre_auth(&mut s)? {
        Msg::AuthResponse { nonce, mac } => (nonce, mac),
        m => bail!("expected AUTH_RESPONSE, got {}", m.type_name()),
    };
    if !auth::verify(&inner.psk, &server_nonce, &client_nonce, &mac) {
        std::thread::sleep(Duration::from_secs(1));
        return reject(&mut s, status::AUTH_FAILED, "wrong pre-shared key".into());
    }
    pre.release();
    let authed = Authed { psk: &inner.psk, server_nonce, client_nonce };
    if !hello.namespace.is_empty() {
        return reject(&mut s, status::BAD_PATH, format!("unknown namespace `{}`", hello.namespace));
    }
    if hello.op == op::BENCH {
        // `path` names a direction, not a file: it never reaches the path checks below.
        return bench_session(inner, s, ip, &hello, &authed);
    }
    let (rel, trailing) = match normalize_remote(&hello.path) {
        Ok(x) => x,
        Err(e) => return reject(&mut s, status::BAD_PATH, format!("{e:#}")),
    };
    let target = join_rel(&inner.root, &rel);
    let op_name = match hello.op {
        op::PUSH if !inner.cfg.server.allow_push => {
            return reject(&mut s, status::DENIED, "push is disabled on this server".into());
        }
        op::PULL if !inner.cfg.server.allow_pull => {
            return reject(&mut s, status::DENIED, "pull is disabled on this server".into());
        }
        op::LIST if !(inner.cfg.server.allow_push || inner.cfg.server.allow_pull) => {
            return reject(&mut s, status::DENIED, "browsing is disabled on this server".into());
        }
        op::PUSH => "push",
        op::PULL => "pull",
        op::LIST => "list",
        other => return reject(&mut s, status::INTERNAL, format!("unknown operation {other}")),
    };
    let push = hello.op == op::PUSH;
    // A PUSH target may not exist yet: check where it would be before creating anything,
    // and create it only once the session has its slot (below).
    let target = if push {
        if pathutil::names_transfer_temp(&rel) {
            return reject(&mut s, status::BAD_PATH, "the destination contains a reserved transfer name".into());
        }
        match inner.receive_root.planned_subtree(&rel) {
            Ok(t) => t,
            Err(e) => return reject(&mut s, status::BAD_PATH, format!("cannot access `{}`: {e}", hello.path)),
        }
    } else {
        match pathutil::canonical(&target) {
            Ok(t) if t.starts_with(&inner.root) => t,
            Ok(_) => {
                return reject(&mut s, status::BAD_PATH, format!("`{}` is outside the shared folder", hello.path));
            }
            Err(_) => return reject(&mut s, status::BAD_PATH, format!("`{}` does not exist", hello.path)),
        }
    };
    if hello.op == op::LIST && !target.is_dir() {
        return reject(&mut s, status::BAD_PATH, format!("`{}` is not a directory", hello.path));
    }
    if hello.op == op::LIST {
        // A listing is a short request/response: no session slot, no data streams.
        return send_listing(inner, s, &target, ip, &authed);
    }

    // Reserve a session slot.
    if inner.active.fetch_add(1, Ordering::SeqCst) >= inner.cfg.server.max_sessions {
        inner.active.fetch_sub(1, Ordering::SeqCst);
        return reject(&mut s, status::BUSY, format!("{} sessions already running", inner.cfg.server.max_sessions));
    }
    let mut guard = SlotGuard { inner, sid: None };
    let slab = hello.slab_size.clamp(MIN_SLAB, MAX_SLAB);
    let streams = hello.streams.clamp(1, 8);
    let (level, adaptive_zstd) = session_zstd(&hello, push, inner.cfg.server.max_zstd_level);
    let sid: [u8; 16] = auth::random_bytes();
    let (inbox_tx, inbox_rx) = crossbeam_channel::unbounded();
    let ab = Abort::new();
    {
        let mut sessions = inner.sessions.lock().unwrap();
        if inner.stopping.load(Ordering::SeqCst) {
            drop(sessions);
            return reject(&mut s, status::BUSY, "the server is shutting down".into());
        }
        if sessions.values().any(|e| collides(&e.target, e.push, &target, push)) {
            drop(sessions);
            return reject(&mut s, status::BUSY, format!("another session is using `{}`", hello.path));
        }
        let e = Entry { peer: ip, inbox: inbox_tx, abort: ab.clone(), target: target.clone(), push, streams };
        sessions.insert(sid, e);
    }
    guard.sid = Some(sid);
    let receive_target = if push {
        // Traverse again from the opened share root and retain the resulting handles
        // throughout the transfer.
        match inner.receive_root.create_subtree(&rel) {
            Ok(t) => Some(t),
            Err(e) => return reject(&mut s, status::BAD_PATH, format!("cannot create `{}`: {e}", hello.path)),
        }
    } else {
        None
    };
    write_msg(&mut s, &Msg::HelloAck(authed.ok_ack(sid, slab, streams)))?;
    s.set_read_timeout(None)?;
    s.set_write_timeout(Some(DATA_WRITE_TIMEOUT))?;

    let label = format!("{ip} {op_name}");
    log::info!(
        "[{label}] session started: `{}`, slab {} MiB, {streams} streams",
        if hello.path.is_empty() { "/" } else { &hello.path },
        slab >> 20
    );
    let ctrl = Control::spawn_with_conflict_timeout(
        s,
        ab.clone(),
        Duration::from_secs(inner.cfg.transfer.heartbeat_timeout_s),
        inner.conflict_timeout,
    )?;
    let p = Params {
        slab: slab as usize,
        streams,
        zstd_level: level as i32,
        adaptive_zstd,
        t: session_transfer(&inner.cfg.transfer, slab as usize),
        ui: inner.ui,
        label: label.clone(),
        stats: Default::default(),
    };
    let res = if let Some(receive_target) = receive_target {
        let mode = if hello.client_flags & client_flag::ASK_CONFLICTS != 0 {
            RecvConflicts::Remote
        } else {
            RecvConflicts::Overwrite
        };
        crate::receiver::run_at(&ctrl, RecvConns::Inbox(inbox_rx), receive_target, &p, &ab, mode)
    } else {
        pull_source(&ctrl, &target, rel.is_empty() || trailing, inbox_rx, &p, &ab)
    };
    session::close(ctrl, &res);
    drop(guard);
    match res {
        Ok(sum) => {
            for l in sum.lines() {
                log::info!("[{label}] {l}");
            }
            Ok(())
        }
        Err(e) => Err(e.context(format!("[{label}] session failed"))),
    }
}

/// The starting zstd level of a session and, for a pull whose client asks for adaptive zstd
/// (`client_flag::ADAPTIVE_ZSTD`), the cap the server's sender adapts within: the requested
/// level clamped to this server's `max_zstd_level`, which is also the cap.
fn session_zstd(hello: &Hello, push: bool, max_zstd_level: u8) -> (u8, Option<u8>) {
    let max = max_zstd_level.max(1);
    let level = hello.zstd_level.clamp(1, max);
    let adaptive = !push && hello.client_flags & client_flag::ADAPTIVE_ZSTD != 0;
    (level, adaptive.then_some(max))
}

/// The pool memory a session may use whatever slab size its client chose: the configured
/// counts at 4 MiB slabs (0.3.0's default), or `memory_budget_mib`, whichever is larger.
const POOL_BASE_SLAB: usize = 4 << 20;

/// This server's `[transfer]` for one session with `slab`-byte slabs. The pool counts are
/// slab counts from the server's own config; a client's large automatic slab must not
/// multiply that memory: cap each at `max(count x 4 MiB, memory budget) / slab`, at least 8.
/// Slabs up to 4 MiB keep the configured counts.
fn session_transfer(t: &crate::config::TransferConfig, slab: usize) -> crate::config::TransferConfig {
    let mut t = t.clone();
    let slab = slab.max(1);
    let budget = (t.memory_budget_mib as usize).saturating_mul(1 << 20);
    let cap = |count: usize| count.min((count.saturating_mul(POOL_BASE_SLAB).max(budget) / slab).max(8));
    t.max_pool_slabs_tx = cap(t.max_pool_slabs_tx);
    t.max_pool_slabs_rx = cap(t.max_pool_slabs_rx);
    t
}

/// Registry target of a BENCH session: relative, so it never overlaps a real (absolute) one.
const BENCH_TARGET: &str = "<bench>";
/// How often the server reports its byte count during a BENCH session.
const BENCH_REPORT_EVERY: Duration = Duration::from_millis(250);
/// Size of each read or write on a BENCH data connection.
const BENCH_BUF: usize = 256 << 10;

/// `op::BENCH` (design: auto-tune §3): throwaway bytes on the session's data connections for
/// at most [`crate::bench::SERVER_LIMIT`]. Upload: read and discard. Download: write a random
/// buffer over and over. Either way a `BENCH_REPORT` with the byte count goes out every 250 ms.
fn bench_session(inner: &Inner, mut s: TcpStream, ip: IpAddr, hello: &Hello, authed: &Authed) -> Result<()> {
    if !(inner.cfg.server.allow_push || inner.cfg.server.allow_pull) {
        return reject(&mut s, status::DENIED, "transfers are disabled on this server".into());
    }
    let upload = match hello.path.as_str() {
        "upload" => true,
        "download" => false,
        other => return reject(&mut s, status::BAD_PATH, format!("unknown measurement direction `{other}`")),
    };
    if inner.active.fetch_add(1, Ordering::SeqCst) >= inner.cfg.server.max_sessions {
        inner.active.fetch_sub(1, Ordering::SeqCst);
        return reject(&mut s, status::BUSY, format!("{} sessions already running", inner.cfg.server.max_sessions));
    }
    let mut guard = SlotGuard { inner, sid: None };
    let slab = hello.slab_size.clamp(MIN_SLAB, MAX_SLAB);
    let streams = hello.streams.clamp(1, 8);
    let sid: [u8; 16] = auth::random_bytes();
    let (inbox_tx, inbox_rx) = crossbeam_channel::unbounded();
    let ab = Abort::new();
    {
        let mut sessions = inner.sessions.lock().unwrap();
        if inner.stopping.load(Ordering::SeqCst) {
            drop(sessions);
            return reject(&mut s, status::BUSY, "the server is shutting down".into());
        }
        let target = PathBuf::from(BENCH_TARGET);
        let e = Entry { peer: ip, inbox: inbox_tx, abort: ab.clone(), target, push: false, streams };
        sessions.insert(sid, e);
    }
    guard.sid = Some(sid);
    write_msg(&mut s, &Msg::HelloAck(authed.ok_ack(sid, slab, streams)))?;
    s.set_read_timeout(None)?;
    s.set_write_timeout(Some(DATA_WRITE_TIMEOUT))?;
    let start = Instant::now();
    let ctrl = Control::spawn(s, ab.clone(), Duration::from_secs(inner.cfg.transfer.heartbeat_timeout_s))?;
    let st = BenchState::default();
    let ended = std::thread::scope(|sc| {
        let (ab, st) = (&ab, &st);
        std::thread::Builder::new()
            .name("bench-accept".into())
            .spawn_scoped(sc, move || bench_accept(sc, inbox_rx, streams, upload, ab, st))
            .expect("spawn bench thread");
        let ended = bench_reports(&ctrl, start, st);
        // Stop every data connection now, also one whose registration a re-dial replaced.
        ab.trigger(format!("measurement ended: {ended}"));
        for c in st.socks.lock().unwrap().iter() {
            net::shutdown_now(c);
        }
        ended
    });
    let secs = start.elapsed().as_secs_f64();
    // Free the slot before the client sees the control connection close, so that its next
    // session finds the slot free.
    drop(guard);
    ctrl.close(Duration::from_secs(1));
    log::info!(
        "[{ip} bench] {}, {streams} streams: {} in {secs:.1} s ({ended})",
        if upload { "upload" } else { "download" },
        crate::telemetry::fmt_bytes(st.bytes.load(Ordering::SeqCst)),
    );
    Ok(())
}

/// What a BENCH session's threads share.
#[derive(Default)]
struct BenchState {
    /// Bytes read (upload) or written (download) on all data connections.
    bytes: AtomicU64,
    /// A handle of every bound data connection, to stop them all at the end.
    socks: Mutex<Vec<TcpStream>>,
    /// When the first data connection was bound: the reports' time base.
    first_bind: OnceLock<Instant>,
}

/// A report's `elapsed_ms`: time since the first data connection was bound (0 before), so
/// that the client dialling its streams one by one over a long RTT is not counted.
fn bench_elapsed_ms(first_bind: Option<&Instant>, now: Instant) -> u32 {
    first_bind.map_or(0, |t| u32::try_from(now.saturating_duration_since(*t).as_millis()).unwrap_or(u32::MAX))
}

/// Send a report every [`BENCH_REPORT_EVERY`] until the client finishes, the session fails or
/// the time limit passes (counted from `start`, the HELLO_ACK). Returns why it ended.
fn bench_reports(ctrl: &Control, start: Instant, st: &BenchState) -> String {
    let limit = start + crate::bench::SERVER_LIMIT;
    let mut next = start + BENCH_REPORT_EVERY;
    loop {
        let now = Instant::now();
        if now >= limit {
            return "time limit".into();
        }
        if now >= next {
            let elapsed_ms = bench_elapsed_ms(st.first_bind.get(), now);
            let report = Msg::BenchReport { elapsed_ms, bytes: st.bytes.load(Ordering::SeqCst) };
            if let Err(e) = ctrl.send(report) {
                return format!("{e:#}");
            }
            next = (next + BENCH_REPORT_EVERY).max(now);
            continue;
        }
        match ctrl.recv_timeout(next.min(limit) - now) {
            Ok(None) => {}
            Ok(Some(Msg::Finish(_))) => return "finished by the client".into(),
            Ok(Some(Msg::FileResult { file_id: SESSION_FID, message, .. })) => {
                return format!("the client failed: {message}");
            }
            Ok(Some(m)) => return format!("unexpected {} from the client", m.type_name()),
            Err(e) => return format!("{e:#}"),
        }
    }
}

/// Start one worker per data connection as the client binds them (one per stream index).
fn bench_accept<'s>(
    sc: &'s std::thread::Scope<'s, '_>,
    inbox: Receiver<(u8, TcpStream)>,
    streams: u8,
    upload: bool,
    ab: &'s Abort,
    st: &'s BenchState,
) {
    let mut bound = vec![false; streams as usize];
    while let Ok(Some((idx, s))) = crate::abort::recv(&inbox, ab) {
        {
            // Under the lock: the session's end triggers `ab` before it takes the lock to stop
            // the kept handles, so a handle pushed here while `ab` is unset is stopped too.
            let mut v = st.socks.lock().unwrap();
            if ab.is_set() || bound.get(idx as usize).is_none_or(|b| *b) {
                // A re-dial of a bound index (or a late one): close it now rather than
                // keep a handle until the session ends.
                drop(v);
                net::reset(s);
                continue;
            }
            match s.try_clone() {
                Ok(c) => v.push(c),
                Err(e) => {
                    drop(v);
                    ab.trigger(format!("data stream {idx}: {e}"));
                    net::reset(s);
                    continue;
                }
            }
        }
        bound[idx as usize] = true;
        let _ = st.first_bind.set(Instant::now());
        let bytes = &st.bytes;
        let spawned = std::thread::Builder::new().name(format!("bench-data-{idx}")).spawn_scoped(sc, move || {
            if let Err(e) = bench_stream(s, upload, bytes)
                && !ab.is_set()
            {
                ab.trigger(format!("data stream {idx}: {e}"));
            }
        });
        if let Err(e) = spawned {
            ab.trigger(format!("data stream {idx}: {e}"));
        }
    }
}

/// Upload: read and discard until the client closes. Download: write until the socket fails.
fn bench_stream(mut s: TcpStream, upload: bool, bytes: &AtomicU64) -> std::io::Result<()> {
    if upload {
        let mut buf = vec![0u8; BENCH_BUF];
        loop {
            match s.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    bytes.fetch_add(n as u64, Ordering::SeqCst);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    } else {
        let mut buf = vec![0u8; BENCH_BUF];
        getrandom::getrandom(&mut buf).map_err(|e| std::io::Error::other(e.to_string()))?;
        loop {
            match s.write(&buf) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => {
                    bytes.fetch_add(n as u64, Ordering::SeqCst);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

/// Answer a LIST request: HELLO_ACK, the direct children in MANIFEST batches, close.
fn send_listing(inner: &Inner, mut s: TcpStream, dir: &Path, ip: IpAddr, authed: &Authed) -> Result<()> {
    let (entries, total) = match list_dir(dir, inner.cfg.dev.list_limit.unwrap_or(LIST_LIMIT)) {
        Ok(x) => x,
        Err(e) => return reject(&mut s, status::BAD_PATH, format!("cannot list `{}`: {e}", pathutil::display(dir))),
    };
    write_msg(&mut s, &Msg::HelloAck(authed.ok_ack([0; 16], 0, 0)))?;
    let batches: Vec<&[FileEntry]> =
        if entries.is_empty() { vec![&[]] } else { entries.chunks(MANIFEST_BATCH_MAX).collect() };
    let n = batches.len();
    for (i, b) in batches.into_iter().enumerate() {
        let last = i + 1 == n;
        if last && total > entries.len() as u64 {
            let message = format!("truncated:{total}");
            write_msg(&mut s, &Msg::FileResult { file_id: SESSION_FID, status: file_status::OK, message })?;
        }
        write_msg(&mut s, &Msg::Manifest { seq: i as u32, is_final: last, entries: b.to_vec() })?;
    }
    let _ = s.shutdown(std::net::Shutdown::Write);
    log::debug!("{ip}: listed {} ({} of {total} entries)", pathutil::display(dir), entries.len());
    Ok(())
}

/// Direct children of `dir`, folders first, then by name ignoring case; links, junctions and
/// transfer temp files are left out. Returns at most `limit` entries plus the full count.
pub fn list_dir(dir: &Path, limit: usize) -> std::io::Result<(Vec<FileEntry>, u64)> {
    let mut all: Vec<FileEntry> = Vec::new();
    for ent in std::fs::read_dir(dir)? {
        let Ok(ent) = ent else { continue };
        let Ok(name) = ent.file_name().into_string() else { continue };
        let Ok(ft) = ent.file_type() else { continue };
        if ft.is_symlink() || pathutil::is_transfer_temp(&name) {
            continue;
        }
        let Ok(md) = ent.metadata() else { continue };
        let is_dir = md.is_dir();
        all.push(FileEntry {
            file_id: 0,
            size: if is_dir { 0 } else { md.len() },
            mtime_ns: crate::fsio::mtime_ns(&md),
            attr: if is_dir { attr::DIR } else { 0 },
            rel_path: name,
        });
    }
    all.sort_by_cached_key(|e| (!e.is_dir(), e.rel_path.to_lowercase(), e.rel_path.clone()));
    let total = all.len() as u64;
    all.truncate(limit);
    for (i, e) in all.iter_mut().enumerate() {
        e.file_id = i as u32;
    }
    Ok((all, total))
}

fn pull_source(
    ctrl: &Control,
    target: &Path,
    contents_only: bool,
    inbox: Receiver<(u8, TcpStream)>,
    p: &Params,
    ab: &Abort,
) -> Result<Summary> {
    let en = manifest::enumerate(target, contents_only)?;
    for w in &en.warnings {
        log::warn!("[{}] {w}", p.label);
    }
    let router = InboxRouter::new(inbox, p.streams, ab.clone());
    crate::sender::run(ctrl, SendConns::Inbox(router), en.entries, en.warnings, p, ab, &OnConflict::Overwrite)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{self, Options};
    use crate::telemetry::Stats;

    fn test_server(name: &str) -> (Server, Config, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tailpipe-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = Config {
            psk: "42".repeat(32),
            port: 0,
            server: crate::config::ServerConfig {
                root: dir.join("root").to_string_lossy().into_owned(),
                bind: vec!["127.0.0.1".into()],
                ..Default::default()
            },
            dev: crate::config::DevConfig { allow_loopback: true, ..Default::default() },
            ..Default::default()
        };
        let server = Server::bind(cfg.clone(), Ui::Quiet).unwrap();
        cfg.port = server.local_addrs()[0].port();
        (server, cfg, dir)
    }

    #[test]
    fn shutdown_wakes_the_accept_loop_without_a_listener() {
        let (mut server, _, dir) = test_server("accept-wake");
        server.listeners.clear();
        let (stop, stopped) = crossbeam_channel::bounded(1);
        let (done, ended) = crossbeam_channel::bounded(1);
        let server = std::thread::spawn(move || done.send(server.run(stopped)).unwrap());
        assert!(ended.recv_timeout(Duration::from_millis(100)).is_err());
        drop(stop);
        ended.recv_timeout(Duration::from_secs(3)).expect("the accept loop failed to stop").unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn two_eight_stream_sessions_can_open_connections_alongside_browsing() {
        let n = Arc::new(Mutex::new(PreAuthCount::default()));
        let ip = IpAddr::from([100, 64, 0, 1]);
        let connections = 2 * (1 + 8) + 4 + 8; // two sessions, four listings, eight probes
        let places: Vec<_> = (0..connections).map(|_| PreAuth::take(&n, ip).expect("room for normal use")).collect();
        assert_eq!(n.lock().unwrap().total, places.len());
    }

    #[test]
    fn abandoned_conflict_dialogs_release_the_server_slot_in_both_directions() {
        let (mut server, cfg, dir) = test_server("idle-dialogs");
        let inner = Arc::get_mut(&mut server.inner).unwrap();
        inner.conflict_timeout = Duration::from_millis(1500); // longer than one heartbeat
        inner.cfg.server.max_sessions = 1;
        let root = PathBuf::from(&cfg.server.root);
        let active = server.inner.clone();
        let (stop, stopped) = crossbeam_channel::bounded(1);
        let server = std::thread::spawn(move || server.run(stopped));
        let local = dir.join("local");
        std::fs::create_dir_all(&local).unwrap();
        let local_file = local.join("item");
        let remote_file = root.join("item");
        let opts = Options { ui: Some(Ui::Quiet), slab_mib: Some(1), ..Default::default() };
        for push in [true, false] {
            std::fs::write(&local_file, b"local content").unwrap();
            std::fs::write(&remote_file, b"remote").unwrap();
            let transfer = |cfg: &Config, opts: &Options| {
                if push {
                    client::push(cfg, &local_file.to_string_lossy(), "127.0.0.1", "", opts)
                } else {
                    client::pull(cfg, "127.0.0.1", "item", &local.to_string_lossy(), opts)
                }
            };
            std::thread::scope(|scope| {
                let (opened, question) = crossbeam_channel::bounded(1);
                let abort = Abort::new();
                let resolver_abort = abort.clone();
                let ask = Options {
                    abort: Some(abort),
                    on_conflict: OnConflict::Ask(Arc::new(move |_| {
                        opened.send(()).unwrap();
                        let _ = resolver_abort.rx().recv_timeout(Duration::from_secs(8));
                        Err(resolver_abort.reason().unwrap_or_else(|| "the resolver did not wake on abort".into()))
                    })),
                    ..opts.clone()
                };
                let cfg = &cfg;
                let abandoned = scope.spawn(move || transfer(cfg, &ask));
                question.recv_timeout(Duration::from_secs(10)).expect("the client did not open a conflict dialog");
                let deadline = Instant::now() + Duration::from_secs(8);
                while active.active.load(Ordering::SeqCst) > 0 {
                    assert!(Instant::now() < deadline, "the unanswered dialog still holds a session slot");
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert_eq!(std::fs::read(&local_file).unwrap(), b"local content");
                assert_eq!(std::fs::read(&remote_file).unwrap(), b"remote");
                let err = abandoned.join().unwrap().expect_err("the expired session succeeded");
                assert!(format!("{err:#}").contains("conflict decision timed out"), "{err:#}");
                assert!(transfer(cfg, &opts).unwrap().ok(), "the slot cannot be reused");
            });
        }
        drop(stop);
        server.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejected_block_is_retransmitted_and_persistent_rejection_stops() {
        let (server, mut cfg, dir) = test_server("block-checksum");
        let root = PathBuf::from(&cfg.server.root);
        let source = dir.join("source.txt");
        let data = b"transfer through the checksum retry path";
        std::fs::write(&source, data).unwrap();
        let (stop, stopped) = crossbeam_channel::bounded(1);
        let server = std::thread::spawn(move || server.run(stopped));
        let stats = Arc::new(Stats::default());
        let opts = Options {
            ui: Some(Ui::Quiet),
            slab_mib: Some(1),
            streams: Some(1),
            stats: Some(stats.clone()),
            ..Default::default()
        };
        cfg.transfer.bad_checksum_writes = 1;
        let result = client::push(&cfg, &source.to_string_lossy(), "127.0.0.1", "retry", &opts).unwrap();
        assert!(result.ok());
        assert_eq!(result.retransmits, 1);
        assert_eq!(result.data_bytes, data.len() as u64);
        assert_eq!(std::fs::read(root.join("retry/source.txt")).unwrap(), data);

        let max = crate::sender::MAX_NACKS;
        cfg.transfer.bad_checksum_writes = max + 1;
        let stats = Arc::new(Stats::default());
        let opts = Options { stats: Some(stats.clone()), ..opts };
        let err = client::push(&cfg, &source.to_string_lossy(), "127.0.0.1", "fail", &opts).unwrap_err();
        assert!(format!("{err:#}").contains(&format!("exceeded its {max} retransmissions")), "{err:#}");
        assert_eq!(Stats::get(&stats.retransmits), u64::from(max));
        assert!(!root.join("fail/source.txt").exists());
        drop(stop);
        server.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pre_auth_places_are_capped_per_address() {
        let n = Arc::new(Mutex::new(super::PreAuthCount::default()));
        let ip = |i: u8| IpAddr::from([100, 64, 0, i]);
        let mut held: Vec<PreAuth> = (0..MAX_PRE_AUTH_PER_IP).map(|_| PreAuth::take(&n, ip(1)).unwrap()).collect();
        assert!(PreAuth::take(&n, ip(1)).is_none(), "one address cannot take more");
        assert!(PreAuth::take(&n, ip(2)).is_some(), "others still get in (and their place is freed on drop)");
        held[0].release();
        held[0].release(); // a second release frees nothing more
        held.push(PreAuth::take(&n, ip(1)).expect("a released place is free again"));
        assert!(PreAuth::take(&n, ip(1)).is_none());
        drop(held);
        assert_eq!(n.lock().unwrap().total, 0);
        assert!(n.lock().unwrap().per_ip.is_empty(), "every exit path frees its place");
        let all: Vec<PreAuth> =
            (0..MAX_PRE_AUTH).map(|i| PreAuth::take(&n, ip((i / MAX_PRE_AUTH_PER_IP) as u8)).unwrap()).collect();
        assert!(PreAuth::take(&n, ip(200)).is_none(), "the global cap still holds");
        drop(all);
    }

    #[test]
    fn list_dir_orders_folders_first() {
        let d = std::env::temp_dir().join(format!("tailpipe-listdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for sub in ["b", "A"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        for f in ["c", "B.txt", ".0123456789abcdef0123456789abcdef.tsft.part"] {
            std::fs::write(d.join(f), b"x").unwrap();
        }
        let (entries, total) = super::list_dir(&d, 100).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(names, ["A", "b", "B.txt", "c"]);
        assert_eq!(total, 4);
        assert!(entries[0].is_dir() && !entries[2].is_dir());
        let (entries, total) = super::list_dir(&d, 3).unwrap();
        assert_eq!((entries.len(), total), (3, 4));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn overlapping_sessions() {
        let (a, ab, b) = (Path::new("/r/a"), Path::new("/r/a/b"), Path::new("/r/b"));
        assert!(collides(a, true, ab, false));
        assert!(collides(ab, false, a, true));
        assert!(collides(a, true, a, true));
        assert!(!collides(a, false, ab, false), "two pulls may share a tree");
        assert!(!collides(a, true, b, true), "siblings are independent");
        assert!(!collides(Path::new("/r/ab"), true, a, true), "prefix of a name is not a parent");
    }

    #[test]
    fn pushes_differing_only_in_case_collide_on_windows() {
        let (photos, upper) = (Path::new(r"C:\share\Photos"), Path::new(r"C:\share\photos\2024"));
        assert_eq!(collides(photos, true, upper, true), cfg!(windows));
        assert_eq!(collides(Path::new(r"C:\share\PHOTOS"), true, photos, false), cfg!(windows));
    }

    #[test]
    fn big_client_slabs_do_not_multiply_the_server_pools() {
        let t = crate::config::TransferConfig::default(); // 64 / 96 slabs, budget 256 MiB
        let pools = |t: &crate::config::TransferConfig, slab_mib: usize| {
            let s = session_transfer(t, slab_mib << 20);
            s.validate().unwrap();
            (s.max_pool_slabs_tx, s.max_pool_slabs_rx)
        };
        // Up to 4 MiB: 0.3.0 behaviour.
        assert_eq!(pools(&t, 1), (64, 96));
        assert_eq!(pools(&t, 4), (64, 96));
        // Bigger slabs: max(count x 4 MiB, 256 MiB) / slab.
        assert_eq!(pools(&t, 8), (32, 48));
        assert_eq!(pools(&t, 16), (16, 24));
        // A bigger budget allows more, never more than configured.
        let big = crate::config::TransferConfig { memory_budget_mib: 1024, ..t.clone() };
        assert_eq!(pools(&big, 16), (64, 64));
        // Never below 8.
        let small = crate::config::TransferConfig {
            memory_budget_mib: 64,
            max_pool_slabs_tx: 8,
            max_pool_slabs_rx: 12,
            ..t.clone()
        };
        assert_eq!(pools(&small, 16), (8, 8));
        // Only the pools change.
        let s = session_transfer(&t, 16 << 20);
        assert_eq!(
            format!("{:?}", crate::config::TransferConfig { max_pool_slabs_tx: 64, max_pool_slabs_rx: 96, ..s }),
            format!("{t:?}")
        );
    }

    #[test]
    fn adaptive_pull_never_exceeds_the_server_cap() {
        let hello = |level: u8, flags: u32| Hello {
            proto_ver: PROTO_VER,
            slab_size: 4 << 20,
            streams: 4,
            zstd_level: level,
            client_flags: flags,
            op: op::PULL,
            namespace: String::new(),
            path: String::new(),
        };
        let adaptive = client_flag::ADAPTIVE_ZSTD;
        assert_eq!(session_zstd(&hello(9, adaptive), false, 3), (3, Some(3)));
        assert_eq!(session_zstd(&hello(1, adaptive), false, 3), (1, Some(3)));
        assert_eq!(session_zstd(&hello(6, 0), false, 3), (3, None), "an old client: fixed level");
        assert_eq!(session_zstd(&hello(6, adaptive), true, 3), (3, None), "a push: the client adapts");
        assert_eq!(session_zstd(&hello(0, adaptive), false, 0), (1, Some(1)));
        // The sender's controller, always network-bound, stays within the cap.
        let (mut level, cap) = session_zstd(&hello(1, adaptive), false, 3);
        let cap = cap.unwrap();
        for _ in 0..10 {
            level = crate::sender::next_level(level, cap, 1.0, 0.0, 5);
            assert!(level <= 3, "{level}");
        }
        assert_eq!(level, 3);
    }

    /// A connected loopback pair: (client side, server side).
    fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        (c, s)
    }

    #[test]
    fn bench_accept_drops_a_redialled_stream_index_at_once() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let (ab, st) = (Abort::new(), BenchState::default());
        let (mut first, first_srv) = pair();
        tx.send((0u8, first_srv)).unwrap();
        let mut dups = Vec::new();
        for _ in 0..5 {
            let (c, s) = pair();
            tx.send((0u8, s)).unwrap();
            dups.push(c);
        }
        drop(tx);
        std::thread::scope(|sc| {
            let (ab, st) = (&ab, &st);
            sc.spawn(move || bench_accept(sc, rx, 2, true, ab, st));
            // Every duplicate is closed by the server while the first stream still runs.
            for mut d in dups {
                d.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut b = [0u8; 1];
                match d.read(&mut b) {
                    Ok(0) => {}
                    Err(e) if e.kind() != ErrorKind::WouldBlock && e.kind() != ErrorKind::TimedOut => {}
                    r => panic!("a duplicate stays open: {r:?}"),
                }
            }
            first.write_all(&[7u8; 1000]).unwrap();
            drop(first);
        });
        assert_eq!(st.bytes.load(Ordering::SeqCst), 1000);
        assert_eq!(st.socks.lock().unwrap().len(), 1, "only the bound stream is kept");
        assert!(st.first_bind.get().is_some());
    }

    #[test]
    fn bench_reports_count_from_the_first_data_bind() {
        let (mut client, srv) = pair();
        let ab = Abort::new();
        let ctrl = Control::spawn(srv, ab.clone(), Duration::from_secs(10)).unwrap();
        let st = BenchState::default();
        let start = Instant::now();
        let reports = std::thread::scope(|sc| {
            let fb = &st.first_bind;
            sc.spawn(move || {
                // The client dials its streams for a while after HELLO_ACK.
                std::thread::sleep(Duration::from_millis(400));
                let _ = fb.set(Instant::now());
            });
            let reader = sc.spawn(move || {
                let mut got = Vec::new();
                while got.len() < 3 {
                    if let Msg::BenchReport { elapsed_ms, .. } = crate::proto::read_msg(&mut client).unwrap() {
                        got.push(elapsed_ms);
                    }
                }
                write_msg(
                    &mut client,
                    &Msg::Finish(crate::proto::SessionTotals { files: 0, raw_bytes: 0, wire_bytes: 0 }),
                )
                .unwrap();
                (got, client)
            });
            let ended = bench_reports(&ctrl, start, &st);
            assert_eq!(ended, "finished by the client");
            reader.join().unwrap()
        });
        let (got, _client) = reports;
        // At 250 ms nothing is bound yet; at 500 and 750 ms the bind was about 400 ms in.
        assert_eq!(got[0], 0, "{got:?}");
        assert!((50..=250).contains(&got[1]), "{got:?}");
        assert!((300..=500).contains(&got[2]), "{got:?}");
        ctrl.close(Duration::from_millis(100));
    }
}
