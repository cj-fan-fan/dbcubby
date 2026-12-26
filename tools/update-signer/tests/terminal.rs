//! What becomes of a pasted backup: not on the screen, not run by the shell, not in its history,
//! whatever else came with it and whichever way the tool ends. All keys are made here.

#[path = "../src/clipboard.rs"]
#[allow(dead_code)]
mod clipboard;
mod shell;

use shell::{folder, has_none_of, key, Shell};

const PASTE_HERE: &str = "（不会显示）：";
const GOOD: &str = "这份备份是好的";

/// check-backup, with `paste` handed over in pieces, `gap` ms apart. The answer has to come, the
/// exit code has to fit, and nothing of the key may be anywhere.
fn backup(line: &str, public: &str, pieces: &[String], gap: u64, answer: &str) {
    let mut s = Shell::new();
    s.command(&format!("$TOOL check-backup --test-keychain /tmp/v118-none.keychain-db --test-key {public}"), PASTE_HERE);
    assert!(!s.shows_typing());
    for p in pieces {
        s.paste(p);
        s.wait(gap);
    }
    s.until(answer);
    assert_eq!(s.back(), if answer == GOOD { 0 } else { 1 });
    let (screen, history) = s.end();
    has_none_of(&screen, line);
    has_none_of(&history, line);
    // Nothing that came along was taken for a command either.
    assert!(!screen.contains("command not found"), "{screen}");
    let ran: Vec<_> = history.lines().collect();
    assert!(ran.len() == 3 && ran[0].contains("check-backup") && ran[1].contains("echo code=") && ran[2].contains("exit"), "{history}");
}

fn whole(s: String) -> Vec<String> {
    vec![s]
}

#[test]
fn one_line_is_taken() {
    let (l, p) = key();
    backup(&l, &p, &whole(format!("{l}\n")), 0, GOOD);
    // With empty lines around it, as a triple click copies it.
    backup(&l, &p, &whole(format!("\n{l}\n\n")), 0, GOOD);
    // 回车 pressed by hand, a while after.
    backup(&l, &p, &[l.clone(), "\n".into()], 500, GOOD);
    // In pieces, as a slow connection would.
    let pieces: Vec<String> = l.as_bytes().chunks(50).map(|c| String::from_utf8(c.to_vec()).unwrap()).chain(["\n".into()]).collect();
    backup(&l, &p, &pieces, 100, GOOD);
}

#[test]
fn more_than_one_line_goes_nowhere() {
    let (l, p) = key();
    let more = "粘贴了不止一行，没有使用";
    backup(&l, &p, &whole(format!("DBCubby 更新签名密钥\n{l}\n")), 0, more);
    backup(&l, &p, &whole(format!("DBCubby 更新签名密钥\n\n{l}")), 0, more);
    backup(&l, &p, &whole(format!("标题\n{l}\n以上是密钥，2026-12-21 存的\ntouch ran\n")), 0, more);
    // Broken in the middle by what it was kept in.
    backup(&l, &p, &whole(format!("{}\n{}\n", &l[..60], &l[60..])), 0, more);
    // The second line comes later than the first.
    backup(&l, &p, &["标题\n".into(), l[..80].into(), l[80..].into(), "\nx\n".into()], 150, more);
}

#[test]
fn a_very_long_paste_goes_nowhere() {
    let (l, p) = key();
    // More than a terminal takes in one line (1024), and more than the tool keeps.
    backup(&l, &p, &whole(format!("{}{l}\n", "很长".repeat(1000))), 0, "这不是一份完整的密钥备份");
    backup(&l, &p, &whole(format!("{}\n{l}\n", "很长的一段说明".repeat(1000))), 0, "粘贴了不止一行，没有使用");
    backup(&l, &p, &whole(format!("{l}\n").repeat(400)), 0, "粘贴的内容太长了");
}

