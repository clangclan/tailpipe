//! The peer picker's model: the tailnet's devices (fetched in the background), whether each
//! runs Tailpipe (a 1 s port probe), and the chosen peer or a typed host.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui::Color32;
use serde::{Deserialize, Serialize};

use super::theme::Palette;
use crate::devices::Device;

/// Most port probes that run at once.
const PROBE_THREADS: usize = 8;

/// A device as listed; `has_tailpipe` is `None` until probed (and for offline devices).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceView {
    pub dev: Device,
    pub has_tailpipe: Option<bool>,
}

/// Where transfers go: an address to connect to and the name to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub host: String,
    pub label: String,
}

/// What the user picked: a listed device (by its unique [`Device::id`]; `name` is only for
/// showing it while it is not listed) or a typed host name / address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Choice {
    Device { id: String, name: String },
    Typed(String),
}

/// The dot in front of a device name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dot {
    /// Online and Tailpipe answers.
    Ready,
    /// Online, not probed yet.
    Checking,
    /// Online without Tailpipe, or offline.
    Unavailable,
}

pub enum Update {
    List(Result<Vec<Device>, String>),
    /// Tailscale is not connected: no peers, and this notice.
    Down(String),
    /// Whether Tailpipe answers on the device with this [`Device::id`].
    Probe {
        id: String,
        ok: bool,
    },
}

struct Scan {
    port: u16,
    replies: Sender<Update>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

/// Shown when Tailscale runs but is not connected (it needs a login, or it was turned off).
pub fn down_notice(state: &str) -> String {
    format!("Tailscale에 연결되어 있지 않습니다 (로그인이 필요하거나 꺼져 있음). 상태: {state}")
}

pub struct DeviceList {
    /// Other devices (this PC is left out).
    pub devices: Vec<DeviceView>,
    pub selected: Option<Choice>,
    /// A device saved by an older version (an id or a name), chosen once the list arrives.
    pub legacy: Option<String>,
    /// The "직접 입력" text.
    pub manual: String,
    pub error: Option<String>,
    pub loading: bool,
    scans: Option<Sender<Scan>>,
    port: Option<u16>,
    rx: Receiver<Update>,
}

impl Default for DeviceList {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceList {
    pub fn new() -> Self {
        DeviceList {
            devices: Vec::new(),
            selected: None,
            legacy: None,
            manual: String::new(),
            error: None,
            loading: false,
            scans: None,
            port: None,
            rx: crossbeam_channel::never(),
        }
    }

    /// Fetch the device list and probe `port` on each online device, in the background.
    pub fn refresh(&mut self, port: u16, wake: Arc<dyn Fn() + Send + Sync>) {
        if self.loading && self.port == Some(port) {
            return;
        }
        if self.port != Some(port) {
            for device in &mut self.devices {
                device.has_tailpipe = None;
            }
        }
        self.port = Some(port);
        // Each refresh has its own reply channel. An old port or list can never update this view.
        let (replies, rx) = unbounded();
        self.rx = rx;
        self.loading = true;
        if self.scans.is_none() {
            let (tx, requests) = unbounded();
            match std::thread::Builder::new().name("devices".into()).spawn(move || scan_devices(requests)) {
                Ok(_) => self.scans = Some(tx),
                Err(e) => {
                    self.apply(Update::List(Err(format!("기기 목록을 가져오지 못했습니다: {e}"))));
                    return;
                }
            }
        }
        if self.scans.as_ref().unwrap().send(Scan { port, replies, wake }).is_err() {
            self.scans = None;
            self.loading = false;
            self.error = Some("기기 검색 작업이 중단되었습니다.".into());
        }
    }

    /// Apply what the background threads found. True if anything changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(u) = self.rx.try_recv() {
            self.apply(u);
            changed = true;
        }
        changed
    }

