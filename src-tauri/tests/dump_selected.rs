//! SQL export of selected tables and of partitioned tables (1.15.1): a selected table that isn't
//! in the file is never a success without a word, and the file of a schema with foreign keys to a
//! partitioned table loads; the rows of a table others inherit from are written once; rows an
//! account reads through row-level security are said to be perhaps not all.
//! Needs `TEST_PG_URL`, `TEST_MYSQL_URL` and `TEST_MYSQL_ROOT_URL`.

mod backup_common;

use std::collections::BTreeMap;
use std::sync::Arc;

use backup_common::*;
use db_client_lib::drivers::{AnyConnection, DbKind, RelationalConnection};
use db_client_lib::error::DbResult;
use db_client_lib::schedule::files::Retention;
use db_client_lib::schedule::model::{Action, OutputSpec, Task};
use db_client_lib::schedule::plan::Schedule;
use db_client_lib::schedule::run::{self, Outcome, RunCtx};
use db_client_lib::schedule::time::LocalTz;
use db_client_lib::store::config::ConnectionConfig;
use db_client_lib::transfer::dump::{self, Content, DumpRequest};
use db_client_lib::transfer::job::{Job, Summary};
use db_client_lib::transfer::sqlfile::{self, SqlFileRequest};

async fn open(env: &Env, id: &str, db: Option<&str>) -> Arc<dyn RelationalConnection> {
    match env.state.open_dedicated(id, db).await.unwrap() {
        AnyConnection::Relational(c) => c,
        _ => panic!("not relational"),
    }
}

fn request(env: &Env, kind: DbKind, db: &str, tables: Option<&[&str]>) -> DumpRequest {
    DumpRequest {
        database: db.into(),
        schema: (kind == DbKind::Postgres).then(|| "public".into()),
        tables: tables.map(|t| t.iter().map(|t| (*t).to_owned()).collect()),
        content: Content::Both,
        path: env.dir.join(format!("{}.sql", short())).display().to_string(),
        drop_existing: false,
        rows_per_insert: 100,
    }
}

/// The export of the dialog: what it said and the file, none when it failed.
async fn by_hand(env: &Env, id: &str, kind: DbKind, db: &str, tables: &[&str]) -> (DbResult<Summary>, Option<String>) {
    let c = open(env, id, (kind != DbKind::Sqlite).then_some(db)).await;
    let req = request(env, kind, db, Some(tables));
    let r = dump::run(c.clone(), kind, &req, &Job::quiet()).await;
    let _ = c.close().await;
    (r, std::fs::read_to_string(&req.path).ok())
}

async fn scheduled(env: &Env, id: &str, kind: DbKind, db: &str, tables: &[&str]) -> (DbResult<Outcome>, Option<String>) {
    let pw = match kind {
        DbKind::Postgres => pg_from_env().unwrap().1,
        DbKind::Mysql => mysql_async::Opts::from_url(&std::env::var("TEST_MYSQL_ROOT_URL").unwrap()).unwrap().pass().map(str::to_owned),
        _ => None,
    };
    scheduled_as(env, id, kind, db, Some(tables), pw).await
}

/// [`scheduled`] with the password `pw`; `tables` none: the whole database (schema).
async fn scheduled_as(env: &Env, id: &str, kind: DbKind, db: &str, tables: Option<&[&str]>, pw: Option<String>) -> (DbResult<Outcome>, Option<String>) {
    // A run in the background can't ask for the password: it has to be a saved one.
    let cfg = env.state.store.get(id).await.unwrap();
    if let Some(pw) = pw {
        env.state.secrets.set_password(id, &pw).unwrap();
    }
    env.state.store.upsert(ConnectionConfig { save_password: true, ..cfg }).await.unwrap();
    let out = env.dir.join(format!("out_{}", short()));
    std::fs::create_dir_all(&out).unwrap();
    let task = Task {
        id: "t".into(),
        name: "nightly".into(),
        enabled: true,
        conn_id: id.into(),
        action: Action::Backup {
            database: db.into(),
            schema: (kind == DbKind::Postgres).then(|| "public".into()),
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
    if r.is_err() {
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0, "a failed run leaves no file");
    }
    (r, text)
}

async fn run_all(t: &Tab<'_>, sql: &str) {
    for s in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        t.ok(s).await;
    }
}

/// Two levels: m → m_a (→ m_a_1, m_a_2), m_b; and a table of no family.
const FAMILY: &str = "\
    CREATE TABLE m (id int, k int, v text, PRIMARY KEY (id, k)) PARTITION BY RANGE (id);\
    CREATE TABLE m_a PARTITION OF m FOR VALUES FROM (0) TO (100) PARTITION BY LIST (k);\
    CREATE TABLE m_a_1 PARTITION OF m_a FOR VALUES IN (1);\
    CREATE TABLE m_a_2 PARTITION OF m_a FOR VALUES IN (2);\
    CREATE TABLE m_b PARTITION OF m FOR VALUES FROM (100) TO (200);\
    INSERT INTO m VALUES (1, 1, 'row-one'), (2, 2, 'row-two'), (101, 1, 'row-three');\
    CREATE TABLE plain (id int PRIMARY KEY, v text);\
    INSERT INTO plain VALUES (1, 'row-plain')";

fn has_all_rows(text: &str) {
    for v in ["row-one", "row-two", "row-three"] {
        assert_eq!(text.matches(v).count(), 1, "{v} once in\n{text}");
    }
}

#[tokio::test]
async fn postgres_partitions_on_their_own_are_refused() {
    own_db(DbKind::Postgres, "partitions_on_their_own", async |env, id, db| {
        let t = env.tab(id).await;
        run_all(&t, FAMILY).await;
        let k = DbKind::Postgres;
        for tables in [&["m_a_1"][..], &["m_a"], &["plain", "m_b"], &["m_a", "m_a_1", "m_a_2"]] {
            let (hand, file) = by_hand(env, id, k, db, tables).await;
            let (sched, _) = scheduled(env, id, k, db, tables).await;
            let Err(hand) = hand else { panic!("{tables:?} by hand: {file:?}") };
            let Err(sched) = sched else { panic!("{tables:?} scheduled") };
            assert!(file.is_none());
            for e in [hand.message, sched.message] {
                for p in tables.iter().filter(|t| **t != "plain") {
                    assert!(e.contains(p), "{e}");
                }
                assert!(e.ends_with("父表：m"), "says which one to select: {e}");
                assert!(!e.contains("plain"), "{e}");
            }
        }
    })
    .await;
}

#[tokio::test]
async fn postgres_partitions_with_their_parent_are_exported() {
    own_db(DbKind::Postgres, "partitions_with_their_parent", async |env, id, db| {
        let t = env.tab(id).await;
        run_all(&t, FAMILY).await;
        let k = DbKind::Postgres;
        // As the dialog has them ticked at first, and without the level between.
        for tables in [&["m", "m_a", "m_a_1", "m_a_2", "m_b"][..], &["m_a_2", "m"]] {
            let (r, file) = by_hand(env, id, k, db, tables).await;
            let r = r.unwrap();
            assert_eq!((r.rows, r.notes), (3, vec![]), "{tables:?}");
            has_all_rows(&file.unwrap());
            let (r, file) = scheduled(env, id, k, db, tables).await;
            let r = r.unwrap();
            assert_eq!((r.rows, r.notes), (Some(3), vec![]), "{tables:?}");
            has_all_rows(&file.unwrap());
        }
    })
    .await;
}

/// The table the user drops or renames after choosing it: by hand an error, a scheduled export
/// (which went on without it until 1.15.0, and said nothing) goes on and says so.
async fn gone(kind: DbKind, name: &str) {
    own_db(kind, name, async |env, id, db| {
        let db = if kind == DbKind::Sqlite { "main" } else { db };
        let t = env.tab(id).await;
        run_all(&t, "CREATE TABLE kept (id int PRIMARY KEY, v varchar(20)); INSERT INTO kept VALUES (1, 'row-kept'); CREATE VIEW seen AS SELECT id FROM kept").await;
        let (r, file) = by_hand(env, id, kind, db, &["kept", "dropped", "seen"]).await;
        let Err(e) = r else { panic!("by hand: {file:?}") };
        assert!(e.message.contains("dropped") && e.message.contains("seen") && !e.message.contains("kept"), "{}", e.message);
        assert!(file.is_none());
        let (r, file) = by_hand(env, id, kind, db, &["kept"]).await;
        assert_eq!(r.unwrap().notes, Vec::<String>::new());
        assert!(file.unwrap().contains("row-kept"));

        let (r, file) = scheduled(env, id, kind, db, &["kept", "dropped", "seen"]).await;
        let r = r.unwrap();
        assert_eq!(r.rows, Some(1));
        assert!(file.unwrap().contains("row-kept"));
        assert_eq!(r.notes.len(), 1, "{:?}", r.notes);
        assert!(r.notes[0].contains("dropped") && r.notes[0].contains("seen") && !r.notes[0].contains("kept"), "{:?}", r.notes);
        let (r, _) = scheduled(env, id, kind, db, &["kept"]).await;
        assert_eq!(r.unwrap().notes, Vec::<String>::new());
    })
    .await;
}

#[tokio::test]
async fn postgres_selected_table_is_gone() {
    gone(DbKind::Postgres, "postgres_gone").await;
}

