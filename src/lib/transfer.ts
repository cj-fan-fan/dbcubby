// Import / export / dump / SQL file jobs (src-tauri/src/commands/transfer.rs) and "copy as".
import { invoke } from "@/lib/invoke";

import { backed, commandError } from "./api";
import type { BackupName } from "./backup";
import type { Seen } from "./place";
import type {
  Cell,
  DbError,
  DbKind,
  RedisExportRequest,
  RedisFileInfo,
  RedisImportRequest,
  SortSpec,
  TableRef,
} from "./types";
import { tr } from "@/i18n";
import { WINDOWS } from "./platform";

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw commandError(e);
  }
}

// ---- Jobs --------------------------------------------------------------------------------

export interface Progress {
  jobId: string;
  stage: string;
  /** Which part of the job `stage` belongs to; only data sync has more than "run". */
  phase?: "run" | "sync" | "compareAgain";
  rows: number;
  totalRows: number | null;
  bytes: number;
  totalBytes: number | null;
  /** Rows skipped / statements that failed; Redis keys: those that went wrong. */
  errors: number;
  /** Redis test data: keys left as they were because they were there. */
  skipped?: number;
  itemsDone: number;
  itemsTotal: number;
}

export interface Summary {
  rows: number;
  /** Redis keys: only those left as they were because they were there. */
  skipped: number;
  /** Redis keys that may be only partly written (test data, imports); not in `skipped`. */
  partly?: number;
  /** Redis keys the server refused to write (test data, imports). */
  failed?: number;
  /** Redis keys that were there, were deleted to be overwritten and weren't written again. */
  lost?: number;
  elapsedMs: number;
  files: string[];
  notes: string[];
  /** A Redis import that left keys gone: the backup made before it, which has their old values
   *  (absent when none was made). */
  before?: BackupName;
}

export interface Done {
  jobId: string;
  ok: boolean;
  cancelled: boolean;
  summary: Summary | null;
  error: DbError | null;
}

export type Decision = "skip" | "skipAll" | "abort" | "rowsOnly" | "noBackup" | "backUpAlso";

/** A statement of a SQL file failed. */
export interface Question {
  jobId: string;
  statement: number;
  line: number;
  sql: string;
  error: DbError;
  /** Not a failure: a table over the limit for a backup before changes (asked once per run). */
  backup?: { table: string; bytes: number | null; limitBytes: number; rowsOk: boolean };
  /** The statement changed tables the backup didn't cover (a trigger writes them): they can be backed up too and it runs again. */
  alsoBackUp?: string[];
  /** Its backup needs a decision (what it changes can't be told): it can run without one ("noBackup"). */
  withoutBackup?: boolean;
}

// ---- Export ------------------------------------------------------------------------------

export type ExportFormat = "csv" | "tsv" | "xlsx" | "json" | "jsonl" | "sql";

export const EXPORT_FORMATS: { value: ExportFormat; label: string; ext: string; filter: string }[] = [
  { value: "csv", label: "CSV", ext: "csv", filter: "CSV" },
  { value: "xlsx", label: "Excel", ext: "xlsx", get filter() { return tr("transfer.excelWorkbook"); } },
  { value: "json", label: "JSON", ext: "json", filter: "JSON" },
  { value: "jsonl", label: "JSON Lines", ext: "jsonl", filter: "JSON Lines" },
  { value: "sql", label: "SQL INSERT", ext: "sql", filter: "SQL" },
  { value: "tsv", label: "TSV", ext: "tsv", filter: "TSV" },
];

export type QuoteMode = "minimal" | "all" | "nonNumeric";

export interface CsvOptions {
  delimiter: string;
  quote: string;
  quoteMode: QuoteMode;
  header: boolean;
  nullText: string;
  lineEnding: string;
  /** "For Excel": a byte order mark so Excel reads UTF-8. */
  bom: boolean;
}

