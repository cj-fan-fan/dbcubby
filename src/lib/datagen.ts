// Test data generation (src-tauri/src/datagen, src-tauri/src/commands/datagen.rs): types, the
// backend calls, and the dialog's pure helpers (generator choices per column, defaults,
// remembered settings, the request).
import { invoke } from "@/lib/invoke";

import { commandError } from "./api";
import type { Seen } from "./place";
import type { DbError, DbKind, TableRef } from "./types";
import { lang, tr } from "@/i18n";

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw commandError(e);
  }
}

// ---- Types (mirror the Rust structs) ------------------------------------------------------

export type Locale = "zh" | "en";

export type Gen =
  | { kind: "skip" }
  | { kind: "default" }
  | { kind: "null" }
  | { kind: "fixed"; value: string }
  | { kind: "sequence"; start?: number | null; step: number }
  | { kind: "int"; min: number; max: number }
  | { kind: "decimal"; min: number; max: number; scale?: number | null }
  | { kind: "bool"; ratio: number }
  | { kind: "dateTime"; min: string; max: string }
  | { kind: "choice"; values: string[] }
  | { kind: "text"; min: number; max: number }
  | { kind: "json" }
  | { kind: "bytes"; min: number; max: number }
  | { kind: SimpleKind }
  | { kind: "foreign" };

/** Generators without parameters. */
export type SimpleKind =
  | "name"
  | "firstName"
  | "lastName"
  | "username"
  | "email"
  | "phone"
  | "address"
  | "city"
  | "company"
  | "url"
  | "ip"
  | "uuid";

export type GenKind = Gen["kind"];

export type ValueKind = "string" | "integer" | "decimal" | "float" | "bool" | "dateTime" | "json" | "binary" | "uuid" | "other";
export type TimeKind = "date" | "dateTime" | "dateTimeTz" | "time" | "year";

export interface Target {
  kind: ValueKind;
  maxLen: number | null;
  intMin: number | null;
  intMax: number | null;
  precision: number | null;
  scale: number | null;
  time: TimeKind;
  boolAsInt: boolean;
  array: boolean;
  asciiOnly: boolean;
}

export interface ColumnPlan {
  name: string;
  typeText: string;
  nullable: boolean;
  target: Target;
  primaryKey: boolean;
  unique: boolean;
  /** "table(col)" of a foreign key. */
  references: string | null;
  /** Why the column is left to the database ("自增", "生成列"…). */
  auto: string | null;
  generated: boolean;
  default: string | null;
  /** ENUM / enum type / CHECK IN values. */
  values: string[];
  check: string | null;
  suggested: Gen;
  suggestedNull: number;
}

export interface TablePlan {
  table: TableRef;
  columns: ColumnPlan[];
  /** Estimated rows already in the table. */
  rows: number | null;
  /** Tables this one references. */
  references: string[];
}

export interface ColumnSpec {
  name: string;
  gen: Gen;
  nullRatio: number;
}

export type Commit = "all" | "batch";
export type OnError = "stop" | "skip";

export interface SqlRequest {
  tables: { table: TableRef; rows: number; columns: ColumnSpec[] }[];
  locale: Locale;
  seed: number | null;
  commit: Commit;
  onError: OnError;
  batchSize: number | null;
}

export interface PreviewTable {
  table: TableRef;
  columns: string[];
  rows: (string | null)[][];
  notes: string[];
  error: DbError | null;
}

export interface MongoRequest {
  database: string;
  collection: string;
  template: string;
  count: number;
  locale: Locale;
  seed: number | null;
  batchSize: number | null;
  /** On a failure or stop, delete the documents this run inserted. */
  rollback: boolean;
}

export type KeyType = "string" | "hash" | "list" | "set" | "zset" | "stream";

export interface RedisRequest {
  db: number;
  keyType: KeyType;
  pattern: string;
  count: number;
  start: number;
  membersMin: number;
  membersMax: number;
  /** Seconds; 0 = no TTL. */
  ttlMin: number;
  ttlMax: number;
  value: string;
  locale: Locale;
  seed: number | null;
  replace: boolean;
  batchSize: number | null;
}

