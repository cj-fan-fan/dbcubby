//! Safety net (1.12.0): backups before changes, restore, snapshots, outside changes, through
//! the same code the UI calls.
//!
//! SQLite always runs (a temporary database file). PostgreSQL runs with `TEST_PG_URL`, MySQL
//! with `TEST_MYSQL_URL`, MongoDB with `TEST_MONGO_URL`, Redis with `TEST_REDIS_URL`,
//! PgBouncer with `TEST_PGBOUNCER_URL` (see docs/development.md). Objects are named `n112_<random>…` and
//! dropped at the end; backups live in a temporary data directory.
// Tests start their own tasks (the PgBouncer connections), outside any agent call (no language
// scope to keep).
#![allow(clippy::disallowed_methods)]

mod backup_common;

use backup_common::*;
use db_client_lib::backup::before::{Choice, Mode};
use db_client_lib::backup::restore::Request;
use db_client_lib::backup::format::Rec;
use db_client_lib::backup::model::{Content, Op, Source};
use db_client_lib::drivers::DbKind;

/// Every row of a query as text (NULL as "∅"), for exact comparisons.
async fn rows(tab: &Tab<'_>, sql: &str) -> Vec<Vec<String>> {
    tab.rows(sql).await
}

async fn before_change_scenario(env: &Env, conn_id: &str, kind: DbKind) {
    let t = format!("n112_bc_{}", short());
    let tab = env.tab(conn_id).await;
    let int_pk = match kind {
        DbKind::Sqlite => "INTEGER PRIMARY KEY",
        _ => "INT PRIMARY KEY",
    };
    tab.ok(&format!("CREATE TABLE {t} (id {int_pk}, v VARCHAR(40))")).await;
    for i in 1..=50 {
        tab.ok(&format!("INSERT INTO {t} VALUES ({i}, 'n112_canary_v{i}')")).await;
    }
    // 1. A simple UPDATE … WHERE on a keyed table: only the rows it changes, whatever the size.
    let plans = env.plan(&tab, &[format!("UPDATE {t} SET v = 'x' WHERE id <= 3")]).await;
    assert_eq!(plans[0].mode, Mode::Rows, "{kind:?}");
    let before = env.list(conn_id).len();
    tab.run_backup(&format!("UPDATE {t} SET v = 'x' WHERE id <= 3"), Choice::Auto).await.unwrap();
    let list = env.list(conn_id);
    assert_eq!(list.len(), before + 1);
    let e = list.last().unwrap();
    assert_eq!(e.content, Content::Rows);
    assert!(matches!(&e.source, Source::BeforeChange { op: Op::Update, .. }));
    let recs = env.read_all(e);
    let backed: usize = recs.iter().map(|r| if let Rec::Rows(r) = r { r.len() } else { 0 }).sum();
    assert_eq!(backed, 3, "{kind:?}: only the 3 rows");
    // The values backed up are the ones before the change.
    let texts: Vec<String> = recs
        .iter()
        .filter_map(|r| if let Rec::Rows(r) = r { Some(r.clone()) } else { None })
        .flatten()
        .map(|row| format!("{:?}", row))
        .collect();
    assert!(texts.iter().any(|t| t.contains("n112_canary_v1")), "{texts:?}");
    assert_eq!(rows(&tab, &format!("SELECT count(*) FROM {t} WHERE v = 'x'")).await, vec![vec!["3".to_string()]]);

    // 2. DELETE without WHERE: the whole table, within the limit, no question.
    let plans = env.plan(&tab, &[format!("DELETE FROM {t}")]).await;
    assert_eq!(plans[0].mode, Mode::Tables);
    assert!(!plans[0].needs_decision);
    tab.run_backup(&format!("DELETE FROM {t}"), Choice::Auto).await.unwrap();
    let e = env.list(conn_id).last().cloned().unwrap();
    assert_eq!(e.content, Content::Full);
    assert_eq!(e.tables.iter().map(|x| x.rows).sum::<u64>(), 50);

    // 3. Unknown: a DO block / CALL is refused until the user chooses.
    let unknown = match kind {
        DbKind::Postgres => Some(format!("DO $$ BEGIN DELETE FROM {t}; END $$")),
        DbKind::Mysql => Some("CALL n112_nothing()".to_string()),
        _ => None,
    };
    if let Some(u) = unknown {
        let err = tab.run_backup(&u, Choice::Auto).await.unwrap_err();
        assert_eq!(err.code.as_deref(), Some("BACKUP_DECISION"), "{err}");
        if kind == DbKind::Postgres {
            tab.run_backup(&u, Choice::Skip).await.unwrap();
        }
    }

    // 4. Over the limit (1 MB here): the user chooses; Auto refuses with the decision.
    let big = format!("n112_big_{}", short());
    tab.ok(&format!("CREATE TABLE {big} (id {int_pk}, v TEXT)")).await;
    for i in 0..300 {
        let filler: String = (0..500).map(|_| short()).collect::<Vec<_>>().join("");
        tab.ok(&format!("INSERT INTO {big} VALUES ({i}, '{filler}')")).await;
    }
    match kind {
        DbKind::Mysql => tab.ok(&format!("ANALYZE TABLE {big}")).await,
        DbKind::Postgres => tab.ok(&format!("ANALYZE {big}")).await,
        _ => {}
    }
    env.set_limit_before(1);
    let plans = env.plan(&tab, &[format!("DELETE FROM {big}")]).await;
    assert!(plans[0].too_big && plans[0].needs_decision, "{kind:?} {:?}", plans[0]);
    let err = tab.run_backup(&format!("DELETE FROM {big}"), Choice::Auto).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_DECISION"), "{err}");
    assert_eq!(rows(&tab, &format!("SELECT count(*) FROM {big}")).await, vec![vec!["300".to_string()]]);
    // "不备份，继续"
    tab.run_backup(&format!("DELETE FROM {big} WHERE id < 10"), Choice::Skip).await.unwrap();
    env.set_limit_before(200);
    tab.ok(&format!("DROP TABLE {big}")).await;

    // 5. A failing backup stops the change: an unwritable backups directory.
    tab.ok(&format!("DELETE FROM {t}")).await;
    tab.ok(&format!("INSERT INTO {t} VALUES (7, 'keep')")).await;
    env.break_backups(true);
    let err = tab.run_backup(&format!("DELETE FROM {t}"), Choice::Auto).await.unwrap_err();
    env.break_backups(false);
    assert_eq!(err.code.as_deref(), Some("BACKUP_FAILED"), "{err}");
    assert_eq!(rows(&tab, &format!("SELECT count(*) FROM {t}")).await, vec![vec!["1".to_string()]], "not run");

    // 6. Switched off for the connection: no backup.
    env.set_before_change(conn_id, false);
    let n = env.list(conn_id).len();
    tab.run_backup(&format!("DELETE FROM {t}"), Choice::Auto).await.unwrap();
    assert_eq!(env.list(conn_id).len(), n);
    env.set_before_change(conn_id, true);

    // 7. The canary never appears in clear in the backups directory.
    env.assert_no_plaintext(b"n112_canary_");
    tab.ok(&format!("DROP TABLE {t}")).await;
}

#[tokio::test]
async fn before_change_sqlite() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    before_change_scenario(&env, &id, DbKind::Sqlite).await;
}

#[tokio::test]
async fn before_change_postgres() {
    let Some((cfg, pw)) = pg_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    before_change_scenario(&env, &id, DbKind::Postgres).await;
}

#[tokio::test]
async fn before_change_mysql() {
    let Some((cfg, pw)) = mysql_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    before_change_scenario(&env, &id, DbKind::Mysql).await;
}

// ---------------------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------------------

use db_client_lib::backup::restore::Method;

async fn restore_scenario(env: &Env, conn_id: &str, kind: DbKind) {
    let t = format!("n112_rs_{}", short());
    let tab = env.tab(conn_id).await;
    let (int_pk, text) = match kind {
        DbKind::Sqlite => ("INTEGER PRIMARY KEY", "TEXT"),
        _ => ("INT PRIMARY KEY", "VARCHAR(40)"),
    };
    tab.ok(&format!("CREATE TABLE {t} (id {int_pk}, v {text}, n INT)")).await;
    for i in 1..=20 {
        tab.ok(&format!("INSERT INTO {t} VALUES ({i}, 'v{i}', {})", i * 10)).await;
    }
    let all = format!("SELECT id, v, n FROM {t} ORDER BY id");
    let original = tab.rows(&all).await;

    // ---- DELETE everything, a new row arrives, restore keeps it by default.
    tab.run_backup(&format!("DELETE FROM {t}"), Choice::Auto).await.unwrap();
    let full = env.last(conn_id);
    tab.ok(&format!("INSERT INTO {t} VALUES (100, 'new', 1)")).await;
    let req = env.request(conn_id, &full);
    let p = env.preview(&req).await;
    let tp = &p.tables[0];
    assert_eq!(tp.method, Method::Merge, "{kind:?} {tp:?}");
    assert_eq!((tp.new_rows, tp.missing_rows, tp.changed_rows), (Some(1), Some(20), Some(0)), "{tp:?}");
    assert!(p.confirm_name.is_none());
    let out = env.restore(&req).await;
    assert_eq!(out.tables[0].inserted, 20);
    let mut expect = original.clone();
    expect.push(vec!["100".into(), "new".into(), "1".into()]);
    assert_eq!(tab.rows(&all).await, expect, "{kind:?}: rows back, the new one kept");
    // Undo: back to the state just before the restore (only the new row).
    let before = out.before_id.clone().expect("before-restore backup");
    env.undo(conn_id, &before).await;
    assert_eq!(tab.rows(&all).await, vec![vec!["100".to_string(), "new".into(), "1".into()]], "{kind:?}: undo");
    // Restore again, this time deleting the rows added since the backup.
    let req_del = Request { delete_new_rows: true, ..env.request(conn_id, &full) };
    let p = env.preview(&req_del).await;
    assert_eq!(p.tables[0].new_rows, Some(1));
    let out = env.restore(&req_del).await;
    assert_eq!(out.tables[0].deleted, 1);
    assert_eq!(tab.rows(&all).await, original, "{kind:?}: exact");

    // ---- A backup of some rows never deletes anything.
    tab.run_backup(&format!("UPDATE {t} SET v = 'changed', n = NULL WHERE id <= 3"), Choice::Auto).await.unwrap();
    let partial = env.last(conn_id);
    assert_eq!(partial.content, Content::Rows);
    tab.ok(&format!("INSERT INTO {t} VALUES (200, 'later', 2)")).await;
    tab.ok(&format!("UPDATE {t} SET v = 'other' WHERE id = 10")).await;
    let req = Request { delete_new_rows: true, ..env.request(conn_id, &partial) };
    let p = env.preview(&req).await;
    assert!(p.tables[0].partial.is_some());
    assert_eq!(p.tables[0].new_rows, None, "no deletion offered for a partial backup");
    assert_eq!(p.tables[0].changed_rows, Some(3));
    let out = env.restore(&req).await;
    assert_eq!((out.tables[0].updated, out.tables[0].deleted), (3, 0));
    let now = tab.rows(&all).await;
    assert_eq!(now.len(), 21, "{kind:?}: nothing deleted");
    assert_eq!(now[0], original[0]);
    assert_eq!(now[9][1], "other", "rows outside the backup untouched");
    tab.ok(&format!("DELETE FROM {t} WHERE id = 200")).await;
    tab.ok(&format!("UPDATE {t} SET v = 'v10' WHERE id = 10")).await;
    assert_eq!(tab.rows(&all).await, original);

    // ---- TRUNCATE.
    tab.run_backup(&format!("TRUNCATE TABLE {t}"), Choice::Auto).await.ok();
    if kind != DbKind::Sqlite {
        let e = env.last(conn_id);
        env.restore(&env.request(conn_id, &e)).await;
        assert_eq!(tab.rows(&all).await, original, "{kind:?}: truncate");
    }

    // ---- DROP COLUMN: the column comes back with its data.
    tab.run_backup(&format!("ALTER TABLE {t} DROP COLUMN n"), Choice::Auto).await.unwrap();
    let e = env.last(conn_id);
    let p = env.preview(&env.request(conn_id, &e)).await;
    assert!(matches!(p.tables[0].method, Method::AlterMerge | Method::Rebuild), "{kind:?} {:?}", p.tables[0]);
    assert!(!p.tables[0].changes.is_empty());
    env.restore(&env.request(conn_id, &e)).await;
    assert_eq!(tab.rows(&all).await, original, "{kind:?}: drop column");

    // ---- DROP COLUMN in the middle: it comes back last, and the same backup can still be
    // restored again (only the column order differs then).
    tab.run_backup(&format!("ALTER TABLE {t} DROP COLUMN v"), Choice::Auto).await.unwrap();
    let e = env.last(conn_id);
    env.restore(&env.request(conn_id, &e)).await;
    assert_eq!(tab.rows(&all).await, original, "{kind:?}: drop middle column");
    let p = env.preview(&env.request(conn_id, &e)).await;
    assert_ne!(p.tables[0].method, Method::Blocked, "{kind:?}: column order alone blocks {:?}", p.tables[0]);
    env.restore(&env.request(conn_id, &e)).await;
    assert_eq!(tab.rows(&all).await, original, "{kind:?}: restored twice");

    // ---- DROP TABLE: created again from the backup.
    tab.run_backup(&format!("DROP TABLE {t}"), Choice::Auto).await.unwrap();
    let e = env.last(conn_id);
    let p = env.preview(&env.request(conn_id, &e)).await;
    assert_eq!(p.tables[0].method, Method::Create);
    assert!(!p.tables[0].exists);
    let out = env.restore(&env.request(conn_id, &e)).await;
    assert_eq!(tab.rows(&all).await, original, "{kind:?}: drop table");
    // Undo drops the table the restore created.
    env.undo(conn_id, out.before_id.as_deref().unwrap()).await;
    let gone = tab.run_backup(&all, Choice::Skip).await;
    assert!(gone.is_err(), "{kind:?}: undo drops the created table");
    env.restore(&env.request(conn_id, &e)).await;

    // ---- As a new table: the original untouched.
    let req = Request { as_new: true, ..env.request(conn_id, &full) };
    let p = env.preview(&req).await;
    let new = p.tables[0].new_name.clone().unwrap();
    let out = env.restore(&req).await;
    assert_eq!(out.tables[0].new_name.as_deref(), Some(new.as_str()));
    assert_eq!(tab.rows(&format!("SELECT id, v, n FROM {new} ORDER BY id")).await, original, "{kind:?}: new table");
    tab.ok(&format!("DROP TABLE {new}")).await;
    tab.ok(&format!("DROP TABLE {t}")).await;
}

