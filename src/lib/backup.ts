// Safety net (1.12.0): types and calls of the backup commands, the line the confirmations
// show ("Backs up orders (1.2 MB) first"), and `withBackup`, which runs a change with an
// automatic backup and asks when the backend needs a decision (unknown tables, over the
// limit, the backup failed). The dialogs and the Backup & Restore tab are loaded on demand
// (components/backup); this file is small on purpose.
import { invoke } from "@/lib/invoke";

import { joinSentences, type Key, tr } from "@/i18n";
import { backed, toDbError } from "@/lib/api";
import { busyCause } from "@/lib/plain/classify";
import type { DbError, DbKind, DocChange, SaveGroup, TableRef } from "@/lib/types";
import { basename, formatBytes, formatCount, formatTime } from "@/lib/utils";
import { shownKept } from "./notKept";

/** How to back up, as the backend takes it. */
/** `acceptLost`: run although what the plan's `notBackedUp` names can't be backed up (the rest as planned). */
export type Choice = "auto" | "rowsOnly" | "skip" | "acceptLost";
/** The answer to the backup question: a choice; `retry` (1.15.0: the table was busy), which
 *  runs it again as planned, asking again if it still can't be backed up; or `rollback` (the
 *  transaction has failed: the tab rolls it back, the change isn't run). */
export type Decision = Choice | "retry" | "rollback";
export type Mode = "none" | "rows" | "tables" | "unknown";
export type Op =
  | "query" | "update" | "delete" | "truncate" | "dropTable" | "alterTable" | "design" | "schemaSync"
  | "gridEdit" | "gridDelete" | "import" | "dataSync" | "datagen" | "agent" | "mongoWrite"
  | "dropCollection" | "redisWrite" | "flushDb" | "sqlFile" | "other";

export interface PlanTable {
  schema: string | null;
  name: string;
  bytes: number | null;
  rows: number | null;
  structureOnly: boolean;
  cascade: boolean;
  /** Rows mode: no key to find its rows by, so this table is taken whole (1.15.0). */
  whole?: boolean;
  /** Rows foreign keys delete or change here besides the ones the change names (1.15.0); a
   *  count is missing when they weren't counted. */
  reached?: { deletes: boolean; updates: boolean; deleted?: number | null; updated?: number | null } | null;
}

export type Why =
  | { why: "program"; keyword: string }
  | { why: "unreadable" }
  | { why: "unfamiliar"; keyword: string }
  | { why: "transaction"; keyword: string }
  | { why: "nameContext"; keyword: string }
  | { why: "function"; name: string }
  | { why: "view"; name: string }
  | { why: "foreignPartition"; table: string }
  | { why: "notFound"; name: string }
  | { why: "ambiguous"; name: string }
  | { why: "dependents"; what: string }
  | { why: "cascadeHidden"; table: string }
  /** The statement changes every row of the table, some of which row level security hides. */
  | { why: "rowsHidden"; table: string }
  /** A table of another database (an attached file, `temp`); `linked`: through a foreign key. */
  | { why: "otherDatabase"; table: string; database: string; linked: boolean }
  /** It ran, changed more rows than the backup has, and was undone. */
  | { why: "moreRows"; backed: number; changed: number }
  /** MariaDB: a system-versioned table, which DBCubby can't back up yet. */
  | { why: "versioned"; table: string }
  /** MariaDB: a sequence, which DBCubby can't back up yet. */
  | { why: "sequence"; name: string }
  /** PostgreSQL `DROP DATABASE` of another database that is there: nothing of it can be backed up from this connection. */
  | { why: "dropDatabase"; name: string }
  /** MariaDB `DELETE HISTORY`: rows of a system-versioned table's history, which no backup holds. */
  | { why: "history"; table: string };

/** A database the change touches, with `otherDatabase`. `file`: SQLite only; empty for `temp`. */
export interface PlanDatabase {
  name: string;
  current: boolean;
  file?: string | null;
}

export interface BackupPlan {
  enabled: boolean;
  mode: Mode;
  op: Op | null;
  tables: PlanTable[];
  notes: { type: "trigger" | "rule" | "temporary"; table: string }[];
  why: Why | null;
  databases?: PlanDatabase[];
  totalBytes: number | null;
  limitBytes: number;
  tooBig: boolean;
  /** Over the limit was only found while reading the rows: there is no size to quote. */
  overWhileReading?: boolean;
  sizeUnknown: boolean;
  /** Why the statistics couldn't be read (an error code, or "TIMEOUT"). */
  sizeCause?: string | null;
  rowsAvailable: boolean;
  needsDecision: boolean;
  /** MySQL / MariaDB `DROP DATABASE`: what a backup can't hold yet (MariaDB's system-versioned tables and sequences), lost with it. */
  notBackedUp?: { what: "systemVersioned" | "sequence" | string; names: string[] }[];
}

export type Content = "full" | "structure" | "rows" | "mixed";

export type Source =
  | { type: "snapshot"; manual: boolean }
  | { type: "beforeChange"; op: Op; targets: string[]; statement: string | null; client: string | null; task?: string | null }
  | { type: "beforeRestore"; restoreOf: string; created: string[] };

export interface EntryTable {
  schema: string | null;
  name: string;
  rows: number;
  structureOnly: boolean;
  partial: boolean;
  /** PostgreSQL (1.15.1): the tables above it, and rows the backup doesn't have. Codes only. */
  relation?: { partitioned?: boolean; parents?: string[]; leftOut?: { why: string; tables: string[] }[] } | null;
}

export interface Entry {
  id: string;
  file: string;
  connId: string;
  connName: string;
  kind: DbKind;
  origin: { connId: string; kind: DbKind | null; host: string | null; port: number | null; database: string | null; file: string | null; user?: string | null };
  database: string | null;
  schema: string | null;
  createdMs: number;
  source: Source;
  content: Content;
  tables: EntryTable[];
  size: number;
  contentHash: string;
  damaged: string | null;
  /** What became of the change: rolled back, or COMMIT failed (it may or may not have run). */
  outcome?: "rolledBack" | "uncertain" | "pending" | null;
  /** What a snapshot of the whole database didn't back up (2.0.0): MariaDB's system-versioned tables and sequences. */
  notBackedUp?: { what: "systemVersioned" | "sequence" | string; names: string[] }[];
}

export type Method = "merge" | "alterMerge" | "rebuild" | "create" | "replace" | "newTable" | "structure" | "drop" | "leave" | "blocked";
export type ItemKind = "grant" | "rls" | "policy" | "trigger" | "inboundFk" | "view" | "sequence" | "comment" | "publication" | "foreignKey" | "searchIndex";
export interface Item {
  kind: ItemKind;
  name: string;
}

export interface TablePreview {
  id: string;
  schema: string | null;
  name: string;
  selected: boolean;
  managed: boolean;
  backupRows: number;
  currentRows: number | null;
  currentExact: boolean;
  exists: boolean;
  structureOnly: boolean;
  partial: string | null;
  key: string[];
  method: Method;
  blocked: string | null;
  changes: string[];
  /** Columns added since that go with their values, and columns whose values may
   *  change with their type (in rows the backup doesn't have, or may not have). */
  droppedColumns?: string[];
  retypedColumns?: string[];
  newRows: number | null;
  changedRows: number | null;
  missingRows: number | null;
  countedAll: boolean;
  /** No key: the whole table is put back, so rows added since the backup go (`newRows`). */
  replacesAll?: boolean;
  /** Rows whose key the change replaced: how many get it back, and how many count as added
   *  since because they can't be told to be the same row any more. */
  keysBack?: number | null;
  keysKept?: number | null;
  /** The rows were compared (or the comparison stopped at the limit). */
  compareTried?: boolean;
  /** Rows pointing at the ones deleted here; `rows` is `null` when they weren't counted. */
  cascade: { table: string; rows: number | null; action: string }[];
  /** Tables further on that may lose rows or have them changed too. */
  cascadeFurther?: string[];
  /** Tables whose foreign keys may change too (follow, empty, default) when rows get their old values back. */
  cascadeCleared?: string[];
  /** Of those linked tables, the ones whose triggers may change tables nobody backs up. */
  linkedTriggers?: string[];
  /** Restored tables whose deleted rows may take rows of this one along. */
  linkedFrom?: string[];
  triggersFire: string[];
  /** MySQL: why the table is swapped instead of merged in place (`triggers`, `engine`). */
  swapReason?: string | null;
  keep: Item[];
  rebuild: Item[];
  lost: Item[];
  newName: string | null;
  expired: number | null;
  notices?: Notice[];
}

