//! 1.15.2: strings with a backslash arrive as they are, whatever a backslash means in the session
//! (PostgreSQL `standard_conforming_strings`, MySQL `NO_BACKSLASH_ESCAPES`). Every way the app
//! writes strings is run between databases of both settings, and what arrived is read back: the
//! dump, the data export, a backup exported and restored, both syncs (run by the app, and their
//! scripts run as a file), the table designer and the grid.
//!
//! PostgreSQL: `TEST_PG_URL` (the setting is per database). MySQL: `TEST_MYSQL_URL` and
//! `TEST_MYSQL_ROOT_URL`; `TEST_MYSQL_NBE_URL` is a server of the test's own, as root, started with
//! `--sql-mode=…,NO_BACKSLASH_ESCAPES` (a global setting: never change it on a shared server).
#![allow(clippy::disallowed_methods)]

mod backup_common;

use std::sync::Arc;

use backup_common::{own_db, short, skipped, Env, Tab};
use db_client_lib::backup::before::Choice;
use db_client_lib::commands::backup::{backup_export_in, backup_snapshot_now_in};
use db_client_lib::commands::data_diff::{apply_in as data_apply, compare_in as data_compare, script_in as data_script, DataDiffs};
use db_client_lib::commands::design::{apply_with, load_in, PlanRequest};
use db_client_lib::commands::edit::save_with;
use db_client_lib::commands::schema_diff::{apply_in, compare_in, script_by_id, ApplyRequest, SchemaDiffs};
use db_client_lib::data_diff::plan::{DataOptions, TableOptions};
use db_client_lib::design::model::DefaultValue;
use db_client_lib::drivers::{AnyConnection, DbKind, RelationalConnection, TableRef};
use db_client_lib::edit::{CellValue, Change, EditValue, SetValue};
use db_client_lib::schema_diff::model::{DiffOptions, Selection, Side, Status};
use db_client_lib::store::config::ConnectionConfig;
use db_client_lib::transfer::dump::{self, Content, DumpRequest};
use db_client_lib::transfer::export::{self, Format, Output, Source};
use db_client_lib::transfer::job::Job;
use db_client_lib::transfer::sqlfile::{run, SqlFileRequest};
use db_client_lib::transfer::sqlgen::SqlOptions;
use db_client_lib::value::Cell;

const PG: DbKind = DbKind::Postgres;
const MY: DbKind = DbKind::Mysql;

