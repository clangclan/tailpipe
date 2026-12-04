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

use windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCP_STATE_ESTAB;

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
const ERROR_INVALID_SERVICE_CONTROL: i32 = 1052;
const ERROR_CALL_NOT_IMPLEMENTED: i32 = 120;
const ERROR_SERVICE_CANNOT_ACCEPT_CTRL: i32 = 1061;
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

/// Start the service `name`; a running service is left alone. A stop still under way is
/// waited for first, and a service that stops again while starting is an error.
pub fn start_service(name: &str) -> Result<()> {
    let Some(svc) = open_existing(name, ServiceAccess::START | ServiceAccess::QUERY_STATUS)? else {
        bail!("the service `{name}` is not installed");
    };
    let settle = Duration::from_secs(30);
    settled(&svc, ServiceState::StopPending, settle)?;
    match svc.start::<&OsStr>(&[]) {
        Ok(()) => {}
        Err(e) if os_code(&e) == Some(ERROR_SERVICE_ALREADY_RUNNING) => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("start the service `{name}`")),
    }
    let status = settled(&svc, ServiceState::StartPending, settle)?;
    if status.current_state == ServiceState::Stopped {
        bail!("the service `{name}` stopped while starting ({:?})", status.exit_code);
    }
    Ok(())
}

