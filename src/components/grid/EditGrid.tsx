// The editable grid of table tabs and query results: loaded rows plus the pending edits
// drawn over them. A table tab has one source (its table); a query result one per table
// use, each column belonging to at most one (see `EditModel`).
import "@glideapps/glide-data-grid/dist/index.css";

import {
  CompactSelection,
  DataEditor,
  type DataEditorRef,
  type DrawCellCallback,
  type DrawHeaderCallback,
  type EditListItem,
  type GridCell,
  GridCellKind,
  type GridColumn,
  type GridMouseEventArgs,
  GridColumnIcon,
  type GridSelection,
  type Highlight,
  type Item,
  type ProvideEditorCallback,
  type ProvideEditorComponent,
  type Rectangle,
  type Theme,
} from "@glideapps/glide-data-grid";
import { toDbError } from "@/lib/api";
import { readText, writeText } from "@/lib/clipboard";
import {
  ArrowDownLeft,
  ArrowUpRight,
  Braces,
  ClipboardPaste,
  Copy,
  CopyPlus,
  Download,
  Eraser,
  Plus,
  RotateCcw,
  Trash2,
  Undo2,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { type CopyData, CopyAsSub } from "@/components/transfer/CopyAsMenu";
import { ContextMenu, ContextMenuContent, ContextMenuItem, ContextMenuSeparator, ContextMenuTrigger } from "@/components/ui/context-menu";
import { useColorScheme } from "@/hooks/useColorScheme";
import { registerGridActions, SHORTCUT_LABELS } from "@/lib/commands";
import type { FollowTarget } from "@/lib/fkJump";
import type { EditModel } from "@/lib/resultEdit";
import {
  addRows,
  type ChangeRef,
  clearedValue,
  deleteRows,
  type Edits,
  keyId,
  NO_EDITS,
  parseTsv,
  pastedValue,
  removeNewRows,
  revertRows,
  setExisting,
  setNew,
  toTsv,
  undeleteRows,
} from "@/lib/tableEdit";
import type { Cell, CellHex, CellValue, ColumnMeta, DbKind, EditColumn, EditValue, QueryResult, SortSpec } from "@/lib/types";

import {
  canDefault,
  CellModal,
  type CellInfo,
  type EditCell,
  type GridEditApi,
  GridEditContext,
  InlineEditor,
  ModalLauncher,
  needsModal,
} from "./cellEditors";
import { darkTheme, displayText, estimateWidths, fitText, FONT_FAMILY, ICONS, lightTheme, textWidth } from "./gridTheme";
import { selectedArea } from "./ResultGrid";
import { useGridTyping } from "./useGridTyping";
import { tr } from "@/i18n";
import { cellAlign, drawnRight } from "./align";

/** Commands of the 数据 menu that work on the grid's selection. */
export type TableCommand = "add_row" | "duplicate_row" | "delete_rows" | "revert_rows" | "set_null" | "set_default";

export interface TableGridActions {
  command: (cmd: TableCommand) => void;
  /** 跳到关联行 from the selected cell (⌘J). */
  follow?: () => void;
  /** Scrolls to and selects the row a failed save points at (`source`: query results). */
  locate: (ref: ChangeRef, source?: number) => void;
}

/** Background of modified cells, new rows and deleted rows. */
export const MARKS = {
  light: {
    modified: "#fff1c7",
    added: "#e3f6e8",
    deleted: "#fde6e4",
    required: "#c9302c",
    error: "rgba(255, 59, 48, 0.16)",
    editable: "rgba(0, 122, 255, 0.45)",
  },
  dark: {
    modified: "#4a3c12",
    added: "#173a24",
    deleted: "#4a1f1d",
    required: "#ff6b61",
    error: "rgba(255, 69, 58, 0.24)",
    editable: "rgba(10, 132, 255, 0.6)",
  },
};

const EMPTY_SELECTION: GridSelection = { columns: CompactSelection.empty(), rows: CompactSelection.empty() };

type Shown = Cell | EditValue | undefined;

const isEdit = (v: Shown): v is EditValue => typeof v === "object" && v !== null && "kind" in v;

/** Text of a shown value for copying (NULL / DEFAULT / unset → empty). */
function copyText(v: Shown): string {
  if (v === undefined || v === null) return "";
  if (typeof v === "string") return v;
  if (isEdit(v)) return v.kind === "text" ? v.value : "";
  return displayText(v);
}

/** Column description for tables whose structure could not be read (view only). */
function plainColumn(c: ColumnMeta): EditColumn {
  return {
    name: c.name,
    typeName: c.typeName,
    editor: c.kind === "json" ? "json" : c.kind === "binary" ? "binary" : "text",
    nullable: true,
    default: null,
    auto: false,
    key: false,
    readOnly: null,
    values: null,
  };
}

function cellsOf(sel: GridSelection): Item[] {
  const out: Item[] = [];
  const ranges: Rectangle[] = sel.current ? [sel.current.range, ...sel.current.rangeStack] : [];
  for (const r of ranges) {
    for (let y = r.y; y < r.y + r.height; y++) {
      for (let x = r.x; x < r.x + r.width; x++) {
        out.push([x, y]);
        if (out.length > 200_000) return out;
      }
    }
  }
  return out;
}

function rowsOf(sel: GridSelection): number[] {
  const set = new Set<number>(sel.rows.toArray());
  for (const [, y] of cellsOf(sel)) set.add(y);
  return [...set].sort((a, b) => a - b);
}

export interface EditGridProps {
  /** Menu commands and "locate" are registered for this tab. */
  tabId: string;
  dialect: DbKind;
  result: QueryResult;
  model: EditModel;
  /** Pending edits, one per source. */
  edits: Edits[];
  saving: boolean;
  /** The change the last save failed at. */
  failed: { source: number; ref: ChangeRef } | null;
  /** Applies a change to the pending edits (one undo step). */
  onEdit: (fn: (e: Edits[]) => Edits[]) => void;
  /** The full bytes of a binary cell, found by key. */
  loadHex: (source: number, key: CellValue[], column: string) => Promise<CellHex>;
  /** Row number of the first row, minus one. */
  rowOffset?: number;
  sort?: SortSpec | null;
  /** Header click → sort (table tabs). */
  onSort?: (column: string) => void;
  /** Query results: editable columns get a mark in the header; hovering a header says why it is read-only. */
  headerHints?: boolean;
  /** Table name for "copy as INSERT". */
  tableName: string | null;
  /** Right-click menu: "export all rows…". */
  onExportAll?: () => void;
  /** 跳到关联行: foreign keys and virtual relations of the table (table tabs). */
  follow?: GridFollow;
  /** Notes (1.8.0): a column's meaning on its header, a value's noted meaning on its cell. */
  notes?: GridNotes;
  /** 新手界面 (1.15.0): values shown in plain words and foreign keys' names (display only). */
  display?: GridDisplay;
}

/**
 * Display only: `text` replaces what a loaded, unedited cell shows (never its value: editing,
 * copying, pasting, filtering and exporting use the raw one); `side` is a grey name drawn next
 * to a foreign key; `hover` explains a cell (its raw value). `version` changes when names arrive.
 */
export interface GridDisplay {
  version: number;
  /** Columns whose cells may change when `version` does. */
  columns: Set<number>;
  text?: (col: number, raw: string) => string | undefined;
  side?: (col: number, raw: string) => string | undefined;
  hover?: (col: number, raw: string) => string | undefined;
  header?: (col: number) => string | undefined;
  /** More items for a cell's menu (they get the raw value). */
  menu?: (col: number, row: number, raw: Cell | undefined) => React.ReactNode;
  /** The loaded rows in view changed. */
  onVisible?: (from: number, to: number) => void;
}

export interface GridNotes {
  column: (col: number) => string | undefined;
  value: (col: number, value: string) => string | undefined;
}

export interface GridFollow {
  /** Columns that reference another table: their cells get an arrow. */
  columns: Set<number>;
  /** Where a loaded cell can lead (referenced row, referencing rows). */
  targets: (row: number, col: number) => FollowTarget[];
  open: (t: FollowTarget) => void;
}

/** Width of the arrow area at the side of a foreign key cell. */
const ARROW_W = 18;


export function EditGrid({
  tabId,
  dialect,
  result,
  model,
  edits,
  saving,
  failed,
  onEdit,
  loadHex: readHex,
  rowOffset = 0,
  sort,
  onSort,
  headerHints = false,
  tableName,
  onExportAll,
  follow,
  notes,
  display,
}: EditGridProps) {
  const { columns, rows: loaded } = result;
  const { sources, colSource, editCols, colNames, colReadOnly, rowSource } = model;
  /** Pending edits of new rows (and deleted rows): the row source's. */
  const rowEdits: Edits = rowSource !== null ? (edits[rowSource] ?? NO_EDITS) : NO_EDITS;
  const scheme = useColorScheme();
  const theme = scheme === "dark" ? darkTheme : lightTheme;
  const marks = MARKS[scheme === "dark" ? "dark" : "light"];
  const grid = useRef<DataEditorRef>(null);
  const [selection, setSelection] = useState<GridSelection>(EMPTY_SELECTION);
  const [modal, setModal] = useState<{ loc: Item; text?: string } | null>(null);
  const [menuCell, setMenuCell] = useState<Item | null>(null);
  const menuTarget = useRef<Item | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const focusAfter = useRef<Item | null>(null);
  const wrapper = useRef<HTMLDivElement>(null);

  /** Key of a loaded row in the source of column `col`. */
  const keyAt = useCallback(
    (col: number, row: number): CellValue[] | null => {
      const s = colSource[col];
      return s === null ? null : (sources[s]?.keys[row] ?? null);
    },
    [colSource, sources],
  );
  const tableEditable = colReadOnly.some((r) => r === null);
  const editable = tableEditable && !saving;
  const rowCount = loaded.length + rowEdits.inserts.length;
  const notEditable = model.readOnly ?? tr("grid.viewOnlyHere");

  // A new page (or a save's rows) replaces what the selection pointed at.
  useEffect(() => setSelection(EMPTY_SELECTION), [result]);

  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(null), 4500);
    return () => window.clearTimeout(t);
  }, [notice]);

  const signature = columns.map((c) => c.name).join("\u0000");
  const [widths, setWidths] = useState<number[]>(() => estimateWidths(columns, loaded));
  const hasRows = loaded.length > 0;
  // eslint-disable-next-line react-hooks/exhaustive-deps
  useEffect(() => setWidths(estimateWidths(columns, loaded)), [signature, hasRows]);

  const gridColumns = useMemo<GridColumn[]>(
    () =>
      columns.map((c, i) => {
        const arrow = sort?.column === c.name ? (sort.descending ? "  ↓" : "  ↑") : "";
        const ec = editCols[i];
        return {
          id: `${i}`,
          title: c.name + arrow,
          width: widths[i] ?? 120,
          icon: ec?.key ? GridColumnIcon.HeaderRowID : ICONS[c.kind],
          overlayIcon: colReadOnly[i] && tableEditable ? GridColumnIcon.ProtectedColumnOverlay : undefined,
        };
      }),
    [columns, widths, sort, editCols, colReadOnly, tableEditable],
  );

  // Query results: a thin line under the names of editable columns.
  const drawHeader = useCallback<DrawHeaderCallback>(
    (args, draw) => {
      draw();
      if (colReadOnly[args.columnIndex] !== null) return;
      const { ctx, rect } = args;
      ctx.save();
      ctx.fillStyle = marks.editable;
      ctx.fillRect(rect.x + 6, rect.y + rect.height - 3, rect.width - 12, 2);
      ctx.restore();
    },
    [colReadOnly, marks],
  );

  // Query results: hovering a header tells why the column is read-only (or where it comes from).
  const [headerTip, setHeaderTip] = useState<{ col: number; x: number; y: number } | null>(null);
  const onItemHovered = useCallback(
    (args: GridMouseEventArgs) => {
      if (args.kind !== "header" || args.location[0] < 0) return setHeaderTip(null);
      const host = wrapper.current?.getBoundingClientRect();
      if (!host) return;
      const b = args.bounds;
      setHeaderTip({ col: args.location[0], x: b.x - host.x, y: b.y - host.y + b.height + 4 });
    },
    [],
  );
  /** A loaded cell's tip: the raw value behind what is shown, else the value's noted meaning. */
  const cellTip = (col: number, _row: number, v: Cell): string | undefined => {
    const raw = copyText(v);
    // Shown text cut to the column: the whole of it first (1.15.0).
    const full = typeof v === "string" ? display?.text?.(col, raw) : undefined;
    const cut = full !== undefined && fitText(full, widths[col] ?? 150) !== full ? full : undefined;
    // The stored value (an edited cell's tip still names what is in the database).
    return joinTips(cut, display?.hover?.(col, raw) ?? notes?.value(col, raw));
  };
  // Notes: hovering a header shows the column's meaning; a cell, the meaning of its value
  // (`1` → 待支付). Only looked up for the hovered cell.
  const [noteTip, setNoteTip] = useState<{ text: string; x: number; y: number } | null>(null);
  const onNoteHovered = useCallback(
    (args: GridMouseEventArgs) => {
      if (headerHints) onItemHovered(args);
      if (!notes && !display) return;
      const host = wrapper.current?.getBoundingClientRect();
      const [col, row] = args.location;
      let text: string | undefined;
      if (host && col >= 0 && args.kind === "header") text = joinTips(notes?.column(col), display?.header?.(col));
      else if (host && col >= 0 && args.kind === "cell" && row < loaded.length) {
        const v = loaded[row]?.[col];
        if (v !== null && v !== undefined) text = cellTip(col, row, v);
      }
      if (!text || !host || (args.kind !== "header" && args.kind !== "cell")) return setNoteTip(null);
      const b = args.bounds;
      setNoteTip({ text, x: b.x - host.x, y: b.y - host.y + b.height + 4 });
    },
    [headerHints, onItemHovered, notes, display, loaded],
  );
  // The same value meaning for the selected cell, so it also shows when moving with the keyboard.
  const selCell = selection.current?.range.width === 1 && selection.current.range.height === 1 ? selection.current.cell : undefined;
  const selCol = selCell?.[0];
  const selRow = selCell?.[1];
  useEffect(() => {
    if ((!notes && !display) || selCol === undefined || selRow === undefined || selCol < 0 || selRow >= loaded.length) return;
    const v = loaded[selRow]?.[selCol];
    const text = v !== null && v !== undefined ? cellTip(selCol, selRow, v) : undefined;
    const host = wrapper.current?.getBoundingClientRect();
    const b = grid.current?.getBounds(selCol, selRow);
    setNoteTip(text && host && b ? { text, x: b.x - host.x, y: b.y - host.y + b.height + 4 } : null);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- cellTip follows notes and display
  }, [notes, display, selCol, selRow, loaded]);
  const headerTipText = (col: number): string => {
    const reason = colReadOnly[col];
    if (reason) return tr("grid.readOnly", { reason });
    const s = colSource[col];
    const t = s !== null ? sources[s]?.table : null;
    return t ? tr("grid.editable", { schema: t.schema ? `${t.schema}.` : "", name: t.name, colNames: colNames[col] }) : tr("grid.editableTitle");
  };

  // ---- What each cell shows -------------------------------------------------------------

  const deletedRow = useCallback(
    (row: number) => {
      if (rowSource === null || row >= loaded.length) return false;
      const id = sources[rowSource]?.keyIds[row];
      return !!id && id in rowEdits.deletes;
    },
    [rowSource, loaded.length, sources, rowEdits.deletes],
  );

  const shownValue = useCallback(
    (col: number, row: number): { value: Shown; modified: boolean } => {
      const name = colNames[col];
      const s = colSource[col];
      if (row >= loaded.length) {
        return { value: s === rowSource ? rowEdits.inserts[row - loaded.length]?.values[name] : undefined, modified: false };
      }
      const e = s !== null ? edits[s] : undefined;
      const id = s !== null ? sources[s]?.keyIds[row] : null;
      const ev = e && id && !(id in e.deletes) ? e.updates[id]?.set[name] : undefined;
      return { value: ev ?? loaded[row]?.[col], modified: !!ev };
    },
    [colNames, colSource, loaded, rowSource, rowEdits, edits, sources],
  );

  const readOnlyReason = useCallback(
    (col: number, row: number): string | null => {
      const reason = colReadOnly[col];
      if (reason) return reason;
      if (saving) return tr("common.saving");
      if (row < loaded.length) {
        if (!keyAt(col, row)) return tr("grid.rowsKeyNULLSoCant");
        if (deletedRow(row)) return tr("grid.rowMarkedDeletionRestoreEdit");
      } else if (colSource[col] !== rowSource) {
        return tr("grid.newRowsGoIntoOne");
      }
      return null;
    },
    [colReadOnly, saving, loaded.length, keyAt, deletedRow, colSource, rowSource],
  );

  const info = useCallback(
    ([col, row]: readonly [number, number]): CellInfo | null => {
      const c = columns[col];
      if (!c || row >= rowCount) return null;
      return {
        column: editCols[col] ?? plainColumn(c),
        dialect,
        value: shownValue(col, row).value,
        isNew: row >= loaded.length,
        readOnly: readOnlyReason(col, row),
      };
    },
    [columns, rowCount, editCols, dialect, shownValue, loaded.length, readOnlyReason],
  );

  const getCellContent = useCallback(
    ([col, row]: Item): GridCell => {
      const c = columns[col];
      const ec = editCols[col];
      const { value, modified } = shownValue(col, row);
      const isNew = row >= loaded.length;
      const base = {
        kind: GridCellKind.Text as const,
        allowOverlay: true,
        readonly: readOnlyReason(col, row) !== null,
        contentAlign: cellAlign(c?.kind === "number"),
        loc: [col, row] as const,
      };
      const faint = (text: string, color = theme.textLight!) => ({
        ...base,
        data: "",
        displayData: text,
        themeOverride: { textDark: color, baseFontStyle: "italic 11.5px", ...(modified ? { bgCell: marks.modified } : {}) },
      });
      let cell: EditCell;
      if (value === undefined) {
        // New row, column left out: the database fills it in.
        const required = !!ec && !ec.auto && ec.default === null && !ec.readOnly && !ec.nullable;
        const label = !ec ? "" : ec.auto ? tr("tabs.auto") : ec.default !== null ? tr("grid.default") : ec.readOnly ? "" : ec.nullable ? "NULL" : tr("grid.required");
        cell = faint(label, required ? marks.required : undefined);
      } else if (value === null || (isEdit(value) && value.kind === "null")) {
        cell = faint("NULL");
      } else if (isEdit(value) && value.kind === "default") {
        cell = faint("DEFAULT");
      } else if (typeof value === "string" || isEdit(value)) {
        const text = typeof value === "string" ? value : value.kind === "text" ? value.value : "";
        const shown = !modified && !isNew && typeof value === "string" ? display?.text?.(col, text) : undefined;
        cell = {
          ...base,
          data: text,
          displayData: shown !== undefined ? fitText(shown, widths[col] ?? 150) : displayText(text),
          ...(modified ? { themeOverride: { bgCell: marks.modified } } : {}),
        };
      } else {
        const text = displayText(value);
        cell = { ...base, data: text, displayData: text, themeOverride: { textDark: theme.textMedium } };
      }
      if (isNew && !base.readonly) cell = { ...cell, allowOverlay: true };
      return cell;
    },
    [columns, editCols, shownValue, loaded.length, readOnlyReason, theme, marks, display, widths],
  );

  const getRowThemeOverride = useCallback(
    (row: number): Partial<Theme> | undefined => {
      // Glide also asks for the empty space below the last row.
      if (row >= rowCount) return undefined;
      if (row >= loaded.length) return { bgCell: marks.added, bgCellMedium: marks.added };
      if (deletedRow(row)) return { bgCell: marks.deleted, bgCellMedium: marks.deleted, textDark: theme.textMedium };
      return undefined;
    },
    [loaded.length, rowCount, deletedRow, marks, theme],
  );

  // Links usually arrive after the first paint: redraw the linked columns for their arrows.
  useEffect(() => {
    if (!follow || follow.columns.size === 0) return;
    const rows = Math.min(loaded.length, 2000);
    const cells: { cell: [number, number] }[] = [];
    for (const col of follow.columns) for (let row = 0; row < rows; row++) cells.push({ cell: [col, row] });
    grid.current?.updateCells(cells);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- only when the links change
  }, [follow]);

  // Names and plain words can be wider than the stored values: those columns grow to fit
  // (never shrink, so a width the user dragged stays).
  useEffect(() => {
    if (!display || display.columns.size === 0) return;
    const sample = loaded.slice(0, 200);
    setWidths((ws) =>
      ws.map((w, col) => {
        if (!display.columns.has(col) || w >= 360) return w;
        let need = w;
        for (const r of sample) {
          const raw = r[col];
          if (typeof raw !== "string") continue;
          const shown = textWidth((display.text?.(col, raw) ?? raw).slice(0, 60), `12px ${FONT_FAMILY}`) + 20;
          const side = display.side?.(col, raw);
          need = Math.max(need, side ? shown + textWidth(side, `11.5px ${FONT_FAMILY}`) + 12 + (follow?.columns.has(col) ? ARROW_W : 0) : shown);
          if (need >= 360) break;
        }
        return Math.round(Math.min(360, need));
      }),
    );
    // eslint-disable-next-line react-hooks/exhaustive-deps -- when what is shown changes
  }, [display?.version, signature, hasRows]);

  // Names and rules arrive after the first paint: redraw their columns.
  useEffect(() => {
    if (!display || display.columns.size === 0) return;
    const rows = Math.min(loaded.length, 2000);
    const cells: { cell: [number, number] }[] = [];
    for (const col of display.columns) for (let row = 0; row < rows; row++) cells.push({ cell: [col, row] });
    grid.current?.updateCells(cells);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- only when what is shown changes
  }, [display?.version]);

  // Deleted rows: struck through.
  const drawCell = useCallback<DrawCellCallback>(
    (args, draw) => {
      draw();
      const { ctx, rect, cell, row, col } = args;
      if (follow?.columns.has(col) && row < loaded.length && loaded[row]?.[col] !== null && cell.kind === GridCellKind.Text) {
        // 跳到关联行: a small arrow on the side away from the text.
        ctx.save();
        ctx.font = `11px ${FONT_FAMILY}`;
        ctx.fillStyle = (args.hoverAmount > 0 ? theme.accentColor : theme.textLight) ?? "#888";
        ctx.textBaseline = "middle";
        const right = drawnRight(cell.contentAlign, cell.displayData);
        const x = right ? rect.x + 5 : rect.x + rect.width - ARROW_W + 4;
        if (!right && !args.highlighted) {
          // Long text runs under the arrow: cover its end.
          ctx.fillStyle = args.theme.bgCell;
          ctx.fillRect(rect.x + rect.width - ARROW_W, rect.y + 1, ARROW_W - 1, rect.height - 2);
          ctx.fillStyle = (args.hoverAmount > 0 ? theme.accentColor : theme.textLight) ?? "#888";
        }
        ctx.fillText("↗", x, rect.y + rect.height / 2 + 0.5);
        ctx.restore();
      }
      const sideRaw = display?.side && row < loaded.length && cell.kind === GridCellKind.Text && !shownValue(col, row).modified ? loaded[row]?.[col] : null;
      const side = typeof sideRaw === "string" ? display?.side?.(col, sideRaw) : undefined;
      if (side && cell.kind === GridCellKind.Text) drawSide(ctx, rect, cell.displayData, side, drawnRight(cell.contentAlign, cell.displayData), !!follow?.columns.has(col), args.theme.bgCell, theme.textLight ?? "#888");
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
    [deletedRow, theme, follow, loaded, display, shownValue],
  );

  /** The row a change points at (-1 = not shown). */
  const rowOfRef = useCallback(
    (ref: ChangeRef, source: number): number => {
      if (ref.op === "insert") {
        const i = source === rowSource ? rowEdits.inserts.findIndex((r) => r.id === ref.id) : -1;
        return i < 0 ? -1 : loaded.length + i;
      }
      return sources[source]?.keyIds.indexOf(ref.id) ?? -1;
    },
    [rowSource, rowEdits.inserts, loaded.length, sources],
  );

  // The row a failed save points at.
  const failedRow = useMemo(() => (failed ? rowOfRef(failed.ref, failed.source) : -1), [failed, rowOfRef]);

  const highlights = useMemo<Highlight[] | undefined>(
    () =>
      failedRow >= 0
        ? [{ color: marks.error, range: { x: 0, y: failedRow, width: columns.length, height: 1 }, style: "solid-outline" }]
        : undefined,
    [failedRow, marks, columns.length],
  );

  // ---- Changing values -----------------------------------------------------------------

  /** Changes the pending edits of the row source (new and deleted rows). */
  const edit = useCallback(
    (fn: (e: Edits) => Edits) => {
      if (rowSource === null) return;
      onEdit((all) => all.map((e, s) => (s === rowSource ? fn(e) : e)));
    },
    [onEdit, rowSource],
  );

  /** Puts values into cells (one undo step); read-only cells are skipped. */
  const applyValues = useCallback(
    (items: { loc: Item; value: EditValue }[], extraRows = 0) => {
      onEdit((all) => {
        const out = all.slice();
        if (extraRows > 0 && rowSource !== null) {
          out[rowSource] = addRows(out[rowSource], Array.from({ length: extraRows }, () => ({}))).edits;
        }
        for (const { loc, value } of items) {
          const [col, row] = loc;
          const name = colNames[col];
          const s = colSource[col];
          if (name === undefined || s === null || !out[s]) continue;
          if (readOnlyReason(col, row)) continue;
          if (row >= loaded.length) {
            const nr = out[s].inserts[row - loaded.length];
            if (nr) out[s] = setNew(out[s], nr.id, name, value);
          } else {
            const key = keyAt(col, row);
            if (key) out[s] = setExisting(out[s], key, name, loaded[row][col], value);
          }
        }
        return out;
      });
    },
    [onEdit, rowSource, colNames, colSource, loaded, readOnlyReason, keyAt],
  );

  const onCellsEdited = useCallback(
    (items: readonly EditListItem[]) => {
      const list = items.flatMap((i) => {
        const v = (i.value as EditCell).result;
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

  // A row added with ⌘I: select its first editable cell once it is drawn.
  useEffect(() => {
    const target = focusAfter.current;
    if (!target || target[1] >= rowCount) return;
    focusAfter.current = null;
    select(target[0], target[1]);
    grid.current?.focus();
  }, [rowCount, select]);

  const firstEditableColumn = () => Math.max(0, editCols.findIndex((ec, i) => ec && !colReadOnly[i] && !ec.auto));
  /** Loaded rows' keys in the row source. */
  const rowKeysOf = (rows: number[]) =>
    rows
      .filter((r) => r < loaded.length && rowSource !== null && sources[rowSource]?.keys[r])
      .map((r) => sources[rowSource!].keys[r]!);

  const command = useCallback(
    (cmd: TableCommand) => {
      if (!tableEditable) {
        setNotice(notEditable);
        return;
      }
      if (saving) return;
      const rows = rowsOf(selection);
      const rowsCmd = cmd === "add_row" || cmd === "duplicate_row" || cmd === "delete_rows";
      if (rowsCmd && rowSource === null) {
        setNotice(tr("grid.theseResultsComeSeveralTables"));
        return;
      }
      switch (cmd) {
        case "add_row": {
          focusAfter.current = [firstEditableColumn(), rowCount];
          edit((e) => addRows(e, [{}]).edits);
          break;
        }
        case "duplicate_row": {
          if (rows.length === 0) return setNotice(tr("grid.selectRowsDuplicateFirst"));
          const copies = rows.map((row) => {
            const values: Record<string, EditValue> = {};
            columns.forEach((_c, col) => {
              const ec = editCols[col];
              // Keys and generated values are left to the user / the database.
              if (!ec || colReadOnly[col] || colSource[col] !== rowSource || ec.auto || ec.key || ec.editor === "binary") return;
              const v = shownValue(col, row).value;
              const name = colNames[col];
              if (v === undefined) return;
              if (v === null) values[name] = { kind: "null" };
              else if (typeof v === "string") values[name] = { kind: "text", value: v };
              else if (isEdit(v)) values[name] = v;
            });
            return values;
          });
          focusAfter.current = [Math.max(0, editCols.findIndex((ec) => ec?.key && !ec.auto)), rowCount];
          if (focusAfter.current[0] < 0) focusAfter.current = [firstEditableColumn(), rowCount];
          edit((e) => addRows(e, copies).edits);
          const keyNeeded = editCols.some((ec) => ec?.key && !ec.auto);
          setNotice(tr("grid.duplicatedRowsEnd", { rowsCount: rows.length, keyNote: keyNeeded ? tr("grid.fillNewValuesKeyColumns") : "" }));
          break;
        }
        case "delete_rows": {
          if (rows.length === 0) return setNotice(tr("grid.selectRowsDeleteFirst"));
          const existing = rowKeysOf(rows);
          const fresh = rows.filter((r) => r >= loaded.length).map((r) => rowEdits.inserts[r - loaded.length]?.id).filter(Boolean) as string[];
          const allDeleted = existing.length > 0 && existing.every((k) => keyId(k) in rowEdits.deletes);
          edit((e) => {
            let out = removeNewRows(e, fresh);
            out = allDeleted ? undeleteRows(out, existing) : deleteRows(out, existing.filter((k) => !(keyId(k) in e.deletes)));
            return out;
          });
          if (allDeleted) setNotice(tr("grid.restoredRows", { existingCount: existing.length }));
          break;
        }
        case "revert_rows": {
          const fresh = rows.filter((r) => r >= loaded.length).map((r) => rowEdits.inserts[r - loaded.length]?.id).filter(Boolean) as string[];
          onEdit((all) =>
            all.map((e, s) => {
              const keys = rows.filter((r) => r < loaded.length && sources[s]?.keys[r]).map((r) => sources[s].keys[r]!);
              const out = revertRows(e, keys);
              return s === rowSource ? removeNewRows(out, fresh) : out;
            }),
          );
          break;
        }
        case "set_null":
        case "set_default": {
          const cells = cellsOf(selection);
          if (cells.length === 0) return setNotice(tr("grid.selectCellsFirst"));
          const items: { loc: Item; value: EditValue }[] = [];
          let skipped = 0;
          for (const loc of cells) {
            const i = info(loc);
            if (!i || i.readOnly) continue;
            const ok = cmd === "set_null" ? i.column.nullable : canDefault(i);
            if (!ok) skipped++;
            else items.push({ loc, value: { kind: cmd === "set_null" ? "null" : "default" } });
          }
          if (items.length) applyValues(items);
          if (skipped) setNotice(tr("grid.cellsSkipped", { skipped, reason: cmd === "set_null" ? tr("grid.dontAllowNULL") : tr("grid.haveNoDefault") }));
          break;
        }
      }
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [tableEditable, notEditable, saving, selection, rowCount, rowSource, edit, onEdit, columns, editCols, colReadOnly, colSource, colNames, shownValue, loaded.length, sources, rowEdits, info, applyValues],
  );

  const locate = useCallback(
    (ref: ChangeRef, source = 0) => {
      const row = rowOfRef(ref, source);
      if (row < 0) {
        setNotice(tr("grid.rowFailedIsntPage"));
        return;
      }
      select(selection.current?.cell[0] ?? 0, row);
      grid.current?.focus();
    },
    [rowOfRef, select, selection],
  );

  // The failing row comes into view by itself.
  useEffect(() => {
    if (failed) locate(failed.ref, failed.source);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [failed]);

  const followSelected = useCallback(() => {
    const cell = selection.current?.cell;
    if (!follow || !cell) return setNotice(tr("grid.selectCellForeignKeyColumn"));
    const [col, row] = cell;
    if (row >= loaded.length) return setNotice(tr("grid.newRowsArentSavedYet"));
    const targets = follow.targets(row, col);
    const t = targets.find((x) => x.direction === "out" && x.filter) ?? targets.find((x) => x.filter);
    if (t) follow.open(t);
    else setNotice(targets[0]?.disabled ?? tr("grid.columnHasNoForeignKey"));
  }, [follow, selection, loaded.length]);

  useEffect(
    // Next to the view's own actions (a query tab's editor), not instead of them.
    () => registerGridActions(tabId, { command, locate, follow: followSelected }),
    [tabId, command, locate, followSelected],
  );

  // ---- Clipboard -------------------------------------------------------------------------

  const copy = useCallback(() => {
    const area = selectedArea(selection, columns.length, rowCount);
    if (!area) return;
    const text = toTsv(area.rows.map((row) => area.cols.map((col) => copyText(shownValue(col, row).value))));
    void writeText(text).catch(() => navigator.clipboard?.writeText(text));
  }, [selection, columns, rowCount, shownValue]);

  /** "Copy as": the selection with pending edits applied (DEFAULT / unset → NULL). */
  const copyAsData = (): CopyData | null => {
    const area = selectedArea(selection, columns.length, rowCount);
    if (!area) return null;
    const cell = (v: Shown): Cell => (v === undefined ? null : isEdit(v) ? (v.kind === "text" ? v.value : null) : v);
    return {
      columns: area.cols.map((c) => ({ name: columns[c].name, typeName: columns[c].typeName })),
      rows: area.rows.map((row) => area.cols.map((col) => cell(shownValue(col, row).value))),
    };
  };

  const paste = useCallback(async () => {
    if (!editable) {
      setNotice(saving ? tr("common.saving") : notEditable);
      return;
    }
    const target: Item | null =
      selection.current?.cell ?? (selection.rows.length > 0 ? [0, selection.rows.first()!] : null);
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
    const items: { loc: Item; value: EditValue }[] = [];
    let invalid = 0;
    let skipped = 0;
    const put = (col: number, row: number, raw: string) => {
      const ec = editCols[col];
      if (!ec || colReadOnly[col] || (row < loaded.length && readOnlyReason(col, row))) return void skipped++;
      if (row >= loaded.length && (rowSource === null || colSource[col] !== rowSource)) return void skipped++;
      const v = pastedValue(ec, raw, dialect);
      if (v === "invalid") invalid++;
      else if (v === null) skipped++;
      else items.push({ loc: [col, row], value: v });
    };
    const range = selection.current?.range;
    let extra = 0;
    if (data.length === 1 && data[0].length === 1 && range && range.width * range.height > 1) {
      // One value into a selected block: fill it.
      for (const [col, row] of cellsOf(selection)) put(col, row, data[0][0]);
    } else {
      data.forEach((values, dr) => {
        const row = target[1] + dr;
        values.forEach((raw, dc) => {
          const col = target[0] + dc;
          if (col < columns.length) put(col, row, raw);
        });
        if (rowSource !== null) extra = Math.max(extra, row - rowCount + 1);
      });
    }
    applyValues(items, extra);
    const parts: string[] = [];
    if (extra > 0) parts.push(tr("grid.rowsAdded", { extra }));
    if (invalid) parts.push(tr("grid.valuesDontMatchColumnType", { invalid }));
    if (skipped) parts.push(tr("grid.readOnlyRequiredCellsWere", { skipped }));
    if (parts.length) setNotice(parts.join(tr("common.semiSep")));
  }, [editable, saving, notEditable, selection, editCols, colReadOnly, colSource, rowSource, loaded.length, readOnlyReason, dialect, columns.length, rowCount, applyValues]);

  /** Where text typed over the selected cell shows; null when that cell does not take text. */
  const typingTarget = (): Rectangle | null => {
    if (!editable) return null;
    const cell = selection.current?.cell;
    const box = cell && grid.current?.getBounds(cell[0], cell[1]);
    const host = wrapper.current?.getBoundingClientRect();
    if (!cell || !box || !host) return null;
    const i = info(cell);
    if (!i || i.readOnly || i.column.editor === "bool" || i.column.editor === "enum" || i.column.editor === "set") return null;
    return { x: box.x - host.x, y: box.y - host.y, width: box.width, height: box.height };
  };

  const typing = useGridTyping({
    wrapper,
    grid,
    editable,
    target: typingTarget,
    onCopy: copy,
    onPaste: () => void paste(),
  });
  const typingRef = useRef(typing);
  typingRef.current = typing;

  const onDelete = useCallback(
    (sel: GridSelection) => {
      if (!sel.current && sel.rows.length > 0) {
        command("delete_rows");
        return false;
      }
      const items: { loc: Item; value: EditValue }[] = [];
      for (const loc of cellsOf(sel)) {
        const ec = editCols[loc[0]];
        const v = ec && !readOnlyReason(loc[0], loc[1]) ? clearedValue(ec) : null;
        if (v) items.push({ loc, value: v });
      }
      if (items.length) applyValues(items);
      return false;
    },
    [command, editCols, readOnlyReason, applyValues],
  );

  // ---- Editors ---------------------------------------------------------------------------

  const latest = useRef({ info, openModal: (loc: Item, text?: string) => setModal({ loc, text }) });
  latest.current = { info, openModal: (loc: Item, text?: string) => setModal({ loc, text }) };
  const editApi = useMemo<GridEditApi>(
    () => ({
      info: (loc) => latest.current.info(loc),
      openModal: (loc, text) => latest.current.openModal([loc[0], loc[1]], text),
      typed: () => typingRef.current.typed(),
      typedTaken: () => typingRef.current.typedTaken(),
    }),
    [],
  );

  const provideEditor = useCallback<ProvideEditorCallback<GridCell>>((cell) => {
    const loc = (cell as EditCell).loc;
    const i = loc ? latest.current.info(loc) : null;
    if (!i) return undefined;
    const editor = (needsModal(i) ? ModalLauncher : InlineEditor) as unknown as ProvideEditorComponent<GridCell>;
    return needsModal(i) ? { editor, disablePadding: true, disableStyling: true } : { editor, disablePadding: true };
  }, []);

  const modalInfo = modal ? info(modal.loc) : null;
  const loadHex = useCallback(async (): Promise<CellHex> => {
    if (!modal) throw new Error("no cell");
    const [col, row] = modal.loc;
    const v = shownValue(col, row).value;
    if (v === undefined || v === null) return { null: true, len: 0, hex: "" };
    const key = row < loaded.length ? keyAt(col, row) : null;
    const s = colSource[col];
    if (!key || s === null || !editCols[col]) {
      // No key to read it again by: the preview the page has.
      if (typeof v === "object" && "blob" in v) return { null: false, len: v.blob.len, hex: v.blob.hex };
      return { null: false, len: 0, hex: "" };
    }
    return readHex(s, key, colNames[col]);
  }, [modal, shownValue, loaded.length, keyAt, colSource, editCols, colNames, readHex]);

  // ---- Context menu ----------------------------------------------------------------------

  const menuInfo = menuCell ? info(menuCell) : null;
  const menuRows = menuCell ? rowsOf(selection) : [];
  const menuAllDeleted = menuRows.length > 0 && menuRows.every((r) => deletedRow(r));
  const menuChanged = menuRows.some((r) => {
    if (r >= loaded.length) return true;
    return sources.some((src, s) => {
      const id = src.keyIds[r];
      return !!id && !!edits[s] && (id in edits[s].updates || id in edits[s].deletes);
    });
  });
  const rowsEditable = editable && rowSource !== null;
  const menuFollow =
    follow && menuCell && menuCell[1] < loaded.length
      ? follow
          .targets(menuCell[1], menuCell[0])
          .sort((a, b) => (a.direction === b.direction ? 0 : a.direction === "out" ? -1 : 1))
          .slice(0, 10)
      : [];

  if (columns.length === 0) return null;

  return (
    <GridEditContext.Provider value={editApi}>
      <ContextMenu onOpenChange={(o) => !o && setMenuCell(null)}>
        <ContextMenuTrigger asChild>
          <div
            ref={wrapper}
            data-edit-grid=""
            className="relative size-full"
            onKeyDownCapture={typing.onKeyDownCapture}
            onMouseLeave={() => {
              setHeaderTip(null);
              setNoteTip(null);
            }}
            onFocusCapture={typing.onFocusCapture}
            onContextMenu={(e) => {
              // Only cells have a menu (Glide reports the cell first).
              if (!menuTarget.current) {
                e.preventDefault();
                return;
              }
              setMenuCell(menuTarget.current);
              menuTarget.current = null;
              setNoteTip(null);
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
              onHeaderClicked={onSort ? (col) => onSort(columns[col].name) : undefined}
              {...(headerHints ? { drawHeader, onItemHovered } : {})}
              {...(notes || display ? { onItemHovered: onNoteHovered } : {})}
              onVisibleRegionChanged={(r) => {
                // A tip stays with its cell: scrolled away, it goes (1.15.0).
                setNoteTip(null);
                display?.onVisible?.(r.y, r.y + r.height);
              }}
              gridSelection={selection}
              onGridSelectionChange={setSelection}
              cellActivationBehavior="double-click"
              onCellsEdited={onCellsEdited}
              provideEditor={provideEditor}
              onDelete={onDelete}
              onCellContextMenu={(cell) => {
                menuTarget.current = cell;
              }}
              onCellClicked={(cell, e) => {
                const [col, row] = cell;
                if (!follow?.columns.has(col) || row >= loaded.length || loaded[row]?.[col] === null) return;
                const right = columns[col]?.kind === "number";
                const hit = right ? e.localEventX <= ARROW_W : e.localEventX >= e.bounds.width - ARROW_W;
                if (!hit) return;
                const t = follow.targets(row, col).find((x) => x.direction === "out" && x.filter);
                if (t) follow.open(t);
              }}
              getRowThemeOverride={getRowThemeOverride}
              drawCell={drawCell}
              highlightRegions={highlights}
              keybindings={{ copy: false, paste: false, cut: false, search: false, selectAll: true, delete: true }}
              overscrollX={0}
            />
            {typing.typingField}
            {headerHints && headerTip && (
              <div
                className="pointer-events-none absolute z-20 max-w-80 rounded-md border border-border bg-popover px-2 py-1 text-xs leading-relaxed text-popover-foreground shadow-popover"
                style={{ left: Math.max(4, headerTip.x), top: headerTip.y }}
              >
                {headerTipText(headerTip.col)}
              </div>
            )}
            {noteTip && !(headerHints && headerTip) && (
              <div
                className="pointer-events-none absolute z-20 max-w-80 rounded-md border border-border bg-popover px-2 py-1 text-xs leading-relaxed whitespace-pre-line text-popover-foreground shadow-popover"
                style={{ left: Math.max(4, noteTip.x), top: noteTip.y }}
              >
                {noteTip.text}
              </div>
            )}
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
            {menuFollow.length > 0 && (
              <>
                {menuFollow.map((t, i) => (
                  <ContextMenuItem
                    key={i}
                    disabled={!t.filter}
                    shortcut={i === 0 && t.filter ? "⌘J" : undefined}
                    onSelect={() => follow?.open(t)}
                    title={t.disabled ?? (t.virtual ? tr("grid.virtualRelationERDiagram") : undefined)}
                  >
                    {t.direction === "out" ? <ArrowUpRight /> : <ArrowDownLeft />}
                    <span className="truncate">
                      {t.direction === "out" ? tr("grid.go") : tr("grid.rowsReference")}
                      {t.label}
                      {t.virtual ? tr("grid.virtual") : ""}
                    </span>
                  </ContextMenuItem>
                ))}
                <ContextMenuSeparator />
              </>
            )}
            {display?.menu && menuCell[1] < loaded.length && display.menu(menuCell[0], menuCell[1], loaded[menuCell[1]]?.[menuCell[0]])}
            <ContextMenuItem onSelect={() => setModal({ loc: menuCell })}>
              <Braces />
              {menuInfo.readOnly || menuInfo.column.editor === "binary" ? tr("grid.viewFullContent") : tr("grid.editLargeEditor")}
            </ContextMenuItem>
            <ContextMenuItem
              disabled={!!menuInfo.readOnly || !menuInfo.column.nullable}
              shortcut={SHORTCUT_LABELS.set_null}
              onSelect={() => command("set_null")}
            >
              <Eraser />
              {tr("grid.setNULL")}</ContextMenuItem>
            <ContextMenuItem
              disabled={!!menuInfo.readOnly || !canDefault(menuInfo)}
              shortcut={SHORTCUT_LABELS.set_default}
              onSelect={() => command("set_default")}
            >
              <RotateCcw />
              {tr("grid.setDEFAULT")}</ContextMenuItem>
            <ContextMenuSeparator />
            <ContextMenuItem shortcut="⌘C" onSelect={copy}>
              <Copy />
              {tr("grid.copy")}</ContextMenuItem>
            <CopyAsSub data={copyAsData} dialect={dialect} table={tableName} notify={setNotice} />
            <ContextMenuItem shortcut="⌘V" disabled={!editable} onSelect={() => void paste()}>
              <ClipboardPaste />
              {tr("grid.paste")}</ContextMenuItem>
            <ContextMenuSeparator />
            <ContextMenuItem disabled={!rowsEditable} shortcut={SHORTCUT_LABELS.add_row} onSelect={() => command("add_row")}>
              <Plus />
              {tr("palette.addRow")}</ContextMenuItem>
            <ContextMenuItem
              disabled={!rowsEditable}
              shortcut={SHORTCUT_LABELS.duplicate_row}
              onSelect={() => command("duplicate_row")}
            >
              <CopyPlus />
              {tr("grid.duplicateRow", { rows: menuRows.length > 1 ? tr("grid.rows", { menuRowsCount: menuRows.length }) : "" })}
            </ContextMenuItem>
            <ContextMenuItem
              disabled={!rowsEditable}
              destructive={!menuAllDeleted}
              shortcut={SHORTCUT_LABELS.delete_rows}
              onSelect={() => command("delete_rows")}
            >
              <Trash2 />
              {menuAllDeleted ? tr("grid.restoreRow") : tr("grid.deleteRow")}
              {menuRows.length > 1 ? tr("grid.rows", { menuRowsCount: menuRows.length }) : ""}
            </ContextMenuItem>
            <ContextMenuItem disabled={!editable || !menuChanged} onSelect={() => command("revert_rows")}>
              <Undo2 />
              {tr("grid.revertChanges", { rows: menuRows.length > 1 ? tr("grid.rows", { menuRowsCount: menuRows.length }) : "" })}
            </ContextMenuItem>
            {onExportAll && (
              <>
                <ContextMenuSeparator />
                <ContextMenuItem onSelect={onExportAll}>
                  <Download />
                  {tr("grid.exportAllResults")}</ContextMenuItem>
              </>
            )}
          </ContextMenuContent>
        )}
      </ContextMenu>
      {modal && modalInfo && (
        <CellModal
          info={modalInfo}
          text={modal.text}
          loadHex={loadHex}
          onClose={() => {
            setModal(null);
            requestAnimationFrame(() => grid.current?.focus());
          }}
          onSave={(v) => {
            applyValues([{ loc: modal.loc, value: v }]);
            setModal(null);
            requestAnimationFrame(() => grid.current?.focus());
          }}
        />
      )}
    </GridEditContext.Provider>
  );
}

function joinTips(a: string | undefined, b: string | undefined): string | undefined {
  return a && b ? `${a}\n${b}` : (a ?? b);
}

/** A foreign key's name in grey beside the value, where there is room (`42 · 张三`). */
function drawSide(
  ctx: CanvasRenderingContext2D,
  rect: Rectangle,
  text: string,
  side: string,
  right: boolean,
  arrow: boolean,
  bg: string,
  color: string,
) {
  ctx.save();
  ctx.font = `12px ${FONT_FAMILY}`;
  const used = ctx.measureText(text).width + 16 + (arrow ? ARROW_W : 0);
  const room = rect.width - used - 12;
  if (room < 24) return ctx.restore();
  let label = side;
  ctx.font = `11.5px ${FONT_FAMILY}`;
  if (ctx.measureText(label).width > room) {
    while (label.length > 1 && ctx.measureText(`${label}…`).width > room) label = label.slice(0, -1);
    label = `${label}…`;
  }
  const w = ctx.measureText(label).width;
  const x = right ? rect.x + (arrow ? ARROW_W : 0) + 6 : rect.x + rect.width - (arrow ? ARROW_W : 0) - 6 - w;
  ctx.fillStyle = bg;
  ctx.fillRect(x - 3, rect.y + 2, w + 6, rect.height - 4);
  ctx.fillStyle = color;
  ctx.textBaseline = "middle";
  ctx.fillText(label, x, rect.y + rect.height / 2 + 0.5);
  ctx.restore();
}
