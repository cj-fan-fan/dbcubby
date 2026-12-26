// Using a statement from the history or the favorites: insert it, open it, run it.
import { insertIntoTab } from "@/lib/commands";
import { dbIndex } from "@/lib/redis";
import { dialectOf, withDelimiter } from "@/lib/sql";
import type { DbKind } from "@/lib/types";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";

export interface StatementSource {
  statement: string;
  kind: DbKind;
  /** null = any connection of `kind` (global favorite). */
  connId: string | null;
  database?: string | null;
}

const EDITOR_TABS = new Set(["query", "mongo", "redisConsole"]);

/** The text to put in an editor: MySQL routine bodies get their DELIMITER lines back. */
function editorText(src: StatementSource): string {
  return withDelimiter(src.statement, dialectOf(src.kind));
}

/** The active tab, when it can take a statement of this source. */
function activeEditor(src: StatementSource, sameConnection: boolean) {
  const tabs = useTabs.getState();
  const tab = tabs.tabs.find((t) => t.id === tabs.activeId);
  if (!tab || !EDITOR_TABS.has(tab.kind)) return null;
  const kind = useConnections.getState().getConfig(tab.connId)?.kind;
  if (kind !== src.kind) return null;
  if (sameConnection && src.connId && tab.connId !== src.connId) return null;
  return tab;
}

/** The connection to open a statement on: its own, else (if gone) the first of its kind. */
export function connectionFor(src: StatementSource): string | null {
  const conns = useConnections.getState();
  if (src.connId && conns.getConfig(src.connId)) return src.connId;
  const tabs = useTabs.getState();
  const active = tabs.tabs.find((t) => t.id === tabs.activeId);
  if (active && conns.getConfig(active.connId)?.kind === src.kind) return active.connId;
  return conns.configs.find((c) => c.kind === src.kind)?.id ?? null;
}

/** Opens a new tab on the statement's connection with the statement in it. */
export function openInNewTab(src: StatementSource, opts: { run?: boolean } = {}): boolean {
  const connId = connectionFor(src);
  if (!connId) return false;
  const tabs = useTabs.getState();
  const kind = useConnections.getState().getConfig(connId)?.kind;
  const database = src.connId === connId ? (src.database ?? undefined) : undefined;
  const id =
    kind === "redis"
      ? tabs.openRedisConsole(connId, dbIndex(database ?? "db0"))
      : tabs.newQuery({ connId, database });
  if (!id) return false;
  insertIntoTab(id, editorText(src), opts);
  return true;
}

/** Inserts into the active editor when it fits, else opens a new tab. */
export function insertStatement(src: StatementSource): boolean {
  const tab = activeEditor(src, false);
  if (tab) {
    insertIntoTab(tab.id, editorText(src));
    return true;
  }
  return openInNewTab(src);
}

/** Runs the statement: in the active editor when it is on the right connection, else in a new tab. */
export function runStatement(src: StatementSource): boolean {
  const tab = activeEditor(src, true);
  if (tab) {
    insertIntoTab(tab.id, editorText(src), { run: true });
    return true;
  }
  return openInNewTab(src, { run: true });
}
