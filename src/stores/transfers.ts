// Running and finished transfers (export, import, dump, SQL file) and the dialogs that start
// them. Jobs run in the backend on connections of their own and report through events.
import { listen } from "@tauri-apps/api/event";
import { create } from "zustand";

import { confirmAction } from "@/components/ui/confirm";
import { tr } from "@/i18n";
import { toDbError } from "@/lib/api";
import {
  type DateFormat,
  type Decision,
  type Done,
  type FileSpec,
  type ImportMode,
  type OnError,
  type Progress,
  type Question,
  queryName,
  type RunningJob,
  transferApi,
} from "@/lib/transfer";
import { dbIndex, escapeGlob } from "@/lib/redis";
import type { DbError, KvBytes, QueryResult, SortSpec, TableRef } from "@/lib/types";
import { uid } from "@/lib/utils";

import { nodeKey, schemasKey, useConnections } from "./connections";
import { type QueryTab, placeNow, useTabs } from "./tabs";
import { type Place as From, type Seen, seenOf } from "@/lib/place";

export type JobKind = "export" | "import" | "dump" | "sqlFile" | "datagen";

export interface JobEntry {
  /** Backend job id (a local id until the start call returns). */
  id: string;
  kind: JobKind;
  title: string;
  /** Connection name, for the panel. */
  connName: string;
  /** The file written (exports, dumps) or read (imports, SQL files). */
  path: string;
  startedAt: number;
  progress: Progress | null;
  done: Done | null;
  /** The start call itself failed. */
  startError: DbError | null;
  cancelling: boolean;
  /** What `rows` counts, when not rows ("份文档"). */
  unit?: string;
  /** It counts Redis keys ("1 key", "2 keys"); keys not written are counted apart from those
   *  skipped. */
  keys?: boolean;
  /** Said after stopping, instead of the kind's default ("已回滚…"); {rows}: rows done by then. */
  cancelNote?: string;
}

/** What an export dialog was opened for. */
export type ExportTarget =
  | { kind: "query"; connId: string; database: string | null; sql: string; name: string; shownRows: number; from: Seen }
  | { kind: "table"; connId: string; table: TableRef; filter: string; sort: SortSpec | null }
  | { kind: "tables"; connId: string; database: string; schema: string | null; preselect?: string[] }
  | {
      kind: "collection";
      connId: string;
      database: string;
      collection: string;
      filter?: string | null;
      sort?: string | null;
      projection?: string | null;
    }
  | { kind: "mongoQuery"; connId: string; database: string; statement: string; name: string; from: Seen };

export interface DumpTarget {
  connId: string;
  database: string;
  /** PostgreSQL schema. */
  schema: string | null;
}

export interface ImportTarget {
  connId: string;
  /** Where what it was opened from was read (the place now when left out). */
  from?: From | null;
  database: string | null;
  schema: string | null;
  /** An existing table / collection to import into (preselected). */
  table?: string | null;
  /** The file, already chosen (otherwise the wizard asks first). */
  file?: string | null;
  /** Back at the preview after the import stopped there: what was set before. */
  resume?: {
    spec: FileSpec;
    newTable: boolean;
    newName: string;
    nullText: string;
    dateFormat: DateFormat;
    mode: ImportMode;
    onError: OnError;
  };
}

/** Redis keys to export: the given keys, or the keys matching `pattern`. */
export interface RedisExportTarget {
  connId: string;
  db: number;
  keys: KvBytes[];
  pattern: string | null;
}

export interface RedisImportTarget {
  connId: string;
  /** Where what it was opened from was read (the place now when left out). */
  from?: From | null;
  db: number;
}

/** What the 生成测试数据 dialog fills: tables of one database / schema, a collection, a Redis db. */
export type DatagenTarget = { from?: From | null } & (
  | { kind: "sql"; connId: string; database: string; schema: string | null; tables: string[] }
  | { kind: "mongo"; connId: string; database: string; collection: string | null }
  | { kind: "redis"; connId: string; db: number }
);

export interface SqlFileTarget {
  connId: string;
  /** Where what it was opened from was read (the place now when left out). */
  from?: From | null;
  database: string | null;
  /** The file, already chosen, and what to do with errors (back from a run that stopped). */
  file?: string | null;
  onError?: "ask" | "skip";
}

