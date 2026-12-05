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
    /// True when `next` mostly waits on the network rather than walking a disk: such a feed
    /// gets a thread of its own instead of taking turns with the disk walks.
    fn waits_on_network(&self) -> bool {
        false
    }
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

/// This PC. Paths are absolute native paths.
pub struct LocalSource;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    Quick,
    Drive,
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[cfg(windows)]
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

#[cfg(windows)]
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
#[cfg(windows)]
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

#[cfg(target_os = "macos")]
pub fn local_roots() -> Vec<(String, PathBuf, RootKind)> {
    let mut out = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        for (label, folder) in [
            ("홈", ""),
            ("바탕 화면", "Desktop"),
            ("문서", "Documents"),
            ("다운로드", "Downloads"),
            ("사진", "Pictures"),
        ] {
            let path = if folder.is_empty() { home.clone() } else { home.join(folder) };
            if path.is_dir() {
                out.push((label.to_string(), path, RootKind::Quick));
            }
        }
    }
    out.push(("시동 디스크 (/)".into(), PathBuf::from("/"), RootKind::Drive));
    out.push(("마운트된 볼륨".into(), PathBuf::from("/Volumes"), RootKind::Drive));
    out
}

/// True for a folder on another PC: a UNC path or a mapped network drive. Their folders are
/// not walked for sizes (a whole NAS over SMB).
#[cfg(windows)]
pub fn on_network(path: &str) -> bool {
    const REMOTE: u32 = 4;
    let p = match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case("UNC\\") => return true,
        Some(rest) => rest,
        None => path,
    };
    if p.starts_with(r"\\") || p.starts_with("//") {
        return true;
    }
    let b = p.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let root = wide(&format!("{}:\\", b[0] as char));
        // SAFETY: `root` is NUL-terminated.
        return unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) } == REMOTE;
    }
    false
}

#[cfg(target_os = "macos")]
pub fn on_network(path: &str) -> bool {
    let Ok(path) = std::ffi::CString::new(path) else { return false };
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: statfs fills the output on success, and the path is NUL-terminated.
    unsafe {
        libc::statfs(path.as_ptr(), info.as_mut_ptr()) == 0 && info.assume_init().f_flags & libc::MNT_LOCAL as u32 == 0
    }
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
    fn list_sized(&self, path: &str) -> Result<Listed> {
        let dir = self.list(path)?;
        if on_network(path) {
            // Files keep their own sizes; their folders are not walked.
            return Ok(Listed { dir, sizes: None });
        }
        let folders: std::collections::VecDeque<String> =
            dir.entries.iter().filter(|e| e.is_dir).map(|e| e.name.clone()).collect();
        let sizes = (!folders.is_empty())
            .then(|| Box::new(LocalSizes { base: PathBuf::from(path), folders, current: None }) as Box<dyn SizeFeed>);
        Ok(Listed { dir, sizes })
    }
}

/// How long one [`LocalSizes::next`] walks before it reports.
const WALK_SLICE: std::time::Duration = std::time::Duration::from_millis(250);

/// Walks the listed folders of `base` one after another.
struct LocalSizes {
    base: PathBuf,
    folders: std::collections::VecDeque<String>,
    current: Option<(String, crate::dirsize::Walker)>,
}

impl SizeFeed for LocalSizes {
    fn next(&mut self) -> SizeEvent {
        if self.current.is_none() {
            let Some(name) = self.folders.pop_front() else { return SizeEvent::End };
            let walker = crate::dirsize::Walker::new(&self.base.join(&name));
            self.current = Some((name, walker));
        }
        let (name, walker) = self.current.as_mut().expect("set above");
        let s = walker.step(WALK_SLICE);
        let ev = SizeEvent::Size(name.clone(), s);
        if s.done {
            self.current = None;
        }
        ev
    }
}

/// A peer's folder sizes, read from the listing's connection.
struct RemoteSizes(crate::client::SizeStream);

