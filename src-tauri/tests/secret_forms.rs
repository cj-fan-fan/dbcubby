//! 1.17.0: what may hold a password is kept as it is or not at all (`store::secret`), never
//! hidden in part. Every form of `secret_cases`
//! through what keeps text: drafts (open_tabs.json), the query history (history.sqlite), the
//! report's raw error, the agent's activity log, backup records, the Q&A history; and the bytes
//! each leaves on disk hold no piece of the password. Ordinary statements and the servers' own
//! error messages are kept as written. What is sent to an AI: tests/ai.rs. Made-up passwords
//! ("Hq7zXv", "Xv91"…), folders of our own under the temp dir.

mod secret_cases;

use db_client_lib::agent::log::{ActivityLog, ActivityQuery, NewActivity, Outcome};
use db_client_lib::commands::qa::{history_put_in, Qa};
use db_client_lib::drivers::DbKind;
use db_client_lib::qa::store::HistoryEntry;
use db_client_lib::report::{raw_for, PageError, Places, WITHHELD};
use db_client_lib::store::history::{History, HistoryQuery, NewEntry};
use db_client_lib::store::open_tabs::{holds_secret, OpenTabs, Put};
use db_client_lib::store::secret::{self, NOT_KEPT};
use db_client_lib::store::settings::Settings;
use secret_cases::{cases, ordinary, server_errors, M, P, R};
use std::path::{Path, PathBuf};

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("v117_{name}_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Every file under `dir`, read as bytes.
fn bytes_under(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                todo.push(p);
            } else {
                out.push((p.display().to_string(), std::fs::read(&p).unwrap_or_default()));
            }
        }
    }
    out
}

/// The shortest piece searched for in a database file's own bytes. Those bytes are numbers too
/// (row ids, times, page headers), and 3 bytes turn up in them by chance: a time in milliseconds
/// ending in `zX` followed by a text starting with `v` reads as the piece `zXv`.
const IN_DATABASE_BYTES: usize = 4;

const SQLITE: &[u8] = b"SQLite format 3\0";

/// A SQLite file, or one that goes with it (write-ahead log, its index, rollback journal).
fn is_database(file: &str, b: &[u8]) -> bool {
    b.starts_with(SQLITE) || ["-wal", "-shm", "-journal"].iter().any(|end| file.ends_with(end))
}

/// Every text and blob value in a SQLite file's tables, as SQLite reads them (the write-ahead
/// log included). What is no longer in a table (free pages) is left to the search of the bytes.
fn values_in(file: &str) -> Vec<Vec<u8>> {
    use rusqlite::types::ValueRef;
    let db = rusqlite::Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap_or_else(|e| panic!("{file}: {e}"));
    let mut names = db.prepare("SELECT name FROM sqlite_master WHERE type = 'table'").unwrap();
    let tables: Vec<String> = names.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    let mut out = Vec::new();
    for t in tables {
        let mut q = db.prepare(&format!("SELECT * FROM \"{}\"", t.replace('"', "\"\""))).unwrap_or_else(|e| panic!("{file} {t}: {e}"));
        let n = q.column_count();
        let mut rows = q.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for i in 0..n {
                match row.get_ref(i).unwrap() {
                    ValueRef::Text(b) | ValueRef::Blob(b) => out.push(b.to_vec()),
                    _ => {}
                }
            }
        }
    }
    out
}

/// The pieces of the passwords found in the files under `dir` ("file: piece"): in the values a
/// SQLite file holds and in every other file's bytes, every piece; in a database file's bytes,
/// the pieces of [`IN_DATABASE_BYTES`] or more.
fn left_on_disk(dir: &Path, pieces: &[&str]) -> Vec<String> {
    let has = |b: &[u8], p: &str| b.windows(p.len()).any(|w| w == p.as_bytes());
    let mut found = Vec::new();
    for (file, b) in bytes_under(dir) {
        let database = is_database(&file, &b);
        let values = if b.starts_with(SQLITE) { values_in(&file) } else { Vec::new() };
        for p in pieces {
            let in_bytes = (!database || p.len() >= IN_DATABASE_BYTES) && has(&b, p);
            if in_bytes || values.iter().any(|v| has(v, p)) {
                found.push(format!("{file}: {p}"));
            }
        }
    }
    found
}

fn all_pieces() -> Vec<&'static str> {
    let mut v: Vec<&str> = cases().iter().flat_map(|c| c.3.iter().copied()).collect();
    v.sort_unstable();
    v.dedup();
    // Two bytes turn up by chance even in text (and in a database file's bytes, three: see
    // `IN_DATABASE_BYTES`).
    assert!(v.iter().all(|p| p.len() >= 3), "pieces too short to search for: {v:?}");
    v
}

