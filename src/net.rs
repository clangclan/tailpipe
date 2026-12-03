//! Socket setup and Tailscale address rules (spec §2).

use anyhow::{Context, Result, bail};
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::abort::Abort;

/// 100.64.0.0/10 (CGNAT, used for Tailscale IPv4) or fd7a:115c:a1e0::/48 (Tailscale ULA).
pub fn is_tailscale_ip(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => is_tailscale_v4(v4),
        IpAddr::V6(v6) => is_tailscale_v6(v6),
    }
}

fn is_tailscale_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (o[1] & 0xC0) == 64
}

fn is_tailscale_v6(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
}

/// Unwrap IPv4-mapped IPv6 addresses.
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

pub fn peer_allowed(ip: IpAddr, allow_loopback: bool) -> bool {
    let ip = canonical_ip(ip);
    is_tailscale_ip(ip) || (allow_loopback && ip.is_loopback())
}

/// Every Tailscale address assigned to a local interface.
pub fn tailscale_addrs() -> Vec<IpAddr> {
    tailscale_addrs_checked().0
}

/// The Tailscale-range addresses of the Tailscale interface, and whether that interface was
/// identified by name. ISP carrier-grade NAT also hands out 100.64.0.0/10 addresses; when no
/// interface can be identified, every address in the Tailscale ranges is returned (`false`).
pub fn tailscale_addrs_checked() -> (Vec<IpAddr>, bool) {
    let ifs: Vec<(String, IpAddr)> = if_addrs::get_if_addrs()
        .map(|ifs| ifs.into_iter().map(|i| (i.name.clone(), i.ip())).collect())
        .unwrap_or_default();
    pick_tailscale(&ifs)
}

/// Whether an interface name is Tailscale's: the Windows adapter is named "Tailscale" (we
/// accept any name containing it), Linux uses `tailscale0`, macOS a `utun` device.
fn is_tailscale_iface(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    if cfg!(windows) { n.contains("tailscale") } else { n.starts_with("tailscale") || n.starts_with("utun") }
}

fn pick_tailscale(ifs: &[(String, IpAddr)]) -> (Vec<IpAddr>, bool) {
    let in_range: Vec<&(String, IpAddr)> = ifs.iter().filter(|(_, ip)| is_tailscale_ip(*ip)).collect();
    let named: Vec<&(String, IpAddr)> = in_range.iter().copied().filter(|(n, _)| is_tailscale_iface(n)).collect();
    let identified = !named.is_empty();
    let mut v: Vec<IpAddr> = if identified { named } else { in_range }.into_iter().map(|(_, ip)| *ip).collect();
    v.sort();
    v.dedup();
    (v, identified)
}

pub fn listen(addr: SocketAddr, sockbuf: usize) -> Result<TcpListener> {
    let s = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        let _ = s.set_only_v6(true);
    }
    #[cfg(unix)]
    s.set_reuse_address(true)?;
    // Accepted sockets inherit the receive buffer; setting it before listen() lets the
    // window-scale option be negotiated for large windows.
    let _ = s.set_recv_buffer_size(sockbuf);
    let _ = s.set_send_buffer_size(sockbuf);
    s.bind(&addr.into()).with_context(|| format!("bind {addr}"))?;
    s.listen(128)?;
    Ok(s.into())
}

pub fn connect(addr: SocketAddr, sockbuf: usize, timeout: Duration) -> Result<TcpStream> {
    let s = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    let _ = s.set_recv_buffer_size(sockbuf);
    let _ = s.set_send_buffer_size(sockbuf);
    s.connect_timeout(&addr.into(), timeout).with_context(|| format!("connect to {addr}"))?;
    Ok(s.into())
}

/// [`connect`] that returns as soon as `ab` is triggered. The connect itself goes on in a
/// helper thread (at most `timeout`), whose socket is then dropped.
pub fn connect_abortable(addr: SocketAddr, sockbuf: usize, timeout: Duration, ab: &Abort) -> Result<TcpStream> {
    if ab.is_set() {
        return Err(ab.err());
    }
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::Builder::new().name("connect".into()).spawn(move || {
        let _ = tx.send(connect(addr, sockbuf, timeout));
    })?;
    crossbeam_channel::select! {
        recv(rx) -> r => r.map_err(|_| anyhow::anyhow!("connect to {addr}: helper thread failed"))?,
        recv(ab.rx()) -> _ => Err(ab.err()),
    }
}

fn keepalive(s: &TcpStream) {
    let ka = TcpKeepalive::new().with_time(Duration::from_secs(10)).with_interval(Duration::from_secs(5));
    let _ = SockRef::from(s).set_tcp_keepalive(&ka);
}

/// Control plane: low latency.
pub fn tune_control(s: &TcpStream) -> Result<()> {
    s.set_nodelay(true)?;
    keepalive(s);
    Ok(())
}

/// Data plane: large buffers, Nagle enabled.
pub fn tune_data(s: &TcpStream, sockbuf: usize) -> Result<()> {
    s.set_nodelay(false)?;
    let r = SockRef::from(s);
    let _ = r.set_send_buffer_size(sockbuf);
    let _ = r.set_recv_buffer_size(sockbuf);
    keepalive(s);
    Ok(())
}

