//! Pure judgements of the health check (1.13.0): which columns are candidates, whether a
//! sampled value is a password hash / phone number / ID number / card number, how an address
//! is reached, whether a policy expression is always true, what a JWT's role is.
//!
//! Values passed in here are sampled from the database or read from project files: they are
//! only looked at, never stored, logged or returned.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::net::IpAddr;

use zeroize::Zeroizing;

/// The words of a column name, lower case: `passwordHash` → `password`, `hash`;
/// `user_pwd` → `user`, `pwd`. CJK runs stay one word.
pub fn words(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if c.is_alphanumeric() {
            if c.is_uppercase() && prev_lower && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            prev_lower = c.is_lowercase() || c.is_ascii_digit();
            cur.extend(c.to_lowercase());
        } else {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn has_word(w: &[String], list: &[&str]) -> bool {
    w.iter().any(|x| list.contains(&x.as_str()))
}

/// Whether the column's type holds text (not a number, flag, date or binary).
pub fn textual(data_type: &str) -> bool {
    let t = data_type.to_ascii_lowercase();
    let t = t.trim();
    ["char", "text", "string", "varchar", "clob", "citext", "name", "json"]
        .iter()
        .any(|k| t.contains(k))
        || t.is_empty()
}

/// Name looks like it holds a password (`password`, `user_pwd`, `密码`), and not facts about
/// one (`password_changed_at`, `password_reset_token`, `pwd_hint`).
pub fn password_column(name: &str, data_type: &str) -> bool {
    if !textual(data_type) {
        return false;
    }
    let w = words(name);
    let lower = name.to_lowercase();
    let named = has_word(&w, &["password", "passwd", "pwd", "pw", "pass", "passcode"])
        || w.iter().any(|x| x.starts_with("password") || x.ends_with("password"))
        || lower.contains("密码");
    if !named {
        return false;
    }
    let about = ["at", "on", "time", "date", "count", "expires", "expiry", "required", "set",
        "changed", "reset", "hint", "policy", "strength", "length", "updated", "salt", "algo",
        "algorithm", "version", "attempts", "flag", "enabled", "question", "answer", "token",
        "expired", "expire", "expiration", "status", "type", "mode", "id"];
    if let Some(last) = w.last() {
        if about.contains(&last.as_str()) {
            return false;
        }
    }
    // `password_expires_in`, `password_change_token`: about the password, wherever the word is.
    let about_anywhere = w.iter().any(|x| x.starts_with("expire") || x.starts_with("token"));
    !about_anywhere
        && !has_word(&w, &["reset", "hint", "policy", "strength", "length", "salt", "attempts"])
        && !lower.contains("提示")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pii {
    Phone,
    IdNumber,
    BankCard,
}

impl Pii {
    pub fn check(self) -> &'static str {
        match self {
            Pii::Phone => "pii_phone",
            Pii::IdNumber => "pii_id_number",
            Pii::BankCard => "pii_bank_card",
        }
    }
}

/// Which kind of personal data the name suggests.
pub fn pii_column(name: &str, data_type: &str) -> Option<Pii> {
    let t = data_type.to_ascii_lowercase();
    // Numbers can hold phone and card numbers too; dates and flags can't.
    if ["bool", "date", "time", "float", "double", "real", "bytea", "blob", "uuid", "bit"]
        .iter()
        .any(|k| t.contains(k))
    {
        return None;
    }
    let w = words(name);
    let lower = name.to_lowercase();
    let joined = w.join("_");
    // Named after a phone, but holding something else: `mobile_order_no`, `cell_tower_id`,
    // `iphone_model`, `phone_verified_at`.
    let not_number = has_word(&w, &["order", "id", "tower", "model", "sku", "code", "type", "brand",
        "verified", "confirmed", "country", "prefix", "os", "at", "time", "date", "count", "status",
        "hash", "token", "app", "version", "case", "plan", "carrier",
        // Time stamps, sequence and device numbers next to a phone word.
        "ts", "created", "updated", "epoch", "imei", "seq", "ext", "build", "device", "serial"]);
    if !not_number
        && (has_word(&w, &["phone", "mobile", "tel", "telephone", "cellphone", "cell", "phonenumber", "msisdn"])
            || w.iter().any(|x| x.ends_with("phone"))
            || lower.contains("手机")
            || lower.contains("电话"))
    {
        return Some(Pii::Phone);
    }
    if ["id_card", "idcard", "id_number", "id_no", "idno", "national_id", "identity_card",
        "identity_number", "id_card_no", "citizen_id", "ssn"]
        .iter()
        .any(|k| joined == *k || joined.ends_with(&format!("_{k}")) || joined.starts_with(&format!("{k}_")))
        || has_word(&w, &["ssn", "idcard", "idnumber"])
        || joined == "identity"
        || lower.contains("身份证")
    {
        return Some(Pii::IdNumber);
    }
    if ["card_no", "card_number", "bank_card", "bank_account", "card_num", "cardno",
        "cardnumber", "credit_card", "debit_card", "account_number", "iban"]
        .iter()
        .any(|k| joined == *k || joined.ends_with(&format!("_{k}")) || joined.starts_with(&format!("{k}_")))
        || has_word(&w, &["pan", "cardno", "cardnumber", "iban"])
        || lower.contains("卡号")
        || lower.contains("银行卡")
    {
        return Some(Pii::BankCard);
    }
    None
}

/// Name looks like an e-mail address column (only named in RLS findings, never read).
pub fn email_column(name: &str) -> bool {
    let w = words(name);
    has_word(&w, &["email", "mail", "emailaddress"])
        || w.iter().any(|x| x.ends_with("email"))
        || name.contains("邮箱")
}

/// What one sampled password value looks like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashVerdict {
    /// A salted password hash (bcrypt, argon2, scrypt, PBKDF2, sha-crypt…).
    Hash,
    /// An unsalted hex digest (MD5 / SHA-1 / SHA-256): a hash, but easy to crack.
    WeakHash,
    /// Anything else: looks like the password itself.
    Plain,
    /// Empty or a "no password" marker (`!`, `*`): not counted.
    Skip,
}

fn b64ish(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"./+=-_$:,".contains(&b))
}

