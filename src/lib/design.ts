// Table designer: the structure being edited (mirrors src-tauri/src/design/model.rs), what
// each dialect can do, and the pure edits the designer applies to a draft. Items carry
// stable ids (`c1`, `new:…`): the backend compares drafts by id, so a renamed column is a
// RENAME, never a drop and an add.
import type { DesignDialect } from "./designable";
import type { DbError, TableRef } from "./types";
import { uid } from "./utils";
import { tr } from "@/i18n";

export { type DesignDialect, isDesignable } from "./designable";

export type DefaultValue = { kind: "value"; text: string } | { kind: "expression"; text: string };
export type AutoKind = "increment" | "identityAlways" | "identityByDefault" | "serial";
export type FkAction = "noAction" | "restrict" | "cascade" | "setNull" | "setDefault";
export type IndexKind = "normal" | "fulltext" | "spatial";

export interface Column {
  id: string;
  name: string;
  dataType: string;
  length?: string | null;
  scale?: string | null;
  array?: boolean;
  unsigned?: boolean;
  /** MySQL attributes read from the table and kept as they are (ZEROFILL, INVISIBLE, SRID, COLUMN_FORMAT, STORAGE). */
  zerofill?: boolean;
  invisible?: boolean;
  srid?: number | null;
  columnFormat?: string | null;
  storage?: string | null;
  values?: string[];
  nullable: boolean;
  default?: DefaultValue | null;
  auto?: AutoKind | null;
  generated?: { expression: string; stored: boolean } | null;
  onUpdate?: string | null;
  charset?: string | null;
  collation?: string | null;
  comment?: string | null;
  sequence?: string | null;
}

export interface IndexPart {
  column?: string | null;
  expression?: string | null;
  descending?: boolean;
  prefix?: number | null;
  opclass?: string | null;
  collation?: string | null;
}

export interface Index {
  id: string;
  name: string;
  parts: IndexPart[];
  unique?: boolean;
  kind?: IndexKind;
  method?: string | null;
  whereClause?: string | null;
  include?: string[];
  concurrently?: boolean;
  comment?: string | null;
}

export interface Unique {
  id: string;
  name: string;
  columns: string[];
}

export interface Check {
  id: string;
  name: string;
  expression: string;
}

export interface ForeignKey {
  id: string;
  name: string;
  columns: string[];
  refSchema?: string | null;
  refTable: string;
  refColumns: string[];
  onUpdate?: FkAction;
  onDelete?: FkAction;
}

export interface TableOptions {
  engine?: string | null;
  charset?: string | null;
  collation?: string | null;
  autoIncrement?: string | null;
  strict?: boolean;
  withoutRowid?: boolean;
}

export interface TableDesign {
  name: string;
  comment?: string | null;
  columns: Column[];
  /** `inline`: SQLite key written on its column (`id INTEGER PRIMARY KEY`), as the table has it. */
  primaryKey?: { name?: string | null; columns: string[]; inline?: boolean } | null;
  indexes: Index[];
  uniques: Unique[];
  checks: Check[];
  foreignKeys: ForeignKey[];
  options: TableOptions;
}

export interface TableStats {
  rows: number | null;
  exact: boolean;
  bytes: number | null;
}

export interface TypeOption {
  name: string;
  category: string;
  length: boolean;
  scale: boolean;
  defaultLength: string | null;
  values?: string[];
}

export interface Catalog {
  types: TypeOption[];
  engines: string[];
  charsets: string[];
  collations: [string, string][];
  tables: [string | null, string][];
  defaultCharset: string | null;
  defaultCollation: string | null;
  foreignKeysEnforced: boolean;
}

export interface DesignLoad {
  design: TableDesign;
  stats: TableStats;
  notes: string[];
  serverVersion: string;
}

export type Role =
  | "ddl"
  | "begin"
  | "commit"
  | "fkOff"
  | "fkOn"
  | "fkCheck"
  | "saveState"
  | "restoreState"
  | "checkViews"
  | "afterCommit"
  | "rebuildRename";

