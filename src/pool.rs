//! Fixed-budget slab pool (spec §4.1) and the block that travels through the pipelines.
//!
//! Buffers are created lazily up to `count` and then recycled forever, so the pool never
//! holds more than `count * buf_len` bytes. Every buffer has the same length
//! (`compress_bound(slab_size)`), which lets compression stages *swap* buffers with their
//! private scratch buffer instead of copying.

use anyhow::Result;
use crossbeam_channel::{Receiver, Sender, select};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::abort::Abort;

pub struct SlabPool {
    tx: Sender<Box<[u8]>>,
    rx: Receiver<Box<[u8]>>,
    count: usize,
    created: AtomicUsize,
    buf_len: usize,
}

impl SlabPool {
    pub fn new(count: usize, slab_size: usize) -> Self {
        let (tx, rx) = crossbeam_channel::bounded(count);
        SlabPool { tx, rx, count, created: AtomicUsize::new(0), buf_len: buf_len_for(slab_size) }
    }

    pub fn buf_len(&self) -> usize {
        self.buf_len
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// Take a free slab, blocking (= backpressure) while all slabs are in flight.
    pub fn acquire(&self, ab: &Abort) -> Result<Box<[u8]>> {
        if let Ok(b) = self.rx.try_recv() {
            return Ok(b);
        }
        // Grow lazily up to the budget.
        let mut n = self.created.load(Ordering::Relaxed);
        while n < self.count {
            match self.created.compare_exchange(n, n + 1, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Ok(new_buf(self.buf_len)),
                Err(cur) => n = cur,
            }
        }
        select! {
            recv(self.rx) -> b => Ok(b.expect("pool channel owned by pool")),
            recv(ab.rx()) -> _ => Err(ab.err()),
        }
    }

    pub fn release(&self, b: Box<[u8]>) {
        debug_assert_eq!(b.len(), self.buf_len);
        let _ = self.tx.try_send(b);
    }

    /// Slabs currently in use.
    pub fn in_use(&self) -> usize {
        self.created.load(Ordering::Relaxed).saturating_sub(self.rx.len())
    }

    /// Fraction of the budget in use (0.0 - 1.0).
    pub fn saturation(&self) -> f64 {
        self.in_use() as f64 / self.count as f64
    }
}

pub fn buf_len_for(slab_size: usize) -> usize {
    zstd::zstd_safe::compress_bound(slab_size)
}

pub fn new_buf(len: usize) -> Box<[u8]> {
    vec![0u8; len].into_boxed_slice()
}

/// A slab travelling through a pipeline.
pub struct Block {
    pub buf: Box<[u8]>,
    /// Valid bytes in `buf`: raw records while packing, payload after compression.
    pub len: usize,
    pub raw_len: usize,
    pub seq: u64,
    pub flags: u8,
    pub comp: u8,
    pub hash: u64,
    /// Sender: file-data bytes in this block that come from compressible file types.
    pub compressible_bytes: u64,
    /// Sender: file-data bytes in this block.
    pub chunk_bytes: u64,
    pub retransmit: bool,
}

impl Block {
    pub fn new(buf: Box<[u8]>) -> Self {
        Block {
            buf,
            len: 0,
            raw_len: 0,
            seq: 0,
            flags: 0,
            comp: 0,
            hash: 0,
            compressible_bytes: 0,
            chunk_bytes: 0,
            retransmit: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_respects_budget() {
        let ab = Abort::new();
        let p = SlabPool::new(2, 1024);
        let a = p.acquire(&ab).unwrap();
        let b = p.acquire(&ab).unwrap();
        assert_eq!(p.in_use(), 2);
        assert!((p.saturation() - 1.0).abs() < 1e-9);
        p.release(a);
        assert_eq!(p.in_use(), 1);
        let c = p.acquire(&ab).unwrap();
        assert_eq!(c.len(), p.buf_len());
        // Exhausted: a third acquire blocks until abort.
        let ab2 = ab.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            ab2.trigger("t");
        });
        assert!(p.acquire(&ab).is_err());
        drop((b, c));
    }
}
