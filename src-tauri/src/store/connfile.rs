//! Connection export / import files (`.dbconn`). See docs/architecture.md「连接的导出和导入」.
//!
//! One JSON object. Without passwords it is plain, and anyone can read host and user names:
//!
//! ```json
//! { "format": "db-client-connections", "version": 1,
//!   "exportedAt": "2026-12-10T08:00:00Z", "exportedBy": "DBCubby 0.1.0 (abc1234)",
//!   "connections": [{ "config": { …the connections.json entry… } }],
//!   "knownHosts": [{ "host": "bastion.corp", "port": 22, "key": "ssh-ed25519 AAAA…" }] }
//! ```
//!
//! With passwords everything except a small header is encrypted (host and user names are
//! sensitive too):
//!
//! ```json
//! { "format": "db-client-connections", "version": 1,
//!   "encryption": { "kdf": "argon2id", "memoryKiB": 65536, "iterations": 3, "parallelism": 4,
//!                   "salt": "…", "cipher": "aes-256-gcm", "nonce": "…", "check": "…" },
//!   "data": "…" }
//! ```
//!
//! `data` (base64) decrypts to the plain form's payload, where each connection also carries
//! `secrets`: `password`, `ssh`, `jump<N>`, `tls` (the secret store's slots, see
//! `connect::slot`). Argon2id(passphrase, salt) gives 48 bytes: the AES-256 key, then `check`,
//! which tells a wrong passphrase apart from a modified file. The header, serialized again,
//! is the AEAD's associated data, so changing any part of it fails too. The passphrase, the
//! derived bytes and the plaintext are wiped from memory after use.
//!
//! Private key, certificate and SQLite files are referenced by path only. `knownHosts` holds
//! the keys of the exported connections' SSH servers recorded in the app's own known_hosts
//! (never `~/.ssh/known_hosts`), so the new machine does not ask to confirm them again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use aes_gcm::aead::AeadInOut;
use aes_gcm::{Aes256Gcm, KeyInit};
use argon2::{Algorithm, Argon2, Params, Version};
use russh::keys::ssh_key::PublicKey;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::connect::slot;
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult, ErrorKind};
use crate::ssh::config::expand_tilde;
use crate::ssh::known_hosts::{HostKeyStatus, KnownHosts};
use crate::ssh::SshEnv;
use crate::store::config::{unchanged, ConfigStore, ConnectionConfig, Environment, Saving, SshAuth, SslMode};
use crate::store::secrets::Secrets;
use crate::store::virtual_relations::{ConnectionSets, VirtualRelations};

pub const FORMAT: &str = "db-client-connections";
pub const VERSION: u32 = 1;
pub const EXTENSION: &str = "dbconn";
pub const MIN_PASSPHRASE_CHARS: usize = 8;
/// Connection files are a few KiB; anything this big is not one.
pub const MAX_FILE_BYTES: u64 = 16 << 20;

const KDF: &str = "argon2id";
const CIPHER: &str = "aes-256-gcm";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const CHECK_LEN: usize = 16;
const TAG_LEN: usize = 16;

/// `DbError::code` values the UI acts on.
pub mod code {
    /// Not a connection file (or a broken one).
    pub const INVALID: &str = "CONN_FILE_INVALID";
    /// A format version (or cipher) this build does not know.
    pub const VERSION: &str = "CONN_FILE_VERSION";
    /// Encrypted: ask for the passphrase.
    pub const NEED_PASSPHRASE: &str = "CONN_FILE_NEED_PASSPHRASE";
    pub const BAD_PASSPHRASE: &str = "CONN_FILE_BAD_PASSPHRASE";
    /// Right passphrase, but the contents fail authentication.
    pub const TAMPERED: &str = "CONN_FILE_TAMPERED";
}

// ---------------------------------------------------------------------------------------
// Payload
// ---------------------------------------------------------------------------------------

/// Slot name → value (`password`, `ssh`, `jump<N>`, `tls`). Values are wiped when dropped.
#[derive(Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(transparent)]
pub struct SecretMap(pub BTreeMap<String, String>);

impl SecretMap {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl Drop for SecretMap {
    fn drop(&mut self) {
        for v in self.0.values_mut() {
            v.zeroize();
        }
    }
}

impl std::fmt::Debug for SecretMap {
    /// Slot names only: values never reach logs or panic messages.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

/// Secret store changes (`key → Some(value)` / `None` = remove). Values are wiped when dropped.
#[derive(Default)]
pub struct SecretChanges(pub Vec<(String, Option<String>)>);

impl SecretChanges {
    pub fn keys(&self) -> Vec<String> {
        self.0.iter().map(|(k, _)| k.clone()).collect()
    }
}

impl Drop for SecretChanges {
    fn drop(&mut self) {
        for (_, v) in &mut self.0 {
            if let Some(v) = v {
                v.zeroize();
            }
        }
    }
}

impl std::fmt::Debug for SecretChanges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(k, v)| (k, v.as_ref().map(|_| "…"))))
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub config: ConnectionConfig,
    #[serde(default, skip_serializing_if = "SecretMap::is_empty")]
    pub secrets: SecretMap,
    /// The connection's virtual relations by database, when the user chose to include them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub virtual_relations: ConnectionSets,
    /// The connection's notes by database (1.8.0), when the user chose to include them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub notes: crate::notes::store::ConnectionNotes,
}

/// An SSH server key from the app's own known_hosts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct HostKey {
    pub host: String,
    pub port: u16,
    /// OpenSSH public key, `type base64`.
    pub key: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Payload {
    #[serde(default)]
    pub exported_at: String,
    #[serde(default)]
    pub exported_by: String,
    #[serde(default)]
    pub connections: Vec<Entry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_hosts: Vec<HostKey>,
}

impl Payload {
    pub fn secret_count(&self) -> usize {
        self.connections.iter().map(|e| e.secrets.len()).sum()
    }
}

/// `<id>` → `password`, `<id>#ssh` → `ssh`, … (`None`: not a slot of this connection).
pub fn slot_name(id: &str, key: &str) -> Option<String> {
    if key == id {
        return Some("password".into());
    }
    key.strip_prefix(id)?
        .strip_prefix('#')
        .filter(|s| valid_slot(s))
        .map(str::to_owned)
}

/// The inverse of [`slot_name`] for the connection `id`.
pub fn slot_key(id: &str, name: &str) -> Option<String> {
    match name {
        "password" => Some(id.to_owned()),
        _ if valid_slot(name) => Some(format!("{id}#{name}")),
        _ => None,
    }
}

fn valid_slot(name: &str) -> bool {
    name == "ssh"
        || name == "tls"
        || name == "sentinel"
        || name
            .strip_prefix("jump")
            .is_some_and(|n| !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit()))
}

// ---------------------------------------------------------------------------------------
// Encryption
// ---------------------------------------------------------------------------------------

/// Argon2id parameters, written into the file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KdfParams {
    #[serde(rename = "memoryKiB")]
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
}

impl KdfParams {
    /// RFC 9106's recommendation for memory-constrained use: 64 MiB, 3 passes, 4 lanes
    /// (computed one after another here). About 0.1 s on Apple silicon, once per export / import.
    pub const DEFAULT: Self = Self {
        memory_kib: 64 * 1024,
        iterations: 3,
        parallelism: 4,
    };

    /// Unit tests only: still Argon2id, but instant.
    pub const FAST_FOR_TESTS: Self = Self {
        memory_kib: 64,
        iterations: 1,
        parallelism: 1,
    };

    /// Bounds for parameters read from a file (a crafted header must not take all memory).
    fn in_range(&self) -> bool {
        (1..=16).contains(&self.parallelism)
            && (1..=32).contains(&self.iterations)
            && self.memory_kib >= 8 * self.parallelism
            && self.memory_kib <= 1 << 20
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Encryption {
    kdf: String,
    #[serde(flatten)]
    params: KdfParams,
    salt: String,
    cipher: String,
    nonce: String,
    check: String,
}

/// The authenticated header (associated data of the AEAD).
#[derive(Serialize)]
struct Header<'a> {
    format: &'a str,
    version: u32,
    encryption: &'a Encryption,
}

#[derive(Serialize, Deserialize)]
struct EncryptedFile {
    format: String,
    version: u32,
    encryption: Encryption,
    data: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlainFile<'a> {
    format: &'a str,
    version: u32,
    #[serde(flatten)]
    payload: &'a Payload,
}

pub fn check_passphrase(passphrase: &str) -> DbResult<()> {
    if passphrase.chars().count() < MIN_PASSPHRASE_CHARS {
        return Err(DbError::config(tr!(
            STORE_EXPORT_PASSPHRASE_NEEDS_LEAST_MIN,
            MIN_PASSPHRASE_CHARS
        )));
    }
    Ok(())
}

fn b64(bytes: &[u8]) -> String {
    data_encoding::BASE64.encode(bytes)
}

fn random<const N: usize>() -> DbResult<[u8; N]> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out)
        .map_err(|e| DbError::internal(tr!(STORE_COULDNT_GET_RANDOM_BYTES_E, e)))?;
    Ok(out)
}

/// Argon2id(passphrase, salt) → key ‖ check value.
fn derive(
    passphrase: &[u8],
    salt: &[u8],
    kdf: KdfParams,
) -> DbResult<Zeroizing<[u8; KEY_LEN + CHECK_LEN]>> {
    let params = Params::new(
        kdf.memory_kib,
        kdf.iterations,
        kdf.parallelism,
        Some(KEY_LEN + CHECK_LEN),
    )
    .map_err(|e| invalid(tr!(STORE_INVALID_KEY_DERIVATION_PARAMETERS_E, e)))?;
    let mut out = Zeroizing::new([0u8; KEY_LEN + CHECK_LEN]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase, salt, out.as_mut())
        .map_err(|e| DbError::internal(tr!(STORE_KEY_DERIVATION_FAILED_E, e)))?;
    Ok(out)
}