pub fn password_hash(v: &str) -> HashVerdict {
    let v = v.trim();
    // "No password" markers: alone, or `!` before a hash (a locked Linux-style account).
    if v.is_empty() || matches!(v, "!" | "*" | "!!" | "x" | "*LK*" | "*NP*") {
        return HashVerdict::Skip;
    }
    if let Some(rest) = v.strip_prefix('!') {
        if matches!(password_hash(rest), HashVerdict::Hash | HashVerdict::WeakHash) {
            return HashVerdict::Skip;
        }
    }
    // MySQL's own `*` + 40 hex digits (mysql_native_password): unsalted.
    if v.len() == 41 && v.starts_with('*') && v.bytes().skip(1).all(|c| c.is_ascii_hexdigit()) {
        return HashVerdict::WeakHash;
    }
    // `{SSHA}…`, `{bcrypt}$2a$…` (LDAP, Spring): the scheme in braces, then the hash.
    if let Some(close) = v.strip_prefix('{').and_then(|r| r.find('}')) {
        let scheme = v.get(1..=close).unwrap_or_default().to_ascii_lowercase();
        let rest = v.get(close + 2..).unwrap_or_default();
        let known = ["ssha", "ssha256", "ssha512", "sha", "sha256", "sha512", "smd5", "md5", "crypt", "bcrypt",
            "pbkdf2", "pbkdf2-sha256", "pbkdf2-sha512", "argon2", "argon2id", "scrypt", "noop", "sha-256"];
        if known.contains(&scheme.as_str()) && scheme != "noop" && rest.len() >= 16 {
            return match password_hash(rest) {
                HashVerdict::Hash | HashVerdict::WeakHash => HashVerdict::Hash,
                _ if b64ish(rest) => HashVerdict::Hash,
                _ => HashVerdict::Plain,
            };
        }
    }
    let b = v.as_bytes();
    // bcrypt: $2a$10$ + 53 characters.
    if v.len() == 60
        && v.starts_with("$2")
        && matches!(b.get(2), Some(b'a' | b'b' | b'x' | b'y'))
        && b.get(3) == Some(&b'$')
        && b.get(4).is_some_and(u8::is_ascii_digit)
        && b.get(5).is_some_and(u8::is_ascii_digit)
        && b.get(6) == Some(&b'$')
        && v.get(7..).is_some_and(|r| r.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'/'))
    {
        return HashVerdict::Hash;
    }
    let prefixes = [
        "$argon2id$", "$argon2i$", "$argon2d$", "$scrypt$", "$7$", "$pbkdf2", "$5$", "$6$",
        "$1$", "$y$", "$gy$", "$sha1$", "$bcrypt-sha256$", "$apr1$",
        "pbkdf2_sha256$", "pbkdf2_sha1$", "bcrypt_sha256$", "bcrypt$", "argon2$", "scrypt$",
        "pbkdf2:sha256:", "pbkdf2:sha512:", "pbkdf2:sha1:", "scrypt:", "sha256$", "sha1$",
    ];
    let lower = v.to_ascii_lowercase();
    if prefixes.iter().any(|p| lower.starts_with(p)) && v.len() >= 20 && b64ish(v) {
        return HashVerdict::Hash;
    }
    if matches!(v.len(), 32 | 40 | 64 | 128) && v.bytes().all(|c| c.is_ascii_hexdigit()) {
        return HashVerdict::WeakHash;
    }
    HashVerdict::Plain
}

fn digits(v: &str) -> String {
    v.chars().filter(char::is_ascii_digit).collect()
}

/// A phone number: E.164 (`+` and 8–15 digits), a mainland China mobile number (`1[3-9]` + 9
/// digits, optionally `86` / `+86`), or a number written with separators like a phone number
/// (`(415) 555-2671`, `020-8888 6666`). Plain runs of digits other than Chinese mobile numbers
/// are not phone numbers here: order numbers, timestamps and long IDs look the same.
pub fn phone(v: &str) -> bool {
    let v = v.trim();
    if v.is_empty() || v.len() > 30 {
        return false;
    }
    if !v.chars().all(|c| c.is_ascii_digit() || " -.()+".contains(c)) {
        return false;
    }
    if v.chars().skip(1).any(|c| c == '+') {
        return false;
    }
    let d = digits(v);
    let cn = |d: &str| {
        d.len() == 11 && d.starts_with('1') && d.chars().nth(1).is_some_and(|c| ('3'..='9').contains(&c))
    };
    if v.starts_with('+') {
        return (8..=15).contains(&d.len());
    }
    if cn(&d) || (d.len() == 13 && d.starts_with("86") && cn(d.get(2..).unwrap_or_default())) {
        return true;
    }
    // Written with separators: groups of digits, not a date (`2026-12-14`) or a decimal.
    let groups: Vec<&str> = v.split(|c: char| " -.()".contains(c)).filter(|g| !g.is_empty()).collect();
    let dots = v.matches('.').count();
    let date = groups.len() == 3 && groups.first().is_some_and(|g| g.len() == 4) && groups.iter().skip(1).all(|g| g.len() <= 2);
    groups.len() >= 2 && dots != 1 && !date && (7..=15).contains(&d.len()) && groups.iter().all(|g| g.len() <= 8)
}

/// A phone number in a column already named like one (`phone`, `mobile`, `tel`, `手机`…):
/// anything [`phone`] takes, and also 9–15 plain digits, a leading 0 allowed (`4155552671`,
/// `07911123456`, `0412345678`). The column name already says it's a phone;
/// order numbers and the like are kept out by the name rules ([`pii_column`]).
/// A plain-digit value that reads as a Unix time between 2001 and 2100, in
/// seconds (10 digits) or milliseconds (13 digits).
pub fn timestamp_like(v: &str) -> bool {
    let v = v.trim();
    if !v.bytes().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let Ok(n) = v.parse::<u64>() else { return false };
    const FROM: u64 = 978_307_200; // 2001-01-01
    const TO: u64 = 4_102_444_800; // 2100-01-01
    match v.len() {
        10 => (FROM..TO).contains(&n),
        13 => (FROM * 1000..TO * 1000).contains(&n),
        _ => false,
    }
}

/// Ten digits shaped like a North American number: area code and exchange start with 2–9.
fn nanp(d: &str) -> bool {
    let b = d.as_bytes();
    b.len() == 10 && matches!(b.first(), Some(b'2'..=b'9')) && matches!(b.get(3), Some(b'2'..=b'9'))
}

