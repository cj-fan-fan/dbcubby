// ER diagrams (src-tauri/src/er): the model the backend sends, what a view shows (inferred
// relations, centred views, hidden tables, display mode), box sizes, wording, and the Mermaid
// export. Pure functions; loaded with the diagram (never in the main bundle).
import type { FkAction } from "./design";
import type { DbKind, TableRef } from "./types";
import { tr } from "@/i18n";

export interface ErTableKey {
  schema: string | null;
  name: string;
}

export interface ErColumn {
  name: string;
  dataType: string;
  nullable: boolean;
  comment?: string | null;
  pk: boolean;
  fk: boolean;
  unique: boolean;
}

export interface ErTable extends ErTableKey {
  comment?: string | null;
  columns: ErColumn[];
  primaryKey: string[];
  uniques: string[][];
  /** Outside the database / schema shown, here because a foreign key reaches it. */
  external: boolean;
  rows?: number | null;
}

export interface Relation {
  id: string;
  name: string;
  from: ErTableKey;
  fromColumns: string[];
  to: ErTableKey;
  toColumns: string[];
  onUpdate: FkAction;
  onDelete: FkAction;
  oneToOne: boolean;
  optional: boolean;
  inferred: boolean;
  /** Added by the user in the app (dashed); never in the database. */
  virtual?: boolean;
  /** The virtual relation's note. */
  note?: string;
}

/** A relation the user added (src-tauri/src/store/virtual_relations.rs). */
export interface VirtualRelation {
  /** Empty for a new one. */
  id: string;
  from: ErTableKey;
  fromColumns: string[];
  to: ErTableKey;
  toColumns: string[];
  note: string;
  createdAt?: number;
  updatedAt?: number;
}

/** Virtual relations and dismissed suggestions of one database. */
export interface VirtualSet {
  relations: VirtualRelation[];
  dismissed: string[];
}

export const NOTE_MAX = 500;

export interface ErModel {
  kind: DbKind;
  database: string;
  /** PostgreSQL schema shown; `null` = the whole database. */
  schema: string | null;
  tables: ErTable[];
  relations: Relation[];
  inferred: Relation[];
  notes: string[];
  elapsedMs: number;
}

export type ErMode = "all" | "keys" | "names";

export interface ErOptions {
  mode: ErMode;
  /** Draw the relations guessed from column names (dashed). */
  inferred: boolean;
  /** Leave out tables without any relation. */
  hideIsolated: boolean;
  /** Centred views: how many steps out from the centre table. */
  depth: number;
}

/** What `er_layouts.json` keeps per diagram: dragged positions and display options. */
export interface ErLayoutSaved {
  positions: Record<string, [number, number]>;
  options: Partial<ErOptions> | null;
  updatedAt?: number;
}

export const DEFAULT_OPTIONS: ErOptions = { mode: "all", inferred: false, hideIsolated: false, depth: 1 };

export const MODE_LABELS: Record<ErMode, string> = { get all() { return tr("er.allColumns"); }, get keys() { return tr("er.keysOnly"); }, get names() { return tr("er.tableNamesOnly"); } };

/** `schema.name` / `name`: the table's id in a diagram (and in saved positions). */
export function tableId(k: ErTableKey): string {
  return k.schema ? `${k.schema}.${k.name}` : k.name;
}

/** The label drawn on the box: the schema is named when it is not the one shown. */
export function tableLabel(model: Pick<ErModel, "kind" | "schema">, t: ErTableKey, multiSchema: boolean): string {
  if (!t.schema) return t.name;
  if (model.kind === "postgres" && !multiSchema && t.schema === model.schema) return t.name;
  return `${t.schema}.${t.name}`;
}

/** The table as the rest of the app addresses it (data tab, designer, DDL). */
export function tableRef(model: Pick<ErModel, "kind" | "database">, t: ErTableKey): TableRef {
  if (model.kind === "postgres") return { database: model.database, schema: t.schema, name: t.name };
  // MySQL tables of another database carry it as their schema.
  return { database: t.schema ?? model.database, schema: null, name: t.name };
}