const VALUES: [&str; 8] = [r"a\b", r"ends\", r"\'); DROP TABLE victim; -- x", "two\nlines\r\n", r"\\", "it's", r"\n", r"\\' OR 1=1 -- "];

/// A literal of the test's own, read the same in both settings.
fn s(kind: DbKind, v: &str) -> String {
    match kind {
        PG => format!("E'{}'", v.replace('\\', "\\\\").replace('\'', "\\'")),
        _ => format!("_utf8mb4 X'{}'", v.bytes().map(|b| format!("{b:02x}")).collect::<String>()),
    }
}

/// The session these tests prepare and read with, always in the common setting.
async fn plain(t: &Tab<'_>, kind: DbKind) {
    t.ok(if kind == PG { "SET standard_conforming_strings = on" } else { "SET SESSION sql_mode = 'STRICT_TRANS_TABLES'" }).await;
}

// (No backslash in the generated column: MySQL itself reads its stored text with the mode of
// whichever session opens the table first.)
async fn make(env: &Env, id: &str, kind: DbKind) {
    let t = env.tab(id).await;
    plain(&t, kind).await;
    let evil = VALUES[2];
    let fixture: Vec<String> = match kind {
        PG => vec![
            r"CREATE TYPE en AS ENUM (E'x\\y', 'z')".into(),
            r"CREATE TABLE t (k text PRIMARY KEY, v text DEFAULT E'a\\b\n''d\\', n int, b bytea, CONSTRAINT c CHECK (v <> E'k\\k'), CONSTRAINT r CHECK (k !~ E'^\\d+$'))".into(),
            format!("COMMENT ON TABLE t IS {}", s(kind, evil)),
            format!("COMMENT ON COLUMN t.v IS {}", s(kind, evil)),
            r"CREATE INDEX ix ON t ((replace(v, E'\\', '/')))".into(),
            r"CREATE VIEW w AS SELECT k, n, v || E'w\\w' AS x FROM t".into(),
        ],
        _ => vec![
            r"CREATE TABLE t (k varchar(60) COLLATE utf8mb4_bin PRIMARY KEY, v varchar(200) DEFAULT 'a\\b\n''d\\', n int, b varbinary(20), e enum('x\\y', 'z') DEFAULT 'x\\y', g varchar(90) GENERATED ALWAYS AS (concat(k, '/g')) STORED, CONSTRAINT c CHECK (v <> 'k\\k')) COMMENT '\\''); DROP TABLE victim; -- x'".into(),
            r"ALTER TABLE t MODIFY n int COMMENT '\\''); DROP TABLE victim; -- x'".into(),
            r"CREATE VIEW w AS SELECT k, n, concat(v, 'w\\w') AS x FROM t".into(),
        ],
    };
    for f in &fixture {
        t.ok(f).await;
    }
    fill(env, id, kind).await;
}

async fn fill(env: &Env, id: &str, kind: DbKind) {
    let t = env.tab(id).await;
    let bytes = if kind == PG { r"E'\\x5c27'" } else { "X'5c27'" };
    for (i, v) in VALUES.iter().enumerate() {
        t.ok(&format!("INSERT INTO t (k, v, n, b) VALUES ({0}, {0}, {i}, {bytes})", s(kind, v))).await;
    }
}

/// Rows by value, then (`all`) everything definitions say, by what they do where possible.
async fn digest(env: &Env, id: &str, kind: DbKind, all: bool) -> Vec<Vec<String>> {
    let t = env.tab(id).await;
    plain(&t, kind).await;
    let hex = if kind == PG { "encode(b, 'hex')" } else { "hex(b)" };
    let mut out = t.rows(&format!("SELECT n, k, v, {hex} FROM t ORDER BY n")).await;
    assert_eq!(t.rows("SELECT count(*) FROM victim").await, [["1"]], "nobody dropped it");
    if !all {
        return out;
    }
    t.ok("INSERT INTO t (k, n) VALUES ('new', 99)").await;
    out.extend(t.rows("SELECT k, n, x FROM w ORDER BY n").await);
    t.ok("DELETE FROM t WHERE n = 99").await;
    let no = t.run_backup(&format!("INSERT INTO t (k, v) VALUES ('x', {})", s(kind, r"k\k")), Choice::Skip).await;
    assert!(no.is_err(), "the CHECK holds");
    if kind == PG {
        out.extend(t.rows("SELECT obj_description('t'::regclass), col_description('t'::regclass, 2), pg_get_viewdef('w'::regclass)").await);
        out.extend(t.rows("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 't'::regclass AND contype = 'c' ORDER BY conname").await);
        out.extend(t.rows("SELECT pg_get_indexdef('ix'::regclass)").await);
    } else {
        out.extend(t.rows("SELECT TABLE_COMMENT FROM information_schema.TABLES WHERE TABLE_SCHEMA = database() AND TABLE_NAME = 't'").await);
        out.extend(t.rows("SELECT COLUMN_NAME, COLUMN_TYPE, COLUMN_DEFAULT, COLUMN_COMMENT, GENERATION_EXPRESSION FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = database() AND TABLE_NAME = 't' ORDER BY ORDINAL_POSITION").await);
    }
    out
}

async fn open(env: &Env, id: &str) -> Arc<dyn RelationalConnection> {
    match env.state.open_dedicated(id, None).await.unwrap() {
        AnyConnection::Relational(c) => c,
        _ => panic!("not relational"),
    }
}

async fn run_file(env: &Env, id: &str, kind: DbKind, path: &str) {
    let c = open(env, id).await;
    let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": path })).unwrap();
    let r = run(c.clone(), kind, &req, &Job::quiet()).await;
    let _ = c.close().await;
    r.unwrap_or_else(|e| panic!("{e:?}\n{}", std::fs::read_to_string(path).unwrap()));
}

struct Dbs<'a> {
    env: &'a Env,
    kind: DbKind,
    base: String,
    src: String,
    pw: Option<String>,
    /// What the databases made here have: `off` = PostgreSQL's `standard_conforming_strings`.
    off: bool,
    made: std::cell::RefCell<Vec<String>>,
}

