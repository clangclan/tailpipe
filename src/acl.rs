//! Folders that only administrators and the system may change (the service's config folder).
//!
//! `C:\ProgramData` lets every user create folders, and the creator owns them, so a user could
//! prepare `C:\ProgramData\Tailpipe` (or a junction there) before Tailpipe is installed. The
//! installer therefore keeps that folder as it is only if it already has exactly our owner and
//! permissions. A real folder owned by a trusted account (Administrators, SYSTEM, TrustedInstaller:
//! an earlier installer made it, with the permissions it inherited) is repaired in place, and the
//! installer's own files in it are checked. Anything else is moved aside and replaced by a fresh
//! folder made with our permissions.

use anyhow::{Context, Result, bail};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, PathBuf, Prefix};

use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, SetKernelObjectSecurity, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_EXECUTE, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
    GetFileInformationByHandle, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Owned by Administrators, not inherited from `C:\ProgramData`: full control for SYSTEM and
/// Administrators, read and execute for Users (the window reads the config).
pub const DATA_DIR_SDDL: &str = "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";
/// The same access for retained files, with a protected DACL applied directly to each file.
pub const DATA_FILE_SDDL: &str = "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)";

const INFO: u32 = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// A security descriptor made from SDDL, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn parse(sddl: &str) -> Result<Descriptor> {
        let w = wide(OsStr::new(sddl));
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `w` is NUL-terminated; on success `sd` is a LocalAlloc block owned by the result.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            bail!("invalid security descriptor {sddl}: {}", std::io::Error::last_os_error());
        }
        Ok(Descriptor(sd))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: the block came from LocalAlloc (Convert…ToSecurityDescriptorW or GetSecurityInfo).
        unsafe { LocalFree(self.0 as _) };
    }
}

/// Exclusively create a config temporary file with the service's protected owner and DACL.
pub(crate) fn create_data_file(path: &Path) -> std::io::Result<std::fs::File> {
    create_file(path, DATA_FILE_SDDL)
}

fn create_file(path: &Path, sddl: &str) -> std::io::Result<std::fs::File> {
    let sd = Descriptor::parse(sddl).map_err(std::io::Error::other)?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let path = wide(path.as_os_str());
    // SAFETY: The path is NUL-terminated and the security descriptor lives through the call.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ,
            &sa,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: A successful CreateFileW returns an owned handle.
    Ok(unsafe { std::fs::File::from_raw_handle(handle.cast()) })
}

/// Owner and DACL of `sd` as SDDL.
fn to_sddl(sd: PSECURITY_DESCRIPTOR) -> Result<String> {
    let mut s: *mut u16 = std::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: `sd` is a valid descriptor; the returned string is LocalAlloc'd and freed below.
    unsafe {
        if ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, INFO, &mut s, &mut len) == 0 {
            bail!("read a security descriptor: {}", std::io::Error::last_os_error());
        }
        let n = (0..).take_while(|&i| *s.add(i) != 0).count();
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
        LocalFree(s as _);
        Ok(out)
    }
}

/// `sddl` without the DACL's auto-inherit flags (`AI`, `AR`), which Windows sets or clears on its own.
fn normalize(sddl: &str) -> String {
    let Some(d) = sddl.find("D:") else { return sddl.to_string() };
    let flags_end = sddl[d..].find('(').map(|i| d + i).unwrap_or(sddl.len());
    let flags = sddl[d + 2..flags_end].replace("AI", "").replace("AR", "");
    format!("{}D:{flags}{}", &sddl[..d], &sddl[flags_end..])
}

/// The canonical form of `sddl` (as Windows writes it back), for comparing.
fn canonical(sddl: &str) -> Result<String> {
    Ok(normalize(&to_sddl(Descriptor::parse(sddl)?.0)?))
}

/// Open `path` itself (never what a junction or link points at) to read its attributes and security.
fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    open_secured(path, 0, FILE_SHARE_READ | FILE_SHARE_WRITE)
}

/// Hold a real directory in place while its direct entries are accessed.
pub(crate) fn hold_plain_dir(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    let f = open_no_follow(path)?;
    Ok(look(&f)?.real_dir().then_some(f))
}

/// Pin an untrusted input directory while the elevated updater reads its descendants.
pub(crate) fn hold_update_source_dir(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    // Leaving out FILE_SHARE_DELETE is what stops a rename or delete of the folder. Others may
    // still read and write in it, and a program that has it open for writing does not make
    // this open fail. (FILE_TRAVERSE counts as read access in share checks.)
    let f = open_secured(path, FILE_TRAVERSE, FILE_SHARE_READ | FILE_SHARE_WRITE)?;
    Ok(look(&f)?.real_dir().then_some(f))
}

