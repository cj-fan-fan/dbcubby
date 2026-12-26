//! MongoDB driver (official `mongodb` crate).
//!
//! A connection object owns one `Client` (the driver's own small pool). The tree uses the
//! metadata connection; each collection / query tab has its own, like the SQL drivers.
//!
//! Documents go to the UI as Extended JSON text (see [`super::document`]); the query tab
//! understands the mongo-shell calls in [`shell`]. A running statement carries a unique
//! `comment`, so "stop" can find it in `$currentOp` and `killOp` it on the server as well as
//! abandoning the request locally. Writes carry it too (1.18.0): MongoDB takes it on them from
//! 4.4 on, and the `mongodb` crate doesn't connect to anything older. A service that only speaks
//! its protocol may refuse a write because of it: then it goes without
//! ([`MongoConnection::marked`]).

pub mod edit;
pub mod shell;

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::TryStreamExt;
use mongodb::action::Action;
use mongodb::bson::{doc, oid::ObjectId, Bson, Document};
use mongodb::options::{ClientOptions, Credential, ReadPreference, SelectionCriteria, ServerAddress, Tls, TlsOptions};
use mongodb::results::CollectionType;
use mongodb::{Client, Cursor};
use serde_json::Value as Json;
use tokio::sync::{Mutex, Notify};

use self::shell::{parse_document, parse_statement, parse_value, Call, ParseError, Statement};
use super::document::{
    CollectionInfo, CollectionKind, DocPage, DocResult, DocResultKind, DocSource, FindRequest,
    StatementCheck,
};
use super::{
    AnyConnection, ConnectParams, DatabaseConnection, DbKind, DocumentConnection, Driver, Running,
};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::store::config::SslMode;
use crate::tls;

pub const DEFAULT_PORT: u16 = 27017;

/// `code` of a rejected user name / password.
pub const AUTH_FAILED_CODE: &str = "AUTH_FAILED";

/// `code` of a write that was told to stop and hadn't ended on the server when waiting for that
/// was given up.
pub const NOT_STOPPED: &str = "NOT_STOPPED";

/// Databases hidden from the tree unless the profile asks for them.
pub const SYSTEM_DATABASES: [&str; 3] = ["admin", "config", "local"];

/// `estimatedDocumentCount` for the tree gives up after this long per collection.
const COUNT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct MongoDriver;

#[async_trait]
impl Driver for MongoDriver {
    fn kind(&self) -> DbKind {
        DbKind::Mongodb
    }

    async fn connect(&self, params: ConnectParams<'_>) -> DbResult<AnyConnection> {
        Ok(AnyConnection::Document(Arc::new(
            MongoConnection::connect(&params).await?,
        )))
    }
}

/// An unfinished `find` / `aggregate` of the query tab, read page by page.
struct OpenCursor {
    cursor: Cursor<Document>,
    /// `advance` already moved to a document that has not been sent yet.
    has_current: bool,
}

pub struct MongoConnection {
    client: Client,
    version: String,
    default_db: Option<String>,
    open: Mutex<Option<OpenCursor>>,
    /// `comment` of the statement now running, for `killOp`.
    running_tag: std::sync::Mutex<Option<String>>,
    running: AtomicBool,
    cancel: Notify,
    /// The statement now running was told to stop.
    stop: AtomicBool,
    /// [`DatabaseConnection::halt`].
    halted: AtomicBool,
    /// The server doesn't know `comment` on writes: they go without from now on.
    unmarked: AtomicBool,
}

/// Splits the password out of a connection string, so it can be stored like any other
/// password and never written into the profile: `mongodb://u:p@h/db` → (`mongodb://u@h/db`,
/// `Some("p")`). The password is percent-decoded.
pub fn split_uri_password(uri: &str) -> (String, Option<String>) {
    let uri = uri.trim();
    let Some(scheme_end) = uri.find("://") else {
        return (uri.to_owned(), None);
    };
    let (scheme, rest) = uri.split_at(scheme_end + 3);
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return (uri.to_owned(), None);
    };
    let userinfo = &authority[..at];
    let Some((user, password)) = userinfo.split_once(':') else {
        return (uri.to_owned(), None);
    };
    let stripped = format!("{scheme}{user}@{}", &rest[at + 1..]);
    (stripped, Some(percent_decode(password)))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(Some(h)), Some(Some(l))) = (
                bytes.get(i + 1).map(|&c| hex(c)),
                bytes.get(i + 2).map(|&c| hex(c)),
            ) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The one host of a `mongodb://` string, for an SSH tunnel: (host, port, `tls=true` given).
/// `mongodb+srv://` and several hosts cannot go through one tunnel.
pub fn tunnel_host(uri: &str) -> DbResult<(String, u16, bool)> {
    let uri = uri.trim();
    let lower = uri.to_ascii_lowercase();
    if lower.starts_with("mongodb+srv://") {
        return Err(
            DbError::config(trs!(DRIVERS_MONGODB_SRV_CONNECTION_STRINGS_ARENT))
                .with_hint(trs!(DRIVERS_SRV_RECORDS_MUST_RESOLVED_OTHER)),
        );
    }
    let Some(rest) = uri.strip_prefix("mongodb://").or_else(|| {
        lower
            .starts_with("mongodb://")
            .then(|| &uri["mongodb://".len()..])
    }) else {
        return Err(DbError::config(trs!(
            DRIVERS_CONNECTION_STRING_MUST_START_MONGODB
        )));
    };
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let hosts = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let list: Vec<&str> = hosts
        .split(',')
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .collect();
    if list.len() > 1 {
        return Err(DbError::config(tr!(
            DRIVERS_SSH_TUNNEL_CAN_REACH_ONLY,
            list_count = list.len()
        ))
        .with_hint(trs!(DRIVERS_KEEP_ONLY_HOST_CONNECT_TUNNEL)));
    }
    let one = list.first().copied().unwrap_or("localhost");
    if one.contains('%') || one.ends_with(".sock") {
        return Err(DbError::config(trs!(DRIVERS_SSH_TUNNEL_CANT_REACH_UNIX)));
    }
    let (host, port) = if let Some(v6) = one.strip_prefix('[') {
        let (h, after) = v6
            .split_once(']')
            .ok_or_else(|| DbError::config(trs!(DRIVERS_IPV6_ADDRESS_CONNECTION_STRING_MISSING)))?;
        (h.to_owned(), after.strip_prefix(':'))
    } else {
        match one.rsplit_once(':') {
            Some((h, p)) => (h.to_owned(), Some(p)),
            None => (one.to_owned(), None),
        }
    };
    let port = match port {
        Some(p) => p
            .parse::<u16>()
            .map_err(|_| DbError::config(tr!(DRIVERS_INVALID_PORT_CONNECTION_STRING_P, p)))?,
        None => DEFAULT_PORT,
    };
    let query = rest.split_once('?').map_or("", |(_, q)| q);
    let tls = query.split('&').any(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        matches!(k.to_ascii_lowercase().as_str(), "tls" | "ssl") && v.eq_ignore_ascii_case("true")
    });
    Ok((host, port, tls))
}

/// Driver TLS options for the TLS tab (TLS on = verify-full, or no verification at all).
fn tls_options(params: &ConnectParams<'_>) -> DbResult<TlsOptions> {
    let settings = params.tls();
    tls::check_files(settings)?;
    let mut t = TlsOptions::default();
    t.allow_invalid_certificates = Some(!settings.mode.verifies_chain());
    t.ca_file_path = settings.files.ca_file.as_ref().map(Into::into);
    // The driver takes certificate and key from one PEM file.
    t.cert_key_file_path = settings
        .files
        .cert_file
        .as_ref()
        .or(settings.files.key_file.as_ref())
        .map(Into::into);
    t.tls_certificate_key_file_password = settings
        .key_passphrase
        .filter(|p| !p.is_empty())
        .map(|p| p.as_bytes().to_vec());
    Ok(t)
}

/// TLS handshake with the first host, done next to the driver's connect: the driver only
/// says "server selection timeout" after the full timeout, this says what is wrong at once.
async fn tls_probe(
    host: String,
    port: u16,
    settings: tls::TlsSettings<'_>,
    timeout: Duration,
) -> DbResult<()> {
    let config = tls::client_config(settings)?;
    let run = async {
        let tcp = crate::net::connect(&host, port)
            .await
            .map_err(|e| DbError::connection(e.to_string()))?;
        tls::connect(tcp, &host, config, settings).await.map(drop)
    };
    match tokio::time::timeout(timeout, run).await {
        Ok(r) => r,
        Err(_) => Ok(()),
    }
}

