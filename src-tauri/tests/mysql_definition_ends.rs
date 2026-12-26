//! MySQL / MariaDB: where a procedure, function or trigger with a `BEGIN … END` body ends is
//! what the server says. Before such a text is taken for a definition (no backup, no
//! question), it is prepared, never run, on the session that runs it: the server prepares one
//! statement only, and refuses with a syntax error when another follows. Not confirmed, or
//! with other definitions in the same text, it is read as 1.18.0 read it, statement by
//! statement, and asks. Views and bodies of one statement aren't sent to the server: they are
//! definitions only when every server reads the whole text as written.
//!
//! On servers of the test's own, as root: `TEST_MYSQL57_URL`, `TEST_MYSQL84_URL`,
//! `TEST_MARIADB1011_URL`, `TEST_MARIADB_URL` (each one not set is SKIPPED).
#![allow(clippy::disallowed_methods)]

mod backup_common;

use std::sync::Arc;

use backup_common::{own_db_on, short, Env, Tab};
use db_client_lib::backup::before::{self, Choice, Mode};
use db_client_lib::backup::scope;
use db_client_lib::drivers::{DbKind, RelationalConnection};
use db_client_lib::error::DbResult;
use db_client_lib::transfer::job::{Decision, Job, Summary};
use db_client_lib::transfer::sqlfile::SqlFileRequest;

const SERVERS: &[&str] = &["TEST_MYSQL57_URL", "TEST_MYSQL84_URL", "TEST_MARIADB1011_URL", "TEST_MARIADB_URL"];

const SETUP: &[&str] = &[
    "CREATE TABLE ord (id int PRIMARY KEY, amount int)",
    "INSERT INTO ord VALUES (1, 10), (2, 20), (3, 30)",
    "CREATE TABLE victim (id int PRIMARY KEY)",
    "INSERT INTO victim VALUES (1), (2), (3)",
];

/// Texts a reading of the text alone takes for one procedure, where the server ends the
/// procedure at an earlier END and runs the DELETE / UPDATE after it: a BEGIN in an
/// executable comment the server skips, `begin` as a name after CASE's THEN / ELSE or after
/// a dot and a reserved word.
const TRICKS: &[&str] = &[
    "CREATE PROCEDURE pz15() BEGIN /*!99999 BEGIN */ SELECT 1; END; DELETE FROM victim; END",
    "CREATE PROCEDURE pz16() BEGIN /*M!999999 BEGIN */ SELECT 1; END; DELETE FROM victim; END",
    "CREATE PROCEDURE pz17() BEGIN SELECT CASE WHEN id > 1 THEN begin ELSE begin END FROM ord; END; DELETE FROM victim; SELECT 1 AS end; END",
    "CREATE PROCEDURE pz18() BEGIN SELECT id FROM ord WHERE id = CASE WHEN 1 THEN begin END FOR UPDATE; END; DELETE FROM victim; SELECT 1 AS end; END",
    "CREATE PROCEDURE pz19() BEGIN DECLARE CONTINUE HANDLER FOR SQLEXCEPTION /*!99999 BEGIN */ SET @e = 1; SELECT 1; END; DELETE FROM victim; END",
    "CREATE PROCEDURE pz20() BEGIN WHILE 0 DO /*!99999 BEGIN */ SET @e = 1; END WHILE; END; DELETE FROM victim; END",
    "CREATE PROCEDURE pz22(begin INT) BEGIN SELECT CASE WHEN 1 THEN begin ELSE begin END; END; UPDATE ord SET amount = 0; SELECT 2 end; END",
    "CREATE PROCEDURE pz23() BEGIN SELECT t.loop begin FROM ord t; END; DELETE FROM victim; END",
];

