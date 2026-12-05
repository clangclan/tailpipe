//! The settings panel, and the form pieces the setup screen shares with it.

#[cfg(windows)]
use std::ffi::OsString;
#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TryRecvError, bounded};
#[cfg(windows)]
use eframe::egui::ViewportCommand;
use eframe::egui::{self, Align, Id, Layout, Margin, Response, RichText, Stroke, Ui, vec2};
use egui_phosphor::regular as icon;

use super::app::App;
use super::devices_panel::Choice;
use super::fmt;
use super::measure::RowState;
use super::paint;
use super::theme::Palette;
use crate::bench::DirResult;
use crate::config::{Config, psk_valid};
#[cfg(windows)]
use crate::install::{AdminResult, result_path};
use crate::tune::{Profile, host_key};

pub(super) const BAD_KEY: &str = "연결 키는 32자리 이상, 짝수 자리의 16진수입니다.";
pub(super) const NO_FOLDER: &str = "공유할 폴더를 고르세요.";

/// State of the Windows service that shares this PC's folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SvcState {
    Running,
    Stopped,
    Missing,
}

/// Ask Windows about the Tailpipe service.
pub fn probe_service() -> SvcState {
    #[cfg(windows)]
    use windows_service::service::ServiceState;
    #[cfg(windows)]
    match crate::service::query(crate::service::SERVICE_NAME) {
        Some(ServiceState::Running) => SvcState::Running,
        Some(_) => SvcState::Stopped,
        None => SvcState::Missing,
    }
    #[cfg(target_os = "macos")]
    SvcState::Missing
}

/// A folder dialog on its own thread (the dialog blocks until it closes).
#[derive(Default)]
pub struct FolderPicker {
    rx: Option<Receiver<Option<PathBuf>>>,
}

impl FolderPicker {
    pub fn open(&mut self, ctx: &egui::Context, title: &'static str, start: &str) {
        if self.rx.is_some() {
            return;
        }
        let (tx, rx) = bounded(1);
        let (ctx, start) = (ctx.clone(), PathBuf::from(start.trim()));
        let spawned = std::thread::Builder::new().name("folder-dialog".into()).spawn(move || {
            let mut d = rfd::FileDialog::new().set_title(title);
            if start.is_dir() {
                d = d.set_directory(&start);
            }
            let _ = tx.send(d.pick_folder());
            ctx.request_repaint();
        });
        if spawned.is_ok() {
            self.rx = Some(rx);
        }
    }

    pub fn busy(&self) -> bool {
        self.rx.is_some()
    }

    /// The folder chosen, once the dialog has closed with one.
    pub fn take(&mut self) -> Option<PathBuf> {
        let got = match self.rx.as_ref()?.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Ok(p) => p,
            Err(TryRecvError::Disconnected) => None,
        };
        self.rx = None;
        got
    }
}

/// The folder to share and what other PCs may do with it.
pub fn share_fields(ui: &mut Ui, pal: &Palette, id: Id, share: &mut ShareForm, picker: &mut FolderPicker) {
    if let Some(p) = picker.take() {
        share.root = p.display().to_string();
    }
    ui.horizontal(|ui| {
        let w = ui.available_width() - 44.0;
        paint::input(ui, pal, id, &mut share.root, "공유할 폴더", w);
        let b = egui::Button::new(RichText::new(icon::FOLDER_OPEN).size(16.0)).min_size(vec2(36.0, 28.0));
        if ui.add_enabled(!picker.busy(), b).on_hover_text("폴더 고르기").clicked() {
            picker.open(ui.ctx(), "공유할 폴더 고르기", &share.root);
        }
    });
    ui.horizontal(|ui| {
        paint::checkbox(ui, pal, &mut share.allow_push, "올리기 허용");
        ui.add_space(14.0);
        paint::checkbox(ui, pal, &mut share.allow_pull, "내려받기 허용");
    });
}

/// A key field, masked unless `show`, with the button that shows it, and the format check.
pub fn key_input(ui: &mut Ui, pal: &Palette, id: Id, text: &mut String, show: &mut bool) -> Response {
    let r = ui
        .horizontal(|ui| {
            let w = ui.available_width() - 34.0;
            let r = paint::input_masked(ui, pal, id, text, "다른 PC의 연결 키를 붙여 넣으세요", w, !*show);
            let (glyph, tip) = if *show { (icon::EYE_SLASH, "키 가리기") } else { (icon::EYE, "키 보기") };
            if ui.add(paint::icon_button(glyph)).on_hover_text(tip).clicked() {
                *show = !*show;
            }
            r
        })
        .inner;
    if !text.trim().is_empty() && !psk_valid(text) {
        ui.label(RichText::new(BAD_KEY).size(12.5).color(pal.danger));
    }
    r
}

/// A new file name for an `admin` command in this user's temp folder, with a random part so
/// that it cannot be guessed ahead.
#[cfg(windows)]
pub fn temp_file(stem: &str, ext: &str) -> PathBuf {
    let tag = hex::encode(crate::auth::random_bytes::<12>());
    std::env::temp_dir().join(format!("tailpipe-{stem}-{tag}.{ext}"))
}

/// Write `data` to a new [`temp_file`] (never one that already exists). The elevated command
/// deletes it as soon as it has read it; [`run_admin`] removes it too.
#[cfg(windows)]
pub fn write_temp(stem: &str, ext: &str, data: &[u8]) -> Result<PathBuf, String> {
    use std::io::Write;
    let file = temp_file(stem, ext);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    if let Err(e) = f.write_all(data) {
        drop(f);
        let _ = std::fs::remove_file(&file);
        return Err(format!("{}: {e}", file.display()));
    }
    Ok(file)
}

