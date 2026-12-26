// Pending MongoDB document edits, per editable document list: a collection tab (key = tab
// id) or one result of a query tab (key = `tabId#index`). Loaded with the editing grid;
// plugs into the tabs store through `docEditHooks` (save / discard before closing, ⌘S, ⌘Z…).
import { create } from "zustand";

import { showSqlPreview } from "@/components/tabs/SqlPreviewDialog";
import { api, toDbError } from "@/lib/api";
import {
  applySavedDocs,
  buildDocChanges,
  describeDoc,
  docEditCount,
  type DocEdits,
  type DocRef,
  forceDoc,
  isUnset,
  NO_DOC_EDITS,
  revertDocs,
  withoutApplied,
} from "@/lib/docEdit";
import { type BackupPlan, planDocSave, planLine } from "@/lib/backup";
import { notifyHistory } from "@/lib/historyBus";
import type { DbError, DocApplied, DocChange, DocSource } from "@/lib/types";

import { useConnections } from "./connections";
import { docEditHooks, type MongoTab, movedWhy, reportUnsaved, resultMoved, tabMoved, useTabs } from "./tabs";
import { type Place, seenOf } from "@/lib/place";
import { useUi } from "./ui";
import { tr } from "@/i18n";

export interface DocSaveError extends DbError {
  ref: DocRef | null;
  /** "修改的文档（_id: …）". */
  row: string | null;
  /** The document changed (or was deleted) since it was loaded. */
  conflict: boolean;
  /** Changes that took effect before the failure. */
  appliedCount: number;
}

export interface DocList {
  tabId: string;
  source: DocSource;
  edits: DocEdits;
  undo: DocEdits[];
  redo: DocEdits[];
  saving: boolean;
  saveError: DocSaveError | null;
  saved: { statements: number; elapsedMs: number; at: number } | null;
}

/** Where a list's documents live: the collection view's state, or a query tab's result. */
export interface DocHost {
  getDocs: () => string[];
  setDocs: (docs: string[]) => void;
  /** Reads the documents again (collection page). */
  reload?: () => void;
  /** Counts the documents again after a save (collection page). */
  recount?: () => void;
}

export const useDocEdits = create<{ lists: Record<string, DocList> }>(() => ({ lists: {} }));

const hosts = new Map<string, DocHost>();

export const resultKey = (tabId: string, index: number) => `${tabId}#${index}`;

/** The list's host: a registered one, or for query results the tab's result itself. */
function hostOf(key: string): DocHost | null {
  const h = hosts.get(key);
  if (h) return h;
  const m = /^(.*)#(\d+)$/.exec(key);
  if (!m) return null;
  const [, tabId, i] = m;
  const index = Number(i);
  const tab = () => useTabs.getState().tabs.find((t) => t.id === tabId) as MongoTab | undefined;
  return {
    getDocs: () => tab()?.results[index]?.result.docs ?? [],
    setDocs: (docs) => {
      const t = tab();
      if (!t?.results[index]) return;
      const results = t.results.slice();
      results[index] = { ...results[index], result: { ...results[index].result, docs } };
      useTabs.getState().patchTab(tabId, { results });
    },
  };
}

export function registerDocHost(key: string, host: DocHost): () => void {
  hosts.set(key, host);
  return () => {
    if (hosts.get(key) === host) hosts.delete(key);
  };
}

const listOf = (key: string): DocList | undefined => useDocEdits.getState().lists[key];

function setList(key: string, p: Partial<DocList>) {
  const cur = listOf(key);
  if (!cur) return;
  useDocEdits.setState((s) => ({ lists: { ...s.lists, [key]: { ...cur, ...p } } }));
  if ("edits" in p) syncTabCount(cur.tabId);
}

