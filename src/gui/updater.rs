//! The top bar's update button: background checks, then one click downloads, installs (one
//! UAC prompt) and hands over to the new copy (docs/superpowers/specs/2026-12-04-release-updates-design.md).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui;

use crate::update::{Manifest, Source};

/// The first check, after start.
const FIRST_CHECK: Duration = Duration::from_secs(5);
/// Then one check every so often.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);

/// Shown (and refused) while a transfer runs.
pub const WAIT_FOR_TRANSFERS: &str = "전송이 끝나면 업데이트할 수 있습니다.";

/// Where the update stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Idle,
    Available(Manifest),
    Downloading {
        version: String,
        done: u64,
        total: u64,
    },
    Installing(String),
    /// This version is installed; the window restarts into it once no transfer runs.
    Restart(String),
}

/// What the background threads report.
#[derive(Debug)]
pub enum Event {
    /// A check found this newer release.
    Found(Manifest),
    Progress {
        done: u64,
        total: u64,
    },
    /// Everything is in `dir`; `exe` is the new `tailpipe.exe`.
    Downloaded {
        exe: PathBuf,
        dir: PathBuf,
    },
    /// The download or the install ended; `Err` carries why, for the user.
    Finished(Result<(), String>),
}

/// What the window has to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The new copy is installed: start it and close.
    Installed,
    /// Show this notice; the button is back.
    Failed(String),
}

/// How the button looks; `None` from [`Updater::button`] draws nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ButtonView {
    pub label: String,
    pub enabled: bool,
    /// Accent-filled.
    pub accent: bool,
    pub hover: Option<String>,
}

pub struct Updater {
    state: State,
    /// The release being fetched or installed, to offer again if that fails.
    pending: Option<Manifest>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    /// Stops a download (the window is closing).
    cancel: Arc<AtomicBool>,
}

impl Default for Updater {
    fn default() -> Self {
        Self::new()
    }
}