#[tokio::test]
async fn mysql_selected_table_is_gone() {
    gone(DbKind::Mysql, "mysql_gone").await;
}

#[tokio::test]
async fn sqlite_selected_table_is_gone() {
    gone(DbKind::Sqlite, "sqlite_gone").await;
}

type State = BTreeMap<String, Vec<String>>;

async fn tables_and_keys(t: &Tab<'_>) -> State {
    let mut out = BTreeMap::new();
    for r in t.rows("SELECT relname FROM pg_class WHERE relkind IN ('r', 'p') AND NOT relispartition AND relnamespace = 'public'::regnamespace").await {
        let mut rows: Vec<String> = t.rows(&format!("SELECT to_jsonb(x)::text FROM {} x", r[0])).await.into_iter().map(|r| r.join("|")).collect();
        rows.sort();
        out.insert(r[0].clone(), rows);
    }
    let mut keys: Vec<String> = t
        .rows("SELECT k.conrelid::regclass, k.conname, pg_get_constraintdef(k.oid) FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid WHERE NOT c.relispartition AND k.conparentid = 0 AND c.relnamespace = 'public'::regnamespace")
        .await
        .into_iter()
        .map(|r| r.join("|"))
        .collect();
    keys.sort();
    out.insert("constraints".into(), keys);
    out
}

const POINTING: &str = "\
    CREATE TABLE line (id int PRIMARY KEY, m_id int, m_k int, CONSTRAINT line_m FOREIGN KEY (m_id, m_k) REFERENCES m (id, k) ON DELETE CASCADE);\
    INSERT INTO line VALUES (1, 1, 1), (2, 101, 1);\
    ALTER TABLE m ADD COLUMN up_id int, ADD COLUMN up_k int;\
    ALTER TABLE m ADD CONSTRAINT m_up FOREIGN KEY (up_id, up_k) REFERENCES m (id, k);\
    UPDATE m SET up_id = 1, up_k = 1 WHERE id = 2";

#[tokio::test]
async fn postgres_keys_to_a_partitioned_table_load() {
    own_db(DbKind::Postgres, "keys_to_a_partitioned_table", async |env, id, db| {
        let t = env.tab(id).await;
        run_all(&t, FAMILY).await;
        run_all(&t, POINTING).await;
        let was = tables_and_keys(&t).await;
        let c = open(env, id, Some(db)).await;
        let req = request(env, DbKind::Postgres, db, None);
        dump::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await.unwrap();
        let _ = c.close().await;
        // Into the same database, emptied.
        t.ok("DROP SCHEMA public CASCADE").await;
        t.ok("CREATE SCHEMA public").await;
        let c = open(env, id, Some(db)).await;
        let r = sqlfile::run(c.clone(), DbKind::Postgres, &SqlFileRequest { path: req.path.clone(), encoding: None, skip_errors: false, ask_encoding: false }, &Job::quiet()).await;
        let text = std::fs::read_to_string(&req.path).unwrap();
        r.unwrap_or_else(|e| panic!("{e:?}\n{text}"));
        let _ = c.close().await;
        assert_eq!(tables_and_keys(&t).await, was);
        assert_eq!(text.matches("FOREIGN KEY").count(), 2, "{text}");
    })
    .await;
}

/// Plain inheritance (not partitions): a child's rows are also rows of its parent, as a query
/// sees them.
const INHERITED: &str = "\
    CREATE TABLE city (id int PRIMARY KEY, name text);\
    CREATE TABLE capital (state text) INHERITS (city);\
    CREATE TABLE village (people int) INHERITS (city);\
    INSERT INTO city VALUES (1, 'row-city');\
    INSERT INTO capital VALUES (2, 'row-capital', 'S');\
    INSERT INTO village VALUES (3, 'row-village-a', 10), (4, 'row-village-b', 20)";

async fn own_rows(t: &Tab<'_>) -> Vec<Vec<String>> {
    t.rows("SELECT (SELECT count(*) FROM ONLY city), (SELECT count(*) FROM capital), (SELECT count(*) FROM village), (SELECT count(*) FROM city)").await
}

/// Until 2.0.0 the parent was read with its children's rows, and the file held each of them
/// twice: loaded again, the parent had them as its own as well.
#[tokio::test]
async fn postgres_inherited_rows_are_exported_once() {
    own_db(DbKind::Postgres, "inherited_rows", async |env, id, db| {
        let t = env.tab(id).await;
        run_all(&t, INHERITED).await;
        let was = own_rows(&t).await;
        for content in [Content::Data, Content::Both] {
            let c = open(env, id, Some(db)).await;
            let req = DumpRequest { content, ..request(env, DbKind::Postgres, db, None) };
            let r = dump::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await.unwrap();
            let _ = c.close().await;
            let text = std::fs::read_to_string(&req.path).unwrap();
            assert_eq!(r.rows, 4, "{content:?}\n{text}");
            for v in ["row-city", "row-capital", "row-village-a", "row-village-b"] {
                assert_eq!(text.matches(v).count(), 1, "{content:?}: {v} once in\n{text}");
            }
            if content == Content::Data {
                // Back into the same tables, emptied.
                t.ok("TRUNCATE city, capital, village").await;
                let c = open(env, id, Some(db)).await;
                sqlfile::run(c.clone(), DbKind::Postgres, &SqlFileRequest { path: req.path.clone(), encoding: None, skip_errors: false, ask_encoding: false }, &Job::quiet())
                    .await
                    .unwrap_or_else(|e| panic!("{e:?}\n{text}"));
                let _ = c.close().await;
                assert_eq!(own_rows(&t).await, was, "{text}");
            }
        }
    })
    .await;
}

/// Plain inheritance isn't in the file: each table is made on its own. The header lists it among
/// what wasn't exported, and the export says it, with which table inherits which; partitions
/// aren't inheritance. A data-only file goes into tables that are there already, inheritance and
/// all: nothing to say.
#[tokio::test]
async fn postgres_inheritance_left_out_is_said() {
    own_db(DbKind::Postgres, "inheritance_said", async |env, id, db| {
        let t = env.tab(id).await;
        run_all(&t, INHERITED).await;
        run_all(&t, "CREATE SCHEMA elsewhere; CREATE TABLE elsewhere.tagged (tag text); CREATE TABLE town (mayor text) INHERITS (city, elsewhere.tagged)").await;
        run_all(&t, FAMILY).await;
        let all = "capital 继承 city，town 继承 city、elsewhere.tagged，village 继承 city";
        let all_en = "capital inherits from city; town inherits from city, elsewhere.tagged; village inherits from city";
        let what = "导出后成了各自独立的表，查父表时不再带上子表的行";
        let what_en = "a query of a parent no longer includes its children’s rows";
        for (content, tables, pairs, pairs_en) in [
            (Content::Both, None, all, all_en),
            (Content::Structure, None, all, all_en),
            // The parent not selected: the child is on its own all the same.
            (Content::Both, Some(&["capital", "plain"][..]), "capital 继承 city", "capital inherits from city"),
            (Content::Data, None, "", ""),
        ] {
            let c = open(env, id, Some(db)).await;
            let req = DumpRequest { content, ..request(env, DbKind::Postgres, db, tables) };
            let r = dump::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await.unwrap();
            let _ = c.close().await;
            let text = std::fs::read_to_string(&req.path).unwrap();
            let header = text.split("\n\n").next().unwrap();
            let said: Vec<&String> = r.notes.iter().filter(|n| n.contains("INHERITS")).collect();
            if pairs.is_empty() {
                assert!(!header.contains("INHERITS") && said.is_empty(), "{content:?}: {:?}\n{header}", r.notes);
                continue;
            }
            let line = header.lines().find(|l| l.contains("INHERITS")).unwrap_or_else(|| panic!("{content:?} {tables:?}: no line in\n{header}"));
            assert!(
                line.starts_with("--   - ") && (line.contains(pairs) && line.contains(what) || line.contains(pairs_en) && line.contains(what_en)),
                "{content:?} {tables:?}: {line}"
            );
            assert!(!line.contains("m_a") && !line.contains("m_b"), "{line}");
            assert_eq!(said.len(), 1, "{content:?} {tables:?}: {:?}", r.notes);
            assert!(said[0].contains(pairs) && said[0].contains(what) || said[0].contains(pairs_en) && said[0].contains(what_en), "{content:?} {tables:?}: {:?}", said);
        }
    })
    .await;
}

