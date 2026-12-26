// AI agents through MCP (1.7.0): types and commands (src-tauri/src/commands/agent.rs). The
// status bar chip and the event listeners in the main bundle need only these; the panels,
// the approval window and the settings load on demand.
import { invoke } from "@/lib/invoke";

import { type BackupChoice, toDbError } from "@/lib/api";
import type { PlanView, ApplyOutcome } from "@/lib/users";
import type { DbKind, Environment } from "@/lib/types";

export type AgentLevel = "none" | "schema" | "read" | "write";

export interface Sensitive {
  database?: string;
  schema?: string;
  /** Table or collection; empty for Redis. */
  table: string;
  /** Column, field path (`profile.phone`) or Redis key pattern (`session:*`). */
  name: string;
}

export interface ConnAccess {
  level: AgentLevel;
  sensitive: Sensitive[];
  account?: string;
  dismissed?: string[];
}

export interface ConnAgentInfo {
  connId: string;
  name: string;
  kind: DbKind;
  environment: Environment;
  color: string | null;
  access: ConnAccess;
  /** What agents really get (production caps at read). */
  effective: AgentLevel;
  hasAccountPassword: boolean;
}

export interface AgentClient {
  id: number;
  name: string;
  version: string | null;
  connectedAt: number;
  lastCallAt: number | null;
  lastTool: string | null;
  calls: number;
}

export interface AgentStatus {
  enabled: boolean;
  listening: boolean;
  paused: boolean;
  socket: string;
  clients: AgentClient[];
  pending: number;
  lastCallAt: number | null;
  openConnections: number;
  error: string | null;
  /** Connections whose calls are slowed down (unusually many in a short time). */
  throttled: string[];
  /** Connections whose dedicated account's grants need a sync (new tables, changed marks). */
  needsSync?: { connId: string; name: string; changes: number; showViewOnly?: ShowViewOnly }[];
  /** That pausing or resuming lasts only until DBCubby is quit (it couldn't be written down). */
  pauseNote?: string | null;
}

export type Outcome = "ok" | "denied" | "error" | "timeout";
export type Decision = "approved" | "edited" | "rejected" | "expired" | "cancelled";

export interface Activity {
  id: number;
  at: number;
  client: string;
  connId: string | null;
  connName: string | null;
  kind: DbKind | null;
  database: string | null;
  tool: string;
  statement: string | null;
  outcome: Outcome;
  rows: number | null;
  elapsedMs: number;
  decision: Decision | null;
  finalStatement: string | null;
  /** What the agent was sent (Chinese, as in 1.9.0). */
  message: string | null;
  /** `message` in the UI language, when it differs (calls recorded since 1.10.0). */
  shown?: string;
  /** The backup made before an approved write (1.12.0). */
  backupId?: string | null;
}

export interface ActivityQuery {
  connId?: string | null;
  client?: string | null;
  outcome?: Outcome | null;
  beforeId?: number | null;
  limit?: number | null;
}

export interface Estimate {
  rows: number | null;
  keys: string[];
  note: string | null;
  /** A dry run happened (triggers fired, sequences used, then rolled back). */
  dryRun: boolean;
  /** Re-estimates of an edited MongoDB / Redis statement: why it is dangerous. */
  danger?: string | null;
  /** What an error after approval leaves behind. */
  undo: Undo;
}

/** A table a rollback doesn't take back (MySQL: not InnoDB); `engine` is empty when unknown. */
export interface NoRollback {
  schema: string;
  table: string;
  engine: string;
}

/**
 * Whether an error after approval takes back everything: `rollback` only where that is known;
 * `noRollback` names MySQL tables without transactions; `commits` is MySQL's DDL; `unknown` where
 * it wasn't checked.
 */
export type Undo =
  | { kind: "rollback" }
  | { kind: "noRollback"; tables: NoRollback[] }
  | { kind: "commits" }
  | { kind: "mongodb" }
  | { kind: "redis" }
  | { kind: "unknown" };

export interface ApprovalView {
  id: number;
  connId: string;
  connName: string;
  kind: DbKind;
  environment: Environment;
  database: string | null;
  statement: string;
  reason: string;
  client: string;
  estimate: Estimate;
  /** MongoDB / Redis: why it is dangerous (asked again on approve). */
  danger: string | null;
  createdAt: number;
  expiresAt: number;
}

export type Answer = { action: "approve"; statement: string | null } | { action: "reject"; reason: string | null };

export interface AccountPlan {
  token: string;
  user: string;
  database: string | null;
  plan: PlanView;
  /** Things the grants cannot fix, said in the preview. */
  notes: string[];
  /** Tables and views granted only in part (sensitive columns). */
  narrowed: string[];
  /** Statements the owner may add, unticked by default (MySQL histograms on sensitive columns). */
  optional: { text: string; note: string }[];
}

/** What running an account plan did. MySQL / MariaDB: SHOW VIEW runs last, each statement on its
 *  own; `showViewFailed` of them failed (among `steps`), which changed nothing else. */
export type AccountApplied = ApplyOutcome & {
  showViewFailed: number;
  /** The plan had nothing but SHOW VIEW. */
  onlyShowView: boolean;
};

/** What the sensitive marks imply in the database: other copies of the same values. */
export interface DerivedSensitive {
  /** Partitions / children of marked tables, generated columns computed from sensitive ones. */
  columns: { item: Sensitive; reason: string; generated: boolean }[];
  /** SQLite FTS indexes over sensitive data and their internal tables: agents cannot read them. */
  blocked: { name: string; reason: string }[];
  /** SQLite indexes on sensitive columns (no INDEXED BY). */
  indexes: string[];
}

