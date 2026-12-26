//! A statement holding a password fails on a real
//! server; its error, as 报告问题 would show it with 放进数据库原样的报错文字 ticked, has no
//! password: the command sent one, so the text isn't attached ("原文里可能有密码，没有附上"), or
//! what the rules find in the text is hidden. The password is the made-up "hunter2"; nothing here
//! is created on the servers (every statement fails), and what is printed has no password.
//!   TEST_MYSQL_URL, TEST_PG_URL, TEST_REDIS_URL, TEST_MONGO_URL (SKIPPED when unset)
#![allow(clippy::disallowed_methods)]

#[path = "backup_common/mod.rs"]
mod backup_common;

use backup_common::{mongo_from_env, mysql_from_env, pg_from_env, redis_from_env, skipped, Env};
use db_client_lib::drivers::keyvalue::Resp;
use db_client_lib::drivers::DbKind;
use db_client_lib::report::{raw_for, PageError, Places, WITHHELD};

fn places() -> Places {
    Places { home: "/Users/someone".into(), local_app_data: None, user: Some("someone".into()), windows: false }
}

/// As `src/lib/report.ts` notes it: the error's message and detail; what the command sent.
fn shown(message: &str, sent: &str) -> String {
    let e = PageError { command: "execute".into(), kind: "query".into(), message: Some(message.into()), sent: vec!["conn-id".into(), sent.into()], ..Default::default() };
    raw_for(&e, &places()).unwrap_or_default()
}

fn check(kind: DbKind, sent: &str, message: &str, withheld: bool) {
    let got = shown(message, sent);
    let safe = |t: &str| t.replace("hunter2", "<pw>");
    println!("{kind:?} {}\n  server: {}\n  report: {}", safe(sent), safe(message), got);
    assert!(!got.contains("hunter2"), "{kind:?} {}: the password is in the report", safe(sent));
    if withheld {
        assert_eq!(got, WITHHELD, "{kind:?} {}", safe(sent));
    }
}

fn error_text(e: &db_client_lib::error::DbError) -> String {
    [Some(e.message.clone()), e.detail.clone()].into_iter().flatten().collect::<Vec<_>>().join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_statements_with_passwords_on_real_servers() {
    let env = Env::new();
    let mut ran = 0;

    // MySQL 8.4 (two statements) and PostgreSQL (`syntax error at or near "…"` quotes the
    // password itself): the statements held one, so no text at all.
    let mut sql: Vec<(String, DbKind, &str)> = Vec::new();
    match mysql_from_env() {
        Some((cfg, pw)) => {
            let id = env.add(cfg, pw).await;
            sql.push((id.clone(), DbKind::Mysql, "ALTER USR v117_nobody IDENTIFIED BY 'hunter2'"));
            sql.push((id.clone(), DbKind::Mysql, "CREATE USER v117_x IDENTIFIED BY hunter2"));
            sql.push((id, DbKind::Mysql, "SET PASSWORD FOR v117_nobody@'%' = 'hunter2"));
        }
        None => skipped("report_passwords mysql", "TEST_MYSQL_URL not set"),
    }
    match pg_from_env() {
        Some((cfg, pw)) => {
            let id = env.add(cfg, pw).await;
            sql.push((id.clone(), DbKind::Postgres, "ALTER ROLE v117_x WITH PASSWORD hunter2"));
            sql.push((id, DbKind::Postgres, "CREAT ROLE v117_x PASSWORD 'hunter2'"));
        }
        None => skipped("report_passwords postgres", "TEST_PG_URL not set"),
    }
    for (id, kind, statement) in sql {
        let c = env.state.open_dedicated(&id, None).await.unwrap();
        let e = c.relational().unwrap().execute(statement, 10).await.expect_err("fails");
        check(kind, statement, &error_text(&e), true);
        let _ = c.base().close().await;
        ran += 1;
    }

    // Redis: the console's AUTH is refused; a mistyped AUTH / CONFIG SET requirepass can't be
    // recognized as one, so the server's text is kept, without the arguments it quotes. (The
    // console's error replies are answers, not failed commands: they aren't in the report at
    // all; read here as if they were.)
    match redis_from_env() {
        Some((cfg, pw, _)) => {
            let id = env.add(cfg, pw).await;
            let c = env.state.open_dedicated(&id, None).await.unwrap();
            let kv = c.key_value().unwrap().clone();
            for (line, withheld) in [
                ("AUTH hunter2", true),
                ("AUTH default hunter2", true),
                ("AUHT hunter2", false),
                ("CONFIG SET requirepas hunter2", false),
                ("CONFIG SETT requirepass hunter2", true),
                ("CONFIG SET requirepass", false),
            ] {
                let text = match kv.command(13, line).await {
                    Ok(r) => match r.reply {
                        Resp::Error { v } => v,
                        other => panic!("{line}: not an error: {other:?}"),
                    },
                    Err(e) => error_text(&e),
                };
                check(DbKind::Redis, line, &text, withheld);
                ran += 1;
            }
            let _ = c.base().close().await;
        }
        None => skipped("report_passwords redis", "TEST_REDIS_URL not set"),
    }

    // MongoDB: createUser with a role that isn't there fails (no user made).
    match mongo_from_env() {
        Some((cfg, pw, _)) => {
            let id = env.add(cfg, pw).await;
            let c = env.state.open_dedicated(&id, None).await.unwrap();
            let doc = c.document().unwrap().clone();
            for statement in [
                "db.runCommand({createUser: 'v117_x', pwd: 'hunter2', roles: ['v117_nope']})",
                "db.createUser({user: 'v117_x', pwd: 'hunter2', roles: ['v117_nope']})",
                "db.runCommand({updateUser: 'v117_nobody', pwd: 'hunter2'})",
            ] {
                let e = doc.execute("v117_report", statement, 10).await.expect_err("fails");
                check(DbKind::Mongodb, statement, &error_text(&e), true);
                ran += 1;
            }
            let _ = c.base().close().await;
        }
        None => skipped("report_passwords mongodb", "TEST_MONGO_URL not set"),
    }

    // A connection string with the password in it (connection errors): not attached either.
    let got = shown("could not connect to server: Connection refused", "postgres://v117:hunter2@127.0.0.1:1/x");
    assert_eq!(got, WITHHELD);
    println!("{ran} statements on servers");
}
