// Types shared with the Rust backend (src-tauri/src). Field names are camelCase on the wire.
import type { ChartState } from "@/lib/chart/data";
import type { Place } from "@/lib/place";

export type DbKind = "sqlite" | "postgres" | "mysql" | "mongodb" | "redis";
export type Environment = "dev" | "test" | "prod";
/**
 * PostgreSQL sslmode / MySQL ssl-mode (DISABLED … VERIFY_IDENTITY = verify-full).
 * MongoDB / Redis: disable = no TLS, verify-full = TLS, require = TLS without verification.
 */
export type SslMode = "disable" | "prefer" | "require" | "verify-ca" | "verify-full";
export type SshAuth = "password" | "key" | "agent";

/** One SSH server: the tunnel's server or a jump host. */
export interface SshHop {
  host: string;
  /** null = 22 */
  port?: number | null;
  /** "" = the macOS user name. */
  user: string;
  auth: SshAuth;
  keyFile?: string | null;
}

/** SSH tunnel settings; the server's fields are flattened in. Secrets are never here. */
export interface SshConfig extends SshHop {
  enabled: boolean;
  /** Jump hosts in connection order (ProxyJump). */
  jumps?: SshHop[];
  /** `Host` alias from ~/.ssh/config the fields came from (display only). */
  alias?: string | null;
  keepaliveSecs?: number | null;
}

/** Certificate files: paths only. */
export interface TlsFiles {
  caFile?: string | null;
  certFile?: string | null;
  keyFile?: string | null;
}
export type Category = "relational" | "document" | "key_value";

export interface ConnectionConfig {
  id: string;
  name: string;
  kind: DbKind;
  color?: string | null;
  environment: Environment;
  host?: string | null;
  port?: number | null;
  user?: string | null;
  database?: string | null;
  sslMode?: SslMode | null;
  savePassword: boolean;
  /** Show system databases (MySQL: information_schema, mysql, …) in the tree. */
  showSystemDatabases?: boolean;
  filePath?: string | null;
  /** MongoDB connection string; replaces host, port, user and authSource. Never holds the password. */
  uri?: string | null;
  /** MongoDB authentication database; empty = admin. */
  authSource?: string | null;
  /** Redis: separator that groups keys into folders in the tree; empty = ":". */
  keySeparator?: string | null;
  ssh?: SshConfig | null;
  tls?: TlsFiles | null;
  /** null = 10 s */
  connectTimeoutSecs?: number | null;
  /** New query tabs start in manual-commit mode. null = only on production connections. */
  manualCommit?: boolean | null;
  /** PostgreSQL behind a transaction-mode pooler; null = decided by the address (1.11.0). */
  transactionPool?: boolean | null;
  /** Redis cluster or sentinel; null = one server (host / port). */
  redis?: RedisTopology | null;
}

export type RedisMode = "cluster" | "sentinel";

export interface RedisTopology {
  mode: RedisMode;
  /** `host:port` of seed nodes (cluster) or of the sentinels. */
  nodes: string[];
  /** Sentinel: the name after `sentinel monitor`. */
  masterName?: string | null;
}

/**
 * SSH / TLS secrets typed in the dialog. Per field: undefined/null = keep what is stored,
 * "" = remove, text = new value.
 */
export interface SecretInput {
  ssh?: string | null;
  jumps?: (string | null)[];
  tlsPassphrase?: string | null;
  /** Redis sentinel: the sentinels' own password. */
  sentinel?: string | null;
}

export type StageKey = "ssh_connect" | "ssh_auth" | "tunnel" | "db_connect" | "db_auth";

export interface Stage {
  key: StageKey;
  label: string;
  status: "ok" | "failed" | "skipped";
  elapsedMs: number | null;
  detail: string | null;
}

/** Result of "test connection", step by step. */
export interface TestReport {
  ok: boolean;
  stages: Stage[];
  serverVersion: string | null;
  elapsedMs: number;
  error: DbError | null;
}

export interface ResolvedHop {
  name: string;
  host: string;
  port: number;
  user: string | null;
  identityFile: string | null;
}

