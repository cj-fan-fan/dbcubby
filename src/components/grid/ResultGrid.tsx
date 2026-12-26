import "@glideapps/glide-data-grid/dist/index.css";

import {
  CompactSelection,
  DataEditor,
  type GridCell,
  GridCellKind,
  type GridColumn,
  type GridSelection,
  type Item,
} from "@glideapps/glide-data-grid";
import { writeText } from "@/lib/clipboard";
import { Copy, Download } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { type CopyData, CopyAsSub } from "@/components/transfer/CopyAsMenu";
import { ContextMenu, ContextMenuContent, ContextMenuItem, ContextMenuSeparator, ContextMenuTrigger } from "@/components/ui/context-menu";
import { useColorScheme } from "@/hooks/useColorScheme";
import { toTsv } from "@/lib/tableEdit";
import type { DbKind, QueryResult, SortSpec } from "@/lib/types";

import { darkTheme, displayText, estimateWidths, ICONS, lightTheme, prettyJson } from "./gridTheme";
import { tr } from "@/i18n";
import { cellAlign } from "./align";

interface Props {
  result: QueryResult;
  sort?: SortSpec | null;
  /** Header click → sort by that column (table tabs). */
  onSort?: (column: string) => void;
  /** Row number of the first row (table pages start at offset + 1). */
  rowOffset?: number;
  /** Called with the row of the focused cell (`null` when nothing is selected). */
  onSelectRow?: (row: number | null) => void;
  /** Double-click / Enter on a row; replaces the cell viewer overlay. */
  onRowActivated?: (row: number) => void;
  /** Full text for the cell viewer (e.g. pretty JSON of a nested document). */
  getDetail?: (row: number, col: number) => string | undefined;
  /** Right-click menu with "copy as" in this dialect's SQL / types. */
  dialect?: DbKind;
  /** Right-click menu: "export all rows…". */
  onExportAll?: () => void;
}

const EMPTY_SELECTION: GridSelection = { columns: CompactSelection.empty(), rows: CompactSelection.empty() };

/** The rows and columns a selection covers: whole rows, whole columns or a cell range. */
export function selectedArea(sel: GridSelection, columnCount: number, rowCount: number): { rows: number[]; cols: number[] } | null {
  const all = (n: number) => Array.from({ length: n }, (_, i) => i);
  const r = sel.current?.range;
  if (r) return { rows: all(r.height).map((i) => r.y + i), cols: all(r.width).map((i) => r.x + i) };
  if (sel.rows.length > 0) return { rows: sel.rows.toArray(), cols: all(columnCount) };
  if (sel.columns.length > 0) return { rows: all(rowCount), cols: sel.columns.toArray() };
  return null;
}

function covers(sel: GridSelection, [col, row]: Item): boolean {
  const r = sel.current?.range;
  if (r && col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height) return true;
  return sel.rows.hasIndex(row) || sel.columns.hasIndex(col);
}

