//! Reads `~/.ssh/config` (never writes it) so a connection can be filled from a `Host` alias.
//!
//! Supported: `Host` patterns (wildcards, negation; first value wins like OpenSSH), `Include`
//! (with `*` globs, relative to `~/.ssh`), `HostName`, `User`, `Port`, `IdentityFile`
//! (several), `IdentityAgent`, `ProxyJump` (several hops; hops may be aliases themselves),
//! `ProxyCommand` (reported as unsupported), `UserKnownHostsFile`, `ServerAliveInterval`.
//! `Match` blocks are skipped (they depend on things the app cannot evaluate).
//!
//! `DB_CLIENT_SSH_CONFIG` points to a different file (tests and screenshots use one).

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::known_hosts::wildcard_match;

pub const ENV_OVERRIDE: &str = "DB_CLIENT_SSH_CONFIG";

#[derive(Debug, Clone)]
struct Block {
    /// `Host` patterns; empty for options before the first `Host` (apply to all).
    patterns: Vec<String>,
    /// `Match` block: never applied.
    is_match: bool,
    options: Vec<(String, Vec<String>)>,
}

#[derive(Debug, Clone, Default)]
pub struct SshConfigFile {
    pub path: PathBuf,
    blocks: Vec<Block>,
}

/// A jump host from `ProxyJump`, resolved through the config.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedHop {
    /// What the config / ProxyJump called it (alias or host name).
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    /// First `IdentityFile` that exists, `~` expanded.
    pub identity_file: Option<String>,
}

/// One `Host` alias with everything that applies to it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HostEntry {
    pub alias: String,
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub identity_file: Option<String>,
    /// `IdentityAgent` (expanded); `None` = `SSH_AUTH_SOCK`.
    pub identity_agent: Option<String>,
    /// Jump hosts in connection order.
    pub jumps: Vec<ResolvedHop>,
    /// The raw `ProxyJump` value, for display.
    pub proxy_jump: Option<String>,
    /// Set when the alias uses `ProxyCommand`, which the app does not run.
    pub proxy_command: Option<String>,
    pub keepalive_secs: Option<u32>,
    pub user_known_hosts: Vec<String>,
}

pub fn home() -> PathBuf {
    crate::platform::home()
}

/// `~/.ssh/config`, or the file named by `DB_CLIENT_SSH_CONFIG`.
pub fn default_path() -> PathBuf {
    match std::env::var_os(ENV_OVERRIDE) {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => home().join(".ssh").join("config"),
    }
}

pub fn expand_tilde(p: &str) -> String {
    if p == "~" {
        return home().display().to_string();
    }
    let rest = p.strip_prefix("~/").or_else(|| p.strip_prefix(r"~\").filter(|_| crate::platform::WINDOWS));
    match rest {
        Some(rest) => home().join(rest).display().to_string(),
        None => p.to_owned(),
    }
}

/// Splits a config line into keyword and arguments (`Key value`, `Key=value`, quotes).
fn tokenize(line: &str) -> Option<(String, Vec<String>)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (key, rest) = match line.find(|c: char| c.is_whitespace() || c == '=') {
        Some(i) => (&line[..i], &line[i..]),
        None => (line, ""),
    };
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut has = false;
    for c in rest.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                has = true;
            }
            '#' if !quoted && cur.is_empty() && !has => break,
            c if c.is_whitespace() && !quoted => {
                if has || !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => cur.push(c),
        }
    }
    if has || !cur.is_empty() {
        args.push(cur);
    }
    Some((key.to_ascii_lowercase(), args))
}

impl SshConfigFile {
    /// Loads the file; a missing or unreadable file is an empty config.
    pub fn load(path: &Path) -> Self {
        let mut cfg = SshConfigFile {
            path: path.to_owned(),
            blocks: vec![Block {
                patterns: Vec::new(),
                is_match: false,
                options: Vec::new(),
            }],
        };
        cfg.read_file(path, 0);
        cfg
    }

