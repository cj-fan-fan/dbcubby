//! The machine key and chunked authenticated encryption of backup files.
//!
//! - One random 32-byte key per machine, in the existing merged keychain item under the
//!   slot [`KEY_SLOT`] (development builds: the 0600 password file). Created the first time a
//!   backup is written: stored, read back from the backend (not the cache), compared, and only
//!   then used — a backup is never written with a key that was not saved.
//! - Each file has its own random data key, wrapped with the machine key (AES-256-GCM) in the
//!   clear header, next to a fingerprint of the machine key (to tell "another key" apart from
//!   "damaged").
//! - The content is cut into chunks of [`CHUNK`] bytes, each sealed with AES-256-GCM. The
//!   nonce is the file's random 7-byte prefix, the chunk number (4 bytes, big endian) and a
//!   last-chunk flag (the STREAM construction): a changed byte, a missing tail, reordered
//!   chunks or chunks from another file all fail authentication. The header is the AAD of
//!   every chunk.
//!
//! Nothing here panics on bad input: every length is checked, every failure is a `DbError`.

use std::io::{self, Read, Write};
use std::sync::Mutex;

use aes_gcm::aead::AeadInOut;
use aes_gcm::{Aes256Gcm, KeyInit};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::error::{DbError, DbResult, ErrorKind};
use crate::store::secrets::Secrets;

/// Slot of the machine key in the merged keychain item. Starts with `#`, so no connection id
/// matches it (`Secrets::keys_of`, connection deletion, `.dbconn` exports never touch it).
pub const KEY_SLOT: &str = "#backup-key";

/// Plaintext bytes per chunk.
pub const CHUNK: usize = 64 * 1024;
const TAG: usize = 16;
const KEY_LEN: usize = 32;
/// Magic (8) + version (2) + key id (8) + nonce prefix (7) + wrap nonce (12) + wrapped key (48).
pub const HEADER_LEN: usize = 8 + 2 + 8 + 7 + 12 + KEY_LEN + TAG;
/// Current version of the container.
pub const VERSION: u16 = 1;

/// What a file is (the magic): a backup, a catalog, a drift baseline / log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Backup,
    Catalog,
    State,
}

impl FileKind {
    fn magic(self) -> &'static [u8; 8] {
        match self {
            FileKind::Backup => b"DBCBAK\0\x01",
            FileKind::Catalog => b"DBCCAT\0\x01",
            FileKind::State => b"DBCSTA\0\x01",
        }
    }
}

/// The machine key, kept in memory once read.
pub struct Key(Zeroizing<[u8; KEY_LEN]>);

impl Key {
    /// A one-way fingerprint of the key (not the key; 128 bits of a domain-separated
    /// SHA-256): tells whether the key in the keychain is the one the backups were made with.
    pub fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        h.update(b"db-client backup key fingerprint v1\0");
        h.update(*self.0);
        h.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect()
    }

    pub fn from_bytes(b: [u8; KEY_LEN]) -> Self {
        Key(Zeroizing::new(b))
    }

    /// First 8 bytes of SHA-256 over a label and the key: tells keys apart, reveals nothing.
    pub fn id(&self) -> [u8; 8] {
        let mut h = Sha256::new();
        h.update(b"db-client backup key id v1");
        h.update(&self.0[..]);
        let d = h.finalize();
        let mut out = [0u8; 8];
        for (o, b) in out.iter_mut().zip(d.iter()) {
            *o = *b;
        }
        out
    }

    fn cipher(&self) -> DbResult<Aes256Gcm> {
        Aes256Gcm::new_from_slice(&self.0[..]).map_err(|_| internal("key length"))
    }

    fn hex(&self) -> Zeroizing<String> {
        let mut s = Zeroizing::new(String::with_capacity(KEY_LEN * 2));
        for b in self.0.iter() {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    fn parse_hex(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.len() != KEY_LEN * 2 || !s.is_ascii() {
            return None;
        }
        let mut out = [0u8; KEY_LEN];
        for (i, o) in out.iter_mut().enumerate() {
            let pair = s.get(i * 2..i * 2 + 2)?;
            *o = u8::from_str_radix(pair, 16).ok()?;
        }
        Some(Key::from_bytes(out))
    }
}

fn internal(what: &str) -> DbError {
    DbError::internal(format!("backup crypto: {what}"))
}

fn random<const N: usize>() -> DbResult<[u8; N]> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out)
        .map_err(|e| DbError::internal(tr!(STORE_COULDNT_GET_RANDOM_BYTES_E, e)))?;
    Ok(out)
}

