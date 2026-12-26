//! The only way the health check talks to MongoDB and Redis: every command is checked against
//! a fixed list of read-only commands before it is sent. Anything else is refused here and
//! never reaches the server.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use mongodb::bson::{Bson, Document};

use crate::error::{DbError, DbResult};

/// Per-command time limit (also sent to MongoDB as `maxTimeMS` where it applies).
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);

fn refused(what: &str) -> DbError {
    DbError::unsupported(tr!(HEALTH_COMMAND_NOT_ALLOWED, command = what))
}

// ---- Redis ---------------------------------------------------------------------------------

/// `CONFIG GET` parameters the check may read. Never `requirepass`, `masterauth` or anything
/// else that can hold a password.
pub const REDIS_CONFIG_PARAMS: &[&str] = &["protected-mode", "bind", "save", "appendonly", "port"];

/// INFO sections the check may read.
const REDIS_INFO_SECTIONS: &[&str] = &["server", "persistence", "keyspace", "replication"];

/// Whether `argv` is on the list. `user`: the connection's own user (`ACL GETUSER` only for it,
/// and for `default`, the user anyone gets without signing in; its passwords are dropped while
/// parsing like the own user's).
pub fn redis_allowed(argv: &[&str], user: &str) -> Result<(), DbError> {
    let name = argv.first().map(|s| s.to_ascii_uppercase()).unwrap_or_default();
    let sub = argv.get(1).map(|s| s.to_ascii_uppercase()).unwrap_or_default();
    let ok = match (name.as_str(), argv.len()) {
        ("INFO", 2) => REDIS_INFO_SECTIONS.contains(&argv.get(1).map(|s| s.to_ascii_lowercase()).unwrap_or_default().as_str()),
        ("CONFIG", 3) => sub == "GET" && argv.get(2).is_some_and(|p| REDIS_CONFIG_PARAMS.contains(&p.to_ascii_lowercase().as_str())),
        ("ACL", 2) => sub == "WHOAMI",
        ("ACL", 3) => sub == "GETUSER" && argv.get(2).is_some_and(|u| *u == user || *u == "default"),
        ("DBSIZE", 1) => true,
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(refused(&argv.iter().take(2).copied().collect::<Vec<_>>().join(" ")))
    }
}

/// Sends one allowed command.
pub async fn redis_run(
    conn: &mut redis::aio::MultiplexedConnection,
    argv: &[&str],
    user: &str,
) -> DbResult<redis::Value> {
    redis_allowed(argv, user)?;
    let mut cmd = redis::cmd(argv.first().copied().unwrap_or_default());
    for a in argv.iter().skip(1) {
        cmd.arg(*a);
    }
    tokio::time::timeout(COMMAND_TIMEOUT, cmd.query_async::<redis::Value>(conn))
        .await
        .map_err(|_| DbError::query(trs!(HEALTH_COMMAND_TIMED_OUT)).with_code("timeout"))?
        .map_err(crate::drivers::redis::map_err)
}

// ---- MongoDB -------------------------------------------------------------------------------

const MONGO_COMMANDS: &[&str] = &[
    "hello", "buildInfo", "connectionStatus", "listDatabases", "listCollections",
    "getCmdLineOpts", "count", "aggregate",
];

const MONGO_STAGES: &[&str] = &["$sample", "$project", "$limit"];

/// Whether the command document is on the list (first key) and, for `aggregate`, only
/// samples, projects and limits under a time limit.
pub fn mongo_allowed(cmd: &Document) -> Result<(), DbError> {
    let Some((name, _)) = cmd.iter().next() else {
        return Err(refused("{}"));
    };
    if !MONGO_COMMANDS.contains(&name.as_str()) {
        return Err(refused(name));
    }
    if name == "aggregate" {
        let Some(Bson::Array(stages)) = cmd.get("pipeline") else {
            return Err(refused("aggregate"));
        };
        for s in stages {
            let Bson::Document(d) = s else {
                return Err(refused("aggregate"));
            };
            if d.len() != 1 || !d.keys().all(|k| MONGO_STAGES.contains(&k.as_str())) {
                return Err(refused(&format!("aggregate {}", d.keys().next().map(String::as_str).unwrap_or("?"))));
            }
            // `$project` may only include or exclude fields, not compute them.
            if let Some(Bson::Document(p)) = d.get("$project") {
                if !p.values().all(|v| matches!(v, Bson::Int32(0 | 1) | Bson::Int64(0 | 1) | Bson::Boolean(_))) {
                    return Err(refused("aggregate $project"));
                }
            }
        }
        if !matches!(cmd.get("maxTimeMS"), Some(Bson::Int32(_) | Bson::Int64(_))) {
            return Err(refused("aggregate without maxTimeMS"));
        }
    }
    if cmd.keys().any(|k| k == "writeConcern" || k == "out" || k == "$out" || k == "$merge") {
        return Err(refused(name));
    }
    Ok(())
}

