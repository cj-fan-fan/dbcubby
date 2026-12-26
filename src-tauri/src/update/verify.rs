//! What an update has to pass before anything of it is used (1.18.0): signatures, the version,
//! size and hash. This file has no network, no disk, no clock and no settings: bytes and the
//! public key go in, a verified [`Release`] or a [`Refused`] comes out. The app and the signing
//! tool (`tools/update-signer`, which checks its own output with it) compile this same file, so
//! it uses nothing of the rest of the app.
//!
//! `latest.json`:
//! ```json
//! { "signed": "<JSON text>", "signature": "<minisign signature>" }
//! ```
//! - The signature is over the bytes of `signed`. It is checked first; nothing of `signed` is
//!   read, shown or used before. **This layer never changes**, whatever comes inside: a later
//!   format has the same two fields, the same kind of signature and the same trusted comment
//!   ([`MANIFEST_COMMENT`]), so every version since 1.18.0 can tell who wrote it.
//! - Inside, first of all, `format`. Another one is for a newer DBCubby, and the user is asked to
//!   get that from the download page. It is in here and not next to the signature because that is
//!   what somebody who holds the GitHub account, but not the key, would like DBCubby to say.
//! - Then: version, date, notes in both languages, and per system the package's name, size and
//!   SHA-256. No address: the app builds it from a fixed rule ([`Release::path`]).
//! - The package has a signature of its own. Its trusted comment (signed too) names the version,
//!   the file and the system, so a package of another version, or for another system, doesn't
//!   pass for this one, and neither signature can stand in for the other.
//!
//! What this can't stop: somebody holding the private key; somebody holding the GitHub account
//! who keeps an old `latest.json` up (then nobody hears of a new version, but nothing else gets
//! installed either).

use std::fmt;

use minisign_verify::{PublicKey, Signature};
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const FORMAT: &str = "dbcubby-update-1";
/// The most `latest.json` may be.
pub const MANIFEST_LIMIT: usize = 64 * 1024;
/// The most a package's signature may be (an Ed25519 one is about 300 bytes).
pub const SIGNATURE_LIMIT: usize = 4 * 1024;
/// The most a package may say it is: ten times what one is.
pub const PACKAGE_LIMIT: u64 = 200 * 1024 * 1024;
/// The most the notes may be in one language, in characters.
pub const NOTES_LIMIT: usize = 4_000;

/// The systems DBCubby is made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    MacArm64,
    WindowsX64,
}

impl Target {
    pub const ALL: [Target; 2] = [Target::MacArm64, Target::WindowsX64];

    pub fn key(self) -> &'static str {
        match self {
            Target::MacArm64 => "mac-arm64",
            Target::WindowsX64 => "windows-x64",
        }
    }
}

/// `1.18.0`: three numbers, nothing else (no `v`, no leading zeros, no `-beta`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    major: u32,
    minor: u32,
    patch: u32,
}

impl Version {
    pub fn parse(s: &str) -> Option<Version> {
        let mut it = s.split('.').map(|p| {
            let plain = !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()) && (p == "0" || !p.starts_with('0'));
            plain.then(|| p.parse::<u32>().ok()).flatten()
        });
        let v = Version { major: it.next()??, minor: it.next()??, patch: it.next()?? };
        it.next().is_none().then_some(v)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Why something isn't used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// Not `latest.json` as it should be: not JSON, a field missing, a name or number of the
    /// wrong kind.
    Malformed,
    /// Signed by us, in another `format`: made for a newer DBCubby.
    NewerFormat,
    /// The public key in this build can't be read (a build without one).
    NoKey,
    /// Signed with another key, or changed after it was signed, or signed as something else.
    Signature,
    /// No package for this system.
    NoPackage,
    /// Fewer or more bytes than said.
    Size,
    /// Other bytes than said.
    Hash,
    /// The package's own signature: another key, or changed.
    PackageSignature,
    /// The package's own signature is one of another version, file or system.
    PackageOther,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Refused::Malformed => "malformed",
            Refused::NewerFormat => "newer-format",
            Refused::NoKey => "no-key",
            Refused::Signature => "signature",
            Refused::NoPackage => "no-package",
            Refused::Size => "size",
            Refused::Hash => "hash",
            Refused::PackageSignature => "package-signature",
            Refused::PackageOther => "package-other",
        })
    }
}

impl std::error::Error for Refused {}

/// A version whose `latest.json` was signed with our key, and its package for one system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// `2027-01-10`.
    pub date: String,
    pub notes_zh: String,
    pub notes_en: String,
    pub target: Target,
    pub file: String,
    pub size: u64,
    sha256: [u8; 32],
    /// The oldest system it runs on (`12.0`, `10.0.17763`), when said.
    pub system: Option<String>,
}

impl Release {
    /// The package's place below the repository: `releases/download/v1.19.0/<file>`.
    pub fn path(&self) -> String {
        format!("releases/download/v{}/{}", self.version, self.file)
    }

    /// The place of the package's signature.
    pub fn signature_path(&self) -> String {
        format!("{}.minisig", self.path())
    }

