//! What goes where in the `.sql` file of an exported backup, so that it loads into an empty
//! database in one go (1.15.2): schemas first, then each table with its rows, and foreign keys
//! once every row is in. What can't run because the backup doesn't have what it needs (a parent
//! table, a trigger's function) ends up in comments at the end; types the backup doesn't define
//! are named at the start.
//!
//! What the backup has and the file leaves out (MySQL's and SQLite's triggers, views,
//! privileges, PostgreSQL's policies and publications) is named in the notes and at the end,
//! with its statements in comments; a table with row level security has it turned on after its
//! rows, so that until the policies are added nobody else reads them.

use super::format::TableRec;
use super::scope::{qname, tokens};
use crate::agent::guard::sql::{Tok, Token};
use crate::drivers::DbKind;
use crate::sql_comment::{block, definition, inline, statement};
use crate::transfer::splitter::{self, Dialect};
use crate::transfer::sqlgen::{quote, string_literal, table_name};

/// The parts of the script around the rows.
#[derive(Debug, Default)]
pub struct Script {
    pub head: Vec<String>,
    /// The statements that make each table, in the order of the backup.
    pub tables: Vec<Vec<String>>,
    pub tail: Vec<String>,
    /// What to know before using the file, for the message once it is written.
    pub notes: Vec<String>,
}

/// Trigger functions every PostgreSQL has.
const BUILT_IN_TRIGGERS: &[&str] = &["tsvector_update_trigger", "tsvector_update_trigger_column", "suppress_redundant_updates_trigger"];

/// PostgreSQL's own types as `format_type` writes them, without `(…)` and `[]`.
const BUILT_IN_TYPES: &[&str] = &[
    "smallint", "integer", "bigint", "numeric", "real", "double precision", "money", "character varying", "character", "text", "\"char\"",
    "name", "bytea", "timestamp without time zone", "timestamp with time zone", "date", "time without time zone", "time with time zone",
    "interval", "boolean", "point", "line", "lseg", "box", "path", "polygon", "circle", "cidr", "inet", "macaddr", "macaddr8", "bit",
    "bit varying", "tsvector", "tsquery", "uuid", "xml", "json", "jsonb", "jsonpath", "int4range", "int8range", "numrange", "tsrange",
    "tstzrange", "daterange", "int4multirange", "int8multirange", "nummultirange", "tsmultirange", "tstzmultirange", "datemultirange",
    "oid", "regclass", "regcollation", "regconfig", "regdictionary", "regnamespace", "regoper", "regoperator", "regproc", "regprocedure",
    "regrole", "regtype", "pg_lsn", "pg_snapshot", "txid_snapshot", "xid", "xid8", "cid", "tid", "int2vector", "oidvector", "refcursor",
];

pub fn script(kind: DbKind, recs: &[TableRec]) -> Script {
    let mut s = match kind {
        DbKind::Postgres => postgres(recs),
        DbKind::Mysql => mysql(recs),
        _ => sqlite(recs),
    };
    if !s.tail.is_empty() {
        s.tail.insert(0, String::new());
    }
    s
}

/// A statement for later, in comments, with why.
fn later(why: String, sql: &str) -> String {
    format!("{}\n{}", block(&inline(&why)), statement(sql))
}

/// What the backup has and the file leaves out: named in the notes and at the end of the file,
/// with the statements in comments.
#[derive(Default)]
struct Unwritten {
    names: Vec<String>,
    texts: Vec<String>,
}

impl Unwritten {
    fn add(&mut self, name: String, sql: impl IntoIterator<Item = String>) {
        if !self.names.contains(&name) {
            self.texts.extend(sql.into_iter().map(|s| statement(&s)));
            self.names.push(name);
        }
    }

    /// Of table `t`: its views, privileges, PostgreSQL's policies and publications, and its
    /// triggers when `triggers` (PostgreSQL's are in its DDL).
    fn of(&mut self, kind: DbKind, t: &TableRec, triggers: bool) {
        let qn = match kind {
            DbKind::Postgres => table_name(kind, Some(t.schema.as_deref().unwrap_or("public")), &t.name),
            _ => quote(kind, &t.name),
        };
        let item = |what: &str, name: &str| tr!(BACKUP_EXPORT_ITEM, table = inline(&qn), what = what, name = inline(&quote(kind, name)));
        if triggers {
            for g in &t.attach.triggers {
                self.add(item(trs!(BACKUP_EXPORT_WHAT_TRIGGER), &g.name), [g.sql.clone()]);
            }
        }
        for p in &t.attach.policies {
            self.add(item(trs!(BACKUP_EXPORT_WHAT_POLICY), &p.name), [p.sql.clone()]);
        }
        for v in t.attach.views.iter().chain(&t.attach.views_left_out) {
            self.add(tr!(BACKUP_EXPORT_ITEM_VIEW, name = inline(&v.name)), std::iter::once(v.sql.clone()).chain(v.extra.iter().cloned()));
        }
        if !t.attach.grants.is_empty() {
            self.add(tr!(BACKUP_EXPORT_ITEM_GRANTS, table = inline(&qn)), t.attach.grants.clone());
        }
        for p in &t.attach.publications {
            self.add(item(trs!(BACKUP_EXPORT_WHAT_PUBLICATION), p), [format!("ALTER PUBLICATION {} ADD TABLE {qn}", quote(kind, p))]);
        }
    }

