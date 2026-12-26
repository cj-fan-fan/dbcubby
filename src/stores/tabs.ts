// Editor and table tabs. Each tab owns one backend session (its own connection), opened
// lazily on first use and closed with the tab.
import { create } from "zustand";

import type { BoundStatement } from "@/lib/sqlParams";
import type { Side as DiffSide } from "@/lib/schemaDiff";

import { showSqlPreview } from "@/components/tabs/SqlPreviewDialog";
import { chooseTxEnd } from "@/components/tabs/TxChoiceDialog";
import { chooseUnsaved } from "@/components/tabs/UnsavedDialog";
import { confirmAction } from "@/components/ui/confirm";
import { api, DEFAULT_MAX_ROWS, errorTx, isSessionGone, toDbError } from "@/lib/api";
import type { StoredChart } from "@/lib/chartState";
import { cursorOf, consoleInputOf, forgetTabExtras, type RestoredNote, type SavedTab } from "@/lib/openTabs";
import type { ExplainState } from "@/lib/explain";
import { bytesText, dbIndex, dbName, sameBytes } from "@/lib/redis";
import { notifyHistory } from "@/lib/historyBus";
import { notStopped } from "@/lib/plain/classify";
import { movedFrom, type Place, placeLabel, type Seen, seenOf } from "@/lib/place";
import { traceAfterPaint, traceMark } from "@/lib/trace";
import {
  anyEdits,
  applySavedGroups,
  buildGroups,
  editsCount,
  type GroupRef,
  noEdits,
  resultModel,
} from "@/lib/resultEdit";
import { looksLikeMysqlCompound, quoteIdent } from "@/lib/sql";
import {
  applySaved,
  buildChanges,
  type ChangeRef,
  describeRow,
  editCount,
  type Edits,
  hasEdits,
  NO_EDITS,
  rowKeys,
} from "@/lib/tableEdit";
import type {
  Change,
  DbError,
  DocResult,
  ExecuteOutcome,
  GroupsOutcome,
  KvBytes,
  QueryResult,
  ResultEditInfo,
  SaveGroup,
  SaveOutcome,
  SortSpec,
  TableMeta,
  TableRef,
  TunnelEvent,
  TxInfo,
} from "@/lib/types";
import { formatCount, uid } from "@/lib/utils";

import { nodeKey, setDisconnectGuard, tablesKey, useConnections } from "./connections";
import { forgetFkDenied } from "./novice";
import { useUi } from "./ui";
import { type Args, type Key, tr } from "@/i18n";

export interface TabError extends DbError {
  /** Offset of the error in the editor document, when the server reported a position. */
  docOffset?: number;
  /** The statement stopped because the user pressed Stop. */
  cancelled?: boolean;
  /** The message itself says it stopped (no "Stopped ·" in front of it). */
  saysStopped?: boolean;
}

/** A title the app made from the dictionary: re-translated when the UI language switches. */
export interface TitleKey {
  key: Key;
  params?: Record<string, string | number>;
}

interface TabBase {
  id: string;
  title: string;
  /** Set while `title` is the app's own text (not a table, file or user name). */
  titleKey?: TitleKey;
  connId: string;
  /** Where what the tab shows was read (a table, a document, a key), or where its statements are
   *  meant for (an editor). Writing from the tab names it: elsewhere nothing is written. */
  from?: Place | null;
  sessionId: string | null;
  error: TabError | null;
  /** 1.17.0: brought back from the last run and not opened yet: nothing is read or connected
   *  until it is clicked (editors show their text and connect when run). */
  dormant?: boolean;
  /** 1.17.0: what to say about how it came back (no text kept, a transaction lost). */
  restored?: RestoredNote;
}

/** Status-bar line of tabs that keep their data in the view (collection, Redis). */
export interface TabStatus {
  text: string;
  tone?: "error" | "muted";
}

/** A statement to run and where it starts in the editor. */
export interface RunStatement {
  sql: string;
  from: number;
  /** Placeholder values filled in the panel: what is sent instead of `sql`. */
  bind?: BoundStatement;
}

/** Something that happened to the tab's transaction, shown until the next run. */
export interface TxNotice {
  kind: "committed" | "rolledBack" | "abortedCommit" | "lost";
  statements: number;
  at: number;
}

export type CommitMode = "auto" | "manual";

/** Editing of one query result: what can be edited, the pending edits (one per source), undo. */
export interface ResultEdit {
  /** `null` while the analysis runs (or when it failed: `infoError`). */
  info: ResultEditInfo | null;
  infoError: string | null;
  edits: Edits[];
  undo: Edits[][];
  redo: Edits[][];
}

/** A failed save of query-result edits: the result, table use and change it failed at. */
export type ResultSaveError = DbError & {
  result: number | null;
  source: number | null;
  ref: ChangeRef | null;
  row?: string | null;
  inTx: boolean;
};

export interface PinnedResult {
  id: string;
  result: QueryResult;
  /** When it was pinned (ms). */
  at: number;
}

export interface QueryTab extends TabBase {
  kind: "query";
  database: string | null;
  sql: string;
  /** Manual: a transaction is opened before the first statement; 提交 / 回滚 end it. */
  commitMode: CommitMode;
  /** Transaction state the server reported after the last request. */
  tx: TxInfo | null;
  /** COMMIT / ROLLBACK in progress. */
  txBusy: boolean;
  txNotice: TxNotice | null;
  /** A multi-statement run stopped at `failed`; the rest can be skipped over. */
  pending: { statements: RunStatement[]; failed: number; place: Place | null } | null;
  running: boolean;
  /** Stop was pressed during the current run. */
  cancelling: boolean;
  /** Fetching more rows; `"all"`: until the end (全部加载), stoppable. */
  loadingMore: boolean | "all";
  /** Results of the last run: one per statement and result set. */
  results: QueryResult[];
  /** Index into `results` shown below the editor; `results.length` = the error. */
  activeResult: number;
  /** Summary of the last run, for the status bar. */
  lastRun: { statements: number; elapsedMs: number } | null;
  /** Execution plans taken in the tab (`null` until the first). */
  explain: ExplainState | null;
  /** The plan is shown below the editor instead of the results. */
  showPlan: boolean;
  /** Editing of each result (same index as `results`; `null` = not editable / not analysed). */
  resultEdits: (ResultEdit | null)[];
  /** 钉住的结果: read-only snapshots kept across runs, listed before the run's results. */
  pinned?: PinnedResult[];
  /** The pinned result shown instead of `activeResult` (a run shows its own again). */
  pinnedActive?: string | null;
  /** Table / chart view of each result: `r<index>`, `p:<pin id>`. */
  charts?: Record<string, StoredChart>;
  saving: boolean;
  /** Opened to chart all rows of a table: 全部加载 once the first rows are in. */
  autoLoadAll?: boolean;
  saveError: ResultSaveError | null;
  /** The last save of result edits, for the status bar. */
  saved: {
    statements: number;
    committed: boolean;
    elapsedMs: number;
    at: number;
    partial: boolean;
    /** The transaction holding the save was rolled back: the grid shows values that are gone. */
    rolledBack?: boolean;
  } | null;
}

export interface TableTab extends TabBase {
  kind: "table";
  table: TableRef;
  sort: SortSpec | null;
  /** WHERE condition of the page ("" = all rows). */
  filter: string;
  page: number;
  pageSize: number;
  loading: boolean;
  result: QueryResult | null;
  totalRows: number | null;
  /** Columns, row key and why the table is read-only; `null` until loaded. */
  meta: TableMeta | null;
  metaError: DbError | null;
  /** Table / chart view of the page (`t`). */
  charts?: Record<string, StoredChart>;
  /** Like query tabs: manual = saving leaves the transaction open until 提交 / 回滚. */
  commitMode: CommitMode;
  tx: TxInfo | null;
  txBusy: boolean;
  txNotice: TxNotice | null;
  /** Changes made in the grid and not saved yet; kept across pages. */
  edits: Edits;
  undo: Edits[];
  redo: Edits[];
  saving: boolean;
  /** The last save (or COMMIT / ROLLBACK) failed; `ref` is the change it failed at. */
  saveError: (DbError & { ref: ChangeRef | null; row?: string | null; inTx: boolean }) | null;
  /** The last save, for the status bar. */
  saved: { statements: number; committed: boolean; elapsedMs: number; at: number } | null;
  /** Showing the table's 说明 page instead of the rows (1.8.0). */
  notesView?: boolean;
}

/** Tabs with a commit mode and a transaction of their own. */
export type TxTab = QueryTab | TableTab;

export function hasTx(t: Tab | undefined): t is TxTab {
  return t?.kind === "query" || t?.kind === "table";
}

/** Table designer: the structure itself lives in the design store, keyed by tab id. */
export interface DesignTab extends TabBase {
  kind: "design";
  /** Database / schema; `name` is the table's name when opened ("" for a new table). */
  table: TableRef;
  isNew: boolean;
  /** Unsaved structure changes, kept here by the design store so the tab bar follows them. */
  unsaved: number;
}

/** Tabs whose unsaved work the user is asked about before closing / quitting. */
export type EditingTab = TableTab | DesignTab | QueryTab | CollectionTab | MongoTab;

/** MongoDB shell-style query editor. */
export interface MongoTab extends TabBase {
  kind: "mongo";
  database: string | null;
  text: string;
  running: boolean;
  cancelling: boolean;
  /** `"all"`: 全部加载 for a chart, stoppable. */
  loadingMore: boolean | "all";
  /** One per statement run. */
  results: { statement: string; result: DocResult }[];
  activeResult: number;
  lastRun: { statements: number; elapsedMs: number } | null;
  view: "table" | "json";
  /** Table / chart view of each result: `r<index>`. */
  charts?: Record<string, StoredChart>;
  /** Run from a collection page's chart: load every document once the first are in. */
  autoLoadAll?: boolean;
  explain: ExplainState | null;
  showPlan: boolean;
  /** Pending document edits in the results (kept by `stores/docEdits.ts`). */
  unsaved: number;
}

/** MongoDB collection browser. Documents live in the view. */
export interface CollectionTab extends TabBase {
  kind: "collection";
  database: string;
  collection: string;
  /** Views (and time series buckets) cannot be edited here. */
  readOnly: boolean;
  busy: boolean;
  status: TabStatus | null;
  /** Pending document edits (kept by `stores/docEdits.ts`). */
  unsaved: number;
  /** Table / chart view of the page: `t`. */
  charts?: Record<string, StoredChart>;
  /** 1.17.0: a filter to show (在库里查找's result); `openFilterSeq` changes each time it is set,
   *  also to the same text. Memory only, like the filter typed on the page. */
  openFilter?: string;
  openFilterSeq?: number;
}

export interface RedisKeyTab extends TabBase {
  kind: "redisKey";
  db: number;
  key: KvBytes;
  /** 1.17.0: brought back without its key (names aren't kept). It never opens the key view: there
   *  is no key to read. However it is selected it shows what it was and a button to its
   *  database's key list (`showsDormant`, RestoredTab.tsx). */
  keyNotKept?: boolean;
  /** A value typed in the view and not saved yet. */
  draft?: boolean;
  busy: boolean;
  status: TabStatus | null;
}

export interface RedisConsoleTab extends TabBase {
  kind: "redisConsole";
  db: number;
  /** Where the replies still shown came from. */
  shown?: Place[];
  busy: boolean;
  status: TabStatus | null;
}

/**
 * ER diagram of a database / PostgreSQL schema, or of the tables around `focus`. The model,
 * layout and selection live in the diagram's own store (loaded with the diagram).
 */
export interface ErTab extends TabBase {
  kind: "er";
  database: string;
  /** PostgreSQL schema; `null` = the whole database (MySQL, SQLite: always `null`). */
  schema: string | null;
  /** Centre table (`schema.name` / `name`, as in the diagram); `null` = every table. */
  focus: string | null;
  busy: boolean;
  status: TabStatus | null;
}

/** Structure comparison (one tab; its state lives in the view). */
export interface SchemaDiffTab extends TabBase {
  kind: "schemaDiff";
  /** Source offered by the sidebar or the menu; `presetNonce` changes when a new one comes. */
  preset: DiffSide | null;
  presetNonce: number;
  /** Chosen from the sidebar's 与…对比结构: wins over what was remembered. */
  presetForced: boolean;
  /** Target offered with the source (the snapshot list's 对比 / 恢复). */
  presetTarget?: DiffSide | null;
  /** Compare right away (the snapshot list). */
  presetRun?: boolean;
  busy: boolean;
  status: TabStatus | null;
}

/** The saved structure snapshots (one tab). */
export interface SnapshotsTab extends TabBase {
  kind: "snapshots";
  busy: boolean;
  status: TabStatus | null;
}

/** 定时任务 (one tab). `focus`: the task to select (bumping `focusNonce` re-selects it). */
/** Agent 活动 (one tab): what AI agents called, with filters. */
export interface AgentActivityTab extends TabBase {
  kind: "agentActivity";
  busy: boolean;
  status: TabStatus | null;
}

export interface SchedulesTab extends TabBase {
  kind: "schedules";
  busy: boolean;
  status: TabStatus | null;
  focus: string | null;
  focusNonce: number;
}

/** What the data comparison tab starts with (sidebar, menu, 接着对比数据). */
export interface DataDiffPreset {
  source: DiffSide | null;
  target?: DiffSide | null;
  /** Only these tables checked (the sidebar's table menu). */
  tables?: string[] | null;
}

/** Data comparison (one tab; its state lives in the view). */
export interface DataDiffTab extends TabBase {
  kind: "dataDiff";
  preset: DataDiffPreset | null;
  presetNonce: number;
  /** Chosen explicitly: wins over what was remembered. */
  presetForced: boolean;
  busy: boolean;
  status: TabStatus | null;
}

/** Server status of a connection (one per connection; its connection and data live in the view). */
export interface StatusTab extends TabBase {
  kind: "status";
  busy: boolean;
  status: TabStatus | null;
}

/** Users and privileges of a connection (one per connection; data and pending edits live in the view). */
export interface UsersTab extends TabBase {
  kind: "users";
  busy: boolean;
  status: TabStatus | null;
  /** Pending (not yet run) changes. */
  unsaved: number;
}

/** 备份和恢复 of a connection (1.12.0; one per connection; data lives in the view). */
export interface BackupTab extends TabBase {
  kind: "backup";
  /** Show only backups with this table (opened from a table's menu). `database`: MySQL and
   *  PostgreSQL (1.17.0), so a same-named table of another database isn't listed. */
  table: { database?: string | null; schema: string | null; name: string } | null;
  /** Backup and table to pre-select ("Restore from snapshot"); `focusNonce` changes each time. */
  focus: { entryId: string | null; table: string | null } | null;
  focusNonce: number;
  busy: boolean;
  status: TabStatus | null;
}

/** 数据库体检 of a connection (1.13.0; one per connection; results live in the view). */
export interface HealthTab extends TabBase {
  kind: "health";
  busy: boolean;
  status: TabStatus | null;
}

/** 问答 of a connection (1.14.0; one per connection; the questions live in the view). */
export interface QaTab extends TabBase {
  kind: "qa";
  /** Database to start in (null: the connection's default). */
  database: string | null;
  /** A question to put in the box; `prefillNonce` changes each time. */
  prefill: string | null;
  prefillNonce: number;
  busy: boolean;
  status: TabStatus | null;
}