#[tokio::test]
async fn restore_sqlite() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    restore_scenario(&env, &id, DbKind::Sqlite).await;
}

#[tokio::test]
async fn restore_postgres() {
    let Some((cfg, pw)) = pg_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    restore_scenario(&env, &id, DbKind::Postgres).await;
}

#[tokio::test]
async fn restore_mysql() {
    let Some((cfg, pw)) = mysql_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    restore_scenario(&env, &id, DbKind::Mysql).await;
}

// ---------------------------------------------------------------------------------------
// PostgreSQL: what hangs on a table survives (Supabase-like roles, simulated locally)
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn restore_postgres_keeps_grants_rls_triggers_fks_views() {
    let Some((cfg, pw)) = pg_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let tab = env.tab(&id).await;
    let s = short();
    let (t, child, audit, view) = (format!("n112_acc_{s}"), format!("n112_child_{s}"), format!("n112_audit_{s}"), format!("n112_v_{s}"));
    let (anon, authd) = (format!("n112_anon_{s}"), format!("n112_auth_{s}"));
    for r in [&anon, &authd] {
        tab.ok(&format!("CREATE ROLE {r} NOLOGIN")).await;
    }
    tab.ok(&format!("CREATE TYPE n112_mood_{s} AS ENUM ('ok', 'sad')")).await;
    tab.ok(&format!(
        "CREATE TABLE {t} (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, owner text NOT NULL DEFAULT 'x', \
         amount numeric(12,2) CHECK (amount >= 0), tags text[], doc jsonb, raw bytea, at timestamptz, mood n112_mood_{s}, \
         twice bigint GENERATED ALWAYS AS (id * 2) STORED, note varchar(20))"
    ))
    .await;
    tab.ok(&format!("CREATE INDEX ON {t} (owner)")).await;
    tab.ok(&format!("COMMENT ON TABLE {t} IS 'n112 accounts'")).await;
    tab.ok(&format!("CREATE TABLE {audit} (n serial, what text)")).await;
    tab.ok(&format!(
        "CREATE FUNCTION n112_audit_fn_{s}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO {audit} (what) VALUES (TG_OP); RETURN NULL; END $$"
    ))
    .await;
    tab.ok(&format!("CREATE TRIGGER n112_on_{s} AFTER INSERT OR UPDATE OR DELETE ON {t} FOR EACH ROW EXECUTE FUNCTION n112_audit_fn_{s}()")).await;
    tab.ok(&format!("CREATE TRIGGER n112_off_{s} AFTER INSERT ON {t} FOR EACH ROW EXECUTE FUNCTION n112_audit_fn_{s}()")).await;
    tab.ok(&format!("ALTER TABLE {t} DISABLE TRIGGER n112_off_{s}")).await;
    tab.ok(&format!("GRANT SELECT ON {t} TO {anon}")).await;
    tab.ok(&format!("GRANT SELECT, INSERT, UPDATE ON {t} TO {authd}")).await;
    tab.ok(&format!("GRANT UPDATE (note) ON {t} TO {anon}")).await;
    tab.ok(&format!("ALTER TABLE {t} ENABLE ROW LEVEL SECURITY")).await;
    tab.ok(&format!("CREATE POLICY n112_read_{s} ON {t} FOR SELECT TO {anon} USING (owner = current_user)")).await;
    tab.ok(&format!("CREATE POLICY n112_write_{s} ON {t} FOR UPDATE TO {authd} USING (true) WITH CHECK (amount < 1000)")).await;
    tab.ok(&format!("CREATE TABLE {child} (id int PRIMARY KEY, acc bigint REFERENCES {t}(id) ON DELETE CASCADE)")).await;
    tab.ok(&format!("CREATE VIEW {view} AS SELECT id, owner FROM {t}")).await;
    tab.ok(&format!("GRANT SELECT ON {view} TO {anon}")).await;
    for i in 1..=30 {
        tab.ok(&format!(
            "INSERT INTO {t} (owner, amount, tags, doc, raw, at, mood, note) VALUES ('u{i}', {i}.25, ARRAY['a','b{i}',NULL], \
             '{{\"k\": {i}, \"n\": [1, {{\"z\": null}}]}}', '\\x00ff{i:02x}', '2026-12-13 15:20:00.123456+08', 'ok', NULL)"
        ))
        .await;
    }
    tab.ok(&format!("INSERT INTO {child} SELECT id, id FROM {t} WHERE id <= 5")).await;
    let all = format!("SELECT id, owner, amount, tags, doc, encode(raw, 'hex'), at, mood, twice, note FROM {t} ORDER BY id");
    let original = tab.rows(&all).await;
    let audit_count = format!("SELECT count(*) FROM {audit}");
    let state = async |tab: &Tab<'_>| {
        let q = |sql: String| async move { tab.rows(&sql).await };
        vec![
            q(format!("SELECT has_table_privilege('{anon}', '{t}', 'SELECT'), has_table_privilege('{authd}', '{t}', 'UPDATE'), has_column_privilege('{anon}', '{t}', 'note', 'UPDATE'), has_table_privilege('{anon}', '{t}', 'INSERT')")).await,
            q(format!("SELECT relrowsecurity, obj_description(oid, 'pg_class') FROM pg_class WHERE oid = '{t}'::regclass")).await,
            q(format!("SELECT policyname, cmd, qual, with_check FROM pg_policies WHERE tablename = '{t}' ORDER BY 1")).await,
            q(format!("SELECT tgname, tgenabled FROM pg_trigger WHERE tgrelid = '{t}'::regclass AND NOT tgisinternal ORDER BY 1")).await,
            q(format!("SELECT conname, confdeltype FROM pg_constraint WHERE conrelid = '{child}'::regclass AND contype = 'f'")).await,
            q(format!("SELECT has_table_privilege('{anon}', '{view}', 'SELECT')")).await,
        ]
    };
    let before_state = state(&tab).await;

    // Unconditional UPDATE: restored with the triggers paused (no audit rows), still enabled after.
    tab.run_backup(&format!("UPDATE {t} SET note = 'oops'"), Choice::Auto).await.unwrap();
    let e = env.last(&id);
    assert_eq!(e.content, Content::Full, "no WHERE: the whole table");
    let audits = tab.rows(&audit_count).await;
    let req = env.request(&id, &e);
    let p = env.preview(&req).await;
    assert_eq!(p.tables[0].changed_rows, Some(30));
    assert!(p.tables[0].triggers_fire.is_empty(), "owner can pause triggers");
    let out = env.restore(&req).await;
    assert_eq!(out.tables[0].updated, 30);
    assert_eq!(tab.rows(&all).await, original, "exact values: arrays, json, bytea, timestamptz, enum, generated");
    assert_eq!(tab.rows(&audit_count).await, audits, "triggers did not fire during the restore");
    assert_eq!(state(&tab).await, before_state);

    // DROP TABLE … CASCADE: the child's foreign key and the view go with it; all rebuilt.
    tab.run_backup(&format!("DROP TABLE {t} CASCADE"), Choice::Auto).await.unwrap();
    let e = env.last(&id);
    let p = env.preview(&env.request(&id, &e)).await;
    let tp = &p.tables[0];
    assert_eq!(tp.method, Method::Create);
    for kind in ["grant", "rls", "policy", "trigger", "inboundFk", "view", "comment"] {
        assert!(
            tp.rebuild.iter().any(|i| serde_json::to_value(i.kind).unwrap() == kind),
            "{kind} to rebuild: {:?}",
            tp.rebuild
        );
    }
    let out = env.restore(&env.request(&id, &e)).await;
    assert!(out.tables[0].lost.is_empty(), "{:?}", out.tables[0].lost);
    assert_eq!(tab.rows(&all).await, original);
    assert_eq!(state(&tab).await, before_state, "grants, RLS, policies, triggers (and which are off), FK, view grants");
    assert_eq!(tab.rows(&audit_count).await, audits, "triggers created after the rows");
    // The identity continues after the restored rows.
    tab.ok(&format!("INSERT INTO {t} (owner) VALUES ('next')")).await;
    assert_eq!(tab.rows(&format!("SELECT max(id) FROM {t}")).await, vec![vec!["31".to_string()]]);
    // Cascading delete on the restored table still reaches the child.
    tab.ok(&format!("DELETE FROM {t} WHERE id = 1")).await;
    assert_eq!(tab.rows(&format!("SELECT count(*) FROM {child}")).await, vec![vec!["4".to_string()]]);

    // Deleting rows added since the backup: the preview counts the child rows that go too.
    tab.ok(&format!("INSERT INTO {child} VALUES (99, 31)")).await;
    let req = Request { delete_new_rows: true, ..env.request(&id, &e) };
    let p = env.preview(&req).await;
    assert_eq!(p.tables[0].new_rows, Some(1));
    // The child is in the backup too: its new row is counted there, once.
    assert_eq!((p.tables[0].cascade.len(), p.tables[1].new_rows), (0, Some(1)), "{:?}", p.tables);
    let p = env.preview(&Request { tables: vec![p.tables[0].id.clone()], ..req.clone() }).await;
    assert_eq!(p.tables[0].cascade.len(), 1, "{:?}", p.tables[0].cascade);
    assert_eq!((p.tables[0].cascade[0].rows, p.tables[0].cascade[0].action.as_str()), (Some(1), "cascade"));

    // A policy that can't be rebuilt (its function is gone) rolls the whole restore back:
    // never "the rows are back but the table is open to everyone".
    tab.ok(&format!("CREATE FUNCTION n112_ok_{s}() RETURNS boolean LANGUAGE sql AS 'SELECT true'")).await;
    tab.ok(&format!("CREATE POLICY n112_fn_{s} ON {t} FOR SELECT TO {anon} USING (n112_ok_{s}())")).await;
    tab.run_backup(&format!("DROP TABLE {t} CASCADE"), Choice::Auto).await.unwrap();
    let e = env.last(&id);
    tab.ok(&format!("DROP FUNCTION n112_ok_{s}()")).await;
    let n = env.list(&id).len();
    let err = db_client_lib::commands::backup::backup_restore_in(&env.state, &env.request(&id, &e)).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_RLS"), "{err}");
    assert!(tab.run_backup(&format!("SELECT 1 FROM {t}"), Choice::Skip).await.is_err(), "rolled back: no table");
    assert_eq!(env.list(&id).len(), n, "the before-restore backup of a restore that didn't happen is gone");

    tab.ok(&format!("DROP VIEW IF EXISTS {view}")).await;
    tab.ok(&format!("DROP TABLE IF EXISTS {child}, {t}, {audit} CASCADE")).await;
    tab.ok(&format!("DROP FUNCTION n112_audit_fn_{s}()")).await;
    tab.ok(&format!("DROP TYPE n112_mood_{s}")).await;
    for r in [&anon, &authd] {
        tab.ok(&format!("DROP ROLE {r}")).await;
    }
}

// ---------------------------------------------------------------------------------------
// MongoDB and Redis
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mongo_snapshot_and_restore() {
    use mongodb::bson::{doc, oid::ObjectId, spec::BinarySubtype, Binary, DateTime, Decimal128, Document};
    use futures_util::TryStreamExt;
    let Some((mut cfg, pw, url)) = mongo_from_env() else { return };
    let dbn = format!("n112_{}", short());
    cfg.database = Some(dbn.clone());
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let client = mongodb::Client::with_uri_str(&url).await.unwrap();
    let db = client.database(&dbn);
    db.run_command(doc! { "create": "c", "validator": { "$jsonSchema": { "bsonType": "object", "required": ["n"] } } }).await.unwrap();
    let c = db.collection::<Document>("c");
    c.create_index(mongodb::IndexModel::builder().keys(doc! {"email": 1}).options(mongodb::options::IndexOptions::builder().unique(true).name("email_u".to_string()).build()).build()).await.unwrap();
    let docs: Vec<Document> = (0..40)
        .map(|i| {
            doc! {
                "_id": ObjectId::new(), "n": i, "email": format!("n112_canary_{i}@x"),
                "big": i as i64 * 1_000_000_000_000i64, "f": i as f64 / 3.0,
                "dec": Decimal128::from_bytes([i as u8; 16]),
                "at": DateTime::from_millis(1_765_400_000_123 + i as i64),
                "bin": Binary { subtype: BinarySubtype::Generic, bytes: vec![0, 255, i as u8] },
                "nested": { "a": [1, { "b": null, "c": [true, "é"] }], "deep": { "x": { "y": i } } },
            }
        })
        .collect();
    c.insert_many(docs).await.unwrap();
    let all = async || -> Vec<Document> { c.find(doc! {}).sort(doc! {"n": 1}).await.unwrap().try_collect().await.unwrap() };
    let original = all().await;

    let snap = db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, &id).await.unwrap();
    assert!(snap.tables.iter().any(|t| t.name == "c" && t.rows == 40), "{:?}", snap.tables);
    env.assert_no_plaintext(b"n112_canary_");

    // Drop the collection: restore creates it again with validator, index and documents.
    c.drop().await.unwrap();
    let req = env.request(&id, &snap);
    let p = env.preview(&req).await;
    let tp = p.tables.iter().find(|t| t.name == "c").unwrap();
    assert_eq!(tp.method, Method::Create);
    let req = Request { tables: vec![format!("{dbn}.c")], ..req };
    let out = env.restore(&req).await;
    assert_eq!(all().await, original, "exact BSON: ObjectId, Int64, Decimal128, dates, binary, nesting");
    let idx: Vec<String> = c.list_index_names().await.unwrap();
    assert!(idx.contains(&"email_u".to_string()), "{idx:?}");
    assert!(c.insert_one(doc! {"x": 1}).await.is_err(), "validator back");
    // Undo drops what the restore created.
    env.undo(&id, out.before_id.as_deref().unwrap()).await;
    assert!(!db.list_collection_names().await.unwrap().contains(&"c".to_string()));
    env.restore(&req).await;

    // deleteMany + a new document: default keeps the new one; the other option removes it.
    c.delete_many(doc! {"n": {"$lt": 10}}).await.unwrap();
    c.update_one(doc! {"n": 20}, doc! {"$set": {"email": "changed"}}).await.unwrap();
    c.insert_one(doc! {"_id": "later", "n": 999, "email": "later@x"}).await.unwrap();
    let p = env.preview(&req).await;
    let tp = p.tables.iter().find(|t| t.name == "c").unwrap();
    assert_eq!((tp.new_rows, tp.changed_rows, tp.missing_rows), (Some(1), Some(1), Some(10)), "{tp:?}");
    env.restore(&req).await;
    let now = all().await;
    assert_eq!(now.len(), 41);
    assert_eq!(&now[..40], &original[..]);
    env.restore(&Request { delete_new_rows: true, ..req.clone() }).await;
    assert_eq!(all().await, original);
    db.drop().await.unwrap();
}

