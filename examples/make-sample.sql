-- Builds examples/sample.sqlite:  sqlite3 examples/sample.sqlite < examples/make-sample.sql
-- Deterministic data (except BLOB bytes), covering integers, big integers (> 2^53),
-- decimals, text (incl. CJK and empty strings), NULLs, BLOBs and dates.

PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

DROP VIEW IF EXISTS v_order_summary;
DROP VIEW IF EXISTS v_top_customers;
DROP TABLE IF EXISTS order_items;
DROP TABLE IF EXISTS orders;
DROP TABLE IF EXISTS products;
DROP TABLE IF EXISTS customers;
DROP TABLE IF EXISTS app_settings;

CREATE TABLE customers (
  id          INTEGER PRIMARY KEY,
  name        TEXT NOT NULL,
  email       TEXT,
  city        TEXT,
  is_vip      BOOLEAN NOT NULL DEFAULT 0,
  balance     DECIMAL(12, 2) NOT NULL DEFAULT 0,
  created_at  DATE NOT NULL,
  note        TEXT
);

CREATE TABLE products (
  id           INTEGER PRIMARY KEY,
  sku          TEXT NOT NULL UNIQUE,
  name         TEXT NOT NULL,
  category     TEXT NOT NULL,
  price        DECIMAL(10, 2) NOT NULL,
  stock        INTEGER NOT NULL,
  weight_kg    REAL,
  thumbnail    BLOB,
  released_on  DATE
);

CREATE TABLE orders (
  id           INTEGER PRIMARY KEY,
  customer_id  INTEGER NOT NULL REFERENCES customers(id),
  status       TEXT NOT NULL CHECK (status IN ('pending', 'paid', 'shipped', 'cancelled')),
  ordered_at   DATETIME NOT NULL,
  shipped_at   DATETIME,
  total        DECIMAL(12, 2) NOT NULL DEFAULT 0,
  tracking_no  BIGINT
);

CREATE TABLE order_items (
  order_id    INTEGER NOT NULL REFERENCES orders(id),
  product_id  INTEGER NOT NULL REFERENCES products(id),
  quantity    INTEGER NOT NULL,
  unit_price  DECIMAL(10, 2) NOT NULL,
  PRIMARY KEY (order_id, product_id)
);

CREATE TABLE app_settings (
  key    TEXT PRIMARY KEY,
  value  TEXT
);

-- Customers (2,000) ----------------------------------------------------------------
WITH RECURSIVE
  seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 2000),
  first_names(n, v) AS (VALUES (0,'Alice'),(1,'Bob'),(2,'Chen'),(3,'Dana'),(4,'Eitan'),
    (5,'Fatima'),(6,'Grace'),(7,'Hiro'),(8,'Isabel'),(9,'Jun'),(10,'李雷'),(11,'韩梅梅'),
    (12,'Mateo'),(13,'Noor'),(14,'Olivia'),(15,'Priya'),(16,'王芳'),(17,'Sven')),
  last_names(n, v) AS (VALUES (0,'Smith'),(1,'Wang'),(2,'Garcia'),(3,'Müller'),(4,'Kim'),
    (5,'Nguyen'),(6,'Rossi'),(7,'Tanaka'),(8,'Brown'),(9,'Silva'),(10,'Zhang'),(11,'Cohen')),
  cities(n, v) AS (VALUES (0,'上海'),(1,'北京'),(2,'深圳'),(3,'杭州'),(4,'成都'),(5,'Sydney'),
    (6,'Melbourne'),(7,'Berlin'),(8,'Tokyo'),(9,'New York'),(10,'São Paulo'))
INSERT INTO customers (id, name, email, city, is_vip, balance, created_at, note)
SELECT
  i,
  f.v || ' ' || l.v,
  CASE WHEN i % 17 = 0 THEN NULL
       WHEN i % 29 = 0 THEN ''
       ELSE lower(replace(f.v, ' ', '')) || '.' || i || '@example.com' END,
  CASE WHEN i % 23 = 0 THEN NULL ELSE c.v END,
  (i % 11 = 0),
  round(((i * 7919) % 100000) / 7.0, 2),
  date('2021-01-01', '+' || ((i * 37) % 1400) || ' days'),
  CASE WHEN i % 5 = 0 THEN 'Prefers email contact'
       WHEN i % 13 = 0 THEN '大客户，季度回访'
       ELSE NULL END
FROM seq
JOIN first_names f ON f.n = i % 18
JOIN last_names  l ON l.n = (i / 18) % 12
JOIN cities      c ON c.n = i % 11;