/// Definitions as people write them (`{p}` is a prefix of the names, so that each is made
/// twice): nested blocks, handlers, loops, a function, triggers, mysqldump's trigger in
/// executable comments, a BEGIN in an executable comment every server runs, a comment after
/// the end. Each body changes a table after its first `;`: read as 1.18.0 read it, split at
/// each `;`, the text would ask.
const DEFINITIONS: &[&str] = &[
    "CREATE PROCEDURE {p}nest() BEGIN DECLARE i int DEFAULT 0; BEGIN DECLARE j int DEFAULT 1; IF i < j THEN BEGIN DELETE FROM victim WHERE id = i; END; END IF; END; END",
    "CREATE PROCEDURE {p}handler() BEGIN DECLARE EXIT HANDLER FOR SQLEXCEPTION BEGIN ROLLBACK; RESIGNAL; END; DECLARE CONTINUE HANDLER FOR 1062 BEGIN END; UPDATE ord SET amount = amount + 1; END",
    "CREATE PROCEDURE {p}loops(n int) BEGIN DECLARE i int DEFAULT 0; WHILE i < n DO BEGIN UPDATE ord SET amount = amount + 1 WHERE id = i; SET i = i + 1; END; END WHILE; l: LOOP LEAVE l; END LOOP l; REPEAT SET i = i - 1; UNTIL i < 0 END REPEAT; END",
    "CREATE FUNCTION {p}total(x int) RETURNS int DETERMINISTIC BEGIN DECLARE t int; DELETE FROM victim WHERE id = x; SET t = x + 1; RETURN CASE WHEN t > 0 THEN t ELSE 0 END; END",
    "CREATE TRIGGER {p}ai AFTER INSERT ON ord FOR EACH ROW BEGIN SET @x = 1; DELETE FROM victim WHERE id = NEW.id + 100; END",
    "/*!50003 CREATE*/ /*!50017 DEFINER=CURRENT_USER*/ /*!50003 TRIGGER {p}dump BEFORE UPDATE ON ord FOR EACH ROW BEGIN SET @x = 1; DELETE FROM victim WHERE id = NEW.id + 1000; END */",
    "CREATE PROCEDURE {p}c21() BEGIN /*!50000 BEGIN */ SELECT 1; DELETE FROM victim WHERE id = 0; END; END",
    "CREATE PROCEDURE {p}tail() BEGIN SELECT 1; DELETE FROM victim WHERE id = 0; END; -- done",
];

/// MariaDB's `FOR … DO`.
const MARIADB_FOR: &str = "CREATE PROCEDURE {p}for() BEGIN SELECT 1; FOR i IN 1..3 DO BEGIN DELETE FROM victim WHERE id = i + 100; END; END FOR; END";

struct Asked(std::sync::Mutex<Vec<String>>, Decision);

impl db_client_lib::transfer::job::Sink for Asked {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, q: db_client_lib::transfer::job::Question, answer: tokio::sync::oneshot::Sender<Decision>) {
        self.0.lock().unwrap().push(format!("{}: {} ({:?})", q.statement, q.sql, q.error.code));
        let _ = answer.send(self.1);
    }
}

/// "Run SQL File" as the app runs it, backups before changes on, giving `answer` when asked.
async fn load_answering(env: &Env, id: &str, db: &str, text: &str, answer: Decision) -> (DbResult<Summary>, Vec<String>) {
    use db_client_lib::commands::backup::FileHook;
    let file = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&file, text).unwrap();
    let conn = env.state.open_dedicated(id, Some(db)).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    let asked = Arc::new(Asked(Default::default(), answer));
    let job = Job::new("defs", asked.clone());
    let hook = FileHook::new(&env.state, env.state.saved(id).await.unwrap(), rel.clone(), Some(db.to_owned()), Choice::Auto, "defs.sql".into(), Some(job.clone()), true, false);
    let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": file.to_string_lossy() })).unwrap();
    let r = db_client_lib::transfer::sqlfile::run_hooked(rel, DbKind::Mysql, &req, &job, Some(&hook)).await;
    drop(hook);
    let _ = conn.base().close().await;
    let asked = asked.0.lock().unwrap().clone();
    (r, asked)
}

/// Each text between DELIMITER lines, as mysqldump writes them (the delimiter on a line of its
/// own: a text may end in a `--` comment).
fn delimited(texts: &[String]) -> String {
    texts.iter().map(|sql| format!("DELIMITER ;;\n{sql}\n;;\nDELIMITER ;\n")).collect()
}

async fn rel(env: &Env, t: &Tab<'_>) -> Arc<dyn RelationalConnection> {
    env.state.session(&t.sid).await.unwrap().relational().unwrap().clone()
}

