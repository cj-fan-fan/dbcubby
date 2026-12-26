//! The loose rules (1.17.0): whether a text looks like it holds a password, read as plain text.
//!
//! [`super::redact`] reads each language by its own grammar and finds a password by its place.
//! These rules don't tell strings, comments and names apart, so no dialect's quotes, `$$`,
//! backticks or comment markers can hide a password from them; they ask only whether something
//! looks like a password with its value:
//!
//! - a password word (`password`, `passwd`, `pwd`, `secret`, `token`, `api_key`, `credential`,
//!   `creds`, `auth`, `requirepass`, `masterauth`, `PGPASSWORD`, `PGPASS`, `MYSQL_PWD`,
//!   `auth-pass`, `db_pass`, `--password`, 密码 / 口令 / 密钥) followed by `=`, `:`, a string
//!   (`'…'`, `$$…$$`, `E'…'`), a format's placeholder with strings given to it
//!   (`format('… PASSWORD %L', 'u', 'x')`), a call with a
//!   string (`auth("u", "p")`), a list with one (`secrets: ["…"]`), quotes joined on
//!   (`PASSWORD ''' || …`); or by something like a value (`hunter2`, `Hq7zXv`: [`value_like`])
//!   directly, after `is`, after a note in parentheses (`password (prod): …`), after `-` / `->`;
//!   in ODBC's braces (`Pwd={…}`); as an XML element's text (`<password>…</password>`,
//!   `<property name="…password">…</property>`, `<entry key="password">…</entry>`);
//! - a password word followed by parts that only say which one (`SECRET_KEY_BASE`, `_PROD`,
//!   `_V2`: [`qualifier`]); `api key`, `access key`, `private key`, `secret key` with a space;
//!   密码 then 都 / 一律 / 统一… and 是 / 为 / 改成 / 设为… (or 统一用) before the value;
//! - `IDENTIFIED BY` / `IDENTIFIED WITH … BY|AS`; `PASSWORD FOR … =`;
//! - `scheme://user:password@`; `user:password@host` without a scheme (`db`, `localhost:3306`,
//!   a port by name `db:PORT` / `db:${PORT}`, Oracle's `db:1521:ORCL`, Go's `@tcp(…)`:
//!   [`host_like`]); `APP_KEY=base64:…`;
//! - `-pvalue` / `-p value` on a line with `mysql…`, `mariadb…` or `mongo…`; `-a value` after
//!   `redis-cli`;
//! - `>password` / `<password` on a line with `SETUSER`;
//! - a string in a password column of `INSERT … (…) VALUES (…)`;
//! - in a comment, a password word with something password-like anywhere on its line
//!   (`-- root / Hq7zXv (pw)`), or ending its line with the value on the next one
//!   (`-- password:` / `-- Hq7zXv`);
//! - a JSON Web Token anywhere (`eyJ….eyJ….…`, three parts of base64url: Supabase's keys).
//!
//! A column only named like a password (`SELECT password FROM users`, `password varchar(60)`,
//! `{password: 0}`, `CONFIG GET requirepass`, `token = $1`) isn't a password: what follows is a
//! keyword, a type, a placeholder or nothing. A quoted name, or one where SQL wants a name, with
//! `(` after it isn't a call (`` CREATE TABLE `tokens` (`id` int) ``, `ON "VerificationToken"("token")`). Nor is a word of prose (`password authentication
//! failed`, `the token expires`): a word standing alone counts only when it looks like a value.
//! A placeholder for a value given elsewhere isn't one either (`password=?`, `password=%s`,
//! `%(password)s`, `{{ db_password }}`, `${DB_PASS}`, `$USER:$PASS@db`) — written out in full
//! only: a value starting with another sign is one (`$ecr3t…`, `@dm1n…`, `-x`, `?x`, `{x`; see
//! [`placeholder_whole`]) —, nor `NULL`, `''`, a
//! call without a string (`MD5(?)`); after 密码是 / 为 / 改成…, how one is kept (`bcrypt`,
//! `NULL`, `varchar(255)`) or a length (a number then a unit or a range: `8 位以上`, `6~20 位`).
//!
//! Whether anything was found is all that is asked ([`super::secret`]): a text that may hold a
//! password isn't kept or sent at all. The extents ([`Found::hits`]) say where each value was
//! seen; nothing is hidden by them any more.
//!
//! Linear in the text: every byte is looked at a bounded number of times, whatever the input
//! (an unclosed string runs to the end once). Bytes are read, never sliced inside a character.
//!
//! Once 1.17.0 is released, a change to these rules raises `SCRUB_RULES` in `store::history` and
//! `agent::log` by 1, or what 1.17.0 kept as typed isn't read again (see [`super::secret`]).

/// A value to hide: `start..end` of the text; `open` when its end isn't known (to the end).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    pub start: usize,
    pub end: usize,
    pub open: bool,
}

#[derive(Debug, Default)]
pub struct Found {
    pub hits: Vec<Hit>,
    /// A password whose value is somewhere these rules can't point at.
    pub unsure: bool,
}

impl Found {
    pub fn any(&self) -> bool {
        !self.hits.is_empty() || self.unsure
    }
}

/// Everything the loose rules find.
pub fn find(text: &str) -> Found {
    Scan::new(text, false, false).run()
}

/// Whether the loose rules find anything (stops at the first).
pub fn looks_like_secret(text: &str) -> bool {
    Scan::new(text, true, false).run().any()
}

/// Whether a placeholder (`?`, `$1`, `:name`) stands where these rules see a password:
/// `IDENTIFIED BY ?`, `password = :pw`. Its value then must not be kept.
pub fn placeholder_takes_secret(text: &str) -> bool {
    Scan::new(text, true, true).run().any()
}

/// Whether `rest`, what follows a password word's `=` (`word`: `password`, `pwd`), starts with a
/// value by these rules: not a placeholder (`?`, `$1`, `:name`, `@name`, `%s`, `%(name)s`,
/// `{name}`, `{{ x }}`, `${X}`, `$NAME`), `NULL`, `''`, a call without a string (`MD5(?)`,
/// `crypt($1, …)`), the word itself (`password=password`). For the rules finding `password=…`
/// inside strings and Redis' arguments.
pub fn value_follows(word: &str, rest: &str) -> bool {
    let mut end = rest.len().min(1024);
    while !rest.is_char_boundary(end) {
        end -= 1;
    }
    let mut scan = Scan::new(&rest[..end], true, false);
    matches!(scan.value(0, &word.to_ascii_lowercase(), false), Val::Hit(_) | Val::Hits(_) | Val::Unsure)
}

/// A placeholder's value must not be kept by its name alone: `:password`, `$db_pw`, `:token`,
/// `:api_key` (the same words as the placeholder panel's `secretName`).
pub fn secret_name(name: &str) -> bool {
    let n = name.trim_start_matches([':', '$', '?', '@']).to_ascii_lowercase();
    ["pass", "pw", "secret", "token", "credential"].iter().any(|w| n.contains(w))
        || n.replace(['_', '-', '.', ' '], "").contains("apikey")
        || ["\u{5bc6}\u{7801}", "\u{53e3}\u{4ee4}", "\u{79d8}\u{5bc6}", "\u{5bc6}\u{94a5}"].iter().any(|w| name.contains(w))
}

/// Whether a password word is anywhere in the text (`password`, `pwd`, `IDENTIFIED`, `AUTH`,
/// `token`, 密码…), whatever follows it. An entry an earlier version kept with `***` by such a
/// word had something hidden there, maybe at the wrong place: it isn't trusted.
pub fn has_password_word(text: &str) -> bool {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if is_run(b[i]) {
            let mut j = i;
            while j < b.len() && is_run(b[j]) {
                j += 1;
            }
            let core = &b[i..j];
            let core = &core[core.iter().take_while(|&&c| c == b'-').count()..];
            if keyword(core).is_some() {
                return true;
            }
            i = j;
        } else if b[i] >= 0xE0 && starts_any(b, i, &CJK_WORDS).is_some() {
            return true;
        } else {
            i += 1;
        }
    }
    false
}

/// Whether a word standing alone (no `=` / `:` before it) looks like a password's value rather
/// than a word of prose or a name: letters and digits together (`hunter2`), a capital after a
/// small letter (`Hq7zXv`, `qWerty`; not `Authentication`, `NOAUTH`), a sign among letters or
/// digits (`p@ss!`), or six digits and more. Four bytes at least.
pub fn value_like(v: &[u8]) -> bool {
    let v = trim_end_punct(v);
    if v.len() < 4 || v.len() > 256 {
        return false;
    }
    let letters = v.iter().any(u8::is_ascii_alphabetic);
    let digits = v.iter().any(u8::is_ascii_digit);
    let camel = v.windows(2).any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase());
    let signs = v.iter().any(|c| b"!@#$%^&*+=?~|".contains(c));
    let all_digits = v.iter().all(u8::is_ascii_digit);
    (letters && digits) || camel || (signs && (letters || digits)) || (all_digits && v.len() >= 6)
}

/// Stricter, for a word anywhere on a comment's line with a password word: [`value_like`] by
/// letters and digits or signs (not by capitals alone: `PostgreSQL`), six bytes at least; not
/// a number with dots or dashes (an address, a version, a date), nor a well-known name with
/// digits (`sha256`, `utf8mb4`, `base64`).
fn password_like(v: &[u8]) -> bool {
    let v = trim_end_punct(v);
    if v.len() < 6 || v.len() > 256 || v.windows(3).any(|w| w == b"://") {
        return false;
    }
    if v.iter().all(|c| c.is_ascii_digit() || b".:-/".contains(c)) && !v.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let low = lower(v);
    const KNOWN: &[&str] = &[
        "aes128", "aes256", "argon2", "argon2i", "argon2id", "base32", "base64", "chacha20", "crc32", "ed25519", "http2", "int64", "ipv4", "ipv6",
        "oauth2", "pbkdf2", "sha224", "sha256", "sha384", "sha512", "sha3-256", "sha3-512", "tlsv1.2", "tlsv1.3", "utf16", "utf8mb3", "utf8mb4",
        "x25519",
    ];
    if KNOWN.contains(&low.as_str()) {
        return false;
    }
    let letters = v.iter().any(u8::is_ascii_alphabetic);
    let digits = v.iter().any(u8::is_ascii_digit);
    let signs = v.iter().any(|c| b"!@#$%^&*+=?~|".contains(c));
    (letters && digits) || (signs && (letters || digits)) || v.iter().all(u8::is_ascii_digit)
}

/// `ACL` then a word one letter off `SETUSER` (`SETUSR`, `STEUSER`), not `GETUSER`, on `line`.
fn setuser_typo(line: &[u8]) -> bool {
    if !line.windows(3).any(|w| w.eq_ignore_ascii_case(b"acl")) {
        return false;
    }
    let mut words = line.split(|c| !c.is_ascii_alphabetic()).filter(|w| !w.is_empty());
    let mut prev = words.next();
    for w in words {
        if prev.is_some_and(|p| p.eq_ignore_ascii_case(b"acl")) && (6..=8).contains(&w.len()) {
            let w = lower(w);
            if w != "getuser" && near(&w, "setuser") {
                return true;
            }
        }
        prev = Some(w);
    }
    false
}

/// What follows `@` in `user:password@…` without a scheme: a host — a name (`db`, `mysql`,
/// `localhost`, `db.example.com`), an address (`10.0.0.5`, `[::1]`) — maybe a port (`:3306`),
/// then the end of it (`/shop`, `?…`, `)`, punctuation); or Go's `tcp(…)` / `unix(…)`. Not a
/// name followed by more of a name or `:` and letters (an image's `@sha256:…`).
fn host_like(h: &[u8]) -> bool {
    let h = trim_end_punct(h);
    let low = |n: usize| h.get(..n).map(lower).unwrap_or_default();
    if low(4) == "tcp(" || low(5) == "unix(" {
        return true;
    }
    let mut k = 0;
    if h.first() == Some(&b'[') {
        let Some(close) = h.iter().position(|&c| c == b']') else {
            return false;
        };
        if close < 3 || !h[1..close].iter().all(|c| c.is_ascii_hexdigit() || matches!(c, b':' | b'.')) {
            return false;
        }
        k = close + 1;
    } else {
        if !h.first().is_some_and(u8::is_ascii_alphanumeric) {
            return false;
        }
        while k < h.len() && (h[k].is_ascii_alphanumeric() || matches!(h[k], b'-' | b'_' | b'.')) {
            k += 1;
        }
    }
    if h.get(k) == Some(&b':') {
        let Some(e) = port_end(h, k + 1) else {
            return false;
        };
        k = e;
    }
    h.get(k).is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b':' | b'@' | b'(')))
}

