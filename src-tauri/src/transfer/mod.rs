//! Import, export, database dumps and running `.sql` files.
//!
//! - `value`    — typed values (`XValue`) and column kinds shared by every format
//! - `encoding` — text encoding detection (UTF-8, BOM, GB18030…) and streaming decode
//! - `csv` / `xlsx` / `json` / `sqlgen` — readers and writers per format
//! - `job`      — progress, cancel and questions of a running transfer
//! - `export`   — relational exports (query results, tables) to every format
//! - `infer`    — column type inference and date parsing for imports
//! - `splitter` — streamed statement splitting of `.sql` files (port of src/lib/sql.ts)

pub mod copy;
pub mod csv;
pub mod dump;
pub mod encoding;
pub mod export;
pub mod import;
pub mod infer;
pub mod job;
pub mod json;
pub mod mongo;
pub mod redis;
pub mod source;
pub mod splitter;
pub mod sqlfile;
pub mod sqlgen;
pub mod value;
pub mod xlsx;