#[tokio::test]
async fn redis_snapshot_and_restore() {
    let Some((cfg, pw, url)) = redis_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut rc = client.get_multiplexed_async_connection().await.unwrap();
    let p = format!("n112:{}", short());
    let _: () = redis::cmd("SELECT").arg(13).query_async(&mut rc).await.unwrap();
    let mut setup = redis::pipe();
    setup
        .cmd("SET").arg(format!("{p}:s")).arg("n112_canary_v").ignore()
        .cmd("SET").arg(format!("{p}:bin")).arg(vec![0u8, 255, 10]).ignore()
        .cmd("SET").arg(format!("{p}:ttl")).arg("x").arg("PX").arg(600_000).ignore()
        .cmd("HSET").arg(format!("{p}:h")).arg("f").arg("v").arg("g").arg("w").ignore()
        .cmd("RPUSH").arg(format!("{p}:l")).arg("a").arg("b").arg("a").ignore()
        .cmd("SADD").arg(format!("{p}:set")).arg("x").arg("y").ignore()
        .cmd("ZADD").arg(format!("{p}:z")).arg(1.5).arg("m").arg("+inf").arg("n").ignore()
        .cmd("XADD").arg(format!("{p}:st")).arg("1-1").arg("k").arg("v").ignore()
        .cmd("XGROUP").arg("CREATE").arg(format!("{p}:st")).arg("g").arg("0").ignore();
    let _: () = setup.query_async(&mut rc).await.unwrap();
    let keys = ["s", "bin", "ttl", "h", "l", "set", "z", "st"].map(|k| format!("{p}:{k}"));
    let dump = async |rc: &mut redis::aio::MultiplexedConnection| -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for k in &keys {
            let d: Option<Vec<u8>> = redis::cmd("DUMP").arg(k).query_async(rc).await.unwrap();
            out.push(d.unwrap_or_default());
        }
        out
    };
    let original = dump(&mut rc).await;

    let snap = db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, &id).await.unwrap();
    assert!(snap.tables.iter().any(|t| t.name == "db13"), "{:?}", snap.tables);
    env.assert_no_plaintext(b"n112_canary_");

    // Six deleted, two left, one new key: restore db13 → same values and TTL, the new key kept.
    let _: () = redis::cmd("DEL").arg(&keys[2..]).query_async(&mut rc).await.unwrap();
    let _: () = redis::cmd("SET").arg(format!("{p}:new")).arg("1").query_async(&mut rc).await.unwrap();
    let req = Request { tables: vec!["db13".into()], ..env.request(&id, &snap) };
    let pv = env.preview(&req).await;
    let t13 = pv.tables.iter().find(|t| t.id == "db13").unwrap();
    assert_eq!(t13.expired, Some(0));
    assert!(t13.new_rows.unwrap_or(0) >= 1);
    let out = env.restore(&req).await;
    // L5 (Windows tests): keys that were there are put back, not counted as added.
    let d13 = out.tables.iter().find(|t| t.id == "db13").unwrap();
    assert_eq!(d13.inserted, 6, "{d13:?}");
    assert!(d13.updated >= 2, "{d13:?}");
    let now = dump(&mut rc).await;
    // DUMP payloads compare values exactly (the stream's group included).
    assert_eq!(now, original);
    let ttl: i64 = redis::cmd("PTTL").arg(&keys[2]).query_async(&mut rc).await.unwrap();
    assert!(ttl > 500_000 && ttl <= 600_000, "{ttl}");
    let exists: i64 = redis::cmd("EXISTS").arg(format!("{p}:new")).query_async(&mut rc).await.unwrap();
    assert_eq!(exists, 1, "added since: kept");

    let all13: Vec<String> = redis::cmd("KEYS").arg("*").query_async(&mut rc).await.unwrap();
    let mine = all13.iter().all(|k| k.starts_with("n112:"));
    if mine {
        env.restore(&Request { delete_new_rows: true, ..req.clone() }).await;
        let exists: i64 = redis::cmd("EXISTS").arg(format!("{p}:new")).query_async(&mut rc).await.unwrap();
        assert_eq!(exists, 0, "added since: deleted on request");
    }
    let _: () = redis::cmd("DEL").arg(&keys[..]).arg(format!("{p}:new")).query_async(&mut rc).await.unwrap();
}

/// A restore whose writes the server refuses names each key on the card: a key it couldn't
/// write at all is "not restored", one left with some of its commands done "may be there only
/// in part", each with the server's answer apart from the name. The refusals come from an ACL
/// user who may write only some keys and may not set expiry times (Redis 7 or later); its
/// database (10) must hold nothing else.
#[tokio::test]
async fn redis_keys_not_restored_or_written_in_part_are_named() {
    let Some((mut cfg, _, url)) = redis_from_env() else {
        eprintln!("SKIPPED redis_keys_not_restored_or_written_in_part_are_named: TEST_REDIS_URL not set");
        return;
    };
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut rc = client.get_multiplexed_async_connection().await.unwrap();
    let _: () = redis::cmd("SELECT").arg(10).query_async(&mut rc).await.unwrap();
    let size: i64 = redis::cmd("DBSIZE").query_async(&mut rc).await.unwrap();
    if size != 0 {
        eprintln!("SKIPPED redis_keys_not_restored_or_written_in_part_are_named: database 10 is in use");
        return;
    }
    let p = format!("n112:{}", short());
    let user = format!("n112_{}", short());
    let pw = ["n112", "acl", &short()].join("-");
    let set: redis::RedisResult<()> = redis::cmd("ACL")
        .arg("SETUSER").arg(&user).arg("on").arg(format!(">{pw}")).arg("%R~*").arg(format!("%W~{p}:w:*"))
        .arg("+@all").arg("-pexpire").arg("-expire").arg("-pexpireat").arg("-expireat")
        .query_async(&mut rc).await;
    if let Err(e) = set {
        eprintln!("SKIPPED redis_keys_not_restored_or_written_in_part_are_named: no key selectors ({e})");
        return;
    }
    let (ok, part, odd, ro) = (format!("{p}:w:ok"), format!("{p}:w:part"), [format!("{p}:w:").into_bytes(), vec![0xff, 0x00]].concat(), format!("{p}:ro"));
    let mut setup = redis::pipe();
    setup
        .cmd("SET").arg(&ok).arg("a").ignore()
        .cmd("RPUSH").arg(&part).arg("x").arg("y").ignore()
        .cmd("PEXPIRE").arg(&part).arg(600_000).ignore()
        .cmd("RPUSH").arg(&odd).arg("z").ignore()
        .cmd("PEXPIRE").arg(&odd).arg(600_000).ignore()
        .cmd("SET").arg(&ro).arg("b").ignore();
    let _: () = setup.query_async(&mut rc).await.unwrap();

    cfg.user = Some(user.clone());
    cfg.database = Some("10".into());
    let env = Env::new();
    let id = env.add(cfg, Some(pw)).await;
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let kv = conn.key_value().unwrap().clone();
    let e = db_client_lib::commands::backup::before_redis_line(&env.state, &env.state.store.get(&id).await.unwrap(), &kv, 10, "FLUSHDB", Choice::Auto).await.unwrap().expect("a backup of database 10");
    let _ = conn.base().close().await;
    let _: () = redis::cmd("DEL").arg(&ok).arg(&part).arg(&odd).arg(&ro).query_async(&mut rc).await.unwrap();

    let out = env.restore(&Request { tables: vec!["db10".into()], ..env.request(&id, &e) }).await;
    let _: () = redis::cmd("DEL").arg(&ok).arg(&part).arg(&odd).arg(&ro).query_async(&mut rc).await.unwrap();
    let _: () = redis::cmd("ACL").arg("DELUSER").arg(&user).query_async(&mut rc).await.unwrap();

    let d10 = serde_json::to_value(out.tables.iter().find(|t| t.id == "db10").expect("db10")).unwrap();
    assert_eq!(d10["inserted"], 1, "{d10}");
    let lost = d10["lostKeys"].as_array().unwrap_or_else(|| panic!("no lostKeys: {d10}"));
    let find = |name: &str| lost.iter().find(|k| k["name"] == name).unwrap_or_else(|| panic!("{name} not in {d10}"));
    let not_restored = find(&ro);
    assert_eq!(not_restored["partly"], false, "{d10}");
    assert!(not_restored["reason"].as_str().unwrap().contains("NOPERM"), "{d10}");
    let in_part = find(&part);
    assert_eq!(in_part["partly"], true, "{d10}");
    assert!(in_part["reason"].as_str().unwrap().contains("NOPERM"), "{d10}");
    // A name that isn't UTF-8 is shown in hex, as everywhere else.
    assert!(lost.iter().any(|k| k["name"].as_str().unwrap().starts_with("0x") && k["partly"] == true), "{d10}");
    assert_eq!(lost.len(), 3, "{d10}");
    assert_eq!(d10["lostKeyCount"], 3, "{d10}");
    // The error text is not a name: nothing about these keys in the structure list.
    assert!(d10["lost"].as_array().is_none_or(Vec::is_empty), "{d10}");
}

/// `TEST_REDIS_OWN_URL`: a Redis of the test's own (its memory limit is changed for a moment).
fn redis_own_from_env() -> Option<(db_client_lib::store::config::ConnectionConfig, Option<String>, String)> {
    use redis::IntoConnectionInfo;
    let url = std::env::var("TEST_REDIS_OWN_URL").ok().filter(|u| !u.is_empty())?;
    let info = url.as_str().into_connection_info().ok()?;
    let mut cfg = config(DbKind::Redis);
    if let redis::ConnectionAddr::Tcp(host, port) = info.addr() {
        cfg.host = Some(host.clone());
        cfg.port = Some(*port);
    }
    let settings = info.redis_settings();
    cfg.user = settings.username().map(str::to_owned);
    cfg.database = Some("11".into());
    Some((cfg, settings.password().map(str::to_owned), url))
}

/// The memory limit is the whole server's: the tests on `TEST_REDIS_OWN_URL` take turns.
static OWN_REDIS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Runs `body` with the server out of memory (`maxmemory` 1 byte: deleting works, writing is
/// refused), then lifts the limit again, also when `body` fails.
async fn while_full<T>(rc: &mut redis::aio::MultiplexedConnection, body: impl std::future::Future<Output = T>) -> T {
    use futures_util::FutureExt;
    let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory").arg(1).query_async(rc).await.unwrap();
    let r = std::panic::AssertUnwindSafe(body).catch_unwind().await;
    let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory").arg(0).query_async(rc).await.unwrap();
    r.unwrap_or_else(|p| std::panic::resume_unwind(p))
}

/// A restore over keys the server deletes and then won't write again (out of memory): the keys
/// that were there are gone, and the card says so for each, apart from a key it couldn't write at
/// all (a string: one SET, refused whole, the old value stays). The old values are in the "before
/// restore" backup this restore made: undo puts them back. An undo that meets the same refusal
/// loses the restored values the same way and says so; the "before restore" backup it was undoing
/// is still there afterwards, and both undoing again and restoring it from the list put the old
/// values back. Its database (11) must hold nothing else.
#[tokio::test]
async fn redis_keys_deleted_and_not_written_again_are_said_to_be_gone() {
    let Some((cfg, pw, url)) = redis_own_from_env() else {
        skipped("redis_keys_deleted_and_not_written_again_are_said_to_be_gone", "TEST_REDIS_OWN_URL not set");
        return;
    };
    let _turn = OWN_REDIS.lock().await;
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut rc = client.get_multiplexed_async_connection().await.unwrap();
    let _: () = redis::cmd("SELECT").arg(11).query_async(&mut rc).await.unwrap();
    let size: i64 = redis::cmd("DBSIZE").query_async(&mut rc).await.unwrap();
    if size != 0 {
        skipped("redis_keys_deleted_and_not_written_again_are_said_to_be_gone", "database 11 is in use");
        return;
    }
    let p = format!("n112:{}", short());
    let (h, l, st) = (format!("{p}:h"), format!("{p}:l"), format!("{p}:str"));
    let set = |v: &'static str| {
        let mut pipe = redis::pipe();
        pipe.cmd("DEL").arg(&h).arg(&l).ignore()
            .cmd("HSET").arg(&h).arg("f").arg(v).ignore()
            .cmd("RPUSH").arg(&l).arg(v).ignore()
            .cmd("SET").arg(&st).arg(v).ignore();
        pipe
    };
    async fn values(rc: &mut redis::aio::MultiplexedConnection, h: &str, l: &str, st: &str) -> (Option<String>, Vec<String>, Option<String>) {
        let hv: Option<String> = redis::cmd("HGET").arg(h).arg("f").query_async(rc).await.unwrap();
        let lv: Vec<String> = redis::cmd("LRANGE").arg(l).arg(0).arg(-1).query_async(rc).await.unwrap();
        let sv: Option<String> = redis::cmd("GET").arg(st).query_async(rc).await.unwrap();
        (hv, lv, sv)
    }
    let _: () = set("backup").query_async(&mut rc).await.unwrap();
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let kv = conn.key_value().unwrap().clone();
    let e = db_client_lib::commands::backup::before_redis_line(&env.state, &env.state.store.get(&id).await.unwrap(), &kv, 11, "FLUSHDB", Choice::Auto).await.unwrap().expect("a backup of database 11");
    let _ = conn.base().close().await;
    let _: () = set("now").query_async(&mut rc).await.unwrap();
    let req = Request { tables: vec!["db11".into()], ..env.request(&id, &e) };
    let gone_keys = |out: &db_client_lib::backup::restore::Outcome| {
        let d = serde_json::to_value(out.tables.iter().find(|t| t.id == "db11").expect("db11")).unwrap();
        let lost = d["lostKeys"].as_array().cloned().unwrap_or_else(|| panic!("no lostKeys: {d}"));
        let names = |gone: bool| {
            let mut n: Vec<String> = lost.iter().filter(|k| (k["gone"] == true) == gone).map(|k| k["name"].as_str().unwrap().to_owned()).collect();
            n.sort();
            n
        };
        let (gone, kept) = (names(true), names(false));
        assert!(lost.iter().all(|k| k["reason"].as_str().unwrap().starts_with("OOM") && k["partly"] == false), "{d}");
        // Counted on their own too, after a restore and after an undo alike: the card goes by that.
        assert_eq!((d["lostKeyCount"].as_u64(), d["goneKeyCount"].as_u64()), (Some(lost.len() as u64), Some(gone.len() as u64)), "{d}");
        (gone, kept, d)
    };

    let body = async {
        // The restore: the hash and the list are gone, the string keeps what it had.
        let out = while_full(&mut rc, env.restore(&req)).await;
        let (gone, kept, d) = gone_keys(&out);
        assert_eq!((gone, kept), (vec![h.clone(), l.clone()], vec![st.clone()]), "{d}");
        assert_eq!(values(&mut rc, &h, &l, &st).await, (None, vec![], Some("now".into())));
        // The old values are in the "before restore" backup this restore made: undo puts them back.
        let before = out.before_id.clone().expect("a before-restore backup");
        env.undo(&id, &before).await;
        assert_eq!(values(&mut rc, &h, &l, &st).await, (Some("now".into()), vec!["now".into()], Some("now".into())));

        // Restored, then undone while the server is full: the restored values go the same way.
        let out = env.restore(&req).await;
        assert_eq!(values(&mut rc, &h, &l, &st).await, (Some("backup".into()), vec!["backup".into()], Some("backup".into())));
        let before = out.before_id.clone().expect("a before-restore backup");
        let undone = while_full(&mut rc, env.undo(&id, &before)).await;
        let (gone, kept, d) = gone_keys(&undone);
        assert_eq!((gone, kept), (vec![h.clone(), l.clone()], vec![st.clone()]), "{d}");
        // What the undo was putting back is still in the backup it undid, in the list.
        let listed = env.list(&id);
        let b = listed.iter().find(|x| x.id == before).expect("the undone before-restore backup is still listed");
        assert!(matches!(b.source, Source::BeforeRestore { .. }));
        // Restored from the list…
        env.restore(&Request { tables: vec!["db11".into()], ..env.request(&id, b) }).await;
        assert_eq!(values(&mut rc, &h, &l, &st).await, (Some("now".into()), vec!["now".into()], Some("now".into())));
        // …or undone once more: both work.
        let _: () = set("backup").query_async(&mut rc).await.unwrap();
        env.undo(&id, &before).await;
        assert_eq!(values(&mut rc, &h, &l, &st).await, (Some("now".into()), vec!["now".into()], Some("now".into())));
    };
    let r = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(body)).await;
    let _: () = redis::cmd("DEL").arg(&h).arg(&l).arg(&st).query_async(&mut rc).await.unwrap();
    if let Err(panic) = r {
        std::panic::resume_unwind(panic);
    }
}

