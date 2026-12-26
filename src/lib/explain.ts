// Execution plans (src-tauri/src/explain): the types the backend sends, and pure helpers for
// the plan views. The views are loaded on demand; the main bundle imports only the types.
import type { DbError, DbKind, TxInfo } from "./types";
import { tr } from "@/i18n";

export type ExplainMode = "estimate" | "analyze";

export type PlanFormat =
  | "pgJson"
  | "mysqlJson"
  | "mysqlJson2"
  | "mysqlTree"
  | "mysqlTable"
  | "sqliteQueryPlan"
  | "mongo";

export type NodeKind =
  | "fullScan"
  | "fullIndexScan"
  | "indexScan"
  | "indexOnlyScan"
  | "otherScan"
  | "join"
  | "sort"
  | "aggregate"
  | "hash"
  | "materialize"
  | "limit"
  | "filter"
  | "combine"
  | "subquery"
  | "modify"
  | "other";

export interface Buffers {
  sharedHit: number;
  sharedRead: number;
  sharedDirtied: number;
  sharedWritten: number;
  localHit: number;
  localRead: number;
  tempRead: number;
  tempWritten: number;
}

export interface Prop {
  key: string;
  value: string;
}

export interface PlanNode {
  id: number;
  parent: number | null;
  children: number[];
  depth: number;
  /** The database's own name: `Seq Scan`, `Table scan on o`, `COLLSCAN`. */
  op: string;
  /** Plain Chinese: 全表扫描. */
  label: string;
  kind: NodeKind;
  detail: string | null;
  /** `CTE x`, `InitPlan 1`, `SubPlan 2`, `子查询 #2`. */
  role: string | null;
  relation: string | null;
  schema: string | null;
  alias: string | null;
  index: string | null;
  /** Rows per loop the planner expected. */
  estRows: number | null;
  /** Rows per loop that came out. */
  actRows: number | null;
  loops: number | null;
  estLoops: number | null;
  startupCost: number | null;
  totalCost: number | null;
  selfCost: number | null;
  /** Including inputs, all loops, ms. */
  timeMs: number | null;
  selfMs: number | null;
  buffers: Buffers | null;
  filter: string | null;
  removedRows: number | null;
  conditions: Prop[];
  tableRows: number | null;
  docsExamined: number | null;
  keysExamined: number | null;
  workersPlanned: number | null;
  workersLaunched: number | null;
  neverExecuted: boolean;
  spill: string | null;
  batches: number | null;
  filesort: boolean;
  tempTable: boolean;
  props: Prop[];
}

export interface PlanSummary {
  totalMs: number | null;
  planningMs: number | null;
  totalCost: number | null;
  rowsRead: number | null;
  rowsReadEstimated: boolean;
  rowsOut: number | null;
  docsExamined: number | null;
  keysExamined: number | null;
  indexes: string[];
  fullScans: string[];
  triggers: Prop[];
  settings: Prop[];
  jit: string | null;
}

export interface PlanTable {
  columns: string[];
  rows: (string | null)[][];
}

/** A table part (bytecode, old MySQL EXPLAIN) as tab-separated text, header first. */
export function planTableText(t: PlanTable): string {
  const cell = (v: string | null) => (v === null ? "NULL" : v.replace(/[\t\r\n]+/g, " "));
  return [t.columns.map(cell), ...t.rows.map((r) => r.map(cell))].map((r) => r.join("\t")).join("\n");
}

export type IssueKind =
  | "fullScan"
  | "misestimate"
  | "sortSpill"
  | "tempTable"
  | "hashBatches"
  | "manyLoops"
  | "filterHeavy"
  | "docsExamined";

export type Severity = "info" | "warning" | "critical";

export interface IndexSuggestion {
  schema: string | null;
  table: string;
  columns: string[];
  /** MongoDB: `db.<collection>.createIndex({…})`. */
  statement: string | null;
}

