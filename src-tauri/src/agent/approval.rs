//! Writes an agent asks for (`request_write`, only on 读写 connections, never production): the
//! app shows the statement, the agent's reason and an estimate, and waits for the owner to
//! approve (as is or edited) or reject. Nobody answering within two minutes counts as a
//! rejection. At most one request waits per connection. Approved statements run in one
//! transaction on the connection's own account and go into the query history.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};
use tokio::sync::{oneshot, OwnedMutexGuard};

use super::access::{validate, Level};
use super::conns::{abandon, Slot};
use super::guard::mongo::{write_shape, WriteShape};
use super::guard::sql::{check_write, dry_run_ok, dry_run_refused_function, dry_run_sequence, pg_session_state, DYNAMIC_SQL};
use super::log::{Decision, Outcome};
use super::redistools::quote_arg;
use super::sqltools::{dialect, mysql_dry_run_check, pg_dry_run_check, rel, DryRunCheck};
use super::flavor::Flavor;
use super::{arg_str, denied, deny, now_ms, req_str, Ctx, Reply, EVENT_APPROVAL};
use crate::backup::model::ChangeOutcome;
use crate::drivers::keyvalue::Resp;
use crate::drivers::redis::split_args;
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult, ErrorKind};
use crate::state::AppState;
use crate::store::config::ConnectionConfig;
use crate::store::history::NewEntry;
use crate::transaction;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// The estimate shown in the window.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Estimate {
    /// Rows (documents) it would change, from a dry run / count.
    pub rows: Option<u64>,
    /// Redis: keys it would change.
    pub keys: Vec<String>,
    /// Why there is no number (DDL, error of the dry run…).
    pub note: Option<String>,
    /// A dry run happened (triggers fired, sequences used, then rolled back).
    pub dry_run: bool,
    /// Edited statements: MongoDB / Redis danger (as `ApprovalView::danger`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danger: Option<String>,
    /// What an error after approval leaves behind, for the window's last line.
    pub undo: Undo,
}

/// Whether an error after approval takes back everything the statement changed. Only said to
/// when it is known: by the kind of database, or for MySQL by what the dry run's check found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Undo {
    /// Runs in a transaction that an error rolls back entirely (PostgreSQL, SQLite; MySQL when
    /// every table it writes was found to use InnoDB).
    Rollback,
    /// MySQL: tables it may write whose engine has no transactions (MyISAM, Aria…).
    NoRollback { tables: Vec<NoRollback> },
    /// MySQL: DDL and the like, which the server commits on its own.
    Commits,
    /// MongoDB: run without a transaction.
    Mongodb,
    /// Redis: a command, no rollback.
    Redis,
    /// Not found out (no dry run, or its check stopped before the engines).
    #[default]
    Unknown,
}

/// A table a rollback doesn't take back, named as the server's catalog has it, in its own case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoRollback {
    pub schema: String,
    pub table: String,
    /// As the server names it; empty when it doesn't say.
    pub engine: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalView {
    pub id: u64,
    pub conn_id: String,
    pub conn_name: String,
    pub kind: DbKind,
    pub environment: crate::store::config::Environment,
    pub database: Option<String>,
    pub statement: String,
    pub reason: String,
    pub client: String,
    pub estimate: Estimate,
    /// MongoDB / Redis: why the statement is dangerous (the window asks again on approve).
    /// SQL dangers are found by the window itself, as in the query tab.
    pub danger: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum Answer {
    /// `statement`: the owner's edited statement (`None`: as sent).
    Approve {
        statement: Option<String>,
    },
    Reject {
        reason: Option<String>,
    },
}

enum Ending {
    Answer(Answer),
    Expired,
    Cancelled,
    /// The connection changed so that it no longer takes agent writes.
    Revoked,
}

struct Pending {
    view: ApprovalView,
    tx: Option<oneshot::Sender<Answer>>,
    /// Ends the wait when the connection stops taking agent writes.
    revoke: Option<oneshot::Sender<()>>,
}

pub struct Approvals {
    pending: Mutex<HashMap<u64, Pending>>,
    next: AtomicU64,
    timeout_ms: AtomicU64,
    /// Cancels every waiting request (pause).
    epoch: tokio::sync::watch::Sender<u64>,
    /// 1.12.0: the backup plan of each waiting request (the window shows it), and the
    /// owner's choice sent with the approval.
    pub backup_plans: Mutex<HashMap<u64, crate::backup::before::Plan>>,
    pub backup_choices: Mutex<HashMap<u64, crate::backup::before::Choice>>,
}

impl Default for Approvals {
    fn default() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            timeout_ms: AtomicU64::new(DEFAULT_TIMEOUT.as_millis() as u64),
            epoch: tokio::sync::watch::channel(0).0,
            backup_plans: Mutex::new(HashMap::new()),
            backup_choices: Mutex::new(HashMap::new()),
        }
    }
}

/// Removes the request however the wait ends.
struct Registered<'a> {
    approvals: &'a Approvals,
    id: u64,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.approvals.pending.lock().unwrap().remove(&self.id);
    }
}

/// A wait as the owner and the agent read it: `2 分钟`, `90 秒`, `1 分 30 秒`.
pub fn span(d: Duration) -> String {
    let secs = d.as_secs_f64().round() as u64;
    match (secs / 60, secs % 60) {
        (0, s) => tra!(AGENT_MCP_S_S, s),
        (m, 0) => tra!(AGENT_MCP_M_MIN, m),
        (m, s) => tra!(AGENT_MCP_M_MIN_S_S, m, s),
    }
}

impl Approvals {
    /// How long a request waits (tests shorten it).
    pub fn set_timeout(&self, d: Duration) {
        self.timeout_ms
            .store(d.as_millis() as u64, Ordering::SeqCst);
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.load(Ordering::SeqCst))
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    pub fn list(&self) -> Vec<ApprovalView> {
        let mut v: Vec<ApprovalView> = self
            .pending
            .lock()
            .unwrap()
            .values()
            .map(|p| p.view.clone())
            .collect();
        v.sort_by_key(|p| p.id);
        v
    }

    pub fn get(&self, id: u64) -> Option<ApprovalView> {
        self.pending
            .lock()
            .unwrap()
            .get(&id)
            .map(|p| p.view.clone())
    }

    /// The owner's answer.
    pub fn answer(&self, id: u64, answer: Answer) -> DbResult<()> {
        let tx = self
            .pending
            .lock()
            .unwrap()
            .get_mut(&id)
            .and_then(|p| p.tx.take())
            .ok_or_else(|| DbError::config(trs!(AGENT_REQUEST_HAS_ALREADY_ENDED_TIMED)))?;
        tx.send(answer)
            .map_err(|_| DbError::config(trs!(AGENT_REQUEST_HAS_ALREADY_ENDED)))
    }

    pub fn cancel_all(&self) {
        self.epoch.send_modify(|e| *e += 1);
    }

    /// Cancels the requests waiting on one connection (it became production, its level was
    /// lowered, it was deleted). Returns how many.
    pub fn cancel_conn(&self, conn_id: &str) -> usize {
        let mut map = self.pending.lock().unwrap();
        let mut n = 0;
        for p in map.values_mut().filter(|p| p.view.conn_id == conn_id) {
            if let Some(tx) = p.revoke.take() {
                let _ = tx.send(());
                n += 1;
            }
        }
        n
    }

    #[allow(clippy::type_complexity)]
    fn register(
        &self,
        view: ApprovalView,
    ) -> DbResult<(
        Registered<'_>,
        oneshot::Receiver<Answer>,
        oneshot::Receiver<()>,
    )> {
        let mut map = self.pending.lock().unwrap();
        if map.values().any(|p| p.view.conn_id == view.conn_id) {
            return Err(deny(
                tras!(AGENT_MCP_CONNECTION_ALREADY_HAS_WRITE_REQUEST),
                tra!(
                    AGENT_MCP_WAIT_UNTIL_ONE_HANDLED_MOST,
                    timeout = span(self.timeout())
                ),
            ));
        }
        let (tx, rx) = oneshot::channel();
        let (revoke, revoked) = oneshot::channel();
        let id = view.id;
        map.insert(
            id,
            Pending {
                view,
                tx: Some(tx),
                revoke: Some(revoke),
            },
        );
        Ok((
            Registered {
                approvals: self,
                id,
            },
            rx,
            revoked,
        ))
    }

    fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst)
    }
}

/// What a request is, once checked.
struct Parsed {
    statement: String,
    /// SQL: may be tried and rolled back, as far as the text shows (the database is asked
    /// too before trying: engines, triggers, user-defined functions).
    dry_run: bool,
    /// SQL: the statement's tokens.
    tokens: Vec<super::guard::sql::Token>,
    /// MongoDB: the shape for the count.
    shape: Option<(Option<String>, WriteShape)>,
    danger: Option<String>,
}

async fn parse(ctx: &Ctx<'_>, db: Option<&str>, statement: &str) -> DbResult<Parsed> {
    let kind = ctx.cfg.kind;
    match kind {
        DbKind::Mongodb => {
            let shape = write_shape(statement).map_err(denied)?;
            let check = crate::drivers::mongodb::check_statement(statement)?;
            if !check.write {
                return Err(deny(
                    tras!(AGENT_MCP_ISNT_WRITE_STATEMENT),
                    tras!(AGENT_MCP_READ_DATA_USE_FIND_AGGREGATE),
                ));
            }
            Ok(Parsed {
                statement: statement.trim().to_owned(),
                dry_run: false,
                tokens: Vec::new(),
                shape: Some(shape),
                // Shown in the approval window: in the UI language (the check runs again).
                danger: check.dangerous.then(|| {
                    crate::i18n::for_owner(|| {
                        crate::drivers::mongodb::check_statement(statement)
                            .ok()
                            .and_then(|c| c.reason)
                            .unwrap_or_else(|| trs!(AGENT_DANGEROUS_OPERATION).to_owned())
                    })
                }),
            })
        }
        DbKind::Redis => {
            if statement.contains('\n') || statement.contains('\r') {
                return Err(deny(
                    tras!(AGENT_MCP_ONLY_ONE_COMMAND_CAN_SUBMITTED),
                    tras!(AGENT_MCP_SPLIT_INTO_SEVERAL_REQUEST_WRITE),
                ));
            }
            if let Some(c) = statement
                .chars()
                .find(|c| super::guard::sql::suspicious_char(*c) && *c != '\t')
            {
                return Err(deny(
                    tra!(
                        AGENT_MCP_COMMAND_HAS_INVISIBLE_SPECIAL_CHARACTER,
                        code = format!("{:04X}", c as u32)
                    ),
                    tras!(AGENT_MCP_REMOVE),
                ));
            }
            let argv = split_args(statement).map_err(DbError::query)?;
            let (name, _) = super::guard::redis::command_name(&argv).map_err(denied)?;
            const NEVER: &[&str] = &[
                "MULTI",
                "EXEC",
                "DISCARD",
                "WATCH",
                "SELECT",
                "SWAPDB",
                "MOVE",
                "MIGRATE",
                "AUTH",
                "HELLO",
                "SUBSCRIBE",
                "PSUBSCRIBE",
                "SSUBSCRIBE",
                "MONITOR",
                "SHUTDOWN",
                "REPLICAOF",
                "SLAVEOF",
                "CONFIG",
                "ACL",
                "MODULE",
                "DEBUG",
                "CLIENT",
                "SCRIPT",
                "FUNCTION",
                "EVAL",
                "EVALSHA",
                "EVAL_RO",
                "EVALSHA_RO",
                "FCALL",
                "FCALL_RO",
                "FAILOVER",
                "CLUSTER",
                "SAVE",
                "BGSAVE",
                "BGREWRITEAOF",
                "SYNC",
                "PSYNC",
                "QUIT",
                "RESET",
                "LATENCY",
                "SLOWLOG",
            ];
            if NEVER.contains(&name.as_str()) || super::guard::redis::runs_the_server(&name) {
                return Err(deny(
                    tra!(AGENT_MCP_AGENTS_CANT_RUN_NAME, name),
                    tras!(AGENT_MCP_ONLY_COMMANDS_CHANGE_DATA_CAN),
                ));
            }
            let slot = ctx.slot(None, true).await?;
            let kv = slot.conn.key_value()?;
            let check = kv.check_command(statement).await?;
            let _ = db;
            // The reason is shown in the approval window: ask again in the UI language.
            let danger = if check.dangerous {
                let reason = crate::i18n::owner(kv.check_command(statement))
                    .await
                    .ok()
                    .and_then(|c| c.reason);
                Some(reason.unwrap_or_else(|| {
                    crate::i18n::for_owner(|| trs!(AGENT_DANGEROUS_COMMAND).to_owned())
                }))
            } else {
                None
            };
            Ok(Parsed {
                statement: statement.trim().to_owned(),
                dry_run: false,
                tokens: Vec::new(),
                shape: None,
                danger,
            })
        }
        _ => {
            let d = dialect(kind);
            let c = check_write(d, statement).map_err(denied)?;
            let pooled = crate::project::providers::transaction_pooled(
                kind,
                ctx.cfg.host.as_deref(),
                ctx.cfg.port,
                ctx.cfg.transaction_pool,
            );
            if pooled {
                if let Some(what) = pg_session_state(statement, &c.tokens) {
                    let why = if what == DYNAMIC_SQL {
                        tras!(AGENT_MCP_TRANSACTION_POOL_DYNAMIC_SQL).to_owned()
                    } else {
                        tra!(AGENT_MCP_TRANSACTION_POOL_SESSION_STATE, what)
                    };
                    return Err(deny(
                        why,
                        tras!(AGENT_MCP_TRANSACTION_POOL_USE_SESSION_OR_DIRECT),
                    ));
                }
            }
            Ok(Parsed {
                dry_run: dry_run_ok(d, &c),
                statement: c.sql,
                tokens: c.tokens,
                shape: None,
                danger: None,
            })
        }
    }
}

fn redis_db(ctx: &Ctx<'_>, args: &Json) -> u32 {
    super::arg_int(args, "db")
        .or_else(|| super::arg_int(args, "database"))
        .or_else(|| {
            ctx.cfg
                .database
                .as_deref()
                .and_then(|d| d.trim().parse().ok())
        })
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0)
}

fn database(ctx: &Ctx<'_>, args: &Json, from_statement: Option<&str>) -> Option<String> {
    match ctx.cfg.kind {
        DbKind::Sqlite => Some("main".to_owned()),
        DbKind::Redis => Some(redis_db(ctx, args).to_string()),
        _ => arg_str(args, "database")
            .or_else(|| from_statement.map(str::to_owned))
            .or_else(|| ctx.cfg.database.clone().filter(|d| !d.trim().is_empty())),
    }
}

/// Tries the statement and rolls it back (SQL), counts the documents (MongoDB) or lists the
/// keys (Redis).
/// The approval window's estimate: the owner reads it, so it is in the UI language.
async fn estimate(ctx: &Ctx<'_>, db: Option<&str>, p: &Parsed) -> Estimate {
    crate::i18n::owner(estimate_owner(ctx, db, p)).await
}

async fn estimate_owner(ctx: &Ctx<'_>, db: Option<&str>, p: &Parsed) -> Estimate {
    let mut found = Undo::Unknown;
    let r = tokio::time::timeout(
        ctx.timeout + Duration::from_secs(2),
        estimate_inner(ctx, db, p, &mut found),
    )
    .await;
    let mut e = match r {
        Ok(Ok(e)) => e,
        // The database stopped a step at the time limit: however it words it.
        Ok(Err(e)) if super::sqltools::is_timeout(&e) => Estimate {
            note: Some(trs!(AGENT_ESTIMATING_TIMED_OUT).to_owned()),
            ..Default::default()
        },
        Ok(Err(e)) => Estimate {
            note: Some(tr!(AGENT_CANT_ESTIMATE_MESSAGE, message = e.message)),
            ..Default::default()
        },
        // Given up in the middle of its transaction ([`Begun`]).
        Err(_) => Estimate {
            note: Some(trs!(AGENT_ESTIMATING_TIMED_OUT).to_owned()),
            ..Default::default()
        },
    };
    e.undo = undo(ctx.cfg.kind, &p.tokens, found);
    e
}