    fn finish(self, out: &mut Script) {
        if self.names.is_empty() {
            return;
        }
        let list = self.names.join(trs!(BACKUP_EXPORT_LIST_SEP));
        out.tail.push(String::new());
        out.tail.push(block(&format!("{}\n{}", tr!(BACKUP_EXPORT_NOT_WRITTEN, items = list), trs!(BACKUP_EXPORT_NOT_WRITTEN_TEXT))));
        out.tail.extend(self.texts);
        out.notes.push(tr!(BACKUP_EXPORT_NOT_WRITTEN, items = list));
    }
}

/// A definition that would run as something else, or more, where the file is loaded: in a
/// comment.
fn unsafe_definition(out: &mut Script, later: &mut Vec<String>, table: &str, sql: &str) {
    later.push(tr!(TRANSFER_DEFINITION_LEFT_OUT, kind = trs!(TRANSFER_TABLE), name = inline(table), definition = block(sql)));
    out.notes.push(tr!(TRANSFER_DEFINITIONS_LEFT_OUT_NOTE, names = inline(table)));
}

fn left_out(notes: &mut Vec<String>, keys: usize, triggers: usize) {
    if keys > 0 {
        notes.push(tr!(BACKUP_EXPORT_KEYS_LEFT, count = keys));
    }
    if triggers > 0 {
        notes.push(tr!(BACKUP_EXPORT_TRIGGERS_LEFT, count = triggers));
    }
}

/// Some rows of the table aren't in the backup under its name: rows that point at them may
/// have nothing to point at once loaded.
fn rows_missing(t: &TableRec, all: &[TableRec]) -> bool {
    let name = format!("{}.{}", t.schema.as_deref().unwrap_or("public"), t.name);
    t.partial.is_some()
        || t.structure_only
        || t.relation.as_ref().is_some_and(|r| r.partitioned || !r.left_out.is_empty())
        || all.iter().any(|o| o.relation.as_ref().is_some_and(|r| r.parents.contains(&name)))
}

// ---- PostgreSQL ---------------------------------------------------------------------------

/// Index of the word at nesting level 0.
fn word_at(st: &[Token], word: &str) -> Option<usize> {
    let mut depth = 0i32;
    st.iter().position(|t| {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
        }
        depth == 0 && t.is_word(word)
    })
}

/// The type of a column that the backup has no definition of, as it has to be named.
fn own_type(type_name: &str) -> Option<String> {
    let mut plain = String::new();
    let (mut depth, mut quoted) = (0, false);
    for c in type_name.chars() {
        match c {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                continue;
            }
            _ => {}
        }
        if depth == 0 {
            plain.push(c);
        }
    }
    let plain = plain.trim().trim_end_matches("[]").trim();
    // `interval day to second`
    let known = BUILT_IN_TYPES.contains(&plain) || plain.starts_with("interval ");
    (!known && !plain.is_empty()).then(|| plain.to_owned())
}

/// Words before a `(` that aren't a function: keywords, and type names with their size.
const NOT_CALLS: &[&str] = &[
    "CHECK", "KEY", "UNIQUE", "IN", "ANY", "ALL", "SOME", "ARRAY", "ROW", "VALUES", "AS", "EXISTS", "INCLUDE", "WITH", "WHERE",
    "AND", "OR", "NOT", "EXCLUDE", "PRIMARY", "FOREIGN", "CAST", "COALESCE", "NULLIF", "GREATEST", "LEAST", "EXTRACT", "OVERLAY",
    "POSITION", "SUBSTRING", "TRIM", "DEFAULT", "BY", "FILTER", "OVER", "IDENTITY", "STORED", "VIRTUAL", "VARCHAR", "CHAR",
    "CHARACTER", "VARYING", "NUMERIC", "DECIMAL", "TIMESTAMP", "TIME", "BIT", "INTERVAL", "FLOAT", "PRECISION", "ZONE", "NULLS",
    "CASE", "WHEN", "THEN", "ELSE", "IS", "LIKE", "ILIKE", "BETWEEN", "SIMILAR", "ON", "USING", "TABLE", "INDEX", "REFERENCES",
];

/// PostgreSQL functions that are there everywhere (the common ones in defaults, CHECKs and
/// indexes); any other is named as one that may have to be made first.
const BUILT_IN_FUNCTIONS: &[&str] = &[
    "lower", "upper", "length", "char_length", "character_length", "octet_length", "now", "nextval", "currval", "gen_random_uuid",
    "md5", "btrim", "ltrim", "rtrim", "substr", "replace", "concat", "concat_ws", "left", "right", "abs", "round", "trunc", "floor",
    "ceil", "ceiling", "mod", "power", "sqrt", "random", "date_trunc", "date_part", "to_char", "to_date", "to_timestamp", "to_number",
    "to_tsvector", "to_tsquery", "setweight", "jsonb_typeof", "json_typeof", "jsonb_array_length", "json_array_length", "array_length",
    "array_position", "cardinality", "current_setting", "clock_timestamp", "statement_timestamp", "transaction_timestamp", "timeofday",
    "timezone", "age", "make_date", "make_timestamp", "make_interval", "regexp_replace", "regexp_match", "regexp_like", "starts_with",
    "strpos", "split_part", "format", "initcap", "lpad", "rpad", "reverse", "translate", "to_json", "to_jsonb", "jsonb_build_object",
    "json_build_object", "jsonb_path_exists", "jsonb_exists", "txid_current", "date", "isfinite", "sign", "encode", "decode", "sha256",
    "gen_random_bytes",
];

