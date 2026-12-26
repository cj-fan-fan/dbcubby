// State of the table designers, one entry per designer tab: the table as read, the draft
// being edited, undo / redo, the DDL plan of the draft (refreshed as it changes) and saving.
// Loaded with the designer view (lazy), it plugs itself into the tabs store's hooks so
// closing a tab or quitting asks about unsaved structure changes.
import { writeText } from "@/lib/clipboard";
import { create } from "zustand";

import { notifySnapshotsChanged } from "@/lib/schemaSnapshot";
import { showDesignConfirm, showDesignResult, showPrecheck, showDdlText } from "@/components/design/dialogs";
import { confirmAction } from "@/components/ui/confirm";
import { api, toDbError } from "@/lib/api";
import {
  type Catalog,
  ddlCount,
  type DesignDialect,
  type DesignPlan,
  newIndex,
  newTable,
  normalized,
  rebaseDraft,
  type PlanRequest,
  sameDesign,
  type TableDesign,
  type TableStats,
} from "@/lib/design";
import { notifyHistory } from "@/lib/historyBus";
import type { DbError, TableRef } from "@/lib/types";

import { useConnections } from "./connections";
import { type DesignTab, designHooks, reportUnsaved, stuck, tabMoved, tabSeen, useTabs } from "./tabs";
import { tr } from "@/i18n";

export type Section = "columns" | "indexes" | "foreignKeys" | "constraints" | "options" | "ddl";
export const SECTIONS: { id: Section; label: string }[] = [
  { id: "columns", get label() { return tr("design.columns"); } },
  { id: "indexes", get label() { return tr("design.indexes"); } },
  { id: "foreignKeys", get label() { return tr("design.foreignKeys"); } },
  { id: "constraints", get label() { return tr("design.constraints"); } },
  { id: "options", get label() { return tr("design.options"); } },
  { id: "ddl", get label() { return tr("design.ddlPreview"); } },
];

export interface DesignState {
  loading: boolean;
  loadError: DbError | null;
  /** The table as read; `null` while creating a table. */
  original: TableDesign | null;
  draft: TableDesign | null;
  stats: TableStats | null;
  notes: string[];
  serverVersion: string;
  catalog: Catalog | null;
  undo: TableDesign[];
  redo: TableDesign[];
  /** Typing in one field is one undo step: the field's key and when it was last edited. */
  lastEdit: { key: string; at: number } | null;
  section: Section;
  /** Selected item (column / index / foreign key / constraint id). */
  selected: string | null;
  plan: DesignPlan | null;
  planError: DbError | null;
  planning: boolean;
  /** PostgreSQL USING expressions by column id. */
  using: Record<string, string>;
  saving: boolean;
  /** Columns of tables a foreign key references, by `schema\u0001table`. */
  refColumns: Record<string, string[]>;
}

const EMPTY: DesignState = {
  loading: true,
  loadError: null,
  original: null,
  draft: null,
  stats: null,
  notes: [],
  serverVersion: "",
  catalog: null,
  undo: [],
  redo: [],
  lastEdit: null,
  section: "columns",
  selected: null,
  plan: null,
  planError: null,
  planning: false,
  using: {},
  saving: false,
  refColumns: {},
};

export const useDesign = create<{ byTab: Record<string, DesignState> }>(() => ({ byTab: {} }));

export function designOf(tabId: string): DesignState {
  return useDesign.getState().byTab[tabId] ?? EMPTY;
}

function patch(tabId: string, p: Partial<DesignState>) {
  useDesign.setState((s) => ({ byTab: { ...s.byTab, [tabId]: { ...(s.byTab[tabId] ?? EMPTY), ...p } } }));
}

function tabOf(tabId: string): DesignTab | undefined {
  const t = useTabs.getState().tabs.find((x) => x.id === tabId);
  return t?.kind === "design" ? t : undefined;
}

export function dialectOf(tab: DesignTab): DesignDialect {
  return (useConnections.getState().getConfig(tab.connId)?.kind ?? "sqlite") as DesignDialect;
}

export function isDirty(tabId: string): boolean {
  const d = useDesign.getState().byTab[tabId];
  if (!d?.draft) return false;
  // A new table counts once it has a name or an edit (an untouched one closes without asking).
  if (!d.original) return d.undo.length > 0 || d.draft.name.trim() !== "";
  return !sameDesign(d.original, d.draft);
}

