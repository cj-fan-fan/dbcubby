use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// Build info for 关于 DBCubby: the short hash and date of the last commit that changed the
/// app (documentation, examples, test fixtures and scripts do not count). Not the build time:
/// rebuilding the same code must give the same binary, or the keychain asks again
/// (docs/development.md「签名与钥匙串」). Uncommitted changes are not reflected; release builds are made from commits.
fn main() {
    const NOT_APP: &[&str] = &[
        ":(top,exclude)docs",
        ":(top,exclude)*.md",
        ":(top,exclude)examples",
        ":(top,exclude)docker",
        ":(top,exclude)docker-compose*.yml",
        ":(top,exclude)scripts",
        ":(top,exclude)src-tauri/tests",
    ];
    let mut args = vec!["log", "-1", "--format=%h %cs", "--abbrev=7", "--", ":(top)"];
    args.extend_from_slice(NOT_APP);
    // A copy without .git (`git archive`, scripts/windows-package.sh): the same line, worked out
    // by that script by this rule and left in `.build-info` (1.17.0; it said "unknown" before).
    let from_git = git(&args);
    if from_git.is_none() {
        println!("cargo:rerun-if-changed=.build-info");
    }
    let (hash, date) = from_git
        .or_else(|| std::fs::read_to_string(".build-info").ok().map(|s| s.trim().to_owned()))
        .and_then(|s| s.split_once(' ').map(|(h, d)| (h.to_owned(), d.to_owned())))
        .unwrap_or_else(|| ("unknown".into(), String::new()));
    println!("cargo:rustc-env=DB_CLIENT_GIT_HASH={hash}");
    println!("cargo:rustc-env=DB_CLIENT_GIT_DATE={date}");
    // Re-read when a commit is made or the branch changes. In a `git worktree` the HEAD file
    // and its log are in the worktree's own git directory, but the branch itself and
    // packed-refs are in the main repository's: watching only the first left the build line
    // at an old commit there (1.17.0). Only files that exist are named (a missing one would
    // rerun this script on every build).
    if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        let common = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]).unwrap_or_else(|| dir.clone());
        let mut watch = vec![format!("{dir}/HEAD"), format!("{dir}/logs/HEAD")];
        if let Some(head) = git(&["symbolic-ref", "-q", "HEAD"]) {
            watch.push(format!("{dir}/{head}"));
            watch.push(format!("{common}/{head}"));
        }
        watch.push(format!("{dir}/packed-refs"));
        watch.push(format!("{common}/packed-refs"));
        watch.dedup();
        for path in watch.iter().filter(|p| std::path::Path::new(p).exists()) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    version();
    update_key();
    licenses();
    tauri_build::build()
}

/// 开源组件 (2.0.0, `src/licenses.rs`): DBCubby's own license and those of the components in it,
/// compressed into the program. THIRD-PARTY-NOTICES.txt is made by
/// scripts/third-party-notices.mjs; a test fails when the lock files changed and it wasn't.
fn licenses() {
    use std::io::Write;
    let files = ["../TRADEMARKS.md", "../LICENSE-WEBVIEW2.md", "../LICENSE", "../THIRD-PARTY-NOTICES.txt"];
    let mut text = String::from("DBCubby is free software under the GNU General Public License version 3 only, with the two\nadditional terms below. Source code: https://github.com/cj-fan-fan/dbcubby\n");
    for f in files {
        println!("cargo:rerun-if-changed={f}");
        let Ok(t) = std::fs::read_to_string(f) else {
            eprintln!("error: {f} is missing");
            std::process::exit(1)
        };
        text += &format!("\n{}\n\n{}\n", "=".repeat(100), t.trim_end());
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default()).join("licenses.txt.gz");
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    let written = gz.write_all(text.as_bytes()).and_then(|()| gz.finish()).and_then(|bytes| std::fs::write(&out, bytes));
    if let Err(e) = written {
        eprintln!("error: {}: {e}", out.display());
        std::process::exit(1)
    }
}

/// The program's version (2.0.0), one number for everything that names it: tauri.conf.json's, or
/// the one the packaging gives with `--config '{"version":…}'`, which the Tauri CLI passes on in
/// TAURI_CONFIG (tauri-build merges it the same way for the window and the updater). Cargo.toml's
/// number isn't used: the packaging never changes it.
fn version() {
    println!("cargo:rerun-if-changed=tauri.conf.json");
    println!("cargo:rerun-if-env-changed=TAURI_CONFIG");
    let read = |text: &str| serde_json::from_str::<serde_json::Value>(text).ok().and_then(|v| v["version"].as_str().map(str::to_owned));
    let conf = std::fs::read_to_string("tauri.conf.json").unwrap_or_default();
    let given = std::env::var("TAURI_CONFIG").ok().and_then(|t| read(&t));
    let Some(version) = given.or_else(|| read(&conf)) else {
        eprintln!("error: tauri.conf.json has no version");
        std::process::exit(1)
    };
    println!("cargo:rustc-env=DBCUBBY_VERSION={version}");
}