/// What the expressions of a definition need that may not be there where the file loads:
/// functions and collations (`needs`), types of casts (`casts`).
fn uses(st: &[Token], src: &str, needs: &mut Vec<String>, casts: &mut Vec<String>) {
    let text = |a: usize, b: usize| src.get(st.get(a).map_or(0, |t| t.start)..st.get(b).map_or(0, |t| t.end)).unwrap_or_default().to_owned();
    let add = |to: &mut Vec<String>, v: String| {
        if !v.is_empty() && !to.contains(&v) {
            to.push(v);
        }
    };
    for i in 0..st.len() {
        let Some(t) = st.get(i) else { break };
        // `'a'::mood`, `x::shop."Size"[]`
        if t.is_punct("::") {
            let multi = st.get(i + 1).and_then(Token::keyword).is_some_and(|k| matches!(k.as_str(), "DOUBLE" | "CHARACTER" | "TIMESTAMP" | "TIME" | "BIT" | "INTERVAL" | "NATIONAL"));
            if let (false, Some((_, _, next))) = (multi, qname(DbKind::Postgres, st, i + 1)) {
                if let Some(ty) = own_type(&text(i + 1, next - 1)) {
                    add(casts, ty);
                }
            }
            continue;
        }
        if t.is_word("COLLATE") {
            if let Some((schema, name, next)) = qname(DbKind::Postgres, st, i + 1) {
                let built_in = schema.as_deref() == Some("pg_catalog") || (schema.is_none() && ["c", "posix", "default", "ucs_basic", "unicode"].contains(&name.to_lowercase().as_str()));
                if !built_in {
                    add(needs, text(i + 1, next - 1));
                }
            }
            continue;
        }
        // A call: `f(`, `s.f(`, `"F"(`.
        if !matches!(t.tok, Tok::Word(_) | Tok::Quoted(_)) || !st.get(i + 1).is_some_and(|n| n.is_punct("(")) {
            continue;
        }
        let dotted = i >= 2 && st.get(i - 1).is_some_and(|p| p.is_punct("."));
        let first = if dotted { i - 2 } else { i };
        let before = first.checked_sub(1).and_then(|b| st.get(b)).and_then(Token::keyword).unwrap_or_default();
        if matches!(before.as_str(), "TABLE" | "ON" | "USING" | "INDEX" | "REFERENCES" | "EXISTS") || first > 0 && st.get(first - 1).is_some_and(|p| p.is_punct(".")) {
            continue;
        }
        let name = t.name().unwrap_or_default();
        let schema = dotted.then(|| st.get(i - 2).and_then(Token::name)).flatten();
        let keyword = matches!(t.tok, Tok::Word(_)) && !dotted && NOT_CALLS.contains(&name.to_ascii_uppercase().as_str());
        let built_in = schema.as_deref() == Some("pg_catalog") || schema.is_none() && (BUILT_IN_FUNCTIONS.contains(&name.as_str()) || BUILT_IN_TYPES.contains(&name.as_str()));
        if !keyword && !built_in {
            add(needs, format!("{}()", text(first, i)));
        }
    }
}

/// The column whose definition the token at `i` is in (`"c" int DEFAULT nextval(…)`).
fn column_at(st: &[Token], i: usize) -> Option<String> {
    let mut depth = 0;
    let mut j = i;
    while j > 0 {
        j -= 1;
        let t = st.get(j)?;
        if t.is_punct(")") {
            depth += 1;
        } else if t.is_punct("(") {
            if depth == 0 {
                break;
            }
            depth -= 1;
        } else if t.is_punct(",") && depth == 0 {
            break;
        }
    }
    qname(DbKind::Postgres, st, j + 1).map(|(_, c, _)| c)
}

/// `nextval('s'::regclass)` at `i` is the whole default (not `nextval('s') * 10`, not
/// `'INV' || nextval('s')::text`).
fn whole_default(st: &[Token], i: usize) -> bool {
    let at = |k: usize, p: &str| st.get(k).is_some_and(|t| t.is_punct(p));
    let close = if at(i + 3, ")") {
        i + 3
    } else if at(i + 3, "::") && st.get(i + 4).is_some_and(|t| t.is_word("regclass")) && at(i + 5, ")") {
        i + 5
    } else {
        return false;
    };
    i > 0 && st.get(i - 1).is_some_and(|t| t.is_word("DEFAULT")) && st.get(close + 1).is_none_or(|t| at(close + 1, ",") || at(close + 1, ")") || matches!(t.tok, Tok::Word(_)))
}

/// `setval` that runs only where the sequence takes the value: going up and within its bounds.
/// Out of them it is left as it is, as an error would stop the file there. `seq`: SQL giving its
/// name; `value`: a number, or `v.m` from `from`.
fn setval(seq: &str, value: &str, from: &str) -> String {
    format!(
        "SELECT setval({seq}::regclass, {value}) FROM {from}pg_sequence s WHERE s.seqrelid = {seq}::regclass AND s.seqincrement > 0 AND {value} BETWEEN s.seqmin AND s.seqmax;"
    )
}

