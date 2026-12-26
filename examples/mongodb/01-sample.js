// MongoDB sample data: database `shop` (customers, products, orders, type_samples and the
// view order_summary) and a small second database `analytics` (events).
//
// Loaded automatically by docker-compose on the first start of an empty data volume
// (mounted into /docker-entrypoint-initdb.d, run by mongosh as the root user). To load it
// again by hand (drops and recreates both databases):
//   docker compose exec -T mongodb mongosh -u dbclient -p dbclient --authenticationDatabase admin < examples/mongodb/01-sample.js
//
// Deterministic data covering ObjectId, Date, Decimal128, Int32 / Int64 (incl. > 2^53),
// Double, Binary (generic and UUID), Timestamp, Regex, MinKey / MaxKey, null vs missing
// fields, nested documents, arrays of documents, CJK text and emoji.

// mulberry32: small, fast, and the same sequence everywhere.
let seed = 20240501;
function rand() {
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
}
const pick = (list) => list[Math.floor(rand() * list.length)];
const int = (lo, hi) => lo + Math.floor(rand() * (hi - lo + 1));
const pad = (n, w) => String(n).padStart(w, "0");
const money = (lo, hi) => NumberDecimal((lo + rand() * (hi - lo)).toFixed(2));
const day = (base, maxDays) => new Date(base.getTime() + Math.floor(rand() * maxDays * 86400000));
// ObjectIds with a fixed timestamp part, so the data is the same on every machine.
const oid = (prefix, n) => ObjectId(prefix + pad(n.toString(16), 24 - prefix.length));
const hex = (n) => Array.from({ length: n }, () => Math.floor(rand() * 16).toString(16)).join("");
const uuid = () => UUID(`${hex(8)}-${hex(4)}-4${hex(3)}-a${hex(3)}-${hex(12)}`);

const shop = db.getSiblingDB("shop");
shop.dropDatabase();

// Customers (2,000) ---------------------------------------------------------------------
const cities = [
  { city: "上海", country: "CN", geo: [121.47, 31.23] },
  { city: "北京", country: "CN", geo: [116.41, 39.9] },
  { city: "Sydney", country: "AU", geo: [151.21, -33.87] },
  { city: "Melbourne", country: "AU", geo: [144.96, -37.81] },
  { city: "Paris", country: "FR", geo: [2.35, 48.86] },
  { city: "Berlin", country: "DE", geo: [13.4, 52.52] },
  { city: "Tokyo", country: "JP", geo: [139.69, 35.69] },
  { city: "New York", country: "US", geo: [-74.01, 40.71] },
];
const first = ["Ann", "Bob", "Chen", "Dana", "Eve", "Femi", "Grace", "Hiro", "Ivan", "Jia", "Kai", "Lena", "Ming", "Nora", "Omar", "Pia"];
const last = ["Smith", "王", "Li", "Garcia", "Müller", "Tanaka", "Dubois", "Nguyen", "Brown", "张", "Kim", "Rossi"];
const tagPool = ["vip", "newsletter", "wholesale", "b2b", "returning", "beta", "🎉 early-bird"];

const customers = [];
for (let i = 1; i <= 2000; i++) {
  const c = pick(cities);
  const name = `${pick(first)} ${pick(last)}`;
  const doc = {
    _id: oid("64c0000000", i),
    customerNo: NumberInt(100000 + i),
    name,
    email: `user${i}@example.com`,
    address: {
      street: `${int(1, 999)} ${pick(["Main St", "High St", "淮海中路", "Rue de Rivoli", "King St"])}`,
      city: c.city,
      country: c.country,
      location: { type: "Point", coordinates: [c.geo[0] + (rand() - 0.5) / 10, c.geo[1] + (rand() - 0.5) / 10] },
    },
    tags: Array.from(new Set([pick(tagPool), pick(tagPool)])).slice(0, int(0, 2)),
    vip: rand() < 0.1,
    balance: money(0, 5000),
    loyaltyPoints: NumberLong(int(0, 2000000)),
    createdAt: day(new Date("2021-01-01T00:00:00Z"), 1200),
    lastLoginAt: rand() < 0.15 ? null : day(new Date("2024-01-01T00:00:00Z"), 400),
    preferences: { language: pick(["zh-CN", "en-AU", "fr-FR", "de-DE"]), newsletter: rand() < 0.5 },
  };
  // Some documents simply do not have a field (missing ≠ null).
  if (i % 7 === 0) doc.phone = `+61 4${pad(int(0, 99999999), 8)}`;
  if (i % 50 === 0) doc.notes = "多行备注\n第二行 — second line";
  customers.push(doc);
}
shop.customers.insertMany(customers);
shop.customers.createIndex({ email: 1 }, { unique: true });
shop.customers.createIndex({ "address.city": 1, createdAt: -1 });

// Products (300) ------------------------------------------------------------------------
const categories = ["Books", "Coffee", "Electronics", "Garden", "Kitchen", "Toys", "文具"];
const products = [];
for (let i = 1; i <= 300; i++) {
  products.push({
    _id: `SKU-${pad(i, 4)}`,
    name: `${pick(["Classic", "Mini", "Pro", "Eco", "经典", "Smart"])} ${pick(["Mug", "Lamp", "Notebook", "Grinder", "Kettle", "Robot", "Pen"])} ${i}`,
    category: pick(categories),
    price: money(2, 400),
    stock: NumberInt(int(0, 500)),
    rating: Math.round(rand() * 50) / 10,
    dimensionsCm: { w: int(5, 60), h: int(5, 60), d: int(1, 40) },
    tags: [pick(["new", "sale", "gift", "limited"]), pick(["blue", "red", "black", "white"])],
    // A tiny generic binary payload (8 bytes) per product.
    thumbnail: BinData(0, Buffer.from([0x89, 0x50, 0x4e, 0x47, i & 0xff, (i >> 8) & 0xff, 0x00, 0xff]).toString("base64")),
    active: i % 23 !== 0,
  });
}
shop.products.insertMany(products);

