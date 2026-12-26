// 核对 on 50 ordinary queries over the sample databases (examples/), with their real structure
// (written by `cargo test --test ai_accuracy dump_lint_schemas -- --ignored`). These queries are
// all fine; whatever the rules say about them is a false positive, listed below so a change in
// that count shows up here.
import { describe, expect, it } from "vitest";

import mysqlSchema from "./__fixtures__/lint_mysql.json";
import pgSchema from "./__fixtures__/lint_pg.json";
import sqliteSchema from "./__fixtures__/lint_sqlite.json";
import type { Dialect } from "./sql";
import { type LintContext, lintStatement } from "./sqlLint";

type Fixture = { sqlMode: string | null; tables: LintContext["tables"]; links: LintContext["links"] };

function ctx(f: Fixture, dialect: Dialect): LintContext {
  return { dialect, tables: f.tables, links: f.links, sqlMode: f.sqlMode, bigTableRows: 100_000 };
}

const PG: string[] = [
  "SELECT id, name, email FROM customers WHERE city = '上海' ORDER BY id LIMIT 50",
  "SELECT count(*) FROM customers WHERE is_vip",
  "SELECT city, count(*) FROM customers WHERE city IS NOT NULL GROUP BY city ORDER BY 2 DESC",
  "SELECT o.id, o.total, c.name FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.status = 'paid' LIMIT 100",
  "SELECT p.category, sum(oi.quantity) FROM order_items oi JOIN products p ON p.id = oi.product_id GROUP BY p.category",
  "SELECT * FROM orders WHERE ordered_at >= '2024-01-01T00:00:00Z' AND ordered_at < '2024-02-01T00:00:00Z' LIMIT 200",
  "SELECT c.id, c.name, count(o.id) AS n FROM customers c LEFT JOIN orders o ON o.customer_id = c.id GROUP BY c.id, c.name ORDER BY n DESC LIMIT 10",
  "SELECT * FROM customers c WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer_id = c.id)",
  "SELECT id FROM customers WHERE id NOT IN (SELECT customer_id FROM orders)",
  "SELECT name, balance FROM customers ORDER BY balance DESC LIMIT 3",
  "SELECT status, count(*), sum(total) FROM orders GROUP BY status",
  "SELECT date_trunc('month', ordered_at) m, count(*) FROM orders WHERE ordered_at >= now() - interval '1 year' GROUP BY 1 ORDER BY 1",
  "UPDATE customers SET note = NULL WHERE id = 42",
  "DELETE FROM order_items WHERE order_id = 7 AND product_id = 3",
  "SELECT o.id, oi.product_id, oi.quantity FROM orders o JOIN order_items oi ON oi.order_id = o.id WHERE o.id = 10",
  "SELECT p.name, p.price FROM products p WHERE p.price > (SELECT avg(price) FROM products q WHERE q.category = p.category) LIMIT 20",
  "WITH s AS (SELECT customer_id, sum(total) t FROM orders GROUP BY customer_id) SELECT c.name, s.t FROM s JOIN customers c ON c.id = s.customer_id ORDER BY s.t DESC LIMIT 5",
  "SELECT * FROM products WHERE attributes->>'color' = 'red'",
];

const MYSQL: string[] = [
  "SELECT id, name FROM customers WHERE city = 'Berlin' LIMIT 20",
  "SELECT category, SUM(stock) FROM products GROUP BY category",
  "SELECT COUNT(DISTINCT customer_id) FROM orders WHERE ordered_at >= '2023-01-01' AND ordered_at < '2024-01-01'",
  "SELECT o.id, c.name FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.total > 1000 ORDER BY o.total DESC LIMIT 10",
  "SELECT c.city, COUNT(*) FROM customers c WHERE c.is_vip GROUP BY c.city",
  "SELECT p.category, SUM(oi.quantity * oi.unit_price) AS revenue FROM order_items oi JOIN products p ON p.id = oi.product_id GROUP BY p.category ORDER BY revenue DESC",
  "SELECT n, COUNT(*) FROM (SELECT customer_id, COUNT(*) AS n FROM orders GROUP BY customer_id) t GROUP BY n ORDER BY n",
  "SELECT * FROM orders WHERE shipped_at IS NULL AND status = 'paid' LIMIT 100",
  "UPDATE products SET stock = stock - 1 WHERE id = 5 AND stock > 0",
  "SELECT id, name, price FROM products WHERE FIND_IN_SET('sale', flags) ORDER BY price LIMIT 10",
  "SELECT ROUND(AVG(TIMESTAMPDIFF(HOUR, ordered_at, shipped_at)), 1) FROM orders WHERE shipped_at IS NOT NULL",
  "SELECT c.id, c.name, MAX(o.ordered_at) FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.id, c.name LIMIT 50",
  "INSERT INTO customers (id, name, created_at) VALUES (900001, 'n19 test', NOW())",
  "SELECT * FROM customers WHERE email IS NULL OR email = '' LIMIT 100",
  "SELECT DATE_FORMAT(ordered_at, '%Y-%m') AS m, COUNT(*) FROM orders GROUP BY m ORDER BY m",
  "SELECT p.id, p.name FROM products p LEFT JOIN order_items oi ON oi.product_id = p.id WHERE oi.order_id IS NULL",
];

