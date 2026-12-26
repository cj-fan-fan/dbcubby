// Server status page: the backend's types and commands (src-tauri/src/commands/server_status.rs)
// and the pure helpers the view uses (filter, sort, rates, lock chains, what can be ended).
import { invoke } from "@/lib/invoke";

import { toDbError } from "./api";
import type { DbKind } from "./types";
import { locale, tr } from "@/i18n";

export type OwnRole = "meta" | "session" | "status" | "app";

export interface Own {
  role: OwnRole;
  sessionId?: string;
}

export interface SessionRow {
  id: string;
  connection?: string;
  user: string | null;
  database: string | null;
  client: string | null;
  app: string | null;
  state: string | null;
  idle: boolean;
  wait: string | null;
  lockWait: boolean;
  runningMs: number | null;
  xactMs: number | null;
  connMs: number | null;
  idleMs: number | null;
  query: string | null;
  command: string | null;
  blockedBy: string[];
  system: boolean;
  own?: Own;
}

export interface LockWait {
  waiting: string;
  blocking: string;
  lock: string | null;
  object: string | null;
}

export interface Metric {
  key: string;
  label: string;
  value: string;
  detail?: string;
  warn: boolean;
}

export interface Counter {
  key: string;
  label: string;
  value: number;
}

export interface SlowEntry {
  id: number;
  at: number;
  micros: number;
  command: string;
  client: string | null;
  name: string | null;
}

export interface Notice {
  scope: "sessions" | "locks" | "metrics" | "sizes" | "slowlog";
  message: string;
  hint: string | null;
}

export interface Snapshot {
  at: number;
  tookMs: number;
  sessions: SessionRow[];
  locks: LockWait[];
  metrics: Metric[];
  counters: Counter[];
  slowlog: SlowEntry[];
  notices: Notice[];
  lockChain: boolean;
}

export interface SizeRow {
  schema: string | null;
  name: string;
  rows: number | null;
  dataBytes: number | null;
  indexBytes: number | null;
  totalBytes: number | null;
}

export interface Sizes {
  databases: SizeRow[];
  database: string | null;
  tables: SizeRow[];
  notices: Notice[];
}

export interface StatusOpened {
  id: string;
  kind: DbKind;
  database: string | null;
  serverVersion: string | null;
}

export type KillMode = "query" | "session";
export type SqliteAction = "integrityCheck" | "vacuum" | "analyze";

export interface MaintenanceResult {
  ok: boolean;
  messages: string[];
  elapsedMs: number;
  before: number | null;
  after: number | null;
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toDbError(e);
  }
}

export const statusApi = {
  open: (connId: string) => call<StatusOpened>("status_open", { connId }),
  snapshot: (id: string) => call<Snapshot>("status_snapshot", { id }),
  sizes: (id: string, database: string | null) => call<Sizes>("status_sizes", { id, database }),
  kill: (id: string, target: string, mode: KillMode) => call<void>("status_kill", { id, target, mode }),
  sqlite: (id: string, action: SqliteAction) => call<MaintenanceResult>("status_sqlite", { id, action }),
  close: (id: string) => call<void>("status_close", { id }),
};

// ---- Preferences (per viewer, this Mac) ---------------------------------------------------

/** 自动刷新: off, 2 s, 5 s, 10 s. */
export const REFRESH_CHOICES = [0, 2000, 5000, 10000] as const;

export interface StatusPrefs {
  refreshMs: number;
  /** Statements running at least this long are highlighted. */
  longSecs: number;
  hideIdle: boolean;
  showSystem: boolean;
}

export const DEFAULT_PREFS: StatusPrefs = { refreshMs: 5000, longSecs: 10, hideIdle: true, showSystem: false };
const PREFS_KEY = "server-status-prefs";

export function loadPrefs(): StatusPrefs {
  try {
    const raw = JSON.parse(localStorage.getItem(PREFS_KEY) ?? "{}") as Partial<StatusPrefs>;
    return normalizePrefs(raw);
  } catch {
    return DEFAULT_PREFS;
  }
}