/// The key as shown when it is not hidden: lines of 32 characters, whatever its length.
pub fn key_lines(key: &str) -> String {
    let chars: Vec<char> = key.trim().chars().collect();
    chars.chunks(32).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("\n")
}

/// Run `exe admin …` as administrator (one UAC prompt), wait, and read the result it leaves
/// next to `input`. Both files are removed. `Ok` carries the notes for the user.
#[cfg(windows)]
pub fn run_admin(exe: &Path, args: Vec<OsString>, input: &Path) -> Result<Vec<String>, String> {
    let res = crate::elevate::run_as_admin(exe, &args);
    let out = result_path(input);
    let result: Option<AdminResult> = std::fs::read_to_string(&out).ok().and_then(|t| serde_json::from_str(&t).ok());
    let _ = std::fs::remove_file(input);
    let _ = std::fs::remove_file(&out);
    match (res, result) {
        (Err(e), _) if e.to_string().contains("UAC was declined") => {
            Err("관리자 권한 확인을 취소해서 진행하지 않았습니다.".into())
        }
        (Err(e), _) => Err(format!("{e:#}")),
        (Ok(_), Some(r)) if r.ok => Ok(r.notes),
        (Ok(_), Some(r)) => Err(r.error.unwrap_or_else(|| "알 수 없는 오류".into())),
        (Ok(code), None) => Err(format!("관리자 작업이 결과를 남기지 않았습니다 (종료 코드 {code}).")),
    }
}

/// What an `admin` command answered: notes for the user, or why it failed.
pub type AdminOutcome = Result<Vec<String>, String>;

/// The "share a folder of this PC" answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareForm {
    pub on: bool,
    pub root: String,
    pub allow_push: bool,
    pub allow_pull: bool,
}

#[cfg(windows)]
impl ShareForm {
    /// The shared folder, if one is chosen.
    pub fn to_share(&self) -> Option<crate::install::Share> {
        let root = self.root.trim();
        (!root.is_empty()).then(|| crate::install::Share {
            root: root.to_string(),
            allow_push: self.allow_push,
            allow_pull: self.allow_pull,
        })
    }
}

/// Where settings are written: the installed config (through UAC) or the file next to the exe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Installed,
    Portable,
}

impl Mode {
    /// `Installed` for the machine-wide config, `Portable` for any other file.
    pub fn of(config_path: &std::path::Path) -> Mode {
        if cfg!(windows) && config_path == crate::config::program_data_path() {
            Mode::Installed
        } else {
            Mode::Portable
        }
    }
}

/// The settings that the panel edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsForm {
    pub psk: String,
    pub share: ShareForm,
    /// 자동 조정 (`transfer.auto`): measured parameters instead of the manual fields.
    pub auto: bool,
    pub streams: u8,
    pub zstd: u8,
    pub slab_mib: u32,
}

impl SettingsForm {
    /// From `cfg`; `sharing` = the service is installed.
    pub fn from_config(cfg: &crate::config::Config, sharing: bool) -> SettingsForm {
        SettingsForm {
            psk: cfg.psk.clone(),
            share: ShareForm {
                on: sharing,
                root: cfg.server.root.clone(),
                allow_push: cfg.server.allow_push,
                allow_pull: cfg.server.allow_pull,
            },
            auto: cfg.transfer.auto,
            streams: cfg.transfer.data_streams,
            zstd: cfg.transfer.zstd_level,
            slab_mib: cfg.transfer.slab_size_mib,
        }
    }

    /// `base` with this form's values.
    pub fn apply_to(&self, base: &crate::config::Config) -> crate::config::Config {
        let mut c = base.clone();
        c.psk = self.psk.trim().to_string();
        c.server.root = self.share.root.trim().to_string();
        c.server.allow_push = self.share.allow_push;
        c.server.allow_pull = self.share.allow_pull;
        c.transfer.auto = self.auto;
        c.transfer.data_streams = self.streams;
        c.transfer.zstd_level = self.zstd;
        c.transfer.slab_size_mib = self.slab_mib;
        c
    }

    /// Why the form cannot be applied yet, if it cannot.
    pub fn check(&self) -> Result<(), &'static str> {
        if !psk_valid(&self.psk) {
            return Err(BAD_KEY);
        }
        if self.share.on && self.share.root.trim().is_empty() {
            return Err(NO_FOLDER);
        }
        Ok(())
    }
}

/// A question the panel is asking before it acts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confirm {
    NewKey,
    #[cfg(windows)]
    Remove,
}

/// What the panel asks the window to do.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Act {
    Close,
    Apply,
    OpenLog,
    #[cfg(windows)]
    Remove,
    /// Measure the device with this host.
    Measure(String),
}

/// Why the 측정 buttons are off while transfers wait or run.
const QUEUE_BUSY: &str = "전송 중에는 측정할 수 없습니다";

/// A device in the 자동 조정 list.
pub struct AutoRow {
    /// The host transfers use (the store's key).
    pub host: String,
    /// The name as the device picker shows it.
    pub label: String,
    pub last: Option<Profile>,
    pub state: RowState,
}

