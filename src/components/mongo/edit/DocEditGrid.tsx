// The editable table of documents: one column per top-level field, pending edits drawn over
// the loaded documents. Scalars are edited over the cell with an explicit type; nested
// documents, arrays and the rarer BSON types open the JSON editor.
import "@glideapps/glide-data-grid/dist/index.css";

import {
  CompactSelection,
  DataEditor,
  type DataEditorRef,
  type DrawCellCallback,
  type EditListItem,
  type GridCell,
  GridCellKind,
  type GridColumn,
  type GridSelection,
  type Highlight,
  type Item,
  type ProvideEditorCallback,
  type ProvideEditorComponent,
  type Rectangle,
  type TextCell,
  type Theme,
} from "@glideapps/glide-data-grid";
import { toDbError } from "@/lib/api";
import { readText, writeText } from "@/lib/clipboard";
import { Braces, ClipboardPaste, Copy, CopyPlus, Eraser, FileJson, Plus, Trash2, Undo2, X } from "lucide-react";
import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";

import { MARKS } from "@/components/grid/EditGrid";
import { darkTheme, estimateWidths, FONT_FAMILY, ICONS, lightTheme } from "@/components/grid/gridTheme";
import { useGridTyping } from "@/components/grid/useGridTyping";
import { ContextMenu, ContextMenuContent, ContextMenuItem, ContextMenuSeparator, ContextMenuTrigger } from "@/components/ui/context-menu";
import { useColorScheme } from "@/hooks/useColorScheme";
import type { TableCommand } from "@/components/grid/EditGrid";
import { registerGridActions, SHORTCUT_LABELS } from "@/lib/commands";
import {
  addDocs,
  bsonType,
  deleteDocs,
  type DocEdits,
  type DocRef,
  editedDoc,
  type FieldValue,
  getField,
  idKey,
  isUnset,
  parseTyped,
  removeInserts,
  revertDocs,
  setField,
  setInsertField,
  undeleteDocs,
  UNSET,
} from "@/lib/docEdit";
import { cellText, type JVal, special, typeLabel } from "@/lib/ejson";
import { parseTsv, toTsv } from "@/lib/tableEdit";
import type { Cell, ColumnMeta, SortSpec, ValueKind } from "@/lib/types";
import { selectedArea } from "@/components/grid/ResultGrid";

import { CellEditor, needsJson } from "./CellEditor";
import { tr } from "@/i18n";
import { cellAlign, drawnRight } from "@/components/grid/align";

const EMPTY_SELECTION: GridSelection = { columns: CompactSelection.empty(), rows: CompactSelection.empty() };

/** A grid cell that knows where it is; the editor hands its value back in `result`. */
export interface DocCell extends TextCell {
  loc?: readonly [number, number];
  result?: FieldValue;
}

/** What the cell editor needs to know about a cell. */
export interface DocCellInfo {
  field: string;
  /** Shown value; `undefined` = the field is not in this document. */
  value: FieldValue | undefined;
  isNew: boolean;
  readOnly: string | null;
}

export interface DocGridApi {
  info: (loc: readonly [number, number]) => DocCellInfo | null;
  /** The JSON editor for a cell, starting with `text` when given. */
  openJson: (loc: readonly [number, number], text?: string) => void;
  typed: () => string | undefined;
  typedTaken: () => void;
}

export const DocGridContext = createContext<DocGridApi | null>(null);
export const useDocGridApi = () => useContext(DocGridContext);

export interface DocEditGridProps {
  tabId: string;
  /** Documents as loaded (Extended JSON text) and parsed. */
  docs: string[];
  parsed: JVal[];
  edits: DocEdits;
  saving: boolean;
  /** The change the last save failed at. */
  failed: DocRef | null;
  onEdit: (fn: (e: DocEdits) => DocEdits) => void;
  /** Fields added with 增加字段 (shown as columns before any document has them). */
  extraFields: string[];
  rowOffset?: number;
  sort?: SortSpec | null;
  onSort?: (column: string) => void;
  /** A cell's value (or a whole new value) in the JSON editor. */
  onOpenJson: (target: JsonTarget) => void;
  /** The whole document of a row in the JSON editor. */
  onEditDoc: (row: number) => void;
  /** Nothing can be changed, and why (the connection leads elsewhere now). */
  frozen?: string | null;
}

