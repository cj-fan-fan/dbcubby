//! The Redis tools. A command an agent sends runs only when the server's `COMMAND INFO`
//! marks it `readonly` (and not `write` / `admin`) and it is not on the deny list
//! ([`super::guard::redis`]). Keys matching a sensitive pattern never show their value. Big
//! keys are read a page at a time, marked as truncated.

use std::time::Instant;

use serde_json::{json, Map, Value as Json};

use super::guard::redis::{command_name, denied as redis_denied, flags_allow, from_module, keys_named, known_module_read, no_contents, CommandName};
use super::output::{cut_text, DATA_NOTE};
use super::redismodules::Bounded;
use super::sensitive::HIDDEN;
use super::{arg_int, arg_str, denied, deny, req_str, Ctx, Reply, TIMEOUT};
use crate::drivers::keyvalue::{KvBytes, ReadRequest, Resp, ScanRequest, ValuePage};
use crate::drivers::redis::split_args;
use crate::error::{DbError, DbResult};

fn db_of(ctx: &Ctx<'_>, args: &Json) -> DbResult<u32> {
    let v = arg_int(args, "db")
        .or_else(|| arg_int(args, "database"))
        .or_else(|| {
            ctx.cfg
                .database
                .as_deref()
                .and_then(|d| d.trim().parse().ok())
        })
        .unwrap_or(0);
    u32::try_from(v).map_err(|_| DbError::config(tras!(AGENT_MCP_DB_SHOULD_0_POSITIVE_INTEGER)))
}

/// One argument quoted the way `split_args` reads it back.
pub fn quote_arg(a: &[u8]) -> String {
    let mut s = String::from("\"");
    for &b in a {
        match b {
            b'"' => s.push_str("\\\""),
            b'\\' => s.push_str("\\\\"),
            0x20..=0x7e => s.push(b as char),
            _ => s.push_str(&format!("\\x{b:02x}")),
        }
    }
    s.push('"');
    s
}

fn kv_text(k: &KvBytes) -> String {
    match k {
        KvBytes::Text(s) => s.clone(),
        KvBytes::Binary { hex } => format!("0x{hex}"),
    }
}

fn kv_json(k: &KvBytes, max: usize, cut: &mut bool) -> Json {
    match k {
        KvBytes::Text(s) => {
            let (t, c) = cut_text(s, max);
            *cut |= c;
            json!(t)
        }
        KvBytes::Binary { hex } => {
            let (t, c) = cut_text(hex, max);
            *cut |= c;
            json!({"hex": t})
        }
    }
}

/// A reply as plain JSON.
fn resp_json(r: &Resp, max: usize, cut: &mut bool) -> Json {
    match r {
        Resp::Nil => Json::Null,
        Resp::Int { v } => v
            .parse::<i64>()
            .map(Json::from)
            .unwrap_or_else(|_| json!(v)),
        Resp::Str { v } => kv_json(v, max, cut),
        Resp::Status { v } => json!(v),
        Resp::Error { v } => json!({"error": v}),
        Resp::Double { v } => json!(v),
        Resp::Bool { v } => json!(v),
        Resp::Array { items, omitted } | Resp::Set { items, omitted } => {
            *cut |= *omitted > 0;
            Json::Array(items.iter().map(|i| resp_json(i, max, cut)).collect())
        }
        Resp::Map { entries, omitted } => {
            *cut |= *omitted > 0;
            Json::Array(
                entries
                    .iter()
                    .map(|(k, v)| json!([resp_json(k, max, cut), resp_json(v, max, cut)]))
                    .collect(),
            )
        }
    }
}

pub(super) fn resp_strings(r: &Resp) -> Vec<Vec<u8>> {
    match r {
        Resp::Str { v } => v.to_vec().map(|b| vec![b]).unwrap_or_default(),
        Resp::Status { v } => vec![v.as_bytes().to_vec()],
        Resp::Array { items, .. } | Resp::Set { items, .. } => {
            items.iter().flat_map(resp_strings).collect()
        }
        _ => Vec::new(),
    }
}

/// `COMMAND INFO` flags of a command, or of its subcommand when it has some (Redis 7+, modules),
/// cached per connection. Empty: the server doesn't know it.
async fn flags(
    ctx: &Ctx<'_>,
    kv: &dyn crate::drivers::KeyValueConnection,
    db: u32,
    (name, sub): &CommandName,
    argv: &[Vec<u8>],
) -> DbResult<Vec<String>> {
    let name = name.to_ascii_lowercase();
    let module = name.contains('.');
    // A module's command: whether it has subcommands is only in the reply.
    let sub = match sub {
        None if module => argv.get(1).filter(|a| a.len() <= 64 && a.iter().all(u8::is_ascii_graphic)).map(|a| String::from_utf8_lossy(a).into_owned()),
        sub => sub.clone(),
    };
    let full = sub.map(|s| format!("{name}|{}", s.to_ascii_lowercase()));
    let cached = |key: &String| ctx.agent.redis_flags.lock().unwrap().get(&(ctx.cfg.id.clone(), key.clone())).cloned();
    let known = match &full {
        Some(full) => cached(full).or_else(|| module.then(|| cached(&name)).flatten()),
        None => cached(&name),
    };
    if let Some(f) = known {
        return Ok(f);
    }
    let mut line = format!("COMMAND INFO {}", quote_arg(name.as_bytes()));
    if let Some(full) = &full {
        line.push(' ');
        line.push_str(&quote_arg(full.as_bytes()));
    }
    let reply = kv.command(db, &line).await?.reply;
    let (out, all_of_it) = flags_in(&reply, module);
    let key = if all_of_it { name } else { full.unwrap_or(name) };
    ctx.agent.redis_flags.lock().unwrap().insert((ctx.cfg.id.clone(), key), out.clone());
    Ok(out)
}

