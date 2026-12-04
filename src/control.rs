//! Control channel after the handshake: a reader thread (with heartbeat watchdog) and a
//! writer thread (batches BLOCK_ACKs, sends HEARTBEAT every second when idle).

use anyhow::{Result, anyhow};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, select};
use std::io::{BufReader, ErrorKind};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::abort::Abort;
use crate::proto::{MAX_ACKS_PER_MSG, Msg, SESSION_FID, read_msg, write_msg};

const HEARTBEAT_EVERY: Duration = Duration::from_secs(1);
pub(crate) const CONFLICT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub enum Out {
    Msg(Msg),
    /// A block was applied; batched into BLOCK_ACK by the writer.
    Ack(u64),
}

enum In {
    Msg(Msg),
    Closed(String),
}

#[derive(Default)]
struct ConflictWait {
    resolving: bool,
    peer_error: Option<String>,
}

impl ConflictWait {
    fn failed(&mut self, abort: &Abort, reason: String) {
        let reason = self.peer_error.get_or_insert(reason);
        if self.resolving {
            abort.trigger(reason.clone());
        }
    }
}

pub struct Control {
    tx: Option<Sender<Out>>,
    rx: Receiver<In>,
    stream: TcpStream,
    closing: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    /// Disconnects when the writer thread ends.
    writer_done: Receiver<()>,
    abort: Abort,
    conflict_timeout: Duration,
    conflict_wait: Arc<Mutex<ConflictWait>>,
}

impl Control {
    pub fn spawn(stream: TcpStream, abort: Abort, heartbeat_timeout: Duration) -> Result<Control> {
        Self::spawn_with_conflict_timeout(stream, abort, heartbeat_timeout, CONFLICT_TIMEOUT)
    }

