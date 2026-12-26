// 问答模式 (1.14.0): the backend's types and commands (src-tauri/src/commands/qa.rs), and the
// thread of questions in one tab. Only the lazily loaded 问答 view imports this.
import { invoke } from "@/lib/invoke";

import { toDbError } from "@/lib/api";
import type { SendLevel, SourceKind } from "@/lib/ai";
import type { Cell, ColumnMeta, DbKind } from "@/lib/types";

export type Shape = "single" | "list" | "trend" | "table";
export type Decision = "none" | "auto" | "confirm" | "write";

export interface ChartHint {
  type: "bar" | "line" | "pie" | "none";
  x: string;
  y: string[];
}

export interface QaAnswer {
  understood: boolean;
  explanation: string;
  assumptions: string[];
  sql: string;
  writes: boolean;
  effect: string;
  summary: string;
  emptySummary: string;
  shape: Shape;
  chart: ChartHint;
}

export interface QaAsked {
  answer: QaAnswer;
  decision: Decision;
  refused: string | null;
  aiMs: number;
  logId: number;
  sourceLabel: string;
  model: string;
  tables: string[];
}

export interface Estimate {
  cost: number | null;
  rows: number | null;
  cartesian: boolean;
  fullScan: boolean;
  reason: string;
}

export interface QaRunOut {
  runId: string;
  columns: ColumnMeta[];
  rows: Cell[][];
  aiHidden: boolean[];
  /** Why more than the marked columns don't go to the AI, in the UI language (older backends: absent). */
  aiHiddenWhy?: string[];
  truncated: boolean;
  elapsedMs: number;
  estimate: Estimate | null;
  maxRows: number;
  /** Reading stopped at 16 MB: only the rows shown were read. */
  bytesCapped: boolean;
  /** Cells longer than 64 KB, cut and marked. */
  cellsCut: number;
  /** Why no column goes to the AI, when the owner is told: the query makes a field named like a sensitive one. */
  allHidden?: "madeName";
  /** Per column (MongoDB 8, fields marked): text made of whole objects, shown as [已隐藏]. Absent: none. */
  objectsAsText?: boolean[];
}

/** What a write would change, read locally (not the AI's word). */
export interface WritePreview {
  op: string;
  targets: string[];
  unknown: boolean;
  /** About how many rows; null: can't estimate. */
  rows: number | null;
  /** `rows` is only an upper bound (the rows read; the filter couldn't be checked safely): 「最多大约」. */
  rowsUpper?: boolean;
  /** 1.15.0 (SQLite): `rows` was counted exactly, on a read-only connection. */
  counted?: boolean;
  /** Other tables the statement would also change (triggers, cascading foreign keys): not counted. */
  notCounted?: string[];
  /** A trigger or cascading foreign key also writes the target table itself: more of its rows may change. */
  sameTable?: boolean;
}

export interface TableLine {
  schema: string | null;
  table: string;
  text: string;
  /** Replace the table's note that is already there. */
  replace: boolean;
}

export type NoteMode = "append" | "replace";

export interface OverviewSaved {
  filled: number;
  kept: string[];
  unknown: string[];
  toNotes: boolean;
  /** The whole overview wasn't put into the notes: it would be over their limit (nothing is cut). */
  termOver: { length: number; limit: number; over: number; appending: boolean } | null;
  /** 「加在后面」 with text already in the notes: not added again. */
  alreadyInNotes?: boolean;
}

export interface QaSummary {
  summary: string;
  sentRows: number;
  sent: string;
  logId: number;
  aiMs: number;
}

export interface ConnQa {
  /** Test / dev databases. */
  autoRun?: boolean;
  /** Production only: on only if turned on while the connection is production. */
  autoRunProd?: boolean;
  aiSeesResults: boolean;
  overviewSamples: boolean;
}

export interface ConnQaInfo {
  conn: ConnQa;
  autoRun: boolean;
  production: boolean;
  kind: DbKind;
  source: SourceKind | null;
  sourceError: string | null;
  send: SendLevel;
  claudeFound: boolean;
  /** OpenAI-compatible source: the host questions go to. */
  providerHost?: string | null;
}

export interface QaSettings {
  version: number;
  timeoutSecs: number;
  maxRows: number;
  maxCost: number;
  maxEstRows: number;
}

export interface Assumption {
  text: string;
  edited?: boolean;
}

export type Outcome = "ok" | "empty" | "error" | "timeout" | "slow" | "write" | "notUnderstood" | "cancelled" | "pending";

/** One question as kept in the history (no result values, no filled-in conclusion). */
export interface HistoryEntry {
  id: string;
  at: number;
  database?: string;
  question: string;
  assumptions: Assumption[];
  sql: string;
  editedSql?: boolean;
  summary: string;
  emptySummary: string;
  shape: string;
  chart?: ChartHint;
  parent?: string;
  outcome: Outcome;
  rows?: number;
  aiMs?: number;
  queryMs?: number;
  lang: string;
}

