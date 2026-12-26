//! Windows: the saved passwords in an encrypted file. Credential Manager takes 2,560 bytes per
//! entry, too few for the one JSON that holds all of them (`secrets.rs`), so it keeps a random
//! 32-byte master key (this user, this PC) and the JSON is in `secrets.dbcs` in the data
//! directory:
//!
//! ```text
//! "DBCSEC" | version (1) | 0 | key id (8) | nonce (12) | AES-256-GCM(JSON) + tag (16)
//! ```
//!
//! Everything before the ciphertext is authenticated with it. The key id (a hash) tells "another
//! key" from "damaged".
//!
//! The rule that matters: **no state in which passwords may exist is treated as "none yet"**. Only
//! a missing file is. A file without its key, with another key, damaged, or a credential manager
//! that doesn't answer are errors, for reading and for writing, and nothing is written. The one
//! way on from a lost key is [`Vault::start_over`], which the user confirms; it renames the old
//! file and never deletes it.
//!
//! Compiled on Windows, and everywhere for its tests (with a key store in memory).

#![deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used)]

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use aes_gcm::aead::AeadInOut;
use aes_gcm::{Aes256Gcm, KeyInit};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::error::{DbError, ErrorKind};
use crate::platform;

pub const FILE_NAME: &str = "secrets.dbcs";
const MAGIC: &[u8; 6] = b"DBCSEC";
const VERSION: u8 = 1;
const KEY_LEN: usize = 32;
const ID_LEN: usize = 8;
const NONCE_LEN: usize = 12;
const HEADER_LEN: usize = 8 + ID_LEN + NONCE_LEN;
/// Far above what thousands of connections need.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Where the master key is. `Ok(None)` only when there certainly is none.
pub trait KeyStore: Send + Sync {
    fn read(&self) -> io::Result<Option<Zeroizing<Vec<u8>>>>;
    fn write(&self, key: &[u8]) -> io::Result<()>;
}

/// Why the file can't be opened. The first four can end with [`Vault::start_over`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Trouble {
    NoKey,
    OtherKey,
    KeyBad,
    Damaged,
    /// Written by a later version.
    Newer,
    /// Credential Manager didn't answer.
    KeyStore,
    /// The file couldn't be read or written.
    File,
}

impl Trouble {
    pub fn can_start_over(self) -> bool {
        matches!(self, Self::NoKey | Self::OtherKey | Self::KeyBad | Self::Damaged)
    }

    /// A fixed word for 报告问题 (the message can name a path).
    pub fn code(self) -> &'static str {
        match self {
            Self::NoKey => "no key",
            Self::OtherKey => "other key",
            Self::KeyBad => "key damaged",
            Self::Damaged => "file damaged",
            Self::Newer => "written by a later version",
            Self::KeyStore => "Credential Manager didn't answer",
            Self::File => "file couldn't be read",
        }
    }
}

#[derive(Debug)]
pub struct VaultError {
    pub kind: Trouble,
    pub message: String,
}

impl From<VaultError> for DbError {
    fn from(e: VaultError) -> Self {
        DbError::new(ErrorKind::Keychain, e.message)
    }
}

type VaultResult<T> = Result<T, VaultError>;

fn err(kind: Trouble, message: impl Into<String>) -> VaultError {
    VaultError { kind, message: message.into() }
}

fn file_error(e: impl std::fmt::Display) -> VaultError {
    err(Trouble::File, tr!(VAULT_FILE_FAILED, e))
}

struct Key(Zeroizing<[u8; KEY_LEN]>);

impl Key {
    fn from_bytes(b: &[u8]) -> Option<Self> {
        let k: [u8; KEY_LEN] = b.try_into().ok()?;
        // All zero: a damaged entry, never a key we made.
        (k != [0; KEY_LEN]).then(|| Self(Zeroizing::new(k)))
    }

