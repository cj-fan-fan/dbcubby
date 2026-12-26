//! Users and privileges page (1.5.0). Each open page has a connection of its own (like the
//! server status page), kept in [`UserPages`] until the tab closes. PostgreSQL grants on
//! another database run on a short-lived connection to that database. Every statement that
//! reaches the server is written to the query history (passwords masked by `redact`). The
//! `*_in` functions are what the integration tests call.

use std::collections::HashMap;
use std::time::Instant;

use serde::Serialize;
use tauri::State;
use tokio::sync::Mutex;

use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::state::{AppState, SavedPair};
use crate::store::config::{ConnectionConfig, RedisMode};
use crate::store::history::{now_ms, NewEntry};
use crate::users::{
    self, ApplyOutcome, Body, Change, Ctx, DropCheck, Effective, ObjectCatalog, PlanView,
    PrincipalKey, StepResult, StepStatus, UserList,
};

/// `cfg`: the settings the page was opened with. Everything it does goes by them: what is on the
/// page is from there, so it stops once the connection leads elsewhere.
#[derive(Clone)]
struct Page {
    cfg: ConnectionConfig,
    conn: AnyConnection,
    /// PostgreSQL: the database the connection is on.
    database: Option<String>,
    ctx: Ctx,
}

/// Open users pages, by id.
#[derive(Default)]
pub struct UserPages(Mutex<HashMap<String, Page>>);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsersOpened {
    pub id: String,
    pub kind: DbKind,
    pub database: Option<String>,
    pub server_version: Option<String>,
    /// Another value: the connection leads elsewhere than for the page before.
    pub connection: String,
}

pub async fn open_in(state: &AppState, pages: &UserPages, conn_id: &str) -> DbResult<UsersOpened> {
    open_with(state, pages, &state.saved(conn_id).await?).await
}

/// [`open_in`] with settings read before, for what else goes by them.
pub async fn open_with(state: &AppState, pages: &UserPages, saved: &SavedPair) -> DbResult<UsersOpened> {
    let cfg = saved.0.clone();
    if cfg.kind == DbKind::Sqlite {
        return Err(users::no_users());
    }
    let conn = state.open_saved(saved, None).await?;
    plain(&conn, cfg.kind).await?;
    let server_version = conn.base().server_version().await.ok();
    let database = cfg
        .database
        .clone()
        .filter(|d| !d.trim().is_empty())
        .or_else(|| (cfg.kind == DbKind::Postgres).then(|| "postgres".into()));
    let sentinel = cfg
        .redis_topology()
        .is_some_and(|t| t.mode == RedisMode::Sentinel);
    let id = uuid::Uuid::new_v4().to_string();
    let opened = UsersOpened {
        id: id.clone(),
        kind: cfg.kind,
        database: database.clone(),
        server_version,
        connection: cfg.connection_key(),
    };
    pages.0.lock().await.insert(id, Page { cfg, conn, database, ctx: Ctx { sentinel } });
    Ok(opened)
}

/// The one reading of the settings an operation of the page goes by: an error when they lead
/// elsewhere than the page. Name, colour and environment may have changed.
async fn here(state: &AppState, e: &Page) -> DbResult<SavedPair> {
    state.saved_like(&e.cfg).await.map_err(moved)
}

fn moved(e: DbError) -> DbError {
    if crate::backup::before::is_changed(&e) {
        return DbError::config(trs!(COMMANDS_USERS_CONNECTION_CHANGED)).with_code("CONNECTION_CHANGED");
    }
    e
}

/// Whether the page is of another place than the connection leads to now.
pub async fn moved_in(state: &AppState, pages: &UserPages, id: &str) -> bool {
    match entry(pages, id).await {
        Ok(e) => state.still(&e.cfg).await.is_err(),
        Err(_) => false,
    }
}

async fn entry(pages: &UserPages, id: &str) -> DbResult<Page> {
    pages
        .0
        .lock()
        .await
        .get(id)
        .cloned()
        .ok_or_else(|| DbError::config(trs!(COMMANDS_USERS_PAGE_CLOSED)).with_code("USERS_CLOSED"))
}

