//! Release signing for Tailpipe updates (docs/superpowers/specs/2026-12-04-release-updates-design.md).
//!
//! ```text
//! cargo run --example release-sign -- keygen --out <file>
//! cargo run --example release-sign -- pubkey --key <file>
//! cargo run --example release-sign -- sign --key <file> --version <v> --out <dir> [--allow-test-key] <exe>...
//! cargo run --example release-sign -- check [--current <v>]
//! ```

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use ed25519_dalek::SigningKey;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tailpipe::update::{self, MANIFEST, Manifest, RELEASE_KEY, SIGNATURE, Source};

#[derive(Parser)]
#[command(about = "Sign Tailpipe releases for the updater")]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Make a new private key (hex) and print its public half as a Rust constant.
    Keygen {
        #[arg(long)]
        out: PathBuf,
    },
    /// Print the public half of a private key as a Rust constant.
    Pubkey {
        #[arg(long)]
        key: PathBuf,
    },
    /// Copy the exes into <out> and write the signed manifest next to them.
    Sign {
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        out: PathBuf,
        /// Sign with a key other than RELEASE_KEY (tests only).
        #[arg(long)]
        allow_test_key: bool,
        #[arg(required = true)]
        exes: Vec<PathBuf>,
    },
    /// Check GitHub for a release newer than <current>.
    Check {
        #[arg(long, default_value = "0.0.0")]
        current: String,
    },
}

fn main() -> Result<()> {
    match Args::parse().cmd {
        Cmd::Keygen { out } => keygen(&out),
        Cmd::Pubkey { key } => {
            println!("{}", rust_const(&read_key(&key)?));
            Ok(())
        }
        Cmd::Sign { key, version, out, allow_test_key, exes } => sign(&key, &version, &out, allow_test_key, &exes),
        Cmd::Check { current } => {
            match update::check(&Source::github(), &current)? {
                Some(m) => {
                    println!("newer release {} (current {current}):", m.version);
                    for f in &m.files {
                        println!("  {} {} bytes sha256 {}", f.name, f.size, f.sha256);
                    }
                }
                None => println!("no release newer than {current}"),
            }
            Ok(())
        }
    }
}

fn keygen(out: &Path) -> Result<()> {
    let mut secret = [0u8; 32];
    getrandom::getrandom(&mut secret).map_err(|e| anyhow::anyhow!("getrandom: {e}"))?;
    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out)
        .with_context(|| format!("create {} (an existing key is never overwritten)", out.display()))?;
    file.write_all(format!("{}\n", hex::encode(secret)).as_bytes())?;
    file.sync_all()?;
    let key = SigningKey::from_bytes(&secret);
    eprintln!("private key written to {}; keep it out of the repo", out.display());
    println!("{}", rust_const(&key));
    Ok(())
}

fn read_key(path: &Path) -> Result<SigningKey> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut secret = [0u8; 32];
    hex::decode_to_slice(text.trim(), &mut secret)
        .with_context(|| format!("{} does not hold 64 hex characters", path.display()))?;
    Ok(SigningKey::from_bytes(&secret))
}

fn rust_const(key: &SigningKey) -> String {
    let bytes: Vec<String> = key.verifying_key().to_bytes().iter().map(|b| format!("0x{b:02x}")).collect();
    format!("pub const RELEASE_KEY: [u8; 32] = [{}];", bytes.join(", "))
}

fn sign(key: &Path, version: &str, out: &Path, allow_test_key: bool, exes: &[PathBuf]) -> Result<()> {
    let key = read_key(key)?;
    let public = key.verifying_key().to_bytes();
    if public != RELEASE_KEY && !allow_test_key {
        bail!("this key is not tailpipe::update::RELEASE_KEY; pass --allow-test-key to sign with it anyway");
    }
    // Refuse a bad version before anything is written, using the updater's own checks.
    let probe = Manifest {
        version: version.into(),
        files: vec![update::FileEntry { name: update::FILES[0].into(), size: 0, sha256: "0".repeat(64) }],
    }
    .to_bytes();
    update::verify(&public, &probe, &update::sign(&key, &probe)).context("refusing to sign")?;

    fs::create_dir_all(out).with_context(|| format!("create {}", out.display()))?;
    let mut copies = Vec::new();
    for exe in exes {
        let name = exe.file_name().with_context(|| format!("no file name: {}", exe.display()))?;
        ensure!(update::FILES.iter().any(|f| name == *f), "{} is not one of {:?}", exe.display(), update::FILES);
        let copy = out.join(name);
        ensure!(!copy.exists() || !same_file(exe, &copy)?, "{} is already in {}", exe.display(), out.display());
        fs::copy(exe, &copy).with_context(|| format!("copy {} to {}", exe.display(), copy.display()))?;
        copies.push(copy);
    }
    let manifest = Manifest::for_files(version, &copies)?;
    let bytes = manifest.to_bytes();
    let sig = update::sign(&key, &bytes);
    fs::write(out.join(MANIFEST), &bytes)?;
    fs::write(out.join(SIGNATURE), format!("{sig}\n"))?;

    // Read back what was written and check it exactly as the updater will.
    let m = update::verify(&public, &fs::read(out.join(MANIFEST))?, &fs::read_to_string(out.join(SIGNATURE))?)
        .context("the written release does not verify")?;
    println!("signed release {} in {}", m.version, out.display());
    for f in &m.files {
        println!("  {} {} bytes sha256 {}", f.name, f.size, f.sha256);
    }
    println!("  {MANIFEST}\n  {SIGNATURE}");
    if public != RELEASE_KEY {
        println!("warning: signed with a test key; installed copies will refuse this release");
    }
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> Result<bool> {
    Ok(fs::canonicalize(a)? == fs::canonicalize(b)?)
}