export interface Issue {
  kind: IssueKind;
  severity: Severity;
  node: number | null;
  title: string;
  detail: string;
  advice: string | null;
  index: IndexSuggestion | null;
}

export interface Executed {
  writes: boolean;
  rolledBack: boolean;
  inUserTx: boolean;
  affected: number | null;
}

export interface Plan {
  kind: DbKind;
  mode: ExplainMode;
  format: PlanFormat;
  nodes: PlanNode[];
  roots: number[];
  summary: PlanSummary;
  issues: Issue[];
  table: PlanTable | null;
  raw: string;
  bytecode: PlanTable | null;
  notes: string[];
  statement: string;
  explainSql: string;
  executed: Executed | null;
  stopped: boolean;
  serverVersion: string;
  elapsedMs: number;
}

export interface ExplainOutcome {
  plan: Plan;
  tx: TxInfo;
}

/** What became of the user's transaction a plan ran in (with a savepoint), as of now. */
export type TxSince = "open" | "committed" | "rolledBack" | "abortedCommit" | "lost" | "ended";

/**
 * The plan was taken at `at` inside the user's transaction: is that transaction still open?
 * `tx` is the tab's transaction now, `notice` the last COMMIT / ROLLBACK the tab saw.
 */
export function txSincePlan(
  at: number,
  tx: Pick<TxInfo, "status" | "startedAt"> | null,
  notice: { kind: Exclude<TxSince, "open" | "ended">; at: number } | null,
): TxSince {
  if (notice && notice.at >= at) return notice.kind;
  if (!tx || tx.status === "idle") return "ended";
  // A transaction that started after the plan is another one: the plan's has ended.
  if (tx.startedAt !== null && tx.startedAt > at) return "ended";
  return "open";
}

const TX_AFTER: Record<Exclude<TxSince, "open">, string> = {
  get committed() { return tr("explain.afterWhichTransactionWasCommitted"); },
  get rolledBack() { return tr("explain.afterWhichWholeTransactionWas"); },
  get abortedCommit() { return tr("explain.afterWhichTransactionWasAborted"); },
  get lost() { return tr("explain.afterWhichConnectionWasLost"); },
  get ended() { return tr("explain.transactionHasSinceEnded"); },
};

/** The banner's explanation for a plan run inside the user's transaction. */
export function savepointNote(writes: boolean, since: TxSince): string {
  if (writes) {
    const head = tr("explain.ranOpenTransactionSavepointRolled");
    return since === "open" ? tr("explain.earlierChangesTransactionStillThere", { head }) : tr("explain.headThenTxAfter", { head, TX_AFTER: TX_AFTER[since] });
  }
  return since === "open" ? tr("explain.ranOpenTransactionSeparatedSavepoint") : tr("explain.ranTransactionHadOpenSeparated", { TX_AFTER: TX_AFTER[since] });
}

/** One plan taken in a tab. */
export interface PlanRun {
  key: string;
  plan: Plan;
  /** Unix ms. */
  at: number;
  database: string | null;
}

export type PlanView = "tree" | "graph" | "raw" | "compare";

/** The execution plan part of a query tab. */
export interface ExplainState {
  current: PlanRun | null;
  /** Kept to compare later plans with. */
  pinned: PlanRun | null;
  error: (DbError & { docOffset?: number; cancelled?: boolean }) | null;
  /** The mode being taken right now. */
  running: ExplainMode | null;
  view: PlanView;
  selected: number | null;
}

export const EMPTY_EXPLAIN: ExplainState = {
  current: null,
  pinned: null,
  error: null,
  running: null,
  view: "tree",
  selected: null,
};

// ---------------------------------------------------------------------------------------
// Numbers
// ---------------------------------------------------------------------------------------

/** The language’s units for big row counts (`scale:suffix`, biggest first), from the dictionary. */
function compactUnits(): { scale: number; suffix: string }[] {
  return tr("explain.compactUnits")
    .split(",")
    .map((u) => {
      const [scale, suffix] = u.split(":");
      return { scale: Number(scale), suffix };
    });
}

