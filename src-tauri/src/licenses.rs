//! 开源组件 (2.0.0): DBCubby's own license and those of everything from elsewhere in it, as
//! build.rs put them in, compressed. macOS: 帮助 › 开源组件; Windows: the button in 关于.

use std::io::Read;

static TEXT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/licenses.txt.gz"));

/// The whole text.
pub fn text() -> String {
    let mut out = String::new();
    // It was compressed by build.rs from text files: only a broken build could fail here.
    if flate2::read::GzDecoder::new(TEXT).read_to_string(&mut out).is_err() {
        out.clear();
    }
    out
}

#[tauri::command]
pub fn open_source_licenses() -> String {
    text()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use sha2::{Digest, Sha256};

    const NOTICES: &str = include_str!("../../THIRD-PARTY-NOTICES.txt");

    /// The same as `fingerprint` in scripts/third-party-notices.mjs: every package of both lock
    /// files but the program itself, whose version changes with every release.
    fn fingerprint(cargo_lock: &str, package_lock: &str) -> String {
        let mut rust = Vec::new();
        let mut one: Option<[Option<String>; 3]> = None;
        for line in cargo_lock.split('\n') {
            if line.trim() == "[[package]]" {
                rust.extend(one.take());
                one = Some([None, None, None]);
                continue;
            }
            let line = line.trim_end();
            for (i, key) in ["name", "version", "source"].iter().enumerate() {
                let value = line.strip_prefix(&format!("{key} = \"")).and_then(|v| v.strip_suffix('"'));
                if let (Some(o), Some(v)) = (one.as_mut(), value) {
                    o[i] = Some(v.to_owned());
                }
            }
        }
        rust.extend(one);
        let mut rust: Vec<String> = rust
            .into_iter()
            .filter(|[n, _, s]| !(n.as_deref() == Some("db-client") && s.is_none()))
            .map(|[n, v, s]| format!("{} {} {}", n.unwrap_or_default(), v.unwrap_or_default(), s.unwrap_or_default()))
            .collect();
        let lock: serde_json::Value = serde_json::from_str(package_lock).unwrap();
        let mut npm: Vec<String> = lock["packages"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(k, _)| !k.is_empty())
            .map(|(k, v)| format!("{k} {}", v["version"].as_str().unwrap_or_default()))
            .collect();
        rust.sort();
        npm.sort();
        let text = [rust.join("\n"), String::new(), npm.join("\n")].join("\n");
        let hash = Sha256::digest(text.as_bytes());
        hash.iter().take(8).map(|b| format!("{b:02x}")).collect()
    }

    /// THIRD-PARTY-NOTICES.txt was made from the lock files as they are: after a dependency
    /// changes, `node scripts/third-party-notices.mjs` has to be run again.
    #[test]
    fn the_notices_are_made_from_these_lock_files() {
        let now = fingerprint(include_str!("../Cargo.lock"), include_str!("../../package-lock.json"));
        let written = NOTICES.lines().find_map(|l| l.strip_prefix("Lock files: ")).unwrap();
        assert_eq!(written, now, "依赖变了：运行 node scripts/third-party-notices.mjs，再提交 THIRD-PARTY-NOTICES.txt");
    }

    /// A release changes the program's own version only; one more package is a change.
    #[test]
    fn the_fingerprint_is_of_the_dependencies() {
        let cargo = "version = 4\n\n[[package]]\nname = \"db-client\"\nversion = \"1.18.0\"\n\n[[package]]\nname = \"zip\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
        let npm = r#"{"packages":{"":{"version":"1.18.0"},"node_modules/react":{"version":"19.0.0"}}}"#;
        let a = fingerprint(cargo, npm);
        assert_eq!(a, fingerprint(&cargo.replace("1.18.0", "2.0.0"), &npm.replace("1.18.0", "2.0.0")));
        assert_ne!(a, fingerprint(&cargo.replace("zip\"\nversion = \"1.0.0", "zip\"\nversion = \"1.0.1"), npm));
        assert_ne!(a, fingerprint(cargo, &npm.replace("19.0.0", "19.0.1")));
        assert_eq!(a.len(), 16);
    }

    /// The note on the name and the bear says the same in both languages: it asks for another name
    /// and icon, and adds no condition to the code.
    #[test]
    fn the_note_on_the_name_asks_in_both_languages() {
        let note = include_str!("../../TRADEMARKS.md");
        let (en, zh) = note.split_once("\n---\n").unwrap();
        for (text, asks) in [(en, "please give it another name and another icon"), (zh, "请换一个名字和图标")] {
            assert!(text.contains(asks), "{asks}");
        }
        for (text, said) in [(en, "section 7(e)"), (zh, "第 7 条第 e 项"), (en, "section 5(a)"), (zh, "第 5 条第 a 项")] {
            assert!(text.contains(said), "{said}");
        }
        for condition in ["needs another name", "additional term", "另加一条"] {
            assert!(!note.contains(condition), "{condition}");
        }
    }

    /// What the program shows: its own license, the note on the name and the bear, the additional
    /// permission, and every component's.
    #[test]
    fn everything_is_in_the_program() {
        let t = text();
        let at = |what: &str| t.find(what).unwrap_or_else(|| panic!("没有 {what}"));
        let order = [
            at("free software under the GNU General Public License version 3 only"),
            at("section 7(e)"),
            at("Additional permission under GNU GPL version 3 section 7"),
            at("GNU GENERAL PUBLIC LICENSE\n                       Version 3, 29 June 2007"),
            at("DBCubby: third-party software"),
        ];
        assert!(order.is_sorted(), "{order:?}");
        // Microsoft's terms for the dll the Windows installer carries.
        at("WebView2Loader.dll (Microsoft WebView2 SDK)");
        at("The name of Microsoft Corporation, or the names of its contributors");
        for c in ["\n  tauri ", "\n  rusqlite ", "\n  react ", "\n  cssparser "] {
            at(c);
        }
        assert!(t.len() > 400_000 && TEXT.len() < 150_000, "{} {}", t.len(), TEXT.len());
    }

    /// Code some packages took from elsewhere keeps its own notice, and the compiler, the linker
    /// and the installer bring in code of their own: both are shown too.
    #[test]
    fn notices_from_inside_the_sources_and_from_the_build_are_shown() {
        let t = text();
        let at = |what: &str| t.find(what).unwrap_or_else(|| panic!("没有 {what}"));
        // An MIT notice in an Apache-2.0 crate, and the W3C notice that asks to be shown to users.
        at("== Notices inside source files ==");
        at("Copyright (c) 2017 zeta12ti");
        at("This work is distributed under the W3C® Software License");
        // Found anywhere in a file, not only at the top: someone else's copyright on a few lines.
        at("That library is Copyright (c) 2017\nNikolai Vazquez.");
        at("== Brought in when building and installing (");
        for what in [
            "\n  Rust standard library: ",
            "\n  mingw-w64 runtime: ",
            "\n  libgcc (GCC runtime library): ",
            "\n  NSIS: ",
            "\n  nsis_tauri_utils: ",
            "UNICODE LICENSE V3",
            "LLVM Exceptions to the Apache 2.0 License",
            "Zope Public License (ZPL) Version 2.1",
            "GCC RUNTIME LIBRARY EXCEPTION",
        ] {
            at(what);
        }
    }
}