/** A `Host` alias of ~/.ssh/config, resolved. */
export interface SshHostEntry {
  alias: string;
  host: string;
  port: number;
  user: string | null;
  identityFile: string | null;
  identityAgent: string | null;
  jumps: ResolvedHop[];
  proxyJump: string | null;
  proxyCommand: string | null;
  keepaliveSecs: number | null;
  userKnownHosts: string[];
}

export interface SshConfigHosts {
  path: string;
  exists: boolean;
  hosts: SshHostEntry[];
}

export interface AgentStatus {
  available: boolean;
  socket: string | null;
  source: "env" | "launchctl" | "ssh_config" | "windows_pipe" | null;
  keys: number | null;
  message: string;
  hint: string | null;
}

export type TunnelState = "up" | "reconnecting" | "down" | "closed";

export interface TunnelEvent {
  connId: string;
  state: TunnelState;
  message: string | null;
  /** `127.0.0.1:52344 → me@bastion → me@db-gw → db:5432` */
  chain: string;
  localPort: number;
}

/** `data` of an SSH_HOST_KEY_UNKNOWN error. */
export interface UnknownHostKey {
  host: string;
  port: number;
  keyType: string;
  fingerprint: string;
  token: string;
  otherKnownTypes: string[];
  appKnownHosts: string;
}

/** `data` of an SSH_HOST_KEY_CHANGED error (also a revoked key: `revoked`, no recorded print). */
export interface ChangedHostKey {
  host: string;
  port: number;
  keyType: string;
  fingerprint: string;
  recordedFingerprint?: string;
  revoked?: boolean;
  file: string;
  line: number;
  /** The record is in DBCubby's own known_hosts (removable in settings). */
  appFile?: boolean;
}

export interface DriverInfo {
  kind: DbKind;
  name: string;
  category: Category;
  implemented: boolean;
  defaultPort: number | null;
  /** Hidden in the tree unless the profile shows system databases. */
  systemDatabases: string[];
}

export interface AppInfo {
  name: string;
  version: string;
  /** "abc1234 · 2026-12-10": the last commit that changed the app. */
  build: string;
  identifier: string;
  drivers: DriverInfo[];
  /** Started in the background by an AI agent: the window stays hidden. */
  startHidden: boolean;
  /** 新手界面 (1.15.0). */
  novice?: NoviceView | null;
}

// ---- 新手界面 (1.15.0) -----------------------------------------------------------------

export type UiMode = "simple" | "full";

export interface NoviceView {
  mode: UiMode | "unknown";
  ask: boolean;
  glossary: boolean;
  plainInFull: boolean;
  confirmSummaryInFull: boolean;
  fkLabels: Record<string, boolean>;
  /** Per connection: values in plain words (missing: on in simple mode, off in full mode). */
  plainValues?: Record<string, boolean>;
  sampleConn: string | null;
}

/** A column's display rule (notes/<id>.display.json). Display only. */
export type DisplayRule =
  /** `currency`: an ISO 4217 code (`CNY`, `USD`), formatted for the interface language.
   *  `symbol`: how the first 1.15.0 builds stored it (read, never written). */
  | { kind: "money"; divisor: number; currency?: string | null; symbol?: string | null }
  | { kind: "epoch"; unit: "s" | "ms" | "us" }
  | { kind: "unknown" };

export interface TableDisplay {
  schema?: string | null;
  table: string;
  labelColumn?: string | null;
  columns?: Record<string, DisplayRule>;
}

export interface LabelsOut {
  schema: string | null;
  table: string;
  keyColumn: string;
  labelColumn: string | null;
  labels: Record<string, string>;
  status: "ok" | "off" | "noLabelColumn" | "unavailable" | "denied";
}

export interface LabelCandidate {
  name: string;
  refused: "missing" | "notText" | "sensitive" | "isKey" | null;
}

/**
 * One value. Scalars are strings (BIGINT / NUMERIC keep full precision), NULL is `null`
 * (distinct from `""`), binary is a hex preview plus total length.
 */
export type Cell = null | string | { blob: { len: number; hex: string } };

export type ValueKind = "number" | "text" | "bool" | "temporal" | "json" | "binary" | "other";

export interface ColumnMeta {
  name: string;
  typeName: string;
  kind: ValueKind;
  /** Where the column comes from, as the driver reports it (query results). */
  origin?: ColumnOrigin;
}

