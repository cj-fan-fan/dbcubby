//! Relations guessed from column names, for databases that declare no foreign keys. Shown
//! only when the user asks for them, drawn dashed and labelled "推断".
//!
//! Rules, in order:
//!
//! 1. Only columns named `<stem>_id`, `<stem>Id` or `<stem>ID` (any case) are candidates, and
//!    only when no declared foreign key of their table already uses them.
//! 2. The stem names the referenced table: as it is, or in the plural (`customer` →
//!    `customers`, `status` → `statuses`, `category` → `categories`, `person` → `people`),
//!    compared without case. camelCase stems become snake_case (`orderItemId` →
//!    `order_items`). When no table matches, leading words are dropped one at a time
//!    (`billing_customer_id` → `customer`).
//!    Tables named with a common prefix match too: in `wp_posts`, `author_id` finds `wp_authors`
//!    (the prefixes of the column's own table name, up to each `_`).
//! 3. `parent_id` (and `parentId`) with no `parent` / `parents` table refers to its own table.
//! 4. A table in the column's own schema wins; otherwise the name must match exactly one table
//!    in the other schemas (no guess when it is ambiguous).
//! 5. The referenced column is the table's one-column primary key (or, without one, a unique
//!    column named `id`). A column that is its table's whole primary key never points at its
//!    own table.
//! 6. The two types must be of the same family (integers, decimals, text, UUID, …); an
//!    integer `customer_id` is not linked to a text `customers.id`. SQLite columns without a
//!    declared type match anything.
//!
//! The cardinality follows the same rules as declared keys ([`super::relations`]).

use std::collections::{BTreeSet, HashMap, HashSet};

use super::model::{ErTable, Relation, TableKey};
use super::relations::{any_nullable, unique_within};
use crate::design::model::FkAction;

/// `customer_id` / `customerId` / `CustomerID` → `customer` / `customer` / `Customer`;
/// `客户ID` / `用户id` → `客户` / `用户`. Names are in any script: never cut at a byte count.
pub fn stem(column: &str) -> Option<&str> {
    let ends = |tail: &str| {
        let (head, end) = column.split_at_checked(column.len().checked_sub(tail.len())?)?;
        end.eq_ignore_ascii_case(tail).then_some((head, end))
    };
    if let Some((head, _)) = ends("_id") {
        return Some(head).filter(|s| !s.is_empty());
    }
    let (head, end) = ends("id")?;
    let before = head.chars().last()?;
    let key = if before.is_ascii() {
        // camelCase: `customerId`, `customerID` (the letter before must be lower case or a
        // digit); `paid` is a word.
        (end == "Id" || end == "ID") && (before.is_ascii_lowercase() || before.is_ascii_digit())
    } else {
        // After another script `id` in any case stands apart.
        before.is_alphanumeric()
    };
    key.then_some(head)
}

