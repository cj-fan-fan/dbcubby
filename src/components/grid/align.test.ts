// Arabic and Hebrew in a grid cell are drawn inside it, through the grid
// library's own drawing.
import { drawTextCell } from "@glideapps/glide-data-grid";
import { describe, expect, it } from "vitest";

import { cellAlign } from "./align";

/** Where the text is drawn: the side of the cell it grows from, by the canvas' rules. */
function drawn(text: string, align: "left" | "right" | undefined) {
  const state = { direction: "inherit", textAlign: "start", fillStyle: "", font: "", textBaseline: "" };
  let at: { x: number; grows: "left" | "right" } | null = null;
  const ctx = {
    ...state,
    save() {},
    restore() {},
    measureText: () => ({ width: 10, actualBoundingBoxAscent: 8, actualBoundingBoxDescent: 2 }),
    fillText(_: string, x: number) {
      const rtl = this.direction === "rtl";
      const a = this.textAlign;
      // "start"/"end" follow the direction; the text grows away from where it is anchored.
      const anchoredRight = a === "right" || (a === "start" && rtl) || (a === "end" && !rtl);
      at = { x, grows: anchoredRight ? "left" : "right" };
    },
  };
  const rect = { x: 100, y: 0, width: 200, height: 30 };
  const theme = { textDark: "#000", cellHorizontalPadding: 8, baseFontFull: "13px x" };
  drawTextCell({ ctx: ctx as unknown as CanvasRenderingContext2D, rect, theme } as never, text, align);
  const a = at as { x: number; grows: "left" | "right" } | null;
  if (!a) throw new Error("nothing drawn");
  // Inside: growing right from near the left edge, or left from near the right edge.
  return a.grows === "right" ? a.x < rect.x + rect.width / 2 : a.x > rect.x + rect.width / 2;
}

describe("grid text alignment", () => {
  it.each(["مرحبا بالعالم", "שלום עולם", "hello", "你好"])("draws %s inside the cell", (text) => {
    expect(drawn(text, cellAlign(false))).toBe(true);
  });

  it("numbers stay on the right", () => {
    expect(cellAlign(true)).toBe("right");
    expect(drawn("1234", cellAlign(true))).toBe(true);
  });

  it("left alignment would cut right-to-left text off", () => {
    expect(drawn("שלום עולם", "left")).toBe(false);
  });
});

describe("marks next to the text", () => {
  it("follow the side the grid draws it on", async () => {
    const { drawnRight } = await import("./align");
    expect(drawnRight(cellAlign(false), "שלום")).toBe(true);
    expect(drawnRight(cellAlign(false), "123 مرحبا")).toBe(true);
    expect(drawnRight(cellAlign(false), "hello שלום")).toBe(false);
    expect(drawnRight(cellAlign(true), "1")).toBe(true);
    expect(drawnRight("left", "שלום")).toBe(false);
  });
});