/// The flags in a reply to `COMMAND INFO name [name|sub]`: the subcommand's when the server knows
/// it (Redis 7+), and whether they are those of every call of the command, whatever comes after
/// its name. A module's command with subcommands (`module`) that doesn't know this one has none:
/// its own flags say nothing about it.
pub(super) fn flags_in(reply: &Resp, module: bool) -> (Vec<String>, bool) {
    let list = |r: Option<&Resp>| match r {
        Some(Resp::Array { items, .. }) => items.clone(),
        _ => Vec::new(),
    };
    let entries: Vec<Vec<Resp>> = list(Some(reply)).iter().map(|e| list(Some(e))).filter(|e| !e.is_empty()).collect();
    let Some(entry) = entries.last() else {
        return (Vec::new(), false);
    };
    let alone = module && entries.len() == 1;
    if alone && !list(entry.get(9)).is_empty() {
        return (Vec::new(), false);
    }
    let flags = entry.get(2).map(resp_strings).unwrap_or_default();
    (flags.into_iter().map(|b| String::from_utf8_lossy(&b).to_ascii_lowercase()).collect(), alone)
}

/// Commands whose reply stays small whatever the size of the keys they read.
const SMALL_REPLY: &[&str] = &[
    "EXISTS",
    "TYPE",
    "TTL",
    "PTTL",
    "EXPIRETIME",
    "PEXPIRETIME",
    "STRLEN",
    "LLEN",
    "SCARD",
    "HLEN",
    "ZCARD",
    "XLEN",
    "SISMEMBER",
    "SMISMEMBER",
    "HEXISTS",
    "HSTRLEN",
    "HGET",
    "HMGET",
    "ZSCORE",
    "ZMSCORE",
    "ZRANK",
    "ZREVRANK",
    "ZCOUNT",
    "ZLEXCOUNT",
    "LINDEX",
    "GETBIT",
    "BITCOUNT",
    "BITPOS",
    "PFCOUNT",
    "GEOPOS",
    "GEODIST",
    "GEOHASH",
    "SINTERCARD",
    "OBJECT",
    "MEMORY",
    "DBSIZE",
    "TIME",
    "PING",
    "ECHO",
    "RANDOMKEY",
    "LASTSAVE",
    "ROLE",
    "TOUCH",
    "BITFIELD_RO",
    "HTTL",
    "HPTTL",
    "HEXPIRETIME",
    "HPEXPIRETIME",
    "HPERSIST",
    "COMMAND",
];

/// Most keys one command may touch (each one's size is looked up).
const MAX_KEYS: usize = 50;

fn num(a: Option<&Vec<u8>>) -> Option<i64> {
    a.and_then(|b| std::str::from_utf8(b).ok())
        .and_then(|s| s.trim().parse().ok())
}

fn arg(s: impl ToString) -> Vec<u8> {
    s.to_string().into_bytes()
}

/// `[start, stop]` of a list / sorted set of `len` items, cut to at most `max` items.
fn clamp_range(start: i64, stop: i64, len: i64, max: i64) -> (i64, i64) {
    let s = if start < 0 {
        (len + start).max(0)
    } else {
        start
    };
    let e = if stop < 0 {
        len + stop
    } else {
        stop.min(len.max(1) - 1)
    };
    if e < s {
        return (s, e);
    }
    (s, e.min(s.saturating_add(max - 1)))
}

/// The options a command may have after its keys and ranges, each with how many arguments follow.
type Options = &'static [(&'static str, usize)];

const SCAN_OPTIONS: Options = &[("MATCH", 1), ("COUNT", 1), ("TYPE", 1), ("NOVALUES", 0), ("NOSCORES", 0)];
const LPOS_OPTIONS: Options = &[("RANK", 1), ("COUNT", 1), ("MAXLEN", 1)];
const XRANGE_OPTIONS: Options = &[("COUNT", 1)];
const ZRANGE_OPTIONS: Options =
    &[("BYSCORE", 0), ("BYLEX", 0), ("REV", 0), ("LIMIT", 2), ("WITHSCORES", 0)];

