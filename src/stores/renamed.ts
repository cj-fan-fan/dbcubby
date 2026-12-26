// 1.15.1: "DB Client" is called DBCubby now. Whether the old app is still there (said once) and
// whether it is open next to this one (src-tauri/src/renamed.rs).
import { invoke } from "@/lib/invoke";
import { listen } from "@tauri-apps/api/event";
import { create } from "zustand";

import type { AgentTool } from "@/lib/agent";

export interface RenamedView {
  oldName: string;
  /** Where the old app is; empty: none, or the note was closed before. */
  paths: string[];
  /** AI tools that still start the old app. */
  tools: AgentTool[];
  running: boolean;
}

interface RenamedState {
  view: RenamedView | null;
  load: () => Promise<void>;
  setRunning: (running: boolean) => void;
  /** Closes the note for good. */
  dismiss: () => void;
  /** Reads once, well after start, and listens for the old app being opened. */
  init: () => void;
}

export const useRenamed = create<RenamedState>((set, get) => ({
  view: null,
  load: async () => {
    try {
      set({ view: await invoke<RenamedView>("renamed_get") });
    } catch {
      // Only a note: nothing to say when it can't be read.
    }
  },
  setRunning: (running) => {
    const view = get().view;
    if (view) set({ view: { ...view, running } });
    else if (running) void get().load();
  },
  dismiss: () => {
    const view = get().view;
    if (view) set({ view: { ...view, paths: [], tools: [] } });
    void invoke("renamed_dismiss").catch(() => {});
  },
  init: () => {
    window.setTimeout(() => void get().load(), 2000);
    void listen<boolean>("renamed-running", (e) => get().setRunning(e.payload));
  },
}));

export const renamedShown = (v: RenamedView | null): boolean => !!v && (v.running || v.paths.length > 0);
