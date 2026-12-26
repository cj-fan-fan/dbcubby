//! Processes: the lock that says the app runs, starting the app without showing it.

use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use windows_sys::Win32::Foundation::{SetHandleInformation, ERROR_LOCK_VIOLATION, HANDLE_FLAG_INHERIT};
use windows_sys::Win32::Storage::FileSystem::{LockFileEx, UnlockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY};
use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
use windows_sys::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS};
use windows_sys::Win32::System::IO::OVERLAPPED;

use super::check;

/// A program can't find its folders, its network or its temporary files without these;
/// `claude` also looks for Git Bash.
pub const CHILD_ENV: &[&str] = &[
    "SystemRoot", "SystemDrive", "windir", "ComSpec", "PATHEXT", "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "USERNAME", "APPDATA",
    "LOCALAPPDATA", "ProgramData", "ProgramFiles", "ProgramFiles(x86)", "TEMP", "TMP", "CLAUDE_CODE_GIT_BASH_PATH",
];

fn lock(f: &File, flags: u32) -> std::io::Result<()> {
    let mut at = OVERLAPPED::default();
    // SAFETY: an open handle; without waiting, `at` isn't used after the call.
    check(unsafe { LockFileEx(f.as_raw_handle() as _, flags | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &mut at) })
}

pub fn try_lock(f: &File) -> bool {
    lock(f, LOCKFILE_EXCLUSIVE_LOCK).is_ok()
}

/// Only "somebody has it" counts: a drive without locks must not keep the app from opening.
pub fn is_locked(path: &Path) -> bool {
    let Ok(f) = std::fs::OpenOptions::new().read(true).open(path) else {
        return false;
    };
    match lock(&f, 0) {
        Ok(()) => {
            unlock(&f);
            false
        }
        Err(e) => e.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32),
    }
}

/// Closing the file would unlock too, but not at a certain time.
pub fn unlock(f: &File) {
    let mut at = OVERLAPPED::default();
    // SAFETY: as in `lock`.
    unsafe { UnlockFileEx(f.as_raw_handle() as _, 0, 1, 0, &mut at) };
}

/// Keeps this process's stdin, stdout and stderr out of the programs it starts: the app would
/// otherwise hold the AI tool's pipes open, which then waits for `--mcp` forever.
fn keep_std_handles() {
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: plain calls; a missing handle is only refused.
        unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
    }
}

pub fn start_in_background(exe: &Path, flag: &str) -> bool {
    keep_std_handles();
    // Not the AI tool's current folder: Windows keeps a running program's from being renamed or
    // deleted, and this is often the user's project.
    let dir = exe.parent().unwrap_or(Path::new(r"C:\"));
    let start = |job: u32| {
        Command::new(exe)
            .arg(flag)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | job)
            .spawn()
            .is_ok()
    };
    // Out of the AI tool's job, so that the app doesn't end with it; some jobs don't allow that.
    start(CREATE_BREAKAWAY_FROM_JOB) || start(0)
}

/// Creation time (100 ns from 1601). `None` for one that has ended, also while somebody still
/// holds on to it.
pub fn process_started(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE};
    let [mut made, mut a, mut b, mut c] = [FILETIME::default(); 4];
    // SAFETY: a handle of our own, closed again; the times are written into local variables.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return None;
        }
        let runs = WaitForSingleObject(h, 0) == WAIT_TIMEOUT && check(GetProcessTimes(h, &mut made, &mut a, &mut b, &mut c)).is_ok();
        CloseHandle(h);
        runs.then(|| (u64::from(made.dwHighDateTime) << 32) | u64::from(made.dwLowDateTime))
    }
}

