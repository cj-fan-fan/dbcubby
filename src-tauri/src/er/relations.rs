//! Foreign keys as read from the catalogs → relations with their cardinality, and the
//! column badges (PK / FK / unique) that depend on them.
//!
//! - **One-to-one** when the referencing columns are unique by themselves: the primary key or
//!   a unique constraint / index lies within them (`profiles.user_id UNIQUE`). Otherwise
//!   one-to-many.
//! - **Optional** when a referencing column can be NULL: with the default MATCH SIMPLE a row
//!   with a NULL in its key references nothing. **Mandatory** when all of them are NOT NULL.

use std::collections::HashSet;

use super::model::{ErTable, Relation, TableKey};
use crate::design::model::FkAction;

/// A foreign key as the catalogs give it.
#[derive(Debug, Clone, PartialEq)]
pub struct RawForeignKey {
    pub name: String,
    pub from: TableKey,
    pub from_columns: Vec<String>,
    pub to: TableKey,
    pub to_columns: Vec<String>,
    pub on_update: FkAction,
    pub on_delete: FkAction,
}

/// The primary key or a unique key lies within `columns`: every combination of their values
/// appears at most once.
pub fn unique_within(table: &ErTable, columns: &[String]) -> bool {
    let set: HashSet<&str> = columns.iter().map(String::as_str).collect();
    let inside = |key: &[String]| !key.is_empty() && key.iter().all(|c| set.contains(c.as_str()));
    inside(&table.primary_key) || table.uniques.iter().any(|u| inside(u))
}

/// Any of `columns` can hold NULL (unknown columns count as NOT NULL).
pub fn any_nullable(table: &ErTable, columns: &[String]) -> bool {
    columns
        .iter()
        .any(|c| table.column(c).is_some_and(|c| c.nullable))
}

/// Relations of the declared foreign keys, sorted by referencing table and name; sets the
/// PK / FK / unique badges of the columns.
pub fn build(tables: &mut [ErTable], fks: Vec<RawForeignKey>) -> Vec<Relation> {
    let mut out: Vec<Relation> = Vec::with_capacity(fks.len());
    let mut ids: HashSet<String> = HashSet::new();
    for (n, fk) in fks.into_iter().enumerate() {
        let (one_to_one, optional) = match tables.iter().find(|t| t.key == fk.from) {
            Some(t) => (
                unique_within(t, &fk.from_columns),
                any_nullable(t, &fk.from_columns),
            ),
            None => (false, false),
        };
        let base = format!(
            "fk:{}:{}",
            fk.from.display(),
            if fk.name.is_empty() {
                format!("#{}", n + 1)
            } else {
                fk.name.clone()
            }
        );
        let mut id = base.clone();
        let mut k = 2;
        while !ids.insert(id.clone()) {
            id = format!("{base}#{k}");
            k += 1;
        }
        out.push(Relation {
            id,
            name: fk.name,
            from: fk.from,
            from_columns: fk.from_columns,
            to: fk.to,
            to_columns: fk.to_columns,
            on_update: fk.on_update,
            on_delete: fk.on_delete,
            one_to_one,
            optional,
            inferred: false,
        });
    }
    out.sort_by(|a, b| {
        (&a.from, &a.name, &a.from_columns).cmp(&(&b.from, &b.name, &b.from_columns))
    });
    mark_columns(tables, &out);
    out
}