/** A value to edit as JSON: a field of a loaded or new document. */
export interface JsonTarget {
  title: string;
  value: JVal | undefined;
  text?: string;
  /** Only looking, and why. */
  readOnly?: string | null;
  apply: (v: JVal) => void;
}

function cellsOf(sel: GridSelection): Item[] {
  const out: Item[] = [];
  const ranges: Rectangle[] = sel.current ? [sel.current.range, ...sel.current.rangeStack] : [];
  for (const r of ranges) {
    for (let y = r.y; y < r.y + r.height; y++) for (let x = r.x; x < r.x + r.width; x++) out.push([x, y]);
  }
  return out;
}

function rowsOf(sel: GridSelection): number[] {
  const set = new Set<number>(sel.rows.toArray());
  for (const [, y] of cellsOf(sel)) set.add(y);
  return [...set].sort((a, b) => a - b);
}

function kindOf(v: FieldValue | undefined): ValueKind {
  if (!v || isUnset(v) || v.t === "null") return "other";
  return cellText(v).kind;
}

/** Text of a value for the canvas and copying. */
function shownText(v: FieldValue | undefined): string {
  if (v === undefined) return "";
  if (isUnset(v)) return "";
  if (v.t === "null") return "null";
  const t = cellText(v).text;
  const s = t.length > 300 ? `${t.slice(0, 300)}…` : t;
  return s.includes("\n") ? s.replace(/\r?\n/g, " ↵ ") : s;
}

