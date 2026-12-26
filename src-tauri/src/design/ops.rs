//! Whole-table operations from the sidebar: rename, copy (structure, or structure and
//! data), empty and drop. Also the table's DDL as the database prints it.

use serde::{Deserialize, Serialize};

use super::ddl::{create_statements, DdlStatement};
use super::model::*;
use crate::drivers::{quote_ident, DbKind, RelationalConnection, TableRef};
use crate::error::{DbError, DbResult};
use crate::transfer::dump::{get, postgres_table_ddl, query};
use crate::transfer::sqlgen::string_literal;

#[derive(Debug, Clone, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TableOp {
    Rename { new_name: String },
    Copy { new_name: String, with_data: bool },
    Truncate,
    Drop,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpPlan {
    pub statements: Vec<String>,
    /// Run in one transaction (PostgreSQL, SQLite).
    pub transaction: bool,
    pub notes: Vec<String>,
}

fn q(d: DbKind, ident: &str) -> String {
    quote_ident(ident, if d == DbKind::Mysql { '`' } else { '"' })
}

pub fn qualified(d: DbKind, t: &TableRef, name: &str) -> String {
    match d {
        DbKind::Postgres => format!(
            "{}.{}",
            q(d, t.schema.as_deref().unwrap_or("public")),
            q(d, name)
        ),
        DbKind::Mysql => format!("{}.{}", q(d, &t.database), q(d, name)),
        _ if t.database.is_empty() || t.database == "main" => q(d, name),
        _ => format!("{}.{}", q(d, &t.database), q(d, name)),
    }
}

/// Index and constraint names for the copy: `orders_pkey` → `orders_copy_pkey`, others get
/// the new table's name in front (they must be unique in the schema).
fn copy_name(old_table: &str, new_table: &str, name: &str) -> String {
    match name.strip_prefix(old_table) {
        Some(rest) if !name.is_empty() => format!("{new_table}{rest}"),
        _ => format!("{new_table}_{name}"),
    }
}

