//! Reading sample project folders for the databases they use (1.11.0), `tests/fixtures/projects/`.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use db_client_lib::drivers::DbKind;
use db_client_lib::project::scan::{self, FoundView, ProblemCode, Status};
use db_client_lib::project::scan::SkipReason;
use db_client_lib::store::config::{Environment, SslMode};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/projects").join(name)
}

fn views_at(root: &Path) -> Vec<FoundView> {
    let r = scan::scan(root, &AtomicBool::new(false)).unwrap();
    r.found.iter().map(|f| f.view()).collect()
}

fn views(name: &str) -> Vec<FoundView> {
    views_at(&fixture(name))
}

fn get<'a>(vs: &'a [FoundView], key: &str) -> &'a FoundView {
    vs.iter().find(|v| v.source_key == key).unwrap_or_else(|| panic!("{key} not found in {:?}", vs.iter().map(|v| &v.source_key).collect::<Vec<_>>()))
}

fn codes(v: &FoundView) -> Vec<(ProblemCode, Option<u32>)> {
    v.problems.iter().map(|p| (p.code, p.line)).collect()
}

/// Everything a scan hands to the window, as text.
fn payload(name: &str) -> String {
    serde_json::to_string(&views(name)).unwrap()
}

#[test]
fn nextjs_prisma() {
    let vs = views("nextjs-prisma");
    assert_eq!(vs.len(), 4, "node_modules and .next decoys are skipped");
    let dev = get(&vs, ".env:DATABASE_URL");
    assert_eq!((dev.kind, dev.host.as_deref(), dev.environment, dev.status), (Some(DbKind::Postgres), Some("localhost"), Environment::Dev, Status::Ready));
    assert!(dev.has_password);
    assert_eq!(dev.masked.as_deref(), Some("postgresql://n111_app:****@localhost/n111_shop?schema=public"));
    let pool = get(&vs, ".env.production:DATABASE_URL");
    assert_eq!(pool.environment, Environment::Prod);
    assert!(pool.transaction_pool);
    assert_eq!(pool.ssl_mode, Some(SslMode::Require));
    let direct = get(&vs, ".env.production:DIRECT_URL");
    assert!(!direct.transaction_pool);
    let tpl = get(&vs, ".env.example:DATABASE_URL");
    assert_eq!(tpl.status, Status::Template);
    // The password is in Rust only.
    let text = payload("nextjs-prisma");
    for secret in ["n111_canary_dbpw", "n111_canary_stripe", "n111_canary_ai", "STRIPE_SECRET_KEY", "OPENAI_API_KEY", "NEXTAUTH_SECRET", "n111_decoy"] {
        assert!(!text.contains(secret), "{secret} leaked into the scan payload");
    }
}

#[test]
fn drizzle_neon() {
    let vs = views("drizzle-neon");
    let pooled = get(&vs, ".env.local:DATABASE_URL");
    assert!(pooled.transaction_pool, "-pooler is PgBouncer in transaction mode");
    assert_eq!(pooled.ssl_mode, Some(SslMode::VerifyFull), "Neon uses a public CA: sslmode=require is raised");
    // A remote host with nothing saying "development" counts as production.
    assert_eq!(pooled.environment, Environment::Prod);
    assert!(pooled.reasons.iter().any(|r| r.signal == scan::Signal::Unclear));
    assert!(!get(&vs, ".env.local:DATABASE_URL_UNPOOLED").transaction_pool);
}

#[test]
fn supabase_local() {
    let vs = views("supabase-local");
    let local = get(&vs, "supabase/config.toml:db");
    assert_eq!((local.host.as_deref(), local.port, local.environment), (Some("127.0.0.1"), Some(54322), Environment::Dev));
    let api = get(&vs, ".env.local:NEXT_PUBLIC_SUPABASE_URL");
    assert_eq!(api.status, Status::Unresolved);
    assert_eq!(codes(api)[0].0, ProblemCode::SupabaseProjectOnly);
}

#[test]
fn knex_django_rails() {
    let vs = views("knex-app");
    assert_eq!(get(&vs, "knexfile.js:development").environment, Environment::Dev);
    assert_eq!(get(&vs, ".env.production:DATABASE_URL").environment, Environment::Prod);
    let t = get(&vs, "knexfile.js:test");
    assert_eq!((t.kind, t.environment), (Some(DbKind::Sqlite), Environment::Test));
    assert_eq!(codes(t), vec![(ProblemCode::FileMissing, Some(15))]);

    let vs = views("django-app");
    let d = get(&vs, "mysite/settings.py:default");
    assert_eq!((d.kind, d.host.as_deref(), d.port, d.environment), (Some(DbKind::Mysql), Some("localhost"), Some(3306), Environment::Dev));
    assert!(d.has_password);
    assert_eq!(get(&vs, ".env:ANALYTICS_DATABASE_URL").environment, Environment::Prod);

    let vs = views("rails-app");
    assert_eq!(get(&vs, "config/database.yml:development").environment, Environment::Dev);
    assert_eq!(get(&vs, "config/database.yml:test").environment, Environment::Test);
    let p = get(&vs, "config/database.yml:production:url");
    assert_eq!((p.status, p.environment), (Status::Unresolved, Environment::Prod));
    assert_eq!(codes(p), vec![(ProblemCode::VarNotSet, Some(19)), (ProblemCode::UnreadableValue, Some(22))]);
}