impl Updater {
    /// Idle, with no thread started.
    pub fn new() -> Updater {
        let (tx, rx) = unbounded();
        Updater { state: State::Idle, pending: None, tx, rx, cancel: Arc::new(AtomicBool::new(false)) }
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// Check GitHub on thread "update-check": [`FIRST_CHECK`] after start, then every
    /// [`CHECK_EVERY`]. A failed check only goes to the log.
    pub fn start_checks(&self, ctx: &egui::Context) {
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        let spawned = std::thread::Builder::new().name("update-check".into()).spawn(move || {
            std::thread::sleep(FIRST_CHECK);
            loop {
                match crate::update::check(&Source::github(), env!("CARGO_PKG_VERSION")) {
                    Ok(Some(m)) => {
                        log::info!("update {} is available", m.version);
                        if tx.send(Event::Found(m)).is_err() {
                            return; // the window is gone
                        }
                        ctx.request_repaint();
                    }
                    Ok(None) => {}
                    Err(e) => log::warn!("update check failed: {e:#}"),
                }
                std::thread::sleep(CHECK_EVERY);
            }
        });
        if let Err(e) = spawned {
            log::warn!("update check thread: {e}");
        }
    }

    /// Offer `m` (a newer find replaces an earlier one). Ignored while an update runs.
    pub fn offer(&mut self, m: Manifest) {
        if matches!(self.state, State::Idle | State::Available(_)) {
            self.state = State::Available(m);
        }
    }

    /// The top bar's button for this state; `busy` is whether a transfer runs.
    pub fn button(&self, busy: bool) -> Option<ButtonView> {
        let plain = |label: String| ButtonView { label, enabled: false, accent: false, hover: None };
        match &self.state {
            State::Idle => None,
            State::Available(m) => Some(ButtonView {
                label: format!("업데이트 {}", m.version),
                enabled: !busy,
                accent: true,
                hover: Some(if busy {
                    WAIT_FOR_TRANSFERS.to_string()
                } else {
                    format!("새 버전 {}을(를) 받아 설치합니다. 관리자 권한 확인 창이 한 번 뜹니다.", m.version)
                }),
            }),
            State::Downloading { done, total, .. } => {
                Some(plain(format!("업데이트 받는 중 {}%", percent(*done, *total))))
            }
            State::Installing(_) => Some(plain("업데이트 설치 중…".into())),
            State::Restart(v) => {
                Some(ButtonView { hover: Some(waiting_to_restart(v)), ..plain("다시 시작 대기 중".into()) })
            }
        }
    }

    /// Move from `Available` to `Downloading` and return what to fetch; `None` (and no change)
    /// when nothing is offered, an update already runs, or a transfer is `busy`.
    pub fn begin(&mut self, busy: bool) -> Option<Manifest> {
        let State::Available(m) = &self.state else { return None };
        if busy {
            return None;
        }
        let m = m.clone();
        let total = m.files.iter().map(|f| f.size).sum();
        self.state = State::Downloading { version: m.version.clone(), done: 0, total };
        self.pending = Some(m.clone());
        Some(m)
    }

    /// Take in one report. `Downloaded` is handled by [`Updater::poll`], which installs.
    pub fn apply(&mut self, ev: Event) -> Option<Outcome> {
        match ev {
            Event::Found(m) => {
                self.offer(m);
                None
            }
            Event::Progress { done: d, total: t } => {
                if let State::Downloading { done, total, .. } = &mut self.state {
                    (*done, *total) = (d, t);
                }
                None
            }
            Event::Downloaded { dir, .. } => {
                // Only `poll` starts an install; here the files are not wanted.
                let _ = std::fs::remove_dir_all(dir);
                None
            }
            Event::Finished(Ok(())) => {
                let version = match &self.state {
                    State::Installing(v) => v.clone(),
                    _ => self.pending.as_ref().map(|m| m.version.clone()).unwrap_or_default(),
                };
                self.pending = None;
                self.state = State::Restart(version);
                Some(Outcome::Installed)
            }
            Event::Finished(Err(msg)) => Some(self.fail(&msg)),
        }
    }

    /// Back to `Available` (the button returns) with the notice to show.
    fn fail(&mut self, msg: &str) -> Outcome {
        self.state = match self.pending.take() {
            Some(m) => State::Available(m),
            None => State::Idle,
        };
        Outcome::Failed(format!("업데이트하지 못했습니다. {msg}"))
    }

    /// The button was clicked: download on thread "update-download" unless a transfer is `busy`.
    pub fn start(&mut self, ctx: &egui::Context, busy: bool) {
        let Some(m) = self.begin(busy) else { return };
        let (tx, ctx, cancel) = (self.tx.clone(), ctx.clone(), self.cancel.clone());
        let spawned = std::thread::Builder::new().name("update-download".into()).spawn(move || {
            let ev = match download(&m, &cancel, &tx, &ctx) {
                Ok((exe, dir)) => Event::Downloaded { exe, dir },
                Err(e) => Event::Finished(Err(e)),
            };
            let _ = tx.send(ev);
            ctx.request_repaint();
        });
        if let Err(e) = spawned {
            let _ = self.tx.send(Event::Finished(Err(e.to_string())));
        }
    }

    /// Take in what the threads reported. A finished download installs now, unless a transfer
    /// started meanwhile (`busy`): installing would cut it off.
    pub fn poll(&mut self, ctx: &egui::Context, busy: bool) -> Option<Outcome> {
        let mut out = None;
        while let Ok(ev) = self.rx.try_recv() {
            let o = match ev {
                Event::Downloaded { dir, .. } if busy => {
                    let _ = std::fs::remove_dir_all(&dir);
                    Some(self.fail(WAIT_FOR_TRANSFERS))
                }
                Event::Downloaded { exe, dir } if matches!(self.state, State::Downloading { .. }) => {
                    self.install(ctx, exe, dir);
                    None
                }
                ev => self.apply(ev),
            };
            out = o.or(out);
        }
        out
    }

    /// Run the new exe's `admin install --plan` elevated on thread "update-install".
    fn install(&mut self, ctx: &egui::Context, exe: PathBuf, dir: PathBuf) {
        let version = self.pending.as_ref().map(|m| m.version.clone()).unwrap_or_default();
        self.state = State::Installing(version);
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        let spawned = std::thread::Builder::new().name("update-install".into()).spawn(move || {
            let res = install(&exe);
            let _ = std::fs::remove_dir_all(&dir);
            let _ = tx.send(Event::Finished(res));
            ctx.request_repaint();
        });
        if let Err(e) = spawned {
            let _ = self.tx.send(Event::Finished(Err(e.to_string())));
        }
    }

    /// The update is installed and no transfer runs (`busy`): start the new copy and close.
    pub fn ready_to_restart(&self, busy: bool) -> bool {
        matches!(self.state, State::Restart(_)) && !busy
    }

    /// What to tell the user right after the install: only that the restart waits for `busy`
    /// transfers.
    pub fn notice_after_install(&self, busy: bool) -> Option<String> {
        match &self.state {
            State::Restart(v) if busy => Some(waiting_to_restart(v)),
            _ => None,
        }
    }

    /// The new copy was started; this window is closing.
    pub fn restarted(&mut self) {
        self.state = State::Idle;
    }

    /// The new copy could not be started (`err`): the notice to show. The button goes away.
    pub fn restart_failed(&mut self, err: &str) -> String {
        let version = match &self.state {
            State::Restart(v) => v.clone(),
            _ => String::new(),
        };
        self.state = State::Idle;
        format!("업데이트 {version}을(를) 설치했지만 새 Tailpipe를 열지 못했습니다. 직접 다시 열어 주세요. ({err})")
    }

    /// Stop a download in progress (the window is closing).
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn waiting_to_restart(version: &str) -> String {
    format!("업데이트 {version}을(를) 설치했습니다. 전송이 끝나면 새 버전으로 다시 시작합니다.")
}

/// Whole percent, rounded down: 100 only when everything is here.
fn percent(done: u64, total: u64) -> u64 {
    (done.min(total) * 100).checked_div(total).unwrap_or(0)
}

/// Fetch `m` into `staging_root()/<version>`; returns the new `tailpipe.exe` and the folder.
/// Progress goes out as whole percents.
fn download(
    m: &Manifest,
    cancel: &AtomicBool,
    tx: &Sender<Event>,
    ctx: &egui::Context,
) -> Result<(PathBuf, PathBuf), String> {
    let root = crate::update::staging_root().ok_or("업데이트를 받을 폴더(%LOCALAPPDATA%)를 찾지 못했습니다.")?;
    let dir = root.join(&m.version);
    let mut last = None;
    let mut progress = |done: u64, total: u64| {
        let p = percent(done, total);
        if last != Some(p) {
            last = Some(p);
            let _ = tx.send(Event::Progress { done, total });
            ctx.request_repaint();
        }
    };
    match crate::update::download(&Source::github(), m, &dir, cancel, &mut progress) {
        Ok(exe) => Ok((exe, dir)),
        Err(e) => {
            log::warn!("update download failed: {e:#}");
            Err(format!("{e:#}"))
        }
    }
}

/// Update the installed copy with `exe` (one UAC prompt), keeping its settings and shortcuts.
fn install(exe: &Path) -> Result<(), String> {
    let layout = crate::install::Layout::system();
    let plan = super::setup::update_plan(&crate::config::program_data_path(), &layout.desktop_lnk)?;
    let json = serde_json::to_string(&plan).map_err(|e| e.to_string())?;
    let file = super::settings::write_temp("install", "json", json.as_bytes())?;
    let args: Vec<OsString> = vec!["admin".into(), "install".into(), "--plan".into(), file.clone().into()];
    let notes = super::settings::run_admin(exe, args, &file)?;
    for n in notes {
        log::info!("update: {n}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::FileEntry;

    fn manifest(version: &str) -> Manifest {
        let file = |name: &str, size| FileEntry { name: name.into(), size, sha256: "ab".repeat(32) };
        Manifest { version: version.into(), files: vec![file("tailpipe.exe", 600), file("tailpipe-cli.exe", 400)] }
    }

    #[test]
    fn offer_makes_button_available() {
        let mut u = Updater::new();
        assert_eq!(u.button(false), None, "nothing to show before an offer");
        u.offer(manifest("0.3.0"));
        assert_eq!(u.state(), &State::Available(manifest("0.3.0")));
        let b = u.button(false).expect("a button");
        assert_eq!(b.label, "업데이트 0.3.0");
        assert!(b.enabled && b.accent);
        assert_eq!(
            b.hover.as_deref(),
            Some("새 버전 0.3.0을(를) 받아 설치합니다. 관리자 권한 확인 창이 한 번 뜹니다.")
        );
        // A newer release found later replaces the offer.
        u.offer(manifest("0.3.1"));
        assert_eq!(u.button(false).unwrap().label, "업데이트 0.3.1");
    }

    #[test]
    fn busy_queue_blocks_start() {
        let mut u = Updater::new();
        u.offer(manifest("0.3.0"));
        let b = u.button(true).expect("a button");
        assert!(!b.enabled);
        assert_eq!(b.hover.as_deref(), Some("전송이 끝나면 업데이트할 수 있습니다."));
        assert_eq!(u.begin(true), None);
        assert_eq!(u.state(), &State::Available(manifest("0.3.0")));
        // Not available: nothing starts either.
        assert_eq!(Updater::new().begin(false), None);
        // Free: it starts, and a second click does nothing.
        assert_eq!(u.begin(false), Some(manifest("0.3.0")));
        assert_eq!(u.state(), &State::Downloading { version: "0.3.0".into(), done: 0, total: 1000 });
        assert_eq!(u.begin(false), None);
        // An offer while downloading does not interrupt it.
        u.offer(manifest("0.3.1"));
        assert!(matches!(u.state(), State::Downloading { .. }));
    }

    #[test]
    fn failure_returns_to_available_with_message() {
        let mut u = Updater::new();
        u.offer(manifest("0.3.0"));
        u.begin(false).unwrap();
        let declined = "관리자 권한 확인을 취소해서 진행하지 않았습니다.";
        let out = u.apply(Event::Finished(Err(declined.into())));
        assert_eq!(out, Some(Outcome::Failed(format!("업데이트하지 못했습니다. {declined}"))));
        assert_eq!(u.state(), &State::Available(manifest("0.3.0")));
        assert!(u.button(false).unwrap().enabled, "the user can click again");
        // A success says so; the restart is the window's to do.
        u.begin(false).unwrap();
        u.state = State::Installing("0.3.0".into());
        assert_eq!(u.apply(Event::Finished(Ok(()))), Some(Outcome::Installed));
    }

    #[test]
    fn installed_update_waits_for_transfers_before_restarting() {
        let mut u = Updater::new();
        u.offer(manifest("0.3.0"));
        u.begin(false).unwrap();
        u.state = State::Installing("0.3.0".into());
        assert_eq!(u.apply(Event::Finished(Ok(()))), Some(Outcome::Installed));
        assert_eq!(u.state(), &State::Restart("0.3.0".into()));
        // A transfer that started during the install keeps the window open.
        assert!(!u.ready_to_restart(true));
        let b = u.button(true).expect("a button");
        assert_eq!(b.label, "다시 시작 대기 중");
        assert!(!b.enabled && !b.accent);
        assert_eq!(
            b.hover.as_deref(),
            Some("업데이트 0.3.0을(를) 설치했습니다. 전송이 끝나면 새 버전으로 다시 시작합니다.")
        );
        assert_eq!(u.notice_after_install(true).as_deref(), b.hover.as_deref());
        assert_eq!(u.notice_after_install(false), None, "nothing to say when it restarts right away");
        // An offer found meanwhile does not undo the install.
        u.offer(manifest("0.3.1"));
        assert_eq!(u.state(), &State::Restart("0.3.0".into()));
        assert!(u.ready_to_restart(false));
        // Once the new copy is started, this window does not start it again.
        u.restarted();
        assert!(!u.ready_to_restart(false));
    }

    #[test]
    fn failed_restart_leaves_no_stuck_button() {
        let mut u = Updater::new();
        u.state = State::Restart("0.3.0".into());
        let msg = u.restart_failed("os error 2");
        assert_eq!(
            msg,
            "업데이트 0.3.0을(를) 설치했지만 새 Tailpipe를 열지 못했습니다. 직접 다시 열어 주세요. (os error 2)"
        );
        assert_eq!(u.state(), &State::Idle);
        assert_eq!(u.button(false), None);
        assert!(!u.ready_to_restart(false));
    }

    #[test]
    fn progress_label_rounds_percent() {
        let mut u = Updater::new();
        u.offer(manifest("0.3.0"));
        u.begin(false).unwrap();
        let label = |u: &Updater| {
            let b = u.button(false).unwrap();
            assert!(!b.enabled && !b.accent && b.hover.is_none());
            b.label
        };
        assert_eq!(label(&u), "업데이트 받는 중 0%");
        assert_eq!(u.apply(Event::Progress { done: 426, total: 1000 }), None);
        assert_eq!(label(&u), "업데이트 받는 중 42%");
        u.apply(Event::Progress { done: 999, total: 1000 });
        assert_eq!(label(&u), "업데이트 받는 중 99%", "100% only when all of it is here");
        u.apply(Event::Progress { done: 1000, total: 1000 });
        assert_eq!(label(&u), "업데이트 받는 중 100%");
        u.apply(Event::Progress { done: 5, total: 0 });
        assert_eq!(label(&u), "업데이트 받는 중 0%");
        u.state = State::Installing("0.3.0".into());
        assert_eq!(label(&u), "업데이트 설치 중…");
    }
}
