// Data comparison: types of the backend's results, its commands, and the pure helpers the
// view uses (remembered choices, the rows of the diff grid, totals).
import { invoke } from "@/lib/invoke";

import { backed, toDbError } from "./api";
import type { Side } from "./schemaDiff";
import type { Progress } from "./transfer";
import type { Cell, DbError, DbKind, ValueKind } from "./types";
import { formatCount } from "./utils";
import { tr } from "@/i18n";

export type { Side, Progress };

export interface NotCompared {
  column: string;
  reason: string;
}

/** How the rows of a table are matched: its primary key or a NOT NULL unique key, key columns
 * picked by hand, or the whole row (no key: equal rows are the same row, repeats counted). */
export type MatchBy = "key" | "manual" | "row";

/** A source column paired with a target column of another name. */
export interface ColumnPair {
  source: string;
  target: string;
}

/** A table both sides have (or one side only), as the picker lists it. */
export interface TableInfo {
  name: string;
  /** The target table when it was paired by hand (another name). */
  target: string | null;
  /** `null`: can be compared. */
  reason: string | null;
  key: string[];
  matchBy: MatchBy | null;
  /** "主键", "唯一索引 x", "手动选的键 (a, b)", "整行". */
  matchText: string;
  /** Rows are matched by the primary key. */
  primaryKey: boolean;
  /** Columns both sides have (source names): what a key can be picked from. */
  keyChoices: string[];
  sourceColumns: string[];
  targetColumns: string[];
  columnPairs: ColumnPair[];
  /** Columns that can be ignored. */
  columns: string[];
  notCompared: NotCompared[];
  notes: string[];
  estRows: number;
  onlyIn: "source" | "target" | null;
}

export interface TableOptions {
  name: string;
  /** Target table of another name (paired by hand). */
  target?: string | null;
  /** Columns paired by hand. */
  columns?: ColumnPair[];
  /** Key columns picked by hand (tables without a key). */
  key?: string[];
  ignore: string[];
  filter: string | null;
}

export interface DataOptions {
  tables: TableOptions[];
  trimTrailing: boolean;
}

export interface Counts {
  onlySource: number;
  onlyTarget: number;
  different: number;
  same: number;
  sourceRows: number;
  targetRows: number;
}

export type Role = "key" | "compared" | "extra";

export interface ColumnInfo {
  name: string;
  kind: ValueKind;
  role: Role;
}

export interface TableResult {
  name: string;
  status: "done" | "error" | "cancelled" | "pending";
  counts: Counts;
  error: DbError | null;
  elapsedMs: number;
  columns: ColumnInfo[];
  keyN: number;
  target: string | null;
  matchBy: MatchBy;
  matchText: string;
  notCompared: NotCompared[];
  notes: string[];
  filter: string | null;
}

export interface DataDiffResult {
  id: string;
  kind: DbKind;
  tables: TableResult[];
  skipped: { name: string; reason: string }[];
  elapsedMs: number;
  cancelled: boolean;
}

/** Kinds of differing rows (the store's numbers). */
export const ONLY_SOURCE = 0;
export const ONLY_TARGET = 1;
export const DIFFERENT = 2;
export type RowKind = 0 | 1 | 2;

export const KIND_INFO: Record<RowKind, { label: string; op: string; short: string }> = {
  0: { get label() { return tr("dataDiff.onlySource"); }, get op() { return tr("library.insert"); }, get short() { return tr("dataDiff.source"); } },
  1: { get label() { return tr("dataDiff.onlyTarget"); }, get op() { return tr("users.deleteVerb"); }, get short() { return tr("dataDiff.target"); } },
  2: { get label() { return tr("dataDiff.different"); }, get op() { return tr("dataDiff.update"); }, get short() { return tr("dataDiff.different"); } },
};

export interface RowOut {
  seq: number;
  kind: RowKind;
  picked: boolean;
  src: Cell[] | null;
  tgt: Cell[] | null;
  /** Differing columns (indexes into the table's columns). */
  cols: number[];
}

export interface RowsPage {
  total: number;
  offset: number;
  rows: RowOut[];
}

export interface Picked {
  insert: number;
  update: number;
  delete: number;
}

export interface TablePicks {
  name: string;
  on: boolean;
  /** Default pick per kind: insert, delete, update. */
  kinds: [boolean, boolean, boolean];
  picked: Picked;
}

export type PickOp = { op: "table"; on: boolean } | { op: "kind"; kind: RowKind; on: boolean } | { op: "rows"; seqs: number[]; on: boolean };

export interface ScriptInfo {
  preview: string;
  truncated: boolean;
  bytes: number;
  statements: number;
  path: string;
  picked: Picked;
  tables: [string, Picked][];
  notes: string[];
  warnings: string[];
  nonTransactional: string[];
}

export interface Failure {
  table: string;
  statement: string;
  key: string;
}

export interface ApplyOutcome {
  ok: boolean;
  cancelled: boolean;
  rolledBack: boolean;
  inserted: number;
  updated: number;
  deleted: number;
  statements: number;
  elapsedMs: number;
  error: DbError | null;
  failure: Failure | null;
}