export function normalizePrefs(raw: Partial<StatusPrefs>): StatusPrefs {
  const refreshMs = REFRESH_CHOICES.includes(raw.refreshMs as (typeof REFRESH_CHOICES)[number]) ? (raw.refreshMs as number) : DEFAULT_PREFS.refreshMs;
  const longSecs = typeof raw.longSecs === "number" && raw.longSecs > 0 && raw.longSecs <= 86_400 ? raw.longSecs : DEFAULT_PREFS.longSecs;
  return {
    refreshMs,
    longSecs,
    hideIdle: typeof raw.hideIdle === "boolean" ? raw.hideIdle : DEFAULT_PREFS.hideIdle,
    showSystem: typeof raw.showSystem === "boolean" ? raw.showSystem : DEFAULT_PREFS.showSystem,
  };
}

export function savePrefs(p: StatusPrefs) {
  try {
    localStorage.setItem(PREFS_KEY, JSON.stringify(p));
  } catch {
    // Storage off: the choice lasts until the tab closes.
  }
}

// ---- Rates --------------------------------------------------------------------------------

export interface Rate {
  key: string;
  label: string;
  perSec: number;
}

/** Counters of two refreshes → per second. A counter that went down (restart) is left out. */
export function rates(prev: Snapshot | null, cur: Snapshot): Rate[] {
  if (!prev) return [];
  const secs = (cur.at - prev.at) / 1000;
  if (secs <= 0) return [];
  const out: Rate[] = [];
  for (const c of cur.counters) {
    const p = prev.counters.find((x) => x.key === c.key);
    if (!p || c.value < p.value) continue;
    out.push({ key: c.key, label: c.label, perSec: (c.value - p.value) / secs });
  }
  return out;
}

export function formatRate(n: number, key: string): string {
  if (key.startsWith("bytes") || key.startsWith("net")) return `${formatBytesShort(n)}/s`;
  if (n >= 100) return Math.round(n).toLocaleString("en-US");
  if (n >= 10) return n.toFixed(1);
  return n.toFixed(2).replace(/\.?0+$/, "") || "0";
}

// ---- Sessions -----------------------------------------------------------------------------

export interface SessionFilter {
  hideIdle: boolean;
  showSystem: boolean;
  /** Only this database; `null` = all. */
  database: string | null;
  /** Matched against id, user, database, client, application, state and statement. */
  search: string;
}

export type SortKey = "id" | "user" | "database" | "client" | "state" | "running" | "xact" | "query";

export interface SortSpec {
  key: SortKey;
  desc: boolean;
}

export const DEFAULT_SORT: SortSpec = { key: "running", desc: true };

/** A session the list shows even with 隐藏空闲: it holds a lock others wait for, or a transaction. */
function interesting(r: SessionRow, blockers: Set<string>): boolean {
  return blockers.has(r.id) || r.lockWait || (r.xactMs != null && !r.system);
}

export function filterSessions(rows: SessionRow[], f: SessionFilter, locks: LockWait[] = []): SessionRow[] {
  const blockers = new Set(locks.map((l) => l.blocking));
  const q = f.search.trim().toLowerCase();
  return rows.filter((r) => {
    if (!f.showSystem && r.system) return false;
    if (f.hideIdle && r.idle && !interesting(r, blockers)) return false;
    if (f.database && r.database !== f.database) return false;
    if (q) {
      const hay = [r.id, r.user, r.database, r.client, r.app, r.state, r.query, r.command].filter(Boolean).join("\n").toLowerCase();
      if (!hay.includes(q)) return false;
    }
    return true;
  });
}

function sortValue(r: SessionRow, key: SortKey): string | number | null {
  switch (key) {
    case "id":
      return Number.isFinite(Number(r.id)) ? Number(r.id) : r.id;
    case "running":
      return r.runningMs;
    case "xact":
      return r.xactMs;
    case "query":
      return r.query ?? r.command;
    default:
      return r[key];
  }
}

