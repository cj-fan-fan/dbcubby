// Windows' own pieces of the page: input methods, the Alt key, browser keys, file names.
import fs from "node:fs";
import { describe, expect, it, vi } from "vitest";

import { installImeGuard } from "./ime";
import { windowsFileName } from "./saveDialog";
import { installWindowsKeys } from "./windowsKeys";

/** A window that only keeps listeners: no DOM in these tests. */
function fakeWindow() {
  const listeners = new Map<string, ((e: unknown) => void)[]>();
  return {
    addEventListener: (type: string, f: (e: unknown) => void) => void listeners.set(type, [...(listeners.get(type) ?? []), f]),
    fire(type: string, e: Record<string, unknown> = {}) {
      const event = { key: "", keyCode: 0, isComposing: false, target: null, ctrlKey: false, altKey: false, shiftKey: false, metaKey: false, repeat: false, stopped: false, prevented: false, ...e,
        stopImmediatePropagation() { event.stopped = true; }, preventDefault() { event.prevented = true; } };
      for (const f of listeners.get(type) ?? []) if (!event.stopped) f(event);
      return event;
    },
  };
}

vi.stubGlobal("Element", class {});

describe("input methods", () => {
  it("keep Enter, Esc and the arrows while they compose", () => {
    const w = fakeWindow();
    installImeGuard(w as unknown as Window);
    for (const key of ["Enter", "Escape", "Tab", "ArrowDown"]) {
      expect(w.fire("keydown", { key, isComposing: true }).stopped, key).toBe(true);
      expect(w.fire("keydown", { key, keyCode: 229 }).stopped, `${key} that ends it`).toBe(true);
      expect(w.fire("keydown", { key, keyCode: 13 }).stopped, `${key} otherwise`).toBe(false);
    }
    // The first letter starts a composition in the grid's typing field, which wants to see it.
    expect(w.fire("keydown", { key: "Process", keyCode: 229 }).stopped).toBe(false);
    expect(w.fire("keydown", { key: "Enter", keyCode: 229 }).prevented).toBe(false);
  });
});

describe("the Alt key", () => {
  const setup = () => {
    const w = fakeWindow();
    const open = vi.fn();
    installWindowsKeys(open, w as unknown as Window);
    return { w, open };
  };
  it("alone opens the menu", () => {
    const { w, open } = setup();
    w.fire("keydown", { key: "Alt", altKey: true });
    w.fire("keydown", { key: "Alt", altKey: true, repeat: true });
    expect(w.fire("keyup", { key: "Alt" }).prevented).toBe(true);
    expect(open).toHaveBeenCalledTimes(1);
  });
  it("with another key, the mouse or in AltGr doesn't", () => {
    const { w, open } = setup();
    for (const between of [["keydown", { key: "t", altKey: true }], ["pointerdown", {}], ["wheel", {}], ["blur", {}]] as const) {
      w.fire("keydown", { key: "Alt", altKey: true });
      w.fire(between[0], between[1]);
      w.fire("keyup", { key: "Alt" });
    }
    w.fire("keydown", { key: "Alt", altKey: true, ctrlKey: true });
    w.fire("keyup", { key: "Alt" });
    // Alt+Shift switches the keyboard layout.
    w.fire("keydown", { key: "Alt", altKey: true });
    w.fire("keydown", { key: "Shift", altKey: true, shiftKey: true });
    w.fire("keyup", { key: "Alt" });
    expect(open).not.toHaveBeenCalled();
  });
  it("F10 opens the menu; F5 and the like do nothing", () => {
    const { w, open } = setup();
    w.fire("keydown", { key: "F10" });
    expect(open).toHaveBeenCalledTimes(1);
    for (const key of ["F5", "F3", "F7", "BrowserBack"]) {
      expect(w.fire("keydown", { key }).prevented, key).toBe(true);
      expect(w.fire("keydown", { key, ctrlKey: true }).prevented, key).toBe(true);
    }
    expect(w.fire("keydown", { key: "ArrowLeft", altKey: true }).prevented).toBe(true);
    expect(w.fire("keydown", { key: "ArrowLeft" }).prevented).toBe(false);
  });
});

describe("suggested file names", () => {
  // The same cases as `names_windows_refuses` in names.rs, read from there.
  const rust = fs.readFileSync("src-tauri/src/platform/names.rs", "utf8");
  const body = rust.slice(rust.indexOf("fn names_windows_refuses"), rust.indexOf("] {", rust.indexOf("fn names_windows_refuses")));
  const cases = [...body.matchAll(/\(("(?:[^"\\]|\\.)*"), ("(?:[^"\\]|\\.)*")\)/g)].map((m) => [JSON.parse(m[1]), JSON.parse(m[2])] as [string, string]);
  it("follow the backend's rule", () => {
    expect(cases.length).toBeGreaterThan(14);
    for (const [from, to] of cases) expect(windowsFileName(from), from).toBe(to);
    expect(windowsFileName("a:b-20261216.csv")).toBe("a_b-20261216.csv");
  });
});
