// Connection export / import (.dbconn): the dialogs' pure logic. The file format and the
// encryption are in the backend (src-tauri/src/store/connfile.rs).
import { ENVIRONMENTS } from "./colors";
import { fileStamp, safeFileName } from "./transfer";
import type { ConnectionConfig, Environment, ImportChoice, ImportPreviewItem, ImportReport } from "./types";
import { tr } from "@/i18n";

export const CONN_FILE_EXTENSION = "dbconn";
export const CONN_FILE_FILTERS = [{ get name() { return tr("conn.dbClientConnections"); }, extensions: [CONN_FILE_EXTENSION] }];
export const PASSPHRASE_MIN = 8;

/** Error codes of `conn_import_open`. */
export const CONN_FILE_CODES = {
  needPassphrase: "CONN_FILE_NEED_PASSPHRASE",
  badPassphrase: "CONN_FILE_BAD_PASSPHRASE",
  tampered: "CONN_FILE_TAMPERED",
  version: "CONN_FILE_VERSION",
  invalid: "CONN_FILE_INVALID",
} as const;

/** Why the export passphrase cannot be used yet (`null` = fine). Counts characters, not bytes. */
export type PassphraseProblem = "short" | "again" | "mismatch";

/** What is wrong with the passphrase so far; `short` is a hint, not yet a mistake. */
export function passphraseProblemKind(first: string, second: string): PassphraseProblem | null {
  if ([...first].length < PASSPHRASE_MIN) return "short";
  if (second.length === 0) return "again";
  if (first !== second) return "mismatch";
  return null;
}

export function passphraseProblem(first: string, second: string): string | null {
  switch (passphraseProblemKind(first, second)) {
    case "short":
      return tr("conn.passphraseNeedsLeastCharacters", { PASSPHRASE_MIN });
    case "again":
      return tr("conn.enterPassphrase");
    case "mismatch":
      return tr("conn.passphrasesDontMatch");
    default:
      return null;
  }
}

export interface ExportGroup {
  key: Environment;
  name: string;
  ids: string[];
}

/**
 * Connections grouped for the export list: the app has no folders, so the groups are the
 * environments (生产 first: the ones that matter most), each in the sidebar's order.
 */
export function exportGroups(configs: ConnectionConfig[]): ExportGroup[] {
  const order: Environment[] = ["prod", "test", "dev"];
  return order
    .map((key) => ({
      key,
      name: ENVIRONMENTS.find((e) => e.key === key)!.name,
      ids: configs.filter((c) => (c.environment ?? "dev") === key).map((c) => c.id),
    }))
    .filter((g) => g.ids.length > 0);
}

export type CheckState = "all" | "some" | "none";

export function groupState(ids: string[], selected: ReadonlySet<string>): CheckState {
  const n = ids.filter((id) => selected.has(id)).length;
  return n === 0 ? "none" : n === ids.length ? "all" : "some";
}

/** Ticks or unticks a whole group (a partly ticked group becomes all ticked). */
export function toggleGroup(ids: string[], selected: ReadonlySet<string>): Set<string> {
  const next = new Set(selected);
  const on = groupState(ids, selected) !== "all";
  for (const id of ids) {
    if (on) next.add(id);
    else next.delete(id);
  }
  return next;
}

/** `DBCubby 连接 20261210-1530.dbconn`; one connection: its name instead. */
export function defaultExportName(appName: string, single: string | null, d = new Date()): string {
  const base = single ? tr("conn.connection", { single: safeFileName(single) }) : tr("conn.appnameConnections", { appName: safeFileName(appName) });
  return `${base} ${fileStamp(d)}.${CONN_FILE_EXTENSION}`;
}

/** Conflicts default to "skip": nothing here changes unless asked. */
export function defaultChoices(items: ImportPreviewItem[]): Record<number, ImportChoice> {
  return Object.fromEntries(items.filter((i) => i.conflict).map((i) => [i.index, "skip" as ImportChoice]));
}

export interface ImportCounts {
  add: number;
  overwrite: number;
  keepBoth: number;
  skip: number;
  /** Connections that would be written (new, overwritten or kept as a copy). */
  total: number;
}

export function importCounts(items: ImportPreviewItem[], choices: Record<number, ImportChoice>): ImportCounts {
  const c: ImportCounts = { add: 0, overwrite: 0, keepBoth: 0, skip: 0, total: 0 };
  for (const item of items) {
    if (!item.conflict) c.add++;
    else c[choices[item.index] ?? "skip"]++;
  }
  c.total = c.add + c.overwrite + c.keepBoth;
  return c;
}

/** The name the connection ends up with. */
export function finalName(item: ImportPreviewItem, choice: ImportChoice | undefined): string {
  if (item.conflict && choice === "keepBoth" && item.conflict.existingName === item.name) return item.keepBothName;
  return item.name;
}

/** Result lines after an import. */
export function reportLines(r: ImportReport): string[] {
  const lines: string[] = [];
  const names = (list: string[]) => (list.length <= 3 ? list.join(tr("common.listSep")) : tr("conn.more", { list: list.slice(0, 3).join(tr("common.listSep")) }));
  if (r.added.length) lines.push(tr("conn.addedConnections", { addedCount: r.added.length, added: names(r.added) }));
  if (r.overwritten.length) lines.push(tr("conn.overwrote", { overwrittenCount: r.overwritten.length, overwritten: names(r.overwritten) }));
  for (const { from, to } of r.renamed) lines.push(tr("conn.saved", { from, to }));
  if (r.skipped.length) lines.push(tr("conn.skippedSkippedcount", { skippedCount: r.skipped.length, skipped: names(r.skipped) }));
  if (r.secrets) lines.push(tr("conn.savedPasswordsPassphrases", { secrets: r.secrets }));
  if (r.virtualRelations) lines.push(tr("conn.importedVirtualRelationsERDiagram", { virtualRelations: r.virtualRelations }));
  if (r.notes) lines.push(tr("conn.importedNotesDatabases", { notes: r.notes }));
  if (r.hostKeysAdded) lines.push(tr("conn.trustedSSHHostKeysNo", { hostKeysAdded: r.hostKeysAdded }));
  return lines;
}

/** `user@host:port/db`, the SQLite file or the MongoDB connection string (like the import preview). */
export function connTarget(cfg: ConnectionConfig, defaultPort: number | null): string {
  if (cfg.kind === "sqlite") return cfg.filePath ?? "";
  if (cfg.uri?.trim()) return cfg.uri.trim();
  const user = cfg.user?.trim();
  if (cfg.kind === "redis" && cfg.redis) {
    // Cluster seeds or sentinels, the master after a slash (as `target_text` in connfile.rs).
    const nodes = cfg.redis.nodes.flatMap((n) => n.split(/[,\n ]/)).map((n) => n.trim()).filter(Boolean);
    const master = cfg.redis.mode === "sentinel" ? cfg.redis.masterName?.trim() : "";
    return `${user ? `${user}@` : ""}${nodes.join(",")}${master ? `/${master}` : ""}`;
  }
  const db = cfg.database?.trim();
  const port = cfg.port ?? defaultPort;
  return `${user ? `${user}@` : ""}${cfg.host?.trim() ?? ""}${port ? `:${port}` : ""}${db ? `/${db}` : ""}`;
}

/** "2026-12-10 15:30" in local time from the file's RFC 3339 stamp (the stamp itself if unreadable). */
export function exportedAtText(stamp: string): string {
  const d = new Date(stamp);
  if (Number.isNaN(d.getTime())) return stamp;
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}
