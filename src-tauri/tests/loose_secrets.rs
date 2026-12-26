//! Passwords typed in any form reach no file (1.17.0): the drafts of "reopen tabs"
//! (open_tabs.json), the query history (history.sqlite) and the Redis console's ↑ / ↓ history
//! (the web view keeps the lines `texts_with_secrets` says are free of one). Every text below
//! goes through all three. The password is the made-up word "hunter2" (never a real one).
//!
//! All or nothing: a text that may hold a password isn't kept at all (`NOT_KEPT` in the query
//! history); nothing is kept with a part hidden.
//!
//! Also: what must not count as a password (column names, placeholders, keys), unfinished
//! input ending in Chinese or an emoji, and a 512 KiB draft read in linear time.

use db_client_lib::commands::library::texts_with_secrets_by_rules as texts_with_secrets;
use db_client_lib::drivers::DbKind;
use db_client_lib::store::history::{History, NewEntry};
use db_client_lib::store::open_tabs::{holds_secret, OpenTabs, Put};
use db_client_lib::store::settings::Settings;
use db_client_lib::store::{loose, redact, secret};

mod secret_cases;

const M: DbKind = DbKind::Mysql;
const P: DbKind = DbKind::Postgres;
const S: DbKind = DbKind::Sqlite;
const R: DbKind = DbKind::Redis;
const G: DbKind = DbKind::Mongodb;

const PW: &str = "hunter2";

/// Passwords in every form found so far, statement by statement and kind by kind.
fn with_password() -> Vec<(&'static str, DbKind, &'static str)> {
    vec![
        // --- account statements ---
        ("sql.alter-user", M, "ALTER USER bob IDENTIFIED BY 'hunter2'"),
        ("sql.create-user", M, "CREATE USER 'a'@'%' IDENTIFIED BY 'hunter2'"),
        ("sql.create-user-dq", M, "CREATE USER u IDENTIFIED BY \"hunter2\""),
        ("sql.grant-identified", M, "GRANT ALL ON *.* TO 'a'@'%' IDENTIFIED BY 'hunter2'"),
        ("sql.set-password-for", M, "SET PASSWORD FOR 'a'@'%' = 'hunter2'"),
        ("sql.set-password-fn", M, "SET PASSWORD = PASSWORD('hunter2')"),
        ("sql.identified-with", M, "ALTER USER u IDENTIFIED WITH mysql_native_password BY 'hunter2'"),
        ("sql.identified-with-as", M, "CREATE USER u IDENTIFIED WITH caching_sha2_password AS 'hunter2'"),
        ("sql.replace", M, "ALTER USER u IDENTIFIED BY 'x1y2z3' REPLACE 'hunter2'"),
        ("sql.change-master", M, "CHANGE MASTER TO MASTER_PASSWORD = 'hunter2'"),
        ("sql.change-source", M, "CHANGE REPLICATION SOURCE TO SOURCE_USER='r', SOURCE_PASSWORD='hunter2'"),
        ("sql.start-replica", M, "START REPLICA USER='r' PASSWORD='hunter2'"),
        ("sql.create-server", M, "CREATE SERVER s FOREIGN DATA WRAPPER mysql OPTIONS (USER 'u', PASSWORD 'hunter2')"),
        ("sql.executable-comment", M, "/*!80000 ALTER USER u IDENTIFIED BY 'hunter2' */"),
        ("sql.second-statement", M, "SELECT 1; ALTER USER u IDENTIFIED BY 'hunter2';"),
        ("sql.wrong-quotes", M, "ALTER USER u IDENTIFIED BY \u{2018}hunter2\u{2019}"),
        ("sql.backslash", M, "ALTER USER u IDENTIFIED BY 'hun\\'ter2'"),
        ("sql.user-variable", M, "SET @p = 'hunter2';\nCREATE USER u IDENTIFIED BY @p"),
        ("sql.prepare", M, "PREPARE s FROM 'ALTER USER u IDENTIFIED BY ''hunter2''';"),
        ("sql.unquoted", M, "CREATE USER u IDENTIFIED BY hunter2"),
        ("pg.alter-role", P, "ALTER ROLE r WITH PASSWORD 'hunter2'"),
        ("pg.create-user", P, "CREATE USER u PASSWORD 'hunter2'"),
        ("pg.encrypted", P, "ALTER USER u WITH ENCRYPTED PASSWORD 'hunter2'"),
        ("pg.dollar", P, "CREATE ROLE r LOGIN PASSWORD $$hunter2$$"),
        ("pg.dollar-tag", P, "CREATE ROLE r LOGIN PASSWORD $t$hunter2$t$"),
        ("pg.e-string", P, "ALTER USER u PASSWORD E'hunter2'"),
        ("pg.unquoted", P, "ALTER ROLE r WITH PASSWORD hunter2"),
        ("pg.user-mapping", P, "CREATE USER MAPPING FOR u SERVER s OPTIONS (user 'x', password 'hunter2')"),
        ("pg.server-options", P, "CREATE SERVER s FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'h', dbname 'd', password 'hunter2')"),
        ("pg.do-block", P, "DO $$ BEGIN EXECUTE 'ALTER ROLE app PASSWORD ''hunter2'''; END $$;"),
        ("pg.do-block-format", P, "DO $$ BEGIN EXECUTE format('ALTER ROLE %I PASSWORD %L', 'app', 'hunter2'); END $$;"),
        ("pg.format", P, "SELECT format('ALTER ROLE app PASSWORD %L', 'hunter2')"),
        ("pg.function-body", P, "CREATE FUNCTION f() RETURNS void AS $body$ ALTER ROLE app PASSWORD 'hunter2' $body$ LANGUAGE sql"),
        ("pg.plpgsql-body", P, "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $f$\nBEGIN\n  ALTER ROLE app WITH PASSWORD 'hunter2';\nEND\n$f$"),
        ("pg.subscription", P, "CREATE SUBSCRIPTION s CONNECTION 'host=h password=hunter2 dbname=d' PUBLICATION p"),
        ("pg.dblink", P, "SELECT * FROM dblink('dbname=d password=hunter2', 'select 1') AS t(a int)"),
        ("pg.dblink-connect", P, "SELECT dblink_connect('c', 'host=h user=u password=hunter2')"),
        // --- commented out ---
        ("cm.line", M, "-- ALTER USER u IDENTIFIED BY 'hunter2'\nSELECT 1"),
        ("cm.block", P, "/* CREATE USER u PASSWORD 'hunter2' */ SELECT 1"),
        ("cm.hash", M, "# SET PASSWORD = 'hunter2'\nSELECT 1"),
        ("cm.nested", P, "/* outer /* ALTER USER u PASSWORD 'hunter2' */ */ SELECT 1"),
        ("cm.crlf", M, "-- ALTER USER u IDENTIFIED BY 'hunter2'\r\nSELECT 1"),
        ("cm.sqlite", S, "-- ALTER USER u PASSWORD 'hunter2'\nSELECT 1"),
        // --- connection strings, anywhere ---
        ("url.pg-comment", P, "-- postgres://u:hunter2@h/db\nSELECT 1"),
        ("url.pg-string", P, "SELECT 'postgresql://u:hunter2@h:5432/db'"),
        ("url.mysql-comment", M, "-- mysql://root:hunter2@10.0.0.1:3306/shop\nSELECT 1"),
        ("url.at-in-password", P, "-- postgres://u:hun@ter2@h/db\nSELECT 1"),
        ("url.slash-in-password", P, "-- postgres://u:hun/ter2@h/db\nSELECT 1"),
        ("url.query-param-pg", P, "-- postgresql://h/db?user=u&password=hunter2\nSELECT 1"),
        ("url.query-param-first", P, "-- postgresql://h/db?password=hunter2\nSELECT 1"),
        ("url.jdbc-mysql", M, "-- jdbc:mysql://h:3306/db?user=root&password=hunter2\nSELECT 1"),
        ("url.jdbc-pg", P, "-- jdbc:postgresql://h/db?user=u&password=hunter2&ssl=true\nSELECT 1"),
        ("cs.libpq-quoted", P, "-- psql \"host=h user=u password=hunter2\"\nSELECT 1"),
        ("cs.libpq-bare", P, "-- host=h user=u password=hunter2 dbname=d\nSELECT 1"),
        ("cs.libpq-single-quoted", P, "-- host=h password='hunter2'\nSELECT 1"),
        ("cs.ado", M, "-- Server=h;Database=d;Uid=u;Pwd=hunter2;\nSELECT 1"),
        ("cs.ado-password", M, "-- Server=h;Database=d;User Id=u;Password=hunter2;\nSELECT 1"),
        ("cli.pgpassword", P, "-- PGPASSWORD=hunter2 psql -h h -U u d\nSELECT 1"),
        ("cli.mysql-p", M, "-- mysql -h h -u root -phunter2\nSELECT 1"),
        ("cli.mysql-p-quoted", M, "-- mysqldump -u root -p'hunter2' shop\nSELECT 1"),
        ("cli.mysql-pwd-env", M, "-- MYSQL_PWD=hunter2 mysql -h h\nSELECT 1"),
        ("cli.mysql-password-flag", M, "-- mysql --password=hunter2 -h h\nSELECT 1"),
        ("cli.mysql-password-space", M, "-- mariadb --password hunter2 -h h\nSELECT 1"),
        ("cli.rediscli-auth-env", R, "REDISCLI_AUTH=hunter2 redis-cli"),
        ("prose.password-colon", M, "-- password: hunter2\nSELECT 1"),
        ("prose.password-is", P, "-- the password is hunter2\nSELECT 1"),
        ("prose.secret", P, "-- api_key = hunter2\nSELECT 1"),
        ("prose.token", P, "-- token: hunter2\nSELECT 1"),
        ("prose.chinese", P, "-- \u{5bc6}\u{7801}\u{ff1a}hunter2\nSELECT 1"),
        ("prose.chinese-is", M, "-- \u{6d4b}\u{8bd5}\u{5e93}\u{5bc6}\u{7801}\u{662f} hunter2\nSELECT 1"),
        ("json.key", P, "SELECT '{\"password\": \"hunter2\"}'::jsonb"),
        ("sql.update-password", P, "UPDATE users SET password = 'hunter2' WHERE id = 1"),
        ("sql.kv-insert", P, "INSERT INTO settings (k, v) VALUES ('password', 'hunter2')"),
        // --- Redis ---
        ("rd.auth", R, "AUTH hunter2"),
        ("rd.auth-user", R, "AUTH default hunter2"),
        ("rd.auth-lower", R, "  auth hunter2"),
        ("rd.auth-quoted", R, "\"AUTH\" \"hunter2\""),
        ("rd.auth-user-quoted", R, "AUTH \"u\" \"hunter2\""),
        ("rd.hello", R, "HELLO 3 AUTH default hunter2"),
        ("rd.hello-setname", R, "HELLO 3 AUTH default hunter2 SETNAME x"),
        ("rd.migrate", R, "MIGRATE h 6379 k 0 5000 AUTH hunter2"),
        ("rd.migrate-auth2", R, "MIGRATE h 6379 \"\" 0 5000 AUTH2 u hunter2 KEYS a b"),
        ("rd.acl", R, "ACL SETUSER u on >hunter2 ~* +@all"),
        ("rd.acl-reset", R, "ACL SETUSER default resetpass >hunter2"),
        ("rd.acl-remove", R, "ACL SETUSER u <hunter2"),
        ("rd.config", R, "CONFIG SET requirepass hunter2"),
        ("rd.config-masterauth", R, "CONFIG SET masterauth hunter2"),
        ("rd.config-pair", R, "CONFIG SET maxmemory 1gb requirepass hunter2"),
        ("rd.config-primaryauth", R, "CONFIG SET primaryauth hunter2"),
        ("rd.sentinel", R, "SENTINEL SET m auth-pass hunter2"),
        ("rd.sentinel-config", R, "SENTINEL CONFIG SET sentinel-pass hunter2"),
        ("rd.url", R, "SET k redis://:hunter2@h:6379"),
        ("rd.second-line", R, "GET a\nAUTH hunter2"),
        ("rd.eval", R, "EVAL \"return redis.call('AUTH','hunter2')\" 0"),
        ("rd.cli-a", R, "redis-cli -a hunter2 -h h"),
        ("rd.hset-password", R, "HSET user:1 password hunter2"),
        // --- MongoDB ---
        ("mg.create-user", G, "db.createUser({user:\"u\", pwd:\"hunter2\", roles:[]})"),
        ("mg.create-user-quoted-key", G, "db.createUser({user:'u', \"pwd\": 'hunter2', roles:[]})"),
        ("mg.auth", G, "db.auth(\"u\", \"hunter2\")"),
        ("mg.auth-object", G, "db.getSiblingDB(\"admin\").auth({user:\"u\", pwd:\"hunter2\"})"),
        ("mg.change", G, "db.changeUserPassword(\"u\", \"hunter2\")"),
        ("mg.change-name", G, "db.changeUserPassword(name, \"hunter2\")"),
        ("mg.update-user", G, "db.updateUser(\"u\", {pwd:\"hunter2\"})"),
        ("mg.run-command", G, "db.runCommand({createUser:\"u\", pwd:\"hunter2\", roles:[]})"),
        ("mg.admin-command", G, "db.adminCommand({updateUser:\"u\", pwd:\"hunter2\"})"),
        ("mg.template", G, "db.createUser({user:\"u\", pwd:`hunter2`, roles:[]})"),
        ("mg.url-comment", G, "// mongodb://u:hunter2@h:27017\ndb.c.find()"),
        ("mg.srv", G, "// mongodb+srv://u:hunter2@cluster0.x.mongodb.net/\ndb.c.find()"),
        ("mg.connect", G, "connect(\"mongodb://u:hunter2@h/db\")"),
        ("mg.block-comment", G, "/* db.auth(\"u\", \"hunter2\") */ db.c.find()"),
        ("mg.mongosh", G, "// mongosh \"mongodb://h\" -u u -p hunter2\ndb.c.find()"),
        ("mg.insert-password", G, "db.users.insertOne({name: 'a', password: 'hunter2'})"),
    ]
}

