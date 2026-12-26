// Notes in the main bundle (1.8.0): a short form of each database's notes (first lines of
// table notes, one line per noted column, value meanings, terms) for the sidebar tooltips,
// the completion popup, the grid's value tooltips and ⌘K; and the number of proposals from
// agents waiting for the owner. Loaded per database on first use; reloaded when notes change.
import { listen } from "@tauri-apps/api/event";
import { create } from "zustand";

import { BriefIndex, notesApi } from "@/lib/notes";
import { tr } from "@/i18n";

interface NotesState {
  /** `connId\0database` → the index (absent: not loaded; `null`: loading or failed). */
  briefs: Record<string, BriefIndex | null>;
  proposals: number;
  /** Bumped when any notes change (open note pages reload). */
  version: number;
  init: () => void;
  /** The loaded brief, or `undefined` (and a load starts). */
  brief: (connId: string, database: string) => BriefIndex | undefined;
  load: (connId: string, database: string) => Promise<BriefIndex | null>;
  refreshProposals: () => Promise<void>;
}

const key = (connId: string, database: string) => `${connId}\u0000${database}`;
let started = false;

export const useNotes = create<NotesState>((set, get) => ({
  briefs: {},
  proposals: 0,
  version: 0,

  init: () => {
    if (started) return;
    started = true;
    void listen<{ connId: string; database: string }>("notes-changed", (e) => {
      const k = key(e.payload.connId, e.payload.database);
      const had = k in get().briefs;
      set((s) => {
        const briefs = { ...s.briefs };
        // Deleted connection (empty database): forget all its briefs.
        if (!e.payload.database) for (const b of Object.keys(briefs)) if (b.startsWith(`${e.payload.connId}\u0000`)) delete briefs[b];
        delete briefs[k];
        return { briefs, version: s.version + 1 };
      });
      if (had) void get().load(e.payload.connId, e.payload.database);
    });
    // A damaged notes file was set aside (told once per file).
    void listen<{ files: string[] }>("notes-damaged", (e) => {
      void import("@/components/ui/confirm").then(({ confirmAction }) =>
        confirmAction({
          title: tr("notes.databaseNotesFileDamaged"),
          message: tr("notes.fileBelowCouldntReadWas"),
          detail: e.payload.files.join("\n"),
          confirmLabel: tr("tabs.got"),
        }),
      );
    });
    void listen("notes-proposals", () => {
      void get().refreshProposals();
      set((s) => ({ version: s.version + 1 }));
    });
    void get().refreshProposals();
  },

  brief: (connId, database) => {
    const k = key(connId, database);
    const b = get().briefs[k];
    if (b === undefined) void get().load(connId, database);
    return b ?? undefined;
  },

  load: async (connId, database) => {
    const k = key(connId, database);
    set((s) => ({ briefs: { ...s.briefs, [k]: s.briefs[k] ?? null } }));
    try {
      const idx = new BriefIndex(await notesApi.brief(connId, database));
      set((s) => ({ briefs: { ...s.briefs, [k]: idx } }));
      return idx;
    } catch {
      return null;
    }
  },

  refreshProposals: async () => {
    const n = await notesApi.proposalCount().catch(() => null);
    if (n !== null) set({ proposals: n });
  },
}));