/// Facts the panel shows but does not change.
struct Info {
    mode: Mode,
    config: PathBuf,
    log: PathBuf,
    devices: Vec<AutoRow>,
    /// A transfer is waiting or running: no measuring.
    queue_busy: bool,
    /// Some device is being measured.
    measuring: bool,
    /// Unix seconds, for "n시간 전".
    now: i64,
}

/// `방금`, `12분 전`, `3시간 전`, `2일 전`.
pub fn age(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        "방금".into()
    } else if s < 3600 {
        format!("{}분 전", s / 60)
    } else if s < 48 * 3600 {
        format!("{}시간 전", s / 3600)
    } else {
        format!("{}일 전", s / 86_400)
    }
}

/// `올리기 9 MB/s · 내리기 10 MB/s · RTT 31 ms · 3시간 전`.
pub fn measured_line(p: &Profile, now: i64) -> String {
    let best = |d: &DirResult| d.one.bytes_per_sec.max(d.four.bytes_per_sec);
    let rtt = [p.net.up.one, p.net.up.four, p.net.down.one, p.net.down.four]
        .iter()
        .map(|r| r.rtt_ms)
        .filter(|r| *r > 0.0)
        .fold(f64::INFINITY, f64::min);
    let rtt = if rtt.is_finite() { format!("{rtt:.0} ms") } else { "—".into() };
    format!(
        "올리기 {} · 내리기 {} · RTT {rtt} · {}",
        fmt::speed(best(&p.net.up)),
        fmt::speed(best(&p.net.down)),
        age(now - p.measured_at)
    )
}

/// The settings panel's state while it is open (and while an apply runs).
pub struct SettingsPanel {
    pub form: SettingsForm,
    /// What is in effect now.
    applied: SettingsForm,
    /// 전송 고급 is unfolded.
    pub advanced: bool,
    show_key: bool,
    /// The paste field, while it is open.
    paste: Option<String>,
    show_paste: bool,
    confirm: Option<Confirm>,
    picker: FolderPicker,
    svc: SvcState,
    svc_at: Instant,
    /// A running apply and the config it writes; the result carries notes for the user.
    applying: Option<(Receiver<AdminOutcome>, Config)>,
    /// The outcome of the last action: (ok, text).
    msg: Option<(bool, String)>,
}

impl SettingsPanel {
    pub fn new(cfg: &Config, mode: Mode, svc: SvcState) -> SettingsPanel {
        let form = SettingsForm::from_config(cfg, mode == Mode::Installed && svc != SvcState::Missing);
        SettingsPanel {
            applied: form.clone(),
            form,
            advanced: false,
            show_key: false,
            paste: None,
            show_paste: false,
            confirm: None,
            picker: FolderPicker::default(),
            svc,
            svc_at: Instant::now(),
            applying: None,
            msg: None,
        }
    }

    pub fn busy(&self) -> bool {
        self.applying.is_some()
    }

    #[cfg(windows)]
    fn apply_installed_settings(&mut self, new: Config, text: String, wake: std::sync::Arc<dyn Fn() + Send + Sync>) {
        let share = if self.form.share.on { "1" } else { "0" };
        let (tx, rx) = bounded(1);
        let spawned = std::thread::Builder::new().name("apply-settings".into()).spawn(move || {
            let res = (|| {
                let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                let file = write_temp("settings", "toml", text.as_bytes())?;
                let args: Vec<OsString> = vec![
                    "admin".into(),
                    "apply-config".into(),
                    "--file".into(),
                    file.clone().into(),
                    "--share".into(),
                    share.into(),
                ];
                run_admin(&exe, args, &file)
            })();
            let _ = tx.send(res);
            wake();
        });
        match spawned {
            Ok(_) => self.applying = Some((rx, new)),
            Err(e) => self.msg = Some((false, format!("적용을 시작하지 못했습니다: {e}"))),
        }
    }

