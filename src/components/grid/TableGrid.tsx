// The table tab's grid: one page of the table, edited through the shared `EditGrid`.
import { useCallback, useEffect, useMemo } from "react";

import { api } from "@/lib/api";
import { followTargets, linkedColumns } from "@/lib/fkJump";
import { type EditModel, frozen } from "@/lib/resultEdit";
import { type Edits, keyId, keyPositions, rowKeys } from "@/lib/tableEdit";
import type { CellValue, DbKind } from "@/lib/types";
import { schemasKey, useConnections } from "@/stores/connections";
import { movedWhy, tabMoved, type TableTab, useTabs } from "@/stores/tabs";

import { useNotes } from "@/stores/notes";

import { EditGrid, type GridFollow, type GridNotes } from "./EditGrid";
import { useNoviceDisplay } from "./noviceDisplay";
import { tr } from "@/i18n";

export type { TableCommand, TableGridActions } from "./EditGrid";

interface Props {
  tab: TableTab;
  dialect: DbKind;
  /** Row number of the first row of the page, minus one. */
  rowOffset: number;
  /** Absent while the table is being saved: the header doesn’t sort then. */
  onSort?: (column: string) => void;
  /** Simple mode before 「编辑」: shown read-only (1.15.0). */
  locked?: boolean;
}

/** The table as the shared grid's single source. */
export function tableModel(tab: TableTab, locked = false): EditModel {
  const result = tab.result!;
  const { meta } = tab;
  const keys = rowKeys(meta, result);
  let reason: string | null = null;
  if (!meta) reason = tab.metaError ? tr("grid.couldntReadTableStructureView", { message: tab.metaError.message }) : tr("grid.readingTableStructure");
  else if (meta.readOnly) reason = meta.readOnly.message;
  else if (keyPositions(meta, result.columns) === null) reason = tr("grid.noKeyColumnLocateRows");
  else if (locked) reason = tr("novice.lockedReason");
  const editCols = result.columns.map((c) => meta?.columns.find((m) => m.name === c.name) ?? null);
  return {
    sources: [{ table: tab.table, meta, readOnly: reason, keys, keyIds: keys.map((k) => (k ? keyId(k) : null)) }],
    colSource: result.columns.map(() => 0),
    editCols,
    colNames: result.columns.map((c) => c.name),
    colReadOnly: editCols.map((ec) => reason ?? (ec ? ec.readOnly : tr("grid.columnIsntTableStructureCant"))),
    rowSource: reason ? null : 0,
    readOnly: reason,
  };
}

export function TableGrid({ tab, dialect, rowOffset, onSort, locked = false }: Props) {
  const now = useConnections((s) => s.places[tab.connId]);
  const moved = tabMoved(tab, now);
  const model = useMemo(
    () => {
      const m = tableModel(tab, locked);
      return moved ? frozen(m, movedWhy(tab.from, tab.connId)) : m;
    },
    [tab.result, tab.meta, tab.metaError, tab.table, locked, moved, tab.from], // eslint-disable-line react-hooks/exhaustive-deps
  );
  const edits = useMemo(() => [tab.edits], [tab.edits]);
  const failed = useMemo(() => (tab.saveError?.ref ? { source: 0, ref: tab.saveError.ref } : null), [tab.saveError]);
  const onEdit = useCallback(
    (fn: (e: Edits[]) => Edits[]) => useTabs.getState().editTable(tab.id, (e) => fn([e])[0]),
    [tab.id],
  );
  const loadHex = useCallback(
    (_source: number, key: CellValue[], column: string) =>
      useTabs.getState().session(tab.id, (sid) => api.tableCellHex(sid, tab.table, key, column)),
    [tab.id, tab.table],
  );
  // 跳到关联行: the database's foreign keys and the ER diagram's virtual relations.
  const links = useConnections((s) => s.links[schemasKey(tab.connId, tab.table.database)]);
  useEffect(() => {
    if (dialect === "mysql" || dialect === "postgres" || dialect === "sqlite") {
      void useConnections.getState().loadLinks(tab.connId, tab.table.database);
    }
    // Again with each page: cached once it worked, retried if the first read failed.
  }, [tab.connId, tab.table.database, dialect, tab.result]);
  const result = tab.result!;
  const follow = useMemo<GridFollow | undefined>(() => {
    if (!links || links.length === 0) return undefined;
    const names = result.columns.map((c) => c.name);
    const linked = linkedColumns(tab.table, dialect, links);
    return {
      columns: new Set(names.flatMap((n, i) => (linked.has(n) ? [i] : []))),
      targets: (row, col) => followTargets(tab.table, dialect, links, names, result.rows[row] ?? [], names[col]),
      open: (t) => {
        if (t.filter) useTabs.getState().openTable(tab.connId, t.table, { filter: t.filter, from: tab.from });
      },
    };
  }, [links, result, tab.table, tab.connId, tab.from, dialect]);
  // The table's notes: column meanings on headers, value meanings on cells.
  const brief = useNotes((s) => s.briefs[`${tab.connId}\u0000${tab.table.database}`]);
  const notes = useMemo<GridNotes | undefined>(() => {
    const t = brief?.table(tab.table.schema ?? null, tab.table.name);
    if (!t?.columns?.length) return undefined;
    const names = result.columns.map((c) => c.name);
    const byName = new Map(t.columns.map((c) => [c.name, c]));
    return {
      column: (col) => {
        const c = byName.get(names[col]);
        return c ? tr("grid.namesColonSummary", { names: names[col], summary: c.summary }) : undefined;
      },
      value: (col, value) => {
        const label = byName.get(names[col])?.values?.find(([v]) => v === value)?.[1];
        return label ? `${value} = ${label}` : undefined;
      },
    };
  }, [brief, result, tab.table]);
  // 新手界面 (1.15.0): foreign keys' names and values in plain words (display only).
  const display = useNoviceDisplay({ tab, dialect, links, brief: brief?.table(tab.table.schema ?? null, tab.table.name), result });
  return (
    <EditGrid
      display={display}
      notes={notes}
      follow={follow}
      tabId={tab.id}
      dialect={dialect}
      result={tab.result!}
      model={model}
      edits={edits}
      saving={tab.saving}
      failed={failed}
      onEdit={onEdit}
      loadHex={loadHex}
      rowOffset={rowOffset}
      sort={tab.sort}
      onSort={onSort}
      tableName={tab.table.name}
    />
  );
}
