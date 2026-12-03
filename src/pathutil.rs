//! Path normalization and safety checks (spec §6.1).

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use xxhash_rust::xxh3::xxh3_64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelPathError {
    /// Absolute path, `..`, empty component, ... : the whole session must be rejected.
    Unsafe(String),
    /// Name that this OS cannot store (Windows forbidden characters / reserved names).
    InvalidName(String),
}

impl std::fmt::Display for RelPathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RelPathError::Unsafe(s) => write!(f, "unsafe path: {s}"),
            RelPathError::InvalidName(s) => write!(f, "invalid name: {s}"),
        }
    }
}

/// Validate a manifest `RelPath` using the rules of the local OS.
pub fn check_rel(rel: &str) -> Result<(), RelPathError> {
    check_rel_with(rel, cfg!(windows))
}

pub fn check_rel_with(rel: &str, windows_rules: bool) -> Result<(), RelPathError> {
    if rel.is_empty() {
        return Err(RelPathError::Unsafe("empty path".into()));
    }
    if rel.starts_with('/') {
        return Err(RelPathError::Unsafe(format!("absolute path `{rel}`")));
    }
    if rel.contains('\0') {
        return Err(RelPathError::Unsafe("NUL character in path".into()));
    }
    for comp in rel.split('/') {
        match comp {
            "" => return Err(RelPathError::Unsafe(format!("empty component in `{rel}`"))),
            "." | ".." => return Err(RelPathError::Unsafe(format!("`{comp}` component in `{rel}`"))),
            _ => {}
        }
        if windows_rules {
            check_windows_name(comp).map_err(|why| {
                // A drive prefix or backslash could escape the destination: treat as unsafe.
                if comp.contains('\\') || (comp.len() >= 2 && comp.as_bytes()[1] == b':') {
                    RelPathError::Unsafe(format!("`{rel}`: {why}"))
                } else {
                    RelPathError::InvalidName(format!("`{rel}`: {why}"))
                }
            })?;
        }
    }
    Ok(())
}