/// What an error after approval leaves behind ([`run_approved`]): MongoDB writes run without a
/// transaction, a Redis command has no rollback, PostgreSQL and SQLite roll back everything in
/// the transaction, DDL included. MySQL commits DDL by itself; for anything else it is what the
/// dry run's check `found` about the engines, and unknown when that wasn't checked.
fn undo(kind: DbKind, tokens: &[super::guard::sql::Token], found: Undo) -> Undo {
    match kind {
        DbKind::Mongodb => Undo::Mongodb,
        DbKind::Redis => Undo::Redis,
        DbKind::Postgres | DbKind::Sqlite => Undo::Rollback,
        DbKind::Mysql if mysql_commits(tokens) => Undo::Commits,
        DbKind::Mysql => found,
    }
}

/// MySQL: a statement the server commits as soon as it has run, which a rollback can't take
/// back (its implicit-commit statements an agent may send). Others aren't said to commit, so are
/// never told as such; what can't be told stays unknown ([`undo`]).
fn mysql_commits(tokens: &[super::guard::sql::Token]) -> bool {
    let first = tokens.iter().find(|t| !t.is_punct("(")).and_then(|t| t.keyword()).unwrap_or_default();
    matches!(
        first.as_str(),
        "CREATE" | "ALTER" | "DROP" | "RENAME" | "TRUNCATE" | "GRANT" | "REVOKE" | "ANALYZE" | "OPTIMIZE" | "REPAIR"
            | "FLUSH" | "LOCK" | "UNLOCK" | "INSTALL" | "UNINSTALL" | "RESET" | "CACHE"
    )
}

