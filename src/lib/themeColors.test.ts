// Background colors in class names must exist in the theme (src/index.css `--color-*`) or be one
// of Tailwind's own. An undefined one (bg-selected, bg-accent, bg-card) draws nothing, so a
// selected row or a hovered button looks the same as the rest (1.15.0: Notes, Users).
import fs from "node:fs";
import path from "node:path";

import { describe, expect, it } from "vitest";

const SRC = path.join(__dirname, "..");
const css = fs.readFileSync(path.join(SRC, "index.css"), "utf8");
const theme = new Set([...css.matchAll(/--color-([a-z0-9-]+):/g)].map((m) => m[1]));
const TAILWIND = new Set(["transparent", "current", "inherit", "black", "white", "none", "fixed", "local", "scroll", "clip", "origin", "no", "repeat", "cover", "contain", "auto", "center", "top", "bottom", "left", "right", "linear", "radial", "conic", "gradient", "blend"]);
const PALETTE = /^(slate|gray|zinc|neutral|stone|red|orange|amber|yellow|lime|green|emerald|teal|cyan|sky|blue|indigo|violet|purple|fuchsia|pink|rose)(-\d{2,3})?$/;

/**
 * The code without its comments (a comment may name a class to say why it isn't used). Strings
 * and template literals are kept whole, so `//` in a URL or a class list isn't a comment.
 */
export function stripComments(src: string): string {
  let out = "";
  let i = 0;
  while (i < src.length) {
    const c = src[i]!;
    const next = src[i + 1];
    if (c === "/" && next === "/") {
      while (i < src.length && src[i] !== "\n") i++;
    } else if (c === "/" && next === "*") {
      const end = src.indexOf("*/", i + 2);
      i = end < 0 ? src.length : end + 2;
      out += " ";
    } else if (c === '"' || c === "'" || c === "`") {
      let j = i + 1;
      while (j < src.length && src[j] !== c) j += src[j] === "\\" ? 2 : 1;
      out += src.slice(i, j + 1);
      i = j + 1;
    } else {
      out += c;
      i++;
    }
  }
  return out;
}

/** `bg-*` class names, with numbered ones (`bg-foo-2`) and before an opacity (`bg-muted/50`). */
export function bgClasses(text: string): string[] {
  return [...stripComments(text).matchAll(/(?<=^|["'`\s:])bg-([a-z][a-z0-9]*(?:-[a-z0-9]+)*)(?=[\s"'`/[\]]|$)/gm)].map((m) => m[1]!);
}

function files(dir: string, out: string[] = []): string[] {
  for (const f of fs.readdirSync(dir)) {
    const p = path.join(dir, f);
    if (fs.statSync(p).isDirectory()) files(p, out);
    else if (/\.tsx?$/.test(f) && !/\.test\.tsx?$/.test(f)) out.push(p);
  }
  return out;
}

describe("theme colors", () => {
  it("knows the theme", () => {
    for (const c of ["selection", "hover", "active", "muted", "background"]) expect(theme.has(c), c).toBe(true);
  });
  it("every bg-* in class names is a theme color or Tailwind's own", () => {
    const bad: string[] = [];
    for (const f of files(SRC)) {
      const text = fs.readFileSync(f, "utf8");
      for (const name of bgClasses(text)) {
        const first = name.split("-")[0]!;
        if (theme.has(name) || TAILWIND.has(name) || TAILWIND.has(first) || PALETTE.test(name) || /^heat-\d$/.test(name)) continue;
        // bg-heat-1 etc. come as `bg-heat-${n}` in some places.
        if (name === "heat") continue;
        bad.push(`${path.relative(SRC, f)}: bg-${name}`);
      }
    }
    expect(bad).toEqual([]);
  });
  it("reads numbered names and skips comments", () => {
    expect(bgClasses('<div className="bg-foo-2 bg-red-500 bg-muted/50" />')).toEqual(["foo-2", "red-500", "muted"]);
    expect(bgClasses("// not bg-accent: it isn't in the theme\n/* bg-card */ const a = \"bg-hover\";")).toEqual(["hover"]);
    expect(bgClasses('const u = "https://x.y/bg-z"; const c = "bg-active";')).toEqual(["active"]);
    expect(PALETTE.test("red-500")).toBe(true);
    expect(theme.has("foo-2") || PALETTE.test("foo-2")).toBe(false);
  });
});
