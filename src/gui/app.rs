//! The window: state, top bar, the two views, the transfer queue and the dialogs.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::Weak;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::{
    self, Align2, Color32, FontId, Id, LayerId, Margin, Order, Rect, RichText, Stroke, StrokeKind, Ui, ViewportCommand,
    vec2,
};
use egui_phosphor::regular as icon;

use super::conflict_dialog::ConflictDialog;
use super::devices_panel::{Choice, DeviceList, Peer};
use super::explorer::FileTable;
use super::history::History;
use super::loader::{Event, Loaded, Loader};
use super::measure::Measurer;
use super::paint;
use super::queue::{ConflictAsk, Direction, JobSpec, JobState, JobView, Queue};
use super::queue_panel::{self, JobAction};
use super::settings::{Mode, SettingsPanel, SvcState, probe_service};
use super::source::{LocalSource, RemoteSource, RootKind, Source, local_roots};
use super::status_window::{self, CpuMeter};
use super::theme::{self, Palette};
use super::tree::{LoadReq, Mods, NodeIcon, NodePath, PathStyle, RootSpec, TreeModel};
#[cfg(windows)]
use super::updater::{Outcome, Updater};
use crate::config::Config;
use crate::tune::StoreFile;

pub(super) const LOCAL_TREE: u32 = 1;
pub(super) const LOCAL_TREE_ID: &str = "local-tree";

const KEY_VIEW: &str = "view";
const KEY_DEVICE: &str = "device_choice";
/// Where versions before `device_choice` kept the device (an id or a name).
const KEY_DEVICE_OLD: &str = "device";
const KEY_REMOTE: &str = "remote_path";
const KEY_DOWNLOAD: &str = "download_dir";

/// The local tree's roots as tree specs.
pub fn local_root_specs() -> Vec<RootSpec> {
    local_roots()
        .into_iter()
        .map(|(label, path, kind)| RootSpec {
            label,
            path: path.to_string_lossy().into_owned(),
            icon: match kind {
                RootKind::Quick => NodeIcon::Quick,
                RootKind::Drive => NodeIcon::Drive,
            },
            style: if cfg!(windows) { PathStyle::Windows } else { PathStyle::Posix },
        })
        .collect()
}

/// Read the window's config. A config that cannot be read becomes the default one (no key),
/// with the reason to show.
pub fn load_config(path: &Path) -> (Config, Option<String>) {
    #[cfg(target_os = "macos")]
    if matches!(path.try_exists(), Ok(false)) {
        return (Config::default(), Some("다른 기기의 연결 키를 붙여넣거나 새 키를 만든 뒤 적용하세요.".into()));
    }
    match Config::load(path) {
        Ok(c) => (c, None),
        Err(e) => {
            log::warn!("config {}: {e:#}", path.display());
            let msg = format!(
                "설정 파일을 읽지 못했습니다 ({}): {e:#}. 설정에서 키와 공유 폴더를 다시 적용할 때까지 다른 기기에 연결하지 않습니다.",
                path.display()
            );
            (Config::default(), Some(msg))
        }
    }
}

/// Shown when a drive or the share itself is sent or fetched as one item.
pub const ROOT_NOTICE: &str =
    "드라이브 전체나 공유 폴더 전체는 한 번에 보내거나 받을 수 없습니다. 그 안의 폴더를 고르세요.";

/// How long a notice stays up.
const NOTICE_FOR: Duration = Duration::from_secs(8);

/// Shows a file dialog and returns what was chosen (tests pass a fake).
pub type FileDialog = Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>;

/// The single root of a peer's tree.
pub fn share_root() -> RootSpec {
    RootSpec { label: "공유 폴더".into(), path: String::new(), icon: NodeIcon::Share, style: PathStyle::Posix }
}

/// Hand a loader result to the tree it belongs to.
fn tree_event(t: &mut TreeModel, l: Loaded) {
    let (node, g) = (l.key.node, l.key.generation);
    match l.event {
        Event::Listed { result, sized } => t.apply_listing(node, g, result, sized),
        Event::Size { name, size } => t.apply_size(node, g, &name, size),
        Event::SizesEnd => t.sizes_end(node, g),
    }
}

/// Makes the listing source for a peer (tests pass a fake).
pub type RemoteFactory = Arc<dyn Fn(&Peer, &Config) -> Arc<dyn Source> + Send + Sync>;