export interface OverviewAnswer {
  purpose: string;
  entities: { name: string; tables: string[]; description: string }[];
  relations: string[];
  important: { table: string; why: string }[];
  tableNotes: { table: string; text: string }[];
}

export interface SavedOverview {
  text: string;
  savedAt: number;
  edited?: boolean;
}

export interface QaOverview {
  answer: OverviewAnswer;
  tables: number;
  totalTables: number;
  samplesUsed: boolean;
  logId: number;
  aiMs: number;
  saved: SavedOverview | null;
}

/** An earlier question of the same thread, as sent with a follow-up. */
export interface Turn {
  question: string;
  sql: string;
  assumptions: string[];
}

export interface Correction {
  text: string;
  edited: boolean;
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toDbError(e);
  }
}

export const qaApi = {
  conn: (connId: string) => call<ConnQaInfo>("qa_conn_get", { connId }),
  setConn: (connId: string, conn: ConnQa) => call<void>("qa_conn_set", { connId, conn }),
  settings: () => call<QaSettings>("qa_settings_get"),
  setSettings: (settings: QaSettings) => call<void>("qa_settings_set", { settings: { ...settings, connections: {} } }),
  useClaudeCode: () => call<void>("qa_use_claude_code"),
  ask: (requestId: string, args: { connId: string; database: string | null; question: string; history: Turn[]; corrections: Correction[] }) =>
    call<QaAsked>("qa_ask", { requestId, args }),
  run: (requestId: string, args: { connId: string; database: string | null; sql: string; question: string; force: boolean; confirmed: boolean }) =>
    call<QaRunOut>("qa_run", { requestId, args }),
  cancel: (requestId: string) => call<boolean>("qa_cancel", { requestId }),
  summarize: (requestId: string, runId: string) => call<QaSummary>("qa_summarize", { requestId, runId }),
  overview: (requestId: string, connId: string, database: string | null) => call<QaOverview>("qa_overview", { requestId, connId, database }),
  overviewGet: (connId: string, database: string) => call<SavedOverview | null>("qa_overview_get", { connId, database }),
  writePreview: (requestId: string, args: { connId: string; database: string | null; sql: string }) =>
    call<WritePreview>("qa_write_preview", { requestId, args }),
  /** What a write changes, read locally (no connection, no estimate): for one reopened from the history. */
  writeScope: (connId: string, sql: string) => call<WritePreview>("qa_write_scope", { connId, sql }),
  overviewSave: (args: { connId: string; database: string; text: string; edited: boolean; fill: TableLine[]; toNotes: NoteMode | null }) =>
    call<OverviewSaved>("qa_overview_save", { args }),
  overviewExportMd: (database: string, text: string, lines: TableLine[], path: string) =>
    call<void>("qa_overview_export_md", { database, text, lines, path }),
  overviewMdName: (database: string) => call<string>("qa_overview_md_name", { database }),
  history: (connId: string) => call<HistoryEntry[]>("qa_history_list", { connId }),
  putHistory: (connId: string, entry: HistoryEntry) => call<void>("qa_history_put", { connId, entry }),
  deleteHistory: (connId: string, id: string | null) => call<void>("qa_history_delete", { connId, id }),
};

/**
 * What goes with a follow-up: the earlier questions of the thread (oldest first, at most 5),
 * each with its understanding and SQL. Never results or the filled-in conclusion.
 */
export function turnsFor(entries: HistoryEntry[], parentId: string | null): Turn[] {
  const byId = new Map(entries.map((e) => [e.id, e]));
  const chain: Turn[] = [];
  let id = parentId;
  const seen = new Set<string>();
  while (id && !seen.has(id) && chain.length < 5) {
    seen.add(id);
    const e = byId.get(id);
    if (!e) break;
    chain.unshift({ question: e.question, sql: e.sql, assumptions: e.assumptions.map((a) => a.text) });
    id = e.parent ?? null;
  }
  return chain;
}

/** The thread an entry belongs to: from the first question down to it. */
export function threadOf(entries: HistoryEntry[], id: string): HistoryEntry[] {
  const byId = new Map(entries.map((e) => [e.id, e]));
  const out: HistoryEntry[] = [];
  const seen = new Set<string>();
  let cur: string | undefined = id;
  while (cur && !seen.has(cur)) {
    seen.add(cur);
    const e = byId.get(cur);
    if (!e) break;
    out.unshift(e);
    cur = e.parent;
  }
  return out;
}

/** Plain-words estimate of a query that looks slow (for 「这条查询可能很慢」). */
export function estimateParts(e: Estimate | null): { cost: number | null; rows: number | null; cartesian: boolean; fullScan: boolean } {
  return { cost: e?.cost ?? null, rows: e?.rows ?? null, cartesian: !!e?.cartesian, fullScan: !!e?.fullScan };
}