/** A result column's table and column: names (MySQL, SQLite) or ids (PostgreSQL). */
export interface ColumnOrigin {
  database?: string;
  table?: string;
  column?: string;
  /** MySQL: the table's alias in the query. */
  alias?: string;
  tableOid?: number;
  attnum?: number;
}

export interface QueryResult {
  columns: ColumnMeta[];
  rows: Cell[][];
  hasMore: boolean;
  rowsAffected: number | null;
  isQuery: boolean;
  elapsedMs: number;
  message?: string;
  /** Only the first rows are here and no more can be loaded (`message` says how many). */
  capped?: boolean;
  /** SQLite tables edited by rowid: each row's rowid (table pages asked with `rowid`). */
  rowIds?: string[];
  /** The statement that produced it (set by the query tab), for "export all rows". */
  sql?: string;
  /** It ran with placeholder values (`sql` has the driver's `$n` / `?`): not exported by re-running. */
  bound?: boolean;
  /** Where it was read (set by the query tab): editable only while the connection leads there. */
  place?: Place;
}

// ---- Table editing (src-tauri/src/edit.rs) ----------------------------------------------

export type EditorKind =
  | "text"
  | "integer"
  | "decimal"
  | "float"
  | "bool"
  | "bit"
  | "date"
  | "time"
  | "dateTime"
  | "dateTimeTz"
  | "json"
  | "enum"
  | "set"
  | "binary";

export interface EditColumn {
  name: string;
  typeName: string;
  editor: EditorKind;
  nullable: boolean;
  /** Default expression as the catalog shows it. */
  default: string | null;
  /** Filled in by the database when an INSERT leaves it out (auto-increment, identity…). */
  auto: boolean;
  /** Part of the row key. */
  key: boolean;
  /** Why it cannot be edited; null = editable. */
  readOnly: string | null;
  /** ENUM / SET members. */
  values: string[] | null;
}

export interface RowKey {
  kind: "primary" | "unique" | "rowid";
  name: string | null;
  /** Key columns; for "rowid" the name that selects the rowid. */
  columns: string[];
}

export interface TableMeta {
  kind: "table" | "view" | "materializedView" | "foreignTable" | "virtualTable";
  columns: EditColumn[];
  key: RowKey | null;
  readOnly: { code: string; message: string; hint: string | null } | null;
}

export type EditValue = { kind: "text"; value: string } | { kind: "null" } | { kind: "default" };

export interface CellValue {
  column: string;
  value: Cell;
}

export type Change =
  | { op: "update"; key: CellValue[]; old: CellValue[]; set: { column: string; value: EditValue }[] }
  | { op: "insert"; set: { column: string; value: EditValue }[] }
  | { op: "delete"; key: CellValue[] };

export interface PreviewStatement {
  /** With the values written out. */
  sql: string;
  op: "update" | "insert" | "delete";
  /** Index of the change it comes from. */
  change: number;
  /** Index of the table's group (query results save several tables at once). */
  group: number;
}

export interface SavedRow {
  change: number;
  /** The row as stored now, in the table's column order. */
  row: Cell[];
  rowId: string | null;
}

export interface SaveOutcome {
  tx: TxInfo;
  committed: boolean;
  statements: number;
  rows: SavedRow[];
  elapsedMs: number;
}

/** Why something of a query result cannot be edited. */
export interface EditReason {
  /** A few words for the toolbar. */
  short: string;
  message: string;
  hint: string | null;
}

/** One use of a table in a query result. */
export interface EditSource {
  table: TableRef;
  alias?: string | null;
  meta: TableMeta | null;
  /** Result column holding each key column (`meta.key.columns` order); empty when incomplete. */
  key: number[];
  readOnly: EditReason | null;
  /** The result's columns surely come from this table (not a view, not used twice, …):
   *  only then do its foreign keys lead somewhere. */
  certain: boolean;
}

export interface ColumnEdit {
  source: number | null;
  column: string | null;
  readOnly: string | null;
}

/** What of a query result can be edited (`result_edit_info`). */
export interface ResultEditInfo {
  sources: EditSource[];
  columns: ColumnEdit[];
  /** Rows can be added and deleted. */
  rows: boolean;
  readOnly: string | null;
}

