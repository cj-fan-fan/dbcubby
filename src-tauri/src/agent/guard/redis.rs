//! Read-only checks for Redis. A command is allowed only when the server's `COMMAND INFO`
//! flags it `readonly` (and not `write`), and it is not on the list below: commands that are
//! "read only" for Redis but still unsafe for an agent (`KEYS` blocks the server, `MONITOR` and
//! `SUBSCRIBE` take the connection over, scripts run code, `CLIENT` / `CONFIG` / `DEBUG` act on
//! the server). What an AI tool may call a command at all is checked before that
//! ([`command_name`]), the same for reads and for writes.

use super::sql::Rejection;

/// Commands whose first argument is a subcommand. The driver's console list has `XGROUP`, not
/// `DEBUG`: here both.
const CONTAINERS: &[&str] = &[
    "OBJECT", "MEMORY", "XINFO", "CLIENT", "CONFIG", "COMMAND", "FUNCTION", "SCRIPT", "CLUSTER",
    "PUBSUB", "ACL", "LATENCY", "SLOWLOG", "MODULE", "DEBUG", "XGROUP",
];

/// A command's name and, for the ones that have subcommands, the subcommand, in upper case.
pub type CommandName = (String, Option<String>);

/// What an AI tool's command is called, from its parts. Refused before any list is looked at and
/// before anything is connected to:
///
/// - `@host:port …`, the console's way to name the node of a cluster a command goes to. The
///   address may be any computer's, and DBCubby logs in there with the connection's password.
/// - a name with anything but letters, digits, `_`, `-` and `.`. Redis compares names up to the
///   first `\x00` only, so `CONFIG\x00…` is on no list here and may still be `CONFIG` there.
pub fn command_name(argv: &[Vec<u8>]) -> Result<CommandName, Rejection> {
    let Some(first) = argv.first() else {
        return Err(Rejection {
            message: tras!(AGENT_MCP_ENTER_COMMAND).to_owned(),
            hint: None,
        });
    };
    if first.starts_with(b"@") {
        return Err(Rejection {
            message: tras!(AGENT_MCP_CANT_CHOOSE_NODE).to_owned(),
            hint: Some(tras!(AGENT_MCP_CANT_CHOOSE_NODE_HINT).to_owned()),
        });
    }
    let plain = |word: &[u8]| match word.iter().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(b)) {
        true if !word.is_empty() => Ok(String::from_utf8_lossy(word).to_ascii_uppercase()),
        _ => Err(Rejection {
            message: tras!(AGENT_MCP_COMMAND_NAME_HAS_OTHER_CHARACTERS).to_owned(),
            hint: Some(tras!(AGENT_MCP_COMMAND_NAME_HAS_OTHER_CHARACTERS_HINT).to_owned()),
        }),
    };
    let name = plain(first)?;
    let sub = match argv.get(1) {
        Some(sub) if CONTAINERS.contains(&name.as_str()) => Some(plain(sub)?),
        _ => None,
    };
    Ok((name, sub))
}

/// Module commands that set the server up, run code on it or look inside it: like `CONFIG`,
/// `CLUSTER`, `DEBUG` and `EVAL`, never for an AI tool, not even with the owner's approval.
/// The modules call many of them `readonly`.
pub fn runs_the_server(name: &str) -> bool {
    // `TIMESERIES.CLUSTERSET`, `SEARCH.CLUSTERSET`… tell the server which nodes to log in to.
    const FAMILIES: &[&str] = &["_", "TIMESERIES.", "SEARCH.", "REDISGEARS", "RG.", "TFCALL", "TFUNCTION"];
    FAMILIES.iter().any(|f| name.starts_with(f)) || name == "FT.DEBUG" || name.ends_with(".CONFIG")
}

/// RediSearch's commands that only read. It calls `FT.CONFIG SET` (Redis 8 with the container's
/// flags) and `FT.DICTADD`, `FT.DICTDEL`, `FT.ALIASADD` (Redis Stack) `readonly` as well.
const SEARCH_READS: &[&str] = &[
    "FT.SEARCH",
    "FT.AGGREGATE",
    "FT.HYBRID",
    "FT.PROFILE",
    "FT.CURSOR READ",
    "FT.GET",
    "FT.MGET",
    "FT.TAGVALS",
    "FT.SPELLCHECK",
    "FT.SUGGET",
    "FT.SUGLEN",
    "FT.EXPLAIN",
    "FT.EXPLAINCLI",
    "FT.INFO",
    "FT._LIST",
    "FT.ALIASLIST",
    "FT.CONFIG GET",
    "FT.DICTDUMP",
    "FT.SYNDUMP",
];

