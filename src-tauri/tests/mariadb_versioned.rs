//! MariaDB's system-versioned tables and sequences (`information_schema.TABLES.TABLE_TYPE`
//! `SYSTEM VERSIONED` and `SEQUENCE`). Until 2.0.0 the SQL export and the scheduled backup left
//! both out without a word, and so did snapshots and the backup before `DROP DATABASE`.
//!
//! - An export has the system-versioned tables (their current rows) and says the history isn't
//!   in it; it says which sequences it doesn't have, and which tables need them to load.
//! - A snapshot still backs up only the plain tables, and now says which system-versioned tables
//!   and sequences it didn't back up; a database without them is stored as before.
//! - Dropping a database backs up its plain tables as before; the plan names what is lost with
//!   it, a SQL file asks, and a scheduled script decides by its "don't run what can't be backed
//!   up" setting.
//! - A change to a system-versioned table or a sequence asks, saying what it is.
//!
//! Needs `TEST_MARIADB_URL` (11.8) and / or `TEST_MARIADB1011_URL` (10.11), as root.

mod backup_common;

use std::sync::Arc;

use backup_common::*;
use db_client_lib::backup::before::{Choice, Why};
use db_client_lib::backup::format::NotBackedUp;
use db_client_lib::commands::backup::{backup_snapshot_now_in, FileHook};
use db_client_lib::drivers::{AnyConnection, DbKind, RelationalConnection};
use db_client_lib::error::DbResult;
use db_client_lib::i18n::{self, Lang};
use db_client_lib::schedule::files::Retention;
use db_client_lib::schedule::model::{Action, OutputSpec, ScriptSource, Task};
use db_client_lib::schedule::plan::Schedule;
use db_client_lib::schedule::run::{self, Outcome, RunCtx};
use db_client_lib::schedule::time::LocalTz;
use db_client_lib::store::config::ConnectionConfig;
use db_client_lib::transfer::dump::{self, Content, DumpRequest};
use db_client_lib::transfer::job::{Decision, Job, Question, Sink, Summary};
use db_client_lib::transfer::sqlfile::{self, SqlFileRequest};

const SERVERS: [&str; 2] = ["TEST_MARIADB_URL", "TEST_MARIADB1011_URL"];

/// The language is set for the whole process: tests that read texts take turns.
static LANG: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Three system-versioned tables with history (one with its own ROW START / ROW END columns, one
/// visible and one not; one partitioned by SYSTEM_TIME), a table with a foreign key to one of
/// them, a view over it, a table whose default takes the next value of a sequence, and a
/// sequence nothing uses.
const FIXTURE: &str = "\
    CREATE TABLE vt (id INT PRIMARY KEY, v VARCHAR(20), note VARCHAR(20) WITHOUT SYSTEM VERSIONING) WITH SYSTEM VERSIONING;\
    INSERT INTO vt (id, v, note) VALUES (1, 'a', 'n1'), (2, 'b', 'n2'), (3, 'c', 'n3');\
    UPDATE vt SET v = 'bb' WHERE id = 2;\
    DELETE FROM vt WHERE id = 3;\
    CREATE TABLE vx (id INT, v VARCHAR(20), rs TIMESTAMP(6) GENERATED ALWAYS AS ROW START, re TIMESTAMP(6) GENERATED ALWAYS AS ROW END INVISIBLE, PERIOD FOR SYSTEM_TIME (rs, re), PRIMARY KEY (id)) WITH SYSTEM VERSIONING;\
    INSERT INTO vx (id, v) VALUES (1, 'x'), (2, 'w');\
    UPDATE vx SET v = 'y' WHERE id = 1;\
    CREATE TABLE vp (id INT PRIMARY KEY, v INT) WITH SYSTEM VERSIONING PARTITION BY SYSTEM_TIME (PARTITION p_hist HISTORY, PARTITION p_cur CURRENT);\
    INSERT INTO vp VALUES (1, 10), (2, 20);\
    UPDATE vp SET v = 11 WHERE id = 1;\
    CREATE TABLE child (id INT PRIMARY KEY, vt_id INT, FOREIGN KEY (vt_id) REFERENCES vt (id));\
    INSERT INTO child VALUES (10, 1), (11, 2);\
    CREATE VIEW vv AS SELECT id, v FROM vt;\
    CREATE SEQUENCE s1 START WITH 100;\
    CREATE SEQUENCE s_unused;\
    CREATE TABLE uses_seq (id INT PRIMARY KEY DEFAULT NEXT VALUE FOR s1, v VARCHAR(10));\
    INSERT INTO uses_seq (v) VALUES ('p'), ('q')";

/// The current rows of each table, as a query without FOR SYSTEM_TIME reads them.
const CURRENT: [(&str, &str); 5] = [
    ("vt", "SELECT id, v, note FROM {db}.vt ORDER BY id"),
    ("vx", "SELECT id, v FROM {db}.vx ORDER BY id"),
    ("vp", "SELECT id, v FROM {db}.vp ORDER BY id"),
    ("child", "SELECT id, vt_id FROM {db}.child ORDER BY id"),
    ("uses_seq", "SELECT id, v FROM {db}.uses_seq ORDER BY id"),
];

async fn run_all(t: &Tab<'_>, sql: &str) {
    for s in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        t.ok(s).await;
    }
}

async fn open(env: &Env, id: &str, db: &str) -> Arc<dyn RelationalConnection> {
    match env.state.open_dedicated(id, Some(db)).await.unwrap() {
        AnyConnection::Relational(c) => c,
        _ => panic!("not relational"),
    }
}