/** 库的说明 of one database (one per connection and database; data lives in the view). */
export interface NotesTab extends TabBase {
  kind: "notes";
  database: string;
  /** Section to show first; `focusNonce` changes when asked again. */
  focus: "overview" | "proposals" | "glossary" | null;
  focusNonce: number;
  /** Table / collection / key pattern whose notes to open. */
  focusTable?: { schema: string | null; name: string; kind: "table" | "collection" | "keyPattern" } | null;
  busy: boolean;
  status: TabStatus | null;
}

export type Tab =
  | QueryTab
  | TableTab
  | DesignTab
  | MongoTab
  | CollectionTab
  | RedisKeyTab
  | RedisConsoleTab
  | ErTab
  | SchemaDiffTab
  | DataDiffTab
  | SnapshotsTab
  | SchedulesTab
  | AgentActivityTab
  | StatusTab
  | UsersTab
  | NotesTab
  | BackupTab
  | HealthTab
  | QaTab;

/** A statement is running or data is loading in the tab. */
export function tabBusy(t: Tab): boolean {
  switch (t.kind) {
    case "query":
      return t.running || t.saving;
    case "mongo":
      return t.running;
    case "table":
      return t.loading || t.saving;
    case "design":
      return designHooks.busy(t.id);
    default:
      return t.busy;
  }
}

/** A statement, a save or a COMMIT / ROLLBACK is in progress in the tab. */
function txTabBusy(t: TxTab): boolean {
  return t.txBusy || (t.kind === "query" ? t.running || t.saving : t.loading || t.saving);
}

/** Database shown for the tab (status bar, tab tooltip). */
export function tabDatabase(t: Tab): string | null {
  switch (t.kind) {
    case "query":
    case "mongo":
      return t.database;
    case "table":
    case "design":
      return t.table.database;
    case "collection":
    case "er":
    case "notes":
      return t.database;
    case "schemaDiff":
    case "dataDiff":
    case "snapshots":
    case "schedules":
    case "agentActivity":
    case "status":
    case "users":
    case "backup":
    case "health":
    case "qa":
      return null;
    case "redisKey":
    case "redisConsole":
      return dbName(t.db);
  }
}

export const PAGE_SIZES = [100, 500, 1000, 5000];

/** The tab has a transaction open on the server (or one that failed and needs ROLLBACK). */
export function txOpen(t: Tab | undefined): t is TxTab {
  return hasTx(t) && !!t.tx && t.tx.status !== "idle";
}

/** Unsaved grid changes in a table tab, structure changes in a designer. */
export function unsavedCount(t: Tab | undefined): number {
  if (t?.kind === "design" || t?.kind === "collection" || t?.kind === "mongo" || t?.kind === "users") return t.unsaved;
  if (t?.kind === "query") return t.resultEdits.reduce((n, r) => n + (r ? editsCount(r.edits) : 0), 0);
  return t?.kind === "table" ? editCount(t.edits) : 0;
}

/** The query tab has pending result edits. */
export function queryHasEdits(t: QueryTab): boolean {
  return t.resultEdits.some((r) => !!r && anyEdits(r.edits));
}

/**
 * What the tabs store needs from the designer (set by `stores/design.ts`, which imports
 * this module): whether a designer is busy, saving and discarding.
 */
export const designHooks = {
  busy: (_id: string): boolean => false,
  save: async (_id: string): Promise<boolean> => true,
  discard: (_id: string): void => {},
  close: (_id: string): void => {},
  /** Reads the table again without asking; a table still being made keeps its draft. */
  readAgain: async (_id: string): Promise<void> => {},
};

/**
 * Pending MongoDB document edits (set by `stores/docEdits.ts` when the editing grid first
 * loads; until then there are none). By tab: collection tabs and the results of query tabs.
 */
export const docEditHooks = {
  save: async (_id: string): Promise<boolean> => true,
  preview: async (_id: string): Promise<void> => {},
  discard: (_id: string): void => {},
  undo: (_id: string): void => {},
  redo: (_id: string): void => {},
  close: (_id: string): void => {},
};

const docTab = (t: Tab | undefined): t is CollectionTab | MongoTab => t?.kind === "collection" || t?.kind === "mongo";

/** Set by the ER diagram store when it loads: forgets a closed diagram. */
export const erHooks = {
  close: (_id: string): void => {},
};

/** Set by the status view: closes the page's own connection. */
export const statusHooks = {
  close: (_id: string): void => {},
};

/** Set by the users view: closes the page's own connection. */
export const usersHooks = {
  close: (_id: string): void => {},
};

/** Closing a users page with pending changes: they are not run. */
function confirmDiscardUsers(t: UsersTab): Promise<boolean> {
  return confirmAction({
    title: tr("tabs.discardChangesHaventRun"),
    message: tr("tabs.hasChangesHaventRunClosing", { title: t.title, unsaved: t.unsaved }),
    confirmLabel: tr("tabs.discardClose"),
    tone: "danger",
  });
}

/** Commit mode of new query tabs on a connection: its setting, else manual on production. */
export function defaultCommitMode(cfg: { environment?: string; manualCommit?: boolean | null } | undefined): CommitMode {
  return (cfg?.manualCommit ?? cfg?.environment === "prod") ? "manual" : "auto";
}

/** Where the connection leads now (`undefined`: gone, or not listed yet). */
export const placeNow = (connId: string): Place | undefined => useConnections.getState().places[connId];

/** The tab names its database itself, so the connection's default one doesn't matter to it. */
function ownDatabase(t: Tab): boolean {
  return (t.kind !== "query" && t.kind !== "mongo") || t.database !== null;
}

/** Tabs showing something read from the database, which can be changed from there. */
function showsContent(t: Tab): boolean {
  return t.kind === "table" || t.kind === "design" || t.kind === "collection" || t.kind === "redisKey" || t.kind === "er";
}

/** The place the tab's writes name. */
export const tabSeen = (t: Tab): Seen => seenOf(t.from, ownDatabase(t));

/** What the tab shows was read elsewhere than where its connection leads now. */
export function tabMoved(t: Tab, now: Place | undefined = placeNow(t.connId)): boolean {
  return showsContent(t) && movedFrom(t.from, now, true);
}

/** A result of an editor tab was read elsewhere: to look at and copy only. */
export function resultMoved(t: QueryTab | MongoTab, place: Place | undefined, now: Place | undefined = placeNow(t.connId)): boolean {
  return movedFrom(place, now, ownDatabase(t));
}

/** What the tab shows is of another place: nothing is read or changed from it until 刷新 (says so). */
export function stuck(id: string): boolean {
  const tab = useTabs.getState().tabs.find((t) => t.id === id);
  if (!tab || !tabMoved(tab)) return false;
  useUi.getState().showHint(tr("tabs.refreshFirst"));
  return true;
}

/** A table tab whose changes are being saved: its rows aren't read meanwhile. */
function savingTable(id: string): boolean {
  const tab = useTabs.getState().tabs.find((t) => t.id === id);
  return tab?.kind === "table" && tab.saving;
}

/** A table tab, or a query tab's results, being saved. */
function beingSaved(id: string): boolean {
  const tab = useTabs.getState().tabs.find((t) => t.id === id);
  return (tab?.kind === "table" || tab?.kind === "query") && tab.saving;
}

/** Resolves once the tab isn't saving (at once when it isn't, or is gone). */
export function notSaving(id: string): Promise<void> {
  if (!beingSaved(id)) return Promise.resolve();
  return new Promise((resolve) => {
    const stop = useTabs.subscribe(() => {
      if (beingSaved(id)) return;
      stop();
      resolve();
    });
  });
}

/** Why the tab's buttons that change something are off now; null: they work. */
export const blockedWhy = (t: Tab, now: Place | undefined): string | null => (tabMoved(t, now) ? tr("tabs.refreshFirst") : null);

/** Why the tab can't be changed now, for the grids' own "read-only" line; null: it can. */
export function movedWhy(from: Place | null | undefined, connId: string): string {
  const now = placeNow(connId);
  return tr("tabs.contentFromElsewhere", { from: from?.label || tr("tabs.elsewhere"), to: now?.label ?? "" });
}

/**
 * Runs a statement the user typed in a tab. Where the connection leads elsewhere than what the
 * tab was used for, the backend runs nothing, whatever the statement is: it answers PLACE_ASK,
 * and the user is asked once (`texts`: all that this run is about to execute). From then on the
 * tab is used for the new place.
 * `prod`: whether the statement was already confirmed as one for production; when the connection
 * became production since, `confirmProd` asks that too (one question doesn't stand for the other).
 * `run`: where the run's earlier statements were executed.
 */
export async function runTyped<T>(
  id: string,
  texts: string | string[],
  o: { prod: boolean; confirmProd: () => Promise<boolean>; run?: Place | null },
  send: (from: Seen, run: Seen | null) => Promise<T>,
): Promise<T> {
  let prod = o.prod;
  const all = [texts].flat();
  const find = () => useTabs.getState().tabs.find((t) => t.id === id);
  for (;;) {
    const tab = find();
    if (!tab) throw { kind: "internal", message: tr("tabs.tabWasClosed") } satisfies DbError;
    try {
      return await send(tabSeen(tab), o.run ? seenOf(o.run, ownDatabase(tab)) : null);
    } catch (e) {
      const err = toDbError(e);
      const to = err.code === "PLACE_ASK" ? (err.data?.to as Place | undefined) : undefined;
      if (!to) throw err;
      // Its settings as they are now: the production mark may have come with the change.
      await useConnections.getState().reloadConfigs().catch(() => {});
      const nowProd = useConnections.getState().getConfig(tab.connId)?.environment === "prod";
      const where = placeLabel(to, tab.from, ownDatabase(tab));
      const { detail, more } = shownStatements(all);
      const message = tab.from?.label
        ? tr("tabs.runsElsewhere", { n: all.length, to: where, from: placeLabel(tab.from, to, ownDatabase(tab)) })
        : tr("tabs.runsElsewhereUnknown", { n: all.length, to: where });
      const yes =
        (await confirmAction({
          title: tr("tabs.runsElsewhereTitle"),
          message: more ? `${message}\n${more}` : message,
          detail,
          confirmLabel: tr("common.run"),
          tone: nowProd ? "prod" : "danger",
          focusCancel: true,
        })) &&
        (prod || !nowProd || (await o.confirmProd()));
      if (!yes) throw { kind: "query", code: "BACKUP_NOT_RUN", message: tr("tabs.notRunElsewhere") } satisfies DbError;
      prod = prod || nowProd;
      useTabs.getState().patchTab(id, { from: to });
    }
  }
}

/** Most of what a question shows of the statements. */
const SHOWN = 20_000;

/** The statements of a run as a question shows them: all of them, or the first characters and a
 *  line saying how many more there are. */
export function shownStatements(all: string[]): { detail: string; more: string } {
  const out: string[] = [];
  let left = SHOWN;
  for (const [i, text] of all.entries()) {
    if (text.length > left) {
      if (left > 0) out.push(`${text.slice(0, left)}…`);
      const hidden = all.length - i - (left > 0 ? 1 : 0);
      return { detail: out.join("\n\n"), more: hidden > 0 ? tr("tabs.statementsCut", { chars: formatCount(SHOWN), n: hidden }) : tr("tabs.statementCut", { chars: formatCount(SHOWN) }) };
    }
    out.push(text);
    left -= text.length;
  }
  return { detail: out.join("\n\n"), more: "" };
}

/** A run of several statements stopped half-way because the connection was changed: which ran. */
export function runStopped(err: DbError, ran: number, total: number, at: Place | null): DbError {
  const to = (err.data?.to as Place | undefined) ?? null;
  if (err.code !== "CONNECTION_CHANGED" || !at || ran === 0) return err;
  return {
    ...err,
    message: tr("tabs.runStoppedElsewhere", { ran, left: total - ran, from: at.label, to: to ? placeLabel(to, at, false) : "" }),
  };
}

interface TabsState {
  tabs: Tab[];
  activeId: string | null;
  setActive: (id: string) => void;
  /** 1.17.0: puts back the tabs of the last run, dormant; how many had no connection any more. */
  restoreTabs: (saved: SavedTab[], active: number | null, crashed: boolean) => { missing: number };
  /** Opens a dormant tab: what clicking it does, and opening the same thing again (sidebar,
   *  ⌘K, 在库里查找). Not a Redis key tab without its key name (`showsDormant`). */
  wakeTab: (id: string) => void;
  dismissRestored: (id: string) => void;
  /** `from`: where the text comes from when it isn't typed here (a plan, a comparison): the
   *  first run is asked about when the connection leads elsewhere now. */
  newQuery: (opts?: { connId?: string; database?: string | null; sql?: string; from?: Place | null }) => string | null;
  /** `filter`: a WHERE condition to open with (跳到关联行); an open tab switches to it. */
  openTable: (connId: string, table: TableRef, opts?: { filter?: string; view?: "data" | "notes"; from?: Place | null }) => void;
  /** Rows or the 说明 page of a table tab. */
  setTableNotesView: (id: string, on: boolean) => void;
  /** Designer of `table`; `isNew`: a table to create in `table`'s database / schema. */
  openDesign: (connId: string, table: TableRef, isNew?: boolean, from?: Place | null) => void;
  /**
   * ER diagram of `database` (PostgreSQL: `schema`, or the whole database when `null`);
   * with `focus`, of that table and the tables around it. Reuses an open one.
   */
  openEr: (connId: string, database: string, schema: string | null, focus?: TableRef | null) => void;
  /** The structure comparison tab; `source` pre-selects the source (`force`: over the remembered pair). */
  openSchemaDiff: (source: DiffSide | null, force: boolean, target?: DiffSide | null, run?: boolean) => void;
  /** The structure snapshot list (one tab). */
  openSnapshots: () => void;
  /** The scheduled tasks panel (one tab); `taskId` selects that task. */
  openSchedules: (taskId?: string | null) => void;
  /** The AI agent activity log (one tab). */
  openAgentActivity: () => void;
  /** 库的说明 of a database (`focus`: the section to show). */
  openNotes: (connId: string, database: string, focus?: NotesTab["focus"], table?: NotesTab["focusTable"]) => void;
  /** The data comparison tab; `preset` pre-selects sides / tables (`force`: over the remembered pair). */
  openDataDiff: (preset: DataDiffPreset | null, force: boolean) => void;
  /** The server status page of a connection (reuses an open one). */
  openStatus: (connId: string) => void;
  /** 用户和权限 of a connection (reuses an open one; not SQLite). */
  openUsers: (connId: string) => void;
  /** 备份和恢复 of a connection; `table`: only its backups; `focus`: what to pre-select. */
  openBackup: (connId: string, table?: BackupTab["table"], focus?: BackupTab["focus"]) => void;
  /** 数据库体检 of a connection (reuses an open one). */
  openHealth: (connId: string) => void;
  /** 问答 of a connection (1.14.0), optionally in a database and with a question in the box. */
  openQa: (connId: string, opts?: { database?: string | null; question?: string }) => void;
  /** Runs `fn` with the tab's session (opened on first use, reopened once if it was dropped). */
  inSession: <T>(id: string, fn: (sid: string) => Promise<T>, opts?: { retryRead?: boolean }) => Promise<T>;
  /** `false` when the user kept the tab (open transaction, 取消). */
  closeTab: (id: string, opts?: { force?: boolean }) => Promise<boolean>;
  closeTabsOf: (connId: string, opts?: { force?: boolean }) => Promise<boolean>;
  updateSql: (id: string, sql: string) => void;
  /** The same for a MongoDB query's text and the Redis console's line (kept by its view). */
  updateText: (id: string, text: string) => void;
  setDatabase: (id: string, database: string) => Promise<void>;
  /** Runs statements one after another; stops at the first error. */
  run: (id: string, statements: RunStatement[], opts?: { append?: boolean }) => Promise<void>;
  /** After a stopped multi-statement run: skip the failed statement and run the rest. */
  skipAndContinue: (id: string) => Promise<void>;
  /** COMMIT (`commit`) or ROLLBACK. Resolves `true` when the transaction is over. */
  endTx: (id: string, commit: boolean) => Promise<boolean>;
  setCommitMode: (id: string, mode: CommitMode) => Promise<void>;
  dismissTxNotice: (id: string) => void;
  /**
   * Before `action` (closing tabs, disconnecting, quitting): asks to commit or roll back the
   * open transactions of the tabs matching `filter`, and does it. `false` = the user cancelled
   * or a COMMIT failed.
   */
  resolveOpenTx: (filter: (t: TxTab) => boolean, action: string) => Promise<boolean>;
  /**
   * Before `action`: asks to save or discard the unsaved grid changes of the table tabs
   * matching `filter`, and does it. `false` = cancelled or a save failed.
   */
  resolveUnsaved: (filter: (t: EditingTab) => boolean, action: string) => Promise<boolean>;
  /** Re-reads the transaction state of every query and table tab from the backend. */
  refreshTx: () => Promise<void>;
  /** SSH tunnel dropped: connections through it are gone, and so are their transactions. */
  onTunnel: (e: TunnelEvent) => void;
  cancel: (id: string) => Promise<void>;
  setActiveResult: (id: string, index: number) => void;
  /** Keeps result `index` of a query tab across runs; `false` (and why) when it cannot. */
  pinResult: (id: string, index: number) => string | null;
  unpinResult: (id: string, pinId: string) => void;
  showPinned: (id: string, pinId: string) => void;
  /** The next 1000 rows of the last result; `all`: every row left, 50 000 per request. */
  loadMore: (id: string, all?: boolean) => Promise<void>;
  /** Stops 全部加载 after the request in flight. */
  stopLoadAll: (id: string) => void;
  /** Nothing while the table tab is being saved (see `reloadAfterChange` for a reload that waits). */
  loadPage: (id: string, changes?: Partial<Pick<TableTab, "page" | "pageSize" | "sort" | "filter">>) => Promise<void>;