fn open_secured(path: &Path, access: u32, share: u32) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES | access)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Owner and DACL of `path` itself as SDDL (a junction's own, not its target's).
pub fn sddl_of(path: &Path) -> Result<String> {
    let f = open_no_follow(path).with_context(|| format!("open {}", path.display()))?;
    security_of(&f)
}

fn security_of(f: &std::fs::File) -> Result<String> {
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let null = std::ptr::null_mut();
    // SAFETY: the handle is open with READ_CONTROL; on success `sd` is LocalAlloc'd and owned by `Descriptor`.
    let err = unsafe {
        GetSecurityInfo(f.as_raw_handle() as _, SE_FILE_OBJECT, INFO, null, null, null as _, null as _, &mut sd)
    };
    if err != 0 || sd.is_null() {
        bail!("read the permissions: {}", std::io::Error::from_raw_os_error(err as i32));
    }
    let sd = Descriptor(sd);
    to_sddl(sd.0)
}

/// `psid` as a string SID (`S-1-5-32-544`).
fn sid_string(psid: PSID) -> Result<String> {
    let mut s: *mut u16 = std::ptr::null_mut();
    // SAFETY: `psid` is a valid SID; the returned string is LocalAlloc'd and freed below.
    unsafe {
        if ConvertSidToStringSidW(psid, &mut s) == 0 {
            bail!("read a SID: {}", std::io::Error::last_os_error());
        }
        let n = (0..).take_while(|&i| *s.add(i) != 0).count();
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
        LocalFree(s as _);
        Ok(out)
    }
}

/// The owner of the open file or folder `f` as a string SID.
fn owner_of(f: &std::fs::File) -> Result<String> {
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let mut owner: PSID = std::ptr::null_mut();
    let null = std::ptr::null_mut();
    // SAFETY: the handle is open with READ_CONTROL; `owner` points into `sd`, which `Descriptor` frees
    // after the owner was read.
    let err = unsafe {
        GetSecurityInfo(
            f.as_raw_handle() as _,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null,
            null as _,
            null as _,
            &mut sd,
        )
    };
    if err != 0 || sd.is_null() || owner.is_null() {
        bail!("read the owner: {}", std::io::Error::from_raw_os_error(err as i32));
    }
    let sd = Descriptor(sd);
    let out = sid_string(owner);
    drop(sd);
    out
}

/// The SID of the user this process runs as.
pub fn process_user_sid() -> Result<String> {
    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            // SAFETY: the handle came from OpenProcessToken.
            unsafe { CloseHandle(self.0) };
        }
    }
    let mut h: HANDLE = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess is a pseudo handle; `h` receives a token handle owned by `Token`.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h) } == 0 {
        bail!("open the process token: {}", std::io::Error::last_os_error());
    }
    let token = Token(h);
    // A TOKEN_USER is followed by its SID; 256 bytes is far more than any SID needs.
    let mut buf = vec![0u64; 32];
    let mut len = 0u32;
    // SAFETY: `buf` is 8-byte aligned and its byte length is passed.
    let ok =
        unsafe { GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr() as _, (buf.len() * 8) as u32, &mut len) };
    if ok == 0 {
        bail!("read the process user: {}", std::io::Error::last_os_error());
    }
    // SAFETY: on success `buf` starts with a TOKEN_USER whose SID points into `buf`.
    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    sid_string(user.User.Sid)
}

/// Owners that the installer trusts.
#[derive(Debug, Clone)]
pub struct Trust {
    /// A folder owned by one of these is repaired in place instead of moved aside.
    pub dir_owners: Vec<String>,
    /// An installer file (config, log) owned by one of these is kept.
    pub entry_owners: Vec<String>,
}

/// BUILTIN\Administrators, LocalSystem, NT SERVICE\TrustedInstaller.
const SYSTEM_OWNERS: [&str; 3] =
    ["S-1-5-32-544", "S-1-5-18", "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"];

impl Trust {
    /// Folders: Administrators, SYSTEM, TrustedInstaller. Files: those and the user running the install.
    pub fn system() -> Trust {
        let dir_owners: Vec<String> = SYSTEM_OWNERS.iter().map(|s| s.to_string()).collect();
        let mut entry_owners = dir_owners.clone();
        if let Ok(me) = process_user_sid() {
            entry_owners.push(me);
        }
        Trust { dir_owners, entry_owners }
    }
}

/// What [`secure_dir`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Secured {
    /// Created, or already exactly ours with nothing to fix.
    Ready,
    /// A trusted folder whose permissions (or installer files) were fixed in place; `removed`
    /// lists installer files that were not safe and were removed or renamed aside.
    Repaired { removed: Vec<PathBuf> },
    /// What was there was moved to this path and a fresh folder made.
    MovedAside(PathBuf),
}

