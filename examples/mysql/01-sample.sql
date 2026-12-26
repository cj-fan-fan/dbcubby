-- MySQL sample data: database `dbclient` (shop tables, a view, a procedure returning
-- several result sets) and a small second database `inventory`.
--
-- Loaded automatically by docker-compose on the first start of an empty data volume
-- (mounted into /docker-entrypoint-initdb.d, runs as root). To load it again by hand:
--   docker compose exec -T mysql mysql -uroot -pdbclient < examples/mysql/01-sample.sql
--
-- Deterministic data covering BIGINT (incl. > 2^53 and UNSIGNED max), DECIMAL, DATETIME /
-- TIMESTAMP (fractional seconds), BLOB / BINARY / VARBINARY, JSON, utf8mb4 (CJK, emoji),
-- BIT, YEAR, ENUM, SET, GEOMETRY and NULL vs empty string.

SET NAMES utf8mb4;
SET SESSION cte_max_recursion_depth = 100000;

CREATE DATABASE IF NOT EXISTS dbclient CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci;
USE dbclient;

DROP PROCEDURE IF EXISTS customer_report;
DROP VIEW IF EXISTS v_order_summary;
DROP TABLE IF EXISTS order_items, orders, products, customers, type_samples;

-- Customers (2,000) ----------------------------------------------------------------
CREATE TABLE customers (
  id          BIGINT NOT NULL PRIMARY KEY,
  name        VARCHAR(100) NOT NULL,
  email       VARCHAR(255),
  city        VARCHAR(50),
  is_vip      BOOLEAN NOT NULL DEFAULT FALSE,
  balance     DECIMAL(12, 2) NOT NULL DEFAULT 0,
  created_at  DATETIME NOT NULL,
  note        TEXT
);

INSERT INTO customers (id, name, email, city, is_vip, balance, created_at, note)
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 2000)
SELECT
  i,
  CONCAT(
    ELT(1 + i % 18, 'Alice','Bob','Chen','Dana','Eitan','Fatima','Grace','Hiro','Isabel','Jun',
        '李雷','韩梅梅','Mateo','Noor','Olivia','Priya','王芳','Sven'),
    ' ',
    ELT(1 + (i DIV 18) % 12, 'Smith','Wang','Garcia','Müller','Kim','Nguyen','Rossi','Tanaka',
        'Brown','Silva','Zhang','Cohen')),
  CASE WHEN i % 17 = 0 THEN NULL
       WHEN i % 29 = 0 THEN ''
       ELSE CONCAT('user', i, '@example.com') END,
  CASE WHEN i % 23 = 0 THEN NULL
       ELSE ELT(1 + i % 11, '上海','北京','深圳','杭州','成都','Sydney','Melbourne','Berlin',
                'Tokyo','New York','São Paulo') END,
  i % 11 = 0,
  ROUND(((i * 7919) % 100000) / 7.0, 2),
  TIMESTAMP '2021-01-01 09:00:00' + INTERVAL ((i * 37) % 1400) DAY
    + INTERVAL ((i * 613) % 86400) SECOND,
  CASE WHEN i % 5 = 0 THEN 'Prefers email contact'
       WHEN i % 13 = 0 THEN '大客户，季度回访 🎯'
       ELSE NULL END
FROM seq;

-- Products (300) -------------------------------------------------------------------
CREATE TABLE products (
  id           INT NOT NULL PRIMARY KEY,
  sku          CHAR(9) NOT NULL UNIQUE,
  name         VARCHAR(100) NOT NULL,
  category     ENUM('Books','Electronics','Garden','Kitchen','Toys','Office') NOT NULL,
  flags        SET('new','sale','featured') NOT NULL DEFAULT '',
  price        DECIMAL(10, 2) NOT NULL,
  stock        INT UNSIGNED NOT NULL,
  weight_kg    DOUBLE,
  thumbnail    BLOB,
  attributes   JSON,
  released_on  DATE
);

INSERT INTO products
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 300)
SELECT
  i,
  CONCAT('SKU-', LPAD(i, 5, '0')),
  CONCAT(ELT(1 + (i DIV 6) % 7, 'Compact','Deluxe','Eco','Classic','Smart','Mini','Pro'), ' ',
         ELT(1 + i % 10, 'Lamp','Notebook','Kettle','Speaker','Planter','Puzzle','Chair',
             'Charger','Mug','Backpack'), ' ', i),
  1 + i % 6,
  i % 8,
  ROUND(4.99 + ((i * 131) % 50000) / 100.0, 2),
  (i * 53) % 400,
  CASE WHEN i % 9 = 0 THEN NULL ELSE ROUND(0.05 + ((i * 17) % 500) / 100.0, 3) END,
  CASE WHEN i % 4 = 0 THEN NULL ELSE UNHEX(REPEAT(MD5(i), 1 + i % 7)) END,
  CASE WHEN i % 10 = 0 THEN NULL
       ELSE JSON_OBJECT(
         'color', ELT(1 + i % 5, 'red','green','blue','black','白色'),
         'dimensions', JSON_OBJECT('w', 10 + i % 40, 'h', 5 + i % 25),
         'tags', IF(i % 2 = 0, JSON_ARRAY('new'), JSON_ARRAY('new', 'sale'))) END,
  DATE '2019-06-01' + INTERVAL ((i * 11) % 2000) DAY
