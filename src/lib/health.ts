// Database health check (1.13.0): the backend's result types and commands, and what the tab
// works out from them (counts, new / fixed against the previous complete run, ignored). Texts
// are made in healthText.ts from the structured findings; nothing here holds a sampled value,
// a password or a key (the backend never sends one).
import type { Place } from "@/lib/place";
import { invoke } from "@/lib/invoke";

import type { DbKind } from "@/lib/types";

export type Level = "danger" | "warn" | "other";
export type Status = "ok" | "findings" | "notChecked" | "other";
export type Reason =
  | "no_permission" | "timeout" | "locked" | "unsupported_version" | "disabled_command" | "feature_off"
  | "stopped" | "overall_timeout" | "project_missing" | "unreadable" | "connection" | "error" | "other";

export interface Target {
  database?: string;
  schema?: string;
  table?: string;
  column?: string;
  object?: string;
  setting?: string;
  file?: string;
  line?: number;
}

export type Facts = Record<string, unknown>;

export interface Finding {
  check: string;
  level: Level;
  target: Target;
  facts?: Facts;
}

export interface CheckResult {
  check: string;
  status: Status;
  reason?: Reason;
  detail?: string;
  checked?: number;
  total?: number;
  more?: number;
  notes?: string[];
  facts?: Facts;
  /** Places this run couldn't look at (a locked table, a column that couldn't be sampled). */
  unseen?: Target[];
}

export interface Run {
  at: number;
  durationMs: number;
  complete: boolean;
  appVersion: string;
  kind: DbKind | null;
  database: string | null;
  checks: CheckResult[];
  findings: Finding[];
  migrations?: string[];
  projectSource?: string;
  serverVersion?: string;
  versionNum?: number;
  /** Where it looked; none when the connection was changed during it, or from an older version. */
  place?: Place;
}

export interface Ignored {
  check: string;
  target: Target;
  at: number;
}

export interface HealthFile {
  version: number;
  last: Run | null;
  previous: Run | null;
  ignored: Ignored[];
}

export interface HealthView {
  file: HealthFile;
  running: string | null;
  project: boolean;
}

export type Step =
  | "pgContext" | "pgRls" | "pgPolicies" | "pgViews" | "pgFunctions" | "pgStructure" | "pgSeqScan" | "pgAccess"
  | "myContext" | "myAccess" | "myStructure" | "mySeqScan" | "sqliteStructure" | "mongoContext" | "redisContext"
  | "redisPersistence" | "projectKeys" | "sample" | "access" | "account" | "backup";

export interface Progress {
  index: number;
  total: number;
  step: Step;
  starting: boolean;
  /** Inside a long step (sampling): [done, of] tables / fields so far. */
  part?: [number, number];
  out: { checks: CheckResult[]; findings: Finding[] };
}

/** `health-progress` events: a step started / ended, or the run finished. */
export type ProgressEvent =
  | { job: string; connId: string; progress: Progress }
  | { job: string; connId: string; finished: true; run?: Run; saveError?: { message: string } | null; error?: { message: string } };

export type Effect = "rls_enable" | "policy_add" | "invoker" | "revoke" | "index" | "index_locking" | "primary_key" | "primary_key_rewrite";

export interface FixPlan {
  effect: Effect;
  statements: string[];
  optional?: string;
  optionalIsTemplate: boolean;
}

export const EVENT_HEALTH = "health-progress";

export const healthApi = {
  load: (connId: string) => invoke<HealthView>("health_load", { connId }),
  start: (connId: string, database: string | null) => invoke<string>("health_start", { connId, database }),
  cancel: (connId: string) => invoke<void>("health_cancel", { connId }),
  ignore: (connId: string, check: string, target: Target, ignore: boolean) => invoke<HealthFile>("health_ignore", { connId, check, target, ignore }),
  fix: (connId: string, finding: Finding) => invoke<FixPlan | null>("health_fix", { connId, finding }),
};

const TARGET_KEYS: (keyof Target)[] = ["database", "schema", "table", "column", "object", "setting", "file", "line"];

/** The same problem in another run: check and target, not the facts. */
export function findingKey(check: string, target: Target): string {
  return JSON.stringify([check, ...TARGET_KEYS.map((k) => target[k] ?? null)]);
}

export function isIgnored(file: HealthFile | null, f: Finding): boolean {
  if (!file) return false;
  const key = findingKey(f.check, f.target);
  return file.ignored.some((i) => findingKey(i.check, i.target) === key);
}

/** Levels this version knows; findings with another level (from a later version) show as suggestions. */
export function levelOf(f: Finding): "danger" | "warn" {
  return f.level === "danger" ? "danger" : "warn";
}

export interface Compared {
  /** Shown findings, dangers first, not ignored. */
  findings: Finding[];
  ignored: Finding[];
  /** Keys of findings the previous complete run didn't have (empty without a previous run). */
  fresh: Set<string>;
  /** Findings of the previous run that this run looked for again in the same place and didn't
   * find (a place not looked at this time — not checked, locked, cut by a limit — doesn't count). */
  fixed: Finding[];
  ok: CheckResult[];
  notChecked: CheckResult[];
  /** Danger / suggestion counts include findings over a check's list limit (`more`). */
  counts: { danger: number; warn: number; ok: number; notChecked: number };
  /** Findings of the base run for checks this run couldn't do: still known, shown as "last time". */
  stale: Finding[];
  /** When the base run was (for "last time"). */
  staleAt: number | null;
}

