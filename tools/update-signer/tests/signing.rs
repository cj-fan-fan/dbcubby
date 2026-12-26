//! Signing a release from beginning to end, with a small app and installer made here, a test key
//! in a keychain file of its own, and somebody changing files in between.

mod packages;
mod shell;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use packages::{ok, put_notes, sha, COMMIT};
use shell::{folder, Shell, TOOL};

/// One key for all of them; its folder goes when the last test is done.
fn key() -> &'static (PathBuf, String) {
    static KEY: OnceLock<(PathBuf, String)> = OnceLock::new();
    extern "C" fn end() {
        let _ = KEY.get().map(|(k, _)| fs::remove_dir_all(k.parent().unwrap()));
    }
    KEY.get_or_init(|| {
        // SAFETY: a function that needs nothing but the static above.
        unsafe { libc::atexit(end) };
        let k = folder("signing-key").join("k.keychain-db");
        let out = ok(Command::new(TOOL).args(["create", "--test-keychain"]).arg(&k));
        (k, out.lines().find(|l| l.starts_with("RW")).unwrap().to_owned())
    })
}

fn mark() -> String {
    packages::mark(&key().1)
}

fn put_setup(dir: &Path, version: &str) -> PathBuf {
    packages::put_setup(dir, "V118", version, &mark())
}

/// The version the newest heading of docs/CHANGELOG.md names, released or not. Signing it is the
/// ordinary case: the tool asks again for a number below a heading there, or far above the one
/// before, so a fixed number here would stop being ordinary as soon as a newer section is written.
fn newest() -> String {
    let log = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/CHANGELOG.md")).unwrap();
    let three = |v: &&str| v.split('.').count() == 3 && v.split('.').all(|n| n.parse::<u32>().is_ok());
    log.lines().filter_map(|l| l.strip_prefix("## ")).filter_map(|l| l.split(['（', ' ', '(']).next()).find(three).unwrap().to_owned()
}

fn put_mac(dir: &Path, app: &str) -> (PathBuf, PathBuf) {
    packages::put_mac(dir, "V118", app, &mark())
}

fn tool(what: &str, dir: &Path, more: &[&str]) -> Output {
    let (keychain, public) = key();
    Command::new(TOOL).arg(what).arg(dir).arg("--test-keychain").arg(keychain).args(["--test-key", public]).args(more).output().unwrap()
}

const WINDOWS: [&str; 2] = ["--test-only", "windows-x64"];

fn made(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.ends_with(".minisig") || n == "latest.json" || n == "SHA256SUMS.txt").collect();
    v.sort();
    v
}

#[track_caller]
fn refused(o: &Output, why: &str) {
    let e = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && e.contains(why), "{e}\n{}", String::from_utf8_lossy(&o.stdout));
}