/// A format's placeholder at `k`: `%s`, `%d`, `%-10s`, `%ld`, `%(name)s`, Windows' `%NAME%`;
/// where it ends. Not `%` before a longer word (`%Hq7zXv`).
fn format_spec(b: &[u8], k: usize) -> Option<usize> {
    if b.get(k) != Some(&b'%') {
        return None;
    }
    let mut p = k + 1;
    if b.get(p) == Some(&b'(') {
        let s = p + 1;
        let e = s + b[s..].iter().take(64).take_while(|&&c| is_ident(c)).count();
        if e == s || b.get(e) != Some(&b')') {
            return None;
        }
        p = e + 1;
    } else if b.get(p).is_some_and(|&c| c.is_ascii_alphabetic() || c == b'_') {
        let e = p + b[p..].iter().take(64).take_while(|&&c| is_ident(c)).count();
        if e - p >= 2 && b.get(e) == Some(&b'%') {
            return Some(e + 1);
        }
    }
    p += b[p..].iter().take(8).take_while(|&&c| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'#')).count();
    let n = b[p..].iter().take(2).take_while(|c| c.is_ascii_alphabetic()).count();
    if n == 0 || b.get(p + n).is_some_and(|&c| is_ident(c)) {
        return None;
    }
    Some(p + n)
}

/// A template's or a format's placeholder at `k`, for a value given elsewhere: `${DB_PASS}`,
/// `{{ db_password }}`, `$PASS` (capitals, not after a letter), `%s`, `%(name)s`; where it ends.
fn template_at(b: &[u8], k: usize) -> Option<usize> {
    let close = |from: usize, end: &[u8], max: usize| {
        let lim = (from + max).min(b.len());
        b[from..lim].windows(end.len()).position(|w| w == end).filter(|&p| !b[from..from + p].contains(&b'\n')).map(|p| from + p + end.len())
    };
    match *b.get(k)? {
        b'%' => format_spec(b, k),
        b'$' if b.get(k + 1) == Some(&b'{') => close(k + 2, b"}", 64),
        b'{' if b.get(k + 1) == Some(&b'{') => close(k + 2, b"}}", 64),
        b'$' if (k == 0 || !is_ident(b[k - 1])) && b.get(k + 1).is_some_and(|&c| c.is_ascii_uppercase() || c == b'_') => {
            let e = k + 1 + b[k + 1..].iter().take_while(|&&c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_').count();
            if b.get(e).is_some_and(|&c| is_ident(c)) {
                None
            } else {
                Some(e)
            }
        }
        _ => None,
    }
}

/// A placeholder for a value given elsewhere at `k`, written out in full, where the value ends:
/// `?`, `?1`; `$1`, `$1::text`; `$NAME`, `$name`, `${X}`, `${{ x }}`, `$(cmd)`; `:name`, `@name`,
/// `@@name`; `%s`, `%(name)s`, `%NAME%`; `{name}`, `{0}`, `{{ x }}`, `{{.X}}`; a `${`, `${{`, `$(`
/// not closed (a template cut where a text was split). Where it ends;
/// `None` for anything else, a value (`$ecr3t`, `@dm1n`, `?x`, `{x`, `-x`).
///
/// A name after `$`, `@` or `:` is a value when it is four characters or more, letters and digits
/// together, without `_` (`$ecr3t`, `@dm1n`, `:Hq7zXv`), and — after `$` only — not in capitals
/// (`$DB_PASS2`, an environment's variable). Not `@p1`, `:p1`, `@__password_0`, `$db_pass2`.
fn placeholder_whole(b: &[u8], k: usize) -> Option<usize> {
    let close = |from: usize, end: &[u8], max: usize| {
        let lim = (from + max).min(b.len());
        b[from..lim].windows(end.len()).position(|w| w == end).filter(|&p| !b[from..from + p].contains(&b'\n')).map(|p| from + p + end.len())
    };
    let digits = |p: usize| b[p.min(b.len())..].iter().take_while(|c| c.is_ascii_digit()).count();
    // A name after a sign: a placeholder, or (`None`) a value by its looks.
    let name = |p: usize, capitals: bool| {
        if !b.get(p).is_some_and(|&c| c.is_ascii_alphabetic() || c == b'_') {
            return None;
        }
        let e = p + b[p..].iter().take(256).take_while(|&&c| is_ident(c)).count();
        let n = &b[p..e];
        let value = n.len() >= 4
            && n.iter().any(u8::is_ascii_alphabetic)
            && n.iter().any(u8::is_ascii_digit)
            && !n.contains(&b'_')
            && !(capitals && n[0].is_ascii_uppercase() && n.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()));
        (!value).then_some(e)
    };
    let e = match *b.get(k)? {
        b'?' => k + 1 + digits(k + 1),
        // (`${`, `${{`, `$(` not closed: a template cut where the text was split, Redis'
        // arguments at spaces: `password=${{ secrets.X }}`, `password=$(cat /run/pw)`.)
        b'$' => match b.get(k + 1) {
            Some(c) if c.is_ascii_digit() => k + 1 + digits(k + 1),
            Some(b'{') if b.get(k + 2) == Some(&b'{') => close(k + 3, b"}}", 64).unwrap_or(b.len()),
            Some(b'{') => match close(k + 2, b"}", 64) {
                // `${DB_PASS}`; not `${DB_PASS:-x}` (a value written in it).
                Some(e) if !b[k + 2..e - 1].iter().all(|&c| is_ident(c) || matches!(c, b'.' | b' ')) => return None,
                Some(e) => e,
                None => b.len(),
            },
            Some(b'(') => close(k + 2, b")", 256).unwrap_or(b.len()),
            _ => name(k + 1, true)?,
        },
        b'@' if b.get(k + 1) == Some(&b'@') => name(k + 2, false)?,
        b'@' | b':' => name(k + 1, false)?,
        b'%' => format_spec(b, k)?,
        b'{' if b.get(k + 1) == Some(&b'{') => close(k + 2, b"}}", 64)?,
        // `{name}`, `{0}`; not ODBC's `{Hq7zXv}` (a word like a password: [`value_like`]).
        b'{' => {
            let n = b[k + 1..].iter().take(64).take_while(|&&c| is_ident(c)).count();
            if n == 0 || b.get(k + 1 + n) != Some(&b'}') || value_like(&b[k + 1..k + 1 + n]) {
                return None;
            }
            k + 2 + n
        }
        _ => return None,
    };
    // A cast after it (`$1::text`, `?::int[]`), then the value's end (a space, a delimiter, a
    // sentence's punctuation, full width too).
    let mut z = e;
    if b[z.min(b.len())..].starts_with(b"::") && b.get(z + 2).is_some_and(|&c| c.is_ascii_alphabetic()) {
        z += 2 + b[z + 2..].iter().take(64).take_while(|&&c| is_ident(c)).count();
        if b[z..].starts_with(b"[]") {
            z += 2;
        }
    }
    let ended = |p: usize| b.get(p).is_none_or(|&c| c >= 0x80 || is_end(c));
    let fin = ended(z) || (b.get(z).is_some_and(|c| b".:!?".contains(c)) && ended(z + 1));
    fin.then_some(z)
}

/// Whether `v` holds a template's or a format's placeholder ([`template_at`]):
/// `$PASS`, `${DB_PASS}`, `%s`.
fn templated(v: &[u8]) -> bool {
    (0..v.len()).any(|k| template_at(v, k).is_some())
}

/// A port after a host's `:` at `p`: digits (`3306`; Oracle's `1521:ORCL` with the service's
/// name), or a name for one given elsewhere (`PORT`, `${PORT}`, `$PORT`); where it ends.
fn port_end(h: &[u8], p: usize) -> Option<usize> {
    let digits = h[p..].iter().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        let mut k = p + digits;
        if h.get(k) == Some(&b':') && h.get(k + 1).is_some_and(u8::is_ascii_alphabetic) {
            k += 1 + h[k + 1..].iter().take_while(|&&c| is_ident(c)).count();
        }
        return Some(k);
    }
    if matches!(h.get(p), Some(b'$')) {
        return template_at(h, p);
    }
    let n = h[p..].iter().take_while(|&&c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_').count();
    (n > 0 && h[p].is_ascii_uppercase()).then_some(p + n)
}

/// After 密码 (是 / 为 / a verb): a word saying how a password is kept or what type it has,
/// not one: `NULL`, `md5`, `sha256`, `bcrypt`, `argon2`, `hash`; `varchar(255)`, `text`
/// (`密码改为 bcrypt 哈希存储`, `密码设为 NULL 的用户`, `密码改成 varchar(255)`).
fn cjk_not_value(w: &[u8]) -> bool {
    const WORDS: &[&str] = &[
        "argon2", "argon2d", "argon2i", "argon2id", "bcrypt", "crypt", "hash", "hashed", "md5", "null", "pbkdf2", "plaintext", "scrypt", "sha1", "sha2", "sha224",
        "sha256", "sha384", "sha512", "sm3",
    ];
    const TYPES: &[&str] = &["binary", "blob", "bytea", "char", "nchar", "nvarchar", "text", "varbinary", "varchar"];
    if w.len() > 64 {
        return false;
    }
    let low = lower(trim_end_punct(w));
    if WORDS.contains(&low.as_str()) {
        return true;
    }
    let name = low.split('(').next().unwrap_or("");
    TYPES.contains(&name) && (name.len() == low.len() || low[name.len()..].starts_with('('))
}

/// Without the sentence's punctuation after it (`Hq7zXv.`, `hunter2:`).
fn trim_end_punct(v: &[u8]) -> &[u8] {
    let mut e = v.len();
    while e > 0 && matches!(v[e - 1], b'.' | b',' | b':' | b';' | b'!' | b'?' | b')') {
        e -= 1;
    }
    &v[..e]
}

// -----------------------------------------------------------------------------------------

/// What a password word is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kw {
    /// `password`, `token`… `strong`: a password for sure (`password:x` without a space counts).
    Plain { strong: bool },
    /// `AUTH [user] password` (Redis): up to two words after it are hidden, `default` too.
    Auth,
    Identified,
}

/// Ends of words that make a word a password word (`_` and `-` taken out, lowercase).
const SUFFIXES: [(&str, bool); 15] = [
    ("password", true),
    ("passwd", true),
    ("passphrase", true),
    ("passcode", true),
    ("pwd", true),
    ("secret", true),
    ("secretkey", true),
    ("privatekey", true),
    ("accesskey", false),
    ("apikey", false),
    ("token", false),
    ("credential", false),
    ("credentials", false),
    ("creds", false),
    ("requirepass", true),
];

/// Words after a password word that say it's only a name: SQL keywords and types, MySQL's
/// password options (`PASSWORD EXPIRE`), JavaScript, and prose (`the password is`…). Sorted.
const STOP: &[&str] = &[
    "a", "account", "add", "after", "all", "alter", "an", "and", "any", "are", "array", "as", "asc", "async",
    "attempts", "await", "between", "bigint", "bigserial", "binary", "bit", "blob", "bool", "boolean", "by",
    "bytea", "can", "case", "change", "changed", "changes", "char", "character", "charset", "check", "cidr",
    "citext", "clob", "collate", "column", "comment", "const", "constraint", "create", "cross", "current", "date",
    "datetime", "day", "days", "decimal", "default", "delete", "desc", "distinct", "double", "drop", "else", "end",
    "enum", "exists", "expire", "expired", "failed", "false", "field", "fields", "first", "float", "foreign",
    "from", "full", "function", "generated", "group", "has", "hash", "hashed", "hashes", "have", "having", "here",
    "history", "if", "ilike", "in", "index", "inet", "inner", "insert", "instanceof", "int", "integer", "interval",
    "into", "it", "join", "json", "jsonb", "key", "last", "left", "length", "let", "like", "limit", "lock",
    "login", "longblob", "longtext", "manager", "may", "mediumblob", "mediumint", "mediumtext", "money", "must",
    "name", "nchar", "never", "new", "not", "null", "nulls", "number", "numeric", "nvarchar", "object", "of",
    "offset", "oid", "on", "optional", "or", "order", "outer", "please", "policy", "primary", "real",
    "references", "regclass", "rename", "require", "required", "reset", "return", "returning", "reuse", "right",
    "select", "serial", "set", "should", "smallint", "smallserial", "some", "strength", "string", "table", "text",
    "that", "the", "then", "there", "these", "this", "those", "time", "timestamp", "timestamptz", "tinyblob",
    "tinyint", "tinytext", "to", "true", "type", "typeof", "union", "unique", "unlock", "unsigned", "update",
    "using", "uuid", "values", "var", "varbinary", "varchar", "varchar2", "was", "were", "when", "where", "will",
    "with", "xml",
];

/// Values after `=` / `:` that aren't passwords.
const NOT_VALUES: &[&str] = &["0", "1", "default", "false", "nil", "none", "null", "true", "undefined"];

/// Redis words that follow `AUTH u p` (`MIGRATE … AUTH2 u p KEYS …`, `HELLO … SETNAME`).
const AFTER_AUTH: &[&str] = &["copy", "keys", "replace", "setname"];