/// The whole note, pasted where a word was asked for.
#[test]
fn a_key_pasted_at_the_wrong_question() {
    let (l, p) = key();
    for note in [format!("{l}\n"), format!("{l}\n{l}\n"), format!("更新密钥：{l}\n"), format!("DBCubby 更新签名密钥\n{l}\n账户 x\n")] {
        let d = folder("wrong");
        let mut s = Shell::new();
        s.command(&format!("$TOOL restore --test-keychain {}/k.keychain-db --test-key {p}", d.display()), "再按回车：");
        s.paste(&note);
        s.until("粘贴进来的是密钥");
        s.until("⌘K");
        assert_eq!(s.back(), 1);
        let (screen, history) = s.end();
        has_none_of(&screen, &l);
        has_none_of(&history, &l);
        assert!(!screen.contains("command not found") && history.lines().count() == 3, "{screen}\n{history}");
        std::fs::remove_dir_all(d).unwrap();
    }
}

/// An answer that isn't it, and one that is with something behind it.
#[test]
fn the_word_and_nothing_else() {
    let (l, p) = key();
    let d = folder("word");
    let mut s = Shell::new();
    let restore = format!("$TOOL restore --test-keychain {}/k.keychain-db --test-key {p}", d.display());
    for (typed, answer) in [("恢复\n", "输入的不一样"), ("\n", "什么都没有输入"), ("恢复密钥\nrm -rf x\n", "粘贴了不止一行，没有继续"), ("\x04", "没有继续")] {
        s.command(&restore, "再按回车：");
        s.paste(typed);
        s.until(answer);
        assert_eq!(s.back(), 1);
    }
    // The word, with one character taken back: shown, and accepted.
    s.command(&restore, "再按回车：");
    s.paste("恢复密码\x7f钥");
    s.until("钥");
    s.paste("\n");
    s.until(PASTE_HERE);
    s.paste(&format!("{l}\n"));
    s.until("已经恢复到钥匙串");
    assert_eq!(s.back(), 0);
    // The terminal is what it was: line by line, showing what is typed. All of what stty says,
    // up to the next prompt: it may come in more than one piece.
    s.paste("stty -a\n");
    s.idle();
    let screen = s.screen();
    let stty = &screen[screen.rfind("stty -a").unwrap()..];
    assert!([" icanon ", " isig ", " echo ", "susp = ^Z", "min = 1"].iter().all(|w| stty.contains(w)), "{stty}");
    // There is one now. What is typed while it says so isn't left for the shell.
    s.command(&restore, "再按回车：");
    s.paste("恢复密钥\n");
    s.until("钥匙串里已经有一把了");
    s.paste(&format!("{l}\n"));
    assert_eq!(s.back(), 1);
    let (screen, history) = s.end();
    has_none_of(&screen, &l);
    has_none_of(&history, &l);
    assert!(!screen.contains("command not found"), "{screen}");
    std::fs::remove_dir_all(d).unwrap();
}

/// Ctrl+C, at a question and in the middle of a paste.
#[test]
fn stopped_by_ctrl_c() {
    let (l, p) = key();
    let command = format!("$TOOL check-backup --test-keychain /tmp/v118-none.keychain-db --test-key {p}");
    let mut s = Shell::new();
    for paste in [vec!["\x03".to_owned()], vec!["\x03".into(), format!("{l}\n")], vec![l[..90].into(), "\x03".into(), format!("{}\n{l}\n", &l[90..])], vec![format!("{l}\n"), format!("\x03{l}\n")]] {
        s.command(&command, PASTE_HERE);
        for p in paste {
            s.paste(&p);
            s.wait(20);
        }
        s.until("已取消");
        assert_eq!(s.back(), 130);
    }
    let (screen, history) = s.end();
    has_none_of(&screen, &l);
    has_none_of(&history, &l);
    assert!(!screen.contains("command not found") && history.lines().count() == 9, "{screen}\n{history}");
}

/// What was typed before the question isn't an answer to it.
#[test]
fn typed_too_early() {
    let (l, p) = key();
    let mut s = Shell::new();
    // `sleep` stands for the time the tool needs to start.
    s.paste(&format!("stty -echo; sleep 1; $TOOL check-backup --test-keychain /tmp/v118-none.keychain-db --test-key {p}; stty echo\n"));
    s.wait(400);
    s.paste(&format!("{l}\n"));
    s.until(PASTE_HERE);
    s.paste("x\n");
    s.until("这不是一份完整的密钥备份");
    s.back();
    let (screen, history) = s.end();
    has_none_of(&screen, &l);
    has_none_of(&history, &l);
}