/// Gets the machine key from the keychain (or the development password file), creating it the
/// first time when `create` is set.
pub struct Keyring {
    secrets: Secrets,
    cache: Mutex<Option<[u8; KEY_LEN]>>,
}

impl Drop for Keyring {
    fn drop(&mut self) {
        if let Ok(mut c) = self.cache.lock() {
            if let Some(k) = c.as_mut() {
                zeroize::Zeroize::zeroize(k);
            }
        }
    }
}

impl Keyring {
    pub fn new(secrets: Secrets) -> Self {
        Self {
            secrets,
            cache: Mutex::new(None),
        }
    }

    fn cached(&self) -> Option<Key> {
        let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        c.map(Key::from_bytes)
    }

    fn remember(&self, k: &Key) {
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        *c = Some(*k.0);
    }

    /// The key for reading: never creates one.
    pub fn existing(&self) -> DbResult<Key> {
        if let Some(k) = self.cached() {
            return Ok(k);
        }
        let stored = self.secrets.get_password(KEY_SLOT)?;
        let Some(text) = stored.map(Zeroizing::new) else {
            return Err(DbError::new(ErrorKind::Config, trs!(BACKUP_KEY_MISSING)).with_code(KEY_LOST_CODE));
        };
        let k = Key::parse_hex(&text)
            .ok_or_else(|| DbError::new(ErrorKind::Config, trs!(BACKUP_KEY_BAD)))?;
        self.remember(&k);
        Ok(k)
    }

    /// The key for writing: created, stored and read back the first time. The cache stays
    /// locked throughout, so two first backups at once can't each make a key (one of them
    /// would then write with a key that isn't the stored one).
    ///
    /// `may_create` says whether a new key is all right: not when files sealed with the old
    /// one are still there (a key made silently would leave them unreadable for good; the
    /// user chooses to set them aside first).
    pub fn for_writing(&self, may_create: impl FnOnce() -> bool) -> DbResult<Key> {
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(k) = *c {
            return Ok(Key::from_bytes(k));
        }
        if let Some(text) = self.secrets.get_password(KEY_SLOT)?.map(Zeroizing::new) {
            let k = Key::parse_hex(&text)
                .ok_or_else(|| DbError::new(ErrorKind::Config, trs!(BACKUP_KEY_BAD)))?;
            *c = Some(*k.0);
            return Ok(k);
        }
        if !may_create() {
            return Err(key_lost());
        }
        let k = Key::from_bytes(random::<KEY_LEN>()?);
        let hex = k.hex();
        self.secrets
            .set_password(KEY_SLOT, &hex)
            .map_err(|e| DbError::config(tr!(BACKUP_KEY_NOT_STORED, message = e.message)))?;
        let back = self
            .secrets
            .get_fresh(KEY_SLOT)
            .map_err(|e| DbError::config(tr!(BACKUP_KEY_NOT_STORED, message = e.message)))?
            .map(Zeroizing::new);
        match back {
            Some(b) if b.as_str() == hex.as_str() => {
                *c = Some(*k.0);
                Ok(k)
            }
            _ => Err(DbError::config(trs!(BACKUP_KEY_READ_BACK_DIFFERS))),
        }
    }
}

/// The key is missing while backups sealed with it are still there.
pub const KEY_LOST_CODE: &str = "BACKUP_KEY_LOST";

pub fn key_lost() -> DbError {
    DbError::new(ErrorKind::Config, trs!(BACKUP_KEY_LOST)).with_code(KEY_LOST_CODE)
}

/// The key in the keychain isn't the one the backups were made with (an older one came back,
/// say from a Time Machine restore). Same code as a lost key: the same way out.
pub fn key_changed() -> DbError {
    DbError::new(ErrorKind::Config, trs!(BACKUP_KEY_CHANGED)).with_code(KEY_LOST_CODE)
}

impl Keyring {
    /// A key is stored (or cached).
    pub fn stored(&self) -> bool {
        self.cached().is_some() || matches!(self.secrets.get_password(KEY_SLOT), Ok(Some(_)))
    }

    /// Forgets the cached key (after the files are set aside, a new one is made).
    pub fn forget(&self) {
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(k) = c.as_mut() {
            zeroize::Zeroize::zeroize(k);
        }
        *c = None;
    }
}