export interface DdlStatement {
  sql: string;
  role: Role;
  danger: string | null;
  note: string | null;
  fallback: string | null;
}

export interface DesignPlan {
  statements: DdlStatement[];
  changes: { text: string; danger: boolean }[];
  notes: string[];
  /** What each note is about, same order; all but "info" are highlighted. */
  noteKinds: ("info" | "noRollback" | "locks" | "rebuild")[];
  errors: string[];
  needsUsing: { column: string; name: string; from: string; to: string; suggestion: string }[];
  mode: "transaction" | "stepwise" | "rebuild";
  create: boolean;
  dangerous: boolean;
}

export interface CheckResult {
  subject: string;
  problem: string;
  count: number;
  columns: string[];
  samples: (string | null)[][];
  blocking: boolean;
  error: string | null;
}

export interface ApplyStep {
  sql: string;
  status: "done" | "rolledBack" | "failed" | "notRun";
  note: string | null;
  elapsedMs: number;
}

export interface DesignSaved {
  plan: DesignPlan;
  outcome: { ok: boolean; steps: ApplyStep[]; error: DbError | null; rolledBack: boolean; elapsedMs: number };
  /** The automatic structure snapshot taken before running (when turned on). */
  snapshot?: { id: string } | null;
  snapshotError?: string | null;
}

export interface PlanRequest {
  table: TableRef;
  original: TableDesign | null;
  edited: TableDesign;
  using: Record<string, string>;
  rows: number | null;
}

export type TableOp =
  | { kind: "rename"; newName: string }
  | { kind: "copy"; newName: string; withData: boolean }
  | { kind: "truncate" }
  | { kind: "drop" };

export interface OpPlan {
  statements: string[];
  transaction: boolean;
  notes: string[];
}

// ---- What each dialect can do -----------------------------------------------------------

export interface DialectFeatures {
  unsigned: boolean;
  charset: boolean;
  onUpdate: boolean;
  enumValues: boolean;
  arrays: boolean;
  /** Existing columns can be moved (MySQL FIRST / AFTER, SQLite rebuild). */
  reorder: boolean;
  autoKinds: AutoKind[];
  /** Generated columns: VIRTUAL available (PostgreSQL only STORED before 18). */
  virtualGenerated: boolean;
  indexMethods: string[];
  indexKinds: IndexKind[];
  partialIndex: boolean;
  include: boolean;
  concurrently: boolean;
  prefix: boolean;
  /** Unique constraints separate from unique indexes. */
  uniqueConstraints: boolean;
  columnComments: boolean;
  tableComment: boolean;
}

export function features(d: DesignDialect, serverVersion = ""): DialectFeatures {
  switch (d) {
    case "mysql":
      return {
        unsigned: true,
        charset: true,
        onUpdate: true,
        enumValues: true,
        arrays: false,
        reorder: true,
        autoKinds: ["increment"],
        virtualGenerated: true,
        indexMethods: ["BTREE", "HASH"],
        indexKinds: ["normal", "fulltext", "spatial"],
        partialIndex: false,
        include: false,
        concurrently: false,
        prefix: true,
        uniqueConstraints: false,
        columnComments: true,
        tableComment: true,
      };
    case "postgres":
      return {
        unsigned: false,
        charset: false,
        onUpdate: false,
        enumValues: false,
        arrays: true,
        reorder: false,
        autoKinds: ["identityByDefault", "identityAlways", "serial"],
        virtualGenerated: majorVersion(serverVersion) >= 18,
        indexMethods: ["btree", "hash", "gin", "gist", "brin"],
        indexKinds: ["normal"],
        partialIndex: true,
        include: true,
        concurrently: true,
        prefix: false,
        uniqueConstraints: true,
        columnComments: true,
        tableComment: true,
      };
    default:
      return {
        unsigned: false,
        charset: false,
        onUpdate: false,
        enumValues: false,
        arrays: false,
        reorder: true,
        autoKinds: ["increment"],
        virtualGenerated: true,
        indexMethods: [],
        indexKinds: ["normal"],
        partialIndex: true,
        include: false,
        concurrently: false,
        prefix: false,
        uniqueConstraints: true,
        columnComments: false,
        tableComment: false,
      };
  }
}