async fn estimate_inner(ctx: &Ctx<'_>, db: Option<&str>, p: &Parsed, found: &mut Undo) -> DbResult<Estimate> {
    match ctx.cfg.kind {
        DbKind::Mongodb => {
            let Some((sdb, shape)) = &p.shape else {
                return Ok(Estimate::default());
            };
            match shape {
                WriteShape::Insert { count, .. } => Ok(Estimate {
                    rows: Some(*count),
                    note: Some(trs!(AGENT_DOCUMENTS_INSERT).to_owned()),
                    ..Default::default()
                }),
                WriteShape::Filtered {
                    collection,
                    filter,
                    one,
                } => {
                    let dbn = sdb
                        .clone()
                        .or_else(|| db.map(str::to_owned))
                        .unwrap_or_default();
                    let slot = ctx.slot(None, true).await?;
                    let client = slot
                        .conn
                        .document()?
                        .mongo_client()
                        .ok_or_else(|| DbError::internal(trs!(AGENT_NO_MONGODB_CLIENT)))?;
                    // A view can't be written to: nothing to count (counting would read what
                    // is under it).
                    let names = [(dbn.clone(), collection.clone())];
                    if super::mongoviews::Catalog::look_up(&client, &names, ctx.timeout).await.is_view(&dbn, collection) {
                        return Ok(Estimate {
                            note: Some(tr!(AGENT_VIEW_ISNT_ESTIMATED, collection)),
                            ..Default::default()
                        });
                    }
                    let f = match crate::drivers::mongodb::shell::to_bson(filter.clone()) {
                        Ok(mongodb::bson::Bson::Document(d)) => d,
                        _ => return Err(DbError::query(trs!(AGENT_FILTER_ISNT_DOCUMENT))),
                    };
                    let n = client
                        .database(&dbn)
                        .collection::<mongodb::bson::Document>(collection)
                        .count_documents(f)
                        .max_time(ctx.timeout)
                        .await
                        .map_err(crate::drivers::mongodb::map_err)?;
                    Ok(Estimate {
                        rows: Some(if *one { n.min(1) } else { n }),
                        note: Some(
                            trs!(AGENT_MATCHING_DOCUMENTS_ESTIMATED_COUNTDOCUMENTS).to_owned(),
                        ),
                        ..Default::default()
                    })
                }
                WriteShape::Other => Ok(Estimate {
                    note: Some(trs!(AGENT_AFFECTED_RANGE_ISNT_ESTIMATED_KIND).to_owned()),
                    ..Default::default()
                }),
            }
        }
        DbKind::Redis => {
            let begun = begun(ctx, None, &[]).await?;
            let kv = begun.slot.conn.key_value()?;
            let argv = split_args(&p.statement).map_err(DbError::query)?;
            let line = format!(
                "COMMAND GETKEYS {}",
                argv.iter()
                    .map(|a| quote_arg(a))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            let dbn = db.and_then(|d| d.parse().ok()).unwrap_or(0);
            let r = kv.command(dbn, &line).await?;
            let keys: Vec<String> = match &r.reply {
                Resp::Array { items, .. } => items
                    .iter()
                    .filter_map(|i| match i {
                        Resp::Str { v } => Some(match v {
                            crate::drivers::keyvalue::KvBytes::Text(s) => s.clone(),
                            crate::drivers::keyvalue::KvBytes::Binary { hex } => format!("0x{hex}"),
                        }),
                        _ => None,
                    })
                    .take(200)
                    .collect(),
                Resp::Error { v } => {
                    return Ok(Estimate {
                        note: Some(tr!(AGENT_CANT_LIST_KEYS_CHANGE_V, v)),
                        ..Default::default()
                    })
                }
                _ => Vec::new(),
            };
            Ok(Estimate {
                note: Some(if keys.is_empty() {
                    trs!(AGENT_COMMAND_DOESNT_CHANGE_SPECIFIC_KEYS).to_owned()
                } else {
                    trs!(AGENT_WILL_CHANGE_THESE_KEYS).to_owned()
                }),
                keys,
                ..Default::default()
            })
        }
        kind => {
            if !p.dry_run {
                return Ok(Estimate {
                    // The real reason when it is a function (`GET_LOCK` in a DELETE is not DDL).
                    note: Some(if let Some(what) = dry_run_sequence(dialect(kind), &p.tokens) {
                        tr!(AGENT_NO_DRY_RUN_SEQUENCE, what)
                    } else if let Some(f) = dry_run_refused_function(dialect(kind), &p.tokens) {
                        tr!(AGENT_NO_DRY_RUN_FUNCTION_F, f)
                    } else if p.tokens.iter().find(|t| !t.is_punct("(")).is_some_and(|t| t.is_word("REPLACE"))
                        || p.tokens.windows(2).any(|w| w[0].is_word("ON") && w[1].is_word("CONFLICT"))
                    {
                        // Not DDL: REPLACE and PostgreSQL's upsert are just never tried.
                        trs!(AGENT_NO_DRY_RUN_UPSERT).to_owned()
                    } else if kind == DbKind::Mysql {
                        trs!(AGENT_NO_DRY_RUN_DDL_STATEMENTS_LIKE).to_owned()
                    } else {
                        trs!(AGENT_NO_DRY_RUN_DDL_STATEMENTS).to_owned()
                    }),
                    ..Default::default()
                });
            }
            // A server reading refuses as not MySQL (another product, no InnoDB, a read-only
            // session that didn't refuse a write): no dry run either.
            if kind == DbKind::Mysql {
                if let Err(e) = ctx.slot(db, false).await {
                    if e.code.as_deref() == Some(super::conns::SERVER_NOT_READ) {
                        return Ok(Estimate {
                            note: Some(tr!(AGENT_NO_DRY_RUN_SERVER, what = e.detail.unwrap_or_default())),
                            ..Default::default()
                        });
                    }
                }
            }
            let begun = begun(ctx, db, &[transaction::begin_sql(kind)]).await?;
            let slot = &begun.slot;
            let rel = rel(slot)?;
            let _busy = slot.running();
            let ms = ctx.timeout.as_millis();
            let work = async {
                if kind == DbKind::Postgres {
                    rel.execute(&format!("SET LOCAL statement_timeout = {ms}"), 0)
                        .await?;
                }
                // Nothing runs before the database confirms all of it can be rolled back.
                let check = match kind {
                    DbKind::Postgres => {
                        Some(pg_dry_run_check(rel.as_ref(), &p.statement, &p.tokens).await?)
                    }
                    DbKind::Mysql => {
                        // Only where rolling back is known to work as MySQL's does.
                        let mariadb = match super::flavor::identify(rel.as_ref()).await {
                            Flavor::Mysql => false,
                            Flavor::Mariadb => true,
                            other => {
                                let what = match other {
                                    Flavor::Other(name) => name,
                                    _ => slot.conn.base().server_version().await.unwrap_or_default(),
                                };
                                return Ok(Estimate {
                                    note: Some(tr!(AGENT_NO_DRY_RUN_SERVER, what)),
                                    ..Default::default()
                                });
                            }
                        };
                        Some(mysql_dry_run_check(rel.as_ref(), db, &p.statement, &p.tokens, mariadb, ctx.timeout).await?)
                    }
                    _ => None,
                };
                let no_rollback = check.as_ref().map(|c| c.no_rollback.clone()).unwrap_or_default();
                *found = if !no_rollback.is_empty() {
                    Undo::NoRollback { tables: no_rollback }
                } else if check.as_ref().is_some_and(|c| c.blocker.is_none()) {
                    // MySQL: every table it writes uses InnoDB, and no stored code runs.
                    Undo::Rollback
                } else {
                    Undo::Unknown
                };
                if let Some(DryRunCheck {
                    blocker: Some(why),
                    planned_rows,
                    ..
                }) = check
                {
                    let mut note = tr!(AGENT_NO_DRY_RUN_WHY, why);
                    if let Some(n) = planned_rows {
                        note.push_str(&tr!(
                            AGENT_ABOUT_N_ROWS_EXECUTION_PLAN,
                            n = format!("{:.0}", n)
                        ));
                    }
                    return Ok(Estimate {
                        note: Some(note),
                        ..Default::default()
                    });
                }
                let r = rel.execute(&p.statement, 0).await?;
                let affected = r.iter().filter_map(|x| x.rows_affected).sum::<u64>();
                Ok::<_, DbError>(Estimate {
                    rows: Some(affected),
                    dry_run: true,
                    note: Some(trs!(AGENT_DRY_RUN_TRANSACTION_THEN_ROLLED).to_owned()),
                    ..Default::default()
                })
            };
            let r = work.await;
            let mut failed = rel.execute("ROLLBACK", 0).await.is_err();
            if !failed {
                if let Some(reset) = slot.reset.as_deref() {
                    failed = rel.execute(reset, 0).await.is_err();
                }
            }
            if failed {
                ctx.conns.forget(Some(&ctx.cfg.id)).await;
            } else {
                begun.ended();
            }
            r
        }
    }
}

/// Re-estimates an edited statement for the window.
pub async fn estimate_for(
    ctx: &Ctx<'_>,
    database: Option<&str>,
    statement: &str,
) -> DbResult<Estimate> {
    let p = parse(ctx, database, statement).await?;
    let mut e = estimate(ctx, database, &p).await;
    e.danger = p.danger.clone();
    Ok(e)
}

pub async fn request_write(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    // The level was checked by the caller; production never takes writes, whatever is stored.
    // The refusal goes to the agent: agent-facing text stays in Chinese.
    crate::i18n::with_lang(crate::i18n::Lang::Zh, || validate(&ctx.cfg, Level::Write))?;
    if ctx.level < Level::Write {
        return Err(deny(
            tras!(AGENT_MCP_CONNECTION_DOESNT_ALLOW_AGENTS_WRITE),
            tras!(AGENT_MCP_ASK_OWNER_SET_LEVEL_READ),
        ));
    }
    let statement = req_str(args, "statement")?;
    let reason = req_str(args, "reason").map_err(|_| {
        deny(
            tras!(AGENT_MCP_REQUEST_WRITE_NEEDS_REASON),
            tras!(AGENT_MCP_SAY_SENTENCE_TWO_WHY_CHANGE),
        )
    })?;
    let reason: String = reason.chars().take(2000).collect();
    let stmt_db = match ctx.cfg.kind {
        DbKind::Mongodb => write_shape(&statement).ok().and_then(|(d, _)| d),
        _ => None,
    };
    let db = database(ctx, args, stmt_db.as_deref());
    let parsed = parse(ctx, db.as_deref(), &statement).await?;
    let agent = ctx.agent;
    let approvals = &agent.approvals;
    // Claim the connection's slot before the dry run, so two requests never overlap.
    let id = approvals.next_id();
    let now = now_ms();
    let wait = approvals.timeout();
    let mut view = ApprovalView {
        id,
        conn_id: ctx.cfg.id.clone(),
        conn_name: ctx.cfg.name.clone(),
        kind: ctx.cfg.kind,
        environment: ctx.cfg.environment,
        database: db.clone(),
        statement: parsed.statement.clone(),
        reason: reason.clone(),
        client: ctx.client.clone(),
        estimate: Estimate::default(),
        danger: parsed.danger.clone(),
        created_at: now,
        expires_at: now + wait.as_millis() as i64,
    };
    let (guard, rx, revoked) = approvals.register(view.clone())?;
    view.estimate = estimate(ctx, db.as_deref(), &parsed).await;
    // The backup that runs after approval (1.12.0): the window asks for it by id.
    if let Some(plan) = crate::commands::backup::agent_plan(ctx.state, &ctx.cfg, db.as_deref(), &parsed.statement).await {
        approvals.backup_plans.lock().unwrap_or_else(|e| e.into_inner()).insert(id, plan);
    }
    let now = now_ms();
    view.created_at = now;
    view.expires_at = now + wait.as_millis() as i64;
    if let Some(p) = approvals.pending.lock().unwrap().get_mut(&id) {
        p.view = view.clone();
    }
    ctx.host
        .emit(EVENT_APPROVAL, json!({"type": "new", "approval": view}));
    ctx.host.present_approval(
        &crate::i18n::for_owner(|| tr!(AGENT_CLIENT_WANTS_CHANGE_DATA, client = ctx.client)),
        &format!("{} · {}", ctx.cfg.name, one_line(&parsed.statement, 80)),
    );
    agent.status_changed(ctx.host).await;
    let mut epoch = approvals.epoch.subscribe();
    let ending = tokio::select! {
        a = rx => match a { Ok(a) => Ending::Answer(a), Err(_) => Ending::Cancelled },
        _ = tokio::time::sleep(wait) => Ending::Expired,
        _ = epoch.changed() => Ending::Cancelled,
        Ok(()) = revoked => Ending::Revoked,
    };
    drop(guard);
    approvals.backup_plans.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    ctx.host
        .emit(EVENT_APPROVAL, json!({"type": "closed", "id": id}));
    agent.status_changed(ctx.host).await;
    let mut m = ctx.head(db.as_deref());
    m.insert("statement".into(), json!(parsed.statement));
    match ending {
        Ending::Expired => {
            m.insert("approved".into(), json!(false));
            m.insert("expired".into(), json!(true));
            let mut r = Reply::new(
                tra!(
                    AGENT_MCP_OWNER_DIDNT_RESPOND_WITHIN_APPROVALS,
                    approvals = span(ctx.agent.approvals.timeout())
                ),
                json!(m),
            );
            r.outcome = Some(Outcome::Denied);
            r.decision = Some(Decision::Expired);
            Ok(r)
        }
        Ending::Cancelled => {
            m.insert("approved".into(), json!(false));
            let mut r = Reply::new(tras!(AGENT_MCP_OWNER_PAUSED_AGENT_ACCESS_WRITE), json!(m));
            r.outcome = Some(Outcome::Denied);
            r.decision = Some(Decision::Cancelled);
            Ok(r)
        }
        Ending::Revoked => {
            m.insert("approved".into(), json!(false));
            let mut r = Reply::new(
                tras!(AGENT_MCP_CONNECTIONS_SETTINGS_CHANGED_WHILE_WAITING_APPROVA),
                json!(m),
            );
            r.outcome = Some(Outcome::Denied);
            r.decision = Some(Decision::Cancelled);
            Ok(r)
        }
        Ending::Answer(Answer::Reject { reason: why }) => {
            let why = why.filter(|w| !w.trim().is_empty());
            m.insert("approved".into(), json!(false));
            if let Some(w) = &why {
                m.insert("ownerReason".into(), json!(w));
            }
            let mut r = Reply::new(
                match &why {
                    Some(w) => tra!(AGENT_MCP_OWNER_DENIED_CHANGE_REASON_W, w),
                    None => tras!(AGENT_MCP_OWNER_DENIED_CHANGE).to_owned(),
                },
                json!(m),
            );
            r.outcome = Some(Outcome::Denied);
            r.decision = Some(Decision::Rejected);
            r.message = why;
            Ok(r)
        }
        Ending::Answer(Answer::Approve { statement: edited }) => {
            let backup_choice = approvals.backup_choices.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            let edited =
                edited.filter(|s| s.trim() != parsed.statement.trim() && !s.trim().is_empty());
            // "Run anyway" answered the plan shown, made for the statement as sent; what an
            // edited one drops nobody saw, so it is refused as if nothing was chosen.
            let backup_choice = backup_choice.filter(|c| edited.is_none() || *c != crate::backup::before::Choice::AcceptLost);
            let final_stmt = match &edited {
                Some(s) => parse(ctx, db.as_deref(), s).await?.statement,
                None => parsed.statement.clone(),
            };
            // What was approved runs only where it was asked for, and only if writes are still
            // allowed there. The owner may have changed that while the window was open, during
            // the backup (seconds for a large table) or at any moment before the statement is
            // sent: made it production, lowered the level, paused agents, turned them off. Every
            // one of these ends here, and nothing was changed.
            let not_run = |m: &mut serde_json::Map<String, serde_json::Value>, e: DbError| {
                m.insert("approved".into(), json!(false));
                let mut r = Reply::new(
                    tra!(AGENT_MCP_NOT_RUN_MESSAGE, message = e.message),
                    json!(m.clone()),
                );
                r.outcome = Some(Outcome::Denied);
                r.decision = Some(Decision::Cancelled);
                r.message = Some(e.message);
                r
            };
            // The backup before the change (1.12.0), after approval and before running, on
            // the owner's own connection. It fails → nothing runs; the agent is told in fixed
            // Chinese. The agent's transaction then checks that every row it is about to
            // change is in it; rows added in between → backed up again, tried once more.
            let backup_failed = |m: &mut serde_json::Map<String, serde_json::Value>, msg: String| {
                // The agent gets the fixed text only; the cause (local paths, keychain
                // details) stays in the owner's activity log.
                let text = tras!(AGENT_MCP_BACKUP_FAILED_NOT_RUN).to_owned();
                m.insert("approved".into(), json!(true));
                m.insert("error".into(), json!(text));
                let mut r = Reply::new(text, json!(m.clone()));
                r.outcome = Some(Outcome::Error);
                r.decision = Some(if edited.is_some() { Decision::Edited } else { Decision::Approved });
                r.message = Some(msg);
                r
            };
            let cause = |e: &DbError| match e.data.as_ref().and_then(|d| d.get("cause")).and_then(|c| c.as_str()) {
                Some(c) => c.to_owned(),
                None => e.message.clone(),
            };
            let mut started = Instant::now();
            let mut backup = None;
            let mut result = Err(DbError::internal(""));
            let mut reached = Reached::NotSent;
            for attempt in 0..2 {
                if let Err(e) = still_writable(ctx).await {
                    return Ok(not_run(&mut m, e));
                }
                backup = match crate::commands::backup::before_agent(
                    ctx.state,
                    &ctx.cfg,
                    db.as_deref(),
                    &final_stmt,
                    &ctx.client,
                    backup_choice.unwrap_or_default(),
                )
                .await
                {
                    Ok(b) => b,
                    Err(e) => return Ok(backup_failed(&mut m, cause(&e))),
                };
                hook(Moment::BackedUp, &ctx.cfg.id, attempt).await;
                started = Instant::now();
                result = execute(ctx, db.as_deref(), &final_stmt, backup.as_ref(), attempt, &mut reached).await;
                let code = result.as_ref().err().and_then(|e| e.code.as_deref());
                if reached.may_have_changed() || !matches!(code, Some(NOT_COVERED | NOT_RUN)) {
                    break;
                }
                // The backup that missed rows, or whose change never ran, is of no use.
                if let Some(b) = &backup {
                    ctx.state.backups.store.drop_unused(&ctx.cfg.id, std::slice::from_ref(&b.entry.id));
                }
                match std::mem::replace(&mut result, Err(DbError::internal(""))) {
                    Err(e) if e.code.as_deref() == Some(NOT_RUN) => return Ok(not_run(&mut m, e)),
                    Err(e) if attempt == 1 => return Ok(backup_failed(&mut m, e.message)),
                    _ => {}
                }
            }
            let backup_id = backup.map(|b| b.entry.id);
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            // With marks, the server's message may quote values of the rows the statement went
            // through (`Duplicate entry '…'`, `Incorrect integer value: '…'`): the agent and the
            // activity log get it hidden as reads' errors are (`written_error`, by database); the
            // owner's history keeps it.
            let hide_reply = ctx.cfg.kind == DbKind::Redis && !ctx.sens.is_empty() && redis_touches_sensitive(ctx, db.as_deref(), &final_stmt).await;
            let for_agent = |e: &DbError| if ctx.sens.is_empty() { e.message.clone() } else { written_error(ctx, db.as_deref(), &final_stmt, e, hide_reply) };
            let part = result.as_ref().err().filter(|_| reached.may_have_changed()).map(|e| part_done(reached, e, &for_agent(e), edited.is_some()));
            if let Some(p) = &part {
                // The backups list, the history and the activity log say what the agent is told.
                if let Some(id) = &backup_id {
                    let _ = ctx.state.backups.store.set_outcome(&ctx.cfg.id, std::slice::from_ref(id), Some(ChangeOutcome::Uncertain));
                }
                result = Err(DbError::query(p.owner.clone()));
            }
            record_history(
                ctx.state,
                &ctx.cfg,
                db.as_deref(),
                &final_stmt,
                elapsed_ms,
                &result,
            );
            let decision = if edited.is_some() {
                Decision::Edited
            } else {
                Decision::Approved
            };
            m.insert("approved".into(), json!(true));
            m.insert("edited".into(), json!(edited.is_some()));
            if edited.is_some() {
                m.insert("executedStatement".into(), json!(final_stmt));
            }
            let mut r = match result {
                // A Redis reply on a sensitive key can be its value (`INCRBY k 0`), as a read's.
                Ok(_) if hide_reply => {
                    m.insert("elapsedMs".into(), json!((elapsed_ms * 10.0).round() / 10.0));
                    m.insert("hidden".into(), json!(true));
                    let mut text = if edited.is_some() {
                        tra!(AGENT_MCP_OWNER_EDITED_APPROVED_RAN_STATEMENT, final_stmt)
                    } else {
                        tras!(AGENT_MCP_APPROVED_OWNER_RUN).to_owned()
                    };
                    text.push_str(tras!(AGENT_MCP_INVOLVES_SENSITIVE_KEYS_SO_VALUES));
                    text.push_str(tras!(AGENT_MCP_FULL_STOP));
                    Reply::new(text, json!(m))
                }
                Ok((affected, msg)) => {
                    m.insert("rowsAffected".into(), json!(affected));
                    if let Some(msg) = &msg {
                        m.insert("message".into(), json!(msg));
                    }
                    m.insert(
                        "elapsedMs".into(),
                        json!((elapsed_ms * 10.0).round() / 10.0),
                    );
                    let mut text = if edited.is_some() {
                        tra!(AGENT_MCP_OWNER_EDITED_APPROVED_RAN_STATEMENT, final_stmt)
                    } else {
                        tras!(AGENT_MCP_APPROVED_OWNER_RUN).to_owned()
                    };
                    if let Some(a) = affected {
                        text.push_str(&tra!(AGENT_MCP_PLURAL_ONE_ROW_OTHER_ROWS, a));
                    }
                    text.push_str(tras!(AGENT_MCP_FULL_STOP));
                    let mut r = Reply::new(text, json!(m));
                    r.rows = affected;
                    r
                }
                Err(e) => {
                    let (text, message) = match part {
                        Some(p) => (p.agent.clone(), p.agent),
                        None => {
                            let after_editing = if edited.is_some() { tras!(AGENT_MCP_AFTER_EDITING) } else { "" };
                            let message = for_agent(&e);
                            // Said by how far it got: only a transaction is rolled back; a SQL
                            // statement the server refused to parse never ran.
                            let text = match reached {
                                Reached::NotSent => tra!(AGENT_MCP_OWNER_APPROVED_EDITED_BUT_NOT_RUN, edited = after_editing, message = message),
                                _ if ctx.cfg.kind == DbKind::Redis => {
                                    tra!(AGENT_MCP_OWNER_APPROVED_EDITED_BUT_REFUSED, edited = after_editing, message = message)
                                }
                                _ if transaction::never_ran(ctx.cfg.kind, &final_stmt, &e) => {
                                    tra!(AGENT_MCP_OWNER_APPROVED_EDITED_BUT_SYNTAX, edited = after_editing, message = message)
                                }
                                _ => tra!(AGENT_MCP_OWNER_APPROVED_EDITED_BUT_FAILED, edited = after_editing, message = message),
                            };
                            (text, message)
                        }
                    };
                    m.insert("error".into(), json!(message));
                    let mut r = Reply::new(text, json!(m));
                    r.outcome = Some(Outcome::Error);
                    r.message = Some(message);
                    r
                }
            };
            r.decision = Some(decision);
            r.backup_id = backup_id;
            if edited.is_some() {
                r.final_statement = Some(final_stmt);
            }
            Ok(r)
        }
    }
}

/// What a test runs at a moment of an approved write (attempt 0, 1).
#[doc(hidden)]
pub type BetweenHook = std::sync::Arc<dyn Fn(u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

/// The moments of an approved write at which a test can step in.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Moment {
    /// The backup is made, the write has not begun.
    BackedUp,
    /// Everything was looked at once more and is fine; the statement is sent next.
    Checked,
    /// The statement ran, its COMMIT was not sent yet (SQL databases).
    Ran,
}

static HOOKS: Mutex<Option<HashMap<(String, Moment), BetweenHook>>> = Mutex::new(None);

/// Test hook: runs `hook` on connection `conn_id` at that moment of each attempt, so a test can
/// add rows or pause agents just then. `None` removes it. Nothing is set outside tests.
#[doc(hidden)]
pub fn set_hook(at: Moment, conn_id: &str, hook: Option<BetweenHook>) {
    let mut g = HOOKS.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    match hook {
        Some(h) => {
            map.insert((conn_id.to_owned(), at), h);
        }
        None => {
            map.remove(&(conn_id.to_owned(), at));
        }
    }
}

/// [`set_hook`] after each backup before an approved write and before the write.
#[doc(hidden)]
pub fn set_between_backup_and_run(conn_id: &str, hook: Option<BetweenHook>) {
    set_hook(Moment::BackedUp, conn_id, hook);
}

async fn hook(at: Moment, conn_id: &str, attempt: u32) {
    let hook = HOOKS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&(conn_id.to_owned(), at)).cloned());
    if let Some(h) = hook {
        h(attempt).await;
    }
}

