// Fine queries and variants of each mistake (1.9.0): every fine query stays quiet and every
// variant is caught.
import { describe, expect, it } from "vitest";
import mysqlSchema from "./__fixtures__/lint_mysql.json";
import pgSchema from "./__fixtures__/lint_pg.json";
import sqliteSchema from "./__fixtures__/lint_sqlite.json";
import type { Dialect } from "./sql";
import { type LintContext, lintStatement } from "./sqlLint";

type F = { sqlMode: string | null; tables: LintContext["tables"]; links: LintContext["links"] };
const ctx = (f: F, d: Dialect, sqlMode?: string | null): LintContext => ({ dialect: d, tables: f.tables, links: f.links, sqlMode: sqlMode === undefined ? f.sqlMode : sqlMode, bigTableRows: 1000 });
const PG = ctx(pgSchema as F, "postgres");
const MY = ctx(mysqlSchema as F, "mysql");
const MYLOOSE = ctx(mysqlSchema as F, "mysql", "STRICT_TRANS_TABLES");
const SL = ctx(sqliteSchema as F, "sqlite");

// Fine queries (should report nothing). bigTableRows=1000 so orders(5000) counts as big.
const OK: [string, LintContext, string][] = [
  ["pg1", PG, "SELECT o.id, c.email FROM orders o JOIN customers c USING (id) WHERE o.status='paid' LIMIT 5"],
  ["pg2", PG, "SELECT c.name, (SELECT count(*) FROM orders o WHERE o.customer_id = c.id) AS n FROM customers c WHERE c.is_vip LIMIT 20"],
  ["pg3", PG, "SELECT * FROM orders WHERE ordered_at >= '2024-03-01 00:00:00+08' AND ordered_at < '2024-04-01 00:00:00+08'"],
  ["pg4", PG, "SELECT oi.order_id, p.name FROM order_items oi JOIN products p ON p.sku = 'A-1' AND p.id = oi.product_id WHERE oi.quantity > 3"],
  ["pg5", PG, "SELECT e.kind, count(*) FROM analytics.events e WHERE e.occurred_at >= now() - interval '1 day' GROUP BY e.kind"],
  ["pg6", PG, "SELECT id FROM customers WHERE id NOT IN (SELECT customer_id FROM analytics.events WHERE customer_id IS NOT NULL)"],
  ["pg7", PG, "SELECT o.id FROM orders o WHERE o.shipped_at IS NULL AND o.status <> 'cancelled' ORDER BY o.id DESC LIMIT 50"],
  ["pg8", PG, "UPDATE orders SET shipped_at = NULL, status = 'paid' WHERE id = 3"],
  ["pg9", PG, "SELECT p.category, avg(p.price) FROM products p GROUP BY p.category"],
  ["pg10", PG, "SELECT c.name, o.total FROM customers c JOIN LATERAL (SELECT total FROM orders WHERE customer_id = c.id ORDER BY ordered_at DESC LIMIT 1) o ON true WHERE c.city = 'x'"],
  ["pg11", PG, "SELECT o.id, sum(oi.quantity) FROM orders o JOIN order_items oi ON oi.order_id = o.id WHERE o.id < 100 GROUP BY o.id"],
  ["pg12", PG, "SELECT \"o\".\"id\" FROM \"orders\" \"o\" JOIN \"customers\" \"c\" ON \"c\".\"id\" = \"o\".\"customer_id\" WHERE \"o\".\"total\" > 10"],
  ["pg13", PG, "SELECT ordered_at::date d, count(*) FROM orders WHERE ordered_at >= '2024-01-01T00:00:00Z' GROUP BY 1"],
  ["pg14", PG, "SELECT * FROM customers WHERE email ILIKE '%@example.com' AND note IS NOT NULL LIMIT 10"],
  ["pg15", PG, "INSERT INTO customers (name, email, is_vip, balance, created_at) SELECT name, email, false, 0, now() FROM customers WHERE id = 1"],
  ["pg16", PG, "SELECT c.id, c.name, sum(o.total) FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.id, c.name ORDER BY 3 DESC LIMIT 10"],
  ["pg17", PG, "SELECT o.*, p.name FROM order_items oi JOIN orders o ON o.id = oi.order_id JOIN products p ON p.id = oi.product_id WHERE oi.order_id = 42"],
  ["pg18", PG, "DELETE FROM order_items oi USING orders o WHERE o.id = oi.order_id AND o.status = 'cancelled'"],
  ["my1", MY, "SELECT o.id, c.name FROM `orders` `o` JOIN `customers` `c` ON `c`.`id` = `o`.`customer_id` WHERE `o`.`status` = 'paid' LIMIT 10"],
  ["my2", MY, "SELECT DATE(ordered_at) d, COUNT(*) FROM orders WHERE ordered_at >= '2024-01-01' AND ordered_at < '2024-02-01' GROUP BY d"],
  ["my3", MY, "SELECT * FROM orders WHERE ordered_at BETWEEN '2024-01-01 00:00:00' AND '2024-01-31 23:59:59.999' LIMIT 100"],
  ["my4", MY, "UPDATE orders o JOIN customers c ON c.id = o.customer_id SET o.status = 'cancelled' WHERE c.is_vip = 0 AND o.status = 'pending'"],
  ["my5", MY, "SELECT category, COUNT(*) FROM products WHERE FIND_IN_SET('new', flags) GROUP BY category"],
  ["my6", MY, "INSERT INTO orders (customer_id, status, ordered_at, total) VALUES (1, 'pending', NOW(3), 9.9) ON DUPLICATE KEY UPDATE tracking_no = NULL"],
  ["my7", MYLOOSE, "SELECT o.customer_id, c.name, SUM(o.total) FROM orders o JOIN customers c ON c.id = o.customer_id GROUP BY o.customer_id"],
  ["my8", MYLOOSE, "SELECT c.id, c.name, c.city, COUNT(*) FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.id"],
  ["sl1", SL, "SELECT o.id, c.name FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.status = 'paid'"],
  ["sl2", SL, "SELECT strftime('%Y-%m', ordered_at) m, count(*) FROM orders GROUP BY m"],
  ["sl3", SL, "SELECT * FROM products WHERE released_on BETWEEN '2023-01-01' AND '2023-12-31'"],
  ["sl4", SL, "SELECT p.name, sum(oi.quantity) q FROM products p JOIN order_items oi ON oi.product_id = p.id GROUP BY p.id ORDER BY q DESC LIMIT 5"],
];

