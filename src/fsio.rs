//! OS-specific file I/O (spec §6.2, §6.3).

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const FADVISE_THRESHOLD: u64 = 64 << 20;

/// Whether a filesystem entry represents another path. Inspect the final component
/// without following it so storage features such as Cloud Files remain accessible.
pub(crate) fn metadata_redirects(path: &Path, md: &Metadata) -> io::Result<bool> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES,
        };
        if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return Ok(false);
        }
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        handle_redirects(&file, &file.metadata()?)
    }
    #[cfg(unix)]
    {
        let _ = path;
        Ok(md.file_type().is_symlink())
    }
}

pub(crate) fn handle_redirects(file: &File, md: &Metadata) -> io::Result<bool> {
    #[cfg(windows)]
    {
        use std::{mem, os::windows::fs::MetadataExt, os::windows::io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FileAttributeTagInfo, GetFileInformationByHandleEx,
        };
        if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return Ok(false);
        }
        let mut info = mem::MaybeUninit::<FILE_ATTRIBUTE_TAG_INFO>::uninit();
        // SAFETY: the output buffer is valid for the stated size and initialized on success.
        unsafe {
            if GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileAttributeTagInfo,
                info.as_mut_ptr().cast(),
                mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let info = info.assume_init();
            Ok(info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && name_surrogate(info.ReparseTag))
        }
    }
    #[cfg(unix)]
    {
        let _ = file;
        Ok(md.file_type().is_symlink())
    }
}

#[cfg(windows)]
fn name_surrogate(tag: u32) -> bool {
    tag & 0x2000_0000 != 0 // IsReparseTagNameSurrogate
}

/// Open a source file for sequential reading.
/// Windows: `FILE_FLAG_SEQUENTIAL_SCAN`. Linux: `O_NOATIME` (fallback without on EPERM) and
/// `POSIX_FADV_SEQUENTIAL` for files >= 64 MiB.
pub fn open_read(path: &Path, size: u64) -> io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN;
        let _ = size;
        OpenOptions::new().read(true).custom_flags(FILE_FLAG_SEQUENTIAL_SCAN).open(path)
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let f = match OpenOptions::new().read(true).custom_flags(libc::O_NOATIME).open(path) {
            Ok(f) => f,
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => OpenOptions::new().read(true).open(path)?,
            Err(e) => return Err(e),
        };
        if size >= FADVISE_THRESHOLD {
            unsafe {
                libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL);
            }
        }
        Ok(f)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = size;
        OpenOptions::new().read(true).open(path)
    }
}

/// Drop already-consumed pages of a large source file from the page cache (Linux only).
pub fn advise_dontneed(f: &File, offset: u64, len: u64) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::posix_fadvise(f.as_raw_fd(), offset as libc::off_t, len as libc::off_t, libc::POSIX_FADV_DONTNEED);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (f, offset, len);
    }
}

pub fn read_exact_at(f: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            match f.seek_read(buf, offset) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file is shorter than expected")),
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        let _ = &mut buf;
        let _ = &mut offset;
        f.read_exact_at(buf, offset)
    }
}

pub fn write_all_at(f: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            match f.seek_write(buf, offset) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "write returned 0")),
                Ok(n) => {
                    buf = &buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        let _ = &mut buf;
        let _ = &mut offset;
        f.write_all_at(buf, offset)
    }
}

/// Modification time as signed nanoseconds since the Unix epoch.
pub fn mtime_ns(md: &Metadata) -> i64 {
    match md.modified() {
        Ok(t) => system_time_to_ns(t),
        Err(_) => 0,
    }
}

pub fn system_time_to_ns(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
    }
}

pub fn ns_to_system_time(ns: i64) -> SystemTime {
    if ns >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ns as u64)
    } else {
        UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs())
    }
}

/// Atomically move `src` over `dst`.
/// Windows: `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`.
pub fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        move_file(src, dst, true)
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(src, dst)
    }
}

/// Publish a completed part without replacing an entry that appeared in the meantime.
pub fn publish_new_file(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        move_file(src, dst, false)
    }
    #[cfg(unix)]
    {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        match rename_noreplace(src, dst) {
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)) => {}
            result => return result,
        }
        // Older filesystems can still publish exclusively if they implement hard links.
        std::fs::hard_link(src, dst)?;
        let _ = std::fs::remove_file(src);
        Ok(())
    }
}

/// Rename a file or directory atomically, with no fallback that could split the operation.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(src.as_os_str().as_bytes())?;
    let to = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL terminated and remain valid during the call.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    // SAFETY: both paths are NUL terminated and remain valid during the call.
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(windows)]
fn move_file(src: &Path, dst: &Path, replace: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let w = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain(std::iter::once(0)).collect() };
    let (s, d) = (w(src), w(dst));
    let flags = MOVEFILE_WRITE_THROUGH | if replace { MOVEFILE_REPLACE_EXISTING } else { 0 };
    let ok = unsafe { MoveFileExW(s.as_ptr(), d.as_ptr(), flags) };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// [`replace_file`], retried a few times with a short backoff while the destination is
/// briefly held open by someone else (antivirus scanners, indexers: `ERROR_ACCESS_DENIED`,
/// `ERROR_SHARING_VIOLATION`). The error returned is the last attempt's.
pub fn replace_file_retrying(src: &Path, dst: &Path) -> io::Result<()> {
    retry_replace(dst, || replace_file(src, dst))
}