interface TransfersState {
  jobs: JobEntry[];
  /** Questions of SQL files waiting for an answer, oldest first. */
  questions: Question[];
  exportTarget: ExportTarget | null;
  dumpTarget: DumpTarget | null;
  importTarget: ImportTarget | null;
  sqlFileTarget: SqlFileTarget | null;
  redisExportTarget: RedisExportTarget | null;
  redisImportTarget: RedisImportTarget | null;
  datagenTarget: DatagenTarget | null;
  init: () => () => void;
  /** Starts a job; `onDone` runs once it finished (refresh the tree, a table…). */
  start: (
    job: { kind: JobKind; title: string; connId: string; path: string; unit?: string; keys?: boolean; cancelNote?: string },
    begin: () => Promise<string>,
    onDone?: (d: Done) => void,
  ) => Promise<void>;
  cancel: (id: string) => void;
  dismiss: (id: string) => void;
  clearFinished: () => void;
  answer: (q: Question, decision: Decision) => void;
  openExport: (t: ExportTarget | null) => void;
  openDump: (t: DumpTarget | null) => void;
  openImport: (t: ImportTarget | null) => void;
  openSqlFile: (t: SqlFileTarget | null) => void;
  openRedisExport: (t: RedisExportTarget | null) => void;
  openRedisImport: (t: RedisImportTarget | null) => void;
  openDatagen: (t: DatagenTarget | null) => void;
}

/** A dialog that writes keeps the place it was opened for; the backend compares it at the start. */
function at<T extends { connId: string; from?: From | null }>(t: T | null): T | null {
  return t && t.from === undefined ? { ...t, from: placeNow(t.connId) ?? null } : t;
}

// Events can arrive before the start call returns the job id (a small export is done at
// once): kept here until the job is known.
const earlyProgress = new Map<string, Progress>();
const earlyDone = new Map<string, Done>();
const doneHandlers = new Map<string, (d: Done) => void>();

export const useTransfers = create<TransfersState>((set, get) => {
  const patch = (id: string, p: Partial<JobEntry>) =>
    set((s) => ({ jobs: s.jobs.map((j) => (j.id === id ? { ...j, ...p } : j)) }));
  const known = (id: string) => get().jobs.some((j) => j.id === id);

  const finish = (d: Done) => {
    patch(d.jobId, { done: d, cancelling: false });
    // A cancelled or failed job asks nothing more.
    set((s) => ({ questions: s.questions.filter((q) => q.jobId !== d.jobId) }));
    const h = doneHandlers.get(d.jobId);
    doneHandlers.delete(d.jobId);
    h?.(d);
  };

  return {
    jobs: [],
    questions: [],
    exportTarget: null,
    dumpTarget: null,
    importTarget: null,
    sqlFileTarget: null,
    redisExportTarget: null,
    redisImportTarget: null,
    datagenTarget: null,

    init: () => {
      const subs = [
        listen<Progress>("transfer://progress", (e) => {
          const p = e.payload;
          if (known(p.jobId)) patch(p.jobId, { progress: p });
          else earlyProgress.set(p.jobId, p);
        }),
        listen<Done>("transfer://done", (e) => {
          const d = e.payload;
          if (known(d.jobId)) finish(d);
          else earlyDone.set(d.jobId, d);
        }),
        listen<Question>("transfer://ask", (e) => set((s) => ({ questions: [...s.questions, e.payload] }))),
      ];
      return () => subs.forEach((u) => void u.then((f) => f()));
    },

    start: async (job, begin, onDone) => {
      const local = `local-${uid()}`;
      const connName = useConnections.getState().getConfig(job.connId)?.name ?? "";
      set((s) => ({
        jobs: [
          ...s.jobs,
          {
            id: local,
            kind: job.kind,
            title: job.title,
            connName,
            path: job.path,
            startedAt: Date.now(),
            progress: null,
            done: null,
            startError: null,
            cancelling: false,
            unit: job.unit,
            keys: job.keys,
            cancelNote: job.cancelNote,
          },
        ],
      }));
      let id: string;
      try {
        id = await begin();
      } catch (e) {
        patch(local, { startError: toDbError(e) });
        return;
      }
      patch(local, { id });
      if (onDone) doneHandlers.set(id, onDone);
      const p = earlyProgress.get(id);
      if (p) patch(id, { progress: p });
      earlyProgress.delete(id);
      const d = earlyDone.get(id);
      earlyDone.delete(id);
      if (d) finish(d);
    },

    cancel: (id) => {
      const j = get().jobs.find((x) => x.id === id);
      if (!j || j.done || j.id.startsWith("local-")) return;
      patch(id, { cancelling: true });
      void transferApi.cancel(id).catch(() => {});
    },

    dismiss: (id) => set((s) => ({ jobs: s.jobs.filter((j) => j.id !== id) })),
    clearFinished: () => set((s) => ({ jobs: s.jobs.filter((j) => !j.done && !j.startError) })),

    answer: (q, decision) => {
      set((s) => ({ questions: s.questions.filter((x) => x !== q) }));
      void transferApi.answer(q.jobId, decision).catch(() => {});
    },

    openExport: (exportTarget) => set({ exportTarget }),
    openDump: (dumpTarget) => set({ dumpTarget }),
    openImport: (importTarget) => set({ importTarget: at(importTarget) }),
    openSqlFile: (sqlFileTarget) => set({ sqlFileTarget: at(sqlFileTarget) }),
    openRedisExport: (redisExportTarget) => set({ redisExportTarget }),
    openRedisImport: (redisImportTarget) => set({ redisImportTarget: at(redisImportTarget) }),
    openDatagen: (datagenTarget) => set({ datagenTarget: at(datagenTarget) }),
  };
});