/// Reads the connection's settings and the owner's level again, right before an approved
/// write runs.
async fn still_writable(ctx: &Ctx<'_>) -> DbResult<()> {
    let gone = || {
        deny(
            tras!(AGENT_MCP_CONNECTIONS_SETTINGS_CHANGED_WHILE_WAITING),
            tras!(AGENT_MCP_SUBMIT_WRITE_REQUEST_AGAIN),
        )
    };
    let cfg = ctx.state.store.get(&ctx.cfg.id).await.map_err(|_| gone())?;
    let access = ctx.agent.access.get(&ctx.cfg.id);
    let level = super::access::effective(&cfg, &access);
    if level < Level::Write || ctx.agent.is_paused() || !ctx.state.settings.get().agent.enabled {
        return Err(deny(
            tras!(AGENT_MCP_CONNECTION_NO_LONGER_ALLOWS_AGENTS),
            tras!(AGENT_MCP_ASK_OWNER_CHECK_CONNECTIONS_AI),
        ));
    }
    let same = serde_json::to_value(&cfg).ok() == serde_json::to_value(&ctx.cfg).ok();
    if !same {
        return Err(gone());
    }
    Ok(())
}

fn one_line(s: &str, n: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > n {
        format!("{}…", flat.chars().take(n).collect::<String>())
    } else {
        flat
    }
}