/// The clear header of a file.
struct Header {
    bytes: [u8; HEADER_LEN],
    prefix: [u8; 7],
    data_key: Zeroizing<[u8; KEY_LEN]>,
}

fn nonce(prefix: &[u8; 7], counter: u32, last: bool) -> [u8; 12] {
    let mut n = [0u8; 12];
    for (o, b) in n.iter_mut().zip(prefix.iter()) {
        *o = *b;
    }
    for (o, b) in n.iter_mut().skip(7).zip(counter.to_be_bytes().iter()) {
        *o = *b;
    }
    if let Some(l) = n.get_mut(11) {
        *l = u8::from(last);
    }
    n
}

fn new_header(kind: FileKind, key: &Key) -> DbResult<Header> {
    let data_key = Zeroizing::new(random::<KEY_LEN>()?);
    let prefix = random::<7>()?;
    let wrap_nonce = random::<12>()?;
    let mut bytes = [0u8; HEADER_LEN];
    let mut head: Vec<u8> = Vec::with_capacity(HEADER_LEN);
    head.extend_from_slice(kind.magic());
    head.extend_from_slice(&VERSION.to_le_bytes());
    head.extend_from_slice(&key.id());
    head.extend_from_slice(&prefix);
    head.extend_from_slice(&wrap_nonce);
    // The wrapped key is authenticated together with everything before it.
    let aad = head.clone();
    let mut wrapped: Vec<u8> = Vec::with_capacity(KEY_LEN + TAG);
    wrapped.extend_from_slice(&data_key[..]);
    key.cipher()?
        .encrypt_in_place(&wrap_nonce.into(), &aad, &mut wrapped)
        .map_err(|_| DbError::internal(trs!(STORE_ENCRYPTION_FAILED)))?;
    head.extend_from_slice(&wrapped);
    if head.len() != HEADER_LEN {
        return Err(internal("header length"));
    }
    for (o, b) in bytes.iter_mut().zip(head.iter()) {
        *o = *b;
    }
    Ok(Header {
        bytes,
        prefix,
        data_key,
    })
}

fn read_header(kind: FileKind, key: &Key, bytes: [u8; HEADER_LEN]) -> DbResult<Header> {
    let not_ours = || DbError::query(trs!(BACKUP_NOT_A_BACKUP));
    let magic = bytes.get(..8).ok_or_else(not_ours)?;
    if magic != kind.magic() {
        return Err(not_ours());
    }
    let ver = bytes.get(8..10).ok_or_else(not_ours)?;
    let version = u16::from_le_bytes([
        ver.first().copied().unwrap_or(0),
        ver.get(1).copied().unwrap_or(0),
    ]);
    if version > VERSION {
        return Err(DbError::query(tr!(BACKUP_NEWER_FORMAT, version)));
    }
    if version == 0 {
        return Err(not_ours());
    }
    let kid = bytes.get(10..18).ok_or_else(not_ours)?;
    if kid != key.id() {
        return Err(DbError::query(trs!(BACKUP_OTHER_KEY)).with_code("BACKUP_OTHER_KEY"));
    }
    let mut prefix = [0u8; 7];
    for (o, b) in prefix.iter_mut().zip(bytes.get(18..25).ok_or_else(not_ours)?) {
        *o = *b;
    }
    let mut wrap_nonce = [0u8; 12];
    for (o, b) in wrap_nonce
        .iter_mut()
        .zip(bytes.get(25..37).ok_or_else(not_ours)?)
    {
        *o = *b;
    }
    let aad = bytes.get(..37).ok_or_else(not_ours)?;
    let mut wrapped: Zeroizing<Vec<u8>> =
        Zeroizing::new(bytes.get(37..HEADER_LEN).ok_or_else(not_ours)?.to_vec());
    key.cipher()?
        .decrypt_in_place(&wrap_nonce.into(), aad, &mut *wrapped)
        .map_err(|_| DbError::query(tr!(BACKUP_DAMAGED_AT, chunk = 0)).with_code("BACKUP_DAMAGED"))?;
    if wrapped.len() != KEY_LEN {
        return Err(not_ours());
    }
    let mut data_key = Zeroizing::new([0u8; KEY_LEN]);
    for (o, b) in data_key.iter_mut().zip(wrapped.iter()) {
        *o = *b;
    }
    Ok(Header {
        bytes,
        prefix,
        data_key,
    })
}

fn io_err(e: DbError) -> io::Error {
    io::Error::other(e)
}