impl MongoConnection {
    pub async fn connect(params: &ConnectParams<'_>) -> DbResult<Self> {
        let cfg = params.config;
        let timeout = cfg.connect_timeout();
        let uri = cfg.uri.as_deref().map(str::trim).filter(|u| !u.is_empty());
        let tls_on = matches!(
            cfg.ssl_mode,
            Some(SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull)
        );
        let mut opts = match uri {
            Some(uri) => {
                if params.endpoint.is_some() {
                    // Rejects mongodb+srv:// and several hosts before any DNS lookup.
                    tunnel_host(uri)?;
                }
                // A password typed into the string is honoured, but normally it was split out
                // on save and comes from `params.password`.
                let (uri, in_uri) = split_uri_password(uri);
                let mut opts = ClientOptions::parse(&uri).await.map_err(|e| {
                    DbError::connection(trs!(DRIVERS_INVALID_CONNECTION_STRING))
                        .with_detail(map_err(e).message)
                })?;
                if let Some(pw) = params
                    .password
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned)
                    .or(in_uri)
                {
                    if let Some(c) = opts.credential.as_mut() {
                        c.password = Some(pw);
                    }
                }
                opts
            }
            None => {
                let mut opts = ClientOptions::default();
                opts.hosts = vec![ServerAddress::Tcp {
                    host: params.host(),
                    port: Some(cfg.port.unwrap_or(DEFAULT_PORT)),
                }];
                // One host typed in: talk to it, do not discover the rest of a replica set
                // (members often advertise names only reachable inside their network).
                opts.direct_connection = Some(true);
                if let Some(user) = cfg.user.as_deref().filter(|u| !u.trim().is_empty()) {
                    let mut c = Credential::default();
                    c.username = Some(user.to_owned());
                    c.password = params.password.map(str::to_owned);
                    c.source = cfg.auth_source.clone().filter(|s| !s.trim().is_empty());
                    opts.credential = Some(c);
                }
                opts.default_database = cfg.database.clone().filter(|d| !d.trim().is_empty());
                opts
            }
        };
        let target = opts
            .hosts
            .iter()
            .map(|h| h.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let mut probe = None;
        match &params.endpoint {
            Some(ep) => {
                // Through the tunnel: only that one server, never the members it names
                // (they are not reachable from here). TLS, if any, is done by the tunnel.
                opts.hosts = vec![ServerAddress::Tcp {
                    host: ep.host.clone(),
                    port: Some(ep.port),
                }];
                opts.direct_connection = Some(true);
                opts.tls = Some(Tls::Disabled);
            }
            None if tls_on => {
                opts.tls = Some(Tls::Enabled(tls_options(params)?));
                if let Some(ServerAddress::Tcp { host, port }) = opts.hosts.first() {
                    probe = Some((host.clone(), port.unwrap_or(DEFAULT_PORT)));
                }
            }
            None => {}
        }
        opts.app_name.get_or_insert_with(|| app_name().to_owned());
        opts.server_selection_timeout.get_or_insert(timeout);
        opts.connect_timeout.get_or_insert(timeout);
        let default_db = params
            .database
            .map(str::to_owned)
            .or_else(|| opts.default_database.clone())
            .or_else(|| cfg.database.clone())
            .filter(|d| !d.trim().is_empty());

        let client = Client::with_options(opts).map_err(map_err)?;
        let build_info = async {
            client
                .database("admin")
                .run_command(doc! {"buildInfo": 1})
                .await
                .map_err(|e| {
                    let err = map_err(e);
                    let mut c =
                        DbError::connection(tr!(DRIVERS_CANT_CONNECT_MONGODB_TARGET, target));
                    c.detail = Some(match err.detail {
                        Some(d) => tr!(DRIVERS_MESSAGE_D, message = err.message, d),
                        None => err.message,
                    });
                    c.code = err.code;
                    c.hint = err.hint;
                    c
                })
        };
        let info = match probe {
            None => build_info.await?,
            Some((host, port)) => {
                let probe = tls_probe(host, port, params.tls(), timeout);
                tokio::pin!(build_info, probe);
                tokio::select! {
                    r = &mut build_info => r?,
                    Err(e) = &mut probe => {
                        if tls::is_tls_code(e.code.as_deref()) || e.kind == ErrorKind::Config {
                            return Err(e);
                        }
                        build_info.await?
                    }
                }
            }
        };
        let version = format!("MongoDB {}", info.get_str("version").unwrap_or("?"));
        Ok(Self {
            client,
            version,
            default_db,
            open: Mutex::new(None),
            running_tag: std::sync::Mutex::new(None),
            running: AtomicBool::new(false),
            cancel: Notify::new(),
            stop: AtomicBool::new(false),
            halted: AtomicBool::new(false),
            unmarked: AtomicBool::new(false),
        })
    }

    fn coll(&self, db: &str, name: &str) -> mongodb::Collection<Document> {
        self.client.database(db).collection(name)
    }

    /// Runs a parsed statement. Cursors keep the first `max` documents' successors open.
    async fn run(
        &self,
        database: &str,
        stmt: Statement,
        tag: &str,
        max: usize,
    ) -> DbResult<DocResult> {
        let comment = Bson::String(tag.to_owned());
        match stmt {
            Statement::Use(name) => {
                let mut r = DocResult::new(DocResultKind::Message, Vec::new())
                    .with_message(tr!(DRIVERS_SWITCHED_DATABASE_NAME, name));
                r.database = Some(name);
                Ok(r)
            }
            Statement::Show(what) => match what.as_str() {
                "dbs" | "databases" => {
                    let dbs = self
                        .client
                        .list_databases()
                        .authorized_databases(true)
                        .await
                        .map_err(map_err)?;
                    let docs = dbs
                        .into_iter()
                        .map(|d| {
                            doc_text(&doc! {"name": d.name, "sizeOnDisk": d.size_on_disk as i64, "empty": d.empty})
                        })
                        .collect();
                    Ok(DocResult::new(DocResultKind::Documents, docs))
                }
                "collections" | "tables" => {
                    let list = self.collections(database, false).await?;
                    let docs = list
                        .into_iter()
                        .map(|c| doc_text(&doc! {"name": c.name, "type": kind_name(c.kind)}))
                        .collect();
                    Ok(DocResult::new(DocResultKind::Documents, docs))
                }
                other => Err(DbError::unsupported(tr!(
                    DRIVERS_SHOW_OTHER_ISNT_SUPPORTED_CAN,
                    other
                ))),
            },
            Statement::Database { db, call } => {
                let db = db.as_deref().unwrap_or(database);
                self.run_db(db, call, comment).await
            }
            Statement::Collection {
                db,
                collection,
                call,
                chain,
            } => {
                let db = db.as_deref().unwrap_or(database);
                if db.is_empty() {
                    return Err(DbError::config(trs!(
                        DRIVERS_CHOOSE_DATABASE_TOOLBAR_FIRST_RUN
                    )));
                }
                let editable = edit::result_editable(&call.name, &call.args, &chain);
                let mut r = self
                    .run_collection(db, &collection, call, chain, comment, max)
                    .await?;
                if r.kind == DocResultKind::Documents {
                    match editable {
                        Ok(()) => match self.collection_kind(db, &collection).await {
                            Some(CollectionKind::Collection) => {
                                r.source = Some(DocSource {
                                    database: db.to_owned(),
                                    collection,
                                });
                            }
                            Some(CollectionKind::View) => {
                                r.read_only = Some(trs!(DRIVERS_RESULT_VIEW_READ_ONLY).into())
                            }
                            Some(CollectionKind::Timeseries) => {
                                r.read_only =
                                    Some(trs!(DRIVERS_TIME_SERIES_COLLECTIONS_CANT_EDITED).into())
                            }
                            None => {
                                r.read_only = Some(tr!(
                                    DRIVERS_COLLECTION_COLLECTION_DOESNT_EXIST_RESULT,
                                    collection
                                ))
                            }
                        },
                        Err(why) => r.read_only = Some(why),
                    }
                }
                Ok(r)
            }
        }
    }

    /// Sends a write with `comment` as its mark (`send` puts it in), so that it can be stopped on
    /// the server.
    ///
    /// A server that doesn't know that field says so when it reads the command, before it does any
    /// of it. Then the write is sent once more without it, and this connection leaves it out from
    /// then on: nothing can be stopped on such a server. No other error sends anything again.
    async fn marked<T, F>(&self, comment: Bson, send: impl Fn(Option<Bson>) -> F) -> DbResult<T>
    where
        F: IntoFuture<Output = mongodb::error::Result<T>>,
    {
        self.marked_if(comment, send, || async { true }).await
    }

    /// [`marked`](Self::marked), for a write that may be done in part when it fails (several
    /// commands, a pipeline that writes): `untouched` makes sure that nothing is.
    async fn marked_if<T, F, U>(
        &self,
        comment: Bson,
        send: impl Fn(Option<Bson>) -> F,
        untouched: impl FnOnce() -> U,
    ) -> DbResult<T>
    where
        F: IntoFuture<Output = mongodb::error::Result<T>>,
        U: Future<Output = bool>,
    {
        if !self.unmarked.load(Ordering::SeqCst) {
            match send(Some(comment)).await {
                Err(e) if refuses_comment(&e) => {
                    self.unmarked.store(true, Ordering::SeqCst);
                    if !untouched().await {
                        return Err(map_err(e));
                    }
                }
                r => return r.map_err(map_err),
            }
        }
        // The owner may have stopped it meanwhile: then it isn't sent any more.
        if self.stop.load(Ordering::SeqCst) || self.halted.load(Ordering::SeqCst) {
            return Err(stopped_by_hand().not_done());
        }
        send(None).await.map_err(map_err)
    }

