//! What `verify.rs` lets through and what it doesn't. Every key here is made in the test.
#![allow(clippy::unwrap_used)]

use minisign::{KeyAlgorithm, KeyPair};
use sha2::{Digest, Sha256};

use super::verify::*;

pub struct Signer {
    pair: KeyPair,
}

impl Signer {
    pub fn new() -> Self {
        Self { pair: KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519).unwrap() }
    }

    pub fn key(&self) -> String {
        self.pair.pk.to_base64()
    }

    pub fn sign(&self, bytes: &[u8], comment: &str) -> String {
        minisign::sign(None, &self.pair.sk, bytes, Some(comment), Some("DBCubby")).unwrap().to_string()
    }

    /// `latest.json` around `signed`.
    pub fn envelope(&self, signed: &str) -> Vec<u8> {
        serde_json::json!({ "signed": signed, "signature": self.sign(signed.as_bytes(), MANIFEST_COMMENT) }).to_string().into_bytes()
    }

    pub fn package_signature(&self, bytes: &[u8], version: &str, file: &str, target: Target) -> String {
        self.sign(bytes, &package_comment(Version::parse(version).unwrap(), file, target))
    }
}

pub const MAC: &str = "DBCubby_1.19.0_aarch64.app.tar.gz";
pub const WIN: &str = "DBCubby_1.19.0_x64-setup.exe";

pub fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The signed text for `version` with `package` for both systems.
pub fn signed(version: &str, package: &[u8]) -> serde_json::Value {
    let file = |name: &str| serde_json::json!({ "name": name.replace("1.19.0", version), "size": package.len(), "sha256": hex(package) });
    serde_json::json!({
        "format": FORMAT,
        "version": version,
        "date": "2027-01-10",
        "notes": { "zh": "- 新功能", "en": "- New" },
        "files": { "mac-arm64": file(MAC), "windows-x64": file(WIN) },
    })
}

const PACKAGE: &[u8] = b"the package of 1.19.0";

fn read(bytes: &[u8], s: &Signer) -> Result<Release, Refused> {
    read_manifest(bytes, &s.key(), Target::MacArm64)
}

#[test]
fn a_good_one_passes() {
    let s = Signer::new();
    let json = s.envelope(&signed("1.19.0", PACKAGE).to_string());
    let r = read(&json, &s).unwrap();
    assert_eq!((r.version.to_string().as_str(), r.date.as_str(), r.notes_zh.as_str(), r.notes_en.as_str()), ("1.19.0", "2027-01-10", "- 新功能", "- New"));
    assert_eq!(r.path(), "releases/download/v1.19.0/DBCubby_1.19.0_aarch64.app.tar.gz");
    assert_eq!(r.signature_path(), "releases/download/v1.19.0/DBCubby_1.19.0_aarch64.app.tar.gz.minisig");
    assert!(is_newer(r.version, "1.18.0"));
    check_package(PACKAGE, &s.package_signature(PACKAGE, "1.19.0", MAC, Target::MacArm64), &s.key(), &r).unwrap();
    let w = read_manifest(&json, &s.key(), Target::WindowsX64).unwrap();
    assert_eq!(w.file, WIN);
}

/// Every byte of the signed text counts: version, notes, name, size, hash.
#[test]
fn a_changed_manifest_is_refused() {
    let s = Signer::new();
    let good = signed("1.19.0", PACKAGE).to_string();
    let json = String::from_utf8(s.envelope(&good)).unwrap();
    for (from, to) in [("1.19.0", "1.20.0"), ("新功能", "新功能！"), (MAC, "DBCubby_1.19.0_aarch64.app.tar.gy"), (&hex(PACKAGE), &hex(b"other")), ("\\\"size\\\":21", "\\\"size\\\":22")] {
        let bad = json.replacen(from, to, 1);
        assert_ne!(bad, json, "{from}");
        assert_eq!(read(bad.as_bytes(), &s), Err(Refused::Signature), "{from}");
    }
    // Signed with another key, or read with another key than it was signed with.
    let other = Signer::new();
    assert_eq!(read(&other.envelope(&good), &s), Err(Refused::Signature));
    assert_eq!(read(json.as_bytes(), &other), Err(Refused::Signature));
    // The same signed text under a signature of ours made for a package, or without one.
    let as_package = serde_json::json!({ "signed": good, "signature": s.package_signature(good.as_bytes(), "1.19.0", MAC, Target::MacArm64) }).to_string();
    assert_eq!(read(as_package.as_bytes(), &s), Err(Refused::Signature));
    for signature in ["", "untrusted comment: x\nAAAA\ntrusted comment: y\nAAAA"] {
        let j = serde_json::json!({ "signed": good, "signature": signature }).to_string();
        assert_eq!(read(j.as_bytes(), &s), Err(Refused::Signature));
    }
}

