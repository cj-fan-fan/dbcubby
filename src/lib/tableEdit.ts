// Pending edits of a table tab: what the user changed in the grid and has not saved yet.
// Pure functions; the tab store keeps the state and its undo stack.
import type {
  Cell,
  CellValue,
  Change,
  ColumnMeta,
  DbKind,
  EditColumn,
  EditValue,
  QueryResult,
  SaveOutcome,
  TableMeta,
} from "./types";
import { tr } from "@/i18n";

/** Changes to one existing row, found again by its key. */
export interface RowEdit {
  /** The row's key as loaded (what the UPDATE's WHERE uses). */
  key: CellValue[];
  /** Values the edited columns had when the user first changed them (checked on save). */
  old: Record<string, Cell>;
  set: Record<string, EditValue>;
}

/** A row added in the grid. Columns left out get the database default. */
export interface NewRow {
  id: string;
  values: Record<string, EditValue>;
}

export interface Edits {
  /** By row id (`keyId`). */
  updates: Record<string, RowEdit>;
  inserts: NewRow[];
  /** Row id → key. */
  deletes: Record<string, CellValue[]>;
}

export const NO_EDITS: Edits = { updates: {}, inserts: [], deletes: {} };

/** Where a change sent to the backend came from (errors and saved rows point back here). */
export type ChangeRef = { op: "update" | "delete" | "insert"; id: string };

/** "N 处改动": edited cells, new rows and deleted rows. */
export function editCount(e: Edits): number {
  let n = e.inserts.length + Object.keys(e.deletes).length;
  for (const id in e.updates) if (!(id in e.deletes)) n += Object.keys(e.updates[id].set).length;
  return n;
}

export const hasEdits = (e: Edits) =>
  e.inserts.length > 0 || Object.keys(e.deletes).length > 0 || Object.keys(e.updates).length > 0;

// ---- Row keys -----------------------------------------------------------------------------

/** Stable id of a row key. */
export const keyId = (key: CellValue[]) => JSON.stringify(key.map((k) => k.value));

/** Positions of the key columns in a result; `null` when the table cannot be edited. */
export function keyPositions(meta: TableMeta | null, columns: ColumnMeta[]): number[] | null {
  const key = meta?.key;
  if (!key || meta.readOnly || key.kind === "rowid") return key?.kind === "rowid" && !meta?.readOnly ? [] : null;
  const pos = key.columns.map((name) => columns.findIndex((c) => c.name === name));
  return pos.every((p) => p >= 0) ? pos : null;
}

/** Key of each loaded row (`null`: cannot be found again, e.g. a NULL in the key). */
export function rowKeys(meta: TableMeta | null, result: QueryResult): (CellValue[] | null)[] {
  const pos = keyPositions(meta, result.columns);
  const key = meta?.key;
  if (!pos || !key) return result.rows.map(() => null);
  if (key.kind === "rowid") {
    return result.rows.map((_, i) => {
      const id = result.rowIds?.[i];
      return id == null ? null : [{ column: key.columns[0], value: id }];
    });
  }
  return result.rows.map((row) => {
    const out: CellValue[] = [];
    for (const [n, p] of pos.entries()) {
      const v = row[p];
      if (v === null || v === undefined) return null;
      out.push({ column: key.columns[n], value: v });
    }
    return out;
  });
}

// ---- Editing ------------------------------------------------------------------------------

/** The edit leaves the value as it was. */
export function sameValue(original: Cell | undefined, v: EditValue): boolean {
  if (v.kind === "null") return original === null;
  if (v.kind === "text") return typeof original === "string" && original === v.value;
  return false;
}