/** The changes to one table of a query result. */
export interface SaveGroup {
  table: TableRef;
  key: string[];
  changes: Change[];
}

export interface GroupsOutcome {
  tx: TxInfo;
  committed: boolean;
  statements: number;
  /** Rows read back, per group. */
  rows: SavedRow[][];
  elapsedMs: number;
}

export interface CellHex {
  null: boolean;
  len: number;
  hex: string;
}

export type ErrorKind = "connection" | "query" | "config" | "unsupported" | "keychain" | "internal";

export interface DbError {
  kind: ErrorKind;
  message: string;
  detail?: string;
  hint?: string;
  code?: string;
  /** 1-based character position inside the statement. */
  position?: number;
  /** Structured details, e.g. the host key to confirm (SSH_HOST_KEY_UNKNOWN); PostgreSQL errors
   *  carry the server's CONTEXT as `context`. */
  data?: Record<string, unknown>;
}

export interface TableRef {
  database: string;
  schema?: string | null;
  name: string;
}

export interface TableInfo {
  name: string;
  kind: "table" | "view" | "collection" | "timeseries";
  /** MongoDB: estimated document count (collections only). */
  count?: number | null;
}

export interface ColumnInfo {
  name: string;
  typeName: string;
  nullable: boolean;
  primaryKey: boolean;
  defaultValue: string | null;
}

/** A foreign key or an ER diagram virtual relation: `from` references `to`. */
export interface TableLink {
  from: { schema: string | null; name: string };
  fromColumns: string[];
  to: { schema: string | null; name: string };
  toColumns: string[];
  virtual: boolean;
  /** Constraint name, or the virtual relation's note. */
  name: string;
}

export interface CompletionTable {
  schema: string | null;
  name: string;
  columns: string[];
}

export interface SortSpec {
  column: string;
  descending: boolean;
}


export interface ConnectInfo {
  serverVersion: string;
  databases: string[];
}

// ---- MongoDB -------------------------------------------------------------------------

export interface CollectionInfo {
  name: string;
  kind: "collection" | "timeseries" | "view";
  count?: number | null;
}

/** Filter / sort / projection are shell-syntax or Extended JSON text; empty = none. */
export interface FindRequest {
  database: string;
  collection: string;
  filter?: string | null;
  sort?: string | null;
  projection?: string | null;
  skip: number;
  limit: number;
}

/** Documents are Extended JSON (relaxed; Int64 kept as `{"$numberLong": …}`), one string each. */
export interface DocPage {
  docs: string[];
  hasMore: boolean;
  elapsedMs: number;
  /** Why the documents cannot be edited in place (a computed projection). */
  readOnly?: string;
}

/** The collection a query result's documents are stored in as shown. */
export interface DocSource {
  database: string;
  collection: string;
}

/** One pending document change; documents are Extended JSON text. */
export type DocChange =
  | { op: "update"; original: string; edited: string; force?: boolean }
  | { op: "insert"; doc: string }
  | { op: "delete"; original: string };

export interface DocApplied {
  change: number;
  op: "update" | "insert" | "delete";
  /** The document read back after the save (updates, inserts). */
  doc: string | null;
}

export interface DocSaveOutcome {
  applied: DocApplied[];
  statements: number;
  elapsedMs: number;
}

export interface DocResult {
  kind: "documents" | "value" | "write" | "message";
  docs: string[];
  hasMore: boolean;
  message?: string;
  /** Only the first documents are here and no more can be loaded. */
  capped?: boolean;
  /** Set by `use <db>`: the database the tab should switch to. */
  database?: string;
  elapsedMs: number;
  /** Documents stored as shown in this collection: they can be edited. */
  source?: DocSource;
  /** Why the documents cannot be edited. */
  readOnly?: string;
  /** Where the statement ran. */
  place?: Place;
}

export interface StatementCheck {
  method: string;
  write: boolean;
  dangerous: boolean;
  /** Why it is dangerous (empty filter, dropping a collection / database). */
  reason?: string | null;
  collection?: string | null;
}

// ---- Redis ---------------------------------------------------------------------------