function majorVersion(v: string): number {
  return Number(/(\d+)/.exec(v)?.[1] ?? 0);
}

export const AUTO_LABEL: Record<AutoKind, string> = {
  get increment() { return tr("design.autoIncrement"); },
  identityByDefault: "IDENTITY",
  identityAlways: "IDENTITY ALWAYS",
  serial: "serial",
};

/** Full SQL for the short labels above, shown as a tooltip. */
export const AUTO_TITLE: Partial<Record<AutoKind, string>> = {
  identityByDefault: "GENERATED BY DEFAULT AS IDENTITY",
  identityAlways: "GENERATED ALWAYS AS IDENTITY",
};

export const FK_ACTIONS: { value: FkAction; label: string }[] = [
  { value: "noAction", label: "NO ACTION" },
  { value: "restrict", label: "RESTRICT" },
  { value: "cascade", label: "CASCADE" },
  { value: "setNull", label: "SET NULL" },
  { value: "setDefault", label: "SET DEFAULT" },
];

/** Expressions offered next to the default field. */
export function defaultExpressions(d: DesignDialect, category: string): string[] {
  const time = category === "datetime";
  switch (d) {
    case "mysql":
      return time ? ["CURRENT_TIMESTAMP", "CURRENT_TIMESTAMP(3)", "(CURRENT_DATE)"] : ["(uuid())", "NULL"];
    case "postgres":
      return time ? ["now()", "CURRENT_TIMESTAMP", "CURRENT_DATE"] : ["gen_random_uuid()", "NULL"];
    default:
      return time ? ["CURRENT_TIMESTAMP", "CURRENT_DATE", "(datetime('now'))"] : ["NULL"];
  }
}

// ---- Types -------------------------------------------------------------------------------

/** The dropdown entry of a column's type (case-insensitive; PostgreSQL aliases folded). */
export function typeOption(types: TypeOption[], dataType: string): TypeOption | undefined {
  const t = dataType.trim().toLowerCase();
  return types.find((o) => o.name.toLowerCase() === t);
}

/** Kind of value a type holds, for the fields a column shows (length, charset, values…). */
export function typeCategory(d: DesignDialect, types: TypeOption[], dataType: string): string {
  const o = typeOption(types, dataType);
  if (o) return o.category;
  const t = dataType.toLowerCase();
  if (d === "sqlite") {
    if (t.includes("int")) return "integer";
    if (t.includes("char") || t.includes("clob") || t.includes("text")) return "string";
    if (t.includes("blob")) return "binary";
    if (t.includes("real") || t.includes("floa") || t.includes("doub")) return "float";
    return t ? "decimal" : "other";
  }
  if (/int|serial/.test(t)) return "integer";
  if (/char|text/.test(t)) return "string";
  if (/time|date/.test(t)) return "datetime";
  return "other";
}

/** `varchar(40)`, `decimal(10,2) unsigned`, `enum('a','b')`, `text[]` (shown in the grid). */
export function typeText(d: DesignDialect, c: Column): string {
  let s = c.dataType;
  const t = c.dataType.toLowerCase();
  if (d === "mysql" && (t === "enum" || t === "set")) {
    s += `(${(c.values ?? []).map((v) => `'${v.replace(/'/g, "''")}'`).join(",")})`;
  } else if (c.length?.trim()) {
    s += `(${c.length.trim()}${c.scale?.trim() ? `,${c.scale.trim()}` : ""})`;
  }
  if (d === "mysql" && c.unsigned) s += " unsigned";
  if (d === "mysql" && c.zerofill) s += " zerofill";
  if (d === "mysql" && c.srid != null) s += ` SRID ${c.srid}`;
  if (d === "mysql" && c.invisible) s += " INVISIBLE";
  if (d === "postgres" && c.array) s += "[]";
  return s;
}

