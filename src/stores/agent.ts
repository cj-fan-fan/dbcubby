// AI agents in the main bundle (1.7.0): the service status (status bar chip), approvals
// waiting for the owner (the lazy approval window opens while there are any), the last call,
// and a counter the activity panel watches to reload.
import { listen } from "@tauri-apps/api/event";
import { create } from "zustand";

import { type ActivityEvent, agentApi, type AgentStatus, type ApprovalEvent, type ApprovalView } from "@/lib/agent";

interface AgentState {
  status: AgentStatus | null;
  approvals: ApprovalView[];
  last: ActivityEvent | null;
  /** Bumped on every logged call; the activity panel reloads when it changes. */
  version: number;
  init: () => void;
  refresh: () => Promise<void>;
  setStatus: (s: AgentStatus) => void;
}

let started = false;

export const useAgent = create<AgentState>((set, get) => ({
  status: null,
  approvals: [],
  last: null,
  version: 0,

  init: () => {
    if (started) return;
    started = true;
    void listen<AgentStatus>("agent-status", (e) => set({ status: e.payload }));
    void listen<ApprovalEvent>("agent-approval", (e) => {
      const p = e.payload;
      if (p.type === "new") set((s) => ({ approvals: [...s.approvals.filter((a) => a.id !== p.approval.id), p.approval] }));
      else set((s) => ({ approvals: s.approvals.filter((a) => a.id !== p.id) }));
    });
    void listen<ActivityEvent>("agent-activity", (e) => set((s) => ({ last: e.payload, version: s.version + 1 })));
    void get().refresh();
    // Dedicated accounts whose grants fell behind (new tables, changed marks): checked now
    // and every few minutes, shown on the status bar chip.
    const scan = () => {
      if (get().status?.enabled) void agentApi.accountSyncScan().catch(() => {});
    };
    window.setTimeout(scan, 5_000);
    window.setInterval(scan, 5 * 60_000);
    // Approvals asked before the window listened (the app was started by an agent).
    void agentApi.approvals().then((approvals) => {
      if (approvals.length) set({ approvals });
    }, () => {});
  },

  refresh: async () => {
    const status = await agentApi.status().catch(() => null);
    if (status) set({ status });
  },

  setStatus: (status) => set({ status }),
}));