/// What is at a path, read from a handle to the path itself (never a link's target).
struct Seen {
    attrs: u32,
    links: u32,
    owner: Option<String>,
}

fn look(f: &std::fs::File) -> std::io::Result<Seen> {
    // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is valid; the handle is open.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Seen { attrs: info.dwFileAttributes, links: info.nNumberOfLinks, owner: owner_of(f).ok() })
}

impl Seen {
    fn real_dir(&self) -> bool {
        self.attrs & FILE_ATTRIBUTE_DIRECTORY != 0 && self.attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
    fn single_file(&self) -> bool {
        self.attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == 0 && self.links == 1
    }
    fn owned_by(&self, owners: &[String]) -> bool {
        self.owner.as_ref().is_some_and(|o| owners.iter().any(|t| t.eq_ignore_ascii_case(o)))
    }
}

/// Prevent deletion or replacement while the handle is in use, including when fixing children's
/// permissions. Exclusive write sharing on files also requires old writable handles to close.
fn open_for_repair(path: &Path) -> std::io::Result<std::fs::File> {
    open_secured(path, WRITE_DAC | WRITE_OWNER, FILE_SHARE_READ)
}

/// Give the open file or folder `f` the owner and DACL of `sd`. Only this object changes: no walk over
/// its children (which could meet links), unlike `SetSecurityInfo`/`SetNamedSecurityInfo`, which
/// propagate inheritable entries to existing children.
fn set_security(f: &std::fs::File, sd: &Descriptor) -> Result<()> {
    // SAFETY: the handle is open with WRITE_DAC | WRITE_OWNER and `sd` is a valid descriptor.
    if unsafe { SetKernelObjectSecurity(f.as_raw_handle() as _, INFO, sd.0) } == 0 {
        bail!("set the permissions: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

fn normalized_path(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut path = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::VerbatimDisk(drive) => path.push(format!("{}:", char::from(drive))),
                Prefix::VerbatimUNC(server, share) => {
                    let mut unc = std::ffi::OsString::from(r"\\");
                    unc.push(server);
                    unc.push(r"\");
                    unc.push(share);
                    path.push(unc);
                }
                _ => path.push(prefix.as_os_str()),
            },
            Component::CurDir => {}
            Component::ParentDir if path.file_name().is_some() => {
                path.pop();
            }
            Component::ParentDir => {}
            _ => path.push(part.as_os_str()),
        }
    }
    path
}

fn starts_with(path: &Path, dir: &Path) -> bool {
    let mut path = path.components();
    dir.components().all(|part| {
        path.next().is_some_and(|prefix| {
            let a: Vec<_> = part.as_os_str().encode_wide().collect();
            let b: Vec<_> = prefix.as_os_str().encode_wide().collect();
            // SAFETY: both UTF-16 slices are valid for the specified lengths.
            unsafe { CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1) == CSTR_EQUAL }
        })
    })
}

/// Protect both the lexical name and aliases that resolve into the directory. Checking existing
/// ancestors covers an alias whose final share path is missing or resolves through another link.
fn inside(path: &Path, dir: &Path) -> bool {
    let path = normalized_path(path);
    let dir = normalized_path(dir);
    if starts_with(&path, &dir) {
        return true;
    }
    let Ok(dir) = dir.canonicalize() else { return false };
    let dir = normalized_path(&dir);
    path.ancestors()
        .filter_map(|ancestor| ancestor.canonicalize().ok())
        .any(|p| starts_with(&normalized_path(&p), &dir))
}

/// Remove `p` (a link itself, never its target; a folder only if empty), or rename it aside.
fn remove_or_rename(p: &Path) -> Result<()> {
    let gone = std::fs::remove_file(p).or_else(|_| std::fs::remove_dir(p));
    if gone.is_ok() {
        return Ok(());
    }
    let aside = aside_name(p)?;
    std::fs::rename(p, &aside).with_context(|| format!("remove or move aside {}", p.display()))
}

/// Quarantine unsafe installer entries and apply the file DACL to verified retained handles.
fn check_entries(dir: &Path, entries: &[&str], trust: &Trust, sddl: &str) -> Result<(bool, Vec<PathBuf>)> {
    let descriptor = Descriptor::parse(sddl)?;
    let want = canonical(sddl)?;
    let mut repaired = false;
    let mut removed = Vec::new();
    for name in entries {
        let p = dir.join(name);
        let repair = open_for_repair(&p);
        let read = repair.as_ref().err().map(|_| open_no_follow(&p));
        let inspected = match &read {
            Some(read) => read.as_ref(),
            None => repair.as_ref(),
        };
        let unsafe_entry = match inspected {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => match std::fs::symlink_metadata(&p) {
                Ok(_) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("inspect {}", p.display())),
            },
            Ok(f) if look(f).is_ok_and(|seen| seen.single_file() && seen.owned_by(&trust.entry_owners)) => {
                if normalize(&security_of(f).with_context(|| format!("read the permissions of {}", p.display()))?)
                    != want
                {
                    let f = repair
                        .as_ref()
                        .map_err(|e| anyhow::anyhow!("open {} to repair its permissions: {e}", p.display()))?;
                    set_security(f, &descriptor)
                        .with_context(|| format!("repair the permissions of {}", p.display()))?;
                    if normalize(&security_of(f)?) != want {
                        bail!("could not verify the repaired permissions of {}", p.display());
                    }
                    repaired = true;
                }
                false
            }
            Ok(_) => true,
        };
        if unsafe_entry {
            drop((repair, read));
            remove_or_rename(&p)?;
            removed.push(p);
        }
    }
    Ok((repaired, removed))
}