/** Changes counted for the unsaved prompt and the tab's dot. */
function unsaved(tabId: string): number {
  if (!isDirty(tabId)) return 0;
  const d = designOf(tabId);
  return Math.max(1, d.plan?.changes.length ?? 1);
}

/** Puts the unsaved count on the tab (tab bar, close / quit prompts). */
function syncUnsaved(tabId: string) {
  const tab = tabOf(tabId);
  if (!tab) return;
  const n = unsaved(tabId);
  if (tab.unsaved !== n) useTabs.getState().patchTab(tabId, { unsaved: n });
}

// ---- Loading --------------------------------------------------------------------------------

/** Reads the table (or starts a new one) and the dropdowns' catalog. */
export async function loadDesign(tabId: string) {
  const tab = tabOf(tabId);
  if (!tab) return;
  patch(tabId, { loading: true, loadError: null });
  const tabs = useTabs.getState();
  try {
    const catalog = await tabs.inSession(tabId, (sid) => api.designCatalog(sid, tab.table.database), { retryRead: true });
    if (tab.isNew) {
      const draft = designOf(tabId).draft ?? newTable(dialectOf(tab), "", catalog);
      patch(tabId, { loading: false, catalog, draft, original: null, serverVersion: "" });
    } else {
      const loaded = await tabs.inSession(tabId, (sid) => api.designLoad(sid, tab.table), { retryRead: true });
      patch(tabId, {
        loading: false,
        catalog,
        original: loaded.design,
        draft: loaded.design,
        stats: loaded.stats,
        notes: loaded.notes,
        serverVersion: loaded.serverVersion,
        undo: [],
        redo: [],
        lastEdit: null,
        using: {},
        plan: null,
        planError: null,
      });
    }
    schedulePlan(tabId, 0);
    syncUnsaved(tabId);
    applyProposal(tabId);
  } catch (e) {
    patch(tabId, { loading: false, loadError: toDbError(e) });
  }
}

// ---- Proposals from execution plans ---------------------------------------------------------

const proposals = new Map<string, { columns?: string[]; focus?: string }>();

/**
 * Shows the 索引 section with an index on `columns` added to the draft (one undo step; nothing
 * runs until the user saves), or with the existing index `focus` selected. Columns the table
 * does not have are left out. Waits for a designer that is still loading.
 */
export function proposeIndex(tabId: string, p: { columns?: string[]; focus?: string }) {
  proposals.set(tabId, p);
  const d = designOf(tabId);
  if (d.draft && !d.loading) applyProposal(tabId);
}

function applyProposal(tabId: string) {
  const p = proposals.get(tabId);
  const draft = designOf(tabId).draft;
  if (!p || !draft) return;
  proposals.delete(tabId);
  setSection(tabId, "indexes");
  if (p.focus) {
    const ix = draft.indexes.find((i) => i.name === p.focus);
    if (ix) select(tabId, ix.id);
    return;
  }
  const byName = new Map(draft.columns.map((c) => [c.name.toLowerCase(), c]));
  const cols = (p.columns ?? []).flatMap((n) => byName.get(n.toLowerCase()) ?? []);
  if (cols.length === 0) return;
  const taken = new Set(draft.indexes.map((i) => i.name.toLowerCase()));
  const base = `${draft.name || "t"}_${cols.map((c) => c.name).join("_")}_idx`.slice(0, 60);
  let name = base;
  for (let i = 2; taken.has(name.toLowerCase()); i++) name = `${base}${i}`;
  const ix = { ...newIndex(draft, cols[0].id), name, parts: cols.map((c) => ({ column: c.id })) };
  editDesign(tabId, (t) => ({ ...t, indexes: [...t.indexes, ix] }));
  select(tabId, ix.id);
}

/** ⌘R: reads the table again (asks before dropping unsaved changes). */
export async function reloadDesign(tabId: string) {
  const tab = tabOf(tabId);
  // Read elsewhere than where the connection leads now: asks for both cases at once.
  if (tab && stuck(tabId)) return useTabs.getState().readFromNow(tabId);
  if (!tab || tab.isNew) return;
  if (isDirty(tabId)) {
    const ok = await confirmAction({
      title: tr("design.reloadTableStructure"),
      message: tr("design.structureChangesArentSavedLost"),
      confirmLabel: tr("design.discardChangesReload"),
      tone: "danger",
    });
    if (!ok) return;
  }
  await loadDesign(tabId);
}