/// Plain digits that read as something other than a phone number — a time stamp
/// that can't be a North American number (2033–2100 ones can; `pii_seen` drops a column holding
/// only those), a millisecond time stamp, `YYYYMMDD` plus a sequence, or a mostly-zero counter.
fn not_phone_digits(v: &str) -> bool {
    let v = v.trim();
    if v.is_empty() || !v.bytes().all(|c| c.is_ascii_digit()) {
        return false;
    }
    if timestamp_like(v) && !nanp(v) {
        return true;
    }
    if v.len() == 14 {
        let num = |a: usize, b: usize| v.get(a..b).and_then(|x| x.parse::<u32>().ok()).unwrap_or(0);
        if (2000..=2100).contains(&num(0, 4)) && (1..=12).contains(&num(4, 6)) && (1..=31).contains(&num(6, 8)) {
            return true;
        }
    }
    v.bytes().filter(|c| *c == b'0').count() + 3 >= v.len()
}

/// Whether the matching values of a phone-named column are all time stamps, so the
/// column holds times rather than phone numbers.
pub fn all_timestamps<'a>(values: impl IntoIterator<Item = &'a str>) -> bool {
    let mut any = false;
    for v in values {
        if !timestamp_like(v) {
            return false;
        }
        any = true;
    }
    any
}

pub fn phone_named(v: &str) -> bool {
    if not_phone_digits(v) {
        return false;
    }
    if phone(v) {
        return true;
    }
    let v = v.trim();
    if v.is_empty() || v.len() > 30 || !v.chars().all(|c| c.is_ascii_digit() || " -.()".contains(c)) {
        return false;
    }
    let d = digits(v);
    // A decimal or a run of one digit is no phone number.
    v.matches('.').count() != 1 && (9..=15).contains(&d.len()) && d.chars().any(|c| c != d.chars().next().unwrap_or('0'))
}

/// A Chinese resident ID number: 18 characters with a valid GB 11643 check character and a
/// plausible birth date, or a 15-digit old number with a valid date.
pub fn cn_id(v: &str) -> bool {
    let v = v.trim();
    let b = v.as_bytes();
    let date_ok = |y: u32, m: u32, d: u32| (1900..=2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d);
    let num = |s: Option<&str>| s.and_then(|x| x.parse::<u32>().ok());
    if b.len() == 18 {
        let (body, last) = b.split_at(17);
        if !body.iter().all(u8::is_ascii_digit) {
            return false;
        }
        const W: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
        let sum: u32 = body.iter().zip(W).map(|(c, w)| u32::from(c - b'0') * w).sum();
        let expect = b"10X98765432".get((sum % 11) as usize).copied();
        let last = last.first().map(u8::to_ascii_uppercase);
        let (Some(y), Some(m), Some(d)) = (num(v.get(6..10)), num(v.get(10..12)), num(v.get(12..14))) else {
            return false;
        };
        return expect.is_some() && expect == last && date_ok(y, m, d);
    }
    if b.len() == 15 && b.iter().all(u8::is_ascii_digit) {
        let (Some(y), Some(m), Some(d)) = (num(v.get(6..8)), num(v.get(8..10)), num(v.get(10..12))) else {
            return false;
        };
        return date_ok(1900 + y, m, d);
    }
    false
}

/// A US social security number written `ddd-dd-dddd`.
pub fn ssn(v: &str) -> bool {
    let b = v.trim().as_bytes();
    b.len() == 11
        && b.iter().enumerate().all(|(i, c)| if i == 3 || i == 6 { *c == b'-' } else { c.is_ascii_digit() })
}

/// A card number: 13–19 digits (spaces and `-` allowed) passing the Luhn check.
pub fn card(v: &str) -> bool {
    let v = v.trim();
    if !v.chars().all(|c| c.is_ascii_digit() || c == ' ' || c == '-') {
        return false;
    }
    let d: Vec<u32> = v.chars().filter_map(|c| c.to_digit(10)).collect();
    if !(13..=19).contains(&d.len()) || d.iter().all(|x| *x == 0) {
        return false;
    }
    let sum: u32 = d
        .iter()
        .rev()
        .enumerate()
        .map(|(i, x)| if i % 2 == 1 { let y = x * 2; if y > 9 { y - 9 } else { y } } else { *x })
        .sum();
    sum.is_multiple_of(10)
}

pub fn pii_value(kind: Pii, v: &str) -> bool {
    match kind {
        // Sampled only in columns named like a phone (see `pii_column`).
        Pii::Phone => phone_named(v),
        Pii::IdNumber => cn_id(v) || ssn(v),
        Pii::BankCard => card(v),
    }
}

/// Least matching values and share of the non-empty sample before a column is reported.
pub const PII_MIN_MATCHES: usize = 5;
pub const PII_MIN_SHARE: f64 = 0.6;

pub fn pii_reported(matched: usize, sampled: usize) -> bool {
    sampled > 0 && matched >= PII_MIN_MATCHES && matched as f64 / sampled as f64 >= PII_MIN_SHARE
}

/// How the database server is reached, from the address alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Reach {
    /// This computer.
    Local,
    /// A private network (LAN, Docker, VPN, cloud-internal).
    Private,
    /// Through an SSH tunnel: the address is seen from the SSH server.
    Tunnel,
    /// The internet.
    Public,
}

pub fn ip_reach(ip: IpAddr) -> Reach {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_loopback() || v4.is_unspecified() {
                Reach::Local
            } else if v4.is_private()
                || v4.is_link_local()
                || (o[0] == 100 && (64..128).contains(&o[1]))
            {
                Reach::Private
            } else {
                Reach::Public
            }
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ip_reach(IpAddr::V4(v4));
            }
            let s = v6.segments();
            if v6.is_loopback() || v6.is_unspecified() {
                Reach::Local
            } else if (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80 {
                Reach::Private
            } else {
                Reach::Public
            }
        }
    }
}

/// The reach of a host name or address without resolving it; `None` = a name to resolve.
pub fn host_reach(host: &str) -> Option<Reach> {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    if h.is_empty() || h == "localhost" || h.ends_with(".localhost") {
        return Some(Reach::Local);
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return Some(ip_reach(ip));
    }
    if h.starts_with('/') {
        // A Unix socket path.
        return Some(Reach::Local);
    }
    if !h.contains('.')
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h.ends_with(".lan")
        || h.ends_with(".home.arpa")
        || h == "host.docker.internal"
        || h.ends_with(".orb.local")
    {
        return Some(Reach::Private);
    }
    None
}

