//! Source enumeration: builds the manifest entries for a sender.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

use crate::fsio::{metadata_redirects, mtime_ns};
use crate::proto::{FileEntry, attr};

#[derive(Debug, Clone)]
pub struct SourceEntry {
    /// Relative POSIX path as it appears in the manifest.
    pub rel: String,
    /// Absolute local path (verbatim `\\?\` on Windows).
    pub abs: PathBuf,
    pub size: u64,
    pub mtime_ns: i64,
    pub attr: u16,
    /// A folder whose contents could not be listed (completely or partly): the reason.
    /// The session reports it as a failure of this entry.
    pub unreadable: Option<String>,
}

impl SourceEntry {
    pub fn is_dir(&self) -> bool {
        self.attr & attr::DIR != 0
    }

    pub fn to_file_entry(&self, file_id: u32) -> FileEntry {
        FileEntry { file_id, size: self.size, mtime_ns: self.mtime_ns, attr: self.attr, rel_path: self.rel.clone() }
    }
}

#[derive(Debug, Default)]
pub struct Enumeration {
    pub entries: Vec<SourceEntry>,
    pub warnings: Vec<String>,
    #[cfg(target_os = "macos")]
    source_base: Option<PathBuf>,
}

impl Enumeration {
    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().filter(|e| !e.is_dir()).map(|e| e.size).sum()
    }
    pub fn file_count(&self) -> usize {
        self.entries.iter().filter(|e| !e.is_dir()).count()
    }

    /// Apply the already validated manifest names to a locally initiated push.
    #[cfg(target_os = "macos")]
    pub(crate) fn rename_originals(mut self, abort: &crate::abort::Abort) -> Result<Self> {
        use crate::fsio::rename_noreplace;
        use std::os::unix::fs::MetadataExt;

        let Some(base) = &self.source_base else { return Ok(self) };
        let mut moved = Vec::new();
        let rename = (|| -> Result<()> {
            // The manifest is in pre-order, so this visits a folder after its children.
            for entry in self.entries.iter().rev() {
                if abort.is_set() {
                    return Err(abort.err());
                }
                let name = entry.rel.rsplit('/').next().expect("nonempty manifest entry");
                let from = &entry.abs;
                if from.file_name() == Some(std::ffi::OsStr::new(name)) {
                    continue;
                }
                let to = from.with_file_name(name);
                let metadata =
                    std::fs::symlink_metadata(from).with_context(|| format!("inspect {}", from.display()))?;
                anyhow::ensure!(
                    (entry.is_dir() && metadata.is_dir())
                        || (metadata.is_file()
                            && !entry.is_dir()
                            && metadata.len() == entry.size
                            && mtime_ns(&metadata) == entry.mtime_ns),
                    "source changed before name normalization: {}",
                    from.display()
                );
                rename_noreplace(from, &to)
                    .with_context(|| format!("rename {} to {}", from.display(), to.display()))?;
                moved.push((from.clone(), to.clone(), metadata.dev(), metadata.ino()));
                anyhow::ensure!(
                    to.canonicalize()?.file_name() == to.file_name(),
                    "the source filesystem could not store the NFC name {}",
                    to.display()
                );
            }
            Ok(())
        })();
        if let Err(mut error) = rename {
            for (from, to, dev, ino) in moved.into_iter().rev() {
                let same_file = std::fs::symlink_metadata(&to).is_ok_and(|m| m.dev() == dev && m.ino() == ino);
                if same_file {
                    if let Err(rollback) = rename_noreplace(&to, &from) {
                        error = error.context(format!("could not restore {}: {rollback}", from.display()));
                    }
                } else {
                    error = error.context(format!("could not restore {} after its identity changed", from.display()));
                }
            }
            return Err(error);
        }
        if !moved.is_empty() {
            for entry in &mut self.entries {
                entry.abs = crate::pathutil::join_rel(base, &entry.rel);
            }
        }
        Ok(self)
    }
}