/// Database 12 of `TEST_REDIS_OWN_URL`, which must hold nothing (a backup of it is restored
/// whole), with a connection to it of the test's own; `None` (said) when it can't run.
async fn own_db12(test: &str) -> Option<(db_client_lib::store::config::ConnectionConfig, Option<String>, redis::aio::MultiplexedConnection)> {
    let Some((mut cfg, pw, url)) = redis_own_from_env() else {
        skipped(test, "TEST_REDIS_OWN_URL not set");
        return None;
    };
    cfg.database = Some("12".into());
    let mut rc = redis::Client::open(url.as_str()).unwrap().get_multiplexed_async_connection().await.unwrap();
    let _: () = redis::cmd("SELECT").arg(12).query_async(&mut rc).await.unwrap();
    let size: i64 = redis::cmd("DBSIZE").query_async(&mut rc).await.unwrap();
    if size != 0 {
        skipped(test, "database 12 is in use");
        return None;
    }
    Some((cfg, pw, rc))
}

/// A hash and a list with value `v`.
async fn hash_and_list(rc: &mut redis::aio::MultiplexedConnection, h: &str, l: &str, v: &str) {
    let _: () = redis::pipe().cmd("DEL").arg(h).arg(l).ignore().cmd("HSET").arg(h).arg("f").arg(v).ignore().cmd("RPUSH").arg(l).arg(v).ignore().query_async(rc).await.unwrap();
}

async fn hash_and_list_values(rc: &mut redis::aio::MultiplexedConnection, h: &str, l: &str) -> (Option<String>, Vec<String>) {
    let hv: Option<String> = redis::cmd("HGET").arg(h).arg("f").query_async(rc).await.unwrap();
    let lv: Vec<String> = redis::cmd("LRANGE").arg(l).arg(0).arg(-1).query_async(rc).await.unwrap();
    (hv, lv)
}

/// An export file of keys `keys` of database 12 as they are now.
async fn export_file(kv: &std::sync::Arc<dyn db_client_lib::drivers::KeyValueConnection>, keys: &[&str]) -> std::path::PathBuf {
    use db_client_lib::drivers::redis::dump::DumpMode;
    let names: Vec<Vec<u8>> = keys.iter().map(|k| k.as_bytes().to_vec()).collect();
    let mut text = String::from("{\"dbClientRedisExport\":1,\"mode\":\"json\",\"db\":12}\n");
    for r in kv.dump_keys(12, &names, DumpMode::Json).await.unwrap() {
        text.push_str(&db_client_lib::transfer::redis::encode_record(&r.expect("there")));
        text.push('\n');
    }
    let path = std::env::temp_dir().join(format!("n112-{}.jsonl", short()));
    std::fs::write(&path, text).unwrap();
    path
}

/// An import overwriting keys while the server is out of memory leaves them gone; the summary
/// names the backup made before the import as the backup list does (its time, where it came
/// from, the database), and restoring that backup from the list puts the old values back. Not
/// named without such a backup (backups off, chose not to back up, or went on without it).
#[tokio::test]
async fn redis_keys_an_import_left_gone_name_the_backup_made_before_it() {
    use db_client_lib::transfer::redis::{import_after, Conflict, RedisImport};
    let test = "redis_keys_an_import_left_gone_name_the_backup_made_before_it";
    let _turn = OWN_REDIS.lock().await;
    let Some((cfg, pw, mut rc)) = own_db12(test).await else { return };
    let p = format!("n112:{}", short());
    let (h, l) = (format!("{p}:h"), format!("{p}:l"));
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let kv = conn.key_value().unwrap().clone();
    hash_and_list(&mut rc, &h, &l, "file").await;
    let path = export_file(&kv, &[&h, &l]).await;
    let body = async {
        hash_and_list(&mut rc, &h, &l, "old").await;
        let saved = env.state.store.get(&id).await.unwrap();
        let e = db_client_lib::commands::backup::before_redis(&env.state, &saved, &kv, 12, None, false, Op::Import, None, Choice::Auto).await.unwrap().expect("a backup before the import");
        let req = RedisImport { db: 12, path: path.to_string_lossy().into_owned(), conflict: Conflict::Replace };
        let job = db_client_lib::transfer::job::Job::quiet();
        let s = while_full(&mut rc, import_after(kv.clone(), &req, Some(&e), &job)).await.unwrap();
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["lost"], 2, "{v}");
        let listed = env.list(&id);
        let b = listed.iter().find(|x| x.id == e.id).expect("the backup before the import is listed");
        assert_eq!(v["before"], serde_json::json!({ "createdMs": b.created_ms, "kind": "redis", "source": { "type": "beforeChange", "op": "import", "targets": [], "statement": null, "client": null }, "tables": [{ "name": "db12" }] }), "{v}");
        assert_eq!(hash_and_list_values(&mut rc, &h, &l).await, (None, vec![]));
        // As the summary says: restored from the list, the old values are back.
        env.restore(&Request { tables: vec!["db12".into()], ..env.request(&id, b) }).await;
        assert_eq!(hash_and_list_values(&mut rc, &h, &l).await, (Some("old".into()), vec!["old".into()]));
        // No backup made for the import: none named.
        let s = while_full(&mut rc, import_after(kv.clone(), &req, None, &job)).await.unwrap();
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!((&v["lost"], v.get("before")), (&2.into(), None), "{v}");
    };
    let r = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(body)).await;
    let _: () = redis::cmd("DEL").arg(&h).arg(&l).query_async(&mut rc).await.unwrap();
    let _ = std::fs::remove_file(&path);
    let _ = conn.base().close().await;
    if let Err(panic) = r {
        std::panic::resume_unwind(panic);
    }
}

/// Lets everything through to `to` until a message with the text set in it (taken once): that one
/// reaches the server, then the connection drops before the answer comes back.
async fn cutting_proxy(to: String) -> (u16, std::sync::Arc<std::sync::Mutex<Option<&'static str>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let text: std::sync::Arc<std::sync::Mutex<Option<&'static str>>> = Default::default();
    let out = text.clone();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let Ok(mut server) = tokio::net::TcpStream::connect(&to).await else { continue };
            let text = text.clone();
            tokio::spawn(async move {
                let (mut a, mut b) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
                loop {
                    tokio::select! {
                        n = client.read(&mut a) => {
                            let Ok(n @ 1..) = n else { return };
                            let found = text.lock().unwrap().take_if(|t| String::from_utf8_lossy(&a[..n]).contains(*t)).is_some();
                            if server.write_all(&a[..n]).await.is_err() { return }
                            if found {
                                // (Time for the server to do it.)
                                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                                return;
                            }
                        }
                        n = server.read(&mut b) => {
                            let Ok(n @ 1..) = n else { return };
                            if client.write_all(&b[..n]).await.is_err() { return }
                        }
                    }
                }
            });
        }
    });
    (port, out)
}

/// The connection drops right after a batch of keys is sent: the error of a restore, and of an
/// import overwriting keys, says part of the batch may have been done (`partBatch`) and names the
/// backup made just before, which has the old values (up to 2.0.0 there was only the connection
/// error); restored from the list, it puts them back. Test data overwriting keys says the same,
/// with no backup to name; keys that are there skipped: nothing was deleted. Keys that batches
/// written before it left gone are said too (see `earlier_batches_left_gone`), on one server,
/// behind sentinels and in a cluster.
#[tokio::test]
async fn redis_a_batch_the_connection_dropped_in_names_the_backup_with_the_old_values() {
    let test = "redis_a_batch_the_connection_dropped_in_names_the_backup_with_the_old_values";
    let _turn = OWN_REDIS.lock().await;
    cut_by_a_proxy(test).await;
    for t in own_redis_all(test) {
        earlier_batches_left_gone(test, &t).await;
    }
}

