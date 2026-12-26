// What the UI decides from a flag or kind must not depend on the translated wording:
// the same inputs give the same decision in both languages.
import { afterAll, describe, expect, it } from "vitest";
import { loadLang } from "@/i18n";
import { passphraseProblemKind } from "./connfile";
import { noteClass } from "./design";
import { cellDetail, docsToGrid } from "./ejson";
import { summarizeChange, type Change } from "./users";

afterAll(() => loadLang("zh"));

const drop: Change = { op: "drop", key: { name: "n110_u", host: "%" }, role: false };
const rename: Change = { op: "rename", key: { name: "n110_u", host: "%" }, to: { name: "n110_v", host: "%" } };

for (const lang of ["zh", "en"] as const) {
  describe(`decisions in ${lang}`, () => {
    it("loads the language", async () => {
      await loadLang(lang);
    });

    it("a dropped user is red because it is a drop, whatever the words", () => {
      expect(summarizeChange(drop).drop).toBe(true);
      expect(summarizeChange(rename).drop).toBe(false);
      expect(summarizeChange(drop).text).toContain("n110_u");
    });

    it("a plain Mongo result shows the whole value in the cell detail", () => {
      const g = docsToGrid(['"hello"', "42"]);
      expect(g.plain).toBe(true);
      expect(cellDetail(g.parsed[0], null)).toBe("hello");
      expect(cellDetail(g.parsed[1], null)).toBe("42");
      const docs = docsToGrid(['{"a": 1}']);
      expect(docs.plain).toBe(false);
      expect(cellDetail(docs.parsed[0], "a")).toBe("1");
    });

    it("passphrase hints follow the kind", () => {
      expect(passphraseProblemKind("short", "short")).toBe("short");
      expect(passphraseProblemKind("long enough", "x")).toBe("mismatch");
    });

    it("design notes are highlighted by kind", () => {
      expect(noteClass("info")).toBe("bg-muted");
      expect(noteClass("noRollback")).toContain("bg-warning");
      expect(noteClass("locks")).toContain("bg-warning");
      expect(noteClass("rebuild")).toContain("bg-warning");
    });
  });
}