/** Whether the dedicated account's grants still match the sensitive columns and tables. */
export interface SyncInfo {
  changes: number;
  notes: string[];
  showViewOnly?: ShowViewOnly;
}

/** A sync that changes nothing but SHOW VIEW (an account made before 2.0.0 lacks it): `missing`
 *  only grants it, `changed` takes some back too. No table or mark changed then. */
export type ShowViewOnly = "missing" | "changed";

export interface ClientsInfo {
  program: string;
  installed: boolean;
  warning: string | null;
  claudePath: string | null;
  claudeAdded: boolean;
  addCommand: string | null;
  removeCommand: string | null;
  cursor: string;
  codex: string;
  claudeDesktop: string;
  /** Development build: no one-click add / remove (only the instructions). */
  devBuild: boolean;
  /** Where the app is registered now, and whether that path is still right (1.15.1). */
  registered: Registered[];
}

export type AgentTool = "claudeCode" | "codex" | "cursor" | "claudeDesktop";

export interface Registered {
  tool: AgentTool;
  file: string;
  server: string;
  /** Claude Code: only for this project folder. */
  project: string | null;
  program: string;
  /** `oldApp`: the app under its old name, still there; `missing`: nothing at that path;
   *  `mentioned`: the old app's path is somewhere else in the file (no server, no program). */
  state: "current" | "oldApp" | "missing" | "other" | "mentioned";
  /** 「更新」 (for a project: two commands) can change it; otherwise the owner edits the file. */
  simple: boolean;
}

/** The tools' own names (not translated). */
export const TOOL_NAMES: Record<AgentTool, string> = { claudeCode: "Claude Code", codex: "Codex", cursor: "Cursor", claudeDesktop: "Claude Desktop" };

/** `agent-approval` events. */
export type ApprovalEvent = { type: "new"; approval: ApprovalView } | { type: "closed"; id: number };

/** `agent-activity` events (the panel reloads; the chip shows the last call). */
export interface ActivityEvent {
  id: number;
  tool: string;
  client: string;
  outcome: Outcome;
  connName: string | null;
  at: number;
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toDbError(e);
  }
}

export const agentApi = {
  status: () => call<AgentStatus>("agent_status"),
  setEnabled: (enabled: boolean) => call<AgentStatus>("agent_set_enabled", { enabled }),
  pause: (paused: boolean) => call<AgentStatus>("agent_pause", { paused }),
  accessGet: (connId: string) => call<ConnAgentInfo>("agent_access_get", { connId }),
  accessList: () => call<ConnAgentInfo[]>("agent_access_list"),
  accessSet: (connId: string, level: AgentLevel, sensitive: Sensitive[], dismissed?: string[]) =>
    call<ConnAgentInfo>("agent_access_set", { connId, level, sensitive, dismissed: dismissed ?? null }),
  sensitiveSuggest: (connId: string) => call<Sensitive[]>("agent_sensitive_suggest", { connId }),
  activity: (query: ActivityQuery) => call<Activity[]>("agent_activity_list", { query }),
  activityClients: () => call<string[]>("agent_activity_clients"),
  activityClear: () => call<void>("agent_activity_clear"),
  approvals: () => call<ApprovalView[]>("agent_approvals"),
  /** `backup` (1.12.0): the backup after approval ("skip": none; null: as planned; 2.0.0
   *  "acceptLost": run although a dropped database loses what no backup holds). */
  answer: (id: number, answer: Answer, backup: BackupChoice | null = null) =>
    call<void>("agent_approval_answer", { id, answer, backup }),
  estimate: (id: number, statement: string) => call<Estimate>("agent_approval_estimate", { id, statement }),
  accountPlan: (connId: string, user: string) => call<AccountPlan>("agent_account_plan", { connId, user }),
  /** `optional`: indexes of the plan's optional statements the owner ticked. */
  accountApply: (token: string, optional?: number[]) => call<AccountApplied>("agent_account_apply", { token, optional: optional ?? null }),
  /** Checks every dedicated account's grants; the status's `needsSync` lists the stale ones. */
  accountSyncScan: () => call<void>("agent_account_sync_scan"),
  sensitiveDerived: (connId: string) => call<DerivedSensitive>("agent_sensitive_derived", { connId }),
  accountCancel: (token: string) => call<void>("agent_account_cancel", { token }),
  accountSet: (connId: string, user: string, password: string) => call<void>("agent_account_set", { connId, user, password }),
  accountClear: (connId: string) => call<void>("agent_account_clear", { connId }),
  /** Why the connection's own account is more than reading needs (`null`: fine or unknown). */
  accountPower: (connId: string) => call<string | null>("agent_account_power", { connId }),
  /** `null`: no dedicated account, or not PostgreSQL/MySQL. */
  accountSyncCheck: (connId: string) => call<SyncInfo | null>("agent_account_sync_check", { connId }),
  accountSyncPlan: (connId: string) => call<AccountPlan>("agent_account_sync_plan", { connId }),
  clientsInfo: () => call<ClientsInfo>("agent_clients_info"),
  claudeAdd: () => call<string>("agent_claude_add"),
  claudeRemove: () => call<string>("agent_claude_remove"),
  registrationUpdate: (tool: AgentTool, server: string, program: string) => call<void>("agent_registration_update", { tool, server, program }),
};