impl Dbs<'_> {
    /// An empty database with a table `victim`: its connection and name.
    async fn fresh(&self) -> (String, String) {
        let name = format!("{}_t{}", self.base, self.made.borrow().len());
        let admin = self.env.tab(&self.src).await;
        admin.ok(&format!("CREATE DATABASE {name}")).await;
        self.made.borrow_mut().push(name.clone());
        if self.kind == PG && self.off {
            admin.ok(&format!("ALTER DATABASE {name} SET standard_conforming_strings = off")).await;
        }
        let cfg = self.env.state.store.get(&self.src).await.unwrap();
        let id = self.env.add(ConnectionConfig { id: String::new(), database: Some(name.clone()), ..cfg }, self.pw.clone()).await;
        let t = self.env.tab(&id).await;
        t.ok("CREATE TABLE victim (id int)").await;
        t.ok("INSERT INTO victim VALUES (7)").await;
        (id, name)
    }
    fn side(&self, id: &str, db: &str) -> Side {
        Side::live(id, db, (self.kind == PG).then_some("public"))
    }
    fn file(&self) -> String {
        self.env.dir.join(format!("{}.sql", short())).display().to_string()
    }
}

async fn between(d: &Dbs<'_>, src_db: &str) {
    let (env, kind) = (d.env, d.kind);
    let want = digest(env, &d.src, kind, true).await;
    let want_rows = digest(env, &d.src, kind, false).await;
    assert_eq!(want_rows.iter().map(|r| r[1].as_str()).collect::<Vec<_>>(), VALUES);

    // The dump of the database.
    let path = d.file();
    let c = open(env, &d.src).await;
    let req = DumpRequest {
        database: src_db.into(),
        schema: (kind == PG).then(|| "public".into()),
        tables: None,
        content: Content::Both,
        path: path.clone(),
        drop_existing: true,
        rows_per_insert: 100,
    };
    dump::run(c.clone(), kind, &req, &Job::quiet()).await.unwrap();
    let (to, _) = d.fresh().await;
    run_file(env, &to, kind, &path).await;
    assert_eq!(digest(env, &to, kind, true).await, want, "dump\n{}", std::fs::read_to_string(&path).unwrap());

    // The rows as INSERTs.
    let path = d.file();
    let out = Output {
        format: Format::Sql,
        path: path.clone(),
        csv: None,
        json: None,
        sql: Some(SqlOptions { dialect: kind, table: "t2".into(), rows_per_insert: 3, create_table: true }),
    };
    let sql = "SELECT k, v, n, b FROM t ORDER BY n".to_owned();
    export::run(c.clone(), kind, &Source::Query { sql }, &out, &Job::quiet()).await.unwrap();
    run_file(env, &to, kind, &path).await;
    let t = env.tab(&to).await;
    let same = if kind == PG { "IS NOT DISTINCT FROM" } else { "<=>" };
    let both = t.rows(&format!("SELECT count(*) FROM t JOIN t2 ON t2.k = t.k AND t2.v {same} t.v AND t2.b {same} t.b")).await;
    assert_eq!(both, [[VALUES.len().to_string()]], "data export\n{}", std::fs::read_to_string(&path).unwrap());
    drop(t);
    let _ = c.close().await;

    // A backup as a file. (It has no views.)
    let snap = backup_snapshot_now_in(&env.state, &d.src).await.unwrap();
    let path = d.file();
    backup_export_in(&env.state, &d.src, &snap.id, &path).await.unwrap();
    let (to, _) = d.fresh().await;
    let t = env.tab(&to).await;
    t.ok("DROP TABLE victim").await;
    run_file(env, &to, kind, &path).await;
    plain(&t, kind).await;
    t.ok(if kind == PG { r"CREATE VIEW w AS SELECT k, n, v || E'w\\w' AS x FROM t" } else { r"CREATE VIEW w AS SELECT k, n, concat(v, 'w\\w') AS x FROM t" }).await;
    assert_eq!(digest(env, &to, kind, true).await, want, "backup file\n{}", std::fs::read_to_string(&path).unwrap());

    // Structure, then rows: run by the app in one database, as files in another.
    let (schemas, datas) = (SchemaDiffs::default(), DataDiffs::new(env.dir.join(short())));
    for by_app in [true, false] {
        let (to, name) = d.fresh().await;
        let (a, b) = (d.side(&d.src, src_db), d.side(&to, &name));
        let r = compare_in(&env.state, &schemas, a.clone(), b.clone(), DiffOptions::default(), Vec::new()).await.unwrap();
        let sel = Selection { objects: r.objects.iter().filter(|o| o.status == Status::OnlySource).map(|o| o.key.clone()).collect(), ..Default::default() };
        let script = script_by_id(&env.state, &schemas, &r.id, &sel).await.unwrap();
        assert!(script.errors.is_empty(), "{:?}", script.errors);
        if by_app {
            let out = apply_in(&env.state, &schemas, ApplyRequest { id: r.id.clone(), selection: sel, confirm: None }).await.unwrap();
            assert!(out.outcome.ok, "{:?}\n{}", out.outcome.error, script.text);
            let left: Vec<String> = out.after.unwrap().objects.iter().filter(|o| !matches!(o.status, Status::Same | Status::OnlyTarget)).map(|o| o.name.clone()).collect();
            assert!(left.is_empty(), "still different: {left:?}");
        } else {
            let path = d.file();
            std::fs::write(&path, &script.text).unwrap();
            run_file(env, &to, kind, &path).await;
        }
        let options = DataOptions { tables: vec![TableOptions { name: "t".into(), ..Default::default() }], trim_trailing: false };
        let r = data_compare(&env.state, &datas, a, b, options, &Job::quiet()).await.unwrap();
        let script = data_script(&env.state, &datas, &r.id).await.unwrap();
        if by_app {
            let out = data_apply(&env.state, &datas, &r.id, None, &Job::quiet()).await.unwrap();
            assert!(out.outcome.ok, "{:?}", out.outcome);
        } else {
            run_file(env, &to, kind, &script.path).await;
        }
        assert_eq!(digest(env, &to, kind, true).await, want, "sync, by the app: {by_app}");
    }
}

