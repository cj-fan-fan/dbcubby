import type * as React from "react";
import { useEffect, useLayoutEffect, useRef, useState } from "react";

// A button that has just appeared under the pointer must not take a click meant for what was
// there before. Stop turns back into Run in the same place, a window moves on to its next
// question with the main button where the last one was, a window opens just as a click lands:
// the second click of a double-click, or a click already on its way, would do what nobody has
// looked at yet (run a statement again, approve a write not read, go on without a backup).
//
// So for a moment such a button lets mouse clicks pass by: they do nothing. Only clicks of a
// pointer (`event.detail > 0`) are held. Shortcuts, Return and Space on a focused button, and
// screen readers act at once, as do mouse clicks once the moment is over. Nothing about the
// button changes while it holds, so a button that comes back after every short run doesn't flicker.
//
// The press is held too, not only the click: the browser moves the focus on the press (WebView2
// gives it to the button, WKWebView takes it from where it was), so a second click that does
// nothing would still take it from the editor, and the next Return would run the statement
// again. A press while it holds keeps the focus where it is, and its click is dropped however
// late the button is released. A press outside the moment moves the focus as usual (it has to:
// a click on a button ends what an input method is composing).
//
// Give the hold to Button as `hold`.
//
// Approving an AI tool's write is stricter (useJustShown): the button is disabled for a moment,
// for the mouse and the keyboard alike, from the first time the request is drawn.

/** What a button is given as `hold`; made by the hooks below. */
export interface ClickHold {
  /** `performance.now()` until which mouse clicks are dropped. */
  until: number;
  /** The last mouse press on one of its buttons came while it held: that press's click is dropped
   *  too. Every press sets it again, so one released elsewhere doesn't touch the next click. */
  pressed: boolean;
}

/** The hold of each button that has had the focus (heldFocus): the focus left on one of them is
 *  put back (useHoldAfterRun). */
const holdOf = new WeakMap<Element, ClickHold>();

/** Run after Stop. */
export const HOLD_AFTER_RUN_MS = 700;
/** A confirmation's go-ahead buttons, from when it appears. */
export const HOLD_DIALOG_MS = 500;
/** Approving an AI tool's write, from when its request is shown (useJustShown). */
export const HOLD_APPROVAL_MS = 1000;

/** For a button's mouse press (`onMouseDown`): while `hold` holds, the press doesn't move the focus,
 *  and is remembered so that its click is dropped (`heldClick`). Return and Space don't press. */
export function heldPress(hold: ClickHold | undefined, e: Pick<React.MouseEvent, "detail" | "preventDefault"> | undefined): void {
  if (!hold || !e || e.detail <= 0) return;
  hold.pressed = performance.now() < hold.until;
  if (hold.pressed) e.preventDefault();
}

/** For a button's `onFocus`: marks it as one of `hold`'s buttons. */
export function heldFocus(hold: ClickHold | undefined, el: Element): void {
  if (hold) holdOf.set(el, hold);
}

/** Whether `e` is a mouse click to drop: pressed while `hold` held, or coming while it holds. Return,
 *  Space and screen readers (`detail` 0) are never dropped. No event: a direct call, let pass. */
export function heldClick(hold: ClickHold | undefined, e: Pick<React.MouseEvent, "detail"> | undefined): boolean {
  if (!hold || !e || e.detail <= 0) return false;
  const held = hold.pressed || performance.now() < hold.until;
  hold.pressed = false;
  return held;
}

/**
 * Holds clicks for `ms` when the component mounts and whenever `key` changes: a window that has
 * just opened, or moved on to its next request (the request as the key).
 */
export function useClickHold(key: unknown, ms: number): ClickHold {
  const hold = useRef<ClickHold>({ until: 0, pressed: false }).current;
  // Before the browser paints the new button, so before it can be clicked.
  const seen = useRef<{ key: unknown } | null>(null);
  useLayoutEffect(() => {
    // Compared with the last key, not counted: run twice on mount (React's strict mode), it holds once.
    if (!seen.current || !Object.is(seen.current.key, key)) hold.until = performance.now() + ms;
    seen.current = { key };
  }, [hold, key, ms]);
  return hold;
}

/**
 * Holds clicks for `ms` after `running` turns false: Run, back in the place of Stop, whether Stop
 * was pressed or what ran ended on its own. Opening the view, or showing a different `of` (another
 * task) that isn't running, doesn't hold. `refocus`: called then if the focus was lost with the
 * Stop button (the Run that replaces it is another element, so it doesn't have it), or was left
 * on one of the buttons given this hold (Run All, which only greys while it runs: a run within a
 * frame leaves the focus on it, and Return would run everything again).
 */
export function useHoldAfterRun(running: boolean, { of, ms = HOLD_AFTER_RUN_MS, refocus }: { of?: unknown; ms?: number; refocus?: () => void } = {}): ClickHold {
  const hold = useRef<ClickHold>({ until: 0, pressed: false }).current;
  const last = useRef<{ running: boolean; of: unknown } | null>(null);
  const focus = useRef(refocus);
  focus.current = refocus;
  useLayoutEffect(() => {
    const was = last.current;
    last.current = { running, of };
    if (!was?.running || running || !Object.is(was.of, of)) return;
    hold.until = performance.now() + ms;
    const at = document.activeElement;
    const lost = !at || at === document.body || !at.isConnected;
    if (lost || holdOf.get(at) === hold) focus.current?.();
  }, [hold, running, of, ms]);
  return hold;
}

/**
 * Whether `key` was first shown less than `ms` ago: true from the very first render with a new key,
 * so a button disabled with it is never drawn enabled; false once `ms` have passed, and with no key.
 * Unlike a hold, a disabled button takes no keyboard press either and looks it.
 */
export function useJustShown(key: unknown, ms: number): boolean {
  // The key that has been shown for `ms`; any other key is new.
  const [ready, setReady] = useState<{ key: unknown } | null>(null);
  useEffect(() => {
    // Gone: shown again later, it is new again.
    if (key == null) {
      setReady(null);
      return;
    }
    const t = window.setTimeout(() => setReady({ key }), ms);
    return () => window.clearTimeout(t);
  }, [key, ms]);
  return key != null && !(ready && Object.is(ready.key, key));
}
