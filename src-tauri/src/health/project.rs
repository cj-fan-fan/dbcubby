//! Looking through the project folder a connection was created from (1.11.0) for the
//! Supabase service key in code that ends up in the browser.
//!
//! Only the file, the line and the kind of match are kept: the key itself never leaves
//! [`scan_file`] (not in results, logs, AI text or exports). Limits on entries, files, bytes,
//! file size, depth and time; symbolic links are never followed (so no loops); can be
//! cancelled. Running out of a limit is reported, never treated as a complete "OK".

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use zeroize::Zeroizing;

use super::classify::{self, Side};

pub const MAX_ENTRIES: usize = 30_000;
pub const MAX_FILES: usize = 5_000;
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// Folder levels below the project folder (Next's `app/(group)/a/[id]/b/c/components/x.tsx`
/// is 8 already); deeper folders are counted and the result says the scan was cut.
pub const MAX_DEPTH: usize = 12;
pub const TIME_LIMIT: Duration = Duration::from_secs(5);
/// Lines longer than this are looked at only in their first part (minified code).
const MAX_LINE: usize = 64 * 1024;

const CODE_EXT: &[&str] = &["js", "jsx", "ts", "tsx", "mjs", "cjs", "mts", "cts", "vue", "svelte", "astro", "html", "htm"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    /// A JWT whose role is `service_role`.
    JwtServiceRole,
    /// A `sb_secret_…` key.
    SbSecret,
    /// A browser-visible variable named like the service key.
    PublicEnvName,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyHit {
    pub file: String,
    pub line: u32,
    pub kind: KeyKind,
    pub side: Side,
    /// The variable name when the match is on one (never its value).
    pub var: Option<String>,
    /// The JWT names this Supabase project (`ref`).
    pub same_project: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScanStats {
    pub entries: usize,
    pub files: usize,
    pub bytes: u64,
    pub too_big: usize,
    /// Folders deeper than [`MAX_DEPTH`], not looked into.
    pub too_deep: usize,
    /// A limit (entries, files, bytes, time, depth) left part of the project unread.
    pub capped: bool,
    pub cancelled: bool,
}

pub struct Limits {
    pub entries: usize,
    pub files: usize,
    pub file_bytes: u64,
    pub total_bytes: u64,
    pub time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { entries: MAX_ENTRIES, files: MAX_FILES, file_bytes: MAX_FILE_BYTES, total_bytes: MAX_TOTAL_BYTES, time: TIME_LIMIT }
    }
}

fn wanted(name: &str, rel_dirs: &[String]) -> bool {
    if name.starts_with(".env") {
        return true;
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    if CODE_EXT.contains(&ext.as_str()) {
        return true;
    }
    // JSON only where it is served as is.
    ext == "json" && rel_dirs.iter().any(|d| d == "public" || d == "static")
}

/// Walks `root` for the service key. `project_ref`: the connection's Supabase project, if
/// known, to say a key belongs to it.
pub fn scan(root: &Path, project_ref: Option<&str>, cancel: &AtomicBool, limits: &Limits) -> (Vec<KeyHit>, ScanStats) {
    let started = Instant::now();
    let vite = ["vite.config.js", "vite.config.ts", "vite.config.mjs", "vite.config.mts", "vite.config.cjs"]
        .iter()
        .any(|f| root.join(f).is_file());
    let mut stats = ScanStats::default();
    let mut hits = Vec::new();
    // (directory, relative path parts)
    let mut stack: Vec<(PathBuf, Vec<String>)> = vec![(root.to_path_buf(), Vec::new())];
    'walk: while let Some((dir, rel)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            if cancel.load(Ordering::Relaxed) {
                stats.cancelled = true;
                break 'walk;
            }
            stats.entries += 1;
            if stats.entries > limits.entries || started.elapsed() > limits.time {
                stats.capped = true;
                break 'walk;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            // `symlink_metadata`: a link is never followed, file or folder.
            let Ok(meta) = std::fs::symlink_metadata(e.path()) else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if crate::project::scan::SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                if rel.len() + 1 >= MAX_DEPTH {
                    stats.too_deep += 1;
                    stats.capped = true;
                    continue;
                }
                let mut r = rel.clone();
                r.push(name);
                stack.push((e.path(), r));
                continue;
            }
            if !meta.is_file() || !wanted(&name, &rel) {
                continue;
            }
            if meta.len() > limits.file_bytes {
                stats.too_big += 1;
                continue;
            }
            if stats.files >= limits.files || stats.bytes + meta.len() > limits.total_bytes {
                stats.capped = true;
                break 'walk;
            }
            stats.files += 1;
            stats.bytes += meta.len();
            // Wiped when dropped: `.env` files hold other secrets too.
            let mut buf = Zeroizing::new(Vec::new());
            if std::fs::File::open(e.path())
                .and_then(|f| f.take(limits.file_bytes).read_to_end(&mut buf))
                .is_err()
            {
                continue;
            }
            let rel_file = if rel.is_empty() { name.clone() } else { format!("{}/{}", rel.join("/"), name) };
            scan_file(&rel_file, &name, &buf, vite, project_ref, &mut hits);
            // The bytes read are dropped here, key and all.
        }
    }
    (hits, stats)
}

