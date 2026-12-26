// 结果对比: which result the compare dialog starts from (the dialog itself loads on demand).
import { create } from "zustand";

import type { QueryResult } from "@/lib/types";

import { type QueryTab, useTabs } from "./tabs";
import { locale, tr } from "@/i18n";

/** A result of a query tab: one of the last run's (`index`) or a pinned one (`pin`). */
export interface ResultRef {
  tabId: string;
  index?: number;
  pin?: string;
}

export interface ResultChoice {
  ref: ResultRef;
  key: string;
  tab: QueryTab;
  result: QueryResult;
  /** `结果 2` / `钉住 10:32:05`. */
  label: string;
}

export const refKey = (r: ResultRef) => (r.pin ? `${r.tabId}/pin/${r.pin}` : `${r.tabId}/${r.index ?? 0}`);

const time = (ms: number) => new Date(ms).toLocaleTimeString(locale(), { hour12: false });

/** Every query result open in a tab, pinned ones first. */
export function resultChoices(): ResultChoice[] {
  const out: ResultChoice[] = [];
  for (const t of useTabs.getState().tabs) {
    if (t.kind !== "query") continue;
    for (const p of t.pinned ?? []) {
      const ref = { tabId: t.id, pin: p.id };
      out.push({ ref, key: refKey(ref), tab: t, result: p.result, label: tr("compare.pinned", { at: time(p.at) }) });
    }
    t.results.forEach((r, i) => {
      if (!r.isQuery) return;
      const ref = { tabId: t.id, index: i };
      out.push({ ref, key: refKey(ref), tab: t, result: r, label: tr("tabs.result", { index: i + 1 }) });
    });
  }
  return out;
}

interface State {
  from: ResultRef | null;
  open: (from: ResultRef) => void;
  close: () => void;
}

export const useResultCompare = create<State>((set) => ({
  from: null,
  open: (from) => set({ from }),
  close: () => set({ from: null }),
}));