/** A key, field or value: text when it is UTF-8, otherwise hex. */
export type KvBytes = string | { hex: string };

export interface KvDatabase {
  index: number;
  keys: number;
  expires: number;
}

export interface ScanRequest {
  db: number;
  pattern?: string | null;
  cursor?: string | null;
  count: number;
}

export interface ScannedKey {
  key: KvBytes;
  keyType: string;
  /** Cluster: hash slot and the master that holds the key. */
  slot?: number;
  node?: string;
}

export interface KeyPage {
  keys: ScannedKey[];
  /** "0" = the scan is complete. */
  cursor: string;
}

export interface KeyInfo {
  key: KvBytes;
  /** "none" when the key does not exist. */
  keyType: string;
  /** Seconds; -1 = no expiry, -2 = missing. */
  ttl: number;
  memory?: number | null;
  encoding?: string | null;
  /** Elements (hash fields, list items…) or string length in bytes. */
  length?: number | null;
  slot?: number;
  node?: string;
}

export type ReadRequest =
  | { type: "string"; maxBytes?: number }
  | { type: "hash" | "set"; cursor?: string | null; count: number; pattern?: string | null }
  | { type: "zset" | "list"; offset: number; count: number }
  | { type: "stream"; after?: string | null; count: number };

export interface FieldValue {
  field: KvBytes;
  value: KvBytes;
}

export type ValuePage =
  | { type: "string"; value: KvBytes; total: number; truncated: boolean }
  | { type: "hash"; entries: FieldValue[]; cursor: string }
  | { type: "set"; members: KvBytes[]; cursor: string }
  | { type: "zset"; members: { member: KvBytes; score: string }[]; offset: number }
  | { type: "list"; items: KvBytes[]; offset: number }
  | { type: "stream"; entries: { id: string; fields: FieldValue[] }[]; next?: string | null };

export type NewValue =
  | { type: "string"; value: KvBytes }
  | { type: "hash"; field: KvBytes; value: KvBytes }
  | { type: "list"; value: KvBytes }
  | { type: "set"; member: KvBytes }
  | { type: "zset"; member: KvBytes; score: string }
  | { type: "stream"; field: KvBytes; value: KvBytes };

export type WriteOp =
  | { op: "setString"; key: KvBytes; value: KvBytes; keepTtl: boolean }
  /** `seconds: null` removes the expiry (PERSIST). */
  | { op: "expire"; key: KvBytes; seconds: number | null }
  | { op: "rename"; key: KvBytes; newKey: KvBytes }
  | { op: "delete"; keys: KvBytes[] }
  | { op: "hashSet"; key: KvBytes; field: KvBytes; value: KvBytes; oldField?: KvBytes | null }
  | { op: "hashDelete"; key: KvBytes; fields: KvBytes[] }
  | { op: "listSet"; key: KvBytes; index: number; value: KvBytes }
  | { op: "listPush"; key: KvBytes; values: KvBytes[]; head: boolean }
  | { op: "listRemoveAt"; key: KvBytes; index: number }
  | { op: "setAdd"; key: KvBytes; member: KvBytes; oldMember?: KvBytes | null }
  | { op: "setRemove"; key: KvBytes; members: KvBytes[] }
  | { op: "zsetAdd"; key: KvBytes; member: KvBytes; score: string; oldMember?: KvBytes | null }
  | { op: "zsetRemove"; key: KvBytes; members: KvBytes[] }
  | { op: "streamDelete"; key: KvBytes; ids: string[] }
  | { op: "create"; key: KvBytes; value: NewValue; ttl?: number | null };

/** A command reply, by RESP type. Large replies are capped; `omitted` counts what was left out. */
export type Resp =
  | { t: "nil" }
  | { t: "int"; v: string }
  | { t: "str"; v: KvBytes }
  | { t: "status"; v: string }
  | { t: "error"; v: string }
  | { t: "double"; v: string }
  | { t: "bool"; v: boolean }
  | { t: "array" | "set"; items: Resp[]; omitted: number }
  | { t: "map"; entries: [Resp, Resp][]; omitted: number };

