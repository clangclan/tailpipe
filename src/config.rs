//! `tailpipe.toml` configuration (spec §8.1 plus server/service settings).

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::proto::DEFAULT_PORT;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Pre-shared key (hex). Every machine in the tailnet that talks to each other uses the same key.
    pub psk: String,
    /// TCP port for control and data connections.
    pub port: u16,
    pub server: ServerConfig,
    pub transfer: TransferConfig,
    pub log: LogConfig,
    pub dev: DevConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// Folder that remote peers can push into / pull from.
    pub root: String,
    pub allow_push: bool,
    pub allow_pull: bool,
    /// Explicit listen addresses. Empty = every Tailscale address on this machine.
    pub bind: Vec<String>,
    pub max_sessions: usize,
    /// Upper bound for the zstd level a pulling client may request (protects server CPU).
    pub max_zstd_level: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TransferConfig {
    /// Choose the session parameters from the measurement of the peer (`crate::tune`);
    /// `false` = use the values below as they are (0.3.0 behaviour).
    pub auto: bool,
    /// Automatic mode: most memory one transfer's slab pool may use, MiB.
    pub memory_budget_mib: u32,
    pub slab_size_mib: u32,
    pub data_streams: u8,
    pub socket_buf_mib: u32,
    pub zstd_level: u8,
    pub zstd_workers: usize,
    pub disk_workers: usize,
    pub reader_threads: usize,
    pub max_pool_slabs_tx: usize,
    pub max_pool_slabs_rx: usize,
    pub heartbeat_timeout_s: u64,
    /// Extra mtime tolerance when deciding whether an existing file is up to date.
    pub mtime_tolerance_ms: u64,

    /// Automatic mode: the exact socket buffer size in bytes chosen by `tune::apply`
    /// (`socket_buf_mib` holds it rounded up). Not part of the config file.
    #[serde(skip)]
    pub socket_buf_bytes: Option<usize>,

    /// Test hook: drop data stream 0 once after this many blocks were written to it.
    #[serde(skip)]
    pub debug_drop_stream_after: Option<u64>,
    /// Test hook: the sender aborts the session after this many blocks were acknowledged.
    #[serde(skip)]
    pub debug_abort_after_acks: Option<u64>,
    /// Test hook: the sender's stall timeout in milliseconds instead of 60 s.
    #[serde(skip)]
    pub debug_stall_timeout_ms: Option<u64>,
    /// Test hook: give block zero a bad checksum for this many writes.
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) bad_checksum_writes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct LogConfig {
    /// Log file used by the Windows service. Empty = `tailpipe.log` next to the config file.
    pub file: String,
    pub verbose: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct DevConfig {
    /// Testing only: accept and dial loopback addresses in addition to Tailscale ones.
    pub allow_loopback: bool,
    /// Test hook: maximum entries in one folder listing (default [`crate::server::LIST_LIMIT`]).
    #[serde(skip)]
    pub list_limit: Option<usize>,
    /// Test hook: walk listed folders for their sizes in the smallest slices (a few dozen
    /// entries), pausing this long after each unfinished one, so a walk has progress steps.
    #[serde(skip)]
    pub dir_size_slow_ms: Option<u64>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            psk: String::new(),
            port: DEFAULT_PORT,
            server: ServerConfig::default(),
            transfer: TransferConfig::default(),
            log: LogConfig::default(),
            dev: DevConfig::default(),
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            root: String::new(),
            allow_push: true,
            allow_pull: true,
            bind: Vec::new(),
            max_sessions: 2,
            max_zstd_level: 9,
        }
    }
}

impl Default for TransferConfig {
    fn default() -> Self {
        TransferConfig {
            auto: true,
            memory_budget_mib: 256,
            slab_size_mib: 4,
            data_streams: 4,
            socket_buf_mib: 8,
            zstd_level: 1,
            zstd_workers: 4,
            disk_workers: 4,
            reader_threads: 2,
            max_pool_slabs_tx: 64,
            max_pool_slabs_rx: 96,
            heartbeat_timeout_s: 10,
            mtime_tolerance_ms: 0,
            socket_buf_bytes: None,
            debug_drop_stream_after: None,
            debug_abort_after_acks: None,
            debug_stall_timeout_ms: None,
            #[cfg(test)]
            bad_checksum_writes: 0,
        }
    }
}