/// The cases cut by [`cutting_proxy`] in front of `TEST_REDIS_OWN_URL`.
async fn cut_by_a_proxy(test: &str) {
    let Some((cfg, pw, mut rc)) = own_db12(test).await else { return };
    let (port, cut) = cutting_proxy(format!("{}:{}", cfg.host.clone().unwrap(), cfg.port.unwrap())).await;
    let p = format!("n112:{}", short());
    let (h, l) = (format!("{p}:h"), format!("{p}:l"));
    let env = Env::new();
    let id = env.add(db_client_lib::store::config::ConnectionConfig { host: Some("127.0.0.1".into()), port: Some(port), ..cfg }, pw).await;
    let path = {
        let conn = env.state.open_dedicated(&id, None).await.unwrap();
        hash_and_list(&mut rc, &h, &l, "file").await;
        let path = export_file(conn.key_value().unwrap(), &[&h, &l]).await;
        let _ = conn.base().close().await;
        path
    };
    let part = |e: &db_client_lib::error::DbError| e.data.as_ref().map(|d| (d.get("partBatch").cloned(), d.get("before").cloned()));
    let body = async {
        // A restore.
        hash_and_list(&mut rc, &h, &l, "backup").await;
        let conn = env.state.open_dedicated(&id, None).await.unwrap();
        let kv = conn.key_value().unwrap().clone();
        let e = db_client_lib::commands::backup::before_redis_line(&env.state, &env.state.store.get(&id).await.unwrap(), &kv, 12, "FLUSHDB", Choice::Auto).await.unwrap().expect("a backup of database 12");
        let _ = conn.base().close().await;
        hash_and_list(&mut rc, &h, &l, "now").await;
        *cut.lock().unwrap() = Some("HSET");
        let err = db_client_lib::commands::backup::backup_restore_in(&env.state, &Request { tables: vec!["db12".into()], ..env.request(&id, &e) }).await.unwrap_err();
        let (batch, before) = part(&err).unwrap_or_else(|| panic!("{err:?}"));
        assert_eq!(batch, Some(serde_json::json!({ "replace": true })), "{err:?}");
        let listed = env.list(&id);
        let b = listed.iter().find(|x| matches!(x.source, Source::BeforeRestore { .. })).expect("a before-restore backup");
        let before = before.unwrap_or_else(|| panic!("{err:?}"));
        assert_eq!((&before["createdMs"], &before["source"]["type"]), (&b.created_ms.into(), &"beforeRestore".into()), "{before}");
        // As it says: restored from the list, the values from before the restore are back.
        env.restore(&Request { tables: vec!["db12".into()], ..env.request(&id, b) }).await;
        assert_eq!(hash_and_list_values(&mut rc, &h, &l).await, (Some("now".into()), vec!["now".into()]));

        // An import overwriting keys, after its backup.
        use db_client_lib::transfer::redis::{import_after, Conflict, RedisImport};
        let conn = env.state.open_dedicated(&id, None).await.unwrap();
        let kv = conn.key_value().unwrap().clone();
        let saved = env.state.store.get(&id).await.unwrap();
        let e = db_client_lib::commands::backup::before_redis(&env.state, &saved, &kv, 12, None, false, Op::Import, None, Choice::Auto).await.unwrap().expect("a backup before the import");
        let req = RedisImport { db: 12, path: path.to_string_lossy().into_owned(), conflict: Conflict::Replace };
        *cut.lock().unwrap() = Some("HSET");
        let err = import_after(kv.clone(), &req, Some(&e), &db_client_lib::transfer::job::Job::quiet()).await.unwrap_err();
        let _ = conn.base().close().await;
        let (batch, before) = part(&err).unwrap_or_else(|| panic!("{err:?}"));
        assert_eq!(batch, Some(serde_json::json!({ "replace": true })), "{err:?}");
        let before = before.unwrap_or_else(|| panic!("{err:?}"));
        assert_eq!((&before["createdMs"], &before["source"]["op"], &before["tables"]), (&e.created_ms.into(), &"import".into(), &serde_json::json!([{ "name": "db12" }])), "{before}");
        assert_eq!(hash_and_list_values(&mut rc, &h, &l).await, (Some("file".into()), vec!["file".into()]));
        env.restore(&Request { tables: vec!["db12".into()], ..env.request(&id, &e) }).await;
        assert_eq!(hash_and_list_values(&mut rc, &h, &l).await, (Some("now".into()), vec!["now".into()]));

        // Without the backup, and keys that are there skipped.
        let conn = env.state.open_dedicated(&id, None).await.unwrap();
        let kv = conn.key_value().unwrap().clone();
        let _: () = redis::cmd("DEL").arg(&h).query_async(&mut rc).await.unwrap();
        *cut.lock().unwrap() = Some("HSET");
        let err = import_after(kv.clone(), &req, None, &db_client_lib::transfer::job::Job::quiet()).await.unwrap_err();
        assert_eq!(part(&err), Some((Some(serde_json::json!({ "replace": true })), None)), "{err:?}");
        let _ = conn.base().close().await;
        let conn = env.state.open_dedicated(&id, None).await.unwrap();
        let kv = conn.key_value().unwrap().clone();
        let _: () = redis::cmd("DEL").arg(&h).query_async(&mut rc).await.unwrap();
        *cut.lock().unwrap() = Some("HSET");
        let skip = RedisImport { conflict: Conflict::Skip, ..req.clone() };
        let err = import_after(kv.clone(), &skip, Some(&e), &db_client_lib::transfer::job::Job::quiet()).await.unwrap_err();
        let _ = conn.base().close().await;
        assert_eq!(part(&err).and_then(|(b, _)| b), Some(serde_json::json!({ "replace": false })), "{err:?}");

        // Test data overwriting keys.
        let conn = env.state.open_dedicated(&id, None).await.unwrap();
        let kv = conn.key_value().unwrap().clone();
        let gen: db_client_lib::datagen::redis::RedisRequest = serde_json::from_value(serde_json::json!({ "db": 12, "keyType": "hash", "pattern": format!("{p}:g{{seq}}"), "count": 3, "value": "{{name}}", "replace": true })).unwrap();
        *cut.lock().unwrap() = Some("HSET");
        let err = db_client_lib::datagen::redis::run(kv.clone(), &gen, &db_client_lib::transfer::job::Job::quiet()).await.unwrap_err();
        let _ = conn.base().close().await;
        assert_eq!(part(&err), Some((Some(serde_json::json!({ "replace": true })), None)), "{err:?}");
        // Cut in its second batch (of two keys), after the first left both its keys gone: the
        // error says them, as the summary would have.
        let conn = env.state.open_dedicated(&id, None).await.unwrap();
        let kv = conn.key_value().unwrap().clone();
        for g in ["g1", "g2"] {
            let _: () = redis::cmd("HSET").arg(format!("{p}:{g}")).arg("f").arg("old").query_async(&mut rc).await.unwrap();
        }
        let gen: db_client_lib::datagen::redis::RedisRequest = serde_json::from_value(serde_json::json!({ "db": 12, "keyType": "hash", "pattern": format!("{p}:g{{seq}}"), "count": 4, "batchSize": 2, "value": "{{name}}", "replace": true })).unwrap();
        *cut.lock().unwrap() = Some(Box::leak(format!("{p}:g3").into_boxed_str()));
        let err = while_full(&mut rc, db_client_lib::datagen::redis::run(kv.clone(), &gen, &db_client_lib::transfer::job::Job::quiet())).await.unwrap_err();
        let _ = conn.base().close().await;
        let d = err.data.as_deref().cloned().unwrap_or_default();
        assert_eq!((&d["partBatch"], d.get("before")), (&serde_json::json!({ "replace": true }), None), "{err:?}");
        let gone = &d["earlier"]["gone"];
        assert_eq!((&gone["count"], &gone["keys"]), (&2.into(), &serde_json::json!([format!("{p}:g1"), format!("{p}:g2")])), "{err:?}");
        assert!(gone["reason"].as_str().is_some_and(|r| r.starts_with("OOM")), "{err:?}");
    };
    let r = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(body)).await;
    let _: () = redis::cmd("DEL").arg(&h).arg(&l).arg(format!("{p}:g1")).arg(format!("{p}:g2")).arg(format!("{p}:g3")).arg(format!("{p}:g4")).query_async(&mut rc).await.unwrap();
    let _ = std::fs::remove_file(&path);
    if let Err(panic) = r {
        std::panic::resume_unwind(panic);
    }
}

/// A Redis of the test's own: one server (`TEST_REDIS_OWN_URL`, database 12), sentinels
/// (`TEST_REDIS_SENTINEL_OWN`, database 12 too) or a cluster (`TEST_REDIS_CLUSTER_OWN`, database
/// 0). Tests change their limits for a moment.
struct OwnRedis {
    what: &'static str,
    cfg: db_client_lib::store::config::ConnectionConfig,
    pw: Option<String>,
    sentinel_pw: Option<String>,
    db: u32,
}

/// Those of the three that are set; each one that isn't is said.
fn own_redis_all(test: &str) -> Vec<OwnRedis> {
    use db_client_lib::store::config::{RedisMode, RedisTopology};
    use redis::IntoConnectionInfo;
    let var = |name: &str| std::env::var(name).ok().filter(|u| !u.is_empty());
    let mut out = Vec::new();
    match redis_own_from_env() {
        Some((mut cfg, pw, _)) => {
            cfg.database = Some("12".into());
            out.push(OwnRedis { what: "one server", cfg, pw, sentinel_pw: None, db: 12 });
        }
        None => skipped(test, "TEST_REDIS_OWN_URL not set"),
    }
    match var("TEST_REDIS_SENTINEL_OWN") {
        // redis-sentinel://[:sentinel password@]host:port,host:port/master?password=…&user=…
        Some(url) => {
            let rest = url.strip_prefix("redis-sentinel://").expect("TEST_REDIS_SENTINEL_OWN starts with redis-sentinel://");
            let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
            let (auth, rest) = rest.rsplit_once('@').map_or((None, rest), |(a, r)| (Some(a), r));
            let (hosts, master) = rest.split_once('/').expect("TEST_REDIS_SENTINEL_OWN names the master");
            let param = |name: &str| query.split('&').find_map(|p| p.strip_prefix(name)?.strip_prefix('=')).map(str::to_owned);
            let mut cfg = config(DbKind::Redis);
            cfg.user = param("user");
            cfg.database = Some("12".into());
            cfg.redis = Some(RedisTopology { mode: RedisMode::Sentinel, nodes: hosts.split(',').map(str::to_owned).collect(), master_name: Some(master.to_owned()) });
            let sentinel_pw = auth.map(|a| a.trim_start_matches(':').to_owned()).filter(|p| !p.is_empty());
            out.push(OwnRedis { what: "sentinels", cfg, pw: param("password"), sentinel_pw, db: 12 });
        }
        None => skipped(test, "TEST_REDIS_SENTINEL_OWN not set"),
    }
    match var("TEST_REDIS_CLUSTER_OWN") {
        Some(url) => {
            let info = url.as_str().into_connection_info().expect("TEST_REDIS_CLUSTER_OWN");
            let redis::ConnectionAddr::Tcp(host, port) = info.addr() else { panic!("TEST_REDIS_CLUSTER_OWN: plain TCP only") };
            let mut cfg = config(DbKind::Redis);
            cfg.user = info.redis_settings().username().map(str::to_owned);
            cfg.redis = Some(RedisTopology { mode: RedisMode::Cluster, nodes: vec![format!("{host}:{port}")], master_name: None });
            out.push(OwnRedis { what: "a cluster", cfg, pw: info.redis_settings().password().map(str::to_owned), sentinel_pw: None, db: 0 });
        }
        None => skipped(test, "TEST_REDIS_CLUSTER_OWN not set"),
    }
    out
}

/// Runs `body` with every master in `masters` out of memory (as [`while_full`]) and taking no value
/// over 1 MiB (`proto-max-bulk-len`): a longer one makes the server answer an error and drop the
/// connection, the commands after it in the batch not done. Lifts both afterwards, also when
/// `body` fails.
async fn while_full_and_short<T>(t: &OwnRedis, masters: &[String], body: impl std::future::Future<Output = T>) -> T {
    use futures_util::FutureExt;
    let mut conns = Vec::new();
    for m in masters {
        let auth = match (&t.cfg.user, &t.pw) {
            (Some(u), Some(pw)) => format!("{u}:{pw}@"),
            (None, Some(pw)) => format!(":{pw}@"),
            _ => String::new(),
        };
        let mut c = redis::Client::open(format!("redis://{auth}{m}")).unwrap().get_multiplexed_async_connection().await.unwrap();
        let was: Vec<String> = redis::cmd("CONFIG").arg("GET").arg("proto-max-bulk-len").query_async(&mut c).await.unwrap();
        let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory").arg(1).arg("proto-max-bulk-len").arg("1mb").query_async(&mut c).await.unwrap();
        conns.push((c, was[1].clone()));
    }
    let r = std::panic::AssertUnwindSafe(body).catch_unwind().await;
    for (c, was) in &mut conns {
        let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory").arg(0).arg("proto-max-bulk-len").arg(was.as_str()).query_async(c).await.unwrap();
    }
    r.unwrap_or_else(|p| std::panic::resume_unwind(p))
}

/// A batch the connection dropped in, after the first batch left keys gone (lists overwritten while
/// the servers are out of memory: deleted, and not written again). The error says those too, how
/// many and the first few, with the server's answer: for an import, with the backup made before it
/// named and without one, and for a restore. Restored from the list, the backup named puts them
/// back. The second batch starts with a value longer than the servers take (see
/// [`while_full_and_short`]), more keys after it (in a cluster on the same node, by their hash tag).
async fn earlier_batches_left_gone(test: &str, t: &OwnRedis) {
    use db_client_lib::drivers::keyvalue::{KvBytes, WriteOp};
    use db_client_lib::drivers::redis::dump::{Body, DumpMode, KeyRecord};
    use db_client_lib::transfer::redis::{encode_record, import_after, Conflict, RedisImport};
    let (what, db) = (t.what, t.db);
    let env = Env::new();
    let id = env.add(t.cfg.clone(), t.pw.clone()).await;
    if let Some(spw) = &t.sentinel_pw {
        env.state.secrets.set_password(&db_client_lib::connect::slot::sentinel(&id), spw).unwrap();
    }
    let open = || async { env.state.open_dedicated(&id, None).await.unwrap_or_else(|e| panic!("{what}: {e:?}")) };
    let conn = open().await;
    let kv = conn.key_value().unwrap().clone();
    let cluster = t.cfg.redis.as_ref().is_some_and(|r| r.mode == db_client_lib::store::config::RedisMode::Cluster);
    if !cluster && kv.databases().await.unwrap().iter().any(|d| d.index == db && d.keys > 0) {
        skipped(test, &format!("database {db} of {what} is in use"));
        return;
    }
    let masters: Vec<String> = match (&t.cfg.host, t.cfg.port) {
        (Some(h), Some(p)) if t.cfg.redis.is_none() => vec![format!("{h}:{p}")],
        _ => kv.nodes().await.unwrap().into_iter().filter(|n| n.role == "master").map(|n| n.address).collect(),
    };
    assert!(!masters.is_empty(), "{what}");
    let p = format!("n112:{}", short());
    let tag = format!("{{{p}}}");
    let lists: Vec<String> = (0..10).map(|i| format!("{p}:l{i}")).collect();
    let strings: Vec<String> = (0..490).map(|i| format!("{p}:s{i:03}")).collect();
    let long = format!("{tag}:long");
    let after: Vec<String> = (0..5).map(|i| format!("{tag}:after{i}")).collect();
    let names: Vec<String> = lists.iter().chain(&strings).chain([&long]).chain(&after).cloned().collect();
    let list = |k: &str, v: &str| KeyRecord { key: k.as_bytes().to_vec(), key_type: "list".into(), ttl_ms: -1, body: Body::List(vec![v.as_bytes().to_vec()]) };
    let string = |k: &str, v: &[u8]| KeyRecord { key: k.as_bytes().to_vec(), key_type: "string".into(), ttl_ms: -1, body: Body::String(v.to_vec()) };
    let all = |v: &str| -> Vec<KeyRecord> {
        let mut r: Vec<KeyRecord> = lists.iter().map(|k| list(k, v)).collect();
        r.extend(strings.iter().map(|k| string(k, v.as_bytes())));
        r.push(string(&long, &vec![b'x'; 2 << 20]));
        r.extend(after.iter().map(|k| list(k, v)));
        r
    };
    let lists_now = |kv: std::sync::Arc<dyn db_client_lib::drivers::KeyValueConnection>| {
        let keys: Vec<Vec<u8>> = lists.iter().map(|k| k.as_bytes().to_vec()).collect();
        async move {
            kv.dump_keys(db, &keys, DumpMode::Json).await.unwrap().into_iter().map(|r| r.map(|r| r.body)).collect::<Vec<_>>()
        }
    };
    let lists_with = |v: &str| vec![Some(Body::List(vec![v.as_bytes().to_vec()])); 10];
    let gone_said = |err: &db_client_lib::error::DbError| {
        let d = err.data.as_deref().cloned().unwrap_or_default();
        assert_eq!(d["partBatch"], serde_json::json!({ "replace": true }), "{what}: {err:?}");
        let gone = &d["earlier"]["gone"];
        assert_eq!((&gone["count"], &gone["keys"]), (&10.into(), &serde_json::json!(lists[..5])), "{what}: {err:?}");
        assert!(gone["reason"].as_str().is_some_and(|r| r.starts_with("OOM")), "{what}: {err:?}");
        assert_eq!(d["earlier"].get("partly"), None, "{what}: {err:?}");
        d
    };
    let mut text = format!("{{\"dbClientRedisExport\":1,\"mode\":\"json\",\"db\":{db}}}\n");
    for r in all("file") {
        text.push_str(&encode_record(&r));
        text.push('\n');
    }
    let path = std::env::temp_dir().join(format!("n112-{}.jsonl", short()));
    std::fs::write(&path, text).unwrap();

    let body = async {
        // An import, after its backup: the lists are there.
        let old: Vec<KeyRecord> = lists.iter().map(|k| list(k, "old")).collect();
        kv.restore_keys(db, &old, true).await.unwrap();
        let saved = env.state.store.get(&id).await.unwrap();
        let e = db_client_lib::commands::backup::before_redis(&env.state, &saved, &kv, db, None, false, Op::Import, None, Choice::Auto).await.unwrap().expect("a backup before the import");
        let req = RedisImport { db, path: path.to_string_lossy().into_owned(), conflict: Conflict::Replace };
        let conn = open().await;
        let err = while_full_and_short(t, &masters, import_after(conn.key_value().unwrap().clone(), &req, Some(&e), &db_client_lib::transfer::job::Job::quiet())).await.unwrap_err();
        let _ = conn.base().close().await;
        let d = gone_said(&err);
        assert_eq!(d["before"]["createdMs"], e.created_ms, "{what}: {err:?}");
        assert_eq!(lists_now(kv.clone()).await, vec![None; 10], "{what}");
        // As it says: restored from the list, they are back.
        env.restore(&Request { tables: vec![format!("db{db}")], ..env.request(&id, &e) }).await;
        assert_eq!(lists_now(kv.clone()).await, lists_with("old"), "{what}");

        // The same import without a backup: no backup named, the keys gone said all the same.
        let conn = open().await;
        let err = while_full_and_short(t, &masters, import_after(conn.key_value().unwrap().clone(), &req, None, &db_client_lib::transfer::job::Job::quiet())).await.unwrap_err();
        let _ = conn.base().close().await;
        assert_eq!(gone_said(&err).get("before"), None, "{what}: {err:?}");

        // A restore of a backup of these keys in this order.
        kv.restore_keys(db, &all("backup"), true).await.unwrap();
        let keys: Vec<Vec<u8>> = names.iter().map(|k| k.as_bytes().to_vec()).collect();
        let b = db_client_lib::commands::backup::before_redis(&env.state, &saved, &kv, db, Some(keys), false, Op::RedisWrite, None, Choice::Auto).await.unwrap().expect("a backup of the keys");
        let now: Vec<KeyRecord> = lists.iter().map(|k| list(k, "now")).collect();
        kv.restore_keys(db, &now, true).await.unwrap();
        let err = while_full_and_short(t, &masters, db_client_lib::commands::backup::backup_restore_in(&env.state, &Request { tables: vec![format!("db{db}")], ..env.request(&id, &b) })).await.unwrap_err();
        let d = gone_said(&err);
        assert_eq!(d["before"]["source"]["type"], "beforeRestore", "{what}: {err:?}");
        assert_eq!(lists_now(kv.clone()).await, vec![None; 10], "{what}");
        let listed = env.list(&id);
        let before = listed.iter().find(|x| serde_json::json!(x.created_ms) == d["before"]["createdMs"]).expect("the backup named is listed");
        env.restore(&Request { tables: vec![format!("db{db}")], ..env.request(&id, before) }).await;
        assert_eq!(lists_now(kv.clone()).await, lists_with("now"), "{what}");
    };
    let r = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(body)).await;
    let keys = names.iter().map(|k| KvBytes::from_vec(k.as_bytes().to_vec())).collect();
    kv.write(db, &WriteOp::Delete { keys }).await.unwrap();
    let _ = std::fs::remove_file(&path);
    let _ = conn.base().close().await;
    if let Err(panic) = r {
        std::panic::resume_unwind(panic);
    }
}