/// Ordinary statements and commands: none of them may count as holding a password.
fn without_password() -> Vec<(&'static str, DbKind, &'static str)> {
    vec![
        ("select-hash", P, "SELECT password_hash FROM users"),
        ("select-password", P, "SELECT password FROM users"),
        ("select-list", M, "SELECT id, password, email FROM users WHERE id = 1"),
        ("select-alias", P, "SELECT u.password AS pw, u.token AS t FROM users u ORDER BY token DESC"),
        ("create-table", M, "CREATE TABLE users (id int, password varchar(255) NOT NULL, token text, api_key char(40) DEFAULT NULL)"),
        ("create-table-pg", P, "CREATE TABLE sessions (token uuid PRIMARY KEY, secret bytea, auth jsonb)"),
        ("alter-expire", M, "ALTER USER u PASSWORD EXPIRE"),
        ("alter-history", M, "ALTER USER u PASSWORD HISTORY 5 PASSWORD REUSE INTERVAL 365 DAY"),
        ("alter-require", M, "ALTER USER u PASSWORD REQUIRE CURRENT OPTIONAL"),
        ("identified-with-only", M, "ALTER USER u IDENTIFIED WITH caching_sha2_password"),
        ("identified-random", M, "CREATE USER u IDENTIFIED BY RANDOM PASSWORD"),
        ("like-password", M, "SHOW VARIABLES LIKE '%password%'"),
        ("validate-password", M, "SET GLOBAL validate_password.length = 12"),
        ("password-encryption", P, "SET password_encryption = 'scram-sha-256'"),
        ("join-token", P, "MERGE INTO a USING b s ON s.token = a.token WHEN MATCHED THEN UPDATE SET token = s.token"),
        ("upsert", P, "INSERT INTO users (id, password) VALUES ($1, $2) ON CONFLICT (id) DO UPDATE SET password = excluded.password"),
        ("placeholder-dollar", P, "SELECT * FROM users WHERE token = $1"),
        ("placeholder-q", M, "UPDATE users SET password = ? WHERE id = ?"),
        ("placeholder-named", P, "UPDATE users SET password = :password WHERE id = :id"),
        ("crypt-column", P, "SELECT crypt(password, gen_salt('bf')) FROM users"),
        ("grant-auth", P, "GRANT SELECT ON auth.users TO app"),
        ("is-null", P, "SELECT * FROM users WHERE password IS NULL OR token IS NOT NULL"),
        ("comment-on", P, "COMMENT ON COLUMN users.password IS 'bcrypt hash'"),
        ("cast", P, "SELECT token::text FROM sessions"),
        ("drop-column", M, "ALTER TABLE users DROP COLUMN password"),
        ("rename-column", P, "ALTER TABLE users RENAME COLUMN password TO password_hash"),
        ("set-null", P, "UPDATE users SET password = NULL, token = DEFAULT WHERE id = 2"),
        ("bool", P, "SELECT * FROM t WHERE secret = true"),
        ("url-no-password", P, "SELECT 'postgres://u@h/db', 'http://example.com/a:b'"),
        ("pg-authid", P, "SELECT rolname, rolpassword FROM pg_authid"),
        ("mysql-user", M, "SELECT user, host, authentication_string, plugin FROM mysql.user"),
        ("psql-port", P, "-- psql -h h -p 5432 -U u d\nSELECT 1"),
        ("mysql-prompt", M, "-- mysql -h h -u root -p\nSELECT 1"),
        ("minus", M, "SELECT total -price FROM t"),
        ("chinese-prose", P, "-- \u{5bc6}\u{7801}\u{9519}\u{8bef}\u{65f6}\u{91cd}\u{8bd5}\nSELECT 1"),
        ("bypass", P, "-- bypass the cache\nSELECT 1"),
        // MongoDB
        ("mg-projection", G, "db.users.find({}, {password: 0, token: 1})"),
        ("mg-exists", G, "db.users.find({password: {$exists: true}})"),
        ("mg-prompt", G, "db.createUser({user: \"u\", pwd: passwordPrompt(), roles: []})"),
        ("mg-unset", G, "db.users.updateMany({}, {$unset: {password: \"\"}})"),
        ("mg-index", G, "db.sessions.createIndex({token: 1}, {unique: true})"),
        ("mg-url", G, "db.c.find({ url: 'mongodb://h:27017' })"),
        // Redis
        ("rd-get-key", R, "GET token:123"),
        ("rd-keys", R, "KEYS auth:*"),
        ("rd-config-get", R, "CONFIG GET requirepass"),
        ("rd-hget", R, "HGET user:1 password"),
        ("rd-del", R, "DEL session:token"),
        ("rd-acl", R, "ACL WHOAMI"),
        ("rd-subscribe", R, "SUBSCRIBE auth-events"),
        ("rd-scan", R, "SCAN 0 MATCH token:* COUNT 100"),
        ("rd-hello", R, "HELLO 3"),
        // Prose after a password word, empty strings, NULL.
        ("string-ends-in-password", M, "SELECT * FROM notes WHERE body = 'my password' AND id = 5"),
        ("string-ends-in-token", P, "SELECT * FROM keys WHERE kind = 'api token' AND id = 5"),
        ("comment-token-expires", P, "-- the token expires in 1h\nSELECT now()"),
        ("comment-password-needs", P, "-- password needs to be rotated monthly\nSELECT 1"),
        ("comment-auth-flow", M, "-- auth flow: see docs\nSELECT 1"),
        ("comment-secret-santa", M, "-- secret santa draw\nSELECT name FROM people ORDER BY rand()"),
        ("comment-token-cleanup", P, "-- token cleanup job\nDELETE FROM api_tokens WHERE created_at < now() - interval '30 days'"),
        ("comment-auth-migrate", P, "-- auth: migrate legacy users\nUPDATE users SET auth_provider = 'local' WHERE auth_provider IS NULL"),
        ("comment-secret-rotation", P, "-- secret rotation done 2024-05\nSELECT 1"),
        ("comment-auth-schema", P, "-- auth schema with auth.users\nSELECT * FROM auth.users LIMIT 5"),
        ("empty-encrypted", P, "SELECT count(*) FROM users WHERE encrypted_password = ''"),
        ("empty-or-null", M, "SELECT * FROM users WHERE password IS NULL OR password = ''"),
        ("identified-empty", M, "ALTER USER u IDENTIFIED BY ''"),
        ("auth-sso", P, "SELECT * FROM logins WHERE auth = 'sso'"),
        ("mg-token-variable", G, "db.sessions.find({token: tok})"),
        ("token-none", M, "UPDATE t SET token = 'none' WHERE id = 1"),
        ("secret-colon-prose", P, "-- secret: rotate quarterly\nSELECT 1"),
        ("json-path-read", M, "SELECT JSON_EXTRACT(v, '$.smtp.password') IS NOT NULL FROM cfg"),
    ]
}