/// 密码 密碼 口令 密钥 秘钥 (UTF-8).
const CJK_WORDS: [&str; 5] = ["\u{5bc6}\u{7801}", "\u{5bc6}\u{78bc}", "\u{53e3}\u{4ee4}", "\u{5bc6}\u{94a5}", "\u{79d8}\u{94a5}"];
/// Words between 密码 and 是 / 为 or a verb (`密码都是…`, `密码统一用…`): 一律 统一 統一 全部 全都 仍然 依然 照样 照樣 已经 已經 暂时 暫時 目前 现在 現在 默认 默認 預設 初始 一般 统统 統統 都 均 还 還 也 就 全 仍 已 先.
const CJK_ADV: [&str; 33] = ["\u{4e00}\u{5f8b}", "\u{7edf}\u{4e00}", "\u{7d71}\u{4e00}", "\u{5168}\u{90e8}", "\u{5168}\u{90fd}", "\u{4ecd}\u{7136}", "\u{4f9d}\u{7136}", "\u{7167}\u{6837}", "\u{7167}\u{6a23}", "\u{5df2}\u{7ecf}", "\u{5df2}\u{7d93}", "\u{6682}\u{65f6}", "\u{66ab}\u{6642}", "\u{76ee}\u{524d}", "\u{73b0}\u{5728}", "\u{73fe}\u{5728}", "\u{9ed8}\u{8ba4}", "\u{9ed8}\u{8a8d}", "\u{9810}\u{8a2d}", "\u{521d}\u{59cb}", "\u{4e00}\u{822c}", "\u{7edf}\u{7edf}", "\u{7d71}\u{7d71}", "\u{90fd}", "\u{5747}", "\u{8fd8}", "\u{9084}", "\u{4e5f}", "\u{5c31}", "\u{5168}", "\u{4ecd}", "\u{5df2}", "\u{5148}"];
/// 是 / 为 and verbs saying what it is set to (`密码改成了…`, `密码设为…`): 设置为 設置為 设置成 設置成 重置为 重置為 重置成 修改为 修改為 修改成 更新为 更新為 改成 改为 改為 设为 設為 设成 設成 换成 換成 换为 換為 变成 變成 变为 變為 是 为 為.
const CJK_IS: [&str; 30] = ["\u{8bbe}\u{7f6e}\u{4e3a}", "\u{8a2d}\u{7f6e}\u{70ba}", "\u{8bbe}\u{7f6e}\u{6210}", "\u{8a2d}\u{7f6e}\u{6210}", "\u{91cd}\u{7f6e}\u{4e3a}", "\u{91cd}\u{7f6e}\u{70ba}", "\u{91cd}\u{7f6e}\u{6210}", "\u{4fee}\u{6539}\u{4e3a}", "\u{4fee}\u{6539}\u{70ba}", "\u{4fee}\u{6539}\u{6210}", "\u{66f4}\u{65b0}\u{4e3a}", "\u{66f4}\u{65b0}\u{70ba}", "\u{6539}\u{6210}", "\u{6539}\u{4e3a}", "\u{6539}\u{70ba}", "\u{8bbe}\u{4e3a}", "\u{8a2d}\u{70ba}", "\u{8bbe}\u{6210}", "\u{8a2d}\u{6210}", "\u{6362}\u{6210}", "\u{63db}\u{6210}", "\u{6362}\u{4e3a}", "\u{63db}\u{70ba}", "\u{53d8}\u{6210}", "\u{8b8a}\u{6210}", "\u{53d8}\u{4e3a}", "\u{8b8a}\u{70ba}", "\u{662f}", "\u{4e3a}", "\u{70ba}"];
/// 用 (`密码统一用…`, after a word of [`CJK_ADV`]) and 了 (after a verb).
const CJK_USE: &str = "\u{7528}";
const CJK_LE: &str = "\u{4e86}";
/// After a number, what says it is how many and not a password (`8 位以上`, `16 个字符`, `90 天`):
/// 位 个 個 字符 字 次 天 小时 小時 分钟 分鐘 以上 以下 以内 以內.
const CJK_UNITS: [&str; 15] = ["\u{4f4d}", "\u{4e2a}", "\u{500b}", "\u{5b57}\u{7b26}", "\u{5b57}", "\u{6b21}", "\u{5929}", "\u{5c0f}\u{65f6}", "\u{5c0f}\u{6642}", "\u{5206}\u{949f}", "\u{5206}\u{9418}", "\u{4ee5}\u{4e0a}", "\u{4ee5}\u{4e0b}", "\u{4ee5}\u{5185}", "\u{4ee5}\u{5167}"];
/// Between the numbers of a range (`6 到 20 位`): 到 至.
const CJK_TO: [&str; 2] = ["\u{5230}", "\u{81f3}"];
/// `后六位` / `的前 6 位` after a value (`密码默认为 user_id 后六位`): 的; 后 後 前; 一 … 十 两 兩; 位.
const CJK_DE: &str = "\u{7684}";
const CJK_SIDE: [&str; 3] = ["\u{540e}", "\u{5f8c}", "\u{524d}"];
const CJK_NUM: [&str; 12] = ["\u{4e00}", "\u{4e8c}", "\u{4e09}", "\u{56db}", "\u{4e94}", "\u{516d}", "\u{4e03}", "\u{516b}", "\u{4e5d}", "\u{5341}", "\u{4e24}", "\u{5169}"];
const CJK_WEI: &str = "\u{4f4d}";
/// ： ＝ (full width).
const CJK_SEP: [&str; 2] = ["\u{ff1a}", "\u{ff1d}"];
/// Quotes of Chinese text, typed by mistake: ‘ ’ “ ” ＇ ＂ 「 」.
const WRONG_QUOTES: [&str; 8] = ["\u{2018}", "\u{2019}", "\u{201c}", "\u{201d}", "\u{ff07}", "\u{ff02}", "\u{300c}", "\u{300d}"];
/// Full-width punctuation that ends a value: ， 。 ； ） （ 、.
const CJK_PUNCT: [&str; 6] = ["\u{ff0c}", "\u{3002}", "\u{ff1b}", "\u{ff09}", "\u{ff08}", "\u{3001}"];

/// What a value turned out to be.
enum Val {
    No,
    Hit(Hit),
    /// Several (`auth("u", "p")`, `AUTH u p`).
    Hits(Vec<Hit>),
    Unsure,
}

struct Scan<'a> {
    b: &'a [u8],
    first: bool,
    /// Placeholders count as values ([`placeholder_takes_secret`]).
    placeholders: bool,
    found: Found,
    /// The line last looked at for command-line tools: (start, end, mysql/mongo, redis-cli).
    line: Option<(usize, usize, bool, bool)>,
    /// How far [`Scan::paren`] has read the strings of a call: a call inside it has none of
    /// its own left (they were read with the outer one), and reading it again would make the
    /// time grow with the square of nested calls.
    paren_done: usize,
}

