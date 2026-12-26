//! Which server a MySQL connection reaches. AI tools and 问答 read in MySQL's read-only
//! sessions, and a write's dry run relies on rolling it back. Servers that speak MySQL's
//! protocol without being MySQL (TiDB, Vitess, SingleStore…) may accept `READ ONLY` and still
//! write, or roll back differently. So a server recognised as another product is refused;
//! any other must show what MySQL has (InnoDB) and, for reading, refuse a write in a read-only
//! session the way MySQL does ([`read_only_holds`]). Not by `version_comment` alone: MySQL
//! builds name themselves differently (RDS often says only "Source distribution").

use super::sqltools::text;
use crate::drivers::RelationalConnection;
use crate::error::DbError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Flavor {
    Mysql,
    Mariadb,
    /// Another product, by its name.
    Other(String),
    /// Nothing says MySQL (no InnoDB), or the server didn't answer.
    Unknown,
}

/// One statement, no privilege needed; only variables the server has come back.
pub const IDENTITY_SQL: &str = "SHOW VARIABLES WHERE Variable_name IN ('version', 'version_comment', 'innodb_version', 'aurora_version') \
     OR LEFT(Variable_name, 5) IN ('tidb_', 'dolt_') OR LEFT(Variable_name, 7) = 'memsql_' OR LEFT(Variable_name, 3) = 'ob_'";

/// Words in `version` / `version_comment` of products that speak MySQL's protocol but aren't
/// MySQL (lower case), and the name to say.
const OTHER_PRODUCTS: &[(&str, &str)] = &[
    ("tidb", "TiDB"),
    ("vitess", "Vitess"),
    ("planetscale", "PlanetScale"),
    ("singlestore", "SingleStore"),
    ("memsql", "SingleStore"),
    ("oceanbase", "OceanBase"),
    ("starrocks", "StarRocks"),
    ("doris", "Apache Doris"),
    ("selectdb", "SelectDB"),
    ("clickhouse", "ClickHouse"),
    ("dolt", "Dolt"),
    ("manticore", "Manticore Search"),
    ("sphinx", "Sphinx"),
    ("xpand", "Xpand"),
    ("clustrix", "Clustrix"),
    ("databend", "Databend"),
    ("matrixone", "MatrixOne"),
    ("greptime", "GreptimeDB"),
    ("polardb-x", "PolarDB-X"),
    ("polardbx", "PolarDB-X"),
    ("galaxysql", "PolarDB-X"),
    ("risingwave", "RisingWave"),
];

/// Variables only such products have (name prefixes, lower case).
const OTHER_VARIABLES: &[(&str, &str)] = &[("tidb_", "TiDB"), ("memsql_", "SingleStore"), ("ob_", "OceanBase"), ("dolt_", "Dolt")];

/// The flavor from [`IDENTITY_SQL`]'s rows (name, value).
pub fn classify(vars: &[(String, String)]) -> Flavor {
    let get = |n: &str| vars.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.as_str());
    for (k, _) in vars {
        let k = k.to_ascii_lowercase();
        if let Some((_, name)) = OTHER_VARIABLES.iter().find(|(p, _)| k.starts_with(p)) {
            return Flavor::Other((*name).to_owned());
        }
    }
    let words = format!("{} {}", get("version").unwrap_or_default(), get("version_comment").unwrap_or_default()).to_ascii_lowercase();
    if let Some((_, name)) = OTHER_PRODUCTS.iter().find(|(w, _)| words.contains(w)) {
        return Flavor::Other((*name).to_owned());
    }
    if words.contains("mariadb") {
        return Flavor::Mariadb;
    }
    let has = |n: &str| get(n).is_some_and(|v| !v.trim().is_empty());
    if has("innodb_version") || has("aurora_version") {
        Flavor::Mysql
    } else {
        Flavor::Unknown
    }
}

/// Asks the server ([`IDENTITY_SQL`]). No answer: [`Flavor::Unknown`].
pub async fn identify(rel: &dyn RelationalConnection) -> Flavor {
    let Ok(sets) = rel.execute(IDENTITY_SQL, 500).await else {
        return Flavor::Unknown;
    };
    let vars: Vec<(String, String)> = sets
        .last()
        .map(|r| r.rows.iter().filter_map(|row| Some((text(row.first()?)?, row.get(1).and_then(text).unwrap_or_default()))).collect())
        .unwrap_or_default();
    classify(&vars)
}

/// A statement MySQL and MariaDB refuse in a read-only session before looking at anything
/// else (error 1792; 1290 when the whole server is read-only), and that changes nothing where
/// a server runs it anyway: a database name can't be longer than 64 characters, so none has
/// this one. The comment in front says so to whoever reads the server's general or audit log.
pub const READ_ONLY_PROBE: &str = "/* DBCubby: checking that this session is read-only, the server refuses this statement */ \
     DROP DATABASE `dbcubby_read_only_check_000000000000000000000000000000000000000000000000`";

/// In a session just made read-only: whether the server really refuses a write
/// ([`READ_ONLY_PROBE`]).
pub async fn read_only_holds(rel: &dyn RelationalConnection) -> bool {
    match rel.execute(READ_ONLY_PROBE, 0).await {
        Ok(_) => false,
        Err(e) => refused_as_read_only(&e),
    }
}