/// Seals what is written into chunks. Call [`SealWriter::finish`]: without the last chunk the
/// file reads as truncated.
pub struct SealWriter<W: Write> {
    out: W,
    cipher: Aes256Gcm,
    header: Header,
    buf: Vec<u8>,
    counter: u32,
}

impl<W: Write> SealWriter<W> {
    pub fn new(mut out: W, kind: FileKind, key: &Key) -> DbResult<Self> {
        let header = new_header(kind, key)?;
        out.write_all(&header.bytes)
            .map_err(|e| DbError::internal(format!("backup header: {e}")))?;
        let cipher = Aes256Gcm::new_from_slice(&header.data_key[..])
            .map_err(|_| internal("data key length"))?;
        Ok(Self {
            out,
            cipher,
            header,
            buf: Vec::with_capacity(CHUNK + TAG),
            counter: 0,
        })
    }

    fn seal(&mut self, last: bool) -> io::Result<()> {
        let n = nonce(&self.header.prefix, self.counter, last);
        let mut chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK + TAG));
        self.cipher
            .encrypt_in_place(&n.into(), &self.header.bytes, &mut chunk)
            .map_err(|_| io_err(DbError::internal(trs!(STORE_ENCRYPTION_FAILED))))?;
        let len = u32::try_from(chunk.len()).map_err(|_| io::Error::other("chunk length"))?;
        self.out.write_all(&len.to_le_bytes())?;
        self.out.write_all(&chunk)?;
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| io::Error::other("too many chunks"))?;
        Ok(())
    }

    /// Writes the last chunk and returns the inner writer.
    pub fn finish(mut self) -> io::Result<W> {
        self.seal(true)?;
        self.out.flush()?;
        Ok(self.out)
    }
}

impl<W: Write> Write for SealWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let room = CHUNK.saturating_sub(self.buf.len());
        let take = room.min(data.len());
        self.buf.extend_from_slice(data.get(..take).unwrap_or_default());
        if self.buf.len() >= CHUNK {
            self.seal(false)?;
        }
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Opens a sealed stream; reads give the plaintext. Every failure is an `io::Error` wrapping
/// the `DbError` to show (see [`unwrap_io`]).
pub struct OpenReader<R: Read> {
    inp: R,
    cipher: Aes256Gcm,
    header: Header,
    buf: Vec<u8>,
    pos: usize,
    counter: u32,
    done: bool,
}

impl<R: Read> OpenReader<R> {
    pub fn new(mut inp: R, kind: FileKind, key: &Key) -> DbResult<Self> {
        let mut bytes = [0u8; HEADER_LEN];
        read_full(&mut inp, &mut bytes)
            .map_err(|_| DbError::query(trs!(BACKUP_NOT_A_BACKUP)))?
            .then_some(())
            .ok_or_else(|| DbError::query(trs!(BACKUP_NOT_A_BACKUP)))?;
        let header = read_header(kind, key, bytes)?;
        let cipher = Aes256Gcm::new_from_slice(&header.data_key[..])
            .map_err(|_| internal("data key length"))?;
        Ok(Self {
            inp,
            cipher,
            header,
            buf: Vec::new(),
            pos: 0,
            counter: 0,
            done: false,
        })
    }

    fn damaged(&self) -> io::Error {
        io_err(
            DbError::query(tr!(BACKUP_DAMAGED_AT, chunk = self.counter + 1))
                .with_code("BACKUP_DAMAGED"),
        )
    }

    fn next_chunk(&mut self) -> io::Result<()> {
        let mut len = [0u8; 4];
        if !read_full(&mut self.inp, &mut len)? {
            return Err(io_err(
                DbError::query(trs!(BACKUP_TRUNCATED)).with_code("BACKUP_DAMAGED"),
            ));
        }
        let len = u32::from_le_bytes(len) as usize;
        if !(TAG..=CHUNK + TAG).contains(&len) {
            return Err(self.damaged());
        }
        let mut chunk = vec![0u8; len];
        if !read_full(&mut self.inp, &mut chunk)? {
            return Err(io_err(
                DbError::query(trs!(BACKUP_TRUNCATED)).with_code("BACKUP_DAMAGED"),
            ));
        }
        // Try as a middle chunk, then as the last one: the flag is part of the nonce.
        let mut last = false;
        let mut plain = chunk.clone();
        let n = nonce(&self.header.prefix, self.counter, false);
        if self
            .cipher
            .decrypt_in_place(&n.into(), &self.header.bytes, &mut plain)
            .is_err()
        {
            plain = chunk;
            let n = nonce(&self.header.prefix, self.counter, true);
            self.cipher
                .decrypt_in_place(&n.into(), &self.header.bytes, &mut plain)
                .map_err(|_| self.damaged())?;
            last = true;
        }
        // A middle chunk is always full.
        if !last && plain.len() != CHUNK {
            return Err(self.damaged());
        }
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| self.damaged())?;
        if last {
            self.done = true;
            let mut probe = [0u8; 1];
            if self.inp.read(&mut probe)? != 0 {
                return Err(io_err(
                    DbError::query(trs!(BACKUP_TRAILING)).with_code("BACKUP_DAMAGED"),
                ));
            }
        }
        self.buf = plain;
        self.pos = 0;
        Ok(())
    }
}

