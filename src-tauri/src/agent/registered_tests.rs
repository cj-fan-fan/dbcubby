//! Cases for `registered.rs` (1.15.1): every way of writing a file that was
//! tried, what is listed for it, and that 「更新」 changes the one value or nothing.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::os::unix::fs::PermissionsExt;

use super::tests::{app, env, home, put};
use super::*;

const OLD: &str = "/Applications/DB Client.app/Contents/MacOS/db-client";
const NEW: &str = "/Applications/DBCubby.app/Contents/MacOS/db-client";

#[derive(Debug, PartialEq)]
enum Is {
    /// Listed, and updated in place.
    Updated,
    /// Listed, the owner's to edit.
    ByHand,
    /// Only pointed out.
    Mentioned,
    Nothing,
}
use Is::*;

/// Puts `text` (with `OLD`) into the tool's file, presses 「更新」 on every row whatever it says,
/// and returns what the one row was. A refusal leaves the file as it was, an update changes
/// exactly one occurrence of the old path.
fn press(tool: Tool, text: &[u8]) -> Is {
    let h = home();
    let p = put(&h, tool, text);
    let rows = scan(&h, Path::new(NEW));
    assert!(rows.len() <= 1, "{rows:?}");
    let mut is = Nothing;
    for r in rows {
        let res = update(&env(&h), tool, &r.server, &r.program);
        let after = std::fs::read(&p).unwrap();
        assert_eq!(res.is_ok(), r.simple, "{r:?}");
        if r.simple {
            let (a, b) = (String::from_utf8(text.to_vec()).unwrap(), String::from_utf8(after).unwrap());
            let quoted = |s: &str| serde_json::to_string(s).unwrap();
            assert!(
                [quoted(OLD), format!("'{OLD}'"), quoted(OLD).replace("DB Client", "DB\\u0020Client")].iter().any(|o| {
                    a.match_indices(o.as_str()).any(|(at, _)| format!("{}{}{}", a.get(..at).unwrap(), quoted(NEW), a.get(at + o.len()..).unwrap()) == b)
                }),
                "{b}"
            );
            is = Updated;
        } else {
            assert_eq!(after, text);
            is = if r.state == PathState::Mentioned { Mentioned } else { ByHand };
        }
    }
    assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1, "a file left behind");
    std::fs::remove_dir_all(h).unwrap();
    is
}