const BACKOFF_MS: [u64; 5] = [20, 50, 100, 200, 400];

/// Retry the entire checked operation, so each rename uses a fresh validation.
pub fn retry_replace(dst: &Path, replace: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    retry_with(dst, BACKOFF_MS.iter().copied().map(Duration::from_millis), replace)
}

/// [`retry_replace`] that keeps trying (every half second after the backoff) until `budget`
/// would be passed: for programs, which antivirus scanners can hold for seconds after they
/// were written.
pub fn retry_replace_within(dst: &Path, budget: Duration, replace: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let waits = BACKOFF_MS.iter().copied().chain(std::iter::repeat(500)).map(Duration::from_millis);
    let mut spent = Duration::ZERO;
    let waits = waits.take_while(move |w| {
        spent += *w;
        spent <= budget
    });
    retry_with(dst, waits, replace)
}

fn retry_with(
    dst: &Path,
    mut waits: impl Iterator<Item = Duration>,
    mut replace: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    loop {
        match replace() {
            Err(e) if is_transient(&e) => match waits.next() {
                Some(wait) => {
                    log::debug!("replacing {}: {e}; retrying in {wait:?}", dst.display());
                    std::thread::sleep(wait);
                }
                None => return Err(e),
            },
            other => return other,
        }
    }
}

fn is_transient(e: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

pub fn set_readonly(path: &Path, readonly: bool) -> io::Result<()> {
    let md = std::fs::metadata(path)?;
    let mut perm = md.permissions();
    if perm.readonly() == readonly {
        return Ok(());
    }
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(readonly);
    std::fs::set_permissions(path, perm)
}

/// Remove a file, ignoring "not found".
pub fn remove_if_exists(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program just written may be held by an antivirus scanner for seconds: a replace with
    /// a budget keeps trying that long, and gives up once it is spent.
    #[cfg(windows)]
    #[test]
    fn a_replace_waits_out_a_hold_within_its_budget() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("tailpipe-fsio-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (src, dst) = (dir.join("new"), dir.join("old"));
        std::fs::write(&dst, b"old").unwrap();
        let hold = || std::fs::OpenOptions::new().read(true).share_mode(0).open(&dst).unwrap();
        std::fs::write(&src, b"new").unwrap();
        let held = hold();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            drop(held);
        });
        let t = std::time::Instant::now();
        retry_replace_within(&dst, Duration::from_secs(10), || replace_file(&src, &dst)).unwrap();
        assert!(t.elapsed() >= Duration::from_secs(1), "{:?}", t.elapsed());
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        release.join().unwrap();
        std::fs::write(&src, b"newer").unwrap();
        let held = hold();
        let t = std::time::Instant::now();
        assert!(retry_replace_within(&dst, Duration::from_millis(100), || replace_file(&src, &dst)).is_err());
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn reparse_tags_distinguish_redirects_from_storage_features() {
        assert!(name_surrogate(0xA000_000C)); // SYMLINK
        assert!(name_surrogate(0xA000_0003)); // MOUNT_POINT
        assert!(!name_surrogate(0x9000_001A)); // CLOUD
        assert!(!name_surrogate(0x9000_F01A)); // CLOUD_F
        assert!(!name_surrogate(0x8000_0017)); // WOF
        assert!(!name_surrogate(0x8000_0013)); // DEDUP
    }

    #[test]
    fn time_roundtrip() {
        // Windows `SystemTime` has 100 ns resolution.
        for ns in [0i64, 100, 1_700_000_000_123_456_700, -1_000_000_000] {
            assert_eq!(system_time_to_ns(ns_to_system_time(ns)), ns);
        }
    }

    #[test]
    fn positional_io_and_replace() {
        let dir = std::env::temp_dir().join(format!("tailpipe-fsio-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.part");
        let b = dir.join("b.txt");
        std::fs::write(&b, b"old").unwrap();
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&a).unwrap();
        write_all_at(&f, b"world", 6).unwrap();
        write_all_at(&f, b"hello ", 0).unwrap();
        let mut buf = [0u8; 11];
        read_exact_at(&f, &mut buf, 0).unwrap();
        assert_eq!(&buf, b"hello world");
        assert!(read_exact_at(&f, &mut [0u8; 4], 9).is_err());
        drop(f);
        replace_file(&a, &b).unwrap();
        assert_eq!(std::fs::read(&b).unwrap(), b"hello world");
        assert!(!a.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn replace_waits_for_a_briefly_open_destination() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("tailpipe-fsio-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.part"), dir.join("b.txt"));
        std::fs::write(&a, b"new").unwrap();
        std::fs::write(&b, b"old").unwrap();
        // Like a virus scanner: the destination is open without sharing for a moment.
        let held = OpenOptions::new().read(true).share_mode(0).open(&b).unwrap();
        assert!(is_transient(&replace_file(&a, &b).unwrap_err()));
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            drop(held);
        });
        replace_file_retrying(&a, &b).unwrap();
        t.join().unwrap();
        assert_eq!(std::fs::read(&b).unwrap(), b"new");
        // A real error is reported as itself, without retrying.
        let e = replace_file_retrying(&dir.join("missing"), &b).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