/// Every option `word` in `argv` from position `from`, read the way Redis reads them: from left to
/// right with what belongs to each (`MATCH COUNT` is a pattern), upper or lower case, up to the
/// first `\x00` of the word, and a later one takes the place of an earlier one.
fn options(argv: &[Vec<u8>], from: usize, known: Options, word: &str) -> Vec<usize> {
    let mut found = Vec::new();
    let mut i = from;
    while let Some(a) = argv.get(i) {
        let read = a.split(|b| *b == 0).next().unwrap_or_default();
        let option = known.iter().find(|(name, _)| read.eq_ignore_ascii_case(name.as_bytes()));
        if option.is_some_and(|(name, _)| *name == word) {
            found.push(i);
        }
        i += 1 + option.map_or(0, |(_, args)| *args);
    }
    found
}

/// Sets the number `after` each option `word` to `max` unless `fits`. Whether one was changed.
fn clamp_options(argv: &mut [Vec<u8>], at: &[usize], after: usize, max: i64, fits: impl Fn(i64) -> bool) -> bool {
    let mut changed = false;
    for i in at {
        if let Some(n) = argv.get_mut(i + after) {
            if num(Some(n)).is_none_or(|v| !fits(v)) {
                *n = arg(max);
                changed = true;
            }
        }
    }
    changed
}

/// Keeps a command's reply within the limits before it runs: count and range arguments are
/// cut to the row limit (the agent is told), and any other command that may return a key's
/// whole contents runs only when the keys it reads are small enough — reading the reply
/// first and cutting it afterwards would already have cost the server and the app the
/// memory. Returns the command to send and a note about what was changed.
async fn bound(
    ctx: &Ctx<'_>,
    kv: &dyn crate::drivers::KeyValueConnection,
    db: u32,
    name: &str,
    mut argv: Vec<Vec<u8>>,
    keys: &[Vec<u8>],
    module: bool,
) -> DbResult<(Vec<Vec<u8>>, Option<String>)> {
    let max = ctx.limits.max_rows.max(1) as i64;
    let max_bytes = ctx.limits.max_bytes as i64;
    let too_big = |what: String| {
        Err(deny(
            tra!(
                AGENT_MCP_WHAT_MORE_THAN_AGENTS_CAN,
                what,
                max,
                max_kb = max_bytes / 1024
            ),
            tras!(AGENT_MCP_READ_PAGE_PAGE_GET_KEY),
        ))
    };
    if keys.len() > MAX_KEYS {
        return Err(deny(
            tra!(
                AGENT_MCP_COMMAND_INVOLVES_KEYS_COUNT_KEYS,
                keys_count = keys.len(),
                MAX_KEYS
            ),
            tras!(AGENT_MCP_SPLIT_INTO_SEVERAL_CALLS),
        ));
    }
    if module {
        match super::redismodules::bound(ctx, kv, db, name, argv).await? {
            Bounded::Run(argv, note) => return Ok((argv, note)),
            Bounded::ByKeys(a) => argv = a,
        }
    }
    let len_of = |info: &crate::drivers::keyvalue::KeyInfo| info.length.unwrap_or(0) as i64;
    let mut note = None;
    let mut cut = |what: &str| note = Some(tra!(AGENT_MCP_WHAT_WAS_LOWERED_LIMIT_MAX, what, max));
    match name {
        "SCAN" | "HSCAN" | "SSCAN" | "ZSCAN" => {
            let at = options(&argv, if name == "SCAN" { 2 } else { 3 }, SCAN_OPTIONS, "COUNT");
            if clamp_options(&mut argv, &at, 1, 1000, |n| (1..=1000).contains(&n)) {
                cut("COUNT ");
            }
            return Ok((argv, note));
        }
        "SRANDMEMBER" | "ZRANDMEMBER" | "HRANDFIELD" => {
            if let Some(n) = num(argv.get(2)) {
                if n.abs() > max {
                    argv[2] = arg(if n < 0 { -max } else { max });
                    cut("count ");
                }
            }
            return Ok((argv, note));
        }
        "LPOS" => {
            let at = options(&argv, 3, LPOS_OPTIONS, "COUNT");
            if clamp_options(&mut argv, &at, 1, max, |n| n != 0 && n <= max) {
                cut("COUNT ");
            }
            return Ok((argv, note));
        }
        "XRANGE" | "XREVRANGE" => {
            let at = options(&argv, 4, XRANGE_OPTIONS, "COUNT");
            if at.is_empty() {
                argv.push(arg("COUNT"));
                argv.push(arg(max));
                cut("COUNT ");
            } else if clamp_options(&mut argv, &at, 1, max, |n| (0..=max).contains(&n)) {
                cut("COUNT ");
            }
            return Ok((argv, note));
        }
        "ZRANGEBYSCORE" | "ZREVRANGEBYSCORE" | "ZRANGEBYLEX" | "ZREVRANGEBYLEX" => {
            limit_clause(&mut argv, 4, max, &mut cut);
            return Ok((argv, note));
        }
        "ZRANGE" if ["BYSCORE", "BYLEX"].iter().any(|w| !options(&argv, 4, ZRANGE_OPTIONS, w).is_empty()) => {
            limit_clause(&mut argv, 4, max, &mut cut);
            return Ok((argv, note));
        }
        "LRANGE" | "ZRANGE" | "ZREVRANGE" => {
            let (Some(s), Some(e), Some(k)) = (num(argv.get(2)), num(argv.get(3)), argv.get(1))
            else {
                return Ok((argv, note));
            };
            let len = len_of(&kv.key_info(db, &KvBytes::from_vec(k.clone())).await?);
            let (os, oe) = clamp_range(s, e, len, i64::MAX);
            if oe - os + 1 > max {
                let (ns, ne) = clamp_range(s, e, len, max);
                argv[2] = arg(ns);
                argv[3] = arg(ne);
                cut(tras!(AGENT_MCP_RANGE));
            }
            return Ok((argv, note));
        }
        "GETRANGE" | "SUBSTR" => {
            let (Some(s), Some(e), Some(k)) = (num(argv.get(2)), num(argv.get(3)), argv.get(1))
            else {
                return Ok((argv, note));
            };
            let len = len_of(&kv.key_info(db, &KvBytes::from_vec(k.clone())).await?);
            let (ns, ne) = clamp_range(s, e, len, max_bytes);
            argv[2] = arg(ns);
            argv[3] = arg(ne);
            return Ok((argv, note));
        }
        n if SMALL_REPLY.contains(&n) && !module => return Ok((argv, note)),
        _ => {}
    }
    // Anything else may return whole keys: it runs only if all of them together fit. A module's
    // key (a JSON document, a time series, a vector set) counts by the memory it takes.
    let (mut items, mut bytes, mut module_bytes) = (0i64, 0i64, 0i64);
    for k in keys {
        let info = kv.key_info(db, &KvBytes::from_vec(k.clone())).await?;
        let size = match info.key_type.as_str() {
            "none" => continue,
            "string" | "hash" | "list" | "set" | "zset" | "stream" => info.length,
            _ => info.memory,
        };
        let Some(size) = size.map(|n| i64::try_from(n).unwrap_or(i64::MAX)) else {
            return Err(deny(tras!(AGENT_MCP_CANT_TELL_KEY_SIZE), tras!(AGENT_MCP_CANT_TELL_KEY_SIZE_HINT)));
        };
        match info.key_type.as_str() {
            "string" => bytes += size,
            "hash" | "list" | "set" | "zset" | "stream" => items += size,
            _ => module_bytes += size,
        }
    }
    if module_bytes > max_bytes {
        return Err(deny(
            tra!(
                AGENT_MCP_WHAT_MORE_THAN_AGENTS_CAN,
                what = tra!(AGENT_MCP_NAME_WOULD_READ_KEYS_KB, name, kb = module_bytes / 1024),
                max,
                max_kb = max_bytes / 1024
            ),
            tras!(AGENT_MCP_MODULE_KEY_READ_PART_HINT),
        ));
    }
    if name == "LCS" && bytes > 20_000 {
        return Err(deny(
            tras!(AGENT_MCP_STRINGS_LCS_TOO_LONG_COMPARING),
            tras!(AGENT_MCP_LOOK_CONTENT_STRLEN_GETRANGE),
        ));
    }
    if items > max {
        return too_big(tra!(AGENT_MCP_NAME_WOULD_RETURN_ITEMS_ITEMS, name, items));
    }
    if bytes > max_bytes {
        return too_big(tra!(
            AGENT_MCP_NAME_WOULD_RETURN_KB_STRING,
            name,
            kb = bytes / 1024
        ));
    }
    Ok((argv, note))
}

