import { describe, expect, it } from "vitest";
import { keepLineEndings, shown } from "./lineEndings";

// What a text area does to a value: every \r\n and lone \r becomes \n.
const area = (s: string) => s.replace(/\r\n|\r/g, "\n");

describe("line endings through a text area", () => {
  it("adding a word at the end keeps every ending", () => {
    const before = "a\r\nb\nc\rd";
    expect(keepLineEndings(before, area(before) + "尾")).toBe("a\r\nb\nc\rd尾");
  });

  it("a Windows text stays Windows, new lines included", () => {
    const before = "one\r\ntwo\r\nthree";
    expect(keepLineEndings(before, "one\nTWO\nthree\nfour")).toBe("one\r\nTWO\r\nthree\r\nfour");
    expect(keepLineEndings(before, "zero\none\ntwo\nthree")).toBe("zero\r\none\r\ntwo\r\nthree");
    expect(keepLineEndings(before, "one\nthree")).toBe("one\r\nthree");
  });

  it("a line changed in place keeps its own ending", () => {
    expect(keepLineEndings("a\r\nb\nc", "a\nB\nc")).toBe("a\r\nB\nc");
  });

  it("old Mac endings stay", () => {
    expect(keepLineEndings("x\ry", "x\ny\nz")).toBe("x\ry\rz");
  });

  it("text without \\r is left as typed", () => {
    expect(keepLineEndings("a\nb", "a\nb\nc")).toBe("a\nb\nc");
    expect(keepLineEndings("", "a\nb")).toBe("a\nb");
  });

  it("edits applied one after another keep the endings", () => {
    let real = "first\r\nsecond\r\n";
    for (const typed of ["first\nsecond\n", "first\nsecond\nt", "first\nsecond\nth", "first\nsecond\nth\n"]) {
      real = keepLineEndings(real, typed);
      expect(shown(real)).toBe(typed);
    }
    expect(real).toBe("first\r\nsecond\r\nth\r\n");
  });

  it("shown is what the text area holds", () => {
    expect(shown("a\r\nb\rc\nd")).toBe("a\nb\nc\nd");
  });
});
