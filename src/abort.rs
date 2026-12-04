//! Session-wide cancellation.
//!
//! Every blocking wait in the pipelines selects on [`Abort::rx`], and every socket of the
//! session is registered here so that `trigger` can unblock threads stuck in socket I/O.

use anyhow::{Result, anyhow};
use crossbeam_channel::{Receiver, Sender, select};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone)]
pub struct Abort(Arc<Inner>);

struct Inner {
    flag: AtomicBool,
    tx: Mutex<Option<Sender<()>>>,
    rx: Receiver<()>,
    reason: Mutex<Option<String>>,
    /// At most one socket per slot: registering a slot again replaces (and closes our
    /// handle of) the previous socket, so handles never pile up across reconnects.
    sockets: Mutex<Vec<(Slot, TcpStream)>>,
}

/// What a registered socket is used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// Data stream with this index.
    Data(u8),
    /// The client's connection while it connects and authenticates.
    Handshake,
}

impl Default for Abort {
    fn default() -> Self {
        Self::new()
    }
}

impl Abort {
    pub fn new() -> Self {
        let (tx, rx) = crossbeam_channel::bounded(0);
        Abort(Arc::new(Inner {
            flag: AtomicBool::new(false),
            tx: Mutex::new(Some(tx)),
            rx,
            reason: Mutex::new(None),
            sockets: Mutex::new(Vec::new()),
        }))
    }

    /// Cancel the session. The first reason wins.
    pub fn trigger(&self, reason: impl Into<String>) {
        {
            let mut r = self.0.reason.lock().unwrap();
            if r.is_none() {
                *r = Some(reason.into());
            }
        }
        self.0.flag.store(true, Ordering::SeqCst);
        // Dropping the sender disconnects `rx`, which wakes every `select!` waiting on it.
        self.0.tx.lock().unwrap().take();
        self.shutdown_sockets();
    }

    pub fn is_set(&self) -> bool {
        self.0.flag.load(Ordering::SeqCst)
    }

    pub fn reason(&self) -> Option<String> {
        self.0.reason.lock().unwrap().clone()
    }

    pub fn rx(&self) -> &Receiver<()> {
        &self.0.rx
    }

    pub fn err(&self) -> anyhow::Error {
        anyhow!("session aborted: {}", self.reason().unwrap_or_else(|| "unknown reason".into()))
    }

    /// Track a socket so that `trigger`/`shutdown_sockets` can unblock its users. A socket
    /// already registered for `slot` is forgotten (our handle of it is closed).
    pub fn register(&self, slot: Slot, s: &TcpStream) {
        let _ = self.try_register(slot, s);
    }

    pub(crate) fn try_register(&self, slot: Slot, s: &TcpStream) -> std::io::Result<()> {
        let c = s.try_clone()?;
        let mut v = self.0.sockets.lock().unwrap();
        if self.is_set() {
            crate::net::shutdown_now(&c);
        }
        v.retain(|(k, _)| *k != slot);
        v.push((slot, c));
        Ok(())
    }

    /// Forget the socket of `slot` (closing our handle, so that the owner's close or
    /// `net::reset` really ends the connection).
    pub fn deregister(&self, slot: Slot) {
        self.0.sockets.lock().unwrap().retain(|(k, _)| *k != slot);
    }

    /// Number of sockets currently tracked.
    pub fn registered(&self) -> usize {
        self.0.sockets.lock().unwrap().len()
    }

    pub fn shutdown_sockets(&self) {
        for (_, s) in self.0.sockets.lock().unwrap().iter() {
            crate::net::shutdown_now(s);
        }
    }

    /// Sleep that ends early on abort. Returns `Err` if aborted.
    pub fn sleep(&self, d: Duration) -> Result<()> {
        select! {
            recv(self.0.rx) -> _ => Err(self.err()),
            default(d) => Ok(()),
        }
    }
}

/// Receive from `rx` unless the session is aborted. `Ok(None)` = channel closed.
pub fn recv<T>(rx: &Receiver<T>, ab: &Abort) -> Result<Option<T>> {
    select! {
        recv(rx) -> m => Ok(m.ok()),
        recv(ab.rx()) -> _ => Err(ab.err()),
    }
}

/// Send to a bounded channel unless the session is aborted.
pub fn send<T>(tx: &Sender<T>, v: T, ab: &Abort) -> Result<()> {
    select! {
        send(tx, v) -> r => r.map_err(|_| anyhow!("pipeline channel closed")),
        recv(ab.rx()) -> _ => Err(ab.err()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_wakes_blocked_receivers() {
        let ab = Abort::new();
        let (_tx, rx) = crossbeam_channel::bounded::<u32>(1);
        let ab2 = ab.clone();
        let h = std::thread::spawn(move || recv(&rx, &ab2));
        std::thread::sleep(Duration::from_millis(50));
        ab.trigger("test");
        assert!(h.join().unwrap().is_err());
        assert_eq!(ab.reason().as_deref(), Some("test"));
        ab.trigger("second");
        assert_eq!(ab.reason().as_deref(), Some("test"));
    }

    #[test]
    fn trigger_wakes_a_thread_blocked_reading_a_silent_socket() {
        use std::io::Read;
        let (near, _far) = crate::net::silent_pair();
        let ab = Abort::new();
        ab.register(Slot::Data(0), &near);
        let h = std::thread::spawn(move || {
            let mut near = near;
            let _ = near.read(&mut [0u8; 16]);
        });
        std::thread::sleep(Duration::from_millis(100));
        let t = std::time::Instant::now();
        ab.trigger("test");
        while !h.is_finished() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(h.is_finished(), "the reader is still blocked {:?} after the abort", t.elapsed());
    }

    #[test]
    fn a_slot_holds_one_socket() {
        let ab = Abort::new();
        let pairs: Vec<_> = (0..5).map(|_| crate::net::silent_pair()).collect();
        for (near, _) in &pairs {
            ab.register(Slot::Data(1), near);
            ab.register(Slot::Data(1), near);
        }
        ab.register(Slot::Handshake, &pairs[0].0);
        assert_eq!(ab.registered(), 2);
        ab.deregister(Slot::Data(1));
        ab.deregister(Slot::Data(7));
        assert_eq!(ab.registered(), 1);
    }

    #[test]
    fn reset_of_a_deregistered_socket_reaches_the_peer() {
        use std::io::Read;
        let (near, mut far) = crate::net::silent_pair();
        let ab = Abort::new();
        ab.register(Slot::Data(0), &near);
        ab.deregister(Slot::Data(0));
        crate::net::reset(near);
        far.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let e = far.read(&mut [0u8; 4]).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "{e}");
    }
}
