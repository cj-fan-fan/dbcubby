//! The only way find talks to MongoDB and Redis: every command is checked
//! against a fixed list of reads before it is sent. Anything else is refused here and never
//! reaches the server, whatever the code around it asks for later.
//!
//! - Redis: find's own connection is restricted to [`redis_allowed`]
//!   ([`crate::drivers::redis::RedisConnection::restrict`]); the driver checks each command,
//!   those inside pipelines too, on every node and after reconnects. Signing in and choosing
//!   the database while connecting come before the check.
//! - MongoDB: find's commands are built as documents and run only through [`mongo_cursor`] /
//!   [`mongo_kill`], which check each one with [`mongo_allowed`] first. The `getMore` /
//!   `killCursors` that page a cursor opened here are the driver's.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use futures_util::TryStreamExt;
use mongodb::bson::{doc, Bson, Document, RawDocumentBuf};
use mongodb::options::RunCursorCommandOptions;

use crate::error::{DbError, DbResult};

fn refused(what: &str) -> String {
    tr!(FIND_COMMAND_NOT_ALLOWED, command = what)
}

// ---- Redis ---------------------------------------------------------------------------------

/// Commands find's Redis connection may send: name, and the subcommand when the name alone
/// isn't a read (`MEMORY USAGE`, not `MEMORY PURGE`). Each is a read of one key, a page of
/// key names, or the keyspace; `SELECT` / `ASKING` / `CLUSTER SLOTS` only route them.
pub const REDIS_COMMANDS: &[(&str, Option<&str>)] = &[
    ("SELECT", None),
    ("INFO", Some("KEYSPACE")),
    ("SCAN", None),
    ("TYPE", None),
    ("TTL", None),
    ("MEMORY", Some("USAGE")),
    ("OBJECT", Some("ENCODING")),
    ("STRLEN", None),
    ("HLEN", None),
    ("LLEN", None),
    ("SCARD", None),
    ("ZCARD", None),
    ("XLEN", None),
    ("GET", None),
    ("GETRANGE", None),
    ("HSCAN", None),
    ("SSCAN", None),
    ("ZRANGE", None),
    ("LRANGE", None),
    ("XRANGE", None),
    ("ASKING", None),
    ("CLUSTER", Some("SLOTS")),
];

/// Whether one command (`argv`: name first) is on [`REDIS_COMMANDS`]; `Err`: the refusal as
/// shown, naming the command (never its key or values).
pub fn redis_allowed(argv: &[&[u8]]) -> Result<(), String> {
    let word = |i: usize| argv.get(i).map(|b| String::from_utf8_lossy(b).to_ascii_uppercase()).unwrap_or_default();
    let name = word(0);
    let ok = REDIS_COMMANDS.iter().any(|(n, sub)| {
        *n == name
            && match sub {
                None => true,
                Some(s) => argv.len() >= 2 && word(1) == *s,
            }
    });
    if ok {
        Ok(())
    } else {
        // The subcommand only for the names that have one on the list: `GET` stays `GET`.
        let shown = if REDIS_COMMANDS.iter().any(|(n, s)| *n == name && s.is_some()) { format!("{name} {}", word(1)) } else { name };
        Err(refused(shown.trim()))
    }
}

// ---- MongoDB -------------------------------------------------------------------------------

/// Commands find may run on the searched database (`aggregate` only to count, see
/// [`MONGO_COUNT_STAGES`]); on `admin` only [`mongo_kill`]'s `$currentOp` and `killOp`.
pub const MONGO_COMMANDS: &[&str] = &["listCollections", "find", "aggregate"];
/// The stages of a count (what the driver's `countDocuments` sends).
pub const MONGO_COUNT_STAGES: &[&str] = &["$match", "$limit", "$group"];
/// The stages that list find's own running operations, to stop them.
pub const MONGO_CURRENT_OP_STAGES: &[&str] = &["$currentOp", "$match", "$project"];
/// Operators that run JavaScript on the server: never, anywhere in a command.
const MONGO_JS: &[&str] = &["$where", "$function", "$accumulator"];

fn has_js(b: &Bson) -> bool {
    match b {
        Bson::Document(d) => d.iter().any(|(k, v)| MONGO_JS.contains(&k.as_str()) || has_js(v)),
        Bson::Array(a) => a.iter().any(has_js),
        Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_) => true,
        _ => false,
    }
}

