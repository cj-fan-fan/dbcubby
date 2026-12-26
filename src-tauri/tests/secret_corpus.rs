//! How many ordinary statements the password check (`store::secret`) takes
//! for holding one: every statement of the repository's SQL / MongoDB files (examples, test
//! fixtures, the Supabase stand-in), the statements quoted in the docs (inline code and code
//! blocks of `docs/*.md`, `README.md`), 54 ordinary ones written to test it and 14 that a corpus
//! of 268 had flagged before. Prints each one taken for a password, with the count; run with
//! `--nocapture` for the list. Fails when one of the "pure false positives" is taken again.

use db_client_lib::drivers::DbKind;
// The draft check (`store::secret::has_secret` since 1.17.0; the same call existed
// before it, so this file runs unchanged on an older commit for the numbers before).
use db_client_lib::store::open_tabs::holds_secret as has_secret;
use std::path::Path;

/// By every kind's rules (a doc doesn't say its dialect).
fn has_secret_any(text: &str) -> bool {
    [DbKind::Postgres, DbKind::Mysql, DbKind::Mongodb, DbKind::Redis].into_iter().any(|k| has_secret(k, text))
}

const P: DbKind = DbKind::Postgres;
const M: DbKind = DbKind::Mysql;
const S: DbKind = DbKind::Sqlite;
const G: DbKind = DbKind::Mongodb;
const R: DbKind = DbKind::Redis;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
}

/// Statements of a file, split simply (`;` and a line break).
fn statements(text: &str) -> Vec<String> {
    text.split(";\n").map(str::trim).filter(|s| !s.is_empty() && s.len() < 20_000).map(str::to_owned).collect()
}

/// What the docs quote that reads like a statement or a command: inline code and code blocks.
fn quoted_in_docs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block = false;
    let mut block = String::new();
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            if in_block {
                out.extend(statements(&block));
                block.clear();
            }
            in_block = !in_block;
            continue;
        }
        if in_block {
            block.push_str(line);
            block.push('\n');
            continue;
        }
        let mut rest = line;
        while let Some(a) = rest.find('`') {
            let after = &rest[a + 1..];
            let Some(b) = after.find('`') else { break };
            let code = &after[..b];
            if looks_like_a_statement(code) {
                out.push(code.to_owned());
            }
            rest = &after[b + 1..];
        }
    }
    out
}

fn looks_like_a_statement(code: &str) -> bool {
    let up = code.to_ascii_uppercase();
    code.len() >= 8
        && ["SELECT ", "INSERT ", "UPDATE ", "DELETE ", "ALTER ", "CREATE ", "DROP ", "GRANT ", "SET ", "AUTH ", "CONFIG ", "ACL ", "DB.", "MYSQL ", "PSQL ", "REDIS-CLI", "MONGOSH", "://", "PASSWORD", "IDENTIFIED", "TOKEN", "SECRET"]
            .iter()
            .any(|k| up.contains(k))
}

