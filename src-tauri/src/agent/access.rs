//! Per-connection agent access: the level, sensitive columns / fields / keys and the agent's
//! own database account. Stored in the data directory (`agent/access.json`), so the release
//! and development builds keep separate lists, and nothing here is in `.dbconn` exports. No
//! passwords: the agent account's password is in the password store (`<id>#agent`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::store::config::{ConnectionConfig, Environment};

/// What an agent may do on a connection. Ordered: each level includes the ones before it.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "camelCase")]
pub enum Level {
    /// Not shown to agents at all (the default for every connection).
    #[default]
    None,
    /// Structure only: databases, tables, columns, indexes; never a row.
    Schema,
    /// Read-only queries.
    Read,
    /// Reads, and writes the owner approves one by one. Never on production connections.
    Write,
}

impl Level {
    pub fn label(self) -> &'static str {
        match self {
            Level::None => "不开放",
            Level::Schema => "只看结构",
            Level::Read => "只读查询",
            Level::Write => "读写",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Level::None => "none",
            Level::Schema => "schema",
            Level::Read => "read",
            Level::Write => "write",
        }
    }
}

/// A column (SQL), field path (MongoDB) or key pattern (Redis) whose values agents never see.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sensitive {
    /// SQL database / MongoDB database / Redis db number; `None` = any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// PostgreSQL schema; `None` = any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Table or collection; empty for Redis.
    #[serde(default)]
    pub table: String,
    /// Column, field path (`profile.phone`) or Redis key pattern (`session:*`).
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConnAccess {
    pub level: Level,
    pub sensitive: Vec<Sensitive>,
    /// The agent's own database user (its password: `<id>#agent`); `None` = the connection's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Column-name suggestions the owner said no to (`table.column`), not offered again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dismissed: Vec<String>,
    /// For one call only, never stored: tables agents may not read at all (SQLite FTS over
    /// sensitive data, see `derive`), for the SQLite authorizer.
    #[serde(skip)]
    pub blocked: Vec<String>,
}

/// The level a connection really has: production connections never allow writes.
pub fn effective(cfg: &ConnectionConfig, access: &ConnAccess) -> Level {
    if cfg.environment == Environment::Prod && access.level > Level::Read {
        Level::Read
    } else {
        access.level
    }
}

/// Refuses levels a connection cannot have.
pub fn validate(cfg: &ConnectionConfig, level: Level) -> DbResult<()> {
    if level == Level::Write && cfg.environment == Environment::Prod {
        return Err(
            DbError::config(trs!(AGENT_PRODUCTION_CONNECTIONS_CAN_OPEN_MOST))
                .with_code("AGENT_PROD_WRITE")
                .with_hint(trs!(AGENT_AGENTS_CANT_WRITE_PRODUCTION_DATABASES)),
        );
    }
    Ok(())
}

/// The password-store slot of the agent account.
pub fn account_slot(conn_id: &str) -> String {
    format!("{conn_id}#agent")
}

pub struct AccessStore {
    path: PathBuf,
    map: RwLock<HashMap<String, ConnAccess>>,
}

#[derive(Serialize, Deserialize, Default)]
struct File {
    #[serde(default)]
    connections: HashMap<String, ConnAccess>,
}

impl AccessStore {
    pub fn load(agent_dir: &Path) -> Self {
        let path = agent_dir.join("access.json");
        // Never through a link: it may lead where others write.
        let linked = crate::uninstall::is_link(agent_dir) || crate::uninstall::is_link(&path);
        let map = if linked { None } else { crate::platform::read_file(&path).ok() }
            .and_then(|b| serde_json::from_slice::<File>(&b).ok())
            .map(|f| f.connections)
            .unwrap_or_default();
        Self {
            path,
            map: RwLock::new(map),
        }
    }

