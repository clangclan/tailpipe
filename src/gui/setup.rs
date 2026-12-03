//! What the window opens with (the setup screen, an update offer, or the main window) and
//! the setup screen itself.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crossbeam_channel::{Receiver, TryRecvError, bounded};
use eframe::egui::{self, Align, Align2, Color32, FontId, Id, Layout, RichText, Sense, Stroke, Ui, vec2};
use egui_phosphor::regular as icon;

use super::paint;
use super::settings::{FolderPicker, ShareForm, key_input, run_admin, share_fields, write_temp};
use super::theme::{self, Palette};
use crate::config::{Config, FILE_NAME, TransferConfig, generate_psk, program_data_path, write_atomic};
use crate::install::{Installed, Layout as InstallLayout, Plan, Share, render_config, version_newer};

/// Width of the setup card.
const CARD_W: f32 = 560.0;

/// What the setup screen leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// Open the main window with this config.
    Main(PathBuf),
    /// Close the window: the installed copy was started.
    Close,
}

enum Stage {
    Form,
    /// The elevated installer runs; its notes or error come back here.
    Working(Receiver<Result<Vec<String>, String>>),
    /// Installed; these notes are shown before the installed copy is opened.
    Done(Vec<String>),
}

/// The first-start screen: install (or update), or run without installing.
pub struct SetupScreen {
    pub form: SetupForm,
    /// Offer to update this installed copy instead, with the plan for it (or why there is none).
    update: Option<(Installed, Result<Plan, String>)>,
    /// This program, run elevated to install.
    exe: PathBuf,
    legacy: Option<PathBuf>,
    /// The kept config of an earlier install that filled the form.
    kept: Option<PathBuf>,
    picker: FolderPicker,
    stage: Stage,
    error: Option<String>,
    /// Height of the card last frame, to centre it.
    card_h: f32,
}

impl SetupScreen {
    pub fn new(prefill: Prefill, update: Option<(Installed, Result<Plan, String>)>, exe: PathBuf) -> SetupScreen {
        SetupScreen {
            form: SetupForm::new(&prefill),
            update,
            exe,
            legacy: prefill.legacy,
            kept: prefill.kept,
            picker: FolderPicker::default(),
            stage: Stage::Form,
            error: None,
            card_h: 0.0,
        }
    }