/** A job still running (or starting). */
export function jobRunning(j: JobEntry) {
  return !j.done && !j.startError;
}

/** What a job is, when only the backend knows it (the page was loaded again since it started). */
function jobText(j: RunningJob): string {
  if (j.writes) return tr("transfer.jobWrites", { path: j.writes });
  if (j.reads) return tr("transfer.jobReads", { path: j.reads });
  return tr("transfer.jobGenerates", { name: j.generates ?? "" });
}

/**
 * Before quitting: the jobs running in the backend are stopped (an import rolls back, an
 * unfinished export file is deleted) after a confirmation. The backend is asked which they are:
 * this page may have been loaded again since they started. False keeps the app open.
 */
export async function stopTransfersBeforeQuit(): Promise<boolean> {
  const mine = () => useTransfers.getState().jobs.filter(jobRunning);
  // Asked for, but not started in the backend yet.
  const starting = () => mine().filter((j) => j.id.startsWith("local-"));
  const title = (j: RunningJob) => useTransfers.getState().jobs.find((x) => x.id === j.jobId)?.title ?? jobText(j);
  const known = await transferApi.running().catch(() => null);
  const names = known ? [...known.map(title), ...starting().map((j) => j.title)] : mine().map((j) => j.title);
  if (names.length === 0) return true;
  // Only files are being written: "这一步会改动或删除数据" isn't said then.
  const filesOnly = (known ?? []).every((j) => j.writes) && (known ? starting() : mine()).every((j) => j.kind === "export" || j.kind === "dump");
  const ok = await confirmAction({
    title: tr("transfer.importsExportsStillRunning"),
    message: tr("transfer.quittingStopsImportsRollBack", { which: names.length > 1 ? tr("schedule.theseTasks", { runningCount: names.length }) : tr("schedule.it") }),
    detail: names.join("\n"),
    confirmLabel: tr("schedule.stopQuit"),
    tone: "danger",
    summary: filesOnly ? null : undefined,
  });
  if (!ok) return false;
  for (const j of mine()) useTransfers.getState().cancel(j.id);
  const until = Date.now() + 10_000;
  let left = await transferApi.stopAll().catch(() => [] as RunningJob[]);
  // A job that was still starting is in the backend by now, or comes there any moment.
  while (left.length === 0 && starting().length > 0 && Date.now() < until) {
    await new Promise((r) => setTimeout(r, 50));
    left = await transferApi.stopAll().catch(() => [] as RunningJob[]);
  }
  if (left.length === 0) return true;
  const files = left.filter((j) => j.writes);
  return confirmAction({
    title: tr("transfer.notStoppedInTime"),
    message: files.length > 0 ? tr("transfer.quittingLeavesIncomplete") : tr("transfer.quittingCutsOff"),
    detail: left.map((j) => j.writes ?? title(j)).join("\n"),
    confirmLabel: tr("transfer.quitAnyway"),
    tone: "danger",
    summary: files.length === left.length ? null : undefined,
  });
}