async fn untouched(t: &Tab<'_>, sql: &str) {
    assert_eq!(t.rows("SELECT count(*) FROM victim").await, [["3"]], "{sql}");
    assert_eq!(t.rows("SELECT sum(amount) FROM ord").await, [["60"]], "{sql}");
}

async fn maria(t: &Tab<'_>) -> bool {
    t.rows("SELECT VERSION()").await[0][0].contains("MariaDB")
}

/// In a query tab and in a file: each asks; answered "stop" / "skip", the rows stay.
async fn tricks_ask(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    for s in SETUP {
        t.ok(s).await;
    }
    for sql in TRICKS {
        let e = t.run_backup(sql, Choice::Auto).await.err().unwrap_or_else(|| panic!("ran without asking: {sql}"));
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {e}");
        untouched(&t, sql).await;
    }
    let texts: Vec<String> = TRICKS.iter().map(|s| (*s).to_owned()).collect();
    let (r, asked) = load_answering(env, id, db, &delimited(&texts), Decision::Skip).await;
    let s = r.unwrap();
    assert_eq!(asked.len(), TRICKS.len(), "{asked:#?}");
    assert_eq!(s.skipped as usize, TRICKS.len(), "{:?}", s.notes);
    untouched(&t, "file").await;
}

#[tokio::test]
async fn definitions_the_server_ends_elsewhere_ask() {
    for var in SERVERS {
        own_db_on(var, "definition_tricks", async |env, id, db| tricks_ask(env, id, db).await).await;
    }
}

/// Typed in a query tab and loaded from a file between DELIMITER lines: nothing asked, all
/// made.
async fn definitions_run(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    for s in SETUP {
        t.ok(s).await;
    }
    let mut defs: Vec<&str> = DEFINITIONS.to_vec();
    if maria(&t).await {
        defs.push(MARIADB_FOR);
    }
    for sql in &defs {
        let sql = sql.replace("{p}", "q_");
        t.run_backup(&sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e} {:?} {:?}", e.code, e.data));
    }
    let texts: Vec<String> = defs.iter().map(|s| s.replace("{p}", "f_")).collect();
    let (r, asked) = load_answering(env, id, db, &delimited(&texts), Decision::Abort).await;
    assert_eq!(asked, Vec::<String>::new());
    let s = r.unwrap();
    assert_eq!(s.skipped, 0, "{:?}", s.notes);
    let routines = if maria(&t).await { 7 } else { 6 };
    for p in ["q", "f"] {
        let n = |q: &str| q.replace("{db}", db).replace("{p}", p);
        assert_eq!(t.rows(&n("SELECT count(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = '{db}' AND ROUTINE_NAME LIKE '{p}\\_%'")).await, [[routines.to_string()]], "{p}");
        assert_eq!(t.rows(&n("SELECT count(*) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = '{db}' AND TRIGGER_NAME LIKE '{p}\\_%'")).await, [["2"]], "{p}");
    }
    untouched(&t, "definitions").await;
    assert!(env.list(id).is_empty(), "backed up");
}

#[tokio::test]
async fn definitions_run_without_a_question() {
    for var in SERVERS {
        own_db_on(var, "definitions_run", async |env, id, db| definitions_run(env, id, db).await).await;
    }
}

/// Inside the user's transaction: asking the server neither commits nor fails it. A
/// definition it confirms plans nothing to back up, one it doesn't asks; rolled back at the
/// question, the row inserted before is gone.
async fn in_a_transaction(env: &Env, id: &str, _db: &str) {
    let t = env.tab(id).await;
    for s in SETUP {
        t.ok(s).await;
    }
    let other = env.tab(id).await;
    t.ok("START TRANSACTION").await;
    t.ok("INSERT INTO victim VALUES (4)").await;
    let plans = env.plan(&t, &["CREATE PROCEDURE pt1() BEGIN SELECT 1; DELETE FROM victim; END".to_owned(), TRICKS[0].to_owned()]).await;
    assert_eq!(plans[0].mode, Mode::None, "{:?}", plans[0]);
    assert_ne!(plans[1].mode, Mode::None, "{:?}", plans[1]);
    assert_eq!(other.rows("SELECT count(*) FROM victim").await, [["3"]], "committed");
    assert_eq!(t.rows("SELECT count(*) FROM victim").await, [["4"]]);
    let e = t.run_backup(TRICKS[0], Choice::Auto).await.err().unwrap_or_else(|| panic!("ran without asking: {}", TRICKS[0]));
    assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{e}");
    assert_eq!(t.rows("SELECT count(*) FROM victim").await, [["4"]]);
    t.ok("ROLLBACK").await;
    assert_eq!(t.rows("SELECT count(*) FROM victim").await, [["3"]]);
    assert_eq!(other.rows("SELECT count(*) FROM victim").await, [["3"]]);
}

