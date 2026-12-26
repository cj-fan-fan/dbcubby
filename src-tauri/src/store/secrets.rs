//! Passwords in the macOS keychain.
//!
//! All saved passwords live in **one** generic password item: service = app identifier
//! (e.g. `dev.dbclient.desktop`), account = `connections`, data = JSON
//! `{ "<connection id>": "<password>" }`. It is read once per process and cached.
//!
//! Why one item: the login keychain ties every item to the build of the app that may read it.
//! Unless the app is signed with an Apple-issued certificate, that is the hash of the
//! executable (partition ID `cdhash:…`; a self-signed certificate does not change this), so
//! after every rebuild macOS asks once per item before the new build may read it. One item
//! means one question per build instead of one per connection. See "签名与钥匙串" in docs/development.md.
//!
//! Older versions stored one item per connection (account `connection:<id>`). Those are
//! moved into the shared item the first time the password is needed: copied, then deleted.
//! Both steps may ask the user, because a different build created the old item.
//!
//! SSH passwords, key passphrases and TLS key passphrases of a connection live in the same
//! map under `<connection id>#ssh`, `#jump<N>` and `#tls` (see `connect::slot`).
//!
//! Development builds (`debug_assertions`, i.e. `tauri dev`) use [`Secrets::dev_file`] instead:
//! the same JSON in a plain file readable only by the user, so they never touch the keychain.
//!
//! Windows: the same JSON in an encrypted file whose key is in Credential Manager (`vault.rs`).

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::error::{DbError, DbResult, ErrorKind};
use crate::platform;
use crate::store::connfile::SecretChanges;

/// Account of the shared item.
const ACCOUNT: &str = "connections";

type Passwords = BTreeMap<String, String>;

/// Raw access to the generic password items of one service. A trait so the caching and
/// migration logic can be tested without the real keychain.
trait Backend: Send + Sync {
    fn get(&self, account: &str) -> DbResult<Option<Vec<u8>>>;
    fn set(&self, account: &str, data: &[u8]) -> DbResult<()>;
    fn delete(&self, account: &str) -> DbResult<()>;
    /// Whether an item exists. Reads attributes only, which never asks the user.
    fn exists(&self, account: &str) -> DbResult<bool>;
    /// Windows: why the password file can't be opened (`vault.rs`), and the way on from a lost
    /// master key. The macOS keychain and the development build's file have neither.
    fn trouble(&self) -> Option<Trouble> {
        None
    }
    fn start_over(&self) -> DbResult<String> {
        Err(DbError::internal(trs!(STORE_NOT_SUPPORTED_PLATFORM)))
    }
}

/// The saved passwords can't be read (Windows), for the settings.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Trouble {
    pub message: String,
    /// The old file can be put aside to begin with none.
    pub can_start_over: bool,
    /// 报告问题 (1.17.0): what is wrong in a fixed word, without the message's path.
    #[serde(skip)]
    pub code: &'static str,
}

#[derive(Clone)]
pub struct Secrets {
    backend: Arc<dyn Backend>,
    /// The shared item as last read or written by this process; `None` until the first read
    /// succeeds (a refused read is retried next time).
    cache: Arc<Mutex<Option<Passwords>>>,
    /// Entries a failed save wrote and couldn't put back ([`Self::undo`]): they may belong to
    /// other settings than the saved ones, so they are not handed out until a save that writes
    /// them succeeds. For this run of the app only.
    unsure: Arc<Mutex<HashSet<String>>>,
}

impl Secrets {
    /// Release builds: the login keychain, service = app identifier. On Windows an encrypted
    /// file in `data_dir`.
    pub fn new(service: impl Into<String>, data_dir: &std::path::Path) -> Self {
        Self::with_backend(imp::backend(service.into(), data_dir))
    }

    /// Why nothing can be read or saved; `None` when all is well.
    pub fn trouble(&self) -> Option<Trouble> {
        let _cache = self.lock();
        self.backend.trouble()
    }

    /// Puts the password file that can't be opened aside and begins with none. Returns where the
    /// old file is now.
    pub fn start_over(&self) -> DbResult<String> {
        let mut cache = self.lock();
        let old = self.backend.start_over()?;
        *cache = None;
        Ok(old)
    }

    /// Development builds only: a plain JSON file (mode 0600, directory 0700). Never touches the
    /// keychain; release builds never construct this.
    pub fn dev_file(path: PathBuf) -> Self {
        Self::with_backend(Arc::new(DevFile { path }))
    }

