use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use tailpipe::client::{self, Options};
use tailpipe::config::{self, Config};
use tailpipe::conflict::{CANCELLED, Conflict, OnConflict};
use tailpipe::pathutil::{Location, parse_location};
use tailpipe::session::Summary;
use tailpipe::telemetry::Ui;

#[derive(Parser)]
#[command(
    name = "tailpipe-cli",
    version,
    about = "Tailpipe - fast bulk file transfer between machines on a Tailscale tailnet"
)]
struct Cli {
    /// Config file (default: $TAILPIPE_CONFIG, else tailpipe.toml next to the executable)
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Debug logging
    #[arg(short, long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write a new config file with a fresh pre-shared key
    Init {
        /// Folder this machine shares with its peers (server.root)
        #[arg(long)]
        root: Option<String>,
        /// Overwrite an existing config file
        #[arg(long)]
        force: bool,
    },
    /// Print a new random pre-shared key
    Keygen,
    /// Run the server in this console (Ctrl+C to stop)
    Serve,
    /// Upload: tailpipe-cli push <LOCAL> <HOST>:[REMOTE_DIR]  (LOCAL ending in / or \ = folder contents)
    Push {
        /// Local file or folder
        source: String,
        /// HOST:[REMOTE_DIR] (folder below the server's shared root; created if missing)
        dest: String,
        #[command(flatten)]
        x: XferArgs,
    },
    /// Download: tailpipe-cli pull <HOST>:<REMOTE_PATH> <LOCAL_DIR>
    Pull {
        /// HOST:REMOTE_PATH (file or folder below the server's shared root; trailing / = contents only)
        source: String,
        /// Local folder to download into (created if missing)
        dest: String,
        #[command(flatten)]
        x: XferArgs,
    },
    /// Measure CPU and bandwidth to HOST and store them for automatic mode (about 10 s)
    Bench {
        /// The peer to measure (the same host name or address used for push/pull)
        host: String,
    },
    /// Show this machine's Tailscale addresses
    Addrs,
    /// Manage the Windows service
    #[cfg(windows)]
    Service {
        #[command(subcommand)]
        action: SvcCmd,
    },
}

#[derive(Args, Clone)]
struct XferArgs {
    /// Parallel data streams (1-8)
    #[arg(long)]
    streams: Option<u8>,
    /// zstd level used when this machine sends (1-19)
    #[arg(long)]
    level: Option<u8>,
    /// Solid-block size in MiB (1-16)
    #[arg(long)]
    slab: Option<u32>,
    /// No progress line
    #[arg(short, long)]
    quiet: bool,
    /// Same-name files with different content on the receiving side
    #[arg(long, value_enum, default_value_t = ConflictArg::Ask)]
    on_conflict: ConflictArg,
    #[arg(long, hide = true)]
    debug_drop_stream_after: Option<u64>,
    #[arg(long, hide = true)]
    debug_abort_after_acks: Option<u64>,
}

