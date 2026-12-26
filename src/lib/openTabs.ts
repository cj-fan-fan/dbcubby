// 1.17.0: the tabs open at quit, and the text typed in them, come back at the next start
// (backend: `store/open_tabs.rs`, file `open_tabs.json`).
//
// What a tab keeps is what opens it again: its connection and database, the table or collection,
// an editor's text and cursor. Never results, unsaved grid or designer edits, transactions, or
// a Redis key's name (the tab comes back saying so, with a button to its database's key list,
// however it is selected: `showsDormant` in stores/tabs.ts). Nothing is connected at
// start: a restored tab is `dormant` until it is clicked (editors show their text, and connect
// when run). A text with a password isn't kept (the backend decides, by the history's rules).
import { invoke } from "@/lib/invoke";
import { listen } from "@tauri-apps/api/event";

import type { Place } from "./place";
import type { DbKind } from "./types";

/** A cursor or selection in an editor (document offsets). */
export interface Cursor {
  anchor: number;
  head: number;
}

/** Why a tab's text didn't come back. */
export type NotSaved = "password" | "tooLong" | "overTotal";

/** What a restored tab shows above it until dismissed (the transaction one until the next run). */
export interface RestoredNote {
  notSaved?: NotSaved;
  /** It had a transaction open when the app quit unexpectedly: the database rolled it back. */
  txLost?: boolean;
}

/** A tab as kept: `kind` and `connId`, the rest by kind (see `savedTab` in stores/tabs.ts). */
export interface SavedTab {
  kind: string;
  connId: string;
  title?: string;
  titleKey?: { key: string; params?: Record<string, string | number> };
  from?: Place | null;
  dbKind?: DbKind;
  text?: string | null;
  cursor?: Cursor | null;
  notSaved?: NotSaved;
  txOpen?: boolean;
  database?: string | null;
  schema?: string | null;
  name?: string;
  view?: "data" | "notes";
  commitMode?: "auto" | "manual";
  isNew?: boolean;
  collection?: string;
  readOnly?: boolean;
  db?: number;
  focus?: string | null;
  table?: { database?: string | null; schema: string | null; name: string } | null;
}

export interface Loaded {
  tabs: SavedTab[];
  active: number | null;
  crashed: boolean;
  renamed: string | null;
  dropped: number;
}

// ---- What only the views know: cursors and the Redis console's input line -------------------

const cursors = new Map<string, Cursor>();
const inputs = new Map<string, string>();
let changed: () => void = () => {};

/** The editor's cursor moved (kept here, not in the store: no re-render for it). */
export function noteCursor(tabId: string, c: Cursor) {
  const was = cursors.get(tabId);
  if (was && was.anchor === c.anchor && was.head === c.head) return;
  cursors.set(tabId, c);
  changed();
}

export function cursorOf(tabId: string): Cursor | undefined {
  return cursors.get(tabId);
}

/** The Redis console's line typed and not run yet. */
export function noteConsoleInput(tabId: string, text: string) {
  if ((inputs.get(tabId) ?? "") === text) return;
  inputs.set(tabId, text);
  changed();
}

/** `undefined` when the console hasn't been shown since it came back (dormant). */
export function consoleInputOf(tabId: string): string | undefined {
  return inputs.get(tabId);
}

export function forgetTabExtras(tabId: string) {
  cursors.delete(tabId);
  inputs.delete(tabId);
}

// ---- Backend ---------------------------------------------------------------------------------

export function loadOpenTabs(): Promise<Loaded> {
  return invoke<Loaded>("open_tabs_load");
}

export async function restoreTabsOn(): Promise<boolean> {
  try {
    return (await invoke<{ restoreTabs: boolean }>("app_prefs_get")).restoreTabs;
  } catch {
    return true;
  }
}

export function setRestoreTabs(on: boolean): Promise<void> {
  return invoke("app_prefs_set", { prefs: { restoreTabs: on } });
}

/**
 * Hands the tabs to the backend whenever what is kept of them changes: half a second after the
 * last change, at once when a transaction opens, and for good before quitting.
 */
export function keepTabs(snapshot: () => { active: number | null; tabs: SavedTab[] }, subscribe: (fn: () => void) => () => void): {
  flush: (final: boolean) => Promise<void>;
  stop: () => void;
} {
  let last = "";
  let lastTx = false;
  let timer: ReturnType<typeof setTimeout> | null = null;
  // One hand-over at a time (the backend checks them off the main thread, so two
  // sent at once could be taken in either order): each waits for the one before.
  let queue: Promise<void> = Promise.resolve();
  const send = (final: boolean): Promise<void> => {
    if (timer) clearTimeout(timer);
    timer = null;
    const s = snapshot();
    const text = JSON.stringify(s);
    const tx = s.tabs.some((t) => t.txOpen);
    const now = tx && !lastTx;
    lastTx = tx;
    if (text === last && !final) return queue;
    last = text;
    queue = queue.then(async () => {
      try {
        await invoke("open_tabs_put", { put: { ...s, now }, final });
      } catch {
        // Only the draft is lost.
      }
    });
    return queue;
  };
  const schedule = () => {
    const s = snapshot();
    // A transaction that just opened: kept now, not half a second later.
    if (s.tabs.some((t) => t.txOpen) && !lastTx) {
      void send(false);
      return;
    }
    if (timer) clearTimeout(timer);
    timer = setTimeout(() => void send(false), 500);
  };
  changed = schedule;
  const unsubscribe = subscribe(schedule);
  const unlisten = listen("flush-open-tabs", () => void send(true));
  schedule();
  return {
    flush: (final) => send(final),
    stop: () => {
      if (timer) clearTimeout(timer);
      changed = () => {};
      unsubscribe();
      void unlisten.then((f) => f());
    },
  };
}