/** Rows for narrow columns: 1,234 · 12.3 万 · 4.5 亿 (Chinese) or 12.3K · 4.5M (English). */
export function compactRows(n: number): string {
  const a = Math.abs(n);
  if (a < 10_000) return Number.isInteger(n) ? n.toLocaleString("en-US") : trimZeros(n.toFixed(a < 10 ? 2 : 1));
  for (const u of compactUnits()) {
    if (a >= u.scale) return `${trimZeros((n / u.scale).toFixed(1))}${u.suffix}`;
  }
  return Number.isInteger(n) ? n.toLocaleString("en-US") : trimZeros(n.toFixed(1));
}

/** Exact rows with separators (fractions of a row kept to 2 places: averages per loop). */
export function exactRows(n: number): string {
  return Number.isInteger(n) ? n.toLocaleString("en-US") : n.toLocaleString("en-US", { maximumFractionDigits: 2 });
}

/** 0.012 ms · 3.4 ms · 125 ms · 2.35 s · 3 min 12 s. */
export function planMs(ms: number): string {
  if (ms === 0) return "0 ms";
  if (ms < 1) return `${trimZeros(ms.toFixed(3))} ms`;
  if (ms < 100) return `${trimZeros(ms.toFixed(1))} ms`;
  if (ms < 1000) return `${Math.round(ms)} ms`;
  if (ms < 60_000) return `${trimZeros((ms / 1000).toFixed(2))} s`;
  const m = Math.floor(ms / 60_000);
  return `${m} min ${Math.round((ms % 60_000) / 1000)} s`;
}

export function planCost(c: number): string {
  if (c >= 100_000) return compactRows(Math.round(c));
  return trimZeros(c.toFixed(c < 10 ? 2 : 1));
}

function trimZeros(s: string): string {
  return s.includes(".") ? s.replace(/\.?0+$/, "") : s;
}

/** PostgreSQL pages are 8 kB. */
export function pages(n: number): string {
  const kb = n * 8;
  if (kb < 1024) return tr("explain.kB", { n: exactRows(n), kb });
  if (kb < 1024 * 1024) return tr("explain.mb", { n: exactRows(n), mb: trimZeros((kb / 1024).toFixed(1)) });
  return tr("explain.gb", { n: exactRows(n), gb: trimZeros((kb / 1024 / 1024).toFixed(2)) });
}

// ---------------------------------------------------------------------------------------
// Nodes
// ---------------------------------------------------------------------------------------

/** How far the estimate missed, when it missed by 10× or more ("8.5 万 → 12" = 7,083×). */
export const MISESTIMATE_RATIO = 10;

/** Actual / estimated rows per loop; > 1 = more rows than expected. `null`: not comparable. */
export function estimateRatio(n: PlanNode): number | null {
  if (n.estRows === null || n.actRows === null || n.neverExecuted) return null;
  // Below one row either way the ratio means nothing ("1 expected, 0 came").
  const est = Math.max(n.estRows, 1);
  const act = Math.max(n.actRows, 1);
  return act / est;
}

export function misestimated(n: PlanNode): boolean {
  const r = estimateRatio(n);
  return r !== null && (r >= MISESTIMATE_RATIO || r <= 1 / MISESTIMATE_RATIO);
}

/** `12×` / `1/40`-style words for the ratio. */
export function ratioText(r: number): string {
  if (r >= 1) return tr("explain.more", { times: r >= 100 ? compactRows(Math.round(r)) : trimZeros(r.toFixed(1)) });
  const inv = 1 / r;
  return tr("explain.fewer", { times: inv >= 100 ? compactRows(Math.round(inv)) : trimZeros(inv.toFixed(1)) });
}

/** Rows out over all loops (actual when measured, else the estimate). */
export function rowsOut(n: PlanNode): number | null {
  if (n.actRows !== null) return n.actRows * (n.loops ?? 1);
  if (n.estRows !== null) return n.estRows * (n.estLoops ?? 1);
  return null;
}

