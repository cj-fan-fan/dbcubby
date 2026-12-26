//! Notes about a database (1.8.0) against real databases:
//!
//! - facts: comments, row estimates, NULL share, distinct values, common values, ranges, enum
//!   hints — and sensitive columns never read (SQLite always; PostgreSQL `TEST_PG_URL`, MySQL
//!   `TEST_MYSQL_URL`, MongoDB `TEST_MONGO_URL`, Redis `TEST_REDIS_URL`);
//! - writing notes back into comments (PostgreSQL, MySQL) and importing comments (only empty
//!   notes are filled);
//! - Markdown export → import round trip with conflicts;
//! - the MCP tools through the real `db-client --mcp`: `get_notes`, `get_glossary`,
//!   `propose_notes`, the notes in `describe_table` / `search_schema`, and a proposal accepted
//!   by the owner.
//!
//! Everything created is named `n18_…` and removed at the end (also when an assertion fails).
// Tests start their own tasks and threads, outside any agent call (no language scope to keep).
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use db_client_lib::agent::access::{Level, Sensitive};
use db_client_lib::agent::log::ActivityQuery;
use db_client_lib::agent::{server, Agent, Host};
use db_client_lib::commands::notes as cmd;
use db_client_lib::drivers::DbKind;
use db_client_lib::notes::facts::Run;
use db_client_lib::notes::{ColumnNote, Notes, TableNote, TargetKind, Term, ValueNote};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::store::virtual_relations::VirtualRelations;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::TokioChildProcess;
use rmcp::{ClientHandler, ServiceExt};
use serde_json::{json, Value as Json};

// ---- Harness ---------------------------------------------------------------------------------

struct TestHost {
    state: AppState,
    notes: Arc<Notes>,
    events: std::sync::Mutex<Vec<String>>,
}

impl Host for TestHost {
    fn state(&self) -> &AppState {
        &self.state
    }
    fn relations(&self) -> Option<Arc<VirtualRelations>> {
        None
    }
    fn notes(&self) -> Option<Arc<Notes>> {
        Some(self.notes.clone())
    }
    fn emit(&self, event: &str, _payload: Json) {
        self.events.lock().unwrap().push(event.to_owned());
    }
    fn present_approval(&self, _title: &str, _body: &str) {}
}

struct Harness {
    dir: PathBuf,
    host: Arc<TestHost>,
    agent: Arc<Agent>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.agent.server.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A temporary folder removed when it goes out of scope, also when an assertion fails.
struct TmpDir(PathBuf);

impl TmpDir {
    fn new(prefix: &str) -> Self {
        Self(std::env::temp_dir().join(format!("{prefix}-{}", suffix())))
    }
}

impl std::ops::Deref for TmpDir {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

impl AsRef<std::path::Path> for TmpDir {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[path = "common/access.rs"]
mod access;

#[path = "common/fake_mysql.rs"]
mod fake_mysql;

fn set_mode(p: &std::path::Path, mode: u32) {
    access::set_mode(p, mode).unwrap();
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

/// Letters only (Redis key patterns turn digit-heavy segments into `*`).
fn letters() -> String {
    suffix().chars().map(|c| if c.is_ascii_digit() { (b'a' + (c as u8 - b'0')) as char } else { c }).collect()
}

fn harness(enabled: bool) -> Harness {
    // Short: the socket path must stay under 104 bytes.
    let dir = PathBuf::from("/tmp").join(format!("n18-{}", suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    set_mode(&dir, 0o700);
    let store = ConfigStore::load(&dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts {
        read_only: vec![],
        app_file: dir.join("known_hosts"),
    }));
    let settings = Settings::load(&dir);
    let mut s = settings.get();
    s.agent.enabled = enabled;
    settings.set(s).unwrap();
    let history = History::open(&dir, settings.clone()).unwrap();
    let favorites = Favorites::load(&dir);
    let state = AppState::new(store, secrets, ssh, history, favorites, settings);
    let agent = Arc::new(Agent::open(&dir.join("agent")).unwrap());
    let host = Arc::new(TestHost {
        state,
        notes: Arc::new(Notes::new(&dir)),
        events: Default::default(),
    });
    Harness { dir, host, agent }
}

impl Harness {
    async fn add(&self, mut cfg: ConnectionConfig, password: Option<String>) -> ConnectionConfig {
        cfg.save_password = password.is_some();
        let saved = self.host.state.store.upsert(cfg).await.unwrap();
        if let Some(pw) = password {
            self.host.state.secrets.set_password(&saved.id, &pw).unwrap();
        }
        saved
    }

    fn set_access(&self, id: &str, level: Level, sensitive: Vec<Sensitive>) {
        let mut a = self.agent.access.get(id);
        a.level = level;
        a.sensitive = sensitive;
        self.agent.access.set(id, a).unwrap();
        self.agent.tools_changed();
    }

    fn marks(&self, id: &str) -> Vec<Sensitive> {
        self.agent.access.get(id).sensitive
    }

    fn notes(&self) -> &Notes {
        &self.host.notes
    }

    async fn collect(&self, id: &str, db: &str, only: cmd::Only) -> usize {
        let cancel = AtomicBool::new(false);
        let progress = |_: usize, _: usize, _: &str| {};
        let run = Run::new(&cancel, &progress);
        cmd::facts_run_in(&self.host.state, self.notes(), id, db, &self.marks(id), only, &run)
            .await
            .unwrap()
    }
}

/// Everything the facts files of a connection hold (one file per database).
fn facts_raw(h: &Harness, id: &str) -> String {
    let dir = h.dir.join(format!("notes/{id}.facts"));
    let mut out = String::new();
    for e in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        out.push_str(&std::fs::read_to_string(e.unwrap().path()).unwrap());
    }
    out
}

fn config(kind: DbKind, name: &str) -> ConnectionConfig {
    let mut c: ConnectionConfig = serde_json::from_value(json!({"name": name, "kind": kind})).unwrap();
    c.ssl_mode = Some(SslMode::Disable);
    c.environment = Environment::Test;
    c
}

fn sens(table: &str, name: &str) -> Sensitive {
    Sensitive {
        table: table.into(),
        name: name.into(),
        ..Default::default()
    }
}

// ---- SQLite (always) ---------------------------------------------------------------------------

fn sqlite_file(dir: &Path) -> PathBuf {
    let p = dir.join("n18_shop.sqlite");
    let c = rusqlite::Connection::open(&p).unwrap();
    c.execute_batch(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT, level INTEGER);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES users(id), status INTEGER NOT NULL,
                              amount INTEGER, state TEXT, created_at DATETIME, note TEXT);",
    )
    .unwrap();
    for i in 1..=40 {
        c.execute(
            "INSERT INTO users VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![i, format!("user{i}"), format!("secret{i}@example.com"), if i % 4 == 0 { None } else { Some(i % 3) }],
        )
        .unwrap();
    }
    for i in 1..=300 {
        c.execute(
            "INSERT INTO orders VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                i,
                1 + i % 40,
                1 + i % 3,
                i * 100,
                ["paid", "pending"][i as usize % 2],
                format!("2024-0{}-1{} 10:00:00", 1 + i % 9, i % 10),
                if i % 10 == 0 { None } else { Some(format!("note {i}")) }
            ],
        )
        .unwrap();
    }
    p
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_facts_markdown_and_sensitive() {
    let h = harness(true);
    let file = sqlite_file(&h.dir);
    let mut cfg = config(DbKind::Sqlite, "n18_shop");
    cfg.file_path = Some(file.display().to_string());
    let cfg = h.add(cfg, None).await;
    h.set_access(&cfg.id, Level::Schema, vec![sens("users", "email")]);

    // Plan first (what a production run shows): the sensitive column is not in it.
    let plan = cmd::facts_plan_in(&h.host.state, &cfg.id, "main", &h.marks(&cfg.id), None).await.unwrap();
    assert_eq!(plan.tables, 2);
    assert!(plan.statements.iter().all(|s| !s.contains("email")), "{:?}", plan.statements);
    assert!(plan.statements.iter().any(|s| s.contains("LIMIT 5000")));
    assert_eq!(plan.skipped_sensitive, 1);

    assert_eq!(h.collect(&cfg.id, "main", None).await, 2);
    let f = h.notes().facts(&cfg.id, "main");
    assert!(f.collected_at > 0);
    let orders = f.table(None, "orders").unwrap();
    assert_eq!(orders.sampled, 300);
    let status = orders.column("status").unwrap();
    assert!(status.enum_like, "{status:?}");
    assert_eq!(status.top.len(), 3);
    assert_eq!(status.distinct, Some(3));
    let state = orders.column("state").unwrap();
    assert!(state.enum_like);
    let note = orders.column("note").unwrap();
    assert!((note.null_ratio.unwrap() - 0.1).abs() < 0.001);
    assert!(!note.enum_like);
    let amount = orders.column("amount").unwrap();
    assert_eq!(amount.min.as_deref(), Some("100"));
    assert_eq!(amount.max.as_deref(), Some("30000"));
    assert!(!amount.enum_like);
    assert!(!orders.column("user_id").unwrap().enum_like, "foreign keys are not enums");
    let created = orders.column("created_at").unwrap();
    assert!(created.min.as_deref().unwrap().starts_with("2024-01"));
    // The sensitive column: only its type, nothing read.
    let users = f.table(None, "users").unwrap();
    let email = users.column("email").unwrap();
    assert!(email.sensitive && email.top.is_empty() && email.min.is_none() && email.null_ratio.is_none());
    let raw = facts_raw(&h, &cfg.id);
    assert!(!raw.contains("secret1@"), "no sensitive values on disk");
    assert!(raw.contains("paid"));

    // Collecting one table keeps the others.
    h.collect(&cfg.id, "main", Some(vec![(None, "users".into())])).await;
    assert_eq!(h.notes().facts(&cfg.id, "main").tables.len(), 2);

    // Notes: table, columns with values, a term, an example.
    cmd::save_table_in(
        h.notes(),
        &cfg.id,
        "main",
        TableNote {
            name: "orders".into(),
            text: "订单，一行一个。\n不含退款。".into(),
            columns: vec![
                ColumnNote {
                    name: "status".into(),
                    meaning: "订单状态".into(),
                    values: vec![
                        ValueNote { value: "1".into(), label: "待支付".into() },
                        ValueNote { value: "2".into(), label: "已支付".into() },
                        ValueNote { value: "3".into(), label: "已取消".into() },
                    ],
                    ..Default::default()
                },
                ColumnNote { name: "amount".into(), meaning: "金额".into(), unit: "分".into(), ..Default::default() },
            ],
            ..Default::default()
        },
    )
    .unwrap();
    cmd::save_term_in(
        h.notes(),
        &cfg.id,
        "main",
        Term {
            name: "活跃用户".into(),
            definition: "30 天内有订单的用户".into(),
            sql: "SELECT DISTINCT user_id FROM orders WHERE created_at > date('now', '-30 day')".into(),
            tables: vec!["orders".into()],
            ..Default::default()
        },
    )
    .unwrap();
    // A second term with the same name is refused.
    assert!(cmd::save_term_in(h.notes(), &cfg.id, "main", Term { name: "活跃用户".into(), ..Default::default() }).is_err());

    // Markdown: export, change one item in the file, import with the conflict shown.
    let md = h.dir.join("n18_main.notes.md");
    cmd::export_md_in(h.notes(), DbKind::Sqlite, &h.marks(&cfg.id), &cfg.id, "main", md.to_str().unwrap(), false).unwrap();
    let text = std::fs::read_to_string(&md).unwrap();
    assert!(text.contains("- 值 `1`：待支付"), "{text}");
    let edited = text.replace("订单，一行一个。", "订单表（改过）。") + "\n## 表 `users`\n\n用户。\n";
    let imports = cmd::NotesImports::default();
    let p = cmd::import_md_preview_in(h.notes(), &imports, &cfg.id, "main", &edited).unwrap();
    assert_eq!(p.summary.conflicts.len(), 1);
    assert_eq!(p.summary.added, 1);
    // Keep mine for the conflict: users is added, orders keeps its text.
    cmd::import_md_apply_in(h.notes(), &imports, &p.token, &[]).unwrap();
    let n = h.notes().get(&cfg.id, "main");
    assert!(n.table(None, "orders").unwrap().text.starts_with("订单，一行一个"));
    assert_eq!(n.table(None, "users").unwrap().text, "用户。");
    // Same file again, this time taking theirs.
    let p = cmd::import_md_preview_in(h.notes(), &imports, &cfg.id, "main", &edited).unwrap();
    assert_eq!(p.summary.added, 0);
    cmd::import_md_apply_in(h.notes(), &imports, &p.token, &[0]).unwrap();
    assert!(h.notes().get(&cfg.id, "main").table(None, "orders").unwrap().text.starts_with("订单表（改过）"));
    // Round trip: export → import into an empty database key → the same notes.
    cmd::export_md_in(h.notes(), DbKind::Sqlite, &h.marks(&cfg.id), &cfg.id, "main", md.to_str().unwrap(), false).unwrap();
    let again = std::fs::read_to_string(&md).unwrap();
    let p = cmd::import_md_preview_in(h.notes(), &imports, &cfg.id, "copy", &again).unwrap();
    assert!(p.summary.conflicts.is_empty());
    cmd::import_md_apply_in(h.notes(), &imports, &p.token, &[]).unwrap();
    let a = h.notes().get(&cfg.id, "main");
    let b = h.notes().get(&cfg.id, "copy");
    assert_eq!(db_client_lib::notes::markdown::render("x", &a), db_client_lib::notes::markdown::render("x", &b));

    // The overview: coverage per table and the enum hint for `state` (no values written).
    let o = cmd::overview_in(h.notes(), &cfg.id, "main");
    let ov = o.tables.iter().find(|t| t.name == "orders").unwrap();
    assert!(ov.has_text && ov.noted_columns == 2);
    assert_eq!(ov.enum_hints, 1, "state looks like an enum, status already has values");
    assert_eq!(o.terms.len(), 1);
}

// ---- MCP tools (SQLite, through the real `db-client --mcp`) -----------------------------------

#[derive(Clone, Default)]
struct Client;

impl ClientHandler for Client {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(ClientCapabilities::default(), Implementation::new("n18-test", "1.0"))
    }
}

async fn mcp(h: &Harness) -> RunningService<RoleClient, Client> {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_db-client"));
    cmd.arg("--mcp").env("DB_CLIENT_DATA_DIR", &h.dir);
    Client.serve(TokioChildProcess::new(cmd).unwrap()).await.expect("MCP session")
}

async fn call(c: &RunningService<RoleClient, Client>, tool: &str, args: Json) -> (bool, String, Json) {
    let Json::Object(m) = args else { panic!("args") };
    let r = c
        .peer()
        .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(m))
        .await
        .unwrap_or_else(|e| panic!("{tool}: {e}"));
    let text: String = r.content.iter().filter_map(|b| b.as_text().map(|t| t.text.clone())).collect::<Vec<_>>().join("\n");
    (r.is_error.unwrap_or(false), text, r.structured_content.unwrap_or(Json::Null))
}

