//! Table designer: read a table's structure into a [`model::TableDesign`] ([`read`]),
//! compare it with the edited one and turn the difference into DDL ([`ddl`]), look at the
//! data the change could hurt ([`check`]) and run the statements ([`apply`]). Whole-table
//! operations of the sidebar (rename, copy, empty, drop) are in [`ops`].

pub mod apply;
pub mod check;
pub mod ddl;
pub mod model;
pub mod mysql_create;
pub mod ops;
pub mod read;
pub mod sqlite_parse;
pub mod types;
