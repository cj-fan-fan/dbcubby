// Saved structure snapshots: types and commands of the backend's store
// (`src-tauri/src/store/schema_snapshots.rs`), the shown name, grouping for the list and the
// pickers. Only imported by lazily loaded views.
import { invoke } from "@/lib/invoke";

import { toDbError } from "./api";
import type { Side } from "./schemaDiff";
import type { DbKind } from "./types";
import { tr } from "@/i18n";

export interface SnapshotMeta {
  id: string;
  /** Empty: shown as "连接名 · 库名 · 时间". */
  name: string;
  connId: string;
  connName: string;
  kind: DbKind;
  database: string;
  schema: string | null;
  /** Unix ms. */
  createdAt: number;
  auto: boolean;
  reason: string | null;
  objects: number;
  tables: number;
  serverVersion: string;
  size: number;
}

async function call<T>(cmd: string, args: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toDbError(e);
  }
}

export const snapshotApi = {
  save: (side: Side, name: string) => call<SnapshotMeta>("schema_snapshot_save", { side, name }),
  list: () => call<SnapshotMeta[]>("schema_snapshot_list", {}),
  rename: (id: string, name: string) => call<SnapshotMeta>("schema_snapshot_rename", { id, name }),
  remove: (ids: string[]) => call<void>("schema_snapshot_delete", { ids }),
  exportTo: (id: string, path: string) => call<void>("schema_snapshot_export", { id, path }),
  importFrom: (path: string) => call<SnapshotMeta>("schema_snapshot_import", { path }),
};

/** Snapshot files: JSON with a format name and version inside. */
export const SNAPSHOT_FILTERS = [{ get name() { return tr("schemaDiff.schemaSnapshotLabel"); }, extensions: ["json"] }];

/** Lists that show snapshots reload when one is saved, renamed, deleted or imported. */
export const SNAPSHOTS_CHANGED = "dbclient:snapshots-changed";
export function notifySnapshotsChanged() {
  window.dispatchEvent(new Event(SNAPSHOTS_CHANGED));
}

function pad(n: number): string {
  return String(n).padStart(2, "0");
}

/** `2026-12-11 14:03` in local time. */
export function formatTime(ms: number): string {
  const d = new Date(ms);
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

export function placeLabel(m: { database: string; schema: string | null }): string {
  return m.schema ? `${m.database}.${m.schema}` : m.database;
}

/** The default name: `连接名 · 库名 · 时间`. */
export function defaultName(connName: string, place: { database: string; schema: string | null }, at: number): string {
  return `${connName} · ${placeLabel(place)} · ${formatTime(at)}`;
}

export function shownName(m: SnapshotMeta): string {
  return m.name.trim() || defaultName(m.connName, m, m.createdAt);
}

/** The name inside its group, which already shows the connection and database: the default
 *  `连接名 · 库名 · ` prefix is left out. */
export function rowName(m: SnapshotMeta): string {
  const name = shownName(m);
  const prefix = `${m.connName} · ${placeLabel(m)} · `;
  return name.startsWith(prefix) && name.length > prefix.length ? name.slice(prefix.length) : name;
}

export interface SnapshotGroup {
  key: string;
  connId: string;
  connName: string;
  place: string;
  kind: DbKind;
  items: SnapshotMeta[];
}

/** By connection, then database (schema); newest first inside a group, groups by their newest. */
export function groupSnapshots(list: SnapshotMeta[], connName: (id: string, fallback: string) => string): SnapshotGroup[] {
  const groups = new Map<string, SnapshotGroup>();
  for (const m of [...list].sort((a, b) => b.createdAt - a.createdAt)) {
    const key = `${m.connId}|${m.database}|${m.schema ?? ""}`;
    let g = groups.get(key);
    if (!g) {
      g = { key, connId: m.connId, connName: connName(m.connId, m.connName), place: placeLabel(m), kind: m.kind, items: [] };
      groups.set(key, g);
    }
    g.items.push(m);
  }
  return [...groups.values()];
}

/** The side for a snapshot (keeps where it came from, for labels and remembered pairs). */
export function snapshotSide(m: SnapshotMeta): Side {
  return { connId: m.connId, database: m.database, schema: m.schema, snapshot: m.id, sqlFile: null };
}

/** The live database a snapshot was taken from. */
export function originSide(m: SnapshotMeta): Side {
  return { connId: m.connId, database: m.database, schema: m.schema };
}

export function formatSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}