export const datagenApi = {
  plan: (connId: string, database: string, tables: TableRef[], locale: Locale) =>
    call<TablePlan[]>("datagen_plan", { connId, database, tables, locale }),
  preview: (connId: string, database: string, request: SqlRequest) =>
    call<PreviewTable[]>("datagen_preview", { connId, database, request }),
  start: (connId: string, from: Seen, database: string, request: SqlRequest) =>
    call<string>("datagen_start", { connId, database, request, from }),
  mongoInfer: (connId: string, database: string, collection: string, locale: Locale) =>
    call<{ template: string; sampled: number }>("datagen_mongo_infer", { connId, database, collection, locale }),
  mongoPreview: (connId: string, request: MongoRequest) => call<string[]>("datagen_mongo_preview", { connId, request }),
  mongoStart: (connId: string, from: Seen, request: MongoRequest) => call<string>("datagen_mongo_start", { connId, request, from }),
  redisPreview: (connId: string, request: RedisRequest) => call<string[]>("datagen_redis_preview", { connId, request }),
  redisStart: (connId: string, from: Seen, request: RedisRequest) => call<string>("datagen_redis_start", { connId, request, from }),
  prefsGet: <T>(connId: string, place: string) => call<T | null>("datagen_prefs_get", { connId, place }),
  prefsSave: (connId: string, place: string, value: unknown) => call<void>("datagen_prefs_save", { connId, place, value }),
};

// ---- Limits and protection ------------------------------------------------------------------

export const MAX_ROWS = 10_000_000;
/** From this many rows in all, "每批提交一次" is suggested. */
export const BATCH_SUGGEST_ROWS = 1_000_000;

export { datagenBlocked } from "./datagenGuard";

export function randomSeed(): number {
  return Math.floor(Math.random() * 1_000_000_000);
}

/** The seed field: digits (≤ 2^53 − 1), or null when empty or invalid. */
export function parseSeed(text: string): number | null {
  const t = text.trim();
  if (!/^\d{1,16}$/.test(t)) return null;
  const n = Number(t);
  return Number.isSafeInteger(n) ? n : null;
}

/** A row count from a text field, clamped to 0 … MAX_ROWS; null when not a number. */
export function parseCount(text: string, max = MAX_ROWS): number | null {
  const t = text.replace(/[,_\s]/g, "");
  if (!/^\d+$/.test(t)) return null;
  return Math.min(Number(t), max);
}

// ---- Generator choices -------------------------------------------------------------------

export const GEN_LABELS: Record<GenKind, string> = {
  get skip() { return tr("datagen.skipGeneratedDatabase"); },
  get default() { return tr("datagen.useDefault"); },
  null: "NULL",
  get fixed() { return tr("datagen.fixedValue"); },
  get sequence() { return tr("datagen.sequence"); },
  get int() { return tr("transfer.integer"); },
  get decimal() { return tr("design.decimal"); },
  get bool() { return tr("library.boolean"); },
  get dateTime() { return tr("library.dateTime"); },
  get choice() { return tr("datagen.pickList"); },
  get text() { return tr("library.textKind"); },
  json: "JSON",
  get bytes() { return tr("design.binary"); },
  get name() { return tr("datagen.fullName"); },
  get firstName() { return tr("datagen.firstName"); },
  get lastName() { return tr("datagen.lastName"); },
  get username() { return tr("datagen.userName"); },
  get email() { return tr("datagen.email"); },
  get phone() { return tr("datagen.phone"); },
  get address() { return tr("redis.address"); },
  get city() { return tr("datagen.city"); },
  get company() { return tr("datagen.company"); },
  get url() { return tr("datagen.url"); },
  get ip() { return tr("datagen.ipAddress"); },
  uuid: "UUID",
  get foreign() { return tr("datagen.foreignKeyValuesReferencedTable"); },
};