    pub fn sha256_hex(&self) -> String {
        self.sha256.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// `latest.json` as it is signed: what the trusted comment of its signature says, in every format.
pub const MANIFEST_COMMENT: &str = "dbcubby latest.json";

/// What the trusted comment of a package's signature says.
pub fn package_comment(version: Version, file: &str, target: Target) -> String {
    format!("dbcubby-update-1 package version:{version} file:{file} target:{}", target.key())
}

#[derive(Deserialize)]
struct Envelope {
    signed: Option<String>,
    signature: Option<String>,
}

/// What every format has, and all that is read of one that isn't known.
#[derive(Deserialize)]
struct Format {
    format: String,
}

#[derive(Deserialize)]
struct Signed {
    version: String,
    date: String,
    notes: Notes,
    files: Files,
}

#[derive(Deserialize)]
struct Notes {
    zh: String,
    en: String,
}

#[derive(Deserialize)]
struct Files {
    #[serde(rename = "mac-arm64")]
    mac_arm64: Option<File>,
    #[serde(rename = "windows-x64")]
    windows_x64: Option<File>,
}

#[derive(Deserialize)]
struct File {
    name: String,
    size: u64,
    sha256: String,
    system: Option<String>,
}

/// What was wrong with a signature.
enum Sig {
    NoKey,
    /// Not a signature, another key's, or the bytes were changed.
    Bad,
    /// Ours, but of something else.
    OfOther,
}

/// Whether `bytes` were signed with our key as `what` (the signature's trusted comment, which is
/// signed too: it was the signer who wrote it).
fn signed_as(what: &str, bytes: &[u8], signature: &str, key: &str) -> Result<(), Sig> {
    let key = PublicKey::from_base64(key).map_err(|_| Sig::NoKey)?;
    let signature = Signature::decode(signature).map_err(|_| Sig::Bad)?;
    // `false`: only signatures over the hash of the bytes, the kind minisign makes today.
    key.verify(bytes, &signature, false).map_err(|_| Sig::Bad)?;
    if signature.trusted_comment() == what {
        Ok(())
    } else {
        Err(Sig::OfOther)
    }
}

/// Reads `latest.json`: the version it announces, with its package for `target`.
pub fn read_manifest(bytes: &[u8], key: &str, target: Target) -> Result<Release, Refused> {
    if bytes.len() > MANIFEST_LIMIT {
        return Err(Refused::Malformed);
    }
    let outer: Envelope = serde_json::from_slice(bytes).map_err(|_| Refused::Malformed)?;
    // Not signed is as bad as signed by somebody else, whatever else it says.
    let (Some(signed), Some(signature)) = (outer.signed, outer.signature) else {
        return Err(Refused::Signature);
    };
    signed_as(MANIFEST_COMMENT, signed.as_bytes(), &signature, key).map_err(|e| match e {
        Sig::NoKey => Refused::NoKey,
        Sig::Bad | Sig::OfOther => Refused::Signature,
    })?;

    // From here on it is our own text.
    let f: Format = serde_json::from_str(&signed).map_err(|_| Refused::Malformed)?;
    if f.format != FORMAT {
        return Err(Refused::NewerFormat);
    }
    let s: Signed = serde_json::from_str(&signed).map_err(|_| Refused::Malformed)?;
    let file = match target {
        Target::MacArm64 => s.files.mac_arm64,
        Target::WindowsX64 => s.files.windows_x64,
    }
    .ok_or(Refused::NoPackage)?;
    let version = Version::parse(&s.version).ok_or(Refused::Malformed)?;
    let sha256 = hex32(&file.sha256).ok_or(Refused::Malformed)?;
    let long = |t: &str| t.chars().count() > NOTES_LIMIT;
    if !is_date(&s.date)
        || long(&s.notes.zh)
        || long(&s.notes.en)
        || !is_file_name(&file.name)
        || file.size == 0
        || file.size > PACKAGE_LIMIT
        || file.system.as_deref().is_some_and(|v| numbers(v).is_none())
    {
        return Err(Refused::Malformed);
    }
    Ok(Release { version, date: s.date, notes_zh: s.notes.zh, notes_en: s.notes.en, target, file: file.name, size: file.size, sha256, system: file.system })
}

/// Whether the downloaded package is the one `release` names: size, hash, and its own signature
/// for this version, file and system.
pub fn check_package(bytes: &[u8], signature: &str, key: &str, release: &Release) -> Result<(), Refused> {
    if bytes.len() as u64 != release.size {
        return Err(Refused::Size);
    }
    if <[u8; 32]>::from(Sha256::digest(bytes)) != release.sha256 {
        return Err(Refused::Hash);
    }
    signed_as(&package_comment(release.version, &release.file, release.target), bytes, signature, key).map_err(|e| match e {
        Sig::NoKey => Refused::NoKey,
        Sig::Bad => Refused::PackageSignature,
        Sig::OfOther => Refused::PackageOther,
    })
}

/// Whether `release` is newer than the version that runs (`current`). The same or an older one
/// is no update, whoever signed it.
pub fn is_newer(release: Version, current: &str) -> bool {
    Version::parse(current).is_some_and(|c| release > c)
}

/// Whether the system (`27.2.1`, `10.0.26100.2605`) is at least `needs`. One that can't be read
/// isn't held against it.
pub fn system_is_enough(needs: Option<&str>, system: &str) -> bool {
    match (needs.and_then(numbers), numbers(system)) {
        (Some(mut n), Some(mut s)) => {
            let len = n.len().max(s.len());
            n.resize(len, 0);
            s.resize(len, 0);
            s >= n
        }
        _ => true,
    }
}

fn numbers(s: &str) -> Option<Vec<u32>> {
    (!s.is_empty() && s.len() <= 40).then_some(())?;
    s.split('.').map(|p| (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse().ok()).flatten()).collect()
}

fn is_date(s: &str) -> bool {
    s.len() == 10 && s.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() })
}

/// Letters, digits, `._-`; not hidden, no way out of its folder.
fn is_file_name(s: &str) -> bool {
    (1..=100).contains(&s.len()) && !s.starts_with(['.', '-']) && !s.contains("..") && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn hex32(s: &str) -> Option<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 64 || !b.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}
