//! ER diagram (MySQL, PostgreSQL, SQLite): every table of a database or schema with its
//! columns, keys and foreign keys, read in a handful of catalog queries ([`read`]); each
//! foreign key as a relation with its cardinality ([`relations`]); relations guessed from
//! column names for databases that declare none ([`infer`]). Layout, drawing and exports are
//! in the frontend (`src/lib/er*.ts`, `src/components/er/`).

pub mod infer;
pub mod links;
pub mod model;
pub mod read;
pub mod relations;