    pub fn get(&self, conn_id: &str) -> ConnAccess {
        self.map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(conn_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn all(&self) -> HashMap<String, ConnAccess> {
        self.map.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set(&self, conn_id: &str, access: ConnAccess) -> DbResult<()> {
        let mut map = self.map.write().unwrap_or_else(|e| e.into_inner());
        let mut next = map.clone();
        if access == ConnAccess::default() {
            next.remove(conn_id);
        } else {
            next.insert(conn_id.to_owned(), access);
        }
        self.write(&next)?;
        *map = next;
        Ok(())
    }

    pub fn remove(&self, conn_id: &str) -> DbResult<()> {
        self.set(conn_id, ConnAccess::default())
    }

    fn write(&self, map: &HashMap<String, ConnAccess>) -> DbResult<()> {
        if let Some(dir) = self.path.parent() {
            super::paths::ensure_private_dir(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let file = File {
            connections: map.clone(),
        };
        std::fs::write(&tmp, serde_json::to_vec_pretty(&file)?)?;
        crate::platform::replace_file(&tmp, &self.path)?;
        Ok(())
    }
}

/// Column names that usually hold personal data or secrets: offered as sensitive, applied
/// only after the owner confirms.
pub fn suggests_sensitive(name: &str) -> bool {
    let n = name.to_lowercase();
    const WORDS: &[&str] = &[
        "password",
        "passwd",
        "pwd",
        "token",
        "secret",
        "api_key",
        "apikey",
        "access_key",
        "private_key",
        "phone",
        "mobile",
        "email",
        "e_mail",
        "id_card",
        "idcard",
        "ssn",
        "credit_card",
        "card_no",
        "card_number",
        "salt",
        "otp",
        "身份证",
        "手机",
        "电话",
        "密码",
        "邮箱",
    ];
    if WORDS.iter().any(|w| n.contains(w)) {
        return true;
    }
    // Common pinyin names (1.14.0), matched as a whole word of the name or its
    // end (`user_mima`, `lianxidianhua`, `userShouji`), so `shoujia` (售价) doesn't match.
    // Short abbreviations that mean other things are left out.
    const PINYIN: &[&str] = &[
        "mima", "denglumima", "zhifumima", "shoujihao", "shoujihaoma", "dianhua", "dianhuahaoma",
        "lianxidianhua", "shenfenzheng", "shenfenzhenghao", "shenfenzhenghaoma", "sfzh", "yinhangka",
        "yinhangkahao", "yinhangzhanghao",
    ];
    let words = pinyin_words(name);
    // `shouji` alone is also 收集 (collect): `shuju_shouji`, `shouji_shijian`. Only the whole
    // name `shouji` / `shouji_hao` counts; `shoujihao(ma)` anywhere does.
    // The whole name in any case (`ShouJi` splits into shou / ji as camel case).
    if matches!(name.trim().to_ascii_lowercase().as_str(), "shouji" | "shouji_hao" | "shouji_haoma")
        || matches!(words.join("_").as_str(), "shouji" | "shouji_hao" | "shouji_haoma")
    {
        return true;
    }
    words.iter().any(|w| PINYIN.iter().any(|p| w == p || w.ends_with(p)))
}

/// The words of a name: split at anything not a letter or digit and where a capital letter
/// follows a small one (`userMima` → user, mima), lower case.
fn pinyin_words(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        cur.push(c.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Which kinds have which tools (Redis has no tables, MongoDB no SQL).
pub fn is_sql(kind: DbKind) -> bool {
    matches!(kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_caps_at_read() {
        let mut cfg = ConnectionConfig {
            name: "x".into(),
            kind: DbKind::Postgres,
            ..serde_json::from_str(r#"{"name":"x","kind":"postgres"}"#).unwrap()
        };
        let a = ConnAccess {
            level: Level::Write,
            ..Default::default()
        };
        assert_eq!(effective(&cfg, &a), Level::Write);
        assert!(validate(&cfg, Level::Write).is_ok());
        cfg.environment = Environment::Prod;
        assert_eq!(effective(&cfg, &a), Level::Read);
        assert!(validate(&cfg, Level::Write).is_err());
        assert!(validate(&cfg, Level::Read).is_ok());
    }

    #[test]
    fn levels_are_ordered() {
        assert!(
            Level::None < Level::Schema
                && Level::Schema < Level::Read
                && Level::Read < Level::Write
        );
        assert_eq!(ConnAccess::default().level, Level::None);
    }

    #[test]
    fn suggestions() {
        for n in [
            "password",
            "user_passwd",
            "api_key",
            "AccessToken",
            "phone",
            "mobile_no",
            "email",
            "id_card",
            "身份证号",
            "手机",
        ] {
            assert!(suggests_sensitive(n), "{n}");
        }
        for n in ["id", "name", "created_at", "status"] {
            assert!(!suggests_sensitive(n), "{n}");
        }
    }

    /// Common pinyin names, and ordinary names that look close but aren't.
    #[test]
    fn n114_pinyin_suggestions() {
        for n in [
            "mima", "user_mima", "MIMA", "userMima", "denglumima", "shouji", "SHOUJI", "ShouJi", "Shouji", "SHOUJI_HAO", "Shouji_Hao", "shoujihao", "shoujihaoma",
            "shouji_hao", "shouji_haoma", "kehu_shoujihao", "lianxiShoujihao", "dianhua",
            "lianxidianhua", "shenfenzheng", "shenfenzhenghao", "sfzh", "yinhangka", "yinhangkahao", "kehu_dianhua",
        ] {
            assert!(suggests_sensitive(n), "{n}");
        }
        for n in [
            "shoujia", "shoujia_yuan", "minimal", "optimal", "maxima", "dianming", "dianpu", "shenfen", "sfz_type_count",
            "yinhang", "huahui", "jiage", "kucun", "dingdan_hao", "shangpin_mingcheng", "mimetype", "mimic",
            // `shouji` as 收集 (collect).
            "shouji_shijian", "shuju_shouji", "shoujiShijian", "xinxi_shouji", "shouji_zhuangtai", "shoujiren",
            "shoujianren", "jishouji",
            // Not the whole name: left out on purpose, a known limitation (inside a longer name
            // `shouji` is as often 收集 as a phone).
            "kehu_shouji", "huiyuan_shouji", "lianxi_shouji", "shouji_no", "shouji2", "ShouJiShiJian",
        ] {
            assert!(!suggests_sensitive(n), "{n}");
        }
    }

    #[test]
    fn store_round_trip() {
        let dir = std::env::temp_dir().join(format!("dbc-access-{}", uuid::Uuid::new_v4()));
        let s = AccessStore::load(&dir);
        assert_eq!(s.get("a").level, Level::None);
        s.set(
            "a",
            ConnAccess {
                level: Level::Read,
                sensitive: vec![Sensitive {
                    table: "users".into(),
                    name: "email".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .unwrap();
        let again = AccessStore::load(&dir);
        assert_eq!(again.get("a").level, Level::Read);
        assert_eq!(again.get("a").sensitive.len(), 1);
        again.remove("a").unwrap();
        assert_eq!(AccessStore::load(&dir).get("a").level, Level::None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
