//! Updates from GitHub releases (docs/superpowers/specs/2026-12-04-release-updates-design.md).
//!
//! A release `v<version>` carries `tailpipe.exe`, `tailpipe-cli.exe`, [`MANIFEST`] (version,
//! sizes, SHA-256) and [`SIGNATURE`], an Ed25519 signature of [`SIGN_CONTEXT`] + the manifest
//! bytes. Only a manifest signed by [`RELEASE_KEY`] and newer than this build is offered.

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The project's releases page; files are fetched below it without the GitHub API.
pub const RELEASES: &str = "https://github.com/clangclan/tailpipe/releases";
pub const MANIFEST: &str = "tailpipe-update.json";
pub const SIGNATURE: &str = "tailpipe-update.json.sig";
/// The signed bytes are `SIGN_CONTEXT` followed by the manifest file's bytes.
pub const SIGN_CONTEXT: &[u8] = b"Tailpipe update v1\0";
/// Public half of the release signing key. The private half never enters the repo.
pub const RELEASE_KEY: [u8; 32] = [
    0xa8, 0xdc, 0xe7, 0x6b, 0xfc, 0xa9, 0x37, 0x42, 0x3f, 0x45, 0xa0, 0xf4, 0xf7, 0xdf, 0x0b, 0xfe, 0x77, 0xb7, 0x07,
    0xfd, 0x88, 0xee, 0x63, 0x10, 0x38, 0x72, 0xe0, 0xf5, 0x99, 0xdb, 0x42, 0x8e,
];
pub const MAX_MANIFEST: u64 = 64 * 1024;
pub const MAX_EXE: u64 = 256 * 1024 * 1024;
/// The files a manifest may name; the first is required.
pub const FILES: [&str; 2] = ["tailpipe.exe", "tailpipe-cli.exe"];

/// Connect timeout, time to the response headers, and the longest silence while reading.
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest accepted version string (it becomes a URL segment and a folder name).
const MAX_VERSION_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    pub files: Vec<FileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub size: u64,
    /// Lowercase hex.
    pub sha256: String,
}

impl Manifest {
    /// The manifest for `files` (each read and hashed; named by its file name).
    pub fn for_files(version: &str, files: &[PathBuf]) -> Result<Manifest> {
        let mut entries = Vec::with_capacity(files.len());
        for path in files {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .with_context(|| format!("no usable file name: {}", path.display()))?;
            let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
            let mut hasher = Sha256::new();
            let size = std::io::copy(&mut file, &mut hasher).with_context(|| format!("read {}", path.display()))?;
            entries.push(FileEntry { name: name.into(), size, sha256: hex::encode(hasher.finalize()) });
        }
        Ok(Manifest { version: version.into(), files: entries })
    }

    /// The bytes to publish as [`MANIFEST`] (and to sign).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(self).expect("a manifest always serializes");
        bytes.push(b'\n');
        bytes
    }
}

/// Compare dotted versions and prerelease identifiers in SemVer order. A leading `v` and
/// build metadata are ignored, and missing trailing components count as zero.
pub fn version_newer(a: &str, b: &str) -> bool {
    use std::cmp::Ordering::{Equal, Greater, Less};
    fn parts(v: &str) -> (&str, Option<&str>) {
        let core = v.split('+').next().unwrap_or_default();
        core.split_once('-').map_or((core, None), |(core, pre)| (core, Some(pre)))
    }
    fn decimal(a: &str, b: &str) -> std::cmp::Ordering {
        let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    }
    let (a, b) = (a.trim().trim_start_matches('v'), b.trim().trim_start_matches('v'));
    if !valid_version(a) || !valid_version(b) {
        return false;
    }
    let ((a, a_pre), (b, b_pre)) = (parts(a), parts(b));
    let count = a.split('.').count().max(b.split('.').count());
    let pad = |v| std::iter::repeat_n(v, count);
    for (a, b) in a.split('.').chain(pad("0")).zip(b.split('.').chain(pad("0"))).take(count) {
        match decimal(a, b) {
            Greater => return true,
            Less => return false,
            Equal => {}
        }
    }
    match (a_pre, b_pre) {
        (None, Some(_)) => true,
        (Some(a), Some(b)) => {
            let mut b = b.split('.');
            for a in a.split('.') {
                let Some(b) = b.next() else { return true };
                let numeric = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
                let order = match (numeric(a), numeric(b)) {
                    (true, true) => decimal(a, b),
                    (true, false) => Less,
                    (false, true) => Greater,
                    (false, false) => a.cmp(b),
                };
                if order != Equal {
                    return order == Greater;
                }
            }
            false
        }
        _ => false,
    }
}