export interface CommandReply {
  reply: Resp;
  /** Database selected after the command (SELECT changes it). */
  db: number;
  elapsedMs: number;
  /** Cluster: the node that answered ("全部主节点" for DBSIZE, KEYS…). */
  node?: string | null;
  /** Where the command ran. */
  place?: Place;
}

export interface CommandCheck {
  /** Command name, with the subcommand for containers ("CONFIG SET"). */
  name: string;
  write: boolean;
  dangerous: boolean;
  /** Why it is dangerous (FLUSHDB, DEL of several keys…). */
  reason?: string | null;
}

/** A cluster node, or a sentinel setup's master / replica / sentinel. */
export interface RedisNode {
  id?: string | null;
  role: "master" | "replica" | "sentinel" | string;
  address: string;
  master?: string | null;
  slots: [number, number][];
  slotCount: number;
  keys?: number | null;
  memory?: number | null;
  link: string;
  flags: string[];
  reachable: boolean;
  error?: string | null;
  /** Sentinel: the master this app writes to. */
  current: boolean;
}

export interface RedisFailover {
  connId: string;
  masterName: string;
  from: string;
  to: string;
}

export type RedisDumpMode = "json" | "dump";

export interface RedisExportRequest {
  db: number;
  keys: KvBytes[];
  pattern?: string | null;
  mode: RedisDumpMode;
  path: string;
}

export interface RedisImportRequest {
  db: number;
  path: string;
  conflict: "skip" | "replace";
}

export interface RedisFileInfo {
  dbClientRedisExport: number;
  mode: RedisDumpMode;
  exportedAtMs?: number | null;
  source?: string | null;
  db?: number | null;
  keys: number;
  bytes: number;
}

// ---- Transactions ------------------------------------------------------------------------

/** What the server reports: no transaction, one open, or one that failed (PostgreSQL). */
export type TxStatus = "idle" | "active" | "failed";

export interface TxInfo {
  status: TxStatus;
  /** Statements run inside the open transaction. */
  statements: number;
  /** Unix ms when it started; null when idle. */
  startedAt: number | null;
  /** The connection broke with the transaction open: it is gone. */
  lost: boolean;
}

export interface ExecuteOutcome {
  /** One per result set (a MySQL procedure can return several). */
  results: QueryResult[];
  tx: TxInfo;
  /** Where it ran. */
  place?: Place;
}

export interface TxEndOutcome {
  tx: TxInfo;
  /** COMMIT of a failed transaction: the server rolled it back. */
  rolledBack: boolean;
  elapsedMs: number;
}

// ---- History, favorites, settings -------------------------------------------------------

export interface HistoryEntry {
  id: number;
  connId: string;
  connName: string;
  kind: DbKind;
  database: string | null;
  statement: string;
  /** Unix ms. */
  executedAt: number;
  elapsedMs: number;
  rows: number | null;
  hasMore: boolean;
  affected: number | null;
  ok: boolean;
  error: string | null;
  /** Execution plans: `EXPLAIN` (estimate) or `ANALYZE` (run and measured). */
  plan: "EXPLAIN" | "ANALYZE" | null;
  /** Placeholder values the statement ran with (the statement itself is kept as written). */
  params?: { name: string; type: string; value: string }[] | null;
}

export interface HistoryQuery {
  search?: string | null;
  connId?: string | null;
  /** Entries older than this id (paging). */
  beforeId?: number | null;
  limit?: number | null;
}

export interface Favorite {
  /** Empty for a new one. */
  id: string;
  name: string;
  folder?: string | null;
  /** null = every connection of this kind. */
  connId?: string | null;
  connName?: string | null;
  kind: DbKind;
  statement: string;
  /** Table / chart view of its result and the chart's settings (1.3.0). */
  chart?: ChartState | null;
  createdAt: number;
  updatedAt: number;
}

