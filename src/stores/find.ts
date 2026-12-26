// Find in Database (1.17.0): whether the panel is open and where it searches. The panel itself
// (and its results) is loaded on first use and dropped when closed.
import { create } from "zustand";

export interface FindTarget {
  connId: string;
  /** PostgreSQL / MySQL / MongoDB database, SQLite `main`, Redis `db3`. */
  database: string | null;
  /** PostgreSQL: one schema; `null` = the whole database. */
  schema: string | null;
}

interface FindState {
  target: FindTarget | null;
  /** Bumped by each open, so opening again from elsewhere moves the panel there. */
  seq: number;
  open: (target: FindTarget) => void;
  close: () => void;
}

/** How wide the panel opens. In a window of 1024 it took 340 of the 760 beside the sidebar and
 * squeezed the tab in the middle (1.17.0 Windows walk): narrower there, still draggable. */
export function findPanelWidth(windowWidth: number): number {
  return windowWidth < 1200 ? 270 : 340;
}

export const useFind = create<FindState>((set) => ({
  target: null,
  seq: 0,
  open: (target) => set((s) => ({ target, seq: s.seq + 1 })),
  close: () => set({ target: null }),
}));
