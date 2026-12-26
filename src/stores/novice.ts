// 新手界面 (1.15.0): the interface mode and its switches (docs/novice.md). The mode only decides
// which entry points show and how texts are worded; no protection depends on it, and the
// backend never looks at it (except to put the native menu's professional items under 更多).
import { create } from "zustand";

import { api } from "@/lib/api";
import type { ConnectionConfig, LabelsOut, NoviceView, TableDisplay, UiMode } from "@/lib/types";

/** Tables whose rows' names this account may not read, by connection, kept until the table or
 *  the connection is refreshed: scrolling doesn't ask again (1.15.0). */
const fkDenied = new Map<string, Map<string, LabelsOut>>();
export function fkDeniedFor(connId: string, database: string, ref: string): LabelsOut | undefined {
  return fkDenied.get(connId)?.get(`${database}\u0000${ref}`);
}
export function noteFkDenied(connId: string, database: string, ref: string, out: LabelsOut): void {
  const m = fkDenied.get(connId) ?? new Map<string, LabelsOut>();
  m.set(`${database}\u0000${ref}`, out);
  fkDenied.set(connId, m);
}
export function forgetFkDenied(connId: string): void {
  fkDenied.delete(connId);
}

interface NoviceState {
  loaded: boolean;
  mode: UiMode;
  /** Show 「你熟悉数据库吗？」 (a fresh install that hasn't answered). */
  ask: boolean;
  glossary: boolean;
  plainInFull: boolean;
  confirmSummaryInFull: boolean;
  fkLabels: Record<string, boolean>;
  plainValues: Record<string, boolean>;
  sampleConn: string | null;
  /** Simple mode: table tabs whose 「编辑」 was clicked. */
  editing: Record<string, true>;
  /** The glossary panel: open, on this term (or the list). */
  glossaryOpen: { term: string | null } | null;
  /** 「更多功能」 panel. */
  moreOpen: boolean;
  /** Display rules per `conn\u0000database` (loaded on first use). */
  displays: Record<string, TableDisplay[]>;
  loadDisplays: (connId: string, database: string, force?: boolean) => Promise<void>;
  setTableDisplay: (connId: string, database: string, entry: TableDisplay) => Promise<void>;
  apply: (v: NoviceView | null | undefined) => void;
  setMode: (mode: UiMode, answered?: boolean) => Promise<void>;
  setSwitch: (patch: Partial<Pick<NoviceView, "glossary" | "plainInFull" | "confirmSummaryInFull">>) => Promise<void>;
  setFkLabels: (connId: string, on: boolean | null) => Promise<void>;
  setPlainValues: (connId: string, on: boolean | null) => Promise<void>;
  setEditing: (tabId: string, on: boolean) => void;
  openGlossary: (term?: string | null) => void;
  closeGlossary: () => void;
  setMoreOpen: (open: boolean) => void;
}

export const useNovice = create<NoviceState>((set, get) => ({
  loaded: false,
  mode: "full",
  ask: false,
  glossary: true,
  plainInFull: true,
  confirmSummaryInFull: true,
  fkLabels: {},
  plainValues: {},
  sampleConn: null,
  editing: {},
  glossaryOpen: null,
  moreOpen: false,
  displays: {},
  apply: (v) => {
    if (!v) return set({ loaded: true });
    set({
      loaded: true,
      mode: v.mode === "simple" ? "simple" : "full",
      ask: v.ask,
      glossary: v.glossary,
      plainInFull: v.plainInFull,
      confirmSummaryInFull: v.confirmSummaryInFull,
      fkLabels: v.fkLabels ?? {},
      plainValues: v.plainValues ?? {},
      sampleConn: v.sampleConn ?? null,
    });
  },
  setMode: async (mode, answered = false) => {
    // Shown at once; the file and the native menu follow.
    set({ mode, ...(answered ? { ask: false } : {}) });
    get().apply(await api.noviceSet({ mode, answered }));
  },
  setSwitch: async (patch) => {
    set(patch);
    get().apply(await api.noviceSet(patch));
  },
  setFkLabels: async (connId, on) => {
    get().apply(await api.noviceSetFkLabels(connId, on));
  },
  setPlainValues: async (connId, on) => {
    get().apply(await api.noviceSetPlainValues(connId, on));
  },
  setEditing: (tabId, on) =>
    set((s) => {
      const editing = { ...s.editing };
      if (on) editing[tabId] = true;
      else delete editing[tabId];
      return { editing };
    }),
  openGlossary: (term = null) => set({ glossaryOpen: { term } }),
  closeGlossary: () => set({ glossaryOpen: null }),
  setMoreOpen: (moreOpen) => set({ moreOpen }),
  loadDisplays: async (connId, database, force = false) => {
    const k = `${connId}\u0000${database}`;
    if (!force && (k in get().displays || loadingDisplays.has(k))) return;
    loadingDisplays.add(k);
    try {
      const list = await api.displayGet(connId, database);
      set((s) => ({ displays: { ...s.displays, [k]: list } }));
    } catch {
      // Unreadable (or a later version's file): shown without rules.
      set((s) => ({ displays: { ...s.displays, [k]: [] } }));
    } finally {
      loadingDisplays.delete(k);
    }
  },
  setTableDisplay: async (connId, database, entry) => {
    const list = await api.displaySetTable(connId, database, entry);
    set((s) => ({ displays: { ...s.displays, [`${connId}\u0000${database}`]: list } }));
  },
}));

const loadingDisplays = new Set<string>();

export const isSimple = () => useNovice.getState().mode === "simple";

/** Whether a connection shows the names its foreign keys point at: its own switch, else on in
 *  simple mode except on production, off in full mode (the backend checks the same:
 *  `novice::fk_labels_default`). */
export function fkLabelsOn(s: Pick<NoviceState, "fkLabels" | "mode">, cfg: Pick<ConnectionConfig, "id" | "environment"> | undefined): boolean {
  if (!cfg) return false;
  return s.fkLabels[cfg.id] ?? (s.mode === "simple" && cfg.environment !== "prod");
}

/** Whether a connection shows values in plain words (value meanings, display rules): its own
 *  switch, else on in simple mode and off in full mode — 1.14.0's grid, where a value's
 *  meaning shows on hover. */
export function plainValuesOn(s: Pick<NoviceState, "plainValues" | "mode">, cfg: Pick<ConnectionConfig, "id"> | undefined): boolean {
  if (!cfg) return false;
  return s.plainValues[cfg.id] ?? s.mode === "simple";
}

/** Terms are explained in this mode (simple mode: on unless switched off). */
export function glossaryOn(s: Pick<NoviceState, "glossary">): boolean {
  return s.glossary;
}

/** The plain-language line under a raw error is shown. */
export function plainShown(s: Pick<NoviceState, "mode" | "plainInFull">): boolean {
  return s.mode === "simple" || s.plainInFull;
}

/** The plain-language summary at the top of a confirmation is shown. */
export function confirmSummaryShown(s: Pick<NoviceState, "mode" | "confirmSummaryInFull">): boolean {
  return s.mode === "simple" || s.confirmSummaryInFull;
}