/** "Export all rows" of a query tab's result (one that can be run again), else null. */
export function queryExport(tab: QueryTab, result: QueryResult | undefined): ExportTarget | null {
  if (!result?.isQuery || !result.sql || result.bound) return null;
  return {
    kind: "query",
    connId: tab.connId,
    database: tab.database,
    sql: result.sql,
    name: queryName(result.sql),
    shownRows: result.rows.length,
    from: seenOf(result.place, tab.database !== null),
  };
}

// ---- Menu commands (⇧⌘E, ⇧⌘I, ⇧⌘O, 转储数据库…) ------------------------------------------------

export type TransferCommand = "export" | "import_data" | "run_sql_file" | "dump_database";

/** A database (or schema, or table) in a connection. */
export interface Place {
  connId: string;
  database: string | null;
  schema: string | null;
  table: string | null;
  /** Where it was read, when a tab shows it (the tree always shows the place now). */
  from?: From | null;
}

/** The sidebar's selected node: a table, schema, database or connection. */
export function selectedPlace(): Place | null {
  const conns = useConnections.getState();
  const sel = conns.selected?.split("\u001f");
  if (!sel || !conns.getConfig(sel[1])) return null;
  const [type, connId, database = null, a = null, b = null] = sel;
  switch (type) {
    case "t":
      return { connId, database, schema: a || null, table: b };
    case "s":
      return { connId, database, schema: a, table: null };
    case "d":
      return { connId, database, schema: null, table: null };
    case "c":
      return { connId, database: conns.defaultDatabase(connId), schema: null, table: null };
    default:
      return null;
  }
}

/** The active tab's database (and table). */
export function tabPlace(): Place | null {
  const tabs = useTabs.getState();
  const t = tabs.tabs.find((x) => x.id === tabs.activeId);
  switch (t?.kind) {
    case "design":
      return { connId: t.connId, database: t.table.database, schema: t.table.schema ?? null, table: t.table.name || null, from: t.from };
    case "table":
      return { connId: t.connId, database: t.table.database, schema: t.table.schema ?? null, table: t.table.name, from: t.from };
    case "collection":
      return { connId: t.connId, database: t.database, schema: null, table: t.collection, from: t.from };
    case "query":
    case "mongo":
      return { connId: t.connId, database: t.database ?? null, schema: null, table: null, from: t.from };
    default:
      return null;
  }
}

/**
 * Runs an import / export menu command. Export: what the active tab shows (`tabExport`),
 * else the selected table or database. The others: the selected node, else the active tab.
 */
export function runTransferCommand(id: TransferCommand, tabExport?: () => void) {
  const st = useTransfers.getState();
  if (id === "export") {
    if (tabExport) return tabExport();
    const tabs = useTabs.getState();
    const t = tabs.tabs.find((x) => x.id === tabs.activeId);
    if (t?.kind === "table")
      return st.openExport({ kind: "table", connId: t.connId, table: t.table, filter: t.filter, sort: t.sort });
    if (t?.kind === "query") {
      const target = queryExport(t, t.results[Math.min(t.activeResult, t.results.length - 1)]);
      if (target) return st.openExport(target);
    }
  }
  if (redisTransferCommand(id)) return;
  const place = selectedPlace() ?? tabPlace();
  if (!place) return;
  const conns = useConnections.getState();
  const kind = conns.getConfig(place.connId)?.kind;
  if (conns.status[place.connId]?.state !== "connected" || !kind || kind === "redis") return;
  const sql = kind !== "mongodb";
  const database = place.database ?? conns.defaultDatabase(place.connId);
  const schema = kind === "postgres" ? (place.schema ?? "public") : null;
  switch (id) {
    case "export":
      if (!database) return;
      if (place.table && kind === "mongodb")
        st.openExport({ kind: "collection", connId: place.connId, database, collection: place.table });
      else if (place.table)
        st.openExport({
          kind: "table",
          connId: place.connId,
          table: { database, schema, name: place.table },
          filter: "",
          sort: null,
        });
      else if (sql) st.openExport({ kind: "tables", connId: place.connId, database, schema });
      return;
    case "import_data":
      st.openImport({ connId: place.connId, database, schema: sql ? schema : null, table: place.table, from: place.from });
      return;
    case "run_sql_file":
      if (sql) st.openSqlFile({ connId: place.connId, database, from: place.from });
      return;
    case "dump_database":
      if (sql && database) st.openDump({ connId: place.connId, database, schema });
      return;
  }
}