/// Variables a `.env` file hands to the browser bundle. Only these lines of a `.env` file are
/// looked at; every other line is skipped as it is read (1.11.0's rule: other secrets in
/// `.env`, a Stripe or OpenAI key, are never parsed, copied or kept).
pub const ENV_PUBLIC_PREFIXES: &[&str] = &["NEXT_PUBLIC_", "VITE_", "EXPO_PUBLIC_", "PUBLIC_", "NUXT_PUBLIC_", "REACT_APP_", "GATSBY_"];

fn env_public(name: &str) -> bool {
    ENV_PUBLIC_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// `next.config.*` and `vite.config.*`: run on the server, but `env: {…}` (Next) and
/// `define: {…}` (Vite) are copied into the browser bundle.
fn bundling_config(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["next.config.", "vite.config."].iter().any(|p| lower.starts_with(p))
}

/// Tracks whether a line of a bundling config is inside its `env: {` / `define: {` /
/// `publicRuntimeConfig: {` object (by counting braces from there).
#[derive(Default)]
struct BundleBlock {
    depth: i32,
}

impl BundleBlock {
    /// Feeds one line; true when (part of) it is inside the block.
    fn line(&mut self, line: &str) -> bool {
        let mut inside = self.depth > 0;
        let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        let mut rest = compact.as_str();
        if self.depth == 0 {
            let start = ["env:{", "define:{", "publicRuntimeConfig:{", "env={"]
                .iter()
                .filter_map(|k| rest.find(k).map(|i| i + k.len() - 1))
                .min();
            match start {
                Some(i) => {
                    rest = rest.get(i..).unwrap_or_default();
                    inside = true;
                }
                None => return false,
            }
        }
        for c in rest.chars() {
            match c {
                '{' => self.depth += 1,
                '}' => self.depth -= 1,
                _ => {}
            }
            if self.depth <= 0 {
                self.depth = 0;
                break;
            }
        }
        inside
    }
}

/// Looks at one file's bytes; pushes hits that end up in the browser (or might).
pub fn scan_file(rel: &str, name: &str, bytes: &[u8], vite: bool, project_ref: Option<&str>, hits: &mut Vec<KeyHit>) {
    // Invalid UTF-8 is replaced into a copy that is wiped too.
    let owned: Zeroizing<String>;
    let text: &str = match std::str::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => {
            owned = Zeroizing::new(String::from_utf8_lossy(bytes).into_owned());
            owned.as_str()
        }
    };
    let env = name.starts_with(".env");
    let config = !env && bundling_config(name);
    let mut block = BundleBlock::default();
    let file_side = if env {
        Side::Backend
    } else if config {
        Side::Unsure
    } else {
        let head: String = text.chars().take(2048).collect();
        classify::file_side(rel, &head, vite)
    };
    for (i, line) in text.lines().enumerate() {
        let lineno = u32::try_from(i + 1).unwrap_or(u32::MAX);
        let line = match line.char_indices().nth(MAX_LINE) {
            Some((cut, _)) => line.get(..cut).unwrap_or(line),
            None => line,
        };
        // One hit per line (the finding's target is file + line): a key value found on a line
        // already reported for its variable name replaces that, being the stronger evidence.
        let mut push = |kind: KeyKind, side: Side, var: Option<String>, same: bool| {
            if side == Side::Backend {
                return;
            }
            match hits.iter_mut().find(|h| h.file == rel && h.line == lineno) {
                Some(h) if h.kind == KeyKind::PublicEnvName && kind != KeyKind::PublicEnvName => {
                    h.kind = kind;
                    h.same_project = same;
                }
                Some(_) => {}
                None => hits.push(KeyHit { file: rel.to_owned(), line: lineno, kind, side, var, same_project: same }),
            }
        };
        // What side this line's value is on: in `.env` files, the variable's prefix; lines of
        // other variables are skipped before their value is looked at.
        let (side, var) = if env {
            match env_assignment(line) {
                Some((n, value_empty)) if env_public(n) => {
                    if classify::public_secret_name(n) && !value_empty {
                        push(KeyKind::PublicEnvName, Side::Frontend, Some(n.to_owned()), false);
                    }
                    (Side::Frontend, Some(n.to_owned()))
                }
                _ => continue,
            }
        } else if config {
            // Inside `env` / `define`: bundled into the browser. Elsewhere in the file: can't
            // tell for sure (a suggestion, not a danger).
            (if block.line(line) { Side::Frontend } else { Side::Unsure }, None)
        } else {
            for n in public_var_refs(line) {
                if classify::public_secret_name(&n) {
                    push(KeyKind::PublicEnvName, Side::Frontend, Some(n), false);
                }
            }
            (file_side, None)
        };
        for (s, e) in classify::jwt_spans(line) {
            if let Some((role, r#ref)) = line.get(s..e).and_then(classify::jwt_claims) {
                if role == "service_role" {
                    let same = matches!((project_ref, r#ref.as_deref()), (Some(a), Some(b)) if a == b);
                    push(KeyKind::JwtServiceRole, side, var.clone(), same);
                }
            }
        }
        if classify::sb_secret(line) {
            push(KeyKind::SbSecret, side, var.clone(), false);
        }
    }
}

/// `NAME=value` (or `export NAME=value`): the name and whether the value is empty.
fn env_assignment(line: &str) -> Option<(&str, bool)> {
    let t = line.trim_start();
    if t.starts_with('#') {
        return None;
    }
    let t = t.strip_prefix("export ").unwrap_or(t);
    let (n, v) = t.split_once('=')?;
    let n = n.trim();
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let v = v.trim().trim_matches(['"', '\'']);
    Some((n, v.is_empty()))
}

/// Browser-visible variables a line of code reads (`process.env.NEXT_PUBLIC_X`,
/// `import.meta.env.VITE_X`).
fn public_var_refs(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    for marker in ["process.env.", "import.meta.env.", "$env/static/public", "env."] {
        let mut from = 0;
        while let Some(off) = line.get(from..).and_then(|r| r.find(marker)) {
            let start = from + off + marker.len();
            let name: String = line
                .get(start..)
                .unwrap_or_default()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if classify::public_env_name(&name) && !out.contains(&name) {
                out.push(name);
            }
            from = start;
        }
    }
    out
}

/// `[api] schemas = [...]` of `supabase/config.toml`, read line by line (256 KB at most).
pub fn supabase_api_schemas(root: &Path) -> Option<Vec<String>> {
    let path = root.join("supabase").join("config.toml");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 256 * 1024 {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let mut in_api = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_api = t == "[api]";
            continue;
        }
        if !in_api {
            continue;
        }
        if let Some(rest) = t.strip_prefix("schemas") {
            let rest = rest.trim_start().strip_prefix('=')?.trim();
            let inner = rest.strip_prefix('[')?.split(']').next()?;
            let v: Vec<String> = inner
                .split(',')
                .map(|s| s.trim().trim_matches(['"', '\'']).to_owned())
                .filter(|s| !s.is_empty() && s.len() <= 63)
                .take(32)
                .collect();
            return Some(v);
        }
    }
    None
}

/// Migration tools the project uses, from which files exist (contents are not read).
pub fn migration_tools(root: &Path) -> Vec<String> {
    let exists = |p: &str| std::fs::symlink_metadata(root.join(p)).is_ok();
    let mut out = Vec::new();
    if exists("supabase/migrations") {
        out.push("supabase".to_owned());
    }
    if exists("prisma/schema.prisma") || exists("schema.prisma") || exists("prisma/schema") {
        out.push("prisma".to_owned());
    }
    if ["drizzle.config.ts", "drizzle.config.js", "drizzle.config.mjs", "drizzle.config.cjs"].iter().any(|f| exists(f)) {
        out.push("drizzle".to_owned());
    }
    if ["knexfile.js", "knexfile.ts", "knexfile.mjs", "knexfile.cjs"].iter().any(|f| exists(f)) {
        out.push("knex".to_owned());
    }
    if exists("manage.py") {
        out.push("django".to_owned());
    }
    if exists("db/migrate") {
        out.push("rails".to_owned());
    }
    if exists("alembic.ini") {
        out.push("alembic".to_owned());
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn jwt(role: &str) -> String {
        let enc = |s: &str| data_encoding::BASE64URL_NOPAD.encode(s.as_bytes());
        format!("{}.{}.{}", enc(r#"{"alg":"HS256","typ":"JWT"}"#), enc(&format!(r#"{{"iss":"supabase","ref":"n113ref","role":"{role}"}}"#)), "n113sigsigsigsigsigsigsig")
    }

    #[test]
    fn env_lines() {
        let key = jwt("service_role");
        let mut hits = Vec::new();
        let body = format!("# c\nNEXT_PUBLIC_SUPABASE_URL=https://x.supabase.co\nNEXT_PUBLIC_SUPABASE_SERVICE_ROLE_KEY={key}\nSUPABASE_SERVICE_ROLE_KEY={key}\nVITE_ADMIN=\"{key}\"\n");
        scan_file(".env.local", ".env.local", body.as_bytes(), false, Some("n113ref"), &mut hits);
        let lines: Vec<(u32, KeyKind)> = hits.iter().map(|h| (h.line, h.kind)).collect();
        assert!(lines.contains(&(3, KeyKind::JwtServiceRole)), "the key itself wins over its variable name");
        assert_eq!(lines.iter().filter(|(l, _)| *l == 3).count(), 1, "one hit per line");
        assert_eq!(hits.iter().find(|h| h.line == 3).and_then(|h| h.var.as_deref()), Some("NEXT_PUBLIC_SUPABASE_SERVICE_ROLE_KEY"));
        assert!(lines.contains(&(5, KeyKind::JwtServiceRole)));
        assert!(!lines.iter().any(|(l, _)| *l == 4), "a server-only variable is fine");
        assert!(hits.iter().all(|h| h.side == Side::Frontend));
        assert!(hits.iter().filter(|h| h.kind == KeyKind::JwtServiceRole).all(|h| h.same_project));
        let dbg = format!("{hits:?}");
        assert!(!dbg.contains(&key) && !dbg.contains("n113sig"), "no key in the hits");
    }

    #[test]
    fn code_lines() {
        let key = jwt("service_role");
        let anon = jwt("anon");
        let mut hits = Vec::new();
        scan_file("src/lib/db.ts", "db.ts", format!("export const a = '{anon}'\nexport const s = createClient(url, '{key}')\n").as_bytes(), true, None, &mut hits);
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].line, hits[0].kind, hits[0].side), (2, KeyKind::JwtServiceRole, Side::Frontend));
        let mut hits = Vec::new();
        scan_file("server/admin.ts", "admin.ts", format!("const s = '{key}'\n").as_bytes(), true, None, &mut hits);
        assert!(hits.is_empty());
        let mut hits = Vec::new();
        scan_file("lib/admin.ts", "admin.ts", format!("const s = '{key}'\n").as_bytes(), false, None, &mut hits);
        assert_eq!(hits[0].side, Side::Unsure);
        let mut hits = Vec::new();
        scan_file("app/x.tsx", "x.tsx", b"'use client'\nconst k = process.env.NEXT_PUBLIC_SUPABASE_SERVICE_ROLE_KEY!\n", false, None, &mut hits);
        assert_eq!(hits[0].kind, KeyKind::PublicEnvName);
        assert_eq!(hits[0].var.as_deref(), Some("NEXT_PUBLIC_SUPABASE_SERVICE_ROLE_KEY"));
    }

    #[test]
    fn env_reads_only_public_lines() {
        // Other secrets in `.env` are skipped as read; only the variables a
        // bundler hands to the browser are looked at.
        let key = jwt("service_role");
        let stripe = ["sk", "live", "n113stripesecretvalue"].join("_");
        let body = format!(
            "STRIPE_SECRET_KEY={stripe}\nOPENAI_API_KEY=sk-n113openaisecretvalue\nexport SUPABASE_SERVICE_ROLE_KEY={key}\n\
             SECRET_JWT=\"{key}\"\nEXPO_PUBLIC_SB={key}\nNUXT_PUBLIC_SB={key}\nREACT_APP_SB={key}\nGATSBY_SB={key}\nPUBLIC_SB={key}\nVUE_ADMIN={key}\n"
        );
        let mut hits = Vec::new();
        scan_file(".env", ".env", body.as_bytes(), false, None, &mut hits);
        let lines: Vec<u32> = hits.iter().map(|h| h.line).collect();
        assert_eq!(lines, vec![5, 6, 7, 8, 9], "only the public variables");
        let dbg = format!("{hits:?}");
        for secret in ["n113stripe", "n113openai", "sk_live", "n113sig"] {
            assert!(!dbg.contains(secret), "{secret} in {dbg}");
        }
        for (n, public) in [("NEXT_PUBLIC_X", true), ("VITE_X", true), ("EXPO_PUBLIC_X", true), ("PUBLIC_X", true), ("NUXT_PUBLIC_X", true),
            ("REACT_APP_X", true), ("GATSBY_X", true), ("STRIPE_SECRET_KEY", false), ("SUPABASE_SERVICE_ROLE_KEY", false), ("MY_PUBLIC_X", false)] {
            assert_eq!(env_public(n), public, "{n}");
        }
    }

    #[test]
    fn bundling_configs() {
        // next.config `env` and vite.config `define` end up in the browser.
        let key = jwt("service_role");
        let scan1 = |rel: &str, body: String| {
            let mut hits = Vec::new();
            let name = rel.rsplit('/').next().unwrap();
            scan_file(rel, name, body.as_bytes(), false, None, &mut hits);
            hits.iter().map(|h| (h.line, h.side)).collect::<Vec<_>>()
        };
        assert_eq!(scan1("next.config.js", format!("module.exports = {{ env: {{ SUPABASE_KEY: '{key}' }} }}\n")), vec![(1, Side::Frontend)]);
        assert_eq!(
            scan1("next.config.mjs", format!("const nextConfig = {{\n  reactStrictMode: true,\n  env: {{\n    A: 'x',\n    SB: '{key}',\n  }},\n}}\nconst other = '{key}'\n")),
            vec![(5, Side::Frontend), (8, Side::Unsure)]
        );
        assert_eq!(
            scan1("vite.config.ts", format!("export default defineConfig({{\n  define: {{\n    __SB__: JSON.stringify('{key}'),\n  }},\n  server: {{ port: 3000 }},\n}})\n")),
            vec![(3, Side::Frontend)]
        );
        assert_eq!(scan1("next.config.ts", format!("const k = process.env.X ?? '{key}'\n")), vec![(1, Side::Unsure)]);
        // Other config files stay server side.
        assert!(scan1("tailwind.config.js", format!("const k = '{key}'\n")).is_empty());
        assert!(scan1("drizzle.config.ts", format!("export default {{ env: {{ k: '{key}' }} }}\n")).is_empty());
    }

    #[test]
    fn deep_folders_are_counted() {
        // Past the depth limit is said, not silently skipped.
        let dir = std::env::temp_dir().join(format!("n113_deep_{}", uuid::Uuid::new_v4()));
        let key = jwt("service_role");
        let ok = dir.join("app/(group)/a/[id]/b/c/components");
        std::fs::create_dir_all(&ok).unwrap();
        std::fs::write(ok.join("x.tsx"), format!("'use client'\nconst k = '{key}'\n")).unwrap();
        let (hits, stats) = scan(&dir, None, &AtomicBool::new(false), &Limits::default());
        assert_eq!(hits.len(), 1, "8 levels are read");
        assert!(!stats.capped);
        let deep = dir.join("a/b/c/d/e/f/g/h/i/j/k/l/m");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("y.tsx"), format!("'use client'\nconst k = '{key}'\n")).unwrap();
        let (_, stats) = scan(&dir, None, &AtomicBool::new(false), &Limits::default());
        assert!(stats.capped && stats.too_deep > 0, "{stats:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_toml() {
        let dir = std::env::temp_dir().join(format!("n113_cfg_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("supabase/migrations")).unwrap();
        std::fs::write(dir.join("supabase/config.toml"), "[db]\nport = 54322\n[api]\nenabled = true\nschemas = [\"public\", \"api\"]\n").unwrap();
        assert_eq!(supabase_api_schemas(&dir), Some(vec!["public".to_owned(), "api".to_owned()]));
        assert_eq!(migration_tools(&dir), vec!["supabase".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
