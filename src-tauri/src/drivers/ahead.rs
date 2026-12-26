//! Catalog queries sent ahead (1.15.1). Over a slow link every query costs a whole round trip,
//! and planning a backup asks dozens. The code keeps asking them one by one; [`Ahead`] sits in
//! front of the connection, is told which ones come next, has them run in one round trip and
//! hands each its own answer.
//!
//! This is not a cache: an `Ahead` lives for one reading of the catalog (one plan, or one look
//! inside the change's own transaction). The next reading makes a new one and asks again. And
//! it forgets everything as soon as anything else runs on the connection: a `SET time_zone`
//! changes what `SHOW CREATE TABLE` says, and waiting for a row lock gives others time to change
//! the next table.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;

use super::*;

/// The most statements, and bytes of SQL, sent in one round trip.
const MAX_STATEMENTS: usize = 100;
const MAX_BYTES: usize = 256 * 1024;

/// How many of `sqls` (at least one) go into the next round trip.
pub(super) fn fits(sqls: &[String]) -> usize {
    let mut bytes = 0;
    sqls.iter()
        .take(MAX_STATEMENTS)
        .take_while(|s| {
            bytes += s.len() + 8;
            bytes <= MAX_BYTES
        })
        .count()
        .max(1)
}

/// The server gave up waiting (a lock, a time limit, a deadlock), or the user stopped it. Asking
/// the same again would wait as long again, and so may whatever comes after it: the batch ends with
/// this error, and the code asks for what it still needs.
pub(super) fn gave_up(e: &DbError) -> bool {
    let code = e.code.as_deref().and_then(|c| c.split(' ').next()).unwrap_or_default();
    matches!(code, "55P03" | "40P01" | "57014" | "1205" | "1213" | "1317" | "3024")
}

/// Each item must be one statement: with two, the one after it would get the second's answer, and
/// an empty one has none. Only the last may hold text of the user's (the `EXPLAIN` of their WHERE), which nobody has counted.
pub(super) fn assert_one_each(kind: DbKind, sqls: &[String]) {
    let known = sqls.split_last().map(|(_, k)| k).unwrap_or_default();
    debug_assert!(known.iter().all(|s| crate::transaction::statement_count(kind, s) == 1), "not one statement in each item: {known:?}");
}

fn no_answer() -> DbResult<TextRows> {
    Err(DbError::internal("no answer to a catalog query"))
}

pub struct Ahead<'c> {
    conn: &'c dyn RelationalConnection,
    known: Mutex<HashMap<String, DbResult<TextRows>>>,
}

impl<'c> Ahead<'c> {
    pub fn new(conn: &'c dyn RelationalConnection) -> Self {
        Ahead { conn, known: Mutex::new(HashMap::new()) }
    }
    fn known(&self) -> MutexGuard<'_, HashMap<String, DbResult<TextRows>>> {
        self.known.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// The connection itself, for anything that isn't a catalog query.
    fn other(&self) -> &'c dyn RelationalConnection {
        self.known().clear();
        self.conn
    }
}

#[async_trait]
impl DatabaseConnection for Ahead<'_> {
    async fn server_version(&self) -> DbResult<String> {
        self.conn.server_version().await
    }
    async fn ping(&self) -> DbResult<()> {
        self.conn.ping().await
    }
    async fn list_databases(&self) -> DbResult<Vec<String>> {
        self.conn.list_databases().await
    }
    async fn close(&self) -> DbResult<()> {
        self.conn.close().await
    }
    fn server_id(&self) -> Option<u64> {
        self.conn.server_id()
    }
}