    fn with_backend(backend: Arc<dyn Backend>) -> Self {
        Self {
            backend,
            cache: Arc::new(Mutex::new(None)),
            unsure: Arc::default(),
        }
    }

    fn legacy_account(connection_id: &str) -> String {
        format!("connection:{connection_id}")
    }

    pub fn set_password(&self, connection_id: &str, password: &str) -> DbResult<()> {
        let mut cache = self.lock();
        let map = self.load(&mut cache)?;
        if map.get(connection_id).map(String::as_str) == Some(password) {
            return Ok(());
        }
        let mut next = map.clone();
        next.insert(connection_id.to_owned(), password.to_owned());
        self.store(&mut cache, next)
    }

    fn unsure(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.unsure.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An error (`PASSWORD_UNSURE`) when one of these entries may not belong to the saved settings.
    pub fn check_sure(&self, keys: &[String]) -> DbResult<()> {
        let unsure = self.unsure();
        if keys.iter().any(|k| unsure.contains(k)) {
            return Err(DbError::config(trs!(STORE_PASSWORD_UNSURE)).with_code("PASSWORD_UNSURE"));
        }
        Ok(())
    }

    /// Settings and these entries were saved together: they belong to each other again.
    pub fn settle(&self, keys: &[String]) {
        let mut unsure = self.unsure();
        keys.iter().for_each(|k| {
            unsure.remove(k);
        });
    }

    /// The connection was deleted. Returns whether any of its entries was one of those: then it may
    /// have one its settings don't tell of.
    pub fn settle_deleted(&self, connection_id: &str) -> bool {
        let prefix = format!("{connection_id}#");
        let mut unsure = self.unsure();
        let before = unsure.len();
        unsure.retain(|k| k != connection_id && !k.starts_with(&prefix));
        unsure.len() != before
    }

    pub fn get_password(&self, connection_id: &str) -> DbResult<Option<String>> {
        self.check_sure(std::slice::from_ref(&connection_id.to_owned()))?;
        let mut cache = self.lock();
        let map = self.load(&mut cache)?;
        if let Some(password) = map.get(connection_id) {
            return Ok(Some(password.clone()));
        }
        if connection_id.contains('#') {
            // An SSH / TLS slot: older versions had none.
            return Ok(None);
        }
        // Saved by an older version as its own item? Move it into the shared one.
        let legacy = Self::legacy_account(connection_id);
        let Some(bytes) = self.backend.get(&legacy)? else {
            return Ok(None);
        };
        let password = String::from_utf8(bytes).map_err(|e| keychain_error(trs!(STORE_READ), e))?;
        let mut next = map.clone();
        next.insert(connection_id.to_owned(), password.clone());
        match self.store(&mut cache, next) {
            Ok(()) => {
                if let Err(e) = self.backend.delete(&legacy) {
                    // Copied already; the old item goes when the connection is deleted.
                    eprintln!(
                        "db-client: could not delete the old keychain item: {}",
                        e.message
                    );
                }
            }
            // The old item is still there, so nothing is lost; the move is retried next time.
            Err(e) => eprintln!(
                "db-client: keeping the old keychain item for now: {}",
                e.message
            ),
        }
        Ok(Some(password))
    }

    /// Reads one entry straight from the backend, not from this process's cache (the
    /// backup key is read back this way after it is first stored, so a key that did not
    /// reach the keychain is never used).
    pub fn get_fresh(&self, key: &str) -> DbResult<Option<String>> {
        let mut cache = self.lock();
        *cache = None;
        let map = self.load(&mut cache)?;
        Ok(map.get(key).cloned())
    }

    /// Sets (`Some`) or removes (`None`) several entries with one write.
    pub fn update(&self, changes: &[(String, Option<String>)]) -> DbResult<()> {
        let mut cache = self.lock();
        let map = self.load(&mut cache)?;
        let mut next = map.clone();
        for (key, value) in changes {
            match value {
                Some(v) => next.insert(key.clone(), v.clone()),
                None => next.remove(key),
            };
        }
        if &next == map {
            return Ok(());
        }
        self.store(&mut cache, next)
    }

    /// Like [`Secrets::update`], and returns the changes that undo it (the previous value of
    /// each key that changed), so a larger operation can roll back when a later step fails.
    pub fn update_with_undo(
        &self,
        changes: &[(String, Option<String>)],
    ) -> DbResult<Vec<(String, Option<String>)>> {
        let mut cache = self.lock();
        let map = self.load(&mut cache)?;
        let mut next = map.clone();
        let mut undo = Vec::new();
        for (key, value) in changes {
            let before = match value {
                Some(v) => next.insert(key.clone(), v.clone()),
                None => next.remove(key),
            };
            if before.as_ref() != value.as_ref()
                && !undo
                    .iter()
                    .any(|(k, _): &(String, Option<String>)| k == key)
            {
                undo.push((key.clone(), before));
            }
        }
        if &next == map {
            return Ok(Vec::new());
        }
        self.store(&mut cache, next)?;
        Ok(undo)
    }

    /// [`Self::update_with_undo`] off the async workers; the old values are wiped when dropped.
    pub async fn change(&self, changes: SecretChanges) -> DbResult<SecretChanges> {
        if changes.0.is_empty() {
            return Ok(changes);
        }
        let s = self.clone();
        crate::i18n::spawn_blocking(move || s.update_with_undo(&changes.0)).await?.map(SecretChanges)
    }

    /// Puts back what [`Self::change`] returned, after `e` stopped a save. When that fails too,
    /// the error says that settings and passwords may not match, and nobody gets them
    /// ([`Self::check_sure`]).
    pub async fn undo(&self, undo: SecretChanges, e: DbError) -> DbError {
        let keys = undo.keys();
        match self.change(undo).await {
            Ok(_) => e,
            Err(u) => {
                // No key or value in the message: see `keychain_error`.
                eprintln!("db-client: putting the old passwords back failed too: {}", u.message);
                self.unsure().extend(keys);
                let mut out = DbError::new(e.kind, tr!(STORE_PASSWORDS_AND_SETTINGS_MAY_DIFFER, message = e.message));
                out.code = Some("PASSWORDS_MAY_DIFFER".into());
                out.with_detail(match e.detail {
                    Some(d) => format!("{d}\n{}", u.message),
                    None => u.message,
                })
            }
        }
    }

    /// Keys of the stored entries of one connection (password and `#` slots).
    pub fn keys_of(&self, connection_id: &str) -> DbResult<Vec<String>> {
        let mut cache = self.lock();
        let map = self.load(&mut cache)?;
        let prefix = format!("{connection_id}#");
        Ok(map
            .keys()
            .filter(|k| *k == connection_id || k.starts_with(&prefix))
            .cloned()
            .collect())
    }

    /// Removes everything stored for a connection: password, SSH and TLS secrets, and the
    /// item of older versions.
    pub fn delete_connection(&self, connection_id: &str) -> DbResult<()> {
        let keys = self.keys_of(connection_id)?;
        let changes: Vec<_> = keys.into_iter().map(|k| (k, None)).collect();
        self.update(&changes)?;
        self.delete_password(connection_id)
    }

    pub fn delete_password(&self, connection_id: &str) -> DbResult<()> {
        let mut cache = self.lock();
        let map = self.load(&mut cache)?;
        if map.contains_key(connection_id) {
            let mut next = map.clone();
            next.remove(connection_id);
            self.store(&mut cache, next)?;
        }
        let legacy = Self::legacy_account(connection_id);
        if self.backend.exists(&legacy)? {
            if let Err(e) = self.backend.delete(&legacy) {
                eprintln!(
                    "db-client: could not delete the old keychain item: {}",
                    e.message
                );
            }
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Option<Passwords>> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn load<'a>(&self, cache: &'a mut Option<Passwords>) -> DbResult<&'a mut Passwords> {
        let map = match cache.take() {
            Some(map) => map,
            None => match self.backend.get(ACCOUNT)? {
                None => Passwords::new(),
                // Never fall back to an empty map here: the next write would drop every password.
                Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                    DbError::new(
                        ErrorKind::Internal,
                        tr!(STORE_CANT_PARSE_SAVED_PASSWORD_E, e),
                    )
                })?,
            },
        };
        Ok(cache.insert(map))
    }

    fn store(&self, cache: &mut Option<Passwords>, next: Passwords) -> DbResult<()> {
        let data = serde_json::to_vec(&next).map_err(|e| keychain_error(trs!(STORE_WRITE), e))?;
        self.backend.set(ACCOUNT, &data)?;
        *cache = Some(next);
        Ok(())
    }
}

