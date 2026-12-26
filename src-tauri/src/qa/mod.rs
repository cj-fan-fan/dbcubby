//! 问答模式 (1.14.0): ask in one sentence, get a one-line answer, a table or chart, how the
//! question was understood, and the query behind it. See docs/qa.md.
//!
//! - `store`: settings, history, saved overviews (new files; 1.13.0 doesn't see them);
//! - `prompt`, `answer`: what is asked and how the answer is read;
//! - running a query: `agent::qaread` (the agent's read-only path, plus plan checks and which
//!   result columns may go to the AI); the commands are in `commands/qa.rs`.

pub mod answer;
pub mod prompt;
pub mod store;