    pub fn show(&mut self, ui: &mut Ui) -> Option<Next> {
        let pal = theme::current(ui.ctx());
        let mut next = self.poll();
        ui.painter().rect_filled(ui.max_rect(), 0.0, pal.panel);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let avail = ui.available_size();
            let w = CARD_W.min(avail.x - 32.0);
            ui.add_space(((avail.y - self.card_h) / 2.0).max(24.0));
            ui.horizontal(|ui| {
                ui.add_space(((avail.x - w) / 2.0).max(0.0));
                let card = egui::Frame::new()
                    .fill(pal.surface)
                    .stroke(Stroke::new(1.0, pal.border))
                    .corner_radius(10)
                    .inner_margin(28)
                    .show(ui, |ui| {
                        // The frame inherits the row's layout; the card itself reads top to bottom.
                        ui.vertical(|ui| {
                            ui.set_width(w - 58.0);
                            ui.spacing_mut().item_spacing.y = 8.0;
                            self.card(ui, &pal)
                        })
                        .inner
                    });
                self.card_h = card.response.rect.height();
                next = next.take().or(card.inner);
            });
            ui.add_space(24.0);
        });
        next
    }

    /// Take the installer's outcome, if it has come.
    fn poll(&mut self) -> Option<Next> {
        let Stage::Working(rx) = &self.stage else { return None };
        let res = match rx.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Ok(r) => r,
            Err(TryRecvError::Disconnected) => Err("설치 작업이 중간에 멈췄습니다.".into()),
        };
        match res {
            Ok(notes) if notes.is_empty() && self.legacy.is_none() => {
                self.stage = Stage::Done(notes);
                self.open_installed()
            }
            Ok(notes) => {
                self.stage = Stage::Done(notes);
                None
            }
            Err(e) => {
                self.stage = Stage::Form;
                self.error = Some(format!("설치하지 못했습니다. {e}"));
                None
            }
        }
    }

    /// Start the installed copy (as this user) and close.
    fn open_installed(&mut self) -> Option<Next> {
        let exe = InstallLayout::system().exe();
        match std::process::Command::new(&exe).spawn() {
            Ok(_) => Some(Next::Close),
            Err(e) => {
                self.error = Some(format!("{}을(를) 열지 못했습니다: {e}", exe.display()));
                None
            }
        }
    }

    /// Run the installer elevated on its own thread.
    fn start(&mut self, ctx: &egui::Context, plan: Plan) {
        let (tx, rx) = bounded(1);
        let (exe, ctx) = (self.exe.clone(), ctx.clone());
        let spawned = std::thread::Builder::new().name("install".into()).spawn(move || {
            let res = (|| {
                let json = serde_json::to_string(&plan).map_err(|e| e.to_string())?;
                let file = write_temp("install", "json", json.as_bytes())?;
                let args: Vec<OsString> = vec!["admin".into(), "install".into(), "--plan".into(), file.clone().into()];
                run_admin(&exe, args, &file)
            })();
            let _ = tx.send(res);
            ctx.request_repaint();
        });
        match spawned {
            Ok(_) => {
                self.stage = Stage::Working(rx);
                self.error = None;
            }
            Err(e) => self.error = Some(format!("설치를 시작하지 못했습니다: {e}")),
        }
    }

    fn card(&mut self, ui: &mut Ui, pal: &Palette) -> Option<Next> {
        match &self.stage {
            Stage::Working(_) => {
                let title = if self.update.is_some() { "Tailpipe 업데이트" } else { "Tailpipe 설치" };
                heading(ui, pal, title, "잠시만 기다려 주세요.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(16.0).color(pal.accent));
                    ui.label(RichText::new("설치하는 중… (관리자 권한 확인 창이 뜹니다)").color(pal.text));
                });
                None
            }
            Stage::Done(notes) => {
                let notes = notes.clone();
                self.done(ui, pal, &notes)
            }
            Stage::Form if self.update.is_some() => self.update_form(ui, pal),
            Stage::Form => self.setup_form(ui, pal),
        }
    }

    fn setup_form(&mut self, ui: &mut Ui, pal: &Palette) -> Option<Next> {
        heading(ui, pal, "Tailpipe 설치", "Tailscale로 이어진 PC끼리 파일을 빠르게 주고받습니다.");
        if let Some(path) = &self.kept {
            ui.add_space(4.0);
            let mut text = format!(
                "이전에 쓰던 설정을 불러왔습니다({}). 공유는 꺼 둔 상태이니, 이 PC의 폴더를 계속 공유하려면 켜세요.",
                path.display()
            );
            if self.legacy.is_some() {
                text += " 예전 tsft 서비스는 설치할 때 지웁니다.";
            }
            paint::notice(ui, pal, icon::INFO, pal.accent, &text);
        } else if let Some(dir) = &self.legacy {
            ui.add_space(4.0);
            let text = format!(
                "예전 TSFT 설정에서 연결 키와 공유 폴더를 가져왔습니다. 설치하면 예전 tsft 서비스는 지우고, 예전 파일은 그대로 둡니다: {}",
                dir.display()
            );
            paint::notice(ui, pal, icon::INFO, pal.accent, &text);
        }
        ui.add_space(6.0);
        paint::rule(ui, pal);

        let f = &mut self.form;
        paint::section(ui, pal, "연결 키");
        if paint::radio(ui, pal, f.key_mode == KeyMode::New, "새로 만들기").clicked() {
            f.key_mode = KeyMode::New;
        }
        if f.key_mode == KeyMode::New {
            indented(ui, |ui| {
                paint::help(ui, pal, "이 PC가 처음이라면 고르세요. 설치한 뒤 설정에서 키를 복사해 다른 PC에 넣습니다.")
            });
        }
        if paint::radio(ui, pal, f.key_mode == KeyMode::Paste, "다른 PC의 키 붙여넣기").clicked() {
            f.key_mode = KeyMode::Paste;
        }
        if f.key_mode == KeyMode::Paste {
            indented(ui, |ui| {
                key_input(ui, pal, Id::new("setup-key"), &mut f.pasted, &mut f.show_key);
            });
        }
        paint::help(ui, pal, "같은 키를 쓰는 PC끼리만 파일을 주고받을 수 있습니다.");
        ui.add_space(6.0);
        paint::rule(ui, pal);

        paint::checkbox(ui, pal, &mut f.share.on, "이 PC의 폴더를 다른 PC와 공유");
        if f.share.on {
            let picker = &mut self.picker;
            indented(ui, |ui| {
                share_fields(ui, pal, Id::new("setup-share-root"), &mut f.share, picker);
                paint::help(
                    ui,
                    pal,
                    "다른 PC가 이 폴더로 보내거나 이 폴더에서 받을 수 있습니다. 공유는 설치해야 켜집니다.",
                );
            });
        }
        paint::checkbox(ui, pal, &mut f.desktop, "바탕 화면 바로 가기");
        ui.add_space(6.0);
        paint::rule(ui, pal);

        if let Some(e) = &self.error {
            paint::notice(ui, pal, icon::WARNING_CIRCLE, pal.danger, e);
        }
        let plan = self.form.plan();
        let portable = self.form.portable_plan();
        let (mut install, mut run) = (false, false);
        egui::Sides::new().height(36.0).show(
            ui,
            |ui| {
                if let Err(why) = &plan {
                    ui.label(RichText::new(*why).size(12.5).color(pal.muted));
                }
            },
            |ui| {
                let b = paint::primary("설치", pal).min_size(vec2(96.0, 34.0));
                install = ui.add_enabled(plan.is_ok(), b).clicked();
                let b = egui::Button::new("설치하지 않고 실행").min_size(vec2(0.0, 34.0));
                let tip = "설치하지 않고 이 파일 옆에 설정 파일(tailpipe.toml)을 두고 실행합니다. 보내기와 받기만 할 수 있습니다.";
                run = ui.add_enabled(portable.is_ok(), b).on_hover_text(tip).clicked();
            },
        );
        if install && let Ok(plan) = plan {
            self.start(ui.ctx(), plan);
        }
        if run && let Ok(plan) = portable {
            let path = self.exe.parent().map(Path::to_path_buf).unwrap_or_default().join(FILE_NAME);
            match render_config(&plan).and_then(|text| write_atomic(&path, text.as_bytes())) {
                Ok(()) => return Some(Next::Main(path)),
                Err(e) => self.error = Some(format!("{}에 설정 파일을 만들지 못했습니다: {e:#}", path.display())),
            }
        }
        None
    }

    fn update_form(&mut self, ui: &mut Ui, pal: &Palette) -> Option<Next> {
        let (installed, plan) = self.update.clone()?;
        let sub = format!("설치된 버전 {} → 새 버전 {}", installed.version, env!("CARGO_PKG_VERSION"));
        heading(ui, pal, "Tailpipe 업데이트", &sub);
        ui.add_space(6.0);
        match &plan {
            Ok(_) => paint::help(ui, pal, "설정과 공유 폴더는 그대로 둡니다. 관리자 권한 확인 창이 한 번 뜹니다."),
            Err(e) => paint::notice(ui, pal, icon::WARNING_CIRCLE, pal.danger, e),
        }
        if let Some(e) = &self.error {
            paint::notice(ui, pal, icon::WARNING_CIRCLE, pal.danger, e);
        }
        ui.add_space(6.0);
        let (mut update, mut open) = (false, false);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if plan.is_ok() {
                update = ui.add(paint::primary("업데이트", pal).min_size(vec2(96.0, 34.0))).clicked();
            }
            open = ui.add(egui::Button::new("설치된 버전 열기").min_size(vec2(0.0, 34.0))).clicked();
        });
        if update && let Ok(plan) = plan {
            self.start(ui.ctx(), plan);
        }
        if open {
            return match std::process::Command::new(&installed.exe).spawn() {
                Ok(_) => Some(Next::Close),
                Err(e) => {
                    self.error = Some(format!("{}을(를) 열지 못했습니다: {e}", installed.exe.display()));
                    None
                }
            };
        }
        None
    }

    fn done(&mut self, ui: &mut Ui, pal: &Palette, notes: &[String]) -> Option<Next> {
        let title = if self.update.is_some() { "업데이트했습니다" } else { "설치했습니다" };
        heading(ui, pal, title, "시작 메뉴에서도 Tailpipe를 열 수 있습니다.");
        ui.add_space(6.0);
        for n in notes {
            paint::notice(ui, pal, icon::INFO, pal.accent, n);
        }
        if let Some(dir) = &self.legacy {
            let text = format!("예전 TSFT 파일은 그대로 두었습니다: {}", dir.display());
            paint::notice(ui, pal, icon::INFO, pal.accent, &text);
        }
        if let Some(e) = &self.error {
            paint::notice(ui, pal, icon::WARNING_CIRCLE, pal.danger, e);
        }
        ui.add_space(6.0);
        let mut open = false;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            open = ui.add(paint::primary("Tailpipe 열기", pal).min_size(vec2(120.0, 34.0))).clicked();
        });
        if open { self.open_installed() } else { None }
    }
}