/// The whole release: signed, checked, and what was changed on the way to the public repository.
#[test]
fn both_systems_and_the_dmg() {
    let d = folder("both");
    let (tar, dmg) = put_mac(&d, "V118 Both");
    let setup = put_setup(&d, "1.18.0");
    put_notes(&d);

    // The two were made from different commits.
    let build = format!("{}.build", setup.display());
    let right = fs::read_to_string(&build).unwrap();
    fs::write(&build, right.replace("commit=0", "commit=f")).unwrap();
    refused(&tool("sign", &d, &[]), "不是从同一个提交打的");
    fs::write(&build, right.replace(COMMIT, "")).unwrap();
    refused(&tool("sign", &d, &[]), "没有提交号");
    fs::write(&build, right).unwrap();
    // Another dmg than the one packed, though the app in it is the same.
    let packed = fs::read(&dmg).unwrap();
    let mut other = packed.clone();
    other.extend([0; 512]);
    fs::write(&dmg, &other).unwrap();
    refused(&tool("sign", &d, &[]), "");
    fs::write(&dmg, &packed).unwrap();
    assert!(made(&d).is_empty());

    let o = tool("sign", &d, &[]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(made(&d), ["SHA256SUMS.txt", "V118_1.18.0_aarch64.app.tar.gz.minisig", "V118_1.18.0_x64-setup.exe.minisig", "latest.json"]);
    assert!(tool("verify", &d, &[]).status.success());

    // The dmg is in the signed part. Changed together with SHA256SUMS.txt, it is still seen.
    let sums = fs::read_to_string(d.join("SHA256SUMS.txt")).unwrap();
    assert!(sums.contains(&sha(&packed)));
    fs::write(&dmg, &other).unwrap();
    fs::write(d.join("SHA256SUMS.txt"), sums.replace(&sha(&packed), &sha(&other))).unwrap();
    refused(&tool("verify", &d, &[]), "V118_1.18.0_aarch64.dmg：和签名时的不是同一个文件");
    fs::write(&dmg, &packed).unwrap();
    // Left out of the list people check by.
    fs::write(d.join("SHA256SUMS.txt"), sums.lines().filter(|l| !l.ends_with(".dmg")).map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    refused(&tool("verify", &d, &[]), "SHA256SUMS.txt 里没有 V118_1.18.0_aarch64.dmg");
    fs::write(d.join("SHA256SUMS.txt"), &sums).unwrap();
    assert!(tool("verify", &d, &[]).status.success());

    // Signed before: not over it.
    refused(&tool("sign", &d, &[]), "这一版签过名");
    // The two packages against each other, as mac-packages.sh does it.
    ok(Command::new(TOOL).arg("same-app").arg(&tar).arg(&dmg));
    fs::remove_dir_all(d).unwrap();
}

/// What is missing is said in Chinese.
#[test]
fn a_file_that_is_missing() {
    let d = folder("missing");
    refused(&tool("sign", &d.join("nothing"), &WINDOWS), "没有这个文件夹");
    refused(&tool("sign", &d, &WINDOWS), "文件夹里没有 …_x64-setup.exe");
    let setup = put_setup(&d, "1.18.0");
    let build = PathBuf::from(format!("{}.build", setup.display()));
    put_notes(&d);
    for n in [build, d.join("notes.en.txt")] {
        let was = fs::read(&n).unwrap();
        fs::remove_file(&n).unwrap();
        let o = tool("sign", &d, &WINDOWS);
        refused(&o, &format!("文件夹里没有 {}", n.file_name().unwrap().to_str().unwrap()));
        assert!(!String::from_utf8_lossy(&o.stderr).contains("No such file"));
        fs::write(n, was).unwrap();
    }
    refused(&tool("verify", &d, &WINDOWS), "文件夹里没有 latest.json");
    assert!(tool("sign", &d, &WINDOWS).status.success());
    fs::remove_dir_all(d).unwrap();
}

/// Something in the folder that isn't part of a release: named, and nothing is signed.
#[test]
fn a_file_nobody_knows() {
    let d = folder("strangers");
    put_setup(&d, "1.18.0");
    put_notes(&d);
    // The package for trying an update, renamed.
    fs::write(d.join("DBCubby_1.18.0_aarch64.zip"), "x").unwrap();
    refused(&tool("sign", &d, &WINDOWS), "不认识的东西：DBCubby_1.18.0_aarch64.zip。没有签名");
    assert!(made(&d).is_empty());
    fs::remove_file(d.join("DBCubby_1.18.0_aarch64.zip")).unwrap();
    // The Finder was in the folder.
    fs::write(d.join(".DS_Store"), "x").unwrap();
    let o = tool("sign", &d, &WINDOWS);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    // Signed before is said as that, not as files nobody knows.
    refused(&tool("sign", &d, &WINDOWS), "这一版签过名");
    fs::remove_dir_all(d).unwrap();
}

/// Both notes, from the first line to the last, before the version is asked for; and nothing in
/// them reaches the terminal but text.
#[test]
fn the_notes_come_before_the_question() {
    let d = folder("notes");
    put_setup(&d, "1.18.0");
    let long: String = (1..=120).map(|n| format!("- 第 {n} 条\n")).collect();
    fs::write(d.join("notes.zh.txt"), format!("开头\n{long}\u{1b}[2J\u{1b}]0;标题\u{7}\u{202e}最后一行\n")).unwrap();
    fs::write(d.join("notes.en.txt"), "{\\rtf1\\ansi First\n- Last line\n").unwrap();
    let mut s = Shell::new();
    let (keychain, public) = key();
    s.paste(&format!("$TOOL sign {} --test-only windows-x64 --test-keychain {} --test-key {public}\n", d.display(), keychain.display()));
    s.until("notes.zh.txt（");
    s.until("开头\n- 第 1 条\n");
    s.until("- 第 120 条\n[2J]0;标题最后一行\n");
    s.until("notes.zh.txt 里有 4 个看不见的控制字符");
    s.until("notes.en.txt（");
    s.until("{\\rtf1\\ansi First\n- Last line\n");
    s.until("再按回车：");
    let raw = String::from_utf8_lossy(s.raw()).into_owned();
    assert!(!raw.contains("\u{1b}[2J") && !raw.contains("\u{1b}]0;标题") && !raw.contains('\u{202e}'), "{raw}");
    s.paste("\n");
    assert_eq!(s.back(), 1);
    assert!(made(&d).is_empty());
    s.end();
    fs::remove_dir_all(d).unwrap();
}

fn sign_in(s: &mut Shell, d: &Path) {
    let (keychain, public) = key();
    s.command(&format!("$TOOL sign {} --test-only windows-x64 --test-keychain {} --test-key {public}", d.display(), keychain.display()), "再按回车：");
}

/// A file that changes while the question waits is not signed, and nothing is left behind.
#[test]
fn changed_after_the_check() {
    let mut s = Shell::new();
    let version = newest();
    for change in ["setup", "notes", "build", "gone"] {
        let d = folder("changed");
        let setup = put_setup(&d, &version);
        put_notes(&d);
        sign_in(&mut s, &d);
        match change {
            "setup" => fs::write(&setup, "nobody checked this").unwrap(),
            "notes" => fs::write(d.join("notes.zh.txt"), "别的说明").unwrap(),
            "build" => fs::write(format!("{}.build", setup.display()), "x").unwrap(),
            _ => fs::remove_file(&setup).unwrap(),
        }
        s.paste(&format!("{version}\n"));
        s.until("核对以后变了");
        assert_eq!(s.back(), 1, "{change}");
        assert!(made(&d).is_empty(), "{change}: {:?}", made(&d));
        fs::remove_dir_all(d).unwrap();
    }
    s.end();
}

/// The question before signing is the version number; an odd one is asked for twice.
#[test]
fn the_version_is_typed() {
    let mut s = Shell::new();
    let d = folder("typed");
    let version = newest();
    put_setup(&d, &version);
    put_notes(&d);
    for wrong in ["签名\n", "1.18\n", "1.17.0\n"] {
        sign_in(&mut s, &d);
        s.paste(wrong);
        s.until(&format!("输入的不是文件的版本号（{version}），没有签名"));
        assert_eq!(s.back(), 1);
    }
    assert!(made(&d).is_empty());
    sign_in(&mut s, &d);
    s.paste(&format!("{version}\n"));
    s.until(&format!("DBCubby {version} 签好了"));
    assert_eq!(s.back(), 0);
    fs::remove_dir_all(d).unwrap();

    let d = folder("odd");
    put_setup(&d, "60000.0.0");
    put_notes(&d);
    for (again, answer, code, files) in [("\n", "什么都没有输入", 1, 0), ("60000.0.0\n", "DBCubby 60000.0.0 签好了", 0, 3)] {
        sign_in(&mut s, &d);
        s.paste("60000.0.0\n");
        s.until("大得太多");
        s.until("再输入一次：");
        assert!(made(&d).is_empty());
        s.paste(again);
        s.until(answer);
        assert_eq!(s.back(), code);
        assert_eq!(made(&d).len(), files);
    }
    fs::remove_dir_all(d).unwrap();
    s.end();
}

/// Ctrl+C while the dmg is mounted: it isn't afterwards, and the folder in /tmp is gone.
///
/// The dmg is mounted for a moment only. It is looked for over and over without sleeping in
/// between, the terminal read as it fills: a sleep of a few milliseconds can last a fifth of a
/// second on a slow or busy machine, and the moment went by unseen there. Looking is work, like
/// what the tool does while the dmg is mounted, so a slow machine slows both alike.
#[test]
fn stopped_while_the_dmg_is_mounted() {
    let d = folder("stopped");
    let name = format!("V118 Stopped {}", std::process::id());
    put_mac(&d, &name);
    put_notes(&d);
    let (keychain, public) = key();
    let mut s = Shell::new();
    let mounted = || fs::read_dir("/private/tmp").unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("dbcubby-sign.")).map(|e| e.path().join("dmg")).find(|p| p.join(format!("{name}.app")).exists());
    s.paste(&format!("$TOOL sign {} --test-only mac-arm64 --test-keychain {} --test-key {public}\n", d.display(), keychain.display()));
    // Until it is seen, or the tool has gone past it: it asks for the version, or it has ended
    // (the prompt again).
    let gone_past = |s: &Shell| {
        let screen = s.screen();
        screen.contains("输入这一版的版本号") || screen.matches("READY> ").count() > 1
    };
    let mut at = None;
    while at.is_none() {
        at = mounted();
        // The tool waits for a terminal that doesn't read.
        if s.read_now() && gone_past(&s) {
            break;
        }
    }
    s.paste("\x03");
    s.until("已取消");
    assert_eq!(s.back(), 130);
    let at = at.expect("没有看到挂上的 dmg");
    assert!(!at.parent().unwrap().exists() && mounted().is_none());
    assert!(!ok(&mut Command::new("/sbin/mount")).contains(at.to_str().unwrap()));
    assert!(made(&d).is_empty());
    s.end();
    fs::remove_dir_all(d).unwrap();
}