#[async_trait]
impl RelationalConnection for Ahead<'_> {
    async fn text_rows(&self, sql: &str) -> DbResult<TextRows> {
        if let Some(r) = self.known().get(sql) {
            return r.clone();
        }
        if !self.conn.one_trip() || sql.contains('\0') {
            return self.conn.text_rows(sql).await;
        }
        let mut got = self.conn.text_rows_many(&[sql.to_owned()]).await;
        got.pop().unwrap_or_else(no_answer)
    }
    async fn text_rows_many(&self, sqls: &[String]) -> Vec<DbResult<TextRows>> {
        self.ahead(sqls.to_vec()).await;
        let mut out = Vec::with_capacity(sqls.len());
        for s in sqls {
            out.push(self.text_rows(s).await);
        }
        out
    }
    fn one_trip(&self) -> bool {
        self.conn.one_trip()
    }
    async fn ahead(&self, sqls: Vec<String>) {
        if !self.conn.one_trip() {
            return;
        }
        let mut want: Vec<String> = Vec::new();
        {
            let known = self.known();
            for s in sqls {
                // A NUL can't be sent to PostgreSQL: refused on its own, not the whole batch with it.
                if !known.contains_key(&s) && !want.contains(&s) && !s.contains('\0') {
                    want.push(s);
                }
            }
        }
        if want.is_empty() {
            return;
        }
        let got = self.conn.text_rows_many(&want).await;
        self.known().extend(want.into_iter().zip(got));
    }

    async fn list_schemas(&self, database: &str) -> DbResult<Vec<String>> {
        self.conn.list_schemas(database).await
    }
    async fn list_tables(&self, database: &str, schema: Option<&str>) -> DbResult<Vec<TableInfo>> {
        self.conn.list_tables(database, schema).await
    }
    async fn list_columns(&self, table: &TableRef) -> DbResult<Vec<ColumnInfo>> {
        self.conn.list_columns(table).await
    }
    async fn completion_schema(&self, database: &str) -> DbResult<Vec<CompletionTable>> {
        self.conn.completion_schema(database).await
    }
    async fn fetch_page(&self, req: &PageRequest) -> DbResult<QueryResult> {
        self.other().fetch_page(req).await
    }
    async fn count_rows(&self, table: &TableRef, filter: Option<&str>) -> DbResult<u64> {
        self.other().count_rows(table, filter).await
    }
    async fn table_meta(&self, table: &TableRef) -> DbResult<crate::edit::TableMeta> {
        self.conn.table_meta(table).await
    }
    async fn query_shape(&self, sql: &str) -> DbResult<crate::result_edit::QueryShape> {
        self.conn.query_shape(sql).await
    }
    async fn exec_params(&self, sql: &str, params: Vec<crate::edit::Param>) -> DbResult<ParamResult> {
        self.other().exec_params(sql, params).await
    }
    async fn bulk_insert(&self, table: &str, columns: &[String], rows: Vec<Vec<crate::edit::Param>>) -> DbResult<u64> {
        self.other().bulk_insert(table, columns, rows).await
    }
    async fn execute(&self, sql: &str, max_rows: usize) -> DbResult<Vec<QueryResult>> {
        self.other().execute(sql, max_rows).await
    }
    async fn execute_params(&self, sql: &str, params: Vec<crate::edit::Param>, max_rows: usize) -> DbResult<Vec<QueryResult>> {
        self.other().execute_params(sql, params, max_rows).await
    }
    async fn fetch_more(&self, max_rows: usize) -> DbResult<QueryResult> {
        self.other().fetch_more(max_rows).await
    }
    async fn stream_rows(&self, sql: &str, tx: RowSender) -> DbResult<u64> {
        self.other().stream_rows(sql, tx).await
    }
    async fn cancel(&self) -> DbResult<bool> {
        self.conn.cancel().await
    }
    fn gone(&self) -> Option<DbError> {
        self.conn.gone()
    }
    fn tx_status(&self) -> TxStatus {
        self.conn.tx_status()
    }
    fn warnings(&self) -> u16 {
        self.conn.warnings()
    }
    async fn alive(&self) -> bool {
        self.conn.alive().await
    }
    fn transaction_pooled(&self) -> bool {
        self.conn.transaction_pooled()
    }
    fn standard_strings(&self) -> bool {
        self.conn.standard_strings()
    }
    fn tls_negotiated(&self) -> Option<bool> {
        self.conn.tls_negotiated()
    }
}
