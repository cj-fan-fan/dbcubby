//! Where updates come from and whose signature counts (1.18.0). Both are written into the program
//! when it is built: no environment variable, setting or file changes them afterwards.
//!
//! - The address is the public repository ([`super::site::REPO`]).
//! - The public key is `src-tauri/update-key.pub` (`build.rs`). Only an official build has it in
//!   the program (2.0.0): the packaging scripts make those, and without the file they stop with an
//!   error. Any other build is self-built (development builds, tests, anybody's own build from the
//!   source): no key, so no updates ([`super::kind`]).
//! - The Cargo feature `update-test` builds a test version instead, with an address on this
//!   computer, a key and a certificate of the test's own (`DBCUBBY_TEST_*`, read by `build.rs`).
//!   None of that code is in a normal build. [`stamp`] is how a finished program is told apart:
//!   the packaging scripts and the signing tool look for it in the program's bytes.

use std::time::Duration;

use rustls::RootCertStore;

/// A test build (it says so in 关于 and in the update window).
pub const TEST: bool = cfg!(feature = "update-test");

/// The address below which everything of a release is, the key, and who may vouch for the server.
pub struct Source {
    pub base: String,
    pub key: String,
    pub roots: RootCertStore,
    pub waits: Waits,
}

/// How long to wait.
#[derive(Clone, Copy)]
pub struct Waits {
    /// To connect (proxy and TLS too) and hear the first words of an answer.
    pub connect: Duration,
    /// The longest silence while a file comes in.
    pub stall: Duration,
    /// All of a small file (`latest.json`, a signature): one byte now and then isn't silence.
    pub small: Duration,
}

impl Waits {
    pub const NORMAL: Waits = Waits { connect: Duration::from_secs(20), stall: Duration::from_secs(30), small: Duration::from_secs(60) };
}

/// The public key this program was built with; empty in a self-built program.
pub const KEY: &str = env!("DBCUBBY_UPDATE_KEY");

/// Built from the source by somebody, not by the packaging scripts (2.0.0): it says 自己编译 in
/// 关于 and doesn't update itself. (Development builds are too, and say 开发版 instead.)
pub const SELF_BUILT: bool = cfg!(dbcubby_self_built);

#[cfg(not(feature = "update-test"))]
const STAMP: &str = concat!("dbcubby-update-build:", env!("DBCUBBY_BUILD_KIND"), " key=", env!("DBCUBBY_UPDATE_KEY"), " from=https://github.com/cj-fan-fan/dbcubby;");
#[cfg(feature = "update-test")]
const STAMP: &str = concat!("dbcubby-update-build:UPDATE-TEST key=", env!("DBCUBBY_UPDATE_KEY"), " from=", env!("DBCUBBY_UPDATE_BASE"), ";");

/// The version (2.0.0), for scripts/check-build.sh `--version` to compare with the one the package
/// is meant to have.
const VERSION_MARK: &str = concat!("dbcubby-version:", env!("DBCUBBY_VERSION"), ";");

/// What kind of build this is, in one piece of text that is in the program as it is (and the
/// version, in another).
pub fn stamp() -> &'static str {
    std::hint::black_box(VERSION_MARK);
    std::hint::black_box(STAMP)
}

/// Whether this build can update itself.
pub fn has_updates() -> bool {
    !KEY.is_empty()
}

#[cfg(not(feature = "update-test"))]
pub fn source() -> Source {
    Source { base: super::site::REPO.to_owned(), key: KEY.to_owned(), roots: crate::ai::http::mozilla_roots(), waits: Waits::NORMAL }
}

#[cfg(feature = "update-test")]
pub fn source() -> Source {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    let mut roots = RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(include_bytes!(env!("DBCUBBY_UPDATE_CA"))).flatten() {
        let _ = roots.add(c);
    }
    Source { base: env!("DBCUBBY_UPDATE_BASE").to_owned(), key: KEY.to_owned(), roots, waits: Waits::NORMAL }
}

