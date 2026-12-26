//! Editing MongoDB documents in the grid, against a real server.
//!
//! Runs only when `TEST_MONGO_URL` is set, e.g.
//!
//! ```sh
//! TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' cargo test --test mongo_edit
//! ```
//!
//! Works in a throw-away database `dbclient_edit_<random>` that is dropped at the end (also
//! when an assertion fails). The documents are sent the way the UI sends them: the text as
//! loaded and the edited text (Extended JSON, Int64 as `$numberLong`).

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use mongodb::bson::{doc, oid::ObjectId, spec::BinarySubtype, Binary, Bson, Decimal128, Document};

use db_client_lib::commands::document::doc_save_in;
use db_client_lib::drivers::document::FindRequest;
use db_client_lib::drivers::mongodb::edit::{same, DocChange, DocSaveOutcome};
use db_client_lib::drivers::mongodb::{doc_text, split_uri_password};
use db_client_lib::drivers::{DbKind, DocumentConnection};
use db_client_lib::error::DbError;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::{History, HistoryQuery};
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;

struct Env {
    state: AppState,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("dbclient-mongo-edit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = ConfigStore::load(&dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts {
        read_only: vec![],
        app_file: dir.join("known_hosts"),
    }));
    let settings = Settings::load(&dir);
    let history = History::open(&dir, settings.clone()).unwrap();
    let favorites = Favorites::load(&dir);
    Env {
        state: AppState::new(store, secrets, ssh, history, favorites, settings),
        dir,
    }
}

fn config_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MONGO_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let (uri, password) = split_uri_password(&url);
    Some((
        ConnectionConfig {
            id: String::new(),
            name: "mongo edit test".into(),
            kind: DbKind::Mongodb,
            color: None,
            environment: Environment::Test,
            host: None,
            port: None,
            user: None,
            database: None,
            ssl_mode: Some(SslMode::Disable),
            save_password: false,
            show_system_databases: false,
            file_path: None,
            uri: Some(uri),
            auth_source: None,
            key_separator: None,
            ssh: None,
            tls: None,
            connect_timeout_secs: None,
            manual_commit: None,
            transaction_pool: None,
            redis: None,
        },
        password,
    ))
}

struct Ctx<'a> {
    env: &'a Env,
    sid: String,
    db: String,
    coll: &'static str,
    /// Another connection: "someone else".
    other: mongodb::Collection<Document>,
}

impl Ctx<'_> {
    async fn conn(&self) -> Arc<dyn DocumentConnection> {
        self.env
            .state
            .session(&self.sid)
            .await
            .unwrap()
            .document()
            .unwrap()
            .clone()
    }

    /// The documents as the grid loads them.
    async fn load(&self, filter: &str) -> Vec<String> {
        let req = FindRequest {
            database: self.db.clone(),
            collection: self.coll.into(),
            filter: Some(filter.into()),
            sort: Some("{_id: 1}".into()),
            projection: None,
            skip: 0,
            limit: 100,
        };
        self.conn().await.find(&req).await.unwrap().docs
    }

    async fn load_one(&self, id: &Bson) -> String {
        let filter = doc_text(&doc! {"_id": id.clone()});
        let mut docs = self.load(&filter).await;
        assert_eq!(docs.len(), 1);
        docs.remove(0)
    }

    async fn save(&self, changes: Vec<DocChange>) -> Result<DocSaveOutcome, DbError> {
        doc_save_in(&self.env.state, &self.sid, &self.db, self.coll, &changes, db_client_lib::backup::before::Choice::Auto).await
    }

    async fn server(&self, id: &Bson) -> Option<Document> {
        self.other.find_one(doc! {"_id": id.clone()}).await.unwrap()
    }
}

fn parse(text: &str) -> Document {
    let v: serde_json::Value = serde_json::from_str(text).unwrap();
    match Bson::try_from(v).unwrap() {
        Bson::Document(d) => d,
        _ => panic!("not a document"),
    }
}

fn update(original: &str, edited: &Document) -> DocChange {
    DocChange::Update {
        original: original.into(),
        edited: doc_text(edited),
        force: false,
    }
}