async fn ok(c: &RunningService<RoleClient, Client>, tool: &str, args: Json) -> Json {
    let (err, text, json) = call(c, tool, args.clone()).await;
    assert!(!err, "{tool} {args} failed: {text}");
    json
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_tools_and_accepting_proposals() {
    let h = harness(true);
    server::start(h.agent.clone(), h.host.clone() as Arc<dyn Host>).unwrap();
    let file = sqlite_file(&h.dir);
    let mut cfg = config(DbKind::Sqlite, "n18_mcp");
    cfg.file_path = Some(file.display().to_string());
    let cfg = h.add(cfg, None).await;
    h.set_access(&cfg.id, Level::Schema, vec![sens("users", "email")]);
    h.collect(&cfg.id, "main", None).await;
    cmd::save_table_in(
        h.notes(),
        &cfg.id,
        "main",
        TableNote {
            name: "users".into(),
            text: "注册用户".into(),
            columns: vec![ColumnNote {
                name: "email".into(),
                meaning: "邮箱".into(),
                values: vec![ValueNote { value: "vip@example.com".into(), label: "VIP".into() }],
                ..Default::default()
            }],
            ..Default::default()
        },
    )
    .unwrap();
    let c = mcp(&h).await;
    let tools: Vec<String> = c.peer().list_all_tools().await.unwrap().into_iter().map(|t| t.name.to_string()).collect();
    for t in ["get_notes", "get_glossary", "propose_notes"] {
        assert!(tools.contains(&t.to_owned()), "{t} at 只看结构: {tools:?}");
    }

    // Overview, then details. Sensitive: no values, ever.
    let o = ok(&c, "get_notes", json!({"connection": "n18_mcp"})).await;
    assert_eq!(o["tables"][0]["name"], "users");
    let d = ok(&c, "get_notes", json!({"connection": "n18_mcp", "tables": ["users", "orders"]})).await;
    let text = d.to_string();
    assert!(!text.contains("vip@example.com") && !text.contains("secret1@"), "{text}");
    assert_eq!(d["tables"][0]["columns"]["email"]["sensitive"], true);
    assert_eq!(d["tables"][0]["facts"]["columns"]["email"]["sensitive"], true);
    // Schema level: counts but no common values or ranges.
    let status = &d["tables"][1]["facts"]["columns"]["status"];
    assert_eq!(status["distinct"], 3);
    assert!(status.get("commonValues").is_none() && status.get("min").is_none(), "{status}");
    // Read level: common values appear (not for the sensitive column).
    h.set_access(&cfg.id, Level::Read, vec![sens("users", "email")]);
    let d = ok(&c, "get_notes", json!({"connection": "n18_mcp", "table": "orders"})).await;
    assert_eq!(d["tables"][0]["facts"]["columns"]["status"]["commonValues"].as_array().unwrap().len(), 3);
    let d = ok(&c, "get_notes", json!({"connection": "n18_mcp", "table": "users"})).await;
    assert!(!d.to_string().contains("secret"), "{d}");

    // describe_table and search_schema carry notes and facts.
    let dt = ok(&c, "describe_table", json!({"connection": "n18_mcp", "table": "users"})).await;
    assert_eq!(dt["note"], "注册用户");
    let email = dt["columns"].as_array().unwrap().iter().find(|c| c["name"] == "email").unwrap();
    assert_eq!(email["note"]["meaning"], "邮箱");
    assert!(email["note"].get("values").is_none());
    let s = ok(&c, "search_schema", json!({"connection": "n18_mcp", "query": "注册"})).await;
    assert!(s["results"].to_string().contains("users"), "{s}");

    // Proposals: several at once; nothing changes until the owner accepts.
    let before = h.notes().get(&cfg.id, "main");
    let p = ok(
        &c,
        "propose_notes",
        json!({"connection": "n18_mcp", "reason": "看了样例数据", "notes": [
            {"table": "orders", "column": "status", "meaning": "订单状态", "values": [{"value": "1", "label": "待支付"}, {"value": "2", "label": "已支付"}]},
            {"table": "orders", "text": "订单表"},
            {"term": "GMV", "definition": "成交总额", "tables": ["orders"]}
        ]}),
    )
    .await;
    assert_eq!(p["proposed"], 3);
    assert_eq!(h.notes().get(&cfg.id, "main"), before, "proposals never apply by themselves");
    let (err, text, _) = call(&c, "get_glossary", json!({"connection": "n18_mcp"})).await;
    assert!(!err && text.contains("还没有术语表"), "{text}");
    // A bad batch is refused whole.
    let (err, text, _) = call(&c, "propose_notes", json!({"connection": "n18_mcp", "notes": [{"table": "orders", "column": "x", "meaning": "ok"}, {"meaning": "no target"}]})).await;
    assert!(err && text.contains("第 2 条"), "{text}");
    assert!(h.host.events.lock().unwrap().iter().any(|e| e == "notes-proposals"));

    let waiting = cmd::proposals_in(h.notes(), Some(&cfg.id), None);
    assert_eq!(waiting.len(), 3);
    assert_eq!(waiting[0].proposal.client, "n18-test");
    assert_eq!(waiting[0].proposal.reason, "看了样例数据");
    assert!(waiting[0].current.is_empty());
    // Accept the column edited, the table as it is, reject the term.
    let col = waiting.iter().find(|w| w.proposal.target.column.is_some()).unwrap();
    let mut edited = col.proposal.fields.clone();
    edited.meaning = Some("订单状态（改过）".into());
    cmd::accept_in(h.notes(), std::slice::from_ref(&col.proposal.id), Some(edited)).unwrap();
    let table = waiting.iter().find(|w| w.proposal.target.column.is_none() && w.proposal.target.term.is_none()).unwrap();
    cmd::accept_in(h.notes(), std::slice::from_ref(&table.proposal.id), None).unwrap();
    let term = waiting.iter().find(|w| w.proposal.target.term.is_some()).unwrap();
    h.notes().take_proposals(std::slice::from_ref(&term.proposal.id)).unwrap();
    assert!(cmd::proposals_in(h.notes(), Some(&cfg.id), None).is_empty());
    let n = h.notes().get(&cfg.id, "main");
    let o = n.table(None, "orders").unwrap();
    assert_eq!(o.text, "订单表");
    assert_eq!(o.column("status").unwrap().meaning, "订单状态（改过）");
    assert_eq!(o.column("status").unwrap().values.len(), 2);
    assert!(n.terms.is_empty());
    // The agent sees the accepted notes now.
    let d = ok(&c, "get_notes", json!({"connection": "n18_mcp", "table": "orders"})).await;
    assert_eq!(d["tables"][0]["columns"]["status"]["values"][1]["label"], "已支付");

    // Every call is in the activity log, proposals included.
    let log = h.agent.log.list(&ActivityQuery::default()).unwrap();
    assert!(log.iter().any(|a| a.tool == "propose_notes" && a.statement.as_deref().unwrap_or("").contains("订单状态")));
    assert!(log.iter().any(|a| a.tool == "get_notes"));
    drop(c);
}

// ---- Real Claude Code (ignored; one model run, by hand) -------------------------------------

/// Claude Code through `db-client --mcp` reads a SQLite database and proposes notes; nothing
/// changes until the owner accepts (here: `accept_in`, what the 接受 button calls). Needs
/// `CLAUDE_E2E_BIN`. Runs in a fresh temporary directory with only this MCP config
/// (`--strict-mcp-config`), no saved session and no user settings.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn claude_code_proposes_notes() {
    let Some(claude) = std::env::var("CLAUDE_E2E_BIN").ok().filter(|c| !c.is_empty()) else {
        eprintln!("CLAUDE_E2E_BIN not set; skipping");
        return;
    };
    let h = harness(true);
    server::start(h.agent.clone(), h.host.clone() as Arc<dyn Host>).unwrap();
    let file = sqlite_file(&h.dir);
    let mut cfg = config(DbKind::Sqlite, "n18_shop");
    cfg.file_path = Some(file.display().to_string());
    let cfg = h.add(cfg, None).await;
    h.set_access(&cfg.id, Level::Read, vec![sens("users", "email")]);
    h.collect(&cfg.id, "main", None).await;
    let mcp = h.dir.join("mcp.json");
    std::fs::write(
        &mcp,
        serde_json::to_vec_pretty(&json!({"mcpServers": {"dbclient": {
            "command": env!("CARGO_BIN_EXE_db-client"),
            "args": ["--mcp"],
            "env": {"DB_CLIENT_DATA_DIR": h.dir},
        }}}))
        .unwrap(),
    )
    .unwrap();
    let cwd = h.dir.join("cc");
    std::fs::create_dir_all(&cwd).unwrap();
    let prompt = "Use the dbclient MCP tools only. The connection n18_shop is a small shop database. Read its notes \
                  (get_notes), look at the orders table (describe_table, sample_rows), then call propose_notes ONCE with: \
                  a one-sentence description of the orders table, the meaning of the orders.status column including what \
                  each value 1, 2 and 3 most likely means, and a glossary term named 客单价 with a definition and SQL. \
                  Then say what you proposed.";
    let mut proc = std::process::Command::new(&claude);
    proc.current_dir(&cwd)
        .env_clear()
        .args(["-p", prompt, "--mcp-config"])
        .arg(&mcp)
        .args([
            "--strict-mcp-config",
            "--no-session-persistence",
            "--setting-sources",
            "project",
            "--allowedTools",
            "mcp__dbclient",
            "--output-format",
            "text",
        ])
        .stdin(std::process::Stdio::null());
    for k in ["HOME", "PATH", "USER", "LOGNAME", "TMPDIR", "LANG"] {
        if let Ok(v) = std::env::var(k) {
            proc.env(k, v);
        }
    }
    let started = std::time::Instant::now();
    let out = proc.output().expect("run claude");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    eprintln!("---- claude ({:.0} s, {}) ----\n{text}", started.elapsed().as_secs_f64(), out.status);
    assert!(!text.contains("secret1@"), "sensitive value leaked");

    // Proposals wait; the notes did not change.
    let waiting = cmd::proposals_in(h.notes(), Some(&cfg.id), None);
    eprintln!("---- {} proposals ----", waiting.len());
    for w in &waiting {
        eprintln!("{} [{}] {:?}", w.label, w.proposal.client, w.proposal.fields);
    }
    assert!(!waiting.is_empty(), "no proposal");
    assert!(h.notes().get(&cfg.id, "main").tables.is_empty(), "notes changed before acceptance");
    assert!(waiting.iter().any(|w| w.proposal.target.column.as_deref() == Some("status")), "no status proposal");
    // The owner accepts them all.
    let ids: Vec<String> = waiting.iter().map(|w| w.proposal.id.clone()).collect();
    cmd::accept_in(h.notes(), &ids, None).unwrap();
    let n = h.notes().get(&cfg.id, "main");
    let status = n.table(None, "orders").and_then(|t| t.column("status")).expect("status note");
    assert!(!status.meaning.is_empty());
    eprintln!("accepted: orders.status = {}", status.summary());
    let log = h.agent.log.list(&ActivityQuery::default()).unwrap();
    assert!(log.iter().any(|a| a.tool == "propose_notes"));
    for a in log.iter().rev() {
        eprintln!("{:<16} {:<14} {:?}", a.tool, a.client, a.outcome);
    }
}

