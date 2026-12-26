//! Document edits (collection pages, query results): the documents are backed up before the
//! save and put back one by one, every other document left alone (1.15.0). Real MongoDB
//! (`TEST_MONGO_URL`); each test works in a database `n115_docs_<random>` dropped at the end.
//!
//! `sharded` needs a sharded cluster (`TEST_MONGO_SHARDED_URL`) and is run by hand:
//! `cargo test --test backup_docs sharded -- --ignored`.

mod backup_common;

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;

use backup_common::*;
use db_client_lib::backup::before::{Choice, Mode};
use db_client_lib::backup::format::Rec;
use db_client_lib::backup::model::{Content, Op, Source};
use db_client_lib::backup::restore::{Method, Request};
use db_client_lib::commands::backup::{backup_plan_docs_in, backup_restore_in};
use db_client_lib::commands::document::doc_save_in;
use db_client_lib::commands::query::cancel_in;
use db_client_lib::drivers::mongodb::{doc_text, edit::DocChange, edit::DocSaveOutcome, split_uri_password};
use db_client_lib::error::DbError;
use futures_util::{FutureExt, TryStreamExt};
use mongodb::bson::{doc, oid::ObjectId, spec::BinarySubtype, Binary, Bson, DateTime, Decimal128, Document, RawDocumentBuf};
use mongodb::{Client, Collection};

struct C<'a> {
    env: &'a Env,
    id: String,
    sid: String,
    db: String,
    client: Client,
}

/// Every document as raw BSON, by `_id`.
type All = BTreeMap<String, Vec<u8>>;

impl C<'_> {
    fn coll(&self) -> Collection<Document> {
        self.client.database(&self.db).collection("c")
    }
    async fn all(&self) -> All {
        let docs: Vec<RawDocumentBuf> = self.client.database(&self.db).collection::<RawDocumentBuf>("c").find(doc! {}).await.unwrap().try_collect().await.unwrap();
        let n = docs.len();
        let m: All = docs.into_iter().map(|d| (format!("{:?}", d.get("_id").unwrap()), d.into_bytes())).collect();
        assert_eq!(m.len(), n, "every _id once");
        m
    }
    async fn text(&self, id: impl Into<Bson>) -> String {
        doc_text(&self.coll().find_one(doc! { "_id": id.into() }).await.unwrap().expect("the document"))
    }
    async fn edit(&self, id: impl Into<Bson>, set: Document) -> DocChange {
        let original = self.text(id).await;
        let mut d = parse(&original);
        for (k, v) in set {
            if v == Bson::Undefined {
                d.remove(k);
            } else {
                d.insert(k, v);
            }
        }
        DocChange::Update { original, edited: doc_text(&d), force: false }
    }
    async fn delete(&self, id: impl Into<Bson>) -> DocChange {
        DocChange::Delete { original: self.text(id).await }
    }
    async fn save_with(&self, changes: &[DocChange], choice: Choice) -> Result<DocSaveOutcome, DbError> {
        doc_save_in(&self.env.state, &self.sid, &self.db, "c", changes, choice).await
    }
    async fn save(&self, changes: &[DocChange]) {
        self.save_with(changes, Choice::Auto).await.unwrap_or_else(|e| panic!("save: {e} {:?}", e.code));
    }
    fn count(&self) -> usize {
        self.env.list(&self.id).len()
    }
}

fn parse(text: &str) -> Document {
    match Bson::try_from(serde_json::from_str::<serde_json::Value>(text).unwrap()).unwrap() {
        Bson::Document(d) => d,
        _ => panic!("not a document"),
    }
}

fn code(e: &DbError) -> &str {
    e.code.as_deref().unwrap_or("")
}

fn typed(id: impl Into<Bson>, n: i32) -> Document {
    doc! {
        "_id": id.into(), "n": n, "i64": 5i64, "big": 9_007_199_254_740_993i64, "dbl": 10.0, "nan": f64::NAN, "neg0": -0.0,
        "dec": "19.990".parse::<Decimal128>().unwrap(),
        "at": DateTime::from_millis(1_765_400_000_123 + i64::from(n)),
        "ref": ObjectId::parse_str("64b7f0c2a1b2c3d4e5f60718").unwrap(),
        "bin": Binary { subtype: BinarySubtype::Generic, bytes: vec![0, 255, n as u8] },
        "uuid": Binary { subtype: BinarySubtype::Uuid, bytes: vec![7; 16] },
        "nested": { "a": [1, [2i64, 3.0, { "b": null, "c": [true, "é"] }]], "deep": { "x": { "y": n } } },
        "empty": { "d": {}, "a": [] }, "nul": null, "s": "n115_canary 文本",
    }
}

