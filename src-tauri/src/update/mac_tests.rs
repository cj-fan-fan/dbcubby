//! `mac.rs` with small apps made here and signed ad hoc, in a folder that plays 应用程序.
#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::mac::{codesign, Mac};
use super::problem::{Place, Problem};
use super::state::Installer;
use super::verify::{check_package, read_manifest, Release, Target};
use super::verify_tests::{signed, Signer};
use crate::platform::bundle_text_at;

const ID: &str = "dev.dbcubby.unittest";

fn run(cmd: &str, args: &[&std::ffi::OsStr]) {
    let o = Command::new(cmd).args(args).output().unwrap();
    assert!(o.status.success(), "{cmd} {args:?}: {}", String::from_utf8_lossy(&o.stderr));
}

/// An app of this version in `dir`.
fn app(dir: &Path, name: &str, id: &str, version: &str) -> PathBuf {
    let app = dir.join(name);
    fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    fs::create_dir_all(app.join("Contents/Resources")).unwrap();
    fs::copy("/bin/echo", app.join("Contents/MacOS/db-client")).unwrap();
    fs::write(app.join("Contents/Resources/text.txt"), version).unwrap();
    fs::write(
        app.join("Contents/Info.plist"),
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>db-client</string><key>CFBundleIdentifier</key><string>{id}</string><key>CFBundlePackageType</key><string>APPL</string><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>\n"),
    )
    .unwrap();
    run("/usr/bin/codesign", &["-s".as_ref(), "-".as_ref(), "-f".as_ref(), app.as_os_str()]);
    app
}

fn pack(app: &Path) -> Vec<u8> {
    let o = Command::new("/usr/bin/tar").args(["-czf", "-", "-C"]).arg(app.parent().unwrap()).arg(app.file_name().unwrap()).env("COPYFILE_DISABLE", "1").output().unwrap();
    assert!(o.status.success());
    o.stdout
}

fn release(version: &str, package: &[u8]) -> Release {
    let s = Signer::new();
    read_manifest(&s.envelope(&signed(version, package).to_string()), &s.key(), Target::MacArm64).unwrap()
}

struct World {
    root: PathBuf,
    mac: Mac,
    app: PathBuf,
}

impl World {
    fn new() -> Self {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!("v118_mac_{}", uuid::Uuid::new_v4().simple()));
        for d in ["Applications", "data", "made"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let app = app(&root.join("Applications"), "DBCubby.app", ID, "1.18.0");
        World { mac: Mac::at(&app, &root.join("data"), ID, &root.join("Applications")), app, root }
    }

    /// A package of an app made for it.
    fn package(&self, id: &str, version: &str, change: impl Fn(&Path)) -> Vec<u8> {
        let dir = self.root.join("made").join(uuid::Uuid::new_v4().simple().to_string());
        let app = app(&dir, "DBCubby.app", id, version);
        change(&app);
        pack(&app)
    }

    fn version(&self) -> String {
        bundle_text_at(&self.app, "CFBundleShortVersionString").unwrap()
    }