/// 54 ordinary statements that look a little like they hold a password.
fn ordinary_54() -> Vec<(&'static str, DbKind, &'static str)> {
    vec![
        ("trips", M, "SELECT passenger_name, author, compass FROM trips WHERE passenger_count > 2"),
        ("auth-tokens", P, "SELECT * FROM auth_tokens WHERE token = $1"),
        ("token-literal", P, "SELECT user_id FROM sessions WHERE token = 'a1b2c3d4'"),
        ("password-hash-null", P, "SELECT id FROM users WHERE password_hash IS NULL"),
        ("add-reset-token", M, "ALTER TABLE users ADD COLUMN password_reset_token varchar(64) NULL"),
        ("set-password-null", M, "UPDATE users SET password = NULL WHERE id = 7"),
        ("author-pass-word", M, "SELECT title FROM books WHERE author = 'Pass Word'"),
        ("oauth", P, "SELECT * FROM oauth WHERE provider = 'google'"),
        ("join-auth", P, "SELECT u.id FROM users u JOIN auth a ON a.user_id = u.id"),
        ("insert-auth", M, "INSERT INTO auth (user_id, method) VALUES (1, 'otp')"),
        ("passwords-table", M, "SELECT count(*) FROM passwords"),
        ("secrets-table", P, "CREATE TABLE secrets (id int primary key, secret text not null)"),
        ("token-count", P, "SELECT * FROM t WHERE token_count > 5 ORDER BY token_count DESC"),
        ("token-uuid", P, "UPDATE t SET token = gen_random_uuid() WHERE id = 3"),
        ("like-password", M, "SELECT * FROM logs WHERE message LIKE '%password%'"),
        ("label-password", M, "SELECT 'password' AS label, 1 AS n"),
        ("comment-reset", P, "-- reset the password for user 42\nUPDATE users SET must_change = true WHERE id = 42"),
        ("comment-token-expires", P, "-- the token expires in 1h\nSELECT now()"),
        ("comment-password-needs", P, "-- password needs to be rotated monthly\nSELECT 1"),
        ("comment-token-refresh", P, "-- token refresh logic lives in the app\nSELECT 1"),
        ("comment-auth-flow", M, "-- auth flow: see docs\nSELECT 1"),
        ("comment-secret-santa", M, "-- secret santa draw\nSELECT name FROM people ORDER BY rand()"),
        ("comment-passenger", M, "-- passengers per flight\nSELECT flight, count(*) FROM bookings GROUP BY flight"),
        ("token-column-select", P, "SELECT token, created_at FROM api_tokens ORDER BY created_at DESC LIMIT 20"),
        ("password-column-list", P, "SELECT id, email, password, created_at FROM users LIMIT 10"),
        ("where-password-eq-col", P, "SELECT * FROM a JOIN b ON a.password = b.password"),
        ("authority", M, "SELECT * FROM certificate_authority WHERE authority_name = 'root'"),
        ("auth-user-col", M, "SELECT auth_user, auth_host FROM proxies"),
        ("pg-hba", P, "SELECT type, database, user_name, auth_method FROM pg_hba_file_rules"),
        ("mysql-user", M, "SELECT user, host, plugin, authentication_string FROM mysql.user"),
        ("create-users", P, "CREATE TABLE users (id serial primary key, email text unique, password text, token text)"),
        ("cn-comment", M, "-- \u{67e5}\u{4e00}\u{4e0b}\u{6539}\u{5bc6}\u{7801}\u{7684}\u{7528}\u{6237}\nSELECT * FROM audit WHERE action = 'change_password'"),
        ("cn-comment-mima-col", M, "-- \u{5bc6}\u{7801}\u{5217}\u{4e0d}\u{8981}\u{5bfc}\u{51fa}\nSELECT id, name FROM users"),
        ("variable-token", M, "SET @token = (SELECT token FROM t LIMIT 1)"),
        ("pg-auth-col-eq", P, "SELECT * FROM logins WHERE auth = 'sso'"),
        ("mg-find-token", G, "db.sessions.find({token: tok})"),
        ("mg-find-token-lit", G, "db.sessions.find({token: \"abc123\"})"),
        ("mg-projection", G, "db.users.find({}, {password: 0, token: 0})"),
        ("mg-exists", G, "db.users.find({password: {$exists: true}})"),
        ("mg-author", G, "db.books.find({author: \"Pratchett\"}).sort({authorName: 1})"),
        ("mg-auth-collection", G, "db.auth.find({user: \"u\"})"),
        ("mg-set-var", G, "db.users.updateOne({_id: id}, {$set: {password: newHash}})"),
        ("mg-passengers", G, "db.passengers.aggregate([{$group: {_id: \"$flight\", n: {$sum: 1}}}])"),
        ("rd-get-token", R, "GET user:1:token"),
        ("rd-hget-password", R, "HGET user:1 password"),
        ("rd-hgetall-auth", R, "HGETALL auth:users"),
        ("rd-keys-token", R, "KEYS *token*"),
        ("rd-config-get", R, "CONFIG GET requirepass"),
        ("rd-set-passenger", R, "SET passenger:1 Alice"),
        ("rd-zadd-compass", R, "ZADD compass 1 north"),
        ("rd-set-session-token", R, "SET session:abc:token 9f8e7d"),
        ("rd-hset-author", R, "HSET book:1 author Pratchett"),
        ("rd-acl-whoami", R, "ACL WHOAMI"),
        ("rd-client-list", R, "CLIENT LIST"),
    ]
}

