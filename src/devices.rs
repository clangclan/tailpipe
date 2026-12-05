//! Machines on this PC's tailnet (`tailscale status --json`) and a reachability probe.

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// One machine of the tailnet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// A stable key that is unique in the tailnet: the Tailscale node ID (`ID`), else the MagicDNS
    /// name, else the address, else the host name. Host names are not unique.
    pub id: String,
    /// Tailscale `HostName`.
    pub name: String,
    /// MagicDNS name without the trailing dot (may be empty).
    pub dns_name: String,
    /// First Tailscale address, IPv4 preferred.
    pub ip: Option<IpAddr>,
    pub os: String,
    pub online: bool,
    /// This PC.
    pub is_self: bool,
}

/// Tailscale runs but is not connected (`BackendState` is not `Running`, e.g. `NeedsLogin` or
/// `Stopped`): the peers it still reports are stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotRunning {
    pub state: String,
}

impl std::fmt::Display for NotRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Tailscale is not running (state: {})", self.state)
    }
}

impl std::error::Error for NotRunning {}

/// Devices in `tailscale status --json` output: this PC first, then online before
/// offline, then by name (case-insensitive). Fails with [`NotRunning`] when Tailscale is not
/// connected.
pub fn parse_status(json: &str) -> Result<Vec<Device>> {
    let st: RawStatus = serde_json::from_str(json).context("unreadable `tailscale status --json` output")?;
    if let Some(state) = st.backend_state.filter(|s| s != "Running") {
        return Err(NotRunning { state }.into());
    }
    let mut v: Vec<Device> = st.me.into_iter().map(|n| n.into_device(true)).collect();
    v.extend(st.peer.unwrap_or_default().into_values().map(|n| n.into_device(false)));
    v.sort_by_cached_key(|d| (!d.is_self, !d.online, d.name.to_lowercase()));
    Ok(v)
}

#[derive(Deserialize)]
struct RawStatus {
    #[serde(rename = "BackendState", default)]
    backend_state: Option<String>,
    #[serde(rename = "Self")]
    me: Option<RawNode>,
    #[serde(rename = "Peer", default)]
    peer: Option<HashMap<String, RawNode>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawNode {
    /// The stable node ID (`ID` in `tailscale status --json`).
    #[serde(rename = "ID", alias = "StableID")]
    id: String,
    #[serde(rename = "HostName")]
    host_name: String,
    #[serde(rename = "DNSName")]
    dns_name: String,
    #[serde(rename = "OS")]
    os: String,
    #[serde(rename = "TailscaleIPs")]
    ips: Option<Vec<String>>,
    #[serde(rename = "Online")]
    online: bool,
}

impl RawNode {
    fn into_device(self, is_self: bool) -> Device {
        let ips: Vec<IpAddr> = self.ips.unwrap_or_default().iter().filter_map(|s| s.parse().ok()).collect();
        let ip = ips.iter().find(|a| a.is_ipv4()).or(ips.first()).copied();
        let dns_name = self.dns_name.trim_end_matches('.').to_string();
        let id = [self.id.trim().to_string(), dns_name.clone(), ip.map(|a| a.to_string()).unwrap_or_default()]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| self.host_name.clone());
        Device { id, name: self.host_name, dns_name, ip, os: self.os, online: self.online || is_self, is_self }
    }
}

/// The `tailscale` command line tool, on `PATH` or in a standard install location.
pub fn tailscale_exe() -> Option<PathBuf> {
    let name = if cfg!(windows) { "tailscale.exe" } else { "tailscale" };
    let on_path =
        std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(name)).find(|f| f.is_file()));
    #[cfg(windows)]
    let locations = [r"C:\Program Files\Tailscale\tailscale.exe"];
    #[cfg(target_os = "macos")]
    let locations = [
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/opt/homebrew/bin/tailscale",
        "/usr/local/bin/tailscale",
    ];
    #[cfg(not(any(windows, target_os = "macos")))]
    let locations: [&str; 0] = [];
    on_path.or_else(|| locations.into_iter().map(PathBuf::from).find(|p| p.is_file()))
}

