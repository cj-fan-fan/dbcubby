//! Whether a backup is from the database a connection leads to now: also the SSH servers on the
//! way, a MongoDB connection string, and a Redis cluster or sentinels count. Restoring into
//! another one asks for its name.
#![allow(clippy::disallowed_methods)]

mod backup_common;
use backup_common::*;

use db_client_lib::backup::model::Origin;
use db_client_lib::drivers::DbKind;
use db_client_lib::store::config::{ConnectionConfig, RedisMode, RedisTopology, SshConfig, SshHop, SslMode, TlsFiles};

fn hop(user: &str, host: &str) -> SshHop {
    SshHop { user: user.into(), host: host.into(), ..Default::default() }
}

fn through(server: SshHop, jumps: Vec<SshHop>) -> ConnectionConfig {
    let mut c = direct();
    c.ssh = Some(SshConfig { enabled: true, server, jumps, ..Default::default() });
    c
}

fn direct() -> ConnectionConfig {
    let mut c = config(DbKind::Postgres);
    c.id = "c1".into();
    c.host = Some("localhost".into());
    c.port = Some(5432);
    c
}

fn same(then: &ConnectionConfig, now: &ConnectionConfig) -> bool {
    let at = |c| Origin::of(c, Some("app"));
    let (a, b) = (at(then).same_place(&at(now)), at(now).same_place(&at(then)));
    assert_eq!(a, b, "both ways");
    a
}

#[test]
fn another_ssh_server_is_another_place() {
    let a = through(hop("deploy", "bastion-a"), vec![]);
    assert!(!same(&a, &through(hop("deploy", "bastion-b"), vec![])));
    let far = |second: &str| through(hop("deploy", "inner"), vec![hop("me", "edge"), hop("me", second)]);
    assert!(!same(&far("middle-a"), &far("middle-b")), "the second one of three");
    assert!(!same(&direct(), &a), "straight, then through a tunnel");
    let mut off = a.clone();
    off.ssh.as_mut().unwrap().enabled = false;
    assert!(!same(&a, &off), "the tunnel switched off");
}

#[test]
fn the_same_way_is_the_same_place() {
    let a = through(hop("deploy", "bastion-a"), vec![hop("me", "edge")]);
    let mut again = a.clone();
    again.id = "c9".into();
    again.name = "another name".into();
    again.user = Some("another account".into());
    // How it signs in and what it checks isn't where it goes.
    again.ssl_mode = Some(SslMode::VerifyFull);
    again.tls = Some(TlsFiles { ca_file: Some("/ca.pem".into()), ..Default::default() });
    let ssh = again.ssh.as_mut().unwrap();
    ssh.server.port = Some(22);
    ssh.server.key_file = Some("/key".into());
    ssh.keepalive_secs = Some(5);
    assert!(same(&a, &again));
    assert!(same(&direct(), &direct()));
}

#[test]
fn mongodb_connection_strings() {
    let at = |uri: &str| {
        let mut c = config(DbKind::Mongodb);
        c.id = "c1".into();
        c.uri = Some(uri.into());
        // Left from before the connection string: not used.
        c.host = Some("old".into());
        c.port = Some(1);
        c
    };
    let a = at("mongodb://ann@db1:27017,DB2/shop?replicaSet=rs");
    assert!(!same(&a, &at("mongodb://ann@db1:27017,db3/shop?replicaSet=rs")));
    assert!(!same(&a, &at("mongodb://ann@db1:27018,db2/shop?replicaSet=rs")));
    assert!(!same(&at("mongodb+srv://c0.example.net/"), &at("mongodb+srv://c1.example.net/")));
    assert!(!same(&at("mongodb+srv://c0.example.net/"), &at("mongodb://c0.example.net/")));
    let mut by_host = a.clone();
    by_host.uri = None;
    assert!(!same(&a, &by_host));
    for b in ["mongodb://bob:pw@db2:27017,db1/other?tls=true", "MongoDB://db1, db2:27017"] {
        let mut b = at(b);
        b.host = None;
        assert!(same(&a, &b), "{:?}", b.uri);
    }
    // Can't be read: not the same as anything.
    for odd in ["mongodb://", "db1:27017", "mongodb://ann:1234/x@db1/shop", "mongodb://ann:1234?x@db1/shop", "mongodb://db1:port/"] {
        assert!(!same(&at(odd), &at(odd)), "{odd}");
        assert!(!same(&at(odd), &by_host), "{odd}");
        let kept = serde_json::to_string(&Origin::of(&at(odd), None)).unwrap();
        assert!(!kept.contains("1234") && !kept.contains("ann"), "{kept}");
    }
    let kept = serde_json::to_string(&Origin::of(&at("mongodb://bob:pw%40x@db1/other?authSource=zz"), None)).unwrap();
    assert!(!["bob", "pw", "other", "zz"].iter().any(|w| kept.contains(w)), "{kept}");
}

