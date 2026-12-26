//! A file that can't be deleted for a while: open in a program that doesn't share it (Windows),
//! marked as locked (macOS, where an open file can be deleted).

use std::path::Path;

#[cfg(windows)]
pub struct Held(#[allow(dead_code)] std::fs::File);

#[cfg(windows)]
pub fn hold(file: &Path) -> Held {
    use std::os::windows::fs::OpenOptionsExt;
    const READ_AND_WRITE: u32 = 1 | 2;
    Held(std::fs::OpenOptions::new().read(true).share_mode(READ_AND_WRITE).open(file).unwrap())
}

#[cfg(target_os = "macos")]
pub struct Held(std::ffi::CString);

#[cfg(target_os = "macos")]
fn flags(path: &std::ffi::CStr, flags: libc::c_uint) -> bool {
    // SAFETY: a NUL-terminated path that lives through the call.
    unsafe { libc::chflags(path.as_ptr(), flags) == 0 }
}

#[cfg(target_os = "macos")]
pub fn hold(file: &Path) -> Held {
    let path = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
    assert!(flags(&path, libc::UF_IMMUTABLE), "{file:?}");
    Held(path)
}

#[cfg(target_os = "macos")]
impl Drop for Held {
    fn drop(&mut self) {
        flags(&self.0, 0);
    }
}