/// Only some tables chosen: the header names what a whole schema's file has and this one
/// hasn't (views, functions, enum types, sequences of no chosen table), and the file has the
/// chosen table's own sequence but none of those.
#[tokio::test]
async fn postgres_some_tables_say_what_is_left_out() {
    own_db(DbKind::Postgres, "some_tables_said", async |env, id, db| {
        let t = env.tab(id).await;
        run_all(
            &t,
            "CREATE TYPE kind_mood AS ENUM ('calm', 'busy');\
             CREATE FUNCTION fn_answer() RETURNS int LANGUAGE sql AS 'SELECT 42';\
             CREATE SEQUENCE lone_seq;\
             CREATE TABLE chosen (id serial PRIMARY KEY, v text);\
             CREATE TABLE other_tab (id serial PRIMARY KEY, v text);\
             CREATE VIEW view_of_chosen AS SELECT v FROM chosen;\
             INSERT INTO chosen (v) VALUES ('row-chosen')",
        )
        .await;
        let (r, text) = by_hand(env, id, DbKind::Postgres, db, &["chosen"]).await;
        r.unwrap();
        let text = text.unwrap();
        let header = text.split("\n\n").next().unwrap();
        assert!(
            header.contains("--   - 视图（包括物化视图）、函数和存储过程、枚举类型，还有不属于这些表的序列（只选了部分表）")
                || header.contains("--   - Views (materialized ones too), functions and procedures, enum types, and sequences that don’t belong to these tables (only some tables chosen)"),
            "{header}"
        );
        assert!(text.contains("chosen_id_seq") && text.contains("row-chosen"), "{text}");
        for left_out in ["kind_mood", "fn_answer", "lone_seq", "other_tab", "view_of_chosen"] {
            assert!(!text.contains(left_out), "{left_out} in\n{text}");
        }
        // The whole schema: all of them, and no such line.
        let c = open(env, id, Some(db)).await;
        let req = request(env, DbKind::Postgres, db, None);
        dump::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await.unwrap();
        let _ = c.close().await;
        let text = std::fs::read_to_string(&req.path).unwrap();
        assert!(!text.split("\n\n").next().unwrap().contains("只选了部分表") && !text.contains("only some tables chosen"), "{text}");
        for there in ["kind_mood", "fn_answer", "lone_seq", "other_tab", "view_of_chosen"] {
            assert!(text.contains(there), "{there} not in\n{text}");
        }
    })
    .await;
}

/// Plain inheritance reaching past the export: p → c1 (→ g), c2, other.oc, both_ (also under
/// q), d under c1 and c2; a0 → x1, x2, xd under x1 and x2. Row `id`s are each table's own.
const TREE: &str = "\
    CREATE TABLE p (id int PRIMARY KEY, v text);\
    CREATE TABLE c1 (a int) INHERITS (p);\
    CREATE TABLE c2 (b int) INHERITS (p);\
    CREATE TABLE g (x int) INHERITS (c1);\
    CREATE SCHEMA other;\
    CREATE TABLE other.oc (y int) INHERITS (p);\
    CREATE TABLE q (id int PRIMARY KEY, w text);\
    CREATE TABLE both_ (z int) INHERITS (p, q);\
    INSERT INTO p VALUES (1, 'row-p');\
    INSERT INTO c1 VALUES (2, 'row-c1', 0);\
    INSERT INTO c2 VALUES (3, 'row-c2', 0);\
    INSERT INTO g VALUES (4, 'row-g', 0, 0);\
    INSERT INTO other.oc VALUES (5, 'row-oc', 0);\
    INSERT INTO q VALUES (6, 'row-q');\
    INSERT INTO both_ (id, v, w, z) VALUES (7, 'row-both', 'w-both', 0);\
    CREATE TABLE d (k int) INHERITS (c1, c2);\
    INSERT INTO d (id, v, a, b, k) VALUES (8, 'row-d', 0, 0, 0);\
    CREATE TABLE a0 (id int PRIMARY KEY, v text);\
    CREATE TABLE x1 () INHERITS (a0);\
    CREATE TABLE x2 () INHERITS (a0);\
    CREATE TABLE xd () INHERITS (x1, x2);\
    INSERT INTO a0 VALUES (11, 'row-a0');\
    INSERT INTO x1 VALUES (12, 'row-x1');\
    INSERT INTO x2 VALUES (13, 'row-x2');\
    INSERT INTO xd VALUES (14, 'row-xd')";

/// The rows of each table of schema public, `ONLY` its own: `id/v/w` (empty where it has no
/// such column).
async fn rows_by_table(t: &Tab<'_>) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for r in t.rows("SELECT relname FROM pg_class WHERE relkind = 'r' AND relnamespace = 'public'::regnamespace ORDER BY 1").await {
        let sql = format!("SELECT id || '/' || coalesce(to_jsonb(t) ->> 'v', '') || '/' || coalesce(to_jsonb(t) ->> 'w', '') FROM ONLY public.{} t ORDER BY id", r[0]);
        out.insert(r[0].clone(), t.rows(&sql).await.into_iter().map(|r| r[0].clone()).collect());
    }
    out
}

/// A table whose children not exported are written in it, the first of them by name, how many
/// more, and whether they have columns the table hasn't (their values aren't in the file).
type Said = (&'static str, Vec<&'static str>, usize, bool);
/// Each table's rows, as [`rows_by_table`] reads them.
type Rows = BTreeMap<String, Vec<String>>;
/// The tables selected (none: the whole schema), the rows each has once the file is loaded, and
/// what is said.
type Case = (Option<&'static [&'static str]>, Rows, Vec<Said>);

/// A row of `TREE` as [`rows_by_table`] reads it in `table`: one of q's columns, or p's.
fn tree_row(table: &str, id: u32) -> String {
    let v = ["", "row-p", "row-c1", "row-c2", "row-g", "row-oc", "", "row-both", "row-d", "", "", "row-a0", "row-x1", "row-x2", "row-xd"][id as usize];
    match (table, id) {
        ("q", 6) => "6//row-q".into(),
        ("q", _) => format!("{id}//w-both"),
        ("both_", _) => format!("{id}/{v}/w-both"),
        _ => format!("{id}/{v}/"),
    }
}

/// Until 2.0.0 a table others inherit from was read with its children's rows; then with its own
/// only, and a child not in the export lost its rows. Every row is written once now: a child
/// in the export with its own rows (and those of its children not in it), one not in the export
/// in its parent's, said in the header and when it's done. One reached from two tables exported
/// (it inherits from both, or from one exported and from one that isn't, under the same parent)
/// is written once, in the first of them in the file.
#[tokio::test]
async fn postgres_children_not_exported_come_with_their_parent() {
    own_db(DbKind::Postgres, "children_with_parent", async |env, id, db| {
        let t = env.tab(id).await;
        run_all(&t, TREE).await;
        let ids = |v: &[(&str, &[u32])]| -> BTreeMap<String, Vec<String>> { v.iter().map(|(t, i)| ((*t).to_owned(), i.iter().map(|i| tree_row(t, *i)).collect())).collect() };
        // Tables come in the order of their names (no foreign keys here); said: the table, the
        // children named, how many more.
        let five = vec!["both_", "c1", "c2", "d", "g"];
        let cases: Vec<Case> = vec![
            (
                None,
                ids(&[("a0", &[11]), ("both_", &[7]), ("c1", &[2]), ("c2", &[3]), ("d", &[8]), ("g", &[4]), ("p", &[1, 5]), ("q", &[6]), ("x1", &[12]), ("x2", &[13]), ("xd", &[14])]),
                vec![("p", vec!["other.oc"], 0, true)],
            ),
            (Some(&["p"]), ids(&[("p", &[1, 2, 3, 4, 5, 7, 8])]), vec![("p", five.clone(), 1, true)]),
            // d under c1 (exported, first) and c2 (not exported): in c1 only.
            (Some(&["p", "c1"]), ids(&[("c1", &[2, 4, 8]), ("p", &[1, 3, 5, 7])]), vec![("c1", vec!["d", "g"], 0, true), ("p", vec!["both_", "c2", "other.oc"], 0, true)]),
            // d under c2 (exported, first) and c1 (not exported): in c2 only.
            (Some(&["p", "c2"]), ids(&[("c2", &[3, 8]), ("p", &[1, 2, 4, 5, 7])]), vec![("c2", vec!["d"], 0, true), ("p", vec!["both_", "c1", "g", "other.oc"], 0, true)]),
            // xd under x1 (exported, after a0) and x2 (not exported): in a0 only. Neither has a
            // column of its own.
            (Some(&["a0", "x1"]), ids(&[("a0", &[11, 13, 14]), ("x1", &[12])]), vec![("a0", vec!["x2", "xd"], 0, false)]),
            (Some(&["c1"]), ids(&[("c1", &[2, 4, 8])]), vec![("c1", vec!["d", "g"], 0, true)]),
            // both_ under p and q, both exported: in p only.
            (Some(&["p", "q"]), ids(&[("p", &[1, 2, 3, 4, 5, 7, 8]), ("q", &[6])]), vec![("p", five.clone(), 1, true)]),
            // d under c1 and c2, both exported: in c1 only.
            (Some(&["c1", "c2"]), ids(&[("c1", &[2, 4, 8]), ("c2", &[3])]), vec![("c1", vec!["d", "g"], 0, true)]),
            (Some(&["q", "c1"]), ids(&[("c1", &[2, 4, 8]), ("q", &[6, 7])]), vec![("c1", vec!["d", "g"], 0, true), ("q", vec!["both_"], 0, true)]),
            (Some(&["q"]), ids(&[("q", &[6, 7])]), vec![("q", vec!["both_"], 0, true)]),
            (Some(&["c2", "g"]), ids(&[("c2", &[3, 8]), ("g", &[4])]), vec![("c2", vec!["d"], 0, true)]),
        ];
        own_db(DbKind::Postgres, "children_with_parent", async |to, to_id, _| {
            let t2 = to.tab(to_id).await;
            for (tables, want, said) in &cases {
                for content in [Content::Both, Content::Data] {
                    let (r, text) = export_into(env, id, db, to, to_id, *tables, content).await;
                    assert_eq!(&rows_by_table(&t2).await, want, "{tables:?} {content:?}\n{text}");
                    assert_eq!(r.rows, want.values().map(Vec::len).sum::<usize>() as u64, "{tables:?} {content:?}");
                    let header = text.split("\n\n").next().unwrap();
                    let notes: Vec<&String> = r.notes.iter().filter(|n| n.contains("没有一起导出")).collect();
                    assert_eq!(notes.len(), said.len(), "{tables:?} {content:?}: {:?}", r.notes);
                    for (parent, children, more, extra) in said {
                        let note = notes.iter().find(|n| n.starts_with(&format!("表 {parent} "))).unwrap_or_else(|| panic!("{tables:?} {content:?}: no note on {parent}: {:?}", r.notes));
                        let line = header.lines().find(|l| l.contains(&format!("表 {parent} ")) && l.contains("没有一起导出")).unwrap_or_else(|| panic!("{tables:?} {content:?}: {parent} not in\n{header}"));
                        let mut listed = children.join("、");
                        if *more > 0 {
                            listed.push_str(&format!("，还有 {more} 张"));
                        }
                        let listed = format!("（{listed}）");
                        assert!(note.contains(&listed) && line.contains(&listed), "{tables:?} {content:?}: {listed}: {note} / {line}");
                        // Their columns beyond the parent's aren't in the file: said, when there are some.
                        let beyond = "子表多出来的列没有导出";
                        assert_eq!((note.ends_with(beyond), line.contains(beyond)), (*extra, *extra), "{tables:?} {content:?}: {note} / {line}");
                    }
                }
            }
        })
        .await;
    })
    .await;
}