/// Backups and what changes a table in place, in a database of one setting.
async fn within(env: &Env, id: &str, kind: DbKind, db: &str) {
    let want = digest(env, id, kind, true).await;
    let t = env.tab(id).await;
    let at = |n: &str| TableRef { database: db.into(), schema: (kind == PG).then(|| "public".into()), name: n.into() };

    // The table gone, the table changed, and the backup as a new table.
    t.ok(if kind == PG { "DROP VIEW w" } else { "SELECT 1" }).await;
    t.run_backup("DROP TABLE t", Choice::Auto).await.unwrap();
    let dropped = env.last(id);
    env.restore(&env.request(id, &dropped)).await;
    if kind == PG {
        t.ok(r"CREATE VIEW w AS SELECT k, n, v || E'w\\w' AS x FROM t").await;
    }
    assert_eq!(digest(env, id, kind, true).await, want, "restored after DROP");
    t.run_backup("UPDATE t SET v = 'changed'", Choice::Auto).await.unwrap();
    let updated = env.last(id);
    let p = env.preview(&env.request(id, &updated)).await;
    assert_eq!(p.tables[0].changed_rows, Some(VALUES.len() as u64), "{:?}", p.tables[0]);
    env.restore(&env.request(id, &updated)).await;
    assert_eq!(digest(env, id, kind, true).await, want, "restored after UPDATE");
    let mut req = env.request(id, &dropped);
    req.as_new = true;
    let made = env.restore(&req).await.tables[0].new_name.clone().unwrap();
    let q = if kind == PG { format!("\"{made}\"") } else { format!("`{made}`") };
    let r = env.tab(id).await;
    plain(&r, kind).await;
    r.ok(&format!("INSERT INTO {q} (k, n) VALUES ('new', 99)")).await;
    r.ok("INSERT INTO t (k, n) VALUES ('new', 99)").await;
    assert_eq!(r.rows(&format!("SELECT count(*) FROM t JOIN {q} x ON x.k = t.k AND x.v = t.v")).await, [["9"]], "as a new table, its default too");
    r.ok("DELETE FROM t WHERE n = 99").await;

    // A statement and the grid, naming rows by such values: each is in its backup.
    for (i, v) in VALUES.iter().enumerate() {
        t.run_backup(&format!("DELETE FROM t WHERE k = {}", s(kind, v)), Choice::Auto).await.unwrap_or_else(|e| panic!("{v:?}: {e}"));
        env.restore(&env.request(id, &env.last(id))).await;
        let key = vec![CellValue { column: "k".into(), value: Cell::Text((*v).into()) }];
        let set = vec![SetValue { column: "v".into(), value: EditValue::Text(format!("{v}{i}")) }];
        let change = [Change::Update { key, old: vec![], set }];
        save_with(&env.state, &t.sid, &at("t"), &change, false, None, Choice::Auto).await.unwrap_or_else(|e| panic!("{v:?}: {e} {:?}", e.code));
        assert_eq!(r.rows(&format!("SELECT v FROM t WHERE n = {i}")).await, [[format!("{v}{i}")]]);
        let e = env.last(id);
        assert_eq!(e.tables[0].rows, 1, "{v:?}");
        env.restore(&env.request(id, &e)).await;
    }
    assert_eq!(digest(env, id, kind, true).await, want, "restored one by one");

    // The session is as it was: the user's own strings mean what they meant.
    let mode = if kind == PG { "SHOW standard_conforming_strings" } else { "SELECT @@SESSION.sql_mode" };
    assert_eq!(t.rows(mode).await, env.tab(id).await.rows(mode).await);

    // The designer: a default.
    let loaded = load_in(&env.state, &t.sid, &at("t")).await.unwrap().loaded.design;
    let mut edited = loaded.clone();
    let n = edited.columns.iter().position(|c| c.name == "v").unwrap();
    edited.columns[n].default = Some(DefaultValue::Value(VALUES[2].into()));
    let req = PlanRequest { table: at("t"), original: Some(loaded), edited, using: Default::default(), rows: None };
    let saved = apply_with(&env.state, &t.sid, &req, Choice::Skip).await.unwrap();
    assert!(saved.outcome.ok, "{:?}", saved.outcome);
    r.ok("INSERT INTO t (k, n) VALUES ('new', 99)").await;
    assert_eq!(r.rows("SELECT v FROM t WHERE n = 99").await, [[VALUES[2]]]);
    r.ok("DELETE FROM t WHERE n = 99").await;
    assert_eq!(t.rows(mode).await, env.tab(id).await.rows(mode).await);
}