/// The status of `svc` once it has left `pending`, waiting up to `wait`.
fn settled(svc: &Service, pending: ServiceState, wait: Duration) -> Result<ServiceStatus> {
    let deadline = Instant::now() + wait;
    loop {
        let status = svc.query_status().context("query the service")?;
        if status.current_state != pending {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            bail!("the service is still {pending:?} after {} s", wait.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Stop the service `name` and wait up to `wait` for it. Ok if it is not installed or already stopped.
pub fn stop_service(name: &str, wait: Duration) -> Result<()> {
    match open_existing(name, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS)? {
        Some(svc) => stop_and_wait(&svc, wait),
        None => Ok(()),
    }
}

/// Why an update did not stop the sharing service: another PC is using it.
pub const BUSY_FOR_UPDATE: &str = "다른 PC가 공유 서비스를 사용 중입니다. 전송이 끝난 뒤 업데이트를 다시 시도하세요.";

/// What the service said to [`request_stop_if_idle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleStop {
    /// Not installed, or not running.
    NotRunning,
    /// It had no session and is stopping now.
    Accepted,
    /// It has a session (another PC is using it) and keeps running.
    Busy,
    /// It did not start stopping: a service from before 0.4.1 (it ignores the control), or
    /// a busy one whose answer Windows did not pass back. Its connections decide.
    Unsupported,
}

/// Ask the service `name` to stop only if no PUSH, PULL or BENCH session is active. Only the
/// service knows; an ordinary STOP would cut off transfers started on another PC. Waits up to
/// `wait` for a starting or stopping service to settle first.
pub fn request_stop_if_idle(name: &str, wait: Duration) -> Result<IdleStop> {
    let Some(svc) = open_existing(name, ServiceAccess::USER_DEFINED_CONTROL | ServiceAccess::QUERY_STATUS)? else {
        return Ok(IdleStop::NotRunning);
    };
    let deadline = Instant::now() + wait;
    loop {
        match svc.query_status()?.current_state {
            ServiceState::Stopped => return Ok(IdleStop::NotRunning),
            ServiceState::Running => {
                let (reply, error) = match svc.notify(UserEventCode::from_raw(STOP_IF_IDLE)?) {
                    Ok(_) => (idle_answer(Ok(state_after_idle_stop(&svc)?)), None),
                    Err(e) => (idle_answer(Err(os_code(&e))), Some(e)),
                };
                match (reply, error) {
                    (IdleReply::Answer(answer), _) => return Ok(answer),
                    (IdleReply::Again, _) => {}
                    (IdleReply::Failed, e) => {
                        return Err(anyhow::Error::from(e.expect("only a failed control is an error")))
                            .context("ask the sharing service to stop when idle");
                    }
                }
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            bail!("공유 서비스가 {}초 안에 시작이나 중지를 끝내지 않아 업데이트하지 않았습니다.", wait.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// What the answer to [`STOP_IF_IDLE`] means.
#[derive(Debug, PartialEq, Eq)]
enum IdleReply {
    Answer(IdleStop),
    /// The service went pending meanwhile: wait for it to settle and ask again.
    Again,
    Failed,
}

/// What the answer to [`STOP_IF_IDLE`] means: the state of the service right after it, or the
/// error code the call failed with. Windows does not always pass the handler's answer back: a
/// 0.3.0 service ignores the control and the call still succeeds. So only a service that has
/// started stopping took it; one still running did not stop (an older service, or a busy one
/// whose answer was lost), and the installer then looks at its connections.
fn idle_answer(reply: std::result::Result<ServiceState, Option<i32>>) -> IdleReply {
    match reply {
        Ok(ServiceState::StopPending | ServiceState::Stopped) => IdleReply::Answer(IdleStop::Accepted),
        Ok(_) => IdleReply::Answer(IdleStop::Unsupported),
        Err(Some(ERROR_SERVICE_NOT_ACTIVE)) => IdleReply::Answer(IdleStop::NotRunning),
        Err(Some(c)) if c == ERROR_BUSY as i32 => IdleReply::Answer(IdleStop::Busy),
        // A handler that does not know a user control answers ERROR_CALL_NOT_IMPLEMENTED; the
        // service manager may report it as ERROR_INVALID_SERVICE_CONTROL.
        Err(Some(ERROR_INVALID_SERVICE_CONTROL | ERROR_CALL_NOT_IMPLEMENTED)) => {
            IdleReply::Answer(IdleStop::Unsupported)
        }
        Err(Some(ERROR_SERVICE_CANNOT_ACCEPT_CTRL)) => IdleReply::Again,
        Err(_) => IdleReply::Failed,
    }
}

/// The state of `svc` after it was sent [`STOP_IF_IDLE`]. A service that takes it reports
/// `StopPending` before its handler returns; a second is allowed for that to show.
fn state_after_idle_stop(svc: &Service) -> Result<ServiceState> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let state = svc.query_status().context("query the sharing service")?.current_state;
        if state != ServiceState::Running || Instant::now() >= deadline {
            return Ok(state);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Wait up to `wait` for the service `name` to be stopped (or gone).
pub fn wait_stopped(name: &str, wait: Duration) -> Result<()> {
    let Some(svc) = open_existing(name, ServiceAccess::QUERY_STATUS)? else { return Ok(()) };
    let deadline = Instant::now() + wait;
    loop {
        if svc.query_status()?.current_state == ServiceState::Stopped {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("공유 서비스가 {}초 안에 멈추지 않았습니다.", wait.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// How many ESTABLISHED TCP connections the process of the running service `name` owns;
/// 0 when it is not installed or not running.
pub fn service_connections(name: &str) -> Result<usize> {
    let Some(svc) = open_existing(name, ServiceAccess::QUERY_STATUS)? else { return Ok(0) };
    let status = svc.query_status().context("query the sharing service")?;
    if status.current_state == ServiceState::Stopped {
        return Ok(0);
    }
    let pid = status.process_id.filter(|&p| p != 0).context("find the sharing service's process")?;
    established_connections_of(pid)
}

/// One TCP connection or listener of a process, from [`tcp_connections`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TcpEntry {
    /// `MIB_TCP_STATE_*`.
    pub state: u32,
    pub local_port: u16,
}

/// The IPv4 and IPv6 TCP connections (not listeners) owned by process `pid`.
pub(crate) fn tcp_connections(pid: u32) -> Result<Vec<TcpEntry>> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    let mut out = Vec::new();
    let v4 = tcp_table(AF_INET as u32, TCP_TABLE_OWNER_PID_CONNECTIONS)?;
    // SAFETY: the table holds `MIB_TCPROW_OWNER_PID` rows (AF_INET, an OWNER_PID class).
    for row in unsafe { table_rows::<MIB_TCPROW_OWNER_PID>(&v4) } {
        if row.dwOwningPid == pid {
            out.push(TcpEntry { state: row.dwState, local_port: u16::from_be(row.dwLocalPort as u16) });
        }
    }
    let v6 = tcp_table(AF_INET6 as u32, TCP_TABLE_OWNER_PID_CONNECTIONS)?;
    // SAFETY: the table holds `MIB_TCP6ROW_OWNER_PID` rows (AF_INET6, an OWNER_PID class).
    for row in unsafe { table_rows::<MIB_TCP6ROW_OWNER_PID>(&v6) } {
        if row.dwOwningPid == pid {
            out.push(TcpEntry { state: row.dwState, local_port: u16::from_be(row.dwLocalPort as u16) });
        }
    }
    Ok(out)
}

/// `GetExtendedTcpTable(family, class)` as raw bytes (a `u32` count, then the rows), in a
/// buffer aligned for the rows.
fn tcp_table(family: u32, class: i32) -> Result<Vec<u64>> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::GetExtendedTcpTable;
    let mut size = 0u32;
    let mut buf: Vec<u64> = Vec::new();
    // The table can grow between the size query and the read: ask again a few times.
    for _ in 0..8 {
        // SAFETY: `buf` has room for `size` bytes (or is empty with `size` 0, the size query).
        let err = unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, family, class, 0) };
        match err {
            NO_ERROR => return Ok(buf),
            ERROR_INSUFFICIENT_BUFFER => buf = vec![0u64; (size as usize).div_ceil(8) + 1],
            e => bail!("list the TCP connections: {}", std::io::Error::from_raw_os_error(e as i32)),
        }
    }
    bail!("list the TCP connections: the table kept growing")
}

/// The rows of a table from [`tcp_table`].
///
/// # Safety
/// `buf` must hold a `MIB_TCP*TABLE_OWNER_PID` whose rows are `T`.
unsafe fn table_rows<T: Copy>(buf: &[u64]) -> Vec<T> {
    if buf.is_empty() {
        return Vec::new();
    }
    let base = buf.as_ptr().cast::<u8>();
    // SAFETY: the table starts with its row count; the rows follow at T's alignment (4), and
    // Windows filled `count` of them into the buffer.
    unsafe {
        let count = base.cast::<u32>().read() as usize;
        let rows = base.add(std::mem::align_of::<T>().max(4)).cast::<T>();
        let room = (buf.len() * 8 - 4) / std::mem::size_of::<T>();
        (0..count.min(room)).map(|i| rows.add(i).read_unaligned()).collect()
    }
}

/// How many ESTABLISHED TCP connections process `pid` owns.
pub fn established_connections_of(pid: u32) -> Result<usize> {
    Ok(tcp_connections(pid)?.iter().filter(|c| c.state == MIB_TCP_STATE_ESTAB as u32).count())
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

/// `netsh` from System32 by full path: a bare name is looked up first in the folder of the
/// running exe, which for the installer can be a folder the user writes to.
fn netsh() -> std::process::Command {
    let system_root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    let mut c = std::process::Command::new(system_root.join(r"System32\netsh.exe"));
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
    use windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCP_STATE_LISTEN;

    /// Windows does not pass a service's answer to a user control back to the caller: a 0.3.0
    /// service ignores the idle stop and the call still succeeds. Only a service that started
    /// stopping took it; one still running goes on to the connection check.
    #[test]
    fn only_a_service_that_starts_stopping_took_the_idle_stop() {
        use IdleReply::*;
        assert_eq!(idle_answer(Ok(ServiceState::StopPending)), Answer(IdleStop::Accepted));
        assert_eq!(idle_answer(Ok(ServiceState::Stopped)), Answer(IdleStop::Accepted));
        assert_eq!(idle_answer(Ok(ServiceState::Running)), Answer(IdleStop::Unsupported));
        assert_eq!(idle_answer(Err(Some(ERROR_BUSY as i32))), Answer(IdleStop::Busy));
        assert_eq!(idle_answer(Err(Some(ERROR_SERVICE_NOT_ACTIVE))), Answer(IdleStop::NotRunning));
        assert_eq!(idle_answer(Err(Some(ERROR_INVALID_SERVICE_CONTROL))), Answer(IdleStop::Unsupported));
        assert_eq!(idle_answer(Err(Some(ERROR_CALL_NOT_IMPLEMENTED))), Answer(IdleStop::Unsupported));
        // It went pending between the status query and the control: look again.
        assert_eq!(idle_answer(Err(Some(1061))), Again, "ERROR_SERVICE_CANNOT_ACCEPT_CTRL");
        assert_eq!(idle_answer(Err(Some(5))), Failed, "access denied is an error, not an answer");
        assert_eq!(idle_answer(Err(None)), Failed);
    }

    /// The elevated installer runs from a folder the user can write to: netsh is never looked
    /// up there.
    #[test]
    fn netsh_runs_from_system32() {
        let c = netsh();
        let p = Path::new(c.get_program());
        assert!(p.is_absolute() && p.ends_with(r"System32\netsh.exe") && p.is_file(), "{p:?}");
    }

    #[test]
    fn splits_a_service_command_line() {
        let line = OsStr::new(r#""C:\Program Files\tsft\tsft.exe" --config "D:\a b\tsft.toml" service run"#);
        let want = [r"C:\Program Files\tsft\tsft.exe", "--config", r"D:\a b\tsft.toml", "service", "run"];
        assert_eq!(split_command_line(line), want.map(OsString::from));
        let args: Vec<OsString> = [r"C:\x y\", r#"say "hi""#, "", "plain"].map(OsString::from).into();
        let line = format!(r#""C:\p q\t.exe" {}"#, crate::elevate::quote_args(&args));
        assert_eq!(split_command_line(OsStr::new(&line))[1..], args[..]);
    }

    /// The counter sees this process's own sockets: a listener is not a connection, an
    /// accepted loopback connection is (both of its ends belong to this process).
    #[test]
    fn established_connections_are_counted_for_a_process() {
        use std::net::{TcpListener, TcpStream};
        let pid = std::process::id();
        for addr in ["127.0.0.1:0", "[::1]:0"] {
            let Ok(listener) = TcpListener::bind(addr) else { continue }; // no IPv6 here
            let port = listener.local_addr().unwrap().port();
            let on_port = |state: u32| {
                tcp_connections(pid).unwrap().iter().filter(|c| c.local_port == port && c.state == state).count()
            };
            assert_eq!(on_port(MIB_TCP_STATE_LISTEN as u32), 0, "{addr}: listeners are not listed");
            assert_eq!(on_port(MIB_TCP_STATE_ESTAB as u32), 0, "{addr}: a listener alone is not a connection");
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (server, _) = listener.accept().unwrap();
            assert_eq!(on_port(MIB_TCP_STATE_ESTAB as u32), 1, "{addr}: the accepted end");
            assert!(established_connections_of(pid).unwrap() >= 2, "{addr}: both ends are this process's");
            drop((client, server));
        }
        assert_eq!(established_connections_of(0).unwrap(), 0, "pid 0 owns no connections");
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