    fn id(&self) -> [u8; ID_LEN] {
        let mut h = Sha256::new();
        h.update(b"dbcubby master key id\0");
        h.update(self.0.as_slice());
        let mut out = [0; ID_LEN];
        out.iter_mut().zip(h.finalize()).for_each(|(o, b)| *o = b);
        out
    }

    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new(&(*self.0).into())
    }
}

fn random<const N: usize>() -> VaultResult<[u8; N]> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).map_err(file_error)?;
    Ok(out)
}

fn seal(key: &Key, plain: &[u8]) -> VaultResult<Vec<u8>> {
    let nonce = random::<NONCE_LEN>()?;
    let mut out = Vec::with_capacity(HEADER_LEN + plain.len() + 16);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&[VERSION, 0]);
    out.extend_from_slice(&key.id());
    out.extend_from_slice(&nonce);
    let mut body = Zeroizing::new(Vec::with_capacity(plain.len() + 16));
    body.extend_from_slice(plain);
    key.cipher().encrypt_in_place(&nonce.into(), &out, &mut *body).map_err(file_error)?;
    out.extend_from_slice(&body);
    Ok(out)
}

/// `key`: what the credential manager has.
fn open(bytes: &[u8], key: Option<&Key>, path: &Path) -> VaultResult<Zeroizing<Vec<u8>>> {
    let damaged = || err(Trouble::Damaged, tr!(VAULT_DAMAGED, path = path.display()));
    let (header, body) = bytes.split_at_checked(HEADER_LEN).ok_or_else(damaged)?;
    let rest = header.strip_prefix(MAGIC).ok_or_else(damaged)?;
    let (&[version, _], rest) = rest.split_first_chunk::<2>().ok_or_else(damaged)?;
    if version > VERSION {
        return Err(err(Trouble::Newer, trs!(VAULT_NEWER)));
    }
    if version != VERSION {
        return Err(damaged());
    }
    let (id, nonce) = rest.split_first_chunk::<ID_LEN>().ok_or_else(damaged)?;
    let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| damaged())?;
    let Some(key) = key else {
        return Err(err(Trouble::NoKey, trs!(VAULT_NO_KEY)));
    };
    if *id != key.id() {
        return Err(err(Trouble::OtherKey, trs!(VAULT_OTHER_KEY)));
    }
    let mut out = Zeroizing::new(body.to_vec());
    key.cipher().decrypt_in_place(&nonce.into(), header, &mut *out).map_err(|_| damaged())?;
    Ok(out)
}

pub struct Vault {
    path: PathBuf,
    keys: Box<dyn KeyStore>,
    /// One change at a time.
    writing: Mutex<()>,
}

impl Vault {
    pub fn new(data_dir: &Path, keys: Box<dyn KeyStore>) -> Self {
        Self { path: data_dir.join(FILE_NAME), keys, writing: Mutex::new(()) }
    }

    fn file(&self) -> VaultResult<Option<Vec<u8>>> {
        match std::fs::metadata(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(file_error(e)),
            Ok(m) if m.len() > MAX_FILE_BYTES => {
                return Err(err(Trouble::Damaged, tr!(VAULT_DAMAGED, path = self.path.display())));
            }
            Ok(_) => {}
        }
        platform::read_file(&self.path).map(Some).map_err(file_error)
    }

    /// The stored key; `Ok(None)`: there certainly is none.
    fn key(&self) -> VaultResult<Option<Key>> {
        match self.keys.read() {
            Ok(None) => Ok(None),
            Ok(Some(k)) => Key::from_bytes(&k).map(Some).ok_or_else(|| err(Trouble::KeyBad, trs!(VAULT_KEY_BAD))),
            Err(e) => Err(err(Trouble::KeyStore, tr!(VAULT_KEY_STORE_FAILED, e))),
        }
    }

