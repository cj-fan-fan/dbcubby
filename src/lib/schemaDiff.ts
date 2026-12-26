// Structure comparison: types of the backend's results, its commands, and the pure helpers
// the view uses (grouping, default selection, the side-by-side line diff).
import { invoke } from "@/lib/invoke";

import { backed, toDbError } from "./api";
import type { CheckResult, ApplyStep } from "./design";
import type { DbError, DbKind } from "./types";
import { tr } from "@/i18n";
import { basename } from "@/lib/utils";

export interface Side {
  /** Live: the connection. Snapshot: the connection it was taken from. `.sql` file: "". */
  connId: string;
  database: string;
  /** PostgreSQL schema; `null` for MySQL and SQLite. `.sql` file: the schema to read (`null`: the other side's). */
  schema: string | null;
  /** A saved structure snapshot (its id) instead of the live database. */
  snapshot?: string | null;
  /** A `.sql` file run in a throwaway database; `runner` = the connection whose server runs it (`null`: SQLite in memory). */
  sqlFile?: { path: string; runner: string | null } | null;
}

/** A database to read and to run a script against (not a snapshot or a file). */
export function isLive(s: Side | null | undefined): boolean {
  return !!s && !s.snapshot && !s.sqlFile;
}

export function fileName(path: string): string {
  return basename(path) || path;
}

export interface DiffOptions {
  tables: boolean;
  views: boolean;
  sequences: boolean;
  enums: boolean;
  routines: boolean;
  ignoreColumnOrder: boolean;
  ignoreComments: boolean;
  ignoreCharset: boolean;
  include: string[];
  exclude: string[];
}

export const DEFAULT_OPTIONS: DiffOptions = {
  tables: true,
  views: true,
  sequences: true,
  enums: true,
  routines: true,
  ignoreColumnOrder: true,
  ignoreComments: false,
  ignoreCharset: false,
  include: [],
  exclude: [],
};

export type ObjectKind = "table" | "view" | "sequence" | "enum" | "function" | "procedure" | "trigger";
export type Status = "onlySource" | "onlyTarget" | "different" | "same";

export interface ObjectDiff {
  key: string;
  kind: ObjectKind;
  name: string;
  status: Status;
  changes: { text: string; danger: boolean }[];
  notes: string[];
  nameOnly: { what: string; source: string; target: string }[];
  droppedColumns: string[];
  addedColumns: string[];
  renameHints: { from: string; to: string }[];
  sourceDdl: string | null;
  targetDdl: string | null;
  syncable: boolean;
}

export interface SideInfo {
  database: string;
  schema: string | null;
  serverVersion: string;
  readMs: number;
  tables: number;
  notes: string[];
}

export interface DiffResult {
  id: string;
  kind: DbKind;
  objects: ObjectDiff[];
  source: SideInfo;
  target: SideInfo;
  elapsedMs: number;
  compareMs: number;
}

export interface ColumnRename {
  table: string;
  /** Target column (old name). */
  from: string;
  /** Source column (new name). */
  to: string;
}

export interface Selection {
  objects: string[];
  renames: ColumnRename[];
  /** Tables whose same-definition indexes / constraints take the source's names. */
  renameNames: string[];
}

export interface ScriptLine {
  sql: string;
  kind: "ddl" | "control" | "step";
  danger: string | null;
  note: string | null;
  object: string | null;
  phase: number | null;
}

export interface Script {
  lines: ScriptLine[];
  text: string;
  errors: string[];
  notes: string[];
  checks: { table: string; object: string; results: CheckResult[] }[];
  dangerous: boolean;
  statements: number;
  mode: "transaction" | "stepwise";
}

export interface SyncOutcome {
  script: Script;
  outcome: { ok: boolean; steps: ApplyStep[]; error: DbError | null; rolledBack: boolean; elapsedMs: number };
  /** Saved automatically before running (setting on). */
  snapshot: { id: string; createdAt: number } | null;
  snapshotError: string | null;
  after: DiffResult | null;
  afterError: string | null;
}

