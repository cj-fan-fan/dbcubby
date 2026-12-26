// A text area turns \r\n and \r into \n. Editing a Redis string or a
// table cell written by a Windows program must not change its other line endings.
import { describe, expect, it } from "vitest";

import { fromEditor, toEditor, typed } from "./ValueEditor";

const area = (s: string) => s.replace(/\r\n|\r/g, "\n");

describe("Redis value editor keeps line endings", () => {
  it("one word added at the end changes nothing else", () => {
    let v = toEditor("a\r\nb\nc\rd");
    v = typed(v, area(v.text) + "尾");
    expect(fromEditor(v)).toBe("a\r\nb\nc\rd尾");
  });

  it("typing a new line in a Windows text adds \\r\\n", () => {
    let v = toEditor("x\r\ny");
    v = typed(v, "x\ny\n");
    v = typed(v, "x\ny\nz");
    expect(fromEditor(v)).toBe("x\r\ny\r\nz");
  });
});