/// The 14 statements of a corpus of 268 that an earlier build of the check flagged, and why:
/// "real" holds a password, "value" a token or a hash, "plain" nothing (a pure false positive).
fn flagged_14() -> Vec<(&'static str, DbKind, &'static str)> {
    vec![
        ("plain", P, "SELECT count(*) FROM users WHERE encrypted_password = ''"),
        ("plain", P, "SELECT * FROM users WHERE password IS NULL OR password = ''"),
        ("value", P, "SELECT username FROM users WHERE token = 'f3a9c1'"),
        ("value", P, "SELECT * FROM personal_access_tokens WHERE token = '8c2b1e0d'"),
        ("value", P, "SELECT * FROM users WHERE reset_password_token = 'Zr8xQ1'"),
        ("value", P, "UPDATE users SET encrypted_password = '$2a$11$abcdefghijklmnopqrstuv' WHERE id = 1"),
        ("value", P, "SELECT * FROM users WHERE remember_token = 'q8w7e6'"),
        ("plain", P, "-- token cleanup job\nDELETE FROM api_tokens WHERE created_at < now() - interval '30 days'"),
        ("plain", P, "-- auth: migrate legacy users\nUPDATE users SET auth_provider = 'local' WHERE auth_provider IS NULL"),
        ("plain", P, "-- secret rotation done 2024-05\nSELECT 1"),
        ("value", G, "db.users.find({resetToken: \"Zr8xQ1\"})"),
        ("real", P, "CREATE ROLE authenticator LOGIN NOINHERIT PASSWORD 'authenticator-test'"),
        ("plain", P, "-- auth schema with auth.users\nSELECT * FROM auth.users"),
    ]
}

/// A statement as printed: what the rules take for a password replaced by `***` (some files hold
/// the test containers' passwords; none is printed).
fn shown(kinds: &[DbKind], s: &str) -> String {
    let mut t = s.to_owned();
    for h in db_client_lib::store::loose::find(s).hits {
        if let Some(v) = s.get(h.start..h.end).filter(|v| !v.is_empty()) {
            t = t.replace(v, "***");
        }
    }
    for &k in kinds {
        t = db_client_lib::store::redact::redact(k, &t).text;
    }
    t.chars().take(160).collect::<String>().replace('\n', " ")
}

const ALL: [DbKind; 4] = [DbKind::Postgres, DbKind::Mysql, DbKind::Mongodb, DbKind::Redis];

#[test]
fn ordinary_statements_taken_for_passwords() {
    // The repository's files.
    let files: [(&str, DbKind); 7] = [
        ("docker/supabase-pg/init.sql", P),
        ("examples/make-sample.sql", S),
        ("examples/mongodb/01-sample.js", G),
        ("examples/mysql/01-sample.sql", M),
        ("examples/postgres/01-sample.sql", P),
        ("src-tauri/src/novice/sample_extra.sql", S),
        ("src-tauri/tests/fixtures/mysqldump_8_4.sql", M),
    ];
    let mut total = 0;
    let mut flagged: Vec<String> = Vec::new();
    for (path, kind) in files {
        let text = std::fs::read_to_string(root().join(path)).unwrap();
        for s in statements(&text) {
            total += 1;
            if has_secret(kind, &s) {
                flagged.push(format!("{path}: {}", shown(&[kind], &s)));
            }
        }
    }
    let mut docs: Vec<std::path::PathBuf> = std::fs::read_dir(root().join("docs")).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "md")).collect();
    docs.push(root().join("README.md"));
    docs.sort();
    let mut quoted = 0;
    for doc in &docs {
        let Ok(text) = std::fs::read_to_string(doc) else { continue };
        for s in quoted_in_docs(&text) {
            quoted += 1;
            // A doc doesn't say its dialect: taken by every kind's rules, as a report's text is.
            if has_secret_any(&s) {
                flagged.push(format!("{}: {}", doc.file_name().unwrap().to_string_lossy(), shown(&ALL, &s)));
            }
        }
    }
    println!("CORPUS files: {total} statements; docs: {quoted} quoted; taken for passwords: {}", flagged.len());
    for f in &flagged {
        println!("  {f}");
    }
    let r54: Vec<&str> = ordinary_54().into_iter().filter(|(_, k, t)| has_secret(*k, t)).map(|(n, _, _)| n).collect();
    println!("ORDINARY 54: taken for passwords {}: {r54:?}", r54.len());
    let mut plain = Vec::new();
    for (why, kind, text) in flagged_14() {
        let got = has_secret(kind, text);
        println!("FLAGGED 14 [{why}] {}: {}", if got { "taken" } else { "kept" }, shown(&[kind], text));
        if got && why == "plain" {
            plain.push(text);
        }
    }
    if std::env::var_os("V117_CORPUS_BEFORE").is_some() {
        return;
    }
    // The pure false positives: none taken any more.
    assert!(plain.is_empty(), "{plain:?}");
    // Of the 54, only values (a token, a hash) and a value given by a variable's name are taken.
    assert_eq!(r54, ["token-literal", "mg-find-token-lit", "mg-set-var", "rd-set-session-token"]);
    // Of the repository's files: the passwords of the test containers and of the Supabase
    // stand-in, nothing else.
    let files: Vec<&String> = flagged.iter().filter(|f| !f.contains(".md: ")).collect();
    assert_eq!(files.len(), 3, "{files:#?}");
}