/// What these rules take for a password although it isn't one (they would rather): kept here
/// so the report says what it costs. Not kept in the history, nor as a draft.
fn hidden_though_harmless() -> Vec<(&'static str, DbKind, &'static str)> {
    vec![
        ("where-token-literal", P, "SELECT * FROM sessions WHERE token = 'abc123'"),
        ("set-from-variable", G, "db.users.updateOne({_id: id}, {$set: {password: newPass}})"),
        ("bcrypt-literal", P, "UPDATE users SET password = '$2b$12$abcdefghijk' WHERE id = 3"),
    ]
}

fn entry(kind: DbKind, statement: &str) -> NewEntry {
    NewEntry {
        conn_id: "c1".into(),
        conn_name: "v117".into(),
        kind,
        database: None,
        statement: statement.into(),
        executed_at: db_client_lib::store::history::now_ms(),
        elapsed_ms: 1.0,
        rows: None,
        has_more: false,
        affected: None,
        error: None,
    }
}

fn temp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("v117_loose_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The bytes of every file in `dir` hold the word nowhere (the SQLite file, its WAL too).
fn files_without(dir: &std::path::Path, word: &str) -> Vec<String> {
    let mut found = Vec::new();
    for f in std::fs::read_dir(dir).unwrap().flatten() {
        if let Ok(bytes) = std::fs::read(f.path()) {
            if bytes.windows(word.len()).any(|w| w == word.as_bytes()) {
                found.push(f.file_name().to_string_lossy().into_owned());
            }
        }
    }
    found
}

#[test]
fn drafts_with_a_password_are_not_kept() {
    let mut missed = Vec::new();
    for (name, kind, text) in with_password() {
        if !holds_secret(kind, text) {
            missed.push(name);
        }
    }
    assert!(missed.is_empty(), "kept as drafts: {missed:?}");
    // End to end: open_tabs.json holds none of them.
    let dir = temp("tabs");
    let tabs = OpenTabs::new(&dir);
    let _ = tabs.load();
    let list: Vec<_> = with_password()
        .iter()
        .map(|(_, k, t)| serde_json::json!({ "kind": "query", "connId": "c1", "dbKind": k, "text": t }))
        .collect();
    tabs.put(Put { active: Some(0), tabs: list, now: false });
    tabs.write_now(true);
    let file = std::fs::read_to_string(dir.join("open_tabs.json")).unwrap();
    assert!(!file.contains(PW), "open_tabs.json holds the password");
    assert!(!file.contains("hun@ter2") && !file.contains("hun/ter2") && !file.contains("ter2"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_query_history_keeps_no_password() {
    let dir = temp("history");
    let h = History::open(&dir, Settings::load(&dir)).unwrap();
    for (name, kind, text) in with_password() {
        let id = h.insert(entry(kind, text)).unwrap();
        let got = h.list(&Default::default()).unwrap().into_iter().find(|e| e.id == id).unwrap();
        // Recorded (it ran), but none of the statement: no `***` version of it.
        assert_eq!(got.statement, secret::NOT_KEPT, "{name}");
    }
    drop(h);
    assert_eq!(files_without(&dir, "ter2"), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_redis_console_keeps_no_line_with_a_password() {
    // The console asks for its kind, Redis, whatever the text is.
    let texts: Vec<String> = with_password().iter().map(|(_, _, t)| t.to_string()).collect();
    let got = texts_with_secrets(R, texts.clone());
    let missed: Vec<_> = with_password().iter().zip(&got).filter(|(_, s)| !**s).map(|((n, _, _), _)| *n).collect();
    assert!(missed.is_empty(), "kept in the Redis console's history: {missed:?}");
    // And for every other kind too (the remembered placeholder values ask as PostgreSQL).
    for k in [M, P, S, G] {
        assert!(texts_with_secrets(k, texts.clone()).iter().all(|s| *s), "{k:?}");
    }
}

#[test]
fn ordinary_statements_are_kept_as_they_are() {
    let dir = temp("plain");
    let h = History::open(&dir, Settings::load(&dir)).unwrap();
    let mut wrong = Vec::new();
    for (name, kind, text) in without_password() {
        let draft = holds_secret(kind, text);
        let console = texts_with_secrets(kind, vec![text.into()])[0];
        let id = h.insert(entry(kind, text)).unwrap();
        let stored = h.list(&Default::default()).unwrap().into_iter().find(|e| e.id == id).map(|e| e.statement);
        if draft || console || stored.as_deref() != Some(text) {
            wrong.push((name, draft, console, stored));
        }
    }
    assert!(wrong.is_empty(), "taken for passwords: {wrong:#?}");
    for (name, kind, text) in hidden_though_harmless() {
        assert!(holds_secret(kind, text), "{name}");
    }
    // Closed first: Windows doesn't remove a file that is open.
    drop(h);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A string ending in a password word (`'my password'`) is a string, not the word and a value
/// after it: kept as typed (before 1.17.0, the draft and the history entry were dropped). A
/// string right after the word with nothing between (`password'x'`,
/// valid MySQL and PostgreSQL) is still found, by each kind's own rules.
#[test]
fn a_string_ending_in_a_password_word_is_kept() {
    let dir = temp("known");
    let h = History::open(&dir, Settings::load(&dir)).unwrap();
    for (kind, text) in [
        (M, "SELECT * FROM notes WHERE body = 'my password' AND id = 5"),
        (P, "SELECT * FROM keys WHERE kind = 'api token' AND id = 5"),
        (P, "UPDATE t SET note = '旧的 secret' WHERE id = 1 -- 备注😀"),
        (M, "SELECT JSON_EXTRACT(v, '$.smtp.password') IS NOT NULL FROM cfg"),
    ] {
        assert!(!holds_secret(kind, text), "{text}: the draft is kept");
        let id = h.insert(entry(kind, text)).unwrap();
        let got = h.list(&Default::default()).unwrap().into_iter().find(|e| e.id == id).map(|e| e.statement);
        assert_eq!(got.as_deref(), Some(text));
    }
    // What the rule is there for: nothing between the word and the quote, still found.
    for (kind, text) in [(M, "ALTER USER u IDENTIFIED BY'hunter2'"), (P, "ALTER ROLE u PASSWORD'hunter2'"), (M, "SET password'hunter2'")] {
        assert!(holds_secret(kind, text), "{text}");
        let id = h.insert(entry(kind, text)).unwrap();
        let st = h.list(&Default::default()).unwrap().into_iter().find(|e| e.id == id).map(|e| e.statement);
        assert_eq!(st.as_deref(), Some(secret::NOT_KEPT), "{text}");
    }
    drop(h);
    assert_eq!(files_without(&dir, "hunter2"), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn placeholder_values_that_may_be_passwords_are_hidden() {
    let dir = temp("params");
    let h = History::open(&dir, Settings::load(&dir)).unwrap();
    let params = |name: &str, value: &str| serde_json::json!([{ "name": name, "type": "text", "value": value }, { "name": "id", "type": "number", "value": "7" }]);
    for (stmt, p) in [
        ("UPDATE users SET pw = :password WHERE id = :id", params("password", PW)),
        ("ALTER USER u IDENTIFIED BY ? -- ?", params("1", PW)),
        ("SELECT * FROM t WHERE note = :note AND id = :id", params("note", "postgres://u:hunter2@h/d")),
        ("SELECT * FROM t WHERE note = :note AND id = :id", params("note", "password=hunter2")),
    ] {
        let id = h.insert_full(entry(P, stmt), None, Some(p)).unwrap();
        let got = h.list(&Default::default()).unwrap().into_iter().find(|e| e.id == id).unwrap();
        let shown = got.params.unwrap().to_string();
        assert!(!shown.contains("ter2") && shown.contains(redact::MASK), "{stmt}: {shown}");
    }
    // An ordinary value stays.
    let id = h.insert_full(entry(P, "SELECT * FROM t WHERE id = :id"), None, Some(serde_json::json!([{ "name": "id", "type": "number", "value": "7" }]))).unwrap();
    let got = h.list(&Default::default()).unwrap().into_iter().find(|e| e.id == id).unwrap();
    assert_eq!(got.params.unwrap()[0]["value"], "7");
    drop(h);
    assert_eq!(files_without(&dir, "ter2"), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The server's message about a statement that may hold a password isn't kept; others are, as
/// the server wrote them (its own words aren't read by the password rules), without what they
/// repeat of the input and without `user:password@` / `password=` of connection strings.
#[test]
fn an_error_quoting_the_password_is_scrubbed() {
    let dir = temp("errors");
    let h = History::open(&dir, Settings::load(&dir)).unwrap();
    for (kind, stmt, error, kept) in [
        (P, "ALTER ROLE x WITH PASSWORD hunter2", "syntax error at or near \"hunter2\"", secret::NOT_KEPT),
        (M, "ALTER USR x IDENTIFIED BY 'hunter2'", "You have an error in your SQL syntax; check the manual near 'USR x IDENTIFIED BY 'hunter2'' at line 1", secret::NOT_KEPT),
        (M, "CREATE USER x IDENTIFIED BY hunter2", "You have an error in your SQL syntax near 'hunter2' at line 1", secret::NOT_KEPT),
        (R, "CONFIG SETT requirepass hunter2", "ERR unknown subcommand 'SETT'. Try CONFIG HELP.", secret::NOT_KEPT),
        (R, "AUTH default hunter2 x", "ERR syntax error near 'hunter2'", secret::NOT_KEPT),
        // Mistyped keywords: the statement is still taken for one, and the echo is cut anyway.
        (M, "ALTER USER x IDENTIFED BY 'hunter2'", "You have an error in your SQL syntax; check the manual near 'IDENTIFED BY 'hunter2'' at line 1", secret::NOT_KEPT),
        (P, "ALTER ROLE x PASWORD 'hunter2'", "syntax error at or near \"PASWORD\"", secret::NOT_KEPT),
        (R, "AUHT hunter2", "ERR unknown command 'AUHT', with args beginning with: 'hunter2' ", secret::NOT_KEPT),
        (P, "SELECT 1", "connection failed: password=hunter2 rejected", "connection failed: password=**** rejected"),
        (P, "SELECT * FROM t WHERE x = 'hunter2' LIMT 1", "syntax error at or near \"LIMT\"", "syntax error at or near \"\u{2026}\""),
        (M, "SELECT 'hunter2' FORM t", "You have an error in your SQL syntax; check the manual that corresponds to your MySQL server version for the right syntax to use near 'FORM t' at line 1", "You have an error in your SQL syntax; check the manual that corresponds to your MySQL server version for the right syntax to use near '\u{2026}' at line 1"),
        (P, "SELECT 1", "password authentication failed for user \"app\"", "password authentication failed for user \"app\""),
        (M, "SELECT 1", "Access denied for user 'root'@'localhost' (using password: YES)", "Access denied for user 'root'@'localhost' (using password: YES)"),
        (R, "GET k", "NOAUTH Authentication required.", "NOAUTH Authentication required."),
    ] {
        let mut e = entry(kind, stmt);
        e.error = Some(error.into());
        let id = h.insert(e).unwrap();
        let got = h.list(&Default::default()).unwrap().into_iter().find(|e| e.id == id).unwrap();
        assert_eq!(got.error.as_deref(), Some(kept), "{stmt}");
    }
    drop(h);
    // (The two ordinary statements keep their literal 'hunter2': it isn't a password there.)
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn old_history_entries_are_read_again() {
    let dir = temp("old");
    // As 1.16.0 left it: written straight into the file, no hiding.
    let now = db_client_lib::store::history::now_ms() - 60_000;
    {
        let h = History::open(&dir, Settings::load(&dir)).unwrap();
        drop(h);
        let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
        for (i, (_, kind, text)) in with_password().iter().enumerate() {
            db.execute(
                "INSERT INTO history (executed_at, conn_id, conn_name, kind, statement, ok, params) VALUES (?1, 'c1', 'v117', ?2, ?3, 1, ?4)",
                rusqlite::params![now + i as i64, format!("{kind:?}").to_lowercase(), text, r#"[{"name":"password","type":"text","value":"hunter2"}]"#],
            )
            .unwrap();
        }
        for (_, kind, text) in without_password() {
            db.execute(
                "INSERT INTO history (executed_at, conn_id, conn_name, kind, statement, ok) VALUES (?3, 'c1', 'v117', ?1, ?2, 1)",
                rusqlite::params![format!("{kind:?}").to_lowercase(), text, now - 5000],
            )
            .unwrap();
        }
    }
    let h = History::open(&dir, Settings::load(&dir)).unwrap();
    let planned = h.count_old().unwrap();
    assert_eq!(h.count_old().unwrap(), planned, "counting changes nothing");
    let changed = h.scrub_old().unwrap();
    assert_eq!(changed, planned);
    assert_eq!(changed, with_password().len());
    let all = h.list(&db_client_lib::store::history::HistoryQuery { limit: Some(1000), ..Default::default() }).unwrap();
    assert!(all.iter().all(|e| !e.statement.contains("ter2") && !e.params.as_ref().is_some_and(|p| p.to_string().contains("ter2"))));
    assert_eq!(all.iter().filter(|e| e.statement == secret::NOT_KEPT && e.params.is_none()).count(), with_password().len());
    // The ordinary ones stay as they were.
    let plain: Vec<_> = all.iter().filter(|e| e.executed_at == now - 5000).collect();
    assert_eq!(plain.len(), without_password().len());
    assert!(plain.iter().all(|e| without_password().iter().any(|(_, _, t)| *t == e.statement)));
    // A second pass reads nothing again; a later entry of an older version is read.
    assert_eq!(h.scrub_old().unwrap(), 0);
    drop(h);
    {
        let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
        db.execute("INSERT INTO history (executed_at, conn_id, conn_name, kind, statement, ok) VALUES (?1, 'c1', 'v117', 'redis', 'AUTH hunter2', 1)", [now + 10_000]).unwrap();
    }
    let h = History::open(&dir, Settings::load(&dir)).unwrap();
    assert_eq!(h.scrub_old().unwrap(), 1);
    drop(h);
    // Nothing left in the bytes of the file (removed rows overwritten, WAL checkpointed).
    assert_eq!(files_without(&dir, "ter2"), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Unfinished input (being typed) ending in Chinese or an emoji: read without a panic, and a
/// password word cut off there doesn't make one.
#[test]
fn unfinished_input_ending_in_chinese_or_an_emoji() {
    let tails = ["", "\u{5ba2}", "\u{5ba2}\u{6237}", "\u{1f600}", "e\u{301}", "\u{3000}", "\u{ff1a}", "\u{2018}", "'", "\"", "$$", "$t$", "/*", "--", "\\"];
    let starts = [
        "ALTER USER u IDENTIFIED BY ", "ALTER USER u IDENTIFIED BY '", "PASSWORD ", "password=", "password: ", "AUTH ", "-- mysql -p",
        "postgres://u:", "postgres://u:p@", "ACL SETUSER u >", "\u{5bc6}\u{7801}", "\u{5bc6}\u{7801}\u{662f}", "db.auth(\"u\", ", "$$", "format('PASSWORD %",
        "SET PASSWORD FOR u = ", "IDENTIFIED WITH x BY ", "pwd:`", "token = t.", "password = crypt(",
    ];
    for s in starts {
        for t in tails {
            let text = format!("{s}{t}");
            // Every prefix by characters, as typed.
            let chars: Vec<char> = text.chars().collect();
            for n in 0..=chars.len() {
                let part: String = chars[..n].iter().collect();
                let found = loose::find(&part);
                for hit in &found.hits {
                    assert!(part.is_char_boundary(hit.start) && hit.end <= part.len(), "{part:?}");
                }
                for k in [M, P, S, R, G] {
                    let _ = holds_secret(k, &part);
                    let _ = redact::redact(k, &part);
                }
                let _ = secret::normalized(&part);
                let _ = secret::server_error(&part);
            }
        }
    }
    // What is typed after the password word decides: a value ending in Chinese is one.
    assert!(loose::looks_like_secret("-- password: hunter2\u{5ba2}"));
    assert!(loose::looks_like_secret("AUTH hunter2\u{1f600}"));
    assert!(!loose::looks_like_secret("SELECT password FROM \u{5ba2}\u{6237}"));
}

/// A 512 KiB draft (the largest kept) and inputs made to be slow are read in linear time.
#[test]
fn a_large_draft_is_read_in_linear_time() {
    let unit = "SELECT id, password_hash, token FROM users WHERE token = $1 AND note = '\u{5ba2}\u{6237}'; -- password reset\n";
    let big: String = unit.repeat(512 * 1024 / unit.len());
    let worst: Vec<String> = vec![
        big.clone(),
        "password(".repeat(512 * 1024 / 9),
        "password('***', ".repeat(512 * 1024 / 16),
        "password for ".repeat(512 * 1024 / 13),
        "password '".repeat(512 * 1024 / 10),
        "password=password=".repeat(512 * 1024 / 18),
        "-p -p -p mysql ".repeat(512 * 1024 / 15),
        "ACL SETUSER >".repeat(512 * 1024 / 13),
        "a://".repeat(512 * 1024 / 4),
        "$$".repeat(512 * 1024 / 2),
        "'".repeat(512 * 1024),
        "IDENTIFIED BY ".repeat(512 * 1024 / 14),
        "\u{5bc6}\u{7801}".repeat(512 * 1024 / 6),
        "AUTH a ".repeat(512 * 1024 / 7),
        format!("password {}", " ".repeat(512 * 1024)),
        "x".repeat(512 * 1024),
        // A value after 密码 rejected (a length, how one is kept) with no end in
        // reach, at every 密码; placeholders after password= in Redis' arguments; templates.
        "\u{5bc6}\u{7801}\u{ff1a}1~2~3~".repeat(512 * 1024 / 15),
        "\u{5bc6}\u{7801}\u{4e3a}NULL".repeat(512 * 1024 / 13),
        "\u{5bc6}\u{7801}\u{6539}\u{6210}8\u{4f4d}\u{4ee5}\u{4e0a}".repeat(512 * 1024 / 22),
        "password=%s ".repeat(512 * 1024 / 12),
        format!("-- pass a1b2%s {}", "{{".repeat(256 * 1024)),
        "x:y1@db:PORT ".repeat(512 * 1024 / 13),
        // On a comment's line with no space, a template and a word like a
        // password every few bytes (the spaces around each word were looked for to the line's
        // ends); values starting with a sign; JSON Web Tokens' parts falling short.
        // The comment's lines are 256 KiB: the heaviest of the linear texts here (1.4 s in a
        // debug build on a Mac, 3.8 s at 512 KiB on Windows' x64 emulation); the scan before
        // this fix took about a minute on each at 256 KiB.
        format!("-- password {}", "%s,abc123,".repeat(256 * 1024 / 10)),
        format!("-- password {}", "%(a)s.a1.".repeat(256 * 1024 / 9)),
        format!("-- password {}", "${X},abc123,".repeat(256 * 1024 / 12)),
        format!("-- password {}", "{{x}},abc123,".repeat(256 * 1024 / 13)),
        format!("-- password {}", "$A,abc123,".repeat(256 * 1024 / 10)),
        format!("-- password {}", "abc123,%s".repeat(256 * 1024 / 9)),
        format!("-- \u{5bc6}\u{7801} {}", "%s,abc123,".repeat(256 * 1024 / 10)),
        format!("-- note {}", "%s,abc123,".repeat(256 * 1024 / 10)),
        "password=$DB_PASS".repeat(512 * 1024 / 17),
        "password=@p1,".repeat(512 * 1024 / 13),
        "password=(SELECT".repeat(512 * 1024 / 16),
        "password=[x".repeat(512 * 1024 / 11),
        "password={$a:".repeat(512 * 1024 / 13),
        "password=${{".repeat(512 * 1024 / 12),
        "password=$(".repeat(512 * 1024 / 11),
        "mysql -p$A ".repeat(512 * 1024 / 11),
        "eyJ".repeat(512 * 1024 / 3),
        "eyJhbGciOiJIUzI1NiJ9.".repeat(512 * 1024 / 21),
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.ab ".repeat(512 * 1024 / 51),
    ];
    // Each in linear time: all of it takes about four times as long as its first quarter, where a
    // square would take sixteen times (before the fixes here, minutes at these sizes). Measured
    // against itself, not against a clock: on a slow machine (a CI runner, a busy computer) both
    // are slow. Three tries, for a moment the machine stopped in one of them.
    let read = |s: &str| {
        let t = std::time::Instant::now();
        let _ = loose::find(s);
        let _ = holds_secret(P, s);
        t.elapsed().as_secs_f64()
    };
    for text in &worst {
        let mut quarter = text.len() / 4;
        while !text.is_char_boundary(quarter) {
            quarter -= 1;
        }
        let mut tried = Vec::new();
        let linear = (0..3).any(|_| {
            let (a, b) = (read(&text[..quarter]), read(text));
            tried.push((a, b));
            b < a * 8.0 + 0.05
        });
        assert!(linear, "{:?}…: the first quarter, then all of it: {tried:?} s", text.chars().take(20).collect::<String>());
    }
    // Twice the size takes about twice the time (not four times).
    let half: String = unit.repeat(256 * 1024 / unit.len());
    let time = |s: &str| {
        let t = std::time::Instant::now();
        for _ in 0..3 {
            let _ = loose::find(s);
        }
        t.elapsed().as_secs_f64()
    };
    let (a, b) = (time(&half), time(&big));
    assert!(b < a * 3.5 + 0.05, "{a} s for 256 KiB, {b} s for 512 KiB");
}

/// base64url without padding (a JSON Web Token's parts are built when the test runs: none is
/// written here).
fn b64url(data: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &c)| n | (c as u32) << (16 - 8 * i));
        for i in 0..chunk.len() + 1 {
            out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// A token of JSON Web Token's shape, made up: `eyJ…` header, `eyJ…` claims, a signature.
fn made_up_jwt(claims: &str) -> String {
    let sig: Vec<u8> = (0u8..32).map(|i| i.wrapping_mul(37).wrapping_add(11)).collect();
    format!("{}.{}.{}", b64url(br#"{"alg":"HS256","typ":"JWT"}"#), b64url(claims.as_bytes()), b64url(&sig))
}

/// After `password=` (strings, Redis' arguments, comments, an
/// environment's variable, `mysql -p…`) only a placeholder written out in full isn't a value;
/// one starting with another sign is (`$ecr3t…`, `@dm1n…`, `@ADMIN2024`, `-x`, `*x`, `?x`, `{x`,
/// `(x)…`, `[x]`). Kept as before, each with one that counts and one that doesn't: a name after
/// `$`, `@`, `:` shorter than four characters, without both letters and digits, or with `_`
/// (`@p1`, `@__password_0`, `$db_pass2`); after `$` a name in capitals (`$DB_PASS2`); `?1`;
/// `$(cmd)`, `${{ x }}`; `(SELECT …)`, `{$exists: …}`, `[REDACTED]`, `- item`, `-1`. A JSON Web
/// Token counts wherever it is. Messages print the ordinary texts only.
#[test]
fn seventh_round_forms() {
    let jwt = made_up_jwt(r#"{"iss":"supabase","ref":"abcdefghijklmnop","role":"service_role","iat":1700000000,"exp":2000000000}"#);
    let with: Vec<String> = [
        // `$` / `@` / `:` then a name of letters and digits, four characters or more, no `_`.
        "SELECT dblink_connect('host=db user=app password=$ecr3thunter2')",
        "SELECT dblink_connect('host=db user=app password=@dm1nhunter2')",
        "SELECT dblink_connect('host=db user=app password=:hunter2Xk')",
        // After `@` / `:` capitals with digits too; after `$` capitals with small letters.
        "SELECT dblink_connect('host=db user=app password=@ADMIN2024')",
        "SELECT dblink_connect('host=db user=app password=$ECR3Thunter2')",
        // Other signs.
        "SELECT dblink_connect('host=db user=app password=-hunter2Xk')",
        "SELECT dblink_connect('host=db user=app password=*hunter2Xk')",
        "SELECT dblink_connect('host=db user=app password=?hunter2Xk')",
        "SELECT dblink_connect('host=db user=app password={hunter2Xk')",
        "SELECT dblink_connect('host=db user=app password=(hunter2)Xk')",
        "SELECT dblink_connect('host=db password=[hunter2]')",
        "SELECT dblink_connect('host=db password=${DB_PASS:-hunter2}')",
        // Strings, Redis, comments, connection strings.
        "SELECT 'Driver={x};Server=db;Uid=app;Pwd=$ecr3thunter2;'",
        "SELECT 'jdbc:postgresql://db/shop?user=app&password=$ecr3thunter2'",
        "SET app:conn \"host=db user=app password=$ecr3thunter2\"",
        "HSET app:cfg dsn password=@dm1nhunter2",
        "db.cfg.insertOne({dsn: \"host=db user=app password=$ecr3thunter2\"})",
        "-- password=$ecr3thunter2\nSELECT 1",
        "-- pwd=@dm1nhunter2\nSELECT 1",
        "SELECT 'Server=db;Password=hunter2;'",
        "CONFIG SET requirepass @dm1nhunter2",
        // An environment's variable, a command line.
        "-- DB_PASSWORD=$ecr3thunter2\nSELECT 1",
        "PGPASSWORD=$ecr3thunter2 psql -h db -U app shop",
        "export MYSQL_PWD=@dm1nhunter2",
        "mysql -uroot -p$ecr3thunter2 shop",
        "IDENTIFIED BY $ecr3thunter2",
    ]
    .iter()
    .map(|t| t.to_string())
    .chain([
        // A JSON Web Token: a comment, a string, after `token:`, Redis, alone.
        format!("-- service key: {jwt}\nSELECT 1"),
        format!("INSERT INTO cfg (k, v) VALUES ('supabase', '{jwt}')"),
        format!("-- token: {jwt}\nSELECT 1"),
        format!("SET jwt {jwt}"),
        jwt.clone(),
        format!("const supabase = createClient(url, \"{jwt}\")"),
    ])
    .collect();
    let without = [
        "SELECT dblink_connect('host=db password=$DB_PASS2')",
        "SELECT dblink_connect('host=db password=$db_pass2')",
        "SELECT dblink_connect('host=db password=$name')",
        "SELECT * FROM users WHERE password = @p1",
        "SELECT * FROM users WHERE password = :p1",
        "SELECT * FROM users WHERE [Password] = @__password_0",
        "SELECT * FROM users WHERE password=@hash",
        "SELECT * FROM users WHERE password=?1",
        "SELECT id FROM users WHERE password=$1::text",
        "PGPASSWORD=$(cat /run/secrets/pg) psql -h db",
        "-- password=$(cat /run/secrets/pg)\nSELECT 1",
        "-- password=${{ secrets.DB_PASSWORD }}\nSELECT 1",
        "UPDATE users SET password=(SELECT password FROM old WHERE id = 1)",
        "UPDATE users SET password=(?)",
        "db.users.find({password:{$exists:true}})",
        "db.users.find({password: {$exists: true}})",
        "-- password=[REDACTED]\nSELECT 1",
        "-- password: - item\nSELECT 1",
        "-- password=-1\nSELECT 1",
        "-- password=***\nSELECT 1",
        "-- password=%TEMP%\nSELECT 1",
        "-- password=%s.\nSELECT 1",
        "-- <user>:<password>@<host>:3306\nSELECT 1",
        "mysql -uroot -p$MYSQL_PWD shop",
        "mysql -uroot -p${PW} shop",
        "-- `mysql -p…`, `mysql -p...`: the password left out\nSELECT 1",
        "SELECT dblink_connect('host=db password=${DB_PASS}')",
        "SET app:conn \"host=db password=$DB_PASS\"",
        "IDENTIFIED BY %s",
        // Not a token: cut short, one part, two parts.
        "SELECT 'eyJhbGciOiJIUzI1NiIsInR5cCI6...' AS cut",
        "SELECT 'eyJhbGciOiJIUzI1NiJ9' AS header",
        "SELECT 'eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0' AS unsigned",
    ];
    let mut wrong = Vec::new();
    for (i, t) in with.iter().enumerate() {
        for k in [M, P, S, G, R] {
            if !holds_secret(k, t) || !texts_with_secrets(k, vec![t.clone()])[0] {
                wrong.push(format!("missed: with[{i}] in {k:?}"));
            }
        }
    }
    for t in without {
        for k in [M, P, S, G, R] {
            if holds_secret(k, t) || texts_with_secrets(k, vec![t.into()])[0] {
                wrong.push(format!("taken: {t:?} in {k:?}"));
            }
        }
    }
    // Known false positives, held as they are (taken before this round too): MyBatis' `#{…}`,
    // Oracle's `:1` right after `password =`.
    for t in ["SELECT * FROM users WHERE password = #{password}", "SELECT * FROM users WHERE password = :1"] {
        if !secret::has_secret_any(t) {
            wrong.push(format!("kept now (a known false positive; bring the changelog up to date): {t:?}"));
        }
    }
    // Three more, asked about after this round and written into the changelog, the rules left as
    // they are: `$1` with more after it and no space; a dotted name in braces; a variable after
    // `@` of 4 characters or more mixing letters and digits (decision b; `SET password = …` is
    // MySQL's own statement besides, taken before this round too). Taken in every kind.
    for t in ["UPDATE users SET password=$1||salt WHERE id=$2", "f\"host=db password={cfg.key}\"", "SET password = @hash2"] {
        for k in [M, P, S, G, R] {
            if !holds_secret(k, t) || !texts_with_secrets(k, vec![t.into()])[0] {
                wrong.push(format!("kept now in {k:?} (a known false positive; bring the changelog up to date): {t:?}"));
            }
        }
    }
    // Nothing found before is missed now: a colon alone after `password=`; asked whether a
    // placeholder stands for a password, one starting like `?`, `$1`, `:name` or a format.
    if !secret::has_secret_any("-- password=:\nSELECT 1") {
        wrong.push("missed: password=: (found before this round)".into());
    }
    for t in ["-- secret=>%s...", "UPDATE t SET password = :abc-def", "SELECT 1 WHERE password = ?x"] {
        if !loose::placeholder_takes_secret(t) {
            wrong.push(format!("placeholder not taken now: {t:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // The query history: none of the first kept, the others as typed.
    let dir = temp("round7");
    let h = History::open(&dir, Settings::load(&dir)).unwrap();
    for (i, t) in with.iter().enumerate() {
        let id = h.insert(entry(P, t)).unwrap();
        let got = h.list(&Default::default()).unwrap().into_iter().find(|e| e.id == id).unwrap();
        assert_eq!(got.statement, secret::NOT_KEPT, "with[{i}]");
    }
    for t in without {
        let id = h.insert(entry(R, t)).unwrap();
        let got = h.list(&Default::default()).unwrap().into_iter().find(|e| e.id == id).unwrap();
        assert_eq!(got.statement, t);
    }
    drop(h);
    assert_eq!(files_without(&dir, "ter2"), Vec::<String>::new());
    assert_eq!(files_without(&dir, &jwt[jwt.len() - 20..]), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// MongoDB's rules take `auth` / `changeUserPassword` for a call only as a
/// method (`.auth(`), with a space before `(`, a line break before `.`, in a chain; a word
/// `auth` with `(` after it is a name there (`INSERT INTO auth (user_id, method)`, which every
/// kind's rules now read). `auth("u", "…")` without a dot is still found, by the loose rules.
#[test]
fn mongo_auth_is_a_method_call() {
    let changed = |t: &str| redact::redact(DbKind::Mongodb, t).text != t;
    for t in [r#"db.auth ("u", "Hq7zXv")"#, "db\n  .auth(\"u\", \"Hq7zXv\")", r#"db.getSiblingDB("admin").auth("u", "Hq7zXv")"#, "db\n.changeUserPassword(\"u\", \"Hq7zXv\")"] {
        assert!(changed(t), "{t}");
        assert!(secret::has_secret_any(t), "{t}");
    }
    let bare = r#"auth("u", "Hq7zXv")"#;
    assert!(!changed(bare), "MongoDB's rules: not a method");
    assert!(loose::looks_like_secret(bare), "the loose rules find it");
    assert!(secret::has_secret_any(bare));
    let insert = "INSERT INTO auth (user_id, method) VALUES (1, 'otp')";
    assert!(!changed(insert));
    assert!(!secret::has_secret_any(insert), "every kind's rules: a table named auth");
}

/// What a kind's own rules find, a draft or a history entry of any other
/// kind doesn't keep either (the text decides, not the connection).
#[test]
fn every_kind_reads_every_text() {
    for (text, own) in [(r#"db.changeUserPassword("u", "Hq7zXv")"#, G), ("SET password'Hq7zXv'", M), ("CONFIG SET masterauth Hq7zXv", R)] {
        for k in [M, P, S, G, R] {
            assert!(holds_secret(k, text), "{text} ({own:?}'s form) in a {k:?} tab");
            assert_eq!(secret::kept(k, text), secret::NOT_KEPT, "{text} in {k:?}");
        }
    }
}

/// Rules that a word alone mustn't set off: `ACL GETUSER` (one letter off
/// SETUSER), a `getUser` call compared with `>`, a name about a password (`_FILE`, `_TTL`).
#[test]
fn near_words_that_are_not_passwords() {
    for t in [
        "ACL GETUSER default",
        "if (acl.getUser(id) >limit) return 0",
        "SELECT * FROM cfg WHERE name = 'DB_PASSWORD_FILE'",
        "TOKEN_TTL=3600",
        "PASSWORD_MIN_LENGTH=8",
        "-- 密码改成 8-16 位",
        "-- 密码都用 bcrypt 加密",
    ] {
        assert!(!secret::has_secret_any(t), "{t}");
    }
}

/// A table of 551 texts, written to find what the password check misses
/// (`secret_cases/round4.tsv`). A password in one is found (every kind's draft check and the
/// query history say the same: [`secret::has_secret_any`]); an ordinary one is kept. The known
/// limits and false positives are listed and held to what they are: when one changes, the
/// table is brought up to date (and the changelog's lists with it). Messages print the texts
/// as listed, the passwords as `@Z@` / `@A@`.
#[test]
fn table_of_551_texts() {
    let rows = secret_cases::table();
    assert_eq!(rows.len(), 551);
    let mut wrong = Vec::new();
    let (mut limits, mut fps) = (Vec::new(), Vec::new());
    for r in &rows {
        let got = secret::has_secret_any(&r.text);
        assert_eq!(holds_secret(r.kind, &r.text), got, "{} {}", r.set, r.id);
        let line = format!("{} {} [{}] {:?}", r.set, r.id, r.class, r.raw);
        match r.status.as_str() {
            "ok" if got != r.secret => wrong.push(format!("{}: {line}", if r.secret { "MISSED" } else { "TAKEN" })),
            "ok" => {}
            "limit" => {
                assert!(r.secret, "{line}");
                if got {
                    wrong.push(format!("FOUND NOW (a known limit; bring the table up to date): {line}"));
                }
                limits.push(line);
            }
            "known-fp" => {
                assert!(!r.secret, "{line}");
                if !got {
                    wrong.push(format!("KEPT NOW (a known false positive; bring the table up to date): {line}"));
                }
                fps.push(line);
            }
            s => panic!("status {s}: {line}"),
        }
    }
    eprintln!("KNOWN LIMITS ({}):\n  {}", limits.len(), limits.join("\n  "));
    eprintln!("KNOWN FALSE POSITIVES ({}):\n  {}", fps.len(), fps.join("\n  "));
    assert!(wrong.is_empty(), "{} of {}:\n{}", wrong.len(), rows.len(), wrong.join("\n"));
    assert_eq!((limits.len(), fps.len()), (21, 12));
}

/// A second table, written the same way (`secret_cases/round5.tsv`,
/// 131 texts): every `ok` text answered as `expected`; the known limits and false positives
/// listed, and held as they are (a change of either fails: the table is then brought up to date).
#[test]
fn table_of_131_texts() {
    let rows = secret_cases::table5();
    assert_eq!(rows.len(), 131);
    let mut wrong = Vec::new();
    let (mut limits, mut fps) = (Vec::new(), Vec::new());
    for r in &rows {
        let got = secret::has_secret_any(&r.text);
        assert_eq!(holds_secret(r.kind, &r.text), got, "{} {}", r.set, r.id);
        let line = format!("{} {:?}", r.id, r.raw);
        match r.status.as_str() {
            "ok" if got != r.secret => wrong.push(format!("{}: {line}", if r.secret { "MISSED" } else { "TAKEN" })),
            "ok" => {}
            "limit" => {
                assert!(r.secret, "{line}");
                if got {
                    wrong.push(format!("FOUND NOW (a known limit; bring the table up to date): {line}"));
                }
                limits.push(line);
            }
            "known-fp" => {
                assert!(!r.secret, "{line}");
                if !got {
                    wrong.push(format!("KEPT NOW (a known false positive; bring the table up to date): {line}"));
                }
                fps.push(line);
            }
            s => wrong.push(format!("status {s} (now {}): {line}", if got { "taken" } else { "kept" })),
        }
    }
    eprintln!("KNOWN LIMITS ({}):\n  {}", limits.len(), limits.join("\n  "));
    eprintln!("KNOWN FALSE POSITIVES ({}):\n  {}", fps.len(), fps.join("\n  "));
    assert!(wrong.is_empty(), "{} of {}:\n{}", wrong.len(), rows.len(), wrong.join("\n"));
    assert_eq!((limits.len(), fps.len()), (23, 1));
}

/// A short number after a Chinese password word is a password
/// (`密码：1234`; an earlier build took it for a length, and no test had a Chinese password of
/// digits), unless a unit or a range follows it (`8 位以上`, `6~20 位`) or it says how one is
/// made (`后六位`). After 是 / 为 / a verb, how one is kept (`bcrypt`, `NULL`, `varchar(255)`)
/// is no value. After `password=` with no space, a placeholder, `NULL`, `''`, a call without a
/// string or the word again is no value, in a string or a Redis argument too (`HSET f
/// password=?`); a real one still is. `user:password@host` with a port given by a name. A
/// template's or a format's placeholder (`${DB_PASS}`, `$PASS`, `%s`) isn't a value. Messages
/// print the ordinary texts only, and the others' place in the list.
#[test]
fn sixth_round_forms() {
    let with = [
        "-- 密码：1234\nSELECT 1",
        "-- 密码是 12345\nSELECT 1",
        "-- 密码：１２３４\nSELECT 1",
        "COMMENT ON ROLE app IS '测试账号，密码：1234'",
        "SET note \"测试账号 密码：12345\"",
        "-- 密码改成 1234 了\nSELECT 1",
        "-- 密码是 abc123\nSELECT 1",
        "-- 密码改成 hunter2 了\nSELECT 1",
        "-- password=hunter2\nSELECT 1",
        "SELECT 'Server=db;Password=hunter2;'",
        "SET app:conn \"host=db user=app password=hunter2\"",
        "HSET app:cfg dsn password=hunter2",
        "CONFIG SET requirepass hunter2",
        "SELECT format('host=db password=%s', 'hunter2')",
        "DO $$ BEGIN EXECUTE format('ALTER ROLE %I PASSWORD %L', 'u', 'hunter2'); END $$",
        "-- app:hunter2@db.example.com:PORT/shop\nSELECT 1",
        "-- app:hunter2@db.example.com:${PORT}/shop\nSELECT 1",
        "-- app:hunter2@db:$PORT/shop\nSELECT 1",
        "-- scott:hunter2@db.example.com:1521:ORCL\nSELECT 1",
    ];
    let without = [
        "-- 密码改成 8 位以上\nSELECT 1",
        "-- 密码长度 6~20 位\nSELECT 1",
        "-- 密码是 6-20 个字符\nSELECT 1",
        "-- 密码改为 8 到 16 位\nSELECT 1",
        "-- 密码默认为 user_id 后六位\nSELECT 1",
        "-- 密码改为 bcrypt 哈希存储\nSELECT 1",
        "-- 密码设为 NULL 的用户\nSELECT 1",
        "-- 密码改成 varchar(255)\nSELECT 1",
        "-- 密码是 sha256 加密的\nSELECT 1",
        "SELECT id FROM users WHERE username=? AND password=?",
        "SELECT id FROM users WHERE email=$1 AND password=$2::text",
        "UPDATE users SET password=:new_hash WHERE id=:id",
        "SELECT * FROM users WHERE password=@hash",
        "SELECT * FROM users WHERE password=%s",
        "-- password=%(password)s\nSELECT 1",
        "-- password={password}\nSELECT 1",
        "-- password={0}\nSELECT 1",
        "-- password={{ db_password }}\nSELECT 1",
        "-- PASSWORD={{.Password}}\nSELECT 1",
        "-- password=${DB_PASSWORD}\nSELECT 1",
        "-- password=$DB_PASSWORD\nSELECT 1",
        "UPDATE users SET password=NULL WHERE id=3",
        "UPDATE users SET password='' WHERE id=3",
        "SELECT id FROM users WHERE username=? AND password=MD5(?)",
        "UPDATE users SET password=crypt($1, gen_salt('bf')) WHERE id=$2",
        "SELECT * FROM users WHERE password=encode(sha256($1::bytea), 'hex')",
        "INSERT INTO logs (msg) VALUES ('login failed for password=?')",
        "HSET form:1 field password=?",
        "SELECT count(*) FROM users WHERE password<>'' AND password=password",
        "-- fmt.Sprintf(\"%s:%s@tcp(%s)/%s\", user, pass, host, db)\nSELECT 1",
        "-- DATABASE_URL=${DB_USER}:${DB_PASS}@db:5432/app\nSELECT 1",
        "-- $USER:$PASS@db:5432\nSELECT 1",
        "-- image: postgres:16@sha256:3f1e7b9c0d2a\nSELECT 1",
    ];
    let mut wrong = Vec::new();
    for (i, t) in with.iter().enumerate() {
        for k in [M, P, S, G, R] {
            if !holds_secret(k, t) || !texts_with_secrets(k, vec![t.to_string()])[0] {
                wrong.push(format!("missed: with[{i}] in {k:?}"));
            }
        }
    }
    for t in without {
        for k in [M, P, S, G, R] {
            if holds_secret(k, t) || texts_with_secrets(k, vec![t.into()])[0] {
                wrong.push(format!("taken: {t:?} in {k:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // The query history: none of the first kept, the others as typed.
    let dir = temp("round6");
    let h = History::open(&dir, Settings::load(&dir)).unwrap();
    for (i, t) in with.iter().enumerate() {
        let id = h.insert(entry(P, t)).unwrap();
        let got = h.list(&Default::default()).unwrap().into_iter().find(|e| e.id == id).unwrap();
        assert_eq!(got.statement, secret::NOT_KEPT, "with[{i}]");
    }
    for t in without {
        let id = h.insert(entry(R, t)).unwrap();
        let got = h.list(&Default::default()).unwrap().into_iter().find(|e| e.id == id).unwrap();
        assert_eq!(got.statement, t);
    }
    drop(h);
    assert_eq!(files_without(&dir, "ter2"), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}
