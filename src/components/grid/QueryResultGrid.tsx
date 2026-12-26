// A query result in the shared editable grid: columns from tables whose key is in the
// result can be edited (see `ResultEditInfo`); the rest stays read-only, with the reason.
import { useCallback, useEffect, useMemo } from "react";
import { useShallow } from "zustand/react/shallow";

import { api } from "@/lib/api";
import { resultFollow } from "@/lib/fkJump";
import { frozen, resultModel } from "@/lib/resultEdit";
import type { Edits } from "@/lib/tableEdit";
import type { CellValue, DbKind, QueryResult } from "@/lib/types";
import { schemasKey, useConnections } from "@/stores/connections";
import { movedWhy, type QueryTab, type ResultEdit, resultMoved, type ResultSaveError, useTabs } from "@/stores/tabs";

import { EditGrid, type GridFollow } from "./EditGrid";

interface Props {
  tabId: string;
  index: number;
  result: QueryResult;
  edit: ResultEdit & { info: NonNullable<ResultEdit["info"]> };
  saving: boolean;
  saveError: ResultSaveError | null;
  dialect: DbKind;
  onExportAll?: () => void;
}

export function QueryResultGrid({ tabId, index, result, edit, saving, saveError, dialect, onExportAll }: Props) {
  const connId = useTabs((s) => s.tabs.find((t) => t.id === tabId)?.connId ?? null);
  const now = useConnections((s) => (connId ? s.places[connId] : undefined));
  // Read before the connection was changed to lead elsewhere: to look at and copy only.
  const moved = useTabs((s) => {
    const t = s.tabs.find((x): x is QueryTab => x.id === tabId && x.kind === "query");
    return !!t && resultMoved(t, result.place, now);
  });
  const model = useMemo(() => {
    const m = resultModel(edit.info, result);
    return moved && connId ? frozen(m, movedWhy(result.place, connId)) : m;
  }, [edit.info, result, moved, connId]);
  const failed = useMemo(
    () =>
      saveError?.ref && saveError.result === index && saveError.source !== null
        ? { source: saveError.source, ref: saveError.ref }
        : null,
    [saveError, index],
  );
  const onEdit = useCallback(
    (fn: (e: Edits[]) => Edits[]) => useTabs.getState().editResult(tabId, index, fn),
    [tabId, index],
  );
  const loadHex = useCallback(
    (source: number, key: CellValue[], column: string) => {
      if (moved && connId) return Promise.reject({ kind: "config", message: movedWhy(result.place, connId) });
      const table = model.sources[source].table;
      return useTabs.getState().session(tabId, (sid) => api.resultCellHex(sid, table, key, column));
    },
    [tabId, model, moved, connId, result.place],
  );
  // 跳到关联行: only for columns the origin analysis is sure of (see `resultFollow`).
  const databases = useMemo(
    () => [...new Set(edit.info.sources.filter((s) => s.certain).map((s) => s.table.database))],
    [edit.info],
  );
  const links = useConnections(
    useShallow((s) => (connId ? databases.map((db) => s.links[schemasKey(connId, db)]) : [])),
  );
  useEffect(() => {
    if (!connId || (dialect !== "mysql" && dialect !== "postgres" && dialect !== "sqlite")) return;
    for (const db of databases) void useConnections.getState().loadLinks(connId, db);
  }, [connId, databases, dialect]);
  const follow = useMemo<GridFollow | undefined>(() => {
    if (!connId || links.every((l) => !l || l.length === 0)) return undefined;
    const f = resultFollow(edit.info, dialect, (t) => links[databases.indexOf(t.database)]);
    return {
      columns: f.columns,
      targets: (row, col) => f.targets(result.rows[row] ?? [], col),
      open: (t) => {
        if (t.filter) useTabs.getState().openTable(connId, t.table, { filter: t.filter, from: result.place });
      },
    };
  }, [connId, links, databases, edit.info, dialect, result]);
  const single = model.sources.length === 1 ? model.sources[0].table.name : null;
  return (
    <EditGrid
      follow={follow}
      tabId={tabId}
      dialect={dialect}
      result={result}
      model={model}
      edits={edit.edits}
      saving={saving}
      failed={failed}
      onEdit={onEdit}
      loadHex={loadHex}
      headerHints
      tableName={single}
      onExportAll={onExportAll}
    />
  );
}
