//! What an agent may run on a connection it can only read (see `docs/architecture.md`
//! 「1.7.0：AI agent」). These checks always run, also when the database itself already
//! refuses writes (read-only transaction, read-only SQLite handle, the agent's own account).

pub mod mongo;
pub mod redis;
pub mod sql;

pub use sql::Rejection;
