//! Edge cases of the project scan (1.11.0): input that is deep, self-referencing or huge, where a
//! password may end up, development or production, odd files and paths, what 1.10.0 reads of a
//! saved connection, plus a fixed-seed fuzz run over every parser. No database needed.
//!
//! Test folders are `n111_*` under the system temp folder, removed at the end.
#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use db_client_lib::commands::project::parse_connection_string;
use db_client_lib::project::budget::{Budget, Stop};
use db_client_lib::project::connstr::{self, ParseFailure};
use db_client_lib::project::scan::{self, FoundView, PathKind, ProblemCode, ScanError};
use db_client_lib::project::{envfile, frameworks};
use db_client_lib::store::config::{ConfigStore, Environment};

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("n111_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn w(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

/// Scans on a thread with tokio's blocking-thread stack (2 MiB), as the app does.
fn scan_2mb(root: &Path) -> (Result<Vec<FoundView>, String>, Duration) {
    let root = root.to_owned();
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            let t = Instant::now();
            let r = scan::scan(&root, &AtomicBool::new(false));
            let v = r.map(|r| r.found.iter().map(|f| f.view()).collect()).map_err(|e| format!("{e:?}"));
            (v, t.elapsed())
        })
        .unwrap()
        .join()
        .expect("the scan crashed its thread")
}

fn views(root: &Path) -> Vec<FoundView> {
    scan::scan(root, &AtomicBool::new(false)).unwrap().found.iter().map(|f| f.view()).collect()
}

fn get<'a>(vs: &'a [FoundView], key: &str) -> &'a FoundView {
    vs.iter()
        .find(|v| v.source_key == key)
        .unwrap_or_else(|| panic!("{key} not in {:?}", vs.iter().map(|v| &v.source_key).collect::<Vec<_>>()))
}

fn has_problem(v: &FoundView, code: ProblemCode) -> bool {
    v.problems.iter().any(|p| p.code == code)
}

// ---------------------------------------------------------------------------------------
// Deep and self-referencing input finishes, small, without crashing
// ---------------------------------------------------------------------------------------

