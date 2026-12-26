//! Why an update can't be looked for, downloaded or installed (1.18.0), and how the window says
//! it. Kept as what happened, not as text: the text is made when it is shown, in the language of
//! that moment. Nothing here holds a proxy's login (`proxy.rs`).

use std::path::PathBuf;

use super::fetch::Fail;
use super::verify::{Refused, Version};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// A build without a key: a development build, or (2.0.0) one somebody built from the source.
    NoUpdates,
    /// `unused_proxy`: the system is set to use a script or a SOCKS proxy, which this app can't.
    Net { fail: Fail, unused_proxy: bool },
    Refused(Refused),
    /// The new version needs a newer system.
    System { version: Version, needs: String, has: String },
    /// This copy can't be updated where it is; found out before anything is downloaded.
    Place(Place),
    Space { needs: u64, free: u64 },
    /// Nothing was changed.
    Unpack { why: String },
    /// The package holds another app or version than it was signed as.
    Contents { why: String },
    CodeSign { why: String },
    Swap { why: String },
    /// Windows: the installer didn't start, or ended before it did anything.
    Start { why: String },
    /// The new one was in place, didn't pass, and the old one is back.
    SwappedBack { why: String },
    /// It didn't pass, and the old one couldn't be put back.
    Stuck { old: PathBuf, why: String },
}

/// Why this copy of the app can't be replaced where it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// Not in an app bundle.
    NoBundle,
    /// macOS runs it from a random read-only place (App Translocation).
    Translocated,
    /// On a disk that can't be written: opened inside the dmg.
    ReadOnly,
    /// Not in 应用程序.
    Elsewhere { at: PathBuf },
    /// The account may not change it.
    NoAccess { at: PathBuf },
    /// Windows: not put there by the installer.
    NotInstalled { at: PathBuf },
}

impl Problem {
    /// For the window's own rules and tests; not shown.
    pub fn code(&self) -> &'static str {
        match self {
            Problem::NoUpdates => "none",
            Problem::Net { .. } => "net",
            Problem::Refused(_) => "refused",
            Problem::System { .. } => "system",
            Problem::Place(_) => "place",
            Problem::Space { .. } => "space",
            Problem::Unpack { .. } => "unpack",
            Problem::Contents { .. } => "contents",
            Problem::CodeSign { .. } => "codesign",
            Problem::Swap { .. } => "swap",
            Problem::Start { .. } => "start",
            Problem::SwappedBack { .. } => "back",
            Problem::Stuck { .. } => "stuck",
        }
    }

    /// Whether the download page is a way out. Not when what GitHub has isn't signed right, isn't
    /// there or isn't what it should be: somebody who got at the account would have put his own
    /// package on that page. Then only: not from there for now, try again later.
    pub fn page_helps(&self) -> bool {
        match self {
            Problem::Net { fail, .. } => fail.is_network(),
            // Ours, and signed: a format or a system that isn't in it.
            Problem::Refused(r) => matches!(r, Refused::NewerFormat | Refused::NoPackage | Refused::NoKey),
            // The rest is about this computer, with a version that has passed.
            _ => true,
        }
    }

    pub fn text(&self) -> String {
        match self {
            Problem::NoUpdates => no_updates().into(),
            Problem::Net { fail, unused_proxy } => {
                let mut t = net_text(fail);
                if *unused_proxy && fail.is_network() {
                    t.push('\n');
                    t.push_str(trs!(UPDATE_UNUSED_PROXY));
                }
                t
            }
            Problem::Refused(r) => refused_text(*r).into(),
            Problem::System { version, needs, has } => tr!(UPDATE_SYSTEM, version, needs, has),
            Problem::Place(p) => place_text(p),
            Problem::Space { needs, free } => tr!(UPDATE_SPACE, needs = mb(*needs), free = mb(*free)),
            Problem::Unpack { why } => tr!(UPDATE_UNPACK, why),
            Problem::Contents { why } => tr!(UPDATE_CONTENTS, why),
            Problem::CodeSign { why } => tr!(UPDATE_MAC_CODESIGN, why),
            Problem::Swap { why } => tr!(UPDATE_SWAP, why),
            Problem::Start { why } => tr!(UPDATE_WIN_START, why),
            Problem::SwappedBack { why } => tr!(UPDATE_SWAPPED_BACK, why),
            Problem::Stuck { old, why } => tr!(UPDATE_STUCK, why, old = old.display()),
        }
    }
}

