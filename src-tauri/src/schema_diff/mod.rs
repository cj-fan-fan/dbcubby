//! Structure comparison and sync: reads two databases (or schemas) of the same kind,
//! lists what differs, and writes the script that makes the target match the source.
//!
//! - [`read`]: one side in a fixed number of catalog queries.
//! - [`normalize`]: normal forms, so equal structures compare equal.
//! - [`compare`]: the differences, object by object.
//! - [`sync`]: the script, through the designer's planner.
//! - [`sqlfile`]: a `.sql` file as a side, run in a throwaway database.

pub mod compare;
pub mod model;
pub mod normalize;
pub mod read;
pub mod sqlfile;
pub mod sync;