// ---- New items --------------------------------------------------------------------------

export const newId = () => `new:${uid()}`;

function freeName(taken: string[], base: string): string {
  const lower = new Set(taken.map((n) => n.toLowerCase()));
  if (!lower.has(base.toLowerCase())) return base;
  for (let i = 2; ; i++) if (!lower.has(`${base}${i}`.toLowerCase())) return `${base}${i}`;
}

export function newColumn(d: DesignDialect, t: TableDesign): Column {
  const dataType = d === "mysql" ? "varchar" : d === "postgres" ? "text" : "TEXT";
  return {
    id: newId(),
    name: freeName(
      t.columns.map((c) => c.name),
      "column",
    ),
    dataType,
    length: d === "mysql" ? "255" : null,
    nullable: true,
  };
}

/** A new table: an `id` key that numbers itself. */
export function newTable(d: DesignDialect, name: string, catalog?: Catalog | null): TableDesign {
  const id: Column = {
    id: newId(),
    name: "id",
    dataType: d === "mysql" ? "bigint" : d === "postgres" ? "bigint" : "INTEGER",
    nullable: false,
    auto: d === "postgres" ? "identityByDefault" : "increment",
  };
  return {
    name,
    comment: null,
    columns: [id],
    primaryKey: { name: null, columns: [id.id] },
    indexes: [],
    uniques: [],
    checks: [],
    foreignKeys: [],
    options:
      d === "mysql"
        ? { engine: catalog?.engines[0] ?? "InnoDB", charset: catalog?.defaultCharset ?? null, collation: catalog?.defaultCollation ?? null }
        : {},
  };
}

export function newIndex(t: TableDesign, columnId?: string): Index {
  const col = columnId ? t.columns.find((c) => c.id === columnId) : undefined;
  return {
    id: newId(),
    name: freeName(
      t.indexes.map((i) => i.name),
      `${t.name || "t"}_${col?.name ?? "idx"}_idx`.replace(/_idx_idx$/, "_idx"),
    ),
    parts: col ? [{ column: col.id }] : [],
    unique: false,
    kind: "normal",
  };
}

export function newForeignKey(t: TableDesign): ForeignKey {
  return {
    id: newId(),
    name: freeName(
      t.foreignKeys.map((f) => f.name),
      `${t.name || "t"}_fk`,
    ),
    columns: [],
    refTable: "",
    refColumns: [],
    onUpdate: "noAction",
    onDelete: "noAction",
  };
}

/**
 * The local column a new foreign-key pair most likely uses: `customer_id` (or `customerId`)
 * for a table named like `customers` or `crm_customer`; otherwise the first free `*_id`
 * column, otherwise the first free column.
 */
export function guessFkColumn(columns: Column[], refTable: string, used: string[]): Column | undefined {
  const free = columns.filter((c) => !used.includes(c.id));
  const ref = refTable.toLowerCase();
  const stem = (c: Column) => c.name.toLowerCase().replace(/_?id$/, "");
  const named = (c: Column) => {
    const s = stem(c);
    return /_?id$/i.test(c.name) && s.length > 0 && (ref.includes(s) || ref.includes(s.replace(/y$/, "ies")));
  };
  return free.find(named) ?? free.find((c) => /_id$/i.test(c.name)) ?? free[0];
}

// ---- Edits --------------------------------------------------------------------------------