/// Enumerate `src` (a file or a directory). With `contents_only`, a directory's children
/// are listed at the top level; otherwise the directory itself is the top-level entry.
/// Symbolic links and junctions are skipped (with a warning), never followed.
pub fn enumerate(src: &Path, contents_only: bool) -> Result<Enumeration> {
    #[cfg(target_os = "macos")]
    let rename_source = !std::fs::symlink_metadata(src).is_ok_and(|md| md.is_symlink());
    let src = crate::pathutil::canonical(src)?;
    let md = std::fs::metadata(&src).with_context(|| format!("stat {}", src.display()))?;
    let mut out = Enumeration::default();
    #[cfg(target_os = "macos")]
    if rename_source {
        let base = if md.is_file() || !contents_only { src.parent().unwrap_or(&src) } else { &src };
        out.source_base = Some(base.to_path_buf());
    }
    if md.is_file() {
        let name = file_name_utf8(&src)?;
        out.entries.push(file_entry(name, src, &md));
    } else if md.is_dir() {
        let mut base_rel = String::new();
        if !contents_only && src.file_name().is_some() {
            base_rel = file_name_utf8(&src)?;
            out.entries.push(dir_entry(base_rel.clone(), src.clone(), &md));
        }
        let root_idx = (!base_rel.is_empty()).then_some(0);
        walk(&src, &base_rel, root_idx, &mut out)
            .with_context(|| format!("cannot list {}", crate::pathutil::display(&src)))?;
    } else {
        bail!("{} is neither a file nor a directory", src.display());
    }
    #[cfg(target_os = "macos")]
    normalize_wire_paths(&mut out.entries)?;
    Ok(out)
}

/// Compose the names the receiver will create and reject aliases before any rename.
#[cfg(target_os = "macos")]
fn normalize_wire_paths(entries: &mut [SourceEntry]) -> Result<()> {
    use unicode_normalization::{UnicodeNormalization, is_nfc};

    let mut changed = false;
    for entry in entries.iter_mut() {
        if !is_nfc(&entry.rel) {
            entry.rel = entry.rel.nfc().collect();
            changed = true;
        }
    }
    if changed {
        let mut paths = std::collections::HashSet::with_capacity(entries.len());
        for entry in entries {
            if !paths.insert(entry.rel.as_str()) {
                bail!("multiple source items have the same name after Unicode normalization: `{}`", entry.rel);
            }
        }
    }
    Ok(())
}

fn file_name_utf8(p: &Path) -> Result<String> {
    p.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .with_context(|| format!("{} has no UTF-8 file name", p.display()))
}

fn file_entry(rel: String, abs: PathBuf, md: &std::fs::Metadata) -> SourceEntry {
    let mut a = 0;
    if md.permissions().readonly() {
        a |= attr::READONLY;
    }
    SourceEntry { rel, abs, size: md.len(), mtime_ns: mtime_ns(md), attr: a, unreadable: None }
}

fn dir_entry(rel: String, abs: PathBuf, md: &std::fs::Metadata) -> SourceEntry {
    SourceEntry { rel, abs, size: 0, mtime_ns: mtime_ns(md), attr: attr::DIR, unreadable: None }
}

/// Mark the folder at `idx` as (partly) unreadable; the first reason wins.
fn unreadable(out: &mut Enumeration, idx: usize, dir: &Path, e: &std::io::Error) {
    out.warnings.push(format!("cannot list {}: {e}", crate::pathutil::display(dir)));
    let ent = &mut out.entries[idx];
    if ent.unreadable.is_none() {
        ent.unreadable = Some(format!("cannot list folder: {e}"));
    }
}

