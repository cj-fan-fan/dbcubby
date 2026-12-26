//! The update key and the signing (1.18.0), for scripts/update-key.sh and scripts/update-sign.sh.
//!
//! What is done with the real key wants a person at a real terminal; without one it stops before
//! the keychain is opened. `--test-keychain <file below /tmp>` is the only other way: that opens
//! the file given and nothing else.

mod clipboard;
mod key;
mod keyboard;
mod keychain;
mod leaving;
mod release;
#[path = "../../../src-tauri/src/update/verify.rs"]
#[allow(dead_code)]
mod verify;

use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};
use std::time::Duration;

use keyboard::Keyboard;
use keychain::{Item, Keychain, Trusted};
use release::Rules;
use verify::Target;
use zeroize::Zeroizing;

const HOW: &str = "用法：
  scripts/update-key.sh create         生成更新签名密钥，存进“登录”钥匙串，打印公钥
  scripts/update-key.sh public         再打印一次公钥
  scripts/update-key.sh copy-backup    把密钥复制到剪贴板，好存进密码管理器（屏幕上不显示）
  scripts/update-key.sh check-backup   核对密码管理器里的那份备份能不能用
  scripts/update-key.sh restore        从备份恢复到这台电脑的钥匙串
  scripts/update-key.sh retire         要换密钥时：把钥匙串里旧的那把改名留着
  scripts/update-sign.sh <文件夹>       核对、签名，写出 latest.json 等
  scripts/update-sign.sh verify <文件夹>  核对签好的（或上传后重新下载的）一套文件";

fn main() {
    leaving::watch();
    let code = match std::panic::catch_unwind(|| run(std::env::args().skip(1).collect())) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            eprintln!("错误：{e}");
            1
        }
        Err(_) => 101,
    };
    leaving::leave(code)
}

/// The options tests use.
#[derive(Default)]
struct Test {
    keychain: Option<PathBuf>,
    /// The test key's public half, in place of src-tauri/update-key.pub.
    key: Option<String>,
    only: Option<Target>,
}

fn run(args: Vec<String>) -> Result<(), String> {
    let mut test = Test::default();
    let mut words = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().ok_or(format!("{a} 后面少了内容"));
        match a.as_str() {
            "--test-keychain" => test.keychain = Some(test_keychain(&value()?)?),
            "--test-key" => test.key = Some(value()?),
            "--test-only" => {
                let v = value()?;
                test.only = Some(Target::ALL.into_iter().find(|t| t.key() == v).ok_or(HOW)?);
            }
            _ => words.push(a),
        }
    }
    if test.keychain.is_none() && (test.key.is_some() || test.only.is_some()) {
        return Err("--test-key 和 --test-only 只能和 --test-keychain 一起用".into());
    }
    match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["create"] => create(&test),
        ["public"] => public(&test),
        ["copy-backup"] => copy_backup(&test),
        ["check-backup"] => check_backup(&test),
        ["restore"] => restore(&test),
        ["retire"] => retire(&test),
        ["sign", folder] => sign(Path::new(folder), &test),
        ["verify", folder] => {
            let v = release::verify_folder(Path::new(folder), &rules(&test)?)?;
            println!("这一套文件可以用：{v}");
            Ok(())
        }
        ["same-app", tar, dmg] => release::same(Path::new(tar), Path::new(dmg)),
        _ => Err(HOW.into()),
    }
}

/// Only a file below /tmp, whatever the path goes through.
fn test_keychain(path: &str) -> Result<PathBuf, String> {
    let p = Path::new(path);
    let folder = p.parent().and_then(|d| d.canonicalize().ok()).ok_or("--test-keychain：没有这个文件夹")?;
    let file = p.file_name().ok_or("--test-keychain：少了文件名")?;
    let whole = folder.join(file);
    if !folder.starts_with("/private/tmp") || std::fs::symlink_metadata(&whole).is_ok_and(|m| !m.is_file()) {
        return Err("--test-keychain 只能是 /tmp 下面的一个文件".into());
    }
    Ok(whole)
}