fn request(env: &Env, db: &str, tables: Option<&[&str]>, content: Content) -> DumpRequest {
    DumpRequest {
        database: db.into(),
        schema: None,
        tables: tables.map(|t| t.iter().map(|t| (*t).to_owned()).collect()),
        content,
        path: env.dir.join(format!("{}.sql", short())).display().to_string(),
        drop_existing: false,
        rows_per_insert: 100,
    }
}

async fn export(env: &Env, id: &str, db: &str, tables: Option<&[&str]>, content: Content) -> (DbResult<Summary>, Option<String>) {
    let c = open(env, id, db).await;
    let req = request(env, db, tables, content);
    let r = dump::run(c.clone(), DbKind::Mysql, &req, &Job::quiet()).await;
    let _ = c.close().await;
    (r, std::fs::read_to_string(&req.path).ok())
}

/// Runs `text` as "执行 SQL 文件" in database `into`.
async fn load(env: &Env, id: &str, into: &str, text: &str) {
    let path = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&path, text).unwrap();
    let c = open(env, id, into).await;
    let r = sqlfile::run(c.clone(), DbKind::Mysql, &SqlFileRequest { path: path.display().to_string(), encoding: None, skip_errors: false, ask_encoding: false }, &Job::quiet()).await;
    let _ = c.close().await;
    let s = r.unwrap_or_else(|e| panic!("{e:?}\n{text}"));
    assert_eq!(s.skipped, 0, "{s:?}\n{text}");
}

async fn current(t: &Tab<'_>, db: &str, table: &str) -> Vec<Vec<String>> {
    let sql = CURRENT.iter().find(|(n, _)| *n == table).unwrap().1.replace("{db}", db);
    t.rows(&sql).await
}

async fn table_type(t: &Tab<'_>, db: &str, table: &str) -> String {
    let r = t.rows(&format!("SELECT TABLE_TYPE FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{db}' AND TABLE_NAME = '{table}'")).await;
    r.first().map(|r| r[0].clone()).unwrap_or_default()
}

