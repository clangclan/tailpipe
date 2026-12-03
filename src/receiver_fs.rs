//! Filesystem operations scoped to the receiver's opened destination directories.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{fsio, pathutil};

pub(super) const BUSY: &str =
    "another transfer is writing this file at the same time; send it again when that one has finished";
const CHANGED: &str = "the destination changed after the transfer was planned; send it again to review the new file";

/// A directory opened without following aliases that redirect traversal, together with
/// its opened ancestors. On Windows the handles deny write and delete sharing. On Linux child
/// operations are relative to the opened directory descriptor.
#[derive(Debug)]
pub(crate) struct Directory {
    path: PathBuf,
    file: File,
    _parent: Option<Arc<Directory>>,
}

impl Directory {
    pub(crate) fn root(path: &Path) -> io::Result<Arc<Self>> {
        let full = fs::canonicalize(path)?;
        let mut parents = full.ancestors().collect::<Vec<_>>();
        let mut dir = Self::open(parents.pop().expect("absolute path has an ancestor"), None)?;
        for parent in parents.into_iter().rev() {
            dir = dir.subdir(parent.file_name().expect("non-root directory has a name"), false)?;
        }
        Ok(dir)
    }

    fn open(path: &Path, parent: Option<Arc<Self>>) -> io::Result<Arc<Self>> {
        let mut options = no_follow();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
            };
            options
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            #[cfg(target_os = "linux")]
            let access = libc::O_PATH;
            #[cfg(not(target_os = "linux"))]
            let access = libc::O_RDONLY;
            options.read(true).custom_flags(access | libc::O_DIRECTORY | libc::O_NOFOLLOW);
        }
        let file = options.open(path)?;
        let md = file.metadata()?;
        if is_redirect(&md) || !md.is_dir() {
            return Err(unsafe_path());
        }
        let path = if cfg!(windows) {
            fs::canonicalize(path)?
        } else if let Some(parent) = &parent {
            parent.path.join(path.file_name().ok_or_else(unsafe_path)?)
        } else {
            path.to_path_buf()
        };
        Ok(Arc::new(Self { path, file, _parent: parent }))
    }

    pub(super) fn path(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.path.clone()
        }
    }

    pub(super) fn id(&self) -> io::Result<[u64; 2]> {
        let (id, _, _) = file_id(&self.file)?;
        Ok(id)
    }

    pub(crate) fn canonical_path(&self) -> &Path {
        &self.path
    }

    /// Check every existing component before reserving a server session. Missing
    /// components are included in the returned path for collision checks.
    pub(crate) fn planned_subtree(self: &Arc<Self>, rel: &str) -> io::Result<PathBuf> {
        let mut dir = self.clone();
        let mut parts = rel.split('/').filter(|name| !name.is_empty());
        while let Some(name) = parts.next() {
            match dir.subdir(OsStr::new(name), false) {
                Ok(next) => dir = next,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let mut planned = dir.path.join(name);
                    planned.extend(parts);
                    return Ok(planned);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(dir.path.clone())
    }

    pub(crate) fn create_subtree(self: &Arc<Self>, rel: &str) -> io::Result<Arc<Self>> {
        let mut dir = self.clone();
        for name in rel.split('/').filter(|name| !name.is_empty()) {
            dir = dir.subdir(OsStr::new(name), true)?;
        }
        Ok(dir)
    }

    pub(super) fn subdir(self: &Arc<Self>, name: &OsStr, create: bool) -> io::Result<Arc<Self>> {
        let path = self.path().join(name);
        let dir = match Self::open(&path, Some(self.clone())) {
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&path) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                    _ => {}
                }
                Self::open(&path, Some(self.clone()))?
            }
            result => result?,
        };
        if cfg!(windows) && dir.path.file_name().is_some_and(reserved) {
            return Err(unsafe_path());
        }
        Ok(dir)
    }

    /// The manifest path has already been validated component by component.
    pub(super) fn parent(self: &Arc<Self>, rel: &str, create: bool) -> io::Result<(Arc<Self>, OsString)> {
        let mut dir = self.clone();
        let mut parts = rel.split('/').peekable();
        while let Some(component) = parts.next() {
            if parts.peek().is_none() {
                return Ok((dir, component.into()));
            }
            dir = dir.subdir(OsStr::new(component), create)?;
        }
        Err(unsafe_path())
    }
}

fn reserved(name: &OsStr) -> bool {
    pathutil::names_transfer_temp(&name.to_string_lossy())
}

fn unsafe_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "receive path is a link, reparse point, or unsupported file type")
}

fn no_follow() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options
}

fn is_redirect(md: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(unix)]
    {
        md.file_type().is_symlink()
    }
}

