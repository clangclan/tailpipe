//! Source enumeration: builds the manifest entries for a sender.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

use crate::fsio::mtime_ns;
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
}

impl Enumeration {
    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().filter(|e| !e.is_dir()).map(|e| e.size).sum()
    }
    pub fn file_count(&self) -> usize {
        self.entries.iter().filter(|e| !e.is_dir()).count()
    }
}

/// Enumerate `src` (a file or a directory). With `contents_only`, a directory's children
/// are listed at the top level; otherwise the directory itself is the top-level entry.
/// Symbolic links and junctions are skipped (with a warning), never followed.
pub fn enumerate(src: &Path, contents_only: bool) -> Result<Enumeration> {
    let src = crate::pathutil::canonical(src)?;
    let md = std::fs::metadata(&src).with_context(|| format!("stat {}", src.display()))?;
    let mut out = Enumeration::default();
    if md.is_file() {
        let name = file_name_utf8(&src)?;
        out.entries.push(file_entry(name, src.clone(), &md));
        return Ok(out);
    }
    if !md.is_dir() {
        bail!("{} is neither a file nor a directory", src.display());
    }
    let base_rel = if contents_only {
        String::new()
    } else {
        match src.file_name() {
            // A drive root (`D:\`) has no name: send its contents.
            None => String::new(),
            Some(_) => {
                let name = file_name_utf8(&src)?;
                out.entries.push(dir_entry(name.clone(), src.clone(), &md));
                name
            }
        }
    };
    let root_idx = (!base_rel.is_empty()).then_some(0);
    if let Err(e) = walk(&src, &base_rel, root_idx, &mut out) {
        bail!("cannot list {}: {e}", crate::pathutil::display(&src));
    }
    Ok(out)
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
        let rel = if dir_rel.is_empty() { name } else { format!("{dir_rel}/{name}") };
        let ft = match ent.file_type() {
            Ok(t) => t,
            Err(e) => {
                out.warnings.push(format!("skipped {rel}: {e}"));
                continue;
            }
        };
        if ft.is_symlink() {
            out.warnings.push(format!("skipped symbolic link / junction {rel}"));
            continue;
        }
        let md = match ent.metadata() {
            Ok(m) => m,
            Err(e) => {
                out.warnings.push(format!("skipped {rel}: {e}"));
                continue;
            }
        };
        let abs = ent.path();
        if ft.is_dir() {
            out.entries.push(dir_entry(rel.clone(), abs.clone(), &md));
            let idx = out.entries.len() - 1;
            walk(&abs, &rel, Some(idx), out)?;
        } else if ft.is_file() {
            if crate::pathutil::is_transfer_temp(&rel) {
                continue; // our own `.tsft.part` / `.tsft.ckpt` files are never sent
            }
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
}
