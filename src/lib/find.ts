// Find in Database (1.17.0): the backend's request and events, the panel's state built from
// them, which column types apply to a value, and the conclusion line. Loaded with the panel.
// The value and the results stay in memory: nothing here writes them anywhere.
import { invoke } from "@/lib/invoke";

import { tr } from "@/i18n";
import type { DbError, DbKind, KvBytes } from "@/lib/types";

export type Mode = "exact" | "contains";
export type Kind = "text" | "number" | "date" | "id" | "json";
export type Why = "timeout" | "locked" | "noPermission" | "connection" | "error";
export type HitKind = "column" | "field" | "keyName" | "keyValue";

export interface FindRequest {
  connId: string;
  database: string | null;
  schema: string | null;
  value: string;
  mode: Mode;
  caseSensitive: boolean;
  only: string;
  skip: string;
  kinds: Kind[];
}

export interface Hit {
  kind: HitKind;
  schema?: string;
  table: string;
  column: string;
  count: number;
  filter: string;
  key?: KvBytes;
}

export interface Unsearched {
  schema?: string;
  table: string;
  why: Why;
  code?: string;
}

export interface SkippedColumn {
  schema?: string;
  table: string;
  column: string;
  typeName: string;
}

export interface Sampled {
  docsPerCollection?: number;
  pathsLeftOut?: number;
  keysSampled?: number;
  keysTotal?: number;
  itemsPerKey?: number;
  namesComplete?: boolean;
  namesMatched?: number;
  /** Redis: keys too large to sample. */
  keysTooBig?: number;
  /** Redis: keys read only in part, at the per-key byte limit. */
  keysCut?: number;
  /** The sample reached its byte limit: values only partly looked at. */
  valuesCut?: boolean;
}

export type FindEvent =
  | { type: "plan"; total: number; withoutColumns: number; skippedColumns: SkippedColumn[]; skippedMore: number }
  | { type: "checking"; schema?: string; table: string }
  | { type: "done"; schema?: string; table: string; hits: Hit[]; unsearched?: Unsearched }
  | { type: "sampled"; sampled: Sampled }
  | { type: "end"; stopped: boolean; error?: DbError };

export interface FindState {
  job: string;
  planned: boolean;
  total: number;
  done: number;
  /** Tables being searched now (up to two at once). */
  current: string[];
  hits: Hit[];
  unsearched: Unsearched[];
  skipped: SkippedColumn[];
  skippedMore: number;
  withoutColumns: number;
  sampled: Sampled | null;
  ended: boolean;
  stopped: boolean;
  error: DbError | null;
}

export function emptyState(job: string): FindState {
  return {
    job,
    planned: false,
    total: 0,
    done: 0,
    current: [],
    hits: [],
    unsearched: [],
    skipped: [],
    skippedMore: 0,
    withoutColumns: 0,
    sampled: null,
    ended: false,
    stopped: false,
    error: null,
  };
}

const nameOf = (schema: string | undefined, table: string) => (schema ? `${schema}.${table}` : table);

/** The state after one event. */
export function reduce(s: FindState, e: FindEvent): FindState {
  switch (e.type) {
    case "plan":
      return { ...s, planned: true, total: e.total, withoutColumns: e.withoutColumns, skipped: e.skippedColumns, skippedMore: e.skippedMore };
    case "checking":
      return { ...s, current: [...s.current, nameOf(e.schema, e.table)] };
    case "done": {
      const name = nameOf(e.schema, e.table);
      const i = s.current.indexOf(name);
      const current = i < 0 ? s.current : [...s.current.slice(0, i), ...s.current.slice(i + 1)];
      return {
        ...s,
        done: s.done + 1,
        current,
        hits: e.hits.length ? [...s.hits, ...e.hits] : s.hits,
        unsearched: e.unsearched ? [...s.unsearched, e.unsearched] : s.unsearched,
      };
    }
    case "sampled":
      return { ...s, sampled: e.sampled };
    case "end":
      return { ...s, ended: true, current: [], stopped: e.stopped, error: e.error ?? null };
  }
}

// ---- the value -----------------------------------------------------------------------------