/// Numeric components with optional dotted prerelease and build identifiers.
fn valid_version(v: &str) -> bool {
    if v.len() > MAX_VERSION_LEN {
        return false;
    }
    let (v, build) = v.split_once('+').map_or((v, None), |(v, build)| (v, Some(build)));
    let (core, pre) = v.split_once('-').map_or((v, None), |(v, pre)| (v, Some(pre)));
    let identifiers =
        |s: &str| s.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    core.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && pre.is_none_or(identifiers)
        && build.is_none_or(identifiers)
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn signed_bytes(manifest: &[u8]) -> Vec<u8> {
    [SIGN_CONTEXT, manifest].concat()
}

/// Hex Ed25519 signature of [`SIGN_CONTEXT`] + `manifest`.
pub fn sign(key: &ed25519_dalek::SigningKey, manifest: &[u8]) -> String {
    use ed25519_dalek::Signer;
    hex::encode(key.sign(&signed_bytes(manifest)).to_bytes())
}

/// Check `sig_hex` over `manifest` with `public`, then parse and validate the manifest.
pub fn verify(public: &[u8; 32], manifest: &[u8], sig_hex: &str) -> Result<Manifest> {
    ensure!(manifest.len() as u64 <= MAX_MANIFEST, "update manifest is too large ({} bytes)", manifest.len());
    let sig_hex = sig_hex.trim();
    ensure!(is_lower_hex(sig_hex, 128), "update signature is not 128 lowercase hex characters");
    let mut sig = [0u8; 64];
    hex::decode_to_slice(sig_hex, &mut sig).context("update signature is not hex")?;
    let key = ed25519_dalek::VerifyingKey::from_bytes(public).context("release public key is invalid")?;
    key.verify_strict(&signed_bytes(manifest), &ed25519_dalek::Signature::from_bytes(&sig))
        .map_err(|_| anyhow!("update signature does not match the release key"))?;
    let m: Manifest = serde_json::from_slice(manifest).context("update manifest is not valid JSON")?;
    validate(&m)?;
    Ok(m)
}

fn validate(m: &Manifest) -> Result<()> {
    ensure!(valid_version(&m.version), "update manifest has an invalid version {:?}", m.version);
    let mut seen = HashSet::new();
    for f in &m.files {
        ensure!(FILES.contains(&f.name.as_str()), "update manifest names an unknown file {:?}", f.name);
        ensure!(seen.insert(f.name.as_str()), "update manifest names {} twice", f.name);
        ensure!(f.size <= MAX_EXE, "{} is too large ({} bytes)", f.name, f.size);
        ensure!(is_lower_hex(&f.sha256, 64), "{} has an invalid SHA-256 {:?}", f.name, f.sha256);
    }
    ensure!(seen.contains(FILES[0]), "update manifest lacks {}", FILES[0]);
    Ok(())
}

/// Where releases come from: GitHub, or a test server.
#[derive(Debug, Clone)]
pub struct Source {
    /// e.g. [`RELEASES`]; no trailing `/`.
    pub base: String,
    pub key: [u8; 32],
}

impl Source {
    pub fn github() -> Source {
        Source { base: RELEASES.into(), key: RELEASE_KEY }
    }

    /// `{base}/latest/download/{name}`
    pub fn latest_url(&self, name: &str) -> String {
        format!("{}/latest/download/{name}", self.base)
    }

    /// `{base}/download/v{version}/{name}`
    pub fn file_url(&self, version: &str, name: &str) -> String {
        format!("{}/download/v{version}/{name}", self.base)
    }
}

/// An agent that follows redirects (GitHub's `/latest/download/` answers 302).
fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(HTTP_TIMEOUT))
        .timeout_recv_response(Some(HTTP_TIMEOUT))
        .timeout_per_read(Some(HTTP_TIMEOUT))
        .user_agent(concat!("tailpipe/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// GET `url` whole, refusing a body over [`MAX_MANIFEST`].
fn get_small(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    let mut resp = agent.get(url).call().with_context(|| format!("GET {url}"))?;
    resp.body_mut().with_config().limit(MAX_MANIFEST).read_to_vec().with_context(|| format!("read {url}"))
}

/// The newest signed release if it is newer than `current`; `Ok(None)` when up to date.
pub fn check(src: &Source, current: &str) -> Result<Option<Manifest>> {
    #[derive(Deserialize)]
    struct VersionOnly {
        version: String,
    }
    let agent = agent();
    let manifest = get_small(&agent, &src.latest_url(MANIFEST))?;
    // Only the version is read before the signature is checked, and only to build its URL.
    let unverified: VersionOnly = serde_json::from_slice(&manifest).context("update manifest is not valid JSON")?;
    ensure!(valid_version(&unverified.version), "update manifest has an invalid version {:?}", unverified.version);
    let sig = get_small(&agent, &src.file_url(&unverified.version, SIGNATURE))?;
    let sig = std::str::from_utf8(&sig).context("update signature is not text")?;
    let m = verify(&src.key, &manifest, sig)?;
    Ok(version_newer(&m.version, current).then_some(m))
}

/// Download the signed manifest and each file into a fresh `dir`, checking size and SHA-256.
/// `progress(done, total)` is called as executable bytes arrive; setting `cancel` stops.
pub fn download(
    src: &Source,
    m: &Manifest,
    dir: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf> {
    // The names and version become paths and URLs; never trust an unchecked manifest.
    validate(m)?;
    fs::create_dir(dir).with_context(|| format!("create {}", dir.display()))?;
    let result = download_into(src, m, dir, cancel, progress);
    if result.is_err() {
        let _ = fs::remove_dir_all(dir);
    }
    result
}

fn download_into(
    src: &Source,
    m: &Manifest,
    dir: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf> {
    let agent = agent();
    let manifest = get_small(&agent, &src.file_url(&m.version, MANIFEST))?;
    let sig = get_small(&agent, &src.file_url(&m.version, SIGNATURE))?;
    let verified = verify(&src.key, &manifest, std::str::from_utf8(&sig).context("update signature is not text")?)?;
    ensure!(verified == *m, "the signed release manifest changed; check for updates again");
    for (name, data) in [(MANIFEST, manifest), (SIGNATURE, sig)] {
        let path = dir.join(name);
        File::create_new(&path)?.write_all(&data).with_context(|| format!("write {}", path.display()))?;
    }
    let total: u64 = m.files.iter().map(|f| f.size).sum();
    let mut done = 0u64;
    progress(done, total);
    let mut buf = vec![0u8; 64 * 1024];
    for f in &m.files {
        if cancel.load(Ordering::Relaxed) {
            bail!("update download cancelled");
        }
        let url = src.file_url(&m.version, &f.name);
        let resp = agent.get(&url).call().with_context(|| format!("GET {url}"))?;
        let mut body = resp.into_body().into_reader();
        let part = dir.join(format!("{}.part", f.name));
        let mut out = File::create_new(&part).with_context(|| format!("create {}", part.display()))?;
        let mut hasher = Sha256::new();
        let mut got = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("update download cancelled");
            }
            let n = match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e).with_context(|| format!("download {} failed after {got} bytes", f.name)),
            };
            got += n as u64;
            ensure!(got <= f.size, "{} is larger than its manifest size of {} bytes", f.name, f.size);
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n]).with_context(|| format!("write {}", part.display()))?;
            done += n as u64;
            progress(done, total);
        }
        ensure!(got == f.size, "{} ended after {got} of {} bytes", f.name, f.size);
        out.sync_all().with_context(|| format!("flush {}", part.display()))?;
        drop(out);
        ensure!(hex::encode(hasher.finalize()) == f.sha256, "{} does not match its SHA-256", f.name);
        let exe = dir.join(&f.name);
        crate::fsio::retry_replace(&exe, || crate::fsio::publish_new_file(&part, &exe))
            .with_context(|| format!("rename {}", part.display()))?;
    }
    Ok(dir.join(FILES[0]))
}