fn keychain_error(action: &str, e: impl std::fmt::Display) -> DbError {
    DbError::new(
        ErrorKind::Keychain,
        tr!(STORE_KEYCHAIN_ACTION_FAILED_E, action, e),
    )
}

/// Development builds: the shared item's JSON in a file. Holds only [`ACCOUNT`]; there are no
/// per-connection items from older versions to migrate.
struct DevFile {
    path: PathBuf,
}

impl DevFile {
    fn error(&self, action: &str, e: io::Error) -> DbError {
        DbError::new(
            ErrorKind::Internal,
            tr!(
                STORE_DEV_PASSWORD_FILE_ACTION_FAILED,
                action,
                path = self.path.display(),
                e
            ),
        )
    }

    fn write(&self, data: &[u8]) -> io::Result<()> {
        let dir = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        platform::create_private_dir(dir)?;
        // Write a sibling and rename, so a crash never leaves a half-written file.
        let tmp = self.path.with_extension("json.tmp");
        let mut file = platform::rewrite_private(&tmp)?;
        // The mode only applies when the file is created.
        platform::keep_private(&tmp);
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        platform::replace_file(&tmp, &self.path)
    }
}

impl Backend for DevFile {
    fn get(&self, account: &str) -> DbResult<Option<Vec<u8>>> {
        if account != ACCOUNT {
            return Ok(None);
        }
        match platform::read_file(&self.path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(self.error(trs!(STORE_READ), e)),
        }
    }

