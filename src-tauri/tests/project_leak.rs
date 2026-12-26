//! Leak test for project folders (1.11.0). The sample project `nextjs-prisma` has unrelated
//! secrets in its `.env` (`STRIPE_SECRET_KEY=n111_canary_stripe`, `OPENAI_API_KEY="n111_canary_ai"`,
//! `NEXTAUTH_SECRET=n111_canary_nextauth`) next to the database URL with the password
//! `n111_canary_dbpw`. After scanning, creating the connection, connecting, querying, a failed
//! connection, an AI request and agent (MCP) calls:
//!
//! - the unrelated secrets appear nowhere: not in what the window gets, not in any file of the
//!   data directory (connections.json, projects.json, history, AI request log, agent log,
//!   the dev password file), not in errors, diagnoses, AI requests or MCP output;
//! - the database password appears only in the dev password file (the keychain in release).
//!
//! Also: the paste and update paths, `Debug` output of the internal scan
//! structures, canaries in every framework sample (Rails, Django, Prisma, Drizzle, Knex,
//! Supabase), and `nothing_reaches_stderr_or_logs`, which runs these tests in a child
//! process with a tracing subscriber printing every log event, and checks its whole stdout and
//! stderr (the `db-client --mcp` child's included).
//!
//! The connected part needs `TEST_PG_URL` (a superuser; a login role `n111_app` and database
//! `n111_shop` are created on the server the sample's `localhost:5432` points at, and dropped
//! at the end). Without it the scan / create / failed-connection / MCP parts still run.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use db_client_lib::agent::access::Level;
use db_client_lib::agent::{server, Agent, Host};
use db_client_lib::ai::prefs::{AiPrefs, SourceKind, OPENAI_SLOT};
use db_client_lib::ai::prompt::{Task, TaskInput};
use db_client_lib::ai::Ai;
use db_client_lib::commands::ai::{self as aicmd, AskArgs, Env};
use db_client_lib::commands::project::{create_from_scan, parse_connection_string, scan_in, update_from_scan, CreateItem, ProjectScans};
use db_client_lib::commands::query::execute_in;
use db_client_lib::notes::Notes;
use db_client_lib::project::budget::Budget;
use db_client_lib::project::{diagnose, envfile, frameworks, scan};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, Environment};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::projects::Projects;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::store::virtual_relations::VirtualRelations;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::TokioChildProcess;
use rmcp::{ClientHandler, ServiceExt};
use serde_json::{json, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const UNRELATED: [&str; 3] = ["n111_canary_stripe", "n111_canary_ai", "n111_canary_nextauth"];
const DB_PASSWORD: &str = "n111_canary_dbpw";
/// The project's new password, for the update path.
const NEW_DB_PASSWORD: &str = "n111_canary_dbpw_new";
/// Every canary of every sample project starts with this.
const CANARY: &str = "n111_canary";
/// Set in the child process of `nothing_reaches_stderr_or_logs`.
const CHILD: &str = "N111_LEAK_CHILD";

/// What the app keeps in memory from every `.env*` file of `root`: no value may hold an
/// unrelated canary (only allow-listed variables are read at all). `allowed`: canaries that
/// are database passwords.
fn env_values_hold_no_canary(root: &Path, allowed: &[&str]) {
    let mut files = Vec::new();
    all_files(root, &mut files);
    for f in files.iter().filter(|f| f.file_name().is_some_and(|n| n.to_string_lossy().starts_with(".env"))) {
        let text = std::fs::read_to_string(f).unwrap_or_default();
        for v in envfile::parse(&text, &Default::default()).vars {
            let mut value = v.value.to_string();
            for a in allowed {
                value = value.replace(a, "");
            }
            assert!(!value.contains(CANARY), "{} kept {} with a canary in it", f.display(), v.name);
        }
    }
}

/// In the child process: every tracing event of the app and its libraries goes to stderr, so
/// the parent sees logs too. Prints one known line to prove the capture works.
/// Returns false outside the child: the leak tests run only there (both at once would share
/// the server's role and database), started by `nothing_reaches_stderr_or_logs`.
fn capture_logs() -> bool {
    use std::sync::OnceLock;
    static ONCE: OnceLock<()> = OnceLock::new();
    if std::env::var_os(CHILD).is_none() {
        return false;
    }
    ONCE.get_or_init(|| {
        let _ = tracing::subscriber::set_global_default(StderrLogs);
        tracing::error!("n111 log capture works");
    });
    true
}

struct StderrLogs;

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

impl tracing::Subscriber for StderrLogs {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let mut f = Fields(String::new());
        span.record(&mut f);
        eprintln!("[span {}]{}", span.metadata().name(), f.0);
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        let mut f = Fields(String::new());
        values.record(&mut f);
        eprintln!("[record]{}", f.0);
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut f = Fields(String::new());
        event.record(&mut f);
        eprintln!("[{} {}]{}", event.metadata().level(), event.metadata().target(), f.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

struct TestHost {
    state: AppState,
}

impl Host for TestHost {
    fn state(&self) -> &AppState {
        &self.state
    }
    fn relations(&self) -> Option<Arc<VirtualRelations>> {
        None
    }
    fn emit(&self, _event: &str, _payload: Json) {}
    fn present_approval(&self, _title: &str, _body: &str) {}
}

#[derive(Clone, Default)]
struct Client;

impl ClientHandler for Client {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(ClientCapabilities::default(), Implementation::new("leak-test", "1.0"))
    }
}

/// Everything that left the app during the test (window payloads, errors, MCP, AI requests).
#[derive(Default)]
struct Seen(Mutex<Vec<(String, String)>>);

impl Seen {
    fn add(&self, what: &str, text: impl Into<String>) {
        self.0.lock().unwrap().push((what.to_owned(), text.into()));
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let t = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &t);
        } else {
            std::fs::copy(e.path(), &t).unwrap();
        }
    }
}