fn is_run(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn is_quote(c: u8) -> bool {
    matches!(c, b'\'' | b'"' | b'`')
}

/// Where a bare value ends.
fn is_end(c: u8) -> bool {
    c.is_ascii_whitespace() || matches!(c, b';' | b',' | b')' | b'}' | b']' | b'&' | b'\'' | b'"' | b'`' | b'<' | b'>')
}

fn starts_any(b: &[u8], i: usize, words: &[&str]) -> Option<usize> {
    let rest = b.get(i..)?;
    words.iter().find(|w| rest.starts_with(w.as_bytes())).map(|w| w.len())
}

fn lower(b: &[u8]) -> String {
    // Only ASCII words get here.
    b.iter().map(|c| c.to_ascii_lowercase() as char).collect()
}

fn in_sorted(list: &[&str], w: &str) -> bool {
    list.binary_search(&w).is_ok()
}

/// A word of a comment that surely names a password: `password`, `pwd`, `pw`, `pass`,
/// `secret`, `creds`, `credentials`, 密码… (with `:` / `=` after it, or not).
fn strong_word(tok: &[u8]) -> bool {
    if tok.iter().any(|&c| c >= 0xE0) && (0..tok.len()).any(|i| starts_any(tok, i, &CJK_WORDS).is_some()) {
        return true;
    }
    let mut t = tok;
    while let Some(r) = t.strip_suffix(b":").or_else(|| t.strip_suffix(b"=")) {
        t = r;
    }
    let t = &t[t.iter().take_while(|&&c| c == b'-').count()..];
    if t.is_empty() || !t.iter().all(|&c| is_run(c)) {
        return false;
    }
    match keyword(t) {
        Some((Kw::Plain { strong: true }, _)) => true,
        Some((Kw::Plain { strong: false }, n)) => n.starts_with("cred"),
        _ => false,
    }
}

/// Where the comment on the line `b[s..e]` is: its text's start (after the marker), its end,
/// and whether a block comment goes on after the line. `in_block`: the line starts inside one;
/// `last_close`: the last `*/` of the text (a `/*` with none after it isn't taken as running on).
fn comment_span(b: &[u8], s: usize, e: usize, in_block: bool, last_close: Option<usize>) -> (Option<usize>, usize, bool) {
    let close_in = |from: usize| b[from.min(e)..e].windows(2).position(|w| w == b"*/").map(|p| from + p);
    if in_block {
        let mut k = s;
        while k < e && (b[k].is_ascii_whitespace() || b[k] == b'*') && close_in(k) != Some(k) {
            k += 1;
        }
        return match close_in(s) {
            Some(c) => (Some(k.min(c)), c, false),
            None => (Some(k), e, true),
        };
    }
    let mut k = s;
    while k < e {
        let c = b[k];
        let lead = k == s || b[k - 1].is_ascii_whitespace() || b[k - 1] == b';';
        if c == b'-' && b.get(k + 1) == Some(&b'-') && lead {
            return (Some(k + 2), e, false);
        }
        if c == b'#' && lead {
            return (Some(k + 1), e, false);
        }
        if c == b'/' && b.get(k + 1) == Some(&b'/') && lead {
            return (Some(k + 2), e, false);
        }
        if c == b'/' && b.get(k + 1) == Some(&b'*') {
            return match close_in(k + 2) {
                Some(z) => (Some(k + 2), z, false),
                None => (Some(k + 2), e, last_close.is_some_and(|l| l > k)),
            };
        }
        k += 1;
    }
    (None, e, false)
}

/// `a` is `b` with one letter changed, left out or added, or two next to each other swapped.
fn near(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a == b {
        return true;
    }
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let p = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    match a.len().cmp(&b.len()) {
        std::cmp::Ordering::Equal => a[p + 1..] == b[p + 1..] || (p + 1 < a.len() && a[p] == b[p + 1] && a[p + 1] == b[p] && a[p + 2..] == b[p + 2..]),
        std::cmp::Ordering::Greater => a[p + 1..] == b[p..],
        std::cmp::Ordering::Less => a[p..] == b[p + 1..],
    }
}

/// Words whose value may be any word, even prose (`password: correct horse battery staple`).
fn any_word(norm: &str) -> bool {
    matches!(norm, "password" | "passwd" | "passphrase" | "passcode" | "pwd" | "pass" | "pw" | "requirepass")
}

/// Words often given an ordinary value (`auth = 'sso'`, `token = 'none'`, `creds = 'vault'`).
fn weak(norm: &str) -> bool {
    matches!(norm, "token" | "apikey" | "accesskey" | "credential" | "credentials" | "creds") || norm.ends_with("auth") || norm.ends_with("auth2")
}

/// Parts after a password word that only say which one (`SECRET_KEY_BASE`, `DB_PASSWORD_PROD`,
/// `API_TOKEN_V2`, `password_new`): the name still holds a password. Not `_FILE`, `_HASH`,
/// `_LENGTH`, `_TTL`… (a name about a password, not one).
fn qualifier(part: &str) -> bool {
    const WORDS: &[&str] = &[
        "b64", "backup", "base", "base64", "current", "dev", "development", "fallback", "hex", "live", "local", "new", "next", "old", "plain", "plaintext",
        "prev", "previous", "primary", "prod", "production", "raw", "secondary", "stage", "staging", "str", "string", "test", "testing", "val", "value",
    ];
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    in_sorted(WORDS, part) || digits(part) || part.strip_prefix('v').is_some_and(digits)
}

/// The password word `core` is (a run of letters, digits, `_` and `-`), if any: one of
/// [`keyword_itself`], or one followed by up to two [`qualifier`] parts.
fn keyword(core: &[u8]) -> Option<(Kw, String)> {
    if let Some(k) = keyword_itself(core) {
        return Some(k);
    }
    let mut end = core.len();
    for _ in 0..2 {
        let sep = core[..end].iter().rposition(|&c| matches!(c, b'_' | b'-'))?;
        if !qualifier(&lower(&core[sep + 1..end])) {
            return None;
        }
        end = sep;
        if let Some(k @ (Kw::Plain { .. }, _)) = keyword_itself(&core[..end]) {
            return Some(k);
        }
    }
    None
}

/// A password word, mistyped too (one letter wrong, missing, extra, or two swapped), but only
/// these: `identified`, `auth`, `requirepass`, `masterauth`, `primaryauth`, `password` (alone or
/// as the last part of a longer name: `SOURCE_PASWORD`), and `SETUSER` ([`Scan::acl`]):
/// `IDENTIFED BY`, `AUHT`, `requirepas`, `masterauht`, `pasword=`. The server then says "syntax
/// error", and the statement still holds the password.
fn keyword_itself(core: &[u8]) -> Option<(Kw, String)> {
    if core.len() > 64 || !core.iter().any(u8::is_ascii_alphabetic) {
        return None;
    }
    let norm: String = core.iter().filter(|c| !matches!(c, b'_' | b'-')).map(|c| c.to_ascii_lowercase() as char).collect();
    if norm == "identified" || (norm.len() >= 9 && norm.len() <= 11 && near(&norm, "identified")) {
        return Some((Kw::Identified, "identified".to_owned()));
    }
    let auth_typo = matches!(norm.len(), 4 | 5) && norm.starts_with('a') && norm != "auto" && near(&norm, "auth");
    let long_typo = ["requirepass", "masterauth", "primaryauth"].iter().any(|w| norm.len() >= 9 && norm.len() <= 12 && near(&norm, w));
    if norm.ends_with("auth") || norm.ends_with("auth2") || auth_typo || norm == "uath" || long_typo {
        return Some((Kw::Auth, norm));
    }
    let parts: Vec<&[u8]> = core.split(|c| matches!(c, b'_' | b'-')).filter(|p| !p.is_empty()).collect();
    let last = lower(parts.last()?);
    let password_typo = |w: &str| w.len() >= 7 && w.len() <= 9 && w.starts_with("pa") && w != "password" && near(w, "password");
    if password_typo(&norm) || password_typo(&last) {
        return Some((Kw::Plain { strong: true }, "password".to_owned()));
    }
    // `secrets`, `api_tokens`, `passwords` too.
    let one = norm.strip_suffix('s').unwrap_or(&norm);
    for (s, strong) in SUFFIXES {
        if norm.ends_with(s) || one.ends_with(s) {
            return Some((Kw::Plain { strong }, s.to_owned()));
        }
    }
    // `pass` / `pw` as a whole part: `db_pass`, `auth-pass`, `--pass`, `pw`.
    if last == "pass" || last == "pw" {
        return Some((Kw::Plain { strong: true }, last));
    }
    // Ending in `pass` (`PGPASS`, `dbpass`), not an English word (`bypass`, `compass`).
    const NOT_PASS: &[&str] = &["bypass", "compass", "encompass", "impass", "overpass", "surpass", "trespass", "underpass"];
    if norm.len() > 4 && norm.ends_with("pass") && !NOT_PASS.iter().any(|w| norm.ends_with(w)) {
        return Some((Kw::Plain { strong: false }, "pass".to_owned()));
    }
    None
}

impl<'a> Scan<'a> {
    fn new(text: &'a str, first: bool, placeholders: bool) -> Self {
        Scan { b: text.as_bytes(), first, placeholders, found: Found::default(), line: None, paren_done: 0 }
    }

    fn done(&self) -> bool {
        self.first && self.found.any()
    }

    fn run(mut self) -> Found {
        self.jwts();
        self.urls();
        self.acl();
        self.comments();
        let b = self.b;
        let mut i = 0;
        while i < b.len() && !self.done() {
            let c = b[i];
            if is_run(c) && (i == 0 || !is_run(b[i - 1])) {
                let mut j = i;
                while j < b.len() && is_run(b[j]) {
                    j += 1;
                }
                i = self.word(i, j).max(j);
            } else if c >= 0xE0 {
                match starts_any(b, i, &CJK_WORDS) {
                    Some(n) => i = self.after_cjk(i + n).max(i + n),
                    None => i += 1,
                }
            } else {
                i += 1;
            }
        }
        let mut f = self.found;
        f.hits.sort_by_key(|h| (h.start, h.end));
        f
    }

    fn take(&mut self, v: Val) -> Option<usize> {
        match v {
            Val::No => None,
            Val::Unsure => {
                self.found.unsure = true;
                None
            }
            Val::Hit(h) => {
                let end = h.end;
                self.found.hits.push(h);
                Some(end)
            }
            Val::Hits(hs) => {
                let end = hs.iter().map(|h| h.end).max();
                self.found.hits.extend(hs);
                end
            }
        }
    }

    fn ws(&self, mut k: usize) -> usize {
        while k < self.b.len() && self.b[k].is_ascii_whitespace() {
            k += 1;
        }
        k
    }

    fn inline_ws(&self, mut k: usize) -> usize {
        while k < self.b.len() && matches!(self.b[k], b' ' | b'\t') {
            k += 1;
        }
        k
    }

    fn ident_end(&self, mut k: usize) -> usize {
        while k < self.b.len() && is_ident(self.b[k]) {
            k += 1;
        }
        k
    }

    /// Where a bare value starting at `k` ends: a space, a delimiter, full-width punctuation.
    fn value_end(&self, k: usize) -> usize {
        self.value_end_within(k, usize::MAX)
    }

    /// [`Scan::value_end`], looking at most `max` bytes ahead.
    fn value_end_within(&self, mut k: usize, max: usize) -> usize {
        let b = self.b;
        let lim = k.saturating_add(max).min(b.len());
        while k < lim {
            let c = b[k];
            if c < 0x80 {
                if is_end(c) {
                    break;
                }
            } else if starts_any(b, k, &CJK_PUNCT).is_some() || starts_any(b, k, &WRONG_QUOTES).is_some() {
                break;
            }
            k += 1;
        }
        k
    }

    fn hit(&self, start: usize, end: usize) -> Val {
        let v = &self.b[start..end];
        if v.is_empty() || v.iter().all(|&c| c == b'*') {
            Val::No
        } else {
            Val::Hit(Hit { start, end, open: false })
        }
    }

    fn open(&self, start: usize) -> Val {
        // Nothing, or hidden already (`PASSWORD "***` with its quote taken too).
        if self.b[start.min(self.b.len())..].iter().all(|&c| c == b'*' || c.is_ascii_whitespace() || matches!(c, b';' | b')')) {
            Val::No
        } else {
            Val::Hit(Hit { start, end: self.b.len(), open: true })
        }
    }

    /// A placeholder at `k` (`?`, `$1`, `:name`), and where it ends.
    fn placeholder(&self, k: usize) -> Option<usize> {
        let b = self.b;
        match b.get(k)? {
            b'?' => Some(k + 1),
            b'$' if b.get(k + 1).is_some_and(u8::is_ascii_digit) => {
                let mut e = k + 1;
                while e < b.len() && b[e].is_ascii_digit() {
                    e += 1;
                }
                Some(e)
            }
            b':' if b.get(k + 1).is_some_and(|&c| c.is_ascii_alphabetic() || c == b'_') => Some(self.ident_end(k + 1)),
            _ => None,
        }
    }

    fn placeholder_val(&self, k: usize, e: usize) -> Val {
        if self.placeholders {
            Val::Hit(Hit { start: k, end: e, open: false })
        } else {
            Val::No
        }
    }

    /// After a format's placeholder ending at `e` (`%s`, `%L`): whether its string ends there
    /// and strings are given to it (`format('… PASSWORD %L', 'u', 'x')`, `"…=%s" % ("x",)`),
    /// up to the closing parenthesis or `;`. Not `execute("…=%s", (pw,))`.
    fn format_args(&self, e: usize) -> bool {
        let b = self.b;
        let lim = (e + 512).min(b.len());
        let Some(q) = (e..lim).find(|&k| is_quote(b[k]) || matches!(b[k], b';' | b'\n')) else {
            return false;
        };
        let k = self.ws(q + 1);
        if !is_quote(b[q]) || !matches!(b.get(k), Some(b',') | Some(b'%')) {
            return false;
        }
        let mut depth = 0usize;
        for &c in &b[k + 1..(k + 512).min(b.len())] {
            match c {
                b'(' => depth += 1,
                b')' if depth == 0 => return false,
                b')' => depth -= 1,
                b';' => return false,
                c if is_quote(c) => return true,
                _ => {}
            }
        }
        false
    }

    /// A string at `k` (`'…'`, `"…"`, `` `…` ``, `$tag$…$tag$`, Chinese quotes): its content.
    fn literal(&self, k: usize) -> Option<(Val, usize)> {
        let b = self.b;
        let c = *b.get(k)?;
        if c == b'$' {
            // $$…$$ / $tag$…$tag$
            let mut t = k + 1;
            if b.get(t).is_some_and(|&c| c.is_ascii_alphabetic() || c == b'_') {
                t = self.ident_end(t);
            }
            // A tag is short (and searching for a long one would take long).
            if b.get(t) != Some(&b'$') || t - k > 64 {
                return None;
            }
            let tag = &b[k..=t];
            let s = t + 1;
            let close = b[s..].windows(tag.len()).position(|w| w == tag).map(|p| s + p);
            return Some(match close {
                Some(e) => (self.hit(s, e), e + tag.len()),
                None => (self.open(s), b.len()),
            });
        }
        if is_quote(c) {
            let mut n = 0;
            while b.get(k + n) == Some(&c) {
                n += 1;
            }
            let s = k + n;
            // '' / "": empty.
            if n >= 2 && b.get(s).is_none_or(|&d| is_end(d) || d == b'\\') {
                return Some((Val::No, s));
            }
            let mut e = s;
            loop {
                let Some(p) = b[e..].iter().position(|&d| d == c).map(|p| e + p) else {
                    return Some((self.open(s), b.len()));
                };
                let mut slashes = 0;
                while p > s + slashes && b[p - 1 - slashes] == b'\\' {
                    slashes += 1;
                }
                if slashes % 2 == 1 {
                    e = p + 1;
                } else if n == 1 && b.get(p + 1) == Some(&c) {
                    // 'it''s'
                    e = p + 2;
                } else {
                    return Some((self.hit(s, p), p + 1));
                }
            }
        }
        if c >= 0x80 {
            let n = starts_any(b, k, &WRONG_QUOTES)?;
            let s = k + n;
            let mut e = s;
            while e < b.len() {
                if is_quote(b[e]) || starts_any(b, e, &WRONG_QUOTES).is_some() {
                    return Some((self.hit(s, e), e));
                }
                e += 1;
            }
            return Some((self.open(s), b.len()));
        }
        None
    }

    /// The line around `i`: whether a MySQL / MariaDB / MongoDB tool or `redis-cli` is on it.
    fn line_tools(&mut self, i: usize) -> (bool, bool) {
        if let Some((s, e, m, r)) = self.line {
            if i >= s && i < e {
                return (m, r);
            }
        }
        let b = self.b;
        let floor = self.line.map_or(0, |l| l.1);
        let mut s = i;
        while s > floor && b[s - 1] != b'\n' {
            s -= 1;
        }
        let mut e = i;
        while e < b.len() && b[e] != b'\n' {
            e += 1;
        }
        let line = &b[s..e];
        let (mut m, mut r) = (false, false);
        let mut k = 0;
        while k < line.len() {
            if is_run(line[k]) && (k == 0 || !is_run(line[k - 1])) {
                let mut j = k;
                while j < line.len() && (is_run(line[j]) || line[j] == b'.') {
                    j += 1;
                }
                let w = lower(&line[k..j]);
                m |= w.starts_with("mysql") || w.starts_with("mariadb") || w.starts_with("mongo");
                r |= w.starts_with("redis-cli");
                k = j;
            } else {
                k += 1;
            }
        }
        self.line = Some((s, e, m, r));
        (m, r)
    }

    /// A run `b[i..j]` of letters, digits, `_` and `-`. Returns where to go on.
    fn word(&mut self, i: usize, j: usize) -> usize {
        let b = self.b;
        let dashes = b[i..j].iter().take_while(|&&c| c == b'-').count();
        let core = &b[i + dashes..j];
        if core.is_empty() {
            return j;
        }
        let prev = if i == 0 { b' ' } else { b[i - 1] };
        if dashes == 1 && (prev.is_ascii_whitespace() || is_quote(prev)) && matches!(core[0], b'p' | b'a') {
            if let Some(next) = self.cli(i, j, core) {
                return next;
            }
        }
        if core.eq_ignore_ascii_case(b"insert") {
            return self.insert_values(j);
        }
        let Some((kw, norm)) = keyword(core) else {
            // `api key: …`, `Access Key = …`: two words.
            if let Some((end, kw, norm)) = self.two_words(core, j) {
                let v = self.after_keyword(end, kw, norm, false, false, false);
                return self.take(v).unwrap_or(end);
            }
            // `APP_KEY=base64:…` (Laravel's key).
            let v = self.base64_key(core, j);
            return self.take(v).unwrap_or(j);
        };
        if let Some(v) = self.xml(i, j, &norm) {
            return self.take(v).unwrap_or(j);
        }
        let qualified = prev == b'.';
        let quoted = is_quote(prev) && b.get(j) == Some(&prev);
        // `"VerificationToken" (`, `` `idx_token` (`` , `CREATE INDEX ON api_tokens (`: a
        // name — a quoted one, or one where SQL wants a name — isn't a function called.
        let name = (quoted && prev != b'\'') || self.named_by_sql(i);
        let v = match kw {
            Kw::Identified => self.identified(j),
            _ => self.after_keyword(j + quoted as usize, kw, &norm, qualified, quoted, name),
        };
        self.take(v).unwrap_or(j)
    }

    /// Whether the word starting at `i` stands where SQL wants a table's or an index's name:
    /// right after `TABLE`, `INDEX`, `KEY`, `ON`, `REFERENCES`, `EXISTS`, `INTO`, `VIEW`,
    /// `CONSTRAINT` (a schema before it, `public.` / `"auth".`, is skipped).
    fn named_by_sql(&self, i: usize) -> bool {
        let b = self.b;
        let floor = i.saturating_sub(160);
        let mut k = i;
        // The schema: `public.`, `"auth".`, `` `shop`. ``
        if k > floor && b[k - 1] == b'.' {
            k -= 1;
            if k > floor && is_quote(b[k - 1]) {
                let q = b[k - 1];
                k -= 1;
                while k > floor && b[k - 1] != q {
                    k -= 1;
                }
                k = k.saturating_sub(1);
            } else {
                while k > floor && is_ident(b[k - 1]) {
                    k -= 1;
                }
            }
        } else if k > floor && is_quote(b[k - 1]) {
            k -= 1;
        }
        let e = {
            while k > floor && b[k - 1].is_ascii_whitespace() {
                k -= 1;
            }
            k
        };
        while k > floor && is_ident(b[k - 1]) {
            k -= 1;
        }
        if e == k || e == i {
            return false;
        }
        const BEFORE_NAMES: &[&str] = &["constraint", "exists", "index", "into", "key", "on", "references", "table", "view"];
        in_sorted(BEFORE_NAMES, &lower(&b[k..e]))
    }

    /// `api key`, `access key`, `private key`, `secret key` (one space or tab between, any
    /// case) after the word `core` ending at `j`: where `key` ends, and the word it makes.
    fn two_words(&self, core: &[u8], j: usize) -> Option<(usize, Kw, &'static str)> {
        let b = self.b;
        let (kw, norm) = match lower(core).as_str() {
            "api" => (Kw::Plain { strong: false }, "apikey"),
            "access" => (Kw::Plain { strong: false }, "accesskey"),
            "private" => (Kw::Plain { strong: true }, "privatekey"),
            "secret" => (Kw::Plain { strong: true }, "secretkey"),
            _ => return None,
        };
        if !matches!(b.get(j), Some(b' ') | Some(b'\t')) {
            return None;
        }
        let k = j + 1;
        let e = self.ident_end(k);
        let w = lower(&b[k..e]);
        (matches!(w.as_str(), "key" | "keys") && !b.get(e).is_some_and(|&c| is_run(c))).then_some((e, kw, norm))
    }

    /// `APP_KEY=base64:…` after a name `core` ending in `_KEY` (ending at `j`): a key given in
    /// base64 (Laravel's `.env`), `=` or `:` then maybe a quote.
    fn base64_key(&self, core: &[u8], j: usize) -> Val {
        let b = self.b;
        let low = lower(core);
        if !(low.ends_with("_key") || low.ends_with("-key")) || low.len() < 5 {
            return Val::No;
        }
        let mut k = self.inline_ws(j);
        if !matches!(b.get(k), Some(b'=') | Some(b':')) || matches!(b.get(k + 1), Some(b'=') | Some(b':')) {
            return Val::No;
        }
        k = self.inline_ws(k + 1);
        if b.get(k).is_some_and(|&c| is_quote(c)) {
            k += 1;
        }
        if !b.get(k..k + 7).is_some_and(|w| w.eq_ignore_ascii_case(b"base64:")) {
            return Val::No;
        }
        let s = k + 7;
        let n = b[s..].iter().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'=' | b'-' | b'_')).count();
        if n < 16 {
            return Val::No;
        }
        self.hit(s, s + n)
    }

    /// XML: the password word naming an element (`<password>…</password>`) or ending the
    /// value of its `name` / `key` / `property` attribute (`<property
    /// name="hibernate.connection.password">…</property>`, `<entry key="password">…</entry>`):
    /// the element's text is the value. `None`: the word isn't in either place.
    fn xml(&mut self, i: usize, j: usize, norm: &str) -> Option<Val> {
        let b = self.b;
        if i > 0 && b[i - 1] == b'<' {
            // Up to the tag's `>`, past its attributes.
            let lim = (j + 512).min(b.len());
            let mut k = j;
            while k < lim && !matches!(b[k], b'>' | b'<') {
                k = if is_quote(b[k]) { self.literal(k).map_or(k + 1, |(_, end)| end.max(k + 1)) } else { k + 1 };
            }
            if b.get(k) != Some(&b'>') {
                return None;
            }
            if b[k - 1] == b'/' {
                return Some(Val::No);
            }
            return Some(self.element_text(k + 1, norm, false));
        }
        // `name="…password">`
        let q = *b.get(j)?;
        if !(q == b'"' || q == b'\'') || b.get(self.inline_ws(j + 1)) != Some(&b'>') {
            return None;
        }
        let floor = i.saturating_sub(256);
        let open = (floor..i).rev().find(|&k| b[k] == q || b[k] == b'\n')?;
        if b[open] != q || open == 0 || b[open - 1] != b'=' {
            return None;
        }
        let a = open - 1;
        let a0 = (a.saturating_sub(32)..a).rev().find(|&k| !is_run(b[k])).map_or(a.saturating_sub(32), |k| k + 1);
        if !matches!(lower(&b[a0..a]).as_str(), "name" | "key" | "property") {
            return None;
        }
        Some(self.element_text(self.inline_ws(j + 1) + 1, norm, true))
    }

    /// An element's text starting at `t`, up to the next tag: the value after a password word
    /// ([`Scan::value`]); `<![CDATA[…]]>` too. `closed`: only when the element closes right
    /// after it (`…</property>`) and it is one word (not a label's prose).
    fn element_text(&mut self, t: usize, norm: &str, closed: bool) -> Val {
        let b = self.b;
        let k = self.ws(t);
        if b[k.min(b.len())..].starts_with(b"<![CDATA[") {
            let s = k + 9;
            return match b[s..].windows(3).position(|w| w == b"]]>") {
                Some(p) => self.hit(s, s + p),
                None => self.open(s),
            };
        }
        let lim = (k + 4096).min(b.len());
        let lt = (k..lim).find(|&p| matches!(b[p], b'<' | b'>'));
        if closed {
            let Some(lt) = lt else {
                return Val::No;
            };
            if b[lt] != b'<' || b.get(lt + 1) != Some(&b'/') || b[k..lt].trim_ascii().iter().any(u8::is_ascii_whitespace) {
                return Val::No;
            }
        }
        self.value(k, norm, false)
    }

    /// `-pvalue`, `-p value` (MySQL, MariaDB, MongoDB tools), `-a value` (`redis-cli`).
    fn cli(&mut self, i: usize, j: usize, core: &[u8]) -> Option<usize> {
        let (mysqlish, rediscli) = self.line_tools(i);
        let b = self.b;
        let v = if core[0] == b'p' && mysqlish && keyword(core).is_none() {
            if core.len() == 1 && b.get(j).is_some_and(|&d| is_quote(d)) {
                // -p'secret'
                self.literal(j).map_or(Val::No, |(v, _)| v)
            } else if core.len() > 1 {
                // Attached: up to a space or a quote (`-phun!ter2`).
                let s = i + 2;
                let e = self.value_end(s);
                if b[s..e].iter().all(u8::is_ascii_digit) {
                    return None;
                }
                self.hit(s, e)
            } else if b.get(j).is_some_and(|&d| d.is_ascii_graphic() && !is_end(d) && d != b'-') {
                // Attached, starting with a sign (`-p$ecr3t…`, `-p@dm1n…`); not a placeholder
                // written out in full (`-p$MYSQL_PWD`, `-p${PW}`), nor dots (`-p…` in prose,
                // `-p...` once normalized).
                let e = self.value_end(j);
                if placeholder_whole(b, j).is_some() || b[j..e].iter().all(|&c| c == b'.') {
                    Val::No
                } else {
                    self.hit(j, e)
                }
            } else {
                self.cli_value(j)
            }
        } else if core == b"a" && rediscli {
            self.cli_value(j)
        } else {
            return None;
        };
        self.take(v).or(Some(j))
    }

    fn cli_value(&self, j: usize) -> Val {
        let b = self.b;
        let s = self.inline_ws(j);
        if s == j || s >= b.len() || matches!(b[s], b'-' | b'\n' | b'\r') {
            return Val::No;
        }
        if let Some((v, _)) = self.literal(s) {
            return v;
        }
        let e = self.value_end(s);
        // `psql -p 5432`: a port.
        if b[s..e].iter().all(u8::is_ascii_digit) {
            return Val::No;
        }
        self.hit(s, e)
    }

    /// After a password word ending at `j` (past its closing quote when `quoted`). `name`: the
    /// word is a quoted name or stands where SQL wants one ([`Scan::named_by_sql`]): a `(`
    /// after it isn't a call.
    fn after_keyword(&mut self, j: usize, kw: Kw, norm: &str, qualified: bool, quoted: bool, name: bool) -> Val {
        let b = self.b;
        // auth.users, validate_password.length: a name.
        if b.get(j) == Some(&b'.') {
            return Val::No;
        }
        if !quoted {
            if let Some(v) = self.after_closers(j, norm, qualified) {
                return v;
            }
            // `'$.smtp.password')`: the word ended a string, and nothing is given after it.
            if b.get(j).is_some_and(|&c| matches!(c, b'\'' | b'"' | b'`' | b'}' | b']')) {
                return Val::No;
            }
        }
        let sp = self.ws(j);
        let newline = b[j..sp].contains(&b'\n');
        let Some(&c) = b.get(sp) else {
            return Val::No;
        };
        match c {
            b'=' => {
                let mut k = sp + 1;
                while matches!(b.get(k), Some(b'=') | Some(b'>')) {
                    k += 1;
                }
                self.value(self.ws(k), norm, qualified)
            }
            b':' => {
                let next = b.get(sp + 1).copied();
                match next {
                    Some(b':') => Val::No,
                    Some(b'=') => self.value(self.ws(sp + 2), norm, qualified),
                    None => Val::No,
                    Some(d) if d.is_ascii_whitespace() || is_quote(d) || d >= 0x80 => self.value(self.ws(sp + 1), norm, qualified),
                    // `PASSWORD :pw`: a placeholder; `password :Hq7zXv`, a value.
                    Some(_) if sp > j => match placeholder_whole(b, sp).or(self.placeholder(sp).filter(|_| self.placeholders)) {
                        Some(e) => self.placeholder_val(sp, e),
                        None => self.value(sp + 1, norm, qualified),
                    },
                    // password:x (not Redis keys like token:42, auth:session:1)
                    Some(_) => {
                        if !matches!(kw, Kw::Plain { strong: true, .. }) {
                            return Val::No;
                        }
                        let s = sp + 1;
                        // (Decided on 300 bytes at most, like every value rejected after being
                        // read: `password:1password:1…` without a space stays linear.)
                        let v = &b[s..self.value_end_within(s, 300)];
                        if v.iter().all(u8::is_ascii_digit) || v.contains(&b':') || v.contains(&b'*') {
                            Val::No
                        } else {
                            self.hit(s, self.value_end(s))
                        }
                    }
                }
            }
            // `format('ALTER ROLE %I PASSWORD %L', 'u', 'x')`: the value is in the strings after;
            // `IDENTIFIED BY %s` alone: a placeholder.
            b'%' if format_spec(b, sp).is_some() || b.get(sp + 1).is_some_and(|&d| d.is_ascii_alphabetic() || d == b'(') => match format_spec(b, sp) {
                Some(e) if !self.format_args(e) => self.placeholder_val(sp, e),
                _ => self.open(sp),
            },
            b'(' if name => Val::No,
            b'(' => match self.paren(sp) {
                // `password (prod): …`: a note in parentheses, then the value.
                Val::No if !newline => match self.note_end(sp) {
                    Some(e) => self.after_note(e, norm, qualified),
                    None => Val::No,
                },
                v => v,
            },
            b',' if quoted || matches!(kw, Kw::Auth) => {
                // redis.call('AUTH', 'p'), json_build_object('password', 'x')
                let k = self.ws(sp + 1);
                match self.literal(k) {
                    // (`AUTH` given as a command's name: its argument is the password, whatever it looks like.)
                    Some((v, end)) => self.listed_value(v, end, if matches!(kw, Kw::Auth) { "" } else { norm }),
                    // redis.call('CONFIG', 'SET', 'requirepass', ARGV[1]): given apart.
                    None if b.get(k..k + 5).is_some_and(|w| w.eq_ignore_ascii_case(b"argv[") || w.eq_ignore_ascii_case(b"keys[")) => Val::Unsure,
                    None => Val::No,
                }
            }
            // `password - x`, `password -> x`, `password — x`
            _ if !newline && sp > j && self.dash(sp).is_some() => {
                let k = self.dash(sp).unwrap_or(sp);
                self.loose_value(self.inline_ws(k))
            }
            b'?' | b'$' if self.placeholder(sp).is_some() => {
                let e = self.placeholder(sp).unwrap_or(sp + 1);
                self.placeholder_val(sp, e)
            }
            _ => {
                // 'ALTER ROLE app PASSWORD ''' || 'x' || '''', 'PASSWORD ' || quote_literal(x)
                if sp > j && matches!(kw, Kw::Plain { strong: true }) && self.joined(sp) {
                    return Val::Unsure;
                }
                if let Some((v, end)) = self.literal(sp) {
                    if matches!(kw, Kw::Auth) {
                        return self.auth_second(v, end);
                    }
                    return v;
                }
                if !is_ident(c) || newline {
                    return Val::No;
                }
                match kw {
                    Kw::Auth => self.auth_words(sp),
                    Kw::Plain { .. } => self.bare(sp, qualified),
                    _ => Val::No,
                }
            }
        }
    }

    /// The value after `=` / `:` at `v`.
    fn value(&mut self, v: usize, norm: &str, qualified: bool) -> Val {
        let b = self.b;
        let Some(&c) = b.get(v) else {
            return Val::No;
        };
        // (Asked whether a placeholder stands for a password: one starting like one is.)
        if let Some(e) = self.placeholder(v).filter(|_| self.placeholders) {
            return self.placeholder_val(v, e);
        }
        if let Some((val, _)) = self.literal(v) {
            return self.weak_literal(val, norm);
        }
        match c {
            // `password=%s`, `%(password)s`: a format's placeholder, the value given apart (in
            // `format('…password=%s', 'x')` it's in the strings after).
            b'%' if format_spec(b, v).is_some() => {
                let e = format_spec(b, v).unwrap_or(v + 1);
                if self.format_args(e) {
                    return self.open(v);
                }
                return match placeholder_whole(b, v) {
                    Some(e) => self.placeholder_val(v, e),
                    None if self.placeholders => self.placeholder_val(v, e),
                    None => self.signed(v, norm),
                };
            }
            // Only a placeholder written out in full isn't a value (`?`, `$1`, `$NAME`, `${X}`,
            // `:name`, `@name`, `{name}`, `{{ x }}`); anything else starting with a sign is one
            // (`$ecr3t…`, `@dm1n…`, `?x`, `-x`, `*x`, `{x`).
            b'?' | b'$' | b'@' | b':' | b'{' => {
                if let Some(e) = placeholder_whole(b, v) {
                    return self.placeholder_val(v, e);
                }
                return if c == b'{' { self.braced(v, norm) } else { self.signed(v, norm) };
            }
            // secrets: ["…"]; `[x]` (one word like a password), not `[REDACTED]`, `[hidden]`.
            b'[' => {
                return match self.literal(self.ws(v + 1)) {
                    Some((val, _)) => val,
                    None => self.enclosed(v, b']'),
                };
            }
            // `(x)…` (one word like a password), not `(SELECT …)`, `(?)`, `(old_password)`.
            b'(' => return self.enclosed(v, b')'),
            // `-x`; not `- item` (a list), `-1`, `-- …`.
            b'-' => {
                let e = self.value_end_within(v, 300);
                if e == v + 1 || b[v + 1] == b'-' || b[v + 1..e].iter().all(|&d| d.is_ascii_digit() || d == b'.') {
                    return Val::No;
                }
                return self.signed(v, norm);
            }
            b'*' => return self.signed(v, norm),
            _ if c < 0x80 && is_end(c) => return Val::No,
            _ => {}
        }
        if c >= 0x80 {
            return self.hit(v, self.value_end(v));
        }
        // A name: dotted, maybe called.
        let mut e = v;
        while e < b.len() && (is_ident(b[e]) || b[e] == b'.') {
            e += 1;
        }
        let name = lower(&b[v..e]);
        let after = self.inline_ws(e);
        if b.get(after) == Some(&b'(') {
            // crypt('x', …), PASSWORD('x'); passwordPrompt(), VALUES(password): no string.
            return self.paren(after);
        }
        let ends_here = b.get(e).is_none_or(|&d| d >= 0x80 || is_end(d));
        if ends_here {
            if in_sorted(NOT_VALUES, &name) || in_sorted(STOP, &name) || name == norm {
                return Val::No;
            }
            if let Some(dot) = name.rfind('.') {
                // s.token = t.token, token = excluded.token, password = u.password_hash
                let last: String = name[dot + 1..].chars().filter(|&c| c != '_').collect();
                if qualified || last.contains(norm) {
                    return Val::No;
                }
            }
        }
        // `auth: migrate legacy users`, `{token: tok}`: after another word than a password's,
        // a word without quotes counts only when it looks like a value ([`value_like`]: not
        // over 256 bytes, so 300 are enough to tell; `auth=aauth=a…` stays linear).
        if !any_word(norm) && !value_like(&b[v..self.value_end_within(v, 300)]) {
            return Val::No;
        }
        self.hit(v, self.value_end(v))
    }

    /// `{…}` at `v` as a value (a placeholder written out in full, `{name}`, `{{ x }}`, is
    /// looked for before): ODBC's quoting (`Pwd={Hq7z;Xv91}`, `}}` inside for `}`), anything not
    /// closed (`password={Hq7z…'`). Not an object (`{min: 8}`, `{min:8}`, `{$exists: true}`,
    /// `{ …`), a name holding a password word (`{db_password}`), nothing.
    fn braced(&self, v: usize, norm: &str) -> Val {
        let b = self.b;
        let s = v + 1;
        let mut e = s;
        loop {
            match b.get(e) {
                Some(b'}') if b.get(e + 1) == Some(&b'}') => e += 2,
                Some(b'}') => break,
                Some(&c) if c.is_ascii_whitespace() || matches!(c, b'{' | b'"' | b'\'' | b'`') => break,
                Some(_) if e - s < 256 => e += 1,
                _ => break,
            }
        }
        let inner = &b[s..e];
        let key = inner.iter().take_while(|&&c| is_ident(c) || c == b'$').count();
        if inner.is_empty() || (key > 0 && inner.get(key) == Some(&b':')) || has_password_word(&String::from_utf8_lossy(inner)) {
            return Val::No;
        }
        if b.get(e) == Some(&b'}') {
            if !any_word(norm) && !value_like(inner) {
                return Val::No;
            }
            return self.hit(s, e);
        }
        self.signed(v, norm)
    }

    /// A value starting with a sign at `v` (`$ecr3t…`, `@dm1n…`, `?x`, `-x`, `*x`, `{x`): up to
    /// its end; after a word often given ordinary values (`token`, `auth`) only one that looks
    /// like a value ([`value_like`], decided on 300 bytes).
    fn signed(&self, v: usize, norm: &str) -> Val {
        let w = &self.b[v..self.value_end_within(v, 300)];
        // A sign alone (`<password>@<host>`) is none (`password=:` was one, and stays).
        if (w.len() <= 1 && w != b":") || (!any_word(norm) && !value_like(w)) {
            return Val::No;
        }
        self.hit(v, self.value_end(v))
    }

    /// `(x)…` / `[x]` at `v`: one word like a password ([`value_like`]) up to `close`, not a
    /// placeholder; not `(SELECT …)`, `(?)`, `(old_password)`, `[REDACTED]`.
    fn enclosed(&self, v: usize, close: u8) -> Val {
        let b = self.b;
        let s = v + 1;
        let e = self.value_end_within(s, 256);
        if e == s || b.get(e) != Some(&close) || placeholder_whole(b, s).is_some() || !value_like(&b[s..e]) {
            return Val::No;
        }
        self.hit(v, self.value_end(e + 1).max(e + 1))
    }

    /// A string after a word often given ordinary values (`auth = 'sso'`, `token = 'none'`):
    /// only one that looks like a value counts.
    fn weak_literal(&self, val: Val, norm: &str) -> Val {
        match val {
            Val::Hit(h) if !h.open && weak(norm) && !value_like(&self.b[h.start..h.end]) => Val::No,
            v => v,
        }
    }

    /// Another word after a password word (`secret Hq7zXv`); `FOR`, `IS`, keywords. A word
    /// standing alone counts only when it looks like a value ([`value_like`]): not
    /// `password authentication failed`, `token expires`.
    fn bare(&mut self, w: usize, qualified: bool) -> Val {
        let b = self.b;
        let we = self.ident_end(w);
        // E'…', N'…', _utf8mb4'…'
        if we - w <= 10 && b.get(we).is_some_and(|&d| is_quote(d)) {
            return self.literal(we).map_or(Val::No, |(v, _)| v);
        }
        let word = lower(&b[w..we]);
        if word == "for" {
            return self.password_for(we);
        }
        if word == "is" {
            return self.is_value(we, qualified);
        }
        if in_sorted(STOP, &word) {
            return Val::No;
        }
        self.loose_value(w)
    }

    /// After `is` ending at `we`: a string, or a word like a value ("the password is hunter2";
    /// not IS NULL, IS NOT, IS TRUE…, "is required"). `qualified`: the word was a column's
    /// (`COMMENT ON COLUMN users.password IS 'bcrypt hash'`), its string is a comment.
    fn is_value(&mut self, we: usize, qualified: bool) -> Val {
        let b = self.b;
        let k = self.inline_ws(we);
        if k == we {
            return Val::No;
        }
        if let Some((v, _)) = self.literal(k) {
            return if qualified { Val::No } else { v };
        }
        if !b.get(k).is_some_and(|&d| is_ident(d)) {
            return Val::No;
        }
        let next = lower(&b[k..self.ident_end(k)]);
        if in_sorted(STOP, &next) || in_sorted(NOT_VALUES, &next) {
            return Val::No;
        }
        self.loose_value(k)
    }

    /// A value with nothing before it that says it is one (no `=` / `:`): a string, or a word
    /// like a value up to a space or a delimiter.
    fn loose_value(&mut self, k: usize) -> Val {
        let b = self.b;
        if k >= b.len() {
            return Val::No;
        }
        if let Some(e) = placeholder_whole(b, k).or(self.placeholder(k).filter(|_| self.placeholders)) {
            return self.placeholder_val(k, e);
        }
        if let Some((v, _)) = self.literal(k) {
            return v;
        }
        if value_like(&b[k..self.value_end_within(k, 300)]) {
            self.hit(k, self.value_end(k))
        } else {
            Val::No
        }
    }

    /// `-`, `->`, `=>`, `—`, `–`, `→` at `k` with a space after it: where the value may start.
    fn dash(&self, k: usize) -> Option<usize> {
        let b = self.b;
        let n = if b[k..].starts_with(b"->") || b[k..].starts_with(b"=>") {
            2
        } else if b[k] == b'-' {
            1
        } else {
            starts_any(b, k, &["\u{2014}", "\u{2013}", "\u{2192}"])?
        };
        b.get(k + n).is_some_and(|&d| d == b' ' || d == b'\t').then_some(k + n)
    }

    /// The `)` of a short note in parentheses opened at `p` on the same line (`(prod)`).
    fn note_end(&self, p: usize) -> Option<usize> {
        let b = self.b;
        let stop = (p + 80).min(b.len());
        for (k, &c) in b.iter().enumerate().take(stop).skip(p + 1) {
            match c {
                b')' => return Some(k + 1),
                b'(' | b'\n' | b'\r' | b';' => return None,
                _ => {}
            }
        }
        None
    }

    /// After a note in parentheses ending at `e`: `: value`, `= value`, `is value`, `- value`,
    /// or a word like a value.
    fn after_note(&mut self, e: usize, norm: &str, qualified: bool) -> Val {
        let b = self.b;
        let k = self.inline_ws(e);
        match b.get(k) {
            Some(b':') if b.get(k + 1) != Some(&b':') => self.value(self.ws(k + 1), norm, qualified),
            Some(b'=') if b.get(k + 1) != Some(&b'>') => self.value(self.ws(k + 1), norm, qualified),
            Some(_) if self.dash(k).is_some() => {
                let d = self.dash(k).unwrap_or(k);
                self.loose_value(self.inline_ws(d))
            }
            Some(&c) if is_ident(c) => {
                let we = self.ident_end(k);
                if lower(&b[k..we]) == "is" {
                    self.is_value(we, false)
                } else {
                    self.loose_value(k)
                }
            }
            Some(_) => self.loose_value(k),
            None => Val::No,
        }
    }

    /// The end of a key or path holding a password word at `j` (closing quotes, `}`, `]`),
    /// then `:` / `=` and a value, or `,` and a string: `"smtp.password": "…"`,
    /// `'$.smtp.password', '…'`, `'{smtp,password}', '"…"'`. `None` when no closer is there.
    fn after_closers(&mut self, j: usize, norm: &str, qualified: bool) -> Option<Val> {
        let b = self.b;
        let mut k = j;
        while k < b.len() && k - j < 3 && matches!(b[k], b'}' | b']' | b'\'' | b'"' | b'`') {
            k += 1;
        }
        if k == j {
            return None;
        }
        let s = self.inline_ws(k);
        match b.get(s)? {
            b':' if b.get(s + 1) != Some(&b':') => Some(self.value(self.ws(s + 1), norm, qualified)),
            b'=' if b.get(s + 1) != Some(&b'=') => {
                let mut v = s + 1;
                if b.get(v) == Some(&b'>') {
                    v += 1;
                }
                Some(self.value(self.ws(v), norm, qualified))
            }
            b',' => Some(self.literal(self.ws(s + 1)).map_or(Val::No, |(v, end)| self.listed_value(v, end, norm))),
            _ => None,
        }
    }

    /// A string after `'…password', ` that ends at `end`: the value, unless it is another name
    /// (`IN ('mysql_native_password', 'caching_sha2_password')`, `'$.password', '$.token'`) or
    /// the next key of a JSON object (`"plaintext_password", "level": "danger"`).
    fn listed_value(&self, v: Val, end: usize, norm: &str) -> Val {
        if let Val::Hit(h) = &v {
            let text = String::from_utf8_lossy(&self.b[h.start..h.end]);
            if !h.open && (has_password_word(&text) || self.b.get(self.inline_ws(end)) == Some(&b':')) {
                return Val::No;
            }
        }
        self.weak_literal(v, norm)
    }

    /// Quotes at `k` then `||`, `,` or `+`: the value joined on (`PASSWORD ''' || 'x'`,
    /// `IDENTIFIED BY ''', pw, ''''`, `'… PASSWORD ' || quote_literal(x)`).
    fn joined(&self, k: usize) -> bool {
        let b = self.b;
        let mut n = 0;
        while n < 4 && b.get(k + n).is_some_and(|&c| c == b'\'' || c == b'"') {
            n += 1;
        }
        if n == 0 {
            return false;
        }
        let s = self.inline_ws(k + n);
        b[s..].starts_with(b"||") || matches!(b.get(s), Some(b',') | Some(b'+'))
    }

    /// `AUTH p`, `AUTH u p`, `HELLO 3 AUTH default p`, `AUTH2 u p KEYS …`: both words hidden.
    fn auth_words(&mut self, w: usize) -> Val {
        let b = self.b;
        let we = self.ident_end(w);
        if we - w <= 10 && b.get(we).is_some_and(|&d| is_quote(d)) {
            return self.literal(we).map_or(Val::No, |(v, _)| v);
        }
        let word = lower(&b[w..we]);
        if word != "default" && (in_sorted(STOP, &word) || word == "for" || word == "is") {
            return Val::No;
        }
        // Words standing alone: only those like a value (not `NOAUTH Authentication required`).
        let e = self.value_end(w);
        let first = if value_like(&b[w..e]) { self.hit(w, e) } else { Val::No };
        let end = match &first {
            Val::Hit(h) => h.end,
            _ => e.max(we),
        };
        self.auth_second(first, end)
    }

    /// The word after `AUTH`'s first, on the same line, hidden too (the password of `AUTH u p`).
    fn auth_second(&mut self, first: Val, end: usize) -> Val {
        let b = self.b;
        let k = self.inline_ws(end);
        if k == end || k >= b.len() {
            return first;
        }
        let second = if let Some((v, _)) = self.literal(k) {
            v
        } else if is_ident(b[k]) || b[k] >= 0x80 {
            let w = lower(&b[k..self.ident_end(k)]);
            if in_sorted(AFTER_AUTH, &w) || in_sorted(STOP, &w) || !value_like(&b[k..self.value_end_within(k, 300)]) {
                Val::No
            } else {
                self.hit(k, self.value_end(k))
            }
        } else {
            Val::No
        };
        match (first, second) {
            (Val::Hit(a), Val::Hit(c)) => Val::Hits(vec![a, c]),
            (Val::No, s) => s,
            (f, Val::No) => f,
            (Val::Unsure, _) | (_, Val::Unsure) => Val::Unsure,
            (Val::Hits(mut a), Val::Hit(c)) => {
                a.push(c);
                Val::Hits(a)
            }
            (f, _) => f,
        }
    }

    /// `( …` after a password word or as a value: a string among the arguments (all of them
    /// hidden) — `PASSWORD('x')`, `auth("u", "p")`, `changeUserPassword(name, "p")`,
    /// `crypt('x', gen_salt('bf'))`. No string right away: a name (`passwordPrompt()`).
    fn paren(&mut self, p: usize) -> Val {
        let b = self.b;
        if p < self.paren_done {
            return Val::No;
        }
        let mut k = self.ws(p + 1);
        if b.get(k).is_some_and(|&d| is_ident(d)) {
            // One name first: changeUserPassword(name, "x")
            let e = self.ident_end(k);
            let after = self.ws(e);
            if b.get(after) != Some(&b',') {
                return Val::No;
            }
            k = self.ws(after + 1);
        }
        if self.literal(k).is_none() {
            return Val::No;
        }
        // Every string up to the closing parenthesis.
        let mut hits = Vec::new();
        let mut depth = 1usize;
        let mut q = p + 1;
        while q < b.len() {
            let d = b[q];
            if d == b'(' {
                depth += 1;
                q += 1;
            } else if d == b')' {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                q += 1;
            } else if let Some((v, end)) = self.literal(q) {
                match v {
                    Val::Hit(h) => hits.push(h),
                    Val::Hits(hs) => hits.extend(hs),
                    _ => {}
                }
                q = end.max(q + 1);
            } else {
                q += 1;
            }
        }
        self.paren_done = q;
        if hits.is_empty() {
            Val::No
        } else {
            Val::Hits(hits)
        }
    }

    /// `SET PASSWORD FOR u = 'x'`, "password for prod: x": the value after the next `=` / `:`
    /// on the line (within 200 bytes).
    fn password_for(&mut self, from: usize) -> Val {
        let b = self.b;
        let mut k = from;
        let stop = (from + 200).min(b.len());
        while k < stop {
            match b[k] {
                b';' | b'\n' => return Val::No,
                b'=' => return self.value(self.ws(k + 1), "password", false),
                b':' if b.get(k + 1) != Some(&b':') => return self.value(self.ws(k + 1), "password", false),
                c if is_quote(c) => {
                    // 'u'@'h': skipped whole.
                    match self.literal(k) {
                        Some((_, end)) => k = end.max(k + 1),
                        None => k += 1,
                    }
                }
                // "password for prod is hunter2"
                c if is_ident(c) && (k == from || !is_ident(b[k - 1])) => {
                    let we = self.ident_end(k);
                    if lower(&b[k..we]) == "is" {
                        return self.is_value(we, false);
                    }
                    k = we;
                }
                _ => k += 1,
            }
        }
        Val::No
    }

    /// After `IDENTIFIED`: `BY value`, `WITH plugin BY|AS value` (then `REPLACE 'old'`).
    fn identified(&mut self, j: usize) -> Val {
        let b = self.b;
        let mut k = self.ws(j);
        let mut w = lower(&b[k..self.ident_end(k)]);
        if w == "with" {
            // The plugin, maybe quoted.
            k = self.ws(k + 4);
            if let Some((_, end)) = self.literal(k) {
                k = end;
            } else {
                k = self.ident_end(k);
            }
            k = self.ws(k);
            w = lower(&b[k..self.ident_end(k)]);
            if w != "by" && w != "as" {
                return Val::No;
            }
        } else if w != "by" {
            return Val::No;
        }
        let mut v = self.ws(k + w.len());
        // IDENTIFIED BY PASSWORD '…' (old MySQL); BY RANDOM PASSWORD: none given.
        let next = lower(&b[v..self.ident_end(v)]);
        if next == "random" {
            return Val::No;
        }
        if next == "password" {
            v = self.ws(v + next.len());
        }
        let first = self.by_value(v);
        // … REPLACE 'old'
        let end = match &first {
            Val::Hit(h) => h.end + 1,
            _ => return first,
        };
        let r = self.ws(end.min(b.len()));
        if lower(&b[r..self.ident_end(r)]) == "replace" {
            let second = self.by_value(self.ws(r + 7));
            if let (Val::Hit(a), Val::Hit(c)) = (&first, &second) {
                return Val::Hits(vec![*a, *c]);
            }
        }
        first
    }

    fn by_value(&mut self, v: usize) -> Val {
        let b = self.b;
        let Some(&c) = b.get(v) else {
            return Val::No;
        };
        // (`@p` is told apart below: the password is elsewhere, and none is kept.)
        if let Some(e) = placeholder_whole(b, v).filter(|_| c != b'@').or(self.placeholder(v).filter(|_| self.placeholders)) {
            return self.placeholder_val(v, e);
        }
        // CONCAT('… IDENTIFIED BY ''', 'x', '''')
        if self.joined(v) {
            return Val::Unsure;
        }
        if let Some((val, _)) = self.literal(v) {
            return val;
        }
        if c == b'@' {
            // SET @p = '…'; … IDENTIFIED BY @p: the password is elsewhere.
            return Val::Unsure;
        }
        if is_ident(c) {
            let we = self.ident_end(v);
            if we - v <= 10 && b.get(we).is_some_and(|&d| is_quote(d)) {
                return self.literal(we).map_or(Val::No, |(v, _)| v);
            }
            let word = lower(&b[v..we]);
            if in_sorted(STOP, &word) {
                return Val::No;
            }
            return self.hit(v, self.value_end(v));
        }
        if c >= 0x80 {
            return self.hit(v, self.value_end(v));
        }
        // Starting with a sign: a value as after `password=` (`BY $ecr3t…`, `BY -x`).
        if c.is_ascii_graphic() && !is_end(c) {
            return self.value(v, "password", false);
        }
        Val::No
    }

    /// After 密码 / 口令 / 密钥: maybe 是 / 为 or a verb ([`CJK_IS`], after up to two words like
    /// 都 / 一律 / 统一: [`CJK_ADV`]; 了 after it), or 统一用 / 都用; a colon or `=`; then the value.
    /// After 是 / 为 / a verb / a colon any word counts (`密码都是admin`, `密码：1234`, `密码改成
    /// 1234 了`); after 用, one like a value ([`value_like`]); after nothing, one starting with a
    /// letter or digit. Not a number saying how many ([`Scan::count_at`]: `密码改成 8 位以上`,
    /// `6~20 位`), a word saying how one is kept ([`cjk_not_value`]: `NULL`, `md5`, `bcrypt`,
    /// `varchar(255)`), a value followed by `后六位` ([`Scan::derived`]: `user_id 后六位`).
    fn after_cjk(&mut self, mut k: usize) -> usize {
        let b = self.b;
        let mut said = false;
        let mut like = false;
        let mut p = k;
        let mut adverbs = 0;
        while adverbs < 2 {
            let Some(n) = starts_any(b, p, &CJK_ADV) else { break };
            p += n;
            adverbs += 1;
        }
        if let Some(n) = starts_any(b, p, &CJK_IS) {
            k = p + n;
            said = true;
        } else if adverbs > 0 && b[p..].starts_with(CJK_USE.as_bytes()) {
            k = p + CJK_USE.len();
            like = true;
        }
        if said && b[k..].starts_with(CJK_LE.as_bytes()) {
            k += CJK_LE.len();
        }
        k = self.inline_ws(k);
        if let Some(n) = starts_any(b, k, &CJK_SEP) {
            k += n;
            said = true;
        } else if matches!(b.get(k), Some(b':') | Some(b'=')) {
            k += 1;
            said = true;
        }
        k = self.inline_ws(k);
        let Some(&c) = b.get(k) else {
            return k;
        };
        let v = if let Some((v, _)) = self.literal(k) {
            v
        // With nothing saying a value follows (`密码 + 应用`, `口令 / 口令不对`), only a word.
        } else if c.is_ascii_graphic() && !is_end(c) && (said || c.is_ascii_alphanumeric()) {
            // Decided on 300 bytes at most: a value with no end in reach (`密码：1~2~3~密码：…`
            // without a space) is read to its end only when taken, or the scan would go over the
            // rest of the text at each 密码 and take the square of its length.
            if self.count_at(k) {
                Val::No
            } else {
                let e = self.value_end_within(k, 300);
                let w = &b[k..e];
                if cjk_not_value(w) || self.derived(e) || (like && !value_like(w)) { Val::No } else { self.hit(k, self.value_end(k)) }
            }
        } else {
            Val::No
        };
        self.take(v).unwrap_or(k)
    }

    /// A number at `k` saying how many, not a password: a unit after it, maybe after spaces
    /// ([`CJK_UNITS`]: `8 位以上`, `16 个字符`, `90 天`), or a range of numbers of up to three
    /// digits (`6~20`, `8-16`, `6 到 20`; a longer one with a unit after it). Not `1234`,
    /// `1234 了`, `1234-5678`.
    fn count_at(&self, k: usize) -> bool {
        let b = self.b;
        let digits = |p: usize| b[p.min(b.len())..].iter().take_while(|c| c.is_ascii_digit()).count();
        let n = digits(k);
        if n == 0 {
            return false;
        }
        let mut p = k + n;
        let q = self.inline_ws(p);
        let to = match b.get(q) {
            Some(b'~') | Some(b'-') => Some(1),
            _ => starts_any(b, q, &CJK_TO),
        };
        if let Some(t) = to {
            let r = self.inline_ws(q + t);
            let m = digits(r);
            if m > 0 && n <= 3 && m <= 3 {
                return true;
            }
            if m > 0 {
                p = r + m;
            }
        }
        starts_any(b, self.inline_ws(p), &CJK_UNITS).is_some()
    }

    /// After a value ending at `e`: `后六位`, `的前 6 位` (`密码默认为 user_id 后六位`): how one is
    /// made, not one.
    fn derived(&self, e: usize) -> bool {
        let b = self.b;
        let mut p = self.inline_ws(e);
        if b[p..].starts_with(CJK_DE.as_bytes()) {
            p += CJK_DE.len();
        }
        let Some(n) = starts_any(b, p, &CJK_SIDE) else {
            return false;
        };
        p = self.inline_ws(p + n);
        let start = p;
        p += b[p..].iter().take_while(|c| c.is_ascii_digit()).count();
        while let Some(n) = starts_any(b, p, &CJK_NUM) {
            p += n;
        }
        p > start && b[self.inline_ws(p)..].starts_with(CJK_WEI.as_bytes())
    }

    /// A JSON Web Token, anywhere (a comment, a string, after `token:`, alone): three parts of
    /// base64url joined by dots, the first two starting with `eyJ` (a JSON object), the parts at
    /// least 16, 16 and 20 characters long (`eyJhbGciOiJIUzI1NiIs….eyJpc3MiOiJzdXBh….c2lnbmF0…`;
    /// Supabase's `service_role` key is one). Read ahead only: a part that falls short is
    /// skipped, and a token can only start after a dot or another character than base64url's,
    /// so every byte is looked at three times at most.
    fn jwts(&mut self) {
        let b = self.b;
        let b64 = |c: u8| c.is_ascii_alphanumeric() || c == b'-' || c == b'_';
        let part = |p: usize| p + b[p..].iter().take_while(|&&c| b64(c)).count();
        let mut i = 0;
        while i + 3 <= b.len() && !self.done() {
            if !(b[i] == b'e' && b[i..].starts_with(b"eyJ") && (i == 0 || !b64(b[i - 1]))) {
                i += 1;
                continue;
            }
            let e1 = part(i);
            if e1 - i >= 16 && b.get(e1) == Some(&b'.') && b[e1 + 1..].starts_with(b"eyJ") {
                let e2 = part(e1 + 1);
                if e2 - (e1 + 1) >= 16 && b.get(e2) == Some(&b'.') {
                    let e3 = part(e2 + 1);
                    if e3 - (e2 + 1) >= 20 {
                        let v = self.hit(i, e3);
                        self.take(v);
                        i = e3;
                        continue;
                    }
                }
            }
            i = e1.max(i + 1);
        }
    }

    /// `scheme://user:password@host`, anywhere: per piece of text between spaces and quotes.
    fn urls(&mut self) {
        let b = self.b;
        let mut i = 0;
        while i < b.len() && !self.done() {
            if b[i].is_ascii_whitespace() || is_quote(b[i]) {
                i += 1;
                continue;
            }
            let s = i;
            while i < b.len() && !b[i].is_ascii_whitespace() && !is_quote(b[i]) {
                i += 1;
            }
            let piece = &b[s..i];
            let Some(sch) = piece.windows(3).position(|w| w == b"://") else {
                let v = self.user_at_host(s, piece);
                self.take(v);
                continue;
            };
            let a = sch + 3;
            let Some(at) = piece[a..].iter().rposition(|&c| c == b'@').map(|p| a + p) else {
                continue;
            };
            if let Some(colon) = piece[a..at].iter().position(|&c| c == b':').map(|p| a + p) {
                let v = self.hit(s + colon + 1, s + at);
                self.take(v);
            }
        }
    }

    /// `root:Hq7zXv@db` without a scheme (a piece of text starting at `s`): a user, a value like
    /// a password ([`value_like`]), then a host ([`host_like`]): `db`, `localhost:3306`,
    /// `10.0.0.5`, `db.example.com/shop`, Go's `tcp(db:3306)/shop`.
    fn user_at_host(&self, s: usize, piece: &[u8]) -> Val {
        let Some(at) = piece.iter().rposition(|&c| c == b'@') else {
            return Val::No;
        };
        let Some(colon) = piece[..at].iter().position(|&c| c == b':') else {
            return Val::No;
        };
        let name_char = |c: &u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-');
        let u0 = piece[..colon].iter().rposition(|c| !name_char(c)).map_or(0, |p| p + 1);
        let user = &piece[u0..colon];
        if user.is_empty() || ["mailto", "sip", "tel", "xmpp"].contains(&lower(user).as_str()) {
            return Val::No;
        }
        // `$USER:$PASS@db`, `${DB_USER}:${DB_PASS}@db`: given elsewhere.
        if !host_like(&piece[at + 1..]) || !value_like(&piece[colon + 1..at]) || templated(&piece[colon + 1..at]) {
            return Val::No;
        }
        self.hit(s + colon + 1, s + at)
    }

    /// Comments read as prose, line by line (`-- …`, `# …`, `// …`, `/* … */`): a strong
    /// password word (`password`, `pwd`, `pw`, `pass`, `creds`, 密码…) with something
    /// password-like ([`password_like`]) anywhere on the line (`-- root / Hq7zXv (pw)`); or a
    /// password word ending the line (maybe with `:` / `=`) and the value on the next one
    /// (`-- password:` / `-- Hq7zXv`; a line of only that word when it isn't a comment).
    fn comments(&mut self) {
        let b = self.b;
        let last_close = b.windows(2).rposition(|w| w == b"*/");
        let mut s = 0;
        let mut in_block = false;
        // The line before ended with a password word: whether `:` / `=` came after it.
        let mut pending: Option<bool> = None;
        while s < b.len() && !self.done() {
            let e = b[s..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| s + p);
            let (start, end, block_now) = comment_span(b, s, e, in_block, last_close);
            in_block = block_now;
            if let Some(sep) = pending.take() {
                let v = self.next_line_value(s, e, start, sep);
                self.take(v);
            }
            if let Some(cs) = start {
                pending = self.comment_text(cs, end);
            }
            s = e + 1;
        }
    }

    /// One comment's text `b[s..e]`: whether something password-like is on it with a password
    /// word (taken as found); `Some(sep)` when it ends with a password word (`sep`: then `:` / `=`).
    fn comment_text(&mut self, s: usize, e: usize) -> Option<bool> {
        let b = self.b;
        let mut word = false;
        let mut like: Option<(usize, usize)> = None;
        let mut tail: Option<bool> = None;
        let mut k = s;
        while k < e {
            let c = b[k];
            if c.is_ascii_whitespace() || matches!(c, b',' | b';' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'"' | b'\'' | b'`' | b'<' | b'>') {
                k += 1;
                continue;
            }
            let t0 = k;
            while k < e && !b[k].is_ascii_whitespace() && !matches!(b[k], b',' | b';' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'"' | b'\'' | b'`' | b'<' | b'>') {
                k += 1;
            }
            let tok = &b[t0..k];
            let strong = strong_word(tok);
            if strong {
                word = true;
                // (A full-width colon is read as `:` in the normalized text.)
                tail = Some(matches!(tok.last(), Some(b':') | Some(b'=')));
            } else if tail.is_some() && (tok == b":" || tok == b"=" || tok == b"-") {
                tail = Some(true);
            } else {
                tail = None;
                // (Not in a piece with a template's or a format's placeholder: `"%s:%s@tcp(%s)/%s"`,
                // `DATABASE_URL=${DB_USER}:${DB_PASS}@db:5432`.)
                if like.is_none() && password_like(tok) && !has_password_word(&String::from_utf8_lossy(tok)) && !self.in_template(s, t0, k, e) {
                    like = Some((t0, k));
                }
            }
        }
        if word {
            if let Some((a, z)) = like {
                let v = self.hit(a, z);
                self.take(v);
            }
        }
        tail
    }

    /// Whether the piece of a comment `b[s..e]` between spaces holding the word `b[t0..k]` has a
    /// template's or a format's placeholder ([`template_at`]), up to 256 bytes on each side.
    /// (The spaces are looked for within those 256 bytes too: a long line with none, a word
    /// like a password every few bytes — `%s,abc123,%s,abc123,…` — stays linear.)
    fn in_template(&self, s: usize, t0: usize, k: usize, e: usize) -> bool {
        let b = self.b;
        let lo = s.max(t0.saturating_sub(256));
        let hi = e.min(k + 256);
        let ps = b[lo..t0].iter().rposition(u8::is_ascii_whitespace).map_or(lo, |p| lo + p + 1);
        let pe = b[k..hi].iter().position(u8::is_ascii_whitespace).map_or(hi, |p| k + p);
        templated(&b[ps..pe])
    }

    /// The line `b[s..e]` after one that ended with a password word: its first word (after a
    /// comment marker) when it is a comment and looks like a value (any word after `:` / `=`);
    /// the whole line when it isn't a comment and is one word like a value.
    fn next_line_value(&self, s: usize, e: usize, comment: Option<usize>, sep: bool) -> Val {
        let b = self.b;
        match comment {
            Some(cs) => {
                let k = self.inline_ws(cs);
                if k >= e {
                    return Val::No;
                }
                if let Some((v, _)) = self.literal(k) {
                    return v;
                }
                let ve = self.value_end(k).min(e);
                let w = lower(&b[k..self.ident_end(k).min(e)]);
                if value_like(&b[k..ve]) || (sep && ve > k && !in_sorted(STOP, &w) && !in_sorted(NOT_VALUES, &w)) {
                    self.hit(k, ve)
                } else {
                    Val::No
                }
            }
            None => {
                let line = &b[s..e];
                let a = line.iter().position(|c| !c.is_ascii_whitespace()).map_or(e, |p| s + p);
                let z = line.iter().rposition(|c| !c.is_ascii_whitespace()).map_or(s, |p| s + p + 1);
                if a >= z || b[a..z].iter().any(|c| c.is_ascii_whitespace() || matches!(c, b'(' | b';')) {
                    return Val::No;
                }
                if value_like(&b[a..z]) {
                    self.hit(a, z)
                } else {
                    Val::No
                }
            }
        }
    }

    /// `INSERT … (cols) VALUES (…), (…)` from `j` (after `INSERT`): a string in a password
    /// column (`password`, `api_token`; `key` / `value` of a table named like one, `api_keys`).
    /// Returns where to go on.
    fn insert_values(&mut self, j: usize) -> usize {
        let b = self.b;
        let lim = (j + 300).min(b.len());
        let Some(open) = (j..lim).find(|&k| matches!(b[k], b'(' | b';')) else {
            return j;
        };
        if b[open] != b'(' {
            return j;
        }
        let Some(close) = (open + 1..(open + 4096).min(b.len())).find(|&k| matches!(b[k], b')' | b'(' | b'\'')) else {
            return j;
        };
        if b[close] != b')' {
            return j;
        }
        // The table: the last name before the list (`schema.api_keys`, `"api_keys"`).
        let head = &b[j..open];
        let te = head.iter().rposition(|&c| is_ident(c)).map_or(0, |p| p + 1);
        let ts = head[..te].iter().rposition(|&c| !is_ident(c)).map_or(0, |p| p + 1);
        let table = &head[ts..te];
        let table = table.strip_suffix(b"s").unwrap_or(table);
        let secret_table = matches!(keyword(table), Some((Kw::Plain { .. }, _)));
        let secret_cols: Vec<usize> = b[open + 1..close]
            .split(|&c| c == b',')
            .enumerate()
            .filter(|(_, c)| {
                let c = c.trim_ascii();
                let c = c.strip_prefix(b"`").or_else(|| c.strip_prefix(b"\"")).or_else(|| c.strip_prefix(b"[")).unwrap_or(c);
                let c = c.strip_suffix(b"`").or_else(|| c.strip_suffix(b"\"")).or_else(|| c.strip_suffix(b"]")).unwrap_or(c);
                matches!(keyword(c), Some((Kw::Plain { .. }, _))) || (secret_table && (c.eq_ignore_ascii_case(b"key") || c.eq_ignore_ascii_case(b"value")))
            })
            .map(|(i, _)| i)
            .collect();
        if secret_cols.is_empty() {
            return close + 1;
        }
        let k = self.ws(close + 1);
        let w = lower(&b[k..self.ident_end(k)]);
        if w != "values" && w != "value" {
            return close + 1;
        }
        let mut q = self.ws(k + w.len());
        while b.get(q) == Some(&b'(') && !self.done() {
            let mut item = 0;
            let mut depth = 0usize;
            let mut r = q + 1;
            let mut start = r;
            loop {
                let Some(&d) = b.get(r) else {
                    return r;
                };
                let end_item = (d == b',' && depth == 0) || (d == b')' && depth == 0);
                if end_item {
                    if secret_cols.contains(&item) {
                        let a = self.ws(start);
                        if let Some((v, _)) = self.literal(a) {
                            self.take(v);
                        }
                    }
                    if d == b')' {
                        break;
                    }
                    item += 1;
                    r += 1;
                    start = r;
                } else if d == b'(' {
                    depth += 1;
                    r += 1;
                } else if d == b')' {
                    depth -= 1;
                    r += 1;
                } else if is_quote(d) {
                    r = self.literal(r).map_or(r + 1, |(_, end)| end.max(r + 1));
                } else {
                    r += 1;
                }
            }
            q = self.ws(r + 1);
            if b.get(q) != Some(&b',') {
                return q;
            }
            q = self.ws(q + 1);
        }
        q
    }

    /// `ACL SETUSER u on >password <password`: on lines that say SETUSER (or, after `ACL`, a
    /// word one letter off it: `ACL SETUSR`, not `GETUSER`).
    fn acl(&mut self) {
        let b = self.b;
        let mut s = 0;
        while s < b.len() && !self.done() {
            let e = b[s..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| s + p);
            let line = &b[s..e];
            if line.windows(7).any(|w| w.eq_ignore_ascii_case(b"setuser")) || setuser_typo(line) {
                let mut k = s;
                while k < e {
                    let at_start = k == s || b[k - 1].is_ascii_whitespace() || is_quote(b[k - 1]);
                    if at_start && matches!(b[k], b'>' | b'<') {
                        let v0 = k + 1;
                        let mut v1 = v0;
                        while v1 < e && !b[v1].is_ascii_whitespace() && !is_quote(b[v1]) {
                            v1 += 1;
                        }
                        let v = self.hit(v0, v1);
                        self.take(v);
                        k = v1;
                    } else {
                        k += 1;
                    }
                }
            }
            s = e + 1;
        }
    }
}
