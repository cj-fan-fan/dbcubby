//! The files of a release, small: an app that does nothing and an installer that is none, with all
//! that is looked at in them.

// Each test program uses some of it.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

use super::shell::folder;

pub const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567-test";

pub fn sha(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn ok(c: &mut Command) -> String {
    let o = c.output().unwrap();
    assert!(o.status.success(), "{c:?}\n{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// What a test build says about itself.
pub fn mark(public: &str) -> String {
    format!("dbcubby-update-build:UPDATE-TEST key={public} from=https://localhost:1/o/r;")
}

fn note(at: &Path, lines: &str, mark: &str) {
    let n = format!("{}.build", at.display());
    fs::write(n, format!("{lines}mark={mark}\ncommit={COMMIT}\n")).unwrap();
}

/// The installer: only what is looked at in one.
pub fn put_setup(dir: &Path, name: &str, version: &str, mark: &str) -> PathBuf {
    let n: Vec<u16> = version.split('.').map(|n| n.parse().unwrap()).collect();
    let mut exe = b"MZ....".to_vec();
    exe.extend([0xbd, 0x04, 0xef, 0xfe, 0, 0, 0, 0]);
    for w in [0, 0, 0, 0, n[1], n[0], 0, n[2]] {
        exe.extend(w.to_le_bytes());
    }
    let at = dir.join(format!("{name}_{version}_x64-setup.exe"));
    fs::write(&at, &exe).unwrap();
    note(&at, &format!("sha256={}\n", sha(&exe)), mark);
    at
}

pub fn put_notes(dir: &Path) {
    fs::write(dir.join("notes.zh.txt"), "说明\n").unwrap();
    fs::write(dir.join("notes.en.txt"), "Notes\n").unwrap();
}

/// An app that is only a program and an Info.plist, signed ad hoc (1.18.0).
pub fn put_app(dir: &Path, app_name: &str, mark: &str) -> PathBuf {
    let work = folder("program");
    let app = dir.join(format!("{app_name}.app"));
    fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    fs::write(work.join("x.c"), format!("const char *volatile m = \"{mark}\"; int main(void) {{ return m[0] == 0; }}")).unwrap();
    ok(Command::new("/usr/bin/cc").arg("-o").arg(app.join("Contents/MacOS/db-client")).arg(work.join("x.c")));
    let plist = "<?xml version=\"1.0\"?><!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\"><plist version=\"1.0\"><dict>\
        <key>CFBundleShortVersionString</key><string>1.18.0</string><key>CFBundleIdentifier</key><string>dev.v118.signing</string>\
        <key>CFBundleExecutable</key><string>db-client</string><key>LSMinimumSystemVersion</key><string>12.0</string></dict></plist>";
    fs::write(app.join("Contents/Info.plist"), plist).unwrap();
    ok(Command::new("/usr/bin/codesign").args(["-s", "-"]).arg(&app));
    fs::remove_dir_all(work).unwrap();
    app
}

/// That app as both packages.
pub fn put_mac(dir: &Path, name: &str, app_name: &str, mark: &str) -> (PathBuf, PathBuf) {
    let work = folder("app");
    put_app(&work.join("stage"), app_name, mark);
    let (tar, dmg) = (dir.join(format!("{name}_1.18.0_aarch64.app.tar.gz")), dir.join(format!("{name}_1.18.0_aarch64.dmg")));
    ok(Command::new("/usr/bin/tar").arg("-czf").arg(&tar).arg("-C").arg(work.join("stage")).arg(format!("{app_name}.app")));
    ok(Command::new("/usr/bin/hdiutil").args(["create", "-quiet", "-volname", "V118", "-fs", "HFS+", "-format", "ULFO", "-srcfolder"]).arg(work.join("stage")).arg(&dmg));
    fs::remove_dir_all(work).unwrap();
    note(&tar, &format!("sha256={}\ndmg-sha256={}\n", sha(&fs::read(&tar).unwrap()), sha(&fs::read(&dmg).unwrap())), mark);
    (tar, dmg)
}