/** Something to know about a table before and after the restore (see `Notice` in restore.rs). */
export interface Notice {
  code: "foreignRows" | "hiddenRows" | "emptyInSnapshot" | "partitionsApart" | "notAttached" | "structureMade" | "swapTwoSteps" | "swapUnlocked";
  tables: string[];
}

export interface Preview {
  entry: Entry;
  tables: TablePreview[];
  atomic: boolean;
  lockSecs: number;
  production: boolean;
  otherPlace: { from: string; to: string } | null;
  confirmName: string | null;
  asNew: boolean;
  deleteNewRows: boolean;
  /** Why the restore would be refused as asked (linked tables that can't be backed up whole). */
  refused?: string | null;
}

export interface RestoreRequest {
  entryId: string;
  backupConnId: string;
  connId: string;
  database?: string | null;
  tables?: string[];
  asNew?: boolean;
  deleteNewRows?: boolean;
  confirm?: string | null;
  includeExpired?: boolean;
  /** The number of rows that go, as shown and confirmed; checked again before anything changes. */
  confirmRows?: number | null;
  /** Confirmed that rows go which couldn't be counted. */
  confirmUncounted?: boolean;
}

export interface TableDone {
  id: string;
  method: Method;
  updated: number;
  inserted: number;
  deleted: number;
  rebuilt: Item[];
  lost: Item[];
  newName: string | null;
  notices?: Notice[];
  /** Undo: why it was left although it was to go (a whole sentence). */
  why?: string | null;
  /** Redis: the keys the server wouldn't let be written, let be written only in part, or took
   *  away and wouldn't let be written again (100 of them, in this order: the ones that are gone,
   *  then the ones maybe written in part, then the ones not written; `lostKeyCount` counts them
   *  all). */
  lostKeys?: LostKey[];
  lostKeyCount?: number;
  /** Of those, the keys that are gone (`LostKey.gone`), listed or not; absent when none. The
   *  headline and what to do next go by this, not by the list. */
  goneKeyCount?: number;
}

/** A key a restore didn't put back as it was in the backup. */
export interface LostKey {
  /** As keys are shown elsewhere (in hex when it isn't text), cut when long. */
  name: string;
  /** Some of its commands were done: the key is there, maybe only in part (otherwise it
   *  wasn't restored at all). */
  partly: boolean;
  /** It was there and was deleted to be overwritten, the backup's value wasn't written, and it
   *  isn't there now: its value is in the "before restore" backup. */
  gone?: boolean;
  /** What the server answered. */
  reason: string;
}

export interface Outcome {
  beforeId: string | null;
  /** Redis: when that backup was made (to name it in the list). */
  beforeCreatedMs?: number;
  /** Undo: the backup of the tables (collections, keys) it deleted. */
  droppedId?: string | null;
  /** Undo: why the tables the restore made stay although they were to go, and what was done
   *  all the same. Takes the place of "undone" and of a line for each. */
  madeKept?: string | null;
  tables: TableDone[];
  /** Other tables whose rows went or changed with the deleted ones, through foreign keys. */
  linked?: string[];
  elapsedMs: number;
}

export type Every = "day" | "week" | "hours";
export interface ConnPolicy {
  beforeChange: boolean;
  snapshot: boolean;
  every: Every;
  hours: number;
  keep: number;
  lastRunMs: number;
  lastOk: boolean;
  lastError: string | null;
}
export interface PolicyView {
  policy: ConnPolicy;
  /** Made before 1.12.0 and never set: snapshots off, the one-time suggestion applies. */
  legacy: boolean;
  running: boolean;
  /** The hosting provider recognised by host name. */
  provider: import("@/lib/project").Provider | null;
  /** MySQL swaps stopped half way that the clean-up at start couldn't finish. */
  unfinished?: Unfinished[];
  /** Swaps the clean-up at start finished, until the notice is closed. */
  repaired?: Repaired[];
}

export interface UnfinishedProblem {
  what: "trigger" | "foreignKey" | "constraint" | "dropOld" | "dropTemp" | "keptOld" | "putBack" | "nameTaken" | "keptTemp" | "tempGone";
  name: string;
  error: string;
  /** A trigger that couldn't be created again: its CREATE TRIGGER statement. */
  sql?: string;
}

/** A swap the clean-up at start finished: a one-time notice. */
export interface Repaired {
  database: string;
  table: string;
  triggers: string[];
  fks: string[];
  atMs: number;
}

export interface Unfinished {
  database: string;
  table: string;
  leftover: string;
  problems: UnfinishedProblem[];
  /** The restore ran on another server than the connection leads to now: nothing is done. */
  elsewhere?: { from: string; to: string };
}

/** One line per thing the clean-up couldn't put back or drop; on another server,
 *  only that. */
export function unfinishedLines(u: Unfinished): string[] {
  if (u.elsewhere) return [tr("backup.unfinishedElsewhere", u.elsewhere)];
  return u.problems.map((p) => {
    switch (p.what) {
      case "trigger":
        return tr("backup.unfinishedTrigger", { name: p.name, error: p.error });
      case "foreignKey":
        return tr("backup.unfinishedFk", { name: p.name, table: u.table, error: p.error });
      case "constraint":
        return tr("backup.unfinishedConstraint", { name: p.name, error: p.error });
      case "dropOld":
        return tr("backup.unfinishedDropOld", { name: p.name, error: p.error });
      case "keptOld":
        return tr("backup.unfinishedKeptOld", { name: p.name });
      case "putBack":
        return tr("backup.unfinishedPutBack", { name: p.name, table: u.table, error: p.error });
      // 1.17.0: stopped between the two renames, and another table took the name.
      // With the restored copy gone, the table under the name may be
      // the restored one: said without telling to rename or drop it.
      case "nameTaken":
        return u.problems.some((q) => q.what === "tempGone")
          ? tr("backup.unfinishedNameTakenUnsure", { name: p.name, table: u.table })
          : tr("backup.unfinishedNameTaken", { name: p.name, table: u.table });
      case "keptTemp":
        return tr("backup.unfinishedKeptTemp", { name: p.name });
      // The copy restored from the backup is gone, so whose the name is can't be told.
      case "tempGone":
        return tr("backup.unfinishedTempGone", { name: p.name, table: u.table });
      default:
        return tr("backup.unfinishedDropTemp", { name: p.name, error: p.error });
    }
  });
}

/** The hint under the problems: a trigger that couldn't be created is about the account's
 *  rights; anything else is fixed by hand. What is on another server says itself
 *  what to do. */
export function unfinishedHint(all: Unfinished[]): string {
  const items = all.filter((u) => !u.elsewhere);
  if (items.length === 0) return "";
  const trigger = items.some((u) => u.problems.some((p) => p.what === "trigger"));
  return tr(trigger ? "backup.unfinishedTriggerHint" : "backup.unfinishedHint");
}

/** "Restoring orders last time didn't finish; finished at start: trigger x created again,
 *  foreign key y pointed back". */
export function repairedLine(r: Repaired): string {
  const table = r.database ? `${r.database}.${r.table}` : r.table;
  const done = tr("backup.repairedDone", { table });
  const parts: string[] = [];
  const sep = tr("common.listSep");
  if (r.triggers.length > 0) parts.push(tr("backup.repairedTriggers", { names: r.triggers.join(sep) }));
  if (r.fks.length > 0) parts.push(tr("backup.repairedFks", { names: r.fks.join(sep) }));
  return parts.length > 0 ? tr("backup.repairedWith", { done, what: parts.join(tr("backup.repairedSep")) }) : done;
}

export interface Usage {
  /** The backups and the folders set aside. */
  totalBytes: number;
  byConn: { connId: string; connName: string; bytes: number; count: number }[];
  setAsideBytes?: number;
  limitBytes?: number;
  /** Over the limit with nothing more the clean-up may delete (protected or set aside). */
  stuckOverLimit?: boolean;
}