/// Test builds: the folder an app may be updated in besides 应用程序 (macOS).
#[cfg(feature = "update-test")]
pub const EXTRA_FOLDER: Option<&str> = Some(env!("DBCUBBY_UPDATE_FOLDER"));
#[cfg(not(feature = "update-test"))]
pub const EXTRA_FOLDER: Option<&str> = None;

#[cfg(test)]
mod tests {
    use super::*;

    /// The stamp says what `source` uses. (Tests are normal builds, self-built.) Not with
    /// `--features update-test`, where it couldn't compile and would keep every other test there
    /// from running.
    #[cfg(not(feature = "update-test"))]
    #[test]
    fn the_stamp_is_what_is_used() {
        const { assert!(!TEST) };
        let s = source();
        assert_eq!(stamp(), format!("dbcubby-update-build:self-built key={} from={};", s.key, s.base));
        assert_eq!(s.base, "https://github.com/cj-fan-fan/dbcubby");
        assert!(EXTRA_FOLDER.is_none());
        const { assert!(SELF_BUILT) };
    }

    /// One version number for the whole program (2.0.0): what the window and the updater use
    /// (tauri.conf.json, or what the packaging gives with --config) is also what the AI tool's
    /// side (`db-client --mcp`) compares with a pending update. Cargo.toml's number is left alone by
    /// the packaging, so a package with another number thought no update was under way.
    #[test]
    fn one_version_number() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../../tauri.conf.json")).unwrap();
        assert_eq!(crate::VERSION, conf["version"].as_str().unwrap());
        let shim = include_str!("../agent/shim.rs");
        assert!(!shim.contains(concat!("env!(\"CARGO_", "PKG_VERSION\")")), "the MCP side reads the version from Cargo.toml");
    }

    /// Which kind a build is: official only when the packaging scripts say so, and never together
    /// with the one for trying an update.
    #[test]
    fn the_kind_of_build() {
        use super::super::kind::build_kind;
        assert_eq!(build_kind(false, None), Ok("self-built"));
        assert_eq!(build_kind(false, Some("1")), Ok("official"));
        assert_eq!(build_kind(true, None), Ok("UPDATE-CHECK"));
        assert!(build_kind(true, Some("1")).is_err());
        for odd in ["", "0", "yes", "true", " 1", "1\n"] {
            assert!(build_kind(false, Some(odd)).is_err(), "{odd:?}");
            assert!(build_kind(true, Some(odd)).is_err(), "{odd:?}");
        }
    }

    /// A build made without the packaging scripts (as the tests are, and anybody's own build from
    /// the source) has no key: it doesn't look for updates, and couldn't check one if it did. (A
    /// test build has its test key.)
    #[cfg(not(feature = "update-test"))]
    #[test]
    fn a_self_built_program_takes_no_updates() {
        assert!(!has_updates());
        assert!(KEY.is_empty());
        assert_eq!(stamp(), "dbcubby-update-build:self-built key= from=https://github.com/cj-fan-fan/dbcubby;");
    }

    /// The packaging scripts find the stamp among a program's bytes, and pass only the one with
    /// the repository's key. (In a folder of its own: the repository may have no key yet.)
    #[cfg(unix)]
    #[test]
    fn the_scripts_read_the_stamp() {
        use std::process::Command;
        let d = std::env::temp_dir().join(format!("dbc-stamp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::create_dir_all(d.join("src-tauri")).unwrap();
        let script = d.join("scripts/check-build.sh");
        std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/check-build.sh"), &script).unwrap();
        let program = d.join("program");
        let run = |stamp: &str, args: &[&str]| {
            let mut b = vec![0u8, 0xff, b'\n', 0xe4];
            b.extend(stamp.as_bytes());
            b.extend([0, 0x80, b';', b'\n', 1]);
            std::fs::write(&program, b).unwrap();
            let o = Command::new("/bin/sh").arg(&script).args(args).arg(&program).output().unwrap();
            (o.status.success(), String::from_utf8_lossy(&o.stdout).trim().to_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
        };
        let key = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
        let good = format!("dbcubby-update-build:official key={key} from=https://github.com/cj-fan-fan/dbcubby;");
        assert_eq!(run(stamp(), &["--print"]), (true, stamp().to_owned(), String::new()));
        let (ok, _, why) = run(&good, &[]);
        assert!(!ok && why.contains("update-key.pub"), "{why}");
        std::fs::write(d.join("src-tauri/update-key.pub"), format!("{key}\n")).unwrap();
        assert_eq!(run(&good, &[]), (true, String::new(), String::new()));
        let self_built = [good.replace("official", "self-built"), "dbcubby-update-build:self-built key= from=https://github.com/cj-fan-fan/dbcubby;".to_owned()];
        for bad in [good.replace("official", "UPDATE-TEST"), good.replace("RWQ", "RWR"), good.replace("github.com", "localhost:1"), format!("{good}{}", good.replace("official", "UPDATE-TEST")), String::new()].into_iter().chain(self_built) {
            let (ok, _, why) = run(&bad, &[]);
            assert!(!ok && why.contains("不是用正式公钥编的正式版"), "{bad}: {why}");
        }
        // A mark of any length counts, and one that doesn't end.
        for more in [format!("dbcubby-update-build:UPDATE-TEST key={key} from=https://localhost/{};", "x".repeat(900)), "dbcubby-update-build:x".into()] {
            let (ok, _, why) = run(&format!("{good}\n{more}"), &[]);
            assert!(!ok && why.contains("不是用正式公钥编的正式版"), "{more}: {why}");
        }
        // 2.0.0: the version, when the script is told which one it should be.
        let with = |v: &str| format!("{good}\0dbcubby-version:{v};\0");
        assert_eq!(run(&with("2.0.0"), &["--version", "2.0.0"]), (true, String::new(), String::new()));
        for (bytes, want) in [(with("1.18.0"), "2.0.0"), (good.clone(), "2.0.0"), (format!("{}dbcubby-version:2.0.1;", with("2.0.0")), "2.0.0")] {
            let (ok, _, why) = run(&bytes, &["--version", want]);
            assert!(!ok && why.contains("版本号不是 2.0.0"), "{bytes}: {why}");
        }
        assert!(run(&with("1.17.99").replace("official", "UPDATE-CHECK"), &["--update-check", "--version", "1.17.99"]).0);
        // The one for trying an update: right for that, never to be published, nor the other way round.
        let check = good.replace("official", "UPDATE-CHECK");
        assert_eq!(run(&check, &["--update-check"]), (true, String::new(), String::new()));
        assert!(!run(&check, &[]).0 && !run(&good, &["--update-check"]).0);
        // A folder of the computer it was made on, with the account's name in it.
        let (ok, _, why) = run(&format!("{good}\0/Users/some-body/.cargo/registry/src/x.rs\0/Users/some-body/a"), &[]);
        assert!(!ok && why.contains("/Users/some-body/.cargo/registry/src/x.rs") && why.contains("共 2 处"), "{why}");
        for fine in ["/Users/", "/Users/Shared", "/dbcubby/src/x.rs"] {
            assert!(run(&format!("{good}\0{fine}\0"), &[]).0, "{fine}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// What an update put aside is deleted by its whole name: a pattern could take the user's own
    /// files too. (What it really deletes: in a virtual machine.)
    #[test]
    fn the_installer_deletes_no_pattern() {
        let hooks = include_str!("../../windows/hooks.nsh");
        let code: Vec<&str> = hooks.lines().map(str::trim).filter(|l| !l.starts_with(';')).collect();
        let delete: Vec<&&str> = code.iter().filter(|l| l.starts_with("Delete ") || l.starts_with("RMDir ")).collect();
        assert!(delete.len() > 8 && delete.iter().all(|l| !l.contains(['*', '?'])), "{delete:?}");
        // The one place that looks for them compares the whole name before it deletes.
        assert_eq!(code.iter().filter(|l| l.contains(".dbcubby-old-*")).count(), 1);
        let (_, one) = hooks.split_once("!macro DBC_DELETE_ASIDE").unwrap();
        let (check, _) = one.split_once("Delete \"$INSTDIR\\$OldName\"").unwrap();
        assert!(check.contains("IntFmt $OldEnd \"%08x\" $OldEnd") && check.contains("${If} $OldName == \"${FILE}.dbcubby-old-$OldEnd\""), "{check}");
    }

    /// The box for files in use also comes when the app was opened meanwhile.
    #[test]
    fn the_box_for_files_in_use_names_the_app() {
        for (texts, says) in [(include_str!("../../windows/SimpChinese.nsh"), "如果 ${PRODUCTNAME} 开着，请先退出它"), (include_str!("../../windows/English.nsh"), "If ${PRODUCTNAME} is open, exit it first")] {
            assert!(texts.lines().any(|l| l.starts_with("LangString filesHeld ") && l.contains(says)), "{says}");
        }
    }

    /// The Windows packaging decides the kind of build itself, whatever this terminal has set: the
    /// installer to publish is official, the one scripts/update-check-build.sh asks for is the
    /// UPDATE-CHECK one, a test build is neither. Those lines of the script are run as they stand.
    #[cfg(unix)]
    #[test]
    fn the_windows_packaging_sets_the_kind_of_build_itself() {
        let package = include_str!("../../../scripts/windows-package.sh");
        let from = package.find("\nunset DBCUBBY_OFFICIAL\n").unwrap();
        let to = from + package[from..].find("\nfi\n").unwrap() + 4;
        let lines = &package[from..to];
        for (test, check, kind) in [("", "", "unset 1"), ("", "1.0.0", "1 unset"), ("1.0.0", "", "unset unset")] {
            let script = format!("set -eu\nTEST_VERSION={test}\nCHECK_VERSION={check}\n{lines}\necho \"${{DBCUBBY_UPDATE_CHECK-unset}} ${{DBCUBBY_OFFICIAL-unset}}\"\n");
            let o = std::process::Command::new("sh")
                .args(["-c", &script])
                .env("DBCUBBY_UPDATE_CHECK", "1")
                .env("DBCUBBY_OFFICIAL", "1")
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), kind, "test {test:?} check {check:?}");
        }
    }

    /// A third file in Tauri's installer script stops the packaging, however its line
    /// starts. The check is run as it stands in the script.
    #[cfg(unix)]
    #[test]
    fn a_third_file_in_the_installer_is_noticed() {
        let package = include_str!("../../../scripts/windows-package.sh");
        let check = package.split_once("<<'PY'\n").unwrap().1.split_once("\nPY\n").unwrap().0;
        let d = std::env::temp_dir().join(format!("dbc-nsi-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let nsi = d.join("installer.nsi");
        let says = |more: &str| {
            std::fs::write(&nsi, format!("Section Install\n  File \"${{MAINBINARYSRCPATH}}\"\n  File /a \"/oname=WebView2Loader.dll\" \"x\"\n{more}\n  ReserveFile \"y\"\nSectionEnd\n")).unwrap();
            let o = std::process::Command::new("python3").args(["-I", "-c", check]).arg(&nsi).output().unwrap();
            assert!(!o.status.success());
            String::from_utf8_lossy(&o.stderr).into_owned()
        };
        // Two are right: it goes on, to what else isn't in this one.
        assert!(says("  ; File \"z\"").contains("找不到"));
        for third in ["  File \"z\"", "\tFile \"z\"", " File \"z\"", "File\t\"z\"", "    file /a \"z\""] {
            assert!(says(third).contains("现在是 3 个"), "{third:?}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }
}
