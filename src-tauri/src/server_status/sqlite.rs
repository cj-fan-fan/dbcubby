//! SQLite: file sizes and pages; integrity check, VACUUM, ANALYZE.

use serde::Serialize;

use super::{
    human_bytes, query, Cols, Metric, Notice, SizeRow, Sizes, Snapshot, SqliteAction, TOP_TABLES,
};
use crate::drivers::RelationalConnection;
use crate::error::DbResult;
use crate::value::QueryResult;

pub const PAGES_SQL: &str = "SELECT (SELECT page_count FROM pragma_page_count()) AS page_count, \
(SELECT page_size FROM pragma_page_size()) AS page_size, \
(SELECT freelist_count FROM pragma_freelist_count()) AS freelist, \
(SELECT journal_mode FROM pragma_journal_mode()) AS journal, \
(SELECT auto_vacuum FROM pragma_auto_vacuum()) AS auto_vacuum, \
(SELECT file FROM pragma_database_list() WHERE name = 'main') AS file";

pub const TABLES_SQL: &str = "SELECT name, SUM(pgsize) AS total FROM dbstat WHERE aggregate = 0 OR aggregate IS NULL GROUP BY name ORDER BY total DESC, name";

/// Files on disk: the database, its WAL and shared-memory files.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Files {
    pub main: Option<u64>,
    pub wal: Option<u64>,
}

fn files(path: Option<&str>) -> Files {
    let Some(p) = path.filter(|p| !p.is_empty()) else {
        return Files::default();
    };
    let size = |p: &str| std::fs::metadata(p).ok().map(|m| m.len());
    Files {
        main: size(p),
        wal: size(&format!("{p}-wal")),
    }
}

pub async fn snapshot(conn: &dyn RelationalConnection) -> DbResult<Snapshot> {
    let r = query(conn, PAGES_SQL).await?;
    let path = r
        .rows
        .first()
        .and_then(|row| Cols::new(&r).some(row, "file"));
    let f = files(path.as_deref());
    Ok(Snapshot {
        metrics: metrics(&r, &f),
        ..Default::default()
    })
}

pub fn metrics(r: &QueryResult, f: &Files) -> Vec<Metric> {
    let c = Cols::new(r);
    let Some(row) = r.rows.first() else {
        return Vec::new();
    };
    let pages = c.i64(row, "page_count").unwrap_or(0);
    let size = c.i64(row, "page_size").unwrap_or(0);
    let free = c.i64(row, "freelist").unwrap_or(0);
    let mut m = Vec::new();
    match f.main {
        Some(n) => {
            let mut x = Metric::new(
                "fileSize",
                trs!(SERVER_STATUS_FILE_SIZE),
                human_bytes(n as f64),
            );
            if let Some(w) = f.wal.filter(|w| *w > 0) {
                x = x.detail(tr!(SERVER_STATUS_PLUS_WAL_SIZE, size = human_bytes(w as f64)));
            }
            m.push(x);
        }
        None => m.push(
            Metric::new(
                "fileSize",
                trs!(SERVER_STATUS_FILE_SIZE),
                human_bytes((pages * size) as f64),
            )
            .detail(trs!(SERVER_STATUS_MEMORY_DATABASE)),
        ),
    }
    m.push(
        Metric::new("pages", trs!(SERVER_STATUS_PAGES), pages.to_string()).detail(tr!(
            SERVER_STATUS_SIZE_PER_PAGE,
            size = human_bytes(size as f64)
        )),
    );
    let pct = if pages > 0 {
        free as f64 / pages as f64 * 100.0
    } else {
        0.0
    };
    m.push(
        Metric::new(
            "freePages",
            trs!(SERVER_STATUS_FREE_PAGES),
            free.to_string(),
        )
        .detail(tr!(
            SERVER_STATUS_FREE_PCT,
            free = human_bytes((free * size) as f64),
            pct = format!("{:.0}", pct)
        ))
        .warn(pct >= 25.0 && free > 100),
    );
    if let Some(j) = c.some(row, "journal") {
        m.push(Metric::new(
            "journal",
            trs!(SERVER_STATUS_JOURNAL_MODE),
            j.to_uppercase(),
        ));
    }
    if let Some(a) = c.i64(row, "auto_vacuum") {
        m.push(Metric::new(
            "autoVacuum",
            trs!(SERVER_STATUS_AUTO_VACUUM),
            match a {
                1 => "FULL",
                2 => "INCREMENTAL",
                _ => trs!(SERVER_STATUS_OFF),
            },
        ));
    }
    m
}