/// Passwords and names with a backslash arrive as they are, whatever the server's `sql_mode`.
async fn plain(conn: &AnyConnection, kind: DbKind) -> DbResult<()> {
    match conn.relational() {
        Ok(rel) => crate::plain_strings::mysql(&**rel, kind).await,
        Err(_) => Ok(()),
    }
}

/// After a connection-level error: a new connection, once.
async fn reopen(state: &AppState, pages: &UserPages, id: &str) -> DbResult<Page> {
    let e = entry(pages, id).await?;
    let conn = state.open_saved(&here(state, &e).await?, None).await.map_err(moved)?;
    plain(&conn, e.cfg.kind).await?;
    let old = {
        let mut map = pages.0.lock().await;
        map.get_mut(id)
            .map(|p| std::mem::replace(&mut p.conn, conn.clone()))
    };
    if let Some(old) = old {
        let _ = old.base().close().await;
    }
    entry(pages, id).await
}

/// Runs `f`; a connection error reopens the page's connection and tries once more.
macro_rules! retry {
    ($state:expr, $pages:expr, $id:expr, |$e:ident| $body:expr) => {{
        let $e = entry($pages, $id).await?;
        match $body {
            Err(err) if err.kind == ErrorKind::Connection => {
                let $e = reopen($state, $pages, $id).await?;
                $body
            }
            r => r,
        }
    }};
}

pub async fn list_in(state: &AppState, pages: &UserPages, id: &str) -> DbResult<UserList> {
    retry!(state, pages, id, |e| users::list(&e.conn, e.cfg.kind, &e.ctx)
        .await)
}

/// Objects and ACLs of `database` (PostgreSQL: on a connection to it when it is not the
/// page's; MySQL: tables and routines of it, `None` = only global and database rows).
pub async fn catalog_in(
    state: &AppState,
    pages: &UserPages,
    id: &str,
    database: Option<&str>,
) -> DbResult<ObjectCatalog> {
    let started = Instant::now();
    let e = entry(pages, id).await?;
    let database = database.filter(|d| !d.is_empty());
    let mut cat = match e.cfg.kind {
        DbKind::Postgres => {
            let db = database.or(e.database.as_deref()).unwrap_or("postgres");
            if Some(db) != e.database.as_deref() {
                let other = state
                    .open_saved(&here(state, &e).await?, Some(db))
                    .await
                    .map_err(|err| connect_hint(moved(err), db))?;
                let r = users::pg::catalog(other.relational()?.as_ref(), db).await;
                let _ = other.base().close().await;
                r?
            } else {
                users::pg::catalog(e.conn.relational()?.as_ref(), db).await?
            }
        }
        DbKind::Mysql => {
            let rel = e.conn.relational()?;
            let dbs = rel.list_databases().await.unwrap_or_default();
            users::mysql::catalog(rel.as_ref(), database, &dbs).await?
        }
        DbKind::Mongodb => {
            let list = users::list(&e.conn, e.cfg.kind, &e.ctx).await?;
            users::mongo::catalog(&list)
        }
        DbKind::Redis => ObjectCatalog::default(),
        DbKind::Sqlite => return Err(users::no_users()),
    };
    cat.took_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(cat)
}

fn connect_hint(e: DbError, db: &str) -> DbError {
    if users::denied(&e) || e.message.contains("CONNECT") {
        e.with_hint(tr!(COMMANDS_CURRENT_ACCOUNT_LACKS_CONNECT_DATABASE, db))
    } else {
        e
    }
}