/** Share of the whole statement's time (or cost) spent in this node alone, 0–1. */
export function selfShare(plan: Plan, n: PlanNode): number | null {
  const total = planTotal(plan);
  if (!total) return null;
  if (total.by === "time") return n.selfMs !== null ? Math.min(1, n.selfMs / total.value) : null;
  return n.selfCost !== null ? Math.min(1, n.selfCost / total.value) : null;
}

/** What the heat bars measure: time when measured, else cost. */
export function planTotal(plan: Plan): { by: "time" | "cost"; value: number } | null {
  let time = 0;
  let cost = 0;
  for (const n of plan.nodes) {
    time += n.selfMs ?? 0;
    cost += n.selfCost ?? 0;
  }
  if (time > 0) return { by: "time", value: time };
  if (cost > 0) return { by: "cost", value: cost };
  return null;
}

/** Heat of a share 0–1: 0 = cool (hidden), 4 = hot. */
export function heatLevel(share: number | null): 0 | 1 | 2 | 3 | 4 {
  if (share === null || share < 0.05) return 0;
  if (share < 0.15) return 1;
  if (share < 0.3) return 2;
  if (share < 0.5) return 3;
  return 4;
}

/** Issues per node, worst first. */
export function issuesByNode(plan: Plan): Map<number, Issue[]> {
  const order: Record<Severity, number> = { critical: 0, warning: 1, info: 2 };
  const map = new Map<number, Issue[]>();
  for (const i of plan.issues) {
    if (i.node === null) continue;
    const list = map.get(i.node) ?? [];
    list.push(i);
    map.set(i.node, list);
  }
  for (const list of map.values()) list.sort((a, b) => order[a.severity] - order[b.severity]);
  return map;
}

/** `schema.table`, or the table (alias shown apart). */
export function relationName(n: PlanNode): string | null {
  if (!n.relation) return null;
  return n.schema ? `${n.schema}.${n.relation}` : n.relation;
}

// ---------------------------------------------------------------------------------------
// Tree rows
// ---------------------------------------------------------------------------------------

export interface TreeRow {
  id: number;
  depth: number;
  hasChildren: boolean;
  /** For the guide lines: whether each ancestor level (and this one) is the last child. */
  last: boolean;
}

/** Rough width of UI text at `px` (CJK a full em), for sizing columns before rendering. */
function uiTextWidth(s: string, px: number): number {
  let w = 0;
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    w += c > 0x2e80 ? px : (c >= 0x41 && c <= 0x5a) || c === 0x5f ? px * 0.66 : px * 0.56;
  }
  return w;
}

export const NAME_COL_MIN = 300;
export const NAME_COL_MAX = 760;

/**
 * Width of the tree's 操作 column: enough for the deepest row's indent, operation, warning
 * icon, table, index, operator and chips (the detail text gets a little room and is cut
 * first). Measured over every node, so expanding and collapsing does not make the column
 * jump. Between NAME_COL_MIN and NAME_COL_MAX. `chips` and `flagged` are what the row draws
 * after the name and whether it shows an issue icon.
 */
export function nameColumnWidth(
  plan: Pick<Plan, "nodes">,
  row: { chips?: (n: PlanNode) => string[]; flagged?: (n: PlanNode) => boolean } = {},
): number {
  let max = 0;
  for (const n of plan.nodes) {
    let w = 6 + n.depth * 14 + 14 + 6 + 8 + 6; // indent, chevron, dot, gaps
    if (n.role) w += uiTextWidth(n.role, 10.5) + 8 + 6;
    w += uiTextWidth(n.label, 12) * 1.05 + 6;
    if (row.flagged?.(n)) w += 14 + 6;
    if (n.relation) w += 14 + Math.min(240, uiTextWidth(n.alias ? `${n.relation} ${n.alias}` : n.relation, 12)) + 6;
    if (n.index) w += 14 + Math.min(220, uiTextWidth(n.index, 12)) + 6;
    if (n.detail) w += Math.min(120, uiTextWidth(n.detail, 12)) + 6;
    if (n.op && n.op !== n.label) w += Math.min(160, uiTextWidth(n.op, 10.5) * 1.1) + 6;
    for (const c of row.chips?.(n) ?? []) w += uiTextWidth(c, 10.5) + 8 + 4;
    max = Math.max(max, w + 8);
  }
  return Math.round(Math.min(NAME_COL_MAX, Math.max(NAME_COL_MIN, max)));
}