/** Sorted copy; empty values last whichever the direction. */
export function sortSessions(rows: SessionRow[], s: SortSpec): SessionRow[] {
  const dir = s.desc ? -1 : 1;
  return [...rows].sort((a, b) => {
    const x = sortValue(a, s.key);
    const y = sortValue(b, s.key);
    if (x == null && y == null) return 0;
    if (x == null) return 1;
    if (y == null) return -1;
    const c = typeof x === "number" && typeof y === "number" ? x - y : String(x).localeCompare(String(y), locale(), { numeric: true });
    return c * dir || a.id.localeCompare(b.id, undefined, { numeric: true });
  });
}

export function isLong(r: SessionRow, longSecs: number): boolean {
  return r.runningMs != null && r.runningMs >= longSecs * 1000;
}

/** Databases in the list, for the 库 filter. */
export function databasesOf(rows: SessionRow[]): string[] {
  return [...new Set(rows.map((r) => r.database).filter((d): d is string => !!d))].sort((a, b) => a.localeCompare(b));
}

// ---- Lock chains --------------------------------------------------------------------------

export interface ChainNode {
  id: string;
  row: SessionRow | null;
  depth: number;
  /** The lock it waits for (not for the head of a chain). */
  wait: LockWait | null;
  /** Waits for a session already shown higher up (a cycle: deadlock). */
  cycle: boolean;
  /** How many sessions wait behind it, directly or not. */
  behind: number;
}

/**
 * Waits as trees: each head blocker (holds what others want, waits for nothing) with the
 * sessions behind it, depth first. Sessions in a cycle start their own tree, marked.
 */
export function lockChains(locks: LockWait[], rows: SessionRow[]): ChainNode[] {
  const byId = new Map(rows.map((r) => [r.id, r]));
  const waitersOf = new Map<string, LockWait[]>();
  const waiting = new Set<string>();
  for (const l of locks) {
    waiting.add(l.waiting);
    const list = waitersOf.get(l.blocking) ?? [];
    if (!list.some((x) => x.waiting === l.waiting)) list.push(l);
    waitersOf.set(l.blocking, list);
  }
  const countBehind = (id: string, seen: Set<string>): number => {
    let n = 0;
    for (const w of waitersOf.get(id) ?? []) {
      if (seen.has(w.waiting)) continue;
      seen.add(w.waiting);
      n += 1 + countBehind(w.waiting, seen);
    }
    return n;
  };
  const out: ChainNode[] = [];
  const shown = new Set<string>();
  const walk = (id: string, depth: number, wait: LockWait | null, path: Set<string>) => {
    const cycle = path.has(id);
    out.push({ id, row: byId.get(id) ?? null, depth, wait, cycle, behind: cycle ? 0 : countBehind(id, new Set([id])) });
    shown.add(id);
    if (cycle) return;
    const next = new Set(path).add(id);
    for (const w of waitersOf.get(id) ?? []) walk(w.waiting, depth + 1, w, next);
  };
  const heads = [...waitersOf.keys()].filter((b) => !waiting.has(b));
  heads.sort((a, b) => countBehind(b, new Set([b])) - countBehind(a, new Set([a])) || a.localeCompare(b, undefined, { numeric: true }));
  for (const h of heads) walk(h, 0, null, new Set());
  // Cycles have no head: start from any member not shown yet.
  for (const b of waitersOf.keys()) if (!shown.has(b)) walk(b, 0, null, new Set());
  return out;
}

// ---- Ending queries and sessions ----------------------------------------------------------

export interface KillChoice {
  query: boolean;
  session: boolean;
  /** Why something is not offered. */
  reason: string | null;
  queryLabel: string;
  sessionLabel: string;
}

