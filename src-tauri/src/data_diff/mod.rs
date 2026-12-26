//! Data comparison and sync: compares the rows of same-named tables in two databases (or
//! schemas) of the same kind, matched by their primary key (or a NOT NULL unique key), and
//! writes the INSERT / UPDATE / DELETE that make the target's rows match the source's.
//!
//! - [`plan`]: which tables can be compared, the key, the columns, the ordered `SELECT`s.
//! - [`value`]: what equal means (normal forms per type), key order, SQL literals.
//! - [`json`]: JSON in a normal form.
//! - [`merge`]: one pass over both sides sorted by key.
//! - [`store`]: the differing rows in a temporary SQLite file, and what is picked.
//! - [`script`]: the sync statements, ordered by foreign keys.
//! - [`run`]: comparing and syncing on live connections.

pub mod json;
pub mod merge;
pub mod plan;
pub mod run;
pub mod script;
pub mod store;
pub mod value;
