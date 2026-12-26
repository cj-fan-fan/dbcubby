//! What the AI helpers take out of the texts they send, on top of
//! [`crate::store::redact`]:
//!
//! - user names and passwords of connection strings anywhere in the editor text, comments and
//!   string literals included (`-- postgres://admin:pw@host/db`, `'host=… user=admin password=…'`);
//! - values in error messages. Databases put the data itself into errors: `invalid input
//!   syntax for type integer: "boss@example.com"`, `Key (email)=(boss@example.com) already
//!   exists`, `Duplicate entry 'x' for key …`, `Failing row contains (…)`. Quoted text that is
//!   not in the statement itself, and every key / row value list, become [`hidden`]; an error
//!   raised by a PL/pgSQL function is hidden whole (see [`hide_error_values`]).

use crate::i18n::msg;

/// What hidden text is replaced with (in the UI language, like the rest of the prompt).
pub fn hidden() -> &'static str {
    trs!(AI_HIDDEN)
}

/// `scheme://user:password@host` → `scheme://[hidden]@host`, and `user=` / `password=` in
/// libpq-style connection strings (`host=… user=… password=…`).
pub fn strip_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        // The scheme must be letters right before `://`.
        let head = &rest[..i];
        let scheme_ok = head
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || "+.-".contains(c));
        let auth_start = i + 3;
        let tail = &rest[auth_start..];
        let auth_end = tail
            .find(|c: char| c.is_whitespace() || "/?#'\"`)<>,;".contains(c))
            .unwrap_or(tail.len());
        let auth = &tail[..auth_end];
        out.push_str(head);
        out.push_str("://");
        match auth.rfind('@') {
            Some(at) if scheme_ok && at > 0 => {
                out.push_str(hidden());
                out.push_str(&auth[at..]);
            }
            _ => out.push_str(auth),
        }
        rest = &tail[auth_end..];
    }
    out.push_str(rest);
    conninfo(&out)
}