/// `… LIMIT offset count`: added when missing, count cut to `max`.
fn limit_clause(argv: &mut Vec<Vec<u8>>, from: usize, max: i64, cut: &mut impl FnMut(&str)) {
    let at = options(argv, from, ZRANGE_OPTIONS, "LIMIT");
    if at.is_empty() {
        // WITHSCORES may follow LIMIT or come before it: both are accepted.
        argv.push(arg("LIMIT"));
        argv.push(arg(0));
        argv.push(arg(max));
        cut("LIMIT ");
    } else if clamp_options(argv, &at, 2, max, |n| (0..=max).contains(&n)) {
        cut("LIMIT ");
    }
}

/// A list of key names without the sensitive ones. A name that can't be read can't be checked:
/// left out too.
fn without_sensitive(ctx: &Ctx<'_>, db: u32, reply: Resp) -> Resp {
    let keep = |r: &Resp| match r {
        Resp::Str { v } => v.to_vec().is_ok_and(|k| !ctx.sens.key(db, &k)),
        _ => true,
    };
    match reply {
        Resp::Array { items, omitted } => Resp::Array { items: items.into_iter().filter(keep).collect(), omitted },
        Resp::Set { items, omitted } => Resp::Set { items: items.into_iter().filter(keep).collect(), omitted },
        r => r,
    }
}