/** Removes a column and every reference to it (key, indexes, constraints). */
export function removeColumn(t: TableDesign, id: string): TableDesign {
  const pk = t.primaryKey ? { ...t.primaryKey, columns: t.primaryKey.columns.filter((c) => c !== id) } : null;
  return {
    ...t,
    columns: t.columns.filter((c) => c.id !== id),
    primaryKey: pk && pk.columns.length ? pk : null,
    indexes: t.indexes
      .map((i) => ({ ...i, parts: i.parts.filter((p) => p.column !== id), include: (i.include ?? []).filter((c) => c !== id) }))
      .filter((i) => i.parts.length > 0),
    uniques: t.uniques.map((u) => ({ ...u, columns: u.columns.filter((c) => c !== id) })).filter((u) => u.columns.length > 0),
    foreignKeys: t.foreignKeys.filter((f) => !f.columns.includes(id)),
  };
}

/** Moves the column with `id` by `delta` places. */
export function moveColumn(t: TableDesign, id: string, delta: number): TableDesign {
  const i = t.columns.findIndex((c) => c.id === id);
  const j = i + delta;
  if (i < 0 || j < 0 || j >= t.columns.length) return t;
  const columns = [...t.columns];
  const [c] = columns.splice(i, 1);
  columns.splice(j, 0, c);
  return { ...t, columns };
}

/** Whether `id`'s position among the original columns changed (PostgreSQL cannot). */
export function reordersExisting(original: TableDesign | null, t: TableDesign): boolean {
  if (!original) return false;
  const kept = t.columns.filter((c) => original.columns.some((o) => o.id === c.id)).map((c) => c.id);
  const before = original.columns.filter((o) => t.columns.some((c) => c.id === o.id)).map((c) => c.id);
  return kept.join("\u0001") !== before.join("\u0001");
}

/** Toggles the column in the primary key (appended at the end of the key). */
export function togglePrimaryKey(t: TableDesign, id: string): TableDesign {
  const cols = t.primaryKey?.columns ?? [];
  const columns = cols.includes(id) ? cols.filter((c) => c !== id) : [...cols, id];
  const next: TableDesign = {
    ...t,
    primaryKey: columns.length ? { name: t.primaryKey?.name ?? null, columns } : null,
  };
  // Key columns cannot be NULL.
  if (!cols.includes(id)) next.columns = t.columns.map((c) => (c.id === id ? { ...c, nullable: false } : c));
  return next;
}

/** Moves a column inside the primary key. */
export function movePkColumn(t: TableDesign, id: string, delta: number): TableDesign {
  const cols = [...(t.primaryKey?.columns ?? [])];
  const i = cols.indexOf(id);
  const j = i + delta;
  if (i < 0 || j < 0 || j >= cols.length) return t;
  [cols[i], cols[j]] = [cols[j], cols[i]];
  return { ...t, primaryKey: { name: t.primaryKey?.name ?? null, columns: cols } };
}

/** The design as the backend wants it (no undefined, trimmed names). */
export function normalized(t: TableDesign): TableDesign {
  return JSON.parse(JSON.stringify(t)) as TableDesign;
}

/** Same structure (ids included). */
export function sameDesign(a: TableDesign | null, b: TableDesign | null): boolean {
  return JSON.stringify(canonical(a)) === JSON.stringify(canonical(b));
}

/** Undefined, null, false, "" and [] all mean "not set": compare without them. */
function canonical(v: unknown): unknown {
  if (Array.isArray(v)) return v.map(canonical);
  if (v && typeof v === "object") {
    const out: Record<string, unknown> = {};
    for (const k of Object.keys(v).sort()) {
      const x = (v as Record<string, unknown>)[k];
      if (x === undefined || x === null || x === false || x === "" || (Array.isArray(x) && x.length === 0)) continue;
      // `concurrently` is how an index is built, not what it is.
      if (k === "concurrently") continue;
      out[k] = canonical(x);
    }
    return out;
  }
  return v;
}

// ---- After a save that stopped halfway ------------------------------------------------------

const lower = (s: string) => s.toLowerCase();

function byName<T extends { name: string }>(items: T[], name: string, used: Set<T>): T | undefined {
  return items.find((x) => !used.has(x) && x.name === name) ?? items.find((x) => !used.has(x) && lower(x.name) === lower(name));
}