/// The reach of resolved addresses: public as soon as one is public, none = public (can't
/// tell: treated as unsafe).
pub fn resolved_reach(ips: &[IpAddr]) -> Reach {
    if ips.is_empty() {
        return Reach::Public;
    }
    let mut out = Reach::Local;
    for ip in ips {
        match ip_reach(*ip) {
            Reach::Public => return Reach::Public,
            Reach::Private => out = Reach::Private,
            _ => {}
        }
    }
    out
}

/// Common default passwords, compared with the connection's own saved password only. Never
/// used to try logging in.
const DEFAULT_PASSWORDS: &[&str] = &[
    "postgres", "password", "root", "123456", "12345678", "123456789", "1234", "admin",
    "mysql", "redis", "mongo", "mongodb", "changeme", "secret", "example", "test", "pass",
    "qwerty", "letmein", "password1", "passw0rd", "default", "toor", "supabase", "dbpassword",
];

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether the saved password is a well-known default or the user name itself.
pub fn default_password(password: &str, user: Option<&str>) -> bool {
    let p = Zeroizing::new(password.to_lowercase());
    let mut hit = false;
    for d in DEFAULT_PASSWORDS {
        hit |= ct_eq(p.as_bytes(), d.as_bytes());
    }
    if let Some(u) = user.filter(|u| !u.is_empty()) {
        hit |= ct_eq(p.as_bytes(), u.to_lowercase().as_bytes());
    }
    hit
}

/// A policy expression as `pg_get_expr` prints it, without outer brackets, spaces and the
/// casts it adds, and with Supabase's recommended `(select auth.uid())` wrapper undone.
fn norm_expr(e: &str) -> String {
    let mut s: String = e.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_lowercase();
    for cast in ["::text", "::name", "::uuid", "::boolean", "::bool", "::charactervarying", "::jsonb", "::json"] {
        s = s.replace(cast, "");
    }
    for f in ["uid", "role", "jwt", "email"] {
        for alias in [format!("as{f}"), String::new()] {
            s = s.replace(&format!("(selectauth.{f}(){alias})"), &format!("auth.{f}()"));
        }
    }
    // Extra parentheses around a call, as a cast leaves them: `((select auth.uid()))::text`.
    loop {
        let before = s.len();
        for f in ["uid", "role", "jwt", "email"] {
            s = s.replace(&format!("(auth.{f}())"), &format!("auth.{f}()"));
        }
        if s.len() == before {
            break;
        }
    }
    s = strip_outer(s);
    s
}

fn strip_outer(mut s: String) -> String {
    loop {
        let inner = s.strip_prefix('(').and_then(|r| r.strip_suffix(')'));
        match inner {
            Some(i) if balanced(i) => s = i.to_owned(),
            _ => break,
        }
    }
    s
}