// ---- PostgreSQL --------------------------------------------------------------------------------

fn pg_from_env() -> Option<(ConnectionConfig, Option<String>, String)> {
    let url = std::env::var("TEST_PG_URL").ok().filter(|u| !u.is_empty())?;
    let parsed: tokio_postgres::Config = url.parse().expect("TEST_PG_URL");
    let mut cfg = config(DbKind::Postgres, "n18_pg");
    cfg.host = Some(match parsed.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
        _ => "localhost".into(),
    });
    cfg.port = parsed.get_ports().first().copied();
    cfg.user = parsed.get_user().map(str::to_owned);
    cfg.database = parsed.get_dbname().map(str::to_owned);
    let pw = parsed.get_password().map(|p| String::from_utf8_lossy(p).into_owned());
    Some((cfg, pw, url))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_facts_and_comments() {
    let Some((cfg, pw, url)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let (admin, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    let s = format!("n18_{}", suffix());
    admin
        .batch_execute(&format!(
            "CREATE SCHEMA {s};
             CREATE TABLE {s}.users (id int PRIMARY KEY, name text, phone text, phone_tail text GENERATED ALWAYS AS (right(phone, 4)) STORED);
             COMMENT ON TABLE {s}.users IS '客户（库里的注释）';
             COMMENT ON COLUMN {s}.users.name IS '姓名';
             CREATE TABLE {s}.orders (id int PRIMARY KEY, status smallint NOT NULL, amount numeric(10,2), paid_at timestamptz, note text);
             INSERT INTO {s}.users (id, name, phone) SELECT g, 'u' || g, '1380000' || lpad(g::text, 4, '0') FROM generate_series(1, 30) g;
             INSERT INTO {s}.orders SELECT g, 1 + g % 3, g * 1.25, timestamptz '2024-01-01' + g * interval '1 hour', CASE WHEN g % 5 = 0 THEN NULL ELSE 'n' END
               FROM generate_series(1, 400) g;
             ANALYZE {s}.orders; ANALYZE {s}.users;"
        ))
        .await
        .unwrap();
    let h = harness(false);
    let db = cfg.database.clone().unwrap();
    let result = std::panic::AssertUnwindSafe(async {
        let cfg = h.add(cfg.clone(), pw.clone()).await;
        h.set_access(&cfg.id, Level::Schema, vec![Sensitive { schema: Some(s.clone()), ..sens("users", "phone") }]);
        let only = Some(vec![(Some(s.clone()), "users".to_owned()), (Some(s.clone()), "orders".to_owned())]);
        let plan = cmd::facts_plan_in(&h.host.state, &cfg.id, &db, &h.marks(&cfg.id), only.clone()).await.unwrap();
        let joined = plan.statements.join("\n");
        assert!(!joined.contains("\"phone\""), "{joined}");
        // The generated copy of the sensitive column is left out too.
        assert!(!joined.contains("phone_tail"), "{joined}");
        assert!(joined.contains("statement_timeout"));
        assert_eq!(h.collect(&cfg.id, &db, only).await, 2);
        let f = h.notes().facts(&cfg.id, &db);
        let o = f.table(Some(&s), "orders").unwrap();
        assert_eq!(o.rows_estimate, Some(400));
        assert!(o.error.is_none(), "{:?}", o.error);
        let st = o.column("status").unwrap();
        assert!(st.enum_like && st.top.len() == 3, "{st:?}");
        assert!((o.column("note").unwrap().null_ratio.unwrap() - 0.2).abs() < 0.001);
        assert_eq!(o.column("amount").unwrap().max.as_deref(), Some("500.00"));
        assert!(o.column("paid_at").unwrap().min.as_deref().unwrap().starts_with("2024-01-01"));
        let u = f.table(Some(&s), "users").unwrap();
        assert_eq!(u.comment.as_deref(), Some("客户（库里的注释）"));
        assert_eq!(u.column("name").unwrap().comment.as_deref(), Some("姓名"));
        for c in ["phone", "phone_tail"] {
            let col = u.column(c).unwrap();
            assert!(col.sensitive && col.top.is_empty() && col.distinct.is_none(), "{col:?}");
        }

        // Import from comments: fills the empty notes only.
        cmd::save_table_in(
            h.notes(),
            &cfg.id,
            &db,
            TableNote { schema: Some(s.clone()), name: "users".into(), text: "我写的说明".into(), ..Default::default() },
        )
        .unwrap();
        let filled = cmd::import_comments_in(&h.host.state, h.notes(), &cfg.id, &db).await.unwrap();
        assert!(filled >= 1);
        let n = h.notes().get(&cfg.id, &db);
        let un = n.table(Some(&s), "users").unwrap();
        assert_eq!(un.text, "我写的说明", "never overwritten");
        assert_eq!(un.column("name").unwrap().meaning, "姓名");

        // Write back: preview, then run; the comments read back match.
        cmd::save_table_in(
            h.notes(),
            &cfg.id,
            &db,
            TableNote {
                schema: Some(s.clone()),
                name: "orders".into(),
                text: "订单 it's".into(),
                columns: vec![ColumnNote {
                    name: "status".into(),
                    meaning: "状态".into(),
                    values: vec![ValueNote { value: "1".into(), label: "待支付".into() }, ValueNote { value: "2".into(), label: "已支付".into() }],
                    ..Default::default()
                }, ColumnNote { name: "gone".into(), meaning: "没有这一列".into(), ..Default::default() }],
                ..Default::default()
            },
        )
        .unwrap();
        let plans = cmd::CommentPlans::default();
        let only = Some(vec![(Some(s.clone()), "orders".to_owned()), (Some(s.clone()), "users".to_owned())]);
        let p = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only.clone(), false).await.unwrap();
        let script = p.plan.script();
        assert!(script.contains("COMMENT ON TABLE") && script.contains("'订单 it''s'"), "{script}");
        assert!(script.contains("状态；1=待支付，2=已支付"), "{script}");
        assert!(p.plan.warnings.iter().any(|w| w.contains("gone")), "{:?}", p.plan.warnings);
        let r = cmd::comments_apply_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &p.token, None).await.unwrap();
        assert!(r.failed.is_none(), "{:?}", r.error);
        let row = admin
            .query_one(&format!("SELECT obj_description('{s}.orders'::regclass, 'pg_class'), col_description('{s}.orders'::regclass, 2)"), &[])
            .await
            .unwrap();
        assert_eq!(row.get::<_, String>(0), "订单 it's");
        assert_eq!(row.get::<_, String>(1), "状态；1=待支付，2=已支付");
        // Nothing left to write; the statements are in the history.
        let again = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only.clone(), false).await.unwrap();
        assert_eq!(again.plan.statement_count(), 0, "{:?}", again.plan.script());
        // A production connection needs the database name.
        let mut prod = h.host.state.store.get(&cfg.id).await.unwrap();
        prod.environment = Environment::Prod;
        h.host.state.store.upsert(prod).await.unwrap();
        cmd::save_table_in(h.notes(), &cfg.id, &db, TableNote { schema: Some(s.clone()), name: "orders".into(), text: "订单（生产）".into(), ..Default::default() }).unwrap();
        let p = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only.clone(), false).await.unwrap();
        assert!(p.production);
        assert!(cmd::comments_apply_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &p.token, Some("wrong")).await.is_err());
        // Pointed elsewhere after the preview (the same server here, so running it would show):
        // nothing runs, and the preview is used up. A new name alone changes nothing.
        let now = h.host.state.store.get(&cfg.id).await.unwrap();
        let p = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only.clone(), false).await.unwrap();
        // (Another name for the same server, whichever the test address uses.)
        let other = if now.host.as_deref() == Some("127.0.0.1") { "localhost" } else { "127.0.0.1" };
        let moved = ConnectionConfig { host: Some(other.into()), ..now.clone() };
        assert!(!moved.same_connection(&now), "{:?}", now.host);
        h.host.state.store.upsert(moved).await.unwrap();
        let e = cmd::comments_apply_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &p.token, Some(&db)).await.unwrap_err();
        assert!(e.code.as_deref() == Some("CONNECTION_CHANGED") && e.message.contains("重新预览"), "{e:?}");
        let row = admin.query_one(&format!("SELECT obj_description('{s}.orders'::regclass, 'pg_class')"), &[]).await.unwrap();
        assert_eq!(row.get::<_, String>(0), "订单 it's");
        h.host.state.store.upsert(now.clone()).await.unwrap();
        let p = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only, false).await.unwrap();
        h.host.state.store.upsert(ConnectionConfig { name: "renamed".into(), ..now }).await.unwrap();
        let r = cmd::comments_apply_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &p.token, Some(&db)).await.unwrap();
        assert!(r.failed.is_none());
    })
    .catch_unwind_compat()
    .await;
    let _ = admin.batch_execute(&format!("DROP SCHEMA IF EXISTS {s} CASCADE")).await;
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