fn check_windows_name(name: &str) -> Result<(), String> {
    if let Some(c) =
        name.chars().find(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\') || (*c as u32) < 0x20)
    {
        return Err(format!("forbidden character {c:?}"));
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("name ends with a dot or space".into());
    }
    if is_reserved_windows_name(name) {
        return Err("reserved device name".into());
    }
    Ok(())
}

fn is_reserved_windows_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ').to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    let chars: Vec<char> = stem.chars().collect();
    chars.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && matches!(chars[3], '1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
}

/// Normalize a user/remote supplied directory or file path into a relative POSIX path.
/// Returns `(rel, trailing_separator)`. An empty `rel` means "the root itself".
pub fn normalize_remote(p: &str) -> Result<(String, bool)> {
    let s = p.replace('\\', "/");
    let trailing = s.ends_with('/') || s.ends_with("/.");
    let parts: Vec<&str> = s.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    let rel = parts.join("/");
    if !rel.is_empty() {
        check_rel(&rel).map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    Ok((rel, trailing))
}

/// Join a validated relative path onto a base directory, one component at a time
/// (keeps `\\?\` verbatim prefixes valid on Windows).
pub fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for c in rel.split('/').filter(|c| !c.is_empty()) {
        p.push(c);
    }
    p
}

/// Hex digits in the stem of a temp file name: the name hash and the source hash.
const TEMP_HEX: usize = 32;
/// Suffixes of TSFT's own in-progress files (the checkpoint's temp file last).
const TEMP_SUFFIXES: [&str; 3] = [".tsft.part", ".tsft.ckpt", ".tsft.ckpt.tmp"];

/// `.<name hash><source hash>`: deterministic per (destination name, source file), so a resume
/// finds the state of the same source again while another source of the same name never
/// shares it. The source is identified by the size and mtime the manifest announced.
fn temp_stem(rel: &str, size: u64, mtime_ns: i64) -> String {
    let mut src = [0u8; 16];
    src[..8].copy_from_slice(&size.to_le_bytes());
    src[8..].copy_from_slice(&mtime_ns.to_le_bytes());
    format!(".{:016x}{:016x}", xxh3_64(rel.as_bytes()), xxh3_64(&src))
}

/// Prefix shared by the temp files of every source written to `rel` (see [`temp_stem`]).
pub fn temp_name_prefix(rel: &str) -> String {
    format!(".{:016x}", xxh3_64(rel.as_bytes()))
}

/// Hex digits in the temp file names of the previous TSFT build (name hash only), which may
/// still sit on users' disks: `.<16 hex>.tsft.part` / `.tsft.ckpt`.
const OLD_TEMP_HEX: usize = 16;
const LOCK_SUFFIX: &str = ".tsft.lock";

/// `name` (one component) is `.` + `hex` hex digits + one of `suffixes`; with `upper`, the
/// name is case-folded to uppercase and so are the digits and suffixes it must match.
fn temp_shape(name: &str, hex: usize, suffixes: &[&str], upper: bool) -> bool {
    let Some(rest) = name.strip_prefix('.') else { return false };
    if rest.len() <= hex || !rest.is_char_boundary(hex) {
        return false;
    }
    let (digits, suffix) = rest.split_at(hex);
    let digit = |b: u8| b.is_ascii_digit() || if upper { matches!(b, b'A'..=b'F') } else { matches!(b, b'a'..=b'f') };
    digits.bytes().all(digit)
        && suffixes.iter().any(|s| if upper { s.to_ascii_uppercase() == suffix } else { *s == suffix })
}

fn temp_name(name: &str, upper: bool) -> bool {
    temp_shape(name, TEMP_HEX, &TEMP_SUFFIXES, upper) || temp_shape(name, OLD_TEMP_HEX, &TEMP_SUFFIXES, upper)
}

/// True for exactly the names of TSFT's own in-progress files: `.` + 32 lowercase hex digits +
/// `.tsft.part`, `.tsft.ckpt` or `.tsft.ckpt.tmp`, and the previous build's `.` + 16 lowercase
/// hex digits with any of those suffixes. Lock file names also match. Only the last path
/// component is checked.
pub fn is_transfer_temp(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    temp_name(name, false) || temp_shape(name, OLD_TEMP_HEX, &[LOCK_SUFFIX], false)
}

/// Like [`is_transfer_temp`], but on Windows also for names that differ only in letter case
/// (NTFS opens the same file for them). Checks every component of an incoming path.
pub fn names_transfer_temp(rel: &str) -> bool {
    rel.split('/').any(|name| {
        is_transfer_temp(name)
            || cfg!(windows) && {
                let upper = name.to_uppercase();
                temp_name(&upper, true) || temp_shape(&upper, OLD_TEMP_HEX, &[LOCK_SUFFIX], true)
            }
    })
}

/// A lock is keyed by the final filename, within its own directory.
pub fn receive_lock_name(name: &std::ffi::OsStr) -> String {
    let key = if cfg!(windows) { name.to_string_lossy().to_uppercase() } else { name.to_string_lossy().into_owned() };
    format!(".{:016x}{LOCK_SUFFIX}", xxh3_64(key.as_bytes()))
}

pub fn is_receive_lock(name: &str) -> bool {
    temp_shape(name, OLD_TEMP_HEX, &[LOCK_SUFFIX], false)
}

/// Temporary file for an in-progress file, placed next to the final file.
pub fn part_path(final_path: &Path, rel: &str, size: u64, mtime_ns: i64) -> PathBuf {
    final_path.with_file_name(format!("{}{}", temp_stem(rel, size, mtime_ns), TEMP_SUFFIXES[0]))
}

/// Resume checkpoint for a large in-progress file.
pub fn ckpt_path(final_path: &Path, rel: &str, size: u64, mtime_ns: i64) -> PathBuf {
    final_path.with_file_name(format!("{}{}", temp_stem(rel, size, mtime_ns), TEMP_SUFFIXES[1]))
}

/// Temp file a checkpoint is written to before it replaces the previous one.
pub fn ckpt_tmp_path(final_path: &Path, rel: &str, size: u64, mtime_ns: i64) -> PathBuf {
    final_path.with_file_name(format!("{}{}", temp_stem(rel, size, mtime_ns), TEMP_SUFFIXES[2]))
}

/// Absolute, canonical form of an existing path (`\\?\` prefixed on Windows, which lifts
/// the 260-character MAX_PATH limit for every later Win32 call).
pub fn canonical(p: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(p).with_context(|| format!("cannot access {}", p.display()))
}

/// Strip the `\\?\` prefix for display.
pub fn display(p: &Path) -> String {
    let s = p.display().to_string();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    }
}