/// The real one: list the peer over the network.
pub fn remote_factory() -> RemoteFactory {
    Arc::new(|p: &Peer, cfg: &Config| {
        Arc::new(RemoteSource { cfg: cfg.clone(), host: p.host.clone(), label: p.label.clone() }) as Arc<dyn Source>
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    SideBySide,
    Explorer,
}

/// What an [`App`] is built from.
pub struct Parts {
    pub cfg: Config,
    pub config_path: PathBuf,
    pub local: Arc<dyn Source>,
    pub roots: Vec<RootSpec>,
    pub remote: RemoteFactory,
    /// Fetch the tailnet's devices at start (off in tests).
    pub fetch_devices: bool,
    /// How settings are saved.
    pub mode: Mode,
    /// Asks Windows whether the sharing service runs.
    pub service: fn() -> SvcState,
}

/// The chosen peer's trees and table. Each gets its own loader keys, so listings that arrive
/// after switching peers are dropped.
pub(super) struct Remote {
    /// What the user picked to get this peer.
    pub choice: Choice,
    pub peer: Peer,
    pub src: Arc<dyn Source>,
    /// Side-by-side: folders and files.
    pub tree: TreeModel,
    /// Explorer: folders only.
    pub folders: TreeModel,
    /// Explorer: the open folder's items.
    pub table: FileTable,
    pub tree_key: u32,
    pub folders_key: u32,
    pub table_key: u32,
}

impl Remote {
    pub fn tree_id(&self) -> Id {
        Id::new(("remote-tree", self.tree_key))
    }
    pub fn folders_id(&self) -> Id {
        Id::new(("remote-folders", self.folders_key))
    }
}

/// The peer a file dialog was opened for: its jobs go there even if another device is chosen
/// while the dialog is up.
#[derive(Clone)]
pub(super) struct Target {
    pub choice: Choice,
    pub peer: Peer,
}

/// A file dialog to show; its answer comes back on a channel.
pub(super) enum Pick {
    /// Choose the local folder to receive these peer items.
    Download(Target, Vec<NodePath>),
    /// Choose files to send into this peer folder.
    UploadFiles(Target, String),
    /// Choose a folder to send into this peer folder.
    UploadFolder(Target, String),
}

pub struct App {
    pub(super) cfg: Arc<RwLock<Config>>,
    pub(super) config_path: PathBuf,
    pub(super) view: View,
    /// Listings of this PC; never wait behind a slow peer.
    local_loader: Loader,
    /// Listings of the open peer; replaced (dropping queued requests) when the peer changes.
    remote_loader: Loader,
    pub(super) queue: Queue,
    pub(super) devices: DeviceList,
    local_src: Arc<dyn Source>,
    pub(super) local: TreeModel,
    pub(super) remote: Option<Remote>,
    remote_factory: RemoteFactory,
    pub(super) wake: Arc<dyn Fn() + Send + Sync>,
    pub(super) mode: Mode,
    pub(super) service: fn() -> SvcState,
    /// The settings panel's state; kept while an apply runs, even when the panel is closed.
    pub(super) settings: Option<SettingsPanel>,
    next_key: u32,
    next_gen: u64,
    local_inflight: usize,
    remote_inflight: usize,
    /// Listings to request at the end of the frame.
    pub(super) pending: Vec<(u32, LoadReq)>,
    finished_mark: u64,
    questions: VecDeque<ConflictAsk>,
    dialog: Option<ConflictDialog>,
    pub(super) settings_open: bool,
    /// The peer folder the explorer showed last.
    pub(super) last_remote: String,
    pub(super) last_download: Option<PathBuf>,
    expanded_jobs: HashSet<u64>,
    /// Jobs to draw instead of the queue's (snapshots).
    preview: Option<Arc<Vec<JobView>>>,
    picks_tx: Sender<(Pick, Vec<PathBuf>)>,
    picks_rx: Receiver<(Pick, Vec<PathBuf>)>,
    pub(super) picking: bool,
    close_confirm: bool,
    allow_close: bool,
    /// A short message for the user and when it went up.
    notice: Option<(String, Instant)>,
    /// Why the config could not be read; no peer is connected while set.
    config_error: Option<String>,
    /// Reads the local tree's roots again (off the window's thread); `None` keeps them fixed.
    roots_source: Option<fn() -> Vec<RootSpec>>,
    roots_tx: Sender<Vec<RootSpec>>,
    roots_rx: Receiver<Vec<RootSpec>>,
    /// Ends the drive watcher when the window goes.
    #[cfg(windows)]
    alive: Arc<()>,
    file_dialog: Option<FileDialog>,
    /// The top bar's update button (idle unless offered).
    #[cfg(windows)]
    updater: Updater,
    /// What the 전송 현황 window draws; sampled every frame, open or not.
    pub(super) history: History,
    /// The 전송 현황 window is open.
    pub(super) status_open: bool,
    /// The live jobs as of the last sample.
    status_rows: Vec<status_window::JobRow>,
    cpu: CpuMeter,
    /// The settings panel's 측정 button.
    pub(super) measurer: Measurer,
    /// Where measurements are kept (`None`: nowhere, tests).
    pub(super) tuning_store: Option<PathBuf>,
    /// The stored measurements, by host.
    pub(super) profiles: StoreFile,
}

impl App {
    /// The window for the config at `config_path`.
    pub fn new(cc: &eframe::CreationContext<'_>, config_path: PathBuf) -> Self {
        Self::open(&cc.egui_ctx, cc.storage, config_path)
    }

    /// [`App::new`] for a window that is already open (after the setup screen).
    pub fn open(ctx: &egui::Context, storage: Option<&dyn eframe::Storage>, config_path: PathBuf) -> Self {
        let (cfg, config_error) = load_config(&config_path);
        let parts = Parts {
            cfg,
            mode: Mode::of(&config_path),
            config_path,
            local: Arc::new(LocalSource),
            roots: local_root_specs(),
            remote: remote_factory(),
            fetch_devices: true,
            service: probe_service,
        };
        let mut app = Self::with_parts(ctx, parts);
        app.config_error = config_error;
        app.set_tuning_store(Some(crate::tune::Store::default_path()));
        app.roots_source = Some(local_root_specs);
        #[cfg(windows)]
        app.watch_drives();
        if let Some(s) = storage {
            app.restore(s);
        }
        app
    }

    /// An app browsing `local_src` with a default config (tests).
    pub fn with_source(ctx: &egui::Context, local_src: Arc<dyn Source>, roots: Vec<RootSpec>) -> Self {
        let parts = Parts {
            cfg: Config::default(),
            config_path: PathBuf::from("tailpipe.toml"),
            local: local_src,
            roots,
            remote: remote_factory(),
            fetch_devices: false,
            mode: Mode::Portable,
            service: || SvcState::Missing,
        };
        Self::with_parts(ctx, parts)
    }

    pub fn with_parts(ctx: &egui::Context, p: Parts) -> Self {
        theme::install(ctx);
        let c = ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || c.request_repaint());
        let (w, w2) = (wake.clone(), wake.clone());
        let local_loader = Loader::new(2, move || w());
        let remote_loader = Loader::new(4, move || w2());
        let cfg = Arc::new(RwLock::new(p.cfg));
        let (qc, w) = (cfg.clone(), wake.clone());
        let queue = Queue::new(move || qc.read().unwrap_or_else(|e| e.into_inner()).clone(), move || w());
        let (picks_tx, picks_rx) = unbounded();
        let (roots_tx, roots_rx) = unbounded();
        let mut app = App {
            cfg,
            config_path: p.config_path,
            view: View::SideBySide,
            local_loader,
            remote_loader,
            queue,
            devices: DeviceList::new(),
            local_src: p.local,
            local: TreeModel::new(p.roots),
            remote: None,
            remote_factory: p.remote,
            wake,
            mode: p.mode,
            service: p.service,
            settings: None,
            next_key: 10,
            next_gen: 0,
            local_inflight: 0,
            remote_inflight: 0,
            pending: Vec::new(),
            finished_mark: 0,
            questions: VecDeque::new(),
            dialog: None,
            settings_open: false,
            last_remote: String::new(),
            last_download: None,
            expanded_jobs: HashSet::new(),
            preview: None,
            picks_tx,
            picks_rx,
            picking: false,
            close_confirm: false,
            allow_close: false,
            notice: None,
            config_error: None,
            roots_source: None,
            roots_tx,
            roots_rx,
            #[cfg(windows)]
            alive: Arc::new(()),
            file_dialog: None,
            #[cfg(windows)]
            updater: Updater::new(),
            history: History::new(),
            status_open: false,
            status_rows: Vec::new(),
            cpu: CpuMeter::default(),
            measurer: Measurer::default(),
            tuning_store: None,
            profiles: StoreFile::default(),
        };
        if p.fetch_devices {
            app.refresh_devices();
        }
        app
    }

    fn restore(&mut self, s: &dyn eframe::Storage) {
        if let Some(v) = eframe::get_value::<String>(s, KEY_VIEW) {
            self.view = if v == "explorer" { View::Explorer } else { View::SideBySide };
        }
        match eframe::get_value::<Option<Choice>>(s, KEY_DEVICE) {
            Some(c) => self.devices.selected = c,
            None => self.devices.legacy = legacy_device(s),
        }
        self.last_remote = eframe::get_value::<String>(s, KEY_REMOTE).unwrap_or_default();
        self.last_download = eframe::get_value::<Option<String>>(s, KEY_DOWNLOAD).flatten().map(PathBuf::from);
    }

    pub(super) fn cfg_now(&self) -> Config {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(super) fn refresh_devices(&mut self) {
        let port = self.cfg_now().port;
        self.devices.refresh(port, self.wake.clone());
    }

    /// Show `text` for a few seconds.
    pub(super) fn tell(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now()));
        (self.wake)();
    }

    // ---- local roots (drives) ----

    /// Read the local roots again on a thread (the pane's refresh button).
    pub fn refresh_local_roots(&self) {
        let Some(read) = self.roots_source else { return };
        let (tx, wake) = (self.roots_tx.clone(), self.wake.clone());
        let _ = std::thread::Builder::new().name("local-roots".into()).spawn(move || {
            if tx.send(read()).is_ok() {
                wake();
            }
        });
    }

    /// Watch the drive letters (a cheap bitmask) and read the roots again when they change.
    #[cfg(windows)]
    fn watch_drives(&self) {
        let Some(read) = self.roots_source else { return };
        let (tx, wake, alive) = (self.roots_tx.clone(), self.wake.clone(), Arc::downgrade(&self.alive));
        let _ = std::thread::Builder::new().name("drive-watch".into()).spawn(move || {
            let mut last = drive_mask();
            while Weak::strong_count(&alive) > 0 {
                std::thread::sleep(Duration::from_secs(2));
                let now = drive_mask();
                if now != last {
                    last = now;
                    if tx.send(read()).is_err() {
                        return;
                    }
                    wake();
                }
            }
        });
    }

    /// Read the local roots from `read` from now on (tests).
    pub fn set_roots_source(&mut self, read: fn() -> Vec<RootSpec>) {
        self.roots_source = Some(read);
    }

    // ---- listings ----

    fn request(&mut self, key: u32, req: LoadReq) {
        if key == LOCAL_TREE {
            self.local_inflight += 1;
            self.local_loader.request(key, self.local_src.clone(), req);
            return;
        }
        let src = match &self.remote {
            Some(r) if [r.tree_key, r.folders_key, r.table_key].contains(&key) => r.src.clone(),
            _ => return,
        };
        self.remote_inflight += 1;
        self.remote_loader.request(key, src, req);
    }

    /// Forget the peer listings still queued or running (the peer changed).
    fn drop_remote_listings(&mut self) {
        let w = self.wake.clone();
        self.remote_loader = Loader::new(4, move || w());
        self.remote_inflight = 0;
    }

    /// Send the listings asked for during the frame, after stopping the walks of folders that
    /// were collapsed. One batch: trees asking for the same folder now share one walk.
    pub(super) fn flush(&mut self) {
        for (node, generation) in self.local.take_stopped() {
            self.local_loader.stop(LOCAL_TREE, node, generation);
        }
        self.pending.extend(self.local.take_loads().into_iter().map(|q| (LOCAL_TREE, q)));
        if let Some(r) = self.remote.as_mut() {
            for (t, key) in [(&mut r.tree, r.tree_key), (&mut r.folders, r.folders_key)] {
                for (node, generation) in t.take_stopped() {
                    self.remote_loader.stop(key, node, generation);
                }
                self.pending.extend(t.take_loads().into_iter().map(|q| (key, q)));
            }
        }
        if self.pending.is_empty() {
            return;
        }
        self.local_loader.begin_batch();
        self.remote_loader.begin_batch();
        for (k, r) in std::mem::take(&mut self.pending) {
            self.request(k, r);
        }
    }

    fn pump(&mut self) {
        for l in self.local_loader.poll() {
            if matches!(l.event, Event::Listed { .. }) {
                self.local_inflight = self.local_inflight.saturating_sub(1);
            }
            tree_event(&mut self.local, l);
        }
        if let Some(roots) = self.roots_rx.try_iter().last() {
            self.local.set_roots(roots);
        }
        for l in self.remote_loader.poll() {
            let listed = matches!(l.event, Event::Listed { .. });
            if listed {
                self.remote_inflight = self.remote_inflight.saturating_sub(1);
            }
            let k = l.key;
            let Some(r) = self.remote.as_mut() else { continue };
            if k.tree == r.tree_key {
                tree_event(&mut r.tree, l);
            } else if k.tree == r.folders_key {
                tree_event(&mut r.folders, l);
                // Mark the open folder once its row exists.
                if listed
                    && r.folders.selected_one().is_none()
                    && let Some(id) = r.folders.find(&r.table.path)
                {
                    r.folders.select(id, Mods::default());
                }
            } else if k.tree == r.table_key {
                let (t, g) = (&mut r.table, k.generation);
                match l.event {
                    Event::Listed { result, sized } => t.apply_listing(g, result, sized),
                    Event::Size { name, size } => t.apply_size(g, &name, size),
                    Event::SizesEnd => t.sizes_end(g),
                }
            }
        }
        self.devices.poll();
        while let Some(q) = self.queue.take_question() {
            self.questions.push_back(q);
        }
        if self.preview.is_none() && (self.dialog.is_some() || !self.questions.is_empty()) {
            // A cancelled job no longer waits for its answer.
            let waiting = self.queue.waiting_for_answer();
            self.questions.retain(|q| waiting.contains(&q.job));
            if self.dialog.as_ref().is_some_and(|d| !waiting.contains(&d.ask.job)) {
                self.dialog = None;
            }
        }
        if self.dialog.is_none()
            && let Some(q) = self.questions.pop_front()
        {
            let more = self.queue.batch_has_more(q.job);
            self.dialog = Some(ConflictDialog::new(q).with_rest(more));
        }
        for f in self.queue.finished_since(self.finished_mark) {
            self.finished_mark = self.finished_mark.max(f.seq);
            #[cfg(target_os = "macos")]
            if f.spec.dir == Direction::Push {
                // A push can compose names in the source, including inside an open folder.
                for path in f.spec.local.ancestors().take(2) {
                    for q in self.local.refresh(&path.to_string_lossy()) {
                        self.pending.push((LOCAL_TREE, q));
                    }
                }
            }
            if !matches!(f.state, JobState::Done | JobState::PartlyFailed) {
                continue;
            }
            match f.spec.dir {
                Direction::Push => self.reload_remote(&f.spec.host, &f.spec.remote),
                Direction::Pull => {
                    let p = f.spec.local.to_string_lossy().into_owned();
                    for q in self.local.refresh(&p) {
                        self.pending.push((LOCAL_TREE, q));
                    }
                }
            }
        }
        while let Ok((pick, paths)) = self.picks_rx.try_recv() {
            self.picking = false;
            self.picked(pick, paths);
        }
    }

    /// Show the peer folder `path` again after something was sent into it.
    fn reload_remote(&mut self, host: &str, path: &str) {
        let Some(r) = self.remote.as_mut() else { return };
        if r.peer.host != host {
            return;
        }
        for q in r.tree.refresh(path) {
            self.pending.push((r.tree_key, q));
        }
        for q in r.folders.refresh(path) {
            self.pending.push((r.folders_key, q));
        }
        if r.table.path == path {
            let p = path.to_string();
            self.open_table(&p, true);
        }
    }

    // ---- the peer ----

    fn wanted_peer(&self) -> Option<(Choice, Peer)> {
        if self.config_error.is_some() {
            // No key: every connection would fail.
            return None;
        }
        let sel = self.devices.selected.as_ref()?;
        if self.devices.loading && !self.devices.is_available(sel) {
            // Until the list arrives a saved device may come back: keep what is open.
            return self.remote.as_ref().filter(|r| &r.choice == sel).map(|r| (r.choice.clone(), r.peer.clone()));
        }
        Some((sel.clone(), self.devices.peer_for(sel)?))
    }

    pub(super) fn sync_peer(&mut self) {
        if self.config_error.is_some() && !self.cfg_now().psk.trim().is_empty() {
            // Settings were applied since: the config is good again.
            self.config_error = None;
        }
        let want = self.wanted_peer();
        let same = match (&want, &mut self.remote) {
            (Some((c, p)), Some(r)) if &r.choice == c && r.peer.host == p.host => {
                // Only the shown name changed (e.g. a device with the same name appeared).
                r.peer.label.clone_from(&p.label);
                true
            }
            (None, None) => true,
            _ => false,
        };
        if !same {
            // Also after settings dropped the peer: its listings would still hold the workers.
            if self.remote.take().is_some() || self.remote_inflight > 0 {
                self.drop_remote_listings();
            }
            if let Some((c, p)) = want {
                self.connect(c, p);
            }
        }
    }

    fn connect(&mut self, choice: Choice, peer: Peer) {
        let src = (self.remote_factory)(&peer, &self.cfg_now());
        let k = self.next_key;
        self.next_key += 3;
        let mut tree = TreeModel::new(vec![share_root()]);
        let mut folders = TreeModel::new(vec![share_root()]);
        folders.folders_only = true;
        folders.refresh_rows();
        let (t0, f0) = (tree.roots()[0], folders.roots()[0]);
        if let Some(q) = tree.expand(t0) {
            self.pending.push((k, q));
        }
        if let Some(q) = folders.expand(f0) {
            self.pending.push((k + 1, q));
        }
        self.remote = Some(Remote {
            choice,
            peer,
            src,
            tree,
            folders,
            table: FileTable::new(),
            tree_key: k,
            folders_key: k + 1,
            table_key: k + 2,
        });
        let start = self.last_remote.clone();
        self.browse(&start);
    }

    /// Choose a listed device by id (or by its name if no other listed device has it), or a
    /// typed host name or address.
    pub fn select_device(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let c = self.devices.resolve(name);
        self.choose(c);
    }

    pub(super) fn choose(&mut self, c: Choice) {
        if self.devices.selected.as_ref() != Some(&c) {
            self.last_remote.clear();
        }
        self.devices.selected = Some(c);
        self.sync_peer();
        self.flush();
    }

    /// Open the peer folder `path` in the explorer's table.
    pub fn browse(&mut self, path: &str) {
        self.open_table(path, false);
    }

    /// Open the peer folder `path` in the table; `fresh` reads it again rather than taking in a
    /// walk of it that is still going (after a transfer, the refresh button).
    pub(super) fn open_table(&mut self, path: &str, fresh: bool) {
        let Some(r) = self.remote.as_mut() else { return };
        self.next_gen += 1;
        r.table.open(path, self.next_gen);
        let req = LoadReq { node: 0, generation: self.next_gen, path: path.to_string(), fresh };
        self.pending.push((r.table_key, req));
        match r.folders.find(path) {
            Some(id) => r.folders.select(id, Mods::default()),
            None => r.folders.clear_selection(),
        }
        self.last_remote = path.to_string();
        self.flush();
    }

    // ---- transfers ----

    /// Queue one job per item for the open peer. Returns how many were queued.
    pub(super) fn enqueue(&mut self, dir: Direction, items: &[NodePath], dest: &str) -> usize {
        let Some(peer) = self.remote.as_ref().map(|r| r.peer.clone()) else { return 0 };
        self.enqueue_to(&peer, dir, items, dest)
    }

    /// Queue one job per item for `peer`, as one batch. Says so when a root was left out.
    fn enqueue_to(&mut self, peer: &Peer, dir: Direction, items: &[NodePath], dest: &str) -> usize {
        if items.iter().any(|it| is_root(dir, it)) {
            self.tell(ROOT_NOTICE);
        }
        let jobs = plan_jobs(dir, items, dest, peer);
        let n = jobs.len();
        self.queue.add_batch(jobs);
        n
    }

    /// The open peer, for a file dialog's jobs.
    fn target(&self) -> Option<Target> {
        self.remote.as_ref().map(|r| Target { choice: r.choice.clone(), peer: r.peer.clone() })
    }

    /// Ask for the local folder that receives these peer items (the 내려받기 button).
    pub(super) fn pick_download(&mut self, items: Vec<NodePath>) {
        if let Some(t) = self.target() {
            self.pick(Pick::Download(t, items));
        }
    }

    /// Ask for files (or a folder) to send into the open peer folder (the 올리기 buttons).
    pub fn pick_upload(&mut self, folder: bool) {
        let Some(t) = self.target() else { return };
        let Some(dest) = self.remote.as_ref().map(|r| r.table.path.clone()) else { return };
        self.pick(if folder { Pick::UploadFolder(t, dest) } else { Pick::UploadFiles(t, dest) });
    }

    /// Show `dialog` instead of the native file dialogs (tests).
    pub fn set_file_dialog(&mut self, dialog: FileDialog) {
        self.file_dialog = Some(dialog);
    }

    /// Show a file dialog on its own thread (the window keeps drawing meanwhile).
    pub(super) fn pick(&mut self, pick: Pick) {
        if self.picking {
            return;
        }
        let (tx, wake, start) = (self.picks_tx.clone(), self.wake.clone(), self.last_download.clone());
        let fake = self.file_dialog.clone();
        let spawned = std::thread::Builder::new().name("file-dialog".into()).spawn(move || {
            let d = rfd::FileDialog::new();
            let paths: Vec<PathBuf> = match (&pick, fake) {
                (_, Some(fake)) => fake(),
                (Pick::Download(..), None) => {
                    let d = d.set_title("받을 폴더 고르기");
                    let d = match &start {
                        Some(s) => d.set_directory(s),
                        None => d,
                    };
                    d.pick_folder().into_iter().collect()
                }
                (Pick::UploadFiles(..), None) => d.set_title("올릴 파일 고르기").pick_files().unwrap_or_default(),
                (Pick::UploadFolder(..), None) => d.set_title("올릴 폴더 고르기").pick_folder().into_iter().collect(),
            };
            let _ = tx.send((pick, paths));
            wake();
        });
        self.picking = spawned.is_ok();
    }

    /// A file dialog answered: queue the jobs for the device it was opened for.
    fn picked(&mut self, pick: Pick, paths: Vec<PathBuf>) {
        let Some(first) = paths.first().cloned() else { return };
        let t = match &pick {
            Pick::Download(t, _) | Pick::UploadFiles(t, _) | Pick::UploadFolder(t, _) => t.clone(),
        };
        if !self.devices.is_available(&t.choice) {
            self.tell(format!("파일을 고르는 동안 {} 기기가 목록에서 사라져 전송하지 않았습니다.", t.peer.label));
            return;
        }
        match pick {
            Pick::Download(_, items) => {
                self.enqueue_to(&t.peer, Direction::Pull, &items, &first.to_string_lossy());
                self.last_download = Some(first);
            }
            Pick::UploadFiles(_, dest) | Pick::UploadFolder(_, dest) => {
                let items: Vec<NodePath> = paths.iter().map(|p| local_item(p)).collect();
                self.enqueue_to(&t.peer, Direction::Push, &items, &dest);
            }
        }
    }

    // ---- test hooks ----

    /// Open the local folder `path` (it must be visible) and wait for its listing.
    pub fn open_local(&mut self, path: &str) {
        self.open_local_nowait(path);
        self.settle();
    }

    /// Open the local folder `path` (it must be visible); its listing arrives later.
    pub fn open_local_nowait(&mut self, path: &str) {
        if let Some(id) = self.local.find(path)
            && let Some(req) = self.local.expand(id)
        {
            self.pending.push((LOCAL_TREE, req));
        }
        self.flush();
    }

    /// Open the peer folder `path` in both peer trees (it must be visible) and wait.
    pub fn open_remote(&mut self, path: &str) {
        self.open_remote_nowait(path);
        self.settle();
    }

    /// Open the peer folder `path` in both peer trees (it must be visible); its listing arrives later.
    pub fn open_remote_nowait(&mut self, path: &str) {
        if let Some(r) = self.remote.as_mut() {
            let Remote { tree, folders, tree_key, folders_key, .. } = r;
            for (t, key) in [(tree, *tree_key), (folders, *folders_key)] {
                if let Some(id) = t.find(path)
                    && let Some(req) = t.expand(id)
                {
                    self.pending.push((key, req));
                }
            }
        }
        self.flush();
    }

    /// Wait (up to 5 s) until every requested listing, and the folder sizes that follow it,
    /// has arrived and been applied.
    pub fn settle(&mut self) {
        self.flush();
        let t = Instant::now();
        let busy = |a: &Self| {
            a.local_inflight + a.remote_inflight > 0 || !a.local_loader.is_idle() || !a.remote_loader.is_idle()
        };
        while busy(self) && t.elapsed() < Duration::from_secs(5) {
            self.pump();
            self.flush();
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub fn local_tree(&mut self) -> &mut TreeModel {
        &mut self.local
    }

    pub fn remote_tree(&mut self) -> Option<&mut TreeModel> {
        self.remote.as_mut().map(|r| &mut r.tree)
    }

    pub fn table(&mut self) -> Option<&mut FileTable> {
        self.remote.as_mut().map(|r| &mut r.table)
    }

    pub fn devices_mut(&mut self) -> &mut DeviceList {
        &mut self.devices
    }

    /// Take in what background work delivered (listings, devices, dialogs, drives) and send new
    /// requests, as a frame does.
    pub fn poll(&mut self) {
        self.pump();
        self.sync_peer();
        self.flush();
    }

    /// The hint in an empty peer pane.
    pub(super) fn no_peer_hint(&self, default: &'static str) -> &'static str {
        if self.config_error.is_some() {
            "설정 파일을 읽지 못해 다른 기기에 연결할 수 없습니다"
        } else {
            default
        }
    }

    /// The open peer.
    pub fn peer(&self) -> Option<&Peer> {
        self.remote.as_ref().map(|r| &r.peer)
    }

    /// The transfer queue's jobs.
    pub fn jobs(&self) -> Arc<Vec<JobView>> {
        self.queue.jobs()
    }

    /// The message on show, if any.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_ref().map(|(t, _)| t.as_str())
    }

    /// Why the config could not be read, if it could not.
    pub fn config_error(&self) -> Option<&str> {
        self.config_error.as_deref()
    }

    /// Act as if the config could not be read, for `reason` (tests; [`App::open`] does it for real).
    pub fn fail_config(&mut self, reason: String) {
        self.config_error = Some(reason);
        self.sync_peer();
    }

    pub fn set_view(&mut self, v: View) {
        self.view = v;
    }

    /// Draw these jobs instead of the real queue's.
    pub fn preview_jobs(&mut self, jobs: Vec<JobView>) {
        self.preview = Some(Arc::new(jobs));
    }

    /// Offer the update `m` on the top bar (what a background check does when it finds one).
    #[cfg(windows)]
    pub fn offer_update(&mut self, m: crate::update::Manifest) {
        self.updater.offer(m);
    }

    /// This window is the installed copy: clear old downloads and look for updates.
    #[cfg(windows)]
    pub fn start_update_checks(&self, ctx: &egui::Context) {
        if let Some(root) = crate::update::staging_root() {
            crate::update::Staging::clean_abandoned(&root);
        }
        // 0.3.0 downloaded into `update\<version>` and never removed it.
        if let Some(legacy) = crate::update::legacy_download_root() {
            crate::update::remove_legacy_downloads(&legacy);
        }
        self.updater.start_checks(ctx);
    }

    /// Take in the updater's news: a failure goes to the banner. An installed update starts the
    /// new copy and closes this window without asking, once no transfer runs (one queued while
    /// the install ran would otherwise be cut off).
    #[cfg(windows)]
    fn poll_updater(&mut self, ctx: &egui::Context) {
        let busy = self.queue.busy();
        match self.updater.poll(ctx, busy) {
            Some(Outcome::Failed(msg)) => self.tell(msg),
            Some(Outcome::Installed) => {
                if let Some(msg) = self.updater.notice_after_install(busy) {
                    self.tell(msg);
                }
            }
            None => {}
        }
        if self.updater.ready_to_restart(busy) {
            match super::updater::schedule_restart() {
                Ok(()) => {
                    self.updater.restarted();
                    self.allow_close = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                Err(e) => {
                    log::warn!("schedule update restart: {e:#}");
                    let msg = self.updater.restart_failed(&e.to_string());
                    self.tell(msg);
                }
            }
        }
    }

    /// True while a real (not previewed) transfer waits or runs.
    pub(super) fn transfers_busy(&self) -> bool {
        self.preview.is_none() && self.queue.busy()
    }

    /// The 전송 현황 record (pictures and tests feed it).
    pub fn history_mut(&mut self) -> &mut History {
        &mut self.history
    }

    /// Open or close the 전송 현황 window.
    pub fn show_status(&mut self, open: bool) {
        self.status_open = open;
    }

    /// Whether the 전송 현황 window is open.
    pub fn status_shown(&self) -> bool {
        self.status_open
    }

    /// Sample the live jobs (at most once a second) and draw the 전송 현황 window if it is open.
    fn status(&mut self, ctx: &egui::Context, pal: &Palette) {
        let now = Instant::now();
        // The queue is read only when a sample is due, not every frame.
        if self.history.due(now) {
            let live = if self.preview.is_none() {
                self.queue.sample_history(&mut self.history, now)
            } else {
                self.history.update(now, &[]);
                Vec::new()
            };
            self.status_rows = status_window::rows(&live, &self.history);
        }
        if !self.status_rows.is_empty() || self.queue.has_final_counters() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        if !self.status_open {
            return;
        }
        let cpu = self.cpu.sample(now);
        let rows = &self.status_rows;
        let mut builder = egui::ViewportBuilder::default()
            .with_title(status_window::TITLE)
            .with_inner_size(status_window::SIZE)
            .with_min_inner_size([520.0, 320.0]);
        static ICON: std::sync::OnceLock<Option<Arc<egui::IconData>>> = std::sync::OnceLock::new();
        if let Some(icon) = ICON.get_or_init(|| super::window_icon().ok().map(Arc::new)) {
            builder = builder.with_icon(icon.clone());
        }
        let hist = &self.history;
        let close = ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("status"), builder, |ui, _class| {
            egui::CentralPanel::no_frame().show(ui, |ui| status_window::show(ui, pal, hist, rows, cpu));
            ui.ctx().input(|i| i.viewport().close_requested())
        });
        if close {
            self.status_open = false;
        }
        // The CPU reading and the chart move once a second while the window is open.
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    /// Show the same-name dialog for `ask`.
    pub fn ask(&mut self, ask: ConflictAsk) {
        self.dialog = Some(ConflictDialog::new(ask));
    }

    // ---- drawing ----

    fn handle_close(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_close
            && self.preview.is_none()
            && self.queue.busy()
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.close_confirm = true;
        }
    }

    fn top_bar(&mut self, ui: &mut Ui, pal: &Palette) {
        let frame = egui::Frame::new().fill(pal.surface).inner_margin(Margin::symmetric(14, 8));
        let (settings_open, view, status_open) = (self.settings_open, self.view, self.status_open);
        #[cfg(windows)]
        let update = self.updater.button(self.preview.is_none() && self.queue.busy());
        #[cfg(windows)]
        let mut update_clicked = false;
        let (_, (gear, chart, new_view)) = egui::Panel::top("top-bar")
            .frame(frame)
            .show(ui, |ui| {
                egui::Sides::new().height(32.0).show(
                    ui,
                    |ui| {
                        ui.label(RichText::new(icon::ARROWS_LEFT_RIGHT).size(20.0).color(pal.accent));
                        ui.label(RichText::new("Tailpipe").size(16.0).strong().color(pal.text));
                        ui.add_space(18.0);
                        self.device_picker(ui, pal);
                    },
                    |ui| {
                        let gear = egui::Button::new(RichText::new(icon::GEAR_SIX).size(17.0))
                            .selected(settings_open)
                            .min_size(vec2(34.0, 30.0));
                        let gear = ui.add(gear).on_hover_text("설정").clicked();
                        let chart = egui::Button::new(RichText::new(icon::CHART_LINE).size(17.0))
                            .selected(status_open)
                            .min_size(vec2(34.0, 30.0));
                        let chart = ui.add(chart).on_hover_text("전송 현황 창을 엽니다").clicked();
                        ui.add_space(8.0);
                        let new_view = view_switch(ui, pal, view);
                        #[cfg(windows)]
                        {
                            update_clicked = update.is_some_and(|b| update_button(ui, pal, b));
                        }
                        (gear, chart, new_view)
                    },
                )
            })
            .inner;
        if gear {
            self.toggle_settings();
        }
        if chart {
            self.status_open = !self.status_open;
        }
        if let Some(v) = new_view {
            self.view = v;
        }
        #[cfg(windows)]
        if update_clicked && self.preview.is_none() {
            self.updater.start(ui.ctx(), self.queue.busy());
        }
    }

    fn device_picker(&mut self, ui: &mut Ui, pal: &Palette) {
        let sel = self.devices.selected_label();
        let shown = self.devices.selected_id().and_then(|id| self.devices.find(id));
        let (dot, hollow) = match shown {
            Some(d) => {
                let (c, h, _) = DeviceList::look(d, pal);
                (c, h)
            }
            None => (pal.muted, true),
        };
        let mut job = LayoutJob::default();
        job.append(if hollow { "○" } else { "●" }, 0.0, TextFormat::simple(FontId::proportional(12.0), dot));
        let label = sel.unwrap_or_else(|| "상대 기기 고르기".into());
        job.append(&format!("  {label}"), 0.0, TextFormat::simple(FontId::proportional(14.0), pal.text));
        let mut chosen: Option<Choice> = None;
        let mut refresh = false;
        egui::ComboBox::from_id_salt("device-picker")
            .selected_text(job)
            .width(230.0)
            .height(440.0)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show_ui(ui, |ui| self.device_menu(ui, pal, &mut chosen, &mut refresh));
        if refresh {
            self.refresh_devices();
        }
        if let Some(c) = chosen {
            self.choose(c);
        }
    }

    fn device_menu(&mut self, ui: &mut Ui, pal: &Palette, chosen: &mut Option<Choice>, refresh: &mut bool) {
        ui.set_min_width(300.0);
        if self.devices.loading && self.devices.devices.is_empty() {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(RichText::new("기기 목록을 불러오는 중…").color(pal.muted));
            });
        }
        if let Some(e) = &self.devices.error {
            ui.add(egui::Label::new(RichText::new(e).size(12.5).color(pal.danger)).wrap());
        }
        for d in &self.devices.devices {
            let (c, hollow, status) = DeviceList::look(d, pal);
            let mut job = LayoutJob::default();
            job.append(if hollow { "○" } else { "●" }, 0.0, TextFormat::simple(FontId::proportional(12.0), c));
            let name = self.devices.display_name(d);
            job.append(&format!("  {name}"), 0.0, TextFormat::simple(FontId::proportional(14.0), pal.text));
            job.append(&format!("   {status}"), 0.0, TextFormat::simple(FontId::proportional(12.5), pal.muted));
            let on = self.devices.selected_id() == Some(d.dev.id.as_str());
            if ui.selectable_label(on, job).clicked() {
                *chosen = Some(Choice::Device { id: d.dev.id.clone(), name: d.dev.name.clone() });
                ui.close();
            }
        }
        if self.devices.devices.is_empty() && !self.devices.loading && self.devices.error.is_none() {
            ui.label(RichText::new("표시할 기기가 없습니다.").color(pal.muted));
        }
        ui.separator();
        ui.label(RichText::new("직접 입력 (기기 이름이나 주소)").size(12.5).color(pal.muted));
        ui.horizontal(|ui| {
            let id = Id::new("device-menu-manual");
            let te = paint::input(ui, pal, id, &mut self.devices.manual, "예: nas 또는 100.64.0.2", 210.0);
            let ok = !self.devices.manual.trim().is_empty();
            let enter = te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.add_enabled(ok, egui::Button::new("연결")).clicked() || (ok && enter) {
                *chosen = Some(self.devices.resolve(self.devices.manual.trim()));
                ui.close();
            }
        });
        ui.separator();
        if ui.button(format!("{}  목록 새로 고침", icon::ARROW_CLOCKWISE)).clicked() {
            *refresh = true;
        }
    }

    fn queue_panel(&mut self, ui: &mut Ui, pal: &Palette) {
        let jobs = match &self.preview {
            Some(j) => j.clone(),
            None => self.queue.jobs(),
        };
        let frame =
            egui::Frame::new().fill(pal.surface).inner_margin(Margin { left: 14, right: 14, top: 8, bottom: 8 });
        let expanded = &self.expanded_jobs;
        let actions = egui::Panel::bottom("queue")
            .resizable(true)
            .default_size(176.0)
            .size_range(96.0..=520.0)
            .frame(frame)
            .show(ui, |ui| {
                // Keep the panel's height (a resizable panel otherwise shrinks to its contents).
                ui.set_min_height(ui.available_height());
                queue_panel::show(ui, pal, &jobs, expanded)
            })
            .inner;
        for a in actions {
            match a {
                JobAction::Toggle(id) => {
                    if !self.expanded_jobs.remove(&id) {
                        self.expanded_jobs.insert(id);
                    }
                }
                _ if self.preview.is_some() => {}
                JobAction::Cancel(id) => self.queue.cancel(id),
                JobAction::Retry(id) => {
                    if let Some(j) = jobs.iter().find(|j| j.id == id) {
                        self.queue.add(j.spec.clone());
                    }
                }
                JobAction::ClearFinished => self.queue.clear_finished(),
            }
        }
    }

    /// Where files dropped from the OS go: the open (explorer) or chosen
    /// (side-by-side) peer folder.
    fn drop_target(&self) -> Option<String> {
        let r = self.remote.as_ref()?;
        Some(match self.view {
            View::Explorer => r.table.path.clone(),
            View::SideBySide => r.tree.destination().map(|id| r.tree.node(id).path.clone()).unwrap_or_default(),
        })
    }

    fn os_drops(&mut self, ctx: &egui::Context, pal: &Palette) {
        if self.dialog.is_some() || self.close_confirm {
            // A question is open: files dropped meanwhile are ignored, not queued behind it.
            return;
        }
        let (hovering, dropped) = ctx.input(|i| {
            let paths: Vec<PathBuf> = i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect();
            (!i.raw.hovered_files.is_empty(), paths)
        });
        let target = self.drop_target();
        if hovering {
            let text = match (&target, &self.remote) {
                (Some(dest), Some(r)) if dest.is_empty() => format!("놓으면 {} 공유 폴더로 올립니다", r.peer.label),
                (Some(dest), Some(r)) => format!("놓으면 {} 공유 폴더의 /{dest}(으)로 올립니다", r.peer.label),
                _ => "먼저 위에서 상대 기기를 고르세요".to_string(),
            };
            let painter = ctx.layer_painter(LayerId::new(Order::Foreground, Id::new("os-drop")));
            let screen = ctx.content_rect();
            painter.rect_filled(screen, 0.0, Color32::from_black_alpha(90));
            let card = Rect::from_center_size(screen.center(), vec2(480.0, 92.0));
            painter.rect(card, 12.0, pal.surface, Stroke::new(1.5, pal.accent), StrokeKind::Inside);
            let glyph_pos = card.center() - vec2(0.0, 14.0);
            painter.text(glyph_pos, Align2::CENTER_CENTER, icon::UPLOAD_SIMPLE, FontId::proportional(24.0), pal.accent);
            painter.text(
                card.center() + vec2(0.0, 18.0),
                Align2::CENTER_CENTER,
                text,
                FontId::proportional(14.0),
                pal.text,
            );
        }
        if !dropped.is_empty()
            && let Some(dest) = target
        {
            let items: Vec<NodePath> = dropped.iter().map(|p| local_item(p)).collect();
            self.enqueue(Direction::Push, &items, &dest);
        }
    }

    /// The config problem and the latest notice, under the top bar.
    fn banner(&mut self, ui: &mut Ui, pal: &Palette) {
        if self.notice.as_ref().is_some_and(|(_, at)| at.elapsed() >= NOTICE_FOR) {
            self.notice = None;
        }
        if self.config_error.is_none() && self.notice.is_none() {
            return;
        }
        let frame =
            egui::Frame::new().fill(pal.surface).inner_margin(Margin { left: 14, right: 14, top: 0, bottom: 8 });
        let mut close = false;
        egui::Panel::top("banner").frame(frame).show(ui, |ui| {
            if let Some(e) = &self.config_error {
                paint::notice(ui, pal, icon::WARNING, pal.danger, e);
            }
            if let Some((text, at)) = &self.notice {
                ui.horizontal(|ui| {
                    let w = ui.available_width() - 34.0;
                    ui.scope(|ui| {
                        ui.set_max_width(w);
                        paint::notice(ui, pal, icon::INFO, pal.accent, text);
                    });
                    close = ui.add(paint::icon_button(icon::X)).on_hover_text("닫기").clicked();
                });
                ui.ctx().request_repaint_after(NOTICE_FOR.saturating_sub(at.elapsed()));
            }
        });
        if close {
            self.notice = None;
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context, pal: &Palette) {
        if let Some(d) = self.dialog.as_mut()
            && let Some(answer) = d.show(ctx, pal)
        {
            if let Some(overwrite) = d.rest_answer() {
                self.queue.apply_to_rest(d.ask.job, overwrite);
            }
            let _ = d.ask.reply.send(answer);
            self.dialog = None;
        }
        if self.close_confirm {
            self.close_dialog(ctx, pal);
        }
    }

    fn close_dialog(&mut self, ctx: &egui::Context, pal: &Palette) {
        let frame = egui::Frame::new()
            .fill(pal.surface)
            .stroke(Stroke::new(1.0, pal.border))
            .corner_radius(12)
            .inner_margin(Margin::same(22))
            .shadow(ctx.global_style().visuals.popup_shadow);
        let mut decision = None;
        let m = egui::Modal::new(Id::new("close-confirm")).frame(frame).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.label(RichText::new("전송을 멈추고 닫을까요?").size(17.0).strong().color(pal.text));
            ui.add_space(4.0);
            let body = "진행 중이거나 기다리는 전송이 있습니다. 지금 닫으면 멈추고, 같은 항목을 다시 보내거나 받으면 받은 데까지 이어서 진행합니다.";
            ui.label(RichText::new(body).size(13.0).color(pal.muted));
            ui.add_space(16.0);
            let (_, d) = egui::Sides::new().show(
                ui,
                |_| {},
                |ui| {
                    let mut d = None;
                    let close = egui::Button::new(RichText::new("닫기").color(Color32::WHITE).strong())
                        .fill(pal.danger)
                        .min_size(vec2(72.0, 30.0));
                    if ui.add(close).clicked() {
                        d = Some(true);
                    }
                    if ui.add(egui::Button::new("계속 전송").min_size(vec2(0.0, 30.0))).clicked() {
                        d = Some(false);
                    }
                    d
                },
            );
            decision = d;
        });
        if decision.is_none() && m.should_close() {
            decision = Some(false);
        }
        match decision {
            Some(true) => {
                self.close_confirm = false;
                self.allow_close = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Some(false) => self.close_confirm = false,
            None => {}
        }
    }
}