/// 1.17.0, a password set in a variable: the entries replaced besides what the rules take (a
/// statement setting a variable another statement of its connection uses where a password goes,
/// or on a connection where 1.16.0 hid one). Each file, each doc and each list above read as
/// one connection (more linking than any real one): none among the ordinary statements.
#[test]
fn ordinary_statements_linked_by_variables() {
    use db_client_lib::store::uservar;
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for (path, _) in [
        ("docker/supabase-pg/init.sql", P),
        ("examples/make-sample.sql", S),
        ("examples/mongodb/01-sample.js", G),
        ("examples/mysql/01-sample.sql", M),
        ("examples/postgres/01-sample.sql", P),
        ("src-tauri/src/novice/sample_extra.sql", S),
        ("src-tauri/tests/fixtures/mysqldump_8_4.sql", M),
    ] {
        groups.push((path.to_owned(), statements(&std::fs::read_to_string(root().join(path)).unwrap())));
    }
    let mut docs: Vec<std::path::PathBuf> = std::fs::read_dir(root().join("docs")).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "md")).collect();
    docs.push(root().join("README.md"));
    docs.sort();
    for doc in &docs {
        let Ok(text) = std::fs::read_to_string(doc) else { continue };
        groups.push((doc.file_name().unwrap().to_string_lossy().into_owned(), quoted_in_docs(&text)));
    }
    groups.push(("ordinary 54".into(), ordinary_54().into_iter().map(|(_, _, t)| t.to_owned()).collect()));
    groups.push(("flagged 14".into(), flagged_14().into_iter().map(|(_, _, t)| t.to_owned()).collect()));
    let (mut total, mut uses, mut linked, mut example) = (0, 0, Vec::new(), 0);
    for (name, texts) in &groups {
        total += texts.len();
        let by = uservar::uses_by_conn(texts.iter().map(|t| (name.as_str(), t.as_str())));
        let vars = by.get(name.as_str()).cloned().unwrap_or_default();
        uses += vars.len();
        for t in texts {
            if !has_secret_any(t) && uservar::sets_any(t, &vars) {
                // The changelog's and the glossary's own example of this rule (`SET @p = '…'`
                // beside `IDENTIFIED BY @p`): linked, as it should be.
                if ["CHANGELOG.md", "i18n-glossary.md"].contains(&name.as_str()) && uservar::assigned_vars(t) == ["p"] {
                    example += 1;
                    continue;
                }
                linked.push(format!("{name}: {}", shown(&ALL, t)));
            }
        }
    }
    println!("VARIABLES: the rule's own example in the docs: {example}");
    println!("VARIABLES: {total} statements in {} groups; variables used where a password goes: {uses}; replaced besides what the rules take: {}", groups.len(), linked.len());
    for l in &linked {
        println!("  {l}");
    }
    assert!(linked.is_empty(), "{linked:#?}");
}