/** Findings grouped by check, in the order they're shown (dangers first). */
export function groupByCheck(findings: Finding[]): { check: string; items: Finding[] }[] {
  const groups: { check: string; items: Finding[] }[] = [];
  for (const f of findings) {
    const g = groups.find((x) => x.check === f.check);
    if (g) g.items.push(f);
    else groups.push({ check: f.check, items: [f] });
  }
  return groups;
}

/** `u` names the place `t` is in: every field `u` has is the same in `t` (a table covers its columns). */
function covers(u: Target, t: Target): boolean {
  return TARGET_KEYS.every((k) => u[k] === undefined || u[k] === null || u[k] === t[k]);
}

/** Whether `run` really looked again where `f` was: its check was done, nothing of it was cut
 * (a limit, findings over the cap), and that place wasn't among the ones it couldn't look at. */
export function lookedAgain(run: Run, f: Finding): boolean {
  const c = run.checks.find((x) => x.check === f.check);
  if (!c || (c.status !== "ok" && c.status !== "findings")) return false;
  if (c.more) return false;
  const notes = c.notes ?? [];
  if (notes.includes("unseenMore")) return false;
  // Cut at a limit: only when every place left out is listed can the rest count.
  if (notes.includes("capped") && !notes.includes("unseenListed")) return false;
  const unseen = c.unseen ?? [];
  // Partly done, or fewer looked at than there are, without a list of what was missed (a file
  // written before the list existed): nothing of this check counts.
  const short = c.checked !== undefined && c.total !== undefined && c.checked < c.total;
  if ((notes.includes("partial") || short) && unseen.length === 0) return false;
  return !unseen.some((u) => covers(u, f.target));
}

/** The run to measure `run` against: the latest complete run before it, of the same database
 * (a run of another database, switched to in the tab, says nothing about this one). */
export function pickBase(run: Run, file: HealthFile | null): Run | null {
  if (!file) return null;
  const same = (r: Run | null): r is Run => !!r && r !== run && r.complete && r.at < run.at && (r.database ?? null) === (run.database ?? null) && r.kind === run.kind;
  const candidates = [file.last, file.previous].filter(same).sort((a, b) => b.at - a.at);
  return candidates[0] ?? null;
}

/** What the results page shows for `run`, measured against `base` (the previous complete run). */
export function compare(run: Run, base: Run | null, file: HealthFile | null): Compared {
  const order = (f: Finding) => (levelOf(f) === "danger" ? 0 : 1);
  const all = [...run.findings].sort((a, b) => order(a) - order(b));
  const findings = all.filter((f) => !isIgnored(file, f));
  const ignored = all.filter((f) => isIgnored(file, f));
  const now = new Set(run.findings.map((f) => findingKey(f.check, f.target)));
  const fresh = new Set<string>();
  if (base) {
    const before = new Set(base.findings.map((f) => findingKey(f.check, f.target)));
    // New only where the base really looked: its check was done and this place
    // wasn't among the ones it couldn't look at. After a timed-out run, an old problem found
    // again isn't "new".
    for (const f of run.findings) {
      const k = findingKey(f.check, f.target);
      if (!before.has(k) && lookedAgain(base, f)) fresh.add(k);
    }
  }
  // Fixed: looked for again in the same place, and not there any more.
  const fixed = base ? base.findings.filter((f) => !now.has(findingKey(f.check, f.target)) && lookedAgain(run, f)) : [];
  const ok = run.checks.filter((c) => c.status === "ok");
  // A status this version doesn't know is never shown as OK.
  const notChecked = run.checks.filter((c) => c.status === "notChecked" || c.status === "other");
  const counts = {
    danger: findings.filter((f) => levelOf(f) === "danger").length,
    warn: findings.filter((f) => levelOf(f) === "warn").length,
    ok: ok.length,
    notChecked: notChecked.length,
  };
  // Findings over the list limit count too, at the level of the ones listed for that check.
  for (const c of run.checks) {
    if (!c.more) continue;
    const listed = run.findings.find((f) => f.check === c.check);
    counts[listed && levelOf(listed) === "danger" ? "danger" : "warn"] += c.more;
  }
  // Not checked this time isn't "gone": the last complete run's findings of those checks stay visible.
  const missing = new Set(notChecked.map((c) => c.check));
  const stale = base && base !== run ? base.findings.filter((f) => missing.has(f.check) && !isIgnored(file, f)).sort((a, b) => order(a) - order(b)) : [];
  return { findings, ignored, fresh, fixed, ok, notChecked, counts, stale, staleAt: stale.length && base ? base.at : null };
}

/** Merges a step's results into the run being built (progress events). */
export function mergeStep(run: Run, out: Progress["out"]): Run {
  const checks = run.checks.filter((c) => !out.checks.some((n) => n.check === c.check));
  return { ...run, checks: [...checks, ...out.checks], findings: [...run.findings, ...out.findings] };
}

export function emptyRun(kind: DbKind | null, database: string | null): Run {
  return { at: Date.now(), durationMs: 0, complete: false, appVersion: "", kind, database, checks: [], findings: [] };
}

export function fact<T = unknown>(f: { facts?: Facts }, key: string): T | undefined {
  return f.facts?.[key] as T | undefined;
}

export function factStr(f: { facts?: Facts }, key: string): string | undefined {
  const v = f.facts?.[key];
  return typeof v === "string" ? v : undefined;
}

export function factNum(f: { facts?: Facts }, key: string): number | undefined {
  const v = f.facts?.[key];
  return typeof v === "number" ? v : undefined;
}

export function factList(f: { facts?: Facts }, key: string): string[] {
  const v = f.facts?.[key];
  return Array.isArray(v) ? v.filter((x): x is string => typeof x === "string") : [];
}
