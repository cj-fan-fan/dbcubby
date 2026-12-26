//! Links between tables outside the diagram: the SQL editor's JOIN completion and the data
//! grid's "跳到关联行" use the declared foreign keys plus the ER diagram's virtual relations.

use serde::Serialize;

use super::model::{ErModel, TableKey};
use crate::store::virtual_relations::VirtualSet;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    /// The referencing table and columns.
    pub from: TableKey,
    pub from_columns: Vec<String>,
    /// The referenced table and columns.
    pub to: TableKey,
    pub to_columns: Vec<String>,
    /// A virtual relation (app data), not a foreign key of the database.
    #[serde(rename = "virtual")]
    pub is_virtual: bool,
    /// Constraint name, or the virtual relation's note.
    pub name: String,
}

/// Declared foreign keys of `model`, then the virtual relations that no foreign key already
/// covers (one can be declared after the virtual relation was added).
pub fn links(model: &ErModel, virtuals: &VirtualSet) -> Vec<Link> {
    let mut out: Vec<Link> = model
        .relations
        .iter()
        .map(|r| Link {
            from: r.from.clone(),
            from_columns: r.from_columns.clone(),
            to: r.to.clone(),
            to_columns: r.to_columns.clone(),
            is_virtual: false,
            name: r.name.clone(),
        })
        .collect();
    for v in &virtuals.relations {
        let covered = out.iter().any(|l| {
            !l.is_virtual
                && l.from == v.from
                && l.to == v.to
                && l.from_columns == v.from_columns
                && l.to_columns == v.to_columns
        });
        if !covered {
            out.push(Link {
                from: v.from.clone(),
                from_columns: v.from_columns.clone(),
                to: v.to.clone(),
                to_columns: v.to_columns.clone(),
                is_virtual: true,
                name: v.note.clone(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::design::model::FkAction;
    use crate::drivers::DbKind;
    use crate::er::model::Relation;
    use crate::store::virtual_relations::VirtualRelation;

    fn key(name: &str) -> TableKey {
        TableKey::new(None, name)
    }

    fn fk(from: &str, fc: &str, to: &str, tc: &str) -> Relation {
        Relation {
            id: format!("fk:{from}:{fc}"),
            name: format!("{from}_{fc}_fkey"),
            from: key(from),
            from_columns: vec![fc.into()],
            to: key(to),
            to_columns: vec![tc.into()],
            on_update: FkAction::NoAction,
            on_delete: FkAction::NoAction,
            one_to_one: false,
            optional: false,
            inferred: false,
        }
    }

    fn vrel(from: &str, fc: &str, to: &str, tc: &str, note: &str) -> VirtualRelation {
        VirtualRelation {
            id: format!("v:{from}"),
            from: key(from),
            from_columns: vec![fc.into()],
            to: key(to),
            to_columns: vec![tc.into()],
            note: note.into(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn foreign_keys_then_uncovered_virtual_relations() {
        let model = ErModel {
            kind: DbKind::Sqlite,
            database: "main".into(),
            schema: None,
            tables: vec![],
            relations: vec![fk("orders", "customer_id", "customers", "id")],
            inferred: vec![fk("orders", "shop_id", "shops", "id")],
            notes: vec![],
            elapsed_ms: 0,
        };
        let set = VirtualSet {
            relations: vec![
                vrel(
                    "orders",
                    "customer_id",
                    "customers",
                    "id",
                    "already a foreign key",
                ),
                vrel("order_items", "product_id", "products", "id", "sku"),
            ],
            dismissed: vec![],
        };
        let got = links(&model, &set);
        assert_eq!(
            got.len(),
            2,
            "inferred relations are not links; covered virtual ones are dropped"
        );
        assert!(!got[0].is_virtual);
        assert_eq!(got[0].name, "orders_customer_id_fkey");
        assert!(got[1].is_virtual);
        assert_eq!(
            (got[1].from.name.as_str(), got[1].name.as_str()),
            ("order_items", "sku")
        );
        let json = serde_json::to_value(&got[1]).unwrap();
        assert_eq!(json["virtual"], true);
        assert_eq!(json["fromColumns"][0], "product_id");
    }
}