impl From<Refused> for Problem {
    fn from(r: Refused) -> Self {
        match r {
            Refused::NoKey => Problem::NoUpdates,
            r => Problem::Refused(r),
        }
    }
}

/// A build without a key: a development build, or (2.0.0) one somebody built from the source.
fn no_updates() -> &'static str {
    no_updates_in(cfg!(debug_assertions))
}

fn no_updates_in(debug: bool) -> &'static str {
    if debug {
        trs!(UPDATE_NONE_IN_THIS_BUILD)
    } else {
        trs!(UPDATE_NONE_SELF_BUILT)
    }
}

fn net_text(f: &Fail) -> String {
    match f {
        Fail::NoName { host } => tr!(UPDATE_NO_NAME, host),
        Fail::Unreachable { host, why } => tr!(UPDATE_UNREACHABLE, host, why),
        Fail::Timeout { host } => tr!(UPDATE_TIMEOUT, host),
        Fail::Proxy { at, why } => tr!(UPDATE_PROXY, at, why),
        Fail::ProxyLogin { at } => tr!(UPDATE_PROXY_LOGIN, at),
        Fail::Certificate { host } => tr!(UPDATE_CERTIFICATE, host),
        Fail::Status { host, status: 404 } => tr!(UPDATE_NOT_FOUND, host),
        Fail::Status { host, status } => tr!(UPDATE_STATUS, host, status),
        Fail::Redirect => trs!(UPDATE_REDIRECT).into(),
        Fail::Cut => trs!(UPDATE_CUT).into(),
        Fail::TooLarge => trs!(UPDATE_TOO_LARGE).into(),
        Fail::Garbled => trs!(UPDATE_GARBLED).into(),
    }
}

fn refused_text(r: Refused) -> &'static str {
    match r {
        Refused::Malformed => trs!(UPDATE_MALFORMED),
        Refused::NewerFormat => trs!(UPDATE_NEWER_FORMAT),
        Refused::NoKey => no_updates(),
        Refused::Signature => trs!(UPDATE_SIGNATURE),
        Refused::NoPackage => trs!(UPDATE_NO_PACKAGE),
        Refused::Size | Refused::Hash => trs!(UPDATE_PACKAGE_DIFFERS),
        Refused::PackageSignature => trs!(UPDATE_PACKAGE_SIGNATURE),
        Refused::PackageOther => trs!(UPDATE_PACKAGE_OTHER),
    }
}

fn place_text(p: &Place) -> String {
    let move_it = |why: String| format!("{why}\n{}", trs!(UPDATE_MAC_MOVE_TO_APPLICATIONS));
    match p {
        Place::NoBundle => trs!(UPDATE_MAC_NO_BUNDLE).into(),
        Place::Translocated => move_it(trs!(UPDATE_MAC_TRANSLOCATED).into()),
        Place::ReadOnly => move_it(trs!(UPDATE_MAC_READ_ONLY).into()),
        Place::Elsewhere { at } => move_it(tr!(UPDATE_MAC_ELSEWHERE, at = at.display())),
        Place::NoAccess { at } => tr!(UPDATE_NO_ACCESS, at = at.display()),
        Place::NotInstalled { at } => tr!(UPDATE_WIN_NOT_INSTALLED, at = at.display()),
    }
}