/// Column names of a table (column privileges).
pub async fn columns_in(
    state: &AppState,
    pages: &UserPages,
    id: &str,
    database: &str,
    schema: Option<&str>,
    table: &str,
) -> DbResult<Vec<String>> {
    let e = entry(pages, id).await?;
    match e.cfg.kind {
        DbKind::Postgres => {
            if Some(database) != e.database.as_deref() {
                let other = state.open_saved(&here(state, &e).await?, Some(database)).await.map_err(moved)?;
                let r = users::pg::table_columns(
                    other.relational()?.as_ref(),
                    schema.unwrap_or("public"),
                    table,
                )
                .await;
                let _ = other.base().close().await;
                r
            } else {
                users::pg::table_columns(
                    e.conn.relational()?.as_ref(),
                    schema.unwrap_or("public"),
                    table,
                )
                .await
            }
        }
        DbKind::Mysql => {
            users::mysql::table_columns(e.conn.relational()?.as_ref(), database, table).await
        }
        _ => Ok(Vec::new()),
    }
}

/// What `principal` can actually do (PostgreSQL: on the objects of `database`).
pub async fn effective_in(
    state: &AppState,
    pages: &UserPages,
    id: &str,
    principal: &str,
    database: Option<&str>,
) -> DbResult<Effective> {
    let started = Instant::now();
    let e = entry(pages, id).await?;
    let mut eff = match e.cfg.kind {
        DbKind::Postgres => {
            let list = users::pg::list(e.conn.relational()?.as_ref()).await?;
            let cat = catalog_in(state, pages, id, database).await?;
            let mut eff = users::pg::effective(&list, &cat, principal);
            eff.notices.extend(cat.notices);
            eff
        }
        DbKind::Mysql => {
            let rel = e.conn.relational()?;
            let list = users::mysql::list(rel.as_ref()).await?;
            users::mysql::effective(rel.as_ref(), &list, principal).await?
        }
        DbKind::Mongodb => {
            let list = users::mongo::list(&e.conn).await?;
            users::mongo::effective(&e.conn, &list, principal).await?
        }
        DbKind::Redis => users::redis::effective(&e.conn, &e.ctx, principal).await?,
        DbKind::Sqlite => return Err(users::no_users()),
    };
    eff.took_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(eff)
}

/// The real plan (passwords inside) for the changes.
async fn make_plan(e: &Page, changes: &[Change]) -> DbResult<users::Plan> {
    let secrets = users::passwords(changes);
    Ok(match e.cfg.kind {
        DbKind::Postgres => {
            let rel = e.conn.relational()?;
            let main = e.database.clone().unwrap_or_else(|| "postgres".into());
            let ctx = users::pg::plan_ctx(rel.as_ref(), &main, changes).await?;
            users::pg::plan(changes, &ctx, &secrets)
        }
        DbKind::Mysql => {
            let rel = e.conn.relational()?;
            let current = users::mysql::current_account(rel.as_ref()).await;
            users::mysql::plan(changes, &secrets, current.as_deref())
        }
        DbKind::Mongodb => users::mongo::plan(changes, &secrets),
        DbKind::Redis => {
            let existing = users::redis::existing_users(&e.conn, &e.ctx)
                .await
                .unwrap_or_default();
            let (target, nodes) = users::redis::targets(&e.conn, &e.ctx).await?;
            let mut c = nodes.first().map(|n| n.1.clone());
            let current = match &mut c {
                Some(c) => users::redis::run::<String>(c, &["ACL".into(), "WHOAMI".into()])
                    .await
                    .ok(),
                None => None,
            };
            users::redis::plan(changes, &existing, &target, current.as_deref())
        }
        DbKind::Sqlite => return Err(users::no_users()),
    })
}

pub async fn plan_in(pages: &UserPages, id: &str, changes: &[Change]) -> DbResult<PlanView> {
    let e = entry(pages, id).await?;
    let secrets = users::passwords(changes);
    make_plan(&e, changes)
        .await
        .map(|p| p.view())
        .map_err(|err| users::scrub_error(err, &secrets))
}