/// The agent's transaction found rows the backup doesn't have (internal; never shown).
const NOT_COVERED: &str = "AGENT_BACKUP_NOT_COVERED";
/// The owner stopped it before it ran; nothing was changed (internal; never shown).
const NOT_RUN: &str = "AGENT_NOT_RUN";

/// Whether the statement may be sent on `slot` now. The slot is already where the owner's pause
/// (switch, level) finds and stops it, so whatever happens after this look stops the statement
/// ([`Slot::stoppable`]). An error: [`NOT_RUN`].
async fn may_send(ctx: &Ctx<'_>, slot: &Slot) -> DbResult<()> {
    still_writable(ctx).await.map_err(|e| e.with_code(NOT_RUN))?;
    if slot.stopped() {
        return Err(stopped());
    }
    Ok(())
}

/// The connection was closed for another reason (a read on it lost the server, or the owner
/// already allows writes again).
fn stopped() -> DbError {
    DbError::query(trs!(DRIVERS_CONNECTION_CLOSED)).with_code(NOT_RUN)
}

/// Why a statement that was not sent was not: what the owner did, else that the connection was
/// closed.
async fn why_not(ctx: &Ctx<'_>) -> DbError {
    still_writable(ctx).await.map_or_else(|e| e.with_code(NOT_RUN), |()| stopped())
}

/// Does `work`, the approved statement on a database without transactions. The outer error: it
/// was not sent, or the server refused all of it before it was stopped or the connection was
/// lost ([`DbError::was_not_done`]).
async fn sent<T>(ctx: &Ctx<'_>, slot: &Slot, work: impl Future<Output = DbResult<T>>) -> DbResult<DbResult<T>> {
    match slot.stoppable(work).await {
        None => Err(why_not(ctx).await),
        Some(Err(e)) if e.was_not_done() => Err(if slot.stopped() { why_not(ctx).await } else { e }),
        Some(r) => Ok(r),
    }
}

/// How far an approved statement got, for when it ends in an error.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reached {
    /// It never went to the database.
    NotSent,
    /// It did, and nothing of it is left: rolled back, or refused as a whole by Redis
    /// ([`refused_whole`]).
    Undone,
    /// It did, and part of it may be there: MongoDB and Redis have nothing to roll back, MySQL
    /// can't take everything back ([`transaction::undo`]), and a COMMIT may have arrived although
    /// its answer didn't. Never done a second time.
    Unsure,
    /// As [`Reached::Unsure`], and the server may not have finished with it.
    GoingOn,
}

