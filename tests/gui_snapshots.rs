//! Pictures of the window, drawn with a fixed fake PC, a fake peer share and fake devices.
//! Refresh them with `UPDATE_SNAPSHOTS=1 cargo test --test gui_snapshots`.
#![cfg(windows)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use egui_kittest::Harness;
use tailpipe::config::Config;
use tailpipe::conflict::Conflict;
use tailpipe::devices::Device;
use tailpipe::gui::app::{App, Parts, View};
use tailpipe::gui::devices_panel::{Peer, Update};
use tailpipe::gui::queue::{ConflictAsk, Direction, JobSpec, JobState, JobView};
use tailpipe::gui::settings::{Mode, SvcState};
use tailpipe::gui::setup::{Prefill, Startup};
use tailpipe::gui::source::{Dir, DirSize, Entry, Listed, SizeEvent, SizeFeed, Source};
use tailpipe::gui::tree::{NodeIcon, PathStyle, RootSpec, Shown};
use tailpipe::install::{Installed, Share};
use tailpipe::session::Summary;

/// 2026-11-26 09:30 UTC.
const T: i64 = 1_795_685_400_000_000_000;
const SIZE: [f32; 2] = [1180.0, 760.0];

fn d(name: &str) -> Entry {
    Entry { name: name.into(), is_dir: true, size: 0, mtime_ns: T }
}
fn f(name: &str, size: u64) -> Entry {
    Entry { name: name.into(), is_dir: false, size, mtime_ns: T + (size as i64 % 5_000) * 1_000_000_000 }
}
fn dir(entries: Vec<Entry>) -> anyhow::Result<Dir> {
    let total = entries.len() as u64;
    Ok(Dir { entries, total })
}

/// Folder sizes known at once, so the pictures never catch a walk half way.
struct Sizes(std::collections::VecDeque<(String, DirSize)>);

impl SizeFeed for Sizes {
    fn next(&mut self) -> SizeEvent {
        match self.0.pop_front() {
            Some((name, size)) => SizeEvent::Size(name, size),
            None => SizeEvent::End,
        }
    }
}

/// `listing` with the sizes of its folders from `table` (`(path, bytes, files)`; others are empty).
fn sized(listing: anyhow::Result<Dir>, path: &str, sep: &str, table: &[(&str, u64, u64)]) -> anyhow::Result<Listed> {
    let dir = listing?;
    let sizes: std::collections::VecDeque<(String, DirSize)> = dir
        .entries
        .iter()
        .filter(|e| e.is_dir)
        .map(|e| {
            let full = if path.is_empty() { e.name.clone() } else { format!("{path}{sep}{}", e.name) };
            let (bytes, files) = table.iter().find(|t| t.0 == full).map_or((0, 0), |t| (t.1, t.2));
            (e.name.clone(), DirSize { bytes, files, done: true, partial: false })
        })
        .collect();
    let sizes = (!sizes.is_empty()).then(|| Box::new(Sizes(sizes)) as Box<dyn SizeFeed>);
    Ok(Listed { dir, sizes })
}

/// This PC's folder sizes.
const DISK_SIZES: &[(&str, u64, u64)] = &[
    (r"C:\Users\me\Desktop\backup", 30_229_014_745, 1_302),
    (r"C:\Users\me\Desktop\backup\2025", 18_403_221_504, 1_284),
    (r"C:\Users\me\Desktop\backup\2026", 11_825_745_031, 17),
    (r"C:\Users\me\Desktop\backup\2026\사진", 12_127_367, 3),
    (r"C:\Users\me\Desktop\backup\2026\영상", 8_589_934_592, 12),
];

/// The peer's folder sizes.
const SHARE_SIZES: &[(&str, u64, u64)] = &[
    ("backup", 48_131_672_146, 1_509),
    ("backup/2025", 18_403_221_504, 1_284),
    ("backup/2026", 29_728_402_432, 224),
    ("backup/2026/사진", 734_003_200, 212),
    ("backup/2026/사진/images", 734_003_200, 212),
    ("backup/2026/영상 편집본", 25_769_803_776, 9),
    ("공유 문서", 220_381_004, 57),
];

