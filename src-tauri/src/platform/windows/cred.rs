//! One secret in the credential manager: the key of the password file (`store/vault.rs`). It is
//! bound to this user on this PC (`CRED_PERSIST_LOCAL_MACHINE`: it doesn't roam).

use std::io;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
use windows_sys::Win32::Security::Credentials::{
    CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
};

use super::{check, wide};

pub struct CredentialKey {
    /// Shown in the credential manager.
    target: String,
}

impl CredentialKey {
    pub fn new(target: String) -> Self {
        Self { target }
    }

    /// `None` only when Windows says there is no such credential. Any other trouble (no
    /// signed-in session, damaged store) is an error: it must not look like "no key yet".
    pub fn read(&self) -> io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        let mut c: *mut CREDENTIALW = null_mut();
        // SAFETY: the credential is copied, wiped and freed before returning.
        unsafe {
            if let Err(e) = check(CredReadW(wide(&self.target).as_ptr(), CRED_TYPE_GENERIC, 0, &mut c)) {
                return if e.raw_os_error() == Some(ERROR_NOT_FOUND as i32) { Ok(None) } else { Err(e) };
            }
            let (blob, len) = ((*c).CredentialBlob, (*c).CredentialBlobSize as usize);
            let mut out = zeroize::Zeroizing::new(Vec::with_capacity(len));
            if !blob.is_null() {
                let bytes = std::slice::from_raw_parts_mut(blob, len);
                out.extend_from_slice(bytes);
                zeroize::Zeroize::zeroize(bytes);
            }
            CredFree(c.cast());
            Ok(Some(out))
        }
    }

    pub fn write(&self, key: &[u8]) -> io::Result<()> {
        let mut target = wide(&self.target);
        let mut user = wide("DBCubby");
        let mut blob = zeroize::Zeroizing::new(key.to_vec());
        let c = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            UserName: user.as_mut_ptr(),
            CredentialBlob: blob.as_mut_ptr(),
            CredentialBlobSize: blob.len() as u32,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // SAFETY: everything `c` points to lives through the call.
        check(unsafe { CredWriteW(&c, 0) })
    }

    /// Fine when there is none.
    pub fn delete(&self) -> io::Result<()> {
        // SAFETY: a NUL-terminated name.
        match check(unsafe { CredDeleteW(wide(&self.target).as_ptr(), CRED_TYPE_GENERIC, 0) }) {
            Err(e) if e.raw_os_error() == Some(ERROR_NOT_FOUND as i32) => Ok(()),
            r => r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_read_back_and_missing() {
        let k = CredentialKey::new(format!("win_test_{}", uuid::Uuid::new_v4().simple()));
        assert!(k.read().unwrap().is_none());
        k.write(&[9; 32]).unwrap();
        assert_eq!(k.read().unwrap().unwrap().as_slice(), [9; 32]);
        k.delete().unwrap();
        k.delete().unwrap();
        assert!(k.read().unwrap().is_none());
    }
}