/// The other modules' commands that only read: JSON, time series, probabilistic structures (Redis
/// Stack and Redis 8) and vector sets (Redis 8). Not the dumps and debug commands of the filters,
/// nor what Redis 8.12 added to time series: the modules call them `readonly` too, but they are
/// not checked here.
const MODULE_READS: &[&str] = &[
    "JSON.GET",
    "JSON.MGET",
    "JSON.TYPE",
    "JSON.STRLEN",
    "JSON.OBJKEYS",
    "JSON.OBJLEN",
    "JSON.ARRLEN",
    "JSON.ARRINDEX",
    "JSON.RESP",
    "JSON.DEBUG MEMORY",
    "TS.GET",
    "TS.MGET",
    "TS.RANGE",
    "TS.REVRANGE",
    "TS.MRANGE",
    "TS.MREVRANGE",
    "TS.INFO",
    "TS.QUERYINDEX",
    "BF.EXISTS",
    "BF.MEXISTS",
    "BF.INFO",
    "BF.CARD",
    "CF.EXISTS",
    "CF.MEXISTS",
    "CF.COUNT",
    "CF.INFO",
    "CMS.QUERY",
    "CMS.INFO",
    "TOPK.QUERY",
    "TOPK.COUNT",
    "TOPK.LIST",
    "TOPK.INFO",
    "TDIGEST.INFO",
    "TDIGEST.MIN",
    "TDIGEST.MAX",
    "TDIGEST.QUANTILE",
    "TDIGEST.CDF",
    "TDIGEST.RANK",
    "TDIGEST.REVRANK",
    "TDIGEST.BYRANK",
    "TDIGEST.BYREVRANK",
    "TDIGEST.TRIMMED_MEAN",
    "VCARD",
    "VDIM",
    "VINFO",
    "VEMB",
    "VISMEMBER",
    "VGETATTR",
    "VLINKS",
    "VSIM",
    "VRANDMEMBER",
    "VRANGE",
];

/// Whether a command comes from a module: its name has a dot, or the server flags it `module`
/// (Redis 8's vector sets have plain names).
pub fn from_module(name: &str, flags: &[String]) -> bool {
    name.contains('.') || flags.iter().any(|f| f.eq_ignore_ascii_case("module"))
}

/// Whether a module's command is one DBCubby knows only reads. A module writes the flags of its
/// commands itself, and one that changes data may still say `readonly`: any other module command
/// is not run as a read.
pub fn known_module_read(name: &str, first: Option<&[u8]>) -> bool {
    let upper = name.to_ascii_uppercase();
    listed(SEARCH_READS, &upper, first) || listed(MODULE_READS, &upper, first)
}

/// Read-only commands that never return what is in a key: names, counts, settings at most.
/// Not `FT.INFO`: its last indexing error quotes the value that couldn't be indexed.
const NO_CONTENTS: &[&str] = &[
    "PING",
    "ECHO",
    "TIME",
    "LASTSAVE",
    "ROLE",
    "INFO",
    "COMMAND",
    "PUBSUB",
    "CLUSTER",
    "DBSIZE",
    "SCAN",
    "RANDOMKEY",
    "MEMORY STATS",
    "MEMORY MALLOC-STATS",
    "MEMORY HELP",
    "OBJECT HELP",
    "XINFO HELP",
    "FT.EXPLAIN",
    "FT.EXPLAINCLI",
    "FT._LIST",
    "FT.ALIASLIST",
    "FT.CONFIG GET",
    "FT.DICTDUMP",
    "FT.SYNDUMP",
    "TS.QUERYINDEX",
];

fn listed(list: &[&str], name: &str, first: Option<&[u8]>) -> bool {
    let full = first.map(|a| format!("{name} {}", String::from_utf8_lossy(a).to_ascii_uppercase()));
    list.contains(&name) || full.is_some_and(|f| list.contains(&f.as_str()))
}