    /// What there is besides the app and the folders of this test.
    fn left(&self) -> Vec<String> {
        let mut out: Vec<String> = [self.root.join("Applications"), self.root.join("data"), self.root.join("data/update")]
            .iter()
            .flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "DBCubby.app" && n != "update")
            .collect();
        out.sort();
        out
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = Command::new("/bin/chmod").args(["-R", "u+w"]).arg(&self.root).status();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn the_new_one_takes_the_place_and_the_next_start_clears_up() {
    let w = World::new();
    let package = w.package(ID, "1.19.0", |_| {});
    let r = release("1.19.0", &package);
    assert_eq!(w.mac.blocked(&r), None);
    w.mac.prepare(&r, &package).unwrap();
    assert_eq!(w.version(), "1.18.0", "preparing changes nothing of the app");
    assert_eq!(w.left().len(), 1);

    let opened = w.root.join("opened");
    w.mac.install_opening(&r, |app| {
        fs::write(&opened, app.as_os_str().as_encoded_bytes()).unwrap();
        Ok(())
    })
    .unwrap();
    assert_eq!(w.version(), "1.19.0");
    codesign(&w.app).unwrap();
    assert_eq!(fs::read(&opened).unwrap(), w.app.as_os_str().as_encoded_bytes());
    // The program can still be started by the path the AI tools remember.
    run(w.app.join("Contents/MacOS/db-client").to_str().unwrap(), &["x".as_ref()]);

    // The old one is still there until the next start.
    assert_eq!(w.left().len(), 1);
    w.mac.end();
    let next = Mac::at(&w.app, &w.root.join("data"), ID, &w.root.join("Applications"));
    next.clean();
    assert_eq!(w.left(), Vec::<String>::new());
    // The empty update folder stays: another copy may be making a work folder in it.
    assert_eq!(fs::read_dir(w.root.join("data/update")).unwrap().count(), 0);
    assert_eq!(w.version(), "1.19.0");
}

/// How the key is changed one day. A package signed with the key this version knows is
/// installed whatever key is inside it: the next one it takes is signed with that one. This can't be
/// put right afterwards in a version that is out, so it is written down here.
#[test]
fn signed_with_the_old_key_and_bringing_the_new_one() {
    let w = World::new();
    let (old, new) = (Signer::new(), Signer::new());
    let mark = |key: &str| format!("dbcubby-update-build:official key={key} from=https://github.com/cj-fan-fan/dbcubby;");
    let package = w.package(ID, "1.19.0", |a| {
        fs::write(a.join("Contents/Resources/text.txt"), mark(&new.key())).unwrap();
        run("/usr/bin/codesign", &["-s".as_ref(), "-".as_ref(), "-f".as_ref(), a.as_os_str()]);
    });
    let r = read_manifest(&old.envelope(&signed("1.19.0", &package).to_string()), &old.key(), Target::MacArm64).unwrap();
    check_package(&package, &old.package_signature(&package, "1.19.0", &r.file, Target::MacArm64), &old.key(), &r).unwrap();
    w.mac.prepare(&r, &package).unwrap();
    w.mac.install_opening(&r, |_| Ok(())).unwrap();
    assert_eq!(w.version(), "1.19.0");
    assert_eq!(fs::read_to_string(w.app.join("Contents/Resources/text.txt")).unwrap(), mark(&new.key()));
    // From there on: the new one's, and not the old one's any more.
    let next = signed("1.20.0", &package).to_string();
    assert_eq!(read_manifest(&new.envelope(&next), &new.key(), Target::MacArm64).unwrap().version.to_string(), "1.20.0");
    assert!(read_manifest(&old.envelope(&next), &new.key(), Target::MacArm64).is_err());
}

/// Each of these passed the signature: the publisher put the wrong thing into the package.
#[test]
fn a_package_with_something_else_in_it() {
    let w = World::new();
    let good = |id: &str, v: &str| w.package(id, v, |_| {});
    let changed = w.package(ID, "1.19.0", |a| fs::write(a.join("Contents/Resources/text.txt"), "changed").unwrap());
    let added = w.package(ID, "1.19.0", |a| fs::write(a.join("Contents/Resources/more.txt"), "x").unwrap());
    let unsigned = w.package(ID, "1.19.0", |a| {
        run("/usr/bin/codesign", &["--remove-signature".as_ref(), a.as_os_str()]);
        let _ = fs::remove_dir_all(a.join("Contents/_CodeSignature"));
    });
    let two = {
        let d = w.root.join("made/two");
        let a = app(&d, "DBCubby.app", ID, "1.19.0");
        fs::write(d.join("other"), "x").unwrap();
        Command::new("/usr/bin/tar").args(["-czf", "-", "-C"]).arg(a.parent().unwrap()).args(["DBCubby.app", "other"]).output().unwrap().stdout
    };
    let link = {
        let d = w.root.join("made/link");
        fs::create_dir_all(&d).unwrap();
        std::os::unix::fs::symlink(&w.app, d.join("DBCubby.app")).unwrap();
        Command::new("/usr/bin/tar").args(["-czf", "-", "-C"]).arg(&d).arg("DBCubby.app").output().unwrap().stdout
    };
    let whole = good(ID, "1.19.0");
    for (what, package, code) in [
        ("another app", good("dev.dbcubby.other", "1.19.0"), "contents"),
        ("an older version", good(ID, "1.17.0"), "contents"),
        ("a changed file", changed, "codesign"),
        ("one file more", added, "codesign"),
        ("no signature", unsigned, "codesign"),
        ("two things", two, "contents"),
        ("a link", link, "contents"),
        ("not an archive", b"hello".to_vec(), "unpack"),
        ("half an archive", whole[..whole.len() / 2].to_vec(), "unpack"),
        ("nothing", Vec::new(), "contents"),
    ] {
        let r = release("1.19.0", if package.is_empty() { b"x" } else { &package });
        let p = w.mac.prepare(&r, &package).unwrap_err();
        assert_eq!(p.code(), code, "{what}: {p:?}");
        assert_eq!(w.left(), Vec::<String>::new(), "{what}");
        assert!(w.mac.install_opening(&r, |_| panic!("opened")).is_err(), "{what}");
        assert_eq!(w.version(), "1.18.0", "{what}");
    }
    codesign(&w.app).unwrap();
}

/// It broke between the check and the exchange, or couldn't be opened: the old one comes back.
#[test]
fn what_does_not_pass_in_place_goes_out_again() {
    let w = World::new();
    let package = w.package(ID, "1.19.0", |_| {});
    let r = release("1.19.0", &package);
    w.mac.prepare(&r, &package).unwrap();
    let new = w.root.join("data/update").join(&w.left()[0]).join("DBCubby.app");
    fs::write(new.join("Contents/Resources/text.txt"), "changed").unwrap();
    let p = w.mac.install_opening(&r, |_| panic!("opened")).unwrap_err();
    assert_eq!(p.code(), "back", "{p:?}");
    assert_eq!(w.version(), "1.18.0");
    codesign(&w.app).unwrap();

    w.mac.prepare(&r, &package).unwrap();
    let p = w.mac.install_opening(&r, |_| Err(std::io::ErrorKind::NotFound.into())).unwrap_err();
    assert_eq!((p.code(), w.version().as_str()), ("back", "1.18.0"));
    w.mac.put_back();
    assert_eq!(w.left(), Vec::<String>::new());
}

/// The exchange is refused: nothing has moved.
#[test]
fn an_exchange_that_is_refused_changes_nothing() {
    let w = World::new();
    let package = w.package(ID, "1.19.0", |_| {});
    let r = release("1.19.0", &package);
    w.mac.prepare(&r, &package).unwrap();
    let folder = w.app.parent().unwrap();
    fs::set_permissions(folder, fs::Permissions::from_mode(0o555)).unwrap();
    // Seen before anything is tried.
    let p = w.mac.install_opening(&r, |_| panic!("opened")).unwrap_err();
    assert_eq!(p, Problem::Place(Place::NoAccess { at: folder.to_owned() }));
    fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();
    run("/usr/bin/chflags", &["uchg".as_ref(), w.app.as_os_str()]);
    let p = w.mac.install_opening(&r, |_| panic!("opened"));
    run("/usr/bin/chflags", &["nouchg".as_ref(), w.app.as_os_str()]);
    assert_eq!(p.unwrap_err(), Problem::Place(Place::NoAccess { at: w.app.clone() }));
    // And by the system itself: somebody cleared the folder it was unpacked in.
    fs::remove_dir_all(w.root.join("data/update")).unwrap();
    assert_eq!(w.mac.install_opening(&r, |_| panic!("opened")).unwrap_err().code(), "swap");
    assert_eq!(w.version(), "1.18.0");
    codesign(&w.app).unwrap();
}

#[test]
fn places_that_can_not_be_updated() {
    let w = World::new();
    let r = release("1.19.0", b"x");
    let folder = w.root.join("Applications");
    let at = |app: &Path| Mac::at(app, &w.root.join("data"), ID, &folder).blocked(&r);
    let place = |p| Some(Problem::Place(p));

    let desk = app(&w.root.join("Desktop"), "DBCubby.app", ID, "1.18.0");
    assert_eq!(at(&desk), place(Place::Elsewhere { at: desk.clone() }));
    // A folder in 应用程序 is fine; a link from there to somewhere else isn't.
    let inside = app(&folder.join("数据库 工具"), "DBCubby.app", ID, "1.18.0");
    assert_eq!(at(&inside), None);
    let link = folder.join("Link.app");
    std::os::unix::fs::symlink(&desk, &link).unwrap();
    assert_eq!(at(&link), place(Place::Elsewhere { at: link.clone() }));
    // Next to one whose name only begins the same.
    let near = app(&w.root.join("Applications2"), "DBCubby.app", ID, "1.18.0");
    assert_eq!(at(&near), place(Place::Elsewhere { at: near.clone() }));

    assert_eq!(at(Path::new("/private/var/folders/x/T/AppTranslocation/1-2/d/DBCubby.app")), place(Place::Translocated));
    // The system's own disk can't be written to.
    assert_eq!(at(Path::new("/System/Applications/Calculator.app")), place(Place::ReadOnly));
    assert_eq!(Mac::nowhere(&w.root.join("data"), ID).blocked(&r), place(Place::NoBundle));

    fs::set_permissions(&w.app, fs::Permissions::from_mode(0o555)).unwrap();
    assert_eq!(at(&w.app), place(Place::NoAccess { at: w.app.clone() }));
    fs::set_permissions(&w.app, fs::Permissions::from_mode(0o755)).unwrap();

    // Room for the new one, the old one and the package.
    let mut s = signed("1.19.0", b"x");
    s["files"]["mac-arm64"]["size"] = (200u64 << 20).into();
    let signer = Signer::new();
    let big = read_manifest(&signer.envelope(&s.to_string()), &signer.key(), Target::MacArm64).unwrap();
    let free = crate::platform::free_space(&folder).unwrap();
    match w.mac.blocked(&big) {
        Some(Problem::Space { needs, .. }) => assert!(free < needs),
        None => assert!(free >= big.size * 5),
        p => panic!("{p:?}"),
    }
}

/// Another DBCubby starts, on the same data folder, while this one has a version
/// ready and asks about unsaved work. It clears up, but not that.
#[test]
fn another_copy_leaves_a_prepared_one_alone() {
    let w = World::new();
    let package = w.package(ID, "1.19.0", |_| {});
    let r = release("1.19.0", &package);
    w.mac.prepare(&r, &package).unwrap();
    let other = Mac::at(&w.app, &w.root.join("data"), ID, &w.root.join("Applications"));
    other.clean();
    assert_eq!(w.left().len(), 1);
    w.mac.install_opening(&r, |_| Ok(())).unwrap();
    assert_eq!(w.version(), "1.19.0");
    // One that ended without installing it: a leftover like any other.
    w.mac.prepare(&r, &package).unwrap();
    w.mac.end();
    other.clean();
    assert_eq!(w.left(), Vec::<String>::new());
}

/// The new one can't be put in place and the old one can't be put back. The user is
/// told where the old one is; it opens there, and nothing that starts afterwards removes it.
#[test]
fn an_old_one_that_could_not_be_put_back_is_kept() {
    let w = World::new();
    let package = w.package(ID, "1.19.0", |_| {});
    let r = release("1.19.0", &package);
    w.mac.prepare(&r, &package).unwrap();
    let e = w.mac.install_opening(&r, |app| {
        // The new one doesn't open, and its place is taken away: no way back.
        fs::remove_dir_all(app).unwrap();
        Err(std::io::ErrorKind::Other.into())
    });
    let Err(Problem::Stuck { old, .. }) = e else { panic!("{e:?}") };
    assert_eq!(bundle_text_at(&old, "CFBundleShortVersionString").unwrap(), "1.18.0");
    codesign(&old).unwrap();
    // Closing the window, another try, another copy's start, and its own: it opened from there.
    w.mac.put_back();
    let data = w.root.join("data");
    let at = |app: &Path| Mac::at(app, &data, ID, &w.root.join("Applications"));
    let new = app(&w.root.join("Applications"), "DBCubby.app", ID, "1.19.0");
    at(&new).clean();
    at(&old).clean();
    codesign(&old).unwrap();
    // A month later it goes, but never from under a DBCubby that runs there.
    let folder = old.parent().unwrap();
    let month_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(31 * 24 * 3600);
    fs::File::open(folder).unwrap().set_modified(month_ago).unwrap();
    at(&old).clean();
    assert!(old.exists());
    at(&new).clean();
    assert!(!old.exists());

    // Opened from a work folder, under whatever name: not from under itself.
    let inside = app(&data.join("update/new-0123abcd"), "DBCubby.app", ID, "1.18.0");
    at(&inside).clean();
    assert!(inside.exists());
    at(&new).clean();
    assert!(!inside.exists());
}

/// Another DBCubby clears up just as this one has made its work folder and not yet locked it
/// (two steps): it leaves the folder alone. One left empty by a copy that ended right then goes
/// the next time, once it is a minute old.
#[test]
fn a_work_folder_being_made_is_left_alone() {
    let w = World::new();
    let made = [w.root.join("data/update/new-0123abcd"), w.root.join("Applications/.dbcubby-update-0123abcd")];
    for d in &made {
        fs::create_dir_all(d).unwrap();
    }
    w.mac.clean();
    assert_eq!(w.left(), [".dbcubby-update-0123abcd", "new-0123abcd"]);
    let minutes_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
    for d in &made {
        super::hold::tests::set_created(d, minutes_ago);
    }
    w.mac.clean();
    assert_eq!(w.left(), Vec::<String>::new());
}

/// Another DBCubby of the same user, older than 2.0.0, clears up just after this one has made its
/// work folder: preparing makes another one, and it is held.
#[test]
fn a_work_folder_taken_away_while_being_made_is_made_again() {
    let w = World::new();
    let package = w.package(ID, "1.19.0", |_| {});
    let r = release("1.19.0", &package);
    let data = w.root.join("data/update");
    let mut once = true;
    super::hold::tests::set_between(Some(Box::new(move |step, dir| {
        if step == super::hold::tests::Step::Made && std::mem::take(&mut once) {
            assert!(dir.starts_with(&data));
            fs::remove_dir_all(dir).unwrap();
        }
    })));
    let prepared = w.mac.prepare(&r, &package);
    super::hold::tests::set_between(None);
    prepared.unwrap();
    assert_eq!(w.left().len(), 1);
    let other = Mac::at(&w.app, &w.root.join("data"), ID, &w.root.join("Applications"));
    other.clean();
    assert_eq!(w.left().len(), 1, "it is held");
}

/// Only what an update made: nothing with another name, no link's target.
#[test]
fn only_its_own_leftovers_go() {
    let w = World::new();
    let (data, folder) = (w.root.join("data"), w.root.join("Applications"));
    let precious = w.root.join("precious");
    fs::create_dir_all(&precious).unwrap();
    fs::write(precious.join("x"), "x").unwrap();
    for d in ["update/new-0123abcd/DBCubby.app", "update/new-0123abc", "update/new-0123abcz", "update/mine"] {
        fs::create_dir_all(data.join(d)).unwrap();
    }
    fs::write(data.join("update/new-89abcdef"), "a file").unwrap();
    std::os::unix::fs::symlink(&precious, data.join("update/new-aaaaaaaa")).unwrap();
    std::os::unix::fs::symlink(&precious, data.join("update/new-0123abcd/link")).unwrap();
    fs::create_dir_all(folder.join(".dbcubby-update-0123abcd/DBCubby.app")).unwrap();
    fs::create_dir_all(folder.join(".dbcubby-update-x")).unwrap();
    w.mac.clean();
    assert_eq!(w.left(), [".dbcubby-update-x", "mine", "new-0123abc", "new-0123abcz", "new-89abcdef", "new-aaaaaaaa"]);
    assert!(precious.join("x").exists());

    // The folder itself a link: not gone through, and nothing is unpacked there.
    fs::remove_dir_all(data.join("update")).unwrap();
    fs::create_dir_all(precious.join("new-0123abcd")).unwrap();
    std::os::unix::fs::symlink(&precious, data.join("update")).unwrap();
    w.mac.clean();
    assert!(precious.join("new-0123abcd").exists());
    let package = w.package(ID, "1.19.0", |_| {});
    assert_eq!(w.mac.prepare(&release("1.19.0", &package), &package).unwrap_err().code(), "unpack");
}

/// A disk without the one-step exchange.
#[test]
fn in_steps_too() {
    let w = World::new();
    let (a, b) = (w.root.join("a/x.app"), w.root.join("b/x.app"));
    for (p, t) in [(&a, "new"), (&b, "old")] {
        fs::create_dir_all(p).unwrap();
        fs::write(p.join("t"), t).unwrap();
    }
    let read = |p: &Path| fs::read_to_string(p.join("t")).unwrap();
    super::mac::exchange_in_steps(&a, &b).unwrap();
    assert_eq!((read(&a).as_str(), read(&b).as_str()), ("old", "new"));
    assert_eq!(fs::read_dir(w.root.join("a")).unwrap().count(), 1);
    // Nothing to put there: the old one comes back.
    fs::remove_dir_all(&a).unwrap();
    assert!(super::mac::exchange_in_steps(&a, &b).is_err());
    assert_eq!(read(&b), "new");
}
