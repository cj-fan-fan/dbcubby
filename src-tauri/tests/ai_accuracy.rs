//! AI 写查询的准确率小测 and timing (1.9.0). The questions and their gold result sets are in
//! `tests/fixtures/ai_accuracy.json` (compare results, not SQL).
//!
//! - `gold_rows_are_current` (SQLite always; PostgreSQL `TEST_PG_URL`, MySQL `TEST_MYSQL_URL`):
//!   the gold SQL still gives the stored rows. `AI_ACCURACY_WRITE_GOLD=1` writes them.
//! - `accuracy_run` (ignored; costs model usage): asks every question through a real source and
//!   runs the answer on the database. Needs `AI_SOURCE=claude` with `CLAUDE_BIN` (optional
//!   `AI_MODEL`, `AI_EFFORT`), or `AI_SOURCE=openai` with `AI_OPENAI_URL` and `AI_MODEL`.
//!   `AI_IDS=pg01,pg02` picks questions; `AI_REPORT=path.json` keeps the details.
//!
//! The run is read-only: an answer that is not a SELECT / WITH is not executed (it counts as
//! wrong). Claude Code runs as the app runs it: in an empty temporary directory, no tools, no
//! MCP servers, no session saved, the owner's settings not loaded.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use db_client_lib::ai::prefs::{AiPrefs, ConnAi, SendLevel, SourceKind};
use db_client_lib::ai::prompt::{Task, TaskInput};
use db_client_lib::ai::Ai;
use db_client_lib::commands::ai::{self as cmd, AskArgs, Env};
use db_client_lib::drivers::DbKind;
use db_client_lib::notes::{ColumnNote, Notes, TargetKind, Term, ValueNote};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::store::virtual_relations::VirtualRelations;
use db_client_lib::value::Cell;
use serde_json::{json, Value as Json};

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ai_accuracy.json")
}

fn fixture() -> Json {
    serde_json::from_str(&std::fs::read_to_string(fixture_path()).unwrap()).unwrap()
}