    pub fn apply(&mut self, u: Update) {
        match u {
            Update::List(Ok(devs)) => {
                let known: HashMap<String, Option<bool>> =
                    self.devices.iter().map(|d| (d.dev.id.clone(), d.has_tailpipe)).collect();
                self.devices = devs
                    .into_iter()
                    .filter(|d| !d.is_self)
                    .map(|dev| {
                        let has_tailpipe = if dev.online { known.get(&dev.id).copied().flatten() } else { None };
                        DeviceView { dev, has_tailpipe }
                    })
                    .collect();
                self.error = None;
                self.loading = false;
                if let Some(text) = self.legacy.take()
                    && self.selected.is_none()
                {
                    self.selected = Some(self.resolve(&text));
                }
            }
            Update::List(Err(e)) => {
                self.error = Some(e);
                self.loading = false;
            }
            Update::Down(e) => {
                self.devices.clear();
                self.error = Some(e);
                self.loading = false;
            }
            Update::Probe { id, ok } => {
                if let Some(d) = self.devices.iter_mut().find(|d| d.dev.id == id) {
                    d.has_tailpipe = Some(ok);
                }
            }
        }
    }

    /// The listed device with this id.
    pub fn find(&self, id: &str) -> Option<&DeviceView> {
        self.devices.iter().find(|d| d.dev.id == id)
    }

    /// The name to show for `d`: its host name, plus its DNS name or address when another listed
    /// device has the same host name.
    pub fn display_name(&self, d: &DeviceView) -> String {
        let same = |o: &&DeviceView| o.dev.id != d.dev.id && o.dev.name.eq_ignore_ascii_case(&d.dev.name);
        if !self.devices.iter().any(|o| same(&o)) {
            return d.dev.name.clone();
        }
        let short = d.dev.dns_name.split('.').next().unwrap_or("");
        let tag = if !short.is_empty() {
            short.to_string()
        } else {
            d.dev.ip.map(|a| a.to_string()).unwrap_or_else(|| d.dev.id.clone())
        };
        format!("{} ({tag})", d.dev.name)
    }

    /// What `text` means: a listed device's id, else the name of exactly one listed device,
    /// else a typed host.
    pub fn resolve(&self, text: &str) -> Choice {
        let by_id = self.find(text);
        let by_name = || {
            let mut m = self.devices.iter().filter(|d| d.dev.name.eq_ignore_ascii_case(text));
            match (m.next(), m.next()) {
                (Some(d), None) => Some(d),
                _ => None,
            }
        };
        match by_id.or_else(by_name) {
            Some(d) => Choice::Device { id: d.dev.id.clone(), name: d.dev.name.clone() },
            None => Choice::Typed(text.to_string()),
        }
    }

    /// True if `c` can be reached now: a typed host, or a device that is listed.
    pub fn is_available(&self, c: &Choice) -> bool {
        match c {
            Choice::Device { id, .. } => self.find(id).is_some(),
            Choice::Typed(_) => true,
        }
    }

    /// The peer for `c`: a listed device (by its Tailscale IP) or the typed host as is.
    /// `None` for a device that is not listed.
    pub fn peer_for(&self, c: &Choice) -> Option<Peer> {
        match c {
            Choice::Device { id, .. } => {
                let d = self.find(id)?;
                let host = match d.dev.ip {
                    Some(ip) => ip.to_string(),
                    None if !d.dev.dns_name.is_empty() => d.dev.dns_name.clone(),
                    None => d.dev.name.clone(),
                };
                Some(Peer { host, label: self.display_name(d) })
            }
            Choice::Typed(h) => Some(Peer { host: h.clone(), label: h.clone() }),
        }
    }

    /// The chosen peer, if it can be reached.
    pub fn peer(&self) -> Option<Peer> {
        self.peer_for(self.selected.as_ref()?)
    }

    /// The selected device's id (not a typed host).
    pub fn selected_id(&self) -> Option<&str> {
        match self.selected.as_ref()? {
            Choice::Device { id, .. } => Some(id),
            Choice::Typed(_) => None,
        }
    }