/** Visible rows of the tree, top to bottom, skipping the children of collapsed nodes. */
export function visibleRows(plan: Plan, collapsed: ReadonlySet<number>): TreeRow[] {
  const out: TreeRow[] = [];
  const stack: { id: number; depth: number; last: boolean }[] = [];
  for (let i = plan.roots.length - 1; i >= 0; i--) stack.push({ id: plan.roots[i], depth: 0, last: i === plan.roots.length - 1 });
  while (stack.length > 0) {
    const { id, depth, last } = stack.pop()!;
    const n = plan.nodes[id];
    if (!n) continue;
    out.push({ id, depth, hasChildren: n.children.length > 0, last });
    if (collapsed.has(id)) continue;
    for (let i = n.children.length - 1; i >= 0; i--) {
      stack.push({ id: n.children[i], depth: depth + 1, last: i === n.children.length - 1 });
    }
  }
  return out;
}

/** Ancestors of a node, root first. */
export function ancestors(plan: Plan, id: number): number[] {
  const out: number[] = [];
  let p = plan.nodes[id]?.parent ?? null;
  while (p !== null) {
    out.unshift(p);
    p = plan.nodes[p]?.parent ?? null;
  }
  return out;
}

/**
 * Nodes collapsed at first in big plans: below `depth` levels when there are more than
 * `limit` nodes, except the way down to issues (they stay in view).
 */
export function initialCollapsed(plan: Plan, limit = 200, depth = 6): Set<number> {
  const out = new Set<number>();
  if (plan.nodes.length <= limit) return out;
  const keep = new Set<number>();
  for (const i of plan.issues) if (i.node !== null) for (const a of ancestors(plan, i.node)) keep.add(a);
  for (const n of plan.nodes) {
    if (n.depth === depth && n.children.length > 0 && !keep.has(n.id)) out.add(n.id);
  }
  return out;
}

// ---------------------------------------------------------------------------------------
// Comparing two plans
// ---------------------------------------------------------------------------------------

export interface MetricDiff {
  label: string;
  before: number | null;
  after: number | null;
  /** Lower is better for every metric here. */
  format: (n: number) => string;
}

/** How one table is read, in each plan. */
export interface AccessDiff {
  table: string;
  before: string | null;
  after: string | null;
  beforeRows: number | null;
  afterRows: number | null;
  changed: boolean;
}

export interface PlanDiff {
  metrics: MetricDiff[];
  access: AccessDiff[];
  /** Operations that appeared / went away (sorts, hash joins…), by name with counts. */
  added: string[];
  removed: string[];
}

function accessWords(n: PlanNode): string {
  return n.index ? tr("explain.labelWithIndex", { label: n.label, index: n.index }) : n.label;
}

function accessOf(plan: Plan): Map<string, { words: string[]; rows: number }> {
  const map = new Map<string, { words: string[]; rows: number }>();
  for (const n of plan.nodes) {
    const name = relationName(n);
    if (!name || !(n.kind.endsWith("Scan") || n.kind === "otherScan" || n.kind === "modify")) continue;
    const e = map.get(name) ?? { words: [], rows: 0 };
    const w = accessWords(n);
    if (!e.words.includes(w)) e.words.push(w);
    // Rows read: what the scan examined (filter removals included) or put out.
    e.rows += n.docsExamined ?? (rowsOut(n) ?? 0) + (n.removedRows ?? 0);
    map.set(name, e);
  }
  return map;
}

