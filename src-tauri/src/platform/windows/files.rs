//! Files. Windows refuses to replace, delete or read a file while another program has it open
//! without sharing it (virus scanners, backup and sync programs do, for moments): what matters
//! is tried again for a while, and never half done.

use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, CREATE_NEW, FILE_ADD_FILE, FILE_ATTRIBUTE_NORMAL,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use super::super::{paths, DirAccess};
use super::acl::{self, Descriptor};
use super::{check, wide, wide_path};

/// ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL.
pub const DISK_FULL_CODES: &[i32] = &[39, 112];

/// Sharing violation, lock violation, delete pending, mapped into memory.
pub const IN_USE_CODES: &[i32] = &[32, 33, 303, 1224];

pub fn home() -> PathBuf {
    std::env::home_dir().filter(|h| !h.as_os_str().is_empty()).unwrap_or_else(|| PathBuf::from(r"C:\"))
}

pub fn app_support() -> PathBuf {
    known("LOCALAPPDATA", r"AppData\Local")
}

/// Nothing of the app's is there; the uninstaller looks (`uninstall.rs`).
pub fn roaming_app_support() -> PathBuf {
    known("APPDATA", r"AppData\Roaming")
}

pub fn system_ssh() -> PathBuf {
    std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from).join("ssh")
}

/// `%APPDATA%` and `%LOCALAPPDATA%` are set for every program of a signed-in user.
fn known(var: &str, below_home: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(below_home))
}

/// Maybe in use, so worth another try: also access denied, which is what a file being deleted
/// answers.
fn is_busy(e: &io::Error) -> bool {
    e.raw_os_error().is_some_and(|c| c == 5 || IN_USE_CODES.contains(&c))
}

/// Tries again for about a second and a half while the file is in use.
fn patient<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for wait in [10, 20, 40, 80, 150, 250, 400, 600] {
        match f() {
            Err(e) if is_busy(&e) => std::thread::sleep(Duration::from_millis(wait)),
            r => return r,
        }
    }
    f()
}

pub fn remove_file(path: &Path) -> io::Result<()> {
    patient(|| std::fs::remove_file(path))
}

/// Files that were there and couldn't be read: their stores may hold less than the file does.
static UNREAD: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

fn unread() -> MutexGuard<'static, Option<HashSet<PathBuf>>> {
    UNREAD.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    let r = patient(|| std::fs::read(path));
    let mut list = unread();
    match &r {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            list.get_or_insert_default().insert(path.to_owned());
        }
        _ => {
            if let Some(l) = list.as_mut() {
                l.remove(path);
            }
        }
    }
    r
}

/// `std::fs::rename`: MoveFileEx semantics, the file that ends up at `dst` is `tmp` with its
/// own access list, not the one the old `dst` had (ReplaceFile would keep that one). So a
/// private export stays private over an old file others could read.
pub fn replace_file(tmp: &Path, dst: &Path) -> io::Result<()> {
    if unread().as_ref().is_some_and(|l| l.contains(dst)) && dst.exists() {
        return Err(io::Error::other(trs!(PLATFORM_FILE_WAS_UNREADABLE)));
    }
    if tmp.is_file() {
        // A handle that may write: FlushFileBuffers refuses others.
        patient(|| std::fs::OpenOptions::new().write(true).open(tmp))?.sync_all()?;
    }
    let r = patient(|| std::fs::rename(tmp, dst));
    if r.is_err() {
        // A damaged file that was to be put aside and is still in its place (for a temporary
        // file this means nothing).
        unread().get_or_insert_default().insert(tmp.to_owned());
    }
    r.map_err(|e| {
        if is_busy(&e) && dst.exists() {
            let file = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            return io::Error::new(e.kind(), format!("{} ({e})", tr!(PLATFORM_FILE_IN_USE, file)));
        }
        e
    })
}

/// A network drive or share: the server decides who may read, and this PC's user ids mean
/// nothing there.
pub fn is_remote(path: &Path) -> bool {
    const DRIVE_REMOTE: u32 = 4;
    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    match paths::volume_root(&full.to_string_lossy()) {
        Some(root) if root.starts_with(r"\\") => true,
        // SAFETY: a NUL-terminated root like `C:\`.
        Some(root) => unsafe { GetDriveTypeW(wide(root).as_ptr()) == DRIVE_REMOTE },
        None => false,
    }
}

/// The list is given when the file is made, so it is never readable by others, not even empty.
/// A volume without access lists (FAT) ignores it.
pub fn create_private(path: &Path) -> io::Result<File> {
    let private = if is_remote(path) { None } else { Some(Descriptor::private(false)?) };
    let attributes = private.as_ref().map(Descriptor::attributes);
    // SAFETY: the path and the attributes live through the call; the handle is owned after it.
    unsafe {
        let h = CreateFileW(
            wide_path(path).as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            attributes.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_handle(h as RawHandle))
    }
}

/// In the data directory: the folder's list applies.
pub fn rewrite_private(path: &Path) -> io::Result<File> {
    patient(|| File::create(path))
}

/// Files of the data directory have its list from the start.
pub fn keep_private(_: &Path) {}

pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let d = Descriptor::private(true)?;
    // SAFETY: the path and the attributes live through the call.
    match check(unsafe { CreateDirectoryW(wide_path(dir).as_ptr(), &d.attributes()) }) {
        Err(e) if e.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) && dir.is_dir() => Ok(()),
        r => r,
    }
}

pub fn dir_access(dir: &Path) -> io::Result<DirAccess> {
    acl::dir_access(dir)
}