#[test]
fn sqlite_header_check() {
    let vs = views("sqlite-app");
    assert_eq!(vs.len(), 2, "fake.db and old.sqlite have no SQLite header");
    assert!(vs.iter().all(|v| v.kind == Some(DbKind::Sqlite) && v.status == Status::Ready && v.environment == Environment::Dev));
    assert!(vs.iter().any(|v| v.file_path.as_deref().is_some_and(|p| Path::new(p).ends_with("prisma/dev.db"))));
}

#[test]
fn mongo_redis_providers() {
    let vs = views("mongo-redis");
    let atlas = get(&vs, ".env:MONGODB_URI");
    assert_eq!((atlas.ssl_mode, atlas.environment), (Some(SslMode::VerifyFull), Environment::Prod));
    let upstash = get(&vs, ".env:REDIS_URL");
    assert_eq!(upstash.ssl_mode, Some(SslMode::VerifyFull));
    assert_eq!(get(&vs, ".env.development:MONGODB_URI").environment, Environment::Dev);
    assert!(!payload("mongo-redis").contains("n111_canary"));
}

#[test]
fn laravel_internal_hosts() {
    let vs = views("laravel-app");
    let db = get(&vs, ".env:DB_*");
    assert_eq!((db.kind, db.port, db.environment), (Some(DbKind::Mysql), Some(3306), Environment::Dev));
    let redis = get(&vs, ".env:REDIS_*");
    assert!(!redis.has_password, "REDIS_PASSWORD=null means no password");
    assert_eq!(codes(redis)[0].0, ProblemCode::InternalOnly);
    assert_eq!(codes(get(&vs, ".env.staging:DATABASE_URL"))[0].0, ProblemCode::InternalOnly);
    let public = get(&vs, ".env.staging:DATABASE_PUBLIC_URL");
    assert_eq!((public.status, public.environment, public.ssl_mode), (Status::Ready, Environment::Prod, Some(SslMode::Require)));
}

#[test]
fn hard_cases() {
    let vs = views("hard");
    assert_eq!(vs.len(), 6, "{:?}", vs.iter().map(|v| &v.source_key).collect::<Vec<_>>());
    let r = get(&vs, ".env:DATABASE_URL");
    assert_eq!((r.status, r.user.as_deref()), (Status::Ready, Some("n111_ref")), "${{VAR}} between listed names expands");
    assert_eq!(codes(get(&vs, ".env:PROD_DATABASE_URL")), vec![(ProblemCode::RefersToOtherVars, Some(6))]);
    assert_eq!(codes(get(&vs, ".env:REPORTING_DATABASE_URL")), vec![(ProblemCode::NotConnectionString, Some(7))]);
    assert_eq!(codes(get(&vs, ".env:QUOTED_DATABASE_URL")), vec![(ProblemCode::UnterminatedQuote, Some(8))]);
    let dz = get(&vs, "apps/web/drizzle.config.ts:");
    assert_eq!(codes(dz), vec![(ProblemCode::UnreadableValue, Some(7)), (ProblemCode::UnreadableValue, Some(9))]);
    assert_eq!(dz.environment, Environment::Prod);
    let text = payload("hard");
    // The name `SECRET_THING` may show (it is written in the database line); its value never does.
    assert!(!text.contains("n111_canary") && !text.contains("n111_decoy") && !text.contains("n111_ref_pw"), "{text}");
}

#[test]
fn unsupported_kinds() {
    let vs = views("unsupported");
    let crdb = get(&vs, ".env:COCKROACH_DATABASE_URL");
    assert!(crdb.cockroach);
    assert_eq!((crdb.kind, crdb.ssl_mode), (Some(DbKind::Postgres), Some(SslMode::VerifyFull)));
    assert_eq!(get(&vs, ".env:DATABASE_URL").unsupported.as_deref(), Some("sqlserver"));
    assert_eq!(get(&vs, "schema.prisma:db").unsupported.as_deref(), Some("sqlserver"));
    assert_eq!(get(&vs, ".env:TURSO_DATABASE_URL").status, Status::Unsupported);
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("n111_scan_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[path = "common/access.rs"]
mod access;

#[test]
fn links_outside_and_big_files() {
    let outside = scratch("outside");
    std::fs::write(outside.join(".env"), "DATABASE_URL=postgres://n111_out:n111_canary_out@outside/db\n").unwrap();
    std::fs::write(outside.join("leak.db"), b"SQLite format 3\0").unwrap();
    let root = scratch("project");
    std::fs::write(root.join(".env"), "DATABASE_URL=postgres://n111_in@localhost/n111_in\n").unwrap();
    access::link_dir(&outside, &root.join("linked"));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join(".env"), root.join(".env.local")).unwrap();
        std::os::unix::fs::symlink(outside.join("leak.db"), root.join("leak.db")).unwrap();
    }
    // A link inside the project is fine.
    std::fs::create_dir_all(root.join("conf")).unwrap();
    std::fs::write(root.join("conf/.env"), "REDIS_URL=redis://localhost:6379\n").unwrap();
    access::link_dir(&root.join("conf"), &root.join("conf-link"));
    // Over 256 KB: skipped, named in the list.
    let mut big = String::from("DATABASE_URL=postgres://n111_big@localhost/n111_big\n");
    while big.len() <= 256 * 1024 {
        big.push_str("# padding padding padding padding padding padding padding\n");
    }
    std::fs::create_dir_all(root.join("big")).unwrap();
    std::fs::write(root.join("big/.env"), &big).unwrap();

    let r = scan::scan(&root, &AtomicBool::new(false)).unwrap();
    let vs: Vec<_> = r.found.iter().map(|f| f.view()).collect();
    let text = serde_json::to_string(&vs).unwrap();
    assert!(!text.contains("n111_out") && !text.contains("leak.db") && !text.contains("n111_big"), "{text}");
    assert!(text.contains("n111_in"));
    assert_eq!(vs.iter().filter(|v| v.kind == Some(DbKind::Redis)).count(), 1, "the in-project link doesn't double the result");
    assert!(r.skipped.iter().any(|s| s.reason == SkipReason::TooLarge && s.file == "big/.env"), "{:?}", r.skipped);
    assert!(r.skipped.iter().any(|s| s.reason == SkipReason::LinkOutsideProject), "{:?}", r.skipped);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
}