/// Only we can say that there is a format this version doesn't know (the window then
/// sends the user to the download page). Without a signature of ours, or with one that is right
/// but of something else, it is what any other forgery is.
#[test]
fn a_newer_format_is_only_ours_to_announce() {
    let s = Signer::new();
    let good = signed("1.19.0", PACKAGE).to_string();
    let signature = s.sign(good.as_bytes(), MANIFEST_COMMENT);
    for forged in [
        serde_json::json!({ "format": "dbcubby-update-2" }),
        serde_json::json!({ "format": "dbcubby-update-2", "whatever": 1 }),
        serde_json::json!({ "signed": good }),
        serde_json::json!({ "signature": signature }),
        serde_json::json!({}),
        serde_json::json!({ "signed": good.replace("dbcubby-update-1", "dbcubby-update-2"), "signature": signature }),
        serde_json::json!({ "signed": "{\"format\":\"dbcubby-update-2\"}", "signature": signature }),
    ] {
        assert_eq!(read(forged.to_string().as_bytes(), &s), Err(Refused::Signature), "{forged}");
    }
    // A properly signed one of today, with another format written next to it: still today's.
    let beside = serde_json::json!({ "format": "dbcubby-update-2", "signed": good, "signature": signature });
    assert!(read(beside.to_string().as_bytes(), &s).is_ok());
    // Ours: whatever else is in it, it is known for what it is.
    for newer in [serde_json::json!({ "format": "dbcubby-update-2" }), serde_json::json!({ "format": "dbcubby-update-2", "version": 7, "files": [] })] {
        assert_eq!(read(&s.envelope(&newer.to_string()), &s), Err(Refused::NewerFormat));
        assert_eq!(read(&Signer::new().envelope(&newer.to_string()), &s), Err(Refused::Signature));
    }
    // The one thing about this layer that can't be changed any more once 1.18.0 is out.
    assert_eq!(MANIFEST_COMMENT, "dbcubby latest.json");
}

/// A trusted comment that was changed after signing doesn't pass either (the "global" signature).
#[test]
fn a_changed_comment_is_refused() {
    let s = Signer::new();
    let good = signed("1.19.0", PACKAGE).to_string();
    let r = read(&s.envelope(&good), &s).unwrap();
    let old = s.package_signature(PACKAGE, "1.17.0", MAC, Target::MacArm64);
    assert_eq!(check_package(PACKAGE, &old, &s.key(), &r), Err(Refused::PackageOther));
    let forged = old.replace("version:1.17.0", "version:1.19.0");
    assert_eq!(check_package(PACKAGE, &forged, &s.key(), &r), Err(Refused::PackageSignature));
}

#[test]
fn a_changed_package_is_refused() {
    let s = Signer::new();
    let r = read(&s.envelope(&signed("1.19.0", PACKAGE).to_string()), &s).unwrap();
    let sig = s.package_signature(PACKAGE, "1.19.0", MAC, Target::MacArm64);
    let mut other = PACKAGE.to_vec();
    other[0] ^= 1;
    assert_eq!(check_package(&other, &sig, &s.key(), &r), Err(Refused::Hash));
    assert_eq!(check_package(&PACKAGE[1..], &sig, &s.key(), &r), Err(Refused::Size));
    assert_eq!(check_package(b"", &sig, &s.key(), &r), Err(Refused::Size));
    // Another key's signature, one for the other system, one for another file, the manifest's.
    let k = s.key();
    assert_eq!(check_package(PACKAGE, &Signer::new().package_signature(PACKAGE, "1.19.0", MAC, Target::MacArm64), &k, &r), Err(Refused::PackageSignature));
    assert_eq!(check_package(PACKAGE, &s.package_signature(PACKAGE, "1.19.0", MAC, Target::WindowsX64), &k, &r), Err(Refused::PackageOther));
    assert_eq!(check_package(PACKAGE, &s.package_signature(PACKAGE, "1.19.0", WIN, Target::MacArm64), &k, &r), Err(Refused::PackageOther));
    assert_eq!(check_package(PACKAGE, &s.sign(PACKAGE, MANIFEST_COMMENT), &k, &r), Err(Refused::PackageOther));
    assert_eq!(check_package(PACKAGE, "not a signature", &k, &r), Err(Refused::PackageSignature));
}

/// The bytes of an old package under the new version's name: the hash says so, and were
/// `latest.json` to name them (a mistake at release), the package's own signature would.
#[test]
fn an_old_package_doesnt_pass_for_a_new_one() {
    let s = Signer::new();
    let old = b"the package of 1.17.0";
    let old_sig = s.package_signature(old, "1.17.0", "DBCubby_1.17.0_aarch64.app.tar.gz", Target::MacArm64);
    let r = read(&s.envelope(&signed("1.19.0", PACKAGE).to_string()), &s).unwrap();
    assert_eq!(check_package(old, &old_sig, &s.key(), &r), Err(Refused::Hash));
    let wrong = read(&s.envelope(&signed("1.19.0", old).to_string()), &s).unwrap();
    assert_eq!(check_package(old, &old_sig, &s.key(), &wrong), Err(Refused::PackageOther));
}