/// Runs one allowed command on `db`.
pub async fn mongo_run(client: &mongodb::Client, db: &str, cmd: Document) -> DbResult<Document> {
    mongo_allowed(&cmd)?;
    tokio::time::timeout(COMMAND_TIMEOUT + Duration::from_secs(1), client.database(db).run_command(cmd))
        .await
        .map_err(|_| DbError::query(trs!(HEALTH_COMMAND_TIMED_OUT)).with_code("timeout"))?
        .map_err(crate::drivers::mongodb::map_err)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mongodb::bson::doc;

    #[test]
    fn redis_list() {
        let ok: &[&[&str]] = &[
            &["INFO", "persistence"], &["info", "server"], &["CONFIG", "GET", "protected-mode"],
            &["config", "get", "save"], &["ACL", "WHOAMI"], &["ACL", "GETUSER", "app"], &["ACL", "GETUSER", "default"], &["DBSIZE"],
        ];
        for a in ok {
            assert!(redis_allowed(a, "app").is_ok(), "{a:?}");
        }
        let bad: &[&[&str]] = &[
            &["SET", "k", "v"], &["DEL", "k"], &["FLUSHALL"], &["FLUSHDB"], &["CONFIG", "SET", "save", ""],
            &["CONFIG", "GET", "requirepass"], &["CONFIG", "GET", "masterauth"], &["CONFIG", "GET", "*"],
            &["ACL", "LIST"], &["ACL", "GETUSER", "admin"], &["ACL", "GETUSER", "*"], &["ACL", "SETUSER", "app", "on"],
            &["EVAL", "return 1", "0"], &["SCAN", "0"], &["KEYS", "*"], &["INFO"], &["INFO", "all"],
            &["SHUTDOWN"], &["DEBUG", "SLEEP", "1"], &["CLIENT", "LIST"], &["MODULE", "LOAD", "x"],
            &["SAVE"], &["BGSAVE"], &["BGREWRITEAOF"], &[],
        ];
        for a in bad {
            assert!(redis_allowed(a, "app").is_err(), "{a:?}");
        }
    }

    #[test]
    fn mongo_list() {
        let ok = [
            doc! {"hello": 1}, doc! {"connectionStatus": 1, "showPrivileges": true},
            doc! {"listDatabases": 1, "nameOnly": true}, doc! {"getCmdLineOpts": 1},
            doc! {"aggregate": "users", "pipeline": [{"$sample": {"size": 200}}, {"$project": {"phone": 1, "_id": 0}}], "cursor": {"batchSize": 200}, "maxTimeMS": 3000},
        ];
        for c in ok {
            assert!(mongo_allowed(&c).is_ok(), "{c}");
        }
        let bad = [
            doc! {"insert": "users", "documents": [{"a": 1}]},
            doc! {"update": "users", "updates": []},
            doc! {"delete": "users", "deletes": []},
            doc! {"drop": "users"},
            doc! {"dropDatabase": 1},
            doc! {"createUser": "x", "pwd": "y", "roles": []},
            doc! {"findAndModify": "users"},
            doc! {"usersInfo": 1, "showCredentials": true},
            doc! {"aggregate": "users", "pipeline": [{"$sample": {"size": 1}}, {"$out": "x"}], "cursor": {}, "maxTimeMS": 1},
            doc! {"aggregate": "users", "pipeline": [{"$merge": {"into": "x"}}], "cursor": {}, "maxTimeMS": 1},
            doc! {"aggregate": "users", "pipeline": [{"$sample": {"size": 1}}], "cursor": {}},
            doc! {"aggregate": "users", "pipeline": [{"$project": {"x": {"$function": {"body": "1", "args": [], "lang": "js"}}}}], "cursor": {}, "maxTimeMS": 1},
            doc! {"aggregate": "users", "pipeline": [{"$lookup": {"from": "a"}}], "cursor": {}, "maxTimeMS": 1},
            doc! {"eval": "1"},
            doc! {},
        ];
        for c in bad {
            assert!(mongo_allowed(&c).is_err(), "{c}");
        }
    }
}