export function killChoices(kind: DbKind, r: SessionRow): KillChoice {
  const labels = {
    queryLabel: kind === "mongodb" ? tr("status.endOperation") : tr("status.cancelQuery"),
    sessionLabel: kind === "redis" ? tr("status.disconnectClient") : tr("status.endSession"),
  };
  const none = (reason: string): KillChoice => ({ query: false, session: false, reason, ...labels });
  if (r.own?.role === "meta") return none(tr("status.appsOwnMetadataConnectionUsed"));
  if (r.own?.role === "app") return none(tr("status.operationAppClickStopTab"));
  if (r.system && kind !== "redis") return none(tr("status.serversBackgroundProcess"));
  switch (kind) {
    case "postgres":
    case "mysql":
      return { query: !r.idle, session: true, reason: r.idle ? tr("status.noStatementRunning") : null, ...labels };
    case "mongodb":
      return { query: true, session: false, reason: null, ...labels };
    case "redis":
      return { query: false, session: true, reason: null, ...labels };
    default:
      return none(tr("status.sQLiteHasNoSessions"));
  }
}

/** What the confirmation says is about to happen. */
export function killMessage(kind: DbKind, r: SessionRow, mode: KillMode): string {
  const who = [r.user, r.client].filter(Boolean).join(" · ");
  const subject = kind === "mongodb" ? tr("status.operation", { id: r.id }) : kind === "redis" ? tr("status.clientId", { id: r.id }) : `${kind === "postgres" ? tr("status.processWord") : tr("status.connection")} ${r.id}`;
  const own = r.own?.role === "session" ? tr("status.sessionOneAppsTabs") : "";
  if (mode === "query") {
    return kind === "mongodb"
      ? tr("status.endOperationInterruptedWhatWas", { subject, who: who ? tr("status.whoInParens", { who }) : "", own })
      : tr("status.cancelStatementRunningSessionStays", { subject, who: who ? tr("status.whoInParens", { who }) : "", own });
  }
  return kind === "redis"
    ? tr("status.disconnectCommandWaitingFailsClients", { subject, who: who ? tr("status.whoInParens", { who }) : "", own })
    : tr("status.endConnectionClosedUncommittedTransa", { subject, who: who ? tr("status.whoInParens", { who }) : "", own });
}

// ---- Formatting ---------------------------------------------------------------------------

/** `850 ms`, `12.3 秒`, `3 分 05 秒`, `2 小时 03 分`, `3 天 4 小时`. */
export function formatElapsed(ms: number | null | undefined): string {
  if (ms == null) return "";
  if (ms < 1000) return `${Math.max(0, Math.round(ms))} ms`;
  const s = ms / 1000;
  if (s < 60) return tr("er.s", { seconds: s < 10 ? s.toFixed(1) : Math.floor(s) });
  const m = Math.floor(s / 60);
  if (m < 60) return tr("common.minS", { m, s: String(Math.floor(s % 60)).padStart(2, "0") });
  const h = Math.floor(m / 60);
  if (h < 24) return tr("common.hMin", { h, m: String(m % 60).padStart(2, "0") });
  return tr("status.dH", { Math: Math.floor(h / 24), h: h % 24 });
}

/** Slow-log durations come in microseconds and are often well under a millisecond. */
export function formatMicros(us: number): string {
  if (us < 1000) return `${Math.max(0, Math.round(us))} µs`;
  if (us < 10_000) return `${(us / 1000).toFixed(1)} ms`;
  return formatElapsed(us / 1000);
}

export function formatBytesShort(n: number | null | undefined): string {
  if (n == null) return "";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let v = n;
  let u = 0;
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024;
    u++;
  }
  return u === 0 ? `${Math.round(n)} B` : `${v >= 100 ? v.toFixed(0) : v.toFixed(1)} ${units[u]}`;
}

/** The name the page shows for one of the app's own connections. */
export function ownLabel(own: Own, tabTitle: (sessionId: string) => string | null): string {
  switch (own.role) {
    case "meta":
      return tr("status.appMetadata");
    case "session": {
      const t = own.sessionId ? tabTitle(own.sessionId) : null;
      return t ? tr("status.app", { t }) : tr("status.appTab");
    }
    case "app":
      return tr("status.thisApp");
    default:
      return tr("status.appStatusPage");
  }
}

/** The statement to open in a query tab (MongoDB: the command, run where it ran). */
export function statementText(kind: DbKind, r: SessionRow): string | null {
  if (!r.query) return null;
  // The query tab opens on the operation's database.
  if (kind === "mongodb") return `db.runCommand(${r.query})`;
  return r.query;
}
