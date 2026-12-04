//! Per-connection TCP statistics from the operating system (design: auto-tune §5).
//!
//! Windows: `WSAIoctl(SIO_TCP_INFO)` version 0 (no elevation needed). Linux: `getsockopt(TCP_INFO)`.
//! Elsewhere, or when the call fails, [`query`] returns `None` and callers fall back to the
//! application's own byte counters.

use std::net::TcpStream;

/// A snapshot of one TCP connection. Byte counters are cumulative for the connection's life.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TcpInfo {
    /// Smoothed round-trip time in microseconds.
    pub rtt_us: u32,
    /// Smallest round-trip time seen, in microseconds (0 when the OS does not report it).
    pub min_rtt_us: u32,
    /// Payload bytes sent, retransmissions included.
    pub bytes_out: u64,
    /// Payload bytes received.
    pub bytes_in: u64,
    /// Payload bytes sent again (retransmissions).
    pub bytes_retrans: u64,
    /// Congestion window in bytes.
    pub cwnd: u32,
    pub mss: u32,
}

/// The OS's statistics for `s`, or `None` where unsupported.
pub fn query(s: &TcpStream) -> Option<TcpInfo> {
    let _ = s;
    None // implemented in the core task (plan Task 1)
}