/// This PC.
struct FakeDisk;

impl Source for FakeDisk {
    fn list(&self, path: &str) -> anyhow::Result<Dir> {
        dir(match path {
            r"C:\Users\me\Desktop" => vec![d("backup"), d("새 폴더"), f("메모.txt", 1_204)],
            r"C:\Users\me\Desktop\backup" => vec![d("2025"), d("2026"), f("목록.xlsx", 48_210)],
            r"C:\Users\me\Desktop\backup\2026" => {
                vec![d("사진"), d("영상"), f("가족 여행 2026.zip", 3_221_225_472), f("보고서 최종.pdf", 2_457_600)]
            }
            r"C:\Users\me\Desktop\backup\2026\사진" => {
                vec![f("IMG_0001.jpg", 4_823_449), f("IMG_0002.jpg", 5_102_118), f("IMG_0003.HEIC", 2_201_800)]
            }
            r"D:\" => anyhow::bail!("장치가 준비되지 않았습니다"),
            _ => vec![],
        })
    }
    fn label(&self) -> String {
        "내 PC".into()
    }
    fn list_sized(&self, path: &str) -> anyhow::Result<Listed> {
        sized(self.list(path), path, "\\", DISK_SIZES)
    }
}

/// The peer's shared folder.
struct FakeShare;

impl Source for FakeShare {
    fn list(&self, path: &str) -> anyhow::Result<Dir> {
        dir(match path {
            "" => vec![d("backup"), d("공유 문서"), d("영상"), f("readme.txt", 2_310)],
            "backup" => vec![d("2025"), d("2026"), f("목록.xlsx", 48_210)],
            "backup/2026" => vec![
                d("사진"),
                d("영상 편집본"),
                f("가족 여행 2026.zip", 3_221_225_472),
                f("보고서 최종.pdf", 2_457_600),
                f("세금 정산 자료 (최종 수정본, 인쇄용) 2026년 2월.hwp", 912_384),
            ],
            "backup/2026/사진" => vec![d("images")],
            _ => vec![],
        })
    }
    fn label(&self) -> String {
        "HOME-NAS".into()
    }
    fn list_sized(&self, path: &str) -> anyhow::Result<Listed> {
        sized(self.list(path), path, "/", SHARE_SIZES)
    }
}