// Orders (5,000) ------------------------------------------------------------------------
const statuses = ["pending", "paid", "shipped", "delivered", "cancelled", "refunded"];
const orders = [];
for (let i = 1; i <= 5000; i++) {
  const items = [];
  let total = 0;
  for (let k = int(1, 4); k > 0; k--) {
    const p = products[int(0, products.length - 1)];
    const qty = int(1, 5);
    const price = parseFloat(p.price.toString());
    total += price * qty;
    items.push({ sku: p._id, name: p.name, qty: NumberInt(qty), unitPrice: p.price });
  }
  const orderedAt = day(new Date("2023-01-01T00:00:00Z"), 600);
  const status = pick(statuses);
  orders.push({
    _id: oid("6500000000", i),
    orderNo: `SO-${pad(i, 6)}`,
    customerId: oid("64c0000000", int(1, 2000)),
    items,
    total: NumberDecimal(total.toFixed(2)),
    currency: pick(["AUD", "CNY", "EUR", "USD"]),
    status,
    orderedAt,
    shippedAt: ["shipped", "delivered"].includes(status) ? new Date(orderedAt.getTime() + int(1, 5) * 86400000) : null,
    shipping: { method: pick(["standard", "express", "pickup"]), fee: money(0, 30) },
    ...(i % 9 === 0 ? { couponCode: `SAVE${int(5, 30)}` } : {}),
  });
}
for (let i = 0; i < orders.length; i += 1000) shop.orders.insertMany(orders.slice(i, i + 1000));
shop.orders.createIndex({ customerId: 1, orderedAt: -1 });
shop.orders.createIndex({ status: 1 });

// One document per BSON type the client has to show correctly ----------------------------
shop.type_samples.insertMany([
  { _id: 1, kind: "objectId", value: ObjectId("64b7f0c2a1b2c3d4e5f60718") },
  { _id: 2, kind: "date", value: ISODate("2024-05-01T08:30:15.123Z") },
  { _id: 3, kind: "date before 1970", value: ISODate("1969-07-20T20:17:40Z") },
  { _id: 4, kind: "decimal128", value: NumberDecimal("12345678901234567890.123456789") },
  { _id: 5, kind: "int64 > 2^53", value: NumberLong("9007199254740993") },
  { _id: 6, kind: "int64 max", value: NumberLong("9223372036854775807") },
  { _id: 7, kind: "int32", value: NumberInt(-2147483648) },
  { _id: 8, kind: "double", value: 3.141592653589793 },
  { _id: 9, kind: "double with integer value", value: 10.0 },
  { _id: 10, kind: "double NaN / Infinity", value: [NaN, Infinity, -Infinity] },
  { _id: 11, kind: "binary", value: BinData(0, "3q2+7wABAgP/") },
  { _id: 12, kind: "uuid", value: UUID("123e4567-e89b-12d3-a456-426614174000") },
  { _id: 13, kind: "timestamp", value: Timestamp({ t: 1714552215, i: 7 }) },
  { _id: 14, kind: "regex", value: /^ab+c$/i },
  { _id: 15, kind: "boolean", value: true },
  { _id: 16, kind: "null", value: null },
  { _id: 17, kind: "missing value field" },
  { _id: 18, kind: "string with CJK, emoji and newline", value: "你好，世界 👋\n第二行" },
  { _id: 19, kind: "empty string", value: "" },
  { _id: 20, kind: "nested document", value: { a: { b: { c: { d: "deep" } } }, list: [1, 2, 3] } },
  { _id: 21, kind: "array of documents", value: [{ x: 1 }, { x: 2, y: [true, null] }] },
  { _id: 22, kind: "empty document and array", value: { empty: {}, none: [] } },
  { _id: 23, kind: "minKey / maxKey", value: [MinKey(), MaxKey()] },
  { _id: 24, kind: "long string", value: "lorem ipsum ".repeat(400) },
]);

// View --------------------------------------------------------------------------------
shop.createView("order_summary", "orders", [
  { $group: { _id: "$status", orders: { $sum: 1 }, revenue: { $sum: "$total" }, lastOrderAt: { $max: "$orderedAt" } } },
  { $sort: { orders: -1 } },
]);

// analytics.events (1,500) ----------------------------------------------------------------
const analytics = db.getSiblingDB("analytics");
analytics.dropDatabase();
const events = [];
for (let i = 1; i <= 1500; i++) {
  events.push({
    ts: day(new Date("2024-04-01T00:00:00Z"), 60),
    type: pick(["page_view", "click", "signup", "purchase", "error"]),
    // User ids from another system: 64-bit, beyond JavaScript's exact range.
    userId: NumberLong((9007199254740000n + BigInt(int(0, 5000))).toString()),
    sessionId: uuid(),
    durationMs: int(5, 120000),
    payload: { path: pick(["/", "/products", "/cart", "/checkout", "/搜索"]), referrer: pick([null, "google", "newsletter"]) },
  });
}
analytics.events.insertMany(events);

print(`sample data: shop (${shop.customers.countDocuments()} customers, ${shop.products.countDocuments()} products, ${shop.orders.countDocuments()} orders), analytics (${analytics.events.countDocuments()} events)`);