async fn victim(env: &Env, id: &str) {
    let t = env.tab(id).await;
    t.ok("CREATE TABLE victim (id int)").await;
    t.ok("INSERT INTO victim VALUES (7)").await;
}

async fn cleaned(d: &Dbs<'_>, body: impl std::future::Future<Output = ()>) {
    use futures_util::FutureExt;
    let r = std::panic::AssertUnwindSafe(body).catch_unwind().await;
    let admin = d.env.tab(&d.src).await;
    let made = d.made.borrow().clone();
    for n in &made {
        admin.ok(&format!("DROP DATABASE {n}{}", if d.kind == PG { " WITH (FORCE)" } else { "" })).await;
    }
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

/// The stack of the threads these tests run on (1.17.0). Windows' test threads have 2 MiB, which a debug build
/// of these paths needs about all of, run alone (and more when the other tests run beside it):
/// 1.16.0 already stopped there now and then ("has overflowed its stack"). Release builds need
/// much less ([`stack_margin`]).
const BIG_STACK: usize = 8 << 20;

/// Runs the future `body` makes on a thread of its own with `stack` bytes of stack. The future is
/// on the heap, as a Tauri command's task is; a panic in it is this test's.
fn on_stack<F: std::future::Future<Output = ()>>(stack: usize, body: impl FnOnce() -> F + Send + 'static) {
    let t = std::thread::Builder::new().stack_size(stack).spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(Box::pin(body()));
    });
    if let Err(p) = t.unwrap().join() {
        std::panic::resume_unwind(p);
    }
}

async fn postgres_on(env: &Env, id: &str, db: &str, src_off: bool) {
    env.tab(id).await.ok(&format!("ALTER DATABASE {db} SET standard_conforming_strings = {}", if src_off { "off" } else { "on" })).await;
    victim(env, id).await;
    make(env, id, PG).await;
    let pw = backup_common::pg_from_env().and_then(|x| x.1);
    for off in [false, true] {
        eprintln!("standard_conforming_strings off: {src_off} → {off}");
        let d = Dbs { env, kind: PG, base: format!("{db}_{off}"), src: id.into(), pw: pw.clone(), off, made: Default::default() };
        cleaned(&d, between(&d, db)).await;
    }
    within(env, id, PG, db).await;
}