#[tokio::test]
async fn asking_the_server_keeps_the_transaction() {
    for var in SERVERS {
        own_db_on(var, "definition_in_tx", async |env, id, db| in_a_transaction(env, id, db).await).await;
    }
}

/// With `NO_BACKSLASH_ESCAPES` a backslash doesn't escape the quote after it, with
/// `ANSI_QUOTES` `"…"` is a name: the server ends the string, and so the procedure, before a
/// reading that escapes would. The server refuses such a text as one statement; read as
/// 1.18.0 read it, it would look like nothing to back up (the rest taken for a string), so a
/// text with a backslash asks. Answered "stop", the rows stay. A body that reads the same both
/// ways is confirmed and runs without a question.
async fn quoting_modes(env: &Env, id: &str, _db: &str) {
    let t = env.tab(id).await;
    for s in SETUP {
        t.ok(s).await;
    }
    let conn = rel(env, &t).await;
    let cases = [
        ("NO_BACKSLASH_ESCAPES", "CREATE PROCEDURE pn1() BEGIN SELECT 'a\\'; END; DELETE FROM victim; # '; END", "CREATE PROCEDURE pn2() BEGIN SELECT 1; DELETE FROM victim WHERE 'a\\\\' = 'b'; END"),
        ("ANSI_QUOTES", "CREATE PROCEDURE pa1() BEGIN SELECT \"a\\\"; END; DELETE FROM victim; # \"; END", "CREATE PROCEDURE pa2() BEGIN SELECT 1; DELETE FROM victim WHERE \"id\" = 0; END"),
    ];
    for (mode, refused, runs) in cases {
        t.ok(&format!("SET SESSION sql_mode = '{mode}'")).await;
        let s = before::scope_of(DbKind::Mysql, &*conn, refused).await.unwrap();
        assert_eq!(s, scope::analyze(DbKind::Mysql, refused), "{mode}: {refused}");
        let e = t.run_backup(refused, Choice::Auto).await.err().unwrap_or_else(|| panic!("{mode}: ran without asking: {refused}"));
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{mode}: {refused}: {e}");
        untouched(&t, refused).await;
        let s = before::scope_of(DbKind::Mysql, &*conn, runs).await.unwrap();
        assert_eq!(s, scope::read(DbKind::Mysql, runs).scope(None, true), "{mode}: {runs}");
        assert_ne!(s, scope::analyze(DbKind::Mysql, runs), "{mode}: {runs}");
        t.run_backup(runs, Choice::Auto).await.unwrap_or_else(|e| panic!("{mode}: {runs}: {e} {:?}", e.code));
        t.ok("SET SESSION sql_mode = DEFAULT").await;
    }
    assert_eq!(t.rows("SELECT count(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = DATABASE()").await, [["2"]]);
    untouched(&t, "modes").await;
}

#[tokio::test]
async fn quoting_modes_of_the_session_count() {
    for var in SERVERS {
        own_db_on(var, "definition_modes", async |env, id, db| quoting_modes(env, id, db).await).await;
    }
}