function opCounts(plan: Plan): Map<string, number> {
  const map = new Map<string, number>();
  for (const n of plan.nodes) {
    if (n.kind.endsWith("Scan") || n.kind === "otherScan") continue;
    map.set(n.label, (map.get(n.label) ?? 0) + 1);
  }
  return map;
}

export function comparePlans(before: Plan, after: Plan): PlanDiff {
  const rows = (p: Plan) => p.summary.docsExamined ?? p.summary.rowsRead;
  const metrics: MetricDiff[] = [
    { label: tr("explain.totalTime"), before: before.summary.totalMs, after: after.summary.totalMs, format: planMs },
    { label: tr("explain.planningTime"), before: before.summary.planningMs, after: after.summary.planningMs, format: planMs },
    { label: tr("explain.cost"), before: before.summary.totalCost, after: after.summary.totalCost, format: planCost },
    { label: before.kind === "mongodb" ? tr("explain.documentsExamined") : tr("explain.rowsRead"), before: rows(before), after: rows(after), format: exactRows },
    { label: tr("explain.indexKeysExamined"), before: before.summary.keysExamined, after: after.summary.keysExamined, format: exactRows },
  ].filter((m) => m.before !== null || m.after !== null);

  const a = accessOf(before);
  const b = accessOf(after);
  const access: AccessDiff[] = [];
  for (const table of new Set([...a.keys(), ...b.keys()])) {
    const x = a.get(table);
    const y = b.get(table);
    const bw = x ? x.words.join(tr("common.listSep")) : null;
    const aw = y ? y.words.join(tr("common.listSep")) : null;
    access.push({ table, before: bw, after: aw, beforeRows: x?.rows ?? null, afterRows: y?.rows ?? null, changed: bw !== aw });
  }
  access.sort((p, q) => Number(q.changed) - Number(p.changed) || p.table.localeCompare(q.table));

  const ca = opCounts(before);
  const cb = opCounts(after);
  const added: string[] = [];
  const removed: string[] = [];
  for (const op of new Set([...ca.keys(), ...cb.keys()])) {
    const d = (cb.get(op) ?? 0) - (ca.get(op) ?? 0);
    if (d > 0) added.push(d > 1 ? `${op} ×${d}` : op);
    if (d < 0) removed.push(-d > 1 ? `${op} ×${-d}` : op);
  }
  return { metrics, access, added, removed };
}

export interface IssueDiff {
  solved: Issue[];
  added: Issue[];
  kept: number;
}

/**
 * Problems that went away or came up between two plans. An issue is the same one when it has
 * the same kind on the same table (or, for nodes without a table, the same operation); titles
 * carry numbers that change on every run, so they only identify issues that have no node.
 */
export function compareIssues(before: Plan, after: Plan): IssueDiff {
  const keyed = (plan: Plan) => {
    const seen = new Map<string, number>();
    const map = new Map<string, Issue>();
    for (const i of plan.issues) {
      const n = i.node !== null ? plan.nodes[i.node] : null;
      const base = n ? `${i.kind}:${relationName(n) ?? n.label}` : `${i.kind}:${i.title}`;
      const k = seen.get(base) ?? 0;
      seen.set(base, k + 1);
      map.set(`${base}#${k}`, i);
    }
    return map;
  };
  const a = keyed(before);
  const b = keyed(after);
  return {
    solved: [...a].filter(([k]) => !b.has(k)).map(([, i]) => i),
    added: [...b].filter(([k]) => !a.has(k)).map(([, i]) => i),
    kept: [...b.keys()].filter((k) => a.has(k)).length,
  };
}