/// `user=x` / `password=x` (any case) on lines that look like a libpq connection string.
fn conninfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (n, line) in text.split('\n').enumerate() {
        if n > 0 {
            out.push('\n');
        }
        let low = line.to_ascii_lowercase();
        if !(low.contains("host=") || low.contains("dbname=") || low.contains("hostaddr=")) {
            out.push_str(line);
            continue;
        }
        let mut i = 0;
        let bytes = line.as_bytes();
        while i < line.len() {
            let hit = ["user=", "password=", "username="].iter().find(|k| {
                low[i..].starts_with(**k)
                    && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
            });
            if let Some(k) = hit {
                out.push_str(&line[i..i + k.len()]);
                let v = &line[i + k.len()..];
                let end = v
                    .find(|c: char| c.is_whitespace() || "'\"`),;".contains(c))
                    .unwrap_or(v.len());
                if end > 0 {
                    out.push_str(hidden());
                }
                i += k.len() + end;
            } else {
                let ch = line[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

/// Labels the editor puts before the parts of an error after the message (and the server's
/// own English ones).
/// The editor's labels come in either UI language: the error may have been shown before a
/// language switch.
fn parts() -> [&'static str; 12] {
    let [d, h, c, x] = [
        &msg::AI_LABEL_DETAIL,
        &msg::AI_LABEL_HINT,
        &msg::AI_LABEL_CODE,
        &msg::AI_LABEL_CONTEXT,
    ];
    [
        d.zh,
        d.en,
        h.zh,
        h.en,
        c.zh,
        c.en,
        x.zh,
        x.en,
        "\nDETAIL:",
        "\nHINT:",
        "\nCONTEXT:",
        "\nWHERE:",
    ]
}

/// How PostgreSQL ends a key value list; the value itself can contain `)`.
const KEY_ENDS: [&str; 4] = [
    ") already exists",
    ") is not present in table",
    ") is still referenced from table",
    ") conflicts with existing key",
];

/// An error message with the data in it hidden. `sql` is the statement as sent (masked): quoted
/// text that also appears in it (names of tables, columns, types) stays, so the AI can still
/// tell what went wrong.
///
/// - An error raised by the database's own code (PL/pgSQL in the context, or SQLSTATE P0001
///   from `RAISE EXCEPTION`) is hidden whole: its text is whatever the function put in it.
/// - Any other context is dropped (PostgreSQL puts the input itself there, e.g. `JSON data,
///   line 1: …`).
/// - Value lists (`Key (a)=(…)`, `Failing row contains (…)`, MongoDB `dup key: { … }`) are
///   hidden up to where the server's own text resumes, not the first `)` / `}`.
/// - A quoted value that goes on after its closing quote (`"a"b"`) is hidden to the last quote
///   of the line.
pub fn hide_error_values(error: &str, sql: &str) -> String {
    if error.is_empty() {
        return String::new();
    }
    let ctx = &msg::AI_LABEL_CONTEXT;
    let ctx_at = [ctx.zh, ctx.en, "\nCONTEXT:", "\nWHERE:"]
        .iter()
        .filter_map(|l| error.find(l).map(|i| (i, l.len())))
        .min();
    let (body, ctx) = match ctx_at {
        Some((i, n)) => (&error[..i], &error[i + n..]),
        None => (error, ""),
    };
    let code = body
        .lines()
        .find_map(|l| {
            let c = &msg::AI_LABEL_CODE;
            [c.zh, c.en]
                .into_iter()
                .find_map(|p| l.strip_prefix(p.trim_start_matches('\n')))
        })
        .map(str::trim);
    // Raised inside a function, in any language (PL/pgSQL, PL/Python `plpy.error`, PL/Perl
    // `elog`, SQL functions…): its text is whatever the function put in it.
    let ctx_low = ctx.to_lowercase();
    // "函数" is what a PostgreSQL server with Chinese messages writes (scan.rs ALLOWLIST).
    if ctx_low.contains("function") || ctx.contains("函数") || code == Some("P0001") {
        let mut out = tr!(AI_HIDDEN_ERROR_RAISED_DATABASE_FUNCTION, HIDDEN = hidden());
        if let Some(c) = code {
            out.push_str(trs!(AI_LABEL_CODE));
            out.push_str(c);
        }
        let funcs: Vec<&str> = ctx
            .lines()
            .map(str::trim)
            .filter(|l| {
                l.starts_with("PL/") && l.contains(" function ") && !l.contains(['"', '\''])
            })
            .collect();
        if !funcs.is_empty() {
            out.push_str(trs!(AI_LABEL_CONTEXT));
            out.push_str(&funcs.join("\n"));
        }
        return out;
    }
    // MongoDB `Document failed validation: { failingDocumentId: …, details: { …
    // consideredValue: … } }` (or the driver's `message: "Document failed validation", details:
    // …`): everything after the phrase in that part.
    const VALIDATION: &str = "document failed validation";
    if let Some(at) = find_ci(body, VALIDATION) {
        let pre = &body[..at];
        let (pre, quote) = match pre.chars().last() {
            Some(q @ ('"' | '\'')) => (&pre[..pre.len() - 1], q.to_string()),
            _ => (pre, String::new()),
        };
        let after = at + VALIDATION.len();
        let end = part_end(body, after);
        let mut out = hide_values(pre, sql);
        out.push_str(&quote);
        out.push_str(&body[at..after]);
        if !body[after..end]
            .trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .is_empty()
        {
            out.push_str(&quote);
            out.push_str(": ");
            out.push_str(hidden());
        }
        out.push_str(&hide_values(&body[end..], sql));
        return out;
    }
    hide_values(body, sql)
}

/// End of the part of `s` that starts at `from`: the next label of [`parts`], or the end.
fn part_end(s: &str, from: usize) -> usize {
    parts()
        .iter()
        .filter_map(|l| s[from..].find(l).map(|i| from + i))
        .min()
        .unwrap_or(s.len())
}

fn hide_values(error: &str, sql: &str) -> String {
    let sql_low = sql.to_lowercase();
    // (ASCII lower case: the same byte offsets.)
    let low = error.to_ascii_lowercase();
    let mut out = String::with_capacity(error.len());
    let mut rest = error;
    // Where each kind of value comes next in `error`, searched for again only once passed: one
    // pass over the error, not one for each value in it (v1.15.2 sweep: 30,000 quotes took a
    // second). `Some(None)`: there is none further on.
    let mut ahead: [Option<Option<usize>>; 4] = [None; 4];
    let mut kept: std::collections::HashMap<&str, bool> = std::collections::HashMap::new();
    loop {
        let base = error.len() - rest.len();
        for (k, at) in ahead.iter_mut().enumerate() {
            if at.is_none_or(|a| a.is_some_and(|a| a < base)) {
                // Value lists: `Key (a, b)=(…)`, `Failing row contains (…)`, `dup key: { … }`.
                let found = match k {
                    0 => rest.find(")=("),
                    1 => low[base..].find("row contains ("),
                    2 => rest.find(['"', '\'', '“', '「']),
                    _ => low[base..].find("dup key: {"),
                };
                *at = Some(found.map(|f| base + f));
            }
        }
        let next = ahead
            .iter()
            .enumerate()
            .filter_map(|(k, at)| at.flatten().map(|a| (a - base, k)))
            .min_by_key(|(at, _)| *at);
        let Some((at, what)) = next else {
            out.push_str(rest);
            break;
        };
        match what {
            0 | 1 | 3 => {
                let open = match what {
                    0 => at + 2,
                    1 => at + "row contains ".len(),
                    _ => at + "dup key: ".len(),
                };
                out.push_str(&rest[..=open]);
                out.push_str(&if what == 3 {
                    format!(" {} ", hidden())
                } else {
                    hidden().to_owned()
                });
                let end = part_end(rest, open);
                let part = &rest[open + 1..end];
                let close = if what == 0 {
                    KEY_ENDS.iter().filter_map(|k| part.rfind(k)).max()
                } else {
                    None
                }
                .or_else(|| part.rfind(if what == 3 { '}' } else { ')' }))
                .map_or(end, |c| open + 1 + c);
                rest = &rest[close..];
            }
            _ => {
                let q = rest[at..].chars().next().unwrap();
                let closing = match q {
                    '“' => '”',
                    '「' => '」',
                    c => c,
                };
                let body_start = at + q.len_utf8();
                let Some(len) = rest[body_start..].find(closing) else {
                    // An unclosed quote: hide the rest of the line.
                    out.push_str(&rest[..body_start]);
                    let line_end = rest[body_start..]
                        .find('\n')
                        .map_or(rest.len(), |e| body_start + e);
                    if line_end > body_start {
                        out.push_str(hidden());
                    }
                    rest = &rest[line_end..];
                    continue;
                };
                let mut close = body_start + len;
                // `"a"b"`: the value had a quote in it. Everything to the last quote of that
                // line is the value.
                let goes_on = rest[close + closing.len_utf8()..]
                    .chars()
                    .next()
                    .is_some_and(|c| !(c.is_whitespace() || ".,;:)]}".contains(c)));
                if goes_on {
                    let line_end = rest[close..].find('\n').map_or(rest.len(), |e| close + e);
                    close += rest[close..line_end].rfind(closing).unwrap_or(0);
                }
                let body = &rest[body_start..close];
                out.push_str(&rest[..body_start]);
                if !goes_on && (body.is_empty() || *kept.entry(body).or_insert_with(|| keep(body, &sql_low))) {
                    out.push_str(body);
                } else {
                    out.push_str(hidden());
                }
                out.push(closing);
                rest = &rest[close + closing.len_utf8()..];
            }
        }
    }
    out
}

/// Quoted text in an error that is safe to keep: it is in the statement itself (a name the
/// statement used; values written in the statement are sent with it anyway).
fn keep(body: &str, sql_low: &str) -> bool {
    let b = body.to_lowercase();
    if sql_low.contains(&b) {
        return true;
    }
    // `schema.table` / `table.column` / `t.idx_name` whose parts all appear in the statement.
    b.contains('.')
        && b.split('.')
            .all(|p| !p.is_empty() && is_name(p) && sql_low.contains(p))
}

fn is_name(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

fn find_ci(hay: &str, needle: &str) -> Option<usize> {
    hay.to_ascii_lowercase().find(needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How values were hidden before 1.15.3 (every kind searched for again after each value):
    /// the reference.
    fn hide_values_slow(error: &str, sql: &str) -> String {
        let sql_low = sql.to_lowercase();
        let mut out = String::with_capacity(error.len());
        let mut rest = error;
        loop {
            // Value lists: `Key (a, b)=(…)`, `Failing row contains (…)`, `dup key: { … }`.
            let key = rest.find(")=(");
            let failing = find_ci(rest, "row contains (");
            let quote = rest.find(['"', '\'', '“', '「']);
            let dup = find_ci(rest, "dup key: {");
            let next = [
                key.map(|k| (k, 0)),
                failing.map(|f| (f, 1)),
                quote.map(|q| (q, 2)),
                dup.map(|d| (d, 3)),
            ]
            .into_iter()
            .flatten()
            .min_by_key(|(at, _)| *at);
            let Some((at, what)) = next else {
                out.push_str(rest);
                break;
            };
            match what {
                0 | 1 | 3 => {
                    let open = match what {
                        0 => at + 2,
                        1 => at + "row contains ".len(),
                        _ => at + "dup key: ".len(),
                    };
                    out.push_str(&rest[..=open]);
                    out.push_str(&if what == 3 {
                        format!(" {} ", hidden())
                    } else {
                        hidden().to_owned()
                    });
                    let end = part_end(rest, open);
                    let part = &rest[open + 1..end];
                    let close = if what == 0 {
                        KEY_ENDS.iter().filter_map(|k| part.rfind(k)).max()
                    } else {
                        None
                    }
                    .or_else(|| part.rfind(if what == 3 { '}' } else { ')' }))
                    .map_or(end, |c| open + 1 + c);
                    rest = &rest[close..];
                }
                _ => {
                    let q = rest[at..].chars().next().unwrap();
                    let closing = match q {
                        '“' => '”',
                        '「' => '」',
                        c => c,
                    };
                    let body_start = at + q.len_utf8();
                    let Some(len) = rest[body_start..].find(closing) else {
                        // An unclosed quote: hide the rest of the line.
                        out.push_str(&rest[..body_start]);
                        let line_end = rest[body_start..]
                            .find('\n')
                            .map_or(rest.len(), |e| body_start + e);
                        if line_end > body_start {
                            out.push_str(hidden());
                        }
                        rest = &rest[line_end..];
                        continue;
                    };
                    let mut close = body_start + len;
                    // `"a"b"`: the value had a quote in it. Everything to the last quote of that
                    // line is the value.
                    let goes_on = rest[close + closing.len_utf8()..]
                        .chars()
                        .next()
                        .is_some_and(|c| !(c.is_whitespace() || ".,;:)]}".contains(c)));
                    if goes_on {
                        let line_end = rest[close..].find('\n').map_or(rest.len(), |e| close + e);
                        close += rest[close..line_end].rfind(closing).unwrap_or(0);
                    }
                    let body = &rest[body_start..close];
                    out.push_str(&rest[..body_start]);
                    if !goes_on && (body.is_empty() || keep(body, &sql_low)) {
                        out.push_str(body);
                    } else {
                        out.push_str(hidden());
                    }
                    out.push(closing);
                    rest = &rest[close + closing.len_utf8()..];
                }
            }
        }
        out
    }

    /// v1.15.2 sweep: 30,000 quotes took a second or more. The same text as before for any mix
    /// of quotes, value lists and line breaks, in time with the length.
    #[test]
    fn many_values_in_linear_time() {
        let parts = ["'", "\"", "“", "”", "「", "」", "a", "id", "\n", " ", "Key (a)=(", ")", "Failing row contains (", "dup key: { ", "}", ".", "x'y"];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..20_000 {
            let len = (rnd() % 16) as usize;
            let e: String = (0..len).map(|_| parts[(rnd() % parts.len() as u64) as usize]).collect();
            assert_eq!(hide_values(&e, "SELECT id FROM a"), hide_values_slow(&e, "SELECT id FROM a"), "{e:?}");
        }
        let n = 30_000;
        let long_sql = "SELECT 'a' FROM t WHERE x = ".repeat(1000);
        for (e, sql) in [("'a' ".repeat(n), "SELECT 1"), ("'a\n".repeat(n), "SELECT 1"), ("\"b\" ".repeat(n), long_sql.as_str()), (format!("Key (a)=({}1{})", "(".repeat(n), ")".repeat(n)), "SELECT 1")] {
            let t = std::time::Instant::now();
            let _ = hide_values(&e, sql);
            assert!(t.elapsed() < std::time::Duration::from_secs(2), "{:?} for {}…", t.elapsed(), &e[..12]);
        }
    }

    #[test]
    fn connection_strings_lose_user_and_password() {
        let t = strip_userinfo("-- postgres://admin:R19UrlPw@10.1.2.3:5432/prod\nSELECT 1");
        assert_eq!(t, "-- postgres://[已隐藏]@10.1.2.3:5432/prod\nSELECT 1");
        let t = strip_userinfo("// mongodb://u:R19MongoUrlPw@10.1.2.3/admin");
        assert!(!t.contains("R19MongoUrlPw") && !t.contains("u:"), "{t}");
        let t = strip_userinfo("SELECT dblink_connect('postgresql://admin:pw@h/prod')");
        assert!(!t.contains("admin") && !t.contains(":pw"), "{t}");
        let t = strip_userinfo("SELECT * FROM dblink('host=10.1.2.3 port=5433 user=admin password=R19 dbname=prod', 'select 1')");
        assert!(
            !t.contains("user=admin") && !t.contains("R19") && t.contains("dbname=prod"),
            "{t}"
        );
        // Nothing to strip.
        for s in [
            "see https://example.com/a@b",
            "SELECT 'a://b'",
            "WHERE email = 'a@b.c'",
            "user = 'x'",
        ] {
            assert_eq!(strip_userinfo(s), s);
        }
    }

    #[test]
    fn values_in_errors_are_hidden() {
        let sql = "SELECT email::int FROM s.r19_cust ORDER BY id";
        let e = hide_error_values(
            "invalid input syntax for type integer: \"boss-r19@secret.example\"",
            sql,
        );
        assert_eq!(e, "invalid input syntax for type integer: \"[已隐藏]\"");
        let sql = "UPDATE s.r19_cust SET email = lower(email)";
        let e = hide_error_values(
            "duplicate key value violates unique constraint \"r19_cust_email_key\"\n详情：Key (email)=(boss-r19@secret.example) already exists.",
            sql,
        );
        assert!(!e.contains("secret.example"), "{e}");
        assert!(e.contains("Key (email)=([已隐藏])"), "{e}");
        // A constraint name not in the statement is hidden too; that is fine.
        let e = hide_error_values("new row for relation \"orders\" violates check constraint \"c\"\n详情：Failing row contains (1, boss, 13800138000).", "INSERT INTO orders VALUES (1)");
        assert!(
            e.contains("relation \"orders\"") && !e.contains("13800138000"),
            "{e}"
        );
        // MySQL.
        let e = hide_error_values(
            "Duplicate entry 'boss@x.com' for key 'cust.email'",
            "UPDATE cust SET email = lower(email)",
        );
        assert!(
            !e.contains("boss@x.com") && e.contains("'cust.email'"),
            "{e}"
        );
        let e = hide_error_values(
            "Incorrect integer value: 'abc@d' for column 'qty' at row 1",
            "INSERT INTO t (qty) SELECT email FROM c",
        );
        assert_eq!(
            e,
            "Incorrect integer value: '[已隐藏]' for column 'qty' at row 1"
        );
        // Names from the statement stay.
        let e = hide_error_values("column \"emial\" does not exist", "SELECT emial FROM t");
        assert_eq!(e, "column \"emial\" does not exist");
    }

    /// Error texts as real servers write them.
    #[test]
    fn values_in_other_error_shapes_are_hidden() {
        let sql = "INSERT INTO r19_t (id, email, phone) SELECT id, email, phone FROM src";
        // MongoDB E11000: the whole `dup key: { … }`.
        let e = hide_error_values(
            "E11000 duplicate key error collection: r19_err.c index: phone_1 dup key: { phone: 13800138000.0 }",
            sql,
        );
        assert_eq!(
            e,
            "E11000 duplicate key error collection: r19_err.c index: phone_1 dup key: { [已隐藏] }"
        );
        let e = hide_error_values(
            "E11000 dup key: { email: \"a}b@secret.example\", n: 1 }\n详情：x",
            sql,
        );
        assert!(
            !e.contains("secret") && !e.contains("n: 1") && e.ends_with("}\n详情：x"),
            "{e}"
        );
        // RAISE EXCEPTION 'email % is not allowed', NEW.email in a PL/pgSQL trigger.
        for err in [
            "email boss-r19@secret.example is not allowed\n代码：P0001\n上下文：PL/pgSQL function r19_chk() line 3 at RAISE",
            "email boss-r19@secret.example is not allowed\n详情：boss-r19@secret.example\n代码：23514\n上下文：PL/pgSQL function r19_chk() line 3 at RAISE\nSQL statement \"INSERT INTO x VALUES ('boss-r19@secret.example')\"",
            "email boss-r19@secret.example is not allowed\n代码：P0001",
        ] {
            let e = hide_error_values(err, sql);
            assert!(!e.contains("secret") && e.starts_with(hidden()), "{e}");
        }
        let e = hide_error_values(
            "email boss-r19@secret.example is not allowed\n代码：P0001\n上下文：PL/pgSQL function r19_chk() line 3 at RAISE",
            sql,
        );
        assert!(
            e.contains("代码：P0001") && e.contains("PL/pgSQL function r19_chk() line 3 at RAISE"),
            "{e}"
        );
        // Any other context is dropped: PostgreSQL puts the input there (JSON data, line 1: …).
        let e = hide_error_values(
            "invalid input syntax for type json\n详情：Token \"boss\" is invalid.\n代码：22P02\n上下文：JSON data, line 1: boss-r19@secret.example",
            sql,
        );
        assert!(!e.contains("secret") && !e.contains("上下文"), "{e}");
        // Values with `)` or `"` in them.
        let e = hide_error_values(
            "duplicate key value violates unique constraint \"t_email_key\"\n详情：Key (email)=(boss)r19@secret.example) already exists.",
            sql,
        );
        assert!(
            !e.contains("secret") && e.ends_with("Key (email)=([已隐藏]) already exists."),
            "{e}"
        );
        let e = hide_error_values(
            "duplicate key value violates unique constraint \"t_email_key\"\n详情：Key (email)=(a) already exists. boss@secret.example) already exists.",
            sql,
        );
        assert!(!e.contains("secret"), "{e}");
        let e = hide_error_values(
            "invalid input syntax for type integer: \"boss\"r19@secret.example\"",
            sql,
        );
        assert_eq!(e, "invalid input syntax for type integer: \"[已隐藏]\"");
        let e = hide_error_values(
            "Incorrect integer value: 'boss'r19@secret.example' for column 'phone' at row 1",
            sql,
        );
        assert!(
            !e.contains("secret") && e.starts_with("Incorrect integer value: '[已隐藏]'"),
            "{e}"
        );
        let e = hide_error_values(
            "invalid input syntax for type integer: \"email\"r19@secret.example\"",
            sql,
        );
        assert!(!e.contains("secret"), "{e}");
        let e = hide_error_values("new row violates check constraint \"c\"\n详情：Failing row contains (1, a) b, r19@secret.example).", sql);
        assert!(
            !e.contains("secret") && e.ends_with("Failing row contains ([已隐藏])."),
            "{e}"
        );
        // MongoDB $jsonSchema validation details.
        let e = hide_error_values(
            "Document failed validation: { failingDocumentId: 1, details: { operatorName: \"$jsonSchema\", schemaRulesNotSatisfied: [ { consideredValue: 13800138000 } ] } }\n提示：x",
            sql,
        );
        assert_eq!(e, "Document failed validation: [已隐藏]\n提示：x");
        let e = hide_error_values("Write error: WriteError { code: 121, message: \"Document failed validation\", details: Some(Document({\"consideredValue\": Int64(13800138000)})) }", sql);
        assert!(!e.contains("13800138000"), "{e}");
        // Raised in a function of any language.
        for err in [
            "email boss-r19@secret.example is not allowed\n代码：38000\n上下文：Traceback (most recent call last):\n  PL/Python function \"r19_py\", line 2, in <module>\nPL/Python function \"r19_py\"",
            "boss-r19@secret.example\n代码：XX000\n上下文：PL/Perl function \"r19_pl\"",
            "boss-r19@secret.example bad\n代码：22023\n上下文：SQL function \"r19_sql\" statement 1",
        ] {
            let e = hide_error_values(err, sql);
            assert!(!e.contains("secret") && e.starts_with(hidden()), "{e}");
        }
        // Exclusion constraints: two lists on one line.
        let e = hide_error_values(
            "conflicting key value violates exclusion constraint \"x\"\n详情：Key (c)=(r19@secret.example) conflicts with existing key (c)=(r19b@secret.example).",
            sql,
        );
        assert!(
            !e.contains("secret") && e.contains("conflicts with existing key (c)=([已隐藏])"),
            "{e}"
        );
    }
}