/// Database 12 of `TEST_REDIS_OWN_URL` reached through [`cutting_proxy`], holding a hash, a list
/// and a string, and a backup of it all; `None` (said) when it can't run.
struct Proxied {
    env: Env,
    id: String,
    rc: redis::aio::MultiplexedConnection,
    cut: std::sync::Arc<std::sync::Mutex<Option<&'static str>>>,
    p: String,
    backup: db_client_lib::backup::model::Entry,
}

impl Proxied {
    async fn new(test: &str) -> Option<Self> {
        let (cfg, pw, mut rc) = own_db12(test).await?;
        let (port, cut) = cutting_proxy(format!("{}:{}", cfg.host.clone().unwrap(), cfg.port.unwrap())).await;
        let p = format!("n112:{}", short());
        let env = Env::new();
        let id = env.add(db_client_lib::store::config::ConnectionConfig { host: Some("127.0.0.1".into()), port: Some(port), ..cfg }, pw).await;
        hash_and_list(&mut rc, &format!("{p}:h"), &format!("{p}:l"), "backup").await;
        let _: () = redis::cmd("SET").arg(format!("{p}:m")).arg("backup").query_async(&mut rc).await.unwrap();
        let conn = env.state.open_dedicated(&id, None).await.unwrap();
        let kv = conn.key_value().unwrap().clone();
        let backup = db_client_lib::commands::backup::before_redis_line(&env.state, &env.state.store.get(&id).await.unwrap(), &kv, 12, "FLUSHDB", Choice::Auto).await.unwrap().expect("a backup of database 12");
        let _ = conn.base().close().await;
        Some(Self { env, id, rc, cut, p, backup })
    }

    fn keys(&self) -> (String, String, String) {
        let p = &self.p;
        (format!("{p}:h"), format!("{p}:l"), format!("{p}:m"))
    }

    fn restore_req(&self) -> Request {
        Request { tables: vec!["db12".into()], ..self.env.request(&self.id, &self.backup) }
    }

    /// Deletes every key of the test's, then fails as `r` did.
    async fn end(mut self, r: std::thread::Result<()>) {
        let mut keys = vec![];
        let mut cursor = 0u64;
        loop {
            let (next, got): (u64, Vec<String>) = redis::cmd("SCAN").arg(cursor).arg("MATCH").arg(format!("{}:*", self.p)).query_async(&mut self.rc).await.unwrap();
            keys.extend(got);
            if next == 0 {
                break;
            }
            cursor = next;
        }
        if !keys.is_empty() {
            let _: () = redis::cmd("DEL").arg(&keys).query_async(&mut self.rc).await.unwrap();
        }
        if let Err(panic) = r {
            std::panic::resume_unwind(panic);
        }
    }
}

fn err_data(e: &db_client_lib::error::DbError) -> serde_json::Value {
    e.data.as_deref().cloned().unwrap_or_default()
}

/// The connection drops while the keys a restore made are being deleted at the end of an undo,
/// after the writing back left keys gone (a hash and a list, the server out of memory): the error
/// doesn't say all is back as it was before the restore (up to 2.0.0 it did), it names the keys
/// not written back and the backup with their values (the "before restore" one being undone);
/// restored from the list, that backup puts them back. Everything written back: the same error
/// says so, word for word as before.
#[tokio::test]
async fn redis_undo_cut_while_deleting_what_the_restore_made_names_the_keys_not_written_back() {
    use db_client_lib::commands::backup::{backup_undo_in, backup_undo_preview_in};
    let test = "redis_undo_cut_while_deleting_what_the_restore_made_names_the_keys_not_written_back";
    let _turn = OWN_REDIS.lock().await;
    let Some(mut t) = Proxied::new(test).await else { return };
    let (h, l, m) = t.keys();
    let body = async {
        let (env, id) = (&t.env, t.id.as_str());
        let undo_cut = |before: String| async move {
            let pv = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
            let n = db_client_lib::backup::restore::rows_to_delete(&pv);
            backup_undo_in(&env.state, id, &before, true, None, Some(n), false).await.unwrap_err()
        };
        // Restored over other values, the string made by it; undone while the server is full: the
        // hash and the list are deleted and not written back, then the deleting of the string is
        // cut.
        hash_and_list(&mut t.rc, &h, &l, "now").await;
        let _: () = redis::cmd("DEL").arg(&m).query_async(&mut t.rc).await.unwrap();
        let before = env.restore(&t.restore_req()).await.before_id.expect("a before-restore backup");
        *t.cut.lock().unwrap() = Some("UNLINK");
        let err = while_full(&mut t.rc, undo_cut(before.clone())).await;
        assert!(!err.message.contains("已经回到恢复之前"), "{err:?}");
        assert!(err.message.contains(&h) && err.message.contains(&l), "the keys not written back are named: {err:?}");
        assert_eq!(hash_and_list_values(&mut t.rc, &h, &l).await, (None, vec![]));
        let listed = env.list(id);
        let undone = listed.iter().find(|x| x.id == before).expect("the undone before-restore backup is listed");
        let from = &err_data(&err)["notBack"]["from"];
        assert_eq!((&from["createdMs"], &from["source"]["type"]), (&undone.created_ms.into(), &"beforeRestore".into()), "{err:?}");
        // As it says: restored from the list, they are back.
        env.restore(&Request { tables: vec!["db12".into()], ..env.request(id, undone) }).await;
        assert_eq!(hash_and_list_values(&mut t.rc, &h, &l).await, (Some("now".into()), vec!["now".into()]));

        // The same undo with everything written back: as before.
        let before = env.restore(&t.restore_req()).await.before_id.expect("a before-restore backup");
        *t.cut.lock().unwrap() = Some("UNLINK");
        let err = undo_cut(before).await;
        assert!(err.message.contains("恢复改过的那些已经回到恢复之前的样子。"), "{err:?}");
        assert_eq!(err_data(&err).get("notBack"), None, "{err:?}");
        assert_eq!(hash_and_list_values(&mut t.rc, &h, &l).await, (Some("now".into()), vec!["now".into()]));
    };
    let r = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(body)).await;
    t.end(r).await;
}

/// A restore deleting the keys not in the backup, cut while deleting them, after the writing left
/// keys gone (a hash and a list, the server out of memory): the error says how far the deleting
/// got, names the backup made just before and the keys the writing left gone (up to 2.0.0 there
/// was only the connection error); restored from the list, that backup puts back the values and
/// the keys deleted.
#[tokio::test]
async fn redis_restore_cut_while_deleting_new_keys_says_how_far_it_got() {
    use db_client_lib::commands::backup::{backup_preview_in, backup_restore_in};
    let test = "redis_restore_cut_while_deleting_new_keys_says_how_far_it_got";
    let _turn = OWN_REDIS.lock().await;
    let Some(mut t) = Proxied::new(test).await else { return };
    let (h, l, _) = t.keys();
    let new: Vec<String> = (1..=3).map(|i| format!("{}:new{i}", t.p)).collect();
    let body = async {
        let (env, id) = (&t.env, t.id.as_str());
        hash_and_list(&mut t.rc, &h, &l, "now").await;
        for k in &new {
            let _: () = redis::cmd("SET").arg(k).arg("new").query_async(&mut t.rc).await.unwrap();
        }
        let del = Request { delete_new_rows: true, ..t.restore_req() };
        let rows = db_client_lib::backup::restore::rows_to_delete(&backup_preview_in(&env.state, &del).await.unwrap());
        assert_eq!(rows, 3);
        *t.cut.lock().unwrap() = Some("UNLINK");
        let err = while_full(&mut t.rc, backup_restore_in(&env.state, &Request { confirm_rows: Some(rows), ..del })).await.unwrap_err();
        let d = err_data(&err);
        assert_eq!(d["deleteNew"], serde_json::json!({ "db": "db12", "total": 3, "deleted": 0, "batch": 3, "cut": true }), "{err:?}");
        assert_eq!(d.get("partBatch"), None, "{err:?}");
        let mut gone: Vec<String> = serde_json::from_value(d["earlier"]["gone"]["keys"].clone()).unwrap_or_else(|_| panic!("{err:?}"));
        gone.sort();
        assert_eq!((&d["earlier"]["gone"]["count"], gone), (&2.into(), vec![h.clone(), l.clone()]), "{err:?}");
        assert!(d["earlier"]["gone"]["reason"].as_str().is_some_and(|r| r.starts_with("OOM")), "{err:?}");
        let listed = env.list(id);
        let b = listed.iter().filter(|x| matches!(x.source, Source::BeforeRestore { .. })).max_by_key(|x| x.created_ms).expect("a before-restore backup");
        assert_eq!((&d["before"]["createdMs"], &d["before"]["source"]["type"]), (&b.created_ms.into(), &"beforeRestore".into()), "{err:?}");
        // As it says: restored from the list, the values and the keys deleted are back.
        env.restore(&Request { tables: vec!["db12".into()], ..env.request(id, b) }).await;
        assert_eq!(hash_and_list_values(&mut t.rc, &h, &l).await, (Some("now".into()), vec!["now".into()]));
        for k in &new {
            let v: Option<String> = redis::cmd("GET").arg(k).query_async(&mut t.rc).await.unwrap();
            assert_eq!(v.as_deref(), Some("new"), "{k}");
        }
    };
    let r = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(body)).await;
    t.end(r).await;
}

// ---------------------------------------------------------------------------------------
// Snapshots
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn sqlite_snapshot_due_and_restore() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    tab.ok("CREATE TABLE n112_a (id INTEGER PRIMARY KEY AUTOINCREMENT, v BLOB, r REAL, t TEXT)").await;
    tab.ok("CREATE TABLE n112_w (k TEXT PRIMARY KEY, v INT) WITHOUT ROWID").await;
    tab.ok("CREATE TABLE n112_norowid (v TEXT)").await;
    tab.ok("CREATE INDEX n112_a_t ON n112_a (t)").await;
    tab.ok("CREATE TRIGGER n112_tr AFTER INSERT ON n112_a BEGIN INSERT INTO n112_w VALUES ('t' || NEW.id, 1); END").await;
    for i in 1..=10 {
        tab.ok(&format!("INSERT INTO n112_a (v, r, t) VALUES (x'00ff{i:02x}', {i}.5e-3, 'é{i}')")).await;
        tab.ok(&format!("INSERT INTO n112_norowid VALUES ('n{i}')")).await;
    }
    let q = ["SELECT id, hex(v), r, t FROM n112_a ORDER BY id", "SELECT k, v FROM n112_w ORDER BY k", "SELECT rowid, v FROM n112_norowid ORDER BY rowid"];
    let mut original = Vec::new();
    for s in q {
        original.push(tab.rows(s).await);
    }
    // A connection made with 1.12.0: snapshots on, daily; due right away (never ran).
    env.state.backups.policy.set(&id, db_client_lib::backup::policy::ConnPolicy::default()).unwrap();
    // The user just ran statements: it waits for 30 s of quiet.
    assert_eq!(db_client_lib::backup::snapshot::run_due(&env.state).await, 0, "not while the user is busy");
    env.state.backups.touch_at(db_client_lib::store::history::now_ms() - db_client_lib::backup::IDLE_MS);
    let n = db_client_lib::backup::snapshot::run_due(&env.state).await;
    assert_eq!(n, 1);
    let p = env.state.backups.policy.get(&id);
    assert!(p.last_ok, "{:?}", p.last_error);
    assert_eq!(db_client_lib::backup::snapshot::run_due(&env.state).await, 0, "not due again");
    let snap = env.last(&id);
    assert!(snap.source.is_snapshot());
    // No temporary copy left behind.
    let tmp = env.dir.join("backups/.tmp");
    assert!(std::fs::read_dir(&tmp).map(|d| d.count()).unwrap_or(0) == 0);

    tab.ok("DROP TABLE n112_a").await;
    tab.ok("DELETE FROM n112_w").await;
    tab.ok("DELETE FROM n112_norowid WHERE rowid > 3").await;
    let out = env.restore(&env.request(&id, &snap)).await;
    let mut now = Vec::new();
    for s in q {
        now.push(tab.rows(s).await);
    }
    assert_eq!(now, original, "rowid tables, WITHOUT ROWID, implicit rowid, blobs, reals");
    // The trigger came back after the rows (n112_w has no extra rows), and works.
    tab.ok("INSERT INTO n112_a (t) VALUES ('after')").await;
    assert_eq!(tab.rows("SELECT count(*) FROM n112_w").await, vec![vec![(original[1].len() + 1).to_string()]]);
    // AUTOINCREMENT continues after the restored rows.
    assert_eq!(tab.rows("SELECT max(id) FROM n112_a").await, vec![vec!["11".to_string()]]);
    assert!(out.before_id.is_some());
}

