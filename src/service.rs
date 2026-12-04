//! The Windows service (it serves this PC's shared folder), plus the service and firewall
//! management used by `tailpipe-cli service ...` and the installer.

use anyhow::{Context, Result, bail};
use std::ffi::{OsStr, OsString};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo,
    ServiceStartType, ServiceState, ServiceStatus, ServiceType, UserEventCode,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use crate::config::{self, Config};
use crate::telemetry::Ui;

pub const SERVICE_NAME: &str = "tailpipe";
pub const DISPLAY_NAME: &str = "Tailpipe file transfer";
const DESCRIPTION: &str = "Tailpipe: receives and serves files for other machines on the tailnet.";
pub const FIREWALL_RULE: &str = "Tailpipe";
/// The service and firewall rule of the old `tsft` builds, removed when Tailpipe is installed.
pub const LEGACY_SERVICE: &str = "tsft";
pub const LEGACY_RULE: &str = "TSFT";

const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_SERVICE_NOT_ACTIVE: i32 = 1062;
const ERROR_SERVICE_MARKED_FOR_DELETE: i32 = 1072;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const NEED_ADMIN: &str = "open the service manager (this needs administrator rights)";
const STOP_IF_IDLE: u32 = 128;
const ERROR_BUSY: u32 = 170;

static CONFIG_PATH: OnceLock<PathBuf> = OnceLock::new();

define_windows_service!(ffi_service_main, service_main);

/// Entry point used by the Service Control Manager (`tailpipe-cli --config X service run` or `tailpipe service-run`).
pub fn run_dispatcher(config_path: PathBuf) -> Result<()> {
    let _ = CONFIG_PATH.set(config_path);
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
        .context("start the service dispatcher (this command is meant to be run by Windows, not by hand)")?;
    Ok(())
}

fn service_main(_args: Vec<OsString>) {
    let path = CONFIG_PATH.get().cloned().unwrap_or_else(|| config::resolve_path(None));
    let cfg = Config::load(&path);
    let log_file = match &cfg {
        Ok(c) => config::log_path(c, &path),
        Err(_) => config::default_log_path(&path),
    };
    let verbose = cfg.as_ref().map(|c| c.log.verbose).unwrap_or(false);
    let level = if verbose { log::LevelFilter::Debug } else { log::LevelFilter::Info };
    let _ = crate::logger::init(level, false, Some(&log_file));
    if let Err(e) = run_service(cfg) {
        log::error!("service stopped with an error: {e:#}");
    }
}

/// The status the service reports in `state`.
fn status(state: ServiceState, code: u32) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        exit_code: ServiceExitCode::Win32(code),
        checkpoint: 0,
        wait_hint: Duration::from_secs(if state == ServiceState::StopPending { 15 } else { 0 }),
        process_id: None,
    }
}