/// The installed copy's own answers (its config at `config`), so an update changes nothing but
/// the program. Whether the service stays is decided by the elevated installer from the machine.
/// An installed config that cannot be read is an error: updating then could lose settings.
pub fn update_plan(config: &Path, desktop_lnk: &Path) -> Result<Plan, String> {
    let cfg = Config::load(config)
        .map_err(|e| format!("설치된 설정 파일을 읽지 못해 업데이트할 수 없습니다. 설정 파일을 고치거나 Tailpipe를 제거한 뒤 다시 설치하세요. ({e:#})"))?;
    let share = ShareForm {
        on: true,
        root: cfg.server.root.clone(),
        allow_push: cfg.server.allow_push,
        allow_pull: cfg.server.allow_pull,
    }
    .to_share();
    Ok(Plan {
        psk: cfg.psk.trim().to_string(),
        share,
        desktop_shortcut: desktop_lnk.exists(),
        update: true,
        transfer: Some(cfg.transfer),
    })
}

/// The app tile, a title and a line under it.
fn heading(ui: &mut Ui, pal: &Palette, title: &str, sub: &str) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(46.0, 46.0), Sense::hover());
        ui.painter().rect_filled(r, 11.0, pal.accent_fill);
        let glyph = icon::ARROWS_LEFT_RIGHT;
        ui.painter().text(r.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(25.0), Color32::WHITE);
        ui.add_space(6.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).size(20.0).strong().color(pal.text));
            ui.label(RichText::new(sub).size(13.0).color(pal.muted));
        });
    });
}