fn postgres(recs: &[TableRec]) -> Script {
    const PG: DbKind = DbKind::Postgres;
    let mut out = Script { head: vec![format!("{};", crate::plain_strings::PG)], ..Script::default() };
    let schema = |t: &TableRec| t.schema.clone().unwrap_or_else(|| "public".into());
    let find = |from: &str, s: &Option<String>, name: &str| -> Option<&TableRec> {
        let mut named: Vec<&TableRec> = recs.iter().filter(|t| t.name == name && s.as_ref().is_none_or(|s| *s == schema(t))).collect();
        // Without a schema it was on the search path: usually public, else next to the child.
        named.sort_by_key(|t| (schema(t) != "public", schema(t) != from));
        named.first().copied()
    };

    let mut types: Vec<String> = Vec::new();
    let mut made: Vec<String> = Vec::new();
    let mut wanted: Vec<String> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut triggers: Vec<String> = Vec::new();
    let mut later_keys: Vec<String> = Vec::new();
    let mut later_triggers: Vec<String> = Vec::new();
    let mut positions: Vec<String> = Vec::new();
    let mut needs: Vec<String> = Vec::new();
    let mut steps: Vec<String> = Vec::new();
    // nextval defaults: (sequence, table, the column when it is the whole default of an integer
    // column, so that its highest value is the sequence's)
    let mut uses_seq: Vec<(String, String, Option<String>)> = Vec::new();
    // Sequences whose position the backup has.
    let mut placed: Vec<String> = Vec::new();
    let mut rls: Vec<String> = Vec::new();
    let mut rls_tables: Vec<String> = Vec::new();
    // Sequences set from the highest value in use; and ones that can't be.
    let mut from_max: Vec<String> = Vec::new();
    let mut unset: Vec<String> = Vec::new();
    let mut unwritten = Unwritten::default();
    for t in recs {
        let own = schema(t);
        let qn = table_name(PG, Some(&own), &t.name);
        unwritten.of(PG, t, false);
        if t.attach.rls {
            rls.push(format!("ALTER TABLE {qn} ENABLE ROW LEVEL SECURITY;"));
            if !t.attach.policies.is_empty() {
                rls_tables.push(qn.clone());
            }
        }
        if t.attach.rls_forced {
            rls.push(format!("ALTER TABLE {qn} FORCE ROW LEVEL SECURITY;"));
        }
        for c in &t.columns {
            if let Some(ty) = own_type(&c.type_name) {
                let is_table = tokens(PG, &ty).and_then(|st| qname(PG, &st, 0)).is_some_and(|(s, n, _)| find(&own, &s, &n).is_some());
                if !is_table && !types.contains(&ty) {
                    types.push(ty);
                }
            }
        }
        let mut create = Vec::new();
        let mut seqs: Vec<String> = Vec::new();
        for s in splitter::split(&t.ddl, Dialect::Postgres) {
            let st = tokens(PG, &s).unwrap_or_default();
            let word = |i: usize, w: &str| st.get(i).is_some_and(|t| t.is_word(w));
            if word(0, "CREATE") && (word(1, "TRIGGER") || (word(1, "CONSTRAINT") && word(2, "TRIGGER"))) {
                let call = st.iter().position(|t| t.is_word("EXECUTE")).map_or(0, |i| i + 2);
                let f = qname(PG, &st, call);
                let name = f.as_ref().map(|(s, n, _)| table_name(PG, s.as_deref(), n)).unwrap_or_default();
                // Loaded, a trigger fires: say which ones didn't.
                let named = qname(PG, &st, if word(1, "CONSTRAINT") { 3 } else { 2 }).map(|(_, n, _)| n);
                let off = named.is_some_and(|n| t.attach.triggers.iter().any(|g| !g.enabled && g.name == n));
                let was = if off { format!("{}\n", block(trs!(BACKUP_EXPORT_TRIGGER_WAS_DISABLED))) } else { String::new() };
                if f.is_some_and(|(s, n, _)| s.is_none_or(|s| s == "pg_catalog") && BUILT_IN_TRIGGERS.contains(&n.as_str())) {
                    triggers.push(format!("{was}{s};"));
                } else {
                    later_triggers.push(format!("{was}{}", later(tr!(BACKUP_EXPORT_TRIGGER_NEEDS, function = name), &s)));
                }
                continue;
            }
            if word(0, "ALTER") && word(1, "TABLE") && word_at(&st, "FOREIGN").is_some() {
                let refs = word_at(&st, "REFERENCES").map_or(0, |i| i + 1);
                let Some((ps, pn, next)) = qname(PG, &st, refs) else {
                    keys.push(format!("{s};"));
                    continue;
                };
                match find(&own, &ps, &pn) {
                    Some(p) => {
                        let full = table_name(PG, Some(&schema(p)), &p.name);
                        // The name in full: which schemas are searched may differ where it loads.
                        let (from, to) = (st.get(refs).map_or(0, |t| t.start), st.get(next - 1).map_or(0, |t| t.end));
                        let sql = format!("{}{full}{}", s.get(..from).unwrap_or_default(), s.get(to..).unwrap_or_default());
                        if rows_missing(p, recs) && !t.structure_only {
                            later_keys.push(later(tr!(BACKUP_EXPORT_KEY_NEEDS_ROWS, table = full), &sql));
                        } else {
                            keys.push(format!("{sql};"));
                        }
                    }
                    None => {
                        let full = table_name(PG, ps.as_deref(), &pn);
                        later_keys.push(later(tr!(BACKUP_EXPORT_KEY_NEEDS_TABLE, table = full), &s));
                    }
                }
                continue;
            }
            if word(0, "CREATE") && word(1, "SEQUENCE") {
                if let (Some(a), Some(b)) = (st.get(2), st.last()) {
                    seqs.push(s.get(a.start..b.end).unwrap_or_default().to_owned());
                }
            }
            // `nextval('shared'::regclass)`: a sequence of its own, which no table here makes.
            for (i, tk) in st.iter().enumerate() {
                if tk.is_word("nextval") && st.get(i + 2).is_some_and(|x| x.tok == Tok::Str) {
                    let lit = st.get(i + 2).and_then(|t| s.get(t.start..t.end)).unwrap_or_default();
                    let name = lit.trim_matches('\'').replace("''", "'");
                    let col = column_at(&st, i).filter(|c| {
                        whole_default(&st, i) && t.columns.iter().any(|d| d.name == *c && matches!(d.type_name.as_str(), "smallint" | "integer" | "bigint"))
                    });
                    uses_seq.push((name.clone(), qn.clone(), col));
                    if !wanted.contains(&name) {
                        wanted.push(name);
                    }
                }
            }
            uses(&st, &s, &mut needs, &mut types);
            create.push(format!("{s};"));
        }
        // Where the sequences stood, so that the next row gets a new number.
        let identity: Vec<String> =
            t.ddl.lines().filter(|l| l.contains(" AS IDENTITY")).filter_map(|l| tokens(PG, l).and_then(|st| qname(PG, &st, 0)).map(|(_, c, _)| c)).collect();
        let rest = t.attach.sequences.iter().filter(|(n, _)| !seqs.contains(n)).count();
        let serial = |c: &str| format!("pg_get_serial_sequence({}, {})", string_literal(PG, &qn), string_literal(PG, c));
        let mut placed_here: Vec<&String> = Vec::new();
        for (name, n) in &t.attach.sequences {
            placed.push(name.clone());
            if seqs.contains(name) {
                if *n >= 1 {
                    positions.push(setval(&string_literal(PG, name), &n.to_string(), ""));
                }
                continue;
            }
            // An identity column makes its own sequence, under a name the server picks:
            // usually `<table>_<column>_seq`.
            let bare = tokens(PG, name).and_then(|st| qname(PG, &st, 0)).map(|(_, b, _)| b).unwrap_or_default();
            let col = match (identity.as_slice(), rest) {
                ([c], 1) => Some(c),
                _ => identity.iter().find(|c| bare == format!("{}_{}_seq", t.name, c)),
            };
            if let Some(c) = col {
                if *n >= 1 {
                    positions.push(setval(&serial(c), &n.to_string(), ""));
                }
                placed_here.push(c);
            }
        }
        // The others from their rows (an empty table: left as it is).
        for c in identity.iter().filter(|c| !placed_here.contains(c)) {
            positions.push(setval(&serial(c), "v.m", &format!("(SELECT max({})::bigint AS m FROM {qn}) AS v, ", quote(PG, c))));
            from_max.push(format!("{qn}.{}", quote(PG, c)));
        }
        steps.extend(identity.iter().map(|c| format!("{qn}.{}", quote(PG, c))));
        steps.extend(seqs.iter().cloned());
        made.extend(seqs);
        out.tables.push(create);
    }

    if !types.is_empty() {
        let list = types.iter().map(|t| inline(t)).collect::<Vec<_>>().join(", ");
        out.head.push(block(&tr!(BACKUP_EXPORT_TYPES_COMMENT, types = list)));
        out.notes.push(tr!(BACKUP_EXPORT_TYPES_NOTE, types = list));
    }
    if !needs.is_empty() {
        let list = needs.iter().map(|t| inline(t)).collect::<Vec<_>>().join(", ");
        out.head.push(block(&tr!(BACKUP_EXPORT_NEEDS, names = list)));
        out.notes.push(tr!(BACKUP_EXPORT_NEEDS, names = list));
    }
    let bare = |n: &str| n.trim_start_matches("public.").to_owned();
    let unmade: Vec<&String> = wanted.iter().filter(|w| !made.iter().any(|m| bare(m) == bare(w))).collect();
    // Also a schema that has a sequence and no table.
    let seq_schemas = made.iter().chain(unmade.iter().copied()).filter_map(|n| tokens(PG, n).and_then(|st| qname(PG, &st, 0)).and_then(|(s, _, _)| s));
    let mut schemas: Vec<String> = recs.iter().map(schema).chain(seq_schemas).filter(|s| s != "public").collect();
    schemas.sort();
    schemas.dedup();
    out.head.extend(schemas.iter().map(|s| format!("CREATE SCHEMA IF NOT EXISTS {};", quote(PG, s))));
    for w in &unmade {
        out.head.push(format!("CREATE SEQUENCE IF NOT EXISTS {w};"));
        steps.push((*w).clone());
    }
    // A sequence of several tables, or one made by hand: the backup has no position for it,
    // so the highest number in use (an empty table: left as it is).
    // Only where every default using it is the sequence alone, on an integer column; else the
    // numbers in use don't say where it was, and the notes say so.
    for w in wanted.iter().filter(|w| !placed.iter().any(|p| bare(p) == bare(w))) {
        let using: Vec<&(String, String, Option<String>)> = uses_seq.iter().filter(|u| bare(&u.0) == bare(w)).collect();
        let max: Option<Vec<String>> = using.iter().map(|(_, tq, c)| c.as_ref().map(|c| format!("SELECT max({})::bigint AS m FROM {tq}", quote(PG, c)))).collect();
        match max {
            Some(max) if !max.is_empty() => {
                let from = format!("(SELECT max(m) AS m FROM ({}) AS u) AS v, ", max.join(" UNION ALL "));
                positions.push(setval(&string_literal(PG, w), "v.m", &from));
                from_max.push(w.clone());
            }
            _ => unset.push(w.clone()),
        }
    }
    if !from_max.is_empty() {
        out.notes.push(tr!(BACKUP_EXPORT_SEQ_FROM_MAX, names = from_max.iter().map(|t| inline(t)).collect::<Vec<_>>().join(", ")));
    }
    if !unset.is_empty() {
        out.notes.push(tr!(BACKUP_EXPORT_SEQ_UNSET, names = unset.iter().map(|t| inline(t)).collect::<Vec<_>>().join(", ")));
    }
    if !steps.is_empty() {
        let list = steps.iter().map(|t| inline(t)).collect::<Vec<_>>().join(", ");
        out.notes.push(tr!(BACKUP_EXPORT_SEQ_STEPS, names = list));
    }
    left_out(&mut out.notes, later_keys.len(), later_triggers.len());
    if !rls_tables.is_empty() {
        out.notes.push(tr!(BACKUP_EXPORT_RLS_NOTE, tables = rls_tables.iter().map(|t| inline(t)).collect::<Vec<_>>().join(", ")));
    }
    // Row level security after the rows: on before the policies are, so others read nothing.
    for part in [positions, keys, triggers, rls, later_keys, later_triggers] {
        out.tail.extend(part);
    }
    unwritten.finish(&mut out);
    out
}