/** "快了 12.3 倍" / "慢了 40%" / "相同" for a lower-is-better metric. */
export function changeWords(before: number | null, after: number | null): { text: string; tone: "better" | "worse" | "same" } | null {
  if (before === null || after === null) return null;
  if (before === after || (before === 0 && after === 0)) return { text: tr("dataDiff.same"), tone: "same" };
  if (after < before) {
    const times = after > 0 ? before / after : Infinity;
    if (times >= 2) return { text: times === Infinity ? tr("explain.down") : tr("explain.lower", { times: trimZeros(times.toFixed(1)) }), tone: "better" };
    return { text: tr("explain.mathLower", { Math: Math.round((1 - after / before) * 100) }), tone: "better" };
  }
  const times = before > 0 ? after / before : Infinity;
  if (times >= 2) return { text: times === Infinity ? tr("explain.up") : tr("explain.higher", { times: trimZeros(times.toFixed(1)) }), tone: "worse" };
  return { text: tr("explain.mathHigher", { Math: Math.round((after / before - 1) * 100) }), tone: "worse" };
}

// ---------------------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------------------

/** The plan as indented text (copy as text; the raw view shows the database's own output). */
export function planOutline(plan: Plan): string {
  const lines: string[] = [];
  for (const r of visibleRows(plan, new Set())) {
    const n = plan.nodes[r.id];
    const parts = [n.role ? `[${n.role}] ` : "", n.label, n.op && n.op !== n.label ? ` (${n.op})` : ""];
    const rel = relationName(n);
    if (rel) parts.push(` ${rel}${n.alias && n.alias !== n.relation ? ` ${n.alias}` : ""}`);
    if (n.index) parts.push(tr("explain.indexIndex", { index: n.index }));
    const nums: string[] = [];
    if (n.estRows !== null) nums.push(tr("explain.estRowsValue", { estRows: exactRows(n.estRows) }));
    if (n.actRows !== null) nums.push(tr("explain.actualRows", { actRows: exactRows(n.actRows) }));
    if (n.loops !== null && n.loops !== 1) nums.push(tr("explain.loopCount", { loops: exactRows(n.loops) }));
    if (n.timeMs !== null) nums.push(planMs(n.timeMs));
    if (n.totalCost !== null) nums.push(tr("explain.costValue", { totalCost: planCost(n.totalCost) }));
    if (n.neverExecuted) nums.push(tr("explain.notRun"));
    lines.push(`${"  ".repeat(r.depth)}${parts.join("")}${nums.length ? `  — ${nums.join(tr("common.commaSep"))}` : ""}`);
  }
  return lines.join("\n");
}

/** File name for saving a plan: `plan-orders-20261210-1403.json`. */
export function planFileName(plan: Plan, at: number): string {
  const d = new Date(at);
  const pad = (n: number) => String(n).padStart(2, "0");
  const stamp = `${d.getFullYear()}${pad(d.getMonth() + 1)}${pad(d.getDate())}-${pad(d.getHours())}${pad(d.getMinutes())}`;
  const table = plan.nodes.find((n) => n.relation)?.relation?.replace(/[^\w.-]+/g, "_") ?? "query";
  const ext = plan.raw.trimStart().startsWith("{") || plan.raw.trimStart().startsWith("[") ? "json" : "txt";
  return `plan-${table}-${stamp}.${ext}`;
}

// ---------------------------------------------------------------------------------------
// Graph layout
// ---------------------------------------------------------------------------------------

export const BOX_W = 200;
export const BOX_H = 60;
const GAP_X = 24;
const GAP_Y = 44;

export interface GraphBox {
  id: number;
  /** Top-left corner. */
  x: number;
  y: number;
}

export interface GraphEdge {
  /** Rows flow from `from` (child) up into `to` (parent). */
  from: number;
  to: number;
  rows: number | null;
}

/**
 * Boxes top-down, root on top: leaves take consecutive slots left to right and a parent sits
 * centered over its children, so subtrees never overlap. Trees of several roots sit side by side.
 */
