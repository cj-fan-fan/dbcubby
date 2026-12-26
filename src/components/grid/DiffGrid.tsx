// The grid of differing rows, shared by the data comparison (source / target) and the result
// comparison (left / right): a changed row shows its two lines one under the other with the
// differing cells highlighted; rows on one side only are tinted (green added, red removed).
// The grid's own CSS is imported here too: the data comparison can be the first grid opened.
import "@glideapps/glide-data-grid/dist/index.css";

import {
  CompactSelection,
  DataEditor,
  type GridCell,
  GridCellKind,
  type GridColumn,
  GridColumnIcon,
  type GridSelection,
  type Item,
  type Theme,
} from "@glideapps/glide-data-grid";
import { useCallback, useMemo, useState } from "react";

import { useColorScheme } from "@/hooks/useColorScheme";
import { DIFFERENT, gridLines, ONLY_SOURCE, ONLY_TARGET, type RowOut } from "@/lib/dataDiff";
import type { ValueKind } from "@/lib/types";

import { darkTheme, displayText, ICONS, lightTheme } from "./gridTheme";
import { tr } from "@/i18n";

const TINT = {
  light: { insert: "#e3f5e9", delete: "#fbe4e4", changed: "#ffe7a8", tgt: "#fafafb" },
  dark: { insert: "#1f3a2a", delete: "#45252a", changed: "#5c4710", tgt: "#222225" },
};

export interface DiffGridColumn {
  name: string;
  kind: ValueKind;
  key: boolean;
}

export interface DiffGridProps {
  columns: DiffGridColumn[];
  rows: RowOut[];
  /** Text of the kind column for a line (`first`: the row's first line). */
  kindText: (row: RowOut, side: "src" | "tgt", first: boolean) => string;
  /** Which tint rows on one side only get: the source side as added (data sync) or removed. */
  sourceTint: "insert" | "delete";
  /** A checkbox column to pick rows (the data comparison's 同步). */
  onPick?: (seq: number, on: boolean) => void;
}

export function DiffGrid({ columns: cols, rows, kindText, sourceTint, onPick }: DiffGridProps) {
  const scheme = useColorScheme();
  const theme = scheme === "dark" ? darkTheme : lightTheme;
  const tint = TINT[scheme];
  const lines = useMemo(() => gridLines(rows), [rows]);
  const [widths, setWidths] = useState<Record<string, number>>({});
  const [selection, setSelection] = useState<GridSelection>({ columns: CompactSelection.empty(), rows: CompactSelection.empty() });
  const lead = onPick ? 2 : 1;

  // Widths from the names and the first values (capped).
  const auto = useMemo(
    () =>
      cols.map((c, i) => {
        let n = c.name.length + 4;
        for (const l of lines.slice(0, 60)) {
          const v = (l.side === "src" ? l.row.src : l.row.tgt)?.[i];
          if (v !== undefined) n = Math.max(n, displayText(v ?? null).length);
        }
        return Math.min(300, Math.max(72, n * 7.2 + 24));
      }),
    [cols, lines],
  );

  const columns: GridColumn[] = useMemo(
    () => [
      ...(onPick ? [{ title: tr("grid.sync"), id: "_pick", width: 48 }] : []),
      { title: "", id: "_kind", width: 82 },
      ...cols.map((c, i) => ({
        title: c.name,
        id: c.name,
        width: widths[c.name] ?? auto[i],
        icon: c.key ? GridColumnIcon.HeaderRowID : ICONS[c.kind],
      })),
    ],
    [cols, widths, auto, onPick],
  );

  const getCellContent = useCallback(
    ([col, row]: Item): GridCell => {
      const line = lines[row];
      if (!line) return { kind: GridCellKind.Text, data: "", displayData: "", allowOverlay: false };
      const r = line.row;
      if (onPick && col === 0) {
        if (!line.first) return { kind: GridCellKind.Text, data: "", displayData: "", allowOverlay: false };
        return { kind: GridCellKind.Boolean, data: r.picked, allowOverlay: false, readonly: false };
      }
      if (col === lead - 1) {
        const text = kindText(r, line.side, line.first);
        return { kind: GridCellKind.Text, data: text, displayData: text, allowOverlay: false, themeOverride: { textDark: theme.textMedium } };
      }
      const i = col - lead;
      const values = line.side === "src" ? r.src : r.tgt;
      const v = values ? values[i] : null;
      const text = values ? displayText(v ?? null) : "";
      const changed = r.kind === DIFFERENT && r.cols.includes(i);
      const override: Partial<Theme> = {};
      if (changed) override.bgCell = tint.changed;
      // The second line of a changed row: only its differing cells stand out.
      if (v === null || (r.kind === DIFFERENT && line.side === "tgt" && !changed)) override.textDark = theme.textLight;
      return {
        kind: GridCellKind.Text,
        data: typeof v === "string" ? v : text,
        displayData: text,
        allowOverlay: true,
        readonly: true,
        themeOverride: Object.keys(override).length ? override : undefined,
      };
    },
    [lines, theme, tint, kindText, lead, onPick],
  );

  const getRowThemeOverride = useCallback(
    (row: number): Partial<Theme> | undefined => {
      const line = lines[row];
      if (!line) return undefined;
      const other = sourceTint === "insert" ? "delete" : "insert";
      if (line.row.kind === ONLY_SOURCE) return { bgCell: tint[sourceTint] };
      if (line.row.kind === ONLY_TARGET) return { bgCell: tint[other] };
      return line.side === "tgt" ? { bgCell: tint.tgt } : undefined;
    },
    [lines, tint, sourceTint],
  );

  return (
    <DataEditor
      theme={theme}
      columns={columns}
      rows={lines.length}
      getCellContent={getCellContent}
      getRowThemeOverride={getRowThemeOverride}
      getCellsForSelection
      onCellEdited={([col, row], v) => {
        const line = lines[row];
        if (onPick && col === 0 && line && v.kind === GridCellKind.Boolean) onPick(line.row.seq, !!v.data);
      }}
      rowMarkers="none"
      freezeColumns={lead}
      smoothScrollX
      smoothScrollY
      rowHeight={24}
      headerHeight={28}
      minColumnWidth={40}
      maxColumnWidth={1200}
      width="100%"
      height="100%"
      gridSelection={selection}
      onGridSelectionChange={setSelection}
      onColumnResize={(c, w) => setWidths((x) => ({ ...x, [c.id as string]: w }))}
    />
  );
}