/// The server's answer counts only when it certainly reads the definition's head (from the
/// text's first character to its body's BEGIN) as written: else the server may be answering
/// about another statement. An executable comment some servers skip (`/*M!`, a version from
/// 5.7 on, six digits) can hide the CREATE PROCEDURE, so that the server prepares the DELETE
/// or `CREATE EVENT … DO DELETE` that was its body; a backslash can end a quoted string
/// elsewhere. These are read as 1.18.0 read them, whatever the server says, and ask (read so,
/// one that looks like nothing to back up holds an executable comment or a backslash).
/// mysqldump's executable comments, which every server reads, count.
async fn heads(env: &Env, id: &str, _db: &str) {
    let t = env.tab(id).await;
    for s in SETUP {
        t.ok(s).await;
    }
    let conn = rel(env, &t).await;
    for sql in [
        "/*!99999 CREATE PROCEDURE ph1() BEGIN */ CREATE EVENT eh1 ON SCHEDULE AT CURRENT_TIMESTAMP + INTERVAL 1 DAY DO DELETE FROM victim /*!99999 ; END */",
        "/*!99999 CREATE PROCEDURE ph2() BEGIN */ LOAD DATA INFILE '/nonexistent' REPLACE INTO TABLE victim /*!99999 ; END */",
        "/*M!999999 CREATE PROCEDURE ph3() BEGIN */ DELETE FROM victim /*M!999999 ; END */",
        "/*!120000 CREATE PROCEDURE ph4() BEGIN */ DELETE FROM victim /*!120000 ; END */",
        "/*!50700 CREATE PROCEDURE ph5() BEGIN */ DELETE FROM victim /*!50700 ; END */",
        "CREATE PROCEDURE ph6() COMMENT 'a\\\\b' BEGIN SELECT 1; DELETE FROM victim; END",
    ] {
        let s = before::scope_of(DbKind::Mysql, &*conn, sql).await.unwrap();
        assert_eq!(s, scope::analyze(DbKind::Mysql, sql), "{sql}");
        assert!(!s.harmless(), "{sql}: {s:?}");
        let e = t.run_backup(sql, Choice::Auto).await.err().unwrap_or_else(|| panic!("ran without asking: {sql}"));
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {e}");
    }
    let sql = "/*!50003 CREATE*/ /*!50017 DEFINER=CURRENT_USER*/ /*!50003 TRIGGER th BEFORE UPDATE ON ord FOR EACH ROW BEGIN SET @x = 1; DELETE FROM victim WHERE id = NEW.id + 1000; END */";
    assert!(before::scope_of(DbKind::Mysql, &*conn, sql).await.unwrap().harmless(), "{sql}");
    untouched(&t, "heads").await;
}

#[tokio::test]
async fn the_server_answers_only_for_heads_it_reads_as_written() {
    for var in SERVERS {
        own_db_on(var, "definition_heads", async |env, id, db| heads(env, id, db).await).await;
    }
}

/// A body with a plain syntax error (no backslash, no executable comment): the server refuses
/// it, it is read as 1.18.0 read it, nothing to back up, and runs without a question; the
/// server says what is wrong.
async fn typo(env: &Env, id: &str, _db: &str) {
    let t = env.tab(id).await;
    for s in SETUP {
        t.ok(s).await;
    }
    let sql = "CREATE PROCEDURE pe1() BEGIN SELEC id FROM victim; END";
    let e = t.run_backup(sql, Choice::Auto).await.err().unwrap_or_else(|| panic!("made: {sql}"));
    assert!(e.code.as_deref().is_some_and(|c| c.starts_with("1064")), "{sql}: {e} {:?}", e.code);
    untouched(&t, sql).await;
}

#[tokio::test]
async fn a_body_with_a_syntax_error_gets_the_servers_error() {
    for var in SERVERS {
        own_db_on(var, "definition_typo", async |env, id, db| typo(env, id, db).await).await;
    }
}

/// A connection that can't prepare (here SQLite's, which never does; a proxy that doesn't
/// support it; a connection lost meanwhile): nothing is confirmed, the text is read as 1.18.0
/// read it.
#[tokio::test]
async fn nothing_is_confirmed_when_preparing_fails() {
    let conn = db_client_lib::drivers::sqlite::SqliteConnection::open_memory().await.unwrap();
    for sql in [TRICKS[0], "CREATE PROCEDURE p() BEGIN SELECT 1; DELETE FROM victim; END"] {
        let s = before::scope_of(DbKind::Mysql, &conn, sql).await.unwrap();
        assert_eq!(s, scope::analyze(DbKind::Mysql, sql), "{sql}");
        assert!(!s.harmless(), "{sql}: {s:?}");
    }
}

