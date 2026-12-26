-- PostgreSQL sample data for the `dbclient` database.
--
-- Loaded automatically by docker-compose on the first start of an empty data volume
-- (mounted into /docker-entrypoint-initdb.d). To load it again by hand:
--   docker compose exec -T postgres psql -U dbclient -d dbclient < examples/postgres/01-sample.sql
--
-- Deterministic data covering bigint (incl. > 2^53), numeric, text (CJK, emoji, empty
-- strings), NULL, bytea, timestamptz, json / jsonb, arrays, uuid, inet and interval.
-- Two schemas (public, analytics) so the tree shows the schema level.

SET client_min_messages = warning;

DROP SCHEMA IF EXISTS analytics CASCADE;
DROP VIEW IF EXISTS public.v_order_summary;
DROP TABLE IF EXISTS public.order_items, public.orders, public.products, public.customers,
  public.type_samples CASCADE;

CREATE SCHEMA analytics;

-- Customers (2,000) ----------------------------------------------------------------
CREATE TABLE public.customers (
  id          bigint PRIMARY KEY,
  name        text NOT NULL,
  email       text,
  city        text,
  is_vip      boolean NOT NULL DEFAULT false,
  balance     numeric(12, 2) NOT NULL DEFAULT 0,
  tags        text[],
  created_at  timestamptz NOT NULL DEFAULT now(),
  note        text
);

INSERT INTO public.customers (id, name, email, city, is_vip, balance, tags, created_at, note)
SELECT
  i,
  (ARRAY['Alice','Bob','Chen','Dana','Eitan','Fatima','Grace','Hiro','Isabel','Jun','李雷',
         '韩梅梅','Mateo','Noor','Olivia','Priya','王芳','Sven'])[1 + i % 18]
    || ' ' ||
  (ARRAY['Smith','Wang','Garcia','Müller','Kim','Nguyen','Rossi','Tanaka','Brown','Silva',
         'Zhang','Cohen'])[1 + (i / 18) % 12],
  CASE WHEN i % 17 = 0 THEN NULL
       WHEN i % 29 = 0 THEN ''
       ELSE 'user' || i || '@example.com' END,
  CASE WHEN i % 23 = 0 THEN NULL
       ELSE (ARRAY['上海','北京','深圳','杭州','成都','Sydney','Melbourne','Berlin','Tokyo',
                   'New York','São Paulo'])[1 + i % 11] END,
  i % 11 = 0,
  round(((i * 7919) % 100000) / 7.0, 2),
  CASE WHEN i % 7 = 0 THEN NULL
       WHEN i % 3 = 0 THEN ARRAY['vip', 'newsletter']
       WHEN i % 3 = 1 THEN ARRAY['newsletter']
       ELSE '{}'::text[] END,
  timestamptz '2021-01-01 09:00:00+08' + ((i * 37) % 1400) * interval '1 day'
    + ((i * 613) % 86400) * interval '1 second',
  CASE WHEN i % 5 = 0 THEN 'Prefers email contact'
       WHEN i % 13 = 0 THEN '大客户，季度回访 🎯'
       ELSE NULL END
FROM generate_series(1, 2000) AS i;

-- Products (300) -------------------------------------------------------------------
CREATE TABLE public.products (
  id           integer PRIMARY KEY,
  sku          text NOT NULL UNIQUE,
  name         text NOT NULL,
  category     text NOT NULL,
  price        numeric(10, 2) NOT NULL,
  stock        integer NOT NULL,
  weight_kg    double precision,
  thumbnail    bytea,
  attributes   jsonb,
  released_on  date
);

INSERT INTO public.products
SELECT
  i,
  'SKU-' || lpad(i::text, 5, '0'),
  (ARRAY['Compact','Deluxe','Eco','Classic','Smart','Mini','Pro'])[1 + (i / 6) % 7] || ' ' ||
  (ARRAY['Lamp','Notebook','Kettle','Speaker','Planter','Puzzle','Chair','Charger','Mug',
         'Backpack'])[1 + i % 10] || ' ' || i,
  (ARRAY['Books','Electronics','Garden','Kitchen','Toys','Office'])[1 + i % 6],
  round(4.99 + ((i * 131) % 50000) / 100.0, 2),
  (i * 53) % 400,
  CASE WHEN i % 9 = 0 THEN NULL ELSE round((0.05 + ((i * 17) % 500) / 100.0)::numeric, 3) END,
  CASE WHEN i % 4 = 0 THEN NULL ELSE decode(repeat(md5(i::text), 1 + i % 7), 'hex') END,
  CASE WHEN i % 10 = 0 THEN NULL
       ELSE jsonb_build_object(
         'color', (ARRAY['red','green','blue','black','白色'])[1 + i % 5],
         'dimensions', jsonb_build_object('w', 10 + i % 40, 'h', 5 + i % 25),
         'tags', to_jsonb((ARRAY['new', 'sale'])[1:1 + i % 2])) END,
  date '2019-06-01' + (i * 11) % 2000
