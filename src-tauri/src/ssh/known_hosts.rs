//! Host key verification against `known_hosts` files.
//!
//! The user's `~/.ssh/known_hosts` (and `/etc/ssh/ssh_known_hosts`) are only **read**. Keys
//! the user confirms in the app are appended to the app's own file
//! (`<app config dir>/known_hosts`), in the same format.
//!
//! Supported: hashed host names (`|1|salt|hash`), `[host]:port`, several names per line,
//! `*` / `?` wildcards and `!` negation, `@revoked` (rejected) and comments. `@cert-authority`
//! lines are skipped (host certificates are not used).

use std::io::Write;
use std::path::{Path, PathBuf};

use hmac::{KeyInit, Mac};
use russh::keys::ssh_key::{HashAlg, PublicKey};

/// Where a key was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub file: PathBuf,
    /// 1-based.
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    /// The presented key is recorded for this host.
    Known(Location),
    /// Not recorded. `other_types`: key types recorded for this host (none of them offered).
    Unknown { other_types: Vec<String> },
    /// A different key of the same type is recorded: possible man-in-the-middle.
    Changed {
        recorded: Location,
        recorded_fingerprint: String,
    },
    /// The key is marked `@revoked`.
    Revoked(Location),
}

pub struct KnownHosts {
    /// Read-only files (the user's and the system's).
    pub read_only: Vec<PathBuf>,
    /// The app's own file; confirmed keys are appended here.
    pub app_file: PathBuf,
}

struct Entry {
    location: Location,
    revoked: bool,
    key: PublicKey,
}

/// `host` for port 22, `[host]:port` otherwise (the form known_hosts uses).
pub fn host_port(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{port}")
    }
}

pub fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

/// Key type name as OpenSSH shows it (`ssh-ed25519`, `ecdsa-sha2-nistp256`, `ssh-rsa`).
pub fn key_type(key: &PublicKey) -> String {
    key.algorithm().as_str().to_owned()
}

impl KnownHosts {
    /// The standard files: `~/.ssh/known_hosts`, `~/.ssh/known_hosts2`,
    /// `/etc/ssh/ssh_known_hosts`, plus the app's own.
    pub fn standard(app_file: PathBuf, extra_user_files: Vec<PathBuf>) -> Self {
        let mut read_only = Vec::new();
        let ssh = crate::platform::home().join(".ssh");
        read_only.push(ssh.join("known_hosts"));
        read_only.push(ssh.join("known_hosts2"));
        read_only.extend(extra_user_files);
        read_only.push(crate::platform::system_ssh().join("ssh_known_hosts"));
        Self {
            read_only,
            app_file,
        }
    }

    fn files(&self) -> impl Iterator<Item = &PathBuf> {
        self.read_only.iter().chain(std::iter::once(&self.app_file))
    }

    fn entries(&self, host: &str, port: u16) -> Vec<Entry> {
        let name = host_port(host, port);
        let mut out = Vec::new();
        for file in self.files() {
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            for (i, line) in text.lines().enumerate() {
                if let Some((revoked, key)) = parse_line(line, &name) {
                    out.push(Entry {
                        location: Location {
                            file: file.clone(),
                            line: i + 1,
                        },
                        revoked,
                        key,
                    });
                }
            }
        }
        out
    }

    pub fn check(&self, host: &str, port: u16, key: &PublicKey) -> HostKeyStatus {
        let entries = self.entries(host, port);
        if let Some(e) = entries
            .iter()
            .find(|e| e.revoked && e.key.key_data() == key.key_data())
        {
            return HostKeyStatus::Revoked(e.location.clone());
        }
        let valid: Vec<&Entry> = entries.iter().filter(|e| !e.revoked).collect();
        if let Some(e) = valid.iter().find(|e| e.key.key_data() == key.key_data()) {
            return HostKeyStatus::Known(e.location.clone());
        }
        if let Some(e) = valid
            .iter()
            .find(|e| e.key.algorithm().as_str() == key.algorithm().as_str())
        {
            return HostKeyStatus::Changed {
                recorded: e.location.clone(),
                recorded_fingerprint: fingerprint(&e.key),
            };
        }
        let mut other_types: Vec<String> = valid.iter().map(|e| key_type(&e.key)).collect();
        other_types.dedup();
        HostKeyStatus::Unknown { other_types }
    }

