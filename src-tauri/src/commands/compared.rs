//! Comparisons are applied later, from what was read: the settings of both connections at the
//! time are kept with the result (in memory only, no passwords), and nothing is applied once
//! either of them leads elsewhere. Name and colour may change; the environment too, but then
//! the new one decides what has to be confirmed.

use crate::error::{DbError, DbResult};
use crate::schema_diff::model::Side;
use crate::state::{AppState, SavedPair};
use crate::store::config::ConnectionConfig;

/// Both sides of a comparison; `None`: a snapshot or a file, no connection.
#[derive(Debug, Clone)]
pub struct Compared {
    pub source: Option<ConnectionConfig>,
    pub target: Option<ConnectionConfig>,
}

impl Compared {
    /// Before the first side is read.
    pub async fn read(state: &AppState, source: &Side, target: &Side) -> DbResult<Self> {
        let one = async |s: &Side| match s.is_live() {
            true => state.store.get(&s.conn_id).await.map(Some),
            false => Ok(None),
        };
        Ok(Self { source: one(source).await?, target: one(target).await? })
    }

    /// Whether both connections still lead where they did.
    pub async fn check(&self, state: &AppState) -> DbResult<()> {
        for c in [&self.source, &self.target].into_iter().flatten() {
            state.still(c).await.map_err(|_| moved(c))?;
        }
        Ok(())
    }

    /// The one reading the write to the target goes by, after [`Self::check`].
    pub async fn target(&self, state: &AppState) -> DbResult<SavedPair> {
        self.check(state).await?;
        let t = self.target.as_ref().ok_or_else(|| DbError::internal("no target connection"))?;
        state.saved_like(t).await.map_err(|e| if crate::backup::before::is_changed(&e) { moved(t) } else { e })
    }

    /// Compared the same two places.
    pub fn same(&self, other: &Self) -> bool {
        let one = |a: &Option<ConnectionConfig>, b: &Option<ConnectionConfig>| match (a, b) {
            (Some(a), Some(b)) => a.same_connection(b),
            (a, b) => a.is_none() && b.is_none(),
        };
        one(&self.source, &other.source) && one(&self.target, &other.target)
    }
}

fn moved(c: &ConnectionConfig) -> DbError {
    DbError::config(tr!(COMMANDS_COMPARED_CONNECTION_CHANGED, name = c.name)).with_code("CONNECTION_CHANGED")
}
