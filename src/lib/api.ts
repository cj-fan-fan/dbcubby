// Typed wrappers around the Tauri commands in src-tauri/src/commands.
import { invoke } from "@/lib/invoke";
import { askBackupDecision, notRunError } from "@/stores/backupAsk";
import type {
  AppInfo,
  CollectionInfo,
  ColumnInfo,
  ColumnOrigin,
  GroupsOutcome,
  ResultEditInfo,
  SaveGroup,
  CommandCheck,
  CommandReply,
  CompletionTable,
  ConnectInfo,
  ConnectionConfig,
  ConnExportSummary,
  DbError,
  ImportChoice,
  ImportPreview,
  ImportReport,
  MissingFile,
  DocChange,
  DocPage,
  DocSaveOutcome,
  ExecuteOutcome,
  Favorite,
  HistoryEntry,
  HistoryQuery,
  KnownHostsFile,
  SettingsInfo,
  AppSettings,
  CellHex,
  CellValue,
  Change,
  PreviewStatement,
  SaveOutcome,
  TableMeta,
  TxEndOutcome,
  TxInfo,
  DocResult,
  FindRequest,
  KeyInfo,
  KeyPage,
  KvBytes,
  KvDatabase,
  QueryResult,
  AgentStatus,
  ReadRequest,
  RedisNode,
  ScanRequest,
  SecretInput,
  SortSpec,
  SshConfigHosts,
  StatementCheck,
  TableInfo,
  TableLink,
  TableRef,
  TestReport,
  TunnelEvent,
  ValuePage,
  WriteOp,
  LabelCandidate,
  LabelsOut,
  NoviceView,
  TableDisplay,
  UiMode,
} from "./types";
import { type Place, placeChanged, type Seen } from "./place";
import type { QueryParam } from "./sqlParams";
import type { ExplainMode, ExplainOutcome, Plan } from "./explain";
import type { ErLayoutSaved, ErModel, VirtualRelation, VirtualSet } from "./er";
import type {
  Catalog,
  CheckResult,
  DesignLoad,
  DesignPlan,
  DesignSaved,
  OpPlan,
  PlanRequest,
  TableOp,
} from "./design";

/** Default row cap for one execute / "load more" request. */
export const DEFAULT_MAX_ROWS = 1000;

export function toDbError(e: unknown): DbError {
  if (e && typeof e === "object" && "message" in e && "kind" in e) return e as DbError;
  if (e instanceof Error) return { kind: "internal", message: e.message };
  return { kind: "internal", message: String(e) };
}

/** A command's error, as every wrapper throws it. */
export function commandError(e: unknown): DbError {
  const err = toDbError(e);
  if (err.code === "CONNECTION_CHANGED") placeChanged();
  return err;
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw commandError(e);
  }
}

/** The automatic backup before a change (1.12.0); `null` = as planned. `acceptLost` (2.0.0): run
 *  although what a dropped database holds that no backup can hold is lost. */
export type BackupChoice = "auto" | "rowsOnly" | "skip" | "acceptLost";

/**
 * Runs a change that the backend backs up first (1.12.0). When the backend stops it because the
 * backup needs a decision (tables can't be told, too big) or failed, asks with the lazily loaded
 * dialog and runs it once more with the choice; cancelling throws a "not run" error. When the
 * change was undone because it also changed tables the backup didn't have (BACKUP_NOT_COVERED),
 * asks whether to back those up too and run it again (`cover`, only `execute` takes it).
 */