// ---- Editing --------------------------------------------------------------------------------

/**
 * Applies `fn` to the draft. `key` names the field being typed in: edits of the same field
 * within a moment are one undo step.
 */
export function editDesign(tabId: string, fn: (t: TableDesign) => TableDesign, key?: string) {
  const d = designOf(tabId);
  if (!d.draft || d.saving) return;
  const next = fn(d.draft);
  if (next === d.draft || stuck(tabId)) return;
  const now = Date.now();
  const coalesce = !!key && d.lastEdit?.key === key && now - d.lastEdit.at < 1200;
  patch(tabId, {
    draft: next,
    undo: coalesce ? d.undo : [...d.undo.slice(-199), d.draft],
    redo: [],
    lastEdit: key ? { key, at: now } : null,
  });
  schedulePlan(tabId);
  syncUnsaved(tabId);
}

export function undoDesign(tabId: string) {
  const d = designOf(tabId);
  if (!d.draft || d.undo.length === 0 || d.saving) return;
  patch(tabId, { draft: d.undo[d.undo.length - 1], undo: d.undo.slice(0, -1), redo: [...d.redo, d.draft], lastEdit: null });
  schedulePlan(tabId);
  syncUnsaved(tabId);
}

export function redoDesign(tabId: string) {
  const d = designOf(tabId);
  if (!d.draft || d.redo.length === 0 || d.saving) return;
  patch(tabId, { draft: d.redo[d.redo.length - 1], redo: d.redo.slice(0, -1), undo: [...d.undo, d.draft], lastEdit: null });
  schedulePlan(tabId);
  syncUnsaved(tabId);
}

export function setSection(tabId: string, section: Section) {
  patch(tabId, { section, selected: designOf(tabId).section === section ? designOf(tabId).selected : null });
  if (section === "ddl") schedulePlan(tabId, 0);
}

export function select(tabId: string, id: string | null) {
  patch(tabId, { selected: id });
}

export function setUsing(tabId: string, columnId: string, expr: string) {
  // Part of what is saved, as the draft is: it doesn't change while a save is under way.
  if (designOf(tabId).saving) return;
  patch(tabId, { using: { ...designOf(tabId).using, [columnId]: expr } });
  schedulePlan(tabId);
}

/** Columns of a table a foreign key may reference (cached per designer). */
export async function loadRefColumns(tabId: string, schema: string | null, table: string): Promise<string[]> {
  const tab = tabOf(tabId);
  if (!tab || !table) return [];
  const key = `${schema ?? ""}\u0001${table}`;
  const cached = designOf(tabId).refColumns[key];
  if (cached) return cached;
  // A self-reference: the draft's own columns (a new table's are not in the database yet).
  const draft = designOf(tabId).draft;
  if (draft && table === draft.name && (schema ?? null) === (tab.table.schema ?? null)) return draft.columns.map((c) => c.name);
  try {
    const ref: TableRef = { database: tab.table.database, schema: schema ?? tab.table.schema ?? null, name: table };
    const cols = await useTabs.getState().inSession(tabId, (sid) => api.designRefColumns(sid, ref), { retryRead: true });
    patch(tabId, { refColumns: { ...designOf(tabId).refColumns, [key]: cols } });
    return cols;
  } catch {
    return [];
  }
}

// ---- Planning -------------------------------------------------------------------------------

const timers = new Map<string, number>();
const planSeq = new Map<string, number>();

function request(tabId: string): PlanRequest | null {
  const tab = tabOf(tabId);
  const d = designOf(tabId);
  if (!tab || !d.draft) return null;
  return {
    table: { ...tab.table, name: d.original?.name ?? "" },
    original: d.original,
    edited: normalized(d.draft),
    using: d.using,
    rows: d.stats?.rows ?? null,
  };
}

/** Plans the draft a moment after the last edit (the DDL preview and the save button follow it). */
export function schedulePlan(tabId: string, delay = 250) {
  window.clearTimeout(timers.get(tabId));
  timers.set(tabId, window.setTimeout(() => void refreshPlan(tabId), delay));
}