-- Products (300) -------------------------------------------------------------------
WITH RECURSIVE
  seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 300),
  cats(n, v) AS (VALUES (0,'Books'),(1,'Electronics'),(2,'Garden'),(3,'Kitchen'),(4,'Toys'),(5,'Office')),
  adjectives(n, v) AS (VALUES (0,'Compact'),(1,'Deluxe'),(2,'Eco'),(3,'Classic'),(4,'Smart'),(5,'Mini'),(6,'Pro')),
  nouns(n, v) AS (VALUES (0,'Lamp'),(1,'Notebook'),(2,'Kettle'),(3,'Speaker'),(4,'Planter'),(5,'Puzzle'),
    (6,'Chair'),(7,'Charger'),(8,'Mug'),(9,'Backpack'))
INSERT INTO products (id, sku, name, category, price, stock, weight_kg, thumbnail, released_on)
SELECT
  i,
  printf('SKU-%05d', i),
  a.v || ' ' || n.v || ' ' || i,
  c.v,
  round(4.99 + ((i * 131) % 50000) / 100.0, 2),
  (i * 53) % 400,
  CASE WHEN i % 9 = 0 THEN NULL ELSE round(0.05 + ((i * 17) % 500) / 100.0, 3) END,
  CASE WHEN i % 4 = 0 THEN NULL ELSE randomblob(48 + (i % 7) * 64) END,
  date('2019-06-01', '+' || ((i * 11) % 2000) || ' days')
FROM seq
JOIN cats       c ON c.n = i % 6
JOIN adjectives a ON a.n = (i / 6) % 7
JOIN nouns      n ON n.n = i % 10;

-- Orders (5,000) -------------------------------------------------------------------
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 5000)
INSERT INTO orders (id, customer_id, status, ordered_at, shipped_at, total, tracking_no)
SELECT
  i,
  1 + (i * 97) % 2000,
  CASE i % 10 WHEN 0 THEN 'cancelled' WHEN 1 THEN 'pending' WHEN 2 THEN 'pending'
              WHEN 3 THEN 'paid' ELSE 'shipped' END,
  datetime('2023-01-01 08:00:00', '+' || ((i * 7919) % 63072000) || ' seconds'),
  CASE WHEN i % 10 >= 4
       THEN datetime('2023-01-01 08:00:00', '+' || ((i * 7919) % 63072000 + 86400 * (1 + i % 5)) || ' seconds')
       ELSE NULL END,
  0,
  -- Beyond 2^53 on purpose: must survive the trip to JavaScript intact.
  CASE WHEN i % 10 >= 4 THEN 9007199254740993 + i * 1000003 ELSE NULL END
FROM seq;

-- Order items (~12,500) -----------------------------------------------------------
WITH RECURSIVE
  seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 5000),
  lines(k) AS (VALUES (0),(1),(2),(3))
INSERT INTO order_items (order_id, product_id, quantity, unit_price)
SELECT s.i, p.id, 1 + (s.i + k) % 4, p.price
FROM seq s
JOIN lines ON k < 1 + (s.i % 4)
JOIN products p ON p.id = 1 + ((s.i * 31 + k * 7) % 300);

UPDATE orders SET total = (
  SELECT round(sum(quantity * unit_price), 2) FROM order_items WHERE order_id = orders.id
);

-- Settings: tiny key/value table with NULL vs empty string side by side.
INSERT INTO app_settings (key, value) VALUES
  ('theme', 'system'),
  ('default_page_size', '500'),
  ('empty_string', ''),
  ('null_value', NULL),
  ('big_number', '123456789012345678901234567890');

CREATE INDEX idx_orders_customer ON orders(customer_id);
CREATE INDEX idx_order_items_product ON order_items(product_id);

CREATE VIEW v_order_summary AS
SELECT o.id AS order_id, c.name AS customer, c.city, o.status, o.ordered_at,
       count(oi.product_id) AS items, o.total
FROM orders o
JOIN customers c ON c.id = o.customer_id
LEFT JOIN order_items oi ON oi.order_id = o.id
GROUP BY o.id;

CREATE VIEW v_top_customers AS
SELECT c.id, c.name, c.city, count(o.id) AS orders, round(sum(o.total), 2) AS revenue
FROM customers c JOIN orders o ON o.customer_id = c.id
WHERE o.status <> 'cancelled'
GROUP BY c.id ORDER BY revenue DESC LIMIT 100;

PRAGMA journal_mode = DELETE;
VACUUM;
