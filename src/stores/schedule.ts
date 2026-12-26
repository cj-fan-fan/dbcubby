// Scheduled tasks in the main bundle (1.6.0): what is running (for the status bar chip), runs
// missed while the app was closed (the prompt loads on demand), the last failure, and a
// counter the panel watches to reload. The panel itself is a lazy tab.
import { listen } from "@tauri-apps/api/event";
import { create } from "zustand";

import { confirmAction } from "@/components/ui/confirm";
import { type Missed, type Progress, type RunningInfo, scheduleApi } from "@/lib/schedule";
import { tr } from "@/i18n";

export interface Failure {
  taskId: string;
  name: string;
  message: string;
  at: number;
}

interface ScheduleState {
  running: RunningInfo[];
  missed: Missed[];
  failure: Failure | null;
  /** Bumped on `schedule://changed`; the panel reloads when it changes. */
  version: number;
  init: () => void;
  dismissFailure: () => void;
  answerMissed: (run: string[]) => Promise<void>;
}

let started = false;

export const useSchedule = create<ScheduleState>((set) => ({
  running: [],
  missed: [],
  failure: null,
  version: 0,

  init: () => {
    if (started) return;
    started = true;
    const refreshRunning = () => void scheduleApi.running().then((running) => set({ running }), () => {});
    void listen("schedule://changed", () => {
      set((s) => ({ version: s.version + 1 }));
      refreshRunning();
    });
    void listen<Progress>("schedule://progress", (e) => {
      const p = e.payload;
      set((s) => ({ running: s.running.map((r) => (r.taskId === p.jobId ? { ...r, progress: p } : r)) }));
    });
    void listen<Missed[]>("schedule://missed", (e) => set({ missed: e.payload }));
    void listen<{ taskId: string; name: string; message: string }>("schedule://failed", (e) =>
      set({ failure: { ...e.payload, at: Date.now() } }),
    );
    refreshRunning();
    // Runs missed while the app was closed were found before the window listened.
    void scheduleApi.missed().then((missed) => {
      if (missed.length) set({ missed });
    }, () => {});
  },

  dismissFailure: () => set({ failure: null }),

  answerMissed: async (run) => {
    set({ missed: [] });
    await scheduleApi.answerMissed(run);
  },
}));

/** ⌘Q / the Dock's Quit while scheduled tasks run: ask, then stop them. `false` = keep running. */
export async function stopSchedulesBeforeQuit(): Promise<boolean> {
  const running = await scheduleApi.running().catch(() => useSchedule.getState().running);
  if (running.length === 0) return true;
  const ok = await confirmAction({
    title: tr("schedule.scheduledTasksRunning"),
    message: tr("schedule.quittingStopsUnfinishedBackupExport", { which: running.length > 1 ? tr("schedule.theseTasks", { runningCount: running.length }) : tr("schedule.it") }),
    detail: running.map((r) => r.name).join("\n"),
    confirmLabel: tr("schedule.stopQuit"),
    tone: "danger",
  });
  if (!ok) return false;
  for (const r of running) await scheduleApi.cancel(r.taskId).catch(() => false);
  const until = Date.now() + 5000;
  while (Date.now() < until) {
    const left = await scheduleApi.running().catch(() => []);
    if (left.length === 0) break;
    await new Promise((r) => setTimeout(r, 50));
  }
  return true;
}
