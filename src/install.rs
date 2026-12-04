//! Installing, updating and removing Tailpipe (spec §11). The GUI writes a [`Plan`] and runs
//! `tailpipe.exe admin install --plan <file>` elevated; [`admin_main`] carries it out. A
//! one-click update runs `admin update` in the installed program, which verifies the release
//! and runs the new program's `admin install-staged` from a protected stage.

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::Duration;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

use crate::acl::Secured;
use crate::config::{self, Config, TransferConfig};
use crate::service::{self, FIREWALL_RULE, IdleStop, LEGACY_RULE, LEGACY_SERVICE, SERVICE_NAME};
use crate::{fsio, update};

/// The GUI program; the service runs it as `tailpipe.exe service-run --config <file>`.
pub const GUI_EXE: &str = "tailpipe.exe";
/// The command line tool, installed next to the GUI when it is found next to the installer.
pub const CLI_EXE: &str = "tailpipe-cli.exe";
const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Tailpipe";

/// What the setup screen chose.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub psk: String,
    /// Share a folder with other machines (installs the service); `None` = only send/receive.
    pub share: Option<Share>,
    pub desktop_shortcut: bool,
    /// Updating an installed copy: keep its config.
    pub update: bool,
    pub transfer: Option<TransferConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Share {
    pub root: String,
    pub allow_push: bool,
    pub allow_pull: bool,
}

/// Where everything goes.
#[derive(Debug, Clone)]
pub struct Layout {
    pub program_dir: PathBuf,
    pub data_dir: PathBuf,
    pub start_menu_lnk: PathBuf,
    pub desktop_lnk: PathBuf,
    /// Folder of the exe being installed.
    pub source_dir: PathBuf,
}

impl Layout {
    /// The real locations, from `ProgramFiles`, `ProgramData`, `PUBLIC` and this exe's folder.
    pub fn system() -> Layout {
        let env = |k: &str, default: &str| std::env::var_os(k).map(PathBuf::from).unwrap_or_else(|| default.into());
        let program_data = env("ProgramData", r"C:\ProgramData");
        Layout {
            program_dir: env("ProgramFiles", r"C:\Program Files").join("Tailpipe"),
            data_dir: config::program_data_dir(),
            start_menu_lnk: program_data.join(r"Microsoft\Windows\Start Menu\Programs\Tailpipe.lnk"),
            desktop_lnk: env("PUBLIC", r"C:\Users\Public").join(r"Desktop\Tailpipe.lnk"),
            source_dir: config::exe_dir().unwrap_or_default(),
        }
    }

    /// Everything below `root` (tests).
    pub fn under(root: &Path, source_dir: &Path) -> Layout {
        Layout {
            program_dir: root.join(r"Program Files\Tailpipe"),
            data_dir: root.join(r"ProgramData\Tailpipe"),
            start_menu_lnk: root.join(r"ProgramData\Microsoft\Windows\Start Menu\Programs\Tailpipe.lnk"),
            desktop_lnk: root.join(r"Users\Public\Desktop\Tailpipe.lnk"),
            source_dir: source_dir.to_path_buf(),
        }
    }

    pub fn exe(&self) -> PathBuf {
        self.program_dir.join(GUI_EXE)
    }

    pub fn config(&self) -> PathBuf {
        self.data_dir.join(config::FILE_NAME)
    }

    /// Machine paths for the signed update command, obtained independently of its caller.
    pub(crate) fn for_update() -> Result<Self> {
        use windows_sys::Win32::UI::Shell::{
            FOLDERID_CommonPrograms, FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_PublicDesktop,
        };
        Ok(Self {
            program_dir: known_folder(&FOLDERID_ProgramFiles)?.join("Tailpipe"),
            data_dir: known_folder(&FOLDERID_ProgramData)?.join("Tailpipe"),
            start_menu_lnk: known_folder(&FOLDERID_CommonPrograms)?.join("Tailpipe.lnk"),
            desktop_lnk: known_folder(&FOLDERID_PublicDesktop)?.join("Tailpipe.lnk"),
            source_dir: PathBuf::new(),
        })
    }
}

pub(crate) fn known_folder(id: &windows_sys::core::GUID) -> Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath};
    let mut output = std::ptr::null_mut();
    // SAFETY: Windows fills `output` with a NUL-terminated string owned by the caller.
    unsafe {
        let status = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY as u32, std::ptr::null_mut(), &mut output);
        let path = (!output.is_null()).then(|| {
            let len = (0..).take_while(|&i| *output.add(i) != 0).count();
            let path = PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(output, len)));
            CoTaskMemFree(output.cast());
            path
        });
        path.filter(|_| status >= 0).with_context(|| format!("resolve Windows known folder ({status:#x})"))
    }
}

/// Machine-wide changes that need administrator rights.
pub trait System {
    /// `false` = was not installed.
    fn remove_service(&mut self, name: &str) -> Result<bool>;
    /// Ok when the service is not installed or already stopped.
    fn stop_service(&mut self, name: &str) -> Result<()>;
    /// Ask the service to stop only if no other PC uses it ([`service::request_stop_if_idle`]).
    fn stop_if_idle(&mut self, name: &str) -> Result<IdleStop>;
    /// Wait for a service that accepted a stop to be stopped.
    fn wait_stopped(&mut self, name: &str) -> Result<()>;
    /// ESTABLISHED TCP connections of the running service's process (0 = not running).
    fn service_connections(&mut self, name: &str) -> Result<usize>;
    /// Create, or update an existing, Tailpipe service running `exe` with `config`.
    fn install_service(&mut self, exe: &Path, config: &Path) -> Result<()>;
    fn start_service(&mut self, name: &str) -> Result<()>;
    /// The Tailpipe firewall rule for `exe` on TCP `port`, from Tailscale addresses only.
    fn firewall_add(&mut self, exe: &Path, port: u16) -> Result<()>;
    fn firewall_delete(&mut self, rule: &str);
    fn register_uninstall(&mut self, info: &UninstallInfo) -> Result<()>;
    fn unregister_uninstall(&mut self) -> Result<()>;
    /// Make `dir` a folder only administrators can change, repairing a trusted one in place (see
    /// [`crate::acl::secure_dir`]). Fails instead of moving `dir` aside when a path in `keep`
    /// (the shared folder) is inside it.
    fn secure_dir(&mut self, dir: &Path, keep: &[PathBuf]) -> Result<Secured>;
    fn write_config(&mut self, path: &Path, data: &[u8]) -> Result<()> {
        config::write_atomic(path, data)
    }
    /// The service `name` is installed.
    fn service_installed(&mut self, name: &str) -> Result<bool>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallInfo {
    pub exe: PathBuf,
    pub version: String,
    pub size_kb: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Report {
    /// The old `tsft` service was found and removed.
    pub legacy_removed: bool,
    pub notes: Vec<String>,
}

/// The installed copy, from the uninstall registry key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub exe: PathBuf,
    pub version: String,
}

/// The real machine: the Windows service manager, `netsh` and the registry.
pub struct WinSystem;

impl System for WinSystem {
    fn stop_if_idle(&mut self, name: &str) -> Result<IdleStop> {
        service::request_stop_if_idle(name, Duration::from_secs(20))
    }
    fn wait_stopped(&mut self, name: &str) -> Result<()> {
        service::wait_stopped(name, Duration::from_secs(20))
    }
    fn service_connections(&mut self, name: &str) -> Result<usize> {
        service::service_connections(name)
    }
    fn remove_service(&mut self, name: &str) -> Result<bool> {
        service::remove_service(name)
    }
    fn stop_service(&mut self, name: &str) -> Result<()> {
        service::stop_service(name, Duration::from_secs(20))
    }
    fn install_service(&mut self, exe: &Path, config: &Path) -> Result<()> {
        service::install_service(exe, vec!["service-run".into(), "--config".into(), config.into()])
    }
    fn start_service(&mut self, name: &str) -> Result<()> {
        service::start_service(name)
    }
    fn firewall_add(&mut self, exe: &Path, port: u16) -> Result<()> {
        service::firewall_add(FIREWALL_RULE, exe, port)
    }
    fn firewall_delete(&mut self, rule: &str) {
        service::firewall_delete(rule)
    }
    fn register_uninstall(&mut self, info: &UninstallInfo) -> Result<()> {
        use winreg::RegKey;
        use winreg::enums::HKEY_LOCAL_MACHINE;
        let (key, _) = RegKey::predef(HKEY_LOCAL_MACHINE)
            .create_subkey(UNINSTALL_KEY)
            .context("register Tailpipe in Installed apps")?;
        let exe = info.exe.display().to_string();
        let dir = info.exe.parent().map(|d| d.display().to_string()).unwrap_or_default();
        key.set_value("DisplayName", &"Tailpipe")?;
        key.set_value("DisplayVersion", &info.version)?;
        key.set_value("Publisher", &"Tailpipe")?;
        key.set_value("DisplayIcon", &format!("{exe},0"))?;
        key.set_value("InstallLocation", &dir)?;
        key.set_value("EstimatedSize", &info.size_kb)?;
        key.set_value("UninstallString", &format!("\"{exe}\" admin uninstall"))?;
        key.set_value("NoModify", &1u32)?;
        key.set_value("NoRepair", &1u32)?;
        Ok(())
    }
    fn unregister_uninstall(&mut self) -> Result<()> {
        use winreg::RegKey;
        use winreg::enums::HKEY_LOCAL_MACHINE;
        match RegKey::predef(HKEY_LOCAL_MACHINE).delete_subkey_all(UNINSTALL_KEY) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).context("remove the Installed apps entry"),
            _ => Ok(()),
        }
    }
    fn secure_dir(&mut self, dir: &Path, keep: &[PathBuf]) -> Result<Secured> {
        crate::acl::secure_dir(
            dir,
            crate::acl::DATA_DIR_SDDL,
            crate::acl::DATA_FILE_SDDL,
            &crate::acl::Trust::system(),
            &DATA_FILES,
            keep,
        )
    }
    fn write_config(&mut self, path: &Path, data: &[u8]) -> Result<()> {
        config::write_atomic_with(path, data, crate::acl::create_data_file)
    }
    fn service_installed(&mut self, name: &str) -> Result<bool> {
        service::exists(name)
    }
}

/// `base` with the plan's answers (key, shared folder and its permissions, transfer settings).
pub fn plan_config(plan: &Plan, base: Config) -> Config {
    let mut cfg = base;
    cfg.psk = plan.psk.trim().to_string();
    if let Some(s) = &plan.share {
        cfg.server.root = s.root.clone();
        cfg.server.allow_push = s.allow_push;
        cfg.server.allow_pull = s.allow_pull;
    }
    if let Some(t) = &plan.transfer {
        cfg.transfer = t.clone();
    }
    cfg
}

/// The config file for `plan`, from the defaults.
pub fn render_config(plan: &Plan) -> Result<String> {
    render(&plan_config(plan, Config::default()))
}

fn render(cfg: &Config) -> Result<String> {
    toml::to_string_pretty(cfg).context("write the settings as TOML")
}

/// The report lines for what securing the data folder did.
fn secured_notes(dir: &Path, s: &Secured) -> Vec<String> {
    match s {
        Secured::Ready => vec![],
        Secured::Repaired { removed } => {
            let mut v = vec![format!(
                "{}의 권한을 관리자만 바꿀 수 있도록 그 자리에서 고쳤습니다. 설정과 다른 파일은 그대로 두었습니다.",
                dir.display()
            )];
            if !removed.is_empty() {
                let names: Vec<String> = removed.iter().map(|p| p.display().to_string()).collect();
                v.push(format!("안전하지 않은 설치 파일을 지우거나 옮겼습니다: {}", names.join(", ")));
            }
            v
        }
        Secured::MovedAside(aside) => vec![format!(
            "{}의 소유자나 형식이 안전하지 않아 {}(으)로 옮기고 새로 만들었습니다. \
             옮긴 폴더의 내용은 그대로 있으니 필요한 파일이 있는지 확인해 주십시오.",
            dir.display(),
            aside.display()
        )],
    }
}