    fn set(&self, account: &str, data: &[u8]) -> DbResult<()> {
        debug_assert_eq!(account, ACCOUNT);
        self.write(data)
            .map_err(|e| self.error(trs!(STORE_WRITE), e))
    }

    fn delete(&self, account: &str) -> DbResult<()> {
        if account != ACCOUNT {
            return Ok(());
        }
        match std::fs::remove_file(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(self.error(trs!(STORE_DELETE), e)),
            _ => Ok(()),
        }
    }

    fn exists(&self, account: &str) -> DbResult<bool> {
        Ok(account == ACCOUNT && self.path.exists())
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use security_framework::item::{ItemClass, ItemSearchOptions};
    use security_framework::passwords;

    /// `errSecItemNotFound`
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

    pub fn backend(service: String, _: &std::path::Path) -> Arc<dyn Backend> {
        Arc::new(Keychain::new(service))
    }

    pub struct Keychain {
        service: String,
    }

    impl Keychain {
        pub fn new(service: String) -> Self {
            Self { service }
        }
    }

    impl Backend for Keychain {
        fn get(&self, account: &str) -> DbResult<Option<Vec<u8>>> {
            match passwords::get_generic_password(&self.service, account) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
                Err(e) => Err(keychain_error(trs!(STORE_READ), e)),
            }
        }

        fn set(&self, account: &str, data: &[u8]) -> DbResult<()> {
            passwords::set_generic_password(&self.service, account, data)
                .map_err(|e| keychain_error(trs!(STORE_WRITE), e))
        }

        fn delete(&self, account: &str) -> DbResult<()> {
            match passwords::delete_generic_password(&self.service, account) {
                Ok(()) => Ok(()),
                Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
                Err(e) => Err(keychain_error(trs!(STORE_DELETE), e)),
            }
        }

        fn exists(&self, account: &str) -> DbResult<bool> {
            let found = ItemSearchOptions::new()
                .class(ItemClass::generic_password())
                .service(&self.service)
                .account(account)
                .load_attributes(true)
                .limit(1)
                .search();
            match found {
                Ok(items) => Ok(!items.is_empty()),
                Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(false),
                Err(e) => Err(keychain_error(trs!(STORE_READ), e)),
            }
        }
    }
}

/// Shown in the credential manager.
#[cfg(windows)]
pub fn master_key_name(service: &str) -> String {
    format!("DBCubby master key ({service})")
}

#[cfg(windows)]
mod imp {
    use std::path::Path;

    use super::*;
    use crate::platform::CredentialKey;
    use crate::store::vault::{KeyStore, Vault};

    impl KeyStore for CredentialKey {
        fn read(&self) -> io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
            CredentialKey::read(self)
        }