fn run_service(cfg: Result<Config>) -> Result<()> {
    let (stop_tx, stop_rx) = crossbeam_channel::bounded::<()>(1);
    // The handle exists only after `register`, which takes the handler.
    let handle = std::sync::Arc::new(OnceLock::<service_control_handler::ServiceStatusHandle>::new());
    let in_handler = handle.clone();
    let gate = std::sync::Arc::new(crate::server::SessionGate::default());
    let admissions = gate.clone();
    let handler = move |ev| {
        if let ServiceControl::UserEvent(code) = ev {
            if code.to_raw() != STOP_IF_IDLE {
                return ServiceControlHandlerResult::NotImplemented;
            }
            if !admissions.close_if_idle() {
                return ServiceControlHandlerResult::Other(ERROR_BUSY);
            }
        }
        match ev {
            ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::UserEvent(_) => {
                // Tell Windows at once that the stop is under way; the server may need seconds to finish.
                if let Some(h) = in_handler.get() {
                    let _ = h.set_service_status(status(ServiceState::StopPending, 0));
                }
                let _ = stop_tx.try_send(());
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };
    let h = service_control_handler::register(SERVICE_NAME, handler)?;
    let _ = handle.set(h);
    h.set_service_status(status(ServiceState::Running, 0))?;
    log::info!("tailpipe {} service started", env!("CARGO_PKG_VERSION"));
    let res = cfg.and_then(|c| crate::server::serve_with_gate(c, Ui::Log, stop_rx, gate));
    if let Err(e) = &res {
        log::error!("{e:#}");
    }
    h.set_service_status(status(ServiceState::StopPending, 0))?;
    log::info!("service stopped");
    h.set_service_status(status(ServiceState::Stopped, if res.is_ok() { 0 } else { 1 }))?;
    Ok(())
}

fn os_code(e: &windows_service::Error) -> Option<i32> {
    match e {
        windows_service::Error::Winapi(io) => io.raw_os_error(),
        _ => None,
    }
}

/// The service `name`, or `None` if it is not installed.
fn open_existing(name: &str, access: ServiceAccess) -> Result<Option<Service>> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).context(NEED_ADMIN)?;
    match manager.open_service(name, access) {
        Ok(s) => Ok(Some(s)),
        Err(e) if os_code(&e) == Some(ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("open the service `{name}` (this needs administrator rights)")),
    }
}

/// Create the Tailpipe service running `exe args`, or point an existing one at them.
/// It starts automatically and is restarted 10 s after a failure.
pub fn install_service(exe: &Path, args: Vec<OsString>) -> Result<()> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context(NEED_ADMIN)?;
    let info = ServiceInfo {
        name: SERVICE_NAME.into(),
        display_name: DISPLAY_NAME.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.to_path_buf(),
        launch_arguments: args,
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let access = ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_STATUS | ServiceAccess::START;
    let svc = match manager.open_service(SERVICE_NAME, access) {
        Ok(svc) => {
            svc.change_config(&info).context("update the service")?;
            svc
        }
        Err(e) if os_code(&e) == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
            manager.create_service(&info, access).map_err(|e| {
                let hint = if os_code(&e) == Some(ERROR_SERVICE_MARKED_FOR_DELETE) {
                    " (the old service is still being removed: close the Services window and try again)"
                } else {
                    ""
                };
                anyhow::Error::new(e).context(format!("create the service{hint}"))
            })?
        }
        Err(e) => return Err(e).context("open the service"),
    };
    svc.set_description(DESCRIPTION)?;
    let restart = ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(10) };
    svc.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart.clone(), restart.clone(), restart]),
    })?;
    Ok(())
}

/// Stop (waiting up to 20 s) and delete the service `name`. `false` = it was not installed.
pub fn remove_service(name: &str) -> Result<bool> {
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
    let Some(svc) = open_existing(name, access)? else {
        return Ok(false);
    };
    // A service that will not stop is still deleted: Windows removes it once its process ends.
    if let Err(e) = stop_and_wait(&svc, Duration::from_secs(20)) {
        log::warn!("{e:#}");
    }
    match svc.delete() {
        Ok(()) => Ok(true),
        Err(e) if os_code(&e) == Some(ERROR_SERVICE_MARKED_FOR_DELETE) => Ok(true),
        Err(e) => Err(e).with_context(|| format!("delete the service `{name}`")),
    }
}

/// Whether the service `name` is installed.
pub fn exists(name: &str) -> Result<bool> {
    Ok(open_existing(name, ServiceAccess::QUERY_STATUS)?.is_some())
}

/// The state of the service `name`, or `None` if it is not installed (or cannot be queried).
pub fn query(name: &str) -> Option<ServiceState> {
    let svc = open_existing(name, ServiceAccess::QUERY_STATUS).ok()??;
    svc.query_status().ok().map(|s| s.current_state)
}