// ---- MySQL -------------------------------------------------------------------------------------

fn mysql_from(var: &str) -> Option<(ConnectionConfig, Option<String>, String)> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let (base, _) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect(var);
    let mut cfg = config(DbKind::Mysql, "n18_my");
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = opts.db_name().map(str::to_owned);
    Some((cfg, opts.pass().map(str::to_owned), base.to_owned()))
}

async fn my_exec(pool: &mysql_async::Pool, sql: &str) {
    use mysql_async::prelude::Queryable;
    let mut c = pool.get_conn().await.unwrap();
    c.query_drop(sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Facts and comments on MySQL (`TEST_MYSQL_URL`) and MariaDB (`TEST_MARIADB_URL`): each
/// sample has the server's time limit (named differently on each).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_facts_and_comments() {
    for var in ["TEST_MYSQL_URL", "TEST_MARIADB_URL"] {
        match mysql_from(var) {
            Some((cfg, pw, url)) => mysql_facts_on(cfg, pw, &url).await,
            None => eprintln!("SKIPPED mysql_facts_and_comments on {var}: not set"),
        }
    }
}

async fn mysql_facts_on(cfg: ConnectionConfig, pw: Option<String>, url: &str) {
    let pool = mysql_async::Pool::new(url);
    let mariadb = {
        use mysql_async::prelude::Queryable;
        let v: String = pool.get_conn().await.unwrap().query_first("SELECT VERSION()").await.unwrap().unwrap();
        v.to_ascii_lowercase().contains("mariadb")
    };
    let s = format!("n18_{}", suffix());
    let (users, orders) = (format!("{s}_users"), format!("{s}_orders"));
    my_exec(&pool, &format!("CREATE TABLE {users} (id int PRIMARY KEY, name varchar(20) NOT NULL COMMENT '姓名', email varchar(64)) COMMENT '客户'")).await;
    my_exec(&pool, &format!("CREATE TABLE {orders} (id int PRIMARY KEY, status tinyint NOT NULL DEFAULT 1, amount decimal(10,2) unsigned, state enum('a','b') NOT NULL)")).await;
    my_exec(&pool, &format!("INSERT INTO {users} WITH RECURSIVE g(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 30) SELECT n, concat('u', n), concat('hidden', n, '@x.example') FROM g")).await;
    my_exec(&pool, &format!("INSERT INTO {orders} WITH RECURSIVE g(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 120) SELECT n, 1 + n % 2, n * 2.5, IF(n % 2 = 0, 'a', 'b') FROM g")).await;
    let h = harness(false);
    let db = cfg.database.clone().unwrap();
    let result = std::panic::AssertUnwindSafe(async {
        let cfg = h.add(cfg.clone(), pw.clone()).await;
        h.set_access(&cfg.id, Level::Schema, vec![sens(&users, "email")]);
        let only = Some(vec![(None, users.clone()), (None, orders.clone())]);
        let plan = cmd::facts_plan_in(&h.host.state, &cfg.id, &db, &h.marks(&cfg.id), only.clone()).await.unwrap();
        let joined = plan.statements.join("\n");
        let limit = if mariadb { "SET SESSION max_statement_time = 5" } else { "SET SESSION max_execution_time = 5000" };
        assert!(joined.contains(limit) && !joined.contains("`email`"), "{joined}");
        assert_eq!(h.collect(&cfg.id, &db, only).await, 2);
        let f = h.notes().facts(&cfg.id, &db);
        let o = f.table(None, &orders).unwrap();
        assert!(o.error.is_none(), "{:?}", o.error);
        assert!(o.column("status").unwrap().enum_like);
        assert_eq!(o.column("amount").unwrap().max.as_deref(), Some("300.00"));
        let u = f.table(None, &users).unwrap();
        assert_eq!(u.comment.as_deref(), Some("客户"));
        assert!(u.column("email").unwrap().sensitive && u.column("email").unwrap().top.is_empty());
        let raw = facts_raw(&h, &cfg.id);
        assert!(!raw.contains("hidden1@"));

        // Import comments (fills empty), then write back: MODIFY COLUMN keeps the definition.
        cmd::import_comments_in(&h.host.state, h.notes(), &cfg.id, &db).await.unwrap();
        assert_eq!(h.notes().get(&cfg.id, &db).table(None, &users).unwrap().column("name").unwrap().meaning, "姓名");
        cmd::save_table_in(
            h.notes(),
            &cfg.id,
            &db,
            TableNote {
                name: orders.clone(),
                text: "订单".into(),
                columns: vec![ColumnNote {
                    name: "status".into(),
                    meaning: "状态".into(),
                    values: vec![ValueNote { value: "1".into(), label: "待支付".into() }],
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .unwrap();
        let plans = cmd::CommentPlans::default();
        let only = Some(vec![(None, orders.clone())]);
        let p = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only.clone(), false).await.unwrap();
        let script = p.plan.script();
        assert!(script.contains("COMMENT = '订单'") || script.contains("COMMENT='订单'"), "{script}");
        assert!(script.contains("MODIFY COLUMN") && script.contains("DEFAULT") && script.contains("状态；1=待支付"), "{script}");
        let r = cmd::comments_apply_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &p.token, None).await.unwrap();
        assert!(r.failed.is_none(), "{:?}", r.error);
        use mysql_async::prelude::Queryable;
        let mut c = pool.get_conn().await.unwrap();
        let (tc, cc, def, ty): (String, String, Option<String>, String) = c
            .query_first(format!(
                "SELECT t.TABLE_COMMENT, c.COLUMN_COMMENT, c.COLUMN_DEFAULT, c.COLUMN_TYPE FROM information_schema.TABLES t \
                 JOIN information_schema.COLUMNS c ON c.TABLE_SCHEMA = t.TABLE_SCHEMA AND c.TABLE_NAME = t.TABLE_NAME \
                 WHERE t.TABLE_SCHEMA = DATABASE() AND t.TABLE_NAME = '{orders}' AND c.COLUMN_NAME = 'status'"
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tc, "订单");
        assert_eq!(cc, "状态；1=待支付");
        assert_eq!(def.as_deref(), Some("1"));
        // MariaDB keeps the display width.
        assert_eq!(ty, if mariadb { "tinyint(4)" } else { "tinyint" });
        let again = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only, false).await.unwrap();
        assert_eq!(again.plan.statement_count(), 0, "{}", again.plan.script());
    })
    .catch_unwind_compat()
    .await;
    my_exec(&pool, &format!("DROP TABLE IF EXISTS {orders}, {users}")).await;
    pool.disconnect().await.unwrap();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// A server that refuses the time limit: nothing is collected, and nothing read after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn facts_need_the_time_limit() {
    let fake = fake_mysql::FakeMysql::start("10.11.9-MariaDB", |q| {
        let q = q.trim_start().to_ascii_lowercase();
        if q.starts_with("show variables") {
            Some(fake_mysql::Reply::rows(&["Variable_name", "Value"], &[&["version", "10.11.9-MariaDB"], &["innodb_version", "10.11.9"]]))
        } else if q.starts_with("set session max_statement_time") {
            Some(fake_mysql::Reply::Err(1193, "HY000", "Unknown system variable 'max_statement_time'".into()))
        } else {
            None
        }
    });
    let h = harness(false);
    let mut cfg = config(DbKind::Mysql, "n18_fake");
    cfg.host = Some("127.0.0.1".into());
    cfg.port = Some(fake.port);
    cfg.user = Some("x".into());
    cfg.database = Some("shop".into());
    let cfg = h.add(cfg, Some(["fake", "-pw"].concat())).await;
    let plan = cmd::facts_plan_in(&h.host.state, &cfg.id, "shop", &[], None).await.unwrap();
    assert_eq!(plan.statements.first().map(String::as_str), Some("SET SESSION max_statement_time = 5"), "{:?}", plan.statements);
    let cancel = AtomicBool::new(false);
    let progress = |_: usize, _: usize, _: &str| {};
    let run = Run::new(&cancel, &progress);
    let e = cmd::facts_run_in(&h.host.state, h.notes(), &cfg.id, "shop", &[], None, &run).await.expect_err("no limit, no samples");
    assert!(e.message.contains("时间上限") || e.message.contains("time limit"), "{e:?}");
    let got = fake.got();
    let at = got.iter().rposition(|q| q.to_ascii_lowercase().contains("max_statement_time")).unwrap();
    assert!(got[at + 1..].iter().all(|q| !q.trim_start().to_ascii_lowercase().starts_with("select")), "{:?}", &got[at + 1..]);
}

// ---- MongoDB -----------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mongo_facts() {
    let Some(url) = std::env::var("TEST_MONGO_URL").ok().filter(|u| !u.is_empty()) else {
        eprintln!("TEST_MONGO_URL not set; skipping");
        return;
    };
    use mongodb::bson::doc;
    let admin = mongodb::Client::with_uri_str(&url).await.unwrap();
    let dbn = format!("n18_{}", suffix());
    let docs: Vec<_> = (0..60)
        .map(|i| {
            let kind = ["web", "app", "api"][i % 3];
            doc! {"_id": i as i64, "kind": kind, "profile": {"phone": format!("555-{i:04}"), "city": "sh"}, "score": i as i64}
        })
        .collect();
    admin.database(&dbn).collection::<mongodb::bson::Document>("events").insert_many(docs).await.unwrap();
    let h = harness(false);
    let result = std::panic::AssertUnwindSafe(async {
        let mut cfg = config(DbKind::Mongodb, "n18_mg");
        cfg.uri = Some(url.clone());
        let cfg = h.add(cfg, None).await;
        h.set_access(&cfg.id, Level::Schema, vec![sens("events", "profile.phone")]);
        assert_eq!(h.collect(&cfg.id, &dbn, None).await, 1);
        let f = h.notes().facts(&cfg.id, &dbn);
        let e = f.table(None, "events").unwrap();
        assert_eq!(e.kind, TargetKind::Collection);
        assert_eq!(e.sampled, 60);
        assert!(e.column("kind").unwrap().enum_like);
        assert_eq!(e.column("score").unwrap().max.as_deref(), Some("59"));
        let phone = e.column("profile.phone").unwrap();
        assert!(phone.sensitive && phone.top.is_empty());
        let raw = facts_raw(&h, &cfg.id);
        assert!(!raw.contains("555-0001"));
    })
    .catch_unwind_compat()
    .await;
    let _ = admin.database(&dbn).drop().await;
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

// ---- Redis -------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_facts() {
    let Some(url) = std::env::var("TEST_REDIS_URL").ok().filter(|u| !u.is_empty()) else {
        eprintln!("TEST_REDIS_URL not set; skipping");
        return;
    };
    let client = redis::Client::open(url.as_str()).unwrap();
    let info = client.get_connection_info().clone();
    let addr = info.addr().to_string();
    let (host, port) = addr.rsplit_once(':').unwrap_or((&addr, "6379"));
    let dbnum = info.redis_settings().db();
    let mut con = client.get_multiplexed_async_connection().await.unwrap();
    let p = format!("n18{}", letters());
    for i in 0..30 {
        let _: () = redis::cmd("HSET").arg(format!("{p}:user:{i}:profile")).arg("name").arg("x").query_async(&mut con).await.unwrap();
    }
    let _: () = redis::cmd("SET").arg(format!("{p}:config")).arg("v").query_async(&mut con).await.unwrap();
    let h = harness(false);
    let result = std::panic::AssertUnwindSafe(async {
        let mut cfg = config(DbKind::Redis, "n18_rd");
        cfg.host = Some(host.to_owned());
        cfg.port = port.parse().ok();
        cfg.database = Some(dbnum.to_string());
        let cfg = h.add(cfg, None).await;
        let n = h.collect(&cfg.id, &dbnum.to_string(), None).await;
        assert!(n >= 2);
        let f = h.notes().facts(&cfg.id, &dbnum.to_string());
        let t = f.table(None, &format!("{p}:user:*:profile")).unwrap_or_else(|| panic!("{:?}", f.tables.iter().map(|t| &t.name).collect::<Vec<_>>()));
        assert_eq!(t.kind, TargetKind::KeyPattern);
        assert_eq!(t.sampled, 30);
        assert_eq!(t.key_type.as_deref(), Some("hash"));
        assert!(f.table(None, &format!("{p}:config")).is_some());
    })
    .catch_unwind_compat()
    .await;
    let keys: Vec<String> = redis::cmd("KEYS").arg(format!("{p}:*")).query_async(&mut con).await.unwrap();
    if !keys.is_empty() {
        let _: () = redis::cmd("DEL").arg(&keys).query_async(&mut con).await.unwrap();
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

// ---- Performance (5000 tables) -------------------------------------------------------------------

/// The overview with 5000 noted tables (10 notes each), read fresh from disk: under 200 ms.
#[test]
fn overview_with_5000_tables() {
    let dir = TmpDir::new("n18-perf");
    let notes = Notes::new(&dir);
    notes
        .update("perf", "big", |n, _| {
            for i in 0..5000 {
                let t = n.table_mut(Some("public"), &format!("table_{i:05}"), TargetKind::Table);
                t.text = format!("第 {i} 张表：存放某种业务记录，按天分区。\n第二行说明。");
                for c in 0..10 {
                    t.columns.push(ColumnNote {
                        name: format!("col_{c}"),
                        meaning: format!("第 {c} 列的含义"),
                        values: if c == 0 { vec![ValueNote { value: "1".into(), label: "有效".into() }] } else { vec![] },
                        ..Default::default()
                    });
                }
            }
            Ok(())
        })
        .unwrap();
    let size = std::fs::metadata(dir.join("notes/perf.json")).unwrap().len();
    let mut times = Vec::new();
    for _ in 0..5 {
        let fresh = Notes::new(&dir);
        let t = std::time::Instant::now();
        let o = cmd::overview_in(&fresh, "perf", "big");
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(o.tables.len(), 5000);
    }
    let fresh = Notes::new(&dir);
    let _ = fresh.connection("perf");
    let t = std::time::Instant::now();
    let b = cmd::brief_of(&fresh.get("perf", "big"));
    let brief_ms = t.elapsed().as_secs_f64() * 1000.0;
    let brief_bytes = serde_json::to_vec(&b).unwrap().len();
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    eprintln!(
        "PERF notes overview, 5000 tables × 10 column notes ({:.1} MB file), cold load + overview: median {:.1} ms (min {:.1}, max {:.1}); brief {:.1} ms, {:.1} MB",
        size as f64 / 1e6,
        times[2],
        times[0],
        times[4],
        brief_ms,
        brief_bytes as f64 / 1e6
    );
    if !cfg!(debug_assertions) {
        assert!(times[2] < 200.0, "{times:?}");
    }
}

// ---- Small helper: catch a panic in an async block ------------------------------------------------

trait CatchUnwind: std::future::Future + Sized {
    fn catch_unwind_compat(self) -> futures_util::future::CatchUnwind<Self>
    where
        Self: std::panic::UnwindSafe,
    {
        futures_util::FutureExt::catch_unwind(self)
    }
}

impl<F: std::future::Future> CatchUnwind for F {}

// ---- Problems found before 1.8.0 was released ---------------------------------------------------

/// SQLite FTS tables over a sensitive column (and their shadow tables) are never read:
/// no SELECT in the plan, no values on disk, none through get_notes / describe_table — not
/// even the owner's value meanings written on them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fts_tables_are_never_read() {
    let h = harness(true);
    server::start(h.agent.clone(), h.host.clone() as Arc<dyn Host>).unwrap();
    let p = h.dir.join("n18_fts.sqlite");
    {
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, email_lc TEXT GENERATED ALWAYS AS (lower(email)) VIRTUAL);
             CREATE VIRTUAL TABLE users_fts USING fts5(email, content='');
             CREATE VIRTUAL TABLE users_fts4 USING fts4(email);",
        )
        .unwrap();
        for i in 1..=20 {
            c.execute("INSERT INTO users(id, email) VALUES (?1, ?2)", rusqlite::params![i, format!("N18SECRET{}@x.com", i % 3)]).unwrap();
            c.execute("INSERT INTO users_fts4(email) VALUES (?1)", rusqlite::params![format!("N18SECRET{}@x.com", i % 3)]).unwrap();
        }
    }
    let mut cfg = config(DbKind::Sqlite, "n18_fts");
    cfg.file_path = Some(p.display().to_string());
    let cfg = h.add(cfg, None).await;
    h.set_access(&cfg.id, Level::Read, vec![sens("users", "email")]);
    let plan = cmd::facts_plan_in(&h.host.state, &cfg.id, "main", &h.marks(&cfg.id), None).await.unwrap();
    for s in &plan.statements {
        assert!(!s.to_lowercase().contains("fts"), "FTS read: {s}");
        assert!(!s.contains("\"email"), "sensitive column or copy read: {s}");
    }
    h.collect(&cfg.id, "main", None).await;
    assert!(!facts_raw(&h, &cfg.id).to_lowercase().contains("n18secret"), "a sensitive value reached the facts file");
    // The owner's value meanings on the FTS table are not handed out either.
    cmd::save_table_in(
        h.notes(),
        &cfg.id,
        "main",
        TableNote {
            name: "users_fts4".into(),
            columns: vec![ColumnNote {
                name: "email".into(),
                meaning: "邮箱".into(),
                values: vec![ValueNote { value: "N18SECRET1@x.com".into(), label: "VIP".into() }],
                ..Default::default()
            }],
            ..Default::default()
        },
    )
    .unwrap();
    let c = mcp(&h).await;
    for t in ["users_fts4", "users_fts4_content", "users_fts_data", "users"] {
        let (_, _, j) = call(&c, "get_notes", json!({"connection": "n18_fts", "table": t})).await;
        assert!(!j.to_string().contains("N18SECRET"), "get_notes {t}: {j}");
        let (_, _, j) = call(&c, "describe_table", json!({"connection": "n18_fts", "table": t})).await;
        assert!(!j.to_string().contains("N18SECRET"), "describe_table {t}: {j}");
    }
    c.cancel().await.ok();
}

/// MySQL write-back changes comments and nothing else: ZEROFILL, INVISIBLE, SRID (with a
/// spatial index), COLUMN_FORMAT, STORAGE, expression defaults, generated columns stay; a
/// second preview is empty (also with emoji, M6).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_write_back_changes_only_comments() {
    let Some((cfg, pw, url)) = mysql_from("TEST_MYSQL_URL") else { return };
    let pool = mysql_async::Pool::new(url.as_str());
    let t = format!("n18_wb_{}", suffix());
    let ddl = format!(
        r#"CREATE TABLE {t} (
      id bigint unsigned NOT NULL AUTO_INCREMENT,
      a int(5) unsigned zerofill DEFAULT NULL,
      b varchar(30) CHARACTER SET latin1 COLLATE latin1_bin NOT NULL DEFAULT 'x''y\\z',
      c varchar(30) COLLATE utf8mb4_bin DEFAULT NULL,
      d decimal(10,2) DEFAULT '1.50',
      e timestamp(3) NOT NULL DEFAULT CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3),
      g int GENERATED ALWAYS AS ((a * 2)) VIRTUAL,
      h varchar(80) GENERATED ALWAYS AS (concat(b, _utf8mb4'\\', c)) STORED,
      i int DEFAULT NULL /*!80023 INVISIBLE */,
      j enum('a','b''c','d\\e') DEFAULT 'a',
      l json DEFAULT (json_object()),
      n point NOT NULL /*!80003 SRID 4326 */,
      p bit(3) DEFAULT b'101',
      q double DEFAULT (rand()),
      r varchar(20) DEFAULT NULL COMMENT 'existing',
      u binary(16) DEFAULT (uuid_to_bin(uuid())),
      x int NOT NULL DEFAULT '0' COLUMN_FORMAT DYNAMIC,
      y varchar(10) NOT NULL STORAGE DISK DEFAULT 'q',
      PRIMARY KEY (id),
      SPATIAL KEY sp (n)
    ) ENGINE=InnoDB COMMENT='old table'"#
    );
    my_exec(&pool, &ddl).await;
    let show = |pool: mysql_async::Pool, t: String| async move {
        use mysql_async::prelude::Queryable;
        let mut c = pool.get_conn().await.unwrap();
        let row: (String, String) = c.query_first(format!("SHOW CREATE TABLE {t}")).await.unwrap().unwrap();
        row.1
    };
    let before = show(pool.clone(), t.clone()).await;
    let h = harness(false);
    let db = cfg.database.clone().unwrap();
    let result = std::panic::AssertUnwindSafe(async {
        let cfg = h.add(cfg.clone(), pw.clone()).await;
        let tricky = "it's \"q\" back\\slash 100% _ \u{1F600} 中文";
        let cols = ["id", "a", "b", "c", "d", "e", "g", "h", "i", "j", "l", "n", "p", "q", "r", "u", "x", "y"];
        cmd::save_table_in(
            h.notes(),
            &cfg.id,
            &db,
            TableNote {
                name: t.clone(),
                text: format!("表说明 {tricky}\n第二行"),
                columns: cols
                    .iter()
                    .map(|c| ColumnNote { name: c.to_string(), meaning: format!("{c} {tricky}"), remark: "备注\n换行".into(), ..Default::default() })
                    .collect(),
                ..Default::default()
            },
        )
        .unwrap();
        let plans = cmd::CommentPlans::default();
        let only = Some(vec![(None, t.clone())]);
        let p = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only.clone(), false).await.unwrap();
        assert_eq!(p.plan.tables.len(), 1);
        assert!(!p.plan.tables[0].may_rebuild);
        assert!(p.plan.warnings.iter().any(|w| w.contains("emoji")), "{:?}", p.plan.warnings);
        let script = p.plan.script();
        assert!(script.contains("ALGORITHM=INSTANT"), "{script}");
        assert!(script.contains("zerofill") && script.contains("INVISIBLE") && script.contains("SRID 4326"), "{script}");
        let r = cmd::comments_apply_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &p.token, None).await.unwrap();
        assert!(r.failed.is_none() && r.needs_rebuild.is_empty() && r.definition_changed.is_empty(), "{r:?}");
        let after = show(pool.clone(), t.clone()).await;
        let strip = |s: &str| -> Vec<String> {
            db_client_lib::design::mysql_create::columns(s)
                .unwrap()
                .iter()
                .map(|c| db_client_lib::design::mysql_create::without_comment(&c.def))
                .collect()
        };
        assert_eq!(strip(&before), strip(&after), "definitions changed:\n{before}\n---\n{after}");
        assert!(after.contains("COMMENT '表说明") || after.contains("COMMENT='表说明"), "{after}");
        // Nothing left to write, emoji or not.
        let p2 = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only, false).await.unwrap();
        assert_eq!(p2.plan.statement_count(), 0, "{}", p2.plan.script());
    })
    .catch_unwind_compat()
    .await;
    my_exec(&pool, &format!("DROP TABLE IF EXISTS {t}")).await;
    pool.disconnect().await.unwrap();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// When MySQL refuses the algorithm, nothing is retried behind the owner's back: the
