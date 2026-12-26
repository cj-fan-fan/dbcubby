//! Who may open the app's folders, files and pipe: this user, and the two accounts that can
//! open everything anyway (SYSTEM, the Administrators group), like root on macOS.
//!
//! The owner is always written out: for a program run as administrator, and for the built-in
//! Administrator, Windows would otherwise make the Administrators group the owner of what it
//! creates.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, GetSecurityInfo,
    SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    AclSizeInformation, GetAce, GetAclInformation, GetSecurityDescriptorDacl, GetTokenInformation, SetKernelObjectSecurity, TokenUser,
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, WRITE_DAC, WRITE_OWNER};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use super::super::DirAccess;
use super::{check, check_code, wide, wide_path};

/// SDDL names (SYSTEM, Administrators) and the two placeholders that stand for the owner.
const SYSTEM: &str = "S-1-5-18";
const ADMINISTRATORS: &str = "S-1-5-32-544";
const CREATOR_OWNER: &str = "S-1-3-0";
const OWNER_RIGHTS: &str = "S-1-3-4";

/// `S-1-5-21-…` of the user this process runs as.
fn my_sid() -> io::Result<String> {
    // SAFETY: plain calls; the buffer is as large as the first call said and stays alive while
    // the SID in it is read.
    unsafe {
        let mut token = null_mut();
        check(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token))?;
        let token = OwnedHandle::from_raw_handle(token as RawHandle);
        let mut size = 0u32;
        GetTokenInformation(token.as_raw_handle() as _, TokenUser, null_mut(), 0, &mut size);
        // u64: TOKEN_USER holds a pointer and must be aligned for it.
        let mut buf = vec![0u64; (size as usize).div_ceil(8).max(1)];
        check(GetTokenInformation(token.as_raw_handle() as _, TokenUser, buf.as_mut_ptr().cast(), size, &mut size))?;
        sid_text((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

unsafe fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text: *mut u16 = null_mut();
    check(ConvertSidToStringSidW(sid, &mut text))?;
    let len = (0..).take_while(|i| *text.add(*i) != 0).count();
    let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
    LocalFree(text.cast());
    Ok(s)
}

/// A security descriptor the system allocated.
pub struct Descriptor(PSECURITY_DESCRIPTOR);

// SAFETY: only read after it was made.
unsafe impl Send for Descriptor {}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by the API that filled it in.
        unsafe { LocalFree(self.0.cast()) };
    }
}

impl Descriptor {
    fn from_sddl(sddl: &str) -> io::Result<Self> {
        let mut d: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: a NUL-terminated string in, an allocated descriptor out.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(sddl).as_ptr(), SDDL_REVISION_1, &mut d, null_mut())
        })?;
        Ok(Self(d))
    }

    /// For a file, or a folder whose contents inherit it. Protected: nothing is added from the
    /// folder above.
    pub fn private(folder: bool) -> io::Result<Self> {
        let me = my_sid()?;
        let inherit = if folder { "OICI" } else { "" };
        Self::from_sddl(&format!(
            "O:{me}D:P(A;{inherit};FA;;;{me})(A;{inherit};FA;;;{SYSTEM})(A;{inherit};FA;;;{ADMINISTRATORS})"
        ))
    }

    /// For the agent service's pipe: this user only.
    pub fn pipe() -> io::Result<Self> {
        let me = my_sid()?;
        Self::from_sddl(&format!("O:{me}D:P(A;;GA;;;{me})"))
    }

    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.cast(),
            bInheritHandle: 0,
        }
    }

    fn dacl(&self) -> io::Result<*mut ACL> {
        let (mut present, mut defaulted, mut acl) = (0, 0, null_mut());
        // SAFETY: the result points into `self`.
        check(unsafe { GetSecurityDescriptorDacl(self.0, &mut present, &mut acl, &mut defaulted) })?;
        Ok(acl)
    }
}

/// This user, SYSTEM or the Administrators group.
fn trusted(sid: &str, me: &str) -> bool {
    sid == me || sid == SYSTEM || sid == ADMINISTRATORS
}

/// The folder's owner, and whether its list lets anybody else in.
pub fn dir_access(dir: &std::path::Path) -> io::Result<DirAccess> {
    let me = my_sid()?;
    let (mut owner, mut acl, mut d): (PSID, *mut ACL, PSECURITY_DESCRIPTOR) = (null_mut(), null_mut(), null_mut());
    // SAFETY: `owner` and `acl` point into the descriptor, which lives until the end.
    unsafe {
        check_code(GetNamedSecurityInfoW(
            wide_path(dir).as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut d,
        ))?;
        let _keep = Descriptor(d);
        let mine = !owner.is_null() && trusted(&sid_text(owner)?, &me);
        Ok(DirAccess { mine, private: only_trusted(acl, &me)? })
    }
}