/// Shared folders that must not be moved with the data folder: `roots` and the one in `config`.
fn share_roots<'a>(config: &Path, roots: impl IntoIterator<Item = &'a str>) -> Vec<PathBuf> {
    let kept = Config::load(config).ok().map(|c| c.server.root);
    roots
        .into_iter()
        .map(str::to_string)
        .chain(kept)
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .map(PathBuf::from)
        .collect()
}

const FIREWALL_NOTE: &str = "방화벽 규칙을 추가하지 못해 다른 컴퓨터가 이 PC에 접속하지 못할 수 있습니다";

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The name of a [`ProgramStage`] in the program folder: this prefix and 32 lowercase hex digits.
const STAGE_PREFIX: &str = ".tailpipe-update-";

/// Every replacement is ready and flushed before the installed paths are touched. The folder
/// is removed when this is dropped, unless it was only borrowed (`false`).
struct ProgramStage(PathBuf, bool);

impl ProgramStage {
    fn new(dir: &Path, private: bool) -> Result<Self> {
        let path = dir.join(format!("{STAGE_PREFIX}{}", update::stage_suffix()?));
        if private {
            crate::acl::create_update_dir(&path)?;
        } else {
            fs::create_dir(&path)?;
        }
        Ok(Self(path, true))
    }

    /// A stage another process made and removes.
    fn borrowed(path: &Path) -> Self {
        Self(path.to_path_buf(), false)
    }

    fn copy(&self, source: &Path, name: &str, private: bool) -> Result<()> {
        let destination = self.0.join(name);
        let mut out =
            if private { crate::acl::create_data_file(&destination)? } else { File::create_new(&destination)? };
        let mut input = File::open(source).with_context(|| format!("open {}", source.display()))?;
        std::io::copy(&mut input, &mut out).with_context(|| format!("copy {}", source.display()))?;
        out.sync_all().with_context(|| format!("flush {}", destination.display()))
    }
}

impl Drop for ProgramStage {
    fn drop(&mut self) {
        if self.1 {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

/// The lock file of an installer in `dir`. Uninstall removes one left behind.
const INSTALL_LOCK: &str = ".tailpipe-install.lock";

/// Hold [`INSTALL_LOCK`] in `dir` while installing. The exclusive share mode is the lock, not
/// the file's existence: a file left by a power loss is opened again, and deleted on close.
fn install_lock(dir: &Path) -> Result<File> {
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT};
    OpenOptions::new()
        .write(true)
        .access_mode(GENERIC_WRITE | DELETE)
        .share_mode(0)
        .create(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir.join(INSTALL_LOCK))
        .with_context(|| format!("lock {} for installation", dir.display()))
}

pub(crate) fn protected_program_dir(dir: &Path, create: bool) -> Result<(File, File)> {
    let parent = dir.parent().context("missing Program Files folder")?;
    let parent = crate::acl::hold_program_path(parent, true)?;
    if create {
        match fs::create_dir(dir) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => {
                return Err(e).context("create the Tailpipe program folder");
            }
            _ => {}
        }
    }
    Ok((parent, crate::acl::hold_program_path(dir, true)?))
}

pub(crate) fn install_cli_executable(source: &Path, layout: &Layout) -> Result<PathBuf> {
    let _dirs = protected_program_dir(&layout.program_dir, true)?;
    let _lock = install_lock(&layout.program_dir)?;
    let stage = ProgramStage::new(&layout.program_dir, true)?;
    let dst = layout.program_dir.join(CLI_EXE);
    if same_file(source, &dst) {
        crate::acl::hold_program_path(&dst, false)?;
    } else {
        stage.copy(source, CLI_EXE, true)?;
        replace_programs(&stage, &layout.program_dir, &[CLI_EXE], publish_program)?;
    }
    Ok(dst)
}

fn publish_program(from: &Path, to: &Path) -> std::io::Result<()> {
    fsio::retry_replace_within(to, PROGRAM_RETRY, || fsio::publish_new_file(from, to))
}

/// How long moving a program keeps trying while something holds it: an antivirus scanner can
/// hold a program it has just seen written for seconds.
const PROGRAM_RETRY: Duration = Duration::from_secs(10);

/// A program that [`replace_programs`] put in place.
#[derive(Debug)]
struct Replaced {
    path: PathBuf,
    staged: PathBuf,
    backup: PathBuf,
    /// An original was saved at `backup`.
    moved: bool,
    published: bool,
}

impl Replaced {
    /// Put the replacement back in the stage and the original back in place.
    fn restore(&self) -> std::io::Result<()> {
        if self.published {
            publish_program(&self.path, &self.staged)?;
        }
        if self.moved {
            publish_program(&self.backup, &self.path)?;
        }
        Ok(())
    }
}

/// Undo [`replace_programs`], last first. `Err` names the files that could not be restored.
fn restore_programs(programs: &[Replaced]) -> std::result::Result<(), String> {
    let failed: Vec<String> = programs
        .iter()
        .rev()
        .filter_map(|p| p.restore().err().map(|e| format!("{}: {e}", p.backup.display())))
        .collect();
    if failed.is_empty() { Ok(()) } else { Err(failed.join(", ")) }
}

/// Save both originals (as `<name>.old`) before publishing the replacements. Restore the
/// originals on failure. On success the replaced programs are returned, to undo a later
/// failure with [`restore_programs`].
fn replace_programs(
    stage: &ProgramStage,
    program_dir: &Path,
    names: &[&str],
    publish: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<Vec<Replaced>> {
    let mut programs: Vec<_> = names
        .iter()
        .map(|name| Replaced {
            path: program_dir.join(name),
            staged: stage.0.join(name),
            backup: program_dir.join(format!("{name}.old")),
            moved: false,
            published: false,
        })
        .collect();
    let result = (|| {
        for p in &mut programs {
            match fs::symlink_metadata(&p.path) {
                Ok(md) => {
                    ensure!(
                        md.is_file() && md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                        "refusing to replace {}",
                        p.path.display()
                    );
                    fsio::retry_replace_within(&p.backup, PROGRAM_RETRY, || fsio::replace_file(&p.path, &p.backup))
                        .with_context(|| format!("save {}", p.path.display()))?;
                    p.moved = true;
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("read {}", p.path.display())),
            }
        }
        for p in &mut programs {
            publish(&p.staged, &p.path).with_context(|| format!("publish {}", p.path.display()))?;
            p.published = true;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(programs),
        Err(error) => match restore_programs(&programs) {
            Ok(()) => Err(error),
            Err(failed) => Err(error).context(format!("rollback failed; check {failed}")),
        },
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn write_shortcut(lnk: &Path, target: &Path) -> Result<()> {
    if let Some(dir) = lnk.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let link = mslnk::ShellLink::new(target).map_err(|e| anyhow!("{e:?}"))?;
    link.create_lnk(lnk).map_err(|e| anyhow!("{e:?}"))
}

fn dir_size_kb(dir: &Path) -> u32 {
    let bytes: u64 = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum())
        .unwrap_or(0);
    (bytes / 1024).min(u32::MAX as u64) as u32
}

pub fn run_install(plan: &Plan, layout: &Layout, sys: &mut dyn System) -> Result<Report> {
    run_install_from_source(plan, layout, sys, false)
}

fn run_install_from_source(plan: &Plan, layout: &Layout, sys: &mut dyn System, private: bool) -> Result<Report> {
    fs::create_dir_all(&layout.program_dir).with_context(|| format!("create {}", layout.program_dir.display()))?;
    let _lock = install_lock(&layout.program_dir)?;
    let stage = ProgramStage::new(&layout.program_dir, private)?;
    let mut names = Vec::new();
    // Publish the GUI last so a new launch sees the matching CLI in place.
    for name in [CLI_EXE, GUI_EXE] {
        let (src, dst) = (layout.source_dir.join(name), layout.program_dir.join(name));
        if !src.is_file() {
            if name == GUI_EXE {
                bail!("{} not found", src.display());
            }
            continue;
        }
        if same_file(&src, &dst) {
            if private {
                crate::acl::hold_program_path(&dst, false)?;
            }
        } else {
            stage.copy(&src, name, private)?;
            names.push(name);
        }
    }
    install_prepared(plan, layout, sys, &stage, &names, env!("CARGO_PKG_VERSION"))
}

/// What [`install_steps`] changed so far, for [`install_prepared`] to undo on failure.
#[derive(Default)]
struct Undo {
    /// The sharing service was running and a stop was sent: start it again.
    restart: bool,
    /// The new service was started (or a start was tried): stop it before putting the old
    /// programs back.
    started: bool,
    /// The programs an update replaced: put the old ones back.
    replaced: Vec<Replaced>,
}

/// Install the staged `names` with `plan`. An update that fails after it stopped the sharing
/// service leaves the PC as it was: the old programs in place (if they were replaced) and the
/// old service started again, so the same update can be tried again.
///
/// The old service is started with the registration the failed attempt left; that is the same
/// command line in every release so far. A release that changes the service's registration must
/// restore the old one here.
fn install_prepared(
    plan: &Plan,
    layout: &Layout,
    sys: &mut dyn System,
    stage: &ProgramStage,
    names: &[&str],
    version: &str,
) -> Result<Report> {
    let mut undo = Undo::default();
    let error = match install_steps(plan, layout, sys, stage, names, version, &mut undo) {
        Ok(report) => return Ok(report),
        Err(error) => error,
    };
    let mut failed = Vec::new();
    if undo.started
        && let Err(e) = sys.stop_service(SERVICE_NAME)
    {
        failed.push(format!("failed to stop the new service: {e:#}"));
    }
    if let Err(e) = restore_programs(&undo.replaced) {
        failed.push(format!("could not put the previous programs back; check {e}"));
    }
    if undo.restart
        && let Err(e) = sys.start_service(SERVICE_NAME)
    {
        failed.push(format!("failed to restart the previous service: {e:#}"));
    }
    if failed.is_empty() { Err(error) } else { Err(error).context(failed.join("; ")) }
}

/// Stop the sharing service for an update unless another PC uses it. A service that does not
/// start stopping on the idle stop (0.3.0 ignores it) is stopped only if its process has no
/// TCP connection.
/// `undo.restart` is set as soon as a stop was sent, even if waiting for it then fails.
fn stop_for_update(sys: &mut dyn System, undo: &mut Undo) -> Result<()> {
    match sys.stop_if_idle(SERVICE_NAME)? {
        IdleStop::NotRunning => Ok(()),
        IdleStop::Busy => bail!(service::BUSY_FOR_UPDATE),
        IdleStop::Accepted => {
            undo.restart = true;
            sys.wait_stopped(SERVICE_NAME)
        }
        IdleStop::Unsupported => {
            let connections = sys
                .service_connections(SERVICE_NAME)
                .context("공유 서비스가 사용 중인지 확인하지 못해 업데이트하지 않았습니다")?;
            if connections > 0 {
                log::info!("the old sharing service has {connections} connection(s): update refused");
                bail!(service::BUSY_FOR_UPDATE);
            }
            undo.restart = true;
            sys.stop_service(SERVICE_NAME)
        }
    }
}

fn install_steps(
    plan: &Plan,
    layout: &Layout,
    sys: &mut dyn System,
    stage: &ProgramStage,
    names: &[&str],
    version: &str,
    undo: &mut Undo,
) -> Result<Report> {
    // An update keeps the service as the machine has it, whatever the window thought.
    let keep_service = plan.update && sys.service_installed(SERVICE_NAME)?;
    let serve = if plan.update { keep_service } else { plan.share.is_some() };
    let config = layout.config();
    if keep_service {
        Config::load(&config)?;
    }
    let mut report = Report::default();
    if plan.update {
        stop_for_update(sys, undo)?;
    } else {
        retire_legacy_service(sys, &mut report)?;
        sys.stop_service(SERVICE_NAME)?;
    }
    // Finish the config preparation before committing either executable.
    let keep = share_roots(&config, plan.share.as_ref().map(|s| s.root.as_str()));
    let secured = sys.secure_dir(&layout.data_dir, &keep)?;
    report.notes.extend(secured_notes(&layout.data_dir, &secured));
    if !(plan.update && config.exists()) {
        let base = Config::load(&config).unwrap_or_default();
        sys.write_config(&config, render(&plan_config(plan, base))?.as_bytes())?;
    }
    let port = if serve { Some(Config::load(&config)?.port) } else { None };
    if plan.update {
        retire_legacy_service(sys, &mut report)?;
    }
    let replaced = replace_programs(stage, &layout.program_dir, names, publish_program)?;
    if plan.update {
        undo.replaced = replaced;
    }
    // 5. Shortcuts: not worth failing the install over.
    let exe = layout.exe();
    if let Err(e) = write_shortcut(&layout.start_menu_lnk, &exe) {
        report.notes.push(format!("시작 메뉴 바로가기를 만들지 못했습니다: {e:#}"));
    }
    let desktop = if plan.desktop_shortcut {
        write_shortcut(&layout.desktop_lnk, &exe)
    } else if plan.update {
        Ok(()) // an update does not take away a shortcut
    } else {
        remove_if_present(&layout.desktop_lnk)
    };
    if let Err(e) = desktop {
        report.notes.push(format!("바탕 화면 바로가기를 바꾸지 못했습니다: {e:#}"));
    }
    // 6. Installed apps. An update writes its version last, once the new service runs: an
    //    update rolled back must still show the old version, or trying it again is refused.
    let info = UninstallInfo { exe: exe.clone(), version: version.into(), size_kb: dir_size_kb(&layout.program_dir) };
    if !plan.update {
        sys.register_uninstall(&info)?;
    }
    // 7. The service serves the shared folder. An update leaves it as it was: reinstalled and
    //    started if it exists, absent if it is absent.
    if let Some(port) = port {
        sys.install_service(&exe, &config)?;
        if let Err(e) = sys.firewall_add(&exe, port) {
            report.notes.push(format!("{FIREWALL_NOTE}: {e:#}"));
        }
        undo.started = plan.update;
        sys.start_service(SERVICE_NAME)?;
    } else if !plan.update {
        sys.remove_service(SERVICE_NAME)?;
        sys.firewall_delete(FIREWALL_RULE);
    }
    if plan.update {
        sys.register_uninstall(&info)?;
    }
    Ok(report)
}

fn retire_legacy_service(sys: &mut dyn System, report: &mut Report) -> Result<()> {
    report.legacy_removed = sys.remove_service(LEGACY_SERVICE)?;
    sys.firewall_delete(LEGACY_RULE);
    if report.legacy_removed {
        report.notes.push(format!("이전 `{LEGACY_SERVICE}` 서비스를 제거했습니다."));
    }
    Ok(())
}

/// A CLI installation imports its selected config once. LocalSystem subsequently opens only
/// the protected machine copy, even if the original was in a user's Downloads directory.
fn import_service_config(source: &Path, layout: &Layout, sys: &mut dyn System) -> Result<(Config, Vec<String>)> {
    let selected = Config::load(source)?;
    if selected.server.root.trim().is_empty() {
        bail!("set server.root in {} before installing the service", source.display());
    }
    let config = layout.config();
    let selected_machine_config = same_file(source, &config);
    let mut keep = share_roots(&config, [selected.server.root.as_str()]);
    keep.push(source.to_path_buf());
    let secured = sys.secure_dir(&layout.data_dir, &keep)?;
    let notes = secured_notes(&layout.data_dir, &secured);
    if selected_machine_config {
        // Security repair can quarantine the original machine file. Read the protected path again.
        let secured_config = Config::load(&config)?;
        ensure!(!secured_config.server.root.trim().is_empty(), "set server.root in {}", config.display());
        return Ok((secured_config, notes));
    }
    sys.write_config(&config, render(&selected)?.as_bytes())?;
    Ok((selected, notes))
}

pub fn prepare_cli_service(source_config: &Path) -> Result<(PathBuf, PathBuf, Config, Vec<String>)> {
    anyhow::ensure!(crate::elevate::is_elevated(), "service install requires administrator rights");
    let layout = Layout::for_update()?;
    let (cfg, notes) = import_service_config(source_config, &layout, &mut WinSystem)?;
    let executable = install_cli_executable(&std::env::current_exe()?, &layout)?;
    Ok((executable, layout.config(), cfg, notes))
}

/// The files of the data folder that the installer and the service own.
const DATA_FILES: [&str; 4] = [config::FILE_NAME, "tailpipe.toml.new", "tailpipe.log", "tailpipe.log.old"];
const PROGRAM_FILES: [&str; 5] = [GUI_EXE, CLI_EXE, "tailpipe.exe.old", "tailpipe-cli.exe.old", INSTALL_LOCK];

#[derive(Debug, Default)]
pub struct UninstallReport {
    kept_data: bool,
    program: FolderCleanup,
}

#[derive(Debug, Default)]
struct FolderCleanup {
    kept: bool,
    waiting: Vec<&'static str>,
}

/// Remove installer artifacts and report folders with retained files. A running program can be
/// cleaned up after this process exits.
pub fn run_uninstall(layout: &Layout, sys: &mut dyn System, delete_config: bool) -> Result<UninstallReport> {
    sys.remove_service(SERVICE_NAME)?;
    sys.firewall_delete(FIREWALL_RULE);
    remove_if_present(&layout.start_menu_lnk)?;
    remove_if_present(&layout.desktop_lnk)?;
    let kept_data = delete_config && clean_folder(&layout.data_dir, InstallFolder::Data)?.kept;
    let program = clean_folder(&layout.program_dir, InstallFolder::Program)?;
    sys.unregister_uninstall()?;
    Ok(UninstallReport { kept_data, program })
}

#[derive(Clone, Copy)]
enum InstallFolder {
    Data,
    Program,
}

fn clean_folder(dir: &Path, folder: InstallFolder) -> Result<FolderCleanup> {
    let artifacts: &[&str] = match folder {
        InstallFolder::Data => &DATA_FILES,
        InstallFolder::Program => &PROGRAM_FILES,
    };
    let mut cleanup = FolderCleanup::default();
    let held = match crate::acl::hold_plain_dir(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(cleanup),
        other => other.with_context(|| format!("inspect {}", dir.display()))?,
    };
    let Some(held) = held else {
        cleanup.kept = true;
        return Ok(cleanup);
    };
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let file_name = entry.file_name();
        let name = artifacts.iter().copied().find(|n| file_name.eq_ignore_ascii_case(n));
        let temp_config = matches!(folder, InstallFolder::Data) && config::is_temp_config_name(&file_name);
        if name.is_none() && !temp_config {
            cleanup.kept = true;
            continue;
        }
        let p = entry.path();
        let md = match std::fs::symlink_metadata(&p) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            other => other.with_context(|| format!("inspect {}", p.display()))?,
        };
        if !md.is_file() || md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            cleanup.kept = true;
            continue;
        }
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) if matches!(folder, InstallFolder::Program) && matches!(e.raw_os_error(), Some(5 | 32 | 33)) => {
                cleanup.waiting.push(name.expect("program artifacts have fixed names"));
            }
            Err(e) => return Err(e).with_context(|| format!("remove {}", p.display())),
        }
    }
    drop(held);
    if !cleanup.kept && cleanup.waiting.is_empty() {
        match std::fs::remove_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => cleanup.kept = true,
            Err(e) => return Err(e).with_context(|| format!("remove {}", dir.display())),
        }
    }
    Ok(cleanup)
}