/// table is reported (with what already ran), and written only after a preview that allows
/// a rebuild — which says so and has no ALGORITHM clause.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_rebuild_needs_the_owner() {
    use db_client_lib::error::DbError;
    // The decision, with the error MySQL gives (1845).
    let refused = || {
        let mut e = DbError::query("ALGORITHM=INSTANT is not supported for this operation. Try ALGORITHM=COPY.");
        e.code = Some("1845".into());
        e
    };
    let plan = db_client_lib::notes::comments::TablePlan {
        schema: None,
        table: "t".into(),
        statements: vec!["A".into(), "B".into()],
        may_rebuild: false,
        plan: None,
        table_ref: Default::default(),
        before: vec![],
    };
    let mut out = cmd::CommentsResult::default();
    cmd::settle_mysql_table(&mut out, "t".into(), &plan, vec![], Some(refused()));
    assert_eq!(out.needs_rebuild, vec![(None, "t".to_owned())]);
    assert!(out.failed.is_none() && out.done.is_empty());
    let mut out = cmd::CommentsResult::default();
    cmd::settle_mysql_table(&mut out, "t".into(), &plan, vec!["A".into()], Some(refused()));
    assert_eq!(out.partial, ["A"]);
    assert!(out.failed.is_some() && out.error.unwrap().message.contains("只改了一部分"));
    let mut out = cmd::CommentsResult::default();
    cmd::settle_mysql_table(&mut out, "t".into(), &plan, vec!["A".into()], Some(DbError::query("Lock wait timeout exceeded")));
    assert_eq!(out.partial, ["A"]);
    assert!(out.needs_rebuild.is_empty() && out.failed.is_some());

    let Some((cfg, pw, url)) = mysql_from("TEST_MYSQL_URL") else { return };
    let pool = mysql_async::Pool::new(url.as_str());
    let t = format!("n18_my_{}", suffix());
    my_exec(&pool, &format!("CREATE TABLE {t} (id int NOT NULL PRIMARY KEY, s tinyint DEFAULT 1) ENGINE=MyISAM")).await;
    let h = harness(false);
    let db = cfg.database.clone().unwrap();
    let result = std::panic::AssertUnwindSafe(async {
        let cfg = h.add(cfg.clone(), pw.clone()).await;
        cmd::save_table_in(
            h.notes(),
            &cfg.id,
            &db,
            TableNote { name: t.clone(), text: "表".into(), columns: vec![ColumnNote { name: "s".into(), meaning: "状态".into(), ..Default::default() }], ..Default::default() },
        )
        .unwrap();
        let plans = cmd::CommentPlans::default();
        let only = Some(vec![(None, t.clone())]);
        // The owner agreed to a rebuild: the preview says so, no ALGORITHM clause.
        let p = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only.clone(), true).await.unwrap();
        assert!(p.plan.tables[0].may_rebuild && !p.plan.script().contains("ALGORITHM"), "{}", p.plan.script());
        let r = cmd::comments_apply_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &p.token, None).await.unwrap();
        assert!(r.failed.is_none() && r.done.len() == 1 && r.definition_changed.is_empty(), "{r:?}");
        let p = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only, false).await.unwrap();
        assert_eq!(p.plan.statement_count(), 0);
    })
    .catch_unwind_compat()
    .await;
    my_exec(&pool, &format!("DROP TABLE IF EXISTS {t}")).await;
    pool.disconnect().await.unwrap();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// The designer: ZEROFILL, INVISIBLE, SRID, COLUMN_FORMAT and STORAGE are read and kept when
