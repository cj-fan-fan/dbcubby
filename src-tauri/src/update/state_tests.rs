//! The way of an update from the first look to the new version, against the server on this
//! computer and an installer that only notes what it is told (`mac_tests.rs` has the real one).
#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::prefs::{Installing, Store, FILE};
use super::problem::{Place, Problem};
use super::proxy::Settings;
use super::state::{Env, Installer, Latest, Phase, Updates, View};
use super::test_server::{Certificates, Reply, Server};
use super::verify::{Release, Target};
use super::verify_tests::{signed, Signer, MAC};

const LATEST: &str = "releases/latest/download/latest.json";
const T0: i64 = 1_800_000_000_000;
const HOUR: i64 = 3_600_000;

#[derive(Default)]
struct Told {
    did: Mutex<Vec<String>>,
    blocked: Mutex<Option<Problem>>,
    fail: Mutex<Option<Problem>>,
}

struct Fake(Arc<Told>);

impl Installer for Fake {
    fn blocked(&self, _: &Release) -> Option<Problem> {
        self.0.blocked.lock().unwrap().clone()
    }
    fn prepare(&self, r: &Release, package: &[u8]) -> Result<(), Problem> {
        self.0.did.lock().unwrap().push(format!("prepare {} {}", r.version, package.len()));
        self.0.fail.lock().unwrap().clone().filter(|p| p.code() == "unpack").map_or(Ok(()), Err)
    }
    fn put_back(&self) {
        self.0.did.lock().unwrap().push("put back".into());
    }
    fn install(&self, r: &Release) -> Result<(), Problem> {
        self.0.did.lock().unwrap().push(format!("install {}", r.version));
        self.0.fail.lock().unwrap().clone().map_or(Ok(()), Err)
    }
    fn last_failure(&self) -> Option<String> {
        None
    }
    fn clean(&self) {}
}

struct World {
    dir: PathBuf,
    server: Server,
    signer: Signer,
    now: Arc<AtomicI64>,
    told: Arc<Told>,
    changed: Arc<AtomicUsize>,
}

impl World {
    async fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("v118_state_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        World { dir, server: Server::start(Arc::new(Certificates::make())).await, signer: Signer::new(), now: Arc::new(AtomicI64::new(T0)), told: Arc::default(), changed: Arc::default() }
    }

    /// The app starting: version 1.18.0 unless said.
    fn start(&self, version: &str) -> Arc<Updates> {
        let (source, now, changed) = (Arc::new(self.server.source(&self.signer.key())), self.now.clone(), self.changed.clone());
        let env = Env {
            enabled: true,
            version: version.into(),
            target: Target::MacArm64,
            system: "15.2".into(),
            system_name: "macOS ",
            source: Box::new(move || super::config::Source { base: source.base.clone(), key: source.key.clone(), roots: source.roots.clone(), waits: super::config::Waits { connect: Duration::from_secs(5), stall: Duration::from_secs(1), small: Duration::from_secs(3) } }),
            proxy: Box::new(Settings::default),
            now: Box::new(move || now.load(Ordering::SeqCst)),
            changed: Box::new(move || {
                changed.fetch_add(1, Ordering::SeqCst);
            }),
            installer: Box::new(Fake(self.told.clone())),
        };
        Arc::new(Updates::new(env, Store::load(&self.dir)))
    }

    fn publish(&self, version: &str, package: &[u8]) {
        let file = MAC.replace("1.19.0", version);
        self.server.publish(LATEST, Reply::File(self.signer.envelope(&signed(version, package).to_string())));
        self.server.publish(&format!("releases/download/v{version}/{file}"), Reply::File(package.to_vec()));
        self.server.publish(&format!("releases/download/v{version}/{file}.minisig"), Reply::File(self.signer.package_signature(package, version, &file, Target::MacArm64).into_bytes()));
    }

    fn asked(&self) -> usize {
        std::mem::take(&mut *self.server.asked.lock().unwrap()).len()
    }

