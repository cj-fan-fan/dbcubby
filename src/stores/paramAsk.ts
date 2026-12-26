// The placeholder panel's request: who asks, and how the answer comes back. The panel itself
// (components/run/ParamsDialog.tsx) loads the first time it is needed.
import { create } from "zustand";

import type { ParamValue } from "@/lib/sqlParams";

export interface ParamRequest {
  connId: string;
  /** Names in first-seen order: `:id`, `$1`, `?2`. */
  names: string[];
  /** The statements, for the preview. */
  statements: string[];
  /** Pre-filled values (the last ones used on this connection). */
  initial: Record<string, ParamValue>;
  resolve: (values: Record<string, ParamValue> | null) => void;
}

export const useParamAsk = create<{ current: ParamRequest | null }>(() => ({ current: null }));

/** Asks for placeholder values; `null` when cancelled. */
export function askParams(req: Omit<ParamRequest, "resolve">): Promise<Record<string, ParamValue> | null> {
  return new Promise((resolve) => {
    useParamAsk.getState().current?.resolve(null);
    useParamAsk.setState({ current: { ...req, resolve } });
  });
}