/// This PC's tailnet, from `tailscale status --json` (at most 5 s).
pub fn list() -> Result<Vec<Device>> {
    const BUDGET: Duration = Duration::from_secs(5);
    let exe = tailscale_exe().ok_or_else(|| anyhow!("Tailscale is not installed (no `tailscale` command found)"))?;
    let mut cmd = Command::new(&exe);
    cmd.args(["status", "--json"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(target_os = "macos")]
    cmd.env("TAILSCALE_BE_CLI", "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().with_context(|| format!("cannot run {}", exe.display()))?;
    // Read both pipes on threads so a chatty child cannot block on a full pipe.
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let out_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + BUDGET;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("`tailscale status` did not answer within {} s", BUDGET.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let (stdout, stderr) = (out_t.join().unwrap_or_default(), err_t.join().unwrap_or_default());
    if !status.success() && stdout.trim().is_empty() {
        bail!("`tailscale status` failed: {}", stderr.trim());
    }
    parse_status(&stdout)
}

/// True if a TCP connection to `addr` succeeds within `timeout`.
pub fn probe(addr: SocketAddr, timeout: Duration) -> bool {
    TcpStream::connect_timeout(&addr, timeout).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};
    use std::time::Instant;

    const STATUS: &str = r#"{
      "Version": "1.90.0",
      "BackendState": "Running",
      "Self": {
        "HostName": "DESK-PC",
        "DNSName": "desk-pc.tail1234.ts.net.",
        "OS": "windows",
        "TailscaleIPs": ["100.101.1.1", "fd7a:115c:a1e0::1"],
        "Online": true
      },
      "Peer": {
        "nodekey:bbb": {
          "ID": "nBBB",
          "HostName": "old-mac",
          "DNSName": "old-mac.tail1234.ts.net.",
          "OS": "macOS",
          "TailscaleIPs": ["100.101.1.3"],
          "Online": false
        },
        "nodekey:aaa": {
          "ID": "nAAA",
          "HostName": "HOME-NAS",
          "DNSName": "home-nas.tail1234.ts.net.",
          "OS": "windows",
          "TailscaleIPs": ["fd7a::2", "100.101.1.2"],
          "Online": true
        }
      }
    }"#;

    #[test]
    fn parses_status_json() {
        let d = parse_status(STATUS).unwrap();
        let names: Vec<&str> = d.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["DESK-PC", "HOME-NAS", "old-mac"]);
        assert!(d[0].is_self && !d[1].is_self && !d[2].is_self);
        assert_eq!(d[1].ip, Some(IpAddr::V4(Ipv4Addr::new(100, 101, 1, 2))));
        assert_eq!(d[1].os, "windows");
        assert_eq!(d[1].dns_name, "home-nas.tail1234.ts.net");
        assert!(d[1].online);
        assert!(!d[2].online);
        assert_eq!((d[1].id.as_str(), d[2].id.as_str()), ("nAAA", "nBBB"));
        assert_eq!(d[0].id, "desk-pc.tail1234.ts.net", "no ID: the DNS name");
    }

    #[test]
    fn same_host_names_get_distinct_ids() {
        let json = r#"{"BackendState": "Running", "Peer": {
            "a": {"HostName": "NAS", "DNSName": "nas.t.ts.net.", "TailscaleIPs": ["100.64.1.1"], "Online": true},
            "b": {"HostName": "NAS", "TailscaleIPs": ["100.64.1.2"], "Online": true},
            "c": {"HostName": "NAS", "ID": "nC", "Online": true}
        }}"#;
        let mut ids: Vec<String> = parse_status(json).unwrap().into_iter().map(|d| d.id).collect();
        ids.sort();
        assert_eq!(ids, ["100.64.1.2", "nC", "nas.t.ts.net"]);
    }

    #[test]
    fn a_stopped_tailscale_lists_no_peers() {
        let json = STATUS.replace(r#""BackendState": "Running""#, r#""BackendState": "NeedsLogin""#);
        let e = parse_status(&json).unwrap_err();
        assert_eq!(e.downcast_ref::<NotRunning>(), Some(&NotRunning { state: "NeedsLogin".into() }));
    }

    #[test]
    fn parses_status_without_peers() {
        let d = parse_status(r#"{"Self": {"HostName": "solo", "TailscaleIPs": []}, "Peer": null}"#).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].ip, None);
        assert!(parse_status("not json").is_err());
    }

    #[test]
    fn probe_detects_listener() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        assert!(probe(addr, Duration::from_millis(500)));
        drop(l);
        let t = Instant::now();
        assert!(!probe(addr, Duration::from_millis(500)));
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }

    /// Prints this PC's tailnet (run by hand: cargo test devices -- --ignored --nocapture).
    #[test]
    #[ignore]
    fn print_real_devices() {
        for d in list().unwrap() {
            println!("{d:?}");
        }
    }
}