fn roots() -> Vec<RootSpec> {
    let r = |label: &str, path: &str, icon| RootSpec {
        label: label.into(),
        path: path.into(),
        icon,
        style: PathStyle::Windows,
    };
    vec![
        r("바탕 화면", r"C:\Users\me\Desktop", NodeIcon::Quick),
        r("문서", r"C:\Users\me\Documents", NodeIcon::Quick),
        r("로컬 디스크 (C:)", r"C:\", NodeIcon::Drive),
        r("Data (D:)", r"D:\", NodeIcon::Drive),
    ]
}

fn device(name: &str, ip: &str, os: &str, online: bool, is_self: bool) -> Device {
    Device {
        id: name.into(),
        name: name.into(),
        dns_name: format!("{}.tail1234.ts.net", name.to_lowercase()),
        ip: Some(ip.parse().unwrap()),
        os: os.into(),
        online,
        is_self,
    }
}

fn app(ctx: &egui::Context, edit: impl FnOnce(&mut Config)) -> App {
    app_with_share(ctx, edit, Arc::new(FakeShare))
}

fn app_with_share(ctx: &egui::Context, edit: impl FnOnce(&mut Config), share: Arc<dyn Source>) -> App {
    let mut cfg = Config { psk: "3f9a".repeat(16), ..Default::default() };
    cfg.server.root = r"D:\NAS".into();
    edit(&mut cfg);
    let parts = Parts {
        cfg,
        config_path: PathBuf::from(r"C:\ProgramData\Tailpipe\tailpipe.toml"),
        local: Arc::new(FakeDisk),
        roots: roots(),
        remote: Arc::new(move |_: &Peer, _: &Config| share.clone()),
        fetch_devices: false,
        mode: Mode::Installed,
        service: || SvcState::Running,
    };
    let mut app = App::with_parts(ctx, parts);
    let devs = app.devices_mut();
    devs.apply(Update::List(Ok(vec![
        device("DESK-PC", "100.64.0.1", "windows", true, true),
        device("HOME-NAS", "100.64.0.2", "windows", true, false),
        device("거실-PC", "100.64.0.3", "windows", true, false),
        device("phone", "100.64.0.4", "android", false, false),
    ])));
    devs.apply(Update::Probe { id: "HOME-NAS".into(), ok: true });
    devs.apply(Update::Probe { id: "거실-PC".into(), ok: false });
    app.preview_jobs(Vec::new());
    app
}

fn harness(theme: egui::Theme, setup: impl FnOnce(&mut App)) -> Harness<'static, App> {
    harness_with(theme, |_| {}, setup)
}

fn harness_with(
    theme: egui::Theme,
    edit: impl FnOnce(&mut Config),
    setup: impl FnOnce(&mut App),
) -> Harness<'static, App> {
    // The pictures were drawn in KST; draw times the same on any PC.
    tailpipe::gui::fmt::set_time_zone(Some(9 * 3600));
    let mut h = Harness::builder().with_size(SIZE).with_theme(theme).wgpu().build_eframe(|cc| app(&cc.egui_ctx, edit));
    setup(h.state_mut());
    h.state_mut().settle();
    h.run();
    h
}

/// This PC with a file chosen on the left, the peer's 2026 folder chosen on the right.
fn side_by_side(a: &mut App) {
    for p in [r"C:\Users\me\Desktop", r"C:\Users\me\Desktop\backup", r"C:\Users\me\Desktop\backup\2026", r"D:\"] {
        a.open_local(p);
    }
    let t = a.local_tree();
    let pick = t.find(r"C:\Users\me\Desktop\backup\2026\보고서 최종.pdf").unwrap();
    t.select(pick, Default::default());
    a.select_device("HOME-NAS");
    a.settle();
    a.open_remote("backup");
    a.open_remote("backup/2026");
    let t = a.remote_tree().unwrap();
    let pick = t.find("backup/2026").unwrap();
    t.select(pick, Default::default());
}

#[test]
fn snap_side_by_side() {
    let mut h = harness(egui::Theme::Light, side_by_side);
    h.snapshot("side_by_side");
}

/// The first start: no device chosen yet.
#[test]
fn snap_no_peer() {
    let mut h = harness(egui::Theme::Light, |a| a.open_local(r"C:\Users\me\Desktop"));
    h.snapshot("no_peer");
}

#[test]
fn snap_dark_side_by_side() {
    let mut h = harness(egui::Theme::Dark, side_by_side);
    h.snapshot("dark_side_by_side");
}

#[test]
fn snap_explorer() {
    let mut h = harness(egui::Theme::Light, |a| {
        a.set_view(View::Explorer);
        a.select_device("HOME-NAS");
        a.settle();
        a.open_remote("backup");
        a.open_remote("backup/2026");
        a.browse("backup/2026");
        a.settle();
        a.table().unwrap().click(3, Default::default());
    });
    h.snapshot("explorer");
}

/// Sends its sizes, then keeps walking without news: a walk caught half way.
struct Hanging(std::collections::VecDeque<(String, DirSize)>);

impl SizeFeed for Hanging {
    fn next(&mut self) -> SizeEvent {
        match self.0.pop_front() {
            Some((name, size)) => SizeEvent::Size(name, size),
            None => {
                std::thread::sleep(Duration::from_millis(20));
                SizeEvent::Waiting
            }
        }
    }
}

