// Words and small rules of the AI agent screens (1.7.0). Loaded with those screens, not in the
// main bundle.
import type { Activity, AgentLevel, Decision, Outcome, Sensitive, ShowViewOnly, Undo } from "@/lib/agent";
import type { DbKind, Environment } from "@/lib/types";
import { locale, tr } from "@/i18n";

export interface LevelChoice {
  value: AgentLevel;
  label: string;
  hint: string;
  /** Why it cannot be chosen (production write). */
  disabled: string | null;
}

/** The four levels of a connection; production cannot go above 只读查询 (the backend refuses too). */
export function levelChoices(kind: DbKind, env: Environment): LevelChoice[] {
  const rows = kind === "redis" ? tr("agent.keyValues") : kind === "mongodb" ? tr("transfer.documents") : tr("agent.rows");
  const structure = kind === "redis" ? tr("agent.databasesKeyTypesSizesValues") : kind === "mongodb" ? tr("agent.databasesCollectionsFieldsIndexes") : tr("agent.databasesTablesColumnsIndexesForeign");
  return [
    { value: "none", label: tr("agent.off"), hint: tr("agent.agentCantSeeConnection"), disabled: null },
    { value: "schema", label: tr("agent.schemaOnly"), hint: tr("agent.onlyNotSingleOne", { structure, rows }), disabled: null },
    {
      value: "read",
      label: tr("agent.readOnlyQueries"),
      hint: kind === "redis" ? tr("agent.onlyReadOnlyCommandsRun") : tr("agent.runsReadOnlyTransactionSo"),
      disabled: null,
    },
    {
      value: "write",
      label: tr("agent.readWrite"),
      hint: tr("agent.requestWritesApproveEachWrite"),
      disabled: env === "prod" ? tr("agent.productionConnectionsReadOnlyMost") : null,
    },
  ];
}

export function levelLabel(level: AgentLevel): string {
  return level === "none" ? tr("agent.off") : level === "schema" ? tr("agent.schemaOnly") : level === "read" ? tr("agent.readOnlyQueries") : tr("agent.readWrite");
}

const TOOL_LABELS: Record<string, string> = {
  get list_connections() { return tr("agent.listConnections"); },
  get list_databases() { return tr("agent.listDatabases"); },
  get list_schemas() { return tr("agent.listSchemas"); },
  get list_tables() { return tr("agent.listTables"); },
  get describe_table() { return tr("agent.describeTable"); },
  get search_schema() { return tr("agent.searchSchema"); },
  get sample_rows() { return tr("agent.sampleRows"); },
  get run_query() { return tr("mongo.query"); },
  get explain_query() { return tr("tabs.explain"); },
  get request_write() { return tr("agent.requestWrite"); },
  get list_collections() { return tr("agent.listCollections"); },
  get infer_schema() { return tr("agent.inferFields"); },
  find: "find",
  aggregate: "aggregate",
  get scan_keys() { return tr("agent.scanKeys"); },
  get key_info() { return tr("agent.keyInfo"); },
  get get_key() { return tr("agent.getKey"); },
  get db_client_status() { return tr("users.status"); },
};

export function toolLabel(tool: string): string {
  return TOOL_LABELS[tool] ?? tool;
}

export function outcomeLabel(o: Outcome): string {
  return o === "ok" ? tr("schedule.succeeded") : o === "denied" ? tr("agent.denied") : o === "timeout" ? tr("agent.timedOut") : tr("agent.error");
}

export function decisionLabel(d: Decision): string {
  switch (d) {
    case "approved":
      return tr("agent.approved");
    case "edited":
      return tr("agent.approvedEdits");
    case "rejected":
      return tr("agent.rejected");
    case "expired":
      return tr("agent.noAnswerTime");
    case "cancelled":
      return tr("notes.canceled");
  }
}

/** "刚刚" / "3 分钟前" / "2 小时前" / the date. */
export function ago(at: number, now: number): string {
  const s = Math.max(0, Math.round((now - at) / 1000));
  if (s < 10) return tr("notes.justNow");
  if (s < 60) return tr("agent.sAgo", { s });
  if (s < 3600) return tr("notes.minAgo", { Math: Math.floor(s / 60) });
  if (s < 86400) return tr("notes.hAgo", { Math: Math.floor(s / 3600) });
  return new Date(at).toLocaleDateString(locale());
}

