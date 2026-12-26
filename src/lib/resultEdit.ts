// Editing query results: what the grid needs from the backend's analysis (`ResultEditInfo`)
// and the loaded rows, building the save, and putting saved rows back. Pending edits use
// the table-edit model (`Edits`), one per table use ("source") of the result.
import {
  buildChanges,
  type ChangeRef,
  editCount,
  type Edits,
  hasEdits,
  keyId,
  NO_EDITS,
} from "./tableEdit";
import type {
  Cell,
  CellValue,
  EditColumn,
  GroupsOutcome,
  QueryResult,
  ResultEditInfo,
  SaveGroup,
  TableMeta,
  TableRef,
} from "./types";
import { tr } from "@/i18n";

/** One table use of a result, as the grid sees it. */
export interface GridSource {
  table: TableRef;
  meta: TableMeta | null;
  /** Why none of its columns can be edited (`null` = editable). */
  readOnly: string | null;
  /** Key of each loaded row (`null`: not found again, e.g. a NULL in the key). */
  keys: (CellValue[] | null)[];
  keyIds: (string | null)[];
}

/** Everything the editable grid needs to know about which cell belongs where. */
export interface EditModel {
  sources: GridSource[];
  /** Per result column: its source (`null` = not from a table). */
  colSource: (number | null)[];
  /** Per result column: the table column (`null` = none). */
  editCols: (EditColumn | null)[];
  /** Per result column: the name edits use (the table column's; the result's otherwise). */
  colNames: string[];
  /** Per result column: why it is read-only regardless of the row (`null` = editable). */
  colReadOnly: (string | null)[];
  /** Source new rows go to and rows are deleted from; `null` = rows cannot be added or deleted. */
  rowSource: number | null;
  /** One line for the toolbar when nothing can be edited. */
  readOnly: string | null;
}

export const tableId = (t: TableRef) => JSON.stringify([t.database, t.schema ?? null, t.name]);

const duplicate = () => tr("grid.duplicateRowReadOnly");

/**
 * The grid's view of a query result. A table whose key appears more than once among the
 * loaded rows (any of its uses) becomes read-only: one edit would show in several places.
 */
/** The model with nothing editable, for `reason`; pending changes and new rows still show. */
export function frozen(model: EditModel, reason: string): EditModel {
  return { ...model, readOnly: reason, colReadOnly: model.colReadOnly.map(() => reason) };
}

export function resultModel(info: ResultEditInfo, result: QueryResult): EditModel {
  const rows = result.rows;
  const sources: GridSource[] = info.sources.map((s) => {
    const names = s.meta?.key?.columns ?? [];
    const complete = !s.readOnly && s.key.length > 0 && s.key.length === names.length;
    const keys = rows.map((row) => {
      if (!complete) return null;
      const out: CellValue[] = [];
      for (const [n, p] of s.key.entries()) {
        const v = row[p];
        if (v === null || v === undefined || typeof v !== "string") return null;
        out.push({ column: names[n], value: v });
      }
      return out;
    });
    return {
      table: s.table,
      meta: s.meta,
      readOnly: s.readOnly ? s.readOnly.message + (s.readOnly.hint ? ` ${s.readOnly.hint}` : "") : null,
      keys,
      keyIds: keys.map((k) => (k ? keyId(k) : null)),
    };
  });

  // Duplicate keys, per table over all of its uses.
  const seen = new Map<string, Map<string, number>>();
  const duplicated = new Set<string>();
  sources.forEach((s) => {
    if (s.readOnly) return;
    const t = tableId(s.table);
    const ids = seen.get(t) ?? new Map<string, number>();
    seen.set(t, ids);
    for (const id of s.keyIds) {
      if (!id) continue;
      const n = (ids.get(id) ?? 0) + 1;
      ids.set(id, n);
      if (n > 1) duplicated.add(t);
    }
  });
  for (const s of sources) if (!s.readOnly && duplicated.has(tableId(s.table))) s.readOnly = duplicate();

  const editCols = info.columns.map((c) => {
    if (c.source === null || c.column === null) return null;
    return sources[c.source]?.meta?.columns.find((m) => m.name === c.column) ?? null;
  });
  const colReadOnly = info.columns.map((c, i) => {
    if (c.readOnly) return c.readOnly;
    if (c.source === null) return tr("grid.notTableReadOnly");
    const s = sources[c.source];
    if (s?.readOnly) return s.readOnly;
    if (!editCols[i]) return tr("grid.tableHasNoSuchColumn");
    return editCols[i]!.readOnly;
  });
  const colNames = result.columns.map((c, i) => editCols[i]?.name ?? c.name);
  const anyEditable = colReadOnly.some((r) => r === null);
  const rowSource = info.rows && sources.length === 1 && !sources[0].readOnly ? 0 : null;

  let readOnly: string | null = null;
  if (!anyEditable) {
    const dup = sources.some((s) => s.readOnly === duplicate());
    readOnly = info.readOnly ?? (dup ? tr("grid.sameRowAppearsMoreThan") : tr("grid.noEditableColumns"));
  }
  return { sources, colSource: info.columns.map((c) => c.source), editCols, colNames, colReadOnly, rowSource, readOnly };
}