    /// Key types recorded for the host, so the connection can ask for one of those first
    /// (like OpenSSH orders `HostKeyAlgorithms`).
    pub fn known_types(&self, host: &str, port: u16) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for e in self.entries(host, port) {
            let t = key_type(&e.key);
            if !e.revoked && !out.contains(&t) {
                out.push(t);
            }
        }
        out
    }

    /// Appends a confirmed key to the app's own file.
    pub fn add(&self, host: &str, port: u16, key: &PublicKey) -> std::io::Result<()> {
        if let Some(dir) = self.app_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.app_file)?;
        let mut key = key.clone();
        key.set_comment("");
        let line = key
            .to_openssh()
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        writeln!(f, "{} {}", host_port(host, port), line.trim())
    }
}

impl KnownHosts {
    /// Keys recorded for the host in the app's own file only (not revoked). For exporting
    /// connections: `~/.ssh/known_hosts` belongs to the user and is never copied.
    pub fn app_keys(&self, host: &str, port: u16) -> Vec<PublicKey> {
        let name = host_port(host, port);
        let Ok(text) = std::fs::read_to_string(&self.app_file) else {
            return Vec::new();
        };
        let mut out: Vec<PublicKey> = Vec::new();
        for line in text.lines() {
            if let Some((false, key)) = parse_line(line, &name) {
                if !out.iter().any(|k| k.key_data() == key.key_data()) {
                    out.push(key);
                }
            }
        }
        out
    }

    /// Appends several keys to the app's own file in one write (temporary file + rename).
    /// Returns the previous contents (`None`: there was no file) for [`KnownHosts::restore`].
    pub fn add_all(&self, keys: &[(String, u16, PublicKey)]) -> std::io::Result<Option<String>> {
        let previous = match std::fs::read_to_string(&self.app_file) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if keys.is_empty() {
            return Ok(previous);
        }
        let mut text = previous.clone().unwrap_or_default();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        for (host, port, key) in keys {
            let mut key = key.clone();
            key.set_comment("");
            let line = key
                .to_openssh()
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            text.push_str(&format!("{} {}\n", host_port(host, *port), line.trim()));
        }
        write_atomically(&self.app_file, &text)?;
        Ok(previous)
    }