function same(a: unknown, b: unknown): boolean {
  return JSON.stringify(canonical(a)) === JSON.stringify(canonical(b));
}

/** The user's value where they changed it and the table does not have it yet; else the table's. */
function pick<T>(base: T, mine: T, now: T): T {
  return !same(mine, base) && same(now, base) ? mine : now;
}

/** `pick` field by field (ids from `now`). */
function merge3<T extends object>(base: T, mine: T, now: T): T {
  const out: Record<string, unknown> = { ...(now as Record<string, unknown>) };
  const b = base as Record<string, unknown>;
  const m = mine as Record<string, unknown>;
  for (const k of new Set([...Object.keys(b), ...Object.keys(m)])) {
    if (k !== "id") out[k] = pick(b[k], m[k], out[k]);
  }
  return out as T;
}

/** The design with every column id (columns, key, indexes, constraints) passed through `f`. */
function mapColumnIds(t: TableDesign, f: (id: string) => string): TableDesign {
  return {
    ...t,
    columns: t.columns.map((c) => ({ ...c, id: f(c.id) })),
    primaryKey: t.primaryKey ? { ...t.primaryKey, columns: t.primaryKey.columns.map(f) } : t.primaryKey,
    indexes: t.indexes.map((i) => ({
      ...i,
      parts: i.parts.map((p) => (p.column ? { ...p, column: f(p.column) } : p)),
      include: i.include?.map(f),
    })),
    uniques: t.uniques.map((u) => ({ ...u, columns: u.columns.map(f) })),
    foreignKeys: t.foreignKeys.map((fk) => ({ ...fk, columns: fk.columns.map(f) })),
  };
}

/** Indexes, unique / check constraints, foreign keys: matched by name (unnamed new ones by content). */
function rebaseItems<T extends { id: string; name: string }>(before: T[], draft: T[], now: T[], content: (x: T) => string): T[] {
  const used = new Set<T>();
  const beforeById = new Map(before.map((x) => [x.id, x]));
  const beforeNames = new Set(before.map((x) => lower(x.name)));
  const added = now.filter((x) => !beforeNames.has(lower(x.name)));
  const out: T[] = [];
  for (const d of draft) {
    const b = beforeById.get(d.id);
    if (b) {
      const n = byName(now, d.name, used) ?? byName(now, b.name, used);
      if (n) {
        used.add(n);
        out.push({ ...merge3(b, d, n), id: n.id });
      } else {
        // Dropped by the save (to be added back changed), not added yet.
        out.push({ ...d, id: newId() });
      }
    } else {
      const n = (d.name ? byName(added, d.name, used) : undefined) ?? added.find((x) => !used.has(x) && content(x) === content(d));
      if (n) {
        used.add(n);
        out.push(n);
      } else {
        out.push(d);
      }
    }
  }
  // Still there although the user dropped it: not in the draft (the drop has yet to run).
  // Unknown to the user (made elsewhere meanwhile): kept, never dropped by accident.
  for (const n of now) if (!used.has(n) && !beforeNames.has(lower(n.name))) out.push(n);
  return out;
}

/**
 * After a save that stopped halfway (MySQL runs DDL one statement at a time and cannot roll
 * back): the draft the user still wants, put on top of the table as it is now (`now`, read
 * again), so the designer shows exactly what has not run yet and saving again finishes it.
 * Columns and constraints are matched by name (the ids are read afresh); field by field, a
 * value the user changed that the table does not have yet is kept, the rest is the table's.
 * Columns and constraints the user never saw are kept, never dropped.
 */