  // Table editing.
  /** Sort or filter change and 刷新: unsaved changes are saved or discarded first. */
  setSort: (id: string, sort: SortSpec | null) => Promise<void>;
  setFilter: (id: string, filter: string) => Promise<void>;
  refreshTable: (id: string) => Promise<void>;
  /** A table tab's rows after something else changed the table (an import, test data): once a
   *  save in progress is over, the page is read again (only the page while changes are unsaved,
   *  no "save first?" question), otherwise as 刷新. */
  reloadAfterChange: (id: string) => Promise<void>;
  /** 刷新 after the connection was changed to lead elsewhere: the tab reads from there. Unsaved
   *  changes were made to what was there before: they are lost, after asking. */
  readFromNow: (id: string) => Promise<void>;
  /** Applies a change to the pending edits (undoable). */
  editTable: (id: string, fn: (e: Edits) => Edits) => void;
  /** Query tabs: applies a change to the pending edits of result `index` (undoable). */
  editResult: (id: string, index: number, fn: (e: Edits[]) => Edits[]) => void;
  undoEdit: (id: string) => void;
  redoEdit: (id: string) => void;
  /** 放弃全部改动 (⌘Z brings them back). */
  discardEdits: (id: string) => void;
  /** Runs the pending changes in one transaction. `true` = saved (or nothing to save). */
  saveEdits: (id: string) => Promise<boolean>;
  /** Shows the statements a save would run. */
  previewEdits: (id: string) => Promise<void>;
  dismissSaveError: (id: string) => void;

  /** Runs `fn` with the tab's backend session (opened on first use, reopened if dropped). */
  session: <T>(id: string, fn: (sid: string) => Promise<T>, opts?: { retryRead?: boolean }) => Promise<T>;
  /**
   * Like `session`, but while the tab's transaction is open only its own session is used (a
   * dropped one is reported as the transaction lost). Errors update the tab's transaction state.
   */
  txSession: <T>(id: string, fn: (sid: string) => Promise<T>) => Promise<T>;
  /** After a language switch: titles the app made itself follow the new language. */
  retitleTabs: () => void;
  /** Patch for the view-owned tabs (busy flag, status line, title…). */
  patchTab: (
    id: string,
    p:
      | Partial<CollectionTab>
      | Partial<RedisKeyTab>
      | Partial<RedisConsoleTab>
      | Partial<MongoTab>
      | Partial<DesignTab>
      | Partial<QueryTab>
      | Partial<ErTab>
      | Partial<SchemaDiffTab>
      | Partial<DataDiffTab>
      | Partial<SnapshotsTab>
      | Partial<SchedulesTab>
      | Partial<AgentActivityTab>
      | Partial<StatusTab>
      | Partial<UsersTab>
      | Partial<BackupTab>
      | Partial<HealthTab>,
  ) => void;
  /**
   * After the table's structure changed: data tabs of it read their columns again (asking
   * first when they have unsaved edits); `renamedTo`: they follow the new name.
   */
  tableChanged: (connId: string, table: TableRef, renamedTo?: string | null) => Promise<void>;
  /** `filter`: shown with that filter (an open tab switches to it). */
  openCollection: (connId: string, database: string, collection: string, readOnly?: boolean, filter?: string) => void;
  openRedisKey: (connId: string, db: number, key: KvBytes) => void;
  openRedisConsole: (connId: string, db: number) => string;
  runMongo: (id: string, statements: { text: string; from: number }[]) => Promise<void>;
  /** The next batch of documents (`max`, default 1000); `"all"` marks it as part of 全部加载. */
  loadMoreMongo: (id: string, max?: number) => Promise<void>;
}

let queryCounter = 0;
let consoleCounter = 0;

/** 全部加载: rows per request, and where it stops (the rows live in the web view's memory). */
const LOAD_ALL_BATCH = 50_000;
export const LOAD_ALL_LIMIT = 1_000_000;
/** Tabs whose 全部加载 was stopped. */
/** `title` plus what re-translates it after a language switch. */
function i18nTitle<K extends Key>(key: K, ...args: Args<K, string | number>): { title: string; titleKey: TitleKey } {
  return { title: tr(key, ...args), titleKey: { key, params: args[0] as TitleKey["params"] } };
}

/** The title of a tab made with `i18nTitle`, in the current language. */
function retitled(t: TitleKey): string {
  return (tr as (key: Key, params?: TitleKey["params"]) => string)(t.key, t.params);
}

const stopLoading = new Set<string>();

