//! The scripts around the signing tool: what they refuse to run or to build. In a small repository
//! of their own below /tmp, with the scripts as they are now. Neither update-key.sh nor
//! update-sign.sh is run here without the test keychain: what they do before the tool starts is
//! run from update-tool.sh, with a tool that only says that it ran.

mod packages;
mod repository;
mod shell;

use std::fs;
use std::path::Path;
use std::process::Command;

use repository::{git, program, repository, ROOT};
use shell::{cargo_env, has_none_of, key, Shell, TOOL};

struct Said {
    ok: bool,
    out: String,
    err: String,
}

fn run(d: &Path, more: &[(&str, &str)], command: &[&str]) -> Said {
    let o = Command::new(command[0]).args(&command[1..]).current_dir("/").env_clear().env("HOME", d).envs(cargo_env()).envs(more.iter().copied()).env("TMPDIR", d.join("tmp")).output().unwrap();
    Said { ok: o.status.success(), out: String::from_utf8_lossy(&o.stdout).into_owned(), err: String::from_utf8_lossy(&o.stderr).into_owned() }
}

/// As with the real key, up to the tool: `build` leaves one that says what it was called with.
fn as_with_the_real_key(d: &Path) -> Said {
    fs::create_dir_all(d.join("tmp")).unwrap();
    let script = r#"set -eu
. "$(dirname "$0")/update-tool.sh"
build() { echo "BUILT"; mkdir -p "$1/release"; printf '#!/bin/sh\necho "RAN $*"\n' >"$1/release/update-signer"; chmod +x "$1/release/update-signer"; }
update_tool create"#;
    run(d, &[], &["/bin/sh", "-c", script, d.join("scripts/update-key.sh").to_str().unwrap()])
}

/// Only what was committed is built and run, and the commit is named.
#[test]
fn the_scripts_check_themselves() {
    let d = repository();
    let tool = git(&d, &["rev-parse", "--short=12", "HEAD"]);
    let r = as_with_the_real_key(&d);
    assert!(r.ok && r.out.contains(&format!("提交 {tool}（")) && r.out.contains("BUILT\nRAN create"), "{}{}", r.out, r.err);
    // The folder it was built in is gone.
    assert_eq!(fs::read_dir(d.join("tmp")).unwrap().count(), 0);

    // Later commits elsewhere, the public key's too, leave the number to compare as it is.
    fs::write(d.join("docs/x.md"), "x").unwrap();
    fs::write(d.join("src-tauri/update-key.pub"), "RWx").unwrap();
    git(&d, &["add", "."]);
    git(&d, &["commit", "-q", "-m", "two"]);
    let r = as_with_the_real_key(&d);
    assert!(r.ok && r.out.contains(&tool), "{}{}", r.out, r.err);

    // What isn't committed stops it before anything is built; other files don't.
    fs::write(d.join("docs/y.md"), "y").unwrap();
    assert!(as_with_the_real_key(&d).ok);
    for f in ["tools/update-signer/src/key.rs", "tools/update-signer/src/new.rs", "tools/update-signer/Cargo.lock", "src-tauri/src/update/verify.rs", "src-tauri/update-key.pub", "scripts/update-sign.sh", "scripts/update-tool.sh"] {
        let at = d.join(f);
        let was = fs::read(&at).ok();
        fs::write(&at, [was.as_deref().unwrap_or_default(), b"\n"].concat()).unwrap();
        let r = as_with_the_real_key(&d);
        assert!(!r.ok && r.err.contains(f) && r.err.contains("没有运行") && !r.out.contains("BUILT"), "{f}: {}{}", r.out, r.err);
        match was {
            Some(b) => fs::write(&at, b).unwrap(),
            None => fs::remove_file(&at).unwrap(),
        }
    }
    assert!(as_with_the_real_key(&d).ok);
    // Not a repository: nothing to compare with.
    fs::remove_dir_all(d.join(".git")).unwrap();
    let r = as_with_the_real_key(&d);
    assert!(!r.ok && r.err.contains("没法核对") && !r.out.contains("BUILT"), "{}{}", r.out, r.err);

    // Both scripts go that way, and no other.
    for s in ["update-key.sh", "update-sign.sh"] {
        let text = fs::read_to_string(format!("{ROOT}/scripts/{s}")).unwrap();
        let code: Vec<&str> = text.lines().filter(|l| !l.starts_with('#') && !l.is_empty()).collect();
        assert!(code.first() == Some(&"set -eu") && code[1] == ". \"$(dirname \"$0\")/update-tool.sh\"" && code.last() == Some(&"update_tool \"$@\"") && !text.contains("cargo"), "{s}");
    }
    fs::remove_dir_all(d).unwrap();
}

