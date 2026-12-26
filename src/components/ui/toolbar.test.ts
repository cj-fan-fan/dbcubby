import { describe, expect, it } from "vitest";

import { fitToolbar } from "./toolbar";

// No DOM in these tests: a stand-in for the toolbar whose content width depends on the step,
// the way the labels that give way make it narrower.
function fake(width: number, widths: number[], keep?: { want: number; room: (step: number) => number; cap?: string }) {
  const attrs = new Set<string>();
  const step = () => [4, 3, 2, 1].find((i) => attrs.has(`data-tb${i}`)) ?? 0;
  const name = keep && {
    dataset: { tbKeep: keep.cap ?? "" },
    get scrollWidth() {
      return keep.want;
    },
    get clientWidth() {
      return Math.min(keep.want, keep.room(step()));
    },
  };
  const el = {
    clientWidth: width,
    get scrollWidth() {
      return Math.max(width, widths[step()]);
    },
    toggleAttribute(a: string, on: boolean) {
      if (on) attrs.add(a);
      else attrs.delete(a);
    },
    querySelectorAll: () => (name ? [name] : []),
    attrs,
  };
  return el;
}

const fit = (el: ReturnType<typeof fake>) => fitToolbar(el as unknown as HTMLElement);

describe("fitToolbar", () => {
  it("keeps every label when there is room", () => {
    const el = fake(1200, [1000, 900, 700, 500]);
    expect(fit(el)).toBe(0);
    expect([...el.attrs]).toEqual([]);
  });

  it("takes the first step that fits, and the steps below it", () => {
    const el = fake(800, [1000, 900, 700, 500]);
    expect(fit(el)).toBe(2);
    expect([...el.attrs].sort()).toEqual(["data-tb1", "data-tb2"]);
  });

  it("goes back to fewer steps when it gets wider again", () => {
    const el = fake(400, [1000, 900, 700, 500]);
    expect(fit(el)).toBe(4);
    expect([...el.attrs].sort()).toEqual(["data-tb1", "data-tb2", "data-tb3", "data-tb4"]);
    el.clientWidth = 600;
    expect(fit(el)).toBe(3);
    el.clientWidth = 950;
    expect(fit(el)).toBe(1);
    expect([...el.attrs]).toEqual(["data-tb1"]);
  });

  it("wraps the row when even the smallest labels do not fit on one line", () => {
    expect(fit(fake(300, [1000, 900, 700, 500]))).toBe(4);
  });

  it("does nothing while hidden", () => {
    const el = fake(0, [1000, 900, 700, 500]);
    expect(fit(el)).toBe(0);
    expect(el.attrs.size).toBe(0);
  });

  it("drops labels before cutting a name off below 240 px", () => {
    // The row itself fits at every step (the name shrinks), but the name only gets 240 px at step 2.
    const room = [120, 180, 260, 400];
    expect(fit(fake(800, [800, 800, 800, 800], { want: 300, room: (s) => room[s] }))).toBe(2);
    // A short name that is already whole does not hold anything back.
    expect(fit(fake(800, [800, 800, 800, 800], { want: 100, room: () => 100 }))).toBe(0);
    // A smaller minimum of its own.
    expect(fit(fake(800, [800, 800, 800, 800], { want: 300, room: (s) => room[s], cap: "150" }))).toBe(1);
  });

  it("drops labels and button texts before cutting off a name marked whole", () => {
    // "all": the name has to fit whole (here only at step 3); wraps the row if it never does.
    const room = [120, 180, 260, 400];
    expect(fit(fake(800, [800, 800, 800, 800], { want: 380, room: (s) => room[s], cap: "all" }))).toBe(3);
    expect(fit(fake(800, [800, 800, 800, 800], { want: 500, room: (s) => room[s], cap: "all" }))).toBe(4);
  });

  it("with a pinned end, the part that scrolls has to fit too (1.17.0)", () => {
    // The row never overflows (its scrolling part shrinks); the scrolling part fits at step 3.
    const el = fake(700, [700, 700, 700, 700]);
    const step = () => [4, 3, 2, 1].find((i) => el.attrs.has(`data-tb${i}`)) ?? 0;
    const widths = [900, 800, 600, 400];
    const inner = { clientWidth: 420, get scrollWidth() { return Math.max(420, widths[step()]); } };
    expect(fitToolbar(el as unknown as HTMLElement, inner as unknown as HTMLElement)).toBe(3);
    // Too little room even then: the scrolling part wraps.
    inner.clientWidth = 300;
    expect(fitToolbar(el as unknown as HTMLElement, inner as unknown as HTMLElement)).toBe(4);
  });
});
