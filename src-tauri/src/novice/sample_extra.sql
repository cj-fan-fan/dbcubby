-- 1.15.0「用示例库试一试」: added to the app's own copy built from examples/make-sample.sql,
-- for showing value meanings, amounts stored in cents and Unix timestamps (docs/novice.md §5).

CREATE TABLE payments (
  id            INTEGER PRIMARY KEY,
  order_id      INTEGER NOT NULL REFERENCES orders(id),
  status        INTEGER NOT NULL,      -- 0 pending, 1 paid, 2 refunded, 3 failed
  method        TEXT NOT NULL,         -- card, alipay, wechat, bank
  amount_cents  INTEGER NOT NULL,      -- the order total in cents
  paid_at       INTEGER                -- Unix seconds; NULL until paid
);

INSERT INTO payments (id, order_id, status, method, amount_cents, paid_at)
SELECT
  o.id,
  o.id,
  CASE o.status WHEN 'pending' THEN 0 WHEN 'cancelled' THEN (CASE WHEN o.id % 3 = 0 THEN 3 ELSE 2 END) ELSE 1 END,
  CASE o.id % 4 WHEN 0 THEN 'card' WHEN 1 THEN 'alipay' WHEN 2 THEN 'wechat' ELSE 'bank' END,
  CAST(round(o.total * 100) AS INTEGER),
  CASE WHEN o.status IN ('paid', 'shipped') THEN CAST(strftime('%s', o.ordered_at) AS INTEGER) + 600 + (o.id % 50) * 60 END
FROM orders o;

CREATE INDEX idx_payments_order ON payments(order_id);
