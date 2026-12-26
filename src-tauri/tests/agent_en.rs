//! 1.10.0: the whole agent suite (`tests/agent.rs`) again with the UI in English, in a process
//! of its own (the language is process-wide). What agents get through MCP — tool lists,
//! results, errors, hints — must be what they got in 1.9.0: Chinese, word for word. The
//! approval window and other owner-facing text follow the UI language.

#[path = "agent.rs"]
mod suite;
