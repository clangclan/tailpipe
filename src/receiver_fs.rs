//! Filesystem operations scoped to the receiver's opened destination directories.

use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::fs::TryLockError;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{fsio, pathutil};

pub(super) const BUSY: &str =
    "another transfer is writing this file at the same time; send it again when that one has finished";
const CHANGED: &str = "the destination changed after the transfer was planned; send it again to review the new file";

/// A directory opened without following aliases that redirect traversal, together with
/// its opened ancestors up to the receive root. On Windows the handles deny delete
/// sharing; folders above the receive root are checked while walking to it but not kept
/// open, so other programs can still use them. On Linux child operations are relative to
/// the opened directory descriptor.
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
        let top = parents.pop().expect("absolute path has an ancestor");
        let mut dir = Self::open(top, None, parents.is_empty())?;
        while let Some(parent) = parents.pop() {
            dir = dir.child(parent.file_name().expect("non-root directory has a name"), false, parents.is_empty())?;
        }
        // Release the transient ancestors: only the receive root and below stay pinned.
        let root = Arc::try_unwrap(dir).map_err(|_| unsafe_path())?;
        Ok(Arc::new(Self { _parent: None, ..root }))
    }

    /// `pin` keeps other programs from renaming or deleting the directory while it is open.
    fn open(path: &Path, parent: Option<Arc<Self>>, pin: bool) -> io::Result<Arc<Self>> {
        let mut options = no_follow();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
                FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
            };
            // Windows exempts attribute-only handles from sharing checks. Request
            // traversal access so omitting FILE_SHARE_DELETE actually pins the name.
            options
                .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | if pin { 0 } else { FILE_SHARE_DELETE })
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
        }
        #[cfg(unix)]
        {
            let _ = pin;
            use std::os::unix::fs::OpenOptionsExt;
            #[cfg(target_os = "linux")]
            let access = libc::O_PATH;
            #[cfg(not(target_os = "linux"))]
            let access = libc::O_RDONLY;
            options.read(true).custom_flags(access | libc::O_DIRECTORY | libc::O_NOFOLLOW);
        }
        let file = options.open(path)?;
        let md = file.metadata()?;
        if fsio::handle_redirects(&file, &md)? || !md.is_dir() {
            return Err(unsafe_path());
        }
        let path = if cfg!(windows) {
            let path = fs::canonicalize(path)?;
            if parent.as_ref().is_some_and(|parent| path.parent() != Some(parent.canonical_path())) {
                return Err(unsafe_path());
            }
            path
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
        self.child(name, create, true)
    }

    fn child(self: &Arc<Self>, name: &OsStr, create: bool, pin: bool) -> io::Result<Arc<Self>> {
        let path = self.path().join(name);
        let dir = match Self::open(&path, Some(self.clone()), pin) {
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&path) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                    _ => {}
                }
                Self::open(&path, Some(self.clone()), pin)?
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
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "receive path redirects to another location or has an unsupported file type",
    )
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

pub(super) fn metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(md) if (md.is_dir() || md.is_file()) && !fsio::metadata_redirects(path, &md)? => Ok(Some(md)),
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
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES,
        };
        options
            .access_mode(FILE_READ_ATTRIBUTES | if write { FILE_WRITE_ATTRIBUTES } else { 0 })
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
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
        if !md.is_file() || fsio::handle_redirects(file, &md)? {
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
    let open = || no_follow().read(true).write(write).create_new(create_new).open(path);
    #[cfg(windows)]
    let file = match open() {
        Err(e) if write && !create_new && e.kind() == io::ErrorKind::PermissionDenied => {
            // An interruption between applying the read-only flag and publishing a
            // part can leave that flag on the file we need to resume.
            let attrs = open_attributes(path, true)?;
            check_temp(&attrs)?;
            if clear_readonly(&attrs)?.is_none() {
                return Err(e);
            }
            drop(attrs);
            open()?
        }
        result => result?,
    };
    #[cfg(unix)]
    let file = open()?;
    check_temp(&file)?;
    Ok(file)
}

fn check_temp(file: &File) -> io::Result<[u64; 2]> {
    let md = file.metadata()?;
    if !md.is_file() || fsio::handle_redirects(file, &md)? {
        return Err(unsafe_path());
    }
    let (id, _, links) = file_id(file)?;
    if links != 1 {
        return Err(unsafe_path());
    }
    Ok(id)
}