fn all_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            all_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

async fn call(c: &RunningService<RoleClient, Client>, tool: &str, args: Json) -> String {
    let Json::Object(m) = args else { panic!("args") };
    let r = c.peer().call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(m)).await.unwrap();
    let text: String = r.content.iter().filter_map(|b| b.as_text().map(|t| t.text.clone())).collect::<Vec<_>>().join("\n");
    format!("{text} || {}", r.structured_content.unwrap_or(Json::Null))
}

/// A fake OpenAI-compatible server answering every request with one SQL answer.
async fn fake_ai() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = s.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(h) = text.find("\r\n\r\n") {
                    let len = text[..h]
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                        .unwrap_or(0);
                    if buf.len() >= h + 4 + len {
                        break;
                    }
                }
            }
            seen2.lock().unwrap().push(String::from_utf8_lossy(&buf).to_string());
            let reply = json!({"explanation": "n111", "assumptions": [], "sql": "SELECT 1"}).to_string();
            let body = json!({"model": "n111-fake", "choices": [{"message": {"role": "assistant", "content": reply}}], "usage": {"prompt_tokens": 1, "completion_tokens": 1}}).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = s.write_all(resp.as_bytes()).await;
            let _ = s.shutdown().await;
        }
    });
    (url, seen)
}

async fn pg_admin() -> Option<tokio_postgres::Client> {
    let url = std::env::var("TEST_PG_URL").ok().filter(|u| !u.is_empty())?;
    let (client, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.expect("TEST_PG_URL");
    tokio::spawn(conn);
    Some(client)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn project_secrets_go_nowhere() {
    if !capture_logs() {
        return;
    }
    // A short data directory (the agent socket path must stay under 104 bytes).
    let dir = PathBuf::from("/tmp").join(format!("n111-leak-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
    std::fs::create_dir_all(&dir).unwrap();
    db_client_lib::platform::make_dir_private(&dir).unwrap();
    let project = std::env::temp_dir().join(format!("n111-leak-project-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&project);
    copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/projects/nextjs-prisma"), &project);

    let admin = pg_admin().await;
    if let Some(a) = &admin {
        a.batch_execute("DROP DATABASE IF EXISTS n111_shop").await.unwrap();
        a.batch_execute("DROP ROLE IF EXISTS n111_app").await.unwrap();
        a.batch_execute(&format!("CREATE ROLE n111_app LOGIN PASSWORD '{DB_PASSWORD}'")).await.unwrap();
        a.batch_execute("CREATE DATABASE n111_shop OWNER n111_app").await.unwrap();
    }

    let store = ConfigStore::load(&dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
    let settings = Settings::load(&dir);
    let mut s = settings.get();
    s.agent.enabled = true;
    settings.set(s).unwrap();
    let history = History::open(&dir, settings.clone()).unwrap();
    let favorites = Favorites::load(&dir);
    let host = Arc::new(TestHost { state: AppState::new(store, secrets, ssh, history, favorites, settings) });
    let state = &host.state;
    let seen = Seen::default();

    // Scan: what the window gets.
    let scans = ProjectScans::default();
    let projects = Projects::load(&dir);
    let view = scan_in(state, &scans, &projects, "n111-scan".into(), project.display().to_string()).await.unwrap();
    seen.add("scan payload", serde_json::to_string(&view).unwrap());
    let dev = view.found.iter().find(|f| f.source_key == ".env:DATABASE_URL").expect("dev database found");
    assert!(dev.has_password);
    env_values_hold_no_canary(&project, &[DB_PASSWORD]);
    // The internal structures' Debug output (what a debug print would show).
    let raw = scan::scan(&project, &std::sync::atomic::AtomicBool::new(false)).unwrap();
    seen.add("Debug of found", format!("{:?}", raw.found));
    let env_text = std::fs::read_to_string(project.join(".env")).unwrap();
    seen.add("Debug of the .env", format!("{:?}", envfile::parse(&env_text, &Default::default())));
    let prisma = project.join("prisma/schema.prisma");
    seen.add("Debug of prisma hits", format!("{:?}", frameworks::prisma(&prisma, &std::fs::read_to_string(&prisma).unwrap(), &Budget::standalone())));

    // Create: the password goes from the scan straight into the password store.
    let created = create_from_scan(
        state,
        &scans,
        &projects,
        "n111-scan",
        &[CreateItem { id: dev.id.clone(), name: "nextjs-prisma · Development · PostgreSQL".into(), environment: Environment::Dev }],
    )
    .await
    .unwrap();
    seen.add("created", serde_json::to_string(&created).unwrap());
    let conn = created[0].clone();
    assert!(conn.save_password);
    assert_eq!(state.secrets.get_password(&conn.id).unwrap().as_deref(), Some(DB_PASSWORD));
    // A rescan: the connection is "already added", nothing changed.
    let again = scan_in(state, &scans, &projects, "n111-scan2".into(), project.display().to_string()).await.unwrap();
    seen.add("rescan payload", serde_json::to_string(&again).unwrap());
    let d2 = again.found.iter().find(|f| f.source_key == ".env:DATABASE_URL").unwrap();
    assert!(d2.existing.is_some() && d2.change.is_none(), "{d2:?}");
    scans.forget("n111-scan");
    scans.forget("n111-scan2");

    // Agents (MCP).
    let agent = Arc::new(Agent::open(&dir.join("agent")).unwrap());
    let mut a = agent.access.get(&conn.id);
    a.level = Level::Read;
    agent.access.set(&conn.id, a).unwrap();
    server::start(agent.clone(), host.clone() as Arc<dyn Host>).unwrap();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_db-client"));
    cmd.arg("--mcp").env("DB_CLIENT_DATA_DIR", &dir);
    let mcp = Client.serve(TokioChildProcess::new(cmd).unwrap()).await.expect("MCP session");
    seen.add("mcp list_connections", call(&mcp, "list_connections", json!({})).await);

    if admin.is_some() {
        // Connect and query (history).
        let sid = state.open_session(&conn.id, None).await.unwrap();
        let out = execute_in(state, &sid, "SELECT current_user".into(), None, false, None).await.unwrap();
        seen.add("query", serde_json::to_string(&out).unwrap());
        state.close_session(&sid).await.unwrap();
        assert!(serde_json::to_string(&out).unwrap().contains("n111_app"), "the query ran as the project's user");
        let mcp_rows = call(&mcp, "run_query", json!({"connection": conn.name, "query": "SELECT current_user, current_database()"})).await;
        assert!(mcp_rows.contains("n111_shop"), "{mcp_rows}");
        seen.add("mcp run_query", mcp_rows);

        // AI request (fake model).
        let ai = Ai::open(&dir).unwrap();
        let (url, requests) = fake_ai().await;
        ai.prefs
            .set(AiPrefs { source: SourceKind::OpenAi, openai_base_url: url, openai_model: "n111-fake".into(), ..AiPrefs::default() })
            .unwrap();
        state.secrets.set_password(OPENAI_SLOT, "n111-fake-ai-key").unwrap();
        let notes = Notes::new(&dir);
        let vrels = VirtualRelations::load(&dir);
        let env = Env { state, ai: &ai, notes: &notes, vrels: &vrels, marks: vec![] };
        let args = AskArgs {
            conn_id: conn.id.clone(),
            database: Some("n111_shop".into()),
            task: Task::Generate,
            input: TaskInput { question: "how many users".into(), ..Default::default() },
            overview_samples: false,
        };
        let built = aicmd::build_in(&env, &args).await.unwrap();
        let (result, _) = aicmd::send_in(&ai, &state.secrets, &built, args.task, &|_| {}).await.unwrap();
        seen.add("ai result", serde_json::to_string(&result).unwrap());
        assert!(!requests.lock().unwrap().is_empty(), "the AI request reached the fake model");
        for r in requests.lock().unwrap().iter() {
            seen.add("ai request", r.clone());
        }
        // The project's password changes on the server: the connection fails.
        admin.as_ref().unwrap().batch_execute("ALTER ROLE n111_app PASSWORD 'n111_changed_pw'").await.unwrap();
    }

    // A failed connection: the error, its plain-language diagnosis, the agent's error text.
    state.disconnect(&conn.id).await;
    let err = match state.meta(&conn.id, None).await {
        Ok(_) => panic!("connection should fail"),
        Err(e) => e,
    };
    seen.add("error", serde_json::to_string(&err).unwrap());
    let pw = state.password_for(&conn).await.unwrap();
    let d = diagnose::diagnose(&conn, &err, &[pw.as_deref().unwrap_or("")]);
    if admin.is_some() {
        assert_eq!(serde_json::to_value(d.as_ref().map(|d| d.category)).unwrap(), json!("auth"), "{d:?}");
    }
    seen.add("diagnosis", serde_json::to_string(&d).unwrap());
    seen.add("mcp failing run_query", call(&mcp, "run_query", json!({"connection": conn.name, "query": "SELECT 1"})).await);
    let _ = mcp.cancel().await;
    agent.server.stop();

    if let Some(a) = &admin {
        let _ = a.batch_execute("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = 'n111_shop'").await;
        a.batch_execute("DROP DATABASE IF EXISTS n111_shop").await.unwrap();
        a.batch_execute("DROP ROLE IF EXISTS n111_app").await.unwrap();
    }

    // The project's password changes in its .env: the rescan offers an update, which puts the
    // new password in the store (the update path).
    let env_path = project.join(".env");
    let text = std::fs::read_to_string(&env_path).unwrap().replace(DB_PASSWORD, NEW_DB_PASSWORD);
    std::fs::write(&env_path, text).unwrap();
    let third = scan_in(state, &scans, &projects, "n111-scan3".into(), project.display().to_string()).await.unwrap();
    seen.add("update scan payload", serde_json::to_string(&third).unwrap());
    let d3 = third.found.iter().find(|f| f.source_key == ".env:DATABASE_URL").unwrap();
    let change = d3.change.as_ref().expect("the password change is offered");
    assert!(change.password_changed);
    let updated = update_from_scan(state, &scans, &projects, "n111-scan3", std::slice::from_ref(&d3.id), std::slice::from_ref(&change.conn_id), &[]).await.unwrap();
    seen.add("updated", serde_json::to_string(&updated).unwrap());
    seen.add("Debug of updated", format!("{updated:?}"));
    assert_eq!(state.secrets.get_password(&conn.id).unwrap().as_deref(), Some(NEW_DB_PASSWORD));
    scans.forget("n111-scan3");

    // A pasted connection string (the paste path). The password comes back for the
    // dialog's password field by design (docs/providers.md); nowhere else.
    let pasted = parse_connection_string(format!("postgresql://n111_app:{DB_PASSWORD}@db.n111.example:5432/n111_shop?application_name=n111&sslmode=require"));
    assert_eq!(pasted.password.as_deref(), Some(DB_PASSWORD));
    let mut v = serde_json::to_value(&pasted).unwrap();
    v.as_object_mut().unwrap().remove("password");
    seen.add("paste result without its password field", v.to_string());
    let failed = parse_connection_string(format!("postgresql://n111_app:{DB_PASSWORD}#x@db.n111.example/n111_shop"));
    seen.add("failed paste", serde_json::to_string(&failed).unwrap());

    // What left the app.
    for (what, text) in seen.0.lock().unwrap().iter() {
        for c in UNRELATED.iter().chain([&DB_PASSWORD, &NEW_DB_PASSWORD]) {
            assert!(!text.contains(c), "{c} leaked into {what}: {text}");
        }
    }
    // Files of the data directory.
    let mut files = Vec::new();
    all_files(&dir, &mut files);
    assert!(files.iter().any(|f| f.ends_with("connections.json")) && files.iter().any(|f| f.ends_with("projects.json")));
    for f in &files {
        let bytes = std::fs::read(f).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        for c in UNRELATED {
            assert!(!text.contains(c), "{c} in {}", f.display());
        }
        if f.ends_with("passwords.json") {
            assert!(text.contains(NEW_DB_PASSWORD), "the database password is in the dev password store");
        } else {
            assert!(!text.contains(DB_PASSWORD), "database password in {}", f.display());
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&project);
}

/// Canaries in every framework sample (unrelated secrets next to the database settings, in the
/// config files themselves and in `.env`): not in what the window gets, not in the internal
/// structures' `Debug` output, not in the saved profiles.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn framework_canaries_go_nowhere() {
    if !capture_logs() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("n111-leak-fw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = ConfigStore::load(&dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
    let settings = Settings::load(&dir);
    let history = History::open(&dir, settings.clone()).unwrap();
    let favorites = Favorites::load(&dir);
    let state = AppState::new(store, secrets, ssh, history, favorites, settings);
    let projects = Projects::load(&dir);
    let scans = ProjectScans::default();
    let samples = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/projects");
    let b = Budget::standalone();
    for (name, configs) in [
        ("rails-app", &["config/database.yml"][..]),
        ("django-app", &["mysite/settings.py"][..]),
        ("nextjs-prisma", &["prisma/schema.prisma"][..]),
        ("drizzle-neon", &["drizzle.config.ts"][..]),
        ("knex-app", &["knexfile.js"][..]),
        ("supabase-local", &["supabase/config.toml"][..]),
    ] {
        let root = samples.join(name);
        // The sample really has its canaries.
        let mut files = Vec::new();
        all_files(&root, &mut files);
        assert!(files.iter().any(|f| std::fs::read_to_string(f).unwrap_or_default().contains(CANARY)), "{name} has no canary");
        env_values_hold_no_canary(&root, &[DB_PASSWORD]);
        let id = format!("n111-fw-{name}");
        let view = scan_in(&state, &scans, &projects, id.clone(), root.display().to_string()).await.unwrap();
        let payload = serde_json::to_string(&view).unwrap();
        let raw = scan::scan(&root, &std::sync::atomic::AtomicBool::new(false)).unwrap();
        let mut debug = format!("{:?}", raw.found);
        for c in configs {
            let file = root.join(c);
            let text = std::fs::read_to_string(&file).unwrap();
            let hits = match *c {
                "config/database.yml" => frameworks::rails(&file, &text, &root, &b),
                "mysite/settings.py" => frameworks::django(&file, &text, &root, &b),
                "prisma/schema.prisma" => frameworks::prisma(&file, &text, &b),
                "drizzle.config.ts" => frameworks::drizzle(&file, &text, &b),
                "knexfile.js" => frameworks::knex(&file, &text, &b),
                _ => frameworks::supabase_toml(&file, &text, &b),
            };
            assert!(!hits.is_empty(), "{name}: {c} read nothing");
            debug.push_str(&format!("{hits:?}"));
        }
        let ready: Vec<CreateItem> = view
            .found
            .iter()
            .filter(|f| f.status == scan::Status::Ready && f.existing.is_none())
            .map(|f| CreateItem { id: f.id.clone(), name: format!("n111 {name} {}", f.source_key), environment: f.environment })
            .collect();
        let created = create_from_scan(&state, &scans, &projects, &id, &ready).await.unwrap();
        let created = serde_json::to_string(&created).unwrap();
        scans.forget(&id);
        for (what, text) in [("payload", &payload), ("Debug", &debug), ("created", &created)] {
            assert!(!text.contains(CANARY), "{name}: a canary in the {what}: {text}");
        }
    }
    let mut files = Vec::new();
    all_files(&dir, &mut files);
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap_or_default();
        if !f.ends_with("passwords.json") {
            assert!(!text.contains(CANARY), "a canary in {}", f.display());
        } else {
            // Only the nextjs sample's database password is (by name) a canary.
            assert!(!text.replace(DB_PASSWORD, "").contains(CANARY), "an unrelated canary in {}", f.display());
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs the leak tests above in a child process whose tracing events all go to stderr,
/// and checks everything it printed — including the `db-client --mcp` child's stderr, which it
/// inherits — for every canary.
#[test]
fn nothing_reaches_stderr_or_logs() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture", "--test-threads=1", "project_secrets_go_nowhere", "framework_canaries_go_nowhere"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let all = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "the leak tests failed in the child process:\n{}", all.lines().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"));
    assert!(all.contains("test project_secrets_go_nowhere ... ok") && all.contains("test framework_canaries_go_nowhere ... ok"), "both ran");
    // Release builds compile every log call out (`release_max_level_off` in Cargo.toml): there is
    // nothing to capture, and nothing can leak through logs. The canaries are checked all the same.
    if cfg!(debug_assertions) {
        assert!(all.contains("n111 log capture works"), "log events reach the captured stderr");
    }
    for c in UNRELATED.iter().chain([&DB_PASSWORD, &NEW_DB_PASSWORD, &CANARY]) {
        assert!(!all.contains(c), "{c} was printed or logged");
    }
}