/// Whether a command can't return what is in a key ([`NO_CONTENTS`]).
pub fn no_contents(name: &str, argv: &[Vec<u8>]) -> bool {
    listed(NO_CONTENTS, name, argv.get(1).map(Vec::as_slice))
}

/// The keys of a command where the server can't be asked: Redis Stack takes the index's name for
/// RediSearch's key and tells only the first of `JSON.MGET`'s. Empty: it reads keys and doesn't
/// say which. `None`: ask the server.
pub fn keys_named(name: &str, argv: &[Vec<u8>]) -> Option<Vec<Vec<u8>>> {
    let part = |from: usize, to: usize| argv.get(from..to.min(argv.len())).unwrap_or_default().to_vec();
    match name {
        "FT.GET" => Some(part(2, 3)),
        "FT.MGET" => Some(part(2, argv.len())),
        "FT.SUGGET" | "FT.SUGLEN" => Some(part(1, 2)),
        "JSON.MGET" => Some(part(1, argv.len().saturating_sub(1))),
        n if n.starts_with("FT.") => Some(Vec::new()),
        _ => None,
    }
}

/// Never allowed, whatever the server's flags say. Upper case; container commands by name.
const DENIED: &[&str] = &[
    "KEYS",
    "MONITOR",
    "SUBSCRIBE",
    "PSUBSCRIBE",
    "SSUBSCRIBE",
    "UNSUBSCRIBE",
    "PUNSUBSCRIBE",
    "SUNSUBSCRIBE",
    "PUBLISH",
    "SPUBLISH",
    "DEBUG",
    "EVAL",
    "EVALSHA",
    "EVAL_RO",
    "EVALSHA_RO",
    "FCALL",
    "FCALL_RO",
    "FUNCTION",
    "SCRIPT",
    "CLIENT",
    "CONFIG",
    "SORT_RO",
    "SORT",
    "WAIT",
    "WAITAOF",
    "SYNC",
    "PSYNC",
    "REPLCONF",
    "SELECT",
    "SWAPDB",
    "MULTI",
    "EXEC",
    "WATCH",
    "UNWATCH",
    "DISCARD",
    "AUTH",
    "HELLO",
    "RESET",
    "QUIT",
    "SHUTDOWN",
    "SAVE",
    "BGSAVE",
    "BGREWRITEAOF",
    "FLUSHALL",
    "FLUSHDB",
    "MIGRATE",
    "MODULE",
    "ACL",
    "SLOWLOG",
    "LATENCY",
    "MEMORY DOCTOR",
    "BLPOP",
    "BRPOP",
    "BLMOVE",
    "BZPOPMIN",
    "BZPOPMAX",
    "BLMPOP",
    "BZMPOP",
    "XREAD",
    "XREADGROUP",
    "OBJECT FREQ",
    "LOLWUT",
    "CF.COMPACT",
];

/// Why a command is refused before asking the server, or `None`. `first`: its first argument,
/// for the ones with subcommands.
pub fn denied(name: &str, first: Option<&[u8]>) -> Option<Rejection> {
    let upper = name.to_ascii_uppercase();
    let server = runs_the_server(&upper) && !listed(SEARCH_READS, &upper, first);
    if !server && upper.starts_with("FT.") && !listed(SEARCH_READS, &upper, first) {
        return Some(Rejection {
            message: tra!(AGENT_MCP_UPPER_ISNT_READ_ONLY, upper),
            hint: Some(tras!(AGENT_MCP_CONNECTION_READ_ONLY_AGENTS_CHANGE_DATA).to_owned()),
        });
    }
    if !server && !listed(DENIED, &upper, first) {
        return None;
    }
    let hint = match upper.as_str() {
        "KEYS" => tras!(AGENT_MCP_USE_SCAN_KEYS_TOOL_SCAN),
        "SELECT" => tras!(AGENT_MCP_GIVE_DATABASE_NUMBER_DB_ARGUMENT),
        "EVAL" | "EVALSHA" | "EVAL_RO" | "EVALSHA_RO" | "FCALL" | "FCALL_RO" | "FUNCTION"
        | "SCRIPT" => tras!(AGENT_MCP_SCRIPTS_RUN_CODE_SERVER_ARENT),
        "XREAD" | "XREADGROUP" => tras!(AGENT_MCP_READ_STREAMS_XRANGE_XREVRANGE),
        _ => tras!(AGENT_MCP_COMMAND_BLOCKS_HOLDS_CONNECTION_CHANGES),
    };
    Some(Rejection {
        message: tra!(AGENT_MCP_UPPER_ISNT_ALLOWED, upper),
        hint: Some(hint.to_owned()),
    })
}