/// `13.9 MB`; both systems' own sizes of a download count 1000 (macOS) or are close enough.
pub fn mb(bytes: u64) -> String {
    let tenths = bytes.div_ceil(100_000);
    if tenths >= 10_000 {
        format!("{}.{} GB", tenths / 10_000, tenths % 10_000 / 1000)
    } else {
        format!("{}.{} MB", tenths / 10, tenths % 10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with_lang, Lang};

    /// A program without updates says why: a development build, or (2.0.0) one somebody built
    /// from the source, which points to the download page for new versions.
    #[test]
    fn without_updates_it_says_which_kind_it_is() {
        for (lang, dev, own) in [(Lang::Zh, "开发版", "自己编译"), (Lang::En, "development build", "self-built")] {
            assert!(with_lang(lang, || no_updates_in(true)).contains(dev));
            let text = with_lang(lang, || no_updates_in(false));
            assert!(text.contains(own) && !text.contains(dev), "{text}");
        }
        assert!(Problem::NoUpdates.page_helps());
    }

    /// Every one says something in both languages, with what it names filled in.
    #[test]
    fn every_problem_has_a_text() {
        let host = || "github.com".to_owned();
        let v = Version::parse("1.19.0");
        let nets = [
            Fail::NoName { host: host() },
            Fail::Unreachable { host: host(), why: "refused".into() },
            Fail::Timeout { host: host() },
            Fail::Proxy { at: "p:1".into(), why: "HTTP 502".into() },
            Fail::ProxyLogin { at: "p:1".into() },
            Fail::Certificate { host: host() },
            Fail::Status { host: host(), status: 404 },
            Fail::Status { host: host(), status: 503 },
            Fail::Redirect,
            Fail::Cut,
            Fail::TooLarge,
            Fail::Garbled,
        ];
        let refused = [Refused::Malformed, Refused::NewerFormat, Refused::Signature, Refused::NoPackage, Refused::Size, Refused::Hash, Refused::PackageSignature, Refused::PackageOther];
        let at = || PathBuf::from("/Users/x/Desktop/DBCubby.app");
        let places = [Place::NoBundle, Place::Translocated, Place::ReadOnly, Place::Elsewhere { at: at() }, Place::NoAccess { at: at() }, Place::NotInstalled { at: at() }];
        let why = || "WHY".to_owned();
        let mut all: Vec<Problem> = nets.into_iter().map(|fail| Problem::Net { fail, unused_proxy: false }).collect();
        all.extend(refused.map(Problem::from));
        all.extend(places.map(Problem::Place));
        all.extend([
            Problem::NoUpdates,
            Problem::System { version: v.unwrap_or_else(|| unreachable!()), needs: "macOS 13".into(), has: "macOS 12.6".into() },
            Problem::Space { needs: 120_000_000, free: 1_000_000 },
            Problem::Unpack { why: why() },
            Problem::Contents { why: why() },
            Problem::CodeSign { why: why() },
            Problem::Swap { why: why() },
            Problem::Start { why: why() },
            Problem::SwappedBack { why: why() },
            Problem::Stuck { old: at(), why: why() },
        ]);
        let mut seen = std::collections::HashSet::new();
        for p in &all {
            let (zh, en) = (with_lang(Lang::Zh, || p.text()), with_lang(Lang::En, || p.text()));
            assert!(!zh.contains('{') && !en.contains('{'), "{p:?}: {zh} / {en}");
            assert!(!en.contains(|c| ('\u{4e00}'..'\u{9fff}').contains(&c)), "{en}");
            seen.insert(zh);
        }
        // Size and hash say the same; nothing else does.
        assert_eq!(seen.len(), all.len() - 1);
    }

    /// What isn't signed by us doesn't send anybody to the download page, in words or by a button.
    #[test]
    fn only_what_is_ours_leads_to_the_download_page() {
        let both = |p: &Problem| with_lang(Lang::Zh, || p.text()) + &with_lang(Lang::En, || p.text());
        for r in [Refused::Malformed, Refused::Signature, Refused::Size, Refused::Hash, Refused::PackageSignature, Refused::PackageOther] {
            let p = Problem::Refused(r);
            assert!(!p.page_helps(), "{r}");
            let t = both(&p);
            assert!(t.contains("先不要从下载页安装，过一天再试") && t.contains("Don’t install from the download page for now"), "{t}");
        }
        let host = || "github.com".to_owned();
        for fail in [Fail::Status { host: host(), status: 404 }, Fail::Status { host: host(), status: 500 }, Fail::Redirect, Fail::TooLarge, Fail::Garbled] {
            let p = Problem::Net { fail, unused_proxy: false };
            assert!(!p.page_helps() && !both(&p).contains("下载页"), "{p:?}");
        }
        for p in [Problem::Refused(Refused::NewerFormat), Problem::Net { fail: Fail::NoName { host: host() }, unused_proxy: false }, Problem::Place(Place::NoBundle), Problem::Swap { why: "x".into() }] {
            assert!(p.page_helps(), "{p:?}");
        }
    }

    #[test]
    fn a_proxy_that_is_not_used_is_named_when_it_may_be_the_reason() {
        let p = |fail| with_lang(Lang::Zh, || Problem::Net { fail, unused_proxy: true }.text());
        assert!(p(Fail::Timeout { host: "github.com".into() }).contains("PAC"));
        assert!(!p(Fail::Redirect).contains("PAC"));
    }

    #[test]
    fn sizes() {
        for (n, want) in [(0, "0.0 MB"), (1, "0.1 MB"), (13_900_000, "13.9 MB"), (999_900_000, "999.9 MB"), (1_000_000_000, "1.0 GB"), (12_340_000_000, "12.3 GB")] {
            assert_eq!(mb(n), want);
        }
    }
}