/// The statements of `op` on `t`; `design`: the table as read (copy needs it).
pub fn plan(
    d: DbKind,
    t: &TableRef,
    op: &TableOp,
    design: Option<&TableDesign>,
) -> DbResult<OpPlan> {
    let table = qualified(d, t, &t.name);
    let mut notes = Vec::new();
    let (statements, transaction) = match op {
        TableOp::Rename { new_name } => {
            if new_name.trim().is_empty() {
                return Err(DbError::config(trs!(DESIGN_NEW_TABLE_NAME_CANT_EMPTY)));
            }
            let sql = match d {
                DbKind::Mysql => format!("RENAME TABLE {table} TO {}", qualified(d, t, new_name)),
                _ => format!("ALTER TABLE {table} RENAME TO {}", q(d, new_name)),
            };
            (vec![sql], false)
        }
        TableOp::Truncate => match d {
            DbKind::Sqlite => {
                let mut v = vec![format!("DELETE FROM {table}")];
                if design.is_some_and(|x| x.columns.iter().any(|c| c.auto.is_some())) {
                    let schema = if t.database.is_empty() {
                        "main"
                    } else {
                        &t.database
                    };
                    v.push(format!(
                        "DELETE FROM {}.sqlite_sequence WHERE name = {}",
                        q(d, schema),
                        string_literal(d, &t.name)
                    ));
                    notes.push(trs!(DESIGN_AUTOINCREMENT_COUNTER_ALSO_RESETS_ZERO).into());
                }
                (v, true)
            }
            DbKind::Mysql => {
                notes.push(trs!(DESIGN_TRUNCATE_RESETS_AUTO_INCREMENT_ZERO).into());
                (vec![format!("TRUNCATE TABLE {table}")], false)
            }
            _ => (vec![format!("TRUNCATE TABLE {table}")], false),
        },
        TableOp::Drop => (vec![format!("DROP TABLE {table}")], false),
        TableOp::Copy {
            new_name,
            with_data,
        } => {
            if new_name.trim().is_empty() {
                return Err(DbError::config(trs!(DESIGN_NEW_TABLE_NAME_CANT_EMPTY)));
            }
            let src = design.ok_or_else(|| {
                DbError::internal(trs!(DESIGN_COPYING_TABLE_NEEDS_STRUCTURE_FIRST))
            })?;
            let target = qualified(d, t, new_name);
            let mut v: Vec<String> = Vec::new();
            match d {
                DbKind::Mysql => {
                    v.push(format!("CREATE TABLE {target} LIKE {table}"));
                    if !src.foreign_keys.is_empty() {
                        notes.push(trs!(DESIGN_MYSQL_CREATE_TABLE_LIKE_DOESNT).into());
                    }
                }
                _ => {
                    let mut copy = src.clone();
                    copy.name = new_name.clone();
                    if let Some(pk) = copy.primary_key.as_mut() {
                        pk.name = None;
                    }
                    for u in &mut copy.uniques {
                        if !u.name.is_empty() {
                            u.name = copy_name(&src.name, new_name, &u.name);
                        }
                    }
                    for ix in &mut copy.indexes {
                        ix.name = copy_name(&src.name, new_name, &ix.name);
                    }
                    if d == DbKind::Sqlite {
                        // Constraint names may repeat across tables; keep them.
                    }
                    for c in &mut copy.columns {
                        c.sequence = None;
                    }
                    let ctx = TableRef {
                        name: new_name.clone(),
                        ..t.clone()
                    };
                    v.extend(
                        create_statements(d, &ctx, &copy, None)
                            .into_iter()
                            .map(|s: DdlStatement| s.sql),
                    );
                }
            }
            if *with_data {
                let cols: Vec<String> = src
                    .columns
                    .iter()
                    .filter(|c| c.generated.is_none())
                    .map(|c| q(d, &c.name))
                    .collect();
                let list = cols.join(", ");
                let overriding = if d == DbKind::Postgres
                    && src
                        .columns
                        .iter()
                        .any(|c| c.auto == Some(AutoKind::IdentityAlways))
                {
                    " OVERRIDING SYSTEM VALUE"
                } else {
                    ""
                };
                v.push(format!(
                    "INSERT INTO {target} ({list}){overriding} SELECT {list} FROM {table}"
                ));
                if d == DbKind::Postgres {
                    for c in src.columns.iter().filter(|c| c.auto.is_some()) {
                        v.push(format!(
                            "SELECT setval(pg_get_serial_sequence({}, {}), coalesce(max({}), 0) + 1, false) FROM {target}",
                            string_literal(d, &target),
                            string_literal(d, &c.name),
                            q(d, &c.name)
                        ));
                    }
                }
            }
            if d == DbKind::Mysql && *with_data {
                notes.push(trs!(DESIGN_MYSQL_DDL_COMMITS_IMPLICITLY_IF).into());
            }
            (v, d != DbKind::Mysql)
        }
    };
    Ok(OpPlan {
        statements,
        transaction,
        notes,
    })
}