/** The tab's pending count, for the tab bar / status bar / quitting. */
function syncTabCount(tabId: string) {
  let n = 0;
  for (const l of Object.values(useDocEdits.getState().lists)) if (l.tabId === tabId) n += docEditCount(l.edits);
  const tab = useTabs.getState().tabs.find((t) => t.id === tabId);
  if ((tab?.kind === "collection" || tab?.kind === "mongo") && tab.unsaved !== n) {
    useTabs.getState().patchTab(tabId, { unsaved: n });
    reportUnsaved();
  }
}

/** Makes sure a list exists (the grid calls this when it shows editable documents). */
export function ensureList(key: string, tabId: string, source: DocSource) {
  const cur = listOf(key);
  if (cur && cur.source.database === source.database && cur.source.collection === source.collection) return;
  useDocEdits.setState((s) => ({
    lists: {
      ...s.lists,
      [key]: { tabId, source, edits: NO_DOC_EDITS, undo: [], redo: [], saving: false, saveError: null, saved: null },
    },
  }));
  syncTabCount(tabId);
}

/** Where the list's documents were read. */
function placeOf(key: string): Place | null {
  const i = /#(\d+)$/.exec(key);
  const tab = useTabs.getState().tabs.find((t) => t.id === (i ? key.slice(0, i.index) : key));
  if (tab?.kind === "mongo") return tab.results[Number(i?.[1])]?.result.place ?? null;
  return tab?.from ?? null;
}

/** Why the documents can't be changed: read elsewhere than where the connection leads now. */
export function listMoved(key: string, now?: Place): string | null {
  const i = /#(\d+)$/.exec(key);
  const tab = useTabs.getState().tabs.find((t) => t.id === (i ? key.slice(0, i.index) : key));
  if (!tab) return null;
  const place = placeOf(key);
  const moved = tab.kind === "mongo" ? resultMoved(tab, place ?? undefined, now) : tabMoved(tab, now);
  return moved ? movedWhy(place, tab.connId) : null;
}

/** Applies a change to the pending edits (one undo step). */
export function editDocs(key: string, fn: (e: DocEdits) => DocEdits) {
  const l = listOf(key);
  if (!l || l.saving) return;
  const edits = fn(l.edits);
  if (edits === l.edits) return;
  const moved = docEditCount(edits) > 0 ? listMoved(key) : null;
  // Only taking changes back is possible then.
  if (moved) return useUi.getState().showHint(moved);
  setList(key, { edits, undo: [...l.undo.slice(-199), l.edits], redo: [] });
}

export function undoDocs(key: string) {
  const l = listOf(key);
  if (!l || l.saving || l.undo.length === 0) return;
  setList(key, { edits: l.undo[l.undo.length - 1], undo: l.undo.slice(0, -1), redo: [...l.redo, l.edits] });
}

export function redoDocs(key: string) {
  const l = listOf(key);
  if (!l || l.saving || l.redo.length === 0) return;
  setList(key, { edits: l.redo[l.redo.length - 1], redo: l.redo.slice(0, -1), undo: [...l.undo, l.edits] });
}

/** 放弃全部改动 (⌘Z brings them back). */
export function discardDocs(key: string) {
  const l = listOf(key);
  if (!l || docEditCount(l.edits) === 0) return;
  editDocs(key, () => NO_DOC_EDITS);
  setList(key, { saveError: null });
}

export function dismissDocError(key: string) {
  setList(key, { saveError: null });
}

function connOf(tabId: string) {
  const tab = useTabs.getState().tabs.find((t) => t.id === tabId);
  const cfg = tab ? useConnections.getState().getConfig(tab.connId) : undefined;
  return { name: cfg?.name ?? "", prod: cfg?.environment === "prod" };
}

/** Deleting documents and removing fields: said in red before saving; "can't be undone" only
 *  when no backup is sure to be made. */