/** Schemas present in the model: more than one means boxes and groups are labelled with them. */
export function schemasOf(model: ErModel): string[] {
  return [...new Set(model.tables.map((t) => t.schema ?? ""))].sort();
}

// ---- What a view shows ----------------------------------------------------------------------

export interface ErView {
  tables: ErTable[];
  relations: Relation[];
  /** Tables left out because they have no relation (when hidden). */
  hiddenIsolated: number;
  /** The centre table is not in the model (dropped or renamed). */
  missingFocus: boolean;
}

/** Relations drawn: the declared ones, the virtual ones, and the suggestions when asked for. */
export function relationsOf(model: ErModel, inferred: boolean, extra?: Extra): Relation[] {
  const virtual = extra?.virtual ?? [];
  const guessed = extra?.suggested ?? model.inferred;
  return [...model.relations, ...virtual, ...(inferred ? guessed : [])];
}

/** What the app adds to a model: virtual relations and the suggestions still open. */
export interface Extra {
  virtual: Relation[];
  suggested: Relation[];
}

// ---- Virtual relations --------------------------------------------------------------------------

type Link = Pick<Relation, "from" | "fromColumns" | "to" | "toColumns">;

/** `schema.table(a,b)>schema.table(x)`: the same link whatever its id (matches the backend). */
export function signature(r: Link): string {
  return `${tableId(r.from)}(${r.fromColumns.join(",")})>${tableId(r.to)}(${r.toColumns.join(",")})`;
}

/** Cardinality of a link, by the same rules as declared keys (src-tauri/src/er/relations.rs). */
export function cardinality(model: Pick<ErModel, "tables">, r: Link): { oneToOne: boolean; optional: boolean } {
  const t = model.tables.find((x) => tableId(x) === tableId(r.from));
  if (!t) return { oneToOne: false, optional: true };
  const cols = new Set(r.fromColumns);
  const same = (k: string[]) => k.length > 0 && k.every((c) => cols.has(c));
  const oneToOne = same(t.primaryKey) || t.uniques.some(same) || (r.fromColumns.length === 1 && !!t.columns.find((c) => c.name === r.fromColumns[0])?.unique);
  const optional = r.fromColumns.some((c) => t.columns.find((x) => x.name === c)?.nullable ?? true);
  return { oneToOne, optional };
}

/** Why a virtual relation cannot be drawn on this model (a table or column is gone), or null. */
export function staleReason(model: Pick<ErModel, "tables">, v: Link): string | null {
  for (const [k, cols] of [
    [v.from, v.fromColumns],
    [v.to, v.toColumns],
  ] as const) {
    const t = model.tables.find((x) => tableId(x) === tableId(k));
    if (!t) return tr("er.tableNoLongerExists", { k: tableId(k) });
    const missing = cols.filter((c) => !t.columns.some((x) => x.name === c));
    if (missing.length) return tr("er.hasNoColumn", { k: tableId(k), missing: missing.join(tr("common.listSep")) });
  }
  return null;
}

/** Virtual relations as diagram relations; the ones whose tables or columns are gone apart. */
export function virtualRelations(model: ErModel, set: VirtualSet | null): { relations: Relation[]; stale: { rel: VirtualRelation; reason: string }[] } {
  const relations: Relation[] = [];
  const stale: { rel: VirtualRelation; reason: string }[] = [];
  for (const v of set?.relations ?? []) {
    // A PostgreSQL schema view keeps only its own tables; links elsewhere are not stale.
    const reason = staleReason(model, v);
    if (reason) {
      const elsewhere = model.schema !== null && (v.from.schema !== model.schema || v.to.schema !== model.schema);
      if (!elsewhere) stale.push({ rel: v, reason });
      continue;
    }
    relations.push({
      id: v.id,
      name: "",
      from: v.from,
      fromColumns: v.fromColumns,
      to: v.to,
      toColumns: v.toColumns,
      onUpdate: "noAction",
      onDelete: "noAction",
      inferred: false,
      virtual: true,
      note: v.note,
      ...cardinality(model, v),
    });
  }
  return { relations, stale };
}

