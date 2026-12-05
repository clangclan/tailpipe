//! The Tailpipe window (egui): browse this PC and a peer's shared folder, send and receive.

pub mod app;
pub mod conflict_dialog;
pub mod devices_panel;
pub mod explorer;
pub mod fmt;
pub mod history;
pub mod loader;
pub mod measure;
pub mod paint;
pub mod queue;
pub mod queue_panel;
pub mod settings;
#[cfg(windows)]
pub mod setup;
pub mod side_by_side;
pub mod source;
pub mod status_window;
pub mod theme;
pub mod tree;
#[cfg(windows)]
pub mod updater;

use std::path::{Path, PathBuf};

use eframe::egui;
#[cfg(windows)]
use eframe::egui::ViewportCommand;

use app::App;
#[cfg(windows)]
use setup::{Next, Prefill, SetupScreen, Startup};

const MAIN_SIZE: [f32; 2] = [1180.0, 760.0];
const MAIN_MIN: [f32; 2] = [900.0, 560.0];
#[cfg(windows)]
const SETUP_SIZE: [f32; 2] = [720.0, 720.0];
#[cfg(windows)]
const SETUP_MIN: [f32; 2] = [560.0, 480.0];

/// Decide how this start goes (see [`setup::decide_startup`]), then open the window, or
/// start the installed copy and return.
#[cfg(windows)]
pub fn run(cli_config: Option<PathBuf>) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let cli = cli_config.or_else(|| std::env::var_os(crate::config::ENV_VAR).map(PathBuf::from));
    let beside = exe.parent().is_some_and(|d| d.join(crate::config::FILE_NAME).is_file());
    let installed = crate::install::installed();
    let version = env!("CARGO_PKG_VERSION");
    let mut startup = setup::decide_startup(&exe, cli.as_deref(), beside, installed.as_ref(), version);
    if let Some(log) = log_path(&startup, std::env::var_os("LOCALAPPDATA").as_deref().map(Path::new)) {
        // No log file is no reason to stop the window.
        let _ = crate::logger::init(log::LevelFilter::Info, false, Some(&log));
    }
    match &mut startup {
        Startup::LaunchInstalled(p) => {
            std::process::Command::new(&*p).spawn()?;
            return Ok(());
        }
        Startup::Setup { prefill } => {
            if let Some((path, cfg)) = crate::install::legacy_import() {
                *prefill = Prefill::from_legacy(&path, cfg);
            }
            // Settings an uninstall kept win over the old service's.
            let kept = crate::config::program_data_path();
            if let Ok(cfg) = crate::config::Config::load(&kept) {
                *prefill = std::mem::take(prefill).with_kept(&kept, cfg);
            }
        }
        _ => {}
    }
    let setup = matches!(startup, Startup::Setup { .. } | Startup::OfferUpdate { .. });
    let title =
        if matches!(startup, Startup::OfferUpdate { .. }) { "Tailpipe 업데이트" } else { "Tailpipe 설치" };
    let viewport = if setup {
        egui::ViewportBuilder::default().with_title(title).with_inner_size(SETUP_SIZE).with_min_inner_size(SETUP_MIN)
    } else {
        egui::ViewportBuilder::default().with_title("Tailpipe").with_inner_size(MAIN_SIZE).with_min_inner_size(MAIN_MIN)
    };
    run_window(viewport, Box::new(move |cc| Ok(Box::new(Root::new(cc, startup, exe)))))
}

#[cfg(target_os = "macos")]
pub fn run(cli_config: Option<PathBuf>) -> anyhow::Result<()> {
    let config = crate::config::resolve_path(cli_config.as_deref());
    let log = macos_log_path(&config);
    let _ = crate::logger::init(log::LevelFilter::Info, true, Some(&log));
    let viewport = egui::ViewportBuilder::default()
        .with_title("Tailpipe")
        .with_inner_size(MAIN_SIZE)
        .with_min_inner_size(MAIN_MIN);
    run_window(
        viewport,
        Box::new(move |cc| {
            let mut app = App::new(cc, config);
            if app.config_error().is_some() {
                app.open_settings(false);
            }
            Ok(Box::new(app))
        }),
    )
}

#[cfg(target_os = "macos")]
fn macos_log_path(config: &Path) -> PathBuf {
    config.with_extension("gui.log")
}

fn run_window(viewport: egui::ViewportBuilder, create: eframe::AppCreator<'_>) -> anyhow::Result<()> {
    let viewport = match window_icon() {
        Ok(icon) => viewport.with_icon(icon),
        Err(e) => {
            log::warn!("window icon: {e}");
            viewport
        }
    };
    let options = eframe::NativeOptions { renderer: eframe::Renderer::Wgpu, viewport, ..Default::default() };
    eframe::run_native("Tailpipe", options, create).map_err(|e| anyhow::anyhow!("{e}"))
}

/// The window's log file: beside the config when portable, else
/// `%LOCALAPPDATA%\Tailpipe\tailpipe-gui.log`. `None` when this start only hands over.
#[cfg(windows)]
fn log_path(startup: &Startup, local_app_data: Option<&Path>) -> Option<PathBuf> {
    const NAME: &str = "tailpipe-gui.log";
    match startup {
        Startup::LaunchInstalled(_) => None,
        Startup::Portable(cfg) => Some(cfg.parent().unwrap_or(Path::new(".")).join(NAME)),
        _ => Some(local_app_data?.join("Tailpipe").join(NAME)),
    }
}