/// A new key when there is one: what is said, and how the old one is put aside.
#[test]
fn another_key_after_the_first() {
    let d = folder("another");
    let mut s = Shell::new();
    let k = |what: &str| format!("$TOOL {what} --test-keychain {}/k.keychain-db", d.display());
    let public = |s: &Shell| {
        let screen = s.screen();
        screen.lines().rev().find(|l| l.starts_with("RW")).unwrap().to_owned()
    };
    s.command(&k("create"), "再按回车：");
    s.paste("生成密钥\n");
    s.until("密钥已经存进钥匙串");
    assert_eq!(s.back(), 0);
    let old = public(&s);
    s.command(&k("create"), "再按回车：");
    s.paste("生成密钥\n");
    s.until(&old);
    s.until("这是旧的公钥，不要再写进代码");
    s.until("retire");
    assert_eq!(s.back(), 1);
    // As often as it takes on one day: the old ones have the time in their names.
    let mut seen = vec![old];
    for _ in 0..2 {
        s.command(&k("retire"), "再按回车：");
        s.paste("停用旧密钥\n");
        s.until("旧的密钥还在钥匙串里");
        assert_eq!(s.back(), 0);
        s.command(&k("create"), "再按回车：");
        s.paste("生成密钥\n");
        s.until("密钥已经存进钥匙串");
        assert_eq!(s.back(), 0);
        let new = public(&s);
        assert!(!seen.contains(&new));
        seen.push(new);
    }
    let screen = s.screen();
    let mut names: Vec<&str> = screen.lines().filter_map(|l| l.split_once("改名叫“")).map(|(_, l)| l.split_once('”').unwrap().0).collect();
    names.dedup();
    assert!(names.len() == 2 && names.iter().all(|n| n.starts_with("DBCubby 更新签名密钥（旧的，20") && n.matches(':').count() == 2), "{names:?}");
    s.end();
    std::fs::remove_dir_all(d).unwrap();
}

/// copy-backup: the key on a clipboard of this test's own until 回车, Ctrl+C or a copy of
/// something else; never on the screen, in the shell or its history, also when pasted there.
#[test]
fn the_key_on_the_clipboard_and_off_again() {
    let d = folder("copy");
    let keychain = d.join("k.keychain-db");
    let board = clipboard::test_name(&keychain);
    let mut s = Shell::new();
    let k = |what: &str| format!("$TOOL {what} --test-keychain {}", keychain.display());
    s.command(&k("create"), "再按回车：");
    s.paste("生成密钥\n");
    s.until("密钥已经存进钥匙串");
    assert_eq!(s.back(), 0);
    let copy = |s: &mut Shell| {
        s.command(&k("copy-backup"), "再按回车：");
        s.paste("复制密钥\n");
        s.until("自动清掉：");
        let (copied, concealed) = clipboard::read(&board);
        assert!(concealed);
        String::from_utf8(copied.unwrap()).unwrap()
    };

    // Pasted into the terminal by mistake, as 回车.
    let line = copy(&mut s);
    assert!(line.starts_with("dbcubby-update-key-1:") && line.len() > 200, "{}", line.len());
    s.paste(&format!("{line}\n{line}\n"));
    s.until("剪贴板清掉了");
    s.until("check-backup");
    assert_eq!(s.back(), 0);
    assert_eq!(clipboard::read(&board).0.unwrap_or_default(), b"");

    // Ctrl+C.
    assert_eq!(copy(&mut s), line);
    s.paste("\x03");
    s.until("已取消");
    assert_eq!(s.back(), 130);
    assert_eq!(clipboard::read(&board).0.unwrap_or_default(), b"");

    // Something copied since is somebody's.
    copy(&mut s);
    let other = clipboard::put(Some(&board), b"copied since").unwrap();
    s.paste("\n");
    s.until("没有动它");
    assert_eq!(s.back(), 0);
    assert_eq!(clipboard::read(&board).0.unwrap(), b"copied since");
    drop(other);
    clipboard::release(&board);

    let (screen, history) = s.end();
    has_none_of(&screen, &line);
    has_none_of(&history, &line);
    assert!(!screen.contains("command not found") && history.lines().count() == 9, "{screen}\n{history}");
    std::fs::remove_dir_all(d).unwrap();
}