export function DocEditGrid({
  tabId,
  docs,
  parsed,
  edits,
  saving,
  failed,
  onEdit,
  extraFields,
  rowOffset = 0,
  sort,
  onSort,
  onOpenJson,
  onEditDoc,
  frozen = null,
}: DocEditGridProps) {
  const scheme = useColorScheme();
  const theme = scheme === "dark" ? darkTheme : lightTheme;
  const marks = MARKS[scheme === "dark" ? "dark" : "light"];
  const grid = useRef<DataEditorRef>(null);
  const wrapper = useRef<HTMLDivElement>(null);
  const [selection, setSelection] = useState<GridSelection>(EMPTY_SELECTION);
  const [menuCell, setMenuCell] = useState<Item | null>(null);
  const menuTarget = useRef<Item | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const focusAfter = useRef<Item | null>(null);

  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(null), 4500);
    return () => window.clearTimeout(t);
  }, [notice]);
  useEffect(() => setSelection(EMPTY_SELECTION), [docs]);

  const loaded = parsed.length;
  const rowCount = loaded + edits.inserts.length;
  const ids = useMemo(() => parsed.map((d) => idKey(d)), [parsed]);

  /** The document shown in a row (pending edits applied). */
  const shownDoc = useCallback(
    (row: number): JVal | undefined => {
      if (row >= loaded) return edits.inserts[row - loaded]?.doc;
      const id = ids[row];
      return id !== null ? editedDoc(parsed[row], edits.updates[id]) : parsed[row];
    },
    [loaded, edits, ids, parsed],
  );

  // Columns: fields of the loaded documents (`_id` first), then fields only edits have.
  const fields = useMemo(() => {
    const names: string[] = [];
    const seen = new Set<string>();
    const add = (k: string) => {
      if (seen.has(k)) return;
      seen.add(k);
      if (k === "_id") names.unshift(k);
      else names.push(k);
    };
    for (const d of parsed) if (d.t === "obj") for (const [k] of d.entries) add(k);
    for (const [id, u] of Object.entries(edits.updates)) {
      if (ids.includes(id)) for (const k of Object.keys(u.fields)) add(k);
    }
    for (const ins of edits.inserts) for (const [k] of ins.doc.entries) add(k);
    for (const k of extraFields) add(k);
    if (!seen.has("_id") && names.length === 0) add("_id");
    return names;
  }, [parsed, edits, ids, extraFields]);

  const deletedRow = useCallback((row: number) => row < loaded && ids[row] !== null && ids[row]! in edits.deletes, [loaded, ids, edits.deletes]);

  const shownValue = useCallback(
    (col: number, row: number): { value: FieldValue | undefined; modified: boolean } => {
      const name = fields[col];
      if (row >= loaded) return { value: getField(edits.inserts[row - loaded]?.doc, name), modified: false };
      const id = ids[row];
      const f = id !== null && !deletedRow(row) ? edits.updates[id]?.fields[name] : undefined;
      return { value: f ?? getField(parsed[row], name), modified: f !== undefined };
    },
    [fields, loaded, edits, ids, parsed, deletedRow],
  );

  const readOnlyReason = useCallback(
    (col: number, row: number): string | null => {
      if (frozen) return frozen;
      if (saving) return tr("common.saving");
      if (row < loaded) {
        if (parsed[row]?.t !== "obj") return tr("mongo.notDocument");
        if (ids[row] === null) return tr("mongo.documentHas");
        if (fields[col] === "_id") return tr("mongo.idCantChangedCopyDocument");
        if (deletedRow(row)) return tr("mongo.documentMarkedDeletionRestoreEdit");
      }
      return null;
    },
    [frozen, saving, loaded, parsed, ids, fields, deletedRow],
  );

  const info = useCallback(
    ([col, row]: readonly [number, number]): DocCellInfo | null => {
      if (col >= fields.length || row >= rowCount) return null;
      return { field: fields[col], value: shownValue(col, row).value, isNew: row >= loaded, readOnly: readOnlyReason(col, row) };
    },
    [fields, rowCount, shownValue, loaded, readOnlyReason],
  );

  // Column kinds and widths from the shown values.
  const columnMeta = useMemo<ColumnMeta[]>(
    () =>
      fields.map((name, col) => {
        let kind: ValueKind = "other";
        for (let row = 0; row < Math.min(rowCount, 200); row++) {
          const v = shownValue(col, row).value;
          if (v && !isUnset(v) && v.t !== "null") {
            kind = kindOf(v);
            break;
          }
        }
        return { name, typeName: "", kind };
      }),
    [fields, rowCount, shownValue],
  );
  const signature = fields.join("\u0000");
  const sample = useMemo(
    () =>
      Array.from({ length: Math.min(rowCount, 200) }, (_, row) =>
        fields.map((_f, col): Cell => shownText(shownValue(col, row).value)),
      ),
    // Widths follow the column set, not every edit.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [signature, loaded > 0],
  );
  const [widths, setWidths] = useState<number[]>(() => estimateWidths(columnMeta, sample));
  // eslint-disable-next-line react-hooks/exhaustive-deps
  useEffect(() => setWidths(estimateWidths(columnMeta, sample)), [sample]);

  const gridColumns = useMemo<GridColumn[]>(
    () =>
      columnMeta.map((c, i) => {
        const arrow = sort?.column === c.name ? (sort.descending ? "  ↓" : "  ↑") : "";
        return { id: `${i}`, title: c.name + arrow, width: widths[i] ?? 120, icon: ICONS[c.kind] };
      }),
    [columnMeta, widths, sort],
  );

  const getCellContent = useCallback(
    ([col, row]: Item): GridCell => {
      const { value, modified } = shownValue(col, row);
      const ro = readOnlyReason(col, row) !== null;
      const base = {
        kind: GridCellKind.Text as const,
        allowOverlay: true,
        readonly: ro,
        contentAlign: cellAlign(kindOf(value) === "number"),
        loc: [col, row] as const,
      };
      const bg = modified ? { bgCell: marks.modified } : {};
      const faint = (text: string, color = theme.textLight!): DocCell => ({
        ...base,
        contentAlign: "left",
        data: "",
        displayData: text,
        themeOverride: { textDark: color, baseFontStyle: "italic 11.5px", ...bg },
      });
      if (value === undefined) return faint("");
      if (isUnset(value)) return faint(tr("mongo.fieldRemoved"), marks.required);
      if (value.t === "null") return faint("null");
      const text = shownText(value);
      const sp = special(value);
      const muted = !!sp && (sp.kind === "binary" || sp.kind === "timestamp" || sp.kind === "regex");
      const nested = value.t === "arr" || (value.t === "obj" && !sp);
      return {
        ...base,
        data: text,
        displayData: text,
        themeOverride: { ...(muted || nested ? { textDark: theme.textMedium } : {}), ...bg },
      } satisfies DocCell;
    },
    [shownValue, readOnlyReason, marks, theme],
  );

  const getRowThemeOverride = useCallback(
    (row: number): Partial<Theme> | undefined => {
      if (row >= rowCount) return undefined;
      if (row >= loaded) return { bgCell: marks.added, bgCellMedium: marks.added };
      if (deletedRow(row)) return { bgCell: marks.deleted, bgCellMedium: marks.deleted, textDark: theme.textMedium };
      return undefined;
    },
    [rowCount, loaded, deletedRow, marks, theme],
  );

  // Deleted documents: struck through.
  const drawCell = useCallback<DrawCellCallback>(
    (args, draw) => {
      draw();
      const { ctx, rect, cell, row } = args;
      if (cell.kind !== GridCellKind.Text || !deletedRow(row) || !cell.displayData) return;
      ctx.save();
      ctx.font = `12px ${FONT_FAMILY}`;
      const w = Math.min(ctx.measureText(cell.displayData).width, rect.width - 16);
      const x = drawnRight(cell.contentAlign, cell.displayData) ? rect.x + rect.width - 8 - w : rect.x + 8;
      const y = Math.round(rect.y + rect.height / 2) + 0.5;
      ctx.strokeStyle = theme.textMedium!;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(x, y);
      ctx.lineTo(x + w, y);
      ctx.stroke();
      ctx.restore();
    },
    [deletedRow, theme],
  );

  const rowOfRef = useCallback(
    (ref: DocRef): number => {
      if (ref.op === "insert") {
        const i = edits.inserts.findIndex((x) => x.id === ref.id);
        return i < 0 ? -1 : loaded + i;
      }
      return ids.indexOf(ref.id);
    },
    [edits.inserts, loaded, ids],
  );
  const failedRow = failed ? rowOfRef(failed) : -1;
  const highlights = useMemo<Highlight[] | undefined>(
    () =>
      failedRow >= 0
        ? [{ color: marks.error, range: { x: 0, y: failedRow, width: fields.length, height: 1 }, style: "solid-outline" }]
        : undefined,
    [failedRow, marks, fields.length],
  );

  // ---- Changing values -----------------------------------------------------------------

  /** Puts values into cells (one undo step); read-only cells are skipped. */
  const applyValues = useCallback(
    (items: { loc: Item; value: FieldValue }[]) => {
      onEdit((e) => {
        let out = e;
        for (const { loc, value } of items) {
          const [col, row] = loc;
          const name = fields[col];
          if (name === undefined || readOnlyReason(col, row)) continue;
          if (row >= loaded) {
            const ins = out.inserts[row - loaded];
            if (ins) out = setInsertField(out, ins.id, name, value);
          } else if (docs[row] !== undefined) {
            out = setField(out, docs[row], name, value);
          }
        }
        return out;
      });
    },
    [onEdit, fields, readOnlyReason, loaded, docs],
  );

  const onCellsEdited = useCallback(
    (items: readonly EditListItem[]) => {
      const list = items.flatMap((i) => {
        const v = (i.value as DocCell).result;
        return v ? [{ loc: i.location, value: v }] : [];
      });
      if (list.length) applyValues(list);
      return true;
    },
    [applyValues],
  );

  const select = useCallback((col: number, row: number) => {
    setSelection({
      current: { cell: [col, row], range: { x: col, y: row, width: 1, height: 1 }, rangeStack: [] },
      rows: CompactSelection.empty(),
      columns: CompactSelection.empty(),
    });
    grid.current?.scrollTo(col, row);
  }, []);

  useEffect(() => {
    const target = focusAfter.current;
    if (!target || target[1] >= rowCount) return;
    focusAfter.current = null;
    select(target[0], target[1]);
    grid.current?.focus();
  }, [rowCount, select]);

  // A field added with 增加字段: select its cell in the current row.
  const lastExtra = extraFields[extraFields.length - 1];
  useEffect(() => {
    if (!lastExtra) return;
    const col = fields.indexOf(lastExtra);
    if (col >= 0) select(col, selection.current?.cell[1] ?? 0);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [lastExtra]);

  const command = useCallback(
    (cmd: TableCommand) => {
      if (saving) return;
      const rows = rowsOf(selection);
      switch (cmd) {
        case "add_row": {
          focusAfter.current = [Math.max(0, fields.indexOf("_id") === 0 ? 1 : 0), rowCount];
          onEdit((e) => addDocs(e, [{ t: "obj", entries: [] }]).edits);
          setNotice(tr("mongo.newDocumentFillValuesCells"));
          break;
        }
        case "duplicate_row": {
          const copies = rows
            .map((r) => shownDoc(r))
            .filter((d): d is JVal & { t: "obj" } => d?.t === "obj")
            .map((d) => ({ t: "obj" as const, entries: d.entries.filter(([k]) => k !== "_id") }));
          if (copies.length === 0) return setNotice(tr("mongo.selectDocumentsDuplicateFirst"));
          focusAfter.current = [0, rowCount];
          onEdit((e) => addDocs(e, copies).edits);
          setNotice(tr("mongo.duplicatedDocumentsEndWithoutId", { copiesCount: copies.length }));
          break;
        }
        case "delete_rows": {
          if (rows.length === 0) return setNotice(tr("mongo.selectDocumentsDeleteFirst"));
          const existing = rows.filter((r) => r < loaded && ids[r] !== null);
          const fresh = rows.filter((r) => r >= loaded).map((r) => edits.inserts[r - loaded]?.id).filter(Boolean) as string[];
          const allDeleted = existing.length > 0 && existing.every((r) => deletedRow(r));
          onEdit((e) => {
            const out = removeInserts(e, fresh);
            return allDeleted
              ? undeleteDocs(out, existing.map((r) => ids[r]!))
              : deleteDocs(out, existing.filter((r) => !deletedRow(r)).map((r) => docs[r]));
          });
          if (allDeleted) setNotice(tr("mongo.restoredDocuments", { existingCount: existing.length }));
          break;
        }
        case "revert_rows": {
          const keys = rows.map((r) => (r < loaded ? ids[r] : edits.inserts[r - loaded]?.id)).filter(Boolean) as string[];
          onEdit((e) => revertDocs(e, keys));
          break;
        }
        case "set_null": {
          const cells = cellsOf(selection).filter((loc) => !readOnlyReason(loc[0], loc[1]));
          if (cells.length === 0) return setNotice(tr("grid.selectCellsFirst"));
          applyValues(cells.map((loc) => ({ loc, value: { t: "null" } })));
          break;
        }
        case "set_default":
          setNotice(tr("mongo.mongoDBHasNoDefaultValues"));
          break;
      }
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [saving, selection, fields, rowCount, onEdit, shownDoc, loaded, ids, edits.inserts, deletedRow, docs, readOnlyReason, applyValues],
  );

  /** Removes the fields of the selected cells from their documents. */
  const removeFields = useCallback(() => {
    const cells = cellsOf(selection).filter((loc) => !readOnlyReason(loc[0], loc[1]) && shownValue(loc[0], loc[1]).value !== undefined);
    if (cells.length === 0) return setNotice(tr("mongo.selectedCellsHaveNoFields"));
    applyValues(cells.map((loc) => ({ loc, value: UNSET })));
  }, [selection, readOnlyReason, shownValue, applyValues]);

  const locate = useCallback(
    (ref: DocRef) => {
      const row = rowOfRef(ref);
      if (row < 0) return setNotice(tr("mongo.failedDocumentIsntCurrentPage"));
      select(selection.current?.cell[0] ?? 0, row);
      grid.current?.focus();
    },
    [rowOfRef, select, selection],
  );
  useEffect(() => {
    if (failed) locate(failed);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [failed]);

  useEffect(
    () => registerGridActions(tabId, { command, locate: (ref) => locate(ref as unknown as DocRef) }),
    [tabId, command, locate],
  );

  // ---- Clipboard -------------------------------------------------------------------------

  const copy = useCallback(() => {
    const area = selectedArea(selection, fields.length, rowCount);
    if (!area) return;
    const text = toTsv(area.rows.map((row) => area.cols.map((col) => shownText(shownValue(col, row).value))));
    void writeText(text).catch(() => navigator.clipboard?.writeText(text));
  }, [selection, fields.length, rowCount, shownValue]);

  /** Pasted text keeps each cell's type (a string where the field is missing). */
  const paste = useCallback(async () => {
    if (saving) return;
    const target = selection.current?.cell;
    if (!target) return setNotice(tr("grid.selectCellsPasteIntoFirst"));
    let text: string;
    try {
      text = await readText();
    } catch (e) {
      const err = toDbError(e);
      if (err.code === "CLIPBOARD_TOO_BIG") setNotice(err.message);
      return;
    }
    const data = parseTsv(text);
    if (data.length === 0) return;
    const items: { loc: Item; value: FieldValue }[] = [];
    let skipped = 0;
    data.forEach((values, dr) =>
      values.forEach((raw, dc) => {
        const col = target[0] + dc;
        const row = target[1] + dr;
        if (col >= fields.length || row >= rowCount || readOnlyReason(col, row)) return void skipped++;
        const cur = shownValue(col, row).value;
        const type = cur && !isUnset(cur) ? bsonType(cur) : "string";
        if (needsJson(type)) return void skipped++;
        const r = parseTyped(type, raw);
        if ("error" in r) skipped++;
        else items.push({ loc: [col, row], value: r.value });
      }),
    );
    if (items.length) applyValues(items);
    if (skipped) setNotice(tr("mongo.skippedCellsReadOnlyOut", { skipped }));
  }, [saving, selection, fields.length, rowCount, readOnlyReason, shownValue, applyValues]);

  // ---- Typing over a cell (input methods too) and editors -------------------------------

  const typingTarget = (): Rectangle | null => {
    if (saving) return null;
    const cell = selection.current?.cell;
    const box = cell && grid.current?.getBounds(cell[0], cell[1]);
    const host = wrapper.current?.getBoundingClientRect();
    if (!cell || !box || !host) return null;
    const i = info(cell);
    if (!i || i.readOnly) return null;
    const v = i.value;
    if (v && !isUnset(v) && needsJson(bsonType(v))) return null;
    return { x: box.x - host.x, y: box.y - host.y, width: box.width, height: box.height };
  };
  const typing = useGridTyping({ wrapper, grid, editable: !saving, target: typingTarget, onCopy: copy, onPaste: () => void paste() });
  const typingRef = useRef(typing);
  typingRef.current = typing;

  const openJson = useCallback(
    (loc: readonly [number, number], text?: string) => {
      const i = info(loc);
      if (!i) return;
      const v = i.value && !isUnset(i.value) ? i.value : undefined;
      onOpenJson({
        title: tr("mongo.field", { mode: i.readOnly ? tr("mongo.view") : tr("common.edit"), field: i.field }),
        value: v,
        text,
        readOnly: i.readOnly,
        apply: (next) => applyValues([{ loc: [loc[0], loc[1]], value: next }]),
      });
    },
    [info, onOpenJson, applyValues],
  );

  const latest = useRef({ info, openJson });
  latest.current = { info, openJson };
  const api = useMemo<DocGridApi>(
    () => ({
      info: (loc) => latest.current.info(loc),
      openJson: (loc, text) => latest.current.openJson(loc, text),
      typed: () => typingRef.current.typed(),
      typedTaken: () => typingRef.current.typedTaken(),
    }),
    [],
  );

  const provideEditor = useCallback<ProvideEditorCallback<GridCell>>((cell) => {
    const loc = (cell as DocCell).loc;
    if (!loc || !latest.current.info(loc)) return undefined;
    return { editor: CellEditor as unknown as ProvideEditorComponent<GridCell>, disablePadding: true };
  }, []);

  const onDelete = useCallback(
    (sel: GridSelection) => {
      if (!sel.current && sel.rows.length > 0) command("delete_rows");
      else removeFields();
      return false;
    },
    [command, removeFields],
  );

  // ---- Context menu ----------------------------------------------------------------------

  const menuInfo = menuCell ? info(menuCell) : null;
  const menuRows = menuCell ? rowsOf(selection) : [];
  const menuAllDeleted = menuRows.length > 0 && menuRows.every((r) => deletedRow(r));
  const menuChanged = menuRows.some((r) => r >= loaded || (ids[r] !== null && (ids[r]! in edits.updates || ids[r]! in edits.deletes)));
  const many = (n: number) => (n > 1 ? tr("mongo.countInParens", { n }) : "");

  if (fields.length === 0) return null;

  return (
    <DocGridContext.Provider value={api}>
      <ContextMenu onOpenChange={(o) => !o && setMenuCell(null)}>
        <ContextMenuTrigger asChild>
          <div
            ref={wrapper}
            data-edit-grid=""
            className="relative size-full"
            onKeyDownCapture={typing.onKeyDownCapture}
            onFocusCapture={typing.onFocusCapture}
            onContextMenu={(e) => {
              if (!menuTarget.current) {
                e.preventDefault();
                return;
              }
              setMenuCell(menuTarget.current);
              menuTarget.current = null;
            }}
          >
            <DataEditor
              ref={grid}
              key={signature}
              theme={theme}
              columns={gridColumns}
              rows={rowCount}
              getCellContent={getCellContent}
              rowMarkers={{
                kind: "clickable-number",
                startIndex: rowOffset + 1,
                width: Math.max(36, String(rowOffset + rowCount).length * 7 + 16),
              }}
              smoothScrollX
              smoothScrollY
              rowHeight={24}
              headerHeight={28}
              minColumnWidth={48}
              maxColumnWidth={1200}
              width="100%"
              height="100%"
              onColumnResize={(_c, size, index) =>
                setWidths((w) => {
                  const next = w.slice();
                  next[index] = size;
                  return next;
                })
              }
              onHeaderClicked={onSort ? (col) => onSort(fields[col]) : undefined}
              gridSelection={selection}
              onGridSelectionChange={setSelection}
              cellActivationBehavior="double-click"
              onCellsEdited={onCellsEdited}
              provideEditor={provideEditor}
              onDelete={onDelete}
              onCellContextMenu={(cell) => {
                menuTarget.current = cell;
              }}
              getRowThemeOverride={getRowThemeOverride}
              drawCell={drawCell}
              highlightRegions={highlights}
              keybindings={{ copy: false, paste: false, cut: false, search: false, selectAll: true, delete: true }}
              overscrollX={0}
            />
            {typing.typingField}
            {notice && (
              <div className="pointer-events-none absolute inset-x-0 bottom-3 flex justify-center">
                <span className="rounded-full border border-border bg-popover px-3 py-1 text-xs text-muted-foreground shadow-popover">
                  {notice}
                </span>
              </div>
            )}
          </div>
        </ContextMenuTrigger>
        {menuCell && menuInfo && (
          <ContextMenuContent className="min-w-52">
            <ContextMenuItem onSelect={() => openJson(menuCell)}>
              <Braces />
              {menuInfo.readOnly ? tr("mongo.viewJSON") : tr("mongo.editJSON")}
              <span className="ml-auto pl-4 text-[11px] text-faint-foreground">
                {menuInfo.value && !isUnset(menuInfo.value) ? typeLabel(menuInfo.value) : tr("mongo.noSuchField")}
              </span>
            </ContextMenuItem>
            <ContextMenuItem disabled={!!menuInfo.readOnly} shortcut={SHORTCUT_LABELS.set_null} onSelect={() => command("set_null")}>
              <Eraser />
              {tr("mongo.setNull")}</ContextMenuItem>
            <ContextMenuItem
              disabled={!!menuInfo.readOnly || menuInfo.value === undefined || isUnset(menuInfo.value)}
              shortcut="⌫"
              onSelect={removeFields}
            >
              <X />
              {tr("mongo.removeField")}</ContextMenuItem>
            <ContextMenuItem
              disabled={saving || deletedRow(menuCell[1]) || (menuCell[1] < loaded && ids[menuCell[1]] === null)}
              onSelect={() => onEditDoc(menuCell[1])}
            >
              <FileJson />
              {tr("mongo.editWholeDocumentJSON")}</ContextMenuItem>
            <ContextMenuSeparator />
            <ContextMenuItem shortcut="⌘C" onSelect={copy}>
              <Copy />
              {tr("grid.copy")}</ContextMenuItem>
            <ContextMenuItem shortcut="⌘V" disabled={saving} onSelect={() => void paste()}>
              <ClipboardPaste />
              {tr("grid.paste")}</ContextMenuItem>
            <ContextMenuSeparator />
            <ContextMenuItem disabled={saving} shortcut={SHORTCUT_LABELS.add_row} onSelect={() => command("add_row")}>
              <Plus />
              {tr("mongo.newDocumentTitle")}</ContextMenuItem>
            <ContextMenuItem disabled={saving} shortcut={SHORTCUT_LABELS.duplicate_row} onSelect={() => command("duplicate_row")}>
              <CopyPlus />
              {tr("mongo.duplicateDocument", { menuRowsCount: many(menuRows.length) })}
            </ContextMenuItem>
            <ContextMenuItem
              disabled={saving}
              destructive={!menuAllDeleted}
              shortcut={SHORTCUT_LABELS.delete_rows}
              onSelect={() => command("delete_rows")}
            >
              <Trash2 />
              {menuAllDeleted ? tr("mongo.restoreDocument") : tr("mongo.deleteDocument")}
              {many(menuRows.length)}
            </ContextMenuItem>
            <ContextMenuItem disabled={saving || !menuChanged} onSelect={() => command("revert_rows")}>
              <Undo2 />
              {tr("mongo.revertChanges", { menuRowsCount: many(menuRows.length) })}
            </ContextMenuItem>
          </ContextMenuContent>
        )}
      </ContextMenu>
    </DocGridContext.Provider>
  );
}