/// Exports `tables` of `db` (`content`) and loads the file into an emptied schema public of
/// `to_id`: a data-only file into the tables a structure-only file of the same tables makes.
async fn export_into(env: &Env, id: &str, db: &str, to: &Env, to_id: &str, tables: Option<&[&str]>, content: Content) -> (Summary, String) {
    let t2 = to.tab(to_id).await;
    t2.ok("DROP SCHEMA public CASCADE").await;
    t2.ok("CREATE SCHEMA public").await;
    let export = async |content: Content| {
        let c = open(env, id, Some(db)).await;
        let req = DumpRequest { content, ..request(env, DbKind::Postgres, db, tables) };
        let r = dump::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await.unwrap();
        let _ = c.close().await;
        let text = std::fs::read_to_string(&req.path).unwrap();
        let c = open(to, to_id, None).await;
        let loaded = sqlfile::run(c.clone(), DbKind::Postgres, &SqlFileRequest { path: req.path.clone(), encoding: None, skip_errors: false, ask_encoding: false }, &Job::quiet()).await;
        let _ = c.close().await;
        loaded.unwrap_or_else(|e| panic!("{tables:?} {content:?}: {e:?}\n{text}"));
        (r, text)
    };
    if content == Content::Data {
        export(Content::Structure).await;
    }
    export(content).await
}

/// A foreign table that inherits from a plain one is never exported: its rows (on the other
/// server) are written in its parent, as 1.18.0 did, and it is named.
#[tokio::test]
async fn postgres_foreign_child_rows_come_with_their_parent() {
    let test = "postgres_foreign_child_rows_come_with_their_parent";
    own_db(DbKind::Postgres, "foreign_child", async |env, id, db| {
        with_foreign_partitions(env, id, db, test, async |far| {
            let f = open(env, id, Some(far)).await;
            for s in ["CREATE TABLE src_kid (id int, v text, z int)", "INSERT INTO src_kid VALUES (9, 'row-far-kid', 0)"] {
                f.execute(s, 0).await.unwrap();
            }
            let _ = f.close().await;
            let t = env.tab(id).await;
            run_all(
                &t,
                "CREATE TABLE par (id int PRIMARY KEY, v text);\
                 INSERT INTO par VALUES (1, 'row-par');\
                 CREATE TABLE kid (z int) INHERITS (par);\
                 INSERT INTO kid VALUES (2, 'row-kid', 0);\
                 CREATE FOREIGN TABLE fkid (z int) INHERITS (par) SERVER far OPTIONS (schema_name 'public', table_name 'src_kid')",
            )
            .await;
            own_db(DbKind::Postgres, "foreign_child_into", async |to, to_id, _| {
                let t2 = to.tab(to_id).await;
                for (tables, want, said) in [
                    (&["par"][..], vec!["1/row-par", "2/row-kid", "9/row-far-kid"], "2 张子表没有一起导出（fkid、kid），行写在 par 里；子表多出来的列没有导出"),
                    (&["par", "kid"][..], vec!["1/row-par", "9/row-far-kid"], "1 张子表没有一起导出（fkid），行写在 par 里；子表多出来的列没有导出"),
                ] {
                    for content in [Content::Both, Content::Data] {
                        let (r, text) = export_into(env, id, db, to, to_id, Some(tables), content).await;
                        let got: Vec<String> = t2.rows("SELECT id || '/' || v FROM ONLY par ORDER BY id").await.into_iter().map(|r| r[0].clone()).collect();
                        assert_eq!(got, want, "{tables:?} {content:?}\n{text}");
                        let header = text.split("\n\n").next().unwrap();
                        let note = format!("表 par 有 {said}");
                        assert!(r.notes.iter().any(|n| n.starts_with(&note)) && header.contains(&note), "{tables:?} {content:?}: {:?}\n{header}", r.notes);
                    }
                }
            })
            .await;
        })
        .await;
    })
    .await;
}

/// TimescaleDB: a hypertable's rows are all in its chunks (child tables in
/// `_timescaledb_internal`), compressed ones too. Exported with the whole schema, on its own and
/// by a scheduled backup, every row is in the file once, and loads back as it was.
#[tokio::test]
async fn timescaledb_hypertable_rows_are_exported() {
    use futures_util::FutureExt;
    let Some(url) = std::env::var("TEST_TS_URL").ok().filter(|u| !u.is_empty()) else {
        return skipped("timescaledb_hypertable_rows_are_exported", "TEST_TS_URL not set");
    };
    let (cfg, pw) = pg_from(&url).unwrap();
    let env = Env::new();
    let admin = env.add(cfg.clone(), pw.clone()).await;
    let db = format!("v2ts_{}", short());
    let into = format!("{db}_into");
    for d in [&db, &into] {
        env.tab(&admin).await.ok(&format!("CREATE DATABASE {d}")).await;
    }
    let id = env.add(ConnectionConfig { id: String::new(), database: Some(db.clone()), ..cfg.clone() }, pw.clone()).await;
    let to = env.add(ConnectionConfig { id: String::new(), database: Some(into.clone()), ..cfg.clone() }, pw.clone()).await;
    let r = std::panic::AssertUnwindSafe(async {
        let t = env.tab(&id).await;
        t.ok("CREATE EXTENSION IF NOT EXISTS timescaledb").await;
        for h in ["cond", "packed"] {
            t.ok(&format!("CREATE TABLE {h} (ts timestamptz NOT NULL, dev int, v text)")).await;
            t.ok(&format!("SELECT create_hypertable('{h}', 'ts', chunk_time_interval => interval '1 day')")).await;
            t.ok(&format!("INSERT INTO {h} SELECT timestamptz '2026-01-01 00:00+00' + n * interval '7 hours', n, '{h}-row-' || n FROM generate_series(0, 23) n")).await;
        }
        t.ok("ALTER TABLE packed SET (timescaledb.compress)").await;
        assert_eq!(t.rows("SELECT count(*) > 0 FROM (SELECT compress_chunk(c) FROM show_chunks('packed') c ORDER BY 1 LIMIT 2) x").await, [["t"]]);
        t.ok("CREATE TABLE plain (id int PRIMARY KEY, v text)").await;
        t.ok("INSERT INTO plain VALUES (1, 'plain-row')").await;
        let values = async |t: &Tab<'_>| {
            let mut out = Vec::new();
            for h in ["cond", "packed"] {
                out.push(t.rows(&format!("SELECT ts::text, dev, v FROM {h} ORDER BY ts")).await);
            }
            out
        };
        let was = values(&t).await;
        assert_eq!(was.iter().map(Vec::len).collect::<Vec<_>>(), [24, 24]);
        let t2 = env.tab(&to).await;
        for (how, tables) in [("by hand", None), ("by hand", Some(&["cond", "packed"][..])), ("by hand", Some(&["packed"][..])), ("scheduled", None), ("scheduled", Some(&["cond", "packed", "plain"][..]))] {
            let (notes, path) = if how == "scheduled" {
                let (r, _) = scheduled_as(&env, &id, DbKind::Postgres, &db, tables, pw.clone()).await;
                let r = r.unwrap_or_else(|e| panic!("{how} {tables:?}: {e:?}"));
                (r.notes, r.files[0].path.clone())
            } else {
                let c = open(&env, &id, Some(&db)).await;
                let req = request(&env, DbKind::Postgres, &db, tables);
                let r = dump::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await.unwrap_or_else(|e| panic!("{how} {tables:?}: {e:?}"));
                let _ = c.close().await;
                (r.notes, req.path)
            };
            let text = std::fs::read_to_string(&path).unwrap();
            t2.ok("DROP SCHEMA public CASCADE").await;
            t2.ok("CREATE SCHEMA public").await;
            let c = open(&env, &to, None).await;
            sqlfile::run(c.clone(), DbKind::Postgres, &SqlFileRequest { path: path.clone(), encoding: None, skip_errors: false, ask_encoding: false }, &Job::quiet())
                .await
                .unwrap_or_else(|e| panic!("{how} {tables:?}: {e:?}\n{}", &text[..text.len().min(4000)]));
            let _ = c.close().await;
            let selected = |h: &str| tables.is_none_or(|t| t.contains(&h));
            for (i, h) in ["cond", "packed"].iter().enumerate() {
                if selected(h) {
                    assert_eq!(t2.rows(&format!("SELECT ts::text, dev, v FROM {h} ORDER BY ts")).await, was[i], "{how} {tables:?}: {h}");
                    // Seven days, a chunk each: five by name, then how many more.
                    assert!(notes.iter().any(|n| n.starts_with(&format!("表 {h} ")) && n.contains("_timescaledb_internal") && n.contains("，还有 2 张）")), "{how} {tables:?}: {h}: {notes:?}");
                    // A chunk has its hypertable's columns, none more.
                    assert!(!notes.iter().any(|n| n.contains("多出来的列")), "{how} {tables:?}: {notes:?}");
                    let header = text.split("\n\n").next().unwrap();
                    assert!(header.lines().any(|l| l.contains(&format!("表 {h} ")) && l.contains("_timescaledb_internal")), "{how} {tables:?}: {h}:\n{header}");
                }
            }
        }
    })
    .catch_unwind()
    .await;
    for d in [&db, &into] {
        env.tab(&admin).await.ok(&format!("DROP DATABASE IF EXISTS {d} WITH (FORCE)")).await;
    }
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

