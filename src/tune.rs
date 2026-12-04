//! Automatic transfer parameters (design: auto-tune §3-§5): the CPU benchmark, the per-host
//! measurement store and the rules that turn measurements into session parameters.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::bench::NetProfile;
use crate::config::TransferConfig;

/// zstd levels the CPU benchmark measures and the adaptive controller steps through.
pub const LEVELS: [u8; 4] = [1, 3, 6, 9];

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CpuProfile {
    /// Logical processors.
    pub cores: u32,
    /// `(level, MB/s of input on one thread)` for every level in [`LEVELS`].
    pub zstd_mbps: Vec<(u8, f64)>,
}

impl CpuProfile {
    /// Single-thread speed for `level` in bytes per second (the nearest measured level at or below it).
    pub fn speed(&self, level: u8) -> Option<f64> {
        self.zstd_mbps.iter().filter(|(l, _)| *l <= level).max_by_key(|(l, _)| *l).map(|(_, m)| m * 1e6)
    }
}

/// About 0.3 s: zstd speed on 4 MiB of synthetic, moderately compressible data.
pub fn cpu_bench() -> CpuProfile {
    unimplemented!("plan Task 3")
}

/// One host's last measurement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    /// Unix seconds.
    pub measured_at: i64,
    /// Tailpipe version that measured.
    pub version: String,
    pub net: NetProfile,
    pub cpu: CpuProfile,
}

/// `tuning.json`: `{"hosts": {"<host>": Profile}}`, keyed by the job's host string.
pub struct Store {
    path: PathBuf,
}

impl Store {
    /// `%LOCALAPPDATA%\Tailpipe\tuning.json` on Windows, `~/.config/tailpipe/tuning.json` elsewhere.
    pub fn default_path() -> PathBuf {
        #[cfg(windows)]
        let base =
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("Tailpipe");
        #[cfg(not(windows))]
        let base = crate::config::program_data_dir();
        base.join("tuning.json")
    }
    pub fn open(path: &Path) -> Store {
        Store { path: path.to_path_buf() }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// Every stored host (an unreadable or missing file is empty).
    pub fn all(&self) -> BTreeMap<String, Profile> {
        std::fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice::<StoreFile>(&b).ok())
            .map(|f| f.hosts)
            .unwrap_or_default()
    }
    pub fn get(&self, host: &str) -> Option<Profile> {
        self.all().remove(host)
    }
    /// Replace `host`'s entry, written atomically.
    pub fn put(&self, host: &str, p: &Profile) -> Result<()> {
        let mut hosts = self.all();
        hosts.insert(host.to_string(), p.clone());
        let mut text = serde_json::to_vec_pretty(&StoreFile { hosts })?;
        text.push(b'\n');
        crate::config::write_atomic(&self.path, &text)
    }
}

#[derive(Serialize, Deserialize, Default)]
struct StoreFile {
    #[serde(default)]
    hosts: BTreeMap<String, Profile>,
}

#[cfg(test)]
mod store_tests {
    use super::*;

    #[test]
    fn store_round_trip_and_missing_file() {
        let dir = std::env::temp_dir().join(format!("tailpipe-tune-{}", hex::encode(crate::auth::random_bytes::<8>())));
        let st = Store::open(&dir.join("tuning.json"));
        assert!(st.all().is_empty());
        let p = Profile {
            measured_at: 1_780_000_000,
            version: "0.4.0".into(),
            net: NetProfile::default(),
            cpu: CpuProfile { cores: 8, zstd_mbps: vec![(1, 500.0), (3, 300.0)] },
        };
        st.put("desk-pc", &p).unwrap();
        st.put("home-nas", &p).unwrap();
        assert_eq!(st.get("desk-pc"), Some(p.clone()));
        assert_eq!(st.all().len(), 2);
        assert_eq!(p.cpu.speed(6), Some(300e6));
        assert_eq!(p.cpu.speed(0), None);
        std::fs::write(st.path(), b"{not json").unwrap();
        assert!(st.all().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// Session parameters for one transfer direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Params {
    pub slab_mib: u32,
    pub streams: u8,
    /// SO_SNDBUF / SO_RCVBUF for the data connections, bytes.
    pub socket_buf: usize,
    pub pool_tx: usize,
    pub pool_rx: usize,
    /// Starting zstd level (also what HELLO asks for in a pull).
    pub zstd_level: u8,
    pub zstd_workers: usize,
    /// Let the sender move the zstd level (`client_flag::ADAPTIVE_ZSTD` in a pull).
    pub adaptive: bool,
}

/// Parameters for sending (`push = true`, uses `net.up`) or receiving (`net.down`).
/// Without a profile: the 0.3.0 defaults from `t` with `adaptive = true`.
/// `t.auto == false` is the caller's business (it does not call this).
pub fn choose(profile: Option<&Profile>, push: bool, t: &TransferConfig) -> Params {
    let _ = (profile, push, t);
    unimplemented!("plan Task 3")
}

/// Overwrite `t`'s session fields with `p` (slab, streams, buffers, pools, zstd).
pub fn apply(t: &mut TransferConfig, p: &Params) {
    let _ = (t, p);
    unimplemented!("plan Task 3")
}