/**
 * Suggestions still open: the relations guessed from column names (src-tauri/src/er/infer.rs:
 * `user_id` → `users.id` …), minus those already added as virtual relations and those the user
 * dismissed. They count only once confirmed.
 */
export function suggestions(model: ErModel, set: VirtualSet | null): Relation[] {
  const taken = new Set((set?.relations ?? []).map(signature));
  const dismissed = new Set(set?.dismissed ?? []);
  return model.inferred.filter((r) => !taken.has(signature(r)) && !dismissed.has(signature(r)));
}

/** A suggestion (or any link) as a new virtual relation. */
export function toVirtual(r: Link, note = ""): VirtualRelation {
  return { id: "", from: { schema: r.from.schema, name: r.from.name }, fromColumns: [...r.fromColumns], to: { schema: r.to.schema, name: r.to.name }, toColumns: [...r.toColumns], note };
}

/**
 * Which way a link dragged from `a` to `b` points: the referenced side is the one whose column
 * is a key (primary or unique) when only one of them is; otherwise as dragged.
 */
export function linkDirection(model: Pick<ErModel, "tables">, a: { table: string; column: string }, b: { table: string; column: string }): "asDragged" | "swapped" {
  const isKey = (x: { table: string; column: string }) => {
    const t = model.tables.find((t) => tableId(t) === x.table);
    const c = t?.columns.find((c) => c.name === x.column);
    return !!c && (c.unique || (t!.primaryKey.length === 1 && t!.primaryKey[0] === c.name));
  };
  return isKey(a) && !isKey(b) ? "swapped" : "asDragged";
}

/** Tables at most `depth` relations away from `focus` (either direction). */
export function neighbourhood(relations: Relation[], focus: string, depth: number): Set<string> {
  const adj = new Map<string, string[]>();
  const link = (a: string, b: string) => {
    const l = adj.get(a);
    if (l) l.push(b);
    else adj.set(a, [b]);
  };
  for (const r of relations) {
    const a = tableId(r.from);
    const b = tableId(r.to);
    link(a, b);
    link(b, a);
  }
  const seen = new Set([focus]);
  let frontier = [focus];
  for (let d = 0; d < depth && frontier.length > 0; d++) {
    const next: string[] = [];
    for (const id of frontier) {
      for (const n of adj.get(id) ?? []) {
        if (!seen.has(n)) {
          seen.add(n);
          next.push(n);
        }
      }
    }
    frontier = next;
  }
  return seen;
}

/** The tables and relations a view draws. */
export function viewOf(model: ErModel, opts: ErOptions, focus: string | null, extra?: Extra): ErView {
  let relations = relationsOf(model, opts.inferred, extra);
  let tables = model.tables;
  let missingFocus = false;
  if (focus) {
    if (!tables.some((t) => tableId(t) === focus)) missingFocus = true;
    else {
      const keep = neighbourhood(relations, focus, Math.max(1, opts.depth));
      tables = tables.filter((t) => keep.has(tableId(t)));
    }
  }
  const present = new Set(tables.map(tableId));
  relations = relations.filter((r) => present.has(tableId(r.from)) && present.has(tableId(r.to)));
  let hiddenIsolated = 0;
  if (opts.hideIsolated) {
    const linked = new Set<string>();
    for (const r of relations) {
      linked.add(tableId(r.from));
      linked.add(tableId(r.to));
    }
    const before = tables.length;
    tables = tables.filter((t) => linked.has(tableId(t)) || tableId(t) === focus);
    hiddenIsolated = before - tables.length;
  }
  return { tables, relations, hiddenIsolated, missingFocus };
}

/** Columns in a relation drawn in this view (FK side and referenced side), by table id. */
export function relationColumns(relations: Relation[]): Map<string, Set<string>> {
  const out = new Map<string, Set<string>>();
  const add = (k: ErTableKey, cols: string[]) => {
    const id = tableId(k);
    let s = out.get(id);
    if (!s) out.set(id, (s = new Set()));
    for (const c of cols) s.add(c);
  };
  for (const r of relations) {
    add(r.from, r.fromColumns);
    add(r.to, r.toColumns);
  }
  return out;
}

