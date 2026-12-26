//! The files of a release: what is looked at before the key is touched, the signatures and
//! `latest.json`, and the check of all of it with the code the app itself uses (`verify.rs`).
//!
//! The files are read once ([`prepare`]). What is checked is a copy of that in a folder only this
//! account can read, and what is hashed and signed is that same memory, minutes later: a file
//! changed in between isn't signed, and stops it.

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};

use crate::key::Key;
use crate::leaving;
use crate::verify::{self, Target, Version};

const REPO: &str = "https://github.com/cj-fan-fan/dbcubby";
const IDENTIFIER: &str = "dev.dbclient.desktop";
/// Windows 10 on; its installer checks the rest.
const WINDOWS_NEEDS: &str = "10.0";
const MARK: &str = "dbcubby-update-build:";
/// In the names of the packages for trying an update from the real repository
/// (`scripts/update-check-build.sh`): never given to anybody.
const NOT_TO_SIGN: &str = "UPDATE-CHECK";

/// What a release has to be.
pub struct Rules {
    /// The public key the apps have built in.
    pub key: String,
    /// Test files instead of the real ones: another identifier, the test build's mark.
    pub test: bool,
    /// Tests: a release with a package for one system.
    pub only: Option<Target>,
}

/// The names of the packages in a folder.
struct Files {
    version: Version,
    mac: Option<String>,
    dmg: Option<String>,
    windows: Option<String>,
}

type Checked<T> = Result<T, String>;

fn said<E: std::fmt::Display>(what: &str) -> impl Fn(E) -> String + '_ {
    move |e| format!("{what}：{e}")
}

fn name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn read(folder: &Path, n: &str) -> Checked<Vec<u8>> {
    fs::read(folder.join(n)).map_err(|e| match e.kind() {
        ErrorKind::NotFound => format!("文件夹里没有 {n}。要放哪些文件，见 docs/release-steps.md"),
        ErrorKind::PermissionDenied => format!("{n}：没有权限读"),
        _ => format!("{n}：{e}"),
    })
}

impl Rules {
    fn wants(&self, t: Target) -> bool {
        self.only.is_none_or(|o| o == t)
    }

    /// What the program says about itself when it is the right build (`src/update/config.rs`).
    fn is_right_build(&self, mark: &str) -> bool {
        if self.test {
            mark.starts_with(&format!("{MARK}UPDATE-TEST key={} ", self.key))
        } else {
            mark == format!("{MARK}official key={} from={REPO};", self.key)
        }
    }
}

/// The packages in `folder`, one of each, all of one version.
fn find(folder: &Path, rules: &Rules) -> Checked<Files> {
    let names = fs::read_dir(folder).map_err(|e| match e.kind() {
        ErrorKind::NotFound => format!("没有这个文件夹：{}", folder.display()),
        ErrorKind::NotADirectory => format!("这不是一个文件夹：{}", folder.display()),
        _ => format!("打不开这个文件夹：{e}"),
    })?;
    let names: Vec<String> = names.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !of_the_system(n)).collect();
    if let Some(n) = names.iter().find(|n| n.contains(NOT_TO_SIGN)) {
        return Err(format!("{n} 是用来试“从 GitHub 更新”的包，不能发布，也不签名。把它从这个文件夹里拿走"));
    }
    let mut version: Option<Version> = None;
    let mut one = |end: &str, wanted: bool| -> Checked<Option<String>> {
        let found: Vec<&String> = names.iter().filter(|n| n.ends_with(end)).collect();
        match found.as_slice() {
            [] if !wanted => Ok(None),
            [] => Err(format!("文件夹里没有 …{end}。要放哪些文件，见 docs/release-steps.md")),
            [n] => {
                let v = n.strip_suffix(end).and_then(|n| n.rsplit_once('_')).and_then(|(_, v)| Version::parse(v)).ok_or(format!("{n}：文件名里没有版本号"))?;
                if version.is_some_and(|o| o != v) {
                    return Err(format!("{n}：和别的文件不是同一个版本"));
                }
                version = Some(v);
                Ok(Some((*n).clone()))
            }
            many => Err(format!("有不止一个 …{end}：{}", many.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("、"))),
        }
    };
    let (mac, windows) = (rules.wants(Target::MacArm64), rules.wants(Target::WindowsX64));
    let files = (one("_aarch64.app.tar.gz", mac)?, one("_aarch64.dmg", mac)?, one("_x64-setup.exe", windows)?);
    Ok(Files { version: version.ok_or("没有找到安装文件")?, mac: files.0, dmg: files.1, windows: files.2 })
}

