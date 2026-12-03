//! Updates from GitHub releases (docs/superpowers/specs/2026-12-04-release-updates-design.md).
//!
//! A release `v<version>` carries `tailpipe.exe`, `tailpipe-cli.exe`, [`MANIFEST`] (version,
//! sizes, SHA-256) and [`SIGNATURE`], an Ed25519 signature of [`SIGN_CONTEXT`] + the manifest
//! bytes. Only a manifest signed by [`RELEASE_KEY`] and newer than this build is offered.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// The project's releases page; files are fetched below it without the GitHub API.
pub const RELEASES: &str = "https://github.com/clangclan/tailpipe/releases";
pub const MANIFEST: &str = "tailpipe-update.json";
pub const SIGNATURE: &str = "tailpipe-update.json.sig";
/// The signed bytes are `SIGN_CONTEXT` followed by the manifest file's bytes.
pub const SIGN_CONTEXT: &[u8] = b"Tailpipe update v1\0";
/// Public half of the release signing key. The private half never enters the repo.
pub const RELEASE_KEY: [u8; 32] = [0; 32];
pub const MAX_MANIFEST: u64 = 64 * 1024;
pub const MAX_EXE: u64 = 256 * 1024 * 1024;
/// The files a manifest may name; the first is required.
pub const FILES: [&str; 2] = ["tailpipe.exe", "tailpipe-cli.exe"];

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
        let _ = (version, files);
        todo!()
    }

    /// The bytes to publish as [`MANIFEST`] (and to sign).
    pub fn to_bytes(&self) -> Vec<u8> {
        todo!()
    }
}

/// True if dotted version `a` is newer than `b` ("0.10.0" > "0.9.9"; a leading `v` and any
/// `-pre`/`+build` suffix are ignored).
pub fn version_newer(a: &str, b: &str) -> bool {
    let _ = (a, b);
    todo!()
}

/// Hex Ed25519 signature of [`SIGN_CONTEXT`] + `manifest`.
pub fn sign(key: &ed25519_dalek::SigningKey, manifest: &[u8]) -> String {
    let _ = (key, manifest);
    todo!()
}

/// Check `sig_hex` over `manifest` with `public`, then parse and validate the manifest.
pub fn verify(public: &[u8; 32], manifest: &[u8], sig_hex: &str) -> Result<Manifest> {
    let _ = (public, manifest, sig_hex);
    todo!()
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

/// The newest signed release if it is newer than `current`; `Ok(None)` when up to date.
pub fn check(src: &Source, current: &str) -> Result<Option<Manifest>> {
    let _ = (src, current);
    todo!()
}

/// Download every file of `m` into `dir` (emptied first), checking size and SHA-256.
/// `progress(done, total)` is called as bytes arrive; setting `cancel` stops. On any failure
/// `dir` is removed. Returns the path of `tailpipe.exe` in `dir`.
pub fn download(
    src: &Source,
    m: &Manifest,
    dir: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf> {
    let _ = (src, m, dir, cancel, progress);
    todo!()
}

/// `%LOCALAPPDATA%\Tailpipe\update` (Windows); `None` elsewhere or without the variable.
pub fn staging_root() -> Option<PathBuf> {
    todo!()
}

/// Remove every folder under `root` except the one named `keep`. Errors are ignored.
pub fn clean_staging(root: &Path, keep: Option<&str>) {
    let _ = (root, keep);
    todo!()
}