/// Create `dir` with the security descriptor `sddl`, in one step (no moment with other permissions).
fn create(dir: &Path, sddl: &str) -> Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let sd = Descriptor::parse(sddl)?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let w = wide(dir.as_os_str());
    // SAFETY: `w` is NUL-terminated and `sa` points at a valid descriptor; both outlive the call.
    if unsafe { CreateDirectoryW(w.as_ptr(), &sa) } == 0 {
        bail!("create {}: {}", dir.display(), std::io::Error::last_os_error());
    }
    Ok(())
}

/// Create the elevated installer's private scratch directory atomically.
pub(crate) fn create_update_dir(dir: &Path) -> Result<()> {
    create(dir, "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
}

/// Pin an installed program or program directory with a trusted owner and no user write access.
pub(crate) fn hold_program_path(path: &Path, directory: bool) -> Result<std::fs::File> {
    use windows_sys::Win32::Foundation::{GENERIC_EXECUTE, GENERIC_READ};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, GetAce, GetSecurityDescriptorDacl, INHERIT_ONLY_ACE,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_EXECUTE, FILE_GENERIC_READ};

    let access = if directory { FILE_TRAVERSE } else { FILE_EXECUTE };
    let f = open_secured(path, access, FILE_SHARE_READ | FILE_SHARE_WRITE)
        .with_context(|| format!("open {}", path.display()))?;
    let seen = look(&f)?;
    anyhow::ensure!(
        (if directory { seen.real_dir() } else { seen.single_file() })
            && seen.owner.as_deref().is_some_and(|owner| SYSTEM_OWNERS.contains(&owner)),
        "unsafe program path {}",
        path.display()
    );
    let mut sd = std::ptr::null_mut();
    // SAFETY: `f` is an open READ_CONTROL handle. The returned descriptor owns its DACL and SIDs.
    unsafe {
        let null = std::ptr::null_mut();
        let err = GetSecurityInfo(
            f.as_raw_handle() as _,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null,
            null,
            null as _,
            null as _,
            &mut sd,
        );
        if err != 0 || sd.is_null() {
            bail!("read permissions of {}: {}", path.display(), std::io::Error::from_raw_os_error(err as i32));
        }
        let sd = Descriptor(sd);
        let (mut present, mut dacl, mut defaulted) = (0, std::ptr::null_mut(), 0);
        anyhow::ensure!(
            GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) != 0
                && present != 0
                && !dacl.is_null(),
            "missing permissions on {}",
            path.display()
        );
        let read_execute = GENERIC_READ | GENERIC_EXECUTE | FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
        for index in 0..u32::from((*dacl).AceCount) {
            let mut entry = std::ptr::null_mut();
            anyhow::ensure!(
                GetAce(dacl, index, &mut entry) != 0 && !entry.is_null(),
                "invalid permissions on {}",
                path.display()
            );
            let header = &*entry.cast::<ACE_HEADER>();
            match header.AceType {
                // ACCESS_ALLOWED_ACE_TYPE: extra rights require a trusted trustee.
                0 => {
                    let ace = &*entry.cast::<ACCESS_ALLOWED_ACE>();
                    if ace.Mask & !read_execute != 0 {
                        let owner = sid_string(std::ptr::addr_of!(ace.SidStart).cast_mut().cast())?;
                        let creator = owner == "S-1-3-0" && u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0;
                        anyhow::ensure!(
                            creator || SYSTEM_OWNERS.contains(&owner.as_str()),
                            "non-admin write permissions on {}",
                            path.display()
                        );
                    }
                }
                1 => {} // ACCESS_DENIED_ACE_TYPE only removes access.
                _ => bail!("unsupported permissions on {}", path.display()),
            }
        }
    }
    Ok(f)
}