    fn show(&mut self, ui: &mut Ui, pal: &Palette, info: &Info) -> Option<Act> {
        let mut act = None;
        egui::Sides::new().height(30.0).show(
            ui,
            |ui| ui.label(RichText::new("설정").size(17.0).strong().color(pal.text)),
            |ui| {
                if ui.add(paint::icon_button(icon::X)).on_hover_text("닫기").clicked() {
                    act = Some(Act::Close);
                }
            },
        );
        paint::rule(ui, pal);
        let busy = self.busy();
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            self.footer(ui, pal, info, &mut act);
            paint::rule(ui, pal);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                egui::ScrollArea::vertical().id_salt("settings-body").auto_shrink([false, false]).show(ui, |ui| {
                    ui.set_width(ui.available_width() - 6.0);
                    ui.add_enabled_ui(!busy, |ui| {
                        self.key_section(ui, pal);
                        ui.add_space(14.0);
                        self.share_section(ui, pal, info, &mut act);
                        ui.add_space(14.0);
                        self.auto_section(ui, pal, info, &mut act);
                        ui.add_space(14.0);
                        // Automatic mode picks these itself.
                        if !self.form.auto {
                            self.advanced_section(ui, pal);
                            ui.add_space(14.0);
                        }
                        self.info_section(ui, pal, info);
                        #[cfg(windows)]
                        self.remove_section(ui, pal, info, &mut act);
                    });
                });
            });
        });
        act
    }

    fn key_section(&mut self, ui: &mut Ui, pal: &Palette) {
        paint::section(ui, pal, "연결 키");
        if let Some(text) = &mut self.paste {
            key_input(ui, pal, Id::new("settings-paste-key"), text, &mut self.show_paste);
            let ok = psk_valid(text);
            let (mut keep, mut drop) = (false, false);
            ui.horizontal(|ui| {
                keep = ui.add_enabled(ok, paint::primary("이 키 쓰기", pal)).clicked();
                drop = ui.button("취소").clicked();
            });
            if keep {
                self.form.psk = text.trim().to_lowercase();
            }
            if keep || drop {
                self.paste = None;
            }
        } else {
            let shown = if self.show_key && !self.form.psk.trim().is_empty() {
                key_lines(&self.form.psk)
            } else {
                "●".repeat(24)
            };
            ui.horizontal(|ui| {
                egui::Frame::new()
                    .fill(pal.panel)
                    .stroke(Stroke::new(1.0, pal.border))
                    .corner_radius(6)
                    .inner_margin(Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width() - 52.0);
                        ui.label(RichText::new(shown).monospace().size(12.5).color(pal.text));
                    });
                let (glyph, tip) =
                    if self.show_key { (icon::EYE_SLASH, "키 가리기") } else { (icon::EYE, "키 보기") };
                if ui.add(paint::icon_button(glyph)).on_hover_text(tip).clicked() {
                    self.show_key = !self.show_key;
                }
            });
            ui.horizontal(|ui| {
                if ui.button(format!("{} 복사", icon::COPY)).clicked() {
                    ui.ctx().copy_text(self.form.psk.trim().to_string());
                    self.msg = Some((true, "연결 키를 복사했습니다.".into()));
                }
                if ui.button(format!("{} 붙여넣기", icon::CLIPBOARD_TEXT)).clicked() {
                    self.paste = Some(String::new());
                    self.confirm = None;
                }
                if ui.button(format!("{} 새로 만들기", icon::KEY)).clicked() {
                    self.confirm = Some(Confirm::NewKey);
                }
            });
        }
        if self.confirm == Some(Confirm::NewKey) {
            let text = "새 키를 만들면 다른 PC들도 모두 이 새 키로 바꿔야 서로 주고받을 수 있습니다.";
            paint::notice(ui, pal, icon::WARNING, pal.danger, text);
            ui.horizontal(|ui| {
                if ui.add(paint::primary("새 키 만들기", pal)).clicked() {
                    self.form.psk = crate::config::generate_psk();
                    self.show_key = true;
                    self.confirm = None;
                }
                if ui.button("취소").clicked() {
                    self.confirm = None;
                }
            });
        }
        paint::help(ui, pal, "같은 키를 쓰는 PC끼리만 파일을 주고받을 수 있습니다.");
    }

    #[cfg(windows)]
    fn share_section(&mut self, ui: &mut Ui, pal: &Palette, info: &Info, act: &mut Option<Act>) {
        let portable = info.mode == Mode::Portable;
        egui::Sides::new().height(26.0).show(
            ui,
            |ui| paint::section(ui, pal, "이 PC 공유"),
            |ui| {
                ui.add_enabled_ui(!portable, |ui| paint::toggle(ui, pal, &mut self.form.share.on, "이 PC 공유"));
            },
        );
        if portable {
            paint::help(ui, pal, "공유는 설치한 뒤에 켤 수 있습니다.");
            return;
        }
        let (state, color, hollow) = match self.svc {
            SvcState::Running => ("실행 중", pal.ok, false),
            SvcState::Stopped => ("중지됨", pal.danger, false),
            SvcState::Missing => ("설치 안 됨", pal.muted, true),
        };
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(10.0, 18.0), egui::Sense::hover());
            paint::dot(ui, r.center(), color, hollow);
            ui.label(RichText::new(format!("서비스 {state}")).size(13.0).color(pal.muted));
        });
        if self.form.share.on {
            share_fields(ui, pal, Id::new("settings-share-root"), &mut self.form.share, &mut self.picker);
            paint::help(ui, pal, "다른 PC가 이 폴더로 보내거나(올리기) 이 폴더에서 받을(내려받기) 수 있습니다.");
        } else {
            paint::help(ui, pal, "켜면 다른 PC가 이 PC의 폴더와 파일을 주고받을 수 있습니다.");
        }
        if ui.button(format!("{} 로그 열기", icon::FILE_TEXT)).clicked() {
            *act = Some(Act::OpenLog);
        }
    }

    #[cfg(target_os = "macos")]
    fn share_section(&mut self, ui: &mut Ui, pal: &Palette, _info: &Info, act: &mut Option<Act>) {
        paint::section(ui, pal, "이 Mac 공유");
        share_fields(ui, pal, Id::new("settings-share-root"), &mut self.form.share, &mut self.picker);
        paint::help(ui, pal, "공유할 폴더를 고르고 적용한 뒤 터미널에서 tailpipe-cli serve를 실행하세요.");
        if ui.button(format!("{} 로그 열기", icon::FILE_TEXT)).clicked() {
            *act = Some(Act::OpenLog);
        }
    }

    fn auto_section(&mut self, ui: &mut Ui, pal: &Palette, info: &Info, act: &mut Option<Act>) {
        egui::Sides::new().height(26.0).show(
            ui,
            |ui| paint::section(ui, pal, "자동 조정"),
            |ui| paint::toggle(ui, pal, &mut self.form.auto, "자동 조정"),
        );
        paint::help(ui, pal, "측정한 결과로 블록 크기, 연결 수, 압축 수준을 정합니다.");
        if !self.form.auto {
            // Manual mode uses the fields below; measurements would not be used.
            return;
        }
        if info.devices.is_empty() {
            paint::help(ui, pal, "Tailpipe 기기를 선택하거나 주소를 직접 입력하면 여기서 측정할 수 있습니다.");
            return;
        }
        if info.queue_busy {
            paint::help(ui, pal, QUEUE_BUSY);
        }
        ui.add_space(4.0);
        for row in &info.devices {
            egui::Frame::new()
                .fill(pal.panel)
                .stroke(Stroke::new(1.0, pal.border))
                .corner_radius(6)
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    self.device_row(ui, pal, info, row, act);
                });
            ui.add_space(4.0);
        }
    }

    fn device_row(&self, ui: &mut Ui, pal: &Palette, info: &Info, row: &AutoRow, act: &mut Option<Act>) {
        let running = matches!(row.state, RowState::Running(_));
        egui::Sides::new().height(26.0).shrink_left().truncate().show(
            ui,
            |ui| {
                let (r, _) = ui.allocate_exact_size(vec2(10.0, 18.0), egui::Sense::hover());
                paint::dot(ui, r.center(), pal.ok, false);
                ui.add(egui::Label::new(RichText::new(&row.label).size(13.5).strong().color(pal.text)).truncate());
            },
            |ui| {
                let why = if info.queue_busy {
                    Some(QUEUE_BUSY)
                } else if info.measuring && !running {
                    Some("다른 기기를 측정하는 중입니다")
                } else {
                    None
                };
                let enabled = why.is_none() && !running;
                let b = ui.add_enabled(enabled, egui::Button::new("측정").min_size(vec2(56.0, 26.0)));
                let b = match why {
                    Some(w) => b.on_disabled_hover_text(w),
                    None => b.on_hover_text("CPU와 이 기기까지의 대역폭을 잽니다 (약 10초)"),
                };
                if b.clicked() {
                    *act = Some(Act::Measure(row.host.clone()));
                }
            },
        );
        let line = |ui: &mut Ui, text: &str, color| {
            ui.add(egui::Label::new(RichText::new(text).size(12.5).color(color)).wrap());
        };
        match &row.state {
            RowState::Running(step) => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(12.0).color(pal.muted));
                    line(ui, &super::measure::step_label(*step), pal.muted);
                });
            }
            state => {
                match &row.last {
                    Some(p) => line(ui, &measured_line(p, info.now), pal.muted),
                    None => line(ui, "측정 안 함", pal.muted),
                }
                match state {
                    RowState::Failed(e) => line(ui, e, pal.danger),
                    RowState::Stopped(why) => line(ui, why, pal.muted),
                    _ => {}
                }
            }
        }
    }

    fn advanced_section(&mut self, ui: &mut Ui, pal: &Palette) {
        let caret = if self.advanced { icon::CARET_DOWN } else { icon::CARET_RIGHT };
        let title = RichText::new(format!("{caret}  전송 고급")).size(14.5).strong().color(pal.text);
        if ui.add(egui::Button::new(title).frame(false)).clicked() {
            self.advanced = !self.advanced;
        }
        if !self.advanced {
            return;
        }
        egui::Grid::new("settings-advanced").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
            let f = &mut self.form;
            ui.label(RichText::new("동시 스트림").color(pal.muted));
            ui.add(egui::Slider::new(&mut f.streams, 1..=8));
            ui.end_row();
            ui.label(RichText::new("zstd 압축 수준").color(pal.muted));
            ui.add(egui::Slider::new(&mut f.zstd, 1..=19));
            ui.end_row();
            ui.label(RichText::new("블록 크기").color(pal.muted));
            ui.add(egui::Slider::new(&mut f.slab_mib, 1..=16).suffix(" MiB"));
            ui.end_row();
        });
        paint::help(ui, pal, "보통은 기본값이 가장 빠릅니다. 압축 수준을 높이면 CPU를 더 씁니다.");
    }

    fn info_section(&mut self, ui: &mut Ui, pal: &Palette, info: &Info) {
        paint::section(ui, pal, "정보");
        let row = |ui: &mut Ui, key: &str, value: &str| {
            ui.label(RichText::new(key).size(12.5).color(pal.muted));
            ui.add(egui::Label::new(RichText::new(value).size(13.0).color(pal.text)).wrap());
        };
        row(ui, "버전", env!("CARGO_PKG_VERSION"));
        row(ui, "설정 파일", &info.config.display().to_string());
        row(ui, "로그 파일", &info.log.display().to_string());
    }

    #[cfg(windows)]
    fn remove_section(&mut self, ui: &mut Ui, pal: &Palette, info: &Info, act: &mut Option<Act>) {
        if info.mode == Mode::Installed {
            ui.add_space(6.0);
            if ui.button("제거…").clicked() {
                self.confirm = Some(Confirm::Remove);
            }
            if self.confirm == Some(Confirm::Remove) {
                let text = "Tailpipe를 이 PC에서 제거합니다. 창이 닫히고 제거 프로그램이 시작됩니다.";
                paint::notice(ui, pal, icon::WARNING, pal.danger, text);
                ui.horizontal(|ui| {
                    let b =
                        egui::Button::new(RichText::new("제거").color(egui::Color32::WHITE).strong()).fill(pal.danger);
                    if ui.add(b).clicked() {
                        *act = Some(Act::Remove);
                        self.confirm = None;
                    }
                    if ui.button("취소").clicked() {
                        self.confirm = None;
                    }
                });
            }
        }
    }

    fn footer(&mut self, ui: &mut Ui, pal: &Palette, info: &Info, act: &mut Option<Act>) {
        let dirty = self.form != self.applied;
        let busy = self.busy();
        let check = self.form.check();
        ui.allocate_ui_with_layout(vec2(ui.available_width(), 34.0), Layout::right_to_left(Align::Center), |ui| {
            let apply = paint::primary("적용", pal).min_size(vec2(76.0, 30.0));
            if ui.add_enabled(dirty && check.is_ok() && !busy, apply).clicked() {
                *act = Some(Act::Apply);
            }
            let revert = egui::Button::new("되돌리기").min_size(vec2(76.0, 30.0));
            if ui.add_enabled(dirty && !busy, revert).clicked() {
                self.form = self.applied.clone();
                (self.paste, self.confirm, self.msg) = (None, None, None);
            }
        });
        let line = |ui: &mut Ui, text: &str, color| {
            ui.add(egui::Label::new(RichText::new(text).size(12.5).color(color)).wrap());
        };
        match &self.msg {
            _ if busy => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(13.0).color(pal.muted));
                    line(ui, "적용하는 중… (관리자 권한 확인 창이 뜹니다)", pal.muted);
                });
            }
            Some((false, m)) => line(ui, m, pal.danger),
            _ if dirty => match check {
                Err(e) => line(ui, e, pal.danger),
                Ok(()) if info.mode == Mode::Installed => {
                    line(ui, "바뀐 설정은 [적용]을 누르면 관리자 권한으로 저장됩니다.", pal.muted)
                }
                Ok(()) => line(ui, "바뀐 설정은 [적용]을 누르면 저장됩니다.", pal.muted),
            },
            Some((true, m)) => line(ui, m, pal.ok),
            None => {}
        }
    }
}