export interface SyncOutcome {
  outcome: ApplyOutcome;
  after: DataDiffResult | null;
  afterError: string | null;
}

async function call<T>(cmd: string, args: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toDbError(e);
  }
}

export const dataApi = {
  tables: (source: Side, target: Side, tables: TableOptions[] = []) =>
    call<{ kind: DbKind; tables: TableInfo[] }>("data_diff_tables", { source, target, tables }),
  compare: (source: Side, target: Side, options: DataOptions, runId: string) =>
    call<DataDiffResult>("data_diff_compare", { source, target, options, runId }),
  cancel: (runId: string) => call<boolean>("data_diff_cancel", { runId }),
  close: (id: string) => call<void>("data_diff_close", { id }),
  rows: (id: string, table: string, kinds: RowKind[], offset: number, limit: number) =>
    call<RowsPage>("data_diff_rows", { id, table, kinds, offset, limit }),
  pick: (id: string, table: string | null = null, op: PickOp | null = null) => call<TablePicks[]>("data_diff_pick", { id, table, op }),
  script: (id: string) => call<ScriptInfo>("data_diff_script", { id }),
  scriptSave: (id: string, path: string) => call<void>("data_diff_script_save", { id, path }),
  scriptText: (id: string) => call<string>("data_diff_script_text", { id }),
  /** Whether either connection leads elsewhere than when it was compared. */
  moved: (id: string) => call<boolean>("data_diff_moved", { id }),
  confirmName: (target: Side) => call<string | null>("data_diff_confirm_name", { target }),
  apply: (id: string, confirm: string | null, runId: string) => backed((backup) => call<SyncOutcome>("data_diff_apply", { id, confirm, runId, backup })),
  prefsGet: (key: string | null) => call<SavedPrefs | null>("data_diff_prefs_get", { key }),
  prefsSave: (key: string, value: SavedPrefs) => call<void>("data_diff_prefs_save", { key, value }),
};

// ---- Remembered choices ---------------------------------------------------------------------------

/** What is remembered per source → target pair. */
export interface SavedPrefs {
  source: Side;
  target: Side;
  /** Tables left unchecked (new tables are checked). */
  unchecked: string[];
  /** Per-table settings that differ from the default. */
  tables: TableOptions[];
  trimTrailing: boolean;
}

/** Per-table settings the user changed. */
export interface TableChoice {
  checked: boolean;
  ignore: string[];
  filter: string;
}

export function defaultChoice(): TableChoice {
  return { checked: true, ignore: [], filter: "" };
}

/** How a source table is paired by hand: another target table, columns of other names, key
 * columns for a table without a key. Kept per source → target pair until cleared. */
export interface Pairing {
  target: string | null;
  columns: ColumnPair[];
  key: string[];
}

export type Pairings = Record<string, Pairing>;

function isEmptyPairing(p: Pairing): boolean {
  return !p.target && p.columns.length === 0 && p.key.length === 0;
}

/** The pairings remembered for a pair of sides. */
export function restorePairings(saved: SavedPrefs | null): Pairings {
  const out: Pairings = {};
  for (const t of saved?.tables ?? []) {
    const p = { target: t.target ?? null, columns: t.columns ?? [], key: t.key ?? [] };
    if (!isEmptyPairing(p)) out[t.name] = p;
  }
  return out;
}

/** Changes one table's pairing (an empty one is dropped). */
export function setPairing(all: Pairings, name: string, f: (p: Pairing) => Pairing): Pairings {
  const next = f(all[name] ?? { target: null, columns: [], key: [] });
  const out = { ...all };
  if (isEmptyPairing(next)) delete out[name];
  else out[name] = next;
  return out;
}

/** Pairs a source column with a target column (`null`: by name again). A target column is
 * paired with one source column only. */
export function pairColumn(p: Pairing, source: string, target: string | null): Pairing {
  const columns = p.columns.filter((c) => c.source !== source && c.target !== target);
  return { ...p, columns: target ? [...columns, { source, target }] : columns };
}

/** The fields of a table's options a pairing sets (none when there is none). */
function pairingFields(p: Pairing | undefined): Pick<TableOptions, "target" | "columns" | "key"> {
  if (!p) return {};
  return {
    ...(p.target ? { target: p.target } : {}),
    ...(p.columns.length ? { columns: p.columns } : {}),
    ...(p.key.length ? { key: p.key } : {}),
  };
}

/** What to send to list the tables: the pairings only. */
export function pairingOptions(pairings: Pairings): TableOptions[] {
  return Object.entries(pairings).map(([name, p]) => ({ name, target: p.target, columns: p.columns, key: p.key, ignore: [], filter: null }));
}

/** Target tables that a source-only table can be paired with: those only in the target and
 * not paired with another table yet. */
export function pairableTargets(tables: TableInfo[]): string[] {
  return tables.filter((t) => t.onlyIn === "target").map((t) => t.name);
}

/** Source columns whose target column can be picked by hand: those without a column of the
 * same name in the target, and those already paired by hand. With the target columns left to
 * pick from for each. */