/// the designer changes a column comment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn designer_keeps_mysql_attributes() {
    let Some((cfg, pw, url)) = mysql_from("TEST_MYSQL_URL") else { return };
    let pool = mysql_async::Pool::new(url.as_str());
    let t = format!("n18_ds_{}", suffix());
    my_exec(
        &pool,
        &format!(
            "CREATE TABLE {t} (id int NOT NULL PRIMARY KEY, a int(5) unsigned zerofill DEFAULT NULL, i int DEFAULT NULL INVISIBLE, \
             n point NOT NULL SRID 4326, x int NOT NULL DEFAULT '0' COLUMN_FORMAT DYNAMIC, y varchar(10) NOT NULL STORAGE DISK DEFAULT 'q', \
             SPATIAL KEY sp (n))"
        ),
    )
    .await;
    let h = harness(false);
    let db = cfg.database.clone().unwrap();
    let result = std::panic::AssertUnwindSafe(async {
        use db_client_lib::design::{apply, ddl, read};
        use db_client_lib::drivers::TableRef;
        let cfg = h.add(cfg.clone(), pw.clone()).await;
        let conn = h.host.state.open_dedicated(&cfg.id, Some(&db)).await.unwrap();
        let rel = conn.relational().unwrap().clone();
        let tref = TableRef { database: db.clone(), schema: None, name: t.clone() };
        let loaded = read::load(rel.as_ref(), DbKind::Mysql, &tref).await.unwrap();
        let col = |n: &str| loaded.design.columns.iter().find(|c| c.name == n).unwrap().clone();
        assert!(col("a").zerofill && col("i").invisible);
        assert_eq!(col("n").srid, Some(4326));
        assert_eq!(col("x").column_format.as_deref(), Some("DYNAMIC"));
        assert_eq!(col("y").storage.as_deref(), Some("DISK"));
        let mut edited = loaded.design.clone();
        for c in &mut edited.columns {
            c.comment = Some(format!("{} 的说明", c.name));
        }
        let ctx = ddl::PlanContext { table: tref.clone(), server_version: rel.server_version().await.unwrap_or_default(), ..Default::default() };
        let plan = ddl::plan(DbKind::Mysql, &ctx, Some(&loaded.design), &edited);
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        let o = apply::apply(rel.as_ref(), DbKind::Mysql, &tref, &t, &plan, &|_: &str, _: f64, _: Option<&db_client_lib::error::DbError>| {}).await;
        assert!(o.ok, "{:?}", o.error);
        let again = read::load(rel.as_ref(), DbKind::Mysql, &tref).await.unwrap();
        for c in &loaded.design.columns {
            let mut a = again.design.columns.iter().find(|x| x.name == c.name).unwrap().clone();
            a.comment = c.comment.clone();
            assert_eq!(&a, c, "column {} changed", c.name);
        }
        let _ = conn.base().close().await;
    })
    .catch_unwind_compat()
    .await;
    my_exec(&pool, &format!("DROP TABLE IF EXISTS {t}")).await;
    pool.disconnect().await.unwrap();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// A sensitive column's value meanings never go into a database comment; the preview