    async fn run_db(&self, db: &str, call: Call, comment: Bson) -> DbResult<DocResult> {
        let database = self.client.database(db);
        let value = |d: Document| DocResult::new(DocResultKind::Value, vec![doc_text(&d)]);
        match call.name.as_str() {
            "runCommand" | "adminCommand" => {
                let target = if call.name == "adminCommand" {
                    self.client.database("admin")
                } else {
                    database
                };
                let cmd = match call.args.first() {
                    Some(Json::String(name)) => doc! { name.as_str(): 1 },
                    Some(_) => doc_arg(&call.args, 0, trs!(DRIVERS_COMMAND))?,
                    None => {
                        return Err(DbError::query(tr!(
                            DRIVERS_NAME_NEEDS_COMMAND_DOCUMENT,
                            name = call.name
                        )))
                    }
                };
                // A comment of the owner's own stays as it is.
                if !cmd.keys().next().is_some_and(|k| WRITE_COMMANDS.contains(&k.as_str())) || cmd.contains_key("comment") {
                    return Ok(value(target.run_command(cmd).await.map_err(map_err)?));
                }
                let send = |mark: Option<Bson>| {
                    let mut cmd = cmd.clone();
                    if let Some(c) = mark {
                        cmd.insert("comment", c);
                    }
                    target.run_command(cmd)
                };
                let Some(read) = reading_only(&cmd) else {
                    return Ok(value(self.marked(comment, send).await?));
                };
                // Its error may come from the middle of the work and quote the owner's data. A
                // server that doesn't know the field refuses the harmless command as well.
                let refused = || async {
                    let refused = target.run_command(read).await.is_err_and(|e| refuses_comment(&e));
                    self.unmarked.store(refused, Ordering::SeqCst);
                    refused
                };
                Ok(value(self.marked_if(comment, send, refused).await?))
            }
            "getCollectionNames" => {
                let names: Vec<Bson> = self
                    .collections(db, false)
                    .await?
                    .into_iter()
                    .map(|c| Bson::String(c.name))
                    .collect();
                Ok(DocResult::new(
                    DocResultKind::Value,
                    vec![bson_text(&Bson::Array(names))],
                ))
            }
            "stats" => Ok(value(
                database
                    .run_command(doc! {"dbStats": 1})
                    .await
                    .map_err(map_err)?,
            )),
            "getName" => Ok(DocResult::new(
                DocResultKind::Value,
                vec![bson_text(&Bson::String(db.to_owned()))],
            )),
            "createCollection" => {
                let name = str_arg(&call.args, 0, trs!(DRIVERS_COLLECTION_NAME))?;
                database.create_collection(&name).await.map_err(map_err)?;
                Ok(DocResult::new(DocResultKind::Message, Vec::new())
                    .with_message(tr!(DRIVERS_CREATED_COLLECTION_NAME, name)))
            }
            "dropDatabase" => {
                database.drop().await.map_err(map_err)?;
                Ok(DocResult::new(DocResultKind::Message, Vec::new())
                    .with_message(tr!(DRIVERS_DROPPED_DATABASE_DB, db)))
            }
            other => Err(DbError::unsupported(tr!(
                DRIVERS_DB_OTHER_ISNT_SUPPORTED_CAN,
                other
            ))),
        }
    }

    async fn run_collection(
        &self,
        db: &str,
        name: &str,
        call: Call,
        chain: Vec<Call>,
        comment: Bson,
        max: usize,
    ) -> DbResult<DocResult> {
        let coll = self.coll(db, name);
        let args = &call.args;
        let write = |d: Document, message: String| {
            DocResult::new(DocResultKind::Write, vec![doc_text(&d)]).with_message(message)
        };
        let no_chain = |chain: &[Call]| -> DbResult<()> {
            match chain
                .iter()
                .find(|c| !matches!(c.name.as_str(), "toArray" | "pretty"))
            {
                Some(c) => Err(DbError::unsupported(tr!(
                    DRIVERS_NAME2_CANT_FOLLOW_NAME,
                    name = call.name,
                    next = c.name
                ))),
                None => Ok(()),
            }
        };
        match call.name.as_str() {
            "find" => {
                let filter = doc_arg(args, 0, trs!(DRIVERS_FILTER))?;
                let mut action = coll.find(filter.clone()).comment(comment.clone());
                if args.len() > 1 {
                    action = action.projection(doc_arg(args, 1, trs!(DRIVERS_PROJECTION))?);
                }
                let mut count = false;
                let mut explain = false;
                let mut find_cmd = doc! {"find": name, "filter": filter};
                for c in &chain {
                    match c.name.as_str() {
                        "sort" => {
                            let d = doc_arg(&c.args, 0, trs!(DRIVERS_SORT))?;
                            find_cmd.insert("sort", d.clone());
                            action = action.sort(d);
                        }
                        "limit" => {
                            let n = int_arg(&c.args, 0, "limit")?;
                            find_cmd.insert("limit", n);
                            action = action.limit(n);
                        }
                        "skip" => {
                            let n = int_arg(&c.args, 0, "skip")?.max(0);
                            find_cmd.insert("skip", n);
                            action = action.skip(n as u64);
                        }
                        "projection" | "project" => {
                            let d = doc_arg(&c.args, 0, trs!(DRIVERS_PROJECTION))?;
                            find_cmd.insert("projection", d.clone());
                            action = action.projection(d);
                        }
                        "maxTimeMS" => {
                            let n = int_arg(&c.args, 0, "maxTimeMS")?.max(0);
                            action = action.max_time(Duration::from_millis(n as u64));
                        }
                        "hint" => {
                            let hint = match c.args.first() {
                                Some(Json::String(s)) => mongodb::options::Hint::Name(s.clone()),
                                _ => mongodb::options::Hint::Keys(doc_arg(&c.args, 0, "hint")?),
                            };
                            action = action.hint(hint);
                        }
                        "collation" => {
                            let d = doc_arg(&c.args, 0, "collation")?;
                            let collation = mongodb::bson::from_document(d)
                                .map_err(|e| DbError::query(tr!(DRIVERS_INVALID_COLLATION_E, e)))?;
                            action = action.collation(collation);
                        }
                        "batchSize" => {
                            let n = int_arg(&c.args, 0, "batchSize")?.clamp(1, u32::MAX as i64);
                            action = action.batch_size(n as u32);
                        }
                        "count" | "itcount" | "size" => count = true,
                        "explain" => explain = true,
                        "toArray" | "pretty" => {}
                        other => {
                            return Err(DbError::unsupported(tr!(
                                DRIVERS_OTHER_ISNT_SUPPORTED_AFTER_FIND,
                                other
                            )))
                        }
                    }
                }
                if explain {
                    let r = self
                        .client
                        .database(db)
                        .run_command(doc! {"explain": find_cmd, "verbosity": "queryPlanner"})
                        .await
                        .map_err(map_err)?;
                    return Ok(DocResult::new(DocResultKind::Value, vec![doc_text(&r)]));
                }
                if count {
                    let n = coll
                        .count_documents(doc_arg(args, 0, trs!(DRIVERS_FILTER))?)
                        .comment(comment)
                        .await
                        .map_err(map_err)?;
                    return Ok(count_result(n));
                }
                let cursor = action.await.map_err(map_err)?;
                self.first_page(cursor, max).await
            }
            "findOne" => {
                no_chain(&chain)?;
                let mut action = coll
                    .find_one(doc_arg(args, 0, trs!(DRIVERS_FILTER))?)
                    .comment(comment);
                if args.len() > 1 {
                    action = action.projection(doc_arg(args, 1, trs!(DRIVERS_PROJECTION))?);
                }
                let found = action.await.map_err(map_err)?;
                Ok(DocResult::new(
                    DocResultKind::Documents,
                    found.iter().map(doc_text).collect(),
                ))
            }
            "aggregate" => {
                no_chain(&chain)?;
                // aggregate([stages], {options}) or the old aggregate(stage, stage, …).
                let (stages, options) = match args.first() {
                    Some(Json::Array(_)) => (
                        array_of_docs(args, 0, trs!(DRIVERS_PIPELINE))?,
                        if args.len() > 1 {
                            Some(doc_arg(args, 1, trs!(DRIVERS_OPTIONS))?)
                        } else {
                            None
                        },
                    ),
                    Some(_) => (
                        (0..args.len())
                            .map(|i| doc_arg(args, i, trs!(DRIVERS_PIPELINE_STAGE)))
                            .collect::<DbResult<Vec<_>>>()?,
                        None,
                    ),
                    None => (Vec::new(), None),
                };
                let mut action = coll.aggregate(stages).comment(comment);
                if let Some(o) = options {
                    if let Ok(b) = o.get_bool("allowDiskUse") {
                        action = action.allow_disk_use(b);
                    }
                    if let Some(ms) = o
                        .get("maxTimeMS")
                        .and_then(Bson::as_i64)
                        .or_else(|| o.get("maxTimeMS").and_then(Bson::as_i32).map(i64::from))
                    {
                        action = action.max_time(Duration::from_millis(ms.max(0) as u64));
                    }
                }
                let cursor = action.await.map_err(map_err)?;
                self.first_page(cursor, max).await
            }
            "countDocuments" | "count" => {
                no_chain(&chain)?;
                let n = coll
                    .count_documents(doc_arg(args, 0, trs!(DRIVERS_FILTER))?)
                    .comment(comment)
                    .await
                    .map_err(map_err)?;
                Ok(count_result(n))
            }
            "estimatedDocumentCount" => {
                no_chain(&chain)?;
                let n = coll.estimated_document_count().await.map_err(map_err)?;
                Ok(count_result(n))
            }
            "distinct" => {
                no_chain(&chain)?;
                let field = str_arg(args, 0, trs!(DRIVERS_FIELD_NAME))?;
                let filter = doc_arg(args, 1, trs!(DRIVERS_FILTER))?;
                let values = coll
                    .distinct(&field, filter)
                    .comment(comment)
                    .await
                    .map_err(map_err)?;
                let n = values.len();
                Ok(
                    DocResult::new(DocResultKind::Value, vec![bson_text(&Bson::Array(values))])
                        .with_message(tr!(DRIVERS_N_DISTINCT_VALUES, n)),
                )
            }
            "insertOne" | "insert" => {
                no_chain(&chain)?;
                if call.name == "insert" && matches!(args.first(), Some(Json::Array(_))) {
                    return self.insert_many(&coll, args, comment).await;
                }
                let d = doc_arg(args, 0, trs!(DRIVERS_DOCUMENT))?;
                let r = self.marked(comment, |c| coll.insert_one(&d).optional(c, |a, c| a.comment(c))).await?;
                Ok(write(
                    doc! {"acknowledged": true, "insertedId": r.inserted_id},
                    trs!(DRIVERS_INSERTED_1_DOCUMENT).into(),
                ))
            }
            "insertMany" => {
                no_chain(&chain)?;
                self.insert_many(&coll, args, comment).await
            }
            "updateOne" | "updateMany" | "replaceOne" => {
                no_chain(&chain)?;
                let filter = doc_arg(args, 0, trs!(DRIVERS_FILTER))?;
                let options = if args.len() > 2 {
                    doc_arg(args, 2, trs!(DRIVERS_OPTIONS))?
                } else {
                    Document::new()
                };
                let upsert = options.get_bool("upsert").unwrap_or(false);
                let r = if call.name == "replaceOne" {
                    let new = doc_arg(args, 1, trs!(DRIVERS_NEW_DOCUMENT))?;
                    let send = |c| {
                        coll.replace_one(filter.clone(), &new)
                            .upsert(upsert)
                            .optional(c, |a, c| a.comment(c))
                    };
                    self.marked(comment, send).await?
                } else {
                    let update: mongodb::options::UpdateModifications = match args.get(1) {
                        Some(Json::Array(_)) => {
                            array_of_docs(args, 1, trs!(DRIVERS_UPDATE_PIPELINE))?.into()
                        }
                        _ => doc_arg(args, 1, trs!(DRIVERS_UPDATE))?.into(),
                    };
                    let array_filters = match options.get_array("arrayFilters") {
                        Ok(list) => Some(
                            list.iter()
                                .filter_map(|b| b.as_document().cloned())
                                .collect::<Vec<_>>(),
                        ),
                        Err(_) => None,
                    };
                    let send = |c| {
                        let (filter, update) = (filter.clone(), update.clone());
                        match call.name.as_str() {
                            "updateOne" => coll.update_one(filter, update),
                            _ => coll.update_many(filter, update),
                        }
                        .upsert(upsert)
                        .optional(array_filters.clone(), |a, f| a.array_filters(f))
                        .optional(c, |a, c| a.comment(c))
                    };
                    self.marked(comment, send).await?
                };
                let mut d = doc! {
                    "acknowledged": true,
                    "matchedCount": r.matched_count as i64,
                    "modifiedCount": r.modified_count as i64,
                };
                let mut message = tr!(
                    DRIVERS_MATCHED_MATCHED_COUNT_MODIFIED_MODIFIED,
                    matched_count = r.matched_count,
                    modified_count = r.modified_count
                );
                if let Some(id) = r.upserted_id {
                    d.insert("upsertedId", id);
                    message.push_str(trs!(DRIVERS_INSERTED_1));
                }
                Ok(write(d, message))
            }
            "deleteOne" | "deleteMany" | "remove" => {
                no_chain(&chain)?;
                let filter = doc_arg(args, 0, trs!(DRIVERS_FILTER))?;
                let send = |c| {
                    match call.name.as_str() {
                        "deleteOne" => coll.delete_one(filter.clone()),
                        _ => coll.delete_many(filter.clone()),
                    }
                    .optional(c, |a, c| a.comment(c))
                };
                let r = self.marked(comment, send).await?;
                Ok(write(
                    doc! {"acknowledged": true, "deletedCount": r.deleted_count as i64},
                    tr!(
                        DRIVERS_DELETED_DELETED_COUNT_DOCUMENTS,
                        deleted_count = r.deleted_count
                    ),
                ))
            }
            "getIndexes" | "indexes" => {
                no_chain(&chain)?;
                let list: Vec<_> = coll
                    .list_indexes()
                    .await
                    .map_err(map_err)?
                    .try_collect()
                    .await
                    .map_err(map_err)?;
                let docs = list
                    .into_iter()
                    .map(|m| {
                        let mut d = doc! {"key": m.keys};
                        if let Some(o) = m.options {
                            if let Ok(Bson::Document(od)) = mongodb::bson::to_bson(&o) {
                                d.extend(od);
                            }
                        }
                        doc_text(&d)
                    })
                    .collect();
                Ok(DocResult::new(DocResultKind::Documents, docs))
            }
            "createIndex" => {
                no_chain(&chain)?;
                let keys = doc_arg(args, 0, trs!(DRIVERS_INDEX_KEYS))?;
                let mut model = mongodb::IndexModel::builder().keys(keys).build();
                if args.len() > 1 {
                    let o = doc_arg(args, 1, trs!(DRIVERS_INDEX_OPTIONS))?;
                    let options: mongodb::options::IndexOptions =
                        mongodb::bson::from_document(o)
                            .map_err(|e| DbError::query(tr!(DRIVERS_INVALID_INDEX_OPTIONS_E, e)))?;
                    model.options = Some(options);
                }
                let send = |c| coll.create_index(model.clone()).optional(c, |a, c| a.comment(c));
                let r = self.marked(comment, send).await?;
                Ok(write(
                    doc! {"name": r.index_name.clone()},
                    tr!(DRIVERS_CREATED_INDEX_INDEX_NAME, index_name = r.index_name),
                ))
            }
            "drop" => {
                no_chain(&chain)?;
                coll.drop().await.map_err(map_err)?;
                Ok(DocResult::new(DocResultKind::Message, Vec::new())
                    .with_message(tr!(DRIVERS_DROPPED_COLLECTION_NAME, name)))
            }
            other => Err(DbError::unsupported(tr!(
                DRIVERS_OTHER_ISNT_SUPPORTED_SUPPORTED_FIND,
                other
            ))),
        }
    }