/// Start the service `name`; a running service is left alone.
pub fn start_service(name: &str) -> Result<()> {
    let Some(svc) = open_existing(name, ServiceAccess::START)? else {
        bail!("the service `{name}` is not installed");
    };
    match svc.start::<&OsStr>(&[]) {
        Ok(()) => Ok(()),
        Err(e) if os_code(&e) == Some(ERROR_SERVICE_ALREADY_RUNNING) => Ok(()),
        Err(e) => Err(e).with_context(|| format!("start the service `{name}`")),
    }
}

/// Stop the service `name` and wait up to `wait` for it. Ok if it is not installed or already stopped.
pub fn stop_service(name: &str, wait: Duration) -> Result<()> {
    match open_existing(name, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS)? {
        Some(svc) => stop_and_wait(&svc, wait),
        None => Ok(()),
    }
}

/// The service itself closes admission only if there are no active PUSH, PULL or BENCH
/// sessions. An ordinary STOP here would cancel transfers initiated on another PC.
pub fn stop_for_update(name: &str, wait: Duration) -> Result<bool> {
    let Some(svc) = open_existing(name, ServiceAccess::USER_DEFINED_CONTROL | ServiceAccess::QUERY_STATUS)? else {
        return Ok(false);
    };
    let deadline = Instant::now() + wait;
    let mut requested = false;
    loop {
        match svc.query_status()?.current_state {
            ServiceState::Stopped => return Ok(requested),
            ServiceState::Running if !requested => {
                let code = UserEventCode::from_raw(STOP_IF_IDLE)?;
                match svc.notify(code) {
                    Ok(_) => requested = true,
                    Err(e) if os_code(&e) == Some(ERROR_SERVICE_NOT_ACTIVE) => return Ok(false),
                    Err(e) if os_code(&e) == Some(ERROR_BUSY as i32) => {
                        bail!("다른 PC가 공유 서비스를 사용 중입니다. 전송이 끝난 뒤 업데이트를 다시 시도하세요.")
                    }
                    Err(e) => return Err(e).context("공유 서비스의 안전한 중지를 확인할 수 없습니다. 구버전 서비스라면 전송이 끝난 뒤 서비스를 중지하고 업데이트를 다시 시도하세요."),
                }
            }
            ServiceState::Running if requested => {
                bail!(
                    "공유 서비스가 안전한 중지를 확인하지 않았습니다. 전송이 끝난 뒤 서비스를 중지하고 다시 시도하세요."
                )
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            bail!("공유 서비스가 중지되지 않아 업데이트를 보류했습니다.");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn stop_and_wait(svc: &Service, wait: Duration) -> Result<()> {
    let deadline = Instant::now() + wait;
    loop {
        match svc.query_status()?.current_state {
            ServiceState::Stopped => return Ok(()),
            // Also retried while it is still starting, when it cannot take the stop yet.
            ServiceState::Running | ServiceState::StartPending | ServiceState::Paused => match svc.stop() {
                Ok(_) => {}
                Err(e) if os_code(&e) == Some(ERROR_SERVICE_NOT_ACTIVE) => return Ok(()),
                Err(_) => {}
            },
            _ => {}
        }
        if Instant::now() >= deadline {
            bail!("the service did not stop within {} s", wait.as_secs());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The arguments the service `name` is started with (without the program), e.g. to find the
/// config file of the old `tsft` service.
pub fn service_args(name: &str) -> Option<Vec<OsString>> {
    let svc = open_existing(name, ServiceAccess::QUERY_CONFIG).ok()??;
    // windows-service puts the whole stored command line in `executable_path`.
    let line = svc.query_config().ok()?.executable_path;
    Some(split_command_line(line.as_os_str()).into_iter().skip(1).collect())
}

/// Split a Windows command line into arguments (the program name first), like `CommandLineToArgvW`.
pub fn split_command_line(line: &OsStr) -> Vec<OsString> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
    if line.is_empty() {
        return Vec::new(); // CommandLineToArgvW would answer with this program's own path
    }
    let w: Vec<u16> = line.encode_wide().chain(std::iter::once(0)).collect();
    let mut n = 0i32;
    // SAFETY: `w` is NUL-terminated; CommandLineToArgvW returns `n` NUL-terminated strings in
    // one LocalAlloc block, which is read before it is freed.
    unsafe {
        let argv = CommandLineToArgvW(w.as_ptr(), &mut n);
        if argv.is_null() {
            return Vec::new();
        }
        let out = (0..n.max(0) as usize)
            .map(|i| {
                let p = *argv.add(i);
                let len = (0..).take_while(|&k| *p.add(k) != 0).count();
                OsString::from_wide(std::slice::from_raw_parts(p, len))
            })
            .collect();
        LocalFree(argv as _);
        out
    }
}

fn netsh() -> std::process::Command {
    let mut c = std::process::Command::new("netsh");
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

/// Firewall rule `rule`: inbound TCP `port` for `exe`, from Tailscale addresses only.
/// An existing rule of that name is replaced.
pub fn firewall_add(rule: &str, exe: &Path, port: u16) -> Result<()> {
    firewall_delete(rule);
    let o = netsh()
        .args(["advfirewall", "firewall", "add", "rule"])
        .arg(format!("name={rule}"))
        .args(["dir=in", "action=allow", "protocol=TCP", "enable=yes", "profile=any"])
        .arg(format!("localport={port}"))
        .arg("remoteip=100.64.0.0/10,fd7a:115c:a1e0::/48")
        .arg(format!("program={}", exe.display()))
        .output()
        .context("run netsh")?;
    if !o.status.success() {
        let out = if o.stdout.iter().all(u8::is_ascii_whitespace) { &o.stderr } else { &o.stdout };
        bail!("could not add the firewall rule: {}", oem_text(out).trim());
    }
    Ok(())
}

/// Console output of a program like `netsh`, which writes in the OEM code page (CP949 on Korean Windows).
pub fn oem_text(bytes: &[u8]) -> String {
    use windows_sys::Win32::Globalization::{CP_OEMCP, MultiByteToWideChar};
    if bytes.is_empty() {
        return String::new();
    }
    let Ok(len) = i32::try_from(bytes.len()) else { return String::from_utf8_lossy(bytes).into_owned() };
    // SAFETY: `bytes` is `len` bytes long; the first call measures, the second fills `out` of that size.
    unsafe {
        let n = MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0);
        if n <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut out = vec![0u16; n as usize];
        let n = MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, out.as_mut_ptr(), n);
        String::from_utf16_lossy(&out[..n.max(0) as usize])
    }
}

/// Remove the firewall rule `rule` (nothing happens if there is none).
pub fn firewall_delete(rule: &str) {
    let _ = netsh().args(["advfirewall", "firewall", "delete", "rule"]).arg(format!("name={rule}")).output();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_a_service_command_line() {
        let line = OsStr::new(r#""C:\Program Files\tsft\tsft.exe" --config "D:\a b\tsft.toml" service run"#);
        let want = [r"C:\Program Files\tsft\tsft.exe", "--config", r"D:\a b\tsft.toml", "service", "run"];
        assert_eq!(split_command_line(line), want.map(OsString::from));
        let args: Vec<OsString> = [r"C:\x y\", r#"say "hi""#, "", "plain"].map(OsString::from).into();
        let line = format!(r#""C:\p q\t.exe" {}"#, crate::elevate::quote_args(&args));
        assert_eq!(split_command_line(OsStr::new(&line))[1..], args[..]);
    }

    #[test]
    fn netsh_output_is_read_in_the_oem_code_page() {
        assert_eq!(oem_text(b"Ok.\r\n"), "Ok.\r\n");
        assert_eq!(oem_text(b""), "");
        // SAFETY: a plain query of the system's OEM code page.
        if unsafe { windows_sys::Win32::Globalization::GetOEMCP() } == 949 {
            // "요청" in CP949.
            assert_eq!(oem_text(&[0xBF, 0xE4, 0xC3, 0xBB]), "요청");
        }
    }
}
