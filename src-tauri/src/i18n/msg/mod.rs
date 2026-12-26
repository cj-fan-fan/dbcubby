//! Every backend text in both languages, one file per area. Add an entry where its area is:
//! `NAME: "中文 {x}", "English {x}";` — see docs/development.md「怎么加一条界面文字」 and
//! docs/i18n-glossary.md for the words to use.

/// Declares `pub const NAME: Msg` for each entry, and `ALL` (tests, [`by_key`]).
macro_rules! msgs {
    ($($name:ident : $zh:literal , $en:literal ;)*) => {
        $(
            pub const $name: $crate::i18n::Msg =
                $crate::i18n::Msg { key: stringify!($name), zh: $zh, en: $en };
        )*
        pub(in crate::i18n) const ALL: &[&$crate::i18n::Msg] = &[$(&$name),*];
    };
}

mod menu;
pub use menu::*;
mod common;
pub use common::*;
mod agent;
pub use agent::*;
mod agent_mcp;
pub use agent_mcp::*;
mod ai;
pub use ai::*;
mod qa;
pub use qa::*;
mod novice;
pub use novice::*;
mod renamed;
pub use renamed::*;
mod backup;
pub use backup::*;
mod commands;
pub use commands::*;
mod connect;
pub use connect::*;
mod data_diff;
pub use data_diff::*;
mod datagen;
pub use datagen::*;
mod design;
pub use design::*;
mod drivers;
pub use drivers::*;
mod edit;
pub use edit::*;
mod er;
pub use er::*;
mod explain;
pub use explain::*;
mod macos;
pub use macos::*;
mod platform;
pub use platform::*;
pub mod win;
mod notes;
pub use notes::*;
mod result_edit;
pub use result_edit::*;
mod schedule;
pub use schedule::*;
mod schema_diff;
pub use schema_diff::*;
mod server_status;
pub use server_status::*;
mod ssh;
pub use ssh::*;
mod state;
pub use state::*;
mod store;
pub use store::*;
mod tls;
pub use tls::*;
mod transfer;
pub use transfer::*;
mod users;
pub use users::*;
mod health;
pub use health::*;
mod find;
pub use find::*;
mod update;
pub use update::*;

/// Every entry of every area (tests, [`by_key`]).
pub fn all() -> Vec<&'static crate::i18n::Msg> {
    [
        menu::ALL,
        common::ALL,
        agent::ALL,
        agent_mcp::ALL,
        ai::ALL,
        qa::ALL,
        novice::ALL,
        renamed::ALL,
        backup::ALL,
        commands::ALL,
        connect::ALL,
        data_diff::ALL,
        datagen::ALL,
        design::ALL,
        drivers::ALL,
        edit::ALL,
        er::ALL,
        explain::ALL,
        macos::ALL,
        platform::ALL,
        notes::ALL,
        result_edit::ALL,
        schedule::ALL,
        schema_diff::ALL,
        server_status::ALL,
        ssh::ALL,
        state::ALL,
        store::ALL,
        tls::ALL,
        transfer::ALL,
        users::ALL,
        health::ALL,
        find::ALL,
        update::ALL,
    ]
    .concat()
}

/// The entry named `key` (its constant's name).
pub fn by_key(key: &str) -> Option<&'static crate::i18n::Msg> {
    static BY_KEY: std::sync::OnceLock<
        std::collections::HashMap<&'static str, &'static crate::i18n::Msg>,
    > = std::sync::OnceLock::new();
    BY_KEY
        .get_or_init(|| all().into_iter().map(|m| (m.key, m)).collect())
        .get(key)
        .copied()
}

/// Windows' wording of the entry named `key`, where it has one of its own.
pub fn windows_text(key: &str) -> Option<&'static crate::i18n::Msg> {
    static BY_KEY: std::sync::OnceLock<
        std::collections::HashMap<&'static str, &'static crate::i18n::Msg>,
    > = std::sync::OnceLock::new();
    BY_KEY.get_or_init(|| win::ALL.iter().map(|m| (m.key, *m)).collect()).get(key).copied()
}