export const phases = () => [tr("schemaDiff.dropViews"), tr("schemaDiff.dropForeignKeys"), tr("schemaDiff.enumTypesSequences"), tr("schemaDiff.createAlterDropTables"), tr("schemaDiff.createIndexes"), tr("schemaDiff.addForeignKeys"), tr("schemaDiff.createViews"), tr("schemaDiff.dropEnumTypesSequences")];

async function call<T>(cmd: string, args: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toDbError(e);
  }
}

export const diffApi = {
  compare: (source: Side, target: Side, options: DiffOptions, renames: ColumnRename[] = [], runId: string | null = null) =>
    call<DiffResult>("schema_diff_compare", { source, target, options, renames, runId }),
  /** Stops a comparison that is running a `.sql` file. */
  cancel: (runId: string) => call<boolean>("schema_diff_cancel", { runId }),
  refresh: (id: string, options: DiffOptions, renames: ColumnRename[]) =>
    call<DiffResult>("schema_diff_refresh", { id, options, renames }),
  script: (id: string, selection: Selection) => call<Script>("schema_diff_script", { id, selection }),
  /** Whether either connection leads elsewhere than when it was compared. */
  moved: (id: string) => call<boolean>("schema_diff_moved", { id }),
  confirmName: (target: Side) => call<string | null>("schema_diff_confirm_name", { target }),
  apply: (id: string, selection: Selection, confirm: string | null) =>
    backed((backup) => call<SyncOutcome>("schema_diff_apply", { request: { id, selection, confirm }, backup })),
  prefsGet: (key: string | null) => call<SavedPrefs | null>("schema_diff_prefs_get", { key }),
  prefsSave: (key: string, value: SavedPrefs) => call<void>("schema_diff_prefs_save", { key, value }),
};

/** What is remembered per source → target pair. */
export interface SavedPrefs {
  source: Side;
  target: Side;
  options: DiffOptions;
}

export function prefsKey(source: Side, target: Side): string {
  const s = (x: Side) =>
    x.snapshot ? `snapshot|${x.snapshot}` : x.sqlFile ? `sql|${x.sqlFile.path}|${x.sqlFile.runner ?? ""}` : [x.connId, x.database, x.schema ?? ""].join("|");
  return `${s(source)}→${s(target)}`;
}

export const KIND_LABELS: Record<ObjectKind, string> = {
  get table() { return tr("common.table"); },
  get view() { return tr("users.view"); },
  get sequence() { return tr("users.sequence"); },
  get enum() { return tr("schemaDiff.enumType"); },
  get function() { return tr("users.function"); },
  get procedure() { return tr("users.procedure"); },
  get trigger() { return tr("schemaDiff.trigger"); },
};

export const GROUPS: { status: Status; label: string; hint: string }[] = [
  { status: "onlySource", get label() { return tr("dataDiff.onlySource"); }, get hint() { return tr("schemaDiff.createdWhenSyncing"); } },
  { status: "onlyTarget", get label() { return tr("dataDiff.onlyTarget"); }, get hint() { return tr("schemaDiff.droppedWhenSyncingUncheckedDefault"); } },
  { status: "different", get label() { return tr("schemaDiff.different"); }, get hint() { return tr("schemaDiff.changedWhenSyncing"); } },
  { status: "same", get label() { return tr("dataDiff.same"); }, hint: "" },
];

export function matches(o: ObjectDiff, query: string): boolean {
  const q = query.trim().toLowerCase();
  return !q || o.name.toLowerCase().includes(q) || KIND_LABELS[o.kind].includes(q);
}

/** Objects by status (search applied), in the order of [`GROUPS`]. */
export function groupObjects(objects: ObjectDiff[], query: string): Record<Status, ObjectDiff[]> {
  const out: Record<Status, ObjectDiff[]> = { onlySource: [], onlyTarget: [], different: [], same: [] };
  for (const o of objects) if (matches(o, query)) out[o.status].push(o);
  return out;
}