    pub(crate) fn spawn_with_conflict_timeout(
        stream: TcpStream,
        abort: Abort,
        heartbeat_timeout: Duration,
        conflict_timeout: Duration,
    ) -> Result<Control> {
        let closing = Arc::new(AtomicBool::new(false));
        let (out_tx, out_rx) = crossbeam_channel::unbounded::<Out>();
        let (in_tx, in_rx) = crossbeam_channel::unbounded::<In>();

        let rs = stream.try_clone()?;
        let mut ws = stream.try_clone()?;
        rs.set_read_timeout(Some(heartbeat_timeout))?;
        let conflict_wait = Arc::new(Mutex::new(ConflictWait::default()));
        let reader_wait = conflict_wait.clone();
        let reader_abort = abort.clone();
        let cl = closing.clone();
        let reader = std::thread::Builder::new().name("ctrl-read".into()).spawn(move || {
            let mut r = BufReader::with_capacity(256 * 1024, rs);
            loop {
                match read_msg(&mut r) {
                    Ok(Msg::Heartbeat(_)) => {}
                    Ok(m) => {
                        if let Msg::FileResult { file_id: SESSION_FID, message, .. } = &m {
                            let reason = crate::session::peer_failed(message).to_string();
                            reader_wait.lock().unwrap().failed(&reader_abort, reason);
                        }
                        if in_tx.send(In::Msg(m)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        if !cl.load(Ordering::SeqCst) {
                            let reason = match e.downcast_ref::<std::io::Error>().map(|e| e.kind()) {
                                Some(ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                                    format!("peer silent for {}s (heartbeat timeout)", heartbeat_timeout.as_secs())
                                }
                                Some(ErrorKind::UnexpectedEof) => "peer closed the control connection".to_string(),
                                _ => format!("control channel error: {e:#}"),
                            };
                            reader_wait.lock().unwrap().failed(&reader_abort, reason.clone());
                            let _ = in_tx.send(In::Closed(reason));
                        }
                        break;
                    }
                }
            }
        })?;

        let cl = closing.clone();
        let ab = abort.clone();
        let (done_tx, writer_done) = crossbeam_channel::bounded::<()>(0);
        let writer = std::thread::Builder::new().name("ctrl-write".into()).spawn(move || {
            let _done = done_tx;
            let mut acks: Vec<u64> = Vec::new();
            let res = (|| -> Result<()> {
                let mut last_write = Instant::now();
                loop {
                    let wait = HEARTBEAT_EVERY.saturating_sub(last_write.elapsed());
                    let first = match out_rx.recv_timeout(wait) {
                        Ok(m) => m,
                        Err(RecvTimeoutError::Timeout) => {
                            write_msg(&mut ws, &Msg::Heartbeat(now_ms()))?;
                            last_write = Instant::now();
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => return Ok(()),
                    };
                    let mut next = Some(first);
                    while let Some(m) = next.take().or_else(|| out_rx.try_recv().ok()) {
                        match m {
                            Out::Ack(s) => {
                                acks.push(s);
                                if acks.len() >= MAX_ACKS_PER_MSG {
                                    write_msg(&mut ws, &Msg::BlockAck(std::mem::take(&mut acks)))?;
                                }
                            }
                            Out::Msg(msg) => {
                                if !acks.is_empty() {
                                    write_msg(&mut ws, &Msg::BlockAck(std::mem::take(&mut acks)))?;
                                }
                                write_msg(&mut ws, &msg)?;
                            }
                        }
                    }
                    if !acks.is_empty() {
                        write_msg(&mut ws, &Msg::BlockAck(std::mem::take(&mut acks)))?;
                    }
                    last_write = Instant::now();
                }
            })();
            if let Err(e) = res
                && !cl.load(Ordering::SeqCst)
            {
                ab.trigger(format!("control channel write failed: {e:#}"));
            }
        })?;

        Ok(Control {
            tx: Some(out_tx),
            rx: in_rx,
            stream,
            closing,
            reader: Some(reader),
            writer: Some(writer),
            writer_done,
            abort,
            conflict_timeout,
            conflict_wait,
        })
    }

    /// Sender for pipeline threads (ACK/NACK/FILE_RESULT).
    pub fn out(&self) -> Sender<Out> {
        self.tx.as_ref().expect("control open").clone()
    }

    pub fn send(&self, m: Msg) -> Result<()> {
        self.tx.as_ref().expect("control open").send(Out::Msg(m)).map_err(|_| anyhow!("control channel closed"))
    }

    /// Next message from the peer (heartbeats are filtered out).
    pub fn recv(&self) -> Result<Msg> {
        select! {
            recv(self.rx) -> m => Self::unwrap(m.ok()),
            recv(self.abort.rx()) -> _ => Err(self.abort.err()),
        }
    }

    pub fn recv_timeout(&self, d: Duration) -> Result<Option<Msg>> {
        select! {
            recv(self.rx) -> m => Self::unwrap(m.ok()).map(Some),
            recv(self.abort.rx()) -> _ => Err(self.abort.err()),
            default(d) => Ok(None),
        }
    }

    pub(crate) fn conflict_deadline(&self) -> Instant {
        Instant::now() + self.conflict_timeout
    }

    /// Wait for the next protocol message without extending the decision deadline on heartbeats
    /// or per-file status updates.
    pub(crate) fn recv_during_conflict(&self, deadline: Instant) -> Result<Msg> {
        let expired = || anyhow!("conflict decision timed out after {:?}", self.conflict_timeout);
        let remaining = deadline.checked_duration_since(Instant::now()).ok_or_else(expired)?;
        self.recv_timeout(remaining)?.ok_or_else(expired)
    }

    /// Let a resolver that waits on the session's abort signal wake if the peer ends the session.
    pub(crate) fn wait_for_local_decision<T>(&self, resolve: impl FnOnce() -> Result<T, String>) -> Result<T> {
        if self.abort.is_set() {
            return Err(self.abort.err());
        }
        {
            let mut wait = self.conflict_wait.lock().unwrap();
            if let Some(reason) = &wait.peer_error {
                return Err(anyhow!("{reason}"));
            }
            wait.resolving = true;
        }
        let result = resolve();
        self.conflict_wait.lock().unwrap().resolving = false;
        if self.abort.is_set() {
            return Err(self.abort.err());
        }
        result.map_err(|reason| anyhow!("{reason}"))
    }

    fn unwrap(m: Option<In>) -> Result<Msg> {
        match m {
            Some(In::Msg(m)) => Ok(m),
            Some(In::Closed(reason)) => Err(anyhow!("{reason}")),
            None => Err(anyhow!("control channel closed")),
        }
    }

    /// Flush pending messages, half-close, and wait (up to `linger`) for the peer to close
    /// too, so that our last message is never lost to a RST. A peer that stops reading
    /// cannot hold this up: whatever is not flushed within `linger` is dropped.
    pub fn close(mut self, linger: Duration) {
        self.closing.store(true, Ordering::SeqCst);
        self.tx.take();
        let deadline = Instant::now() + linger;
        if let Err(RecvTimeoutError::Timeout) = self.writer_done.recv_deadline(deadline) {
            log::debug!("control: the peer is not reading; closing without flushing");
            crate::net::shutdown_now(&self.stream);
        }
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
        let _ = self.stream.shutdown(Shutdown::Write);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        crate::net::shutdown_now(&self.stream);
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::SeqCst);
        self.tx.take();
        crate::net::shutdown_now(&self.stream);
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_control_wait_can_outlast_the_conflict_deadline() {
        let (near, mut far) = crate::net::silent_pair();
        let limit = Duration::from_millis(100);
        let ctrl = Control::spawn_with_conflict_timeout(near, Abort::new(), Duration::from_secs(5), limit).unwrap();
        let peer = std::thread::spawn(move || {
            for tick in 0..4 {
                write_msg(&mut far, &Msg::Heartbeat(tick)).unwrap();
                std::thread::sleep(limit);
            }
            write_msg(&mut far, &Msg::Diff { seq: 0, actions: Vec::new() }).unwrap();
        });
        assert!(matches!(ctrl.recv().unwrap(), Msg::Diff { seq: 0, .. }));
        peer.join().unwrap();
    }

    #[test]
    fn a_disconnected_peer_wakes_a_local_conflict_resolver() {
        let (near, far) = crate::net::silent_pair();
        let abort = Abort::new();
        let ctrl = Control::spawn(near, abort.clone(), Duration::from_secs(10)).unwrap();
        let (resolve, resolving) = crossbeam_channel::bounded::<()>(1);
        let peer = std::thread::spawn(move || {
            resolving.recv().unwrap();
            drop(far);
        });
        let err = ctrl
            .wait_for_local_decision(|| {
                resolve.send(()).unwrap();
                let _ = abort.rx().recv_timeout(Duration::from_secs(3));
                abort.reason().map_or(Ok(()), Err)
            })
            .expect_err("the resolver should abort on disconnect");
        assert!(format!("{err:#}").contains("peer closed the control connection"), "{err:#}");
        peer.join().unwrap();
    }

    #[test]
    fn close_does_not_wait_for_a_silent_peer() {
        let (near, _far) = crate::net::silent_pair();
        let ctrl = Control::spawn(near, Abort::new(), Duration::from_secs(10)).unwrap();
        let t = Instant::now();
        ctrl.close(Duration::from_millis(200));
        assert!(t.elapsed() < Duration::from_secs(3), "close took {:?}", t.elapsed());
    }

    /// Queue far more than the socket buffers hold to a peer that never reads, so the
    /// writer thread blocks in `write`.
    fn stuck_writer() -> (Control, Abort, TcpStream) {
        let (near, far) = crate::net::silent_pair();
        let _ = socket2::SockRef::from(&far).set_recv_buffer_size(4096);
        let _ = socket2::SockRef::from(&near).set_send_buffer_size(4096);
        near.set_write_timeout(Some(crate::conns::DATA_WRITE_TIMEOUT)).unwrap();
        let ab = Abort::new();
        let ctrl = Control::spawn(near, ab.clone(), Duration::from_secs(30)).unwrap();
        let big = "x".repeat(60_000);
        for i in 0..400 {
            ctrl.send(Msg::FileResult { file_id: i, status: 0, message: big.clone() }).unwrap();
        }
        std::thread::sleep(Duration::from_millis(300));
        (ctrl, ab, far)
    }

    #[test]
    fn close_does_not_wait_for_a_peer_that_never_reads() {
        let (ctrl, _ab, _far) = stuck_writer();
        let t = Instant::now();
        ctrl.close(Duration::from_secs(1));
        assert!(t.elapsed() < Duration::from_secs(4), "close took {:?}", t.elapsed());
    }

    #[test]
    fn cancel_then_close_with_a_peer_that_never_reads() {
        let (ctrl, ab, _far) = stuck_writer();
        let t = Instant::now();
        ab.trigger("cancelled by the user");
        assert!(ctrl.recv().is_err());
        crate::session::close(ctrl, &Err(anyhow!("cancelled by the user")));
        assert!(t.elapsed() < Duration::from_secs(5), "cancel + close took {:?}", t.elapsed());
    }
}