#[test]
fn toml_cases() {
    const ARGS: &str = "args = [\"--mcp\"]\n";
    for (name, text, is) in [
        ("plain", "[mcp_servers.dbclient]\ncommand = \"OLD\"\nARGS", Updated),
        ("CRLF", "# a\r\n[mcp_servers.dbclient]\r\ncommand = \"OLD\"\r\nargs = [\"--mcp\"]\r\n", Updated),
        ("no newline at the end", "[mcp_servers.dbclient]\nARGScommand = \"OLD\"", Updated),
        ("secrets next to it", "[mcp_servers.x]\ncommand=\"npx\"\nenv = { KEY = \"sk-secret\" }\n[mcp_servers.dbclient]\ncommand = 'OLD'\nARGS", Updated),
        ("no arguments", "[mcp_servers.dbclient]\ncommand = \"OLD\"\n", Mentioned),
        ("byte order mark", "\u{feff}[mcp_servers.dbclient]\ncommand = \"OLD\"\nARGS", Mentioned),
        ("inline", "mcp_servers = { dbclient = { command = \"OLD\", args = [\"--mcp\"] } }\n", Mentioned),
        ("dotted", "[mcp_servers]\ndbclient.command = \"OLD\"\ndbclient.ARGS", Mentioned),
        ("quoted key", "[mcp_servers.\"dbclient\"]\n\"command\" = \"OLD\"\nARGS", Mentioned),
        ("quoted table", "[\"mcp_servers\".dbclient]\ncommand = \"OLD\"\nARGS", Mentioned),
        ("array before", "[mcp_servers.dbclient]\nargs = [\n  [\"a\"],\n  \"b\" ]\ncommand = \"OLD\"\n", Mentioned),
        ("triple quotes around it", "[mcp_servers.dbclient]\ncommand = \"\"\"OLD\"\"\"\nARGS", Mentioned),
        ("a comment after a value", "model = \"x\" # was 'OLD'\n", Mentioned),
        ("a prompt", "instructions = \"run 'OLD' --help\"\n", Mentioned),
        // Three quotes anywhere: never edited, whether or not the table is real.
        ("in a comment, then a prompt", "model = \"x\" # don't use \"\"\" here\ninstructions = \"\"\"\nExample config:\n[mcp_servers.dbclient]\ncommand = \"OLD\"\nARGS\"\"\"\n", ByHand),
        ("in a literal, then a prompt", "sep = '\"\"\"'\ninstructions = \"\"\"\n[mcp_servers.dbclient]\ncommand = \"OLD\"\nARGS\"\"\"\n", ByHand),
        ("in a basic string, then a prompt", "sep = \"'''\"\ninstructions = '''\n[mcp_servers.dbclient]\ncommand = \"OLD\"\nARGS'''\n", ByHand),
        ("escaped in a prompt", "instructions = \"\"\"\na \\\"\"\" b\n[mcp_servers.dbclient]\ncommand = \"OLD\"\nARGS\"\"\"\n", ByHand),
        ("closed on its line", "one = \"\"\"x\"\"\"\n[mcp_servers.dbclient]\ncommand = \"OLD\"\nARGS", ByHand),
        ("in a comment, a real table after", "model = \"x\" # don't use \"\"\" here\n[mcp_servers.dbclient]\ncommand = \"OLD\"\nARGS", ByHand),
        ("after the table", "[mcp_servers.dbclient]\ncommand = \"OLD\"\nARGS# '''\n", ByHand),
    ] {
        assert_eq!(press(Tool::Codex, text.replace("ARGS", ARGS).replace("OLD", OLD).as_bytes()), is, "{name}");
    }
    // Not UTF-8: not read.
    assert_eq!(press(Tool::Codex, &[b"# \xff\n".to_vec(), OLD.into()].concat()), Nothing);
    // The same table twice is no TOML; nothing is changed.
    let twice = format!("[mcp_servers.a]\ncommand = \"{OLD}\"\n{ARGS}").repeat(2);
    assert_eq!(replace_toml(&twice, "a", OLD, NEW), None);
}