pub(super) fn metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(md) if !is_redirect(&md) && (md.is_dir() || md.is_file()) => Ok(Some(md)),
        Ok(_) => Err(unsafe_path()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
fn file_id(file: &File) -> io::Result<([u64; 2], [i64; 2], u64)> {
    use std::{mem, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };
    let handle = file.as_raw_handle();
    let mut id = mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    let mut basic = mem::MaybeUninit::<FILE_BASIC_INFO>::uninit();
    // The OS writes each structure in full on success.
    unsafe {
        if GetFileInformationByHandle(handle, id.as_mut_ptr()) == 0
            || GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                basic.as_mut_ptr().cast(),
                mem::size_of::<FILE_BASIC_INFO>() as u32,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let id = id.assume_init();
        let basic = basic.assume_init();
        let index = u64::from(id.nFileIndexHigh) << 32 | u64::from(id.nFileIndexLow);
        Ok((
            [u64::from(id.dwVolumeSerialNumber), index],
            [basic.ChangeTime, basic.CreationTime],
            u64::from(id.nNumberOfLinks),
        ))
    }
}

#[cfg(unix)]
fn file_id(file: &File) -> io::Result<([u64; 2], [i64; 2], u64)> {
    use std::os::unix::fs::MetadataExt;
    let md = file.metadata()?;
    Ok(([md.dev(), md.ino()], [md.ctime(), md.ctime_nsec()], md.nlink()))
}

fn open_attributes(path: &Path, write: bool) -> io::Result<File> {
    let mut options = no_follow();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES};
        options.access_mode(FILE_READ_ATTRIBUTES | if write { FILE_WRITE_ATTRIBUTES } else { 0 });
    }
    #[cfg(unix)]
    {
        let _ = write;
        options.read(true);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_PATH | libc::O_NOFOLLOW);
        }
    }
    options.open(path)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    id: [u64; 2],
    change: [i64; 2],
    pub(super) len: u64,
    pub(super) mtime: i64,
    readonly: bool,
}

impl Stamp {
    fn from_file(file: &File) -> io::Result<Self> {
        let md = file.metadata()?;
        if is_redirect(&md) || !md.is_file() {
            return Err(unsafe_path());
        }
        let (id, change, _) = file_id(file)?;
        Ok(Self { id, change, len: md.len(), mtime: fsio::mtime_ns(&md), readonly: md.permissions().readonly() })
    }

    pub(super) fn read(path: &Path) -> io::Result<Option<Self>> {
        match open_attributes(path, false) {
            Ok(file) => Self::from_file(&file).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(super) fn checkpoint_key(stamp: Option<Self>) -> u64 {
        let Some(stamp) = stamp else { return 0 };
        let mut hash = xxhash_rust::xxh3::Xxh3::new();
        for n in [
            stamp.id[0],
            stamp.id[1],
            stamp.change[0] as u64,
            stamp.change[1] as u64,
            stamp.len,
            stamp.mtime as u64,
            u64::from(stamp.readonly),
        ] {
            hash.update(&n.to_le_bytes());
        }
        hash.digest().max(1)
    }
}

pub(super) fn revalidate(path: &Path, expected: Option<Stamp>) -> io::Result<()> {
    if Stamp::read(path)? != expected {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, CHANGED));
    }
    Ok(())
}

/// Convert Windows short names and case aliases to the name on disk. Callers pin the
/// parent before this lookup and revalidate the final entry under its claim.
pub(super) fn final_path(path: PathBuf) -> io::Result<PathBuf> {
    if !cfg!(windows) {
        return Ok(path);
    }
    match fs::canonicalize(&path) {
        Ok(canonical) => {
            let name = canonical.file_name().ok_or_else(unsafe_path)?;
            if reserved(name) || canonical.parent() != path.parent() {
                return Err(unsafe_path());
            }
            Ok(canonical)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(e) => Err(e),
    }
}

pub(super) fn open_temp(path: &Path, write: bool, create_new: bool) -> io::Result<File> {
    let file = no_follow().read(true).write(write).create_new(create_new).open(path)?;
    check_temp(&file)?;
    Ok(file)
}

fn check_temp(file: &File) -> io::Result<()> {
    let md = file.metadata()?;
    if is_redirect(&md) || !md.is_file() || file_id(file)?.2 != 1 {
        return Err(unsafe_path());
    }
    Ok(())
}

pub(super) fn remove_temp(path: &Path) -> io::Result<()> {
    if let Some(md) = metadata(path)? {
        if !md.is_file() {
            return Err(unsafe_path());
        }
        fsio::remove_if_exists(path)?;
    }
    Ok(())
}

/// An OS lock is released when a process exits. If its name survives an abrupt exit,
/// a later receiver can lock the same file and continue.
pub(super) struct Claim {
    path: PathBuf,
    file: File,
    id: [u64; 2],
}

impl Claim {
    pub(super) fn take(path: &Path) -> io::Result<Self> {
        let name = path.file_name().ok_or_else(unsafe_path)?;
        let path = path.with_file_name(pathutil::receive_lock_name(name));
        let file = no_follow().read(true).write(true).create(true).truncate(false).open(&path).map_err(|e| {
            if cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 33 | 303)) {
                io::Error::new(io::ErrorKind::ResourceBusy, BUSY)
            } else {
                e
            }
        })?;
        check_temp(&file)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(io::Error::new(io::ErrorKind::ResourceBusy, BUSY)),
            Err(TryLockError::Error(e)) => return Err(e),
        }
        let id = file_id(&file)?.0;
        let claim = Self { path, file, id };
        // An opener may have waited on the inode that the prior owner just unlinked.
        // Accept only the inode currently visible at the lock path.
        if !claim.current()? {
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, BUSY));
        }
        Ok(claim)
    }

    fn current(&self) -> io::Result<bool> {
        match open_attributes(&self.path, false) {
            Ok(file) => Ok(file_id(&file)?.0 == self.id),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.current().is_ok_and(|current| current) {
            let _ = fsio::remove_if_exists(&self.path);
        }
        let _ = self.file.unlock();
    }
}