    async fn insert_many(
        &self,
        coll: &mongodb::Collection<Document>,
        args: &[Json],
        comment: Bson,
    ) -> DbResult<DocResult> {
        let mut docs = array_of_docs(args, 0, trs!(DRIVERS_ARRAY_DOCUMENTS))?;
        let Some(first) = docs.first_mut() else {
            return Err(DbError::query(trs!(
                DRIVERS_INSERTMANY_NEEDS_LEAST_ONE_DOCUMENT
            )));
        };
        // The driver would give it one as well.
        let id = match first.get("_id") {
            Some(id) => id.clone(),
            None => {
                let id = Bson::ObjectId(ObjectId::new());
                let mut d = doc! {"_id": id.clone()};
                d.extend(std::mem::take(first));
                *first = d;
                id
            }
        };
        // Many documents go in several commands, and an error of a later one doesn't say what the
        // ones before it did. They go in in this order: without the first, none is in.
        let none_in = || async {
            let on_primary = SelectionCriteria::ReadPreference(ReadPreference::Primary);
            matches!(coll.count_documents(doc! {"_id": id}).selection_criteria(on_primary).await, Ok(0))
        };
        let send = |c| coll.insert_many(&docs).optional(c, |a, c| a.comment(c));
        let r = self.marked_if(comment, send, none_in).await?;
        let mut ids: Vec<(usize, Bson)> = r.inserted_ids.into_iter().collect();
        ids.sort_by_key(|(i, _)| *i);
        let n = ids.len();
        let ids: Vec<Bson> = ids.into_iter().map(|(_, id)| id).collect();
        Ok(DocResult::new(
            DocResultKind::Write,
            vec![doc_text(&doc! {"acknowledged": true, "insertedIds": ids})],
        )
        .with_message(tr!(DRIVERS_INSERTED_N_DOCUMENTS, n)))
    }