impl App {
    /// Open or close the settings panel. Opening reads the settings in effect, unless an
    /// apply is still running.
    pub(super) fn toggle_settings(&mut self) {
        self.settings_open = !self.settings_open;
        if self.settings_open && !self.settings.as_ref().is_some_and(SettingsPanel::busy) {
            self.settings = Some(SettingsPanel::new(&self.cfg_now(), self.mode, (self.service)()));
        }
        if self.settings_open {
            self.reload_profiles();
        }
    }

    /// Open the settings panel, with 전송 고급 unfolded or not (snapshots).
    pub fn open_settings(&mut self, advanced: bool) {
        if !self.settings_open {
            self.toggle_settings();
        }
        if let Some(s) = &mut self.settings {
            s.advanced = advanced;
        }
    }

    /// Finish an apply whose result came in.
    pub(super) fn poll_settings(&mut self) {
        let Some(s) = self.settings.as_mut() else { return };
        let Some((rx, _)) = &s.applying else { return };
        let res = match rx.try_recv() {
            Err(TryRecvError::Empty) => return,
            Ok(r) => r,
            Err(TryRecvError::Disconnected) => Err("적용 작업이 중간에 멈췄습니다.".into()),
        };
        let Some((_, new)) = s.applying.take() else { return };
        match res {
            Ok(notes) => self.settings_applied(new, &notes),
            Err(e) => s.msg = Some((false, format!("적용하지 못했습니다. {e}"))),
        }
    }