#[test]
fn redis_clusters_and_sentinels() {
    let at = |mode, nodes: &[&str], master: Option<&str>| {
        let mut c = config(DbKind::Redis);
        c.id = "c1".into();
        c.host = Some("localhost".into());
        c.port = Some(6379);
        c.redis = Some(RedisTopology { mode, nodes: nodes.iter().map(|n| n.to_string()).collect(), master_name: master.map(Into::into) });
        c
    };
    use RedisMode::{Cluster, Sentinel};
    let s = at(Sentinel, &["s1", "s2:26379"], Some("orders"));
    assert!(!same(&s, &at(Sentinel, &["s1", "s2:26379"], Some("users"))));
    assert!(!same(&s, &at(Sentinel, &["s1", "s3"], Some("orders"))));
    assert!(same(&s, &at(Sentinel, &["S2,s1:26379"], Some("orders"))));
    let c = at(Cluster, &["n1:7000", "n2:7000"], None);
    assert!(!same(&c, &at(Cluster, &["n1:7000", "n3:7000"], None)));
    assert!(!same(&c, &at(Cluster, &["n1:7001", "n2:7000"], None)));
    assert!(same(&c, &at(Cluster, &["n2:7000", "n1:7000"], None)));
    let mut one = c.clone();
    one.redis = None;
    assert!(!same(&c, &one), "a cluster, then one server");
    // A whole URL as a node, with its password.
    let odd = at(Cluster, &["redis://:secret@n1:7000"], None);
    assert!(!same(&odd, &odd));
    assert!(!serde_json::to_string(&Origin::of(&odd, None)).unwrap().contains("secret"));
}

/// A provider's shared address, or a pooler of one's own: the account says which project it is.
#[test]
fn projects_behind_one_address() {
    let at = |kind, host: &str, user: &str| {
        let mut c = direct();
        c.kind = kind;
        c.host = Some(host.into());
        c.user = Some(user.into());
        c
    };
    use DbKind::{Mysql, Postgres};
    let asks = |kind, host: &str, a: &str, b: &str| {
        assert!(same(&at(kind, host, a), &at(kind, host, a)), "{host} {a}");
        let asks = !same(&at(kind, host, a), &at(kind, host, b));
        // A backup of before doesn't say the account.
        let old = Origin { user: None, ..Origin::of(&at(kind, host, a), Some("app")) };
        assert_eq!(!old.same_place(&Origin::of(&at(kind, host, b), Some("app"))), asks, "old, {host}");
        asks
    };
    assert!(asks(Postgres, "aws-0-eu-west-1.pooler.supabase.com", "postgres.aaa", "postgres.bbb"));
    assert!(asks(Postgres, "pooler.internal", "postgres.aaa", "postgres.bbb"), "a Supavisor of one's own");
    assert!(asks(Mysql, "aws.connect.psdb.cloud", "one", "two"));
    assert!(asks(Mysql, "gateway01.eu-central-1.prod.aws.tidbcloud.com", "3pTAoNNegb47Uc8.root", "4aBcDeFgHiJkLmN.root"));
    // Prisma Postgres: accounts without a dot, the database is always called the same.
    for host in ["db.prisma.io", "pooled.db.prisma.io", "Pooled.DB.Prisma.IO"] {
        assert!(asks(Postgres, host, "0f1e2d3c", "a9b8c7d6"), "{host}");
    }
    for host in ["notdb.prisma.io", "db.prisma.io.example", "www.prisma.io"] {
        assert!(!asks(Postgres, host, "0f1e2d3c", "a9b8c7d6"), "{host}");
    }
    for host in ["localhost", "db.aaa.supabase.co", "ep-cool-1.eu-central-1.aws.neon.tech", "evilpooler.supabase.com.example", "notpsdb.cloud"] {
        assert!(!asks(Postgres, host, "ann", "bob"), "{host}");
    }
    assert!(!same(&at(Postgres, "h", "ann"), &at(Postgres, "h", "postgres.aaa")), "one of them has a dot");
    // A connection string: its servers say enough, its account isn't kept.
    let mut m = at(DbKind::Mongodb, "h", "ann.lee");
    m.uri = Some("mongodb://ann.lee@db1/shop".into());
    assert_eq!(Origin::of(&m, None).user, None);
}

/// A pooler like Supabase's: one address, the project is in the account (`x.a`, `x.b`).
async fn pooler(a: u16, b: u16) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                loop {
                    let n = s.read_u32().await.ok()? as usize;
                    let mut hello = vec![0; n - 4];
                    s.read_exact(&mut hello).await.ok()?;
                    match n {
                        8 => s.write_all(b"N").await.ok()?, // no TLS
                        16 => return None::<()>,            // cancel
                        _ => {
                            let text: Vec<String> = hello[4..].split(|c| *c == 0).map(|p| String::from_utf8_lossy(p).into_owned()).collect();
                            let mut to = a;
                            let mut out = hello[..4].to_vec();
                            for kv in text.chunks(2).take_while(|kv| kv.len() == 2 && !kv[0].is_empty()) {
                                let mut v = kv[1].clone();
                                if kv[0] == "user" {
                                    let (user, project) = kv[1].rsplit_once('.')?;
                                    to = if project == "b" { b } else { a };
                                    v = user.to_owned();
                                }
                                out.extend([kv[0].as_bytes(), b"\0", v.as_bytes(), b"\0"].concat());
                            }
                            out.push(0);
                            let mut d = tokio::net::TcpStream::connect(("127.0.0.1", to)).await.ok()?;
                            d.write_u32(out.len() as u32 + 4).await.ok()?;
                            d.write_all(&out).await.ok()?;
                            let _ = tokio::io::copy_bidirectional(&mut s, &mut d).await;
                            return None;
                        }
                    }
                }
            });
        }
    });
    port
}