/** Columns drawn in a box: all, the keys (PK, FK, unique, referenced), or none. */
export function shownColumns(t: ErTable, mode: ErMode, related: Set<string> | undefined): ErColumn[] {
  if (mode === "names") return [];
  if (mode === "all") return t.columns;
  return t.columns.filter((c) => c.pk || c.fk || c.unique || related?.has(c.name));
}

// ---- Box geometry -----------------------------------------------------------------------------

export const HEADER_H = 30;
export const ROW_H = 20;
export const BOX_PAD = 10;
export const BADGE_W = 26;
export const MIN_W = 150;
export const MAX_W = 360;
const NAME_TYPE_GAP = 16;

/** Approximate width of text in the system font (CJK counts as a full em). */
export function textWidth(s: string, px: number, bold = false): number {
  let w = 0;
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    w += c > 0x2e80 ? px : c === 0x20 ? px * 0.3 : (c >= 0x41 && c <= 0x5a) || c === 0x5f ? px * 0.66 : px * 0.56;
  }
  return w * (bold ? 1.06 : 1);
}

/** Width of text in the monospace font. */
export function monoWidth(s: string, px: number): number {
  let w = 0;
  for (let i = 0; i < s.length; i++) w += s.charCodeAt(i) > 0x2e80 ? px : px * 0.61;
  return w;
}

/** Cuts `s` to fit `max` px (with …). */
export function fitWidth(s: string, max: number, measure: (s: string) => number): string {
  if (measure(s) <= max) return s;
  let lo = 0;
  let hi = s.length;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (measure(`${s.slice(0, mid)}…`) <= max) lo = mid;
    else hi = mid - 1;
  }
  return `${s.slice(0, lo)}…`;
}

/** Type as drawn: shorter spellings of the long PostgreSQL names. */
export function shortType(t: string): string {
  return t
    .replace(/\bcharacter varying\b/g, "varchar")
    .replace(/\btimestamp(\(\d+\))? with time zone\b/g, "timestamptz$1")
    .replace(/\btimestamp(\(\d+\))? without time zone\b/g, "timestamp$1")
    .replace(/\btime(\(\d+\))? with time zone\b/g, "timetz$1")
    .replace(/\btime(\(\d+\))? without time zone\b/g, "time$1")
    .replace(/\bdouble precision\b/g, "float8")
    .replace(/\bcharacter\b/g, "char");
}

export interface BoxSize {
  w: number;
  h: number;
}

export function boxSize(label: string, columns: ErColumn[]): BoxSize {
  let w = BOX_PAD * 2 + 18 + textWidth(label, 12.5, true);
  for (const c of columns) {
    // NOT NULL columns get a `*` after the name.
    const star = c.nullable ? 0 : 8;
    w = Math.max(w, BOX_PAD * 2 + BADGE_W + textWidth(c.name, 12) + star + NAME_TYPE_GAP + monoWidth(shortType(c.dataType), 10.5));
  }
  return { w: Math.round(Math.min(MAX_W, Math.max(MIN_W, w))), h: HEADER_H + (columns.length ? columns.length * ROW_H + 6 : 0) };
}

// ---- Wording ----------------------------------------------------------------------------------

export const ACTION_LABELS: Record<FkAction, string> = {
  noAction: "NO ACTION",
  restrict: "RESTRICT",
  cascade: "CASCADE",
  setNull: "SET NULL",
  setDefault: "SET DEFAULT",
};

/** 一对多 / 一对一, and whether each referencing row must have its referenced row. */
export function cardinalityText(r: Pick<Relation, "oneToOne" | "optional">): string {
  return tr("er.cardinalityWithNote", { cardinality: r.oneToOne ? tr("er.oneOne") : tr("er.oneMany"), nullNote: r.optional ? tr("er.optionalForeignKeyColumnNULL") : tr("er.requiredForeignKeyColumnCant") });
}

export function relationTitle(r: Relation, label: (k: ErTableKey) => string): string {
  const pairs = r.fromColumns.map((c, i) => `${label(r.from)}.${c} → ${label(r.to)}.${r.toColumns[i] ?? "?"}`);
  return pairs.join("\n");
}