export const DEFAULT_CSV: CsvOptions = {
  delimiter: ",",
  quote: '"',
  quoteMode: "minimal",
  header: true,
  nullText: "",
  // What the system's own programs expect; can be changed in the dialog.
  lineEnding: WINDOWS ? "\r\n" : "\n",
  bom: false,
};

export interface JsonOptions {
  style?: "array" | "lines";
  /** BIGINT / DECIMAL as JSON numbers (default: strings, exact in every reader). */
  bigNumbersAsNumbers: boolean;
}

export interface SqlOptions {
  dialect: DbKind;
  /** Target table (unquoted); empty = the source table. */
  table: string;
  rowsPerInsert: number;
  createTable: boolean;
}

export type ExportSource =
  | { kind: "query"; sql: string }
  | { kind: "table"; table: TableRef; filter?: string | null; sort?: SortSpec | null }
  | { kind: "tables"; tables: TableRef[] };

export interface ExportOutput {
  format: ExportFormat;
  /** A file; for several tables in CSV / TSV / JSON a folder. */
  path: string;
  csv?: CsvOptions | null;
  json?: JsonOptions | null;
  sql?: SqlOptions | null;
}

export type Ejson = "relaxed" | "canonical";

export type MongoSource =
  | {
      kind: "collection";
      database: string;
      collection: string;
      filter?: string | null;
      sort?: string | null;
      projection?: string | null;
    }
  | { kind: "query"; database: string; statement: string };

export interface MongoExport {
  source: MongoSource;
  format: ExportFormat;
  path: string;
  ejson: Ejson;
  csv?: CsvOptions | null;
}

// ---- Dump --------------------------------------------------------------------------------

export type DumpContent = "structure" | "data" | "both";

export interface DumpRequest {
  database: string;
  schema?: string | null;
  /** Only these tables; null = everything (views, routines too). */
  tables?: string[] | null;
  content: DumpContent;
  path: string;
  dropExisting: boolean;
  rowsPerInsert: number;
}

// ---- Import ------------------------------------------------------------------------------

export type FileFormat = "csv" | "tsv" | "xlsx" | "json" | "jsonl";

export interface FileSpec {
  path: string;
  format: FileFormat;
  encoding?: string | null;
  /** `encoding` is what the preview detected; false once the user chose one. */
  encodingAuto?: boolean;
  /** The preview showed text that isn't ASCII, read in `encoding` (filled in by the backend). */
  encodingSeen?: boolean;
  /** One ASCII character, `\t` for tab. */
  delimiter?: string | null;
  /** Empty = no quoting. */
  quote?: string | null;
  header: boolean;
  sheet?: string | null;
}

export type Inferred =
  | { kind: "empty" | "bool" | "int" | "bigInt" | "float" | "date" | "dateTime" | "time" | "json" }
  | { kind: "decimal"; precision: number; scale: number }
  | { kind: "text"; maxLen: number };

export interface Preview {
  spec: FileSpec;
  detectedEncoding: string | null;
  bom: boolean;
  sheets: string[];
  columns: { name: string; inferred: Inferred }[];
  rows: (string | null)[][];
  more: boolean;
  fileSize: number;
  warnings: string[];
  /** New-table column types in the target's dialect (with room to grow unless `sampledAll`). */
  typeNames: string[];
  /** The type sample covered the whole file. */
  sampledAll: boolean;
  /** JSON / JSON Lines into MongoDB (1.17.0): the documents as the import reads them. Cells
   *  are relaxed Extended JSON; `bson` is the type of a field's values ("mixed" when they differ). */
  docs?: { columns: { name: string; bson: string }[]; rows: (string | null)[][]; more: boolean; sampledAll: boolean };
}