        fn write(&self, key: &[u8]) -> io::Result<()> {
            CredentialKey::write(self, key)
        }
    }

    pub fn backend(service: String, data_dir: &Path) -> Arc<dyn Backend> {
        let key = CredentialKey::new(master_key_name(&service));
        Arc::new(Vault::new(data_dir, Box::new(key)))
    }

    /// Holds only [`ACCOUNT`], like the development build's file.
    impl Backend for Vault {
        fn get(&self, account: &str) -> DbResult<Option<Vec<u8>>> {
            if account != ACCOUNT {
                return Ok(None);
            }
            Ok(self.read()?.map(|b| b.to_vec()))
        }

        fn set(&self, account: &str, data: &[u8]) -> DbResult<()> {
            debug_assert_eq!(account, ACCOUNT);
            Ok(self.write(data)?)
        }

        /// There are no entries of older versions to delete; the file itself stays.
        fn delete(&self, _: &str) -> DbResult<()> {
            Ok(())
        }

        fn exists(&self, account: &str) -> DbResult<bool> {
            Ok(account == ACCOUNT && self.read()?.is_some())
        }

        fn trouble(&self) -> Option<Trouble> {
            let e = self.read().err()?;
            Some(Trouble { can_start_over: e.kind.can_start_over(), code: e.kind.code(), message: e.message })
        }

        fn start_over(&self) -> DbResult<String> {
            Ok(Vault::start_over(self)?.display().to_string())
        }
    }
}

/// Other systems (CI, Linux dev boxes) keep the API but cannot store secrets.
#[cfg(not(any(target_os = "macos", windows)))]
mod imp {
    use super::*;

    pub fn backend(_: String, _: &std::path::Path) -> Arc<dyn Backend> {
        Arc::new(Keychain)
    }

    pub struct Keychain;

    impl Backend for Keychain {
        fn get(&self, _: &str) -> DbResult<Option<Vec<u8>>> {
            Ok(None)
        }

        fn set(&self, _: &str, _: &[u8]) -> DbResult<()> {
            Err(keychain_error(
                trs!(STORE_WRITE),
                trs!(STORE_NOT_SUPPORTED_PLATFORM),
            ))
        }

        fn delete(&self, _: &str) -> DbResult<()> {
            Ok(())
        }