/// The flags of one `COMMAND INFO` entry decide: `readonly` and not `write`.
pub fn flags_allow(flags: &[String]) -> bool {
    let has = |f: &str| flags.iter().any(|x| x.eq_ignore_ascii_case(f));
    has("readonly") && !has("write") && !has("admin")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_list() {
        for c in [
            "keys",
            "MONITOR",
            "subscribe",
            "Eval",
            "FCALL_RO",
            "client",
            "config",
            "debug",
            "select",
            "sort_ro",
        ] {
            assert!(denied(c, None).is_some(), "{c}");
        }
        assert!(denied("MEMORY", Some(b"doctor")).is_some());
        assert!(denied("MEMORY", Some(b"usage")).is_none());
        assert!(denied("GET", None).is_none());
        assert!(denied("KEYS", None)
            .unwrap()
            .hint
            .unwrap()
            .contains("scan_keys"));
    }

    fn argv(line: &str) -> Vec<Vec<u8>> {
        crate::drivers::redis::split_args(line).unwrap()
    }

    /// The first word decides after it was taken apart: quoted, `\x40`, blanks before it.
    #[test]
    fn no_node_and_no_odd_names() {
        for line in [
            "@127.0.0.1:1 SET a 1",
            "\"@127.0.0.1:1\" SET a 1",
            r#""\x40127.0.0.1:1" SET a 1"#,
            "'@127.0.0.1:1' CONFIG SET a 1",
            "  \t@h SET a 1",
            "@ SET a 1",
            "@",
        ] {
            let e = command_name(&argv(line)).expect_err(line);
            assert!(e.message.contains("节点"), "{line}: {}", e.message);
            assert!(e.hint.unwrap().contains("@"), "{line}");
        }
        for line in [
            r#""CONFIG\x00" SET a 1"#,
            r#""CONFIG\x00199" SET a 1"#,
            r#""\x00CONFIG" SET a 1"#,
            r#""CONFIG " SET a 1"#,
            r#"" CONFIG" SET a 1"#,
            r#""CONFIG SET" a 1"#,
            r#""CON\nFIG" SET a 1"#,
            r#""" SET a 1"#,
            r#""\xff" a"#,
            "GÉT a",
            r#"OBJECT "FREQ\x00" a"#,
            r#"config "" a"#,
            r#"XGROUP "DESTROY\x0012" a"#,
        ] {
            let e = command_name(&argv(line)).expect_err(line);
            assert!(e.message.contains("命令名"), "{line}: {}", e.message);
        }
        assert!(command_name(&[]).is_err());
        for (line, name, sub) in [
            ("get @a", "GET", None),
            (r#"GET "a\x00b""#, "GET", None),
            ("'CoNfIg' set a", "CONFIG", Some("SET")),
            ("ft._list", "FT._LIST", None),
            ("BITFIELD_RO a", "BITFIELD_RO", None),
            ("memory malloc-stats", "MEMORY", Some("MALLOC-STATS")),
            ("COMMAND", "COMMAND", None),
        ] {
            let sub = sub.map(str::to_owned);
            assert_eq!(command_name(&argv(line)).unwrap(), (name.to_owned(), sub), "{line}");
        }
    }

    /// RediSearch and RedisTimeSeries call these `readonly`.
    #[test]
    fn modules() {
        for line in [
            "FT.CONFIG SET TIMEOUT 1",
            r#"FT.CONFIG "SET\x00" TIMEOUT 1"#,
            r#"FT.CONFIG "GET\x00" TIMEOUT"#,
            "ft.config",
            "FT.DICTADD d a",
            "FT.DICTDEL d a",
            "FT.ALIASADD a i",
            "FT.CURSOR DEL i 1",
            "FT.DEBUG DUMP_TERMS i",
            "_FT.DEBUG DUMP_TERMS i",
            "_FT.CONFIG SET a 1",
            "TIMESERIES.CLUSTERSET a",
            "SEARCH.CLUSTERREFRESH",
            "REDISGEARS_2.CLUSTERSET a",
            "GRAPH.CONFIG SET a 1",
            "CF.COMPACT a",
        ] {
            let a = argv(line);
            let (name, _) = command_name(&a).unwrap();
            assert!(denied(&name, a.get(1).map(Vec::as_slice)).is_some(), "{line}");
        }
        for line in [
            "FT.SEARCH i a",
            "ft.config get TIMEOUT",
            "FT.CURSOR READ i 1",
            "FT._LIST",
            "TS.MGET FILTER a=b",
            "JSON.GET a",
            "JSON.DEBUG MEMORY a",
            "GRAPH.RO_QUERY g q",
        ] {
            let a = argv(line);
            let (name, _) = command_name(&a).unwrap();
            assert!(denied(&name, a.get(1).map(Vec::as_slice)).is_none(), "{line}");
        }
        for name in ["CONFIG", "GET", "TS.ADD", "FT.CREATE", "JSON.SET", "GEOADD"] {
            assert!(!runs_the_server(name), "{name}");
        }
        assert!(runs_the_server("FT.CONFIG") && runs_the_server("RG.PYEXECUTE"));
    }

    #[test]
    fn keys_the_server_does_not_tell() {
        let keys = |line: &str| {
            let a = argv(line);
            keys_named(&a[0].iter().map(|b| b.to_ascii_uppercase() as char).collect::<String>(), &a)
                .map(|k| k.into_iter().map(|k| String::from_utf8(k).unwrap()).collect::<Vec<_>>())
        };
        let some = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(keys("FT.GET i a"), some(&["a"]));
        assert_eq!(keys("FT.MGET i a b"), some(&["a", "b"]));
        assert_eq!(keys("FT.SUGGET s x"), some(&["s"]));
        assert_eq!(keys("JSON.MGET a b $.x"), some(&["a", "b"]));
        for line in ["FT.SEARCH i a", "FT.INFO i", "FT.MGET i", "FT.GET", "JSON.MGET", "JSON.MGET a", "FT.TAGVALS i a"] {
            assert_eq!(keys(line), some(&[]), "{line}");
        }
        assert_eq!(keys("JSON.GET a"), None);
        assert_eq!(keys("TS.MGET FILTER a=b"), None);
        for (line, no) in [("SCAN 0", true), ("FT.CONFIG GET a", true), ("FT.INFO i", false), ("MEMORY STATS", true), ("MEMORY USAGE a", false), ("FT.SEARCH i a", false), ("TS.MGET a", false)] {
            let a = argv(line);
            let name = String::from_utf8(a[0].clone()).unwrap();
            assert_eq!(no_contents(&name, &a), no, "{line}");
        }
    }

    #[test]
    fn flags() {
        let f = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(flags_allow(&f(&["readonly", "fast"])));
        assert!(!flags_allow(&f(&["write", "denyoom"])));
        assert!(!flags_allow(&f(&["fast"])));
        assert!(!flags_allow(&f(&["readonly", "admin"])));
    }

    #[test]
    fn module_reads_by_name() {
        let f = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(from_module("JSON.GET", &f(&["readonly"])));
        assert!(from_module("VSIM", &f(&["readonly", "module"])));
        assert!(!from_module("GET", &f(&["readonly", "fast"])));
        let known = |line: &str| {
            let a = argv(line);
            known_module_read(&String::from_utf8(a[0].clone()).unwrap(), a.get(1).map(Vec::as_slice))
        };
        for line in ["JSON.GET a", "json.get a $.x", "Ts.Range a - +", "VSIM v ELE e", "JSON.DEBUG MEMORY a", "json.debug memory a", "FT.SEARCH i x", "FT.CONFIG GET TIMEOUT", "FT.CURSOR READ i 1"] {
            assert!(known(line), "{line}");
        }
        for line in ["MISLABELED.SET a b", "BF.SCANDUMP a 0", "CF.DEBUG a", "JSON.DEBUG HELP", "JSON.DEBUG", "FT.CURSOR DEL i 1", "FT.CONFIG SET TIMEOUT 1", "TS.READ a", "VADD v VALUES 1 0 e", "JSON.SET a $ 1"] {
            assert!(!known(line), "{line}");
        }
    }
}