// ---- MySQL --------------------------------------------------------------------------------

fn mysql(recs: &[TableRec]) -> Script {
    const MY: DbKind = DbKind::Mysql;
    let mut out = Script::default();
    let mut later_keys = Vec::new();
    let mut keys_left = 0;
    out.head.push("/*!40101 SET NAMES utf8mb4 */;".into());
    out.head.push("SET @dbc_time_zone = @@SESSION.time_zone, @dbc_sql_mode = @@SESSION.sql_mode, @dbc_foreign_key_checks = @@SESSION.foreign_key_checks;".into());
    // TIMESTAMP values were read in UTC: written back in UTC whatever the session's zone.
    out.head.push("SET time_zone = '+00:00';".into());
    // Zero dates and other values strict modes refuse load as they were, as in
    // the SQL dumps.
    out.head.push("SET SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO';".into());
    // Tables and rows in any order, also ones that point at each other.
    out.head.push("SET FOREIGN_KEY_CHECKS = 0;".into());
    let mut unwritten = Unwritten::default();
    for t in recs {
        unwritten.of(MY, t, true);
        let mut lines: Vec<String> = Vec::new();
        // (Not `lines()`: a name keeps its `\r\n`.)
        for line in t.ddl.trim().trim_end_matches(';').split('\n') {
            let parent = line.trim_start().starts_with("CONSTRAINT ").then(|| tokens(MY, line)).flatten().and_then(|st| {
                let key = word_at(&st, "FOREIGN")?;
                let refs = word_at(&st, "REFERENCES").filter(|i| *i > key)?;
                let (db, name, _) = qname(MY, &st, refs + 1)?;
                Some((db, name))
            });
            // A name with a database in front is in another one: not in this backup.
            let missing = parent.filter(|(db, name)| db.is_some() || !recs.iter().any(|r| r.name.eq_ignore_ascii_case(name)));
            match missing {
                Some((db, name)) => {
                    let full = db.map_or_else(|| quote(MY, &name), |d| format!("{}.{}", quote(MY, &d), quote(MY, &name)));
                    let sql = format!("ALTER TABLE {} ADD {}", quote(MY, &t.name), line.trim().trim_end_matches(','));
                    later_keys.push(later(tr!(BACKUP_EXPORT_KEY_NEEDS_TABLE, table = full), &sql));
                    keys_left += 1;
                }
                None => lines.push(line.to_owned()),
            }
        }
        // The line before the closing parenthesis has no comma.
        if let Some(prev) = lines.iter().rposition(|l| l.starts_with(')')).and_then(|i| i.checked_sub(1)) {
            if let Some(l) = lines.get_mut(prev) {
                *l = l.trim_end().trim_end_matches(',').to_owned();
            }
        }
        let ddl = lines.join("\n");
        let create = match definition(&ddl, Dialect::Mysql) {
            Some(create) => vec![create],
            None => {
                if !ddl.is_empty() {
                    unsafe_definition(&mut out, &mut later_keys, &t.name, &ddl);
                }
                Vec::new()
            }
        };
        out.tables.push(create);
    }
    left_out(&mut out.notes, keys_left, 0);
    out.tail.push("SET time_zone = @dbc_time_zone, sql_mode = @dbc_sql_mode, foreign_key_checks = @dbc_foreign_key_checks;".into());
    out.tail.extend(later_keys);
    unwritten.finish(&mut out);
    out
}