/// `host:path` (remote) or a local path. Windows drive paths (`C:\x`, `C:/x`, `C:`) are local.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Local(String),
    Remote { host: String, path: String },
}

pub fn parse_location(s: &str) -> Location {
    let bytes = s.as_bytes();
    // Drive letter: `C:` / `C:\...` / `C:/...`
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return Location::Local(s.to_string());
    }
    // Bracketed IPv6: `[fd7a::1]:path`
    if let Some(rest) = s.strip_prefix('[')
        && let Some(end) = rest.find("]:")
    {
        return Location::Remote { host: rest[..end].to_string(), path: rest[end + 2..].to_string() };
    }
    match s.find(':') {
        Some(i) if i > 0 && !s[..i].contains(['/', '\\']) => {
            Location::Remote { host: s[..i].to_string(), path: s[i + 1..].to_string() }
        }
        _ => Location::Local(s.to_string()),
    }
}

/// Split a local source argument into (path, contents_only). A trailing separator means
/// "send what is inside the folder", otherwise the folder itself is sent.
pub fn local_source(arg: &str) -> Result<(PathBuf, bool)> {
    if arg.is_empty() {
        bail!("empty source path");
    }
    let contents_only = arg.len() > 1 && (arg.ends_with('/') || arg.ends_with('\\'));
    Ok((PathBuf::from(arg), contents_only))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_everywhere() {
        for bad in ["", "/etc/passwd", "a/../b", "..", "./a", "a//b", "a/", "a/\0b"] {
            assert!(matches!(check_rel_with(bad, false), Err(RelPathError::Unsafe(_))), "{bad:?}");
            assert!(matches!(check_rel_with(bad, true), Err(RelPathError::Unsafe(_))), "{bad:?}");
        }
        assert!(matches!(check_rel_with("C:/Windows", true), Err(RelPathError::Unsafe(_))));
        assert!(matches!(check_rel_with(r"a\..\..\b", true), Err(RelPathError::Unsafe(_))));
    }

    #[test]
    fn windows_name_rules() {
        assert!(check_rel_with("docs/report.txt", true).is_ok());
        assert!(check_rel_with("한글/파일 이름.txt", true).is_ok());
        for bad in ["a/bb:c", "a/b?c", "con", "dir/CON.txt", "lpt1", "COM9.log", "a/trailing.", "a/space ", "x<y"] {
            assert!(matches!(check_rel_with(bad, true), Err(RelPathError::InvalidName(_))), "{bad:?}");
        }
        // `b:c` parses as a drive-relative path on Windows; PathBuf::push would replace the base.
        assert!(matches!(check_rel_with("a/b:c", true), Err(RelPathError::Unsafe(_))));
        assert!(check_rel_with("console", true).is_ok());
        assert!(check_rel_with("com10", true).is_ok());
        // Linux allows these
        assert!(check_rel_with("a/b:c", false).is_ok());
        assert!(check_rel_with("con", false).is_ok());
    }

    #[test]
    fn remote_normalization() {
        assert_eq!(normalize_remote("").unwrap(), (String::new(), false));
        assert_eq!(normalize_remote("/").unwrap(), (String::new(), true));
        assert_eq!(normalize_remote("backup/2026/").unwrap(), ("backup/2026".into(), true));
        assert_eq!(normalize_remote(r"\backup\2026").unwrap(), ("backup/2026".into(), false));
        assert!(normalize_remote("../x").is_err());
    }

    #[test]
    fn locations() {
        assert_eq!(parse_location(r"C:\data"), Location::Local(r"C:\data".into()));
        assert_eq!(parse_location("C:/data"), Location::Local("C:/data".into()));
        assert_eq!(parse_location("./a:b"), Location::Local("./a:b".into()));
        assert_eq!(parse_location("photos"), Location::Local("photos".into()));
        assert_eq!(
            parse_location("home-nas:backup/2026"),
            Location::Remote { host: "home-nas".into(), path: "backup/2026".into() }
        );
        assert_eq!(parse_location("home-nas:"), Location::Remote { host: "home-nas".into(), path: String::new() });
        assert_eq!(
            parse_location("[fd7a:115c:a1e0::1]:x"),
            Location::Remote { host: "fd7a:115c:a1e0::1".into(), path: "x".into() }
        );
    }

    #[test]
    fn part_names_are_stable() {
        let f = Path::new("/d/x/file.bin");
        let a = part_path(f, "x/file.bin", 10, 20);
        assert_eq!(a, part_path(f, "x/file.bin", 10, 20));
        assert!(a.file_name().unwrap().to_str().unwrap().ends_with(".tsft.part"));
        assert_ne!(a, part_path(f, "x/File.bin", 10, 20));
        // Another source of the same name never shares the part or the checkpoint.
        assert_ne!(a, part_path(f, "x/file.bin", 11, 20));
        assert_ne!(ckpt_path(f, "x/file.bin", 10, 20), ckpt_path(f, "x/file.bin", 10, 21));
        for p in [a.clone(), ckpt_path(f, "x/file.bin", 10, 20), ckpt_tmp_path(f, "x/file.bin", 10, 20)] {
            let name = p.file_name().unwrap().to_str().unwrap();
            assert!(is_transfer_temp(&format!("x/{name}")), "{name}");
            assert!(name.starts_with(&temp_name_prefix("x/file.bin")), "{name}");
        }
        assert!(!is_transfer_temp("x/file.bin"));
    }

    #[test]
    fn temp_matcher_is_exact() {
        let hex = "0123456789abcdef0123456789abcdef";
        for ok in [".tsft.part", ".tsft.ckpt", ".tsft.ckpt.tmp"] {
            assert!(is_transfer_temp(&format!(".{hex}{ok}")), "{ok}");
        }
        for user in [
            ".notes.tsft.ckpt.manual.txt".to_string(),
            ".b.bin.tsft.part".into(),
            ".0123456789abcde.tsft.part".into(),
            format!(".{hex}.tsft.part.txt"),
            format!(".{hex}0.tsft.part"),
            format!(".{}.tsft.part", hex.to_uppercase()),
            format!("{hex}.tsft.part"),
            format!(".{hex}.tsft.ckpt.tmp2"),
            ".".into(),
            "".into(),
            ".한글한글한글한글한글한글한글한글한글한글한글.tsft.part".into(),
        ] {
            assert!(!is_transfer_temp(&user), "{user}");
            assert!(!names_transfer_temp(&user) || user.contains(&hex.to_uppercase()), "{user}");
        }
    }

    #[test]
    fn old_temp_names_and_case_variants_are_reserved() {
        for old in [".0123456789abcdef.tsft.part", "a/b/.0123456789abcdef.tsft.ckpt", ".0123456789abcdef.tsft.ckpt.tmp"]
        {
            assert!(is_transfer_temp(old) && names_transfer_temp(old), "{old}");
        }
        let upper = ".0123456789ABCDEF0123456789ABCDEF.TSFT.PART";
        assert!(!is_transfer_temp(upper), "never written by us, so listings keep it");
        assert_eq!(names_transfer_temp(upper), cfg!(windows), "but it aliases our part file on NTFS");
        assert_eq!(names_transfer_temp(".0123456789AbCdEf.Tsft.Ckpt"), cfg!(windows));
        assert_eq!(names_transfer_temp(".0123456789abcdef.t\u{17f}ft.part"), cfg!(windows), "long s folds to S");
        assert!(names_transfer_temp(".0123456789abcdef.tsft.lock/subfolder/file"));
        for user in [".notes.tsft.ckpt.manual.txt", ".NOTES.TSFT.CKPT", ".0123456789abcdef.tsft.part.txt"] {
            assert!(!names_transfer_temp(user), "{user}");
        }
    }
}