    fn settings_applied(&mut self, new: Config, notes: &[String]) {
        let old = self.cfg_now();
        let port_changed = old.port != new.port;
        let reconnect = old.psk.trim() != new.psk.trim() || port_changed;
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = new;
        let probe = self.service;
        if let Some(s) = &mut self.settings {
            s.applied = s.form.clone();
            let text = std::iter::once("적용했습니다.").chain(notes.iter().map(String::as_str)).collect::<Vec<_>>();
            s.msg = Some((true, text.join("\n")));
            (s.svc, s.svc_at) = (probe(), Instant::now());
        }
        if reconnect {
            self.remote = None;
            self.sync_peer();
        }
        if port_changed {
            self.refresh_devices();
        }
    }

    fn apply_settings(&mut self) {
        let base = self.cfg_now();
        let path = self.config_path.clone();
        let Some(s) = self.settings.as_mut() else { return };
        let new = s.form.apply_to(&base);
        let text = match toml::to_string_pretty(&new) {
            Ok(t) => t,
            Err(e) => {
                s.msg = Some((false, format!("설정을 만들지 못했습니다: {e}")));
                return;
            }
        };
        s.msg = None;
        #[cfg(windows)]
        if self.mode == Mode::Installed {
            s.apply_installed_settings(new, text, self.wake.clone());
            return;
        }
        match crate::config::write_atomic(&path, text.as_bytes()) {
            Ok(()) => self.settings_applied(new, &[]),
            Err(e) => s.msg = Some((false, format!("{}에 쓰지 못했습니다: {e:#}", path.display()))),
        }
    }