/** The usage line of the settings page (and the backups page's warning when stuck). */
export function usageLine(u: Usage, cap: number): { text: string; warn: boolean } {
  const size = formatBytes(u.totalBytes);
  const aside = (u.setAsideBytes ?? 0) > 0 ? tr("backup.usageSetAside", { size: formatBytes(u.setAsideBytes ?? 0) }) : "";
  if (u.stuckOverLimit) return { text: tr("backup.stuckOverLimit", { size, cap: formatBytes(cap) }) + aside, warn: true };
  if (u.totalBytes > cap) return { text: tr("backup.overCap", { size, cap: formatBytes(cap) }) + aside, warn: true };
  return { text: tr("backup.totalUsage", { size }) + aside, warn: false };
}

export type What =
  | { what: "tableGone" }
  | { what: "tableNew" }
  | { what: "columnGone"; column: string }
  | { what: "columnNew"; column: string }
  | { what: "typeChanged"; column: string; from: string; to: string }
  | { what: "indexGone"; index: string }
  | { what: "emptied"; from: number }
  | { what: "shrunk"; from: number; to: number }
  | { what: "other" };

export type DriftChange = What & {
  schema: string | null;
  table: string;
  approx: boolean;
  own: boolean;
  backup: string | null;
};

export interface DriftReport {
  connId: string;
  database: string;
  sinceMs: number;
  foundMs: number;
  changes: DriftChange[];
  /** When statements whose tables couldn't be told were run in DBCubby. */
  unknownOwn?: number[];
}

export interface SetAside {
  name: string;
  atMs: number;
  bytes: number;
  files: number;
}

export interface KeyState {
  /** The key is missing while old backups are there: they can't be opened, no new backup. */
  lost: boolean;
  /** The Keychain holds another key than the one the backups were made with (an older one came back). */
  changed?: boolean;
  setAside: SetAside[];
}

export interface Recovered {
  moved: number;
  kept: number;
  conns: string[];
}

export interface Exported {
  /** SQL: what to do before loading the file, and what it leaves out. */
  notes: string[];
  files: string[];
  tables: number;
  rows: number;
}

export interface Target {
  schema: string | null;
  name: string;
  effect: "data" | "structure";
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toDbError(e);
  }
}

export const backupApi = {
  plan: (sessionId: string, database: string | null, statements: string[], bound = false) =>
    call<BackupPlan[]>("backup_plan", { sessionId, database, statements, bound }),
  /** What a grid save takes along through foreign keys (one plan per group, 1.15.0). */
  planRows: (sessionId: string, database: string | null, groups: SaveGroup[]) =>
    call<BackupPlan[]>("backup_plan_rows", { sessionId, database, groups }),
  /** The documents a save changes or deletes (1.15.0). */
  planDocs: (sessionId: string, database: string, collection: string, changes: DocChange[]) =>
    call<BackupPlan>("backup_plan_docs", { sessionId, database, collection, changes }),
  planTables: (connId: string, database: string | null, op: Op, targets: Target[]) =>
    call<BackupPlan>("backup_plan_tables", { connId, database, op, targets }),
  list: (connId: string | null) => call<Entry[]>("backup_list", { connId }),
  remove: (connId: string, ids: string[]) => call<void>("backup_delete", { connId, ids }),
  preview: (request: RestoreRequest) => call<Preview>("backup_preview", { request }),
  restore: (request: RestoreRequest) => call<Outcome>("backup_restore", { request }),
  undo: (connId: string, beforeId: string, deleteNewRows: boolean, confirm: string | null, confirmRows: number | null, confirmUncounted = false) =>
    call<Outcome>("backup_undo", { connId, beforeId, deleteNewRows, confirm, confirmRows, confirmUncounted }),
  undoPreview: (connId: string, beforeId: string, deleteNewRows: boolean) =>
    call<Preview>("backup_undo_preview", { connId, beforeId, deleteNewRows }),
  keyState: () => call<KeyState>("backup_key_state"),
  startOver: () => call<KeyState>("backup_start_over"),
  setAsideDelete: (name: string) => call<KeyState>("backup_set_aside_delete", { name }),
  recoverSetAside: () => call<Recovered>("backup_recover_set_aside"),
  snapshotNow: (connId: string) => call<Entry>("backup_snapshot_now", { connId }),
  cancel: (connId: string) => call<boolean>("backup_cancel", { connId }),
  policyGet: (connId: string) => call<PolicyView>("backup_policy_get", { connId }),
  retryLeftovers: (connId: string) => call<Unfinished[]>("backup_retry_leftovers", { connId }),
  dismissRepaired: (connId: string) => call<void>("backup_dismiss_repaired", { connId }),
  policySet: (connId: string, policy: ConnPolicy) => call<void>("backup_policy_set", { connId, policy }),
  usage: () => call<Usage>("backup_usage"),
  driftCheck: (connId: string, database: string | null) => call<DriftReport | null>("backup_drift_check", { connId, database }),
  driftLog: (connId: string) => call<DriftReport[]>("backup_drift_log", { connId }),
  exportTo: (connId: string, id: string, path: string) => call<Exported>("backup_export", { connId, id, path }),
  agentPlan: (id: number) => call<BackupPlan | null>("agent_approval_backup", { id }),
};

/** The error says the change did not run because of the backup (a decision is needed, or it failed). */
export function isBackupStop(e: DbError): boolean {
  return e.code === "BACKUP_DECISION" || e.code === "BACKUP_FAILED";
}

export function planOf(e: DbError): BackupPlan | null {
  const p = e.data?.backupPlan;
  return p && typeof p === "object" ? (p as BackupPlan) : null;
}

/** "orders", "public.orders" (schema shown when it isn't the default one). */
export function tableText(t: { schema: string | null; name: string }): string {
  return t.schema && t.schema !== "public" && t.schema !== "main" ? `${t.schema}.${t.name}` : t.name;
}

/** A backup page's table filter (opened from a table's menu). */
export interface TableFilter {
  database?: string | null;
  schema: string | null;
  name: string;
}

/**
 * Whether a backup has the filter's table. MySQL and PostgreSQL also match the database
 * (1.17.0): a same-named table of another database is another table. MySQL database names
 * compare without case (macOS and Windows servers fold them); old filters without one match
 * any database, as before.
 */
export function hasFilterTable(e: Pick<Entry, "kind" | "database" | "tables">, f: TableFilter): boolean {
  if (f.database && e.database && (e.kind === "mysql" || e.kind === "postgres")) {
    const same = e.kind === "mysql" ? f.database.toLowerCase() === e.database.toLowerCase() : f.database === e.database;
    if (!same) return false;
  }
  return e.tables.some((t) => t.name === f.name && (!f.schema || !t.schema || t.schema === f.schema));
}

/** The filter as shown: MySQL names its database ("shop.orders"), the rest as [`tableText`]. */
export function filterText(f: TableFilter, kind: DbKind | undefined): string {
  return kind === "mysql" && f.database ? `${f.database}.${f.name}` : tableText(f);
}

function changeTable(c: DriftChange): string {
  return tableText({ schema: c.schema, name: c.table });
}

function tablesText(tables: PlanTable[], max = 3): string {
  const names = tables.slice(0, max).map(tableText);
  const more = tables.length - names.length;
  const list = names.join(tr("common.listSep"));
  return more > 0 ? tr("backup.andMore", { list, count: tables.length }) : list;
}

export interface PlanLine {
  text: string;
  tone: "ok" | "warn" | "off";
  /** It can't be backed up as planned: the question comes when it runs. */
  asks?: boolean;
  /** Objects that aren't backed up and are lost with the change. */
  lost?: boolean;
  /** With `asks`: it is known not to be possible (the line names what and why). */
  cantBackUp?: boolean;
}

/** Documents of a collection, backed up by `_id` (rows mode of a MongoDB save). */
export function plansDocs(plan: BackupPlan | null | undefined): boolean {
  return plan?.mode === "rows" && plan.op === "mongoWrite";
}

/** How a line is shown. `chooseBelow`: in a window that asks right there (the AI tool's approval
 *  window), so a backup that can't go as planned says "choose below", not "you'll be asked when it
 *  runs" (no question comes later there). */
