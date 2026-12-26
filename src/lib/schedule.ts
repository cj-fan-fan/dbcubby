// Scheduled tasks (1.6.0): types and commands (src-tauri/src/commands/schedule.rs). The status
// bar chip and the event listeners in the main bundle need only these; the panel's helpers
// are in lib/scheduleText.ts and load with it.
import { invoke } from "@/lib/invoke";

import { toDbError } from "@/lib/api";
import type { DbKind } from "@/lib/types";

export type IntervalUnit = "minutes" | "hours";

export type Schedule =
  | { type: "interval"; every: number; unit: IntervalUnit; anchor: number }
  | { type: "daily"; hour: number; minute: number }
  | { type: "weekly"; weekdays: number[]; hour: number; minute: number }
  | { type: "monthly"; days: number[]; lastDay: boolean; hour: number; minute: number }
  | { type: "cron"; expr: string };

export type ExportFormat = "csv" | "xlsx" | "json";

export type ScriptSource = { type: "file"; path: string } | { type: "favorite"; id: string };

/** A dangerous statement found when a script task was confirmed, worded when shown (lib/scheduleScript.ts). */
export type DangerItem = { kind: string; why: string; condition?: string; targets: string[] };

export type Action =
  | {
      type: "backup";
      database: string;
      schema?: string | null;
      tables?: string[] | null;
      structureOnly: boolean;
      redisDb?: number | null;
      pattern?: string | null;
      gzip: boolean;
    }
  | {
      type: "script";
      database?: string | null;
      source: ScriptSource;
      continueOnError: boolean;
      /** 1.12.0 on: skip statements whose tables couldn't be backed up. Absent = off (older tasks). */
      requireBackup?: boolean;
      confirmedHash?: string | null;
      /** One line per danger, as worded when confirmed. 1.9.0 shows only these, so they stay. */
      dangers: string[];
      /** 1.10.0 on: the same, as found; shown instead of `dangers` when present. */
      dangerItems?: DangerItem[];
    }
  | { type: "export"; database?: string | null; sql: string; format: ExportFormat; gzip: boolean };

export type Retention = { type: "all" } | { type: "count"; n: number } | { type: "days"; n: number };

export interface OutputSpec {
  dir: string;
  template: string;
  retention: Retention;
}

export interface Task {
  id: string;
  name: string;
  enabled: boolean;
  connId: string;
  action: Action;
  schedule: Schedule;
  output: OutputSpec | null;
  createdAt: number;
  updatedAt: number;
}

export type Trigger = "schedule" | "manual" | "catchUp";
export type RunStatus = "ok" | "failed" | "cancelled" | "skipped" | "missed" | "blocked";

export interface Span {
  count: number;
  first: number;
  last: number;
}

export interface RunRecord {
  id: string;
  trigger: Trigger;
  status: RunStatus;
  /** ms */
  startedAt: number;
  finishedAt: number;
  elapsedMs: number;
  /** s */
  scheduledFor?: number | null;
  bytes?: number | null;
  rows?: number | null;
  affected?: number | null;
  files: string[];
  deleted: string[];
  notes: string[];
  error?: { message: string; detail?: string | null; hint?: string | null; code?: string | null } | null;
  missed?: Span | null;
}

export interface TaskView extends Task {
  /** s */
  nextRun: number | null;
  last: RunRecord | null;
  running: boolean;
  connName: string | null;
  kind: DbKind | null;
  prod: boolean;
  problems: string[];
  needsConfirm: boolean;
}

export interface TaskDetail {
  view: TaskView;
  runs: RunRecord[];
  outputs: number;
}

export interface Progress {
  jobId: string;
  stage: string;
  rows: number;
  totalRows: number | null;
  bytes: number;
  totalBytes: number | null;
  errors: number;
  itemsDone: number;
  itemsTotal: number;
}

export interface RunningInfo {
  taskId: string;
  name: string;
  trigger: Trigger;
  startedAt: number;
  progress: Progress;
}

export interface Missed {
  taskId: string;
  name: string;
  span: Span;
}

export interface ScriptInfo {
  hash: string;
  size: number;
  text: string;
  truncated: boolean;
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toDbError(e);
  }
}

export const scheduleApi = {
  list: () => call<TaskView[]>("schedule_list"),
  detail: (id: string) => call<TaskDetail>("schedule_detail", { id }),
  save: (task: Task) => call<Task>("schedule_save", { task }),
  remove: (id: string) => call<void>("schedule_delete", { id }),
  setEnabled: (id: string, enabled: boolean) => call<void>("schedule_set_enabled", { id, enabled }),
  runNow: (id: string) => call<void>("schedule_run_now", { id }),
  cancel: (id: string) => call<boolean>("schedule_cancel", { id }),
  running: () => call<RunningInfo[]>("schedule_running"),
  missed: () => call<Missed[]>("schedule_missed"),
  answerMissed: (run: string[]) => call<void>("schedule_answer_missed", { run }),
  preview: (schedule: Schedule) => call<{ runs: number[]; error: string | null }>("schedule_preview", { schedule }),
  namePreview: (task: Task) => call<string>("schedule_name_preview", { task }),
  script: (source: ScriptSource) => call<ScriptInfo>("schedule_script", { source }),
  /** `dangers` from lib/scheduleScript.ts `dangerFields`. */
  reconfirm: (id: string, hash: string, dangers: { dangers: string[]; dangerItems: DangerItem[] }) =>
    call<void>("schedule_reconfirm", { confirm: { id, hash, ...dangers } }),
  reveal: (path: string) => call<void>("reveal_in_finder", { path }),
};