pub fn installed_folder(product: &str) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let key = super::wide(format!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{product}"));
    let name = super::wide("InstallLocation");
    let mut buf = vec![0u16; 32 * 1024];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: NUL-terminated names, a buffer and its size in bytes; the text comes back
    // NUL-terminated within it.
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len) };
    if r != 0 {
        return None;
    }
    use std::os::windows::ffi::OsStringExt;
    let text = buf.split(|c| *c == 0).next().unwrap_or_default();
    // Written with quotes around it.
    let text = text.strip_prefix(&[34u16]).unwrap_or(text);
    let text = text.strip_suffix(&[34u16]).unwrap_or(text);
    (!text.is_empty()).then(|| std::ffi::OsString::from_wide(text).into())
}

pub fn version_text(program: &Path, key: &str) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
    let path = super::wide_path(program);
    // SAFETY: NUL-terminated names; the buffer has the size the system asked for, and what
    // VerQueryValueW points to lies in it (its length counts characters).
    unsafe {
        let len = GetFileVersionInfoSizeW(path.as_ptr(), std::ptr::null_mut());
        if len == 0 {
            return None;
        }
        // Words, for the alignment the structures in it want.
        let mut info = vec![0u32; (len as usize).div_ceil(4)];
        check(GetFileVersionInfoW(path.as_ptr(), 0, len, info.as_mut_ptr().cast())).ok()?;
        let find = |name: &str, bytes: bool| {
            let mut at = std::ptr::null_mut();
            let mut n = 0u32;
            let found = VerQueryValueW(info.as_ptr().cast(), super::wide(name).as_ptr(), &mut at, &mut n) != 0 && !at.is_null();
            found.then(|| (at.cast::<u16>().cast_const(), if bytes { n as usize / 2 } else { n as usize }))
        };
        // The first language it has.
        let (at, n) = find(r"\VarFileInfo\Translation", true)?;
        let [lang, page] = std::slice::from_raw_parts(at, n).first_chunk::<2>()?;
        let (at, n) = find(&format!(r"\StringFileInfo\{lang:04x}{page:04x}\{key}"), false)?;
        let text = std::slice::from_raw_parts(at, n);
        Some(String::from_utf16_lossy(text.split(|c| *c == 0).next().unwrap_or_default()))
    }
}

/// Our installer leaves its uninstaller next to the program; a copy run from a download or
/// temporary folder has none.
pub fn installed_at(exe: &Path, _: &Path) -> bool {
    exe.parent().is_some_and(|d| d.join("uninstall.exe").is_file())
}

/// The C library isn't asked for the time zone here.
pub fn refresh_time_zone() {}

pub fn utc_offset(utc: i64) -> i64 {
    local_offset(utc).unwrap_or(0)
}

/// With the rules of that year, like the C library elsewhere.
fn local_offset(utc: i64) -> Option<i64> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx};
    // FILETIME counts 100 ns from 1601.
    let ticks = u64::try_from(utc.checked_add(11_644_473_600)?.checked_mul(10_000_000)?).ok()?;
    let from = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut u, mut l, mut to) = (SYSTEMTIME::default(), SYSTEMTIME::default(), FILETIME::default());
    // SAFETY: plain conversions between local variables; null: the current time zone.
    unsafe {
        check(FileTimeToSystemTime(&from, &mut u)).ok()?;
        check(SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &u, &mut l)).ok()?;
        check(SystemTimeToFileTime(&l, &mut to)).ok()?;
    }
    let local = (u64::from(to.dwHighDateTime) << 32) | u64::from(to.dwLowDateTime);
    // SYSTEMTIME has no finer part than milliseconds; `ticks` is whole seconds.
    Some((local as i64 - ticks as i64) / 10_000_000)
}

pub fn no_window(cmd: &mut Command) -> &mut Command {
    cmd.creation_flags(CREATE_NO_WINDOW)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_is_seen_and_released() {
        let p = std::env::temp_dir().join(format!("win_lock_{}", uuid::Uuid::new_v4().simple()));
        let f = File::create(&p).unwrap();
        assert!(!is_locked(&p));
        assert!(try_lock(&f));
        assert!(is_locked(&p));
        drop(f);
        assert!(!is_locked(&p));
        let _ = std::fs::remove_file(&p);
    }
}