impl Reached {
    fn may_have_changed(self) -> bool {
        matches!(self, Reached::Unsure | Reached::GoingOn)
    }
}

/// Whether a command Redis answered with an error changed nothing: one the server doesn't know
/// never ran, and Redis's own commands look at everything before they change anything (scripts
/// and `MULTI` are never approved). A module's command may have written part of its work before
/// its error, and so may a command the server can't say anything about.
async fn refused_whole(kv: &dyn crate::drivers::KeyValueConnection, db: u32, statement: &str) -> bool {
    let Some((name, _)) = split_args(statement).ok().and_then(|argv| super::guard::redis::command_name(&argv).ok()) else {
        return false;
    };
    let Ok(info) = kv.command(db, &format!("COMMAND INFO {}", quote_arg(name.as_bytes()))).await else {
        return false;
    };
    match &info.reply {
        Resp::Array { items, .. } if items.len() == 1 => {
            if matches!(items[0], Resp::Nil) {
                return true;
            }
            let (flags, _) = super::redistools::flags_in(&info.reply, false);
            !flags.is_empty() && !super::guard::redis::from_module(&name, &flags)
        }
        _ => false,
    }
}

/// A connection for an approved write (or its dry run), this call's alone until dropped, with
/// its transaction begun.
///
/// Dropped before that transaction [ended](Begun::ended), the connection is never used again: what
/// was not approved yet, or was given up, must not be committed by the BEGIN of the next one. So
/// however a call ends (a time limit, a request nobody waits for any more), nothing is left open.
struct Begun {
    slot: Arc<Slot>,
    _gate: OwnedMutexGuard<()>,
    open: AtomicBool,
}

impl Begun {
    /// Its COMMIT or ROLLBACK got through.
    fn ended(&self) {
        self.open.store(false, Ordering::SeqCst);
    }
}

impl Drop for Begun {
    fn drop(&mut self) {
        if *self.open.get_mut() {
            abandon(self.slot.clone());
        }
    }
}

/// Runs `first` (up to the BEGIN) on the write connection; on a database without transactions
/// asks whether it is still there, because an error of the command itself couldn't tell whether
/// the command arrived.
///
/// The server may have closed the connection while nobody used it (idle too long, a restart, the
/// computer slept), and here it shows. Nothing of the change was sent yet, so this is done once
/// more on a new connection; until 1.18.0 every approval failed from then on. The caller looks at
/// the pause, the switch and the level after this ([`may_send`]).
async fn begun(ctx: &Ctx<'_>, db: Option<&str>, first: &[&str]) -> DbResult<Begun> {
    let mut again = false;
    loop {
        let slot = ctx.slot(db, true).await?;
        let _gate = slot.gate.clone().lock_owned().await;
        let begun = Begun { slot, _gate, open: AtomicBool::new(true) };
        let start = async {
            if begun.slot.stopped() {
                // Whoever had it before left it unusable.
                return Err(stopped());
            }
            if first.is_empty() {
                return match begun.slot.conn.base().ping().await {
                    // An answer too: a Redis account that may not PING.
                    Err(e) if e.kind != ErrorKind::Connection => Ok(()),
                    r => r,
                };
            }
            for sql in first {
                rel(&begun.slot)?.execute(sql, 0).await?;
            }
            Ok(())
        };
        match start.await {
            Ok(()) => {
                if first.is_empty() {
                    begun.ended();
                }
                return Ok(begun);
            }
            // A file that is locked: another connection to it changes nothing.
            Err(e) if ctx.cfg.kind == DbKind::Sqlite && !begun.slot.stopped() => {
                begun.ended();
                return Err(e);
            }
            Err(e) if again => return Err(e),
            Err(_) => again = true,
        }
    }
}

/// An approved write's error as the agent and the activity log may see it, on a connection with
/// marks (the owner's history keeps it whole). MongoDB writes the documents it went through into
/// its messages (`dup key: { email: "…" }` of a unique index built over documents already there,
/// a `$merge` that met another one): hidden as reads' errors are, the names of the collection
/// written and of operators and stages kept. Redis: on a sensitive key (`hide_reply`) only the
/// error's code is left, as a read's reply is hidden. SQL: quoted parts hidden.
fn written_error(ctx: &Ctx<'_>, db: Option<&str>, statement: &str, e: &DbError, hide_reply: bool) -> String {
    match ctx.cfg.kind {
        DbKind::Mongodb => {
            let names: Vec<(String, String)> = match crate::drivers::mongodb::shell::parse_statement(statement) {
                Ok(crate::drivers::mongodb::shell::Statement::Collection { db: d, collection, .. }) => {
                    vec![(d.or_else(|| db.map(str::to_owned)).unwrap_or_else(|| "test".into()), collection)]
                }
                _ => Vec::new(),
            };
            let known = |w: &str| super::mongoexpr::known_word(w) || names.iter().any(|(d, n)| w == n || w == format!("{d}.{n}"));
            super::sensitive::scrub_mongo_error(e.clone(), &known).message
        }
        DbKind::Redis if hide_reply => {
            // `WRONGTYPE …`, `ERR …`: the code says what went wrong, the rest may not be said.
            let code = e.message.split(' ').next().filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_uppercase()));
            match code {
                Some(c) => format!("{c} {}", super::sensitive::HIDDEN),
                None => super::sensitive::HIDDEN.to_owned(),
            }
        }
        DbKind::Redis => e.message.clone(),
        _ => super::sensitive::scrub_error(e.clone()).message,
    }
}

/// Whether a Redis write touches a sensitive key, or keys that can't be told: then its reply,
/// error or not, is hidden from the agent as a read's would be.
async fn redis_touches_sensitive(ctx: &Ctx<'_>, db: Option<&str>, statement: &str) -> bool {
    let dbn = db.and_then(|d| d.parse().ok()).unwrap_or(0);
    if ctx.sens.key_patterns(dbn).is_empty() {
        return false;
    }
    let Ok(argv) = split_args(statement) else { return true };
    let Ok((name, _)) = super::guard::redis::command_name(&argv) else { return true };
    let keys = match super::guard::redis::keys_named(&name, &argv) {
        Some(keys) => keys,
        None => {
            let line = format!("COMMAND GETKEYS {}", argv.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" "));
            let asked = async {
                let slot = ctx.slot(None, false).await.ok()?;
                let kv = slot.conn.key_value().ok()?;
                kv.command(dbn, &line).await.ok()
            };
            match asked.await {
                Some(r) if !matches!(r.reply, Resp::Error { .. }) => super::redistools::resp_strings(&r.reply),
                _ => Vec::new(),
            }
        }
    };
    keys.is_empty() || keys.iter().any(|k| ctx.sens.key(dbn, k))
}

/// What is said about an approved statement that failed and may have changed something: to the
/// agent, and to the owner in the UI language.
struct PartDone {
    agent: String,
    owner: String,
}

/// `shown`: the error's message as the agent may see it.
fn part_done(reached: Reached, e: &DbError, shown: &str, edited: bool) -> PartDone {
    use crate::i18n::msg;
    let key = match e.code.as_deref() {
        Some(NOT_COVERED) => &msg::AGENT_MCP_OWNER_APPROVED_EDITED_CHANGED_MORE,
        _ if reached == Reached::GoingOn => &msg::AGENT_MCP_OWNER_APPROVED_EDITED_BUT_GOES_ON,
        _ => &msg::AGENT_MCP_OWNER_APPROVED_EDITED_BUT_PART,
    };
    let after = |text: &'static str| if edited { text } else { "" };
    PartDone {
        agent: crate::i18n::agent_fill(key, &[("edited", &after(tras!(AGENT_MCP_AFTER_EDITING))), ("message", &shown)]),
        owner: crate::i18n::for_owner(|| crate::i18n::fill(key, &[("edited", &after(trs!(AGENT_MCP_AFTER_EDITING))), ("message", &e.message)])),
    }
}

