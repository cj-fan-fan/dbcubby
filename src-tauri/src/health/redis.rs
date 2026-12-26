//! Redis checks; every command goes through [`super::guard::redis_run`]. `ACL GETUSER` is
//! read for the connection's own user only, and its `passwords` field is dropped while parsing.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use redis::Value;

use super::guard::redis_run;
use super::model::{CheckResult, Finding, Level, Target};
use super::{Out, Session};
use crate::error::{DbError, DbResult};

/// What the server says about the connection's user.
#[derive(Debug, Clone, Default)]
pub struct Acl {
    pub flags: Vec<String>,
    pub commands: String,
    pub keys: String,
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::BulkString(b) => Some(String::from_utf8_lossy(b).into_owned()),
        Value::SimpleString(s) => Some(s.clone()),
        Value::VerbatimString { text, .. } => Some(text.clone()),
        Value::Int(i) => Some(i.to_string()),
        _ => None,
    }
}

fn items(v: &Value) -> Vec<&Value> {
    match v {
        Value::Array(a) | Value::Set(a) => a.iter().collect(),
        _ => Vec::new(),
    }
}

/// `[k, v, k, v…]` or a RESP3 map as pairs.
fn pairs(v: &Value) -> Vec<(String, &Value)> {
    match v {
        Value::Map(m) => m.iter().filter_map(|(k, v)| text(k).map(|k| (k, v))).collect(),
        Value::Array(a) => a.chunks(2).filter_map(|c| match c {
            [k, v] => text(k).map(|k| (k, v)),
            _ => None,
        }).collect(),
        _ => Vec::new(),
    }
}

/// Parses `ACL GETUSER`: flags, commands, keys; passwords are not kept.
pub fn parse_acl(v: &Value) -> Acl {
    let mut acl = Acl::default();
    for (k, val) in pairs(v) {
        match k.as_str() {
            "flags" => acl.flags = items(val).into_iter().filter_map(text).collect(),
            "commands" => acl.commands = text(val).unwrap_or_default(),
            "keys" => {
                acl.keys = match val {
                    Value::Array(_) | Value::Set(_) => items(val).into_iter().filter_map(text).collect::<Vec<_>>().join(" "),
                    other => text(other).unwrap_or_default(),
                }
            }
            _ => {} // "passwords", selectors…: not kept
        }
    }
    acl
}

fn config_value(v: &Value) -> Option<String> {
    pairs(v).into_iter().next().and_then(|(_, v)| text(v))
}

async fn conn(s: &mut Session<'_>) -> DbResult<redis::aio::MultiplexedConnection> {
    let c = s.conn().await?;
    c.key_value()?.redis_conn().ok_or_else(|| DbError::unsupported("redis"))
}

pub async fn context(s: &mut Session<'_>) -> DbResult<Out> {
    let mut c = conn(s).await?;
    let user = match redis_run(&mut c, &["ACL", "WHOAMI"], "").await {
        Ok(v) => text(&v).unwrap_or_else(|| "default".into()),
        Err(e) if e.kind == crate::error::ErrorKind::Connection => return Err(e),
        // Only a server without the command is "before Redis 6, no ACL"; refused (NOPERM) or
        // anything else is not known.
        Err(e) if super::reason_of(&e).0 == super::model::Reason::DisabledCommand => {
            s.ctx.extra.redis_no_acl = true;
            "default".into()
        }
        Err(_) => "default".into(),
    };
    s.ctx.extra.redis_user = user.clone();
    if !s.ctx.extra.redis_no_acl {
        if let Ok(v) = redis_run(&mut c, &["ACL", "GETUSER", &user], &user).await {
            s.ctx.extra.redis_acl = Some(parse_acl(&v));
        }
    }
    if let Ok(v) = redis_run(&mut c, &["INFO", "server"], &user).await {
        let info = text(&v).unwrap_or_default();
        s.ctx.server_version = crate::server_status::redis::parse_info(&info).get("redis_version").cloned();
    }
    let bind = redis_run(&mut c, &["CONFIG", "GET", "bind"], &user).await.ok().and_then(|v| config_value(&v));
    let protected = redis_run(&mut c, &["CONFIG", "GET", "protected-mode"], &user).await.ok().and_then(|v| config_value(&v));
    s.ctx.server_bind = match (bind, protected) {
        (Some(b), Some(p)) => Some(format!("bind {} · protected-mode {p}", if b.is_empty() { "*" } else { &b })),
        (Some(b), None) => Some(format!("bind {b}")),
        (None, Some(p)) => Some(format!("protected-mode {p}")),
        (None, None) => None,
    };
    let nopass = |a: &Acl| a.flags.iter().any(|f| f == "on") && a.flags.iter().any(|f| f == "nopass");
    s.ctx.open_access = match &s.ctx.extra.redis_acl {
        Some(a) if nopass(a) => Some(true),
        Some(_) if user == "default" => Some(false),
        // Signed in as another user: anyone not signing in is `default`. Its flags tell.
        Some(_) => match redis_run(&mut c, &["ACL", "GETUSER", "default"], &user).await {
            Ok(v) => {
                let open = nopass(&parse_acl(&v));
                if open {
                    s.ctx.extra.open_user = Some("default".to_owned());
                }
                Some(open)
            }
            Err(_) => None,
        },
        None if s.ctx.extra.redis_no_acl => Some(!s.ctx.has_password),
        // Got in without a password: that is the answer. Otherwise not known.
        None if !s.ctx.has_password => Some(true),
        None => None,
    };
    Ok(Out::default())
}

