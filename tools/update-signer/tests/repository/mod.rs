//! A small repository below /tmp with the scripts and the signing tool as they are now.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::shell::folder;

pub const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

pub fn git(d: &Path, args: &[&str]) -> String {
    let o = Command::new("/usr/bin/git").arg("-C").arg(d).args(["-c", "user.name=v118", "-c", "user.email=v118@localhost", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
    assert!(o.status.success(), "{args:?} {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_owned()
}

/// The scripts and the tool, committed.
pub fn repository() -> PathBuf {
    let d = folder("repository");
    for f in ["scripts", "tools/update-signer/src", "src-tauri/src/update", "docs"] {
        fs::create_dir_all(d.join(f)).unwrap();
    }
    let mut files: Vec<String> = ["tools/update-signer/Cargo.toml", "tools/update-signer/Cargo.lock", "tools/update-signer/.gitignore", "src-tauri/src/update/verify.rs", "docs/CHANGELOG.md", ".gitignore"].map(String::from).into();
    for dir in ["scripts", "tools/update-signer/src"] {
        files.extend(fs::read_dir(format!("{ROOT}/{dir}")).unwrap().map(|e| e.unwrap()).filter(|e| e.path().is_file()).map(|e| format!("{dir}/{}", e.file_name().to_string_lossy())));
    }
    for f in files {
        fs::copy(format!("{ROOT}/{f}"), d.join(&f)).unwrap();
    }
    // The license texts are made from lock files and an interface this one doesn't have.
    fs::write(d.join("scripts/third-party-notices.mjs"), "process.exit(0);\n").unwrap();
    git(&d, &["init", "-q", "-b", "main"]);
    git(&d, &["add", "."]);
    git(&d, &["commit", "-q", "-m", "one"]);
    d
}

pub fn program(at: &Path, text: &str) {
    fs::create_dir_all(at.parent().unwrap()).unwrap();
    fs::write(at, format!("#!/bin/sh\n{text}\n")).unwrap();
    fs::set_permissions(at, fs::Permissions::from_mode(0o755)).unwrap();
}