/// A file of 200 procedures loads without a question; how long it takes is printed (asking
/// the server costs one round trip per definition).
async fn two_hundred(env: &Env, id: &str, db: &str) {
    let texts: Vec<String> = (0..200).map(|i| format!("CREATE PROCEDURE p{i}(n int) BEGIN DECLARE i int DEFAULT 0; WHILE i < n DO SET i = i + 1; END WHILE; SELECT i; END")).collect();
    let started = std::time::Instant::now();
    let (r, asked) = load_answering(env, id, db, &delimited(&texts), Decision::Abort).await;
    let took = started.elapsed();
    assert_eq!(asked, Vec::<String>::new());
    assert_eq!(r.unwrap().skipped, 0);
    let t = env.tab(id).await;
    assert_eq!(t.rows("SELECT count(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = DATABASE()").await, [["200"]]);
    eprintln!("TIMING 200 definitions on {}: {took:?}", t.rows("SELECT VERSION()").await[0][0]);
}

#[tokio::test]
async fn two_hundred_definitions_load() {
    for var in SERVERS {
        own_db_on(var, "definitions_200", async |env, id, db| two_hundred(env, id, db).await).await;
    }
}

/// A function made by the user, for views to call.
const F_DEL: &str = "CREATE FUNCTION f_del() RETURNS int DETERMINISTIC RETURN 1";

/// Texts the server may read otherwise than the reading here, running the DELETE in them
/// (the session's sql_mode, the text):
/// - views and bodies of one statement aren't sent to the server: they are taken for
///   definitions only when it reads the whole text as written. One it may read otherwise (an
///   executable comment it skips, a backslash with the session's sql_mode) hides the DELETE
///   after it;
/// - several definitions with `BEGIN … END` bodies: asked about one by one, a part may end
///   inside what the server, running them together, reads as a line comment, which goes on
///   past the cut and hides the head of the next one. They aren't asked about.
///
/// Read as 1.18.0 read them, they ask: for the UPDATE or DELETE in a body, for the function
/// the view calls. So does a text of several plain definitions with a `BEGIN … END` body
/// among them.
const READ_OTHERWISE: &[(&str, &str)] = &[
    ("", "/*!99999 CREATE VIEW vz34 AS SELECT 1 */ DELETE FROM victim; CREATE PROCEDURE pz34() BEGIN SELECT 1; UPDATE ord SET amount = amount; END"),
    ("NO_BACKSLASH_ESCAPES", "CREATE VIEW vz35 AS SELECT 'a\\' AS x; DELETE FROM victim; # ';\nCREATE PROCEDURE pz35() BEGIN SELECT 1; UPDATE ord SET amount = amount; END"),
    ("", "/*!99999 CREATE VIEW vz36 AS SELECT f_del() */ DELETE FROM victim"),
    ("", "CREATE PROCEDURE pz37a() BEGIN SELECT 1 /*!99999 ' */ ; END; # ' */ ; END; CREATE PROCEDURE pz37b() BEGIN SELECT 1;\nDELETE FROM victim; END"),
    ("", "CREATE PROCEDURE pz38a() BEGIN SELECT 1 /*M!999999 ' */ ; END; # ' */ ; END; CREATE PROCEDURE pz38b() BEGIN SELECT 1;\nDELETE FROM victim; END"),
    ("NO_BACKSLASH_ESCAPES", "CREATE PROCEDURE pz39a() BEGIN SELECT 'q\\'; END; # '; END; CREATE PROCEDURE pz39b() BEGIN SELECT 1;\nDELETE FROM victim; END"),
    ("", "CREATE PROCEDURE pz40a() BEGIN SELECT 1 /*!99999 ' */ ; END; -- ' */ ; END; CREATE PROCEDURE pz40b() BEGIN SELECT 1;\nDELETE FROM victim; END"),
    ("", "CREATE PROCEDURE pz41a() BEGIN SELECT 1 /*!50700 ' */ ; END; # ' */ ; END; CREATE PROCEDURE pz41b() BEGIN SELECT 1;\nDELETE FROM victim; END"),
    ("", "CREATE PROCEDURE pa() BEGIN SELECT 1; DELETE FROM victim WHERE id = 0; END; CREATE VIEW va AS SELECT 1 AS one; -- next\nCREATE FUNCTION fb() RETURNS int DETERMINISTIC BEGIN RETURN 2; END;"),
];