pub async fn run_query(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let line = req_str(args, "query")?;
    if let Some(c) = line
        .chars()
        .find(|c| super::guard::sql::suspicious_char(*c) && *c != '\t')
    {
        return Err(deny(
            tra!(
                AGENT_MCP_COMMAND_HAS_INVISIBLE_SPECIAL_CHARACTER,
                code = format!("{:04X}", c as u32)
            ),
            tras!(AGENT_MCP_REMOVE_TRY_AGAIN),
        ));
    }
    if line.contains('\n') || line.contains('\r') {
        return Err(deny(
            tras!(AGENT_MCP_ONLY_ONE_COMMAND_CAN_RUN),
            tras!(AGENT_MCP_SPLIT_INTO_SEVERAL_CALLS),
        ));
    }
    let argv = split_args(&line).map_err(DbError::query)?;
    let full = command_name(&argv).map_err(denied)?;
    let name = full.0.clone();
    if let Some(r) = redis_denied(&name, argv.get(1).map(Vec::as_slice)) {
        return Err(denied(r));
    }
    let db = db_of(ctx, args)?;
    let slot = ctx.slot(None, false).await?;
    let kv = slot.conn.key_value()?;
    let _g = slot.gate.lock().await;
    let f = flags(ctx, kv.as_ref(), db, &full, &argv).await?;
    if f.is_empty() {
        return Err(deny(
            tra!(AGENT_MCP_SERVER_DOESNT_KNOW_COMMAND_NAME, name),
            tras!(AGENT_MCP_USE_READ_ONLY_COMMANDS_COMMAND),
        ));
    }
    if !flags_allow(&f) {
        return Err(deny(
            tra!(
                AGENT_MCP_NAME_ISNT_READ_ONLY_COMMAND,
                name,
                flags = f.join(", ")
            ),
            tras!(AGENT_MCP_CONNECTION_READ_ONLY_AGENTS_CHANGE_DATA),
        ));
    }
    let module = from_module(&name, &f);
    if module && !known_module_read(&name, argv.get(1).map(Vec::as_slice)) {
        return Err(deny(
            tra!(AGENT_MCP_MODULE_COMMAND_NOT_KNOWN_READ, name),
            tras!(AGENT_MCP_MODULE_COMMAND_NOT_KNOWN_READ_HINT),
        ));
    }
    // Keys it touches: values of sensitive keys are never returned, and their sizes bound
    // what may be read.
    let keys = match keys_named(&name, &argv) {
        Some(keys) => keys,
        None => {
            let line = format!("COMMAND GETKEYS {}", argv.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" "));
            match kv.command(db, &line).await {
                Ok(r) if !matches!(r.reply, Resp::Error { .. }) => resp_strings(&r.reply),
                _ => Vec::new(),
            }
        }
    };
    // Not told which keys (a search over an index, `TS.MGET`, an error): the reply could hold a
    // sensitive one's value, and nothing would say so.
    if keys.is_empty() && !no_contents(&name, &argv) && !ctx.sens.key_patterns(db).is_empty() {
        return Err(deny(
            tra!(AGENT_MCP_WHICH_KEYS_CANT_TELL, name),
            tras!(AGENT_MCP_WHICH_KEYS_CANT_TELL_HINT),
        ));
    }
    let hidden = keys.iter().any(|k| ctx.sens.key(db, k));
    let (argv, bound_note) = bound(ctx, kv.as_ref(), db, &name, argv, &keys, module).await?;
    let line = argv
        .iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let _busy = slot.running();
    let started = Instant::now();
    let run = kv.command(db, &line);
    let reply = match tokio::time::timeout(ctx.timeout, run).await {
        Ok(r) => r?,
        Err(_) => {
            let _ = kv.cancel().await;
            ctx.conns.forget(Some(&ctx.cfg.id)).await;
            return Err(DbError::query(tra!(
                AGENT_MCP_COMMAND_RAN_OVER_TIMEOUT_S,
                timeout = ctx.timeout.as_secs()
            ))
            .with_code(TIMEOUT));
        }
    };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    // A time series' labels are part of it, and TS.QUERYINDEX's filter is about them: a sensitive
    // series in the list would tell whether a guessed label is right. Never listed, and the reply
    // says so whatever matched.
    let unlisted = name == "TS.QUERYINDEX" && !ctx.sens.key_patterns(db).is_empty();
    let mut reply = reply;
    if unlisted {
        reply.reply = without_sensitive(ctx, db, reply.reply);
    }
    let max_rows = ctx.limits.max_rows.max(1);
    let rows_cut = super::redismodules::cut_rows(&name, &mut reply.reply, max_rows);
    let mut cut = false;
    let mut value = if hidden {
        json!(HIDDEN)
    } else {
        resp_json(&reply.reply, ctx.limits.max_value(), &mut cut)
    };
    let text_len = value.to_string().len();
    if text_len > ctx.limits.max_bytes {
        let (t, _) = cut_text(&value.to_string(), ctx.limits.max_bytes);
        value = json!(t);
        cut = true;
    }
    let is_err = matches!(reply.reply, Resp::Error { .. });
    let mut m = ctx.head(Some(&db.to_string()));
    m.insert("command".into(), json!(name));
    m.insert("reply".into(), value);
    m.insert("truncated".into(), json!(cut || rows_cut.is_some()));
    m.insert(
        "elapsedMs".into(),
        json!((elapsed_ms * 10.0).round() / 10.0),
    );
    if hidden {
        m.insert("hidden".into(), json!(true));
    }
    let mut text = if is_err {
        tra!(
            AGENT_MCP_SERVER_RETURNED_ERROR_ELAPSED_MS,
            elapsed_ms = format!("{:.0}", elapsed_ms)
        )
    } else {
        tra!(
            AGENT_MCP_NAME_DONE_ELAPSED_MS_MS,
            name,
            elapsed_ms = format!("{:.0}", elapsed_ms)
        )
    };
    if cut {
        text.push_str(tras!(AGENT_MCP_REPLY_WAS_TOO_LONG_WAS));
    }
    if hidden {
        text.push_str(tras!(AGENT_MCP_INVOLVES_SENSITIVE_KEYS_SO_VALUES));
    }
    if unlisted {
        text.push_str(tras!(AGENT_MCP_SENSITIVE_SERIES_NOT_LISTED));
    }
    if let Some(rows) = rows_cut {
        text.push_str(&tra!(AGENT_MCP_REPLY_ROWS_CUT, rows, max = max_rows));
    }
    if let Some(n) = &bound_note {
        text.push_str(&tra!(AGENT_MCP_N, n));
        m.insert("limited".into(), json!(n));
    }
    text.push_str(tras!(AGENT_MCP_FULL_STOP));
    text.push_str(DATA_NOTE);
    let mut r = Reply::new(text, Json::Object(m)).rows(1);
    if is_err {
        r.outcome = Some(super::log::Outcome::Error);
    }
    Ok(r)
}

