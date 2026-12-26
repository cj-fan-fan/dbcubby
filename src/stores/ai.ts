// Which tabs show the AI bar (⌘I) or the 核对 panel (1.9.0). The views themselves load on
// first use; this store is all the main bundle carries.
import { create } from "zustand";

export type BarTask = "generate" | "fix" | "explain" | "slow";

export interface BarRequest {
  task: BarTask;
  /** Changes on every request, so asking again re-focuses / re-runs. */
  nonce: number;
  /** 帮我改: the failed statement, where it is, and the error. */
  fix?: { sql: string; from: number; to: number; error: string };
}

interface AiUiState {
  bars: Record<string, BarRequest | undefined>;
  checks: Record<string, number | undefined>;
  openBar: (tabId: string, task: BarTask, fix?: BarRequest["fix"]) => void;
  closeBar: (tabId: string) => void;
  openCheck: (tabId: string) => void;
  closeCheck: (tabId: string) => void;
}

let nonce = 0;

export const useAiUi = create<AiUiState>((set) => ({
  bars: {},
  checks: {},
  openBar: (tabId, task, fix) => set((s) => ({ bars: { ...s.bars, [tabId]: { task, nonce: ++nonce, fix } } })),
  closeBar: (tabId) => set((s) => ({ bars: { ...s.bars, [tabId]: undefined } })),
  openCheck: (tabId) => set((s) => ({ checks: { ...s.checks, [tabId]: ++nonce } })),
  closeCheck: (tabId) => set((s) => ({ checks: { ...s.checks, [tabId]: undefined } })),
}));
