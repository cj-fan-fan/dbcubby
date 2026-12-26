//! Statements nested thousands of levels deep, or with a prefix repeated thousands of times
//! (`((((…`, `WITH a AS (WITH a AS (…`, `SET STATEMENT a=1 FOR SET STATEMENT a=1 FOR …`, up to
//! nearly a megabyte), read by every reader of SQL text on the Rust side: what a statement
//! changes (backup), the transaction checks, statement splitting and the first keyword, the AI
//! tools' and Q&A read-only checks, the sensitive-column check, the dry run, EXPLAIN. None may
//! run out of stack on a thread with 2 MB of it (the size of the threads that run them in the
//! app) or take long. A reader that overflows its stack ends the whole process, so each text is
//! read in a child process of this test binary, and the reader it was in is told by name.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::process::Command;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use db_client_lib::agent::guard::sql::{self as guard, Backslash, Dialect};
use db_client_lib::agent::sensitive::{self, TextRules};
use db_client_lib::backup::scope;
use db_client_lib::drivers::{self, DbKind};
use db_client_lib::transaction;
use db_client_lib::transfer::splitter;

/// Prefixes, each with what closes one of them (`""`: nothing to close).
const PREFIXES: &[(&str, &str)] = &[
    ("(", ")"),
    ("SELECT (", ")"),
    ("WITH a AS (", ") SELECT 1"),
    ("COPY (", ") TO STDOUT"),
    ("CREATE TABLE a AS ", ""),
    ("EXPLAIN ", ""),
    ("EXPLAIN ANALYZE ", ""),
    ("SET STATEMENT a=1 FOR ", ""),
    ("ANALYZE ", ""),
    ("BEGIN ", ""),
    ("DECLARE ", ""),
    ("BEGIN NOT ATOMIC ", ""),
    ("CASE WHEN ", " THEN 1 END"),
    ("NOT ", ""),
    ("/*! ", " */"),
    ("/*M! ", " */"),
    ("-- \n", ""),
];

/// What the prefixes wrap.
const CORE: &str = "DELETE FROM t WHERE 1 = 1";

/// A text a little under a megabyte (longer ones aren't read at all).
const NEARLY_1MB: usize = 1_000_000;

/// The repetitions: 2,000, 20,000, and as many as fit in nearly a megabyte.
fn counts(prefix: &str, close: &str) -> Vec<usize> {
    vec![2_000, 20_000, (NEARLY_1MB - CORE.len()) / (prefix.len() + close.len())]
}

/// Prefixes that also make sense inside a condition: `DELETE FROM t WHERE <prefixes> 1 = 1`.
const IN_WHERE: &[usize] = &[0, 1, 12, 13];

/// The text of a case: `n` prefixes around the core, closed (`closed`) or not; `in_where`: the
/// prefixes start the condition of a DELETE instead of the statement.
fn text(p: usize, n: usize, closed: bool, in_where: bool) -> String {
    let (prefix, close) = PREFIXES[p];
    let mut s = if in_where { "DELETE FROM t WHERE ".to_owned() } else { String::new() };
    s.push_str(&prefix.repeat(n));
    s.push_str(if in_where { "1 = 1" } else { CORE });
    if closed {
        s.push_str(&close.repeat(n));
    }
    s
}

