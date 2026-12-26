//! The dependency walk of `before::walk` in its first form: the edges built from the whole of
//! `pg_depend` (both ways) and the row types of `pg_class`, joined with what was reached at
//! every step. Right, but its time grows with the size of the catalog at every step, so a long
//! chain on a big database took seconds. Kept word for word as the standard answer for
//! [`before::walk_sql`](super::before::walk_sql), which looks up each object's edges by index:
//! `tests/pg_walk.rs` runs both on the same database and wants the same rows. Only in debug
//! builds.
//!
//! Not changed along with the code it checks: a new edge goes into both, or the comparison is
//! meant to end.

use crate::drivers::DbKind;
use crate::transfer::sqlgen::string_literal;

/// The query, from the same starts and skipping the same schemas as
/// [`before::walk_sql`](super::before::walk_sql).
pub fn walk_sql(starts: &[String], skip: &[String]) -> String {
    let kind = DbKind::Postgres;
    let skip = if skip.is_empty() { String::new() } else { format!(" AND n.nspname NOT IN ({})", skip.iter().map(|n| string_literal(kind, n)).collect::<Vec<_>>().join(", ")) };
    format!(
        "WITH RECURSIVE s(classid, objid) AS ({}), \
         e(refclassid, refobjid, refsubid, classid, objid, subid) AS ( \
           SELECT refclassid, refobjid, refobjsubid, classid, objid, objsubid FROM pg_depend WHERE deptype IN ('n', 'a', 'e', 'i', 'x') \
           UNION ALL SELECT classid, objid, objsubid, refclassid, refobjid, refobjsubid FROM pg_depend \
             WHERE deptype = 'e' OR deptype = 'i' AND NOT (classid = 'pg_type'::regclass AND refclassid = 'pg_class'::regclass) \
           UNION ALL SELECT 'pg_class'::regclass, oid, 0, 'pg_type'::regclass, reltype, 0 FROM pg_class WHERE reltype <> 0), \
         d(classid, objid, subid, changed) AS (SELECT classid, objid, 0, false FROM s WHERE objid IS NOT NULL UNION \
           SELECT e.classid, e.objid, e.subid, \
             d.changed OR d.classid = 'pg_class'::regclass AND d.subid <> 0 AND e.classid = 'pg_type'::regclass \
           FROM e JOIN d ON e.refclassid = d.classid AND e.refobjid = d.objid \
           WHERE NOT d.changed AND (d.classid <> 'pg_class'::regclass \
               OR e.classid <> 'pg_class'::regclass AND (d.subid = 0 OR e.refsubid = d.subid \
                 OR e.classid = 'pg_type'::regclass AND e.refsubid = 0)) \
             OR d.changed AND (d.classid = 'pg_type'::regclass \
                 AND (e.classid = 'pg_type'::regclass OR e.classid = 'pg_class'::regclass AND e.subid <> 0) \
               OR d.classid = 'pg_class'::regclass AND e.classid = 'pg_type'::regclass AND e.refsubid = 0)), \
         r(rel, rows_lost) AS ( \
           SELECT objid, true FROM d WHERE classid = 'pg_class'::regclass \
           UNION SELECT a.adrelid, false FROM d JOIN pg_attrdef a ON d.classid = 'pg_attrdef'::regclass AND a.oid = d.objid \
           UNION SELECT k.conrelid, false FROM d JOIN pg_constraint k ON d.classid = 'pg_constraint'::regclass AND k.oid = d.objid \
           UNION SELECT i.indrelid, false FROM d JOIN pg_index i ON d.classid = 'pg_class'::regclass AND i.indexrelid = d.objid \
           UNION SELECT t.tgrelid, false FROM d JOIN pg_trigger t ON d.classid = 'pg_trigger'::regclass AND t.oid = d.objid AND NOT t.tgisinternal \
           UNION SELECT p.polrelid, false FROM d JOIN pg_policy p ON d.classid = 'pg_policy'::regclass AND p.oid = d.objid \
           UNION SELECT w.ev_class, false FROM d JOIN pg_rewrite w ON d.classid = 'pg_rewrite'::regclass AND w.oid = d.objid) \
         SELECT n.nspname, c.relname, bool_or(r.rows_lost) FROM r JOIN pg_class c ON c.oid = r.rel \
         JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p') \
         AND n.nspname NOT IN ('pg_catalog', 'information_schema'){skip} GROUP BY 1, 2 ORDER BY 1, 2 LIMIT 1001",
        starts.join(" UNION ALL ")
    )
}