/// The title-bar and taskbar icon (the same tile as the exe's icon).
pub fn window_icon() -> Result<egui::IconData, String> {
    eframe::icon_data::from_png_bytes(include_bytes!("../../assets/tailpipe-256.png")).map_err(|e| e.to_string())
}

/// Whether this window is the installed copy (installed config, installed exe), the only one
/// that looks for updates.
#[cfg(windows)]
fn installed_copy(config: &Path, exe: &Path, installed_config: &Path, installed_exe: &Path) -> bool {
    setup::same_path(config, installed_config) && setup::same_path(exe, installed_exe)
}

#[cfg(windows)]
enum Screen {
    Setup(Box<SetupScreen>),
    Main(Box<App>),
    /// Started the installed copy; close at the first frame.
    Closing,
}

/// The window: the setup screen until it leads to the main window.
#[cfg(windows)]
pub struct Root {
    screen: Screen,
}

#[cfg(windows)]
impl Root {
    /// `exe` is this program, which the setup screen runs elevated to install.
    pub fn new(cc: &eframe::CreationContext<'_>, startup: Startup, exe: PathBuf) -> Root {
        theme::install(&cc.egui_ctx);
        let screen = match startup {
            Startup::Setup { prefill } => Screen::Setup(Box::new(SetupScreen::new(prefill, None, exe))),
            Startup::OfferUpdate { installed, plan } => {
                Screen::Setup(Box::new(SetupScreen::new(Prefill::default(), Some((installed, plan)), exe)))
            }

            Startup::Installed(p) => {
                let layout = crate::install::Layout::system();
                let check = installed_copy(&p, &exe, &crate::config::program_data_path(), &layout.exe());
                let app = App::new(cc, p);
                if check {
                    app.start_update_checks(&cc.egui_ctx);
                }
                Screen::Main(Box::new(app))
            }
            Startup::Portable(p) => Screen::Main(Box::new(App::new(cc, p))),
            Startup::LaunchInstalled(p) => {
                if let Err(e) = std::process::Command::new(&p).spawn() {
                    log::warn!("start {}: {e}", p.display());
                }
                Screen::Closing
            }
        };
        Root { screen }
    }
}

#[cfg(windows)]
impl eframe::App for Root {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let next = match &mut self.screen {
            Screen::Main(app) => return app.ui(ui, frame),
            Screen::Setup(s) => s.show(ui),
            Screen::Closing => Some(Next::Close),
        };
        let ctx = ui.ctx().clone();
        match next {
            Some(Next::Main(path)) => {
                ctx.send_viewport_cmd(ViewportCommand::Title("Tailpipe".into()));
                ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(MAIN_MIN.into()));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(MAIN_SIZE.into()));
                self.screen = Screen::Main(Box::new(App::open(&ctx, frame.storage(), path)));
            }
            Some(Next::Close) => ctx.send_viewport_cmd(ViewportCommand::Close),
            None => {}
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        if let Screen::Main(app) = &mut self.screen {
            app.save(storage);
        }
    }

    fn on_exit(&mut self) {
        if let Screen::Main(app) = &mut self.screen {
            app.on_exit();
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::*;

    #[cfg(windows)]
    #[test]
    fn gui_log_goes_beside_a_portable_config_or_to_local_app_data() {
        let lad = Path::new(r"C:\Users\me\AppData\Local");
        let portable = Startup::Portable(PathBuf::from(r"E:\Tools\tailpipe.toml"));
        assert_eq!(log_path(&portable, Some(lad)), Some(PathBuf::from(r"E:\Tools\tailpipe-gui.log")));
        let installed = Startup::Installed(PathBuf::from(r"C:\ProgramData\Tailpipe\tailpipe.toml"));
        let want = PathBuf::from(r"C:\Users\me\AppData\Local\Tailpipe\tailpipe-gui.log");
        assert_eq!(log_path(&installed, Some(lad)), Some(want));
        assert_eq!(log_path(&installed, None), None);
        assert_eq!(log_path(&Startup::LaunchInstalled(PathBuf::from("x.exe")), Some(lad)), None);
    }

    #[cfg(windows)]
    #[test]
    fn only_the_installed_copy_checks_for_updates() {
        let cfg = Path::new(r"C:\ProgramData\Tailpipe\tailpipe.toml");
        let exe = Path::new(r"C:\Program Files\Tailpipe\tailpipe.exe");
        assert!(installed_copy(cfg, exe, cfg, exe));
        let upper = Path::new(r"C:\PROGRAM FILES\TAILPIPE\TAILPIPE.EXE");
        assert!(installed_copy(cfg, upper, cfg, exe), "case does not matter");
        let downloaded = Path::new(r"C:\Users\me\Downloads\tailpipe.exe");
        assert!(!installed_copy(cfg, downloaded, cfg, exe), "another copy with the installed config");
        let other_cfg = Path::new(r"E:\Tools\tailpipe.toml");
        assert!(!installed_copy(other_cfg, exe, cfg, exe), "--config");
    }

    #[test]
    fn window_icon_is_the_256_px_tile() {
        let icon = super::window_icon().expect("the embedded icon decodes");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        // The corner is outside the rounded tile; the centre-left is on it.
        assert_eq!(icon.rgba[3], 0, "transparent corner");
        let at = |x: usize, y: usize| &icon.rgba[(y * 256 + x) * 4..][..4];
        assert_eq!(at(30, 128), [0x25, 0x63, 0xEB, 0xFF], "tile blue");
    }
}