const SQLITE: string[] = [
  "SELECT count(*) FROM customers",
  "SELECT status, count(*) FROM orders GROUP BY status",
  "SELECT name, price FROM products ORDER BY price DESC LIMIT 1",
  "SELECT sum(total) FROM orders WHERE ordered_at >= '2024-03-01' AND ordered_at < '2024-04-01'",
  "SELECT p.category, sum(oi.quantity) FROM order_items oi JOIN products p ON p.id = oi.product_id GROUP BY p.category",
  "SELECT count(DISTINCT o.customer_id) FROM orders o JOIN order_items oi ON oi.order_id = o.id JOIN products p ON p.id = oi.product_id WHERE p.category = 'Electronics'",
  "SELECT c.city, round(avg(o.total), 2) AS a FROM orders o JOIN customers c ON c.id = o.customer_id WHERE c.city IS NOT NULL GROUP BY c.city ORDER BY a DESC LIMIT 3",
  "SELECT round(avg(n), 2) FROM (SELECT order_id, count(*) AS n FROM order_items GROUP BY order_id)",
  "SELECT * FROM customers WHERE email IS NULL OR email = ''",
  "SELECT key, value FROM app_settings",
  "SELECT o.id, o.total, c.name FROM orders o JOIN customers c ON c.id = o.customer_id ORDER BY o.ordered_at DESC LIMIT 20",
  "SELECT * FROM orders WHERE shipped_at BETWEEN '2024-01-01 00:00:00' AND '2024-01-31 23:59:59'",
  "UPDATE orders SET status = 'cancelled' WHERE id = 3",
  "SELECT c.name, sum(o.total) FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.id ORDER BY 2 DESC LIMIT 10",
  "SELECT * FROM products WHERE released_on BETWEEN '2020-01-01' AND '2020-12-31'",
  "SELECT o.*, oi.quantity FROM orders o JOIN order_items oi ON oi.order_id = o.id WHERE o.customer_id = 17",
];

describe("核对 on 50 ordinary queries", () => {
  const runs: { db: string; sql: string; found: string[] }[] = [];
  const all = [
    ...PG.map((sql) => ({ db: "pg", sql, c: ctx(pgSchema as Fixture, "postgres") })),
    ...MYSQL.map((sql) => ({ db: "mysql", sql, c: ctx(mysqlSchema as Fixture, "mysql") })),
    ...SQLITE.map((sql) => ({ db: "sqlite", sql, c: ctx(sqliteSchema as Fixture, "sqlite") })),
  ];
  for (const { db, sql, c } of all) runs.push({ db, sql, found: lintStatement(sql, 0, c).map((f) => `${f.level}:${f.rule}`) });

  it("has 50 queries", () => expect(all.length).toBe(50));

  it("flags only what is listed", () => {
    const flagged = runs.filter((r) => r.found.length > 0);
    if (process.env.LINT_REPORT) {
      for (const r of flagged) console.log(`[${r.db}] ${r.found.join(", ")}  ${r.sql}`);
      console.log(`flagged ${flagged.length}/${runs.length}`);
    }
    expect(flagged.map((r) => `${r.db} ${r.found.join(",")} ${r.sql.slice(0, 60)}`)).toMatchSnapshot();
  });
});