/// A reader of SQL text, by name.
type Reader = (&'static str, fn(&str));

/// Every reader, by name, on `sql`.
fn readers() -> Vec<Reader> {
    fn rules() -> TextRules {
        TextRules { names: HashSet::from(["secret".to_owned()]), tables: HashSet::from(["t".to_owned()]), unseen: HashMap::new() }
    }
    fn statements_of(sql: &str, d: Dialect, each: impl Fn(&[guard::Token])) {
        if let Ok(toks) = guard::lex(sql, d, Backslash::Escapes) {
            for st in guard::statements(&toks) {
                each(st);
            }
        }
    }
    fn checks(sql: &str, d: Dialect) {
        let _ = guard::check_read(d, sql);
        let _ = guard::check_agent_read(d, sql);
        let _ = guard::check_write(d, sql);
    }
    fn per_statement(sql: &str, d: Dialect) {
        statements_of(sql, d, |st| {
            let _ = guard::first_keyword(st);
            let _ = guard::called_functions(st);
            let _ = guard::secret_relation(d, st);
            let _ = guard::internal_relation(st);
            let _ = guard::mysql_system_schema(st);
            let _ = guard::mariadb_refused_call(st);
            let _ = guard::mysql_sequence_syntax(st);
        });
    }
    fn sensitive_all(sql: &str, d: Dialect) {
        let rules = rules();
        statements_of(sql, d, |st| {
            let aliases = sensitive::table_aliases(st, &rules);
            let _ = sensitive::mentions(st, &rules, &aliases);
            let _ = sensitive::references(st, &rules);
            let _ = sensitive::describes_structure(st);
            let _ = sensitive::check_positions(st, &rules);
            let _ = sensitive::select_items(st);
        });
    }
    fn dry_run(sql: &str, d: Dialect) {
        if let Ok(c) = guard::check_write(d, sql) {
            let _ = guard::dry_run_ok(d, &c);
        }
        statements_of(sql, d, |st| {
            let _ = guard::dry_run_call(st, true, (11, 8, 2));
            let _ = guard::dry_run_call(st, false, (8, 4, 3));
            let _ = guard::dry_run_sequence(d, st);
            let _ = guard::dry_run_refused_function(d, st);
        });
    }
    fn tx_all(sql: &str, kind: DbKind) {
        let _ = transaction::is_transaction_control(kind, sql);
        let _ = transaction::opens_transaction(kind, sql);
        let _ = transaction::wraps_in_transaction(kind, sql);
        let _ = transaction::single_transaction_body(kind, sql);
        let _ = transaction::commits_midway(kind, sql);
        let _ = transaction::changes_rows_only(kind, sql);
        let _ = transaction::statement_count(kind, sql);
        let _ = transaction::keeps_session_state(kind, sql);
    }
    fn explain_all(sql: &str, kind: DbKind) {
        use db_client_lib::explain::{predicate, statement};
        let _ = statement::trim(sql);
        let _ = statement::is_write(sql);
        let _ = statement::count_every_reading(kind, sql);
        let _ = statement::check(kind, sql);
        let _ = predicate::where_clause(sql, kind == DbKind::Postgres);
        let _ = predicate::aliases(sql, kind == DbKind::Postgres);
    }
    vec![
        ("backup scope, PostgreSQL", |s| drop(scope::read(DbKind::Postgres, s).scope(None, false))),
        ("backup scope, MySQL 8.4", |s| {
            let t = scope::read(DbKind::Mysql, s);
            let _ = t.to_confirm(Some("MySQL 8.4.3"));
            drop(t.scope(Some("MySQL 8.4.3"), false));
        }),
        ("backup scope, MariaDB", |s| {
            let t = scope::read(DbKind::Mysql, s);
            let _ = t.to_confirm(Some("MariaDB 11.8.2"));
            drop(t.scope(Some("MariaDB 11.8.2"), false));
        }),
        ("backup scope, version unknown", |s| drop(scope::analyze(DbKind::Mysql, s))),
        ("backup scope, SQLite", |s| drop(scope::analyze(DbKind::Sqlite, s))),
        ("transaction checks, PostgreSQL", |s| tx_all(s, DbKind::Postgres)),
        ("transaction checks, MySQL", |s| tx_all(s, DbKind::Mysql)),
        ("transaction checks, SQLite", |s| tx_all(s, DbKind::Sqlite)),
        ("splitter", |s| {
            for d in [splitter::Dialect::Postgres, splitter::Dialect::Mysql, splitter::Dialect::Sqlite, splitter::Dialect::Generic] {
                drop(splitter::split(s, d));
            }
        }),
        ("first keyword, statement body", |s| {
            let _ = drivers::leading_keyword(s);
            let _ = drivers::statement_body(s);
        }),
        ("AI tools' read and write checks, PostgreSQL", |s| checks(s, Dialect::Postgres)),
        ("AI tools' read and write checks, MySQL", |s| checks(s, Dialect::Mysql)),
        ("AI tools' read and write checks, SQLite", |s| checks(s, Dialect::Sqlite)),
        ("AI tools' MariaDB and MySQL readings", |s| {
            let _ = guard::check_mariadb_read(s);
            let _ = guard::mysql_same_every_reading(s);
            let _ = guard::mysql_names(s);
        }),
        ("AI tools' statement checks", |s| {
            for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
                per_statement(s, d);
            }
        }),
        ("sensitive columns", |s| {
            for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
                sensitive_all(s, d);
            }
        }),
        ("dry run", |s| {
            for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
                dry_run(s, d);
            }
        }),
        ("Q&A read-only check", |s| {
            for k in [DbKind::Postgres, DbKind::Mysql, DbKind::Sqlite] {
                let _ = db_client_lib::agent::qaread::check_text(k, s);
            }
        }),
        ("EXPLAIN", |s| {
            for k in [DbKind::Postgres, DbKind::Mysql, DbKind::Sqlite] {
                explain_all(s, k);
            }
        }),
        ("export check, statement comments", |s| {
            for k in [DbKind::Postgres, DbKind::Mysql, DbKind::Sqlite] {
                let _ = db_client_lib::transfer::export::check_rerunnable(k, s);
            }
            let _ = db_client_lib::sql_comment::statement(s);
            let _ = db_client_lib::sql_comment::definition(s, splitter::Dialect::Mysql);
        }),
    ]
}