    fn did(&self) -> Vec<String> {
        std::mem::take(&mut *self.told.did.lock().unwrap())
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn version(v: &View) -> Option<&str> {
    v.found.as_ref().map(|f| f.version.as_str())
}

/// (The language of the tests' texts isn't fixed.)
fn zh(u: &Updates) -> View {
    crate::i18n::with_lang(crate::i18n::Lang::Zh, || u.view())
}

fn code(v: &View) -> Option<&str> {
    v.problem.as_ref().map(|p| p.code)
}

#[tokio::test]
async fn found_downloaded_installed_and_said_afterwards() {
    let w = World::new().await;
    let package = vec![7u8; 300_000];
    w.publish("1.19.0", &package);
    let u = w.start("1.18.0");
    assert!(!u.view().offer);
    u.check(false).await;
    let v = u.view();
    assert_eq!((version(&v), v.offer, v.phase, v.latest.clone(), v.last_checked), (Some("1.19.0"), true, Phase::Idle, None, Some(T0)));
    assert_eq!(v.found.as_ref().unwrap().notes.len(), 1);
    // Looking is one small file: the package isn't touched before somebody asks for it.
    assert_eq!(w.asked(), 3);

    let before = w.changed.load(Ordering::SeqCst);
    u.download().await;
    let v = u.view();
    assert_eq!((v.phase, code(&v), v.got), (Phase::Ready, None, 300_000));
    assert!(w.changed.load(Ordering::SeqCst) > before + 3, "the window hears of the progress");
    // It is in memory: nothing on the disk but what the app remembers.
    let files: Vec<_> = std::fs::read_dir(&w.dir).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(files, [FILE]);

    assert!(u.prepare().await);
    assert_eq!(u.view().phase, Phase::Prepared);
    assert!(u.install().await);
    assert_eq!(w.did(), ["prepare 1.19.0 300000", "install 1.19.0"]);

    // The next start is the new version; it says so.
    let u = w.start("1.19.0");
    let o = u.view().outcome.unwrap();
    assert_eq!((o.installed, o.to.as_str(), o.why), (true, "1.19.0", None));
    u.seen();
    assert!(u.view().outcome.is_none());
    assert!(w.start("1.19.0").view().outcome.is_none());
    // Now there is nothing newer.
    u.check(true).await;
    let v = u.view();
    assert_eq!((version(&v), v.latest.clone(), v.offer), (None, latest("1.19.0"), false));
}

fn latest(version: &str) -> Option<Latest> {
    Some(Latest { version: version.into(), date: "2027-01-10".into() })
}

/// Older and the same are no updates, whoever signed them (a `latest.json` put back up).
#[tokio::test]
async fn never_backwards() {
    let w = World::new().await;
    let u = w.start("1.18.0");
    for old in ["1.17.0", "1.18.0", "1.9.9", "0.99.0"] {
        w.publish(old, b"x");
        u.check(true).await;
        let v = u.view();
        assert_eq!((version(&v), v.latest.clone(), code(&v)), (None, latest(old), None), "{old}");
    }
    // Looking by itself says nothing.
    u.closed();
    u.check(false).await;
    assert_eq!(u.view().latest, None);
    u.download().await;
    assert_eq!(u.view().phase, Phase::Idle);
}

/// A failure nobody asked about says nothing; asked for, it says why. Reaching nobody doesn't use
/// up the day, an answer of any kind does.
#[tokio::test]
async fn failures_are_said_only_to_who_asked() {
    let w = World::new().await;
    let u = w.start("1.18.0");
    // GitHub answers, there is no such file.
    u.check(false).await;
    let v = u.view();
    assert_eq!((code(&v), v.latest.clone(), v.last_checked), (None, None, Some(T0)));
    w.now.store(T0 + 1, Ordering::SeqCst);
    u.check(true).await;
    let v = u.view();
    assert_eq!((code(&v), v.last_checked), (Some("net"), Some(T0 + 1)));
    assert!(v.problem.unwrap().text.contains("404"));
    u.closed();
    assert!(u.view().problem.is_none());

    // Signed by somebody else.
    w.server.publish(LATEST, Reply::File(Signer::new().envelope(&signed("9.0.0", b"x").to_string())));
    u.check(true).await;
    let v = u.view();
    assert_eq!((code(&v), version(&v)), (Some("refused"), None));

    // Cut off: nothing was learned, so today's look is still to come.
    w.server.publish(LATEST, Reply::Short(b"{".to_vec(), 500));
    w.now.store(T0 + 2 * HOUR, Ordering::SeqCst);
    u.check(true).await;
    let v = u.view();
    assert_eq!((code(&v), v.last_checked), (Some("net"), Some(T0 + 1)));
}

/// The clock: at the start, then once a day; an hour after a look that reached nobody; not when
/// it is switched off.
#[tokio::test]
async fn when_it_looks_by_itself() {
    let w = World::new().await;
    w.publish("1.18.0", b"x");
    let u = w.start("1.18.0");
    let look = |at: i64| {
        w.now.store(at, Ordering::SeqCst);
        u.is_due()
    };
    assert!(look(T0));
    u.check(false).await;
    assert!(!look(T0) && !look(T0 + 24 * HOUR - 1) && look(T0 + 24 * HOUR));
    // The clock was set back: that look is in the future now, so it doesn't count.
    assert!(look(T0 - 1));

    w.server.publish(LATEST, Reply::Short(Vec::new(), 9));
    w.now.store(T0 + 30 * HOUR, Ordering::SeqCst);
    u.check(false).await;
    assert!(!look(T0 + 30 * HOUR) && !look(T0 + 31 * HOUR - 1) && look(T0 + 31 * HOUR));
    assert!(look(T0 + 24 * HOUR), "an hour that is a day away is no reason to wait");
    // Another start doesn't wait for the hour.
    w.now.store(T0 + 30 * HOUR, Ordering::SeqCst);
    assert!(w.start("1.18.0").is_due());

    u.set_auto(false).unwrap();
    assert!(!look(T0 + 99 * HOUR));
    assert!(!w.start("1.18.0").is_due());
    // Asking still works.
    w.publish("1.19.0", b"x");
    u.check(true).await;
    assert_eq!(version(&u.view()), Some("1.19.0"));
}

#[tokio::test]
async fn put_off_until_the_next_start_and_skipped_until_a_newer_one() {
    let w = World::new().await;
    w.publish("1.19.0", b"x");
    let u = w.start("1.18.0");
    u.check(false).await;
    u.later();
    u.check(false).await;
    assert!(!u.view().offer);
    let u = w.start("1.18.0");
    u.check(false).await;
    assert!(u.view().offer);
    // One that is newer still is told about in the same run.
    u.later();
    w.publish("1.19.1", b"x");
    u.check(false).await;
    assert!(u.view().offer);

    u.skip().unwrap();
    for u in [u, w.start("1.18.0")] {
        u.check(true).await;
        let v = u.view();
        assert_eq!((v.offer, version(&v), v.found.as_ref().unwrap().skipped), (false, Some("1.19.1"), true), "asking shows it all the same");
    }
    w.publish("1.20.0", b"x");
    let u = w.start("1.18.0");
    u.check(false).await;
    let v = u.view();
    assert_eq!((v.offer, version(&v), v.found.as_ref().unwrap().skipped), (true, Some("1.20.0"), false));
}

/// Whatever comes instead of the package, it isn't kept, and the app says which it was.
#[tokio::test]
async fn a_package_that_is_not_the_one() {
    let w = World::new().await;
    let good = vec![1u8; 1000];
    let path = format!("releases/download/v1.19.0/{MAC}");
    let u = w.start("1.18.0");
    let signature = |by: &Signer, bytes: &[u8], version: &str| Reply::File(by.package_signature(bytes, version, MAC, Target::MacArm64).into_bytes());
    let mut changed = good.clone();
    changed[500] ^= 1;
    let mine = &w.signer;
    for (what, package, sig, want, says) in [
        ("another byte", Reply::File(changed.clone()), signature(mine, &changed, "1.19.0"), "refused", "不一样"),
        ("too short", Reply::File(good[..999].to_vec()), signature(mine, &good, "1.19.0"), "refused", "不一样"),
        ("too long", Reply::File(vec![1u8; 1001]), signature(mine, &good, "1.19.0"), "net", "大"),
        ("endless", Reply::Endless, signature(mine, &good, "1.19.0"), "net", "大"),
        ("cut", Reply::Short(good[..500].to_vec(), 1000), signature(mine, &good, "1.19.0"), "net", "断"),
        ("stalls", Reply::Stalls(good[..500].to_vec(), 1000), signature(mine, &good, "1.19.0"), "net", "太久"),
        ("signed by another", Reply::File(good.clone()), signature(&Signer::new(), &good, "1.19.0"), "refused", "签名"),
        ("an older one's signature", Reply::File(good.clone()), signature(mine, &good, "1.18.0"), "refused", "别的版本"),
        ("no signature", Reply::File(good.clone()), Reply::Status(404), "net", "404"),
        ("gone", Reply::Status(404), signature(mine, &good, "1.19.0"), "net", "404"),
        ("down", Reply::Status(503), signature(mine, &good, "1.19.0"), "net", "503"),
        ("plain http", Reply::To(format!("http://localhost:{}/x", w.server.port)), signature(mine, &good, "1.19.0"), "net", "HTTPS"),
    ] {
        w.publish("1.19.0", &good);
        w.server.publish(&path, package);
        w.server.publish(&format!("{path}.minisig"), sig);
        u.check(true).await;
        u.download().await;
        let v = zh(&u);
        assert_eq!((v.phase, code(&v)), (Phase::Idle, Some(want)), "{what}: {:?}", v.problem);
        assert!(v.problem.as_ref().unwrap().text.contains(says), "{what}: {:?}", v.problem);
        assert!(!u.prepare().await, "{what}");
    }
    assert!(w.did().is_empty(), "the installer never heard of any of them");
    // And the right one after all that.
    w.publish("1.19.0", &good);
    u.download().await;
    assert_eq!((u.view().phase, code(&u.view())), (Phase::Ready, None));
}

#[tokio::test]
async fn a_download_can_be_cancelled() {
    let w = World::new().await;
    let good = vec![1u8; 100_000];
    w.publish("1.19.0", &good);
    let u = w.start("1.18.0");
    u.check(false).await;
    w.server.publish(&format!("releases/download/v1.19.0/{MAC}"), Reply::Stalls(good[..50_000].to_vec(), 100_000));
    let (a, b) = (u.clone(), u.clone());
    tokio::join!(a.download(), async move {
        while b.view().got == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        b.cancel();
    });
    let v = u.view();
    assert_eq!((v.phase, code(&v), version(&v)), (Phase::Idle, None, Some("1.19.0")));
    // Again from the start.
    w.publish("1.19.0", &good);
    u.download().await;
    assert_eq!(u.view().phase, Phase::Ready);
}

/// What can't be updated is known before a byte of the package is asked for.
#[tokio::test]
async fn a_place_that_can_not_be_updated_is_said_first() {
    let w = World::new().await;
    w.publish("1.19.0", b"x");
    *w.told.blocked.lock().unwrap() = Some(Problem::Place(Place::Translocated));
    let u = w.start("1.18.0");
    u.check(false).await;
    let v = u.view();
    assert_eq!((v.offer, v.blocked.map(|b| b.code)), (true, Some("place")));
    w.asked();
    u.download().await;
    assert_eq!((w.asked(), u.view().phase), (0, Phase::Idle));

    // A system that is too old: not offered by itself, said when asked.
    let mut s = signed("1.20.0", b"x");
    s["files"]["mac-arm64"]["system"] = "99.0".into();
    w.server.publish(LATEST, Reply::File(w.signer.envelope(&s.to_string())));
    u.check(true).await;
    let v = u.view();
    assert_eq!((v.offer, version(&v)), (false, Some("1.20.0")));
    let b = v.blocked.unwrap();
    assert_eq!(b.code, "system");
    assert!(b.text.contains("macOS 99.0") && b.text.contains("macOS 15.2"), "{}", b.text);
}

#[tokio::test]
async fn staying_and_failing_leave_the_package_for_another_try() {
    let w = World::new().await;
    w.publish("1.19.0", b"x");
    let u = w.start("1.18.0");
    u.check(false).await;
    u.download().await;
    // The user stays at one of the questions.
    assert!(u.prepare().await);
    u.put_back().await;
    assert_eq!((u.view().phase, w.did()), (Phase::Ready, vec!["prepare 1.19.0 1".into(), "put back".into()]));
    // Nothing is installed that wasn't prepared.
    assert!(!u.install().await);
    assert!(w.did().is_empty());

    // No room to unpack; then the exchange fails; each time another try is possible.
    *w.told.fail.lock().unwrap() = Some(Problem::Unpack { why: "No space left on device".into() });
    assert!(!u.prepare().await);
    assert_eq!((u.view().phase, code(&u.view())), (Phase::Ready, Some("unpack")));
    *w.told.fail.lock().unwrap() = Some(Problem::Swap { why: "Operation not permitted".into() });
    assert!(u.prepare().await);
    w.did();
    assert!(!u.install().await);
    assert_eq!((u.view().phase, code(&u.view()), w.did()), (Phase::Ready, Some("swap"), vec!["install 1.19.0".into(), "put back".into()]));
    // Said here and now, so not again at the next start.
    assert!(w.start("1.18.0").view().outcome.is_none());
    // What is left of the old app isn't thrown away.
    *w.told.fail.lock().unwrap() = Some(Problem::Stuck { old: "/x".into(), why: "y".into() });
    assert!(u.prepare().await);
    w.did();
    assert!(!u.install().await);
    assert_eq!(w.did(), ["install 1.19.0"]);
}

/// The old version starts again after an installation that didn't come to its end.
#[tokio::test]
async fn an_installation_that_did_not_happen_is_said() {
    let w = World::new().await;
    let note = |from: &str, to: &str| {
        Store::load(&w.dir).change(|p| p.installing = Some(Installing { from: from.into(), to: to.into(), at: T0, done: false, more: Default::default() })).unwrap();
    };
    note("1.18.0", "1.19.0");
    let u = w.start("1.18.0");
    let o = u.view().outcome.unwrap();
    assert_eq!((o.installed, o.to.as_str(), o.why.is_some()), (false, "1.19.0", true));
    u.seen();
    assert!(w.start("1.18.0").view().outcome.is_none());
    // Another version was installed by hand in between: nothing to say.
    note("1.18.0", "1.19.0");
    assert!(w.start("1.20.0").view().outcome.is_none());
}

/// “Updated to …” is said by one start, not by every one until somebody closes it;
/// and an older version installed by hand afterwards doesn't say that the newer one failed.
#[tokio::test]
async fn an_installation_that_went_well_is_said_once() {
    let w = World::new().await;
    let note = || Store::load(&w.dir).change(|p| p.installing = Some(Installing { from: "1.18.0".into(), to: "1.19.0".into(), at: T0, done: false, more: Default::default() })).unwrap();
    note();
    let u = w.start("1.19.0");
    let told = w.changed.load(Ordering::SeqCst);
    u.shown();
    assert!(u.view().outcome.unwrap().installed, "for this run it stays");
    assert_eq!(w.changed.load(Ordering::SeqCst), told);
    assert!(w.start("1.19.0").view().outcome.is_none());

    // It ended before its window showed: the next start says it, and 1.18.0 put back by hand
    // knows that 1.19.0 had been there.
    note();
    drop(w.start("1.19.0"));
    assert!(w.start("1.19.0").view().outcome.unwrap().installed);
    assert!(w.start("1.18.0").view().outcome.is_none());
    // One that failed isn't taken as read by being on the screen.
    note();
    w.start("1.18.0").shown();
    assert!(!w.start("1.18.0").view().outcome.unwrap().installed);
}

/// A server that keeps it waiting for ever doesn't keep it from the next look.
#[tokio::test]
async fn a_look_comes_to_an_end() {
    let w = World::new().await;
    let u = w.start("1.18.0");
    w.server.publish(LATEST, Reply::Drips(Duration::from_millis(100)));
    u.check(true).await;
    let v = u.view();
    assert_eq!((v.phase, code(&v), v.last_checked), (Phase::Idle, Some("net"), None));
    // The signature of a package is as small a file.
    w.publish("1.19.0", b"x");
    w.server.publish(&format!("releases/download/v1.19.0/{MAC}.minisig"), Reply::Drips(Duration::from_millis(100)));
    u.check(true).await;
    u.download().await;
    assert_eq!((u.view().phase, code(&u.view())), (Phase::Idle, Some("net")));
}

/// A development build has no key: it says so and asks nobody.
#[tokio::test]
async fn a_build_without_a_key_asks_nobody() {
    let w = World::new().await;
    let mut env = w.start("1.18.0");
    Arc::get_mut(&mut env).unwrap().disable();
    assert!(!env.is_due());
    env.check(false).await;
    assert!(env.view().problem.is_none());
    env.check(true).await;
    assert_eq!((code(&env.view()), env.view().enabled, w.asked()), (Some("none"), false, 0));
}