// Variants the rules are meant to catch.
const BAD: [string, LintContext, string, string][] = [
  ["fan-implicit", PG, "join_fanout", "SELECT c.city, sum(c.balance) FROM customers c, orders o WHERE o.customer_id = c.id GROUP BY c.city"],
  ["fan-reversed", PG, "join_fanout", "SELECT c.city, sum(c.balance) FROM orders o JOIN customers c ON c.id = o.customer_id JOIN order_items oi ON o.id = oi.order_id GROUP BY c.city"],
  ["fan-count", PG, "join_fanout", "SELECT count(*) FROM customers c LEFT JOIN orders o ON o.customer_id = c.id WHERE c.is_vip"],
  ["fan-quoted-my", MY, "join_fanout", "SELECT `c`.`city`, SUM(`c`.`balance`) FROM `customers` `c` JOIN `orders` `o` ON `o`.`customer_id` = `c`.`id` GROUP BY `c`.`city`"],
  ["fan-cte", PG, "join_fanout", "WITH vip AS (SELECT * FROM customers WHERE is_vip) SELECT v.city, sum(o.total) FROM orders o JOIN vip v ON v.id = o.customer_id JOIN order_items oi ON oi.order_id = o.id GROUP BY v.city"],
  ["fan-subq-from", PG, "join_fanout", "SELECT t.city, sum(t.balance) FROM (SELECT c.city, c.balance FROM customers c JOIN orders o ON o.customer_id = c.id) t GROUP BY t.city"],
  ["eqnull-case", PG, "eq_null", "SELECT CASE WHEN note = NULL THEN 'none' ELSE note END FROM customers LIMIT 5"],
  ["eqnull-set-case", PG, "eq_null", "UPDATE customers SET note = CASE WHEN email = NULL THEN 'no email' ELSE note END WHERE id = 1"],
  ["eqnull-join", PG, "eq_null", "SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id AND c.note != NULL LIMIT 5"],
  ["eqnull-caseval", PG, "eq_null", "SELECT CASE note WHEN NULL THEN 'none' ELSE 'some' END FROM customers LIMIT 5"],
  ["notin-qual", PG, "not_in_null", "SELECT id FROM customers c WHERE c.id NOT IN (SELECT e.customer_id FROM analytics.events e WHERE e.kind = 'login')"],
  ["notin-distinct", PG, "not_in_null", "SELECT id FROM customers WHERE id NOT IN (SELECT DISTINCT customer_id FROM analytics.events)"],
  ["notin-not", PG, "not_in_null", "SELECT id FROM customers WHERE NOT (id IN (SELECT customer_id FROM analytics.events))"],
  ["notin-all", PG, "not_in_null", "SELECT id FROM customers WHERE id <> ALL (SELECT customer_id FROM analytics.events)"],
  ["notin-cte", PG, "not_in_null", "WITH ev AS (SELECT customer_id FROM analytics.events) SELECT id FROM customers WHERE id NOT IN (SELECT customer_id FROM ev)"],
  ["notin-update", PG, "not_in_null", "DELETE FROM customers WHERE id NOT IN (SELECT customer_id FROM analytics.events)"],
  ["notin-nullable-mysql", MY, "not_in_null", "SELECT id FROM orders WHERE tracking_no NOT IN (SELECT tracking_no FROM orders o2 WHERE o2.status = 'paid')"],
  ["between-cast", PG, "between_date", "SELECT * FROM orders WHERE ordered_at BETWEEN CAST('2024-01-01' AS date) AND CAST('2024-01-31' AS date) LIMIT 9"],
  ["between-my", MY, "between_date", "SELECT * FROM orders WHERE ordered_at BETWEEN '2024-01-01' AND '2024-01-31' LIMIT 9"],
  ["between-my-ts", MY, "between_date", "SELECT * FROM orders o WHERE o.shipped_at BETWEEN '2024-01-01' AND '2024-01-31' LIMIT 9"],
  ["between-sqlite", SL, "between_date", "SELECT * FROM orders WHERE ordered_at BETWEEN '2024-01-01' AND '2024-01-31'"],
  ["between-nodash", MY, "between_date", "SELECT * FROM orders WHERE ordered_at BETWEEN '20240101' AND '20240131' LIMIT 9"],
  ["between-quoted", PG, "between_date", "SELECT * FROM \"orders\" WHERE \"ordered_at\" BETWEEN '2024-01-01' AND '2024-01-31' LIMIT 9"],
  ["tz-ts", PG, "tz_literal", "SELECT * FROM orders WHERE ordered_at >= TIMESTAMP '2024-01-01 00:00' LIMIT 5"],
  ["tz-cast", PG, "tz_literal", "SELECT * FROM orders WHERE ordered_at >= '2024-01-01'::timestamp LIMIT 5"],
  ["tz-in", PG, "tz_literal", "SELECT * FROM orders WHERE date(ordered_at) = '2024-01-01' LIMIT 5"],
  ["big-distinct", PG, "big_table", "SELECT DISTINCT customer_id FROM orders"],
  ["big-order", PG, "big_table", "SELECT * FROM orders ORDER BY ordered_at DESC"],
  ["big-join", PG, "big_table", "SELECT o.id, c.name FROM orders o JOIN customers c ON c.id = o.customer_id"],
  ["big-subq", PG, "big_table", "SELECT * FROM (SELECT * FROM orders) t"],
  ["big-union", PG, "big_table", "SELECT id FROM orders UNION ALL SELECT id FROM order_items"],
  ["grp-my", MYLOOSE, "group_by", "SELECT customer_id, status, COUNT(*) FROM orders GROUP BY customer_id"],
  ["grp-my-q", MYLOOSE, "group_by", "SELECT `customer_id`, `status`, COUNT(*) FROM `orders` GROUP BY `customer_id`"],
  ["nowhere", PG, "no_where", "DELETE FROM orders"],
  ["nowhere-cte", PG, "no_where", "WITH x AS (SELECT 1) DELETE FROM orders"],
  ["nowhere-my", MY, "no_where", "UPDATE orders o JOIN customers c ON c.id = o.customer_id SET o.status = 'cancelled'"],
];

describe("fine queries and variants (1.9.0)", () => {
  it.each(OK)("%s reports nothing", (_id, c, sql) => {
    expect(lintStatement(sql, 0, c).map((f) => `${f.rule}: ${f.message}`)).toEqual([]);
  });
  it.each(BAD)("%s is caught by %s", (_id, c, rule, sql) => {
    expect(lintStatement(sql, 0, c).map((f) => f.rule)).toContain(rule);
  });
});