    /// Stops the write `run` on the server and waits for its end there: MongoDB takes nothing
    /// back, so whoever looks at the data next should find what stays. Its own answer when it
    /// was done before the stop arrived; [`NOT_STOPPED`] when the server didn't end it in time,
    /// or the connection went meanwhile.
    async fn stop_write(&self, mut run: Pin<&mut (impl Future<Output = DbResult<DocResult>> + Send)>, tag: &str) -> DbResult<DocResult> {
        const IN_TIME: Duration = Duration::from_secs(4);
        let stop = async {
            loop {
                kill_ops(&self.client, tag).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        tokio::select! {
            biased;
            r = &mut run => match r {
                Err(e) if e.code.as_deref().is_some_and(|c| c.starts_with(INTERRUPTED)) => Err(stopped_by_hand()),
                // The server stopped answering, or the network went: nobody heard it end the
                // write, and MongoDB goes on with one whose client is gone. Not "stopped" (the
                // driver gives up on a server that doesn't answer before the wait above is
                // over). Still a connection error, as for an AI tool.
                Err(e) if e.kind == ErrorKind::Connection => Err(e.with_hint(trs!(DRIVERS_MAY_STILL_GO_ON)).with_code(NOT_STOPPED)),
                r => r,
            },
            _ = stop => unreachable!("it goes on until dropped"),
            _ = tokio::time::sleep(IN_TIME) => Err(DbError::query(trs!(DRIVERS_NOT_STOPPED_IN_TIME))
                .with_hint(trs!(DRIVERS_MAY_STILL_GO_ON))
                .with_code(NOT_STOPPED)),
        }
    }

    async fn first_page(&self, cursor: Cursor<Document>, max: usize) -> DbResult<DocResult> {
        let mut open = OpenCursor {
            cursor,
            has_current: false,
        };
        let (docs, more) = next_page(&mut open, max).await?;
        *self.open.lock().await = more.then_some(open);
        let mut r = DocResult::new(DocResultKind::Documents, docs);
        r.has_more = more;
        Ok(r)
    }

    /// Kind of one collection; `None` when it does not exist (or cannot be listed).
    async fn collection_kind(&self, db: &str, name: &str) -> Option<CollectionKind> {
        let specs: Vec<_> = self
            .client
            .database(db)
            .list_collections()
            .filter(doc! {"name": name})
            .authorized_collections(true)
            .await
            .ok()?
            .try_collect()
            .await
            .ok()?;
        specs.into_iter().next().map(|s| match s.collection_type {
            CollectionType::View => CollectionKind::View,
            CollectionType::Timeseries => CollectionKind::Timeseries,
            _ => CollectionKind::Collection,
        })
    }

    async fn collections(&self, db: &str, counts: bool) -> DbResult<Vec<CollectionInfo>> {
        let database = self.client.database(db);
        let specs: Vec<_> = database
            .list_collections()
            .authorized_collections(true)
            .await
            .map_err(map_err)?
            .try_collect()
            .await
            .map_err(map_err)?;
        let mut list: Vec<CollectionInfo> = specs
            .into_iter()
            .map(|s| CollectionInfo {
                kind: match s.collection_type {
                    CollectionType::View => CollectionKind::View,
                    CollectionType::Timeseries => CollectionKind::Timeseries,
                    _ => CollectionKind::Collection,
                },
                name: s.name,
                count: None,
            })
            .collect();
        list.sort_by(|a, b| {
            (a.kind == CollectionKind::View, &a.name)
                .cmp(&(b.kind == CollectionKind::View, &b.name))
        });
        if counts {
            let futures = list.iter().map(|c| {
                let coll = database.collection::<Document>(&c.name);
                let view = c.kind == CollectionKind::View;
                async move {
                    if view {
                        return None;
                    }
                    tokio::time::timeout(COUNT_TIMEOUT, coll.estimated_document_count())
                        .await
                        .ok()
                        .and_then(Result::ok)
                }
            });
            let counts = futures_util::future::join_all(futures).await;
            for (c, n) in list.iter_mut().zip(counts) {
                c.count = n;
            }
        }
        Ok(list)
    }
}

/// `appName` of this process's clients ("DBCubby 3fa9"): the server status page tells the
/// app's own operations from those of the same app on another Mac by it.
pub fn app_name() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        format!(
            "DBCubby {}",
            &uuid::Uuid::new_v4().simple().to_string()[..4]
        )
    })
}

#[async_trait]
impl DatabaseConnection for MongoConnection {
    async fn server_version(&self) -> DbResult<String> {
        Ok(self.version.clone())
    }

    async fn ping(&self) -> DbResult<()> {
        self.client
            .database("admin")
            .run_command(doc! {"ping": 1})
            .await
            .map(|_| ())
            .map_err(map_err)
    }

    async fn list_databases(&self) -> DbResult<Vec<String>> {
        match self
            .client
            .list_database_names()
            .authorized_databases(true)
            .await
        {
            Ok(mut names) => {
                if let Some(d) = &self.default_db {
                    if !names.contains(d) {
                        names.push(d.clone());
                    }
                }
                names.sort();
                Ok(names)
            }
            // A user limited to one database may not list them; show the one it can use.
            Err(e) => match &self.default_db {
                Some(d) => Ok(vec![d.clone()]),
                None => Err(map_err(e)),
            },
        }
    }

    async fn close(&self) -> DbResult<()> {
        *self.open.lock().await = None;
        self.client.clone().shutdown().immediate(true).await;
        Ok(())
    }

