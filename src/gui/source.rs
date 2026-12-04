//! Where tree listings come from: this PC's disks, or a peer's shared folder (LIST).

use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

use crate::config::Config;

/// One item of a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ns: i64,
}

/// A folder's items (folders first, then by name) and how many there are in all
/// (more than `entries.len()` when the listing was cut short).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dir {
    pub entries: Vec<Entry>,
    pub total: u64,
}

pub use crate::dirsize::{DirSize, SizeEvent};

/// The sizes of a listing's folders, computed after the listing was delivered. `next` may
/// block for a while (a walk slice, a network read); stop calling it to give up.
pub trait SizeFeed: Send {
    fn next(&mut self) -> SizeEvent;
}

/// A listing and, when the source can tell, the sizes of its folders to follow.
pub struct Listed {
    pub dir: Dir,
    pub sizes: Option<Box<dyn SizeFeed>>,
}

pub trait Source: Send + Sync {
    fn list(&self, path: &str) -> Result<Dir>;
    fn label(&self) -> String;
    /// [`Source::list`] plus the folder sizes; sources that cannot tell send none.
    fn list_sized(&self, path: &str) -> Result<Listed> {
        Ok(Listed { dir: self.list(path)?, sizes: None })
    }
}

/// This PC. Paths are absolute Windows paths.
pub struct LocalSource;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    Quick,
    Drive,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;
    let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: `p` receives a CoTaskMem string that is freed below, also on failure.
    let hr = unsafe { SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut p) };
    let out = if hr >= 0 && !p.is_null() {
        // SAFETY: on success `p` is a NUL-terminated UTF-16 string.
        let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) });
        Some(PathBuf::from(s))
    } else {
        None
    };
    // SAFETY: freeing NULL is allowed.
    unsafe { CoTaskMemFree(p as *const _) };
    out
}

fn drive_label(root: &str, letter: char) -> String {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    const REMOVABLE: u32 = 2;
    const FIXED: u32 = 3;
    const REMOTE: u32 = 4;
    const CDROM: u32 = 5;
    let w = wide(root);
    // SAFETY: `w` is NUL-terminated.
    let kind = unsafe { GetDriveTypeW(w.as_ptr()) };
    // Asking a network or empty optical drive for its name can stall; their kind is enough.
    let name = if matches!(kind, FIXED | REMOVABLE) {
        let mut buf = [0u16; 261];
        // SAFETY: the buffer and its length match; the optional outputs are NULL.
        let ok = unsafe {
            GetVolumeInformationW(
                w.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        if ok != 0 { from_wide(&buf) } else { String::new() }
    } else {
        String::new()
    };
    let name = if name.trim().is_empty() {
        match kind {
            REMOVABLE => "이동식 디스크",
            REMOTE => "네트워크 드라이브",
            CDROM => "DVD 드라이브",
            _ => "로컬 디스크",
        }
        .to_string()
    } else {
        name
    };
    format!("{name} ({letter}:)")
}

/// The local tree's top level: Desktop, Documents, Downloads, Pictures, then the drives.
pub fn local_roots() -> Vec<(String, PathBuf, RootKind)> {
    use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Pictures};
    let mut out = Vec::new();
    for (label, id) in [
        ("바탕 화면", FOLDERID_Desktop),
        ("문서", FOLDERID_Documents),
        ("다운로드", FOLDERID_Downloads),
        ("사진", FOLDERID_Pictures),
    ] {
        if let Some(p) = known_folder(&id).filter(|p| p.is_dir()) {
            out.push((label.to_string(), p, RootKind::Quick));
        }
    }
    // SAFETY: no arguments.
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u8 {
        if mask & (1 << i) != 0 {
            let letter = (b'A' + i) as char;
            let root = format!("{letter}:\\");
            out.push((drive_label(&root, letter), PathBuf::from(root), RootKind::Drive));
        }
    }
    out
}

impl Source for LocalSource {
    fn list(&self, path: &str) -> Result<Dir> {
        if path.is_empty() {
            bail!("no folder given");
        }
        let (files, total) = crate::server::list_dir(Path::new(path), crate::server::LIST_LIMIT)?;
        let entries = files
            .into_iter()
            .map(|f| Entry { is_dir: f.is_dir(), name: f.rel_path, size: f.size, mtime_ns: f.mtime_ns })
            .collect();
        Ok(Dir { entries, total })
    }
    fn label(&self) -> String {
        "내 PC".into()
    }
}

/// A peer's shared folder. Paths are POSIX style below the share root (`""`).
pub struct RemoteSource {
    pub cfg: Config,
    pub host: String,
    pub label: String,
}

impl Source for RemoteSource {
    fn list(&self, path: &str) -> Result<Dir> {
        let l = crate::client::list(&self.cfg, &self.host, path)?;
        let entries = l
            .entries
            .into_iter()
            .map(|e| Entry { name: e.name, is_dir: e.is_dir, size: e.size, mtime_ns: e.mtime_ns })
            .collect();
        Ok(Dir { entries, total: l.total })
    }
    fn label(&self) -> String {
        self.label.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_source_lists_korean_and_spaces() {
        let d = std::env::temp_dir().join(format!("tailpipe-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("새 폴더")).unwrap();
        std::fs::write(d.join("보고서 최종.txt"), b"hello").unwrap();
        std::fs::write(d.join(".0123456789abcdef0123456789abcdef.tsft.part"), b"x").unwrap();
        let got = LocalSource.list(d.to_str().unwrap()).unwrap();
        let names: Vec<(&str, bool)> = got.entries.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
        assert_eq!(names, [("새 폴더", true), ("보고서 최종.txt", false)]);
        assert_eq!(got.entries[1].size, 5);
        assert_eq!(got.total, 2);
        assert!(LocalSource.list(d.join("없음").to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn local_roots_have_quick_access_and_drives() {
        let roots = local_roots();
        assert!(roots.iter().any(|(_, p, k)| *k == RootKind::Quick && p.is_dir()), "{roots:?}");
        let c = roots.iter().find(|(_, p, k)| *k == RootKind::Drive && p.as_os_str() == r"C:\");
        assert!(c.is_some_and(|(label, _, _)| label.contains("(C:)")), "{roots:?}");
        let quick = roots.iter().position(|r| r.2 == RootKind::Quick).unwrap();
        let drive = roots.iter().position(|r| r.2 == RootKind::Drive).unwrap();
        assert!(quick < drive, "quick access first");
    }
}
