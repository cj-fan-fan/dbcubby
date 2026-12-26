//! Texts of `er`.

msgs! {
    ER_FOREIGN_NOT_SHOWN: "{n} 个外部表（FOREIGN TABLE）不在图里", "Not in the diagram: {n, plural, one {# foreign table} other {# foreign tables}} (FOREIGN TABLE)";
    ER_LIST_SEP: "、", ", ";
    ER_ONLY_MYSQL_POSTGRESQL_SQLITE_HAVE: "只有 MySQL、PostgreSQL 和 SQLite 有 ER 图", "Only MySQL, PostgreSQL and SQLite have ER diagrams";
    ER_PARTITIONS_NOT_DRAWN: "{n} 个分区没有单独画出（只画分区表本身）", "{n, plural, one {# partition isn’t} other {# partitions aren’t}} drawn separately (only the partitioned table itself)";
    ER_TABLES_REFERENCED_MISSING_COUNT_FOREIGN: "{missing_count} 个外键引用的表不存在：{missing}", "Tables referenced by {missing_count} foreign keys don’t exist: {missing}";
    ER_VIEWS_MATVIEWS_NOT_SHOWN: "{n} 个视图（含物化视图）不在图里", "Not in the diagram: {n, plural, one {# view} other {# views}} (including materialized views)";
    ER_VIEWS_NOT_SHOWN: "{n} 个视图不在图里", "Not in the diagram: {n, plural, one {# view} other {# views}}";
}