/** Sets a cell of a loaded row. Setting it back to what was loaded drops the edit. */
export function setExisting(e: Edits, key: CellValue[], column: string, loaded: Cell, value: EditValue): Edits {
  const id = keyId(key);
  if (id in e.deletes) return e;
  const cur = e.updates[id];
  const set = { ...cur?.set };
  const old = { ...cur?.old };
  const base = column in old ? old[column] : loaded;
  if (sameValue(base, value)) {
    delete set[column];
    delete old[column];
  } else {
    set[column] = value;
    old[column] = base;
  }
  const updates = { ...e.updates };
  if (Object.keys(set).length === 0) delete updates[id];
  else updates[id] = { key: cur?.key ?? key, old, set };
  return { ...e, updates };
}

/** Sets a cell of a new row; DEFAULT removes the column from the INSERT. */
export function setNew(e: Edits, rowId: string, column: string, value: EditValue): Edits {
  return {
    ...e,
    inserts: e.inserts.map((r) => {
      if (r.id !== rowId) return r;
      const values = { ...r.values };
      if (value.kind === "default") delete values[column];
      else values[column] = value;
      return { ...r, values };
    }),
  };
}

let newRowSeq = 0;

export function addRows(e: Edits, rows: Record<string, EditValue>[]): { edits: Edits; ids: string[] } {
  const added = rows.map((values) => ({ id: `new-${++newRowSeq}`, values }));
  return { edits: { ...e, inserts: [...e.inserts, ...added] }, ids: added.map((r) => r.id) };
}

/** Marks loaded rows deleted (their cell edits go with them; undo brings both back). */
export function deleteRows(e: Edits, keys: CellValue[][]): Edits {
  const deletes = { ...e.deletes };
  const updates = { ...e.updates };
  for (const key of keys) {
    const id = keyId(key);
    deletes[id] = updates[id]?.key ?? key;
    delete updates[id];
  }
  return { ...e, deletes, updates };
}

export function undeleteRows(e: Edits, keys: CellValue[][]): Edits {
  const deletes = { ...e.deletes };
  for (const key of keys) delete deletes[keyId(key)];
  return { ...e, deletes };
}

/** Drops every pending change of these existing rows: cell edits and deletion. */
export function revertRows(e: Edits, keys: CellValue[][]): Edits {
  const ids = keys.map(keyId).filter((id) => id in e.updates || id in e.deletes);
  if (ids.length === 0) return e;
  const updates = { ...e.updates };
  const deletes = { ...e.deletes };
  for (const id of ids) {
    delete updates[id];
    delete deletes[id];
  }
  return { ...e, updates, deletes };
}

export function removeNewRows(e: Edits, ids: string[]): Edits {
  const drop = new Set(ids);
  return { ...e, inserts: e.inserts.filter((r) => !drop.has(r.id)) };
}

// ---- Saving -------------------------------------------------------------------------------

/** The changes for `table_save` / `table_preview`, and where each came from. */
export function buildChanges(e: Edits): { changes: Change[]; refs: ChangeRef[] } {
  const changes: Change[] = [];
  const refs: ChangeRef[] = [];
  for (const [id, key] of Object.entries(e.deletes)) {
    changes.push({ op: "delete", key });
    refs.push({ op: "delete", id });
  }
  for (const [id, u] of Object.entries(e.updates)) {
    if (id in e.deletes) continue;
    const columns = Object.keys(u.set);
    if (columns.length === 0) continue;
    changes.push({
      op: "update",
      key: u.key,
      old: columns.map((column) => ({ column, value: u.old[column] ?? null })),
      set: columns.map((column) => ({ column, value: u.set[column] })),
    });
    refs.push({ op: "update", id });
  }
  for (const r of e.inserts) {
    changes.push({ op: "insert", set: Object.entries(r.values).map(([column, value]) => ({ column, value })) });
    refs.push({ op: "insert", id: r.id });
  }
  return { changes, refs };
}

