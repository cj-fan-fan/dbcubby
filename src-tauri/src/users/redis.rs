//! Redis ACL users: `ACL LIST` / `ACL GETUSER`, the rules a user has (on / off, passwords,
//! command rules, key and channel patterns, selectors), what commands they allow (`ACL CAT`
//! per category, rules applied in order) and `ACL SETUSER` / `ACL DELUSER`.
//!
//! ACLs belong to each node and replication does not copy them (checked on Redis 7.4: an
//! `ACL SETUSER` on the master never shows up on its replica). In a cluster every change goes
//! to every node (masters and replicas); with Sentinel (1.6.1) to the master and every replica
//! `SENTINEL REPLICAS` names, so a failover does not lose the users. Each node's result is
//! reported, and a node that cannot be reached is reported as failed, never skipped.
//! Passwords are sent as `#<sha256>`, never in clear text.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use redis::aio::MultiplexedConnection;
use redis::Value;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{
    group_effective, Attrs, Body, Caps, Change, Ctx, DropCheck, Effective, Notice, ObjKind,
    ObjectRef, Plan, Principal, PrincipalKey, PrincipalKind, Stmt, UserList, Via, ViaKind,
};
use crate::drivers::redis::map_err;
use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult};

const TIMEOUT: Duration = Duration::from_secs(10);
fn acl_hint() -> &'static str {
    trs!(USERS_NEEDS_PERMISSION_ACL_COMMANDS_ACL)
}

/// Where the changes go.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisTarget {
    /// `single`, `cluster`, `sentinel`.
    pub mode: String,
    /// `host:port` of every node a change is applied to (reachable or not).
    pub nodes: Vec<String>,
    /// Nodes it should go to that could not be reached now, with why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreachable: Vec<Unreachable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unreachable {
    pub node: String,
    pub error: String,
}

impl RedisTarget {
    /// Notes for the preview: which nodes, and which of them are down.
    fn plan_notes(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(n) = &self.note {
            out.push(n.clone());
        }
        if self.nodes.len() > 1 {
            out.push(tr!(
                USERS_CHANGES_THESE_NODES_COUNT_NODES,
                nodes_count = self.nodes.len(),
                nodes = self.nodes.join(trs!(USERS_ENUM_SEP))
            ));
        }
        for u in &self.unreachable {
            out.push(tr!(
                USERS_NODE_UNREACHABLE_NOW_ERROR_WILL,
                node = u.node,
                error = u.error
            ));
        }
        out
    }
}

/// The connection a command goes to on each target node.
pub(crate) async fn targets(
    conn: &AnyConnection,
    ctx: &Ctx,
) -> DbResult<(RedisTarget, Vec<(String, MultiplexedConnection)>)> {
    let kv = conn.key_value()?;
    if let Some(cluster) = kv.redis().and_then(|r| r.cluster()).cloned() {
        let nodes = cluster.nodes().await?;
        let mut out = Vec::new();
        let mut addrs = Vec::new();
        let mut unreachable = Vec::new();
        for n in nodes {
            if n.flags.iter().any(|f| f == "noaddr" || f == "handshake") {
                continue;
            }
            addrs.push(n.address.clone());
            if n.flags.iter().any(|f| f == "fail") {
                unreachable.push(Unreachable {
                    node: n.address.clone(),
                    error: trs!(USERS_CLUSTER_MARKS_FAIL).into(),
                });
                continue;
            }
            match cluster.node(&n.address).await.and_then(|c| c.into_raw()) {
                Ok(c) => out.push((n.address.clone(), c)),
                Err(e) => unreachable.push(Unreachable {
                    node: n.address.clone(),
                    error: e.message,
                }),
            }
        }
        return Ok((
            RedisTarget {
                mode: "cluster".into(),
                nodes: addrs,
                unreachable,
                note: Some(trs!(USERS_CLUSTER_ACLS_PER_NODE_SO).into()),
            },
            out,
        ));
    }
    let c = kv
        .redis_conn()
        .ok_or_else(|| DbError::unsupported(trs!(USERS_NOT_REDIS_CONNECTION)))?;
    let addr = match kv.redis() {
        Some(r) => r.server_address().await.unwrap_or_default(),
        None => String::new(),
    };
    let sentinel = kv.redis().and_then(|r| r.sentinel()).cloned();
    let Some(sentinel) = sentinel.filter(|_| ctx.sentinel) else {
        return Ok((
            RedisTarget {
                mode: "single".into(),
                nodes: vec![addr.clone()],
                ..Default::default()
            },
            vec![(addr, c)],
        ));
    };
    // Sentinel: the master (this connection) and each replica the sentinels know about.
    let mut target = RedisTarget {
        mode: "sentinel".into(),
        nodes: vec![addr.clone()],
        ..Default::default()
    };
    let mut out = vec![(addr.clone(), c)];
    match sentinel.replica_addrs().await {
        Ok(replicas) => {
            for (r, flags) in replicas {
                if r == addr || target.nodes.contains(&r) {
                    continue;
                }
                target.nodes.push(r.clone());
                match sentinel.open_node(&r).await {
                    Ok(conn) => out.push((r, conn)),
                    Err(e) => {
                        let mut why = e.message;
                        let bad: Vec<&String> =
                            flags.iter().filter(|f| f.as_str() != "slave").collect();
                        if !bad.is_empty() {
                            why = tr!(
                                USERS_WHY_SENTINEL_MARKS_BAD,
                                why,
                                bad = bad.iter().map(|f| f.as_str()).collect::<Vec<_>>().join(",")
                            );
                        }
                        target.unreachable.push(Unreachable {
                            node: r,
                            error: why,
                        });
                    }
                }
            }
            target.note = Some(tr!(
                USERS_SENTINEL_MODE_ACLS_DONT_REPLICATE,
                addr,
                replicas = target.nodes.len() - 1
            ));
        }
        Err(e) => {
            target.unreachable.push(Unreachable {
                node: trs!(USERS_REPLICA).into(),
                error: tr!(USERS_COULDNT_GET_REPLICA_LIST_SENTINEL, message = e.message),
            });
            target.note = Some(tr!(USERS_SENTINEL_MODE_NO_REPLICA_LIST, addr));
        }
    }
    Ok((target, out))
}