// `build_kind` (2.0.0): official, UPDATE-CHECK or self-built.
include!("src/update/kind.rs");

/// Updates (1.18.0, `src/update/config.rs`): the public key, and for a test build
/// (`--features update-test`) its address, certificate and folder. The two kinds don't mix: a
/// normal build with any `DBCUBBY_TEST_…` set stops, and so does an official build without the key.
/// `DBCUBBY_UPDATE_CHECK=1` (scripts/update-check-build.sh) is the official build in everything but
/// what it says about itself, so that it can't be taken for one to publish. Only the packaging
/// scripts make an official build (`DBCUBBY_OFFICIAL=1`, 2.0.0); any other is self-built and gets
/// no key (`src/update/kind.rs`).
fn update_key() {
    const TEST: [&str; 4] = ["DBCUBBY_TEST_KEY", "DBCUBBY_TEST_BASE", "DBCUBBY_TEST_CA", "DBCUBBY_TEST_FOLDER"];
    for v in TEST {
        println!("cargo:rerun-if-env-changed={v}");
    }
    println!("cargo:rerun-if-env-changed=DBCUBBY_UPDATE_CHECK");
    println!("cargo:rerun-if-env-changed=DBCUBBY_OFFICIAL");
    println!("cargo:rerun-if-changed=update-key.pub");
    println!("cargo:rerun-if-changed=src/update/kind.rs");
    println!("cargo:rustc-check-cfg=cfg(dbcubby_self_built)");
    let stop = |why: &str| -> ! {
        eprintln!("error: {why}");
        std::process::exit(1)
    };
    let var = |v: &str| std::env::var(v).unwrap_or_default();
    // What minisign writes: 42 bytes, base64, "Ed" first.
    let is_key = |k: &str| k.len() == 56 && k.starts_with("RW") && k.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='));
    let key = std::fs::read_to_string("update-key.pub").unwrap_or_default().trim().to_owned();
    if !key.is_empty() && !is_key(&key) {
        stop("src-tauri/update-key.pub 里不是一行更新公钥（scripts/update-key.sh public 会打印）");
    }
    let check = std::env::var_os("DBCUBBY_UPDATE_CHECK").is_some();
    let official = std::env::var_os("DBCUBBY_OFFICIAL").map(|v| v.to_string_lossy().into_owned());
    if std::env::var_os("CARGO_FEATURE_UPDATE_TEST").is_some() {
        if check || official.is_some() {
            stop("DBCUBBY_UPDATE_CHECK 和 DBCUBBY_OFFICIAL 用的是正式公钥和正式地址，不能和 update-test 一起");
        }
        let [test_key, base, ca, folder] = TEST.map(var);
        if !is_key(&test_key) || test_key == key {
            stop("update-test：DBCUBBY_TEST_KEY 要是一把测试公钥，不能是正式的那把");
        }
        let local = ["https://localhost:", "https://127.0.0.1:"].iter().any(|p| base.strip_prefix(p).is_some_and(|r| r.chars().next().is_some_and(|c| c.is_ascii_digit())));
        if !local || base.ends_with('/') {
            stop("update-test：DBCUBBY_TEST_BASE 只能是这台电脑上的 https 地址（https://localhost:端口/…）");
        }
        if !std::path::Path::new(&ca).is_absolute() || !std::path::Path::new(&ca).is_file() {
            stop("update-test：DBCUBBY_TEST_CA 要是测试证书（PEM）的绝对路径");
        }
        println!("cargo:rerun-if-changed={ca}");
        println!("cargo:rustc-env=DBCUBBY_UPDATE_KEY={test_key}");
        println!("cargo:rustc-env=DBCUBBY_UPDATE_BASE={base}");
        println!("cargo:rustc-env=DBCUBBY_UPDATE_CA={ca}");
        println!("cargo:rustc-env=DBCUBBY_UPDATE_FOLDER={folder}");
        return;
    }
    if TEST.iter().any(|v| std::env::var_os(v).is_some()) {
        stop("设了 DBCUBBY_TEST_…，却没有打开 update-test：不知道要的是测试包还是正式包，不编");
    }
    let kind = build_kind(check, official.as_deref()).unwrap_or_else(|why| stop(why));
    if key.is_empty() && kind == "official" {
        stop("没有 src-tauri/update-key.pub（更新用的公钥），不能打正式包。发布的人运行 scripts/update-key.sh create 会得到它，见 docs/release-steps.md");
    }
    if key.is_empty() && kind == "UPDATE-CHECK" {
        stop("没有 src-tauri/update-key.pub（更新用的公钥），打不了试更新用的包");
    }
    // A self-built program gets no key: without one it neither looks for updates nor can verify
    // (and so install) one.
    let key = if kind == "self-built" { "" } else { key.as_str() };
    if kind == "self-built" {
        println!("cargo:rustc-cfg=dbcubby_self_built");
    }
    println!("cargo:rustc-env=DBCUBBY_UPDATE_KEY={key}");
    println!("cargo:rustc-env=DBCUBBY_BUILD_KIND={kind}");
}