/** Names the row a change came from, for error messages: `id = 4`, `新增的第 2 行`. */
export function describeRow(e: Edits, ref: ChangeRef): string {
  if (ref.op === "insert") {
    const at = e.inserts.findIndex((r) => r.id === ref.id);
    return at < 0 ? tr("grid.newRow") : tr("grid.newRowAt", { at: at + 1 });
  }
  const key = ref.op === "delete" ? e.deletes[ref.id] : e.updates[ref.id]?.key;
  const what = ref.op === "delete" ? tr("grid.rowDelete") : tr("grid.changedRow");
  if (!key) return what;
  const shown = key.map(({ column, value }) => {
    const text = value === null ? "NULL" : typeof value === "string" ? value : tr("grid.bytes", { len: value.blob.len });
    return `${column} = ${text.length > 40 ? `${text.slice(0, 40)}…` : text}`;
  });
  return tr("grid.whatWithShown", { what, shown: shown.join(", ") });
}

/**
 * The page after a save: updated rows replaced by what the database now holds, deleted rows
 * gone, new rows appended. `complete` is false when some rows were not read back (reload).
 */
export function applySaved(
  result: QueryResult,
  meta: TableMeta,
  keys: (CellValue[] | null)[],
  refs: ChangeRef[],
  outcome: SaveOutcome,
): { result: QueryResult; complete: boolean } {
  const index = new Map<string, number>();
  keys.forEach((k, i) => k && index.set(keyId(k), i));
  // Saved rows come in the table's column order; the page may differ.
  const from = result.columns.map((c) => meta.columns.findIndex((m) => m.name === c.name));
  const remap = (row: Cell[]) => from.map((i) => (i >= 0 ? (row[i] ?? null) : null));
  const rows = result.rows.slice();
  const rowIds = result.rowIds?.slice();
  const added: { row: Cell[]; rowId: string | null }[] = [];
  const reread = new Set<number>();
  for (const s of outcome.rows) {
    const ref = refs[s.change];
    if (!ref) continue;
    reread.add(s.change);
    if (ref.op === "insert") {
      added.push({ row: remap(s.row), rowId: s.rowId });
    } else if (ref.op === "update") {
      const i = index.get(ref.id);
      if (i === undefined) continue;
      rows[i] = remap(s.row);
      if (rowIds && s.rowId != null) rowIds[i] = s.rowId;
    }
  }
  const removed = new Set<number>();
  for (const ref of refs) {
    const i = ref.op === "delete" ? index.get(ref.id) : undefined;
    if (i !== undefined) removed.add(i);
  }
  const complete = refs.every((r, i) => r.op === "delete" || reread.has(i));
  const keep = (_: unknown, i: number) => !removed.has(i);
  return {
    result: {
      ...result,
      rows: [...rows.filter(keep), ...added.map((a) => a.row)],
      ...(rowIds ? { rowIds: [...rowIds.filter(keep), ...added.map((a) => a.rowId ?? "")] } : {}),
    },
    complete,
  };
}

// ---- Values -------------------------------------------------------------------------------

/** Text the editor starts with. */
export function editText(v: Cell | EditValue | undefined): string {
  if (v === undefined || v === null) return "";
  if (typeof v === "string") return v;
  if ("blob" in v) return "";
  return v.kind === "text" ? v.value : "";
}

