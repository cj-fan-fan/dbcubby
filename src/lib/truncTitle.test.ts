import { describe, expect, it } from "vitest";

import { update } from "./truncTitle";

/** A minimal element: sizes, text and attributes (vitest runs without a DOM here). */
function el(text: string, scrollWidth: number, clientWidth: number, title?: string) {
  const attrs = new Map<string, string>(title === undefined ? [] : [["title", title]]);
  return {
    innerText: text,
    textContent: text,
    scrollWidth,
    clientWidth,
    scrollHeight: 16,
    clientHeight: 16,
    hasAttribute: (k: string) => attrs.has(k),
    getAttribute: (k: string) => attrs.get(k) ?? null,
    setAttribute: (k: string, v: string) => void attrs.set(k, v),
    removeAttribute: (k: string) => void attrs.delete(k),
  } as unknown as HTMLElement & { scrollWidth: number };
}

describe("truncated text tooltips", () => {
  it("adds the whole text when it is cut off", () => {
    const e = el("Users & Privileges", 140, 90);
    update(e);
    expect(e.getAttribute("title")).toBe("Users & Privileges");
  });

  it("leaves text that fits and an element's own tooltip alone", () => {
    const fits = el("Users", 40, 90);
    update(fits);
    expect(fits.hasAttribute("title")).toBe(false);
    const own = el("Users & Privileges", 140, 90, "Open the users");
    update(own);
    expect(own.getAttribute("title")).toBe("Open the users");
  });

  it("drops its tooltip once the text fits again", () => {
    const e = el("Users & Privileges", 140, 90);
    update(e);
    (e as { scrollWidth: number }).scrollWidth = 80;
    update(e);
    expect(e.hasAttribute("title")).toBe(false);
  });
});