export async function backed<T>(fn: (backup: BackupChoice | null, cover: string[] | null) => Promise<T>): Promise<T> {
  let choice: BackupChoice | null = null;
  let cover: string[] = [];
  for (;;) {
    try {
      return await fn(choice, cover.length > 0 ? cover : null);
    } catch (e) {
      const err = toDbError(e);
      if (err.code === "BACKUP_NOT_COVERED") {
        const more = Array.isArray(err.data?.tables) ? (err.data.tables as unknown[]).filter((t): t is string => typeof t === "string") : [];
        if (more.length === 0 || more.every((t) => cover.includes(t))) throw err;
        if (!(await askBackupDecision(err))) throw notRunError(err);
        cover = [...new Set([...cover, ...more])];
        continue;
      }
      // A choice made and refused isn't asked about again; a backup that failed with it is, and so
      // is what is left to decide after "run anyway" (over the limit, size unknown): once.
      const lostAgain = (err.data?.backupPlan as { notBackedUp?: unknown[] } | undefined)?.notBackedUp?.length;
      const after = choice === "acceptLost" && !lostAgain;
      if (err.code !== "BACKUP_FAILED" && (err.code !== "BACKUP_DECISION" || (choice !== null && !after))) throw err;
      const picked = await askBackupDecision(err);
      if (!picked) throw notRunError(err);
      if (picked === "rollback") throw notRunError(err, true);
      // 1.15.0: 「再试一次」 (the table was busy) runs it again as before, and asks again for as
      // long as it stays busy: never the raw error.
      if (picked !== "retry") choice = picked;
    }
  }
}