export function riskOf(e: DocEdits, plan: BackupPlan | null): string | null {
  const deletes = Object.keys(e.deletes).length;
  let unsets = 0;
  for (const [id, u] of Object.entries(e.updates)) {
    if (!(id in e.deletes)) unsets += Object.values(u.fields).filter(isUnset).length;
  }
  const parts: string[] = [];
  if (deletes) parts.push(tr("mongo.deleteDocuments", { deletes }));
  if (unsets) parts.push(tr("mongo.removeFields", { unsets }));
  return parts.length ? tr(plan && planLine(plan)?.tone === "ok" ? "mongo.saveWill" : "mongo.saveCantUndone", { parts: parts.join(tr("common.andSep")) }) : null;
}

/** What the save backs up first (1.15.0). */
function planOfSave(l: DocList, changes: DocChange[]): Promise<BackupPlan | null> {
  return useTabs
    .getState()
    .session(l.tabId, (sid) => planDocSave(sid, l.source.database, l.source.collection, changes))
    .catch(() => null);
}

function backupLines(plan: BackupPlan | null) {
  const line = planLine(plan);
  return { along: [], asks: line ? [line] : [] };
}

async function previewOf(l: DocList, changes: DocChange[]) {
  return api.mongoDocPreview(l.source.collection, changes);
}

/** Shows the commands a save would run. */
export async function previewDocs(key: string) {
  const l = listOf(key);
  if (!l) return;
  const { changes } = buildDocChanges(l.edits);
  if (changes.length === 0) return;
  const conn = connOf(l.tabId);
  try {
    const [statements, plan] = await Promise.all([previewOf(l, changes), planOfSave(l, changes)]);
    await showSqlPreview({
      statements,
      table: { database: l.source.database, schema: null, name: l.source.collection },
      connName: conn.name,
      prod: conn.prod,
      manual: false,
      mongo: true,
      risk: riskOf(l.edits, plan),
      backup: backupLines(plan),
    });
  } catch (e) {
    setList(key, { saveError: { ...toDbError(e), ref: null, row: null, conflict: false, appliedCount: 0 } });
  }
}

/**
 * Saves the pending edits of one list. Production, deletions and removed fields always show
 * the commands first (to confirm); elsewhere when the setting says so. `true` = saved.
 */
export async function saveDocs(key: string): Promise<boolean> {
  const l = listOf(key);
  if (!l) return true;
  if (l.saving) return false;
  const { changes, refs } = buildDocChanges(l.edits);
  if (changes.length === 0) return true;
  const moved = listMoved(key);
  if (moved) {
    setList(key, { saveError: { kind: "config", message: moved, ref: null, row: null, conflict: false, appliedCount: 0 } });
    return false;
  }
  const from = seenOf(placeOf(key));
  const conn = connOf(l.tabId);
  let preview = conn.prod || !!riskOf(l.edits, null);
  if (!preview) preview = await api.settingsGet().then((i) => i.settings.previewBeforeSave, () => false);
  if (preview) {
    let statements;
    try {
      statements = await previewOf(l, changes);
    } catch (e) {
      const err = toDbError(e);
      const at = (err.data as { change?: number } | undefined)?.change;
      const ref = typeof at === "number" ? (refs[at] ?? null) : null;
      setList(key, {
        saveError: { ...err, ref, row: ref ? describeDoc(l.edits, ref) : null, conflict: false, appliedCount: 0 },
      });
      return false;
    }
    if (statements.length === 0) {
      // Nothing really changed (e.g. a value typed back): nothing to run.
      editDocs(key, () => NO_DOC_EDITS);
      return true;
    }
    const plan = await planOfSave(l, changes);
    const ok = await showSqlPreview({
      statements,
      table: { database: l.source.database, schema: null, name: l.source.collection },
      connName: conn.name,
      prod: conn.prod,
      manual: false,
      confirm: tr("tabs.save"),
      mongo: true,
      risk: riskOf(l.edits, plan),
      backup: backupLines(plan),
    });
    if (!ok) return false;
  }
  setList(key, { saving: true, saveError: null, saved: null });
  const tabs = useTabs.getState();
  const host = hostOf(key);
  const applyDone = (applied: DocApplied[]) => {
    const cur = listOf(key);
    if (host && applied.length) host.setDocs(applySavedDocs(host.getDocs(), refs, applied, cur?.edits));
    if (applied.length) host?.recount?.();
    if (cur) setList(key, { edits: withoutApplied(cur.edits, refs, applied), undo: [], redo: [] });
  };
  try {
    const out = await tabs.session(l.tabId, (sid) =>
      api.mongoDocSave(sid, from, l.source.database, l.source.collection, changes),
    );
    applyDone(out.applied);
    // Everything ran (updates that changed nothing were left out by the backend).
    setList(key, { edits: NO_DOC_EDITS, undo: [], redo: [] });
    setList(key, { saving: false, saved: { statements: out.statements, elapsedMs: out.elapsedMs, at: Date.now() } });
    notifyHistory();
    return true;
  } catch (e) {
    const err = toDbError(e);
    const data = (err.data ?? {}) as { change?: number; conflict?: boolean; applied?: DocApplied[] };
    const applied = data.applied ?? [];
    const ref = typeof data.change === "number" ? (refs[data.change] ?? null) : null;
    const row = ref ? describeDoc(l.edits, ref) : null;
    applyDone(applied);
    setList(key, {
      saving: false,
      saveError: {
        ...err,
        ref,
        row,
        conflict: err.code === "DOC_CONFLICT" || err.code === "DOC_GONE",
        appliedCount: applied.length,
      },
    });
    notifyHistory();
    return false;
  }
}

