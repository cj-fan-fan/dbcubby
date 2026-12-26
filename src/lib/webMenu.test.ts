// The web view's own menu (with Reload in it) opens only on text fields, the editor and
// selected text; the same on both systems.
import fs from "node:fs";
import { describe, expect, it, vi } from "vitest";

/** No DOM in these tests: an element is its tag, class and attributes. */
class El {
  parent: El | null = null;
  selectionStart = 0;
  selectionEnd = 0;
  type = "text";
  disabled = false;
  readOnly = false;
  constructor(public tag: string, public cls = "", public attrs: Record<string, string> = {}, props: Partial<El> = {}) {
    Object.assign(this, props);
  }
  in(p: El) {
    this.parent = p;
    return this;
  }
  getAttribute(n: string) {
    return this.attrs[n] ?? null;
  }
  closest(list: string): El | null {
    const hit = list.split(",").some((s) => {
      const one = s.trim();
      if (one.startsWith(".")) return this.cls.split(" ").includes(one.slice(1));
      return one.startsWith("[") ? one.slice(1, -1) in this.attrs : this.tag === one;
    });
    return hit ? this : (this.parent?.closest(list) ?? null);
  }
}
vi.stubGlobal("Element", El);
vi.stubGlobal("Node", El);

import { installWebMenu } from "./webMenu";

/** A window with `text` selected at 10..50 × 10..20; right-clicks at (x, 15). */
function click(target: El | null, text = "", x = 20) {
  let prevented = false;
  let handler: (e: unknown) => void = () => {};
  const w = {
    addEventListener: (type: string, f: typeof handler) => void (type === "contextmenu" && (handler = f)),
    getSelection: () => ({
      isCollapsed: !text,
      toString: () => text,
      rangeCount: text ? 1 : 0,
      getRangeAt: () => ({ getClientRects: () => [{ left: 10, right: 50, top: 10, bottom: 20 }] }),
    }),
  };
  vi.stubGlobal("window", w);
  installWebMenu(w as unknown as Window);
  handler({ target, clientX: x, clientY: 15, preventDefault: () => void (prevented = true) });
  return !prevented;
}

describe("the web view's own menu", () => {
  it("stays away from empty places, buttons and text that can't be selected", () => {
    expect(click(new El("div"))).toBe(false);
    expect(click(new El("div"), "something elsewhere")).toBe(false);
    expect(click(new El("button"))).toBe(false);
    expect(click(null)).toBe(false);
    expect(click(new El("input", "", {}, { type: "checkbox" }))).toBe(false);
    expect(click(new El("input", "", {}, { disabled: true }))).toBe(false);
  });
  it("opens in text fields and the editor", () => {
    expect(click(new El("input"))).toBe(true);
    expect(click(new El("textarea", "", {}, { type: "textarea" }))).toBe(true);
    const line = new El("div").in(new El("div", "cm-content", { contenteditable: "true" }).in(new El("div", "cm-editor")));
    expect(click(line)).toBe(true);
    // The line numbers are not text.
    expect(click(new El("div", "cm-gutters").in(new El("div", "cm-editor")))).toBe(false);
  });
  it("opens on selected text, not beside it", () => {
    const p = new El("span").in(new El("div", "selectable"));
    expect(click(p)).toBe(false);
    expect(click(p, "已回滚")).toBe(true);
    expect(click(p, " \n")).toBe(false);
    expect(click(p, "已回滚", 80)).toBe(false);
    const readOnly = new El("div").in(new El("div", "cm-content", { contenteditable: "false" }).in(new El("div", "cm-editor")));
    expect(click(readOnly)).toBe(false);
    expect(click(readOnly, "SELECT")).toBe(true);
    expect(click(new El("input", "", {}, { readOnly: true }))).toBe(false);
    expect(click(new El("input", "", {}, { readOnly: true, selectionEnd: 3 }))).toBe(true);
  });
  it("is installed on both systems", () => {
    const main = fs.readFileSync("src/main.tsx", "utf8");
    const all = main.indexOf("installWebMenu();");
    expect(all).toBeGreaterThan(0);
    expect(all).toBeLessThan(main.indexOf("if (WINDOWS)"));
    expect(fs.readFileSync("src/lib/windowsKeys.ts", "utf8")).not.toContain("contextmenu");
  });
});