    pub fn parse(text: &str) -> Self {
        let mut cfg = SshConfigFile {
            path: PathBuf::new(),
            blocks: vec![Block {
                patterns: Vec::new(),
                is_match: false,
                options: Vec::new(),
            }],
        };
        cfg.read_text(text, 0);
        cfg
    }

    fn read_file(&mut self, path: &Path, depth: usize) {
        if depth > 8 {
            return;
        }
        if let Ok(text) = std::fs::read_to_string(path) {
            self.read_text(&text, depth);
        }
    }

    fn read_text(&mut self, text: &str, depth: usize) {
        for line in text.lines() {
            let Some((key, args)) = tokenize(line) else {
                continue;
            };
            match key.as_str() {
                "host" => self.blocks.push(Block {
                    patterns: args,
                    is_match: false,
                    options: Vec::new(),
                }),
                "match" => self.blocks.push(Block {
                    patterns: Vec::new(),
                    is_match: true,
                    options: Vec::new(),
                }),
                "include" => {
                    for arg in args {
                        for file in include_paths(&arg) {
                            self.read_file(&file, depth + 1);
                        }
                    }
                }
                _ => {
                    if let Some(b) = self.blocks.last_mut() {
                        b.options.push((key, args));
                    }
                }
            }
        }
    }

    /// Aliases from `Host` lines (no wildcards / negations), in file order.
    pub fn aliases(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for b in &self.blocks {
            for p in &b.patterns {
                if !p.contains(['*', '?', '!']) && !out.contains(p) {
                    out.push(p.clone());
                }
            }
        }
        out
    }

    /// Option values for `name`, first match wins (IdentityFile accumulates).
    fn options_for(&self, name: &str) -> Vec<(String, Vec<String>)> {
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for b in &self.blocks {
            if b.is_match || !block_matches(&b.patterns, name) {
                continue;
            }
            for (k, v) in &b.options {
                let repeatable = matches!(k.as_str(), "identityfile" | "userknownhostsfile");
                if repeatable || !out.iter().any(|(ok, _)| ok == k) {
                    out.push((k.clone(), v.clone()));
                }
            }
        }
        out
    }

    fn first<'a>(opts: &'a [(String, Vec<String>)], key: &str) -> Option<&'a str> {
        opts.iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| v.first())
            .map(String::as_str)
    }

    /// Everything that applies to `alias`, with jump hosts resolved through the config.
    pub fn resolve(&self, alias: &str) -> HostEntry {
        self.resolve_depth(alias, 0)
    }

    fn resolve_depth(&self, alias: &str, depth: usize) -> HostEntry {
        let opts = self.options_for(alias);
        let host = Self::first(&opts, "hostname")
            .map(|h| h.replace("%h", alias))
            .unwrap_or_else(|| alias.to_owned());
        let port = Self::first(&opts, "port")
            .and_then(|p| p.parse().ok())
            .unwrap_or(22);
        let user = Self::first(&opts, "user").map(str::to_owned);
        let identity_files: Vec<String> = opts
            .iter()
            .filter(|(k, _)| k == "identityfile")
            .filter_map(|(_, v)| v.first())
            .map(|f| expand_tokens(f, alias, &host, user.as_deref()))
            .collect();
        // The first one that exists; otherwise the first one named (so the UI shows it).
        let identity_file = identity_files
            .iter()
            .find(|f| Path::new(f).exists())
            .or(identity_files.first())
            .cloned();
        let identity_agent = Self::first(&opts, "identityagent")
            .filter(|a| !a.eq_ignore_ascii_case("none"))
            .map(|a| {
                if a == "SSH_AUTH_SOCK" {
                    std::env::var("SSH_AUTH_SOCK").unwrap_or_default()
                } else {
                    expand_tokens(a, alias, &host, user.as_deref())
                }
            })
            .filter(|a| !a.is_empty());
        let proxy_jump = Self::first(&opts, "proxyjump")
            .filter(|p| !p.eq_ignore_ascii_case("none"))
            .map(str::to_owned);
        let mut jumps = Vec::new();
        if let Some(pj) = &proxy_jump {
            if depth < 5 {
                for spec in pj.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    let (u, h, p) = parse_jump(spec);
                    let resolved = self.resolve_depth(&h, depth + 1);
                    // A jump that has its own ProxyJump: its hops come first.
                    jumps.extend(resolved.jumps.iter().cloned());
                    jumps.push(ResolvedHop {
                        name: spec.to_owned(),
                        host: resolved.host,
                        port: p.unwrap_or(resolved.port),
                        user: u.or(resolved.user),
                        identity_file: resolved.identity_file,
                    });
                }
            }
        }
        HostEntry {
            alias: alias.to_owned(),
            host,
            port,
            user,
            identity_file,
            identity_agent,
            jumps,
            proxy_jump,
            proxy_command: Self::first(&opts, "proxycommand")
                .filter(|p| !p.eq_ignore_ascii_case("none"))
                .map(|_| {
                    opts.iter()
                        .find(|(k, _)| k == "proxycommand")
                        .map(|(_, v)| v.join(" "))
                        .unwrap_or_default()
                }),
            keepalive_secs: Self::first(&opts, "serveraliveinterval").and_then(|s| s.parse().ok()),
            user_known_hosts: opts
                .iter()
                .filter(|(k, _)| k == "userknownhostsfile")
                .flat_map(|(_, v)| v.iter())
                .filter(|f| !f.eq_ignore_ascii_case("none"))
                .map(|f| expand_tilde(f))
                .collect(),
        }
    }

    /// `IdentityAgent` for a host typed by hand (the matching `Host *` rules apply too).
    pub fn identity_agent_for(&self, host: &str) -> Option<String> {
        self.resolve(host).identity_agent
    }
}