fn stages_within(cmd: &Document, allowed: &[&str]) -> Result<Vec<String>, String> {
    let Some(Bson::Array(stages)) = cmd.get("pipeline") else {
        return Err(refused("aggregate"));
    };
    let mut names = Vec::with_capacity(stages.len());
    for s in stages {
        let Bson::Document(d) = s else {
            return Err(refused("aggregate"));
        };
        let name = d.keys().next().cloned().unwrap_or_default();
        if d.len() != 1 || !allowed.contains(&name.as_str()) {
            return Err(refused(&format!("aggregate {}", if name.is_empty() { "?" } else { &name })));
        }
        names.push(name);
    }
    Ok(names)
}

/// Whether `cmd` may run on database `db`: its name (first key) on the list for that
/// database; `find` and `aggregate` with a time limit and `find` with a limit; a count's stages
/// only; nothing that writes (`$out`, `$merge`, `writeConcern`) or runs JavaScript.
pub fn mongo_allowed(db: &str, cmd: &Document) -> Result<(), String> {
    let Some((name, _)) = cmd.iter().next() else {
        return Err(refused("{}"));
    };
    let name = name.as_str();
    if has_js(&Bson::Document(cmd.clone())) {
        return Err(refused(&format!("{name} $where / $function")));
    }
    if cmd.keys().any(|k| k == "writeConcern" || k == "out" || k == "$out" || k == "$merge") {
        return Err(refused(name));
    }
    let timed = matches!(cmd.get("maxTimeMS"), Some(Bson::Int32(1..) | Bson::Int64(1..)));
    if db == "admin" {
        return match name {
            "aggregate" => {
                let stages = stages_within(cmd, MONGO_CURRENT_OP_STAGES)?;
                if cmd.get("aggregate") == Some(&Bson::Int32(1)) && stages.first().map(String::as_str) == Some("$currentOp") {
                    Ok(())
                } else {
                    Err(refused("aggregate"))
                }
            }
            "killOp" => Ok(()),
            _ => Err(refused(name)),
        };
    }
    if !MONGO_COMMANDS.contains(&name) {
        return Err(refused(name));
    }
    match name {
        "find" if !timed || !matches!(cmd.get("limit"), Some(Bson::Int32(1..) | Bson::Int64(1..))) => Err(refused("find")),
        "aggregate" => {
            let stages = stages_within(cmd, MONGO_COUNT_STAGES)?;
            if !timed || stages.iter().map(String::as_str).ne(MONGO_COUNT_STAGES.iter().copied()) {
                return Err(refused("aggregate"));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn not_allowed(why: String) -> DbError {
    DbError::unsupported(why).with_code(crate::drivers::redis::NOT_ALLOWED)
}

/// Runs one allowed command that answers with a cursor (`find`, `aggregate`,
/// `listCollections`), its documents as raw bytes. `comment` also goes on each `getMore`.
pub async fn mongo_cursor(client: &mongodb::Client, db: &str, cmd: Document, comment: Option<&str>, max_time: Option<Duration>) -> DbResult<mongodb::Cursor<RawDocumentBuf>> {
    mongo_allowed(db, &cmd).map_err(not_allowed)?;
    let database = client.database(db);
    let mut options = RunCursorCommandOptions::default();
    options.selection_criteria = database.selection_criteria().cloned();
    options.comment = comment.map(|c| Bson::String(c.to_owned()));
    options.max_time = max_time;
    let cursor = database.run_cursor_command(cmd).with_options(options).await.map_err(crate::drivers::mongodb::map_err)?;
    Ok(cursor.with_type::<RawDocumentBuf>())
}

/// Stops find's operations still running on the server (those carrying `tag` as their
/// comment): lists them with `$currentOp`, then `killOp` each. Best effort, like the driver's.
pub async fn mongo_kill(client: &mongodb::Client, tag: &str) {
    let admin = client.database("admin");
    for _ in 0..3 {
        let cmd = doc! {
            "aggregate": 1,
            "pipeline": [
                {"$currentOp": {}},
                // An explained command carries the tag inside `explain`.
                {"$match": {"$or": [{"command.comment": tag}, {"command.explain.comment": tag}]}},
                {"$project": {"opid": 1}},
            ],
            "cursor": {},
        };
        let Ok(cursor) = mongo_cursor(client, "admin", cmd, None, None).await else {
            return;
        };
        let Ok(ops) = cursor.try_collect::<Vec<_>>().await else {
            return;
        };
        if ops.is_empty() {
            return;
        }
        for op in ops {
            let Ok(Some(id)) = op.get("opid") else { continue };
            let Ok(id) = Bson::try_from(id) else { continue };
            let kill = doc! {"killOp": 1, "op": id};
            if mongo_allowed("admin", &kill).is_ok() {
                let _ = admin.run_command(kill).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn argv(line: &str) -> Vec<Vec<u8>> {
        line.split(' ').map(|w| w.as_bytes().to_vec()).collect()
    }

    fn redis(line: &str) -> Result<(), String> {
        let a = argv(line);
        let refs: Vec<&[u8]> = a.iter().map(Vec::as_slice).collect();
        redis_allowed(&refs)
    }

    #[test]
    fn redis_list() {
        for ok in [
            "SELECT 3",
            "info keyspace",
            "SCAN 0 MATCH *[aA]* COUNT 1000",
            "TYPE k",
            "TTL k",
            "MEMORY USAGE k SAMPLES 0",
            "OBJECT ENCODING k",
            "STRLEN k",
            "HLEN k",
            "LLEN k",
            "SCARD k",
            "ZCARD k",
            "XLEN k",
            "GET k",
            "GETRANGE k 0 65535",
            "HSCAN k 0 COUNT 100",
            "SSCAN k 0 COUNT 100",
            "ZRANGE k 0 99 WITHSCORES",
            "LRANGE k 0 99",
            "XRANGE k - + COUNT 101",
            "ASKING",
            "CLUSTER SLOTS",
        ] {
            assert!(redis(ok).is_ok(), "{ok}");
        }
        for (bad, shown) in [
            ("SET k v", "SET"),
            ("DEL k", "DEL"),
            ("UNLINK k", "UNLINK"),
            ("FLUSHDB", "FLUSHDB"),
            ("FLUSHALL ASYNC", "FLUSHALL"),
            ("EXPIRE k 1", "EXPIRE"),
            ("GETDEL k", "GETDEL"),
            ("GETEX k PX 1", "GETEX"),
            ("GETSET k v", "GETSET"),
            ("ZRANGESTORE d k 0 -1", "ZRANGESTORE"),
            ("EVAL return 1 0", "EVAL"),
            ("FCALL f 0", "FCALL"),
            ("MEMORY PURGE", "MEMORY PURGE"),
            ("OBJECT FREQ k", "OBJECT FREQ"),
            ("INFO all", "INFO ALL"),
            ("INFO", "INFO"),
            ("CONFIG GET requirepass", "CONFIG"),
            ("CONFIG SET requirepass hunter2", "CONFIG"),
            ("CLUSTER RESET", "CLUSTER RESET"),
            ("KEYS *", "KEYS"),
            ("AUTH hunter2", "AUTH"),
            ("MIGRATE h 1 k 0 1", "MIGRATE"),
            ("DUMP k", "DUMP"),
            ("RESTORE k 0 x", "RESTORE"),
            ("SHUTDOWN", "SHUTDOWN"),
            ("CLIENT KILL ID 1", "CLIENT"),
            ("MULTI", "MULTI"),
            ("", ""),
            ("查找", "查找"),
            ("🔑 k", "🔑"),
        ] {
            let e = redis(bad).unwrap_err();
            assert!(e.contains(shown), "{bad}: {e}");
            // The key, values and passwords aren't in the refusal.
            assert!(!e.contains("hunter2") && !e.contains(" k ") && !e.ends_with(" k"), "{bad}: {e}");
        }
    }

    #[test]
    fn mongo_list() {
        let ok = [
            ("v", doc! {"listCollections": 1, "nameOnly": true, "authorizedCollections": true}),
            ("v", doc! {"find": "c", "filter": {}, "sort": {"_id": 1}, "limit": 100i64, "maxTimeMS": 15000i64, "comment": "t"}),
            ("v", doc! {"find": "c", "filter": {"$or": [{"a": "x"}, {"b.c": {"$regex": "^x$", "$options": "i"}}]}, "projection": {"_id": 1}, "limit": 1i64, "singleBatch": true, "maxTimeMS": 15000i64}),
            ("v", doc! {"aggregate": "c", "pipeline": [{"$match": {"a": "x"}}, {"$limit": 1001i64}, {"$group": {"_id": 1, "n": {"$sum": 1}}}], "cursor": {}, "maxTimeMS": 15000i64}),
            ("admin", doc! {"aggregate": 1, "pipeline": [{"$currentOp": {}}, {"$match": {"command.comment": "t"}}, {"$project": {"opid": 1}}], "cursor": {}}),
            ("admin", doc! {"killOp": 1, "op": 12}),
        ];
        for (db, cmd) in ok {
            assert_eq!(mongo_allowed(db, &cmd), Ok(()), "{db} {cmd}");
        }
        let bad = [
            ("v", doc! {"insert": "c", "documents": [{"a": 1}]}, "insert"),
            ("v", doc! {"update": "c", "updates": []}, "update"),
            ("v", doc! {"delete": "c", "deletes": []}, "delete"),
            ("v", doc! {"findAndModify": "c", "remove": true}, "findAndModify"),
            ("v", doc! {"drop": "c"}, "drop"),
            ("v", doc! {"dropDatabase": 1}, "dropDatabase"),
            ("v", doc! {"createUser": "u", "pwd": "hunter2", "roles": []}, "createUser"),
            ("v", doc! {"count": "c"}, "count"),
            ("v", doc! {"distinct": "c", "key": "a"}, "distinct"),
            ("v", doc! {"killOp": 1, "op": 12}, "killOp"),
            ("v", doc! {"find": "c", "filter": {}, "maxTimeMS": 15000i64}, "find"),
            ("v", doc! {"find": "c", "filter": {}, "limit": 1i64}, "find"),
            ("v", doc! {"find": "c", "filter": {"$where": "sleep(1000)"}, "limit": 1i64, "maxTimeMS": 1i64}, "$where"),
            ("v", doc! {"find": "c", "filter": {"$expr": {"$function": {"body": "x", "args": [], "lang": "js"}}}, "limit": 1i64, "maxTimeMS": 1i64}, "$function"),
            ("v", doc! {"aggregate": "c", "pipeline": [{"$match": {}}, {"$out": "d"}], "cursor": {}, "maxTimeMS": 1i64}, "$out"),
            ("v", doc! {"aggregate": "c", "pipeline": [{"$match": {}}, {"$merge": "d"}], "cursor": {}, "maxTimeMS": 1i64}, "$merge"),
            ("v", doc! {"aggregate": "c", "pipeline": [{"$match": {}}, {"$limit": 1}, {"$group": {"_id": 1}}], "cursor": {}}, "aggregate"),
            ("v", doc! {"aggregate": "c", "pipeline": [{"$currentOp": {}}], "cursor": {}, "maxTimeMS": 1i64}, "$currentOp"),
            ("v", doc! {"aggregate": "c", "pipeline": [{"$match": {}, "$limit": 1}], "cursor": {}, "maxTimeMS": 1i64}, "aggregate"),
            ("admin", doc! {"aggregate": 1, "pipeline": [{"$match": {}}], "cursor": {}}, "aggregate"),
            ("admin", doc! {"aggregate": 1, "pipeline": [{"$currentOp": {}}, {"$out": "x"}], "cursor": {}}, "$out"),
            ("admin", doc! {"find": "system.users", "filter": {}, "limit": 1i64, "maxTimeMS": 1i64}, "find"),
            ("admin", doc! {"shutdown": 1}, "shutdown"),
            ("v", doc! {}, "{}"),
            ("v", doc! {"查找": 1}, "查找"),
            ("v", doc! {"🔑": 1}, "🔑"),
        ];
        for (db, cmd, shown) in bad {
            let e = mongo_allowed(db, &cmd).unwrap_err();
            assert!(e.contains(shown), "{db} {cmd}: {e}");
            assert!(!e.contains("hunter2"), "{e}");
        }
    }
}