/// The peer's share while its folders are still being walked: some totals final, some growing,
/// one a lower bound (a folder could not be read), one not started.
struct WalkingShare;

impl Source for WalkingShare {
    fn list(&self, path: &str) -> anyhow::Result<Dir> {
        FakeShare.list(path)
    }
    fn label(&self) -> String {
        "HOME-NAS".into()
    }
    fn list_sized(&self, path: &str) -> anyhow::Result<Listed> {
        let dir = self.list(path)?;
        let size = |bytes, files, done, partial| DirSize { bytes, files, done, partial };
        let sizes = match path {
            "" => vec![
                ("backup", size(48_131_672_146, 1_509, true, false)),
                ("공유 문서", size(220_381_004, 57, true, true)),
                ("영상", size(1_256_277_934, 40, false, false)),
            ],
            // 2025 has not started.
            "backup" => vec![("2026", size(29_728_402_432, 224, true, false))],
            "backup/2026" => vec![
                ("사진", size(734_003_200, 212, true, false)),
                ("영상 편집본", size(1_256_277_934, 3, false, false)),
            ],
            _ => vec![],
        };
        let sizes = sizes.into_iter().map(|(n, s)| (n.to_string(), s)).collect();
        Ok(Listed { dir, sizes: Some(Box::new(Hanging(sizes))) })
    }
}