/** "1:05": time left before a waiting approval counts as rejected. */
export function countdown(expiresAt: number, now: number): string {
  const s = Math.max(0, Math.ceil((expiresAt - now) / 1000));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

/** How one sensitive item reads in a list. */
export function sensitiveText(s: Sensitive, kind: DbKind): string {
  if (kind === "redis") return `${s.database ? `db${s.database} · ` : ""}${s.name}`;
  const table = [s.schema, s.table].filter(Boolean).join(".");
  return table ? `${table}.${s.name}` : s.name;
}

/** The key a dismissed suggestion is remembered by (the backend uses `table.column`). */
export function dismissKey(s: Sensitive): string {
  return `${s.table}.${s.name}`;
}

export function sameSensitive(a: Sensitive, b: Sensitive): boolean {
  return (a.database ?? "") === (b.database ?? "") && (a.schema ?? "") === (b.schema ?? "") && a.table === b.table && a.name === b.name;
}

/**
 * A typed sensitive item: `table.column` / `schema.table.column` for SQL, `collection.field.path`
 * for MongoDB (the first part is the collection), a key pattern for Redis. `null` when unusable.
 */
export function parseSensitive(text: string, kind: DbKind): Sensitive | null {
  const t = text.trim();
  if (!t) return null;
  if (kind === "redis") return { table: "", name: t };
  const parts = t.split(".").map((p) => p.trim());
  if (parts.some((p) => !p)) return null;
  if (kind === "mongodb") {
    if (parts.length < 2) return null;
    return { table: parts[0], name: parts.slice(1).join(".") };
  }
  if (parts.length === 2) return { table: parts[0], name: parts[1] };
  if (parts.length === 3 && kind === "postgres") return { schema: parts[0], table: parts[1], name: parts[2] };
  return null;
}

/** The statement that ran: the edited one when the owner changed it. */
export function shownStatement(a: Activity): string | null {
  return a.finalStatement ?? a.statement;
}

/** The statement text to put in an editor tab (SQL / MongoDB shell / Redis console). */
export function editorTarget(kind: DbKind | null): "query" | "mongo" | "redis" | null {
  if (!kind) return null;
  return kind === "mongodb" ? "mongo" : kind === "redis" ? "redis" : "query";
}

/** Why the agent account needs a sync, on the connection's AI Agent page; with `name`, in the
 *  status bar's list. Only SHOW VIEW to change is said as that (no table or mark changed). */
export function syncReason(s: { changes: number; showViewOnly?: ShowViewOnly | null }, name?: string): string {
  if (name === undefined) {
    if (s.showViewOnly === "missing") return tr("agent.showViewMissing");
    if (s.showViewOnly === "changed") return tr("agent.showViewChanged");
    return tr("agent.ownAccountPrivileges", { changes: s.changes });
  }
  if (s.showViewOnly === "missing") return tr("agent.nameShowViewMissing", { name });
  if (s.showViewOnly === "changed") return tr("agent.nameShowViewChanged", { name });
  return tr("agent.nameOwn", { name, changes: s.changes });
}

/**
 * The approval window's last line: what an error after approval leaves behind. `null` while the
 * estimate isn't for the statement shown (edited, not estimated again): nothing is promised then.
 */
export function undoText(undo: Undo | null): string {
  if (undo === null) return tr("agent.undoAfterEstimate");
  switch (undo.kind) {
    case "rollback":
      return tr("agent.afterApprovalRunsTransactionRolls");
    case "noRollback": {
      const engine = (e: string) => e || tr("agent.undoUnknownEngine");
      const name = (t: { schema: string; table: string }) => `${t.schema}.${t.table}`;
      const [one, ...more] = undo.tables;
      if (!one) return tr("agent.undoUnknown");
      if (more.length === 0) return tr("agent.undoOneTable", { table: name(one), engine: engine(one.engine) });
      const tables = undo.tables.map((t) => tr("agent.undoTableEngine", { table: name(t), engine: engine(t.engine) }));
      return tr("agent.undoTables", { tables: tables.join(tr("common.listSep")) });
    }
    case "commits":
      return tr("agent.undoCommits");
    case "mongodb":
      return tr("agent.undoMongodb");
    case "redis":
      return tr("agent.undoRedis");
    default:
      return tr("agent.undoUnknown");
  }
}
