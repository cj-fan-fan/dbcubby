// For render tests that click as a mouse does, in a test file run with happy-dom (its first line:
// `// @vitest-environment happy-dom`). A mouse click has `detail` 1, the second of a double-click
// 2; `element.click()` and Return or Space on a focused button make one with `detail` 0.
// Time is the fake clock of `fakeClock()`, `performance.now()` included. A press moves the focus
// as the browser of `setBrowser()` does (WebView2 unless a test says otherwise).
import { act, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { vi } from "vitest";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

/** Each test on a later stretch of the fake clock than the last: what is remembered from one
 *  test to the next by the time it happened (shortcuts repeated within 150 ms are dropped) is long past. */
let epoch = 0;

/** The fake clock: timers, animation frames, `Date` and `performance.now()`. Not `setImmediate`,
 *  which React's scheduler runs on: faked, it would run React's work inside React's work. */
export function fakeClock() {
  vi.useFakeTimers({
    toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "requestAnimationFrame", "cancelAnimationFrame", "Date", "performance"],
  });
  epoch += 60_000;
  vi.advanceTimersByTime(epoch);
}

export interface Mounted {
  box: HTMLElement;
  rerender: (ui: ReactNode) => void;
  unmount: () => void;
}

const mounted = new Set<Mounted>();

export function mount(ui: ReactNode): Mounted {
  const box = document.createElement("div");
  document.body.append(box);
  const root = createRoot(box);
  act(() => root.render(ui));
  const m: Mounted = {
    box,
    rerender: (next) => act(() => root.render(next)),
    unmount: () => {
      if (!mounted.delete(m)) return;
      act(() => root.unmount());
      box.remove();
    },
  };
  mounted.add(m);
  return m;
}

/** Unmounts what the test mounted, before the stores are put back: a view left mounted would
 *  follow them outside the test. The browser goes back to WebView2. */
export function unmountAll() {
  for (const m of [...mounted]) m.unmount();
  document.body.innerHTML = "";
  browser = "webview2";
}

/**
 * Where the focus goes on a mouse press that isn't cancelled (`preventDefault` on `mousedown`
 * keeps it where it was in both): WebView2 (Windows) gives it to the button pressed; WKWebView
 * (Mac) doesn't give it to a button, but takes it from where it was (`document.activeElement`
 * becomes body). happy-dom by itself moves it nowhere. A disabled button gets nothing.
 */
export type Browser = "webview2" | "wkwebview";
let browser: Browser = "webview2";
export function setBrowser(b: Browser) {
  browser = b;
}

/** Runs `f` (a change to a store, say) and lets React show what it changed. */
export function change(f: () => unknown) {
  act(() => {
    f();
  });
}

/** Lets promises already settled run their callbacks, and React show what they changed. */
export async function settle() {
  await act(async () => {
    for (let i = 0; i < 20; i++) await Promise.resolve();
  });
}

/** Moves the fake clock on by `ms`, running the timers due by then. */
export function wait(ms: number) {
  act(() => {
    vi.advanceTimersByTime(ms);
  });
}

/** A press of the mouse button on `el` (it isn't released yet); the focus moves as in `browser`. */
export function press(el: Element, detail = 1) {
  act(() => {
    el.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, cancelable: true }));
    const down = new MouseEvent("mousedown", { bubbles: true, cancelable: true, detail });
    el.dispatchEvent(down);
    if (down.defaultPrevented) return;
    const target = el.closest("button") ?? el;
    if (target instanceof HTMLButtonElement && target.disabled) return;
    if (browser === "webview2" && target instanceof HTMLElement) target.focus();
    else if (browser === "wkwebview" && document.activeElement instanceof HTMLElement) document.activeElement.blur();
  });
}

/** The mouse button released on `el`, where it was pressed: a click. */
export function release(el: Element, detail = 1) {
  act(() => {
    el.dispatchEvent(new PointerEvent("pointerup", { bubbles: true, cancelable: true }));
    el.dispatchEvent(new MouseEvent("mouseup", { bubbles: true, cancelable: true, detail }));
    el.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, detail }));
  });
}

/** The mouse button released somewhere else after the pointer was dragged off: no click anywhere. */
export function releaseElsewhere(detail = 1) {
  act(() => {
    document.body.dispatchEvent(new PointerEvent("pointerup", { bubbles: true, cancelable: true }));
    document.body.dispatchEvent(new MouseEvent("mouseup", { bubbles: true, cancelable: true, detail }));
  });
}

/** A mouse click on `el`: pressed and released there. `detail` 2 for the second of a double-click. */
export function click(el: Element, detail = 1) {
  press(el, detail);
  release(el, detail);
}

/** A click with `detail` 0: Return or Space on a focused button, or a screen reader's press. */
export function keyClick(el: Element) {
  act(() => {
    el.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, detail: 0 }));
  });
}

/** The button whose text is `text` (anywhere in the document: dialogs are outside the box). */
export function button(text: string, within: ParentNode = document): HTMLButtonElement {
  const all = Array.from(within.querySelectorAll("button"));
  const found = all.find((b) => b.textContent?.trim() === text) ?? all.find((b) => b.textContent?.includes(text));
  if (!found) throw new Error(`no button "${text}" among: ${all.map((b) => JSON.stringify(b.textContent?.trim())).join(", ")}`);
  return found;
}

/** Whether there is a button whose text is `text`. */
export function hasButton(text: string, within: ParentNode = document): boolean {
  return Array.from(within.querySelectorAll("button")).some((b) => b.textContent?.trim() === text);
}