/// Poll `a` (as frames do) until `done`, for up to 10 s.
fn wait_for(a: &mut App, what: &str, done: impl Fn(&mut App) -> bool) {
    let t = std::time::Instant::now();
    while !done(a) {
        assert!(t.elapsed() < Duration::from_secs(10), "waited too long for {what}");
        a.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// True once the peer folder `path` shows a size.
fn sized_on_screen(a: &mut App, path: &str) -> bool {
    let t = a.remote_tree().unwrap();
    t.find(path).is_some_and(|id| matches!(t.shown_size(id), Some(Shown::Dir(_))))
}

/// Folder sizes while the walks go on: a growing total is its number with a spinner, a folder
/// not started a spinner alone, a lower bound `≥`; the root has a figure for every folder.
fn sizes_in_progress(theme: egui::Theme, size: [f32; 2]) -> Harness<'static, App> {
    tailpipe::gui::fmt::set_time_zone(Some(9 * 3600));
    let mut h = Harness::builder()
        .with_size(size)
        .with_theme(theme)
        .wgpu()
        .build_eframe(|cc| app_with_share(&cc.egui_ctx, |_| {}, Arc::new(WalkingShare)));
    let a = h.state_mut();
    a.open_local(r"C:\Users\me\Desktop");
    a.select_device("HOME-NAS");
    wait_for(a, "the share", |a| sized_on_screen(a, "영상"));
    a.open_remote_nowait("backup");
    wait_for(a, "backup", |a| sized_on_screen(a, "backup/2026"));
    a.open_remote_nowait("backup/2026");
    wait_for(a, "backup/2026", |a| sized_on_screen(a, "backup/2026/영상 편집본"));
    let t = a.remote_tree().unwrap();
    let pick = t.find("backup/2026").unwrap();
    t.select(pick, Default::default());
    // A spinner keeps asking for frames, so `run` would never settle.
    h.run_steps(4);
    h
}

#[test]
fn snap_sizes_in_progress() {
    sizes_in_progress(egui::Theme::Light, SIZE).snapshot("sizes_in_progress");
}

#[test]
fn snap_dark_sizes_in_progress_narrow() {
    sizes_in_progress(egui::Theme::Dark, [860.0, 640.0]).snapshot("dark_sizes_in_progress_narrow");
}

fn spec(dir: Direction, local: &str, remote: &str) -> JobSpec {
    JobSpec {
        dir,
        host: "100.64.0.2".into(),
        host_label: "HOME-NAS".into(),
        local: local.into(),
        remote: remote.into(),
    }
}

fn job(id: u64, spec: JobSpec, state: JobState) -> JobView {
    JobView {
        id,
        spec,
        state,
        done_bytes: 0,
        total_bytes: 0,
        files_done: 0,
        files_total: 0,
        speed: 0.0,
        eta: None,
        summary: None,
    }
}

fn summary(files: u64, bytes: u64, skipped: u64) -> Option<Arc<Summary>> {
    Some(Arc::new(Summary {
        files_transferred: files,
        data_bytes: bytes,
        files_skipped: skipped,
        ..Default::default()
    }))
}

fn queue_jobs() -> Vec<JobView> {
    let mut done = job(1, spec(Direction::Push, r"C:\Users\me\Desktop\backup\2025", "backup"), JobState::Done);
    done.summary = summary(1_284, 18_403_221_504, 12);
    let mut partly = job(2, spec(Direction::Pull, r"D:\받은 파일", "공유 문서"), JobState::PartlyFailed);
    let mut s = summary(57, 220_381_004, 0).unwrap();
    Arc::make_mut(&mut s).failures = vec![
        ("공유 문서/계약서 원본.pdf".into(), "다른 프로그램이 파일을 사용 중입니다".into()),
        ("공유 문서/스캔/0012.tif".into(), "디스크 공간이 부족합니다".into()),
    ];
    partly.summary = Some(s);
    let mut running = job(3, spec(Direction::Push, r"C:\Users\me\Desktop\backup\2026", "backup"), JobState::Running);
    running.total_bytes = 3_252_000_000;
    running.done_bytes = 2_048_000_000;
    running.files_total = 214;
    running.files_done = 131;
    running.speed = 112_400_000.0;
    running.eta = Some(Duration::from_secs(11));
    let asking =
        job(4, spec(Direction::Push, r"C:\Users\me\Documents\사진 정리", "backup/2026/사진"), JobState::NeedsAnswer);
    let waiting = job(5, spec(Direction::Pull, r"D:\받은 파일", "영상"), JobState::Waiting);
    let failed = job(
        6,
        spec(Direction::Push, r"C:\Users\me\Desktop\메모.txt", ""),
        JobState::Failed("상대 기기에 연결할 수 없습니다. Tailpipe가 켜져 있는지 확인하세요.".into()),
    );
    vec![done, partly, running, asking, waiting, failed]
}

#[test]
fn snap_queue_running() {
    let mut h = harness(egui::Theme::Light, |a| {
        side_by_side(a);
        a.preview_jobs(queue_jobs());
    });
    h.snapshot("queue_running");
}

#[test]
fn snap_conflict_dialog() {
    let mut h = harness(egui::Theme::Light, |a| {
        side_by_side(a);
        a.preview_jobs(queue_jobs());
        let c = |rel: &str, src_size, src_age_h: i64, dst_size, dst_age_h: i64| Conflict {
            rel: rel.into(),
            src_size,
            src_mtime_ns: T - src_age_h * 3_600_000_000_000,
            dst_size,
            dst_mtime_ns: T - dst_age_h * 3_600_000_000_000,
        };
        a.ask(ConflictAsk {
            job: 4,
            host_label: "HOME-NAS".into(),
            dir: Direction::Push,
            conflicts: vec![
                c("사진 정리/2026-01 제주/IMG_2041.jpg", 4_823_449, 2, 4_823_449, 300),
                c("사진 정리/2026-01 제주/IMG_2042.jpg", 5_102_118, 2, 5_002_771, 300),
                c("사진 정리/목록.xlsx", 48_210, 1, 47_100, 26),
                c("사진 정리/설명.txt", 1_204, 900, 1_388, 4),
                c(
                    "사진 정리/2025-12 가족 모임/동영상/아주 긴 이름의 동영상 파일 - 거실에서 찍은 것 (원본).mp4",
                    1_932_735_283,
                    50,
                    1_932_735_283,
                    50,
                ),
            ],
            reply: crossbeam_channel::bounded(1).0,
        });
    });
    h.snapshot("conflict_dialog");
}

/// A newer release was found: the update button sits left of the view switch.
#[test]
fn snap_update_button() {
    use tailpipe::update::{FileEntry, Manifest};
    let file = |name: &str, size| FileEntry { name: name.into(), size, sha256: "5e".repeat(32) };
    let m = Manifest {
        version: "0.3.0".into(),
        files: vec![file("tailpipe.exe", 14_680_064), file("tailpipe-cli.exe", 9_437_184)],
    };
    let mut h = harness(egui::Theme::Light, |a| {
        side_by_side(a);
        a.offer_update(m);
    });
    h.snapshot("update_button");
}

/// Manual mode: 자동 조정 off, so the 전송 고급 fields show.
#[test]
fn snap_settings_panel() {
    let mut h = harness_with(
        egui::Theme::Light,
        |c| c.transfer.auto = false,
        |a| {
            side_by_side(a);
            a.open_settings(true);
        },
    );
    h.snapshot("settings_panel");
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tailpipe-snap-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// 자동 조정 on: the manual fields are hidden; HOME-NAS was measured 3 hours ago, 거실-PC never.
#[test]
fn snap_settings_auto() {
    use tailpipe::bench::{DirResult, NetProfile, RunResult};
    use tailpipe::tune::{CpuProfile, Profile, Store};
    let dir = temp_dir("auto");
    let store = dir.join("tuning.json");
    let run = |mbps: f64, rtt_ms: f64| RunResult { bytes_per_sec: mbps * 1024.0 * 1024.0, rtt_ms, retrans_pct: None };
    let profile = Profile {
        measured_at: chrono::Utc::now().timestamp() - 3 * 3600 - 120,
        version: "0.4.0".into(),
        net: NetProfile {
            up: DirResult { one: run(6.0, 31.0), four: run(9.0, 31.0) },
            down: DirResult { one: run(7.0, 32.0), four: run(10.0, 32.0) },
        },
        cpu: CpuProfile { cores: 24, zstd_mbps: vec![(1, 500.0), (3, 250.0), (6, 90.0), (9, 50.0)] },
    };
    Store::open(&store).put("100.64.0.2", &profile).unwrap();
    let mut h = harness(egui::Theme::Light, |a| {
        side_by_side(a);
        a.devices_mut().apply(Update::Probe { id: "거실-PC".into(), ok: true });
        a.set_tuning_store(Some(store.clone()));
        a.open_settings(true);
    });
    h.snapshot("settings_auto");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The 전송 현황 window's content, as its own OS window shows it.
struct StatusPreview {
    hist: tailpipe::gui::history::History,
    rows: Vec<tailpipe::gui::status_window::JobRow>,
}

impl eframe::App for StatusPreview {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let pal = tailpipe::gui::theme::current(ui.ctx());
        egui::CentralPanel::no_frame()
            .show(ui, |ui| tailpipe::gui::status_window::show(ui, &pal, &self.hist, &self.rows, Some(2.0)));
    }
}

#[test]
fn snap_status_window() {
    use tailpipe::gui::history::{History, Sample};
    use tailpipe::gui::status_window::{self, JobRow};
    const MIB: f64 = 1024.0 * 1024.0;
    let mut hist = History::new();
    // Four minutes of a Wi-Fi push: ramp up, a dip, then steady near 9.6 MB/s.
    for i in 0..240 {
        let t = i as f64;
        let base = if i < 20 {
            9.6 * t / 20.0
        } else if (120..140).contains(&i) {
            5.5
        } else {
            9.6
        };
        let wobble = ((t * 0.7).sin() * 0.4 + (t * 0.13).cos() * 0.3) * (base / 9.6);
        let net = (base + wobble).max(0.0) * MIB;
        hist.push(Sample {
            net_bps: net,
            data_bps: net * 0.97,
            raw_bps: net,
            payload_bps: net * 0.97,
            tcp_retrans_bps: net * 0.002,
            tcp_out_bps: net,
            rtt_ms: 31.0,
        });
    }
    let rows = vec![JobRow {
        dir: Direction::Push,
        what: "2026".into(),
        dest: "HOME-NAS /backup".into(),
        net_bps: 9.8 * MIB,
        data_bps: 9.5 * MIB,
        rtt_ms: 31.0,
        retrans_pct: Some(0.2),
        streams: 4,
        slab: 4 << 20,
        zstd: 3,
    }];
    let mut h =
        Harness::builder().with_size(status_window::SIZE).with_theme(egui::Theme::Light).wgpu().build_eframe(|cc| {
            tailpipe::gui::theme::install(&cc.egui_ctx);
            StatusPreview { hist, rows }
        });
    h.run();
    h.snapshot("status_window");
}

/// The top bar's chart button opens and closes the 전송 현황 window.
#[test]
fn chart_button_toggles_the_status_window() {
    use egui_kittest::kittest::Queryable;
    let mut h = harness(egui::Theme::Light, |_| {});
    assert!(!h.state().status_shown());
    h.get_by_label(egui_phosphor::regular::CHART_LINE).click();
    h.run();
    assert!(h.state().status_shown());
}

const SETUP_SIZE: [f32; 2] = [720.0, 720.0];
const DOWNLOADED: &str = r"C:\Users\me\Downloads\tailpipe.exe";

fn root(startup: Startup) -> Harness<'static, tailpipe::gui::Root> {
    let mut h = Harness::builder()
        .with_size(SETUP_SIZE)
        .with_theme(egui::Theme::Light)
        .wgpu()
        .build_eframe(|cc| tailpipe::gui::Root::new(cc, startup, PathBuf::from(DOWNLOADED)));
    h.run();
    h
}

/// First start on a PC that had the old `tsft` service: its key and folder are filled in.
#[test]
fn snap_setup_screen() {
    let prefill = Prefill {
        psk: Some("3f9a".repeat(16)),
        share: Some(Share { root: r"D:\NAS".into(), allow_push: true, allow_pull: true }),
        transfer: None,
        legacy: Some(PathBuf::from(r"C:\tsft")),
        kept: None,
    };
    root(Startup::Setup { prefill }).snapshot("setup_screen");
}

#[test]
fn snap_update_offer() {
    let installed =
        Installed { exe: PathBuf::from(r"C:\Program Files\Tailpipe\tailpipe.exe"), version: "0.0.9".into() };
    let plan = Ok(tailpipe::install::Plan {
        psk: "3f9a".repeat(16),
        share: None,
        desktop_shortcut: true,
        update: true,
        transfer: None,
    });
    root(Startup::OfferUpdate { installed, plan }).snapshot("update_offer");
}

/// The form's own radios and checkboxes carry their labels, so screen readers and UI
/// automation can find and press them.
#[test]
fn setup_marks_are_labelled() {
    use egui_kittest::kittest::Queryable;
    let mut h = root(Startup::Setup { prefill: Prefill::default() });
    let _ = h.get_by_label("새로 만들기");
    let _ = h.get_by_label("바탕 화면 바로 가기");
    h.get_by_label("이 PC의 폴더를 다른 PC와 공유").click();
    h.run();
    let _ = h.get_by_label("올리기 허용");
}

/// The settings panel's share switch is a labelled check box, not an anonymous shape.
#[test]
fn settings_switch_is_labelled() {
    use egui::accesskit::Role;
    use egui_kittest::kittest::Queryable;
    let h = harness(egui::Theme::Light, |a| {
        side_by_side(a);
        a.open_settings(false);
    });
    let _ = h.get_by_role_and_label(Role::CheckBox, "이 PC 공유");
}