const PERSON: GenKind[] = ["name", "firstName", "lastName", "username", "email", "phone", "address", "city", "company", "url", "ip"];

/** The generators offered for a column, grouped for the dropdown. */
export function genChoices(col: ColumnPlan): { group: string; kinds: GenKind[] }[] {
  const t = col.target;
  const groups: { group: string; kinds: GenKind[] }[] = [];
  const special: GenKind[] = [];
  if (col.references) special.push("foreign");
  if (col.auto || col.generated) special.push("skip");
  if (col.default !== null && !col.generated) special.push("default");
  if (col.nullable) special.push("null");
  if (special.length) groups.push({ group: "", kinds: special });
  if (col.generated) return groups;
  const values: GenKind[] = [];
  switch (t.kind) {
    case "integer":
      values.push("int", "sequence");
      break;
    case "decimal":
    case "float":
      values.push("decimal", "int", "sequence");
      break;
    case "bool":
      values.push("bool");
      break;
    case "dateTime":
      values.push("dateTime");
      break;
    case "json":
      values.push("json", "text");
      break;
    case "binary":
      values.push("bytes", "text");
      break;
    case "uuid":
      values.push("uuid");
      break;
    default:
      values.push("text", "int", "decimal", "sequence", "dateTime", "bool", "uuid", "json");
  }
  values.push("choice", "fixed");
  groups.push({ group: tr("datagen.values"), kinds: values });
  if (t.kind === "string" || t.kind === "other") groups.push({ group: tr("datagen.peopleAddresses"), kinds: PERSON });
  return groups;
}

function pad(n: number) {
  return String(n).padStart(2, "0");
}

