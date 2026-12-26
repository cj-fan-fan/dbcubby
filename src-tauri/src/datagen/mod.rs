//! Test data generation (1.4.0): rows for MySQL / PostgreSQL / SQLite tables, documents for
//! MongoDB collections, keys for Redis. Independent of Tauri (the integration tests call it
//! directly); `commands/datagen.rs` runs it as an import / export job.
//!
//! - `rng`    — seeded random numbers and keyed permutations (unique values without memory)
//! - `words`  — Chinese and English word lists
//! - `gen`    — the generators (`Gen`) and their compiled form for a column type
//! - `checks` — simple CHECK constraints → value lists and bounds
//! - `plan`   — a table's columns, keys and the default generator per column
//! - `rows`   — making rows: units, unique drivers, foreign keys, NULL ratios
//! - `sql`    — ordering tables, preview, batched inserts and transactions
//! - `mongo`  — document templates, inference from samples, inserts
//! - `redis`  — key patterns, types, TTLs

pub mod checks;
pub mod gen;
pub mod mongo;
pub mod plan;
pub mod redis;
pub mod rng;
pub mod rows;
pub mod sql;
pub mod words;