/// List `dir` (the entry at `dir_idx`, `None` for the top level of a contents-only or
/// drive-root source). `Err` only when the top level itself cannot be listed.
fn walk(dir: &Path, dir_rel: &str, dir_idx: Option<usize>, out: &mut Enumeration) -> std::io::Result<()> {
    let rd = match (std::fs::read_dir(dir), dir_idx) {
        (Ok(r), _) => r,
        (Err(e), None) => return Err(e),
        (Err(e), Some(i)) => {
            unreadable(out, i, dir, &e);
            return Ok(());
        }
    };
    let mut children = Vec::new();
    for ent in rd {
        match ent {
            Ok(ent) => match ent.file_name().into_string() {
                Ok(name) => children.push((name, ent)),
                Err(n) => {
                    out.warnings.push(format!("skipped non-UTF-8 name {n:?} in {}", crate::pathutil::display(dir)))
                }
            },
            Err(e) => match dir_idx {
                Some(i) => unreadable(out, i, dir, &e),
                None => return Err(e),
            },
        }
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, ent) in children {
        if crate::pathutil::names_transfer_temp(&name) {
            continue;
        }
        let rel = if dir_rel.is_empty() { name } else { format!("{dir_rel}/{name}") };
        let md = match ent.metadata() {
            Ok(m) => m,
            Err(e) => {
                out.warnings.push(format!("skipped {rel}: {e}"));
                continue;
            }
        };
        let abs = ent.path();
        match metadata_redirects(&abs, &md) {
            Ok(false) => {}
            Ok(true) => {
                out.warnings.push(format!("skipped symbolic link / junction {rel}"));
                continue;
            }
            Err(e) => {
                out.warnings.push(format!("skipped {rel}: {e}"));
                continue;
            }
        }
        if md.is_dir() {
            out.entries.push(dir_entry(rel.clone(), abs.clone(), &md));
            let idx = out.entries.len() - 1;
            walk(&abs, &rel, Some(idx), out)?;
        } else if md.is_file() {
            out.entries.push(file_entry(rel, abs, &md));
        } else {
            out.warnings.push(format!("skipped special file {rel}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerates_tree_in_order() {
        let root = std::env::temp_dir().join(format!("tailpipe-enum-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("top/b/empty")).unwrap();
        std::fs::write(root.join("top/a.txt"), b"aaa").unwrap();
        std::fs::write(root.join("top/b/c.txt"), b"c").unwrap();

        let e = enumerate(&root.join("top"), false).unwrap();
        let rels: Vec<&str> = e.entries.iter().map(|x| x.rel.as_str()).collect();
        assert_eq!(rels, ["top", "top/a.txt", "top/b", "top/b/c.txt", "top/b/empty"]);
        assert!(e.entries[0].is_dir());
        assert_eq!(e.entries[1].size, 3);
        assert_eq!(e.total_bytes(), 4);

        let e = enumerate(&root.join("top"), true).unwrap();
        let rels: Vec<&str> = e.entries.iter().map(|x| x.rel.as_str()).collect();
        assert_eq!(rels, ["a.txt", "b", "b/c.txt", "b/empty"]);

        let e = enumerate(&root.join("top/a.txt"), false).unwrap();
        assert_eq!(e.entries.len(), 1);
        assert_eq!(e.entries[0].rel, "a.txt");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn normalization_rejects_source_folders_that_would_merge() {
        let mut entries = ["한글", "\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}"].map(|rel| SourceEntry {
            rel: rel.into(),
            abs: Path::new("/source").join(rel),
            size: 0,
            mtime_ns: 0,
            attr: attr::DIR,
            unreadable: None,
        });
        let err = normalize_wire_paths(&mut entries).unwrap_err();
        assert!(err.to_string().contains("after Unicode normalization: `한글`"), "{err}");
        assert_ne!(entries[0].abs, entries[1].abs);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_partial_rename_restores_the_earlier_names() {
        use unicode_normalization::UnicodeNormalization;

        let tag = hex::encode(crate::auth::random_bytes::<8>());
        let root = std::env::temp_dir().join(format!("tailpipe-nfc-rollback-{tag}"));
        std::fs::create_dir(&root).unwrap();
        let first: String = "a-한글.txt".nfd().collect();
        let second: String = "z-한글.txt".nfd().collect();
        std::fs::write(root.join(&first), b"first").unwrap();
        std::fs::write(root.join(&second), b"second").unwrap();
        let source = enumerate(&root, true).unwrap();
        std::fs::remove_file(root.join(first)).unwrap();

        assert!(source.rename_originals(&crate::abort::Abort::new()).is_err());
        let names: Vec<_> = std::fs::read_dir(&root).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, [std::ffi::OsString::from(&second)]);
        assert_eq!(std::fs::read(root.join(second)).unwrap(), b"second");
        std::fs::remove_dir_all(root).unwrap();
    }
}