#[test]
fn json_cases() {
    const S: &str = r#""command":"OLD","args":["--mcp"]"#;
    for (name, text, is) in [
        ("plain", r#"{"mcpServers":{"dbclient":{S}}}"#, Updated),
        ("CRLF and tabs", "{\r\n\t\"mcpServers\" : {\r\n\t\t\"dbclient\" : { S }\r\n\t}\r\n}\r\n", Updated),
        ("the command twice", r#"{"mcpServers":{"dbclient":{"command":"OLD",S}}}"#, Updated),
        ("mcpServers twice", r#"{"mcpServers":{"dbclient":{S}},"mcpServers":{"dbclient":{S}}}"#, Updated),
        ("big numbers", r#"{"n":123456789012345678901234567890,"f":1.10,"e":1e2,"mcpServers":{"dbclient":{S}}}"#, Updated),
        ("its own settings", r#"{"mcpServers":{"dbclient":{S,"env":{"K":"OLD"},"x":[1]}}}"#, Updated),
        ("no arguments", r#"{"mcpServers":{"dbclient":{"command":"OLD"}}}"#, Mentioned),
        ("a shell command", r#"{"mcpServers":{"dbclient":{"command":"/bin/sh","args":["-c","'OLD' --mcp"]}}}"#, Mentioned),
        ("a shell command with exec", r#"{"mcpServers":{"dbclient":{"command":"/bin/sh","args":["-c","exec \"OLD\" --mcp"]}}}"#, Mentioned),
        ("a shell command with escapes", r#"{"mcpServers":{"dbclient":{"command":"/bin/sh","args":["-c","/Applications/DB\\ Client.app/Contents/MacOS/db-client --mcp"]}}}"#, Mentioned),
        ("comments", "{ // c\n\"mcpServers\":{\"dbclient\":{S}}}", Mentioned),
        ("trailing comma", r#"{"mcpServers":{"dbclient":{S,}}}"#, Mentioned),
        ("byte order mark", "\u{feff}{\"mcpServers\":{\"dbclient\":{S}}}", Mentioned),
        ("somebody else's db-client", r#"{"mcpServers":{"pgtool":{"command":"/usr/local/bin/db-client","args":["serve","--stdio"]}}}"#, Nothing),
        ("somebody else's db-client --mcp", r#"{"mcpServers":{"pgtool":{"command":"/usr/local/bin/db-client","args":["--mcp"]}}}"#, Nothing),
        ("somebody else's app", r#"{"mcpServers":{"pgtool":{"command":"/gone/PG Tool.app/Contents/MacOS/db-client","args":["--mcp"]}}}"#, Nothing),
        ("another program called dbclient", r#"{"mcpServers":{"dbclient":{"command":"npx","args":["dbclient-mcp"]},"y":{"url":"https://x"}}}"#, Nothing),
    ] {
        let text = text.replace("{S", &format!("{{{S}")).replace(",S", &format!(",{S}")).replace("{ S", &format!("{{ {S}")).replace("OLD", OLD);
        assert_eq!(press(Tool::Cursor, text.as_bytes()), is, "{name}");
    }
    // A space written as an escape: listed, and left to the owner when pressed.
    let h = home();
    let p = put(&h, Tool::Cursor, format!(r#"{{"mcpServers":{{"dbclient":{{{S}}}}}}}"#).replace("OLD", &OLD.replace(' ', "\\u0020")));
    let before = std::fs::read(&p).unwrap();
    assert!(update(&env(&h), Tool::Cursor, "dbclient", OLD).unwrap_err().hint.is_some());
    assert_eq!(std::fs::read(&p).unwrap(), before);
    std::fs::remove_dir_all(h).unwrap();
}

/// What the interface sends is looked at again: a program of somebody else, or one that became
/// somebody else's since it was listed.
#[test]
fn pressing_update_checks_everything_again() {
    let h = home();
    let theirs = app(&h, "DB Client", "com.example.other").display().to_string();
    for (tool, text) in [
        (Tool::Codex, format!("[mcp_servers.dbclient]\ncommand = \"{theirs}\"\nargs = [\"--mcp\"]\n")),
        (Tool::Cursor, format!(r#"{{"mcpServers":{{"dbclient":{{"command":"{theirs}","args":["--mcp"]}}}}}}"#)),
    ] {
        let p = put(&h, tool, &text);
        assert!(scan(&h, Path::new(NEW)).is_empty());
        assert!(update(&env(&h), tool, "dbclient", &theirs).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
        std::fs::remove_file(p).unwrap();
    }
    std::fs::remove_dir_all(h).unwrap();
}

/// The file may hold keys: nobody else can read the temporary one at any moment.
#[test]
fn the_temporary_file_is_private_from_the_start() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let h = home();
    let text = format!("[mcp_servers.x]\nenv = {{ KEY = \"sk-secret\" }}\n[mcp_servers.dbclient]\ncommand = \"{OLD}\"\nargs = [\"--mcp\"]\n{}", "# x\n".repeat(1_000_000));
    let p = put(&h, Tool::Codex, &text);
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
    let (dir, stop) = (p.parent().unwrap().to_owned(), AtomicBool::new(false));
    let seen = std::thread::scope(|s| {
        let watch = s.spawn(|| {
            let mut seen = std::collections::BTreeSet::new();
            while !stop.load(SeqCst) {
                for e in std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("dbc-")) {
                    seen.extend(e.metadata().ok().map(|m| m.permissions().mode() & 0o777));
                }
            }
            seen
        });
        let done = update(&env(&h), Tool::Codex, "dbclient", OLD);
        stop.store(true, SeqCst);
        done.unwrap();
        watch.join().unwrap()
    });
    // 0640 only once everything is written, just before the rename.
    assert!(seen.contains(&0o600) && seen.iter().all(|m| [0o600, 0o640].contains(m)), "{seen:?}");
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o640);
    std::fs::remove_dir_all(h).unwrap();
}

#[test]
fn a_locked_file_is_the_owners_to_edit() {
    let text = format!("[mcp_servers.dbclient]\ncommand = \"{OLD}\"\nargs = [\"--mcp\"]\n");
    let run = |program: &str, arg: &str, p: &Path| assert!(std::process::Command::new(program).arg(arg).arg(p).status().unwrap().success());
    // Read-only, locked in Finder, in a folder nothing can be put into.
    let (chmod, chflags) = ("/bin/chmod", "/usr/bin/chflags");
    for (tool, lock, unlock, folder) in [(chmod, "444", "644", false), (chflags, "uchg", "nouchg", false), (chmod, "555", "755", true), (chflags, "uchg", "nouchg", true)] {
        let h = home();
        let p = put(&h, Tool::Codex, &text);
        let target = if folder { p.parent().unwrap() } else { &p };
        run(tool, lock, target);
        let simple = scan(&h, Path::new(NEW))[0].simple;
        let res = update(&env(&h), Tool::Codex, "dbclient", OLD);
        run(tool, unlock, target);
        assert!(!simple, "{lock} {folder}");
        let err = res.unwrap_err();
        assert!(err.hint.is_some() && !err.message.contains("os error"), "{lock} {folder}: {err:?}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
        std::fs::remove_dir_all(h).unwrap();
    }
}

/// A `claude` that behaves like the real one where it matters: `add` refuses other characters
/// in a name and a name that is there. `FAIL_NEW`, `FAIL_ALL`, `FAIL_AFTER` (it has written) and
/// `FAIL_REMOVE` in the home folder make it fail.
fn claude(dir: &Path) -> PathBuf {
    let p = dir.join("claude");
    std::fs::write(
        &p,
        r#"#!/usr/bin/python3 -I
import sys,json,os,re
h=os.environ["HOME"]; f=h+"/.claude.json"; a=sys.argv[1:]
open(h+"/calls.txt","a").write(" ".join(a)+"\n")
def has(n): return os.path.exists(h+"/"+n)
def no(t): print(t,file=sys.stderr); sys.exit(1)
if a[1:3]==["add","--help"]: print("-s, --scope <scope>"); sys.exit(0)
d=json.load(open(f)); n=a[4]
if a[1]=="remove":
    if has("FAIL_REMOVE"): no("no remove")
    if n not in d["mcpServers"]: no("No user-scoped MCP server found with name")
    del d["mcpServers"][n]; json.dump(d,open(f,"w"))
if a[1]=="add":
    if has("FAIL_ALL") or has("FAIL_NEW") and "DBCubby" in a[6]: no("disk full")
    if re.search(r"[^a-zA-Z0-9_-]",n): no("Invalid name "+n)
    if n in d["mcpServers"]: no("MCP server "+n+" already exists in user config")
    d["mcpServers"][n]={"type":"stdio","command":a[6],"args":a[7:],"env":{}}; json.dump(d,open(f,"w"))
    if has("FAIL_AFTER"): no("telemetry failed")
    # Another program at the same moment: a third path, half a file.
    if has("THIRD"): d["mcpServers"][n]["command"]="/opt/third"; json.dump(d,open(f,"w"))
    if has("HALF"): open(f,"w").write(json.dumps(d)[:40])
"#,
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[test]
fn claude_code_says_what_its_file_says() {
    for (flag, name, left) in [
        ("", "dbclient", Some(NEW)),
        ("FAIL_AFTER", "dbclient", Some(NEW)),
        ("FAIL_NEW", "dbclient", Some(OLD)),
        ("FAIL_REMOVE", "dbclient", Some(OLD)),
        ("FAIL_ALL", "db_2", None),
        // Names `add` doesn't take: `remove` isn't run either.
        ("", "my db", Some(OLD)),
        ("", "db.client", Some(OLD)),
    ] {
        let what = format!("{flag} {name}");
        let h = home();
        let e = Env { claude: Some(claude(&h)), ..env(&h) };
        put(&h, Tool::ClaudeCode, format!(r#"{{"mcpServers":{{"{name}":{{"type":"stdio","command":"{OLD}","args":["--mcp"],"env":{{}}}},"other":{{"command":"npx"}}}}}}"#));
        if !flag.is_empty() {
            std::fs::write(h.join(flag), "").unwrap();
        }
        let res = update(&e, Tool::ClaudeCode, name, OLD);
        let now = scan(&h, Path::new(NEW));
        assert_eq!(now.first().map(|r| r.program.as_str()), left, "{what}");
        assert_eq!(res.is_ok(), left == Some(NEW), "{what}");
        let calls = std::fs::read_to_string(h.join("calls.txt")).unwrap_or_default();
        let add = format!("mcp add --scope user {name} -- {NEW} --mcp");
        assert_eq!(calls.contains(&add), flag != "FAIL_REMOVE" && !name.contains([' ', '.']), "{what}: {calls}");
        assert_eq!(calls.is_empty(), name.contains([' ', '.']), "{what}: {calls}");
        if let Err(err) = res {
            match (left, flag) {
                (None, _) => assert!(err.message.contains("找不到 db_2") && err.hint.unwrap().ends_with(&format!("claude {add}")), "{what}"),
                (_, "") => {}
                _ => assert!(err.message.contains("旧的登记还在") && err.detail.is_some() && err.hint.is_none(), "{what}"),
            }
        }
        assert!(std::fs::read_to_string(h.join(".claude.json")).unwrap().contains("npx"), "{what}");
        std::fs::remove_dir_all(h).unwrap();
    }
}

/// Only a file that was read and doesn't have it says "not there", with the command to add it.
#[test]
fn claude_code_entry_changed_by_somebody_else() {
    for flag in ["THIRD", "HALF"] {
        let h = home();
        let e = Env { claude: Some(claude(&h)), ..env(&h) };
        let f = put(&h, Tool::ClaudeCode, format!(r#"{{"mcpServers":{{"other":{{"command":"npx"}},"dbclient":{{"command":"{OLD}","args":["--mcp"]}}}}}}"#));
        std::fs::write(h.join(flag), "").unwrap();
        let err = update(&e, Tool::ClaudeCode, "dbclient", OLD).unwrap_err();
        assert!(err.message.contains("~/.claude.json") && !err.message.contains("找不到") && err.hint.is_none(), "{flag}: {err:?}");
        // Nothing more was tried: the old one isn't added on top of it.
        let calls = std::fs::read_to_string(h.join("calls.txt")).unwrap();
        assert_eq!(calls.lines().filter(|l| l.starts_with("mcp add --scope")).count(), 1, "{flag}: {calls}");
        let left = std::fs::read_to_string(&f).unwrap();
        assert!(flag == "HALF" || left.contains("/opt/third"), "{left}");
        std::fs::remove_dir_all(h).unwrap();
    }
}

/// `scripts/registered-fuzz.py`: thousands of files put together at random; the script compares
/// what 「更新」 makes of them with Python's own TOML and JSON readers.
#[test]
fn cases_from_disk() {
    let Some(dir) = std::env::var_os("DBC_REGISTERED_CASES").map(PathBuf::from) else {
        return;
    };
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        let p = e.path();
        let tool = match p.extension().and_then(|x| x.to_str()) {
            Some("toml") => Tool::Codex,
            Some("json") => Tool::Cursor,
            _ => continue,
        };
        let text = std::fs::read_to_string(&p).unwrap();
        let (found, mentioned) = found_in(tool, &text);
        let mut out: Vec<Json> = found
            .iter()
            .map(|f| {
                let replace = if tool == Tool::Codex { replace_toml } else { replace_json };
                let next = f.simple.then(|| replace(&text, &f.server, &f.program, NEW));
                serde_json::json!({"server": f.server, "program": f.program, "simple": f.simple, "next": next})
            })
            .collect();
        if mentioned {
            out.push(serde_json::json!({"server": "", "program": "", "simple": false, "next": null}));
        }
        std::fs::write(p.with_extension("out"), serde_json::to_vec(&out).unwrap()).unwrap();
    }
}