FROM generate_series(1, 300) AS i;

-- Orders (5,000) -------------------------------------------------------------------
CREATE TABLE public.orders (
  id           bigint PRIMARY KEY,
  customer_id  bigint NOT NULL REFERENCES public.customers(id),
  status       text NOT NULL CHECK (status IN ('pending', 'paid', 'shipped', 'cancelled')),
  ordered_at   timestamptz NOT NULL,
  shipped_at   timestamptz,
  total        numeric(12, 2) NOT NULL DEFAULT 0,
  -- Beyond 2^53 on purpose: must survive the trip to JavaScript intact.
  tracking_no  bigint,
  meta         json
);

INSERT INTO public.orders
SELECT
  i,
  1 + (i * 97) % 2000,
  CASE i % 10 WHEN 0 THEN 'cancelled' WHEN 1 THEN 'pending' WHEN 2 THEN 'pending'
              WHEN 3 THEN 'paid' ELSE 'shipped' END,
  timestamptz '2023-01-01 08:00:00+00' + ((i * 7919) % 63072000) * interval '1 second',
  CASE WHEN i % 10 >= 4
       THEN timestamptz '2023-01-01 08:00:00+00'
            + ((i * 7919) % 63072000 + 86400 * (1 + i % 5)) * interval '1 second' END,
  0,
  CASE WHEN i % 10 >= 4 THEN 9007199254740993 + i::bigint * 1000003 END,
  CASE WHEN i % 6 = 0 THEN NULL
       ELSE json_build_object('channel', (ARRAY['web','app','store'])[1 + i % 3],
                              'coupon', CASE WHEN i % 4 = 0 THEN 'SPRING' || i % 100 END) END
FROM generate_series(1, 5000) AS i;

-- Order items (~12,500) ------------------------------------------------------------
CREATE TABLE public.order_items (
  order_id    bigint NOT NULL REFERENCES public.orders(id),
  product_id  integer NOT NULL REFERENCES public.products(id),
  quantity    integer NOT NULL,
  unit_price  numeric(10, 2) NOT NULL,
  PRIMARY KEY (order_id, product_id)
);

INSERT INTO public.order_items
SELECT s.i, p.id, 1 + (s.i + k) % 4, p.price
FROM generate_series(1, 5000) AS s(i)
CROSS JOIN generate_series(0, 3) AS k
JOIN public.products p ON p.id = 1 + ((s.i * 31 + k * 7) % 300)
WHERE k < 1 + s.i % 4
ON CONFLICT DO NOTHING;

UPDATE public.orders o SET total = t.sum
FROM (SELECT order_id, round(sum(quantity * unit_price), 2) AS sum
      FROM public.order_items GROUP BY order_id) t
WHERE t.order_id = o.id;

-- The UPDATE leaves rows out of id order on disk; put them back so the
-- unsorted first page of the table reads naturally.
CLUSTER public.orders USING orders_pkey;

CREATE INDEX idx_orders_customer ON public.orders(customer_id);
CREATE INDEX idx_order_items_product ON public.order_items(product_id);

-- One row per interesting type, plus an all-NULL row ------------------------------
CREATE TABLE public.type_samples (
  id           serial PRIMARY KEY,
  label        text NOT NULL,
  small_v      smallint,
  int_v        integer,
  big_v        bigint,
  numeric_v    numeric(40, 10),
  real_v       real,
  double_v     double precision,
  bool_v       boolean,
  varchar_v    varchar(40),
  char_v       char(6),
  text_v       text,
  bytea_v      bytea,
  date_v       date,
  time_v       time,
  ts_v         timestamp,
  tstz_v       timestamptz,
  interval_v   interval,
  json_v       json,
  jsonb_v      jsonb,
  uuid_v       uuid,
  inet_v       inet,
  int_arr      integer[],
  text_arr     text[]
);

