//! docs/release-steps.md, as somebody follows it: every block of commands there is pasted whole
//! into a terminal that was just opened, in a home folder made here. The folder the steps `cd`
//! into is a small repository with the real scripts, which get the test keychain; the packages come
//! from [`packages`] instead of being built. What would read the owner's keychain or clipboard,
//! open a window or use the network is a small program that says what it was asked for.

#[path = "../src/clipboard.rs"]
#[allow(dead_code)]
mod clipboard;
mod packages;
mod repository;
mod shell;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use repository::{git, program, repository, ROOT};
use shell::{folder, has_none_of, key, Shell};

const STEPS: &str = include_str!("../../../docs/release-steps.md");
const STUBS: [&str; 4] = ["security", "pbcopy", "open", "curl"];

/// The blocks marked `sh`, as they are copied from the page.
fn blocks() -> Vec<String> {
    let (mut all, mut one): (Vec<String>, Option<(usize, String)>) = (Vec::new(), None);
    for l in STEPS.lines() {
        let indent = l.len() - l.trim_start().len();
        match &mut one {
            None if l.trim() == "```sh" => one = Some((indent, String::new())),
            None => {}
            Some(_) if l.trim() == "```" => all.push(one.take().unwrap().1),
            Some((n, text)) => {
                assert!(indent >= *n || l.is_empty(), "{l:?}");
                *text += l.get(*n..).unwrap_or_default();
                *text += "\n";
            }
        }
    }
    all
}

/// The folder of the source, under the home folder, as the steps `cd` into it.
fn source_folder() -> String {
    let at = |l: &str| l.trim().strip_prefix("cd ~/").map(str::to_owned);
    blocks().iter().flat_map(|b| b.lines().filter_map(at).collect::<Vec<_>>()).next().expect("步骤里没有 cd ~/")
}

/// The front page and what it shows. In the private repository they are in release/public/;
/// in the public one they are the repository's own front page.
fn front_page() -> (PathBuf, Vec<String>) {
    let private = Path::new(ROOT).join("release/public");
    let (at, mut names): (PathBuf, Vec<String>) = if private.is_dir() {
        let names = fs::read_dir(&private).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        (private, names)
    } else {
        let names = ["README.md", "README.en.md", "assets"].into_iter().filter(|n| Path::new(ROOT).join(n).exists()).map(str::to_owned).collect();
        (PathBuf::from(ROOT), names)
    };
    names.sort();
    (at, names)
}

struct Steps {
    home: PathBuf,
    left: Vec<String>,
}

impl Steps {
    /// The one block with `what` in it, pasted into a new terminal.
    fn paste(&mut self, what: &str) -> Shell {
        let i = self.left.iter().position(|b| b.contains(what)).unwrap_or_else(|| panic!("步骤里没有 {what}"));
        let block = self.left.remove(i);
        self.enter(&block)
    }

    fn enter(&self, block: &str) -> Shell {
        let bin = self.home.join("bin");
        let mut s = Shell::at(self.home.clone(), Some(&bin));
        // Not one of the real ones.
        s.paste(&format!("whence -p {}\n", STUBS.join(" ")));
        for p in STUBS {
            s.until(&format!("{}\n", bin.join(p).display()));
        }
        assert_eq!(s.back(), 0);
        s.paste(block);
        s
    }

    /// For the two signing scripts, from now on.
    fn options(&self, keychain: &str, public: Option<&str>) {
        let k = public.map(|p| format!(" --test-key {p}")).unwrap_or_default();
        fs::write(self.home.join("options"), format!("--test-keychain {}{k}", self.home.join(keychain).display())).unwrap();
    }

    fn asked(&self, stub: &str) -> String {
        fs::read_to_string(self.home.join("asked").join(stub)).unwrap_or_default()
    }
}

/// Every one worked; what was on the screen.
fn went_well(mut s: Shell) -> String {
    s.idle();
    assert_eq!(s.back(), 0, "{}", s.screen());
    let (screen, _) = s.end();
    for wrong in ["not found", "no such file", "错误："] {
        assert!(!screen.contains(wrong), "{screen}");
    }
    screen
}

fn public_in(screen: &str) -> String {
    screen.lines().map(str::trim).find(|l| l.starts_with("RW") && l.len() == 56).unwrap_or_else(|| panic!("{screen}")).to_owned()
}