/// Hints for errors the user can do something about.
fn hint(e: DbError) -> DbError {
    let m = e.message.to_ascii_lowercase();
    if m.contains("cannot be dropped because some objects depend on it") {
        e.with_hint(trs!(COMMANDS_ROLE_STILL_OWNS_OBJECTS_HAS))
    } else if m.contains("operation drop user failed") && m.contains("definer")
        || m.contains("as a definer")
    {
        e.with_hint(trs!(COMMANDS_DEFINER_VIEWS_PROCEDURES_TRIGGERS_EVENTS))
    } else if e.hint.is_none() {
        super::design::apply_hint(e)
    } else {
        e
    }
}

/// Plans again (with the passwords) and runs the statements.
pub async fn apply_in(
    state: &AppState,
    pages: &UserPages,
    id: &str,
    changes: &[Change],
) -> DbResult<ApplyOutcome> {
    let started = Instant::now();
    let e = entry(pages, id).await?;
    // Read once: the statements of other databases go by this too, also when the connection is
    // changed while they run (half of them on neither server helps nobody).
    let saved = here(state, &e).await?;
    let secrets = users::passwords(changes);
    let plan = make_plan(&e, changes)
        .await
        .map_err(|err| users::scrub_error(err, &secrets))?;
    if !plan.errors.is_empty() {
        return Err(DbError::config(plan.errors.join("\n")).with_hint(trs!(COMMANDS_FIX_THEN_RUN)));
    }
    let record = |text: &str, database: Option<String>, ms: f64, err: Option<&DbError>| {
        // A statement that set a password (shown with `***` in its place) isn't kept at all.
        let statement = if text.contains(crate::store::redact::MASK) { crate::store::secret::NOT_KEPT.to_owned() } else { text.to_owned() };
        state.history.record(NewEntry {
            conn_id: e.cfg.id.clone(),
            conn_name: e.cfg.name.clone(),
            kind: e.cfg.kind,
            database,
            statement,
            executed_at: now_ms(),
            elapsed_ms: ms,
            rows: None,
            has_more: false,
            affected: None,
            error: err.map(|x| x.message.clone()),
        });
    };
    let clean = |err: DbError| hint(users::scrub_error(err, &secrets));
    let mut steps: Vec<StepResult> = plan
        .stmts
        .iter()
        .map(|s| StepResult {
            text: s.text.clone(),
            status: StepStatus::NotRun,
            database: s.database.clone(),
            node: None,
            error: None,
            elapsed_ms: 0.0,
        })
        .collect();
    let mut ok = true;
    let mut acl_file = None;
    match e.cfg.kind {
        DbKind::Postgres => {
            // Consecutive statements of one database: one transaction.
            let main = e.database.clone().unwrap_or_else(|| "postgres".into());
            let mut i = 0;
            while i < plan.stmts.len() && ok {
                let db = plan.stmts[i].database.clone();
                let mut j = i;
                while j < plan.stmts.len() && plan.stmts[j].database == db {
                    j += 1;
                }
                let target_db = db.clone().unwrap_or_else(|| main.clone());
                let other;
                let conn = if db.is_some() && db.as_deref() != Some(main.as_str()) {
                    match state.open_pair(&saved, Some(&target_db)).await {
                        Ok((c, _)) => {
                            other = Some(c);
                            other.as_ref().unwrap().clone()
                        }
                        Err(err) => {
                            steps[i].status = StepStatus::Failed;
                            steps[i].error = Some(clean(connect_hint(err, &target_db)));
                            ok = false;
                            break;
                        }
                    }
                } else {
                    other = None;
                    e.conn.clone()
                };
                let rel = conn.relational()?.clone();
                super::design::limit_lock_wait(rel.as_ref(), DbKind::Postgres).await;
                let _ = rel.execute("BEGIN", 0).await;
                super::design::local_lock_wait(rel.as_ref(), DbKind::Postgres).await;
                let mut failed = false;
                for k in i..j {
                    let Body::Sql(sql) = &plan.stmts[k].body else {
                        continue;
                    };
                    let t = Instant::now();
                    let r = rel.execute(sql, 0).await.map(|_| ());
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    steps[k].elapsed_ms = ms;
                    let r = r.map_err(clean);
                    record(
                        &plan.stmts[k].text,
                        Some(target_db.clone()),
                        ms,
                        r.as_ref().err(),
                    );
                    match r {
                        Ok(()) => steps[k].status = StepStatus::Done,
                        Err(err) => {
                            steps[k].status = StepStatus::Failed;
                            steps[k].error = Some(err);
                            failed = true;
                            break;
                        }
                    }
                }
                if failed {
                    let _ = rel.execute("ROLLBACK", 0).await;
                    for s in steps.iter_mut().take(j).skip(i) {
                        if s.status == StepStatus::Done {
                            s.status = StepStatus::RolledBack;
                        }
                    }
                    ok = false;
                } else if let Err(err) = rel.execute("COMMIT", 0).await {
                    for s in steps.iter_mut().take(j).skip(i) {
                        s.status = StepStatus::RolledBack;
                    }
                    steps[j - 1].status = StepStatus::Failed;
                    steps[j - 1].error = Some(clean(err));
                    ok = false;
                }
                if let Some(o) = other {
                    let _ = o.base().close().await;
                }
                i = j;
            }
        }
        DbKind::Mysql => {
            let rel = e.conn.relational()?.clone();
            for (k, s) in plan.stmts.iter().enumerate() {
                let Body::Sql(sql) = &s.body else { continue };
                let t = Instant::now();
                let r = rel.execute(sql, 0).await.map(|_| ()).map_err(clean);
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                steps[k].elapsed_ms = ms;
                record(&s.text, None, ms, r.as_ref().err());
                match r {
                    Ok(()) => steps[k].status = StepStatus::Done,
                    Err(err) => {
                        steps[k].status = StepStatus::Failed;
                        steps[k].error = Some(err);
                        ok = false;
                        break;
                    }
                }
            }
        }
        DbKind::Mongodb => {
            for (k, s) in plan.stmts.iter().enumerate() {
                let Body::Mongo { db, cmd } = &s.body else {
                    continue;
                };
                let t = Instant::now();
                let r = users::mongo::exec(&e.conn, db, cmd.clone())
                    .await
                    .map_err(clean);
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                steps[k].elapsed_ms = ms;
                record(&s.text, Some(db.clone()), ms, r.as_ref().err());
                match r {
                    Ok(()) => steps[k].status = StepStatus::Done,
                    Err(err) => {
                        steps[k].status = StepStatus::Failed;
                        steps[k].error = Some(err);
                        ok = false;
                        break;
                    }
                }
            }
        }
        DbKind::Redis => {
            let (target, nodes) = users::redis::targets(&e.conn, &e.ctx).await?;
            // Nodes that could not be reached are failures of every statement, not skipped.
            if !target.unreachable.is_empty() && !plan.stmts.is_empty() {
                ok = false;
            }
            let mut out = Vec::new();
            // A node that answered with an error stops the remaining statements.
            let mut stopped = false;
            for s in &plan.stmts {
                let Body::Redis(args) = &s.body else { continue };
                for u in &target.unreachable {
                    out.push(StepResult {
                        text: s.text.clone(),
                        status: StepStatus::Failed,
                        database: None,
                        node: Some(u.node.clone()),
                        error: Some(DbError::connection(tr!(
                            COMMANDS_CANT_REACH_NODE_SO_NOTHING,
                            error = u.error
                        ))),
                        elapsed_ms: 0.0,
                    });
                }
                if stopped {
                    for (addr, _) in &nodes {
                        out.push(StepResult {
                            text: s.text.clone(),
                            status: StepStatus::NotRun,
                            database: None,
                            node: Some(addr.clone()),
                            error: None,
                            elapsed_ms: 0.0,
                        });
                    }
                    continue;
                }
                let t = Instant::now();
                let results = users::redis::on_nodes(&nodes, args).await;
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                let first_err = results
                    .iter()
                    .find_map(|(_, r)| r.as_ref().err().cloned())
                    .map(clean);
                record(&s.text, None, ms, first_err.as_ref());
                for (addr, r) in results {
                    let failed = r.is_err();
                    if failed {
                        ok = false;
                        stopped = true;
                    }
                    out.push(StepResult {
                        text: s.text.clone(),
                        status: if failed {
                            StepStatus::Failed
                        } else {
                            StepStatus::Done
                        },
                        database: None,
                        node: (nodes.len() > 1 || !addr.is_empty()).then_some(addr),
                        error: r.err().map(clean),
                        elapsed_ms: ms,
                    });
                }
            }
            steps = out;
            acl_file = users::redis::any_acl_file(&nodes).await;
        }
        DbKind::Sqlite => return Err(users::no_users()),
    }
    // The metadata connection caches nothing about users; nothing else to forget.
    Ok(ApplyOutcome {
        ok,
        steps,
        acl_file,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

pub async fn drop_check_in(
    pages: &UserPages,
    id: &str,
    key: &PrincipalKey,
    role: bool,
) -> DbResult<DropCheck> {
    let e = entry(pages, id).await?;
    match e.cfg.kind {
        DbKind::Postgres => users::pg::drop_check(e.conn.relational()?.as_ref(), &key.name).await,
        DbKind::Mysql => {
            let rel = e.conn.relational()?;
            let list = users::mysql::list(rel.as_ref()).await?;
            users::mysql::drop_check(rel.as_ref(), &list, key).await
        }
        DbKind::Mongodb => {
            let list = users::mongo::list(&e.conn).await?;
            Ok(users::mongo::drop_check(&list, key, role))
        }
        DbKind::Redis => {
            let list = users::redis::list(&e.conn, &e.ctx).await?;
            users::redis::drop_check(&e.conn, &e.ctx, &list, &key.name).await
        }
        DbKind::Sqlite => Err(users::no_users()),
    }
}

/// Redis `ACL SAVE` on every node.
pub async fn acl_save_in(
    state: &AppState,
    pages: &UserPages,
    id: &str,
) -> DbResult<Vec<StepResult>> {
    let e = entry(pages, id).await?;
    if e.cfg.kind != DbKind::Redis {
        return Err(DbError::unsupported(trs!(COMMANDS_ONLY_REDIS_HAS_ACL_SAVE)));
    }
    here(state, &e).await?;
    let (target, nodes) = users::redis::targets(&e.conn, &e.ctx).await?;
    let t = Instant::now();
    // Only where an ACL file is configured; elsewhere ACL SAVE can only fail.
    let mut save_on = Vec::new();
    let mut no_file = Vec::new();
    for (addr, c) in &nodes {
        let mut cc = c.clone();
        match users::redis::save_action(users::redis::acl_file(&mut cc).await) {
            users::redis::SaveAction::Run => save_on.push((addr.clone(), c.clone())),
            users::redis::SaveAction::NoFile => no_file.push(addr.clone()),
        }
    }
    let mut results = users::redis::on_nodes(&save_on, &["ACL".into(), "SAVE".into()]).await;
    for addr in no_file {
        results.push((
            addr,
            Err(
                DbError::config(trs!(COMMANDS_NODE_HAS_NO_ACLFILE_CONFIGURED))
                    .with_code("NO_ACLFILE"),
            ),
        ));
    }
    for u in &target.unreachable {
        results.push((
            u.node.clone(),
            Err(DbError::connection(tr!(
                COMMANDS_CANT_REACH_NODE_SO_NOTHING,
                error = u.error
            ))),
        ));
    }
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    let first_err = results.iter().find_map(|(_, r)| r.as_ref().err().cloned());
    state.history.record(NewEntry {
        conn_id: e.cfg.id.clone(),
        conn_name: e.cfg.name.clone(),
        kind: e.cfg.kind,
        database: None,
        statement: "ACL SAVE".into(),
        executed_at: now_ms(),
        elapsed_ms: ms,
        rows: None,
        has_more: false,
        affected: None,
        error: first_err.map(|x| x.message),
    });
    Ok(results
        .into_iter()
        .map(|(addr, r)| StepResult {
            text: "ACL SAVE".into(),
            status: if r.is_ok() {
                StepStatus::Done
            } else {
                StepStatus::Failed
            },
            database: None,
            node: Some(addr),
            error: r.err(),
            elapsed_ms: ms,
        })
        .collect())
}

pub async fn dry_run_in(pages: &UserPages, id: &str, user: &str, line: &str) -> DbResult<String> {
    let e = entry(pages, id).await?;
    if e.cfg.kind != DbKind::Redis {
        return Err(DbError::unsupported(trs!(COMMANDS_ONLY_REDIS_CAN_DRY_RUN)));
    }
    users::redis::dry_run(&e.conn, &e.ctx, user, line).await
}

pub async fn close_in(pages: &UserPages, id: &str) {
    let p = pages.0.lock().await.remove(id);
    if let Some(p) = p {
        let _ = p.conn.base().close().await;
    }
}

#[tauri::command]
pub async fn users_open(
    state: State<'_, AppState>,
    pages: State<'_, UserPages>,
    conn_id: String,
) -> DbResult<UsersOpened> {
    open_in(&state, &pages, &conn_id).await
}

#[tauri::command]
pub async fn users_moved(state: State<'_, AppState>, pages: State<'_, UserPages>, id: String) -> DbResult<bool> {
    Ok(moved_in(&state, &pages, &id).await)
}

#[tauri::command]
pub async fn users_list(
    state: State<'_, AppState>,
    pages: State<'_, UserPages>,
    id: String,
) -> DbResult<UserList> {
    list_in(&state, &pages, &id).await
}

#[tauri::command]
pub async fn users_catalog(
    state: State<'_, AppState>,
    pages: State<'_, UserPages>,
    id: String,
    database: Option<String>,
) -> DbResult<ObjectCatalog> {
    catalog_in(&state, &pages, &id, database.as_deref()).await
}

#[tauri::command]
pub async fn users_columns(
    state: State<'_, AppState>,
    pages: State<'_, UserPages>,
    id: String,
    database: String,
    schema: Option<String>,
    table: String,
) -> DbResult<Vec<String>> {
    columns_in(&state, &pages, &id, &database, schema.as_deref(), &table).await
}

#[tauri::command]
pub async fn users_effective(
    state: State<'_, AppState>,
    pages: State<'_, UserPages>,
    id: String,
    principal: String,
    database: Option<String>,
) -> DbResult<Effective> {
    effective_in(&state, &pages, &id, &principal, database.as_deref()).await
}

#[tauri::command]
pub async fn users_plan(
    pages: State<'_, UserPages>,
    id: String,
    changes: Vec<Change>,
) -> DbResult<PlanView> {
    plan_in(&pages, &id, &changes).await
}

#[tauri::command]
pub async fn users_apply(
    state: State<'_, AppState>,
    pages: State<'_, UserPages>,
    id: String,
    changes: Vec<Change>,
) -> DbResult<ApplyOutcome> {
    apply_in(&state, &pages, &id, &changes).await
}

#[tauri::command]
pub async fn users_drop_check(
    pages: State<'_, UserPages>,
    id: String,
    key: PrincipalKey,
    role: bool,
) -> DbResult<DropCheck> {
    drop_check_in(&pages, &id, &key, role).await
}

#[tauri::command]
pub async fn users_acl_save(
    state: State<'_, AppState>,
    pages: State<'_, UserPages>,
    id: String,
) -> DbResult<Vec<StepResult>> {
    acl_save_in(&state, &pages, &id).await
}

#[tauri::command]
pub async fn users_dry_run(
    pages: State<'_, UserPages>,
    id: String,
    user: String,
    line: String,
) -> DbResult<String> {
    dry_run_in(&pages, &id, &user, &line).await
}

#[tauri::command]
pub async fn users_close(pages: State<'_, UserPages>, id: String) -> DbResult<()> {
    close_in(&pages, &id).await;
    Ok(())
}