export interface PlanLineOptions {
  chooseBelow?: boolean;
}

/** The line a confirmation shows about the backup, or `null` when there is nothing to say. */
export function planLine(plan: BackupPlan | null | undefined, opts: PlanLineOptions = {}): PlanLine | null {
  if (!plan) return null;
  const below = !!opts.chooseBelow;
  if (!plan.enabled) return { text: tr("backup.offForConnection"), tone: "off" };
  switch (plan.mode) {
    case "none":
      return null;
    case "unknown":
      // The table is known, only not all of it can be backed up: that sentence alone.
      return namesTable(plan.why) ? { text: whyText(plan.why), tone: "warn", asks: true, cantBackUp: true } : { text: tr("backup.cantTellTables"), tone: "warn", asks: true };
    case "rows": {
      if (plansDocs(plan)) {
        const n = plan.tables[0]?.rows ?? 0;
        if (!plan.needsDecision) return { text: tr("backup.firstDocs", { n }), tone: "ok" };
        return { text: tr(below ? "backup.overLimitDocsBelow" : "backup.overLimitDocs", { n, size: plan.totalBytes != null ? formatBytes(plan.totalBytes) : "?", limit: formatBytes(plan.limitBytes) }), tone: "warn", asks: true };
      }
      if (plan.needsDecision && plan.tooBig) return { text: tr(below ? "backup.overLimitRowsBelow" : "backup.overLimitRows", { tables: tablesText(plan.tables), size: plan.totalBytes != null ? formatBytes(plan.totalBytes) : "?", limit: formatBytes(plan.limitBytes) }), tone: "warn", asks: true };
      const byRow = plan.tables.filter((t) => !t.whole);
      return { text: tr("backup.firstRows", { tables: tablesText(byRow.length > 0 ? byRow : plan.tables) }), tone: "ok" };
    }
    case "tables": {
      if (plan.tables.length === 0) return null;
      const structure = plan.tables.every((t) => t.structureOnly);
      const size = plan.totalBytes != null ? formatBytes(plan.totalBytes) : null;
      if (plan.tooBig) {
        return { text: tr(below ? "backup.overLimitBelow" : "backup.overLimit", { tables: tablesText(plan.tables), size: size ?? "?", limit: formatBytes(plan.limitBytes) }), tone: "warn", asks: true };
      }
      if (plan.sizeUnknown && !structure) return { text: tr(below ? "backup.sizeUnknownBelow" : "backup.sizeUnknown", { tables: tablesText(plan.tables) }), tone: "warn", asks: true };
      if (structure) return { text: tr("backup.firstStructure", { tables: tablesText(plan.tables) }), tone: "ok" };
      return { text: size ? tr("backup.firstTablesSize", { tables: tablesText(plan.tables), size }) : tr("backup.firstTables", { tables: tablesText(plan.tables) }), tone: "ok" };
    }
  }
}

/** 「系统版本表 a、序列 s 不会备份，删了找不回来」: what a `DROP DATABASE` loses that no backup holds. */
export function lostLine(plan: BackupPlan | null | undefined): PlanLine | null {
  const what = lostWhat(plan);
  return what ? { text: tr("backup.lostOnDrop", { what }), tone: "warn", lost: true } : null;
}

/** A dropped PostgreSQL schema, or MySQL / MariaDB database (`DROP DATABASE` / `DROP SCHEMA`):
 *  its tables are backed up (with their triggers, indexes, the sequences of their columns and
 *  the views that read them), but not its functions, procedures and types (PostgreSQL also
 *  foreign tables, sequences that belong to no column, and views that read none of its tables;
 *  MySQL / MariaDB events, and views: MySQL 8 has only those reading its tables directly,
 *  MariaDB and MySQL 5.7 none). Said when the drop is backed up at all, asked about first or
 *  not; not when nothing of it can be (another PostgreSQL database). */
export function routinesLine(plan: BackupPlan | null | undefined, kind: DbKind): PlanLine | null {
  if (!plan?.enabled || plan.mode === "none" || plan.why?.why === "dropDatabase" || (kind !== "postgres" && kind !== "mysql")) return null;
  return { text: tr(kind === "postgres" ? "backup.lostRoutinesSchema" : "backup.lostRoutinesDatabase"), tone: "warn", lost: true };
}

/** 「系统版本表 a、序列 s」, `null` when there is none. */
function lostWhat(plan: BackupPlan | null | undefined): string | null {
  if (!plan?.enabled) return null;
  const of = (what: string) => (plan.notBackedUp ?? []).filter((n) => n.what === what).flatMap((n) => n.names);
  const [versioned, sequences] = [of("systemVersioned"), of("sequence")];
  const parts = [...(versioned.length > 0 ? [tr("backup.lostVersioned", { names: namesText(versioned, 6) })] : []), ...(sequences.length > 0 ? [tr("backup.lostSequences", { names: namesText(sequences, 6, true) })] : [])];
  return parts.length > 0 ? parts.join(tr("backup.lostSep")) : null;
}

/** The tables without a key next to others backed up by their rows: why they are taken whole. */
export function wholeLine(plan: BackupPlan | null | undefined): PlanLine | null {
  const whole = plan?.enabled && plan.mode === "rows" && !plan.needsDecision ? plan.tables.filter((t) => t.whole) : [];
  return whole.length > 0 ? { text: tr("backup.wholeNoKey", { tables: tablesText(whole) }), tone: "ok" } : null;
}

/** The reason names the table and says what is missing; "can't tell which tables" doesn't fit. */
export function namesTable(why: Why | null): boolean {
  return why?.why === "cascadeHidden" || why?.why === "rowsHidden" || why?.why === "otherDatabase" || why?.why === "moreRows" || why?.why === "versioned" || why?.why === "sequence" || why?.why === "dropDatabase" || why?.why === "history";
}

/**
 * Why a change's backup needs a decision (the plan of a `BACKUP_DECISION`), as the confirmation
 * says it: the sentence and what is under it. The question of a query tab and of a SQL file
 * say the same.
 */
export function decisionText(plan: BackupPlan | null): { message: string; hint: string | null } {
  // Objects no backup holds, lost with the database: asked first (the rest is backed up as before).
  const lost = lostWhat(plan);
  if (lost) return { message: tr("backup.lostOnDrop", { what: lost }), hint: tr("backup.hintLost") };
  // 1.15.0: a lock or a timeout on the statistics is "the table is busy".
  if (plan?.sizeUnknown && busyCause(plan.sizeCause)) return { message: tr("backup.busySizeMessage"), hint: tr("backup.busyHint") };
  if (plan?.why && namesTable(plan.why)) return { message: whyText(plan.why), hint: whyHint(plan.why, plan.databases) };
  if (plan?.mode === "unknown") return { message: tr("backup.unknownMessage"), hint: whyText(plan.why) };
  const size = (b: number | null) => (b != null ? formatBytes(b) : "?");
  // Found while reading: the estimate made before was under the limit, so it isn't quoted.
  if (plan?.tooBig && plan.overWhileReading) return { message: tr("backup.overWhileReading", { limit: formatBytes(plan.limitBytes) }), hint: tr("backup.limitHint") };
  if (plan?.tooBig && plan.mode === "rows") {
    const key = plansDocs(plan) ? "backup.docsTooBigMessage" : "backup.rowsTooBigMessage";
    return { message: tr(key, { size: size(plan.totalBytes), limit: formatBytes(plan.limitBytes) }), hint: tr("backup.limitHint") };
  }
  if (plan?.tooBig) return { message: tr("backup.tooBigMessage", { size: size(plan.totalBytes), limit: formatBytes(plan.limitBytes) }), hint: tr("backup.limitHint") };
  return { message: tr("backup.sizeUnknownMessage"), hint: null };
}