/// The probe's error says read-only: 1792 (a read-only transaction or session) or 1290 (the
/// server runs with `read_only` / `super_read_only`).
pub fn refused_as_read_only(e: &DbError) -> bool {
    matches!(crate::drivers::mysql::error_number(e), Some(1792 | 1290))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    #[test]
    fn mysql_builds_are_mysql_whatever_they_call_themselves() {
        for (version, comment) in [
            ("8.4.3", "MySQL Community Server - GPL"),
            ("8.0.39", "MySQL Enterprise Server - Commercial"),
            ("5.7.44", "MySQL Community Server (GPL)"),
            ("8.0.39-0ubuntu0.22.04.1", "(Ubuntu)"),
            ("8.0.36-28", "Percona Server (GPL), Release 28, Revision 47601f19"),
            ("8.0.35", "Source distribution"),
            ("8.0.31-google", "(Google)"),
            ("8.4.0", "Homebrew"),
            ("9.1.0", "MySQL Community Server - GPL"),
            ("8.0.40", ""),
        ] {
            let v = vars(&[("version", version), ("version_comment", comment), ("innodb_version", version)]);
            assert_eq!(classify(&v), Flavor::Mysql, "{version} {comment}");
        }
        // Aurora names its own version.
        let v = vars(&[("version", "8.0.mysql_aurora.3.05.2"), ("version_comment", "Source distribution"), ("aurora_version", "3.05.2"), ("innodb_version", "8.0.32")]);
        assert_eq!(classify(&v), Flavor::Mysql);
        let v = vars(&[("version", "8.0.32"), ("version_comment", "Source distribution"), ("aurora_version", "3.05.2")]);
        assert_eq!(classify(&v), Flavor::Mysql);
    }

    #[test]
    fn other_products_are_named() {
        for (v, name) in [
            (vars(&[("version", "8.0.11-TiDB-v7.5.1"), ("version_comment", "TiDB Server (Apache License 2.0) Community Edition, MySQL 8.0 compatible"), ("innodb_version", "5.6.25")]), "TiDB"),
            // TiDB with its version string changed: its own variables give it away.
            (vars(&[("version", "8.0.11"), ("version_comment", ""), ("innodb_version", "5.6.25"), ("tidb_enable_noop_functions", "ON")]), "TiDB"),
            (vars(&[("version", "8.0.30-Vitess"), ("version_comment", "Version: 19.0.4"), ("innodb_version", "8.0.30")]), "Vitess"),
            (vars(&[("version", "8.0.34-PlanetScale"), ("innodb_version", "8.0.34")]), "PlanetScale"),
            (vars(&[("version", "5.7.32"), ("version_comment", "SingleStore"), ("memsql_version", "8.5.7")]), "SingleStore"),
            (vars(&[("version", "5.5.58"), ("memsql_version", "7.3.2")]), "SingleStore"),
            (vars(&[("version", "5.7.25"), ("version_comment", "OceanBase_CE 4.2.1.0 (r1) (Built Dec  1 2023)"), ("ob_query_timeout", "10000000")]), "OceanBase"),
            (vars(&[("version", "8.0.33"), ("version_comment", "StarRocks version 3.2.4")]), "StarRocks"),
            (vars(&[("version", "5.7.99"), ("version_comment", "Doris version doris-2.1.0")]), "Apache Doris"),
            (vars(&[("version", "8.0.33"), ("version_comment", "Dolt"), ("innodb_version", "8.0.33")]), "Dolt"),
            (vars(&[("version", "24.3.1.2672"), ("version_comment", "ClickHouse")]), "ClickHouse"),
            (vars(&[("version", "6.2.12 dc0b5d9@230223"), ("version_comment", "Manticore Search")]), "Manticore Search"),
        ] {
            assert_eq!(classify(&v), Flavor::Other(name.to_owned()), "{v:?}");
        }
    }

    #[test]
    fn mariadb_and_the_unrecognised() {
        let v = vars(&[("version", "11.8.10-MariaDB-ubu2404-log"), ("version_comment", "mariadb.org binary distribution")]);
        assert_eq!(classify(&v), Flavor::Mariadb);
        let v = vars(&[("version", "10.11.6-MariaDB"), ("version_comment", "MariaDB Server"), ("innodb_version", "10.11.6")]);
        assert_eq!(classify(&v), Flavor::Mariadb);
        // Nothing MySQL has; nothing at all.
        assert_eq!(classify(&vars(&[("version", "8.0.32"), ("version_comment", "Some Server")])), Flavor::Unknown);
        assert_eq!(classify(&vars(&[("version", "8.0.32"), ("innodb_version", " ")])), Flavor::Unknown);
        assert_eq!(classify(&[]), Flavor::Unknown);
    }

    #[test]
    fn read_only_is_what_the_probe_must_hear() {
        let err = |code: &str| {
            let mut e = DbError::query("x");
            e.code = Some(code.to_owned());
            e
        };
        assert!(refused_as_read_only(&err("1792 (25006)")));
        assert!(refused_as_read_only(&err("1290 (HY000)")));
        assert!(refused_as_read_only(&err("1792")));
        // Where READ ONLY changed nothing: the name was looked at (MySQL 1059, MariaDB 1102),
        // or something else went wrong.
        for c in ["1059 (42000)", "1102 (42000)", "1008 (HY000)", "1044 (42000)", "1105 (HY000)", "17920", "x"] {
            assert!(!refused_as_read_only(&err(c)), "{c}");
        }
        assert!(!refused_as_read_only(&DbError::query("no code")));
        let name = READ_ONLY_PROBE.split('`').nth(1).unwrap();
        assert!(name.len() > 64, "{}", name.len());
        // A plain comment (not `/*!`), the statement after it.
        assert!(READ_ONLY_PROBE.starts_with("/* DBCubby: checking that this session is read-only"));
        let toks = crate::agent::guard::sql::lex(READ_ONLY_PROBE, crate::agent::guard::sql::Dialect::Mysql, crate::agent::guard::sql::Backslash::Escapes).unwrap();
        assert!(toks[0].is_word("DROP") && toks[1].is_word("DATABASE"), "{toks:?}");
    }
}