INSERT INTO public.type_samples (label, small_v, int_v, big_v, numeric_v, real_v, double_v,
  bool_v, varchar_v, char_v, text_v, bytea_v, date_v, time_v, ts_v, tstz_v, interval_v,
  json_v, jsonb_v, uuid_v, inet_v, int_arr, text_arr) VALUES
  ('typical', 42, 123456, 9007199254740993, 12345678901234567890.0123456789, 3.14, 2.718281828459045,
   true, 'hello', 'abc', '中文和 emoji 😀👍🏽', '\xdeadbeef', '2024-02-29', '13:45:30.5',
   '2024-02-29 13:45:30.123456', '2024-02-29 13:45:30.123456+08', '1 year 2 mons 3 days 04:05:06',
   '{"a": 1, "nested": {"b": [1, 2, 3]}}', '{"name": "李雷", "ok": true, "n": null}',
   'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '192.168.1.10/24', '{1,2,3}', '{"x","y,z",NULL}'),
  ('extremes', -32768, -2147483648, -9223372036854775808, -0.0000000001, 'NaN', 'Infinity',
   false, '', ' ', '', '\x', '0001-01-01', '00:00', '1970-01-01 00:00', '1970-01-01 00:00+00', '-1 day',
   '[]', '{}', '00000000-0000-0000-0000-000000000000', '::1', '{}', '{}'),
  ('max', 32767, 2147483647, 9223372036854775807, 999999999999999999999999999999.9999999999, 1e30, 1e308,
   NULL, repeat('x', 40), 'zzzzzz', repeat('长文本', 200), decode(repeat('ff', 2048), 'hex'),
   '9999-12-31', '23:59:59.999999', '9999-12-31 23:59:59', '9999-12-31 23:59:59+00', '100 years',
   '"just a string"', '[1, "two", {"three": 3}]', 'ffffffff-ffff-ffff-ffff-ffffffffffff',
   '2001:db8::/32', '{{1,2},{3,4}}', '{"多","字节"}'),
  ('all null', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
   NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);

CREATE VIEW public.v_order_summary AS
SELECT o.id AS order_id, c.name AS customer, c.city, o.status, o.ordered_at,
       count(oi.product_id) AS items, o.total
FROM public.orders o
JOIN public.customers c ON c.id = o.customer_id
LEFT JOIN public.order_items oi ON oi.order_id = o.id
GROUP BY o.id, c.name, c.city;

-- analytics: events with jsonb / arrays / inet, and a materialized view -----------
CREATE TABLE analytics.events (
  id           bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  occurred_at  timestamptz NOT NULL,
  kind         text NOT NULL,
  customer_id  bigint REFERENCES public.customers(id),
  payload      jsonb,
  scores       integer[],
  client_ip    inet,
  session_id   uuid
);

INSERT INTO analytics.events (occurred_at, kind, customer_id, payload, scores, client_ip, session_id)
SELECT
  timestamptz '2024-01-01 00:00:00+00' + ((i * 104729) % 31536000) * interval '1 second',
  (ARRAY['page_view','add_to_cart','checkout','search','login'])[1 + i % 5],
  CASE WHEN i % 8 = 0 THEN NULL ELSE 1 + (i * 13) % 2000 END,
  CASE i % 5
    WHEN 0 THEN jsonb_build_object('path', '/products/' || (1 + i % 300), 'ms', 20 + i % 900)
    WHEN 1 THEN jsonb_build_object('product_id', 1 + i % 300, 'qty', 1 + i % 3)
    WHEN 2 THEN jsonb_build_object('order_id', 1 + i % 5000, 'amount', round((i % 9000) / 3.0, 2))
    WHEN 3 THEN jsonb_build_object('q', (ARRAY['台灯','kettle','耳机','chair 🪑'])[1 + i % 4], 'hits', i % 40)
    ELSE NULL END,
  CASE WHEN i % 4 = 0 THEN NULL ELSE ARRAY[i % 10, (i * 3) % 10, (i * 7) % 10] END,
  ('10.' || (i % 256) || '.' || ((i / 256) % 256) || '.' || (1 + i % 250))::inet,
  md5('session' || (i / 5))::uuid
FROM generate_series(1, 3000) AS i;

CREATE MATERIALIZED VIEW analytics.mv_daily_revenue AS
SELECT date_trunc('day', ordered_at)::date AS day, count(*) AS orders, sum(total) AS revenue
FROM public.orders
WHERE status <> 'cancelled'
GROUP BY 1
ORDER BY 1;

ANALYZE;