fn block_matches(patterns: &[String], name: &str) -> bool {
    if patterns.is_empty() {
        return true; // options before the first Host line
    }
    let name = name.to_ascii_lowercase();
    let mut matched = false;
    for p in patterns {
        let p = p.to_ascii_lowercase();
        if let Some(neg) = p.strip_prefix('!') {
            if wildcard_match(neg, &name) {
                return false;
            }
        } else if wildcard_match(&p, &name) {
            matched = true;
        }
    }
    matched
}

/// `[user@]host[:port]` or `ssh://[user@]host[:port]`.
fn parse_jump(spec: &str) -> (Option<String>, String, Option<u16>) {
    let spec = spec.strip_prefix("ssh://").unwrap_or(spec);
    let (user, rest) = match spec.rsplit_once('@') {
        Some((u, r)) => (Some(u.to_owned()), r),
        None => (None, spec),
    };
    if let Some(inner) = rest.strip_prefix('[') {
        // [v6]:port
        if let Some((h, tail)) = inner.split_once(']') {
            let port = tail.strip_prefix(':').and_then(|p| p.parse().ok());
            return (user, h.to_owned(), port);
        }
    }
    match rest.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !h.contains(':') => {
            (user, h.to_owned(), p.parse().ok())
        }
        _ => (user, rest.to_owned(), None),
    }
}

/// `%d` home, `%h` host, `%n` alias, `%r` remote user, `%u` local user, `%%`, `~`.
fn expand_tokens(s: &str, alias: &str, host: &str, user: Option<&str>) -> String {
    let home = home().display().to_string();
    let local_user = crate::platform::user_name().unwrap_or_default();
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('d') => out.push_str(&home),
                Some('h') => out.push_str(host),
                Some('n') => out.push_str(alias),
                Some('r') => out.push_str(user.unwrap_or(&local_user)),
                Some('u') => out.push_str(&local_user),
                Some('%') => out.push('%'),
                Some(o) => {
                    out.push('%');
                    out.push(o);
                }
                None => out.push('%'),
            }
        } else {
            out.push(c);
        }
    }
    expand_tilde(&out)
}