/// `%LOCALAPPDATA%\Tailpipe\update-requests` (Windows); `None` elsewhere or without the variable.
pub fn staging_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|d| PathBuf::from(d).join("Tailpipe").join("update-requests"))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// `%LOCALAPPDATA%\Tailpipe\update`: where 0.3.0 windows downloaded updates, one folder per
/// version. Nothing uses it any more; [`remove_legacy_downloads`] clears it.
pub fn legacy_download_root() -> Option<PathBuf> {
    staging_root().and_then(|r| r.parent().map(|p| p.join("update")))
}

/// Remove `dir` (0.3.0's download folder), best effort. Links and junctions are removed as
/// links: nothing they point at is touched.
pub fn remove_legacy_downloads(dir: &Path) {
    let Ok(md) = fs::symlink_metadata(dir) else { return };
    let removed = if md.is_symlink() || is_reparse_point(&md) {
        // A link or junction: remove the link itself.
        fs::remove_dir(dir).or_else(|_| fs::remove_file(dir))
    } else if md.is_dir() {
        // std's `remove_dir_all` removes links inside as links and does not follow them.
        fs::remove_dir_all(dir)
    } else {
        return;
    };
    match removed {
        Ok(()) => log::info!("removed the old update downloads in {}", dir.display()),
        Err(e) => log::warn!("could not remove the old update downloads in {}: {e}", dir.display()),
    }
}