const INTEGER = /^\s*[+-]?\d+\s*$/;
const DECIMAL = /^\s*[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?\s*$/;
const SPECIAL_NUMBER = /^\s*(NaN|[+-]?Infinity|[+-]?inf)\s*$/i;
const PG_BOOL = /^\s*(t|f|true|false|y|n|yes|no|on|off|1|0)\s*$/i;

/** Why `text` cannot go into the column (`null` = fine). The database has the last word. */
export function checkValue(col: EditColumn, text: string, dialect: DbKind): string | null {
  switch (col.editor) {
    case "integer":
      return INTEGER.test(text) ? null : tr("grid.enterWholeNumber");
    case "decimal":
    case "float":
      if (DECIMAL.test(text)) return null;
      if (dialect === "postgres" && SPECIAL_NUMBER.test(text)) return null;
      return tr("grid.enterNumber");
    case "bool":
      if (dialect === "postgres") return PG_BOOL.test(text) ? null : tr("grid.enterTrueFalse");
      return INTEGER.test(text) ? null : tr("grid.enter");
    case "bit":
      return /^\s*([01]+|b'[01]*'|\d+)\s*$/i.test(text) ? null : tr("grid.enterBitsLike101Decimal");
    case "json":
      try {
        JSON.parse(text);
        return null;
      } catch (e) {
        return tr("grid.invalidJSON", { message: (e as Error).message });
      }
    case "enum":
      return !col.values || col.values.includes(text) ? null : tr("grid.only", { values: col.values.join(tr("common.listSep")) });
    case "set": {
      if (!col.values || text === "") return null;
      const bad = text.split(",").filter((m) => !col.values!.includes(m));
      return bad.length === 0 ? null : tr("grid.notAllowedValue", { bad: bad.join(tr("common.listSep")) });
    }
    default:
      return null;
  }
}

/** Format hint for date / time columns (shown under the editor). */
export function temporalHint(col: EditColumn, dialect: DbKind): string | null {
  switch (col.editor) {
    case "date":
      return "YYYY-MM-DD";
    case "time":
      return "HH:MM:SS";
    case "dateTime":
      return "YYYY-MM-DD HH:MM:SS";
    case "dateTimeTz":
      return dialect === "postgres" ? tr("grid.yyyyMMDDHHMM") : "YYYY-MM-DD HH:MM:SS";
    default:
      return null;
  }
}

/** Looks like the format the hint asks for (only a hint: servers accept more). */
export function looksTemporal(col: EditColumn, text: string): boolean {
  const t = text.trim();
  if (/^-?infinity$/i.test(t)) return true;
  const date = String.raw`\d{4}-\d{1,2}-\d{1,2}`;
  const time = String.raw`\d{1,3}:\d{2}(:\d{2}(\.\d+)?)?`;
  const zone = String.raw`(\s*(Z|[+-]\d{2}(:?\d{2})?|[A-Za-z_/]+))?`;
  switch (col.editor) {
    case "date":
      return new RegExp(`^${date}$`).test(t);
    case "time":
      return new RegExp(`^-?${time}${zone}$`).test(t);
    case "dateTime":
    case "dateTimeTz":
      return new RegExp(`^${date}([ T]${time})?${zone}$`).test(t);
    default:
      return true;
  }
}

/** Now, in the column's format (local time; with the offset for timestamptz). */
export function nowText(col: EditColumn, at = new Date()): string {
  const p = (n: number, w = 2) => String(n).padStart(w, "0");
  const date = `${at.getFullYear()}-${p(at.getMonth() + 1)}-${p(at.getDate())}`;
  const time = `${p(at.getHours())}:${p(at.getMinutes())}:${p(at.getSeconds())}`;
  if (col.editor === "date") return date;
  if (col.editor === "time") return time;
  if (col.editor === "dateTimeTz") {
    const off = -at.getTimezoneOffset();
    const sign = off >= 0 ? "+" : "-";
    return `${date} ${time}${sign}${p(Math.floor(Math.abs(off) / 60))}:${p(Math.abs(off) % 60)}`;
  }
  return `${date} ${time}`;
}

/** What Delete puts into a cell: empty text, else NULL; `null` = leave it. */
export function clearedValue(col: EditColumn): EditValue | null {
  if (col.editor === "text") return { kind: "text", value: "" };
  return col.nullable ? { kind: "null" } : null;
}

/** A pasted value for the column: empty → NULL for non-text columns. */
export function pastedValue(col: EditColumn, text: string, dialect: DbKind): EditValue | "invalid" | null {
  if (text === "" && col.editor !== "text") return col.nullable ? { kind: "null" } : null;
  if (checkValue(col, text, dialect)) return "invalid";
  return { kind: "text", value: text };
}

// ---- Clipboard ----------------------------------------------------------------------------

/** Tab-separated text as Excel and Numbers write it (quoted fields may hold tabs and newlines). */
export function parseTsv(text: string): string[][] {
  const rows: string[][] = [];
  let row: string[] = [];
  let i = 0;
  const n = text.length;
  if (n === 0) return [];
  while (i <= n) {
    let field = "";
    if (text[i] === '"') {
      // Quoted field: up to the closing quote that ends the field.
      let j = i + 1;
      let closed = false;
      while (j < n) {
        if (text[j] === '"') {
          if (text[j + 1] === '"') {
            field += '"';
            j += 2;
            continue;
          }
          const next = text[j + 1];
          if (next === undefined || next === "\t" || next === "\n" || next === "\r") {
            closed = true;
            j += 1;
            break;
          }
        }
        field += text[j];
        j += 1;
      }
      if (closed) {
        i = j;
      } else {
        // Not a quoted field after all: take the raw text up to the next separator.
        const end = nextSeparator(text, i);
        field = text.slice(i, end);
        i = end;
      }
    } else {
      const end = nextSeparator(text, i);
      field = text.slice(i, end);
      i = end;
    }
    row.push(field);
    if (i >= n) {
      rows.push(row);
      break;
    }
    if (text[i] === "\t") {
      i += 1;
      continue;
    }
    // Line end (\n, \r\n or \r).
    i += text[i] === "\r" && text[i + 1] === "\n" ? 2 : 1;
    rows.push(row);
    row = [];
    if (i >= n) break; // trailing newline: no empty last row
  }
  return rows;
}

function nextSeparator(text: string, from: number): number {
  for (let k = from; k < text.length; k++) {
    const c = text[k];
    if (c === "\t" || c === "\n" || c === "\r") return k;
  }
  return text.length;
}

/** Rows as tab-separated text that Excel / Numbers paste back into cells. */
export function toTsv(rows: string[][]): string {
  const field = (s: string) => (/[\t\n\r"]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s);
  return rows.map((r) => r.map(field).join("\t")).join("\n");
}

// ---- JSON ---------------------------------------------------------------------------------

/**
 * Pretty-prints JSON without parsing values: numbers keep every digit (`JSON.stringify` of
 * a parsed value would round big integers and long decimals). `indent: null` puts it on one
 * line. Throws on invalid JSON.
 */
export function formatJson(text: string, indent: string | null = "  "): string {
  JSON.parse(text); // validity (with the browser's error message)
  const compact = indent === null;
  let out = "";
  let depth = 0;
  let i = 0;
  const n = text.length;
  const newline = () => (compact ? "" : "\n" + indent.repeat(depth));
  while (i < n) {
    const c = text[i];
    if (c === '"') {
      let j = i + 1;
      while (j < n && text[j] !== '"') j += text[j] === "\\" ? 2 : 1;
      out += text.slice(i, j + 1);
      i = j + 1;
      continue;
    }
    if (c === " " || c === "\t" || c === "\n" || c === "\r") {
      i += 1;
      continue;
    }
    if (c === "{" || c === "[") {
      // Empty object / array stays as it is.
      let j = i + 1;
      while (j < n && /\s/.test(text[j])) j += 1;
      if (text[j] === (c === "{" ? "}" : "]")) {
        out += c + text[j];
        i = j + 1;
        continue;
      }
      depth += 1;
      out += c + newline();
      i += 1;
      continue;
    }
    if (c === "}" || c === "]") {
      depth -= 1;
      out += newline() + c;
      i += 1;
      continue;
    }
    if (c === ",") {
      out += "," + newline();
      i += 1;
      continue;
    }
    if (c === ":") {
      out += compact ? ":" : ": ";
      i += 1;
      continue;
    }
    // Number, true, false, null: copied as written.
    let j = i;
    while (j < n && !/[\s,:{}[\]"]/.test(text[j])) j += 1;
    out += text.slice(i, j);
    i = j;
  }
  return out;
}