/// `add` shifted right, under a radio button's or checkbox's label.
fn indented<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.horizontal(|ui| {
        ui.add_space(26.0);
        ui.vertical(add).inner
    })
    .inner
}

/// How this start goes.
#[derive(Debug)]
pub enum Startup {
    /// Not installed and no config next to this exe: ask how to set up.
    Setup { prefill: Prefill },
    /// A config next to this exe: run without installing, with that file.
    Portable(PathBuf),
    /// A normal run with this config.
    Installed(PathBuf),
    /// An older copy is installed: offer to update it with `plan` (or say why it cannot be).
    OfferUpdate { installed: Installed, plan: Result<Plan, String> },
    /// The same or a newer copy is installed: start it and quit.
    LaunchInstalled(PathBuf),
}

/// Setup answers carried over from a kept Tailpipe config or an old `tsft` service.
#[derive(Debug, Clone, Default)]
pub struct Prefill {
    pub psk: Option<String>,
    pub share: Option<Share>,
    pub transfer: Option<TransferConfig>,
    /// Folder of the old config, to tell where the old files are.
    pub legacy: Option<PathBuf>,
    /// The Tailpipe config kept by an earlier uninstall that these answers come from.
    pub kept: Option<PathBuf>,
}

impl Prefill {
    /// The key, shared folder and transfer settings of `cfg`.
    fn from_config(cfg: Config) -> Prefill {
        let root = cfg.server.root.trim();
        let share = (!root.is_empty()).then(|| Share {
            root: root.to_string(),
            allow_push: cfg.server.allow_push,
            allow_pull: cfg.server.allow_pull,
        });
        Prefill {
            psk: Some(cfg.psk.trim().to_string()).filter(|k| psk_valid(k)),
            share,
            transfer: Some(cfg.transfer),
            legacy: None,
            kept: None,
        }
    }

    /// From the old service's config at `path`.
    pub fn from_legacy(path: &Path, cfg: Config) -> Prefill {
        Prefill { legacy: path.parent().map(Path::to_path_buf), ..Prefill::from_config(cfg) }
    }

    /// From the config at `path` that an uninstall kept; it wins over `self` (a legacy prefill),
    /// whose old-files folder is still mentioned.
    pub fn with_kept(self, path: &Path, cfg: Config) -> Prefill {
        Prefill { legacy: self.legacy, kept: Some(path.to_path_buf()), ..Prefill::from_config(cfg) }
    }
}