/** Checked at first: everything that would change, except what only the target has. */
export function defaultSelection(objects: ObjectDiff[]): string[] {
  return objects.filter((o) => o.syncable && (o.status === "onlySource" || o.status === "different")).map((o) => o.key);
}

/** `连接 · 库.schema`; a snapshot: `快照「名字」`; a file: `文件 x.sql`. `snapshotName`: the snapshot's shown name. */
export function sideLabel(connName: string, side: Side, snapshotName?: string): string {
  if (side.sqlFile) return tr("schemaDiff.file", { path: fileName(side.sqlFile.path) });
  if (side.snapshot) return tr("schemaDiff.snapshotSnapshotname", { snapshotName: snapshotName ?? tr("schemaDiff.deletedSnapshot") });
  return `${connName} · ${side.database}${side.schema ? `.${side.schema}` : ""}`;
}

export function sameSide(a: Side | null, b: Side | null): boolean {
  if (!a || !b) return false;
  if (a.snapshot || b.snapshot) return a.snapshot === b.snapshot;
  if (a.sqlFile || b.sqlFile) return !!a.sqlFile && !!b.sqlFile && a.sqlFile.path === b.sqlFile.path && a.sqlFile.runner === b.sqlFile.runner && (a.schema ?? null) === (b.schema ?? null);
  return a.connId === b.connId && a.database === b.database && (a.schema ?? null) === (b.schema ?? null);
}

// ---- Side-by-side line diff -----------------------------------------------------------------

export interface DiffRow {
  left: string | null;
  right: string | null;
  /** `same`; `changed` (both sides, different); `removed` (left only); `added` (right only). */
  kind: "same" | "changed" | "removed" | "added";
}

/**
 * Aligns two texts line by line (longest common subsequence). Runs of removed and added lines
 * next to each other pair up as changed lines.
 */
export function lineDiff(a: string, b: string): DiffRow[] {
  const x = a ? a.split("\n") : [];
  const y = b ? b.split("\n") : [];
  const n = x.length;
  const m = y.length;
  // lcs[i][j]: common lines of x[i..] and y[j..].
  const lcs: Uint16Array[] = Array.from({ length: n + 1 }, () => new Uint16Array(m + 1));
  for (let i = n - 1; i >= 0; i--) {
    for (let j = m - 1; j >= 0; j--) {
      lcs[i][j] = x[i] === y[j] ? lcs[i + 1][j + 1] + 1 : Math.max(lcs[i + 1][j], lcs[i][j + 1]);
    }
  }
  const rows: DiffRow[] = [];
  let del: string[] = [];
  let add: string[] = [];
  const flush = () => {
    const k = Math.max(del.length, add.length);
    for (let i = 0; i < k; i++) {
      const l = del[i] ?? null;
      const r = add[i] ?? null;
      rows.push({ left: l, right: r, kind: l !== null && r !== null ? "changed" : l !== null ? "removed" : "added" });
    }
    del = [];
    add = [];
  };
  let i = 0;
  let j = 0;
  while (i < n || j < m) {
    if (i < n && j < m && x[i] === y[j]) {
      flush();
      rows.push({ left: x[i], right: y[j], kind: "same" });
      i++;
      j++;
    } else if (j >= m || (i < n && lcs[i + 1][j] >= lcs[i][j + 1])) {
      del.push(x[i++]);
    } else {
      add.push(y[j++]);
    }
  }
  flush();
  return rows;
}

/** Counts per status, for the summary line. */
export function counts(objects: ObjectDiff[]): Record<Status, number> {
  const out: Record<Status, number> = { onlySource: 0, onlyTarget: 0, different: 0, same: 0 };
  for (const o of objects) out[o.status]++;
  return out;
}

/** Splits `a, b*` into patterns. */
export function patterns(text: string): string[] {
  return text
    .split(/[,\uFF0C\s]+/)
    .map((s) => s.trim())
    .filter(Boolean);
}