fn cipher(derived: &[u8; KEY_LEN + CHECK_LEN]) -> Aes256Gcm {
    Aes256Gcm::new_from_slice(&derived[..KEY_LEN]).expect("32-byte key")
}

fn header_bytes(enc: &Encryption) -> DbResult<Vec<u8>> {
    Ok(serde_json::to_vec(&Header {
        format: FORMAT,
        version: VERSION,
        encryption: enc,
    })?)
}

/// Serializes into a buffer allocated once at its final size (plus `extra`), so no copy of
/// the plaintext is left behind in a freed, smaller buffer.
fn to_json_exact<T: Serialize>(value: &T, extra: usize) -> DbResult<Zeroizing<Vec<u8>>> {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value)?;
    let mut out = Zeroizing::new(Vec::with_capacity(count.0 + extra));
    serde_json::to_writer(&mut *out, value)?;
    Ok(out)
}

/// The file's bytes. `passphrase`: encrypt (required when the payload has secrets).
pub fn encode(payload: &Payload, passphrase: Option<&str>, kdf: KdfParams) -> DbResult<Vec<u8>> {
    let Some(passphrase) = passphrase else {
        if payload.secret_count() > 0 {
            return Err(DbError::internal(trs!(
                STORE_EXPORTS_PASSWORDS_MUST_ENCRYPTED
            )));
        }
        let file = PlainFile {
            format: FORMAT,
            version: VERSION,
            payload,
        };
        return Ok(serde_json::to_vec_pretty(&file)?);
    };
    check_passphrase(passphrase)?;
    let salt: [u8; SALT_LEN] = random()?;
    let nonce: [u8; NONCE_LEN] = random()?;
    let derived = derive(passphrase.as_bytes(), &salt, kdf)?;
    let encryption = Encryption {
        kdf: KDF.into(),
        params: kdf,
        salt: b64(&salt),
        cipher: CIPHER.into(),
        nonce: b64(&nonce),
        check: b64(&derived[KEY_LEN..]),
    };
    let aad = header_bytes(&encryption)?;
    let mut buffer = to_json_exact(payload, TAG_LEN)?;
    cipher(&derived)
        .encrypt_in_place(&nonce.into(), &aad, &mut *buffer)
        .map_err(|_| DbError::internal(trs!(STORE_ENCRYPTION_FAILED)))?;
    let file = EncryptedFile {
        format: FORMAT.into(),
        version: VERSION,
        encryption,
        data: b64(&buffer),
    };
    Ok(serde_json::to_vec_pretty(&file)?)
}

fn invalid(detail: impl Into<String>) -> DbError {
    DbError::config(trs!(STORE_ISNT_CONNECTION_FILE_EXPORTED_DB))
        .with_code(code::INVALID)
        .with_detail(detail)
}

fn tampered(detail: &str) -> DbError {
    DbError::config(trs!(STORE_FILE_WAS_CHANGED_DAMAGED_INTEGRITY))
        .with_code(code::TAMPERED)
        .with_detail(detail.to_owned())
        .with_hint(trs!(STORE_NO_CONNECTIONS_WERE_IMPORTED_EXPORT))
}

fn decode_b64(text: &str, what: &str, len: std::ops::RangeInclusive<usize>) -> DbResult<Vec<u8>> {
    let bytes = data_encoding::BASE64
        .decode(text.as_bytes())
        .map_err(|_| tampered(&tr!(STORE_WHAT_ISNT_VALID_BASE64, what)))?;
    if !len.contains(&bytes.len()) {
        return Err(tampered(&tr!(STORE_WHAT_HAS_WRONG_LENGTH, what)));
    }
    Ok(bytes)
}

/// Constant-time comparison (the check value must not leak through timing).
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A file read back.
#[derive(Debug)]
pub struct Decoded {
    pub payload: Payload,
    pub encrypted: bool,
}

/// Whether the file needs a passphrase, without decrypting (also checks format and version).
pub fn needs_passphrase(bytes: &[u8]) -> DbResult<bool> {
    let value = header_value(bytes)?;
    Ok(value.get("encryption").is_some_and(|e| !e.is_null()))
}

fn header_value(bytes: &[u8]) -> DbResult<serde_json::Value> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| invalid(tr!(STORE_NOT_JSON_E, e)))?;
    if value.get("format").and_then(|f| f.as_str()) != Some(FORMAT) {
        return Err(invalid(tr!(STORE_MISSING_FORMAT_FORMAT, FORMAT)));
    }
    let version = value
        .get("version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| invalid(trs!(STORE_MISSING_FORMAT_VERSION)))?;
    if version != u64::from(VERSION) {
        let e = DbError::config(tr!(
            STORE_UNKNOWN_FILE_FORMAT_VERSION_VERSION,
            version,
            VERSION
        ))
        .with_code(code::VERSION);
        return Err(if version > u64::from(VERSION) {
            e.with_hint(trs!(STORE_FILE_WAS_EXPORTED_NEWER_DB))
        } else {
            e
        });
    }
    Ok(value)
}

/// Reads a file. An encrypted file without `passphrase` fails with
/// [`code::NEED_PASSPHRASE`]; nothing is decrypted then.
pub fn decode(bytes: &[u8], passphrase: Option<&str>) -> DbResult<Decoded> {
    let value = header_value(bytes)?;
    if value.get("encryption").is_none_or(|e| e.is_null()) {
        let mut payload: Payload = serde_json::from_value(value)
            .map_err(|e| invalid(tr!(STORE_INVALID_CONTENT_FORMAT_E, e)))?;
        // A plain file never carries passwords; ignore any a hand edit put in.
        for entry in &mut payload.connections {
            entry.secrets = SecretMap::default();
        }
        return Ok(Decoded {
            payload,
            encrypted: false,
        });
    }
    let file: EncryptedFile = serde_json::from_value(value)
        .map_err(|e| invalid(tr!(STORE_INVALID_FILE_HEADER_FORMAT_E, e)))?;
    let enc = &file.encryption;
    if enc.kdf != KDF || enc.cipher != CIPHER {
        return Err(DbError::config(tr!(
            STORE_UNKNOWN_ENCRYPTION_METHOD_FILE_KDF,
            kdf = enc.kdf,
            cipher = enc.cipher
        ))
        .with_code(code::VERSION)
        .with_hint(trs!(STORE_FILE_MAY_HAVE_BEEN_EXPORTED)));
    }
    if !enc.params.in_range() {
        return Err(tampered(trs!(STORE_KEY_DERIVATION_PARAMETERS_FILE_HEADER)));
    }
    let salt = decode_b64(&enc.salt, "salt", SALT_LEN..=64)?;
    let nonce: [u8; NONCE_LEN] = decode_b64(&enc.nonce, "nonce", NONCE_LEN..=NONCE_LEN)?
        .try_into()
        .expect("length checked");
    let check = decode_b64(&enc.check, "check", CHECK_LEN..=CHECK_LEN)?;
    let data = decode_b64(&file.data, "data", TAG_LEN..=MAX_FILE_BYTES as usize)?;
    let Some(passphrase) = passphrase else {
        return Err(
            DbError::config(trs!(STORE_FILE_ENCRYPTED_ENTER_PASSPHRASE_SET))
                .with_code(code::NEED_PASSPHRASE),
        );
    };
    let derived = derive(passphrase.as_bytes(), &salt, enc.params)?;
    if !same_bytes(&derived[KEY_LEN..], &check) {
        return Err(DbError::config(trs!(STORE_WRONG_PASSPHRASE))
            .with_code(code::BAD_PASSPHRASE)
            .with_hint(trs!(STORE_PASSPHRASE_CASE_SENSITIVE_ONE_TYPED)));
    }
    let aad = header_bytes(enc)?;
    let mut buffer = Zeroizing::new(data);
    if cipher(&derived)
        .decrypt_in_place(&nonce.into(), &aad, &mut *buffer)
        .is_err()
    {
        return Err(tampered(trs!(STORE_PASSPHRASE_RIGHT_BUT_CONTENT_DIFFERS)));
    }
    let payload: Payload = serde_json::from_slice(&buffer)
        .map_err(|e| invalid(tr!(STORE_INVALID_CONTENT_FORMAT_AFTER_DECRYPTION, e)))?;
    Ok(Decoded {
        payload,
        encrypted: true,
    })
}

/// Reads and decodes a file from disk.
pub fn read_file(path: &Path, passphrase: Option<&str>) -> DbResult<Decoded> {
    let bytes = read_limited(path)?;
    decode(&bytes, passphrase)
}

pub fn read_limited(path: &Path) -> DbResult<Vec<u8>> {
    let meta = std::fs::metadata(path)
        .map_err(|e| DbError::config(tr!(STORE_CANT_OPEN_FILE_PATH_E, path = path.display(), e)))?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(invalid(tr!(
            STORE_FILE_TOO_LARGE_META_COUNT,
            meta_count = meta.len()
        )));
    }
    std::fs::read(path)
        .map_err(|e| DbError::config(tr!(STORE_CANT_READ_FILE_PATH_E, path = path.display(), e)))
}