#[test]
fn postgres() {
    on_stack(BIG_STACK, || async {
        for src_off in [false, true] {
            own_db(PG, "plain_strings", async |env, id, db| postgres_on(env, id, db, src_off).await).await;
        }
    });
}

async fn mysql_on(env: &Env, id: &str, db: &str, pw: Option<String>) {
    victim(env, id).await;
    make(env, id, MY).await;
    let d = Dbs { env, kind: MY, base: db.to_owned(), src: id.into(), pw, off: false, made: Default::default() };
    cleaned(&d, between(&d, db)).await;
    within(env, id, MY, db).await;
}

fn root_password() -> Option<String> {
    mysql_async::Opts::from_url(&std::env::var("TEST_MYSQL_ROOT_URL").unwrap()).unwrap().pass().map(str::to_owned)
}

#[test]
fn mysql() {
    on_stack(BIG_STACK, || own_db(MY, "plain_strings", async |env, id, db| mysql_on(env, id, db, root_password()).await));
}

#[test]
fn mysql_without_backslash_escapes() {
    on_stack(BIG_STACK, || async {
        let Ok(url) = std::env::var("TEST_MYSQL_NBE_URL") else { return skipped("mysql_without_backslash_escapes", "TEST_MYSQL_NBE_URL not set") };
        let o = mysql_async::Opts::from_url(&url).unwrap();
        let env = Env::new();
        let db = format!("n115_own_{}", short());
        let mut cfg = backup_common::config(MY);
        cfg.host = Some(o.ip_or_hostname().to_owned());
        cfg.port = Some(o.tcp_port());
        cfg.user = o.user().map(str::to_owned);
        let pw = o.pass().map(str::to_owned);
        let admin = env.add(cfg.clone(), pw.clone()).await;
        let t = env.tab(&admin).await;
        assert!(t.rows("SELECT @@GLOBAL.sql_mode").await[0][0].contains("NO_BACKSLASH_ESCAPES"));
        t.ok(&format!("CREATE DATABASE {db}")).await;
        let id = env.add(ConnectionConfig { id: String::new(), database: Some(db.clone()), ..cfg }, pw.clone()).await;
        mysql_on(&env, &id, &db, pw).await;
        t.ok(&format!("DROP DATABASE {db}")).await;
    });
}

/// JSON as deep as it is read: the data compare's normal form takes 512 levels (the app's
/// limit, data_diff/json.rs), MySQL stores 100 at most. Through a change and its
/// restore, a dump run in another database, and the data compare of the two with one row
/// different, applied.
async fn deep_json(env: &Env, id: &str, kind: DbKind, db: &str, pw: Option<String>) {
    let levels = if kind == PG { 512 } else { 100 };
    let doc = |n: u8| format!("{}{n}{}", "[".repeat(levels), "]".repeat(levels));
    let t = env.tab(id).await;
    t.ok("CREATE TABLE j (id int PRIMARY KEY, d json)").await;
    t.ok(&format!("INSERT INTO j VALUES (1, '{}'), (2, '{}')", doc(1), doc(1))).await;
    t.run_backup(&format!("UPDATE j SET d = '{}' WHERE id = 2", doc(2)), Choice::Auto).await.unwrap();
    env.restore(&env.request(id, &env.last(id))).await;
    let want = j_rows(env, id).await;
    assert_eq!(want.len(), 2);
    assert!(want.iter().all(|r| r[1].replace(' ', "") == doc(1)), "restored");

    let d = Dbs { env, kind, base: format!("{db}_j"), src: id.into(), pw, off: false, made: Default::default() };
    cleaned(&d, async {
        let path = d.file();
        let c = open(env, id).await;
        let req = DumpRequest {
            database: db.into(),
            schema: (kind == PG).then(|| "public".into()),
            tables: Some(vec!["j".into()]),
            content: Content::Both,
            path: path.clone(),
            drop_existing: true,
            rows_per_insert: 100,
        };
        dump::run(c.clone(), kind, &req, &Job::quiet()).await.unwrap();
        let _ = c.close().await;
        let (to, name) = d.fresh().await;
        run_file(env, &to, kind, &path).await;
        env.tab(&to).await.ok(&format!("UPDATE j SET d = '{}' WHERE id = 1", doc(2))).await;
        let datas = DataDiffs::new(env.dir.join(short()));
        let options = DataOptions { tables: vec![TableOptions { name: "j".into(), ..Default::default() }], trim_trailing: false };
        let r = data_compare(&env.state, &datas, d.side(id, db), d.side(&to, &name), options, &Job::quiet()).await.unwrap();
        let c = &r.tables[0].counts;
        assert_eq!((c.different, c.same), (1, 1), "{:?}", r.tables[0]);
        let out = data_apply(&env.state, &datas, &r.id, None, &Job::quiet()).await.unwrap();
        assert!(out.outcome.ok, "{:?}", out.outcome);
        assert_eq!(j_rows(env, &to).await, want, "applied");
    })
    .await;
}