pub async fn scan_keys(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let db = db_of(ctx, args)?;
    let count = arg_int(args, "count").unwrap_or(100).clamp(1, 1000) as u32;
    let slot = ctx.slot(None, false).await?;
    let kv = slot.conn.key_value()?;
    let _g = slot.gate.lock().await;
    let page = kv
        .scan(&ScanRequest {
            db,
            pattern: arg_str(args, "pattern"),
            cursor: arg_str(args, "cursor"),
            count,
        })
        .await?;
    let keys: Vec<Json> = page
        .keys
        .iter()
        .map(|k| {
            let mut o = json!({"key": k.key, "type": k.key_type});
            if k.key.to_vec().is_ok_and(|b| ctx.sens.key(db, &b)) {
                o["sensitive"] = json!(true);
            }
            o
        })
        .collect();
    let n = keys.len();
    let done = page.cursor == "0" || page.cursor.is_empty();
    let mut m = ctx.head(Some(&db.to_string()));
    m.insert("keys".into(), json!(keys));
    m.insert("cursor".into(), json!(page.cursor));
    m.insert("complete".into(), json!(done));
    let text = if done {
        tra!(AGENT_MCP_N_SCAN_FINISHED, n)
    } else {
        tra!(AGENT_MCP_N_PLURAL_ONE_KEY_OTHER, n, cursor = page.cursor)
    };
    Ok(Reply::new(text, Json::Object(m)).rows(n))
}

pub async fn key_info(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let db = db_of(ctx, args)?;
    let key = KvBytes::text(req_str(args, "key")?);
    let slot = ctx.slot(None, false).await?;
    let kv = slot.conn.key_value()?;
    let _g = slot.gate.lock().await;
    let info = kv.key_info(db, &key).await?;
    let mut m = ctx.head(Some(&db.to_string()));
    m.insert("key".into(), json!(kv_text(&key)));
    m.insert("type".into(), json!(info.key_type));
    m.insert("ttl".into(), json!(info.ttl));
    m.insert("length".into(), json!(info.length));
    m.insert("memory".into(), json!(info.memory));
    m.insert("encoding".into(), json!(info.encoding));
    if key.to_vec().is_ok_and(|b| ctx.sens.key(db, &b)) {
        m.insert("sensitive".into(), json!(true));
    }
    Ok(Reply::new(
        tra!(
            AGENT_MCP_KEY_WITH_TYPE_SHORT,
            key = kv_text(&key),
            key_type = info.key_type
        ),
        Json::Object(m),
    )
    .rows(1))
}

