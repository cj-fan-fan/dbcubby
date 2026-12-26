//! MongoDB checks; every command goes through [`super::guard::mongo_run`].

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;

use mongodb::bson::{doc, Bson, Document};
use zeroize::Zeroizing;

use super::guard::{mongo_run, COMMAND_TIMEOUT};
use super::model::{CheckResult, Finding, Level, Target};
use super::sample::{self, Cand, Column};
use super::{Out, Session, MAX_SAMPLED_TABLES, SAMPLE_CHARS, SAMPLE_VALUES};
use crate::error::{DbError, DbResult};

const SYSTEM_DBS: &[&str] = &["admin", "config", "local"];
const MAX_DBS: usize = 20;
/// Documents looked at to find field names.
const DISCOVER_DOCS: i32 = 20;

async fn client(s: &mut Session<'_>) -> DbResult<mongodb::Client> {
    let conn = s.conn().await?;
    conn.document()?.mongo_client().ok_or_else(|| DbError::internal("no MongoDB client"))
}

fn max_time() -> i64 {
    COMMAND_TIMEOUT.as_millis() as i64
}

pub async fn context(s: &mut Session<'_>) -> DbResult<Out> {
    let c = client(s).await?;
    let status = mongo_run(&c, "admin", doc! {"connectionStatus": 1}).await?;
    let auth = status.get_document("authInfo").cloned().unwrap_or_default();
    let users = auth.get_array("authenticatedUsers").map(|a| a.len()).unwrap_or(0);
    let roles: Vec<String> = auth
        .get_array("authenticatedUserRoles")
        .map(|a| {
            a.iter()
                .filter_map(|r| r.as_document())
                .map(|d| format!("{}@{}", d.get_str("role").unwrap_or_default(), d.get_str("db").unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default();
    s.ctx.extra.mongo_users = users;
    s.ctx.extra.mongo_roles = roles;
    if let Ok(b) = mongo_run(&c, "admin", doc! {"buildInfo": 1}).await {
        s.ctx.server_version = b.get_str("version").ok().map(str::to_owned);
    }
    // Is authentication on?
    let opts = mongo_run(&c, "admin", doc! {"getCmdLineOpts": 1}).await;
    match &opts {
        Ok(o) => {
            let parsed = o.get_document("parsed").cloned().unwrap_or_default();
            let net = parsed.get_document("net").cloned().unwrap_or_default();
            if net.get_bool("bindIpAll").unwrap_or(false) {
                s.ctx.server_bind = Some("0.0.0.0".to_owned());
            } else if let Ok(ip) = net.get_str("bindIp") {
                s.ctx.server_bind = Some(ip.to_owned());
            }
            let auth_on = parsed
                .get_document("security")
                .ok()
                .and_then(|sec| sec.get_str("authorization").ok())
                .is_some_and(|a| a == "enabled")
                || parsed.get_document("security").ok().is_some_and(|sec| sec.get_str("keyFile").is_ok());
            s.ctx.open_access = Some(!auth_on);
        }
        Err(_) if users > 0 => {
            // Refused for a signed-in user: authorization is on.
            s.ctx.open_access = Some(false);
        }
        Err(_) => {
            // Nobody signed in: listing the databases tells.
            let open = mongo_run(&c, "admin", doc! {"listDatabases": 1, "nameOnly": true}).await.is_ok();
            s.ctx.open_access = Some(open);
        }
    }
    Ok(Out::default())
}

pub async fn account(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    let roles = &s.ctx.extra.mongo_roles;
    if s.ctx.extra.mongo_users == 0 {
        out.push(CheckResult::ok("superuser_account").note("no_account"));
        return Ok(out);
    }
    let name = |r: &str| roles.iter().any(|x| x.split('@').next() == Some(r));
    // `atlasAdmin`: what MongoDB Atlas gives a user made as "Atlas admin" in its console.
    let sup = name("root") || name("__system") || name("userAdminAnyDatabase") || name("atlasAdmin") || (name("dbAdminAnyDatabase") && name("readWriteAnyDatabase"));
    if sup {
        let mut f = Finding::new("superuser_account", Level::Warn, Target { setting: s.ctx.cfg.user.clone(), ..Default::default() }).fact("roles", roles.clone());
        if let Some(p) = &s.ctx.project {
            f = f.fact("projectSource", p.source.clone());
        }
        out.found("superuser_account", vec![f], None, None);
    } else {
        out.push(CheckResult::ok("superuser_account"));
    }
    Ok(out)
}

fn first_batch(d: &Document) -> Vec<Document> {
    d.get_document("cursor")
        .ok()
        .and_then(|c| c.get_array("firstBatch").ok())
        .map(|a| a.iter().filter_map(|x| x.as_document().cloned()).collect())
        .unwrap_or_default()
}

/// String fields (dotted paths, three levels deep) of a document.
fn string_fields(d: &Document, prefix: &str, depth: usize, out: &mut BTreeMap<String, ()>) {
    for (k, v) in d {
        if k == "_id" {
            continue;
        }
        let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match v {
            Bson::String(_) | Bson::Int64(_) => {
                out.insert(path, ());
            }
            Bson::Document(sub) if depth < 3 => string_fields(sub, &path, depth + 1, out),
            _ => {}
        }
        if out.len() > 500 {
            return;
        }
    }
}

fn get_path<'a>(d: &'a Document, path: &str) -> Option<&'a Bson> {
    let mut cur: &Document = d;
    let mut parts = path.split('.').peekable();
    while let Some(p) = parts.next() {
        let v = cur.get(p)?;
        if parts.peek().is_none() {
            return Some(v);
        }
        cur = v.as_document()?;
    }
    None
}

pub async fn sample(s: &mut Session<'_>) -> DbResult<Out> {
    let c = client(s).await?;
    let dbs: Vec<String> = if s.ctx.database.is_empty() {
        let l = mongo_run(&c, "admin", doc! {"listDatabases": 1, "nameOnly": true}).await?;
        l.get_array("databases")
            .map(|a| a.iter().filter_map(|x| x.as_document()?.get_str("name").ok().map(str::to_owned)).filter(|n| !SYSTEM_DBS.contains(&n.as_str())).take(MAX_DBS).collect())
            .unwrap_or_default()
    } else {
        vec![s.ctx.database.clone()]
    };
    let mut colls: Vec<(String, String)> = Vec::new();
    for db in &dbs {
        let r = mongo_run(&c, db, doc! {"listCollections": 1, "nameOnly": true, "filter": {"type": "collection"}, "cursor": {"batchSize": 500}}).await?;
        for d in first_batch(&r) {
            if let Ok(n) = d.get_str("name") {
                if !n.starts_with("system.") {
                    colls.push((db.clone(), n.to_owned()));
                }
            }
        }
        if colls.len() > MAX_SAMPLED_TABLES {
            break;
        }
    }
    let mut missed = sample::Missed { capped: colls.len() > MAX_SAMPLED_TABLES, ..Default::default() };
    colls.truncate(MAX_SAMPLED_TABLES);
    let mut cands: Vec<Column> = Vec::new();
    for (db, coll) in &colls {
        let r = mongo_run(&c, db, doc! {"aggregate": coll.as_str(), "pipeline": [{"$sample": {"size": DISCOVER_DOCS}}], "cursor": {"batchSize": DISCOVER_DOCS}, "maxTimeMS": max_time()}).await;
        let docs = match r {
            Ok(d) => first_batch(&d),
            Err(e) => {
                if e.kind == crate::error::ErrorKind::Connection {
                    return Err(e);
                }
                // Couldn't read this collection at all: its fields are unknown, so it is not
                // looked at (and says so), never counted as clean.
                missed.tables.push((Target { schema: Some(db.clone()), table: Some(coll.clone()), ..Default::default() }, e));
                continue;
            }
        };
        let mut fields = BTreeMap::new();
        for d in &docs {
            string_fields(d, "", 0, &mut fields);
        }
        drop(docs);
        for f in fields.keys() {
            let last = f.rsplit('.').next().unwrap_or(f);
            if let Some(cand) = sample::candidate(last, "text") {
                cands.push(Column { schema: Some(db.clone()), table: coll.clone(), column: f.clone(), cand, rows: 0 });
            }
        }
    }
    let (cands, totals) = sample::cap(cands);
    let mut findings = Vec::new();
    let mut done = Vec::new();
    let of = cands.len();
    for (i, col) in cands.into_iter().enumerate() {
        s.part(i + 1, of);
        let db = col.schema.clone().unwrap_or_default();
        let mut proj = Document::new();
        proj.insert(col.column.clone(), 1);
        proj.insert("_id", 0);
        let cmd = doc! {"aggregate": col.table.as_str(), "pipeline": [{"$sample": {"size": SAMPLE_VALUES as i32}}, {"$project": proj}], "cursor": {"batchSize": SAMPLE_VALUES as i32}, "maxTimeMS": max_time()};
        match mongo_run(&c, &db, cmd).await {
            Ok(r) => {
                let docs = first_batch(&r);
                // $sample of SAMPLE_VALUES documents: a collection that filled it has more.
                let cut = docs.len() >= SAMPLE_VALUES;
                let values: Vec<Zeroizing<String>> = docs
                    .iter()
                    .filter_map(|d| match get_path(d, &col.column) {
                        Some(Bson::String(v)) => Some(Zeroizing::new(v.chars().take(SAMPLE_CHARS).collect())),
                        Some(Bson::Int64(v)) if col.cand != Cand::Password => Some(Zeroizing::new(v.to_string())),
                        _ => None,
                    })
                    .collect();
                if let Some(f) = sample::judge(&col, &values, false, cut) {
                    findings.push(f);
                }
                done.push(col);
            }
            Err(e) => missed.columns.push((col, e)),
        }
    }
    let mut out = Out::default();
    sample::report(&mut out, findings, &done, totals, &missed);
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn fields_and_paths() {
        let d = doc! {"_id": 1, "name": "a", "profile": {"phone": "138", "deep": {"x": {"y": {"z": "w"}}}}, "n": 3};
        let mut f = BTreeMap::new();
        string_fields(&d, "", 0, &mut f);
        assert!(f.contains_key("profile.phone"));
        assert!(f.contains_key("name"));
        assert!(!f.contains_key("n"));
        assert_eq!(get_path(&d, "profile.phone"), Some(&Bson::String("138".into())));
        assert_eq!(get_path(&d, "profile.missing"), None);
    }
}
