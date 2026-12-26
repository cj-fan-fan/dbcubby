// Updates from inside the app (1.18.0): what the backend knows (src-tauri/src/update/state.rs).
// It keeps the state; the window reads the whole of it after every `update://changed`.
import { invoke } from "@/lib/invoke";

export type UpdatePhase = "idle" | "checking" | "downloading" | "ready" | "preparing" | "prepared" | "installing";

export interface UpdateNote {
  bullet: boolean;
  text: string;
}

export interface UpdateProblem {
  code: string;
  text: string;
  /** The download page is a way out. It isn't when what GitHub has isn't signed right. */
  page: boolean;
}

export interface UpdateView {
  /** This build updates itself (a development build doesn't). */
  enabled: boolean;
  /** A build that takes its updates from a test server on this computer. */
  test: boolean;
  version: string;
  auto: boolean;
  lastChecked: number | null;
  phase: UpdatePhase;
  /** Bytes that have come. */
  got: number;
  found: { version: string; date: string; notes: UpdateNote[]; size: number; skipped: boolean } | null;
  /** Say so without being asked. */
  offer: boolean;
  /** The last check that was asked for found nothing newer than this, the newest on GitHub. */
  latest: { version: string; date: string } | null;
  problem: UpdateProblem | null;
  /** This copy can't be updated where it is, or the system is too old. */
  blocked: UpdateProblem | null;
  /** What the last run's installation came to; until it was read. */
  outcome: { installed: boolean; to: string; why: string | null } | null;
}

export const updateApi = {
  state: () => invoke<UpdateView>("update_state"),
  check: () => invoke<UpdateView>("update_check"),
  setAuto: (on: boolean) => invoke<void>("update_set_auto", { on }),
  later: () => invoke<void>("update_later"),
  skip: () => invoke<void>("update_skip"),
  closed: () => invoke<void>("update_closed"),
  /** The line about a good installation is on the screen: it isn't said again at the next start. */
  shown: () => invoke<void>("update_shown"),
  seen: () => invoke<void>("update_seen"),
  download: () => invoke<UpdateView>("update_download"),
  cancel: () => invoke<void>("update_cancel"),
  /** Unpacks and checks. `false`: it can't be installed; the view says why. */
  prepare: () => invoke<boolean>("update_prepare"),
  putBack: () => invoke<void>("update_put_back"),
  /** The app ends when this worked. */
  install: () => invoke<boolean>("update_install"),
};

/** `13.9 MB`, as the backend writes them. */
export function megabytes(bytes: number): string {
  return `${(Math.ceil(bytes / 100_000) / 10).toFixed(1)} MB`;
}

/** Under way or waiting to be installed: the banner stays, whether it was put off or not. */
export const updateUnderWay = (v: UpdateView): boolean => v.phase === "downloading" || v.phase === "ready" || v.phase === "preparing" || v.phase === "prepared" || v.phase === "installing";

/** Whether there is anything to say above the tabs. */
export const updateShown = (v: UpdateView | null): boolean => !!v && (!!v.outcome || v.offer || updateUnderWay(v));