/// The files of `FAMILY` (a partitioned table without foreign partitions, two levels), word for
/// word as 1.18.0 wrote them, apart from the time, the database's name and the server's version.
const FAMILY_BOTH: &str = r#"-- DBCubby 数据库转储
-- 源：PostgreSQL {version}，数据库 {db}，schema public
-- 内容：结构和数据，2 个表
--
-- 用 DBCubby 的“执行 SQL 文件”导入（也可以交给数据库自己的命令行客户端）。
-- 这不是 pg_dump 的替代品：只导出常用对象。
-- 以下对象没有导出：
--   - 分区定义：分区表 m 按普通表导出（含全部分区的数据）
--   - 权限（GRANT）、所有者、表空间和存储参数

SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SET check_function_bodies = false;
SET search_path = "public", public;

-- 表：m
CREATE TABLE "m" (
    "id" integer NOT NULL,
    "k" integer NOT NULL,
    "v" text,
    CONSTRAINT "m_pkey" PRIMARY KEY (id, k)
);

-- 数据：m
INSERT INTO "m" ("id", "k", "v") VALUES (1, 1, 'row-one'), (2, 2, 'row-two'), (101, 1, 'row-three');

-- 表：plain
CREATE TABLE "plain" (
    "id" integer NOT NULL,
    "v" text,
    CONSTRAINT "plain_pkey" PRIMARY KEY (id)
);

-- 数据：plain
INSERT INTO "plain" ("id", "v") VALUES (1, 'row-plain');

"#;
const FAMILY_DATA: &str = r#"-- DBCubby 数据库转储
-- 源：PostgreSQL {version}，数据库 {db}，schema public
-- 内容：只有数据，2 个表
--
-- 用 DBCubby 的“执行 SQL 文件”导入（也可以交给数据库自己的命令行客户端）。
-- 这不是 pg_dump 的替代品：只导出常用对象。
-- 以下对象没有导出：
--   - 分区定义：分区表 m 按普通表导出（含全部分区的数据）
--   - 权限（GRANT）、所有者、表空间和存储参数

SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SET check_function_bodies = false;
SET search_path = "public", public;

-- 数据：m
INSERT INTO "m" ("id", "k", "v") VALUES (1, 1, 'row-one'), (2, 2, 'row-two'), (101, 1, 'row-three');

-- 数据：plain
INSERT INTO "plain" ("id", "v") VALUES (1, 'row-plain');

"#;

#[tokio::test]
async fn postgres_partitioned_table_files_are_as_before() {
    own_db(DbKind::Postgres, "partitioned_as_before", async |env, id, db| {
        let t = env.tab(id).await;
        run_all(&t, FAMILY).await;
        let version = t.rows("SHOW server_version").await[0][0].clone();
        for (content, want) in [(Content::Both, FAMILY_BOTH), (Content::Data, FAMILY_DATA)] {
            let c = open(env, id, Some(db)).await;
            let req = DumpRequest { content, ..request(env, DbKind::Postgres, db, None) };
            let r = dump::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await.unwrap();
            let _ = c.close().await;
            assert_eq!(r.notes, Vec::<String>::new(), "{content:?}");
            let text = std::fs::read_to_string(&req.path).unwrap();
            let got: String = text
                .lines()
                .filter(|l| !l.starts_with("-- 时间：") && !l.starts_with("-- Time:"))
                .map(|l| l.replace(db, "{db}").replace(&version, "{version}") + "\n")
                .collect();
            assert_eq!(got, want, "{content:?}");
        }
    })
    .await;
}