/// One case, in the child: `DEEP_CASE` is `prefix:count:closed:in_where`; `DEEP_SKIP` the
/// readers that already overflowed or took too long on it. Prints `START name` and
/// `DONE name <ms>` for each reader.
#[test]
fn child_case() {
    let Ok(case) = std::env::var("DEEP_CASE") else { return };
    let parts: Vec<usize> = case.split(':').map(|p| p.parse().unwrap()).collect();
    let sql = text(parts[0], parts[1], parts[2] == 1, parts[3] == 1);
    let skip: Vec<String> = std::env::var("DEEP_SKIP").unwrap_or_default().split('|').filter(|s| !s.is_empty()).map(str::to_owned).collect();
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            let mut out = std::io::stdout();
            for (name, read) in readers() {
                if skip.iter().any(|s| s == name) {
                    continue;
                }
                writeln!(out, "START {name}").unwrap();
                out.flush().unwrap();
                let t0 = Instant::now();
                read(&sql);
                writeln!(out, "DONE {name} {}", t0.elapsed().as_millis()).unwrap();
                out.flush().unwrap();
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

/// How long a reader may take on one text: about a second in an optimized build, more in a
/// test build (no optimizations).
fn limit() -> Duration {
    if cfg!(debug_assertions) { Duration::from_secs(15) } else { Duration::from_secs(2) }
}

/// How long one reader may read one text, from when the child says it started it, before it
/// counts as stuck: four times [`limit`] in a test build. Timed for each reader by itself: a child
/// reads with every reader in turn, and on a slow machine their times added up went past it with
/// none of them slow.
const STUCK: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Found {
    /// (case, reader)
    overflowed: Vec<(String, String)>,
    /// (case, reader): still reading after [`STUCK`].
    stuck: Vec<(String, String)>,
    /// (case, reader, ms)
    slow: Vec<(String, String, u128)>,
    /// The longest time of each reader, with its case.
    longest: HashMap<String, (u128, String)>,
}

fn run_case(p: usize, n: usize, closed: bool, in_where: bool, found: &std::sync::Mutex<Found>) {
    let case = format!("{p}:{n}:{}:{}", closed as u8, in_where as u8);
    let label = format!("{}{:?} x {n}{}", if in_where { "WHERE " } else { "" }, PREFIXES[p].0, if closed { ", closed" } else { "" });
    let mut skip: Vec<String> = Vec::new();
    loop {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_case", "--nocapture", "--test-threads", "1"])
            .env("DEEP_CASE", &case)
            .env("DEEP_SKIP", skip.join("|"))
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // The child's lines as they come: the clock starts again at each reader.
        let (tx, rx) = std::sync::mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        // Only passes lines on: no text in either language is made there.
        #[allow(clippy::disallowed_methods)]
        let reading = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let mut lines = Vec::new();
        let mut since = Instant::now();
        let mut stuck = false;
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(line) => {
                    if line.contains("START ") || line.contains("DONE ") {
                        since = Instant::now();
                    }
                    lines.push(line);
                }
                Err(RecvTimeoutError::Timeout) if since.elapsed() > STUCK => {
                    stuck = true;
                    let _ = child.kill();
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let out = child.wait_with_output().unwrap();
        reading.join().unwrap();
        lines.extend(rx.try_iter());
        let mut started: Option<String> = None;
        let mut f = found.lock().unwrap_or_else(|e| e.into_inner());
        // (The test harness writes `test child_case ... ` before the first line.)
        for line in &lines {
            if let Some(name) = line.split_once("START ").map(|(_, n)| n) {
                started = Some(name.to_owned());
            } else if let Some(rest) = line.split_once("DONE ").map(|(_, r)| r) {
                let (name, ms) = rest.rsplit_once(' ').unwrap();
                let ms: u128 = ms.parse().unwrap();
                started = None;
                let e = f.longest.entry(name.to_owned()).or_insert((0, String::new()));
                if ms > e.0 {
                    *e = (ms, label.clone());
                }
                if ms > limit().as_millis() {
                    f.slow.push((label.clone(), name.to_owned(), ms));
                }
            }
        }
        if out.status.success() && !stuck {
            return;
        }
        match started {
            Some(name) => {
                if stuck {
                    f.stuck.push((label.clone(), name.clone()));
                } else {
                    f.overflowed.push((label.clone(), name.clone()));
                }
                skip.push(name);
            }
            None => {
                drop(f);
                panic!("{label}: the child failed outside a reader: {}", String::from_utf8_lossy(&out.stderr));
            }
        }
    }
}

/// Whether a case is one of the nearly-a-megabyte texts made of `(` (open, closed, in a WHERE):
/// up to a million symbols, and a child reading one with every reader in turn grows to about
/// 3 GB (most of it memory a reader has already freed and the allocator hasn't given back to the
/// system yet). Three of them side by side would take more than the 7 GB of a GitHub-hosted
/// runner, so the first worker reads these one after another before it takes cases like the
/// others; every other case still runs side by side with the rest.
fn one_at_a_time(p: usize, n: usize) -> bool {
    let (prefix, close) = PREFIXES[p];
    prefix.len() == 1 && counts(prefix, close).iter().max() == Some(&n)
}

#[test]
fn deeply_nested_statements_are_read_without_overflow_or_delay() {
    let mut cases: Vec<(usize, usize, bool, bool)> = Vec::new();
    for (p, (prefix, close)) in PREFIXES.iter().enumerate() {
        for n in counts(prefix, close) {
            cases.push((p, n, false, false));
            if !close.is_empty() {
                cases.push((p, n, true, false));
            }
            if IN_WHERE.contains(&p) {
                cases.push((p, n, !close.is_empty(), true));
            }
        }
    }
    let (alone, together): (Vec<_>, Vec<_>) = cases.into_iter().partition(|&(p, n, _, _)| one_at_a_time(p, n));
    let found = std::sync::Mutex::new(Found::default());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(6);
    std::thread::scope(|sc| {
        for w in 0..workers {
            let first: &[_] = if w == 0 { &alone } else { &[] };
            let (together, found, next) = (&together, &found, &next);
            sc.spawn(move || {
                for &(p, n, closed, in_where) in first {
                    run_case(p, n, closed, in_where, found);
                }
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&(p, n, closed, in_where)) = together.get(i) else { break };
                    run_case(p, n, closed, in_where, found);
                }
            });
        }
    });
    let f = found.into_inner().unwrap();
    let mut longest: Vec<_> = f.longest.iter().collect();
    longest.sort_by_key(|(_, (ms, _))| std::cmp::Reverse(*ms));
    for (name, (ms, case)) in &longest {
        println!("LONGEST {ms:>6} ms  {name}  ({case})");
    }
    for (case, name) in &f.overflowed {
        println!("OVERFLOW {name}  ({case})");
    }
    for (case, name) in &f.stuck {
        println!("STUCK {name}  ({case})");
    }
    for (case, name, ms) in &f.slow {
        println!("SLOW {ms} ms {name}  ({case})");
    }
    assert!(
        f.overflowed.is_empty() && f.stuck.is_empty() && f.slow.is_empty(),
        "{} overflowed, {} stuck, {} slow (see above)",
        f.overflowed.len(),
        f.stuck.len(),
        f.slow.len()
    );
}