/// The update button (see [`Updater::button`]); true when clicked.
#[cfg(windows)]
fn update_button(ui: &mut Ui, pal: &Palette, b: super::updater::ButtonView) -> bool {
    ui.add_space(8.0);
    let text = format!("{}  {}", icon::ARROW_CIRCLE_UP, b.label);
    let button =
        if b.accent { paint::primary(text, pal) } else { egui::Button::new(RichText::new(text).color(pal.muted)) };
    let mut r = ui.add_enabled(b.enabled, button.min_size(vec2(0.0, 30.0)));
    if let Some(h) = b.hover {
        r = if b.enabled { r.on_hover_text(h) } else { r.on_disabled_hover_text(h) };
    }
    r.clicked()
}

/// The segmented `나란히 | 탐색기` switch (drawn right to left).
fn view_switch(ui: &mut Ui, pal: &Palette, current: View) -> Option<View> {
    let mut out = None;
    let track = ui.visuals().widgets.inactive.bg_fill;
    egui::Frame::new().fill(track).corner_radius(8).inner_margin(Margin::same(3)).show(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        for (v, glyph, label) in
            [(View::Explorer, icon::TREE_STRUCTURE, "탐색기"), (View::SideBySide, icon::COLUMNS, "나란히")]
        {
            let on = current == v;
            let text =
                RichText::new(format!("{glyph}  {label}")).size(13.5).color(if on { pal.text } else { pal.muted });
            let b = egui::Button::new(text)
                .fill(if on { pal.surface } else { Color32::TRANSPARENT })
                .stroke(if on { Stroke::new(1.0, pal.border) } else { Stroke::NONE })
                .corner_radius(6)
                .min_size(vec2(90.0, 26.0));
            if ui.add(b).clicked() {
                out = Some(v);
            }
        }
    });
    out
}

