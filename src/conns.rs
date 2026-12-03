//! Data-connection sources. The client always dials; the server receives connections
//! (routed by SessionID from the accept loop) through an inbox.

use anyhow::{Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender, select};
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::abort::{self, Abort, Slot};
use crate::net;
use crate::proto::encode_data_bind;

/// A data socket write that blocks this long means the path is dead.
pub const DATA_WRITE_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the server waits for a client to (re)dial a data stream.
const INBOX_WAIT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Dialer {
    pub addr: SocketAddr,
    pub session_id: [u8; 16],
    pub sockbuf: usize,
    pub abort: Abort,
}

impl Dialer {
    pub fn dial(&self, idx: u8) -> Result<TcpStream> {
        let mut s = net::connect_abortable(self.addr, self.sockbuf, Duration::from_secs(10), &self.abort)?;
        self.abort.register(Slot::Data(idx), &s);
        net::tune_data(&s, self.sockbuf)?;
        s.set_write_timeout(Some(DATA_WRITE_TIMEOUT))?;
        s.write_all(&encode_data_bind(&self.session_id, idx))?;
        Ok(s)
    }

    /// Dial with exponential backoff (0.5 s .. 8 s, 6 attempts).
    pub fn dial_retry(&self, idx: u8) -> Result<TcpStream> {
        let mut delay = Duration::from_millis(500);
        let mut attempt = 1;
        loop {
            match self.dial(idx) {
                Ok(s) => return Ok(s),
                Err(e) if attempt < 6 => {
                    log::warn!("data stream {idx}: dial attempt {attempt} failed: {e:#}");
                    self.abort.sleep(delay)?;
                    delay *= 2;
                    attempt += 1;
                }
                Err(e) => return Err(e.context(format!("data stream {idx}: giving up after {attempt} attempts"))),
            }
        }
    }
}

/// Server side, sender role: routes inbox connections to per-stream-index queues and
/// closes the previous connection of an index when the client re-dials it. The accept
/// loop has already checked the index and registered the socket with the abort.
pub struct InboxRouter {
    per_idx: Vec<Receiver<TcpStream>>,
    abort: Abort,
    handle: Option<JoinHandle<()>>,
}

impl InboxRouter {
    pub fn new(inbox: Receiver<(u8, TcpStream)>, streams: u8, abort: Abort) -> Self {
        let (txs, rxs): (Vec<Sender<TcpStream>>, Vec<Receiver<TcpStream>>) =
            (0..streams).map(|_| crossbeam_channel::unbounded()).unzip();
        let ab = abort.clone();
        let handle = std::thread::Builder::new()
            .name("inbox-router".into())
            .spawn(move || {
                let mut current: Vec<Option<TcpStream>> = (0..streams).map(|_| None).collect();
                while let Ok(Some((idx, s))) = abort::recv(&inbox, &ab) {
                    let i = idx as usize;
                    if i >= txs.len() {
                        net::reset(s);
                        continue;
                    }
                    if let Some(old) = current[i].take() {
                        net::shutdown_now(&old);
                    }
                    current[i] = s.try_clone().ok();
                    let _ = txs[i].send(s);
                }
            })
            .expect("spawn inbox router");
        InboxRouter { per_idx: rxs, abort, handle: Some(handle) }
    }

    pub fn get(&self, idx: u8) -> Result<TcpStream> {
        let rx = self.per_idx.get(idx as usize).ok_or_else(|| anyhow!("bad stream index {idx}"))?;
        select! {
            recv(rx) -> s => s.map_err(|_| anyhow!("session closed")),
            recv(self.abort.rx()) -> _ => Err(self.abort.err()),
            default(INBOX_WAIT) => bail!("data stream {idx}: client did not connect within {}s", INBOX_WAIT.as_secs()),
        }
    }
}

impl Drop for InboxRouter {
    fn drop(&mut self) {
        // The router thread ends when the registry drops the inbox sender or on abort;
        // don't block here waiting for it.
        self.handle.take();
    }
}

pub enum SendConns {
    Dial(Dialer),
    Inbox(InboxRouter),
}

impl SendConns {
    /// Connection for stream `idx`. `first` = initial connection, otherwise a reconnect.
    pub fn get(&self, idx: u8, first: bool) -> Result<TcpStream> {
        match self {
            SendConns::Dial(d) if first => d.dial(idx).or_else(|_| d.dial_retry(idx)),
            SendConns::Dial(d) => d.dial_retry(idx),
            SendConns::Inbox(r) => r.get(idx),
        }
    }
}

pub enum RecvConns {
    Dial(Dialer),
    Inbox(Receiver<(u8, TcpStream)>),
}