    /// Puts back what [`KnownHosts::add_all`] returned.
    pub fn restore(&self, previous: Option<&str>) -> std::io::Result<()> {
        match previous {
            Some(text) => write_atomically(&self.app_file, text),
            None => match std::fs::remove_file(&self.app_file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }
}

fn write_atomically(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    crate::platform::replace_file(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Parses one line; returns `(revoked, key)` when it is about `name` (`host` / `[host]:port`).
fn parse_line(line: &str, name: &str) -> Option<(bool, PublicKey)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut parts = line.split_whitespace();
    let mut first = parts.next()?;
    let mut revoked = false;
    if first.starts_with('@') {
        match first {
            "@revoked" => revoked = true,
            // @cert-authority and unknown markers: not plain host keys.
            _ => return None,
        }
        first = parts.next()?;
    }
    if !hosts_match(first, name) {
        return None;
    }
    let key_type = parts.next()?;
    let blob = parts.next()?;
    let key = PublicKey::from_openssh(&format!("{key_type} {blob}")).ok()?;
    Some((revoked, key))
}

/// OpenSSH host pattern list: any positive match and no negated match.
fn hosts_match(patterns: &str, name: &str) -> bool {
    let mut matched = false;
    for p in patterns.split(',') {
        if let Some(hashed) = p.strip_prefix("|1|") {
            if hashed_match(hashed, name) {
                matched = true;
            }
        } else if let Some(neg) = p.strip_prefix('!') {
            if wildcard_match(&neg.to_ascii_lowercase(), &name.to_ascii_lowercase()) {
                return false;
            }
        } else if wildcard_match(&p.to_ascii_lowercase(), &name.to_ascii_lowercase()) {
            matched = true;
        }
    }
    matched
}

fn hashed_match(salt_and_hash: &str, name: &str) -> bool {
    let Some((salt, hash)) = salt_and_hash.split_once('|') else {
        return false;
    };
    let (Ok(salt), Ok(hash)) = (
        data_encoding::BASE64.decode(salt.as_bytes()),
        data_encoding::BASE64.decode(hash.as_bytes()),
    ) else {
        return false;
    };
    let Ok(mut mac) = hmac::Hmac::<sha1::Sha1>::new_from_slice(&salt) else {
        return false;
    };
    mac.update(name.as_bytes());
    mac.verify_slice(&hash).is_ok()
}

/// `*` and `?` wildcards (OpenSSH `match_pattern`).
pub(crate) fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// The app's own file under the config directory.
pub fn app_file(config_dir: &Path) -> PathBuf {
    config_dir.join("known_hosts")
}

/// One host key line of a known_hosts file, for the "trusted hosts" settings page.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedKey {
    /// 1-based line number.
    pub line: usize,
    /// Host patterns as written (`[db]:2222`, `a,b`); hashed names are not readable.
    pub hosts: String,
    pub hashed: bool,
    pub revoked: bool,
    pub key_type: String,
    pub fingerprint: String,
}

/// Every host key line of `path` (missing file = none). `@cert-authority` lines, comments and
/// lines that do not parse are left out.
pub fn list(path: &Path) -> Vec<ListedKey> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let (hosts, revoked, key) = parse_any(line)?;
            Some(ListedKey {
                line: i + 1,
                hashed: hosts.starts_with("|1|"),
                hosts,
                revoked,
                key_type: key_type(&key),
                fingerprint: fingerprint(&key),
            })
        })
        .collect()
}

/// Parses a host key line regardless of the host: `(patterns, revoked, key)`.
fn parse_any(line: &str) -> Option<(String, bool, PublicKey)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut parts = line.split_whitespace();
    let mut first = parts.next()?;
    let mut revoked = false;
    if first.starts_with('@') {
        if first != "@revoked" {
            return None;
        }
        revoked = true;
        first = parts.next()?;
    }
    let key = PublicKey::from_openssh(&format!("{} {}", parts.next()?, parts.next()?)).ok()?;
    Some((first.to_owned(), revoked, key))
}