/** What the user can do about a reason of [`namesTable`]. */
export function whyHint(why: Why | null, databases: PlanDatabase[] = []): string | null {
  if (why?.why === "cascadeHidden") return tr("backup.hintCascadeHidden");
  if (why?.why === "rowsHidden") return tr("backup.hintRowsHidden");
  if (why?.why === "otherDatabase") return databases.some((d) => d.file != null) ? attachedHint(databases) : databasesHint(why.database, databases);
  if (why?.why === "moreRows") return tr("backup.hintMoreRows");
  if (why?.why === "versioned") return tr("backup.hintVersioned");
  if (why?.why === "sequence") return tr("backup.hintSequence");
  if (why?.why === "dropDatabase") return tr("backup.hintDropDatabase");
  if (why?.why === "history") return tr("backup.hintHistory");
  return null;
}

/** MySQL: a snapshot of every database the change touches. */
function databasesHint(other: string, databases: PlanDatabase[]): string {
  const [first, ...rest] = databases;
  return tr("backup.hintOtherDatabase", {
    first: first && !first.current ? tr("backup.namedDatabase", { name: first.name }) : tr("backup.currentDatabase", { name: first?.name ?? "" }).trim(),
    others: rest.length > 0 ? rest.map((d) => d.name).join(tr("common.listSep")) : other,
  });
}

/** SQLite: an attached file needs a connection of its own for its snapshot; `temp` and databases
 *  in memory can't be backed up at all. */
function attachedHint(databases: PlanDatabase[]): string {
  const own = databases.find((d) => d.current && d.file);
  const files = databases.filter((d) => !d.current && d.file).map((d) => d.file).join(tr("common.listSep"));
  const gone = databases.filter((d) => !d.file).map((d) => d.name).join(tr("common.listSep"));
  const current = own?.file ? basename(own.file) : "";
  const how = own && files ? tr("backup.hintAttached", { current, files }) : own ? tr("backup.hintCurrentOnly", { current }) : files ? tr("backup.hintAttachedOnly", { files }) : tr("backup.hintNotRun");
  return gone ? `${how}\n${tr("backup.hintNoFile", { names: gone })}` : how;
}

/** What foreign keys take along (1.15.0): 「还会连带删掉 items 表里 3 行、改动 a 表里别的 2 行，一起备份」;
 *  `null`: nothing. Rows that weren't counted are said too, without a number. */
export function cascadeText(plan: BackupPlan | null | undefined): string | null {
  if (!plan || !plan.enabled) return null;
  const parts: string[] = [];
  for (const t of plan.tables) {
    const r = t.reached;
    if (!r) continue;
    const table = tableText(t);
    const say = (n: number | null | undefined, counted: "backup.alongDeletes" | "backup.alongUpdates", own: "backup.alongDeletesOwn" | "backup.alongUpdatesOwn", some: "backup.alongDeletesSome" | "backup.alongUpdatesSome") => {
      if (n === 0) return;
      parts.push(n == null ? tr(some, { table }) : tr(t.cascade ? counted : own, { table, n }));
    };
    if (r.deletes) say(r.deleted, "backup.alongDeletes", "backup.alongDeletesOwn", "backup.alongDeletesSome");
    if (r.updates) say(r.updated, "backup.alongUpdates", "backup.alongUpdatesOwn", "backup.alongUpdatesSome");
  }
  if (parts.length === 0) return null;
  const list = parts.slice(0, MAX_ALONG).join(tr("common.listSep"));
  const what = parts.length > MAX_ALONG ? tr("backup.alongMore", { list, count: parts.length }) : list;
  // Not backed up as it is (too big…): the question comes first, so nothing is promised.
  return tr(plan.needsDecision || plan.mode === "unknown" ? "backup.along" : "backup.alongBackedUp", { what });
}
const MAX_ALONG = 6;

/** The lines of a grid save's preview: what foreign keys take along, and why the save will
 *  ask about its backup. The rows edited themselves are always backed up, not repeated here. */
export function savePlanLines(plans: BackupPlan[] | null | undefined): { along: string[]; asks: PlanLine[] } {
  const along = (plans ?? []).flatMap((p) => [cascadeText(p), wholeLine(p)?.text ?? null]).filter((t): t is string => t !== null);
  const asks: PlanLine[] = [];
  for (const p of plans ?? []) {
    const l = planLine(p);
    if (!l?.asks) continue;
    asks.push(l);
    if (p.mode === "unknown" && p.why && !namesTable(p.why)) asks.push({ text: whyText(p.why), tone: "warn" });
  }
  return { along: [...new Set(along)], asks };
}

/** [`savePlanLines`] for pending edits; nothing when the plan can't be had soon (the save itself
 *  still backs the rows up, or asks). */
export async function planSave(sessionId: string, database: string | null, groups: SaveGroup[]): Promise<{ along: string[]; asks: PlanLine[] }> {
  const plans = await Promise.race([
    backupApi.planRows(sessionId, database, groups).catch(() => null),
    new Promise<null>((r) => setTimeout(() => r(null), 5000)),
  ]);
  return savePlanLines(plans);
}

/** The plan of a document save; `null` when it can't be had soon (the save itself still backs the
 *  documents up, or asks). */
export async function planDocSave(sessionId: string, database: string, collection: string, changes: DocChange[]): Promise<BackupPlan | null> {
  return Promise.race([
    backupApi.planDocs(sessionId, database, collection, changes).catch(() => null),
    new Promise<null>((r) => setTimeout(() => r(null), 5000)),
  ]);
}

/** The notes of a plan: triggers or rules that may change tables the backup doesn't have, and
 *  temporary tables (never backed up; said even when nothing else is backed up). */
export function noteLines(plan: BackupPlan | null | undefined): PlanLine[] {
  if (!plan || !plan.enabled || plan.mode === "unknown") return [];
  return (plan.notes ?? [])
    .filter((n) => n.type === "temporary" || plan.mode !== "none")
    .map((n) => ({
      text:
        n.type === "temporary"
          ? tr("backup.noteTemporary", { table: n.table })
          : n.type === "rule"
            ? tr("backup.noteRule", { table: n.table })
            : // Only the rows are backed up: what a trigger changes in the same table isn't either.
              tr(plan.mode === "rows" ? "backup.noteTriggerRows" : "backup.noteTrigger", { table: n.table }),
      tone: n.type === "temporary" ? ("off" as const) : ("warn" as const),
    }));
}

/** The lines of several statements' plans, merged (one line per distinct text). */
export function planLines(plans: (BackupPlan | null | undefined)[], opts: PlanLineOptions = {}): PlanLine[] {
  const seen = new Set<string>();
  const out: PlanLine[] = [];
  for (const p of plans) {
    const along = cascadeText(p);
    for (const l of [planLine(p, opts), lostLine(p), along ? { text: along, tone: "warn" as const } : null, wholeLine(p), ...noteLines(p)]) {
      if (l && !seen.has(l.text)) {
        seen.add(l.text);
        out.push(l);
      }
    }
  }
  return out;
}

/** A failed snapshot's error code (policy.json keeps the code only), in words. */
export function errorCodeText(code: string | null): string {
  switch (code) {
    case "BACKUP_DISK_FULL":
      return tr("backup.errDiskFull");
    case "BACKUP_KEY_LOST":
      return tr("backup.keyLostTitle");
    case "BACKUP_CANCELLED":
      return tr("backup.errCancelled");
    case "CONNECTION":
      return tr("backup.errConnection");
    case "KEYCHAIN":
      return tr("backup.errKeychain");
    case "QUERY":
      return tr("backup.errQuery");
    default:
      return tr("backup.errOther", { code: code ?? "?" });
  }
}

/** What became of the change a backup was made for, in words (`null`: it went through). */
export function outcomeText(e: Entry): string | null {
  if (e.outcome === "rolledBack") return tr("backup.outcomeRolledBack");
  if (e.outcome === "uncertain") return tr("backup.outcomeUncertain");
  if (e.outcome === "pending") return tr("backup.outcomePending");
  return null;
}

/** Why the tables couldn't be told, in words. */
/** The restore preview's "all or nothing" line, by database kind (Mongo and Redis restores aren't one
 *  transaction, and their wording isn't MySQL's). `docs`: documents put back one by one. */
export function atomicNote(kind: DbKind, atomic: boolean, docs = false): string {
  if (docs) return tr("backup.notAtomicDocs");
  if (atomic) return tr("backup.atomic");
  if (kind === "redis") return tr("backup.notAtomicRedis");
  if (kind === "mongodb") return tr("backup.notAtomicMongo");
  return tr("backup.notAtomic");
}