/** Plans `req` (the draft as it is now unless given) and shows the plan. */
export async function refreshPlan(tabId: string, req: PlanRequest | null = request(tabId)): Promise<DesignPlan | null> {
  const of = tabOf(tabId);
  // The plan shown stays: it is of the table as read.
  if (!req || !of || tabMoved(of)) return null;
  const seq = (planSeq.get(tabId) ?? 0) + 1;
  planSeq.set(tabId, seq);
  patch(tabId, { planning: true });
  try {
    const plan = await useTabs.getState().inSession(tabId, (sid) => api.designPlan(sid, req), { retryRead: true });
    if (planSeq.get(tabId) === seq) patch(tabId, { plan, planError: null, planning: false });
    syncUnsaved(tabId);
    return plan;
  } catch (e) {
    if (planSeq.get(tabId) === seq) patch(tabId, { planError: toDbError(e), planning: false });
    return null;
  }
}

// ---- Saving ---------------------------------------------------------------------------------

/**
 * Saves the draft: plan → precheck of the data → confirmation (production, dangerous
 * changes, MySQL, SQLite rebuilds) → run. Returns whether the table now matches the draft.
 *
 * Marked as saving at once, before the plan: working it out may take the server a moment, and a
 * second click or ⌘S meanwhile would save again (its DDL failing after the first went through,
 * and the designer saying the save didn't finish and the table is unchanged). The draft doesn't
 * change meanwhile either (edits, undo and USING wait while saving), and what runs is the request
 * the plan was made of.
 */
export async function saveDesign(tabId: string): Promise<boolean> {
  const tab = tabOf(tabId);
  const d = designOf(tabId);
  if (!tab || !d.draft || d.saving || stuck(tabId)) return false;
  patch(tabId, { saving: true });
  window.clearTimeout(timers.get(tabId));
  try {
    const req = request(tabId)!;
    const plan = await refreshPlan(tabId, req);
    if (!plan || plan.errors.length) {
      patch(tabId, { section: "ddl" });
      return false;
    }
    if (ddlCount(plan) === 0) return true;
    const cfg = useConnections.getState().getConfig(tab.connId);
    const prod = cfg?.environment === "prod";
    const dialect = dialectOf(tab);
    const tableName = req.original?.name || req.edited.name;

    if (req.original) {
      const checks = await useTabs.getState().inSession(tabId, (sid) => api.designPrecheck(sid, req));
      if (checks.length && !(await showPrecheck({ checks, table: tableName }))) return false;
    }
    const mustConfirm = prod || plan.dangerous || dialect === "mysql" || plan.mode === "rebuild";
    // 1.12.0: an existing table is backed up first (with data when the change loses data).
    const original = req.original;
    const backup =
      mustConfirm && original && cfg
        ? await import("@/lib/backup")
            .then(async (m) => {
              const target = { ...m.targetOf(cfg.kind, { ...tab.table, name: original.name }), effect: plan.dangerous ? ("data" as const) : ("structure" as const) };
              return m.planLines([await m.planForTables(tab.connId, tab.table.database, "design", [target])]);
            })
            .catch(() => [])
        : [];
    if (
      mustConfirm &&
      !(await showDesignConfirm({
        plan,
        dialect,
        prod,
        connName: cfg?.name ?? "",
        table: { ...tab.table, name: tableName },
        typeToConfirm: prod && plan.dangerous ? tableName : null,
        backup,
      }))
    ) {
      return false;
    }
    const saved = await useTabs.getState().inSession(tabId, (sid) => api.designApply(sid, tabSeen(tab), req));
    notifyHistory();
    if (saved.snapshot) notifySnapshotsChanged();
    if (saved.snapshotError) {
      void confirmAction({ title: tr("design.couldntSaveSchemaSnapshotAutomatical"), message: saved.snapshotError, detail: tr("design.structureChangeItselfWentThrough"), confirmLabel: tr("common.close") });
    }
    const o = saved.outcome;
    const ranSomething = o.steps.some((s) => s.status === "done");
    if (o.ok || (!o.rolledBack && ranSomething)) await afterChange(tabId, req);
    if (!o.ok) {
      // MySQL stopped halfway: what ran stays and afterChange read the table again; the
      // changes that did not run go back into the designer, to fix and save again.
      if (!o.rolledBack && ranSomething && req.original) keepPending(tabId, req.original, req.edited);
      await showDesignResult({ saved, dialect, table: tableName });
      return false;
    }
    return true;
  } catch (e) {
    await confirmAction({ title: tr("design.couldntSaveTableStructure"), message: toDbError(e).message, detail: toDbError(e).hint ?? undefined, confirmLabel: tr("common.close") });
    return false;
  } finally {
    patch(tabId, { saving: false });
    syncUnsaved(tabId);
  }
}