export const api = {
  appInfo: () => call<AppInfo>("app_info"),

  // 新手界面 (1.15.0)
  noviceSet: (args: { mode?: UiMode; answered?: boolean; glossary?: boolean; plainInFull?: boolean; confirmSummaryInFull?: boolean }) =>
    call<NoviceView>("novice_set", { args }),
  noviceSetFkLabels: (connId: string, on: boolean | null) => call<NoviceView>("novice_set_fk_labels", { connId, on }),
  noviceSetPlainValues: (connId: string, on: boolean | null) => call<NoviceView>("novice_set_plain_values", { connId, on }),
  noviceSample: () => call<ConnectionConfig>("novice_sample"),
  displayGet: (connId: string, database: string) => call<TableDisplay[]>("display_get", { connId, database }),
  displaySetTable: (connId: string, database: string, entry: TableDisplay) =>
    call<TableDisplay[]>("display_set_table", { connId, database, entry }),
  fkLabels: (connId: string, database: string, requests: { schema: string | null; table: string; keyColumn: string; values: string[] }[]) =>
    call<LabelsOut[]>("fk_labels", { connId, database, requests }),
  fkLabelCandidates: (connId: string, database: string, schema: string | null, table: string) =>
    call<LabelCandidate[]>("fk_label_candidates", { connId, database, schema, table }),

  listConnections: () => call<ConnectionConfig[]>("list_connections"),
  /** Where every connection leads now, by id. */
  connectionPlaces: () => call<Record<string, Place>>("connection_places"),
  /** Ids of the connections whose typed password the backend still remembers. */
  typedPasswords: () => call<string[]>("typed_passwords"),
  saveConnection: (config: ConnectionConfig, password?: string | null, secrets?: SecretInput) =>
    call<ConnectionConfig>("save_connection", { config, password: password ?? null, secrets: secrets ?? null }),
  /** `keepNotes`: leave the connection's 库的说明 on disk (asked when it has any). */
  /** `deleteBackups` (1.12.0): its backups go too (otherwise kept as a deleted connection's).
   * Returns what to tell the user when some couldn't be deleted. */
  deleteConnection: (id: string, keepNotes = false, deleteBackups = false) =>
    call<string | null>("delete_connection", { id, keepNotes, deleteBackups }),
  /** Step-by-step test; failures are in the report, not thrown (only invalid input throws). */
  testConnection: (config: ConnectionConfig, password?: string | null, secrets?: SecretInput) =>
    call<TestReport>("test_connection", { config, password: password ?? null, secrets: secrets ?? null }),

  // Connection export / import (.dbconn).
  /** `passphrase`: include the stored passwords and encrypt the whole file. */
  connExport: (ids: string[], passphrase: string | null, path: string, virtualRelations = false, notes = false) =>
    call<ConnExportSummary>("conn_export", { request: { ids, passphrase, path, virtualRelations, notes } }),
  /** An encrypted file without `passphrase` fails with code CONN_FILE_NEED_PASSPHRASE. */
  connImportOpen: (path: string, passphrase: string | null) => call<ImportPreview>("conn_import_open", { path, passphrase }),
  connImportApply: (token: string, choices: { index: number; choice: ImportChoice }[]) =>
    call<ImportReport>("conn_import_apply", { token, choices }),
  connImportCancel: (token: string) => call<void>("conn_import_cancel", { token }),
  /** Saved connections whose SQLite / key / certificate files are missing here, by id. */
  connectionMissingFiles: () => call<Record<string, MissingFile[]>>("connection_missing_files"),
  missingFilesOf: (config: ConnectionConfig) => call<MissingFile[]>("missing_files_of", { config }),

  // SSH.
  sshConfigHosts: () => call<SshConfigHosts>("ssh_config_hosts"),
  sshAgentStatus: (host: string | null) => call<AgentStatus>("ssh_agent_status", { host }),
  /** The user confirmed an unknown host key (token from the SSH_HOST_KEY_UNKNOWN error). */
  trustHostKey: (token: string) => call<void>("trust_host_key", { token }),
  tunnelStates: () => call<TunnelEvent[]>("tunnel_states"),
  connect: (id: string, password?: string | null) =>
    call<ConnectInfo>("connect", { id, password: password ?? null }),
  disconnect: (id: string) => call<void>("disconnect", { id }),

  listDatabases: (id: string) => call<string[]>("list_databases", { id }),
  listSchemas: (id: string, database: string) => call<string[]>("list_schemas", { id, database }),
  listTables: (id: string, database: string, schema: string | null) =>
    call<TableInfo[]>("list_tables", { id, database, schema }),
  listColumns: (id: string, table: TableRef) => call<ColumnInfo[]>("list_columns", { id, table }),
  completionSchema: (id: string, database: string) =>
    call<CompletionTable[]>("completion_schema", { id, database }),
  /** Row estimates from table statistics (no COUNT); `null` where unknown. */
  tableRowEstimates: (id: string, database: string, tables: TableRef[]) =>
    call<(number | null)[]>("table_row_estimates", { id, database, tables }),

  /** `edit`: a table tab's session (MySQL then reports matched rows for UPDATE). */
  /** `from`: what the tab shows was read there; refused (CONNECTION_CHANGED) when the connection leads elsewhere. */
  openSession: (id: string, database: string | null, edit = false, from: Seen | null = null) =>
    call<string>("open_session", { id, database, edit, from }),
  closeSession: (sessionId: string) => call<void>("close_session", { sessionId }),
  /**
   * One result per result set (a MySQL procedure can return several), and the session's
   * transaction state afterwards. In manual-commit mode a transaction is opened first when
   * none is. `database` is only recorded in the history. Errors carry `data.tx`.
   * `from`: the place the tab's statements are meant for; elsewhere, the
   * first one fails with PLACE_ASK before anything happened. `run`: where this run's statements before
   * it were executed; it stops (CONNECTION_CHANGED) when the session is elsewhere.
   */
  execute: (
    sessionId: string,
    sql: string,
    from: Seen,
    opts: {
      run?: Seen | null;
      manualCommit?: boolean;
      database?: string | null;
      maxRows?: number;
      /** Placeholder values in bind order; `sql` then has the driver's `$n` / `?`. */
      params?: QueryParam[] | null;
      /** The statement as written (for the history) when `params` are given. */
      source?: string | null;
    } = {},
  ) =>
    backed((backup, cover) =>
      call<ExecuteOutcome>("execute", {
        sessionId,
        sql,
        maxRows: opts.maxRows ?? DEFAULT_MAX_ROWS,
        manualCommit: opts.manualCommit ?? false,
        database: opts.database ?? null,
        params: opts.params ?? null,
        source: opts.source ?? null,
        backup,
        cover,
        from,
        run: opts.run ?? null,
      }),
    ),
  /** COMMIT (`commit`) or ROLLBACK of the session's transaction. */
  txEnd: (sessionId: string, commit: boolean, database?: string | null) =>
    call<TxEndOutcome>("tx_end", { sessionId, commit, database: database ?? null }),
  /** The session's transaction state; with `probe`, also checks the connection is alive. */
  txStatus: (sessionId: string, probe = false) => call<TxInfo>("tx_status", { sessionId, probe }),
  /** Stops the statement running in the session; `false` if nothing was running. */
  cancel: (sessionId: string) => call<boolean>("cancel", { sessionId }),
  fetchMore: (sessionId: string, maxRows = DEFAULT_MAX_ROWS) =>
    call<QueryResult>("fetch_more", { sessionId, maxRows }),
  /** `filter`: a WHERE condition; `rowid`: SQLite rowid name, returned in `rowIds`. */
  fetchPage: (
    sessionId: string,
    request: {
      table: TableRef;
      sort: SortSpec | null;
      offset: number;
      limit: number;
      filter?: string | null;
      rowid?: string | null;
      /** Row key columns: appended to the order so pages are stable. */
      key?: string[];
    },
  ) => call<QueryResult>("fetch_page", { sessionId, request }),
  countRows: (sessionId: string, table: TableRef, filter?: string | null) =>
    call<number>("count_rows", { sessionId, table, filter: filter || null }),

  // Table editing.
  tableMeta: (sessionId: string, table: TableRef) => call<TableMeta>("table_meta", { sessionId, table }),
  /** The statements a save would run, with readable values. */
  tablePreview: (sessionId: string, table: TableRef, changes: Change[]) =>
    call<PreviewStatement[]>("table_preview", { sessionId, table, changes }),
  /**
   * Saves in one transaction; `manualCommit` leaves it open. Errors carry
   * `data: { tx, change, statement, conflict }`.
   */
  tableSave: (sessionId: string, from: Seen, table: TableRef, changes: Change[], manualCommit: boolean) =>
    backed((backup) => call<SaveOutcome>("table_save", { sessionId, table, changes, manualCommit, database: table.database, backup, from })),
  tableCellHex: (sessionId: string, table: TableRef, key: CellValue[], column: string) =>
    call<CellHex>("table_cell_hex", { sessionId, table, key, column }),
  /** What of a query result can be edited; `sql` = the statement (null: from a multi-result statement). */
  resultEditInfo: (sessionId: string, sql: string | null, columns: { name: string; origin?: ColumnOrigin }[]) =>
    call<ResultEditInfo>("result_edit_info", { sessionId, sql, columns }),
  resultPreview: (sessionId: string, groups: SaveGroup[]) =>
    call<PreviewStatement[]>("result_preview", { sessionId, groups }),
  /** Saves query-result edits in one transaction; errors carry `data: { tx, group, change, statement }`. */
  resultSave: (sessionId: string, from: Seen, groups: SaveGroup[], manualCommit: boolean, database: string | null) =>
    backed((backup) => call<GroupsOutcome>("result_save", { sessionId, groups, manualCommit, database, backup, from })),
  resultCellHex: (sessionId: string, table: TableRef, key: CellValue[], column: string) =>
    call<CellHex>("result_cell_hex", { sessionId, table, key, column }),
  /** Forgets the cached table structures of a connection (after refresh or DDL). */
  forgetTableMetas: (connId: string) => call<void>("forget_table_metas", { connId }),
  /** Unsaved table edits over all tabs (quitting asks while there are any). */
  setUnsavedEdits: (count: number) => call<void>("set_unsaved_edits", { count }),

  // Table designer (MySQL, PostgreSQL, SQLite).
  designLoad: (sessionId: string, table: TableRef) => call<DesignLoad>("design_load", { sessionId, table }),
  designCatalog: (sessionId: string, database: string) => call<Catalog>("design_catalog", { sessionId, database }),
  designRefColumns: (sessionId: string, table: TableRef) => call<string[]>("design_ref_columns", { sessionId, table }),
  designPlan: (sessionId: string, request: PlanRequest) => call<DesignPlan>("design_plan", { sessionId, request }),
  designPrecheck: (sessionId: string, request: PlanRequest) =>
    call<CheckResult[]>("design_precheck", { sessionId, request }),
  designApply: (sessionId: string, from: Seen, request: PlanRequest) => backed((backup) => call<DesignSaved>("design_apply", { sessionId, request, backup, from })),
  designDdl: (sessionId: string, table: TableRef) => call<string>("design_ddl", { sessionId, table }),
  tableOpPreview: (connId: string, table: TableRef, op: TableOp) =>
    call<OpPlan>("table_op_preview", { connId, table, op }),
  tableOpRun: (connId: string, from: Seen, table: TableRef, op: TableOp) =>
    backed((backup) => call<{ statements: string[]; elapsedMs: number }>("table_op_run", { connId, table, op, backup, from })),

  // ER diagrams (MySQL, PostgreSQL, SQLite).
  /** Foreign keys and virtual relations of the whole database. */
  erLinks: (connId: string, database: string) => call<TableLink[]>("er_links", { connId, database }),
  erModel: (connId: string, database: string, schema: string | null) =>
    call<ErModel>("er_model", { connId, database, schema }),
  erTableDdl: (connId: string, table: TableRef) => call<string>("er_table_ddl", { connId, table }),
  erLayoutGet: (key: string) => call<ErLayoutSaved | null>("er_layout_get", { key }),
  erLayoutSave: (key: string, layout: ErLayoutSaved) => call<void>("er_layout_save", { key, layout }),
  erLayoutReset: (key: string) => call<void>("er_layout_reset", { key }),
  // Virtual relations: app data only, never written to the database.
  vrelGet: (connId: string, database: string) => call<VirtualSet>("vrel_get", { connId, database }),
  vrelSave: (connId: string, database: string, relation: VirtualRelation) => call<VirtualSet>("vrel_save", { connId, database, relation }),
  vrelDelete: (connId: string, database: string, id: string) => call<VirtualSet>("vrel_delete", { connId, database, id }),
  vrelDismiss: (connId: string, database: string, signatures: string[], dismissed: boolean) =>
    call<VirtualSet>("vrel_dismiss", { connId, database, signatures, dismissed }),
  /** Text (SVG, Mermaid) or base64 bytes (PNG) to the file the user picked. */
  erExportSave: (path: string, data: { text: string } | { base64: string }) =>
    call<void>("er_export_save", { path, text: null, base64: null, ...data }),

  // MongoDB. Documents travel as Extended JSON text.
  mongoListCollections: (id: string, database: string, counts = true) =>
    call<CollectionInfo[]>("mongo_list_collections", { id, database, counts }),
  mongoFind: (sessionId: string, request: FindRequest) => call<DocPage>("mongo_find", { sessionId, request }),
  mongoCount: (sessionId: string, database: string, collection: string, filter: string | null) =>
    call<number>("mongo_count", { sessionId, database, collection, filter }),
  /** Returns the new `_id` as Extended JSON. */
  mongoExecute: (sessionId: string, from: Seen, run: Seen | null, database: string, statement: string, maxDocs = DEFAULT_MAX_ROWS) =>
    backed((backup) => call<DocResult>("mongo_execute", { sessionId, database, statement, maxDocs, backup, from, run })),
  mongoFetchMore: (sessionId: string, maxDocs = DEFAULT_MAX_ROWS) =>
    call<DocResult>("mongo_fetch_more", { sessionId, maxDocs }),
  /** Execution plan of one SQL statement; `analyze` runs it in a transaction rolled back after. */
  explain: (
    sessionId: string,
    from: Seen,
    sql: string,
    mode: ExplainMode,
    opts: { timeoutMs: number | null; allowProdWrite: boolean; database: string | null },
  ) => call<ExplainOutcome>("explain", { sessionId, sql, mode, ...opts, from }),
  mongoExplain: (sessionId: string, from: Seen, database: string, statement: string, mode: ExplainMode, timeoutMs: number | null) =>
    call<Plan>("mongo_explain", { sessionId, database, statement, mode, timeoutMs, from }),
  explainSave: (path: string, text: string) => call<void>("explain_save", { path, text }),
  mongoCheck: (statement: string) => call<StatementCheck>("mongo_check", { statement }),
  /** Commands a save of grid edits runs (mongo-shell text). */
  mongoDocPreview: (collection: string, changes: DocChange[]) =>
    call<PreviewStatement[]>("mongo_doc_preview", { collection, changes }),
  mongoDocSave: (sessionId: string, from: Seen, database: string, collection: string, changes: DocChange[]) =>
    backed((backup) => call<DocSaveOutcome>("mongo_doc_save", { sessionId, database, collection, changes, backup, from })),
  /** Shell / Extended JSON text → the Extended JSON the grid keeps (errors carry the position). */
  mongoNormalize: (text: string, document: boolean) => call<string>("mongo_normalize", { text, document }),

  // Redis.
  redisDatabases: (id: string) => call<KvDatabase[]>("redis_databases", { id }),
  redisScan: (id: string, request: ScanRequest) => call<KeyPage>("redis_scan", { id, request }),
  /** Cluster / sentinel node list (empty for one server). */
  redisNodes: (id: string) => call<RedisNode[]>("redis_nodes", { id }),
  redisKeyInfo: (sessionId: string, db: number, key: KvBytes) =>
    call<KeyInfo>("redis_key_info", { sessionId, db, key }),
  redisRead: (sessionId: string, db: number, key: KvBytes, request: ReadRequest) =>
    call<ValuePage>("redis_read", { sessionId, db, key, request }),
  redisWrite: (sessionId: string, from: Seen, db: number, op: WriteOp) =>
    backed((backup) => call<void>("redis_write", { sessionId, db, op, backup, from })),
  redisCheck: (sessionId: string, line: string) => call<CommandCheck>("redis_check", { sessionId, line }),
  redisCommand: (sessionId: string, from: Seen, db: number, line: string) =>
    backed((backup) => call<CommandReply>("redis_command", { sessionId, db, line, backup, from })),

  // Query history (newest first).
  historyList: (query: HistoryQuery) => call<HistoryEntry[]>("history_list", { query }),
  historyDelete: (id: number) => call<void>("history_delete", { id }),
  historyClear: () => call<void>("history_clear"),

  // Settings.
  settingsGet: () => call<SettingsInfo>("settings_get"),
  settingsSave: (settings: AppSettings) => call<void>("settings_save", { settings }),
  /** Saves the UI language and switches the backend and the native menu; returns the language now used. */
  setLanguage: (pref: "system" | "zh" | "en") => call<"zh" | "en">("set_language", { pref }),

  // Favorites.
  favoritesList: () => call<Favorite[]>("favorites_list"),
  favoriteSave: (favorite: Favorite) => call<Favorite>("favorite_save", { favorite }),
  favoriteDelete: (id: string) => call<void>("favorite_delete", { id }),
  /** Returns how many were written. */
  favoritesExport: (path: string) => call<number>("favorites_export", { path }),
  favoritesImport: (path: string) => call<{ added: number; skipped: number }>("favorites_import", { path }),

  // Trusted SSH hosts.
  knownHostsList: () => call<KnownHostsFile[]>("known_hosts_list"),
  knownHostsRemove: (line: number, fingerprint: string) => call<void>("known_hosts_remove", { line, fingerprint }),

  /** Quits without asking again (after the UI dealt with open transactions). */
  quitApp: () => call<void>("quit_app"),
};

/** Transaction state carried by an `execute` / `tx_end` / `tx_status` error. */
export function errorTx(e: DbError): TxInfo | null {
  const tx = (e.data as { tx?: TxInfo } | undefined)?.tx;
  return tx && typeof tx === "object" && "status" in tx ? tx : null;
}

export function isSessionGone(e: DbError) {
  return e.code === "SESSION_NOT_FOUND";
}

/** The server refused the credentials (not: unreachable, timeout…). */
export function isAuthError(e: DbError): boolean {
  if (e.kind !== "connection") return false;
  const code = e.code ?? "";
  if (code.startsWith("28") || code.startsWith("1045") || code === "18") return true;
  return /password authentication failed|access denied for user|authentication failed|WRONGPASS|NOAUTH|invalid password/i.test(
    e.message,
  );
}