/// A project folder and files with Chinese names (and a space): read, named and pointed to as is.
#[test]
fn chinese_paths() {
    let root = scratch("\u{6211}\u{7684} \u{9879}\u{76ee}");
    std::fs::create_dir_all(root.join("\u{540e}\u{7aef}")).unwrap();
    std::fs::write(root.join("\u{540e}\u{7aef}/.env"), "DATABASE_URL=postgres://n111_cn@localhost:5432/n111_cn\n").unwrap();
    std::fs::write(root.join("\u{6570}\u{636e}.sqlite"), b"SQLite format 3\0").unwrap();
    let r = scan::scan(&root, &AtomicBool::new(false)).unwrap();
    let vs: Vec<_> = r.found.iter().map(|f| f.view()).collect();
    let pg = vs.iter().find(|v| v.kind == Some(DbKind::Postgres)).expect("found");
    assert_eq!(pg.sources[0].file, "\u{540e}\u{7aef}/.env");
    assert_eq!(pg.user.as_deref(), Some("n111_cn"));
    let lite = vs.iter().find(|v| v.kind == Some(DbKind::Sqlite)).expect("sqlite found");
    assert!(lite.file_path.as_deref().unwrap().ends_with("\u{6570}\u{636e}.sqlite"), "{:?}", lite.file_path);
    assert!(r.root.to_string_lossy().contains("\u{9879}\u{76ee}"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cancel_and_not_a_directory() {
    assert!(matches!(scan::scan(&fixture("hard"), &AtomicBool::new(true)), Err(scan::ScanError::Cancelled)));
    assert!(matches!(scan::scan(&fixture("hard/.env"), &AtomicBool::new(false)), Err(scan::ScanError::NotADirectory)));
}

/// A medium project: a few hundred source files, tens of thousands in node_modules, build output.
#[test]
fn medium_project_is_fast() {
    let root = scratch("medium");
    std::fs::write(root.join(".env"), "DATABASE_URL=postgres://n111_m@localhost/n111_m\n").unwrap();
    std::fs::write(root.join("package.json"), "{}").unwrap();
    for d in 0..40 {
        let dir = root.join(format!("src/feature{d}/components"));
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..15 {
            std::fs::write(dir.join(format!("c{f}.tsx")), "export {}\n").unwrap();
        }
    }
    let mut n = 0usize;
    for p in 0..400 {
        let dir = root.join(format!("node_modules/pkg{p}/lib/sub"));
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..60 {
            std::fs::write(dir.join(format!("f{f}.js")), "").unwrap();
            n += 1;
        }
        std::fs::write(root.join(format!("node_modules/pkg{p}/.env")), "DATABASE_URL=postgres://n111_decoy@x/y\n").unwrap();
    }
    for f in 0..3000 {
        let dir = root.join(format!(".next/cache/{}", f % 50));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{f}.json")), "").unwrap();
    }
    assert!(n >= 24000);
    // Warm the file system cache the way a second open would; report the cold run too.
    let cold = scan::scan(&root, &AtomicBool::new(false)).unwrap();
    let mut best = f64::MAX;
    for _ in 0..5 {
        let r = scan::scan(&root, &AtomicBool::new(false)).unwrap();
        assert_eq!(r.found.len(), 1);
        best = best.min(r.stats.elapsed_ms);
    }
    eprintln!("medium project: {} files on disk, cold {:.1} ms, warm best {:.1} ms, entries visited {}", n + 3602, cold.stats.elapsed_ms, best, cold.stats.entries);
    assert!(cold.stats.elapsed_ms < 500.0 && best < 500.0);
    let _ = std::fs::remove_dir_all(&root);
}