impl TransferConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!((64..=4096).contains(&self.memory_budget_mib), "transfer.memory_budget_mib must be 64..=4096");
        ensure!((1..=16).contains(&self.slab_size_mib), "transfer.slab_size_mib must be 1..=16");
        ensure!((1..=8).contains(&self.data_streams), "transfer.data_streams must be 1..=8");
        ensure!((1..=64).contains(&self.socket_buf_mib), "transfer.socket_buf_mib must be 1..=64");
        ensure!((1..=19).contains(&self.zstd_level), "transfer.zstd_level must be 1..=19");
        ensure!((1..=32).contains(&self.zstd_workers), "transfer.zstd_workers must be 1..=32");
        ensure!((1..=32).contains(&self.disk_workers), "transfer.disk_workers must be 1..=32");
        ensure!((1..=8).contains(&self.reader_threads), "transfer.reader_threads must be 1..=8");
        ensure!(self.max_pool_slabs_tx >= MIN_POOL_SLABS, "transfer.max_pool_slabs_tx must be >= {MIN_POOL_SLABS}");
        ensure!(self.max_pool_slabs_rx >= MIN_POOL_SLABS, "transfer.max_pool_slabs_rx must be >= {MIN_POOL_SLABS}");
        ensure!(self.heartbeat_timeout_s >= 3, "transfer.heartbeat_timeout_s must be >= 3");
        Ok(())
    }

    pub fn socket_buf(&self) -> usize {
        self.socket_buf_bytes.unwrap_or(self.socket_buf_mib as usize * 1024 * 1024)
    }
}

pub(crate) const MIN_POOL_SLABS: usize = 8;

impl Config {
    pub fn psk_bytes(&self) -> Result<Vec<u8>> {
        ensure!(
            !self.psk.is_empty(),
            "psk is empty: run `tailpipe-cli init` or `tailpipe-cli keygen` and put the key in tailpipe.toml"
        );
        parse_psk(&self.psk)
    }

    pub fn validate(&self) -> Result<()> {
        self.psk_bytes()?;
        self.transfer.validate()?;
        ensure!(self.server.max_sessions >= 1, "server.max_sessions must be >= 1");
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Config> {
        if !path.exists() {
            bail!("config file {} not found (create one with `tailpipe-cli init`)", path.display());
        }
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let cfg: Config = toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        cfg.validate().with_context(|| format!("invalid config {}", path.display()))?;
        Ok(cfg)
    }
}

/// The key bytes of `psk` (hex, surrounding blanks ignored): at least 16 bytes.
pub fn parse_psk(psk: &str) -> Result<Vec<u8>> {
    let k = hex::decode(psk.trim()).context("psk must be a hex string")?;
    ensure!(k.len() >= 16, "psk must be at least 16 bytes (32 hex characters)");
    Ok(k)
}

/// The one key rule for the config and the window: what [`Config::validate`] accepts.
pub fn psk_valid(psk: &str) -> bool {
    parse_psk(psk).is_ok()
}

/// Atomically replace `path`, creating parent directories as needed.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    write_atomic_with(path, data, open_temp)
}

pub(crate) fn write_atomic_with(
    path: &Path,
    data: &[u8],
    open: impl Fn(&Path) -> std::io::Result<std::fs::File>,
) -> Result<()> {
    save_atomic(path, data, open, crate::fsio::replace_file_retrying)
}

/// Atomically create `path`. An existing directory entry causes an AlreadyExists error.
pub fn create_atomic(path: &Path, data: &[u8]) -> Result<()> {
    save_atomic(path, data, open_temp, crate::fsio::publish_new_file)
}

fn save_atomic(
    path: &Path,
    data: &[u8],
    open: impl Fn(&Path) -> std::io::Result<std::fs::File>,
    publish: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    use std::io::Write;
    let filename = path.file_name().with_context(|| format!("no file name in {}", path.display()))?;
    ensure!(!filename.as_encoded_bytes().contains(&0), "invalid file name in {}", path.display());
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    // Use the extended-length form for the Win32 publication calls, without resolving the destination entry.
    #[cfg(windows)]
    let dir = &dir.canonicalize().with_context(|| format!("resolve {}", dir.display()))?;
    let dst = dir.join(filename);
    let (tmp, mut f) = TempConfig::create(dir, open)?;
    let written = f.write_all(data).and_then(|()| f.sync_all());
    drop(f);
    written.with_context(|| format!("write temporary config for {}", path.display()))?;
    publish(&tmp.0, &dst).with_context(|| format!("publish {}", path.display()))
}

struct TempConfig(PathBuf);

const TEMP_CONFIG_PREFIX: &str = ".tailpipe-config-";

#[cfg(windows)]
pub(crate) fn is_temp_config_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|s| s.strip_prefix(TEMP_CONFIG_PREFIX)?.strip_suffix(".tmp"))
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

impl TempConfig {
    fn create(dir: &Path, open: impl Fn(&Path) -> std::io::Result<std::fs::File>) -> Result<(Self, std::fs::File)> {
        // A private name for each writer also leaves any legacy `tailpipe.toml.new` entry alone.
        for _ in 0..16 {
            let id = hex::encode(crate::auth::random_bytes::<16>());
            let path = dir.join(format!("{TEMP_CONFIG_PREFIX}{id}.tmp"));
            match open(&path) {
                Ok(file) => return Ok((Self(path), file)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("create temporary config in {}", dir.display())),
            }
        }
        bail!("could not allocate a temporary config in {}", dir.display());
    }
}