/// Without a network and without the crates: what to run once, not what cargo says about it.
#[test]
fn a_computer_without_the_crates() {
    let d = repository();
    let keychain = d.join("k.keychain-db");
    let empty = d.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let r = run(&d, &[("CARGO_HOME", empty.to_str().unwrap())], &["/bin/sh", d.join("scripts/update-key.sh").to_str().unwrap(), "create", "--test-keychain", keychain.to_str().unwrap()]);
    assert!(!r.ok && r.err.contains("请联网运行一次") && r.err.contains(&format!("cargo fetch --locked --manifest-path '{}/tools/update-signer/Cargo.toml'", d.display())), "{}", r.err);
    assert!(!r.err.contains("failed to") && !r.err.contains("offline was specified"), "{}", r.err);
    fs::remove_dir_all(d).unwrap();
}

/// Settings left in the terminal don't change what is built, or where.
#[test]
fn settings_of_the_terminal_do_not_count() {
    let d = repository();
    let keychain = d.join("k.keychain-db");
    let set = [("RUSTC", "/nothing"), ("RUSTC_WRAPPER", "/nothing"), ("RUSTFLAGS", "--not-a-flag"), ("CARGO_BUILD_TARGET", "x86_64-pc-windows-gnu"), ("CARGO_BUILD_RUSTC", "/nothing"), ("CARGO_TARGET_DIR", "/nothing"), ("CARGO_ENCODED_RUSTFLAGS", "--no")];
    let r = run(&d, &set, &["/bin/sh", d.join("scripts/update-key.sh").to_str().unwrap(), "create", "--test-keychain", keychain.to_str().unwrap()]);
    assert!(r.ok && r.out.lines().any(|l| l.starts_with("RW") && l.len() == 56), "{}{}", r.out, r.err);

    // And the backup pasted while it is still being built: not shown, not for the shell.
    fs::remove_dir_all(d.join("tools/update-signer/target")).unwrap();
    let (line, public) = key();
    let mut s = Shell::new();
    s.paste(&format!("{}/scripts/update-key.sh check-backup --test-keychain {} --test-key {public}\n", d.display(), keychain.display()));
    s.wait(700);
    assert!(!s.shows_typing(), "{}", s.screen());
    s.paste(&format!("title\n{line}\n"));
    s.until("（不会显示）：");
    s.paste(&format!("{line}\n"));
    s.until("这份备份是好的");
    assert_eq!(s.back(), 0);
    // The same, stopped with Ctrl+C before the tool runs.
    fs::remove_dir_all(d.join("tools/update-signer/target")).unwrap();
    s.paste(&format!("{}/scripts/update-key.sh check-backup --test-keychain {} --test-key {public}\n", d.display(), keychain.display()));
    s.wait(700);
    s.paste(&format!("{line}\n"));
    s.wait(100);
    s.paste(&format!("\x03{line}\n"));
    assert_ne!(s.back(), 0);
    s.command("stty -a", " echo ");
    let (screen, history) = s.end();
    has_none_of(&screen, &line);
    has_none_of(&history, &line);
    assert!(!screen.contains("command not found") && !screen.contains("no such file"), "{screen}");
    fs::remove_dir_all(d).unwrap();
}