    /// The saved data; `None` when nothing was saved yet.
    pub fn read(&self) -> VaultResult<Option<Zeroizing<Vec<u8>>>> {
        let Some(bytes) = self.file()? else { return Ok(None) };
        let key = self.key()?;
        open(&bytes, key.as_ref(), &self.path).map(Some)
    }

    /// Replaces the data. The old file must open first: what can't be read is never replaced.
    pub fn write(&self, plain: &[u8]) -> VaultResult<()> {
        let _one = self.writing.lock().unwrap_or_else(|p| p.into_inner());
        let key = match self.file()? {
            Some(bytes) => {
                let key = self.key()?;
                open(&bytes, key.as_ref(), &self.path)?;
                key.ok_or_else(|| err(Trouble::NoKey, trs!(VAULT_NO_KEY)))?
            }
            // Nothing is encrypted with it, so a key that isn't one may be replaced.
            None => match self.key() {
                Ok(Some(k)) => k,
                Ok(None) | Err(VaultError { kind: Trouble::KeyBad, .. }) => self.new_key()?,
                Err(e) => return Err(e),
            },
        };
        let sealed = seal(&key, plain)?;
        let dir = self.path.parent().unwrap_or(Path::new("."));
        platform::create_private_dir(dir).map_err(file_error)?;
        let tmp = dir.join(format!("{FILE_NAME}.{}.tmp", uuid::Uuid::new_v4().simple()));
        let done = self.replace(&tmp, &sealed, &key, plain);
        if done.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        done
    }

    fn replace(&self, tmp: &Path, sealed: &[u8], key: &Key, plain: &[u8]) -> VaultResult<()> {
        {
            let mut f = platform::create_private(tmp).map_err(file_error)?;
            f.write_all(sealed).map_err(file_error)?;
            f.sync_all().map_err(file_error)?;
        }
        // What the disk has now, with the key the credential manager has now.
        let check = || err(Trouble::File, trs!(VAULT_CHECK_FAILED));
        let back = std::fs::read(tmp).map_err(file_error)?;
        let again = open(&back, Some(key), tmp).map_err(|_| check())?;
        if again.as_slice() != plain {
            return Err(check());
        }
        platform::replace_file(tmp, &self.path).map_err(file_error)
    }

    /// Makes the master key and reads it back: a key that didn't arrive encrypts nothing.
    fn new_key(&self) -> VaultResult<Key> {
        let bytes = Zeroizing::new(random::<KEY_LEN>()?);
        self.keys.write(&bytes[..]).map_err(|e| err(Trouble::KeyStore, tr!(VAULT_KEY_STORE_FAILED, e)))?;
        match self.keys.read() {
            Ok(Some(b)) if b.as_slice() == bytes.as_slice() => {}
            Ok(_) => return Err(err(Trouble::KeyStore, trs!(VAULT_KEY_READ_BACK_DIFFERS))),
            Err(e) => return Err(err(Trouble::KeyStore, tr!(VAULT_KEY_STORE_FAILED, e))),
        }
        Key::from_bytes(&bytes[..]).ok_or_else(|| err(Trouble::KeyBad, trs!(VAULT_KEY_BAD)))
    }