/// A backup of one project, the connection then changed to the other behind the same address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_project_behind_the_same_pooler_asks_for_the_name() {
    let supa = std::env::var("TEST_SUPA_PG_URL").ok().filter(|u| !u.is_empty()).and_then(|u| pg_from(&u));
    let (Some((c1, p1)), Some((c2, p2))) = (pg_from_env(), supa) else {
        return skipped("backup_place pooler", "needs TEST_PG_URL and TEST_SUPA_PG_URL");
    };
    let dbn = format!("win_{}", short());
    let env = Env::new();
    let (a1, a2) = (env.add(c1.clone(), p1.clone()).await, env.add(c2.clone(), p2.clone()).await);
    for (admin, v) in [(&a1, "A"), (&a2, "B")] {
        env.tab(admin).await.ok(&format!("CREATE DATABASE {dbn}")).await;
        let own = ConnectionConfig { id: String::new(), database: Some(dbn.clone()), ..env.state.store.get(admin).await.unwrap() };
        let pw = if v == "A" { &p1 } else { &p2 };
        let own = env.add(own, pw.clone()).await;
        let t = env.tab(&own).await;
        t.ok("CREATE TABLE t (id int PRIMARY KEY, v text)").await;
        t.ok(&format!("INSERT INTO t SELECT i, '{v}' FROM generate_series(1, 5) i")).await;
        env.state.disconnect(&own).await;
    }
    let port = pooler(c1.port.unwrap_or(5432), c2.port.unwrap_or(5432)).await;
    let behind = |c: &ConnectionConfig, project: &str| ConnectionConfig {
        host: Some("127.0.0.1".into()),
        port: Some(port),
        ssl_mode: Some(SslMode::Disable),
        user: Some(format!("{}.{project}", c.user.clone().unwrap())),
        database: Some(dbn.clone()),
        ..c.clone()
    };
    let id = env.add(behind(&c1, "a"), p1.clone()).await;
    let snap = db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, &id).await.unwrap();
    let req = env.request(&id, &snap);
    assert!(env.preview(&req).await.other_place.is_none());
    env.state.disconnect(&id).await;
    env.add(ConnectionConfig { id: id.clone(), ..behind(&c2, "b") }, p2.clone()).await;
    let p = env.preview(&req).await;
    let place = p.other_place.expect("another project");
    assert!(place.from.contains(".a ·") && place.to.contains(".b ·"), "{place:?}");
    let err = db_client_lib::commands::backup::backup_restore_in(&env.state, &req).await.unwrap_err();
    assert!(err.code.as_deref().is_some_and(|c| c.contains("CONFIRM")), "{err} {:?}", err.code);
    assert_eq!(env.tab(&id).await.rows("SELECT DISTINCT v FROM t").await, [["B"]], "untouched");
    env.state.disconnect(&id).await;
    for admin in [&a1, &a2] {
        env.tab(admin).await.ok(&format!("DROP DATABASE {dbn} WITH (FORCE)")).await;
    }
}

/// The same backup, restored after the connection string was pointed at another host.
#[tokio::test]
async fn a_restore_into_another_mongodb_asks_for_the_name() {
    use mongodb::bson::{doc, Document};
    let Some((mut cfg, pw, url)) = mongo_from_env() else { return skipped("backup_place mongodb", "TEST_MONGO_URL not set") };
    let dbn = format!("win_{}", short());
    cfg.database = Some(dbn.clone());
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let db = mongodb::Client::with_uri_str(&url).await.unwrap().database(&dbn);
    db.collection::<Document>("c").insert_one(doc! { "n": 1 }).await.unwrap();
    let snap = db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, &id).await.unwrap();
    let req = env.request(&id, &snap);
    assert!(env.preview(&req).await.other_place.is_none());
    // Another name of this computer: for DBCubby another server.
    let mut cfg = env.state.store.get(&id).await.unwrap();
    let uri = cfg.uri.clone().unwrap();
    let moved = if uri.contains("localhost") { uri.replace("localhost", "127.0.0.1") } else { uri.replace("127.0.0.1", "localhost") };
    assert_ne!(uri, moved);
    cfg.uri = Some(moved);
    env.state.store.upsert(cfg).await.unwrap();
    let p = env.preview(&req).await;
    let err = db_client_lib::commands::backup::backup_restore_in(&env.state, &req).await;
    db.drop().await.unwrap();
    let place = p.other_place.expect("another place");
    assert_ne!(place.from, place.to, "the question says what is different");
    assert!(place.from.contains("mongodb://") && !place.from.contains('@'), "{}", place.from);
    assert_eq!(err.unwrap_err().code.as_deref(), Some("BACKUP_CONFIRM"));
}