/// Write `text` as the installed config, then run the service (share) or remove it.
/// `Ok` carries notes for the user (a firewall rule that could not be added, say).
pub fn apply_config(text: &str, share: bool, layout: &Layout, sys: &mut dyn System) -> Result<Vec<String>> {
    let cfg: Config = toml::from_str(text).context("the settings are not a valid config")?;
    cfg.validate()?;
    if share && cfg.server.root.trim().is_empty() {
        bail!("choose a folder to share");
    }
    let mut notes = Vec::new();
    let keep = share_roots(&layout.config(), [cfg.server.root.as_str()]);
    sys.stop_service(SERVICE_NAME)?;
    let secured = sys.secure_dir(&layout.data_dir, &keep)?;
    notes.extend(secured_notes(&layout.data_dir, &secured));
    let config = layout.config();
    sys.write_config(&config, text.as_bytes())?;
    if share {
        let exe = layout.exe();
        sys.install_service(&exe, &config)?;
        if let Err(e) = sys.firewall_add(&exe, cfg.port) {
            notes.push(format!("{FIREWALL_NOTE}: {e:#}"));
        }
        sys.start_service(SERVICE_NAME)?;
    } else {
        sys.remove_service(SERVICE_NAME)?;
        sys.firewall_delete(FIREWALL_RULE);
    }
    Ok(notes)
}

/// The config of the old `tsft` service and where it is, to carry its key and shared folder over.
pub fn legacy_import() -> Option<(PathBuf, Config)> {
    let args = service::service_args(LEGACY_SERVICE)?;
    let path = config_arg(&args)?;
    let cfg = Config::load(&path).ok()?;
    Some((path, cfg))
}

/// The value after `--config` in a service command line.
pub fn config_arg(args: &[OsString]) -> Option<PathBuf> {
    let i = args.iter().position(|a| a == "--config")?;
    args.get(i + 1).map(PathBuf::from)
}

/// The installed copy, if the Installed apps entry points at an existing program.
pub fn installed() -> Option<Installed> {
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;
    let key = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(UNINSTALL_KEY).ok()?;
    let dir: String = key.get_value("InstallLocation").ok()?;
    let version: String = key.get_value("DisplayVersion").unwrap_or_default();
    let exe = PathBuf::from(dir).join(GUI_EXE);
    exe.is_file().then_some(Installed { exe, version })
}

pub use crate::update::version_newer;

fn open_update_source(dir: &Path) -> Result<Vec<File>> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    ensure!(
        dir.is_absolute()
            && matches!(dir.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
        "expected a local update folder"
    );
    ensure!(!dir.components().any(|c| c == Component::ParentDir), "invalid update folder");
    let mut ancestors: Vec<_> = dir.ancestors().collect();
    ancestors.reverse();
    let drive: Vec<_> = ancestors[0].as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: `drive` is a NUL-terminated absolute drive root. 3 is DRIVE_FIXED.
    ensure!(unsafe { GetDriveTypeW(drive.as_ptr()) } == 3, "expected a local disk for the downloaded update");
    ancestors
        .into_iter()
        .map(|path| {
            crate::acl::hold_update_source_dir(path)
                .with_context(|| format!("open {}", path.display()))?
                .with_context(|| format!("invalid update folder {}", path.display()))
        })
        .collect()
}

fn open_update_file(dir: &Path, name: &str) -> Result<File> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    let path = dir.join(name);
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let md = file.metadata()?;
    ensure!(
        md.is_file() && md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "invalid update file {}",
        path.display()
    );
    Ok(file)
}