/// PK / FK / unique badges.
pub fn mark_columns(tables: &mut [ErTable], relations: &[Relation]) {
    for t in tables.iter_mut() {
        let pk: HashSet<String> = t.primary_key.iter().cloned().collect();
        let single_unique: HashSet<String> = t
            .uniques
            .iter()
            .filter(|u| u.len() == 1)
            .map(|u| u[0].clone())
            .collect();
        let fk: HashSet<&String> = relations
            .iter()
            .filter(|r| r.from == t.key)
            .flat_map(|r| r.from_columns.iter())
            .collect();
        for c in &mut t.columns {
            c.pk = pk.contains(&c.name);
            c.unique = single_unique.contains(&c.name);
            c.fk = fk.contains(&c.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::er::model::ErColumn;

    fn col(name: &str, nullable: bool) -> ErColumn {
        ErColumn {
            name: name.into(),
            data_type: "integer".into(),
            nullable,
            ..Default::default()
        }
    }

    fn table(name: &str, columns: Vec<ErColumn>, pk: &[&str], uniques: &[&[&str]]) -> ErTable {
        ErTable {
            key: TableKey::new(Some("public"), name),
            columns,
            primary_key: pk.iter().map(|s| s.to_string()).collect(),
            uniques: uniques
                .iter()
                .map(|u| u.iter().map(|s| s.to_string()).collect())
                .collect(),
            ..Default::default()
        }
    }

    fn fk(name: &str, from: &str, cols: &[&str], to: &str, to_cols: &[&str]) -> RawForeignKey {
        RawForeignKey {
            name: name.into(),
            from: TableKey::new(Some("public"), from),
            from_columns: cols.iter().map(|s| s.to_string()).collect(),
            to: TableKey::new(Some("public"), to),
            to_columns: to_cols.iter().map(|s| s.to_string()).collect(),
            on_update: FkAction::NoAction,
            on_delete: FkAction::Cascade,
        }
    }

    fn sample() -> Vec<ErTable> {
        vec![
            table(
                "customers",
                vec![col("id", false), col("email", false)],
                &["id"],
                &[&["email"]],
            ),
            // Mandatory one-to-many.
            table(
                "orders",
                vec![
                    col("id", false),
                    col("customer_id", false),
                    col("coupon_id", true),
                ],
                &["id"],
                &[],
            ),
            // One-to-one through a unique column; optional through a nullable one.
            table(
                "profiles",
                vec![col("id", false), col("customer_id", true)],
                &["id"],
                &[&["customer_id"]],
            ),
            // One-to-one through the primary key.
            table(
                "customer_settings",
                vec![col("customer_id", false), col("theme", true)],
                &["customer_id"],
                &[],
            ),
            // Composite key and a composite foreign key.
            table(
                "shipments",
                vec![col("order_id", false), col("seq", false)],
                &["order_id", "seq"],
                &[],
            ),
            table(
                "shipment_events",
                vec![col("id", false), col("order_id", false), col("seq", true)],
                &["id"],
                &[],
            ),
            // Self reference.
            table(
                "categories",
                vec![col("id", false), col("parent_id", true)],
                &["id"],
                &[],
            ),
            table("coupons", vec![col("id", false)], &["id"], &[]),
        ]
    }

    #[test]
    fn cardinality_and_optionality() {
        let mut tables = sample();
        let rels = build(
            &mut tables,
            vec![
                fk(
                    "fk_orders_customer",
                    "orders",
                    &["customer_id"],
                    "customers",
                    &["id"],
                ),
                fk(
                    "fk_orders_coupon",
                    "orders",
                    &["coupon_id"],
                    "coupons",
                    &["id"],
                ),
                fk(
                    "fk_profile_customer",
                    "profiles",
                    &["customer_id"],
                    "customers",
                    &["id"],
                ),
                fk(
                    "fk_settings_customer",
                    "customer_settings",
                    &["customer_id"],
                    "customers",
                    &["id"],
                ),
                fk(
                    "fk_events_shipment",
                    "shipment_events",
                    &["order_id", "seq"],
                    "shipments",
                    &["order_id", "seq"],
                ),
                fk(
                    "fk_category_parent",
                    "categories",
                    &["parent_id"],
                    "categories",
                    &["id"],
                ),
            ],
        );
        let by = |name: &str| rels.iter().find(|r| r.name == name).unwrap();

        let r = by("fk_orders_customer");
        assert!(!r.one_to_one && !r.optional, "mandatory one-to-many");
        let r = by("fk_orders_coupon");
        assert!(!r.one_to_one && r.optional, "optional one-to-many");
        let r = by("fk_profile_customer");
        assert!(
            r.one_to_one && r.optional,
            "unique column: optional one-to-one"
        );
        let r = by("fk_settings_customer");
        assert!(
            r.one_to_one && !r.optional,
            "the primary key: mandatory one-to-one"
        );

        let r = by("fk_events_shipment");
        assert_eq!(r.from_columns, ["order_id", "seq"]);
        assert_eq!(r.to_columns, ["order_id", "seq"]);
        assert!(!r.one_to_one, "composite key not unique in shipment_events");
        assert!(
            r.optional,
            "one nullable column of a composite key makes it optional"
        );
        assert_eq!(r.on_delete, FkAction::Cascade);

        let r = by("fk_category_parent");
        assert!(r.self_reference() && r.optional && !r.one_to_one);

        // Sorted by referencing table, ids unique and stable.
        let froms: Vec<&str> = rels.iter().map(|r| r.from.name.as_str()).collect();
        assert_eq!(
            froms,
            [
                "categories",
                "customer_settings",
                "orders",
                "orders",
                "profiles",
                "shipment_events"
            ]
        );
        assert_eq!(
            by("fk_orders_customer").id,
            "fk:public.orders:fk_orders_customer"
        );
    }

    #[test]
    fn badges() {
        let mut tables = sample();
        build(
            &mut tables,
            vec![fk(
                "fk_profile_customer",
                "profiles",
                &["customer_id"],
                "customers",
                &["id"],
            )],
        );
        let profiles = tables.iter().find(|t| t.key.name == "profiles").unwrap();
        let c = profiles.column("customer_id").unwrap();
        assert!(c.fk && c.unique && !c.pk);
        let id = profiles.column("id").unwrap();
        assert!(id.pk && !id.fk && !id.unique);
        let customers = tables.iter().find(|t| t.key.name == "customers").unwrap();
        assert!(customers.column("email").unwrap().unique);
    }

    #[test]
    fn composite_unique_inside_the_key_is_one_to_one() {
        // (tenant_id, user_id) references users (tenant_id, id); UNIQUE (tenant_id, user_id).
        let mut tables = vec![
            table(
                "users",
                vec![col("tenant_id", false), col("id", false)],
                &["tenant_id", "id"],
                &[],
            ),
            table(
                "profiles",
                vec![
                    col("id", false),
                    col("tenant_id", false),
                    col("user_id", false),
                ],
                &["id"],
                &[&["tenant_id", "user_id"]],
            ),
        ];
        let rels = build(
            &mut tables,
            vec![fk(
                "fk",
                "profiles",
                &["tenant_id", "user_id"],
                "users",
                &["tenant_id", "id"],
            )],
        );
        assert!(rels[0].one_to_one && !rels[0].optional);
        // A unique on one of the two columns only is not enough the other way round.
        let mut tables = vec![
            table(
                "users",
                vec![col("tenant_id", false), col("id", false)],
                &["tenant_id", "id"],
                &[],
            ),
            table(
                "profiles",
                vec![
                    col("id", false),
                    col("tenant_id", false),
                    col("user_id", false),
                ],
                &["id"],
                &[&["user_id", "id"]],
            ),
        ];
        let rels = build(
            &mut tables,
            vec![fk(
                "fk",
                "profiles",
                &["tenant_id", "user_id"],
                "users",
                &["tenant_id", "id"],
            )],
        );
        assert!(!rels[0].one_to_one);
    }

    #[test]
    fn unnamed_keys_get_distinct_ids() {
        let mut tables = sample();
        let rels = build(
            &mut tables,
            vec![
                fk("", "orders", &["customer_id"], "customers", &["id"]),
                fk("", "orders", &["coupon_id"], "coupons", &["id"]),
            ],
        );
        assert_ne!(rels[0].id, rels[1].id);
        assert!(rels.iter().all(|r| r.id.starts_with("fk:public.orders:#")));
    }
}