export const useTabs = create<TabsState>((set, get) => {
  const find = (id: string) => get().tabs.find((t) => t.id === id);
  const patch = (id: string, p: Partial<Tab>) =>
    set((s) => ({
      tabs: s.tabs.map((t) => (t.id === id ? ({ ...t, ...("title" in p && !("titleKey" in p) ? { titleKey: undefined } : null), ...p } as Tab) : t)),
    }));

  /** Adds a tab and shows it. `from`: where what it opens from was read; the place now otherwise. */
  function add(tab: Tab, from?: Place | null) {
    const t = { ...tab, from: from !== undefined ? from : (placeNow(tab.connId) ?? null) };
    set((s) => ({ tabs: [...s.tabs, t], activeId: t.id }));
  }

  async function ensureSession(id: string): Promise<string> {
    const tab = find(id);
    if (!tab) throw { kind: "internal", message: tr("tabs.tabWasClosed") } satisfies DbError;
    if (tab.sessionId) return tab.sessionId;
    const conns = useConnections.getState();
    if (!(await conns.connect(tab.connId))) {
      throw (
        useConnections.getState().status[tab.connId]?.error ??
        ({ kind: "connection", message: tr("tabs.notConnected") } satisfies DbError)
      );
    }
    // Only SQL sessions are bound to a database; MongoDB and Redis name it per request.
    const database =
      tab.kind === "query" ? tab.database : tab.kind === "table" || tab.kind === "design" ? tab.table.database : null;
    // Pages, sorting and saving never mix two places: the session is only opened where what the
    // tab shows was read. An editor's statements may run anywhere; they are checked one by one.
    const sid = await api.openSession(tab.connId, database, tab.kind === "table", showsContent(tab) ? tabSeen(tab) : null);
    if (!find(id)) {
      void api.closeSession(sid);
      throw { kind: "internal", message: tr("tabs.tabWasClosed") } satisfies DbError;
    }
    patch(id, { sessionId: sid });
    return sid;
  }

  /**
   * Runs `fn` with the tab's session; reopens it once if the backend dropped it. With
   * `retryRead`, a connection error on a session that was already open (server restarted,
   * idle timeout) also retries once on a fresh session — only for reads that are safe to
   * repeat, never for user statements.
   */
  async function withSession<T>(
    id: string,
    fn: (sid: string) => Promise<T>,
    { retryRead = false }: { retryRead?: boolean } = {},
  ): Promise<T> {
    const reused = !!find(id)?.sessionId;
    const sid = await ensureSession(id);
    try {
      return await fn(sid);
    } catch (e) {
      const err = toDbError(e);
      if (isSessionGone(err) || (retryRead && reused && err.kind === "connection")) {
        patch(id, { sessionId: null });
        return fn(await ensureSession(id));
      }
      throw e;
    }
  }

  /**
   * Runs a user statement in the tab's session. While a transaction is open the session is
   * never silently replaced: the transaction lives in that connection.
   */
  async function executeIn(id: string, sql: string, from: Seen, run: Seen | null, bind?: BoundStatement): Promise<ExecuteOutcome> {
    try {
      return await executeRaw(id, sql, from, run, bind);
    } finally {
      notifyHistory();
    }
  }

  async function executeRaw(id: string, sql: string, from: Seen, run: Seen | null, bind?: BoundStatement): Promise<ExecuteOutcome> {
    const tab = find(id) as QueryTab;
    const opts = {
      run,
      manualCommit: tab.commitMode === "manual",
      database: tab.database,
      ...(bind ? { params: bind.params, source: sql } : {}),
    };
    if (bind) sql = bind.sql;
    if (txOpen(tab) && tab.sessionId) {
      try {
        return await api.execute(tab.sessionId, sql, from, opts);
      } catch (e) {
        const err = toDbError(e);
        if (isSessionGone(err)) throw lostError(tab);
        throw err;
      }
    }
    return withSession(id, (sid) => api.execute(sid, sql, from, opts));
  }

  function lostError(tab: TxTab): DbError {
    return {
      kind: "connection",
      message: tr("tabs.connectionWasLostUncommittedTransact"),
      data: { tx: { ...(tab.tx ?? { statements: 0, startedAt: null }), status: "idle", lost: true } },
    };
  }

  /** The tab's transaction is gone with its connection. */
  function markLost(id: string) {
    const tab = find(id);
    if (!hasTx(tab)) return;
    patch(id, {
      sessionId: null,
      tx: null,
      ...(tab.kind === "query" ? { pending: null } : {}),
      txNotice: { kind: "lost", statements: tab.tx?.statements ?? 0, at: Date.now() },
    });
  }

  /**
   * Applies the transaction state an error carries. Returns `true` when the transaction (and
   * the session) is gone.
   */
  function noteTxError(id: string, err: DbError): boolean {
    const tab = find(id);
    if (!hasTx(tab)) return false;
    const tx = errorTx(err);
    if (tx?.lost || (isSessionGone(err) && txOpen(tab))) {
      markLost(id);
      return true;
    }
    if (isSessionGone(err)) {
      patch(id, { sessionId: null, tx: null });
      return false;
    }
    if (tx) patch(id, { tx });
    // The backend closes a session whose connection broke.
    if (err.kind === "connection" && tx) patch(id, { sessionId: null, tx: null });
    return false;
  }

  /**
   * A read in a table tab. While its transaction is open the session is kept (reads must see
   * the uncommitted changes); otherwise a dropped connection is reopened once.
   */
  async function tableRead<T>(id: string, fn: (sid: string) => Promise<T>): Promise<T> {
    const tab = find(id);
    if (txOpen(tab) && tab.sessionId) {
      try {
        return await fn(tab.sessionId);
      } catch (e) {
        const err = toDbError(e);
        if (isSessionGone(err) || errorTx(err)?.lost) {
          markLost(id);
          throw lostError(tab);
        }
        throw err;
      }
    }
    return withSession(id, fn, { retryRead: true });
  }

  /** Runs a save: in the open transaction's session, or a fresh one. */
  // ---- Query-result editing ---------------------------------------------------------------

  function setResultEdit(id: string, index: number, p: Partial<ResultEdit>) {
    const tab = find(id);
    if (tab?.kind !== "query") return;
    const cur = tab.resultEdits[index];
    if (!cur) return;
    const resultEdits = tab.resultEdits.slice();
    resultEdits[index] = { ...cur, ...p };
    patch(id, { resultEdits });
  }

  /**
   * Asks what of each new query result can be edited (on the metadata connection, so the
   * session is free). `kept`: edit states of results kept from before (skip and continue).
   */
  function analyzeResults(id: string, kept: (ResultEdit | null)[]) {
    const tab = find(id);
    if (tab?.kind !== "query") return;
    const kind = useConnections.getState().getConfig(tab.connId)?.kind;
    const sid = tab.sessionId;
    const editable = kind === "postgres" || kind === "mysql" || kind === "sqlite";
    const resultEdits = tab.results.map((r, i): ResultEdit | null => {
      if (i < kept.length) return kept[i];
      if (!editable || !sid || !r.isQuery || r.columns.length === 0) return null;
      return { info: null, infoError: null, edits: [], undo: [], redo: [] };
    });
    patch(id, { resultEdits });
    tab.results.forEach((r, i) => {
      if (i < kept.length || !resultEdits[i] || !sid) return;
      const columns = r.columns.map((c) => ({ name: c.name, origin: c.origin }));
      api.resultEditInfo(sid, r.sql ?? null, columns).then(
        (info) => {
          const cur = find(id);
          if (cur?.kind !== "query" || cur.results[i]?.columns !== r.columns) return;
          setResultEdit(id, i, { info, edits: noEdits(info.sources.length) });
        },
        (e) => {
          const cur = find(id);
          if (cur?.kind !== "query" || cur.results[i]?.columns !== r.columns) return;
          setResultEdit(id, i, { infoError: toDbError(e).message });
        },
      );
    });
  }

  /** The save of every result with pending edits: groups, and where each came from. */
  function resultSavePlan(tab: QueryTab) {
    const groups: SaveGroup[] = [];
    const from: { result: number; ref: GroupRef }[] = [];
    tab.resultEdits.forEach((re, i) => {
      const result = tab.results[i];
      if (!re?.info || !result || !anyEdits(re.edits)) return;
      const model = resultModel(re.info, result);
      const b = buildGroups(model, re.edits, result);
      groups.push(...b.groups);
      b.refs.forEach((ref) => from.push({ result: i, ref }));
    });
    return { groups, from };
  }

  async function resultPreview(id: string, groups: SaveGroup[]) {
    return withSession(id, (sid) => api.resultPreview(sid, groups));
  }

  /** What foreign keys take along with a save, for its preview (1.15.0). */
  async function savePlan(id: string, database: string | null, groups: SaveGroup[]) {
    const { planSave } = await import("@/lib/backup");
    return tableRead(id, (sid) => planSave(sid, database, groups)).catch(() => undefined);
  }

  async function resultSaveIn(id: string, from: Seen, groups: SaveGroup[], manual: boolean): Promise<GroupsOutcome> {
    const tab = find(id) as QueryTab;
    if (txOpen(tab) && tab.sessionId) {
      try {
        return await api.resultSave(tab.sessionId, from, groups, manual, tab.database);
      } catch (e) {
        const err = toDbError(e);
        if (isSessionGone(err)) throw lostError(tab);
        throw err;
      }
    }
    return withSession(id, (sid) => api.resultSave(sid, from, groups, manual, tab.database));
  }

  /** Saves the pending edits of all results of a query tab in one transaction. */
  async function saveResults(id: string): Promise<boolean> {
    const tab = find(id);
    if (tab?.kind !== "query") return false;
    if (!queryHasEdits(tab)) return true;
    if (tab.saving || tab.running || tab.txBusy || tab.loadingMore) return false;
    const plan = resultSavePlan(tab);
    const inTx = txOpen(tab);
    // Edited while the connection led there: kept to look at and copy, not saved anywhere else.
    const edited = tab.resultEdits.flatMap((re, i) => (re && anyEdits(re.edits) ? [tab.results[i]?.place ?? null] : []));
    const from = edited[0] ?? null;
    if (edited.some((p) => movedFrom(p, placeNow(tab.connId), ownDatabase(tab)) || (p?.key ?? "") !== (from?.key ?? ""))) {
      patch(id, { saveError: { kind: "config", message: tr("tabs.resultsFromElsewhere"), result: null, source: null, ref: null, inTx } });
      return false;
    }
    if (plan.groups.length === 0) {
      patch(id, {
        saveError: { kind: "config", message: tr("tabs.tableStructureTheseChangesHasnt"), result: null, source: null, ref: null, inTx },
      });
      return false;
    }
    const cfg = useConnections.getState().getConfig(tab.connId);
    const prod = cfg?.environment === "prod";
    const manual = tab.commitMode === "manual";
    let preview = prod;
    if (!preview) preview = await api.settingsGet().then((i) => i.settings.previewBeforeSave, () => false);
    if (preview) {
      let statements;
      let backup;
      try {
        statements = await resultPreview(id, plan.groups);
        backup = await savePlan(id, tab.database, plan.groups);
      } catch (e) {
        patch(id, { saveError: { ...toDbError(e), result: null, source: null, ref: null, inTx } });
        return false;
      }
      const ok = await showSqlPreview({
        statements,
        backup,
        table: plan.groups.map((g) => g.table),
        connName: cfg?.name ?? "",
        prod,
        confirm: manual ? tr("tabs.runNoCommit") : tr("tabs.save"),
        manual,
      });
      if (!ok) return false;
    }
    patch(id, { saving: true, saveError: null, saved: null, txNotice: null });
    let out: GroupsOutcome;
    try {
      out = await resultSaveIn(id, seenOf(from, ownDatabase(tab)), plan.groups, manual);
    } catch (e) {
      const err = toDbError(e);
      patch(id, { saving: false });
      notifyHistory();
      noteTxError(id, err);
      const data = (err.data ?? {}) as { group?: number; change?: number };
      const at = typeof data.group === "number" ? plan.from[data.group] : undefined;
      const ref = at && typeof data.change === "number" ? (at.ref.refs[data.change] ?? null) : null;
      const cur = find(id) as QueryTab | undefined;
      const edits = at ? cur?.resultEdits[at.result]?.edits[at.ref.source] : undefined;
      patch(id, {
        saveError: {
          ...err,
          result: at?.result ?? null,
          source: at?.ref.source ?? null,
          ref,
          row: ref && edits ? describeRow(edits, ref) : null,
          inTx,
        },
        ...(at ? { activeResult: at.result, showPlan: false } : {}),
      });
      return false;
    }
    notifyHistory();
    const cur = find(id);
    if (cur?.kind !== "query") return true;
    const results = cur.results.slice();
    const resultEdits = cur.resultEdits.slice();
    let partial = false;
    const done = new Set(plan.from.map((f) => f.result));
    for (const i of done) {
      const re = cur.resultEdits[i];
      const result = cur.results[i];
      if (!re?.info || !result) continue;
      const mine = plan.from.map((f, g) => ({ f, g })).filter(({ f }) => f.result === i);
      const applied = applySavedGroups(
        result,
        resultModel(re.info, result),
        mine.map(({ f }) => f.ref),
        { ...out, rows: mine.map(({ g }) => out.rows[g] ?? []) },
      );
      if (!applied.complete) partial = true;
      results[i] = applied.result;
      resultEdits[i] = { ...re, edits: noEdits(re.edits.length), undo: [], redo: [] };
    }
    // The save ran in the session: an unfinished result there is over.
    const last = results.length - 1;
    if (last >= 0 && results[last].hasMore) {
      results[last] = { ...results[last], hasMore: false, message: tr("tabs.savingEndedUnfinishedResultOnly", { rowsCount: results[last].rows.length }) };
    }
    patch(id, {
      saving: false,
      tx: out.tx,
      results,
      resultEdits,
      saved: { statements: out.statements, committed: out.committed, elapsedMs: out.elapsedMs, at: Date.now(), partial },
    });
    return true;
  }

  async function saveIn(id: string, changes: Change[], manual: boolean): Promise<SaveOutcome> {
    const tab = find(id) as TableTab;
    if (txOpen(tab) && tab.sessionId) {
      try {
        return await api.tableSave(tab.sessionId, tabSeen(tab), tab.table, changes, manual);
      } catch (e) {
        const err = toDbError(e);
        if (isSessionGone(err)) throw lostError(tab);
        throw err;
      }
    }
    return withSession(id, (sid) => api.tableSave(sid, tabSeen(tab), tab.table, changes, manual));
  }

  async function loadMeta(id: string) {
    const tab = find(id);
    if (tab?.kind !== "table") return;
    try {
      const meta = await tableRead(id, (sid) => api.tableMeta(sid, tab.table));
      patch(id, { meta, metaError: null });
    } catch (e) {
      // Still browsable, just not editable.
      patch(id, { meta: null, metaError: toDbError(e) });
    }
  }

  function countRows(id: string) {
    const tab = find(id);
    if (tab?.kind !== "table" || tabMoved(tab) || tab.saving) return;
    const filter = tab.filter || null;
    void tableRead(id, (sid) => api.countRows(sid, tab.table, filter))
      .then((n) => {
        const cur = find(id);
        if (cur?.kind === "table" && (cur.filter || null) === filter) patch(id, { totalRows: n });
        traceMark(`table: ${n} rows counted`);
      })
      .catch(() => patch(id, { totalRows: null }));
  }

  function refreshTree(id: string) {
    const tab = find(id);
    const db = tab?.kind === "query" ? tab.database : null;
    if (tab && db) void useConnections.getState().refresh(tab.connId, db);
  }

  // Open transactions: check now and then that the connection is still there, so a broken
  // one is reported while the user is away rather than at the next statement.
  setInterval(() => {
    for (const t of get().tabs) {
      if (!txOpen(t) || !t.sessionId || txTabBusy(t)) continue;
      const sid = t.sessionId;
      api
        .txStatus(sid, true)
        .then((tx) => {
          const cur = find(t.id);
          if (hasTx(cur) && cur.sessionId === sid && !txTabBusy(cur)) patch(t.id, { tx });
        })
        .catch((e) => {
          const cur = find(t.id);
          if (hasTx(cur) && cur.sessionId === sid) noteTxError(t.id, toDbError(e));
        });
    }
  }, 15_000);

  function pickConnection(preferred?: string): string | null {
    if (preferred) return preferred;
    // The connection selected in the sidebar wins: ⌘T after clicking a connection opens a
    // query on it, whatever tab is active.
    const conns = useConnections.getState();
    const sel = conns.selected?.split("\u001f")[1];
    if (sel && conns.getConfig(sel)) return sel;
    const active = find(get().activeId ?? "");
    if (active) return active.connId;
    const connected = conns.configs.find((c) => conns.status[c.id]?.state === "connected");
    return connected?.id ?? conns.configs[0]?.id ?? null;
  }

  return {
    tabs: [],
    activeId: null,

    setActive: (activeId) => {
      set({ activeId });
      if (find(activeId)?.dormant) get().wakeTab(activeId);
    },

    restoreTabs: (saved, active, crashed) => {
      const conns = useConnections.getState();
      let missing = 0;
      const made: Tab[] = [];
      for (const s of saved) {
        const needsConn = !NO_CONN_KINDS.has(s.kind);
        const cfg = conns.getConfig(s.connId);
        if (needsConn && !cfg) {
          missing++;
          continue;
        }
        const t = restoredTab(s, crashed);
        if (t) made.push(t);
      }
      for (const t of made) {
        const n = t.titleKey?.params?.queryCounter;
        if (typeof n === "number") queryCounter = Math.max(queryCounter, n);
        const c = t.titleKey?.params?.consoleCounter;
        if (typeof c === "number") consoleCounter = Math.max(consoleCounter, c);
      }
      const shown = active !== null && saved[active] ? made.find((t) => t === restoredFrom.get(saved[active])) : undefined;
      restoredFrom.clear();
      set((st) => ({ tabs: [...st.tabs, ...made], activeId: st.activeId ?? shown?.id ?? made[0]?.id ?? null }));
      return { missing };
    },

    wakeTab: (id) => {
      const tab = find(id);
      if (!tab?.dormant) return;
      // Without its key name there is nothing to open: it stays as it came back (`showsDormant`).
      if (tab.kind === "redisKey" && tab.keyNotKept) return;
      patch(id, { dormant: false });
      const conns = useConnections.getState();
      switch (tab.kind) {
        case "table":
          patch(id, { loading: true });
          void loadMeta(id).then(() => get().loadPage(id));
          countRows(id);
          break;
        case "query":
        case "mongo":
          // As a new query: connected in the background for autocompletion.
          void conns.connect(tab.connId).then((ok) => {
            if (!ok) return;
            const db = tab.database ?? useConnections.getState().defaultDatabase(tab.connId);
            if (!db) return;
            if (!tab.database) patch(id, { database: db });
            if (tab.kind === "query") void useConnections.getState().loadCompletion(tab.connId, db);
          });
          break;
        case "redisConsole":
          void conns.connect(tab.connId);
          break;
        default:
          // The view reads what it shows when it mounts.
          break;
      }
    },

    dismissRestored: (id) => patch(id, { restored: undefined }),

    newQuery: (opts = {}) => {
      const connId = pickConnection(opts.connId);
      if (!connId) {
        useUi.getState().openNewConnection();
        return null;
      }
      const conns = useConnections.getState();
      const active = find(get().activeId ?? "");
      const kind = conns.getConfig(connId)?.kind;
      if (kind === "redis") {
        const db =
          opts.database != null
            ? dbIndex(opts.database)
            : active?.connId === connId && (active.kind === "redisKey" || active.kind === "redisConsole")
              ? active.db
              : dbIndex(selectedDatabase(connId) ?? conns.defaultDatabase(connId) ?? "db0");
        return get().openRedisConsole(connId, db);
      }
      if (kind === "mongodb") {
        const database =
          opts.database !== undefined
            ? opts.database
            : active?.connId === connId && (active.kind === "mongo" || active.kind === "collection")
              ? active.database
              : (selectedDatabase(connId) ?? conns.defaultDatabase(connId));
        const tab: MongoTab = {
          id: uid(),
          kind: "mongo",
          ...i18nTitle("tabs.query", { queryCounter: ++queryCounter }),
          connId,
          database,
          text: opts.sql ?? "",
          sessionId: null,
          error: null,
          running: false,
          cancelling: false,
          loadingMore: false,
          results: [],
          activeResult: 0,
          lastRun: null,
          view: "table",
          explain: null,
          showPlan: false,
          unsaved: 0,
        };
        add(tab, opts.from);
        void conns.connect(connId).then((ok) => {
          if (!ok) return;
          const db = tab.database ?? useConnections.getState().defaultDatabase(connId);
          if (db && !tab.database) patch(tab.id, { database: db });
        });
        return tab.id;
      }
      const database =
        opts.database !== undefined
          ? opts.database
          : active?.connId === connId && active.kind === "query"
            ? active.database
            : (selectedDatabase(connId) ?? conns.defaultDatabase(connId));
      const tab: QueryTab = {
        id: uid(),
        kind: "query",
        ...i18nTitle("tabs.query", { queryCounter: ++queryCounter }),
        connId,
        database,
        sql: opts.sql ?? "",
        commitMode: defaultCommitMode(conns.getConfig(connId)),
        tx: null,
        txBusy: false,
        txNotice: null,
        pending: null,
        sessionId: null,
        error: null,
        running: false,
        cancelling: false,
        loadingMore: false,
        results: [],
        activeResult: 0,
        lastRun: null,
        explain: null,
        showPlan: false,
        resultEdits: [],
        saving: false,
        saveError: null,
        saved: null,
      };
      add(tab, opts.from);
      // Connect in the background so autocompletion is ready when typing starts.
      void conns.connect(connId).then((ok) => {
        if (!ok) return;
        const db = tab.database ?? useConnections.getState().defaultDatabase(connId);
        if (db) {
          if (!tab.database) patch(tab.id, { database: db });
          void useConnections.getState().loadCompletion(connId, db);
        }
      });
      return tab.id;
    },

    openTable: (connId, table, opts = {}) => {
      traceMark(`table: open ${table.name}`);
      if (useConnections.getState().getConfig(connId)?.kind === "mongodb") {
        const info = useConnections
          .getState()
          .tables[tablesKey(connId, table.database, null)]?.find((t) => t.name === table.name);
        get().openCollection(connId, table.database, table.name, info?.kind === "view");
        return;
      }
      const existing = get().tabs.find(
        (t) =>
          t.kind === "table" &&
          t.connId === connId &&
          t.table.database === table.database &&
          (t.table.schema ?? null) === (table.schema ?? null) &&
          t.table.name === table.name,
      );
      useConnections.getState().setSelected(nodeKey.table(connId, table));
      if (existing) {
        set((s) => ({
          activeId: existing.id,
          tabs: opts.view ? s.tabs.map((t) => (t.id === existing.id ? { ...existing, notesView: opts.view === "notes" } : t)) : s.tabs,
        }));
        if (existing.dormant) {
          // Restored and not opened yet: opening it again opens it, with the filter asked for
          // (read by the first page, not loaded behind the "not opened yet" view).
          if (opts.filter !== undefined) patch(existing.id, { filter: opts.filter.trim() });
          get().wakeTab(existing.id);
          return;
        }
        if (opts.filter !== undefined) void get().setFilter(existing.id, opts.filter);
        return;
      }
      const tab: TableTab = {
        notesView: opts.view === "notes",
        id: uid(),
        kind: "table",
        title: table.name,
        connId,
        table,
        sessionId: null,
        error: null,
        sort: null,
        filter: opts.filter ?? "",
        page: 0,
        pageSize: 500,
        loading: true,
        result: null,
        totalRows: null,
        meta: null,
        metaError: null,
        commitMode: defaultCommitMode(useConnections.getState().getConfig(connId)),
        tx: null,
        txBusy: false,
        txNotice: null,
        edits: NO_EDITS,
        undo: [],
        redo: [],
        saving: false,
        saveError: null,
        saved: null,
      };
      add(tab, opts.from);
      // The key decides how rows are read (SQLite rowid), so the columns come first.
      void loadMeta(tab.id).then(() => get().loadPage(tab.id));
      countRows(tab.id);
    },

    setTableNotesView: (id, on) =>
      set((s) => ({ tabs: s.tabs.map((t) => (t.id === id && t.kind === "table" ? { ...t, notesView: on } : t)) })),

    openDesign: (connId, table, isNew = false, from) => {
      const existing = isNew
        ? undefined
        : get().tabs.find(
            (t) =>
              t.kind === "design" &&
              !t.isNew &&
              t.connId === connId &&
              t.table.database === table.database &&
              (t.table.schema ?? null) === (table.schema ?? null) &&
              t.table.name === table.name,
          );
      if (existing) {
        get().setActive(existing.id);
        return;
      }
      const tab: DesignTab = {
        id: uid(),
        kind: "design",
        ...(isNew ? i18nTitle("layout.newTable") : { title: table.name }),
        connId,
        table: isNew ? { ...table, name: "" } : table,
        isNew,
        unsaved: 0,
        sessionId: null,
        error: null,
      };
      add(tab, from);
    },

    openEr: (connId, database, schema, focus = null) => {
      // A centred diagram spans the whole database (PostgreSQL: every schema), so its
      // neighbours in other schemas are drawn too.
      const kind = useConnections.getState().configs.find((c) => c.id === connId)?.kind;
      const scope = focus && kind === "postgres" ? null : schema;
      const focusId = focus ? (kind === "postgres" && focus.schema ? `${focus.schema}.${focus.name}` : focus.name) : null;
      const existing = get().tabs.find(
        (t) => t.kind === "er" && t.connId === connId && t.database === database && t.schema === scope && t.focus === focusId,
      );
      if (existing) {
        get().setActive(existing.id);
        return;
      }
      const tab: ErTab = {
        id: uid(),
        kind: "er",
        title: focus ? `ER · ${focus.name}` : `ER · ${scope ?? database}`,
        connId,
        database,
        schema: scope,
        focus: focusId,
        busy: false,
        status: null,
        sessionId: null,
        error: null,
      };
      add(tab);
    },

    openSchemaDiff: (source, force, target = null, run = false) => {
      const existing = get().tabs.find((t): t is SchemaDiffTab => t.kind === "schemaDiff");
      if (existing) {
        get().setActive(existing.id);
        if (source && force) patch(existing.id, { preset: source, presetTarget: target, presetRun: run, presetNonce: existing.presetNonce + 1, presetForced: true });
        return;
      }
      const tab: SchemaDiffTab = {
        id: uid(),
        kind: "schemaDiff",
        ...i18nTitle("layout.schemaComparison"),
        connId: source?.connId ?? "",
        sessionId: null,
        error: null,
        preset: source,
        presetTarget: target,
        presetRun: run,
        presetNonce: 1,
        presetForced: force,
        busy: false,
        status: null,
      };
      add(tab);
    },

    openSnapshots: () => {
      const existing = get().tabs.find((t) => t.kind === "snapshots");
      if (existing) {
        get().setActive(existing.id);
        return;
      }
      const tab: SnapshotsTab = { id: uid(), kind: "snapshots", ...i18nTitle("layout.schemaSnapshots"), connId: "", sessionId: null, error: null, busy: false, status: null };
      add(tab);
    },

    openNotes: (connId, database, focus = null, table = null) => {
      const existing = get().tabs.find((t): t is NotesTab => t.kind === "notes" && t.connId === connId && t.database === database);
      if (existing) {
        set((s) => ({
          activeId: existing.id,
          tabs:
            focus || table
              ? s.tabs.map((t) => (t.id === existing.id ? { ...existing, focus, focusTable: table, focusNonce: existing.focusNonce + 1 } : t))
              : s.tabs,
        }));
        get().wakeTab(existing.id);
        return;
      }
      const name = useConnections.getState().getConfig(connId)?.name ?? "";
      const tab: NotesTab = {
        id: uid(),
        kind: "notes",
        ...i18nTitle("tabs.notes", { database: database || name }),
        connId,
        database,
        focus,
        focusNonce: 0,
        focusTable: table,
        sessionId: null,
        error: null,
        busy: false,
        status: null,
      };
      add(tab);
    },

    openAgentActivity: () => {
      const existing = get().tabs.find((t) => t.kind === "agentActivity");
      if (existing) {
        get().setActive(existing.id);
        return;
      }
      const tab: AgentActivityTab = {
        id: uid(),
        kind: "agentActivity",
        ...i18nTitle("layout.agentActivity"),
        connId: "",
        sessionId: null,
        error: null,
        busy: false,
        status: null,
      };
      add(tab);
    },

    openSchedules: (taskId) => {
      const existing = get().tabs.find((t): t is SchedulesTab => t.kind === "schedules");
      if (existing) {
        get().setActive(existing.id);
        if (taskId) patch(existing.id, { focus: taskId, focusNonce: existing.focusNonce + 1 });
        return;
      }
      const tab: SchedulesTab = {
        id: uid(),
        kind: "schedules",
        ...i18nTitle("layout.scheduledTasks"),
        connId: "",
        sessionId: null,
        error: null,
        busy: false,
        status: null,
        focus: taskId ?? null,
        focusNonce: 0,
      };
      add(tab);
    },

    openDataDiff: (preset, force) => {
      const existing = get().tabs.find((t): t is DataDiffTab => t.kind === "dataDiff");
      if (existing) {
        get().setActive(existing.id);
        if (preset && force) patch(existing.id, { preset, presetNonce: existing.presetNonce + 1, presetForced: true });
        return;
      }
      const tab: DataDiffTab = {
        id: uid(),
        kind: "dataDiff",
        ...i18nTitle("layout.dataComparison"),
        connId: preset?.source?.connId ?? "",
        sessionId: null,
        error: null,
        preset,
        presetNonce: 1,
        presetForced: force,
        busy: false,
        status: null,
      };
      add(tab);
    },

    openStatus: (connId) => {
      const existing = get().tabs.find((t) => t.kind === "status" && t.connId === connId);
      if (existing) {
        get().setActive(existing.id);
        return;
      }
      const name = useConnections.getState().getConfig(connId)?.name ?? "";
      const tab: StatusTab = { id: uid(), kind: "status", ...i18nTitle("tabs.status", { name }), connId, sessionId: null, error: null, busy: false, status: null };
      add(tab);
    },

    openUsers: (connId) => {
      const cfg = useConnections.getState().getConfig(connId);
      if (!cfg || cfg.kind === "sqlite") return;
      const existing = get().tabs.find((t) => t.kind === "users" && t.connId === connId);
      if (existing) {
        get().setActive(existing.id);
        return;
      }
      const tab: UsersTab = { id: uid(), kind: "users", ...i18nTitle("tabs.users", { name: cfg.name }), connId, sessionId: null, error: null, busy: false, status: null, unsaved: 0 };
      add(tab);
    },

    openBackup: (connId, table = null, focus = null) => {
      const cfg = useConnections.getState().getConfig(connId);
      if (!cfg) return;
      const existing = get().tabs.find((t) => t.kind === "backup" && t.connId === connId) as BackupTab | undefined;
      if (existing) {
        patch(existing.id, { table, focus, focusNonce: existing.focusNonce + 1 });
        get().setActive(existing.id);
        return;
      }
      const tab: BackupTab = { id: uid(), kind: "backup", ...i18nTitle("backup.tabTitle", { name: cfg.name }), connId, sessionId: null, error: null, table, focus, focusNonce: 0, busy: false, status: null };
      add(tab);
    },

    openHealth: (connId) => {
      const cfg = useConnections.getState().getConfig(connId);
      if (!cfg) return;
      const existing = get().tabs.find((t) => t.kind === "health" && t.connId === connId);
      if (existing) {
        get().setActive(existing.id);
        return;
      }
      const tab: HealthTab = { id: uid(), kind: "health", ...i18nTitle("health.tabTitle", { name: cfg.name }), connId, sessionId: null, error: null, busy: false, status: null };
      add(tab);
    },

    openQa: (connId, opts = {}) => {
      const cfg = useConnections.getState().getConfig(connId);
      if (!cfg) return;
      const existing = get().tabs.find((t) => t.kind === "qa" && t.connId === connId) as QaTab | undefined;
      if (existing) {
        set((s) => ({
          activeId: existing.id,
          tabs: opts.question ? s.tabs.map((t) => (t.id === existing.id ? { ...existing, prefill: opts.question ?? null, prefillNonce: existing.prefillNonce + 1 } : t)) : s.tabs,
        }));
        get().wakeTab(existing.id);
        return;
      }
      const tab: QaTab = { id: uid(), kind: "qa", ...i18nTitle("qa.tabTitle", { name: cfg.name }), connId, sessionId: null, error: null, database: opts.database ?? null, prefill: opts.question ?? null, prefillNonce: 0, busy: false, status: null };
      add(tab);
    },

    inSession: (id, fn, opts) => withSession(id, fn, opts),

    closeTab: async (id, { force = false } = {}) => {
      if (!force) {
        const users = find(id);
        if (users?.kind === "users" && users.unsaved > 0 && !(await confirmDiscardUsers(users))) return false;
        if (!(await get().resolveUnsaved((t) => t.id === id, tr("tabs.closingTab")))) return false;
        if (txOpen(find(id)) && !(await get().resolveOpenTx((t) => t.id === id, tr("tabs.closingTab")))) return false;
      }
      const tabs = get().tabs;
      const idx = tabs.findIndex((t) => t.id === id);
      if (idx < 0) return true;
      const tab = tabs[idx];
      const rest = tabs.filter((t) => t.id !== id);
      const activeId =
        get().activeId === id ? (rest[Math.min(idx, rest.length - 1)]?.id ?? null) : get().activeId;
      set({ tabs: rest, activeId });
      forgetTabExtras(id);
      if (tab.kind === "design") designHooks.close(id);
      if (tab.kind === "er") erHooks.close(id);
      if (tab.kind === "status") statusHooks.close(id);
      if (tab.kind === "users") usersHooks.close(id);
      if (docTab(tab)) docEditHooks.close(id);
      if (!tab.sessionId) return true;
      // Stop a running statement first; closing alone may wait for it to finish.
      if (tabBusy(tab)) await api.cancel(tab.sessionId).catch(() => {});
      await api.closeSession(tab.sessionId).catch(() => {});
      return true;
    },

    closeTabsOf: async (connId, { force = false } = {}) => {
      const action = tr("tabs.closingConnTabs");
      if (!force && !(await get().resolveUnsaved((t) => t.connId === connId, action))) return false;
      if (!force && !(await get().resolveOpenTx((t) => t.connId === connId, action))) return false;
      for (const t of get().tabs.filter((t) => t.connId === connId)) await get().closeTab(t.id, { force: true });
      return true;
    },

    updateSql: (id, sql) => patch(id, { sql, ...hasTextAgain(find(id), sql) }),

    updateText: (id, text) => {
      const t = find(id);
      if (!t) return;
      const note = hasTextAgain(t, text);
      if (t.kind === "mongo") patch(id, { text, ...note });
      else if ("restored" in note) patch(id, note);
    },

    setDatabase: async (id, database) => {
      const tab = find(id);
      if (tab?.kind === "mongo") {
        // The session is not bound to a database; just point the next statements elsewhere.
        if (tab.database !== database) patch(id, { database });
        return;
      }
      if (!tab || tab.kind !== "query" || tab.database === database) return;
      if (!(await get().resolveUnsaved((t) => t.id === id, tr("tabs.switchingDatabase")))) return;
      // A new database means a new session: the transaction must end first.
      if (txOpen(tab) && !(await get().resolveOpenTx((t) => t.id === id, tr("tabs.switchingDatabase")))) return;
      if (tab.sessionId) void api.closeSession(tab.sessionId).catch(() => {});
      patch(id, {
        database,
        sessionId: null,
        results: [],
        resultEdits: [],
        saveError: null,
        saved: null,
        activeResult: 0,
        error: null,
        tx: null,
        pending: null,
      });
      void useConnections.getState().loadCompletion(tab.connId, database);
    },

    run: async (id, statements, { append = false } = {}) => {
      const first = find(id);
      if (!first || first.kind !== "query" || first.running || first.saving || first.txBusy || statements.length === 0) return;
      // A restored tab's note about the lost transaction stays until the next run.
      if (first.restored?.txLost || first.dormant) patch(id, { restored: first.restored?.notSaved ? { notSaved: first.restored.notSaved } : undefined, dormant: false });
      // Unsaved result edits: saved or discarded before the session moves on.
      if (queryHasEdits(first) && !(await get().resolveUnsaved((t) => t.id === id, tr("tabs.runningStatement")))) return;
      // Placeholder values, then the confirmation of dangerous statements (a continued run
      // was checked when it started).
      const cfg = useConnections.getState().getConfig(first.connId);
      const prod = cfg?.environment === "prod";
      const ctx = (asProd: boolean) => ({ connId: first.connId, database: first.database, kind: cfg?.kind ?? "sqlite", prod: asProd, session: () => ensureSession(id).catch(() => null) });
      if (!append) {
        const { prepareRun } = await import("@/components/run/runCheck");
        const ready = await prepareRun(ctx(prod), statements);
        if (!ready) return;
        statements = ready;
      }
      const tab = find(id);
      if (!tab || tab.kind !== "query" || tab.running || tab.saving || tab.txBusy) return;
      const goOn = append ? (tab.pending?.place ?? null) : null;
      const keptEdits = append ? tab.resultEdits : [];
      traceMark("query: run");
      patch(id, {
        running: true,
        cancelling: false,
        error: null,
        pending: null,
        txNotice: null,
        showPlan: false,
        saveError: null,
        saved: null,
        ...(append ? {} : { resultEdits: [], pinnedActive: null }),
      });
      const current = () => find(id) as QueryTab | undefined;
      const kind = useConnections.getState().getConfig(tab.connId)?.kind;
      const results: QueryResult[] = append ? tab.results.map(capped) : [];
      let elapsed = append ? (tab.lastRun?.elapsedMs ?? 0) : 0;
      const before = append ? (tab.lastRun?.statements ?? 0) : 0;
      let ddl = false;
      // Where the run's first statement was executed: the others run there or not at all.
      let place: Place | null = append ? goOn : null;
      for (const [i, st] of statements.entries()) {
        try {
          const out = await runTyped(
            id,
            statements.slice(i).map((s) => s.sql),
            // What the production check asks before a run, for the statements still to come.
            { prod, run: place, confirmProd: async () => (await import("@/components/run/runCheck")).confirmIfDangerous(ctx(true), statements.slice(i)) },
            (from, run) => executeIn(id, st.sql, from, run, st.bind),
          );
          place = out.place ?? place;
          // A statement with one result can be run again to export all of its rows.
          const at = out.place;
          const sets: QueryResult[] =
            out.results.length === 1
              ? [{ ...out.results[0], place: at, sql: st.bind ? st.bind.sql : st.sql, ...(st.bind ? { bound: true } : {}) }]
              : out.results.map((x) => ({ ...x, place: at }));
          patch(id, { tx: out.tx });
          elapsed += sets[0]?.elapsedMs ?? 0;
          // Only the very last result can still "load more"; the session has moved on.
          const last = i === statements.length - 1;
          results.push(...(last ? sets : sets.map(capped)));
          if (/^\s*(create|drop|alter|rename|truncate)\b/i.test(st.sql)) ddl = true;
          const use = kind === "mysql" ? /^\s*use\s+`?([^`;\s]+)`?\s*;?\s*$/i.exec(st.sql) : null;
          if (use) {
            // `USE db` changed the session's default database; follow it in the toolbar.
            patch(id, { database: use[1] });
            void useConnections.getState().loadCompletion(tab.connId, use[1]);
          }
        } catch (e) {
          const taken = takePartial(toDbError(e));
          const { partial } = taken;
          const err = runStopped(taken.err, before + i, before + statements.length, place);
          // What the statement returned before it failed (a MySQL procedure) is shown too.
          results.push(...partial.map((x) => capped({ ...x, place: place ?? undefined })));
          // Cancelled in the backup dialog: shown like Stop, not as a failure to fix.
          const cancelled = current()?.cancelling || err.code === "BACKUP_NOT_RUN";
          noteTxError(id, err);
          if (kind === "mysql" && !err.hint && err.code?.startsWith("1064") && looksLikeMysqlCompound(st.sql)) {
            err.hint =
              tr("tabs.semicolonDefinitionCutStatementShort");
          }
          // Point at the failing statement of a longer run even without a server position.
          const docOffset = err.position ? st.from + err.position - 1 : statements.length > 1 ? st.from : undefined;
          const rest = statements.length - i - 1;
          patch(id, {
            running: false,
            cancelling: false,
            // CANCELLED errors are the backend's own "Stopped".
            error: { ...err, docOffset, cancelled, saysStopped: err.code === "CANCELLED" },
            results,
            activeResult: results.length,
            lastRun: null,
            // The connection was changed on the way: the rest was meant for where it led before.
            pending: rest > 0 && !cancelled && !errorTx(err)?.lost && err.code !== "CONNECTION_CHANGED" ? { statements, failed: i, place } : null,
          });
          if (ddl) refreshTree(id);
          analyzeResults(id, keptEdits);
          // 「回滚」 in the backup question: the transaction had failed on the way (1.15.0).
          if (err.data?.rollback === true) void get().endTx(id, false);
          return;
        }
        // Stop pressed: do not start the remaining statements.
        if (current()?.cancelling && i < statements.length - 1) {
          patch(id, {
            running: false,
            cancelling: false,
            error: { kind: "query", message: tr("tabs.stoppedRemainingStatementsDidntRun", { statementsCount: statements.length - i - 1 }), cancelled: true, saysStopped: true },
            results,
            activeResult: results.length,
            lastRun: null,
          });
          if (ddl) refreshTree(id);
          analyzeResults(id, keptEdits);
          return;
        }
      }
      patch(id, {
        running: false,
        cancelling: false,
        results,
        activeResult: append ? Math.max(0, results.length - 1) : defaultResult(results),
        lastRun: { statements: before + statements.length, elapsedMs: elapsed },
      });
      traceAfterPaint(`query: results shown (${results.map((r) => r.rows.length).join(", ")} rows)`);
      if (ddl) refreshTree(id);
      analyzeResults(id, keptEdits);
    },

    skipAndContinue: async (id) => {
      const tab = find(id);
      if (tab?.kind !== "query" || !tab.pending) return;
      const { statements, failed } = tab.pending;
      await get().run(id, statements.slice(failed + 1), { append: true });
    },

    endTx: async (id, commit) => {
      const tab = find(id);
      if (!hasTx(tab) || txTabBusy(tab)) return false;
      if (!tab.sessionId) {
        patch(id, { tx: null });
        return true;
      }
      const statements = tab.tx?.statements ?? 0;
      // The last run's results, error and "skip and continue" stay: after a ROLLBACK of an
      // aborted transaction the rest of a stopped run can still go ahead.
      patch(id, { txBusy: true, ...(tab.kind === "table" ? { saveError: null, saved: null } : {}) });
      const database = tab.kind === "query" ? tab.database : tab.table.database;
      try {
        const out = await api.txEnd(tab.sessionId, commit, database).finally(notifyHistory);
        const kind = out.rolledBack ? "abortedCommit" : commit ? "committed" : "rolledBack";
        patch(id, { txBusy: false, tx: out.tx, txNotice: { kind, statements, at: Date.now() } });
        // Rolled back after saving result edits: the grid shows saved values that are gone.
        const q = find(id);
        if (q?.kind === "query" && q.saved && kind !== "committed") patch(id, { saved: { ...q.saved, rolledBack: true } });
        // Rolled back: the grid goes back to what the database holds.
        if (tab.kind === "table" && kind !== "committed") {
          void get().loadPage(id);
          countRows(id);
        }
        return true;
      } catch (e) {
        const err = toDbError(e);
        patch(id, { txBusy: false });
        if (noteTxError(id, err)) return !commit; // gone: nothing left to roll back
        if (tab.kind === "table") patch(id, { saveError: { ...err, ref: null, inTx: true } });
        else patch(id, { error: err, activeResult: (find(id) as QueryTab | undefined)?.results.length ?? 0 });
        return false;
      }
    },

    setCommitMode: async (id, mode) => {
      const tab = find(id);
      if (!hasTx(tab) || tab.commitMode === mode) return;
      if (mode === "auto" && txOpen(tab) && !(await get().resolveOpenTx((t) => t.id === id, tr("tabs.switchingToAutoCommit")))) return;
      patch(id, { commitMode: mode });
    },

    dismissTxNotice: (id) => patch(id, { txNotice: null }),

    resolveOpenTx: async (filter, action) => {
      const open = get().tabs.filter((t): t is TxTab => txOpen(t) && filter(t));
      if (open.length === 0) return true;
      const conns = useConnections.getState();
      const choice = await chooseTxEnd(
        action,
        open.map((t) => {
          const cfg = conns.getConfig(t.connId);
          return {
            title: t.title,
            connName: cfg?.name ?? "",
            database: tabDatabase(t),
            statements: t.tx?.statements ?? 0,
            startedAt: t.tx?.startedAt ?? null,
            failed: t.tx?.status === "failed",
            prod: cfg?.environment === "prod",
          };
        }),
      );
      if (choice === "cancel") return false;
      let ok = true;
      for (const t of open) {
        // A failed transaction can only be rolled back (COMMIT would do that too).
        const commit = choice === "commit" && t.tx?.status !== "failed";
        if (!(await get().endTx(t.id, commit))) ok = false;
      }
      if (!ok) {
        // Show the tab whose COMMIT failed.
        const failed = open.find((t) => txOpen(find(t.id)));
        if (failed) set({ activeId: failed.id });
      }
      return ok;
    },

    resolveUnsaved: async (filter, action) => {
      const unsaved = (t: Tab | undefined): t is EditingTab =>
        !!t &&
        ((t.kind === "table" && hasEdits(t.edits)) ||
          ((t.kind === "design" || docTab(t)) && t.unsaved > 0) ||
          (t.kind === "query" && queryHasEdits(t)));
      const asked = get().tabs.filter((t): t is EditingTab => unsaved(t) && filter(t)).map((t) => t.id);
      // The tabs asked about that still have unsaved changes (a save in progress may end).
      const left = () => asked.map(find).filter(unsaved);
      if (asked.length === 0) return true;
      const conns = useConnections.getState();
      const describe = (t: EditingTab) => {
        const cfg = conns.getConfig(t.connId);
        return {
          title:
            t.kind === "design" ? tr("tabs.design", { title: t.title }) : t.kind === "query" || t.kind === "mongo" ? tr("tabs.queryResults", { title: t.title }) : t.title,
          connName: cfg?.name ?? "",
          database: tabDatabase(t),
          count: unsavedCount(t),
          prod: cfg?.environment === "prod",
          structure: t.kind === "design",
        };
      };
      const counts = () => left().map((t) => `${t.id}:${unsavedCount(t)}`).join(",");
      const choice = await chooseUnsaved(action, left().map(describe), (show) => {
        let seen = counts();
        return useTabs.subscribe(() => {
          const now = counts();
          if (now === seen) return;
          seen = now;
          const tabs = left();
          show(tabs.length > 0 ? tabs.map(describe) : null);
        });
      });
      if (choice === "cancel") return false;
      if (choice === "saved") return true;
      for (const t of left()) {
        if (choice === "discard") {
          if (t.kind === "design") designHooks.discard(t.id);
          else get().discardEdits(t.id);
          continue;
        }
        // Already being saved: that save first, then what it left, if anything.
        await notSaving(t.id);
        if (!unsaved(find(t.id))) continue;
        if (!(await (t.kind === "design" ? designHooks.save(t.id) : get().saveEdits(t.id)))) {
          // Show the tab whose save failed (or was cancelled at the preview).
          set({ activeId: t.id });
          return false;
        }
      }
      return true;
    },

    refreshTx: async () => {
      await Promise.all(
        get()
          .tabs.filter((t): t is TxTab => hasTx(t) && !!t.sessionId && !txTabBusy(t))
          .map(async (t) => {
            try {
              const tx = await api.txStatus(t.sessionId!);
              if (find(t.id)) patch(t.id, { tx });
            } catch (e) {
              noteTxError(t.id, toDbError(e));
            }
          }),
      );
    },

    onTunnel: (e) => {
      if (e.state !== "reconnecting" && e.state !== "down") return;
      for (const t of get().tabs) {
        if (t.connId !== e.connId || !txOpen(t) || !t.sessionId) continue;
        void api.closeSession(t.sessionId).catch(() => {});
        markLost(t.id);
      }
    },

    cancel: async (id) => {
      const tab = find(id);
      if (!tab || (tab.kind !== "query" && tab.kind !== "mongo") || !tab.running || tab.cancelling) return;
      patch(id, { cancelling: true });
      if (tab.sessionId) await api.cancel(tab.sessionId).catch(() => {});
    },

    setActiveResult: (id, index) => {
      const tab = find(id);
      patch(id, { activeResult: index, showPlan: false, ...(tab?.kind === "query" ? { pinnedActive: null } : {}) });
    },

    pinResult: (id, index) => {
      const tab = find(id);
      if (tab?.kind !== "query") return tr("tabs.notQueryTab");
      const r = tab.results[index];
      if (!r?.isQuery) return tr("tabs.onlyQueryResultsPinned");
      const re = tab.resultEdits[index];
      if (re && anyEdits(re.edits)) return tr("tabs.resultHasUnsavedChangesSave");
      const pin: PinnedResult = {
        id: crypto.randomUUID(),
        at: Date.now(),
        result: r.hasMore
          ? { ...r, hasMore: false, capped: true, message: tr("tabs.onlyRowsWereLoadedWhen", { rowsCount: r.rows.length }) }
          : r,
      };
      // The result moves to the pinned ones: a later run cannot replace it.
      const results = tab.results.filter((_, i) => i !== index);
      const resultEdits = tab.resultEdits.filter((_, i) => i !== index);
      patch(id, {
        pinned: [...(tab.pinned ?? []), pin],
        pinnedActive: pin.id,
        results,
        resultEdits,
        activeResult: Math.max(0, Math.min(tab.activeResult > index ? tab.activeResult - 1 : tab.activeResult, results.length - 1)),
        saveError: null,
        showPlan: false,
      });
      return null;
    },

    unpinResult: (id, pinId) => {
      const tab = find(id);
      if (tab?.kind !== "query") return;
      patch(id, {
        pinned: (tab.pinned ?? []).filter((p) => p.id !== pinId),
        ...(tab.pinnedActive === pinId ? { pinnedActive: null } : {}),
      });
    },

    showPinned: (id, pinId) => patch(id, { pinnedActive: pinId, showPlan: false }),

    loadMore: async (id, all = false) => {
      const tab = find(id);
      const last = tab?.kind === "query" ? tab.results[tab.results.length - 1] : undefined;
      if (!tab || tab.kind !== "query" || !last?.hasMore || tab.loadingMore || tab.saving || !tab.sessionId) return;
      const sessionId = tab.sessionId;
      stopLoading.delete(id);
      traceMark(all ? "query: load all" : "query: load more");
      patch(id, { loadingMore: all ? "all" : true });
      try {
        for (;;) {
          const more = await api.fetchMore(sessionId, all ? LOAD_ALL_BATCH : DEFAULT_MAX_ROWS);
          const cur = find(id) as QueryTab | undefined;
          const target = cur?.results[cur.results.length - 1];
          if (!cur || !target) return;
          const results = cur.results.slice();
          const rows = target.rows.concat(more.rows);
          results[results.length - 1] = { ...target, rows, hasMore: more.hasMore, elapsedMs: more.elapsedMs };
          const done = !all || !more.hasMore || stopLoading.has(id) || rows.length >= LOAD_ALL_LIMIT;
          patch(id, { results, ...(done ? { loadingMore: false } : {}) });
          if (done) traceAfterPaint(`query: ${rows.length} rows shown`);
          if (done) return;
        }
      } catch (e) {
        const cur = find(id) as QueryTab | undefined;
        patch(id, { loadingMore: false, error: toDbError(e), activeResult: cur?.results.length ?? 0 });
      } finally {
        stopLoading.delete(id);
      }
    },

    stopLoadAll: (id) => {
      stopLoading.add(id);
    },

    loadPage: async (id, changes = {}) => {
      const tab = find(id);
      if (!tab || tab.kind !== "table") return;
      // Saving: reading the table now would wait for the save on the server and could show rows
      // from before it. The paging, the sort and the filter are disabled meanwhile.
      if (tab.saving) return;
      if (stuck(id)) {
        // Opened from something read elsewhere: nothing to show before 刷新.
        if (!tab.result) patch(id, { loading: false, error: { kind: "config", message: tr("tabs.refreshFirst") } });
        return;
      }
      const next = { ...tab, ...changes };
      if (changes.pageSize !== undefined || changes.sort !== undefined || changes.filter !== undefined) {
        next.page = changes.page ?? 0;
      }
      patch(id, { ...changes, page: next.page, loading: true, error: null });
      traceMark("table: page requested");
      const key = next.meta?.key;
      try {
        const result = await tableRead(id, (sid) =>
          api.fetchPage(sid, {
            table: next.table,
            sort: next.sort,
            offset: next.page * next.pageSize,
            limit: next.pageSize,
            filter: next.filter || null,
            rowid: key?.kind === "rowid" && !next.meta?.readOnly ? key.columns[0] : null,
            key: key?.columns ?? [],
          }),
        );
        patch(id, { loading: false, result });
        traceAfterPaint(`table: page shown (${result.rows.length} rows)`);
      } catch (e) {
        const err = toDbError(e);
        // Changed while it was read: the rows and the unsaved changes stay, the line above says so.
        if (err.code === "CONNECTION_CHANGED" && tab.result)
          patch(id, { loading: false, page: tab.page, pageSize: tab.pageSize, sort: tab.sort, filter: tab.filter });
        else patch(id, { loading: false, error: err });
      }
    },

    setSort: async (id, sort) => {
      if (stuck(id) || savingTable(id)) return;
      if (!(await get().resolveUnsaved((t) => t.id === id, tr("tabs.changingSort")))) return;
      await get().loadPage(id, { sort });
    },

    setFilter: async (id, filter) => {
      const tab = find(id);
      if (tab?.kind !== "table" || stuck(id) || tab.saving) return;
      const f = filter.trim();
      if (f === tab.filter && tab.result) return;
      if (!(await get().resolveUnsaved((t) => t.id === id, tr("tabs.changingFilter")))) return;
      await get().loadPage(id, { filter: f });
      countRows(id);
    },

    refreshTable: async (id) => {
      const before = find(id);
      if (savingTable(id)) return;
      if (before && tabMoved(before)) return get().readFromNow(id);
      if (!(await get().resolveUnsaved((t) => t.id === id, tr("tabs.refreshing")))) return;
      // Names foreign keys point at that this account couldn't read: asked again.
      const tab = find(id);
      if (tab) forgetFkDenied(tab.connId);
      // Columns and key too: after ALTER TABLE … ADD PRIMARY KEY the table becomes editable.
      await loadMeta(id);
      await get().loadPage(id);
      countRows(id);
    },

    reloadAfterChange: async (id) => {
      await notSaving(id);
      const t = find(id);
      if (t?.kind !== "table") return;
      await (editCount(t.edits) > 0 ? get().loadPage(id) : get().refreshTable(id));
    },

    readFromNow: async (id) => {
      const tab = find(id);
      const now = tab ? placeNow(tab.connId) : undefined;
      if (!tab || !now || !tabMoved(tab)) return;
      if (tab.kind === "table" ? tab.saving || tab.loading : tab.kind === "design" && designHooks.busy(id)) return;
      const lost = tab.kind === "design" && tab.isNew ? 0 : unsavedCount(tab) + (tab.kind === "redisKey" && tab.draft ? 1 : 0);
      if (
        lost > 0 &&
        !(await confirmAction({
          title: tr("tabs.refreshLosesTitle"),
          message: tr("tabs.refreshLoses", { n: lost, from: placeLabel(tab.from ?? now, now, true), to: now.label }),
          confirmLabel: tr("tabs.discardRefresh"),
          tone: "danger",
          // Only what is on the screen goes: nothing in the database changes.
          summary: null,
        }))
      )
        return;
      const cur = find(id);
      if (!cur) return;
      if (cur.sessionId) void api.closeSession(cur.sessionId).catch(() => {});
      const cfg = useConnections.getState().getConfig(cur.connId);
      forgetFkDenied(cur.connId);
      switch (cur.kind) {
        case "table":
          patch(id, {
            from: now,
            sessionId: null,
            error: null,
            tx: null,
            txNotice: null,
            edits: NO_EDITS,
            undo: [],
            redo: [],
            saveError: null,
            saved: null,
            result: null,
            totalRows: null,
            meta: null,
            metaError: null,
            page: 0,
            // Production from now on: nothing is committed by itself, as in a tab just opened.
            ...(defaultCommitMode(cfg) === "manual" ? { commitMode: "manual" as const } : {}),
          });
          await loadMeta(id);
          await get().loadPage(id);
          countRows(id);
          return;
        case "design":
          patch(id, { from: now, sessionId: null, error: null });
          await designHooks.readAgain(id);
          return;
        default:
          // The view starts over: it is keyed by the place (App.tsx).
          if (docTab(cur)) docEditHooks.close(id);
          if (cur.kind === "er") erHooks.close(id);
          patch(id, { from: now, sessionId: null, error: null, busy: false, status: null, ...(cur.kind === "redisKey" ? { draft: false } : {}) });
      }
    },

    editTable: (id, fn) => {
      const tab = find(id);
      if (tab?.kind !== "table" || tab.saving) return;
      const edits = fn(tab.edits);
      // Taking changes back is all that can be done with them now.
      if (edits !== tab.edits && editCount(edits) > 0 && stuck(id)) return;
      if (edits === tab.edits) return;
      patch(id, { edits, undo: [...tab.undo.slice(-199), tab.edits], redo: [] });
    },

    editResult: (id, index, fn) => {
      const tab = find(id);
      const re = tab?.kind === "query" ? tab.resultEdits[index] : null;
      if (tab?.kind !== "query" || !re || tab.saving) return;
      const edits = fn(re.edits);
      if (anyEdits(edits) && movedFrom(tab.results[index]?.place, placeNow(tab.connId), ownDatabase(tab))) return;
      if (edits === re.edits || edits.every((e, i) => e === re.edits[i])) return;
      setResultEdit(id, index, { edits, undo: [...re.undo.slice(-199), re.edits], redo: [] });
    },

    undoEdit: (id) => {
      const tab = find(id);
      if (docTab(tab)) return docEditHooks.undo(id);
      if (tab?.kind === "query") {
        const i = tab.activeResult;
        const re = tab.resultEdits[i];
        if (!re || tab.saving || re.undo.length === 0) return;
        setResultEdit(id, i, { edits: re.undo[re.undo.length - 1], undo: re.undo.slice(0, -1), redo: [...re.redo, re.edits] });
        return;
      }
      if (tab?.kind !== "table" || tab.saving || tab.undo.length === 0) return;
      patch(id, { edits: tab.undo[tab.undo.length - 1], undo: tab.undo.slice(0, -1), redo: [...tab.redo, tab.edits] });
    },

    redoEdit: (id) => {
      const tab = find(id);
      if (docTab(tab)) return docEditHooks.redo(id);
      if (tab?.kind === "query") {
        const i = tab.activeResult;
        const re = tab.resultEdits[i];
        if (!re || tab.saving || re.redo.length === 0) return;
        setResultEdit(id, i, { edits: re.redo[re.redo.length - 1], redo: re.redo.slice(0, -1), undo: [...re.undo, re.edits] });
        return;
      }
      if (tab?.kind !== "table" || tab.saving || tab.redo.length === 0) return;
      patch(id, { edits: tab.redo[tab.redo.length - 1], redo: tab.redo.slice(0, -1), undo: [...tab.undo, tab.edits] });
    },

    discardEdits: (id) => {
      const tab = find(id);
      if (docTab(tab)) return docEditHooks.discard(id);
      if (tab?.kind === "query") {
        tab.resultEdits.forEach((re, i) => {
          if (re && anyEdits(re.edits)) get().editResult(id, i, (e) => noEdits(e.length));
        });
        patch(id, { saveError: null });
        return;
      }
      if (tab?.kind !== "table" || !hasEdits(tab.edits)) return;
      get().editTable(id, () => NO_EDITS);
      patch(id, { saveError: null });
    },

    saveEdits: async (id) => {
      const tab = find(id);
      if (docTab(tab)) return tab.unsaved > 0 ? docEditHooks.save(id) : true;
      if (tab?.kind === "query") return saveResults(id);
      if (tab?.kind !== "table") return false;
      if (!hasEdits(tab.edits)) return true;
      if (!tab.meta || tab.saving || tab.loading || tab.txBusy) return false;
      if (stuck(id)) return false;
      const { changes, refs } = buildChanges(tab.edits);
      const cfg = useConnections.getState().getConfig(tab.connId);
      const prod = cfg?.environment === "prod";
      const manual = tab.commitMode === "manual";
      const inTx = txOpen(tab);
      // Production: always look at the statements first; elsewhere when the setting says so.
      let preview = prod;
      if (!preview) preview = await api.settingsGet().then((i) => i.settings.previewBeforeSave, () => false);
      if (preview) {
        let statements;
        let backup;
        try {
          statements = await tableRead(id, (sid) => api.tablePreview(sid, tab.table, changes));
          backup = await savePlan(id, tab.table.database, [{ table: tab.table, key: tab.meta.key?.columns ?? [], changes }]);
        } catch (e) {
          patch(id, { saveError: { ...toDbError(e), ref: null, inTx } });
          return false;
        }
        const ok = await showSqlPreview({
          statements,
          backup,
          table: tab.table,
          connName: cfg?.name ?? "",
          prod,
          confirm: manual ? tr("tabs.runNoCommit") : tr("tabs.save"),
          manual,
        });
        if (!ok) return false;
      }
      patch(id, { saving: true, saveError: null, saved: null, txNotice: null });
      let out: SaveOutcome;
      try {
        out = await saveIn(id, changes, manual);
      } catch (e) {
        const err = toDbError(e);
        patch(id, { saving: false });
        notifyHistory();
        noteTxError(id, err);
        const data = (err.data ?? {}) as { change?: number };
        const ref = typeof data.change === "number" ? (refs[data.change] ?? null) : null;
        patch(id, { saveError: { ...err, ref, row: ref ? describeRow(tab.edits, ref) : null, inTx } });
        return false;
      }
      notifyHistory();
      const cur = find(id);
      if (cur?.kind !== "table") return true;
      const applied =
        cur.result && cur.meta ? applySaved(cur.result, cur.meta, rowKeys(cur.meta, cur.result), refs, out) : null;
      const added = refs.filter((r) => r.op === "insert").length - refs.filter((r) => r.op === "delete").length;
      patch(id, {
        saving: false,
        edits: NO_EDITS,
        undo: [],
        redo: [],
        tx: out.tx,
        result: applied?.result ?? cur.result,
        totalRows: cur.totalRows !== null ? Math.max(0, cur.totalRows + added) : null,
        saved: { statements: out.statements, committed: out.committed, elapsedMs: out.elapsedMs, at: Date.now() },
      });
      // Some rows were not read back (very large saves): read the page again.
      if (applied && !applied.complete) void get().loadPage(id);
      return true;
    },

    previewEdits: async (id) => {
      const tab = find(id);
      if (docTab(tab)) return docEditHooks.preview(id);
      if (tab?.kind === "query") {
        const plan = resultSavePlan(tab);
        if (plan.groups.length === 0) return;
        const cfg = useConnections.getState().getConfig(tab.connId);
        try {
          const statements = await resultPreview(id, plan.groups);
          await showSqlPreview({
            statements,
            backup: await savePlan(id, tab.database, plan.groups),
            table: plan.groups.map((g) => g.table),
            connName: cfg?.name ?? "",
            prod: cfg?.environment === "prod",
            manual: tab.commitMode === "manual",
          });
        } catch (e) {
          patch(id, { saveError: { ...toDbError(e), result: null, source: null, ref: null, inTx: txOpen(tab) } });
        }
        return;
      }
      if (tab?.kind !== "table" || !tab.meta || !hasEdits(tab.edits) || stuck(id)) return;
      const { changes } = buildChanges(tab.edits);
      const cfg = useConnections.getState().getConfig(tab.connId);
      try {
        const statements = await tableRead(id, (sid) => api.tablePreview(sid, tab.table, changes));
        await showSqlPreview({
          statements,
          backup: await savePlan(id, tab.table.database, [{ table: tab.table, key: tab.meta.key?.columns ?? [], changes }]),
          table: tab.table,
          connName: cfg?.name ?? "",
          prod: cfg?.environment === "prod",
          manual: tab.commitMode === "manual",
        });
      } catch (e) {
        patch(id, { saveError: { ...toDbError(e), ref: null, inTx: txOpen(tab) } });
      }
    },

    dismissSaveError: (id) => patch(id, { saveError: null }),

    session: (id, fn, opts) => withSession(id, fn, opts),

    txSession: async (id, fn) => {
      const tab = find(id);
      try {
        if (txOpen(tab) && tab.sessionId) {
          try {
            return await fn(tab.sessionId);
          } catch (e) {
            const err = toDbError(e);
            throw isSessionGone(err) ? lostError(tab) : err;
          }
        }
        return await withSession(id, fn);
      } catch (e) {
        const err = toDbError(e);
        noteTxError(id, err);
        throw err;
      }
    },

    retitleTabs: () => set((s) => ({ tabs: s.tabs.map((t) => (t.titleKey ? ({ ...t, title: retitled(t.titleKey) } as Tab) : t)) })),
    patchTab: (id, p) => patch(id, p),

    tableChanged: async (connId, table, renamedTo) => {
      const same = (t: Tab): t is TableTab =>
        t.kind === "table" &&
        t.connId === connId &&
        t.table.database === table.database &&
        (t.table.schema ?? null) === (table.schema ?? null) &&
        t.table.name === table.name;
      for (const t of get().tabs.filter(same)) {
        // A save in progress first: its rows, then the change.
        await notSaving(t.id);
        if (renamedTo && renamedTo !== table.name) {
          // Edits refer to the old name's rows: save or drop them before following the rename.
          if (!(await get().resolveUnsaved((x) => x.id === t.id, tr("tabs.refreshingAfterRename")))) continue;
          patch(t.id, { table: { ...t.table, name: renamedTo }, title: renamedTo });
          await loadMeta(t.id);
          await get().loadPage(t.id);
          countRows(t.id);
        } else {
          await get().refreshTable(t.id);
        }
      }
    },

    openCollection: (connId, database, collection, readOnly = false, filter) => {
      const table: TableRef = { database, schema: null, name: collection };
      useConnections.getState().setSelected(nodeKey.table(connId, table));
      const existing = get().tabs.find(
        (t): t is CollectionTab => t.kind === "collection" && t.connId === connId && t.database === database && t.collection === collection,
      );
      if (existing) {
        if (filter !== undefined) patch(existing.id, { openFilter: filter, openFilterSeq: (existing.openFilterSeq ?? 0) + 1 });
        get().setActive(existing.id);
        return;
      }
      const tab: CollectionTab = {
        id: uid(),
        kind: "collection",
        title: collection,
        connId,
        database,
        collection,
        readOnly,
        sessionId: null,
        error: null,
        busy: false,
        status: null,
        unsaved: 0,
        ...(filter !== undefined ? { openFilter: filter, openFilterSeq: 1 } : null),
      };
      add(tab);
    },

    openRedisKey: (connId, db, key) => {
      useConnections.getState().setSelected(nodeKey.key(connId, dbName(db), key));
      const existing = get().tabs.find(
        (t) => t.kind === "redisKey" && !t.keyNotKept && t.connId === connId && t.db === db && sameBytes(t.key, key),
      );
      if (existing) {
        get().setActive(existing.id);
        return;
      }
      const text = bytesText(key);
      const tab: RedisKeyTab = {
        id: uid(),
        kind: "redisKey",
        title: text.length > 40 ? `…${text.slice(-38)}` : text,
        connId,
        db,
        key,
        sessionId: null,
        error: null,
        busy: false,
        status: null,
      };
      add(tab);
    },

    openRedisConsole: (connId, db) => {
      const tab: RedisConsoleTab = {
        id: uid(),
        kind: "redisConsole",
        ...i18nTitle("tabs.console", { consoleCounter: ++consoleCounter }),
        connId,
        db,
        sessionId: null,
        error: null,
        busy: false,
        status: null,
      };
      add(tab);
      void useConnections.getState().connect(connId);
      return tab.id;
    },

    runMongo: async (id, statements) => {
      const tab = find(id);
      if (!tab || tab.kind !== "mongo" || tab.running || statements.length === 0) return;
      // Pending edits of the results: saved or discarded before they are replaced.
      if (tab.unsaved > 0 && !(await get().resolveUnsaved((t) => t.id === id, tr("tabs.runningStatement")))) return;
      docEditHooks.close(id);
      const current = () => find(id) as MongoTab | undefined;
      patch(id, { running: true, cancelling: false, error: null, showPlan: false });
      const results: MongoTab["results"] = [];
      const prod = useConnections.getState().getConfig(tab.connId)?.environment === "prod";
      let place: Place | null = null;
      let elapsed = 0;
      let refresh = false;
      for (const [i, st] of statements.entries()) {
        const database = current()?.database ?? useConnections.getState().defaultDatabase(tab.connId) ?? "test";
        try {
          const r: DocResult = await runTyped(
            id,
            statements.slice(i).map((s) => s.text),
            { prod, run: place, confirmProd: async () => (await import("@/components/run/runCheck")).confirmMongo(true, statements.slice(i), (c) => withSession(id, (sid) => api.mongoCount(sid, database, c, null))) },
            (from, run) => withSession(id, (sid) => api.mongoExecute(sid, from, run, database, st.text)).finally(notifyHistory),
          );
          place = r.place ?? place;
          elapsed += r.elapsedMs;
          const last = i === statements.length - 1;
          results.push({ statement: st.text, result: last || !r.hasMore ? r : { ...r, hasMore: false, capped: true, message: tr("tabs.onlyFirstDocumentsShown", { docsCount: r.docs.length }) } });
          if (r.database) patch(id, { database: r.database });
          if (/\.(drop|createCollection|dropDatabase|insert|renameCollection)\b|\$out|\$merge/.test(st.text)) refresh = true;
        } catch (e) {
          const err = runStopped(toDbError(e), i, statements.length, place);
          const docOffset = err.position ? st.from + err.position - 1 : undefined;
          patch(id, {
            running: false,
            cancelling: false,
            error: {
              ...err,
              docOffset,
              cancelled: !notStopped(err.code) && (current()?.cancelling || err.code === "CANCELLED" || err.code === "BACKUP_NOT_RUN"),
              saysStopped: err.code === "CANCELLED",
            },
            results,
            activeResult: results.length,
            lastRun: null,
          });
          return;
        }
        if (current()?.cancelling && i < statements.length - 1) {
          patch(id, {
            running: false,
            cancelling: false,
            error: { kind: "query", message: tr("tabs.stoppedRemainingStatementsDidntRun", { statementsCount: statements.length - i - 1 }), cancelled: true, saysStopped: true },
            results,
            activeResult: results.length,
            lastRun: null,
          });
          return;
        }
      }
      patch(id, {
        running: false,
        cancelling: false,
        results,
        activeResult: Math.max(0, results.findIndex((r) => r.result.kind === "documents")),
        lastRun: { statements: statements.length, elapsedMs: elapsed },
      });
      const db = current()?.database;
      if (refresh && db) void useConnections.getState().refresh(tab.connId, db);
    },

    loadMoreMongo: async (id, max) => {
      const tab = find(id);
      if (!tab || tab.kind !== "mongo" || tab.loadingMore === true || !tab.sessionId) return;
      const last = tab.results[tab.results.length - 1];
      if (!last?.result.hasMore) return;
      if (!max) patch(id, { loadingMore: true });
      try {
        const more = await api.mongoFetchMore(tab.sessionId, max);
        const cur = find(id) as MongoTab | undefined;
        if (!cur) return;
        const results = cur.results.slice();
        const target = results[results.length - 1];
        results[results.length - 1] = {
          ...target,
          result: { ...target.result, docs: target.result.docs.concat(more.docs), hasMore: more.hasMore, elapsedMs: more.elapsedMs },
        };
        patch(id, { results, ...(max ? {} : { loadingMore: false }) });
      } catch (e) {
        const cur = find(id) as MongoTab | undefined;
        patch(id, { loadingMore: false, error: toDbError(e), activeResult: cur?.results.length ?? 0 });
      }
    },
  };
});

/** A result whose session moved on to the next statement: no more "load more". */
function capped(r: QueryResult): QueryResult {
  if (!r.hasMore) return r;
  return { ...r, hasMore: false, capped: true, message: tr("tabs.onlyFirstRowsShown", { rowsCount: r.rows.length }) };
}

/** Result sets that came before the error, taken out of it: an error goes on to places (the AI,
 *  the history) where rows have no business. */
export function takePartial(e: DbError): { err: DbError; partial: QueryResult[] } {
  const { results, ...data } = e.data ?? {};
  return Array.isArray(results) ? { err: { ...e, data }, partial: results as QueryResult[] } : { err: e, partial: [] };
}

/** Result shown after a run: the first with rows, otherwise the last. */
function defaultResult(results: QueryResult[]): number {
  const i = results.findIndex((r) => r.isQuery);
  return i >= 0 ? i : Math.max(0, results.length - 1);
}

/** Database of the tree node selected in `connId` (for new query tabs). */
function selectedDatabase(connId: string): string | null {
  const sel = useConnections.getState().selected?.split("\u001f");
  if (!sel || sel[1] !== connId || sel.length < 3) return null;
  return sel[2] || null;
}

/** `SELECT * FROM <table> LIMIT 100;` in the connection's dialect. */
export function selectStarSql(kind: string, table: TableRef): string {
  const q = (s: string) => quoteIdent(s, kind === "mysql" ? "mysql" : "ansi");
  const simple = /^[a-z_][a-z0-9_]*$/;
  const part = (s: string) => (simple.test(s) ? s : q(s));
  const name = table.schema ? `${part(table.schema)}.${part(table.name)}` : part(table.name);
  return `SELECT * FROM ${name} LIMIT 100;`;
}

/** `db.<collection>.find({})`, with `getCollection("…")` for names that need quoting. */
export function mongoFindText(collection: string, q?: { filter: string; sort: string; projection: string }): string {
  const simple = /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(collection);
  const coll = simple ? `db.${collection}` : `db.getCollection(${JSON.stringify(collection)})`;
  if (!q) return `${coll}.find({})`;
  const proj = q.projection.trim() ? `, ${q.projection.trim()}` : "";
  const sort = q.sort.trim() ? `.sort(${q.sort.trim()})` : "";
  return `${coll}.find(${q.filter.trim() || "{}"}${proj})${sort}`;
}

// Disconnecting, deleting or reconnecting a connection drops its sessions: save or discard
// grid changes and end their transactions first (or let the user keep the connection).
setDisconnectGuard(
  async (connId, action) =>
    (await useTabs.getState().resolveUnsaved((t) => t.connId === connId, action)) &&
    useTabs.getState().resolveOpenTx((t) => t.connId === connId, action),
);

// The backend asks before quitting (Dock menu, logout) while any table has unsaved changes.
let unsavedTotal = 0;
/** Tells the backend how many unsaved changes there are (call after designer edits too). */
export function reportUnsaved() {
  let n = 0;
  for (const t of useTabs.getState().tabs) n += unsavedCount(t);
  if (n !== unsavedTotal) {
    unsavedTotal = n;
    void api.setUnsavedEdits(n).catch(() => {});
  }
}
useTabs.subscribe(reportUnsaved);

// ---- 1.17.0: tabs kept for the next start ------------------------------------------------

/** Tabs that open without a connection of their own (`connId` may be ""). */
const NO_CONN_KINDS = new Set(["schemaDiff", "dataDiff", "snapshots", "schedules", "agentActivity"]);

/** Restored tabs that show their editor and kept text at once, dormant or not. */
const RESTORED_EDITORS = new Set(["query", "mongo", "redisConsole"]);

/** What the tab shows in place of its view (RestoredTab.tsx `DormantView`): a restored tab not
 *  opened yet (selected at start, or after the tab next to it closed), and always a Redis key tab
 *  whose key name wasn't kept, however it was selected: its view would read the key "" and say
 *  that key no longer exists. */
export function showsDormant(t: Tab): boolean {
  if (t.kind === "redisKey" && t.keyNotKept) return true;
  return t.dormant === true && !RESTORED_EDITORS.has(t.kind);
}

/** Which saved entry each restored tab came from (to find the one that was shown). */
const restoredFrom = new Map<SavedTab, Tab>();

const str = (v: unknown): string | null => (typeof v === "string" ? v : null);
const base = (s: SavedTab) => ({
  id: uid(),
  connId: s.connId,
  sessionId: null,
  error: null,
  from: s.from ?? null,
  dormant: true,
});
/** The title as kept: the app's own (re-translated) or the table's / collection's name. */
const keptTitle = (s: SavedTab, fallback: string) =>
  s.titleKey && typeof s.titleKey.key === "string"
    ? { title: retitled(s.titleKey as TitleKey), titleKey: s.titleKey as TitleKey }
    : { title: str(s.title) ?? fallback };

/** Text typed in a restored tab whose text wasn't kept: the line saying so is over (until 1.18.0
 *  it stayed above the new text). */
export function hasTextAgain(t: Tab | undefined, text: string): { restored?: RestoredNote } {
  if (!t?.restored?.notSaved || !text.trim()) return {};
  return { restored: t.restored.txLost ? { txLost: true } : undefined };
}

/** A tab as kept for the next start, `null` for one that isn't kept. */
export function savedTab(t: Tab): SavedTab | null {
  const dbKind = useConnections.getState().getConfig(t.connId)?.kind;
  const common = { kind: t.kind, connId: t.connId, title: t.titleKey ? undefined : t.title, titleKey: t.titleKey, from: t.from ?? null };
  // A note about text that didn't come back stays until the tab has text again. A tab not
  // shown since it came back keeps the cursor and console line it came back with (its editor
  // never told them).
  const notSaved = t.restored?.notSaved;
  switch (t.kind) {
    case "query":
      return { ...common, dbKind, database: t.database, commitMode: t.commitMode, text: t.sql, cursor: cursorOf(t.id) ?? restoredCursors.get(t.id) ?? null, txOpen: txOpen(t), ...(notSaved && !t.sql ? { notSaved } : null) };
    case "mongo":
      return { ...common, dbKind, database: t.database, text: t.text, cursor: cursorOf(t.id) ?? restoredCursors.get(t.id) ?? null, ...(notSaved && !t.text ? { notSaved } : null) };
    case "redisConsole":
      return { ...common, dbKind, db: t.db, text: consoleInputOf(t.id) ?? restoredInputs.get(t.id) ?? "" };
    case "table":
      return { ...common, database: t.table.database, schema: t.table.schema ?? null, name: t.table.name, view: t.notesView ? "notes" : "data", txOpen: txOpen(t) };
    case "design":
      return { ...common, database: t.table.database, schema: t.table.schema ?? null, name: t.isNew ? "" : t.table.name, isNew: t.isNew };
    case "collection":
      return { ...common, database: t.database, collection: t.collection, readOnly: t.readOnly };
    case "redisKey":
      // Not the key's name: the tab comes back as the database's key list.
      return { kind: t.kind, connId: t.connId, db: t.db, from: t.from ?? null };
    case "er":
      return { ...common, database: t.database, schema: t.schema, focus: t.focus };
    case "notes":
      return { ...common, database: t.database };
    case "qa":
      return { ...common, database: t.database };
    case "backup":
      return { ...common, table: t.table };
    case "status":
    case "users":
    case "health":
    case "schemaDiff":
    case "dataDiff":
    case "snapshots":
    case "schedules":
    case "agentActivity":
      return common;
  }
}

/** The tabs to keep now, and which one is shown. */
export function savedTabs(): { active: number | null; tabs: SavedTab[] } {
  const { tabs, activeId } = useTabs.getState();
  const kept: SavedTab[] = [];
  let active: number | null = null;
  for (const t of tabs) {
    const s = savedTab(t);
    if (!s) continue;
    if (t.id === activeId) active = kept.length;
    kept.push(s);
  }
  return { active, tabs: kept };
}

/** A kept tab made again, dormant; `null` when what it needs is missing. */
function restoredTab(s: SavedTab, crashed: boolean): Tab | null {
  const cfg = useConnections.getState().getConfig(s.connId);
  const restored: RestoredNote | undefined =
    s.notSaved || (crashed && s.txOpen) ? { ...(s.notSaved ? { notSaved: s.notSaved } : null), ...(crashed && s.txOpen ? { txLost: true } : null) } : undefined;
  const busy = { busy: false, status: null };
  let t: Tab | null = null;
  switch (s.kind) {
    case "query":
      t = {
        ...base(s),
        kind: "query",
        ...keptTitle(s, tr("tabs.query", { queryCounter: ++queryCounter })),
        database: str(s.database),
        sql: str(s.text) ?? "",
        commitMode: s.commitMode === "manual" || s.commitMode === "auto" ? s.commitMode : defaultCommitMode(cfg),
        tx: null,
        txBusy: false,
        txNotice: null,
        pending: null,
        running: false,
        cancelling: false,
        loadingMore: false,
        results: [],
        activeResult: 0,
        lastRun: null,
        explain: null,
        showPlan: false,
        resultEdits: [],
        saving: false,
        saveError: null,
        saved: null,
        restored,
      };
      break;
    case "mongo":
      t = {
        ...base(s),
        kind: "mongo",
        ...keptTitle(s, tr("tabs.query", { queryCounter: ++queryCounter })),
        database: str(s.database),
        text: str(s.text) ?? "",
        running: false,
        cancelling: false,
        loadingMore: false,
        results: [],
        activeResult: 0,
        lastRun: null,
        view: "table",
        explain: null,
        showPlan: false,
        unsaved: 0,
        restored,
      };
      break;
    case "redisConsole":
      t = { ...base(s), kind: "redisConsole", ...keptTitle(s, tr("tabs.console", { consoleCounter: ++consoleCounter })), db: Number(s.db) || 0, ...busy, restored };
      if (str(s.text)) restoredInputs.set(t.id, str(s.text)!);
      break;
    case "table": {
      const name = str(s.name);
      if (!name || str(s.database) === null) return null;
      t = {
        ...base(s),
        kind: "table",
        title: name,
        table: { database: str(s.database)!, schema: str(s.schema), name },
        notesView: s.view === "notes",
        sort: null,
        filter: "",
        page: 0,
        pageSize: 500,
        loading: false,
        result: null,
        totalRows: null,
        meta: null,
        metaError: null,
        commitMode: defaultCommitMode(cfg),
        tx: null,
        txBusy: false,
        txNotice: null,
        edits: NO_EDITS,
        undo: [],
        redo: [],
        saving: false,
        saveError: null,
        saved: null,
        restored,
      };
      break;
    }
    case "design": {
      if (str(s.database) === null) return null;
      const isNew = s.isNew === true;
      const name = str(s.name) ?? "";
      if (!isNew && !name) return null;
      t = { ...base(s), kind: "design", ...(isNew ? i18nTitle("layout.newTable") : { title: name }), table: { database: str(s.database)!, schema: str(s.schema), name: isNew ? "" : name }, isNew, unsaved: 0 };
      break;
    }
    case "collection":
      if (!str(s.database) || !str(s.collection)) return null;
      t = { ...base(s), kind: "collection", title: str(s.collection)!, database: str(s.database)!, collection: str(s.collection)!, readOnly: s.readOnly === true, unsaved: 0, ...busy };
      break;
    case "redisKey": {
      const db = Number(s.db) || 0;
      t = { ...base(s), kind: "redisKey", title: dbName(db), db, key: "", keyNotKept: true, ...busy };
      break;
    }
    case "er":
      if (!str(s.database)) return null;
      t = { ...base(s), kind: "er", ...keptTitle(s, str(s.database)!), database: str(s.database)!, schema: str(s.schema), focus: str(s.focus), ...busy };
      break;
    case "notes":
      if (!str(s.database)) return null;
      t = { ...base(s), kind: "notes", ...keptTitle(s, str(s.database)!), database: str(s.database)!, focus: null, focusNonce: 0, ...busy };
      break;
    case "qa":
      t = { ...base(s), kind: "qa", ...keptTitle(s, ""), database: str(s.database), prefill: null, prefillNonce: 0, ...busy };
      break;
    case "backup":
      t = { ...base(s), kind: "backup", ...keptTitle(s, ""), table: s.table && typeof s.table.name === "string" ? s.table : null, focus: null, focusNonce: 0, ...busy };
      break;
    case "status":
    case "health":
    case "snapshots":
    case "agentActivity":
      t = { ...base(s), kind: s.kind, ...keptTitle(s, ""), ...busy };
      break;
    case "users":
      t = { ...base(s), kind: "users", ...keptTitle(s, ""), unsaved: 0, ...busy };
      break;
    case "schedules":
      t = { ...base(s), kind: "schedules", ...keptTitle(s, ""), focus: null, focusNonce: 0, ...busy };
      break;
    case "schemaDiff":
      t = { ...base(s), kind: "schemaDiff", ...keptTitle(s, ""), preset: null, presetNonce: 0, presetForced: false, ...busy };
      break;
    case "dataDiff":
      t = { ...base(s), kind: "dataDiff", ...keptTitle(s, ""), preset: null, presetNonce: 0, presetForced: false, ...busy };
      break;
    default:
      return null;
  }
  if (t && s.cursor && typeof s.cursor.anchor === "number" && typeof s.cursor.head === "number") restoredCursors.set(t.id, s.cursor);
  if (t) restoredFrom.set(s, t);
  return t;
}

/** Where a restored editor puts its cursor, and the Redis console's line, when it mounts. */
export const restoredCursors = new Map<string, { anchor: number; head: number }>();
export const restoredInputs = new Map<string, string>();
