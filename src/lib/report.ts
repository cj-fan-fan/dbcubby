// 报告问题 (1.17.0): the commands that failed this session, for the report. In memory only (50
// at most, gone when the window reloads or the app quits): a command's name, the error's kind
// and code, and two things the report only shows when the owner ticks them, the error's text
// and the database / table the command was about. Errors that are part of a flow (a question
// the backend asks, the owner pressing Stop) aren't problems and aren't kept.
//
// 1.17.0: the texts the command sent are kept with it (memory only, like the rest), for the
// backend to read by its password rules when the report is made: a server's error may quote any
// part of a statement, so a command that sent a password has no error text in the report. A value
// named like a password (a connection's) is taken out of the text here.
import { invoke } from "@/lib/invoke";

import { NOT_KEPT } from "./notKept";
import { secretName } from "./secretName";

export interface FailedCommand {
  atMs: number;
  command: string;
  kind: string;
  code?: string;
  message?: string;
  place?: string;
  /** What the command sent (its arguments' texts), for the backend's password check; never shown. */
  sent?: string[];
  /** Some of it couldn't be kept for the check (too long, too many, a password too short to take out). */
  unchecked?: boolean;
}

/** Characters of sent text kept per failure; past them the rest isn't checked (and the text not attached). */
export const SENT_MAX = 256 * 1024;
/** Values (and levels) looked at in a command's arguments. */
const VALUES_MAX = 10_000;
const DEPTH_MAX = 8;
/** A password shorter than this can't be taken out of a text without taking out other words too. */
const SECRET_MIN = 4;

/** The texts in a command's arguments, and those under a name like a password's. */
export function sentOf(args: unknown): { sent: string[]; secrets: string[]; unchecked: boolean } {
  const sent: string[] = [];
  const secrets: string[] = [];
  let chars = 0;
  let seen = 0;
  let unchecked = false;
  const walk = (v: unknown, key: string, depth: number) => {
    if (unchecked) return;
    if (++seen > VALUES_MAX || depth > DEPTH_MAX) {
      unchecked = true;
      return;
    }
    if (typeof v === "string") {
      if (v === "") return;
      if (secretName(key)) secrets.push(v);
      chars += v.length;
      if (chars > SENT_MAX) unchecked = true;
      else sent.push(v);
      return;
    }
    if (!v || typeof v !== "object") return;
    if (Array.isArray(v)) {
      for (const x of v) walk(x, key, depth + 1);
      return;
    }
    for (const [k, x] of Object.entries(v as Record<string, unknown>)) walk(x, k, depth + 1);
  };
  walk(args, "", 0);
  return { sent, secrets, unchecked };
}

const KEEP = 50;
const failed: FailedCommand[] = [];

/** Codes that mean "the backend asks" or "the owner stopped it", not that something broke. */
const FLOW_CODES = new Set([
  "BACKUP_DECISION",
  "BACKUP_CONFIRM",
  "BACKUP_CONFIRM_ROWS",
  "BACKUP_CANCELLED",
  "FILE_ENCODING_CONFIRM",
  "PLACE_ASK",
  "CONNECTION_CHANGED",
  "PASSWORD_UNSURE",
  "CANCELLED",
  "QA_CANCELLED",
  "AI_CANCELLED",
]);

/** Commands that ask for this report: their own failures aren't news in it. */
const OWN = new Set(["report_text", "report_save"]);

const text = (v: unknown): string | undefined => (typeof v === "string" && v !== "" ? v : undefined);

/** The database / schema / table (or collection) in a command's arguments, one level deep. */
export function placeOf(args: unknown): string | undefined {
  const look = (o: Record<string, unknown>) => {
    const t = o.table;
    const tbl = t && typeof t === "object" ? (t as Record<string, unknown>) : null;
    const db = text(o.database) ?? text(tbl?.database);
    const schema = text(o.schema) ?? text(tbl?.schema);
    const name = text(o.collection) ?? text(tbl?.name) ?? text(t);
    const parts = [db, schema, name].filter((p): p is string => !!p);
    return parts.length ? parts.join(".") : undefined;
  };
  if (!args || typeof args !== "object" || Array.isArray(args)) return undefined;
  const top = args as Record<string, unknown>;
  const here = look(top);
  if (here) return here;
  for (const v of Object.values(top)) {
    if (v && typeof v === "object" && !Array.isArray(v)) {
      const inner = look(v as Record<string, unknown>);
      if (inner) return inner;
    }
  }
  return undefined;
}

/** Called by `invoke` (`src/lib/invoke.ts`) for every command that fails. */
export function noteFailure(command: string, args: unknown, error: unknown): void {
  if (OWN.has(command)) return;
  const e = error && typeof error === "object" ? (error as Record<string, unknown>) : null;
  const code = text(e?.code);
  if (code && FLOW_CODES.has(code)) return;
  const kind = text(e?.kind) ?? "internal";
  let message = e ? [text(e.message), text(e.detail)].filter(Boolean).join("\n") : String(error);
  let { sent, secrets, unchecked } = sentOf(args);
  // 1.17.0: all or nothing. A value under a password's name is never kept: an error repeating it
  // isn't kept either (nor attached to a report); one too short to look for attaches nothing.
  if (secrets.some((s) => s.length < SECRET_MIN)) unchecked = true;
  if (secrets.some((s) => s.length >= SECRET_MIN && message.includes(s))) {
    unchecked = true;
    message = NOT_KEPT;
  }
  sent = sent.filter((t) => !secrets.includes(t));
  // A long password list or a deep structure: the check couldn't be complete, the text isn't attached.
  if (unchecked) sent = [];
  failed.unshift({ atMs: Date.now(), command, kind, code, message: message || undefined, place: placeOf(args), sent, unchecked });
  failed.length = Math.min(failed.length, KEEP);
}

/** Newest first. */
export function failedCommands(): FailedCommand[] {
  return failed.slice();
}

/** Tests. */
export function clearFailures(): void {
  failed.length = 0;
}

export interface ReportInput {
  names: boolean;
  raw: boolean;
  versions: Record<string, string>;
  databases: Record<string, string[]>;
  errors: FailedCommand[];
}

export function reportText(input: ReportInput): Promise<string> {
  return invoke<string>("report_text", { input });
}

export function reportSave(path: string, text: string): Promise<void> {
  return invoke<void>("report_save", { path, text });
}

/** Opens one of the project's public pages in the browser. The address is the backend's own and
 * nothing is added to it. */
export function openSitePage(page: "feedback" | "downloads"): Promise<void> {
  return invoke<void>("open_site_page", { page });
}

/** The save panel's options: a text file, so that Windows shows and adds `.txt`. */
export function reportFile(app: string, typeName: string, now = new Date()) {
  return { defaultPath: reportFileName(app, now), filters: [{ name: typeName, extensions: ["txt"] }] };
}

/** `DBCubby-report-2026-12-18.txt`, in local time. */
export function reportFileName(app: string, now = new Date()): string {
  const p = (n: number) => String(n).padStart(2, "0");
  return `${app}-report-${now.getFullYear()}-${p(now.getMonth() + 1)}-${p(now.getDate())}.txt`;
}