async fn j_rows(env: &Env, id: &str) -> Vec<Vec<String>> {
    env.tab(id).await.rows("SELECT id, d FROM j ORDER BY id").await
}

/// How much stack these paths take (1.17.0): [`postgres`]'s and [`mysql`]'s, and [`deep_json`].
/// The thread gets `DBC_STACK_KIB` (2048: the app's tokio worker threads, where Tauri runs a
/// command's task); a size too small ends the process ("has overflowed its stack"). Run once
/// per size, in a release build:
/// `DBC_STACK_KIB=512 cargo test --release --test plain_strings stack_margin -- --ignored`.
#[test]
#[ignore = "measures the stack: DBC_STACK_KIB, release build"]
fn stack_margin() {
    let kib: usize = std::env::var("DBC_STACK_KIB").ok().and_then(|v| v.parse().ok()).unwrap_or(2048);
    on_stack(kib << 10, || async {
        own_db(PG, "stack_margin", async |env, id, db| {
            postgres_on(env, id, db, true).await;
            deep_json(env, id, PG, db, backup_common::pg_from_env().and_then(|x| x.1)).await;
        })
        .await;
        own_db(MY, "stack_margin", async |env, id, db| {
            mysql_on(env, id, db, root_password()).await;
            deep_json(env, id, MY, db, root_password()).await;
        })
        .await;
    });
    println!("stack {kib} KiB: ok");
}

/// Every setting the app needs for a moment is local to a transaction there.
#[test]
fn postgres_behind_a_transaction_pool() {
    on_stack(BIG_STACK, || async {
        let Some(url) = std::env::var("TEST_PGBOUNCER_URL").ok().filter(|u| !u.is_empty()) else {
            return skipped("postgres_behind_a_transaction_pool", "TEST_PGBOUNCER_URL not set");
        };
        own_db(PG, "plain_strings", async |env, id, db| {
            env.tab(id).await.ok(&format!("ALTER DATABASE {db} SET standard_conforming_strings = off")).await;
            victim(env, id).await;
            make(env, id, PG).await;
            let want = digest(env, id, PG, true).await;
            let (pool, pw) = backup_common::pg_from(&url).unwrap();
            let pooled = |db: &str| ConnectionConfig { id: String::new(), database: Some(db.into()), transaction_pool: Some(true), ..pool.clone() };
            let p = env.add(pooled(db), pw.clone()).await;
            let direct = backup_common::pg_from_env().and_then(|x| x.1);
            let d = Dbs { env, kind: PG, base: db.into(), src: id.into(), pw: direct, off: true, made: Default::default() };
            cleaned(&d, async {
                let path = d.file();
                let c = open(env, &p).await;
                let req = DumpRequest { database: db.into(), schema: Some("public".into()), tables: None, content: Content::Both, path: path.clone(), drop_existing: true, rows_per_insert: 100 };
                dump::run(c.clone(), PG, &req, &Job::quiet()).await.unwrap();
                let _ = c.close().await;
                let (to, _) = d.fresh().await;
                run_file(env, &to, PG, &path).await;
                assert_eq!(digest(env, &to, PG, true).await, want, "dump");

                let (to, name) = d.fresh().await;
                let pto = env.add(pooled(&name), pw.clone()).await;
                let schemas = SchemaDiffs::default();
                let r = compare_in(&env.state, &schemas, d.side(&p, db), d.side(&pto, &name), DiffOptions::default(), Vec::new()).await.unwrap();
                let sel = Selection { objects: r.objects.iter().filter(|o| o.status == Status::OnlySource).map(|o| o.key.clone()).collect(), ..Default::default() };
                let out = apply_in(&env.state, &schemas, ApplyRequest { id: r.id.clone(), selection: sel, confirm: None }).await.unwrap();
                assert!(out.outcome.ok, "{:?}", out.outcome.error);
                fill(env, &to, PG).await;
                assert_eq!(digest(env, &to, PG, true).await, want, "structure sync");

                let snap = backup_snapshot_now_in(&env.state, &p).await.unwrap();
                let t = env.tab(id).await;
                for sql in ["DROP VIEW w; DROP TABLE t", "UPDATE t SET v = 'changed', n = 5"] {
                    t.ok(sql).await;
                    env.restore(&env.request(&p, &snap)).await;
                    assert_eq!(digest(env, id, PG, true).await, want, "restored after {sql}");
                }
                let mut req = env.request(&p, &snap);
                req.as_new = true;
                req.tables = vec!["public.t".into()];
                let made = env.restore(&req).await.tables[0].new_name.clone().unwrap();
                let r = env.tab(id).await;
                plain(&r, PG).await;
                r.ok(&format!("INSERT INTO \"{made}\" (k, n) VALUES ('new', 99)")).await;
                assert_eq!(r.rows(&format!("SELECT v FROM \"{made}\" WHERE n = 99")).await, [["a\\b\n'd\\"]]);
                // Nothing is left behind for whoever gets the server's session next.
                for _ in 0..8 {
                    assert_eq!(env.tab(&p).await.rows("SHOW standard_conforming_strings").await, [["off"]]);
                }
            })
            .await;
        })
        .await;
    });
}