/// The first free `<dir>.old-<n>`.
fn aside_name(dir: &Path) -> Result<PathBuf> {
    for n in 1..10_000 {
        let mut s = dir.as_os_str().to_owned();
        s.push(format!(".old-{n}"));
        let p = PathBuf::from(s);
        if let Err(e) = std::fs::symlink_metadata(&p)
            && e.kind() == std::io::ErrorKind::NotFound
        {
            return Ok(p);
        }
    }
    bail!("no free name to move {} aside", dir.display())
}

/// Make sure `dir` is a real folder with exactly the owner and DACL of `sddl`, and that its
/// installer files (`entries`) are safe.
///
/// - Missing: created with them → `Ready`.
/// - Already so: kept → `Ready` (or `Repaired` if an installer file had to go).
/// - A real folder owned by one of `trust.dir_owners`: owner and DACL set in place on a handle to
///   the folder itself, installer files checked, every other child left alone → `Repaired`.
/// - Anything else (a junction, a file, a folder of another owner, unreadable): renamed to
///   `<dir>.old-<n>` (a junction itself moves, never its target) and created anew → `MovedAside`.
///   If a path in `keep` (the shared folder) lies inside, nothing moves and this fails instead.
pub fn secure_dir(
    dir: &Path,
    sddl: &str,
    file_sddl: &str,
    trust: &Trust,
    entries: &[&str],
    keep: &[PathBuf],
) -> Result<Secured> {
    let want = canonical(sddl)?;
    if let Err(e) = std::fs::symlink_metadata(dir)
        && e.kind() == std::io::ErrorKind::NotFound
    {
        create(dir, sddl)?;
        return Ok(Secured::Ready);
    }
    // A handle to the folder itself (never a junction's target), for changing it if we may.
    let handle = open_for_repair(dir).ok();
    let read = if handle.is_none() { open_no_follow(dir).ok() } else { None };
    if let Some(f) = handle.as_ref().or(read.as_ref())
        && let Ok(seen) = look(f)
        && seen.real_dir()
    {
        if security_of(f).map(|s| normalize(&s) == want).unwrap_or(false) {
            let (repaired, removed) = check_entries(dir, entries, trust, file_sddl)?;
            return Ok(if repaired || !removed.is_empty() { Secured::Repaired { removed } } else { Secured::Ready });
        }
        if seen.owned_by(&trust.dir_owners) {
            let f = handle.as_ref().with_context(|| format!("open {} to repair its permissions", dir.display()))?;
            set_security(f, &Descriptor::parse(sddl)?)
                .with_context(|| format!("repair the permissions of {}", dir.display()))?;
            if normalize(&security_of(f)?) != want {
                bail!("could not verify the repaired permissions of {}", dir.display());
            }
            let (_, removed) = check_entries(dir, entries, trust, file_sddl)?;
            return Ok(Secured::Repaired { removed });
        }
    }
    drop((handle, read));
    if let Some(k) = keep.iter().find(|k| inside(k, dir)) {
        bail!(
            "공유 폴더 {}가 {} 안에 있는데, 이 폴더는 소유자나 형식이 안전하지 않아 옮겨야 합니다. \
             공유 폴더를 옮기지 않도록 설치를 멈췄습니다. 공유 폴더를 다른 곳으로 옮기거나 \
             {}의 소유자를 Administrators로 바꾼 뒤 다시 시도해 주십시오.",
            k.display(),
            dir.display(),
            dir.display()
        );
    }
    let aside = aside_name(dir)?;
    std::fs::rename(dir, &aside).with_context(|| {
        format!("move {} aside to {} (its permissions are not safe)", dir.display(), aside.display())
    })?;
    create(dir, sddl)?;
    Ok(Secured::MovedAside(aside))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Security::{TOKEN_OWNER, TokenOwner};

    /// The SID that owns what this process creates: the user, or Administrators when the tests
    /// run elevated (as on CI runners). Tests trust (or distrust) exactly that owner.
    fn my_sid() -> String {
        let mut h: HANDLE = std::ptr::null_mut();
        // SAFETY: GetCurrentProcess is a pseudo handle; `h` receives a token handle closed below.
        assert_ne!(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h) }, 0);
        let mut buf = vec![0u64; 32];
        let mut len = 0u32;
        // SAFETY: `buf` is 8-byte aligned and its byte length is passed.
        let ok = unsafe { GetTokenInformation(h, TokenOwner, buf.as_mut_ptr() as _, (buf.len() * 8) as u32, &mut len) };
        let err = std::io::Error::last_os_error();
        // SAFETY: `h` came from OpenProcessToken.
        unsafe { CloseHandle(h) };
        assert_ne!(ok, 0, "read the token owner: {err}");
        // SAFETY: on success `buf` starts with a TOKEN_OWNER whose SID points into `buf`.
        let owner = unsafe { &*(buf.as_ptr() as *const TOKEN_OWNER) };
        sid_string(owner.Owner).unwrap()
    }

    /// The pin on an update's source folder stops it being renamed, and can be taken while
    /// another program has the folder open for writing (it then only stops renames too).
    #[test]
    fn the_update_source_pin_only_blocks_renames() {
        let d = std::env::temp_dir().join(format!("tailpipe-acl-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let src = d.join("release");
        std::fs::create_dir_all(&src).unwrap();
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
        const FILE_ADD_FILE: u32 = 0x2;
        let writer = std::fs::OpenOptions::new()
            .access_mode(FILE_ADD_FILE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&src)
            .unwrap();
        let pin = hold_update_source_dir(&src).unwrap().expect("a real folder");
        drop(writer);
        assert!(std::fs::rename(&src, d.join("moved")).is_err(), "a pinned folder was renamed");
        drop(pin);
        std::fs::rename(&src, d.join("moved")).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The current user's SID, from `whoami`.
    fn whoami_sid() -> String {
        let sys = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
        let whoami = sys.join(r"System32\whoami.exe");
        let out = std::process::Command::new(whoami).args(["/user", "/fo", "csv", "/nh"]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let sid = text.trim().rsplit(',').next().unwrap().trim_matches('"').to_string();
        assert!(sid.starts_with("S-1-"), "{text}");
        sid
    }

    fn test_sddl() -> String {
        format!("O:{}D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)", my_sid())
    }

    fn test_file_sddl() -> String {
        format!("O:{}D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)", my_sid())
    }

    const ENTRIES: [&str; 4] = ["tailpipe.toml", "tailpipe.toml.new", "tailpipe.log", "tailpipe.log.old"];

    fn sec(dir: &Path, trust: &Trust, keep: &[PathBuf]) -> Result<Secured> {
        secure_dir(dir, &test_sddl(), &test_file_sddl(), trust, &ENTRIES, keep)
    }

    /// The real owner set without this process's owner: what the tests create is "someone
    /// else's" (also when elevated, where that owner is Administrators).
    fn untrusting() -> Trust {
        let me = my_sid();
        let others: Vec<String> = SYSTEM_OWNERS.iter().filter(|s| **s != me).map(|s| s.to_string()).collect();
        Trust { dir_owners: others.clone(), entry_owners: others }
    }

    /// The test user stands in for Administrators.
    fn trusting_me() -> Trust {
        Trust { dir_owners: vec![my_sid()], entry_owners: vec![my_sid()] }
    }

    fn moved(s: Secured) -> PathBuf {
        match s {
            Secured::MovedAside(p) => p,
            other => panic!("not moved aside: {other:?}"),
        }
    }

    fn mklink_j(link: &Path, target: &Path) {
        let ok = std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "mklink /J");
    }

    fn root(name: &str) -> PathBuf {
        let r = std::env::temp_dir().join(format!("tailpipe-acl-{name}-{}", std::process::id()));
        cleanup(&r);
        let sid = my_sid();
        create(&r, &format!("O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)")).unwrap();
        r
    }

    /// Tests own their temporary directories, including fixtures whose DACL permits only reads.
    fn cleanup(r: &Path) {
        let Ok(rd) = std::fs::read_dir(r) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let m = std::fs::symlink_metadata(&p).unwrap();
            if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                let _ = std::fs::remove_dir(&p);
            } else if m.is_dir() {
                if std::fs::remove_dir_all(&p).is_err() {
                    // Give the test owner delete-child rights on this fixture without following links.
                    let file = open_secured(&p, WRITE_DAC, FILE_SHARE_READ | FILE_SHARE_WRITE).unwrap();
                    let sid = my_sid();
                    assert_eq!(owner_of(&file).unwrap(), sid);
                    let sd = Descriptor::parse(&format!("D:P(A;;FA;;;{sid})")).unwrap();
                    // SAFETY: the no-follow handle has WRITE_DAC and the descriptor outlives this call.
                    let ok =
                        unsafe { SetKernelObjectSecurity(file.as_raw_handle() as _, DACL_SECURITY_INFORMATION, sd.0) };
                    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
                    drop(file);
                    std::fs::remove_dir_all(&p).unwrap();
                }
            } else {
                let _ = std::fs::remove_file(&p);
            }
        }
        std::fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn the_data_dir_descriptor_parses() {
        let s = canonical(DATA_DIR_SDDL).unwrap();
        assert!(s.starts_with("O:BAD:P"), "{s}");
    }

    #[test]
    fn a_missing_dir_is_created_and_then_kept() {
        let r = root("missing");
        let dir = r.join("Tailpipe");
        assert_eq!(sec(&dir, &untrusting(), &[]).unwrap(), Secured::Ready);
        assert!(dir.is_dir());
        assert_eq!(sec(&dir, &untrusting(), &[]).unwrap(), Secured::Ready, "a folder we made is ours on the next call");
        if !crate::elevate::is_elevated() {
            let e = std::fs::write(dir.join("x.toml"), b"x").unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        }
        cleanup(&r);
    }

    #[test]
    fn an_ordinary_dir_is_moved_aside_with_its_files() {
        let r = root("ordinary");
        let dir = r.join("Tailpipe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("tailpipe.toml"), b"planted").unwrap();
        let aside = moved(sec(&dir, &untrusting(), &[]).unwrap());
        assert_eq!(aside, r.join("Tailpipe.old-1"));
        assert_eq!(std::fs::read(aside.join("tailpipe.toml")).unwrap(), b"planted");
        assert!(dir.is_dir() && !dir.join("tailpipe.toml").exists());
        assert_eq!(sec(&dir, &untrusting(), &[]).unwrap(), Secured::Ready);
        cleanup(&r);
    }

    #[test]
    fn a_junction_is_moved_aside_and_its_target_untouched() {
        let r = root("junction");
        let target = r.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"mine").unwrap();
        let before = sddl_of(&target).unwrap();
        let dir = r.join("Tailpipe");
        mklink_j(&dir, &target);
        let aside = moved(sec(&dir, &untrusting(), &[]).unwrap());
        let m = std::fs::symlink_metadata(&aside).unwrap();
        assert!(m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0, "the junction itself moved");
        assert_eq!(std::fs::read(target.join("keep.txt")).unwrap(), b"mine");
        assert_eq!(sddl_of(&target).unwrap(), before);
        let m = std::fs::symlink_metadata(&dir).unwrap();
        assert!(m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0);
        cleanup(&r);
    }

    #[test]
    fn a_file_in_the_way_is_moved_aside() {
        let r = root("file");
        let dir = r.join("Tailpipe");
        std::fs::write(&dir, b"not a folder").unwrap();
        let aside = moved(sec(&dir, &untrusting(), &[]).unwrap());
        assert_eq!(std::fs::read(&aside).unwrap(), b"not a folder");
        assert!(dir.is_dir());
        cleanup(&r);
    }

    #[test]
    fn auto_inherit_flags_do_not_matter() {
        assert_eq!(normalize("O:BAD:PAI(A;;FA;;;SY)"), "O:BAD:P(A;;FA;;;SY)");
        assert_eq!(normalize("O:BAD:ARAI(A;;FA;;;SY)"), "O:BAD:(A;;FA;;;SY)");
    }

    #[test]
    fn the_process_user_is_known() {
        assert_eq!(process_user_sid().unwrap(), whoami_sid());
    }

    #[test]
    fn a_trusted_folder_with_weak_permissions_is_repaired_in_place() {
        let r = root("repair");
        let dir = r.join("Tailpipe");
        std::fs::create_dir_all(dir.join("Share")).unwrap();
        std::fs::write(dir.join("tailpipe.toml"), b"port = 47812").unwrap();
        std::fs::write(dir.join("tailpipe.log"), b"kept log").unwrap();
        std::fs::write(dir.join("Share").join("doc.txt"), b"mine").unwrap();
        let s = sec(&dir, &trusting_me(), &[dir.join("Share")]).unwrap();
        assert_eq!(s, Secured::Repaired { removed: vec![] });
        assert_eq!(normalize(&sddl_of(&dir).unwrap()), canonical(&test_sddl()).unwrap());
        for name in ["tailpipe.toml", "tailpipe.log"] {
            assert_eq!(normalize(&sddl_of(&dir.join(name)).unwrap()), canonical(&test_file_sddl()).unwrap());
        }
        assert_eq!(std::fs::read(dir.join("tailpipe.toml")).unwrap(), b"port = 47812");
        assert_eq!(std::fs::read(dir.join("Share").join("doc.txt")).unwrap(), b"mine");
        assert!(!r.join("Tailpipe.old-1").exists(), "nothing moved aside");
        assert_eq!(sec(&dir, &trusting_me(), &[]).unwrap(), Secured::Ready);
        cleanup(&r);
    }

    #[test]
    fn an_already_secure_directory_also_repairs_retained_file_permissions() {
        let r = root("repair-entry");
        let dir = r.join("Tailpipe");
        let f = dir.join("tailpipe.toml");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&f, b"port = 47812").unwrap();
        let handle = open_for_repair(&dir).unwrap();
        set_security(&handle, &Descriptor::parse(&test_sddl()).unwrap()).unwrap();
        drop(handle);
        let want = canonical(&test_file_sddl()).unwrap();
        assert_ne!(normalize(&sddl_of(&f).unwrap()), want);
        assert_eq!(sec(&dir, &trusting_me(), &[]).unwrap(), Secured::Repaired { removed: vec![] });
        assert_eq!(normalize(&sddl_of(&f).unwrap()), want);
        assert_eq!(std::fs::read(&f).unwrap(), b"port = 47812");
        assert_eq!(sec(&dir, &trusting_me(), &[]).unwrap(), Secured::Ready);
        cleanup(&r);
    }

    #[test]
    fn a_new_service_config_is_published_with_protected_permissions() {
        let r = root("new-config");
        let sid = my_sid();
        let sddl = format!("O:{sid}D:P(A;;FA;;;SY)(A;;FA;;;{sid})(A;;0x1200a9;;;BU)");
        let config = r.join("tailpipe.toml");
        for contents in [b"new config".as_slice(), b"changed config"] {
            crate::config::write_atomic_with(&config, contents, |p| create_file(p, &sddl)).unwrap();
            assert_eq!(normalize(&sddl_of(&config).unwrap()), canonical(&sddl).unwrap());
            assert_eq!(std::fs::read(&config).unwrap(), contents);
        }
        cleanup(&r);
    }

    #[test]
    fn containment_normalizes_verbatim_paths_and_parent_components() {
        let dir = Path::new(r"C:\ProgramData\Tailpipe");
        assert!(inside(Path::new(r"\\?\C:\ProgramData\Other\..\Tailpipe\Share"), dir));
        assert!(!inside(Path::new(r"C:\ProgramData\Tailpipe\..\TailpipeBackup\Share"), dir));
        assert!(inside(Path::new(r"\\?\UNC\HOST\share\A\..\tailpipe\child"), Path::new(r"\\host\share\Tailpipe"),));
    }

    #[test]
    fn containment_checks_canonical_ancestors_of_a_share() {
        let r = root("keep-alias");
        let dir = r.join("Tailpipe");
        std::fs::create_dir(&dir).unwrap();
        let alias = r.join("Alias");
        mklink_j(&alias, &dir);
        assert!(inside(&alias.join("NotCreatedYet"), &dir));
        cleanup(&r);
    }

    #[test]
    fn unsafe_installer_files_go_and_other_files_stay() {
        let r = root("entries");
        let dir = r.join("Tailpipe");
        std::fs::create_dir_all(dir.join("Photos")).unwrap();
        std::fs::write(dir.join("tailpipe.toml"), b"planted").unwrap();
        std::fs::write(dir.join("other.txt"), b"foreign").unwrap();
        std::fs::write(r.join("outside.txt"), b"x").unwrap();
        std::fs::hard_link(r.join("outside.txt"), dir.join("tailpipe.log")).unwrap();
        let target = r.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"mine").unwrap();
        mklink_j(&dir.join("tailpipe.log.old"), &target);
        // The folder's owner is trusted, but files of the test user are not.
        let trust = Trust { dir_owners: vec![my_sid()], entry_owners: untrusting().entry_owners };
        let Secured::Repaired { mut removed } = sec(&dir, &trust, &[]).unwrap() else { panic!("not repaired") };
        removed.sort();
        assert_eq!(removed, [dir.join("tailpipe.log"), dir.join("tailpipe.log.old"), dir.join("tailpipe.toml")]);
        assert!(!dir.join("tailpipe.toml").exists() && !dir.join("tailpipe.log").exists());
        assert!(std::fs::symlink_metadata(dir.join("tailpipe.log.old")).is_err(), "the junction is gone");
        assert_eq!(std::fs::read(target.join("keep.txt")).unwrap(), b"mine", "not its target");
        assert_eq!(std::fs::read(r.join("outside.txt")).unwrap(), b"x", "nor the hard link's other name");
        assert_eq!(std::fs::read(dir.join("other.txt")).unwrap(), b"foreign", "other files are left alone");
        assert!(dir.join("Photos").is_dir());
        cleanup(&r);
    }

    #[test]
    fn a_folder_holding_the_share_is_refused_not_moved() {
        let r = root("keep");
        let dir = r.join("Tailpipe");
        std::fs::create_dir_all(dir.join("Share")).unwrap();
        let e =
            sec(&dir, &untrusting(), &[PathBuf::from(dir.join("share").to_string_lossy().to_uppercase())]).unwrap_err();
        assert!(format!("{e:#}").contains("공유 폴더"), "{e:#}");
        assert!(dir.join("Share").is_dir() && !r.join("Tailpipe.old-1").exists());
        assert!(moved(sec(&dir, &untrusting(), &[r.join("Elsewhere")]).unwrap()).join("Share").is_dir());
        cleanup(&r);
    }
}
