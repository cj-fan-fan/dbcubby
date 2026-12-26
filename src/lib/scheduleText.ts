// Scheduled tasks: the pure helpers of the panel and its editor (descriptions, file name
// templates, new / copied tasks, run log lines). Kept apart from lib/schedule.ts so the main
// bundle (status bar chip, event listeners) does not carry them.
import type { Action, RunRecord, RunStatus, Schedule, Span, Task, Trigger } from "@/lib/schedule";
import type { DbKind } from "@/lib/types";
import { tr } from "@/i18n";

const weekdayName = (d: number) => [tr("schedule.wdSun"), tr("schedule.wdMon"), tr("schedule.wdTue"), tr("schedule.wdWed"), tr("schedule.wdThu"), tr("schedule.wdFri"), tr("schedule.wdSat")][d];
const pad = (n: number) => String(n).padStart(2, "0");
const hm = (h: number, m: number) => `${pad(h)}:${pad(m)}`;

/** "每 15 分钟", "每天 03:00", "每周一、三 09:30", "每月 1、15 号和最后一天 00:00", "cron 0 3 * * *". */
export function describeSchedule(s: Schedule): string {
  switch (s.type) {
    case "interval":
      return tr("schedule.every", { every: s.every, unit: s.unit === "minutes" ? tr("schedule.min") : tr("schedule.h") });
    case "daily":
      return tr("schedule.daily", { hour: hm(s.hour, s.minute) });
    case "weekly": {
      const days = [...s.weekdays].sort((a, b) => ((a + 6) % 7) - ((b + 6) % 7));
      if (days.length === 7) return tr("schedule.daily", { hour: hm(s.hour, s.minute) });
      const label = days.length === 5 && !days.includes(0) && !days.includes(6) ? tr("schedule.weekdays") : tr("schedule.weekdayList", { days: days.map((d) => weekdayName(d)).join(tr("common.listSep")) });
      return tr("schedule.at", { label, hour: hm(s.hour, s.minute) });
    }
    case "monthly": {
      const parts = [...s.days].sort((a, b) => a - b).map(String);
      const days = parts.length ? tr("schedule.day", { parts: parts.join(tr("common.listSep")) }) : "";
      const last = s.lastDay ? (days ? tr("schedule.lastDay") : tr("schedule.theLastDay")) : "";
      return tr("schedule.monthly", { days, last, hour: hm(s.hour, s.minute) });
    }
    case "cron":
      return `cron ${s.expr.trim()}`;
  }
}

export function actionLabel(a: Action, kind?: DbKind | null): string {
  if (a.type === "backup") return kind === "mongodb" ? tr("schedule.backupExportCollections") : kind === "redis" ? tr("schedule.backupDUMP") : a.structureOnly ? tr("schedule.backupSchemaOnly") : tr("schedule.backup");
  if (a.type === "script") return tr("schedule.runScript");
  return tr("schedule.exportQueryResults", { format: a.format === "xlsx" ? "Excel" : a.format.toUpperCase() });
}

export const STATUS_LABEL: Record<RunStatus, string> = {
  get ok() { return tr("schedule.succeeded"); },
  get failed() { return tr("users.failed"); },
  get cancelled() { return tr("layout.stopped"); },
  get skipped() { return tr("schedule.skipped"); },
  get missed() { return tr("schedule.missed"); },
  get blocked() { return tr("schedule.notRun"); },
};

export const TRIGGER_LABEL: Record<Trigger, string> = {
  get schedule() { return tr("schedule.scheduled"); },
  get manual() { return tr("tabs.manual"); },
  get catchUp() { return tr("schedule.catchUp"); },
};