/// What macOS puts into folders by itself.
fn of_the_system(n: &str) -> bool {
    [".DS_Store", ".localized", "Icon\r"].contains(&n) || n.starts_with("._")
}

/// Only what is signed, and what is looked at for that, may be in the folder: anything else was put
/// there by mistake (a package under another name isn't signed, but would be uploaded with the
/// rest).
fn no_strangers(folder: &Path, files: &Files) -> Checked<()> {
    let packages = [&files.mac, &files.windows].into_iter().flatten();
    let known: Vec<String> = packages.flat_map(|n| [n.clone(), format!("{n}.build")]).chain(files.dmg.clone()).chain(NOTES.map(String::from)).collect();
    let all = fs::read_dir(folder).map_err(said("文件夹"))?.flatten().map(|e| e.file_name().to_string_lossy().into_owned());
    let mut others: Vec<String> = all.filter(|n| !known.contains(n) && !of_the_system(n)).map(|n| readable(&n).0).collect();
    if others.is_empty() {
        return Ok(());
    }
    others.sort();
    Err(format!("文件夹里有不认识的东西：{}。没有签名。只能放要发布的安装文件、它们的 .build 和两份更新说明；把别的拿走，再来一次", others.join("、")))
}

/// `text` for a terminal, and how many characters were left out: the ones that move the cursor or
/// change its colours and title, turn the direction round, or can't be seen (those the app doesn't
/// show either, `src/update/notes.rs`).
fn readable(text: &str) -> (String, usize) {
    let hidden = |c: char| {
        c.is_control() && c != '\n' && c != '\t'
            || matches!(c,
                '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
    };
    (text.chars().filter(|c| !hidden(*c)).collect(), text.chars().filter(|c| hidden(*c)).count())
}

/// A folder of its own that nobody else can look into, removed when dropped, and by `leave`.
struct Work(PathBuf);

impl Work {
    fn new() -> Checked<Self> {
        // `mktemp -d` makes it 0700.
        let out = run(Command::new("/usr/bin/mktemp").args(["-d", "/private/tmp/dbcubby-sign.XXXXXX"]))?;
        let at = PathBuf::from(out.trim());
        leaving::held().folders.push(at.clone());
        Ok(Work(at))
    }

    /// `bytes` as a file, for the programs that look into packages.
    fn put(&self, n: &str, bytes: &[u8]) -> Checked<PathBuf> {
        let at = self.0.join(n);
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&at).and_then(|mut f| f.write_all(bytes)).map_err(said("临时文件夹"))?;
        Ok(at)
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let mut h = leaving::held();
        let _ = fs::remove_dir_all(&self.0);
        h.folders.retain(|f| *f != self.0);
    }
}