    fn halt(&self) {
        self.halted.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl DocumentConnection for MongoConnection {
    fn mongo_client(&self) -> Option<Client> {
        Some(self.client.clone())
    }

    async fn list_collections(
        &self,
        database: &str,
        counts: bool,
    ) -> DbResult<Vec<CollectionInfo>> {
        self.collections(database, counts).await
    }

    async fn find(&self, req: &FindRequest) -> DbResult<DocPage> {
        let filter = parse_document(req.filter.as_deref().unwrap_or(""), trs!(DRIVERS_FILTER_ARG))
            .map_err(parse_err)?;
        let sort = parse_document(req.sort.as_deref().unwrap_or(""), trs!(DRIVERS_SORT))
            .map_err(parse_err)?;
        let projection = parse_document(
            req.projection.as_deref().unwrap_or(""),
            trs!(DRIVERS_PROJECTION),
        )
        .map_err(parse_err)?;
        let limit = req.limit.clamp(1, 10_000) as usize;
        let coll = self.coll(&req.database, &req.collection);
        let mut action = coll
            .find(filter)
            .skip(req.skip)
            // One extra to know whether a next page exists.
            .limit(limit as i64 + 1);
        if !sort.is_empty() {
            action = action.sort(sort);
        }
        if !projection.is_empty() {
            action = action.projection(projection);
        }
        let docs: Vec<Document> = action
            .await
            .map_err(map_err)?
            .try_collect()
            .await
            .map_err(map_err)?;
        let has_more = docs.len() > limit;
        let read_only = match req
            .projection
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            Some(p) => match shell::parse_json_value(p) {
                Ok(Json::Object(m)) => edit::plain_projection(&m).err(),
                _ => Some(trs!(DRIVERS_PROJECTION_ISNT_DOCUMENT_SO_RESULT).into()),
            },
            None => None,
        };
        Ok(DocPage {
            docs: docs.iter().take(limit).map(doc_text).collect(),
            has_more,
            elapsed_ms: 0.0,
            read_only,
        })
    }

    async fn count(&self, database: &str, collection: &str, filter: Option<&str>) -> DbResult<u64> {
        let filter =
            parse_document(filter.unwrap_or(""), trs!(DRIVERS_FILTER_ARG)).map_err(parse_err)?;
        let coll = self.coll(database, collection);
        if filter.is_empty() {
            // Views do not support the fast count.
            if let Ok(n) = coll.estimated_document_count().await {
                return Ok(n);
            }
        }
        coll.count_documents(filter).await.map_err(map_err)
    }

    async fn insert(&self, database: &str, collection: &str, doc: &str) -> DbResult<String> {
        let d = parse_document(doc, trs!(DRIVERS_DOCUMENT)).map_err(parse_err)?;
        let r = self
            .coll(database, collection)
            .insert_one(d)
            .await
            .map_err(map_err)?;
        Ok(bson_text(&r.inserted_id))
    }

    async fn replace(
        &self,
        database: &str,
        collection: &str,
        id: &str,
        doc: &str,
    ) -> DbResult<u64> {
        let id = parse_value(id).map_err(parse_err)?;
        let d = parse_document(doc, trs!(DRIVERS_DOCUMENT)).map_err(parse_err)?;
        let r = self
            .coll(database, collection)
            .replace_one(doc! {"_id": id}, d)
            .await
            .map_err(map_err)?;
        if r.matched_count == 0 {
            return Err(DbError::query(trs!(DRIVERS_DOCUMENT_WASNT_FOUND_MAY_HAVE)));
        }
        Ok(r.modified_count)
    }

    async fn delete(&self, database: &str, collection: &str, id: &str) -> DbResult<u64> {
        let id = parse_value(id).map_err(parse_err)?;
        let r = self
            .coll(database, collection)
            .delete_one(doc! {"_id": id})
            .await
            .map_err(map_err)?;
        Ok(r.deleted_count)
    }

    async fn execute(
        &self,
        database: &str,
        statement: &str,
        max_docs: usize,
    ) -> DbResult<DocResult> {
        let stmt = parse_statement(statement).map_err(parse_err)?;
        // A new statement abandons the previous cursor.
        *self.open.lock().await = None;
        let tag = format!("db-client {}", uuid::Uuid::new_v4());
        *self.running_tag.lock().unwrap_or_else(|e| e.into_inner()) = Some(tag.clone());
        self.stop.store(false, Ordering::SeqCst);
        let _running = Running::start(&self.running);
        let writes = check_statement(statement).is_ok_and(|c| c.write);
        let result = {
            let run = self.run(database, stmt, &tag, max_docs.max(1));
            tokio::pin!(run);
            tokio::select! {
                r = &mut run => r,
                _ = self.cancel.notified() => match writes {
                    true => self.stop_write(run, &tag).await,
                    false => Err(stopped_by_hand()),
                }
            }
        };
        *self.running_tag.lock().unwrap_or_else(|e| e.into_inner()) = None;
        result
    }

    async fn fetch_more(&self, max_docs: usize) -> DbResult<DocResult> {
        let mut open = self.open.lock().await;
        let Some(cursor) = open.as_mut() else {
            return Err(DbError::query(trs!(DRIVERS_THERE_NO_MORE_RESULTS_READ)));
        };
        let _running = Running::start(&self.running);
        let (docs, more) = next_page(cursor, max_docs.max(1)).await?;
        if !more {
            *open = None;
        }
        let mut r = DocResult::new(DocResultKind::Documents, docs);
        r.has_more = more;
        Ok(r)
    }

    async fn explain(
        &self,
        database: &str,
        statement: &str,
        execution: bool,
        max_time_ms: Option<u64>,
    ) -> DbResult<String> {
        let stmt = parse_statement(statement).map_err(parse_err)?;
        let Statement::Collection {
            db,
            collection,
            call,
            chain,
        } = stmt
        else {
            return Err(not_explainable());
        };
        let db = db.as_deref().unwrap_or(database).to_owned();
        if db.is_empty() {
            return Err(DbError::config(trs!(
                DRIVERS_CHOOSE_DATABASE_TOOLBAR_FIRST_RUN
            )));
        }
        let tag = format!("db-client {}", uuid::Uuid::new_v4());
        let mut cmd = explain_command(&collection, &call, &chain, execution)?;
        cmd.insert("comment", tag.clone());
        if let Some(ms) = max_time_ms {
            cmd.insert("maxTimeMS", ms.min(i64::MAX as u64) as i64);
        }
        let verbosity = if execution {
            "executionStats"
        } else {
            "queryPlanner"
        };
        *self.running_tag.lock().unwrap_or_else(|e| e.into_inner()) = Some(tag);
        let _running = Running::start(&self.running);
        let target = self.client.database(&db);
        let result = tokio::select! {
            r = target.run_command(doc! {"explain": cmd, "verbosity": verbosity}) => r.map_err(map_err),
            _ = self.cancel.notified() => Err(stopped_by_hand()),
        };
        *self.running_tag.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let d = result?;
        serde_json::to_string(&Bson::Document(d).into_relaxed_extjson())
            .map_err(|e| DbError::internal(tr!(DRIVERS_COULDNT_READ_PLAN_E, e)))
    }

    async fn cancel(&self) -> DbResult<bool> {
        if !self.running.load(Ordering::SeqCst) {
            return Ok(false);
        }
        self.stop.store(true, Ordering::SeqCst);
        self.cancel.notify_waiters();
        let tag = self
            .running_tag
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(tag) = tag {
            // Stop it on the server too; abandoning the request alone leaves it running.
            let client = self.client.clone();
            crate::i18n::spawn(async move { kill_ops(&client, &tag).await });
        }
        Ok(true)
    }
}

/// What the server says of an operation ended by `killOp`.
const INTERRUPTED: &str = "11601";

/// Commands of `runCommand` that may change many documents: marked as well.
const WRITE_COMMANDS: [&str; 10] = [
    "insert", "update", "delete", "findAndModify", "findandmodify", "aggregate", "createIndexes", "bulkWrite", "mapReduce", "mapreduce",
];

/// For the commands that fail as a whole with part of the work done (`$merge`, `$out`,
/// `mapReduce`), and for `findAndModify`, whose error MongoDB 4.4 gives as it is, quoting the
/// document it failed on: the same command with a comment, changing nothing (reading at most one
/// document; removing the one document of none), of a collection with a random name that isn't
/// there. Not the command's own: on MongoDB 4.4 a view's first document can fail the same way and
/// quote the same words. A server that doesn't know the field refuses it while it reads the
/// command, before it looks for the collection (MongoDB 4.4 to 8 do for a field they don't know).
fn reading_only(cmd: &Document) -> Option<Document> {
    let mut read = cmd.clone();
    let name = cmd.keys().next()?.to_owned();
    if name.eq_ignore_ascii_case("findAndModify") {
        let nowhere = format!("__dbc_comment_{}", uuid::Uuid::new_v4().simple());
        return Some(doc! {name: nowhere, "query": {"_id": {"$in": []}}, "remove": true, "comment": "?"});
    }
    if matches!(cmd.get(&name), Some(Bson::String(_))) {
        read.insert(name.clone(), format!("__dbc_comment_{}", uuid::Uuid::new_v4().simple()));
    }
    match name.as_str() {
        "aggregate" => read.insert("pipeline", vec![doc! {"$limit": 1}]),
        "mapReduce" | "mapreduce" => {
            read.insert("query", doc! {"_id": {"$in": []}});
            read.insert("out", doc! {"inline": 1})
        }
        _ => return None,
    };
    read.insert("comment", "?");
    Some(read)
}

/// Whether the server refused a command because it doesn't know the field `comment` of it (not
/// one of the owner's documents, which are quoted with their path: `update.updates.comment`). It
/// says so while it reads the command, so nothing of the command was done.
///
/// An error from the middle of the work may have the same words in it, out of the owner's data:
/// `E11000 … dup key: { comment: "unknown field" }`. MongoDB 5 and later put `:: caused by ::`
/// before what went wrong there; 4.4 doesn't for a pipeline ([`reading_only`]).
fn refuses_comment(e: &mongodb::error::Error) -> bool {
    let mongodb::error::ErrorKind::Command(c) = &*e.kind else {
        return false;
    };
    let text = c.message.to_lowercase();
    if c.code == 11000 || text.contains(":: caused by ::") {
        return false;
    }
    let its_own = |w: &str| w == "comment" || w.strip_suffix(".comment").is_some_and(|cmd| WRITE_COMMANDS.iter().any(|k| k.eq_ignore_ascii_case(cmd)));
    let names_it = text.split(|c: char| !c.is_alphanumeric() && !"._$".contains(c)).any(|w| its_own(w.trim_end_matches('.')));
    let unknown = ["unknown", "unrecognized", "not recognized", "unsupported", "not supported", "not implemented", "invalid field"];
    names_it && text.contains("field") && unknown.iter().any(|w| text.contains(w))
}

fn stopped_by_hand() -> DbError {
    DbError::query(trs!(DRIVERS_RUN_WAS_STOPPED_HAND)).with_code("CANCELLED")
}

fn not_explainable() -> DbError {
    DbError::query(trs!(DRIVERS_ONLY_FIND_FINDONE_AGGREGATE_HAVE))
        .with_hint(trs!(DRIVERS_PUT_CURSOR_DB_COLLECTION_FIND))
}

/// The command `explain` wraps for a `find` / `findOne` / `aggregate` call and its chain.
/// `execution`: the query will really run, so pipelines that write (`$out`, `$merge`) are
/// refused.
fn explain_command(
    collection: &str,
    call: &Call,
    chain: &[Call],
    execution: bool,
) -> DbResult<Document> {
    let args = &call.args;
    match call.name.as_str() {
        "find" | "findOne" => {
            let mut cmd =
                doc! {"find": collection, "filter": doc_arg(args, 0, trs!(DRIVERS_FILTER))?};
            if args.len() > 1 {
                cmd.insert("projection", doc_arg(args, 1, trs!(DRIVERS_PROJECTION))?);
            }
            if call.name == "findOne" {
                cmd.insert("limit", 1i64);
                cmd.insert("singleBatch", true);
            }
            for c in chain {
                match c.name.as_str() {
                    "sort" => {
                        cmd.insert("sort", doc_arg(&c.args, 0, trs!(DRIVERS_SORT))?);
                    }
                    "limit" => {
                        cmd.insert("limit", int_arg(&c.args, 0, "limit")?);
                    }
                    "skip" => {
                        cmd.insert("skip", int_arg(&c.args, 0, "skip")?.max(0));
                    }
                    "projection" | "project" => {
                        cmd.insert("projection", doc_arg(&c.args, 0, trs!(DRIVERS_PROJECTION))?);
                    }
                    "hint" => {
                        let hint = match c.args.first() {
                            Some(Json::String(s)) => Bson::String(s.clone()),
                            _ => Bson::Document(doc_arg(&c.args, 0, "hint")?),
                        };
                        cmd.insert("hint", hint);
                    }
                    "collation" => {
                        cmd.insert("collation", doc_arg(&c.args, 0, "collation")?);
                    }
                    "maxTimeMS" | "batchSize" | "explain" | "toArray" | "pretty" => {}
                    "count" | "itcount" | "size" => {
                        return Err(DbError::unsupported(trs!(
                            DRIVERS_PLANS_COUNT_ARENT_SUPPORTED_YET
                        )))
                    }
                    other => {
                        return Err(DbError::unsupported(tr!(
                            DRIVERS_OTHER_AFTER_FIND_CANT_USED,
                            other
                        )))
                    }
                }
            }
            Ok(cmd)
        }
        "aggregate" => {
            if let Some(c) = chain
                .iter()
                .find(|c| !matches!(c.name.as_str(), "toArray" | "pretty" | "explain"))
            {
                return Err(DbError::unsupported(tr!(
                    DRIVERS_NAME_CANT_FOLLOW_AGGREGATE,
                    name = c.name
                )));
            }
            let (stages, options) = match args.first() {
                Some(Json::Array(_)) => (
                    array_of_docs(args, 0, trs!(DRIVERS_PIPELINE))?,
                    if args.len() > 1 {
                        Some(doc_arg(args, 1, trs!(DRIVERS_OPTIONS))?)
                    } else {
                        None
                    },
                ),
                Some(_) => (
                    (0..args.len())
                        .map(|i| doc_arg(args, i, trs!(DRIVERS_PIPELINE_STAGE)))
                        .collect::<DbResult<Vec<_>>>()?,
                    None,
                ),
                None => (Vec::new(), None),
            };
            if execution
                && stages
                    .iter()
                    .any(|s| s.contains_key("$out") || s.contains_key("$merge"))
            {
                return Err(
                    DbError::query(trs!(DRIVERS_PIPELINE_WRITES_COLLECTION_OUT_MERGE))
                        .with_code("EXPLAIN_WRITES")
                        .with_hint(trs!(DRIVERS_MONGODB_CANT_ROLL_BACK_ACTUAL)),
                );
            }
            let mut cmd = doc! {"aggregate": collection, "pipeline": stages, "cursor": {}};
            if let Some(o) = options {
                for key in ["allowDiskUse", "hint", "collation", "let"] {
                    if let Some(v) = o.get(key) {
                        cmd.insert(key, v.clone());
                    }
                }
            }
            Ok(cmd)
        }
        _ => Err(not_explainable()),
    }
}

/// `killOp` every operation of ours carrying `tag` as its comment. Best effort.
pub(crate) async fn kill_ops(client: &Client, tag: &str) {
    let admin = client.database("admin");
    for _ in 0..3 {
        let pipeline = vec![
            doc! {"$currentOp": {}},
            // An explained command carries the tag inside `explain`.
            doc! {"$match": {"$or": [{"command.comment": tag}, {"command.explain.comment": tag}]}},
            doc! {"$project": {"opid": 1}},
        ];
        let Ok(cursor) = admin.aggregate(pipeline).await else {
            return;
        };
        let Ok(ops) = cursor.try_collect::<Vec<_>>().await else {
            return;
        };
        if ops.is_empty() {
            return;
        }
        for op in ops {
            if let Some(id) = op.get("opid") {
                let _ = admin
                    .run_command(doc! {"killOp": 1, "op": id.clone()})
                    .await;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn next_page(open: &mut OpenCursor, max: usize) -> DbResult<(Vec<String>, bool)> {
    let mut out = Vec::new();
    loop {
        if !open.has_current {
            if !open.cursor.advance().await.map_err(map_err)? {
                return Ok((out, false));
            }
            open.has_current = true;
        }
        if out.len() >= max {
            return Ok((out, true));
        }
        let raw = open.cursor.current();
        let d = Document::try_from(raw)
            .map_err(|e| DbError::internal(tr!(DRIVERS_COULDNT_READ_DOCUMENT_E, e)))?;
        out.push(doc_text(&d));
        open.has_current = false;
    }
}

/// What a statement would do (for the confirmation before writes on production, and of
/// dangerous statements: an empty filter on `updateMany` / `deleteMany`, dropping a collection
/// or a database).
pub fn check_statement(statement: &str) -> DbResult<StatementCheck> {
    let stmt = parse_statement(statement).map_err(parse_err)?;
    let method = stmt.method().to_owned();
    // `{}` or nothing: every document.
    let empty = |arg: Option<&Json>| match arg {
        None => true,
        Some(Json::Object(o)) => o.is_empty(),
        _ => false,
    };
    let (write, reason): (bool, Option<String>) = match &stmt {
        Statement::Show(_) | Statement::Use(_) => (false, None),
        Statement::Database { call, .. } => match call.name.as_str() {
            "getCollectionNames" | "stats" | "getName" => (false, None),
            "dropDatabase" => (true, Some(trs!(DRIVERS_DROPS_WHOLE_DATABASE).into())),
            "runCommand" | "adminCommand" => {
                let cmd = call.args.first().and_then(|a| a.as_object());
                let first = cmd.and_then(|o| o.keys().next()).map(String::as_str);
                let reason = match first {
                    Some("dropDatabase") => Some(trs!(DRIVERS_DROPS_WHOLE_DATABASE).to_owned()),
                    Some("drop") => Some(tr!(
                        DRIVERS_DROPS_COLLECTION,
                        collection = cmd
                            .and_then(|o| o.get("drop"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("?")
                    )),
                    Some("delete") => {
                        let all = cmd
                            .and_then(|o| o.get("deletes"))
                            .and_then(|d| d.as_array())
                            .is_some_and(|d| d.iter().any(|x| empty(x.get("q"))));
                        all.then(|| trs!(DRIVERS_EMPTY_FILTER_DELETES_EVERY_DOCUMENT).to_owned())
                    }
                    Some("update") => {
                        let all = cmd
                            .and_then(|o| o.get("updates"))
                            .and_then(|d| d.as_array())
                            .is_some_and(|d| {
                                d.iter().any(|x| {
                                    empty(x.get("q"))
                                        && x.get("multi").and_then(|m| m.as_bool()) == Some(true)
                                })
                            });
                        all.then(|| trs!(DRIVERS_EMPTY_FILTER_CHANGES_EVERY_DOCUMENT).to_owned())
                    }
                    _ => None,
                };
                // Commands can do anything.
                (true, reason)
            }
            _ => (true, None),
        },
        Statement::Collection { call, .. } => match call.name.as_str() {
            "find"
            | "findOne"
            | "countDocuments"
            | "count"
            | "estimatedDocumentCount"
            | "distinct"
            | "getIndexes"
            | "indexes" => (false, None),
            // `$out` / `$merge` write.
            "aggregate" => {
                let text = serde_json::to_string(&call.args).unwrap_or_default();
                (
                    text.contains("\"$out\"") || text.contains("\"$merge\""),
                    None,
                )
            }
            "drop" => (
                true,
                Some(trs!(DRIVERS_DROPS_COLLECTION_ALL_DOCUMENTS).into()),
            ),
            "deleteMany" | "remove" => (
                true,
                empty(call.args.first())
                    .then(|| trs!(DRIVERS_EMPTY_FILTER_DELETES_EVERY_DOCUMENT).into()),
            ),
            "updateMany" => (
                true,
                empty(call.args.first())
                    .then(|| trs!(DRIVERS_EMPTY_FILTER_CHANGES_EVERY_DOCUMENT).into()),
            ),
            // Legacy `update(filter, change, {multi: true})`.
            "update" => {
                let multi = call
                    .args
                    .get(2)
                    .and_then(|o| o.get("multi"))
                    .and_then(|m| m.as_bool())
                    .unwrap_or(false);
                (
                    true,
                    (multi && empty(call.args.first()))
                        .then(|| trs!(DRIVERS_EMPTY_FILTER_CHANGES_EVERY_DOCUMENT).into()),
                )
            }
            _ => (true, None),
        },
    };
    let collection = match &stmt {
        Statement::Collection { collection, .. } => Some(collection.clone()),
        _ => None,
    };
    Ok(StatementCheck {
        method,
        write,
        dangerous: reason.is_some(),
        reason,
        collection,
    })
}

fn kind_name(k: CollectionKind) -> &'static str {
    match k {
        CollectionKind::Collection => "collection",
        CollectionKind::Timeseries => "timeseries",
        CollectionKind::View => "view",
    }
}

fn count_result(n: u64) -> DocResult {
    DocResult::new(DocResultKind::Value, vec![n.to_string()])
}

fn arg_bson(args: &[Json], i: usize) -> DbResult<Option<Bson>> {
    match args.get(i) {
        None => Ok(None),
        Some(v) => shell::to_bson(v.clone()).map(Some).map_err(DbError::query),
    }
}

/// Argument `i` as a document; missing = empty.
pub(crate) fn doc_arg(args: &[Json], i: usize, what: &str) -> DbResult<Document> {
    match arg_bson(args, i)? {
        None | Some(Bson::Null) => Ok(Document::new()),
        Some(Bson::Document(d)) => Ok(d),
        Some(_) => Err(DbError::query(tr!(
            DRIVERS_ARGUMENT_NUMBER_WHAT_SHOULD_DOCUMENT,
            number = i + 1,
            what
        ))),
    }
}

pub(crate) fn array_of_docs(args: &[Json], i: usize, what: &str) -> DbResult<Vec<Document>> {
    match arg_bson(args, i)? {
        Some(Bson::Array(items)) => items
            .into_iter()
            .map(|b| match b {
                Bson::Document(d) => Ok(d),
                _ => Err(DbError::query(tr!(
                    DRIVERS_EVERY_ITEM_WHAT_SHOULD_DOCUMENT,
                    what
                ))),
            })
            .collect(),
        _ => Err(DbError::query(tr!(
            DRIVERS_ARGUMENT_NUMBER_WHAT_SHOULD_ARRAY,
            number = i + 1,
            what
        ))),
    }
}

fn str_arg(args: &[Json], i: usize, what: &str) -> DbResult<String> {
    match args.get(i) {
        Some(Json::String(s)) => Ok(s.clone()),
        _ => Err(DbError::query(tr!(
            DRIVERS_ARGUMENT_NUMBER_WHAT_SHOULD_STRING,
            number = i + 1,
            what
        ))),
    }
}

pub(crate) fn int_arg(args: &[Json], i: usize, what: &str) -> DbResult<i64> {
    match arg_bson(args, i)? {
        Some(Bson::Int32(n)) => Ok(n.into()),
        Some(Bson::Int64(n)) => Ok(n),
        Some(Bson::Double(f)) if f.fract() == 0.0 => Ok(f as i64),
        _ => Err(DbError::query(tr!(DRIVERS_WHAT_NEEDS_INTEGER, what))),
    }
}

/// BSON → Extended JSON for the UI: relaxed, but Int64 stays `{"$numberLong": "…"}` so
/// JavaScript never rounds it.
pub fn to_json(b: &Bson) -> Json {
    match b {
        Bson::Int64(i) => serde_json::json!({"$numberLong": i.to_string()}),
        Bson::Document(d) => Json::Object(d.iter().map(|(k, v)| (k.clone(), to_json(v))).collect()),
        Bson::Array(a) => Json::Array(a.iter().map(to_json).collect()),
        other => other.clone().into_relaxed_extjson(),
    }
}

pub fn doc_text(d: &Document) -> String {
    serde_json::to_string(&Json::Object(
        d.iter().map(|(k, v)| (k.clone(), to_json(v))).collect(),
    ))
    .unwrap_or_default()
}

pub fn bson_text(b: &Bson) -> String {
    serde_json::to_string(&to_json(b)).unwrap_or_default()
}

pub(crate) fn parse_err(e: ParseError) -> DbError {
    let mut err = DbError::query(e.message);
    err.position = Some(e.offset as u32 + 1);
    err
}

pub(crate) fn map_err(e: mongodb::error::Error) -> DbError {
    use mongodb::error::{ErrorKind as K, WriteFailure};
    let code = |n: i32, name: &str| {
        Some(if name.is_empty() {
            n.to_string()
        } else {
            format!("{n} {name}")
        })
    };
    match e.kind.as_ref() {
        K::Command(c) => {
            let mut err = DbError::query(c.message.clone());
            err.code = code(c.code, &c.code_name);
            // Unauthorized / AuthenticationFailed.
            if matches!(c.code, 13 | 18) {
                err.hint = Some(trs!(DRIVERS_CHECK_USER_NAME_PASSWORD_AUTH).into());
            }
            err
        }
        K::Write(WriteFailure::WriteError(w)) => {
            let mut err = DbError::query(w.message.clone());
            err.code = code(w.code, w.code_name.as_deref().unwrap_or(""));
            err
        }
        K::Write(WriteFailure::WriteConcernError(w)) => {
            let mut err = DbError::query(w.message.clone());
            err.code = code(w.code, &w.code_name);
            err
        }
        K::InsertMany(im) => {
            let first = im
                .write_errors
                .as_ref()
                .and_then(|list| list.first())
                .map(|w| (w.message.clone(), w.code));
            match first {
                Some((message, c)) => {
                    let mut err = DbError::query(message);
                    err.code = Some(c.to_string());
                    err
                }
                None => DbError::query(e.to_string()),
            }
        }
        K::Authentication { message, .. } => {
            DbError::connection(trs!(DRIVERS_AUTHENTICATION_FAILED))
                .with_detail(message.clone())
                .with_hint(trs!(DRIVERS_CHECK_USER_NAME_PASSWORD_AUTH))
                .with_code(AUTH_FAILED_CODE)
        }
        K::ServerSelection { message, .. } => {
            let short = message.split(", Topology:").next().unwrap_or(message);
            DbError::connection(trs!(DRIVERS_COULDNT_REACH_SERVER_WITHIN_TIMEOUT))
                .with_detail(short.to_owned())
        }
        K::DnsResolve { message, .. } => {
            DbError::connection(trs!(DRIVERS_DNS_LOOKUP_FAILED_MONGODB_SRV))
                .with_detail(message.clone())
        }
        K::Io(io) => DbError::connection(io.to_string()),
        K::InvalidTlsConfig { message, .. } => {
            DbError::connection(tr!(DRIVERS_INVALID_TLS_SETTINGS_MESSAGE, message))
        }
        K::ConnectionPoolCleared { message, .. } => DbError::connection(message.clone()),
        K::Shutdown => DbError::connection(trs!(DRIVERS_CONNECTION_CLOSED)),
        K::InvalidArgument { message, .. } => DbError::query(message.clone()),
        _ => DbError::new(ErrorKind::Query, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How a write that was being stopped ended: a connection that went
    /// meanwhile isn't "stopped", the server may go on. The run here ends at once, so the
    /// stopping (killOp on a server that isn't there) never gets a turn.
    #[tokio::test]
    async fn a_write_whose_connection_goes_while_stopping_is_not_stopped() {
        let client = Client::with_uri_str("mongodb://127.0.0.1:9/?serverSelectionTimeoutMS=200&connectTimeoutMS=200").await.unwrap();
        let conn = MongoConnection {
            client,
            version: String::new(),
            default_db: None,
            open: Mutex::new(None),
            running_tag: std::sync::Mutex::new(None),
            running: AtomicBool::new(false),
            cancel: Notify::new(),
            stop: AtomicBool::new(false),
            halted: AtomicBool::new(false),
            unmarked: AtomicBool::new(false),
        };
        let ended = |r: DbResult<DocResult>| {
            let conn = &conn;
            async move { conn.stop_write(std::pin::pin!(async move { r }), "db-client test").await }
        };
        let gone = "Connection to 127.0.0.1:27017 interrupted due to server monitor timeout";
        let e = ended(Err(DbError::connection(gone))).await.unwrap_err();
        assert_eq!((e.kind, e.message.as_str(), e.code.as_deref()), (ErrorKind::Connection, gone, Some(NOT_STOPPED)));
        assert_eq!(e.hint.as_deref(), Some(trs!(DRIVERS_MAY_STILL_GO_ON)));
        // Ended by the kill: stopped.
        let mut killed = DbError::query("operation was interrupted");
        killed.code = Some(format!("{INTERRUPTED} Interrupted"));
        assert_eq!(ended(Err(killed)).await.unwrap_err().code.as_deref(), Some("CANCELLED"));
        // Another answer of the server's: as it says.
        let mut refused = DbError::query("Document failed validation");
        refused.code = Some("121 DocumentValidationFailure".into());
        assert_eq!(ended(Err(refused)).await.unwrap_err().code.as_deref(), Some("121 DocumentValidationFailure"));
        assert!(ended(Ok(DocResult::new(DocResultKind::Message, Vec::new()))).await.is_ok());
    }

    #[test]
    fn uri_password_is_split_out() {
        assert_eq!(
            split_uri_password("mongodb://ann:s%40cret@db1:27017,db2/shop?authSource=admin"),
            (
                "mongodb://ann@db1:27017,db2/shop?authSource=admin".into(),
                Some("s@cret".into())
            )
        );
        assert_eq!(
            split_uri_password("mongodb+srv://ann:pw@cluster0.example.net/"),
            (
                "mongodb+srv://ann@cluster0.example.net/".into(),
                Some("pw".into())
            )
        );
        assert_eq!(
            split_uri_password("mongodb://ann@h/"),
            ("mongodb://ann@h/".into(), None)
        );
        assert_eq!(
            split_uri_password("mongodb://h:27017"),
            ("mongodb://h:27017".into(), None)
        );
        assert_eq!(percent_decode("a%2Fb%"), "a/b%");
    }

    #[test]
    fn extended_json_keeps_int64_exact() {
        let d = doc! {
            "_id": mongodb::bson::oid::ObjectId::parse_str("64b7f0c2a1b2c3d4e5f60718").unwrap(),
            "big": 9007199254740993i64,
            "small": 5i32,
            "double": 10.0,
            "price": "19.99".parse::<mongodb::bson::Decimal128>().unwrap(),
            "at": mongodb::bson::DateTime::from_millis(0),
            "nested": {"list": [1i64, "x"]},
        };
        let text = doc_text(&d);
        assert_eq!(
            text,
            r#"{"_id":{"$oid":"64b7f0c2a1b2c3d4e5f60718"},"big":{"$numberLong":"9007199254740993"},"small":5,"double":10.0,"price":{"$numberDecimal":"19.99"},"at":{"$date":"1970-01-01T00:00:00Z"},"nested":{"list":[{"$numberLong":"1"},"x"]}}"#
        );
        // And back: same types.
        let back = parse_document(&text, "文档").unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn statement_checks() {
        let c = |s: &str| check_statement(s).unwrap();
        assert!(!c("db.a.find({})").write);
        assert!(!c("db.a.aggregate([{$match: {}}])").write);
        assert!(c("db.a.aggregate([{$match: {}}, {$out: 'b'}])").write);
        assert!(c("db.a.insertOne({x: 1})").write);
        let d = c("db.a.deleteMany({})");
        assert!(d.write && d.dangerous);
        assert_eq!(d.collection.as_deref(), Some("a"));
        assert!(c("db.a.deleteMany()").dangerous);
        assert!(c("db.a.remove({})").dangerous);
        assert!(!c("db.a.deleteMany({x: 1})").dangerous);
        assert!(c("db.a.drop()").dangerous);
        assert!(c("db.dropDatabase()").dangerous);
        // updateMany with an empty filter (1.1.0).
        assert!(c("db.a.updateMany({}, {$set: {x: 1}})").dangerous);
        assert!(!c("db.a.updateMany({x: 1}, {$set: {x: 2}})").dangerous);
        assert!(!c("db.a.updateOne({}, {$set: {x: 1}})").dangerous);
        assert!(!c("db.a.deleteOne({})").dangerous);
        assert!(c("db.a.update({}, {$set: {x: 1}}, {multi: true})").dangerous);
        assert!(!c("db.a.update({}, {$set: {x: 1}})").dangerous);
        // The same through commands.
        assert!(c("db.runCommand({drop: 'a'})").dangerous);
        assert!(c("db.runCommand({dropDatabase: 1})").dangerous);
        assert!(c("db.runCommand({delete: 'a', deletes: [{q: {}, limit: 0}]})").dangerous);
        assert!(!c("db.runCommand({delete: 'a', deletes: [{q: {x: 1}, limit: 0}]})").dangerous);
        assert!(
            c("db.runCommand({update: 'a', updates: [{q: {}, u: {$set: {x: 1}}, multi: true}]})")
                .dangerous
        );
        assert!(!c("db.runCommand({ping: 1})").dangerous);
        // Not fooled by strings.
        assert!(!c("db.a.find({note: 'deleteMany({})'})").dangerous);
        assert!(c("db.runCommand({ping: 1})").write);
        assert!(!c("show dbs").write);
        assert!(check_statement("db.a.find(").is_err());
    }
}
