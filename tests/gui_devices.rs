//! The window's device choice, file dialogs, listings and drops, driven without a real network.
#![cfg(any(windows, target_os = "macos"))]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, bounded};
use eframe::egui;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use tailpipe::config::Config;
use tailpipe::devices::Device;
use tailpipe::gui::app::{App, Parts, ROOT_NOTICE, View};
use tailpipe::gui::devices_panel::{Peer, Update};
use tailpipe::gui::queue::{ConflictAsk, Direction};
use tailpipe::gui::settings::{Mode, SvcState};
use tailpipe::gui::source::{Dir, Entry, Source};
use tailpipe::gui::tree::{Load, NodeIcon, PathStyle, RootSpec};

fn dir(names: &[&str]) -> anyhow::Result<Dir> {
    let entries: Vec<Entry> =
        names.iter().map(|n| Entry { name: (*n).into(), is_dir: true, size: 0, mtime_ns: 0 }).collect();
    let total = entries.len() as u64;
    Ok(Dir { entries, total })
}

struct Disk;
impl Source for Disk {
    fn list(&self, _path: &str) -> anyhow::Result<Dir> {
        dir(&["사진", "문서"])
    }
    fn label(&self) -> String {
        "내 PC".into()
    }
}

struct Share;
impl Source for Share {
    fn list(&self, _path: &str) -> anyhow::Result<Dir> {
        dir(&["inbox"])
    }
    fn label(&self) -> String {
        "share".into()
    }
}

static RELEASE: AtomicBool = AtomicBool::new(false);

/// A peer whose listings hang (like an offline peer's 10 s connect) until released.
struct Stuck;
impl Source for Stuck {
    fn list(&self, _path: &str) -> anyhow::Result<Dir> {
        let t = Instant::now();
        while !RELEASE.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(5));
        }
        anyhow::bail!("timed out")
    }
    fn label(&self) -> String {
        "stuck".into()
    }
}

fn roots() -> Vec<RootSpec> {
    vec![
        RootSpec {
            label: "바탕 화면".into(),
            path: r"C:\Users\me\Desktop".into(),
            icon: NodeIcon::Quick,
            style: PathStyle::Windows,
        },
        RootSpec {
            label: "로컬 디스크 (C:)".into(),
            path: r"C:\".into(),
            icon: NodeIcon::Drive,
            style: PathStyle::Windows,
        },
    ]
}

fn roots_with_usb() -> Vec<RootSpec> {
    let mut r = roots();
    r.push(RootSpec {
        label: "USB (F:)".into(),
        path: r"F:\".into(),
        icon: NodeIcon::Drive,
        style: PathStyle::Windows,
    });
    r
}

fn device(id: &str, name: &str, dns: &str, ip: &str) -> Device {
    Device {
        id: id.into(),
        name: name.into(),
        dns_name: dns.into(),
        ip: Some(ip.parse().unwrap()),
        os: "windows".into(),
        online: true,
        is_self: false,
    }
}

/// Two devices both called NAS, and another one.
fn devices() -> Vec<Device> {
    vec![
        device("n-a", "NAS", "nas.t.ts.net", "127.0.0.2"),
        device("n-b", "NAS", "nas-1.t.ts.net", "127.0.0.3"),
        device("n-c", "거실-PC", "pc.t.ts.net", "127.0.0.4"),
    ]
}

type Hosts = Arc<Mutex<Vec<String>>>;

fn app_with(ctx: &egui::Context, remote: Arc<dyn Source>) -> (App, Hosts) {
    let hosts: Hosts = Arc::default();
    let h = hosts.clone();
    let parts = Parts {
        cfg: Config::default(),
        config_path: PathBuf::from("tailpipe.toml"),
        local: Arc::new(Disk),
        roots: roots(),
        remote: Arc::new(move |p: &Peer, _: &Config| {
            h.lock().unwrap().push(p.host.clone());
            remote.clone()
        }),
        fetch_devices: false,
        mode: Mode::Portable,
        service: || SvcState::Missing,
    };
    let mut app = App::with_parts(ctx, parts);
    app.devices_mut().apply(Update::List(Ok(devices())));
    (app, hosts)
}