        fn exists(&self, _: &str) -> DbResult<bool> {
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// In-memory keychain that counts reads and writes per account.
    #[derive(Default)]
    struct Memory {
        items: Mutex<HashMap<String, Vec<u8>>>,
        reads: Mutex<HashMap<String, usize>>,
        writes: AtomicUsize,
        refuse_reads: AtomicBool,
        refuse_writes: AtomicBool,
    }

    impl Memory {
        fn put(&self, account: &str, data: &str) {
            self.items
                .lock()
                .unwrap()
                .insert(account.to_owned(), data.as_bytes().to_vec());
        }

        fn item(&self, account: &str) -> Option<String> {
            let items = self.items.lock().unwrap();
            items
                .get(account)
                .map(|b| String::from_utf8(b.clone()).unwrap())
        }

        fn shared(&self) -> Passwords {
            serde_json::from_str(&self.item(ACCOUNT).unwrap()).unwrap()
        }

        fn reads_of(&self, account: &str) -> usize {
            self.reads
                .lock()
                .unwrap()
                .get(account)
                .copied()
                .unwrap_or(0)
        }
    }

    impl Backend for Memory {
        fn get(&self, account: &str) -> DbResult<Option<Vec<u8>>> {
            if self.refuse_reads.load(Ordering::SeqCst) {
                return Err(keychain_error("读取", "用户拒绝"));
            }
            *self
                .reads
                .lock()
                .unwrap()
                .entry(account.to_owned())
                .or_default() += 1;
            Ok(self.items.lock().unwrap().get(account).cloned())
        }

        fn set(&self, account: &str, data: &[u8]) -> DbResult<()> {
            if self.refuse_writes.load(Ordering::SeqCst) {
                return Err(keychain_error("写入", "磁盘满"));
            }
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.items
                .lock()
                .unwrap()
                .insert(account.to_owned(), data.to_vec());
            Ok(())
        }

        fn delete(&self, account: &str) -> DbResult<()> {
            self.items.lock().unwrap().remove(account);
            Ok(())
        }

        fn exists(&self, account: &str) -> DbResult<bool> {
            Ok(self.items.lock().unwrap().contains_key(account))
        }
    }

    fn secrets() -> (Arc<Memory>, Secrets) {
        let memory = Arc::new(Memory::default());
        (memory.clone(), Secrets::with_backend(memory))
    }

    #[test]
    fn one_item_read_once_per_process() {
        let (memory, s) = secrets();
        assert_eq!(s.get_password("a").unwrap(), None);
        s.set_password("a", "pa").unwrap();
        s.set_password("b", "pb ✓").unwrap();
        assert_eq!(s.get_password("a").unwrap().as_deref(), Some("pa"));
        assert_eq!(s.get_password("b").unwrap().as_deref(), Some("pb ✓"));
        s.delete_password("a").unwrap();
        assert_eq!(s.get_password("a").unwrap(), None);
        assert_eq!(memory.reads_of(ACCOUNT), 1);
        assert_eq!(
            memory.shared(),
            Passwords::from([("b".to_owned(), "pb ✓".to_owned())])
        );

        // A new process (or build) reads the same item.
        let again = Secrets::with_backend(memory.clone());
        assert_eq!(again.get_password("b").unwrap().as_deref(), Some("pb ✓"));
    }

    #[test]
    fn unchanged_password_is_not_rewritten() {
        let (memory, s) = secrets();
        s.set_password("a", "pa").unwrap();
        s.set_password("a", "pa").unwrap();
        s.delete_password("missing").unwrap();
        assert_eq!(memory.writes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn migrates_items_from_older_versions() {
        let (memory, s) = secrets();
        memory.put("connection:old", "legacy pw");
        assert_eq!(s.get_password("old").unwrap().as_deref(), Some("legacy pw"));
        assert_eq!(s.get_password("old").unwrap().as_deref(), Some("legacy pw"));
        assert_eq!(memory.reads_of("connection:old"), 1);
        assert_eq!(
            memory.shared().get("old").map(String::as_str),
            Some("legacy pw")
        );
        assert!(memory.item("connection:old").is_none());

        let fresh = Secrets::with_backend(memory.clone());
        assert_eq!(
            fresh.get_password("old").unwrap().as_deref(),
            Some("legacy pw")
        );
        fresh.delete_password("old").unwrap();
        assert!(memory.shared().is_empty());
    }

    #[test]
    fn deleting_a_connection_removes_its_old_item() {
        let (memory, s) = secrets();
        memory.put("connection:old", "legacy pw");
        s.delete_password("old").unwrap();
        assert!(memory.item("connection:old").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn dev_file_is_private_and_round_trips() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("db-client-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("nested").join("passwords.json");
        let s = Secrets::dev_file(path.clone());
        assert_eq!(s.get_password("a").unwrap(), None);
        s.set_password("a", "pa ✓").unwrap();
        s.set_password("b", "pb").unwrap();
        s.delete_password("b").unwrap();

        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert!(!path.with_extension("json.tmp").exists());
        let fresh = Secrets::dev_file(path.clone());
        assert_eq!(fresh.get_password("a").unwrap().as_deref(), Some("pa ✓"));
        assert_eq!(fresh.get_password("b").unwrap(), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refused_read_is_retried() {
        let (memory, s) = secrets();
        memory.put(ACCOUNT, r#"{"a":"pa"}"#);
        memory.refuse_reads.store(true, Ordering::SeqCst);
        assert!(s.get_password("a").is_err());
        assert!(s.set_password("b", "pb").is_err());
        memory.refuse_reads.store(false, Ordering::SeqCst);
        assert_eq!(s.get_password("a").unwrap().as_deref(), Some("pa"));
        assert_eq!(memory.writes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unreadable_item_is_never_overwritten() {
        let (memory, s) = secrets();
        memory.put(ACCOUNT, "not json");
        assert_eq!(s.get_password("a").unwrap_err().kind, ErrorKind::Internal);
        assert!(s.set_password("a", "pa").is_err());
        assert!(s.delete_password("a").is_err());
        assert_eq!(memory.item(ACCOUNT).as_deref(), Some("not json"));
    }

    /// Touches the real login keychain, so it only runs on request:
    /// `cargo test -- --ignored keychain_roundtrip`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn keychain_roundtrip() {
        let keychain = Arc::new(imp::Keychain::new("dev.dbclient.desktop.test".into()));
        let s = Secrets::with_backend(keychain.clone());
        let id = uuid::Uuid::new_v4().to_string();
        let old = uuid::Uuid::new_v4().to_string();
        keychain
            .set(&Secrets::legacy_account(&old), "old ✓".as_bytes())
            .unwrap();

        assert_eq!(s.get_password(&id).unwrap(), None);
        s.set_password(&id, "s3cret ✓").unwrap();
        assert_eq!(s.get_password(&old).unwrap().as_deref(), Some("old ✓"));

        let fresh = Secrets::with_backend(keychain.clone());
        assert_eq!(
            fresh.get_password(&id).unwrap().as_deref(),
            Some("s3cret ✓")
        );
        assert_eq!(fresh.get_password(&old).unwrap().as_deref(), Some("old ✓"));
        fresh.delete_password(&id).unwrap();
        fresh.delete_password(&old).unwrap();
        assert_eq!(fresh.get_password(&id).unwrap(), None);
        assert!(!keychain.exists(&Secrets::legacy_account(&old)).unwrap());

        keychain.delete(ACCOUNT).unwrap();
        assert!(!keychain.exists(ACCOUNT).unwrap());
    }

    #[test]
    fn slots_are_updated_together_and_deleted_with_the_connection() {
        let (memory, secrets) = secrets();
        secrets.set_password("a", "pw").unwrap();
        secrets.set_password("ab", "other").unwrap();
        let writes = memory.writes.load(Ordering::SeqCst);
        secrets
            .update(&[
                ("a#ssh".into(), Some("sshpw".into())),
                ("a#tls".into(), Some("keypass".into())),
                ("a#jump0".into(), None),
            ])
            .unwrap();
        assert_eq!(memory.writes.load(Ordering::SeqCst), writes + 1);
        // No change, no write.
        secrets.update(&[("a#jump0".into(), None)]).unwrap();
        assert_eq!(memory.writes.load(Ordering::SeqCst), writes + 1);
        assert_eq!(
            secrets.get_password("a#ssh").unwrap().as_deref(),
            Some("sshpw")
        );
        // Slots never look for items of older versions.
        assert_eq!(secrets.get_password("a#jump1").unwrap(), None);
        assert_eq!(memory.reads_of("connection:a#jump1"), 0);
        let mut keys = secrets.keys_of("a").unwrap();
        keys.sort();
        assert_eq!(keys, ["a", "a#ssh", "a#tls"]);
        secrets.delete_connection("a").unwrap();
        let left = memory.shared();
        assert_eq!(left.keys().collect::<Vec<_>>(), ["ab"]);
    }

    /// A save that stops halfway puts the old passwords back; when it can't, the error says so.
    #[tokio::test]
    async fn changes_are_undone_or_the_error_says_they_are_not() {
        let (memory, s) = secrets();
        s.set_password("old", "pw-1").unwrap();
        let set = |pw: &str| SecretChanges(vec![("old".into(), Some(pw.into())), ("new".into(), Some(pw.into()))]);
        let stopped = || DbError::config("no list").with_detail("why");
        let undo = s.change(set("pw-2")).await.unwrap();
        assert_eq!(memory.shared().len(), 2);
        let e = s.undo(undo, stopped()).await;
        assert_eq!((e.message.as_str(), e.code), ("no list", None));
        assert_eq!(memory.shared(), Passwords::from([("old".into(), "pw-1".into())]), "the new one is gone");
        let undo = s.change(set("pw-2")).await.unwrap();
        memory.refuse_writes.store(true, Ordering::SeqCst);
        let e = s.undo(undo, stopped()).await;
        assert_eq!(e.code.as_deref(), Some("PASSWORDS_MAY_DIFFER"));
        assert!(e.message.starts_with("no list") && e.message.len() > 20);
        assert!(!format!("{e:?}").contains("pw-"), "no password in an error");

        // Nobody gets those two until they are saved again, whole.
        memory.refuse_writes.store(false, Ordering::SeqCst);
        s.set_password("other", "pw-3").unwrap();
        let refused = |k: &str| s.get_password(k).is_err_and(|e| e.code.as_deref() == Some("PASSWORD_UNSURE"));
        assert!(refused("old") && refused("new") && !refused("other") && !refused("old#ssh"));
        let undo = s.change(set("pw-4")).await.unwrap();
        s.undo(undo, stopped()).await;
        assert!(refused("old"), "back to what may be wrong");
        s.change(set("pw-4")).await.unwrap();
        s.settle(&["old".into()]);
        assert!(!refused("old") && refused("new"));
        assert!(s.settle_deleted("new") && !s.settle_deleted("new") && !refused("new"));
    }
}