/// The table's DDL as the database prints it (MySQL `SHOW CREATE TABLE`, PostgreSQL as a
/// dump writes it, SQLite's own text with indexes and triggers).
pub async fn table_ddl(
    conn: &dyn RelationalConnection,
    d: DbKind,
    t: &TableRef,
) -> DbResult<String> {
    match d {
        DbKind::Mysql => {
            let rows = query(
                conn,
                &format!("SHOW CREATE TABLE {}", qualified(d, t, &t.name)),
            )
            .await?;
            Ok(rows
                .first()
                .map(|r| format!("{};\n", get(r, 1)))
                .unwrap_or_default())
        }
        DbKind::Postgres => {
            postgres_table_ddl(conn, t.schema.as_deref().unwrap_or("public"), &t.name).await
        }
        _ => {
            let schema = if t.database.is_empty() {
                "main"
            } else {
                &t.database
            };
            let rows = query(
                conn,
                &format!(
                    "SELECT sql FROM {}.sqlite_master WHERE tbl_name = {} AND sql IS NOT NULL ORDER BY type = 'table' DESC, type = 'index' DESC, name",
                    q(d, schema),
                    string_literal(d, &t.name)
                ),
            )
            .await?;
            Ok(rows.iter().map(|r| format!("{};\n", get(r, 0))).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op_json() {
        let op: TableOp =
            serde_json::from_str(r#"{"kind":"copy","newName":"b","withData":true}"#).unwrap();
        assert!(matches!(op, TableOp::Copy { ref new_name, with_data: true } if new_name == "b"));
        let op: TableOp = serde_json::from_str(r#"{"kind":"rename","newName":"c"}"#).unwrap();
        assert!(matches!(op, TableOp::Rename { ref new_name } if new_name == "c"));
        assert!(matches!(
            serde_json::from_str(r#"{"kind":"truncate"}"#).unwrap(),
            TableOp::Truncate
        ));
    }

    fn t(d: DbKind) -> TableRef {
        match d {
            DbKind::Postgres => TableRef {
                database: "db".into(),
                schema: Some("public".into()),
                name: "orders".into(),
            },
            DbKind::Mysql => TableRef {
                database: "shop".into(),
                schema: None,
                name: "orders".into(),
            },
            _ => TableRef {
                database: "main".into(),
                schema: None,
                name: "orders".into(),
            },
        }
    }

    #[test]
    fn simple_operations() {
        let d = DbKind::Mysql;
        assert_eq!(
            plan(
                d,
                &t(d),
                &TableOp::Rename {
                    new_name: "o2".into()
                },
                None
            )
            .unwrap()
            .statements,
            ["RENAME TABLE `shop`.`orders` TO `shop`.`o2`"]
        );
        assert_eq!(
            plan(d, &t(d), &TableOp::Truncate, None).unwrap().statements,
            ["TRUNCATE TABLE `shop`.`orders`"]
        );
        let d = DbKind::Postgres;
        assert_eq!(
            plan(d, &t(d), &TableOp::Drop, None).unwrap().statements,
            ["DROP TABLE \"public\".\"orders\""]
        );
        assert_eq!(
            plan(
                d,
                &t(d),
                &TableOp::Rename {
                    new_name: "o2".into()
                },
                None
            )
            .unwrap()
            .statements,
            ["ALTER TABLE \"public\".\"orders\" RENAME TO \"o2\""]
        );
        let d = DbKind::Sqlite;
        assert_eq!(
            plan(d, &t(d), &TableOp::Truncate, None).unwrap().statements,
            ["DELETE FROM \"orders\""]
        );
    }

    #[test]
    fn copy_renames_indexes() {
        let d = DbKind::Postgres;
        let mut id = Column {
            id: "c1".into(),
            name: "id".into(),
            data_type: "integer".into(),
            auto: Some(AutoKind::IdentityAlways),
            ..Default::default()
        };
        id.nullable = false;
        let total = Column {
            id: "c2".into(),
            name: "total".into(),
            data_type: "numeric".into(),
            nullable: true,
            ..Default::default()
        };
        let double = Column {
            id: "c3".into(),
            name: "double".into(),
            data_type: "numeric".into(),
            nullable: true,
            generated: Some(Generated {
                expression: "total * 2".into(),
                stored: true,
            }),
            ..Default::default()
        };
        let design = TableDesign {
            name: "orders".into(),
            columns: vec![id, total, double],
            primary_key: Some(PrimaryKey {
                name: Some("orders_pkey".into()),
                columns: vec!["c1".into()],
                inline: false,
            }),
            indexes: vec![Index {
                id: "i1".into(),
                name: "idx_total".into(),
                parts: vec![IndexPart {
                    column: Some("c2".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let p = plan(
            d,
            &t(d),
            &TableOp::Copy {
                new_name: "orders_copy".into(),
                with_data: true,
            },
            Some(&design),
        )
        .unwrap();
        assert!(p.transaction);
        assert!(p.statements[0].contains("CREATE TABLE \"public\".\"orders_copy\""));
        assert!(
            p.statements[0].contains("PRIMARY KEY (\"id\")")
                && !p.statements[0].contains("orders_pkey")
        );
        assert_eq!(
            p.statements[1],
            "CREATE INDEX \"orders_copy_idx_total\" ON \"public\".\"orders_copy\" (\"total\")"
        );
        assert_eq!(p.statements[2], "INSERT INTO \"public\".\"orders_copy\" (\"id\", \"total\") OVERRIDING SYSTEM VALUE SELECT \"id\", \"total\" FROM \"public\".\"orders\"");
        assert!(p.statements[3].starts_with(
            "SELECT setval(pg_get_serial_sequence('\"public\".\"orders_copy\"', 'id')"
        ));
    }
}