/** A MongoDB field type as the import preview names it (1.17.0). */
export function bsonLabel(bson: string): string {
  switch (bson) {
    case "int32":
      return tr("transfer.bsonInt32");
    case "int64":
      return tr("transfer.bsonInt64");
    case "double":
      return tr("transfer.bsonDouble");
    case "decimal":
      return "Decimal128";
    case "string":
      return tr("transfer.bsonString");
    case "bool":
      return tr("library.boolean");
    case "date":
      return tr("transfer.bsonDate");
    case "object":
      return tr("transfer.bsonObject");
    case "array":
      return tr("transfer.bsonArray");
    case "null":
      return "null";
    case "mixed":
      return tr("transfer.bsonMixed");
    default:
      // ObjectId, Binary, UUID, Timestamp, Regex… are names in both languages.
      return { objectId: "ObjectId", binary: "Binary", uuid: "UUID", timestamp: "Timestamp", regex: "Regex", code: "Code", symbol: "Symbol", minKey: "MinKey", maxKey: "MaxKey", dbPointer: "DBPointer" }[bson] ?? bson;
  }
}

export type DateFormat = "auto" | "dmy" | "mdy" | "compact";
export type ImportMode = "append" | "truncate" | "upsert";
export type OnError = "rollback" | "skip";

export interface ImportRequest {
  file: FileSpec;
  sourceColumns: string[];
  target: TableRef;
  create?: { columns: { name: string; typeName: string }[]; primaryKey: string[] } | null;
  mapping: { source: number; target: string }[];
  nullText?: string | null;
  dateFormat: DateFormat;
  mode: ImportMode;
  onError: OnError;
  errorFile?: string | null;
}

export type FieldKind = "auto" | "string" | "int" | "double" | "decimal" | "bool" | "date" | "json";

export interface MongoImport {
  file: FileSpec;
  sourceColumns: string[];
  database: string;
  collection: string;
  mapping: { source: number; target: string; kind: FieldKind }[];
  nullText?: string | null;
  dateFormat: DateFormat;
  mode: ImportMode;
  onError: OnError;
  errorFile?: string | null;
}

export interface SqlFileRequest {
  path: string;
  /** Chosen by the user; null = the whole file decides. */
  encoding?: string | null;
  skipErrors: boolean;
}

// ---- Copy as -----------------------------------------------------------------------------

export type CopyFormat = "csv" | "tsv" | "json" | "sql" | "markdown";

export interface CopyRequest {
  format: CopyFormat;
  dialect: DbKind;
  columns: { name: string; typeName: string }[];
  rows: Cell[][];
  table?: string | null;
}

/** A job running in the backend, whichever page started it. */
export interface RunningJob {
  jobId: string;
  /** The file or folder it writes: incomplete until the job is done. */
  writes: string | null;
  /** The file it reads. */
  reads: string | null;
  /** The connection test data goes to. */
  generates: string | null;
}

export const transferApi = {
  /** `from`: where the result was read whose statement runs again; not run anywhere else. */
  exportStart: (connId: string, from: Seen | null, database: string | null, source: ExportSource, output: ExportOutput) =>
    call<string>("export_start", { connId, database, source, output, from }),
  mongoExportStart: (connId: string, from: Seen | null, request: MongoExport) => call<string>("mongo_export_start", { connId, request, from }),
  dumpStart: (connId: string, request: DumpRequest) => call<string>("dump_start", { connId, request }),
  /** `guess`: first look at the file (header row guessed too). */
  importPreview: (spec: FileSpec, dateFormat: DateFormat, guess: boolean, dialect: DbKind | null) =>
    call<Preview>("import_preview", { spec, dateFormat, guess, dialect }),
  importStart: (connId: string, from: Seen, database: string | null, request: ImportRequest) =>
    backed((backup) => call<string>("import_start", { connId, database, request, backup, from })),
  mongoImportStart: (connId: string, from: Seen, request: MongoImport) =>
    backed((backup) => call<string>("mongo_import_start", { connId, request, backup, from })),
  redisExportStart: (connId: string, request: RedisExportRequest) =>
    call<string>("redis_export_start", { connId, request }),
  redisImportInspect: (path: string) => call<RedisFileInfo>("redis_import_inspect", { path }),
  redisImportStart: (connId: string, from: Seen, request: RedisImportRequest) =>
    backed((backup) => call<string>("redis_import_start", { connId, request, backup, from })),
  sqlFileStart: (connId: string, from: Seen, database: string | null, request: SqlFileRequest) =>
    call<string>("sql_file_start", { connId, database, request, backup: null, from }),
  cancel: (jobId: string) => call<boolean>("transfer_cancel", { jobId }),
  running: () => call<RunningJob[]>("transfer_running"),
  /** Stops every job and waits until they cleaned up; returns those that have not in time. */
  stopAll: () => call<RunningJob[]>("transfer_stop_all"),
  answer: (jobId: string, decision: Decision) => call<boolean>("transfer_answer", { answer: { jobId, decision } }),
  copy: (request: CopyRequest) => call<{ text: string; incompleteBlobs: number }>("transfer_copy", { request }),
  revealInFinder: (path: string) => call<void>("reveal_in_finder", { path }),
};