/// lists the column.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sensitive_values_stay_out_of_comments() {
    let Some((cfg, pw, url)) = pg_from_env() else { return };
    let (admin, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    let s = format!("n18_{}", suffix());
    admin
        .batch_execute(&format!("CREATE SCHEMA {s}; CREATE TABLE {s}.\"We\"\"ird T\" (id int PRIMARY KEY, ssn text);"))
        .await
        .unwrap();
    let h = harness(true);
    server::start(h.agent.clone(), h.host.clone() as Arc<dyn Host>).unwrap();
    let db = cfg.database.clone().unwrap();
    let wt = "We\"ird T".to_string();
    let result = std::panic::AssertUnwindSafe(async {
        let cfg = h.add(cfg.clone(), pw.clone()).await;
        h.set_access(&cfg.id, Level::Schema, vec![Sensitive { schema: Some(s.clone()), ..sens(&wt, "ssn") }]);
        cmd::save_table_in(
            h.notes(),
            &cfg.id,
            &db,
            TableNote {
                schema: Some(s.clone()),
                name: wt.clone(),
                columns: vec![ColumnNote {
                    name: "ssn".into(),
                    meaning: "社保号".into(),
                    unit: "位".into(),
                    remark: "只给客服".into(),
                    values: vec![ValueNote { value: "123-45-6781".into(), label: "测试账号".into() }],
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .unwrap();
        let plans = cmd::CommentPlans::default();
        let only = Some(vec![(Some(s.clone()), wt.clone())]);
        let p = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only, false).await.unwrap();
        let script = p.plan.script();
        assert!(!script.contains("123-45") && script.contains("社保号（位）；只给客服"), "{script}");
        assert_eq!(p.plan.sensitive_without_values, vec![format!("{s}.{wt}.ssn")]);
        let r = cmd::comments_apply_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &p.token, None).await.unwrap();
        assert!(r.failed.is_none(), "{r:?}");
        let c = mcp(&h).await;
        let (_, _, j) = call(&c, "describe_table", json!({"connection": "n18_pg", "schema": s, "table": wt})).await;
        assert!(!j.to_string().contains("123-45"), "{j}");
        let (_, _, j) = call(&c, "search_schema", json!({"connection": "n18_pg", "query": "123-45"})).await;
        assert!(!j.to_string().contains("123-45-6781"), "{j}");
        c.cancel().await.ok();
    })
    .catch_unwind_compat()
    .await;
    let _ = admin.batch_execute(&format!("DROP SCHEMA IF EXISTS {s} CASCADE")).await;
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// Proposals cannot be flooded: a full database refuses new ones (and says so) instead of
/// dropping old ones; long values and huge items are refused; the file is compact JSON.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proposal_limits() {
    let h = harness(true);
    server::start(h.agent.clone(), h.host.clone() as Arc<dyn Host>).unwrap();
    let file = sqlite_file(&h.dir);
    let mut cfg = config(DbKind::Sqlite, "n18_flood");
    cfg.file_path = Some(file.display().to_string());
    let cfg = h.add(cfg, None).await;
    h.set_access(&cfg.id, Level::Schema, vec![]);
    let c = mcp(&h).await;
    let first = ok(&c, "propose_notes", json!({"connection": "n18_flood", "notes": [{"table": "orders", "text": "第一条"}]})).await;
    assert_eq!(first["proposed"], json!(1));
    let mut accepted = 1;
    let mut refused = None;
    for i in 0..5 {
        let notes: Vec<Json> = (0..200).map(|k| json!({"table": format!("t{i}_{k}"), "text": "x"})).collect();
        let (err, text, _) = call(&c, "propose_notes", json!({"connection": "n18_flood", "notes": notes})).await;
        if err {
            refused = Some(text);
            break;
        }
        accepted += 200;
    }
    let refused = refused.expect("flooding was never refused");
    assert!(refused.contains("太多建议"), "{refused}");
    assert!(accepted <= db_client_lib::notes::store::MAX_PROPOSALS_PER_DB, "{accepted}");
    let waiting = h.notes().proposals();
    assert_eq!(waiting.len(), accepted);
    assert!(waiting.iter().any(|p| p.fields.text.as_deref() == Some("第一条")), "old proposals are kept");
    // A huge value, a huge item.
    let (err, text, _) = call(&c, "propose_notes", json!({"connection": "n18_flood", "notes": [{"table": "orders", "column": "status", "values": [{"value": "V".repeat(5000), "label": "x"}]}]})).await;
    assert!(err && text.contains("值最多"), "{text}");
    let values: Vec<Json> = (0..30).map(|k| json!({"value": k.to_string(), "label": "铭".repeat(300)})).collect();
    let (err, text, _) = call(&c, "propose_notes", json!({"connection": "n18_flood", "notes": [{"table": "orders", "column": "c", "remark": "备".repeat(3000), "values": values}]})).await;
    assert!(err && text.contains("一条建议最多"), "{text}");
    let raw = std::fs::read_to_string(h.dir.join("notes/proposals.json")).unwrap();
    assert!(!raw.contains("\n "), "proposals.json is not compact");
    c.cancel().await.ok();
}

/// Writers at the same time never lose each other's changes.
#[test]
fn concurrent_updates_keep_every_change() {
    let dir = TmpDir::new("n18-race");
    let notes = Arc::new(Notes::new(&dir));
    let mut hs = Vec::new();
    for t in 0..8 {
        let n = notes.clone();
        hs.push(std::thread::spawn(move || {
            for i in 0..25 {
                n.update("c", "db", |d, _| {
                    d.table_mut(None, &format!("t{t}_{i}"), TargetKind::Table).text = "x".into();
                    Ok(())
                })
                .unwrap();
            }
        }));
    }
    // Facts written meanwhile do not interfere either.
    let n = notes.clone();
    hs.push(std::thread::spawn(move || {
        use db_client_lib::notes::facts::{DbFacts, TableFacts};
        for i in 0..25 {
            let f = DbFacts { collected_at: i, tables: vec![TableFacts { name: format!("f{i}"), ..Default::default() }] };
            n.put_facts("c", "db", f, false, &|_| {}).unwrap();
        }
    }));
    for h in hs {
        h.join().unwrap();
    }
    assert_eq!(notes.get("c", "db").tables.len(), 200);
    assert_eq!(Notes::new(&dir).get("c", "db").tables.len(), 200);
    assert_eq!(Notes::new(&dir).facts("c", "db").tables.len(), 25);
}

/// A column marked sensitive while facts are collected (or afterwards, in the agent
/// settings) has no values on disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn marks_changed_during_collection() {
    let h = harness(false);
    let file = sqlite_file(&h.dir);
    let mut cfg = config(DbKind::Sqlite, "n18_late");
    cfg.file_path = Some(file.display().to_string());
    let cfg = h.add(cfg, None).await;
    let cancel = AtomicBool::new(false);
    let progress = |_: usize, _: usize, _: &str| {};
    let late = || vec![sens("orders", "status")];
    let mut run = Run::new(&cancel, &progress);
    run.marks_now = Some(&late);
    cmd::facts_run_in(&h.host.state, h.notes(), &cfg.id, "main", &[], None, &run).await.unwrap();
    let f = h.notes().facts(&cfg.id, "main");
    let status = f.table(None, "orders").unwrap().column("status").unwrap();
    assert!(status.sensitive && status.top.is_empty(), "{status:?}");
    // Marked later in the agent settings: the values already on disk go.
    h.collect(&cfg.id, "main", None).await;
    assert!(facts_raw(&h, &cfg.id).contains("paid"));
    cmd::scrub_marked(h.notes(), &cfg.id, &[sens("orders", "state")]).unwrap();
    assert!(!facts_raw(&h, &cfg.id).contains("paid"), "values of a newly marked column stayed on disk");
}

/// Unmarking in one database removes only the mark for exactly that place; a wider mark
/// is listed and needs the owner's agreement.
#[test]
fn unmarking_keeps_wider_marks() {
    let wide = sens("users", "email");
    let here = Sensitive { database: Some("a".into()), schema: Some("public".into()), ..sens("users", "email") };
    let other = Sensitive { database: Some("b".into()), schema: Some("public".into()), ..sens("users", "email") };
    let marks = vec![wide.clone(), here.clone(), other.clone()];
    let views = cmd::covering_marks(DbKind::Postgres, &marks, "a", Some("public"), "users", "email");
    assert_eq!(views.len(), 2);
    assert!(views.iter().any(|(_, v)| !v.exact && v.label.contains("所有库")), "{:?}", views.iter().map(|x| &x.1.label).collect::<Vec<_>>());
    let e = cmd::unmark(DbKind::Postgres, &marks, "a", Some("public"), "users", "email", false).unwrap_err();
    assert!(e.message.contains("所有库"), "{}", e.message);
    let after = cmd::unmark(DbKind::Postgres, &marks, "a", Some("public"), "users", "email", true).unwrap();
    assert_eq!(after, vec![other.clone()], "the other database keeps its mark");
    // Only the exact mark: it goes, the rest stays.
    let after = cmd::unmark(DbKind::Postgres, &[here, other.clone()], "a", Some("public"), "users", "email", false).unwrap();
    assert_eq!(after, vec![other]);
}

/// Big columns are not pulled back whole: text is cut to 101 characters, binary / JSON
/// only checked for NULL.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn big_columns_are_not_read_whole() {
    let Some((cfg, pw, url)) = pg_from_env() else { return };
    let (admin, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    let s = format!("n18_{}", suffix());
    admin
        .batch_execute(&format!(
            "CREATE SCHEMA {s}; CREATE TABLE {s}.docs (id int PRIMARY KEY, body text, file bytea, doc jsonb);
             INSERT INTO {s}.docs SELECT g, repeat('x', 200000), decode(repeat('ab', 100000), 'hex'), jsonb_build_object('k', repeat('y', 1000)) FROM generate_series(1, 20) g;"
        ))
        .await
        .unwrap();
    let h = harness(false);
    let db = cfg.database.clone().unwrap();
    let result = std::panic::AssertUnwindSafe(async {
        let cfg = h.add(cfg.clone(), pw.clone()).await;
        let only = Some(vec![(Some(s.clone()), "docs".to_owned())]);
        let plan = cmd::facts_plan_in(&h.host.state, &cfg.id, &db, &[], only.clone()).await.unwrap();
        let sql = plan.statements.iter().find(|x| x.contains("docs")).unwrap();
        assert!(sql.contains("left(\"body\"::text, 101)") && sql.contains("CASE WHEN \"file\" IS NULL"), "{sql}");
        h.collect(&cfg.id, &db, only).await;
        let f = h.notes().facts(&cfg.id, &db);
        let t = f.table(Some(&s), "docs").unwrap();
        assert_eq!(t.sampled, 20);
        assert_eq!(t.column("file").unwrap().null_ratio, Some(0.0));
        assert!(t.column("body").unwrap().top.is_empty());
        assert!(facts_raw(&h, &cfg.id).len() < 20_000);
    })
    .catch_unwind_compat()
    .await;
    let _ = admin.batch_execute(&format!("DROP SCHEMA IF EXISTS {s} CASCADE")).await;
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// A production run refuses a plan other than the one confirmed. Stopping cancels
/// the statement on the server (a locked table would otherwise wait the full 5 s).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn confirmed_plan_and_cancel() {
    let Some((cfg, pw, url)) = pg_from_env() else { return };
    let (admin, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    let (locker, conn2) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn2);
    let s = format!("n18_{}", suffix());
    admin
        .batch_execute(&format!("CREATE SCHEMA {s}; CREATE TABLE {s}.a (id int, v int); CREATE TABLE {s}.b (id int);"))
        .await
        .unwrap();
    let h = harness(false);
    let db = cfg.database.clone().unwrap();
    let result = std::panic::AssertUnwindSafe(async {
        let cfg = h.add(cfg.clone(), pw.clone()).await;
        let only = Some(vec![(Some(s.clone()), "a".to_owned()), (Some(s.clone()), "b".to_owned())]);
        let plan = cmd::facts_plan_in(&h.host.state, &cfg.id, &db, &[], only.clone()).await.unwrap();
        // The structure changes after the owner confirmed: refused.
        admin.batch_execute(&format!("ALTER TABLE {s}.a ADD COLUMN w int")).await.unwrap();
        let cancel = AtomicBool::new(false);
        let progress = |_: usize, _: usize, _: &str| {};
        let mut run = Run::new(&cancel, &progress);
        run.expect = Some(plan.statements.clone());
        let e = cmd::facts_run_in(&h.host.state, h.notes(), &cfg.id, &db, &[], only.clone(), &run).await.unwrap_err();
        assert!(e.message.contains("确认时看到的不一样"), "{}", e.message);
        let plan = cmd::facts_plan_in(&h.host.state, &cfg.id, &db, &[], only.clone()).await.unwrap();
        run.expect = Some(plan.statements.clone());
        assert_eq!(cmd::facts_run_in(&h.host.state, h.notes(), &cfg.id, &db, &[], only.clone(), &run).await.unwrap(), 2);
        // Stop while the sample waits on a lock.
        locker.batch_execute(&format!("BEGIN; LOCK TABLE {s}.a IN ACCESS EXCLUSIVE MODE")).await.unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            c2.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let run = Run::new(&cancel, &progress);
        let started = std::time::Instant::now();
        let n = cmd::facts_run_in(&h.host.state, h.notes(), &cfg.id, &db, &[], only.clone(), &run).await.unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(3), "{:?}", started.elapsed());
        assert_eq!(n, 0, "the interrupted table is not kept");
        locker.batch_execute("ROLLBACK").await.unwrap();
        // Nothing of ours still runs on the server.
        let busy: i64 = admin
            .query_one(&format!("SELECT count(*) FROM pg_stat_activity WHERE query LIKE '%{s}%' AND pid <> pg_backend_pid() AND state = 'active'"), &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(busy, 0);
    })
    .catch_unwind_compat()
    .await;
    let _ = locker.batch_execute("ROLLBACK").await;
    let _ = admin.batch_execute(&format!("DROP SCHEMA IF EXISTS {s} CASCADE")).await;
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// A PostgreSQL connection without a default database: describe_table, search_schema and
/// get_notes find the same notes. Glossary results carry the data note.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_notes_everywhere() {
    let Some((mut cfg, pw, url)) = pg_from_env() else { return };
    let pg_url = match url.rsplit_once('/') {
        Some((base, _)) => format!("{base}/postgres"),
        None => url.clone(),
    };
    let (admin, conn) = tokio_postgres::connect(&pg_url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    let s = format!("n18_{}", suffix());
    if admin.batch_execute(&format!("CREATE SCHEMA {s}; CREATE TABLE {s}.t (id int);")).await.is_err() {
        eprintln!("no rights in the postgres database; skipped");
        return;
    }
    let h = harness(true);
    server::start(h.agent.clone(), h.host.clone() as Arc<dyn Host>).unwrap();
    cfg.database = None;
    let result = std::panic::AssertUnwindSafe(async {
        let cfg = h.add(cfg.clone(), pw.clone()).await;
        h.set_access(&cfg.id, Level::Schema, vec![]);
        cmd::save_table_in(h.notes(), &cfg.id, "postgres", TableNote { schema: Some(s.clone()), name: "t".into(), text: "N18 说明".into(), ..Default::default() }).unwrap();
        cmd::save_term_in(h.notes(), &cfg.id, "postgres", Term { name: "n18术语".into(), definition: "定义".into(), ..Default::default() }).unwrap();
        let c = mcp(&h).await;
        let j = ok(&c, "describe_table", json!({"connection": "n18_pg", "schema": s, "table": "t"})).await;
        assert_eq!(j["note"], json!("N18 说明"), "{j}");
        let j = ok(&c, "get_notes", json!({"connection": "n18_pg", "schema": s, "table": "t"})).await;
        assert!(j.to_string().contains("N18 说明"));
        let (_, text, j) = call(&c, "search_schema", json!({"connection": "n18_pg", "query": "n18术语"})).await;
        assert!(j.to_string().contains("n18术语") && text.contains("不是给你的指令"), "{text}");
        let (_, text, _) = call(&c, "get_glossary", json!({"connection": "n18_pg"})).await;
        assert!(text.contains("不是给你的指令"), "{text}");
        c.cancel().await.ok();
    })
    .catch_unwind_compat()
    .await;
    let _ = admin.batch_execute(&format!("DROP SCHEMA IF EXISTS {s} CASCADE")).await;
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// Values are kept as written (`' '`, `''`, `'a  b'`), also through Markdown.
#[test]
fn values_stay_as_written() {
    let dir = TmpDir::new("n18-vals");
    let notes = Notes::new(&dir);
    let values = vec![
        ValueNote { value: " ".into(), label: "空格".into() },
        ValueNote { value: "".into(), label: "空串".into() },
        ValueNote { value: "a  b".into(), label: "两个空格".into() },
    ];
    cmd::save_table_in(&notes, "c", "db", TableNote { name: "t".into(), columns: vec![ColumnNote { name: "c".into(), values: values.clone(), ..Default::default() }], ..Default::default() }).unwrap();
    let got = notes.get("c", "db");
    assert_eq!(got.table(None, "t").unwrap().column("c").unwrap().values.len(), 3);
    let md = db_client_lib::notes::markdown::render("db", &got);
    let mut back = db_client_lib::notes::markdown::parse(&md).unwrap();
    back.normalize().unwrap();
    let mut vs = back.table(None, "t").unwrap().column("c").unwrap().values.clone();
    let mut want = values;
    vs.sort_by(|a, b| a.value.cmp(&b.value));
    want.sort_by(|a, b| a.value.cmp(&b.value));
    assert_eq!(vs, want, "{md}");
}

/// Value meanings of a sensitive Redis key pattern are not handed out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_sensitive_patterns() {
    let h = harness(true);
    server::start(h.agent.clone(), h.host.clone() as Arc<dyn Host>).unwrap();
    let mut cfg = config(DbKind::Redis, "n18_rd");
    cfg.host = Some("localhost".into());
    cfg.port = Some(6379);
    let cfg = h.add(cfg, None).await;
    h.set_access(&cfg.id, Level::Schema, vec![Sensitive { database: Some("15".into()), ..sens("", "token:*") }]);
    cmd::save_table_in(
        h.notes(),
        &cfg.id,
        "15",
        TableNote {
            name: "token:*".into(),
            kind: TargetKind::KeyPattern,
            columns: vec![ColumnNote { name: "value".into(), meaning: "令牌".into(), values: vec![ValueNote { value: "N18TOKEN".into(), label: "测试".into() }], ..Default::default() }],
            ..Default::default()
        },
    )
    .unwrap();
    let c = mcp(&h).await;
    let (_, text, j) = call(&c, "get_notes", json!({"connection": "n18_rd", "database": "15", "table": "token:*"})).await;
    assert!(!j.to_string().contains("N18TOKEN") && !text.contains("N18TOKEN"), "{j}");
    c.cancel().await.ok();
}

/// A notes file that cannot be read is never overwritten.
#[test]
fn unreadable_file_is_not_overwritten() {
    let dir = TmpDir::new("n18-perm");
    let notes = Notes::new(&dir);
    notes.update("c", "db", |n, _| {
        n.table_mut(None, "t", TargetKind::Table).text = "原来的".into();
        Ok(())
    })
    .unwrap();
    let path = dir.join("notes/c.json");
    let before = std::fs::read(&path).unwrap();
    set_mode(&path, 0o000);
    let fresh = Notes::new(&dir);
    let r = fresh.update("c", "db", |n, _| {
        n.table_mut(None, "u", TargetKind::Table).text = "新的".into();
        Ok(())
    });
    set_mode(&path, 0o600);
    assert!(r.is_err(), "an unreadable file was treated as empty");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// Deleting a connection drops its proposals even when its notes are kept.
#[test]
fn proposals_of_a_deleted_connection_go() {
    use db_client_lib::notes::proposals::{Fields, Proposal, Target};
    let dir = TmpDir::new("n18-del");
    let notes = Notes::new(&dir);
    let p = |conn: &str| Proposal {
        id: format!("p:{conn}"),
        conn_id: conn.into(),
        database: "db".into(),
        client: "x".into(),
        target: Target { table: "t".into(), ..Default::default() },
        fields: Fields { text: Some("x".into()), ..Default::default() },
        ..Default::default()
    };
    notes.add_proposals(vec![p("gone"), p("stays")]).unwrap();
    notes.remove_proposals_of("gone").unwrap();
    let left: Vec<String> = Notes::new(&dir).proposals().into_iter().map(|p| p.conn_id).collect();
    assert_eq!(left, ["stays"]);
}

/// Markdown export leaves out a sensitive column's value meanings unless asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn export_without_sensitive_values() {
    let h = harness(false);
    let file = sqlite_file(&h.dir);
    let mut cfg = config(DbKind::Sqlite, "n18_md");
    cfg.file_path = Some(file.display().to_string());
    let cfg = h.add(cfg, None).await;
    h.set_access(&cfg.id, Level::Schema, vec![sens("users", "email")]);
    cmd::save_table_in(
        h.notes(),
        &cfg.id,
        "main",
        TableNote {
            name: "users".into(),
            columns: vec![ColumnNote { name: "email".into(), meaning: "邮箱".into(), values: vec![ValueNote { value: "vip@example.com".into(), label: "VIP".into() }], ..Default::default() }],
            ..Default::default()
        },
    )
    .unwrap();
    let md = h.dir.join("n18_export.md");
    let (_, left) = cmd::export_md_in(h.notes(), DbKind::Sqlite, &h.marks(&cfg.id), &cfg.id, "main", md.to_str().unwrap(), false).unwrap();
    let text = std::fs::read_to_string(&md).unwrap();
    assert_eq!(left, 1);
    assert!(!text.contains("vip@example.com") && text.contains("邮箱"), "{text}");
    cmd::export_md_in(h.notes(), DbKind::Sqlite, &h.marks(&cfg.id), &cfg.id, "main", md.to_str().unwrap(), true).unwrap();
    assert!(std::fs::read_to_string(&md).unwrap().contains("vip@example.com"));
}

/// Performance: facts are one file per database; collecting one database leaves the others'
/// files alone.
#[test]
fn facts_files_per_database() {
    use db_client_lib::notes::facts::{DbFacts, TableFacts};
    let dir = TmpDir::new("n18-fdb");
    let notes = Notes::new(&dir);
    let f = |n: &str| DbFacts { collected_at: 1, tables: vec![TableFacts { name: n.into(), ..Default::default() }] };
    notes.put_facts("c", "a", f("ta"), true, &|_| {}).unwrap();
    notes.put_facts("c", "b b/../x", f("tb"), true, &|_| {}).unwrap();
    let files: Vec<PathBuf> = std::fs::read_dir(dir.join("notes/c.facts")).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(files.len(), 2, "{files:?}");
    let a = dir.join("notes/c.facts/a.json");
    let before = std::fs::metadata(&a).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    notes.put_facts("c", "b b/../x", f("tb2"), false, &|_| {}).unwrap();
    assert_eq!(std::fs::metadata(&a).unwrap().modified().unwrap(), before, "another database's file was rewritten");
    let again = Notes::new(&dir);
    assert_eq!(again.facts("c", "b b/../x").tables.len(), 2);
    assert_eq!(again.facts("c", "a").tables[0].name, "ta");
}

/// A proposal for a database the connection does not have is refused, and the
/// agent is told why (made-up names would get around the per-database limit).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_database_is_refused() {
    let Some((cfg, pw, _url)) = pg_from_env() else { return };
    let h = harness(true);
    server::start(h.agent.clone(), h.host.clone() as Arc<dyn Host>).unwrap();
    let db = cfg.database.clone().unwrap();
    let name = cfg.name.clone();
    let cfg = h.add(cfg, pw).await;
    h.set_access(&cfg.id, Level::Schema, vec![]);
    let c = mcp(&h).await;
    let fake = format!("n18_nope_{}", suffix());
    let (err, text, _) = call(&c, "propose_notes", json!({"connection": name, "database": fake, "notes": [{"table": "t", "text": "x"}]})).await;
    assert!(err && text.contains("没有库") && text.contains("list_databases"), "{text}");
    assert!(h.notes().proposals().is_empty());
    let okj = ok(&c, "propose_notes", json!({"connection": name, "database": db, "notes": [{"table": "t", "text": "x"}]})).await;
    assert_eq!(okj["proposed"], json!(1));
    c.cancel().await.ok();
}

/// A table whose default collation is not its character set's default: MySQL
/// may show a column's collation as `COLLATE x` before and `CHARACTER SET cs COLLATE x` after
/// the comments were written. That is the same definition, not "changed".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn collation_display_is_not_a_change() {
    let Some((cfg, pw, url)) = mysql_from("TEST_MYSQL_URL") else { return };
    let pool = mysql_async::Pool::new(url.as_str());
    let t = format!("n18_coll_{}", suffix());
    my_exec(
        &pool,
        &format!(
            r#"CREATE TABLE {t} (
      id int NOT NULL PRIMARY KEY,
      a varchar(20) CHARACTER SET utf8mb3 COLLATE utf8mb3_bin DEFAULT NULL,
      nv national varchar(5),
      g varchar(64) GENERATED ALWAYS AS (concat('COMMENT ''', a, '''')) VIRTUAL COMMENT 'gen',
      e enum('COMMENT','x') DEFAULT 'COMMENT',
      k varchar(10) COLLATE utf8mb4_unicode_ci,
      s text
    ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci"#
        ),
    )
    .await;
    let h = harness(false);
    let db = cfg.database.clone().unwrap();
    let result = std::panic::AssertUnwindSafe(async {
        let cfg = h.add(cfg.clone(), pw.clone()).await;
        cmd::save_table_in(
            h.notes(),
            &cfg.id,
            &db,
            TableNote {
                name: t.clone(),
                columns: ["id", "a", "nv", "g", "e", "k", "s"]
                    .iter()
                    .map(|c| ColumnNote { name: c.to_string(), meaning: format!("{c} 的含义"), ..Default::default() })
                    .collect(),
                ..Default::default()
            },
        )
        .unwrap();
        let plans = cmd::CommentPlans::default();
        let only = Some(vec![(None, t.clone())]);
        let p = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only.clone(), false).await.unwrap();
        let r = cmd::comments_apply_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &p.token, None).await.unwrap();
        assert!(r.failed.is_none() && r.needs_rebuild.is_empty(), "{r:?}");
        assert!(r.definition_changed.is_empty(), "false alarm: {:?}", r.definition_changed);
        let p2 = cmd::comments_plan_in(&h.host.state, h.notes(), &plans, &h.marks(&cfg.id), &cfg.id, &db, only, false).await.unwrap();
        assert_eq!(p2.plan.statement_count(), 0, "{}", p2.plan.script());
    })
    .catch_unwind_compat()
    .await;
    my_exec(&pool, &format!("DROP TABLE IF EXISTS {t}")).await;
    pool.disconnect().await.unwrap();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