/// An older `latest.json`, properly signed, put up again: nothing to install.
#[test]
fn an_older_or_equal_version_is_no_update() {
    let v = |s: &str| Version::parse(s).unwrap();
    for (release, current, newer) in [
        ("1.18.0", "1.18.0", false), ("1.17.0", "1.18.0", false), ("1.9.9", "1.18.0", false), ("0.99.99", "1.0.0", false),
        ("1.18.1", "1.18.0", true), ("1.19.0", "1.18.9", true), ("2.0.0", "1.99.99", true), ("1.100.0", "1.18.0", true),
    ] {
        assert_eq!(is_newer(v(release), current), newer, "{release} {current}");
    }
    assert!(!is_newer(v("1.19.0"), "not a version"));
}

#[test]
fn versions() {
    for bad in ["", "1", "1.18", "1.18.0.0", "v1.18.0", "1.18.0-beta", "1.18.0 ", "01.18.0", "1.018.0", "1.-1.0", "1.+1.0", "1..0", "1.18.99999999999", "１.18.0"] {
        assert_eq!(Version::parse(bad), None, "{bad}");
    }
    assert_eq!(Version::parse("1.18.0").unwrap().to_string(), "1.18.0");
}

/// Signed by us but not as it should be (the signing tool checks the same way): refused whole.
#[test]
fn fields_of_the_wrong_kind_are_refused() {
    let s = Signer::new();
    let with = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut v = signed("1.19.0", PACKAGE);
        f(&mut v);
        read(&s.envelope(&v.to_string()), &s)
    };
    let file = |v: &mut serde_json::Value, k: &str, to: serde_json::Value| v["files"]["mac-arm64"][k] = to;
    for name in ["", "../x.tar.gz", "a/b.tar.gz", "a\\b.tar.gz", ".hidden", "a b.tar.gz", "a?x=1", "a%2e.gz", "a..b", "-rf", "名字.gz"] {
        assert_eq!(with(&|v| file(v, "name", name.into())), Err(Refused::Malformed), "{name}");
    }
    assert_eq!(with(&|v| file(v, "size", 0.into())), Err(Refused::Malformed));
    assert_eq!(with(&|v| file(v, "size", (PACKAGE_LIMIT + 1).into())), Err(Refused::Malformed));
    assert_eq!(with(&|v| file(v, "size", (-1).into())), Err(Refused::Malformed));
    assert_eq!(with(&|v| file(v, "sha256", "00".into())), Err(Refused::Malformed));
    assert_eq!(with(&|v| file(v, "sha256", hex(PACKAGE).to_uppercase().into())), Err(Refused::Malformed));
    assert_eq!(with(&|v| file(v, "system", "newest".into())), Err(Refused::Malformed));
    assert_eq!(with(&|v| v["version"] = "1.19".into()), Err(Refused::Malformed));
    assert_eq!(with(&|v| v["date"] = "soon".into()), Err(Refused::Malformed));
    assert_eq!(with(&|v| v["notes"]["en"] = "x".repeat(NOTES_LIMIT + 1).into()), Err(Refused::Malformed));
    assert!(with(&|v| v["notes"]["en"] = "字".repeat(NOTES_LIMIT).into()).is_ok());
    assert_eq!(with(&|v| v["files"] = serde_json::json!({ "windows-x64": v["files"]["windows-x64"] })), Err(Refused::NoPackage));
    assert_eq!(with(&|v| v["format"] = 1.into()), Err(Refused::Malformed));
    // A field this version doesn't know is no reason to refuse: the dmg, which only the signing
    // tool's own check reads, and others to come.
    let plain = with(&|_| {}).unwrap();
    assert_eq!(with(&|v| v["dmg"] = serde_json::json!({ "name": "DBCubby_1.19.0_aarch64.dmg", "size": 7, "sha256": hex(b"dmg") })), Ok(plain.clone()));
    assert_eq!(with(&|v| v["later"] = true.into()), Ok(plain.clone()));
    assert_eq!(with(&|v| v["files"]["linux-x64"] = serde_json::json!({ "name": "x" })), Ok(plain));
    assert_eq!(read(b"<html>404</html>", &s), Err(Refused::Malformed));
    assert_eq!(read(&vec![b' '; MANIFEST_LIMIT + 1], &s), Err(Refused::Malformed));
    let good = s.envelope(&signed("1.19.0", PACKAGE).to_string());
    assert_eq!(read_manifest(&good, "", Target::MacArm64), Err(Refused::NoKey));
    assert_eq!(read_manifest(&good, "not a key", Target::MacArm64), Err(Refused::NoKey));
}

#[test]
fn the_oldest_system() {
    for (needs, system, enough) in [
        (Some("12.0"), "27.2.1", true), (Some("12.0"), "12.0", true), (Some("12.0"), "12", true), (Some("13.1"), "13.0.1", false),
        (Some("10.0.17763"), "10.0.26100.2605", true), (Some("10.0.26200"), "10.0.26100.2605", false), (None, "1", true), (Some("12.0"), "", true),
    ] {
        assert_eq!(system_is_enough(needs, system), enough, "{needs:?} {system}");
    }
}