#[test]
fn drizzle_or_chain_doesnt_overflow_the_stack() {
    let d = tmpdir("p01");
    let mut s = String::from("export default { dialect: 'postgresql', dbCredentials: { url: process.env.DATABASE_URL");
    for _ in 0..60_000 {
        s.push_str("||a");
    }
    s.push_str(" } }\n");
    w(&d, "drizzle.config.ts", &s);
    let (r, took) = scan_2mb(&d);
    let vs = r.unwrap();
    assert!(took < Duration::from_secs(2), "{took:?}");
    // Found, but the value is not read from a 60 000-link chain.
    assert!(vs.iter().all(|v| v.host.is_none()), "{vs:?}");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn knex_call_chain_doesnt_overflow_the_stack() {
    let d = tmpdir("p02");
    let mut s = String::from("module.exports = { client: 'pg', connection: f");
    for _ in 0..60_000 {
        s.push_str("()");
    }
    s.push_str(" }\n");
    w(&d, "knexfile.js", &s);
    let (r, took) = scan_2mb(&d);
    r.unwrap();
    assert!(took < Duration::from_secs(2), "{took:?}");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn rails_yaml_bomb_is_bounded() {
    let d = tmpdir("p03");
    // 2^40 leaves if aliases were copied.
    let n = 40;
    let mut s = String::from("l0: &l0\n  host: x\n");
    for i in 1..=n {
        s.push_str(&format!("l{i}: &l{i}\n  a: *l{p}\n  b: *l{p}\n", p = i - 1));
    }
    s.push_str(&format!("production:\n  adapter: postgresql\n  host: db.n111.example\n  x: *l{n}\n"));
    w(&d, "config/database.yml", &s);
    let (r, took) = scan_2mb(&d);
    let vs = r.unwrap();
    assert!(took < Duration::from_secs(1), "{took:?}");
    let json = serde_json::to_string(&vs).unwrap();
    assert!(json.len() < 64 * 1024, "result is {} bytes", json.len());
    let prod = get(&vs, "config/database.yml:production");
    assert_eq!(prod.host.as_deref(), Some("db.n111.example"));
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn yaml_node_cap_marks_the_file() {
    // Many distinct nodes (no aliases): past the cap the file is marked, nothing else breaks.
    let d = tmpdir("p03cap");
    let mut s = String::from("production:\n  adapter: postgresql\n  host: db.n111.example\n");
    for i in 0..(frameworks::MAX_YAML_NODES + 10) {
        s.push_str(&format!("k{i}: v\n"));
    }
    w(&d, "config/database.yml", &s);
    w(&d, ".env", "DATABASE_URL=postgres://n111@localhost/app\n");
    let (r, took) = scan_2mb(&d);
    let vs = r.unwrap();
    assert!(took < Duration::from_secs(2), "{took:?}");
    assert!(vs.iter().any(|v| v.source_key == ".env:DATABASE_URL" && v.host.as_deref() == Some("localhost")));
    assert!(vs.iter().filter(|v| v.source_key.starts_with("config/database.yml")).all(|v| v.host.is_none()), "{vs:?}");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn env_refs_are_bounded() {
    let d = tmpdir("p04");
    let mut s = String::from(
        "DB_HOST=${DB_USER}\nDB_USER=${DB_HOST}\nDATABASE_URL=postgres://${DB_USER}:${STRIPE_SECRET_KEY}@$(whoami)/`id`\nSTRIPE_SECRET_KEY=n111_canary_stripe\n",
    );
    s.push_str("POSTGRES_A0=x\n");
    for i in 1..2000 {
        s.push_str(&format!("POSTGRES_A{i}=${{POSTGRES_A{p}}}${{POSTGRES_A{p}}}\n", p = i - 1));
    }
    w(&d, ".env", &s);
    let (r, took) = scan_2mb(&d);
    let vs = r.unwrap();
    assert!(took < Duration::from_secs(1), "{took:?}");
    let json = serde_json::to_string(&vs).unwrap();
    assert!(json.len() < 256 * 1024, "result is {} bytes", json.len());
    assert!(!json.contains("n111_canary_stripe"));
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn expansion_counters() {
    // Directly: a doubling chain stops at the per-value cap, and the file's total is capped.
    let mut s = String::from("POSTGRES_A0=xxxxxxxx\n");
    for i in 1..64 {
        s.push_str(&format!("POSTGRES_A{i}=${{POSTGRES_A{p}}}${{POSTGRES_A{p}}}\n", p = i - 1));
    }
    let t = Instant::now();
    let f = envfile::parse(&s, &HashMap::new());
    assert!(t.elapsed() < Duration::from_secs(1));
    let total: usize = f.vars.iter().map(|v| v.value.len()).sum();
    assert!(total <= envfile::MAX_FILE_EXPANSION, "{total}");
    assert!(f.vars.iter().all(|v| v.value.len() <= envfile::MAX_VALUE_BYTES));
    assert!(f.vars.iter().any(|v| v.too_long), "the cap is reported");
    // The values below the cap are still there.
    assert_eq!(f.vars.iter().find(|v| v.name == "POSTGRES_A1").map(|v| v.value.len()), Some(16));
}

#[test]
fn cancel_stops_parsing_too() {
    let cancel = AtomicBool::new(true);
    let b = Budget::new(&cancel, Duration::from_secs(60));
    let mut s = String::new();
    for i in 0..50_000 {
        s.push_str(&format!("POSTGRES_X{i}=${{POSTGRES_X0}}\n"));
    }
    let t = Instant::now();
    let f = envfile::parse_with(&s, &HashMap::new(), &b);
    assert!(f.gave_up);
    assert!(t.elapsed() < Duration::from_millis(200));
}

// ---------------------------------------------------------------------------------------
// Where a password may end up
// ---------------------------------------------------------------------------------------

/// The password (and each piece of it between special characters) is nowhere but the
/// password field: not in the host, port, parameters, masked string, URI or saved profile.
fn password_only_in_its_field(input: &str, pw: &str) {
    secret_nowhere_else(input, pw, true);
}

/// A secret parameter's value (`sslpassword=…`) shows nowhere either.
fn param_secret_nowhere(input: &str, secret: &str) {
    secret_nowhere_else(input, secret, false);
}

fn secret_nowhere_else(input: &str, pw: &str, is_password: bool) {
    let pieces: Vec<&str> = pw.split(|c: char| !c.is_ascii_alphanumeric()).filter(|p| p.len() >= 3).collect();
    let check = |what: &str, text: &str| {
        for p in std::iter::once(pw).chain(pieces.iter().copied()) {
            assert!(!text.contains(p), "{input}: {p:?} in {what}: {text}");
        }
    };
    match connstr::parse(input) {
        Ok(p) => {
            if let Some(got) = p.password.as_deref().filter(|_| is_password) {
                assert_eq!(got.as_str(), pw, "{input}: the password is read whole or not at all");
            }
            check("masked", &p.masked);
            if let Some(v) = p.view() {
                check("view", &serde_json::to_string(&v).unwrap());
            }
            let pasted = parse_connection_string(input.to_owned());
            check("profile", &serde_json::to_string(&pasted.config).unwrap());
            check("parsed", &serde_json::to_string(&pasted.parsed).unwrap());
            check("hints", &serde_json::to_string(&pasted.hints).unwrap());
        }
        Err(f) => {
            let pasted = parse_connection_string(input.to_owned());
            assert!(pasted.config.is_none() && pasted.password.is_none(), "{input}: {f:?}");
        }
    }
}

#[test]
fn special_characters_in_passwords() {
    const PW: &[&str] = &["Zq1?Xw2", "Zq1#Xw2", "Zq1/Xw2", "Zq1@Xw2", "Zq1:Xw2", "Zq1 Xw2", "Zq1?Xw2#Yv3/Ut4@Ts5:Sr6 Qp7", "Zq1?Xw2=Yv3&Ut4"];
    for pw in PW {
        for scheme in ["postgres", "mysql", "redis", "mongodb"] {
            for tail in ["/app", "/app?sslmode=require", "", "/app?application_name=a@b"] {
                password_only_in_its_field(&format!("{scheme}://admin:{pw}@db.n111.example:5432{tail}"), pw);
            }
        }
        password_only_in_its_field(&format!("postgres://admin:{pw}@db.n111.example"), pw);
        password_only_in_its_field(&format!("jdbc:postgresql://db.n111.example/app?user=u&password={pw}"), pw);
    }
    // What can't be read safely is refused, with a reason the window explains.
    for s in ["postgres://admin:1234?5678@db.example.com/app", "postgres://admin:1234#5678@db.example.com/app", "postgres://u:2024#Summer@db.example.com/app"] {
        assert_eq!(connstr::parse(s).err(), Some(ParseFailure::UnencodedChars), "{s}");
    }
    // `/`, `@` and `:` in a password: read whole (the last `@` ends it).
    for (s, pw) in [("postgres://u:p@ss@h/db", "p@ss"), ("postgres://u:p:a:ss@h/db", "p:a:ss"), ("postgres://u:Zq1/Xw2@h/db", "Zq1/Xw2")] {
        let p = connstr::parse(s).unwrap();
        assert_eq!(p.password.as_deref().map(|x| x.as_str()), Some(pw), "{s}");
        assert_eq!(p.host.as_deref(), Some("h"), "{s}");
    }
}

#[test]
fn legit_at_and_question_marks_still_work() {
    let p = connstr::parse("postgres://u:Zq1Xw2@db.n111.example/app?application_name=a@b").unwrap();
    assert_eq!(p.password.as_deref().map(|x| x.as_str()), Some("Zq1Xw2"));
    assert_eq!(p.host.as_deref(), Some("db.n111.example"));
    assert!(p.params.iter().any(|n| n.name == "application_name"), "{:?}", p.params);
    let p = connstr::parse("postgres://u:p%3Fw%23x@h/db").unwrap();
    assert_eq!(p.password.as_deref().map(|x| x.as_str()), Some("p?w#x"));
    password_only_in_its_field("postgres://u:p%3Fw%23x@h/db", "p?w#x");
}

#[test]
fn connection_string_edges() {
    // Parameters that may hold secrets, and unknown ones, show no value.
    let p = connstr::parse("postgres://admin:s3cret@db.example.com/app?apikey=SEKRIT&sslmode=require&n111_odd=SEKRIT2").unwrap();
    assert!(!p.masked.contains("SEKRIT"), "{}", p.masked);
    assert!(!serde_json::to_string(&p.view()).unwrap().contains("SEKRIT"));
    // An empty password is no password.
    let p = connstr::parse("postgres://u:@h/db").unwrap();
    assert!(p.password.is_none());
    assert!(!p.masked.contains("****"), "{}", p.masked);
    // MySQL socket after `localhost:`.
    let p = connstr::parse("mysql://u:pw@localhost:/tmp/mysql.sock/db").unwrap();
    assert_eq!(p.database.as_deref(), Some("db"));
    // Key/value with a quoted last value.
    let p = connstr::parse("host=h dbname=d password='abc'").unwrap();
    assert_eq!(p.password.as_deref().map(|x| x.as_str()), Some("abc"));
    let p = connstr::parse("host=h port=5432 dbname=d user=u password='p w\\'x'").unwrap();
    assert_eq!(p.password.as_deref().map(|x| x.as_str()), Some("p w'x"));
    // Unsupported: only the type name, never the rest of the value.
    assert_eq!(connstr::unsupported_name("firebase_sk_live_SECRETVALUE"), Some("firebase"));
    let pasted = parse_connection_string("firebase_sk_live_SECRETVALUE".into());
    assert!(!serde_json::to_string(&pasted.scheme).unwrap().contains("SECRET"));
    // More of them: no panic, and passwords stay in their field.
    for (s, pw) in [
        ("postgres://u:p%40ss%2Fw@h/db", "p@ss/w"),
        ("postgres://admin:ab?cd@db.example.com/app", "ab?cd"),
        ("postgres://u:pwn111@[::1]:5433/db", "pwn111"),
        ("postgres://u:pwn111@[::1/db", "pwn111"),
        ("postgres://u:pwn111@h1:5432,h2:5433/db", "pwn111"),
        ("jdbc:mysql://h:3306/db?user=u&password=pwn111&useSSL=true", "pwn111"),
        ("postgresql+psycopg2://u:pwn111@h/db", "pwn111"),
        ("host=h dbname=d password=secretpwn111 sslmode=disable", "secretpwn111"),
        ("mongodb+srv://u:p%40wn111@cluster0.abcd.mongodb.net/app?retryWrites=true&w=majority", "p@wn111"),
        ("mongodb://u:pwn111@h1,h2:27018/db?replicaSet=rs&tls=true", "pwn111"),
        ("rediss://default:pwn111@x.upstash.io:6379", "pwn111"),
        ("redis://:pwn111@h", "pwn111"),
        ("postgres://u:pwn111@h:99999/db", "pwn111"),
        ("postgres://u:supersecretpwn111@h:12x/db", "supersecretpwn111"),
    ] {
        password_only_in_its_field(s, pw);
    }
    for (s, secret) in [
        ("postgres://u:pwn111@h/db?password=SECRETn111", "SECRETn111"),
        ("postgres://u:pwn111@h/db?sslpassword=SECRETn113&sslmode=verify-full", "SECRETn113"),
        ("postgres://u:pwn111@h/db?apikey=SECRETn114", "SECRETn114"),
    ] {
        param_secret_nowhere(s, secret);
    }
    for s in ["postgres://u:%ZZpw@h/db", "DATABASE_URL=postgres://u:pw@h/db", "sqlite:./dev.db", "file:./dev.db", "sqlite:////abs/x.db", "postgresql:///db?host=/var/run/postgresql"] {
        let _ = connstr::parse(s);
        let _ = parse_connection_string(s.into());
    }
}

#[test]
fn no_host_is_a_parse_failure() {
    for s in ["mongodb://,", "mongodb://u:p@,,/db", "mongodb://", "mongodb+srv://", "mongodb://u:p@/db"] {
        assert!(connstr::parse(s).is_err(), "{s}");
        let p = parse_connection_string(s.into());
        assert!(p.config.is_none() && p.failure.is_some(), "{s}");
    }
    for s in [
        "host=h dbname=d password='a b'",
        "dbname=d host=h password=x",
        "mysql://u:pw@h/db?socket=/tmp/mysql.sock",
        "postgres://u:pw@db.x.supabase.co/postgres?sslmode=disable",
        "redis://default:pw@x.upstash.io:6379?ssl_cert_reqs=none",
        "rediss://default:pw@x.upstash.io:6379?ssl_cert_reqs=none",
    ] {
        assert!(parse_connection_string(s.into()).config.is_some(), "{s}");
    }
}

// ---------------------------------------------------------------------------------------
// Fixed-seed fuzz through every parser
// ---------------------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn mutate(rng: &mut Rng, seed: &str, alphabet: &[char]) -> String {
    let mut s: Vec<char> = seed.chars().collect();
    for _ in 0..1 + rng.below(8) {
        let c = alphabet[rng.below(alphabet.len())];
        let pos = rng.below(s.len() + 1);
        match rng.below(4) {
            0 => s.insert(pos.min(s.len()), c),
            1 if !s.is_empty() => {
                s.remove(pos.min(s.len() - 1));
            }
            2 if !s.is_empty() => {
                // Repeat a slice: deep nesting and long chains.
                let a = pos.min(s.len() - 1);
                let b = (a + 1 + rng.below(6)).min(s.len());
                let piece: Vec<char> = s[a..b].to_vec();
                for _ in 0..rng.below(20) {
                    s.splice(a..a, piece.iter().copied());
                }
            }
            _ => {
                if pos < s.len() {
                    s[pos] = c;
                } else {
                    s.push(c);
                }
            }
        }
    }
    s.into_iter().collect()
}

#[test]
fn fuzz_every_parser() {
    let alphabet: Vec<char> = "postgresqlmyrdbin+:/@%[]?=&#,;'\" \\{}()$0123456789aAzZ\u{0}\u{1F600}é.-_*<>~|`\n\t".chars().collect();
    let conn_seeds = [
        "postgres://u:p@h:5432/d?sslmode=require",
        "mongodb+srv://u:p@c.x.mongodb.net/?tls=true",
        "mongodb://u:p@a,b:27018/db?replicaSet=rs",
        "redis://:p@h:6379/0",
        "host=a port=1 dbname=b password='x y'",
        "mysql://u:p@[::1]:3306/db",
        "mysql://u:p@localhost:/tmp/m.sock/db",
        "sqlite:///a.db",
        "jdbc:postgresql://h/d?user=u&password=p",
        "",
    ];
    let file_seeds: [(&str, &str); 7] = [
        (".env", "DATABASE_URL=postgres://${DB_USER}:${DB_PASS}@${DB_HOST}:5432/app # c\nDB_USER='u'\nDB_PASS=\"p\\n\"\nexport DB_HOST=h\n"),
        ("prisma/schema.prisma", "datasource db {\n  provider = \"postgresql\"\n  url = env(\"DATABASE_URL\")\n  directUrl = \"postgres://u:p@h/d\"\n}\n"),
        ("drizzle.config.ts", "export default defineConfig({ dialect: 'postgresql', dbCredentials: { url: process.env.DATABASE_URL ?? `postgres://${a}@h/d`, host: x || 'h' } })\n"),
        ("knexfile.js", "module.exports = { development: { client: 'pg', connection: { host: '127.0.0.1', password: process.env.PW } }, production: { client: 'pg', connection: process.env.DATABASE_URL } }\n"),
        ("supabase/config.toml", "[db]\nport = 54322\nmajor_version = 15\n[api]\nport = 54321\n"),
        ("app/settings.py", "DATABASES = {'default': {'ENGINE': 'django.db.backends.postgresql', 'NAME': os.environ.get('DB', 'app'), 'HOST': 'localhost', 'PORT': 5432, **extra}}\n"),
        ("config/database.yml", "default: &default\n  adapter: postgresql\n  host: <%= ENV.fetch('DB_HOST') { 'localhost' } %>\ndevelopment:\n  <<: *default\n  database: app_dev\nproduction:\n  <<: *default\n  url: <%= ENV['DATABASE_URL'] %>\n"),
    ];
    let root = Path::new("/n111/app");
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let started = Instant::now();
    let rounds: usize = std::env::var("N111_FUZZ").ok().and_then(|v| v.parse().ok()).unwrap_or(60_000);
    for i in 0..rounds {
        let seed = conn_seeds[rng.below(conn_seeds.len())];
        let text = if i % 5 == 0 { mutate(&mut rng, "", &alphabet) } else { mutate(&mut rng, seed, &alphabet) };
        if let Ok(p) = connstr::parse(&text) {
            let _ = p.view();
        }
        let _ = parse_connection_string(text);
    }
    // A small file that takes long means a loop that doesn't advance (only the time budget
    // stops it): the fuzz run found one in the object parser.
    let mut slow: Vec<(u128, &str, String)> = Vec::new();
    for _ in 0..rounds / 2 {
        let t0 = Instant::now();
        let (name, seed) = file_seeds[rng.below(file_seeds.len())];
        let text = mutate(&mut rng, seed, &alphabet);
        let b = Budget::standalone();
        let text = &text;
        let file = root.join(name);
        match name {
            ".env" => {
                let _ = envfile::parse(text, &HashMap::new());
            }
            "prisma/schema.prisma" => drop(frameworks::prisma(&file, text, &b)),
            "drizzle.config.ts" => drop(frameworks::drizzle(&file, text, &b)),
            "knexfile.js" => drop(frameworks::knex(&file, text, &b)),
            "supabase/config.toml" => drop(frameworks::supabase_toml(&file, text, &b)),
            "app/settings.py" => drop(frameworks::django(&file, text, root, &b)),
            _ => drop(frameworks::rails(&file, text, root, &b)),
        }
        let ms = t0.elapsed().as_millis();
        if ms > 100 {
            slow.push((ms, name, text.clone()));
        }
    }
    assert!(slow.is_empty(), "{} slow inputs, first: {:?}", slow.len(), slow.first());
    // Seconds, in a debug build.
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
}

// ---------------------------------------------------------------------------------------
// Development or production
// ---------------------------------------------------------------------------------------

#[test]
fn dev_or_prod_judgment() {
    type Case<'a> = (&'a str, Vec<(&'a str, &'a str)>, Vec<(&'a str, Environment)>);
    let cases: Vec<Case> = vec![
        // A development or test name on a cloud or production host: all production.
        ("devfile_cloud", vec![(".env.development", "DATABASE_URL=postgresql://postgres.abcdefghijkl:n111pw@aws-0-us-east-1.pooler.supabase.com:6543/postgres\n")], vec![(".env.development:DATABASE_URL", Environment::Prod)]),
        ("devvar_cloud", vec![(".env", "DEV_DATABASE_URL=postgres://u:n111pw@db.abcdefghijkl.supabase.co:5432/postgres\n")], vec![(".env:DEV_DATABASE_URL", Environment::Prod)]),
        ("testfile_cloud", vec![(".env.test", "DATABASE_URL=postgres://u:n111pw@ep-x-1.neon.tech/app\n")], vec![(".env.test:DATABASE_URL", Environment::Prod)]),
        ("devlocal_prodhost", vec![(".env.development.local", "DATABASE_URL=postgres://u:n111pw@prod-db.internal.example.com/app\n")], vec![(".env.development.local:DATABASE_URL", Environment::Prod)]),
        // More cases.
        ("prodfile_localhost", vec![(".env.production", "DATABASE_URL=postgres://u:n111pw@localhost:5432/app\n")], vec![(".env.production:DATABASE_URL", Environment::Prod)]),
        ("env_cloud", vec![(".env", "DATABASE_URL=postgres://u:n111pw@ep-x-123.us-east-2.aws.neon.tech/app\n")], vec![(".env:DATABASE_URL", Environment::Prod)]),
        ("local_selfhost", vec![(".env.local", "DATABASE_URL=postgres://u:n111pw@db.example.com/app\n")], vec![(".env.local:DATABASE_URL", Environment::Prod)]),
        ("compose_service", vec![(".env", "DATABASE_URL=postgres://u:n111pw@db:5432/app\n")], vec![(".env:DATABASE_URL", Environment::Prod)]),
        ("compose_service_dev", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@db:5432/app\n"), ("docker-compose.yml", "services:\n  db:\n    image: postgres:16\n")], vec![(".env.development:DATABASE_URL", Environment::Dev)]),
        ("devfile_localhost", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@127.0.0.1/app\n")], vec![(".env.development:DATABASE_URL", Environment::Dev)]),
        ("testfile_localhost", vec![(".env.test", "DATABASE_URL=postgres://u:n111pw@[::1]/app\n")], vec![(".env.test:DATABASE_URL", Environment::Test)]),
        ("two", vec![(".env", "DATABASE_URL=postgres://u:n111pw@localhost/app\n"), (".env.production", "DATABASE_URL=postgres://u:n111pw@prod.example.com/app\n")], vec![(".env:DATABASE_URL", Environment::Dev), (".env.production:DATABASE_URL", Environment::Prod)]),
    ];
    for (name, files, want) in cases {
        let d = tmpdir(&format!("p08_{name}"));
        for (f, b) in files {
            w(&d, f, b);
        }
        let vs = views(&d);
        for (key, env) in want {
            let v = get(&vs, key);
            assert_eq!(v.environment, env, "{name}: {key} {:?}", v.reasons);
        }
        std::fs::remove_dir_all(&d).unwrap();
    }
}

// ---------------------------------------------------------------------------------------
// Only a dotless host a Compose file of the project defines is local
// ---------------------------------------------------------------------------------------

#[test]
fn dotless_hosts_need_a_compose_file() {
    type Case<'a> = (&'a str, Vec<(&'a str, &'a str)>, &'a str, Environment);
    let compose_db = ("docker-compose.yml", "services:\n  db:\n    image: postgres:16\n");
    let cases: Vec<Case> = vec![
        // No Compose file defines the host: all can't tell, so production.
        ("no_compose", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgprod:5432/app\n")], ".env.development:DATABASE_URL", Environment::Prod),
        ("other_compose", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgprod:5432/app\n"), compose_db], ".env.development:DATABASE_URL", Environment::Prod),
        ("test_dotless", vec![(".env.test", "DATABASE_URL=postgres://u:n111pw@dbserver01/app\n")], ".env.test:DATABASE_URL", Environment::Prod),
        ("devvar_dotless", vec![(".env", "DEV_DATABASE_URL=postgres://u:n111pw@corpdb/app\n")], ".env:DEV_DATABASE_URL", Environment::Prod),
        ("render_internal", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@dpg-abc123def456-a/app\n")], ".env.development:DATABASE_URL", Environment::Prod),
        // A Compose file defines `db` and the address is `db`: development.
        ("service_in_compose", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@db:5432/app\n"), compose_db], ".env.development:DATABASE_URL", Environment::Dev),
        // Other ways a Compose file names a host, and other file names / places.
        ("container_name", vec![(".env.test", "DATABASE_URL=postgres://u:n111pw@n111-pg/app\n"), ("compose.yaml", "services:\n  database:\n    image: postgres\n    container_name: n111-pg\n")], ".env.test:DATABASE_URL", Environment::Test),
        ("hostname", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pghost/app\n"), ("docker-compose.dev.yml", "services:\n  pg:\n    hostname: pghost\n")], ".env.development:DATABASE_URL", Environment::Dev),
        ("alias_block", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgalias/app\n"), ("docker/docker-compose.yaml", "services:\n  pg:\n    image: postgres\n    networks:\n      backend:\n        aliases:\n          - pgalias\n          - other\nnetworks:\n  backend: {}\n")], ".env.development:DATABASE_URL", Environment::Dev),
        ("alias_flow", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgflow/app\n"), ("compose.yml", "services:\n  pg:\n    networks:\n      backend:\n        aliases: [pgflow, x]\n")], ".env.development:DATABASE_URL", Environment::Dev),
        // Only Compose file names count, and not a production one.
        ("composer_yml", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgprod:5432/app\n"), ("composer.yml", "services:\n  pgprod:\n    image: postgres\n")], ".env.development:DATABASE_URL", Environment::Prod),
        ("composed_yml", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgprod:5432/app\n"), ("composed-db.yaml", "services:\n  pgprod:\n    image: postgres\n")], ".env.development:DATABASE_URL", Environment::Prod),
        ("compose_prod_name", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgprod:5432/app\n"), ("docker-compose.prod.yml", "services:\n  pgprod:\n    image: postgres\n")], ".env.development:DATABASE_URL", Environment::Prod),
        ("compose_production_name", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgprod:5432/app\n"), ("compose.production.yaml", "services:\n  pgprod:\n    image: postgres\n")], ".env.development:DATABASE_URL", Environment::Prod),
        ("compose_prod_folder", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgprod:5432/app\n"), ("deploy/prod/docker-compose.yml", "services:\n  pgprod:\n    image: postgres\n")], ".env.development:DATABASE_URL", Environment::Prod),
        ("compose_override", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgprod:5432/app\n"), ("docker-compose.override.yml", "services:\n  pgprod:\n    image: postgres\n")], ".env.development:DATABASE_URL", Environment::Dev),
        ("compose_products_folder", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgprod:5432/app\n"), ("products/compose.yml", "services:\n  pgprod:\n    image: postgres\n")], ".env.development:DATABASE_URL", Environment::Dev),
        // Files named by `extends` / `include` aren't read (docs/providers.md).
        ("compose_include", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@pgprod:5432/app\n"), ("compose.yml", "include:\n  - db/stack.yml\n"), ("db/stack.yml", "services:\n  pgprod:\n    image: postgres\n")], ".env.development:DATABASE_URL", Environment::Prod),
        // A name elsewhere in the file (a network, an env value) is not a service.
        ("network_name_is_not_a_host", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@backend/app\n"), ("docker-compose.yml", "services:\n  pg:\n    environment:\n      HOST: backend\nnetworks:\n  backend: {}\n")], ".env.development:DATABASE_URL", Environment::Prod),
        // Without a development / test name a service is still can't tell.
        ("service_plain_env", vec![(".env", "DATABASE_URL=postgres://u:n111pw@db/app\n"), compose_db], ".env:DATABASE_URL", Environment::Prod),
        // Only an IPv4 literal 127.x.x.x is this computer.
        ("name_starting_127", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@127.db.example.com/app\n")], ".env.development:DATABASE_URL", Environment::Prod),
        ("loopback_127_0_0_2", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@127.0.0.2/app\n")], ".env.development:DATABASE_URL", Environment::Dev),
        // LAN addresses: not this computer.
        ("lan_10", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@10.0.0.5/app\n")], ".env.development:DATABASE_URL", Environment::Prod),
        ("lan_v6", vec![(".env.development", "DATABASE_URL=postgres://u:n111pw@[fd00::5]/app\n")], ".env.development:DATABASE_URL", Environment::Prod),
    ];
    for (name, files, key, want) in cases {
        let d = tmpdir(&format!("n1_{name}"));
        for (f, b) in files {
            w(&d, f, b);
        }
        let vs = views(&d);
        let v = get(&vs, key);
        assert_eq!(v.environment, want, "{name}: {:?}", v.reasons);
        let json = serde_json::to_string(&v.reasons).unwrap();
        if want == Environment::Prod && name != "service_plain_env" {
            assert!(!json.contains("serviceName") && !json.contains("localHost"), "{name}: nothing local in {json}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[test]
fn reasons_say_dev_or_test_and_never_this_computer() {
    let d = tmpdir("n1why");
    w(&d, ".env.development", "DATABASE_URL=postgres://u:n111pw@pgprod/app\n");
    w(&d, ".env.test", "DATABASE_URL=postgres://u:n111pw@10.1.2.3/app\n");
    let vs = views(&d);
    let dev = serde_json::to_string(&get(&vs, ".env.development:DATABASE_URL").reasons).unwrap();
    assert!(dev.contains("devNameRemoteHost") && dev.contains("pgprod") && !dev.contains("serviceName"), "{dev}");
    let test = serde_json::to_string(&get(&vs, ".env.test:DATABASE_URL").reasons).unwrap();
    assert!(test.contains("testNameRemoteHost") && !test.contains("devNameRemoteHost"), "{test}");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn compose_reading_is_bounded() {

    use db_client_lib::project::frameworks::compose_hosts;
    // Huge or endless files stop on the limits (and the cancel flag) instead of running on.
    let big: String = (0..200_000).map(|i| format!("  s{i}:\n")).collect::<String>();
    let text = format!("services:\n{big}");
    let b = Budget::standalone();
    assert!(compose_hosts(&text, &b).is_none());
    assert_eq!(b.stopped(), Some(Stop::TooComplex));
    let cancel = std::sync::atomic::AtomicBool::new(true);
    let b = Budget::new(&cancel, std::time::Duration::from_secs(60));
    assert!(compose_hosts(&text, &b).is_none());
    assert_eq!(b.stopped(), Some(Stop::Cancelled));
    let names = compose_hosts("services:\n  db:\n    container_name: \"N111_PG\"\n  cache:\n    image: redis\n", &Budget::standalone()).unwrap();
    assert_eq!(names, vec!["db", "n111_pg", "cache"]);
}

#[test]
fn dev_name_on_a_cloud_host_says_why() {
    let d = tmpdir("p08why");
    w(&d, ".env.development", "DATABASE_URL=postgresql://postgres.abcdefghijkl:n111pw@aws-0-us-east-1.pooler.supabase.com:6543/postgres\n");
    let vs = views(&d);
    let json = serde_json::to_string(&get(&vs, ".env.development:DATABASE_URL").reasons).unwrap();
    assert!(json.contains("devNameRemoteHost"), "{json}");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn production_doesnt_borrow_development_values() {
    let d = tmpdir("minor8");
    w(&d, "config/database.yml", "production:\n  adapter: postgresql\n  host: <%= ENV['DB_HOST'] %>\n  password: <%= ENV['DB_PASSWORD'] %>\n  database: app\n");
    w(&d, ".env.development", "DB_HOST=localhost\nDB_PASSWORD=n111pw\n");
    let vs = views(&d);
    let v = get(&vs, "config/database.yml:production");
    assert_ne!(v.host.as_deref(), Some("localhost"));
    assert!(has_problem(v, ProblemCode::VarNotSetForEnv), "{:?}", v.problems);
    assert_eq!(v.environment, Environment::Prod);
    std::fs::remove_dir_all(&d).unwrap();
}

// ---------------------------------------------------------------------------------------
// Odd files, paths, size
// ---------------------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn odd_files_and_paths() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let d = tmpdir("p09");
    let outside = tmpdir("p09out");
    w(&outside, ".env", "DATABASE_URL=postgres://n111out:pw@outside.n111.example/db\n");
    w(&d, ".env", "DATABASE_URL=postgres://u:n111pw@localhost/app\n");
    assert!(std::process::Command::new("mkfifo").arg(d.join(".env.production")).status().unwrap().success());
    assert!(std::process::Command::new("mkfifo").arg(d.join("data.sqlite")).status().unwrap().success());
    symlink(d.join(".env.production"), d.join(".env.staging")).unwrap();
    std::fs::create_dir_all(d.join("a/b")).unwrap();
    symlink(&d, d.join("a/b/loop")).unwrap();
    symlink(&outside, d.join("outlink")).unwrap();
    symlink(outside.join(".env"), d.join("a/.env")).unwrap();
    symlink("/dev/zero", d.join("zero.db")).unwrap();
    symlink("/dev/random", d.join("rand.sqlite3")).unwrap();
    w(&d, "locked/.env", "DATABASE_URL=postgres://x\n");
    std::fs::set_permissions(d.join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
    let mut deep = d.clone();
    for i in 0..40 {
        deep = deep.join(format!("d{i}"));
    }
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(d.join(".env.test"), [0u8, 159, 146, 150, 0xff, b'\n', b'D', b'B', b'_', b'H', b'O', b'S', b'T', b'=', b'x']).unwrap();
    std::fs::write(d.join(".env.dev"), vec![b'#'; 300 * 1024]).unwrap();
    let (r, took) = scan_2mb(&d);
    std::fs::set_permissions(d.join("locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let vs = r.unwrap();
    assert!(took < Duration::from_secs(5), "{took:?}");
    let json = serde_json::to_string(&vs).unwrap();
    assert!(!json.contains("outside.n111.example") && !json.contains("n111out"), "{json}");
    assert_eq!(get(&vs, ".env:DATABASE_URL").host.as_deref(), Some("localhost"));
    std::fs::remove_dir_all(&d).unwrap();
    std::fs::remove_dir_all(&outside).unwrap();
}

#[test]
fn files_not_dirs_and_path_kinds() {
    let d = tmpdir("p10");
    w(&d, "x.sqlite", "SQLite format 3\0rest");
    w(&d, "named.sqlite", "not a database");
    w(&d, "renamed.bin", "SQLite format 3\0rest");
    assert!(matches!(scan::scan(&d.join("x.sqlite"), &AtomicBool::new(false)), Err(ScanError::NotADirectory)));
    assert!(matches!(scan::scan(&d.join("nope"), &AtomicBool::new(false)), Err(ScanError::Io(_))));
    // By the header, not the name.
    assert_eq!(scan::path_kind(&d.join("x.sqlite"), None), PathKind::Sqlite);
    assert_eq!(scan::path_kind(&d.join("renamed.bin"), None), PathKind::Sqlite);
    assert_eq!(scan::path_kind(&d.join("named.sqlite"), None), PathKind::Other);
    assert_eq!(scan::path_kind(&d.join("nope"), None), PathKind::Other);
    // The root and the home folder are refused, personal folders asked about.
    let home = d.join("home");
    for sub in ["Documents", "Downloads", "Desktop", "code/app"] {
        std::fs::create_dir_all(home.join(sub)).unwrap();
    }
    assert_eq!(scan::path_kind(Path::new("/"), Some(&home)), PathKind::TooBroad);
    assert_eq!(scan::path_kind(&home, Some(&home)), PathKind::TooBroad);
    assert_eq!(scan::path_kind(&home.join("Documents"), Some(&home)), PathKind::Personal);
    assert_eq!(scan::path_kind(&home.join("Downloads"), Some(&home)), PathKind::Personal);
    assert_eq!(scan::path_kind(&home.join("Desktop"), Some(&home)), PathKind::Personal);
    assert_eq!(scan::path_kind(&home.join("code/app"), Some(&home)), PathKind::Folder);
    assert!(matches!(scan::scan(Path::new("/"), &AtomicBool::new(false)), Err(ScanError::TooBroad)));
    std::fs::remove_dir_all(&d).unwrap();
}

/// The same on Windows: drives, the system's folders, what is above the user's folder.
#[cfg(windows)]
#[test]
fn windows_folders_too_broad() {
    let home = PathBuf::from(std::env::var("USERPROFILE").unwrap());
    let hs = home.to_string_lossy().to_string();
    for p in [
        "C:\\", "c:/", r"\\?\C:\", r"C:\Windows", r"C:\WINDOWS\System32", r"C:\Program Files", r"C:\Program Files (x86)", r"C:\ProgramData", r"C:\Users",
        r"\\localhost\c$", &hs, &hs.to_uppercase(), &format!(r"{hs}\Documents\.."), &std::env::temp_dir().to_string_lossy(),
    ] {
        if Path::new(p).exists() {
            assert_eq!(scan::path_kind(Path::new(p), Some(&home)), PathKind::TooBroad, "{}", p.replace(&hs, "~"));
        }
    }
    real_documents_are_personal(&home);
    let inside = tmpdir("winbroad");
    assert_eq!(scan::path_kind(&inside, Some(&home)), PathKind::Folder);
    std::fs::remove_dir_all(&inside).unwrap();
}

#[cfg(unix)]
#[test]
fn folders_above_home_disks_and_system_folders_are_too_broad() {
    // Only canonicalize and stat; nothing is listed.
    let home = PathBuf::from(std::env::var("HOME").unwrap());
    let hs = home.to_string_lossy().to_string();
    let parent = home.parent().unwrap().to_string_lossy().to_string();
    let too_broad: Vec<String> = vec![
        "/".into(),
        "//".into(),
        parent.clone(),
        format!("{parent}/"),
        parent.to_lowercase(),
        "/Volumes".into(),
        "/System".into(),
        "/System/Library".into(),
        "/private".into(),
        "/private/var".into(),
        "/private/tmp".into(),
        "/tmp".into(),
        "/var".into(),
        "/Applications".into(),
        "/Library".into(),
        "/usr".into(),
        "/usr/local".into(),
        hs.clone(),
        format!("{hs}/."),
        format!("{hs}/Documents/.."),
        hs.to_uppercase(),
    ];
    for p in &too_broad {
        if !Path::new(p).exists() && p != &hs.to_uppercase() {
            continue;
        }
        assert_eq!(scan::path_kind(Path::new(p), Some(&home)), PathKind::TooBroad, "{}", p.replace(&hs, "~"));
    }
    // Each mounted volume itself.
    if let Ok(rd) = std::fs::read_dir("/Volumes") {
        for e in rd.flatten().take(3) {
            let p = e.path();
            if std::fs::canonicalize(&p).is_ok_and(|c| c.starts_with("/Volumes")) {
                assert_eq!(scan::path_kind(&p, Some(&home)), PathKind::TooBroad, "{}", p.display());
            }
        }
    }
    // Every app's temporary files. $TMPDIR is /var/folders/xx/yyyy/T.
    let tmp = std::fs::canonicalize(std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into())).unwrap();
    let mut temp_roots: Vec<PathBuf> = vec!["/var/folders".into(), "/private/var/folders".into(), tmp.clone()];
    if tmp.starts_with("/private/var/folders") {
        let user = tmp.parent().unwrap().to_path_buf();
        temp_roots.extend([user.clone(), user.parent().unwrap().to_path_buf(), user.join("C")]);
        let short: PathBuf = Path::new("/var").join(tmp.strip_prefix("/private/var").unwrap());
        temp_roots.push(short.clone());
        temp_roots.push(PathBuf::from(format!("{}/", short.display())));
    }
    for p in &temp_roots {
        if p.exists() {
            assert_eq!(scan::path_kind(p, Some(&home)), PathKind::TooBroad, "{}", p.display());
        }
    }
    assert!(matches!(scan::scan(&tmp, &AtomicBool::new(false)), Err(ScanError::TooBroad)));
    // A project made with mktemp -d inside $TMPDIR is still scanned.
    let made = std::process::Command::new("mktemp").args(["-d", &format!("{}/n111_r36.XXXXXX", tmp.display())]).output().unwrap();
    let made = PathBuf::from(String::from_utf8(made.stdout).unwrap().trim());
    w(&made, ".env.development", "DATABASE_URL=postgres://u:n111pw@localhost:5432/app\n");
    assert_eq!(scan::path_kind(&made, Some(&home)), PathKind::Folder, "{}", made.display());
    let short = PathBuf::from(made.to_string_lossy().replace("/private/var/", "/var/"));
    assert_eq!(scan::path_kind(&short, Some(&home)), PathKind::Folder, "{}", short.display());
    get(&views(&made), ".env.development:DATABASE_URL");
    std::fs::remove_dir_all(&made).unwrap();
    // Folders inside them are still folders.
    let inside = tmpdir("m4inside");
    std::fs::create_dir_all(inside.join("my-app")).unwrap();
    assert_eq!(scan::path_kind(&inside.join("my-app"), Some(&home)), PathKind::Folder);
    std::fs::remove_dir_all(&inside).unwrap();
    real_documents_are_personal(&home);
    assert!(matches!(scan::scan(Path::new(&parent), &AtomicBool::new(false)), Err(ScanError::TooBroad)));
}

/// The real ~/Documents is asked about. A home folder without one (a new account, a build
/// machine) skips this; on macOS and Linux `odd_files_and_paths` checks the rule on a home folder it makes.
fn real_documents_are_personal(home: &Path) {
    if home.join("Documents").is_dir() {
        assert_eq!(scan::path_kind(&home.join("Documents"), Some(home)), PathKind::Personal);
    } else {
        println!("SKIPPED the real Documents folder: this home folder has none");
    }
}

#[test]
fn medium_project() {
    let d = tmpdir("p11");
    for i in 0..30_000 {
        let p = d.join(format!("node_modules/pkg{}/lib/f{}.js", i / 50, i % 50));
        if i % 50 == 0 {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        std::fs::write(&p, "x").unwrap();
    }
    for i in 0..3000 {
        let p = d.join(format!("src/mod{}/c{}.tsx", i / 30, i % 30));
        if i % 30 == 0 {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        std::fs::write(&p, "x").unwrap();
    }
    w(&d, ".env", "DATABASE_URL=postgres://u:n111pw@localhost/app\n");
    w(&d, "prisma/schema.prisma", "datasource db {\n provider = \"postgresql\"\n url = env(\"DATABASE_URL\")\n}\n");
    let t = Instant::now();
    let vs = views(&d);
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert!(vs.iter().any(|v| v.host.as_deref() == Some("localhost")));
    std::fs::remove_dir_all(&d).unwrap();
}

// ---------------------------------------------------------------------------------------
// What a pasted string saves, as 1.10.0 reads it
// ---------------------------------------------------------------------------------------

/// The top-level fields of a 1.10.0 connection (camelCase), plus 1.11.0's `transactionPool`.
const V110_FIELDS: &[&str] = &[
    "id", "name", "kind", "color", "environment", "host", "port", "user", "database", "sslMode", "savePassword",
    "showSystemDatabases", "filePath", "uri", "authSource", "keySeparator", "redis", "ssh", "tls",
    "connectTimeoutSecs", "manualCommit", "transactionPool",
];

#[tokio::test]
async fn saved_profiles_stay_readable_by_1_10_and_hold_no_password() {
    let dir = tmpdir("p12");
    let store = ConfigStore::load(&dir).unwrap();
    for s in [
        "postgresql://postgres.abcdefghijkl:n111pw@aws-0-us-east-1.pooler.supabase.com:6543/postgres?pgbouncer=true",
        "mongodb+srv://u:n111pw@cluster0.abcd.mongodb.net/app?retryWrites=true&w=majority",
        "mysql://u:n111pw@h/db?socket=/tmp/mysql.sock",
        "rediss://default:n111pw@x.upstash.io:6379",
        "postgres://u:n111pw@[::1]:5433/db",
        "sqlite:////tmp/n111.db",
    ] {
        let p = parse_connection_string(s.into());
        let mut c = p.config.unwrap_or_else(|| panic!("{s}"));
        c.name = format!("n111 {}", s.split(':').next().unwrap_or(""));
        store.upsert(c).await.unwrap();
    }
    let text = std::fs::read_to_string(dir.join("connections.json")).unwrap();
    assert!(!text.contains("n111pw"), "{text}");
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let list = json.get("connections").and_then(|c| c.as_array()).or_else(|| json.as_array()).expect("a list of connections");
    assert_eq!(list.len(), 6);
    for c in list {
        let obj = c.as_object().unwrap();
        for k in obj.keys() {
            assert!(V110_FIELDS.contains(&k.as_str()), "{k} is unknown to 1.10.0");
        }
        let s = |k: &str| obj.get(k).and_then(|v| v.as_str()).map(str::to_owned);
        assert!(matches!(s("kind").as_deref(), Some("postgres" | "mysql" | "sqlite" | "mongodb" | "redis")));
        assert!(matches!(s("environment").as_deref(), Some("dev" | "test" | "prod")));
        assert!(matches!(s("sslMode").as_deref(), None | Some("disable" | "prefer" | "require" | "verify-ca" | "verify-full")));
    }
    // And this version reads it back.
    assert_eq!(ConfigStore::load(&dir).unwrap().list().await.len(), 6);
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------------------
// Updating a remembered project's connection upgrades a stricter environment
// ---------------------------------------------------------------------------------------

mod i5 {
    use super::*;
    use db_client_lib::commands::project::{create_from_scan, scan_in, update_from_scan, CreateItem, ProjectScans};
    use db_client_lib::ssh::known_hosts::KnownHosts;
    use db_client_lib::ssh::SshEnv;
    use db_client_lib::state::AppState;
    use db_client_lib::store::favorites::Favorites;
    use db_client_lib::store::history::History;
    use db_client_lib::store::projects::Projects;
    use db_client_lib::store::secrets::Secrets;
    use db_client_lib::store::settings::Settings;
    use std::sync::Arc;

    struct Env {
        data: PathBuf,
        project: PathBuf,
        state: AppState,
        scans: ProjectScans,
        projects: Projects,
    }

    fn env(tag: &str) -> Env {
        let data = tmpdir(&format!("i5data_{tag}"));
        let project = tmpdir(&format!("i5proj_{tag}"));
        let store = ConfigStore::load(&data).unwrap();
        let secrets = Secrets::dev_file(data.join("passwords.json"));
        let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: data.join("known_hosts") }));
        let settings = Settings::load(&data);
        let history = History::open(&data, settings.clone()).unwrap();
        let favorites = Favorites::load(&data);
        let state = AppState::new(store, secrets, ssh, history, favorites, settings);
        let projects = Projects::load(&data);
        Env { data, project, state, scans: ProjectScans::default(), projects }
    }

    impl Env {
        async fn scan(&self, id: &str) -> Vec<FoundView> {
            scan_in(&self.state, &self.scans, &self.projects, id.into(), self.project.display().to_string()).await.unwrap().found
        }

        /// Creates the `.env:DATABASE_URL` connection with `env`, returns its id.
        async fn create(&self, env: Environment) -> String {
            let vs = self.scan("n111-a").await;
            let f = get(&vs, ".env:DATABASE_URL");
            let made = create_from_scan(&self.state, &self.scans, &self.projects, "n111-a", &[CreateItem { id: f.id.clone(), name: "n111 i5".into(), environment: env }])
                .await
                .unwrap();
            made[0].id.clone()
        }

        async fn update(&self, scan: &str, f: &FoundView, keep: &[String]) -> Environment {
            let c = f.change.as_ref().expect("a change to update");
            let up = update_from_scan(&self.state, &self.scans, &self.projects, scan, std::slice::from_ref(&f.id), std::slice::from_ref(&c.conn_id), keep).await.unwrap();
            up[0].environment
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.data);
            let _ = std::fs::remove_dir_all(&self.project);
        }
    }

    const LOCAL: &str = "DATABASE_URL=postgres://u:n111pw@localhost:5432/app\n";
    const CLOUD: &str = "DATABASE_URL=postgres://u:n111pw@ep-x-123.us-east-2.aws.neon.tech/app\n";

    #[tokio::test]
    async fn stricter_is_offered_and_applied_by_default() {
        let e = env("up");
        w(&e.project, ".env", LOCAL);
        let id = e.create(Environment::Dev).await;
        w(&e.project, ".env", CLOUD);
        let vs = e.scan("n111-b").await;
        let f = get(&vs, ".env:DATABASE_URL");
        let c = f.change.as_ref().unwrap();
        assert_eq!((c.conn_id.as_str(), c.environment_from, c.environment_to, c.manual_environment), (id.as_str(), Environment::Dev, Some(Environment::Prod), false));
        assert_eq!(e.update("n111-b", f, &[]).await, Environment::Prod);
        // Recorded: the next scan has nothing to ask.
        let vs = e.scan("n111-c").await;
        assert!(get(&vs, ".env:DATABASE_URL").change.is_none());
    }

    #[tokio::test]
    async fn the_owner_may_keep_the_old_one() {
        let e = env("keep");
        w(&e.project, ".env", LOCAL);
        let id = e.create(Environment::Dev).await;
        w(&e.project, ".env", CLOUD);
        let vs = e.scan("n111-b").await;
        assert_eq!(e.update("n111-b", get(&vs, ".env:DATABASE_URL"), std::slice::from_ref(&id)).await, Environment::Dev);
        // Kept once: not asked again for the same judgment.
        let vs = e.scan("n111-c").await;
        assert!(get(&vs, ".env:DATABASE_URL").change.is_none());
    }

    #[tokio::test]
    async fn a_manual_change_is_pointed_out() {
        let e = env("manual");
        w(&e.project, ".env", LOCAL);
        let id = e.create(Environment::Dev).await;
        let mut c = e.state.store.get(&id).await.unwrap();
        c.environment = Environment::Test;
        e.state.store.upsert(c).await.unwrap();
        w(&e.project, ".env", CLOUD);
        let vs = e.scan("n111-b").await;
        let ch = get(&vs, ".env:DATABASE_URL").change.clone().unwrap();
        assert_eq!((ch.environment_from, ch.environment_to, ch.manual_environment), (Environment::Test, Some(Environment::Prod), true));
    }

    #[tokio::test]
    async fn looser_never_applies() {
        let e = env("loose");
        w(&e.project, ".env", CLOUD);
        e.create(Environment::Prod).await;
        w(&e.project, ".env", LOCAL);
        let vs = e.scan("n111-b").await;
        let f = get(&vs, ".env:DATABASE_URL");
        assert_eq!(f.change.as_ref().unwrap().environment_to, None);
        assert_eq!(e.update("n111-b", f, &[]).await, Environment::Prod);
    }
}

// ---------------------------------------------------------------------------------------
// A deterministic step limit; the wall clock is only a fallback
// ---------------------------------------------------------------------------------------

/// Big but ordinary files: 250 KB of `.env` with references, 250 KB of `database.yml`
/// with anchors and merges.
fn q06_files(d: &Path) {
    let mut env = String::new();
    let mut i = 0;
    while env.len() < 250 * 1024 {
        env.push_str(&format!(
            "# service {i}: some comment text to make the file realistic and long enough\nPOSTGRES_HOST_{i}=db{i}.internal.example.com\nPOSTGRES_USER_{i}=app\nPOSTGRES_PASSWORD_{i}=n111pw{i}\nDB_URL_{i}=postgres://${{POSTGRES_USER_{i}}}:${{POSTGRES_PASSWORD_{i}}}@${{POSTGRES_HOST_{i}}}:5432/app\n"
        ));
        i += 1;
    }
    env.push_str("DATABASE_URL=postgres://app:n111final@localhost:5432/app\n");
    w(d, ".env", &env);
    let mut yml = String::from("default: &default\n  adapter: postgresql\n  encoding: unicode\n  pool: <%= ENV.fetch(\"RAILS_MAX_THREADS\") { 5 } %>\n\n");
    let mut j = 0;
    while yml.len() < 250 * 1024 {
        yml.push_str(&format!("shard{j}: &shard{j}\n  <<: *default\n  database: app_shard_{j}\n  host: localhost\n  username: app\n  password: <%= ENV['DB_PASSWORD'] %>\n  variables:\n    statement_timeout: 5000\n    lock_timeout: 1000\n\n"));
        j += 1;
    }
    yml.push_str("development:\n  <<: *default\n  database: app_dev\n  host: localhost\nproduction:\n  <<: *default\n  url: <%= ENV['DATABASE_URL'] %>\n");
    w(d, "config/database.yml", &yml);
}

#[test]
fn big_legit_files_fit_the_step_limit_with_room() {
    let d = tmpdir("m3steps");
    q06_files(&d);
    let env = std::fs::read_to_string(d.join(".env")).unwrap();
    let b = Budget::standalone();
    let parsed = envfile::parse_with(&env, &HashMap::new(), &b);
    assert!(!parsed.gave_up && b.stopped().is_none());
    let env_steps = b.steps();
    let yml = std::fs::read_to_string(d.join("config/database.yml")).unwrap();
    let b = Budget::standalone();
    let hits = frameworks::rails(&d.join("config/database.yml"), &yml, &d, &b);
    assert!(b.stopped().is_none() && hits.len() > 1000);
    let yml_steps = b.steps();
    eprintln!("steps: .env {env_steps}, database.yml {yml_steps} (limit {})", db_client_lib::project::budget::MAX_STEPS);
    assert!(env_steps.max(yml_steps) * 10 < db_client_lib::project::budget::MAX_STEPS, "the limit leaves ten times the room");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn same_result_idle_and_under_load() {
    use std::sync::atomic::Ordering;
    let d = tmpdir("m3load");
    q06_files(&d);
    let summary = || {
        let r = scan::scan(&d, &AtomicBool::new(false)).unwrap();
        let mut keys: Vec<String> = r
            .found
            .iter()
            .map(|f| format!("{}:{:?}:{}", f.source_key, f.status, serde_json::to_string(&f.problems).unwrap()))
            .collect();
        keys.sort();
        keys
    };
    let idle = summary();
    assert!(idle.len() > 1000, "everything read: {}", idle.len());
    assert!(!idle.iter().any(|k| k.contains("fileTooComplex") || k.contains("fileTimedOut")), "nothing given up");
    // Busy threads, four per core: the step limit doesn't care, and 2 s is far away.
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8) * 4;
    let hs: Vec<_> = (0..n)
        .map(|_| {
            let s = stop.clone();
            std::thread::spawn(move || {
                let mut x = 0u64;
                while !s.load(Ordering::Relaxed) {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    std::hint::black_box(x);
                }
            })
        })
        .collect();
    let loaded: Vec<Vec<String>> = (0..2).map(|_| summary()).collect();
    stop.store(true, Ordering::Relaxed);
    for h in hs {
        h.join().unwrap();
    }
    for l in loaded {
        assert_eq!(l, idle);
    }
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_slow_file_is_marked_for_a_retry() {
    // The wall-clock fallback (here: no time at all) gives fileTimedOut, the step limit
    // fileTooComplex.
    let text = "A=1\n".repeat(10_000);
    let never = AtomicBool::new(false);
    let b = Budget::new(&never, Duration::ZERO);
    std::thread::sleep(Duration::from_millis(2));
    let f = envfile::parse_with(&text, &HashMap::new(), &b);
    assert!(f.gave_up);
    assert_eq!(b.stopped(), Some(Stop::TimeUp));
    let b = Budget::with_steps(&never, Duration::from_secs(60), 100);
    let f = envfile::parse_with(&text, &HashMap::new(), &b);
    assert!(f.gave_up);
    assert_eq!(b.stopped(), Some(Stop::TooComplex));
    let _ = ProblemCode::FileTimedOut;
}