/** After DDL ran: read the table again, refresh the sidebar, autocompletion and data tabs. */
async function afterChange(tabId: string, req: PlanRequest) {
  const tab = tabOf(tabId);
  if (!tab) return;
  const newName = req.edited.name;
  const conns = useConnections.getState();
  const tabs = useTabs.getState();
  if (tab.isNew) {
    tabs.patchTab(tabId, { isNew: false, title: newName, table: { ...tab.table, name: newName } });
  } else if (newName !== tab.table.name) {
    tabs.patchTab(tabId, { title: newName, table: { ...tab.table, name: newName } });
  }
  const existing = !tab.isNew;
  await loadDesign(tabId);
  void conns.refresh(tab.connId, tab.table.database, tab.table.schema ?? null);
  if (existing) await tabs.tableChanged(tab.connId, tab.table, newName);
}

/** Puts the draft's changes that did not run on top of the table as read again. */
function keepPending(tabId: string, before: TableDesign, wanted: TableDesign) {
  const now = designOf(tabId).original;
  if (!now) return;
  const draft = rebaseDraft(before, wanted, now);
  if (sameDesign(draft, now)) return;
  patch(tabId, { draft, undo: [], redo: [], lastEdit: null });
  schedulePlan(tabId, 0);
  syncUnsaved(tabId);
}

export function discardDesign(tabId: string) {
  const d = designOf(tabId);
  const tab = tabOf(tabId);
  if (!tab) return;
  const draft = d.original ?? newTable(dialectOf(tab), "", d.catalog);
  patch(tabId, { draft, undo: [], redo: [], lastEdit: null, using: {} });
  schedulePlan(tabId, 0);
  syncUnsaved(tabId);
}

// ---- DDL ------------------------------------------------------------------------------------

/** The table's DDL as the database prints it (the draft's CREATE TABLE for a new table). */
export async function tableDdl(tabId: string): Promise<string> {
  const tab = tabOf(tabId);
  if (!tab) return "";
  if (tab.isNew) {
    const plan = (await refreshPlan(tabId)) ?? designOf(tabId).plan;
    return plan ? plan.statements.filter((s) => s.role === "ddl").map((s) => `${s.sql};`).join("\n") : "";
  }
  return useTabs.getState().inSession(tabId, (sid) => api.designDdl(sid, tab.table), { retryRead: true });
}

export async function viewDdl(tabId: string) {
  const tab = tabOf(tabId);
  if (!tab) return;
  try {
    const text = await tableDdl(tabId);
    await showDdlText({ title: tr("design.ddl", { title: tab.title || tr("layout.newTable") }), text });
  } catch (e) {
    await confirmAction({ title: tr("design.couldntReadDDL"), message: toDbError(e).message, confirmLabel: tr("common.close") });
  }
}

export async function copyDdl(tabId: string): Promise<boolean> {
  try {
    const text = await tableDdl(tabId);
    await writeText(text).catch(() => navigator.clipboard?.writeText(text));
    return true;
  } catch {
    return false;
  }
}

export function closeDesign(tabId: string) {
  window.clearTimeout(timers.get(tabId));
  timers.delete(tabId);
  planSeq.delete(tabId);
  useDesign.setState((s) => {
    const byTab = { ...s.byTab };
    delete byTab[tabId];
    return { byTab };
  });
  reportUnsaved();
}

designHooks.busy = (id) => designOf(id).saving || designOf(id).loading;
designHooks.save = saveDesign;
designHooks.discard = discardDesign;
designHooks.close = closeDesign;
designHooks.readAgain = (id) => {
  patch(id, { refColumns: {}, plan: null, planError: null });
  return loadDesign(id);
};