/// Runs an approved statement on the connection's own account, on SQL databases in one
/// transaction. Stopped by the owner before it changed anything: [`NOT_RUN`].
async fn execute(
    ctx: &Ctx<'_>,
    db: Option<&str>,
    statement: &str,
    backup: Option<&crate::commands::backup::AgentBackup>,
    attempt: u32,
    reached: &mut Reached,
) -> DbResult<(Option<u64>, Option<String>)> {
    *reached = Reached::NotSent;
    let r = run_approved(ctx, db, statement, backup, attempt, reached).await;
    match r {
        // Stopping agents also closes their connection: something on the way to the statement
        // then fails for that reason.
        Err(e) if *reached == Reached::NotSent && !matches!(e.code.as_deref(), Some(NOT_COVERED | NOT_RUN)) => {
            still_writable(ctx).await.map_err(|why| why.with_code(NOT_RUN))?;
            Err(e)
        }
        r => r,
    }
}

/// [`execute`].
async fn run_approved(
    ctx: &Ctx<'_>,
    db: Option<&str>,
    statement: &str,
    backup: Option<&crate::commands::backup::AgentBackup>,
    attempt: u32,
    reached: &mut Reached,
) -> DbResult<(Option<u64>, Option<String>)> {
    match ctx.cfg.kind {
        DbKind::Mongodb => {
            let begun = begun(ctx, None, &[]).await?;
            let slot = &begun.slot;
            let doc = slot.conn.document()?;
            let dbn = db.unwrap_or("test");
            may_send(ctx, slot).await?;
            hook(Moment::Checked, &ctx.cfg.id, attempt).await;
            let r = sent(ctx, slot, doc.execute(dbn, statement, 20)).await?;
            *reached = Reached::Unsure;
            // Not stopped in time, or nobody could be asked: MongoDB goes on by itself.
            if r.as_ref().is_err_and(|e| e.kind == ErrorKind::Connection || e.code.as_deref() == Some(crate::drivers::mongodb::NOT_STOPPED)) {
                *reached = Reached::GoingOn;
            }
            let r = r?;
            let n = r.message.as_deref().and_then(|m| {
                m.split(|c: char| !c.is_ascii_digit())
                    .find(|p| !p.is_empty())
                    .and_then(|p| p.parse().ok())
            });
            Ok((n, r.message))
        }
        DbKind::Redis => {
            let begun = begun(ctx, None, &[]).await?;
            let slot = &begun.slot;
            let kv = slot.conn.key_value()?;
            let dbn = db.and_then(|d| d.parse().ok()).unwrap_or(0);
            may_send(ctx, slot).await?;
            hook(Moment::Checked, &ctx.cfg.id, attempt).await;
            let r = sent(ctx, slot, kv.command(dbn, statement)).await?;
            *reached = Reached::Unsure;
            let r = r?;
            match &r.reply {
                Resp::Error { v } => {
                    if refused_whole(&**kv, dbn, statement).await {
                        *reached = Reached::Undone;
                    }
                    Err(DbError::query(v.clone()))
                }
                Resp::Int { v } => Ok((v.parse().ok(), Some(v.clone()))),
                Resp::Status { v } => Ok((None, Some(v.clone()))),
                _ => Ok((None, None)),
            }
        }
        kind => {
            // With a backup to check against: the rows locked by the check stay as they are
            // and no new ones appear until the statement runs (PostgreSQL: one snapshot;
            // MySQL: next-key locks; SQLite: the write lock from BEGIN IMMEDIATE).
            let begin = match (kind, backup.is_some()) {
                (DbKind::Mysql, _) => "START TRANSACTION",
                (DbKind::Postgres, true) => "BEGIN ISOLATION LEVEL REPEATABLE READ",
                (DbKind::Sqlite, true) => "BEGIN IMMEDIATE",
                _ => "BEGIN",
            };
            // For the next transaction only.
            let isolation = "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ";
            let first = if kind == DbKind::Mysql && backup.is_some() { vec![isolation, begin] } else { vec![begin] };
            let begun = begun(ctx, db, &first).await?;
            let _busy = begun.slot.running();
            let r = in_transaction(ctx, &begun, statement, backup, attempt, reached).await;
            if let Err(e) = &r {
                let undone = transaction::undo(&**rel(&begun.slot)?, kind, statement).await;
                if *reached == Reached::Undone && !undone.certain && !transaction::never_ran(kind, statement, e) {
                    *reached = Reached::Unsure;
                }
                if undone.connected {
                    begun.ended();
                } else {
                    ctx.conns.forget(Some(&ctx.cfg.id)).await;
                }
            }
            r
        }
    }
}

/// The approved statement between its BEGIN and its COMMIT; after an error the caller rolls back.
async fn in_transaction(
    ctx: &Ctx<'_>,
    begun: &Begun,
    statement: &str,
    backup: Option<&crate::commands::backup::AgentBackup>,
    attempt: u32,
    reached: &mut Reached,
) -> DbResult<(Option<u64>, Option<String>)> {
    let kind = ctx.cfg.kind;
    let slot = &*begun.slot;
    let rel = rel(slot)?;
    let not_covered = || DbError::query(tras!(AGENT_MCP_BACKUP_FAILED_NOT_RUN)).with_code(NOT_COVERED);
    let mut expect = None;
    if let Some(b) = backup {
        expect = Some(crate::commands::backup::agent_expects(ctx.state, &**rel, kind, b).await?.ok_or_else(not_covered)?);
    }
    may_send(ctx, slot).await?;
    hook(Moment::Checked, &ctx.cfg.id, attempt).await;
    let Some(r) = slot.stoppable(rel.execute(statement, 0)).await else {
        return Err(why_not(ctx).await);
    };
    *reached = Reached::Undone;
    if kind == DbKind::Mysql && r.as_ref().is_err_and(|e| e.kind == ErrorKind::Connection) {
        // A MySQL server that lost its client may still finish what it was told.
        *reached = Reached::GoingOn;
    }
    let r = r?;
    let affected = r
        .iter()
        .filter_map(|x| x.rows_affected)
        .reduce(|a, b| a + b);
    // It changed no more than the backup has; not being able to tell counts as more.
    if let Some(x) = &expect {
        match crate::commands::backup::agent_changed_more(&**rel, kind, x, affected).await {
            Ok(false) => {}
            // Gone after the statement was sent: not done again.
            Err(e) if e.kind == ErrorKind::Connection => return Err(e),
            _ => return Err(not_covered()),
        }
    }
    hook(Moment::Ran, &ctx.cfg.id, attempt).await;
    // Stopped when the statement had just finished: undone as well. Not on MySQL, where a DDL
    // statement is already final and some tables can't be rolled back: what ran there is
    // finished and said to have run.
    if kind != DbKind::Mysql && slot.stopped() {
        return Err(why_not(ctx).await);
    }
    if let Err(e) = rel.execute("COMMIT", 0).await {
        if e.kind == ErrorKind::Connection {
            *reached = Reached::Unsure;
        }
        return Err(e);
    }
    begun.ended();
    let msg = r.iter().find_map(|x| x.message.clone());
    Ok((affected, msg))
}

fn record_history(
    state: &AppState,
    cfg: &ConnectionConfig,
    db: Option<&str>,
    statement: &str,
    elapsed_ms: f64,
    r: &DbResult<(Option<u64>, Option<String>)>,
) {
    state.history.record(NewEntry {
        conn_id: cfg.id.clone(),
        conn_name: cfg.name.clone(),
        kind: cfg.kind,
        database: db.map(str::to_owned),
        statement: statement.to_owned(),
        executed_at: now_ms(),
        elapsed_ms,
        rows: None,
        has_more: false,
        affected: r.as_ref().ok().and_then(|(a, _)| *a),
        error: r.as_ref().err().map(|e| e.message.clone()),
    });
}