/** Mongo (temp collection + rename) and Redis (RESTORE per key) take no table locks. */
export function locksTables(kind: DbKind): boolean {
  return kind !== "redis" && kind !== "mongodb";
}

export function whyText(why: Why | null): string {
  if (!why) return tr("backup.cantTellTables");
  switch (why.why) {
    case "program":
      return tr("backup.whyProgram", { keyword: why.keyword });
    case "unfamiliar":
      return tr("backup.whyUnfamiliar", { keyword: why.keyword });
    case "transaction":
      return tr("backup.whyTransaction", { keyword: why.keyword });
    case "nameContext":
      return tr("backup.whyNameContext", { keyword: why.keyword });
    case "function":
      return tr("backup.whyFunction", { name: why.name });
    case "view":
      return tr("backup.whyView", { name: why.name });
    case "foreignPartition":
      return tr("backup.whyForeignPartition", { table: why.table });
    case "notFound":
      return tr("backup.whyNotFound", { name: why.name });
    case "ambiguous":
      return tr("backup.whyAmbiguous", { name: why.name });
    case "dependents":
      return tr("backup.whyDependents", { what: why.what });
    case "cascadeHidden":
      return tr("backup.whyCascadeHidden", { table: why.table });
    case "rowsHidden":
      return tr("backup.whyRowsHidden", { table: why.table });
    case "otherDatabase":
      return tr(why.linked ? "backup.whyOtherDatabaseLinked" : "backup.whyOtherDatabase", { table: why.table, database: why.database });
    case "moreRows":
      return tr("backup.whyMoreRows", { backed: why.backed, changed: why.changed });
    case "versioned":
      return tr("backup.whyVersioned", { table: why.table });
    case "sequence":
      return tr("backup.whySequence", { name: why.name });
    case "dropDatabase":
      return tr("backup.whyDropDatabase", { name: why.name });
    case "history":
      return tr("backup.whyHistory", { table: why.table });
    default:
      return tr("backup.whyUnreadable");
  }
}

/** Runs a change with the automatic backup, asking when the backend needs a decision (see `backed`). */
export function withBackup<T>(fn: (choice?: Choice) => Promise<T>): Promise<T> {
  return backed((c) => fn(c ?? undefined));
}

/** Parts of a line joined with " · "; no space after full-width closing punctuation, which has its own (not "…customers）  · 结构和数据"). */
export function dotJoin(parts: string[]): string {
  return parts.reduce((acc, p, i) => (i === 0 ? p : acc + (/[\uFF09\u300D\u300F\u3011\u300B]$/.test(acc) ? "· " : " · ") + p), "");
}

/** What `sourceText` needs of an entry. */
export type Named = Pick<Entry, "kind" | "source"> & { tables?: (Pick<EntryTable, "name"> & Partial<Pick<EntryTable, "schema">>)[] };

/** A backup named in a result or an error as the backup list names it: its time and where it
 *  came from (a Redis import's summary, a restore's error). */
export type BackupName = Named & { createdMs: number };

/** What a write of Redis keys batch by batch is: a restore, an undo, an import, test data. */
export type PartBatchOf = "restore" | "undo" | "import" | "datagen";

/** Keys of one kind the batches written before the one cut short left so: how many, the first few
 *  in the order written, the server's answer for the first. */
type EarlierKeys = { count: number; keys: string[]; reason?: string };

/** Keys the batches written before left gone or maybe in part (`data.earlier`). */
type Earlier = { gone?: EarlierKeys; partly?: EarlierKeys };

/** `said` with keys the batches written before left gone or maybe in part, as a finished run says
 *  them; whether there were any. */
function sayEarlier(said: string[], earlier: Earlier | undefined): boolean {
  const one = (k: EarlierKeys | undefined, text: "backup.partBatchEarlierGone" | "backup.partBatchEarlierPartly") => {
    if (!k?.count) return false;
    const names = k.keys.join(tr("common.listSep"));
    const more = k.count - k.keys.length;
    said.push(tr(text, { count: k.count, keys: more > 0 ? tr("backup.partBatchEarlierList", { keys: names, count: more }) : names }));
    if (k.reason && k.keys.length > 0) said.push(asSentence(tr("backup.partBatchEarlierReason", { key: k.keys[0], reason: k.reason })));
    return true;
  };
  return [one(earlier?.gone, "backup.partBatchEarlierGone"), one(earlier?.partly, "backup.partBatchEarlierPartly")].some(Boolean);
}

/** An error met while a batch of Redis keys was being written (`data.partBatch`: the connection
 *  dropped, or the server stopped answering, after the batch was sent): what may have become of
 *  that batch, then where the old values are, by the backup the restore, undo or import made just
 *  before (`data.before`, named to the second as the list names two of the same minute); test
 *  data has none. Then keys the batches written before it left gone or maybe in part
 *  (`data.earlier`), as a finished run says them, and what that backup does to them: an undo
 *  wrote back only keys that were there before the restore, all of which it puts back; after a
 *  restore or an import, keys that weren't there before stay as they are. Keys skipped (not
 *  `replace`): what doing it again the same way would leave. Null for any other error. */
export function partBatchText(e: DbError, of: PartBatchOf): string | null {
  const data = e.data as { partBatch?: { replace?: boolean }; before?: BackupName; earlier?: Earlier } | undefined;
  const part = data?.partBatch;
  if (!part) return null;
  const said = [tr(part.replace ? "backup.partBatchReplace" : "backup.partBatchSkip")];
  const b = data.before;
  const where = { restore: "backup.partBatchRestore", undo: "backup.partBatchUndo", import: "backup.partBatchImport", datagen: null } as const;
  const key = where[of];
  if (part.replace && b && key) said.push(tr(key, { time: formatTime(b.createdMs, true), name: sourceText(b) }));
  else if (part.replace && of === "datagen") said.push(tr("backup.partBatchNoBackup"));
  const told = sayEarlier(said, data.earlier);
  if (told && part.replace) said.push(tr(!b || !key ? "backup.partBatchEarlierNoBackup" : of === "undo" ? "backup.partBatchEarlierBackup" : "backup.partBatchEarlierBackupNewKeysStay"));
  if (!part.replace && (of === "import" || of === "datagen")) said.push(tr(of === "import" ? "backup.partBatchSkipImport" : "backup.partBatchSkipGenerate"));
  return joinSentences(said);
}

/** A restore deleting the keys not in the backup, stopped while deleting them (`data.deleteNew`),
 *  every key of the backup in that database written: how far the deleting got, up to the batch
 *  being deleted (`cut`: the connection dropped, and it may be gone; any other error: some of it
 *  may be, as a cluster deletes it slot by slot and a later node may refuse), the databases not
 *  begun, where
 *  the old values are (`data.before`, as for a batch cut short), then the keys the writing left
 *  gone or maybe in part (`data.earlier`). Null for any other error. */
export function deleteNewText(e: DbError): string | null {
  type Stopped = { db: string; total: number; deleted: number; batch: number; cut: boolean; notYet?: string[] };
  const data = e.data as { deleteNew?: Stopped; before?: BackupName; earlier?: Earlier } | undefined;
  const d = data?.deleteNew;
  if (!d) return null;
  const said = [tr(d.cut ? "backup.restoreDeleteCut" : "backup.restoreDeleteFailed", { db: d.db, total: d.total, deleted: d.deleted, batch: d.batch })];
  if (d.notYet?.length) said.push(tr("backup.restoreDeleteNotYet", { dbs: d.notYet.join(tr("common.listSep")) }));
  const b = data.before;
  if (b) said.push(tr(d.cut ? "backup.partBatchRestore" : "backup.restoreDeleteBackup", { time: formatTime(b.createdMs, true), name: sourceText(b) }));
  if (sayEarlier(said, data.earlier)) said.push(tr(b ? "backup.partBatchEarlierBackupNewKeysStay" : "backup.partBatchEarlierNoBackup"));
  return joinSentences(said);
}

/** An undo stopped while deleting what the restore made, after its writing back left keys not
 *  written, which its message names (`data.notBack`): where their values are, the "before
 *  restore" backup it was undoing, named to the second as the list names two of the same minute.
 *  Null for any other error. (An undo whose deleting is refused as a whole returns; the card's
 *  list of keys not put back says where they are.) */