pub async fn account(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    let unrestricted = match &s.ctx.extra.redis_acl {
        Some(a) => {
            // `+@all -flushall` is still everything that matters; taking away whole categories
            // (`-@dangerous`, `-@admin`, `-@write`) is a real limit.
            let all_cmds = a.commands.split_whitespace().any(|c| c == "+@all" || c == "allcommands")
                && !a.commands.split_whitespace().any(|c| c.starts_with("-@"));
            let all_keys = a.flags.iter().any(|f| f == "allkeys") || a.keys.split_whitespace().any(|k| k == "~*" || k == "%RW~*");
            all_cmds && all_keys
        }
        None => s.ctx.extra.redis_no_acl,
    };
    if unrestricted {
        let mut f = Finding::new("superuser_account", Level::Warn, Target { setting: Some(s.ctx.extra.redis_user.clone()), ..Default::default() });
        if s.ctx.extra.redis_no_acl {
            f = f.fact("noAcl", true);
        }
        if let Some(p) = &s.ctx.project {
            f = f.fact("projectSource", p.source.clone());
        }
        out.found("superuser_account", vec![f], None, None);
    } else if s.ctx.extra.redis_acl.is_none() {
        out.not_checked("superuser_account", super::model::Reason::NoPermission, Some("ACL GETUSER"));
    } else {
        out.push(CheckResult::ok("superuser_account"));
    }
    Ok(out)
}

/// redis_no_persistence: RDB snapshots and the AOF both off.
pub async fn persistence(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    let user = s.ctx.extra.redis_user.clone();
    let mut c = conn(s).await?;
    let save = redis_run(&mut c, &["CONFIG", "GET", "save"], &user).await;
    let aof = redis_run(&mut c, &["CONFIG", "GET", "appendonly"], &user).await;
    match (save, aof) {
        (Ok(sv), Ok(av)) => {
            let save = config_value(&sv).unwrap_or_default();
            let aof = config_value(&av).unwrap_or_default();
            if save.trim().is_empty() && aof.eq_ignore_ascii_case("no") {
                out.found("redis_no_persistence", vec![Finding::new("redis_no_persistence", Level::Danger, Target { setting: Some("save / appendonly".into()), ..Default::default() })], None, None);
            } else {
                out.found("redis_no_persistence", Vec::new(), None, None);
            }
        }
        (Err(e), _) | (_, Err(e)) => {
            out.failed("redis_no_persistence", &e);
            if let Some(p) = s.ctx.provider.as_ref().and_then(|p| serde_json::to_value(p.provider).ok()) {
                if let Some(r) = out.checks.last_mut() {
                    r.facts.insert("provider".into(), p);
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn bs(s: &str) -> Value {
        Value::BulkString(s.as_bytes().to_vec())
    }

    #[test]
    fn acl_parsing_drops_passwords() {
        let v = Value::Array(vec![
            bs("flags"), Value::Array(vec![bs("on"), bs("nopass"), bs("allkeys")]),
            bs("passwords"), Value::Array(vec![bs("5e884898da28047151d0e56f8dc6292773603d0d6aabbdd62a11ef721d1542d8")]),
            bs("commands"), bs("+@all"),
            bs("keys"), bs("~*"),
        ]);
        let a = parse_acl(&v);
        assert_eq!(a.flags, vec!["on", "nopass", "allkeys"]);
        assert_eq!(a.commands, "+@all");
        assert_eq!(a.keys, "~*");
        assert!(!format!("{a:?}").contains("5e8848"));
        assert_eq!(config_value(&Value::Array(vec![bs("save"), bs("")])).as_deref(), Some(""));
    }
}