/// Decide how this start goes. `Setup` comes back with an empty prefill; the caller fills it.
pub fn decide_startup(
    exe: &Path,
    cli_config: Option<&Path>,
    beside_exe_config_exists: bool,
    installed: Option<&Installed>,
    my_version: &str,
) -> Startup {
    if let Some(p) = cli_config {
        return Startup::Installed(p.to_path_buf());
    }
    if beside_exe_config_exists {
        let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
        return Startup::Portable(dir.join(FILE_NAME));
    }
    let Some(i) = installed else {
        return Startup::Setup { prefill: Prefill::default() };
    };
    if same_path(exe, &i.exe) {
        Startup::Installed(program_data_path())
    } else if version_newer(my_version, &i.version) {
        let plan = update_plan(&program_data_path(), &InstallLayout::system().desktop_lnk);
        Startup::OfferUpdate { installed: i.clone(), plan }
    } else {
        Startup::LaunchInstalled(i.exe.clone())
    }
}

/// The same file: by canonical path, or (when either does not exist) by path, ignoring case.
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase(),
    }
}

pub const BAD_KEY: &str = "연결 키는 32자리 이상, 짝수 자리의 16진수입니다.";
pub const NO_FOLDER: &str = "공유할 폴더를 고르세요.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMode {
    /// This is the first PC: make a key.
    New,
    /// Use the key of another PC.
    Paste,
}

/// The setup screen's answers.
pub struct SetupForm {
    pub key_mode: KeyMode,
    /// Made once, used with [`KeyMode::New`].
    pub new_key: String,
    pub pasted: String,
    pub show_key: bool,
    pub share: ShareForm,
    pub desktop: bool,
    pub transfer: Option<TransferConfig>,
}

impl SetupForm {
    pub fn new(prefill: &Prefill) -> SetupForm {
        // A kept config keeps its folder even after sharing was turned off in Settings, so the
        // folder is filled in but sharing starts off. An old tsft service really was sharing.
        let on = prefill.kept.is_none();
        let share = match &prefill.share {
            Some(s) => ShareForm { on, root: s.root.clone(), allow_push: s.allow_push, allow_pull: s.allow_pull },
            None => ShareForm { on: false, root: String::new(), allow_push: true, allow_pull: true },
        };
        SetupForm {
            key_mode: if prefill.psk.is_some() { KeyMode::Paste } else { KeyMode::New },
            new_key: generate_psk(),
            pasted: prefill.psk.clone().unwrap_or_default(),
            show_key: false,
            share,
            desktop: true,
            transfer: prefill.transfer.clone(),
        }
    }

    /// The key the plan uses, trimmed.
    pub fn key(&self) -> &str {
        match self.key_mode {
            KeyMode::New => &self.new_key,
            KeyMode::Paste => self.pasted.trim(),
        }
    }

    /// The install plan, or what is still missing.
    pub fn plan(&self) -> Result<Plan, &'static str> {
        let mut plan = self.portable_plan()?;
        if self.share.on {
            plan.share = Some(self.share.to_share().ok_or(NO_FOLDER)?);
        }
        Ok(plan)
    }

    /// The plan for running without installing: sharing needs the service, so never.
    pub fn portable_plan(&self) -> Result<Plan, &'static str> {
        if !psk_valid(self.key()) {
            return Err(BAD_KEY);
        }
        Ok(Plan {
            psk: self.key().to_string(),
            share: None,
            desktop_shortcut: self.desktop,
            update: false,
            transfer: self.transfer.clone(),
        })
    }
}