/// `metrics`, partitioned, with two foreign partitions (`metrics_a_3` a level down, `ext.metrics_b`
/// in another schema) whose rows are in another database on the same server; `queue`, partitioned,
/// without; `plain_log`, a plain table. `body` gets the other database's name (dropped after it).
/// Said with SKIPPED where postgres_fdw can't be created (it takes a superuser).
async fn with_foreign_partitions(env: &Env, id: &str, db: &str, test: &str, body: impl std::ops::AsyncFnOnce(&str)) {
    use db_client_lib::backup::before::Choice;
    use futures_util::FutureExt;
    let t = env.tab(id).await;
    if let Err(e) = t.run_backup("CREATE EXTENSION IF NOT EXISTS postgres_fdw", Choice::Skip).await {
        return skipped(test, &format!("postgres_fdw: {}", e.message));
    }
    let me = t.rows("SELECT current_user, current_setting('port')").await;
    let (me, port) = (me[0][0].clone(), me[0][1].clone());
    let far = format!("{db}_far");
    let admin = open(env, id, Some("postgres")).await;
    admin.execute(&format!("CREATE DATABASE {far}"), 0).await.unwrap();
    let r = std::panic::AssertUnwindSafe(async {
        let f = open(env, id, Some(&far)).await;
        for s in [
            "CREATE TABLE src_b (id int, k int, v text)",
            "INSERT INTO src_b VALUES (150, 1, 'row-far-b')",
            "CREATE TABLE src_c (id int, k int, v text)",
            "INSERT INTO src_c VALUES (2, 3, 'row-far-c')",
        ] {
            f.execute(s, 0).await.unwrap();
        }
        let _ = f.close().await;
        run_all(
            &t,
            &format!(
                "CREATE SERVER far FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host '127.0.0.1', port '{port}', dbname '{far}');\
                 CREATE USER MAPPING FOR CURRENT_USER SERVER far OPTIONS (user '{me}');\
                 CREATE SCHEMA ext;\
                 CREATE TABLE metrics (id int, k int, v text) PARTITION BY RANGE (id);\
                 CREATE TABLE metrics_a PARTITION OF metrics FOR VALUES FROM (0) TO (100) PARTITION BY LIST (k);\
                 CREATE TABLE metrics_a_1 PARTITION OF metrics_a FOR VALUES IN (1);\
                 CREATE FOREIGN TABLE metrics_a_3 PARTITION OF metrics_a FOR VALUES IN (3) SERVER far OPTIONS (schema_name 'public', table_name 'src_c');\
                 CREATE FOREIGN TABLE ext.metrics_b PARTITION OF metrics FOR VALUES FROM (100) TO (200) SERVER far OPTIONS (schema_name 'public', table_name 'src_b');\
                 INSERT INTO metrics_a_1 VALUES (1, 1, 'row-local');\
                 CREATE TABLE queue (id int, v text) PARTITION BY RANGE (id);\
                 CREATE TABLE queue_1 PARTITION OF queue FOR VALUES FROM (0) TO (100);\
                 INSERT INTO queue VALUES (1, 'row-queue');\
                 CREATE TABLE plain_log (id int, v text);\
                 INSERT INTO plain_log VALUES (1, 'row-log')"
            ),
        )
        .await;
        body(&far).await;
    })
    .catch_unwind()
    .await;
    let _ = admin.execute(&format!("DROP DATABASE IF EXISTS {far} WITH (FORCE)"), 0).await;
    let _ = admin.close().await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

/// Rows of the other database's two tables, read there.
async fn far_rows(env: &Env, id: &str, far: &str) -> String {
    let f = open(env, id, Some(far)).await;
    let n = f.execute("SELECT (SELECT count(*) FROM src_b)::text || '/' || (SELECT count(*) FROM src_c)::text", 10).await.unwrap();
    let _ = f.close().await;
    format!("{:?}", n[0].rows)
}

/// A partitioned table with foreign tables among its partitions (one a level down, one in
/// another schema), their rows in another database. Exported with the structure, the file has
/// those rows as plain rows, as it always did, and says so. A data-only file leaves them out and
/// says which partitions: loaded back, it wrote them to the other server once more, and in a
/// database without those partitions it stopped at them. Another partitioned table, without
/// foreign partitions, keeps all its rows either way.
#[tokio::test]
async fn postgres_foreign_partitions_by_content() {
    own_db(DbKind::Postgres, "foreign_partitions", async |env, id, db| {
        with_foreign_partitions(env, id, db, "postgres_foreign_partitions_by_content", async |far| {
            let t = env.tab(id).await;
            let counts = "SELECT (SELECT count(*) FROM metrics_a_1), (SELECT count(*) FROM metrics_a_3), (SELECT count(*) FROM ext.metrics_b), (SELECT count(*) FROM queue)";
            let was = t.rows(counts).await;
            assert_eq!(was, [["1", "1", "1", "1"]]);
            let far_was = far_rows(env, id, far).await;
            for content in [Content::Both, Content::Data] {
                let c = open(env, id, Some(db)).await;
                let req = DumpRequest { content, tables: Some(vec!["metrics".into(), "queue".into()]), ..request(env, DbKind::Postgres, db, None) };
                let r = dump::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await.unwrap();
                let _ = c.close().await;
                let text = std::fs::read_to_string(&req.path).unwrap();
                let head: Vec<&str> = text.lines().take_while(|l| l.starts_with("--")).collect();
                let names = |s: &str| s.contains("metrics") && s.contains("metrics_a_3") && s.contains("ext.metrics_b") && s.contains('2');
                assert_eq!(r.notes.len(), 1, "{content:?}: {:?}\n{text}", r.notes);
                assert!(names(&r.notes[0]), "{content:?}: {:?}", r.notes);
                assert!(!r.notes[0].contains("queue"), "{:?}", r.notes);
                let (rows, far_times, said) = match content {
                    Content::Data => (2, 0, ["没有导出这些行", "leaves their rows out"]),
                    _ => (4, 1, ["已经当作普通数据一起导出", "exported with the rest"]),
                };
                assert_eq!(r.rows, rows, "{content:?}\n{text}");
                for (v, n) in [("row-local", 1), ("row-queue", 1), ("row-far-b", far_times), ("row-far-c", far_times)] {
                    assert_eq!(text.matches(v).count(), n, "{content:?}: {v} in\n{text}");
                }
                assert!(said.iter().any(|s| r.notes[0].contains(s)), "{content:?}: {:?}", r.notes);
                let line = head.iter().find(|l| l.contains("metrics_a_3")).unwrap_or_else(|| panic!("{content:?}: {head:#?}"));
                assert!(names(line) && said.iter().any(|s| line.contains(s)), "{content:?}: {line}");
                let whole = head.iter().find(|l| l.contains("分区定义") || l.contains("Partition definitions")).unwrap();
                assert!(whole.contains("queue"), "{whole}");
                if content == Content::Data {
                    // In the list of what wasn't exported; and `metrics` isn't said to have all of it.
                    assert!(line.starts_with("--   - "), "{line}");
                    assert!(!whole.contains("metrics"), "{whole}");
                    // Back into the same tables, emptied: nothing more on the other server.
                    t.ok("TRUNCATE metrics_a_1, queue_1").await;
                    let c = open(env, id, Some(db)).await;
                    sqlfile::run(c.clone(), DbKind::Postgres, &SqlFileRequest { path: req.path.clone(), encoding: None, skip_errors: false, ask_encoding: false }, &Job::quiet())
                        .await
                        .unwrap_or_else(|e| panic!("{e:?}\n{text}"));
                    let _ = c.close().await;
                    assert_eq!(t.rows(counts).await, was, "{text}");
                    assert_eq!(far_rows(env, id, far).await, far_was);
                    // Into a database whose partitioned table has only the local partitions.
                    let empty = format!("{db}_e");
                    let admin = open(env, id, Some("postgres")).await;
                    admin.execute(&format!("CREATE DATABASE {empty}"), 0).await.unwrap();
                    let e = open(env, id, Some(&empty)).await;
                    for s in [
                        "CREATE TABLE metrics (id int, k int, v text) PARTITION BY RANGE (id)",
                        "CREATE TABLE metrics_a PARTITION OF metrics FOR VALUES FROM (0) TO (100) PARTITION BY LIST (k)",
                        "CREATE TABLE metrics_a_1 PARTITION OF metrics_a FOR VALUES IN (1)",
                        "CREATE TABLE queue (id int, v text)",
                    ] {
                        e.execute(s, 0).await.unwrap();
                    }
                    let loaded = sqlfile::run(e.clone(), DbKind::Postgres, &SqlFileRequest { path: req.path.clone(), encoding: None, skip_errors: false, ask_encoding: false }, &Job::quiet()).await;
                    let n = e.execute("SELECT (SELECT count(*) FROM metrics)::text || '/' || (SELECT count(*) FROM queue)::text", 10).await;
                    let _ = e.close().await;
                    let _ = admin.execute(&format!("DROP DATABASE IF EXISTS {empty} WITH (FORCE)"), 0).await;
                    let _ = admin.close().await;
                    loaded.unwrap_or_else(|e| panic!("{e:?}\n{text}"));
                    assert_eq!(format!("{:?}", n.unwrap()[0].rows), r#"[[Text("1/1")]]"#);
                } else {
                    assert!(line.starts_with("-- 注意：") || line.starts_with("-- Note:"), "{line}");
                    assert!(whole.contains("metrics"), "{whole}");
                }
            }
        })
        .await;
    })
    .await;
}

/// A file with the structure, loaded into the database it came from, where `metrics` still has
/// its foreign partitions. Stopping at the first error (the CREATE TABLE) and with
/// `DROP … IF EXISTS` in the file, it goes as it always did; the other server keeps its rows.
/// Going on after errors, the file's writes to `metrics` (whose rows would go to the other
/// server through its partitions) don't run, and the summary says why; a plain table whose
/// CREATE TABLE failed gets the file's rows added, as before. Written another way (`public.m`,
/// a `WITH`, `TRUNCATE`, a foreign partition by its own name after `SET search_path`), the same.
#[tokio::test]
async fn postgres_structure_file_into_a_database_with_foreign_partitions() {
    own_db(DbKind::Postgres, "foreign_partitions_load", async |env, id, db| {
        with_foreign_partitions(env, id, db, "postgres_structure_file_into_a_database_with_foreign_partitions", async |far| {
            let t = env.tab(id).await;
            let counts = "SELECT (SELECT count(*) FROM metrics_a_1), (SELECT count(*) FROM plain_log), (SELECT relkind::text FROM pg_class WHERE oid = 'metrics'::regclass)";
            let far_was = far_rows(env, id, far).await;
            assert_eq!(far_was, r#"[[Text("1/1")]]"#);
            let tables = Some(vec!["metrics".into(), "plain_log".into()]);
            let export = async |drop_existing: bool| {
                let c = open(env, id, Some(db)).await;
                let req = DumpRequest { drop_existing, tables: tables.clone(), ..request(env, DbKind::Postgres, db, None) };
                dump::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await.unwrap();
                let _ = c.close().await;
                req.path
            };
            let load = async |path: &str, skip_errors: bool| {
                let c = open(env, id, Some(db)).await;
                let r = sqlfile::run(c.clone(), DbKind::Postgres, &SqlFileRequest { path: path.into(), encoding: None, skip_errors, ask_encoding: false }, &Job::quiet()).await;
                let _ = c.close().await;
                r
            };
            let plain = export(false).await;
            // Stopping at errors: at the first CREATE TABLE, nothing after it runs.
            let e = load(&plain, false).await.unwrap_err();
            assert!(e.message.contains("already exists") || e.message.contains("已经存在"), "{e:?}");
            assert_eq!(t.rows(counts).await, [["1", "1", "p"]]);
            assert_eq!(far_rows(env, id, far).await, far_was);
            // Going on: `metrics`' rows aren't written (neither through its local partition nor
            // its foreign ones); `plain_log` gets its row once more, as in 1.18.0.
            let s = load(&plain, true).await.unwrap();
            assert_eq!(t.rows(counts).await, [["1", "2", "p"]], "{s:?}");
            assert_eq!(far_rows(env, id, far).await, far_was);
            assert_eq!(s.skipped, 3, "{s:?}");
            let said = s.notes.iter().find(|n| n.contains("metrics")).unwrap_or_else(|| panic!("{s:?}"));
            // Only an empty database: DROP … IF EXISTS would make `metrics` a plain local table.
            assert!((said.contains("1 条语句没有执行") || said.contains("1 statement writing to it")) && (said.contains("空库") || said.contains("empty database")), "{said}");
            assert!(!said.contains("DROP"), "{said}");
            assert!(s.notes.iter().any(|n| n.contains("跳过了 2 条出错的语句") || n.contains("Skipped 2 statements with errors")), "{s:?}");
            // Written other ways, by hand.
            let path = env.dir.join(format!("{}.sql", short()));
            std::fs::write(
                &path,
                "CREATE TABLE public.metrics (id int, k int, v text);\n\
                 INSERT INTO metrics VALUES (160, 1, 'row-x');\n\
                 INSERT INTO \"public\".\"metrics\" (id, k, v) VALUES (5, 1, 'row-y');\n\
                 WITH s AS (SELECT 1) INSERT INTO metrics SELECT 6, 1, 'row-z' FROM s;\n\
                 UPDATE metrics SET v = 'w';\n\
                 DELETE FROM public.metrics WHERE id = 1;\n\
                 TRUNCATE metrics;\n\
                 INSERT INTO plain_log VALUES (9, 'row-other');\n\
                 SET search_path = ext, public;\n\
                 CREATE TABLE metrics_b (id int, k int, v text);\n\
                 INSERT INTO metrics_b VALUES (170, 1, 'row-b2');\n",
            )
            .unwrap();
            let s = load(&path.display().to_string(), true).await.unwrap();
            assert_eq!(t.rows(counts).await, [["1", "3", "p"]], "{s:?}");
            assert_eq!(t.rows("SELECT v FROM metrics_a_1").await, [["row-local"]]);
            assert_eq!(far_rows(env, id, far).await, far_was);
            assert_eq!(s.skipped, 2 + 7, "{s:?}");
            for (name, n) in [("metrics ", "6"), ("metrics_b", "1")] {
                assert!(s.notes.iter().any(|x| x.contains(name) && (x.contains(&format!("{n} 条语句")) || x.contains(&format!("{n} statement")))), "{name}: {s:?}");
            }
            // DROP … IF EXISTS first: `metrics` becomes a plain table with the file's rows (the
            // other server's among them, as plain rows); the other server keeps its own.
            let dropping = export(true).await;
            let s = load(&dropping, false).await.unwrap();
            assert_eq!(t.rows("SELECT count(*), (SELECT relkind::text FROM pg_class WHERE oid = 'metrics'::regclass) FROM metrics").await, [["3", "r"]], "{s:?}");
            assert_eq!(far_rows(env, id, far).await, far_was);
            assert!(!s.notes.iter().any(|n| n.contains("DROP … IF EXISTS")), "{s:?}");
        })
        .await;
    })
    .await;
}

/// Going on after errors, a CREATE TABLE of a table that's already there, inside a transaction,
/// fails the transaction, and whether that table keeps its rows on another server can't be
/// checked then. It's checked again at the next write to it. The writes in the failed
/// transaction fail as they always did; after the COMMIT, the writes to a plain table run (the
/// rows as in 1.18.0), and those to a table with foreign partitions still don't, however its
/// name is written.
#[tokio::test]
async fn postgres_file_going_on_after_a_failed_transaction() {
    own_db(DbKind::Postgres, "failed_transaction_load", async |env, id, db| {
        let load = async |sql: &str| {
            let path = env.dir.join(format!("{}.sql", short()));
            std::fs::write(&path, sql).unwrap();
            let c = open(env, id, Some(db)).await;
            let req = SqlFileRequest { path: path.display().to_string(), encoding: None, skip_errors: true, ask_encoding: false };
            let r = sqlfile::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await;
            let _ = c.close().await;
            r.unwrap()
        };
        let t = env.tab(id).await;
        let s = load(
            "CREATE TABLE e1 (id int PRIMARY KEY, v varchar(10));\n\
             INSERT INTO e1 VALUES (1, 'a'), (2, 'b');\n\
             INSERT INTO e1 VALUES (2, 'dup');\n\
             INSERT INTO e1 VALUES (3, 'c');\n\
             INSERT INTO e1 VALUES (4, 'this is far too long for ten');\n\
             INSERT INTO nosuch VALUES (1);\n\
             CREATE FUNCTION ef() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$;\n\
             INSERT INTO e1 VALUES (5, 'e'); INSERT INTO e1 VALUES (6, 'f');\n\
             SELEC broken syntax;\n\
             INSERT INTO e1 VALUES (7, 'g');\n\
             CREATE TABLE e1 (id int);\n\
             INSERT INTO e1 VALUES (8, 'h');\n\
             BEGIN;\n\
             CREATE TABLE e1 (id int);\n\
             INSERT INTO e1 VALUES (9, 'i');\n\
             COMMIT;\n\
             INSERT INTO e1 VALUES (10, 'j');\n",
        )
        .await;
        assert_eq!(t.rows("SELECT string_agg(id::text, ',' ORDER BY id) FROM e1").await, [["1,2,3,5,6,7,8,10"]], "{s:?}");
        // The duplicate, the long value, `nosuch`, `SELEC`, the two CREATE TABLE and the INSERT
        // in the failed transaction.
        assert_eq!(s.skipped, 7, "{s:?}");
        assert!(!s.notes.iter().any(|n| n.contains("e1")), "{s:?}");
        with_foreign_partitions(env, id, db, "postgres_file_going_on_after_a_failed_transaction", async |far| {
            let far_was = far_rows(env, id, far).await;
            let s = load(
                "BEGIN;\n\
                 CREATE TABLE metrics (id int, k int, v text);\n\
                 INSERT INTO metrics VALUES (160, 1, 'row-x');\n\
                 COMMIT;\n\
                 INSERT INTO metrics VALUES (170, 1, 'row-y');\n\
                 INSERT INTO public.metrics VALUES (5, 1, 'row-z');\n\
                 BEGIN;\n\
                 CREATE TABLE plain_log (id int, v text);\n\
                 COMMIT;\n\
                 INSERT INTO plain_log VALUES (9, 'row-other');\n",
            )
            .await;
            assert_eq!(far_rows(env, id, far).await, far_was);
            assert_eq!(t.rows("SELECT string_agg(v, ',' ORDER BY id) FROM metrics").await, [["row-local,row-far-c,row-far-b"]], "{s:?}");
            assert_eq!(t.rows("SELECT string_agg(v, ',' ORDER BY id) FROM plain_log").await, [["row-log,row-other"]], "{s:?}");
            // The two CREATE TABLE, the INSERT in the failed transaction, the two after it.
            assert_eq!(s.skipped, 5, "{s:?}");
            let said: Vec<&String> = s.notes.iter().filter(|n| n.contains("metrics") || n.contains("plain_log")).collect();
            assert_eq!(said.len(), 1, "{s:?}");
            assert!(said[0].contains("metrics") && (said[0].contains("2 条语句没有执行") || said[0].contains("2 statements writing to it")), "{s:?}");
            assert!(said[0].contains("外部表") || said[0].contains("is a foreign table"), "{s:?}");
        })
        .await;
    })
    .await;
}

/// Going on after errors, once a CREATE TABLE of a table with foreign partitions has failed (or
/// failed a transaction, so the table couldn't be checked), each later write to a table of that
/// name, however it is written (`metrics`, `public.metrics`, `bb.metrics`), is checked for the
/// table it names where it runs: after `SET search_path`, `SET LOCAL` and its transaction's end,
/// `set_config(…)`, a savepoint rolled back. Writes to a plain table of that name run (as in
/// 1.18.0); those to the table with foreign partitions don't, and not a row more reaches the
/// other server.
#[tokio::test]
async fn postgres_file_writes_after_search_path_changes() {
    own_db(DbKind::Postgres, "search_path_load", async |env, id, db| {
        with_foreign_partitions(env, id, db, "postgres_file_writes_after_search_path_changes", async |far| {
            let t = env.tab(id).await;
            t.ok("CREATE SCHEMA bb").await;
            t.ok("CREATE TABLE bb.metrics (id int, k int, v text)").await;
            // (what, file, bb.metrics after, plain_log after, skipped, of them not run for `metrics`)
            let cases: [(&str, &str, &str, &str, u64, u64); 11] = [
                (
                    "search_path switched, then back",
                    "BEGIN;\nCREATE TABLE metrics (id int, k int, v text);\nCOMMIT;\n\
                     SET search_path = bb, public;\nINSERT INTO metrics VALUES (5, 1, 'row-bb');\n\
                     SET search_path = public;\nINSERT INTO metrics VALUES (160, 1, 'row-cross-1');\n\
                     INSERT INTO metrics VALUES (2, 3, 'row-cross-3');\nINSERT INTO bb.metrics VALUES (6, 1, 'row-bb-q');\n",
                    "row-bb,row-bb-q",
                    "row-log",
                    3,
                    2,
                ),
                (
                    "search_path switched, then the table written with its schema",
                    "BEGIN;\nCREATE TABLE metrics (id int, k int, v text);\nCOMMIT;\n\
                     SET search_path = bb, public;\nINSERT INTO metrics VALUES (5, 1, 'row-bb');\n\
                     INSERT INTO public.metrics VALUES (161, 1, 'row-cross-2');\n",
                    "row-bb",
                    "row-log",
                    2,
                    1,
                ),
                (
                    "no transaction: search_path switched, then back",
                    "CREATE TABLE metrics (id int, k int, v text);\n\
                     SET search_path = bb, public;\nINSERT INTO metrics VALUES (5, 1, 'row-bb');\n\
                     SET search_path = public;\nINSERT INTO metrics VALUES (162, 1, 'row-cross-4');\n",
                    "row-bb",
                    "row-log",
                    2,
                    1,
                ),
                (
                    "the same CREATE TABLE failing twice",
                    "BEGIN;\nCREATE TABLE metrics (id int, k int, v text);\nCOMMIT;\n\
                     BEGIN;\nCREATE TABLE metrics (id int, k int, v text);\nINSERT INTO metrics VALUES (164, 1, 'row-in-failed');\nCOMMIT;\n\
                     INSERT INTO metrics VALUES (165, 1, 'row-cross-6');\n",
                    "",
                    "row-log",
                    4,
                    1,
                ),
                (
                    "a plain table in one schema, then the CREATE TABLE failing again in the other",
                    "BEGIN;\nCREATE TABLE metrics (id int, k int, v text);\nCOMMIT;\n\
                     SET search_path = bb, public;\nINSERT INTO metrics VALUES (5, 1, 'row-bb');\n\
                     SET search_path = public;\nCREATE TABLE metrics (id int, k int, v text);\nINSERT INTO metrics VALUES (166, 1, 'row-cross-7');\n",
                    "row-bb",
                    "row-log",
                    3,
                    1,
                ),
                (
                    "a savepoint rolled back",
                    "BEGIN;\nSAVEPOINT s;\nCREATE TABLE metrics (id int, k int, v text);\nROLLBACK TO SAVEPOINT s;\n\
                     INSERT INTO metrics VALUES (167, 1, 'row-cross-8');\nSAVEPOINT s2;\nCREATE TABLE plain_log (id int, v text);\n\
                     ROLLBACK TO SAVEPOINT s2;\nINSERT INTO plain_log VALUES (7, 'row-sp');\nCOMMIT;\n",
                    "",
                    "row-log,row-sp",
                    3,
                    1,
                ),
                (
                    "a WITH writing two tables, in the failed transaction and after it",
                    "BEGIN;\nCREATE TABLE metrics (id int, k int, v text);\n\
                     WITH x AS (INSERT INTO plain_log VALUES (8, 'row-cte') RETURNING 1) INSERT INTO metrics SELECT 168, 1, 'row-cross-9' FROM x;\nCOMMIT;\n\
                     WITH x AS (INSERT INTO plain_log VALUES (9, 'row-cte2') RETURNING 1) INSERT INTO metrics SELECT 169, 1, 'row-cross-10' FROM x;\n",
                    "",
                    "row-log",
                    3,
                    1,
                ),
                (
                    "set_config instead of SET",
                    "BEGIN;\nCREATE TABLE metrics (id int, k int, v text);\nCOMMIT;\n\
                     SELECT pg_catalog.set_config('search_path', 'bb', false);\nINSERT INTO metrics VALUES (5, 1, 'row-bb');\n\
                     SELECT pg_catalog.set_config('search_path', 'public', false);\nINSERT INTO metrics VALUES (171, 1, 'row-cross-11');\n",
                    "row-bb",
                    "row-log",
                    2,
                    1,
                ),
                (
                    "a plain table whose CREATE TABLE failed a transaction",
                    "BEGIN;\nCREATE TABLE plain_log (id int, v text);\nINSERT INTO plain_log VALUES (10, 'row-failed');\nCOMMIT;\n\
                     INSERT INTO plain_log VALUES (11, 'row-after');\n",
                    "",
                    "row-log,row-after",
                    2,
                    0,
                ),
                (
                    "created as metrics, written as public.metrics",
                    "BEGIN;\nCREATE TABLE metrics (id int, k int, v text);\nCOMMIT;\n\
                     INSERT INTO public.metrics VALUES (172, 1, 'row-cross-12');\n",
                    "",
                    "row-log",
                    2,
                    1,
                ),
                (
                    "SET LOCAL search_path, then COMMIT",
                    "CREATE TABLE metrics (id int, k int, v text);\n\
                     BEGIN;\nSET LOCAL search_path = bb, public;\nINSERT INTO metrics VALUES (5, 1, 'row-bb');\n\
                     INSERT INTO metrics VALUES (6, 1, 'row-bb2');\nCOMMIT;\nINSERT INTO metrics VALUES (173, 1, 'row-cross-13');\n",
                    "row-bb,row-bb2",
                    "row-log",
                    2,
                    1,
                ),
            ];
            // Every case is tried; the ones that went wrong are listed together.
            let mut wrong = Vec::new();
            for (what, sql, bb, log, skipped, not_run) in cases {
                // Each case from the same rows (a case that went wrong leaves its rows behind).
                t.ok("TRUNCATE bb.metrics").await;
                t.ok("DELETE FROM plain_log WHERE id <> 1").await;
                let read = async |table: &str| t.rows(&format!("SELECT coalesce(string_agg(v, ',' ORDER BY id), '') FROM {table}")).await[0][0].clone();
                let far_before = far_rows(env, id, far).await;
                let public_before = read("public.metrics").await;
                let path = env.dir.join(format!("{}.sql", short()));
                std::fs::write(&path, sql).unwrap();
                let c = open(env, id, Some(db)).await;
                let req = SqlFileRequest { path: path.display().to_string(), encoding: None, skip_errors: true, ask_encoding: false };
                let s = sqlfile::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await;
                let _ = c.close().await;
                let s = s.unwrap_or_else(|e| panic!("{what}: {e:?}"));
                let far_now = far_rows(env, id, far).await;
                if far_now != far_before {
                    wrong.push(format!("{what}: written to the other server, {far_before} -> {far_now}"));
                }
                for (table, want) in [("public.metrics", public_before.as_str()), ("bb.metrics", bb), ("plain_log", log)] {
                    let got = read(table).await;
                    if got != want {
                        wrong.push(format!("{what}: {table} is {got:?}, not {want:?}"));
                    }
                }
                if s.skipped != skipped {
                    wrong.push(format!("{what}: {} skipped, not {skipped}", s.skipped));
                }
                let said: Vec<&String> = s.notes.iter().filter(|n| n.contains("metrics") || n.contains("plain_log")).collect();
                let n = not_run.to_string();
                let right = match not_run {
                    0 => said.is_empty(),
                    _ => {
                        said.len() == 1
                            && (said[0].contains(&format!("{n} 条语句没有执行")) || said[0].contains(&format!("{n} statement")))
                            && (said[0].contains("外部表或有外部表分区，数据在别的服务器上") || said[0].contains("is a foreign table or has foreign partitions, with"))
                    }
                };
                if !right {
                    wrong.push(format!("{what}: said {said:?}, not that {not_run} writes to metrics didn't run"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
            assert_eq!(far_rows(env, id, far).await, r#"[[Text("1/1")]]"#);
            assert_eq!(t.rows("SELECT string_agg(v, ',' ORDER BY id) FROM public.metrics").await, [["row-local,row-far-c,row-far-b"]]);
        })
        .await;
    })
    .await;
}

/// Rows behind row-level security: an account held to the policies reads only some, and the
/// file and the result say so. A superuser (like the table's owner, unless the policies are
/// forced on it) reads them all, and nothing is said.
#[tokio::test]
async fn postgres_rows_behind_row_level_security_are_said_to_be_partial() {
    use futures_util::FutureExt;
    own_db(DbKind::Postgres, "rls_partial", async |env, id, db| {
        let t = env.tab(id).await;
        let reader = format!("rls_reader_{}", short());
        let pw: String = ["not", "-a-", "real", "-pass"].concat();
        run_all(
            &t,
            &format!(
                "CREATE TABLE notes (id int PRIMARY KEY, who text);\
                 INSERT INTO notes VALUES (1, 'row-mine'), (2, 'row-theirs');\
                 ALTER TABLE notes ENABLE ROW LEVEL SECURITY;\
                 CREATE POLICY mine ON notes FOR SELECT USING (who = 'row-mine');\
                 CREATE TABLE open_list (id int PRIMARY KEY, v text);\
                 INSERT INTO open_list VALUES (1, 'row-open');\
                 CREATE ROLE {reader} LOGIN PASSWORD '{pw}';\
                 GRANT SELECT ON ALL TABLES IN SCHEMA public TO {reader}"
            ),
        )
        .await;
        let cfg = env.state.store.get(id).await.unwrap();
        let as_reader = env.add(ConnectionConfig { id: String::new(), user: Some(reader.clone()), ..cfg }, Some(pw)).await;
        let r = std::panic::AssertUnwindSafe(async {
            let export = async |conn: &str, content: Content| {
                let c = open(env, conn, Some(db)).await;
                let req = DumpRequest { content, ..request(env, DbKind::Postgres, db, None) };
                let r = dump::run(c.clone(), DbKind::Postgres, &req, &Job::quiet()).await.unwrap();
                let _ = c.close().await;
                (r.notes, std::fs::read_to_string(&req.path).unwrap())
            };
            for content in [Content::Data, Content::Both] {
                let (notes, text) = export(&as_reader, content).await;
                assert!(text.contains("row-mine") && !text.contains("row-theirs"), "{content:?}: {text}");
                let note: Vec<&String> = notes.iter().filter(|n| n.contains("RLS")).collect();
                assert_eq!(note.len(), 1, "{content:?}: {notes:?}");
                assert!(note[0].contains("notes") && !note[0].contains("open_list") && note[0].contains("BYPASSRLS"), "{content:?}: {notes:?}");
                let head: String = text.lines().take_while(|l| l.starts_with("--")).collect::<Vec<_>>().join("\n");
                assert!(head.contains("RLS") && head.contains("notes") && !head.contains("open_list"), "{content:?}: {head}");
            }
            // Nothing exported that could be missing rows.
            let (notes, text) = export(&as_reader, Content::Structure).await;
            assert!(!notes.iter().any(|n| n.contains("RLS")) && !text.contains("RLS）") && !text.contains("(RLS) is on"), "{notes:?}");
            // All the rows.
            let (notes, text) = export(id, Content::Both).await;
            assert!(text.contains("row-mine") && text.contains("row-theirs"), "{text}");
            assert!(!notes.iter().any(|n| n.contains("RLS")), "{notes:?}");
            assert!(!text.lines().take_while(|l| l.starts_with("--")).any(|l| l.contains("RLS")), "{text}");
        })
        .catch_unwind()
        .await;
        t.ok(&format!("DROP OWNED BY {reader}")).await;
        t.ok(&format!("DROP ROLE {reader}")).await;
        if let Err(p) = r {
            std::panic::resume_unwind(p);
        }
    })
    .await;
}