function today() {
  const d = new Date();
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

/** A newly picked generator's parameters, fitted to the column. */
export function defaultGen(kind: GenKind, col: ColumnPlan): Gen {
  const t = col.target;
  if (col.suggested.kind === kind) return col.suggested;
  switch (kind) {
    case "fixed":
      return { kind, value: col.values[0] ?? "" };
    case "sequence":
      return { kind, start: null, step: 1 };
    case "int": {
      const lo = Math.max(t.intMin ?? 1, t.intMin !== null && t.intMin < 0 ? -1000 : 1);
      const hi = Math.min(t.intMax ?? 1000, 1000);
      return { kind, min: Math.min(lo, hi), max: hi };
    }
    case "decimal": {
      const whole = t.precision !== null && t.scale !== null ? t.precision - t.scale : null;
      const hi = whole !== null && whole < 4 ? 10 ** whole - 1 : 1000;
      return { kind, min: 0, max: hi, scale: null };
    }
    case "bool":
      return { kind, ratio: 0.5 };
    case "dateTime":
      return t.time === "time" ? { kind, min: "08:00:00", max: "20:00:00" } : { kind, min: "2020-01-01", max: today() };
    case "choice":
      return { kind, values: col.values.length ? [...col.values] : ["a", "b", "c"] };
    case "text": {
      const max = Math.min(t.maxLen ?? 60, 60);
      return { kind, min: Math.min(5, max), max };
    }
    case "bytes":
      return { kind, min: 8, max: 32 };
    default:
      return { kind } as Gen;
  }
}

/** One line describing a generator (the preview notes, the saved-settings check). */
export function genSummary(g: Gen): string {
  switch (g.kind) {
    case "fixed":
      return tr("datagen.fixedValueEmptystring", { value: g.value === "" ? tr("datagen.emptyString") : g.value });
    case "sequence":
      return tr("datagen.sequenceStep", { start: g.start ?? tr("datagen.currentMax"), step: g.step });
    case "int":
    case "decimal":
      return `${GEN_LABELS[g.kind]} ${g.min} ~ ${g.max}`;
    case "bool":
      return tr("datagen.booleanTrue", { Math: Math.round(g.ratio * 100) });
    case "dateTime":
      return `${g.min} ~ ${g.max}`;
    case "choice":
      return tr("datagen.pickValues", { valuesCount: g.values.length });
    case "text":
    case "bytes":
      return tr("datagen.lengthRange", { GEN_LABELS: GEN_LABELS[g.kind], min: g.min, max: g.max, unit: g.kind === "text" ? tr("datagen.charactersUnit") : tr("redis.bytes") });
    default:
      return GEN_LABELS[g.kind];
  }
}

/** What the column is, in a few words: 主键 · 唯一 · → users(id) · 自增. */
export function columnTags(col: ColumnPlan): string[] {
  const tags: string[] = [];
  if (col.primaryKey) tags.push(tr("dataDiff.primaryKey"));
  else if (col.unique) tags.push(tr("design.unique"));
  if (col.references) tags.push(`→ ${col.references}`);
  if (col.auto) tags.push(col.auto);
  else if (col.generated) tags.push(tr("design.generatedColumn"));
  if (!col.nullable && !col.primaryKey) tags.push("NOT NULL");
  return tags;
}

/** A generator's problem the dialog can see before asking the backend. */
export function genProblem(g: Gen, col: ColumnPlan): string | null {
  switch (g.kind) {
    case "int":
    case "decimal":
      if (!Number.isFinite(g.min) || !Number.isFinite(g.max)) return tr("datagen.enterNumbersRange");
      if (g.min > g.max) return tr("datagen.minGreaterThanMax");
      return null;
    case "text":
    case "bytes":
      if (g.min > g.max) return tr("datagen.shortestLongerThanLongest");
      if (g.kind === "text" && col.target.maxLen !== null && g.min > col.target.maxLen) return tr("datagen.columnHoldsMostCharacters", { maxLen: col.target.maxLen });
      return null;
    case "choice":
      return g.values.length === 0 ? tr("datagen.leastOneValue") : null;
    case "sequence":
      return g.step === 0 ? tr("datagen.stepCan") : null;
    case "bool":
      return g.ratio < 0 || g.ratio > 1 ? tr("datagen.ratioMust") : null;
    case "dateTime":
      return !g.min.trim() || !g.max.trim() ? tr("datagen.enterStartEndTimes") : null;
    case "null":
      return col.nullable ? null : tr("datagen.columnCantEmpty");
    default:
      return null;
  }
}

// ---- Per-table state and remembered settings ---------------------------------------------

export interface ColumnState {
  name: string;
  gen: Gen;
  nullRatio: number;
}

export interface SavedTable {
  rows?: number;
  /** Only the columns whose generator or NULL ratio differs from the suggestion. */
  columns: ColumnState[];
}

/** Settings key of a table (per connection on the backend). */
export function prefsPlace(t: TableRef): string {
  return [t.database, t.schema ?? "", t.name].join("\u001f");
}

/** Settings key of a collection / Redis database. */
export function mongoPlace(database: string, collection: string) {
  return `mongo\u001f${database}\u001f${collection}`;
}
export function redisPlace(db: number) {
  return `redis\u001f${db}`;
}

/**
 * The columns' generators: the suggestion, or the remembered choice when the column is still
 * there and the generator still fits it.
 */
export function initialColumns(plan: TablePlan, saved: SavedTable | null): ColumnState[] {
  const byName = new Map((saved?.columns ?? []).map((c) => [c.name, c]));
  return plan.columns.map((col) => {
    const s = byName.get(col.name);
    const allowed = genChoices(col).flatMap((g) => g.kinds);
    if (s && allowed.includes(s.gen.kind) && !genProblem(s.gen, col)) {
      return { name: col.name, gen: s.gen, nullRatio: col.nullable ? clampRatio(s.nullRatio) : 0 };
    }
    return { name: col.name, gen: col.suggested, nullRatio: col.suggestedNull };
  });
}

export function clampRatio(r: number) {
  return Number.isFinite(r) ? Math.min(1, Math.max(0, r)) : 0;
}

/** Only what differs from the suggestion is sent (the backend fills in the rest). */
export function columnSpecs(plan: TablePlan, cols: ColumnState[]): ColumnSpec[] {
  return cols
    .map((c, i) => ({ c, p: plan.columns[i] }))
    .filter(({ c, p }) => p && (JSON.stringify(c.gen) !== JSON.stringify(p.suggested) || c.nullRatio !== p.suggestedNull))
    .map(({ c, p }) => ({ name: c.name, gen: c.gen, nullRatio: p.nullable ? clampRatio(c.nullRatio) : 0 }));
}

/** Rows in all, and whether per-batch commits should be suggested. */
export function totals(rows: number[]): { total: number; suggestBatch: boolean } {
  const total = rows.reduce((a, b) => a + b, 0);
  return { total, suggestBatch: total >= BATCH_SUGGEST_ROWS };
}

export function formatRows(n: number): string {
  if (lang() === "zh" && n >= 10_000 && n % 10_000 === 0) return tr("datagen.tenThousands", { n: n / 10_000 });
  return n.toLocaleString("en-US");
}

/** Which kinds of database the dialog can fill. */
export function datagenKind(kind: DbKind | undefined): "sql" | "mongo" | "redis" | null {
  switch (kind) {
    case "mysql":
    case "postgres":
    case "sqlite":
      return "sql";
    case "mongodb":
      return "mongo";
    case "redis":
      return "redis";
    default:
      return null;
  }
}

// ---- MongoDB template / Redis help ---------------------------------------------------------

export const PLACEHOLDER_HELP: { text: string; label: string }[] = [
  { text: "{{name}}", get label() { return tr("datagen.fullName"); } },
  { text: "{{email}}", get label() { return tr("datagen.email"); } },
  { text: "{{phone}}", get label() { return tr("datagen.phone"); } },
  { text: "{{address}}", get label() { return tr("redis.address"); } },
  { text: "{{company}}", get label() { return tr("datagen.company"); } },
  { text: "{{int 1 100}}", get label() { return tr("transfer.integer"); } },
  { text: "{{double 0 1000 2}}", get label() { return tr("design.decimal"); } },
  { text: "{{bool 0.5}}", get label() { return tr("library.boolean"); } },
  { text: "{{date 2024-01-01 2025-12-31}}", get label() { return tr("transfer.date"); } },
  { text: "{{choice a|b|c}}", get label() { return tr("datagen.pickList"); } },
  { text: "{{text 10 50}}", get label() { return tr("library.textKind"); } },
  { text: "{{seq}}", get label() { return tr("datagen.sequence"); } },
  { text: "{{uuid}}", label: "UUID" },
  { text: "{{objectId}}", label: "ObjectId" },
];

export function mongoTemplateHint(): string {
  return tr("datagen.mongoTemplateHint", {
    ex1: '"{{name}}"',
    ex2: '"{{int 18 70}}"',
    ex3: `"{{choice ${tr("datagen.choiceExampleValues")}}}"`,
    ex4: '{"$array": [1, 5], "of": "{{text 3 8}}"}',
  });
}

export const REDIS_KEY_TYPES: { value: KeyType; label: string }[] = [
  { value: "string", label: "string" },
  { value: "hash", label: "hash" },
  { value: "list", label: "list" },
  { value: "set", label: "set" },
  { value: "zset", label: "zset" },
  { value: "stream", label: "stream" },
];

/** The value template's default for a Redis type. */
export function redisValueDefault(t: KeyType): string {
  return t === "hash" || t === "stream" ? '{"name": "{{name}}", "email": "{{email}}", "age": "{{int 18 70}}"}' : "{{name}}";
}

/** A key pattern problem the dialog can see (the backend checks again). */
export function keyPatternProblem(pattern: string, count: number): string | null {
  if (!pattern.trim()) return tr("datagen.enterKeyPattern");
  if (count > 1 && !pattern.includes("{seq}") && !pattern.includes("{uuid}")) return tr("datagen.patternNeedsSeq", { seq: "{seq}", uuid: "{uuid}" });
  return null;
}