/**
 * Redis: 导出 exports the selected key, folder or database (or the open key / console's
 * database), 导入数据 imports into that database. False when the place is not Redis.
 */
function redisTransferCommand(id: TransferCommand): boolean {
  const conns = useConnections.getState();
  const st = useTransfers.getState();
  let target: RedisExportTarget | null = null;
  const sel = conns.selected?.split("\u001f");
  if (sel && conns.getConfig(sel[1])?.kind === "redis") {
    const [type, connId, db = null, rest = null] = sel;
    const index = dbIndex(db ?? conns.defaultDatabase(connId) ?? "db0");
    target = { connId, db: index, keys: [], pattern: type === "f" && rest ? `${escapeGlob(rest)}*` : conns.filter || null };
    if (type === "k" && db) {
      const node = conns.selected!;
      const hit = conns.redisKeys[schemasKey(connId, db)]?.keys.find((k) => nodeKey.key(connId, db, k.key) === node);
      if (hit) target = { connId, db: index, keys: [hit.key], pattern: null };
    }
  } else {
    const tabs = useTabs.getState();
    const t = tabs.tabs.find((x) => x.id === tabs.activeId);
    // A restored key tab without its name stands for its database, like the console.
    if (t?.kind === "redisKey" && !t.keyNotKept) target = { connId: t.connId, db: t.db, keys: [t.key], pattern: null };
    else if (t?.kind === "redisKey" || t?.kind === "redisConsole") target = { connId: t.connId, db: t.db, keys: [], pattern: null };
  }
  if (!target) return false;
  if (conns.status[target.connId]?.state !== "connected") return true;
  if (id === "export") st.openRedisExport(target);
  else if (id === "import_data") st.openRedisImport({ connId: target.connId, db: target.db });
  return true;
}

/**
 * 生成测试数据 (⌘K, 文件 menu): the selected table / collection / Redis database, else the
 * active tab's, else the selected database or schema (no table preselected). Production
 * connections open the dialog too, which says why it cannot run (the backend refuses as well).
 */
export function runDatagenCommand() {
  const target = datagenPlace();
  if (target) useTransfers.getState().openDatagen(target);
}

export function datagenPlace(): DatagenTarget | null {
  const conns = useConnections.getState();
  const sel = conns.selected?.split("\u001f");
  if (sel && conns.getConfig(sel[1])?.kind === "redis") {
    const [, connId, db = null] = sel;
    if (conns.status[connId]?.state !== "connected") return null;
    return { kind: "redis", connId, db: dbIndex(db ?? conns.defaultDatabase(connId) ?? "db0") };
  }
  const tabs = useTabs.getState();
  const t = tabs.tabs.find((x) => x.id === tabs.activeId);
  if (!sel && (t?.kind === "redisKey" || t?.kind === "redisConsole")) return { kind: "redis", connId: t.connId, db: t.db };
  const place = selectedPlace() ?? tabPlace();
  if (!place) return null;
  const kind = conns.getConfig(place.connId)?.kind;
  if (conns.status[place.connId]?.state !== "connected" || !kind) return null;
  if (kind === "redis") return { kind: "redis", connId: place.connId, db: dbIndex(place.database ?? "db0") };
  const database = place.database ?? conns.defaultDatabase(place.connId);
  if (!database) return null;
  if (kind === "mongodb") return { kind: "mongo", connId: place.connId, database, collection: place.table, from: place.from };
  return {
    kind: "sql",
    connId: place.connId,
    database,
    schema: kind === "postgres" ? (place.schema ?? "public") : null,
    tables: place.table ? [place.table] : [],
    from: place.from,
  };
}