/// `orderItem` → `order_item`; `Order_Item` → `order_item`.
fn snake(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    let mut prev_lower = false;
    for c in s.chars() {
        if c.is_ascii_uppercase() {
            if prev_lower {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else {
            out.push(c.to_ascii_lowercase());
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        }
    }
    out
}

/// The word and its plurals: `customer` → customer, customers; `category` → category,
/// categories; `status` → status, statuses; `box` → box, boxes; `person` → person, people.
pub fn table_names(word: &str) -> Vec<String> {
    let w = word.to_ascii_lowercase();
    let mut out = vec![w.clone(), format!("{w}s")];
    if let Some(base) = w.strip_suffix('y') {
        if !base.ends_with(['a', 'e', 'i', 'o', 'u']) {
            out.push(format!("{base}ies"));
        }
    }
    if w.ends_with('s')
        || w.ends_with('x')
        || w.ends_with('z')
        || w.ends_with("ch")
        || w.ends_with("sh")
    {
        out.push(format!("{w}es"));
    }
    for (one, many) in [
        ("person", "people"),
        ("child", "children"),
        ("man", "men"),
        ("woman", "women"),
        ("mouse", "mice"),
    ] {
        if let Some(prefix) = w.strip_suffix(one) {
            out.push(format!("{prefix}{many}"));
        }
    }
    out.dedup();
    out
}

/// Stems to try for a column: the whole stem, then without its leading words.
fn stems(stem: &str) -> Vec<String> {
    let s = snake(stem);
    let words: Vec<&str> = s.split('_').filter(|w| !w.is_empty()).collect();
    (0..words.len()).map(|i| words[i..].join("_")).collect()
}

/// Type family for the compatibility check; `None` = no declared type (matches anything).
pub fn family(data_type: &str) -> Option<&'static str> {
    let t = data_type.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    let base = t.split(['(', ' ']).next().unwrap_or("");
    Some(match base {
        "int" | "integer" | "bigint" | "smallint" | "tinyint" | "mediumint" | "int2" | "int4"
        | "int8" | "serial" | "bigserial" | "smallserial" => "integer",
        "numeric" | "decimal" | "number" => "decimal",
        "uuid" | "uniqueidentifier" => "uuid",
        "char" | "character" | "varchar" | "text" | "nchar" | "nvarchar" | "citext" | "string"
        | "tinytext" | "mediumtext" | "longtext" | "clob" => "text",
        "binary" | "varbinary" | "blob" | "bytea" => "binary",
        _ if t.contains("int") => "integer",
        _ if t.contains("char") || t.contains("text") => "text",
        _ => return Some(static_name(base)),
    })
}

/// The remaining types that can sensibly be keys; anything else is "other".
fn static_name(s: &str) -> &'static str {
    match s {
        "date" => "date",
        "timestamp" | "timestamptz" | "datetime" => "timestamp",
        "boolean" | "bool" => "boolean",
        "real" | "double" | "float" | "float4" | "float8" => "float",
        "json" | "jsonb" => "json",
        _ => "other",
    }
}

fn compatible(a: &str, b: &str) -> bool {
    match (family(a), family(b)) {
        (Some(x), Some(y)) => x == y,
        _ => true,
    }
}

/// The column a guessed key would reference: the one-column primary key, else a unique `id`.
fn target_column(t: &ErTable) -> Option<&str> {
    if t.primary_key.len() == 1 {
        return Some(t.primary_key[0].as_str());
    }
    if t.primary_key.is_empty() {
        let id = t
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case("id"))?;
        if t.uniques.iter().any(|u| u.len() == 1 && u[0] == id.name) {
            return Some(id.name.as_str());
        }
    }
    None
}

/// `wp_posts` → `wp_`; `er_test_1_orders` → `er_`, `er_test_`, `er_test_1_`.
fn prefixes(name: &str) -> Vec<&str> {
    name.char_indices()
        .filter(|(i, c)| *c == '_' && *i > 0 && *i + 1 < name.len())
        .map(|(i, _)| &name[..=i])
        .collect()
}

/// The tables by name, without case; each list in the order of `tables`.
struct Names<'a> {
    tables: &'a [ErTable],
    by_name: HashMap<String, Vec<usize>>,
}

impl<'a> Names<'a> {
    fn new(tables: &'a [ErTable]) -> Self {
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, t) in tables.iter().enumerate() {
            by_name.entry(t.key.name.to_ascii_lowercase()).or_default().push(i);
        }
        Self { tables, by_name }
    }

    /// Finds the table a stem names: same schema first, else exactly one match elsewhere.
    /// `names` are tried as they are and with each prefix of the column's own table.
    fn find(&self, own: &TableKey, names: &[String]) -> Option<&'a ErTable> {
        let prefixed = prefixes(&own.name).into_iter().flat_map(|p| {
            names
                .iter()
                .filter(move |n| !n.contains('_') || !n.starts_with(p))
                .map(move |n| format!("{p}{n}"))
        });
        let hits: BTreeSet<usize> = names
            .iter()
            .cloned()
            .chain(prefixed)
            .filter_map(|n| self.by_name.get(&n.to_ascii_lowercase()))
            .flatten()
            .copied()
            .collect();
        let (here, others): (Vec<usize>, Vec<usize>) =
            hits.into_iter().partition(|&i| self.tables[i].key.schema == own.schema);
        match (here.as_slice(), others.as_slice()) {
            ([first, ..], _) | ([], [first]) => Some(&self.tables[*first]),
            _ => None,
        }
    }
}