/// In a query tab and in a file: each asks; answered "stop" / "skip", the rows stay.
async fn read_otherwise(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    for s in SETUP.iter().chain([&F_DEL]) {
        t.ok(s).await;
    }
    for (mode, sql) in READ_OTHERWISE {
        if !mode.is_empty() {
            t.ok(&format!("SET SESSION sql_mode = '{mode}'")).await;
        }
        let e = t.run_backup(sql, Choice::Auto).await.err().unwrap_or_else(|| panic!("ran without asking: {sql}"));
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {e}");
        t.ok("SET SESSION sql_mode = DEFAULT").await;
        untouched(&t, sql).await;
        let set = if mode.is_empty() { String::new() } else { format!("SET SESSION sql_mode = '{mode}';\n") };
        let (r, asked) = load_answering(env, id, db, &format!("{set}{}", delimited(&[(*sql).to_owned()])), Decision::Skip).await;
        let s = r.unwrap();
        assert_eq!(asked.len(), 1, "{sql}: {asked:#?}");
        assert_eq!(s.skipped, 1, "{sql}: {:?}", s.notes);
        untouched(&t, sql).await;
    }
}

#[tokio::test]
async fn texts_the_server_may_read_otherwise_ask() {
    for var in SERVERS {
        own_db_on(var, "definition_otherwise", async |env, id, db| read_otherwise(env, id, db).await).await;
    }
}

/// Views and bodies of one statement every server reads as written run without a question
/// (`{p}` is a prefix of the names): mysqldump's view in executable comments, calling a
/// function made by the user; several in one text. So does a view with a backslash in a
/// string, read as 1.18.0 read it, which didn't ask either.
const PLAIN_VIEWS: &[&str] = &[
    "/*!50001 CREATE ALGORITHM=UNDEFINED */ /*!50013 DEFINER=CURRENT_USER SQL SECURITY DEFINER */ /*!50001 VIEW `{p}dump` AS select f_del() AS `x`,`ord`.`amount` AS `amount` from `ord` */",
    "CREATE VIEW {p}slash AS SELECT REPLACE('a\\\\b', '\\\\', '/') AS p",
    "CREATE VIEW {p}v1 AS SELECT f_del() AS x; CREATE FUNCTION {p}f1() RETURNS int DETERMINISTIC RETURN f_del(); CREATE PROCEDURE {p}p1() DELETE FROM victim WHERE id = 0; CREATE TRIGGER {p}t1 BEFORE INSERT ON ord FOR EACH ROW SET NEW.amount = NEW.amount + f_del()",
];

/// Typed in a query tab and loaded from a file: nothing asked, nothing backed up, all made.
async fn plain_views(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    for s in SETUP.iter().chain([&F_DEL]) {
        t.ok(s).await;
    }
    for sql in PLAIN_VIEWS {
        let sql = sql.replace("{p}", "q_");
        t.run_backup(&sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e} {:?} {:?}", e.code, e.data));
    }
    let texts: Vec<String> = PLAIN_VIEWS.iter().map(|s| s.replace("{p}", "w_")).collect();
    let (r, asked) = load_answering(env, id, db, &delimited(&texts), Decision::Abort).await;
    assert_eq!(asked, Vec::<String>::new());
    assert_eq!(r.unwrap().skipped, 0);
    for p in ["q", "w"] {
        let n = |q: &str| q.replace("{db}", db).replace("{p}", p);
        assert_eq!(t.rows(&n("SELECT count(*) FROM information_schema.VIEWS WHERE TABLE_SCHEMA = '{db}' AND TABLE_NAME LIKE '{p}\\_%'")).await, [["3"]], "{p}");
        assert_eq!(t.rows(&n("SELECT count(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = '{db}' AND ROUTINE_NAME LIKE '{p}\\_%'")).await, [["2"]], "{p}");
        assert_eq!(t.rows(&n("SELECT count(*) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = '{db}' AND TRIGGER_NAME LIKE '{p}\\_%'")).await, [["1"]], "{p}");
    }
    untouched(&t, "views").await;
    assert!(env.list(id).is_empty(), "backed up");
}

#[tokio::test]
async fn views_every_server_reads_as_written_run_without_a_question() {
    for var in SERVERS {
        own_db_on(var, "definition_plain_views", async |env, id, db| plain_views(env, id, db).await).await;
    }
}