impl<R: Read> Read for OpenReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.pos < self.buf.len() {
                let rest = self.buf.get(self.pos..).unwrap_or_default();
                let n = rest.len().min(out.len());
                for (o, b) in out.iter_mut().zip(rest.iter()).take(n) {
                    *o = *b;
                }
                self.pos += n;
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            self.next_chunk()?;
        }
    }
}

/// Fills `buf` completely. `Ok(false)` when the stream ended first (also partway).
fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut done = 0;
    while done < buf.len() {
        let rest = buf.get_mut(done..).unwrap_or_default();
        match r.read(rest) {
            Ok(0) => return Ok(false),
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// The `DbError` inside an `io::Error` from these readers / writers, or a generic one.
pub fn unwrap_io(e: io::Error, path: &str) -> DbError {
    if e.get_ref().is_some_and(|i| i.is::<DbError>()) {
        if let Some(inner) = e.into_inner() {
            if let Ok(db) = inner.downcast::<DbError>() {
                return *db;
            }
            return DbError::internal("backup io");
        }
        return DbError::internal("backup io");
    }
    if crate::platform::is_disk_full(&e) {
        return DbError::query(trs!(BACKUP_DISK_FULL)).with_code("BACKUP_DISK_FULL");
    }
    DbError::query(tr!(BACKUP_IO, path, e))
}

/// Seals a small value in one go (catalogs, baselines).
pub fn seal_bytes(kind: FileKind, key: &Key, plain: &[u8]) -> DbResult<Vec<u8>> {
    let mut w = SealWriter::new(Vec::with_capacity(plain.len() + 256), kind, key)?;
    w.write_all(plain).map_err(|e| unwrap_io(e, "memory"))?;
    w.finish().map_err(|e| unwrap_io(e, "memory"))
}

/// Opens a small sealed value, at most `limit` plaintext bytes.
pub fn open_bytes(kind: FileKind, key: &Key, sealed: &[u8], limit: usize) -> DbResult<Vec<u8>> {
    let r = OpenReader::new(sealed, kind, key)?;
    let mut out = Vec::new();
    r.take(limit as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| unwrap_io(e, "memory"))?;
    if out.len() > limit {
        return Err(DbError::query(tr!(BACKUP_RECORD_TOO_LARGE, size = out.len())));
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn key(b: u8) -> Key {
        Key::from_bytes([b; KEY_LEN])
    }

    #[test]
    fn first_key_made_once_when_asked_at_once() {
        let dir = std::env::temp_dir().join(format!("n112_keyring_{}", Key::from_bytes(random::<KEY_LEN>().unwrap()).hex().get(..12).unwrap_or("x")));
        std::fs::create_dir_all(&dir).unwrap();
        let ring = Keyring::new(Secrets::dev_file(dir.join("passwords.json")));
        let keys: Vec<String> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8).map(|_| s.spawn(|| ring.for_writing(|| true).map(|k| k.hex().to_string()))).collect();
            hs.into_iter().map(|h| h.join().unwrap().unwrap()).collect()
        });
        let stored = Secrets::dev_file(dir.join("passwords.json")).get_password(KEY_SLOT).unwrap().unwrap();
        assert!(keys.iter().all(|k| k.as_str() == stored.as_str()), "every writer uses the stored key");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every file gets its own random nonce prefix and key-wrap
    /// nonce; the same content sealed twice with one key never comes out the same.
    #[test]
    fn nonces_never_repeat() {
        let k = key(3);
        let plain = vec![42u8; 3 * CHUNK + 5];
        let a = seal_bytes(FileKind::Backup, &k, &plain).unwrap();
        let b = seal_bytes(FileKind::Backup, &k, &plain).unwrap();
        assert_ne!(a.get(18..25), b.get(18..25), "nonce prefix");
        assert_ne!(a.get(25..37), b.get(25..37), "key-wrap nonce");
        assert_ne!(a.get(HEADER_LEN..), b.get(HEADER_LEN..), "ciphertext");
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let s = seal_bytes(FileKind::State, &k, b"x").unwrap();
            assert!(seen.insert(s.get(18..37).map(<[u8]>::to_vec)), "a nonce came twice");
        }
    }

    #[test]
    fn round_trip_sizes() {
        let k = key(1);
        for size in [0usize, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK + 17] {
            let plain: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let sealed = seal_bytes(FileKind::Backup, &k, &plain).unwrap();
            assert_eq!(open_bytes(FileKind::Backup, &k, &sealed, usize::MAX / 2).unwrap(), plain);
        }
    }

    #[test]
    fn plaintext_is_not_visible() {
        let k = key(2);
        let sealed = seal_bytes(FileKind::Backup, &k, b"n112_canary_secret n112_canary_secret").unwrap();
        assert!(!sealed.windows(12).any(|w| w == b"n112_canary_"));
    }

    #[test]
    fn every_flipped_byte_and_every_truncation_fails_without_panic() {
        let k = key(3);
        let plain: Vec<u8> = (0..(CHUNK * 2 + 100)).map(|i| (i % 7) as u8).collect();
        let sealed = seal_bytes(FileKind::Backup, &k, &plain).unwrap();
        // Flip a sample of positions across header and chunks.
        let mut positions: Vec<usize> = (0..HEADER_LEN).collect();
        positions.extend((HEADER_LEN..sealed.len()).step_by(997));
        positions.push(sealed.len() - 1);
        for p in positions {
            let mut bad = sealed.clone();
            bad[p] ^= 0x40;
            assert!(open_bytes(FileKind::Backup, &k, &bad, usize::MAX / 2).is_err(), "flip at {p}");
        }
        for cut in [0, 5, HEADER_LEN, HEADER_LEN + 3, HEADER_LEN + 4 + CHUNK + TAG, sealed.len() - 1] {
            assert!(open_bytes(FileKind::Backup, &k, &sealed[..cut], usize::MAX / 2).is_err(), "cut at {cut}");
        }
        let mut longer = sealed.clone();
        longer.push(0);
        assert!(open_bytes(FileKind::Backup, &k, &longer, usize::MAX / 2).is_err());
    }

    #[test]
    fn swapped_chunks_and_wrong_key_and_kind_fail() {
        let k = key(4);
        let plain: Vec<u8> = (0..(CHUNK * 3)).map(|i| (i / CHUNK) as u8).collect();
        let sealed = seal_bytes(FileKind::Backup, &k, &plain).unwrap();
        let unit = 4 + CHUNK + TAG;
        let mut swapped = sealed.clone();
        let (a, b) = (HEADER_LEN, HEADER_LEN + unit);
        let first: Vec<u8> = sealed[a..a + unit].to_vec();
        let second: Vec<u8> = sealed[b..b + unit].to_vec();
        swapped[a..a + unit].copy_from_slice(&second);
        swapped[b..b + unit].copy_from_slice(&first);
        assert!(open_bytes(FileKind::Backup, &k, &swapped, usize::MAX / 2).is_err());
        let e = open_bytes(FileKind::Backup, &key(5), &sealed, usize::MAX / 2).unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_OTHER_KEY"));
        assert!(open_bytes(FileKind::Catalog, &k, &sealed, usize::MAX / 2).is_err());
    }

    #[test]
    fn random_garbage_never_panics() {
        let k = key(6);
        let mut seed = 0x1234_5678_u64;
        for len in 0..400usize {
            let mut v = Vec::with_capacity(len);
            for _ in 0..len {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                v.push((seed >> 33) as u8);
            }
            if len > 8 {
                v[..8].copy_from_slice(FileKind::Backup.magic());
            }
            let _ = open_bytes(FileKind::Backup, &k, &v, 1 << 20);
        }
    }

    #[test]
    fn hex_round_trip() {
        let k = key(9);
        let h = k.hex();
        assert_eq!(Key::parse_hex(&h).unwrap().id(), k.id());
        assert!(Key::parse_hex("zz").is_none());
        assert!(Key::parse_hex(&"g".repeat(64)).is_none());
    }
}