pub(crate) async fn run<T: redis::FromRedisValue>(
    c: &mut MultiplexedConnection,
    args: &[String],
) -> DbResult<T> {
    let mut cmd = redis::cmd(&args[0]);
    for a in &args[1..] {
        cmd.arg(a);
    }
    tokio::time::timeout(TIMEOUT, cmd.query_async::<T>(c))
        .await
        .map_err(|_| DbError::connection(trs!(USERS_REDIS_DIDNT_RESPOND_WITHIN_10_SECONDS)))?
        .map_err(map_err)
}

fn a(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

/// Splits an `ACL LIST` line into rules, keeping selectors `( … )` whole.
pub fn split_rules(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0;
    for ch in line.chars() {
        match ch {
            '(' => {
                depth += 1;
                cur.push(ch);
            }
            ')' => {
                depth -= 1;
                cur.push(ch);
            }
            c if c.is_whitespace() && depth == 0 => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A user from its `ACL LIST` line (`user alice on #… ~cache:* resetchannels +@read`).
pub fn parse_user(line: &str) -> Option<(String, Attrs)> {
    let rules = split_rules(line);
    let mut it = rules.into_iter();
    if it.next()? != "user" {
        return None;
    }
    let name = it.next()?;
    let mut a = Attrs {
        enabled: Some(false),
        nopass: Some(false),
        passwords: Some(0),
        commands: Some(Vec::new()),
        keys: Some(Vec::new()),
        channels: Some(Vec::new()),
        selectors: Some(Vec::new()),
        ..Default::default()
    };
    for r in it {
        match r.as_str() {
            "on" => a.enabled = Some(true),
            "off" => a.enabled = Some(false),
            "nopass" => a.nopass = Some(true),
            "resetchannels" | "resetkeys" | "sanitize-payload" | "skip-sanitize-payload" => {}
            "allkeys" => a.keys.get_or_insert_with(Vec::new).push("~*".into()),
            "allchannels" => a.channels.get_or_insert_with(Vec::new).push("&*".into()),
            "allcommands" => a.commands.get_or_insert_with(Vec::new).push("+@all".into()),
            "nocommands" => a.commands.get_or_insert_with(Vec::new).push("-@all".into()),
            s if s.starts_with('#') || s.starts_with('>') => {
                *a.passwords.get_or_insert(0) += 1;
            }
            s if s.starts_with('~') || s.starts_with('%') => {
                a.keys.get_or_insert_with(Vec::new).push(s.to_owned())
            }
            s if s.starts_with('&') => a.channels.get_or_insert_with(Vec::new).push(s.to_owned()),
            s if s.starts_with('+') || s.starts_with('-') => {
                a.commands.get_or_insert_with(Vec::new).push(s.to_owned())
            }
            s if s.starts_with('(') => a.selectors.get_or_insert_with(Vec::new).push(s.to_owned()),
            _ => {}
        }
    }
    Some((name, a))
}

fn lines(v: Value) -> Vec<String> {
    match v {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|i| redis::from_redis_value::<String>(i).ok())
            .collect(),
        _ => Vec::new(),
    }
}

pub async fn list(conn: &AnyConnection, ctx: &Ctx) -> DbResult<UserList> {
    let (target, nodes) = targets(conn, ctx).await?;
    let mut out = UserList {
        caps: Caps {
            roles: false,
            ..Default::default()
        },
        databases: Vec::new(),
        ..Default::default()
    };
    let Some((first_addr, first)) = nodes.first().cloned() else {
        return Err(DbError::connection(trs!(USERS_NO_NODE_AVAILABLE)));
    };
    let mut c = first.clone();
    out.caps.current_user = run::<String>(&mut c, &a(&["ACL", "WHOAMI"])).await.ok();
    match run::<Value>(&mut c, &a(&["ACL", "LIST"])).await {
        Ok(v) => {
            out.caps.can_view_all = true;
            out.caps.can_manage = true;
            let main = lines(v);
            for l in &main {
                if let Some((name, attrs)) = parse_user(l) {
                    let key = PrincipalKey::named(&name);
                    out.principals.push(Principal {
                        id: key.id(),
                        key,
                        kind: PrincipalKind::User,
                        attrs,
                        system: false,
                        comment: (name == "default")
                            .then(|| trs!(USERS_DEFAULT_USER_USED_CONNECTIONS_WITHOUT).to_owned()),
                        privileges: Vec::new(),
                    });
                }
            }
            // Cluster: every node should have the same users.
            if nodes.len() > 1 {
                let mut differ = Vec::new();
                let normal = |ls: &[String]| {
                    let mut v: Vec<String> = ls.to_vec();
                    v.sort();
                    v
                };
                let want = normal(&main);
                for (addr, node) in nodes.iter().skip(1) {
                    let mut nc = node.clone();
                    match run::<Value>(&mut nc, &a(&["ACL", "LIST"])).await {
                        Ok(v) if normal(&lines(v.clone())) == want => {}
                        Ok(v) => {
                            let other = lines(v);
                            let names = |ls: &[String]| -> Vec<String> {
                                ls.iter()
                                    .filter_map(|l| parse_user(l).map(|u| u.0))
                                    .collect()
                            };
                            let (mine, theirs) = (names(&main), names(&other));
                            let missing: Vec<&String> =
                                mine.iter().filter(|n| !theirs.contains(n)).collect();
                            let extra: Vec<&String> =
                                theirs.iter().filter(|n| !mine.contains(n)).collect();
                            let mut what = Vec::new();
                            if !missing.is_empty() {
                                what.push(tr!(
                                    USERS_MISSING_ITEMS,
                                    items = missing
                                        .iter()
                                        .map(|s| s.as_str())
                                        .collect::<Vec<_>>()
                                        .join(trs!(USERS_ENUM_SEP))
                                ));
                            }
                            if !extra.is_empty() {
                                what.push(tr!(
                                    USERS_EXTRA_ITEMS,
                                    items = extra
                                        .iter()
                                        .map(|s| s.as_str())
                                        .collect::<Vec<_>>()
                                        .join(trs!(USERS_ENUM_SEP))
                                ));
                            }
                            if what.is_empty() {
                                what.push(trs!(USERS_RULES_DIFFER).into());
                            }
                            differ.push(tr!(
                                USERS_ADDR_WHAT,
                                addr,
                                what = what.join(trs!(USERS_LIST_SEP))
                            ));
                        }
                        Err(e) => differ.push(tr!(
                            USERS_ADDR_CANT_READ_MESSAGE,
                            addr,
                            message = e.message
                        )),
                    }
                }
                if !differ.is_empty() {
                    out.notices.push(Notice::new(
                        "nodes",
                        tr!(
                            USERS_ACLS_DIFFER_BETWEEN_NODES_TAKING,
                            first_addr,
                            differ = differ.join(trs!(USERS_CLAUSE_SEP))
                        ),
                        trs!(USERS_CHANGING_HERE_ONCE_APPLIES_EVERY),
                    ));
                }
            }
        }
        Err(e) if super::denied(&e) => {
            let me = out
                .caps
                .current_user
                .clone()
                .unwrap_or_else(|| "default".into());
            out.notices.push(Notice::new(
                "users",
                tr!(USERS_CURRENT_USER_ME_CANT_READ, me),
                acl_hint(),
            ));
            out.caps.missing = Some(trs!(USERS_PERMISSION_ACL_COMMANDS_ACL_ADMIN).into());
            let key = PrincipalKey::named(&me);
            out.principals.push(Principal {
                id: key.id(),
                key,
                kind: PrincipalKind::User,
                attrs: Attrs::default(),
                system: false,
                comment: None,
                privileges: Vec::new(),
            });
        }
        Err(e) => return Err(e),
    }
    if !target.unreachable.is_empty() {
        out.notices.push(Notice::new(
            "nodes",
            tr!(
                USERS_SOME_NODES_UNREACHABLE_NODES,
                nodes = target
                    .unreachable
                    .iter()
                    .map(|u| tr!(USERS_NODE_ERROR, node = u.node, error = u.error))
                    .collect::<Vec<_>>()
                    .join(trs!(USERS_CLAUSE_SEP))
            ),
            trs!(USERS_CHANGES_WONT_REACH_THESE_NODES),
        ));
    }
    out.redis = Some(target);
    Ok(out)
}

// ---- Effective ----------------------------------------------------------------------------

/// Category of a command for grouping (the first one it is listed in, by this order).
const CATEGORY_ORDER: [&str; 21] = [
    "keyspace",
    "read",
    "write",
    "string",
    "hash",
    "list",
    "set",
    "sortedset",
    "stream",
    "bitmap",
    "hyperloglog",
    "geo",
    "pubsub",
    "transaction",
    "scripting",
    "connection",
    "admin",
    "dangerous",
    "fast",
    "slow",
    "blocking",
];

/// Commands allowed by `rules` (in order), each with the rule that allowed it.
pub fn allowed_commands(
    rules: &[String],
    categories: &BTreeMap<String, Vec<String>>,
    all: &[String],
) -> BTreeMap<String, String> {
    let mut allowed: BTreeMap<String, String> = BTreeMap::new();
    for r in rules {
        let (add, body) = match r.as_str() {
            "allcommands" => (true, "@all"),
            "nocommands" => (false, "@all"),
            s if s.starts_with('+') => (true, &s[1..]),
            s if s.starts_with('-') => (false, &s[1..]),
            _ => continue,
        };
        let cmds: Vec<String> = if body == "@all" {
            all.to_vec()
        } else if let Some(cat) = body.strip_prefix('@') {
            categories.get(cat).cloned().unwrap_or_default()
        } else {
            vec![body.to_ascii_lowercase()]
        };
        for c in cmds {
            if add {
                allowed.insert(c, r.clone());
            } else {
                allowed.remove(&c);
                // `-config` also takes back `+config|get`.
                let prefix = format!("{c}|");
                allowed.retain(|k, _| !k.starts_with(&prefix));
            }
        }
    }
    allowed
}

pub async fn effective(conn: &AnyConnection, ctx: &Ctx, user: &str) -> DbResult<Effective> {
    let (_, nodes) = targets(conn, ctx).await?;
    let (_, first) = nodes
        .first()
        .cloned()
        .ok_or_else(|| DbError::connection(trs!(USERS_NO_NODE_AVAILABLE)))?;
    let mut c = first;
    let mut eff = Effective {
        principal: user.to_owned(),
        ..Default::default()
    };
    let raw = match run::<Value>(
        &mut c,
        &a(&["ACL", "GETUSER"])
            .into_iter()
            .chain([user.to_owned()])
            .collect::<Vec<_>>(),
    )
    .await
    {
        Ok(v) => v,
        Err(e) if super::denied(&e) => {
            eff.notices.push(Notice::new(
                "effective",
                trs!(USERS_CANT_READ_USERS_ACL),
                acl_hint(),
            ));
            return Ok(eff);
        }
        Err(e) => return Err(e),
    };
    eff.raw = Some(render_getuser(&raw));
    eff.raw_label = Some("ACL GETUSER".into());
    let line = run::<Value>(&mut c, &a(&["ACL", "LIST"]))
        .await
        .ok()
        .map(lines)
        .unwrap_or_default()
        .into_iter()
        .find(|l| parse_user(l).is_some_and(|u| u.0 == user));
    let Some((_, attrs)) = line.as_deref().and_then(parse_user) else {
        return Ok(eff);
    };
    if attrs.enabled == Some(false) {
        eff.notes.push(trs!(USERS_USER_OFF_CANT_LOG).into());
    }
    if attrs.nopass != Some(true) && attrs.passwords == Some(0) {
        eff.notes
            .push(trs!(USERS_NO_PASSWORD_NOT_NOPASS_CANT).into());
    }
    if attrs.selectors.as_ref().is_some_and(|s| !s.is_empty()) {
        eff.notes
            .push(trs!(USERS_THERE_ALSO_SELECTORS_RULES_PARENTHESES).into());
    }
    // Categories and their commands, in one pipeline.
    let cats: Vec<String> = run::<Value>(&mut c, &a(&["ACL", "CAT"]))
        .await
        .map(lines)
        .unwrap_or_default();
    let mut pipe = redis::pipe();
    for cat in &cats {
        pipe.cmd("ACL").arg("CAT").arg(cat);
    }
    let lists: Vec<Value> = tokio::time::timeout(TIMEOUT, pipe.query_async(&mut c))
        .await
        .map_err(|_| DbError::connection(trs!(USERS_REDIS_DIDNT_RESPOND_WITHIN_10_SECONDS)))?
        .map_err(map_err)?;
    let mut categories: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut all: Vec<String> = Vec::new();
    for (cat, v) in cats.iter().zip(lists) {
        let cmds: Vec<String> = lines(v)
            .into_iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        for c in &cmds {
            if !all.contains(c) {
                all.push(c.clone());
            }
        }
        categories.insert(cat.clone(), cmds);
    }
    let allowed = allowed_commands(attrs.commands.as_deref().unwrap_or(&[]), &categories, &all);
    let category_of = |cmd: &str| -> String {
        let base = cmd.split('|').next().unwrap_or(cmd);
        CATEGORY_ORDER
            .iter()
            .find(|c| {
                categories
                    .get(**c)
                    .is_some_and(|l| l.iter().any(|x| x == base))
            })
            .map(|c| (*c).to_owned())
            .unwrap_or_else(|| "other".into())
    };
    let mut raw_rows = Vec::new();
    for (cmd, rule) in &allowed {
        raw_rows.push((
            ObjectRef {
                kind: Some(ObjKind::Global),
                name: Some(format!("@{}", category_of(cmd))),
                ..Default::default()
            },
            cmd.clone(),
            Via {
                kind: ViaKind::Rule,
                role: Some(rule.clone()),
                path: vec![],
                active: attrs.enabled == Some(true),
                grantable: false,
            },
        ));
    }
    for k in attrs.keys.iter().flatten() {
        let (what, pattern) = key_rule(k);
        raw_rows.push((
            ObjectRef {
                kind: Some(ObjKind::Collection),
                name: Some(pattern),
                ..Default::default()
            },
            what.into(),
            Via {
                kind: ViaKind::Rule,
                role: Some(k.clone()),
                path: vec![],
                active: true,
                grantable: false,
            },
        ));
    }
    for ch in attrs.channels.iter().flatten() {
        raw_rows.push((
            ObjectRef {
                kind: Some(ObjKind::Schema),
                name: Some(ch.trim_start_matches('&').to_owned()),
                ..Default::default()
            },
            "PUBLISH / SUBSCRIBE".into(),
            Via {
                kind: ViaKind::Rule,
                role: Some(ch.clone()),
                path: vec![],
                active: true,
                grantable: false,
            },
        ));
    }
    eff.rows = group_effective(raw_rows);
    eff.notes.push(tr!(
        USERS_ALLOWS_ALLOWED_ALL_COUNT_TOTAL,
        allowed = allowed.keys().filter(|k| !k.contains('|')).count(),
        all_count = all.len()
    ));
    Ok(eff)
}

/// `%R~logs:*` → ("读", "logs:*").
pub fn key_rule(r: &str) -> (&'static str, String) {
    if let Some(p) = r.strip_prefix("%RW~") {
        (trs!(USERS_READ_WRITE), p.to_owned())
    } else if let Some(p) = r.strip_prefix("%R~") {
        (trs!(USERS_READ), p.to_owned())
    } else if let Some(p) = r.strip_prefix("%W~") {
        (trs!(USERS_WRITE), p.to_owned())
    } else {
        (trs!(USERS_READ_WRITE), r.trim_start_matches('~').to_owned())
    }
}

/// `ACL GETUSER` reply as `field: value` lines (password hashes shortened).
pub fn render_getuser(v: &Value) -> String {
    fn text(v: &Value) -> String {
        match v {
            Value::BulkString(b) => String::from_utf8_lossy(b).into_owned(),
            Value::SimpleString(s) => s.clone(),
            Value::Int(i) => i.to_string(),
            Value::Array(items) | Value::Set(items) => {
                items.iter().map(text).collect::<Vec<_>>().join(" ")
            }
            Value::Map(pairs) => pairs
                .iter()
                .map(|(k, v)| format!("{}={}", text(k), text(v)))
                .collect::<Vec<_>>()
                .join(" "),
            Value::Nil => "(nil)".into(),
            other => format!("{other:?}"),
        }
    }
    let pairs: Vec<(String, &Value)> = match v {
        Value::Array(items) => items
            .chunks(2)
            .filter_map(|c| Some((text(c.first()?), c.get(1)?)))
            .collect(),
        Value::Map(m) => m.iter().map(|(k, v)| (text(k), v)).collect(),
        _ => return text(v),
    };
    let mut out = String::new();
    for (k, v) in pairs {
        let val = if k == "passwords" {
            match v {
                Value::Array(items) | Value::Set(items) => items
                    .iter()
                    .map(|h| {
                        let h = text(h);
                        format!("{}…", &h[..h.len().min(8)])
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => text(v),
            }
        } else if k == "selectors" {
            match v {
                Value::Array(items) => items
                    .iter()
                    .map(|s| format!("({})", text(s)))
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => text(v),
            }
        } else {
            text(v)
        };
        out.push_str(&format!("{k}: {val}\n"));
    }
    out.trim_end().to_owned()
}

// ---- Commands -------------------------------------------------------------------------------

pub fn sha256_hex(pw: &str) -> String {
    let d = Sha256::digest(pw.as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn check_rule(r: &str, ok: impl Fn(&str) -> bool) -> DbResult<String> {
    let r = r.trim();
    if r.is_empty() || r.chars().any(char::is_whitespace) || !ok(r) {
        return Err(DbError::config(tr!(USERS_INVALID_RULE_R, r)));
    }
    Ok(r.to_owned())
}

fn command_rule(r: &str) -> DbResult<String> {
    check_rule(r, |s| {
        s.starts_with('+') || s.starts_with('-') || s == "allcommands" || s == "nocommands"
    })
}

fn key_pattern(r: &str) -> DbResult<String> {
    check_rule(r, |s| {
        s.starts_with('~') || s.starts_with('%') || s == "allkeys"
    })
}

fn channel_pattern(r: &str) -> DbResult<String> {
    check_rule(r, |s| s.starts_with('&') || s == "allchannels")
}

/// The rules of an `ACL SETUSER` for these attributes (only those given).
fn rules(a: &Attrs) -> DbResult<Vec<String>> {
    let mut out = Vec::new();
    if let Some(e) = a.enabled {
        out.push(if e { "on" } else { "off" }.to_owned());
    }
    if a.nopass == Some(true) {
        out.push("nopass".into());
    }
    if let Some(cmds) = &a.commands {
        out.push("nocommands".into());
        for c in cmds {
            out.push(command_rule(c)?);
        }
    }
    if let Some(keys) = &a.keys {
        out.push("resetkeys".into());
        for k in keys {
            out.push(key_pattern(k)?);
        }
    }
    if let Some(chs) = &a.channels {
        out.push("resetchannels".into());
        for c in chs {
            out.push(channel_pattern(c)?);
        }
    }
    Ok(out)
}

fn username(k: &PrincipalKey) -> DbResult<String> {
    let n = k.name.trim();
    if n.is_empty() || n.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(DbError::config(tr!(
            USERS_USER_NAME_CANT_EMPTY_CONTAIN,
            name = format!("{:?}", k.name)
        )));
    }
    Ok(n.to_owned())
}

/// `existing`: users the server has now (a new name must not be one of them: `ACL SETUSER`
/// would change that user instead of failing).
pub fn plan(
    changes: &[Change],
    existing: &[String],
    target: &RedisTarget,
    current: Option<&str>,
) -> Plan {
    let mut plan = Plan::default();
    let mk = |args: Vec<String>, danger: Option<String>| Stmt {
        text: super::masked(DbKind::Redis, &args.join(" "), &[]),
        body: Body::Redis(args),
        database: None,
        danger,
    };
    let (mut first, mut drops) = (Vec::new(), Vec::new());
    for c in changes {
        let r: DbResult<()> = (|| {
            match c {
                Change::Create {
                    key,
                    attrs,
                    password,
                    ..
                } => {
                    let name = username(key)?;
                    if existing.iter().any(|e| e == &name) {
                        return Err(DbError::config(tr!(USERS_USER_NAME_ALREADY_EXISTS, name)));
                    }
                    let mut args = a(&["ACL", "SETUSER"]);
                    args.push(name);
                    args.push("reset".into());
                    let mut a2 = attrs.clone();
                    if a2.enabled.is_none() {
                        a2.enabled = Some(true);
                    }
                    let mut rest = rules(&a2)?;
                    // `reset` already cleared commands / keys / channels.
                    rest.retain(|r| {
                        !matches!(r.as_str(), "nocommands" | "resetkeys" | "resetchannels")
                    });
                    match password.as_deref().filter(|p| !p.is_empty()) {
                        Some(pw) => args.push(format!("#{}", sha256_hex(pw))),
                        None if a2.nopass == Some(true) => {}
                        None => plan
                            .notes
                            .push(tr!(USERS_NAME_HAS_NO_PASSWORD_CANT, name = key.name)),
                    }
                    args.extend(rest);
                    first.push(mk(args, None));
                }
                Change::Alter { key, attrs } => {
                    let r = rules(attrs)?;
                    if !r.is_empty() {
                        let mut args = a(&["ACL", "SETUSER"]);
                        args.push(username(key)?);
                        args.extend(r);
                        if current == Some(key.name.as_str()) {
                            plan.notes.push(tr!(
                                USERS_NAME_ACCOUNT_CONNECTION_USES_BREAKING,
                                name = key.name
                            ));
                        }
                        first.push(mk(args, None));
                    }
                }
                Change::Password { key, password } => {
                    let mut args = a(&["ACL", "SETUSER"]);
                    args.push(username(key)?);
                    args.push("resetpass".into());
                    match password.as_deref().filter(|p| !p.is_empty()) {
                        Some(pw) => args.push(format!("#{}", sha256_hex(pw))),
                        None => plan
                            .notes
                            .push(tr!(USERS_NAME_CANT_LOG_ONCE_ALL, name = key.name)),
                    }
                    first.push(mk(args, None));
                }
                Change::Drop { key, .. } => {
                    let name = username(key)?;
                    if name == "default" {
                        return Err(DbError::config(trs!(USERS_DEFAULT_USER_CANT_DELETED_BUT)));
                    }
                    drops.push(mk(
                        vec!["ACL".into(), "DELUSER".into(), name.clone()],
                        Some(tr!(USERS_DELETE_USER_NAME_CONNECTIONS_LOGGED, name)),
                    ));
                }
                Change::Rename { .. } => {
                    return Err(DbError::unsupported(trs!(
                        USERS_REDIS_ACL_USERS_CANT_RENAMED
                    )))
                }
                _ => return Err(DbError::unsupported(trs!(USERS_REDIS_HAS_NO_SUCH_CHANGE))),
            }
            Ok(())
        })();
        if let Err(e) = r {
            plan.errors.push(e.message);
        }
    }
    plan.stmts = first;
    plan.stmts.extend(drops);
    if !plan.stmts.is_empty() {
        plan.warnings.extend(target.plan_notes());
    }
    plan
}

pub async fn existing_users(conn: &AnyConnection, ctx: &Ctx) -> DbResult<Vec<String>> {
    let (_, nodes) = targets(conn, ctx).await?;
    let (_, mut c) = nodes
        .first()
        .cloned()
        .ok_or_else(|| DbError::connection(trs!(USERS_NO_NODE_AVAILABLE)))?;
    run::<Vec<String>>(&mut c, &a(&["ACL", "USERS"])).await
}

/// `CONFIG GET aclfile`: `Some(true)` when an ACL file is configured, `None` when it cannot
/// be read.
pub async fn acl_file(c: &mut MultiplexedConnection) -> Option<bool> {
    let v: Vec<String> = run(c, &a(&["CONFIG", "GET", "aclfile"])).await.ok()?;
    Some(v.get(1).is_some_and(|f| !f.trim().is_empty()))
}

/// Whether any node has an ACL file (offer `ACL SAVE`); `None` when no node could tell.
pub async fn any_acl_file(nodes: &[(String, MultiplexedConnection)]) -> Option<bool> {
    let mut seen = None;
    for (_, c) in nodes {
        let mut c = c.clone();
        match acl_file(&mut c).await {
            Some(true) => return Some(true),
            Some(false) => seen = Some(false),
            None => {}
        }
    }
    seen
}

/// What `ACL SAVE` does on each node: `Run` where an ACL file is configured (or it cannot be
/// told), `NoFile` where none is (the command would only fail; the node's ACLs are lost when
/// it restarts unless its config file is rewritten).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveAction {
    Run,
    NoFile,
}

pub fn save_action(acl_file: Option<bool>) -> SaveAction {
    match acl_file {
        Some(false) => SaveAction::NoFile,
        _ => SaveAction::Run,
    }
}

pub async fn drop_check(
    conn: &AnyConnection,
    ctx: &Ctx,
    list: &UserList,
    user: &str,
) -> DbResult<DropCheck> {
    let (_, nodes) = targets(conn, ctx).await?;
    let mut check = DropCheck::default();
    let mut sessions = 0u64;
    for (_, node) in &nodes {
        let mut c = node.clone();
        if let Ok(text) = run::<String>(&mut c, &a(&["CLIENT", "LIST"])).await {
            sessions += text
                .lines()
                .filter(|l| l.split(' ').any(|f| f == format!("user={user}")))
                .count() as u64;
        }
    }
    check.sessions = sessions;
    if sessions > 0 {
        check
            .facts
            .push(tr!(USERS_SESSIONS_CONNECTIONS_LOGGED_NOW_ACL, sessions));
    }
    check.is_current = list.caps.current_user.as_deref() == Some(user);
    if nodes.len() > 1 {
        check.facts.push(tr!(
            USERS_DELETED_ONCE_EACH_NODES_COUNT,
            nodes_count = nodes.len()
        ));
    }
    check
        .facts
        .push(trs!(USERS_USER_DELETED_ALL_RULES_THERES).into());
    Ok(check)
}

/// `ACL DRYRUN user command args…` (Redis 7): whether the user may run it.
pub async fn dry_run(conn: &AnyConnection, ctx: &Ctx, user: &str, line: &str) -> DbResult<String> {
    let (_, nodes) = targets(conn, ctx).await?;
    let (_, mut c) = nodes
        .first()
        .cloned()
        .ok_or_else(|| DbError::connection(trs!(USERS_NO_NODE_AVAILABLE)))?;
    let argv = crate::drivers::redis::split_args(line).map_err(DbError::config)?;
    if argv.is_empty() {
        return Err(DbError::config(trs!(USERS_TYPE_COMMAND_E_G_GET)));
    }
    let mut args = a(&["ACL", "DRYRUN"]);
    args.push(user.to_owned());
    for x in argv {
        args.push(String::from_utf8_lossy(&x).into_owned());
    }
    run::<String>(&mut c, &args).await
}

/// Runs `args` on every target node; one result per node.
pub async fn on_nodes(
    nodes: &[(String, MultiplexedConnection)],
    args: &[String],
) -> Vec<(String, DbResult<()>)> {
    let mut out = Vec::new();
    for (addr, node) in nodes {
        let mut c = node.clone();
        out.push((addr.clone(), run::<Value>(&mut c, args).await.map(|_| ())));
    }
    out
}

/// Per-node results grouped by message (for a short summary).
pub fn summarize(results: &[(String, DbResult<()>)]) -> HashMap<String, Vec<String>> {
    let mut m: HashMap<String, Vec<String>> = HashMap::new();
    for (addr, r) in results {
        let k = match r {
            Ok(()) => "OK".to_owned(),
            Err(e) => e.message.clone(),
        };
        m.entry(k).or_default().push(addr.clone());
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acl_list_lines_are_parsed() {
        let (n, a) = parse_user("user alice on #e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 ~cache:* %R~logs:* resetchannels &news.* -@all +@read +config|get (~tmp:* +set)").unwrap();
        assert_eq!(n, "alice");
        assert_eq!(a.enabled, Some(true));
        assert_eq!(a.passwords, Some(1));
        assert_eq!(a.keys.as_deref().unwrap(), ["~cache:*", "%R~logs:*"]);
        assert_eq!(a.channels.as_deref().unwrap(), ["&news.*"]);
        assert_eq!(
            a.commands.as_deref().unwrap(),
            ["-@all", "+@read", "+config|get"]
        );
        assert_eq!(a.selectors.as_deref().unwrap(), ["(~tmp:* +set)"]);
        let (_, d) = parse_user("user default on nopass sanitize-payload ~* &* +@all").unwrap();
        assert_eq!(d.nopass, Some(true));
        assert_eq!(d.keys.as_deref().unwrap(), ["~*"]);
        assert!(parse_user("nonsense").is_none());
    }

    #[test]
    fn rules_apply_in_order() {
        let mut cats = BTreeMap::new();
        cats.insert("read".to_owned(), vec!["get".to_owned(), "hget".to_owned()]);
        cats.insert("write".to_owned(), vec!["set".to_owned(), "del".to_owned()]);
        cats.insert("admin".to_owned(), vec!["config".to_owned()]);
        let all = vec![
            "get".into(),
            "hget".into(),
            "set".into(),
            "del".into(),
            "config".into(),
        ];
        let r = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let got = allowed_commands(
            &r(&["+@all", "-@write", "+del", "-config", "+config|get"]),
            &cats,
            &all,
        );
        assert_eq!(
            got.keys().cloned().collect::<Vec<_>>(),
            vec!["config|get", "del", "get", "hget"]
        );
        assert_eq!(got["del"], "+del");
        assert_eq!(got["get"], "+@all");
        let got = allowed_commands(&r(&["+config|get", "-config"]), &cats, &all);
        assert!(got.is_empty());
        assert_eq!(key_rule("%R~logs:*"), ("读", "logs:*".to_owned()));
        assert_eq!(key_rule("~*"), ("读写", "*".to_owned()));
    }

    #[test]
    fn setuser_commands_hash_passwords() {
        let target = RedisTarget {
            mode: "cluster".into(),
            nodes: vec!["a:1".into(), "b:2".into()],
            ..Default::default()
        };
        let changes = vec![
            Change::Create {
                key: PrincipalKey::named("app"),
                role: false,
                attrs: Attrs {
                    commands: Some(vec!["+@read".into(), "-keys".into()]),
                    keys: Some(vec!["~app:*".into()]),
                    channels: Some(vec![]),
                    ..Default::default()
                },
                password: Some("secret".into()),
                roles: vec![],
                privileges: vec![],
            },
            Change::Alter {
                key: PrincipalKey::named("bob"),
                attrs: Attrs {
                    enabled: Some(false),
                    keys: Some(vec!["%R~logs:*".into()]),
                    ..Default::default()
                },
            },
            Change::Password {
                key: PrincipalKey::named("bob"),
                password: Some("n3w".into()),
            },
            Change::Drop {
                key: PrincipalKey::named("old"),
                role: false,
                reassign_to: None,
                drop_owned: false,
            },
        ];
        let p = plan(
            &changes,
            &["default".into(), "bob".into(), "old".into()],
            &target,
            None,
        );
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let t: Vec<&str> = p.stmts.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            t,
            vec![
                "ACL SETUSER app reset #*** on +@read -keys ~app:*",
                "ACL SETUSER bob off resetkeys %R~logs:*",
                "ACL SETUSER bob resetpass #***",
                "ACL DELUSER old",
            ]
        );
        let Body::Redis(args) = &p.stmts[0].body else {
            panic!()
        };
        assert_eq!(args[4], format!("#{}", sha256_hex("secret")));
        assert_eq!(
            sha256_hex("secret"),
            "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b"
        );
        assert!(p.warnings.iter().any(|n| n.contains("2 个节点")));
        // An existing name, `default`, and spaces are refused.
        let bad = vec![
            Change::Create {
                key: PrincipalKey::named("bob"),
                role: false,
                attrs: Attrs::default(),
                password: None,
                roles: vec![],
                privileges: vec![],
            },
            Change::Drop {
                key: PrincipalKey::named("default"),
                role: false,
                reassign_to: None,
                drop_owned: false,
            },
            Change::Alter {
                key: PrincipalKey::named("bob"),
                attrs: Attrs {
                    keys: Some(vec!["~a b".into()]),
                    ..Default::default()
                },
            },
        ];
        assert_eq!(plan(&bad, &["bob".into()], &target, None).errors.len(), 3);
    }

    #[test]
    fn getuser_is_rendered_without_full_hashes() {
        let v = Value::Array(vec![
            Value::BulkString(b"flags".to_vec()),
            Value::Array(vec![Value::BulkString(b"on".to_vec())]),
            Value::BulkString(b"passwords".to_vec()),
            Value::Array(vec![Value::BulkString(
                b"2bb80d537b1da3e38bd30361aa855686".to_vec(),
            )]),
            Value::BulkString(b"keys".to_vec()),
            Value::BulkString(b"~app:*".to_vec()),
        ]);
        assert_eq!(
            render_getuser(&v),
            "flags: on\npasswords: 2bb80d53…\nkeys: ~app:*"
        );
    }

    #[test]
    fn sentinel_preview_names_every_node_and_the_unreachable_ones() {
        let target = RedisTarget {
            mode: "sentinel".into(),
            nodes: vec![
                "10.0.0.1:6379".into(),
                "10.0.0.2:6379".into(),
                "10.0.0.3:6379".into(),
            ],
            unreachable: vec![Unreachable {
                node: "10.0.0.3:6379".into(),
                error: "3 秒内没有回应".into(),
            }],
            note: Some("哨兵模式：…".into()),
        };
        let changes = vec![Change::Alter {
            key: PrincipalKey::named("app"),
            attrs: Attrs {
                enabled: Some(false),
                ..Default::default()
            },
        }];
        let p = plan(&changes, &["app".to_owned()], &target, None);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert!(p
            .warnings
            .iter()
            .any(|n| n.contains("3 个节点")
                && n.contains("10.0.0.1:6379、10.0.0.2:6379、10.0.0.3:6379")));
        assert!(p
            .warnings
            .iter()
            .any(|n| n.starts_with("10.0.0.3:6379 现在连不上")));
        // Nothing to run: no node notes.
        assert!(plan(&[], &[], &target, None).warnings.is_empty());
    }

    #[test]
    fn acl_save_only_where_a_file_is_configured() {
        assert_eq!(save_action(Some(true)), SaveAction::Run);
        // Unknown (CONFIG refused by ACL): try, and report what the node says.
        assert_eq!(save_action(None), SaveAction::Run);
        assert_eq!(save_action(Some(false)), SaveAction::NoFile);
    }
}