impl SizeFeed for RemoteSizes {
    fn next(&mut self) -> SizeEvent {
        self.0.next_event()
    }
    fn waits_on_network(&self) -> bool {
        true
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
        Ok(remote_dir(crate::client::list(&self.cfg, &self.host, path)?))
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list_sized(&self, path: &str) -> Result<Listed> {
        let (l, stream) = crate::client::list_sized(&self.cfg, &self.host, path)?;
        Ok(Listed { dir: remote_dir(l), sizes: Some(Box::new(RemoteSizes(stream))) })
    }
}

fn remote_dir(l: crate::client::Listing) -> Dir {
    let entries = l
        .entries
        .into_iter()
        .map(|e| Entry { name: e.name, is_dir: e.is_dir, size: e.size, mtime_ns: e.mtime_ns })
        .collect();
    Dir { entries, total: l.total }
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

    /// Every event of a feed, up to its end.
    fn drain(feed: &mut dyn SizeFeed) -> Vec<SizeEvent> {
        let mut out = Vec::new();
        loop {
            let ev = feed.next();
            if ev == SizeEvent::End {
                return out;
            }
            out.push(ev);
            assert!(out.len() < 10_000, "the feed never ends");
        }
    }

    #[test]
    fn local_source_sizes_each_listed_folder_in_order() {
        let d = std::env::temp_dir().join(format!("tailpipe-src-sized-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("b/깊은/아래")).unwrap();
        std::fs::create_dir_all(d.join("a 빈 폴더")).unwrap();
        std::fs::write(d.join("b/one.bin"), vec![0u8; 1000]).unwrap();
        std::fs::write(d.join("b/깊은/아래/two.bin"), vec![0u8; 24]).unwrap();
        std::fs::write(d.join("top.txt"), b"hello").unwrap();
        let listed = LocalSource.list_sized(d.to_str().unwrap()).unwrap();
        assert_eq!(listed.dir, LocalSource.list(d.to_str().unwrap()).unwrap(), "the same listing");
        let events = drain(listed.sizes.expect("a local listing with folders has sizes").as_mut());
        // The last event of each folder is its finished total; folders come in listing order.
        let finished: Vec<&SizeEvent> =
            events.iter().filter(|e| matches!(e, SizeEvent::Size(_, s) if s.done)).collect();
        assert_eq!(
            finished,
            [
                &SizeEvent::Size("a 빈 폴더".into(), DirSize { bytes: 0, files: 0, done: true, partial: false }),
                &SizeEvent::Size("b".into(), DirSize { bytes: 1024, files: 2, done: true, partial: false }),
            ]
        );
        assert!(!events.contains(&SizeEvent::Waiting));
        std::fs::remove_dir_all(d.join("a 빈 폴더")).unwrap();
        std::fs::remove_dir_all(d.join("b")).unwrap();
        let no_folders = LocalSource.list_sized(d.to_str().unwrap()).unwrap();
        assert!(no_folders.sizes.is_none(), "nothing to walk");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    #[cfg(windows)]
    fn network_folders_are_told_apart_from_local_ones() {
        assert!(on_network(r"\\nas\share\backup"));
        assert!(on_network(r"\\?\UNC\nas\share"));
        assert!(on_network("//nas/share"));
        assert!(!on_network(r"C:\Users"));
        assert!(!on_network(r"\\?\C:\Users"));
        assert!(!on_network(""));
        let c = std::env::temp_dir();
        assert!(!on_network(c.to_str().unwrap()), "the temp folder is on a local disk");
    }

    #[test]
    #[cfg(windows)]
    fn local_roots_have_quick_access_and_drives() {
        let roots = local_roots();
        assert!(roots.iter().any(|(_, p, k)| *k == RootKind::Quick && p.is_dir()), "{roots:?}");
        let c = roots.iter().find(|(_, p, k)| *k == RootKind::Drive && p.as_os_str() == r"C:\");
        assert!(c.is_some_and(|(label, _, _)| label.contains("(C:)")), "{roots:?}");
        let quick = roots.iter().position(|r| r.2 == RootKind::Quick).unwrap();
        let drive = roots.iter().position(|r| r.2 == RootKind::Drive).unwrap();
        assert!(quick < drive, "quick access first");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_root_paths_can_be_opened_as_native_paths() {
        use super::super::tree::{PathStyle, join};
        let roots = local_roots();
        assert!(roots.iter().any(|(_, p, k)| *k == RootKind::Drive && p == Path::new("/")));
        assert!(roots.iter().any(|(_, p, k)| *k == RootKind::Drive && p == Path::new("/Volumes")));
        assert_eq!(join("/", "Volumes", PathStyle::Posix), "/Volumes");
        assert!(!on_network("/"));
    }
}