// ---- Mermaid ----------------------------------------------------------------------------------

/** Mermaid identifiers: letters, digits, `_` and `-`; never starting with a digit. */
function mermaidId(s: string): string {
  let id = s.replace(/[^A-Za-z0-9_-]/g, "_");
  if (!/^[A-Za-z_]/.test(id) || !/[A-Za-z0-9]/.test(id)) id = `t_${id}`;
  return id;
}

function mermaidText(s: string): string {
  return s.replace(/"/g, "'").replace(/[\r\n]+/g, " ").trim();
}

function mermaidType(t: string): string {
  if (!t.trim()) return "any";
  // Mermaid types allow letters, digits, _ - ( ) [ ]: "DECIMAL(12, 2)" becomes "DECIMAL(12_2)".
  let s = shortType(t).trim().replace(/[^A-Za-z0-9_()[\]-]+/g, "_");
  if (!/^[A-Za-z]/.test(s)) s = `t_${s}`;
  return s;
}

/**
 * The diagram as a Mermaid `erDiagram`: one entity per table (columns as drawn in `mode`,
 * every column when `mode` is "names"), one relationship per relation. Crow's feet: the
 * referenced side is `||` (NOT NULL key) or `|o` (nullable key); the referencing side `o{`
 * (one-to-many) or `o|` (one-to-one). Guessed relations are dashed (`..`) and labelled 推断.
 */
export function mermaid(view: Pick<ErView, "tables" | "relations">, opts: { mode: ErMode; label: (t: ErTableKey) => string; title?: string }): string {
  const ids = new Map<string, string>();
  const used = new Set<string>();
  for (const t of view.tables) {
    const base = mermaidId(opts.label(t));
    let id = base;
    for (let n = 2; used.has(id.toLowerCase()); n++) id = `${base}_${n}`;
    used.add(id.toLowerCase());
    ids.set(tableId(t), id);
  }
  const related = relationColumns(view.relations);
  const lines: string[] = [];
  if (opts.title) lines.push(`%% ${mermaidText(opts.title)}`);
  lines.push("erDiagram");
  for (const t of view.tables) {
    const id = ids.get(tableId(t))!;
    const label = opts.label(t);
    const head = id === label ? id : `${id}["${mermaidText(label)}"]`;
    const cols = shownColumns(t, opts.mode === "names" ? "all" : opts.mode, related.get(tableId(t)));
    if (cols.length === 0) {
      lines.push(`    ${head} {`, "    }");
      continue;
    }
    lines.push(`    ${head} {`);
    for (const c of cols) {
      const keys = [c.pk && "PK", (c.fk || view.relations.some((r) => (r.inferred || r.virtual) && tableId(r.from) === tableId(t) && r.fromColumns.includes(c.name))) && "FK", c.unique && !c.pk && "UK"].filter(Boolean);
      const name = mermaidId(c.name);
      const notes = [name !== c.name ? c.name : null, c.comment ? mermaidText(c.comment) : null].filter(Boolean).join(" · ");
      lines.push(`        ${mermaidType(c.dataType)} ${name}${keys.length ? ` ${keys.join(", ")}` : ""}${notes ? ` "${mermaidText(notes)}"` : ""}`);
    }
    lines.push("    }");
  }
  for (const r of view.relations) {
    const parent = ids.get(tableId(r.to));
    const child = ids.get(tableId(r.from));
    if (!parent || !child) continue;
    const left = r.optional ? "|o" : "||";
    const right = r.oneToOne ? "o|" : "o{";
    const line = r.inferred || r.virtual ? ".." : "--";
    const label = r.inferred
      ? tr("er.inferredFromcolumns", { fromColumns: r.fromColumns.join(", ") })
      : r.virtual
        ? tr("er.virtual", { note: r.note || r.fromColumns.join(", ") })
        : r.name || r.fromColumns.join(", ");
    lines.push(`    ${parent} ${left}${line}${right} ${child} : "${mermaidText(label)}"`);
  }
  return `${lines.join("\n")}\n`;
}