/** The file name template a new task starts with. */
export function defaultTemplate(kind: DbKind | null | undefined, action: Action): string {
  if (action.type === "export") return `{conn}_{task}_{yyyyMMdd_HHmm}.${action.format}`;
  if (kind === "mongodb") {
    const one = action.type === "backup" && action.tables?.length === 1;
    return one ? "{conn}_{db}_{yyyyMMdd_HHmm}.jsonl" : "{conn}_{db}_{coll}_{yyyyMMdd_HHmm}.jsonl";
  }
  if (kind === "redis") return "{conn}_{db}_{yyyyMMdd_HHmm}.jsonl";
  return "{conn}_{db}_{yyyyMMdd_HHmm}.sql";
}

/** The extension a template should end with for the task (before `.gz`). */
export function expectedExtension(kind: DbKind | null | undefined, action: Action): string | null {
  if (action.type === "export") return action.format;
  if (action.type === "script") return null;
  return kind === "mongodb" || kind === "redis" ? "jsonl" : "sql";
}

/** Replaces the extension of a template (after the last field) with `ext`. */
export function withExtension(template: string, ext: string): string {
  const closing = template.lastIndexOf("}");
  const tail = template.slice(closing + 1);
  const dot = tail.indexOf(".");
  const base = dot >= 0 ? template.slice(0, closing + 1 + dot) : template;
  return `${base}.${ext}`;
}

/** Today at 00:00 local (seconds): where a new "every N minutes / hours" counts from. */
export function startOfToday(now = Date.now()): number {
  const d = new Date(now);
  d.setHours(0, 0, 0, 0);
  return Math.floor(d.getTime() / 1000);
}

export function newTask(connId: string, kind: DbKind | null, database: string): Task {
  const action: Action =
    kind === "redis"
      ? { type: "backup", database: "", structureOnly: false, redisDb: Number(database) || 0, pattern: "", gzip: true }
      : { type: "backup", database, schema: kind === "postgres" ? "public" : null, tables: null, structureOnly: false, gzip: true };
  return {
    id: "",
    name: "",
    enabled: true,
    connId,
    action,
    schedule: { type: "daily", hour: 3, minute: 0 },
    output: { dir: "", template: defaultTemplate(kind, action), retention: { type: "count", n: 7 } },
    createdAt: 0,
    updatedAt: 0,
  };
}

/** 复制: the same settings under a new name, switched off until checked. */
export function duplicateTask(t: Task, existing: string[]): Task {
  let name = tr("schedule.copy", { name: t.name });
  for (let i = 2; existing.includes(name); i++) name = tr("schedule.nameCopy", { name: t.name, i });
  const action: Action = t.action.type === "script" ? { ...t.action, confirmedHash: null, dangers: [], dangerItems: [] } : { ...t.action };
  return { ...t, id: "", name, enabled: false, action, createdAt: 0, updatedAt: 0 };
}

/** One line about a run: "成功 · 12.3 MB · 2 个文件 · 删除 1 个旧文件". */
export function runLine(r: RunRecord, bytes: (n: number) => string): string {
  const parts: string[] = [STATUS_LABEL[r.status]];
  if (r.status === "missed" && r.missed) parts.push(tr("schedule.times", { count: r.missed.count >= 10000 ? "10000+" : r.missed.count }));
  if (r.bytes != null) parts.push(bytes(r.bytes));
  if (r.affected != null) parts.push(tr("schedule.rowsAffected", { affected: r.affected.toLocaleString("en-US") }));
  else if (r.rows != null && r.status === "ok") parts.push(tr("schedule.rows", { rows: r.rows.toLocaleString("en-US") }));
  if (r.files.length > 1) parts.push(tr("schedule.files", { filesCount: r.files.length }));
  if (r.deleted.length) parts.push(tr("schedule.deletedOldFiles", { deletedCount: r.deleted.length }));
  if (r.error) parts.push(r.error.message.split("\n")[0]);
  else if (r.status === "skipped" && r.notes[0]) parts.push(r.notes[0]);
  return parts.join(" · ");
}

/** The missed count for people: "3 次", "10000+ 次". */
export function missedText(span: Span): string {
  return tr("schedule.times", { count: span.count >= 10000 ? "10000+" : span.count });
}