pub async fn get_key(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let db = db_of(ctx, args)?;
    let key = KvBytes::text(req_str(args, "key")?);
    let slot = ctx.slot(None, false).await?;
    let kv = slot.conn.key_value()?;
    let _g = slot.gate.lock().await;
    let info = kv.key_info(db, &key).await?;
    let count = ctx.limits.max_rows.min(1000) as u32;
    let req = match info.key_type.as_str() {
        "string" => ReadRequest::String {
            max_bytes: Some(ctx.limits.max_value() as u64),
        },
        "hash" => ReadRequest::Hash {
            cursor: arg_str(args, "cursor"),
            count,
            pattern: None,
        },
        "set" => ReadRequest::Set {
            cursor: arg_str(args, "cursor"),
            count,
            pattern: None,
        },
        "zset" => ReadRequest::Zset {
            offset: arg_int(args, "offset").unwrap_or(0).max(0),
            count,
        },
        "list" => ReadRequest::List {
            offset: arg_int(args, "offset").unwrap_or(0).max(0),
            count,
        },
        "stream" => ReadRequest::Stream {
            after: arg_str(args, "cursor"),
            count,
        },
        "none" => {
            return Err(
                DbError::query(tra!(AGENT_MCP_KEY_DOESNT_EXIST, key = kv_text(&key)))
                    .with_hint(tras!(AGENT_MCP_SEE_WHICH_KEYS_THERE_SCAN)),
            )
        }
        other => {
            return Err(DbError::unsupported(tra!(
                AGENT_MCP_KEYS_TYPE_OTHER_CANT_READ,
                other
            )))
        }
    };
    let sensitive = key.to_vec().is_ok_and(|b| ctx.sens.key(db, &b));
    let mut m: Map<String, Json> = ctx.head(Some(&db.to_string()));
    m.insert("key".into(), json!(kv_text(&key)));
    m.insert("type".into(), json!(info.key_type));
    m.insert("ttl".into(), json!(info.ttl));
    m.insert("length".into(), json!(info.length));
    if sensitive {
        m.insert("value".into(), json!(HIDDEN));
        m.insert("hidden".into(), json!(true));
        return Ok(Reply::new(
            tra!(AGENT_MCP_KEY_SENSITIVE_KEY_VALUE_HIDDEN, key = kv_text(&key)),
            Json::Object(m),
        )
        .rows(1));
    }
    let page = kv.read(db, &key, &req).await?;
    let max = ctx.limits.max_value();
    let mut cut = false;
    let (value, next): (Json, Json) = match &page {
        ValuePage::String { value, total, truncated } => {
            cut |= *truncated;
            (json!({"value": kv_json(value, max, &mut cut), "bytes": total}), Json::Null)
        }
        ValuePage::Hash { entries, cursor } => (
            Json::Array(
                entries
                    .iter()
                    .map(|e| json!([kv_json(&e.field, max, &mut cut), kv_json(&e.value, max, &mut cut)]))
                    .collect(),
            ),
            if cursor == "0" { Json::Null } else { json!(cursor) },
        ),
        ValuePage::Set { members, cursor } => (
            Json::Array(members.iter().map(|x| kv_json(x, max, &mut cut)).collect()),
            if cursor == "0" { Json::Null } else { json!(cursor) },
        ),
        ValuePage::Zset { members, offset } => (
            Json::Array(
                members
                    .iter()
                    .map(|x| json!({"member": kv_json(&x.member, max, &mut cut), "score": x.score}))
                    .collect(),
            ),
            json!(offset),
        ),
        ValuePage::List { items, offset } => (
            Json::Array(items.iter().map(|x| kv_json(x, max, &mut cut)).collect()),
            json!(offset),
        ),
        ValuePage::Stream { entries, next } => (
            Json::Array(
                entries
                    .iter()
                    .map(|e| {
                        json!({"id": e.id, "fields": e.fields.iter()
                            .map(|f| json!([kv_json(&f.field, max, &mut cut), kv_json(&f.value, max, &mut cut)]))
                            .collect::<Vec<_>>()})
                    })
                    .collect(),
            ),
            json!(next),
        ),
    };
    let shown = value.as_array().map(|a| a.len()).unwrap_or(1);
    let total = info.length.unwrap_or(shown as u64);
    let more = match &page {
        ValuePage::String { .. } => false,
        ValuePage::Zset { .. } | ValuePage::List { .. } => {
            (arg_int(args, "offset").unwrap_or(0).max(0) as u64 + shown as u64) < total
        }
        _ => !next.is_null(),
    };
    let mut value = value;
    if value.to_string().len() > ctx.limits.max_bytes {
        if let Json::Array(a) = &mut value {
            let mut size = 0;
            let mut keep = 0;
            for x in a.iter() {
                size += x.to_string().len() + 1;
                if size > ctx.limits.max_bytes && keep > 0 {
                    break;
                }
                keep += 1;
            }
            a.truncate(keep);
        }
        cut = true;
    }
    let truncated = cut || more;
    m.insert("value".into(), value);
    m.insert("truncated".into(), json!(truncated));
    match &page {
        ValuePage::Zset { .. } | ValuePage::List { .. } if more => {
            let off = arg_int(args, "offset").unwrap_or(0).max(0) + shown as i64;
            m.insert("nextOffset".into(), json!(off));
        }
        ValuePage::Hash { .. } | ValuePage::Set { .. } | ValuePage::Stream { .. } if more => {
            m.insert("nextCursor".into(), next);
        }
        _ => {}
    }
    let mut text = tra!(
        AGENT_MCP_KEY_TYPE,
        key = kv_text(&key),
        key_type = info.key_type
    );
    if truncated {
        text.push_str(tras!(AGENT_MCP_ONLY_PART_WAS_READ_CUT));
    }
    text.push_str(tras!(AGENT_MCP_FULL_STOP));
    text.push_str(DATA_NOTE);
    Ok(Reply::new(text, Json::Object(m)).rows(shown))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_round_trips() {
        for a in [
            &b"plain"[..],
            b"with space",
            b"q\"uote",
            b"back\\slash",
            b"\x00\xff\n",
        ] {
            let line = quote_arg(a);
            assert_eq!(split_args(&line).unwrap(), vec![a.to_vec()]);
        }
    }

    /// Read as Redis reads them.
    #[test]
    fn options_are_found_like_redis_does() {
        let at = |line: &str, from, known, word| options(&split_args(line).unwrap(), from, known, word);
        assert_eq!(at("SCAN 0 MATCH COUNT COUNT 5", 2, SCAN_OPTIONS, "COUNT"), [4]);
        assert_eq!(at("SCAN 0 count 5 Count 9", 2, SCAN_OPTIONS, "COUNT"), [2, 4]);
        assert_eq!(at(r#"XRANGE k - + "COUNT\x00" 9 "count\x00x" 8 COUNTS 7"#, 4, XRANGE_OPTIONS, "COUNT"), [4, 6]);
        assert_eq!(at("ZRANGE k 0 1 LIMIT LIMIT 2 REV LIMIT 0 1", 4, ZRANGE_OPTIONS, "LIMIT"), [4, 8]);
        assert_eq!(at(r#"ZRANGE k 0 1 "BYSCORE\x00""#, 4, ZRANGE_OPTIONS, "BYSCORE"), [4]);
        assert!(at("LPOS k COUNT RANK 1", 3, LPOS_OPTIONS, "COUNT").is_empty());
        assert!(at("SCAN 0 COUNT", 9, SCAN_OPTIONS, "COUNT").is_empty());
    }

    /// `COMMAND INFO` of a module's command whose subcommands have flags of their own, like
    /// `FT.CONFIG` of Redis 8: it is called read-only, its `SET` isn't.
    #[test]
    fn a_subcommand_has_its_own_flags() {
        let status = |s: &str| Resp::Status { v: s.into() };
        let array = |items: Vec<Resp>| Resp::Array { items, omitted: 0 };
        let entry = |name: &str, flags: &[&str], subs: Vec<Resp>| {
            let mut e = vec![status(name), Resp::Int { v: "-2".into() }, array(flags.iter().map(|f| status(f)).collect())];
            e.extend((0..6).map(|_| Resp::Int { v: "0".into() }));
            e.push(array(subs));
            array(e)
        };
        let set = || entry("x.config|set", &["write"], vec![]);
        let config = || entry("x.config", &["readonly", "module"], vec![set()]);
        let some = |v: &[&str], all| (v.iter().map(|s| s.to_string()).collect::<Vec<_>>(), all);
        assert_eq!(flags_in(&array(vec![config(), set()]), true), some(&["write"], false));
        assert_eq!(flags_in(&array(vec![config(), Resp::Nil]), true), some(&[], false));
        assert_eq!(flags_in(&array(vec![config()]), true), some(&[], false));
        assert_eq!(flags_in(&array(vec![entry("x.get", &["READONLY"], vec![]), Resp::Nil]), true), some(&["readonly"], true));
        assert_eq!(flags_in(&array(vec![entry("object", &["readonly"], vec![]), Resp::Nil]), false), some(&["readonly"], false));
        assert_eq!(flags_in(&array(vec![Resp::Nil]), true), some(&[], false));
        assert_eq!(flags_in(&Resp::Error { v: "ERR".into() }, true), some(&[], false));
    }

    #[test]
    fn every_option_is_clamped() {
        let clamp = |line: &str, after| {
            let mut a = split_args(line).unwrap();
            let changed = clamp_options(&mut a, &[1, 1 + after + 1], after, 10, |n| (0..=10).contains(&n));
            (changed, a.iter().map(|w| String::from_utf8_lossy(w).into_owned()).collect::<Vec<_>>().join(" "))
        };
        assert_eq!(clamp("k COUNT 5 COUNT 99", 1), (true, "k COUNT 5 COUNT 10".into()));
        assert_eq!(clamp("k COUNT x COUNT 9", 1), (true, "k COUNT 10 COUNT 9".into()));
        assert_eq!(clamp("k COUNT 5 COUNT", 1), (false, "k COUNT 5 COUNT".into()));
        assert_eq!(clamp("k LIMIT 0 -1 LIMIT 5 7", 2), (true, "k LIMIT 0 10 LIMIT 5 7".into()));
    }
}