/// No entry of the list gives anything to anybody else. A missing list lets everybody in.
unsafe fn only_trusted(acl: *const ACL, me: &str) -> io::Result<bool> {
    const ALLOWED: u8 = 0;
    const DENIED: u8 = 1;
    if acl.is_null() {
        return Ok(false);
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    check(GetAclInformation(acl, (&raw mut info).cast(), size_of::<ACL_SIZE_INFORMATION>() as u32, AclSizeInformation))?;
    for i in 0..info.AceCount {
        let mut ace = null_mut();
        check(GetAce(acl, i, &mut ace))?;
        match (*ace.cast::<ACE_HEADER>()).AceType {
            DENIED => {}
            ALLOWED => {
                let sid: PSID = (&raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast();
                let sid = sid_text(sid)?;
                if !trusted(&sid, me) && sid != CREATOR_OWNER && sid != OWNER_RIGHTS {
                    return Ok(false);
                }
            }
            // Conditional or object entries: not what the app or Windows puts on such a folder.
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Replaces the folder's list; what is inside follows.
pub fn make_dir_private(dir: &std::path::Path) -> io::Result<()> {
    let d = Descriptor::private(true)?;
    // SAFETY: the list points into `d`.
    check_code(unsafe {
        SetNamedSecurityInfoW(
            wide_path(dir).as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            d.dacl()?,
            null(),
        )
    })
}

/// The same for one file or folder, and its owner; a link itself. What is inside isn't changed.
pub fn close(path: &std::path::Path, folder: bool) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let d = Descriptor::private(folder)?;
    let set = |right: u32, what: u32| {
        let f = std::fs::OpenOptions::new().access_mode(right).custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
        // SAFETY: an open handle and a descriptor that lives through the call.
        check(unsafe { SetKernelObjectSecurity(f.as_raw_handle() as _, what, d.0) })
    };
    set(WRITE_DAC, DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION)?;
    if !dir_access(path)?.mine {
        set(WRITE_OWNER, OWNER_SECURITY_INFORMATION)?;
    }
    Ok(())
}

/// Who made the pipe at the other end of `h`: this user's program (or, with `system`, also a
/// service like Windows' ssh-agent), not another user's that took the name first.
pub fn pipe_is_trusted(h: &impl AsRawHandle, system: bool) -> bool {
    let Ok(me) = my_sid() else { return false };
    let (mut owner, mut d): (PSID, PSECURITY_DESCRIPTOR) = (null_mut(), null_mut());
    // SAFETY: an open handle; `owner` points into the descriptor.
    unsafe {
        let r = GetSecurityInfo(
            h.as_raw_handle() as _,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut d,
        );
        if r != 0 {
            return false;
        }
        let _keep = Descriptor(d);
        !owner.is_null() && sid_text(owner).is_ok_and(|o| if system { trusted(&o, &me) } else { o == me })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_folder_is_mine_and_private_and_its_contents_too() {
        let d = std::env::temp_dir().join(format!("win_acl_{}", uuid::Uuid::new_v4().simple()));
        super::super::create_private_dir(&d).unwrap();
        assert_eq!(dir_access(&d).unwrap(), DirAccess { mine: true, private: true });
        let inner = d.join("inner");
        std::fs::create_dir(&inner).unwrap();
        assert_eq!(dir_access(&inner).unwrap(), DirAccess { mine: true, private: true });
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_others_may_enter_is_noticed_and_closed() {
        let d = std::env::temp_dir().join(format!("win_acl_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&d).unwrap();
        // S-1-5-32-545: the Users group.
        let ok = std::process::Command::new("icacls").arg(&d).args(["/grant", "*S-1-5-32-545:(OI)(CI)R"]).status().unwrap().success();
        assert!(ok);
        assert!(!dir_access(&d).unwrap().private);
        make_dir_private(&d).unwrap();
        assert_eq!(dir_access(&d).unwrap(), DirAccess { mine: true, private: true });
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn closing_one_file_or_folder_leaves_what_is_inside_and_behind_a_link() {
        let d = std::env::temp_dir().join(format!("win_acl_{}", uuid::Uuid::new_v4().simple()));
        let (inner, file, link) = (d.join("inner"), d.join("inner").join("f"), d.join("link"));
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(&file, "x").unwrap();
        for p in [&d, &inner, &file] {
            assert!(std::process::Command::new("icacls").arg(p).args(["/grant", "*S-1-5-32-545:M"]).status().unwrap().success());
        }
        assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&inner).status().unwrap().success());
        let private = |p: &std::path::Path| dir_access(p).unwrap() == DirAccess { mine: true, private: true };
        close(&d, true).unwrap();
        close(&link, true).unwrap();
        assert!(private(&d) && !private(&inner) && !private(&file));
        close(&inner, true).unwrap();
        assert!(private(&inner) && !private(&file));
        close(&file, false).unwrap();
        assert!(private(&file));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn my_sid_is_a_user() {
        assert!(my_sid().unwrap().starts_with("S-1-5-21-"));
    }
}