    pub(super) fn settings_panel(&mut self, ui: &mut Ui, pal: &Palette) {
        #[cfg(windows)]
        let log = crate::config::log_path(&self.cfg_now(), &self.config_path);
        #[cfg(target_os = "macos")]
        let log = super::macos_log_path(&self.config_path);
        let info = Info {
            mode: self.mode,
            config: self.config_path.clone(),
            log,
            devices: self.auto_rows(),
            queue_busy: self.transfers_busy(),
            measuring: self.measurer.busy(),
            now: chrono::Utc::now().timestamp(),
        };
        let probe = self.service;
        let Some(s) = self.settings.as_mut() else { return };
        if info.mode == Mode::Installed && s.svc_at.elapsed() > Duration::from_secs(3) {
            (s.svc, s.svc_at) = (probe(), Instant::now());
        }
        ui.ctx().request_repaint_after(Duration::from_secs(3));
        let frame = egui::Frame::new().fill(pal.surface).inner_margin(Margin::symmetric(18, 14));
        let act = egui::Panel::right("settings")
            .exact_size(360.0)
            .resizable(false)
            .frame(frame)
            .show(ui, |ui| s.show(ui, pal, &info))
            .inner;
        match act {
            Some(Act::Close) => self.settings_open = false,
            Some(Act::Apply) => self.apply_settings(),
            Some(Act::OpenLog) => {
                let msg = if !info.log.is_file() {
                    Some("아직 로그 파일이 없습니다.".to_string())
                } else {
                    let cmd = if cfg!(windows) { "explorer" } else { "/usr/bin/open" };
                    std::process::Command::new(cmd).arg(&info.log).spawn().err().map(|e| format!("{e}"))
                };
                if let (Some(m), Some(s)) = (msg, self.settings.as_mut()) {
                    s.msg = Some((false, m));
                }
            }
            #[cfg(windows)]
            Some(Act::Remove) => self.uninstall(ui.ctx()),
            Some(Act::Measure(host)) => self.start_measure(host),
            None => {}
        }
    }

    /// Discoverable Tailpipe peers and the selected typed peer, with their last measurements.
    fn auto_rows(&self) -> Vec<AutoRow> {
        let peers =
            self.devices.devices.iter().filter(|d| d.has_tailpipe == Some(true)).filter_map(|d| {
                self.devices.peer_for(&Choice::Device { id: d.dev.id.clone(), name: d.dev.name.clone() })
            });
        let typed = match &self.devices.selected {
            Some(choice @ Choice::Typed(_)) => self.devices.peer_for(choice),
            _ => None,
        };
        let mut seen = std::collections::HashSet::new();
        peers
            .chain(typed)
            .filter_map(|p| seen.insert(host_key(&p.host)).then_some(p))
            .map(|p| {
                let key = host_key(&p.host);
                let ip = key.parse().ok().or_else(|| {
                    let mut matching = self.devices.devices.iter().filter(|d| host_key(&d.dev.dns_name) == key);
                    let device = matching.next()?;
                    if matching.next().is_none() { device.dev.ip } else { None }
                });
                AutoRow {
                    last: self.profiles.for_display(&key, ip).cloned(),
                    state: self.measurer.state(&p.host),
                    host: p.host,
                    label: p.label,
                }
            })
            .collect()
    }

    fn start_measure(&mut self, host: String) {
        if self.transfers_busy() {
            return;
        }
        let (cfg, store, wake) = (self.cfg_now(), self.tuning_store.clone(), self.wake.clone());
        self.measurer.start(cfg, host, store, wake);
    }

    /// Re-read the stored measurements.
    pub(super) fn reload_profiles(&mut self) {
        self.profiles = match &self.tuning_store {
            Some(p) => crate::tune::Store::open(p).snapshot(),
            None => Default::default(),
        };
    }

    /// Take in a finished measurement, and stop a running one once a transfer is queued (the
    /// two would share the link and the peer's session slots; spec §7).
    pub(super) fn poll_measure(&mut self) {
        if self.measurer.busy() && self.transfers_busy() {
            self.measurer.preempt();
        }
        if self.measurer.poll().is_some() {
            self.reload_profiles();
        }
    }

    /// Keep measurements in `path` (tests; the window uses `tune::Store::default_path`).
    pub fn set_tuning_store(&mut self, path: Option<PathBuf>) {
        self.queue.set_tuning_store(path.clone());
        self.tuning_store = path;
        self.reload_profiles();
    }

    /// Show `e` as the last measurement failure of `host` (pictures).
    pub fn preview_measure_error(&mut self, host: &str, e: &str) {
        self.measurer.set_error(host, e.to_string());
    }