function notBackText(e: DbError): string | null {
  const from = (e.data as { notBack?: { from?: BackupName } } | undefined)?.notBack?.from;
  return from ? tr("backup.undoNotBackWhere", { time: formatTime(from.createdMs, true), name: sourceText(from) }) : null;
}

// Sentence-ending punctuation, as code points so the source stays ASCII: . ! ? and their
// full-width forms.
const SENTENCE_END = new Set([0x2e, 0x21, 0x3f, 0x3002, 0xff01, 0xff1f]);

/** `text` with a full stop of ours, unless it ends a sentence itself (a server's answer often
 *  does). */
function asSentence(text: string): string {
  const t = text.trimEnd();
  return SENTENCE_END.has(t.charCodeAt(t.length - 1)) ? text : text + tr("backup.sentenceEnd");
}

/** What a failed restore or undo says: its message as a sentence, and what `partBatchText` adds,
 *  or `deleteNewText` (a restore), or where the values not written back are (an undo). */
export function restoreErrorText(e: DbError, undo = false): string {
  const part = partBatchText(e, undo ? "undo" : "restore") ?? (undo ? notBackText(e) : deleteNewText(e));
  return part ? joinSentences([asSentence(e.message), part]) : e.message;
}

/** Backups of `list` the list would show at the same time and with the same name as another one
 *  (made the same minute: an import done twice, a restore tried again): their ids. Their time is
 *  shown to the second, as the results and errors that name a backup do. */
export function secondsShown(list: readonly (Named & Pick<Entry, "id" | "createdMs">)[]): Set<string> {
  const seen = new Map<string, string[]>();
  for (const e of list) {
    const at = `${Math.floor(e.createdMs / 60_000)}\u0000${sourceText(e)}`;
    seen.set(at, [...(seen.get(at) ?? []), e.id]);
  }
  return new Set([...seen.values()].filter((ids) => ids.length > 1).flat());
}

/** Where a backup came from, in words ("Before emptying orders", "Snapshot"…). A backup whose
 *  statement named no table (a dropped database, a Redis import or an AI tool's write…) is named
 *  by the tables it holds, the first three (a Redis backup's are its databases, "db11"); up to
 *  2.0.0 it read "some tables", which said nothing of which database was dropped. A backup that
 *  holds no table still reads "some tables". */
export function sourceText(e: Named): string {
  const s = e.source;
  if (s.type === "snapshot") return s.manual ? tr("backup.sourceSnapshotManual") : tr("backup.sourceSnapshot");
  if (s.type === "beforeRestore") return tr("backup.sourceBeforeRestore");
  const names = s.targets.length > 0 ? s.targets : (e.tables ?? []).map((t) => tableText({ schema: t.schema ?? null, name: t.name }));
  const what = names.length > 0 ? names.slice(0, 3).join(tr("common.listSep")) + (names.length > 3 ? "…" : "") : "";
  if (s.op === "agent") return tr("backup.sourceAgent", { client: s.client ?? "agent", what: what || tr("backup.someTables") });
  // One backup per "Run SQL File" run; `statement` holds the file's name.
  if (s.op === "sqlFile") return tr("backup.opSqlFile", { file: s.statement ?? "", what: what || tr("backup.someTables") });
  if (e.kind === "mongodb" && s.op === "gridEdit") return tr("backup.opDocEdit", { what: what || tr("backup.someTables") });
  if (e.kind === "mongodb" && s.op === "gridDelete") return tr("backup.opDocDelete", { what: what || tr("backup.someTables") });
  const key = OP_KEYS[s.op] ?? "backup.opOther";
  return tr(key, { what: what || tr("backup.someTables") });
}

/** The source in full, for hovering: with the statement it was made before. */
export function sourceTitle(e: Entry): string {
  const text = sourceText(e);
  const s = e.source;
  return s.type === "beforeChange" && s.statement && s.op !== "sqlFile" ? `${text}\n${shownKept(s.statement)}` : text;
}

const OP_KEYS: Partial<Record<Op, Exclude<Extract<Key, `backup.op${string}`>, "backup.opSqlFile">>> = {
  query: "backup.opQuery",
  update: "backup.opUpdate",
  delete: "backup.opDelete",
  truncate: "backup.opTruncate",
  dropTable: "backup.opDropTable",
  alterTable: "backup.opAlterTable",
  design: "backup.opDesign",
  schemaSync: "backup.opSchemaSync",
  gridEdit: "backup.opGridEdit",
  gridDelete: "backup.opGridDelete",
  import: "backup.opImport",
  dataSync: "backup.opDataSync",
  mongoWrite: "backup.opMongoWrite",
  dropCollection: "backup.opDropCollection",
  redisWrite: "backup.opRedisWrite",
  flushDb: "backup.opFlushDb",
};

export function contentText(c: Content, kind?: DbKind): string {
  if (c === "rows" && kind === "mongodb") return tr("backup.contentDocs");
  switch (c) {
    case "structure":
      return tr("backup.contentStructure");
    case "rows":
      return tr("backup.contentRows");
    case "mixed":
      return tr("backup.contentMixed");
    default:
      return tr("backup.contentFull");
  }
}

/** [`contentText`] of a backup: tables without a key are in a rows backup whole, which is said
 *  with how many; "structure only" only where a table has no data in it. */
export function entryContent(e: Pick<Entry, "content" | "kind" | "tables">): string {
  const relational = e.kind !== "mongodb" && e.kind !== "redis";
  if (!relational || (e.content !== "rows" && e.content !== "mixed") || e.tables.length === 0 || e.tables.some((t) => t.structureOnly)) return contentText(e.content, e.kind);
  const whole = e.tables.filter((t) => !t.partial).length;
  if (whole === e.tables.length) return tr("backup.contentFull");
  return whole > 0 ? tr("backup.contentRowsWhole", { count: whole }) : tr("backup.contentRows");
}

/** The rows a backup doesn't have, and the objects a snapshot didn't back up, a sentence each; none when it has them all. */
export function leftOutNotes(e: Pick<Entry, "tables" | "notBackedUp">): string[] {
  const of = (why: string) => [...new Set(e.tables.flatMap((t) => (t.relation?.leftOut ?? []).filter((l) => l.why === why).flatMap((l) => l.tables)))];
  const [foreign, hidden] = [of("foreignTable"), of("rowSecurity")];
  return [...(foreign.length > 0 ? [tr("backup.leftOutForeign", { tables: namesText(foreign, 6) })] : []), ...(hidden.length > 0 ? [tr("backup.leftOutHidden", { tables: namesText(hidden, 6) })] : []), ...notBackedUpNotes(e)];
}

/** The objects a snapshot of the whole database didn't back up (MariaDB's system-versioned tables and sequences), a sentence each, with what can be done. */
export function notBackedUpNotes(e: Pick<Entry, "notBackedUp">): string[] {
  const of = (what: string) => (e.notBackedUp ?? []).filter((n) => n.what === what).flatMap((n) => n.names);
  const [versioned, sequences] = [of("systemVersioned"), of("sequence")];
  return [...(versioned.length > 0 ? [tr("backup.notBackedUpVersioned", { tables: namesText(versioned, 6) })] : []), ...(sequences.length > 0 ? [tr("backup.notBackedUpSequences", { names: namesText(sequences, 6, true) })] : [])];
}

/** A notice in words. */
export function noticeText(n: Notice): string {
  const tables = namesText(n.tables, 6);
  switch (n.code) {
    case "foreignRows":
      return tr("backup.leftOutForeign", { tables });
    case "hiddenRows":
      return tr("backup.noticeHiddenRows");
    case "emptyInSnapshot":
      return tr("backup.noticeEmptyInSnapshot");
    case "partitionsApart":
      return n.tables.length > 0 ? tr("backup.noticePartitionsApart", { tables }) : tr("backup.noticePartitionsMissing");
    case "notAttached":
      return tr("backup.noticeNotAttached", { tables });
    case "structureMade":
      return tr("backup.noticeStructureMade");
    case "swapTwoSteps":
      return tr("backup.noticeSwapTwoSteps");
    case "swapUnlocked":
      return tr("backup.noticeSwapUnlocked");
    default:
      return "";
  }
}