/// Removes line `line` of `path` if it still holds the key with `fingerprint` (the file may
/// have changed since it was listed). Returns whether a line was removed.
pub fn remove(path: &Path, line: usize, fingerprint_expected: &str) -> std::io::Result<bool> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let lines: Vec<&str> = text.lines().collect();
    let Some(target) = line.checked_sub(1).and_then(|i| lines.get(i)) else {
        return Ok(false);
    };
    match parse_any(target) {
        Some((_, _, key)) if fingerprint(&key) == fingerprint_expected => {}
        _ => return Ok(false),
    }
    let mut out = String::with_capacity(text.len());
    for (i, l) in lines.iter().enumerate() {
        if i + 1 != line {
            out.push_str(l);
            out.push('\n');
        }
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, out)?;
    crate::platform::replace_file(&tmp, path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ED1: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKLzhAbzlXQ7Xrjgq5ie40qlIKLSIY6dWR4apj61MWCZ";
    const ED2: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJxGKsO8Wr/L1XnItlQtR4LaV5u9vxnkYnaT7vrMhiFw";

    fn key(s: &str) -> PublicKey {
        PublicKey::from_openssh(s).unwrap()
    }

    fn temp() -> PathBuf {
        std::env::temp_dir().join(format!("db-client-kh-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn patterns() {
        assert!(wildcard_match("*.example.com", "db.example.com"));
        assert!(!wildcard_match("*.example.com", "example.com"));
        assert!(wildcard_match("db?", "db1"));
        assert!(hosts_match("a,[db]:2222", "[db]:2222"));
        assert!(!hosts_match("*.corp,!secret.corp", "secret.corp"));
        assert!(hosts_match("*.corp,!secret.corp", "open.corp"));
    }

    #[test]
    fn hashed_names() {
        // `ssh-keygen -H` style entry for "[localhost]:2222" with salt "salt-bytes-12345678".
        let salt = b"salt-bytes-12345678";
        let mut mac = hmac::Hmac::<sha1::Sha1>::new_from_slice(salt).unwrap();
        mac.update(b"[localhost]:2222");
        let hash = mac.finalize().into_bytes();
        let entry = format!(
            "|1|{}|{} {ED1}",
            data_encoding::BASE64.encode(salt),
            data_encoding::BASE64.encode(&hash)
        );
        assert!(parse_line(&entry, "[localhost]:2222").is_some());
        assert!(parse_line(&entry, "localhost").is_none());
    }

    #[test]
    fn known_unknown_changed_revoked() {
        let dir = temp();
        std::fs::create_dir_all(&dir).unwrap();
        let user = dir.join("user_known_hosts");
        std::fs::write(
            &user,
            format!(
                "# comment\n\ngarbage line\nbastion.corp {ED1} me@laptop\n[db.corp]:2222 {ED1}\n@revoked old.corp {ED2}\n@cert-authority *.corp {ED2}\n"
            ),
        )
        .unwrap();
        let kh = KnownHosts {
            read_only: vec![user.clone(), dir.join("missing")],
            app_file: dir.join("app_known_hosts"),
        };
        assert!(
            matches!(kh.check("bastion.corp", 22, &key(ED1)), HostKeyStatus::Known(l) if l.line == 4)
        );
        // Same type, different key: changed.
        match kh.check("bastion.corp", 22, &key(ED2)) {
            HostKeyStatus::Changed {
                recorded,
                recorded_fingerprint,
            } => {
                assert_eq!(recorded.file, user);
                assert_eq!(recorded.line, 4);
                assert_eq!(recorded_fingerprint, fingerprint(&key(ED1)));
            }
            other => panic!("{other:?}"),
        }
        // Port matters.
        assert!(matches!(
            kh.check("db.corp", 22, &key(ED1)),
            HostKeyStatus::Unknown { .. }
        ));
        assert!(matches!(
            kh.check("db.corp", 2222, &key(ED1)),
            HostKeyStatus::Known(_)
        ));
        assert!(matches!(
            kh.check("old.corp", 22, &key(ED2)),
            HostKeyStatus::Revoked(_)
        ));
        // The CA line is not a host key.
        assert!(matches!(
            kh.check("x.corp", 22, &key(ED2)),
            HostKeyStatus::Unknown { .. }
        ));

        // Confirmed keys go to the app's file only.
        let before = std::fs::read_to_string(&user).unwrap();
        kh.add("new.host", 2200, &key(ED2)).unwrap();
        assert!(
            matches!(kh.check("new.host", 2200, &key(ED2)), HostKeyStatus::Known(l) if l.file == kh.app_file)
        );
        assert_eq!(std::fs::read_to_string(&user).unwrap(), before);
        assert_eq!(
            kh.known_types("new.host", 2200),
            vec!["ssh-ed25519".to_owned()]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn list_and_remove_app_entries() {
        let dir = temp();
        std::fs::create_dir_all(&dir).unwrap();
        let kh = KnownHosts {
            read_only: vec![],
            app_file: dir.join("known_hosts"),
        };
        kh.add("a.host", 22, &key(ED1)).unwrap();
        kh.add("b.host", 2222, &key(ED2)).unwrap();
        let listed = list(&kh.app_file);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[1].hosts, "[b.host]:2222");
        assert_eq!(listed[1].fingerprint, fingerprint(&key(ED2)));
        // A stale fingerprint (the file changed meanwhile) removes nothing.
        assert!(!remove(&kh.app_file, 2, &listed[0].fingerprint).unwrap());
        assert!(remove(&kh.app_file, 1, &listed[0].fingerprint).unwrap());
        let left = list(&kh.app_file);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].hosts, "[b.host]:2222");
        // The removed host is unknown again: the next connection asks for its fingerprint.
        assert!(matches!(
            kh.check("a.host", 22, &key(ED1)),
            HostKeyStatus::Unknown { .. }
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