impl Drop for TempConfig {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("remove temporary config {}: {e}", self.0.display());
        }
    }
}

fn open_temp(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Remove whatever is at `path` itself (a file, a link, a junction or an empty folder); Ok if nothing is.
pub fn remove_any(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("inspect {}", path.display())),
        Ok(_) => std::fs::remove_file(path)
            .or_else(|_| std::fs::remove_dir(path))
            .with_context(|| format!("remove {}", path.display())),
    }
}

pub const FILE_NAME: &str = "tailpipe.toml";
pub const ENV_VAR: &str = "TAILPIPE_CONFIG";

/// Machine-wide data folder: `%ProgramData%\Tailpipe` on Windows, `~/.config/tailpipe` elsewhere.
pub fn program_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let base =
            std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join("Tailpipe")
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        home.join(".config").join("tailpipe")
    }
}

/// Config file of an installed copy (shared by the service and the GUI).
pub fn program_data_path() -> PathBuf {
    program_data_dir().join(FILE_NAME)
}

/// The config file to use: `--config`, `$TAILPIPE_CONFIG`, `tailpipe.toml` next to the executable
/// (portable copy), the installed config. `None` when neither of the last two exists.
pub fn find(cli: Option<&Path>) -> Option<PathBuf> {
    let env = std::env::var_os(ENV_VAR).map(PathBuf::from);
    let beside = exe_dir().map(|d| d.join(FILE_NAME));
    pick(cli, env, beside, program_data_path(), |p| p.exists())
}

fn pick(
    cli: Option<&Path>,
    env: Option<PathBuf>,
    beside_exe: Option<PathBuf>,
    program_data: PathBuf,
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(p) = cli {
        return Some(p.to_path_buf());
    }
    if env.is_some() {
        return env;
    }
    if let Some(p) = beside_exe
        && exists(&p)
    {
        return Some(p);
    }
    exists(&program_data).then_some(program_data)
}

/// Like [`find`], with a writable default for a new config.
pub fn resolve_path(cli: Option<&Path>) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        find(cli).unwrap_or_else(program_data_path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        find(cli).unwrap_or_else(|| exe_dir().map(|d| d.join(FILE_NAME)).unwrap_or_else(|| PathBuf::from(FILE_NAME)))
    }
}

/// `tailpipe.log` in the config file's folder (used when `log.file` is empty).
pub fn default_log_path(config_path: &Path) -> PathBuf {
    config_path.parent().map(Path::to_path_buf).unwrap_or_default().join("tailpipe.log")
}

/// The service log for `cfg` loaded from `config_path`.
pub fn log_path(cfg: &Config, config_path: &Path) -> PathBuf {
    if cfg.log.file.trim().is_empty() { default_log_path(config_path) } else { PathBuf::from(cfg.log.file.trim()) }
}

pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf))
}

pub fn generate_psk() -> String {
    hex::encode(crate::auth::random_bytes::<32>())
}