fn local_item(p: &Path) -> NodePath {
    NodePath {
        path: p.to_string_lossy().into_owned(),
        name: p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        is_dir: p.is_dir(),
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.pump();
        // Settings first: an applied key or port takes effect before the peer is (re)opened.
        self.poll_settings();
        self.poll_measure();
        #[cfg(windows)]
        self.poll_updater(&ctx);
        self.sync_peer();
        self.handle_close(&ctx);
        let pal = theme::current(&ctx);
        self.top_bar(ui, &pal);
        self.banner(ui, &pal);
        // Before the queue, so the panel runs the full height below the top bar.
        if self.settings_open {
            self.settings_panel(ui, &pal);
        }
        self.queue_panel(ui, &pal);
        let frame = egui::Frame::new().fill(pal.panel).inner_margin(Margin::same(10));
        egui::CentralPanel::no_frame().frame(frame).show(ui, |ui| match self.view {
            View::SideBySide => self.side_by_side(ui, &pal),
            View::Explorer => self.explorer(ui, &pal),
        });
        self.os_drops(&ctx, &pal);
        self.dialogs(&ctx, &pal);
        self.status(&ctx, &pal);
        self.flush();
        if self.preview.is_none() && self.queue.busy() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let view = match self.view {
            View::Explorer => "explorer",
            View::SideBySide => "side",
        };
        eframe::set_value(storage, KEY_VIEW, &view.to_string());
        // An old saved device not resolved yet stays where it is, to be read next time.
        if self.devices.selected.is_some() || self.devices.legacy.is_none() {
            eframe::set_value(storage, KEY_DEVICE, &self.devices.selected);
        }
        eframe::set_value(storage, KEY_REMOTE, &self.last_remote);
        let download = self.last_download.as_ref().map(|p| p.to_string_lossy().into_owned());
        eframe::set_value(storage, KEY_DOWNLOAD, &download);
    }

    fn on_exit(&mut self) {
        #[cfg(windows)]
        self.updater.cancel();
        self.measurer.abort();
        if !self.queue.shutdown(Duration::from_secs(5)) {
            log::warn!("some transfers were still stopping when the window closed");
        }
    }
}