    /// Puts the file that can't be opened aside (renamed, never deleted) and returns where it is
    /// now. Refused when it can be opened, and for trouble that may pass by itself.
    pub fn start_over(&self) -> VaultResult<PathBuf> {
        let _one = self.writing.lock().unwrap_or_else(|p| p.into_inner());
        match self.read() {
            Ok(_) => Err(err(Trouble::File, trs!(VAULT_NOT_LOST))),
            Err(e) if !e.kind.can_start_over() => Err(e),
            Err(_) => {
                let dir = self.path.parent().unwrap_or(Path::new("."));
                let old = dir.join(format!("secrets-old-{}.dbcs", uuid::Uuid::new_v4().simple()));
                std::fs::rename(&self.path, &old).map_err(file_error)?;
                Ok(old)
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// The credential manager, in memory.
    #[derive(Default)]
    struct Fake {
        key: Mutex<Option<Vec<u8>>>,
        broken: std::sync::atomic::AtomicBool,
        /// Says it stored the key, and didn't.
        forgets: std::sync::atomic::AtomicBool,
    }

    impl KeyStore for Arc<Fake> {
        fn read(&self) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
            if self.broken.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(io::Error::other("no logon session"));
            }
            Ok(self.key.lock().unwrap().clone().map(Zeroizing::new))
        }
        fn write(&self, key: &[u8]) -> io::Result<()> {
            if !self.forgets.load(std::sync::atomic::Ordering::SeqCst) {
                *self.key.lock().unwrap() = Some(key.to_vec());
            }
            Ok(())
        }
    }

    struct Setup {
        dir: PathBuf,
        keys: Arc<Fake>,
        vault: Vault,
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn setup() -> Setup {
        let dir = std::env::temp_dir().join(format!("win_vault_{}", uuid::Uuid::new_v4().simple()));
        let keys = Arc::new(Fake::default());
        let vault = Vault::new(&dir, Box::new(keys.clone()));
        Setup { dir, keys, vault }
    }

    impl Setup {
        fn bytes(&self) -> Vec<u8> {
            std::fs::read(self.dir.join(FILE_NAME)).unwrap()
        }
        /// Reading and writing both fail with `kind`, and neither touches file or key.
        fn refuses(&self, kind: Trouble) {
            let (file, key) = (self.bytes(), self.keys.key.lock().unwrap().clone());
            assert_eq!(self.vault.read().unwrap_err().kind, kind);
            assert_eq!(self.vault.write(b"{}").unwrap_err().kind, kind);
            assert_eq!(self.bytes(), file);
            assert_eq!(*self.keys.key.lock().unwrap(), key);
            assert_eq!(std::fs::read_dir(&self.dir).unwrap().count(), 1, "no temporary file is left");
        }
    }

    const DATA: &[u8] = br#"{"c1":"win_s3cret","c1#ssh":"x"}"#;

    #[test]
    fn saved_and_read_back_and_not_readable_in_the_file() {
        let s = setup();
        assert!(s.vault.read().unwrap().is_none());
        assert!(s.keys.key.lock().unwrap().is_none(), "reading makes no key");
        s.vault.write(DATA).unwrap();
        assert_eq!(s.vault.read().unwrap().unwrap().as_slice(), DATA);
        let first = s.bytes();
        assert!(!first.windows(10).any(|w| w == b"win_s3cret"));
        let key = s.keys.key.lock().unwrap().clone().unwrap();
        assert!(!first.windows(8).any(|w| w == &key[..8]));
        s.vault.write(DATA).unwrap();
        assert_ne!(s.bytes(), first, "a new nonce every time");
        assert_eq!(s.keys.key.lock().unwrap().clone().unwrap(), key, "the key stays");
        // A second process.
        let again = Vault::new(&s.dir, Box::new(s.keys.clone()));
        assert_eq!(again.read().unwrap().unwrap().as_slice(), DATA);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(s.dir.join(FILE_NAME)).unwrap().permissions().mode();
            assert_eq!(m & 0o777, 0o600);
        }
    }

    #[test]
    fn a_lost_key_is_never_no_passwords() {
        let s = setup();
        s.vault.write(DATA).unwrap();
        let key = s.keys.key.lock().unwrap().take();
        s.refuses(Trouble::NoKey);
        // The credential comes back (a restored profile): everything is there.
        *s.keys.key.lock().unwrap() = key;
        assert_eq!(s.vault.read().unwrap().unwrap().as_slice(), DATA);
    }

    #[test]
    fn another_key_a_bad_one_and_no_answer() {
        let s = setup();
        s.vault.write(DATA).unwrap();
        let key = s.keys.key.lock().unwrap().clone();
        *s.keys.key.lock().unwrap() = Some(vec![7; 32]);
        s.refuses(Trouble::OtherKey);
        for bad in [vec![], vec![1; 31], vec![0; 32]] {
            *s.keys.key.lock().unwrap() = Some(bad);
            s.refuses(Trouble::KeyBad);
        }
        *s.keys.key.lock().unwrap() = key;
        s.keys.broken.store(true, std::sync::atomic::Ordering::SeqCst);
        s.refuses(Trouble::KeyStore);
        assert_eq!(s.vault.start_over().unwrap_err().kind, Trouble::KeyStore, "may pass by itself");
        s.keys.broken.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(s.vault.start_over().unwrap_err().kind, Trouble::File, "opens: nothing to give up");
        assert_eq!(s.vault.read().unwrap().unwrap().as_slice(), DATA);
    }

    #[test]
    fn every_changed_byte_is_noticed() {
        let s = setup();
        s.vault.write(DATA).unwrap();
        let good = s.bytes();
        let path = s.dir.join(FILE_NAME);
        for i in 0..good.len() {
            let mut b = good.clone();
            b[i] ^= 0x41;
            std::fs::write(&path, &b).unwrap();
            let kind = s.vault.read().unwrap_err().kind;
            let want = match i {
                6 => Trouble::Newer,
                8..16 => Trouble::OtherKey,
                _ => Trouble::Damaged,
            };
            assert_eq!(kind, want, "byte {i}");
        }
        for len in 0..good.len() {
            std::fs::write(&path, &good[..len]).unwrap();
            s.refuses(Trouble::Damaged);
        }
        let mut newer = good.clone();
        newer[6] = VERSION + 1;
        std::fs::write(&path, &newer).unwrap();
        s.refuses(Trouble::Newer);
        assert_eq!(s.vault.start_over().unwrap_err().kind, Trouble::Newer);
    }

    #[test]
    fn a_key_that_did_not_arrive_encrypts_nothing() {
        let s = setup();
        s.keys.forgets.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(s.vault.write(DATA).unwrap_err().kind, Trouble::KeyStore);
        assert!(!s.dir.join(FILE_NAME).exists());
    }

    #[test]
    fn starting_over_keeps_the_old_file() {
        let s = setup();
        s.vault.write(DATA).unwrap();
        let old = s.bytes();
        let key = s.keys.key.lock().unwrap().take().unwrap();
        let aside = s.vault.start_over().unwrap();
        assert_eq!(std::fs::read(&aside).unwrap(), old);
        assert!(s.vault.read().unwrap().is_none());
        s.vault.write(b"{\"new\":\"1\"}").unwrap();
        let new_key = s.keys.key.lock().unwrap().clone().unwrap();
        assert_ne!(new_key, key);
        assert_eq!(s.vault.read().unwrap().unwrap().as_slice(), b"{\"new\":\"1\"}");
        // Twice: the first one put aside is still there.
        *s.keys.key.lock().unwrap() = None;
        let second = s.vault.start_over().unwrap();
        assert_ne!(second, aside);
        assert!(aside.exists() && second.exists());
        // With the old key the old file still opens.
        *s.keys.key.lock().unwrap() = Some(key);
        std::fs::copy(&aside, s.dir.join(FILE_NAME)).unwrap();
        assert_eq!(s.vault.read().unwrap().unwrap().as_slice(), DATA);
    }

    #[test]
    fn a_failed_replacement_leaves_the_old_file() {
        let s = setup();
        s.vault.write(DATA).unwrap();
        // The place of the file is taken by a folder with something in it: the last step fails.
        let path = s.dir.join(FILE_NAME);
        let good = s.bytes();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir_all(path.join("x")).unwrap();
        assert!(s.vault.write(DATA).is_err());
        assert_eq!(std::fs::read_dir(&s.dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::write(&path, good).unwrap();
        assert_eq!(s.vault.read().unwrap().unwrap().as_slice(), DATA);
    }
}