pub async fn sizes(conn: &dyn RelationalConnection) -> DbResult<Sizes> {
    let mut out = Sizes {
        database: Some("main".into()),
        ..Default::default()
    };
    match query(conn, TABLES_SQL).await {
        Ok(r) => {
            let c = Cols::new(&r);
            out.tables = r
                .rows
                .iter()
                .take(TOP_TABLES)
                .map(|row| SizeRow {
                    name: c.text(row, "name").unwrap_or_default(),
                    total_bytes: c.i64(row, "total"),
                    ..Default::default()
                })
                .collect();
        }
        Err(e) => out.notices.push(Notice::new(
            "sizes",
            tr!(
                SERVER_STATUS_CANT_READ_EACH_TABLES_SIZE,
                message = e.message
            ),
            trs!(SERVER_STATUS_NEEDS_SQLITE_COMPILED_DBSTAT_VIRTUAL),
        )),
    }
    Ok(out)
}

/// What a maintenance action did.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MaintenanceResult {
    pub ok: bool,
    /// Integrity check: the problems found (at most 100), else empty.
    pub messages: Vec<String>,
    pub elapsed_ms: f64,
    /// File size before and after (VACUUM).
    pub before: Option<u64>,
    pub after: Option<u64>,
}

pub async fn maintenance(
    conn: &dyn RelationalConnection,
    action: SqliteAction,
) -> DbResult<MaintenanceResult> {
    let path = query(conn, PAGES_SQL).await.ok().and_then(|r| {
        r.rows
            .first()
            .and_then(|row| Cols::new(&r).some(row, "file"))
    });
    let before = files(path.as_deref()).main;
    let started = std::time::Instant::now();
    let messages = match action {
        SqliteAction::IntegrityCheck => {
            let r = query(conn, "PRAGMA integrity_check(100)").await?;
            r.rows
                .iter()
                .filter_map(|row| match row.first() {
                    Some(crate::value::Cell::Text(t)) => Some(t.clone()),
                    _ => None,
                })
                .filter(|t| t != "ok")
                .collect()
        }
        SqliteAction::Vacuum => {
            conn.execute("VACUUM", 1).await?;
            Vec::new()
        }
        SqliteAction::Analyze => {
            conn.execute("ANALYZE", 1).await?;
            Vec::new()
        }
    };
    Ok(MaintenanceResult {
        ok: messages.is_empty(),
        messages,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        before,
        after: files(path.as_deref()).main,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server_status::test_result as result;

    #[test]
    fn pages_and_files() {
        let r = result(
            &[
                "page_count",
                "page_size",
                "freelist",
                "journal",
                "auto_vacuum",
                "file",
            ],
            vec![vec![
                Some("1000"),
                Some("4096"),
                Some("400"),
                Some("wal"),
                Some("0"),
                Some("/tmp/x.db"),
            ]],
        );
        let m = metrics(
            &r,
            &Files {
                main: Some(4_096_000),
                wal: Some(8192),
            },
        );
        let get = |k: &str| m.iter().find(|m| m.key == k).unwrap();
        assert_eq!(get("fileSize").value, "3.9 MB");
        assert_eq!(get("fileSize").detail.as_deref(), Some("另有 WAL 8.0 KB"));
        assert_eq!(get("freePages").value, "400");
        assert!(get("freePages").warn);
        assert_eq!(get("journal").value, "WAL");
        assert_eq!(get("autoVacuum").value, "关");
        let mem = metrics(&r, &Files::default());
        assert_eq!(mem[0].detail.as_deref(), Some("内存数据库"));
    }
}