export function layoutPlan(plan: Plan): { boxes: GraphBox[]; edges: GraphEdge[]; width: number; height: number } {
  const center = new Map<number, number>();
  let slot = 0;
  // Iterative post-order (plans can be deep).
  for (const root of plan.roots) {
    const stack: { id: number; done: boolean }[] = [{ id: root, done: false }];
    while (stack.length > 0) {
      const top = stack.pop()!;
      const n = plan.nodes[top.id];
      if (!n) continue;
      if (n.children.length === 0) {
        center.set(n.id, slot * (BOX_W + GAP_X) + BOX_W / 2);
        slot++;
      } else if (top.done) {
        const first = center.get(n.children[0]) ?? 0;
        const last = center.get(n.children[n.children.length - 1]) ?? first;
        center.set(n.id, (first + last) / 2);
      } else {
        stack.push({ id: n.id, done: true });
        for (let i = n.children.length - 1; i >= 0; i--) stack.push({ id: n.children[i], done: false });
      }
    }
    slot += 0.5;
  }
  const boxes: GraphBox[] = [];
  const edges: GraphEdge[] = [];
  let maxDepth = 0;
  for (const n of plan.nodes) {
    const cx = center.get(n.id);
    if (cx === undefined) continue;
    maxDepth = Math.max(maxDepth, n.depth);
    boxes.push({ id: n.id, x: cx - BOX_W / 2, y: n.depth * (BOX_H + GAP_Y) });
    if (n.parent !== null) edges.push({ from: n.id, to: n.parent, rows: rowsOut(n) });
  }
  const width = Math.max(BOX_W, Math.ceil(slot - 0.5) * (BOX_W + GAP_X) - GAP_X);
  return { boxes, edges, width, height: (maxDepth + 1) * (BOX_H + GAP_Y) - GAP_Y };
}

/** Below this zoom the boxes' text is hard to read. */
export const READABLE_K = 0.75;

/**
 * First view of the plan graph in a `w` × `h` pane. The whole plan when it fits at a readable
 * zoom; otherwise readable (the plan's width when that allows it), top aligned so the root shows,
 * horizontally centred on `rootX` — a short pane no longer starts with a tiny overview.
 */
export function initialPlanView(
  layout: { width: number; height: number },
  rootX: number,
  w: number,
  h: number,
): { x: number; y: number; k: number } {
  const pad = 24;
  const kw = (w - pad * 2) / layout.width;
  const kh = (h - pad * 2) / layout.height;
  const fit = Math.min(1, kw, kh);
  if (fit >= READABLE_K) return { k: fit, x: (w - layout.width * fit) / 2, y: Math.max(pad, (h - layout.height * fit) / 2) };
  const k = Math.min(1, Math.max(READABLE_K, kw));
  const width = layout.width * k;
  const x = width <= w - pad * 2 ? (w - width) / 2 : Math.min(pad, Math.max(w - pad - width, w / 2 - rootX * k));
  return { k, x, y: pad };
}

/** Colour of the graph's arrows: the light theme's border colour was too faint for them. */
export function planEdgeColor(hot: boolean, scheme: "light" | "dark"): string {
  if (hot) return "var(--primary)";
  return scheme === "light" ? "var(--faint-foreground)" : "var(--border-strong)";
}

/** Edge thickness 1–9 px by rows, on a log scale up to the plan's largest flow. */
export function edgeWidth(rows: number | null, max: number): number {
  if (rows === null || rows <= 0 || max <= 0) return 1;
  return 1 + 8 * (Math.log10(rows + 1) / Math.log10(max + 1));
}

/** Cuts `s` to about `units` (CJK counts double) with an ellipsis: SVG text does not truncate. */
export function fitText(s: string, units: number): string {
  let used = 0;
  for (let i = 0; i < s.length; i++) {
    used += s.charCodeAt(i) > 0x2e80 ? 1.85 : 1;
    if (used > units) return `${s.slice(0, Math.max(1, i - 1))}…`;
  }
  return s;
}
