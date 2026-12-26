//! 1.17.0: `SET @p = '…'; CREATE USER x IDENTIFIED BY @p`
//! run with 全部执行 is two history entries (the editor runs the statements one by one): the
//! `CREATE USER` one was replaced, the `SET` one kept as typed, the password with it. Now the
//! entries of the connection setting a variable used where a password goes are replaced too:
//! run together (one right after the other, recorded at the same time on two threads) and
//! apart (later, on another tab of the same connection). The password is made up at run time;
//! the account `v117_uv_*` is dropped at the end (MySQL refuses `IDENTIFIED BY @p`, so it is
//! never made: the history keeps failed statements too).
//!   TEST_MYSQL_URL (SKIPPED when unset)
#![allow(clippy::disallowed_methods)]

#[path = "backup_common/mod.rs"]
mod backup_common;

use backup_common::{mysql_from_env, short, skipped, Env};
use db_client_lib::commands::query::execute_in;
use db_client_lib::store::history::HistoryQuery;
use db_client_lib::store::secret::NOT_KEPT;

/// The connection's history, oldest first, once it has `n` entries (they are recorded on
/// blocking threads).
async fn history(env: &Env, conn: &str, n: usize) -> Vec<String> {
    for _ in 0..100 {
        let l = env.state.history.list(&HistoryQuery { conn_id: Some(conn.into()), limit: Some(100), ..Default::default() }).unwrap();
        if l.len() >= n {
            return l.into_iter().rev().map(|e| e.statement).collect();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the history has fewer than {n} entries");
}

fn holds(env: &Env, needle: &str) -> Vec<String> {
    let mut found = Vec::new();
    for f in ["history.sqlite", "history.sqlite-wal", "history.sqlite-journal"] {
        if let Ok(b) = std::fs::read(env.dir.join(f)) {
            if b.windows(needle.len()).any(|w| w == needle.as_bytes()) {
                found.push(f.to_owned());
            }
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_variable_set_then_used_for_a_password() {
    let Some((cfg, pw)) = mysql_from_env() else {
        skipped("user_variables", "TEST_MYSQL_URL not set");
        return;
    };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let secret = ["Hq7", "zXv", &short()[..4]].concat();
    let other = ["Wm4", "pRt", &short()[..4]].concat();
    let user = format!("v117_uv_{}", short());
    let mask = |t: &str| t.replace(&secret, "<pw>").replace(&other, "<other>");
    let run = async |sid: &str, sql: String| {
        let r = execute_in(&env.state, sid, sql.clone(), Some(10), false, None).await;
        println!("{} -> {}", mask(&sql), if r.is_ok() { "ok".into() } else { mask(&r.err().unwrap().message) });
    };

    // Together: as 全部执行 runs them, one right after the other.
    let a = env.tab(&id).await;
    run(&a.sid, format!("SET @p = '{secret}'")).await;
    run(&a.sid, format!("CREATE USER {user} IDENTIFIED BY @p")).await;
    let h = history(&env, &id, 2).await;
    assert_eq!(h, [NOT_KEPT, NOT_KEPT], "{:?}", h.iter().map(|t| mask(t)).collect::<Vec<_>>());

    // Apart: set on its own, something else, then used on another tab of the connection;
    // `:=`, the name in other letters' case.
    let b = env.tab(&id).await;
    run(&b.sid, format!("SET @Q := '{secret}'")).await;
    run(&b.sid, "SELECT 1".into()).await;
    let _ = history(&env, &id, 4).await;
    let c = env.tab(&id).await;
    run(&c.sid, format!("ALTER USER {user} IDENTIFIED BY @q")).await;
    let h = history(&env, &id, 5).await;
    assert_eq!(h[2..], [NOT_KEPT, "SELECT 1", NOT_KEPT], "{:?}", h.iter().map(|t| mask(t)).collect::<Vec<_>>());

    // Two variables in one statement, one used where a password goes: the statement setting
    // both is replaced; `@uid` used in a WHERE is not, nor what sets it.
    run(&c.sid, format!("SET @n = 3, @p2 = '{other}'")).await;
    run(&c.sid, "SET @uid = 5".into()).await;
    run(&c.sid, "SELECT @uid, @n".into()).await;
    run(&c.sid, format!("SET PASSWORD FOR {user} = @p2")).await;
    run(&c.sid, "SET @n = 4".into()).await;
    let h = history(&env, &id, 10).await;
    assert_eq!(h[5..], [NOT_KEPT, "SET @uid = 5", "SELECT @uid, @n", NOT_KEPT, "SET @n = 4"], "{:?}", h.iter().map(|t| mask(t)).collect::<Vec<_>>());

    run(&c.sid, format!("DROP USER IF EXISTS {user}")).await;
    let _ = history(&env, &id, 11).await;
    assert!(holds(&env, &secret).is_empty(), "the password is in {:?}", holds(&env, &secret));
    assert!(holds(&env, &other).is_empty(), "the second password is in {:?}", holds(&env, &other));
    // The files are read (a word kept as typed is found).
    assert!(!holds(&env, "SET @uid = 5").is_empty());
}

/// A MySQL / MariaDB connection from `var` (a URL), as [`mysql_from_env`] reads `TEST_MYSQL_URL`.
fn mysql_from(var: &str) -> Option<(db_client_lib::store::config::ConnectionConfig, Option<String>)> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let opts = mysql_async::Opts::from_url(url.split('?').next().unwrap_or(&url)).expect(var);
    let mut cfg = backup_common::config(db_client_lib::drivers::DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = opts.db_name().map(str::to_owned);
    Some((cfg, opts.pass().map(str::to_owned)))
}

/// What MySQL and MariaDB really run, checked on a real server and not only as text (two ways a
/// password in a variable reaches the server): a statement put together and
/// prepared, `CONCAT('CREATE USER … IDENTIFIED BY ''', @p, '''')`; MariaDB's `SET PASSWORD FOR
/// … = PASSWORD(@p)` (refused by the server) and the same put together. As the root user, so they do run: the account `v117_uv_*` is made, then
/// dropped. The entry setting the password is replaced; what prepares and runs it, and the
/// statements with a number, are kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn statements_that_really_run() {
    let mut ran = 0;
    for (var, mariadb) in [("TEST_MYSQL_ROOT_URL", false), ("TEST_MARIADB_URL", true)] {
        let Some((cfg, pw)) = mysql_from(var) else {
            skipped("user_variables statements_that_really_run", &format!("{var} not set"));
            continue;
        };
        let env = Env::new();
        let id = env.add(cfg, pw).await;
        let secret = ["Hq7", "zXv", &short()[..4]].concat();
        let user = format!("v117_uv_{}", short());
        let mask = |t: &str| t.replace(&secret, "<pw>");
        let tab = env.tab(&id).await;
        let run = async |sql: String| {
            let r = execute_in(&env.state, &tab.sid, sql.clone(), Some(10), false, None).await;
            println!("{var}: {} -> {}", mask(&sql), match &r {
                Ok(_) => "ok".to_owned(),
                Err(e) => mask(&e.message),
            });
            r.is_ok()
        };
        let mut want: Vec<&str> = Vec::new();
        assert!(run(format!("SET @p = '{secret}'")).await);
        want.push(NOT_KEPT);
        assert!(run(format!("SET @s = CONCAT('CREATE USER {user} IDENTIFIED BY ''', @p, '''')")).await);
        want.push(NOT_KEPT);
        assert!(run("PREPARE st FROM @s".into()).await);
        want.push("PREPARE st FROM @s");
        assert!(run("EXECUTE st".into()).await, "the account is made");
        want.push("EXECUTE st");
        assert!(run("DEALLOCATE PREPARE st".into()).await);
        want.push("DEALLOCATE PREPARE st");
        assert!(run("SET @uid = 5".into()).await);
        want.push("SET @uid = 5");
        let changed = if mariadb {
            // MariaDB 11.8 takes no variable in `SET PASSWORD … = PASSWORD(@p2)` either (a syntax
            // error; the history keeps failed statements too): what runs is the statement put
            // together, `PASSWORD('…')` inside it.
            assert!(run(format!("SET @p2 := '{secret}x'")).await);
            want.push(NOT_KEPT);
            let refused = !run(format!("SET PASSWORD FOR {user} = PASSWORD(@p2)")).await;
            want.push(NOT_KEPT);
            // Kept: it holds the variable's name, not the password (the rules don't take it).
            let together = format!("SET @s2 = CONCAT('SET PASSWORD FOR {user} = PASSWORD(''', @p2, ''')')");
            assert!(run(together.clone()).await);
            want.push(Box::leak(together.into_boxed_str()));
            assert!(run("PREPARE st2 FROM @s2".into()).await);
            want.push("PREPARE st2 FROM @s2");
            let ok = run("EXECUTE st2".into()).await;
            want.push("EXECUTE st2");
            refused && ok
        } else {
            true
        };
        let dropped = run(format!("DROP USER {user}")).await;
        let drop_text = format!("DROP USER {user}");
        want.push(&drop_text);
        let h = history(&env, &id, want.len()).await;
        assert!(changed && dropped, "{var}: the password set, the account dropped");
        assert_eq!(h, want, "{var}: {:?}", h.iter().map(|t| mask(t)).collect::<Vec<_>>());
        assert!(holds(&env, &secret).is_empty(), "{var}: the password is in {:?}", holds(&env, &secret));
        ran += 1;
    }
    println!("ran on {ran} servers");
}

/// The file kept for the next start (`open_tabs.json`), in the same reproduction: 查询 2 runs `SET @p = '…'` alone and is written as it is (nothing
/// uses `@p` yet); 查询 3 then runs `CREATE USER … IDENTIFIED BY @p` (refused by MySQL, recorded
/// all the same) before its text is handed over. The file is written again when the history
/// notes the variable, not at the next edit or quit; the hand-over with both tabs keeps neither
/// text. `SET @uid = 5` with a query using `@uid` stays kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_reopened_tabs_after_a_variable_is_used() {
    use db_client_lib::store::open_tabs::{OpenTabs, Put};
    let Some((cfg, pw)) = mysql_from_env() else {
        skipped("user_variables (open tabs)", "TEST_MYSQL_URL not set");
        return;
    };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let secret = ["Hq7", "zXv", &short()[..4]].concat();
    let user = format!("v117_uv_{}", short());
    let dir = env.dir.join("tabs");
    std::fs::create_dir_all(&dir).unwrap();
    let tabs = OpenTabs::new(&dir);
    tabs.link(env.state.linked.clone());
    let _ = tabs.load();
    let file = || std::fs::read_to_string(dir.join("open_tabs.json")).unwrap();
    let tab = |text: &str| serde_json::json!({ "kind": "query", "connId": id, "dbKind": "mysql", "text": text });
    let put = |texts: &[&str]| tabs.put(Put { active: Some(0), tabs: texts.iter().map(|t| tab(t)).collect(), now: false });
    let set = format!("SET @p = '{secret}'");

    let q2 = env.tab(&id).await;
    assert!(execute_in(&env.state, &q2.sid, set.clone(), Some(10), false, None).await.is_ok());
    put(&[&set, ""]);
    tabs.write_now(false);
    assert!(file().contains(&secret), "nothing uses @p yet: kept as it is");

    let q3 = env.tab(&id).await;
    let create = format!("CREATE USER {user} IDENTIFIED BY @p");
    let refused = execute_in(&env.state, &q3.sid, create.clone(), Some(10), false, None).await.is_err();
    let _ = history(&env, &id, 2).await;
    let mut gone = false;
    for _ in 0..100 {
        if !file().contains(&secret) {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(gone, "written again when the history noted @p");
    put(&[&set, &create]);
    tabs.write_now(false);
    let v: serde_json::Value = serde_json::from_str(&file()).unwrap();
    assert_eq!((v["tabs"][0]["notSaved"].as_str(), v["tabs"][1]["notSaved"].as_str()), (Some("password"), Some("password")));
    assert_eq!(file().matches(&secret).count(), 0);
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains(".tmp-")).collect();
    assert!(left.is_empty(), "no temporary file left");

    put(&["SET @uid = 5", "SELECT * FROM t WHERE id = @uid"]);
    tabs.write_now(false);
    let v: serde_json::Value = serde_json::from_str(&file()).unwrap();
    assert_eq!((v["tabs"][0]["text"].as_str(), v["tabs"][1]["text"].as_str()), (Some("SET @uid = 5"), Some("SELECT * FROM t WHERE id = @uid")));
    println!("CREATE USER … IDENTIFIED BY @p refused by the server: {refused}; open_tabs.json holds the password 0 times");
    let _ = execute_in(&env.state, &q3.sid, format!("DROP USER IF EXISTS {user}"), Some(10), false, None).await;
}