FROM seq;

-- Orders (5,000) -------------------------------------------------------------------
CREATE TABLE orders (
  id           BIGINT NOT NULL PRIMARY KEY,
  customer_id  BIGINT NOT NULL,
  status       ENUM('pending','paid','shipped','cancelled') NOT NULL,
  ordered_at   DATETIME(3) NOT NULL,
  shipped_at   TIMESTAMP NULL,
  total        DECIMAL(12, 2) NOT NULL DEFAULT 0,
  -- Beyond 2^53 on purpose: must survive the trip to JavaScript intact.
  tracking_no  BIGINT UNSIGNED,
  meta         JSON,
  KEY idx_orders_customer (customer_id),
  CONSTRAINT fk_orders_customer FOREIGN KEY (customer_id) REFERENCES customers(id)
);

INSERT INTO orders
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 5000)
SELECT
  i,
  1 + (i * 97) % 2000,
  CASE i % 10 WHEN 0 THEN 'cancelled' WHEN 1 THEN 'pending' WHEN 2 THEN 'pending'
              WHEN 3 THEN 'paid' ELSE 'shipped' END,
  TIMESTAMP '2023-01-01 08:00:00' + INTERVAL ((i * 7919) % 63072000) SECOND
    + INTERVAL (i % 1000) * 1000 MICROSECOND,
  CASE WHEN i % 10 >= 4
       THEN TIMESTAMP '2023-01-01 08:00:00'
            + INTERVAL ((i * 7919) % 63072000 + 86400 * (1 + i % 5)) SECOND END,
  0,
  CASE WHEN i % 10 >= 4 THEN 9007199254740993 + i * 1000003 END,
  CASE WHEN i % 6 = 0 THEN NULL
       ELSE JSON_OBJECT('channel', ELT(1 + i % 3, 'web', 'app', 'store'),
                        'coupon', IF(i % 4 = 0, CONCAT('SPRING', i % 100), NULL)) END
FROM seq;

-- Order items (~12,500) ------------------------------------------------------------
CREATE TABLE order_items (
  order_id    BIGINT NOT NULL,
  product_id  INT NOT NULL,
  quantity    INT NOT NULL,
  unit_price  DECIMAL(10, 2) NOT NULL,
  PRIMARY KEY (order_id, product_id),
  KEY idx_order_items_product (product_id),
  CONSTRAINT fk_items_order FOREIGN KEY (order_id) REFERENCES orders(id),
  CONSTRAINT fk_items_product FOREIGN KEY (product_id) REFERENCES products(id)
);

INSERT IGNORE INTO order_items
WITH RECURSIVE
  seq(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM seq WHERE i < 5000),
  k(k) AS (SELECT 0 UNION ALL SELECT k + 1 FROM k WHERE k < 3)
SELECT s.i, p.id, 1 + (s.i + k.k) % 4, p.price
FROM seq s
JOIN k ON k.k < 1 + s.i % 4
JOIN products p ON p.id = 1 + ((s.i * 31 + k.k * 7) % 300);

UPDATE orders o
JOIN (SELECT order_id, ROUND(SUM(quantity * unit_price), 2) AS s
      FROM order_items GROUP BY order_id) t ON t.order_id = o.id
SET o.total = t.s;

-- One row per interesting type, plus an all-NULL row ------------------------------
CREATE TABLE type_samples (
  id           INT AUTO_INCREMENT PRIMARY KEY,
  label        VARCHAR(20) NOT NULL,
  tiny_v       TINYINT,
  small_v      SMALLINT,
  medium_v     MEDIUMINT,
  int_v        INT,
  big_v        BIGINT,
  ubig_v       BIGINT UNSIGNED,
  decimal_v    DECIMAL(40, 10),
  float_v      FLOAT,
  double_v     DOUBLE,
  bool_v       BOOLEAN,
  bit1_v       BIT(1),
  bit8_v       BIT(8),
  year_v       YEAR,
  date_v       DATE,
  time_v       TIME(3),
  datetime_v   DATETIME(6),
  timestamp_v  TIMESTAMP(6) NULL,
  char_v       CHAR(10),
  varchar_v    VARCHAR(100),
  text_v       TEXT,
  binary_v     BINARY(16),
  varbinary_v  VARBINARY(64),
  blob_v       MEDIUMBLOB,
  json_v       JSON,
  enum_v       ENUM('small','medium','large'),
  set_v        SET('read','write','admin'),
  point_v      POINT
);