/// The device an older version saved under `device` (a bare or an optional string), if any.
fn legacy_device(s: &dyn eframe::Storage) -> Option<String> {
    eframe::get_value::<String>(s, KEY_DEVICE_OLD)
        .or_else(|| eframe::get_value::<Option<String>>(s, KEY_DEVICE_OLD).flatten())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

/// The drive letters in use, one bit each (cheap to ask).
#[cfg(windows)]
fn drive_mask() -> u32 {
    // SAFETY: no arguments.
    unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() }
}

/// A drive (`C:\`) or the share itself (`""`): not sent or fetched as one item.
pub fn is_root(dir: Direction, it: &NodePath) -> bool {
    match dir {
        Direction::Push => Path::new(&it.path).file_name().is_none(),
        Direction::Pull => it.path.is_empty(),
    }
}

/// True if a folder above `p` (a path of `dir`'s side) is in `folders`.
fn under_any(dir: Direction, folders: &HashSet<&str>, p: &str) -> bool {
    match dir {
        Direction::Push => Path::new(p).ancestors().skip(1).any(|a| a.to_str().is_some_and(|a| folders.contains(a))),
        Direction::Pull => p.rmatch_indices('/').any(|(i, _)| folders.contains(&p[..i])),
    }
}

/// One job per chosen item: Push sends local `items` into the peer folder `dest`, Pull fetches
/// the peer's `items` into the local folder `dest`. Roots (a drive, the share itself) are skipped,
/// and so is an item whose folder is chosen too (it goes along with that folder).
pub fn plan_jobs(dir: Direction, items: &[NodePath], dest: &str, peer: &Peer) -> Vec<JobSpec> {
    let folders: HashSet<&str> =
        items.iter().filter(|a| a.is_dir && !is_root(dir, a)).map(|a| a.path.as_str()).collect();
    items
        .iter()
        .filter(|it| !is_root(dir, it))
        .filter(|it| !under_any(dir, &folders, &it.path))
        .map(|it| {
            let (local, remote) = match dir {
                Direction::Push => (PathBuf::from(&it.path), dest.to_string()),
                Direction::Pull => (PathBuf::from(dest), it.path.clone()),
            };
            JobSpec { dir, host: peer.host.clone(), host_label: peer.label.clone(), local, remote }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use crate::gui::source::{Dir, DirSize, Entry, Listed, SizeEvent, SizeFeed};
    use crate::gui::tree::{Load, Shown};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Every folder holds `A/`, `B/` and a file; their sizes grow forever. Counts the listings
    /// of each path and the walks that were stopped.
    #[derive(Default)]
    struct Walking {
        lists: Mutex<HashMap<String, usize>>,
        stopped: Arc<AtomicUsize>,
    }
    impl Walking {
        fn lists(&self, path: &str) -> usize {
            self.lists.lock().unwrap().get(path).copied().unwrap_or(0)
        }
    }
    struct Forever(Arc<AtomicUsize>, u64);
    impl SizeFeed for Forever {
        fn next(&mut self) -> SizeEvent {
            std::thread::sleep(Duration::from_millis(20));
            self.1 += 1;
            SizeEvent::Size("A".into(), DirSize { bytes: self.1, files: 1, done: false, partial: false })
        }
    }
    impl Drop for Forever {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl Source for Walking {
        fn list(&self, _path: &str) -> anyhow::Result<Dir> {
            let e = |name: &str, is_dir| Entry { name: name.into(), is_dir, size: 5, mtime_ns: 0 };
            Ok(Dir { entries: vec![e("A", true), e("B", true), e("f", false)], total: 3 })
        }
        fn label(&self) -> String {
            "walking".into()
        }
        fn list_sized(&self, path: &str) -> anyhow::Result<Listed> {
            *self.lists.lock().unwrap().entry(path.to_string()).or_default() += 1;
            Ok(Listed { dir: self.list(path)?, sizes: Some(Box::new(Forever(self.stopped.clone(), 0))) })
        }
    }

    fn walking_app(ctx: &egui::Context, local: Arc<Walking>, share: Arc<Walking>) -> App {
        let root = RootSpec { label: "X".into(), path: "X".into(), icon: NodeIcon::Drive, style: PathStyle::Windows };
        let parts = Parts {
            cfg: Config::default(),
            config_path: PathBuf::from("tailpipe.toml"),
            local,
            roots: vec![root],
            remote: Arc::new(move |_: &Peer, _: &Config| share.clone() as Arc<dyn Source>),
            fetch_devices: false,
            mode: Mode::Portable,
            service: || SvcState::Missing,
        };
        App::with_parts(ctx, parts)
    }

    /// Poll `app` (as frames do) until `done`, for up to 5 s.
    fn poll_until(app: &mut App, mut done: impl FnMut(&mut App) -> bool) -> bool {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            app.poll();
            if done(app) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn connecting_walks_the_share_once_for_every_view() {
        let ctx = egui::Context::default();
        let share = Arc::new(Walking::default());
        let mut app = walking_app(&ctx, Arc::default(), share.clone());
        app.select_device("100.64.0.9");
        let listed = poll_until(&mut app, |a| {
            let r = a.remote.as_ref().unwrap();
            let loaded = |t: &TreeModel| t.node(t.roots()[0]).load == Load::Loaded;
            loaded(&r.tree) && loaded(&r.folders) && r.table.load == Load::Loaded
        });
        assert!(listed, "the tree, the folder pane and the table all have the share");
        assert_eq!(share.lists(""), 1, "one listing and one walk of the share");
        let r = app.remote.as_ref().unwrap();
        let a = r.tree.find("A").unwrap();
        assert!(matches!(r.tree.shown_size(a), Some(Shown::Dir(_)) | Some(Shown::Pending)));
    }

    #[test]
    fn collapsing_a_folder_stops_its_walk_and_opening_it_walks_again() {
        let ctx = egui::Context::default();
        let local = Arc::new(Walking::default());
        let mut app = walking_app(&ctx, local.clone(), Arc::default());
        app.open_local_nowait("X");
        let a_sized = |app: &mut App| {
            let t = app.local_tree();
            t.find(r"X\A").is_some_and(|a| matches!(t.shown_size(a), Some(Shown::Dir(_))))
        };
        assert!(poll_until(&mut app, a_sized), "X's folders are walked");
        app.open_local_nowait(r"X\A");
        assert!(poll_until(&mut app, |a| a.local_tree().find(r"X\A\A").is_some()), "X\\A is listed");
        let root = app.local_tree().roots()[0];
        assert_eq!(app.local_tree().toggle(root), None);
        assert!(poll_until(&mut app, |_| local.stopped.load(Ordering::SeqCst) == 2), "both walks stop");
        app.open_local_nowait("X");
        assert!(poll_until(&mut app, |_| local.lists(r"X\A") == 2), "the open folder below is walked again");
        assert_eq!(local.lists("X"), 2);
    }

    fn np(path: &str, is_dir: bool) -> NodePath {
        NodePath { path: path.into(), name: path.rsplit(['\\', '/']).next().unwrap_or("").into(), is_dir }
    }

    fn local_np(path: &str, is_dir: bool) -> NodePath {
        let root = if cfg!(windows) { r"C:\" } else { "/" };
        let path = Path::new(root).join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
        np(path.to_str().unwrap(), is_dir)
    }

    #[test]
    fn push_and_pull_plan_one_job_per_item_and_skip_roots() {
        let peer = Peer { host: "100.64.0.2".into(), label: "HOME-NAS".into() };
        let items =
            [local_np("Users/me/Desktop/backup", true), local_np("Users/me/메모.txt", false), local_np("", true)];
        let jobs = plan_jobs(Direction::Push, &items, "backup/2026", &peer);
        assert_eq!(jobs.len(), 2, "the drive root is not sent");
        assert_eq!(jobs[0].dir, Direction::Push);
        assert_eq!(jobs[0].local, PathBuf::from(&items[0].path));
        assert_eq!(jobs[1].local, PathBuf::from(&items[1].path));
        assert!(jobs.iter().all(|j| j.remote == "backup/2026" && j.host == "100.64.0.2" && j.host_label == "HOME-NAS"));

        let pulls = plan_jobs(Direction::Pull, &[np("", true), np("backup/2026/사진", true)], r"D:\받은 파일", &peer);
        assert_eq!(pulls.len(), 1, "the share root is not fetched");
        assert_eq!(pulls[0].dir, Direction::Pull);
        assert_eq!(pulls[0].remote, "backup/2026/사진");
        assert_eq!(pulls[0].local, PathBuf::from(r"D:\받은 파일"));
    }

    /// G-M7: a folder and items inside it chosen together (shift-select in an open tree) are one job.
    #[test]
    fn plan_drops_items_whose_folder_is_also_chosen() {
        let peer = Peer { host: "100.64.0.2".into(), label: "HOME-NAS".into() };
        let items = [
            local_np("d/backup", true),
            local_np("d/backup/2026", true),
            local_np("d/backup/2026/a.txt", false),
            local_np("d/backup-old", true),
            local_np("d/backup.txt", false),
        ];
        let jobs = plan_jobs(Direction::Push, &items, "", &peer);
        let local: Vec<PathBuf> = jobs.iter().map(|j| j.local.clone()).collect();
        assert_eq!(local, [0, 3, 4].map(|i| PathBuf::from(&items[i].path)));

        let items = [np("a", true), np("a/b", true), np("a/b/c.txt", false), np("ab", true), np("x/a", true)];
        let jobs = plan_jobs(Direction::Pull, &items, r"D:\in", &peer);
        let remote: Vec<&str> = jobs.iter().map(|j| j.remote.as_str()).collect();
        assert_eq!(remote, ["a", "ab", "x/a"]);
        // The share root does not swallow everything below it.
        let jobs = plan_jobs(Direction::Pull, &[np("", true), np("a", true)], r"D:\in", &peer);
        assert_eq!(jobs.len(), 1);
    }

    #[test]
    fn plan_with_many_items_drops_the_ones_inside_chosen_folders() {
        let peer = Peer { host: "100.64.0.2".into(), label: "HOME-NAS".into() };
        let mut items: Vec<NodePath> = (0..2000).map(|i| local_np(&format!("d/f{i}"), true)).collect();
        items.extend((0..20_000).map(|i| local_np(&format!("d/f{}/sub/{i}.txt", i % 2000), false)));
        items.extend((0..1000).map(|i| local_np(&format!("e/{i}.txt"), false)));
        let start = Instant::now();
        let jobs = plan_jobs(Direction::Push, &items, "", &peer);
        assert_eq!(jobs.len(), 3000, "the folders and the files outside them");
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());

        let mut items: Vec<NodePath> = (0..2000).map(|i| np(&format!("d/f{i}"), true)).collect();
        items.extend((0..20_000).map(|i| np(&format!("d/f{}/sub/{i}.txt", i % 2000), false)));
        items.extend((0..1000).map(|i| np(&format!("d/f{i}x/a.txt"), false)));
        let jobs = plan_jobs(Direction::Pull, &items, r"D:\in", &peer);
        assert_eq!(jobs.len(), 3000);
    }

    #[derive(Default)]
    struct Mem(HashMap<String, String>);

    impl eframe::Storage for Mem {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.into(), value);
        }
        fn remove_string(&mut self, key: &str) {
            self.0.remove(key);
        }
        fn flush(&mut self) {}
    }

    #[test]
    fn the_device_saved_under_the_old_key_is_read() {
        let mut s = Mem::default();
        assert_eq!(legacy_device(&s), None);
        eframe::set_value(&mut s, KEY_DEVICE_OLD, &"HOME-NAS".to_string());
        assert_eq!(legacy_device(&s).as_deref(), Some("HOME-NAS"));
        eframe::set_value(&mut s, KEY_DEVICE_OLD, &Some("n-123".to_string()));
        assert_eq!(legacy_device(&s).as_deref(), Some("n-123"));
        eframe::set_value(&mut s, KEY_DEVICE_OLD, &None::<String>);
        assert_eq!(legacy_device(&s), None);
    }

    #[test]
    fn an_old_device_is_kept_until_it_is_resolved_then_saved_under_the_new_key() {
        let ctx = egui::Context::default();
        let mut app = App::with_source(&ctx, Arc::new(LocalSource), Vec::new());
        let mut s = Mem::default();
        eframe::set_value(&mut s, KEY_DEVICE_OLD, &"HOME-NAS".to_string());
        app.restore(&s);
        assert_eq!(app.devices.legacy.as_deref(), Some("HOME-NAS"));
        eframe::App::save(&mut app, &mut s);
        assert!(
            eframe::Storage::get_string(&s, KEY_DEVICE).is_none(),
            "not saved as 'no device' before the list arrives"
        );

        let dev = crate::devices::Device {
            id: "n-1".into(),
            name: "HOME-NAS".into(),
            dns_name: "home-nas.t.ts.net".into(),
            ip: Some("100.64.0.2".parse().unwrap()),
            os: "windows".into(),
            online: true,
            is_self: false,
        };
        app.devices.apply(super::super::devices_panel::Update::List(Ok(vec![dev])));
        eframe::App::save(&mut app, &mut s);
        let saved = eframe::get_value::<Option<Choice>>(&s, KEY_DEVICE).flatten();
        assert_eq!(saved, Some(Choice::Device { id: "n-1".into(), name: "HOME-NAS".into() }));
        let mut again = App::with_source(&ctx, Arc::new(LocalSource), Vec::new());
        again.restore(&s);
        assert!(again.devices.legacy.is_none() && again.devices.selected == saved);
    }

    #[test]
    fn a_config_that_cannot_be_read_says_why_in_korean() {
        let d = std::env::temp_dir().join(format!("tailpipe-app-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("tailpipe.toml");
        std::fs::write(&p, "psk = [broken").unwrap();
        let (cfg, err) = load_config(&p);
        assert!(cfg.psk.is_empty());
        let err = err.expect("an error to show");
        assert!(err.starts_with("설정 파일을 읽지 못했습니다") && err.contains(&p.display().to_string()), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