export interface AppSettings {
  /** 0 = no limit. */
  historyMaxEntries: number;
  /** 0 = no limit. */
  historyMaxDays: number;
  /** Table editing: show the SQL before every save (always on production connections). */
  previewBeforeSave: boolean;
  /** Save a structure snapshot before a structure sync or a designer save (last 20 per database). */
  autoSnapshot: boolean;
  /** Ask before whole-table / DROP statements on every connection (production always asks). */
  confirmDangerousAll: boolean;
  /** Fill in `:name` / `?` / `$1` placeholders before running. */
  placeholders: boolean;
  /** Scheduled tasks: runs missed while the app was closed or the Mac asleep. */
  scheduleMissed: "ask" | "runOnce" | "skip";
  /** Scheduled tasks: a macOS notification when a run fails. */
  scheduleNotify: boolean;
  /** AI agents (1.7.0). `enabled` / `introSeen` change only through `agent_set_enabled`. */
  agent: AgentSettings;
  /** UI language (1.10.0); changes only through `set_language`. Missing in older files = "system". */
  language?: "system" | "zh" | "en";
  /** Backups (1.12.0). Missing in older files = the defaults. */
  backup?: BackupSettings;
}

export interface BackupSettings {
  /** All backups together, MB (default 2048). */
  maxTotalMb: number;
  /** Data backed up before one change, MB (default 200): above it the user chooses. */
  maxBeforeMb: number;
  /** A snapshot with data, MB (default 200): bigger databases get structure only. */
  maxSnapshotMb: number;
  /** The one-time question about snapshots for connections made before 1.12.0 was answered. */
  introSeen: boolean;
}

export interface AgentSettings {
  enabled: boolean;
  introSeen: boolean;
  /** Rows per result, 1–5000 (200). */
  maxRows: number;
  /** Result size in KB, 16–4096 (256). */
  maxKb: number;
  /** Statement timeout in seconds, 1–600 (30). */
  timeoutSecs: number;
}

export interface SettingsInfo {
  settings: AppSettings;
  dataDir: string;
  historyCount: number;
}

export interface ListedKey {
  line: number;
  hosts: string;
  hashed: boolean;
  revoked: boolean;
  keyType: string;
  fingerprint: string;
}

export interface KnownHostsFile {
  path: string;
  /** Only the app's own file can be changed from the app. */
  editable: boolean;
  exists: boolean;
  keys: ListedKey[];
}

// ---- Connection export / import (.dbconn) ----------------------------------------------

/** A file a connection refers to that is not on this machine. */
export interface MissingFile {
  /** "SQLite 数据库文件", "SSH 私钥（bastion）", "CA 证书"… */
  what: string;
  path: string;
  /** `path` with this user's home as `~` (another account's home is shown in full). */
  display: string;
  /** Connection dialog tab where it is chosen. */
  tab: "general" | "ssh" | "ssl";
}

export interface ConnExportSummary {
  path: string;
  connections: number;
  secrets: number;
  hostKeys: number;
  virtualRelations: number;
  /** Databases with notes in the file. */
  notes?: number;
  encrypted: boolean;
}

export interface ImportConflict {
  /** Same id (the same connection exported earlier) rather than only the same name. */
  sameId: boolean;
  existingId: string;
  existingName: string;
  /** Settings identical to the existing connection. */
  identical: boolean;
}

export interface ImportPreviewItem {
  index: number;
  id: string;
  name: string;
  kind: DbKind;
  environment: Environment;
  color: string | null;
  /** user@host:port/db, the SQLite file or the MongoDB connection string. */
  target: string;
  viaSsh: string | null;
  /** Passwords / passphrases the file has for it. */
  secrets: number;
  /** Virtual relations (ER diagram) the file has for it. */
  virtualRelations: number;
  conflict: ImportConflict | null;
  keepBothName: string;
  missing: MissingFile[];
}

export interface ImportPreview {
  token: string;
  encrypted: boolean;
  exportedAt: string;
  exportedBy: string;
  items: ImportPreviewItem[];
  hostKeys: number;
}

export type ImportChoice = "skip" | "overwrite" | "keepBoth";

export interface ImportReport {
  added: string[];
  overwritten: string[];
  renamed: { from: string; to: string }[];
  skipped: string[];
  secrets: number;
  hostKeysAdded: number;
  hostKeysConflicting: string[];
  withMissingFiles: string[];
  virtualRelations: number;
  /** Databases whose notes (库的说明) came with the file. */
  notes?: number;
  /** The connections were imported but their notes could not be written. */
  notesError?: string | null;
  /** Parts that weren't written while the connections were (each worded by the backend). */
  incomplete?: string[];
}