export function ResultGrid({
  result,
  sort,
  onSort,
  rowOffset = 0,
  onSelectRow,
  onRowActivated,
  getDetail,
  dialect,
  onExportAll,
}: Props) {
  const [selection, setSelection] = useState<GridSelection>(EMPTY_SELECTION);
  const [notice, setNotice] = useState<string | null>(null);
  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(null), 4500);
    return () => window.clearTimeout(t);
  }, [notice]);
  const menuTarget = useRef<Item | null>(null);
  // A new result clears the selection (the rows it pointed at are gone).
  useEffect(() => {
    setSelection(EMPTY_SELECTION);
    onSelectRow?.(null);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [result]);
  const scheme = useColorScheme();
  const theme = scheme === "dark" ? darkTheme : lightTheme;
  const { columns, rows } = result;
  const signature = columns.map((c) => c.name).join("\u0000");

  const [widths, setWidths] = useState<number[]>(() => estimateWidths(columns, rows));
  // New column set, or the first rows of a result that started empty → new widths (keep
  // user resizes while only rows change).
  const hasRows = rows.length > 0;
  // eslint-disable-next-line react-hooks/exhaustive-deps
  useEffect(() => setWidths(estimateWidths(columns, rows)), [signature, hasRows]);

  const gridColumns = useMemo<GridColumn[]>(
    () =>
      columns.map((c, i) => {
        const arrow = sort?.column === c.name ? (sort.descending ? "  ↓" : "  ↑") : "";
        return {
          id: `${i}`,
          title: c.name + arrow,
          width: widths[i] ?? 120,
          icon: ICONS[c.kind],
        };
      }),
    [columns, widths, sort],
  );

  const nullColor = theme.textLight!;
  const blobColor = theme.textMedium!;

  const getCellContent = useCallback(
    ([col, row]: Item): GridCell => {
      const v = rows[row]?.[col];
      const kind = columns[col]?.kind;
      if (v === undefined) {
        // Field missing in this document: nothing, unlike NULL.
        return { kind: GridCellKind.Text, data: "", displayData: "", allowOverlay: false };
      }
      if (v === null) {
        return {
          kind: GridCellKind.Text,
          data: "",
          displayData: "NULL",
          allowOverlay: false,
          contentAlign: cellAlign(kind === "number"),
          themeOverride: { textDark: nullColor, baseFontStyle: "italic 11.5px" },
        };
      }
      if (typeof v === "string") {
        return {
          kind: GridCellKind.Text,
          data: getDetail?.(row, col) ?? (kind === "json" ? prettyJson(v) : v),
          displayData: displayText(v),
          allowOverlay: !onRowActivated,
          readonly: true,
          contentAlign: cellAlign(kind === "number"),
        };
      }
      const text = displayText(v);
      return {
        kind: GridCellKind.Text,
        data: text,
        displayData: text,
        allowOverlay: !onRowActivated,
        readonly: true,
        themeOverride: { textDark: blobColor },
      };
    },
    [rows, columns, nullColor, blobColor, getDetail, onRowActivated],
  );

  const onColumnResize = useCallback((_c: GridColumn, size: number, index: number) => {
    setWidths((w) => {
      const next = w.slice();
      next[index] = size;
      return next;
    });
  }, []);

  const changeSelection = useCallback(
    (s: GridSelection) => {
      setSelection(s);
      onSelectRow?.(s.current?.cell[1] ?? s.rows.first() ?? null);
    },
    [onSelectRow],
  );

  const area = () => selectedArea(selection, columns.length, rows.length);
  const copyData = (): CopyData | null => {
    const a = area();
    if (!a) return null;
    return {
      columns: a.cols.map((c) => ({ name: columns[c].name, typeName: columns[c].typeName })),
      rows: a.rows.map((r) => a.cols.map((c) => rows[r]?.[c] ?? null)),
    };
  };
  const copyPlain = () => {
    const a = area();
    if (!a) return;
    const text = toTsv(a.rows.map((r) => a.cols.map((c) => {
      const v = rows[r]?.[c];
      return v === null || v === undefined ? "" : typeof v === "string" ? v : displayText(v);
    })));
    void writeText(text).catch(() => navigator.clipboard?.writeText(text));
  };
  const menu = !!dialect || !!onExportAll;

  if (columns.length === 0) return null;

  const grid = (
    <DataEditor
      key={signature}
      theme={theme}
      columns={gridColumns}
      rows={rows.length}
      getCellContent={getCellContent}
      getCellsForSelection
      rowMarkers={{ kind: "number", startIndex: rowOffset + 1, width: Math.max(36, String(rowOffset + rows.length).length * 7 + 16) }}
      smoothScrollX
      smoothScrollY
      rowHeight={24}
      headerHeight={28}
      minColumnWidth={48}
      maxColumnWidth={1200}
      width="100%"
      height="100%"
      onColumnResize={onColumnResize}
      onHeaderClicked={onSort ? (col) => onSort(columns[col].name) : undefined}
      gridSelection={selection}
      onGridSelectionChange={changeSelection}
      {...(menu
        ? {
            onCellContextMenu: (cell: Item) => {
              menuTarget.current = cell;
              // A right-click outside the selection selects that cell first.
              if (!covers(selection, cell)) {
                changeSelection({
                  ...EMPTY_SELECTION,
                  current: { cell, range: { x: cell[0], y: cell[1], width: 1, height: 1 }, rangeStack: [] },
                });
              }
            },
          }
        : {})}
      {...(onRowActivated
        ? {
            cellActivationBehavior: "double-click" as const,
            onCellActivated: ([, row]: Item) => onRowActivated(row),
          }
        : {})}
      keybindings={{ copy: true, selectAll: true }}
      overscrollX={0}
    />
  );
  if (!menu) return grid;

  return (
    <ContextMenu>
      <ContextMenuTrigger asChild>
        <div
          className="relative size-full"
          onContextMenu={(e) => {
            // Only cells have a menu (Glide reports the cell first).
            if (!menuTarget.current) e.preventDefault();
            menuTarget.current = null;
          }}
        >
          {grid}
          {notice && (
            <div className="pointer-events-none absolute inset-x-0 bottom-3 flex justify-center">
              <span className="rounded-full border border-border bg-popover px-3 py-1 text-xs text-muted-foreground shadow-popover">
                {notice}
              </span>
            </div>
          )}
        </div>
      </ContextMenuTrigger>
      <ContextMenuContent className="min-w-52">
        <ContextMenuItem shortcut="⌘C" onSelect={copyPlain}>
          <Copy />
          {tr("grid.copy")}</ContextMenuItem>
        {dialect && <CopyAsSub data={copyData} dialect={dialect} table={null} notify={setNotice} />}
        {onExportAll && (
          <>
            <ContextMenuSeparator />
            <ContextMenuItem onSelect={onExportAll}>
              <Download />
              {tr("grid.exportAllResults")}</ContextMenuItem>
          </>
        )}
      </ContextMenuContent>
    </ContextMenu>
  );
}