/** One change in words ("users 表少了 phone 列"). */
export function changeText(c: DriftChange): string {
  const table = changeTable(c);
  switch (c.what) {
    case "tableGone":
      return tr("backup.driftTableGone", { table });
    case "tableNew":
      return tr("backup.driftTableNew", { table });
    case "columnGone":
      return tr("backup.driftColumnGone", { table, column: c.column });
    case "columnNew":
      return tr("backup.driftColumnNew", { table, column: c.column });
    case "typeChanged":
      return tr("backup.driftTypeChanged", { table, column: c.column, from: c.from, to: c.to });
    case "indexGone":
      return tr("backup.driftIndexGone", { table, index: c.index });
    case "emptied":
      return c.approx
        ? tr("backup.driftEmptiedAbout", { table, from: formatCount(c.from) })
        : tr("backup.driftEmptied", { table, from: formatCount(c.from) });
    case "shrunk":
      return c.approx
        ? tr("backup.driftShrunkAbout", { table, from: formatCount(c.from), to: formatCount(c.to) })
        : tr("backup.driftShrunk", { table, from: formatCount(c.from), to: formatCount(c.to) });
    default:
      return tr("backup.driftOther", { table });
  }
}

/** "昨天 15:20" / "Yesterday 15:20" / "12-08 15:20". */
export function sinceText(ms: number, now = Date.now()): string {
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  const hm = `${pad(d.getHours())}:${pad(d.getMinutes())}`;
  const today = new Date(now);
  const yesterday = new Date(now - 86_400_000);
  if (d.toDateString() === today.toDateString()) return tr("backup.todayAt", { time: hm });
  if (d.toDateString() === yesterday.toDateString()) return tr("backup.yesterdayAt", { time: hm });
  const md = `${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
  return d.getFullYear() === today.getFullYear() ? `${md} ${hm}` : `${d.getFullYear()}-${md} ${hm}`;
}

/** The sentence of a report: "Since yesterday 15:20: …; …." (outside changes only). */
export function driftSentence(r: DriftReport, now = Date.now()): string {
  const parts = r.changes.filter((c) => !c.own).map(changeText);
  return tr("backup.driftSince", { since: sinceText(r.sinceMs, now), changes: parts.join(tr("backup.clauseSep")) });
}

/** "You ran statements in DBCubby whose tables couldn't be told (time, …)", or `null`. */
export function unknownOwnSentence(r: DriftReport, now = Date.now()): string | null {
  // A statement asked about and then run is marked twice: times are merged by the minute shown.
  const at = [...new Set([...(r.unknownOwn ?? [])].sort((a, b) => a - b).map((ms) => sinceText(ms, now)))];
  if (at.length === 0) return null;
  const shown = at.slice(0, 3);
  const times = at.length > 3 ? tr("backup.timesMore", { list: shown.join(tr("common.listSep")), count: at.length }) : shown.join(tr("common.listSep"));
  return tr("backup.unknownOwn", { times });
}

/** Rows added since go from `t`: asked for, or it has no key and is replaced whole. Never from
 *  a table whose backup has only some rows. */
export function losesNew(t: TablePreview, deleteNew: boolean): boolean {
  return t.partial === null && (deleteNew || !!t.replacesAll);
}

/** The rows a restore (or undo) deletes, as the backend counts them ([`losesNew`]).
 *  `uncounted`: tables that may lose more than the number says. */
export function rowsLost(p: Preview, deleteNew: boolean): { rows: number; uncounted: string[] } {
  const losing = p.tables.filter((t) => t.selected && losesNew(t, deleteNew));
  return {
    rows: losing.reduce((n, t) => n + (t.newRows ?? 0), 0),
    uncounted: losing.filter((t) => t.exists && !t.countedAll && !t.structureOnly && t.method !== "newTable" && t.method !== "structure").map((t) => t.id),
  };
}

/** Their names, the first few when there are many. `items`: names that aren't tables (sequences),
 *  so the count after them doesn't say "tables". */
export function namesText(names: string[], max = 3, items = false): string {
  const list = names.slice(0, max).join(tr("common.listSep"));
  return names.length > max ? tr(items ? "backup.andMoreItems" : "backup.andMore", { list, count: names.length }) : list;
}

/** What an undo deletes whole: the restore made it. */
export function tablesDropped(p: Preview): TablePreview[] {
  return p.tables.filter((t) => t.selected && t.method === "drop");
}

/** The tables those rows ([`rowsLost`]) are in (not the ones that go whole). */
export function tablesLosing(p: Preview, deleteNew: boolean): string[] {
  return p.tables.filter((t) => t.selected && t.method !== "drop" && losesNew(t, deleteNew) && (t.newRows ?? 0) > 0).map((t) => t.id);
}

/** The other tables that lose rows or have them changed with the deleted ones. */
export function tablesLinked(p: Preview, deleteNew: boolean): string[] {
  const losing = p.tables.filter((t) => t.selected && losesNew(t, deleteNew));
  return [...new Set(losing.flatMap((t) => [...t.cascade.filter((c) => c.action === "cascade" || c.action === "setNull").map((c) => c.table), ...(t.cascadeFurther ?? [])]))];
}

/** The other tables whose foreign keys may change when rows get their old values back. */
export function tablesCleared(p: Preview): string[] {
  return [...new Set(p.tables.filter((t) => t.selected).flatMap((t) => t.cascadeCleared ?? []))];
}

/** The columns whose values go or may change with the structure, as `table.column`. */
export function columnsChanged(p: Preview): { dropped: string[]; retyped: string[] } {
  const of = (f: (t: TablePreview) => string[] | undefined) => p.tables.filter((t) => t.selected).flatMap((t) => (f(t) ?? []).map((c) => `${t.name}.${c}`));
  return { dropped: of((t) => t.droppedColumns), retyped: of((t) => t.retypedColumns) };
}

/** That, a sentence each. */
export function columnNotes(c: { dropped?: string[]; retyped?: string[] }): string[] {
  const note = (key: "backup.columnsDropped" | "backup.columnsRetyped", names: string[] = []) => (names.length > 0 ? [tr(key, { columns: names.join(tr("common.listSep")) })] : []);
  return [...note("backup.columnsDropped", c.dropped), ...note("backup.columnsRetyped", c.retyped)];
}

/** What a foreign key does to rows pointing at one that is deleted, in words. */
export function cascadeRowText(c: { table: string; rows: number | null; action: string }): string {
  if (c.action === "dangling") return tr("backup.cascadeDangling", { table: c.table });
  if (c.action === "stops") return tr("backup.cascadeStops", { table: c.table });
  if (c.rows === null) return tr(c.action === "cascade" ? "backup.cascadeSomeDeleted" : c.action === "restrict" ? "backup.cascadeSomeBlocks" : "backup.cascadeSomeCleared", { table: c.table });
  const p = { table: c.table, rows: c.rows };
  if (c.action === "cascade") return tr("backup.cascadeRowDeleted", p);
  if (c.action === "restrict") return tr("backup.cascadeRowBlocks", p);
  return tr("backup.cascadeRowCleared", p);
}

/** The table reference for a restore pre-selection. */
export function changeRef(c: DriftChange): string {
  return c.schema ? `${c.schema}.${c.table}` : c.table;
}

/** A table of the sidebar as a backup target (whole table: data and structure). */
export function targetOf(kind: DbKind, t: TableRef): Target {
  return { schema: kind === "postgres" ? (t.schema ?? "public") : null, name: t.name, effect: "data" };
}

/** The connection's plan for a table operation, `null` when it can't be had quickly. */
export async function planForTables(connId: string, database: string | null, op: Op, targets: Target[]): Promise<BackupPlan | null> {
  return Promise.race([
    backupApi.planTables(connId, database, op, targets).catch(() => null),
    new Promise<null>((r) => setTimeout(() => r(null), 2000)),
  ]);
}

/** Changes made to the backups (new, deleted, restored): open views read again. */
export const BACKUPS_CHANGED = "dbc:backups-changed";
export function notifyBackupsChanged() {
  window.dispatchEvent(new Event(BACKUPS_CHANGED));
}