/// A database of the test's own next to `db`, dropped when `body` is done (also when it fails).
async fn beside(t: &Tab<'_>, db: &str, n: u32, body: impl std::ops::AsyncFnOnce(&str)) {
    use futures_util::FutureExt;
    let other = format!("{db}_{n}");
    t.ok(&format!("CREATE DATABASE `{other}`")).await;
    let r = std::panic::AssertUnwindSafe(body(&other)).catch_unwind().await;
    t.ok(&format!("DROP DATABASE `{other}`")).await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

/// As a scheduled task needs it: the connection's password saved.
async fn save_password(env: &Env, id: &str, var: &str) {
    let o = mysql_async::Opts::from_url(&std::env::var(var).unwrap()).unwrap();
    let cfg = env.state.store.get(id).await.unwrap();
    if let Some(pw) = o.pass() {
        env.state.secrets.set_password(id, pw).unwrap();
    }
    env.state.store.upsert(ConnectionConfig { save_password: true, ..cfg }).await.unwrap();
}

async fn scheduled(env: &Env, id: &str, db: &str, tables: Option<&[&str]>, var: &str) -> (DbResult<Outcome>, Option<String>) {
    save_password(env, id, var).await;
    let out = env.dir.join(format!("out_{}", short()));
    std::fs::create_dir_all(&out).unwrap();
    let task = Task {
        id: "t".into(),
        name: "nightly".into(),
        enabled: true,
        conn_id: id.into(),
        action: Action::Backup {
            database: db.into(),
            schema: None,
            tables: tables.map(|t| t.iter().map(|t| (*t).to_owned()).collect()),
            structure_only: false,
            redis_db: None,
            pattern: None,
            gzip: false,
        },
        schedule: Schedule::Daily { hour: 3, minute: 0 },
        output: Some(OutputSpec { dir: out.display().to_string(), template: "{db}.sql".into(), retention: Retention::All }),
        created_at: 0,
        updated_at: 0,
    };
    let tz = LocalTz::current();
    let ctx = RunCtx { task: &task, outputs: &[], started: 1_753_000_000_000, tz: &tz, job: Job::quiet(), temp_dir: env.dir.join("tmp") };
    let r = run::execute(&env.state, &ctx).await;
    let text = r.as_ref().ok().and_then(|o| std::fs::read_to_string(&o.files[0].path).ok());
    (r, text)
}

/// The lines of the file's header (the comment lines before the first statement).
fn header(text: &str) -> String {
    text.lines().take_while(|l| l.starts_with("--") || l.is_empty()).collect::<Vec<_>>().join("\n")
}

/// Loaded into an empty database, a whole export has the system-versioned tables, still
/// system-versioned and with their current rows, the view over one and the foreign key to it; the
/// table whose default uses a sequence loads once the sequence is there (it is, on this server:
/// the default names the original database). Structure only, then data only, gives the same.
async fn whole_loads(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    let (r, text) = export(env, id, db, None, Content::Both).await;
    r.unwrap_or_else(|e| panic!("{e:?}"));
    let text = text.unwrap();
    let (_, structure) = export(env, id, db, None, Content::Structure).await;
    let (_, data) = export(env, id, db, None, Content::Data).await;
    for (n, files) in [(1, vec![text.clone()]), (2, vec![structure.unwrap(), data.unwrap()])] {
        beside(&t, db, n, async |other| {
            for f in &files {
                load(env, id, other, f).await;
            }
            for (table, _) in CURRENT {
                assert_eq!(current(&t, other, table).await, current(&t, db, table).await, "{table} ({n} files)\n{text}");
            }
            for table in ["vt", "vx", "vp"] {
                assert_eq!(table_type(&t, other, table).await, "SYSTEM VERSIONED", "{table}\n{text}");
            }
            assert_eq!(table_type(&t, other, "vv").await, "VIEW");
            assert_eq!(table_type(&t, other, "child").await, "BASE TABLE");
            let fk = t.rows(&format!("SELECT REFERENCED_TABLE_NAME FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = '{other}' AND TABLE_NAME = 'child'")).await;
            assert_eq!(fk, [["vt"]]);
            // Only the current rows: the history starts again where the file is loaded.
            let old = t.rows(&format!("SELECT count(*) FROM `{other}`.vt FOR SYSTEM_TIME ALL")).await;
            assert_eq!(old, [["2"]]);
            assert!(t.rows(&format!("SELECT count(*) FROM `{db}`.vt FOR SYSTEM_TIME ALL")).await[0][0].parse::<u32>().unwrap() > 2);
        })
        .await;
    }
}

/// What the export says about `uses_seq`, whose default takes the next value of `{seq_db}.s1`,
/// exported from `db`: the default names the original database, so the sequence has to be made
/// in a database of that name.
fn needs_sequence(zh: bool, db: &str, seq_db: &str) -> String {
    if zh {
        format!("表 uses_seq 的默认值用到了 1 个序列（{seq_db}.s1），这份文件里没有，默认值里写的还是原来的库名：载入前要先在名叫 {db} 的库里建好，不然建表会失败；载进同一台服务器上别的名字的库时，用的还是 {db} 里的序列")
    } else {
        format!("Defaults of uses_seq use a sequence ({seq_db}.s1) not in this file, still named with the original database: create it in a database named {db} before loading, or CREATE TABLE fails; loaded into a database of another name on the same server, the tables still take their numbers from {db}")
    }
}

/// What that says holds: the file loads into a database of the original name once the sequence
/// is made there; loaded into a database of another name on the same server, it loads too, but
/// the default still takes its numbers from the original database's sequence.
async fn sequence_note_holds(env: &Env, id: &str, db: &str) {
    use futures_util::FutureExt;
    let t = env.tab(id).await;
    let a = format!("{db}_sq");
    for sql in [
        format!("CREATE DATABASE `{a}`"),
        format!("CREATE SEQUENCE `{a}`.s1 START WITH 100"),
        format!("CREATE TABLE `{a}`.uses_seq (id INT PRIMARY KEY DEFAULT NEXT VALUE FOR `{a}`.s1, v VARCHAR(10))"),
        format!("INSERT INTO `{a}`.uses_seq (v) VALUES ('p'), ('q')"),
    ] {
        t.ok(&sql).await;
    }
    let r = std::panic::AssertUnwindSafe(async {
        let (r, text) = {
            let _lang = LANG.lock().await;
            i18n::set(Lang::Zh);
            export(env, id, &a, Some(&["uses_seq"]), Content::Both).await
        };
        let (r, text) = (r.unwrap(), text.unwrap());
        assert_eq!(r.notes, [needs_sequence(true, &a, &a)]);
        beside(&t, db, 5, async |other| {
            load(env, id, other, &text).await;
            let default = t.rows(&format!("SELECT COLUMN_DEFAULT FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = '{other}' AND TABLE_NAME = 'uses_seq' AND COLUMN_NAME = 'id'")).await;
            assert!(default[0][0].contains(&a), "the default still names {a}: {default:?}");
            t.ok(&format!("INSERT INTO `{other}`.uses_seq (v) VALUES ('r')")).await;
            assert_eq!(t.rows(&format!("SELECT id FROM `{other}`.uses_seq WHERE v = 'r'")).await, [["102"]], "numbered by {a}.s1");
        })
        .await;
        for sql in [format!("DROP DATABASE `{a}`"), format!("CREATE DATABASE `{a}`"), format!("CREATE SEQUENCE `{a}`.s1 START WITH 200")] {
            t.ok(&sql).await;
        }
        load(env, id, &a, &text).await;
        assert_eq!(t.rows(&format!("SELECT id, v FROM `{a}`.uses_seq ORDER BY id")).await, [["100", "p"], ["101", "q"]]);
        t.ok(&format!("INSERT INTO `{a}`.uses_seq (v) VALUES ('s')")).await;
        assert_eq!(t.rows(&format!("SELECT id FROM `{a}`.uses_seq WHERE v = 's'")).await, [["200"]]);
    })
    .catch_unwind()
    .await;
    t.ok(&format!("DROP DATABASE IF EXISTS `{a}`")).await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

/// The whole export's header and notes, in both languages.
async fn whole_says(env: &Env, id: &str, db: &str) {
    let _lang = LANG.lock().await;
    for lang in [Lang::Zh, Lang::En] {
        i18n::set(lang);
        let zh = lang == Lang::Zh;
        let versioned_header = if zh {
            "-- 注意：3 张系统版本表（SYSTEM VERSIONED）只导出了当前的行，历史没有导出：vp、vt、vx。"
        } else {
            "-- Note: only the current rows of 3 system-versioned tables (SYSTEM VERSIONED) were exported, not the history: vp, vt, vx."
        };
        let versioned_note = if zh { "3 张系统版本表只导出了当前的行，历史没有导出：vp、vt、vx" } else { "Only the current rows of 3 system-versioned tables were exported, not the history: vp, vt, vx" };
        let sequences_header = if zh { "--   - 序列（SEQUENCE）2 个：s1、s_unused。DBCubby 还不会导出序列" } else { "--   - 2 sequences (SEQUENCE): s1, s_unused. DBCubby can’t export sequences yet" };
        let sequences_note = if zh { "没有导出序列（DBCubby 还不会导出序列）：s1、s_unused" } else { "Not exported, as DBCubby can’t export sequences yet: s1, s_unused" };
        let needs = needs_sequence(zh, db, db);
        for content in [Content::Both, Content::Structure, Content::Data] {
            let (r, text) = export(env, id, db, None, content).await;
            let (r, text) = (r.unwrap(), text.unwrap());
            let head = header(&text);
            let data = content != Content::Structure;
            let structure = content != Content::Data;
            assert_eq!(head.contains(versioned_header), data, "{content:?}\n{head}");
            assert_eq!(r.notes.iter().any(|n| n == versioned_note), data, "{content:?} {:?}", r.notes);
            assert!(head.contains(sequences_header), "{content:?}\n{head}");
            assert!(r.notes.iter().any(|n| n == sequences_note), "{content:?} {:?}", r.notes);
            assert_eq!(head.contains(&needs), structure, "{content:?}\n{head}");
            assert_eq!(r.notes.contains(&needs), structure, "{content:?} {:?}", r.notes);
        }
    }
    i18n::set(Lang::Zh);
}

/// Selected on their own: a system-versioned table (singular), the table whose default uses a
/// sequence, a sequence (refused, saying why), and the tables the sequences have nothing to do
/// with (nothing about sequences said).
async fn selected_say(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    let _lang = LANG.lock().await;
    for lang in [Lang::Zh, Lang::En] {
        i18n::set(lang);
        let zh = lang == Lang::Zh;
        let (r, text) = export(env, id, db, Some(&["vt"]), Content::Both).await;
        let (r, text) = (r.unwrap(), text.unwrap());
        let one = if zh { "-- 注意：1 张系统版本表（SYSTEM VERSIONED）只导出了当前的行，历史没有导出：vt。" } else { "-- Note: only the current rows of a system-versioned table (SYSTEM VERSIONED) were exported, not the history: vt." };
        assert!(header(&text).contains(one), "{text}");
        let one_note = if zh { "1 张系统版本表只导出了当前的行，历史没有导出：vt" } else { "Only the current rows of a system-versioned table were exported, not the history: vt" };
        assert_eq!(r.notes, [one_note]);
        assert!(!text.contains("SEQUENCE") && !text.contains("序列"), "{text}");
        if zh {
            beside(&t, db, 3, async |other| {
                load(env, id, other, &text).await;
                assert_eq!(current(&t, other, "vt").await, current(&t, db, "vt").await);
                assert_eq!(table_type(&t, other, "vt").await, "SYSTEM VERSIONED");
            })
            .await;
        }

        let (r, text) = export(env, id, db, Some(&["uses_seq"]), Content::Both).await;
        let (r, text) = (r.unwrap(), text.unwrap());
        let needs = needs_sequence(zh, db, db);
        assert!(header(&text).contains(&needs), "{text}");
        assert_eq!(r.notes, std::slice::from_ref(&needs));
        assert!(!text.contains("s_unused"), "only the sequences the selected tables use: {text}");
        if zh {
            beside(&t, db, 4, async |other| {
                t.ok(&format!("CREATE SEQUENCE `{other}`.s1 START WITH 100")).await;
                load(env, id, other, &text).await;
                assert_eq!(current(&t, other, "uses_seq").await, current(&t, db, "uses_seq").await);
            })
            .await;
        }
        let (r, _) = export(env, id, db, Some(&["uses_seq"]), Content::Data).await;
        let used = if zh {
            format!("表 uses_seq 的默认值用到了 1 个序列（{db}.s1），没有导出（DBCubby 还不会导出序列）")
        } else {
            format!("Defaults of uses_seq use a sequence ({db}.s1), not exported (DBCubby can’t export sequences yet)")
        };
        assert_eq!(r.unwrap().notes, [used]);

        for content in [Content::Both, Content::Data] {
            let (r, text) = export(env, id, db, Some(&["s1"]), content).await;
            let e = r.unwrap_err();
            let why = if zh { "s1 是序列，DBCubby 还不会导出序列。请取消选中再导出" } else { "DBCubby can’t export sequences yet: deselect s1 and export again" };
            assert_eq!(e.message, why);
            assert!(text.is_none(), "no file");
        }

        let (r, text) = export(env, id, db, Some(&["child"]), Content::Both).await;
        assert!(r.unwrap().notes.is_empty());
        assert!(!text.unwrap().contains("序列"));
    }
    i18n::set(Lang::Zh);
}

/// The scheduled backup of the whole database: the same file and notes as the dialog's.
async fn scheduled_says(env: &Env, id: &str, db: &str, var: &str) {
    let t = env.tab(id).await;
    let _lang = LANG.lock().await;
    i18n::set(Lang::Zh);
    let (r, text) = scheduled(env, id, db, None, var).await;
    let (r, text) = (r.unwrap(), text.unwrap());
    assert!(r.notes.iter().any(|n| n == "3 张系统版本表只导出了当前的行，历史没有导出：vp、vt、vx"), "{:?}", r.notes);
    assert!(r.notes.iter().any(|n| n == "没有导出序列（DBCubby 还不会导出序列）：s1、s_unused"), "{:?}", r.notes);
    beside(&t, db, 5, async |other| {
        load(env, id, other, &text).await;
        for (table, _) in CURRENT {
            assert_eq!(current(&t, other, table).await, current(&t, db, table).await, "{table}");
        }
        assert_eq!(table_type(&t, other, "vp").await, "SYSTEM VERSIONED");
    })
    .await;
    // A sequence selected in a task: left out with its reason, the rest exported.
    let (r, text) = scheduled(env, id, db, Some(&["s1", "vt"]), var).await;
    let r = r.unwrap();
    assert!(r.notes.iter().any(|n| n == "选中的 s1 是序列，DBCubby 还不会导出序列，没有导出"), "{:?}", r.notes);
    assert!(!r.notes.iter().any(|n| n.contains("删掉或改名")), "{:?}", r.notes);
    assert!(text.unwrap().contains("INSERT INTO `vt`"));
}

/// More than five names: the first five, then how many more.
async fn many_say(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    for i in 1..=4 {
        t.ok(&format!("CREATE TABLE w{i} (id INT PRIMARY KEY) WITH SYSTEM VERSIONING")).await;
    }
    for i in 2..=6 {
        t.ok(&format!("CREATE SEQUENCE s{i}")).await;
    }
    let _lang = LANG.lock().await;
    for lang in [Lang::Zh, Lang::En] {
        i18n::set(lang);
        let (r, text) = export(env, id, db, None, Content::Both).await;
        let (r, text) = (r.unwrap(), text.unwrap());
        let (versioned, sequences) = if lang == Lang::Zh {
            (
                "-- 注意：7 张系统版本表（SYSTEM VERSIONED）只导出了当前的行，历史没有导出：vp、vt、vx、w1、w2，还有 2 张。",
                "--   - 序列（SEQUENCE）7 个：s1、s2、s3、s4、s5，还有 2 个。DBCubby 还不会导出序列",
            )
        } else {
            (
                "-- Note: only the current rows of 7 system-versioned tables (SYSTEM VERSIONED) were exported, not the history: vp, vt, vx, w1, w2 and 2 more.",
                "--   - 7 sequences (SEQUENCE): s1, s2, s3, s4, s5 and 2 more. DBCubby can’t export sequences yet",
            )
        };
        assert!(header(&text).contains(versioned), "{text}");
        assert!(header(&text).contains(sequences), "{text}");
        assert!(r.notes.iter().any(|n| n.ends_with(if lang == Lang::Zh { "w1、w2，还有 2 张" } else { "w1, w2 and 2 more" })), "{:?}", r.notes);
    }
    i18n::set(Lang::Zh);
}

#[tokio::test]
async fn system_versioned_tables_and_sequences_in_exports() {
    for var in SERVERS {
        own_db_on(var, "versioned_export", async |env, id, db| {
            let t = env.tab(id).await;
            run_all(&t, FIXTURE).await;
            whole_loads(env, id, db).await;
            whole_says(env, id, db).await;
            selected_say(env, id, db).await;
            sequence_note_holds(env, id, db).await;
            scheduled_says(env, id, db, var).await;
            many_say(env, id, db).await;
        })
        .await;
    }
}

// ---- Snapshots and the backup before changes ------------------------------------------------

fn lost(versioned: &[String], sequences: &[String]) -> Vec<NotBackedUp> {
    let mut out = Vec::new();
    if !versioned.is_empty() {
        out.push(NotBackedUp { what: "systemVersioned".into(), names: versioned.to_vec() });
    }
    if !sequences.is_empty() {
        out.push(NotBackedUp { what: "sequence".into(), names: sequences.to_vec() });
    }
    out
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

/// A snapshot of a database with no system-versioned table or sequence: its list entry is
/// written as before 2.0.0 (the head is checked in the format's own tests).
async fn plain_snapshot_as_before(env: &Env, id: &str) {
    let t = env.tab(id).await;
    t.ok("CREATE TABLE p0 (id INT PRIMARY KEY)").await;
    t.ok("INSERT INTO p0 VALUES (1)").await;
    let e = backup_snapshot_now_in(&env.state, id).await.unwrap();
    assert!(e.not_backed_up.is_empty(), "{:?}", e.not_backed_up);
    let stored = serde_json::to_value(env.last(id)).unwrap();
    assert!(stored.get("notBackedUp").is_none(), "{stored}");
    t.ok("DROP TABLE p0").await;
}

/// The whole snapshot backs up the plain tables as before and names the system-versioned
/// tables and sequences it didn't, in the entry the list shows and in the backup's own head (a
/// list rebuilt from the files says the same).
async fn snapshot_says(env: &Env, id: &str) {
    let e = backup_snapshot_now_in(&env.state, id).await.unwrap();
    let want = lost(&names(&["vp", "vt", "vx"]), &names(&["s1", "s_unused"]));
    assert_eq!(e.not_backed_up, want);
    let mut tables: Vec<&str> = e.tables.iter().map(|t| t.name.as_str()).collect();
    tables.sort_unstable();
    assert_eq!(tables, ["child", "uses_seq"], "the backup itself is as before");
    assert_eq!(env.last(id).not_backed_up, want, "listed again");
    let Some(db_client_lib::backup::format::Rec::Head(h)) = env.read_all(&e).into_iter().next() else { panic!("a head first") };
    assert_eq!(h.not_backed_up, want, "in the file");
}

struct Asked(std::sync::Mutex<Vec<(Option<String>, serde_json::Value)>>, Decision);

impl Sink for Asked {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, q: Question, answer: tokio::sync::oneshot::Sender<Decision>) {
        let data = q.error.data.as_deref().cloned().unwrap_or_default();
        self.0.lock().unwrap().push((q.error.code.clone(), data));
        let _ = answer.send(self.1);
    }
}

/// "Run SQL File" as the app runs it, backups before changes on, giving `answer` when asked:
/// the summary and each question's code and data.
async fn load_answering(env: &Env, id: &str, db: &str, text: &str, answer: Decision) -> (DbResult<Summary>, Vec<(Option<String>, serde_json::Value)>) {
    let file = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&file, text).unwrap();
    let rel = open(env, id, db).await;
    let asked = Arc::new(Asked(Default::default(), answer));
    let job = Job::new("drop", asked.clone());
    let hook = FileHook::new(&env.state, env.state.saved(id).await.unwrap(), rel.clone(), Some(db.to_owned()), Choice::Auto, "drop.sql".into(), Some(job.clone()), true, false);
    let req = SqlFileRequest { path: file.display().to_string(), encoding: None, skip_errors: false, ask_encoding: false };
    let r = sqlfile::run_hooked(rel.clone(), DbKind::Mysql, &req, &job, Some(&hook)).await;
    drop(hook);
    let _ = rel.close().await;
    let asked = asked.0.lock().unwrap().clone();
    (r, asked)
}

/// A scheduled "run a SQL script" task on database `db`.
async fn script_task(env: &Env, id: &str, db: &str, text: &str, require: bool, continue_on_error: bool) -> DbResult<Outcome> {
    let script = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&script, text).unwrap();
    let task = Task {
        id: "ts".into(),
        name: "nightly script".into(),
        enabled: true,
        conn_id: id.into(),
        action: Action::Script {
            database: Some(db.into()),
            source: ScriptSource::File { path: script.display().to_string() },
            continue_on_error,
            confirmed_hash: None,
            dangers: vec![],
            danger_items: vec![],
            require_backup: require,
        },
        schedule: Schedule::Daily { hour: 3, minute: 0 },
        output: None,
        created_at: 0,
        updated_at: 0,
    };
    let tz = LocalTz::current();
    let ctx = RunCtx { task: &task, outputs: &[], started: 1_753_000_000_000, tz: &tz, job: Job::quiet(), temp_dir: env.dir.join("tmp") };
    run::execute(&env.state, &ctx).await
}