/// A connection key: whatever the config accepts (hex, at least 16 bytes; `keygen` makes 32).
pub fn psk_valid(s: &str) -> bool {
    crate::config::psk_valid(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\Users\me\Downloads\tailpipe.exe";

    fn installed(version: &str) -> Installed {
        Installed { exe: PathBuf::from(r"C:\Program Files\Tailpipe\tailpipe.exe"), version: version.into() }
    }

    #[test]
    fn a_config_on_the_command_line_wins() {
        let cli = Path::new(r"D:\test\my.toml");
        let i = installed("0.0.1");
        match decide_startup(Path::new(EXE), Some(cli), true, Some(&i), "0.1.0") {
            Startup::Installed(p) => assert_eq!(p, cli),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_config_beside_the_exe_runs_portable() {
        let i = installed("0.1.0");
        match decide_startup(Path::new(EXE), None, true, Some(&i), "0.1.0") {
            Startup::Portable(p) => assert_eq!(p, Path::new(r"C:\Users\me\Downloads").join(FILE_NAME)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_installed_exe_runs_with_the_installed_config() {
        let i = installed("0.1.0");
        let exe = PathBuf::from(r"c:\program files\tailpipe\TAILPIPE.EXE");
        match decide_startup(&exe, None, false, Some(&i), "0.1.0") {
            Startup::Installed(p) => assert_eq!(p, program_data_path()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_newer_exe_offers_to_update_the_installed_one() {
        let i = installed("0.1.0");
        match decide_startup(Path::new(EXE), None, false, Some(&i), "0.2.0") {
            Startup::OfferUpdate { installed, .. } => assert_eq!(installed, i),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_same_or_an_older_exe_starts_the_installed_one() {
        for mine in ["0.1.0", "0.0.9"] {
            let i = installed("0.1.0");
            match decide_startup(Path::new(EXE), None, false, Some(&i), mine) {
                Startup::LaunchInstalled(p) => assert_eq!(p, i.exe),
                other => panic!("{mine}: {other:?}"),
            }
        }
    }

    #[test]
    fn nothing_installed_and_no_config_opens_setup() {
        match decide_startup(Path::new(EXE), None, false, None, "0.1.0") {
            Startup::Setup { prefill } => {
                assert!(prefill.psk.is_none() && prefill.share.is_none() && prefill.legacy.is_none())
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn psk_field_validates_hex() {
        let good = "0123456789abcdef".repeat(4);
        assert!(psk_valid(&good));
        assert!(psk_valid(&good.to_uppercase()));
        assert!(psk_valid(&format!("  {good}\n")), "surrounding blanks from a paste are fine");
        assert!(psk_valid(&good[..32]) && psk_valid(&good.repeat(2)), "the config takes 32 and 128 too");
        assert!(!psk_valid(&good[..63]));
        assert!(!psk_valid(&good[..30]));
        assert!(!psk_valid(&format!("{good}0")));
        assert!(!psk_valid(&format!("{}g", &good[..63])));
        assert!(!psk_valid(""));
    }

    #[test]
    fn a_kept_config_wins_over_a_legacy_one() {
        let mut old = Config { psk: "ab".repeat(32), ..Default::default() };
        old.server.root = r"D:\OLD".into();
        let mut kept = Config { psk: "cd".repeat(16), ..Default::default() };
        kept.server.root = r"D:\공유".into();
        kept.server.allow_push = false;
        kept.transfer.zstd_level = 5;
        let p = Prefill::from_legacy(Path::new(r"C:\tsft\tsft.toml"), old)
            .with_kept(Path::new(r"C:\ProgramData\Tailpipe\tailpipe.toml"), kept.clone());
        assert_eq!(p.psk.as_deref(), Some(kept.psk.as_str()), "a 32-character key is a key");
        let s = p.share.clone().unwrap();
        assert_eq!((s.root.as_str(), s.allow_push, s.allow_pull), (r"D:\공유", false, true));
        assert_eq!(p.transfer.as_ref().map(|t| t.zstd_level), Some(5));
        assert_eq!(p.legacy.as_deref(), Some(Path::new(r"C:\tsft")));
        assert!(p.kept.is_some());
        let f = SetupForm::new(&p);
        let plan = f.plan().unwrap();
        assert_eq!(plan.psk, kept.psk);
        assert_eq!(plan.transfer.map(|t| t.zstd_level), Some(5));
    }

    #[test]
    fn a_kept_config_fills_the_folder_but_leaves_sharing_off() {
        let mut kept = Config { psk: "cd".repeat(32), ..Default::default() };
        kept.server.root = r"D:\공유".into();
        kept.server.allow_pull = false;
        let p = Prefill::default().with_kept(Path::new(r"C:\ProgramData\Tailpipe\tailpipe.toml"), kept);
        let mut f = SetupForm::new(&p);
        assert!(!f.share.on, "sharing may have been off when the settings were kept");
        assert!(f.share.root == r"D:\공유" && f.share.allow_push && !f.share.allow_pull);
        assert!(f.plan().unwrap().share.is_none(), "no firewall rule or service share unless turned on");
        f.share.on = true;
        assert_eq!(f.plan().unwrap().share.map(|s| s.root), Some(r"D:\공유".to_string()));
    }

    #[test]
    fn update_plan_needs_the_installed_config() {
        let dir = std::env::temp_dir().join(format!("tailpipe-update-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (cfg_path, lnk) = (dir.join("tailpipe.toml"), dir.join("Tailpipe.lnk"));
        let e = update_plan(&cfg_path, &lnk).unwrap_err();
        assert!(e.contains("업데이트할 수 없습니다"), "{e}");
        std::fs::write(&cfg_path, "psk = 1").unwrap();
        assert!(update_plan(&cfg_path, &lnk).is_err());
        let mut cfg = Config { psk: "ef".repeat(32), ..Default::default() };
        cfg.server.root = r"D:\NAS".into();
        std::fs::write(&cfg_path, toml::to_string(&cfg).unwrap()).unwrap();
        std::fs::write(&lnk, b"lnk").unwrap();
        let p = update_plan(&cfg_path, &lnk).unwrap();
        assert!(p.update && p.desktop_shortcut && p.psk == cfg.psk);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_config_fills_key_share_and_transfer() {
        let mut cfg = Config { psk: "ab".repeat(32), ..Default::default() };
        cfg.server.root = r"D:\NAS".into();
        cfg.server.allow_pull = false;
        cfg.transfer.data_streams = 6;
        let p = Prefill::from_legacy(Path::new(r"C:\tsft\tsft.toml"), cfg.clone());
        assert_eq!(p.psk.as_deref(), Some(cfg.psk.as_str()));
        let s = p.share.expect("a root means sharing");
        assert_eq!((s.root.as_str(), s.allow_push, s.allow_pull), (r"D:\NAS", true, false));
        assert_eq!(p.transfer.map(|t| t.data_streams), Some(6));
        assert_eq!(p.legacy.as_deref(), Some(Path::new(r"C:\tsft")));

        cfg.server.root = " ".into();
        assert!(Prefill::from_legacy(Path::new(r"C:\tsft\tsft.toml"), cfg).share.is_none());
    }

    fn hex(c: &str) -> String {
        c.repeat(64)
    }

    #[test]
    fn setup_plan_uses_the_new_key_or_the_pasted_one() {
        let mut f = SetupForm::new(&Prefill::default());
        assert_eq!(f.key_mode, KeyMode::New);
        let p = f.plan().unwrap();
        assert!(psk_valid(&p.psk) && p.psk == f.new_key);
        assert!(p.share.is_none() && !p.update && p.desktop_shortcut);

        f.key_mode = KeyMode::Paste;
        f.pasted = "12ab".into();
        assert_eq!(f.plan().unwrap_err(), BAD_KEY);
        f.pasted = format!(" {}\n", hex("a"));
        assert_eq!(f.plan().unwrap().psk, hex("a"));
    }

    #[test]
    fn setup_plan_shares_only_with_a_folder_and_portable_never_shares() {
        let mut f = SetupForm::new(&Prefill::default());
        f.share.on = true;
        assert_eq!(f.plan().unwrap_err(), NO_FOLDER);
        f.share.root = r"D:\공유".into();
        f.share.allow_push = false;
        let s = f.plan().unwrap().share.expect("sharing");
        assert_eq!((s.root.as_str(), s.allow_push, s.allow_pull), (r"D:\공유", false, true));
        assert!(f.portable_plan().unwrap().share.is_none());
    }

    #[test]
    fn a_prefill_pastes_its_key_and_turns_sharing_on() {
        let pre = Prefill {
            psk: Some(hex("b")),
            share: Some(Share { root: r"D:\NAS".into(), allow_push: true, allow_pull: false }),
            transfer: None,
            legacy: Some(PathBuf::from(r"C:\tsft")),
            kept: None,
        };
        let f = SetupForm::new(&pre);

        assert_eq!((f.key_mode, f.pasted.as_str()), (KeyMode::Paste, hex("b").as_str()));
        assert!(f.share.on && f.share.root == r"D:\NAS" && !f.share.allow_pull);
        assert_eq!(f.plan().unwrap().psk, hex("b"));
    }
}