/** What the value can also be read as (the backend checks the same, see find/mod.rs `Shape`). */
export function shapeOf(value: string) {
  const v = value.trim();
  const number = /^[+-]?\d+(\.\d+)?$/.test(v) && v.replace(/[^0-9]/g, "").length <= 65 && (v.split(".")[1]?.length ?? 0) <= 30;
  const date = /^\d{4}-\d{2}-\d{2}$/.test(v) && validDate(v);
  const m = /^(\d{4}-\d{2}-\d{2})[ T](\d{2}):(\d{2}):(\d{2})(\.\d{1,6})?$/.exec(v);
  const datetime = !!m && validDate(m[1]) && Number(m[2]) < 24 && Number(m[3]) < 60 && Number(m[4]) < 60;
  const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(v);
  const objectId = /^[0-9a-f]{24}$/i.test(v);
  return { number, date: date || datetime, uuid, objectId };
}

function validDate(s: string): boolean {
  const [y, mo, d] = s.split("-").map(Number);
  if (y < 1 || mo < 1 || mo > 12 || d < 1) return false;
  const days = [31, (y % 4 === 0 && y % 100 !== 0) || y % 400 === 0 ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][mo - 1];
  return d <= days;
}

/** The column types shown for a database type (the others are always on). */
export function kindsFor(kind: DbKind): Kind[] {
  switch (kind) {
    case "postgres":
      return ["text", "number", "date", "id", "json"];
    case "mysql":
      return ["text", "number", "date", "json"];
    case "sqlite":
      return ["text", "number"];
    case "mongodb":
      return ["text", "number", "id"];
    case "redis":
      return [];
  }
}

/** Why a column type can't hold the value (`null`: it can). */
export function kindBlocked(kind: Kind, db: DbKind, value: string, mode: Mode): string | null {
  if (kind === "text") return null;
  if (kind === "json") return mode === "contains" ? null : tr("find.kindJsonContainsOnly");
  if (mode === "contains") return tr("find.kindContainsTextOnly");
  const s = shapeOf(value);
  if (!value.trim()) return null;
  if (kind === "number") return s.number ? null : tr("find.kindNotNumber");
  if (kind === "date") return s.date ? null : tr("find.kindNotDate");
  if (db === "mongodb") return s.objectId || s.uuid ? null : tr("find.kindNotObjectId");
  return s.uuid ? null : tr("find.kindNotId");
}

/** The kinds to send: the ticked ones that can hold the value, and those not shown for this type. */
export function kindsToSend(db: DbKind, ticked: Set<Kind>): Kind[] {
  const shown = kindsFor(db);
  const all: Kind[] = ["text", "number", "date", "id", "json"];
  return all.filter((k) => !shown.includes(k) || ticked.has(k));
}

// ---- what it says ----------------------------------------------------------------------------

/** "1000 以上" past what is counted exactly for the window. */
export function countText(n: number, doc: boolean): string {
  if (n > 1000) return tr("find.overCap");
  return doc ? tr("find.docs", { count: n }) : tr("find.rows", { count: n });
}

/** Tables (collections) really searched: `done` also counts those that couldn't be. */
export function searchedCount(s: FindState): number {
  return Math.max(0, s.done - s.unsearched.length);
}

/** The progress line: the same numbers as the conclusion under it. */
export function progressText(s: FindState, mongo: boolean): string {
  const failed = s.unsearched.length;
  const p = { done: searchedCount(s), total: s.total };
  if (failed > 0) return tr(mongo ? "find.progressPartlyCollections" : "find.progressPartly", { ...p, failed });
  return tr(mongo ? "find.progressCollections" : "find.progress", p);
}

/**
 * The conclusion line. Never "not found" while something wasn't searched: tables that failed
 * are counted, a stop says how many were left, MongoDB and Redis say what was sampled.
 */