/// `Include` arguments: absolute or relative to `~/.ssh`, `*` / `?` in the file name.
fn include_paths(arg: &str) -> Vec<PathBuf> {
    let expanded = expand_tilde(arg);
    let path = if Path::new(&expanded).is_absolute() {
        PathBuf::from(expanded)
    } else {
        home().join(".ssh").join(expanded)
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.contains(['*', '?']) {
        return vec![path];
    }
    let Some(dir) = path.parent() else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| wildcard_match(&name, &n.to_string_lossy()))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
# Global defaults first in this file
ServerAliveInterval 20

Host bastion
    HostName bastion.example.com
    User jump
    Port 2200
    IdentityFile /keys/jump_ed25519

Host internal db-*  !db-skip
    HostName=10.0.0.5
    User "deploy"
    ProxyJump bastion
    IdentityFile /keys/a
    IdentityFile /keys/b

Host chain
    HostName chain.internal
    ProxyJump admin@internal:2022,other.example.org

Host legacy
    ProxyCommand ssh -W %h:%p bastion

Match host foo
    User wrong

Host *
    User fallback
    IdentityAgent ~/agent.sock
"#;

    #[test]
    fn aliases_skip_patterns() {
        let cfg = SshConfigFile::parse(SAMPLE);
        assert_eq!(cfg.aliases(), ["bastion", "internal", "chain", "legacy"]);
    }

    #[test]
    fn resolve_first_value_wins() {
        let cfg = SshConfigFile::parse(SAMPLE);
        let b = cfg.resolve("bastion");
        assert_eq!(b.host, "bastion.example.com");
        assert_eq!(b.port, 2200);
        assert_eq!(b.user.as_deref(), Some("jump"));
        assert_eq!(b.identity_file.as_deref(), Some("/keys/jump_ed25519"));
        assert_eq!(b.keepalive_secs, Some(20));
        assert_eq!(
            b.identity_agent,
            Some(home().join("agent.sock").display().to_string())
        );
        assert!(b.jumps.is_empty());

        let i = cfg.resolve("internal");
        assert_eq!(i.host, "10.0.0.5");
        assert_eq!(i.user.as_deref(), Some("deploy"));
        assert_eq!(i.identity_file.as_deref(), Some("/keys/a"));
        assert_eq!(
            i.jumps,
            vec![ResolvedHop {
                name: "bastion".into(),
                host: "bastion.example.com".into(),
                port: 2200,
                user: Some("jump".into()),
                identity_file: Some("/keys/jump_ed25519".into()),
            }]
        );
        // Wildcard pattern in the same block; negation excludes.
        assert_eq!(cfg.resolve("db-7").host, "10.0.0.5");
        assert_eq!(cfg.resolve("db-skip").host, "db-skip");
        assert_eq!(cfg.resolve("db-skip").user.as_deref(), Some("fallback"));
    }

    #[test]
    fn multi_hop_jumps_resolve_recursively() {
        let cfg = SshConfigFile::parse(SAMPLE);
        let c = cfg.resolve("chain");
        let names: Vec<_> = c
            .jumps
            .iter()
            .map(|h| (h.host.as_str(), h.port, h.user.as_deref()))
            .collect();
        assert_eq!(
            names,
            [
                // internal's own ProxyJump (bastion) comes first.
                ("bastion.example.com", 2200, Some("jump")),
                ("10.0.0.5", 2022, Some("admin")),
                ("other.example.org", 22, Some("fallback")),
            ]
        );
        assert!(cfg.resolve("legacy").proxy_command.is_some());
    }

    #[test]
    fn jump_specs() {
        assert_eq!(parse_jump("a@b:2"), (Some("a".into()), "b".into(), Some(2)));
        assert_eq!(parse_jump("b"), (None, "b".into(), None));
        assert_eq!(
            parse_jump("ssh://u@[::1]:22"),
            (Some("u".into()), "::1".into(), Some(22))
        );
    }

    #[test]
    fn tokenizer() {
        assert_eq!(tokenize("  # x"), None);
        assert_eq!(tokenize("Key=v").unwrap(), ("key".into(), vec!["v".into()]));
        assert_eq!(
            tokenize("IdentityFile \"/a b/c\" # note").unwrap(),
            ("identityfile".into(), vec!["/a b/c".into()])
        );
    }
}
