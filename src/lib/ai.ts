// AI helpers in the app (1.9.0): types and commands (src-tauri/src/commands/ai.rs). Only the
// lazily loaded AI views import this.
import { Channel } from "@tauri-apps/api/core";
import { invoke } from "@/lib/invoke";

import { toDbError } from "@/lib/api";
import { tr } from "@/i18n";

export type SourceKind = "none" | "claudeCode" | "anthropic" | "openAi";
export type SendLevel = "none" | "schema" | "samples";
export type AiTask = "generate" | "fix" | "explain" | "slow" | "notes";

export const SOURCE_LABELS: Record<SourceKind, string> = {
  get none() { return tr("ai.notSet"); },
  get claudeCode() { return tr("ai.localClaudeCode"); },
  anthropic: "Claude API",
  get openAi() { return tr("ai.openAICompatibleLocalModel"); },
};

export const SEND_LABELS: Record<SendLevel, string> = {
  get none() { return tr("ai.nothing"); },
  get schema() { return tr("ai.structureNotesOnly"); },
  get samples() { return tr("ai.sampleDataAllowed"); },
};

export interface AiPrefs {
  source: SourceKind;
  /** Empty = found automatically. */
  claudePath: string;
  /** Empty = Claude Code's default. */
  claudeModel: string;
  anthropicModel: string;
  effort: string;
  fallbacks: boolean;
  openaiBaseUrl: string;
  openaiModel: string;
  maxTables: number;
  bigTableRows: number;
}

export interface PrefsInfo {
  prefs: AiPrefs;
  hasAnthropicKey: boolean;
  hasOpenaiKey: boolean;
  claudePath: string | null;
  models: string[];
  efforts: string[];
}

export interface ConnAi {
  send: SendLevel;
  localOnly: boolean;
}

export interface ConnAiInfo {
  conn: ConnAi;
  effective: SendLevel;
  production: boolean;
  source: SourceKind | null;
  sourceError: string | null;
}

export interface Turn {
  question: string;
  sql: string;
}

export interface TaskInput {
  question?: string;
  history?: Turn[];
  editor?: string;
  selection?: string;
  sql?: string;
  error?: string;
  plan?: string;
  table?: string;
}

export interface AskArgs {
  connId: string;
  database: string | null;
  task: AiTask;
  input: TaskInput;
}

export interface Answer {
  explanation: string;
  assumptions: string[];
  sql: string;
}

export interface Usage {
  inputTokens: number | null;
  outputTokens: number | null;
  cacheReadTokens: number | null;
  cacheWriteTokens: number | null;
}

export interface AiResult {
  answer: Answer | null;
  proposed: number | null;
  refused: string | null;
  source: SourceKind;
  sourceLabel: string;
  model: string;
  tables: string[];
  usage: Usage;
  firstMs: number | null;
  totalMs: number;
  logId: number;
}

export type AiEvent =
  | { type: "sending"; source: SourceKind; sourceLabel: string; model: string; tables: string[] }
  | { type: "delta"; explanation: string };

export interface Preview {
  source: SourceKind;
  sourceLabel: string;
  model: string;
  send: SendLevel;
  production: boolean;
  tables: string[];
  reasons: Record<string, string>;
  sampleTables: number;
  text: string;
  /** Pass to `run` to send exactly this request. */
  id: string;
}

export interface LogEntry {
  id: number;
  at: number;
  task: string;
  source: string;
  model: string;
  connId: string;
  connName: string;
  database: string;
  inputTokens: number | null;
  outputTokens: number | null;
  cacheReadTokens: number | null;
  cacheWriteTokens: number | null;
  firstMs: number | null;
  totalMs: number;
  status: string;
  error: string | null;
  hasContent: boolean;
}

export interface LogContent {
  sent: string | null;
  answer: string | null;
}

export interface SchemaColumn {
  name: string;
  dataType: string;
  nullable: boolean;
  pk: boolean;
  unique: boolean;
}

export interface SchemaTable {
  schema: string | null;
  name: string;
  rows: number | null;
  columns: SchemaColumn[];
  primaryKey: string[];
  uniques: string[][];
}

export interface SchemaLink {
  from: string;
  fromColumns: string[];
  to: string;
  toColumns: string[];
  isVirtual: boolean;
}

export interface LintSchema {
  schema: { kind: string; database: string; version: string | null; tables: SchemaTable[]; links: SchemaLink[] };
  sqlMode: string | null;
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toDbError(e);
  }
}

export const aiApi = {
  prefs: () => call<PrefsInfo>("ai_prefs_get"),
  setPrefs: (prefs: AiPrefs) => call<PrefsInfo>("ai_prefs_set", { prefs }),
  detectClaude: () => call<PrefsInfo>("ai_detect_claude"),
  setKey: (which: "anthropic" | "openai", key: string) => call<PrefsInfo>("ai_key_set", { which, key }),
  conn: (connId: string) => call<ConnAiInfo>("ai_conn_get", { connId }),
  setConn: (connId: string, conn: ConnAi) => call<ConnAiInfo>("ai_conn_set", { connId, conn }),
  log: (limit?: number) => call<LogEntry[]>("ai_log_list", { limit }),
  logContent: (id: number) => call<LogContent>("ai_log_content", { id }),
  clearLog: () => call<void>("ai_log_clear"),
  /** `names`: the words of the SQL being checked (`sqlNames`); only those tables come back. */
  lintSchema: (connId: string, database: string, names: string[] | null, refresh = false) =>
    call<LintSchema>("ai_lint_schema", { connId, database, refresh, names }),
  preview: (args: AskArgs) => call<Preview>("ai_preview", { args }),
  /** `previewId`: the preview shown for these args; that very request is sent when it still matches. */
  run: (requestId: string, args: AskArgs, onEvent: (e: AiEvent) => void, previewId: string | null = null) => {
    const ch = new Channel<AiEvent>();
    ch.onmessage = onEvent;
    return call<AiResult>("ai_run", { requestId, args, previewId, onEvent: ch });
  },
  cancel: (requestId: string) => call<boolean>("ai_cancel", { requestId }),
};

/** Seconds with one decimal ("3.2 秒"). */
export function seconds(ms: number | null | undefined): string {
  if (ms === null || ms === undefined) return "—";
  return tr("er.s", { seconds: (ms / 1000).toFixed(1) });
}

/**
 * An `http://` address that is not this computer: a key must not go there (the backend
 * refuses). The host as written (like the backend reads it, so `127.1` is not loopback).
 */
export function plainHttpElsewhere(url: string): boolean {
  const m = /^http:\/\/(?:[^@/?#]*@)?(\[[^\]]*\]|[^/:?#]*)/i.exec(url.trim());
  if (!m) return false;
  const h = m[1].replace(/^\[|\]$/g, "").toLowerCase();
  return !(h === "localhost" || h.endsWith(".localhost") || h === "::1" || /^127\.\d+\.\d+\.\d+$/.test(h));
}