fn assert_same(a: &Document, b: &Document) {
    assert!(
        same(&Bson::Document(a.clone()), &Bson::Document(b.clone())),
        "\n{a:?}\n!=\n{b:?}"
    );
}

fn code(e: &DbError) -> &str {
    e.code.as_deref().unwrap_or("")
}

async fn with_cleanup<F, C>(body: F, cleanup: C)
where
    F: std::future::Future<Output = ()>,
    C: std::future::Future<Output = ()>,
{
    let result = AssertUnwindSafe(body).catch_unwind().await;
    cleanup.await;
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

fn typed_doc(id: ObjectId) -> Document {
    doc! {
        "_id": id,
        "s": "文本",
        "i32": 5i32,
        "i64": 9007199254740993i64,
        "dbl": 10.0,
        "dec": "19.99".parse::<Decimal128>().unwrap(),
        "at": mongodb::bson::DateTime::from_millis(1_700_000_000_123),
        "ref": ObjectId::parse_str("64b7f0c2a1b2c3d4e5f60718").unwrap(),
        "bin": Binary { subtype: BinarySubtype::Generic, bytes: vec![1, 2, 3] },
        "nested": { "a": 1i32, "b": { "c": "x", "n": 2i64 } },
        "arr": [1i32, 2i64, "three", { "q": 1.5 }],
        "nil": Bson::Null,
        "flag": true,
    }
}

async fn scenario(c: &Ctx<'_>) {
    // ---- Every BSON type: change the value, save, read back: same type. ----------------
    let id = ObjectId::new();
    c.other.insert_one(typed_doc(id)).await.unwrap();
    let idb = Bson::ObjectId(id);
    let loaded = c.load_one(&idb).await;
    // Unchanged text from the UI: nothing to do.
    let out = c
        .save(vec![DocChange::Update {
            original: loaded.clone(),
            edited: loaded.clone(),
            force: false,
        }])
        .await
        .unwrap();
    assert_eq!(out.statements, 0);

    let mut edited = parse(&loaded);
    edited.insert("s", "改过");
    edited.insert("i32", 6i32);
    edited.insert("i64", 9007199254740995i64);
    edited.insert("dbl", 11.0);
    edited.insert("dec", "20.010".parse::<Decimal128>().unwrap());
    edited.insert(
        "at",
        mongodb::bson::DateTime::from_millis(1_800_000_000_456),
    );
    edited.insert(
        "ref",
        ObjectId::parse_str("64b7f0c2a1b2c3d4e5f60719").unwrap(),
    );
    edited.insert(
        "bin",
        Binary {
            subtype: BinarySubtype::Generic,
            bytes: vec![9, 8],
        },
    );
    edited.insert("nil", "now a string");
    edited.insert("flag", Bson::Null);
    let out = c.save(vec![update(&loaded, &edited)]).await.unwrap();
    assert_eq!(out.statements, 1);
    assert_eq!(out.applied.len(), 1);
    let now = c.server(&idb).await.unwrap();
    assert_same(&now, &edited);
    assert!(matches!(
        now.get("i64"),
        Some(Bson::Int64(9007199254740995))
    ));
    assert!(matches!(now.get("dbl"), Some(Bson::Double(f)) if *f == 11.0));
    assert!(matches!(now.get("i32"), Some(Bson::Int32(6))));
    // The document read back is what the grid shows next.
    assert_same(&parse(out.applied[0].doc.as_ref().unwrap()), &edited);

    // A small Int64 stays Int64 (not Int32, not Double).
    let loaded = c.load_one(&idb).await;
    let mut e = parse(&loaded);
    e.insert("i64", 31i64);
    c.save(vec![update(&loaded, &e)]).await.unwrap();
    assert!(matches!(
        c.server(&idb).await.unwrap().get("i64"),
        Some(Bson::Int64(31))
    ));

    // A type changed on purpose: string → Int32, Int32 → Double.
    let loaded = c.load_one(&idb).await;
    let mut e = parse(&loaded);
    e.insert("s", 42i32);
    e.insert("i32", 6.5);
    c.save(vec![update(&loaded, &e)]).await.unwrap();
    let now = c.server(&idb).await.unwrap();
    assert!(matches!(now.get("s"), Some(Bson::Int32(42))));
    assert!(matches!(now.get("i32"), Some(Bson::Double(f)) if *f == 6.5));

    // ---- Only changed paths: someone else's change to another field survives. ----------
    let loaded = c.load_one(&idb).await;
    c.other
        .update_one(
            doc! {"_id": id},
            doc! {"$set": {"nested.a": 100i32, "flag": false}},
        )
        .await
        .unwrap();
    let mut e = parse(&loaded);
    e.get_document_mut("nested")
        .unwrap()
        .get_document_mut("b")
        .unwrap()
        .insert("c", "y");
    e.get_array_mut("arr").unwrap()[3] = Bson::Document(doc! {"q": 2.5});
    e.remove("bin");
    e.insert("added", doc! {"k": [1i32]});
    let out = c.save(vec![update(&loaded, &e)]).await.unwrap();
    assert_eq!(out.statements, 1);
    let now = c.server(&idb).await.unwrap();
    assert_eq!(
        now.get_document("nested").unwrap().get_i32("a").unwrap(),
        100,
        "other's nested change kept"
    );
    assert!(!now.get_bool("flag").unwrap(), "other's change kept");
    assert_eq!(
        now.get_document("nested")
            .unwrap()
            .get_document("b")
            .unwrap()
            .get_str("c")
            .unwrap(),
        "y"
    );
    assert_eq!(
        now.get_document("nested")
            .unwrap()
            .get_document("b")
            .unwrap()
            .get("n"),
        Some(&Bson::Int64(2))
    );
    assert_same(
        now.get_array("arr").unwrap()[3].as_document().unwrap(),
        &doc! {"q": 2.5},
    );
    assert!(now.get("bin").is_none());
    assert_same(now.get_document("added").unwrap(), &doc! {"k": [1i32]});

    // The command in the history names only those paths.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let hist: Vec<String> = c
        .env
        .state
        .history
        .list(&HistoryQuery {
            limit: Some(100),
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .map(|h| h.statement)
        .collect();
    let last = hist
        .iter()
        .find(|s| s.contains("\"nested.b.c\""))
        .expect("update in history");
    assert!(
        last.contains(r#"$set: { "nested.b.c": "y", "arr.3.q": 2.5, added: { k: [1] } }"#),
        "{last}"
    );
    assert!(last.contains(r#"$unset: { bin: "" }"#), "{last}");
    assert!(!last.contains("nested.a"), "{last}");

    // ---- Conflict: someone changed the same field. -----------------------------------
    let loaded = c.load_one(&idb).await;
    c.other
        .update_one(
            doc! {"_id": id},
            doc! {"$set": {"dec": "99".parse::<Decimal128>().unwrap()}},
        )
        .await
        .unwrap();
    let mut e = parse(&loaded);
    e.insert("dec", "1.5".parse::<Decimal128>().unwrap());
    let err = c.save(vec![update(&loaded, &e)]).await.unwrap_err();
    assert_eq!(code(&err), "DOC_CONFLICT", "{err:?}");
    let data = err.data.as_ref().unwrap();
    assert_eq!(data["change"], 0);
    assert_eq!(data["conflict"], true);
    assert_eq!(data["applied"].as_array().unwrap().len(), 0);
    assert_eq!(
        c.server(&idb)
            .await
            .unwrap()
            .get("dec")
            .unwrap()
            .to_string(),
        "99",
        "nothing overwritten"
    );
    // Forced: only the changed field is written.
    let forced = DocChange::Update {
        original: loaded.clone(),
        edited: doc_text(&e),
        force: true,
    };
    c.save(vec![forced]).await.unwrap();
    assert_eq!(
        c.server(&idb)
            .await
            .unwrap()
            .get("dec")
            .unwrap()
            .to_string(),
        "1.5"
    );

    // A field that was missing and got added by someone else meanwhile: conflict too.
    let loaded = c.load_one(&idb).await;
    c.other
        .update_one(doc! {"_id": id}, doc! {"$set": {"late": 1i32}})
        .await
        .unwrap();
    let mut e = parse(&loaded);
    e.insert("late", 2i32);
    assert_eq!(
        code(&c.save(vec![update(&loaded, &e)]).await.unwrap_err()),
        "DOC_CONFLICT"
    );

    // A change of numeric type only (same value): MongoDB compares numbers by value, so the
    // guard carries the BSON type. Every pair among Int32 / Int64 / Double / Decimal128.
    let five = |t: &str| -> Bson {
        match t {
            "int" => Bson::Int32(5),
            "long" => Bson::Int64(5),
            "double" => Bson::Double(5.0),
            _ => Bson::Decimal128("5".parse::<Decimal128>().unwrap()),
        }
    };
    for from in ["int", "long", "double", "decimal"] {
        for to in ["int", "long", "double", "decimal"] {
            if from == to {
                continue;
            }
            c.other
                .update_one(doc! {"_id": id}, doc! {"$set": {"num": five(from)}})
                .await
                .unwrap();
            let loaded = c.load_one(&idb).await;
            c.other
                .update_one(doc! {"_id": id}, doc! {"$set": {"num": five(to)}})
                .await
                .unwrap();
            let mut e = parse(&loaded);
            e.insert("num", "mine");
            let err = c.save(vec![update(&loaded, &e)]).await.unwrap_err();
            assert_eq!(code(&err), "DOC_CONFLICT", "{from} → {to}: {err:?}");
            assert!(
                same(c.server(&idb).await.unwrap().get("num").unwrap(), &five(to)),
                "{from} → {to}: nothing overwritten"
            );
        }
    }
    // Unchanged type: saves.
    c.other
        .update_one(doc! {"_id": id}, doc! {"$set": {"num": 5i64}})
        .await
        .unwrap();
    let loaded = c.load_one(&idb).await;
    let mut e = parse(&loaded);
    e.insert("num", 6i64);
    c.save(vec![update(&loaded, &e)]).await.unwrap();
    assert_eq!(
        c.server(&idb).await.unwrap().get("num"),
        Some(&Bson::Int64(6))
    );
    // Inside an array replaced as a whole (the length changed): each number by its path.
    c.other
        .update_one(
            doc! {"_id": id},
            doc! {"$set": {"nums": [1i32, {"x": 2i64}]}},
        )
        .await
        .unwrap();
    let loaded = c.load_one(&idb).await;
    c.other
        .update_one(doc! {"_id": id}, doc! {"$set": {"nums.1.x": 2.0f64}})
        .await
        .unwrap();
    let mut e = parse(&loaded);
    e.insert("nums", Bson::Array(vec![Bson::Int32(1)]));
    assert_eq!(
        code(&c.save(vec![update(&loaded, &e)]).await.unwrap_err()),
        "DOC_CONFLICT",
        "type change inside an array"
    );
    let loaded = c.load_one(&idb).await;
    let e = {
        let mut e = parse(&loaded);
        e.insert("nums", Bson::Array(vec![Bson::Int32(1)]));
        e
    };
    c.save(vec![update(&loaded, &e)]).await.unwrap();
    assert_eq!(
        c.server(&idb)
            .await
            .unwrap()
            .get_array("nums")
            .unwrap()
            .len(),
        1
    );

    // A null field that someone removed: `{f: null}` would still match; `$type` does not.
    c.other
        .update_one(doc! {"_id": id}, doc! {"$set": {"nul2": Bson::Null}})
        .await
        .unwrap();
    let loaded = c.load_one(&idb).await;
    c.other
        .update_one(doc! {"_id": id}, doc! {"$unset": {"nul2": ""}})
        .await
        .unwrap();
    let mut e = parse(&loaded);
    e.insert("nul2", 1i32);
    assert_eq!(
        code(&c.save(vec![update(&loaded, &e)]).await.unwrap_err()),
        "DOC_CONFLICT"
    );

    // Deleted meanwhile.
    let gone_id = ObjectId::new();
    c.other
        .insert_one(doc! {"_id": gone_id, "x": 1i32})
        .await
        .unwrap();
    let gone = c.load_one(&Bson::ObjectId(gone_id)).await;
    c.other.delete_one(doc! {"_id": gone_id}).await.unwrap();
    let mut e = parse(&gone);
    e.insert("x", 2i32);
    assert_eq!(
        code(&c.save(vec![update(&gone, &e)]).await.unwrap_err()),
        "DOC_GONE"
    );
    let err = c
        .save(vec![DocChange::Delete {
            original: gone.clone(),
        }])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "DOC_GONE");

    // ---- Insert, duplicate, delete. ----------------------------------------------------
    let src_id = ObjectId::new();
    c.other
        .insert_one(doc! {"_id": src_id, "name": "原件", "n": 3i64, "tags": ["a"]})
        .await
        .unwrap();
    let src = c.load_one(&Bson::ObjectId(src_id)).await;
    // A copy is the document without its `_id` (the server makes one).
    let mut copy = parse(&src);
    copy.remove("_id");
    let new_doc =
        r#"{"name": "新的", "n": {"$numberLong": "1"}, "at": {"$date": "2024-05-01T00:00:00Z"}}"#;
    let out = c
        .save(vec![
            DocChange::Insert {
                doc: new_doc.into(),
            },
            DocChange::Insert {
                doc: doc_text(&copy),
            },
        ])
        .await
        .unwrap();
    assert_eq!(out.applied.len(), 2);
    let inserted: Vec<Document> = out
        .applied
        .iter()
        .map(|a| parse(a.doc.as_ref().unwrap()))
        .collect();
    assert!(matches!(inserted[0].get("n"), Some(Bson::Int64(1))));
    assert!(matches!(inserted[0].get("at"), Some(Bson::DateTime(_))));
    assert_eq!(inserted[1].get_str("name").unwrap(), "原件");
    assert!(matches!(inserted[1].get("n"), Some(Bson::Int64(3))));
    assert_ne!(inserted[1].get("_id"), Some(&Bson::ObjectId(src_id)));
    // Duplicate `_id`: the server's error, nothing else.
    let err = c
        .save(vec![DocChange::Insert { doc: src.clone() }])
        .await
        .unwrap_err();
    assert!(code(&err).starts_with("11000"), "{err:?}");
    // Delete.
    let out = c
        .save(vec![DocChange::Delete {
            original: src.clone(),
        }])
        .await
        .unwrap();
    assert_eq!(out.applied.len(), 1);
    assert!(c.server(&Bson::ObjectId(src_id)).await.is_none());

    // ---- A save that stops halfway: what ran is reported, the rest did not run. ---------
    let a = ObjectId::new();
    let b = ObjectId::new();
    let d = ObjectId::new();
    c.other
        .insert_many([
            doc! {"_id": a, "v": 1i32},
            doc! {"_id": b, "v": 1i32},
            doc! {"_id": d, "v": 1i32},
        ])
        .await
        .unwrap();
    let (la, lb, ld) = (
        c.load_one(&Bson::ObjectId(a)).await,
        c.load_one(&Bson::ObjectId(b)).await,
        c.load_one(&Bson::ObjectId(d)).await,
    );
    c.other
        .update_one(doc! {"_id": b}, doc! {"$set": {"v": 5i32}})
        .await
        .unwrap();
    let mut ea = parse(&la);
    ea.insert("v", 2i32);
    let mut eb = parse(&lb);
    eb.insert("v", 2i32);
    let err = c
        .save(vec![
            update(&la, &ea),
            update(&lb, &eb),
            DocChange::Delete {
                original: ld.clone(),
            },
        ])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "DOC_CONFLICT");
    let data = err.data.as_ref().unwrap();
    assert_eq!(data["change"], 1);
    let applied = data["applied"].as_array().unwrap();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0]["change"], 0);
    assert!(applied[0]["doc"].as_str().unwrap().contains("\"v\":2"));
    assert_eq!(
        c.server(&Bson::ObjectId(a))
            .await
            .unwrap()
            .get_i32("v")
            .unwrap(),
        2
    );
    assert_eq!(
        c.server(&Bson::ObjectId(b))
            .await
            .unwrap()
            .get_i32("v")
            .unwrap(),
        5
    );
    assert!(
        c.server(&Bson::ObjectId(d)).await.is_some(),
        "the delete after the failure did not run"
    );

    // ---- Which query results can be edited. -----------------------------------------------
    let conn = c.conn().await;
    let run = |st: String| {
        let conn = conn.clone();
        let db = c.db.clone();
        async move { conn.execute(&db, &st, 50).await.unwrap() }
    };
    let r = run("db.docs.find({}).sort({_id: 1}).limit(3)".into()).await;
    assert_eq!(
        r.source.as_ref().map(|s| s.collection.as_str()),
        Some("docs")
    );
    assert!(r.read_only.is_none());
    let r = run("db.docs.find({}, {v: 1})".into()).await;
    assert!(r.source.is_some());
    let r = run("db.docs.find({}, {arr: {$slice: 1}})".into()).await;
    assert!(r.source.is_none() && r.read_only.is_some());
    let r = run("db.docs.aggregate([{$match: {v: 7}}, {$limit: 5}])".into()).await;
    assert!(r.source.is_some(), "{:?}", r.read_only);
    let r = run("db.docs.aggregate([{$group: {_id: '$v', n: {$sum: 1}}}])".into()).await;
    assert!(r.source.is_none());
    assert!(r.read_only.as_deref().unwrap().contains("$group"));
    run("db.createCollection('v_docs')".into()).await;
    c.other
        .client()
        .database(&c.db)
        .run_command(doc! {"drop": "v_docs"})
        .await
        .unwrap();
    c.other
        .client()
        .database(&c.db)
        .run_command(doc! {"create": "v_docs", "viewOn": "docs", "pipeline": []})
        .await
        .unwrap();
    let r = run("db.v_docs.find({})".into()).await;
    assert!(r.source.is_none());
    assert!(r.read_only.as_deref().unwrap().contains("视图"));
    // The collection page: a computed projection is read-only.
    let req = |projection: &str| FindRequest {
        database: c.db.clone(),
        collection: "docs".into(),
        filter: None,
        sort: None,
        projection: Some(projection.into()),
        skip: 0,
        limit: 5,
    };
    assert!(conn.find(&req("{v: 1}")).await.unwrap().read_only.is_none());
    assert!(conn
        .find(&req("{v: {$add: ['$v', 1]}}"))
        .await
        .unwrap()
        .read_only
        .is_some());

    // ---- Non-ObjectId `_id`s: string and Int64 keys. -----------------------------------
    c.other
        .insert_many([
            doc! {"_id": "key-1", "v": 1i32},
            doc! {"_id": 9007199254740993i64, "v": 1i32},
        ])
        .await
        .unwrap();
    for id in [Bson::String("key-1".into()), Bson::Int64(9007199254740993)] {
        let l = c.load_one(&id).await;
        let mut e = parse(&l);
        e.insert("v", 7i32);
        c.save(vec![update(&l, &e)]).await.unwrap();
        assert_eq!(c.server(&id).await.unwrap().get_i32("v").unwrap(), 7);
    }
}

#[tokio::test]
async fn mongodb_document_editing() {
    let Some((cfg, pw)) = config_from_env() else {
        eprintln!("TEST_MONGO_URL not set; skipping");
        return;
    };
    let env = env();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let db = format!(
        "dbclient_edit_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let sid = env.state.open_session(&id, None).await.unwrap();
    let other_sid = env.state.open_session(&id, None).await.unwrap();
    let client = env
        .state
        .session(&other_sid)
        .await
        .unwrap()
        .document()
        .unwrap()
        .mongo_client()
        .unwrap();
    let ctx = Ctx {
        env: &env,
        sid: sid.clone(),
        db: db.clone(),
        coll: "docs",
        other: client.database(&db).collection("docs"),
    };
    with_cleanup(scenario(&ctx), async {
        let _ = client.database(&db).drop().await;
    })
    .await;
    let names = client.list_database_names().await.unwrap();
    assert!(!names.contains(&db), "test database dropped");
    let _ = env.state.close_session(&sid).await;
    let _ = env.state.close_session(&other_sid).await;
}