/// A backup 1.15.1 made where the setting is off (`DBC_OLD_STRINGS`, its data directory): its
/// definitions are written for that setting, and restore as they were.
#[tokio::test]
#[ignore = "needs DBC_OLD_STRINGS, written by 1.15.1's own code"]
async fn a_backup_made_by_1_15_1() {
    let from = std::path::PathBuf::from(std::env::var("DBC_OLD_STRINGS").unwrap());
    let then: serde_json::Value = serde_json::from_slice(&std::fs::read(from.join("then.json")).unwrap()).unwrap();
    let old = std::mem::ManuallyDrop::new(Env::at(from));
    let e = old.state.backups.store.find(then["id"].as_str().unwrap(), then["entry"].as_str().unwrap()).unwrap();
    own_db(PG, "a_backup_made_by_1_15_1", async |env, id, db| {
        env.tab(id).await.ok(&format!("ALTER DATABASE {db} SET standard_conforming_strings = off")).await;
        let cfg = env.state.store.get(id).await.unwrap();
        let to = old.add(ConnectionConfig { id: String::new(), ..cfg }, backup_common::pg_from_env().and_then(|x| x.1)).await;
        let t = old.tab(&to).await;
        for (what, sql) in [("a new table", "SELECT 1"), ("a dropped one", "DROP VIEW w; DROP TABLE t"), ("a changed default and rows", r"ALTER TABLE t ALTER v SET DEFAULT 'x'; UPDATE t SET v = 'y'")] {
            t.ok(sql).await;
            let mut req = old.request(&to, &e);
            req.database = Some(db.into());
            req.confirm = old.preview(&req).await.confirm_name;
            old.restore(&req).await;
            assert_eq!(serde_json::to_value(digest(&old, &to, PG, true).await).unwrap(), then["digest"], "{what}");
        }
    })
    .await;
}

/// Writes what [`a_backup_made_by_1_15_1`] reads (run in a copy of the 1.15.1 tree).
#[tokio::test]
#[ignore = "writes DBC_OLD_STRINGS"]
async fn write_old_backup() {
    let to = std::path::PathBuf::from(std::env::var("DBC_OLD_STRINGS").unwrap());
    own_db(PG, "write_old_backup", async |env, id, db| {
        env.tab(id).await.ok(&format!("ALTER DATABASE {db} SET standard_conforming_strings = off")).await;
        victim(env, id).await;
        make(env, id, PG).await;
        let want = digest(env, id, PG, true).await;
        let e = backup_snapshot_now_in(&env.state, id).await.unwrap();
        assert!(std::process::Command::new("cp").arg("-Rp").arg(&env.dir).arg(&to).status().unwrap().success());
        std::fs::write(to.join("then.json"), serde_json::json!({ "id": id, "entry": e.id, "digest": want }).to_string()).unwrap();
    })
    .await;
}