/// Runs `body` in a database of its own, dropped afterwards.
async fn with(body: impl AsyncFnOnce(&C<'_>)) {
    let Some((cfg, pw, url)) = mongo_from_env() else { return skipped("backup_docs", "TEST_MONGO_URL not set") };
    with_at(cfg, pw, &url, body).await;
}

async fn with_at(mut cfg: db_client_lib::store::config::ConnectionConfig, pw: Option<String>, url: &str, body: impl AsyncFnOnce(&C<'_>)) {
    let env = Env::new();
    let db = format!("n115_docs_{}", short());
    cfg.database = Some(db.clone());
    let id = env.add(cfg, pw).await;
    let sid = env.state.open_session(&id, None).await.unwrap();
    let c = C { env: &env, id, sid, db, client: Client::with_uri_str(url).await.unwrap() };
    let r = AssertUnwindSafe(body(&c)).catch_unwind().await;
    c.client.database(&c.db).drop().await.unwrap();
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

fn ids() -> Vec<Bson> {
    vec![
        ObjectId::parse_str("64b7f0c2a1b2c3d4e5f60001").unwrap().into(),
        "text id".into(),
        Bson::Int32(7),
        Bson::Int64(9_007_199_254_740_993),
        Bson::Double(1.5),
        doc! { "shop": 3, "no": { "y": 2026i64 } }.into(),
        Bson::DateTime(DateTime::from_millis(1_765_400_000_000)),
        Bson::Binary(Binary { subtype: BinarySubtype::Uuid, bytes: vec![9; 16] }),
    ]
}

async fn fill(c: &C<'_>) {
    let mut docs: Vec<Document> = ids().into_iter().enumerate().map(|(i, id)| typed(id, i as i32)).collect();
    // Documents no save touches.
    docs.extend((0..700).map(|i| typed(format!("other {i}"), 1000 + i)));
    c.coll().insert_many(docs).await.unwrap();
}

/// Save → a backup of exactly those documents → restore: every document as before, the other
/// ones untouched (also what others wrote since) → undo: as it was before the restore.
#[tokio::test]
async fn every_kind_of_save_comes_back() {
    with(async |c| {
        fill(c).await;
        let ids = ids();
        let one_edit = vec![c.edit(ids[0].clone(), doc! { "n": 77, "s": Bson::Undefined, "nested": { "a": 1 } }).await];
        let one_delete = vec![c.delete(ids[1].clone()).await];
        let mut edits = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            edits.push(c.edit(id.clone(), doc! { "dec": "0.10".parse::<Decimal128>().unwrap(), "i64": 6i64 + i as i64, "added": [1, 2] }).await);
        }
        let mut deletes = Vec::new();
        for id in &ids {
            deletes.push(c.delete(id.clone()).await);
        }
        let mixed = vec![c.edit(ids[2].clone(), doc! { "n": 1 }).await, c.delete(ids[5].clone()).await, DocChange::Insert { doc: r#"{"_id": "new", "v": 1}"#.into() }];
        for (name, changes, docs, op) in [
            ("edit", one_edit, 1, Op::GridEdit),
            ("delete", one_delete, 1, Op::GridDelete),
            ("edits", edits, 8, Op::GridEdit),
            ("deletes", deletes, 8, Op::GridDelete),
            ("mixed", mixed, 2, Op::GridEdit),
        ] {
            let before = c.all().await;
            let had = c.count();
            let plan = backup_plan_docs_in(&c.env.state, &c.sid, &c.db, "c", &changes).await.unwrap();
            assert_eq!((plan.mode, plan.needs_decision, plan.tables[0].rows), (Mode::Rows, false, Some(docs)), "{name}: {plan:?}");
            c.save(&changes).await;
            assert_eq!(c.count(), had + 1, "{name}: one backup");
            let e = c.env.last(&c.id);
            assert_eq!((e.content, e.tables.len(), e.tables[0].rows, e.tables[0].partial), (Content::Rows, 1, docs, true), "{name}");
            assert!(matches!(&e.source, Source::BeforeChange { op: o, targets, .. } if *o == op && targets == &["c"]), "{name}: {:?}", e.source);
            assert_eq!(plan.total_bytes, Some(c.env.read_all(&e).iter().map(|r| if let Rec::Docs(b) = r { b.len() as u64 } else { 0 }).sum()), "{name}: exact size");
            c.env.assert_no_plaintext(b"n115_canary");
            // Others go on working: their documents stay as they are.
            c.coll().insert_one(doc! { "_id": format!("since {name}") }).await.unwrap();
            c.coll().update_one(doc! { "_id": "other 5" }, doc! { "$inc": { "n": 1 } }).await.unwrap();
            let saved = c.all().await;
            let mut expected = saved.clone();
            for id in &ids {
                let k = format!("{:?}", RawDocumentBuf::from_document(&doc! { "_id": id.clone() }).unwrap().get("_id").unwrap());
                expected.insert(k.clone(), before[&k].clone());
            }
            // "delete new rows" is ignored: the backup has only some of the documents.
            let req = Request { delete_new_rows: true, ..c.env.request(&c.id, &e) };
            let p = c.env.preview(&req).await;
            assert_eq!((p.tables[0].method, p.tables[0].backup_rows, p.tables[0].new_rows), (Method::Merge, docs, None), "{name}");
            assert_eq!(p.tables[0].changed_rows.unwrap() + p.tables[0].missing_rows.unwrap(), docs, "{name}");
            let out = c.env.restore(&req).await;
            assert_eq!(c.all().await, expected, "{name}: restored, byte for byte");
            c.env.undo(&c.id, out.before_id.as_deref().unwrap()).await;
            assert_eq!(c.all().await, saved, "{name}: undone, byte for byte");
            // Back to the start for the next one.
            c.env.restore(&c.env.request(&c.id, &e)).await;
            c.coll().delete_one(doc! { "_id": "new" }).await.unwrap();
        }
    })
    .await;
}

/// A value the collection must not have twice is taken since: said in words, the server's own
/// text in the details, and the other document left alone.
#[tokio::test]
async fn taken_values_are_said_in_words() {
    with(async |c| {
        c.coll().insert_many([doc! { "_id": 1, "u": "a" }, doc! { "_id": 2, "u": "b" }]).await.unwrap();
        c.coll().create_index(mongodb::IndexModel::builder().keys(doc! { "u": 1 }).options(mongodb::options::IndexOptions::builder().unique(true).build()).build()).await.unwrap();
        for (other, says) in [(doc! { "_id": 1i64, "u": "c" }, "比如 1 和 1.0"), (doc! { "_id": 9, "u": "a" }, "唯一索引 u_1")] {
            let del = c.delete(1).await;
            c.save(&[del]).await;
            c.coll().insert_one(other.clone()).await.unwrap();
            let now = c.all().await;
            let req = c.env.request(&c.id, &c.env.last(&c.id));
            let e = db_client_lib::commands::backup::backup_restore_in(&c.env.state, &req).await.unwrap_err();
            assert!(e.message.contains(says) && !e.message.contains("E11000"), "{e}");
            assert!(e.detail.as_deref().unwrap_or_default().contains("E11000"), "{e:?}");
            assert_eq!(c.all().await, now);
            c.coll().delete_one(doc! { "_id": other.get("_id").unwrap().clone() }).await.unwrap();
            c.coll().insert_one(doc! { "_id": 1, "u": "a" }).await.unwrap();
        }
    })
    .await;
}

/// What is backed up is what the server has now, not what the grid loaded; a save refused as
/// a conflict leaves no backup.
#[tokio::test]
async fn reads_the_server_and_keeps_the_conflict_rules() {
    with(async |c| {
        fill(c).await;
        let del = c.delete(7).await;
        let edit = c.edit("text id", doc! { "n": -1 }).await;
        c.coll().update_many(doc! { "_id": { "$in": [7, "text id"] } }, doc! { "$set": { "s": "someone else" } }).await.unwrap();
        let before = c.all().await;
        c.save(&[del, edit]).await;
        c.env.restore(&c.env.request(&c.id, &c.env.last(&c.id))).await;
        assert_eq!(c.all().await, before);

        let n = c.count();
        let edit = c.edit(7, doc! { "n": 5 }).await;
        c.coll().update_one(doc! { "_id": 7 }, doc! { "$set": { "n": 6 } }).await.unwrap();
        let e = c.save_with(&[edit], Choice::Auto).await.unwrap_err();
        assert_eq!(code(&e), "DOC_CONFLICT");
        assert_eq!(c.count(), n, "nothing changed, no backup left");
        let gone = c.delete(7).await;
        c.coll().delete_one(doc! { "_id": 7 }).await.unwrap();
        assert_eq!(code(&c.save_with(&[gone], Choice::Auto).await.unwrap_err()), "DOC_GONE");
        assert_eq!(c.count(), n);
        // Only new documents: nothing to back up.
        c.save(&[DocChange::Insert { doc: r#"{"_id": "fresh"}"#.into() }]).await;
        assert_eq!(c.count(), n);
    })
    .await;
}

#[tokio::test]
async fn failed_backup_stops_the_save_until_decided() {
    with(async |c| {
        fill(c).await;
        let before = c.all().await;
        let changes = [c.delete(7).await, c.edit("text id", doc! { "n": 0 }).await];
        c.env.break_backups(true);
        let e = c.save_with(&changes, Choice::Auto).await.unwrap_err();
        assert_eq!(code(&e), "BACKUP_FAILED", "{e}");
        assert_eq!(c.all().await, before, "nothing changed");
        // 再试一次 while it still fails asks again; once it works, it runs.
        assert_eq!(code(&c.save_with(&changes, Choice::Auto).await.unwrap_err()), "BACKUP_FAILED");
        c.env.break_backups(false);
        c.save(&changes).await;
        assert_eq!(c.count(), 1);
        c.env.restore(&c.env.request(&c.id, &c.env.last(&c.id))).await;
        assert_eq!(c.all().await, before);
        // 不备份，继续.
        let n = c.count();
        c.env.break_backups(true);
        c.save_with(&changes, Choice::Skip).await.unwrap();
        c.env.break_backups(false);
        assert_eq!(c.count(), n);
        assert!(!c.all().await.contains_key("Int32(7)"));
        // Turned off for the connection: no backup, and the plan says so.
        c.env.set_before_change(&c.id, false);
        let edit = [c.edit("text id", doc! { "n": 3 }).await];
        assert!(!backup_plan_docs_in(&c.env.state, &c.sid, &c.db, "c", &edit).await.unwrap().enabled);
        c.save(&edit).await;
        assert_eq!(c.count(), n);
    })
    .await;
}

#[tokio::test]
async fn over_the_limit_asks() {
    with(async |c| {
        let big = "x".repeat(700 * 1024);
        c.coll().insert_many((0..3).map(|i| doc! { "_id": i, "v": &big })).await.unwrap();
        let before = c.all().await;
        c.env.set_limit_before(1);
        let changes = [c.delete(0).await, c.delete(1).await];
        let plan = backup_plan_docs_in(&c.env.state, &c.sid, &c.db, "c", &changes).await.unwrap();
        assert!(plan.too_big && plan.needs_decision && plan.rows_available, "{plan:?}");
        let e = c.save_with(&changes, Choice::Auto).await.unwrap_err();
        assert_eq!(code(&e), "BACKUP_DECISION");
        let p = &e.data.as_ref().unwrap()["backupPlan"];
        assert_eq!((p["tooBig"].as_bool(), p["rowsAvailable"].as_bool(), p["mode"].as_str(), p["op"].as_str()), (Some(true), Some(true), Some("rows"), Some("mongoWrite")));
        assert!(p["totalBytes"].as_u64().unwrap() > 1_400_000, "{p}");
        assert_eq!((c.all().await, c.count()), (before.clone(), 0), "nothing changed, nothing kept");
        // 照样备份这些文档.
        c.save_with(&changes, Choice::RowsOnly).await.unwrap();
        assert_eq!(c.all().await.len(), 1);
        c.env.restore(&c.env.request(&c.id, &c.env.last(&c.id))).await;
        assert_eq!(c.all().await, before);
    })
    .await;
}

/// "Stop" during the backup: nothing is written, nothing kept, and the next save works.
#[tokio::test]
async fn stop_during_the_backup() {
    with(async |c| {
        // Random text: compressing and reading it takes a while.
        let text = |i: usize| (0..8000).map(|_| uuid::Uuid::new_v4().simple().to_string()).collect::<String>() + &i.to_string();
        for i in 0..20 {
            c.coll().insert_many((0..10).map(|j| doc! { "_id": i * 10 + j, "v": text(j as usize) })).await.unwrap();
        }
        let before = c.all().await;
        let mut changes = Vec::new();
        for i in 0..200 {
            changes.push(DocChange::Delete { original: format!(r#"{{"_id": {i}}}"#) });
        }
        let save = c.save_with(&changes, Choice::Auto);
        let stop = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cancel_in(&c.env.state, &c.sid).await.unwrap();
        };
        let (r, ()) = tokio::join!(save, stop);
        assert_eq!(code(&r.unwrap_err()), "CANCELLED");
        assert_eq!((c.all().await, c.count()), (before.clone(), 0));
        c.save(&changes[..2]).await;
        assert_eq!((c.all().await.len(), c.count()), (198, 1));
    })
    .await;
}

/// The collection is gone: the restore makes it again with its index and validator, holding
/// only these documents; undo drops it.
#[tokio::test]
async fn collection_gone() {
    with(async |c| {
        let db = c.client.database(&c.db);
        db.run_command(doc! { "create": "c", "validator": { "n": { "$gte": 0 } } }).await.unwrap();
        db.run_command(doc! { "createIndexes": "c", "indexes": [{ "key": { "n": 1 }, "name": "n_1", "unique": true }] }).await.unwrap();
        c.coll().insert_many((0..5).map(|i| typed(i, i))).await.unwrap();
        let before = c.all().await;
        c.save(&[c.delete(1).await, c.delete(2).await]).await;
        let e = c.env.last(&c.id);
        c.coll().drop().await.unwrap();
        let p = c.env.preview(&c.env.request(&c.id, &e)).await;
        assert_eq!((p.tables[0].method, p.tables[0].exists), (Method::Create, false));
        let out = c.env.restore(&c.env.request(&c.id, &e)).await;
        let now = c.all().await;
        assert_eq!(now.len(), 2);
        assert!(now.iter().all(|(k, v)| before[k] == *v));
        assert!(c.coll().list_index_names().await.unwrap().contains(&"n_1".to_string()));
        assert!(c.coll().insert_one(doc! { "n": -1 }).await.is_err(), "validator back");
        c.env.undo(&c.id, out.before_id.as_deref().unwrap()).await;
        assert!(db.list_collection_names().await.unwrap().is_empty());
    })
    .await;
}

/// A unique value moved from one document to another: whichever comes first in the backup, the
/// one that holds it now goes first.
#[tokio::test]
async fn unique_values_moved_between_documents() {
    with(async |c| {
        c.client.database(&c.db).run_command(doc! { "createIndexes": "c", "indexes": [{ "key": { "u": 1 }, "name": "u_1", "unique": true }] }).await.unwrap();
        c.coll().insert_many((0..4).map(|i| doc! { "_id": i, "u": format!("v{i}") })).await.unwrap();
        let before = c.all().await;
        // 0 ← free, 1 ← v0, 2 ← v1, 3 deleted.
        c.save(&[c.edit(0, doc! { "u": "free" }).await, c.edit(1, doc! { "u": "v0" }).await, c.edit(2, doc! { "u": "v1" }).await, c.delete(3).await]).await;
        let saved = c.all().await;
        let e = c.env.last(&c.id);
        let out = c.env.restore(&c.env.request(&c.id, &e)).await;
        assert_eq!(c.all().await, before);
        c.env.undo(&c.id, out.before_id.as_deref().unwrap()).await;
        assert_eq!(c.all().await, saved);
        // Held by a document that isn't in the backup: an error that says what was done.
        c.coll().insert_one(doc! { "_id": "taker", "u": "v3" }).await.unwrap();
        let x = backup_restore_in(&c.env.state, &c.env.request(&c.id, &e)).await.unwrap_err();
        assert!(code(&x).starts_with("11000") && x.message.contains("已经改了 3 份文档"), "{x} {:?}", x.code);
        assert_eq!(c.coll().count_documents(doc! {}).await.unwrap(), 4, "nobody else's document touched");
    })
    .await;
}

#[tokio::test]
async fn views_capped_and_time_series() {
    with(async |c| {
        let db = c.client.database(&c.db);
        // A view: the server refuses the save; no backup is made or promised.
        db.collection::<Document>("base").insert_one(doc! { "_id": 1, "n": 1 }).await.unwrap();
        db.run_command(doc! { "create": "c", "viewOn": "base", "pipeline": [] }).await.unwrap();
        let edit = [c.edit(1, doc! { "n": 2 }).await];
        assert_eq!(backup_plan_docs_in(&c.env.state, &c.sid, &c.db, "c", &edit).await.unwrap().mode, Mode::None);
        let e = c.save_with(&edit, Choice::Auto).await.unwrap_err();
        assert!(!code(&e).starts_with("BACKUP"), "the server's own error: {e}");
        assert_eq!((c.count(), c.text(1).await), (0, r#"{"_id":1,"n":1}"#.to_string()));
        db.collection::<Document>("c").drop().await.unwrap();

        // Capped, with room: put back in place, still capped.
        db.run_command(doc! { "create": "c", "capped": true, "size": 1_048_576, "max": 4 }).await.unwrap();
        c.coll().insert_many((0..4).map(|i| doc! { "_id": i, "n": i })).await.unwrap();
        let before = c.all().await;
        c.save(&[c.edit(0, doc! { "n": 9 }).await, c.delete(3).await]).await;
        let e = c.env.last(&c.id);
        let out = c.env.restore(&c.env.request(&c.id, &e)).await;
        assert_eq!(c.all().await, before);
        c.env.undo(&c.id, out.before_id.as_deref().unwrap()).await;
        assert_eq!(c.all().await.len(), 3);
        // Full since: putting the deleted one back would push the oldest out.
        c.coll().insert_one(doc! { "_id": "since" }).await.unwrap();
        let now = c.all().await;
        let x = backup_restore_in(&c.env.state, &c.env.request(&c.id, &e)).await.unwrap_err();
        assert_eq!(code(&x), "BACKUP_BLOCKED", "{x}");
        assert_eq!(c.all().await, now, "nothing changed");
        assert_eq!(db.run_command(doc! { "collStats": "c" }).await.unwrap().get_bool("capped"), Ok(true));
        c.coll().drop().await.unwrap();

        // Time series: the documents are backed up; a deleted one is put back.
        db.run_command(doc! { "create": "c", "timeseries": { "timeField": "t", "metaField": "m" } }).await.unwrap();
        let t = DateTime::from_millis(1_765_400_000_000);
        c.coll().insert_many((0..3).map(|i| doc! { "t": t, "m": i, "_id": i, "v": i })).await.unwrap();
        // The server doesn't keep the order of a measurement's fields: compared without it.
        let fields = async || -> Vec<BTreeMap<String, Bson>> {
            let docs: Vec<Document> = c.coll().find(doc! {}).sort(doc! { "_id": 1 }).await.unwrap().try_collect().await.unwrap();
            docs.into_iter().map(|d| d.into_iter().collect()).collect()
        };
        let before = fields().await;
        let n = c.count();
        c.save(&[c.delete(1).await]).await;
        assert_eq!((c.count(), c.all().await.len()), (n + 1, 2));
        let out = c.env.restore(&c.env.request(&c.id, &c.env.last(&c.id))).await;
        assert_eq!(fields().await, before);
        c.env.undo(&c.id, out.before_id.as_deref().unwrap()).await;
        assert_eq!(c.all().await.len(), 2);
    })
    .await;
}

/// Accounts with few rights: without the right to read, the save stops and asks; with only
/// this collection's rights (no `listCollections`), the documents are backed up and come back.
#[tokio::test]
async fn accounts_with_few_rights() {
    with(async |c| {
        fill(c).await;
        let admin = c.client.database("admin");
        let name = format!("n115_{}", short());
        let res = doc! { "db": &c.db, "collection": "c" };
        for (role, actions) in [("w", vec!["update", "remove"]), ("rw", vec!["find", "insert", "update", "remove"])] {
            admin.run_command(doc! { "createRole": format!("{name}_{role}"), "privileges": [{ "resource": res.clone(), "actions": actions }], "roles": [] }).await.unwrap();
            admin.run_command(doc! { "createUser": format!("{name}_{role}"), "pwd": "n115pw", "roles": [format!("{name}_{role}")] }).await.unwrap();
        }
        let url = std::env::var("TEST_MONGO_URL").unwrap();
        let host = url.rsplit('@').next().unwrap().split('/').next().unwrap().to_owned();
        let as_user = async |role: &str| {
            let (uri, pw) = split_uri_password(&format!("mongodb://{name}_{role}:n115pw@{host}/?authSource=admin"));
            let (mut cfg, _, _) = mongo_from_env().unwrap();
            cfg.uri = Some(uri);
            let id = c.env.add(cfg, pw).await;
            let sid = c.env.state.open_session(&id, None).await.unwrap();
            C { env: c.env, id, sid, db: c.db.clone(), client: c.client.clone() }
        };
        let r = AssertUnwindSafe(async {
            let before = c.all().await;
            let w = as_user("w").await;
            let changes = [c.delete(7).await];
            let e = w.save_with(&changes, Choice::Auto).await.unwrap_err();
            assert_eq!(code(&e), "BACKUP_FAILED", "{e}");
            assert!(e.data.as_ref().unwrap()["causeCode"].as_str().unwrap().starts_with("13"), "{:?}", e.data);
            assert_eq!(c.all().await, before);
            let rw = as_user("rw").await;
            rw.save(&changes).await;
            assert_eq!(rw.count(), 1);
            let e = c.env.last(&rw.id);
            let out = c.env.restore(&c.env.request(&rw.id, &e)).await;
            assert_eq!(c.all().await, before);
            c.env.undo(&rw.id, out.before_id.as_deref().unwrap()).await;
            assert_eq!(c.all().await.len(), before.len() - 1);
            // Options unknown: said before the collection is made without them.
            c.coll().drop().await.unwrap();
            let p = c.env.preview(&c.env.request(&c.id, &e)).await;
            assert_eq!((p.tables[0].method, p.tables[0].changes.len()), (Method::Create, 1), "{:?}", p.tables[0]);
        })
        .catch_unwind()
        .await;
        for role in ["w", "rw"] {
            let _ = admin.run_command(doc! { "dropUser": format!("{name}_{role}") }).await;
            let _ = admin.run_command(doc! { "dropRole": format!("{name}_{role}") }).await;
        }
        if let Err(p) = r {
            std::panic::resume_unwind(p);
        }
    })
    .await;
}

/// A sharded collection (can't be swapped by renaming): put back in place, still sharded.
#[tokio::test]
#[ignore = "needs a sharded cluster: TEST_MONGO_SHARDED_URL"]
async fn sharded() {
    let url = std::env::var("TEST_MONGO_SHARDED_URL").expect("TEST_MONGO_SHARDED_URL");
    let (uri, pw) = split_uri_password(&url);
    let mut cfg = config(db_client_lib::drivers::DbKind::Mongodb);
    cfg.uri = Some(uri);
    with_at(cfg, pw, &url, async |c| {
        let admin = c.client.database("admin");
        let ns = format!("{}.c", c.db);
        admin.run_command(doc! { "shardCollection": &ns, "key": { "k.a": 1 } }).await.unwrap();
        c.coll().insert_many((0..40).map(|i| doc! { "_id": i, "k": { "a": i }, "n": i })).await.unwrap();
        admin.run_command(doc! { "split": &ns, "middle": { "k.a": 20 } }).await.unwrap();
        let shards: Vec<Document> = c.client.database("config").collection::<Document>("shards").find(doc! {}).await.unwrap().try_collect().await.unwrap();
        assert!(shards.len() > 1, "two shards");
        for (at, shard) in [(5, &shards[0]), (25, &shards[1])] {
            admin.run_command(doc! { "moveChunk": &ns, "find": { "k.a": at }, "to": shard.get_str("_id").unwrap(), "_waitForDelete": true }).await.unwrap();
        }
        let before = c.all().await;
        c.save(&[c.edit(5, doc! { "n": -5 }).await, c.edit(25, doc! { "k": { "a": 3 } }).await, c.delete(30).await]).await;
        let saved = c.all().await;
        let out = c.env.restore(&c.env.request(&c.id, &c.env.last(&c.id))).await;
        assert_eq!(c.all().await, before);
        c.env.undo(&c.id, out.before_id.as_deref().unwrap()).await;
        assert_eq!(c.all().await, saved);
        let still = c.client.database("config").collection::<Document>("collections").find_one(doc! { "_id": &ns }).await.unwrap();
        assert!(still.is_some(), "still sharded");
    })
    .await;
}