/** "N 处改动" over all sources. */
export const editsCount = (edits: Edits[]) => edits.reduce((n, e) => n + editCount(e), 0);
export const anyEdits = (edits: Edits[]) => edits.some(hasEdits);
export const noEdits = (n: number): Edits[] => Array.from({ length: n }, () => NO_EDITS);

/** Where a change of a save came from: its source and its row. */
export interface GroupRef {
  source: number;
  refs: ChangeRef[];
}

/**
 * The save: one group per source with changes. An update's `old` holds every loaded column
 * of that table in the row (all must still hold what the user saw), not only the edited ones.
 */
export function buildGroups(model: EditModel, edits: Edits[], result: QueryResult): { groups: SaveGroup[]; refs: GroupRef[] } {
  const groups: SaveGroup[] = [];
  const refs: GroupRef[] = [];
  edits.forEach((e, s) => {
    if (!hasEdits(e)) return;
    const src = model.sources[s];
    const key = src?.meta?.key?.columns;
    if (!src || !key) return;
    const { changes, refs: r } = buildChanges(e);
    const rowOf = new Map<string, number>();
    src.keyIds.forEach((id, i) => id && !rowOf.has(id) && rowOf.set(id, i));
    const cols = model.colSource
      .map((cs, i) => ({ cs, i }))
      .filter(({ cs, i }) => cs === s && model.editCols[i] && !key.includes(model.colNames[i]));
    changes.forEach((c, n) => {
      if (c.op !== "update") return;
      const row = rowOf.get(r[n].id);
      if (row === undefined) return;
      const have = new Set(c.old.map((o) => o.column));
      for (const { i } of cols) {
        const name = model.colNames[i];
        const v = result.rows[row]?.[i];
        if (have.has(name) || v === undefined || (v !== null && typeof v !== "string")) continue;
        have.add(name);
        c.old.push({ column: name, value: v });
      }
    });
    groups.push({ table: src.table, key, changes });
    refs.push({ source: s, refs: r });
  });
  return { groups, refs };
}

/**
 * The result after a save: each saved row's cells of its table updated from what the
 * database now holds (other columns stay as loaded), deleted rows gone, new rows appended.
 * `complete` is false when some rows were not read back.
 */
export function applySavedGroups(
  result: QueryResult,
  model: EditModel,
  refs: GroupRef[],
  outcome: GroupsOutcome,
): { result: QueryResult; complete: boolean } {
  const rows = result.rows.map((r) => r.slice());
  const removed = new Set<number>();
  const added: Cell[][] = [];
  let complete = true;
  refs.forEach(({ source, refs: changeRefs }, g) => {
    const src = model.sources[source];
    const meta = src?.meta;
    if (!src || !meta) return;
    const index = new Map<string, number[]>();
    src.keyIds.forEach((id, i) => {
      if (id) index.set(id, [...(index.get(id) ?? []), i]);
    });
    const cols = model.colSource
      .map((cs, i) => ({ cs, i, from: meta.columns.findIndex((m) => m.name === model.colNames[i]) }))
      .filter(({ cs, from }) => cs === source && from >= 0);
    const reread = new Set<number>();
    for (const s of outcome.rows[g] ?? []) {
      const ref = changeRefs[s.change];
      if (!ref) continue;
      reread.add(s.change);
      if (ref.op === "insert") {
        const row: Cell[] = result.columns.map(() => null);
        for (const { i, from } of cols) row[i] = s.row[from] ?? null;
        added.push(row);
      } else if (ref.op === "update") {
        for (const r of index.get(ref.id) ?? []) for (const { i, from } of cols) rows[r][i] = s.row[from] ?? null;
      }
    }
    changeRefs.forEach((ref, i) => {
      if (ref.op === "delete") for (const r of index.get(ref.id) ?? []) removed.add(r);
      else if (!reread.has(i)) complete = false;
    });
  });
  return {
    result: { ...result, rows: [...rows.filter((_, i) => !removed.has(i)), ...added] },
    complete,
  };
}