pub(super) fn commit(part: &Path, file: &File, dst: &Path, expected: Option<Stamp>, readonly: bool) -> io::Result<()> {
    replace_destination(part, file, dst, expected, |part, dst, exists| {
        if exists { fsio::replace_file(part, dst) } else { fsio::publish_new_file(part, dst) }
    })?;
    if readonly {
        let set = file.metadata().and_then(|md| {
            let mut permissions = md.permissions();
            permissions.set_readonly(true);
            file.set_permissions(permissions)
        });
        if let Err(e) = set {
            log::warn!("{}: cannot set read-only permissions: {e}", dst.display());
        }
    }
    Ok(())
}

fn replace_destination(
    part: &Path,
    file: &File,
    dst: &Path,
    expected: Option<Stamp>,
    replace: impl Fn(&Path, &Path, bool) -> io::Result<()>,
) -> io::Result<()> {
    let part_id = file_id(file)?.0;
    let mut checked = expected;
    let mut old_permissions = None;
    let result = fsio::retry_replace(dst, || {
        revalidate(dst, checked)?;
        let actual_part = open_attributes(part, false)?;
        check_temp(&actual_part)?;
        if file_id(&actual_part)?.0 != part_id {
            return Err(unsafe_path());
        }
        drop(actual_part);
        if cfg!(windows) && checked.is_some_and(|stamp| stamp.readonly) {
            let old = open_attributes(dst, true)?;
            if Some(Stamp::from_file(&old)?) != checked || file_id(&old)?.2 != 1 {
                return Err(unsafe_path());
            }
            let original = old.metadata()?.permissions();
            let mut writable = original.clone();
            #[allow(clippy::permissions_set_readonly_false)]
            writable.set_readonly(false);
            old.set_permissions(writable)?;
            let original_stamp = checked.expect("read-only destination");
            old_permissions = Some((original_stamp.id, original));
            drop(old);
            checked = Stamp::read(dst)?;
            if checked.is_none_or(|stamp| {
                stamp.id != original_stamp.id || stamp.len != original_stamp.len || stamp.mtime != original_stamp.mtime
            }) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, CHANGED));
            }
        }
        replace(part, dst, checked.is_some())
    });
    if let Err(e) = result {
        if let Some((id, permissions)) = old_permissions {
            let restored = (|| {
                let old = open_attributes(dst, true)?;
                if Stamp::from_file(&old)?.id != id {
                    return Err(io::Error::new(io::ErrorKind::AlreadyExists, CHANGED));
                }
                old.set_permissions(permissions)
            })();
            restored.map_err(|restore| io::Error::other(format!("{e}; restore permissions: {restore}")))?;
        }
        return Err(e);
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn failed_replacement_restores_readonly() {
        let root = std::env::temp_dir().join(format!("tailpipe-replace-readonly-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let part = root.join("part");
        let dst = root.join("dst");
        fs::write(&part, b"new").unwrap();
        fs::write(&dst, b"old").unwrap();
        fsio::set_readonly(&dst, true).unwrap();
        let original = Stamp::read(&dst).unwrap();
        let file = open_temp(&part, true, false).unwrap();
        let result = replace_destination(&part, &file, &dst, original, |_, dst, exists| {
            assert!(exists);
            assert!(!fs::metadata(dst).unwrap().permissions().readonly());
            Err(io::Error::other("injected move failure"))
        });
        assert_eq!(result.unwrap_err().to_string(), "injected move failure");
        assert_eq!(fs::read(&dst).unwrap(), b"old");
        assert!(fs::metadata(&dst).unwrap().permissions().readonly());
        fsio::set_readonly(&dst, false).unwrap();
        drop(file);
        fs::remove_dir_all(root).unwrap();
    }
}
