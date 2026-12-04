//! Running this program again with administrator rights (one UAC prompt) and waiting for it.

use anyhow::{Result, bail};
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, HANDLE};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

/// True when this process already runs elevated.
pub fn is_elevated() -> bool {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: plain Win32 calls on this process's own token; `elev` is a correctly sized
    // TOKEN_ELEVATION and the token handle is closed before returning.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elev as *mut TOKEN_ELEVATION as *mut _,
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        ok != 0 && elev.TokenIsElevated != 0
    }
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Run `exe args` elevated (UAC), hidden, wait for it and return its exit code.
/// A declined UAC prompt is an error with the text "UAC was declined".
pub fn run_as_admin(exe: &Path, args: &[OsString]) -> Result<u32> {
    let verb = wide(OsStr::new("runas"));
    let file = wide(exe.as_os_str());
    let params = wide(OsStr::new(&quote_args(args)));
    let directory = exe.parent().filter(|p| p.is_absolute()).map(|p| wide(p.as_os_str()));
    // SAFETY: every pointer in `info` points at a NUL-terminated buffer that outlives the call;
    // the process handle returned through SEE_MASK_NOCLOSEPROCESS is closed below.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.lpDirectory = directory.as_ref().map_or(std::ptr::null(), |p| p.as_ptr());
        info.nShow = SW_HIDE;
        if ShellExecuteExW(&mut info) == 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_CANCELLED as i32) {
                bail!("UAC was declined");
            }
            bail!("could not start {} as administrator: {e}", exe.display());
        }
        if info.hProcess.is_null() {
            bail!("could not start {} as administrator: no process handle", exe.display());
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 0u32;
        let ok = GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        if ok == 0 {
            bail!("could not read the exit code of the elevated process: {}", std::io::Error::last_os_error());
        }
        Ok(code)
    }
}

/// One command line from `args`, quoted so that the C runtime's argv parser gives them back.
pub fn quote_args(args: &[OsString]) -> String {
    args.iter().map(|a| quote(&a.to_string_lossy())).collect::<Vec<_>>().join(" ")
}

fn quote(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return a.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in a.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(v: &[&str]) -> String {
        quote_args(&v.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn quotes_like_windows() {
        assert_eq!(q(&["admin", "install", "--plan", r"C:\x y\p.json"]), r#"admin install --plan "C:\x y\p.json""#);
        assert_eq!(q(&[r"C:\a b\"]), r#""C:\a b\\""#);
        assert_eq!(q(&[r#"say "hi""#]), r#""say \"hi\"""#);
        assert_eq!(q(&[r#"a\"b"#]), r#""a\\\"b""#);
        assert_eq!(q(&[""]), r#""""#);
        assert_eq!(q(&[r"C:\no\spaces\"]), r"C:\no\spaces\");
    }
}