/// Guessed relations for the columns no declared foreign key covers.
pub fn infer(tables: &[ErTable], declared: &[Relation]) -> Vec<Relation> {
    let covered: HashSet<(&TableKey, &str)> = declared
        .iter()
        .flat_map(|r| r.from_columns.iter().map(move |c| (&r.from, c.as_str())))
        .collect();
    let names = Names::new(tables);
    let mut out = Vec::new();
    for t in tables {
        for c in &t.columns {
            if covered.contains(&(&t.key, c.name.as_str())) {
                continue;
            }
            let Some(stem) = stem(&c.name) else { continue };
            let is_whole_pk = t.primary_key.len() == 1 && t.primary_key[0] == c.name;
            let mut target: Option<&ErTable> = None;
            for s in stems(stem) {
                if let Some(found) = names.find(&t.key, &table_names(&s)) {
                    target = Some(found);
                    break;
                }
            }
            if target.is_none() && snake(stem) == "parent" {
                target = Some(t);
            }
            let Some(to) = target else { continue };
            if to.key == t.key && is_whole_pk {
                continue;
            }
            let Some(to_col) = target_column(to) else {
                continue;
            };
            if to.key == t.key && to_col == c.name {
                continue;
            }
            let to_type = to
                .column(to_col)
                .map(|c| c.data_type.as_str())
                .unwrap_or("");
            if !compatible(&c.data_type, to_type) {
                continue;
            }
            let cols = vec![c.name.clone()];
            out.push(Relation {
                id: format!("inferred:{}.{}", t.key.display(), c.name),
                name: String::new(),
                from: t.key.clone(),
                one_to_one: unique_within(t, &cols),
                optional: any_nullable(t, &cols),
                from_columns: cols,
                to: to.key.clone(),
                to_columns: vec![to_col.to_owned()],
                on_update: FkAction::NoAction,
                on_delete: FkAction::NoAction,
                inferred: true,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::er::model::ErColumn;

    fn col(name: &str, t: &str) -> ErColumn {
        ErColumn {
            name: name.into(),
            data_type: t.into(),
            nullable: true,
            ..Default::default()
        }
    }

    fn table(schema: &str, name: &str, cols: Vec<ErColumn>, pk: &[&str]) -> ErTable {
        ErTable {
            key: TableKey::new(Some(schema), name),
            columns: cols,
            primary_key: pk.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// Every `_` of a table name doubled the names to try: gigabytes with some twenty of them.
    #[test]
    fn many_underscores_in_a_table_name_cost_nothing() {
        let long = format!("{}x", "a_".repeat(40));
        let target = format!("{}customers", "a_".repeat(40));
        let t = [
            table("s", &long, vec![col("id", "int"), col("customer_id", "int"), col("nothing_id", "int")], &["id"]),
            table("s", &target, vec![col("id", "int")], &["id"]),
        ];
        assert_eq!(pairs(&infer(&t, &[])), [format!("s.{long}.customer_id -> s.{target}.id")]);
    }

    /// cargo test --release --lib er::infer -- --ignored --nocapture
    #[test]
    #[ignore = "a measurement"]
    fn speed_with_1000_tables() {
        let t: Vec<ErTable> = (0..1000)
            .map(|i| {
                let cols = vec![col("id", "int"), col("customer_id", "int"), col("order_item_id", "int"), col("b_id", "int"), col("nothing_here_id", "int")];
                table("s", &format!("t{i}_b_c_d_e_f_g_h_i_x"), cols, &["id"])
            })
            .collect();
        let at = std::time::Instant::now();
        let n = infer(&t, &[]).len();
        eprintln!("{} tables, {n} relations: {:?}", t.len(), at.elapsed());
    }

    fn pairs(rels: &[Relation]) -> Vec<String> {
        rels.iter()
            .map(|r| {
                format!(
                    "{}.{} -> {}.{}",
                    r.from.display(),
                    r.from_columns.join(","),
                    r.to.display(),
                    r.to_columns.join(",")
                )
            })
            .collect()
    }

    /// 1.15.2: a name whose last three bytes start inside a character ended the whole app.
    #[test]
    fn names_in_any_script() {
        assert_eq!(stem("客户ID"), Some("客户"));
        assert_eq!(stem("客户_id"), Some("客户"));
        assert_eq!(stem("用户id"), Some("用户"));
        assert_eq!(stem("订单Id"), Some("订单"));
        assert_eq!(stem("клиентID"), Some("клиент"));
        assert_eq!(stem("клиент_id"), Some("клиент"));
        assert_eq!(stem("КЛИЕНТID"), Some("КЛИЕНТ"));
        for other in [
            "金额1", "地址2", "金额", "额", "é", "éa", "a客", "价格😀", "😀", "👩‍👩‍👧", "😀1", "цена", "цена1", "имя", "ｉｄ", "客户ＩＤ", "ID客户", "İd", "", "1",
        ] {
            assert_eq!(stem(other), None, "{other}");
        }
        let orders = table("s", "订单", vec![col("编号", "integer"), col("客户ID", "integer"), col("金额1", "numeric")], &["编号"]);
        let people = table("s", "客户", vec![col("编号", "integer"), col("备注😀", "text")], &["编号"]);
        assert_eq!(pairs(&infer(&[orders, people], &[])), ["s.订单.客户ID -> s.客户.编号"]);
    }

    #[test]
    fn stems_and_plurals() {
        assert_eq!(stem("customer_id"), Some("customer"));
        assert_eq!(stem("CUSTOMER_ID"), Some("CUSTOMER"));
        assert_eq!(stem("customerId"), Some("customer"));
        assert_eq!(stem("orderItemID"), Some("orderItem"));
        assert_eq!(stem("id"), None);
        assert_eq!(stem("_id"), None);
        assert_eq!(stem("paid"), None, "a word ending in id is not a key");
        assert_eq!(stem("ID"), None);
        assert_eq!(stem("valid"), None);
        assert_eq!(stem("Id"), None);
        assert!(table_names("category").contains(&"categories".to_owned()));
        assert!(table_names("status").contains(&"statuses".to_owned()));
        assert!(table_names("key").contains(&"keys".to_owned()));
        assert!(!table_names("key").contains(&"keies".to_owned()));
        assert!(table_names("sales_person").contains(&"sales_people".to_owned()));
        assert_eq!(stems("billing_customer"), ["billing_customer", "customer"]);
        assert_eq!(stems("orderItem"), ["order_item", "item"]);
        assert_eq!(
            prefixes("er_test_1_orders"),
            ["er_", "er_test_", "er_test_1_"]
        );
        assert!(prefixes("orders").is_empty());
    }

    #[test]
    fn naming_rules() {
        let tables = vec![
            table(
                "public",
                "customers",
                vec![col("id", "bigint"), col("name", "text")],
                &["id"],
            ),
            table(
                "public",
                "categories",
                vec![col("id", "integer"), col("parent_id", "integer")],
                &["id"],
            ),
            table("public", "statuses", vec![col("id", "smallint")], &["id"]),
            table("public", "order_items", vec![col("id", "integer")], &["id"]),
            table(
                "public",
                "orders",
                vec![
                    col("id", "bigint"),
                    col("customer_id", "bigint"),
                    col("billing_customer_id", "integer"),
                    col("status_id", "integer"),
                    col("category_id", "integer"),
                    col("external_ref_id", "integer"), // no table: no guess
                    col("legacy_customer_id", "text"), // type of another family
                ],
                &["id"],
            ),
            table(
                "public",
                "returns",
                vec![col("id", "integer"), col("orderItemId", "integer")],
                &["id"],
            ),
        ];
        let got = pairs(&infer(&tables, &[]));
        assert_eq!(
            got,
            [
                "public.categories.parent_id -> public.categories.id",
                "public.orders.customer_id -> public.customers.id",
                "public.orders.billing_customer_id -> public.customers.id",
                "public.orders.status_id -> public.statuses.id",
                "public.orders.category_id -> public.categories.id",
                "public.returns.orderItemId -> public.order_items.id",
            ]
        );
    }

    #[test]
    fn declared_keys_win_and_ids_are_stable() {
        let mut tables = vec![
            table("public", "customers", vec![col("id", "integer")], &["id"]),
            table(
                "public",
                "orders",
                vec![col("id", "integer"), col("customer_id", "integer")],
                &["id"],
            ),
        ];
        let declared = super::super::relations::build(
            &mut tables,
            vec![super::super::relations::RawForeignKey {
                name: "fk".into(),
                from: TableKey::new(Some("public"), "orders"),
                from_columns: vec!["customer_id".into()],
                to: TableKey::new(Some("public"), "customers"),
                to_columns: vec!["id".into()],
                on_update: FkAction::NoAction,
                on_delete: FkAction::NoAction,
            }],
        );
        assert!(infer(&tables, &declared).is_empty());
        let guessed = infer(&tables, &[]);
        assert_eq!(guessed[0].id, "inferred:public.orders.customer_id");
        assert!(guessed[0].inferred && guessed[0].optional && !guessed[0].one_to_one);
    }

    #[test]
    fn primary_keys_schemas_and_one_to_one() {
        let tables = vec![
            // The table's own key never points at itself…
            table(
                "app",
                "users",
                vec![col("user_id", "integer"), col("manager_id", "integer")],
                &["user_id"],
            ),
            // …but a key that is another table's key is a one-to-one guess.
            table(
                "app",
                "user_settings",
                vec![col("user_id", "integer")],
                &["user_id"],
            ),
            // Same name in two other schemas: ambiguous, no guess.
            table("a", "managers", vec![col("id", "integer")], &["id"]),
            table("b", "managers", vec![col("id", "integer")], &["id"]),
            // One match in another schema is fine.
            table("crm", "accounts", vec![col("id", "integer")], &["id"]),
            table(
                "app",
                "invoices",
                vec![col("id", "integer"), col("account_id", "integer")],
                &["id"],
            ),
            // No one-column key: nothing to point at.
            table(
                "app",
                "links",
                vec![col("a_id", "integer"), col("b_id", "integer")],
                &["a_id", "b_id"],
            ),
        ];
        let got = infer(&tables, &[]);
        assert_eq!(
            pairs(&got),
            [
                "app.user_settings.user_id -> app.users.user_id",
                "app.invoices.account_id -> crm.accounts.id"
            ]
        );
        assert!(got[0].one_to_one, "the whole primary key: one-to-one");
    }

    #[test]
    fn common_table_prefix() {
        let tables = vec![
            table("public", "wp_users", vec![col("id", "bigint")], &["id"]),
            table(
                "public",
                "wp_posts",
                vec![col("id", "bigint"), col("user_id", "bigint")],
                &["id"],
            ),
        ];
        assert_eq!(
            pairs(&infer(&tables, &[])),
            ["public.wp_posts.user_id -> public.wp_users.id"]
        );
    }

    #[test]
    fn untyped_sqlite_columns_match() {
        let tables = vec![
            ErTable {
                key: TableKey::new(None, "customers"),
                columns: vec![col("id", "INTEGER")],
                primary_key: vec!["id".into()],
                ..Default::default()
            },
            ErTable {
                key: TableKey::new(None, "notes"),
                columns: vec![col("id", ""), col("customer_id", "")],
                primary_key: vec!["id".into()],
                ..Default::default()
            },
        ];
        assert_eq!(
            pairs(&infer(&tables, &[])),
            ["notes.customer_id -> customers.id"]
        );
    }

    #[test]
    fn type_families() {
        assert_eq!(family("bigint"), Some("integer"));
        assert_eq!(family("int unsigned"), Some("integer"));
        assert_eq!(family("INTEGER"), Some("integer"));
        assert_eq!(family("character varying(40)"), Some("text"));
        assert_eq!(family("varchar(36)"), Some("text"));
        assert_eq!(family("uuid"), Some("uuid"));
        assert_eq!(family(""), None);
        assert!(!compatible("integer", "uuid"));
        assert!(compatible("int", "bigint"));
    }
}