fn verify_staged_update(
    source: &Path,
    stage: &ProgramStage,
    key: &[u8; 32],
    current: &str,
    create: impl Fn(&Path) -> std::io::Result<File>,
) -> Result<String> {
    let read_small = |name| -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        open_update_file(source, name)?.take(update::MAX_MANIFEST + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= update::MAX_MANIFEST, "{name} is too large");
        Ok(bytes)
    };
    let manifest = read_small(update::MANIFEST)?;
    let signature = read_small(update::SIGNATURE)?;
    let manifest = update::verify(key, &manifest, std::str::from_utf8(&signature)?)?;
    ensure!(
        version_newer(&manifest.version, current),
        "the signed update is already installed or older than {current}"
    );
    ensure!(manifest.files.len() == update::FILES.len(), "the signed update must include both executables");
    for f in &manifest.files {
        let input = open_update_file(source, &f.name)?;
        let path = stage.0.join(&f.name);
        let mut out = create(&path).with_context(|| format!("stage {}", f.name))?;
        let bytes = std::io::copy(&mut input.take(f.size + 1), &mut out)?;
        ensure!(bytes == f.size, "{} does not match its signed size", f.name);
        out.sync_all()?;
        drop(out);
        let mut hash = Sha256::new();
        let bytes = std::io::copy(&mut File::open(path)?, &mut hash)?;
        ensure!(
            bytes == f.size && hex::encode(hash.finalize()) == f.sha256,
            "{} does not match its signed SHA-256",
            f.name
        );
    }
    Ok(manifest.version)
}

fn run_signed_update(source: &Path) -> Result<Report> {
    ensure!(crate::elevate::is_elevated(), "업데이트하려면 관리자 권한이 필요합니다.");
    let layout = Layout::for_update()?;
    let _dirs = protected_program_dir(&layout.program_dir, false)?;
    let exe = layout.exe();
    let installed_exe = crate::acl::hold_program_path(&exe, false)?;
    ensure!(same_file(&std::env::current_exe()?, &exe), "업데이트는 설치된 Tailpipe에서 실행해야 합니다.");
    let _lock = install_lock(&layout.program_dir)?;
    let source_dirs = open_update_source(source)?;
    let stage = ProgramStage::new(&layout.program_dir, true)?;
    let build = env!("CARGO_PKG_VERSION");
    let current = installed()
        .filter(|i| same_file(&i.exe, &exe) && version_newer(&i.version, build))
        .map_or_else(|| build.into(), |i| i.version);
    let version = verify_staged_update(source, &stage, &update::RELEASE_KEY, &current, crate::acl::create_data_file)?;
    drop(source_dirs);
    drop(installed_exe);
    // The new version knows its own install steps: run it from the protected stage. It works
    // under this process's install lock and leaves the stage to this process to remove.
    log::info!("installing the verified update {version} with its own installer");
    relay_staged_install(&stage.0, |exe, args| {
        std::process::Command::new(exe).args(args).status().map(|s| s.code().unwrap_or(-1))
    })
}

/// Where `admin install-staged` leaves its [`AdminResult`] in the stage.
fn staged_result(stage: &Path) -> PathBuf {
    result_path(&stage.join("install"))
}

/// Run `admin install-staged --stage <stage>` with the staged, verified `tailpipe.exe` (`run`
/// starts it and waits, returning its exit code) and relay what it reports.
fn relay_staged_install(stage: &Path, run: impl FnOnce(&Path, &[OsString]) -> std::io::Result<i32>) -> Result<Report> {
    let result = staged_result(stage);
    config::remove_any(&result)?;
    let exe = stage.join(GUI_EXE);
    let args: Vec<OsString> = vec!["admin".into(), "install-staged".into(), "--stage".into(), stage.into()];
    let code = run(&exe, &args).with_context(|| format!("run {}", exe.display()))?;
    let text = match fs::read_to_string(&result) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            bail!("새 버전의 설치 단계가 결과를 남기지 않고 끝났습니다 (종료 코드 {code}).")
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", result.display())),
    };
    let r: AdminResult = serde_json::from_str(&text).context("read the new version's install result")?;
    if r.ok {
        Ok(Report { legacy_removed: false, notes: r.notes })
    } else {
        Err(anyhow!(r.error.unwrap_or_else(|| format!("the install failed (exit code {code})"))))
    }
}

/// The stage `admin install-staged` was given must be one an installer made: a
/// [`STAGE_PREFIX`] folder directly in `program_dir`, holding both programs, and `exe` (the
/// running program) must be its `tailpipe.exe`.
fn check_stage(stage: &Path, program_dir: &Path, exe: &Path) -> Result<()> {
    let refused = || format!("{} is not an update stage of {}", stage.display(), program_dir.display());
    let name = stage.file_name().and_then(|n| n.to_str()).with_context(refused)?;
    let suffix = name.strip_prefix(STAGE_PREFIX).with_context(refused)?;
    ensure!(
        stage.is_absolute()
            && suffix.len() == 32
            && suffix.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            && stage.parent().is_some_and(|parent| same_file(parent, program_dir)),
        refused()
    );
    let md = fs::symlink_metadata(stage).with_context(refused)?;
    ensure!(md.is_dir() && md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0, refused());
    ensure!(same_file(exe, &stage.join(GUI_EXE)), "install-staged must run from the stage's {GUI_EXE}");
    for name in [GUI_EXE, CLI_EXE] {
        let md = fs::symlink_metadata(stage.join(name)).with_context(|| format!("{name} is not staged"))?;
        ensure!(md.is_file() && md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0, "{name} is not staged");
    }
    Ok(())
}

/// Install the verified pair in `stage` as an update ([`install_prepared`]). The stage stays:
/// the installer that made it removes it.
fn install_staged(plan: &Plan, layout: &Layout, sys: &mut dyn System, stage: &Path, version: &str) -> Result<Report> {
    ensure!(plan.update, "install-staged only updates an installed copy");
    install_prepared(plan, layout, sys, &ProgramStage::borrowed(stage), &[CLI_EXE, GUI_EXE], version)
}

/// `admin install-staged`, elevated, in the new program. `Err` = the stage was refused and no
/// result is written; `Ok` carries the install's own outcome, for [`staged_result`].
fn run_staged_install(stage: &Path) -> Result<Result<Report>> {
    ensure!(crate::elevate::is_elevated(), "install-staged needs administrator rights");
    let layout = Layout::for_update()?;
    let _dirs = protected_program_dir(&layout.program_dir, false)?;
    // Only administrators can change the stage, and it stays where it is while installing.
    let _stage = crate::acl::hold_program_path(stage, true)?;
    check_stage(stage, &layout.program_dir, &std::env::current_exe()?)?;
    Ok((|| {
        let plan = crate::gui::setup::update_plan(&layout.config(), &layout.desktop_lnk).map_err(|e| anyhow!(e))?;
        install_staged(&plan, &layout, &mut WinSystem, stage, env!("CARGO_PKG_VERSION"))
    })())
}

/// `<input>.result.json`: where `admin` commands leave their [`AdminResult`].
pub fn result_path(input: &Path) -> PathBuf {
    let mut s = input.as_os_str().to_owned();
    s.push(".result.json");
    PathBuf::from(s)
}

/// Outcome of an `admin` command, for the GUI that started it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminResult {
    pub ok: bool,
    pub error: Option<String>,
    pub notes: Vec<String>,
}

/// Retry deleting in-use binaries for about a minute while the uninstall process exits.
fn self_delete_script(dir: &Path, cleanup: &FolderCleanup) -> Result<Option<String>> {
    if cleanup.waiting.is_empty() {
        return Ok(None);
    }
    let d = dir.display().to_string();
    let unsafe_char =
        |c: char| matches!(c, '"' | '%' | '^' | '&' | '|' | '<' | '>' | '!' | '*' | '?') || c.is_control();
    if !dir.is_absolute() || d.chars().any(unsafe_char) {
        bail!("could not schedule cleanup in {d:?}");
    }
    let mut run = String::from("for /l %i in (1,1,60) do (\"%TAILPIPE_UNINSTALL_PING%\" -n 2 127.0.0.1 >nul");
    let mut finished = String::new();
    for &name in &cleanup.waiting {
        anyhow::ensure!(PROGRAM_FILES.contains(&name), "unexpected uninstall artifact {name}");
        // With a directory operand, even plain `del` can delete its children.
        let p = dir.join(name);
        let p = p.display();
        run += &format!(" & if not exist \"{p}\\\" del /q \"{p}\" 2>nul");
        finished += &format!("if not exist \"{p}\" ");
    }
    let remove_empty_dir =
        if cleanup.kept { String::new() } else { format!("cd /d \"{d}\\..\" & rmdir \"{d}\" 2>nul & ") };
    Ok(Some(format!("{run} & {finished}({remove_empty_dir}exit /b 0))")))
}

/// Holding the working directory keeps it in place while cleaning up.
fn schedule_self_delete(program_dir: &Path, script: &str) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let system_root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    std::process::Command::new(system_root.join(r"System32\cmd.exe"))
        .raw_arg(format!("/d /c \"{script}\""))
        .env("TAILPIPE_UNINSTALL_PING", system_root.join(r"System32\ping.exe"))
        .current_dir(program_dir)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map(|_| ())
}

fn finish_uninstall(
    layout: &Layout,
    report: &UninstallReport,
    show: impl Fn(&str),
    spawn: impl FnOnce(&Path, &str) -> std::io::Result<()>,
) {
    let script = self_delete_script(&layout.program_dir, &report.program);
    let mut text = String::from("Tailpipe를 제거했습니다.");
    for dir in [report.kept_data.then_some(&layout.data_dir), report.program.kept.then_some(&layout.program_dir)]
        .into_iter()
        .flatten()
    {
        text += &format!("\n\n다음 폴더에 남겨둔 파일이 있습니다.\n{}", dir.display());
    }
    if script.is_err() {
        text += &format!("\n\n남은 Tailpipe 실행 파일을 직접 지워 주세요.\n{}", layout.program_dir.display());
    }
    show(&text);
    if let Ok(Some(s)) = script
        && let Err(e) = spawn(&layout.program_dir, &s)
    {
        show(&format!("남은 Tailpipe 실행 파일을 지우지 못했습니다.\n{}\n{e}", layout.program_dir.display()));
    }
}

/// Yes/no question box; `true` = Yes.
pub fn ask_yes_no(title: &str, text: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONQUESTION, MB_YESNO, MessageBoxW};
    let w = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (t, c) = (w(text), w(title));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_YESNO | MB_ICONQUESTION) == IDYES }
}

pub fn show_message(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};
    let w = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (t, c) = (w(text), w(title));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    unsafe {
        MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_OK | MB_ICONINFORMATION);
    }
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).map(String::as_str)
}

fn write_result(input: &Path, res: Result<Vec<String>>) -> i32 {
    let (code, r) = match res {
        Ok(notes) => (0, AdminResult { ok: true, error: None, notes }),
        Err(e) => (1, AdminResult { ok: false, error: Some(format!("{e:#}")), notes: vec![] }),
    };
    let Ok(json) = serde_json::to_string_pretty(&r) else { return 3 };
    if write_new(&result_path(input), json.as_bytes()).is_err() {
        return 3;
    }
    code
}

/// Write `data` to a file made fresh at `path`: whatever is there (a planted file, link or
/// junction) is removed first and the file is created only if nothing is there.
fn write_new(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    config::remove_any(path)?;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(data)?;
    Ok(())
}

/// Read an `admin` command's input file and delete it right away (it may hold the key).
fn take_input(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let _ = std::fs::remove_file(path);
    Ok(text)
}