/// `s` as a TOML string (quoted and escaped).
fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// A commented config file.
pub fn template(psk: &str, root: &str) -> String {
    let (psk, root) = (toml_str(psk), toml_str(root));
    format!(
        r#"# Tailpipe configuration (protocol: TSFT, Tailscale Fast Transfer)
# Use the same psk on every machine that should talk to each other.
psk = {psk}
port = {port}

[server]
# Folder that peers can push into / pull from. Required for `tailpipe-cli serve` and the service.
root = {root}
allow_push = true
allow_pull = true
# Listen addresses. Empty = every Tailscale address (100.64.0.0/10, fd7a:115c:a1e0::/48).
bind = []
max_sessions = 2
# Highest zstd level a pulling client may ask this machine to compress with.
max_zstd_level = 9

[transfer]
# Pick block size, streams, buffers and zstd level from the last measurement of the peer
# (`tailpipe-cli bench <HOST>` or the settings window). false = use the values below.
auto = true
memory_budget_mib = 256  # automatic mode: largest slab pool of one transfer
slab_size_mib = 4        # solid-block size; consider 8 on fast links with spare RAM
data_streams = 4         # parallel TCP streams; raise to 6-8 when RTT > 50 ms
socket_buf_mib = 8       # SO_SNDBUF / SO_RCVBUF
zstd_level = 1           # raise to 3 when the link is <= 200 Mbps
zstd_workers = 4
disk_workers = 4
reader_threads = 2
max_pool_slabs_tx = 64   # sender memory = 64 x slab
max_pool_slabs_rx = 96   # receiver memory = 96 x slab
heartbeat_timeout_s = 10
mtime_tolerance_ms = 0   # set to 2000 for FAT/exFAT destinations

[log]
file = ""                # service log; empty = tailpipe.log next to this file
verbose = false
"#,
        port = DEFAULT_PORT
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_parses_and_validates() {
        let t = template(&generate_psk(), r"D:\Share");
        let cfg: Config = toml::from_str(&t).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.server.root, r"D:\Share");
        assert_eq!(cfg.transfer.max_pool_slabs_rx, 96);
    }

    #[test]
    fn template_escapes_its_values() {
        for root in [r#"D:\a "quoted" \ folder"#, "D:\\two\nlines", r"D:\it's", ""] {
            let t = template(&generate_psk(), root);
            let cfg: Config = toml::from_str(&t).unwrap_or_else(|e| panic!("{root:?}: {e}\n{t}"));
            assert_eq!(cfg.server.root, root);
        }
    }

    #[test]
    fn one_key_rule() {
        let k = |n: usize| "ab".repeat(n / 2);
        assert!(psk_valid(&k(32)) && psk_valid(&k(64)) && psk_valid(&k(128)));
        assert!(psk_valid(&format!(" {}\n", k(64).to_uppercase())));
        assert!(!psk_valid(&k(30)) && !psk_valid(&k(64)[..63]) && !psk_valid("") && !psk_valid(&"g".repeat(64)));
        for n in [30, 32, 64, 128] {
            let cfg = Config { psk: k(n), ..Default::default() };
            assert_eq!(cfg.validate().is_ok(), psk_valid(&cfg.psk), "{n}");
        }
    }

    #[test]
    fn write_atomic_leaves_legacy_temp_entries_alone() {
        let dir =
            std::env::temp_dir().join(format!("tailpipe-atomic-{}", hex::encode(crate::auth::random_bytes::<8>())));
        let sub = dir.join("new");
        let path = sub.join("tailpipe.toml");
        let legacy = sub.join("tailpipe.toml.new");
        write_atomic(&path, b"one").unwrap();
        std::fs::write(&legacy, b"stale").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read(&legacy).unwrap(), b"stale");
        std::fs::remove_file(&legacy).unwrap();
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("data"), b"data").unwrap();
        write_atomic(&path, b"three").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"three");
        assert_eq!(std::fs::read(legacy.join("data")).unwrap(), b"data");
        assert_eq!(std::fs::read_dir(&sub).unwrap().count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_saves_publish_a_complete_file() {
        let dir = std::env::temp_dir().join(format!("tailpipe-save-{}", hex::encode(crate::auth::random_bytes::<8>())));
        let path = dir.join("config.toml");
        let writers: Vec<_> = (0..8).map(|i| vec![b'a' + i; 8192]).collect();
        let start = std::sync::Barrier::new(writers.len());
        std::thread::scope(|scope| {
            for data in &writers {
                let (start, path) = (&start, &path);
                scope.spawn(move || {
                    start.wait();
                    write_atomic(path, data).unwrap();
                });
            }
        });
        assert!(writers.contains(&std::fs::read(&path).unwrap()));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn publication_failure_removes_its_temporary_file() {
        let dir = std::env::temp_dir().join(format!("tailpipe-save-{}", hex::encode(crate::auth::random_bytes::<8>())));
        let path = dir.join("config.toml");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("notes"), b"kept").unwrap();
        assert!(write_atomic(&path, b"other").is_err());
        assert_eq!(std::fs::read(path.join("notes")).unwrap(), b"kept");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn config_search_order() {
        let pd = PathBuf::from("/pd/tailpipe.toml");
        let exe = Some(PathBuf::from("/app/tailpipe.toml"));
        let all = |_: &Path| true;
        let none = |_: &Path| false;
        let cli = Some(Path::new("/c.toml"));
        let env = || Some(PathBuf::from("/e.toml"));
        assert_eq!(pick(cli, env(), exe.clone(), pd.clone(), all), Some("/c.toml".into()));
        assert_eq!(pick(None, env(), exe.clone(), pd.clone(), all), Some("/e.toml".into()));
        assert_eq!(pick(None, None, exe.clone(), pd.clone(), all), exe.clone());
        assert_eq!(pick(None, None, exe.clone(), pd.clone(), |p: &Path| p == pd.as_path()), Some(pd.clone()));
        assert_eq!(pick(None, None, exe, pd, none), None);
    }

    #[test]
    fn log_lives_next_to_the_config() {
        assert_eq!(
            default_log_path(Path::new("/pd/Tailpipe/tailpipe.toml")),
            PathBuf::from("/pd/Tailpipe/tailpipe.log")
        );
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let t = format!("psk = \"{}\"\nbogus = 1\n", generate_psk());
        assert!(toml::from_str::<Config>(&t).is_err());
    }
}