// ---- SQLite -------------------------------------------------------------------------------

fn sqlite(recs: &[TableRec]) -> Script {
    let mut out = Script { head: vec!["PRAGMA foreign_keys = OFF;".into()], ..Script::default() };
    let mut missing: Vec<String> = Vec::new();
    let mut odd: Vec<String> = Vec::new();
    let mut unwritten = Unwritten::default();
    for t in recs {
        unwritten.of(DbKind::Sqlite, t, true);
        let st = tokens(DbKind::Sqlite, &t.ddl).unwrap_or_default();
        for (i, _) in st.iter().enumerate().filter(|(_, t)| t.is_word("REFERENCES")) {
            let Some((_, name, _)) = qname(DbKind::Sqlite, &st, i + 1) else { continue };
            if !recs.iter().any(|r| r.name.eq_ignore_ascii_case(&name)) {
                missing.push(tr!(BACKUP_EXPORT_SQLITE_NEEDS, table = quote(DbKind::Sqlite, &t.name), parent = quote(DbKind::Sqlite, &name)));
            }
        }
        // Whoever made the database file can write anything into the stored definition.
        let makes = |s: &str| {
            let st = tokens(DbKind::Sqlite, s).unwrap_or_default();
            let word = |i: usize| st.get(i).and_then(|t| s.get(t.start..t.end)).unwrap_or_default().to_ascii_uppercase();
            word(0) == "CREATE" && matches!(word(1).as_str(), "TABLE" | "INDEX" | "UNIQUE" | "VIRTUAL")
        };
        let mut create = Vec::new();
        for s in splitter::split(&t.ddl, Dialect::Sqlite) {
            match definition(&s, Dialect::Sqlite).filter(|_| makes(&s)) {
                Some(d) => create.push(d),
                None => unsafe_definition(&mut out, &mut odd, &t.name, &s),
            }
        }
        out.tables.push(create);
    }
    out.tail.append(&mut odd);
    missing.dedup();
    out.tail.push("PRAGMA foreign_keys = ON;".into());
    out.tail.extend(missing.iter().map(|m| block(&inline(m))));
    if !missing.is_empty() {
        out.notes.push(tr!(BACKUP_EXPORT_PARENTS_MISSING, count = missing.len()));
    }
    unwritten.finish(&mut out);
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn rec(name: &str, ddl: &str, types: &[&str]) -> TableRec {
        TableRec {
            name: name.into(),
            ddl: ddl.into(),
            columns: types.iter().map(|t| super::super::format::ColDef { name: "c".into(), type_name: (*t).into(), ..Default::default() }).collect(),
            ..serde_json::from_str(r#"{"name":"","columns":[]}"#).unwrap()
        }
    }

    #[test]
    fn types_that_need_defining() {
        for t in BUILT_IN_TYPES.iter().copied().chain(["numeric(10,2)", "timestamp(3) with time zone", "character varying(20)[]", "interval day to second(3)", "bit(3)", "integer[]"]) {
            assert_eq!(own_type(t), None, "{t}");
        }
        for (t, name) in [("mood", "mood"), ("shop.mood[]", "shop.mood"), ("geometry(Point,4326)", "geometry"), ("\"My (Type)\"", "\"My (Type)\""), ("vector(3)", "vector")] {
            assert_eq!(own_type(t).as_deref(), Some(name), "{t}");
        }
    }

    /// What the backup has and the file leaves out is named, with its
    /// statements in comments, line for line.
    #[test]
    fn what_the_file_leaves_out_is_named() {
        use super::super::format::{Named, Trigger};
        for kind in [DbKind::Mysql, DbKind::Sqlite] {
            let mut t = rec("c", "CREATE TABLE `c` (\n  `x` int\n)", &[]);
            t.attach.triggers = vec![Trigger { name: "tr".into(), sql: "CREATE TRIGGER tr BEFORE INSERT ON c FOR EACH ROW\nBEGIN\n  SET NEW.x = 1;\r\nEND".into(), enabled: true }];
            t.attach.views = vec![Named { name: "v".into(), sql: "CREATE VIEW v AS select 1 AS one".into(), extra: Vec::new() }];
            t.attach.grants = vec!["GRANT SELECT ON c TO bob".into()];
            let s = script(kind, &[t.clone(), rec("d", "CREATE TABLE `d` (\n  `x` int\n)", &[])]);
            let note = s.notes.iter().find(|n| n.contains("没有写进文件")).unwrap_or_else(|| panic!("{kind:?}: {:?}", s.notes));
            assert!(note.contains("触发器") && note.contains("tr") && note.contains("视图 v") && note.contains("权限"), "{note}");
            let tail = s.tail.join("\n");
            for l in ["-- CREATE TRIGGER tr BEFORE INSERT ON c FOR EACH ROW", "--   SET NEW.x = 1;", "-- END;", "-- CREATE VIEW v AS select 1 AS one;", "-- GRANT SELECT ON c TO bob;"] {
                assert!(tail.lines().any(|x| x == l), "{kind:?}: {l}\n{tail}");
            }
            assert!(tail.lines().filter(|l| l.contains("SET NEW") || l.contains("GRANT")).all(|l| l.starts_with("-- ")), "{tail}");
        }
    }

    /// PostgreSQL: row level security on after the rows, a disabled trigger said, every identity
    /// column and every shared sequence placed, and what the definitions use named.
    #[test]
    fn postgres_rows_security_sequences_and_what_is_used() {
        use super::super::format::{Named, Trigger};
        let ddl = "CREATE TABLE \"public\".\"two\" (\n    \"a\" integer GENERATED ALWAYS AS IDENTITY NOT NULL,\n    \"b\" integer GENERATED BY DEFAULT AS IDENTITY NOT NULL,\n    \"x\" integer DEFAULT nextval('seqs.n'::regclass),\n    \"tag\" text COLLATE public.mycoll,\n    CONSTRAINT \"c1\" CHECK ((f1(x) >= 0)),\n    CONSTRAINT \"c2\" CHECK (((tag)::e1 <> 'b'::e1))\n);\nCREATE INDEX i1 ON public.two USING btree (lower(tag), shop.f2(x));\nCREATE TRIGGER tr BEFORE UPDATE ON public.two FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger();\n";
        let named = |mut t: TableRec, names: &[&str]| {
            for (c, n) in t.columns.iter_mut().zip(names) {
                c.name = (*n).into();
            }
            t
        };
        let mut two = named(rec("two", ddl, &["integer", "integer", "integer", "text"]), &["a", "b", "x", "tag"]);
        two.attach.sequences = vec![("public.two_a_seq".into(), 5), ("public.two_b_seq".into(), 7)];
        two.attach.triggers = vec![Trigger { name: "tr".into(), sql: String::new(), enabled: false }];
        (two.attach.rls, two.attach.rls_forced) = (true, true);
        two.attach.policies = vec![Named { name: "p1".into(), sql: "CREATE POLICY \"p1\" ON \"public\".\"two\" AS PERMISSIVE FOR ALL TO PUBLIC USING (true)".into(), extra: Vec::new() }];
        let u = |n: &str| named(rec(n, &format!("CREATE TABLE \"public\".\"{n}\" (\n    \"id\" integer DEFAULT nextval('shared'::regclass)\n);\n"), &["integer"]), &["id"]);
        // Defaults that are more than the sequence: not set, said.
        let odd = rec(
            "odd",
            "CREATE TABLE \"public\".\"odd\" (\n    \"code\" text DEFAULT ('INV'::text || lpad((nextval('inv_seq'::regclass))::text, 6, '0'::text)),\n    \"n\" bigint DEFAULT (nextval('s10'::regclass) * 10),\n    \"t\" text DEFAULT (nextval('st'::regclass))::text,\n    \"w\" text DEFAULT nextval('sw'::regclass)\n);\n",
            &["text", "bigint", "text", "text"],
        );
        let odd = named(odd, &["code", "n", "t", "w"]);
        let s = script(DbKind::Postgres, &[two, u("u1"), u("u2"), odd]);
        let (head, tail) = (s.head.join("\n"), s.tail.join("\n"));
        assert!(head.contains("CREATE SCHEMA IF NOT EXISTS \"seqs\";") && head.contains("CREATE SEQUENCE IF NOT EXISTS seqs.n;"), "{head}");
        assert!(tail.contains("'a')::regclass, 5) FROM pg_sequence s") && tail.contains("'b')::regclass, 7) FROM"), "{tail}");
        assert!(tail.contains("SELECT setval('shared'::regclass, v.m) FROM (SELECT max(m) AS m FROM (SELECT max(\"id\")::bigint AS m FROM \"public\".\"u1\" UNION ALL SELECT max(\"id\")::bigint AS m FROM \"public\".\"u2\") AS u) AS v, pg_sequence s WHERE s.seqrelid = 'shared'::regclass AND s.seqincrement > 0 AND v.m BETWEEN s.seqmin AND s.seqmax;"), "{tail}");
        assert!(tail.contains("SELECT setval('seqs.n'::regclass, v.m) FROM (SELECT max(m) AS m FROM (SELECT max(\"x\")::bigint AS m FROM \"public\".\"two\") AS u)"), "{tail}");
        let at = |l: &str| tail.find(l).unwrap_or_else(|| panic!("{l}\n{tail}"));
        assert!(at("SELECT setval(") < at("ALTER TABLE \"public\".\"two\" ENABLE ROW LEVEL SECURITY;"));
        assert!(at("ENABLE ROW LEVEL SECURITY;") < at("ALTER TABLE \"public\".\"two\" FORCE ROW LEVEL SECURITY;"));
        assert!(at("FORCE ROW LEVEL SECURITY;") < at("-- CREATE POLICY \"p1\""));
        assert!(tail.contains("原来是停用的，导入后会是启用的\nCREATE TRIGGER tr BEFORE UPDATE"), "{tail}");
        let notes = s.notes.join("\n");
        for n in ["f1()", "shop.f2()", "public.mycoll", "e1", "策略补上之前", "行级权限策略 \"p1\"", "步长", "\"public\".\"two\".\"a\"", "seqs.n"] {
            assert!(notes.contains(n), "{n}: {notes}");
        }
        let unset = s.notes.iter().find(|n| n.contains("自己用 setval")).unwrap_or_else(|| panic!("{notes}"));
        for n in ["inv_seq", "s10", "st", "sw"] {
            assert!(unset.contains(n) && !tail.contains(&format!("'{n}'::regclass")), "{n}: {unset}\n{tail}");
        }
        assert!(!tail.contains("\"nextval\""), "{tail}");
        for n in ["lower()", "btree", "nextval()", "\"two\"()"] {
            assert!(!notes.contains(n), "{n}: {notes}");
        }
    }

    #[test]
    fn mysql_keys_to_tables_that_are_not_there() {
        let ddl = "CREATE TABLE `c` (\n  `id` int NOT NULL COMMENT 'FOREIGN KEY, REFERENCES `x`',\n  KEY `k` (`p`),\n  CONSTRAINT `chk` CHECK ((`id` > 0)),\n  CONSTRAINT `a` FOREIGN KEY (`p`) REFERENCES `P` (`id`),\n  CONSTRAINT `b` FOREIGN KEY (`q`) REFERENCES `gone` (`id`) ON DELETE CASCADE,\n  CONSTRAINT `z` FOREIGN KEY (`q`) REFERENCES `other`.`p` (`id`)\n) ENGINE=InnoDB COMMENT='x;'";
        let s = script(DbKind::Mysql, &[rec("c", ddl, &[]), rec("p", "CREATE TABLE `p` (\n  `id` int NOT NULL\n)", &[])]);
        assert_eq!(s.tables[0].len(), 1);
        let made = &s.tables[0][0];
        assert!(made.contains("REFERENCES `P` (`id`)\n) ENGINE") && made.contains("`chk`") && !made.contains("gone") && !made.contains("other"), "{made}");
        let tail = s.tail.join("\n");
        assert!(tail.contains("-- ALTER TABLE `c` ADD CONSTRAINT `b` FOREIGN KEY (`q`) REFERENCES `gone` (`id`) ON DELETE CASCADE;"), "{tail}");
        assert!(tail.contains("`other`.`p`") && s.notes.len() == 1, "{tail}");
    }
}