#[cfg(windows)]
fn is_reparse_point(md: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_: &fs::Metadata) -> bool {
    false
}

#[cfg(windows)]
pub(crate) fn stage_suffix() -> Result<String> {
    let mut random = [0u8; 16];
    getrandom::getrandom(&mut random).map_err(|e| anyhow!("could not choose an update staging directory: {e}"))?;
    Ok(hex::encode(random))
}

/// Exclusive ownership from the start of a download until its install has finished.
#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct Staging {
    path: PathBuf,
    lease: Option<File>,
}

#[cfg(windows)]
impl Staging {
    const MARKER: &str = "active.lock";

    pub fn new(root: &Path) -> Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        fs::create_dir_all(root)?;
        let path = root.join(format!("request-{}", stage_suffix()?));
        fs::create_dir(&path)?;
        let mut stage = Self { path, lease: None };
        stage.lease = Some(
            fs::OpenOptions::new().write(true).create_new(true).share_mode(0).open(stage.path.join(Self::MARKER))?,
        );
        Ok(stage)
    }

    pub fn release(&self) -> PathBuf {
        self.path.join("release")
    }

    pub fn clean_abandoned(root: &Path) {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT};
        let Ok(entries) = fs::read_dir(root) else { return };
        for entry in entries.flatten() {
            if !entry.file_name().to_str().and_then(|n| n.strip_prefix("request-")).is_some_and(|s| is_lower_hex(s, 32))
            {
                continue;
            }
            if !entry.metadata().is_ok_and(|md| md.is_dir() && md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
            {
                continue;
            }
            let path = entry.path();
            // A stage just created, with no marker yet, and an active stage both fail this open.
            if let Ok(lease) = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path.join(Self::MARKER))
            {
                drop(lease);
                let _ = fs::remove_dir_all(path);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for Staging {
    fn drop(&mut self) {
        drop(self.lease.take());
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
    }

    fn public(seed: u8) -> [u8; 32] {
        key(seed).verifying_key().to_bytes()
    }

    fn entry(name: &str) -> FileEntry {
        FileEntry { name: name.into(), size: 3, sha256: "ab".repeat(32) }
    }

    fn manifest(version: &str, names: &[&str]) -> Vec<u8> {
        Manifest { version: version.into(), files: names.iter().map(|n| entry(n)).collect() }.to_bytes()
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("tailpipe-update-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn sign_then_verify_round_trips() {
        let d = temp_dir("roundtrip");
        let (a, b) = (d.join("tailpipe.exe"), d.join("tailpipe-cli.exe"));
        std::fs::write(&a, b"abc").unwrap();
        std::fs::write(&b, b"cli bytes").unwrap();
        let m = Manifest::for_files("1.2.3-rc.1", &[a, b]).unwrap();
        assert_eq!(m.files[0].name, "tailpipe.exe");
        assert_eq!(m.files[0].size, 3);
        assert_eq!(m.files[1].size, 9);
        assert_eq!(m.files[0].sha256, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let bytes = m.to_bytes();
        let sig = sign(&key(1), &bytes);
        assert_eq!(sig.len(), 128);
        assert!(sig.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
        assert_eq!(verify(&public(1), &bytes, &format!("{sig}\r\n")).unwrap(), m);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn verify_refuses_other_key() {
        let bytes = manifest("1.0.0", &["tailpipe.exe"]);
        let sig = sign(&key(1), &bytes);
        assert!(verify(&public(2), &bytes, &sig).is_err());
    }

    #[test]
    fn verify_refuses_changed_byte() {
        let bytes = manifest("1.0.0", &["tailpipe.exe"]);
        let sig = sign(&key(1), &bytes);
        for i in 0..bytes.len() {
            let mut b = bytes.clone();
            b[i] ^= 1;
            assert!(verify(&public(1), &b, &sig).is_err(), "byte {i}");
        }
        let mut bad = sig.clone();
        bad.replace_range(0..1, if sig.starts_with('0') { "1" } else { "0" });
        assert!(verify(&public(1), &bytes, &bad).is_err());
        assert!(verify(&public(1), &bytes, &sig[..126]).is_err());
        assert_ne!(sig, sig.to_uppercase());
        assert!(verify(&public(1), &bytes, &sig.to_uppercase()).is_err());
    }

    #[test]
    fn verify_refuses_signature_without_context() {
        use ed25519_dalek::Signer;
        let bytes = manifest("1.0.0", &["tailpipe.exe"]);
        let sig = hex::encode(key(1).sign(&bytes).to_bytes());
        assert!(verify(&public(1), &bytes, &sig).is_err());
    }

    #[test]
    fn verify_refuses_bad_version() {
        for v in
            ["../1", "1/2", r"1.0\x", "", "v1.0", "1..0", "1.", ".1", "1.0-", "1.0-a/b", r"1.0+a\b", " 1.0", "1.0\n"]
        {
            let bytes = manifest(v, &["tailpipe.exe"]);
            assert!(verify(&public(1), &bytes, &sign(&key(1), &bytes)).is_err(), "{v:?}");
        }
        for v in ["0", "1.2.3", "10.0.1-rc.1", "1.0+build-7"] {
            let bytes = manifest(v, &["tailpipe.exe"]);
            assert!(verify(&public(1), &bytes, &sign(&key(1), &bytes)).is_ok(), "{v:?}");
        }
    }

    #[test]
    fn verify_refuses_unknown_or_duplicate_or_missing_files() {
        let ok = |names: &[&str]| {
            let bytes = manifest("1.0.0", names);
            verify(&public(1), &bytes, &sign(&key(1), &bytes)).is_ok()
        };
        assert!(ok(&["tailpipe.exe", "tailpipe-cli.exe"]));
        assert!(ok(&["tailpipe-cli.exe", "tailpipe.exe"]));
        assert!(!ok(&["tailpipe.exe", "evil.exe"]));
        assert!(!ok(&["tailpipe.exe", "../tailpipe-cli.exe"]));
        assert!(!ok(&["tailpipe.exe", "tailpipe.exe"]));
        assert!(!ok(&["tailpipe-cli.exe"]));
        assert!(!ok(&[]));

        let check = |e: FileEntry| {
            let bytes = Manifest { version: "1.0.0".into(), files: vec![e] }.to_bytes();
            verify(&public(1), &bytes, &sign(&key(1), &bytes)).is_ok()
        };
        assert!(check(FileEntry { size: MAX_EXE, ..entry("tailpipe.exe") }));
        assert!(!check(FileEntry { size: MAX_EXE + 1, ..entry("tailpipe.exe") }));
        assert!(!check(FileEntry { sha256: "AB".repeat(32), ..entry("tailpipe.exe") }));
        assert!(!check(FileEntry { sha256: "ab".repeat(31), ..entry("tailpipe.exe") }));
        assert!(!check(FileEntry { sha256: "zz".repeat(32), ..entry("tailpipe.exe") }));

        let big = vec![b' '; MAX_MANIFEST as usize + 1];
        assert!(verify(&public(1), &big, &sign(&key(1), &big)).is_err());
        let junk = b"not json".to_vec();
        assert!(verify(&public(1), &junk, &sign(&key(1), &junk)).is_err());
    }

    #[test]
    fn version_newer_orders_dotted_versions() {
        assert!(version_newer("0.2.1", "0.2.0"));
        assert!(version_newer("0.10.0", "0.9.9"));
        assert!(version_newer("1.0", "0.9.9"));
        assert!(!version_newer("0.2.0", "0.2.0"));
        assert!(!version_newer("0.2.0", "0.2.1"));
        assert!(!version_newer("0.2", "0.2.0"));
        assert!(version_newer("v0.3.0", "0.2.9"));
        assert!(!version_newer("0.2.1-rc.1", "0.2.1"));
        assert!(version_newer("0.2.1", "0.2.1-rc.1"));
        assert!(version_newer("0.2.1-rc.10+build.2", "0.2.1-rc.2+build.99"));
        assert!(version_newer("0.2.1-rc.1.hotfix", "0.2.1-rc.1"));
        assert!(version_newer("0.2.1-rc.alpha", "0.2.1-rc.999"));
        assert!(!version_newer("0.2.1-rc.1+build.2", "0.2.1-rc.1+build.1"));
        assert!(!version_newer("0.2.1+build", "0.2.1"));
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        let ok = std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "mklink /J");
    }

    /// 0.3.0's download folder goes; what its links point at stays.
    #[cfg(windows)]
    #[test]
    fn legacy_downloads_are_removed_without_following_links() {
        let root = temp_dir("legacy-downloads");
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"mine").unwrap();
        let legacy = root.join("update");
        fs::create_dir_all(legacy.join("0.3.0")).unwrap();
        fs::write(legacy.join("0.3.0").join("tailpipe.exe"), b"MZ old download").unwrap();
        junction(&legacy.join("0.3.0").join("link"), &outside);
        remove_legacy_downloads(&legacy);
        assert!(!legacy.exists(), "the legacy folder is gone");
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"mine");
        // The folder itself a junction: only the link goes.
        junction(&legacy, &outside);
        remove_legacy_downloads(&legacy);
        assert!(!legacy.exists());
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"mine");
        // Nothing there: nothing happens.
        remove_legacy_downloads(&legacy);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn legacy_download_root_is_next_to_the_requests() {
        if let (Some(legacy), Some(requests)) = (legacy_download_root(), staging_root()) {
            assert_eq!(legacy.parent(), requests.parent());
            assert_eq!(legacy.file_name().unwrap(), "update");
        }
    }

    #[cfg(windows)]
    #[test]
    fn staging_cleanup_preserves_concurrent_downloads() {
        let root = temp_dir("staging");
        let first = Staging::new(&root).unwrap();
        fs::create_dir(first.release()).unwrap();
        fs::write(first.release().join(SIGNATURE), b"active").unwrap();
        let second = Staging::new(&root).unwrap();
        assert_ne!(first.release(), second.release());
        let mut abandoned = Staging::new(&root).unwrap();
        drop(abandoned.lease.take());
        Staging::clean_abandoned(&root);
        assert_eq!(fs::read(first.release().join(SIGNATURE)).unwrap(), b"active");
        assert!(second.path.is_dir());
        assert!(!abandoned.path.exists());
        drop((first, second));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }
}