// ---------------------------------------------------------------------------------------
// The other entry points: designer, sidebar, grid
// ---------------------------------------------------------------------------------------

use db_client_lib::commands::design::{apply_with, load_in, op_run_with, PlanRequest};
use db_client_lib::commands::edit::save_with;
use db_client_lib::design::ops::TableOp;
use db_client_lib::drivers::TableRef;
use db_client_lib::edit::{CellValue, Change, EditValue, SetValue};
use db_client_lib::value::Cell;

fn at(kind: DbKind, name: &str) -> TableRef {
    match kind {
        DbKind::Sqlite => TableRef { database: "main".into(), schema: None, name: name.into() },
        DbKind::Postgres => TableRef { database: "dbclient".into(), schema: Some("public".into()), name: name.into() },
        _ => TableRef { database: "dbclient".into(), schema: None, name: name.into() },
    }
}

async fn hooks_scenario(env: &Env, conn_id: &str, kind: DbKind) {
    let t = format!("n112_hk_{}", short());
    let tab = env.tab(conn_id).await;
    tab.ok(&format!("CREATE TABLE {t} (id VARCHAR(10) PRIMARY KEY, v VARCHAR(40), extra VARCHAR(40))")).await;
    for i in 1..=20 {
        tab.ok(&format!("INSERT INTO {t} VALUES ('{i}', 'n112_hk_v{i}', 'e{i}')")).await;
    }
    let table = at(kind, &t);

    // 1. Grid: two rows edited, one deleted — only those three rows, in the save.
    let key = |id: &str| vec![CellValue { column: "id".into(), value: Cell::Text(id.into()) }];
    let changes = vec![
        Change::Update {
            key: key("1"),
            old: vec![],
            set: vec![SetValue { column: "v".into(), value: EditValue::Text("changed".into()) }],
        },
        Change::Update {
            key: key("2"),
            old: vec![],
            set: vec![SetValue { column: "v".into(), value: EditValue::Text("changed".into()) }],
        },
        Change::Delete { key: key("3") },
    ];
    let n = env.list(conn_id).len();
    save_with(&env.state, &tab.sid, &table, &changes, false, None, Choice::Auto)
        .await
        .unwrap_or_else(|e| panic!("{kind:?} save: {e} {:?}", e.code));
    let e = env.last(conn_id);
    assert_eq!(env.list(conn_id).len(), n + 1, "{kind:?}");
    assert_eq!(e.content, Content::Rows);
    let backed: usize = env.read_all(&e).iter().map(|r| if let Rec::Rows(r) = r { r.len() } else { 0 }).sum();
    assert_eq!(backed, 3, "{kind:?}: the 3 rows the grid changed");
    // Restoring a rows-only backup puts the 3 rows back and deletes nothing else.
    tab.ok(&format!("INSERT INTO {t} VALUES ('n', 'new', 'x')")).await;
    let out = env.restore(&env.request(conn_id, &e)).await;
    assert!(out.before_id.is_some());
    assert_eq!(
        rows(&tab, &format!("SELECT v FROM {t} WHERE id IN ('1','2','3') ORDER BY id")).await,
        vec![vec!["n112_hk_v1".to_string()], vec!["n112_hk_v2".to_string()], vec!["n112_hk_v3".to_string()]]
    );
    assert_eq!(rows(&tab, &format!("SELECT count(*) FROM {t}")).await, vec![vec!["21".to_string()]]);
    tab.ok(&format!("DELETE FROM {t} WHERE id = 'n'")).await;

    // 2. Designer: dropping a column loses data → structure and data first.
    let loaded = load_in(&env.state, &tab.sid, &table).await.unwrap().loaded.design;
    let mut edited = loaded.clone();
    edited.columns.retain(|c| c.name != "extra");
    let req = PlanRequest { table: table.clone(), original: Some(loaded), edited, using: Default::default(), rows: None };
    let saved = apply_with(&env.state, &tab.sid, &req, Choice::Auto)
        .await
        .unwrap_or_else(|e| panic!("{kind:?} design: {e} {:?}", e.code));
    assert!(saved.outcome.ok, "{kind:?}: {:?}", saved.outcome);
    let id = saved.backup_id.clone().expect("design backup");
    let e = env.last(conn_id);
    assert_eq!(e.id, id);
    assert_eq!(e.content, Content::Full);
    assert!(matches!(&e.source, Source::BeforeChange { op: Op::Design, .. }), "{:?}", e.source);
    let all: String = env
        .read_all(&e)
        .iter()
        .filter_map(|r| if let Rec::Rows(r) = r { Some(format!("{r:?}")) } else { None })
        .collect();
    assert!(all.contains("e20"), "{kind:?}: the dropped column's values");

    // 3. Sidebar: empty, then drop — each backed up with its data.
    op_run_with(&env.state, conn_id, &table, &TableOp::Truncate, Choice::Auto).await.unwrap();
    let e = env.last(conn_id);
    assert!(matches!(&e.source, Source::BeforeChange { op: Op::Truncate, .. }));
    assert_eq!(e.tables.iter().map(|x| x.rows).sum::<u64>(), 20, "{kind:?}");
    // Put the rows back from it, then drop the table.
    env.restore(&env.request(conn_id, &e)).await;
    assert_eq!(rows(&tab, &format!("SELECT count(*) FROM {t}")).await, vec![vec!["20".to_string()]]);
    op_run_with(&env.state, conn_id, &table, &TableOp::Drop, Choice::Auto).await.unwrap();
    let e = env.last(conn_id);
    assert!(matches!(&e.source, Source::BeforeChange { op: Op::DropTable, .. }));
    // The dropped table comes back whole, with the column the designer dropped still gone.
    let out = env.restore(&env.request(conn_id, &e)).await;
    assert_eq!(rows(&tab, &format!("SELECT count(*) FROM {t}")).await, vec![vec!["20".to_string()]]);
    let back = load_in(&env.state, &tab.sid, &table).await.unwrap().loaded.design;
    assert!(back.columns.iter().all(|c| c.name != "extra"));
    // Undo: the table is gone again.
    env.undo(conn_id, out.before_id.as_deref().expect("undo id")).await;
    assert!(load_in(&env.state, &tab.sid, &table).await.is_err(), "{kind:?}: undone");

    // 4. A failed backup stops the change; "Skip" goes on without one.
    tab.ok(&format!("CREATE TABLE {t} (id VARCHAR(10) PRIMARY KEY)")).await;
    tab.ok(&format!("INSERT INTO {t} VALUES ('a')")).await;
    env.break_backups(true);
    let err = op_run_with(&env.state, conn_id, &table, &TableOp::Truncate, Choice::Auto).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_FAILED"), "{kind:?}: {err}");
    assert_eq!(rows(&tab, &format!("SELECT count(*) FROM {t}")).await, vec![vec!["1".to_string()]], "not run");
    op_run_with(&env.state, conn_id, &table, &TableOp::Drop, Choice::Skip).await.unwrap();
    env.break_backups(false);
}

#[tokio::test]
async fn hooks_sqlite() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    hooks_scenario(&env, &id, DbKind::Sqlite).await;
}

#[tokio::test]
async fn hooks_postgres() {
    let Some((cfg, pw)) = pg_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    hooks_scenario(&env, &id, DbKind::Postgres).await;
}

#[tokio::test]
async fn hooks_mysql() {
    let Some((cfg, pw)) = mysql_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    hooks_scenario(&env, &id, DbKind::Mysql).await;
}

// ---------------------------------------------------------------------------------------
// Outside changes
// ---------------------------------------------------------------------------------------

use db_client_lib::backup::drift::What;
use db_client_lib::commands::backup::backup_drift_check_in;

async fn drift_scenario(env: &Env, outside: &Env, conn_id: &str, outside_id: &str, kind: DbKind) {
    let (u, o, k) = (format!("n112_du_{}", short()), format!("n112_do_{}", short()), format!("n112_dk_{}", short()));
    let tab = env.tab(conn_id).await;
    let other = outside.tab(outside_id).await;
    let pk = if kind == DbKind::Sqlite { "INTEGER PRIMARY KEY" } else { "INT PRIMARY KEY" };
    other.ok(&format!("CREATE TABLE {u} (id {pk}, phone VARCHAR(20), name VARCHAR(20))")).await;
    other.ok(&format!("CREATE TABLE {o} (id {pk}, v VARCHAR(20))")).await;
    other.ok(&format!("CREATE TABLE {k} (id {pk}, v VARCHAR(20))")).await;
    for i in 1..=30 {
        other.ok(&format!("INSERT INTO {o} VALUES ({i}, 'x')")).await;
        other.ok(&format!("INSERT INTO {k} VALUES ({i}, 'x')")).await;
    }
    other.ok(&format!("INSERT INTO {u} VALUES (1, '555', 'ann')")).await;
    // A whole backup of `o` (before an UPDATE without WHERE that changes nothing).
    tab.run_backup(&format!("UPDATE {o} SET v = 'x'"), Choice::Auto).await.unwrap();
    let backup = env.last(conn_id);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // Connect: recorded, nothing to say (the change above came before this baseline).
    let first = backup_drift_check_in(&env.state, conn_id, None).await.unwrap();
    assert!(first.as_ref().is_none_or(|r| r.changes.iter().all(|c| !c.table.starts_with("n112_d"))), "{first:?}");
    // Outside: a column dropped, a table emptied. Here: a table emptied too.
    other.ok(&format!("ALTER TABLE {u} DROP COLUMN phone")).await;
    other.ok(&format!("DELETE FROM {o}")).await;
    tab.run_backup(&format!("DELETE FROM {k}"), Choice::Skip).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await; // the journal is written off-thread
    let r = backup_drift_check_in(&env.state, conn_id, None).await.unwrap().expect("a report");
    let mine: Vec<_> = r.changes.iter().filter(|c| c.table.starts_with("n112_d")).collect();
    let gone = mine.iter().find(|c| c.table == u).expect("users changed");
    assert_eq!(gone.what, What::ColumnGone { column: "phone".into() }, "{kind:?}");
    assert!(!gone.own);
    assert_eq!(gone.backup, None, "no backup of it");
    let emptied = mine.iter().find(|c| c.table == o).expect("orders emptied");
    assert_eq!(emptied.what, What::Emptied { from: 30 });
    assert!(!emptied.approx && !emptied.own, "{kind:?}: counted exactly, outside");
    assert_eq!(emptied.backup.as_deref(), Some(backup.id.as_str()), "restore from the backup");
    let here = mine.iter().find(|c| c.table == k).expect("own change listed");
    assert!(here.own, "{kind:?}: made in DB Client");
    assert_eq!(mine.len(), 3, "{mine:?}");
    // Kept in the log; the next check has nothing new.
    let log = db_client_lib::backup::drift::log(&env.state.backups, conn_id);
    assert!(log.first().is_some_and(|l| l.changes.iter().any(|c| c.table == o)));
    let again = backup_drift_check_in(&env.state, conn_id, None).await.unwrap();
    assert!(again.as_ref().is_none_or(|r| r.changes.iter().all(|c| !c.table.starts_with("n112_d"))), "{again:?}");
    // A backup made after the change was found (it may hold the changed table) is not
    // offered for that change in the log.
    other.ok(&format!("INSERT INTO {o} VALUES (1, 'y')")).await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    tab.run_backup(&format!("DELETE FROM {o}"), Choice::Auto).await.unwrap();
    let later = env.last(conn_id);
    assert_ne!(later.id, backup.id);
    let log = db_client_lib::backup::drift::log(&env.state.backups, conn_id);
    let logged = log.iter().flat_map(|l| &l.changes).find(|c| c.table == o).expect("in the log");
    assert_eq!(logged.backup.as_deref(), Some(backup.id.as_str()), "{kind:?}: the backup from before the change");
    // Nothing in clear on disk.
    env.assert_no_plaintext(o.as_bytes());
    for t in [&u, &o, &k] {
        other.ok(&format!("DROP TABLE {t}")).await;
    }
}

#[tokio::test]
async fn drift_sqlite() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let outside = Env::new();
    let mut cfg = env.state.store.get(&id).await.unwrap();
    cfg.id = String::new();
    let oid = outside.add(cfg, None).await;
    drift_scenario(&env, &outside, &id, &oid, DbKind::Sqlite).await;
}

#[tokio::test]
async fn drift_postgres() {
    let Some((cfg, pw)) = pg_from_env() else { return };
    let (env, outside) = (Env::new(), Env::new());
    let id = env.add(cfg.clone(), pw.clone()).await;
    let oid = outside.add(cfg, pw).await;
    drift_scenario(&env, &outside, &id, &oid, DbKind::Postgres).await;
}

#[tokio::test]
async fn drift_mysql() {
    let Some((cfg, pw)) = mysql_from_env() else { return };
    let (env, outside) = (Env::new(), Env::new());
    let id = env.add(cfg.clone(), pw.clone()).await;
    let oid = outside.add(cfg, pw).await;
    drift_scenario(&env, &outside, &id, &oid, DbKind::Mysql).await;
}