fn run(c: &mut Command) -> Checked<String> {
    let what = c.get_program().to_string_lossy().into_owned();
    let out = c.stdin(Stdio::null()).output().map_err(said(&what))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("{what}：{}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

fn unpack(tar: &Path, work: &Path) -> Checked<PathBuf> {
    let to = work.join("tar");
    fs::create_dir(&to).map_err(said("临时文件夹"))?;
    run(Command::new("/usr/bin/tar").arg("-xzf").arg(tar).arg("-C").arg(&to))?;
    let inside: Vec<_> = fs::read_dir(&to).map_err(said("临时文件夹"))?.flatten().map(|e| e.path()).collect();
    match inside.as_slice() {
        [app] if app.extension().is_some_and(|e| e == "app") && fs::symlink_metadata(app).is_ok_and(|m| m.is_dir()) => Ok(app.clone()),
        _ => Err(format!("{}：里面应该只有一个应用", name(tar))),
    }
}

fn check_app(app: &Path, version: Version, rules: &Rules) -> Checked<String> {
    let plist = app.join("Contents/Info.plist");
    let text = |key: &str| run(Command::new("/usr/bin/plutil").args(["-extract", key, "raw", "-o", "-"]).arg(&plist)).map(|s| s.trim().to_owned());
    let v = text("CFBundleShortVersionString")?;
    if v != version.to_string() {
        return Err(format!("应用里的版本号是 {v}，文件名写的是 {version}"));
    }
    let id = text("CFBundleIdentifier")?;
    if (id == IDENTIFIER) == rules.test {
        return Err(format!("应用的标识是 {id}，{}", if rules.test { "测试不能用正式的" } else { "应该是 dev.dbclient.desktop" }));
    }
    run(Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict"]).arg(app))?;
    signed_by_nobody(app)?;
    let program = fs::read(app.join("Contents/MacOS/db-client")).map_err(said("应用里的程序"))?;
    let marks = marks(&program);
    if !matches!(marks.as_slice(), [m] if rules.is_right_build(m)) {
        return Err(format!("应用里的程序不是{}：{}", if rules.test { "这把测试公钥的测试版" } else { "用正式公钥编的正式版" }, shown(&marks)));
    }
    text("LSMinimumSystemVersion")
}

/// Signed ad hoc: a certificate has a person's name or address in it, and everybody who has the
/// app can read that.
fn signed_by_nobody(app: &Path) -> Checked<()> {
    let out = Command::new("/usr/bin/codesign").args(["-d", "--verbose=2"]).arg(app).stdin(Stdio::null()).output().map_err(said("codesign"))?;
    let said = String::from_utf8_lossy(&out.stderr);
    if out.status.success() && said.lines().any(|l| l == "Signature=adhoc") && !said.lines().any(|l| l.starts_with("Authority=")) {
        Ok(())
    } else {
        // Whose it is isn't repeated here.
        Err(format!("{}：应用是用证书签名的。证书里有姓名或邮箱，会跟着安装包公开出去；正式包只能用临时签名（scripts/release.sh 会这样做）", name(app)))
    }
}

/// Every mark in a program's bytes, up to its `;`.
pub fn marks(program: &[u8]) -> Vec<String> {
    let mark = MARK.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut at = 0;
    while let Some(i) = program[at..].windows(mark.len()).position(|w| w == mark) {
        let rest = &program[at + i..];
        let end = rest.iter().take(400).position(|b| *b == b';').map_or(mark.len(), |e| e + 1);
        let m = String::from_utf8_lossy(&rest[..end]).into_owned();
        if !out.contains(&m) {
            out.push(m);
        }
        at += i + end;
    }
    out
}

fn shown(marks: &[String]) -> String {
    if marks.is_empty() { "没有找到更新标记".into() } else { marks.join(" ") }
}

/// 补 4: the app in the dmg and the one in the .app.tar.gz are the same, file by file.
fn same_app(app: &Path, dmg: &Path, work: &Path) -> Checked<()> {
    let at = work.join("dmg");
    fs::create_dir(&at).map_err(said("临时文件夹"))?;
    {
        // Ctrl+C waits until it is mounted, and hdiutil doesn't get it (a group of its own):
        // cut short, it could leave a mounted dmg nobody knows of.
        let mut h = leaving::held();
        run(Command::new("/usr/bin/hdiutil").args(["attach", "-quiet", "-readonly", "-nobrowse", "-noautoopen", "-mountpoint"]).arg(&at).arg(dmg).process_group(0))?;
        h.mounted.push(at.clone());
    }
    let r = (|| {
        let other = at.join(app.file_name().ok_or("没有名字")?);
        let (a, b) = (tree(app)?, tree(&other).map_err(|e| format!("{}：{e}", name(dmg)))?);
        match a.keys().chain(b.keys()).find(|k| a.get(*k) != b.get(*k)) {
            Some(k) => Err(format!("{} 里的应用和 .app.tar.gz 里的不一样：{k}", name(dmg))),
            None => Ok(()),
        }
    })();
    let mut h = leaving::held();
    h.mounted.retain(|m| *m != at);
    let detached = leaving::detach(&at);
    r.and(detached)
}

/// Every entry below `dir`: what it is, whether it can be run, and its contents.
fn tree(dir: &Path) -> Checked<BTreeMap<String, String>> {
    fn walk(dir: &Path, at: &str, out: &mut BTreeMap<String, String>) -> Checked<()> {
        for e in fs::read_dir(dir).map_err(said(at))? {
            let e = e.map_err(said(at))?;
            let (path, rel) = (e.path(), format!("{at}/{}", e.file_name().to_string_lossy()));
            let m = fs::symlink_metadata(&path).map_err(said(&rel))?;
            let what = if m.is_dir() {
                walk(&path, &rel, out)?;
                "folder".to_owned()
            } else if m.is_symlink() {
                format!("link {}", fs::read_link(&path).map_err(said(&rel))?.display())
            } else {
                format!("file {:o} {}", m.permissions().mode() & 0o111, hash(&fs::read(&path).map_err(said(&rel))?))
            };
            out.insert(rel, what);
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(dir, "", &mut out)?;
    Ok(out)
}

/// Both packages as they were just made, for `mac-packages.sh`: the app in the .app.tar.gz against
/// the one in the dmg, and that no certificate signed it.
pub fn same(tar: &Path, dmg: &Path) -> Checked<()> {
    let work = Work::new()?;
    let app = unpack(tar, &work.0)?;
    signed_by_nobody(&app)?;
    same_app(&app, dmg, &work.0)
}

/// What the packaging scripts wrote beside a package: its hash, what the program says about itself
/// and the commit it was made from.
struct Note<'a>(&'a str);

impl Note<'_> {
    fn line(&self, key: &str) -> &str {
        self.0.lines().find_map(|l| l.strip_prefix(key)).unwrap_or_default().trim()
    }

    fn commit(&self, rules: &Rules) -> Checked<String> {
        let c = self.line("commit=");
        // Test packages are made of files not committed yet too, and say so.
        let id = if rules.test { c.strip_suffix("-test").unwrap_or(c) } else { c };
        if id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit()) { Ok(c.to_owned()) } else { Err("旁边的 .build 里没有提交号，要重新打包".into()) }
    }
}

/// The installer's version resource, and the note beside it: `windows-package.sh` looked at the
/// program, which is packed inside and can't be read from here.
fn check_setup(exe: &str, bytes: &[u8], note: &Note, version: Version, rules: &Rules) -> Checked<()> {
    let v = file_version(bytes).ok_or(format!("{exe}：读不出版本号"))?;
    if v != format!("{version}.0") {
        return Err(format!("{exe}：安装程序自己的版本号是 {v}"));
    }
    if note.line("sha256=") != hash(bytes) {
        return Err(format!("{exe}：和打包时的不是同一个文件"));
    }
    if !rules.is_right_build(note.line("mark=")) {
        return Err(format!("{exe}：里面的程序不是{}：{}", if rules.test { "这把测试公钥的测试版" } else { "用正式公钥编的正式版" }, note.line("mark=")));
    }
    Ok(())
}

/// `VS_FIXEDFILEINFO`'s product version: `1.18.0.0`.
fn file_version(exe: &[u8]) -> Option<String> {
    if !exe.starts_with(b"MZ") {
        return None;
    }
    // The structure begins with its signature and its version, 1.0; makensis leaves that 0.
    let at = exe.windows(8).position(|w| w[..6] == [0xbd, 0x04, 0xef, 0xfe, 0, 0] && w[6] <= 1 && w[7] == 0)?;
    let word = |i: usize| exe.get(at + i..at + i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    // dwProductVersionMS at 16, …LS at 20; the high half of each comes second.
    Some(format!("{}.{}.{}.{}", word(18)?, word(16)?, word(22)?, word(20)?))
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Notes in one language.
fn notes(file: &str, bytes: &[u8]) -> Checked<String> {
    let text = std::str::from_utf8(bytes).map_err(|_| format!("{file}：不是 UTF-8 的纯文本"))?.trim().replace("\r\n", "\n");
    let n = text.chars().count();
    if n == 0 || n > verify::NOTES_LIMIT {
        return Err(format!("{file}：有 {n} 个字，应该在 1 到 {} 之间", verify::NOTES_LIMIT));
    }
    Ok(text)
}

const NOTES: [&str; 2] = ["notes.zh.txt", "notes.en.txt"];
const LATEST: &str = "latest.json";
const SUMS: &str = "SHA256SUMS.txt";

/// A release that was looked at: everything that is signed, as it was read.
pub struct Ready {
    folder: PathBuf,
    files: Files,
    /// Every file that counted, by name.
    read: BTreeMap<String, Vec<u8>>,
    notes: [String; 2],
    date: String,
    /// The oldest macOS the app says it runs on.
    needs: Option<String>,
}

/// Reads the folder, and finds everything about it that can be known without the key.
pub fn prepare(folder: &Path, rules: &Rules) -> Checked<Ready> {
    let files = find(folder, rules)?;
    for made in outputs(&files) {
        if folder.join(&made).exists() {
            return Err(format!("{made} 已经有了：这一版签过名。要重新签，先把 latest.json、SHA256SUMS.txt 和 .minisig 文件移走"));
        }
    }
    no_strangers(folder, &files)?;
    let mut all = BTreeMap::new();
    let packages = [&files.mac, &files.dmg, &files.windows].into_iter().flatten().cloned();
    let beside = [&files.mac, &files.windows].into_iter().flatten().map(|n| format!("{n}.build"));
    for n in packages.chain(beside).chain(NOTES.map(String::from)) {
        all.insert(n.clone(), read(folder, &n)?);
    }
    let text = |n: &str| std::str::from_utf8(&all[n]).map_err(|_| format!("{n}：不是文字"));

    let (mut needs, mut commits) = (None, Vec::new());
    if let (Some(tar), Some(dmg)) = (&files.mac, &files.dmg) {
        let work = Work::new()?;
        let (tar_copy, dmg_copy) = (work.put(tar, &all[tar])?, work.put(dmg, &all[dmg])?);
        let app = unpack(&tar_copy, &work.0)?;
        needs = Some(check_app(&app, files.version, rules)?);
        same_app(&app, &dmg_copy, &work.0)?;
        let build = format!("{tar}.build");
        let note = Note(text(&build)?);
        for (n, line) in [(tar, "sha256="), (dmg, "dmg-sha256=")] {
            if note.line(line) != hash(&all[n]) {
                return Err(format!("{n}：和打包时的不是同一个文件"));
            }
        }
        commits.push(note.commit(rules).map_err(|e| format!("{tar}：{e}"))?);
        // What was looked at is still what was read.
        for (n, copy) in [(tar, tar_copy), (dmg, dmg_copy)] {
            if fs::read(copy).map_err(said("临时文件夹"))? != all[n] {
                return Err(format!("{n}：核对的时候，临时文件夹里的那一份被改过。没有签名"));
            }
        }
        println!("✓ {tar}：版本、标识、签名和更新公钥都对；和 {dmg} 里的应用逐个文件一样");
    }
    if let Some(exe) = &files.windows {
        let build = format!("{exe}.build");
        let note = Note(text(&build)?);
        check_setup(exe, &all[exe], &note, files.version, rules)?;
        commits.push(note.commit(rules).map_err(|e| format!("{exe}：{e}"))?);
        println!("✓ {exe}：版本和更新公钥都对");
    }
    if commits.iter().any(|c| *c != commits[0]) {
        return Err(format!("Mac 和 Windows 的包不是从同一个提交打的（{}），要重新打", commits.join("，")));
    }
    println!("✓ 都是从提交 {} 打的", &commits[0][..12]);
    let notes = [notes(NOTES[0], &all[NOTES[0]])?, notes(NOTES[1], &all[NOTES[1]])?];
    let date = run(Command::new("/bin/date").arg("+%Y-%m-%d"))?.trim().to_owned();
    Ok(Ready { folder: folder.to_owned(), files, read: all, notes, date, needs })
}

/// What [`sign`] writes.
fn outputs(files: &Files) -> Vec<String> {
    [&files.mac, &files.windows].into_iter().flatten().map(|n| format!("{n}.minisig")).chain([LATEST.into(), SUMS.into()]).collect()
}

impl Ready {
    pub fn version(&self) -> Version {
        self.files.version
    }

    /// Both notes whole, to be read before the version is typed: once they are given out only
    /// another version changes them.
    pub fn notes_to_read(&self) -> String {
        let mut out = "\n更新说明。用户在应用里看到的就是这两份，发出去就改不了了，请从头到尾看一遍：\n".to_owned();
        for (file, text) in NOTES.iter().zip(&self.notes) {
            let (shown, hidden) = readable(text);
            out += &format!("\n──── {file}（{} 个字）────\n{shown}\n", text.chars().count());
            if hidden > 0 {
                out += &format!("──── 注意：{file} 里有 {hidden} 个看不见的控制字符，上面没有显示 ────\n");
            }
        }
        out + "\n──── 更新说明到这里 ────"
    }

    /// The files in the folder are still the ones that were read, and so signed.
    fn is_unchanged(&self) -> Checked<()> {
        for (n, bytes) in &self.read {
            if fs::read(self.folder.join(n)).ok().as_ref() != Some(bytes) {
                return Err(format!("{n}：核对以后变了，现在文件夹里的不是核对过的那一份。没有留下签名；弄清楚是谁改的，再重新来"));
            }
        }
        Ok(())
    }
}

/// Signs the packages, writes everything that goes up beside them, and reads all of it back.
/// Returns what to upload. When anything is wrong nothing it wrote stays.
pub fn sign(ready: &Ready, key: &Key, rules: &Rules) -> Checked<Vec<String>> {
    if key.public() != rules.key {
        return Err("钥匙串里的密钥和代码里的公钥（src-tauri/update-key.pub）不是一对，没有签名".into());
    }
    let f = &ready.files;
    let mut up: BTreeMap<String, String> = BTreeMap::new();
    let mut write: Vec<(String, String)> = Vec::new();
    let mut packages = serde_json::Map::new();
    for (file, target, needs) in [(&f.mac, Target::MacArm64, ready.needs.as_deref()), (&f.windows, Target::WindowsX64, Some(WINDOWS_NEEDS))] {
        let Some(file) = file else { continue };
        let bytes = &ready.read[file];
        write.push((format!("{file}.minisig"), key.sign(bytes, &verify::package_comment(f.version, file, target))?));
        packages.insert(target.key().into(), serde_json::json!({ "name": file, "size": bytes.len(), "sha256": hash(bytes), "system": needs }));
        up.insert(file.clone(), hash(bytes));
    }
    // The apps don't use the dmg and read past this; `verify_folder` does.
    let dmg = f.dmg.as_ref().map(|n| {
        let bytes = &ready.read[n];
        up.insert(n.clone(), hash(bytes));
        serde_json::json!({ "name": n, "size": bytes.len(), "sha256": hash(bytes) })
    });
    let signed = serde_json::json!({ "format": verify::FORMAT, "version": f.version.to_string(), "date": ready.date, "notes": { "zh": ready.notes[0], "en": ready.notes[1] }, "files": packages, "dmg": dmg }).to_string();
    let signature = key.sign(signed.as_bytes(), verify::MANIFEST_COMMENT)?;
    let latest = serde_json::to_string_pretty(&serde_json::json!({ "signed": signed, "signature": signature })).map_err(|e| e.to_string())?;
    write.push((LATEST.into(), latest + "\n"));
    up.extend(write.iter().map(|(n, text)| (n.clone(), hash(text.as_bytes()))));
    write.push((SUMS.into(), up.iter().map(|(n, sum)| format!("{sum}  {n}\n")).collect()));

    // All of it or nothing, also when Ctrl+C comes now.
    let _whole = leaving::held();
    let r = write.iter().try_for_each(|(n, text)| fs::write(ready.folder.join(n), text).map_err(said(n))).and_then(|()| ready.is_unchanged()).and_then(|()| verify_folder(&ready.folder, rules));
    if let Err(e) = r {
        for (n, _) in &write {
            let _ = fs::remove_file(ready.folder.join(n));
        }
        return Err(e);
    }
    Ok(up.into_keys().chain([SUMS.into()]).collect())
}

/// The files as an app would take them: the signatures by the public key in the code; the dmg by
/// what the signed part says of it; and `SHA256SUMS.txt`, which people check by. For a folder just
/// signed, and for what was downloaded again after uploading.
pub fn verify_folder(folder: &Path, rules: &Rules) -> Checked<Version> {
    let latest = read(folder, LATEST)?;
    let mut version = None;
    let mut files = vec![LATEST.to_owned()];
    for t in Target::ALL.into_iter().filter(|t| rules.wants(*t)) {
        let r = verify::read_manifest(&latest, &rules.key, t).map_err(|e| format!("latest.json（{}）：{e}", t.key()))?;
        let minisig = format!("{}.minisig", r.file);
        let (bytes, signature) = (read(folder, &r.file)?, read(folder, &minisig)?);
        verify::check_package(&bytes, &String::from_utf8_lossy(&signature), &rules.key, &r).map_err(|e| format!("{}：{e}", r.file))?;
        println!("✓ {}：签名、大小和 sha256 都对，{} {}", r.file, r.version, r.target.key());
        version = Some(r.version);
        files.extend([r.file, minisig]);
    }
    if rules.wants(Target::MacArm64) {
        // The signature is right (above): this is what the signer wrote.
        let outer: serde_json::Value = serde_json::from_slice(&latest).map_err(said(LATEST))?;
        let signed: serde_json::Value = serde_json::from_str(outer["signed"].as_str().unwrap_or_default()).map_err(said(LATEST))?;
        let (Some(n), size, Some(sum)) = (signed["dmg"]["name"].as_str().filter(|n| !n.contains('/')), signed["dmg"]["size"].as_u64(), signed["dmg"]["sha256"].as_str()) else {
            return Err("latest.json 签过名的那一段里没有 dmg".into());
        };
        let bytes = read(folder, n)?;
        if size != Some(bytes.len() as u64) || hash(&bytes) != sum {
            return Err(format!("{n}：和签名时的不是同一个文件（大小或 sha256 不一样）"));
        }
        println!("✓ {n}：和签过名的那一段里写的大小、sha256 都一样");
        files.push(n.to_owned());
    }
    let sums = String::from_utf8_lossy(&read(folder, SUMS)?).into_owned();
    let mut listed = Vec::new();
    for l in sums.lines() {
        let (sum, n) = l.split_once("  ").ok_or("SHA256SUMS.txt 的格式不对")?;
        if n.contains('/') || hash(&read(folder, n)?) != sum {
            return Err(format!("{n}：和 SHA256SUMS.txt 里写的不一样"));
        }
        listed.push(n.to_owned());
    }
    if let Some(n) = files.iter().find(|n| !listed.contains(n)) {
        return Err(format!("SHA256SUMS.txt 里没有 {n}"));
    }
    println!("✓ SHA256SUMS.txt：{} 个文件都对得上", listed.len());
    version.ok_or_else(|| "没有版本".into())
}

/// The version before `new`: the highest other one that docs/CHANGELOG.md has a heading for.
pub fn last_version(changelog: &str, new: Version) -> Option<Version> {
    changelog.lines().filter_map(|l| l.strip_prefix("## ")).filter_map(|l| Version::parse(l.split(['（', ' ', '(']).next()?)).filter(|v| *v != new).max()
}

/// Why `new` is an odd number after `last`. Signed and given out, a number too high can't be taken
/// back: everything below it counts as older.
pub fn odd_step(last: Version, new: Version) -> Option<String> {
    let parts = |v: Version| -> Vec<u32> { v.to_string().split('.').filter_map(|n| n.parse().ok()).collect() };
    let (l, n) = (parts(last), parts(new));
    if new < last {
        return Some(format!("更新记录里已经有更新的 {last}：装着 {last} 的人收不到 {new}"));
    }
    let next = |i: usize, most: u32| n[i] > l[i] && n[i] - l[i] <= most;
    let fits = match (n[0] == l[0], n[1] == l[1]) {
        (true, true) => next(2, 10),
        (true, false) => next(1, 2) && n[2] <= 10,
        (false, _) => next(0, 1) && n[1] == 0 && n[2] == 0,
    };
    (!fits).then(|| format!("上一版是 {last}，{new} 比它大得太多。发出去以后，比 {new} 小的版本都算旧的，没有人再收得到"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_are_found_whole() {
        let mut b = b"\0\x01dbcubby-update-build:official key=RWx from=https://github.com/cj-fan-fan/dbcubby;\0more".to_vec();
        b.extend(b"dbcubby-update-build:UPDATE-TEST key=RWy from=https://localhost:1/o/r;");
        let m = marks(&b);
        assert_eq!(m.len(), 2);
        let rules = |key: &str, test| Rules { key: key.into(), test, only: None };
        assert!(rules("RWx", false).is_right_build(&m[0]) && !rules("RWx", false).is_right_build(&m[1]));
        assert!(!rules("RWz", false).is_right_build(&m[0]) && !rules("", false).is_right_build(&m[0]));
        assert!(rules("RWy", true).is_right_build(&m[1]) && !rules("RWx", true).is_right_build(&m[0]));
        // 2.0.0: a program built without the packaging scripts says self-built and has no key.
        for other in ["dbcubby-update-build:self-built key= from=https://github.com/cj-fan-fan/dbcubby;", "dbcubby-update-build:self-built key=RWx from=https://github.com/cj-fan-fan/dbcubby;"] {
            assert!(!rules("RWx", false).is_right_build(other) && !rules("", false).is_right_build(other), "{other}");
        }
        assert!(marks(b"nothing").is_empty());
        assert_eq!(marks(b"dbcubby-update-build:"), ["dbcubby-update-build:"]);
    }

    #[test]
    fn a_version_resource() {
        // 1: as programs have it. 0: as makensis writes it, so every installer of ours.
        for structure in [1, 0] {
            let mut exe = b"MZ....".to_vec();
            exe.extend([0xbd, 0x04, 0xef, 0xfe, 0, 0, structure, 0]);
            exe.extend([9, 0, 1, 0, 0, 0, 5, 0]); // file version
            exe.extend([18, 0, 1, 0, 7, 0, 3, 0]); // product version
            assert_eq!(file_version(&exe).unwrap(), "1.18.3.7");
            assert_eq!(file_version(&exe[2..]), None);
            assert_eq!(file_version(&exe[..20]), None);
        }
    }

    #[test]
    fn one_file_of_each_and_one_version() {
        let dir = std::env::temp_dir().join(format!("v118-find-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let all = Rules { key: String::new(), test: false, only: None };
        let put = |n: &str| fs::write(dir.join(n), b"x").unwrap();
        let find = |r: &Rules| super::find(&dir, r);
        assert!(find(&all).is_err());
        put("DBCubby_1.19.0_aarch64.app.tar.gz");
        put("DBCubby_1.19.0_aarch64.dmg");
        assert!(find(&all).err().unwrap().contains("setup.exe"));
        assert_eq!(find(&Rules { only: Some(Target::MacArm64), ..Rules { key: String::new(), test: true, only: None } }).unwrap().version.to_string(), "1.19.0");
        put("DBCubby_1.18.0_x64-setup.exe");
        assert!(find(&all).err().unwrap().contains("不是同一个版本"));
        fs::remove_file(dir.join("DBCubby_1.18.0_x64-setup.exe")).unwrap();
        put("DBCubby_1.19.0_x64-setup.exe");
        assert_eq!(find(&all).unwrap().version.to_string(), "1.19.0");
        put("DBCubby_1.19.0 2_x64-setup.exe");
        assert!(find(&all).is_err());
        fs::remove_file(dir.join("DBCubby_1.19.0 2_x64-setup.exe")).unwrap();
        // The package for trying an update: not even beside the ones to sign, and nor is it one.
        put("DBCubby-UPDATE-CHECK_1.18.99.zip");
        assert!(find(&all).err().unwrap().contains("不能发布"));
        fs::remove_file(dir.join("DBCubby-UPDATE-CHECK_1.18.99.zip")).unwrap();
        assert!(find(&all).is_ok());
        assert!(super::find(&dir.join("nothing"), &all).err().unwrap().contains("没有这个文件夹"));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// What macOS puts into every folder doesn't count; anything else is named.
    #[test]
    fn nothing_else_in_the_folder() {
        let dir = std::env::temp_dir().join(format!("v118-strangers-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let put = |n: &str| fs::write(dir.join(n), b"x").unwrap();
        for n in ["DBCubby_1.19.0_aarch64.app.tar.gz", "DBCubby_1.19.0_aarch64.dmg", "DBCubby_1.19.0_x64-setup.exe", "DBCubby_1.19.0_aarch64.app.tar.gz.build", "DBCubby_1.19.0_x64-setup.exe.build", "notes.zh.txt", "notes.en.txt", ".DS_Store", ".localized", "Icon\r", "._DBCubby_1.19.0_aarch64.dmg"] {
            put(n);
        }
        let look = || no_strangers(&dir, &find(&dir, &Rules { key: String::new(), test: false, only: None }).unwrap());
        look().unwrap();
        for n in ["DBCubby_1.19.0_aarch64.zip", "notes.zh.rtf", "DBCubby_1.19.0_aarch64.dmg.build", ".hidden"] {
            put(n);
            let e = look().unwrap_err();
            assert!(e.contains(&format!("不认识的东西：{n}。")), "{e}");
            fs::remove_file(dir.join(n)).unwrap();
        }
        // A folder too; all of them at once; nothing in a name that would move the cursor.
        fs::create_dir(dir.join("old")).unwrap();
        put("a\u{1b}[2Jb");
        assert!(look().unwrap_err().contains("不认识的东西：a[2Jb、old。"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn text_for_a_terminal() {
        assert_eq!(readable("第一条\n\t- <b>x</b> 😀 é"), ("第一条\n\t- <b>x</b> 😀 é".to_owned(), 0));
        assert_eq!(readable("a\u{1b}[2J\u{1b}]0;t\u{7}b\rc\u{9b}31m\u{202e}d\u{200b}\u{feff}"), ("a[2J]0;tbc31md".to_owned(), 8));
    }

    /// macOS's own app: signed with certificates that say whose it is.
    #[test]
    fn a_certificate_is_refused() {
        let e = signed_by_nobody(Path::new("/System/Applications/Calculator.app")).unwrap_err();
        assert!(e.contains("证书") && !e.contains("Apple"), "{e}");
        assert!(signed_by_nobody(Path::new("/tmp")).is_err());
    }

    #[test]
    fn the_next_version() {
        let v = |s: &str| Version::parse(s).unwrap();
        let log = "# 更新记录\n\n## 1.18.0（未发布）\n### 1.99.0\n## 1.17.0（2026-12-20）\n## 1.9.0 (x)\n## 其他\n";
        assert_eq!(last_version(log, v("1.18.0")), Some(v("1.17.0")));
        assert_eq!(last_version(log, v("1.19.0")), Some(v("1.18.0")));
        assert_eq!(last_version("", v("1.19.0")), None);
        // The real one can be read.
        let ours = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/CHANGELOG.md")).unwrap();
        assert!(last_version(&ours, v("99999.0.0")) >= Some(v("1.18.0")));

        for next in ["1.17.1", "1.17.9", "1.18.0", "1.18.1", "1.19.0", "2.0.0"] {
            assert_eq!(odd_step(v("1.17.0"), v(next)), None, "{next}");
        }
        for odd in ["99999.0.0", "3.0.0", "2.1.0", "1.180.0", "1.18.99", "1.17.99", "1.20.0"] {
            assert!(odd_step(v("1.17.0"), v(odd)).unwrap().contains("大得太多"), "{odd}");
        }
        assert!(odd_step(v("1.18.0"), v("1.17.5")).unwrap().contains("收不到"));
    }
}
