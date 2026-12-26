//! Notes about a database (1.8.0): what tables and columns mean for the business, the values
//! of codes, terms and metrics, example queries — for the owner in the app and for agents
//! through MCP. Collected facts (comments, row estimates, value statistics) are kept next to
//! them. See docs/architecture.md, "1.8.0：库的说明".
//!
//! Nothing here depends on Tauri: `commands::notes` wires it to the window, `agent::notetools`
//! to MCP, and the integration tests call it directly.

pub mod comments;
pub mod facts;
pub mod markdown;
pub mod merge;
pub mod model;
pub mod proposals;
pub mod store;

pub use model::{ColumnNote, DbNotes, Example, TableNote, TargetKind, Term, ValueNote};
pub use store::Notes;