/// The package for the Mac: from a commit, signed by nobody, without this computer's folders.
#[test]
fn release_only_from_a_commit() {
    let d = repository();
    fs::write(d.join("src-tauri/tauri.conf.json"), r#"{"productName":"DBCubby","version":"1.18.0"}"#).unwrap();
    program(&d.join("node_modules/.bin/tauri"), r#"echo "TAURI identity=$APPLE_SIGNING_IDENTITY rustflags=${RUSTFLAGS-none} $*"; echo "C $CFLAGS_aarch64_apple_darwin"; exit 3"#);
    git(&d, &["add", "."]);
    git(&d, &["commit", "-q", "-m", "app"]);
    let release = |more: &[(&str, &str)]| run(&d, more, &["/bin/sh", d.join("scripts/release.sh").to_str().unwrap()]);
    // Whatever this terminal has set.
    let r = release(&[("APPLE_SIGNING_IDENTITY", "Apple Development: Somebody"), ("RUSTFLAGS", "-C opt-level=0")]);
    let h = d.display();
    assert!(r.out.contains("TAURI identity=- rustflags=none build --target aarch64-apple-darwin --bundles app -- --config target.aarch64-apple-darwin.rustflags=["), "{}{}", r.out, r.err);
    assert!(r.out.contains(&format!("\"--remap-path-prefix={h}=/home\"")) && r.out.contains(&format!("\"--remap-path-prefix={h}=/dbcubby\"]")), "{}", r.out);
    assert!(r.out.contains(&format!("-ffile-prefix-map={h}=/dbcubby")), "{}", r.out);
    // Changed, or new and not in a commit.
    for f in ["docs/CHANGELOG.md", "new.rs"] {
        let was = fs::read(d.join(f)).ok();
        fs::write(d.join(f), "changed").unwrap();
        let r = release(&[]);
        assert!(!r.ok && !r.out.contains("TAURI") && r.err.contains(f) && r.err.contains("不能打正式包"), "{f}: {}{}", r.out, r.err);
        match was {
            Some(b) => fs::write(d.join(f), b).unwrap(),
            None => fs::remove_file(d.join(f)).unwrap(),
        }
    }
    assert!(release(&[]).out.contains("TAURI"));
    fs::remove_dir_all(d).unwrap();
}

/// While the tool is being built: the keys that would hand the terminal back to the shell do
/// nothing, and a signal that ends it all the same leaves neither the folder nor the keyboard.
#[test]
fn stopped_while_it_is_being_built() {
    let d = repository();
    let tmp = d.join("tmp");
    fs::create_dir_all(&tmp).unwrap();
    program(
        &d.join("scripts/try.sh"),
        r#"set -eu
. "$(dirname "$0")/update-tool.sh"
build() { echo BUILDING; sleep 2; mkdir -p "$1/release"; printf '#!/bin/sh\necho RAN\n' >"$1/release/update-signer"; chmod +x "$1/release/update-signer"; }
update_tool create"#,
    );
    let start = format!("TMPDIR={} {}/scripts/try.sh\n", tmp.display(), d.display());
    let (line, _) = key();
    let left = || fs::read_dir(&tmp).unwrap().count();
    let mut s = Shell::new();
    // Ctrl+Z and `fg`, Ctrl+\\, Ctrl+Y, Ctrl+T, each with the backup after it.
    for k in ["\x1a", "\x1c", "\x19", "\x14"] {
        s.paste(&start);
        s.until("BUILDING");
        s.paste(k);
        s.wait(300);
        s.paste("fg\n");
        s.wait(200);
        assert!(!s.shows_typing(), "{k:?}: {}", s.screen());
        s.paste(&format!("{line}\n"));
        s.until("RAN");
        assert_eq!((s.back(), left()), (0, 0), "{k:?}");
    }
    for (signal, code) in [(libc::SIGQUIT, 131), (libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        s.paste(&start);
        s.until("BUILDING");
        s.wait(200);
        assert_eq!(left(), 1);
        s.signal(signal);
        s.paste(&format!("{line}\n"));
        assert_eq!((s.back(), left()), (code, 0), "{signal}");
    }
    // The terminal is as it was.
    s.command("stty -a", " echo ");
    let screen = s.screen();
    let stty = &screen[screen.rfind("stty -a").unwrap()..];
    assert!([" icanon ", " isig ", "susp = ^Z", "dsusp = ^Y", "quit = ^\\", "status = ^T"].iter().all(|w| stty.contains(w)), "{stty}");
    let (screen, history) = s.end();
    has_none_of(&screen, &line);
    has_none_of(&history, &line);
    assert!(!screen.contains("not found") && !screen.contains("no such job") && !history.lines().any(|l| l.ends_with("fg")), "{screen}\n{history}");
    fs::remove_dir_all(d).unwrap();
}

/// Whatever is changed while the package is being made: no `.build` that says it is from the
/// commit it started with, so nothing the signing tool would take.
#[test]
fn changed_while_it_is_being_packed() {
    let commit = "git -c user.name=v118 -c user.email=v118@localhost -c commit.gpgsign=false commit -q --allow-empty -m two";
    // `hdiutil` takes its time: all at once.
    std::thread::scope(|s| {
        for (meanwhile, why) in [("", ""), ("echo x >>docs/CHANGELOG.md", "docs/CHANGELOG.md"), ("echo x >new.rs", "new.rs"), (commit, "开始时是提交 ")] {
            s.spawn(move || packed(meanwhile, why));
        }
    });
}

/// release.sh with `meanwhile` run by the build; `why`: what it says when it stops.
fn packed(meanwhile: &str, why: &str) {
    let d = repository();
    let public = key().1;
    fs::write(d.join("src-tauri/tauri.conf.json"), r#"{"productName":"DBCubby","version":"1.18.0"}"#).unwrap();
    fs::write(d.join("src-tauri/update-key.pub"), format!("{public}\n")).unwrap();
    for f in ["scripts/dmg", "tmp"] {
        fs::create_dir_all(d.join(f)).unwrap();
    }
    fs::write(d.join("scripts/dmg/第一次打开请看.txt"), "x").unwrap();
    git(&d, &["add", "."]);
    git(&d, &["commit", "-q", "-m", "app"]);
    fs::write(d.join(".git/info/exclude"), "/made/\n/tmp/\n").unwrap();
    let start = git(&d, &["rev-parse", "HEAD"]);
    // Tauri and cargo: the app is there already, and so is the tool that compares the packages.
    packages::put_app(&d.join("made"), "DBCubby", &format!("dbcubby-update-build:official key={public} from=https://github.com/cj-fan-fan/dbcubby;dbcubby-version:1.18.0;"));
    let bin = d.join("node_modules/.bin");
    program(&bin.join("cargo"), &format!("mkdir -p tools/update-signer/target/release && cp '{TOOL}' tools/update-signer/target/release/"));
    let bundle = d.join("src-tauri/target/aarch64-apple-darwin/release/bundle");
    program(&bin.join("tauri"), &format!("mkdir -p '{0}/macos' && cp -R made/DBCubby.app '{0}/macos/'\n{meanwhile}", bundle.display()));

    let r = run(&d, &[], &["/bin/sh", d.join("scripts/release.sh").to_str().unwrap()]);
    let mut left: Vec<String> = fs::read_dir(bundle.join("dmg")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    left.sort();
    if why.is_empty() {
        assert!(r.ok, "{}{}", r.out, r.err);
        assert_eq!(left, ["DBCubby_1.18.0_aarch64.app.tar.gz", "DBCubby_1.18.0_aarch64.app.tar.gz.build", "DBCubby_1.18.0_aarch64.dmg"]);
        assert!(fs::read_to_string(bundle.join("dmg").join(&left[1])).unwrap().ends_with(&format!("\ncommit={start}\n")));
    } else {
        assert!(!r.ok && r.err.contains(why) && r.err.contains("打包的时候代码变了"), "{meanwhile}: {}{}", r.out, r.err);
        assert!(left.is_empty(), "{meanwhile}: {left:?}");
    }
    fs::remove_dir_all(d).unwrap();
}