/// What a server answering `stmt` might say: its echo of the statement.
fn echo(kind: DbKind, stmt: &str) -> String {
    let first = stmt.lines().next().unwrap_or("");
    match kind {
        DbKind::Redis => format!("ERR unknown command '{}', with args beginning with: {first}", first.split(' ').next().unwrap_or("")),
        DbKind::Postgres => format!("syntax error at or near \"{first}\""),
        _ => format!("You have an error in your SQL syntax; check the manual for the right syntax to use near '{first}' at line 1"),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

fn entry(kind: DbKind, statement: &str, error: Option<String>, i: usize) -> NewEntry {
    NewEntry {
        conn_id: "c1".into(),
        conn_name: "v117".into(),
        kind,
        database: None,
        statement: statement.into(),
        // Recent: the history drops entries older than 90 days every 200 inserts.
        executed_at: now_ms() + i as i64,
        elapsed_ms: 1.0,
        rows: None,
        has_more: false,
        affected: None,
        error,
    }
}

fn page_error(message: &str, sent: &str) -> PageError {
    PageError {
        at_ms: 0,
        command: "query_run".into(),
        kind: "query".into(),
        code: Some("1064".into()),
        message: Some(message.into()),
        place: None,
        sent: vec![sent.into()],
        unchecked: false,
    }
}

fn places() -> Places {
    Places { home: "/Users/someone".into(), local_app_data: None, user: Some("someone".into()), windows: false }
}

fn activity(kind: DbKind, statement: &str, message: Option<String>) -> NewActivity {
    NewActivity {
        client: "v117".into(),
        conn_id: Some("c1".into()),
        conn_name: Some("v117".into()),
        kind: Some(kind),
        database: None,
        tool: "dbc_query".into(),
        statement: Some(statement.into()),
        outcome: if message.is_some() { Outcome::Error } else { Outcome::Ok },
        rows: None,
        elapsed_ms: 1.0,
        decision: None,
        final_statement: None,
        message,
        made: Vec::new(),
        backup_id: None,
    }
}

/// Every form is taken for a password, by its own kind's rules and by every kind's (an AI's
/// question, a connection whose kind is gone).
#[test]
fn every_form_holds_a_password() {
    let missed: Vec<_> = cases()
        .into_iter()
        .filter(|(_, kind, text, _, _)| !secret::has_secret(*kind, text) || !secret::has_secret_any(text) || !holds_secret(*kind, text))
        .map(|c| c.0)
        .collect();
    assert!(missed.is_empty(), "not taken for a password: {missed:?}");
}

/// Drafts: open_tabs.json in a data folder of our own, through `OpenTabs::put` as the app does.
#[test]
fn drafts_keep_no_password() {
    let dir = folder("forms_tabs");
    let tabs = OpenTabs::new(&dir);
    let _ = tabs.load();
    let kind_name = |k: DbKind| serde_json::to_value(k).unwrap();
    let mut list: Vec<_> = cases().iter().map(|(_, k, t, _, _)| serde_json::json!({ "kind": "query", "connId": "c1", "dbKind": kind_name(*k), "text": t })).collect();
    list.extend(ordinary().iter().map(|(_, k, t)| serde_json::json!({ "kind": "query", "connId": "c1", "dbKind": kind_name(*k), "text": t })));
    // A put keeps at most `MAX_TABS` tabs: in turns, the ordinary ones in the last.
    let turn = db_client_lib::store::open_tabs::MAX_TABS;
    let mut texts: Vec<String> = Vec::new();
    for (n, part) in list.chunks(turn).enumerate() {
        tabs.put(Put { active: Some(0), tabs: part.to_vec(), now: false });
        tabs.write_now(true);
        assert_eq!(left_on_disk(&dir, &all_pieces()), Vec::<String>::new(), "turn {n}");
        let file = std::fs::read_to_string(dir.join("open_tabs.json")).unwrap();
        let disk: serde_json::Value = serde_json::from_str(&file).unwrap();
        texts.extend(disk["tabs"].as_array().unwrap().iter().filter_map(|t| t["text"].as_str().map(str::to_owned)));
    }
    // The ordinary drafts are there as typed.
    for (name, _, text) in ordinary() {
        assert!(texts.iter().any(|t| t == text), "{name}: an ordinary draft wasn't kept");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The query history: the statement, and the server's error repeating it, not kept; nothing on
/// disk (the database, its WAL). Ordinary statements and their errors kept as written.
#[test]
fn the_history_keeps_no_password() {
    let dir = folder("forms_history");
    {
        let h = History::open(&dir, Settings::load(&dir)).unwrap();
        for (i, (_, kind, text, _, _)) in cases().into_iter().enumerate() {
            h.insert_full(entry(kind, text, Some(echo(kind, text)), i), None, None).unwrap();
        }
        let n = cases().len();
        for (i, (_, kind, text)) in ordinary().into_iter().enumerate() {
            h.insert_full(entry(kind, text, None, n + i), None, None).unwrap();
        }
        let all = h.list(&HistoryQuery { limit: Some(10_000), ..Default::default() }).unwrap();
        for (name, _, text, _, _) in cases() {
            assert!(!all.iter().any(|e| e.statement == text), "{name}: kept in the history");
        }
        let not_kept = all.iter().filter(|e| e.statement == NOT_KEPT).count();
        assert_eq!(not_kept, cases().len() + 1, "every form, and the ordinary entry that is NOT_KEPT itself");
        for e in all.iter().filter(|e| e.statement == NOT_KEPT) {
            assert!(e.error.is_none() || e.error.as_deref() == Some(NOT_KEPT), "{:?}", e.error);
        }
        for (name, _, text) in ordinary() {
            assert!(all.iter().any(|e| e.statement == text), "{name}: an ordinary statement wasn't kept");
        }
    }
    assert_eq!(left_on_disk(&dir, &all_pieces()), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 报告问题: the raw error isn't attached when what was sent holds a password.
#[test]
fn the_report_attaches_no_password() {
    for (name, kind, text, pieces, _) in cases() {
        let got = raw_for(&page_error(&echo(kind, text), text), &places()).unwrap();
        assert_eq!(got, WITHHELD, "{name}");
        assert!(pieces.iter().all(|p| !got.contains(p)), "{name}");
    }
}

/// The agent's activity log, backup records, the Q&A history.
#[test]
fn the_records_keep_no_password() {
    let dir = folder("forms_records");
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let log = ActivityLog::open(&agent_dir).unwrap();
    let qa = Qa::new(&dir.join("qa"));
    for (i, (name, kind, text, _, _)) in cases().into_iter().enumerate() {
        log.insert(activity(kind, text, Some(echo(kind, text)))).unwrap();
        assert_eq!(db_client_lib::commands::backup::shorten(kind, text), NOT_KEPT, "{name}: backup record");
        let e = HistoryEntry { id: format!("e{i}"), at: 1, question: format!("why does this fail: {text}"), sql: text.into(), ..Default::default() };
        history_put_in(&qa, kind, "c1", e).unwrap();
    }
    for (_, kind, text) in ordinary() {
        log.insert(activity(kind, text, None)).unwrap();
    }
    let got = log.list(&ActivityQuery { limit: Some(10_000), ..Default::default() }).unwrap();
    for (name, _, text, _, _) in cases() {
        assert!(!got.iter().any(|a| a.statement.as_deref() == Some(text)), "{name}: kept in the agent log");
    }
    for a in got.iter().filter(|a| a.statement.as_deref() == Some(NOT_KEPT)) {
        assert!(a.message.is_none() || a.message.as_deref() == Some(NOT_KEPT), "{:?}", a.message);
    }
    for (name, _, text) in ordinary() {
        assert!(got.iter().any(|a| a.statement.as_deref() == Some(text)), "{name}: an ordinary statement wasn't kept");
    }
    let h = qa.store.history("c1").unwrap();
    assert_eq!(h.entries.len(), cases().len());
    assert!(h.entries.iter().all(|e| e.sql == NOT_KEPT && e.question == NOT_KEPT));
    drop(log);
    assert_eq!(left_on_disk(&dir, &all_pieces()), Vec::<String>::new());
    // Ordinary statements are kept in backup records as they are.
    for (name, kind, text) in ordinary() {
        let s = db_client_lib::commands::backup::shorten(kind, text);
        assert!(s == text.lines().map(str::trim).collect::<Vec<_>>().join(" ") || s == text || s.starts_with(text.lines().next().unwrap()), "{name}: {s}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The servers' own messages (24 common ones) keep their words wherever they
/// are kept: the password rules don't read them, nothing is cut from them.
#[test]
fn server_errors_are_kept_readable() {
    let dir = folder("forms_errors");
    {
        let h = History::open(&dir, Settings::load(&dir)).unwrap();
        let log = ActivityLog::open(&dir).unwrap();
        for (i, msg) in server_errors().into_iter().enumerate() {
            assert_eq!(secret::server_error(msg), msg, "server_error changed it");
            let stmt = "SELECT token, password_hash FROM users WHERE id = 1";
            h.insert_full(entry(P, stmt, Some(msg.into()), i), None, None).unwrap();
            log.insert(activity(P, stmt, Some(msg.into()))).unwrap();
            assert_eq!(raw_for(&page_error(msg, stmt), &places()).as_deref(), Some(msg), "report");
        }
        let kept = h.list(&HistoryQuery { limit: Some(100), ..Default::default() }).unwrap();
        let logged = log.list(&ActivityQuery { limit: Some(100), ..Default::default() }).unwrap();
        for msg in server_errors() {
            assert!(kept.iter().any(|e| e.error.as_deref() == Some(msg)), "history: {msg}");
            assert!(logged.iter().any(|a| a.message.as_deref() == Some(msg)), "agent log: {msg}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A keyword mistyped (IDENTIFED, PASWORD, AUHT) or a statement the rules can't read: what the
/// server repeats of it is cut from its error; with the statement, nothing of the password is
/// kept. 完
#[test]
fn mistyped_keywords_leave_no_password_in_errors() {
    let tries = [
        (M, "ALTER USER u IDENTIFEID BY 'Hq7zXv'", "You have an error in your SQL syntax; check the manual that corresponds to your MySQL server version for the right syntax to use near 'IDENTIFEID BY 'Hq7zXv'' at line 1"),
        (M, "CREATE USER u IDNETIFIED BY 'Hq7zXv'", "You have an error in your SQL syntax; check the manual that corresponds to your MySQL server version for the right syntax to use near 'IDNETIFIED BY 'Hq7zXv'' at line 1"),
        (P, "ALTER ROLE app PASSWROD 'Hq7zXv'", "syntax error at or near \"PASSWROD\"\nLINE 1: ALTER ROLE app PASSWROD 'Hq7zXv'\n                       ^"),
        (P, "ALTER ROLE app WITH PASSSWORD 'Hq7zXv'", "syntax error at or near \"'Hq7zXv'\""),
        (R, "AUTHH Hq7zXv", "ERR unknown command 'AUTHH', with args beginning with: 'Hq7zXv' "),
        (R, "AUTHH default Hq7zXv", "ERR unknown command 'AUTHH', with args beginning with: 'default' 'Hq7zXv' "),
    ];
    // Mistyped further (two letters): the statement isn't read as holding a password (a known
    // limit), but what the server repeats of it is still cut from the error.
    let further = [
        (M, "ALTER USER u IDNETIFEID BY 'Hq7zXv'", "You have an error in your SQL syntax; check the manual that corresponds to your MySQL server version for the right syntax to use near 'IDNETIFEID BY 'Hq7zXv'' at line 1"),
        (P, "ALTER ROLE app PSASWROD 'Hq7zXv'", "syntax error at or near \"PSASWROD\"\nLINE 1: ALTER ROLE app PSASWROD 'Hq7zXv'\n                       ^"),
        (R, "AHTU default Hq7zXv", "ERR unknown command 'AHTU', with args beginning with: 'default' 'Hq7zXv' "),
    ];
    for (_, stmt, msg) in further {
        assert!(!secret::server_error(msg).contains("Hq7zXv"), "{stmt}");
        let r = raw_for(&page_error(msg, "SELECT 1"), &places()).unwrap();
        assert!(!r.contains("Hq7zXv"), "{r}");
    }
    let dir = folder("forms_typos");
    {
        let h = History::open(&dir, Settings::load(&dir)).unwrap();
        let log = ActivityLog::open(&dir).unwrap();
        for (i, (kind, stmt, msg)) in tries.into_iter().enumerate() {
            let cut = secret::server_error(msg);
            assert!(!cut.contains("Hq7zXv"), "{cut}");
            h.insert_full(entry(kind, stmt, Some(msg.into()), i), None, None).unwrap();
            log.insert(activity(kind, stmt, Some(msg.into()))).unwrap();
            let r = raw_for(&page_error(msg, stmt), &places()).unwrap();
            assert!(!r.contains("Hq7zXv"), "{r}");
        }
        assert!(h.list(&HistoryQuery { limit: Some(100), ..Default::default() }).unwrap().iter().all(|e| e.statement == NOT_KEPT));
    }
    assert_eq!(left_on_disk(&dir, &["Hq7zXv"]), Vec::<String>::new(), "only the statement may hold it, and it isn't kept");
    std::fs::remove_dir_all(&dir).unwrap();
}