export function columnChoices(info: TableInfo): { source: string; paired: string | null; options: string[] }[] {
  const lower = (s: string) => s.toLowerCase();
  const tgt = new Set(info.targetColumns.map(lower));
  const src = new Set(info.sourceColumns.map(lower));
  // Target columns no source column has by name.
  const free = info.targetColumns.filter((c) => !src.has(lower(c)));
  return info.sourceColumns
    .filter((c) => !tgt.has(lower(c)) || info.columnPairs.some((p) => p.source === c))
    .map((c) => {
      const paired = info.columnPairs.find((p) => p.source === c)?.target ?? null;
      const used = new Set(info.columnPairs.filter((p) => p.source !== c).map((p) => p.target));
      return { source: c, paired, options: free.filter((t) => !used.has(t)) };
    });
}

/** The choices for the listed tables: remembered ones where there are any, else checked. */
export function restoreChoices(tables: TableInfo[], saved: SavedPrefs | null, only: string[] | null = null): Record<string, TableChoice> {
  const out: Record<string, TableChoice> = {};
  for (const t of tables) {
    if (t.reason !== null) continue;
    const s = saved?.tables.find((x) => x.name === t.name);
    const checked = only ? only.includes(t.name) : !saved?.unchecked.includes(t.name);
    out[t.name] = {
      checked,
      // Columns that are gone are dropped.
      ignore: (s?.ignore ?? []).filter((c) => t.columns.includes(c)),
      filter: s?.filter ?? "",
    };
  }
  return out;
}

/** What to send for the checked tables. */
export function buildOptions(choices: Record<string, TableChoice>, trimTrailing: boolean, pairings: Pairings = {}): DataOptions {
  return {
    tables: Object.entries(choices)
      .filter(([, c]) => c.checked)
      .map(([name, c]) => ({ name, ...pairingFields(pairings[name]), ignore: c.ignore, filter: c.filter.trim() || null })),
    trimTrailing,
  };
}

/** What to remember (keeps settings of tables not listed this time; pairings are all here). */
export function toPrefs(
  source: Side,
  target: Side,
  choices: Record<string, TableChoice>,
  trimTrailing: boolean,
  old: SavedPrefs | null,
  pairings: Pairings = {},
): SavedPrefs {
  const listed = new Set([...Object.keys(choices), ...Object.keys(pairings)]);
  // Settings of tables not listed now (their pairing was cleared, or they are gone for now).
  const keep = (old?.tables ?? []).filter((t) => !listed.has(t.name)).map((t) => ({ name: t.name, ignore: t.ignore, filter: t.filter }));
  const tables = [...listed]
    .map((name) => {
      const c = choices[name];
      const p = pairings[name];
      const oldT = old?.tables.find((t) => t.name === name);
      const ignore = c ? c.ignore : (oldT?.ignore ?? []);
      const filter = c ? c.filter.trim() || null : (oldT?.filter ?? null);
      return { name, ...pairingFields(p), ignore, filter };
    })
    .filter((t) => t.ignore.length > 0 || t.filter || t.target || t.columns || t.key);
  const unchecked = [
    ...(old?.unchecked ?? []).filter((n) => !listed.has(n)),
    ...Object.entries(choices)
      .filter(([, c]) => !c.checked)
      .map(([n]) => n),
  ];
  return { source, target, unchecked, tables: [...keep, ...tables], trimTrailing };
}

// ---- The diff grid --------------------------------------------------------------------------------

/** One line of the grid: a differing row shows its source and target lines one under the other. */
export interface GridLine {
  row: RowOut;
  /** Which side's values this line shows. */
  side: "src" | "tgt";
  /** First line of its row (the checkbox and the kind are shown there). */
  first: boolean;
}

export function gridLines(rows: RowOut[]): GridLine[] {
  const out: GridLine[] = [];
  for (const row of rows) {
    if (row.kind === DIFFERENT) {
      out.push({ row, side: "src", first: true }, { row, side: "tgt", first: false });
    } else {
      out.push({ row, side: row.kind === ONLY_SOURCE ? "src" : "tgt", first: true });
    }
  }
  return out;
}

export function totals(picks: TablePicks[]): Picked {
  const t = { insert: 0, update: 0, delete: 0 };
  for (const p of picks) {
    t.insert += p.picked.insert;
    t.update += p.picked.update;
    t.delete += p.picked.delete;
  }
  return t;
}

export function pickedText(p: Picked): string {
  return tr("dataDiff.insertUpdateDelete", { insert: formatCount(p.insert), update: formatCount(p.update), delete: formatCount(p.delete) });
}

export function diffCount(c: Counts): number {
  return c.onlySource + c.onlyTarget + c.different;
}

/** Tables with differences first (most first), then the rest by name. */
export function sortTables(tables: TableResult[]): TableResult[] {
  const rank = (t: TableResult) => (t.status === "error" ? 0 : diffCount(t.counts) > 0 ? 1 : t.status === "done" ? 2 : 3);
  return [...tables].sort((a, b) => rank(a) - rank(b) || diffCount(b.counts) - diffCount(a.counts) || a.name.localeCompare(b.name));
}

export function newRunId(): string {
  return `dd-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
}