/** After a conflict: write the document's changes over the other change. */
export async function forceSaveDoc(key: string, ref: DocRef) {
  const l = listOf(key);
  if (!l) return;
  setList(key, { edits: forceDoc(l.edits, ref.id), saveError: null });
  await saveDocs(key);
}

/** After a conflict: drop this document's changes (⌘Z brings them back) and read the page again. */
export function refreshConflictDoc(key: string, ref: DocRef) {
  editDocs(key, (e) => revertDocs(e, [ref.id]));
  setList(key, { saveError: null });
  hostOf(key)?.reload?.();
}

// ---- Tab-level hooks ---------------------------------------------------------------------

const keysOf = (tabId: string) =>
  Object.entries(useDocEdits.getState().lists)
    .filter(([, l]) => l.tabId === tabId)
    .map(([k]) => k);

/** The list ⌘Z etc. act on: the collection, or the query tab's active result. */
function activeKey(tabId: string): string {
  const tab = useTabs.getState().tabs.find((t) => t.id === tabId);
  return tab?.kind === "mongo" ? resultKey(tabId, tab.activeResult) : tabId;
}

docEditHooks.save = async (tabId) => {
  for (const key of keysOf(tabId)) {
    const l = listOf(key);
    if (l && docEditCount(l.edits) > 0 && !(await saveDocs(key))) return false;
  }
  return true;
};
docEditHooks.preview = async (tabId) => {
  const key = activeKey(tabId);
  const l = listOf(key);
  if (l && docEditCount(l.edits) > 0) return previewDocs(key);
  const other = keysOf(tabId).find((k) => docEditCount(listOf(k)!.edits) > 0);
  if (other) return previewDocs(other);
};
docEditHooks.discard = (tabId) => keysOf(tabId).forEach(discardDocs);
docEditHooks.undo = (tabId) => undoDocs(activeKey(tabId));
docEditHooks.redo = (tabId) => redoDocs(activeKey(tabId));
docEditHooks.close = (tabId) => {
  const keys = keysOf(tabId);
  if (keys.length === 0) return;
  useDocEdits.setState((s) => {
    const lists = { ...s.lists };
    for (const k of keys) delete lists[k];
    return { lists };
  });
  syncTabCount(tabId);
};