pub(super) fn remove_temp(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        fsio::retry_replace(path, || match open_for_delete(path, false) {
            // Other programs may keep the temp file open (sync clients, indexers, backup
            // tools). The identity check on this handle, not the share mode, decides what
            // is deleted.
            Ok(file) => {
                check_temp(&file)?;
                let readonly = clear_readonly(&file)?;
                if let Err(e) = delete_on_close(&file) {
                    if let Some(original) = readonly {
                        file.set_permissions(original)?;
                    }
                    return Err(e);
                }
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        })
    }
    #[cfg(unix)]
    {
        if let Some(md) = metadata(path)? {
            if !md.is_file() {
                return Err(unsafe_path());
            }
            fsio::remove_if_exists(path)?;
        }
        Ok(())
    }
}

/// `create` claims a lock file with exclusive sharing; otherwise the file is opened to
/// be deleted and other handles that allow deletion may stay open.
#[cfg(windows)]
fn open_for_delete(path: &Path, create: bool) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES,
    };
    no_follow()
        .write(true)
        .access_mode(FILE_READ_ATTRIBUTES | DELETE | if create { 0 } else { FILE_WRITE_ATTRIBUTES })
        .share_mode(if create { 0 } else { FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE })
        .create(create)
        .open(path)
}

/// Mark the file for deletion when this handle closes. POSIX semantics free the name at
/// that point even if other handles are still open, so the temp file can be created again.
#[cfg(windows)]
fn delete_on_close(file: &File) -> io::Result<()> {
    use std::{mem, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
        FILE_DISPOSITION_INFO_EX, FileDispositionInfo, FileDispositionInfoEx, SetFileInformationByHandle,
    };
    let handle = file.as_raw_handle();
    let posix =
        FILE_DISPOSITION_INFO_EX { Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS };
    // SAFETY: the handle remains open and each info is valid for the duration of its call.
    let ok = unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfoEx,
            (&raw const posix).cast(),
            mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_INVALID_PARAMETER: older Windows
    // or file systems without POSIX deletion (FAT, some SMB servers).
    if !matches!(e.raw_os_error(), Some(1 | 50 | 87)) {
        return Err(e);
    }
    let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    let ok = unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfo,
            (&raw const info).cast(),
            mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn clear_readonly(file: &File) -> io::Result<Option<fs::Permissions>> {
    let original = file.metadata()?.permissions();
    if !original.readonly() {
        return Ok(None);
    }
    let mut writable = original.clone();
    #[allow(clippy::permissions_set_readonly_false)]
    writable.set_readonly(false);
    file.set_permissions(writable)?;
    Ok(Some(original))
}

/// An OS lock is released when a process exits. If its name survives an abrupt exit,
/// a later receiver can lock the same file and continue.
pub(super) struct Claim {
    path: PathBuf,
    file: File,
    #[cfg(unix)]
    id: [u64; 2],
}

impl Claim {
    pub(super) fn take(path: &Path) -> io::Result<Self> {
        let name = path.file_name().ok_or_else(unsafe_path)?;
        let path = path.with_file_name(pathutil::receive_lock_name(name));
        #[cfg(windows)]
        {
            let file = claim_windows(|| open_for_delete(&path, true))?;
            check_temp(&file)?;
            Ok(Self { path, file })
        }
        #[cfg(unix)]
        {
            let file = no_follow().read(true).write(true).create(true).truncate(false).open(&path)?;
            let id = check_temp(&file)?;
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Err(io::Error::new(io::ErrorKind::ResourceBusy, BUSY)),
                Err(TryLockError::Error(e)) => return Err(e),
            }
            let claim = Self { path, file, id };
            // An opener may have waited on the inode that the prior owner just unlinked.
            // Accept only the inode currently visible at the lock path.
            if !claim.current()? {
                return Err(io::Error::new(io::ErrorKind::ResourceBusy, BUSY));
            }
            Ok(claim)
        }
    }

    #[cfg(unix)]
    fn current(&self) -> io::Result<bool> {
        match open_attributes(&self.path, false) {
            Ok(file) => Ok(file_id(&file)?.0 == self.id),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(windows)]
fn claim_windows(open: impl Fn() -> io::Result<File>) -> io::Result<File> {
    // A file that is already marked for deletion can report ACCESS_DENIED while its
    // handle finishes closing. Retry it briefly and preserve real permission errors.
    let mut backoff = [5, 15, 40].into_iter();
    loop {
        match open() {
            Err(e) if matches!(e.raw_os_error(), Some(32 | 33 | 303)) => {
                return Err(io::Error::new(io::ErrorKind::ResourceBusy, BUSY));
            }
            Err(e) if e.raw_os_error() == Some(5) => match backoff.next() {
                Some(ms) => std::thread::sleep(std::time::Duration::from_millis(ms)),
                None => return Err(e),
            },
            result => return result,
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        #[cfg(windows)]
        // The exclusive handle marks its own file for deletion. The OS drops the
        // claim and removes the name when this handle closes.
        if let Err(e) = delete_on_close(&self.file) {
            log::warn!("{}: cannot remove transfer lock: {e}", self.path.display());
        }
        #[cfg(unix)]
        {
            if self.current().is_ok_and(|current| current) {
                let _ = fsio::remove_if_exists(&self.path);
            }
            let _ = self.file.unlock();
        }
    }
}

pub(super) fn commit(part: &Path, file: File, dst: &Path, expected: Option<Stamp>, readonly: bool) -> io::Result<()> {
    replace_destination(part, file, dst, expected, readonly, |part, dst, exists| {
        if exists { fsio::replace_file(part, dst) } else { fsio::publish_new_file(part, dst) }
    })
}

fn replace_destination(
    part: &Path,
    file: File,
    dst: &Path,
    expected: Option<Stamp>,
    readonly: bool,
    replace: impl Fn(&Path, &Path, bool) -> io::Result<()>,
) -> io::Result<()> {
    let part_id = check_temp(&file)?;
    #[cfg(windows)]
    let part_permissions = readonly.then(|| set_received_readonly(&file, dst)).flatten();
    // FAT and some SMB servers require the source to have no open handles at rename.
    // Recheck the part's identity on each attempt, then close that handle too.
    #[cfg(windows)]
    drop(file);
    let mut checked = expected;
    let mut old_permissions = None;
    let result = fsio::retry_replace(dst, || {
        revalidate(dst, checked)?;
        let actual_part = open_attributes(part, false)?;
        if check_temp(&actual_part)? != part_id {
            return Err(unsafe_path());
        }
        drop(actual_part);
        if cfg!(windows) && checked.is_some_and(|stamp| stamp.readonly) {
            let old = open_attributes(dst, true)?;
            if Some(Stamp::from_file(&old)?) != checked || file_id(&old)?.2 != 1 {
                return Err(unsafe_path());
            }
            let original_stamp = checked.expect("read-only destination");
            old_permissions = clear_readonly(&old)?.map(|perm| (original_stamp.id, perm));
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
        let restore_dst = old_permissions.map_or(Ok(()), |(id, perm)| restore_permissions(dst, id, perm));
        #[cfg(windows)]
        let restore_dst =
            restore_dst.and(part_permissions.map_or(Ok(()), |perm| restore_permissions(part, part_id, perm)));
        restore_dst.map_err(|restore| io::Error::other(format!("{e}; restore permissions: {restore}")))?;
        return Err(e);
    }
    #[cfg(unix)]
    if readonly {
        set_received_readonly(&file, dst);
    }
    Ok(())
}

fn set_received_readonly(file: &File, dst: &Path) -> Option<fs::Permissions> {
    let set = file.metadata().and_then(|md| {
        let original = md.permissions();
        let mut permissions = original.clone();
        permissions.set_readonly(true);
        file.set_permissions(permissions)?;
        Ok(original)
    });
    match set {
        Ok(permissions) => Some(permissions),
        Err(e) => {
            log::warn!("{}: cannot set read-only permissions: {e}", dst.display());
            None
        }
    }
}

fn restore_permissions(path: &Path, id: [u64; 2], permissions: fs::Permissions) -> io::Result<()> {
    let file = open_attributes(path, true)?;
    if check_temp(&file)? != id {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, CHANGED));
    }
    file.set_permissions(permissions)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn directory_anchors_share_writes_and_deny_rename() {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ADD_FILE, FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };
        let root = std::env::temp_dir().join(format!("tailpipe-anchor-{}", std::process::id()));
        let child = root.join("child");
        let renamed = root.join("renamed");
        fs::create_dir_all(&child).unwrap();
        let dir = Directory::root(&child).unwrap();
        for path in [&root, &child] {
            let write = OpenOptions::new()
                .access_mode(FILE_ADD_FILE | FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .unwrap();
            drop(write);
        }
        assert!(fs::rename(&child, &renamed).is_err());
        drop(dir);
        fs::rename(&child, &renamed).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn anchors_pin_the_receive_root_and_below_but_not_its_ancestors() {
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let open_delete = |path: &Path| {
            OpenOptions::new()
                .access_mode(DELETE)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
        };
        let above = std::env::temp_dir().join(format!("tailpipe-anchor-above-{}", std::process::id()));
        let recv = above.join("recv");
        fs::create_dir_all(&recv).unwrap();
        // Another process already holds a folder above the receive root with delete access.
        let held = open_delete(&above).unwrap();
        let dir = Directory::root(&recv).unwrap();
        let inner = dir.create_subtree("inner").unwrap();
        drop(held);
        drop(open_delete(&above).unwrap());
        for pinned in [&recv, &recv.join("inner")] {
            assert_eq!(open_delete(pinned).unwrap_err().raw_os_error(), Some(32), "{}", pinned.display());
        }
        drop(inner);
        drop(dir);
        drop(open_delete(&recv).unwrap());
        fs::remove_dir_all(above).unwrap();
    }

    #[test]
    fn replacement_closes_part_before_renaming_and_restores_permissions_on_error() {
        let root = std::env::temp_dir().join(format!("tailpipe-replace-readonly-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let part = root.join("part");
        let dst = root.join("dst");
        fs::write(&part, b"new").unwrap();
        fs::write(&dst, b"old").unwrap();
        fsio::set_readonly(&dst, true).unwrap();
        let original = Stamp::read(&dst).unwrap();
        let file = open_temp(&part, true, false).unwrap();
        let result = replace_destination(&part, file, &dst, original, true, |part, dst, exists| {
            assert!(exists);
            assert!(!fs::metadata(dst).unwrap().permissions().readonly());
            let exclusive_part = OpenOptions::new().read(true).share_mode(0).open(part).unwrap();
            assert!(exclusive_part.metadata().unwrap().permissions().readonly());
            Err(io::Error::other("injected move failure"))
        });
        assert_eq!(result.unwrap_err().to_string(), "injected move failure");
        assert_eq!(fs::read(&dst).unwrap(), b"old");
        assert!(fs::metadata(&dst).unwrap().permissions().readonly());
        assert!(!fs::metadata(&part).unwrap().permissions().readonly());
        fsio::set_readonly(&dst, false).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_readonly_part_can_be_resumed_and_removed() {
        let root = std::env::temp_dir().join(format!("tailpipe-readonly-part-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let part = root.join("part");
        fs::write(&part, b"data").unwrap();
        fsio::set_readonly(&part, true).unwrap();
        let resumed = open_temp(&part, true, false).unwrap();
        assert!(!resumed.metadata().unwrap().permissions().readonly());
        drop(resumed);
        fsio::set_readonly(&part, true).unwrap();
        remove_temp(&part).unwrap();
        assert!(!part.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remove_temp_succeeds_while_another_handle_allows_delete() {
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
        let root = std::env::temp_dir().join(format!("tailpipe-remove-shared-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let part = root.join("part");
        fs::write(&part, b"data").unwrap();
        // A sync client, indexer or backup tool reading the old temp file.
        let other = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&part)
            .unwrap();
        let started = std::time::Instant::now();
        remove_temp(&part).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_millis(200), "no sharing retries");
        assert!(!part.exists());
        // The name is free at once, so the receiver can create the temp file again.
        let again = open_temp(&part, true, true).unwrap();
        drop(again);
        drop(other);
        remove_temp(&part).unwrap();
        assert!(!part.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn claim_retries_pending_deletion_and_preserves_permission_errors() {
        use std::cell::Cell;
        let root = std::env::temp_dir().join(format!("tailpipe-claim-retry-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let lock = root.join("lock");
        let attempts = Cell::new(0);
        let file = claim_windows(|| {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 { Err(io::Error::from_raw_os_error(5)) } else { open_for_delete(&lock, true) }
        })
        .unwrap();
        assert_eq!(attempts.get(), 2);
        assert_eq!(claim_windows(|| open_for_delete(&lock, true)).unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        delete_on_close(&file).unwrap();
        drop(file);
        assert!(!lock.exists());
        let denied = claim_windows(|| Err(io::Error::from_raw_os_error(5))).unwrap_err();
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
        fs::remove_dir_all(root).unwrap();
    }
}