/// Writes the file next to `path` first and renames it into place; readable by the user
/// only (even without passwords it names hosts and users).
pub fn write_file(path: &Path, bytes: &[u8]) -> DbResult<()> {
    use std::io::Write;
    let name = path
        .file_name()
        .ok_or_else(|| DbError::config(trs!(STORE_CHOOSE_FILE_SAVE)))?;
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| {
        let mut f = crate::platform::create_private(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        crate::platform::replace_file(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(DbError::internal(tr!(
            STORE_COULDNT_WRITE_PATH_E,
            path = path.display(),
            e
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------------------

/// The SSH servers (host, port) a profile's tunnel goes through, when the tunnel is on.
fn ssh_hosts(cfg: &ConnectionConfig) -> Vec<(String, u16)> {
    cfg.ssh_tunnel()
        .map(|ssh| {
            ssh.hops()
                .map(|h| {
                    (
                        h.host.trim().to_owned(),
                        h.port.filter(|p| *p > 0).unwrap_or(22),
                    )
                })
                .filter(|(h, _)| !h.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Builds the payload for `configs`. `secrets`: include what the store holds for them (the
/// database password when saved, SSH and TLS secrets); passwords typed for this run only are
/// not in the store and are not exported.
pub fn collect(
    configs: &[ConnectionConfig],
    secrets: Option<&Secrets>,
    virtual_relations: Option<&VirtualRelations>,
    known_hosts: &KnownHosts,
    exported_by: &str,
) -> DbResult<Payload> {
    let mut connections = Vec::with_capacity(configs.len());
    for cfg in configs {
        let mut map = SecretMap::default();
        if let Some(store) = secrets {
            let wanted = slot::wanted(cfg);
            if !wanted.is_empty() {
                // `get_password` also moves a password saved by an older version.
                if wanted.contains(&cfg.id) {
                    if let Some(pw) = store.get_password(&cfg.id)? {
                        map.0.insert("password".into(), pw);
                    }
                }
                for key in store.keys_of(&cfg.id)? {
                    if key == cfg.id || !wanted.contains(&key) {
                        continue;
                    }
                    if let (Some(name), Some(value)) =
                        (slot_name(&cfg.id, &key), store.get_password(&key)?)
                    {
                        map.0.insert(name, value);
                    }
                }
            }
        }
        connections.push(Entry {
            config: cfg.clone(),
            secrets: map,
            virtual_relations: virtual_relations
                .map(|v| v.of_connection(&cfg.id))
                .unwrap_or_default(),
            notes: Default::default(),
        });
    }
    let mut host_keys: Vec<HostKey> = Vec::new();
    for cfg in configs {
        for (host, port) in ssh_hosts(cfg) {
            for mut key in known_hosts.app_keys(&host, port) {
                key.set_comment("");
                let Ok(text) = key.to_openssh() else { continue };
                let hk = HostKey {
                    host: host.clone(),
                    port,
                    key: text.trim().to_owned(),
                };
                if !host_keys.contains(&hk) {
                    host_keys.push(hk);
                }
            }
        }
    }
    Ok(Payload {
        exported_at: mongodb::bson::DateTime::now()
            .try_to_rfc3339_string()
            .unwrap_or_default(),
        exported_by: exported_by.to_owned(),
        connections,
        known_hosts: host_keys,
    })
}

// ---------------------------------------------------------------------------------------
// Files that must exist on this machine
// ---------------------------------------------------------------------------------------

/// A file a profile refers to that is not on this machine.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MissingFile {
    /// Which file, for people: "SQLite 数据库文件", "SSH 私钥（bastion）", "CA 证书"…
    pub what: String,
    pub path: String,
    /// `path` for display: this user's home as `~` (another account's home stays as it is,
    /// so `/Users/old-mac/.ssh/key` is not mistaken for `~/.ssh/key`).
    pub display: String,
    /// Where it is set in the connection dialog: `general`, `ssh` or `ssl`.
    pub tab: &'static str,
}

/// `/Users/<me>/x` → `~/x` for display (`C:\Users\<me>\x` → `%USERPROFILE%\x`); other paths
/// (another account's home too) unchanged.
pub fn display_path(p: &str) -> String {
    let home = crate::ssh::config::home().display().to_string();
    if crate::platform::WINDOWS {
        let home = home.trim_end_matches('\\');
        return match (p.get(..home.len()), p.get(home.len()..)) {
            (Some(h), Some(rest)) if !home.is_empty() && h.eq_ignore_ascii_case(home) && (rest.is_empty() || rest.starts_with('\\')) => {
                format!("%USERPROFILE%{rest}")
            }
            _ => p.to_owned(),
        };
    }
    let home = home.trim_end_matches('/');
    match p.strip_prefix(home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => p.to_owned(),
    }
}

/// Files of `cfg` (SQLite database, SSH private keys, TLS certificates and keys in use) that
/// do not exist here.
pub fn missing_files(cfg: &ConnectionConfig) -> Vec<MissingFile> {
    let mut out = Vec::new();
    let mut check = |what: String, path: &Option<String>, tab: &'static str| {
        if let Some(p) = path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            if !Path::new(&expand_tilde(p)).exists() {
                out.push(MissingFile {
                    what,
                    path: p.to_owned(),
                    display: display_path(p),
                    tab,
                });
            }
        }
    };
    if cfg.kind == DbKind::Sqlite {
        check(
            trs!(STORE_SQLITE_DATABASE_FILE).into(),
            &cfg.file_path,
            "general",
        );
        return out;
    }
    if let Some(ssh) = cfg.ssh_tunnel() {
        let hops: Vec<_> = ssh.hops().collect();
        let last = hops.len() - 1;
        for (i, hop) in hops.into_iter().enumerate() {
            if hop.auth == SshAuth::Key {
                let role = if i == last {
                    "SSH"
                } else {
                    trs!(STORE_JUMP_HOST)
                };
                check(
                    tr!(STORE_ROLE_PRIVATE_KEY_HOST, role, host = hop.host.trim()),
                    &hop.key_file,
                    "ssh",
                );
            }
        }
    }
    if cfg.ssl_mode != Some(SslMode::Disable) {
        if let Some(tls) = &cfg.tls {
            check(trs!(STORE_CA_CERTIFICATE).into(), &tls.ca_file, "ssl");
            check(trs!(STORE_CLIENT_CERTIFICATE).into(), &tls.cert_file, "ssl");
            check(trs!(STORE_CLIENT_PRIVATE_KEY).into(), &tls.key_file, "ssl");
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Import: preview
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Conflict {
    /// Same id (the same connection exported earlier) rather than only the same name.
    pub same_id: bool,
    pub existing_id: String,
    pub existing_name: String,
    /// The settings are identical (overwriting changes nothing but the stored passwords).
    pub identical: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewItem {
    pub index: usize,
    pub id: String,
    pub name: String,
    pub kind: DbKind,
    pub environment: Environment,
    pub color: Option<String>,
    /// `user@host:port/db`, the SQLite file, or the MongoDB connection string (no password).
    pub target: String,
    /// The SSH chain, `user@host:port → …`, when the tunnel is on.
    pub via_ssh: Option<String>,
    /// How many passwords / passphrases the file has for it.
    pub secrets: usize,
    /// How many virtual relations (ER diagram) the file has for it.
    pub virtual_relations: usize,
    /// How many noted tables, terms and examples (1.8.0) the file has for it.
    pub notes: usize,
    pub conflict: Option<Conflict>,
    /// The name "keep both" gives it.
    pub keep_both_name: String,
    pub missing: Vec<MissingFile>,
}

fn target_text(cfg: &ConnectionConfig) -> String {
    if cfg.kind == DbKind::Sqlite {
        return display_path(cfg.file_path.as_deref().unwrap_or_default());
    }
    if let Some(uri) = cfg.uri.as_deref().filter(|u| !u.is_empty()) {
        return uri.to_owned();
    }
    let user = cfg.user.as_deref().map(str::trim).filter(|u| !u.is_empty());
    if let Some(topo) = cfg.redis_topology() {
        // Cluster seeds or sentinels as typed, the master after a slash (like a
        // `redis-sentinel://` address): host and port are not used.
        let nodes: Vec<&str> = topo
            .nodes
            .iter()
            .flat_map(|n| n.split([',', '\n', ' ']))
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .collect();
        let master = topo
            .master_name
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty() && topo.mode == crate::store::config::RedisMode::Sentinel);
        return format!(
            "{}{}{}",
            user.map(|u| format!("{u}@")).unwrap_or_default(),
            nodes.join(","),
            master.map(|m| format!("/{m}")).unwrap_or_default()
        );
    }
    let host = cfg.host.as_deref().unwrap_or("").trim();
    let port = cfg
        .port
        .unwrap_or_else(|| crate::connect::default_port(cfg.kind));
    let db = cfg
        .database
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty());
    format!(
        "{}{host}:{port}{}",
        user.map(|u| format!("{u}@")).unwrap_or_default(),
        db.map(|d| format!("/{d}")).unwrap_or_default()
    )
}

fn ssh_text(cfg: &ConnectionConfig) -> Option<String> {
    let ssh = cfg.ssh_tunnel()?;
    Some(
        ssh.hops()
            .map(|h| {
                let user = h.user.trim();
                let port = h.port.filter(|p| *p > 0).unwrap_or(22);
                if user.is_empty() {
                    format!("{}:{port}", h.host.trim())
                } else {
                    format!("{user}@{}:{port}", h.host.trim())
                }
            })
            .collect::<Vec<_>>()
            .join(" → "),
    )
}

/// `name (2)`, `name (3)`… the first one not in `taken`.
pub fn unique_name(name: &str, taken: &HashSet<String>) -> String {
    (2..)
        .map(|n| format!("{name} ({n})"))
        .find(|candidate| !taken.contains(candidate))
        .expect("some number is free")
}

fn find_conflict<'a>(
    cfg: &ConnectionConfig,
    existing: &'a [ConnectionConfig],
) -> Option<(&'a ConnectionConfig, bool)> {
    if let Some(c) = existing
        .iter()
        .find(|c| !cfg.id.is_empty() && c.id == cfg.id)
    {
        return Some((c, true));
    }
    existing
        .iter()
        .find(|c| c.name == cfg.name)
        .map(|c| (c, false))
}

pub fn preview(payload: &Payload, existing: &[ConnectionConfig]) -> Vec<PreviewItem> {
    let mut taken: HashSet<String> = existing.iter().map(|c| c.name.clone()).collect();
    taken.extend(payload.connections.iter().map(|e| e.config.name.clone()));
    payload
        .connections
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let cfg = &entry.config;
            let conflict = find_conflict(cfg, existing).map(|(c, same_id)| Conflict {
                same_id,
                existing_id: c.id.clone(),
                existing_name: c.name.clone(),
                identical: same_id && c == cfg,
            });
            PreviewItem {
                index,
                id: cfg.id.clone(),
                name: cfg.name.clone(),
                kind: cfg.kind,
                environment: cfg.environment,
                color: cfg.color.clone(),
                target: target_text(cfg),
                via_ssh: ssh_text(cfg),
                secrets: entry.secrets.len(),
                virtual_relations: entry
                    .virtual_relations
                    .values()
                    .map(|s| s.relations.len())
                    .sum(),
                notes: entry
                    .notes
                    .values()
                    .map(|n| n.tables.len() + n.terms.len() + n.examples.len())
                    .sum(),
                keep_both_name: unique_name(&cfg.name, &taken),
                conflict,
                missing: missing_files(cfg),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// Import: plan and apply
// ---------------------------------------------------------------------------------------

/// What to do with a connection that has the same id or name as one already here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Choice {
    Skip,
    /// Replace the existing connection's settings (and its stored passwords when the file
    /// has them). Keeps the existing id, so favorites and layouts still point at it.
    Overwrite,
    /// Import as a new connection named `name (2)`; a new id if the id was taken.
    KeepBoth,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Renamed {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub added: Vec<String>,
    pub overwritten: Vec<String>,
    pub renamed: Vec<Renamed>,
    pub skipped: Vec<String>,
    /// Passwords and passphrases written to the secret store.
    pub secrets: usize,
    pub host_keys_added: usize,
    /// `host:port` whose key here differs from the file's (kept as it is here, not imported).
    pub host_keys_conflicting: Vec<String>,
    /// Imported connections that refer to files missing on this machine.
    pub with_missing_files: Vec<String>,
    /// Virtual relations added to the imported connections.
    pub virtual_relations: usize,
    /// Noted tables, terms and examples added to the imported connections (1.8.0).
    pub notes: usize,
    /// The connections were imported but writing their notes failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes_error: Option<String>,
    /// The connections and their passwords were imported, these parts weren't and neither could
    /// be taken back.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incomplete: Vec<String>,
}

/// Everything an import writes, computed before anything is written.
#[derive(Debug)]
pub struct Plan {
    /// The whole connection list afterwards.
    pub next: Vec<ConnectionConfig>,
    pub secret_changes: SecretChanges,
    pub host_keys: Vec<(String, u16, PublicKey)>,
    /// Virtual relations to merge in, by the id the connection gets here.
    pub virtual_relations: Vec<(String, ConnectionSets)>,
    /// Notes to merge in, by the id the connection gets here.
    pub notes: Vec<(String, crate::notes::store::ConnectionNotes)>,
    /// Existing connections whose settings were replaced (open ones must reconnect).
    pub replaced: Vec<String>,
    pub report: ImportReport,
}

fn usable_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.contains('#') && !id.chars().any(char::is_control)
}

/// Works out the import. `stored_keys(id)`: the secret store's keys of an existing
/// connection (only asked for connections being overwritten). `encrypted`: the file carries
/// the passwords, so an overwritten connection's stored secrets become exactly the file's;
/// from a plain file the ones still in use are kept.
pub fn plan(
    payload: &Payload,
    encrypted: bool,
    existing: &[ConnectionConfig],
    choices: &HashMap<usize, Choice>,
    stored_keys: &mut dyn FnMut(&str) -> DbResult<Vec<String>>,
    known_hosts: &KnownHosts,
) -> DbResult<Plan> {
    let mut next = existing.to_vec();
    let mut changes = SecretChanges::default();
    let mut report = ImportReport::default();
    let mut replaced = Vec::new();
    let mut taken_names: HashSet<String> = existing.iter().map(|c| c.name.clone()).collect();
    taken_names.extend(payload.connections.iter().map(|e| e.config.name.clone()));
    let mut taken_ids: HashSet<String> = existing.iter().map(|c| c.id.clone()).collect();
    let mut imported_hosts: HashSet<(String, u16)> = HashSet::new();
    let mut vrels: Vec<(String, ConnectionSets)> = Vec::new();
    let mut notes: Vec<(String, crate::notes::store::ConnectionNotes)> = Vec::new();

    for (index, entry) in payload.connections.iter().enumerate() {
        let mut cfg = entry.config.clone();
        if cfg.name.trim().is_empty() {
            return Err(invalid(tr!(
                STORE_CONNECTION_NUMBER_HAS_NO_NAME,
                number = index + 1
            )));
        }
        let conflict = find_conflict(&cfg, existing).map(|(c, _)| c.clone());
        let choice = conflict
            .as_ref()
            .map(|_| choices.get(&index).copied().unwrap_or(Choice::Skip));
        let mut overwrite_of: Option<ConnectionConfig> = None;
        match (choice, &conflict) {
            (Some(Choice::Skip), _) => {
                report.skipped.push(cfg.name.clone());
                continue;
            }
            (Some(Choice::Overwrite), Some(old)) => {
                cfg.id = old.id.clone();
                overwrite_of = Some(old.clone());
            }
            (Some(Choice::KeepBoth), _) => {
                if !usable_id(&cfg.id) || taken_ids.contains(&cfg.id) {
                    cfg.id = uuid::Uuid::new_v4().to_string();
                }
                if taken_names_existing(existing, &cfg.name) {
                    let to = unique_name(&cfg.name, &taken_names);
                    report.renamed.push(Renamed {
                        from: cfg.name.clone(),
                        to: to.clone(),
                    });
                    cfg.name = to;
                }
            }
            _ => {
                // New: keep the original id unless it is unusable or appears twice in the file.
                if !usable_id(&cfg.id) || taken_ids.contains(&cfg.id) {
                    cfg.id = uuid::Uuid::new_v4().to_string();
                }
            }
        }
        taken_names.insert(cfg.name.clone());
        taken_ids.insert(cfg.id.clone());

        // Secrets of the connection as imported.
        let wanted = slot::wanted(&cfg);
        let mut set_keys: Vec<String> = Vec::new();
        for (name, value) in &entry.secrets.0 {
            if let Some(key) = slot_key(&cfg.id, name).filter(|k| wanted.contains(k)) {
                changes.0.push((key.clone(), Some(value.clone())));
                set_keys.push(key);
                report.secrets += 1;
            }
        }
        if let Some(old) = &overwrite_of {
            let stored = if slot::wanted(old).is_empty() && wanted.is_empty() {
                Vec::new()
            } else {
                stored_keys(&old.id)?
            };
            for key in stored {
                // The agent's own account (1.7.0) belongs to this app, not to the file.
                let keep = (!encrypted && wanted.contains(&key)) || key.ends_with("#agent");
                if !set_keys.contains(&key) && !keep {
                    changes.0.push((key, None));
                }
            }
            if *old != cfg {
                replaced.push(cfg.id.clone());
            }
            let pos = next
                .iter()
                .position(|c| c.id == old.id)
                .expect("existing connection");
            report.overwritten.push(cfg.name.clone());
            next[pos] = cfg.clone();
        } else {
            report.added.push(cfg.name.clone());
            next.push(cfg.clone());
        }
        if !missing_files(&cfg).is_empty() {
            report.with_missing_files.push(cfg.name.clone());
        }
        imported_hosts.extend(ssh_hosts(&cfg));
        if !entry.virtual_relations.is_empty() {
            vrels.push((cfg.id.clone(), entry.virtual_relations.clone()));
        }
        if !entry.notes.is_empty() {
            notes.push((cfg.id.clone(), entry.notes.clone()));
        }
    }

    // SSH server keys of the imported connections: add the ones this machine does not know;
    // never replace or add to a different recorded key.
    let mut host_keys: Vec<(String, u16, PublicKey)> = Vec::new();
    for hk in &payload.known_hosts {
        if !imported_hosts.contains(&(hk.host.clone(), hk.port)) {
            continue;
        }
        let Ok(key) = PublicKey::from_openssh(&hk.key) else {
            continue;
        };
        match known_hosts.check(&hk.host, hk.port, &key) {
            HostKeyStatus::Known(_) => {}
            HostKeyStatus::Unknown { .. } => {
                if !host_keys.iter().any(|(h, p, k)| {
                    *h == hk.host && *p == hk.port && k.key_data() == key.key_data()
                }) {
                    host_keys.push((hk.host.clone(), hk.port, key));
                }
            }
            HostKeyStatus::Changed { .. } | HostKeyStatus::Revoked(_) => {
                let name = crate::ssh::known_hosts::host_port(&hk.host, hk.port);
                if !report.host_keys_conflicting.contains(&name) {
                    report.host_keys_conflicting.push(name);
                }
            }
        }
    }
    report.host_keys_added = host_keys.len();
    Ok(Plan {
        next,
        secret_changes: changes,
        host_keys,
        virtual_relations: vrels,
        notes,
        replaced,
        report,
    })
}

fn taken_names_existing(existing: &[ConnectionConfig], name: &str) -> bool {
    existing.iter().any(|c| c.name == name)
}

/// Writes a plan: secrets (one write), then the connection list, then the SSH host keys.
/// When a step fails the earlier ones are undone, so either everything is imported or
/// nothing is; when the list can't go back, the connections stay with their new passwords and the
/// report says what is missing ([`ImportReport::incomplete`]). `expected`: the connection list the plan was made from. `forget`: told, still
/// within the save, each connection whose settings were replaced, to forget the password typed
/// for the old ones.
pub async fn apply(
    plan: Plan,
    expected: &[ConnectionConfig],
    store: &ConfigStore,
    secrets: &Secrets,
    ssh: &Arc<SshEnv>,
    virtual_relations: Option<&VirtualRelations>,
    forget: &(dyn Fn(&str) + Sync),
) -> DbResult<ImportReport> {
    let Plan {
        next,
        secret_changes,
        host_keys,
        virtual_relations: vrels,
        replaced,
        mut report,
        ..
    } = plan;

    // Secrets, list and the rest are one save: nobody connects with half of it, and the hooks
    // are told at the end.
    let save = store.saving().await;
    let keys = secret_changes.keys();
    let r = write(&save, next, expected, secret_changes, &host_keys, secrets, ssh, virtual_relations, &vrels, &mut report).await;
    if r.is_ok() {
        secrets.settle(&keys);
        replaced.iter().for_each(|id| forget(id));
    }
    save.finish().await;
    r.map(|()| report)
}

#[allow(clippy::too_many_arguments)] // the parts of one plan
async fn write(
    save: &Saving<'_>,
    next: Vec<ConnectionConfig>,
    expected: &[ConnectionConfig],
    secret_changes: SecretChanges,
    host_keys: &[(String, u16, PublicKey)],
    secrets: &Secrets,
    ssh: &Arc<SshEnv>,
    virtual_relations: Option<&VirtualRelations>,
    vrels: &[(String, ConnectionSets)],
    report: &mut ImportReport,
) -> DbResult<()> {
    unchanged(save, expected)?;

    // 1. Secrets: one write of the keychain item (or the development file).
    let undo = secrets.change(secret_changes).await?;

    // 2. The connection list.
    if let Err(e) = save.write(next).await {
        return Err(secrets.undo(undo, e).await);
    }

    // 3. Virtual relations of the imported connections (app data, never the database).
    let mut vrel_undo = None;
    if let (Some(store_v), false) = (virtual_relations, vrels.is_empty()) {
        match store_v.import(vrels) {
            Ok((snapshot, n)) => {
                report.virtual_relations = n;
                vrel_undo = Some(snapshot);
            }
            Err(e) => {
                let e = DbError::internal(tr!(
                    STORE_COULDNT_WRITE_VIRTUAL_RELATIONS_MESSAGE,
                    message = e.message
                ));
                match save.write(expected.to_vec()).await {
                    Ok(()) => return Err(secrets.undo(undo, e).await),
                    Err(u) => report.incomplete.push(stays(&e, &u)),
                }
            }
        }
    }

    // 4. SSH host keys of the imported connections (the app's own known_hosts).
    if !host_keys.is_empty() {
        let env = ssh.clone();
        let host_keys = host_keys.to_vec();
        let written =
            crate::i18n::spawn_blocking(move || env.known_hosts.add_all(&host_keys)).await?;
        if let Err(e) = written {
            let e = DbError::internal(tr!(
                STORE_COULDNT_WRITE_TRUSTED_HOSTS_APP,
                app_file = ssh.known_hosts.app_file.display(),
                e
            ));
            report.host_keys_added = 0;
            // Already kept above, or kept now.
            if !report.incomplete.is_empty() {
                report.incomplete.push(stays_text(&e));
                return Ok(());
            }
            if let Err(u) = save.write(expected.to_vec()).await {
                report.incomplete.push(stays(&e, &u));
                return Ok(());
            }
            let e = match (virtual_relations, vrel_undo) {
                (Some(v), Some(snapshot)) => match v.restore(snapshot) {
                    Ok(()) => e,
                    Err(u) => rollback_failed(e, &u.message),
                },
                _ => e,
            };
            return Err(secrets.undo(undo, e).await);
        }
    }
    Ok(())
}

/// `e` stopped a part of the import, and the list can't go back (`why`). Then the passwords don't
/// either: a connection never has the file's host and the password of before.
fn stays(e: &DbError, why: &DbError) -> String {
    eprintln!("db-client: undoing a failed connection import failed too: {}", why.message);
    stays_text(e)
}

fn stays_text(e: &DbError) -> String {
    tr!(STORE_IMPORTED_WITHOUT, message = e.message)
}

fn rollback_failed(e: DbError, why: &str) -> DbError {
    eprintln!("db-client: undoing a failed connection import failed too: {why}");
    let detail = tr!(STORE_UNDOING_WHAT_WAS_ALREADY_WRITTEN, why);
    DbError::new(ErrorKind::Internal, e.message.clone()).with_detail(match e.detail {
        Some(d) => format!("{d}\n{detail}"),
        None => detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::config::{SshConfig, SshHop, TlsFiles};
    use std::path::PathBuf;

    const ED1: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKLzhAbzlXQ7Xrjgq5ie40qlIKLSIY6dWR4apj61MWCZ";
    const ED2: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJxGKsO8Wr/L1XnItlQtR4LaV5u9vxnkYnaT7vrMhiFw";
    const PASS: &str = "correct horse 电池";

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            let d =
                std::env::temp_dir().join(format!("db-client-connfile-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn cfg(id: &str, name: &str, kind: DbKind) -> ConnectionConfig {
        ConnectionConfig {
            id: id.into(),
            name: name.into(),
            kind,
            color: Some("blue".into()),
            environment: Environment::Prod,
            host: Some("db.internal.example".into()),
            port: Some(5432),
            user: Some("alice".into()),
            database: Some("sales".into()),
            ssl_mode: None,
            save_password: kind != DbKind::Sqlite,
            show_system_databases: false,
            file_path: (kind == DbKind::Sqlite)
                .then(|| "/nonexistent/db-client/sample.sqlite".into()),
            uri: None,
            auth_source: None,
            key_separator: None,
            ssh: None,
            tls: None,
            connect_timeout_secs: None,
            manual_commit: None,
            transaction_pool: None,
            redis: None,
        }
    }

    fn with_ssh(mut c: ConnectionConfig, key_file: Option<&str>) -> ConnectionConfig {
        c.ssh = Some(SshConfig {
            enabled: true,
            server: SshHop {
                host: "bastion.example".into(),
                port: Some(2222),
                user: "tunnel".into(),
                auth: if key_file.is_some() {
                    SshAuth::Key
                } else {
                    SshAuth::Password
                },
                key_file: key_file.map(Into::into),
            },
            jumps: vec![SshHop {
                host: "jump.example".into(),
                port: None,
                user: "me".into(),
                auth: SshAuth::Password,
                key_file: None,
            }],
            alias: None,
            keepalive_secs: None,
        });
        c
    }

    fn secrets(pairs: &[(&str, &str)]) -> SecretMap {
        SecretMap(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    fn vrels() -> ConnectionSets {
        use crate::er::model::TableKey;
        use crate::store::virtual_relations::{VirtualRelation, VirtualSet};
        let rel = VirtualRelation {
            id: "v:1".into(),
            from: TableKey::new(Some("public"), "orders"),
            from_columns: vec!["user_id".into()],
            to: TableKey::new(Some("public"), "users"),
            to_columns: vec!["id".into()],
            note: "下单的用户".into(),
            created_at: 1,
            updated_at: 1,
        };
        ConnectionSets::from([(
            "shop".to_owned(),
            VirtualSet {
                relations: vec![rel],
                dismissed: vec![],
            },
        )])
    }

    fn payload() -> Payload {
        Payload {
            exported_at: "2026-12-10T08:00:00Z".into(),
            exported_by: "DBCubby test".into(),
            connections: vec![
                Entry {
                    config: with_ssh(cfg("pg-1", "生产 PG", DbKind::Postgres), None),
                    secrets: secrets(&[
                        ("password", "pg pw ✓"),
                        ("ssh", "tunnelpw"),
                        ("jump0", "jumppw"),
                    ]),
                    virtual_relations: vrels(),
                    notes: Default::default(),
                },
                Entry {
                    config: cfg("lite-1", "样例", DbKind::Sqlite),
                    secrets: SecretMap::default(),
                    virtual_relations: Default::default(),
                    notes: Default::default(),
                },
            ],
            known_hosts: vec![HostKey {
                host: "bastion.example".into(),
                port: 2222,
                key: ED1.into(),
            }],
        }
    }

    fn known_hosts(dir: &Path) -> KnownHosts {
        KnownHosts {
            read_only: vec![],
            app_file: dir.join("known_hosts"),
        }
    }

    fn code_of(e: &DbError) -> &str {
        e.code.as_deref().unwrap_or("")
    }

    /// `exportedBy` is only shown: files from the app's old name (up to 1.15.0) open the same.
    #[test]
    fn files_exported_under_the_old_name() {
        let mut p = payload();
        p.exported_by = "DB Client 1.15.0 (1e621f8)".into();
        for pass in [None, Some(PASS)] {
            let mut q = p.clone();
            if pass.is_none() {
                q.connections.iter_mut().for_each(|c| c.secrets = SecretMap::default());
            }
            let back = decode(&encode(&q, pass, KdfParams::FAST_FOR_TESTS).unwrap(), pass).unwrap();
            assert_eq!(back.payload, q);
        }
    }

    #[test]
    fn encrypted_round_trip() {
        let p = payload();
        let bytes = encode(&p, Some(PASS), KdfParams::FAST_FOR_TESTS).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        // Only the small header is readable: no host, user, name or password.
        for secret in [
            "db.internal.example",
            "alice",
            "bastion",
            "生产",
            "pg pw",
            "tunnelpw",
            "ssh-ed25519",
        ] {
            assert!(!text.contains(secret), "{secret} visible in {text}");
        }
        let header: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(header["format"], FORMAT);
        assert_eq!(header["version"], 1);
        assert_eq!(header["encryption"]["kdf"], "argon2id");
        assert_eq!(header["encryption"]["memoryKiB"], 64);
        assert!(needs_passphrase(&bytes).unwrap());

        let back = decode(&bytes, Some(PASS)).unwrap();
        assert!(back.encrypted);
        assert_eq!(back.payload, p);
        // A fresh salt and nonce every time.
        assert_ne!(
            bytes,
            encode(&p, Some(PASS), KdfParams::FAST_FOR_TESTS).unwrap()
        );
    }

    #[test]
    fn default_parameters_are_strong_and_accepted() {
        let k = KdfParams::DEFAULT;
        assert!(k.memory_kib >= 64 * 1024 && k.iterations >= 3 && k.in_range());
        assert!(!KdfParams {
            memory_kib: 4 << 20,
            ..k
        }
        .in_range());
        assert!(!KdfParams { iterations: 0, ..k }.in_range());
    }

    #[test]
    fn wrong_passphrase_missing_passphrase() {
        let bytes = encode(&payload(), Some(PASS), KdfParams::FAST_FOR_TESTS).unwrap();
        assert_eq!(
            code_of(&decode(&bytes, None).unwrap_err()),
            code::NEED_PASSPHRASE
        );
        assert_eq!(
            code_of(&decode(&bytes, Some("correct horse 电")).unwrap_err()),
            code::BAD_PASSPHRASE
        );
        assert_eq!(
            code_of(&decode(&bytes, Some("")).unwrap_err()),
            code::BAD_PASSPHRASE
        );
    }

    fn edit(bytes: &[u8], f: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
        let mut v: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        f(&mut v);
        serde_json::to_vec(&v).unwrap()
    }

    #[test]
    fn modified_files_are_refused() {
        let bytes = encode(&payload(), Some(PASS), KdfParams::FAST_FOR_TESTS).unwrap();
        // One bit of the ciphertext.
        let flipped = edit(&bytes, |v| {
            let mut data = data_encoding::BASE64
                .decode(v["data"].as_str().unwrap().as_bytes())
                .unwrap();
            data[3] ^= 1;
            v["data"] = data_encoding::BASE64.encode(&data).into();
        });
        let e = decode(&flipped, Some(PASS)).unwrap_err();
        assert_eq!(code_of(&e), code::TAMPERED, "{e:?}");
        // Cut short.
        let cut = edit(&bytes, |v| {
            let data = data_encoding::BASE64
                .decode(v["data"].as_str().unwrap().as_bytes())
                .unwrap();
            v["data"] = data_encoding::BASE64.encode(&data[..data.len() - 1]).into();
        });
        assert_eq!(
            code_of(&decode(&cut, Some(PASS)).unwrap_err()),
            code::TAMPERED
        );
        // The header is authenticated: another nonce fails even with the right passphrase.
        let nonce = edit(&bytes, |v| {
            v["encryption"]["nonce"] = data_encoding::BASE64.encode(&[7u8; 12]).into()
        });
        assert_eq!(
            code_of(&decode(&nonce, Some(PASS)).unwrap_err()),
            code::TAMPERED
        );
        // KDF parameters or salt changed: the derived key differs (reads as a wrong passphrase).
        let iters = edit(&bytes, |v| v["encryption"]["iterations"] = 2.into());
        assert_eq!(
            code_of(&decode(&iters, Some(PASS)).unwrap_err()),
            code::BAD_PASSPHRASE
        );
        let huge = edit(&bytes, |v| {
            v["encryption"]["memoryKiB"] = (8u64 << 20).into()
        });
        assert_eq!(
            code_of(&decode(&huge, Some(PASS)).unwrap_err()),
            code::TAMPERED
        );
        // Not base64 / wrong lengths.
        let salt = edit(&bytes, |v| v["encryption"]["salt"] = "***".into());
        assert_eq!(
            code_of(&decode(&salt, Some(PASS)).unwrap_err()),
            code::TAMPERED
        );
    }

    #[test]
    fn unknown_versions_and_other_files() {
        let bytes = encode(&payload(), Some(PASS), KdfParams::FAST_FOR_TESTS).unwrap();
        let newer = edit(&bytes, |v| v["version"] = 2.into());
        let e = decode(&newer, Some(PASS)).unwrap_err();
        assert_eq!(code_of(&e), code::VERSION);
        assert!(e.hint.unwrap().contains("更新"));
        assert_eq!(
            code_of(&decode(&edit(&bytes, |v| v["version"] = 0.into()), None).unwrap_err()),
            code::VERSION
        );
        assert_eq!(
            code_of(&decode(&edit(&bytes, |v| v["version"] = "1".into()), None).unwrap_err()),
            code::INVALID
        );
        let cipher = edit(&bytes, |v| v["encryption"]["cipher"] = "rot13".into());
        assert_eq!(
            code_of(&decode(&cipher, Some(PASS)).unwrap_err()),
            code::VERSION
        );
        assert_eq!(
            code_of(&decode(b"{\"format\":\"something-else\",\"version\":1}", None).unwrap_err()),
            code::INVALID
        );
        assert_eq!(
            code_of(&decode(b"not json at all", None).unwrap_err()),
            code::INVALID
        );
        assert_eq!(code_of(&decode(b"[1,2]", None).unwrap_err()), code::INVALID);
    }

    #[test]
    fn passphrase_needs_eight_characters() {
        assert!(encode(&payload(), Some("1234567"), KdfParams::FAST_FOR_TESTS).is_err());
        // Characters, not bytes.
        assert!(encode(
            &payload(),
            Some("口令口令口令口"),
            KdfParams::FAST_FOR_TESTS
        )
        .is_err());
        assert!(encode(
            &payload(),
            Some("口令口令口令口令"),
            KdfParams::FAST_FOR_TESTS
        )
        .is_ok());
    }

    #[test]
    fn plain_export() {
        let mut p = payload();
        // A plain export refuses to carry secrets.
        let with_secrets = p.clone();
        assert!(encode(&p, None, KdfParams::FAST_FOR_TESTS).is_err());
        for e in &mut p.connections {
            e.secrets = SecretMap::default();
        }
        let bytes = encode(&p, None, KdfParams::FAST_FOR_TESTS).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        for e in &with_secrets.connections {
            for v in e.secrets.0.values() {
                assert!(!text.contains(v.as_str()));
            }
        }
        assert!(
            text.contains("db.internal.example") && text.contains("alice"),
            "{text}"
        );
        assert!(!text.contains("secrets"), "{text}");
        assert!(!needs_passphrase(&bytes).unwrap());
        let back = decode(&bytes, None).unwrap();
        assert!(!back.encrypted);
        assert_eq!(back.payload, p);
        // Passwords hand-edited into a plain file are ignored.
        let edited = edit(&bytes, |v| {
            v["connections"][0]["secrets"] = serde_json::json!({"password": "x"})
        });
        assert_eq!(decode(&edited, None).unwrap().payload.secret_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn written_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new();
        let path = dir.0.join("连接.dbconn");
        write_file(&path, b"{}").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_dir(&dir.0).unwrap().count(),
            1,
            "no temporary file left"
        );
        write_file(&path, b"{\"a\":1}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"a\":1}");
    }

    #[test]
    fn export_collects_stored_secrets_and_app_host_keys() {
        let dir = Dir::new();
        let store = Secrets::dev_file(dir.0.join("passwords.json"));
        let pg = with_ssh(cfg("pg-1", "PG", DbKind::Postgres), None);
        let mut agent_only = cfg("my-1", "MySQL", DbKind::Mysql);
        agent_only.save_password = false;
        store
            .update(&[
                ("pg-1".into(), Some("pw".into())),
                ("pg-1#ssh".into(), Some("sshpw".into())),
                ("pg-1#jump0".into(), Some("jpw".into())),
                // Left over from an older setup: not used by the profile any more.
                ("pg-1#tls".into(), Some("stale".into())),
                // Saved before "save password" was switched off.
                ("my-1".into(), Some("not exported".into())),
            ])
            .unwrap();
        let kh = known_hosts(&dir.0);
        kh.add(
            "bastion.example",
            2222,
            &PublicKey::from_openssh(ED1).unwrap(),
        )
        .unwrap();
        kh.add(
            "unrelated.example",
            22,
            &PublicKey::from_openssh(ED2).unwrap(),
        )
        .unwrap();
        let p = collect(
            &[pg.clone(), agent_only.clone()],
            Some(&store),
            None,
            &kh,
            "t",
        )
        .unwrap();
        assert_eq!(
            p.connections[0].secrets.0.keys().collect::<Vec<_>>(),
            ["jump0", "password", "ssh"]
        );
        assert_eq!(p.connections[0].secrets.0["ssh"], "sshpw");
        assert!(p.connections[1].secrets.is_empty());
        assert_eq!(
            p.known_hosts,
            vec![HostKey {
                host: "bastion.example".into(),
                port: 2222,
                key: ED1.into()
            }]
        );
        assert!(p.exported_at.starts_with("20"), "{}", p.exported_at);
        // Without secrets nothing is read from the store.
        let plain = collect(&[pg], None, None, &kh, "t").unwrap();
        assert_eq!(plain.secret_count(), 0);
    }

    #[test]
    fn missing_paths_are_flagged() {
        let dir = Dir::new();
        let real = dir.0.join("id_ed25519");
        std::fs::write(&real, "k").unwrap();
        let lite = cfg("l", "lite", DbKind::Sqlite);
        assert_eq!(
            missing_files(&lite),
            vec![MissingFile {
                what: "SQLite 数据库文件".into(),
                path: "/nonexistent/db-client/sample.sqlite".into(),
                display: "/nonexistent/db-client/sample.sqlite".into(),
                tab: "general"
            }]
        );
        let mut pg = with_ssh(cfg("p", "pg", DbKind::Postgres), Some("/nonexistent/key"));
        pg.ssl_mode = Some(SslMode::VerifyFull);
        pg.tls = Some(TlsFiles {
            ca_file: Some(real.display().to_string()),
            cert_file: Some("~/definitely-not-here-db-client.crt".into()),
            key_file: None,
        });
        let missing = missing_files(&pg);
        assert_eq!(missing.len(), 2, "{missing:?}");
        assert_eq!(missing[0].what, "SSH 私钥（bastion.example）");
        assert_eq!(missing[0].tab, "ssh");
        assert_eq!(missing[1].what, "客户端证书");
        // TLS off: its files do not matter.
        pg.ssl_mode = Some(SslMode::Disable);
        assert_eq!(missing_files(&pg).len(), 1);
        // The tunnel switched off: neither does the key.
        pg.ssh.as_mut().unwrap().enabled = false;
        assert!(missing_files(&pg).is_empty());
        // Shown in the preview too.
        let p = Payload {
            connections: vec![Entry {
                config: lite,
                secrets: SecretMap::default(),
                virtual_relations: Default::default(),
                notes: Default::default(),
            }],
            ..Default::default()
        };
        assert_eq!(preview(&p, &[])[0].missing.len(), 1);
    }

    /// A file exported on macOS or Windows opens here, whatever "here" is, with every value as
    /// it was; and so does one that isn't encrypted.
    #[test]
    fn a_file_exported_on_another_system_opens() {
        for encrypted in [
            &include_bytes!("../../tests/fixtures/connections_macos.dbconn")[..],
            &include_bytes!("../../tests/fixtures/connections_windows.dbconn")[..],
        ] {
            let back = decode(encrypted, Some(PASS)).unwrap();
            assert!(back.encrypted);
            assert_eq!(back.payload, payload());
            assert!(decode(encrypted, Some("correct horse battery")).is_err());
        }
        // Saved by an editor with Windows line ends, the plain one still is the same file.
        let mut open = payload();
        for c in &mut open.connections {
            c.secrets = SecretMap::default();
        }
        let plain = encode(&open, None, KdfParams::FAST_FOR_TESTS).unwrap();
        let crlf = String::from_utf8(plain.clone()).unwrap().replace('\n', "\r\n");
        assert_eq!(decode(crlf.as_bytes(), None).unwrap().payload, open);
    }

    #[cfg(windows)]
    #[test]
    fn display_paths_on_windows() {
        let home = crate::ssh::config::home().display().to_string();
        assert_eq!(display_path(&format!("{home}\\.ssh\\k")), "%USERPROFILE%\\.ssh\\k");
        assert_eq!(display_path(&home.to_uppercase()), "%USERPROFILE%");
        assert_eq!(display_path(&format!("{home}2\\k")), format!("{home}2\\k"));
        assert_eq!(display_path("/Users/someone/.ssh/k"), "/Users/someone/.ssh/k");
    }

    #[cfg(unix)]
    #[test]
    fn display_paths_shorten_only_this_users_home() {
        let home = crate::ssh::config::home().display().to_string();
        assert_eq!(
            display_path(&format!("{home}/.ssh/id_ed25519")),
            "~/.ssh/id_ed25519"
        );
        assert_eq!(display_path(&home), "~");
        // The old Mac's account: not this home, shown in full.
        assert_eq!(
            display_path("/Users/someone-else-db-client/.ssh/k"),
            "/Users/someone-else-db-client/.ssh/k"
        );
        assert_eq!(
            display_path(&format!("{home}-other/x")),
            format!("{home}-other/x")
        );
        assert_eq!(display_path("/tmp/x.sqlite"), "/tmp/x.sqlite");
    }

    fn no_store(_: &str) -> DbResult<Vec<String>> {
        Ok(Vec::new())
    }

    #[test]
    fn new_connections_keep_their_ids() {
        let dir = Dir::new();
        let p = payload();
        let plan = plan(
            &p,
            true,
            &[],
            &HashMap::new(),
            &mut no_store,
            &known_hosts(&dir.0),
        )
        .unwrap();
        assert_eq!(
            plan.next.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["pg-1", "lite-1"]
        );
        assert_eq!(plan.report.added, ["生产 PG", "样例"]);
        let mut keys: Vec<_> = plan
            .secret_changes
            .0
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                ("pg-1".to_string(), Some("pg pw ✓".to_string())),
                ("pg-1#jump0".to_string(), Some("jumppw".to_string())),
                ("pg-1#ssh".to_string(), Some("tunnelpw".to_string())),
            ]
        );
        assert_eq!(plan.report.secrets, 3);
        assert_eq!(plan.host_keys.len(), 1);
        assert_eq!(plan.report.with_missing_files, ["样例"]);
        // Debug output never shows the values.
        let debug = format!("{plan:?}");
        assert!(
            !debug.contains("pg pw") && !debug.contains("tunnelpw"),
            "{debug}"
        );
    }

    #[test]
    fn conflicts_skip_overwrite_keep_both() {
        let dir = Dir::new();
        let p = payload();
        let mut local_pg = cfg("pg-1", "生产 PG", DbKind::Postgres);
        local_pg.host = Some("old.example".into());
        let mut local_lite = cfg("other-id", "样例", DbKind::Sqlite);
        local_lite.file_path = Some("/old/place/sample.sqlite".into());
        let existing = vec![local_pg.clone(), local_lite.clone()];

        let items = preview(&p, &existing);
        assert!(items[0].conflict.as_ref().unwrap().same_id);
        assert!(!items[0].conflict.as_ref().unwrap().identical);
        assert!(!items[1].conflict.as_ref().unwrap().same_id);
        assert_eq!(items[1].keep_both_name, "样例 (2)");
        assert_eq!(items[0].secrets, 3);
        assert_eq!(
            items[0].via_ssh.as_deref(),
            Some("me@jump.example:22 → tunnel@bastion.example:2222")
        );
        assert_eq!(items[0].target, "alice@db.internal.example:5432/sales");

        // Skip (also the default for conflicts): nothing changes.
        let skip = plan(
            &p,
            true,
            &existing,
            &HashMap::new(),
            &mut no_store,
            &known_hosts(&dir.0),
        )
        .unwrap();
        assert_eq!(skip.next, existing);
        assert!(skip.secret_changes.0.is_empty() && skip.host_keys.is_empty());
        assert_eq!(skip.report.skipped.len(), 2);

        // Overwrite: same place, the existing id; stale secrets of the old one go.
        let mut asked = Vec::new();
        let mut stored = |id: &str| {
            asked.push(id.to_owned());
            Ok(vec![
                id.to_owned(),
                format!("{id}#tls"),
                format!("{id}#ssh"),
            ])
        };
        let choices = HashMap::from([(0, Choice::Overwrite), (1, Choice::Overwrite)]);
        let over = plan(
            &p,
            true,
            &existing,
            &choices,
            &mut stored,
            &known_hosts(&dir.0),
        )
        .unwrap();
        assert_eq!(
            asked,
            ["pg-1"],
            "the SQLite profile has no secrets to look up"
        );
        assert_eq!(over.next.len(), 2);
        assert_eq!(over.next[0].host.as_deref(), Some("db.internal.example"));
        assert_eq!(
            over.next[1].id, "other-id",
            "overwriting by name keeps the local id"
        );
        assert_eq!(over.next[1].file_path, p.connections[1].config.file_path);
        assert_eq!(over.replaced, ["pg-1", "other-id"]);
        assert!(over.secret_changes.0.contains(&("pg-1#tls".into(), None)));
        assert!(over
            .secret_changes
            .0
            .contains(&("pg-1#ssh".into(), Some("tunnelpw".into()))));
        assert_eq!(over.report.overwritten.len(), 2);

        // Keep both: new name; a new id only when the id was taken.
        let choices = HashMap::from([(0, Choice::KeepBoth), (1, Choice::KeepBoth)]);
        let both = plan(
            &p,
            true,
            &existing,
            &choices,
            &mut no_store,
            &known_hosts(&dir.0),
        )
        .unwrap();
        assert_eq!(both.next.len(), 4);
        assert_eq!(both.next[2].name, "生产 PG (2)");
        assert_ne!(both.next[2].id, "pg-1");
        assert_eq!(both.next[3].name, "样例 (2)");
        assert_eq!(both.next[3].id, "lite-1");
        assert_eq!(both.next[..2], existing[..]);
        let new_id = both.next[2].id.clone();
        assert!(both
            .secret_changes
            .0
            .iter()
            .all(|(k, _)| k.starts_with(&new_id)));
        assert_eq!(
            both.report.renamed,
            vec![
                Renamed {
                    from: "生产 PG".into(),
                    to: "生产 PG (2)".into()
                },
                Renamed {
                    from: "样例".into(),
                    to: "样例 (2)".into()
                }
            ]
        );
        // "(2)" taken already: "(3)".
        let mut taken = existing.clone();
        taken.push(cfg("x", "样例 (2)", DbKind::Sqlite));
        let both = plan(
            &p,
            true,
            &taken,
            &HashMap::from([(1, Choice::KeepBoth)]),
            &mut no_store,
            &known_hosts(&dir.0),
        )
        .unwrap();
        assert_eq!(both.next.last().unwrap().name, "样例 (3)");
    }

    #[test]
    fn overwrite_from_a_plain_file_keeps_passwords_in_use() {
        let dir = Dir::new();
        let mut p = payload();
        for e in &mut p.connections {
            e.secrets = SecretMap::default();
        }
        let existing = vec![with_ssh(cfg("pg-1", "生产 PG", DbKind::Postgres), None)];
        let mut stored = |id: &str| {
            Ok(vec![
                id.to_owned(),
                format!("{id}#ssh"),
                format!("{id}#tls"),
            ])
        };
        let over = plan(
            &p,
            false,
            &existing,
            &HashMap::from([(0, Choice::Overwrite)]),
            &mut stored,
            &known_hosts(&dir.0),
        )
        .unwrap();
        assert_eq!(over.secret_changes.0, vec![("pg-1#tls".to_string(), None)]);
    }

    #[test]
    fn host_keys_never_replace_a_different_one() {
        let dir = Dir::new();
        let kh = known_hosts(&dir.0);
        kh.add(
            "bastion.example",
            2222,
            &PublicKey::from_openssh(ED2).unwrap(),
        )
        .unwrap();
        let p = payload();
        let plan = plan(&p, true, &[], &HashMap::new(), &mut no_store, &kh).unwrap();
        assert!(plan.host_keys.is_empty());
        assert_eq!(
            plan.report.host_keys_conflicting,
            ["[bastion.example]:2222"]
        );
        // Already known with the same key: nothing to add, no warning.
        let dir2 = Dir::new();
        let kh2 = known_hosts(&dir2.0);
        kh2.add(
            "bastion.example",
            2222,
            &PublicKey::from_openssh(ED1).unwrap(),
        )
        .unwrap();
        let plan = plan_all(&p, &kh2);
        assert!(plan.host_keys.is_empty() && plan.report.host_keys_conflicting.is_empty());
    }

    fn plan_all(p: &Payload, kh: &KnownHosts) -> Plan {
        plan(p, true, &[], &HashMap::new(), &mut no_store, kh).unwrap()
    }

    struct Machine {
        _dir: Dir,
        store: ConfigStore,
        secrets: Secrets,
        ssh: Arc<SshEnv>,
        vrels: VirtualRelations,
        root: PathBuf,
    }

    fn machine() -> Machine {
        let dir = Dir::new();
        let root = dir.0.clone();
        Machine {
            store: ConfigStore::load(&root.join("config")).unwrap(),
            secrets: Secrets::dev_file(root.join("data").join("passwords.json")),
            ssh: Arc::new(SshEnv::new(known_hosts(&root.join("config")))),
            vrels: VirtualRelations::load(&root.join("data")),
            root,
            _dir: dir,
        }
    }

    impl Machine {
        /// connections.json, passwords.json and known_hosts as they are on disk.
        fn snapshot(&self) -> [Option<Vec<u8>>; 3] {
            [
                "config/connections.json",
                "data/passwords.json",
                "config/known_hosts",
            ]
            .map(|p| std::fs::read(self.root.join(p)).ok())
        }
    }

    async fn import_into(
        m: &Machine,
        p: &Payload,
        choices: HashMap<usize, Choice>,
    ) -> DbResult<ImportReport> {
        let existing = m.store.list().await;
        let secrets = m.secrets.clone();
        let mut stored = move |id: &str| secrets.keys_of(id);
        let plan = plan(
            p,
            true,
            &existing,
            &choices,
            &mut stored,
            &m.ssh.known_hosts,
        )?;
        apply(
            plan,
            &existing,
            &m.store,
            &m.secrets,
            &m.ssh,
            Some(&m.vrels),
            &|_| {},
        )
        .await
    }

    #[tokio::test]
    async fn import_writes_everything() {
        let m = machine();
        m.store
            .upsert(cfg("keep", "本机的", DbKind::Postgres))
            .await
            .unwrap();
        m.secrets.set_password("keep", "local pw").unwrap();
        let report = import_into(&m, &payload(), HashMap::new()).await.unwrap();
        assert_eq!(report.added.len(), 2);
        assert_eq!(report.host_keys_added, 1);
        let list = m.store.list().await;
        assert_eq!(
            list.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["keep", "pg-1", "lite-1"]
        );
        let fresh = Secrets::dev_file(m.root.join("data/passwords.json"));
        assert_eq!(
            fresh.get_password("pg-1").unwrap().as_deref(),
            Some("pg pw ✓")
        );
        assert_eq!(
            fresh.get_password("pg-1#jump0").unwrap().as_deref(),
            Some("jumppw")
        );
        assert_eq!(
            fresh.get_password("keep").unwrap().as_deref(),
            Some("local pw")
        );
        let key = PublicKey::from_openssh(ED1).unwrap();
        assert!(matches!(
            m.ssh.known_hosts.check("bastion.example", 2222, &key),
            HostKeyStatus::Known(_)
        ));
        // connections.json never holds a password.
        let json = std::fs::read_to_string(m.root.join("config/connections.json")).unwrap();
        assert!(!json.contains("pg pw") && !json.contains("tunnelpw"));
        // Virtual relations land in the app data of the imported connection.
        assert_eq!(report.virtual_relations, 1);
        let set = VirtualRelations::load(&m.root.join("data")).get("pg-1", "shop");
        assert_eq!(set.relations.len(), 1);
        assert_eq!(set.relations[0].note, "下单的用户");
    }

    #[tokio::test]
    async fn virtual_relations_follow_a_kept_both_connection() {
        let m = machine();
        m.store
            .upsert(cfg("pg-1", "生产 PG", DbKind::Postgres))
            .await
            .unwrap();
        let report = import_into(&m, &payload(), HashMap::from([(0, Choice::KeepBoth)]))
            .await
            .unwrap();
        let new_id = m
            .store
            .list()
            .await
            .into_iter()
            .find(|c| c.name == "生产 PG (2)")
            .unwrap()
            .id;
        assert_ne!(new_id, "pg-1");
        assert_eq!(report.virtual_relations, 1);
        assert_eq!(m.vrels.get(&new_id, "shop").relations.len(), 1);
        assert!(
            m.vrels.get("pg-1", "shop").relations.is_empty(),
            "the local connection keeps its own"
        );
        // Skipped: nothing imported.
        let m = machine();
        m.store
            .upsert(cfg("pg-1", "生产 PG", DbKind::Postgres))
            .await
            .unwrap();
        let report = import_into(&m, &payload(), HashMap::new()).await.unwrap();
        assert_eq!(report.virtual_relations, 0);
        assert!(m.vrels.get("pg-1", "shop").relations.is_empty());
    }

    #[test]
    fn export_includes_virtual_relations_only_when_asked() {
        let dir = Dir::new();
        let kh = known_hosts(&dir.0);
        let v = VirtualRelations::load(&dir.0);
        let pg = cfg("pg-1", "生产 PG", DbKind::Postgres);
        v.import(&[("pg-1".into(), vrels())]).unwrap();
        let with = collect(std::slice::from_ref(&pg), None, Some(&v), &kh, "t").unwrap();
        assert_eq!(
            with.connections[0].virtual_relations["shop"]
                .relations
                .len(),
            1
        );
        assert_eq!(preview(&with, &[])[0].virtual_relations, 1);
        let without = collect(&[pg], None, None, &kh, "t").unwrap();
        assert!(without.connections[0].virtual_relations.is_empty());
        let text = String::from_utf8(encode(&without, None, KdfParams::DEFAULT).unwrap()).unwrap();
        assert!(!text.contains("virtualRelations"));
    }

    #[tokio::test]
    async fn failed_import_writes_nothing() {
        // 1. The secret store cannot be read or written (here `passwords.json` is a directory):
        //    nothing else is touched.
        let m = machine();
        m.store
            .upsert(cfg("keep", "本机的", DbKind::Postgres))
            .await
            .unwrap();
        std::fs::create_dir_all(m.root.join("data/passwords.json")).unwrap();
        let before = m.snapshot();
        assert!(import_into(&m, &payload(), HashMap::new()).await.is_err());
        assert_eq!(m.snapshot(), before);
        assert_eq!(m.store.list().await.len(), 1);
        assert!(!m.root.join("config/known_hosts").exists());

        // 2. connections.json cannot be written: the passwords already written are taken back.
        let m = machine();
        m.store
            .upsert(cfg("keep", "本机的", DbKind::Postgres))
            .await
            .unwrap();
        m.secrets.set_password("keep", "local pw").unwrap();
        let before = m.snapshot();
        std::fs::create_dir_all(m.root.join("config/connections.json.tmp")).unwrap();
        let e = import_into(&m, &payload(), HashMap::new())
            .await
            .unwrap_err();
        assert!(
            e.detail.is_none_or(|d| !d.contains("撤销")),
            "rollback worked"
        );
        std::fs::remove_dir_all(m.root.join("config/connections.json.tmp")).unwrap();
        assert_eq!(m.snapshot()[0], before[0]);
        let fresh = Secrets::dev_file(m.root.join("data/passwords.json"));
        assert_eq!(fresh.get_password("pg-1").unwrap(), None);
        assert_eq!(
            fresh.get_password("keep").unwrap().as_deref(),
            Some("local pw")
        );
        assert_eq!(m.store.list().await.len(), 1);

        // 3. known_hosts cannot be written: connections and passwords are taken back.
        let m = machine();
        m.store
            .upsert(cfg("keep", "本机的", DbKind::Postgres))
            .await
            .unwrap();
        m.secrets.set_password("keep", "local pw").unwrap();
        let before = m.snapshot();
        std::fs::create_dir_all(m.root.join("config/known_hosts.tmp")).unwrap();
        assert!(import_into(&m, &payload(), HashMap::new()).await.is_err());
        std::fs::remove_dir_all(m.root.join("config/known_hosts.tmp")).unwrap();
        assert_eq!(m.snapshot(), before);
        assert_eq!(m.store.list().await.len(), 1);
        let fresh = Secrets::dev_file(m.root.join("data/passwords.json"));
        assert_eq!(fresh.get_password("pg-1#ssh").unwrap(), None);
        assert!(
            VirtualRelations::load(&m.root.join("data"))
                .get("pg-1", "shop")
                .relations
                .is_empty(),
            "virtual relations taken back too"
        );
    }

    #[test]
    fn redis_cluster_and_sentinel_show_their_nodes() {
        use crate::store::config::{RedisMode, RedisTopology};
        let mut c = cfg("r", "r", DbKind::Redis);
        c.host = None;
        c.port = None;
        c.database = None;
        c.user = None;
        c.redis = Some(RedisTopology {
            mode: RedisMode::Cluster,
            nodes: vec!["10.0.0.1:7000\n10.0.0.2:7000".into()],
            master_name: None,
        });
        assert_eq!(target_text(&c), "10.0.0.1:7000,10.0.0.2:7000");
        c.user = Some("app".into());
        c.redis = Some(RedisTopology {
            mode: RedisMode::Sentinel,
            nodes: vec!["s1:26379".into(), "s2".into()],
            master_name: Some("mymaster".into()),
        });
        assert_eq!(target_text(&c), "app@s1:26379,s2/mymaster");
    }

    #[test]
    fn slots() {
        assert_eq!(slot_name("a", "a").as_deref(), Some("password"));
        assert_eq!(slot_name("a", "a#jump12").as_deref(), Some("jump12"));
        assert_eq!(slot_name("a", "ab#ssh"), None);
        assert_eq!(slot_name("a", "a#other"), None);
        assert_eq!(slot_key("b", "ssh").as_deref(), Some("b#ssh"));
        assert_eq!(slot_key("b", "password").as_deref(), Some("b"));
        assert_eq!(slot_key("b", "../x"), None);
        assert_eq!(slot_key("b", "jump"), None);
    }
}