INSERT INTO type_samples (label, tiny_v, small_v, medium_v, int_v, big_v, ubig_v, decimal_v,
  float_v, double_v, bool_v, bit1_v, bit8_v, year_v, date_v, time_v, datetime_v, timestamp_v,
  char_v, varchar_v, text_v, binary_v, varbinary_v, blob_v, json_v, enum_v, set_v, point_v) VALUES
  ('typical', 42, 1234, 123456, 1234567, 9007199254740993, 18446744073709551615,
   12345678901234567890.0123456789, 3.14, 2.718281828459045, TRUE, b'1', b'00000101', 2024,
   '2024-02-29', '13:45:30.500', '2024-02-29 13:45:30.123456', '2024-02-29 13:45:30.123456',
   'abc', '中文和 emoji 😀👍🏽', '多字节文本：汉字、かな、한글、emoji 🎉',
   UNHEX('00112233445566778899AABBCCDDEEFF'), UNHEX('DEADBEEF'), UNHEX(REPEAT('CAFEBABE', 64)),
   '{"a": 1, "nested": {"b": [1, 2, 3]}, "name": "李雷"}', 'medium', 'read,write',
   ST_GeomFromText('POINT(121.4737 31.2304)')),
  ('extremes', -128, -32768, -8388608, -2147483648, -9223372036854775808, 0,
   -0.0000000001, -1.5e-10, -1e-300, FALSE, b'0', b'11111111', 1901,
   '1000-01-01', '-838:59:59.000', '1000-01-01 00:00:00', '1970-01-01 00:00:01',
   '', '', '', UNHEX(REPEAT('00', 16)), '', '', '[]', 'small', '',
   ST_GeomFromText('POINT(0 0)')),
  ('max', 127, 32767, 8388607, 2147483647, 9223372036854775807, 18446744073709551615,
   999999999999999999999999999999.9999999999, 3.4e38, 1.7976931348623157e308, NULL, b'1',
   b'10000000', 2155, '9999-12-31', '838:59:59.000', '9999-12-31 23:59:59.999999',
   '2038-01-19 03:14:07.999999', 'zzzzzzzzzz', REPEAT('x', 100), REPEAT('长文本', 300),
   UNHEX(REPEAT('FF', 16)), UNHEX(REPEAT('AB', 64)), UNHEX(REPEAT('FF', 70000)),
   '[1, "two", {"three": 3}, null, true]', 'large', 'read,write,admin',
   ST_GeomFromText('POINT(-180 90)')),
  ('all null', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
   NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);

CREATE VIEW v_order_summary AS
SELECT o.id AS order_id, c.name AS customer, c.city, o.status, o.ordered_at,
       COUNT(oi.product_id) AS items, o.total
FROM orders o
JOIN customers c ON c.id = o.customer_id
LEFT JOIN order_items oi ON oi.order_id = o.id
GROUP BY o.id, c.name, c.city, o.status, o.ordered_at, o.total;

-- CALL customer_report(42): three result sets (customer, orders, totals by status).
DELIMITER //
CREATE PROCEDURE customer_report(IN cid BIGINT)
BEGIN
  SELECT id, name, email, city, balance FROM customers WHERE id = cid;
  SELECT id, status, ordered_at, total, tracking_no FROM orders WHERE customer_id = cid ORDER BY ordered_at;
  SELECT status, COUNT(*) AS orders, SUM(total) AS total FROM orders WHERE customer_id = cid GROUP BY status;
END //
DELIMITER ;

-- A second database so the tree shows more than one ---------------------------------
CREATE DATABASE IF NOT EXISTS inventory CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci;
USE inventory;

DROP VIEW IF EXISTS v_low_stock;
DROP TABLE IF EXISTS stock_levels, warehouses;

CREATE TABLE warehouses (
  id       SMALLINT NOT NULL PRIMARY KEY,
  code     CHAR(3) NOT NULL UNIQUE,
  name     VARCHAR(50) NOT NULL,
  opened   YEAR
);

INSERT INTO warehouses VALUES
  (1, 'SHA', '上海仓', 2015), (2, 'PEK', '北京仓', 2017), (3, 'SZX', '深圳仓', 2019),
  (4, 'SYD', 'Sydney DC', 2021), (5, 'BER', 'Berlin DC', NULL);

CREATE TABLE stock_levels (
  warehouse_id  SMALLINT NOT NULL,
  product_id    INT NOT NULL,
  quantity      INT NOT NULL,
  updated_at    TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
  PRIMARY KEY (warehouse_id, product_id)
);

INSERT INTO stock_levels (warehouse_id, product_id, quantity, updated_at)
WITH RECURSIVE seq(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM seq WHERE i < 1499)
SELECT 1 + i % 5, 1 + i DIV 5, (i * 37) % 250,
       TIMESTAMP '2024-06-01 00:00:00' + INTERVAL ((i * 7919) % 2592000) SECOND
FROM seq;

CREATE VIEW v_low_stock AS
SELECT w.name AS warehouse, s.product_id, s.quantity
FROM stock_levels s JOIN warehouses w ON w.id = s.warehouse_id
WHERE s.quantity < 20;

-- The test user from docker-compose (MYSQL_USER) only gets `dbclient` by default.
GRANT ALL PRIVILEGES ON inventory.* TO 'dbclient'@'%';