const CHANGELOG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/CHANGELOG.md");

/// The public key in the code this tool was built from.
fn built_in_key() -> Result<Option<String>, String> {
    const FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../src-tauri/update-key.pub");
    match std::fs::read_to_string(FILE) {
        Ok(t) => Ok(Some(t.trim().to_owned()).filter(|t| !t.is_empty())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{FILE}：{e}")),
    }
}

fn rules(test: &Test) -> Result<Rules, String> {
    let key = match (&test.keychain, &test.key) {
        (Some(_), Some(k)) => k.clone(),
        (Some(_), None) => return Err("测试还要 --test-key".into()),
        _ => built_in_key()?.ok_or("没有 src-tauri/update-key.pub：公钥还没有写进代码")?,
    };
    Ok(Rules { key, test: test.keychain.is_some(), only: test.only })
}

/// The terminal, taken before anything else is done and kept to the end. For the real key there
/// has to be one. Tests may do without: then nothing is asked, and the backup comes from a pipe.
fn keyboard(test: &Test) -> Result<Option<Keyboard>, String> {
    if test.keychain.is_some() && !std::io::stdin().is_terminal() {
        return Ok(None);
    }
    Keyboard::take().map(Some)
}

/// For what changes something: a person who says so.
fn ask_first(keys: &Option<Keyboard>, what: &str, word: &str) -> Result<(), String> {
    let Some(keys) = keys else { return Ok(()) };
    println!("{what}");
    if keys.ask(&format!("要继续，输入“{word}”再按回车："))? == word {
        Ok(())
    } else {
        Err("输入的不一样，没有继续".into())
    }
}

/// The login keychain; tests: the file given. After [`ask_first`] only.
fn open(test: &Test) -> Result<Keychain, String> {
    match &test.keychain {
        Some(f) => Keychain::test(f, "test"),
        None => {
            let home = std::env::var_os("HOME").ok_or("没有 HOME")?;
            Keychain::open(&Path::new(&home).join("Library/Keychains/login.keychain-db"))
        }
    }
}

fn create(test: &Test) -> Result<(), String> {
    let keys = keyboard(test)?;
    if test.keychain.is_none() && built_in_key()?.is_some() {
        return Err("代码里已经有更新公钥了（src-tauri/update-key.pub）。换一把新的，装过旧版的人就收不到更新，只能手动重装。\n钥匙串里那把不见了，请用 scripts/update-key.sh restore 从备份恢复".into());
    }
    ask_first(&keys, "会生成一把新的更新签名密钥，存进“登录”钥匙串。", "生成密钥")?;
    let keychain = open(test)?;
    if let Some(item) = keychain.find()? {
        return Err(format!(
            "钥匙串里已经有一把了，没有生成新的。它的公钥是：\n{}\n\n是刚才生成的，还没有写进代码：就用它，不用再生成。\n想换一把新的：这是旧的公钥，不要再写进代码。先运行 scripts/update-key.sh retire 把旧的改名留着，再运行 create",
            item.public()?
        ));
    }
    println!("正在生成，要几秒钟…");
    let (line, public) = key::create()?;
    keychain.add(&line, &public, test.keychain.is_some())?;
    println!("\n密钥已经存进钥匙串。公钥是（可以给任何人看）：\n\n{public}\n");
    if test.keychain.is_none() {
        println!("{BACKUP}");
    }
    Ok(())
}

const BACKUP: &str = "现在请备份一份。只有这一份丢了，就再也发不了更新。备份要放在这台 Mac 以外也找得到的地方。
  1. 先关掉系统的剪贴板历史：打开“系统设置 › 聚焦”，关掉“来自剪贴板的结果”（没有这一项就跳过）。用了别的剪贴板历史工具的话，先退出它。
  2. 在终端里运行 scripts/update-key.sh copy-backup，它把密钥直接复制到剪贴板，屏幕上不会出现。macOS 会问一次：输入 Mac 的登录密码，点“允许”，不要点“始终允许”。
  3. 在密码管理器里新建一条，单独粘贴在“密码”那一格里，不要和别的字放在一起。没有密码管理器，用 Mac 自带的“密码”就可以（要在 iCloud 里开着“密码与钥匙串”）。
  4. 运行 scripts/update-key.sh check-backup，从密码管理器里只复制这一行，粘贴一次，确认备份能用。
  5. 清掉剪贴板：运行 pbcopy < /dev/null，再到“系统设置 › 聚焦”点“清除剪贴板历史”。然后可以把第 1 步关掉的再打开。
第 2 步没有复制上时，用“钥匙串访问”：
  - 用聚焦搜索（⌘空格）打开“钥匙串访问”。如果先问要不要用“密码”，选“打开钥匙串访问”。左边选“登录”，右上角搜“DBCubby 更新签名密钥”。
  - 双击它，勾选“显示密码”，输入 Mac 的登录密码，点“允许”（不要点“始终允许”）。
  - 显示出来的是一整行，以 dbcubby-update-key-1: 开头，格子里显示不全：点一下那一格，⌘A 全选，再 ⌘C。然后接着做第 3 步。
以后每次签名，macOS 都会问能不能读这一条：输入登录密码，点“允许”，不要点“始终允许”。";

const CLEAR: &str = "请清掉剪贴板：运行 pbcopy < /dev/null，再到“系统设置 › 聚焦”点“清除剪贴板历史”";

/// To change the key: the old one stays in the keychain under another name. Only when the code has
/// no key any more, so that nobody does it by mistake.
fn retire(test: &Test) -> Result<(), String> {
    let keys = keyboard(test)?;
    if test.keychain.is_none() && built_in_key()?.is_some() {
        return Err("代码里还写着现在的公钥（src-tauri/update-key.pub），没有改钥匙串。真的要换密钥，先把那个文件删掉并提交，见 docs/release-steps.md「密钥可能被别人拿到了」".into());
    }
    ask_first(&keys, "会把“登录”钥匙串里现在的更新签名密钥改名留着（不删除），好生成一把新的。", "停用旧密钥")?;
    let item = open(test)?.find()?.ok_or("钥匙串里没有更新签名密钥，不用停用。直接运行 scripts/update-key.sh create")?;
    let now = std::process::Command::new("/bin/date").arg("+%Y-%m-%d %H:%M:%S").output().map_err(|e| e.to_string())?;
    let name = item.put_aside(String::from_utf8_lossy(&now.stdout).trim())?;
    println!("旧的密钥还在钥匙串里，改名叫“{name}”。现在运行 scripts/update-key.sh create 生成新的");
    Ok(())
}

fn public(test: &Test) -> Result<(), String> {
    if test.keychain.is_none() {
        // The code's, when there is one: nothing else needs opening.
        if let Some(k) = built_in_key()? {
            println!("{k}");
            return Ok(());
        }
    }
    let keys = keyboard(test)?;
    ask_first(&keys, "会在“登录”钥匙串里找更新签名密钥，只读它的公钥。", "看公钥")?;
    let item = open(test)?.find()?.ok_or("钥匙串里没有更新签名密钥。先运行 scripts/update-key.sh create")?;
    println!("{}", item.public()?);
    Ok(())
}

/// The backup, pasted without being shown.
fn typed_backup(keys: &Option<Keyboard>) -> Result<Zeroizing<String>, String> {
    if let Some(keys) = keys {
        return keys.hidden("把备份里 dbcubby-update-key-1: 开头的那一行粘贴进来，再按回车（不会显示）：");
    }
    let mut line = Zeroizing::new(String::with_capacity(1024));
    std::io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
    Ok(line)
}

/// What the backup has to match: the code's public key, else the one in the keychain.
fn expected(test: &Test) -> Result<String, String> {
    if let Some(k) = if test.keychain.is_some() { test.key.clone() } else { built_in_key()? } {
        return Ok(k);
    }
    open(test)?.find()?.ok_or("代码和钥匙串里都没有公钥，不知道备份应该对上哪一把")?.public()
}

/// Changes nothing, so nothing is asked before the backup: a question first is where the backup
/// would get pasted.
fn check_backup(test: &Test) -> Result<(), String> {
    let keys = keyboard(test)?;
    let line = typed_backup(&keys)?;
    let public = key::Key::open(&line)?.public();
    drop(line);
    if public != expected(test)? {
        return Err("这份备份能解开，但不是现在用的这把密钥".into());
    }
    println!("这份备份是好的。{CLEAR}");
    Ok(())
}

fn restore(test: &Test) -> Result<(), String> {
    let keys = keyboard(test)?;
    let want = if test.keychain.is_some() { test.key.clone() } else { built_in_key()? }.ok_or("代码里没有公钥（src-tauri/update-key.pub），没法核对这份备份是不是对的")?;
    ask_first(&keys, "会把一份备份存进“登录”钥匙串。先不要粘贴备份，下一步才要。", "恢复密钥")?;
    let keychain = open(test)?;
    if keychain.find()?.is_some() {
        return Err("钥匙串里已经有一把了，没有覆盖".into());
    }
    let line = typed_backup(&keys)?;
    let k = key::Key::open(&line)?;
    if k.public() != want {
        return Err("这份备份能解开，但和代码里的公钥不是一对，没有存".into());
    }
    keychain.add(line.trim(), &want, test.keychain.is_some())?;
    println!("已经恢复到钥匙串。{CLEAR}");
    Ok(())
}

fn sign(folder: &Path, test: &Test) -> Result<(), String> {
    let keys = keyboard(test)?;
    let rules = rules(test)?;
    // Everything that can be found wrong without the key is, before macOS asks for it.
    let ready = release::prepare(folder, &rules)?;
    let version = ready.version().to_string();
    println!("{}", ready.notes_to_read());
    if let Some(keys) = &keys {
        println!("\n文件都核对过了。接下来 macOS 会问能不能读钥匙串：输入登录密码，点“允许”，不要点“始终允许”。");
        if keys.ask("要签名，输入这一版的版本号（三个数字，中间是点）再按回车：")? != version {
            return Err(format!("输入的不是文件的版本号（{version}），没有签名"));
        }
        let changelog = std::fs::read_to_string(CHANGELOG).map_err(|e| format!("{CHANGELOG}：{e}"))?;
        let odd = release::last_version(&changelog, ready.version()).and_then(|last| release::odd_step(last, ready.version()));
        if let Some(odd) = odd {
            println!("\n注意：{odd}。");
            if keys.ask("确定就是这个版本号，再输入一次：")? != version {
                return Err("没有签名".into());
            }
        }
    }
    let item = open(test)?.find()?.ok_or("钥匙串里没有更新签名密钥。新电脑上先运行 scripts/update-key.sh restore")?;
    asks_first(&item, test).map_err(|who| format!("{who}没有签名。\n{TIGHTEN}，再试一次"))?;
    let line = item.read()?;
    let key = key::Key::open(&line)?;
    drop(line);
    let up = release::sign(&ready, &key, &rules)?;
    println!("\nDBCubby {version} 签好了。要上传的文件：");
    for f in up {
        println!("  {f}");
    }
    // 始终允许 answered just now: the next time, months later, would be too late to hear of it.
    if let Err(who) = asks_first(&item, test) {
        println!("\n注意：{who}签名没有受影响，但下次签名以前请改回来。\n{TIGHTEN}");
    }
    Ok(())
}

/// Nobody may read the key without macOS asking; otherwise who may, to be said. Test keychains
/// are made so that the test itself may (`Keychain::add`): there the list isn't looked at.
fn asks_first(item: &Item, test: &Test) -> Result<(), String> {
    if test.keychain.is_some() {
        return Ok(());
    }
    nobody_listed(item.trusted()?)
}

fn nobody_listed(who: Trusted) -> Result<(), String> {
    match who {
        Trusted::Nobody => Ok(()),
        Trusted::Everybody => Err("所有程序都能直接读这把密钥。这通常是点过一次“始终允许”。".into()),
        Trusted::These(who) => Err(format!("有程序可以不经询问直接读这把密钥：{}。这通常是点过一次“始终允许”。", who.join("、"))),
    }
}

const TIGHTEN: &str = "请打开“钥匙串访问”（如果先问要不要用“密码”，选“打开钥匙串访问”），双击“DBCubby 更新签名密钥”，在“访问控制”里选“允许访问之前确认”，把下面“始终允许通过这些应用程序访问”里的程序都减掉，点“保存更改”";

/// How long the key stays on the clipboard at most.
const ON_THE_CLIPBOARD: Duration = Duration::from_secs(60);

/// The key, from the keychain straight to the clipboard, for the password manager. Read by this
/// program, so that macOS asks on its behalf: answered 始终允许 for `/usr/bin/security`, as the
/// steps once said to copy it, any program of the account could have read the key through it.
fn copy_backup(test: &Test) -> Result<(), String> {
    let keys = keyboard(test)?;
    ask_first(&keys, "会把“登录”钥匙串里的更新签名密钥复制到剪贴板，好粘贴进密码管理器，屏幕上不会出现。接下来 macOS 会问能不能读它：输入 Mac 的登录密码，点“允许”，不要点“始终允许”。", "复制密钥")?;
    let item = open(test)?.find()?.ok_or("钥匙串里没有更新签名密钥。先运行 scripts/update-key.sh create，换了电脑用 restore")?;
    asks_first(&item, test).map_err(|who| format!("{who}没有复制。\n{TIGHTEN}，再试一次"))?;
    let line = item.read()?;
    if !line.starts_with(key::PREFIX) {
        return Err("钥匙串里的内容不是一把更新密钥，没有复制".into());
    }
    let name = test.keychain.as_deref().map(clipboard::test_name);
    on_the_clipboard(|| clipboard::put(name.as_deref(), line.as_bytes()))?;
    drop(line);
    println!("已经复制到剪贴板（只在这台 Mac 上，剪贴板历史工具不会记下它）。现在到密码管理器里粘贴，见第 3 步。");
    let wait = format!("粘贴好了回到这里按回车，剪贴板会清掉；{} 秒以后也会自动清掉：", ON_THE_CLIPBOARD.as_secs());
    let entered = match &keys {
        Some(keys) => keys.enter_within(&wait, ON_THE_CLIPBOARD)?,
        None => std::io::stdin().lock().read_line(&mut String::new()).map_err(|e| e.to_string())? > 0,
    };
    let put = leaving::held().clipboard.take();
    let cleared = put.as_ref().is_some_and(clipboard::Put::take_back);
    drop(put);
    match (entered, cleared) {
        (_, false) => println!("剪贴板里已经是后来复制的别的内容了，没有动它。"),
        (true, true) => println!("剪贴板清掉了。"),
        (false, true) => println!("过了 {} 秒，剪贴板清掉了。还没有粘贴好的话，再运行一次。", ON_THE_CLIPBOARD.as_secs()),
    }
    // Who answered 始终允许 just now hears of it now, not at the next signing.
    asks_first(&item, test).map_err(|who| format!("{who}密钥已经复制过了，但请马上改回来，下次签名以前一定要改。\n{TIGHTEN}"))?;
    println!("接着运行 scripts/update-key.sh check-backup，核对存好的备份能不能用。");
    Ok(())
}

/// Puts the key on the clipboard with `put`, written down to be taken back. Ctrl+C waits until
/// both are done: in between, leaving wouldn't know of it and it would stay there.
fn on_the_clipboard(put: impl FnOnce() -> Result<clipboard::Put, String>) -> Result<(), String> {
    let mut h = leaving::held();
    h.clipboard = Some(put()?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing can leave between putting the key on the clipboard and writing down that it is to
    /// be taken back.
    #[test]
    fn the_clipboard_is_written_down_before_anything_can_leave() {
        let name = clipboard::test_name(Path::new(&format!("/tmp/written-down-{}", std::process::id())));
        on_the_clipboard(|| {
            assert!(leaving::busy(), "Ctrl+C could leave now");
            clipboard::put(Some(&name), b"x")
        })
        .unwrap();
        let put = leaving::held().clipboard.take().unwrap();
        assert!(put.take_back());
    }

    /// What is printed after `create` is what docs/release-steps.md says, in the same order.
    #[test]
    fn the_backup_is_explained_as_in_the_steps() {
        let steps = include_str!("../../../docs/release-steps.md");
        let steps = steps.split_once("**马上备份**").unwrap().1.split_once("4. 把屏幕上 `RW` 开头").unwrap().0;
        // 2.0.0: the tool copies it itself. Copied with /usr/bin/security, macOS asked on behalf of
        // that program, and 始终允许 for it let every program of the account read the key.
        let copy = "scripts/update-key.sh copy-backup";
        for (what, text) in [("tool", BACKUP), ("steps", steps)] {
            assert!(!text.contains("find-generic-password") && !text.contains("| pbcopy"), "{what}");
            let mut at = 0;
            for w in ["来自剪贴板的结果", copy, "密码与钥匙串", "scripts/update-key.sh check-backup", "pbcopy < /dev/null", "清除剪贴板历史", "如果先问要不要用“密码”，选", "打开钥匙串访问", keychain::NAME, "显示密码", "⌘A 全选"] {
                at += text[at..].find(w).unwrap_or_else(|| panic!("{what}：没有 {w}，或者不在这个位置")) + w.len();
            }
        }
        assert!(TIGHTEN.contains("选“打开钥匙串访问”"));
    }

    /// Anybody on the list is somebody who can read the key without the owner knowing.
    #[test]
    fn nobody_may_read_the_key_unasked() {
        assert!(nobody_listed(Trusted::Nobody).is_ok());
        assert!(nobody_listed(Trusted::Everybody).unwrap_err().contains("所有程序"));
        let e = nobody_listed(Trusted::These(vec!["/usr/bin/security".into(), "/tmp/x/update-signer".into()])).unwrap_err();
        assert!(e.contains("/usr/bin/security、/tmp/x/update-signer"), "{e}");
    }

    #[test]
    fn a_test_keychain_is_below_tmp_only() {
        let home = std::env::var("HOME").unwrap();
        assert!(test_keychain("/tmp/v118-x.keychain-db").is_ok());
        assert!(test_keychain("/private/tmp/v118-x.keychain-db").is_ok());
        for bad in [format!("{home}/Library/Keychains/login.keychain-db"), "/tmp/../Users/x.keychain-db".into(), "/tmp/nothing-here/x".into(), "/tmp".into(), "/tmp/..".into(), "login.keychain-db".into(), String::new()] {
            assert!(test_keychain(&bad).is_err(), "{bad}");
        }
        // A link in /tmp that leads to somebody's keychain.
        let link = format!("/tmp/v118-link-{}", std::process::id());
        std::os::unix::fs::symlink("/etc/hosts", &link).unwrap();
        assert!(test_keychain(&link).is_err());
        std::fs::remove_file(&link).unwrap();
    }

    /// Test options alone don't turn a check of the real thing into something weaker.
    #[test]
    fn test_options_need_the_test_keychain() {
        for a in [vec!["verify", "/tmp", "--test-key", "RWx"], vec!["verify", "/tmp", "--test-only", "mac-arm64"]] {
            assert!(run(a.into_iter().map(String::from).collect()).unwrap_err().contains("--test-keychain"));
        }
        assert!(run(vec![]).unwrap_err().contains("用法"));
    }
}