pub fn make_dir_private(dir: &Path) -> io::Result<()> {
    acl::make_dir_private(dir)
}

/// A file somebody else put there belongs to them, and only its owner may give it another list:
/// then a copy of our own takes its place.
pub fn close_to_others(path: &Path, folder: bool) -> io::Result<()> {
    match patient(|| acl::close(path, folder)) {
        Err(e) if !folder && e.kind() == io::ErrorKind::PermissionDenied => own_copy(path),
        r => r,
    }
}

fn own_copy(path: &Path) -> io::Result<()> {
    let name = format!("{}.{}.tmp", path.file_name().unwrap_or_default().to_string_lossy(), uuid::Uuid::new_v4().simple());
    let tmp = path.with_file_name(name);
    let copy = || {
        let mut from = patient(|| File::open(path))?;
        let mut to = create_private(&tmp)?;
        io::copy(&mut from, &mut to)?;
        to.sync_all()?;
        drop((from, to));
        patient(|| std::fs::rename(&tmp, path))
    };
    copy().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// NTFS keeps its own journal of names; folders can't be flushed.
pub fn sync_dir(_: &Path) {}

/// Volume serial number and file index. Asks for no access, so a file in use answers too.
pub fn file_id(path: &Path) -> io::Result<(u64, u64)> {
    let f = std::fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)?;
    // SAFETY: plain numbers; the call writes into `i` only and the handle is open.
    let mut i: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    check(unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut i) })?;
    Ok((i.dwVolumeSerialNumber.into(), u64::from(i.nFileIndexHigh) << 32 | u64::from(i.nFileIndexLow)))
}

pub fn free_space(dir: &Path) -> Option<u64> {
    let mut free = 0u64;
    // SAFETY: writes into `free` only.
    check(unsafe { GetDiskFreeSpaceExW(wide_path(dir).as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) })
        .ok()
        .map(|()| free)
}

pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    Ok(paths::strip_verbatim(&std::fs::canonicalize(path)?.to_string_lossy()).into())
}

/// The 260 characters Windows allows have to fit the files SQLite puts beside the database as
/// well: the longest name is 12 longer (`-mj` and 9 more), and one character is the end mark.
pub fn sqlite_long_path(path: &Path) -> Option<(PathBuf, &'static str)> {
    const LONGEST: usize = 260 - 1 - 12;
    let full = std::path::absolute(path).ok()?;
    let full = full.to_str()?;
    (full.encode_utf16().count() > LONGEST).then(|| (paths::add_verbatim(full).into(), "win32-longpath"))
}

pub fn is_executable(path: &Path) -> bool {
    path.is_file() && path.extension().is_some_and(|e| ["exe", "cmd", "bat"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// Asks for the right to add a file, without adding one.
pub fn folder_writable(path: &Path) -> bool {
    path.canonicalize().ok().and_then(|p| p.parent().map(Path::to_path_buf)).is_some_and(|dir| {
        std::fs::OpenOptions::new().access_mode(FILE_ADD_FILE).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("win_files_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Opens without sharing, like a program that locks the file.
    fn hold(p: &Path) -> File {
        std::fs::OpenOptions::new().read(true).share_mode(0).open(p).unwrap()
    }

    #[test]
    fn replacing_waits_for_whoever_has_the_file_open() {
        let d = tmp();
        let (a, b) = (d.join("a.tmp"), d.join("b.json"));
        std::fs::write(&a, "new").unwrap();
        std::fs::write(&b, "old").unwrap();
        let held = hold(&b);
        #[allow(clippy::disallowed_methods)]
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        replace_file(&a, &b).unwrap();
        t.join().unwrap();
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "new");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_held_for_good_stays_as_it_was() {
        let d = tmp();
        let (a, b) = (d.join("a.tmp"), d.join("b.json"));
        std::fs::write(&a, "new").unwrap();
        std::fs::write(&b, "old").unwrap();
        let held = hold(&b);
        assert!(replace_file(&a, &b).is_err());
        drop(held);
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "old");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_that_couldnt_be_read_is_not_written_over() {
        let d = tmp();
        let (a, b) = (d.join("a.tmp"), d.join("b.json"));
        std::fs::write(&a, "new").unwrap();
        std::fs::write(&b, "old").unwrap();
        let held = hold(&b);
        assert!(read_file(&b).is_err());
        drop(held);
        assert!(replace_file(&a, &b).is_err());
        assert_eq!(read_file(&b).unwrap(), b"old");
        replace_file(&a, &b).unwrap();
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "new");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `dir_access` reads any file's list too.
    #[test]
    fn a_private_file_stays_private_over_one_others_could_read() {
        let d = tmp();
        let (a, b) = (d.join("a.part"), d.join("out.dbconn"));
        std::fs::write(&b, "old").unwrap();
        let ok = std::process::Command::new("icacls").arg(&b).args(["/grant", "*S-1-5-32-545:R"]).status().unwrap().success();
        assert!(ok && !dir_access(&b).unwrap().private);
        create_private(&a).unwrap().write_all(b"new").unwrap();
        assert!(dir_access(&a).unwrap().private);
        replace_file(&a, &b).unwrap();
        assert_eq!(dir_access(&b).unwrap(), DirAccess { mine: true, private: true });
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "new");
        assert!(create_private(&b).is_err(), "never an existing file");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn canonical_paths_have_no_prefix() {
        let d = tmp();
        assert!(!canonicalize(&d).unwrap().to_string_lossy().starts_with(r"\\?\"));
        assert!(free_space(&d).unwrap() > 0);
        assert!(folder_writable(&d.join("x")) || !d.join("x").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
