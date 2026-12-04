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
    /// Payload bytes the peer acknowledged. Never goes down on one connection, and unlike
    /// `bytes_out` it does not grow while retransmissions go to a dead peer.
    pub bytes_acked: u64,
    /// Congestion window in bytes.
    pub cwnd: u32,
    pub mss: u32,
}

/// The OS's statistics for `s`, or `None` where unsupported.
pub fn query(s: &TcpStream) -> Option<TcpInfo> {
    imp::query(s)
}

/// Linux's `tcpi_bytes_acked` counts the SYN (and, once acknowledged, the FIN) as one byte
/// each; take those out so acknowledged payload never exceeds the payload sent (`out`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_acked(raw: u64, out: u64) -> u64 {
    raw.saturating_sub(1).min(out)
}

#[cfg(windows)]
mod imp {
    use super::TcpInfo;
    use std::net::TcpStream;
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SIO_TCP_INFO, SOCKET, TCP_INFO_v0, WSAIoctl};

    pub fn query(s: &TcpStream) -> Option<TcpInfo> {
        let version: u32 = 0;
        // SAFETY: TCP_INFO_v0 is plain data; all-zero is a valid value.
        let mut out: TCP_INFO_v0 = unsafe { std::mem::zeroed() };
        let mut returned = 0u32;
        // SAFETY: both buffers live across the synchronous call (no OVERLAPPED) and their
        // sizes are passed exactly; the socket handle is owned by `s` and open.
        let r = unsafe {
            WSAIoctl(
                s.as_raw_socket() as SOCKET,
                SIO_TCP_INFO,
                (&raw const version).cast(),
                size_of::<u32>() as u32,
                (&raw mut out).cast(),
                size_of::<TCP_INFO_v0>() as u32,
                &mut returned,
                std::ptr::null_mut(),
                None,
            )
        };
        if r != 0 || (returned as usize) < size_of::<TCP_INFO_v0>() {
            return None;
        }
        Some(TcpInfo {
            rtt_us: out.RttUs,
            min_rtt_us: out.MinRttUs,
            bytes_out: out.BytesOut,
            bytes_in: out.BytesIn,
            bytes_retrans: out.BytesRetrans as u64,
            bytes_acked: acked_v0(out.BytesOut, out.BytesRetrans, out.BytesInFlight),
            cwnd: out.Cwnd,
            mss: out.Mss,
        })
    }

    /// `TCP_INFO_v0` has no acknowledged-bytes counter: what was sent, minus what was sent
    /// again, minus what is still unacknowledged. `BytesRetrans` is 32-bit; when it wraps the
    /// result jumps up once by 2^32, which callers only use as "it moved".
    pub(super) fn acked_v0(bytes_out: u64, retrans: u32, in_flight: u32) -> u64 {
        bytes_out.saturating_sub(retrans as u64).saturating_sub(in_flight as u64)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::TcpInfo;
    use std::net::TcpStream;
    use std::os::fd::AsRawFd;

    /// The kernel's `struct tcp_info` (include/uapi/linux/tcp.h) up to `tcpi_bytes_retrans`
    /// (Linux 4.19). `libc::tcp_info` stops earlier, so the prefix is declared here and the
    /// length the kernel returns says which fields it filled.
    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)] // the layout needs every field; only some are read
    struct KernelTcpInfo {
        u8s: [u8; 8],
        rto: u32,
        ato: u32,
        snd_mss: u32,
        rcv_mss: u32,
        unacked: u32,
        sacked: u32,
        lost: u32,
        retrans: u32,
        fackets: u32,
        last_data_sent: u32,
        last_ack_sent: u32,
        last_data_recv: u32,
        last_ack_recv: u32,
        pmtu: u32,
        rcv_ssthresh: u32,
        rtt: u32,
        rttvar: u32,
        snd_ssthresh: u32,
        snd_cwnd: u32,
        advmss: u32,
        reordering: u32,
        rcv_rtt: u32,
        rcv_space: u32,
        total_retrans: u32,
        pacing_rate: u64,
        max_pacing_rate: u64,
        bytes_acked: u64,
        bytes_received: u64,
        segs_out: u32,
        segs_in: u32,
        notsent_bytes: u32,
        min_rtt: u32,
        data_segs_in: u32,
        data_segs_out: u32,
        delivery_rate: u64,
        busy_time: u64,
        rwnd_limited: u64,
        sndbuf_limited: u64,
        delivered: u32,
        delivered_ce: u32,
        bytes_sent: u64,
        bytes_retrans: u64,
    }

    const _: () = assert!(size_of::<KernelTcpInfo>() == 216);
    const _: () = assert!(std::mem::offset_of!(KernelTcpInfo, bytes_acked) == 120);

    pub fn query(s: &TcpStream) -> Option<TcpInfo> {
        let mut k = KernelTcpInfo::default();
        let mut len = size_of::<KernelTcpInfo>() as libc::socklen_t;
        // SAFETY: the buffer is plain data of `len` bytes; the kernel writes at most `len`.
        let r =
            unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_TCP, libc::TCP_INFO, (&raw mut k).cast(), &mut len) };
        let len = len as usize;
        let has = |end: usize| len >= end;
        // Fields up to tcpi_bytes_received (Linux 4.1) are required.
        if r != 0 || !has(std::mem::offset_of!(KernelTcpInfo, segs_out)) {
            return None;
        }
        let min_rtt = if has(std::mem::offset_of!(KernelTcpInfo, data_segs_in)) { k.min_rtt } else { 0 };
        let (out, retrans) = if has(size_of::<KernelTcpInfo>()) {
            (k.bytes_sent, k.bytes_retrans)
        } else {
            // Older kernels: acknowledged bytes, retransmissions estimated from segments.
            (k.bytes_acked.saturating_sub(1), k.total_retrans as u64 * k.snd_mss as u64)
        };
        Some(TcpInfo {
            rtt_us: k.rtt,
            min_rtt_us: min_rtt,
            bytes_out: out,
            bytes_in: k.bytes_received,
            bytes_retrans: retrans,
            bytes_acked: super::linux_acked(k.bytes_acked, out),
            cwnd: k.snd_cwnd.saturating_mul(k.snd_mss),
            mss: k.snd_mss,
        })
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::TcpInfo;
    use std::net::TcpStream;

    pub fn query(_: &TcpStream) -> Option<TcpInfo> {
        None
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn loopback_counts_bytes() {
        use super::query;
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        const N: usize = 4 << 20;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (mut b, _) = l.accept().unwrap();
        let reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; 1 << 20];
            let mut got = 0;
            while got < N {
                let n = b.read(&mut buf).unwrap();
                assert!(n > 0, "early EOF");
                got += n;
            }
            b
        });
        a.write_all(&vec![7u8; N]).unwrap();
        let b = reader.join().unwrap();
        let ia = query(&a).expect("TCP info for the writer");
        let ib = query(&b).expect("TCP info for the reader");
        assert!(ia.bytes_out >= N as u64, "writer bytes_out {}", ia.bytes_out);
        assert!(ib.bytes_in >= N as u64, "reader bytes_in {}", ib.bytes_in);
        assert!(ia.mss > 0, "mss {}", ia.mss);
        // The reader consumed everything, so the writer's kernel has seen it acknowledged.
        assert!(ia.bytes_acked >= N as u64, "writer bytes_acked {}", ia.bytes_acked);
        assert!(ia.bytes_acked <= ia.bytes_out, "acked {} > out {}", ia.bytes_acked, ia.bytes_out);
    }

    #[test]
    fn linux_acked_bytes_leave_out_syn_and_fin() {
        use super::linux_acked;
        assert_eq!(linux_acked(4_194_305, 4_194_304), 4_194_304, "the SYN is not data");
        assert_eq!(linux_acked(4_194_306, 4_194_304), 4_194_304, "nor is the FIN");
        assert_eq!(linux_acked(1, 0), 0, "handshake only");
        assert_eq!(linux_acked(0, 0), 0);
        assert_eq!(linux_acked(501, 9000), 500, "data still in flight");
    }

    #[cfg(windows)]
    #[test]
    fn v0_acked_bytes() {
        use super::imp::acked_v0;
        assert_eq!(acked_v0(1000, 100, 200), 700);
        assert_eq!(acked_v0(100, 80, 50), 0, "saturates");
        assert_eq!(acked_v0(0, 0, 0), 0);
    }
}