// ---- Helpers -----------------------------------------------------------------------------

/** A file name from a table / collection name: no path separators or control characters. */
export function safeFileName(name: string): string {
  const s = name.replace(/[/\\:*?"<>|\u0000-\u001f]+/g, "_").trim();
  return s || "export";
}

/** `20240501-1530`: a stamp for default file names. */
export function fileStamp(d = new Date()): string {
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}`;
}

export function fileFormatOf(path: string): FileFormat | null {
  const ext = path.split(".").pop()?.toLowerCase();
  switch (ext) {
    case "csv":
    case "txt":
      return "csv";
    case "tsv":
    case "tab":
      return "tsv";
    case "xlsx":
    case "xlsm":
    case "xls":
      return "xlsx";
    case "json":
      return "json";
    case "jsonl":
    case "ndjson":
      return "jsonl";
    default:
      return null;
  }
}

export const IMPORT_FILTERS = [
  { get name() { return tr("transfer.dataFiles"); }, extensions: ["csv", "tsv", "txt", "xlsx", "xlsm", "xls", "json", "jsonl", "ndjson"] },
  { get name() { return tr("conn.allFiles"); }, extensions: ["*"] },
];

/** Column type label for the mapping step. */
export function inferredLabel(t: Inferred): string {
  switch (t.kind) {
    case "empty":
      return tr("redis.empty");
    case "bool":
      return tr("library.boolean");
    case "int":
      return tr("transfer.integer");
    case "bigInt":
      return tr("transfer.bigInteger");
    case "decimal":
      return tr("transfer.decimal", { precision: t.precision, scale: t.scale });
    case "float":
      return tr("transfer.float");
    case "date":
      return tr("transfer.date");
    case "dateTime":
      return tr("library.dateTime");
    case "time":
      return tr("status.time");
    case "json":
      return "JSON";
    case "text":
      return tr("library.textKind");
  }
}

/** File name for an exported query: its first table, else "query". */
export function queryName(sql: string): string {
  const m = /\bfrom\s+(?:[`"[]?[\w$]+[`"\]]?\s*\.\s*)?[`"[]?([\p{L}\p{N}_$]+)/iu.exec(sql);
  return m?.[1] ?? "query";
}

/** What the first step chooses about the target. */
export interface ImportStart {
  newTable: boolean;
  tableName: string;
  newName: string;
}

/**
 * Whether the wizard holds something filled in that closing would lose: past the first step, a
 * resumed import, or the target changed since the file was chosen.
 */
export function importFilled(o: { step: number; resumed: boolean; first: ImportStart | null; now: ImportStart }): boolean {
  if (o.step > 0 || o.resumed) return true;
  const f = o.first;
  return !!f && (f.newTable !== o.now.newTable || f.tableName !== o.now.tableName || f.newName !== o.now.newName);
}
