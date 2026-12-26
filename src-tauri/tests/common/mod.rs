//! Helpers shared by the integration tests.

use db_client_lib::drivers::RelationalConnection;
use db_client_lib::error::DbResult;
use db_client_lib::value::QueryResult;

pub(crate) trait ExecOne {
    /// `execute` for a statement with exactly one result.
    async fn exec_one(&self, sql: &str, max_rows: usize) -> DbResult<QueryResult>;
}

impl ExecOne for dyn RelationalConnection {
    async fn exec_one(&self, sql: &str, max_rows: usize) -> DbResult<QueryResult> {
        let mut sets = self.execute(sql, max_rows).await?;
        assert_eq!(sets.len(), 1, "expected one result for {sql}");
        Ok(sets.pop().unwrap())
    }
}