#[tokio::test]
async fn drift_mongo() {
    use mongodb::bson::{doc, Document};
    let Some((mut cfg, pw, url)) = mongo_from_env() else { return };
    let dbn = format!("n112_{}", short());
    cfg.database = Some(dbn.clone());
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let client = mongodb::Client::with_uri_str(&url).await.unwrap();
    let db = client.database(&dbn);
    let a = db.collection::<Document>("a");
    a.insert_many((0..40).map(|i| doc! {"n": i})).await.unwrap();
    db.collection::<Document>("b").insert_one(doc! {"n": 1}).await.unwrap();
    assert!(backup_drift_check_in(&env.state, &id, None).await.unwrap().is_none(), "first: recorded");
    a.delete_many(doc! {}).await.unwrap();
    db.collection::<Document>("b").drop().await.unwrap();
    let r = backup_drift_check_in(&env.state, &id, None).await.unwrap().expect("report");
    let ca = r.changes.iter().find(|c| c.table == "a").unwrap();
    assert_eq!(ca.what, What::Emptied { from: 40 });
    assert!(ca.approx, "estimated counts say 'about'");
    assert_eq!(ca.schema.as_deref(), Some(dbn.as_str()));
    assert!(r.changes.iter().any(|c| c.table == "b" && c.what == What::TableGone));
    db.drop().await.unwrap();
}

#[tokio::test]
async fn drift_redis() {
    let Some((cfg, pw, url)) = redis_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut rc = client.get_multiplexed_async_connection().await.unwrap();
    // Database 12: nobody else's (checked empty before the test).
    let _: () = redis::cmd("SELECT").arg(12).query_async(&mut rc).await.unwrap();
    let n: i64 = redis::cmd("DBSIZE").query_async(&mut rc).await.unwrap();
    if n != 0 {
        eprintln!("SKIP drift_redis: database 12 is in use");
        return;
    }
    let p = format!("n112:{}", short());
    let mut pipe = redis::pipe();
    for i in 0..150 {
        pipe.cmd("SET").arg(format!("{p}:{i}")).arg("v").ignore();
    }
    let _: () = pipe.query_async(&mut rc).await.unwrap();
    backup_drift_check_in(&env.state, &id, None).await.unwrap();
    let keys: Vec<String> = redis::cmd("KEYS").arg(format!("{p}:*")).query_async(&mut rc).await.unwrap();
    let _: () = redis::cmd("DEL").arg(&keys[..]).query_async(&mut rc).await.unwrap();
    let r = backup_drift_check_in(&env.state, &id, None).await.unwrap().expect("report");
    let c = r.changes.iter().find(|c| c.table == "db12").expect("db12");
    assert_eq!(c.what, What::Emptied { from: 150 });
    assert!(!c.approx && !c.own);
}

// ---------------------------------------------------------------------------------------
// Export to plain files
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn export_sqlite_runs_back() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    tab.ok("CREATE TABLE n112_ex (id INTEGER PRIMARY KEY, t TEXT, r REAL, b BLOB, n INTEGER)").await;
    tab.ok("INSERT INTO n112_ex VALUES (1, 'it''s ''quoted''\nline', 1.5, x'00ff10', NULL), (2, 'é', -0.25, x'', 9007199254740993)").await;
    for i in 3..=250 {
        tab.ok(&format!("INSERT INTO n112_ex VALUES ({i}, 'n112_canary_{i}', {i}.5, NULL, {i})")).await;
    }
    tab.run_backup("DELETE FROM n112_ex", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    let out = env.dir.join("n112_export.sql");
    let done = db_client_lib::commands::backup::backup_export_in(&env.state, &id, &e.id, out.to_str().unwrap()).await.unwrap();
    assert_eq!((done.tables, done.rows), (1, 250));
    let sql = std::fs::read_to_string(&out).unwrap();
    assert!(sql.contains("n112_canary_7"), "plain text, as warned");
    assert!(db_client_lib::platform::is_private_file(&out));
    // Runs in a fresh database and gives the same rows back.
    let fresh = env.dir.join("n112_fresh.sqlite");
    let c = rusqlite::Connection::open(&fresh).unwrap();
    c.execute_batch(&sql).unwrap();
    let dump = |c: &rusqlite::Connection| -> Vec<String> {
        let mut st = c.prepare("SELECT id, quote(t), quote(r), quote(b), quote(n) FROM n112_ex ORDER BY id").unwrap();
        st.query_map([], |r| Ok(format!("{}|{}|{}|{}|{}", r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    let got = dump(&c);
    assert_eq!(got.len(), 250);
    assert_eq!(got[0], "1|'it''s ''quoted''\nline'|1.5|X'00FF10'|NULL");
    assert_eq!(got[1], "2|'é'|-0.25|X''|9007199254740993");
    // No part file left next to it.
    assert!(std::fs::read_dir(&env.dir).unwrap().flatten().all(|f| !f.file_name().to_string_lossy().ends_with(".part")));
}

// ---------------------------------------------------------------------------------------
// MongoDB drop / Redis FLUSHDB before the change
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mongo_drop_collection_backed_up_first() {
    use futures_util::TryStreamExt;
    use mongodb::bson::{doc, Document};
    let Some((mut cfg, pw, url)) = mongo_from_env() else { return };
    let dbn = format!("n112_{}", short());
    cfg.database = Some(dbn.clone());
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let client = mongodb::Client::with_uri_str(&url).await.unwrap();
    let db = client.database(&dbn);
    let c = db.collection::<Document>("c");
    c.insert_many((0..25).map(|i| doc! {"_id": i, "v": format!("n112_canary_{i}")})).await.unwrap();
    c.create_index(mongodb::IndexModel::builder().keys(doc! {"v": 1}).options(mongodb::options::IndexOptions::builder().name("v_1".to_string()).build()).build()).await.unwrap();
    let before: Vec<Document> = c.find(doc! {}).sort(doc! {"_id": 1}).await.unwrap().try_collect().await.unwrap();

    let e = db_client_lib::commands::backup::before_mongo(&env.state, db_client_lib::state::By::Open(&env.state.store.get(&id).await.unwrap()), &dbn, "db.c.drop()", Choice::Auto).await.unwrap().expect("a backup before drop()");
    assert!(matches!(e.source, Source::BeforeChange { op: Op::DropCollection, .. }), "{:?}", e.source);
    assert!(e.tables.iter().any(|t| t.name == "c" && t.rows == 25), "{:?}", e.tables);
    env.assert_no_plaintext(b"n112_canary_");
    c.drop().await.unwrap();

    let req = Request { tables: vec![format!("{dbn}.c")], ..env.request(&id, &e) };
    env.restore(&req).await;
    let after: Vec<Document> = c.find(doc! {}).sort(doc! {"_id": 1}).await.unwrap().try_collect().await.unwrap();
    assert_eq!(after, before);
    assert!(c.list_index_names().await.unwrap().contains(&"v_1".to_string()));
    // Skipped: no backup.
    let n = env.list(&id).len();
    assert!(db_client_lib::commands::backup::before_mongo(&env.state, db_client_lib::state::By::Open(&env.state.store.get(&id).await.unwrap()), &dbn, "db.c.drop()", Choice::Skip).await.unwrap().is_none());
    assert_eq!(env.list(&id).len(), n);
    db.drop().await.unwrap();
}

/// FLUSHDB is backed up as the whole database first. The test database is shared, so the
/// test never runs FLUSHDB itself: it deletes its own keys instead, and runs only when its
/// database (11) holds nothing else.
#[tokio::test]
async fn redis_flushdb_backed_up_first() {
    let Some((cfg, pw, url)) = redis_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut rc = client.get_multiplexed_async_connection().await.unwrap();
    let _: () = redis::cmd("SELECT").arg(11).query_async(&mut rc).await.unwrap();
    let size: i64 = redis::cmd("DBSIZE").query_async(&mut rc).await.unwrap();
    if size != 0 {
        eprintln!("redis db 11 is not empty; skipping");
        return;
    }
    let p = format!("n112:{}", short());
    let keys: Vec<String> = (0..30).map(|i| format!("{p}:{i}")).collect();
    for (i, k) in keys.iter().enumerate() {
        let _: () = redis::cmd("SET").arg(k).arg(format!("n112_canary_{i}")).query_async(&mut rc).await.unwrap();
    }
    let _: () = redis::cmd("PEXPIRE").arg(&keys[0]).arg(600_000).query_async(&mut rc).await.unwrap();

    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let kv = conn.key_value().unwrap().clone();
    let e = db_client_lib::commands::backup::before_redis_line(&env.state, &env.state.store.get(&id).await.unwrap(), &kv, 11, "FLUSHDB", Choice::Auto).await.unwrap().expect("a backup before FLUSHDB");
    let _ = conn.base().close().await;
    assert!(matches!(e.source, Source::BeforeChange { op: Op::FlushDb, .. }), "{:?}", e.source);
    assert!(e.tables.iter().any(|t| t.name == "db11" && t.rows == 30), "{:?}", e.tables);
    env.assert_no_plaintext(b"n112_canary_");

    let _: () = redis::cmd("DEL").arg(&keys[..]).query_async(&mut rc).await.unwrap();
    let req = Request { tables: vec!["db11".into()], ..env.request(&id, &e) };
    env.restore(&req).await;
    for (i, k) in keys.iter().enumerate() {
        let v: Option<String> = redis::cmd("GET").arg(k).query_async(&mut rc).await.unwrap();
        assert_eq!(v.as_deref(), Some(format!("n112_canary_{i}").as_str()));
    }
    let ttl: i64 = redis::cmd("PTTL").arg(&keys[0]).query_async(&mut rc).await.unwrap();
    assert!(ttl > 500_000, "TTL kept: {ttl}");
    let _: () = redis::cmd("DEL").arg(&keys[..]).query_async(&mut rc).await.unwrap();
}

// ---------------------------------------------------------------------------------------
// Through PgBouncer (transaction pooling)
// ---------------------------------------------------------------------------------------

/// Backups before changes, restore, undo and a snapshot through a transaction pool: correct,
/// and no session state left on any server connection (settings, advisory locks, temporary
/// tables). Needs `TEST_PGBOUNCER_URL` and `TEST_PG_URL` (the same database, directly).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pgbouncer_backup_restore_leaves_no_session_state() {
    let (Some(bouncer), Some(direct)) = (
        std::env::var("TEST_PGBOUNCER_URL").ok().filter(|u| !u.is_empty()),
        std::env::var("TEST_PG_URL").ok().filter(|u| !u.is_empty()),
    ) else {
        eprintln!("TEST_PGBOUNCER_URL / TEST_PG_URL not set; skipping");
        return;
    };
    let (mut cfg, pw) = pg_from(&bouncer).unwrap();
    cfg.transaction_pool = Some(true);
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    before_change_scenario(&env, &id, DbKind::Postgres).await;
    restore_scenario(&env, &id, DbKind::Postgres).await;
    hooks_scenario(&env, &id, DbKind::Postgres).await;

    // Every server connection of the pool: default settings, outside a transaction.
    let mut hs = Vec::new();
    for _ in 0..4 {
        let url = bouncer.clone();
        hs.push(tokio::spawn(async move {
            let (c, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
            tokio::spawn(conn);
            let r = c
                .simple_query(
                    "BEGIN; SELECT current_setting('transaction_isolation') || ' ' || current_setting('default_transaction_read_only') \
                     || ' ' || current_setting('statement_timeout') || ' ' || current_setting('lock_timeout'), pg_sleep(0.3); COMMIT",
                )
                .await
                .unwrap();
            r.iter()
                .find_map(|m| match m {
                    tokio_postgres::SimpleQueryMessage::Row(r) => r.get(0).map(str::to_owned),
                    _ => None,
                })
                .unwrap()
        }));
    }
    for h in hs {
        assert_eq!(h.await.unwrap(), "read committed off 0 0", "a session setting was left behind");
    }
    let (admin, conn) = tokio_postgres::connect(&direct, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    let locks = admin
        .query_one("SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid WHERE l.locktype = 'advisory' AND a.application_name ILIKE '%pgbouncer%'", &[])
        .await
        .unwrap()
        .get::<_, i64>(0);
    assert_eq!(locks, 0, "advisory locks left on pool connections");
    let temps = admin
        .query_one("SELECT count(*) FROM pg_class WHERE relpersistence = 't' AND relname LIKE 'n112%'", &[])
        .await
        .unwrap()
        .get::<_, i64>(0);
    assert_eq!(temps, 0, "temporary tables left");
}

// ---------------------------------------------------------------------------------------
// kill -9 while a backup is being written
// ---------------------------------------------------------------------------------------

/// The child of `killed_while_writing_leaves_backups_readable`: takes snapshots of a big
/// SQLite database in a loop until it is killed. Runs only when that test starts it.
#[tokio::test]
#[ignore]
async fn crash_child() {
    let Some(dir) = std::env::var_os("DBC_CRASH_DIR") else { return };
    let env = Env::at(std::path::PathBuf::from(dir));
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    tab.ok("CREATE TABLE n112_big (id INTEGER PRIMARY KEY, t TEXT)").await;
    tab.ok("WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 150000) INSERT INTO n112_big SELECT i, printf('n112_canary_%d_%s', i, hex(randomblob(40))) FROM s").await;
    std::fs::write(env.dir.join("conn_id"), &id).unwrap();
    loop {
        db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, &id).await.unwrap();
    }
}

#[tokio::test]
async fn killed_while_writing_leaves_backups_readable() {
    let dir = std::env::temp_dir().join(format!("n112_crash_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["crash_child", "--exact", "--ignored", "--nocapture", "--test-threads", "1"])
        .env("DBC_CRASH_DIR", &dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Wait for one finished snapshot and the next one being written, then kill -9.
    let data = dir.join("backups").join("data");
    let tmp = dir.join("backups").join(".tmp");
    let count = |p: &std::path::Path| -> usize {
        std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| if e.path().is_dir() { std::fs::read_dir(e.path()).map(|r| r.count()).unwrap_or(0) } else { 1 }).sum()).unwrap_or(0)
    };
    let start = std::time::Instant::now();
    let mut ready = false;
    while start.elapsed() < std::time::Duration::from_secs(120) {
        if count(&data) >= 1 && count(&tmp) >= 1 {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    child.kill().unwrap(); // SIGKILL
    let _ = child.wait();
    assert!(ready, "the child never got to a second snapshot");
    let half_written = count(&tmp);

    let env = Env::at(dir.clone());
    let id = std::fs::read_to_string(dir.join("conn_id")).unwrap();
    env.state.backups.store.clean_tmp();
    assert_eq!(count(&tmp), 0, "half-written files ({half_written}) removed at start");
    let list = env.list(&id);
    assert!(!list.is_empty());
    for e in &list {
        // Every listed backup opens and reads to the end (every chunk authenticated).
        let recs = env.read_all(e);
        assert!(!recs.is_empty());
    }
    // And the next backup works.
    let e = db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, &id).await.unwrap();
    assert!(e.tables.iter().any(|t| t.name == "n112_big" && t.rows == 150_000));
}