fn app(ctx: &egui::Context) -> (App, Hosts) {
    app_with(ctx, Arc::new(Share))
}

fn harness(setup: impl FnOnce(&mut App)) -> Harness<'static, App> {
    let mut h = Harness::builder().with_size([1180.0, 760.0]).build_eframe(|cc| app(&cc.egui_ctx).0);
    setup(h.state_mut());
    h.state_mut().settle();
    h.run();
    h
}

fn until(app: &mut App, mut what: impl FnMut(&mut App) -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(3) {
        app.poll();
        if what(app) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn local_load(a: &mut App, path: &str) -> Load {
    let t = a.local_tree();
    t.find(path).map(|id| t.node(id).load.clone()).unwrap_or(Load::NotLoaded)
}

fn root_labels(a: &mut App) -> Vec<String> {
    let t = a.local_tree();
    t.roots().iter().map(|&id| t.node(id).name.clone()).collect()
}

/// A temp file to send.
fn temp_file(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tailpipe-gui-devices-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let f = d.join("메모.txt");
    std::fs::write(&f, b"hello").unwrap();
    f
}

/// X6: with two devices named NAS, clicking the second row connects to the second address.
#[test]
fn same_named_devices_each_reach_their_own_address() {
    let mut h = harness(|a| a.set_view(View::Explorer));
    let _ = h.get_by_label("NAS (nas)");
    h.get_by_label("NAS (nas-1)").click();
    h.run();
    assert_eq!(h.state().peer().map(|p| p.host.as_str()), Some("127.0.0.3"));
    assert_eq!(h.state().peer().map(|p| p.label.as_str()), Some("NAS (nas-1)"));
    h.get_by_label("NAS (nas)").click();
    h.run();
    assert_eq!(h.state().peer().map(|p| p.host.as_str()), Some("127.0.0.2"));
}

/// X7: switching devices while the file dialog is open sends to the device it was opened for;
/// if that device left the list meanwhile, nothing is sent and the user is told.
#[test]
fn a_pending_upload_keeps_its_device() {
    let ctx = egui::Context::default();
    let (mut a, _) = app(&ctx);
    let (release, wait): (_, Receiver<Vec<PathBuf>>) = bounded(1);
    let wait = Mutex::new(wait);
    a.set_file_dialog(Arc::new(move || wait.lock().unwrap().recv().unwrap_or_default()));
    let file = temp_file("x7");

    a.select_device("n-a");
    a.settle();
    a.browse("inbox");
    a.settle();
    a.pick_upload(false);
    a.select_device("n-b");
    a.settle();
    assert_eq!(a.peer().unwrap().host, "127.0.0.3");
    release.send(vec![file.clone()]).unwrap();
    assert!(until(&mut a, |a| !a.jobs().is_empty()), "the upload is queued");
    let jobs = a.jobs();
    assert_eq!(jobs.len(), 1);
    let s = &jobs[0].spec;
    assert_eq!((s.dir, s.host.as_str(), s.remote.as_str()), (Direction::Push, "127.0.0.2", "inbox"));
    assert_eq!(s.local, file);

    // Now pick for B, and B leaves the list before the dialog answers.
    a.pick_upload(false);
    a.devices_mut().apply(Update::List(Ok(devices().into_iter().filter(|d| d.id != "n-b").collect())));
    release.send(vec![file.clone()]).unwrap();
    assert!(until(&mut a, |a| a.notice().is_some()), "the user is told");
    assert!(a.notice().unwrap().contains("사라져"), "{:?}", a.notice());
    assert_eq!(a.jobs().len(), 1, "nothing more was queued");
}

/// R5: a peer whose listings hang does not hold up this PC's folders.
#[test]
fn a_stuck_peer_does_not_delay_local_listings() {
    let ctx = egui::Context::default();
    let (mut a, hosts) = app_with(&ctx, Arc::new(Stuck));
    // Each peer asks for three listings; with a shared pool of four they would fill it.
    a.select_device("n-a");
    a.select_device("n-b");
    a.select_device("n-c");
    assert_eq!(hosts.lock().unwrap().len(), 3);
    let t = Instant::now();
    a.open_local_nowait(r"C:\Users\me\Desktop");
    let loaded = until(&mut a, |a| local_load(a, r"C:\Users\me\Desktop") == Load::Loaded);
    let took = t.elapsed();
    RELEASE.store(true, Ordering::SeqCst);
    assert!(loaded, "the local listing arrived");
    assert!(took < Duration::from_secs(1), "took {took:?}");
}

/// R12: the refresh button (or a drive letter coming or going) reads the drives again.
#[test]
fn refreshing_the_local_pane_shows_a_new_drive() {
    let ctx = egui::Context::default();
    let (mut a, _) = app(&ctx);
    a.refresh_local_roots();
    a.poll();
    assert_eq!(a.local_tree().roots().len(), 2, "without a source the roots stay fixed");
    a.set_roots_source(roots_with_usb);
    a.refresh_local_roots();
    assert!(until(&mut a, |a| root_labels(a).len() == 3));
    assert_eq!(root_labels(&mut a)[2], "USB (F:)");
}

/// G-M5b: an unreadable config shows a Korean banner and device clicks do not connect.
#[test]
fn an_unreadable_config_is_shown_and_blocks_connecting() {
    let h = harness(|a| {
        a.fail_config("설정 파일을 읽지 못했습니다 (C:\\x\\tailpipe.toml): bad toml".into());
        a.select_device("n-a");
    });
    assert!(h.state().peer().is_none());
    let _ = h.get_by_label_contains("설정 파일을 읽지 못했습니다 (C:\\x\\tailpipe.toml)");
    let _ = h.get_by_label("설정 파일을 읽지 못해 다른 기기에 연결할 수 없습니다");
}

/// A file dragged in from the operating system.
#[derive(Debug)]
struct Dropped(PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

fn drop_file(h: &mut Harness<'static, App>, path: PathBuf) {
    h.input_mut().dropped_files.push(Arc::new(Dropped(path)));
    h.step();
    // Not `run()`: a busy queue asks for a repaint every 250 ms, which the
    // harness's 250 ms step turns into "now", so `run()` would wait on the job.
    h.run_steps(2);
}

/// R15: dropping a whole drive says why nothing happens.
#[test]
fn dropping_a_drive_says_it_cannot_be_sent() {
    let mut h = harness(|a| a.select_device("n-a"));
    let root = if cfg!(windows) { r"C:\" } else { "/" };
    drop_file(&mut h, PathBuf::from(root));
    assert_eq!(h.state().notice(), Some(ROOT_NOTICE));
    assert!(h.state().jobs().is_empty());
    let _ = h.get_by_label(ROOT_NOTICE);
    // A normal file still goes.
    drop_file(&mut h, temp_file("r15"));
    assert_eq!(h.state().jobs().len(), 1);
}

/// G-L9g: files dropped while the same-name question is open are ignored.
#[test]
fn drops_while_a_question_is_open_are_ignored() {
    let mut h = harness(|a| {
        a.select_device("n-a");
        a.preview_jobs(Vec::new());
        a.ask(ConflictAsk {
            job: 1,
            host_label: "NAS".into(),
            dir: Direction::Push,
            conflicts: Vec::new(),
            reply: bounded(1).0,
        });
    });
    drop_file(&mut h, temp_file("l9g"));
    assert!(h.state().jobs().is_empty());
    assert_eq!(h.state().notice(), None);
}