/// `tailpipe.exe admin ...`: the elevated half of the installer and the settings screen.
/// - `install --plan <json>`: [`run_install`]
/// - `update --staging <dir>`: in the installed program; verifies the signed release in `dir`,
///   copies it into a stage only administrators can change and runs `install-staged` from there
/// - `install-staged --stage <dir>`: in the staged new program; installs it as an update
///   ([`install_staged`]) and leaves an [`AdminResult`] at [`staged_result`]. Older installed
///   programs run this on the new one, so every later release must keep accepting it, with
///   these arguments and this result file.
/// - `uninstall`: elevates itself if needed, asks whether to delete the settings, [`run_uninstall`]
/// - `apply-config --file <toml> --share <0|1>`: [`apply_config`]
///
/// `install` and `apply-config` leave an [`AdminResult`] at [`result_path`] of their input.
pub fn admin_main(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("update") => {
            let Some(source) = flag(args, "--staging").map(PathBuf::from) else { return 2 };
            match run_signed_update(&source) {
                Ok(report) => {
                    if !report.notes.is_empty() {
                        show_message("Tailpipe 업데이트", &report.notes.join("\n\n"));
                    }
                    0
                }
                Err(e) => {
                    show_message("Tailpipe 업데이트", &format!("업데이트하지 못했습니다.\n\n{e:#}"));
                    1
                }
            }
        }
        Some("install-staged") => {
            let Some(stage) = flag(args, "--stage").map(PathBuf::from) else { return 2 };
            match run_staged_install(&stage) {
                Ok(res) => write_result(&stage.join("install"), res.map(|r| r.notes)),
                Err(e) => {
                    log::error!("install-staged refused {}: {e:#}", stage.display());
                    4
                }
            }
        }
        Some("install") => {
            let Some(plan_path) = flag(args, "--plan").map(PathBuf::from) else { return 2 };
            let res = (|| {
                let plan: Plan = serde_json::from_str(&take_input(&plan_path)?)?;
                let mut layout = Layout::for_update()?;
                layout.source_dir = config::exe_dir().context("find the installer's folder")?;
                let _dirs = protected_program_dir(&layout.program_dir, true)?;
                Ok(run_install_from_source(&plan, &layout, &mut WinSystem, true)?.notes)
            })();
            write_result(&plan_path, res)
        }
        Some("apply-config") => {
            let Some(file) = flag(args, "--file").map(PathBuf::from) else { return 2 };
            let share = flag(args, "--share") == Some("1");
            let res = (|| {
                let text = take_input(&file)?;
                apply_config(&text, share, &Layout::system(), &mut WinSystem)
            })();
            write_result(&file, res)
        }
        Some("uninstall") => {
            if !crate::elevate::is_elevated() {
                let Ok(exe) = std::env::current_exe() else { return 1 };
                return match crate::elevate::run_as_admin(&exe, &["admin".into(), "uninstall".into()]) {
                    Ok(code) => code as i32,
                    Err(_) => 1,
                };
            }
            let layout = Layout::system();
            let delete_config = ask_yes_no(
                "Tailpipe 제거",
                "Tailpipe를 제거합니다.\n\n설정(키와 공유 폴더 설정)도 지울까요?\n'아니요'를 누르면 다시 설치할 때 그대로 쓸 수 있습니다.",
            );
            match run_uninstall(&layout, &mut WinSystem, delete_config) {
                Ok(report) => {
                    finish_uninstall(
                        &layout,
                        &report,
                        |text| show_message("Tailpipe 제거", text),
                        schedule_self_delete,
                    );
                    0
                }
                Err(e) => {
                    show_message("Tailpipe 제거", &format!("제거하지 못했습니다:\n{e:#}"));
                    1
                }
            }
        }
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::generate_psk;

    #[derive(Default)]
    struct FakeSystem {
        calls: Vec<String>,
        service: Option<(PathBuf, PathBuf)>,
        uninstall: Option<UninstallInfo>,
        /// What `service_installed(tailpipe)` answers.
        service_exists: bool,
        firewall_fails: bool,
        securing_fails: bool,
        /// What `secure_dir` answers (`None` = `Ready`).
        secured: Option<Secured>,
        /// The `keep` paths of the last `secure_dir`.
        keep: Vec<PathBuf>,
        /// What `stop_if_idle` answers (`None` = `Accepted` with a service, else `NotRunning`).
        idle_stop: Option<IdleStop>,
        /// What `service_connections` answers.
        connections: usize,
        /// Calls (as recorded in `calls`) that fail once.
        fail_once: Vec<String>,
    }

    impl FakeSystem {
        /// Record `call`; an error if it is in `fail_once` (taken out: the next one works).
        fn call(&mut self, call: String) -> Result<()> {
            self.calls.push(call.clone());
            match self.fail_once.iter().position(|c| *c == call) {
                Some(i) => {
                    self.fail_once.remove(i);
                    bail!("{call} failed")
                }
                None => Ok(()),
            }
        }
    }

    impl System for FakeSystem {
        fn stop_if_idle(&mut self, name: &str) -> Result<IdleStop> {
            self.call(format!("stop_if_idle({name})"))?;
            let running = if self.service.is_some() { IdleStop::Accepted } else { IdleStop::NotRunning };
            Ok(self.idle_stop.unwrap_or(running))
        }
        fn wait_stopped(&mut self, name: &str) -> Result<()> {
            self.call(format!("wait_stopped({name})"))
        }
        fn service_connections(&mut self, name: &str) -> Result<usize> {
            self.call(format!("service_connections({name})"))?;
            Ok(self.connections)
        }
        fn secure_dir(&mut self, dir: &Path, keep: &[PathBuf]) -> Result<Secured> {
            let had_config = dir.join(config::FILE_NAME).exists();
            self.calls.push(format!("secure_dir(config={had_config})"));
            ensure!(!self.securing_fails, "could not secure the config folder");
            self.keep = keep.to_vec();
            std::fs::create_dir_all(dir)?;
            Ok(self.secured.clone().unwrap_or(Secured::Ready))
        }
        fn service_installed(&mut self, name: &str) -> Result<bool> {
            Ok(name == SERVICE_NAME && self.service_exists)
        }
        fn remove_service(&mut self, name: &str) -> Result<bool> {
            self.calls.push(format!("remove_service({name})"));
            Ok(name == crate::service::LEGACY_SERVICE)
        }
        fn stop_service(&mut self, name: &str) -> Result<()> {
            self.call(format!("stop_service({name})"))
        }
        fn install_service(&mut self, exe: &Path, config: &Path) -> Result<()> {
            self.call("install_service".into())?;
            self.service = Some((exe.into(), config.into()));
            Ok(())
        }
        fn start_service(&mut self, name: &str) -> Result<()> {
            self.call(format!("start_service({name})"))
        }
        fn firewall_add(&mut self, _exe: &Path, port: u16) -> Result<()> {
            self.calls.push(format!("firewall_add({port})"));
            if self.firewall_fails {
                bail!("netsh said no");
            }
            Ok(())
        }
        fn firewall_delete(&mut self, rule: &str) {
            self.calls.push(format!("firewall_delete({rule})"));
        }
        fn register_uninstall(&mut self, info: &UninstallInfo) -> Result<()> {
            self.call("register_uninstall".into())?;
            self.uninstall = Some(info.clone());
            Ok(())
        }
        fn unregister_uninstall(&mut self) -> Result<()> {
            self.calls.push("unregister_uninstall".into());
            Ok(())
        }
    }

    /// A layout in a fresh temp folder, with a downloaded `tailpipe.exe` to install.
    fn setup(name: &str) -> (PathBuf, Layout) {
        let root = std::env::temp_dir().join(format!("tailpipe-install-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("Downloads");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("tailpipe.exe"), b"MZ gui").unwrap();
        std::fs::write(src.join("tailpipe-cli.exe"), b"MZ cli").unwrap();
        let l = Layout::under(&root, &src);
        (root, l)
    }

    #[test]
    fn signed_update_verifies_the_pair_before_installing() {
        let (root, layout) = setup("signed-update");
        let mut sys = FakeSystem::default();
        let p = plan(&generate_psk(), None, false, false);
        run_install(&p, &layout, &mut sys).unwrap();
        let update_plan = Plan { update: true, ..p };
        let signed = ed25519_dalek::SigningKey::from_bytes(&[17; 32]);
        let unrelated = ed25519_dalek::SigningKey::from_bytes(&[18; 32]);
        let (gui, cli) = (layout.source_dir.join(GUI_EXE), layout.source_dir.join(CLI_EXE));
        fs::write(&gui, b"new gui").unwrap();
        fs::write(&cli, b"new cli").unwrap();
        let release = update::Manifest::for_files("99.0.0", &[gui.clone(), cli.clone()]).unwrap().to_bytes();
        fs::write(layout.source_dir.join(update::MANIFEST), &release).unwrap();
        let signature = layout.source_dir.join(update::SIGNATURE);
        let _source_dirs = open_update_source(&layout.source_dir).unwrap();
        let verify = |stage: &ProgramStage, baseline| {
            verify_staged_update(&layout.source_dir, stage, &signed.verifying_key().to_bytes(), baseline, |p| {
                File::create_new(p)
            })
        };
        {
            let stage = ProgramStage::new(&layout.program_dir, false).unwrap();
            fs::write(&signature, update::sign(&unrelated, &release)).unwrap();
            assert!(format!("{:#}", verify(&stage, "0.1.0").unwrap_err()).contains("signature"));
            assert_eq!(fs::read_dir(&stage.0).unwrap().count(), 0);
        }
        fs::write(&signature, update::sign(&signed, &release)).unwrap();
        for (path, original) in [(&gui, b"new gui"), (&cli, b"new cli")] {
            let stage = ProgramStage::new(&layout.program_dir, false).unwrap();
            fs::write(path, b"changed").unwrap();
            assert!(format!("{:#}", verify(&stage, "0.1.0").unwrap_err()).contains("SHA-256"));
            fs::write(path, original).unwrap();
        }
        let stage = ProgramStage::new(&layout.program_dir, false).unwrap();
        assert!(verify(&stage, "99.0.0").is_err());
        assert_eq!(fs::read(layout.exe()).unwrap(), b"MZ gui");
        assert_eq!(fs::read(layout.program_dir.join(CLI_EXE)).unwrap(), b"MZ cli");
        let version = verify(&stage, "99.0.0-rc.1").unwrap();
        // Installation consumes only the verified copies.
        fs::write(&cli, b"late change").unwrap();
        install_prepared(&update_plan, &layout, &mut sys, &stage, &[CLI_EXE, GUI_EXE], &version).unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"new gui");
        assert_eq!(fs::read(layout.program_dir.join(CLI_EXE)).unwrap(), b"new cli");
        assert_eq!(sys.uninstall.unwrap().version, "99.0.0");
        drop((stage, _source_dirs));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn installer_rolls_back_the_pair_when_second_publication_fails() {
        let (root, layout) = setup("rollback-pair");
        let p = plan(&generate_psk(), None, false, false);
        run_install(&p, &layout, &mut FakeSystem::default()).unwrap();
        let stage = ProgramStage::new(&layout.program_dir, false).unwrap();
        fs::write(stage.0.join(CLI_EXE), b"new cli").unwrap();
        let calls = std::cell::RefCell::new(Vec::new());
        let err = replace_programs(&stage, &layout.program_dir, &[CLI_EXE, GUI_EXE], |from, to| {
            calls.borrow_mut().push(to.file_name().unwrap().to_owned());
            publish_program(from, to)
        })
        .unwrap_err();
        assert!(err.to_string().contains(GUI_EXE));
        assert_eq!(*calls.borrow(), [CLI_EXE, GUI_EXE]);
        assert_eq!(fs::read(layout.exe()).unwrap(), b"MZ gui");
        assert_eq!(fs::read(layout.program_dir.join(CLI_EXE)).unwrap(), b"MZ cli");
        assert!(!layout.program_dir.join("tailpipe.exe.old").exists());
        assert!(!layout.program_dir.join("tailpipe-cli.exe.old").exists());
        drop(stage);
        fs::remove_dir_all(root).unwrap();
    }

    /// A lock file left by a power loss does not block later installs, and uninstall removes it.
    #[test]
    fn a_stale_install_lock_is_reused_and_removed_by_uninstall() {
        let (root, layout) = setup("stale-lock");
        let mut sys = FakeSystem::default();
        run_install(&plan(&generate_psk(), None, false, false), &layout, &mut sys).unwrap();
        let lock = layout.program_dir.join(".tailpipe-install.lock");
        fs::write(&lock, b"").unwrap();
        let held = install_lock(&layout.program_dir).expect("a stale lock file is opened");
        assert!(install_lock(&layout.program_dir).is_err(), "a held lock still excludes a second installer");
        drop(held);
        assert!(!lock.exists(), "the lock goes when it is released");
        run_install(&plan(&generate_psk(), None, false, true), &layout, &mut sys).unwrap();
        fs::write(&lock, b"").unwrap();
        let report = run_uninstall(&layout, &mut sys, false).unwrap();
        assert!(!report.program.kept, "{report:?}");
        assert!(!layout.program_dir.exists(), "a stale lock does not keep the program folder");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn update_source_reader_pins_the_directory_name() {
        let (root, layout) = setup("pin-source");
        let new_path = root.join("renamed");
        let source_dirs = open_update_source(&layout.source_dir).unwrap();
        let error = fs::rename(&layout.source_dir, &new_path).unwrap_err();
        assert!(matches!(error.raw_os_error(), Some(5 | 32)), "{error}");
        drop(source_dirs);
        fs::rename(&layout.source_dir, &new_path).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_update_resumes_only_the_service_it_stopped() {
        let (root, layout) = setup("update-resume");
        let p = plan(&generate_psk(), share(), false, false);
        let mut sys = FakeSystem::default();
        run_install(&p, &layout, &mut sys).unwrap();
        fs::write(layout.source_dir.join(GUI_EXE), b"new gui").unwrap();
        fs::write(layout.source_dir.join(CLI_EXE), b"new cli").unwrap();
        let p = Plan { update: true, ..p };
        sys.service_exists = true;
        sys.securing_fails = true;
        sys.calls.clear();
        assert!(run_install(&p, &layout, &mut sys).is_err());
        assert_eq!(
            sys.calls,
            ["stop_if_idle(tailpipe)", "wait_stopped(tailpipe)", "secure_dir(config=true)", "start_service(tailpipe)"]
        );
        sys.calls.clear();
        sys.service = None;
        assert!(run_install(&p, &layout, &mut sys).is_err());
        assert_eq!(sys.calls, ["stop_if_idle(tailpipe)", "secure_dir(config=true)"]);
        assert_eq!(fs::read(layout.exe()).unwrap(), b"MZ gui");
        assert_eq!(fs::read(layout.program_dir.join(CLI_EXE)).unwrap(), b"MZ cli");
        fs::remove_dir_all(root).unwrap();
    }

    /// An installed copy ("MZ gui"/"MZ cli") with a running service, and a new pair to update to.
    fn installed_with_service(name: &str) -> (PathBuf, Layout, FakeSystem, Plan) {
        let (root, layout) = setup(name);
        let p = plan(&generate_psk(), share(), false, false);
        let mut sys = FakeSystem::default();
        run_install(&p, &layout, &mut sys).unwrap();
        fs::write(layout.source_dir.join(GUI_EXE), b"new gui").unwrap();
        fs::write(layout.source_dir.join(CLI_EXE), b"new cli").unwrap();
        sys.service_exists = true;
        sys.calls.clear();
        (root, layout, sys, Plan { update: true, ..p })
    }

    fn programs(layout: &Layout) -> (Vec<u8>, Vec<u8>) {
        (fs::read(layout.exe()).unwrap(), fs::read(layout.program_dir.join(CLI_EXE)).unwrap())
    }

    fn old_pair() -> (Vec<u8>, Vec<u8>) {
        (b"MZ gui".to_vec(), b"MZ cli".to_vec())
    }

    /// A 0.4.0-or-older service does not know the idle stop: with no connection it gets a
    /// plain stop and the update goes on.
    #[test]
    fn an_idle_old_service_gets_a_plain_stop() {
        let (root, layout, mut sys, p) = installed_with_service("old-idle");
        sys.idle_stop = Some(IdleStop::Unsupported);
        run_install(&p, &layout, &mut sys).unwrap();
        assert_eq!(
            sys.calls[..4],
            [
                "stop_if_idle(tailpipe)",
                "service_connections(tailpipe)",
                "stop_service(tailpipe)",
                "secure_dir(config=true)"
            ]
        );
        assert_eq!(sys.calls.last().unwrap(), "register_uninstall");
        assert!(sys.calls.iter().any(|c| c == "start_service(tailpipe)"));
        assert_eq!(programs(&layout), (b"new gui".to_vec(), b"new cli".to_vec()));
        let _ = fs::remove_dir_all(root);
    }

    /// An old service with a connection, or a new one that says it is busy, refuses the update
    /// before anything is stopped or replaced.
    #[test]
    fn a_service_in_use_refuses_the_update() {
        for (answer, connections, calls) in [
            (IdleStop::Unsupported, 2, &["stop_if_idle(tailpipe)", "service_connections(tailpipe)"][..]),
            (IdleStop::Busy, 0, &["stop_if_idle(tailpipe)"][..]),
        ] {
            let (root, layout, mut sys, p) = installed_with_service("in-use");
            sys.idle_stop = Some(answer);
            sys.connections = connections;
            let err = format!("{:#}", run_install(&p, &layout, &mut sys).unwrap_err());
            assert!(err.contains("다른 PC가 공유 서비스를 사용 중입니다"), "{err}");
            assert_eq!(sys.calls, calls, "{answer:?}");
            assert_eq!(programs(&layout), old_pair());
            let _ = fs::remove_dir_all(root);
        }
        // Connections that cannot be counted: refused too, nothing stopped.
        let (root, layout, mut sys, p) = installed_with_service("in-use-unknown");
        sys.idle_stop = Some(IdleStop::Unsupported);
        sys.fail_once.push("service_connections(tailpipe)".into());
        assert!(run_install(&p, &layout, &mut sys).is_err());
        assert_eq!(sys.calls, ["stop_if_idle(tailpipe)", "service_connections(tailpipe)"]);
        assert_eq!(programs(&layout), old_pair());
        let _ = fs::remove_dir_all(root);
    }

    /// A service that accepted the stop but did not stop in time is started again.
    #[test]
    fn a_stop_that_fails_after_it_was_accepted_restarts_the_service() {
        for (answer, failing) in
            [(IdleStop::Accepted, "wait_stopped(tailpipe)"), (IdleStop::Unsupported, "stop_service(tailpipe)")]
        {
            let (root, layout, mut sys, p) = installed_with_service("stop-timeout");
            sys.idle_stop = Some(answer);
            sys.fail_once.push(failing.into());
            assert!(run_install(&p, &layout, &mut sys).is_err());
            assert_eq!(sys.calls.last().unwrap(), "start_service(tailpipe)", "{:?}", sys.calls);
            assert!(sys.calls.contains(&failing.to_string()));
            assert!(!sys.calls.iter().any(|c| c.starts_with("secure_dir")), "{:?}", sys.calls);
            assert_eq!(programs(&layout), old_pair());
            let _ = fs::remove_dir_all(root);
        }
    }

    /// Once the programs are replaced, a later failure (the service cannot be registered, the
    /// new service will not start, Installed apps cannot be written) puts the old pair back and
    /// starts the old service; the same update can then be tried again.
    #[test]
    fn a_failure_after_replacing_restores_the_old_pair_and_service() {
        for failing in ["install_service", "start_service(tailpipe)", "register_uninstall"] {
            let (root, layout, mut sys, p) = installed_with_service("late-failure");
            let registered = sys.uninstall.clone();
            sys.fail_once.push(failing.into());
            let err = format!("{:#}", run_install(&p, &layout, &mut sys).unwrap_err());
            assert!(err.contains(failing), "{failing}: {err}");
            assert_eq!(programs(&layout), old_pair(), "{failing}");
            assert_eq!(sys.calls.last().unwrap(), "start_service(tailpipe)", "{failing}: {:?}", sys.calls);
            assert_eq!(sys.uninstall, registered, "{failing}: Installed apps still shows the old version");
            sys.calls.clear();
            run_install(&p, &layout, &mut sys).unwrap();
            assert_eq!(programs(&layout), (b"new gui".to_vec(), b"new cli".to_vec()), "{failing}: retried");
            let _ = fs::remove_dir_all(root);
        }
    }

    /// A failure once the new service was started (or a start that timed out with it still
    /// starting) stops it before the old programs go back, so the old service is the one that
    /// starts and the new program does not keep serving from the stage.
    #[test]
    fn a_rollback_stops_the_new_service_before_restoring() {
        for failing in ["start_service(tailpipe)", "register_uninstall"] {
            let (root, layout, mut sys, p) = installed_with_service("stop-new");
            sys.fail_once.push(failing.into());
            assert!(run_install(&p, &layout, &mut sys).is_err());
            let at = sys.calls.iter().position(|c| c == failing).unwrap();
            assert_eq!(sys.calls[at + 1..], ["stop_service(tailpipe)", "start_service(tailpipe)"], "{failing}");
            assert_eq!(programs(&layout), old_pair(), "{failing}");
            let _ = fs::remove_dir_all(root);
        }
    }

    /// A stage as `admin update` leaves it: the new pair in a fresh stage of the program folder.
    fn staged_pair(layout: &Layout) -> ProgramStage {
        let stage = ProgramStage::new(&layout.program_dir, false).unwrap();
        fs::write(stage.0.join(GUI_EXE), b"new gui").unwrap();
        fs::write(stage.0.join(CLI_EXE), b"new cli").unwrap();
        stage
    }

    /// The new exe installs from the stage the old one verified, with the update steps
    /// (idle stop, replace, service, Installed apps last), and leaves the stage to its maker.
    #[test]
    fn the_staged_new_program_installs_the_update() {
        let (root, layout, mut sys, p) = installed_with_service("install-staged");
        let stage = staged_pair(&layout);
        let report = install_staged(&p, &layout, &mut sys, &stage.0, "99.0.0").unwrap();
        assert!(report.legacy_removed, "the fake machine has an old tsft service");
        assert_eq!(programs(&layout), (b"new gui".to_vec(), b"new cli".to_vec()));
        assert_eq!(sys.calls[..3], ["stop_if_idle(tailpipe)", "wait_stopped(tailpipe)", "secure_dir(config=true)"]);
        assert_eq!(sys.calls.last().unwrap(), "register_uninstall");
        assert_eq!(sys.uninstall.as_ref().unwrap().version, "99.0.0");
        assert!(stage.0.is_dir(), "the stage belongs to the installer that made it");
        // A failure puts the old pair back and the new one into the stage again.
        let stage = staged_pair(&layout);
        fs::write(layout.exe(), b"MZ gui").unwrap();
        fs::write(layout.program_dir.join(CLI_EXE), b"MZ cli").unwrap();
        sys.fail_once.push("start_service(tailpipe)".into());
        assert!(install_staged(&p, &layout, &mut sys, &stage.0, "99.0.1").is_err());
        assert_eq!(programs(&layout), old_pair());
        assert_eq!(fs::read(stage.0.join(GUI_EXE)).unwrap(), b"new gui");
        drop(stage);
        let _ = fs::remove_dir_all(root);
    }

    /// `admin install-staged` only takes a stage an installer made in the program folder, and
    /// only from the program in it.
    #[test]
    fn install_staged_refuses_other_folders() {
        let (root, layout) = setup("stage-check");
        fs::create_dir_all(&layout.program_dir).unwrap();
        let stage = staged_pair(&layout);
        let exe = stage.0.join(GUI_EXE);
        check_stage(&stage.0, &layout.program_dir, &exe).unwrap();
        // The program must be the stage's own.
        assert!(check_stage(&stage.0, &layout.program_dir, &layout.source_dir.join(GUI_EXE)).is_err());
        // A folder with another name, or elsewhere.
        let named = layout.program_dir.join(".tailpipe-update-x");
        fs::create_dir(&named).unwrap();
        fs::copy(&exe, named.join(GUI_EXE)).unwrap();
        fs::copy(stage.0.join(CLI_EXE), named.join(CLI_EXE)).unwrap();
        assert!(check_stage(&named, &layout.program_dir, &named.join(GUI_EXE)).is_err());
        let elsewhere = layout.source_dir.join(stage.0.file_name().unwrap());
        fs::create_dir(&elsewhere).unwrap();
        fs::copy(&exe, elsewhere.join(GUI_EXE)).unwrap();
        fs::copy(stage.0.join(CLI_EXE), elsewhere.join(CLI_EXE)).unwrap();
        assert!(check_stage(&elsewhere, &layout.program_dir, &elsewhere.join(GUI_EXE)).is_err());
        // Both programs must be there.
        fs::remove_file(stage.0.join(CLI_EXE)).unwrap();
        assert!(check_stage(&stage.0, &layout.program_dir, &exe).is_err());
        // Relative and parent paths are refused.
        assert!(check_stage(Path::new(r"..\x"), &layout.program_dir, &exe).is_err());
        drop(stage);
        let _ = fs::remove_dir_all(root);
    }

    /// The old program runs the new one from the stage and passes on what it reports.
    #[test]
    fn admin_update_relays_the_staged_install() {
        let (root, layout) = setup("relay");
        fs::create_dir_all(&layout.program_dir).unwrap();
        let stage = staged_pair(&layout);
        let answer = |r: AdminResult, code: i32| {
            let stage = stage.0.clone();
            move |exe: &Path, args: &[OsString]| {
                assert_eq!(exe, stage.join(GUI_EXE));
                let want: Vec<OsString> =
                    vec!["admin".into(), "install-staged".into(), "--stage".into(), stage.clone().into()];
                assert_eq!(args, want);
                fs::write(staged_result(&stage), serde_json::to_string(&r).unwrap()).unwrap();
                Ok(code)
            }
        };
        let ok = AdminResult { ok: true, error: None, notes: vec!["방화벽".into()] };
        assert_eq!(relay_staged_install(&stage.0, answer(ok, 0)).unwrap().notes, ["방화벽"]);
        let failed = AdminResult { ok: false, error: Some("start the service failed".into()), notes: vec![] };
        let err = relay_staged_install(&stage.0, answer(failed, 1)).unwrap_err();
        assert_eq!(format!("{err:#}"), "start the service failed");
        // No result (a crash): the exit code is reported, and an old result is not reused.
        let err = relay_staged_install(&stage.0, |_, _| Ok(101)).unwrap_err();
        assert!(format!("{err:#}").contains("101"), "{err:#}");
        assert!(relay_staged_install(&stage.0, |_, _| Err(std::io::Error::other("no exe"))).is_err());
        drop(stage);
        let _ = fs::remove_dir_all(root);
    }

    fn plan(psk: &str, share: Option<Share>, desktop: bool, update: bool) -> Plan {
        Plan { psk: psk.into(), share, desktop_shortcut: desktop, update, transfer: None }
    }

    fn share() -> Option<Share> {
        Some(Share { root: r"D:\공유 폴더".into(), allow_push: true, allow_pull: false })
    }

    fn config_file(l: &Layout) -> PathBuf {
        l.data_dir.join("tailpipe.toml")
    }

    #[test]
    fn fresh_install_with_share() {
        let (root, l) = setup("fresh");
        let mut sys = FakeSystem::default();
        let psk = generate_psk();
        let r = run_install(&plan(&psk, share(), true, false), &l, &mut sys).unwrap();
        assert_eq!(
            sys.calls,
            [
                "remove_service(tsft)",
                "firewall_delete(TSFT)",
                "stop_service(tailpipe)",
                "secure_dir(config=false)",
                "register_uninstall",
                "install_service",
                "firewall_add(47800)",
                "start_service(tailpipe)",
            ]
        );
        assert!(r.legacy_removed);
        let exe = l.program_dir.join("tailpipe.exe");
        assert_eq!(std::fs::read(&exe).unwrap(), b"MZ gui");
        assert_eq!(std::fs::read(l.program_dir.join("tailpipe-cli.exe")).unwrap(), b"MZ cli");
        assert_eq!(sys.service, Some((exe.clone(), config_file(&l))));
        let cfg = Config::load(&config_file(&l)).unwrap();
        assert_eq!(cfg.psk, psk);
        assert_eq!(cfg.server.root, r"D:\공유 폴더");
        assert!(cfg.server.allow_push && !cfg.server.allow_pull);
        assert!(l.start_menu_lnk.is_file() && l.desktop_lnk.is_file());
        let info = sys.uninstall.unwrap();
        assert_eq!(info.exe, exe);
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn install_without_share_removes_service() {
        let (root, l) = setup("noshare");
        let mut sys = FakeSystem::default();
        run_install(&plan(&generate_psk(), None, false, false), &l, &mut sys).unwrap();
        assert!(sys.calls.iter().any(|c| c == "remove_service(tailpipe)"), "{:?}", sys.calls);
        assert!(sys.calls.iter().any(|c| c == "firewall_delete(Tailpipe)"), "{:?}", sys.calls);
        assert!(!sys.calls.iter().any(|c| c == "install_service"), "{:?}", sys.calls);
        assert!(l.start_menu_lnk.is_file() && !l.desktop_lnk.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn update_keeps_existing_config() {
        let (root, l) = setup("update");
        let mut sys = FakeSystem::default();
        let (x, y) = (generate_psk(), generate_psk());
        run_install(&plan(&x, share(), true, false), &l, &mut sys).unwrap();
        run_install(&plan(&y, share(), false, true), &l, &mut sys).unwrap();
        assert_eq!(Config::load(&config_file(&l)).unwrap().psk, x);
        assert!(l.desktop_lnk.exists(), "an update does not take a shortcut away");
        run_install(&plan(&y, share(), false, false), &l, &mut sys).unwrap();
        assert!(!l.desktop_lnk.exists(), "an unticked desktop shortcut is removed on install");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The window may not see the service (or the config); the elevated side decides from the machine.
    #[test]
    fn update_keeps_the_service_as_the_machine_has_it() {
        let (root, l) = setup("update-svc");
        let mut sys = FakeSystem::default();
        let mut cfg = Config { psk: generate_psk(), port: 47811, ..Default::default() };
        cfg.server.root = r"D:\NAS".into();
        run_install(&plan(&cfg.psk, share(), false, false), &l, &mut sys).unwrap();
        std::fs::write(config_file(&l), toml::to_string(&cfg).unwrap()).unwrap();

        sys.calls.clear();
        sys.service_exists = true;
        run_install(&plan(&generate_psk(), None, false, true), &l, &mut sys).unwrap();
        let tail = &sys.calls[sys.calls.len() - 4..];
        assert_eq!(tail, ["install_service", "firewall_add(47811)", "start_service(tailpipe)", "register_uninstall"]);
        assert!(!sys.calls.iter().any(|c| c == "remove_service(tailpipe)" || c == "firewall_delete(Tailpipe)"));

        sys.calls.clear();
        sys.service_exists = false;
        run_install(&plan(&generate_psk(), share(), false, true), &l, &mut sys).unwrap();
        assert!(sys.calls.last().is_some_and(|c| c == "register_uninstall"), "{:?}", sys.calls);
        assert_eq!(Config::load(&config_file(&l)).unwrap().psk, cfg.psk);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Reinstalling over a kept config writes the form's answers and keeps everything else.
    #[test]
    fn install_over_a_kept_config_keeps_what_the_form_does_not_ask() {
        let (root, l) = setup("kept");
        let mut sys = FakeSystem::default();
        let mut cfg = Config { psk: generate_psk(), port: 47812, ..Default::default() };
        cfg.server.max_sessions = 5;
        std::fs::create_dir_all(&l.data_dir).unwrap();
        std::fs::write(config_file(&l), toml::to_string(&cfg).unwrap()).unwrap();
        let psk = generate_psk();
        run_install(&plan(&psk, share(), false, false), &l, &mut sys).unwrap();
        assert!(sys.calls.iter().any(|c| c == "secure_dir(config=true)"), "{:?}", sys.calls);
        let got = Config::load(&config_file(&l)).unwrap();
        assert_eq!((got.psk.as_str(), got.port, got.server.max_sessions), (psk.as_str(), 47812, 5));
        assert_eq!(got.server.root, r"D:\공유 폴더");
        assert!(sys.calls.iter().any(|c| c == "firewall_add(47812)"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_moved_aside_data_folder_is_reported() {
        let (root, l) = setup("aside");
        let mut sys =
            FakeSystem { secured: Some(Secured::MovedAside(root.join("Tailpipe.old-1"))), ..Default::default() };
        let r = run_install(&plan(&generate_psk(), None, false, false), &l, &mut sys).unwrap();
        assert!(r.notes.iter().any(|n| n.contains("Tailpipe.old-1")), "{:?}", r.notes);
        assert!(!r.notes.iter().any(|n| n.contains("지워도")), "{:?}", r.notes);
        let text = render_config(&plan(&generate_psk(), None, false, false)).unwrap();
        let notes = apply_config(&text, false, &l, &mut sys).unwrap();
        assert!(notes.iter().any(|n| n.contains("Tailpipe.old-1")), "{notes:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_repaired_data_folder_keeps_the_config_and_is_reported() {
        let (root, l) = setup("repaired");
        let mut sys = FakeSystem::default();
        run_install(&plan(&generate_psk(), share(), false, false), &l, &mut sys).unwrap();
        let text = std::fs::read_to_string(config_file(&l)).unwrap().replace("port = 47800", "port = 47812");
        std::fs::write(config_file(&l), &text).unwrap();
        let removed = vec![l.data_dir.join("tailpipe.log")];
        sys.secured = Some(Secured::Repaired { removed });
        let r = run_install(&plan(&generate_psk(), None, false, true), &l, &mut sys).unwrap();
        assert!(r.notes.iter().any(|n| n.contains("그 자리에서 고쳤습니다")), "{:?}", r.notes);
        assert!(r.notes.iter().any(|n| n.contains("tailpipe.log")), "{:?}", r.notes);
        assert_eq!(std::fs::read_to_string(config_file(&l)).unwrap(), text, "the update keeps the config");
        assert_eq!(sys.keep, [PathBuf::from(r"D:\공유 폴더")], "the kept config's share root is protected");
        let p = plan(
            &generate_psk(),
            Some(Share { root: r"E:\x".into(), allow_push: true, allow_pull: true }),
            false,
            false,
        );
        run_install(&p, &l, &mut sys).unwrap();
        assert_eq!(sys.keep, [PathBuf::from(r"E:\x"), PathBuf::from(r"D:\공유 폴더")]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn installing_from_the_program_folder_copies_nothing() {
        let (root, mut l) = setup("same");
        let mut sys = FakeSystem::default();
        run_install(&plan(&generate_psk(), None, false, false), &l, &mut sys).unwrap();
        l.source_dir = l.program_dir.clone();
        run_install(&plan(&generate_psk(), None, false, true), &l, &mut sys).unwrap();
        assert_eq!(std::fs::read(l.program_dir.join("tailpipe.exe")).unwrap(), b"MZ gui");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_removes_service_shortcuts_and_key() {
        let (root, l) = setup("uninstall");
        let mut sys = FakeSystem::default();
        run_install(&plan(&generate_psk(), share(), true, false), &l, &mut sys).unwrap();
        sys.calls.clear();
        let report = run_uninstall(&l, &mut sys, false).unwrap();
        assert!(!report.program.kept && report.program.waiting.is_empty());
        assert!(!l.program_dir.exists(), "the emptied program folder goes");
        assert_eq!(sys.calls, ["remove_service(tailpipe)", "firewall_delete(Tailpipe)", "unregister_uninstall"]);
        assert!(!l.start_menu_lnk.exists() && !l.desktop_lnk.exists());
        assert!(config_file(&l).is_file(), "the config is kept unless asked");
        std::fs::write(l.data_dir.join("tailpipe.log"), b"log").unwrap();
        std::fs::write(l.data_dir.join("tailpipe.log.old"), b"old log").unwrap();
        assert!(!run_uninstall(&l, &mut sys, true).unwrap().kept_data);
        assert!(!l.data_dir.exists(), "an emptied data folder goes");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The shared folder may live inside the data folder: deleting the settings keeps it.
    #[test]
    fn cli_service_imports_a_protected_machine_copy() {
        let (root, layout) = setup("cli-service-import");
        let source = layout.source_dir.join("custom.toml");
        let mut sys = FakeSystem::default();
        let key = generate_psk();
        let cfg = plan_config(&plan(&key, share(), false, false), Config::default());
        std::fs::write(&source, render(&cfg).unwrap()).unwrap();
        let (imported, _) = import_service_config(&source, &layout, &mut sys).unwrap();
        assert_eq!(imported.psk, key);
        assert!(sys.keep.contains(&PathBuf::from(&cfg.server.root)));
        std::fs::write(&source, "invalid").unwrap();
        assert_eq!(Config::load(&layout.config()).unwrap().psk, key);
        let (kept, _) = import_service_config(&layout.config(), &layout, &mut sys).unwrap();
        assert_eq!(kept.psk, key);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deleting_the_settings_keeps_shared_files() {
        let (root, l) = setup("uninstall-share");
        let mut sys = FakeSystem::default();
        run_install(&plan(&generate_psk(), share(), false, false), &l, &mut sys).unwrap();
        let shared = l.data_dir.join("Share");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("doc.txt"), b"mine").unwrap();
        std::fs::write(l.data_dir.join("tailpipe.log"), b"log").unwrap();
        let abandoned = l.data_dir.join(".tailpipe-config-0123456789abcdef0123456789abcdef.tmp");
        let personal = l.data_dir.join(".tailpipe-config-notes.tmp");
        std::fs::write(&abandoned, b"temporary config").unwrap();
        std::fs::write(&personal, b"personal").unwrap();
        assert!(run_uninstall(&l, &mut sys, true).unwrap().kept_data);
        assert!(!abandoned.exists());
        assert_eq!(std::fs::read(personal).unwrap(), b"personal");
        assert_eq!(std::fs::read(shared.join("doc.txt")).unwrap(), b"mine");
        assert!(!config_file(&l).exists() && !l.data_dir.join("tailpipe.log").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_removes_program_artifacts_and_keeps_shared_data() {
        let (root, l) = setup("uninstall-program-share");
        let mut sys = FakeSystem::default();
        run_install(&plan(&generate_psk(), share(), false, false), &l, &mut sys).unwrap();
        let shared = l.program_dir.join("Shared").join("Photos");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("photo.jpg"), b"my photo").unwrap();
        std::fs::write(l.program_dir.join("notes.txt"), b"my notes").unwrap();
        std::fs::write(l.program_dir.join("tailpipe.exe.old"), b"old executable").unwrap();
        let lookalike = l.program_dir.join("tailpipe-cli.exe.old");
        std::fs::create_dir(&lookalike).unwrap();
        std::fs::write(lookalike.join("contents"), b"a user's directory").unwrap();

        let report = run_uninstall(&l, &mut sys, true).unwrap();
        assert!(report.program.kept && report.program.waiting.is_empty());
        for name in [GUI_EXE, CLI_EXE, "tailpipe.exe.old"] {
            assert!(!l.program_dir.join(name).exists(), "{name}");
        }
        assert_eq!(std::fs::read(shared.join("photo.jpg")).unwrap(), b"my photo");
        assert_eq!(std::fs::read(l.program_dir.join("notes.txt")).unwrap(), b"my notes");
        assert_eq!(std::fs::read(lookalike.join("contents")).unwrap(), b"a user's directory");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_reports_retained_folders_before_scheduling_busy_files() {
        let mut layout = Layout::under(Path::new(r"C:\"), Path::new(r"C:\Download"));
        let mut report =
            UninstallReport { kept_data: true, program: FolderCleanup { kept: true, waiting: vec![GUI_EXE] } };
        let order = std::cell::RefCell::new(Vec::new());
        finish_uninstall(
            &layout,
            &report,
            |t| order.borrow_mut().push(format!("show:{t}")),
            |_, s| {
                order.borrow_mut().push(format!("spawn:{s}"));
                Ok(())
            },
        );
        let order = order.into_inner();
        assert_eq!(order.len(), 2);
        assert!(order[0].starts_with("show:") && order[0].contains(r"C:\ProgramData\Tailpipe"), "{order:?}");
        assert!(order[0].contains(r"C:\Program Files\Tailpipe"), "{order:?}");
        assert!(order[1].starts_with("spawn:") && order[1].contains("(1,1,60)"), "{order:?}");
        assert!(order[1].contains(GUI_EXE) && !order[1].contains(CLI_EXE) && !order[1].contains("rmdir"), "{order:?}");

        report.program.kept = false;
        let script = self_delete_script(&layout.program_dir, &report.program).unwrap().unwrap();
        assert!(script.contains(r#"rmdir "C:\Program Files\Tailpipe""#) && !script.contains("/s"), "{script}");

        layout.program_dir = r#"C:\a"&calc"#.into();
        finish_uninstall(
            &layout,
            &report,
            |t| assert!(t.contains("직접 지워"), "{t}"),
            |_, _| panic!("no cmd for that path"),
        );
    }

    #[test]
    fn self_delete_refuses_cmd_metacharacters() {
        let cleanup = FolderCleanup { kept: false, waiting: vec![GUI_EXE] };
        assert!(self_delete_script(Path::new(r"C:\Program Files (x86)\Tailpipe"), &cleanup).is_ok());
        for bad in [r#"C:\a"b"#, r"C:\%PATH%", r"C:\a&b", r"C:\a^b", r"C:\a|b", r"C:\a>b", r"C:\a!b", "C:\\a\nb", ""] {
            assert!(self_delete_script(Path::new(bad), &cleanup).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn results_replace_a_planted_path() {
        let dir = std::env::temp_dir().join(format!("tailpipe-result-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("plan.json");
        std::fs::write(&input, b"{}").unwrap();
        assert_eq!(take_input(&input).unwrap(), "{}");
        assert!(!input.exists(), "the input is deleted once read");
        std::fs::create_dir(result_path(&input)).unwrap();
        assert_eq!(write_result(&input, Ok(vec!["n".into()])), 0);
        let r: AdminResult = serde_json::from_str(&std::fs::read_to_string(result_path(&input)).unwrap()).unwrap();
        assert!(r.ok && r.notes == ["n"]);
        assert_eq!(write_result(&input, Err(anyhow!("bad"))), 1);
        let r: AdminResult = serde_json::from_str(&std::fs::read_to_string(result_path(&input)).unwrap()).unwrap();
        assert_eq!(r.error.as_deref(), Some("bad"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_config_writes_and_switches_the_service() {
        let (root, l) = setup("apply");
        let mut sys = FakeSystem::default();
        let text = render_config(&plan(&generate_psk(), share(), false, false)).unwrap();
        assert!(apply_config(&text, true, &l, &mut sys).unwrap().is_empty());
        assert_eq!(
            sys.calls,
            [
                "stop_service(tailpipe)",
                "secure_dir(config=false)",
                "install_service",
                "firewall_add(47800)",
                "start_service(tailpipe)"
            ]
        );
        assert_eq!(std::fs::read_to_string(config_file(&l)).unwrap(), text);
        sys.calls.clear();
        apply_config(&text, false, &l, &mut sys).unwrap();
        assert_eq!(
            sys.calls,
            [
                "stop_service(tailpipe)",
                "secure_dir(config=true)",
                "remove_service(tailpipe)",
                "firewall_delete(Tailpipe)"
            ]
        );
        sys.calls.clear();
        sys.firewall_fails = true;
        let notes = apply_config(&text, true, &l, &mut sys).unwrap();
        assert!(notes.len() == 1 && notes[0].contains("방화벽") && notes[0].contains("netsh said no"), "{notes:?}");
        assert!(sys.calls.last().is_some_and(|c| c == "start_service(tailpipe)"), "the service still starts");
        sys.calls.clear();
        assert!(apply_config("psk = 1", true, &l, &mut sys).is_err());
        assert!(sys.calls.is_empty(), "a bad config changes nothing");
        assert_eq!(std::fs::read_to_string(config_file(&l)).unwrap(), text);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn render_config_applies_the_plan() {
        let t = TransferConfig { data_streams: 8, ..TransferConfig::default() };
        let p = Plan { transfer: Some(t), ..plan(&generate_psk(), share(), false, false) };
        let p: Plan = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        let cfg: Config = toml::from_str(&render_config(&p).unwrap()).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.psk, p.psk);
        assert_eq!(cfg.transfer.data_streams, 8);
        assert_eq!(cfg.server.root, r"D:\공유 폴더");
        assert!(cfg.server.allow_push && !cfg.server.allow_pull);
        let odd = Share { root: "D:\\\"x\"\n'y'".into(), allow_push: true, allow_pull: true };
        let text = render_config(&plan(&p.psk, Some(odd.clone()), false, false)).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap().server.root, odd.root, "any folder name survives");
        let cfg: Config = toml::from_str(&render_config(&plan(&p.psk, None, false, false)).unwrap()).unwrap();
        assert_eq!(cfg.server.root, "");
        assert_eq!(cfg.transfer.data_streams, TransferConfig::default().data_streams);
    }

    #[test]
    fn config_arg_finds_path() {
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            config_arg(&a(&["--config", r"D:\a b\tsft.toml", "service", "run"])),
            Some(PathBuf::from(r"D:\a b\tsft.toml"))
        );
        assert_eq!(config_arg(&a(&["service", "run"])), None);
        assert_eq!(config_arg(&a(&["service", "run", "--config"])), None);
    }

    #[test]
    fn versions_compare() {
        assert!(version_newer("0.2.1", "0.2.0"));
        assert!(version_newer("0.10.0", "0.9.9"));
        assert!(version_newer("1.0", "0.9.9"));
        assert!(!version_newer("0.2.0", "0.2.0"));
        assert!(!version_newer("0.2.0", "0.2.1"));
        assert!(!version_newer("0.2", "0.2.0"));
    }

    #[test]
    fn results_sit_next_to_the_input() {
        assert_eq!(result_path(Path::new(r"C:\t\plan.json")), PathBuf::from(r"C:\t\plan.json.result.json"));
    }
}