struct Harness {
    dir: PathBuf,
    state: AppState,
    ai: Ai,
    notes: Notes,
    vrels: VirtualRelations,
    /// db key ("pg" / "mysql" / "sqlite") → (connection id, database)
    conns: HashMap<String, (String, String)>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn config(kind: DbKind, name: &str) -> ConnectionConfig {
    let mut c: ConnectionConfig = serde_json::from_value(json!({"name": name, "kind": kind})).unwrap();
    c.ssl_mode = Some(SslMode::Disable);
    c.environment = Environment::Test;
    c
}

async fn harness() -> Harness {
    let dir = std::env::temp_dir().join(format!("n19-acc-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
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
    let state = AppState::new(store, secrets, ssh, history, favorites, settings);
    let mut h = Harness {
        ai: Ai::open(&dir).unwrap(),
        notes: Notes::new(&dir),
        vrels: VirtualRelations::load(&dir),
        state,
        dir: dir.clone(),
        conns: HashMap::new(),
    };
    // SQLite: a copy of the sample.
    let file = dir.join("n19_sample.sqlite");
    std::fs::copy(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite"), &file).unwrap();
    let mut c = config(DbKind::Sqlite, "n19_acc_sqlite");
    c.file_path = Some(file.display().to_string());
    h.add("sqlite", c, None, "main").await;
    if let Ok(url) = std::env::var("TEST_PG_URL") {
        if !url.is_empty() {
            let parsed: tokio_postgres::Config = url.parse().unwrap();
            let mut c = config(DbKind::Postgres, "n19_acc_pg");
            c.host = Some(match parsed.get_hosts().first() {
                Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
                _ => "localhost".into(),
            });
            c.port = parsed.get_ports().first().copied();
            c.user = parsed.get_user().map(str::to_owned);
            c.database = parsed.get_dbname().map(str::to_owned);
            let db = c.database.clone().unwrap_or_else(|| "postgres".into());
            let pw = parsed.get_password().map(|p| String::from_utf8_lossy(p).into_owned());
            h.add("pg", c, pw, &db).await;
        }
    }
    if let Ok(url) = std::env::var("TEST_MYSQL_URL") {
        if !url.is_empty() {
            let (base, _) = url.split_once('?').unwrap_or((&url, ""));
            let opts = mysql_async::Opts::from_url(base).unwrap();
            let mut c = config(DbKind::Mysql, "n19_acc_mysql");
            c.host = Some(opts.ip_or_hostname().to_owned());
            c.port = Some(opts.tcp_port());
            c.user = opts.user().map(str::to_owned);
            c.database = opts.db_name().map(str::to_owned);
            let db = c.database.clone().unwrap();
            h.add("mysql", c, opts.pass().map(str::to_owned), &db).await;
        }
    }
    h
}

impl Harness {
    async fn add(&mut self, key: &str, mut cfg: ConnectionConfig, pw: Option<String>, db: &str) {
        cfg.save_password = pw.is_some();
        let saved = self.state.store.upsert(cfg).await.unwrap();
        if let Some(pw) = pw {
            self.state.secrets.set_password(&saved.id, &pw).unwrap();
        }
        self.conns.insert(key.to_owned(), (saved.id.clone(), db.to_owned()));
    }

    /// The fixture's notes, as an owner would have written them.
    fn write_notes(&self, notes: &Json) {
        for (key, (id, db)) in &self.conns {
            let schema = (key == "pg").then_some("public");
            self.notes
                .update(id, db, |n, _| {
                    for (table, t) in notes["tables"].as_object().unwrap() {
                        let tn = n.table_mut(schema, table, TargetKind::Table);
                        tn.text = t["text"].as_str().unwrap_or_default().to_owned();
                        for (col, meaning) in t["columns"].as_object().unwrap() {
                            let values = t["values"][col]
                                .as_array()
                                .map(|vs| {
                                    vs.iter()
                                        .map(|v| ValueNote {
                                            value: v[0].as_str().unwrap().into(),
                                            label: v[1].as_str().unwrap().into(),
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            tn.columns.push(ColumnNote {
                                name: col.clone(),
                                meaning: meaning.as_str().unwrap().into(),
                                values,
                                ..Default::default()
                            });
                        }
                    }
                    for (i, t) in notes["terms"].as_array().unwrap().iter().enumerate() {
                        n.terms.push(Term {
                            id: format!("t{i}"),
                            name: t["name"].as_str().unwrap().into(),
                            definition: t["definition"].as_str().unwrap().into(),
                            sql: t["sql"].as_str().unwrap().into(),
                            tables: t["tables"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_owned()).collect(),
                            updated_at: 0,
                        });
                    }
                    Ok(())
                })
                .unwrap();
        }
    }

    async fn rows(&self, key: &str, sql: &str) -> Result<Vec<Vec<String>>, String> {
        let (id, db) = &self.conns[key];
        let conn = self
            .state
            .open_dedicated(id, (key != "sqlite").then_some(db.as_str()))
            .await
            .map_err(|e| e.message)?;
        let r = conn.relational().unwrap().execute(sql, 100_000).await;
        let _ = conn.base().close().await;
        let r = r.map_err(|e| e.message)?;
        let last = r.last().ok_or("没有结果")?;
        Ok(last
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|c| match c {
                        Cell::Null => "NULL".into(),
                        Cell::Text(s) => s.clone(),
                        Cell::Blob { .. } => "<blob>".into(),
                    })
                    .collect()
            })
            .collect())
    }
}

// ---- Comparing results ------------------------------------------------------------------------

/// One value as compared: numbers rounded to 2 places, booleans as 0 / 1, first-of-month
/// timestamps as `YYYY-MM`.
fn norm(v: &str) -> String {
    let t = v.trim();
    match t {
        "t" | "true" | "TRUE" => return "1".into(),
        "f" | "false" | "FALSE" => return "0".into(),
        _ => {}
    }
    if let Ok(n) = t.parse::<f64>() {
        let r = (n * 100.0).round() / 100.0;
        let s = format!("{r:.2}");
        return s.trim_end_matches('0').trim_end_matches('.').to_owned();
    }
    let re_month = t.len() >= 7
        && t.as_bytes()[4] == b'-'
        && t[..4].chars().all(|c| c.is_ascii_digit())
        && t[5..7].chars().all(|c| c.is_ascii_digit());
    if re_month {
        let rest = &t[7..];
        if rest.is_empty() || rest == "-01" || rest.starts_with("-01 00:00:00") || rest.starts_with("-01T00:00:00") {
            return t[..7].to_owned();
        }
    }
    t.to_owned()
}

/// The answer gives the gold rows: same number of rows, and every gold column found among the
/// answer's columns (extra columns are fine), rows matching as a whole.
pub fn same_result(gold: &[Vec<String>], got: &[Vec<String>], ordered: bool) -> bool {
    if gold.len() != got.len() {
        return false;
    }
    if gold.is_empty() {
        return true;
    }
    let gc = gold[0].len();
    let pc = got[0].len();
    if pc < gc {
        return false;
    }
    let g: Vec<Vec<String>> = gold.iter().map(|r| r.iter().map(|v| norm(v)).collect()).collect();
    let p: Vec<Vec<String>> = got.iter().map(|r| r.iter().map(|v| norm(v)).collect()).collect();
    let col = |rows: &[Vec<String>], j: usize| {
        let mut v: Vec<String> = rows.iter().map(|r| r[j].clone()).collect();
        v.sort();
        v
    };
    let candidates: Vec<Vec<usize>> = (0..gc).map(|j| (0..pc).filter(|&k| col(&g, j) == col(&p, k)).collect()).collect();
    fn search(j: usize, cand: &[Vec<usize>], used: &mut Vec<usize>, check: &dyn Fn(&[usize]) -> bool) -> bool {
        if j == cand.len() {
            return check(used);
        }
        for &k in &cand[j] {
            if used.contains(&k) {
                continue;
            }
            used.push(k);
            if search(j + 1, cand, used, check) {
                return true;
            }
            used.pop();
        }
        false
    }
    let check = |assign: &[usize]| {
        let mut a: Vec<Vec<String>> = p.iter().map(|r| assign.iter().map(|&k| r[k].clone()).collect()).collect();
        let mut b = g.clone();
        if !ordered {
            a.sort();
            b.sort();
        }
        a == b
    };
    search(0, &candidates, &mut Vec::new(), &check)
}

#[test]
fn comparing_results() {
    let s = |rows: &[&[&str]]| rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect()).collect::<Vec<Vec<String>>>();
    assert!(same_result(&s(&[&["a", "1"], &["b", "2"]]), &s(&[&["2", "b"], &["1", "a"]]), false));
    assert!(same_result(&s(&[&["1.50"]]), &s(&[&["1.5"]]), false));
    assert!(same_result(&s(&[&["2024-01-01 00:00:00+00", "3"]]), &s(&[&["2024-01", "3"]]), true));
    assert!(same_result(&s(&[&["x", "3"]]), &s(&[&["7", "x", "3"]]), false));
    assert!(!same_result(&s(&[&["a", "1"], &["b", "2"]]), &s(&[&["a", "2"], &["b", "1"]]), false));
    assert!(!same_result(&s(&[&["a", "1"], &["b", "2"]]), &s(&[&["b", "2"], &["a", "1"]]), true));
    assert!(!same_result(&s(&[&["1"]]), &s(&[&["1"], &["1"]]), false));
}

// ---- Gold rows ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gold_rows_are_current() {
    let h = harness().await;
    let mut fx = fixture();
    let write = std::env::var("AI_ACCURACY_WRITE_GOLD").is_ok_and(|v| v == "1");
    let mut changed = false;
    for q in fx["questions"].as_array_mut().unwrap() {
        let db = q["db"].as_str().unwrap().to_owned();
        if !h.conns.contains_key(&db) {
            continue;
        }
        let rows = h.rows(&db, q["gold"].as_str().unwrap()).await.unwrap_or_else(|e| panic!("{}: {e}", q["id"]));
        assert!(!rows.is_empty(), "{} has no rows", q["id"]);
        if write {
            q["goldRows"] = json!(rows);
            changed = true;
        } else if let Some(stored) = q.get("goldRows") {
            let stored: Vec<Vec<String>> = serde_json::from_value(stored.clone()).unwrap();
            let ordered = q["ordered"].as_bool().unwrap_or(false);
            assert!(same_result(&stored, &rows, ordered), "{}: the sample data changed", q["id"]);
        }
    }
    if changed {
        std::fs::write(fixture_path(), serde_json::to_string_pretty(&fx).unwrap() + "\n").unwrap();
    }
}

// ---- The run ------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "asks a real model (AI_SOURCE=claude|openai); see the module docs"]
async fn accuracy_run() {
    let h = harness().await;
    let fx = fixture();
    // 1.10.0: AI_LANG=en asks the English questions with the English UI (and English notes).
    let english = std::env::var("AI_LANG").is_ok_and(|v| v == "en");
    if english {
        db_client_lib::i18n::set(db_client_lib::i18n::Lang::En);
    }
    h.write_notes(&fx[if english { "notesEn" } else { "notes" }]);
    let q_key = if english { "qEn" } else { "q" };
    let source = std::env::var("AI_SOURCE").unwrap_or_default();
    let model = std::env::var("AI_MODEL").ok().filter(|m| !m.is_empty());
    let mut prefs = AiPrefs {
        effort: std::env::var("AI_EFFORT").unwrap_or_else(|_| "low".into()),
        ..AiPrefs::default()
    };
    match source.as_str() {
        "claude" => {
            prefs.source = SourceKind::ClaudeCode;
            prefs.claude_path = std::env::var("CLAUDE_BIN").expect("CLAUDE_BIN");
            prefs.claude_model = model.clone().unwrap_or_default();
        }
        "openai" => {
            prefs.source = SourceKind::OpenAi;
            prefs.openai_base_url = std::env::var("AI_OPENAI_URL").expect("AI_OPENAI_URL");
            prefs.openai_model = model.clone().expect("AI_MODEL");
        }
        _ => panic!("AI_SOURCE=claude|openai"),
    }
    h.ai.prefs.set(prefs).unwrap();
    for (id, _) in h.conns.values() {
        h.ai.prefs.set_conn(id, ConnAi { send: SendLevel::Schema, local_only: false }).unwrap();
    }
    let ids: Option<Vec<String>> = std::env::var("AI_IDS").ok().map(|s| s.split(',').map(str::to_owned).collect());
    let env = Env {
        state: &h.state,
        ai: &h.ai,
        notes: &h.notes,
        vrels: &h.vrels,
        marks: vec![],
    };
    let mut report = Vec::new();
    let (mut right, mut asked) = (0, 0);
    for q in fx["questions"].as_array().unwrap() {
        let id = q["id"].as_str().unwrap();
        let db = q["db"].as_str().unwrap();
        if ids.as_ref().is_some_and(|l| !l.iter().any(|x| x == id)) || !h.conns.contains_key(db) || q.get(q_key).is_none() {
            continue;
        }
        let Some(gold) = q.get("goldRows").and_then(|g| serde_json::from_value::<Vec<Vec<String>>>(g.clone()).ok()) else {
            eprintln!("{id}: no goldRows (run gold_rows_are_current with AI_ACCURACY_WRITE_GOLD=1)");
            continue;
        };
        asked += 1;
        let (conn, database) = &h.conns[db];
        let args = AskArgs {
            conn_id: conn.clone(),
            database: Some(database.clone()),
            task: Task::Generate,
            input: TaskInput { question: q[q_key].as_str().unwrap().into(), ..Default::default() },
            overview_samples: false,
        };
        let mut row = json!({"id": id, "db": db, "q": q[q_key], "gold": q["gold"]});
        let built = match cmd::build_in(&env, &args).await {
            Ok(b) => b,
            Err(e) => {
                row["error"] = json!(e.message);
                report.push(row);
                continue;
            }
        };
        row["tables"] = json!(built.picked.tables);
        match cmd::send_in(&h.ai, &h.state.secrets, &built, Task::Generate, &|_| {}).await {
            Err(e) => {
                row["error"] = json!(format!("{}{}", e.message, e.detail.map(|d| format!("：{d}")).unwrap_or_default()));
            }
            Ok((r, _)) => {
                row["firstMs"] = json!(r.first_ms);
                row["totalMs"] = json!(r.total_ms);
                row["model"] = json!(r.model);
                row["usage"] = json!(r.usage);
                let a = r.answer.unwrap_or_default();
                row["sql"] = json!(a.sql);
                row["assumptions"] = json!(a.assumptions);
                let head = a.sql.trim_start().to_ascii_uppercase();
                if !(head.starts_with("SELECT") || head.starts_with("WITH")) {
                    row["error"] = json!("不是只读查询，没有执行");
                } else {
                    match h.rows(db, &a.sql).await {
                        Err(e) => row["error"] = json!(e),
                        Ok(got) => {
                            let ok = same_result(&gold, &got, q["ordered"].as_bool().unwrap_or(false));
                            row["ok"] = json!(ok);
                            if ok {
                                right += 1;
                            } else {
                                row["got"] = json!(got.iter().take(8).collect::<Vec<_>>());
                                row["goldRows"] = json!(gold.iter().take(8).collect::<Vec<_>>());
                            }
                        }
                    }
                }
            }
        }
        eprintln!(
            "{id} {} {} ms  {}",
            if row["ok"] == json!(true) { "✓" } else { "✗" },
            row["totalMs"],
            row["sql"].as_str().unwrap_or_else(|| row["error"].as_str().unwrap_or(""))
        );
        report.push(row);
    }
    eprintln!("accuracy: {right}/{asked}");
    if let Ok(path) = std::env::var("AI_REPORT") {
        std::fs::write(path, serde_json::to_string_pretty(&json!({"right": right, "asked": asked, "model": model, "source": source, "rows": report})).unwrap()).unwrap();
    }
}

// ---- 问答 (1.14.0) ------------------------------------------------------------------------------

/// 问答's quiz: 20 of the questions above asked the 问答 way (task `ask`), the answer judged by
/// the read check, run by 问答's executor (read-only transaction, plan check, limits) and the
/// result compared with the gold rows. Prints AI time against query time.
/// `AI_SOURCE` etc. as for `accuracy_run`; `QA_IDS` picks questions (default: 8 PostgreSQL,
/// 6 MySQL, 6 SQLite); `AI_REPORT=path.json` keeps the details.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "asks a real model (AI_SOURCE=claude|openai); see the module docs"]
async fn qa_accuracy_run() {
    use db_client_lib::commands::qa::{self as qa, Decision, Qa, QaAskArgs, QaRunArgs, RunDeps};
    let h = harness().await;
    let fx = fixture();
    let english = std::env::var("AI_LANG").is_ok_and(|v| v == "en");
    if english {
        db_client_lib::i18n::set(db_client_lib::i18n::Lang::En);
    }
    h.write_notes(&fx[if english { "notesEn" } else { "notes" }]);
    let q_key = if english { "qEn" } else { "q" };
    let source = std::env::var("AI_SOURCE").unwrap_or_default();
    let model = std::env::var("AI_MODEL").ok().filter(|m| !m.is_empty());
    let mut prefs = AiPrefs { effort: std::env::var("AI_EFFORT").unwrap_or_else(|_| "low".into()), ..AiPrefs::default() };
    match source.as_str() {
        "claude" => {
            prefs.source = SourceKind::ClaudeCode;
            prefs.claude_path = std::env::var("CLAUDE_BIN").expect("CLAUDE_BIN");
            prefs.claude_model = model.clone().unwrap_or_default();
        }
        "openai" => {
            prefs.source = SourceKind::OpenAi;
            prefs.openai_base_url = std::env::var("AI_OPENAI_URL").expect("AI_OPENAI_URL");
            prefs.openai_model = model.clone().expect("AI_MODEL");
        }
        _ => panic!("AI_SOURCE=claude|openai"),
    }
    h.ai.prefs.set(prefs).unwrap();
    for (id, _) in h.conns.values() {
        h.ai.prefs.set_conn(id, ConnAi { send: SendLevel::Schema, local_only: false }).unwrap();
    }
    let default_ids = "pg01,pg02,pg03,pg04,pg05,pg06,pg07,pg08,my01,my02,my03,my04,my05,my06,lt01,lt02,lt03,lt04,lt05,lt06";
    let ids: Vec<String> = std::env::var("QA_IDS").unwrap_or_else(|_| default_ids.into()).split(',').map(str::to_owned).collect();
    let qa_state = Qa::new(&h.dir);
    let env = Env { state: &h.state, ai: &h.ai, notes: &h.notes, vrels: &h.vrels, marks: vec![] };
    let mut report = Vec::new();
    let (mut right, mut asked) = (0, 0);
    let (mut ai_ms, mut query_ms) = (Vec::new(), Vec::new());
    for q in fx["questions"].as_array().unwrap() {
        let id = q["id"].as_str().unwrap();
        let db = q["db"].as_str().unwrap();
        if !ids.iter().any(|x| x == id) || !h.conns.contains_key(db) || q.get(q_key).is_none() {
            continue;
        }
        let gold: Vec<Vec<String>> = serde_json::from_value(q["goldRows"].clone()).unwrap();
        asked += 1;
        let (conn, database) = &h.conns[db];
        let mut row = json!({"id": id, "db": db, "q": q[q_key], "gold": q["gold"]});
        let a = qa::ask_in(&env, &qa_state, &QaAskArgs { conn_id: conn.clone(), database: Some(database.clone()), question: q[q_key].as_str().unwrap().into(), ..Default::default() }).await;
        match a {
            Err(e) => row["error"] = json!(format!("{}{}", e.message, e.detail.map(|d| format!("：{d}")).unwrap_or_default())),
            Ok(a) => {
                ai_ms.push(a.ai_ms);
                row["aiMs"] = json!(a.ai_ms);
                row["sql"] = json!(a.answer.sql);
                row["summary"] = json!(a.answer.summary);
                row["assumptions"] = json!(a.answer.assumptions);
                row["decision"] = json!(a.decision);
                if a.decision != Decision::Auto {
                    row["error"] = json!(format!("not run: {:?} {}", a.decision, a.refused.unwrap_or_default()));
                } else {
                    let deps = RunDeps { state: &h.state, ai: &h.ai, vrels: &h.vrels, health: None, marks: vec![] };
                    let args = QaRunArgs { conn_id: conn.clone(), database: Some(database.clone()), sql: a.answer.sql.clone(), question: String::new(), force: false, confirmed: true };
                    let running = std::sync::Mutex::new(None);
                    match qa::run_in(&deps, &qa_state, &args, id, &running).await {
                        Err(e) => row["error"] = json!(format!("{} {:?}", e.message, e.code)),
                        Ok(out) => {
                            query_ms.push(out.elapsed_ms.round() as u64);
                            row["queryMs"] = json!(out.elapsed_ms.round());
                            let got: Vec<Vec<String>> = out.rows.iter().map(|r| r.iter().map(|c| match c { Cell::Null => "NULL".to_owned(), Cell::Text(t) => t.clone(), Cell::Blob { .. } => "<blob>".to_owned() }).collect()).collect();
                            let ok = same_result(&gold, &got, q["ordered"].as_bool().unwrap_or(false));
                            row["ok"] = json!(ok);
                            if ok {
                                right += 1;
                            } else {
                                row["got"] = json!(got.iter().take(8).collect::<Vec<_>>());
                                row["goldRows"] = json!(gold.iter().take(8).collect::<Vec<_>>());
                            }
                        }
                    }
                }
            }
        }
        eprintln!("{id} {} ai {} ms query {} ms  {}", if row["ok"] == json!(true) { "✓" } else { "✗" }, row["aiMs"], row["queryMs"], row["sql"].as_str().unwrap_or_else(|| row["error"].as_str().unwrap_or("")));
        report.push(row);
    }
    let median = |v: &mut Vec<u64>| -> u64 {
        v.sort_unstable();
        v.get(v.len() / 2).copied().unwrap_or(0)
    };
    let (ai_med, q_med) = (median(&mut ai_ms), median(&mut query_ms));
    let (ai_max, q_max) = (ai_ms.last().copied().unwrap_or(0), query_ms.last().copied().unwrap_or(0));
    eprintln!("qa accuracy: {right}/{asked}; AI median {ai_med} ms (max {ai_max}), query median {q_med} ms (max {q_max})");
    if let Ok(path) = std::env::var("AI_REPORT") {
        std::fs::write(path, serde_json::to_string_pretty(&json!({"right": right, "asked": asked, "model": model, "source": source, "aiMedianMs": ai_med, "aiMaxMs": ai_max, "queryMedianMs": q_med, "queryMaxMs": q_max, "rows": report})).unwrap()).unwrap();
    }
}

// ---- 核对 on real structure --------------------------------------------------------------------

/// Writes what 核对 reads of the sample databases (`LINT_DUMP_DIR`), for the false-positive
/// run in `src/lib/sqlLint.samples.test.ts`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "writes fixtures (LINT_DUMP_DIR)"]
async fn dump_lint_schemas() {
    let dir = PathBuf::from(std::env::var("LINT_DUMP_DIR").expect("LINT_DUMP_DIR"));
    let h = harness().await;
    for (key, (id, db)) in &h.conns {
        let ls = cmd::lint_schema_in(&h.state, &h.ai, &h.vrels, id, db, None).await.unwrap();
        let mut v = serde_json::to_value(&ls).unwrap();
        // Only what the rules read; the sample tables only (others' test objects left out).
        let keep = ["customers", "orders", "order_items", "products", "type_samples", "app_settings", "events"];
        let tables: Vec<Json> = v["schema"]["tables"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| keep.contains(&t["name"].as_str().unwrap_or("")))
            .map(|t| {
                json!({
                    "schema": t["schema"], "name": t["name"], "rows": t["rows"],
                    "primaryKey": t["primaryKey"], "uniques": t["uniques"],
                    "columns": t["columns"].as_array().unwrap().iter().map(|c| json!({
                        "name": c["name"], "dataType": c["dataType"], "nullable": c["nullable"], "pk": c["pk"], "unique": c["unique"]
                    })).collect::<Vec<_>>()
                })
            })
            .collect();
        let names: Vec<String> = tables.iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect();
        let links: Vec<Json> = v["schema"]["links"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| {
                let base = |s: &str| s.rsplit('.').next().unwrap_or(s).to_owned();
                names.contains(&base(l["from"].as_str().unwrap())) && names.contains(&base(l["to"].as_str().unwrap()))
            })
            .cloned()
            .collect();
        v = json!({"kind": key, "sqlMode": ls.sql_mode, "tables": tables, "links": links});
        std::fs::write(dir.join(format!("lint_{key}.json")), serde_json::to_string_pretty(&v).unwrap() + "\n").unwrap();
    }
}