export function rebaseDraft(before: TableDesign, draft: TableDesign, now: TableDesign): TableDesign {
  const usedNow = new Set<Column>();
  const beforeById = new Map(before.columns.map((c) => [c.id, c]));
  const beforeNames = new Set(before.columns.map((c) => lower(c.name)));
  const draftToNow = new Map<string, string>();
  const beforeToNow = new Map<string, string>();
  // Columns the table had and the draft keeps (renamed or not yet).
  for (const d of draft.columns) {
    const b = beforeById.get(d.id);
    if (!b) continue;
    const n = byName(now.columns, d.name, usedNow) ?? byName(now.columns, b.name, usedNow);
    if (!n) continue;
    usedNow.add(n);
    draftToNow.set(d.id, n.id);
    beforeToNow.set(b.id, n.id);
  }
  // Columns the draft drops that are still there.
  for (const b of before.columns) {
    if (beforeToNow.has(b.id)) continue;
    const n = byName(now.columns, b.name, usedNow);
    if (!n) continue;
    usedNow.add(n);
    beforeToNow.set(b.id, n.id);
  }
  // New columns the save already added.
  const addedNow = now.columns.filter((c) => !beforeNames.has(lower(c.name)));
  for (const d of draft.columns) {
    if (draftToNow.has(d.id)) continue;
    const n = beforeById.has(d.id) ? undefined : byName(addedNow, d.name, usedNow);
    if (n) {
      usedNow.add(n);
      draftToNow.set(d.id, n.id);
    } else {
      draftToNow.set(d.id, beforeById.has(d.id) ? newId() : d.id);
    }
  }
  const b = mapColumnIds(before, (id) => beforeToNow.get(id) ?? `gone:${id}`);
  const d = mapColumnIds(draft, (id) => draftToNow.get(id) ?? id);
  const nowById = new Map(now.columns.map((c) => [c.id, c]));
  const bById = new Map(b.columns.map((c) => [c.id, c]));
  const columns = d.columns.map((c) => {
    const n = nowById.get(c.id);
    if (!n) return c;
    const o = bById.get(c.id);
    return o ? { ...merge3(o, c, n), id: n.id } : n;
  });
  for (const n of now.columns) if (!usedNow.has(n)) columns.push(n);
  const cols = (ids: string[]) => ids.join("\u0001");
  return {
    ...now,
    name: pick(b.name, d.name, now.name),
    comment: pick(b.comment ?? null, d.comment ?? null, now.comment ?? null),
    options: merge3(b.options, d.options, now.options),
    primaryKey: pick(b.primaryKey ?? null, d.primaryKey ?? null, now.primaryKey ?? null),
    columns,
    indexes: rebaseItems(b.indexes, d.indexes, now.indexes, (i) => JSON.stringify(canonical(i.parts))),
    uniques: rebaseItems(b.uniques, d.uniques, now.uniques, (u) => cols(u.columns)),
    checks: rebaseItems(b.checks, d.checks, now.checks, (c) => c.expression.replace(/\s+/g, " ").trim()),
    foreignKeys: rebaseItems(b.foreignKeys, d.foreignKeys, now.foreignKeys, (f) => `${cols(f.columns)}>${f.refSchema ?? ""}.${f.refTable}(${cols(f.refColumns)})`),
  };
}

/** "库.schema.表" for headers and dialogs. */
export function tableLabel(t: TableRef): string {
  return [t.database, t.schema, t.name].filter(Boolean).join(".");
}

/** The statements as a script (copy / view). */
export function planScript(p: DesignPlan): string {
  return p.statements
    .filter((s) => !s.sql.startsWith("--"))
    .map((s) => `${s.sql};`)
    .join("\n");
}

/** Statements that change something (transaction control and SQLite bookkeeping left out). */
export function ddlCount(p: DesignPlan | null): number {
  return p?.statements.filter((s) => s.role === "ddl" || s.role === "afterCommit" || s.role === "rebuildRename").length ?? 0;
}

/** How a plan note looks: the ones about rollback, locks and rebuilds stand out. */
export function noteClass(kind: DesignPlan["noteKinds"][number]): string {
  return kind === "noRollback" ? "bg-warning/12 text-foreground" : kind === "info" ? "bg-muted" : "bg-warning/12";
}