    /// The selection as shown in the picker.
    pub fn selected_label(&self) -> Option<String> {
        Some(match self.selected.as_ref()? {
            Choice::Device { id, name } => self.find(id).map(|d| self.display_name(d)).unwrap_or_else(|| name.clone()),
            Choice::Typed(h) => h.clone(),
        })
    }

    /// The dot's colour and the short status shown beside a device.
    pub fn look(d: &DeviceView, pal: &Palette) -> (Color32, bool, &'static str) {
        match Self::dot(d) {
            Dot::Ready => (pal.ok, false, "연결 가능"),
            Dot::Checking => (pal.muted, true, "확인 중…"),
            Dot::Unavailable if d.dev.online => (pal.muted, true, "Tailpipe 없음"),
            Dot::Unavailable => (pal.guide, false, "오프라인"),
        }
    }

    pub fn dot(d: &DeviceView) -> Dot {
        match (d.dev.online, d.has_tailpipe) {
            (true, Some(true)) => Dot::Ready,
            (true, None) => Dot::Checking,
            _ => Dot::Unavailable,
        }
    }
}

fn scan_devices(requests: Receiver<Scan>) {
    while let Ok(first) = requests.recv() {
        let Scan { port, replies, wake } = requests.try_iter().last().unwrap_or(first);
        let update = match crate::devices::list() {
            Ok(v) => Update::List(Ok(v)),
            Err(e) => match e.downcast_ref::<crate::devices::NotRunning>() {
                Some(nr) => Update::Down(down_notice(&nr.state)),
                None if crate::devices::tailscale_exe().is_none() => {
                    Update::List(Err("Tailscale을 찾을 수 없습니다. 기기 이름이나 주소를 직접 입력하세요.".to_string()))
                }
                None => Update::List(Err(format!("기기 목록을 가져오지 못했습니다: {e:#}"))),
            },
        };
        let targets = match &update {
            Update::List(Ok(devices)) => {
                devices.iter().filter(|d| d.online && !d.is_self).filter_map(|d| Some((d.id.clone(), d.ip?))).collect()
            }
            _ => Vec::new(),
        };
        if replies.send(update).is_ok() {
            wake();
            probe_all(targets, port, replies, wake);
        }
    }
}