impl XferArgs {
    fn options(&self) -> Options {
        Options {
            streams: self.streams,
            zstd_level: self.level,
            slab_mib: self.slab,
            ui: Some(if self.quiet { Ui::Quiet } else { Ui::Console }),
            debug_drop_stream_after: self.debug_drop_stream_after,
            debug_abort_after_acks: self.debug_abort_after_acks,
            on_conflict: match self.on_conflict {
                ConflictArg::Ask => OnConflict::Ask(Arc::new(|c: &[Conflict]| {
                    let interactive = std::io::stdin().is_terminal();
                    ask_on_console(c, interactive, &mut std::io::stdin().lock(), &mut std::io::stderr())
                })),
                ConflictArg::Overwrite => OnConflict::Overwrite,
                ConflictArg::Skip => OnConflict::Skip,
            },
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum ConflictArg {
    /// List them and ask before transferring (needs a terminal)
    Ask,
    /// Replace the existing files
    Overwrite,
    /// Keep the existing files
    Skip,
}

const CONFLICTS_SHOWN: usize = 20;

fn already_exist(n: usize) -> String {
    if n == 1 { "1 file already exists".into() } else { format!("{n} files already exist") }
}

/// `--on-conflict ask`: show the conflicts and read one answer for all of them.
fn ask_on_console(
    c: &[Conflict],
    interactive: bool,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> std::result::Result<Vec<bool>, String> {
    let more = c.len().saturating_sub(CONFLICTS_SHOWN);
    if !interactive {
        let _ = writeln!(
            out,
            "{} with different content; rerun with --on-conflict overwrite or --on-conflict skip",
            already_exist(c.len())
        );
        for x in c.iter().take(CONFLICTS_SHOWN) {
            let _ = writeln!(out, "  {}", x.rel);
        }
        if more > 0 {
            let _ = writeln!(out, "  ... and {more} more");
        }
        return Err("conflicts need a decision (--on-conflict)".into());
    }
    let _ = writeln!(out, "{} with different content:", already_exist(c.len()));
    for x in c.iter().take(CONFLICTS_SHOWN) {
        let _ = writeln!(
            out,
            "  {}  (source: {}, {} -> existing: {}, {})",
            x.rel,
            tailpipe::telemetry::fmt_bytes(x.src_size),
            local_time(x.src_mtime_ns),
            tailpipe::telemetry::fmt_bytes(x.dst_size),
            local_time(x.dst_mtime_ns)
        );
    }
    if more > 0 {
        let _ = writeln!(out, "  ... and {more} more");
    }
    loop {
        let _ = write!(out, "Overwrite all [o], skip all [s], cancel [c]? ");
        let _ = out.flush();
        let mut line = String::new();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => return Err(CANCELLED.into()),
            Ok(_) => {}
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "o" => return Ok(vec![true; c.len()]),
            "s" => return Ok(vec![false; c.len()]),
            "c" => return Err(CANCELLED.into()),
            _ => {}
        }
    }
}

fn local_time(ns: i64) -> String {
    chrono::DateTime::from_timestamp(ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000) as u32)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "?".into())
}

#[cfg(windows)]
#[derive(Subcommand)]
enum SvcCmd {
    /// Install and start the service (administrator); adds a firewall rule for Tailscale peers
    Install,
    /// Stop and remove the service and its firewall rule (administrator)
    Uninstall,
    Start,
    Stop,
    Status,
    /// Used by Windows to run the service
    #[command(hide = true)]
    Run,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    #[cfg(windows)]
    if let Cmd::Service { action: SvcCmd::Run } = &cli.cmd {
        let path = config::resolve_path(cli.config.as_deref());
        return match tailpipe::service::run_dispatcher(path) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    let level = if cli.verbose { log::LevelFilter::Debug } else { log::LevelFilter::Info };
    let _ = tailpipe::logger::init(level, true, None);
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            log::error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn load(cli: &Cli) -> Result<(Config, PathBuf)> {
    let path = config::resolve_path(cli.config.as_deref());
    Ok((Config::load(&path)?, path))
}

fn run(cli: Cli) -> Result<ExitCode> {
    match &cli.cmd {
        Cmd::Init { root, force } => {
            let path = config::resolve_path(cli.config.as_deref());
            let root = root.clone().unwrap_or_default();
            let data = config::template(&config::generate_psk(), &root);
            if *force {
                config::write_atomic(&path, data.as_bytes())?;
            } else if let Err(e) = config::create_atomic(&path, data.as_bytes()) {
                if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) {
                    bail!("{} already exists (use --force to overwrite)", path.display());
                }
                return Err(e);
            }
            println!("wrote {}", path.display());
            if root.is_empty() {
                println!("set server.root before running `tailpipe-cli serve` on this machine");
            }
            println!("copy the same psk to every machine that should talk to this one");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Keygen => {
            println!("{}", config::generate_psk());
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Addrs => {
            let a = tailpipe::net::tailscale_addrs();
            if a.is_empty() {
                println!("no Tailscale address found");
            }
            for ip in a {
                println!("{ip}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Serve => {
            let (cfg, path) = load(&cli)?;
            log::info!("tailpipe {} using {}", env!("CARGO_PKG_VERSION"), path.display());
            let (tx, rx) = crossbeam_channel::bounded::<()>(1);
            ctrlc_stop(tx);
            let r = tailpipe::server::serve(cfg, Ui::Log, rx);
            SERVE_DONE.store(true, std::sync::atomic::Ordering::SeqCst);
            r?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Bench { host } => {
            let (cfg, _) = load(&cli)?;
            bench(&cfg, host)?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Push { source, dest, x } => {
            let (cfg, _) = load(&cli)?;
            if let Location::Remote { .. } = parse_location(source) {
                bail!("push takes a local source; to download use `tailpipe-cli pull {source} <LOCAL_DIR>`");
            }
            let Location::Remote { host, path } = parse_location(dest) else {
                bail!("destination must look like HOST:[DIR], e.g. my-nas:backup/2026");
            };
            finish(client::push(&cfg, source, &host, &path, &x.options())?)
        }
        Cmd::Pull { source, dest, x } => {
            let (cfg, _) = load(&cli)?;
            let Location::Remote { host, path } = parse_location(source) else {
                bail!("source must look like HOST:PATH, e.g. my-nas:photos/2026");
            };
            if let Location::Remote { .. } = parse_location(dest) {
                bail!("pull takes a local destination folder");
            }
            finish(client::pull(&cfg, &host, &path, dest, &x.options())?)
        }
        #[cfg(windows)]
        Cmd::Service { action } => {
            use tailpipe::service::{self as svc, FIREWALL_RULE, SERVICE_NAME};
            match action {
                SvcCmd::Install => service_install(&config::resolve_path(cli.config.as_deref()))?,
                SvcCmd::Uninstall => {
                    if !svc::remove_service(SERVICE_NAME)? {
                        bail!("the service `{SERVICE_NAME}` is not installed");
                    }
                    svc::firewall_delete(FIREWALL_RULE);
                    println!("service `{SERVICE_NAME}` and its firewall rule removed");
                }
                SvcCmd::Start => {
                    svc::start_service(SERVICE_NAME)?;
                    println!("service started");
                }
                SvcCmd::Stop => {
                    svc::stop_service(SERVICE_NAME, std::time::Duration::from_secs(20))?;
                    println!("service stopped");
                }
                SvcCmd::Status => match svc::query(SERVICE_NAME) {
                    Some(state) => println!("service `{SERVICE_NAME}`: {state:?}"),
                    None => println!("service `{SERVICE_NAME}`: not installed"),
                },
                SvcCmd::Run => unreachable!("handled in main"),
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// `service install`: run this exe as the service with `config_path`, open the firewall, start it.
#[cfg(windows)]
fn service_install(config_path: &std::path::Path) -> Result<()> {
    use tailpipe::service::{self as svc, FIREWALL_RULE, SERVICE_NAME};
    let cfg = config::Config::load(config_path)?;
    if cfg.server.root.trim().is_empty() {
        bail!("set server.root in {} before installing the service", config_path.display());
    }
    let abs = std::path::absolute(config_path)?;
    let exe = std::env::current_exe()?;
    let args = vec!["--config".into(), abs.clone().into_os_string(), "service".into(), "run".into()];
    svc::install_service(&exe, args)?;
    println!("service `{SERVICE_NAME}` installed (config: {})", abs.display());
    match svc::firewall_add(FIREWALL_RULE, &exe, cfg.port) {
        Ok(()) => println!("firewall rule `{FIREWALL_RULE}` added (TCP {} from Tailscale addresses)", cfg.port),
        Err(e) => eprintln!("warning: {e:#}"),
    }
    svc::start_service(SERVICE_NAME)?;
    println!("service started; log: {}", config::log_path(&cfg, &abs).display());
    Ok(())
}

/// `bench <HOST>`: measure, store and show what automatic mode will use.
fn bench(cfg: &Config, host: &str) -> Result<()> {
    use tailpipe::bench::{self as b, DirResult};
    use tailpipe::tune::{self, Profile, Store};
    println!("measuring zstd speed on this machine...");
    let cpu = tune::cpu_bench();
    let steps = ["upload, 1 stream", "upload, 4 streams", "download, 1 stream", "download, 4 streams"];
    println!("measuring the network to {host} (about 10 s)...");
    let net = b::network(cfg, host, &tailpipe::abort::Abort::new(), |step| {
        let what = steps.get(step as usize - 1).copied().unwrap_or("");
        println!("  step {step}/4: {what}");
    })?;
    let measured_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default();
    let profile = Profile { measured_at, version: env!("CARGO_PKG_VERSION").into(), net, cpu };
    let store = Store::open(&Store::default_path());
    store.put(host, &profile)?;

    let mbps = |bps: f64| format!("{:.1} MB/s", bps / 1e6);
    let line = |name: &str, d: &DirResult| {
        let retrans = match d.four.retrans_pct.or(d.one.retrans_pct) {
            Some(r) => format!(", {r:.1}% retransmitted"),
            None => String::new(),
        };
        println!(
            "{name}: 1 stream {}, 4 streams {}, RTT {:.1} ms{retrans}",
            mbps(d.one.bytes_per_sec),
            mbps(d.four.bytes_per_sec),
            d.one.rtt_ms.min(d.four.rtt_ms)
        );
    };
    line("upload  ", &profile.net.up);
    line("download", &profile.net.down);
    let speeds: Vec<String> = profile.cpu.zstd_mbps.iter().map(|(l, m)| format!("level {l} {m:.0} MB/s")).collect();
    println!("CPU: {} logical processors; zstd per thread: {}", profile.cpu.cores, speeds.join(", "));
    println!("saved to {}", store.path().display());
    println!("push parameters: {}", tune::choose(Some(&profile), true, &cfg.transfer));
    println!(
        "pull parameters: {} (the server caps zstd at its own max_zstd_level)",
        tune::choose(Some(&profile), false, &cfg.transfer)
    );
    if !cfg.transfer.auto {
        println!("note: transfer.auto is off in the config, so transfers use the [transfer] values instead");
    }
    Ok(())
}

fn finish(s: Summary) -> Result<ExitCode> {
    for l in s.lines() {
        if l.starts_with("  FAILED") {
            log::warn!("{}", l.trim_start());
        } else {
            log::info!("{l}");
        }
    }
    Ok(if s.ok() { ExitCode::SUCCESS } else { ExitCode::from(2) })
}

/// `serve` has returned (its shutdown is complete).
static SERVE_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static STOP: std::sync::OnceLock<crossbeam_channel::Sender<()>> = std::sync::OnceLock::new();

/// Stop the console server on Ctrl+C / Ctrl+Break (and closing the console window) through
/// the normal shutdown: sessions are aborted, receivers write their checkpoints and peers
/// are told why. A second Ctrl+C ends the process at once.
fn ctrlc_stop(tx: crossbeam_channel::Sender<()>) {
    let _ = STOP.set(tx);
    #[cfg(windows)]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        use windows_sys::Win32::Foundation::BOOL;
        use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
        static SEEN: AtomicBool = AtomicBool::new(false);
        unsafe extern "system" fn handler(ctrl: u32) -> BOOL {
            if SEEN.swap(true, Ordering::SeqCst) {
                return 0; // the default handler ends the process
            }
            eprintln!("stopping (press Ctrl+C again to quit at once)");
            if let Some(tx) = STOP.get() {
                let _ = tx.try_send(());
            }
            if ctrl != CTRL_C_EVENT && ctrl != CTRL_BREAK_EVENT {
                // Console closing / logoff / shutdown: Windows ends the process when we
                // return, so give the shutdown a few seconds first.
                let t = std::time::Instant::now();
                while !SERVE_DONE.load(Ordering::SeqCst) && t.elapsed() < std::time::Duration::from_millis(4500) {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
            1
        }
        // SAFETY: registers a plain function with no captured state; it only touches statics.
        if unsafe { SetConsoleCtrlHandler(Some(handler), 1) } == 0 {
            log::warn!("could not install the Ctrl+C handler: {}", std::io::Error::last_os_error());
        }
    }
    #[cfg(unix)]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        static SIGNALLED: AtomicBool = AtomicBool::new(false);
        extern "C" fn handler(_: libc::c_int) {
            if SIGNALLED.swap(true, Ordering::SeqCst) {
                // SAFETY: `_exit` is async-signal-safe.
                unsafe { libc::_exit(130) };
            }
        }
        // SAFETY: the handler only touches an atomic and calls `_exit`, both async-signal-safe.
        unsafe {
            libc::signal(libc::SIGINT, handler as extern "C" fn(libc::c_int) as libc::sighandler_t);
            libc::signal(libc::SIGTERM, handler as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
        let _ = std::thread::Builder::new().name("signals".into()).spawn(|| {
            while !SIGNALLED.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            eprintln!("stopping (press Ctrl+C again to quit at once)");
            if let Some(tx) = STOP.get() {
                let _ = tx.try_send(());
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conflicts(n: usize) -> Vec<Conflict> {
        (0..n)
            .map(|i| Conflict {
                rel: format!("f{i}.txt"),
                src_size: 2048,
                src_mtime_ns: 1_764_000_000_000_000_000,
                dst_size: 1024,
                dst_mtime_ns: 1_763_000_000_000_000_000,
            })
            .collect()
    }

    #[test]
    fn console_ask_needs_a_terminal() {
        let mut out = Vec::new();
        let e = ask_on_console(&conflicts(25), false, &mut &b"o\n"[..], &mut out).unwrap_err();
        assert!(e.contains("--on-conflict"), "{e}");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("25 files already exist") && text.contains("f19.txt") && !text.contains("f20.txt"));
        assert!(text.contains("and 5 more"));
        let mut out = Vec::new();
        let _ = ask_on_console(&conflicts(1), false, &mut &b""[..], &mut out);
        assert!(String::from_utf8(out).unwrap().starts_with("1 file already exists with"));
    }

    #[test]
    fn console_ask_reads_one_answer_for_all() {
        let c = conflicts(2);
        let mut out = Vec::new();
        assert_eq!(ask_on_console(&c, true, &mut &b"x\nS\n"[..], &mut out).unwrap(), [false, false]);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("f0.txt  (source: 2.00 KiB"), "{text}");
        assert_eq!(text.matches("Overwrite all [o]").count(), 2);
        assert_eq!(ask_on_console(&c, true, &mut &b"o\n"[..], &mut Vec::new()).unwrap(), [true, true]);
        assert_eq!(ask_on_console(&c, true, &mut &b"c\n"[..], &mut Vec::new()).unwrap_err(), CANCELLED);
        assert_eq!(ask_on_console(&c, true, &mut &b""[..], &mut Vec::new()).unwrap_err(), CANCELLED);
    }
}