fn balanced(s: &str) -> bool {
    let mut depth = 0i32;
    for c in s.chars() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

/// `true`, or a comparison of two equal constants (`1 = 1`, `'a'::text = 'a'::text`).
pub fn always_true(expr: &str) -> bool {
    let s = norm_expr(expr);
    // `x OR true`: true whatever x is.
    let ors = split_top(&s, "or");
    if ors.len() > 1 {
        return ors.iter().any(|p| always_true(p));
    }
    if matches!(s.as_str(), "true" | "'t'" | "'true'" | "notfalse" | "trueistrue") {
        return true;
    }
    if let Some((l, r)) = s.split_once('=') {
        let simple = |x: &str| {
            !x.is_empty()
                && !x.contains(['(', ')', '=', '<', '>', '!'])
                && (x.starts_with('\'') || x.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
        };
        return simple(l) && l == r;
    }
    false
}

/// Splits at a keyword (`or`, `and`) outside brackets and quotes. `s` is normalised (no spaces),
/// so the keyword must sit between `)` / `'` / a digit or `true`/`false` and `(` / a letter:
/// only cut where the neighbours can't be part of a name.
fn split_top(s: &str, kw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quote = false;
    let mut start = 0usize;
    let b = s.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        let c = b.get(i).copied().unwrap_or_default();
        match c {
            b'\'' => quote = !quote,
            b'(' if !quote => depth += 1,
            b')' if !quote => depth -= 1,
            _ => {}
        }
        if !quote && depth == 0 && i > 0 && s.get(i..).is_some_and(|r| r.starts_with(kw)) {
            let before = b.get(i - 1).copied().unwrap_or_default();
            let after = b.get(i + kw.len()).copied().unwrap_or_default();
            let left_end = before == b')' || before == b'\'' || s.get(..i).is_some_and(|l| l.ends_with("true") || l.ends_with("false") || l.ends_with("null"));
            let right_start = after == b'(' || after.is_ascii_alphabetic() || after == b'\'';
            if left_end && right_start {
                parts.push(s.get(start..i).unwrap_or_default().to_owned());
                start = i + kw.len();
                i = start;
                continue;
            }
        }
        i += 1;
    }
    parts.push(s.get(start..).unwrap_or_default().to_owned());
    parts.into_iter().map(strip_outer).collect()
}

/// "Signed in is enough" (on Supabase anyone can sign up): `auth.uid() IS NOT NULL`,
/// `(select auth.uid()) is not null`, `auth.role() = 'authenticated'`, `auth.jwt() IS NOT NULL`,
/// `auth.jwt() ->> 'role' = 'authenticated'`, written in any case, with or without casts.
pub fn signed_in_only(expr: &str) -> bool {
    let s = norm_expr(expr);
    let ands = split_top(&s, "and");
    if ands.len() > 1 {
        // `auth.uid() IS NOT NULL AND true`: every part is "signed in" or always true.
        return ands.iter().all(|p| signed_in_only(p) || always_true(p)) && ands.iter().any(|p| signed_in_only(p));
    }
    let atoms = [
        "auth.uid()isnotnull", "notauth.uid()isnull", "auth.jwt()isnotnull", "auth.email()isnotnull",
        "auth.role()='authenticated'", "'authenticated'=auth.role()",
        "auth.jwt()->>'role'='authenticated'", "(auth.jwt()->>'role')='authenticated'", "'authenticated'=(auth.jwt()->>'role')",
        "current_user='authenticated'", "'authenticated'=current_user",
        "current_setting('request.jwt.claim.role')='authenticated'", "current_setting('request.jwt.claim.role',true)='authenticated'",
    ];
    let s = strip_outer(s.replace("not(auth.uid()isnull)", "notauth.uid()isnull"));
    atoms.contains(&s.as_str())
}

/// The `role` claim of a JWT (`eyJ…​.eyJ…​.…`), or `None` when it isn't one.
pub fn jwt_claims(token: &str) -> Option<(String, Option<String>)> {
    let mut parts = token.split('.');
    let (h, p, s) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || !h.starts_with("eyJ") || !p.starts_with("eyJ") {
        return None;
    }
    if p.len() > 4096 || h.len() > 4096 || s.len() < 10 || s.len() > 4096 {
        return None;
    }
    let raw = data_encoding::BASE64URL_NOPAD
        .decode(p.trim_end_matches('=').as_bytes())
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    let role = v.get("role")?.as_str()?.to_owned();
    let r#ref = v.get("ref").and_then(|x| x.as_str()).map(str::to_owned);
    Some((role, r#ref))
}

/// JWT-shaped runs in a line: `(start, end)` byte offsets.
pub fn jwt_spans(line: &str) -> Vec<(usize, usize)> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let tok = |c: u8| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b'.';
    while let Some(off) = line.get(i..).and_then(|r| r.find("eyJ")) {
        let start = i + off;
        let mut end = start;
        while b.get(end).is_some_and(|c| tok(*c)) {
            end += 1;
        }
        // A sentence may end right after the key (`key: eyJ….`): drop dots at the end.
        while end > start && b.get(end - 1) == Some(&b'.') {
            end -= 1;
        }
        if end - start > 40 && line.get(start..end).is_some_and(|t| t.matches('.').count() == 2) {
            out.push((start, end));
        }
        i = end.max(start + 3);
    }
    out
}

/// Supabase's newer secret keys.
pub fn sb_secret(line: &str) -> bool {
    line.match_indices("sb_secret_").any(|(i, _)| {
        line.get(i + 10..)
            .is_some_and(|r| r.bytes().take_while(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-').count() >= 16)
    })
}

/// Prefixes that make a variable part of the browser bundle.
pub const PUBLIC_ENV_PREFIXES: &[&str] = &[
    "NEXT_PUBLIC_", "VITE_", "REACT_APP_", "PUBLIC_", "NUXT_PUBLIC_", "EXPO_PUBLIC_",
    "GATSBY_", "VUE_APP_", "NG_APP_", "STORYBOOK_",
];

pub fn public_env_name(name: &str) -> bool {
    PUBLIC_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// A public variable whose name says it is the service key (`NEXT_PUBLIC_SUPABASE_SERVICE_ROLE_KEY`).
pub fn public_secret_name(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    public_env_name(&u) && (u.contains("SERVICE_ROLE") || u.contains("SERVICE_KEY") || u.contains("SECRET_KEY") || u.contains("SUPABASE_SECRET"))
}

/// Where a project file ends up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Side {
    Frontend,
    Backend,
    Unsure,
}

/// The side of a file from its path (relative, `/`-separated) and its first lines.
/// `vite`: the project has a `vite.config.*` at its root.
pub fn file_side(rel: &str, head: &str, vite: bool) -> Side {
    let lower = rel.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('/').collect();
    let file = parts.last().copied().unwrap_or_default();
    let dirs = parts.get(..parts.len().saturating_sub(1)).unwrap_or_default();
    let has_dir = |d: &str| dirs.contains(&d);
    let ext = file.rsplit_once('.').map(|(_, e)| e).unwrap_or_default();
    // Directives first: they say it outright.
    let directive = |d: &str| {
        head.lines().take(5).any(|l| {
            let t = l.trim().trim_end_matches(';');
            t == format!("'{d}'") || t == format!("\"{d}\"")
        })
    };
    if directive("use server") || head.contains("'server-only'") || head.contains("\"server-only\"") {
        return Side::Backend;
    }
    if directive("use client") {
        return Side::Frontend;
    }
    let server_dirs = ["server", "api", "backend", "functions", "supabase", "lambda", "lambdas", "worker", "workers", "scripts", "migrations", "seeds", "prisma", "drizzle", "cron"];
    let server_file = file.contains(".server.")
        || file.starts_with("+server.")
        || file.starts_with("+page.server.")
        || file.starts_with("+layout.server.")
        || file.starts_with("route.")
        || file.starts_with("middleware.")
        || file.starts_with("server.")
        || file.ends_with(".config.js")
        || file.ends_with(".config.ts")
        || file.ends_with(".config.mjs")
        || file.ends_with(".config.cjs");
    if server_file || dirs.iter().any(|d| server_dirs.contains(d)) {
        return Side::Backend;
    }
    if has_dir("public") || has_dir("static") || ext == "html" || ext == "htm" {
        return Side::Frontend;
    }
    if matches!(ext, "vue" | "svelte" | "astro") {
        return Side::Frontend;
    }
    if dirs.first() == Some(&"pages") || (dirs.first() == Some(&"src") && dirs.get(1) == Some(&"pages")) {
        return Side::Frontend;
    }
    if vite && (dirs.first() == Some(&"src") || dirs.is_empty()) && matches!(ext, "js" | "jsx" | "ts" | "tsx" | "mjs") {
        return Side::Frontend;
    }
    if matches!(ext, "jsx" | "tsx") && (has_dir("components") || has_dir("hooks")) {
        return Side::Frontend;
    }
    Side::Unsure
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn column_words() {
        assert_eq!(words("passwordHash"), ["password", "hash"]);
        assert_eq!(words("user_pwd"), ["user", "pwd"]);
        assert_eq!(words("ID_Card_No"), ["id", "card", "no"]);
    }

    #[test]
    fn password_columns() {
        for (n, t) in [("password", "text"), ("passwd", "varchar(64)"), ("user_pwd", "character varying"),
            ("password_hash", "text"), ("encrypted_password", "character varying(255)"), ("hashedPassword", "TEXT"),
            ("登录密码", "varchar"), ("pass", "text")] {
            assert!(password_column(n, t), "{n}");
        }
        for (n, t) in [("password_changed_at", "timestamp"), ("password_reset_token", "text"),
            ("password_hint", "text"), ("password", "boolean"), ("pwd_length", "integer"), ("password_salt", "text"),
            ("passport_no", "text"), ("compass", "text"), ("password_set", "boolean"), ("password_updated_at", "text")] {
            assert!(!password_column(n, t), "{n}");
        }
    }

    #[test]
    fn hashes() {
        use HashVerdict::*;
        let cases = [
            ("$2b$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhWy", Hash),
            ("$2y$12$abcdefghijklmnopqrstuuJ8V7XGl5QyE7cQ9i.4qT1xq2l3m4n5o", Hash),
            ("$argon2id$v=19$m=65536,t=3,p=4$c29tZXNhbHQ$RdescudvJCsgt3ub+b+dWRWJTmaaJObG", Hash),
            ("pbkdf2_sha256$600000$abcdefgh$Xyz0123456789abcdefghijklmnopqrstuvwxyzABCD=", Hash),
            ("pbkdf2:sha256:600000$salt1234$0123456789abcdef0123456789abcdef", Hash),
            ("scrypt:32768:8:1$abcdefgh$0123456789abcdef0123456789abcdef", Hash),
            ("$6$rounds=5000$saltsalt$abcdefghijklmnopqrstuvwxyz0123456789", Hash),
            ("$scrypt$ln=16,r=8,p=1$c2FsdA$abcdefghijklmnop", Hash),
            ("5f4dcc3b5aa765d61d8327deb882cf99", WeakHash),
            ("e38ad214943daad1d64c102faec29de4afe9da3d", WeakHash),
            ("hunter2", Plain),
            ("P@ssw0rd!", Plain),
            ("$2b$10$short", Plain),
            ("", Skip),
            ("!", Skip),
            ("*LK*", Skip),
        ];
        for (v, want) in cases {
            assert_eq!(password_hash(v), want, "{v}");
        }
    }

    #[test]
    fn phones() {
        for v in ["13800138000", "+86 138 0013 8000", "+1 (415) 555-2671", "415-555-2671", "+447911123456", "8613800138000"] {
            assert!(phone(v), "{v}");
        }
        for v in ["P-10023", "SKU8812", "A1-BX", "12", "2024-01-01T00:00", "+1+2", "abc", "1234567890123456789"] {
            assert!(!phone(v), "{v}");
        }
    }

    /// Plain digits in a phone column: US, UK, Australian, Chinese, other numbers.
    #[test]
    fn phones_in_phone_columns() {
        for v in ["4155552671", "07911123456", "0412345678", "02012345678", "61412345678", "13800138000", "+61412345678", "415-555-2671", "(415) 555-2671", "020 7946 0958", "0049 30 123456"] {
            assert!(phone_named(v), "{v}");
            assert!(pii_value(Pii::Phone, v), "{v}");
        }
        for v in ["12345678", "1234567890123456", "0000000000", "1111111111", "12.5", "415555267a", "", "+1+2"] {
            assert!(!phone_named(v), "{v}");
        }
        // Without a phone-like name the strict rule stays: plain non-Chinese digits are not phones.
        assert!(!phone("4155552671") && !phone("07911123456") && !phone("0412345678"));
    }

    #[test]
    fn timestamps_and_device_numbers_are_not_phones() {
        // Names with a time / sequence / device word.
        for n in ["phone_ts", "phone_created", "phone_updated", "phone_epoch", "phone_ext", "tel_seq", "mobile_build",
            "mobile_device", "cellphone_imei", "phone_serial", "phoneCreated", "MobileDevice", "phone_updated_ts"] {
            assert_eq!(pii_column(n, "text"), None, "{n}");
        }
        // Real phone columns still are.
        for n in ["phone", "mobile_phone", "tel", "contact_tel", "cellphone", "phone_number", "work_phone"] {
            assert_eq!(pii_column(n, "varchar"), Some(Pii::Phone), "{n}");
        }
        // Values: Unix times in seconds / milliseconds, date plus sequence, counters.
        for v in ["1734567890", "1700000000000", "1734567890123", "0978307200", "20261214000123", "100000001", "1000000000", " 1734567890 "] {
            assert!(!phone_named(v), "{v}");
            assert!(!pii_value(Pii::Phone, v), "{v}");
        }
        assert!(timestamp_like("1734567890") && timestamp_like("1700000000000") && timestamp_like("2125551234"));
        assert!(!timestamp_like("4155552671") && !timestamp_like("0412345678") && !timestamp_like("415-555-2671") && !timestamp_like("17345678901"));
        // US (in and out of the time range), UK and Australian numbers still count.
        for v in ["4155552671", "2125551234", "3105550199", "6505551234", "+1 212 555 1234", "212-555-1234", "(312) 555-0100",
            "07911123456", "02079460958", "020 7946 0958", "+447911123456", "447911123456",
            "0412345678", "0298765432", "+61412345678", "61412345678", "13800138000", "8613800138000"] {
            assert!(phone_named(v), "{v}");
        }
        // A column of only 2033–2100 times (which look like US numbers one by one) is times;
        // a column of US numbers with some in that range is phones.
        assert!(all_timestamps(["2125551234", "2125559876", "3000000001"]));
        assert!(!all_timestamps(["2125551234", "4155552671", "3105550199"]));
        assert!(!all_timestamps(std::iter::empty::<&str>()));
    }

    #[test]
    fn ids_and_cards() {
        // Check characters computed with the GB 11643 weights.
        assert!(cn_id("11010519491231002X"));
        assert!(!cn_id("110105194912310029"));
        assert!(cn_id("440524198001010013"));
        assert!(!cn_id("440524188001010014")); // year 1880 is outside the plausible range
        assert!(!cn_id("440524198001010014"));
        assert!(!cn_id("123456789012345678"));
        assert!(cn_id("110105491231002"));
        assert!(ssn("123-45-6789"));
        assert!(!ssn("123456789"));
        assert!(card("4111 1111 1111 1111"));
        assert!(card("5500-0000-0000-0004"));
        assert!(!card("4111 1111 1111 1112"));
        assert!(!card("0000000000000000"));
        assert!(!card("12345"));
    }

    #[test]
    fn pii_names() {
        assert_eq!(pii_column("phone", "text"), Some(Pii::Phone));
        assert_eq!(pii_column("mobilePhone", "varchar"), Some(Pii::Phone));
        assert_eq!(pii_column("contact_tel", "varchar"), Some(Pii::Phone));
        assert_eq!(pii_column("手机号", "varchar"), Some(Pii::Phone));
        assert_eq!(pii_column("id_card", "varchar"), Some(Pii::IdNumber));
        assert_eq!(pii_column("身份证号", "varchar"), Some(Pii::IdNumber));
        assert_eq!(pii_column("ssn", "text"), Some(Pii::IdNumber));
        assert_eq!(pii_column("card_number", "varchar"), Some(Pii::BankCard));
        assert_eq!(pii_column("bank_card_no", "varchar"), Some(Pii::BankCard));
        assert_eq!(pii_column("phone_verified", "boolean"), None);
        assert_eq!(pii_column("telemetry", "text"), None);
        assert_eq!(pii_column("cardinality", "int"), None);
        assert_eq!(pii_column("id", "bigint"), None);
        assert_eq!(pii_column("panel", "text"), None);
    }

    #[test]
    fn pii_threshold() {
        assert!(!pii_reported(4, 4));
        assert!(pii_reported(5, 8));
        assert!(!pii_reported(50, 200));
        assert!(pii_reported(180, 200));
    }

    #[test]
    fn reach() {
        assert_eq!(host_reach("localhost"), Some(Reach::Local));
        assert_eq!(host_reach("127.0.0.1"), Some(Reach::Local));
        assert_eq!(host_reach("::1"), Some(Reach::Local));
        assert_eq!(host_reach("10.0.0.5"), Some(Reach::Private));
        assert_eq!(host_reach("172.20.1.1"), Some(Reach::Private));
        assert_eq!(host_reach("192.168.1.10"), Some(Reach::Private));
        assert_eq!(host_reach("100.100.1.1"), Some(Reach::Private));
        assert_eq!(host_reach("fd00::1"), Some(Reach::Private));
        assert_eq!(host_reach("db"), Some(Reach::Private));
        assert_eq!(host_reach("mysql.local"), Some(Reach::Private));
        assert_eq!(host_reach("8.8.8.8"), Some(Reach::Public));
        assert_eq!(host_reach("172.32.0.1"), Some(Reach::Public));
        assert_eq!(host_reach("db.abc.supabase.co"), None);
        assert_eq!(resolved_reach(&[]), Reach::Public);
        assert_eq!(resolved_reach(&["10.1.1.1".parse().unwrap()]), Reach::Private);
        assert_eq!(resolved_reach(&["10.1.1.1".parse().unwrap(), "1.1.1.1".parse().unwrap()]), Reach::Public);
    }

    #[test]
    fn defaults() {
        assert!(default_password("postgres", Some("app")));
        assert!(default_password("Password", None));
        assert!(default_password("shopuser", Some("shopuser")));
        assert!(!default_password("x8Kd!q2-Lm", Some("app")));
        assert!(!default_password("", None) || DEFAULT_PASSWORDS.contains(&""));
    }

    #[test]
    fn policy_expressions() {
        // A cast around the sub-select, as PostgreSQL stores it.
        assert!(signed_in_only("((( SELECT auth.uid() AS uid))::text IS NOT NULL)"));
        assert!(signed_in_only("(current_setting('request.jwt.claim.role'::text, true) = 'authenticated'::text)"));
        for e in ["true", "(true)", " ( TRUE ) ", "(1 = 1)", "('a'::text = 'a'::text)"] {
            assert!(always_true(e), "{e}");
        }
        for e in ["(auth.uid() = user_id)", "false", "(1 = 2)", "(id = id)", "(user_id = auth.uid()) OR true_flag"] {
            assert!(!always_true(e), "{e}");
        }
        // `x OR true`: true whatever x is; casts and case don't matter.
        for e in ["((current_user = 'anon'::name) OR true)", "(TRUE)", "('t'::boolean)", "((id > 0) OR (1 = 1))"] {
            assert!(always_true(e), "{e}");
        }
        assert!(!always_true("((id > 0) OR (user_id = auth.uid()))"));
        // Signed in is enough: as pg_get_expr prints the real ways people write it.
        for e in [
            "(auth.uid() IS NOT NULL)",
            "((auth.uid() IS NOT NULL))",
            "(( SELECT auth.uid() AS uid) IS NOT NULL)",
            "((SELECT auth.uid()) IS NOT NULL)",
            "(AUTH.UID() is not NULL)",
            "(auth.jwt() IS NOT NULL)",
            "(( SELECT auth.jwt() AS jwt) IS NOT NULL)",
            "(auth.role() = 'authenticated'::text)",
            "(( SELECT auth.role() AS role) = 'authenticated'::text)",
            "('authenticated'::text = auth.role())",
            "((auth.jwt() ->> 'role'::text) = 'authenticated'::text)",
            "((( SELECT auth.jwt() AS jwt) ->> 'role'::text) = 'authenticated'::text)",
            "(CURRENT_USER = 'authenticated'::name)",
            "(NOT (auth.uid() IS NULL))",
            "((auth.uid() IS NOT NULL) AND true)",
        ] {
            assert!(signed_in_only(e), "{e}");
        }
        for e in [
            "(auth.uid() = user_id)",
            "(( SELECT auth.uid() AS uid) = user_id)",
            "((auth.uid() IS NOT NULL) AND (auth.uid() = owner_id))",
            "(auth.role() = 'service_role'::text)",
            "(auth.uid() IS NULL)",
            "true",
        ] {
            assert!(!signed_in_only(e), "{e}");
        }
    }

    #[test]
    fn hashes_and_markers() {
        use HashVerdict::*;
        // LDAP / Spring schemes in braces are hashes.
        assert_eq!(password_hash("{SSHA}W6ph5Mm5Pz8GgiULbPgzG37mj9g="), Hash);
        assert_eq!(password_hash("{ssha512}W6ph5Mm5Pz8GgiULbPgzG37mj9gW6ph5Mm5Pz8GgiULbPgzG37mj9g="), Hash);
        assert_eq!(password_hash("{bcrypt}$2a$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhWy"), Hash);
        assert_eq!(password_hash("{pbkdf2}5d923b44a6d129f3ddf3e3c8d29412723dcbde72445e8ef6bf3b508fbf17fa4ed4d6b99ca763d8dc"), Hash);
        assert_eq!(password_hash("{noop}hunter2hunter2hunter2"), Plain, "Spring's {{noop}} is the plain password");
        assert_eq!(password_hash("{SSHA}x"), Plain);
        // `!` / `*` alone are markers; `!` + hash is a locked account; `!Passw0rd` is a password.
        assert_eq!(password_hash("!"), Skip);
        assert_eq!(password_hash("!!"), Skip);
        assert_eq!(password_hash("!$2b$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhWy"), Skip);
        assert_eq!(password_hash("!Passw0rd"), Plain);
        assert_eq!(password_hash("*secret123"), Plain);
        assert_eq!(password_hash("*6BB4837EB74329105EE4568DDA7DC67ED2CA2AD9"), WeakHash, "mysql_native_password");
    }

    #[test]
    fn password_column_names() {
        // About the password, not the password.
        for (n, t) in [("password_token", "text"), ("password_change_token", "text"), ("reset_password_token", "varchar"),
            ("password_expired", "char(1)"), ("password_expires_at", "text"), ("password_expires_in", "integer"),
            ("pwd_expire_date", "text"), ("password_count", "text"), ("pw_updated_at", "text"), ("password_status", "text")] {
            assert!(!password_column(n, t), "{n}");
        }
        for (n, t) in [("pw", "text"), ("user_pw", "varchar"), ("passwd", "text"), ("pwd", "text"), ("password_digest", "varchar"),
            ("encrypted_password", "text"), ("passwordHash", "text")] {
            assert!(password_column(n, t), "{n}");
        }
        for (n, t) in [("mobile_order_no", "text"), ("cell_tower_id", "bigint"), ("iphone_model", "text"), ("headphone_sku", "text"),
            ("phone_verified_at", "text"), ("phone_id", "bigint"), ("mobile_app_version", "text"), ("telegram", "text"), ("hotel", "text"),
            ("identity_provider", "text")] {
            assert_eq!(pii_column(n, t), None, "{n}");
        }
        for (n, t) in [("phone", "text"), ("mobile", "varchar"), ("tel", "bigint"), ("phone_number", "text"), ("contactPhone", "text"), ("手机号", "text")] {
            assert_eq!(pii_column(n, t), Some(Pii::Phone), "{n}");
        }
    }

    #[test]
    fn phone_values() {
        // Real formats: Chinese mobile numbers (with or without 86), E.164, numbers written with separators.
        for v in ["13800138000", "8613800138000", "+8613800138000", "+86 138-0013-8000", "+14155552671", "+44 7911 123456",
            "(415) 555-2671", "415-555-2671", "020-8888 6666", "415.555.2671"] {
            assert!(phone(v), "{v}");
        }
        // Not phone numbers: order numbers, timestamps, long IDs, dates, decimals, short numbers.
        for v in ["20261214000123", "1734567890123", "1734567890", "1234567", "98765432101", "2026-12-14", "2026.12.14",
            "12345.678", "1.5", "P-10023", "100000000001"] {
            assert!(!phone(v), "{v}");
        }
    }

    fn fake_jwt(role: &str) -> String {
        let enc = |s: &str| data_encoding::BASE64URL_NOPAD.encode(s.as_bytes());
        format!("{}.{}.{}", enc(r#"{"alg":"HS256","typ":"JWT"}"#), enc(&format!(r#"{{"iss":"supabase","ref":"abcd","role":"{role}","iat":1}}"#)), "c2lnbmF0dXJlc2lnbmF0dXJlc2ln")
    }

    #[test]
    fn jwts() {
        let t = fake_jwt("service_role");
        assert_eq!(jwt_claims(&t), Some(("service_role".into(), Some("abcd".into()))));
        assert_eq!(jwt_claims(&fake_jwt("anon")).unwrap().0, "anon");
        assert_eq!(jwt_claims("eyJhbGc.eyJ!!.sig"), None);
        assert_eq!(jwt_claims("not.a.jwt"), None);
        let line = format!("const key = \"{t}\"; // x");
        let spans = jwt_spans(&line);
        assert_eq!(spans.len(), 1);
        assert_eq!(line.get(spans[0].0..spans[0].1), Some(t.as_str()));
        assert!(jwt_spans("eyJeyJeyJ").is_empty());
        // A key at the end of a sentence (`key: eyJ….`).
        for line in [format!("// key: {t}."), format!("key {t}..."), format!("* `{t}`.")] {
            let spans = jwt_spans(&line);
            assert_eq!(spans.len(), 1, "{line}");
            assert_eq!(line.get(spans[0].0..spans[0].1), Some(t.as_str()));
        }
        assert!(sb_secret(concat!("KEY=sb", "_secret_abcdefghijklmnop1234")));
        assert!(!sb_secret("sb_secret_x"));
    }

    #[test]
    fn env_names() {
        assert!(public_secret_name("NEXT_PUBLIC_SUPABASE_SERVICE_ROLE_KEY"));
        assert!(public_secret_name("VITE_SERVICE_ROLE_KEY"));
        assert!(!public_secret_name("SUPABASE_SERVICE_ROLE_KEY"));
        assert!(!public_secret_name("NEXT_PUBLIC_SUPABASE_ANON_KEY"));
    }

    #[test]
    fn sides() {
        assert_eq!(file_side("src/App.tsx", "", true), Side::Frontend);
        assert_eq!(file_side("src/lib/supabase.ts", "", true), Side::Frontend);
        assert_eq!(file_side("server/admin.js", "", true), Side::Backend);
        assert_eq!(file_side("app/page.tsx", "'use client'\n", false), Side::Frontend);
        assert_eq!(file_side("app/actions.ts", "\"use server\";\n", false), Side::Backend);
        assert_eq!(file_side("app/api/users/route.ts", "", false), Side::Backend);
        assert_eq!(file_side("pages/index.tsx", "", false), Side::Frontend);
        assert_eq!(file_side("pages/api/admin.ts", "", false), Side::Backend);
        assert_eq!(file_side("supabase/functions/admin/index.ts", "", false), Side::Backend);
        assert_eq!(file_side("src/routes/+page.server.ts", "", false), Side::Backend);
        assert_eq!(file_side("src/routes/+page.svelte", "", false), Side::Frontend);
        assert_eq!(file_side("public/config.js", "", false), Side::Frontend);
        assert_eq!(file_side("lib/supabase.ts", "", false), Side::Unsure);
        assert_eq!(file_side("lib/admin.ts", "import 'server-only'\n", false), Side::Backend);
    }
}
