//! Every way of writing a password found so far, in statements, connection strings and
//! commands: shared by `secret_forms.rs` (drafts, the query history, the report, the
//! agent log, backup records, the Q&A history) and `ai.rs` (what is sent to an AI). Made-up
//! passwords ("Hq7zXv", "Xv91"…), never a real one.
//!
//! (name, kind, text, the password's pieces that must be found nowhere, how real: "real" =
//! people write this; "theory" = valid but nobody writes it; "real-data" = a password as data).

#![allow(dead_code)]

use db_client_lib::drivers::DbKind;

pub const M: DbKind = DbKind::Mysql;
pub const P: DbKind = DbKind::Postgres;
pub const R: DbKind = DbKind::Redis;
pub const G: DbKind = DbKind::Mongodb;

pub type Case = (&'static str, DbKind, &'static str, &'static [&'static str], &'static str);

pub fn cases() -> Vec<Case> {
    let mut v: Vec<Case> = vec![
        // Mongo: a dotted path ending in a password word (the closing quote right after it).
        ("mg.set-dotted", G, r#"db.users.updateOne({_id: 1}, {$set: {"credentials.password": "Hq7zXv"}})"#, &["Hq7zXv"], "real"),
        ("mg.set-dotted-pwd", G, r#"db.users.updateOne({_id: 1}, {$set: {"auth.pwd": "Hq7zXv"}})"#, &["Hq7zXv"], "real"),
        ("mg.set-dotted-single", G, r#"db.users.updateOne({_id: 1}, {$set: {'profile.password': 'Hq7zXv'}})"#, &["Hq7zXv"], "real"),
        ("mg.insert-nested", G, r#"db.cfg.insertOne({smtp: {host: "h", password: "Hq7zXv"}})"#, &["Hq7zXv"], "real"),
        ("sql.json-dotted", M, r#"UPDATE cfg SET v = JSON_SET(v, '$.smtp.password', 'Hq7zXv') WHERE id = 1"#, &["Hq7zXv"], "real"),
        ("pg.jsonb-set", P, r#"UPDATE cfg SET v = jsonb_set(v, '{smtp,password}', '"Hq7zXv"') WHERE id = 1"#, &["Hq7zXv"], "real"),
        ("sql.json-literal", M, r#"INSERT INTO cfg (v) VALUES ('{"db.password": "Hq7zXv"}')"#, &["Hq7zXv"], "real"),
        // PG dynamic SQL with quote_literal / concatenation.
        ("pg.do-quote-literal", P, "DO $$ BEGIN EXECUTE 'ALTER ROLE app PASSWORD ' || quote_literal('Hq7zXv'); END $$;", &["Hq7zXv"], "real"),
        ("pg.do-concat", P, "DO $$ BEGIN EXECUTE 'ALTER ROLE app PASSWORD ''' || 'Hq7zXv' || ''''; END $$;", &["Hq7zXv"], "real"),
        ("my.prepare-concat", M, "SET @s = CONCAT('ALTER USER u IDENTIFIED BY ''', 'Hq7zXv', ''''); PREPARE st FROM @s; EXECUTE st;", &["Hq7zXv"], "real"),
        ("my.concat-arg", M, "ALTER USER u IDENTIFIED BY CONCAT('Hq7', 'zXv')", &["Hq7", "zXv"], "theory"),
        // Values a bare-value rule cuts short (comments, prose, connection strings).
        ("cm.value-comma", M, "-- password=Hq7z,Xv91\nSELECT 1", &["Hq7z", "Xv91"], "real"),
        ("cm.value-paren", M, "-- password: Hq7z)Xv91\nSELECT 1", &["Hq7z", "Xv91"], "real"),
        ("cm.value-amp", P, "-- password=Hq7z&Xv91\nSELECT 1", &["Hq7z", "Xv91"], "real"),
        ("cm.value-lt", P, "-- password: Hq7z<Xv91\nSELECT 1", &["Hq7z", "Xv91"], "real"),
        ("cm.value-brace", M, "-- pwd=Hq7z}Xv91\nSELECT 1", &["Hq7z", "Xv91"], "real"),
        ("cm.value-semicolon", M, "-- Server=h;Uid=u;Pwd=Hq7z;Xv91;\nSELECT 1", &["Hq7z", "Xv91"], "real"),
        ("cm.passphrase-words", P, "-- prod password: correct horse battery staple\nSELECT 1", &["correct", "horse", "battery", "staple"], "real"),
        ("cm.password-is-quoted", P, "-- password is 'Hq7zXv'\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.password-for-is", P, "-- password for prod is Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.password-paren", P, "-- password (prod): Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.password-dash", P, "-- password - Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.password-arrow", P, "-- password -> Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.pw-slash", M, "-- root / Hq7zXv (pw)\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.user-at-host", M, "-- login root:Hq7zXv@10.0.0.5\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.creds-colon", M, "-- creds: root Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.pass-is", M, "-- pass is Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.pw-space", M, "-- pw Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.cn-space", M, "-- 数据库密码 Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.cn-mima-shi", M, "-- 生产库的密码是Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.cn-user-mima", M, "-- 账号 root 密码 Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.cn-mima-fullcolon-space", M, "-- 密码： Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.cn-mima-newline", M, "-- 密码\n-- Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.newline-value", M, "-- password:\n-- Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.keyword-newline-bare", P, "-- the password\nHq7zXv\nSELECT 1", &["Hq7zXv"], "theory"),
        ("cm.env-pgpass", P, "-- export PGPASS=Hq7zXv\nSELECT 1", &["Hq7zXv"], "theory"),
        ("cm.mysql-defaults", M, "-- [client]\n-- password = Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.yaml-quoted", M, "-- password: \"Hq7zXv\"\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.json", M, "-- {\"password\":\"Hq7zXv\"}\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.kv-spaces", M, "-- PASSWORD = Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.mixed-case", M, "-- PaSsWoRd=Hq7zXv\nSELECT 1", &["Hq7zXv"], "theory"),
        ("cm.url-encoded-key", P, "-- https://h/login?user=u&pass%77ord=Hq7zXv\nSELECT 1", &["Hq7zXv"], "theory"),
        ("cm.url-encoded-eq", P, "-- password%3DHq7zXv\nSELECT 1", &["Hq7zXv"], "theory"),
        ("cm.fullwidth-keyword", M, "-- ｐａｓｓｗｏｒｄ＝Hq7zXv\nSELECT 1", &["Hq7zXv"], "theory"),
        ("cm.fullwidth-eq", M, "-- password＝Hq7zXv\nSELECT 1", &["Hq7zXv"], "theory"),
        ("cm.fullwidth-colon", M, "-- password：Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("cm.zero-width-keyword", M, "-- pass\u{200b}word=Hq7zXv\nSELECT 1", &["Hq7zXv"], "theory"),
        ("cm.zero-width-before-value", M, "-- password=\u{200b}Hq7zXv\nSELECT 1", &["Hq7zXv"], "theory"),
        ("cm.nbsp", M, "-- password:\u{a0}Hq7zXv\nSELECT 1", &["Hq7zXv"], "theory"),
        ("cm.tab-sep", M, "-- password\tHq7zXv\nSELECT 1", &["Hq7zXv"], "theory"),
        // Literals of other shapes after a password word.
        ("sql.hex-identified", M, "ALTER USER u IDENTIFIED BY x'4871377a5876'", &["4871377a5876"], "theory"),
        ("sql.hex-0x-identified", M, "CREATE USER u IDENTIFIED BY 0x4871377a5876", &["4871377a5876"], "theory"),
        ("sql.hex-set", M, "SET PASSWORD = X'4871377a5876'", &["4871377a5876"], "theory"),
        ("sql.charset-intro", M, "ALTER USER u IDENTIFIED BY _utf8mb4'Hq7zXv'", &["Hq7zXv"], "theory"),
        ("sql.n-string", M, "ALTER USER u IDENTIFIED BY N'Hq7zXv'", &["Hq7zXv"], "theory"),
        ("pg.u-escape", P, "ALTER ROLE u PASSWORD U&'Hq7zXv'", &["Hq7zXv"], "theory"),
        ("pg.e-escape", P, "ALTER ROLE u PASSWORD E'Hq7zXv\\x7aKp93Lm'", &["Hq7zXv", "Kp93Lm"], "theory"),
        ("pg.base64", P, "ALTER ROLE u PASSWORD convert_from(decode('SHE3elh2', 'base64'), 'UTF8')", &["SHE3elh2"], "theory"),
        ("sql.comment-between", M, "ALTER USER u IDENTIFIED /* x */ BY 'Hq7zXv'", &["Hq7zXv"], "theory"),
        ("sql.newline-by", M, "ALTER USER u IDENTIFIED\nBY\n'Hq7zXv'", &["Hq7zXv"], "real"),
        ("pg.password-newline", P, "ALTER ROLE u WITH\n  PASSWORD\n  'Hq7zXv'", &["Hq7zXv"], "real"),
        ("pg.role-valid-until", P, "ALTER ROLE u LOGIN PASSWORD 'Hq7zXv' VALID UNTIL 'infinity'", &["Hq7zXv"], "real"),
        ("sql.insert-users", M, "INSERT INTO users (name, password) VALUES ('a', 'Hq7zXv')", &["Hq7zXv"], "real-data"),
        ("sql.insert-app-token", P, "INSERT INTO api_keys (name, key) VALUES ('ci', 'Hq7zXv')", &["Hq7zXv"], "real-data"),
        // Redis.
        ("rd.auth-comma", R, "AUTH Hq7z,Xv91", &["Hq7z", "Xv91"], "real"),
        ("rd.auth-paren", R, "AUTH default Hq7z)Xv91", &["Hq7z", "Xv91"], "real"),
        ("rd.config-quoted-space", R, "CONFIG SET requirepass \"Hq7z Xv91\"", &["Hq7z", "Xv91"], "real"),
        ("rd.hset-pass", R, "HSET creds:1 pass Hq7zXv", &["Hq7zXv"], "real-data"),
        ("rd.hset-password", R, "HSET user:1 password Hq7zXv", &["Hq7zXv"], "real-data"),
        ("rd.acl-hash-plus-pw", R, "ACL SETUSER u on >Hq7zXv #5e884898da", &["Hq7zXv"], "real"),
        ("rd.acl-quoted", R, "ACL SETUSER u on \">Hq7z Xv91\"", &["Hq7z", "Xv91"], "real"),
        ("rd.config-tls-pass", R, "CONFIG SET tls-key-file-pass Hq7zXv", &["Hq7zXv"], "real"),
        ("rd.masteruser-auth", R, "CONFIG SET masteruser repl masterauth Hq7zXv", &["Hq7zXv"], "real"),
        ("rd.eval-script", R, "EVAL \"redis.call('CONFIG','SET','requirepass',ARGV[1])\" 0 Hq7zXv", &["Hq7zXv"], "theory"),
        ("rd.url-rediss", R, "SET k rediss://default:Hq7zXv@h:6380", &["Hq7zXv"], "real"),
        ("rd.lowercase-auth", R, "auth Hq7zXv", &["Hq7zXv"], "real"),
        // MongoDB, other shapes.
        ("mg.auth-mechanism", G, r#"db.getSiblingDB("admin").auth({user: "u", pwd: "Hq7zXv", mechanism: "SCRAM-SHA-256"})"#, &["Hq7zXv"], "real"),
        ("mg.create-user-var", G, "const pw = \"Hq7zXv\";\ndb.createUser({user: \"u\", pwd: pw, roles: []})", &["Hq7zXv"], "real"),
        ("mg.mongosh-password-flag", G, "// mongosh --host h -u admin --password Hq7zXv\ndb.c.find()", &["Hq7zXv"], "real"),
        ("mg.uri-query-password", G, "// mongodb://h/?authSource=admin&password=Hq7zXv\ndb.c.find()", &["Hq7zXv"], "theory"),
        ("mg.connect-options", G, r#"Mongo("mongodb://h", {auth: {username: "u", password: "Hq7zXv"}})"#, &["Hq7zXv"], "real"),
        ("mg.key-in-array", G, r#"db.c.insertOne({secrets: ["Hq7zXv"]})"#, &["Hq7zXv"], "theory"),
        ("mg.template-concat", G, "db.createUser({user: \"u\", pwd: \"Hq7\" + \"zXv\", roles: []})", &["Hq7", "zXv"], "theory"),
        ("mg.update-user-object", G, r#"db.runCommand({updateUser: "u", pwd: "Hq7zXv", digestPassword: true})"#, &["Hq7zXv"], "real"),
    ];
    v.extend(listed());
    v.extend(round5());
    v
}

/// The forms each rule was missing, by class, and mistyped words.
fn round5() -> Vec<Case> {
    vec![
        // (a) `user:password@host` without a scheme: a service's name, `localhost:port`, Go's DSN.
        ("r5.host-service", M, "root:Hq7zXv@db", &["Hq7zXv"], "real"),
        ("r5.host-service-port", M, "root:Hq7zXv@db:3306/shop", &["Hq7zXv"], "real"),
        ("r5.localhost-port", M, "root:Hq7zXv@localhost:3306", &["Hq7zXv"], "real"),
        ("r5.go-dsn", M, "root:Hq7zXv@tcp(db:3306)/shop?parseTime=true", &["Hq7zXv"], "real"),
        ("r5.go-unix", M, "root:Hq7zXv@unix(/tmp/mysql.sock)/shop", &["Hq7zXv"], "real"),
        ("r5.go-sql-open", M, r#"db, err := sql.Open("mysql", "root:Hq7zXv@tcp(db:3306)/shop")"#, &["Hq7zXv"], "real"),
        ("r5.mysqlsh", M, "mysqlsh root:Hq7zXv@db:3306", &["Hq7zXv"], "real"),
        ("r5.connect", M, "\\connect root:Hq7zXv@localhost:3306", &["Hq7zXv"], "real"),
        ("r5.ipv6", P, "app:Hq7zXv@[::1]:5432/app", &["Hq7zXv"], "theory"),
        // (b) the password word inside a longer name.
        ("r5.secret-key-base", P, concat!("SECRET_KEY_BASE=", "Hq7zXv0123abcdef"), &["Hq7zXv0123"], "real"),
        ("r5.password-prod", P, "DB_PASSWORD_PROD=Hq7zXv", &["Hq7zXv"], "real"),
        ("r5.hibernate-xml", M, r#"<property name="hibernate.connection.password">Hq7zXv</property>"#, &["Hq7zXv"], "real"),
        ("r5.entry-key", M, r#"<entry key="password">Hq7zXv</entry>"#, &["Hq7zXv"], "real"),
        // (c) the value in `{…}` or `>…<`.
        ("r5.odbc-braces", M, "DRIVER={MySQL ODBC 8.0 Driver};SERVER=db;UID=root;PWD={Hq7zXv};", &["Hq7zXv"], "real"),
        ("r5.odbc-braces-semicolon", M, "Password={Hq7z;Xv91};", &["Hq7z", "Xv91"], "real"),
        ("r5.xml-element", M, "<password>Hq7zXv</password>", &["Hq7zXv"], "real"),
        ("r5.xml-element-cdata", M, "<password><![CDATA[Hq7z<Xv91]]></password>", &["Hq7z", "Xv91"], "theory"),
        // (d) two words with a space.
        ("r5.api-key-colon", P, "-- api key: Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.api-key-eq", P, "-- API Key = Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.api-key-bare", P, "-- api key Hq7zXvAbCd123\nSELECT 1", &["Hq7zXvAbCd123"], "real"),
        ("r5.access-key", P, "-- access key: Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.private-key", P, "-- private key: Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        // (e) Chinese: a word between 密码 and 是 / 为, or a verb; the value right after it too.
        ("r5.zh-doushi", P, "-- 测试环境密码都是Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.zh-junwei", P, "-- 密码均为Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.zh-yilvshi", P, "-- 密码一律是 Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.zh-haishi", P, "-- 密码还是Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.zh-yeshi", P, "-- 密码也是Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.zh-jiushi", P, "-- 密码就是Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.zh-gaichengle", P, "-- 密码改成了Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.zh-shewei", P, "-- 密码设为Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.zh-tongyiyong", P, "-- 密码统一用Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("r5.zh-word", P, "-- 密码都是 qwertyuiop\nSELECT 1", &["qwertyuiop"], "real"),
        ("r5.zh-unfinished", P, "-- 密码改成Hq7zXv了", &["Hq7zXv"], "real"),
        // Laravel's key.
        ("r5.app-key", P, "APP_KEY=base64:Hq7zXvAbCdEfGhIjKlMnOpQrStUvWxYz0123456789=", &["Hq7zXvAbCdEf"], "real"),
        // One letter off: the words the rules know.
        ("r5.requirepas", R, "CONFIG SET requirepas Hq7zXv", &["Hq7zXv"], "real"),
        ("r5.masterauht", R, "CONFIG SET masterauht Hq7zXv", &["Hq7zXv"], "real"),
        ("r5.setusr", R, "ACL SETUSR u on >Hq7zXv", &["Hq7zXv"], "real"),
        ("r5.source-pasword", M, "CHANGE REPLICATION SOURCE TO SOURCE_PASWORD='Hq7zXv'", &["Hq7zXv"], "real"),
        // MongoDB's `auth` / `changeUserPassword` are methods: a space, a line break, a chain.
        ("r5.mg-auth-space", G, r#"db.auth ("u", "Hq7zXv")"#, &["Hq7zXv"], "real"),
        ("r5.mg-auth-newline", G, "db\n  .auth(\"u\", \"Hq7zXv\")", &["Hq7zXv"], "real"),
        ("r5.mg-sibling-auth", G, r#"db.getSiblingDB("admin").auth("u", "Hq7zXv")"#, &["Hq7zXv"], "real"),
        ("r5.mg-change-newline", G, "db\n.changeUserPassword(\"u\", \"Hq7zXv\")", &["Hq7zXv"], "real"),
        ("r5.mg-bare-auth", G, r#"auth("u", "Hq7zXv")"#, &["Hq7zXv"], "theory"),
    ]
}

/// Statements typed into the query history, and more forms not above.
fn listed() -> Vec<Case> {
    vec![
        ("e2e.mongo-set-dotted", G, r#"db.users.updateOne({email: "ann@example.com"}, {$set: {"smtp.password": "Hq7zXv"}})"#, &["Hq7zXv"], "real"),
        ("e2e.mongo-set-dotted-2", G, r#"db.settings.updateOne({_id: "mail"}, {$set: {"credentials.password": "Hq7zXv", "credentials.user": "bot"}})"#, &["Hq7zXv"], "real"),
        ("e2e.mysql-json-set-path", M, r#"UPDATE settings SET v = JSON_SET(v, '$.smtp.password', 'Hq7zXv') WHERE k = 'mail'"#, &["Hq7zXv"], "real"),
        ("e2e.mysql-json-literal", M, r#"INSERT INTO settings (k, v) VALUES ('mail', '{"smtp.password": "Hq7zXv"}')"#, &["Hq7zXv"], "real"),
        ("e2e.pg-quote-literal", P, "DO $$ BEGIN EXECUTE 'ALTER ROLE app PASSWORD ' || quote_literal('Hq7zXv'); END $$;", &["Hq7zXv"], "real"),
        ("e2e.comment-comma", M, "-- pwd=Hq7z,Xv91\nSELECT 1", &["Hq7z", "Xv91"], "real"),
        ("list.mongo-auth-pwd-single", G, "db.u.updateOne({_id: 1}, {$set: {'auth.pwd': 'Hq7zXv'}})", &["Hq7zXv"], "real"),
        ("list.json-literal-object", M, r#"UPDATE cfg SET v = '{"smtp.password": "Hq7zXv"}' WHERE id = 1"#, &["Hq7zXv"], "real"),
        ("list.pg-dynamic-concat", P, "EXECUTE 'ALTER ROLE app PASSWORD ''' || 'Hq7zXv' || '''';", &["Hq7zXv"], "real"),
        ("list.pg-format", P, "DO $$ BEGIN EXECUTE format('ALTER ROLE %I PASSWORD %L', 'app', 'Hq7zXv'); END $$;", &["Hq7zXv"], "real"),
        ("list.comment-paren", M, "-- pwd=Hq7z)Xv91\nSELECT 1", &["Hq7z", "Xv91"], "real"),
        ("list.comment-amp", P, "-- password=Hq7z&Xv91\nSELECT 1", &["Hq7z", "Xv91"], "real"),
        ("list.comment-lt", P, "-- password: Hq7z<Xv91\nSELECT 1", &["Hq7z", "Xv91"], "real"),
        ("list.comment-semicolon", M, "-- pwd=Hq7z;Xv91\nSELECT 1", &["Hq7z", "Xv91"], "real"),
        ("list.comment-space-words", P, "-- password: correct horse battery staple\nSELECT 1", &["correct horse", "battery staple"], "real"),
        ("list.fullwidth-colon-no-space", M, "-- password\u{ff1a}Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("list.fullwidth-colon-mima", M, "-- \u{5bc6}\u{7801}\u{ff1a}Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("list.newline-comment", M, "-- password:\n-- Hq7zXv\nSELECT 1", &["Hq7zXv"], "real"),
        ("list.mistyped-identified", M, "ALTER USER u IDENTIFED BY 'Hq7zXv'", &["Hq7zXv"], "real"),
        ("list.mistyped-password", P, "ALTER ROLE app PASWORD 'Hq7zXv'", &["Hq7zXv"], "real"),
        ("list.mistyped-auth", R, "AUHT Hq7zXv", &["Hq7zXv"], "real"),
        ("list.unfinished-chinese", M, "-- password: Hq7zXv\u{5ba2}", &["Hq7zXv"], "real"),
        ("list.unfinished-emoji", R, "AUTH Hq7zXv\u{1f600}", &["Hq7zXv"], "real"),
    ]
}

/// Ordinary statements and prose these rules must not take for a password (a column only
/// named like one, a placeholder, a server's own words in a comment).
pub fn ordinary() -> Vec<(&'static str, DbKind, &'static str)> {
    vec![
        ("select-hash", P, "SELECT password_hash FROM users"),
        ("select-password", P, "SELECT password FROM users"),
        ("placeholder-dollar", P, "UPDATE users SET password = $1 WHERE id = $2"),
        ("placeholder-q", M, "UPDATE users SET password = ? WHERE id = ?"),
        ("placeholder-named", P, "UPDATE users SET password = :pw WHERE id = :id"),
        ("identified-placeholder", M, "ALTER USER u IDENTIFIED BY ?"),
        ("jsonb-set-placeholder", P, "UPDATE cfg SET v = jsonb_set(v, '{smtp,password}', to_jsonb($1::text))"),
        ("json-extract", M, "SELECT JSON_EXTRACT(v, '$.smtp.password') IS NOT NULL FROM cfg"),
        ("comment-on", P, "COMMENT ON COLUMN users.password IS 'bcrypt hash'"),
        ("insert-placeholder", P, "INSERT INTO users (name, password) VALUES ($1, $2)"),
        ("insert-null", M, "INSERT INTO users (name, password) VALUES ('a', NULL)"),
        ("comment-needs", P, "-- password needs to be rotated monthly\nSELECT 1"),
        ("comment-expires", P, "-- the token expires in 1h\nSELECT now()"),
        ("comment-auth-flow", M, "-- auth flow: see docs\nSELECT 1"),
        ("comment-reset", P, "-- reset the password for user 42\nUPDATE users SET must_change = true WHERE id = 42"),
        ("comment-hashed", P, "-- passwords are hashed with sha256 and bcrypt\nSELECT 1"),
        ("comment-error", P, "-- password authentication failed for user \"app\": check pg_hba\nSELECT 1"),
        ("comment-chinese", M, "-- \u{5bc6}\u{7801}\u{5217}\u{4e0d}\u{8981}\u{5bfc}\u{51fa}\nSELECT id, name FROM users"),
        ("next-line-code", G, "// change the password\ndb.users.updateOne({_id: id}, {$set: {mustChange: true}})"),
        ("mg-projection", G, "db.users.find({}, {password: 0, token: 0})"),
        ("rd-hget", R, "HGET user:1 password"),
        ("rd-config-get", R, "CONFIG GET requirepass"),
        ("identifier", P, "SELECT identifier FROM things WHERE kind = 'x'"),
        ("bypass", M, "-- bypass the cache\nSELECT 1"),
        ("psql-password-command", P, "\\password app"),
        // None of these holds a password.
        ("comment-secret-santa", P, "-- secret santa draw\nSELECT * FROM people ORDER BY random()"),
        ("comment-token-cleanup", P, "-- token cleanup job\nDELETE FROM api_tokens WHERE created_at < now() - interval '30 days'"),
        ("comment-auth-migrate", P, "-- auth: migrate legacy users\nUPDATE users SET auth_provider = 'local' WHERE auth_provider IS NULL"),
        ("comment-secret-rotation", P, "-- secret rotation done 2024-05\nSELECT 1"),
        ("auth-schema", P, "-- auth schema with auth.users\nSELECT * FROM auth.users"),
        ("empty-encrypted", P, "SELECT count(*) FROM users WHERE encrypted_password = ''"),
        ("null-or-empty", P, "SELECT * FROM users WHERE password IS NULL OR password = ''"),
        ("identified-empty", M, "CREATE USER 'guest'@'%' IDENTIFIED BY ''"),
        ("pg-password-empty", P, "ALTER ROLE guest PASSWORD ''"),
        ("not-kept", M, db_client_lib::store::secret::NOT_KEPT),
        // A quoted name is a name, not a call.
        ("r5.ddl-backticks", M, "CREATE TABLE `tokens` (`id` int)"),
        ("r5.ddl-key", M, "CREATE TABLE `sessions` (`id` int, `token` varchar(64), KEY `idx_token` (`token`))"),
        ("r5.ddl-index-quoted", P, r#"CREATE UNIQUE INDEX "VerificationToken_token_key" ON "VerificationToken"("token")"#),
        ("r5.ddl-pat", M, "CREATE TABLE `personal_access_tokens` (`id` bigint unsigned NOT NULL AUTO_INCREMENT, `token` varchar(64) NOT NULL, UNIQUE KEY `personal_access_tokens_token_unique` (`token`))"),
        ("r5.ddl-pg-schema", P, r#"CREATE INDEX "refresh_tokens_token_idx" ON "auth"."refresh_tokens" ("token")"#),
        ("r5.ddl-index-unquoted", P, r#"CREATE INDEX ON api_tokens ("token")"#),
        ("r5.ddl-engine", M, "CREATE TABLE tokens (id int) ENGINE=InnoDB"),
        // Things like the new forms that aren't one.
        ("r5.insert-auth", M, "INSERT INTO auth (user_id, method) VALUES (1, 'otp')"),
        ("r5.html-label", M, r#"UPDATE templates SET body = '<label for="password">Your password</label>' WHERE id = 1"#),
        ("r5.input-name", M, r#"UPDATE templates SET body = '<input name="password">Remember me<br>' WHERE id = 2"#),
        ("r5.password-file", P, "-- DB_PASSWORD_FILE=/run/secrets/db\nSELECT 1"),
        ("r5.token-ttl", P, "-- TOKEN_TTL=3600\nSELECT 1"),
        ("r5.braces-object", G, "db.policies.insertOne({password: {min: 8, upper: 1}})"),
        ("r5.braces-compact", G, "db.policies.insertOne({password: {min:8}})"),
        ("r5.image-digest", P, "-- image: node:20-alpine@sha256:4f2a9c1b7e\nSELECT 1"),
        ("r5.zh-length", P, "-- 密码改成 8 位以上\nSELECT 1"),
        ("r5.zh-bcrypt", P, "-- 密码都用 bcrypt 加密\nSELECT 1"),
        ("r5.acl-getuser", R, "ACL GETUSER default"),
        ("r5.api-key-prose", P, "-- rotate the api key every 90 days\nSELECT 1"),
        ("r5.private-key-file", P, "-- private key file: see vault\nSELECT 1"),
        ("r5.primary-key", M, "ALTER TABLE t ADD PRIMARY KEY (id)"),
    ]
}

/// A server's own error messages, as servers write them: kept as written.
pub fn server_errors() -> Vec<&'static str> {
    vec![
        "Access denied for user 'root'@'172.17.0.1' (using password: YES)",
        "Access denied for user 'root'@'localhost' (using password: NO)",
        "password authentication failed for user \"app\"",
        "WRONGPASS invalid username-password pair or user is disabled.",
        "NOAUTH Authentication required.",
        "ERR AUTH <password> called without any password configured for the default user. Are you sure your configuration is correct?",
        "Authentication failed.",
        "Your password does not satisfy the current policy requirements",
        "You must reset your password using ALTER USER statement before executing this statement.",
        "Plugin caching_sha2_password could not be loaded",
        "Authentication plugin 'caching_sha2_password' reported error: Authentication requires secure connection.",
        "SCRAM authentication requires libpq version 10 or above",
        "fe_sendauth: no password supplied",
        "column \"token\" does not exist",
        "Unknown column 'auth_token' in 'field list'",
        "duplicate key value violates unique constraint \"users_token_key\"",
        "Duplicate entry 'abc123' for key 'users.token'",
        "Data too long for column 'password' at row 1",
        "null value in column \"password_hash\" violates not-null constraint",
        "relation \"api_tokens\" does not exist",
        "Table 'app.passwords' doesn't exist",
        "E11000 duplicate key error collection: app.users index: token_1 dup key: { token: \"abc123\" }",
        "Command failed: secret: field is required",
        "ERR wrong number of arguments for 'auth' command",
    ]
}

/// One text of the table in `round4.tsv` (its first lines say
/// what the columns are).
pub struct Listed {
    pub set: String,
    pub id: String,
    pub kind: DbKind,
    pub class: String,
    /// `expected`: a password is in it (`secret`) or not (`ordinary`).
    pub secret: bool,
    /// `ok`, `limit` (a password missed, known) or `known-fp` (an ordinary text taken, known).
    pub status: String,
    /// The text as listed, with `@Z@` / `@A@` for the passwords: what a message prints.
    pub raw: String,
    /// The text with the passwords put in.
    pub text: String,
}

/// The made-up passwords put in for `@Z@` and `@A@`, built when the test runs (none is
/// written in the repository).
pub fn table_pw() -> (String, String) {
    (["Hq7", "zXv"].concat(), ["Wm4", "pRt"].concat())
}

/// `\n`, `\t`, `\\` in the table's text.
fn unescape(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    let mut it = t.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Every text of `round4.tsv`.
pub fn table() -> Vec<Listed> {
    read_table(include_str!("round4.tsv"))
}

/// Every text of `round5.tsv` (a note where `round4.tsv` has its class).
pub fn table5() -> Vec<Listed> {
    read_table(include_str!("round5.tsv"))
}

/// The rows of a table, its columns found by the header's names (`set`, `id`, `kind`, `class` or
/// `note`, `expected`, `status`, `text`).
fn read_table(src: &str) -> Vec<Listed> {
    let (z, a) = table_pw();
    let mut rows = Vec::new();
    let mut cols: Vec<&str> = Vec::new();
    for line in src.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("set\t") {
            cols = line.split('\t').collect();
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        assert_eq!(f.len(), cols.len(), "{line}");
        let col = |name: &str| cols.iter().position(|&c| c == name).map(|i| f[i]);
        let kind = match col("kind").unwrap_or_default() {
            "mysql" => DbKind::Mysql,
            "postgres" => DbKind::Postgres,
            "sqlite" => DbKind::Sqlite,
            "mongodb" => DbKind::Mongodb,
            "redis" => DbKind::Redis,
            k => panic!("kind {k}: {line}"),
        };
        let expected = col("expected").unwrap_or_default();
        assert!(matches!(expected, "secret" | "ordinary"), "{line}");
        let raw = unescape(col("text").expect("text"));
        rows.push(Listed {
            set: col("set").unwrap_or_default().into(),
            id: col("id").unwrap_or_default().into(),
            kind,
            class: col("class").or_else(|| col("note")).unwrap_or_default().into(),
            secret: expected == "secret",
            status: col("status").unwrap_or_default().into(),
            text: raw.replace("@Z@", &z).replace("@A@", &a),
            raw,
        });
    }
    rows
}