/// `{db}_{n}`, made for `body` with a system-versioned table, a sequence and a plain table of
/// two rows; dropped afterwards if it is still there (also when `body` fails).
async fn doomed(t: &Tab<'_>, db: &str, n: u32, body: impl std::ops::AsyncFnOnce(&str)) {
    use futures_util::FutureExt;
    let d = format!("{db}_{n}");
    for sql in [
        format!("CREATE DATABASE `{d}`"),
        format!("CREATE TABLE `{d}`.hv (id INT PRIMARY KEY) WITH SYSTEM VERSIONING"),
        format!("INSERT INTO `{d}`.hv VALUES (1)"),
        format!("CREATE SEQUENCE `{d}`.hs"),
        format!("CREATE TABLE `{d}`.plain (id INT PRIMARY KEY, v VARCHAR(10))"),
        format!("INSERT INTO `{d}`.plain VALUES (1, 'a'), (2, 'b')"),
    ] {
        t.ok(&sql).await;
    }
    let r = std::panic::AssertUnwindSafe(body(&d)).catch_unwind().await;
    t.ok(&format!("DROP DATABASE IF EXISTS `{d}`")).await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

async fn there(t: &Tab<'_>, d: &str) -> bool {
    t.rows(&format!("SELECT count(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = '{d}'")).await == [["1"]]
}

/// The newest backup holds `plain` with its two rows, and is one more than `before`.
fn plain_backed_up(env: &Env, id: &str, before: usize) {
    let list = env.list(id);
    assert_eq!(list.len(), before + 1, "one backup");
    let e = list.last().unwrap();
    let tables: Vec<(&str, u64)> = e.tables.iter().map(|t| (t.name.as_str(), t.rows)).collect();
    assert_eq!(tables, [("plain", 2)], "the plain table, as before");
}

/// The plan of `DROP DATABASE` names what is lost with it (with the database's name when it
/// isn't the connection's). In a query tab it doesn't run until "run anyway" is chosen (the
/// question names them); then the plain table is backed up as before and the database goes.
async fn drop_in_a_tab(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    let plans = env.plan(&t, &[format!("DROP DATABASE `{db}`")]).await;
    assert_eq!(plans[0].not_backed_up, lost(&names(&["vp", "vt", "vx"]), &names(&["s1", "s_unused"])));
    doomed(&t, db, 1, async |d| {
        let sql = format!("DROP DATABASE `{d}`");
        let plans = env.plan(&t, std::slice::from_ref(&sql)).await;
        assert_eq!(plans[0].not_backed_up, lost(&[format!("{d}.hv")], &[format!("{d}.hs")]));
        let planned: Vec<&str> = plans[0].tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(planned, ["plain"]);
        let plan = serde_json::to_value(&plans[0]).unwrap();
        assert_eq!(plan["notBackedUp"], serde_json::json!([{ "what": "systemVersioned", "names": [format!("{d}.hv")] }, { "what": "sequence", "names": [format!("{d}.hs")] }]));
        let before = env.list(id).len();
        let e = t.run_backup(&sql, Choice::Auto).await.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{e:?}");
        assert_eq!(e.data.as_ref().unwrap()["backupPlan"]["notBackedUp"], plan["notBackedUp"]);
        assert!(there(&t, d).await, "not run");
        assert_eq!(env.list(id).len(), before, "nothing backed up");
        t.run_backup(&sql, Choice::AcceptLost).await.unwrap();
        assert!(!there(&t, d).await);
        plain_backed_up(env, id, before);
    })
    .await;
    // Over the limit as well: the first question is about what can't be backed up, the second
    // (after "run anyway") about the size alone; "no backup" there runs it without one.
    doomed(&t, db, 4, async |d| {
        t.ok(&format!("CREATE TABLE `{d}`.big (id INT PRIMARY KEY, b LONGTEXT)")).await;
        t.ok(&format!("INSERT INTO `{d}`.big VALUES (1, REPEAT('x', 3000000))")).await;
        t.ok(&format!("ANALYZE TABLE `{d}`.big")).await;
        env.set_limit_before(1);
        let sql = format!("DROP DATABASE `{d}`");
        let before = env.list(id).len();
        let first = t.run_backup(&sql, Choice::Auto).await.unwrap_err();
        let second = t.run_backup(&sql, Choice::AcceptLost).await.unwrap_err();
        let still = there(&t, d).await;
        let skipped = t.run_backup(&sql, Choice::Skip).await;
        env.set_limit_before(200);
        assert_eq!(first.code.as_deref(), Some("BACKUP_DECISION"), "{first:?}");
        let plan = &first.data.as_ref().unwrap()["backupPlan"];
        assert_eq!(plan["notBackedUp"][0]["names"], serde_json::json!([format!("{d}.hv")]), "{plan}");
        assert_eq!(second.code.as_deref(), Some("BACKUP_DECISION"), "{second:?}");
        let plan = &second.data.as_ref().unwrap()["backupPlan"];
        assert!(plan.get("notBackedUp").is_none() && plan["tooBig"] == true, "about the size alone: {plan}");
        assert!(still, "not run before the second answer");
        skipped.unwrap();
        assert!(!there(&t, d).await);
        assert_eq!(env.list(id).len(), before, "no backup chosen");
    })
    .await;
    // A database without them: nothing more in the plan, and dropped without a question, its
    // tables backed up first, as before.
    let other = format!("{db}_9");
    t.ok(&format!("CREATE DATABASE `{other}`")).await;
    t.ok(&format!("CREATE TABLE `{other}`.plain (id INT PRIMARY KEY, v VARCHAR(10))")).await;
    t.ok(&format!("INSERT INTO `{other}`.plain VALUES (1, 'a'), (2, 'b')")).await;
    let plans = env.plan(&t, &[format!("DROP DATABASE `{other}`")]).await;
    let before = env.list(id).len();
    let r = t.run_backup(&format!("DROP DATABASE `{other}`"), Choice::Auto).await;
    let gone = !there(&t, &other).await;
    t.ok(&format!("DROP DATABASE IF EXISTS `{other}`")).await;
    r.unwrap();
    assert!(gone);
    plain_backed_up(env, id, before);
    assert!(plans[0].not_backed_up.is_empty());
    assert!(serde_json::to_value(&plans[0]).unwrap().get("notBackedUp").is_none());
}

/// "Run SQL File" asks first. "Skip": the database stays. "Run Anyway (Other Tables Backed Up)":
/// the plain table is backed up as usual, the database goes, and the summary names what was lost.
async fn drop_in_a_file(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    let _lang = LANG.lock().await;
    i18n::set(Lang::Zh);
    doomed(&t, db, 2, async |d| {
        let sql = format!("DROP DATABASE `{d}`;\n");
        let (r, asked) = load_answering(env, id, db, &sql, Decision::Skip).await;
        let s = r.unwrap();
        assert_eq!((s.rows, s.skipped, asked.len()), (0, 1, 1), "{asked:?}");
        assert_eq!(asked[0].0.as_deref(), Some("BACKUP_DECISION"));
        let plan = &asked[0].1["backupPlan"];
        assert_eq!(plan["notBackedUp"][0]["names"], serde_json::json!([format!("{d}.hv")]), "{plan}");
        assert!(there(&t, d).await, "skipped");
        let before = env.list(id).len();
        let (r, asked) = load_answering(env, id, db, &sql, Decision::NoBackup).await;
        let s = r.unwrap();
        assert_eq!((s.rows, s.skipped, asked.len()), (1, 0, 1), "{asked:?}");
        assert!(!there(&t, d).await);
        plain_backed_up(env, id, before);
        let note = format!("第 1 条语句之前没有备份系统版本表 {d}.hv、序列 {d}.hs：DBCubby 还备份不了它们，删了就找不回来");
        assert!(s.notes.contains(&note), "{:?}", s.notes);
        assert!(!s.notes.iter().any(|n| n.contains("你选了不备份")), "the rest was backed up: {:?}", s.notes);
    })
    .await;
}

/// A scheduled script: set not to run what can't be backed up, it doesn't (the run fails, or,
/// going on after errors, the statement is skipped with its reason); otherwise it runs, the
/// plain table backed up, and the record names what was lost.
async fn drop_scheduled(env: &Env, id: &str, db: &str, var: &str) {
    save_password(env, id, var).await;
    let t = env.tab(id).await;
    let _lang = LANG.lock().await;
    i18n::set(Lang::Zh);
    doomed(&t, db, 3, async |d| {
        let sql = format!("DROP DATABASE `{d}`;\n");
        let why = format!("系统版本表 {d}.hv、序列 {d}.hs 备份不了，删了找不回来");
        let e = script_task(env, id, db, &sql, true, false).await.unwrap_err();
        assert!(e.message.contains(&why), "{e:?}");
        assert!(there(&t, d).await, "didn't run");
        let o = script_task(env, id, db, &sql, true, true).await.unwrap();
        assert!(o.notes.iter().any(|n| n.contains(&why)), "{:?}", o.notes);
        assert!(there(&t, d).await, "didn't run");
        let before = env.list(id).len();
        let o = script_task(env, id, db, &sql, false, false).await.unwrap();
        assert!(!there(&t, d).await);
        plain_backed_up(env, id, before);
        let note = format!("第 1 条语句之前没有备份系统版本表 {d}.hv、序列 {d}.hs：DBCubby 还备份不了它们，删了就找不回来");
        assert!(o.notes.contains(&note), "{:?}", o.notes);
    })
    .await;
}

/// A change to a system-versioned table or a sequence asks, saying which it is (not "a view"),
/// and nothing changes until answered.
async fn changes_to_them_ask(env: &Env, id: &str) {
    let t = env.tab(id).await;
    let versioned = |table: &str| Why::Versioned { table: table.into() };
    for (sql, why) in [
        ("ALTER TABLE vt ADD COLUMN extra INT", versioned("vt")),
        ("UPDATE vx SET v = 'z' WHERE id = 1", versioned("vx")),
        ("DELETE FROM vp", versioned("vp")),
        ("DROP TABLE vt", versioned("vt")),
        ("DROP TABLE s_unused", Why::Sequence { name: "s_unused".into() }),
    ] {

        let plans = env.plan(&t, &[sql.to_owned()]).await;
        assert_eq!(plans[0].why, Some(why.clone()), "{sql}");
        let e = t.run_backup(sql, Choice::Auto).await.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {e:?}");
        assert_eq!(e.data.as_ref().unwrap()["backupPlan"]["why"], serde_json::to_value(&why).unwrap(), "{sql}");
    }
    assert_eq!(table_type(&t, &t.rows("SELECT DATABASE()").await[0][0], "vt").await, "SYSTEM VERSIONED", "still there");
    assert_eq!(t.rows("SELECT count(*) FROM vp").await, [["2"]], "nothing deleted");
}

/// A database without system-versioned tables or sequences is dropped as before: its tables
/// backed up first, nothing asked (on MySQL, which has neither, too).
#[tokio::test]
async fn dropping_a_database_without_them_asks_nothing() {
    for var in ["TEST_MYSQL84_URL", SERVERS[0]] {
        own_db_on(var, "drop_plain", async |env, id, db| {
            let t = env.tab(id).await;
            let d = format!("{db}_p");
            for sql in [
                format!("CREATE DATABASE `{d}`"),
                format!("CREATE TABLE `{d}`.plain (id INT PRIMARY KEY, v VARCHAR(10))"),
                format!("INSERT INTO `{d}`.plain VALUES (1, 'a'), (2, 'b')"),
            ] {
                t.ok(&sql).await;
            }
            let before = env.list(id).len();
            let r = t.run_backup(&format!("DROP DATABASE `{d}`"), Choice::Auto).await;
            let gone = !there(&t, &d).await;
            t.ok(&format!("DROP DATABASE IF EXISTS `{d}`")).await;
            r.unwrap_or_else(|e| panic!("{var}: {e:?}"));
            assert!(gone, "{var}");
            plain_backed_up(env, id, before);
        })
        .await;
    }
}

#[tokio::test]
async fn system_versioned_tables_and_sequences_in_backups() {
    for var in SERVERS {
        own_db_on(var, "versioned_backup", async |env, id, db| {
            plain_snapshot_as_before(env, id).await;
            let t = env.tab(id).await;
            run_all(&t, FIXTURE).await;
            snapshot_says(env, id).await;
            drop_in_a_tab(env, id, db).await;
            drop_in_a_file(env, id, db).await;
            drop_scheduled(env, id, db, var).await;
            changes_to_them_ask(env, id).await;
        })
        .await;
    }
}

/// A backup of a plain table restored after that table was made system-versioned
/// (`ALTER TABLE h ADD SYSTEM VERSIONING`): the restore stops at it ("already exists") and the
/// system-versioned table keeps its rows and its history.
#[tokio::test]
async fn restoring_over_a_table_made_system_versioned_leaves_it_alone() {
    for var in SERVERS {
        own_db_on(var, "versioned_restore", async |env, id, db| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE h (id INT PRIMARY KEY, v VARCHAR(10))").await;
            t.ok("INSERT INTO h VALUES (1, 'old'), (2, 'old')").await;
            let e = backup_snapshot_now_in(&env.state, id).await.unwrap();
            for sql in ["ALTER TABLE h ADD SYSTEM VERSIONING", "UPDATE h SET v = 'changed'", "INSERT INTO h VALUES (3, 'added')"] {
                t.ok(sql).await;
            }
            let history = t.rows("SELECT count(*) FROM h FOR SYSTEM_TIME ALL").await;
            let err = db_client_lib::commands::backup::backup_restore_in(&env.state, &env.request(id, &e)).await.unwrap_err();
            assert_eq!(err.code.as_deref(), Some("1050 (42S01)"), "{err:?}");
            assert_eq!(t.rows("SELECT id, v FROM h ORDER BY id").await, [["1", "changed"], ["2", "changed"], ["3", "added"]]);
            assert_eq!(table_type(&t, db, "h").await, "SYSTEM VERSIONED");
            assert_eq!(t.rows("SELECT count(*) FROM h FOR SYSTEM_TIME ALL").await, history, "the history kept");
        })
        .await;
    }
}