export function conclusion(s: FindState, db: DbKind): string | null {
  if (!s.planned) return null;
  const mongo = db === "mongodb";
  const redis = db === "redis";
  const failed = s.unsearched.length;
  const searched = searchedCount(s);
  if (s.stopped) {
    if (redis) return tr("find.stoppedRedis");
    // Tables that couldn't be searched are counted by themselves (1.18.0): lumped into "not
    // searched" they made this line and the progress above it disagree.
    const left = Math.max(0, s.total - s.done);
    if (failed > 0) return tr(mongo ? "find.stoppedPartlyCollections" : "find.stoppedPartly", { done: searched, failed, left });
    return tr(mongo ? "find.stoppedCollections" : "find.stopped", { done: searched, left });
  }
  if (!s.ended) return null;
  if (s.error) return null;
  if (s.total === 0) return null;
  if (s.hits.length > 0) {
    let line: string;
    if (redis) {
      const keys = new Set(s.hits.map((h) => (typeof h.key === "string" ? h.key : JSON.stringify(h.key ?? h.table))));
      line = tr("find.foundRedis", { keys: keys.size });
    } else {
      const tables = new Set(s.hits.map((h) => nameOf(h.schema, h.table))).size;
      line = tr(mongo ? "find.foundCollections" : "find.found", { tables, columns: s.hits.length });
    }
    if (failed > 0) line += ` ${tr(mongo ? "find.foundPartlyCollections" : "find.foundPartly", { failed })}`;
    return line;
  }
  if (failed > 0) return tr(mongo ? "find.notFoundPartlyCollections" : "find.notFoundPartly", { done: searched, failed });
  if (mongo) return tr("find.notFoundMongo");
  if (redis) return tr("find.notFoundRedis");
  return tr("find.notFound");
}

/** Why nothing was searched at all, when that is so. */
export function nothingToSearch(s: FindState, filtered: boolean): string | null {
  if (!s.planned || s.total > 0) return null;
  return filtered && s.withoutColumns === 0 ? tr("find.nothingMatchedNames") : tr("find.nothingToSearch");
}

export function whyText(u: Unsearched): string {
  const why = {
    timeout: tr("find.whyTimeout"),
    locked: tr("find.whyLocked"),
    noPermission: tr("find.whyNoPermission"),
    connection: tr("find.whyConnection"),
    error: tr("find.whyError"),
  }[u.why];
  return u.code && u.code !== "timeout" ? `${why} · ${tr("find.whyCode", { code: u.code })}` : why;
}

// ---- commands --------------------------------------------------------------------------------

export function findStart(req: FindRequest): Promise<string> {
  return invoke<string>("find_start", { req });
}

export function findStop(job: string): Promise<void> {
  return invoke<void>("find_stop", { job });
}

/** The panel's one search: which job is its, and Stop at any moment. Stop pressed while the
 * next search is being started (Enter again in the value box, with one still running) waits for
 * it and stops it; until 1.18.0 that press did nothing. */
export function searchControl(io: { start: (req: FindRequest) => Promise<string>; stop: (job: string) => Promise<void> } = { start: findStart, stop: findStop }) {
  let job: string | null = null;
  let starting: Promise<string> | null = null;
  // Bumped by each start and by closing: a start that comes back later is not this one's.
  let seq = 0;
  return {
    get job() {
      return job;
    },
    /** Ends the search before (`running`: it still is), then starts `req`. */
    async start(req: FindRequest, running: boolean, onJob: (id: string) => void): Promise<void> {
      const mine = ++seq;
      const before = job;
      job = null;
      starting = (async () => {
        if (before && running) await io.stop(before).catch(() => {});
        return io.start(req);
      })();
      try {
        const id = await starting;
        if (mine !== seq) return;
        job = id;
        onJob(id);
      } finally {
        if (mine === seq) starting = null;
      }
    },
    /** Resolves once the search has ended (or after the backend's 5 seconds). */
    async stop(): Promise<void> {
      if (starting) await starting.catch(() => {});
      if (job) await io.stop(job).catch(() => {});
    },
    /** The panel closes: nothing of it is shown any more. */
    drop(running: boolean) {
      seq++;
      const was = job;
      job = null;
      if (was && running) void io.stop(was).catch(() => {});
      if (starting) void starting.then((id) => io.stop(id)).catch(() => {});
      starting = null;
    },
  };
}

export const FIND_EVENT = "find-progress";