/// Probe `port` on each target with at most [`PROBE_THREADS`] threads; each answer goes to `tx`.
/// Returns how many threads it started.
fn probe_all(
    targets: Vec<(String, IpAddr)>,
    port: u16,
    tx: Sender<Update>,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> usize {
    let (jobs, rx) = unbounded();
    let n = targets.len().min(PROBE_THREADS);
    for t in targets {
        let _ = jobs.send(t);
    }
    drop(jobs);
    let mut workers = Vec::new();
    for i in 0..n {
        let (rx, tx, wake) = (rx.clone(), tx.clone(), wake.clone());
        let spawned = std::thread::Builder::new().name(format!("probe-{i}")).spawn(move || {
            for (id, ip) in rx {
                let ok = crate::devices::probe(SocketAddr::new(ip, port), Duration::from_secs(1));
                if tx.send(Update::Probe { id, ok }).is_err() {
                    return;
                }
                wake();
            }
        });
        match spawned {
            Ok(worker) => workers.push(worker),
            Err(_) => break,
        }
    }
    let count = workers.len();
    for worker in workers {
        let _ = worker.join();
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, ip: Option<&str>, online: bool, is_self: bool) -> Device {
        Device {
            id: format!("n-{name}"),
            name: name.into(),
            dns_name: format!("{}.tail1234.ts.net", name.to_lowercase()),
            ip: ip.map(|s| s.parse().unwrap()),
            os: "windows".into(),
            online,
            is_self,
        }
    }

    #[test]
    fn list_hides_self_and_probes_mark_tailpipe() {
        let mut l = DeviceList::new();
        l.loading = true;
        l.apply(Update::List(Ok(vec![
            dev("DESK-PC", Some("100.64.0.1"), true, true),
            dev("HOME-NAS", Some("100.64.0.2"), true, false),
            dev("phone", Some("100.64.0.3"), false, false),
        ])));
        assert!(!l.loading);
        let names: Vec<&str> = l.devices.iter().map(|d| d.dev.name.as_str()).collect();
        assert_eq!(names, ["HOME-NAS", "phone"]);
        assert_eq!(DeviceList::dot(&l.devices[0]), Dot::Checking);
        assert_eq!(DeviceList::dot(&l.devices[1]), Dot::Unavailable);
        l.apply(Update::Probe { id: "n-HOME-NAS".into(), ok: true });
        assert_eq!(l.devices[0].has_tailpipe, Some(true));
        assert_eq!(DeviceList::dot(&l.devices[0]), Dot::Ready);
        l.selected = Some(l.resolve("HOME-NAS"));
        assert_eq!(l.peer(), Some(Peer { host: "100.64.0.2".into(), label: "HOME-NAS".into() }));
    }

    #[test]
    fn a_new_list_keeps_known_probe_results() {
        let mut l = DeviceList::new();
        l.apply(Update::List(Ok(vec![dev("HOME-NAS", Some("100.64.0.2"), true, false)])));
        l.apply(Update::Probe { id: "n-HOME-NAS".into(), ok: true });
        l.apply(Update::List(Ok(vec![dev("HOME-NAS", Some("100.64.0.2"), true, false)])));
        assert_eq!(l.devices[0].has_tailpipe, Some(true));
    }

    #[test]
    fn typed_host_is_its_own_peer_and_errors_are_kept() {
        let mut l = DeviceList::new();
        l.apply(Update::List(Err("Tailscale을 찾을 수 없습니다.".into())));
        assert!(l.devices.is_empty());
        assert!(l.error.is_some());
        assert_eq!(l.peer(), None);
        l.selected = Some(l.resolve("nas.example.ts.net"));
        assert_eq!(l.peer(), Some(Peer { host: "nas.example.ts.net".into(), label: "nas.example.ts.net".into() }));
    }

    fn nas(ip: &str, dns: &str) -> Device {
        let mut d = dev("NAS", Some(ip), true, false);
        d.id = format!("n-{ip}");
        d.dns_name = dns.into();
        d
    }

    /// X6: two devices with the same host name are told apart and each reaches its own address.
    #[test]
    fn same_names_are_kept_apart() {
        let mut l = DeviceList::new();
        l.apply(Update::List(Ok(vec![nas("100.64.1.1", "nas.t.ts.net"), nas("100.64.1.2", "nas-1.t.ts.net")])));
        let labels: Vec<String> = l.devices.iter().map(|d| l.display_name(d)).collect();
        assert_eq!(labels, ["NAS (nas)", "NAS (nas-1)"]);
        l.apply(Update::Probe { id: "n-100.64.1.2".into(), ok: true });
        assert_eq!((l.devices[0].has_tailpipe, l.devices[1].has_tailpipe), (None, Some(true)));
        assert_eq!(l.resolve("NAS"), Choice::Typed("NAS".into()), "an ambiguous name is not a device");
        l.selected = Some(l.resolve("n-100.64.1.2"));
        assert_eq!(l.peer(), Some(Peer { host: "100.64.1.2".into(), label: "NAS (nas-1)".into() }));
        // Gone from the list: no peer (not a typed host named like the id).
        l.apply(Update::List(Ok(vec![nas("100.64.1.1", "nas.t.ts.net")])));
        assert_eq!(l.peer(), None);
        assert_eq!(l.selected_label().as_deref(), Some("NAS"));
    }

    #[test]
    fn a_stopped_tailscale_clears_the_list() {
        let mut l = DeviceList::new();
        l.apply(Update::List(Ok(vec![dev("HOME-NAS", Some("100.64.0.2"), true, false)])));
        l.apply(Update::Down(down_notice("NeedsLogin")));
        assert!(l.devices.is_empty());
        let e = l.error.as_deref().unwrap();
        assert!(e.starts_with("Tailscale에 연결되어 있지 않습니다") && e.ends_with("상태: NeedsLogin"), "{e}");
    }

    #[test]
    fn a_device_saved_by_an_older_version_is_chosen_when_the_list_arrives() {
        let list = || {
            let mut v = vec![
                dev("HOME-NAS", Some("100.64.0.2"), true, false),
                dev("PC", Some("100.64.0.3"), true, false),
                dev("PC", Some("100.64.0.4"), true, false),
            ];
            v[1].id = "n-pc-3".into();
            v[2].id = "n-pc-4".into();
            v
        };
        let mut l = DeviceList::new();
        l.legacy = Some("home-nas".into());
        l.apply(Update::Down(down_notice("Stopped")));
        assert!(l.selected.is_none() && l.legacy.is_some(), "kept until a list arrives");
        l.apply(Update::List(Ok(list())));
        assert!(l.legacy.is_none());
        let id = l.selected_id().expect("a name only one device has").to_string();
        assert_eq!(l.find(&id).unwrap().dev.name, "HOME-NAS");

        let mut l = DeviceList::new();
        let devs = list();
        l.legacy = Some(devs[2].id.clone());
        l.apply(Update::List(Ok(devs.clone())));
        assert_eq!(l.selected_id(), Some(devs[2].id.as_str()), "an id");

        let mut l = DeviceList::new();
        l.legacy = Some("PC".into());
        l.apply(Update::List(Ok(list())));
        assert_eq!(l.selected, Some(Choice::Typed("PC".into())), "two devices have the name: not a device");

        let mut l = DeviceList::new();
        l.selected = Some(Choice::Typed("other".into()));
        l.legacy = Some("HOME-NAS".into());
        l.apply(Update::List(Ok(list())));
        assert_eq!(l.selected, Some(Choice::Typed("other".into())), "a newer choice wins");
    }

    #[test]
    fn changing_ports_discards_old_probe_and_list_results() {
        let mut devices = DeviceList::new();
        let (scans, requests) = unbounded();
        devices.scans = Some(scans);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        devices.refresh(1234, wake.clone());
        let first = requests.recv().unwrap();
        first.replies.send(Update::List(Ok(vec![dev("NAS", Some("100.64.0.1"), true, false)]))).unwrap();
        first.replies.send(Update::Probe { id: "n-NAS".into(), ok: true }).unwrap();
        devices.poll();
        assert_eq!(devices.devices[0].has_tailpipe, Some(true));
        devices.refresh(1235, wake);
        let next = requests.recv().unwrap();
        assert!(devices.devices[0].has_tailpipe.is_none());
        assert!(first.replies.send(Update::Down("old".into())).is_err());
        next.replies.send(Update::Probe { id: "n-NAS".into(), ok: false }).unwrap();
        devices.poll();
        assert_eq!(devices.devices[0].has_tailpipe, Some(false));
    }

    #[test]
    fn probes_use_at_most_eight_threads() {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let targets: Vec<(String, IpAddr)> = (0..20).map(|i| (format!("d{i}"), "127.0.0.1".parse().unwrap())).collect();
        let (tx, rx) = unbounded();
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = wakes.clone();
        let threads = probe_all(
            targets,
            port,
            tx,
            Arc::new(move || {
                w.fetch_add(1, Ordering::SeqCst);
            }),
        );
        assert_eq!(threads, PROBE_THREADS);
        let got: Vec<Update> = rx.iter().take(20).collect();
        assert_eq!(got.len(), 20);
        assert!(got.iter().all(|u| matches!(u, Update::Probe { ok: true, .. })));
        assert_eq!(wakes.load(Ordering::SeqCst), 20);
    }
}