/// Shut `s` down in both directions and wake every thread blocked reading or writing it,
/// whoever holds the handle. On Windows `shutdown` alone leaves a pending `recv` blocked
/// until the peer closes its end; cancelling the socket's pending I/O ends it at once.
pub fn shutdown_now(s: &TcpStream) {
    let _ = s.shutdown(std::net::Shutdown::Both);
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        // SAFETY: the handle is a live socket owned by `s`; a null OVERLAPPED cancels all of
        // its pending I/O and touches no memory of ours.
        unsafe {
            windows_sys::Win32::System::IO::CancelIoEx(s.as_raw_socket() as _, std::ptr::null());
        }
    }
}

/// Close with RST (SO_LINGER = 0).
pub fn reset(s: TcpStream) {
    let _ = SockRef::from(&s).set_linger(Some(Duration::ZERO));
    drop(s);
}

/// Resolve `host` (MagicDNS name or IP) and keep only addresses we are willing to send
/// plaintext to. IPv4 is preferred.
pub fn resolve_peer(host: &str, port: u16, allow_loopback: bool) -> Result<SocketAddr> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .with_context(|| format!("cannot resolve `{host}`"))?
        .map(|a| SocketAddr::new(canonical_ip(a.ip()), a.port()))
        .collect();
    let mut ok: Vec<SocketAddr> = addrs.iter().copied().filter(|a| peer_allowed(a.ip(), allow_loopback)).collect();
    ok.sort_by_key(|a| a.is_ipv6());
    match ok.first() {
        Some(a) => Ok(*a),
        None => bail!(
            "`{host}` resolved to {addrs:?}, none of which is a Tailscale address; \
             Tailpipe only talks over the tailnet (use the peer's MagicDNS name or 100.x address)"
        ),
    }
}

/// A connected loopback pair whose far end the caller keeps open and silent, as a hung or
/// vanished peer would.
#[cfg(test)]
pub(crate) fn silent_pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let far = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (near, _) = l.accept().unwrap();
    (near, far)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tailscale_ranges() {
        assert!(is_tailscale_ip("100.64.0.1".parse().unwrap()));
        assert!(is_tailscale_ip("100.127.255.254".parse().unwrap()));
        assert!(is_tailscale_ip("100.95.254.11".parse().unwrap()));
        assert!(!is_tailscale_ip("100.128.0.1".parse().unwrap()));
        assert!(!is_tailscale_ip("100.63.255.255".parse().unwrap()));
        assert!(!is_tailscale_ip("192.168.0.1".parse().unwrap()));
        assert!(is_tailscale_ip("fd7a:115c:a1e0::5532:bd33".parse().unwrap()));
        assert!(!is_tailscale_ip("fd7a:115c:a1e1::1".parse().unwrap()));
        assert!(is_tailscale_ip("::ffff:100.67.83.84".parse().unwrap()));
        assert!(!peer_allowed("127.0.0.1".parse().unwrap(), false));
        assert!(peer_allowed("127.0.0.1".parse().unwrap(), true));
    }

    #[test]
    fn binds_only_the_tailscale_interface_when_known() {
        let ts = if cfg!(windows) { "Tailscale" } else { "tailscale0" };
        let ifs = vec![
            ("Ethernet".to_string(), "100.70.1.2".parse().unwrap()),
            (ts.to_string(), "100.101.102.103".parse().unwrap()),
            (ts.to_string(), "fd7a:115c:a1e0::1".parse().unwrap()),
            (ts.to_string(), "192.168.1.5".parse().unwrap()),
        ];
        let (v, ok) = pick_tailscale(&ifs);
        assert!(ok);
        assert_eq!(v, ["100.101.102.103".parse::<IpAddr>().unwrap(), "fd7a:115c:a1e0::1".parse().unwrap()]);
        // Renamed adapter: fall back to every address in range.
        let (v, ok) = pick_tailscale(&ifs[..1]);
        assert!(!ok);
        assert_eq!(v, ["100.70.1.2".parse::<IpAddr>().unwrap()]);
        assert_eq!(pick_tailscale(&[]), (vec![], false));
    }

    #[test]
    fn connect_abortable_returns_on_abort() {
        // 10.255.255.1 is not routed here: the connect would hang until its timeout.
        let ab = Abort::new();
        let ab2 = ab.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            ab2.trigger("cancelled");
        });
        let t = std::time::Instant::now();
        let r = connect_abortable("10.255.255.1:47800".parse().unwrap(), 1 << 16, Duration::from_secs(20), &ab);
        assert!(r.is_err());
        assert!(t.elapsed() < Duration::from_secs(5), "took {:?}", t.elapsed());
    }

    #[test]
    fn resolve_refuses_non_tailnet() {
        assert!(resolve_peer("127.0.0.1", 1, false).is_err());
        assert!(resolve_peer("127.0.0.1", 1, true).is_ok());
    }
}