    #[cfg(windows)]
    /// Start the installed uninstaller and close the window, which runs from the folder it removes.
    fn uninstall(&mut self, ctx: &egui::Context) {
        let res = if self.queue.busy() {
            Err("전송이 끝난 뒤에 제거하세요.".to_string())
        } else {
            match crate::install::installed() {
                None => Err("설치 기록을 찾지 못했습니다.".to_string()),
                Some(i) => std::process::Command::new(&i.exe)
                    .args(["admin", "uninstall"])
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| format!("제거 프로그램을 시작하지 못했습니다: {e}")),
            }
        };
        match res {
            Ok(()) => ctx.send_viewport_cmd(ViewportCommand::Close),
            Err(m) => {
                if let Some(s) = self.settings.as_mut() {
                    s.msg = Some((false, m));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, program_data_path};

    #[test]
    fn auto_tune_includes_a_typed_peer_without_discovery() {
        let mut app =
            App::with_source(&egui::Context::default(), std::sync::Arc::new(crate::gui::source::LocalSource), vec![]);
        app.devices.selected = Some(Choice::Typed("HOME-NAS".into()));
        let profile =
            Profile { measured_at: 1, version: "0.4.0".into(), net: Default::default(), cpu: Default::default() };
        let dir =
            std::env::temp_dir().join(format!("tailpipe-auto-row-{}", hex::encode(crate::auth::random_bytes::<8>())));
        let store = dir.join("tuning.json");
        crate::tune::Store::open(&store).put("home-nas", &profile).unwrap();
        app.set_tuning_store(Some(store));
        app.preview_measure_error("home-nas", "연결할 수 없습니다");
        let rows = app.auto_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].host.as_str(), rows[0].label.as_str()), ("HOME-NAS", "HOME-NAS"));
        assert_eq!(rows[0].last.as_ref(), Some(&profile));
        assert_eq!(rows[0].state, RowState::Failed("연결할 수 없습니다".into()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mode_follows_the_config_location() {
        let expected = if cfg!(windows) { Mode::Installed } else { Mode::Portable };
        assert_eq!(Mode::of(&program_data_path()), expected);
        assert_eq!(Mode::of(std::path::Path::new(r"C:\Users\me\Downloads\tailpipe.toml")), Mode::Portable);
    }

    #[test]
    fn settings_form_changes_only_its_own_fields() {
        let mut base = Config { psk: "a".repeat(64), port: 47801, ..Default::default() };
        base.server.root = r"D:\NAS".into();
        base.server.max_sessions = 3;
        base.log.file = r"D:\logs\t.log".into();
        let mut f = SettingsForm::from_config(&base, true);
        assert!(f.share.on && f.share.root == r"D:\NAS" && f.streams == 4 && f.zstd == 1 && f.slab_mib == 4);
        assert!(!SettingsForm::from_config(&base, false).share.on);

        f.psk = format!(" {} ", "b".repeat(64));
        f.share.root = r"E:\공유".into();
        f.share.allow_pull = false;
        (f.streams, f.zstd, f.slab_mib) = (8, 3, 16);
        let c = f.apply_to(&base);
        assert_eq!(c.psk, "b".repeat(64));
        assert_eq!((c.server.root.as_str(), c.server.allow_push, c.server.allow_pull), (r"E:\공유", true, false));
        assert_eq!((c.transfer.data_streams, c.transfer.zstd_level, c.transfer.slab_size_mib), (8, 3, 16));
        assert_eq!((c.port, c.server.max_sessions, c.log.file.as_str()), (47801, 3, r"D:\logs\t.log"));
        c.validate().unwrap();
    }

    #[test]
    fn keys_of_any_length_show_in_lines_of_32() {
        assert_eq!(key_lines(&"a".repeat(64)), format!("{}\n{}", "a".repeat(32), "a".repeat(32)));
        assert_eq!(key_lines(&"b".repeat(32)), "b".repeat(32));
        assert_eq!(key_lines(&format!(" {} ", "c".repeat(70))).lines().map(str::len).collect::<Vec<_>>(), [32, 32, 6]);
    }

    #[cfg(windows)]
    #[test]
    fn temp_files_are_new_and_unguessable() {
        assert_ne!(temp_file("x", "json"), temp_file("x", "json"));
        let f = write_temp("test", "json", b"{}").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"{}");
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn settings_form_takes_every_key_the_config_takes() {
        let base = Config { psk: "a".repeat(32), ..Default::default() };
        let mut f = SettingsForm::from_config(&base, false);
        assert_eq!(f.check(), Ok(()));
        f.psk = "ab".repeat(64);
        assert_eq!(f.check(), Ok(()));
        f.apply_to(&base).validate().unwrap();
    }

    /// Whether the 자동 조정 section with one device shows `text` as a label (not hover text).
    fn auto_section_shows(queue_busy: bool, state: RowState, text: &str) -> bool {
        use egui_kittest::kittest::Queryable;
        let info = Info {
            mode: Mode::Portable,
            config: PathBuf::from("tailpipe.toml"),
            log: PathBuf::from("tailpipe.log"),
            devices: vec![AutoRow { host: "100.64.0.2".into(), label: "HOME-NAS".into(), last: None, state }],
            queue_busy,
            measuring: false,
            now: 1_780_000_000,
        };
        let mut panel = SettingsPanel::new(&Config::default(), Mode::Portable, SvcState::Missing);
        let pal = super::super::theme::palette(false);
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            let mut act = None;
            panel.auto_section(ui, &pal, &info, &mut act);
        });
        // A running row's spinner repaints for ever.
        harness.run_steps(2);
        harness.query_by_label(text).is_some()
    }

    #[test]
    fn a_busy_queue_says_why_measuring_is_off_in_plain_sight() {
        assert!(auto_section_shows(true, RowState::Idle, QUEUE_BUSY));
        assert!(!auto_section_shows(false, RowState::Idle, QUEUE_BUSY));
        let stopped = RowState::Stopped(super::super::measure::PREEMPTED.into());
        assert!(auto_section_shows(true, stopped, "전송이 시작되어 측정을 멈췄습니다"));
        assert!(auto_section_shows(false, RowState::Running(3), "측정 중… (내려받기 1/2)"));
    }

    #[test]
    fn settings_form_needs_a_key_and_a_folder_to_share() {
        let base = Config { psk: "a".repeat(64), ..Default::default() };
        let mut f = SettingsForm::from_config(&base, false);
        assert_eq!(f.check(), Ok(()));
        f.share.on = true;
        assert_eq!(f.check(), Err(NO_FOLDER));
        f.share.root = r"D:\공유".into();
        f.psk = "abc".into();
        assert_eq!(f.check(), Err(BAD_KEY));
    }
}