#[test]
fn every_block_of_commands_runs_as_it_is() {
    let home = folder("steps");
    let src = source_folder();
    let source = home.join(&src);
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::rename(repository(), &source).unwrap();
    // The steps release 1.18.0, the number written in them, so in this copy the change log ends
    // there, as it did on that day. A newer section above it, released or not, makes the tool ask
    // for the number a second time, which the steps don't say.
    let log = fs::read_to_string(source.join("docs/CHANGELOG.md")).unwrap();
    let (first, ours) = (log.find("\n## ").unwrap(), log.find("\n## 1.18.0").unwrap());
    if first != ours {
        fs::write(source.join("docs/CHANGELOG.md"), format!("{}{}", &log[..first], &log[ours..])).unwrap();
        git(&source, &["commit", "-qam", "the change log as on the day of 1.18.0"]);
    }
    // The steps are followed in the private repository, which has the front page in release/public.
    let (front_at, front) = front_page();
    fs::create_dir_all(source.join("release/public")).unwrap();
    fs::copy(format!("{ROOT}/package.json"), source.join("package.json")).unwrap();
    fs::copy(front_at.join("README.md"), source.join("release/public/README.md")).unwrap();
    fs::create_dir_all(home.join("asked")).unwrap();
    let h = home.display();
    // Whoever is asked: the arguments, and what came in.
    program(&home.join("bin/security"), &format!("echo \"$*\" >>'{h}/asked/security'; echo of-the-keychain"));
    program(&home.join("bin/pbcopy"), &format!("cat >'{h}/asked/pbcopy'"));
    program(&home.join("bin/open"), &format!("echo \"$*\" >>'{h}/asked/open'; for f; do :; done; [ -e \"$f\" ]"));
    let site = "https://github.com/cj-fan-fan/dbcubby/releases";
    program(
        &home.join("bin/curl"),
        &format!(
            "[ \"$1 $2\" = '-fL -O' ] || exit 2\ncase \"$3\" in\n  {site}/latest/download/latest.json | {site}/download/v1.18.0/*) cp \"{h}/dbcubby-release/1.18.0/${{3##*/}}\" . ;;\n  *) echo \"no such file: $3\"; exit 22 ;;\nesac"
        ),
    );
    let mut steps = Steps { home: home.clone(), left: blocks() };
    // Scripts that are run by their names can be.
    let mut run_by_name = 0;
    for l in steps.left.iter().flat_map(|b| b.lines()).filter_map(|l| l.split(' ').next()).filter(|p| p.starts_with("scripts/")) {
        assert!(fs::metadata(format!("{ROOT}/{l}")).is_ok_and(|m| m.permissions().mode() & 0o111 == 0o111), "{l}");
        run_by_name += 1;
    }
    assert!(run_by_name >= 8, "{run_by_name}");
    for script in ["update-key.sh", "update-sign.sh"] {
        let at = source.join("scripts").join(script);
        let was = fs::read_to_string(&at).unwrap();
        assert_eq!(was.matches("\nupdate_tool \"$@\"\n").count(), 1);
        fs::write(&at, was.replace("\nupdate_tool \"$@\"\n", "\nupdate_tool \"$@\" $(cat \"$HOME/options\")\n")).unwrap();
    }

    // The key: made, shown again, its backup checked.
    steps.options("made.keychain-db", None);
    let mut s = steps.paste("update-key.sh create");
    s.until("要继续，输入“生成密钥”再按回车：");
    s.paste("生成密钥\n");
    let made = public_in(&went_well(s));
    let mut s = steps.paste("update-key.sh public");
    s.until("要继续，输入“看公钥”再按回车：");
    s.paste("看公钥\n");
    assert_eq!(public_in(&went_well(s)), made);
    // Copied by the tool itself, onto a clipboard of this test's own.
    let mut s = steps.paste("update-key.sh copy-backup");
    s.until("要继续，输入“复制密钥”再按回车：");
    s.paste("复制密钥\n");
    s.until("自动清掉：");
    let board = clipboard::test_name(&home.join("made.keychain-db"));
    let (copied, concealed) = clipboard::read(&board);
    let copied = String::from_utf8(copied.unwrap()).unwrap();
    assert!(copied.starts_with("dbcubby-update-key-1:") && concealed);
    s.paste("\n");
    s.until("剪贴板清掉了");
    has_none_of(&went_well(s), &copied);
    assert_eq!(clipboard::read(&board).0.unwrap_or_default(), b"");
    clipboard::release(&board);
    let (line, public) = key();
    steps.options("restored.keychain-db", Some(&public));
    let mut s = steps.paste("update-key.sh check-backup");
    s.until("（不会显示）：");
    s.paste(&format!("{line}\n"));
    s.until("这份备份是好的");
    has_none_of(&went_well(s), &line);
    went_well(steps.paste("pbcopy < /dev/null"));
    assert_eq!(steps.asked("pbcopy"), "");
    // Nothing reads the keychain through /usr/bin/security.
    assert!(!steps.asked("security").contains("find-generic-password"), "{}", steps.asked("security"));
    // On another computer.
    let mut s = steps.paste("update-key.sh restore");
    s.until("要继续，输入“恢复密钥”再按回车：");
    s.paste("恢复密钥\n");
    s.until("（不会显示）：");
    s.paste(&format!("{line}\n"));
    s.until("已经恢复到钥匙串");
    has_none_of(&went_well(s), &line);

    // The front page. The step names each part of it.
    assert_eq!(front, ["README.en.md", "README.md", "assets"]);
    let step = STEPS.split_once("4. 放首页").unwrap().1.split_once("\n5. ").unwrap().0;
    for n in ["`README.md`", "`README.en.md`", "`assets/`"] {
        assert!(step.contains(n), "第 4 步没有提到 {n}");
    }
    went_well(steps.paste(&format!("open ~/{src}/release/public")));
    assert_eq!(steps.asked("open"), format!("{h}/{src}/release/public\n"));

    // Both packages: the scripts put them where the next step takes them from.
    let packed = home.join("packed");
    for d in ["mac", "windows"] {
        fs::create_dir_all(packed.join(d)).unwrap();
    }
    let mark = packages::mark(&public);
    packages::put_mac(&packed.join("mac"), "DBCubby", "V118 Steps", &mark);
    packages::put_setup(&packed.join("windows"), "DBCubby", "1.18.0", &mark);
    for (script, from, to, said) in [
        ("release.sh", "mac", "aarch64-apple-darwin/release/bundle/dmg", ["TARGET=aarch64-apple-darwin\n", "BUNDLE=\"src-tauri/target/$TARGET/release/bundle\"\n", "DMG_DIR=\"$BUNDLE/dmg\"\n"]),
        ("windows-package.sh", "windows", "win-gnu/x86_64-pc-windows-gnu/release/bundle/nsis", ["CARGO_TARGET_DIR=\"$ROOT/src-tauri/target/win-gnu\"\n", "SETUP=\"$CARGO_TARGET_DIR/x86_64-pc-windows-gnu/release/bundle/nsis/", "\n} >\"$SETUP.build\"\n"]),
    ] {
        let real = fs::read_to_string(source.join("scripts").join(script)).unwrap();
        for w in said {
            assert!(real.contains(w), "{script}: {w}");
        }
        program(&source.join("scripts").join(script), &format!("mkdir -p 'src-tauri/target/{to}'\ncp '{}'/* 'src-tauri/target/{to}/'\necho PACKED", packed.join(from).display()));
    }
    for what in ["npm run release", "scripts/windows-package.sh"] {
        assert!(went_well(steps.paste(what)).contains("PACKED"));
    }
    let release = home.join("dbcubby-release/1.18.0");
    went_well(steps.paste("mkdir -p \"$D\""));
    let names = |d: &PathBuf| {
        let mut v: Vec<String> = fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        v.sort();
        v
    };
    let five = ["DBCubby_1.18.0_aarch64.app.tar.gz", "DBCubby_1.18.0_aarch64.app.tar.gz.build", "DBCubby_1.18.0_aarch64.dmg", "DBCubby_1.18.0_x64-setup.exe", "DBCubby_1.18.0_x64-setup.exe.build"];
    assert_eq!(names(&release), five);
    for f in five {
        assert!(STEPS.contains(&f.replace("1.18.0", "<版本>")), "{f}");
    }
    packages::put_notes(&release);

    let mut s = steps.paste("scripts/update-sign.sh ~/");
    s.until("再按回车：");
    s.paste("1.18.0\n");
    let screen = went_well(s);
    let mut upload: Vec<&str> = screen.split_once("要上传的文件：\n").unwrap().1.lines().take_while(|l| !l.contains("READY>")).filter_map(|l| l.strip_prefix("  ")).map(str::trim).collect();
    upload.sort();
    // The same seven as in the step for uploading, and all that is loaded back.
    let listed = STEPS.split_once("### 4. 上传").unwrap().1.split_once("```\n").unwrap().1.split_once("```").unwrap().0;
    let mut listed: Vec<String> = listed.lines().map(|l| l.trim().replace("<版本>", "1.18.0")).filter(|l| !l.is_empty()).collect();
    listed.sort();
    assert_eq!(upload, listed);
    went_well(steps.paste("curl -fL"));
    let back = home.join("dbcubby-release/1.18.0-check");
    assert_eq!(names(&back), listed);
    let screen = went_well(steps.paste("update-sign.sh verify"));
    assert!(screen.contains("✓"), "{screen}");

    program(&source.join("scripts/update-check-build.sh"), "echo \"CHECK $*.\"; mkdir -p src-tauri/target/update-check");
    let screen = went_well(steps.paste("update-check-build.sh"));
    assert!(screen.contains("CHECK mac 1.17.99.") && screen.contains("CHECK windows 1.17.99."), "{screen}");

    went_well(steps.paste(&format!("open ~/{src}/src-tauri/target/update-check")));
    assert_eq!(steps.asked("open").lines().last(), Some(&*format!("{h}/{src}/src-tauri/target/update-check")));
    let real = fs::read_to_string(format!("{ROOT}/scripts/update-check-build.sh")).unwrap();
    assert!(real.contains("OUT=\"$PWD/src-tauri/target/update-check\"\n"));

    // A new key in place of the first.
    steps.options("made.keychain-db", None);
    let mut s = steps.paste("update-key.sh retire");
    s.until("要继续，输入“停用旧密钥”再按回车：");
    s.paste("停用旧密钥\n");
    went_well(s);
    let create = blocks().into_iter().find(|b| b.contains("update-key.sh create")).unwrap();
    let mut s = steps.enter(&create);
    s.until("要继续，输入“生成密钥”再按回车：");
    s.paste("生成密钥\n");
    assert_ne!(public_in(&went_well(s)), made);

    assert!(steps.left.is_empty(), "没有试过的命令：\n{}", steps.left.join("\n"));
    fs::remove_dir_all(home).unwrap();
}
